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
