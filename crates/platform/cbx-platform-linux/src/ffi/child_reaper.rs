//! Pure-safe bounded background child reaper preventing `<defunct>` zombie accumulation for
//! detached helper processes such as `wl-copy`.

use std::collections::VecDeque;
use std::io;
#[cfg(target_os = "linux")]
use std::process::Child;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

/// Decides whether a child handle can be dropped after a non-blocking `try_wait` result.
///
/// `EINTR` means `waitpid(WNOHANG)` was interrupted by a signal before checking the child;
/// dropping the handle would leak a `<defunct>` zombie, so keep it queued for the next pass.
pub(crate) fn should_drop_child_after_try_wait(result: &io::Result<Option<()>>) -> bool {
    match result {
        Ok(Some(())) => true,
        Ok(None) => false,
        Err(err) => err.kind() != io::ErrorKind::Interrupted,
    }
}

/// Synchronously kills and reaps `child`, retrying `wait()` across `EINTR`.
#[cfg(target_os = "linux")]
pub(crate) fn kill_and_reap_child_now(child: &mut Child) {
    let _ = child.kill();
    loop {
        match child.wait() {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            _ => break,
        }
    }
}

pub(crate) trait ReapableChild: Send + 'static {
    fn try_reap(&mut self) -> bool;
    fn kill_and_reap(&mut self);
}

#[cfg(target_os = "linux")]
impl ReapableChild for Child {
    fn try_reap(&mut self) -> bool {
        let outcome = self.try_wait().map(|status| status.map(|_| ()));
        should_drop_child_after_try_wait(&outcome)
    }

    fn kill_and_reap(&mut self) {
        kill_and_reap_child_now(self);
    }
}

struct ReaperState<C> {
    pending: VecDeque<C>,
    worker_running: bool,
}

/// Bounded, on-demand background child reaper preventing `<defunct>` zombie accumulation.
pub(crate) struct DetachedChildReaper<C: ReapableChild> {
    inner: Arc<(Mutex<ReaperState<C>>, Condvar)>,
    max_pending: usize,
    poll_interval: Duration,
}

impl<C: ReapableChild> DetachedChildReaper<C> {
    pub(crate) fn new(max_pending: usize, poll_interval: Duration) -> Self {
        Self {
            inner: Arc::new((
                Mutex::new(ReaperState {
                    pending: VecDeque::new(),
                    worker_running: false,
                }),
                Condvar::new(),
            )),
            max_pending: max_pending.max(1),
            poll_interval: poll_interval.max(Duration::from_millis(1)),
        }
    }

    pub(crate) fn enqueue(&self, mut child: C) {
        if child.try_reap() {
            return;
        }
        let mut evicted: Vec<C> = Vec::new();
        let mut should_spawn_worker = false;
        {
            let (lock, cvar) = &*self.inner;
            let Ok(mut state) = lock.lock() else {
                child.kill_and_reap();
                return;
            };
            state.pending.retain_mut(|existing| !existing.try_reap());
            while state.pending.len() >= self.max_pending {
                if let Some(oldest) = state.pending.pop_front() {
                    evicted.push(oldest);
                } else {
                    break;
                }
            }
            state.pending.push_back(child);
            if !state.worker_running {
                state.worker_running = true;
                should_spawn_worker = true;
            } else {
                cvar.notify_one();
            }
        }

        if should_spawn_worker {
            let shared = Arc::clone(&self.inner);
            let poll_interval = self.poll_interval;
            let spawned = thread::Builder::new()
                .name("cbx-wl-copy-reaper".to_owned())
                .spawn(move || {
                    let (lock, cvar) = &*shared;
                    let Ok(mut state) = lock.lock() else {
                        return;
                    };
                    loop {
                        state.pending.retain_mut(|c| !c.try_reap());
                        if state.pending.is_empty() {
                            state.worker_running = false;
                            return;
                        }
                        let Ok((next_state, _)) = cvar.wait_timeout(state, poll_interval) else {
                            return;
                        };
                        state = next_state;
                    }
                });
            if spawned.is_err()
                && let Ok(mut state) = self.inner.0.lock()
            {
                state.pending.retain_mut(|c| !c.try_reap());
                state.worker_running = false;
            }
        }

        // Reap evicted oldest children outside the mutex so waitpid never blocks new callers.
        for mut old in evicted {
            old.kill_and_reap();
        }
    }

    #[cfg(test)]
    pub(crate) fn pending_len(&self) -> usize {
        self.inner
            .0
            .lock()
            .map(|state| state.pending.len())
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn is_worker_running(&self) -> bool {
        self.inner
            .0
            .lock()
            .map(|state| state.worker_running)
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;

    use super::*;

    struct MockReapChild {
        polls_until_exit: usize,
        exited: Arc<AtomicBool>,
        reaped: Arc<AtomicBool>,
        killed: Arc<AtomicBool>,
        reap_counter: Arc<AtomicUsize>,
    }

    impl MockReapChild {
        fn new(
            polls_until_exit: usize,
            reap_counter: Arc<AtomicUsize>,
        ) -> (Self, Arc<AtomicBool>, Arc<AtomicBool>, Arc<AtomicBool>) {
            let exited = Arc::new(AtomicBool::new(polls_until_exit == 0));
            let reaped = Arc::new(AtomicBool::new(false));
            let killed = Arc::new(AtomicBool::new(false));
            (
                Self {
                    polls_until_exit,
                    exited: Arc::clone(&exited),
                    reaped: Arc::clone(&reaped),
                    killed: Arc::clone(&killed),
                    reap_counter,
                },
                exited,
                reaped,
                killed,
            )
        }
    }

    impl ReapableChild for MockReapChild {
        fn try_reap(&mut self) -> bool {
            if self.polls_until_exit > 0 {
                self.polls_until_exit -= 1;
            }
            if self.polls_until_exit == 0 || self.exited.load(Ordering::Acquire) {
                self.exited.store(true, Ordering::Release);
                if !self.reaped.swap(true, Ordering::AcqRel) {
                    self.reap_counter.fetch_add(1, Ordering::AcqRel);
                }
                true
            } else {
                false
            }
        }

        fn kill_and_reap(&mut self) {
            self.killed.store(true, Ordering::Release);
            self.exited.store(true, Ordering::Release);
            if !self.reaped.swap(true, Ordering::AcqRel) {
                self.reap_counter.fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    #[test]
    fn counterexample_wl_copy_try_wait_eintr_never_drops_unreaped_child() {
        let interrupted: io::Result<Option<()>> = Err(io::Error::from(io::ErrorKind::Interrupted));
        assert!(
            !should_drop_child_after_try_wait(&interrupted),
            "EINTR from waitpid(WNOHANG) must keep child queued rather than leaking a zombie"
        );
        assert!(!should_drop_child_after_try_wait(&Ok(None)));
        assert!(should_drop_child_after_try_wait(&Ok(Some(()))));
        let other_err: io::Result<Option<()>> = Err(io::Error::from(io::ErrorKind::NotFound));
        assert!(should_drop_child_after_try_wait(&other_err));

        struct EintrThenExitChild {
            eintr_left: usize,
            reaped: Arc<AtomicBool>,
        }
        impl ReapableChild for EintrThenExitChild {
            fn try_reap(&mut self) -> bool {
                let res: io::Result<Option<()>> = if self.eintr_left > 0 {
                    self.eintr_left -= 1;
                    Err(io::Error::from(io::ErrorKind::Interrupted))
                } else {
                    self.reaped.store(true, Ordering::Release);
                    Ok(Some(()))
                };
                should_drop_child_after_try_wait(&res)
            }
            fn kill_and_reap(&mut self) {
                self.reaped.store(true, Ordering::Release);
            }
        }

        let reaper = DetachedChildReaper::new(2, Duration::from_millis(3));
        let reaped = Arc::new(AtomicBool::new(false));
        reaper.enqueue(EintrThenExitChild {
            eintr_left: 2,
            reaped: Arc::clone(&reaped),
        });
        assert!(
            !reaped.load(Ordering::Acquire),
            "first EINTR probe must not treat the child as reaped"
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while (reaper.pending_len() > 0 || reaper.is_worker_running()) && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            reaped.load(Ordering::Acquire),
            "child must be retained across EINTR and reaped once it exits"
        );
        assert_eq!(reaper.pending_len(), 0);
        assert!(!reaper.is_worker_running());
    }

    #[test]
    fn property_try_wait_reap_classifier_preserves_running_and_interrupted_children() {
        let error_kinds = [
            io::ErrorKind::Interrupted,
            io::ErrorKind::NotFound,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::InvalidInput,
            io::ErrorKind::Other,
        ];
        assert!(!should_drop_child_after_try_wait(&Ok(None)));
        assert!(should_drop_child_after_try_wait(&Ok(Some(()))));
        for kind in error_kinds {
            let res: io::Result<Option<()>> = Err(io::Error::from(kind));
            assert_eq!(
                should_drop_child_after_try_wait(&res),
                kind != io::ErrorKind::Interrupted,
                "unexpected reap decision for error kind {kind:?}"
            );
        }
    }

    #[test]
    fn counterexample_detached_wl_copy_reaper_reaps_delayed_children_and_evicts_overflow() {
        let reaper = DetachedChildReaper::new(2, Duration::from_millis(5));
        let reaped_total = Arc::new(AtomicUsize::new(0));

        let (done_now, _, reaped_now, killed_now) =
            MockReapChild::new(0, Arc::clone(&reaped_total));
        reaper.enqueue(done_now);
        assert!(reaped_now.load(Ordering::Acquire));
        assert!(!killed_now.load(Ordering::Acquire));
        assert_eq!(reaper.pending_len(), 0);
        assert!(!reaper.is_worker_running());

        let (c1, _e1, r1, k1) = MockReapChild::new(usize::MAX, Arc::clone(&reaped_total));
        let (c2, e2, r2, k2) = MockReapChild::new(usize::MAX, Arc::clone(&reaped_total));
        let (c3, e3, r3, k3) = MockReapChild::new(usize::MAX, Arc::clone(&reaped_total));
        reaper.enqueue(c1);
        reaper.enqueue(c2);
        reaper.enqueue(c3);

        assert!(k1.load(Ordering::Acquire));
        assert!(r1.load(Ordering::Acquire));
        assert!(!k2.load(Ordering::Acquire));
        assert!(!k3.load(Ordering::Acquire));
        assert!(reaper.pending_len() <= 2);

        e2.store(true, Ordering::Release);
        e3.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(2);
        while (reaper.pending_len() > 0 || reaper.is_worker_running()) && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(r2.load(Ordering::Acquire));
        assert!(r3.load(Ordering::Acquire));
        assert_eq!(reaper.pending_len(), 0);
        assert!(!reaper.is_worker_running());
        assert_eq!(reaped_total.load(Ordering::Acquire), 4);
    }

    #[test]
    fn property_detached_wl_copy_reaper_bounds_pending_and_reaps_all_children() {
        let reaper = DetachedChildReaper::new(4, Duration::from_millis(3));
        let reaped_total = Arc::new(AtomicUsize::new(0));
        let mut seed: u64 = 0x2026_1213_CAFE_BEEF;
        let total_children = 32usize;

        for _ in 0..total_children {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let polls = (seed as usize) % 6;
            let (child, _, _, _) = MockReapChild::new(polls, Arc::clone(&reaped_total));
            reaper.enqueue(child);
            assert!(reaper.pending_len() <= 4);
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        while (reaper.pending_len() > 0 || reaper.is_worker_running()) && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(reaper.pending_len(), 0);
        assert!(!reaper.is_worker_running());
        assert_eq!(reaped_total.load(Ordering::Acquire), total_children);
    }
}
