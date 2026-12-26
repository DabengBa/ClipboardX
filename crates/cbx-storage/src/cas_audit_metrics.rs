use std::time::{Duration, Instant};

#[derive(Debug, Default)]
pub(super) struct AuditMetrics {
    pub(super) max_slice_duration_ms: u64,
    pub(super) max_lock_hold_ms: u64,
    pub(super) max_candidate_prepare_ms: u64,
    pub(super) max_candidate_recheck_ms: u64,
    pub(super) max_candidate_unlink_ms: u64,
}

impl AuditMetrics {
    pub(super) fn record_slice(&mut self, start: Instant, lock_ms: u64) -> u64 {
        let duration_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.max_slice_duration_ms = self.max_slice_duration_ms.max(duration_ms);
        self.max_lock_hold_ms = self.max_lock_hold_ms.max(lock_ms);
        duration_ms
    }

    pub(super) fn record_candidate_prepare(&mut self, elapsed: Duration) {
        self.max_candidate_prepare_ms = self
            .max_candidate_prepare_ms
            .max(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
    }

    pub(super) fn record_candidate_recheck(&mut self, elapsed: Duration) {
        self.max_candidate_recheck_ms = self
            .max_candidate_recheck_ms
            .max(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
    }

    pub(super) fn record_candidate_unlink(&mut self, elapsed: Duration) {
        self.max_candidate_unlink_ms = self
            .max_candidate_unlink_ms
            .max(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
    }
}
