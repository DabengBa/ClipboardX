//! Background worker threads for asynchronous global hotkey portal registration,
//! clipboard event capture, subprocess-isolated OCR, periodic zero-telemetry update checks,
//! and single-instance wakeup / OTP / retention / dual-channel image staging maintenance.

use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use arc_swap::ArcSwap;
use cbx_domain::{
    AppConfig, CapturedClipboardEvent, CapturedNativeFormat, ClipItemId, ClipKind,
    ClipboardPayload, OcrProvider, SoundCue,
};
use cbx_engine::{
    ClipboardCoalescer, CoreEngineActor, DEFAULT_IMAGE_STAGING_MAX_BYTES,
    DEFAULT_IMAGE_STAGING_MAX_FILES, DEFAULT_IMAGE_STAGING_MIN_AGE_SECS, ImagePasteStaging,
};
use cbx_ocr::{OcrCancellation, OcrRuntimeRegistry};
use cbx_platform::{
    CaptureGate, ClipboardWatchSubscription, HotkeySubscription, PlatformBundle,
    load_image_file_as_png_bytes, single_image_file_path_from_payload,
};
use cbx_shell_fsm::SequentialPasteQueue;

use crate::host::shared::{dir_size, should_skip_captured_payload};

use super::HistoryUpdatedHook;

/// Idle duration after which the lazily spawned OCR worker thread exits to release its stack,
/// warm plugin subprocesses, and thread-local allocator caches until the next OCR request arrives.
const DEFAULT_OCR_WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Minimum payload + native-format byte size on non-image captures that triggers an immediate
/// calling-thread allocator cache trim on the clipboard watcher thread (`64 KiB`).
const HEAVY_CAPTURE_ALLOCATOR_TRIM_THRESHOLD_BYTES: usize = 64 * 1024;

/// Returns `true` when ingesting a captured clipboard event allocated enough transient payload or
/// AppKit/OS buffers that the clipboard watcher thread should purge its local allocator caches.
pub fn should_trim_allocator_after_capture(
    payload: &ClipboardPayload,
    native_formats: &[CapturedNativeFormat],
) -> bool {
    if payload.kind() == ClipKind::Image {
        return true;
    }
    let payload_bytes = match payload {
        ClipboardPayload::Text { plain } => plain.len(),
        ClipboardPayload::RichText { plain, html, rtf } => plain
            .len()
            .saturating_add(html.as_ref().map_or(0, String::len))
            .saturating_add(rtf.as_ref().map_or(0, String::len)),
        ClipboardPayload::Image { png_bytes, .. } => png_bytes.len(),
        ClipboardPayload::Files { paths } => paths.iter().map(String::len).sum(),
    };
    let native_bytes: usize = native_formats
        .iter()
        .map(|nf| nf.bytes.len())
        .fold(0usize, usize::saturating_add);
    payload_bytes.saturating_add(native_bytes) >= HEAVY_CAPTURE_ALLOCATOR_TRIM_THRESHOLD_BYTES
}

type HotkeyWakeupSlot = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync + 'static>>>>;

enum WorkerHotkeyCommand {
    Poll(mpsc::SyncSender<Option<cbx_platform_shared::input::TimedHotkey>>),
    Shutdown,
}

/// Pure-safe [`HotkeySubscription`] proxy keeping a potentially `!Send` OS subscription handle
/// on the background worker thread that performed blocking XDG Desktop Portal D-Bus shortcut
/// registration, preventing cold-start UI freezes on Wayland sessions.
pub struct WorkerOwnedHotkeySubscription {
    ready: Arc<AtomicBool>,
    hook_active: Arc<AtomicBool>,
    push_supported: Arc<AtomicBool>,
    pending_event: Arc<AtomicBool>,
    wakeup: HotkeyWakeupSlot,
    cmd_tx: Mutex<Sender<WorkerHotkeyCommand>>,
}

impl WorkerOwnedHotkeySubscription {
    pub fn spawn<F>(register_fn: F, on_ready: impl FnOnce() + Send + 'static) -> Self
    where
        F: FnOnce() -> Result<Box<dyn HotkeySubscription>, cbx_domain::PlatformError>
            + Send
            + 'static,
    {
        let ready = Arc::new(AtomicBool::new(false));
        let hook_active = Arc::new(AtomicBool::new(false));
        let push_supported = Arc::new(AtomicBool::new(false));
        let pending_event = Arc::new(AtomicBool::new(false));
        let wakeup: HotkeyWakeupSlot = Arc::new(Mutex::new(None));
        let ready_worker = Arc::clone(&ready);
        let hook_worker = Arc::clone(&hook_active);
        let push_worker = Arc::clone(&push_supported);
        let pending_worker = Arc::clone(&pending_event);
        let wakeup_worker = Arc::clone(&wakeup);
        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerHotkeyCommand>();

        if let Err(err) = thread::Builder::new()
            .name("clipboardx-portal-hotkey-init".to_owned())
            .spawn(move || {
                let sub = match register_fn() {
                    Ok(sub) => sub,
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "asynchronous global hotkey registration partially unavailable"
                        );
                        return;
                    }
                };
                if matches!(cmd_rx.try_recv(), Ok(WorkerHotkeyCommand::Shutdown)) {
                    drop(sub);
                    return;
                }
                let pending_cb = Arc::clone(&pending_worker);
                let wakeup_cb = Arc::clone(&wakeup_worker);
                let supports_push = sub.set_wakeup_callback(Arc::new(move || {
                    pending_cb.store(true, Ordering::Release);
                    let cb = wakeup_cb.lock().ok().and_then(|g| g.clone());
                    if let Some(cb) = cb {
                        cb();
                    }
                }));
                push_worker.store(supports_push, Ordering::Release);
                if supports_push {
                    pending_worker.store(true, Ordering::Release);
                }
                hook_worker.store(sub.is_system_hook_active(), Ordering::Release);
                ready_worker.store(true, Ordering::Release);
                on_ready();
                let ready_cb = wakeup_worker.lock().ok().and_then(|g| g.clone());
                if let Some(cb) = ready_cb {
                    cb();
                }

                if supports_push {
                    while let Ok(cmd) = cmd_rx.recv() {
                        match cmd {
                            WorkerHotkeyCommand::Poll(reply_tx) => {
                                let _ = reply_tx.send(sub.poll_event());
                            }
                            WorkerHotkeyCommand::Shutdown => break,
                        }
                    }
                } else {
                    // Fallback bridge for non-push OS subscriptions so caller wake callbacks still fire.
                    loop {
                        match cmd_rx.recv_timeout(Duration::from_millis(60)) {
                            Ok(WorkerHotkeyCommand::Poll(reply_tx)) => {
                                let _ = reply_tx.send(sub.poll_event());
                            }
                            Ok(WorkerHotkeyCommand::Shutdown)
                            | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                let cb = wakeup_worker.lock().ok().and_then(|g| g.clone());
                                if let Some(cb) = cb {
                                    cb();
                                }
                            }
                        }
                    }
                }
                drop(sub);
            })
        {
            tracing::warn!(
                error = %err,
                "failed to spawn portal global hotkey registration worker thread"
            );
        }

        Self {
            ready,
            hook_active,
            push_supported,
            pending_event,
            wakeup,
            cmd_tx: Mutex::new(cmd_tx),
        }
    }
}

impl HotkeySubscription for WorkerOwnedHotkeySubscription {
    fn poll_event(&self) -> Option<cbx_platform_shared::input::TimedHotkey> {
        if !self.ready.load(Ordering::Acquire) {
            return None;
        }
        if self.push_supported.load(Ordering::Acquire)
            && !self.pending_event.swap(false, Ordering::AcqRel)
        {
            return None;
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let sent = self
            .cmd_tx
            .lock()
            .ok()
            .is_some_and(|tx| tx.send(WorkerHotkeyCommand::Poll(reply_tx)).is_ok());
        if !sent {
            return None;
        }
        let event = reply_rx
            .recv_timeout(Duration::from_millis(20))
            .ok()
            .flatten();
        if event.is_some() && self.push_supported.load(Ordering::Acquire) {
            // Re-arm so back-to-back queued events are drained on the next poll pass.
            self.pending_event.store(true, Ordering::Release);
        }
        event
    }

    fn is_system_hook_active(&self) -> bool {
        self.hook_active.load(Ordering::Acquire)
    }

    fn set_wakeup_callback(&self, callback: Arc<dyn Fn() + Send + Sync + 'static>) -> bool {
        if let Ok(mut slot) = self.wakeup.lock() {
            *slot = Some(callback);
            true
        } else {
            false
        }
    }
}

impl Drop for WorkerOwnedHotkeySubscription {
    fn drop(&mut self) {
        if let Ok(tx) = self.cmd_tx.lock() {
            let _ = tx.send(WorkerHotkeyCommand::Shutdown);
        }
    }
}

/// Dispatch strategy for a background OCR request evaluated before loading or decoding image bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OcrDispatchMode {
    DirectProvider,
    Unavailable,
}

/// Pure OS-agnostic routing decision selecting whether an OCR task should invoke the resolved
/// provider (plugin or OS-native) or skip with zero disk/image decode overhead.
pub fn select_ocr_dispatch_mode(
    active_plugin: Option<&str>,
    plugin_available: bool,
    native_available: bool,
) -> OcrDispatchMode {
    if active_plugin.is_some_and(|s| !s.trim().is_empty()) && plugin_available {
        return OcrDispatchMode::DirectProvider;
    }
    if native_available {
        OcrDispatchMode::DirectProvider
    } else {
        OcrDispatchMode::Unavailable
    }
}

pub struct ClipboardWatcherDeps {
    pub platform: Arc<PlatformBundle>,
    pub gate: CaptureGate,
    pub engine: CoreEngineActor,
    pub config: Arc<ArcSwap<AppConfig>>,
    pub paused: Arc<AtomicBool>,
    pub ocr_registry: Arc<OcrRuntimeRegistry>,
    pub ocr_worker: LazyOcrWorker,
    pub ocr_in_flight: Arc<Mutex<HashSet<ClipItemId>>>,
    pub writes_since_prune: Arc<AtomicUsize>,
    pub paste_queue: Arc<Mutex<SequentialPasteQueue>>,
    pub on_queue_captured: Option<Arc<dyn Fn(ClipItemId) + Send + Sync>>,
    pub on_history_updated: HistoryUpdatedHook,
}

/// Supervised clipboard watcher subscription that automatically retries initial backend
/// registration with bounded backoff if startup binding fails, preventing silent capture loss.
struct SupervisedClipboardWatcher {
    stop_flag: Arc<AtomicBool>,
    active_sub: Arc<Mutex<Option<Box<dyn ClipboardWatchSubscription>>>>,
    retry_thread: Mutex<Option<thread::JoinHandle<()>>>,
}

impl ClipboardWatchSubscription for SupervisedClipboardWatcher {
    fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Ok(mut sub_slot) = self.active_sub.lock()
            && let Some(mut sub) = sub_slot.take()
        {
            sub.stop();
        }
        if let Ok(mut handle_slot) = self.retry_thread.lock()
            && let Some(handle) = handle_slot.take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for SupervisedClipboardWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Handle returned by [`start_background_clipboard_watcher`], exposing whether the initial
/// platform watcher registration succeeded immediately or entered background recovery retries.
pub struct StartedClipboardWatcher {
    pub subscription: Box<dyn ClipboardWatchSubscription>,
    pub initially_active: bool,
    pub retry_supervisor_active: bool,
}

impl StartedClipboardWatcher {
    /// Emits an accurate startup diagnostic when initial clipboard watcher registration failed,
    /// distinguishing an active retry supervisor from a failed supervisor thread spawn.
    pub fn log_startup_status(&self, host_role: &str) {
        if self.initially_active {
            return;
        }
        if self.retry_supervisor_active {
            tracing::warn!(
                host_role,
                "clipboard watcher is degraded at startup; background retry supervisor active"
            );
        } else {
            tracing::error!(
                host_role,
                "clipboard watcher is inactive at startup and retry supervisor failed to spawn"
            );
        }
    }
}

const WATCHER_INIT_RETRY_BACKOFFS_MS: [u64; 4] = [1_000, 2_000, 5_000, 10_000];

/// Starts the background OS clipboard watcher with duplicate-burst coalescing, sensitive/regex
/// skip evaluation, continuous paste-queue recording, automatic image OCR queueing, post-image
/// allocator release, and bounded background retry if initial platform registration fails.
pub fn start_background_clipboard_watcher(deps: ClipboardWatcherDeps) -> StartedClipboardWatcher {
    let ClipboardWatcherDeps {
        platform,
        gate,
        engine,
        config,
        paused,
        ocr_registry,
        ocr_worker,
        ocr_in_flight,
        writes_since_prune,
        paste_queue,
        on_queue_captured,
        on_history_updated,
    } = deps;
    let coalescer = Arc::new(Mutex::new(ClipboardCoalescer::default()));

    let make_handler = {
        let platform_for_watch = Arc::clone(&platform);
        let coalescer = Arc::clone(&coalescer);
        let engine = engine.clone();
        let config = Arc::clone(&config);
        let paused = Arc::clone(&paused);
        let ocr_registry = Arc::clone(&ocr_registry);
        let ocr_worker = ocr_worker.clone();
        let ocr_in_flight = Arc::clone(&ocr_in_flight);
        let writes_since_prune = Arc::clone(&writes_since_prune);
        let paste_queue = Arc::clone(&paste_queue);
        let on_queue_captured = on_queue_captured.clone();
        let on_history_updated = Arc::clone(&on_history_updated);
        move || -> cbx_domain::ClipboardEventHandler {
            let platform_for_watch = Arc::clone(&platform_for_watch);
            let coalescer = Arc::clone(&coalescer);
            let engine = engine.clone();
            let config = Arc::clone(&config);
            let paused = Arc::clone(&paused);
            let ocr_registry = Arc::clone(&ocr_registry);
            let ocr_worker = ocr_worker.clone();
            let ocr_in_flight = Arc::clone(&ocr_in_flight);
            let writes_since_prune = Arc::clone(&writes_since_prune);
            let paste_queue = Arc::clone(&paste_queue);
            let on_queue_captured = on_queue_captured.clone();
            let on_history_updated = Arc::clone(&on_history_updated);
            let ctx = ClipboardWatchEventCtx {
                platform: platform_for_watch,
                coalescer,
                engine,
                config,
                paused,
                ocr_registry,
                ocr_worker,
                ocr_in_flight,
                writes_since_prune,
                paste_queue,
                on_queue_captured,
                on_history_updated,
            };
            Box::new(move |event| {
                handle_captured_clipboard_event(&ctx, event);
            })
        }
    };

    let stop_flag = Arc::new(AtomicBool::new(false));
    let active_sub: Arc<Mutex<Option<Box<dyn ClipboardWatchSubscription>>>> =
        Arc::new(Mutex::new(None));

    match platform.start_clipboard_watcher(gate.clone(), make_handler()) {
        Ok(handle) => {
            if let Ok(mut slot) = active_sub.lock() {
                *slot = Some(handle);
            }
            StartedClipboardWatcher {
                subscription: Box::new(SupervisedClipboardWatcher {
                    stop_flag,
                    active_sub,
                    retry_thread: Mutex::new(None),
                }),
                initially_active: true,
                retry_supervisor_active: false,
            }
        }
        Err(err) => {
            tracing::error!(
                error = %err,
                "initial clipboard watcher registration failed; scheduling background retry"
            );
            let stop_worker = Arc::clone(&stop_flag);
            let sub_worker = Arc::clone(&active_sub);
            let retry_thread = match thread::Builder::new()
                .name("clipboardx-watcher-retry".to_owned())
                .spawn(move || {
                    let mut attempt = 0usize;
                    while !stop_worker.load(Ordering::Acquire) {
                        let delay_ms = WATCHER_INIT_RETRY_BACKOFFS_MS
                            [attempt.min(WATCHER_INIT_RETRY_BACKOFFS_MS.len() - 1)];
                        attempt = attempt.saturating_add(1);
                        if !cbx_platform::sleep_interruptible(&stop_worker, delay_ms) {
                            return;
                        }
                        if stop_worker.load(Ordering::Acquire) {
                            return;
                        }
                        match platform.start_clipboard_watcher(gate.clone(), make_handler()) {
                            Ok(handle) => {
                                if let Ok(mut slot) = sub_worker.lock() {
                                    if stop_worker.load(Ordering::Acquire) {
                                        let mut cancel = handle;
                                        cancel.stop();
                                        return;
                                    }
                                    *slot = Some(handle);
                                }
                                tracing::info!(
                                    attempt,
                                    "recovered clipboard watcher registration on background retry"
                                );
                                return;
                            }
                            Err(retry_err) => {
                                tracing::warn!(
                                    error = %retry_err,
                                    attempt,
                                    "clipboard watcher retry failed"
                                );
                            }
                        }
                    }
                }) {
                Ok(handle) => Some(handle),
                Err(spawn_err) => {
                    tracing::error!(
                        error = %spawn_err,
                        "failed to spawn clipboard watcher retry supervisor thread; watcher remains inactive"
                    );
                    None
                }
            };
            let retry_supervisor_active = retry_thread.is_some();
            StartedClipboardWatcher {
                subscription: Box::new(SupervisedClipboardWatcher {
                    stop_flag,
                    active_sub,
                    retry_thread: Mutex::new(retry_thread),
                }),
                initially_active: false,
                retry_supervisor_active,
            }
        }
    }
}

struct ClipboardWatchEventCtx {
    platform: Arc<PlatformBundle>,
    coalescer: Arc<Mutex<ClipboardCoalescer>>,
    engine: CoreEngineActor,
    config: Arc<ArcSwap<AppConfig>>,
    paused: Arc<AtomicBool>,
    ocr_registry: Arc<OcrRuntimeRegistry>,
    ocr_worker: LazyOcrWorker,
    ocr_in_flight: Arc<Mutex<HashSet<ClipItemId>>>,
    writes_since_prune: Arc<AtomicUsize>,
    paste_queue: Arc<Mutex<SequentialPasteQueue>>,
    on_queue_captured: Option<Arc<dyn Fn(ClipItemId) + Send + Sync>>,
    on_history_updated: HistoryUpdatedHook,
}

/// Handles one captured clipboard event with coalescing, dedup, queueing, OCR, and allocator trim.
fn handle_captured_clipboard_event(ctx: &ClipboardWatchEventCtx, event: CapturedClipboardEvent) {
    let ClipboardWatchEventCtx {
        platform: platform_for_watch,
        coalescer,
        engine,
        config,
        paused,
        ocr_registry,
        ocr_worker,
        ocr_in_flight,
        writes_since_prune,
        paste_queue,
        on_queue_captured,
        on_history_updated,
    } = ctx;
    if paused.load(Ordering::Acquire) {
        return;
    }
    let cfg_snap = config.load();
    if should_skip_captured_payload(&event.payload, &cfg_snap) {
        return;
    }
    let fingerprint = payload_coalesce_fingerprint(&event.payload);
    let captured_at_ms = event.captured_at_ms;
    let source_app = event.source_app_name.clone();
    // Side-effect-free duplicate check before persistence so a transient DB write
    // failure never suppresses an immediate healthy retry of the same content.
    if let Ok(mut guard) = coalescer.lock()
        && guard.is_duplicate(&fingerprint, captured_at_ms)
    {
        return;
    }
    let is_image_event = event.payload.kind() == ClipKind::Image;
    let should_trim_capture =
        should_trim_allocator_after_capture(&event.payload, &event.native_formats);
    match engine.ingest_event(event) {
        Ok(Some(id)) => {
            if let Ok(mut guard) = coalescer.lock() {
                guard.record_observed(&fingerprint, source_app.as_deref(), captured_at_ms);
            }
            writes_since_prune.fetch_add(1, Ordering::Relaxed);
            let auto_enqueued = paste_queue
                .lock()
                .map(|mut q| q.on_captured_clip(id))
                .unwrap_or(false);
            if auto_enqueued {
                if let Some(cb) = on_queue_captured.as_ref() {
                    cb(id);
                }
                on_history_updated();
            }
            if is_image_event
                && cfg_snap.portable.auto_ocr_native
                && ocr_registry.is_available_fast()
            {
                if let Ok(mut set) = ocr_in_flight.lock() {
                    set.insert(id);
                }
                if !ocr_worker.enqueue_automatic(id)
                    && let Ok(mut set) = ocr_in_flight.lock()
                {
                    set.remove(&id);
                }
            }
            if should_trim_capture {
                platform_for_watch.system.trim_allocator_caches();
            }
            if cfg_snap.portable.sound_on_copy {
                platform_for_watch
                    .system
                    .play_sound_cue(SoundCue::CopyCaptured);
            }
        }
        Ok(None) => {
            if let Ok(mut guard) = coalescer.lock() {
                guard.record_observed(&fingerprint, source_app.as_deref(), captured_at_ms);
            }
            if should_trim_capture {
                platform_for_watch.system.trim_allocator_caches();
            }
        }
        Err(_) => {
            if should_trim_capture {
                platform_for_watch.system.trim_allocator_caches();
            }
            tracing::warn!("clipboard event ingestion failed");
        }
    }
}

/// Fast, zero-dependency 64-bit FNV-1a payload fingerprint for `ClipboardCoalescer` debouncing.
fn payload_coalesce_fingerprint(payload: &ClipboardPayload) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    };
    match payload {
        ClipboardPayload::Text { plain } => {
            mix(b"T:");
            mix(plain.as_bytes());
            format!("t:{}:{hash:016x}", plain.len())
        }
        ClipboardPayload::RichText { plain, html, rtf } => {
            mix(b"R:");
            mix(plain.as_bytes());
            if let Some(h) = html {
                mix(h.as_bytes());
            }
            if let Some(r) = rtf {
                mix(r.as_bytes());
            }
            format!("r:{}:{hash:016x}", plain.len())
        }
        ClipboardPayload::Image {
            png_bytes,
            width,
            height,
        } => {
            mix(b"I:");
            mix(&width.to_le_bytes());
            mix(&height.to_le_bytes());
            mix(png_bytes);
            format!("i:{width}x{height}:{}:{hash:016x}", png_bytes.len())
        }
        ClipboardPayload::Files { paths } => {
            mix(b"F:");
            for p in paths {
                mix(p.as_bytes());
                mix(b"\0");
            }
            format!("f:{}:{hash:016x}", paths.len())
        }
    }
}

/// Prunes `data_dir/paste_staging` against the default file-count and total-byte budgets while
/// protecting recently staged `.png` files modified within the minimum protection window.
pub fn prune_paste_staging_dir(data_dir: &Path) -> usize {
    ImagePasteStaging::prune_budget(
        &data_dir.join("paste_staging"),
        DEFAULT_IMAGE_STAGING_MAX_FILES,
        DEFAULT_IMAGE_STAGING_MAX_BYTES,
        DEFAULT_IMAGE_STAGING_MIN_AGE_SECS,
    )
}

/// Removes abandoned external-editor scratch files under `data_dir/editor_scratch` older than
/// `max_age` so crashes or detached OS launchers never leave plaintext clips on disk indefinitely.
pub fn prune_stale_editor_scratch_dir(data_dir: &Path, max_age: Duration) -> usize {
    let scratch_dir = data_dir.join("editor_scratch");
    let Ok(entries) = std::fs::read_dir(&scratch_dir) else {
        return 0;
    };
    let now = std::time::SystemTime::now();
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_stale = entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age >= max_age);
        if (max_age.is_zero() || is_stale) && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Reclaims stale transient disk caches under `data_dir` and `updates_dir`:
/// - oversized or expired inactive diagnostic logs (via [`crate::logging::prune_inactive_logs_to_budget`]),
/// - aged image paste staging files (`paste_staging/`),
/// - stale external-editor plaintext scratch files older than one hour (`editor_scratch/`),
/// - stale update installer downloads/staging entries older than one hour (`updates/`).
///
/// Active daily log handles and in-flight downloads are never disturbed. Returns total bytes reclaimed.
pub fn prune_transient_disk_caches(data_dir: &Path, updates_dir: &Path) -> u64 {
    let staging_dir = data_dir.join("paste_staging");
    let scratch_dir = data_dir.join("editor_scratch");
    let before_aux = dir_size(&staging_dir)
        .saturating_add(dir_size(&scratch_dir))
        .saturating_add(dir_size(updates_dir));
    let logs_reclaimed = crate::logging::prune_inactive_logs_to_budget(&data_dir.join("logs"));
    let _ = prune_paste_staging_dir(data_dir);
    let _ = prune_stale_editor_scratch_dir(data_dir, Duration::from_secs(60 * 60));
    let _ = cbx_updater::prune_stale_updates_dir(updates_dir, Duration::from_secs(60 * 60));
    let after_aux = dir_size(&staging_dir)
        .saturating_add(dir_size(&scratch_dir))
        .saturating_add(dir_size(updates_dir));
    logs_reclaimed.saturating_add(before_aux.saturating_sub(after_aux))
}

pub struct OcrWorkerDeps {
    pub platform: Arc<PlatformBundle>,
    pub engine: CoreEngineActor,
    pub config: Arc<ArcSwap<AppConfig>>,
    pub ocr_registry: Arc<OcrRuntimeRegistry>,
    pub ocr_in_flight: Arc<Mutex<HashSet<ClipItemId>>>,
    pub on_history_updated: HistoryUpdatedHook,
}

/// Thread-local warm OCR provider cache owned by the lazy OCR worker thread.
///
/// Reuses the active [`OcrProvider`] instance across back-to-back OCR requests so external
/// JSON-RPC / RapidOCR plugins keep their warm subprocess alive instead of cold-starting on every
/// screenshot. Dropping this cache when the worker exits after its idle timeout automatically
/// terminates and reaps any warm plugin child process.
#[derive(Default)]
struct OcrProviderCache {
    active_key: Option<(Option<String>, u64)>,
    provider: Option<Arc<dyn OcrProvider>>,
    cancellation: OcrCancellation,
    automatic: bool,
}

impl OcrProviderCache {
    fn resolve_or_reuse(
        &mut self,
        active_plugin: Option<&str>,
        generation: u64,
        build_provider: impl FnOnce() -> Arc<dyn OcrProvider>,
    ) -> Arc<dyn OcrProvider> {
        let normalized_key = (
            active_plugin
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            generation,
        );
        if self.active_key.as_ref() == Some(&normalized_key)
            && let Some(cached) = self.provider.as_ref()
            && cached.is_available()
        {
            return Arc::clone(cached);
        }
        let fresh = build_provider();
        self.active_key = Some(normalized_key);
        self.provider = Some(Arc::clone(&fresh));
        fresh
    }
}

type OcrTaskRunner = Arc<dyn Fn(&mut OcrProviderCache, ClipItemId) + Send + Sync + 'static>;

struct LazyOcrQueueState {
    pending: VecDeque<(ClipItemId, bool)>,
    worker_running: bool,
    release_requested: bool,
    closing: bool,
    cancellation: OcrCancellation,
}

struct LazyOcrWorkerInner {
    queue: Mutex<LazyOcrQueueState>,
    wake: Condvar,
    idle_timeout: Duration,
    runner: OcrTaskRunner,
}

/// On-demand single-consumer OCR worker that spawns zero threads during startup or standby,
/// preserves warm OCR plugin subprocesses across bursts, and reclaims its worker thread and child
/// processes after an idle timeout while remaining race-free under concurrent enqueueing.
#[derive(Clone)]
pub struct LazyOcrWorker {
    inner: Option<Arc<LazyOcrWorkerInner>>,
}

impl LazyOcrWorker {
    /// Creates an enabled lazy OCR worker with the default 60-second idle reclamation timeout.
    pub fn new(deps: OcrWorkerDeps) -> Self {
        let last_logged_unavailable: Arc<Mutex<Option<Option<String>>>> =
            Arc::new(Mutex::new(None));
        let deps = Arc::new(deps);
        Self::with_runner(
            DEFAULT_OCR_WORKER_IDLE_TIMEOUT,
            Arc::new(move |provider_cache, item_id| {
                process_ocr_item(&deps, provider_cache, &last_logged_unavailable, item_id);
            }),
        )
    }

    /// Creates a no-op OCR worker handle (used in smoke mode) that never spawns a thread.
    pub fn disabled() -> Self {
        Self { inner: None }
    }

    /// Signals any idle warm worker thread to exit promptly so external plugin binaries are
    /// unlocked before plugin reinstallation or removal.
    pub fn release_warm_worker(&self) {
        let Some(inner) = self.inner.as_ref() else {
            return;
        };
        if let Ok(mut state) = inner.queue.lock()
            && state.worker_running
        {
            state.cancellation.cancel();
            state.release_requested = true;
            inner.wake.notify_one();
        }
    }

    pub fn shutdown(&self) -> bool {
        let Some(inner) = self.inner.as_ref() else {
            return true;
        };
        let Ok(mut state) = inner.queue.lock() else {
            return false;
        };
        state.closing = true;
        state.pending.clear();
        state.cancellation.cancel();
        inner.wake.notify_all();
        inner
            .wake
            .wait_timeout_while(state, Duration::from_millis(750), |state| {
                state.worker_running
            })
            .is_ok_and(|(state, _)| !state.worker_running)
    }

    fn with_runner(idle_timeout: Duration, runner: OcrTaskRunner) -> Self {
        Self {
            inner: Some(Arc::new(LazyOcrWorkerInner {
                queue: Mutex::new(LazyOcrQueueState {
                    pending: VecDeque::new(),
                    worker_running: false,
                    release_requested: false,
                    closing: false,
                    cancellation: OcrCancellation::default(),
                }),
                wake: Condvar::new(),
                idle_timeout,
                runner,
            })),
        }
    }

    /// Enqueues a clip item for background OCR, lazily spawning the worker thread on demand.
    pub fn enqueue(&self, item_id: ClipItemId) -> bool {
        self.enqueue_job(item_id, false)
    }

    fn enqueue_automatic(&self, item_id: ClipItemId) -> bool {
        self.enqueue_job(item_id, true)
    }

    fn enqueue_job(&self, item_id: ClipItemId, automatic: bool) -> bool {
        let Some(inner) = self.inner.as_ref() else {
            return false;
        };
        let should_spawn = {
            let Ok(mut state) = inner.queue.lock() else {
                return false;
            };
            if state.closing {
                return false;
            }
            state.pending.push_back((item_id, automatic));
            if state.worker_running {
                inner.wake.notify_one();
                false
            } else {
                state.worker_running = true;
                true
            }
        };
        if should_spawn {
            let worker_inner = Arc::clone(inner);
            let spawned = thread::Builder::new()
                .name("clipboardx-ocr-worker".to_owned())
                .spawn(move || run_lazy_ocr_loop(worker_inner));
            if let Err(err) = spawned {
                tracing::warn!(error = %err, "failed to start OCR worker");
                if let Ok(mut state) = inner.queue.lock() {
                    state.pending.retain(|(id, _)| *id != item_id);
                    state.worker_running = false;
                    inner.wake.notify_all();
                }
                return false;
            }
        }
        true
    }

    #[cfg(test)]
    fn is_worker_running(&self) -> bool {
        self.inner
            .as_ref()
            .and_then(|inner| inner.queue.lock().ok().map(|s| s.worker_running))
            .unwrap_or(false)
    }
}

struct WorkerRunningGuard<'a> {
    inner: &'a LazyOcrWorkerInner,
    armed: bool,
}

impl Drop for WorkerRunningGuard<'_> {
    fn drop(&mut self) {
        if self.armed
            && let Ok(mut state) = self.inner.queue.lock()
        {
            state.worker_running = false;
            self.inner.wake.notify_all();
        }
    }
}

fn run_lazy_ocr_loop(inner: Arc<LazyOcrWorkerInner>) {
    let mut guard = WorkerRunningGuard {
        inner: &inner,
        armed: true,
    };
    let mut provider_cache = OcrProviderCache::default();
    loop {
        let next_item = {
            let Ok(state) = inner.queue.lock() else {
                return;
            };
            let Ok((mut state, _)) =
                inner
                    .wake
                    .wait_timeout_while(state, inner.idle_timeout, |state| {
                        !state.closing && !state.release_requested && state.pending.is_empty()
                    })
            else {
                return;
            };
            if state.closing || state.release_requested {
                None
            } else {
                state
                    .pending
                    .pop_front()
                    .map(|id| (id, state.cancellation.clone()))
            }
        };

        if let Some(((item_id, automatic), cancellation)) = next_item {
            provider_cache.cancellation = cancellation;
            provider_cache.automatic = automatic;
            (inner.runner)(&mut provider_cache, item_id);
            continue;
        }

        // Report release only after the cached provider has reaped its subprocess.
        provider_cache = OcrProviderCache::default();
        let Ok(mut state) = inner.queue.lock() else {
            return;
        };
        state.release_requested = false;
        state.cancellation = OcrCancellation::default();
        if state.closing || state.pending.is_empty() {
            state.worker_running = false;
            guard.armed = false;
            inner.wake.notify_all();
            return;
        }
    }
}

fn process_ocr_item(
    deps: &OcrWorkerDeps,
    provider_cache: &mut OcrProviderCache,
    last_logged_unavailable: &Mutex<Option<Option<String>>>,
    item_id: ClipItemId,
) {
    if provider_cache.cancellation.is_cancelled()
        || (provider_cache.automatic && !deps.config.load().portable.auto_ocr_native)
    {
        if let Ok(mut set) = deps.ocr_in_flight.lock() {
            set.remove(&item_id);
        }
        (deps.on_history_updated)();
        return;
    }
    let mut touched_payload = false;
    {
        // Gate on engine availability BEFORE loading or decoding any image bytes.
        let cfg = deps.config.load();
        let active_plugin = cfg.local.active_ocr_plugin.clone();
        let lang_hint = cfg.portable.ocr_language_strategy.ocr_lang_hint();
        let native = deps.platform.system.native_ocr_provider();
        let registry_gen = deps.ocr_registry.generation();
        let cancellation = provider_cache.cancellation.clone();
        let resolved_provider =
            provider_cache.resolve_or_reuse(active_plugin.as_deref(), registry_gen, || {
                deps.ocr_registry
                    .resolve_provider_for_worker(active_plugin.as_deref(), cancellation.clone())
            });
        let plugin_available =
            resolved_provider.is_available() && resolved_provider.id() != native.id();
        let mode = select_ocr_dispatch_mode(
            active_plugin.as_deref(),
            plugin_available,
            native.is_available(),
        );

        if mode == OcrDispatchMode::Unavailable {
            let was_in_flight = deps
                .ocr_in_flight
                .lock()
                .map(|mut set| set.remove(&item_id))
                .unwrap_or(false);
            if let Ok(mut logged) = last_logged_unavailable.lock()
                && logged.as_ref() != Some(&active_plugin)
            {
                *logged = Some(active_plugin);
                tracing::debug!(
                    provider = resolved_provider.display_name(),
                    "OCR disabled: no native or plugin OCR engine is currently available"
                );
            }
            if was_in_flight {
                (deps.on_history_updated)();
            }
            return;
        }
        if let Ok(mut logged) = last_logged_unavailable.lock() {
            *logged = None;
        }

        let ocr_png_bytes = match deps.engine.load_paste_payload(item_id, false) {
            Ok(ClipboardPayload::Image { png_bytes, .. }) => Some(png_bytes),
            Ok(payload) => single_image_file_path_from_payload(&payload)
                .and_then(|path| load_image_file_as_png_bytes(&path)),
            Err(err) => {
                tracing::warn!(
                    code = ?err.code(),
                    clip_id = item_id.0,
                    "background OCR failed to load clip payload"
                );
                None
            }
        };
        let recognized = if let Some(png_bytes) = ocr_png_bytes {
            touched_payload = true;
            match mode {
                OcrDispatchMode::DirectProvider => recognize_background_ocr(
                    resolved_provider.as_ref(),
                    &png_bytes,
                    lang_hint,
                    item_id,
                ),
                OcrDispatchMode::Unavailable => None,
            }
        } else {
            None
        };

        if let Ok(mut set) = deps.ocr_in_flight.lock() {
            set.remove(&item_id);
        }
        if let Some(full_text) = recognized
            && !cancellation.is_cancelled()
            && !full_text.trim().is_empty()
            && let Err(err) = deps.engine.update_ocr_text(item_id, full_text)
        {
            tracing::warn!(code = ?err.code(), "failed to store OCR text");
        }
        (deps.on_history_updated)();
    }
    if touched_payload {
        deps.platform.system.trim_allocator_caches();
    }
}

fn recognize_background_ocr(
    provider: &dyn OcrProvider,
    png_bytes: &[u8],
    lang_hint: Option<&str>,
    item_id: ClipItemId,
) -> Option<String> {
    match provider.recognize_png(png_bytes, lang_hint) {
        Ok(output) => Some(output.full_text),
        Err(err) => {
            tracing::warn!(
                code = ?err.code(),
                clip_id = item_id.0,
                "background OCR provider failed"
            );
            None
        }
    }
}

#[cfg(test)]
#[path = "background_workers_tests.rs"]
mod tests;
