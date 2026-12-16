//! Pure-safe Linux Wayland [`ClipboardBackend`] implementation with zero third-party clipboard crate.
//!
//! Prefers the pure-Rust native Wayland data-control Unix socket client (`ext-data-control-v1` /
//! `zwlr-data-control-v1`) for multi-MIME publishing, event-driven watching, and zero-subprocess
//! reads, with bounded timeout-guarded `wl-paste` / `wl-copy` fallback when native data-control is
//! unavailable, plus real-time capability probing and `resume_baseline_epoch` post-pause resync.

#[cfg(target_os = "linux")]
use std::io;
#[cfg(target_os = "linux")]
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(target_os = "linux")]
use std::process::{Child, Command, Stdio};
#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::Mutex;
#[cfg(target_os = "linux")]
use std::sync::OnceLock;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "linux")]
use std::thread;
#[cfg(target_os = "linux")]
use std::thread::JoinHandle;
#[cfg(target_os = "linux")]
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

#[cfg(target_os = "linux")]
use crate::ffi::child_reaper::{DetachedChildReaper, kill_and_reap_child_now};
#[cfg(target_os = "linux")]
use crate::ffi::wayland_data_control::{
    NativeDataControlAvailability, NativeWaylandWatcher, clear_native_selection, list_native_mimes,
    probe_native_availability, read_native_selection_mimes, start_native_watcher,
    write_native_selection_batch,
};

use cbx_model::{
    ClipboardEventHandler, ClipboardPayload, ClipboardWatchMode, ClipboardWriteBatch, PlatformError,
};
use cbx_platform_shared::{
    CaptureGate, ClipboardBackend, ClipboardWatchSubscription, ForegroundWindowProbe,
    SelfWriteSuppressor,
};
#[cfg(target_os = "linux")]
use cbx_platform_shared::{
    ClipboardReadOutcome, MAX_CLIP_TEXT_BYTES, NativeChangeProcessor, NativeClipboardProbe,
    RawClipboardData, WaylandImagePollThrottle, WaylandWatchStreamTracker,
    classify_raw_clipboard_data, collect_wayland_probe_mimes, compute_wayland_formats_hash,
    compute_wayland_probe_fingerprint, encode_uri_list_paths, execute_suppressed_clear,
    execute_suppressed_write, execute_suppressed_write_batch, is_linux_confidential_target_name,
    normalize_html_for_clipboard_write, parse_uri_list_paths,
    select_advertised_mimes_in_priority_order, should_resync_wayland_baseline, sleep_interruptible,
};

#[cfg(target_os = "linux")]
const WL_CMD_TIMEOUT: Duration = Duration::from_millis(650);
#[cfg(target_os = "linux")]
const MAX_WL_IMAGE_BYTES: usize = 32 * 1024 * 1024;
#[cfg(target_os = "linux")]
const WAYLAND_POLL_INTERVAL_MS: u64 = 350;
#[cfg(target_os = "linux")]
const MAX_DETACHED_WL_COPY_CHILDREN: usize = 16;
#[cfg(target_os = "linux")]
const WL_COPY_REAPER_POLL_INTERVAL: Duration = Duration::from_millis(200);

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

/// Returns `true` when `wl-copy --help` advertises `--sensitive` (`wl-clipboard` 2.3.0+).
pub fn wl_copy_help_supports_sensitive(help_text: &str) -> bool {
    help_text
        .split_ascii_whitespace()
        .any(|tok| tok.trim_end_matches([',', ':']) == "--sensitive")
}

/// Builds the `wl-copy` argument list for `mime`, prepending `--sensitive` when writing
/// confidential payloads on `wl-clipboard` 2.3.0+ (emitting `x-kde-passwordManagerHint`).
pub fn build_wl_copy_args(
    mime: &'static str,
    confidential: bool,
    supports_sensitive: bool,
) -> Vec<&'static str> {
    if confidential && supports_sensitive {
        vec!["--sensitive", "--type", mime]
    } else {
        vec!["--type", mime]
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
struct BoundedOutput {
    success: bool,
    stdout: Vec<u8>,
    stderr: String,
}

#[cfg(target_os = "linux")]
fn run_wl_cmd_bounded(bin: &str, args: &[&str], max_bytes: usize) -> Option<BoundedOutput> {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;

    let stdout_pipe = child.stdout.take()?;
    let stderr_pipe = child.stderr.take()?;

    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe
            .take((max_bytes as u64).saturating_add(1))
            .read_to_end(&mut buf);
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.take(4096).read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });

    let deadline = Instant::now() + WL_CMD_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(12));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    }?;

    let mut stdout = out_handle.join().ok()?;
    let stderr = err_handle.join().unwrap_or_default();
    if stdout.len() > max_bytes {
        stdout.truncate(max_bytes);
        if args
            .iter()
            .any(|arg| arg.starts_with("text/") || *arg == "UTF8_STRING")
        {
            cbx_platform_shared::trim_utf8_bytes_to_char_boundary(&mut stdout);
        }
    }
    Some(BoundedOutput {
        success: status.success(),
        stdout,
        stderr,
    })
}

#[cfg(target_os = "linux")]
fn run_wl_paste_bounded(args: &[&str], max_bytes: usize) -> Option<BoundedOutput> {
    run_wl_cmd_bounded("wl-paste", args, max_bytes)
}

#[cfg(target_os = "linux")]
fn wl_copy_supports_sensitive_flag() -> bool {
    static SUPPORTS_SENSITIVE: OnceLock<bool> = OnceLock::new();
    *SUPPORTS_SENSITIVE.get_or_init(|| {
        run_wl_cmd_bounded("wl-copy", &["--help"], 16 * 1024).is_some_and(|out| {
            let combined = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), out.stderr);
            wl_copy_help_supports_sensitive(&combined)
        })
    })
}

#[cfg(target_os = "linux")]
fn reap_detached_wl_copy(child: Child) {
    static REAPER: OnceLock<DetachedChildReaper<Child>> = OnceLock::new();
    REAPER
        .get_or_init(|| {
            DetachedChildReaper::new(MAX_DETACHED_WL_COPY_CHILDREN, WL_COPY_REAPER_POLL_INTERVAL)
        })
        .enqueue(child);
}

#[cfg(target_os = "linux")]
fn run_wl_copy_input(args: &[&str], payload_bytes: &[u8]) -> Result<(), PlatformError> {
    let mut child = Command::new("wl-copy")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| PlatformError::Clipboard(format!("spawn wl-copy failed: {err}")))?;

    if let Some(mut stdin) = child.stdin.take()
        && let Err(err) = stdin.write_all(payload_bytes)
    {
        drop(stdin);
        // Reap the killed failed child inline rather than consuming a slot in the detached live
        // selection reaper (which would risk evicting an active `wl-copy` serving clipboard data).
        kill_and_reap_child_now(&mut child);
        return Err(PlatformError::Clipboard(format!(
            "write to wl-copy stdin failed: {err}"
        )));
    }

    let deadline = Instant::now() + WL_CMD_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                return Err(PlatformError::Clipboard(format!(
                    "wl-copy exited with status {status}"
                )));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    // Do not kill `wl-copy` because compositors without daemon fork keep the
                    // child alive to serve the active Wayland selection; hand off for async reap.
                    reap_detached_wl_copy(child);
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                if Instant::now() >= deadline {
                    reap_detached_wl_copy(child);
                    return Ok(());
                }
            }
            Err(err) => {
                kill_and_reap_child_now(&mut child);
                return Err(PlatformError::Clipboard(format!(
                    "wait wl-copy failed: {err}"
                )));
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn write_wayland_batch_once(batch: &ClipboardWriteBatch) -> Result<(), PlatformError> {
    match write_native_selection_batch(batch) {
        Ok(()) => return Ok(()),
        Err(PlatformError::Unsupported(_)) => {}
        Err(err) => {
            tracing::debug!(error = %err, "native Wayland selection write failed; trying wl-copy fallback");
        }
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
fn wl_paste_supports_watch_flag() -> bool {
    static SUPPORTS_WATCH: OnceLock<bool> = OnceLock::new();
    *SUPPORTS_WATCH.get_or_init(|| {
        run_wl_paste_bounded(&["--help"], 16 * 1024).is_some_and(|out| {
            let combined = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), out.stderr);
            combined.contains("--watch")
        })
    })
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
    if check_confidential && os_confidential {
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
    check_confidential: bool,
) -> Option<WaylandProbeSnapshot> {
    let formats = list_wayland_formats().ok()?;
    let formats_hash = compute_wayland_formats_hash(&formats)?;
    if check_confidential && formats.iter().any(|f| is_linux_confidential_target_name(f)) {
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
        probe_wayland_snapshot(None, &mut throttle, processor.gate.ignores_confidential())
    };

    while !stop_worker.load(Ordering::Acquire) {
        if !sleep_interruptible(stop_worker, WAYLAND_POLL_INTERVAL_MS) {
            return;
        }
        if processor.gate.is_paused() {
            was_paused = true;
            continue;
        }
        let check_confidential = processor.gate.ignores_confidential();
        let current_epoch = processor.gate.resume_baseline_epoch();
        if should_resync_wayland_baseline(was_paused, seen_resume_epoch, current_epoch) {
            throttle.reset();
            last_snapshot = probe_wayland_snapshot(None, &mut throttle, check_confidential);
            was_paused = false;
            seen_resume_epoch = current_epoch;
            continue;
        }

        let next_snapshot =
            probe_wayland_snapshot(last_snapshot.as_ref(), &mut throttle, check_confidential);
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
fn try_spawn_wl_paste_watch_child() -> Option<(Child, std::process::ChildStdout)> {
    if !wl_paste_supports_watch_flag() {
        return None;
    }
    let mut child = Command::new("wl-paste")
        .args([
            "--watch",
            "sh",
            "-c",
            "printf '%s\\n' \"${CLIPBOARD_STATE:-data}\"",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Verify the child did not immediately fail (e.g. unsupported flag or compositor rejection).
    thread::sleep(Duration::from_millis(35));
    match child.try_wait() {
        Ok(None) => {
            let stdout = child.stdout.take()?;
            Some((child, stdout))
        }
        Ok(Some(_)) | Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            None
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

impl ClipboardBackend for LinuxWaylandClipboardBackend {
    fn detect_watch_mode(&self) -> ClipboardWatchMode {
        #[cfg(target_os = "linux")]
        {
            match probe_native_availability() {
                NativeDataControlAvailability::Available(_) => {
                    ClipboardWatchMode::WaylandDataControlEventStream
                }
                NativeDataControlAvailability::CompositorRestricted => {
                    ClipboardWatchMode::WaylandCompositorRestricted
                }
                NativeDataControlAvailability::NoWaylandSocket => match list_wayland_formats() {
                    Ok(_) => {
                        if wl_paste_supports_watch_flag() {
                            ClipboardWatchMode::WaylandDataControlEventStream
                        } else {
                            ClipboardWatchMode::WaylandDataControlPolling
                        }
                    }
                    Err(mode) => mode,
                },
            }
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
                NativeClipboardProbe::Busy(err) => Err(PlatformError::Clipboard(err)),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(PlatformError::Unsupported(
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
                        batch.sensitivity = cbx_model::ClipboardSensitivity::Confidential;
                    }
                    Ok(Some(batch))
                }
                NativeClipboardProbe::Ready { .. } | NativeClipboardProbe::ConfidentialBlocked => {
                    Ok(None)
                }
                NativeClipboardProbe::Busy(err) => Err(PlatformError::Clipboard(err)),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(PlatformError::Unsupported(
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
            Err(PlatformError::Unsupported(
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
            Err(PlatformError::Unsupported(
                "Linux Wayland clipboard backend is unavailable on non-Linux targets".to_owned(),
            ))
        }
    }

    fn clear(&self, suppressor: &SelfWriteSuppressor) -> Result<(), PlatformError> {
        #[cfg(target_os = "linux")]
        {
            execute_suppressed_clear(self, suppressor, || {
                clear_native_selection().or_else(|_| run_wl_copy_input(&["--clear"], &[]))
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = suppressor;
            Err(PlatformError::Unsupported(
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
                    return Err(PlatformError::Unsupported(
                        "Wayland compositor does not support background data-control clipboard monitoring"
                            .to_owned(),
                    ));
                }
                ClipboardWatchMode::Unavailable => {
                    return Err(PlatformError::Unsupported(
                        "Wayland clipboard watcher requires WAYLAND_DISPLAY and wl-clipboard (`wl-paste`)"
                            .to_owned(),
                    ));
                }
                ClipboardWatchMode::EventDriven
                | ClipboardWatchMode::WaylandDataControlEventStream
                | ClipboardWatchMode::WaylandDataControlPolling => {}
            }

            let processor = Arc::new(NativeChangeProcessor::new(
                Arc::new(*self),
                gate,
                suppressor,
                foreground_probe,
                on_event,
            ));

            // Prefer pure-Rust native Wayland data-control wire streaming (zero subprocesses, 0Hz idle).
            if let Ok(watcher) = {
                let proc_native = Arc::clone(&processor);
                start_native_watcher(move |mimes| {
                    if mimes.is_empty() {
                        return;
                    }
                    let check_confidential = proc_native.gate.ignores_confidential();
                    if check_confidential
                        && mimes.iter().any(|m| is_linux_confidential_target_name(m))
                    {
                        return;
                    }
                    proc_native.process_change(0, probe_wayland_transaction);
                })
            } {
                return Ok(Box::new(NativeWaylandWatchSubscription { watcher }));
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
                                processor.gate.ignores_confidential(),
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
                                    // Read `is_paused()` before `resume_baseline_epoch()` because
                                    // timed pause expiration advances the epoch inside `is_paused`.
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
                                                check_confidential,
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
                    PlatformError::Clipboard(format!("spawn Wayland watcher thread failed: {err}"))
                })?;

            Ok(Box::new(WaylandWatchSubscription {
                stop_flag,
                watch_child,
                worker: Mutex::new(Some(handle)),
            }))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (gate, suppressor, foreground_probe, on_event);
            Err(PlatformError::Unsupported(
                "Linux Wayland clipboard watcher is unavailable on non-Linux targets".to_owned(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::Duration;

    use cbx_model::AppConfig;
    use cbx_platform_shared::{
        LINUX_CONFIDENTIAL_TARGET_NAMES, WaylandImagePollThrottle, WaylandWatchStreamTracker,
        should_resync_wayland_baseline,
    };

    use super::*;

    #[test]
    fn counterexample_wayland_watch_gate_fast_pause_resume_and_timed_pause_resync_baseline() {
        // 1. Explicit pause -> copy secret -> fast resume before event read: epoch advance blocks
        //    capturing the paused-period secret.
        let gate = CaptureGate::from_config(&AppConfig::default());
        let suppressor = SelfWriteSuppressor::new();
        let mut tracker =
            WaylandWatchStreamTracker::new_active(Some("before"), gate.resume_baseline_epoch());
        gate.pause_indefinitely();
        gate.resume_and_sync(&suppressor, None);
        let is_paused = gate.is_paused();
        let resume_epoch = gate.resume_baseline_epoch();
        assert!(!is_paused);
        assert!(
            !tracker.on_stream_event(is_paused, resume_epoch, || Some("paused-secret")),
            "event arriving after fast pause-resume must silently resync baseline"
        );
        assert!(
            tracker.on_stream_event(gate.is_paused(), gate.resume_baseline_epoch(), || Some(
                "post-resume-public"
            ),)
        );

        // 2. Timed pause expires right when `is_paused()` is queried: reading `is_paused()`
        //    before `resume_baseline_epoch()` observes the incremented epoch and blocks capture.
        gate.pause_for(Duration::from_millis(1));
        thread::sleep(Duration::from_millis(5));
        let paused_after_expiry = gate.is_paused();
        let epoch_after_expiry = gate.resume_baseline_epoch();
        assert!(!paused_after_expiry);
        assert!(
            !tracker.on_stream_event(paused_after_expiry, epoch_after_expiry, || {
                Some("timed-pause-secret")
            }),
            "timed pause expiration must advance epoch before tracker check"
        );
    }

    #[test]
    fn wayland_watch_probe_classifier_distinguishes_empty_clipboard_from_restricted_compositor() {
        assert_eq!(
            classify_wayland_watch_probe(false, true, true, ""),
            ClipboardWatchMode::Unavailable
        );
        assert_eq!(
            classify_wayland_watch_probe(true, false, false, ""),
            ClipboardWatchMode::Unavailable
        );
        assert_eq!(
            classify_wayland_watch_probe(true, true, true, ""),
            ClipboardWatchMode::WaylandDataControlEventStream
        );
        assert_eq!(
            classify_wayland_watch_probe(true, true, false, "Nothing is copied\n"),
            ClipboardWatchMode::WaylandDataControlEventStream
        );
        assert_eq!(
            classify_wayland_watch_probe_with_stream(true, true, false, true, ""),
            ClipboardWatchMode::WaylandDataControlPolling
        );
        assert_eq!(
            classify_wayland_watch_probe(
                true,
                true,
                false,
                "Compositor does not support wlr-data-control-unstable-v1\n"
            ),
            ClipboardWatchMode::WaylandCompositorRestricted
        );
        assert_eq!(
            classify_wayland_watch_probe(
                true,
                true,
                false,
                "Compositor does not support ext_data_control_manager_v1\n"
            ),
            ClipboardWatchMode::WaylandCompositorRestricted
        );
    }

    #[test]
    fn wayland_clipboard_contract_throttle_and_baseline_resync_match_spec() {
        let backend = LinuxWaylandClipboardBackend::new();
        assert_eq!(backend.sequence_number(), None);
        assert!(!backend.has_confidential_marker());
        assert_eq!(backend.native_png_format_name(), "image/png");
        assert!(!backend.check_native_png_format_before_read());
        assert!(!backend.prefer_windows_multi_format_png_write());

        let mut throttle = WaylandImagePollThrottle::default();
        assert!(throttle.should_probe_image_now());
        throttle.record_image_unchanged();
        assert!(throttle.should_probe_image_now());
        throttle.record_image_unchanged();
        assert!(!throttle.should_probe_image_now());

        let gate = CaptureGate::from_config(&AppConfig::default());
        let epoch_before = gate.resume_baseline_epoch();
        gate.pause_indefinitely();
        gate.resume();
        let epoch_after = gate.resume_baseline_epoch();
        assert!(should_resync_wayland_baseline(
            false,
            epoch_before,
            epoch_after
        ));

        let secret_formats = vec![
            "text/plain;charset=utf-8".to_owned(),
            LINUX_CONFIDENTIAL_TARGET_NAMES[0].to_owned(),
        ];
        // Out-of-the-box default configuration blocks confidential password-manager markers.
        assert!(gate.should_skip_capture_with_os_marker(
            None,
            None,
            None,
            &secret_formats,
            backend.has_confidential_marker(),
        ));

        let opted_out_gate = CaptureGate::from_config(&AppConfig {
            ignore_confidential_clipboard: false,
            ..AppConfig::default()
        });
        assert!(!opted_out_gate.should_skip_capture_with_os_marker(
            None,
            None,
            None,
            &secret_formats,
            backend.has_confidential_marker(),
        ));
    }

    #[test]
    fn counterexample_wl_clipboard_v2_3_sensitive_flag_and_clipboard_state_handling() {
        let v23_help = "Options:\n  -t, --type mime/type\n  --sensitive  hint clipboard managers not to persist\n";
        let v22_help = "Options:\n  -t, --type mime/type\n  -c, --clear  clear clipboard\n";
        assert!(wl_copy_help_supports_sensitive(v23_help));
        assert!(!wl_copy_help_supports_sensitive(v22_help));
        assert!(!wl_copy_help_supports_sensitive("--sensitive-other"));
        assert_eq!(
            build_wl_copy_args("text/plain;charset=utf-8", true, true),
            vec!["--sensitive", "--type", "text/plain;charset=utf-8"]
        );
        assert_eq!(
            build_wl_copy_args("text/plain;charset=utf-8", true, false),
            vec!["--type", "text/plain;charset=utf-8"]
        );
        assert_eq!(
            build_wl_copy_args("text/plain;charset=utf-8", false, true),
            vec!["--type", "text/plain;charset=utf-8"]
        );
        assert_eq!(
            parse_wayland_watch_event_state("nil\n"),
            WaylandWatchEventState::Empty
        );
        assert_eq!(
            parse_wayland_watch_event_state("CLEAR\r\n"),
            WaylandWatchEventState::Empty
        );
        assert_eq!(
            parse_wayland_watch_event_state("sensitive\n"),
            WaylandWatchEventState::Sensitive
        );
        assert_eq!(
            parse_wayland_watch_event_state("data\n"),
            WaylandWatchEventState::Data
        );
        assert_eq!(
            parse_wayland_watch_event_state("cbx\n"),
            WaylandWatchEventState::Data
        );
        assert!(!should_probe_wayland_watch_event(
            WaylandWatchEventState::Empty,
            false
        ));
        assert!(!should_probe_wayland_watch_event(
            WaylandWatchEventState::Sensitive,
            true
        ));
        assert!(should_probe_wayland_watch_event(
            WaylandWatchEventState::Sensitive,
            false
        ));
        assert!(should_probe_wayland_watch_event(
            WaylandWatchEventState::Data,
            true
        ));
    }

    #[test]
    fn property_wayland_watch_state_short_circuits_empty_and_opted_in_sensitive_events() {
        let states = [
            WaylandWatchEventState::Data,
            WaylandWatchEventState::Empty,
            WaylandWatchEventState::Sensitive,
        ];
        for state in states {
            for check_conf in [false, true] {
                let should_probe = should_probe_wayland_watch_event(state, check_conf);
                assert_eq!(
                    should_probe,
                    state == WaylandWatchEventState::Data
                        || (state == WaylandWatchEventState::Sensitive && !check_conf)
                );
                let mut tracker = WaylandWatchStreamTracker::new_active(Some("prev"), 0);
                let mut probed = false;
                let captured = tracker.on_stream_event(false, 0, || {
                    if !should_probe {
                        return None;
                    }
                    probed = true;
                    Some("next")
                });
                assert_eq!(probed, should_probe);
                assert_eq!(captured, should_probe);
            }
        }
    }
}
