//! Event-driven background maintenance worker for single-process desktop hosts.
//!
//! Replaces fixed 280ms polling (`12,857` wakeups/hour) with a channel-backed minimum-deadline
//! wait across single-instance wakeup fallback, confidential clipboard scrubbing, vault idle
//! expiration, active OTP expiry, and periodic retention/WAL/cache sweeps.

use cbx_ipc::host::UiEvent;
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use cbx_domain::{AppConfig, SingleInstanceWakeup};
use cbx_engine::CoreEngineActor;
use cbx_platform::{FileWakeupInbox, PlatformBundle};

use crate::host::UPDATE_CHECK_STARTUP_DELAY;
use crate::host::background_workers::prune_transient_disk_caches;
use crate::host::confidential_scrubber::ConfidentialClipboardScrubber;
use crate::host::retention::{RetentionPruneReason, RetentionPruneTracker};
use crate::runtime::update_worker::{
    UpdateWork, next_periodic_update_delay, trigger_periodic_update_check_once,
};
use crate::runtime::worker_supervisor::{ActorWeakSender, SelfHealingActor};
use crate::runtime::{PendingToastSlot, UiWakeupSlot, push_toast_to_slot, trigger_ui_wakeup};

const WAKEUP_SIGNAL_FALLBACK_POLL: Duration = Duration::from_millis(280);
const VAULT_TIMEOUT_SWEEP_INTERVAL: Duration = Duration::from_secs(2);
const OTP_SWEEP_INTERVAL: Duration = Duration::from_secs(5);
const MIN_EVENT_WAIT: Duration = Duration::from_millis(10);

/// Coalesced wakeup signal prompting the maintenance loop to recompute its earliest deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintenanceSignal {
    ClipboardWritten,
    ScrubberArmed,
    ConfigChanged,
    PeriodicUpdateFinished { failed: bool },
}

/// Snapshot of active timer deadlines passed into [`compute_maintenance_wait`].
#[derive(Debug, Clone, Copy)]
pub struct MaintenanceWaitInputs {
    pub poll_file_inbox: bool,
    pub next_retention_in: Duration,
    pub next_scrubber_in: Option<Duration>,
    pub next_vault_sweep_in: Option<Duration>,
    pub next_otp_sweep_in: Option<Duration>,
    pub next_update_check_in: Option<Duration>,
}

/// Computes the shortest safe sleep interval before the next maintenance action becomes due.
pub fn compute_maintenance_wait(inputs: MaintenanceWaitInputs) -> Duration {
    let mut wait = inputs.next_retention_in;
    if inputs.poll_file_inbox {
        wait = wait.min(WAKEUP_SIGNAL_FALLBACK_POLL);
    }
    if let Some(d) = inputs.next_scrubber_in {
        wait = wait.min(d);
    }
    if let Some(d) = inputs.next_vault_sweep_in {
        wait = wait.min(d);
    }
    if let Some(d) = inputs.next_otp_sweep_in {
        wait = wait.min(d);
    }
    if let Some(d) = inputs.next_update_check_in {
        wait = wait.min(d);
    }
    wait.max(MIN_EVENT_WAIT)
}

pub struct MaintenanceDeps {
    pub platform: Arc<PlatformBundle>,
    pub engine: CoreEngineActor,
    pub config: Arc<ArcSwap<AppConfig>>,
    pub confidential_scrubber: ConfidentialClipboardScrubber,
    pub pending_toast: PendingToastSlot,
    pub clipboard_only: bool,
    pub update_status: Arc<UpdateWork>,
    pub data_dir: PathBuf,
    pub file_inbox: Option<std::sync::Weak<FileWakeupInbox>>,
    pub writes_since_prune: Arc<AtomicUsize>,
    pub ui_tx: Sender<UiEvent>,
    pub ui_wakeup: UiWakeupSlot,
    pub self_notify: ActorWeakSender<MaintenanceSignal>,
}

impl Clone for MaintenanceDeps {
    fn clone(&self) -> Self {
        Self {
            platform: Arc::clone(&self.platform),
            engine: self.engine.clone(),
            config: Arc::clone(&self.config),
            confidential_scrubber: self.confidential_scrubber.clone(),
            pending_toast: Arc::clone(&self.pending_toast),
            clipboard_only: self.clipboard_only,
            update_status: Arc::clone(&self.update_status),
            data_dir: self.data_dir.clone(),
            file_inbox: self.file_inbox.clone(),
            writes_since_prune: Arc::clone(&self.writes_since_prune),
            ui_tx: self.ui_tx.clone(),
            ui_wakeup: Arc::clone(&self.ui_wakeup),
            self_notify: self.self_notify.clone(),
        }
    }
}

const MAINTENANCE_WORKER_NAME: &str = "clipboardx-maintenance";

/// Self-healing supervisor handle for the single-process background maintenance worker.
///
/// Backed by [`SelfHealingActor`] so transient startup `EAGAIN` recovers either via the next
/// maintenance signal or via idle UI health polling, while [`Self::ensure_running`] enforces
/// fail-closed preconditions before confidential clipboard writes.
#[derive(Clone, Default)]
pub struct MaintenanceWorkerHandle {
    actor: SelfHealingActor<MaintenanceSignal, MaintenanceDeps>,
}

impl MaintenanceWorkerHandle {
    pub fn new_unattached() -> Self {
        Self {
            actor: SelfHealingActor::new_unattached(),
        }
    }

    pub fn attach_and_start(&self, mut deps: MaintenanceDeps) {
        deps.self_notify = self.actor.weak_sender();
        self.actor.attach_and_start(
            MAINTENANCE_WORKER_NAME,
            deps,
            run_maintenance_loop,
            |_deps, err| {
                tracing::warn!(error = %err, "failed to spawn background maintenance worker thread");
            },
        );
    }

    pub(super) fn close(&self) {
        self.actor.close();
    }

    pub(super) fn wait_until_stopped(&self) {
        self.actor.wait_until_stopped();
    }

    #[cfg(test)]
    fn attach_and_start_with<F>(&self, mut deps: MaintenanceDeps, spawn_worker: F)
    where
        F: FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    {
        deps.self_notify = self.actor.weak_sender();
        self.actor
            .attach_and_start_with(deps, run_maintenance_loop, spawn_worker, |_deps, err| {
                tracing::warn!(error = %err, "failed to spawn background maintenance worker thread");
            });
    }

    /// Ensures the maintenance worker thread is running before arming security-critical timers
    /// such as the 30-second confidential clipboard scrubber, respawning on demand if needed.
    pub fn ensure_running(&self) -> Result<(), std::io::Error> {
        self.actor
            .ensure_running(MAINTENANCE_WORKER_NAME, run_maintenance_loop)
    }

    #[cfg(test)]
    pub fn ensure_running_with<F>(&self, spawn_worker: F) -> Result<(), std::io::Error>
    where
        F: FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    {
        self.actor
            .ensure_running_with(run_maintenance_loop, spawn_worker)
    }

    pub fn send(&self, signal: MaintenanceSignal) -> bool {
        self.actor.send(
            MAINTENANCE_WORKER_NAME,
            signal,
            run_maintenance_loop,
            |_deps, err| {
                tracing::warn!(
                    error = %err,
                    ?signal,
                    "failed to respawn background maintenance worker thread"
                );
            },
        )
    }

    pub fn needs_respawn(&self) -> bool {
        self.actor.needs_respawn()
    }

    /// Respawns the maintenance thread during idle UI heartbeats if a prior spawn failed.
    pub fn poll_health(&self) -> bool {
        self.actor
            .poll_health(MAINTENANCE_WORKER_NAME, run_maintenance_loop)
    }
}

struct MaintenanceLoopState {
    retention_tracker: RetentionPruneTracker,
    otp_sweep_armed: bool,
    next_update_check_at: Option<Instant>,
    update_first_attempt: bool,
    update_check_in_flight: bool,
}

struct ClipboardCleanupOnExit<'a> {
    scrubber: &'a ConfidentialClipboardScrubber,
    platform: &'a PlatformBundle,
    pending_toast: &'a PendingToastSlot,
    ui_tx: &'a Sender<UiEvent>,
    ui_wakeup: &'a UiWakeupSlot,
}

impl ClipboardCleanupOnExit<'_> {
    fn report(&self, outcome: Result<bool, cbx_domain::PlatformError>) {
        if let Err(err) = outcome {
            push_toast_to_slot(
                self.pending_toast,
                self.ui_tx,
                self.ui_wakeup,
                err.to_string(),
            );
        }
    }
}

impl Drop for ClipboardCleanupOnExit<'_> {
    fn drop(&mut self) {
        self.report(self.scrubber.revoke(self.platform));
    }
}

fn run_maintenance_loop(deps: MaintenanceDeps, wake_rx: Receiver<MaintenanceSignal>) {
    let MaintenanceDeps {
        platform,
        engine,
        config,
        confidential_scrubber,
        pending_toast,
        clipboard_only,
        update_status,
        data_dir,
        file_inbox,
        writes_since_prune,
        ui_tx,
        ui_wakeup,
        self_notify,
    } = deps;
    let clipboard_cleanup = ClipboardCleanupOnExit {
        scrubber: &confidential_scrubber,
        platform: &platform,
        pending_toast: &pending_toast,
        ui_tx: &ui_tx,
        ui_wakeup: &ui_wakeup,
    };
    if clipboard_only {
        loop {
            clipboard_cleanup.report(confidential_scrubber.poll_and_scrub_due(&platform, || {
                let (dataset, vault, _) = engine.snapshot_handle().live_epochs();
                (dataset, vault)
            }));
            let wake = match confidential_scrubber.time_until_due(Instant::now()) {
                Some(wait) => wake_rx.recv_timeout(wait).map(|_| ()),
                None => wake_rx
                    .recv()
                    .map(|_| ())
                    .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            };
            if wake == Err(mpsc::RecvTimeoutError::Disconnected) {
                return;
            }
        }
    }
    let start = Instant::now();
    let mut last_vault_sweep = start
        .checked_sub(VAULT_TIMEOUT_SWEEP_INTERVAL)
        .unwrap_or(start);
    let mut last_otp_sweep = start.checked_sub(OTP_SWEEP_INTERVAL).unwrap_or(start);
    let mut state = MaintenanceLoopState {
        retention_tracker: RetentionPruneTracker::new(start),
        otp_sweep_armed: config.load().portable.auto_expire_otp_seconds > 0
            && engine.has_active_otp_items().unwrap_or(true),
        next_update_check_at: Some(start + UPDATE_CHECK_STARTUP_DELAY),
        update_first_attempt: true,
        update_check_in_flight: false,
    };

    loop {
        let now_wait = Instant::now();
        let cfg_snap = config.load();
        let max_items_enabled = cfg_snap.portable.retention.has_item_limit();
        let vault_unlocked = engine.snapshot_handle().load().vault_unlocked;
        let otp_enabled = cfg_snap.portable.auto_expire_otp_seconds > 0;

        let next_vault_sweep_in = vault_unlocked.then(|| {
            VAULT_TIMEOUT_SWEEP_INTERVAL
                .saturating_sub(now_wait.saturating_duration_since(last_vault_sweep))
        });
        let next_otp_sweep_in = (otp_enabled && state.otp_sweep_armed).then(|| {
            OTP_SWEEP_INTERVAL.saturating_sub(now_wait.saturating_duration_since(last_otp_sweep))
        });
        let next_update_check_in = (!state.update_check_in_flight)
            .then_some(state.next_update_check_at)
            .flatten()
            .map(|at| at.saturating_duration_since(now_wait));
        let wait = compute_maintenance_wait(MaintenanceWaitInputs {
            poll_file_inbox: file_inbox.is_some(),
            next_retention_in: state
                .retention_tracker
                .next_due_in(now_wait, max_items_enabled),
            next_scrubber_in: confidential_scrubber.time_until_due(now_wait),
            next_vault_sweep_in,
            next_otp_sweep_in,
            next_update_check_in,
        });

        match wake_rx.recv_timeout(wait) {
            Ok(sig) => {
                apply_signal(sig, &engine, &config, &mut state);
                while let Ok(extra) = wake_rx.try_recv() {
                    apply_signal(extra, &engine, &config, &mut state);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        let now = Instant::now();
        if let Some(inbox) = file_inbox.as_ref().and_then(std::sync::Weak::upgrade)
            && let Some(signal) = inbox.poll()
        {
            let ev = match signal {
                SingleInstanceWakeup::Toggle => UiEvent::TogglePanelFromCli,
                SingleInstanceWakeup::Wake => UiEvent::ActivateExistingInstance,
                SingleInstanceWakeup::PasteSlot(slot) => UiEvent::QuickPasteSlotFromCli(slot),
            };
            let _ = ui_tx.send(ev);
            trigger_ui_wakeup(&ui_wakeup);
        }

        if engine.snapshot_handle().load().vault_unlocked
            && now.saturating_duration_since(last_vault_sweep) >= VAULT_TIMEOUT_SWEEP_INTERVAL
        {
            last_vault_sweep = now;
            if let Ok(true) = engine.expire_vault_if_timed_out() {
                let _ = ui_tx.send(UiEvent::HistoryUpdated);
                trigger_ui_wakeup(&ui_wakeup);
            }
        }
        clipboard_cleanup.report(confidential_scrubber.poll_and_scrub_due(&platform, || {
            let (dataset, vault, _) = engine.snapshot_handle().live_epochs();
            (dataset, vault)
        }));

        let newly_written = writes_since_prune.swap(0, Ordering::AcqRel);
        let cfg_now = config.load();
        let otp_ttl = cfg_now.portable.auto_expire_otp_seconds;
        if newly_written > 0 {
            state.retention_tracker.record_writes(newly_written);
            if otp_ttl > 0 {
                state.otp_sweep_armed = engine.has_active_otp_items().unwrap_or(true);
            }
        }

        if otp_ttl > 0
            && state.otp_sweep_armed
            && now.saturating_duration_since(last_otp_sweep) >= OTP_SWEEP_INTERVAL
        {
            last_otp_sweep = now;
            if let Ok(burned) = engine.purge_expired_otp()
                && burned > 0
            {
                let _ = ui_tx.send(UiEvent::HistoryUpdated);
                trigger_ui_wakeup(&ui_wakeup);
            }
            state.otp_sweep_armed = engine.has_active_otp_items().unwrap_or(true);
        }

        let max_items_now = cfg_now.portable.retention.has_item_limit();
        if let Some(reason) = state.retention_tracker.due_reason(now, max_items_now) {
            match engine.prune_retention() {
                Ok(pruned) => {
                    state.retention_tracker.mark_completed(now, reason);
                    if pruned > 0 {
                        let _ = ui_tx.send(UiEvent::HistoryUpdated);
                        trigger_ui_wakeup(&ui_wakeup);
                    }
                    if reason == RetentionPruneReason::PeriodicMaintenance {
                        let _ = prune_transient_disk_caches(&data_dir, &data_dir.join("updates"));
                        engine.checkpoint_wal_passive();
                        platform.system.trim_allocator_caches();
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        ?reason,
                        "background retention prune failed; scheduling retry"
                    );
                    state.retention_tracker.mark_failed(now);
                }
            }
        }

        if !state.update_check_in_flight
            && let Some(due_at) = state.next_update_check_at
            && now >= due_at
        {
            state.update_check_in_flight = true;
            state.next_update_check_at = None;
            let notify = self_notify.clone();
            let spawned = trigger_periodic_update_check_once(
                Arc::clone(&platform),
                Arc::clone(&config),
                Arc::clone(&update_status),
                ui_tx.clone(),
                Arc::clone(&ui_wakeup),
                move |failed| {
                    let _ = notify.try_send(MaintenanceSignal::PeriodicUpdateFinished { failed });
                },
            );
            if !spawned {
                // `on_done` already fires for skipped checks and spawn failures alike; clear
                // `in_flight` only if the signal channel was full and never queued a completion.
                state.update_check_in_flight = false;
                if state.next_update_check_at.is_none() {
                    state.next_update_check_at =
                        Some(now + next_periodic_update_delay(state.update_first_attempt, true));
                }
            }
        }
    }
}

fn apply_signal(
    sig: MaintenanceSignal,
    engine: &CoreEngineActor,
    config: &Arc<ArcSwap<AppConfig>>,
    state: &mut MaintenanceLoopState,
) {
    match sig {
        MaintenanceSignal::ClipboardWritten => {
            if config.load().portable.auto_expire_otp_seconds > 0 {
                state.otp_sweep_armed = engine.has_active_otp_items().unwrap_or(true);
            }
        }
        MaintenanceSignal::ConfigChanged => {
            state.retention_tracker.force_startup_or_config_sweep();
            state.otp_sweep_armed = config.load().portable.auto_expire_otp_seconds > 0
                && engine.has_active_otp_items().unwrap_or(true);
            if config.load().local.background_auto_update && !state.update_check_in_flight {
                // A config change that turns background updates on must not wait out the
                // previous multi-hour delay; make the next check eligible immediately.
                state.next_update_check_at = Some(Instant::now());
            }
        }
        MaintenanceSignal::ScrubberArmed => {}
        MaintenanceSignal::PeriodicUpdateFinished { failed } => {
            state.update_check_in_flight = false;
            state.next_update_check_at = Some(
                Instant::now() + next_periodic_update_delay(state.update_first_attempt, failed),
            );
            state.update_first_attempt = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::UpdateState;
    use super::*;

    #[test]
    fn compute_maintenance_wait_sleeps_full_retention_interval_when_idle_with_native_wakeup() {
        let wait = compute_maintenance_wait(MaintenanceWaitInputs {
            poll_file_inbox: false,
            next_retention_in: Duration::from_secs(60),
            next_scrubber_in: None,
            next_vault_sweep_in: None,
            next_otp_sweep_in: None,
            next_update_check_in: None,
        });
        assert_eq!(wait, Duration::from_secs(60));
    }

    #[test]
    fn compute_maintenance_wait_picks_earliest_active_deadline_and_caps_fallback_poll() {
        let fallback = compute_maintenance_wait(MaintenanceWaitInputs {
            poll_file_inbox: true,
            next_retention_in: Duration::from_secs(60),
            next_scrubber_in: Some(Duration::from_secs(10)),
            next_vault_sweep_in: None,
            next_otp_sweep_in: None,
            next_update_check_in: Some(Duration::from_secs(45)),
        });
        assert_eq!(fallback, WAKEUP_SIGNAL_FALLBACK_POLL);

        let scrubber = compute_maintenance_wait(MaintenanceWaitInputs {
            poll_file_inbox: false,
            next_retention_in: Duration::from_secs(60),
            next_scrubber_in: Some(Duration::from_secs(3)),
            next_vault_sweep_in: Some(Duration::from_secs(2)),
            next_otp_sweep_in: Some(Duration::from_secs(5)),
            next_update_check_in: Some(Duration::from_secs(30)),
        });
        assert_eq!(scrubber, Duration::from_secs(2));

        let update_due = compute_maintenance_wait(MaintenanceWaitInputs {
            poll_file_inbox: false,
            next_retention_in: Duration::from_secs(60),
            next_scrubber_in: None,
            next_vault_sweep_in: None,
            next_otp_sweep_in: None,
            next_update_check_in: Some(Duration::from_secs(15)),
        });
        assert_eq!(update_due, Duration::from_secs(15));
    }

    #[test]
    fn counterexample_maintenance_handle_respawns_on_scrubber_armed_after_initial_spawn_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = crate::test_support::acquire_headless_ui_test_lock();
        let dir = crate::test_support::IsolatedTestDir::new("maint_respawn_scrubber");
        let rt = crate::runtime::AppRuntime::new_for_headless_ui_test(dir.path())?;
        let inbox = Arc::new(FileWakeupInbox::open(&rt.paths.data_dir)?);
        let scrubber = ConfidentialClipboardScrubber::new();
        let (ui_tx, ui_rx) = mpsc::channel();
        let deps = MaintenanceDeps {
            platform: Arc::clone(&rt.platform),
            engine: rt.engine.clone(),
            config: Arc::clone(&rt.config),
            confidential_scrubber: scrubber.clone(),
            pending_toast: Arc::new(Mutex::new(None)),
            clipboard_only: false,
            update_status: Arc::new(UpdateWork::new(UpdateState::Idle)),
            data_dir: rt.paths.data_dir.clone(),
            file_inbox: Some(Arc::downgrade(&inbox)),
            writes_since_prune: Arc::new(AtomicUsize::new(0)),
            ui_tx,
            ui_wakeup: Arc::clone(&rt.ui.ui_wakeup),
            self_notify: ActorWeakSender::default(),
        };

        let handle = MaintenanceWorkerHandle::new_unattached();
        // 1. Initial startup spawn fails with EAGAIN -> no live worker channel yet.
        handle.attach_and_start_with(deps, |_task| {
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "EAGAIN",
            ))
        });
        assert!(!handle.actor.is_running());
        assert!(handle.needs_respawn());

        cbx_platform::send_single_instance_wakeup(
            &rt.paths.data_dir,
            SingleInstanceWakeup::Toggle,
        )?;
        // 2. Subsequent ScrubberArmed signal self-heals and spawns the real maintenance thread.
        assert!(
            scrubber
                .write_and_arm(
                    (cbx_domain::DatasetEpoch(1), cbx_domain::VaultEpoch(1)),
                    || Ok(cbx_platform::ClipboardWriteReceipt {
                        sequence: 7,
                        owner: 1
                    }),
                    || Ok(()),
                    |_| Ok(false)
                )
                .is_ok()
        );
        assert!(handle.send(MaintenanceSignal::ScrubberArmed));
        assert!(handle.actor.is_running());
        assert!(!handle.needs_respawn());

        assert!(matches!(
            ui_rx.recv_timeout(Duration::from_secs(4))?,
            UiEvent::TogglePanelFromCli
        ));
        assert_eq!(inbox.poll(), None);
        drop(handle);
        rt.shutdown_gracefully();
        rt.engine.shutdown();
        Ok(())
    }

    #[test]
    fn counterexample_idle_poll_health_respawns_maintenance_and_clears_expired_items_without_signals()
     {
        let _guard = crate::test_support::acquire_headless_ui_test_lock();
        let dir = crate::test_support::IsolatedTestDir::new("maint_idle_poll_heal");
        let Ok(rt) = crate::runtime::AppRuntime::new_for_headless_ui_test(dir.path()) else {
            return;
        };
        // Seed an already-expired OTP clip (60s TTL, captured 120s ago).
        let mut cfg = (*rt.snapshot_config()).clone();
        cfg.portable.auto_expire_otp_seconds = 60;
        let _ = rt.engine.update_config(cfg.clone());
        rt.config.store(Arc::new(cfg));
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(1_700_000_000_000);
        let _ = rt.engine.ingest_event(cbx_domain::CapturedClipboardEvent {
            payload: cbx_domain::ClipboardPayload::Text {
                plain: "Your verification code is 492817".to_owned(),
            },
            native_formats: Vec::new(),
            source_app_name: Some("Mail".to_owned()),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: now_ms.saturating_sub(120_000),
        });

        let scrubber = ConfidentialClipboardScrubber::new();
        let (ui_tx, ui_rx) = mpsc::channel();
        let deps = MaintenanceDeps {
            platform: Arc::clone(&rt.platform),
            engine: rt.engine.clone(),
            config: Arc::clone(&rt.config),
            confidential_scrubber: scrubber,
            pending_toast: Arc::new(Mutex::new(None)),
            clipboard_only: false,
            update_status: Arc::new(UpdateWork::new(UpdateState::Idle)),
            data_dir: rt.paths.data_dir.clone(),
            file_inbox: None,
            writes_since_prune: Arc::new(AtomicUsize::new(0)),
            ui_tx,
            ui_wakeup: Arc::clone(&rt.ui.ui_wakeup),
            self_notify: ActorWeakSender::default(),
        };

        let handle = MaintenanceWorkerHandle::new_unattached();
        handle.attach_and_start_with(deps, |_task| {
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "EAGAIN",
            ))
        });
        assert!(handle.needs_respawn());
        assert!(!handle.actor.is_running());

        assert!(
            rt.engine.has_active_otp_items().unwrap_or(false),
            "OTP must still be present while maintenance thread is down"
        );

        // Idle UI heartbeat polls health with no external signal -> maintenance thread respawns
        // and immediately purges the expired OTP on its first wake cycle.
        assert!(handle.poll_health());
        assert!(!handle.needs_respawn());
        assert!(handle.actor.is_running());

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut purged = false;
        while Instant::now() < deadline {
            if !rt.engine.has_active_otp_items().unwrap_or(true) {
                purged = true;
                break;
            }
            let _ = ui_rx.recv_timeout(Duration::from_millis(50));
        }
        assert!(
            purged,
            "respawned maintenance worker must clear expired OTP on idle health poll without signals"
        );

        rt.shutdown_gracefully();
        rt.engine.shutdown();
    }

    #[test]
    fn counterexample_ensure_running_fails_closed_when_maintenance_spawn_keeps_failing() {
        let _guard = crate::test_support::acquire_headless_ui_test_lock();
        let dir = crate::test_support::IsolatedTestDir::new("maint_fail_closed");
        let Ok(rt) = crate::runtime::AppRuntime::new_for_headless_ui_test(dir.path()) else {
            return;
        };
        let scrubber = ConfidentialClipboardScrubber::new();
        let (ui_tx, _ui_rx) = mpsc::channel();
        let deps = MaintenanceDeps {
            platform: Arc::clone(&rt.platform),
            engine: rt.engine.clone(),
            config: Arc::clone(&rt.config),
            confidential_scrubber: scrubber,
            pending_toast: Arc::new(Mutex::new(None)),
            clipboard_only: false,
            update_status: Arc::new(UpdateWork::new(UpdateState::Idle)),
            data_dir: rt.paths.data_dir.clone(),
            file_inbox: None,
            writes_since_prune: Arc::new(AtomicUsize::new(0)),
            ui_tx,
            ui_wakeup: Arc::clone(&rt.ui.ui_wakeup),
            self_notify: ActorWeakSender::default(),
        };

        let handle = MaintenanceWorkerHandle::new_unattached();
        handle.attach_and_start_with(deps, |_task| {
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "EAGAIN",
            ))
        });

        // Persistent EAGAIN: ensure_running_with must return Err so confidential write aborts
        // before touching the OS clipboard.
        let blocked = handle.ensure_running_with(|_task| {
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "EAGAIN",
            ))
        });
        assert!(
            matches!(blocked, Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock),
            "persistent spawn failure must reject confidential write precondition"
        );
        assert!(!handle.actor.is_running());

        // Control: once thread creation recovers, ensure_running succeeds and arms the worker.
        assert!(handle.ensure_running().is_ok());
        assert!(handle.actor.is_running());

        rt.shutdown_gracefully();
        rt.engine.shutdown();
    }
}
