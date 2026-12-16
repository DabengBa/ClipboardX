//! Background worker threads for asynchronous global hotkey portal registration,
//! clipboard event capture, subprocess-isolated OCR, periodic zero-telemetry update checks,
//! and single-instance wakeup / OTP / retention / dual-channel image staging maintenance.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use cbx_engine::{
    ClipboardCoalescer, CoalesceDecision, CoreEngineActor, DEFAULT_IMAGE_STAGING_MAX_BYTES,
    DEFAULT_IMAGE_STAGING_MAX_FILES, DEFAULT_IMAGE_STAGING_MIN_AGE_SECS, ImagePasteStaging,
};
use cbx_model::{
    AppConfig, CapturedNativeFormat, ClipItemId, ClipKind, ClipboardPayload, HotkeyEventKind,
    OcrProvider, SoundCue,
};
use cbx_ocr::{
    ChildCommandConfigurator, resolve_active_provider, resolve_active_provider_with_configurator,
};
use cbx_platform::{
    CaptureGate, ClipboardWatchSubscription, HotkeySubscription, PlatformBundle,
    load_image_file_as_png_bytes, single_image_file_path_from_payload,
};
use cbx_shell_fsm::SequentialPasteQueue;

use super::config_persister::should_skip_captured_payload;
use super::{UiEvent, UiWakeupSlot, trigger_ui_wakeup};

/// Idle duration after which the lazily spawned OCR worker thread exits to release its stack,
/// warm plugin subprocesses, and thread-local allocator caches until the next OCR request arrives.
const DEFAULT_OCR_WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Minimum payload + native-format byte size on non-image captures that triggers an immediate
/// calling-thread allocator cache trim on the clipboard watcher thread (`64 KiB`).
const HEAVY_CAPTURE_ALLOCATOR_TRIM_THRESHOLD_BYTES: usize = 64 * 1024;

/// Returns `true` when ingesting a captured clipboard event allocated enough transient payload or
/// AppKit/OS buffers that the clipboard watcher thread should purge its local allocator caches.
pub(crate) fn should_trim_allocator_after_capture(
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
    Poll(mpsc::SyncSender<Option<HotkeyEventKind>>),
    Shutdown,
}

/// Pure-safe [`HotkeySubscription`] proxy keeping a potentially `!Send` OS subscription handle
/// on the background worker thread that performed blocking XDG Desktop Portal D-Bus shortcut
/// registration, preventing cold-start UI freezes on Wayland sessions.
pub(crate) struct WorkerOwnedHotkeySubscription {
    ready: Arc<AtomicBool>,
    hook_active: Arc<AtomicBool>,
    push_supported: Arc<AtomicBool>,
    pending_event: Arc<AtomicBool>,
    wakeup: HotkeyWakeupSlot,
    cmd_tx: Mutex<Sender<WorkerHotkeyCommand>>,
}

impl WorkerOwnedHotkeySubscription {
    pub(crate) fn spawn<F>(register_fn: F, on_ready: impl FnOnce() + Send + 'static) -> Self
    where
        F: FnOnce() -> Result<Box<dyn HotkeySubscription>, cbx_model::PlatformError>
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

        let _ = thread::Builder::new()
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
            });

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
    fn poll_event(&self) -> Option<HotkeyEventKind> {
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
pub(crate) enum OcrDispatchMode {
    DirectProvider,
    Unavailable,
}

/// Pure OS-agnostic routing decision selecting whether an OCR task should invoke the resolved
/// provider (plugin or OS-native) or skip with zero disk/image decode overhead.
pub(crate) fn select_ocr_dispatch_mode(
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

/// Fast zero-image-I/O check returning whether any configured OCR plugin or native OS OCR engine
/// is currently available before queueing or loading image payloads.
pub(crate) fn has_available_ocr_engine_for(
    platform: &PlatformBundle,
    active_plugin: Option<&str>,
    plugins_dir: &Path,
) -> bool {
    let native = platform.system.native_ocr_provider();
    let trimmed_plugin = active_plugin.map(str::trim).filter(|s| !s.is_empty());
    let plugin_available = if let Some(plugin_id) = trimmed_plugin {
        let resolved = resolve_active_provider(Some(plugin_id), plugins_dir, Arc::clone(&native));
        resolved.is_available() && resolved.id() != native.id()
    } else {
        false
    };
    select_ocr_dispatch_mode(trimmed_plugin, plugin_available, native.is_available())
        != OcrDispatchMode::Unavailable
}

pub(crate) struct ClipboardWatcherDeps {
    pub(crate) platform: Arc<PlatformBundle>,
    pub(crate) gate: CaptureGate,
    pub(crate) engine: CoreEngineActor,
    pub(crate) config: Arc<ArcSwap<AppConfig>>,
    pub(crate) paused: Arc<AtomicBool>,
    pub(crate) plugins_dir: PathBuf,
    pub(crate) ocr_worker: LazyOcrWorker,
    pub(crate) ocr_in_flight: Arc<Mutex<HashSet<ClipItemId>>>,
    pub(crate) writes_since_prune: Arc<AtomicUsize>,
    pub(crate) paste_queue: Arc<Mutex<SequentialPasteQueue>>,
    pub(crate) on_queue_captured: Option<Arc<dyn Fn(ClipItemId) + Send + Sync>>,
    pub(crate) ui_tx: Sender<UiEvent>,
    pub(crate) ui_wakeup: UiWakeupSlot,
}

/// Starts the background OS clipboard watcher with duplicate-burst coalescing, sensitive/regex
/// skip evaluation, continuous paste-queue recording, automatic image OCR queueing, and post-image
/// working-set trimming.
pub(crate) fn start_background_clipboard_watcher(
    deps: ClipboardWatcherDeps,
) -> Option<Box<dyn ClipboardWatchSubscription>> {
    let ClipboardWatcherDeps {
        platform,
        gate,
        engine,
        config,
        paused,
        plugins_dir,
        ocr_worker,
        ocr_in_flight,
        writes_since_prune,
        paste_queue,
        on_queue_captured,
        ui_tx,
        ui_wakeup,
    } = deps;
    let platform_for_watch = Arc::clone(&platform);
    let coalescer = Arc::new(Mutex::new(ClipboardCoalescer::default()));

    match platform.start_clipboard_watcher(
        gate,
        Box::new(move |event| {
            if paused.load(Ordering::Acquire) {
                return;
            }
            let fingerprint = payload_coalesce_fingerprint(&event.payload);
            if let Ok(mut guard) = coalescer.lock()
                && matches!(
                    guard.evaluate(
                        &fingerprint,
                        event.source_app_name.as_deref(),
                        event.captured_at_ms
                    ),
                    CoalesceDecision::DropDuplicate
                )
            {
                return;
            }
            let cfg_snap = config.load();
            if should_skip_captured_payload(&event.payload, &cfg_snap) {
                return;
            }
            let is_image_event = event.payload.kind() == ClipKind::Image;
            let should_trim_capture =
                should_trim_allocator_after_capture(&event.payload, &event.native_formats);
            match engine.ingest_event(event) {
                Ok(Some(id)) => {
                    writes_since_prune.fetch_add(1, Ordering::Relaxed);
                    let auto_enqueued = paste_queue
                        .lock()
                        .map(|mut q| q.on_captured_clip(id))
                        .unwrap_or(false);
                    if auto_enqueued {
                        if let Some(cb) = on_queue_captured.as_ref() {
                            cb(id);
                        }
                        let _ = ui_tx.send(UiEvent::HistoryUpdated);
                        trigger_ui_wakeup(&ui_wakeup);
                    }
                    if is_image_event
                        && cfg_snap.auto_ocr_native
                        && has_available_ocr_engine_for(
                            &platform_for_watch,
                            cfg_snap.active_ocr_plugin.as_deref(),
                            &plugins_dir,
                        )
                    {
                        if let Ok(mut set) = ocr_in_flight.lock() {
                            set.insert(id);
                        }
                        ocr_worker.enqueue(id);
                    }
                    if should_trim_capture {
                        platform_for_watch.system.trim_allocator_caches();
                    }
                    if cfg_snap.sound_on_copy {
                        platform_for_watch
                            .system
                            .play_sound_cue(SoundCue::CopyCaptured);
                    }
                }
                Ok(None) => {
                    if should_trim_capture {
                        platform_for_watch.system.trim_allocator_caches();
                    }
                }
                Err(err) => {
                    if should_trim_capture {
                        platform_for_watch.system.trim_allocator_caches();
                    }
                    tracing::warn!(error = %err, "clipboard event ingestion failed");
                }
            }
        }),
    ) {
        Ok(handle) => Some(handle),
        Err(err) => {
            tracing::warn!(error = %err, "clipboard watcher initialization failed");
            None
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
pub(crate) fn prune_paste_staging_dir(data_dir: &Path) -> usize {
    ImagePasteStaging::prune_budget(
        &data_dir.join("paste_staging"),
        DEFAULT_IMAGE_STAGING_MAX_FILES,
        DEFAULT_IMAGE_STAGING_MAX_BYTES,
        DEFAULT_IMAGE_STAGING_MIN_AGE_SECS,
    )
}

/// Removes abandoned external-editor scratch files under `data_dir/editor_scratch` older than
/// `max_age` so crashes or detached OS launchers never leave plaintext clips on disk indefinitely.
pub(crate) fn prune_stale_editor_scratch_dir(data_dir: &Path, max_age: Duration) -> usize {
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
pub(crate) fn prune_transient_disk_caches(data_dir: &Path, updates_dir: &Path) -> u64 {
    let staging_dir = data_dir.join("paste_staging");
    let scratch_dir = data_dir.join("editor_scratch");
    let before_aux = super::dir_size(&staging_dir)
        .saturating_add(super::dir_size(&scratch_dir))
        .saturating_add(super::dir_size(updates_dir));
    let logs_reclaimed = crate::logging::prune_inactive_logs_to_budget(&data_dir.join("logs"));
    let _ = prune_paste_staging_dir(data_dir);
    let _ = prune_stale_editor_scratch_dir(data_dir, Duration::from_secs(60 * 60));
    let _ = cbx_updater::prune_stale_updates_dir(updates_dir, Duration::from_secs(60 * 60));
    let after_aux = super::dir_size(&staging_dir)
        .saturating_add(super::dir_size(&scratch_dir))
        .saturating_add(super::dir_size(updates_dir));
    logs_reclaimed.saturating_add(before_aux.saturating_sub(after_aux))
}

pub(crate) struct OcrWorkerDeps {
    pub(crate) platform: Arc<PlatformBundle>,
    pub(crate) engine: CoreEngineActor,
    pub(crate) config: Arc<ArcSwap<AppConfig>>,
    pub(crate) plugins_dir: PathBuf,
    pub(crate) ocr_in_flight: Arc<Mutex<HashSet<ClipItemId>>>,
    pub(crate) ui_tx: Sender<UiEvent>,
    pub(crate) ui_wakeup: UiWakeupSlot,
}

/// Thread-local warm OCR provider cache owned by the lazy OCR worker thread.
///
/// Reuses the active [`OcrProvider`] instance across back-to-back OCR requests so external
/// JSON-RPC / RapidOCR plugins keep their warm subprocess alive instead of cold-starting on every
/// screenshot. Dropping this cache when the worker exits after its idle timeout automatically
/// terminates and reaps any warm plugin child process.
#[derive(Default)]
struct OcrProviderCache {
    active_key: Option<Option<String>>,
    provider: Option<Arc<dyn OcrProvider>>,
}

impl OcrProviderCache {
    fn resolve_or_reuse(
        &mut self,
        active_plugin: Option<&str>,
        build_provider: impl FnOnce() -> Arc<dyn OcrProvider>,
    ) -> Arc<dyn OcrProvider> {
        let normalized_key = active_plugin
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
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
    pending: VecDeque<ClipItemId>,
    worker_running: bool,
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
pub(crate) struct LazyOcrWorker {
    inner: Option<Arc<LazyOcrWorkerInner>>,
}

impl LazyOcrWorker {
    /// Creates an enabled lazy OCR worker with the default 60-second idle reclamation timeout.
    pub(crate) fn new(deps: OcrWorkerDeps) -> Self {
        let system_for_hook = Arc::clone(&deps.platform.system);
        let cmd_hook: ChildCommandConfigurator = Arc::new(move |cmd| {
            system_for_hook.configure_background_child_command(cmd);
        });
        let last_logged_unavailable: Arc<Mutex<Option<Option<String>>>> =
            Arc::new(Mutex::new(None));
        let deps = Arc::new(deps);
        Self::with_runner(
            DEFAULT_OCR_WORKER_IDLE_TIMEOUT,
            Arc::new(move |provider_cache, item_id| {
                process_ocr_item(
                    &deps,
                    &cmd_hook,
                    provider_cache,
                    &last_logged_unavailable,
                    item_id,
                );
            }),
        )
    }

    /// Creates a no-op OCR worker handle (used in smoke mode) that never spawns a thread.
    pub(crate) fn disabled() -> Self {
        Self { inner: None }
    }

    fn with_runner(idle_timeout: Duration, runner: OcrTaskRunner) -> Self {
        Self {
            inner: Some(Arc::new(LazyOcrWorkerInner {
                queue: Mutex::new(LazyOcrQueueState {
                    pending: VecDeque::new(),
                    worker_running: false,
                }),
                wake: Condvar::new(),
                idle_timeout,
                runner,
            })),
        }
    }

    /// Enqueues a clip item for background OCR, lazily spawning the worker thread on demand.
    pub(crate) fn enqueue(&self, item_id: ClipItemId) {
        let Some(inner) = self.inner.as_ref() else {
            return;
        };
        let should_spawn = {
            let Ok(mut state) = inner.queue.lock() else {
                return;
            };
            state.pending.push_back(item_id);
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
            if spawned.is_err()
                && let Ok(mut state) = inner.queue.lock()
            {
                state.worker_running = false;
            }
        }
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
            let Ok(mut state) = inner.queue.lock() else {
                return;
            };
            if let Some(id) = state.pending.pop_front() {
                Some(id)
            } else {
                let deadline = Instant::now() + inner.idle_timeout;
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        state.worker_running = false;
                        guard.armed = false;
                        break None;
                    }
                    let Ok((next_guard, wait_res)) = inner.wake.wait_timeout(state, remaining)
                    else {
                        return;
                    };
                    state = next_guard;
                    if let Some(id) = state.pending.pop_front() {
                        break Some(id);
                    }
                    if wait_res.timed_out() {
                        state.worker_running = false;
                        guard.armed = false;
                        break None;
                    }
                }
            }
        };

        let Some(item_id) = next_item else {
            return;
        };
        (inner.runner)(&mut provider_cache, item_id);
    }
}

fn process_ocr_item(
    deps: &OcrWorkerDeps,
    cmd_hook: &ChildCommandConfigurator,
    provider_cache: &mut OcrProviderCache,
    last_logged_unavailable: &Mutex<Option<Option<String>>>,
    item_id: ClipItemId,
) {
    let mut touched_payload = false;
    {
        // Gate on engine availability BEFORE loading or decoding any image bytes.
        let cfg = deps.config.load();
        let active_plugin = cfg.active_ocr_plugin.clone();
        let lang_hint = cfg.ocr_language_strategy.ocr_lang_hint();
        let native = deps.platform.system.native_ocr_provider();
        let resolved_provider = provider_cache.resolve_or_reuse(active_plugin.as_deref(), || {
            resolve_active_provider_with_configurator(
                active_plugin.as_deref(),
                &deps.plugins_dir,
                Arc::clone(&native),
                Some(Arc::clone(cmd_hook)),
            )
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
                let _ = deps.ui_tx.send(UiEvent::HistoryUpdated);
                trigger_ui_wakeup(&deps.ui_wakeup);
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
            Err(_) => None,
        };
        let recognized = if let Some(png_bytes) = ocr_png_bytes {
            touched_payload = true;
            match mode {
                OcrDispatchMode::DirectProvider => resolved_provider
                    .recognize_png(&png_bytes, lang_hint)
                    .ok()
                    .map(|out| out.full_text),
                OcrDispatchMode::Unavailable => None,
            }
        } else {
            None
        };

        if let Ok(mut set) = deps.ocr_in_flight.lock() {
            set.remove(&item_id);
        }
        if let Some(full_text) = recognized
            && !full_text.trim().is_empty()
            && let Err(err) = deps.engine.update_ocr_text(item_id, full_text)
        {
            tracing::warn!(error = %err, "failed to store OCR text");
        }
        let _ = deps.ui_tx.send(UiEvent::HistoryUpdated);
        trigger_ui_wakeup(&deps.ui_wakeup);
    }
    if touched_payload {
        deps.platform.system.trim_allocator_caches();
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    use super::*;

    #[test]
    fn worker_owned_hotkey_subscription_bridges_non_send_handle_without_blocking_caller() {
        struct NonSendStubSub {
            _not_send: Rc<()>,
            fired: AtomicBool,
            dropped: Arc<AtomicBool>,
        }

        impl HotkeySubscription for NonSendStubSub {
            fn poll_event(&self) -> Option<HotkeyEventKind> {
                if !self.fired.swap(true, Ordering::AcqRel) {
                    Some(HotkeyEventKind::TogglePanelPressed)
                } else {
                    None
                }
            }

            fn is_system_hook_active(&self) -> bool {
                true
            }
        }

        impl Drop for NonSendStubSub {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::Release);
            }
        }

        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);
        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_in_worker = Arc::clone(&dropped);

        let proxy = WorkerOwnedHotkeySubscription::spawn(
            move || {
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
                Ok(Box::new(NonSendStubSub {
                    _not_send: Rc::new(()),
                    fired: AtomicBool::new(false),
                    dropped: dropped_in_worker,
                }))
            },
            move || {
                let _ = ready_tx.send(());
            },
        );

        assert_eq!(proxy.poll_event(), None);
        assert!(!proxy.is_system_hook_active());

        let _ = release_tx.send(());
        assert!(ready_rx.recv_timeout(Duration::from_secs(2)).is_ok());

        assert!(proxy.is_system_hook_active());
        assert_eq!(
            proxy.poll_event(),
            Some(HotkeyEventKind::TogglePanelPressed)
        );
        assert_eq!(proxy.poll_event(), None);

        drop(proxy);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !dropped.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(dropped.load(Ordering::Acquire));
    }

    #[test]
    fn prune_paste_staging_dir_preserves_freshly_staged_png() {
        let dir = std::env::temp_dir().join(format!(
            "cbx_bg_staging_test_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let staged = ImagePasteStaging::stage_png(&dir.join("paste_staging"), b"\x89PNG\r\n\x1a\n");
        assert!(staged.is_ok());
        assert_eq!(prune_paste_staging_dir(&dir), 0);
        if let Ok(path) = staged {
            assert!(path.is_file());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_transient_disk_caches_reclaims_oversized_legacy_logs_while_keeping_fresh_updates() {
        let dir = std::env::temp_dir().join(format!(
            "cbx_bg_transient_prune_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let logs_dir = dir.join("logs");
        let updates_dir = dir.join("updates");
        assert!(std::fs::create_dir_all(&logs_dir).is_ok());
        assert!(std::fs::create_dir_all(&updates_dir).is_ok());

        let oversized_log = logs_dir.join("clipboardx.log.2026-12-06");
        let oversized_len = (crate::logging::MAX_LOG_BYTES_PER_DAY as usize) + 1024;
        assert!(std::fs::write(&oversized_log, vec![b'E'; oversized_len]).is_ok());

        let fresh_part = updates_dir.join(".unverified-release-0.8.7-1-0.part");
        assert!(std::fs::write(&fresh_part, b"in-flight").is_ok());

        let reclaimed = prune_transient_disk_caches(&dir, &updates_dir);
        assert!(reclaimed >= oversized_len as u64);
        assert!(!oversized_log.exists());
        assert!(fresh_part.is_file());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn counterexample_heavy_text_and_native_format_captures_trigger_watcher_allocator_trim() {
        let small_text = ClipboardPayload::Text {
            plain: "hello".to_owned(),
        };
        assert!(!should_trim_allocator_after_capture(&small_text, &[]));

        let large_text = ClipboardPayload::Text {
            plain: "a".repeat(HEAVY_CAPTURE_ALLOCATOR_TRIM_THRESHOLD_BYTES),
        };
        assert!(should_trim_allocator_after_capture(&large_text, &[]));

        let heavy_native = vec![CapturedNativeFormat {
            os_kind: cbx_model::OsKind::MacOs,
            format_name: "public.html".to_owned(),
            bytes: vec![b'x'; HEAVY_CAPTURE_ALLOCATOR_TRIM_THRESHOLD_BYTES],
        }];
        assert!(should_trim_allocator_after_capture(
            &small_text,
            &heavy_native
        ));

        let tiny_img = ClipboardPayload::Image {
            png_bytes: vec![1, 2, 3],
            width: 1,
            height: 1,
        };
        assert!(should_trim_allocator_after_capture(&tiny_img, &[]));
    }

    #[test]
    fn counterexample_linux_without_ocr_plugin_skips_image_load_and_stays_unavailable() {
        // Real Linux default configuration without tesseract or plugin: stays Unavailable.
        assert_eq!(
            select_ocr_dispatch_mode(None, false, false),
            OcrDispatchMode::Unavailable
        );
        // Configured plugin ID whose binary is missing/uninstalled also resolves to Unavailable.
        assert_eq!(
            select_ocr_dispatch_mode(Some("rapidocr.missing"), false, false),
            OcrDispatchMode::Unavailable
        );
        // Installing a valid plugin enables DirectProvider immediately.
        assert_eq!(
            select_ocr_dispatch_mode(Some("rapidocr.official"), true, false),
            OcrDispatchMode::DirectProvider
        );
    }

    #[test]
    fn property_select_ocr_dispatch_mode_covers_plugin_native_and_unavailable_matrix() {
        for active_plugin in [None, Some(""), Some("   "), Some("rapidocr.official")] {
            let has_named_plugin = active_plugin.is_some_and(|s| !s.trim().is_empty());
            for plugin_available in [false, true] {
                for native_available in [false, true] {
                    let got =
                        select_ocr_dispatch_mode(active_plugin, plugin_available, native_available);
                    let expected = if (has_named_plugin && plugin_available) || native_available {
                        OcrDispatchMode::DirectProvider
                    } else {
                        OcrDispatchMode::Unavailable
                    };
                    assert_eq!(
                        got, expected,
                        "active_plugin={active_plugin:?} plugin_avail={plugin_available} native_avail={native_available}"
                    );
                }
            }
        }
    }

    #[test]
    fn counterexample_ocr_provider_cache_reuses_warm_instance_across_requests_and_drops_on_switch()
    {
        struct CountingProvider {
            id: String,
            available: bool,
            dropped: Arc<AtomicBool>,
        }

        impl Drop for CountingProvider {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::Release);
            }
        }

        impl OcrProvider for CountingProvider {
            fn id(&self) -> &str {
                &self.id
            }
            fn display_name(&self) -> &str {
                &self.id
            }
            fn is_available(&self) -> bool {
                self.available
            }
            fn recognize_png(
                &self,
                _png_bytes: &[u8],
                _lang_hint: Option<&str>,
            ) -> Result<cbx_model::OcrOutput, cbx_model::OcrError> {
                Ok(cbx_model::OcrOutput {
                    full_text: "ok".to_owned(),
                    provider_id: self.id.clone(),
                })
            }
        }

        let mut cache = OcrProviderCache::default();
        let build_count = AtomicUsize::new(0);
        let first_dropped = Arc::new(AtomicBool::new(false));
        let second_dropped = Arc::new(AtomicBool::new(false));

        let p1 = cache.resolve_or_reuse(Some("rapidocr.onnx"), || {
            build_count.fetch_add(1, Ordering::AcqRel);
            Arc::new(CountingProvider {
                id: "rapidocr.onnx".to_owned(),
                available: true,
                dropped: Arc::clone(&first_dropped),
            })
        });
        let p2 = cache.resolve_or_reuse(Some(" rapidocr.onnx "), || {
            build_count.fetch_add(1, Ordering::AcqRel);
            Arc::new(CountingProvider {
                id: "should-not-build".to_owned(),
                available: true,
                dropped: Arc::new(AtomicBool::new(false)),
            })
        });
        assert_eq!(
            build_count.load(Ordering::Acquire),
            1,
            "same active plugin must reuse the cached warm provider instance"
        );
        assert!(Arc::ptr_eq(&p1, &p2));
        drop(p1);
        drop(p2);
        assert!(!first_dropped.load(Ordering::Acquire));

        // Switching plugin drops the old warm provider and builds the new one.
        let p3 = cache.resolve_or_reuse(None, || {
            build_count.fetch_add(1, Ordering::AcqRel);
            Arc::new(CountingProvider {
                id: "native".to_owned(),
                available: true,
                dropped: Arc::clone(&second_dropped),
            })
        });
        assert_eq!(build_count.load(Ordering::Acquire), 2);
        assert!(first_dropped.load(Ordering::Acquire));
        assert_eq!(p3.id(), "native");
        drop(p3);
        drop(cache);
        assert!(second_dropped.load(Ordering::Acquire));
    }

    #[test]
    fn counterexample_worker_hotkey_subscription_push_callback_wakes_and_drains_queue() {
        use std::collections::VecDeque;
        use std::sync::atomic::AtomicUsize;

        struct PushStubSub {
            queue: Arc<Mutex<VecDeque<HotkeyEventKind>>>,
            wakeup: HotkeyWakeupSlot,
            poll_calls: Arc<AtomicUsize>,
        }

        impl HotkeySubscription for PushStubSub {
            fn poll_event(&self) -> Option<HotkeyEventKind> {
                self.poll_calls.fetch_add(1, Ordering::AcqRel);
                self.queue.lock().ok()?.pop_front()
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

        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let sub_wakeup: HotkeyWakeupSlot = Arc::new(Mutex::new(None));
        let poll_calls = Arc::new(AtomicUsize::new(0));
        let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);
        let q_worker = Arc::clone(&queue);
        let w_worker = Arc::clone(&sub_wakeup);
        let p_worker = Arc::clone(&poll_calls);

        let proxy = WorkerOwnedHotkeySubscription::spawn(
            move || {
                Ok(Box::new(PushStubSub {
                    queue: q_worker,
                    wakeup: w_worker,
                    poll_calls: p_worker,
                }))
            },
            move || {
                let _ = ready_tx.send(());
            },
        );
        let wake_hits = Arc::new(AtomicUsize::new(0));
        let wake_hits_cb = Arc::clone(&wake_hits);
        assert!(proxy.set_wakeup_callback(Arc::new(move || {
            wake_hits_cb.fetch_add(1, Ordering::AcqRel);
        })));
        assert!(ready_rx.recv_timeout(Duration::from_secs(2)).is_ok());

        // Drain initial ready probe, then verify repeated idle `poll_event()` does NOT wake worker.
        assert_eq!(proxy.poll_event(), None);
        let polls_after_idle_start = poll_calls.load(Ordering::Acquire);
        for _ in 0..10 {
            assert_eq!(proxy.poll_event(), None);
        }
        assert_eq!(
            poll_calls.load(Ordering::Acquire),
            polls_after_idle_start,
            "idle polls must short-circuit with zero worker round-trips when push is active"
        );

        // Push two back-to-back events and verify wakeup fires and both drain cleanly.
        if let Ok(mut q) = queue.lock() {
            q.push_back(HotkeyEventKind::TogglePanelPressed);
            q.push_back(HotkeyEventKind::TogglePausePressed);
        }
        if let Some(cb) = sub_wakeup.lock().ok().and_then(|g| g.clone()) {
            cb();
        }
        assert!(wake_hits.load(Ordering::Acquire) >= 1);
        assert_eq!(
            proxy.poll_event(),
            Some(HotkeyEventKind::TogglePanelPressed)
        );
        assert_eq!(
            proxy.poll_event(),
            Some(HotkeyEventKind::TogglePausePressed)
        );
        assert_eq!(proxy.poll_event(), None);
    }

    #[test]
    fn counterexample_lazy_ocr_worker_spawns_on_demand_exits_after_idle_and_respawns_cleanly() {
        let disabled = LazyOcrWorker::disabled();
        disabled.enqueue(ClipItemId(1));
        assert!(!disabled.is_worker_running());

        let processed = Arc::new(Mutex::new(Vec::<i64>::new()));
        let processed_in_worker = Arc::clone(&processed);
        let (done_tx, done_rx) = mpsc::channel::<i64>();
        let worker = LazyOcrWorker::with_runner(
            Duration::from_millis(60),
            Arc::new(move |_cache, id| {
                if let Ok(mut list) = processed_in_worker.lock() {
                    list.push(id.0);
                }
                let _ = done_tx.send(id.0);
            }),
        );

        // Zero resident threads before any OCR item is enqueued.
        assert!(!worker.is_worker_running());

        // First burst spawns the worker and drains items in FIFO order.
        worker.enqueue(ClipItemId(10));
        worker.enqueue(ClipItemId(20));
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).ok(), Some(10));
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).ok(), Some(20));

        // After the idle timeout elapses, the worker exits and releases its thread.
        let exit_deadline = Instant::now() + Duration::from_secs(2);
        while worker.is_worker_running() && Instant::now() < exit_deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !worker.is_worker_running(),
            "lazy OCR worker must exit after idle timeout instead of staying resident"
        );

        // Enqueueing after idle exit seamlessly respawns a fresh worker with zero dropped tasks.
        worker.enqueue(ClipItemId(30));
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).ok(), Some(30));
        let recorded = processed
            .lock()
            .map(|list| list.clone())
            .unwrap_or_default();
        assert_eq!(recorded, vec![10, 20, 30]);
    }
}
