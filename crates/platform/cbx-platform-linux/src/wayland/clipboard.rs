//! Pure-safe Linux Wayland [`ClipboardBackend`] implementation with zero third-party clipboard crate.
//!
//! Prefers the pure-Rust native Wayland data-control Unix socket client (`ext-data-control-v1` /
//! `zwlr-data-control-v1`) for multi-MIME publishing, event-driven watching, and zero-subprocess
//! reads, with bounded timeout-guarded `wl-paste` / `wl-copy` fallback when native data-control is
//! unavailable, plus real-time capability probing and `resume_baseline_epoch` post-pause resync.

#[cfg(target_os = "linux")]
use std::io::{BufRead, BufReader};
#[cfg(target_os = "linux")]
use std::process::Child;
#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::Mutex;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "linux")]
use std::sync::mpsc;
#[cfg(target_os = "linux")]
use std::thread;
#[cfg(target_os = "linux")]
use std::thread::JoinHandle;

#[cfg(target_os = "linux")]
use super::watch_supervisor::SupervisedWaylandWatchSubscription;
#[cfg(target_os = "linux")]
use crate::ffi::wayland_mime::NativeWatchExitReason;

#[cfg(target_os = "linux")]
use crate::ffi::gnome_bridge::{
    GnomeBridgeWatcherHandle, gnome_bridge_clear, gnome_bridge_list_mimes, gnome_bridge_read_mime,
    gnome_bridge_write_batch, probe_gnome_bridge_active, spawn_gnome_bridge_watcher,
};
#[cfg(target_os = "linux")]
use crate::ffi::portal_clipboard::{
    PortalClipboardWatcherHandle, is_portal_clipboard_fallback_allowed, portal_clipboard_clear,
    portal_clipboard_list_mimes, portal_clipboard_read_mime, portal_clipboard_write_batch,
    spawn_portal_clipboard_watcher,
};
#[cfg(target_os = "linux")]
use crate::ffi::wayland_data_control::{
    NativeDataControlAvailability, NativeWaylandWatcher, clear_native_selection,
    finish_confidential_write, list_native_mimes, probe_native_availability,
    read_native_selection_mimes, start_native_watcher, write_native_selection_batch,
    write_owned_confidential_text,
};
pub use crate::ffi::wl_cli::{build_wl_copy_args, wl_copy_help_supports_sensitive};
#[cfg(target_os = "linux")]
use crate::ffi::wl_cli::{
    run_wl_copy_input, run_wl_paste_bounded, try_spawn_wl_paste_watch_child,
    wl_copy_supports_sensitive_flag, wl_paste_supports_watch_flag,
};

use cbx_domain::{
    ClipboardEventHandler, ClipboardPayload, ClipboardWatchMode, ClipboardWriteBatch, PlatformError,
};
use cbx_platform_shared::{
    CaptureGate, ClipboardBackend, ClipboardWatchSubscription, ForegroundWindowProbe,
    SelfWriteSuppressor,
};
#[cfg(target_os = "linux")]
use cbx_platform_shared::{
    ClipboardReadOutcome, ClipboardWriteReceipt, MAX_CLIP_TEXT_BYTES, NativeChangeProcessor,
    NativeClipboardProbe, OWNED_CONFIDENTIAL_CLIPBOARD_FORMAT, RawClipboardData,
    WaylandImagePollThrottle, WaylandWatchStreamTracker, classify_raw_clipboard_data,
    collect_wayland_probe_mimes, compute_wayland_formats_hash, compute_wayland_probe_fingerprint,
    encode_uri_list_paths, execute_suppressed_clear, execute_suppressed_write,
    execute_suppressed_write_batch, is_linux_confidential_target_name,
    normalize_html_for_clipboard_write, parse_uri_list_paths,
    select_advertised_mimes_in_priority_order, should_resync_wayland_baseline, sleep_interruptible,
};

#[cfg(target_os = "linux")]
const MAX_WL_IMAGE_BYTES: usize = 32 * 1024 * 1024;
#[cfg(target_os = "linux")]
const WAYLAND_POLL_INTERVAL_MS: u64 = 350;

/// Pure classifier mapping a `wl-paste --list-types` probe result into [`ClipboardWatchMode`].
///
/// When `wl-paste` supports `--watch` and the compositor exposes `ext-data-control-v1` or
/// `zwlr-data-control-v1` (either returning current types or reporting `"Nothing is copied"`),
/// resolves to [`ClipboardWatchMode::WaylandDataControlEventStream`]; compositors denying
/// background `data-control` access resolve to [`ClipboardWatchMode::WaylandCompositorRestricted`].
pub fn classify_wayland_watch_probe_with_stream(
    has_wayland_display: bool,
    wl_paste_found: bool,
    wl_paste_supports_watch: bool,
    exit_success: bool,
    stderr_text: &str,
) -> ClipboardWatchMode {
    if !has_wayland_display || !wl_paste_found {
        return ClipboardWatchMode::Unavailable;
    }
    let active_mode = if wl_paste_supports_watch {
        ClipboardWatchMode::WaylandDataControlEventStream
    } else {
        ClipboardWatchMode::WaylandDataControlPolling
    };
    if exit_success {
        return active_mode;
    }
    let low = stderr_text.to_ascii_lowercase();
    if low.contains("nothing is copied") || low.contains("no selection") {
        return active_mode;
    }
    if low.contains("does not support")
        || low.contains("not supported")
        || low.contains("data-control")
        || low.contains("data_control")
        || low.contains("zwlr_data_control")
        || low.contains("ext_data_control")
    {
        return ClipboardWatchMode::WaylandCompositorRestricted;
    }
    ClipboardWatchMode::Unavailable
}

/// Resolves Wayland clipboard watch priority across native `ext/zwlr-data-control`, the GNOME
/// Shell companion D-Bus bridge, optional XDG Portal Clipboard fallback, and `wl-paste` probes.
pub const fn resolve_wayland_watch_mode_priority(
    native_data_control_available: bool,
    native_compositor_restricted: bool,
    gnome_bridge_active: bool,
    portal_clipboard_allowed: bool,
    wl_paste_fallback: ClipboardWatchMode,
) -> ClipboardWatchMode {
    if native_data_control_available {
        return ClipboardWatchMode::WaylandDataControlEventStream;
    }
    if gnome_bridge_active {
        return ClipboardWatchMode::WaylandGnomeShellBridge;
    }
    if portal_clipboard_allowed {
        return ClipboardWatchMode::WaylandPortalClipboard;
    }
    if native_compositor_restricted {
        return ClipboardWatchMode::WaylandCompositorRestricted;
    }
    wl_paste_fallback
}

/// Pure classifier mapping a `wl-paste --list-types` probe result into [`ClipboardWatchMode`]
/// assuming modern `wl-clipboard` (`wl-paste --watch` supported).
pub fn classify_wayland_watch_probe(
    has_wayland_display: bool,
    wl_paste_found: bool,
    exit_success: bool,
    stderr_text: &str,
) -> ClipboardWatchMode {
    classify_wayland_watch_probe_with_stream(
        has_wayland_display,
        wl_paste_found,
        true,
        exit_success,
        stderr_text,
    )
}

/// Parsed `CLIPBOARD_STATE` event emitted by `wl-paste --watch` (`wl-clipboard` 2.3.0+).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaylandWatchEventState {
    Data,
    Empty,
    Sensitive,
}

/// Parses a single stdout line from the `wl-paste --watch` bridge (`${CLIPBOARD_STATE:-data}`).
pub fn parse_wayland_watch_event_state(line: &str) -> WaylandWatchEventState {
    match line.trim().to_ascii_lowercase().as_str() {
        "nil" | "clear" => WaylandWatchEventState::Empty,
        "sensitive" => WaylandWatchEventState::Sensitive,
        _ => WaylandWatchEventState::Data,
    }
}

/// Returns `true` when a `wl-paste --watch` event should invoke `wl-paste` to inspect the
/// selection. Empty (`nil`/`clear`) and confidential (`sensitive` when `check_confidential`)
/// events short-circuit without spawning `wl-paste` or touching secret plaintext.
pub const fn should_probe_wayland_watch_event(
    state: WaylandWatchEventState,
    check_confidential: bool,
) -> bool {
    match state {
        WaylandWatchEventState::Data => true,
        WaylandWatchEventState::Empty => false,
        WaylandWatchEventState::Sensitive => !check_confidential,
    }
}

/// Isolated Linux Wayland data-control clipboard backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxWaylandClipboardBackend;

impl LinuxWaylandClipboardBackend {
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(target_os = "linux")]
fn write_wayland_batch_once(batch: &ClipboardWriteBatch) -> Result<(), PlatformError> {
    match write_native_selection_batch(batch) {
        Ok(()) => return Ok(()),
        Err(PlatformError::Unsupported(_)) => {}
        Err(err) => {
            tracing::debug!(error = %err, "native Wayland selection write failed; trying fallbacks");
        }
    }
    if gnome_bridge_write_batch(batch).is_ok() {
        return Ok(());
    }
    if portal_clipboard_write_batch(batch).is_ok() {
        return Ok(());
    }
    let confidential = batch.sensitivity.is_confidential();
    let supports_sensitive = confidential && wl_copy_supports_sensitive_flag();
    let run_typed = |mime: &'static str, bytes: &[u8]| {
        let args = build_wl_copy_args(mime, confidential, supports_sensitive);
        run_wl_copy_input(&args, bytes)
    };
    match &batch.primary {
        ClipboardPayload::Text { plain } => run_typed("text/plain;charset=utf-8", plain.as_bytes()),
        ClipboardPayload::RichText { plain, html, rtf } => {
            if let Some(h) = html {
                let clean = normalize_html_for_clipboard_write(h);
                if !clean.is_empty() {
                    return run_typed("text/html", clean.as_bytes());
                }
            }
            if let Some(r) = rtf
                && !r.is_empty()
            {
                return run_typed("text/rtf", r.as_bytes());
            }
            run_typed("text/plain;charset=utf-8", plain.as_bytes())
        }
        ClipboardPayload::Image { png_bytes, .. } => run_typed("image/png", png_bytes),
        ClipboardPayload::Files { paths } => {
            let uri_list = encode_uri_list_paths(paths);
            run_typed("text/uri-list", uri_list.as_bytes())
        }
    }
}

#[cfg(target_os = "linux")]
fn list_wayland_formats() -> Result<Vec<String>, ClipboardWatchMode> {
    let has_display = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    if !has_display {
        return Err(ClipboardWatchMode::Unavailable);
    }
    match list_native_mimes() {
        Ok(mimes) => return Ok(mimes),
        Err(NativeDataControlAvailability::CompositorRestricted) => {
            if let Ok(mimes) = gnome_bridge_list_mimes() {
                return Ok(mimes);
            }
            if let Ok(mimes) = portal_clipboard_list_mimes() {
                return Ok(mimes);
            }
            return Err(ClipboardWatchMode::WaylandCompositorRestricted);
        }
        Err(NativeDataControlAvailability::NoWaylandSocket) => {}
        Err(NativeDataControlAvailability::Available(_)) => {}
    }
    let Some(out) = run_wl_paste_bounded(&["--list-types"], 64 * 1024) else {
        return Err(ClipboardWatchMode::Unavailable);
    };
    if out.success {
        let formats = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        return Ok(formats);
    }
    let supports_watch = wl_paste_supports_watch_flag();
    let mode =
        classify_wayland_watch_probe_with_stream(true, true, supports_watch, false, &out.stderr);
    if mode.is_available() {
        Ok(Vec::new())
    } else {
        Err(mode)
    }
}

#[cfg(target_os = "linux")]
fn read_mime_bytes(mime: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let out = run_wl_paste_bounded(&["--no-newline", "--type", mime], max_bytes)?;
    (out.success && !out.stdout.is_empty()).then_some(out.stdout)
}

#[cfg(target_os = "linux")]
fn read_first_advertised_wayland_mime(
    formats: &[String],
    candidates: &[&str],
    max_bytes: usize,
) -> Option<Vec<u8>> {
    for mime in select_advertised_mimes_in_priority_order(formats, candidates) {
        if let Some(bytes) = read_mime_bytes(mime, max_bytes) {
            return Some(bytes);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn probe_wayland_transaction_with_reader(
    formats: Vec<String>,
    check_confidential: bool,
    source_app_name: Option<&str>,
    source_app_id: Option<&str>,
    read_mime: &mut dyn FnMut(&str, usize) -> Option<Vec<u8>>,
) -> NativeClipboardProbe {
    if formats.is_empty() {
        return NativeClipboardProbe::Ready {
            formats,
            native_formats: Vec::new(),
            os_confidential: false,
            outcome: ClipboardReadOutcome::Empty,
        };
    }
    let os_confidential = formats.iter().any(|f| is_linux_confidential_target_name(f));
    if formats
        .iter()
        .any(|format| format == OWNED_CONFIDENTIAL_CLIPBOARD_FORMAT)
        || (check_confidential && os_confidential)
    {
        return NativeClipboardProbe::ConfidentialBlocked;
    }

    let mut read_first = |candidates: &[&str], max_bytes: usize| -> Option<Vec<u8>> {
        for mime in select_advertised_mimes_in_priority_order(&formats, candidates) {
            if let Some(bytes) = read_mime(mime, max_bytes) {
                return Some(bytes);
            }
        }
        None
    };

    let files = read_first(&["text/uri-list"], MAX_CLIP_TEXT_BYTES)
        .map(|b| parse_uri_list_paths(&String::from_utf8_lossy(&b)))
        .unwrap_or_default();

    let plain_text = read_first(
        &["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"],
        MAX_CLIP_TEXT_BYTES,
    )
    .map(|b| String::from_utf8_lossy(&b).into_owned());

    let html = read_first(&["text/html"], MAX_CLIP_TEXT_BYTES)
        .map(|b| String::from_utf8_lossy(&b).into_owned());

    let rtf = read_first(&["text/rtf", "application/rtf"], MAX_CLIP_TEXT_BYTES)
        .map(|b| String::from_utf8_lossy(&b).into_owned());

    let native_png = read_first(&["image/png"], MAX_WL_IMAGE_BYTES);
    let has_image = native_png.is_some();

    let raw = RawClipboardData {
        formats: formats.clone(),
        files,
        atomic_text: None,
        plain_text,
        html,
        rtf,
        has_image,
        native_png,
        deferred_word_link_object: false,
        native_formats: Vec::new(),
    };
    let outcome =
        classify_raw_clipboard_data(raw, source_app_name, source_app_id, || None, || None);

    NativeClipboardProbe::Ready {
        formats,
        native_formats: Vec::new(),
        os_confidential,
        outcome,
    }
}

#[cfg(target_os = "linux")]
fn probe_wayland_transaction(
    check_confidential: bool,
    source_app_name: Option<&str>,
    source_app_id: Option<&str>,
) -> NativeClipboardProbe {
    if let Ok(probe) = read_native_selection_mimes(|mimes, reader| {
        probe_wayland_transaction_with_reader(
            mimes.to_vec(),
            check_confidential,
            source_app_name,
            source_app_id,
            reader,
        )
    }) {
        return probe;
    }

    if let Ok(formats) = gnome_bridge_list_mimes() {
        let mut reader = |mime: &str, max_bytes: usize| gnome_bridge_read_mime(mime, max_bytes);
        return probe_wayland_transaction_with_reader(
            formats,
            check_confidential,
            source_app_name,
            source_app_id,
            &mut reader,
        );
    }

    if let Ok(formats) = portal_clipboard_list_mimes() {
        let mut reader = |mime: &str, max_bytes: usize| portal_clipboard_read_mime(mime, max_bytes);
        return probe_wayland_transaction_with_reader(
            formats,
            check_confidential,
            source_app_name,
            source_app_id,
            &mut reader,
        );
    }

    let Ok(formats) = list_wayland_formats() else {
        return NativeClipboardProbe::Busy("Wayland data-control unavailable".to_owned());
    };
    let mut fallback_reader = |mime: &str, max_bytes: usize| read_mime_bytes(mime, max_bytes);
    probe_wayland_transaction_with_reader(
        formats,
        check_confidential,
        source_app_name,
        source_app_id,
        &mut fallback_reader,
    )
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct WaylandProbeSnapshot {
    formats_hash: [u8; 32],
    light_fingerprint: Option<[u8; 32]>,
    image_fingerprint: Option<[u8; 32]>,
}

#[cfg(target_os = "linux")]
fn probe_wayland_snapshot(
    previous: Option<&WaylandProbeSnapshot>,
    throttle: &mut WaylandImagePollThrottle,
    processor: &NativeChangeProcessor,
) -> Option<WaylandProbeSnapshot> {
    let source = (processor.foreground_probe)();
    if processor.gate.should_skip_capture_with_os_marker(
        source.app_name.as_deref(),
        source.app_id.as_deref(),
        source.window_title.as_deref(),
        &[],
        false,
    ) {
        return None;
    }
    let formats = list_wayland_formats().ok()?;
    let formats_hash = compute_wayland_formats_hash(&formats)?;
    if formats
        .iter()
        .any(|format| format == OWNED_CONFIDENTIAL_CLIPBOARD_FORMAT)
        || (processor.gate.ignores_confidential()
            && formats.iter().any(|f| is_linux_confidential_target_name(f)))
    {
        // Short-circuit confidential password-manager items before materializing any plaintext
        // via `wl-paste --type ...`.
        return Some(WaylandProbeSnapshot {
            formats_hash,
            light_fingerprint: None,
            image_fingerprint: None,
        });
    }
    let probe_mimes = collect_wayland_probe_mimes(&formats);

    let mut light_buffers: Vec<(&'static str, Vec<u8>)> = Vec::with_capacity(probe_mimes.len());
    let mut has_image_png = false;

    for mime in probe_mimes {
        if mime == "image/png" {
            has_image_png = true;
            continue;
        }
        let data = if mime == "text/plain" {
            read_first_advertised_wayland_mime(
                &formats,
                &["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"],
                MAX_CLIP_TEXT_BYTES,
            )
        } else {
            read_first_advertised_wayland_mime(&formats, &[mime], MAX_CLIP_TEXT_BYTES)
        };
        if let Some(bytes) = data {
            light_buffers.push((mime, bytes));
        }
    }

    let borrowed_light: Vec<(&str, &[u8])> = light_buffers
        .iter()
        .map(|(mime, data)| (*mime, data.as_slice()))
        .collect();
    let light_fingerprint = if borrowed_light.is_empty() {
        None
    } else {
        compute_wayland_probe_fingerprint(&formats, &borrowed_light)
    };

    let same_formats_and_light = previous.is_some_and(|prev| {
        prev.formats_hash == formats_hash && prev.light_fingerprint == light_fingerprint
    });

    let image_fingerprint = if !has_image_png {
        None
    } else if !same_formats_and_light {
        throttle.reset();
        read_first_advertised_wayland_mime(&formats, &["image/png"], MAX_WL_IMAGE_BYTES)
            .and_then(|raw| compute_wayland_probe_fingerprint(&formats, &[("image/png", &raw)]))
    } else if !light_buffers.is_empty() {
        previous.and_then(|prev| prev.image_fingerprint)
    } else if throttle.should_probe_image_now() {
        let next_img_fp =
            read_first_advertised_wayland_mime(&formats, &["image/png"], MAX_WL_IMAGE_BYTES)
                .and_then(|raw| {
                    compute_wayland_probe_fingerprint(&formats, &[("image/png", &raw)])
                });
        if previous.is_some_and(|prev| prev.image_fingerprint == next_img_fp) {
            throttle.record_image_unchanged();
        } else {
            throttle.reset();
        }
        next_img_fp
    } else {
        previous.and_then(|prev| prev.image_fingerprint)
    };

    Some(WaylandProbeSnapshot {
        formats_hash,
        light_fingerprint,
        image_fingerprint,
    })
}

#[cfg(target_os = "linux")]
struct WaylandWatchSubscription {
    stop_flag: Arc<AtomicBool>,
    watch_child: Arc<Mutex<Option<Child>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

#[cfg(target_os = "linux")]
impl ClipboardWatchSubscription for WaylandWatchSubscription {
    fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Ok(mut child_slot) = self.watch_child.lock()
            && let Some(mut child) = child_slot.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Ok(mut slot) = self.worker.lock()
            && let Some(handle) = slot.take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for WaylandWatchSubscription {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(target_os = "linux")]
fn run_polling_wayland_watcher(processor: &NativeChangeProcessor, stop_worker: &AtomicBool) {
    let mut throttle = WaylandImagePollThrottle::default();
    let mut was_paused = processor.gate.is_paused();
    let mut seen_resume_epoch = processor.gate.resume_baseline_epoch();
    let mut last_snapshot = if was_paused {
        None
    } else {
        probe_wayland_snapshot(None, &mut throttle, processor)
    };

    while !stop_worker.load(Ordering::Acquire) {
        if !sleep_interruptible(stop_worker, WAYLAND_POLL_INTERVAL_MS) {
            return;
        }
        if processor.gate.is_paused() {
            was_paused = true;
            continue;
        }
        let current_epoch = processor.gate.resume_baseline_epoch();
        if should_resync_wayland_baseline(was_paused, seen_resume_epoch, current_epoch) {
            throttle.reset();
            last_snapshot = probe_wayland_snapshot(None, &mut throttle, processor);
            was_paused = false;
            seen_resume_epoch = current_epoch;
            continue;
        }

        let next_snapshot =
            probe_wayland_snapshot(last_snapshot.as_ref(), &mut throttle, processor);
        if next_snapshot != last_snapshot {
            let has_content = next_snapshot.is_some();
            last_snapshot = next_snapshot;
            throttle.reset();
            if has_content {
                processor.process_change(0, probe_wayland_transaction);
            }
        }
    }
}

#[cfg(target_os = "linux")]
struct NativeWaylandWatchSubscription {
    watcher: NativeWaylandWatcher,
}

#[cfg(target_os = "linux")]
impl ClipboardWatchSubscription for NativeWaylandWatchSubscription {
    fn stop(&mut self) {
        self.watcher.stop();
    }
}

#[cfg(target_os = "linux")]
struct GnomeBridgeWatchSubscription {
    watcher: GnomeBridgeWatcherHandle,
}

#[cfg(target_os = "linux")]
impl ClipboardWatchSubscription for GnomeBridgeWatchSubscription {
    fn stop(&mut self) {
        self.watcher.stop();
    }
}

#[cfg(target_os = "linux")]
struct PortalClipboardWatchSubscription {
    watcher: PortalClipboardWatcherHandle,
}

#[cfg(target_os = "linux")]
fn spawn_native_wayland_watch_once(
    processor: &Arc<NativeChangeProcessor>,
    exit_tx: mpsc::Sender<NativeWatchExitReason>,
) -> Option<Box<dyn ClipboardWatchSubscription>> {
    let proc_native = Arc::clone(processor);
    let watcher = start_native_watcher(
        move |mimes| {
            if mimes.is_empty() {
                return;
            }
            let check_confidential = proc_native.gate.ignores_confidential();
            if check_confidential && mimes.iter().any(|m| is_linux_confidential_target_name(m)) {
                return;
            }
            proc_native.process_change(0, probe_wayland_transaction);
        },
        move |reason| {
            let _ = exit_tx.send(reason);
        },
    )
    .ok()?;
    Some(Box::new(NativeWaylandWatchSubscription { watcher }))
}

#[cfg(target_os = "linux")]
fn spawn_wayland_fallback_watcher(
    processor: Arc<NativeChangeProcessor>,
) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError> {
    // Secondary path: GNOME Shell Wayland companion D-Bus bridge (0Hz event-driven).
    if let Ok(watcher) = {
        let proc_bridge = Arc::clone(&processor);
        spawn_gnome_bridge_watcher(move |generation, mimes| {
            if mimes.is_empty() {
                return;
            }
            let check_confidential = proc_bridge.gate.ignores_confidential();
            if check_confidential && mimes.iter().any(|m| is_linux_confidential_target_name(m)) {
                return;
            }
            proc_bridge.process_change(generation, probe_wayland_transaction);
        })
    } {
        return Ok(Box::new(GnomeBridgeWatchSubscription { watcher }));
    }

    // Tertiary path: extension-free XDG Portal Clipboard fallback (opt-in or restored token).
    if let Ok(watcher) = {
        let proc_portal = Arc::clone(&processor);
        spawn_portal_clipboard_watcher(move |ev| {
            if ev.session_is_owner || ev.mime_types.is_empty() {
                return;
            }
            let check_confidential = proc_portal.gate.ignores_confidential();
            if check_confidential
                && ev
                    .mime_types
                    .iter()
                    .any(|m| is_linux_confidential_target_name(m))
            {
                return;
            }
            proc_portal.process_change(0, probe_wayland_transaction);
        })
    } {
        return Ok(Box::new(PortalClipboardWatchSubscription { watcher }));
    }

    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_worker = Arc::clone(&stop_flag);
    let watch_child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
    let watch_child_worker = Arc::clone(&watch_child);

    let initial_stream = try_spawn_wl_paste_watch_child();
    let stdout_stream = if let Some((child, stdout)) = initial_stream {
        if let Ok(mut slot) = watch_child.lock() {
            *slot = Some(child);
        }
        Some(stdout)
    } else {
        None
    };

    let handle = thread::Builder::new()
        .name("cbx-wayland-clipboard-watcher".to_owned())
        .spawn(move || {
            if let Some(stdout) = stdout_stream {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                let mut throttle = WaylandImagePollThrottle::default();
                let initial_paused = processor.gate.is_paused();
                let initial_epoch = processor.gate.resume_baseline_epoch();
                let mut tracker = if initial_paused {
                    WaylandWatchStreamTracker::new_paused(initial_epoch)
                } else {
                    let initial_snapshot = probe_wayland_snapshot(
                        None,
                        &mut throttle,
                        &processor,
                    );
                    WaylandWatchStreamTracker::new_active(initial_snapshot, initial_epoch)
                };

                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if stop_worker.load(Ordering::Acquire) {
                                return;
                            }
                            let is_paused = processor.gate.is_paused();
                            let resume_epoch = processor.gate.resume_baseline_epoch();
                            let check_confidential = processor.gate.ignores_confidential();
                            let event_state = parse_wayland_watch_event_state(&line);
                            let should_probe = should_probe_wayland_watch_event(
                                event_state,
                                check_confidential,
                            );
                            let should_capture = tracker.on_stream_event(
                                is_paused,
                                resume_epoch,
                                || {
                                    if !should_probe {
                                        return None;
                                    }
                                    throttle.reset();
                                    probe_wayland_snapshot(
                                        None,
                                        &mut throttle,
                                        &processor,
                                    )
                                },
                            );
                            if should_capture {
                                processor.process_change(0, probe_wayland_transaction);
                            }
                        }
                    }
                }

                if let Ok(mut slot) = watch_child_worker.lock()
                    && let Some(mut exited_child) = slot.take()
                {
                    let _ = exited_child.kill();
                    let _ = exited_child.wait();
                }
                if stop_worker.load(Ordering::Acquire) {
                    return;
                }
                tracing::debug!(
                    "wl-paste --watch stream exited unexpectedly; falling back to Wayland polling watcher"
                );
            }

            run_polling_wayland_watcher(&processor, &stop_worker);
        })
        .map_err(|err| {
            if let Ok(mut slot) = watch_child.lock()
                && let Some(mut child) = slot.take()
            {
                let _ = child.kill();
                let _ = child.wait();
            }
            PlatformError::clipboard(format!("spawn Wayland watcher thread failed: {err}"))
        })?;

    Ok(Box::new(WaylandWatchSubscription {
        stop_flag,
        watch_child,
        worker: Mutex::new(Some(handle)),
    }))
}

#[cfg(target_os = "linux")]
impl ClipboardWatchSubscription for PortalClipboardWatchSubscription {
    fn stop(&mut self) {
        self.watcher.stop();
    }
}

impl ClipboardBackend for LinuxWaylandClipboardBackend {
    #[cfg(target_os = "linux")]
    fn write_owned_confidential_text(
        &self,
        secret: &str,
        expected: Option<u64>,
        _suppressor: &SelfWriteSuppressor,
    ) -> Result<ClipboardWriteReceipt, PlatformError> {
        if expected.is_some() {
            return Err(PlatformError::unsupported(
                "Wayland clipboard does not support conditional credential replacement".to_owned(),
            ));
        }
        write_owned_confidential_text(secret)
    }

    #[cfg(target_os = "linux")]
    fn finish_confidential_write(
        &self,
        receipt: ClipboardWriteReceipt,
        restore: Option<&ClipboardWriteBatch>,
        _suppressor: &SelfWriteSuppressor,
    ) -> Result<bool, PlatformError> {
        if restore.is_some() {
            return Err(PlatformError::unsupported(
                "Wayland clipboard does not support conditional restoration".to_owned(),
            ));
        }
        finish_confidential_write(receipt)
    }
    fn detect_watch_mode(&self) -> ClipboardWatchMode {
        #[cfg(target_os = "linux")]
        {
            let availability = probe_native_availability();
            let native_avail = matches!(availability, NativeDataControlAvailability::Available(_));
            if native_avail {
                return ClipboardWatchMode::WaylandDataControlEventStream;
            }
            let native_restricted = matches!(
                availability,
                NativeDataControlAvailability::CompositorRestricted
            );
            let gnome_active = probe_gnome_bridge_active();
            let portal_allowed = !gnome_active && is_portal_clipboard_fallback_allowed();
            let wl_fallback = if native_restricted || gnome_active || portal_allowed {
                ClipboardWatchMode::WaylandCompositorRestricted
            } else {
                match list_wayland_formats() {
                    Ok(_) => {
                        if wl_paste_supports_watch_flag() {
                            ClipboardWatchMode::WaylandDataControlEventStream
                        } else {
                            ClipboardWatchMode::WaylandDataControlPolling
                        }
                    }
                    Err(mode) => mode,
                }
            };
            resolve_wayland_watch_mode_priority(
                native_avail,
                native_restricted,
                gnome_active,
                portal_allowed,
                wl_fallback,
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            ClipboardWatchMode::Unavailable
        }
    }

    fn sequence_number(&self) -> Option<u64> {
        None
    }

    fn has_confidential_marker(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            list_wayland_formats()
                .map(|formats| formats.iter().any(|f| is_linux_confidential_target_name(f)))
                .unwrap_or(false)
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    fn native_png_format_name(&self) -> &'static str {
        "image/png"
    }

    fn check_native_png_format_before_read(&self) -> bool {
        false
    }

    fn read_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError> {
        #[cfg(target_os = "linux")]
        {
            match probe_wayland_transaction(false, None, None) {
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
        #[cfg(not(target_os = "linux"))]
        {
            Err(PlatformError::unsupported(
                "Linux Wayland clipboard backend is unavailable on non-Linux targets".to_owned(),
            ))
        }
    }

    fn read_batch_snapshot(&self) -> Result<Option<ClipboardWriteBatch>, PlatformError> {
        #[cfg(target_os = "linux")]
        {
            match probe_wayland_transaction(false, None, None) {
                NativeClipboardProbe::Ready {
                    formats,
                    native_formats,
                    os_confidential,
                    outcome: ClipboardReadOutcome::Captured(payload, _),
                } => {
                    let mut batch =
                        ClipboardWriteBatch::with_native_formats(payload, native_formats);
                    let is_confidential = os_confidential
                        || formats
                            .iter()
                            .any(|fmt| cbx_platform_shared::is_linux_confidential_target_name(fmt));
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
        #[cfg(not(target_os = "linux"))]
        {
            Err(PlatformError::unsupported(
                "Linux Wayland clipboard backend is unavailable on non-Linux targets".to_owned(),
            ))
        }
    }

    fn write_payload(
        &self,
        payload: &ClipboardPayload,
        suppressor: &SelfWriteSuppressor,
    ) -> Result<(), PlatformError> {
        #[cfg(target_os = "linux")]
        {
            let batch = ClipboardWriteBatch::primary_only(payload.clone());
            execute_suppressed_write(self, payload, suppressor, || {
                write_wayland_batch_once(&batch)
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (payload, suppressor);
            Err(PlatformError::unsupported(
                "Linux Wayland clipboard backend is unavailable on non-Linux targets".to_owned(),
            ))
        }
    }

    fn write_batch(
        &self,
        batch: &ClipboardWriteBatch,
        suppressor: &SelfWriteSuppressor,
    ) -> Result<(), PlatformError> {
        #[cfg(target_os = "linux")]
        {
            // Native data-control publishes all canonical MIME representations, custom Linux
            // formats, and `x-kde-passwordManagerHint` atomically; `wl-copy` fallback passes
            // `--sensitive` on `wl-clipboard` 2.3.0+.
            execute_suppressed_write_batch(self, batch, suppressor, || {
                write_wayland_batch_once(batch)
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (batch, suppressor);
            Err(PlatformError::unsupported(
                "Linux Wayland clipboard backend is unavailable on non-Linux targets".to_owned(),
            ))
        }
    }

    fn clear(&self, suppressor: &SelfWriteSuppressor) -> Result<(), PlatformError> {
        #[cfg(target_os = "linux")]
        {
            execute_suppressed_clear(self, suppressor, || {
                clear_native_selection()
                    .or_else(|_| gnome_bridge_clear())
                    .or_else(|_| portal_clipboard_clear())
                    .or_else(|_| run_wl_copy_input(&["--clear"], &[]))
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = suppressor;
            Err(PlatformError::unsupported(
                "Linux Wayland clipboard backend is unavailable on non-Linux targets".to_owned(),
            ))
        }
    }

    fn start_watcher(
        &self,
        gate: CaptureGate,
        suppressor: SelfWriteSuppressor,
        foreground_probe: ForegroundWindowProbe,
        on_event: ClipboardEventHandler,
    ) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError> {
        #[cfg(target_os = "linux")]
        {
            match self.detect_watch_mode() {
                ClipboardWatchMode::WaylandCompositorRestricted => {
                    return Err(PlatformError::unsupported(
                        "Wayland compositor does not support background data-control clipboard monitoring"
                            .to_owned(),
                    ));
                }
                ClipboardWatchMode::Unavailable => {
                    return Err(PlatformError::unsupported(
                        "Wayland clipboard watcher requires WAYLAND_DISPLAY and wl-clipboard (`wl-paste`)"
                            .to_owned(),
                    ));
                }
                ClipboardWatchMode::EventDriven
                | ClipboardWatchMode::WaylandDataControlEventStream
                | ClipboardWatchMode::WaylandGnomeShellBridge
                | ClipboardWatchMode::WaylandPortalClipboard
                | ClipboardWatchMode::WaylandDataControlPolling => {}
            }

            let processor = Arc::new(NativeChangeProcessor::new(
                Arc::new(*self),
                gate,
                suppressor,
                foreground_probe,
                on_event,
            ));

            // Prefer pure-Rust native Wayland data-control wire streaming (zero subprocesses, 0Hz
            // idle), wrapped in a supervisor that reconnects or fails over automatically if the
            // compositor emits `finished` or disconnects the socket.
            let (exit_tx, exit_rx) = mpsc::channel();
            if let Some(initial_native) =
                spawn_native_wayland_watch_once(&processor, exit_tx.clone())
            {
                let proc_reconnect = Arc::clone(&processor);
                let proc_fallback = Arc::clone(&processor);
                if let Ok(supervised) = SupervisedWaylandWatchSubscription::spawn(
                    initial_native,
                    exit_tx,
                    exit_rx,
                    move |next_tx| spawn_native_wayland_watch_once(&proc_reconnect, next_tx),
                    move || spawn_wayland_fallback_watcher(Arc::clone(&proc_fallback)).ok(),
                ) {
                    return Ok(Box::new(supervised));
                }
            }

            spawn_wayland_fallback_watcher(processor)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (gate, suppressor, foreground_probe, on_event);
            Err(PlatformError::unsupported(
                "Linux Wayland clipboard watcher is unavailable on non-Linux targets".to_owned(),
            ))
        }
    }
}

#[cfg(test)]
#[path = "clipboard_tests.rs"]
mod tests;
