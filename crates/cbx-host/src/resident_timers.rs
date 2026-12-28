//! A single sleeping host thread multiplexes fixed timer slots without polling.
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Instant;

struct State<T, const N: usize> {
    slots: [Option<(Instant, T)>; N],
    stopping: bool,
}
struct Shared<T, const N: usize> {
    state: Mutex<State<T, N>>,
    changed: Condvar,
}

pub struct ResidentTimers<T, const N: usize> {
    shared: Arc<Shared<T, N>>,
    worker: Option<JoinHandle<()>>,
}

impl<T: Send + 'static, const N: usize> ResidentTimers<T, N> {
    pub fn start(
        output: mpsc::Sender<T>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                slots: std::array::from_fn(|_| None),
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
                    let next = state.slots.iter().flatten().map(|(at, _)| *at).min();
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
                    let ready: [Option<T>; N] = std::array::from_fn(|i| {
                        state.slots[i]
                            .take_if(|(at, _)| *at <= now)
                            .map(|(_, task)| task)
                    });
                    drop(state);
                    for task in ready.into_iter().flatten() {
                        if output.send(task).is_err() {
                            return;
                        }
                    }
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

    pub fn replace(&self, index: usize, task: Option<(Instant, T)>) {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = state.slots.iter().flatten().map(|(at, _)| *at).min();
        let old = std::mem::replace(&mut state.slots[index], task);
        let after = state.slots.iter().flatten().map(|(at, _)| *at).min();
        drop(state);
        if before != after {
            self.shared.changed.notify_one();
        }
        drop(old);
    }
}

impl<T, const N: usize> Drop for ResidentTimers<T, N> {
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
    use std::time::Duration;
    #[test]
    fn earliest_replaces_wait_and_shutdown_cancels_pending_slots() {
        let (tx, rx) = mpsc::channel();
        let (notify, woken) = mpsc::channel();
        let clock = ResidentTimers::<u8, 3>::start(
            tx,
            Arc::new(move || {
                let _ = notify.send(());
            }),
        )
        .unwrap();
        let later = Instant::now() + Duration::from_secs(60);
        clock.replace(0, Some((later, 0)));
        clock.replace(1, Some((later, 1)));
        clock.replace(1, None);
        clock.replace(2, Some((Instant::now(), 2)));
        woken.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(rx.try_recv(), Ok(2));
        clock.replace(0, Some((Instant::now(), 3)));
        assert_eq!(rx.recv_timeout(Duration::from_secs(3)), Ok(3));
        clock.replace(1, Some((later, 4)));
        drop(clock);
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }
}
