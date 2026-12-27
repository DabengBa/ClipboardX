//! Windows Win32 native clipboard backend (`ClipboardBackend`) with zero third-party clipboard crate.
//!
//! Provides dedicated `HWND_MESSAGE` owner windows for non-null `OpenClipboard(Some(hwnd))`,
//! `AddClipboardFormatListener` (`WM_CLIPBOARDUPDATE`) event-driven watching with burst coalescing,
//! password-manager privacy marker evaluation (`PresenceOnly` vs `DWORD == 0`), stale `CF_HDROP`
//! filtering (while bypassing blocking SMB/UNC network probes), single-lock atomic text/HTML/RTF/LCID
//! snapshots, single-lock dual-channel `"PNG"` + `CF_DIB` + staged `CF_HDROP` image writes, and
//! single-lock budget-bounded custom registered format (`>= 0xC000`) capture and batch write-back.

use std::path::Path;
#[cfg(target_os = "windows")]
use std::sync::Arc;

use cbx_domain::{ClipboardEventHandler, ClipboardPayload, ClipboardWriteBatch, PlatformError};
use cbx_platform_shared::is_network_unc_path;
#[cfg(target_os = "windows")]
use cbx_platform_shared::{
    AtomicTextSnapshotResult, ClipboardWriteReceipt, execute_suppressed_clear,
    execute_suppressed_write, execute_suppressed_write_batch,
};
use cbx_platform_shared::{
    CaptureGate, ClipboardBackend, ClipboardWatchSubscription, ForegroundWindowProbe,
    SelfWriteSuppressor,
};

/// Windows native implementation of [`ClipboardBackend`].
#[derive(Debug, Default, Clone, Copy)]
pub struct WinClipboardBackend;

impl WinClipboardBackend {
    pub const fn new() -> Self {
        Self
    }
}

/// Decodes a 4-byte little-endian `DWORD` prefix from a clipboard memory buffer.
#[cfg(test)]
fn decode_le_dword(raw: &[u8]) -> Option<u32> {
    let &[b0, b1, b2, b3, ..] = raw else {
        return None;
    };
    Some(u32::from_le_bytes([b0, b1, b2, b3]))
}

/// Decodes a Win32 `CF_UNICODETEXT` byte buffer up to the first NUL UTF-16 code unit,
/// returning both the raw pre-NUL UTF-16LE bytes and the decoded UTF-8 string.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn decode_win32_utf16le_nul_terminated(raw: &[u8]) -> (Vec<u8>, String) {
    let (pairs, _) = raw.as_chunks::<2>();
    let mut units = Vec::with_capacity(pairs.len());
    let mut raw_le = Vec::with_capacity(pairs.len() * 2);
    for pair in pairs {
        let unit = u16::from_le_bytes(*pair);
        if unit == 0 {
            break;
        }
        units.push(unit);
        raw_le.extend_from_slice(pair);
    }
    (raw_le, String::from_utf16_lossy(&units))
}

/// Resolves the authoritative clipboard sequence number observed across an exclusive `OpenClipboard`
/// lock. While the calling thread holds the Win32 clipboard open, external processes cannot replace
/// the clipboard; a sequence advance (`seq_before != seq_after`) indicates legitimate delayed
/// rendering (`WM_RENDERFORMAT`) completing in place, so the latest non-zero sequence is adopted.
#[cfg(any(target_os = "windows", test))]
pub(crate) const fn resolve_locked_clipboard_sequence(
    seq_before: u32,
    seq_after: u32,
) -> Option<u64> {
    if seq_after != 0 {
        Some(seq_after as u64)
    } else if seq_before != 0 {
        Some(seq_before as u64)
    } else {
        None
    }
}

/// Decodes a NUL-terminated UTF-8 Win32 clipboard buffer (`HTML Format` / `Rich Text Format`).
#[cfg(any(target_os = "windows", test))]
pub(crate) fn decode_win32_nul_terminated_utf8(raw: &[u8]) -> String {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    String::from_utf8_lossy(&raw[..end]).into_owned()
}

/// Extracts a Windows drive root (`"C:\\"`) from an absolute drive-letter path (stripping any
/// `\\?\` verbatim prefix) for `GetDriveTypeW` classification.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn extract_windows_drive_root(path: &str) -> Option<[u16; 4]> {
    let stripped = path.strip_prefix(r"\\?\").unwrap_or(path);
    let bytes = stripped.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = bytes[0].to_ascii_uppercase();
        Some([u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0])
    } else {
        None
    }
}

fn is_image_probe_candidate(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "tif" | "tiff"
            )
        })
}

#[cfg(target_os = "windows")]
fn should_probe_hdrop_path_existence(path: &str) -> bool {
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_RAMDISK: u32 = 6;

    if !is_image_probe_candidate(path) {
        return false;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDriveTypeW(lp_root_path_name: *const u16) -> u32;
    }

    if is_network_unc_path(path) {
        return false;
    }
    let Some(root) = extract_windows_drive_root(path) else {
        return true;
    };
    // SAFETY: `root` is a NUL-terminated 4-element UTF-16 drive root (`"X:\\\0"`).
    let drive_type = unsafe { GetDriveTypeW(root.as_ptr()) };
    matches!(drive_type, DRIVE_FIXED | DRIVE_RAMDISK)
}

#[cfg(not(target_os = "windows"))]
fn should_probe_hdrop_path_existence(path: &str) -> bool {
    is_image_probe_candidate(path) && !is_network_unc_path(path)
}

/// Filters `CF_HDROP` paths outside the `OpenClipboard` lock so ephemeral screenshot temp files
/// already deleted by tools like PixPin are dropped (falling through to in-memory PNG/DIB image
/// capture), while remote UNC shares and mapped network/removable drives skip synchronous
/// `exists()` probes so unreachable hosts never stall the clipboard listener.
pub fn filter_valid_hdrop_paths(paths: Vec<String>) -> Vec<String> {
    let mut probe_budget: usize = 16;
    paths
        .into_iter()
        .filter(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return false;
            }
            if !should_probe_hdrop_path_existence(trimmed) {
                return true;
            }
            if probe_budget == 0 {
                return true;
            }
            probe_budget -= 1;
            Path::new(trimmed).exists()
        })
        .collect()
}

/// Encodes a file path list into a standard 20-byte wide `DROPFILES` (`CF_HDROP`) buffer.
pub fn encode_win32_dropfiles_wide(paths: &[String]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(24 + paths.len() * 64);
    buf.extend_from_slice(&20u32.to_le_bytes()); // pFiles = sizeof(DROPFILES)
    buf.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    buf.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    buf.extend_from_slice(&0u32.to_le_bytes()); // fNC = FALSE
    buf.extend_from_slice(&1u32.to_le_bytes()); // fWide = TRUE (UTF-16LE)

    let mut wrote_any = false;
    for path in paths {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            continue;
        }
        wrote_any = true;
        for unit in trimmed.encode_utf16() {
            if unit != 0 {
                buf.extend_from_slice(&unit.to_le_bytes());
            }
        }
        buf.extend_from_slice(&0u16.to_le_bytes());
    }
    if !wrote_any {
        buf.extend_from_slice(&0u16.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes()); // Final double-NUL terminator
    buf
}

#[cfg(target_os = "windows")]
mod win_native {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;
    use windows::Win32::System::DataExchange::GetClipboardOwner;
    use zeroize::Zeroizing;

    use cbx_domain::{
        CapturedNativeFormat, ClipboardEventHandler, ClipboardPayload, ClipboardSensitivity,
        ClipboardWriteBatch, PlatformError,
    };
    use cbx_platform_shared::{
        AtomicClipboardTextSnapshot, AtomicTextSnapshotResult, CaptureGate, ClipboardBackend,
        ClipboardReadOutcome, ClipboardSequenceTracker, ClipboardWatchSubscription,
        ClipboardWriteReceipt, ForegroundWindowProbe, MAX_CLIP_TEXT_BYTES, NativeChangeProcessor,
        NativeClipboardProbe, OWNED_CONFIDENTIAL_CLIPBOARD_FORMAT, RawClipboardData,
        SelfWriteSuppressor, classify_raw_clipboard_data, decode_win32_dib_to_png,
        encode_png_to_win32_dib, is_windows_confidential_format_value, sleep_interruptible,
        wrap_windows_cf_html,
    };
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::System::DataExchange::{
        AddClipboardFormatListener, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
        IsClipboardFormatAvailable, RemoveClipboardFormatListener,
    };
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, KillTimer, MSG, PM_REMOVE, PeekMessageW, PostMessageW,
        SetTimer, TranslateMessage, WM_CLIPBOARDUPDATE, WM_QUIT, WM_TIMER,
    };

    use super::{
        decode_win32_nul_terminated_utf8, decode_win32_utf16le_nul_terminated,
        encode_win32_dropfiles_wide, filter_valid_hdrop_paths, resolve_locked_clipboard_sequence,
    };
    use crate::ffi::win32_clip::{
        CF_DIB_ID, CF_DIBV5_ID, CF_HDROP_ID, CF_LOCALE_ID, CF_TEXT_ID, CF_UNICODETEXT_ID,
        ClipboardOpenGuard, OwnedMessageWindow, cached_custom_formats, cached_privacy_formats,
        check_confidential_unlocked, collect_native_raw_formats_unlocked,
        decode_win32_ansi_text_nul_terminated, enumerate_clipboard_format_names_unlocked,
        read_clipboard_bytes_unlocked, read_clipboard_dword_unlocked, register_format_id,
        set_clipboard_bytes_unlocked, write_confidential_markers_unlocked,
        write_registered_native_formats_unlocked,
    };

    const WIN32_COALESCE_DELAY_MS: u64 = 90;
    const WIN32_SEQ_WATCHDOG_TIMER_ID: usize = 0xCB01;
    const WIN32_SEQ_WATCHDOG_INTERVAL_MS: u32 = 600;
    const WIN32_FAILED_SEQ_MAX_RETRIES: u8 = 5;
    const MAX_CLIP_IMAGE_RAW_BYTES: usize = 64 * 1024 * 1024;

    fn owned_confidential_format() -> u32 {
        static FORMAT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        *FORMAT.get_or_init(|| register_format_id(OWNED_CONFIDENTIAL_CLIPBOARD_FORMAT))
    }

    fn has_owned_confidential_marker() -> bool {
        let format = owned_confidential_format();
        // SAFETY: A read-only Win32 clipboard format availability query.
        format != 0 && unsafe { IsClipboardFormatAvailable(format).is_ok() }
    }

    #[cfg(test)]
    pub(super) fn cached_privacy_formats_counts() -> (usize, usize, bool) {
        let formats = cached_privacy_formats();
        let all_non_zero = formats
            .presence_only
            .iter()
            .chain(formats.dword_flags.iter())
            .all(|&(_, id)| id != 0);
        (
            formats.presence_only.len(),
            formats.dword_flags.len(),
            all_non_zero,
        )
    }

    /// Reads raw `CF_HDROP` file paths inside an already-opened Win32 clipboard session without
    /// performing any blocking disk I/O (existence filtering runs strictly after `CloseClipboard`).
    ///
    /// # Safety
    /// The calling thread must currently hold the Win32 clipboard open via `OpenClipboard`.
    unsafe fn read_hdrop_paths_unlocked() -> Vec<String> {
        // SAFETY: Caller holds clipboard open; handle is owned by the system clipboard.
        let Ok(handle) = (unsafe { GetClipboardData(CF_HDROP_ID) }) else {
            return Vec::new();
        };
        if handle.0.is_null() {
            return Vec::new();
        }
        let hdrop = HDROP(handle.0);
        // SAFETY: `0xFFFF_FFFF` queries the number of dropped files in `hdrop`.
        let count = unsafe { DragQueryFileW(hdrop, u32::MAX, None) };
        if count == 0 || count > 4_096 {
            return Vec::new();
        }
        let mut paths = Vec::with_capacity(count as usize);
        let mut total_units: usize = 0;
        for idx in 0..count {
            // SAFETY: Passing `None` queries the required character count (excluding NUL).
            let char_len = unsafe { DragQueryFileW(hdrop, idx, None) };
            if char_len == 0 || char_len > 32_768 {
                continue;
            }
            total_units = total_units.saturating_add(char_len as usize);
            if total_units > 1_048_576 {
                break;
            }
            let mut wide = vec![0u16; (char_len as usize) + 1];
            // SAFETY: `wide` is sized to `char_len + 1` UTF-16 code units.
            let copied = unsafe { DragQueryFileW(hdrop, idx, Some(&mut wide)) };
            if copied > 0 && (copied as usize) < wide.len() {
                let path_str = String::from_utf16_lossy(&wide[..copied as usize]);
                if !path_str.trim().is_empty() {
                    paths.push(path_str);
                }
            }
        }
        paths
    }

    /// Reads an atomic text/HTML/RTF/locale snapshot from an already-opened Win32 clipboard.
    ///
    /// # Safety
    /// The calling thread must currently hold the Win32 clipboard open via `OpenClipboard`.
    unsafe fn read_atomic_text_unlocked(
        seq_before: u32,
        max_bytes: usize,
    ) -> AtomicClipboardTextSnapshot {
        let mut snapshot = AtomicClipboardTextSnapshot {
            sequence: (seq_before != 0).then_some(u64::from(seq_before)),
            ..AtomicClipboardTextSnapshot::default()
        };
        let custom = cached_custom_formats();

        // SAFETY: Clipboard is open on the current thread throughout this block.
        unsafe {
            if IsClipboardFormatAvailable(CF_UNICODETEXT_ID).is_ok() {
                let utf16_cap = max_bytes.saturating_mul(2).saturating_add(4);
                if let Some(raw_bytes) =
                    read_clipboard_bytes_unlocked(CF_UNICODETEXT_ID, utf16_cap, false)
                {
                    let (raw_le, plain) = decode_win32_utf16le_nul_terminated(&raw_bytes);
                    snapshot.plain_utf16_le_bytes = Some(raw_le);
                    snapshot.plain_text = Some(plain);
                }
            }
            if snapshot
                .plain_text
                .as_deref()
                .is_none_or(|text| text.is_empty())
                && IsClipboardFormatAvailable(CF_TEXT_ID).is_ok()
                && let Some(raw_ansi) =
                    read_clipboard_bytes_unlocked(CF_TEXT_ID, max_bytes.saturating_add(1), false)
            {
                let (raw_le, plain) = decode_win32_ansi_text_nul_terminated(&raw_ansi);
                if !plain.is_empty() {
                    snapshot.plain_utf16_le_bytes = Some(raw_le);
                    snapshot.plain_text = Some(plain);
                }
            }
            if custom.html_id != 0
                && IsClipboardFormatAvailable(custom.html_id).is_ok()
                && let Some(raw_html) =
                    read_clipboard_bytes_unlocked(custom.html_id, max_bytes, true)
            {
                let html = decode_win32_nul_terminated_utf8(&raw_html);
                if !html.is_empty() {
                    snapshot.html_raw = Some(html);
                }
            }
            if custom.rtf_id != 0
                && IsClipboardFormatAvailable(custom.rtf_id).is_ok()
                && let Some(raw_rtf) = read_clipboard_bytes_unlocked(custom.rtf_id, max_bytes, true)
            {
                let rtf = decode_win32_nul_terminated_utf8(&raw_rtf);
                if !rtf.is_empty() {
                    snapshot.rtf_raw = Some(rtf);
                }
            }
            if IsClipboardFormatAvailable(CF_LOCALE_ID).is_ok() {
                snapshot.locale_lcid = read_clipboard_dword_unlocked(CF_LOCALE_ID);
            }
        }
        snapshot
    }

    pub(super) fn sequence_number() -> Option<u64> {
        // SAFETY: `GetClipboardSequenceNumber` is a lock-free, thread-safe Win32 query.
        let seq = unsafe { GetClipboardSequenceNumber() };
        if seq == 0 { None } else { Some(u64::from(seq)) }
    }

    pub(super) fn has_confidential_marker() -> bool {
        let formats = cached_privacy_formats();
        for &(name, fmt_id) in &formats.presence_only {
            // SAFETY: `IsClipboardFormatAvailable` is a lock-free Win32 query.
            if unsafe { IsClipboardFormatAvailable(fmt_id).is_ok() }
                && is_windows_confidential_format_value(name, None)
            {
                return true;
            }
        }
        let any_dword_present = formats.dword_flags.iter().any(|&(_, fmt_id)| {
            // SAFETY: `IsClipboardFormatAvailable` is a lock-free Win32 query.
            unsafe { IsClipboardFormatAvailable(fmt_id).is_ok() }
        });
        if !any_dword_present {
            return false;
        }
        let Some(_guard) = ClipboardOpenGuard::open() else {
            return false;
        };
        // SAFETY: `_guard` holds the clipboard open with a valid thread message HWND.
        unsafe { check_confidential_unlocked() }
    }

    pub(super) fn read_atomic_text_snapshot(max_bytes: usize) -> AtomicTextSnapshotResult {
        let Some(_guard) = ClipboardOpenGuard::open() else {
            return AtomicTextSnapshotResult::RetryableFailure;
        };
        // SAFETY: Lock-free sequence query before reading formats.
        let seq_before = unsafe { GetClipboardSequenceNumber() };
        // SAFETY: `_guard` holds the Win32 clipboard open.
        let mut snapshot = unsafe { read_atomic_text_unlocked(seq_before, max_bytes) };
        // SAFETY: Lock-free sequence query after reading formats (may advance during `WM_RENDERFORMAT`).
        let seq_after = unsafe { GetClipboardSequenceNumber() };
        snapshot.sequence = resolve_locked_clipboard_sequence(seq_before, seq_after);
        AtomicTextSnapshotResult::Snapshot(snapshot)
    }

    fn probe_transaction_with_optional_hwnd(
        explicit_hwnd: Option<HWND>,
        check_confidential: bool,
        collect_native_raw: bool,
        source_app_name: Option<&str>,
        source_app_id: Option<&str>,
    ) -> NativeClipboardProbe {
        let guard = match explicit_hwnd {
            Some(hwnd) => ClipboardOpenGuard::open_with_hwnd(hwnd),
            None => ClipboardOpenGuard::open(),
        };
        let Some(clip_guard) = guard else {
            return NativeClipboardProbe::Busy("Win32 OpenClipboard contended".to_owned());
        };

        // SAFETY: `clip_guard` holds the Win32 clipboard open on this thread.
        let seq_before = unsafe { GetClipboardSequenceNumber() };
        // SAFETY: `clip_guard` holds the clipboard open.
        let os_confidential = unsafe { check_confidential_unlocked() };
        if has_owned_confidential_marker() || (check_confidential && os_confidential) {
            return NativeClipboardProbe::ConfidentialBlocked;
        }

        // Three-stage single-lock extraction:
        // 1. Side-effect-free format enumeration;
        // 2. Canonical payload extraction (files, text, HTML, RTF, PNG/DIB);
        // 3. Budget-bounded custom registered format capture (`>= 0xC000`) last so delayed
        //    rendering of custom formats cannot stall or preempt canonical text/image reads.
        let (
            formats,
            native_formats,
            deferred_word_link,
            files,
            mut atomic_text,
            native_png,
            raw_dib,
        ) = {
            // SAFETY: `clip_guard` holds the Win32 clipboard open on this thread throughout this block.
            unsafe {
                let (formats, custom_candidates) =
                    enumerate_clipboard_format_names_unlocked(collect_native_raw);
                let deferred_word_link =
                    cbx_platform_shared::has_deferred_word_link_formats(&formats);
                let files = if IsClipboardFormatAvailable(CF_HDROP_ID).is_ok() {
                    read_hdrop_paths_unlocked()
                } else {
                    Vec::new()
                };

                let custom = cached_custom_formats();
                let atomic_text = read_atomic_text_unlocked(seq_before, MAX_CLIP_TEXT_BYTES);

                let native_png = if deferred_word_link {
                    None
                } else if custom.png_id != 0 && IsClipboardFormatAvailable(custom.png_id).is_ok() {
                    read_clipboard_bytes_unlocked(custom.png_id, MAX_CLIP_IMAGE_RAW_BYTES, true)
                } else if custom.mime_png_id != 0
                    && IsClipboardFormatAvailable(custom.mime_png_id).is_ok()
                {
                    read_clipboard_bytes_unlocked(
                        custom.mime_png_id,
                        MAX_CLIP_IMAGE_RAW_BYTES,
                        true,
                    )
                } else {
                    None
                };

                let has_any_text = atomic_text
                    .plain_text
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                    || atomic_text.html_raw.is_some()
                    || atomic_text.rtf_raw.is_some();
                let skip_dib = cbx_platform_shared::should_skip_win32_dib_fallback(
                    &formats,
                    deferred_word_link,
                    native_png.is_some(),
                    has_any_text,
                );

                let raw_dib = if !skip_dib {
                    if IsClipboardFormatAvailable(CF_DIBV5_ID).is_ok() {
                        read_clipboard_bytes_unlocked(CF_DIBV5_ID, MAX_CLIP_IMAGE_RAW_BYTES, true)
                            .or_else(|| {
                                read_clipboard_bytes_unlocked(
                                    CF_DIB_ID,
                                    MAX_CLIP_IMAGE_RAW_BYTES,
                                    true,
                                )
                            })
                    } else if IsClipboardFormatAvailable(CF_DIB_ID).is_ok() {
                        read_clipboard_bytes_unlocked(CF_DIB_ID, MAX_CLIP_IMAGE_RAW_BYTES, true)
                    } else {
                        None
                    }
                } else {
                    None
                };

                let native_formats = if collect_native_raw {
                    collect_native_raw_formats_unlocked(&formats, &custom_candidates)
                } else {
                    Vec::new()
                };

                (
                    formats,
                    native_formats,
                    deferred_word_link,
                    files,
                    atomic_text,
                    native_png,
                    raw_dib,
                )
            }
        };

        // SAFETY: Captures any sequence advance triggered by in-lock delayed rendering (`WM_RENDERFORMAT`)
        // before releasing `clip_guard`.
        let seq_after = unsafe { GetClipboardSequenceNumber() };
        drop(clip_guard);
        if seq_before != 0 && seq_after != 0 && seq_before != seq_after {
            tracing::debug!(
                seq_before,
                seq_after,
                format_count = formats.len(),
                "Win32 clipboard sequence advanced during locked delayed rendering"
            );
        }
        atomic_text.sequence = resolve_locked_clipboard_sequence(seq_before, seq_after);

        // Perform local-drive `exists()` filtering strictly AFTER releasing the Win32 clipboard lock.
        let files = filter_valid_hdrop_paths(files);

        let has_image = native_png.is_some() || raw_dib.is_some();
        let mut raw = RawClipboardData {
            formats: formats.clone(),
            files,
            atomic_text: Some(atomic_text),
            has_image,
            native_png,
            deferred_word_link_object: deferred_word_link,
            native_formats,
            ..RawClipboardData::default()
        };
        let captured_native_formats = std::mem::take(&mut raw.native_formats);
        let reread_triggered = std::cell::Cell::new(false);

        let outcome = classify_raw_clipboard_data(
            raw,
            source_app_name,
            source_app_id,
            || {
                reread_triggered.set(true);
                match read_atomic_text_snapshot(MAX_CLIP_TEXT_BYTES) {
                    AtomicTextSnapshotResult::Snapshot(next) => Some(next),
                    AtomicTextSnapshotResult::RetryableFailure
                    | AtomicTextSnapshotResult::Unsupported => None,
                }
            },
            move || raw_dib.as_deref().and_then(decode_win32_dib_to_png),
        );

        // Drop stale native formats captured before a corruption-triggered clipboard re-read so
        // mismatched custom formats from an earlier sequence never attach to recovered text.
        let ready_native_formats =
            if matches!(outcome, ClipboardReadOutcome::Captured(..)) && !reread_triggered.get() {
                captured_native_formats
            } else {
                Vec::new()
            };

        NativeClipboardProbe::Ready {
            formats,
            native_formats: ready_native_formats,
            os_confidential,
            outcome,
        }
    }

    pub(super) fn read_snapshot() -> Result<Option<ClipboardPayload>, PlatformError> {
        match probe_transaction_with_optional_hwnd(None, false, false, None, None) {
            NativeClipboardProbe::Ready {
                outcome: ClipboardReadOutcome::Captured(payload, _),
                ..
            } => Ok(Some(payload)),
            NativeClipboardProbe::Ready { .. } | NativeClipboardProbe::ConfidentialBlocked => {
                Ok(None)
            }
            NativeClipboardProbe::Busy(err) => Err(PlatformError::clipboard(err)),
        }
    }

    pub(super) fn read_batch_snapshot() -> Result<Option<ClipboardWriteBatch>, PlatformError> {
        match probe_transaction_with_optional_hwnd(None, false, true, None, None) {
            NativeClipboardProbe::Ready {
                formats,
                native_formats,
                os_confidential,
                outcome: ClipboardReadOutcome::Captured(payload, _),
            } => {
                let mut batch = ClipboardWriteBatch::with_native_formats(payload, native_formats);
                let is_confidential = os_confidential
                    || formats.iter().any(|fmt| {
                        cbx_platform_shared::is_windows_presence_confidential_format(fmt)
                    });
                if is_confidential {
                    batch.sensitivity = cbx_domain::ClipboardSensitivity::Confidential;
                }
                Ok(Some(batch))
            }
            NativeClipboardProbe::Ready { .. } | NativeClipboardProbe::ConfidentialBlocked => {
                Ok(None)
            }
            NativeClipboardProbe::Busy(err) => Err(PlatformError::clipboard(err)),
        }
    }

    fn encode_utf16le_nul_bytes(text: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(text.len().saturating_mul(2).saturating_add(2));
        for unit in text.encode_utf16() {
            if unit != 0 {
                out.extend_from_slice(&unit.to_le_bytes());
            }
        }
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    pub(super) fn clear_clipboard() -> Result<(), PlatformError> {
        let _guard = ClipboardOpenGuard::open().ok_or_else(|| {
            PlatformError::clipboard("OpenClipboard failed while clearing clipboard".to_owned())
        })?;
        clear_locked()
    }

    fn clear_locked() -> Result<(), PlatformError> {
        // SAFETY: `_guard` opened the clipboard with a valid non-null thread message window HWND.
        unsafe {
            EmptyClipboard()
                .map_err(|err| PlatformError::clipboard(format!("EmptyClipboard failed: {err}")))
        }
    }

    fn locked_receipt() -> Option<ClipboardWriteReceipt> {
        // SAFETY: This only queries the owner of the clipboard currently open on this thread.
        let owner = unsafe { GetClipboardOwner() }.ok()?;
        Some(ClipboardWriteReceipt {
            sequence: sequence_number()?,
            owner: owner.0 as usize as u64,
        })
    }

    fn locked_write_matches(expected: ClipboardWriteReceipt) -> Result<bool, PlatformError> {
        let sequence = sequence_number().ok_or_else(|| {
            PlatformError::clipboard("clipboard sequence unavailable during cleanup".to_owned())
        })?;
        if sequence != expected.sequence {
            return Ok(false);
        }
        let current = locked_receipt().ok_or_else(|| {
            PlatformError::clipboard("clipboard owner unavailable during cleanup".to_owned())
        })?;
        Ok(current == expected)
    }

    pub(super) fn write_owned_confidential_text(
        secret: &str,
        expected: Option<u64>,
        suppressor: &SelfWriteSuppressor,
    ) -> Result<ClipboardWriteReceipt, PlatformError> {
        let utf16 = Zeroizing::new(encode_utf16le_nul_bytes(secret));
        let marker = owned_confidential_format();
        if marker == 0 {
            return Err(PlatformError::clipboard(
                "confidential clipboard ownership marker is unavailable".to_owned(),
            ));
        }
        let _guard = ClipboardOpenGuard::open().ok_or_else(|| {
            PlatformError::clipboard("OpenClipboard failed during confidential write".to_owned())
        })?;
        let before = sequence_number();
        if expected.is_some_and(|value| before != Some(value)) {
            return Err(PlatformError::clipboard(
                "clipboard changed or could not be verified before confidential write".to_owned(),
            ));
        }
        clear_locked()?;
        // SAFETY: The clipboard is locked and owned by this thread. Publish every privacy
        // marker before publishing the eagerly rendered secret text.
        unsafe {
            write_confidential_markers_unlocked()?;
            set_clipboard_bytes_unlocked(marker, &[1])?;
            set_clipboard_bytes_unlocked(CF_UNICODETEXT_ID, &utf16)?;
        }
        let Some(receipt) = locked_receipt() else {
            clear_locked()?;
            return Err(PlatformError::clipboard(
                "confidential clipboard write could not be verified and was cleared".to_owned(),
            ));
        };
        suppressor.suppress_sequence_range(before, Some(receipt.sequence), Duration::from_secs(2));
        Ok(receipt)
    }

    pub(super) fn finish_confidential_write(
        receipt: ClipboardWriteReceipt,
        restore: Option<&ClipboardWriteBatch>,
        suppressor: &SelfWriteSuppressor,
    ) -> Result<bool, PlatformError> {
        if let Some(batch) = restore {
            return write_clipboard_transaction(
                &batch.primary,
                &batch.native_formats,
                &batch.staged_file_paths,
                batch.sensitivity,
                Some((receipt, suppressor)),
            );
        }
        let _guard = ClipboardOpenGuard::open().ok_or_else(|| {
            PlatformError::clipboard("OpenClipboard failed during confidential cleanup".to_owned())
        })?;
        if !locked_write_matches(receipt)? {
            return Ok(false);
        }
        clear_locked()?;
        suppressor.suppress_sequence_range(
            Some(receipt.sequence),
            sequence_number(),
            Duration::from_secs(2),
        );
        Ok(true)
    }

    fn write_clipboard_transaction(
        payload: &ClipboardPayload,
        native_formats: &[CapturedNativeFormat],
        staged_file_paths: &[String],
        sensitivity: ClipboardSensitivity,
        condition: Option<(ClipboardWriteReceipt, &SelfWriteSuppressor)>,
    ) -> Result<bool, PlatformError> {
        let precomputed_dib = match payload {
            ClipboardPayload::Image { png_bytes, .. } => encode_png_to_win32_dib(png_bytes).ok(),
            _ => None,
        };
        let precomputed_staged_hdrop = if matches!(payload, ClipboardPayload::Image { .. })
            && staged_file_paths.iter().any(|p| !p.trim().is_empty())
        {
            let drop_bytes = encode_win32_dropfiles_wide(staged_file_paths);
            (!drop_bytes.is_empty()).then_some(drop_bytes)
        } else {
            None
        };

        let _guard = ClipboardOpenGuard::open().ok_or_else(|| {
            PlatformError::clipboard("OpenClipboard failed while writing payload".to_owned())
        })?;
        if let Some((receipt, _)) = condition
            && !locked_write_matches(receipt)?
        {
            return Ok(false);
        }
        // SAFETY: `_guard` opened the clipboard with a valid non-null thread message window HWND.
        unsafe {
            EmptyClipboard()
                .map_err(|err| PlatformError::clipboard(format!("EmptyClipboard failed: {err}")))?;
        }

        let custom = cached_custom_formats();

        // SAFETY: `_guard` holds the emptied clipboard open on this thread for all canonical,
        // staged `CF_HDROP`, and same-OS custom registered format writes inside a single atomic
        // clipboard transaction. Confidential privacy markers are written first so no failure in
        // later payload/native-format writes can leave unmarked secret text on the clipboard.
        unsafe {
            if sensitivity.is_confidential() {
                write_confidential_markers_unlocked()?;
            }
            match payload {
                ClipboardPayload::Text { plain } => {
                    let utf16 = encode_utf16le_nul_bytes(plain);
                    set_clipboard_bytes_unlocked(CF_UNICODETEXT_ID, &utf16)?;
                }
                ClipboardPayload::RichText { plain, html, rtf } => {
                    let utf16 = encode_utf16le_nul_bytes(plain);
                    set_clipboard_bytes_unlocked(CF_UNICODETEXT_ID, &utf16)?;
                    if let Some(h) = html
                        && custom.html_id != 0
                    {
                        let mut cf_html = wrap_windows_cf_html(h).into_bytes();
                        cf_html.push(0);
                        if !cf_html.is_empty() {
                            let _ = set_clipboard_bytes_unlocked(custom.html_id, &cf_html);
                        }
                    }
                    if let Some(r) = rtf
                        && !r.is_empty()
                        && custom.rtf_id != 0
                    {
                        let mut rtf_bytes = r.as_bytes().to_vec();
                        rtf_bytes.push(0);
                        let _ = set_clipboard_bytes_unlocked(custom.rtf_id, &rtf_bytes);
                    }
                }
                ClipboardPayload::Image { png_bytes, .. } => {
                    let png_ok = if custom.png_id != 0 {
                        set_clipboard_bytes_unlocked(custom.png_id, png_bytes).is_ok()
                    } else {
                        false
                    };
                    let dib_ok = if let Some(ref dib) = precomputed_dib {
                        set_clipboard_bytes_unlocked(CF_DIB_ID, dib).is_ok()
                    } else {
                        false
                    };
                    if !png_ok && !dib_ok {
                        return Err(PlatformError::clipboard(
                            "failed to write both PNG and CF_DIB image formats".to_owned(),
                        ));
                    }
                    if let Some(ref drop_bytes) = precomputed_staged_hdrop {
                        set_clipboard_bytes_unlocked(CF_HDROP_ID, drop_bytes)?;
                    }
                }
                ClipboardPayload::Files { paths } => {
                    let drop_bytes = encode_win32_dropfiles_wide(paths);
                    set_clipboard_bytes_unlocked(CF_HDROP_ID, &drop_bytes)?;
                }
            }

            if !native_formats.is_empty() {
                write_registered_native_formats_unlocked(native_formats)?;
            }
        }
        if let Some((receipt, suppressor)) = condition {
            suppressor.suppress_sequence_range(
                Some(receipt.sequence),
                sequence_number(),
                Duration::from_secs(2),
            );
        }
        Ok(true)
    }

    pub(super) fn write_payload(payload: &ClipboardPayload) -> Result<(), PlatformError> {
        write_clipboard_transaction(payload, &[], &[], ClipboardSensitivity::Standard, None)
            .map(|_| ())
    }

    pub(super) fn write_batch(batch: &ClipboardWriteBatch) -> Result<(), PlatformError> {
        write_clipboard_transaction(
            &batch.primary,
            &batch.native_formats,
            &batch.staged_file_paths,
            batch.sensitivity,
            None,
        )
        .map(|_| ())
    }

    struct WinNativeWatcherSubscription {
        stop_flag: Arc<AtomicBool>,
        hwnd_raw: isize,
        worker: Mutex<Option<JoinHandle<()>>>,
    }

    impl ClipboardWatchSubscription for WinNativeWatcherSubscription {
        fn stop(&mut self) {
            self.stop_flag.store(true, Ordering::Release);
            let hwnd_raw = std::mem::take(&mut self.hwnd_raw);
            if hwnd_raw != 0 {
                let hwnd = HWND(hwnd_raw as *mut c_void);
                // SAFETY: `PostMessageW` is thread-safe and wakes the listener thread's `GetMessageW`.
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
            if let Ok(mut slot) = self.worker.lock()
                && let Some(handle) = slot.take()
                && handle.thread().id() != thread::current().id()
            {
                let _ = handle.join();
            }
        }
    }

    impl Drop for WinNativeWatcherSubscription {
        fn drop(&mut self) {
            self.stop();
        }
    }

    pub(super) fn start_native_watcher(
        backend: Arc<dyn ClipboardBackend>,
        gate: CaptureGate,
        suppressor: SelfWriteSuppressor,
        foreground_probe: ForegroundWindowProbe,
        on_event: ClipboardEventHandler,
    ) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError> {
        let processor =
            NativeChangeProcessor::new(backend, gate, suppressor, foreground_probe, on_event);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop_flag);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<isize, String>>(1);

        let handle = thread::Builder::new()
            .name("cbx-win32-clipboard-listener".to_owned())
            .spawn(move || {
                let Some(msg_win) = OwnedMessageWindow::create() else {
                    let _ = init_tx.send(Err("CreateWindowExW(HWND_MESSAGE) failed".to_owned()));
                    return;
                };
                let hwnd = msg_win.0;
                // SAFETY: Registers `hwnd` with Win32 clipboard notifications on the owning thread.
                if let Err(err) = unsafe { AddClipboardFormatListener(hwnd) } {
                    let _ = init_tx.send(Err(format!("AddClipboardFormatListener failed: {err}")));
                    return;
                }
                let _ = init_tx.send(Ok(hwnd.0 as isize));

                // SAFETY: Arms a lightweight lock-free sequence-number reconciliation timer on `hwnd`
                // so dropped `WM_CLIPBOARDUPDATE` notifications or transient burst failures recover.
                let timer_armed = unsafe {
                    SetTimer(
                        Some(hwnd),
                        WIN32_SEQ_WATCHDOG_TIMER_ID,
                        WIN32_SEQ_WATCHDOG_INTERVAL_MS,
                        None,
                    ) != 0
                };
                let mut seq_tracker =
                    ClipboardSequenceTracker::new(sequence_number(), WIN32_FAILED_SEQ_MAX_RETRIES);

                let mut msg = MSG::default();
                while !worker_stop.load(Ordering::Acquire) {
                    // SAFETY: Blocks at 0% CPU until a message arrives for this thread or `WM_QUIT` is posted.
                    let status = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                    if status.0 <= 0 || worker_stop.load(Ordering::Acquire) {
                        break;
                    }
                    if msg.message == WM_CLIPBOARDUPDATE {
                        // Coalesce bursty multi-step clipboard updates (Excel, WPS, browsers) before
                        // opening the clipboard so source applications never observe lock contention.
                        if !sleep_interruptible(&worker_stop, WIN32_COALESCE_DELAY_MS) {
                            break;
                        }
                        let mut pending = MSG::default();
                        // SAFETY: Drains redundant queued `WM_CLIPBOARDUPDATE` messages on this thread.
                        while unsafe {
                            PeekMessageW(
                                &mut pending,
                                None,
                                WM_CLIPBOARDUPDATE,
                                WM_CLIPBOARDUPDATE,
                                PM_REMOVE,
                            )
                            .as_bool()
                        } {}

                        if worker_stop.load(Ordering::Acquire) {
                            break;
                        }
                        let (outcome, read_seq) = processor.process_change_tracked(
                            WIN32_COALESCE_DELAY_MS,
                            |check_conf, app_name, app_id| {
                                probe_transaction_with_optional_hwnd(
                                    Some(hwnd),
                                    check_conf,
                                    true,
                                    app_name,
                                    app_id,
                                )
                            },
                        );
                        // Settle on the exact sequence the processor actually read; any newer value
                        // observed around the call was not consumed and stays unsettled.
                        seq_tracker.record_outcome(read_seq, read_seq, outcome);
                    } else if msg.message == WM_TIMER && msg.wParam.0 == WIN32_SEQ_WATCHDOG_TIMER_ID
                    {
                        let observed_seq = sequence_number();
                        if seq_tracker.should_process(observed_seq) {
                            tracing::debug!(
                                observed_seq = ?observed_seq,
                                settled_seq = ?seq_tracker.settled_seq(),
                                "Win32 sequence watchdog detected unsettled clipboard sequence"
                            );
                            let (outcome, read_seq) = processor.process_change_tracked(
                                0,
                                |check_conf, app_name, app_id| {
                                    probe_transaction_with_optional_hwnd(
                                        Some(hwnd),
                                        check_conf,
                                        true,
                                        app_name,
                                        app_id,
                                    )
                                },
                            );
                            seq_tracker.record_outcome(read_seq, read_seq, outcome);
                        }
                    } else {
                        // SAFETY: Standard Win32 message translation and dispatch for `msg_win`.
                        unsafe {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                }

                if timer_armed {
                    // SAFETY: Disarms the watchdog timer owned by `hwnd` before teardown.
                    unsafe {
                        let _ = KillTimer(Some(hwnd), WIN32_SEQ_WATCHDOG_TIMER_ID);
                    }
                }
                // SAFETY: Unregisters `hwnd` before `msg_win` drops and calls `DestroyWindow`.
                unsafe {
                    let _ = RemoveClipboardFormatListener(hwnd);
                }
                drop(msg_win);
            })
            .map_err(|err| {
                PlatformError::clipboard(format!("spawn Win32 clipboard watcher failed: {err}"))
            })?;

        match init_rx.recv() {
            Ok(Ok(hwnd_raw)) => Ok(Box::new(WinNativeWatcherSubscription {
                stop_flag,
                hwnd_raw,
                worker: Mutex::new(Some(handle)),
            })),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(PlatformError::clipboard(err))
            }
            Err(err) => {
                let _ = handle.join();
                Err(PlatformError::clipboard(format!(
                    "Win32 clipboard watcher initialization channel closed: {err}"
                )))
            }
        }
    }

    #[cfg(test)]
    mod clipboard_privacy_and_sequence_tests {
        use super::*;

        #[test]
        fn counterexample_watcher_stop_clears_hwnd_and_is_idempotent() {
            let mut subscription = WinNativeWatcherSubscription {
                stop_flag: Arc::new(AtomicBool::new(false)),
                hwnd_raw: 0x7FFF_0001,
                worker: Mutex::new(None),
            };
            subscription.stop();
            assert_eq!(subscription.hwnd_raw, 0);
            assert!(subscription.stop_flag.load(Ordering::Acquire));
            subscription.stop();
            drop(subscription);
        }
    }
}

#[cfg(target_os = "windows")]
impl ClipboardBackend for WinClipboardBackend {
    fn write_owned_confidential_text(
        &self,
        secret: &str,
        expected: Option<u64>,
        suppressor: &SelfWriteSuppressor,
    ) -> Result<ClipboardWriteReceipt, PlatformError> {
        win_native::write_owned_confidential_text(secret, expected, suppressor)
    }

    fn finish_confidential_write(
        &self,
        receipt: ClipboardWriteReceipt,
        restore: Option<&ClipboardWriteBatch>,
        suppressor: &SelfWriteSuppressor,
    ) -> Result<bool, PlatformError> {
        win_native::finish_confidential_write(receipt, restore, suppressor)
    }
    fn sequence_number(&self) -> Option<u64> {
        win_native::sequence_number()
    }

    fn has_confidential_marker(&self) -> bool {
        win_native::has_confidential_marker()
    }

    fn has_deferred_word_link_object(&self) -> bool {
        let Some(_guard) = crate::ffi::win32_clip::ClipboardOpenGuard::open() else {
            return false;
        };
        // SAFETY: `_guard` holds the Win32 clipboard open on this thread.
        let (formats, _) =
            unsafe { crate::ffi::win32_clip::enumerate_clipboard_format_names_unlocked(false) };
        cbx_platform_shared::has_deferred_word_link_formats(&formats)
    }

    fn read_atomic_text_snapshot(&self, max_bytes: usize) -> AtomicTextSnapshotResult {
        win_native::read_atomic_text_snapshot(max_bytes)
    }

    fn native_png_format_name(&self) -> &'static str {
        "PNG"
    }

    fn prefer_windows_multi_format_png_write(&self) -> bool {
        true
    }

    fn read_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError> {
        win_native::read_snapshot()
    }

    fn read_batch_snapshot(&self) -> Result<Option<ClipboardWriteBatch>, PlatformError> {
        win_native::read_batch_snapshot()
    }

    fn write_payload(
        &self,
        payload: &ClipboardPayload,
        suppressor: &SelfWriteSuppressor,
    ) -> Result<(), PlatformError> {
        execute_suppressed_write(self, payload, suppressor, || {
            win_native::write_payload(payload)
        })
    }

    fn write_batch(
        &self,
        batch: &ClipboardWriteBatch,
        suppressor: &SelfWriteSuppressor,
    ) -> Result<(), PlatformError> {
        execute_suppressed_write_batch(self, batch, suppressor, || win_native::write_batch(batch))
    }

    fn clear(&self, suppressor: &SelfWriteSuppressor) -> Result<(), PlatformError> {
        execute_suppressed_clear(self, suppressor, win_native::clear_clipboard)
    }

    fn start_watcher(
        &self,
        gate: CaptureGate,
        suppressor: SelfWriteSuppressor,
        foreground_probe: ForegroundWindowProbe,
        on_event: ClipboardEventHandler,
    ) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError> {
        win_native::start_native_watcher(
            Arc::new(Self),
            gate,
            suppressor,
            foreground_probe,
            on_event,
        )
    }
}

#[cfg(not(target_os = "windows"))]
impl ClipboardBackend for WinClipboardBackend {
    fn sequence_number(&self) -> Option<u64> {
        None
    }

    fn has_confidential_marker(&self) -> bool {
        false
    }

    fn native_png_format_name(&self) -> &'static str {
        "PNG"
    }

    fn prefer_windows_multi_format_png_write(&self) -> bool {
        true
    }

    fn read_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError> {
        Err(PlatformError::unsupported(
            "Windows clipboard backend is unavailable on non-Windows targets".to_owned(),
        ))
    }

    fn read_batch_snapshot(&self) -> Result<Option<ClipboardWriteBatch>, PlatformError> {
        Err(PlatformError::unsupported(
            "Windows clipboard backend is unavailable on non-Windows targets".to_owned(),
        ))
    }

    fn write_payload(
        &self,
        _payload: &ClipboardPayload,
        _suppressor: &SelfWriteSuppressor,
    ) -> Result<(), PlatformError> {
        Err(PlatformError::unsupported(
            "Windows clipboard backend is unavailable on non-Windows targets".to_owned(),
        ))
    }

    fn write_batch(
        &self,
        _batch: &ClipboardWriteBatch,
        _suppressor: &SelfWriteSuppressor,
    ) -> Result<(), PlatformError> {
        Err(PlatformError::unsupported(
            "Windows clipboard backend is unavailable on non-Windows targets".to_owned(),
        ))
    }

    fn clear(&self, _suppressor: &SelfWriteSuppressor) -> Result<(), PlatformError> {
        Err(PlatformError::unsupported(
            "Windows clipboard backend is unavailable on non-Windows targets".to_owned(),
        ))
    }

    fn start_watcher(
        &self,
        _gate: CaptureGate,
        _suppressor: SelfWriteSuppressor,
        _foreground_probe: ForegroundWindowProbe,
        _on_event: ClipboardEventHandler,
    ) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError> {
        Err(PlatformError::unsupported(
            "Windows clipboard backend is unavailable on non-Windows targets".to_owned(),
        ))
    }
}

#[cfg(test)]
#[path = "clipboard_tests.rs"]
mod tests;
