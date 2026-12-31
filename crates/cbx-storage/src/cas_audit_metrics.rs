use std::cell::Cell;
use std::ops::Deref;
use std::time::{Duration, Instant};

/// Keep the non-interruptible unlink and guard release inside both budgets.
pub(super) fn recheck_allowance(window: Duration, remaining: Duration) -> Duration {
    let reserve = window.saturating_sub(window / 3);
    window.min(remaining).saturating_sub(reserve)
}

/// Per-slice peaks. Overlapping SQLite and shard guards are not added together.
pub(super) struct SliceLocks {
    started: Instant,
    acquire: Cell<Duration>,
    hold: Cell<Duration>,
}

impl SliceLocks {
    pub(super) fn new(started: Instant) -> Self {
        Self {
            started,
            acquire: Cell::default(),
            hold: Cell::default(),
        }
    }

    pub(super) fn remaining(&self, budget: Duration) -> Duration {
        budget.saturating_sub(self.started.elapsed())
    }

    pub(super) fn hold_ms(&self) -> u64 {
        u64::try_from(self.hold.get().as_millis()).unwrap_or(u64::MAX)
    }

    pub(super) fn measure<T, E>(
        &self,
        acquire: impl FnOnce() -> Result<Option<T>, E>,
    ) -> Result<Option<MeasuredGuard<'_, T>>, E> {
        let start = Instant::now();
        let result = acquire();
        let acquired = Instant::now();
        self.acquire
            .set(self.acquire.get().max(acquired.duration_since(start)));
        Ok(result?.map(|guard| MeasuredGuard {
            guard,
            _timer: HoldTimer {
                peak: &self.hold,
                acquired,
            },
        }))
    }
}

pub(super) struct MeasuredGuard<'a, T> {
    // Fields drop in declaration order. Include guard release on every exit path.
    guard: T,
    _timer: HoldTimer<'a>,
}

impl<T> Deref for MeasuredGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.guard
    }
}

struct HoldTimer<'a> {
    peak: &'a Cell<Duration>,
    acquired: Instant,
}

impl Drop for HoldTimer<'_> {
    fn drop(&mut self) {
        self.peak.set(self.peak.get().max(self.acquired.elapsed()));
    }
}

/// Include early returns and statement cleanup in the measured phase.
pub(super) struct PhaseTimer<'a> {
    peak_ms: &'a mut u64,
    started: Instant,
}

impl<'a> PhaseTimer<'a> {
    pub(super) fn start(peak_ms: &'a mut u64) -> Self {
        Self {
            peak_ms,
            started: Instant::now(),
        }
    }
}

impl Drop for PhaseTimer<'_> {
    fn drop(&mut self) {
        let elapsed = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        *self.peak_ms = (*self.peak_ms).max(elapsed);
    }
}

#[derive(Debug, Default)]
pub(super) struct AuditMetrics {
    pub(super) max_slice_duration_ms: u64,
    pub(super) max_lock_acquire_ms: u64,
    pub(super) max_lock_hold_ms: u64,
    pub(super) max_reference_batch_ms: u64,
    pub(super) max_candidate_prepare_ms: u64,
    pub(super) max_candidate_recheck_ms: u64,
    pub(super) max_candidate_query_ms: u64,
    pub(super) max_candidate_rename_ms: u64,
    pub(super) max_candidate_release_ms: u64,
    pub(super) max_candidate_unlink_ms: u64,
}

impl AuditMetrics {
    pub(super) fn record_slice(&mut self, start: Instant, locks: &SliceLocks) -> u64 {
        let duration_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.max_slice_duration_ms = self.max_slice_duration_ms.max(duration_ms);
        let millis = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        self.max_lock_acquire_ms = self.max_lock_acquire_ms.max(millis(locks.acquire.get()));
        self.max_lock_hold_ms = self.max_lock_hold_ms.max(locks.hold_ms());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orphan_recheck_leaves_time_for_a_slow_unlink_and_release() {
        let window = Duration::from_millis(20);
        let allowance = recheck_allowance(window, Duration::from_millis(50));
        assert!(!allowance.is_zero());
        assert!(allowance + Duration::from_millis(12) < window);
    }

    #[test]
    fn orphan_recheck_respects_the_remaining_slice_before_taking_a_lease() {
        let window = Duration::from_millis(15);
        assert_eq!(
            recheck_allowance(window, Duration::from_millis(10)),
            Duration::ZERO
        );
        assert_eq!(
            recheck_allowance(window, Duration::from_millis(12)),
            Duration::from_millis(2)
        );
        assert_eq!(
            recheck_allowance(window, Duration::from_millis(20)),
            Duration::from_millis(5)
        );
    }

    #[test]
    fn failed_acquisition_counts_against_slice_without_inventing_a_hold() {
        let locks = SliceLocks::new(Instant::now());
        let start = Instant::now();
        let busy = locks.measure(|| {
            std::thread::sleep(Duration::from_millis(2));
            Ok::<_, ()>(None::<()>)
        });
        assert!(matches!(busy, Ok(None)));
        assert!(locks.measure(|| Err::<Option<()>, _>(())).is_err());
        let mut metrics = AuditMetrics::default();
        let elapsed = metrics.record_slice(start, &locks);
        assert!(metrics.max_lock_acquire_ms >= 2);
        assert!(elapsed >= metrics.max_lock_acquire_ms);
        assert_eq!(metrics.max_lock_hold_ms, 0);
    }

    #[test]
    fn successful_acquisition_starts_hold_only_after_the_guard_is_returned() {
        let locks = SliceLocks::new(Instant::now());
        let start = Instant::now();
        let guard = locks
            .measure(|| {
                std::thread::sleep(Duration::from_millis(2));
                Ok::<_, ()>(Some(Instant::now()))
            })
            .expect("lock result")
            .expect("guard");
        let returned = *guard;
        assert!(guard._timer.acquired >= returned);
        drop(guard);
        assert!(locks.acquire.get() >= Duration::from_millis(2));
        assert!(locks.hold.get() <= returned.elapsed());
        assert!(locks.acquire.get() + locks.hold.get() <= start.elapsed());
    }

    #[test]
    fn release_time_is_charged_on_early_return_and_later_attempts_cannot_erase_it() {
        struct SlowDrop;
        impl Drop for SlowDrop {
            fn drop(&mut self) {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        fn fail(locks: &SliceLocks) -> Result<(), ()> {
            let _guard = locks.measure(|| Ok(Some(SlowDrop)))?;
            Err(())
        }
        let locks = SliceLocks::new(Instant::now());
        assert!(fail(&locks).is_err());
        let peak = locks.hold_ms();
        assert!(peak >= 2);
        drop(locks.measure(|| Ok::<_, ()>(Some(()))));
        assert!(locks.hold_ms() >= peak);
    }
}
