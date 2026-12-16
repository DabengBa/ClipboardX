//! Pure-safe platform contract for OS clipboard reading, writing, self-write loop suppression,
//! confidential/private-window capture gating, corruption self-healing, image bomb guards,
//! and credential autofill restoration (zero black-box third-party clipboard watcher dependency).

pub mod autofill;
pub mod corruption;
pub mod gate;
pub mod html_codec;
pub mod image_io;
pub mod privacy_markers;
pub mod x11_incr;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cbx_model::{
    ActiveWindowInfo, CapturedClipboardEvent, CapturedNativeFormat, ClipboardEventHandler,
    ClipboardPayload, ClipboardWatchMode, ClipboardWriteBatch, PlatformError,
};

pub use autofill::{
    AutofillAction, AutofillTargetDriver, ClipboardRestoreGuard, execute_account_autofill,
    execute_secret_autofill,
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
    ClipboardReadOutcome, MAX_IMAGE_DECODE_DIMENSION, MAX_IMAGE_DECODE_PIXELS, PNG_MAGIC_HEADER,
    WaylandImagePollThrottle, WaylandWatchStreamTracker, collect_wayland_probe_mimes,
    compute_wayland_formats_hash, compute_wayland_probe_fingerprint, decode_win32_dib_to_png,
    dimensions_within_decode_budget, encode_png_to_win32_dib, encode_rgba8_to_png,
    is_file_manager_app, is_supported_image_file_path, load_image_file_as_png_bytes,
    load_image_file_as_png_with_dims, mime_matches_target, payload_hash, read_png_ihdr_dimensions,
    resolve_clipboard_image_payload, resolve_clipboard_text_or_image_payload,
    secondary_payload_fingerprint, select_advertised_mime,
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
    WIN_FORMAT_CAN_INCLUDE_IN_HISTORY, WIN_FORMAT_CAN_UPLOAD_TO_CLOUD,
    WIN_FORMAT_CLIPBOARD_VIEWER_IGNORE, WIN_FORMAT_EXCLUDE_MONITOR,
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
pub use x11_incr::{
    X11_INCR_CHUNK_IDLE_TIMEOUT, X11_INCR_READ_TOTAL_TIMEOUT, X11_INCR_WRITE_CHUNK_BYTES,
    X11IncrReadAccumulator, X11IncrReadClock, X11IncrReadStep, X11IncrStartEffects,
    X11IncrWriteTable, X11IncrWriteTransfer, is_x11_selection_owner_torn,
    trim_utf8_bytes_to_char_boundary,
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
        || file_count > cbx_model::AppConfig::MAX_CAPTURED_FILE_LIST_ENTRIES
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
        if raw.files.len() > cbx_model::AppConfig::MAX_CAPTURED_FILE_LIST_ENTRIES {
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

/// Pure-safe change processor shared across native Win32, macOS, X11, and Wayland watcher threads.
#[derive(Clone)]
pub struct NativeChangeProcessor {
    pub backend: Arc<dyn ClipboardBackend>,
    pub gate: CaptureGate,
    pub suppressor: SelfWriteSuppressor,
    pub foreground_probe: ForegroundWindowProbe,
    pub on_event: Arc<ClipboardEventHandler>,
}

impl NativeChangeProcessor {
    pub fn new(
        backend: Arc<dyn ClipboardBackend>,
        gate: CaptureGate,
        suppressor: SelfWriteSuppressor,
        foreground_probe: ForegroundWindowProbe,
        on_event: ClipboardEventHandler,
    ) -> Self {
        Self {
            backend,
            gate,
            suppressor,
            foreground_probe,
            on_event: Arc::new(on_event),
        }
    }

    /// Processes an incoming OS clipboard notification using `probe_fn` to read formats and payload.
    ///
    /// `pre_coalesced_ms` specifies how many milliseconds the native watcher loop already waited
    /// to coalesce rapid consecutive clipboard updates (e.g. Excel / WPS multi-step writes).
    pub fn process_change<P>(&self, pre_coalesced_ms: u64, mut probe_fn: P)
    where
        P: FnMut(bool, Option<&str>, Option<&str>) -> NativeClipboardProbe,
    {
        if self.gate.is_paused() {
            return;
        }

        let entry_seq = self.backend.sequence_number();
        if self.suppressor.should_ignore_sequence(entry_seq) {
            return;
        }

        if self.gate.take_ignore_next_once() {
            if let Some(seq) = entry_seq {
                self.suppressor
                    .suppress_sequence(seq, SEQUENCE_SUPPRESS_TTL);
            }
            return;
        }

        let win_info = (self.foreground_probe)();
        let static_backoff = clipboard_backoff_ms_for_window(
            win_info.app_name.as_deref(),
            win_info.app_id.as_deref(),
        );
        let quirk_backoff = self
            .gate
            .resolve_read_backoff_ms(win_info.app_name.as_deref(), win_info.app_id.as_deref());
        let app_backoff_ms = static_backoff.max(quirk_backoff);
        let remaining_backoff_ms = app_backoff_ms.saturating_sub(pre_coalesced_ms);
        if remaining_backoff_ms > 0 {
            thread::sleep(Duration::from_millis(remaining_backoff_ms));
            let after_seq = self.backend.sequence_number();
            if is_clipboard_sequence_superseded(entry_seq, after_seq)
                || self.suppressor.should_ignore_sequence(after_seq)
            {
                return;
            }
        }

        let mut delay_saving_backed_off =
            app_backoff_ms > 0 || pre_coalesced_ms >= DELAY_SAVING_BACKOFF_MS;
        let check_confidential = self.gate.ignores_confidential();

        let captured = retry_clipboard_op(|| {
            if self.gate.is_paused() {
                return Ok(None);
            }
            match probe_fn(
                check_confidential,
                win_info.app_name.as_deref(),
                win_info.app_id.as_deref(),
            ) {
                NativeClipboardProbe::ConfidentialBlocked => Ok(None),
                NativeClipboardProbe::Busy(reason) => Err(reason),
                NativeClipboardProbe::Ready {
                    formats,
                    native_formats,
                    os_confidential,
                    outcome,
                } => {
                    if !delay_saving_backed_off && has_delay_saving_format(&formats) {
                        delay_saving_backed_off = true;
                        thread::sleep(Duration::from_millis(DELAY_SAVING_BACKOFF_MS));
                        let after_seq = self.backend.sequence_number();
                        if is_clipboard_sequence_superseded(entry_seq, after_seq)
                            || self.suppressor.should_ignore_sequence(after_seq)
                        {
                            return Ok(None);
                        }
                        return Err("delay-saving clipboard format backoff".to_owned());
                    }
                    if self.gate.should_skip_capture_with_os_marker(
                        win_info.app_name.as_deref(),
                        win_info.app_id.as_deref(),
                        win_info.window_title.as_deref(),
                        &formats,
                        check_confidential && os_confidential,
                    ) {
                        return Ok(None);
                    }
                    match outcome {
                        ClipboardReadOutcome::Captured(payload, hash) => {
                            if let ClipboardPayload::Files { ref paths } = payload
                                && should_skip_file_list_capture(
                                    self.gate.captures_file_manager_files(),
                                    paths.len(),
                                    win_info.app_name.as_deref(),
                                    win_info.app_id.as_deref(),
                                )
                            {
                                return Ok(None);
                            }
                            Ok(Some((payload, hash, native_formats)))
                        }
                        ClipboardReadOutcome::Skipped => Ok(None),
                        ClipboardReadOutcome::TransientFailure => {
                            Err("transient atomic clipboard snapshot drift".to_owned())
                        }
                        ClipboardReadOutcome::Empty => {
                            if !formats.is_empty() {
                                Err("transient empty clipboard read while formats advertised"
                                    .to_owned())
                            } else {
                                Ok(None)
                            }
                        }
                    }
                }
            }
        });

        let Ok(Some((payload, hash, native_formats))) = captured else {
            return;
        };

        if self.gate.is_paused()
            || self
                .suppressor
                .should_ignore_sequence(self.backend.sequence_number())
        {
            return;
        }
        let secondary_fp = secondary_payload_fingerprint(&payload);
        let ignored = match secondary_fp.as_deref() {
            Some(sec) => self.suppressor.should_ignore_any(&[hash.as_str(), sec]),
            None => self.suppressor.should_ignore(&hash),
        };
        if ignored {
            return;
        }

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);

        let safe_window_title = win_info.window_title.filter(|title| {
            let private_by_name = win_info
                .app_name
                .as_deref()
                .is_some_and(|name| is_private_browser_window_title(name, Some(title)));
            let private_by_id = win_info
                .app_id
                .as_deref()
                .is_some_and(|id| is_private_browser_window_title(id, Some(title)));
            let private_generic = is_private_browser_window_title("", Some(title));
            !(private_by_name || private_by_id || private_generic)
        });

        (self.on_event)(CapturedClipboardEvent {
            payload,
            native_formats,
            source_app_name: win_info.app_name,
            source_app_id: win_info.app_id,
            source_window_title: safe_window_title,
            captured_at_ms: now_ms,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_backoff_and_deferred_image_helpers_behave_accurately() {
        let mut calls = 0usize;
        let ok = retry_clipboard_op_with(
            CLIPBOARD_LOCK_MAX_ATTEMPTS,
            Duration::ZERO,
            || {
                calls += 1;
                if calls < 3 { Err("busy") } else { Ok("ready") }
            },
            |_| {},
        );
        assert_eq!(ok, Ok("ready"));
        assert_eq!(calls, 3);

        assert_eq!(next_watcher_backoff_ms(0), 250);
        assert_eq!(next_watcher_backoff_ms(1), 500);
        assert_eq!(next_watcher_backoff_ms(2), 1_000);
        assert_eq!(next_watcher_backoff_ms(3), 2_000);

        assert_eq!(clipboard_backoff_ms_for_window(Some("mstsc.exe"), None), 80);
        assert!(is_clipboard_sequence_superseded(Some(10), Some(11)));
        assert!(!is_clipboard_sequence_superseded(Some(10), Some(10)));
        assert!(should_skip_deferred_image_read(
            false,
            &["Link Source".to_owned(), "ObjectLink".to_owned()]
        ));
        assert!(!should_skip_deferred_image_read(
            false,
            &["Adobe Photoshop Image".to_owned()]
        ));
        assert!(is_forbidden_native_raw_format("Adobe Photoshop Image"));
    }

    #[test]
    fn counterexample_file_manager_copies_capture_bounded_files_by_default_and_respect_gate_opt_out()
     {
        let raw_fm = RawClipboardData {
            formats: vec!["CF_HDROP".to_owned()],
            files: vec![
                r"C:\Temp\report.pdf".to_owned(),
                r"C:\Temp\diagram.png".to_owned(),
            ],
            ..RawClipboardData::default()
        };
        let fm_out =
            classify_raw_clipboard_data(raw_fm, Some("explorer.exe"), None, || None, || None);
        assert!(matches!(
            fm_out,
            ClipboardReadOutcome::Captured(ClipboardPayload::Files { ref paths }, _)
                if paths.len() == 2
        ));

        let oversized_fm = RawClipboardData {
            formats: vec!["CF_HDROP".to_owned()],
            files: (0..=cbx_model::AppConfig::MAX_CAPTURED_FILE_LIST_ENTRIES)
                .map(|idx| format!(r"C:\Temp\batch_{idx}.txt"))
                .collect(),
            ..RawClipboardData::default()
        };
        assert_eq!(
            classify_raw_clipboard_data(oversized_fm, Some("Finder"), None, || None, || None),
            ClipboardReadOutcome::Skipped
        );

        let raw_html = RawClipboardData {
            formats: vec!["HTML Format".to_owned()],
            html: Some("<div>Pure <b>HTML</b> Copy</div>".to_owned()),
            ..RawClipboardData::default()
        };
        let out = classify_raw_clipboard_data(raw_html, Some("Feishu"), None, || None, || None);
        assert!(matches!(
            out,
            ClipboardReadOutcome::Captured(ClipboardPayload::RichText { ref plain, .. }, _)
                if plain == "Pure HTML Copy"
        ));
    }

    #[test]
    fn property_file_list_capture_gate_enforces_count_bounds_and_file_manager_toggle() {
        let max_entries = cbx_model::AppConfig::MAX_CAPTURED_FILE_LIST_ENTRIES;
        for capture_enabled in [false, true] {
            for &(app_name, app_id, is_fm) in &[
                (Some("explorer.exe"), None, true),
                (Some("Finder"), Some("com.apple.finder"), true),
                (Some("Files"), Some("org.gnome.Nautilus"), true),
                (Some("Code.exe"), None, false),
                (None, None, false),
            ] {
                for count in [0_usize, 1, 8, max_entries, max_entries + 1, 512] {
                    let skipped =
                        should_skip_file_list_capture(capture_enabled, count, app_name, app_id);
                    let expected_skip =
                        count == 0 || count > max_entries || (!capture_enabled && is_fm);
                    assert_eq!(skipped, expected_skip);
                }
            }
        }
    }

    #[test]
    fn default_batch_methods_and_change_processor_propagate_native_formats() {
        use std::sync::Mutex;

        use cbx_model::{AppConfig, OsKind};

        #[derive(Default)]
        struct MockClip(Mutex<Option<ClipboardPayload>>);

        impl ClipboardBackend for MockClip {
            fn sequence_number(&self) -> Option<u64> {
                Some(42)
            }
            fn has_confidential_marker(&self) -> bool {
                false
            }
            fn native_png_format_name(&self) -> &'static str {
                "PNG"
            }
            fn read_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError> {
                Ok(self.0.lock().ok().and_then(|g| g.clone()))
            }
            fn write_payload(
                &self,
                payload: &ClipboardPayload,
                _suppressor: &SelfWriteSuppressor,
            ) -> Result<(), PlatformError> {
                if let Ok(mut g) = self.0.lock() {
                    *g = Some(payload.clone());
                }
                Ok(())
            }
            fn clear(&self, _suppressor: &SelfWriteSuppressor) -> Result<(), PlatformError> {
                if let Ok(mut g) = self.0.lock() {
                    *g = None;
                }
                Ok(())
            }
            fn start_watcher(
                &self,
                _gate: CaptureGate,
                _suppressor: SelfWriteSuppressor,
                _foreground_probe: ForegroundWindowProbe,
                _on_event: ClipboardEventHandler,
            ) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError> {
                Err(PlatformError::Unsupported("mock".to_owned()))
            }
        }

        let backend = Arc::new(MockClip::default());
        let sup = SelfWriteSuppressor::new();
        let batch = ClipboardWriteBatch::with_native_formats(
            ClipboardPayload::Text {
                plain: "A1\tB1".to_owned(),
            },
            vec![CapturedNativeFormat {
                os_kind: OsKind::Windows,
                format_name: "Biff12".to_owned(),
                bytes: vec![0xB1, 0xFF],
            }],
        );
        assert_eq!(backend.write_batch(&batch, &sup), Ok(()));
        assert_eq!(
            backend.read_batch_snapshot(),
            Ok(Some(ClipboardWriteBatch::primary_only(
                batch.primary.clone()
            )))
        );

        let events: Arc<Mutex<Vec<CapturedClipboardEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_sink = Arc::clone(&events);
        let processor = NativeChangeProcessor::new(
            backend,
            CaptureGate::from_config(&AppConfig::default()),
            SelfWriteSuppressor::new(),
            Arc::new(|| ActiveWindowInfo {
                app_name: Some("EXCEL.EXE".to_owned()),
                app_id: None,
                window_title: None,
            }),
            Box::new(move |ev| {
                if let Ok(mut guard) = events_sink.lock() {
                    guard.push(ev);
                }
            }),
        );

        processor.process_change(0, |_, _, _| {
            let payload = ClipboardPayload::Text {
                plain: "A1\tB1".to_owned(),
            };
            let hash = payload_hash(&payload);
            NativeClipboardProbe::Ready {
                formats: vec!["CF_UNICODETEXT".to_owned(), "Biff12".to_owned()],
                native_formats: vec![CapturedNativeFormat {
                    os_kind: OsKind::Windows,
                    format_name: "Biff12".to_owned(),
                    bytes: vec![0x01, 0x02, 0x03],
                }],
                os_confidential: false,
                outcome: ClipboardReadOutcome::Captured(payload, hash),
            }
        });

        let captured = events.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].native_formats.len(), 1);
        assert_eq!(captured[0].native_formats[0].format_name, "Biff12");
        assert_eq!(captured[0].native_formats[0].bytes, vec![0x01, 0x02, 0x03]);
    }

    #[test]
    fn counterexample_photoshop_and_illustrator_image_selections_are_captured_not_skipped() {
        let Some((png_bytes, w, h)) = encode_rgba8_to_png(2, 2, [255u8, 0, 128, 180].repeat(4))
        else {
            return;
        };

        // 1. Photoshop selection with native PNG + "Adobe Photoshop Image" + "8BPS" (no text).
        let raw_ps_png = RawClipboardData {
            formats: vec![
                "Adobe Photoshop Image".to_owned(),
                "8BPS".to_owned(),
                "PNG".to_owned(),
            ],
            has_image: true,
            native_png: Some(png_bytes.clone()),
            ..RawClipboardData::default()
        };
        assert!(matches!(
            classify_raw_clipboard_data(raw_ps_png, Some("Photoshop.exe"), None, || None, || None),
            ClipboardReadOutcome::Captured(ClipboardPayload::Image { width, height, .. }, _)
                if (width, height) == (w, h)
        ));

        // 2. Photoshop / Illustrator selection exposing only CF_DIB / TIFF fallback without PNG.
        let fb_png = png_bytes.clone();
        let raw_ps_dib = RawClipboardData {
            formats: vec!["8BPS".to_owned(), "CF_DIB".to_owned()],
            has_image: true,
            native_png: None,
            ..RawClipboardData::default()
        };
        assert!(matches!(
            classify_raw_clipboard_data(
                raw_ps_dib,
                Some("Photoshop.exe"),
                None,
                || None,
                move || Some((fb_png, w, h)),
            ),
            ClipboardReadOutcome::Captured(ClipboardPayload::Image { width, height, .. }, _)
                if (width, height) == (w, h)
        ));
    }

    #[test]
    fn property_word_link_and_design_text_skip_fallback_raster_while_pure_images_succeed() {
        let Some((png_bytes, w, h)) = encode_rgba8_to_png(1, 1, vec![10, 20, 30, 255]) else {
            return;
        };

        for has_word_link in [false, true] {
            for has_design_fmt in [false, true] {
                for has_text in [false, true] {
                    let mut formats = vec!["CF_DIB".to_owned()];
                    if has_word_link {
                        formats.push("Link Source".to_owned());
                        formats.push("ObjectLink".to_owned());
                    }
                    if has_design_fmt {
                        formats.push("AICB".to_owned());
                    }
                    let fallback_invoked = Arc::new(AtomicBool::new(false));
                    let flag = Arc::clone(&fallback_invoked);
                    let fb = png_bytes.clone();
                    let raw = RawClipboardData {
                        formats,
                        plain_text: has_text.then(|| "Design paragraph".to_owned()),
                        has_image: true,
                        native_png: None,
                        ..RawClipboardData::default()
                    };
                    let out = classify_raw_clipboard_data(
                        raw,
                        Some("DesignSuite"),
                        None,
                        || None,
                        move || {
                            flag.store(true, Ordering::Release);
                            Some((fb, w, h))
                        },
                    );
                    if has_word_link || (has_design_fmt && has_text) {
                        assert!(
                            !fallback_invoked.load(Ordering::Acquire),
                            "fallback rasterization must be skipped when word_link={has_word_link}, design={has_design_fmt}, text={has_text}"
                        );
                    } else if !has_text {
                        assert!(matches!(
                            out,
                            ClipboardReadOutcome::Captured(ClipboardPayload::Image { .. }, _)
                        ));
                    }
                }
            }
        }
    }

    #[test]
    fn counterexample_x11_dual_channel_image_batch_suppresses_staged_temp_png_file_echo() {
        struct SequenceLessX11Mock;
        impl ClipboardBackend for SequenceLessX11Mock {
            fn sequence_number(&self) -> Option<u64> {
                None
            }
            fn has_confidential_marker(&self) -> bool {
                false
            }
            fn native_png_format_name(&self) -> &'static str {
                "image/png"
            }
            fn read_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError> {
                Ok(None)
            }
            fn write_payload(
                &self,
                _payload: &ClipboardPayload,
                _suppressor: &SelfWriteSuppressor,
            ) -> Result<(), PlatformError> {
                Ok(())
            }
            fn clear(&self, _suppressor: &SelfWriteSuppressor) -> Result<(), PlatformError> {
                Ok(())
            }
            fn start_watcher(
                &self,
                _gate: CaptureGate,
                _suppressor: SelfWriteSuppressor,
                _foreground_probe: ForegroundWindowProbe,
                _on_event: ClipboardEventHandler,
            ) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError> {
                Err(PlatformError::Unsupported("mock".to_owned()))
            }
        }

        let Some((png_bytes, w, h)) = encode_rgba8_to_png(2, 2, vec![255; 16]) else {
            return;
        };
        let staged_path = "/tmp/clipboardx_staging/clip_0042.png".to_owned();
        let batch = ClipboardWriteBatch::primary_only(ClipboardPayload::Image {
            png_bytes: png_bytes.clone(),
            width: w,
            height: h,
        })
        .with_staged_file_paths(vec![staged_path.clone()]);
        let suppressor = SelfWriteSuppressor::default();
        let backend = SequenceLessX11Mock;

        assert!(execute_suppressed_write_batch(&backend, &batch, &suppressor, || Ok(())).is_ok());

        // Simulate X11 watcher reading back both `image/png` and `text/uri-list` while `xterm` is
        // focused (not an IM chat app), so the classifier yields `ClipboardPayload::Files`.
        let raw = RawClipboardData {
            formats: vec!["image/png".to_owned(), "text/uri-list".to_owned()],
            files: vec![staged_path],
            native_png: Some(png_bytes),
            has_image: true,
            ..RawClipboardData::default()
        };
        let outcome =
            classify_raw_clipboard_data(raw, Some("xterm"), Some("xterm"), || None, || None);
        let read_back_hash = match outcome {
            ClipboardReadOutcome::Captured(ClipboardPayload::Files { .. }, hash) => Some(hash),
            _ => None,
        };
        assert!(
            read_back_hash
                .as_deref()
                .is_some_and(|h| suppressor.should_ignore(h)),
            "staged temp PNG file list read back from our own dual-channel X11 write must be suppressed"
        );
    }

    #[test]
    fn counterexample_internal_paste_staging_files_are_permanently_immune_from_recapture() {
        let staging_paths = [
            "/home/alice/.local/share/clipboardx/paste_staging/clipboardx-0123456789abcdef.png",
            r"C:\Users\alice\AppData\Roaming\ClipboardX\paste_staging\clipboardx-fedcba9876543210.png",
            "file:///home/alice/.local/share/clipboardx/paste_staging/clipboardx-0123456789abcdef.png",
        ];
        for path in staging_paths {
            assert!(is_internal_paste_staging_path(path));
            let raw = RawClipboardData {
                formats: vec!["image/png".to_owned(), "text/uri-list".to_owned()],
                files: vec![path.to_owned()],
                has_image: true,
                ..RawClipboardData::default()
            };
            assert!(matches!(
                classify_raw_clipboard_data(
                    raw,
                    Some("nautilus"),
                    Some("nautilus"),
                    || None,
                    || None
                ),
                ClipboardReadOutcome::Skipped
            ));
        }

        // Ordinary user PNG files outside `paste_staging/clipboardx-<16-hex>.png` remain capturable.
        assert!(!is_internal_paste_staging_path(
            "/home/alice/Pictures/clipboardx-0123456789abcdef.png"
        ));
        assert!(!is_internal_paste_staging_path(
            "/home/alice/paste_staging/vacation.png"
        ));
    }

    #[test]
    fn property_suppressed_write_batch_covers_primary_and_staged_file_representations() {
        const SAMPLE_PATHS: &[&str] = &[
            "/tmp/cbx/clip 1.png",
            r"/tmp/cbx/a\b.png",
            "/home/user/.cache/clipboardx/paste_staging/shot_99.png",
            "file:///tmp/cbx/pre_encoded%20img.png",
        ];

        for (idx, &sample_path) in SAMPLE_PATHS.iter().enumerate() {
            let batch = ClipboardWriteBatch::primary_only(ClipboardPayload::Image {
                png_bytes: vec![0x89, b'P', b'N', b'G', idx as u8],
                width: 4,
                height: 4,
            })
            .with_staged_file_paths(vec![sample_path.to_owned()]);
            let fps = collect_batch_suppression_fingerprints(&batch);
            let primary_fp = payload_hash(&batch.primary);
            assert!(fps.contains(&primary_fp));

            let uri_list = encode_uri_list_paths(&batch.staged_file_paths);
            let parsed_paths = parse_uri_list_paths(&uri_list);
            let files_fp = payload_hash(&ClipboardPayload::Files {
                paths: parsed_paths,
            });
            assert!(
                fps.contains(&files_fp),
                "missing URI-roundtripped Files fingerprint for staged path {sample_path}"
            );
        }
    }

    #[test]
    fn counterexample_native_change_processor_forwards_safe_window_title_and_strips_private_browsing_title()
     {
        use std::sync::Mutex;

        use cbx_model::AppConfig;

        struct NoopClip;
        impl ClipboardBackend for NoopClip {
            fn sequence_number(&self) -> Option<u64> {
                Some(100)
            }
            fn has_confidential_marker(&self) -> bool {
                false
            }
            fn native_png_format_name(&self) -> &'static str {
                "PNG"
            }
            fn read_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError> {
                Ok(None)
            }
            fn write_payload(
                &self,
                _payload: &ClipboardPayload,
                _suppressor: &SelfWriteSuppressor,
            ) -> Result<(), PlatformError> {
                Ok(())
            }
            fn clear(&self, _suppressor: &SelfWriteSuppressor) -> Result<(), PlatformError> {
                Ok(())
            }
            fn start_watcher(
                &self,
                _gate: CaptureGate,
                _suppressor: SelfWriteSuppressor,
                _foreground_probe: ForegroundWindowProbe,
                _on_event: ClipboardEventHandler,
            ) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError> {
                Err(PlatformError::Unsupported("mock".to_owned()))
            }
        }

        for (app, raw_title, expected_forwarded) in [
            (
                "chrome.exe",
                "Issue #12 · ClipboardX - Google Chrome",
                Some("Issue #12 · ClipboardX - Google Chrome"),
            ),
            (
                "msedge.exe",
                "Bank Portal - InPrivate - Microsoft Edge",
                None,
            ),
            (
                "chrome.exe",
                "Private Search - Incognito - Google Chrome",
                None,
            ),
            (
                "firefox.exe",
                "Account Page - 隐私浏览 - Mozilla Firefox",
                None,
            ),
        ] {
            let backend = Arc::new(NoopClip);
            let events: Arc<Mutex<Vec<CapturedClipboardEvent>>> = Arc::new(Mutex::new(Vec::new()));
            let events_sink = Arc::clone(&events);
            let cfg = AppConfig {
                ignore_private_browsing: false,
                ..AppConfig::default()
            };
            let app_owned = app.to_owned();
            let title_owned = raw_title.to_owned();
            let processor = NativeChangeProcessor::new(
                backend,
                CaptureGate::from_config(&cfg),
                SelfWriteSuppressor::new(),
                Arc::new(move || ActiveWindowInfo {
                    app_name: Some(app_owned.clone()),
                    app_id: None,
                    window_title: Some(title_owned.clone()),
                }),
                Box::new(move |ev| {
                    if let Ok(mut guard) = events_sink.lock() {
                        guard.push(ev);
                    }
                }),
            );
            processor.process_change(0, |_, _, _| {
                let payload = ClipboardPayload::Text {
                    plain: "ordinary text".to_owned(),
                };
                let hash = payload_hash(&payload);
                NativeClipboardProbe::Ready {
                    formats: vec!["CF_UNICODETEXT".to_owned()],
                    native_formats: Vec::new(),
                    os_confidential: false,
                    outcome: ClipboardReadOutcome::Captured(payload, hash),
                }
            });
            let captured = events.lock().map(|g| g.clone()).unwrap_or_default();
            assert_eq!(captured.len(), 1);
            assert_eq!(
                captured[0].source_window_title.as_deref(),
                expected_forwarded,
                "unexpected forwarded window title for app={app} raw={raw_title}"
            );
        }
    }
}
