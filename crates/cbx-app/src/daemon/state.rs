//! Pure scheduling, idle-wait, and zeroizing vault DEK cache state machines owned by the
//! zero-GPU resident thin daemon.

use std::time::{Duration, Instant};

use cbx_model::{AppConfig, VaultUnlockPolicy};
use zeroize::Zeroizing;

pub(crate) const DAEMON_LOOP_POLL_INTERVAL: Duration = Duration::from_millis(60);
pub(crate) const DAEMON_MIN_IDLE_WAIT: Duration = Duration::from_millis(50);
pub(crate) const STARTUP_RETENTION_DELAY: Duration = Duration::from_secs(3);
pub(crate) const RETENTION_WRITE_BATCH_THRESHOLD: usize = 32;
pub(crate) const RETENTION_WRITE_MIN_INTERVAL: Duration = Duration::from_secs(2);
pub(crate) const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60);
pub(crate) const DAEMON_UPDATE_INITIAL_DELAY: Duration = Duration::from_secs(30);
pub(crate) const DAEMON_UPDATE_PERIODIC_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);
pub(crate) const DAEMON_UPDATE_RETRY_DELAY: Duration = Duration::from_secs(10 * 60);
pub(crate) const AUTO_SYNC_INITIAL_DELAY: Duration = Duration::from_secs(30);
pub(crate) const AUTO_SYNC_PERIODIC_INTERVAL: Duration = Duration::from_secs(5 * 60);
pub(crate) const AUTO_SYNC_RETRY_DELAY: Duration = Duration::from_secs(3 * 60);
pub(crate) const AUTO_SYNC_MUTATION_DEBOUNCE: Duration = Duration::from_secs(45);

/// Returns `true` only when no native event-driven single-instance wakeup socket is active and
/// the daemon must fall back to polling `data_dir/wakeup.signal`.
pub(crate) const fn should_poll_wakeup_signal_file(has_native_wakeup_listener: bool) -> bool {
    !has_native_wakeup_listener
}

/// Returns `true` when an unready UI worker launched with GPU affinity overrides should retry
/// once without those environment overrides.
pub(crate) const fn should_retry_without_gpu_affinity(
    worker_ready: bool,
    used_gpu_affinity_overrides: bool,
    gpu_affinity_disabled: bool,
) -> bool {
    !worker_ready && used_gpu_affinity_overrides && !gpu_affinity_disabled
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetentionPruneReason {
    StartupSweep,
    WriteBurst,
    PeriodicMaintenance,
}

/// Pure retention maintenance scheduler ensuring `max_items` / `max_days` pruning runs shortly
/// after startup, during burst writes without waiting a full 60s window, and on periodic cadence.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RetentionPruneTracker {
    started_at: Instant,
    last_prune: Instant,
    last_periodic_maintenance: Instant,
    startup_prune_done: bool,
    writes_since_prune: usize,
}

impl RetentionPruneTracker {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            started_at: now,
            last_prune: now,
            last_periodic_maintenance: now,
            startup_prune_done: false,
            writes_since_prune: 0,
        }
    }

    pub(crate) fn record_writes(&mut self, delta: usize) {
        self.writes_since_prune = self.writes_since_prune.saturating_add(delta);
    }

    pub(crate) fn force_startup_or_config_sweep(&mut self) {
        self.startup_prune_done = false;
        self.started_at = Instant::now()
            .checked_sub(STARTUP_RETENTION_DELAY)
            .unwrap_or_else(Instant::now);
    }

    pub(crate) fn due_reason(
        &self,
        now: Instant,
        max_items_enabled: bool,
    ) -> Option<RetentionPruneReason> {
        if now.saturating_duration_since(self.last_periodic_maintenance) >= MAINTENANCE_INTERVAL {
            return Some(RetentionPruneReason::PeriodicMaintenance);
        }
        if !self.startup_prune_done
            && now.saturating_duration_since(self.started_at) >= STARTUP_RETENTION_DELAY
        {
            return Some(RetentionPruneReason::StartupSweep);
        }
        if max_items_enabled
            && self.writes_since_prune >= RETENTION_WRITE_BATCH_THRESHOLD
            && now.saturating_duration_since(self.last_prune) >= RETENTION_WRITE_MIN_INTERVAL
        {
            return Some(RetentionPruneReason::WriteBurst);
        }
        None
    }

    pub(crate) fn next_due_in(&self, now: Instant, max_items_enabled: bool) -> Duration {
        let mut next = MAINTENANCE_INTERVAL
            .saturating_sub(now.saturating_duration_since(self.last_periodic_maintenance));
        if !self.startup_prune_done {
            let startup_rem = STARTUP_RETENTION_DELAY
                .saturating_sub(now.saturating_duration_since(self.started_at));
            next = next.min(startup_rem);
        }
        if max_items_enabled && self.writes_since_prune >= RETENTION_WRITE_BATCH_THRESHOLD {
            let burst_rem = RETENTION_WRITE_MIN_INTERVAL
                .saturating_sub(now.saturating_duration_since(self.last_prune));
            next = next.min(burst_rem);
        }
        next
    }

    pub(crate) fn mark_completed(&mut self, now: Instant, reason: RetentionPruneReason) {
        self.startup_prune_done = true;
        self.writes_since_prune = 0;
        self.last_prune = now;
        if reason == RetentionPruneReason::PeriodicMaintenance {
            self.last_periodic_maintenance = now;
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DaemonIdleWaitInputs {
    pub(crate) has_native_wakeup_listener: bool,
    pub(crate) tray_push_driven: bool,
    pub(crate) hotkey_push_driven: bool,
    pub(crate) capsule_needs_fast_poll: bool,
    pub(crate) next_maintenance_in: Duration,
    pub(crate) next_otp_sweep_in: Option<Duration>,
    pub(crate) next_vault_sweep_in: Option<Duration>,
    pub(crate) next_scrubber_in: Option<Duration>,
}

/// Computes how long the non-main-thread-pumped daemon event loop may sleep in `recv_timeout`:
/// - Falls back to [`DAEMON_LOOP_POLL_INTERVAL`] whenever any active subsystem still requires polling.
/// - Sleeps cleanly until the earliest scheduled maintenance/OTP/vault/scrubber deadline when
///   wakeup, tray, and hotkey delivery are all event-driven, eliminating idle 16Hz wakeups.
pub(crate) fn compute_daemon_idle_wait(inputs: DaemonIdleWaitInputs) -> Duration {
    if !inputs.has_native_wakeup_listener
        || !inputs.tray_push_driven
        || !inputs.hotkey_push_driven
        || inputs.capsule_needs_fast_poll
    {
        return DAEMON_LOOP_POLL_INTERVAL;
    }
    let mut wait = inputs.next_maintenance_in.min(MAINTENANCE_INTERVAL);
    if let Some(d) = inputs.next_otp_sweep_in {
        wait = wait.min(d);
    }
    if let Some(d) = inputs.next_vault_sweep_in {
        wait = wait.min(d);
    }
    if let Some(d) = inputs.next_scrubber_in {
        wait = wait.min(d);
    }
    wait.clamp(DAEMON_MIN_IDLE_WAIT, MAINTENANCE_INTERVAL)
}

/// Bounded in-memory zeroizing DEK cache allowing ephemeral UI workers to resume a
/// `PromptWithTimeout` vault session across restarts without re-prompting before timeout.
///
/// Passive queries strictly enforce timeout and return remaining TTL without renewing
/// `last_active`; only explicit user vault actions (`touch_activity`) renew idle expiration.
#[derive(Default)]
pub(crate) struct DaemonVaultDekCache {
    slot: Option<(Zeroizing<[u8; 32]>, Instant)>,
}

impl DaemonVaultDekCache {
    pub(crate) fn put(&mut self, dek: Zeroizing<[u8; 32]>, _cfg: &AppConfig) {
        self.put_at(dek, Instant::now());
    }

    pub(crate) fn put_at(&mut self, dek: Zeroizing<[u8; 32]>, now: Instant) {
        self.slot = Some((dek, now));
    }

    /// Passively queries the cached DEK without renewing `last_active`, returning both the
    /// zeroizing DEK and the remaining timeout milliseconds when `PromptWithTimeout` is active.
    pub(crate) fn query_passive(
        &mut self,
        cfg: &AppConfig,
    ) -> Option<(Zeroizing<[u8; 32]>, Option<u64>)> {
        self.query_passive_at(cfg, Instant::now())
    }

    pub(crate) fn query_passive_at(
        &mut self,
        cfg: &AppConfig,
        now: Instant,
    ) -> Option<(Zeroizing<[u8; 32]>, Option<u64>)> {
        self.expire_if_due_at(cfg, now);
        let (dek, last_active) = self.slot.as_ref()?;
        let remaining_ttl_ms = match cfg.vault_unlock_policy {
            VaultUnlockPolicy::PromptWithTimeout => {
                let timeout = timeout_duration(cfg);
                let elapsed = now.saturating_duration_since(*last_active);
                let rem = timeout.checked_sub(elapsed)?;
                let rem_ms = u64::try_from(rem.as_millis()).unwrap_or(u64::MAX);
                if rem_ms == 0 {
                    self.clear();
                    return None;
                }
                Some(rem_ms)
            }
            VaultUnlockPolicy::TrustedDeviceNoPrompt | VaultUnlockPolicy::OncePerSession => None,
        };
        Some((Zeroizing::new(**dek), remaining_ttl_ms))
    }

    /// Renews idle expiration on an explicit user vault action if the session has not timed out.
    pub(crate) fn touch_activity(&mut self, cfg: &AppConfig) -> bool {
        self.touch_activity_at(cfg, Instant::now())
    }

    pub(crate) fn touch_activity_at(&mut self, cfg: &AppConfig, now: Instant) -> bool {
        if self.expire_if_due_at(cfg, now) {
            return false;
        }
        let Some((_, last_active)) = self.slot.as_mut() else {
            return false;
        };
        *last_active = now;
        true
    }

    /// Expires and clears the cached DEK when due. Returns `true` when an active DEK transitioned
    /// to expired so the daemon can proactively notify any running UI worker.
    pub(crate) fn expire_if_due(&mut self, cfg: &AppConfig) -> bool {
        self.expire_if_due_at(cfg, Instant::now())
    }

    pub(crate) fn expire_if_due_at(&mut self, cfg: &AppConfig, now: Instant) -> bool {
        let Some((_, last_active)) = self.slot.as_ref() else {
            return false;
        };
        match cfg.vault_unlock_policy {
            VaultUnlockPolicy::PromptWithTimeout => {
                if now.saturating_duration_since(*last_active) >= timeout_duration(cfg) {
                    self.clear();
                    return true;
                }
                false
            }
            VaultUnlockPolicy::TrustedDeviceNoPrompt | VaultUnlockPolicy::OncePerSession => false,
        }
    }

    pub(crate) fn clear(&mut self) {
        self.slot = None;
    }

    pub(crate) fn is_populated(&self) -> bool {
        self.slot.is_some()
    }
}

fn timeout_duration(cfg: &AppConfig) -> Duration {
    let mins = u64::from(cfg.vault_timeout_minutes.clamp(1, 1_440));
    Duration::from_secs(mins.saturating_mul(60))
}

/// Low-frequency scheduler driving headless one-shot update checks from the zero-GPU thin daemon
/// without linking TLS/HTTP stacks into the resident process.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DaemonUpdateCheckScheduler {
    next_due_at: Instant,
    in_flight: bool,
    has_completed_attempt: bool,
}

impl DaemonUpdateCheckScheduler {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            next_due_at: now + DAEMON_UPDATE_INITIAL_DELAY,
            in_flight: false,
            has_completed_attempt: false,
        }
    }

    pub(crate) fn should_trigger(&self, now: Instant, enabled: bool) -> bool {
        enabled && !self.in_flight && now >= self.next_due_at
    }

    pub(crate) fn mark_started(&mut self) {
        self.in_flight = true;
    }

    pub(crate) fn mark_finished(&mut self, now: Instant, succeeded: bool) {
        self.in_flight = false;
        let delay = if !self.has_completed_attempt && !succeeded {
            DAEMON_UPDATE_RETRY_DELAY
        } else {
            DAEMON_UPDATE_PERIODIC_INTERVAL
        };
        self.has_completed_attempt = true;
        self.next_due_at = now + delay;
    }
}

/// Pure low-power scheduler for background automatic E2EE WebDAV synchronization shared by both
/// the single-process desktop runtime and the zero-GPU resident thin daemon.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AutoWebDavSyncScheduler {
    next_due_at: Instant,
    last_finished_at: Option<Instant>,
    in_flight: bool,
    pending_local_mutation: bool,
}

impl AutoWebDavSyncScheduler {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            next_due_at: now + AUTO_SYNC_INITIAL_DELAY,
            last_finished_at: None,
            in_flight: false,
            pending_local_mutation: false,
        }
    }

    /// Accelerates the next automatic sync cycle after a local history mutation while preserving
    /// a minimum debounce window (`AUTO_SYNC_MUTATION_DEBOUNCE`) to prevent rapid WebDAV chatter.
    pub(crate) fn note_local_mutation(&mut self, now: Instant) {
        self.pending_local_mutation = true;
        if self.in_flight {
            return;
        }
        let earliest = self
            .last_finished_at
            .map_or(now + AUTO_SYNC_MUTATION_DEBOUNCE, |last| {
                (last + AUTO_SYNC_MUTATION_DEBOUNCE).max(now + AUTO_SYNC_MUTATION_DEBOUNCE)
            });
        if earliest < self.next_due_at {
            self.next_due_at = earliest;
        }
    }

    /// Arms an expedited initial check when the user enables automatic WebDAV sync at runtime.
    pub(crate) fn arm_soon(&mut self, now: Instant) {
        if !self.in_flight {
            let soon = now + Duration::from_secs(5);
            if soon < self.next_due_at {
                self.next_due_at = soon;
            }
        }
    }

    pub(crate) fn should_trigger(
        &self,
        now: Instant,
        enabled: bool,
        endpoint_configured: bool,
    ) -> bool {
        enabled && endpoint_configured && !self.in_flight && now >= self.next_due_at
    }

    pub(crate) fn next_due_in(
        &self,
        now: Instant,
        enabled: bool,
        endpoint_configured: bool,
    ) -> Option<Duration> {
        if !enabled || !endpoint_configured || self.in_flight {
            return None;
        }
        Some(self.next_due_at.saturating_duration_since(now))
    }

    pub(crate) fn mark_started(&mut self) {
        self.in_flight = true;
        self.pending_local_mutation = false;
    }

    pub(crate) fn mark_finished(&mut self, now: Instant, succeeded: bool) {
        self.in_flight = false;
        self.last_finished_at = Some(now);
        let delay = if !succeeded {
            AUTO_SYNC_RETRY_DELAY
        } else if self.pending_local_mutation {
            AUTO_SYNC_MUTATION_DEBOUNCE
        } else {
            AUTO_SYNC_PERIODIC_INTERVAL
        };
        self.next_due_at = now + delay;
    }
}

pub(crate) const DAEMON_PUMP_ACTIVE_INTERVAL: Duration = Duration::from_millis(12);
pub(crate) const DAEMON_PUMP_CAPSULE_IDLE_INTERVAL: Duration = Duration::from_millis(100);
pub(crate) const DAEMON_PUMP_DEEP_IDLE_INTERVAL: Duration = Duration::from_millis(250);

/// Selects the main-thread event-pump timeout on platforms whose resident daemon pumps native
/// UI events directly (macOS AppKit), balancing responsive dragging/mouse-hold with low idle CPU.
pub(crate) const fn compute_main_thread_daemon_pump_timeout(
    fast_poll: bool,
    native_capsule_visible: bool,
    worker_active: bool,
) -> Duration {
    if fast_poll {
        DAEMON_PUMP_ACTIVE_INTERVAL
    } else if native_capsule_visible || worker_active {
        DAEMON_PUMP_CAPSULE_IDLE_INTERVAL
    } else {
        DAEMON_PUMP_DEEP_IDLE_INTERVAL
    }
}

/// Lifecycle state of the current ephemeral UI worker slot used to decide message dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerSlotState {
    Absent,
    Starting,
    Ready,
    ExitingStandbyHandoff,
}

/// Action the resident thin daemon should take when dispatching a wake/toggle/settings message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerDispatchPlan {
    /// Forward the message over stdin to the live, ready worker.
    ForwardToActive,
    /// Ignore a redundant Show/Toggle pressed while a brand-new worker is still booting so the
    /// freshly spawned panel is not immediately dismissed right after its first paint.
    SuppressDuplicateWhileStarting,
    /// Retire the exiting standby-handoff worker without writing to its closing pipe and spawn a
    /// fresh worker immediately so the user's wakeup shortcut is never swallowed.
    RetireExitingAndSpawnNew,
    /// Spawn a new ephemeral UI worker because none is currently active.
    SpawnNew,
}

/// Pure decision function governing ephemeral worker dispatch across cold start and standby handoff.
pub(crate) const fn decide_worker_dispatch(
    slot: WorkerSlotState,
    is_panel_show_or_toggle: bool,
) -> WorkerDispatchPlan {
    match slot {
        WorkerSlotState::Absent => WorkerDispatchPlan::SpawnNew,
        WorkerSlotState::ExitingStandbyHandoff => WorkerDispatchPlan::RetireExitingAndSpawnNew,
        WorkerSlotState::Starting => {
            if is_panel_show_or_toggle {
                WorkerDispatchPlan::SuppressDuplicateWhileStarting
            } else {
                WorkerDispatchPlan::ForwardToActive
            }
        }
        WorkerSlotState::Ready => WorkerDispatchPlan::ForwardToActive,
    }
}

/// Parses the `pulled=<N>` marker emitted on stdout by `--sync-webdav-once`.
pub(crate) fn parse_sync_once_pulled_count(stdout: &str) -> usize {
    stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix("pulled="))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_vault_dek_cache_honors_timeout_and_manual_clear() {
        let mut cache = DaemonVaultDekCache::default();
        let t0 = Instant::now();
        let mut cfg = AppConfig {
            vault_unlock_policy: VaultUnlockPolicy::OncePerSession,
            ..AppConfig::default()
        };
        cache.put_at(Zeroizing::new([0xAB; 32]), t0);
        let first = cache.query_passive_at(&cfg, t0);
        assert_eq!(first.as_ref().map(|(d, _)| **d), Some([0xAB; 32]));
        assert_eq!(first.as_ref().and_then(|(_, rem)| *rem), None);

        cfg.vault_unlock_policy = VaultUnlockPolicy::PromptWithTimeout;
        cfg.vault_timeout_minutes = 15;
        cache.put_at(Zeroizing::new([0xCD; 32]), t0);
        let second = cache.query_passive_at(&cfg, t0 + Duration::from_secs(60));
        assert_eq!(second.as_ref().map(|(d, _)| **d), Some([0xCD; 32]));
        assert_eq!(
            second.as_ref().and_then(|(_, rem)| *rem),
            Some(14 * 60 * 1_000)
        );
        cache.clear();
        assert!(
            cache
                .query_passive_at(&cfg, t0 + Duration::from_secs(61))
                .is_none()
        );
    }

    #[test]
    fn counterexample_passive_panel_summons_never_extend_vault_timeout_in_dual_process() {
        let t0 = Instant::now();
        let cfg = AppConfig {
            vault_unlock_policy: VaultUnlockPolicy::PromptWithTimeout,
            vault_timeout_minutes: 1,
            ..AppConfig::default()
        };
        let mut cache = DaemonVaultDekCache::default();
        cache.put_at(Zeroizing::new([0x42; 32]), t0);

        // Summoning the normal clipboard panel at 25s and 50s invokes `query_passive_at`
        // without touching the vault; remaining TTL must strictly decrease and expire at 60s.
        let r1 = cache.query_passive_at(&cfg, t0 + Duration::from_secs(25));
        assert_eq!(r1.as_ref().and_then(|(_, rem)| *rem), Some(35_000));

        let r2 = cache.query_passive_at(&cfg, t0 + Duration::from_secs(50));
        assert_eq!(r2.as_ref().and_then(|(_, rem)| *rem), Some(10_000));

        assert!(
            cache
                .query_passive_at(&cfg, t0 + Duration::from_secs(60))
                .is_none(),
            "passive panel summons must never keep a 1-minute vault session alive past 60s"
        );
        assert!(!cache.is_populated());
    }

    #[test]
    fn property_passive_queries_strictly_preserve_deadline_while_explicit_touch_renews() {
        let t0 = Instant::now();
        let mut seed: u64 = 0x2026_1216_5031_0001;
        for _ in 0..200 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let timeout_mins = ((seed % 10) + 1) as u32;
            let timeout_secs = u64::from(timeout_mins) * 60;
            let cfg = AppConfig {
                vault_unlock_policy: VaultUnlockPolicy::PromptWithTimeout,
                vault_timeout_minutes: timeout_mins,
                ..AppConfig::default()
            };
            let mut cache = DaemonVaultDekCache::default();
            cache.put_at(Zeroizing::new([0x7E; 32]), t0);

            let mut model_active_at: Option<u64> = Some(0);
            let mut now_secs: u64 = 0;

            for _ in 0..16 {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                now_secs += (seed % 45) + 1;
                let now = t0 + Duration::from_secs(now_secs);
                let is_expired =
                    model_active_at.is_none_or(|act| now_secs.saturating_sub(act) >= timeout_secs);
                if is_expired {
                    model_active_at = None;
                }

                match (seed >> 8) % 3 {
                    0 => {
                        let got = cache.query_passive_at(&cfg, now);
                        match model_active_at {
                            Some(act) => {
                                let expected_rem_ms = (timeout_secs - (now_secs - act)) * 1_000;
                                assert_eq!(
                                    got.as_ref().and_then(|(_, rem)| *rem),
                                    Some(expected_rem_ms)
                                );
                            }
                            None => assert!(got.is_none()),
                        }
                    }
                    1 => {
                        let renewed = cache.touch_activity_at(&cfg, now);
                        assert_eq!(renewed, model_active_at.is_some());
                        if renewed {
                            model_active_at = Some(now_secs);
                        }
                    }
                    _ => {
                        let expired_now = cache.expire_if_due_at(&cfg, now);
                        assert_eq!(cache.is_populated(), model_active_at.is_some());
                        if model_active_at.is_some() {
                            assert!(!expired_now);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn gpu_affinity_fail_open_retries_only_when_unready_with_active_overrides() {
        assert!(should_retry_without_gpu_affinity(false, true, false));
        assert!(!should_retry_without_gpu_affinity(true, true, false));
        assert!(!should_retry_without_gpu_affinity(false, false, false));
        assert!(!should_retry_without_gpu_affinity(false, true, true));
    }

    #[test]
    fn counterexample_native_wakeup_listener_disables_file_polling_and_60ms_blind_wakeups() {
        assert!(!should_poll_wakeup_signal_file(true));
        assert!(should_poll_wakeup_signal_file(false));

        let idle = compute_daemon_idle_wait(DaemonIdleWaitInputs {
            has_native_wakeup_listener: true,
            tray_push_driven: true,
            hotkey_push_driven: true,
            capsule_needs_fast_poll: false,
            next_maintenance_in: MAINTENANCE_INTERVAL,
            next_otp_sweep_in: None,
            next_vault_sweep_in: None,
            next_scrubber_in: None,
        });
        assert_eq!(idle, MAINTENANCE_INTERVAL);

        let fallback = compute_daemon_idle_wait(DaemonIdleWaitInputs {
            has_native_wakeup_listener: true,
            tray_push_driven: true,
            hotkey_push_driven: false,
            capsule_needs_fast_poll: false,
            next_maintenance_in: MAINTENANCE_INTERVAL,
            next_otp_sweep_in: None,
            next_vault_sweep_in: None,
            next_scrubber_in: None,
        });
        assert_eq!(fallback, DAEMON_LOOP_POLL_INTERVAL);

        // Armed 30s confidential scrubber must shorten idle sleep from 60s to <= 30s.
        let scrub_wait = compute_daemon_idle_wait(DaemonIdleWaitInputs {
            has_native_wakeup_listener: true,
            tray_push_driven: true,
            hotkey_push_driven: true,
            capsule_needs_fast_poll: false,
            next_maintenance_in: MAINTENANCE_INTERVAL,
            next_otp_sweep_in: None,
            next_vault_sweep_in: None,
            next_scrubber_in: Some(Duration::from_secs(30)),
        });
        assert_eq!(scrub_wait, Duration::from_secs(30));
    }

    #[test]
    fn property_daemon_idle_wait_honors_push_fallback_and_earliest_deadline_bounds() {
        let mut seed: u64 = 0x2026_1215_D001_0039;
        for _ in 0..256 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let has_native_wakeup_listener = (seed & 1) != 0;
            let tray_push_driven = (seed & 2) != 0;
            let hotkey_push_driven = (seed & 4) != 0;
            let capsule_needs_fast_poll = (seed & 8) != 0;
            let maint = Duration::from_millis(((seed >> 8) % 90_000) + 1);
            let otp = ((seed & 16) != 0).then(|| Duration::from_millis((seed >> 16) % 10_000));
            let vault = ((seed & 32) != 0).then(|| Duration::from_millis((seed >> 24) % 5_000));
            let scrub = ((seed & 64) != 0).then(|| Duration::from_millis((seed >> 32) % 30_000));

            let got = compute_daemon_idle_wait(DaemonIdleWaitInputs {
                has_native_wakeup_listener,
                tray_push_driven,
                hotkey_push_driven,
                capsule_needs_fast_poll,
                next_maintenance_in: maint,
                next_otp_sweep_in: otp,
                next_vault_sweep_in: vault,
                next_scrubber_in: scrub,
            });
            if !has_native_wakeup_listener
                || !tray_push_driven
                || !hotkey_push_driven
                || capsule_needs_fast_poll
            {
                assert_eq!(got, DAEMON_LOOP_POLL_INTERVAL);
            } else {
                let mut expected = maint.min(MAINTENANCE_INTERVAL);
                for d in [otp, vault, scrub].into_iter().flatten() {
                    expected = expected.min(d);
                }
                let expected = expected.clamp(DAEMON_MIN_IDLE_WAIT, MAINTENANCE_INTERVAL);
                assert_eq!(got, expected);
                assert!(got >= DAEMON_MIN_IDLE_WAIT && got <= MAINTENANCE_INTERVAL);
            }
        }
    }

    #[test]
    fn counterexample_retention_tracker_prunes_at_startup_and_burst_writes_without_waiting_60s() {
        let t0 = Instant::now();
        let mut tracker = RetentionPruneTracker::new(t0);

        assert_eq!(tracker.due_reason(t0 + Duration::from_secs(2), true), None);
        assert_eq!(
            tracker.due_reason(t0 + STARTUP_RETENTION_DELAY, true),
            Some(RetentionPruneReason::StartupSweep)
        );
        tracker.mark_completed(
            t0 + STARTUP_RETENTION_DELAY,
            RetentionPruneReason::StartupSweep,
        );

        tracker.record_writes(RETENTION_WRITE_BATCH_THRESHOLD);
        assert_eq!(tracker.due_reason(t0 + Duration::from_secs(4), true), None);
        assert_eq!(
            tracker.due_reason(t0 + Duration::from_secs(5), true),
            Some(RetentionPruneReason::WriteBurst)
        );
        assert_eq!(tracker.due_reason(t0 + Duration::from_secs(5), false), None);
        tracker.mark_completed(
            t0 + Duration::from_secs(5),
            RetentionPruneReason::WriteBurst,
        );
        assert_eq!(tracker.due_reason(t0 + Duration::from_secs(10), true), None);
        assert_eq!(
            tracker.due_reason(t0 + MAINTENANCE_INTERVAL, true),
            Some(RetentionPruneReason::PeriodicMaintenance)
        );
    }

    #[test]
    fn property_retention_tracker_enforces_burst_threshold_and_rate_limit() {
        let t0 = Instant::now();
        for writes in [0usize, 1, 16, 31, 32, 64, 300] {
            for elapsed_secs in [0u64, 1, 2, 3, 10, 59, 60] {
                for max_items_enabled in [false, true] {
                    let mut tracker = RetentionPruneTracker::new(t0);
                    tracker.mark_completed(t0, RetentionPruneReason::StartupSweep);
                    tracker.record_writes(writes);
                    let now = t0 + Duration::from_secs(elapsed_secs);
                    let reason = tracker.due_reason(now, max_items_enabled);
                    if elapsed_secs >= MAINTENANCE_INTERVAL.as_secs() {
                        assert_eq!(reason, Some(RetentionPruneReason::PeriodicMaintenance));
                    } else if max_items_enabled
                        && writes >= RETENTION_WRITE_BATCH_THRESHOLD
                        && elapsed_secs >= RETENTION_WRITE_MIN_INTERVAL.as_secs()
                    {
                        assert_eq!(reason, Some(RetentionPruneReason::WriteBurst));
                    } else {
                        assert_eq!(reason, None);
                    }
                }
            }
        }
    }

    #[test]
    fn counterexample_daemon_update_scheduler_waits_initial_delay_and_backs_off_on_failure() {
        let t0 = Instant::now();
        let mut sched = DaemonUpdateCheckScheduler::new(t0);

        assert!(!sched.should_trigger(t0 + Duration::from_secs(29), true));
        assert!(!sched.should_trigger(t0 + DAEMON_UPDATE_INITIAL_DELAY, false));
        assert!(sched.should_trigger(t0 + DAEMON_UPDATE_INITIAL_DELAY, true));

        sched.mark_started();
        assert!(!sched.should_trigger(t0 + Duration::from_secs(40), true));

        // First failure retries once after 10 minutes instead of spinning.
        let t1 = t0 + Duration::from_secs(35);
        sched.mark_finished(t1, false);
        assert!(!sched.should_trigger(t1 + Duration::from_secs(599), true));
        assert!(sched.should_trigger(t1 + DAEMON_UPDATE_RETRY_DELAY, true));

        // Subsequent completion waits full 12 hours.
        let t2 = t1 + DAEMON_UPDATE_RETRY_DELAY;
        sched.mark_started();
        sched.mark_finished(t2, true);
        assert!(!sched.should_trigger(t2 + Duration::from_secs(60 * 60), true));
        assert!(sched.should_trigger(t2 + DAEMON_UPDATE_PERIODIC_INTERVAL, true));
    }

    #[test]
    fn counterexample_auto_webdav_sync_scheduler_gates_on_enabled_endpoint_and_debounces_writes() {
        let t0 = Instant::now();
        let mut sched = AutoWebDavSyncScheduler::new(t0);

        // Disabled toggle or empty endpoint must never trigger and return None for idle sleep.
        assert!(!sched.should_trigger(t0 + Duration::from_secs(600), false, true));
        assert!(!sched.should_trigger(t0 + Duration::from_secs(600), true, false));
        assert_eq!(sched.next_due_in(t0, false, true), None);
        assert_eq!(sched.next_due_in(t0, true, false), None);

        // Initial startup delay (30s) gates the first automatic sync.
        assert!(!sched.should_trigger(t0 + Duration::from_secs(29), true, true));
        assert!(sched.should_trigger(t0 + AUTO_SYNC_INITIAL_DELAY, true, true));

        // After success, default cadence waits 5 minutes unless a local mutation arrives.
        let t1 = t0 + AUTO_SYNC_INITIAL_DELAY;
        sched.mark_started();
        assert!(!sched.should_trigger(t1 + Duration::from_secs(600), true, true));
        sched.mark_finished(t1, true);
        assert!(!sched.should_trigger(t1 + Duration::from_secs(120), true, true));
        assert!(sched.should_trigger(t1 + AUTO_SYNC_PERIODIC_INTERVAL, true, true));

        // Local mutation accelerates next sync to the 45s debounce window without hammering.
        let t_mut = t1 + Duration::from_secs(10);
        sched.note_local_mutation(t_mut);
        assert!(!sched.should_trigger(t_mut + Duration::from_secs(44), true, true));
        assert!(sched.should_trigger(t_mut + AUTO_SYNC_MUTATION_DEBOUNCE, true, true));

        // Failure backs off to 3 minutes.
        let t_fail = t_mut + AUTO_SYNC_MUTATION_DEBOUNCE;
        sched.mark_started();
        sched.mark_finished(t_fail, false);
        assert!(!sched.should_trigger(t_fail + Duration::from_secs(179), true, true));
        assert!(sched.should_trigger(t_fail + AUTO_SYNC_RETRY_DELAY, true, true));

        // Enabling at runtime arms a 5s expedited initial sync.
        let t_enable = t_fail + Duration::from_secs(1);
        sched.arm_soon(t_enable);
        assert!(!sched.should_trigger(t_enable + Duration::from_secs(4), true, true));
        assert!(sched.should_trigger(t_enable + Duration::from_secs(5), true, true));
    }

    #[test]
    fn property_parse_sync_once_pulled_count_handles_arbitrary_stdout_lines() {
        assert_eq!(parse_sync_once_pulled_count(""), 0);
        assert_eq!(parse_sync_once_pulled_count("pulled=0\n"), 0);
        assert_eq!(parse_sync_once_pulled_count("noise\npulled=17\r\n"), 17);
        assert_eq!(parse_sync_once_pulled_count("pulled=notanumber"), 0);
    }

    #[test]
    fn counterexample_worker_dispatch_prevents_handoff_drop_and_cold_start_double_toggle() {
        // Pressing summon during standby handoff MUST retire the exiting worker and spawn fresh.
        assert_eq!(
            decide_worker_dispatch(WorkerSlotState::ExitingStandbyHandoff, true),
            WorkerDispatchPlan::RetireExitingAndSpawnNew
        );
        assert_eq!(
            decide_worker_dispatch(WorkerSlotState::ExitingStandbyHandoff, false),
            WorkerDispatchPlan::RetireExitingAndSpawnNew
        );
        // Pressing TogglePanel again before the freshly spawned worker signals Ready must be
        // suppressed so it never toggles the brand-new panel closed on first frame.
        assert_eq!(
            decide_worker_dispatch(WorkerSlotState::Starting, true),
            WorkerDispatchPlan::SuppressDuplicateWhileStarting
        );
        // OpenSettings while starting is still forwarded.
        assert_eq!(
            decide_worker_dispatch(WorkerSlotState::Starting, false),
            WorkerDispatchPlan::ForwardToActive
        );
        assert_eq!(
            decide_worker_dispatch(WorkerSlotState::Ready, true),
            WorkerDispatchPlan::ForwardToActive
        );
        assert_eq!(
            decide_worker_dispatch(WorkerSlotState::Absent, true),
            WorkerDispatchPlan::SpawnNew
        );
    }

    #[test]
    fn property_main_thread_daemon_pump_timeout_scales_down_when_idle() {
        assert_eq!(
            compute_main_thread_daemon_pump_timeout(true, false, false),
            DAEMON_PUMP_ACTIVE_INTERVAL
        );
        assert_eq!(
            compute_main_thread_daemon_pump_timeout(false, true, false),
            DAEMON_PUMP_CAPSULE_IDLE_INTERVAL
        );
        assert_eq!(
            compute_main_thread_daemon_pump_timeout(false, false, true),
            DAEMON_PUMP_CAPSULE_IDLE_INTERVAL
        );
        assert_eq!(
            compute_main_thread_daemon_pump_timeout(false, false, false),
            DAEMON_PUMP_DEEP_IDLE_INTERVAL
        );
    }
}
