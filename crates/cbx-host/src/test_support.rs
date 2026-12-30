//! Shared deterministic test helpers for headless runtime and GPUI UI tests.

use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cbx_domain::{CapturedClipboardEvent, ClipboardPayload};

use crate::runtime::AppRuntime;

/// Source-app label of LAN Quick Drop captures, for UI fixtures.
pub use cbx_engine::LAN_QUICK_DROP_SOURCE_APP;

static HEADLESS_DIR_SEQ: AtomicU64 = AtomicU64::new(1);
static HEADLESS_UI_SERIAL_LOCK: Mutex<()> = Mutex::new(());

/// Serializes headless tests that share the global locale and OS clipboard state.
pub fn acquire_headless_ui_test_lock() -> MutexGuard<'static, ()> {
    let guard = HEADLESS_UI_SERIAL_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    cbx_config::i18n::set_locale("zh-CN");
    guard
}

/// Temporary isolated data directory removed automatically on drop.
pub struct IsolatedTestDir(PathBuf);

impl IsolatedTestDir {
    /// Creates a unique temporary directory tagged with `prefix`.
    pub fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = HEADLESS_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "cbx_headless_ui_{prefix}_{}_{nanos}_{seq}",
            std::process::id()
        ));
        assert!(
            fs::create_dir(&path).is_ok(),
            "create unique isolated test directory"
        );
        Self(path)
    }

    /// Returns the isolated directory path.
    pub fn path(&self) -> PathBuf {
        self.0.clone()
    }
}

impl Drop for IsolatedTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Boots an isolated encrypted headless runtime inside `dir`.
pub fn build_test_runtime(
    dir: &IsolatedTestDir,
) -> Result<Rc<AppRuntime>, cbx_domain::ClipboardXError> {
    AppRuntime::new_for_headless_ui_test(dir.path())
}

/// Ingests a deterministic text clip into `rt` for test fixtures.
pub fn ingest_text(rt: &AppRuntime, text: &str, app_name: &str, ts_ms: i64) {
    let event = CapturedClipboardEvent {
        payload: ClipboardPayload::Text {
            plain: text.to_owned(),
        },
        native_formats: Vec::new(),
        source_app_name: Some(app_name.to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: ts_ms,
    };
    let res = rt.engine.ingest_event(event);
    assert!(
        res.is_ok(),
        "ingest_event should succeed for test fixture: {res:?}"
    );
}

/// Holds the single-writer engine thread behind a condition variable until released or dropped.
pub struct WriterLatchGuard {
    release: Arc<(Mutex<bool>, Condvar)>,
}

impl WriterLatchGuard {
    /// Releases the paused writer thread immediately.
    pub fn release(self) {
        drop(self);
    }
}

impl Drop for WriterLatchGuard {
    fn drop(&mut self) {
        let (lock, cv) = &*self.release;
        if let Ok(mut released) = lock.lock() {
            *released = true;
            cv.notify_all();
        }
    }
}

/// Pauses `rt`'s single-writer engine thread for up to `max_wait` and returns once the writer has
/// entered the latch, allowing headless UI tests to verify non-blocking summon and dismissal.
pub fn pause_engine_writer(rt: &AppRuntime, max_wait: Duration) -> WriterLatchGuard {
    let entered = Arc::new((Mutex::new(false), Condvar::new()));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let entered_worker = Arc::clone(&entered);
    let release_worker = Arc::clone(&release);
    let _ = rt
        .engine
        .send(cbx_engine::EngineCommand::Task(Box::new(move |_| {
            {
                let (lock, cv) = &*entered_worker;
                if let Ok(mut started) = lock.lock() {
                    *started = true;
                    cv.notify_all();
                }
            }
            let (lock, cv) = &*release_worker;
            if let Ok(guard) = lock.lock() {
                let _ = cv.wait_timeout_while(guard, max_wait, |done| !*done);
            }
        })));
    let (lock, cv) = &*entered;
    if let Ok(guard) = lock.lock() {
        let _ = cv.wait_timeout_while(guard, Duration::from_secs(2), |started| !*started);
    }
    WriterLatchGuard { release }
}

/// Advances the live privacy epoch on `rt`'s revocation gate so tests can verify unconfirmed
/// safe-empty fallback when no trusted snapshot exists.
pub fn bump_privacy_epoch(rt: &AppRuntime) {
    rt.engine.revocation_gate().bump_privacy_epoch();
}

/// Queue depth and rejection summary exposed for headless dual-queue saturation tests without
/// leaking internal engine types into UI crates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeadlessQueueMetrics {
    pub work_depth: usize,
    pub work_peak_depth: usize,
    pub work_bytes: usize,
    pub work_peak_bytes: usize,
    pub rejected_writes: u64,
    pub rejected_background: u64,
    pub cancelled_tasks: u64,
    pub completed_writes: u64,
}

/// Returns current bounded engine queue accounting metrics.
pub fn engine_queue_metrics(rt: &AppRuntime) -> HeadlessQueueMetrics {
    let m = rt.engine.queue_metrics();
    HeadlessQueueMetrics {
        work_depth: m.work_current_depth,
        work_peak_depth: m.work_peak_depth,
        work_bytes: m.work_current_bytes,
        work_peak_bytes: m.work_peak_bytes,
        rejected_writes: m.rejected_writes,
        rejected_background: m.rejected_background,
        cancelled_tasks: m.cancelled_tasks,
        completed_writes: m.completed_writes,
    }
}

/// Returns `(desired_gen, applied_gen, desired_visible, applied_visible)` from the actor's
/// side-effect-free visibility observation point.
pub fn engine_visibility_state(rt: &AppRuntime) -> (u64, u64, bool, bool) {
    let s = rt.engine.visibility_state();
    (
        s.desired_gen,
        s.applied_gen,
        s.desired_visible,
        s.applied_visible,
    )
}

/// Cancels queued low-priority background tasks on `rt`'s engine actor.
pub fn cancel_engine_background_work(rt: &AppRuntime) {
    rt.engine.cancel_background_work();
}

/// Enqueues a cancellable low-priority background work item directly on `rt`'s engine actor.
pub fn send_engine_background_task(
    rt: &AppRuntime,
    cost_bytes: usize,
    on_run: impl FnOnce() + Send + 'static,
) -> Result<(), cbx_domain::ClipboardXError> {
    rt.engine.send_background_task(cost_bytes, move |_| {
        on_run();
    })
}

/// Spawns a background thread that submits an interactive clip write to `rt`'s engine actor and
/// returns its completion handle so tests can saturate the work queue while the writer is paused.
pub fn spawn_engine_text_write(
    rt: &AppRuntime,
    text: &str,
    app_name: &str,
    ts_ms: i64,
) -> std::thread::JoinHandle<Result<Option<cbx_domain::ClipItemId>, cbx_domain::ClipboardXError>> {
    let actor = rt.engine.clone();
    let event = CapturedClipboardEvent {
        payload: ClipboardPayload::Text {
            plain: text.to_owned(),
        },
        native_formats: Vec::new(),
        source_app_name: Some(app_name.to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: ts_ms,
    };
    std::thread::spawn(move || actor.ingest_event(event))
}

/// Independent controller holding the single-writer engine thread behind a timed latch for a
/// guaranteed minimum duration, with a fail-safe `Drop` release so test panics never hang.
pub struct IndependentWriterLatch {
    entered_at: std::time::Instant,
    released_at: Arc<Mutex<Option<std::time::Instant>>>,
    abort_early: Arc<(Mutex<bool>, Condvar)>,
    release_writer: Arc<(Mutex<bool>, Condvar)>,
    controller_thread: Option<std::thread::JoinHandle<()>>,
}

impl IndependentWriterLatch {
    /// Starts an independent controller thread that keeps `rt`'s single-writer engine thread
    /// blocked for at least `min_hold` before releasing it automatically.
    pub fn start(rt: &AppRuntime, min_hold: Duration) -> Result<Self, String> {
        let entered = Arc::new((Mutex::new(None::<std::time::Instant>), Condvar::new()));
        let release_writer = Arc::new((Mutex::new(false), Condvar::new()));
        let abort_early = Arc::new((Mutex::new(false), Condvar::new()));
        let released_at = Arc::new(Mutex::new(None::<std::time::Instant>));

        let entered_worker = Arc::clone(&entered);
        let release_worker = Arc::clone(&release_writer);
        let released_at_worker = Arc::clone(&released_at);
        let max_safety_wait = min_hold.saturating_add(Duration::from_secs(10));
        let _ = rt
            .engine
            .send(cbx_engine::EngineCommand::Task(Box::new(move |_| {
                {
                    let (lock, cv) = &*entered_worker;
                    if let Ok(mut slot) = lock.lock() {
                        *slot = Some(std::time::Instant::now());
                        cv.notify_all();
                    }
                }
                let (lock, cv) = &*release_worker;
                if let Ok(guard) = lock.lock() {
                    let _ = cv.wait_timeout_while(guard, max_safety_wait, |done| !*done);
                }
                if let Ok(mut slot) = released_at_worker.lock() {
                    *slot = Some(std::time::Instant::now());
                }
            })));

        let entered_at = {
            let (lock, cv) = &*entered;
            let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
            let (guard, _) = cv
                .wait_timeout_while(guard, Duration::from_secs(5), |slot| slot.is_none())
                .unwrap_or_else(PoisonError::into_inner);
            (*guard).ok_or_else(|| "engine writer did not enter latch within 5s".to_owned())?
        };

        let ctrl_abort = Arc::clone(&abort_early);
        let ctrl_release = Arc::clone(&release_writer);
        let controller_thread = std::thread::Builder::new()
            .name("cbx-test-latch-ctrl".to_owned())
            .spawn(move || {
                let deadline = entered_at + min_hold;
                let (lock, cv) = &*ctrl_abort;
                let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                while !*guard {
                    let now = std::time::Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let (next, _) = cv
                        .wait_timeout(guard, deadline.saturating_duration_since(now))
                        .unwrap_or_else(PoisonError::into_inner);
                    guard = next;
                }
                drop(guard);
                let (rlock, rcv) = &*ctrl_release;
                if let Ok(mut released) = rlock.lock() {
                    *released = true;
                    rcv.notify_all();
                }
            })
            .map_err(|err| format!("failed to spawn latch controller thread: {err}"))?;

        Ok(Self {
            entered_at,
            released_at,
            abort_early,
            release_writer,
            controller_thread: Some(controller_thread),
        })
    }

    /// Monotonic instant when the single-writer engine thread actually entered the latch.
    pub const fn entered_at(&self) -> std::time::Instant {
        self.entered_at
    }

    /// Returns whether the writer thread has already exited the latch.
    pub fn is_released(&self) -> bool {
        self.released_at
            .lock()
            .map(|slot| slot.is_some())
            .unwrap_or(false)
    }

    /// Waits for the independent controller to complete its full `min_hold` window and release the
    /// writer, returning `(entered_at, released_at)`.
    pub fn wait_for_release(mut self) -> Result<(std::time::Instant, std::time::Instant), String> {
        if let Some(handle) = self.controller_thread.take() {
            let _ = handle.join();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(slot) = self.released_at.lock()
                && let Some(released) = *slot
            {
                return Ok((self.entered_at, released));
            }
            if std::time::Instant::now() >= deadline {
                return Err("engine writer did not record release timestamp within 5s".to_owned());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for IndependentWriterLatch {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.abort_early;
            if let Ok(mut aborted) = lock.lock() {
                *aborted = true;
                cv.notify_all();
            }
        }
        {
            let (lock, cv) = &*self.release_writer;
            if let Ok(mut released) = lock.lock() {
                *released = true;
                cv.notify_all();
            }
        }
        if let Some(handle) = self.controller_thread.take() {
            let _ = handle.join();
        }
    }
}
