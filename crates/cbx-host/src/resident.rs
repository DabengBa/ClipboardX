//! Resident edge-triggered inbox. Producers never own a shell handle or an executor.
use std::future::poll_fn;
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeReason {
    Background,
    Interaction,
}

#[derive(Default)]
struct State {
    pending: Option<WakeReason>,
    closed: bool,
    waiter: Option<Waker>,
}

/// One consumer per generation. Only the host owns the subscription lifetime.
#[derive(Default)]
pub struct ResidentInbox {
    inner: Arc<Mutex<State>>,
}

impl ResidentInbox {
    pub fn signal(&self, reason: WakeReason) -> Arc<dyn Fn() + Send + Sync> {
        let target = Arc::downgrade(&self.inner);
        Arc::new(move || {
            let Some(inner) = target.upgrade() else {
                return;
            };
            let wake = {
                let mut state = inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.closed || state.pending == Some(WakeReason::Interaction) {
                    return;
                }
                state.pending = Some(reason);
                state.waiter.take()
            };
            if let Some(wake) = wake {
                wake.wake();
            }
        })
    }

    pub fn close_handle(&self) -> impl Fn() + Send + Sync + 'static + use<> {
        let target = Arc::downgrade(&self.inner);
        move || {
            let Some(inner) = target.upgrade() else {
                return;
            };
            let wake = {
                let mut state = inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.closed = true;
                state.pending = None;
                state.waiter.take()
            };
            if let Some(wake) = wake {
                wake.wake();
            }
        }
    }

    /// Drain at most once per executor turn. Reentrant sends target the next turn.
    pub async fn run(&mut self, mut drain: impl FnMut(WakeReason)) {
        poll_fn(|cx| {
            let (reason, previous) = {
                let mut state = self
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.closed {
                    return Poll::Ready(());
                }
                (
                    state.pending.take(),
                    state.waiter.replace(cx.waker().clone()),
                )
            };
            drop(previous);
            if let Some(reason) = reason {
                drain(reason);
            }
            Poll::Pending
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Wake};

    #[derive(Default)]
    struct Counter(AtomicUsize);
    impl Wake for Counter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn burst_preserves_interaction_reentrant_delivery_and_shutdown() {
        let mut inbox = ResidentInbox::default();
        let background = inbox.signal(WakeReason::Background);
        let interaction = inbox.signal(WakeReason::Interaction);
        let close = inbox.close_handle();
        let count = Arc::new(Counter::default());
        let waker = Waker::from(count.clone());
        let mut cx = Context::from_waker(&waker);
        let mut seen = Vec::new();
        background();
        interaction();
        background();
        {
            let mut consumer = std::pin::pin!(inbox.run(|reason| {
                seen.push(reason);
                if seen.len() == 1 {
                    background();
                }
            }));
            assert!(consumer.as_mut().poll(&mut cx).is_pending());
            assert_eq!(count.0.load(Ordering::Relaxed), 1);
            assert!(consumer.as_mut().poll(&mut cx).is_pending());
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    for _ in 0..1000 {
                        background();
                    }
                });
            });
            assert_eq!(count.0.load(Ordering::Relaxed), 2);
            close();
            close();
            interaction();
            assert!(consumer.as_mut().poll(&mut cx).is_ready());
        }
        assert_eq!(seen, [WakeReason::Interaction, WakeReason::Background]);
        drop(inbox);
        background();
        assert_eq!(count.0.load(Ordering::Relaxed), 2);
    }
}
