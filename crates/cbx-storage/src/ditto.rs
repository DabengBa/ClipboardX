//! Streaming read-only migrator for `Ditto.db` SQLite databases (`Main` + `Data` tables).

use std::collections::{HashSet, VecDeque};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Duration;

use cbx_domain::{ClipboardPayload, StorageError};
use image::ImageFormat;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, Row, params};

/// Auto-detects the default `Ditto.db` path on Windows (standard installer, LocalAppData,
/// and Microsoft Store MSIX package sandbox). Returns `None` on non-Windows or if absent.
pub fn detect_default_ditto_db_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let mut candidates = Vec::new();
        if let Ok(appdata) = std::env::var("APPDATA") {
            candidates.push(PathBuf::from(appdata).join("Ditto").join("Ditto.db"));
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let local_path = PathBuf::from(&local);
            candidates.push(local_path.join("Ditto").join("Ditto.db"));
            // Microsoft Store Ditto package stores its DB under LocalCache\Roaming\Ditto\Ditto.db.
            let packages = local_path.join("Packages");
            if let Ok(entries) = std::fs::read_dir(&packages) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                    if name.contains("ditto") {
                        candidates.push(
                            entry
                                .path()
                                .join("LocalCache")
                                .join("Roaming")
                                .join("Ditto")
                                .join("Ditto.db"),
                        );
                    }
                }
            }
        }
        if let Ok(profile) = std::env::var("USERPROFILE") {
            candidates.push(PathBuf::from(profile).join("Ditto").join("Ditto.db"));
        }
        candidates.into_iter().find(|p| p.is_file())
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Group row extracted from a Ditto SQLite database (`Main.bIsGroup != 0`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DittoGroup {
    pub id: i64,
    pub name: String,
    pub created_at_ms: i64,
}

/// Clipboard item extracted from a Ditto SQLite database (`Main` + `Data`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DittoClip {
    pub id: i64,
    pub parent_group_id: Option<i64>,
    pub alias: String,
    pub is_favorite: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub payload: ClipboardPayload,
}

/// Complete read-only snapshot parsed from a `Ditto.db` file.
#[derive(Debug, Clone, Default)]
pub struct DittoDatabaseExport {
    pub groups: Vec<DittoGroup>,
    pub clips: Vec<DittoClip>,
    pub skipped_unsupported: usize,
}

/// Item yielded sequentially by [`stream_ditto_database`] (all groups first, then each clip).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DittoStreamItem {
    Group(DittoGroup),
    Clip(DittoClip),
}

/// Clips decoded by one [`DittoReader::next_batch`] call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DittoClipBatch {
    pub clips: Vec<DittoClip>,
    /// `Main` rows consumed by this batch that carried no supported payload.
    pub skipped_unsupported: usize,
}

impl DittoClipBatch {
    /// Number of `Main` rows this batch consumed.
    pub fn rows(&self) -> usize {
        self.clips.len() + self.skipped_unsupported
    }
}

/// Incremental read-only reader over a `Ditto.db` file: groups are available up front and clips
/// are decoded in bounded batches, so a caller can interleave other work between batches and
/// report progress on multi-gigabyte databases.
pub struct DittoReader {
    conn: Connection,
    groups: Vec<DittoGroup>,
    pending: VecDeque<RawDittoMainRow>,
    total_clips: usize,
}

impl DittoReader {
    /// Opens `path` strictly read-only (never mutating the source file) and reads the lightweight
    /// `Main` metadata rows without touching any `Data` blobs.
    pub fn open(path: &Path) -> Result<Self, StorageError> {
        if !path.is_file() {
            return Err(StorageError::not_found(format!(
                "Ditto database file not found: {}",
                path.display()
            )));
        }

        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|err| StorageError::database(format!("open Ditto database failed: {err}")))?;
        if let Err(err) = conn.busy_timeout(Duration::from_secs(3)) {
            tracing::warn!(error = %err, "ditto import connection busy_timeout not applied");
        }

        let main_cols = table_columns(&conn, "Main")?;
        let data_cols = table_columns(&conn, "Data")?;
        if !main_cols.contains("lid") || !data_cols.contains("lparentid") {
            return Err(StorageError::database(
                "selected file is not a valid Ditto SQLite database (missing Main/Data tables)"
                    .to_owned(),
            ));
        }

        let sel_text = col_or_default(&main_cols, "mText", "''");
        let sel_date = col_or_default(&main_cols, "lDate", "0");
        let sel_last_paste = col_or_default(&main_cols, "lastPasteDate", "0");
        let sel_parent = col_or_default(&main_cols, "lParentID", "-1");
        let sel_is_group = col_or_default(&main_cols, "bIsGroup", "0");
        let sel_dont_del = col_or_default(&main_cols, "lDontAutoDelete", "0");
        let sel_quick_paste = col_or_default(&main_cols, "QuickPasteText", "''");
        let sel_sticky_pos = col_or_default(&main_cols, "stickyPosition", "0");
        let sel_sticky_order = col_or_default(&main_cols, "stickyClipOrder", "0.0");
        let sel_sticky_group_order = col_or_default(&main_cols, "stickyClipGroupOrder", "0.0");

        let main_sql = format!(
            "SELECT lID, {sel_text}, {sel_date}, {sel_last_paste}, {sel_parent},
                    {sel_is_group}, {sel_dont_del}, {sel_quick_paste},
                    {sel_sticky_pos}, {sel_sticky_order}, {sel_sticky_group_order}
             FROM Main
             ORDER BY lID ASC"
        );

        let mut groups = Vec::new();
        let mut pending = VecDeque::new();
        {
            let mut stmt = conn
                .prepare(&main_sql)
                .map_err(|err| StorageError::database(format!("query Ditto Main failed: {err}")))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(RawDittoMainRow {
                        id: row_i64(row, 0, 0),
                        text: row_string(row, 1),
                        date_raw: row_i64(row, 2, 0),
                        last_paste_raw: row_i64(row, 3, 0),
                        parent_id: row_i64(row, 4, -1),
                        is_group: row_i64(row, 5, 0) != 0,
                        dont_auto_delete: row_i64(row, 6, 0),
                        quick_paste: row_string(row, 7),
                        sticky_pos: row_f64(row, 8, 0.0),
                        sticky_order: row_f64(row, 9, 0.0),
                        sticky_group_order: row_f64(row, 10, 0.0),
                    })
                })
                .map_err(|err| {
                    StorageError::database(format!("read Ditto Main rows failed: {err}"))
                })?;

            for row in rows {
                let r = row.map_err(|err| StorageError::database(err.to_string()))?;
                if r.is_group {
                    let name = r.text.trim();
                    if !name.is_empty() {
                        groups.push(DittoGroup {
                            id: r.id,
                            name: name.to_owned(),
                            created_at_ms: normalize_ditto_timestamp_ms(r.date_raw),
                        });
                    }
                } else {
                    pending.push_back(r);
                }
            }
        }
        let total_clips = pending.len();
        Ok(Self {
            conn,
            groups,
            pending,
            total_clips,
        })
    }

    /// Hands out the group rows once; later calls return an empty list.
    pub fn take_groups(&mut self) -> Vec<DittoGroup> {
        std::mem::take(&mut self.groups)
    }

    /// Number of clip rows in the source database.
    pub const fn total_clips(&self) -> usize {
        self.total_clips
    }

    /// Number of clip rows not yet returned by [`Self::next_batch`].
    pub fn remaining_clips(&self) -> usize {
        self.pending.len()
    }

    /// Decodes the next clips, stopping after `max_rows` rows or once the raw payload read so far
    /// reaches `max_payload_bytes` (always at least one row). An empty batch means the reader is
    /// exhausted.
    pub fn next_batch(
        &mut self,
        max_rows: usize,
        max_payload_bytes: usize,
    ) -> Result<DittoClipBatch, StorageError> {
        let Self { conn, pending, .. } = self;
        let mut data_stmt = conn
            .prepare_cached("SELECT strClipBoardFormat, ooData FROM Data WHERE lParentID = ?1")
            .map_err(|err| StorageError::database(format!("query Ditto Data failed: {err}")))?;
        let mut batch = DittoClipBatch::default();
        let mut payload_bytes = 0usize;
        while batch.rows() < max_rows.max(1) && payload_bytes < max_payload_bytes.max(1) {
            let Some(r) = pending.pop_front() else {
                break;
            };
            let mut formats: Vec<(String, Vec<u8>)> = Vec::new();
            {
                let rows = data_stmt
                    .query_map(params![r.id], |row| {
                        Ok((row_string(row, 0), row_blob(row, 1)))
                    })
                    .map_err(|err| {
                        StorageError::database(format!("read Ditto Data rows failed: {err}"))
                    })?;
                for row in rows {
                    let (fmt_name, bytes) =
                        row.map_err(|err| StorageError::database(err.to_string()))?;
                    if !bytes.is_empty() {
                        payload_bytes = payload_bytes.saturating_add(bytes.len());
                        formats.push((fmt_name, bytes));
                    }
                }
            }

            let Some(payload) = decode_ditto_payload(&formats, &r.text) else {
                batch.skipped_unsupported += 1;
                continue;
            };
            drop(formats);

            let created_at_ms = normalize_ditto_timestamp_ms(r.date_raw);
            let pasted_at_ms = normalize_ditto_timestamp_ms(r.last_paste_raw);
            let is_favorite = r.sticky_pos > 0.0
                || r.sticky_order > 0.0
                || r.sticky_group_order > 0.0
                || r.dont_auto_delete > 0;
            batch.clips.push(DittoClip {
                id: r.id,
                parent_group_id: (r.parent_id > 0).then_some(r.parent_id),
                alias: r.quick_paste.trim().to_owned(),
                is_favorite,
                created_at_ms,
                updated_at_ms: created_at_ms.max(pasted_at_ms),
                payload,
            });
        }
        Ok(batch)
    }
}

/// Streams a Ditto database through a [`DittoReader`]: every group first, then each clip in
/// source order. Returns the number of skipped unsupported rows.
pub fn stream_ditto_database<F, E>(path: &Path, mut on_item: F) -> Result<usize, E>
where
    F: FnMut(DittoStreamItem) -> Result<(), E>,
    E: From<StorageError>,
{
    let mut reader = DittoReader::open(path)?;
    for group in reader.take_groups() {
        on_item(DittoStreamItem::Group(group))?;
    }
    let mut skipped_unsupported = 0usize;
    loop {
        let batch = reader.next_batch(1, usize::MAX)?;
        if batch.rows() == 0 {
            break;
        }
        skipped_unsupported += batch.skipped_unsupported;
        for clip in batch.clips {
            on_item(DittoStreamItem::Clip(clip))?;
        }
    }
    Ok(skipped_unsupported)
}

/// Opens a Ditto SQLite database strictly in read-only mode (never mutating the source file)
/// and extracts groups, text/rich-text, PNG/CF_DIB images, file drops, sticky/pinned status,
/// and quick-paste aliases.
pub fn export_ditto_database(path: &Path) -> Result<DittoDatabaseExport, StorageError> {
    let mut export = DittoDatabaseExport::default();
    let skipped = stream_ditto_database(path, |item| {
        match item {
            DittoStreamItem::Group(group) => export.groups.push(group),
            DittoStreamItem::Clip(clip) => export.clips.push(clip),
        }
        Ok::<(), StorageError>(())
    })?;
    export.skipped_unsupported = skipped;
    Ok(export)
}

/// Reads a complete [`DittoDatabaseExport`] snapshot in read-only mode via [`export_ditto_database`].
pub fn read_ditto_database(path: &Path) -> Result<DittoDatabaseExport, StorageError> {
    export_ditto_database(path)
}

struct RawDittoMainRow {
    id: i64,
    text: String,
    date_raw: i64,
    last_paste_raw: i64,
    parent_id: i64,
    is_group: bool,
    dont_auto_delete: i64,
    quick_paste: String,
    sticky_pos: f64,
    sticky_order: f64,
    sticky_group_order: f64,
}

fn row_i64(row: &Row<'_>, idx: usize, default: i64) -> i64 {
    match row.get_ref(idx) {
        Ok(ValueRef::Integer(v)) => v,
        Ok(ValueRef::Real(v)) if v.is_finite() => v.round() as i64,
        Ok(ValueRef::Text(bytes)) => std::str::from_utf8(bytes)
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(default),
        _ => default,
    }
}

fn row_f64(row: &Row<'_>, idx: usize, default: f64) -> f64 {
    match row.get_ref(idx) {
        Ok(ValueRef::Real(v)) if v.is_finite() => v,
        Ok(ValueRef::Integer(v)) => v as f64,
        Ok(ValueRef::Text(bytes)) => std::str::from_utf8(bytes)
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .unwrap_or(default),
        _ => default,
    }
}

fn row_string(row: &Row<'_>, idx: usize) -> String {
    match row.get_ref(idx) {
        Ok(ValueRef::Text(bytes)) | Ok(ValueRef::Blob(bytes)) => {
            String::from_utf8_lossy(bytes).into_owned()
        }
        Ok(ValueRef::Integer(v)) => v.to_string(),
        Ok(ValueRef::Real(v)) => v.to_string(),
        _ => String::new(),
    }
}

fn row_blob(row: &Row<'_>, idx: usize) -> Vec<u8> {
    match row.get_ref(idx) {
        Ok(ValueRef::Blob(bytes)) | Ok(ValueRef::Text(bytes)) => bytes.to_vec(),
        _ => Vec::new(),
    }
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>, StorageError> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|err| StorageError::database(format!("inspect Ditto table {table}: {err}")))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|err| StorageError::database(format!("read Ditto schema {table}: {err}")))?;
    let mut cols = HashSet::new();
    for r in rows {
        let name = r.map_err(|err| StorageError::database(err.to_string()))?;
        cols.insert(name.to_ascii_lowercase());
    }
    Ok(cols)
}

fn col_or_default(cols: &HashSet<String>, name: &str, fallback_sql: &str) -> String {
    if cols.contains(&name.to_ascii_lowercase()) {
        name.to_owned()
    } else {
        fallback_sql.to_owned()
    }
}

fn normalize_ditto_timestamp_ms(raw: i64) -> i64 {
    if raw <= 0 {
        return 0;
    }
    if raw >= 10_000_000_000 {
        raw
    } else {
        raw.saturating_mul(1_000)
    }
}

fn decode_ditto_payload(
    formats: &[(String, Vec<u8>)],
    fallback_text: &str,
) -> Option<ClipboardPayload> {
    let mut png_bytes: Option<&[u8]> = None;
    let mut dib_bytes: Option<&[u8]> = None;
    let mut unicode_text: Option<String> = None;
    let mut ansi_text: Option<String> = None;
    let mut html_text: Option<String> = None;
    let mut rtf_text: Option<String> = None;
    let mut file_paths: Option<Vec<String>> = None;

    for (fmt, bytes) in formats {
        let upper = fmt.trim().to_ascii_uppercase();
        if upper == "PNG" {
            png_bytes = Some(bytes.as_slice());
        } else if upper == "CF_DIB" || upper == "CF_DIBV5" {
            dib_bytes = Some(bytes.as_slice());
        } else if upper == "CF_UNICODETEXT" {
            let decoded = decode_utf16le_nul(bytes);
            if !decoded.is_empty() {
                unicode_text = Some(decoded);
            }
        } else if upper == "CF_TEXT" {
            let decoded = decode_cstr_utf8(bytes);
            if !decoded.is_empty() {
                ansi_text = Some(decoded);
            }
        } else if upper == "HTML FORMAT" || upper == "CF_HTML" {
            let decoded = decode_cstr_utf8(bytes);
            if !decoded.is_empty() {
                html_text = Some(decoded);
            }
        } else if upper == "RICH TEXT FORMAT" || upper == "CF_RTF" {
            let decoded = decode_cstr_utf8(bytes);
            if !decoded.is_empty() {
                rtf_text = Some(decoded);
            }
        } else if upper == "CF_HDROP" {
            let paths = decode_cf_hdrop(bytes);
            if !paths.is_empty() {
                file_paths = Some(paths);
            }
        }
    }

    // 1. Prefer pure image formats (PNG > CF_DIB) when no plain text is attached.
    let plain = unicode_text.or(ansi_text).or_else(|| {
        let trimmed = fallback_text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(fallback_text.to_owned())
        }
    });

    if let Some(png) = png_bytes
        && plain.is_none()
        && let Some((w, h)) = decode_image_dimensions(png, ImageFormat::Png)
    {
        return Some(ClipboardPayload::Image {
            png_bytes: png.to_vec(),
            width: w,
            height: h,
        });
    }

    if let Some(dib) = dib_bytes
        && plain.is_none()
        && let Some((png, w, h)) = convert_dib_to_png(dib)
    {
        return Some(ClipboardPayload::Image {
            png_bytes: png,
            width: w,
            height: h,
        });
    }

    if let Some(paths) = file_paths {
        return Some(ClipboardPayload::Files { paths });
    }

    if let Some(plain) = plain {
        if html_text.is_some() || rtf_text.is_some() {
            return Some(ClipboardPayload::RichText {
                plain,
                html: html_text,
                rtf: rtf_text,
            });
        }
        return Some(ClipboardPayload::Text { plain });
    }

    // Fallback: image that also had empty/whitespace text.
    if let Some(png) = png_bytes
        && let Some((w, h)) = decode_image_dimensions(png, ImageFormat::Png)
    {
        return Some(ClipboardPayload::Image {
            png_bytes: png.to_vec(),
            width: w,
            height: h,
        });
    }
    if let Some(dib) = dib_bytes
        && let Some((png, w, h)) = convert_dib_to_png(dib)
    {
        return Some(ClipboardPayload::Image {
            png_bytes: png,
            width: w,
            height: h,
        });
    }

    None
}

fn decode_utf16le_nul(bytes: &[u8]) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for &chunk in bytes.as_chunks::<2>().0 {
        let u = u16::from_le_bytes(chunk);
        if u == 0 {
            break;
        }
        units.push(u);
    }
    String::from_utf16_lossy(&units)
}

fn decode_cstr_utf8(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// Parses a Windows `DROPFILES` (`CF_HDROP`) binary payload into a list of file paths.
fn decode_cf_hdrop(bytes: &[u8]) -> Vec<String> {
    if bytes.len() < 20 {
        return Vec::new();
    }
    let offset = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let is_wide = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) != 0;
    if offset >= bytes.len() {
        return Vec::new();
    }
    let tail = &bytes[offset..];
    let mut paths = Vec::new();

    if is_wide {
        let mut current = Vec::new();
        for &chunk in tail.as_chunks::<2>().0 {
            let u = u16::from_le_bytes(chunk);
            if u == 0 {
                if current.is_empty() {
                    break;
                }
                let s = String::from_utf16_lossy(&current);
                if !s.trim().is_empty() {
                    paths.push(s);
                }
                current.clear();
            } else {
                current.push(u);
            }
        }
    } else {
        for slice in tail.split(|&b| b == 0) {
            if slice.is_empty() {
                break;
            }
            let s = String::from_utf8_lossy(slice).into_owned();
            if !s.trim().is_empty() {
                paths.push(s);
            }
        }
    }

    paths
}

fn decode_image_dimensions(bytes: &[u8], format: ImageFormat) -> Option<(u32, u32)> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let reader = image::ImageReader::with_format(Cursor::new(bytes), format);
        let img = crate::image_ingest::decode_reader(reader)?;
        if img.width() == 0 || img.height() == 0 {
            return None;
        }
        Some((img.width(), img.height()))
    }))
    .unwrap_or_else(|_| {
        tracing::warn!("isolated image dimension probe caught panic on untrusted input");
        None
    })
}

/// Wraps a raw Win32 `CF_DIB` payload with a 14-byte `BITMAPFILEHEADER` and re-encodes to PNG.
pub fn convert_dib_to_png(dib: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        convert_dib_to_png_inner(dib)
    }))
    .unwrap_or_else(|_| {
        tracing::warn!("isolated DIB-to-PNG decoder caught panic on untrusted input");
        None
    })
}

fn convert_dib_to_png_inner(dib: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    if dib.len() < 40 {
        return None;
    }
    let header_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]);
    if header_size < 40 || (header_size as usize) > dib.len() {
        return None;
    }
    let bit_count = u16::from_le_bytes([dib[14], dib[15]]);
    let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);
    let clr_used = u32::from_le_bytes([dib[32], dib[33], dib[34], dib[35]]);

    let palette_entries = if clr_used > 0 {
        clr_used
    } else if bit_count <= 8 {
        1u32.checked_shl(u32::from(bit_count))?
    } else {
        0
    };
    let bitfield_extra = if header_size == 40 && compression == 3 {
        12u32
    } else {
        0
    };
    let palette_bytes = palette_entries.checked_mul(4)?;
    let pixel_offset = 14u32
        .checked_add(header_size)?
        .checked_add(palette_bytes)?
        .checked_add(bitfield_extra)?;
    let file_size = 14u32.checked_add(u32::try_from(dib.len()).ok()?)?;

    let mut bmp = Vec::with_capacity(14 + dib.len());
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_size.to_le_bytes());
    bmp.extend_from_slice(&[0u8; 4]);
    bmp.extend_from_slice(&pixel_offset.to_le_bytes());
    bmp.extend_from_slice(dib);

    let img = crate::image_ingest::decode_image_bounded(&bmp)?;
    let width = img.width();
    let height = img.height();
    let mut png_out = Vec::new();
    img.write_to(&mut Cursor::new(&mut png_out), ImageFormat::Png)
        .ok()?;
    Some((png_out, width, height))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> std::io::Result<Self> {
            let path = std::env::temp_dir().join(format!(
                "cbx_ditto_{label}_{}_{}",
                std::process::id(),
                rand::random::<u64>()
            ));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn stream_ditto_database_emits_groups_first_then_streams_clips_per_id() -> TestResult {
        let dir = TempDirGuard::new("stream")?;
        let db_path = dir.path().join("Ditto.db");

        {
            let conn = Connection::open(&db_path)?;
            conn.execute_batch(
                "CREATE TABLE Main (
                    lID INTEGER PRIMARY KEY,
                    lDate INTEGER,
                    mText TEXT,
                    bIsGroup INTEGER,
                    lParentID INTEGER,
                    QuickPasteText TEXT
                );
                CREATE TABLE Data (
                    lID INTEGER PRIMARY KEY AUTOINCREMENT,
                    lParentID INTEGER,
                    strClipBoardFormat TEXT,
                    ooData BLOB
                );",
            )?;
            // Insert a clip with a smaller lID than a later group to verify groups are still emitted first.
            conn.execute(
                "INSERT INTO Main (lID, lDate, mText, bIsGroup, lParentID, QuickPasteText)
                 VALUES (1, 1730000010, 'fallback text', 0, 50, 'a1')",
                [],
            )?;
            conn.execute(
                "INSERT INTO Main (lID, lDate, mText, bIsGroup, lParentID, QuickPasteText)
                 VALUES (2, 1730000020, '', 0, -1, '')",
                [],
            )?;
            conn.execute(
                "INSERT INTO Data (lParentID, strClipBoardFormat, ooData)
                 VALUES (2, 'UNSUPPORTED_CUSTOM_FMT', X'01020304')",
                [],
            )?;
            conn.execute(
                "INSERT INTO Main (lID, lDate, mText, bIsGroup, lParentID, QuickPasteText)
                 VALUES (50, 1730000000, 'Work Group', 1, -1, '')",
                [],
            )?;
            conn.execute(
                "INSERT INTO Main (lID, lDate, mText, bIsGroup, lParentID, QuickPasteText)
                 VALUES (100, 1730000030, 'clip 100', 0, 50, 'a2')",
                [],
            )?;
            conn.execute(
                "INSERT INTO Data (lParentID, strClipBoardFormat, ooData)
                 VALUES (100, 'CF_TEXT', ?1)",
                params![b"streamed payload 100\0".as_slice()],
            )?;
        }

        let mut seen_events = Vec::new();
        let skipped = stream_ditto_database(&db_path, |item| {
            match item {
                DittoStreamItem::Group(g) => seen_events.push(format!("G:{}:{}", g.id, g.name)),
                DittoStreamItem::Clip(c) => seen_events.push(format!("C:{}", c.id)),
            }
            Ok::<(), StorageError>(())
        })?;

        assert_eq!(skipped, 1);
        assert_eq!(
            seen_events,
            vec!["G:50:Work Group", "C:1", "C:100"],
            "all groups must be emitted before streamed clips in ascending lID order"
        );

        let export = export_ditto_database(&db_path)?;
        assert_eq!(export.groups.len(), 1);
        assert_eq!(export.clips.len(), 2);
        assert_eq!(export.skipped_unsupported, 1);
        assert_eq!(export.clips[1].parent_group_id, Some(50));
        assert_eq!(export.clips[1].alias, "a2");

        Ok(())
    }

    #[test]
    fn export_ditto_decodes_rich_text_cf_hdrop_and_cf_dib() -> TestResult {
        let dir = TempDirGuard::new("formats")?;
        let db_path = dir.path().join("Ditto.db");

        {
            let conn = Connection::open(&db_path)?;
            conn.execute_batch(
                "CREATE TABLE Main (
                    lID INTEGER PRIMARY KEY,
                    lDate INTEGER,
                    mText TEXT,
                    bIsGroup INTEGER,
                    lParentID INTEGER,
                    lDontAutoDelete INTEGER,
                    QuickPasteText TEXT
                );
                CREATE TABLE Data (
                    lID INTEGER PRIMARY KEY AUTOINCREMENT,
                    lParentID INTEGER,
                    strClipBoardFormat TEXT,
                    ooData BLOB
                );",
            )?;

            // Clip 1: RichText (CF_TEXT + HTML Format)
            conn.execute(
                "INSERT INTO Main (lID, lDate, mText, bIsGroup, lParentID, lDontAutoDelete, QuickPasteText)
                 VALUES (10, 1730000100, '', 0, -1, 1, 'rich')",
                [],
            )?;
            conn.execute(
                "INSERT INTO Data (lParentID, strClipBoardFormat, ooData) VALUES (10, 'CF_TEXT', ?1)",
                params![b"bold hello\0".as_slice()],
            )?;
            conn.execute(
                "INSERT INTO Data (lParentID, strClipBoardFormat, ooData) VALUES (10, 'HTML Format', ?1)",
                params![b"<b>bold hello</b>\0".as_slice()],
            )?;

            // Clip 2: CF_HDROP (ANSI double-null-terminated file list after 20-byte DROPFILES header)
            let mut hdrop = vec![0u8; 20];
            hdrop[0..4].copy_from_slice(&20u32.to_le_bytes());
            hdrop.extend_from_slice(b"/tmp/a.txt\0/tmp/b.txt\0\0");
            conn.execute(
                "INSERT INTO Main (lID, lDate, mText, bIsGroup, lParentID, lDontAutoDelete, QuickPasteText)
                 VALUES (20, 1730000200, '', 0, -1, 0, '')",
                [],
            )?;
            conn.execute(
                "INSERT INTO Data (lParentID, strClipBoardFormat, ooData) VALUES (20, 'CF_HDROP', ?1)",
                params![hdrop],
            )?;

            // Clip 3: 1x1 24-bit CF_DIB (40-byte BITMAPINFOHEADER + 4-byte padded pixel row)
            let mut dib = vec![0u8; 44];
            dib[0..4].copy_from_slice(&40u32.to_le_bytes());
            dib[4..8].copy_from_slice(&1i32.to_le_bytes());
            dib[8..12].copy_from_slice(&1i32.to_le_bytes());
            dib[12..14].copy_from_slice(&1u16.to_le_bytes());
            dib[14..16].copy_from_slice(&24u16.to_le_bytes());
            dib[40..43].copy_from_slice(&[0xFF, 0x00, 0x00]);
            conn.execute(
                "INSERT INTO Main (lID, lDate, mText, bIsGroup, lParentID, lDontAutoDelete, QuickPasteText)
                 VALUES (30, 1730000300, '', 0, -1, 0, '')",
                [],
            )?;
            conn.execute(
                "INSERT INTO Data (lParentID, strClipBoardFormat, ooData) VALUES (30, 'CF_DIB', ?1)",
                params![dib],
            )?;
        }

        let export = export_ditto_database(&db_path)?;
        assert_eq!(export.clips.len(), 3);
        assert!(export.clips[0].is_favorite);
        assert!(matches!(
            &export.clips[0].payload,
            ClipboardPayload::RichText {
                plain,
                html: Some(html),
                rtf: None
            } if plain == "bold hello" && html == "<b>bold hello</b>"
        ));
        assert_eq!(
            export.clips[1].payload,
            ClipboardPayload::Files {
                paths: vec!["/tmp/a.txt".to_owned(), "/tmp/b.txt".to_owned()],
            }
        );
        assert!(matches!(
            &export.clips[2].payload,
            ClipboardPayload::Image {
                png_bytes,
                width: 1,
                height: 1
            } if png_bytes.starts_with(b"\x89PNG\r\n\x1A\n")
        ));

        Ok(())
    }
}
