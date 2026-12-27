//! Zero-telemetry periodic and manual software update checks, staged release downloads,
//! and atomic `pending_update.json` cache persistence.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use cbx_domain::{AppConfig, UpdateChannel, UpdateClient, UpdateReleaseInfo};
use cbx_platform::PlatformBundle;
use cbx_updater::{GitHubUpdateClient, download_and_verify_release_cancellable};
use serde::{Deserialize, Serialize};

use super::worker_supervisor::{spawn_named_worker, spawn_tracked_task, spawn_tracked_task_with};
use super::{UiEvent, UiWakeupSlot, UpdateState, trigger_ui_wakeup};

/// Owns the publication state and leases for the update service's active work.
pub(crate) struct UpdateWork {
    state: Mutex<UpdateState>,
    tasks: Mutex<UpdateTasks>,
    drained: Condvar,
}

#[derive(Default)]
struct UpdateTasks {
    closed: bool,
    active: usize,
}

#[derive(Debug)]
pub(crate) struct UpdateWorkClosed;

impl UpdateWork {
    pub(crate) fn new(state: UpdateState) -> Self {
        Self {
            state: Mutex::new(state),
            tasks: Mutex::new(UpdateTasks::default()),
            drained: Condvar::new(),
        }
    }

    pub(crate) fn lock(&self) -> Result<MutexGuard<'_, UpdateState>, UpdateWorkClosed> {
        let tasks = self.tasks.lock().map_err(|_| UpdateWorkClosed)?;
        if tasks.closed {
            return Err(UpdateWorkClosed);
        }
        self.state.lock().map_err(|_| UpdateWorkClosed)
    }

    pub(crate) fn begin(&self) -> Option<ActiveUpdate<'_>> {
        let mut tasks = self.tasks.lock().ok()?;
        if tasks.closed {
            return None;
        }
        tasks.active += 1;
        Some(ActiveUpdate(self))
    }
}

pub(crate) struct ActiveUpdate<'a>(&'a UpdateWork);

impl Drop for ActiveUpdate<'_> {
    fn drop(&mut self) {
        let mut tasks = self.0.tasks.lock().unwrap_or_else(|err| err.into_inner());
        tasks.active -= 1;
        if tasks.active == 0 {
            self.0.drained.notify_all();
        }
    }
}

const PENDING_UPDATE_CACHE_FILE: &str = "pending_update.json";
const PENDING_UPDATE_MAX_AGE_SECS: u64 = 24 * 60 * 60;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedPendingUpdate {
    checked_at_epoch_secs: u64,
    info: UpdateReleaseInfo,
}

fn current_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Persists or clears the one-shot headless update check cache under `data_dir`.
pub fn save_or_clear_pending_update(data_dir: &Path, info: Option<&UpdateReleaseInfo>) {
    let path = data_dir.join(PENDING_UPDATE_CACHE_FILE);
    let Some(release) = info else {
        let _ = std::fs::remove_file(&path);
        return;
    };
    let payload = CachedPendingUpdate {
        checked_at_epoch_secs: current_epoch_secs(),
        info: release.clone(),
    };
    if let Ok(raw) = serde_json::to_vec(&payload) {
        let _ = cbx_config::write_bytes_atomic(&path, &raw);
    }
}

/// Loads a fresh (<24h) unignored update discovered by a headless background check, if any.
pub fn load_fresh_pending_update(
    data_dir: &Path,
    current_version: &str,
    ignored_version: Option<&str>,
) -> Option<UpdateReleaseInfo> {
    let path = data_dir.join(PENDING_UPDATE_CACHE_FILE);
    let bytes = std::fs::read(&path).ok()?;
    let cached: CachedPendingUpdate = serde_json::from_slice(&bytes).ok()?;
    let now = current_epoch_secs();
    if now.saturating_sub(cached.checked_at_epoch_secs) > PENDING_UPDATE_MAX_AGE_SECS {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    let clean_found = cached.info.version.trim().trim_start_matches(['v', 'V']);
    if !cbx_updater::is_newer_semver(current_version, clean_found) {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    if ignored_version.is_some_and(|ign| {
        ign.trim()
            .trim_start_matches(['v', 'V'])
            .eq_ignore_ascii_case(clean_found)
    }) {
        return None;
    }
    Some(cached.info)
}

use crate::host::{UPDATE_CHECK_PERIODIC_INTERVAL, UPDATE_CHECK_RETRY_DELAY};

pub(super) fn next_periodic_update_delay(is_first_attempt: bool, failed: bool) -> Duration {
    if is_first_attempt && failed {
        UPDATE_CHECK_RETRY_DELAY
    } else {
        UPDATE_CHECK_PERIODIC_INTERVAL
    }
}

/// Dispatches a single on-demand background update check from the unified maintenance scheduler
/// without keeping a dedicated sleeping thread alive between 6-hour intervals.
pub(super) fn trigger_periodic_update_check_once<F>(
    platform: Arc<PlatformBundle>,
    config: Arc<ArcSwap<AppConfig>>,
    status_arc: Arc<UpdateWork>,
    ui_tx: Sender<UiEvent>,
    ui_wakeup: UiWakeupSlot,
    on_done: F,
) -> bool
where
    F: FnOnce(bool) + Send + 'static,
{
    let cfg = config.load();
    let (enabled, channel, ignored_version) = (
        cfg.local.background_auto_update,
        cfg.local.update_channel,
        cfg.local.ignored_update_version.clone(),
    );

    if !enabled {
        on_done(false);
        return false;
    }
    let Ok(mut state) = status_arc.lock() else {
        on_done(false);
        return false;
    };
    if matches!(
        *state,
        UpdateState::Checking
            | UpdateState::Available(_)
            | UpdateState::Downloading(_)
            | UpdateState::ReadyToRestart { .. }
    ) {
        drop(state);
        on_done(false);
        return false;
    }
    *state = UpdateState::Checking;
    drop(state);
    let _ = ui_tx.send(UiEvent::UpdateStateChanged);
    trigger_ui_wakeup(&ui_wakeup);
    let on_done = Arc::new(Mutex::new(Some(on_done)));
    let on_done_err = Arc::clone(&on_done);
    let status_err = Arc::clone(&status_arc);
    let ui_tx_err = ui_tx.clone();
    let ui_wakeup_err = Arc::clone(&ui_wakeup);
    spawn_tracked_task(
        "clipboardx-periodic-update",
        move || {
            let Some(_lease) = status_arc.begin() else {
                if let Ok(mut callback) = on_done.lock()
                    && let Some(finish) = callback.take()
                {
                    finish(false);
                }
                return;
            };
            let (next, failed) = if status_arc
                .lock()
                .is_ok_and(|state| matches!(*state, UpdateState::Checking))
            {
                let client = GitHubUpdateClient::new(env!("CARGO_PKG_VERSION"));
                match client.check_latest(channel) {
                    Ok(Some(info)) => {
                        let version = info.version.trim().trim_start_matches(['v', 'V']);
                        let ignored = ignored_version.as_deref().is_some_and(|candidate| {
                            candidate
                                .trim()
                                .trim_start_matches(['v', 'V'])
                                .eq_ignore_ascii_case(version)
                        });
                        if ignored {
                            (UpdateState::UpToDate, false)
                        } else {
                            (UpdateState::Available(info), false)
                        }
                    }
                    Ok(None) => (UpdateState::UpToDate, false),
                    Err(err) => {
                        tracing::debug!(error = %err, "background update check skipped");
                        (UpdateState::Error(err.to_string()), true)
                    }
                }
            } else {
                (UpdateState::Idle, false)
            };
            if let Ok(mut state) = status_arc.lock()
                && matches!(*state, UpdateState::Checking)
            {
                *state = next;
                drop(state);
                let _ = ui_tx.send(UiEvent::UpdateStateChanged);
                trigger_ui_wakeup(&ui_wakeup);
            }
            platform.system.trim_allocator_caches();
            if let Ok(mut cb) = on_done.lock()
                && let Some(finish) = cb.take()
            {
                finish(failed);
            }
        },
        move |err| {
            tracing::warn!(
                error = %err,
                "periodic background update check task spawn failed; scheduling retry"
            );
            if let Ok(mut s) = status_err.lock()
                && matches!(*s, UpdateState::Checking)
            {
                *s = UpdateState::Idle;
                drop(s);
                let _ = ui_tx_err.send(UiEvent::UpdateStateChanged);
                trigger_ui_wakeup(&ui_wakeup_err);
            }
            if let Ok(mut cb) = on_done_err.lock()
                && let Some(finish) = cb.take()
            {
                finish(true);
            }
        },
    )
}

pub(super) fn spawn_manual_update_check(
    channel: UpdateChannel,
    status_arc: Arc<UpdateWork>,
    ui_tx: Sender<UiEvent>,
    ui_wakeup: UiWakeupSlot,
) {
    spawn_manual_update_check_with(channel, status_arc, ui_tx, ui_wakeup, |task| {
        spawn_named_worker("clipboardx-update-check", task)
    });
}

fn spawn_manual_update_check_with<F>(
    channel: UpdateChannel,
    status_arc: Arc<UpdateWork>,
    ui_tx: Sender<UiEvent>,
    ui_wakeup: UiWakeupSlot,
    spawn_worker: F,
) where
    F: FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
{
    let status_on_err = Arc::clone(&status_arc);
    let ui_tx_on_err = ui_tx.clone();
    let ui_wakeup_on_err = Arc::clone(&ui_wakeup);
    let _ = spawn_tracked_task_with(
        "clipboardx-update-check",
        move || {
            let Some(_lease) = status_arc.begin() else {
                return;
            };
            if !status_arc
                .lock()
                .is_ok_and(|state| matches!(*state, UpdateState::Checking))
            {
                return;
            }
            let client = GitHubUpdateClient::new(env!("CARGO_PKG_VERSION"));
            let next = match client.check_latest(channel) {
                Ok(Some(info)) => UpdateState::Available(info),
                Ok(None) => UpdateState::UpToDate,
                Err(err) => UpdateState::Error(err.to_string()),
            };
            if let Ok(mut state) = status_arc.lock()
                && matches!(*state, UpdateState::Checking)
            {
                *state = next;
                drop(state);
                let _ = ui_tx.send(UiEvent::UpdateStateChanged);
                trigger_ui_wakeup(&ui_wakeup);
            }
        },
        spawn_worker,
        move |err| {
            if let Ok(mut state) = status_on_err.lock()
                && matches!(*state, UpdateState::Checking)
            {
                *state = UpdateState::Error(format!("failed to start update check worker: {err}"));
                drop(state);
                let _ = ui_tx_on_err.send(UiEvent::UpdateStateChanged);
                trigger_ui_wakeup(&ui_wakeup_on_err);
            }
        },
    );
}

pub(super) fn close_update_work(work: &UpdateWork) {
    let previous = {
        let mut tasks = work.tasks.lock().unwrap_or_else(|err| err.into_inner());
        tasks.closed = true;
        let mut state = work.state.lock().unwrap_or_else(|err| err.into_inner());
        std::mem::replace(&mut *state, UpdateState::Idle)
    };
    drop(previous);
}

pub(super) fn cancel_update_work(work: &UpdateWork) {
    close_update_work(work);
    let tasks = work.tasks.lock().unwrap_or_else(|err| err.into_inner());
    let _drained = work
        .drained
        .wait_while(tasks, |tasks| tasks.active != 0)
        .unwrap_or_else(|err| err.into_inner());
}

pub(super) fn spawn_update_download(
    info: UpdateReleaseInfo,
    staging_dir: PathBuf,
    status_arc: Arc<UpdateWork>,
    ui_tx: Sender<UiEvent>,
    ui_wakeup: UiWakeupSlot,
) {
    spawn_update_download_with(info, staging_dir, status_arc, ui_tx, ui_wakeup, |task| {
        spawn_named_worker("clipboardx-update-download", task)
    });
}

fn spawn_update_download_with<F>(
    info: UpdateReleaseInfo,
    staging_dir: PathBuf,
    status_arc: Arc<UpdateWork>,
    ui_tx: Sender<UiEvent>,
    ui_wakeup: UiWakeupSlot,
    spawn_worker: F,
) where
    F: FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
{
    let status_on_err = Arc::clone(&status_arc);
    let expected_on_err = info.clone();
    let ui_tx_on_err = ui_tx.clone();
    let ui_wakeup_on_err = Arc::clone(&ui_wakeup);
    let _ = spawn_tracked_task_with(
        "clipboardx-update-download",
        move || {
            let Some(_lease) = status_arc.begin() else {
                return;
            };
            let active = || {
                status_arc.lock().is_ok_and(|state| {
                matches!(&*state, UpdateState::Downloading(current) if current == &info)
            })
            };
            if !active() {
                return;
            }
            let client = GitHubUpdateClient::new(env!("CARGO_PKG_VERSION"));
            let staged = std::env::current_exe()
                .map_err(|err| cbx_domain::UpdaterError::install(err.to_string()))
                .and_then(|current_exe| {
                    download_and_verify_release_cancellable(
                        &info,
                        &staging_dir,
                        client.public_key_hex(),
                        client.platform_key(),
                        &current_exe,
                        |_, _| {},
                        active,
                    )
                });
            if let Ok(mut state) = status_arc.lock()
                && matches!(&*state, UpdateState::Downloading(current) if current == &info)
            {
                *state = match staged {
                    Ok(staged) => UpdateState::ReadyToRestart {
                        info,
                        staged: Box::new(staged),
                    },
                    Err(err) => UpdateState::Error(err.to_string()),
                };
                drop(state);
                let _ = ui_tx.send(UiEvent::UpdateStateChanged);
                trigger_ui_wakeup(&ui_wakeup);
            }
        },
        spawn_worker,
        move |err| {
            if let Ok(mut state) = status_on_err.lock()
                && matches!(&*state, UpdateState::Downloading(current) if current == &expected_on_err)
            {
                *state =
                    UpdateState::Error(format!("failed to start update download worker: {err}"));
                drop(state);
                let _ = ui_tx_on_err.send(UiEvent::UpdateStateChanged);
                trigger_ui_wakeup(&ui_wakeup_on_err);
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::UPDATE_CHECK_STARTUP_DELAY;

    #[test]
    fn periodic_update_check_delay_policy_retries_startup_failure_then_runs_every_six_hours() {
        assert_eq!(UPDATE_CHECK_STARTUP_DELAY, Duration::from_secs(15));
        assert_eq!(
            next_periodic_update_delay(true, true),
            Duration::from_secs(180)
        );
        assert_eq!(
            next_periodic_update_delay(true, false),
            Duration::from_secs(6 * 60 * 60)
        );
        assert_eq!(
            next_periodic_update_delay(false, true),
            Duration::from_secs(6 * 60 * 60)
        );
        assert_eq!(
            next_periodic_update_delay(false, false),
            Duration::from_secs(6 * 60 * 60)
        );
    }

    #[test]
    fn update_status_helpers_reflect_actionable_release_states() {
        assert_eq!(UpdateState::Idle.release_info(), None);
        assert!(!UpdateState::Idle.has_actionable_update());
        assert!(!UpdateState::Checking.has_actionable_update());
        assert!(!UpdateState::UpToDate.has_actionable_update());
        assert!(!UpdateState::Error("net".into()).has_actionable_update());

        let sample = UpdateReleaseInfo {
            version: "0.8.0".into(),
            published_at: "2026-12-08".into(),
            release_url: "https://example.com/releases/v0.8.0".into(),
            notes: "notes".into(),
            download_url: "https://example.com/a.zip".into(),
            sha256_hex: "00".repeat(32),
            signature_hex: "11".repeat(64),
        };
        let avail = UpdateState::Available(sample);
        assert!(avail.has_actionable_update());
        assert_eq!(
            avail.release_info().map(|i| i.version.as_str()),
            Some("0.8.0")
        );
    }

    #[test]
    fn counterexample_stale_lower_version_pending_cache_is_rejected_and_removed() {
        let dir = std::env::temp_dir().join(format!(
            "cbx_pending_update_downgrade_{}_{}",
            std::process::id(),
            current_epoch_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(std::fs::create_dir_all(&dir).is_ok());

        let stale_b = UpdateReleaseInfo {
            version: "0.8.21".into(),
            published_at: "2026-12-20".into(),
            release_url: "https://example.com/releases/v0.8.21".into(),
            notes: "stale".into(),
            download_url: "https://example.com/v0.8.21.zip".into(),
            sha256_hex: "00".repeat(32),
            signature_hex: "11".repeat(64),
        };
        save_or_clear_pending_update(&dir, Some(&stale_b));
        assert!(dir.join(PENDING_UPDATE_CACHE_FILE).is_file());

        // User externally upgraded to 0.9.0; cached 0.8.21 must be rejected and purged.
        assert_eq!(load_fresh_pending_update(&dir, "0.9.0", None), None);
        assert!(
            !dir.join(PENDING_UPDATE_CACHE_FILE).exists(),
            "stale lower-version pending cache must be removed from disk"
        );

        // Equal version is also rejected and purged.
        save_or_clear_pending_update(&dir, Some(&stale_b));
        assert_eq!(load_fresh_pending_update(&dir, "0.8.21", None), None);
        assert!(!dir.join(PENDING_UPDATE_CACHE_FILE).exists());

        // Control: strictly newer version 0.9.1 is surfaced when current is 0.9.0.
        let newer = UpdateReleaseInfo {
            version: "0.9.1".into(),
            ..stale_b
        };
        save_or_clear_pending_update(&dir, Some(&newer));
        assert_eq!(
            load_fresh_pending_update(&dir, "0.9.0", None).map(|r| r.version),
            Some("0.9.1".to_owned())
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn property_pending_update_cache_only_accepts_strictly_newer_semver() {
        let dir = std::env::temp_dir().join(format!(
            "cbx_pending_update_prop_{}_{}",
            std::process::id(),
            current_epoch_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(std::fs::create_dir_all(&dir).is_ok());

        for (current, cached, expected_some) in [
            ("0.8.21", "0.8.20", false),
            ("0.8.21", "0.8.21", false),
            ("0.8.21", "0.8.22-rc.1", true),
            ("0.8.22", "0.8.22-rc.1", false),
            ("1.0.0", "0.99.99", false),
            ("0.8.21", "1.0.0", true),
        ] {
            let info = UpdateReleaseInfo {
                version: cached.into(),
                published_at: "2026-12-20".into(),
                release_url: "https://example.com".into(),
                notes: String::new(),
                download_url: "https://example.com/a.zip".into(),
                sha256_hex: "00".repeat(32),
                signature_hex: "11".repeat(64),
            };
            save_or_clear_pending_update(&dir, Some(&info));
            let loaded = load_fresh_pending_update(&dir, current, None);
            assert_eq!(
                loaded.is_some(),
                expected_some,
                "current={current} cached={cached}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn counterexample_manual_update_check_spawn_failure_exits_checking_state() {
        let status_arc = Arc::new(UpdateWork::new(UpdateState::Checking));
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let ui_wakeup: UiWakeupSlot = Arc::new(Mutex::new(None));

        spawn_manual_update_check_with(
            UpdateChannel::Stable,
            Arc::clone(&status_arc),
            ui_tx,
            ui_wakeup,
            |_task| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "EAGAIN",
                ))
            },
        );

        let after = status_arc.lock().ok().map(|s| s.clone());
        assert!(
            matches!(after, Some(UpdateState::Error(ref msg)) if msg.contains("EAGAIN")),
            "manual update check spawn failure must exit Checking state, got: {after:?}"
        );
        assert!(matches!(ui_rx.try_recv(), Ok(UiEvent::UpdateStateChanged)));
    }

    #[test]
    fn cancelled_queued_download_never_publishes_or_creates_staging() {
        let info = UpdateReleaseInfo {
            version: "9.0.0".to_owned(),
            published_at: String::new(),
            release_url: String::new(),
            notes: String::new(),
            download_url: "file:///non-network-test-fixture".to_owned(),
            sha256_hex: String::new(),
            signature_hex: String::new(),
        };
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let ui_wakeup: UiWakeupSlot = Arc::new(Mutex::new(None));
        let status = Arc::new(UpdateWork::new(UpdateState::Downloading(info.clone())));
        let staging = std::env::temp_dir().join(format!(
            "cbx-v02-cancelled-update-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos()),
        ));
        let mut queued = None;
        spawn_update_download_with(
            info,
            staging.clone(),
            Arc::clone(&status),
            ui_tx,
            ui_wakeup,
            |task| {
                queued = Some(task);
                Ok(())
            },
        );
        cancel_update_work(&status);
        queued.expect("queued update task")();
        assert!(status.lock().is_err());
        assert!(status.begin().is_none());
        assert!(ui_rx.try_recv().is_err());
        assert!(!staging.exists());
    }

    #[test]
    fn shutdown_waits_for_active_update_cleanup_and_permanently_refuses_work() {
        let work = Arc::new(UpdateWork::new(UpdateState::Checking));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let staging = std::env::temp_dir().join(format!(
            "cbx-v02-update-drain-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos()),
        ));
        let stage = staging.clone();
        let worker = Arc::clone(&work);
        let running = std::thread::spawn(move || {
            let _lease = worker.begin().expect("active operation");
            std::fs::write(&stage, b"synthetic partial stage").expect("stage fixture");
            started_tx.send(()).expect("worker running");
            release_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("release worker");
            assert!(worker.lock().is_err(), "late publication must be rejected");
            std::fs::remove_file(stage).expect("stage cleanup");
        });
        started_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("active operation started");
        close_update_work(&work);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let shutdown_work = Arc::clone(&work);
        let shutdown = std::thread::spawn(move || {
            cancel_update_work(&shutdown_work);
            done_tx.send(()).expect("shutdown completed");
        });
        assert!(
            work.begin().is_none(),
            "new work must not reopen after shutdown"
        );
        assert!(
            work.lock().is_err(),
            "even a new request cannot restore Checking"
        );
        assert!(staging.exists());
        assert!(done_rx.recv_timeout(Duration::from_millis(50)).is_err());
        release_tx.send(()).expect("allow cancellation cleanup");
        done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("shutdown must drain");
        running.join().expect("worker reaped");
        shutdown.join().expect("shutdown waiter reaped");
        assert!(!staging.exists());
    }

    #[test]
    fn counterexample_update_download_spawn_failure_exits_downloading_state() {
        let info = UpdateReleaseInfo {
            version: "0.9.9".into(),
            published_at: "2026-12-21".into(),
            release_url: "https://example.com/releases/v0.9.9".into(),
            notes: String::new(),
            download_url: "https://example.com/v0.9.9.zip".into(),
            sha256_hex: "00".repeat(32),
            signature_hex: "11".repeat(64),
        };
        let status_arc = Arc::new(UpdateWork::new(UpdateState::Downloading(info.clone())));
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let ui_wakeup: UiWakeupSlot = Arc::new(Mutex::new(None));

        spawn_update_download_with(
            info,
            std::env::temp_dir(),
            Arc::clone(&status_arc),
            ui_tx,
            ui_wakeup,
            |_task| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "EAGAIN",
                ))
            },
        );

        let after = status_arc.lock().ok().map(|s| s.clone());
        assert!(
            matches!(after, Some(UpdateState::Error(ref msg)) if msg.contains("EAGAIN")),
            "update download spawn failure must exit Downloading state, got: {after:?}"
        );
        assert!(matches!(ui_rx.try_recv(), Ok(UiEvent::UpdateStateChanged)));
    }
}
