//! Pure-safe platform contract for OS clipboard reading, writing, self-write loop suppression,
//! confidential/private-window capture gating, corruption self-healing, image bomb guards,
//! and credential autofill restoration (zero black-box third-party clipboard watcher dependency).

pub mod autofill;
pub mod corruption;
pub mod gate;
pub mod html_codec;
pub mod image_io;
pub mod privacy_markers;
pub mod utf8;
pub mod watcher;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use cbx_domain::{
    ActiveWindowInfo, CapturedNativeFormat, ClipboardEventHandler, ClipboardPayload,
    ClipboardWatchMode, ClipboardWriteBatch, PlatformError,
};

pub use autofill::{
    AutofillTargetDriver, ConfidentialWrite, execute_account_autofill, execute_secret_autofill,
    execute_secret_autofill_guarded, require_vault_autofill_plan,
};
pub use corruption::{
    AtomicClipboardTextSnapshot, AtomicTextResolution, AtomicTextSnapshotResult,
    WindowsPlainTextCorruption, detect_corrupted_windows_plain_text, resolve_atomic_text_snapshot,
};
pub use gate::{CaptureGate, SelfWriteInProgressGuard, SelfWriteSuppressor};
pub use html_codec::{
    MAX_CLIP_TEXT_BYTES, decode_file_uri_path, encode_gnome_copied_files_paths,
    encode_local_path_to_file_uri, encode_uri_list_paths, extract_visible_text_from_html,
    has_substantive_html, has_substantive_rtf, is_windows_style_file_path,
    normalize_html_for_clipboard_write, parse_uri_list_paths, prefer_rich_text_over_image,
    wrap_windows_cf_html,
};
pub use image_io::{
    ClipboardReadOutcome, EncodedImageFormat, MAX_IMAGE_DECODE_DIMENSION, MAX_IMAGE_DECODE_PIXELS,
    MAX_IMAGE_FILE_READ_BYTES, PNG_MAGIC_HEADER, PreviewableImageFile, WaylandImagePollThrottle,
    WaylandWatchStreamTracker, collect_wayland_probe_mimes, compute_wayland_formats_hash,
    compute_wayland_probe_fingerprint, decode_win32_dib_to_png, dimensions_within_decode_budget,
    encode_png_to_win32_dib, encode_rgba8_to_png, is_file_manager_app,
    is_supported_image_file_path, load_image_file_as_png_bytes, load_image_file_as_png_with_dims,
    mime_matches_target, payload_hash, probe_previewable_image_file, read_bounded_image_file_bytes,
    read_png_ihdr_dimensions, resolve_clipboard_image_payload,
    resolve_clipboard_text_or_image_payload, secondary_payload_fingerprint, select_advertised_mime,
    select_advertised_mimes_in_priority_order, should_promote_image_file_to_image,
    should_resync_wayland_baseline, single_image_file_path_from_payload,
};
pub use privacy_markers::{
    CANONICAL_HANDLED_CLIPBOARD_FORMATS, EmittedConfidentialMarker,
    HAZARDOUS_NATIVE_CLIPBOARD_FORMATS, LINUX_CONFIDENTIAL_TARGET_NAMES,
    LINUX_KDE_PASSWORD_MANAGER_HINT_TARGET, LINUX_KDE_PASSWORD_MANAGER_HINT_VALUE,
    MACOS_CONFIDENTIAL_PASTEBOARD_TYPES, MACOS_EMITTED_CONFIDENTIAL_PASTEBOARD_TYPES,
    MACOS_FILE_URL_PASTEBOARD_TYPES, MACOS_HTML_PASTEBOARD_TYPES,
    MACOS_LEGACY_FILENAMES_PASTEBOARD_TYPES, MACOS_PLAIN_TEXT_PASTEBOARD_TYPES,
    MACOS_PNG_PASTEBOARD_TYPES, MACOS_RTF_PASTEBOARD_TYPES, MACOS_TIFF_PASTEBOARD_TYPES,
    MacosBoundedReadOutcome, MacosPasteboardReadPlan, NativeFormatBudgetCollector,
    OWNED_CONFIDENTIAL_CLIPBOARD_FORMAT, WIN_FORMAT_CAN_INCLUDE_IN_HISTORY,
    WIN_FORMAT_CAN_UPLOAD_TO_CLOUD, WIN_FORMAT_CLIPBOARD_VIEWER_IGNORE, WIN_FORMAT_EXCLUDE_MONITOR,
    WINDOWS_DWORD_FLAG_CONFIDENTIAL_FORMATS, WINDOWS_PRESENCE_CONFIDENTIAL_FORMATS,
    WindowsPrivacyRuleKind, clipboard_read_backoff_ms_for_app, decode_macos_utf16_pasteboard_bytes,
    has_deferred_word_link_formats, has_delay_saving_format, is_forbidden_native_raw_format,
    is_heavy_deferred_design_format, is_linux_confidential_target_name,
    is_macos_confidential_pasteboard_type, is_macos_nsstring_within_byte_budget,
    is_macos_utf16_pasteboard_uti, is_pasteboard_change_count_torn,
    is_private_browser_window_title, is_windows_confidential_format_value,
    is_windows_dword_flag_confidential_format, is_windows_presence_confidential_format,
    linux_x11_emitted_confidential_markers, macos_emitted_confidential_markers,
    macos_utf16_raw_byte_budget, plan_macos_pasteboard_read, read_first_declared_macos_uti,
    select_declared_macos_pasteboard_utis, should_fallback_to_macos_tiff,
    should_skip_win32_dib_fallback, validate_macos_richtext_write_outcome,
    windows_emitted_confidential_markers, windows_privacy_rule_kind,
};
pub use utf8::trim_utf8_bytes_to_char_boundary;
pub use watcher::{
    ClipboardCaptureOutcome, ClipboardReadRevision, ClipboardSequenceTracker, NativeChangeProcessor,
};

pub const CLIPBOARD_LOCK_MAX_ATTEMPTS: usize = 6;
pub const CLIPBOARD_LOCK_RETRY_DELAY: Duration = Duration::from_millis(15);
pub const SEQUENCE_SUPPRESS_TTL: Duration = Duration::from_secs(5);
pub const FALLBACK_FINGERPRINT_TTL: Duration = Duration::from_millis(900);
pub const DELAY_SAVING_BACKOFF_MS: u64 = 100;

/// Callback injected by the platform bundle to inspect the currently focused desktop window
/// during clipboard capture without introducing lateral contract dependencies.
pub type ForegroundWindowProbe = Arc<dyn Fn() -> ActiveWindowInfo + Send + Sync>;

/// Lifetime handle that terminates an active background clipboard watcher when stopped or dropped.
pub trait ClipboardWatchSubscription: Send {
    fn stop(&mut self);
}

/// Raw OS clipboard representations gathered within a single native read transaction.
#[derive(Debug, Default)]
pub struct RawClipboardData {
    pub formats: Vec<String>,
    pub files: Vec<String>,
    pub atomic_text: Option<AtomicClipboardTextSnapshot>,
    pub plain_text: Option<String>,
    pub html: Option<String>,
    pub rtf: Option<String>,
    pub has_image: bool,
    pub native_png: Option<Vec<u8>>,
    pub deferred_word_link_object: bool,
    pub native_formats: Vec<CapturedNativeFormat>,
}

/// Single native clipboard probe result evaluated by [`NativeChangeProcessor`].
#[derive(Debug)]
pub enum NativeClipboardProbe {
    Ready {
        formats: Vec<String>,
        native_formats: Vec<CapturedNativeFormat>,
        os_confidential: bool,
        outcome: ClipboardReadOutcome,
    },
    ConfidentialBlocked,
    Busy(String),
}

/// Platform backend contract for OS clipboard probing, reading, writing, and change monitoring.
pub trait ClipboardBackend: Send + Sync {
    /// Publishes confidential text and captures its revision in the same native operation.
    /// An expected revision makes subsequent writes conditional.
    fn write_owned_confidential_text(
        &self,
        _secret: &str,
        _expected: Option<u64>,
        _suppressor: &SelfWriteSuppressor,
    ) -> Result<ClipboardWriteReceipt, PlatformError> {
        Err(PlatformError::unsupported(
            "this clipboard cannot guarantee timed removal of confidential data".to_owned(),
        ))
    }

    /// Restores or clears only the content identified by the write receipt.
    /// Returns false when the clipboard no longer belongs to that write.
    fn finish_confidential_write(
        &self,
        _receipt: ClipboardWriteReceipt,
        _restore: Option<&ClipboardWriteBatch>,
        _suppressor: &SelfWriteSuppressor,
    ) -> Result<bool, PlatformError> {
        Err(PlatformError::unsupported(
            "this clipboard cannot verify confidential write ownership".to_owned(),
        ))
    }

    /// Reports the live background clipboard monitoring mode available in the current session.
    fn detect_watch_mode(&self) -> ClipboardWatchMode {
        ClipboardWatchMode::EventDriven
    }

    /// Queries the live OS clipboard sequence/change counter, when supported by the OS.
    fn sequence_number(&self) -> Option<u64>;

    /// Returns `true` when OS-native clipboard metadata marks the current contents confidential.
    fn has_confidential_marker(&self) -> bool;

    /// Returns `true` when Microsoft Word advertises deferred link-object promises whose image
    /// materialization would deadlock the source app.
    fn has_deferred_word_link_object(&self) -> bool {
        false
    }

    /// Attempts an atomic single-lock text/HTML/RTF/locale clipboard snapshot when supported.
    fn read_atomic_text_snapshot(&self, _max_bytes: usize) -> AtomicTextSnapshotResult {
        AtomicTextSnapshotResult::Unsupported
    }

    /// Native clipboard format identifier carrying raw PNG bytes (`"PNG"`, `"public.png"`, `"image/png"`).
    fn native_png_format_name(&self) -> &'static str;

    /// Whether format presence must be checked before reading raw PNG buffer bytes.
    fn check_native_png_format_before_read(&self) -> bool {
        true
    }

    /// Whether PNG writes simultaneously populate raw `"PNG"` + DIB on Windows.
    fn prefer_windows_multi_format_png_write(&self) -> bool {
        false
    }

    /// Reads a point-in-time snapshot of the current OS clipboard contents.
    fn read_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError>;

    /// Reads a point-in-time multi-format snapshot combining canonical payload and safe native raw formats.
    fn read_batch_snapshot(&self) -> Result<Option<ClipboardWriteBatch>, PlatformError> {
        Ok(self.read_snapshot()?.map(ClipboardWriteBatch::primary_only))
    }

    /// Writes `payload` to the OS clipboard while recording exact self-write suppression tokens.
    fn write_payload(
        &self,
        payload: &ClipboardPayload,
        suppressor: &SelfWriteSuppressor,
    ) -> Result<(), PlatformError>;

    /// Atomically writes a multi-format batch (canonical payload + same-OS native raw formats)
    /// while recording exact self-write suppression tokens.
    fn write_batch(
        &self,
        batch: &ClipboardWriteBatch,
        suppressor: &SelfWriteSuppressor,
    ) -> Result<(), PlatformError> {
        let fallback_ttl = batch_fallback_suppression_ttl(batch);
        let fallback_fps = if self.sequence_number().is_none() {
            let fps = collect_batch_suppression_fingerprints(batch);
            for fp in &fps {
                suppressor.suppress_for(fp.clone(), fallback_ttl);
            }
            Some(fps)
        } else {
            None
        };
        let result = self.write_payload(&batch.primary, suppressor);
        if result.is_ok()
            && let Some(fps) = fallback_fps
        {
            for fp in fps {
                suppressor.suppress_for(fp, fallback_ttl);
            }
        }
        result
    }

    /// Clears the OS clipboard while recording exact self-write suppression tokens.
    fn clear(&self, suppressor: &SelfWriteSuppressor) -> Result<(), PlatformError>;

    /// Starts monitoring OS clipboard changes and invokes `on_event` for non-confidential captures.
    fn start_watcher(
        &self,
        gate: CaptureGate,
        suppressor: SelfWriteSuppressor,
        foreground_probe: ForegroundWindowProbe,
        on_event: ClipboardEventHandler,
    ) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError>;
}

/// Native proof of a completed confidential write. Contains no clipboard contents.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ClipboardWriteReceipt {
    pub sequence: u64,
    pub owner: u64,
}

pub const CONFIDENTIAL_CLIPBOARD_TTL: Duration = Duration::from_secs(30);

/// Pure-safe retry wrapper for contended OS clipboard locks.
pub fn retry_clipboard_op<T, E, F>(mut op: F) -> Result<T, E>
where
    F: FnMut() -> Result<T, E>,
{
    retry_clipboard_op_with(
        CLIPBOARD_LOCK_MAX_ATTEMPTS,
        CLIPBOARD_LOCK_RETRY_DELAY,
        &mut op,
        thread::sleep,
    )
}

pub fn retry_clipboard_op_with<T, E, F, S>(
    max_attempts: usize,
    delay: Duration,
    mut op: F,
    mut sleep_fn: S,
) -> Result<T, E>
where
    F: FnMut() -> Result<T, E>,
    S: FnMut(Duration),
{
    let attempts = max_attempts.max(1);
    let mut attempt = 0;
    loop {
        match op() {
            Ok(val) => return Ok(val),
            Err(err) => {
                attempt += 1;
                if attempt >= attempts {
                    return Err(err);
                }
                sleep_fn(delay);
            }
        }
    }
}

pub const fn next_watcher_backoff_ms(attempt: u32) -> u64 {
    match attempt {
        0 => 250,
        1 => 500,
        2 => 1_000,
        _ => 2_000,
    }
}

pub fn clipboard_backoff_ms_for_window(app_name: Option<&str>, app_id: Option<&str>) -> u64 {
    let from_name = app_name.map(clipboard_read_backoff_ms_for_app).unwrap_or(0);
    let from_id = app_id.map(clipboard_read_backoff_ms_for_app).unwrap_or(0);
    from_name.max(from_id)
}

pub const fn is_clipboard_sequence_superseded(
    entry_seq: Option<u64>,
    current_seq: Option<u64>,
) -> bool {
    match (entry_seq, current_seq) {
        (Some(before), Some(after)) => after != before,
        _ => false,
    }
}

pub fn should_skip_deferred_image_read(
    deferred_word_link_object: bool,
    formats: &[String],
) -> bool {
    deferred_word_link_object || has_deferred_word_link_formats(formats)
}

fn should_skip_heavy_design_fallback_raster(
    formats: &[String],
    has_native_png: bool,
    plain: Option<&str>,
    html: Option<&str>,
    rtf: Option<&str>,
) -> bool {
    if has_native_png
        || !formats
            .iter()
            .any(|fmt| is_heavy_deferred_design_format(fmt))
    {
        return false;
    }
    plain.is_some_and(|p| !p.trim().is_empty())
        || html.is_some_and(has_substantive_html)
        || rtf.is_some_and(has_substantive_rtf)
}

pub fn sleep_interruptible(stop_flag: &AtomicBool, total_ms: u64) -> bool {
    const SLICE_MS: u64 = 50;
    let mut slept = 0u64;
    while slept < total_ms {
        if stop_flag.load(Ordering::Acquire) {
            return false;
        }
        let step = (total_ms - slept).min(SLICE_MS);
        thread::sleep(Duration::from_millis(step));
        slept += step;
    }
    !stop_flag.load(Ordering::Acquire)
}

/// Evaluates whether a copied file list should be skipped based on entry-count safety bounds
/// (`1..=AppConfig::MAX_CAPTURED_FILE_LIST_ENTRIES`) and the user's file-manager capture toggle.
pub fn should_skip_file_list_capture(
    capture_file_manager_files: bool,
    file_count: usize,
    source_app_name: Option<&str>,
    source_app_id: Option<&str>,
) -> bool {
    file_count == 0
        || file_count > cbx_domain::AppConfig::MAX_CAPTURED_FILE_LIST_ENTRIES
        || (!capture_file_manager_files && is_file_manager_app(source_app_name, source_app_id))
}

/// Returns `true` when `raw` points to an internal ClipboardX dual-channel image staging artifact
/// (`.../paste_staging/clipboardx-<16-hex>.png`), which must never be recaptured as a user `Files`
/// history entry even after self-write suppression windows expire.
pub fn is_internal_paste_staging_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    let decoded = if trimmed.starts_with("file://") || trimmed.starts_with("FILE://") {
        decode_file_uri_path(trimmed).unwrap_or_else(|| trimmed.to_owned())
    } else {
        trimmed.to_owned()
    };
    let normalized = decoded.replace('\\', "/");
    let mut parts = normalized.rsplit('/').filter(|seg| !seg.is_empty());
    let Some(file_name) = parts.next() else {
        return false;
    };
    let Some(parent_dir) = parts.next() else {
        return false;
    };
    if !parent_dir.eq_ignore_ascii_case("paste_staging") {
        return false;
    }
    let Some(stem) = file_name
        .strip_prefix("clipboardx-")
        .and_then(|s| s.strip_suffix(".png"))
    else {
        return false;
    };
    stem.len() == 16 && stem.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Classifies raw native clipboard data into a canonical [`ClipboardReadOutcome`], enforcing
/// IM single-image file promotion, bounded file-list capture, UTF-16/`CF_HTML`/`CF_LOCALE`
/// corruption healing, HTML visible-text backfill, and zero-copy PNG passthrough.
pub fn classify_raw_clipboard_data<RetrySnap, FallbackImg>(
    raw: RawClipboardData,
    source_app_name: Option<&str>,
    source_app_id: Option<&str>,
    mut retry_atomic_text: RetrySnap,
    fallback_image: FallbackImg,
) -> ClipboardReadOutcome
where
    RetrySnap: FnMut() -> Option<AtomicClipboardTextSnapshot>,
    FallbackImg: FnOnce() -> Option<(Vec<u8>, u32, u32)>,
{
    let skip_word_link_image =
        should_skip_deferred_image_read(raw.deferred_word_link_object, &raw.formats);
    let raw_formats = raw.formats;
    let native_png = raw.native_png;
    let has_native_png = native_png.is_some();
    let has_image = raw.has_image || has_native_png;

    let mut fallback_slot = Some(fallback_image);
    let mut read_img = |png_opt: Option<Vec<u8>>| -> Option<(ClipboardPayload, String)> {
        let fb = fallback_slot.take();
        resolve_clipboard_image_payload(png_opt, move || {
            let (png_bytes, width, height) = fb?()?;
            if !dimensions_within_decode_budget(width, height) {
                return None;
            }
            let payload = ClipboardPayload::Image {
                png_bytes,
                width,
                height,
            };
            let hash = payload_hash(&payload);
            Some((payload, hash))
        })
    };

    if !raw.files.is_empty() {
        if raw
            .files
            .iter()
            .all(|path| is_internal_paste_staging_path(path))
        {
            return ClipboardReadOutcome::Skipped;
        }
        if raw.files.len() == 1
            && let Some(img_path) = image_io::normalize_local_file_path(&raw.files[0])
            && should_promote_image_file_to_image(source_app_name, source_app_id, &img_path)
        {
            if let Some((png_bytes, width, height)) = load_image_file_as_png_with_dims(&img_path) {
                let payload = ClipboardPayload::Image {
                    png_bytes,
                    width,
                    height,
                };
                let hash = payload_hash(&payload);
                return ClipboardReadOutcome::Captured(payload, hash);
            }
            if !skip_word_link_image
                && has_image
                && let Some((payload, hash)) = read_img(native_png)
            {
                return ClipboardReadOutcome::Captured(payload, hash);
            }
        }
        if raw.files.len() > cbx_domain::AppConfig::MAX_CAPTURED_FILE_LIST_ENTRIES {
            return ClipboardReadOutcome::Skipped;
        }
        let payload = ClipboardPayload::Files { paths: raw.files };
        let hash = payload_hash(&payload);
        return ClipboardReadOutcome::Captured(payload, hash);
    }

    let (plain, html, rtf) = if let Some(snapshot) = raw.atomic_text {
        match resolve_atomic_text_snapshot(snapshot, &mut retry_atomic_text, thread::sleep) {
            AtomicTextResolution::Ready { plain, html, rtf } => (plain, html, rtf),
            AtomicTextResolution::SkipCorrupted => return ClipboardReadOutcome::Skipped,
        }
    } else {
        let raw_plain = raw.plain_text;
        let raw_html = raw.html.filter(|s| !s.is_empty());
        let raw_rtf = raw.rtf.filter(|s| !s.is_empty());
        if let Some(plain_str) = raw_plain.as_deref()
            && let Some(WindowsPlainTextCorruption::CfHtmlHeaderMisreadAsUtf16 { recovered_html }) =
                detect_corrupted_windows_plain_text(plain_str, None, raw_html.as_deref(), None)
        {
            let effective_html = raw_html.or(Some(recovered_html));
            if let Some(recovered_plain) = effective_html
                .as_deref()
                .and_then(extract_visible_text_from_html)
            {
                tracing::warn!(
                    reason = "cf_html_utf16_misread_fallback",
                    "recovered corrupted clipboard plain text from CF_HTML header"
                );
                (Some(recovered_plain), effective_html, raw_rtf)
            } else {
                tracing::warn!(
                    reason = "cf_html_utf16_misread_fallback_unrecoverable",
                    "skipping corrupted clipboard text whose payload is a CF_HTML header"
                );
                return ClipboardReadOutcome::Skipped;
            }
        } else {
            (raw_plain, raw_html, raw_rtf)
        }
    };

    let skip_deferred_image = skip_word_link_image
        || should_skip_heavy_design_fallback_raster(
            &raw_formats,
            has_native_png,
            plain.as_deref(),
            html.as_deref(),
            rtf.as_deref(),
        );

    resolve_clipboard_text_or_image_payload(
        plain,
        html,
        rtf,
        has_image,
        skip_deferred_image,
        MAX_CLIP_TEXT_BYTES,
        move || read_img(native_png),
    )
}

fn push_unique_fingerprint(fps: &mut Vec<String>, fp: String) {
    if !fps.contains(&fp) {
        fps.push(fp);
    }
}

fn collect_payload_suppression_fingerprints(payload: &ClipboardPayload) -> Vec<String> {
    let mut fps = Vec::with_capacity(10);
    push_unique_fingerprint(&mut fps, payload_hash(payload));
    if let Some(sec) = secondary_payload_fingerprint(payload) {
        push_unique_fingerprint(&mut fps, sec);
    }
    if let ClipboardPayload::RichText { plain, html, rtf } = payload {
        // Platforms without sequence numbers (such as Wayland single-MIME `wl-copy` or X11
        // managers normalizing HTML, writing RTF-only, or downgrading to plain text) may echo
        // back projected representations; register every possible echo hash to prevent loops.
        if !plain.is_empty() {
            push_unique_fingerprint(
                &mut fps,
                payload_hash(&ClipboardPayload::Text {
                    plain: plain.clone(),
                }),
            );
        }
        if let Some(raw_html) = html {
            let clean = normalize_html_for_clipboard_write(raw_html);
            if !clean.is_empty() {
                let normalized_same_plain = ClipboardPayload::RichText {
                    plain: plain.clone(),
                    html: Some(clean.clone()),
                    rtf: None,
                };
                push_unique_fingerprint(&mut fps, payload_hash(&normalized_same_plain));

                let empty_plain_html_echo = ClipboardPayload::RichText {
                    plain: String::new(),
                    html: Some(clean.clone()),
                    rtf: None,
                };
                push_unique_fingerprint(&mut fps, payload_hash(&empty_plain_html_echo));

                if let Some(derived_plain) = extract_visible_text_from_html(&clean) {
                    let html_only_echo = ClipboardPayload::RichText {
                        plain: derived_plain.clone(),
                        html: Some(clean),
                        rtf: None,
                    };
                    push_unique_fingerprint(&mut fps, payload_hash(&html_only_echo));
                    if let Some(sec) = secondary_payload_fingerprint(&html_only_echo) {
                        push_unique_fingerprint(&mut fps, sec);
                    }
                    push_unique_fingerprint(
                        &mut fps,
                        payload_hash(&ClipboardPayload::Text {
                            plain: derived_plain,
                        }),
                    );
                }
            }
        }
        if let Some(raw_rtf) = rtf
            && !raw_rtf.is_empty()
        {
            let rtf_same_plain = ClipboardPayload::RichText {
                plain: plain.clone(),
                html: None,
                rtf: Some(raw_rtf.clone()),
            };
            push_unique_fingerprint(&mut fps, payload_hash(&rtf_same_plain));

            let rtf_empty_plain = ClipboardPayload::RichText {
                plain: String::new(),
                html: None,
                rtf: Some(raw_rtf.clone()),
            };
            push_unique_fingerprint(&mut fps, payload_hash(&rtf_empty_plain));
        }
    }
    fps
}

/// Collects all self-write suppression fingerprints that a [`ClipboardWriteBatch`] may surface on
/// platforms without monotonic clipboard sequence numbers (such as Linux X11/Wayland), covering
/// both `batch.primary` and any dual-channel `staged_file_paths` read back as file lists.
pub fn collect_batch_suppression_fingerprints(batch: &ClipboardWriteBatch) -> Vec<String> {
    let mut fps = collect_payload_suppression_fingerprints(&batch.primary);
    if !batch.staged_file_paths.is_empty() {
        let non_empty: Vec<String> = batch
            .staged_file_paths
            .iter()
            .filter(|p| !p.trim().is_empty())
            .map(|p| p.trim_matches(['\r', '\n']).to_owned())
            .collect();
        if !non_empty.is_empty() {
            let raw_files_fp = payload_hash(&ClipboardPayload::Files {
                paths: non_empty.clone(),
            });
            if !fps.contains(&raw_files_fp) {
                fps.push(raw_files_fp);
            }
            let encoded = encode_uri_list_paths(&non_empty);
            let roundtripped = parse_uri_list_paths(&encoded);
            if !roundtripped.is_empty() && roundtripped != non_empty {
                let uri_files_fp = payload_hash(&ClipboardPayload::Files {
                    paths: roundtripped,
                });
                if !fps.contains(&uri_files_fp) {
                    fps.push(uri_files_fp);
                }
            }
        }
    }
    fps
}

/// Returns the fallback content-fingerprint suppression TTL for a [`ClipboardWriteBatch`] on
/// backends without monotonic clipboard sequence counters (such as Linux X11/Wayland).
///
/// Confidential batches receive the extended [`SEQUENCE_SUPPRESS_TTL`] window so slow polling or
/// delayed event-stream wakeups never re-ingest self-written vault credentials into plaintext
/// clipboard history.
pub const fn batch_fallback_suppression_ttl(batch: &ClipboardWriteBatch) -> Duration {
    if batch.sensitivity.is_confidential() {
        SEQUENCE_SUPPRESS_TTL
    } else {
        FALLBACK_FINGERPRINT_TTL
    }
}

fn execute_suppressed_write_with_fingerprints<F, MakeFps>(
    backend: &dyn ClipboardBackend,
    suppressor: &SelfWriteSuppressor,
    fallback_ttl: Duration,
    make_fingerprints: MakeFps,
    mut write_once: F,
) -> Result<(), PlatformError>
where
    F: FnMut() -> Result<(), PlatformError>,
    MakeFps: FnOnce() -> Vec<String>,
{
    let pre_seq = backend.sequence_number();
    let _write_guard = pre_seq.map(|_| suppressor.begin_write());

    let fallback_fingerprints = if pre_seq.is_none() {
        let fps = make_fingerprints();
        for fp in &fps {
            suppressor.suppress_for(fp.clone(), fallback_ttl);
        }
        Some(fps)
    } else {
        None
    };

    let result = retry_clipboard_op(&mut write_once);

    if result.is_ok() {
        if pre_seq.is_some() {
            let post_seq = backend.sequence_number();
            suppressor.suppress_sequence_range(pre_seq, post_seq, SEQUENCE_SUPPRESS_TTL);
        } else if let Some(fps) = fallback_fingerprints {
            for fp in fps {
                suppressor.suppress_for(fp, fallback_ttl);
            }
        }
    }
    result
}

/// Wraps a native OS clipboard write closure with sequence-range and dual-fingerprint
/// self-write loop suppression.
pub fn execute_suppressed_write<F>(
    backend: &dyn ClipboardBackend,
    payload: &ClipboardPayload,
    suppressor: &SelfWriteSuppressor,
    write_once: F,
) -> Result<(), PlatformError>
where
    F: FnMut() -> Result<(), PlatformError>,
{
    execute_suppressed_write_with_fingerprints(
        backend,
        suppressor,
        FALLBACK_FINGERPRINT_TTL,
        || collect_payload_suppression_fingerprints(payload),
        write_once,
    )
}

/// Wraps a native OS multi-format batch clipboard write closure with sequence-range and
/// dual-channel (`primary` + `staged_file_paths`) self-write loop suppression.
pub fn execute_suppressed_write_batch<F>(
    backend: &dyn ClipboardBackend,
    batch: &ClipboardWriteBatch,
    suppressor: &SelfWriteSuppressor,
    write_once: F,
) -> Result<(), PlatformError>
where
    F: FnMut() -> Result<(), PlatformError>,
{
    execute_suppressed_write_with_fingerprints(
        backend,
        suppressor,
        batch_fallback_suppression_ttl(batch),
        || collect_batch_suppression_fingerprints(batch),
        write_once,
    )
}

/// Wraps a native OS clipboard clear closure with sequence-range self-write suppression.
pub fn execute_suppressed_clear<F>(
    backend: &dyn ClipboardBackend,
    suppressor: &SelfWriteSuppressor,
    mut clear_once: F,
) -> Result<(), PlatformError>
where
    F: FnMut() -> Result<(), PlatformError>,
{
    let pre_seq = backend.sequence_number();
    let _write_guard = pre_seq.map(|_| suppressor.begin_write());
    let result = retry_clipboard_op(&mut clear_once);
    if result.is_ok() && pre_seq.is_some() {
        let post_seq = backend.sequence_number();
        suppressor.suppress_sequence_range(pre_seq, post_seq, SEQUENCE_SUPPRESS_TTL);
    }
    result
}

#[cfg(test)]
mod tests;
