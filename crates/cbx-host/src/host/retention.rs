//! Retention prune scheduling: a startup sweep, write bursts, and a periodic cadence.

use std::time::{Duration, Instant};

pub const STARTUP_RETENTION_DELAY: Duration = Duration::from_secs(3);
pub const RETENTION_WRITE_BATCH_THRESHOLD: usize = 32;
pub const RETENTION_WRITE_MIN_INTERVAL: Duration = Duration::from_secs(2);
pub const RETENTION_RETRY_BACKOFF: Duration = Duration::from_secs(60);
pub const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionPruneReason {
    StartupSweep,
    WriteBurst,
    PeriodicMaintenance,
}

/// Pure retention maintenance scheduler ensuring `max_items` / `max_days` pruning runs shortly
/// after startup, during burst writes without waiting a full 60s window, and on periodic cadence.
#[derive(Debug, Clone, Copy)]
pub struct RetentionPruneTracker {
    started_at: Instant,
    last_prune: Instant,
    last_periodic_maintenance: Instant,
    retry_after: Option<Instant>,
    startup_prune_done: bool,
    writes_since_prune: usize,
}

impl RetentionPruneTracker {
    pub fn new(now: Instant) -> Self {
        Self {
            started_at: now,
            last_prune: now,
            last_periodic_maintenance: now,
            retry_after: None,
            startup_prune_done: false,
            writes_since_prune: 0,
        }
    }

    pub fn record_writes(&mut self, delta: usize) {
        self.writes_since_prune = self.writes_since_prune.saturating_add(delta);
    }

    pub fn force_startup_or_config_sweep(&mut self) {
        self.startup_prune_done = false;
        self.retry_after = None;
        self.started_at = Instant::now()
            .checked_sub(STARTUP_RETENTION_DELAY)
            .unwrap_or_else(Instant::now);
    }

    pub fn due_reason(
        &self,
        now: Instant,
        max_items_enabled: bool,
    ) -> Option<RetentionPruneReason> {
        if self.retry_after.is_some_and(|until| now < until) {
            return None;
        }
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

    pub fn next_due_in(&self, now: Instant, max_items_enabled: bool) -> Duration {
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
        if let Some(until) = self.retry_after {
            let backoff_rem = until.saturating_duration_since(now);
            next = next.max(backoff_rem);
        }
        next
    }

    pub fn mark_completed(&mut self, now: Instant, reason: RetentionPruneReason) {
        self.retry_after = None;
        self.startup_prune_done = true;
        self.writes_since_prune = 0;
        self.last_prune = now;
        if reason == RetentionPruneReason::PeriodicMaintenance {
            self.last_periodic_maintenance = now;
        }
    }

    /// Defers the next retry after a failed retention sweep without clearing pending startup,
    /// write-burst, or periodic triggers.
    pub fn mark_failed(&mut self, now: Instant) {
        self.retry_after = Some(now + RETENTION_RETRY_BACKOFF);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_only_count_limit_wakes_and_prunes_after_burst() {
        let start = Instant::now();
        let ready = start + STARTUP_RETENTION_DELAY;
        let now = ready + RETENTION_WRITE_MIN_INTERVAL;
        let mut tracker = RetentionPruneTracker::new(start);
        tracker.mark_completed(ready, RetentionPruneReason::StartupSweep);
        tracker.record_writes(RETENTION_WRITE_BATCH_THRESHOLD);
        for (ordinary, images, enabled) in [
            (0, Some(500), true),
            (0, Some(0), false),
            (0, None, false),
            (500, Some(0), true),
            (500, None, true),
        ] {
            let policy = cbx_domain::RetentionPolicy {
                max_items: ordinary,
                image_max_items: images,
                ..Default::default()
            };
            assert_eq!(
                tracker.next_due_in(now, policy.has_item_limit()).is_zero(),
                enabled
            );
            assert_eq!(
                tracker.due_reason(now, policy.has_item_limit()),
                enabled.then_some(RetentionPruneReason::WriteBurst)
            );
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
    fn counterexample_retention_failure_preserves_pending_triggers_and_retries_after_backoff() {
        let t0 = Instant::now();
        let mut tracker = RetentionPruneTracker::new(t0);
        tracker.record_writes(RETENTION_WRITE_BATCH_THRESHOLD);

        let t_startup = t0 + STARTUP_RETENTION_DELAY;
        assert_eq!(
            tracker.due_reason(t_startup, true),
            Some(RetentionPruneReason::StartupSweep)
        );

        // Failure must NOT mark startup done or clear accumulated writes.
        tracker.mark_failed(t_startup);
        assert_eq!(
            tracker.due_reason(t_startup + Duration::from_secs(10), true),
            None
        );
        assert!(tracker.next_due_in(t_startup + Duration::from_secs(10), true) > Duration::ZERO);

        let t_retry = t_startup + RETENTION_RETRY_BACKOFF;
        assert!(tracker.due_reason(t_retry, true).is_some());

        // Only after an actual completion should pending triggers reset.
        tracker.mark_completed(t_retry, RetentionPruneReason::PeriodicMaintenance);
        assert_eq!(tracker.due_reason(t_retry, true), None);
    }
}
