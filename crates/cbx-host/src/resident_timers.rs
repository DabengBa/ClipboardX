//! A single sleeping host thread multiplexes fixed timer slots without polling.
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

struct State<const N: usize> {
    slots: [Option<Instant>; N],
    ready: [Option<Instant>; N],
    stopping: bool,
}
struct Shared<const N: usize> {
    state: Mutex<State<N>>,
    changed: Condvar,
}

pub struct ResidentTimers<const N: usize> {
    shared: Arc<Shared<N>>,
    worker: Option<JoinHandle<()>>,
}

impl<const N: usize> ResidentTimers<N> {
    pub fn start(wake: Arc<dyn Fn() + Send + Sync>) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                slots: [None; N],
                ready: [None; N],
                stopping: false,
            }),
            changed: Condvar::new(),
        });
        let source = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("cbx-deadlines".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let mut state = source
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                while !state.stopping {
                    let next = state.slots.iter().flatten().copied().min();
                    let Some(at) = next else {
                        state = source
                            .changed
                            .wait(state)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        continue;
                    };
                    let now = Instant::now();
                    if at > now {
                        state = source
                            .changed
                            .wait_timeout(state, at - now)
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .0;
                        continue;
                    }
                    for index in 0..N {
                        if let Some(at) = state.slots[index].take_if(|at| *at <= now) {
                            state.ready[index] = Some(at);
                        }
                    }
                    drop(state);
                    wake();
                    state = source
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            })?;
        Ok(Self {
            shared,
            worker: Some(worker),
        })
    }

    /// The worker holds only deadlines. The consumer resolves slots into actions.
    pub fn take_ready(&self) -> [Option<Instant>; N] {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::replace(&mut state.ready, [None; N])
    }

    pub fn replace(&self, index: usize, task: Option<Instant>) {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = state.slots.iter().flatten().copied().min();
        state.ready[index] = None;
        state.slots[index] = task;
        let after = state.slots.iter().flatten().copied().min();
        drop(state);
        if before != after {
            self.shared.changed.notify_one();
        }
    }
}

impl<const N: usize> Drop for ResidentTimers<N> {
    fn drop(&mut self) {
        self.shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stopping = true;
        self.shared.changed.notify_one();
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            tracing::error!("resident deadline worker failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn replacements_cancel_already_signalled_slots() {
        let (notify, woken) = mpsc::channel();
        let clock = ResidentTimers::<3>::start(Arc::new(move || {
            let _ = notify.send(());
        }))
        .unwrap();
        let later = Instant::now() + Duration::from_secs(60);
        let now = Instant::now();
        clock.replace(0, Some(later));
        clock.replace(1, Some(now));
        woken.recv_timeout(Duration::from_secs(3)).unwrap();
        clock.replace(1, None);
        assert_eq!(clock.take_ready(), [None; 3]);
        clock.replace(2, Some(now));
        woken.recv_timeout(Duration::from_secs(3)).unwrap();
        clock.replace(2, Some(later));
        clock.replace(0, Some(now));
        woken.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(clock.take_ready(), [Some(now), None, None]);
        assert_eq!(clock.take_ready(), [None; 3]);
        drop(clock);
        assert_eq!(woken.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }
}
