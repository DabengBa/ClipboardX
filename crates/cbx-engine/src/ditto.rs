//! Streaming read-only Ditto SQLite database importer into encrypted [`HistoryStore`].

use std::collections::HashMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use cbx_model::{ClipKind, ClipboardPayload, ClipboardXError, GroupId, SmartSubtype};
use cbx_storage::sha256_hex;
use cbx_storage::{
    DittoStreamItem, HistoryStore, ImportClipOptions, NewClipRecord, stream_ditto_database,
};
use serde_json::json;

use crate::inspector::inspect_text;
use crate::isolation_bulkhead::run_isolated_parser;
use crate::pinyin_index::build_pinyin_index;
use crate::text_hygiene::{
    SEARCH_TEXT_INDEX_LIMIT_BYTES, format_bytes, sanitize_preview_text, truncate_preview,
    truncate_utf8_bytes,
};

const INLINE_TEXT_LIMIT_BYTES: usize = 64 * 1024;

/// Summary statistics returned after importing a Ditto SQLite database.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DittoImportStats {
    pub imported_items: usize,
    pub skipped_duplicates: usize,
    pub groups_created: usize,
    pub skipped_unsupported: usize,
}

/// Imports groups, history entries, images, favorites, and aliases from a `Ditto.db` file
/// into ClipboardX's encrypted [`HistoryStore`] idempotently by SHA-256 content hash, streaming
/// payloads per clip so large `Ditto.db` files never exhaust memory.
pub fn import_ditto_database(
    history: &HistoryStore,
    ditto_db_path: &Path,
) -> Result<DittoImportStats, ClipboardXError> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    // 1. Pre-load existing ClipboardX groups for case-insensitive name reconciliation.
    let existing_groups = history.list_groups()?;
    let mut name_to_group: HashMap<String, GroupId> = existing_groups
        .into_iter()
        .map(|g| (g.name.to_lowercase(), g.id))
        .collect();
    let mut ditto_group_map: HashMap<i64, GroupId> = HashMap::new();
    let mut groups_created = 0usize;

    // 2. Stream groups first, then each clip payload one at a time directly into `HistoryStore`.
    let mut imported_items = 0usize;
    let mut skipped_duplicates = 0usize;
    let mut skipped_unsupported = 0usize;

    let stream_skipped =
        stream_ditto_database(ditto_db_path, |item| -> Result<(), ClipboardXError> {
            match item {
                DittoStreamItem::Group(g) => {
                    let key = g.name.to_lowercase();
                    let gid = if let Some(&existing_id) = name_to_group.get(&key) {
                        existing_id
                    } else {
                        let ts = if g.created_at_ms > 0 {
                            g.created_at_ms
                        } else {
                            now_ms
                        };
                        let new_id = history.create_group(&g.name, ts)?;
                        name_to_group.insert(key, new_id);
                        groups_created += 1;
                        new_id
                    };
                    ditto_group_map.insert(g.id, gid);
                }
                DittoStreamItem::Clip(clip) => {
                    let updated_ms = if clip.updated_at_ms > 0 {
                        clip.updated_at_ms
                    } else {
                        now_ms
                    };
                    let created_ms = if clip.created_at_ms > 0 {
                        clip.created_at_ms
                    } else {
                        updated_ms
                    };
                    let mapped_group = clip
                        .parent_group_id
                        .and_then(|old_gid| ditto_group_map.get(&old_gid).copied());

                    let Some(mut record) =
                        build_ditto_clip_record(history, clip.payload, updated_ms)?
                    else {
                        skipped_unsupported += 1;
                        return Ok(());
                    };
                    record.preview_text = sanitize_preview_text(&record.preview_text);

                    let inserted = history.import_item_with_options(
                        &record,
                        &ImportClipOptions {
                            is_pinned: clip.is_favorite,
                            pin_order: None,
                            group_id: mapped_group,
                            alias: &clip.alias,
                            ocr_text: "",
                            created_at_ms: created_ms,
                        },
                    )?;
                    if inserted {
                        imported_items += 1;
                    } else {
                        skipped_duplicates += 1;
                    }
                }
            }
            Ok(())
        })?;
    skipped_unsupported += stream_skipped;

    Ok(DittoImportStats {
        imported_items,
        skipped_duplicates,
        groups_created,
        skipped_unsupported,
    })
}

/// Decodes a raw Win32 `CF_DIB` byte stream into `(png_bytes, width, height)` inside the
/// panic-catching parser isolation bulkhead.
pub fn convert_dib_to_png_isolated(
    dib: &[u8],
) -> Result<Option<(Vec<u8>, u32, u32)>, ClipboardXError> {
    run_isolated_parser("ditto_dib_to_png", || cbx_storage::convert_dib_to_png(dib))
}

fn build_ditto_clip_record(
    history: &HistoryStore,
    payload: ClipboardPayload,
    timestamp_ms: i64,
) -> Result<Option<NewClipRecord>, ClipboardXError> {
    let source_app_name = Some("Ditto".to_owned());

    match payload {
        ClipboardPayload::Text { plain } => {
            if plain.trim().is_empty() {
                return Ok(None);
            }
            let byte_size = plain.len() as u64;
            let hash = sha256_hex(plain.as_bytes());
            let inspected = run_isolated_parser("ditto_text_inspector", || inspect_text(&plain))?;
            let preview = truncate_preview(&plain);
            let indexed_text = truncate_utf8_bytes(&plain, SEARCH_TEXT_INDEX_LIMIT_BYTES);
            let pinyin_idx = build_pinyin_index(indexed_text);

            let (payload_inline, blob_ref) = if plain.len() <= INLINE_TEXT_LIMIT_BYTES {
                (Some(plain.clone()), None)
            } else {
                let href = history.blobs().put_bytes(plain.as_bytes())?;
                (None, Some(href))
            };

            let meta = json!({
                "chars": plain.chars().count(),
                "lines": plain.lines().count().max(1),
                "color_hex": inspected.color_hex,
            });

            Ok(Some(NewClipRecord {
                content_hash: hash,
                kind: ClipKind::Text,
                subtype: inspected.subtype,
                detected_lang: inspected.detected_lang,
                preview_text: preview,
                search_text: indexed_text.to_owned(),
                pinyin_index: pinyin_idx,
                payload_inline,
                blob_ref,
                thumb_ref: None,
                meta_json: meta.to_string(),
                source_app_name,
                source_app_id: None,
                byte_size,
                timestamp_ms,
                formats: Vec::new(),
            }))
        }
        ClipboardPayload::RichText { plain, html, rtf } => {
            if plain.trim().is_empty() {
                return Ok(None);
            }
            let serialized = serde_json::to_string(&json!({
                "plain": plain,
                "html": html,
                "rtf": rtf,
            }))
            .map_err(|err| ClipboardXError::Validation(err.to_string()))?;

            let byte_size = serialized.len() as u64;
            let hash = sha256_hex(serialized.as_bytes());
            let inspected =
                run_isolated_parser("ditto_richtext_inspector", || inspect_text(&plain))?;
            let preview = truncate_preview(&plain);
            let indexed_text = truncate_utf8_bytes(&plain, SEARCH_TEXT_INDEX_LIMIT_BYTES);
            let pinyin_idx = build_pinyin_index(indexed_text);

            let (payload_inline, blob_ref) = if serialized.len() <= INLINE_TEXT_LIMIT_BYTES {
                (Some(serialized), None)
            } else {
                let href = history.blobs().put_bytes(serialized.as_bytes())?;
                (None, Some(href))
            };

            let meta = json!({
                "chars": plain.chars().count(),
                "lines": plain.lines().count().max(1),
                "has_html": html.is_some(),
                "has_rtf": rtf.is_some(),
            });

            Ok(Some(NewClipRecord {
                content_hash: hash,
                kind: ClipKind::RichText,
                subtype: inspected.subtype,
                detected_lang: inspected.detected_lang,
                preview_text: preview,
                search_text: indexed_text.to_owned(),
                pinyin_index: pinyin_idx,
                payload_inline,
                blob_ref,
                thumb_ref: None,
                meta_json: meta.to_string(),
                source_app_name,
                source_app_id: None,
                byte_size,
                timestamp_ms,
                formats: Vec::new(),
            }))
        }
        ClipboardPayload::Image {
            png_bytes,
            width,
            height,
        } => {
            let byte_size = png_bytes.len() as u64;
            if byte_size == 0 {
                return Ok(None);
            }
            let hash = sha256_hex(&png_bytes);
            let blob_ref = history.blobs().put_bytes(&png_bytes)?;
            let thumb_ref = run_isolated_parser("ditto_image_thumbnail", || {
                history.blobs().put_image_thumbnail(&png_bytes)
            })
            .ok()
            .and_then(Result::ok);

            let preview = format!("截图 {width}×{height} · {}", format_bytes(byte_size));
            let meta = json!({ "width": width, "height": height, "format": "PNG" });

            Ok(Some(NewClipRecord {
                content_hash: hash,
                kind: ClipKind::Image,
                subtype: SmartSubtype::Plain,
                detected_lang: None,
                preview_text: preview,
                search_text: format!("image {width}x{height}"),
                pinyin_index: String::new(),
                payload_inline: None,
                blob_ref: Some(blob_ref),
                thumb_ref,
                meta_json: meta.to_string(),
                source_app_name,
                source_app_id: None,
                byte_size,
                timestamp_ms,
                formats: Vec::new(),
            }))
        }
        ClipboardPayload::Files { paths } => {
            if paths.is_empty() {
                return Ok(None);
            }
            let joined = paths.join("\n");
            let serialized = serde_json::to_string(&paths)
                .map_err(|err| ClipboardXError::Validation(err.to_string()))?;
            let hash = sha256_hex(serialized.as_bytes());
            let first_name = Path::new(&paths[0])
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&paths[0]);
            let preview = if paths.len() == 1 {
                first_name.to_owned()
            } else {
                format!("{} 个文件 · {first_name}", paths.len())
            };
            let indexed_text = truncate_utf8_bytes(&joined, SEARCH_TEXT_INDEX_LIMIT_BYTES);
            let pinyin_idx = build_pinyin_index(indexed_text);
            let meta = json!({ "file_count": paths.len(), "paths": paths });

            Ok(Some(NewClipRecord {
                content_hash: hash,
                kind: ClipKind::Files,
                subtype: SmartSubtype::Plain,
                detected_lang: None,
                preview_text: preview,
                search_text: indexed_text.to_owned(),
                pinyin_index: pinyin_idx,
                payload_inline: Some(serialized),
                blob_ref: None,
                thumb_ref: None,
                meta_json: meta.to_string(),
                source_app_name,
                source_app_id: None,
                byte_size: 0,
                timestamp_ms,
                formats: Vec::new(),
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    use cbx_model::{AppConfig, CapturedClipboardEvent, ClipboardPayload};
    use cbx_storage::BlobStore;
    use rusqlite::{Connection, params};

    use super::*;
    use crate::service::ClipboardService;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn temp_ditto_dir(label: &str) -> Result<PathBuf, std::io::Error> {
        let dir = std::env::temp_dir().join(format!(
            "cbx_ditto_unit_{label}_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn ditto_richtext_hash_aligns_with_service_ingest_for_dedup() -> TestResult {
        let dir = temp_ditto_dir("richtext_hash_align")?;
        let blobs = BlobStore::new(dir.join("blobs"))?;
        let store = HistoryStore::open(&dir.join("history.db"), Arc::new(blobs))?;
        let svc = ClipboardService::new(store.clone());

        let plain = "RichText Dedup Sample";
        let html = "<b>RichText Dedup Sample</b>";
        svc.ingest_event(
            CapturedClipboardEvent {
                payload: ClipboardPayload::RichText {
                    plain: plain.to_owned(),
                    html: Some(html.to_owned()),
                    rtf: None,
                },
                native_formats: Vec::new(),
                source_app_name: Some("Browser".to_owned()),
                source_app_id: None,
                source_window_title: None,
                captured_at_ms: 1_000,
            },
            &AppConfig::default(),
        )?;

        let ditto_path = dir.join("Ditto.db");
        {
            let conn = Connection::open(&ditto_path)?;
            conn.execute_batch(
                "CREATE TABLE Main (lID INTEGER PRIMARY KEY, lDate INTEGER, mText TEXT, bIsGroup INTEGER, lParentID INTEGER);
                 CREATE TABLE Data (lID INTEGER PRIMARY KEY AUTOINCREMENT, lParentID INTEGER, strClipBoardFormat TEXT, ooData BLOB);",
            )?;
            conn.execute(
                "INSERT INTO Main (lID, lDate, mText, bIsGroup, lParentID) VALUES (1, 1730000000, ?1, 0, -1)",
                params![plain],
            )?;
            let mut utf16 = Vec::new();
            for u in plain.encode_utf16() {
                utf16.extend_from_slice(&u.to_le_bytes());
            }
            utf16.extend_from_slice(&0u16.to_le_bytes());
            conn.execute(
                "INSERT INTO Data (lParentID, strClipBoardFormat, ooData) VALUES (1, 'CF_UNICODETEXT', ?1)",
                params![utf16],
            )?;
            conn.execute(
                "INSERT INTO Data (lParentID, strClipBoardFormat, ooData) VALUES (1, 'HTML Format', ?1)",
                params![html.as_bytes()],
            )?;
        }

        let stats = import_ditto_database(&store, &ditto_path)?;
        assert_eq!(stats.imported_items, 0);
        assert_eq!(stats.skipped_duplicates, 1);
        assert_eq!(store.total_count()?, 1);

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }
}
