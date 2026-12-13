//! Zero-copy PNG IHDR passthrough, decompression-bomb bounds, IM chat image promotion,
//! payload fingerprinting, and Wayland polling probe helpers.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use cbx_model::{
    ClipboardPayload, PlatformError, extract_visible_text_from_html, is_network_unc_path,
};
use image::ImageFormat;
use sha2::{Digest, Sha256};

use super::html_codec::{
    apply_text_budget, has_substantive_html, has_substantive_rtf, percent_decode_bytes,
    prefer_rich_text_over_image,
};

/// Hard decoded pixel count ceiling (`25 MP`, ~100 MiB RGBA peak) to prevent decompression bombs.
pub const MAX_IMAGE_DECODE_PIXELS: u64 = 25_000_000;
/// Hard single-axis pixel ceiling before refusing decode.
pub const MAX_IMAGE_DECODE_DIMENSION: u32 = 12_000;
/// Standard 8-byte PNG signature.
pub const PNG_MAGIC_HEADER: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

const MAX_IMAGE_FILE_OCR_BYTES: u64 = 16 * 1024 * 1024;
const MAX_IMAGE_DECODE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;
const MAX_REENCODED_IMAGE_EDGE: u32 = 2560;
const IMAGE_FILE_READ_ATTEMPTS: usize = 3;
const IMAGE_FILE_READ_RETRY_DELAY: Duration = Duration::from_millis(35);

const WAYLAND_SAMPLE_THRESHOLD: usize = 16 * 1024;
const WAYLAND_SAMPLE_SLICE: usize = 4 * 1024;

const IM_APP_KEYWORDS: &[&str] = &[
    "wechat", "weixin", "wxwork", "wecom", "qq", "qqnt", "tim", "feishu", "lark", "dingtalk",
    "telegram", "discord", "slack", "whatsapp", "line",
];

const IM_CACHE_PATH_HINTS: &[&str] = &[
    "xwechat_files",
    "wechat files",
    "tencent files",
    "wxwork",
    "larkshell",
    "feishu",
    "dingtalk",
    "telegram desktop",
];

const FILE_MANAGER_APP_KEYWORDS: &[&str] = &[
    "explorer",
    "finder",
    "nautilus",
    "dolphin",
    "thunar",
    "nemo",
    "pcmanfm",
    "totalcmd",
    "dopus",
    "q-dir",
    "xyplorer",
    "onecommander",
];

#[derive(Debug, PartialEq, Eq)]
enum PngPassthroughResult {
    Passthrough {
        payload: ClipboardPayload,
        hash: String,
    },
    Oversized {
        width: u32,
        height: u32,
    },
    Fallback,
}

/// Extracts `(width, height)` directly from a valid 24-byte PNG + IHDR header without pixel decoding.
pub fn read_png_ihdr_dimensions(raw: &[u8]) -> Option<(u32, u32)> {
    if raw.len() < 24 || !raw.starts_with(PNG_MAGIC_HEADER) || &raw[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([raw[16], raw[17], raw[18], raw[19]]);
    let h = u32::from_be_bytes([raw[20], raw[21], raw[22], raw[23]]);
    (w > 0 && h > 0).then_some((w, h))
}

/// Validates decoded dimensions against anti-OOM decompression-bomb bounds.
pub fn dimensions_within_decode_budget(width: u32, height: u32) -> bool {
    width > 0
        && height > 0
        && width <= MAX_IMAGE_DECODE_DIMENSION
        && height <= MAX_IMAGE_DECODE_DIMENSION
        && u64::from(width).saturating_mul(u64::from(height)) <= MAX_IMAGE_DECODE_PIXELS
}

fn try_extract_passthrough_png_payload(raw_bytes: Vec<u8>) -> PngPassthroughResult {
    let Some((width, height)) = read_png_ihdr_dimensions(&raw_bytes) else {
        return PngPassthroughResult::Fallback;
    };
    if !dimensions_within_decode_budget(width, height) {
        return PngPassthroughResult::Oversized { width, height };
    }
    let payload = ClipboardPayload::Image {
        png_bytes: raw_bytes,
        width,
        height,
    };
    let hash = payload_hash(&payload);
    PngPassthroughResult::Passthrough { payload, hash }
}

/// Resolves an image clipboard payload via zero-copy PNG passthrough or bounded fallback decoding.
pub fn resolve_clipboard_image_payload<F>(
    native_png_bytes: Option<Vec<u8>>,
    fallback_decode: F,
) -> Option<(ClipboardPayload, String)>
where
    F: FnOnce() -> Option<(ClipboardPayload, String)>,
{
    if let Some(raw_png) = native_png_bytes {
        match try_extract_passthrough_png_payload(raw_png) {
            PngPassthroughResult::Passthrough { payload, hash } => {
                return Some((payload, hash));
            }
            PngPassthroughResult::Oversized { width, height } => {
                tracing::warn!(
                    width,
                    height,
                    "skipping oversized native PNG clipboard payload before decode to prevent OOM"
                );
                return None;
            }
            PngPassthroughResult::Fallback => {}
        }
    }
    fallback_decode()
}

/// Outcome of reading and classifying an OS clipboard transaction.
#[derive(Debug, PartialEq, Eq)]
pub enum ClipboardReadOutcome {
    Captured(ClipboardPayload, String),
    Skipped,
    Empty,
    TransientFailure,
}

/// Prioritizes rich text vs. image vs. plain text payloads under text budgets and ghost filters.
pub fn resolve_clipboard_text_or_image_payload<F>(
    plain: Option<String>,
    html: Option<String>,
    rtf: Option<String>,
    has_image: bool,
    deferred_word_link_object: bool,
    max_text_bytes: usize,
    read_image: F,
) -> ClipboardReadOutcome
where
    F: FnOnce() -> Option<(ClipboardPayload, String)>,
{
    let had_any_input = plain.is_some() || html.is_some() || rtf.is_some() || has_image;
    let (plain, html, rtf) = apply_text_budget(plain, html, rtf, max_text_bytes);
    // Backfill visible plain text when the source app populates HTML Format without CF_UNICODETEXT.
    let plain = match plain {
        Some(p) if !p.trim().is_empty() => Some(p),
        other => html
            .as_deref()
            .and_then(extract_visible_text_from_html)
            .or(other),
    };
    let allow_image_read = has_image && !deferred_word_link_object;

    if prefer_rich_text_over_image(
        plain.as_deref(),
        html.as_deref(),
        rtf.as_deref(),
        allow_image_read,
    ) {
        let payload = ClipboardPayload::RichText {
            plain: plain.unwrap_or_default(),
            html,
            rtf,
        };
        let hash = payload_hash(&payload);
        return ClipboardReadOutcome::Captured(payload, hash);
    }

    if allow_image_read && let Some((payload, hash)) = read_image() {
        return ClipboardReadOutcome::Captured(payload, hash);
    }

    match (plain, html, rtf) {
        (Some(p), None, None) => {
            if p.trim().is_empty() {
                ClipboardReadOutcome::Skipped
            } else {
                let payload = ClipboardPayload::Text { plain: p };
                let hash = payload_hash(&payload);
                ClipboardReadOutcome::Captured(payload, hash)
            }
        }
        (p_opt, h_opt, r_opt) if h_opt.is_some() || r_opt.is_some() => {
            let has_plain_content = p_opt.as_deref().is_some_and(|p| !p.trim().is_empty());
            let has_html_content = h_opt.as_deref().is_some_and(has_substantive_html);
            let has_rtf_content = r_opt.as_deref().is_some_and(has_substantive_rtf);
            if !has_plain_content && !has_html_content && !has_rtf_content {
                return ClipboardReadOutcome::Skipped;
            }
            let payload = ClipboardPayload::RichText {
                plain: p_opt.unwrap_or_default(),
                html: h_opt,
                rtf: r_opt,
            };
            let hash = payload_hash(&payload);
            ClipboardReadOutcome::Captured(payload, hash)
        }
        _ => {
            if had_any_input {
                ClipboardReadOutcome::Skipped
            } else {
                ClipboardReadOutcome::Empty
            }
        }
    }
}

/// Secondary re-encode-resilient fingerprint used on platforms without OS sequence counters.
pub fn secondary_payload_fingerprint(payload: &ClipboardPayload) -> Option<String> {
    match payload {
        ClipboardPayload::RichText { plain, .. } if !plain.is_empty() => {
            let mut hasher = Sha256::new();
            hasher.update(b"rich_plain:");
            hasher.update(plain.as_bytes());
            Some(format!("rich_plain:{}", hex::encode(hasher.finalize())))
        }
        ClipboardPayload::Image { width, height, .. } if *width > 0 && *height > 0 => {
            Some(format!("img_dims:{width}x{height}"))
        }
        _ => None,
    }
}

/// Computes the canonical SHA-256 content hash for any [`ClipboardPayload`].
pub fn payload_hash(payload: &ClipboardPayload) -> String {
    let mut hasher = Sha256::new();
    match payload {
        ClipboardPayload::Text { plain } => {
            hasher.update(b"text:");
            hasher.update(plain.as_bytes());
        }
        ClipboardPayload::RichText { plain, html, rtf } => {
            hasher.update(b"rich:");
            hasher.update(plain.as_bytes());
            if let Some(h) = html {
                hasher.update(h.as_bytes());
            }
            if let Some(r) = rtf {
                hasher.update(r.as_bytes());
            }
        }
        ClipboardPayload::Image { png_bytes, .. } => {
            hasher.update(b"img:");
            hasher.update(png_bytes);
        }
        ClipboardPayload::Files { paths } => {
            hasher.update(b"files:");
            for p in paths {
                hasher.update(p.as_bytes());
                hasher.update(b"\n");
            }
        }
    }
    hex::encode(hasher.finalize())
}

/// Returns `true` when the active source window is an OS/desktop file manager whose file
/// copy/paste operations should not pollute clipboard history.
pub fn is_file_manager_app(source_app_name: Option<&str>, source_app_id: Option<&str>) -> bool {
    [source_app_name, source_app_id]
        .into_iter()
        .flatten()
        .any(|raw| {
            let lower = raw.trim().to_ascii_lowercase();
            let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
            FILE_MANAGER_APP_KEYWORDS.iter().any(|kw| {
                stem == *kw
                    || stem.ends_with(&format!("\\{kw}"))
                    || stem.ends_with(&format!("/{kw}"))
                    || stem.ends_with(&format!(".{kw}"))
            })
        })
}

/// Returns `true` when a single copied image file originates from an IM/collaboration app
/// (or its local cache directory) and should be promoted into `ClipboardPayload::Image`.
pub fn should_promote_image_file_to_image(
    source_app_name: Option<&str>,
    source_app_id: Option<&str>,
    path: &Path,
) -> bool {
    let matches_im_app = [source_app_name, source_app_id]
        .into_iter()
        .flatten()
        .any(|s| {
            let lower = s.to_ascii_lowercase();
            IM_APP_KEYWORDS.iter().any(|kw| lower.contains(kw))
        });
    if matches_im_app {
        return true;
    }
    let path_lower = path.to_string_lossy().to_ascii_lowercase();
    IM_CACHE_PATH_HINTS
        .iter()
        .any(|hint| path_lower.contains(hint))
}

/// Returns `true` when `path` carries a common raster image extension.
pub fn is_supported_image_file_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "tif" | "tiff"
    )
}

pub(crate) fn normalize_local_file_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty()
        || trimmed.contains('\n')
        || trimmed.contains('\r')
        || is_network_unc_path(trimmed)
    {
        return None;
    }
    let decoded;
    let cleaned = if let Some(rest) = trimmed.strip_prefix("file:///") {
        let raw_slice = if rest.as_bytes().get(1) == Some(&b':') {
            rest
        } else {
            &trimmed["file://".len()..]
        };
        decoded = percent_decode_bytes(raw_slice);
        decoded.as_str()
    } else if let Some(rest) = trimmed.strip_prefix("file://") {
        decoded = percent_decode_bytes(rest);
        decoded.as_str()
    } else {
        trimmed
    };
    if is_network_unc_path(cleaned) {
        return None;
    }
    let path = PathBuf::from(cleaned);
    is_supported_image_file_path(&path).then_some(path)
}

/// Extracts a single local image file path from a clipboard payload for automatic OCR.
pub fn single_image_file_path_from_payload(payload: &ClipboardPayload) -> Option<PathBuf> {
    match payload {
        ClipboardPayload::Files { paths } if paths.len() == 1 => {
            normalize_local_file_path(&paths[0])
        }
        ClipboardPayload::Text { plain } => {
            let path = normalize_local_file_path(plain)?;
            path.is_file().then_some(path)
        }
        _ => None,
    }
}

fn read_bounded_image_file_bytes(path: &Path) -> Option<Vec<u8>> {
    if is_network_unc_path(&path.to_string_lossy()) {
        return None;
    }
    for attempt in 0..IMAGE_FILE_READ_ATTEMPTS {
        if let Ok(meta) = std::fs::metadata(path) {
            if !meta.is_file() || meta.len() > MAX_IMAGE_FILE_OCR_BYTES {
                return None;
            }
            if meta.len() > 0
                && let Ok(raw) = std::fs::read(path)
                && !raw.is_empty()
            {
                return Some(raw);
            }
        }
        if attempt + 1 < IMAGE_FILE_READ_ATTEMPTS {
            thread::sleep(IMAGE_FILE_READ_RETRY_DELAY);
        }
    }
    None
}

/// Reads a local image file (`<= 16 MiB`, `<= 25 MP`) with strict OOM decode guards and returns
/// PNG-encoded bytes along with `(width, height)`.
pub fn load_image_file_as_png_with_dims(path: &Path) -> Option<(Vec<u8>, u32, u32)> {
    if !is_supported_image_file_path(path) {
        return None;
    }
    let raw = read_bounded_image_file_bytes(path)?;
    if let Some((w, h)) = read_png_ihdr_dimensions(&raw) {
        return dimensions_within_decode_budget(w, h).then_some((raw, w, h));
    }

    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DECODE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DECODE_DIMENSION);
    limits.max_alloc = Some(MAX_IMAGE_DECODE_ALLOC_BYTES);

    let mut header_reader = image::ImageReader::new(Cursor::new(&raw))
        .with_guessed_format()
        .ok()?;
    header_reader.limits(limits.clone());
    let (raw_w, raw_h) = header_reader.into_dimensions().ok()?;
    if !dimensions_within_decode_budget(raw_w, raw_h) {
        tracing::warn!(
            width = raw_w,
            height = raw_h,
            "skipping oversized image file decode to prevent OOM"
        );
        return None;
    }

    let mut decode_reader = image::ImageReader::new(Cursor::new(&raw))
        .with_guessed_format()
        .ok()?;
    decode_reader.limits(limits);
    let mut dyn_img = decode_reader.decode().ok()?;
    if dyn_img.width().max(dyn_img.height()) > MAX_REENCODED_IMAGE_EDGE {
        dyn_img = dyn_img.resize(
            MAX_REENCODED_IMAGE_EDGE,
            MAX_REENCODED_IMAGE_EDGE,
            image::imageops::FilterType::Triangle,
        );
    }
    let width = dyn_img.width();
    let height = dyn_img.height();
    let mut cursor = Cursor::new(Vec::new());
    dyn_img.write_to(&mut cursor, ImageFormat::Png).ok()?;
    Some((cursor.into_inner(), width, height))
}

/// Reads a local image file (`<= 16 MiB`) and returns PNG-encoded bytes suitable for OCR.
pub fn load_image_file_as_png_bytes(path: &Path) -> Option<Vec<u8>> {
    load_image_file_as_png_with_dims(path).map(|(bytes, _, _)| bytes)
}

/// Encodes an RGBA8 pixel buffer into PNG bytes under anti-OOM dimension budgets.
pub fn encode_rgba8_to_png(width: u32, height: u32, rgba: Vec<u8>) -> Option<(Vec<u8>, u32, u32)> {
    if !dimensions_within_decode_budget(width, height) {
        return None;
    }
    let expected_len =
        usize::try_from(u64::from(width).saturating_mul(u64::from(height)) * 4).ok()?;
    if rgba.len() < expected_len {
        return None;
    }
    let img = image::RgbaImage::from_raw(width, height, rgba)?;
    let mut cursor = Cursor::new(Vec::new());
    img.write_to(&mut cursor, ImageFormat::Png).ok()?;
    Some((cursor.into_inner(), width, height))
}

/// Decodes a Windows `CF_DIB` or `CF_DIBV5` memory block into `(png_bytes, width, height)` with
/// decompression-bomb protection and automatic 32-bit `BI_RGB` zero-alpha healing.
pub fn decode_win32_dib_to_png(dib_bytes: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    if dib_bytes.len() < 40 {
        return None;
    }
    let header_size =
        u32::from_le_bytes([dib_bytes[0], dib_bytes[1], dib_bytes[2], dib_bytes[3]]) as usize;
    if header_size < 40 || header_size > dib_bytes.len() {
        return None;
    }
    let raw_w = i32::from_le_bytes([dib_bytes[4], dib_bytes[5], dib_bytes[6], dib_bytes[7]]);
    let raw_h = i32::from_le_bytes([dib_bytes[8], dib_bytes[9], dib_bytes[10], dib_bytes[11]]);
    if raw_w <= 0 || raw_h == 0 {
        return None;
    }
    let width = u32::try_from(raw_w).ok()?;
    let top_down = raw_h < 0;
    let height = raw_h.unsigned_abs();
    if !dimensions_within_decode_budget(width, height) {
        tracing::warn!(
            width,
            height,
            "skipping oversized Win32 DIB clipboard payload before decode to prevent OOM"
        );
        return None;
    }

    let bpp = u16::from_le_bytes([dib_bytes[14], dib_bytes[15]]);
    let compression =
        u32::from_le_bytes([dib_bytes[16], dib_bytes[17], dib_bytes[18], dib_bytes[19]]);

    // Fast, exact path for 32-bit and 24-bit uncompressed BI_RGB (0) and 32-bit standard BGRA BI_BITFIELDS (3).
    let standard_bgra_bitfields_offset = if bpp == 32 && compression == 3 {
        let mask_pos = if header_size == 40 {
            Some((40usize, 52usize))
        } else if header_size >= 52 {
            Some((40usize, header_size))
        } else {
            None
        };
        mask_pos.and_then(|(m_off, px_off)| {
            if dib_bytes.len() < m_off + 12 {
                return None;
            }
            let r_mask = u32::from_le_bytes([
                dib_bytes[m_off],
                dib_bytes[m_off + 1],
                dib_bytes[m_off + 2],
                dib_bytes[m_off + 3],
            ]);
            let g_mask = u32::from_le_bytes([
                dib_bytes[m_off + 4],
                dib_bytes[m_off + 5],
                dib_bytes[m_off + 6],
                dib_bytes[m_off + 7],
            ]);
            let b_mask = u32::from_le_bytes([
                dib_bytes[m_off + 8],
                dib_bytes[m_off + 9],
                dib_bytes[m_off + 10],
                dib_bytes[m_off + 11],
            ]);
            (r_mask == 0x00FF_0000 && g_mask == 0x0000_FF00 && b_mask == 0x0000_00FF)
                .then_some(px_off)
        })
    } else {
        None
    };

    if (bpp == 32 && compression == 0)
        || (bpp == 24 && compression == 0)
        || standard_bgra_bitfields_offset.is_some()
    {
        let pixel_offset = standard_bgra_bitfields_offset.unwrap_or(header_size);
        let stride = (usize::from(bpp) * (width as usize)).div_ceil(32) * 4;
        let needed = pixel_offset.checked_add(stride.checked_mul(height as usize)?)?;
        if dib_bytes.len() < needed {
            return None;
        }

        let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];
        let mut any_non_zero_alpha = false;

        for y in 0..(height as usize) {
            let src_row_idx = if top_down {
                y
            } else {
                (height as usize) - 1 - y
            };
            let src_start = pixel_offset + src_row_idx * stride;
            let dst_start = y * (width as usize) * 4;
            if bpp == 32 {
                let src_row = &dib_bytes[src_start..src_start + (width as usize) * 4];
                let dst_row = &mut rgba[dst_start..dst_start + (width as usize) * 4];
                let (src_px, _) = src_row.as_chunks::<4>();
                let (dst_px, _) = dst_row.as_chunks_mut::<4>();
                for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
                    if s[3] != 0 {
                        any_non_zero_alpha = true;
                    }
                    *d = [s[2], s[1], s[0], s[3]];
                }
            } else {
                let src_row = &dib_bytes[src_start..src_start + (width as usize) * 3];
                let dst_row = &mut rgba[dst_start..dst_start + (width as usize) * 4];
                let (src_px, _) = src_row.as_chunks::<3>();
                let (dst_px, _) = dst_row.as_chunks_mut::<4>();
                for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
                    *d = [s[2], s[1], s[0], 255];
                }
                any_non_zero_alpha = true;
            }
        }

        // Legacy Win32 GDI writers populate 32-bit BI_RGB with 0x00 in every alpha byte.
        if !any_non_zero_alpha {
            let (pixels, _) = rgba.as_chunks_mut::<4>();
            for px in pixels {
                px[3] = 255;
            }
        }
        return encode_rgba8_to_png(width, height, rgba);
    }

    // General fallback for indexed (1/4/8-bit), 16-bit, or BI_BITFIELDS DIBs via synthesized BMP file header.
    let clr_used =
        u32::from_le_bytes([dib_bytes[32], dib_bytes[33], dib_bytes[34], dib_bytes[35]]) as usize;
    let palette_entries = if bpp <= 8 {
        if clr_used > 0 {
            clr_used
        } else {
            1usize << usize::from(bpp)
        }
    } else {
        0
    };
    let mask_bytes = if header_size == 40 && compression == 3 {
        12usize
    } else if header_size == 40 && compression == 6 {
        16usize
    } else {
        0
    };
    let bf_off_bits = 14usize
        .saturating_add(header_size)
        .saturating_add(mask_bytes)
        .saturating_add(palette_entries.saturating_mul(4));
    let file_size = 14usize.saturating_add(dib_bytes.len());
    let mut bmp = Vec::with_capacity(file_size);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&(u32::try_from(file_size).ok()?).to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&(u32::try_from(bf_off_bits.min(file_size)).ok()?).to_le_bytes());
    bmp.extend_from_slice(dib_bytes);

    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DECODE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DECODE_DIMENSION);
    limits.max_alloc = Some(MAX_IMAGE_DECODE_ALLOC_BYTES);

    let mut reader = image::ImageReader::with_format(Cursor::new(&bmp), ImageFormat::Bmp);
    reader.limits(limits);
    let decoded = reader.decode().ok()?.into_rgba8();
    let (w, h) = (decoded.width(), decoded.height());
    encode_rgba8_to_png(w, h, decoded.into_raw())
}

/// Encodes PNG bytes into a standard 40-byte `BITMAPINFOHEADER` 32-bit bottom-up BGRA `CF_DIB` buffer.
pub fn encode_png_to_win32_dib(png_bytes: &[u8]) -> Result<Vec<u8>, PlatformError> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DECODE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DECODE_DIMENSION);
    limits.max_alloc = Some(MAX_IMAGE_DECODE_ALLOC_BYTES);

    let mut reader = image::ImageReader::new(Cursor::new(png_bytes))
        .with_guessed_format()
        .map_err(|err| PlatformError::Clipboard(format!("probe image format failed: {err}")))?;
    reader.limits(limits);
    let dyn_img = reader
        .decode()
        .map_err(|err| PlatformError::Clipboard(format!("decode png for DIB failed: {err}")))?;
    let width = dyn_img.width();
    let height = dyn_img.height();
    if !dimensions_within_decode_budget(width, height) {
        return Err(PlatformError::Clipboard(format!(
            "image dimensions {width}x{height} exceed clipboard budget"
        )));
    }
    let rgba = dyn_img.into_rgba8();
    let raw = rgba.as_raw();
    let row_bytes = (width as usize) * 4;
    let pixel_bytes = row_bytes * (height as usize);
    let mut dib = Vec::with_capacity(40 + pixel_bytes);

    // BITMAPINFOHEADER (40 bytes)
    dib.extend_from_slice(&40u32.to_le_bytes());
    dib.extend_from_slice(&(width as i32).to_le_bytes());
    dib.extend_from_slice(&(height as i32).to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&32u16.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    dib.extend_from_slice(&(pixel_bytes as u32).to_le_bytes());
    dib.extend_from_slice(&2835u32.to_le_bytes()); // ~72 DPI
    dib.extend_from_slice(&2835u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());

    for y in (0..(height as usize)).rev() {
        let src_row = &raw[y * row_bytes..(y + 1) * row_bytes];
        let (pixels, _) = src_row.as_chunks::<4>();
        for &[r, g, b, a] in pixels {
            dib.extend_from_slice(&[b, g, r, a]);
        }
    }
    Ok(dib)
}

/// Adaptive throttle state for Wayland pure-image clipboard polling.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WaylandImagePollThrottle {
    unchanged_image_probes: u32,
    ticks_since_image_probe: u32,
}

impl WaylandImagePollThrottle {
    pub const fn current_stride(&self) -> u32 {
        match self.unchanged_image_probes {
            0..=1 => 1,
            2..=5 => 3,
            _ => 6,
        }
    }

    pub fn should_probe_image_now(&mut self) -> bool {
        self.ticks_since_image_probe = self.ticks_since_image_probe.saturating_add(1);
        if self.ticks_since_image_probe >= self.current_stride() {
            self.ticks_since_image_probe = 0;
            true
        } else {
            false
        }
    }

    pub fn record_image_unchanged(&mut self) {
        self.unchanged_image_probes = self.unchanged_image_probes.saturating_add(1);
    }

    pub fn reset(&mut self) {
        self.unchanged_image_probes = 0;
        self.ticks_since_image_probe = 0;
    }
}

/// Returns `true` when a Wayland polling watcher must silently refresh its baseline snapshot.
pub const fn should_resync_wayland_baseline(
    was_paused: bool,
    seen_epoch: u64,
    current_epoch: u64,
) -> bool {
    was_paused || current_epoch != seen_epoch
}

/// Pure state tracker for event-driven Wayland clipboard watch streams (`wl-paste --watch`).
///
/// Unlike polling loops, an event stream wakes only when the compositor advertises a selection
/// change. Explicitly distinguishes a known-empty initial clipboard (`new_active(None, epoch)`)
/// from a paused startup (`new_paused(epoch)`) and tracks `CaptureGate::resume_baseline_epoch()`,
/// so:
/// 1. Active empty startup captures the user's first normal copy immediately;
/// 2. Events while paused never probe clipboard contents and mark the baseline stale;
/// 3. The first non-paused event after any pause window or `resume_baseline_epoch` advance only
///    silently re-establishes the baseline (returning `false`), preventing deferred `wl-paste`
///    pipe notifications from capturing content copied while paused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaylandWatchStreamTracker<S> {
    needs_baseline_resync: bool,
    seen_resume_epoch: u64,
    last_snapshot: Option<S>,
}

impl<S: PartialEq> WaylandWatchStreamTracker<S> {
    /// Initializes the stream tracker for an active (unpaused) watcher whose initial clipboard
    /// snapshot (`None` when the clipboard started empty) and `resume_baseline_epoch` are known.
    pub const fn new_active(initial_snapshot: Option<S>, initial_resume_epoch: u64) -> Self {
        Self {
            needs_baseline_resync: false,
            seen_resume_epoch: initial_resume_epoch,
            last_snapshot: initial_snapshot,
        }
    }

    /// Initializes the stream tracker for a watcher that starts while capture is paused (so the
    /// pre-existing clipboard contents were intentionally not probed).
    pub const fn new_paused(initial_resume_epoch: u64) -> Self {
        Self {
            needs_baseline_resync: true,
            seen_resume_epoch: initial_resume_epoch,
            last_snapshot: None,
        }
    }

    /// Processes one wake-up event from the event stream and returns `true` when the watcher
    /// should capture the live clipboard payload.
    pub fn on_stream_event<F>(
        &mut self,
        is_paused: bool,
        current_resume_epoch: u64,
        probe_snapshot: F,
    ) -> bool
    where
        F: FnOnce() -> Option<S>,
    {
        if is_paused {
            self.needs_baseline_resync = true;
            self.seen_resume_epoch = current_resume_epoch;
            self.last_snapshot = None;
            return false;
        }
        let must_resync =
            self.needs_baseline_resync || current_resume_epoch != self.seen_resume_epoch;
        self.seen_resume_epoch = current_resume_epoch;
        let next_snapshot = probe_snapshot();
        if must_resync {
            self.needs_baseline_resync = false;
            self.last_snapshot = next_snapshot;
            return false;
        }
        let changed = next_snapshot != self.last_snapshot;
        let has_content = next_snapshot.is_some();
        self.last_snapshot = next_snapshot;
        changed && has_content
    }
}

fn parse_mime_param(raw_param: &str) -> (&str, Option<&str>) {
    if let Some((k, v)) = raw_param.split_once('=') {
        let key = k.trim();
        let val = v.trim();
        let unquoted = val
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(val)
            .trim();
        (key, Some(unquoted))
    } else {
        (raw_param.trim(), None)
    }
}

fn normalize_mime_parts(raw: &str) -> (&str, Vec<(&str, Option<&str>)>) {
    let mut parts = raw.split(';').map(str::trim).filter(|s| !s.is_empty());
    let base = parts.next().unwrap_or("");
    let params = parts.map(parse_mime_param).collect();
    (base, params)
}

fn mime_param_equals(lhs: (&str, Option<&str>), rhs: (&str, Option<&str>)) -> bool {
    lhs.0.eq_ignore_ascii_case(rhs.0)
        && match (lhs.1, rhs.1) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            (None, None) => true,
            _ => false,
        }
}

fn has_utf8_incompatible_wide_charset(params: &[(&str, Option<&str>)]) -> bool {
    params.iter().any(|&(k, v)| {
        k.eq_ignore_ascii_case("charset")
            && v.is_some_and(|cs| {
                let lower = cs.to_ascii_lowercase();
                lower.starts_with("utf-16")
                    || lower.starts_with("utf16")
                    || lower.starts_with("ucs-2")
                    || lower.starts_with("utf-32")
                    || lower.starts_with("utf32")
            })
    })
}

/// Returns `true` when `advertised` matches `expected_mime` (ASCII case-insensitive), supporting
/// RFC 2045 parameter whitespace and quoted values (e.g. `text/plain; charset = "UTF-8"` matches
/// `text/plain;charset=utf-8`), while refusing to match wide UTF-16/UTF-32 charsets against
/// UTF-8/unparameterized text targets.
pub fn mime_matches_target(advertised: &str, expected_mime: &str) -> bool {
    let (adv_base, adv_params) = normalize_mime_parts(advertised);
    let (exp_base, exp_params) = normalize_mime_parts(expected_mime);
    if adv_base.is_empty() || exp_base.is_empty() || !adv_base.eq_ignore_ascii_case(exp_base) {
        return false;
    }
    if exp_params.is_empty() {
        if adv_base.len() >= 5
            && adv_base[..5].eq_ignore_ascii_case("text/")
            && has_utf8_incompatible_wide_charset(&adv_params)
        {
            return false;
        }
        return true;
    }
    exp_params
        .iter()
        .all(|&req| adv_params.iter().any(|&cand| mime_param_equals(cand, req)))
}

/// Returns all matching verbatim entries from `advertised` ordered by `preferred_candidates`
/// priority (preferring exact unparameterized matches before parameterized variants and preserving
/// exact server/compositor casing for X11 `XInternAtom` and Wayland `wl-paste --type`).
pub fn select_advertised_mimes_in_priority_order<'a>(
    advertised: &'a [String],
    preferred_candidates: &[&str],
) -> Vec<&'a str> {
    let mut ordered: Vec<&'a str> = Vec::new();
    for &candidate in preferred_candidates {
        let (exp_base, exp_params) = normalize_mime_parts(candidate);
        if exp_base.is_empty() {
            continue;
        }
        if exp_params.is_empty() {
            for f in advertised {
                let (adv_base, adv_params) = normalize_mime_parts(f);
                if adv_params.is_empty()
                    && adv_base.eq_ignore_ascii_case(exp_base)
                    && !ordered.contains(&f.as_str())
                {
                    ordered.push(f.as_str());
                }
            }
        }
        for f in advertised {
            if mime_matches_target(f, candidate) && !ordered.contains(&f.as_str()) {
                ordered.push(f.as_str());
            }
        }
    }
    ordered
}

/// Selects the highest-priority original advertised MIME/target string matching
/// `preferred_candidates`, preserving exact server/compositor casing and parameters for X11
/// `XInternAtom` and Wayland `wl-paste --type`.
pub fn select_advertised_mime<'a>(
    advertised: &'a [String],
    preferred_candidates: &[&str],
) -> Option<&'a str> {
    select_advertised_mimes_in_priority_order(advertised, preferred_candidates)
        .into_iter()
        .next()
}

/// Default single-property chunk ceiling (`200 KiB`) for X11 `CLIPBOARD` selection writes,
/// staying strictly below the 256 KiB baseline X11 maximum request size so large PNG/rich-text
/// payloads switch to ICCCM `INCR` incremental transfer instead of failing with `BadLength`.
pub const X11_INCR_WRITE_CHUNK_BYTES: usize = 200 * 1024;

/// Pure ICCCM `INCR` write-side state machine slicing large X11 selection payloads into bounded
/// property chunks terminated by an empty (`&[]`) sentinel chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct X11IncrWriteTransfer {
    payload: Vec<u8>,
    offset: usize,
    chunk_size: usize,
    finished: bool,
}

impl X11IncrWriteTransfer {
    /// Returns `true` when `payload_len` exceeds `chunk_size` and must be transferred via `INCR`.
    pub const fn needs_incr(payload_len: usize, chunk_size: usize) -> bool {
        chunk_size > 0 && payload_len > chunk_size
    }

    /// Creates a new incremental transfer state over `payload` with the given positive `chunk_size`.
    pub fn new(payload: Vec<u8>, chunk_size: usize) -> Self {
        Self {
            payload,
            offset: 0,
            chunk_size: chunk_size.max(1),
            finished: false,
        }
    }

    /// Advertised lower-bound byte length carried by the initial `INCR` property value.
    pub fn total_bytes(&self) -> usize {
        self.payload.len()
    }

    /// Returns the next property chunk slice to send on `PropertyDelete`, ending with one final
    /// empty slice (`Some(&[])`) before returning `None`.
    pub fn next_chunk(&mut self) -> Option<&[u8]> {
        if self.finished {
            return None;
        }
        if self.offset >= self.payload.len() {
            self.finished = true;
            return Some(&[]);
        }
        let end = self
            .offset
            .saturating_add(self.chunk_size)
            .min(self.payload.len());
        let slice = &self.payload[self.offset..end];
        self.offset = end;
        Some(slice)
    }

    /// Returns `true` after the terminating empty chunk has been emitted.
    pub const fn is_finished(&self) -> bool {
        self.finished
    }
}

/// Returns `true` when the X11 `CLIPBOARD` selection owner window changed between the start and
/// end of a multi-target read transaction, indicating a torn cross-application read.
pub const fn is_x11_selection_owner_torn(owner_before: u64, owner_after: u64) -> bool {
    owner_before != 0 && owner_before != owner_after
}

/// Selects relevant canonical MIME categories to probe from an advertised Wayland format list.
pub fn collect_wayland_probe_mimes(formats: &[String]) -> Vec<&'static str> {
    let mut selected = Vec::with_capacity(5);
    if select_advertised_mime(formats, &["text/uri-list"]).is_some() {
        selected.push("text/uri-list");
    }
    if select_advertised_mime(
        formats,
        &["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"],
    )
    .is_some()
    {
        selected.push("text/plain");
    }
    if select_advertised_mime(formats, &["text/html"]).is_some() {
        selected.push("text/html");
    }
    if select_advertised_mime(formats, &["text/rtf"]).is_some() {
        selected.push("text/rtf");
    } else if select_advertised_mime(formats, &["application/rtf"]).is_some() {
        selected.push("application/rtf");
    }
    if select_advertised_mime(formats, &["image/png"]).is_some() {
        selected.push("image/png");
    }
    selected
}

/// Computes an order-invariant SHA-256 digest over an advertised clipboard format list.
pub fn compute_wayland_formats_hash(formats: &[String]) -> Option<[u8; 32]> {
    if formats.is_empty() {
        return None;
    }
    let mut sorted_formats: Vec<&str> = formats.iter().map(String::as_str).collect();
    sorted_formats.sort_unstable();
    sorted_formats.dedup();

    let mut hasher = Sha256::new();
    hasher.update(b"formats:");
    for fmt in sorted_formats {
        hasher.update((fmt.len() as u64).to_le_bytes());
        hasher.update(fmt.as_bytes());
    }
    Some(hasher.finalize().into())
}

fn update_sampled_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    if bytes.len() <= WAYLAND_SAMPLE_THRESHOLD {
        hasher.update(bytes);
        return;
    }
    let mid_start = bytes.len() / 2 - WAYLAND_SAMPLE_SLICE / 2;
    let tail_start = bytes.len() - WAYLAND_SAMPLE_SLICE;
    hasher.update(&bytes[..WAYLAND_SAMPLE_SLICE]);
    hasher.update(&bytes[mid_start..mid_start + WAYLAND_SAMPLE_SLICE]);
    hasher.update(&bytes[tail_start..]);
}

/// Computes a sampled SHA-256 change fingerprint across advertised formats and probed buffers.
pub fn compute_wayland_probe_fingerprint(
    formats: &[String],
    buffers: &[(&str, &[u8])],
) -> Option<[u8; 32]> {
    let formats_hash = compute_wayland_formats_hash(formats)?;

    let mut hasher = Sha256::new();
    hasher.update(b"formats_digest:");
    hasher.update(formats_hash);
    hasher.update(b"payloads:");
    for (mime, bytes) in buffers {
        hasher.update((mime.len() as u64).to_le_bytes());
        hasher.update(mime.as_bytes());
        update_sampled_bytes(&mut hasher, bytes);
    }
    Some(hasher.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::html_codec::MAX_CLIP_TEXT_BYTES;

    fn make_synthetic_png_with_ihdr(width: u32, height: u32, extra_payload: &[u8]) -> Vec<u8> {
        let mut raw = Vec::with_capacity(33 + extra_payload.len());
        raw.extend_from_slice(PNG_MAGIC_HEADER);
        raw.extend_from_slice(&13u32.to_be_bytes());
        raw.extend_from_slice(b"IHDR");
        raw.extend_from_slice(&width.to_be_bytes());
        raw.extend_from_slice(&height.to_be_bytes());
        raw.extend_from_slice(&[8, 6, 0, 0, 0]);
        raw.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        raw.extend_from_slice(extra_payload);
        raw
    }

    #[test]
    fn native_png_passthrough_and_bomb_guard_behave_accurately() {
        let original = make_synthetic_png_with_ihdr(1920, 1080, b"exact-original-chunk-sentinel");
        let expected_bytes = original.clone();
        let mut fallback_called = false;
        let resolved = resolve_clipboard_image_payload(Some(original), || {
            fallback_called = true;
            None
        });
        assert!(!fallback_called);
        let expected_payload = ClipboardPayload::Image {
            png_bytes: expected_bytes,
            width: 1920,
            height: 1080,
        };
        let expected_hash = payload_hash(&expected_payload);
        assert_eq!(resolved, Some((expected_payload, expected_hash)));

        let bomb_mp = make_synthetic_png_with_ihdr(6_000, 5_000, b"tiny-compressed-bomb");
        let mut bomb_fallback = false;
        assert!(
            resolve_clipboard_image_payload(Some(bomb_mp), || {
                bomb_fallback = true;
                None
            })
            .is_none()
        );
        assert!(!bomb_fallback);
    }

    #[test]
    fn oversized_text_budget_and_deferred_word_link_object_guards_hold() {
        let outcome = resolve_clipboard_text_or_image_payload(
            Some("你好世界😀".to_owned()),
            Some("<table><tr><td>oversized-html-table</td></tr></table>".to_owned()),
            Some(r"{\rtf1\ansi oversized-rtf-document-content}".to_owned()),
            false,
            false,
            10,
            || None,
        );
        let expected_payload = ClipboardPayload::Text {
            plain: "你好世".to_owned(),
        };
        let expected_hash = payload_hash(&expected_payload);
        assert_eq!(
            outcome,
            ClipboardReadOutcome::Captured(expected_payload, expected_hash)
        );

        let mut image_reader_called = false;
        let deferred = resolve_clipboard_text_or_image_payload(
            None,
            None,
            None,
            true,
            true,
            MAX_CLIP_TEXT_BYTES,
            || {
                image_reader_called = true;
                None
            },
        );
        assert!(!image_reader_called);
        assert_eq!(deferred, ClipboardReadOutcome::Skipped);
    }

    #[test]
    fn im_file_promotion_and_local_image_loading_work() {
        let single_file_uri = ClipboardPayload::Files {
            paths: vec!["file:///C:/Users/Demo/Lark/%E6%88%AA%E5%9B%BE%2001.webp".to_owned()],
        };
        assert_eq!(
            single_image_file_path_from_payload(&single_file_uri),
            Some(PathBuf::from("C:/Users/Demo/Lark/截图 01.webp"))
        );

        let dir =
            std::env::temp_dir().join(format!("cbx-plat-img-file-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let jpg_path = dir.join("chat_photo.jpg");
        let img = image::RgbImage::from_pixel(12, 8, image::Rgb([40, 120, 240]));
        assert!(img.save_with_format(&jpg_path, ImageFormat::Jpeg).is_ok());
        let loaded = load_image_file_as_png_with_dims(&jpg_path);
        assert!(loaded.is_some());
        if let Some((png_bytes, w, h)) = loaded {
            assert!(png_bytes.starts_with(PNG_MAGIC_HEADER));
            assert_eq!((w, h), (12, 8));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wayland_fingerprint_and_throttle_detect_changes_cleanly() {
        let formats = vec!["image/png".to_owned()];
        let fp_a = compute_wayland_probe_fingerprint(&formats, &[("image/png", b"png-1")]);
        let fp_b = compute_wayland_probe_fingerprint(&formats, &[("image/png", b"png-2")]);
        assert_ne!(fp_a, fp_b);

        let mut throttle = WaylandImagePollThrottle::default();
        assert_eq!(throttle.current_stride(), 1);
        assert!(throttle.should_probe_image_now());
        throttle.record_image_unchanged();
        assert!(throttle.should_probe_image_now());
        throttle.record_image_unchanged();
        assert_eq!(throttle.current_stride(), 3);
        assert!(!throttle.should_probe_image_now());
        throttle.reset();
        assert_eq!(throttle.current_stride(), 1);
        assert!(should_resync_wayland_baseline(false, 2, 3));
    }

    #[test]
    fn html_only_clipboard_backfills_visible_plain_text_without_breaking_image_shells() {
        let cf_html = concat!(
            "Version:0.9\r\n",
            "StartHTML:0000000105\r\n",
            "EndHTML:0000000280\r\n",
            "StartFragment:0000000141\r\n",
            "EndFragment:0000000250\r\n",
            "<html><body><!--StartFragment--><p>Hello <b>HTML</b></p><div>Row &amp; 2</div><!--EndFragment--></body></html>"
        );
        let outcome = resolve_clipboard_text_or_image_payload(
            None,
            Some(cf_html.to_owned()),
            None,
            false,
            false,
            MAX_CLIP_TEXT_BYTES,
            || None,
        );
        let expected_payload = ClipboardPayload::RichText {
            plain: "Hello HTML\nRow & 2".to_owned(),
            html: Some(cf_html.to_owned()),
            rtf: None,
        };
        let expected_hash = payload_hash(&expected_payload);
        assert_eq!(
            outcome,
            ClipboardReadOutcome::Captured(expected_payload, expected_hash)
        );

        // Browser "Copy Image" carries a single <img> HTML shell without plain text; must still read image.
        let img_bytes = make_synthetic_png_with_ihdr(64, 64, b"img");
        let expected_img = ClipboardPayload::Image {
            png_bytes: img_bytes.clone(),
            width: 64,
            height: 64,
        };
        let expected_img_hash = payload_hash(&expected_img);
        let img_outcome = resolve_clipboard_text_or_image_payload(
            None,
            Some("<html><body><img src=\"https://cdn.example.com/a.png\" alt=\"pic\"/></body></html>".to_owned()),
            None,
            true,
            false,
            MAX_CLIP_TEXT_BYTES,
            || Some((expected_img.clone(), expected_img_hash.clone())),
        );
        assert_eq!(
            img_outcome,
            ClipboardReadOutcome::Captured(expected_img, expected_img_hash)
        );
    }

    #[test]
    fn unc_network_paths_skip_synchronous_disk_metadata_and_file_promotion() {
        for raw_unc in [
            r"\\nas-offline\design\banner.png",
            r"\\?\UNC\nas-offline\design\banner.png",
            "//nas-offline/design/banner.png",
            "file://nas-offline/design/banner.png",
        ] {
            let files_payload = ClipboardPayload::Files {
                paths: vec![raw_unc.to_owned()],
            };
            assert!(
                single_image_file_path_from_payload(&files_payload).is_none(),
                "expected UNC Files payload to skip synchronous local path promotion: {raw_unc}"
            );
            let text_payload = ClipboardPayload::Text {
                plain: raw_unc.to_owned(),
            };
            assert!(
                single_image_file_path_from_payload(&text_payload).is_none(),
                "expected UNC Text payload to skip synchronous is_file probe: {raw_unc}"
            );
            assert!(
                load_image_file_as_png_with_dims(Path::new(raw_unc)).is_none(),
                "expected UNC Path to skip synchronous fs::metadata probe: {raw_unc}"
            );
        }
    }

    #[test]
    fn win32_dib_png_roundtrip_and_zero_alpha_gdi_healing_behave_accurately() {
        // 1. Roundtrip translucent RGBA8 PNG -> CF_DIB -> PNG preserves exact pixel values & alpha.
        let mut img = image::RgbaImage::new(4, 3);
        img.put_pixel(0, 0, image::Rgba([220, 40, 90, 128]));
        img.put_pixel(3, 2, image::Rgba([10, 200, 150, 255]));
        let mut cursor = Cursor::new(Vec::new());
        assert!(img.write_to(&mut cursor, ImageFormat::Png).is_ok());
        let src_png = cursor.into_inner();

        let dib = encode_png_to_win32_dib(&src_png).unwrap_or_default();
        assert!(!dib.is_empty());
        let (roundtrip_png, w, h) = decode_win32_dib_to_png(&dib).unwrap_or_default();
        assert_eq!((w, h), (4, 3));
        let decoded = image::load_from_memory(&roundtrip_png)
            .ok()
            .map(|d| d.into_rgba8());
        assert!(decoded.is_some());
        if let Some(rgba) = decoded {
            assert_eq!(*rgba.get_pixel(0, 0), image::Rgba([220, 40, 90, 128]));
            assert_eq!(*rgba.get_pixel(3, 2), image::Rgba([10, 200, 150, 255]));
        }

        // 2. Legacy GDI 32-bit BI_RGB with all-zero alpha channel heals to opaque 255.
        let mut gdi_dib = dib;
        let (bgra_pixels, _) = gdi_dib[40..].as_chunks_mut::<4>();
        for px in bgra_pixels {
            px[3] = 0;
        }
        let (healed_png, _, _) = decode_win32_dib_to_png(&gdi_dib).unwrap_or_default();
        if let Ok(healed) = image::load_from_memory(&healed_png) {
            assert_eq!(healed.into_rgba8().get_pixel(0, 0)[3], 255);
        }
    }

    #[test]
    fn counterexample_win32_32bit_bi_bitfields_v1_and_dibv5_preserve_translucent_alpha() {
        fn build_bgra_bitfields_dib(header_size: u32, px: [u8; 4]) -> Vec<u8> {
            let extra_masks = if header_size == 40 { 12usize } else { 0usize };
            let mut buf = vec![0u8; (header_size as usize) + extra_masks + 4];
            buf[0..4].copy_from_slice(&header_size.to_le_bytes());
            buf[4..8].copy_from_slice(&1i32.to_le_bytes());
            buf[8..12].copy_from_slice(&(-1i32).to_le_bytes()); // top-down 1x1
            buf[12..14].copy_from_slice(&1u16.to_le_bytes());
            buf[14..16].copy_from_slice(&32u16.to_le_bytes());
            buf[16..20].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
            buf[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes());
            buf[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes());
            buf[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
            if header_size >= 56 {
                buf[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes());
            }
            let px_off = (header_size as usize) + extra_masks;
            buf[px_off..px_off + 4].copy_from_slice(&px);
            buf
        }

        // BGRA [B=30, G=140, R=250, A=96] -> RGBA [250, 140, 30, 96]
        for hdr in [40u32, 108u32, 124u32] {
            let dib = build_bgra_bitfields_dib(hdr, [30, 140, 250, 96]);
            let (png, w, h) = decode_win32_dib_to_png(&dib).unwrap_or_default();
            assert_eq!((w, h), (1, 1), "header_size={hdr}");
            let rgba = image::load_from_memory(&png).ok().map(|d| d.into_rgba8());
            assert_eq!(
                rgba.as_ref().map(|img| *img.get_pixel(0, 0)),
                Some(image::Rgba([250, 140, 30, 96])),
                "alpha or channels corrupted for header_size={hdr}"
            );
        }
    }
}
