use std::sync::{Arc, Mutex, Weak};

type Poll<E> = Mutex<Box<dyn FnMut() -> Result<(), E> + Send>>;

/// Only the UI owns the session. Detach never waits for a synchronous UI callback.
pub(crate) struct FrameSession<E> {
    lifetime: Arc<()>,
    monitor: Arc<Poll<E>>,
}

pub(crate) struct FrameWaiter<E> {
    lifetime: Weak<()>,
    monitor: Weak<Poll<E>>,
}

impl<E> FrameSession<E> {
    pub(crate) fn new(
        lifetime: Arc<()>,
        monitor: impl FnMut() -> Result<(), E> + Send + 'static,
    ) -> Self {
        Self {
            lifetime,
            monitor: Arc::new(Mutex::new(Box::new(monitor))),
        }
    }

    pub(crate) fn waiter(&self) -> FrameWaiter<E> {
        FrameWaiter {
            lifetime: Arc::downgrade(&self.lifetime),
            monitor: Arc::downgrade(&self.monitor),
        }
    }
}

impl<E> FrameWaiter<E> {
    pub(crate) fn active(&self) -> bool {
        self.lifetime.strong_count() != 0
    }

    /// Hold the device only during polling, never across a wait for display refresh.
    pub(crate) fn poll(&mut self) -> Option<Result<(), E>> {
        let monitor = self.monitor.upgrade()?;
        let mut callback = monitor.lock().ok()?;
        if !self.active() {
            return None;
        }
        let result = callback();
        self.active().then_some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalled_waiter_does_not_retain_the_device() {
        let device = Arc::new(());
        let witness = Arc::downgrade(&device);
        let session = FrameSession::new(Arc::new(()), move || {
            assert_eq!(Arc::strong_count(&device), 1);
            Ok::<_, ()>(())
        });
        let mut waiter = session.waiter();
        assert_eq!(waiter.poll(), Some(Ok(())));
        drop(session);
        assert!(witness.upgrade().is_none());
        let next = FrameSession::new(Arc::new(()), || Err("lost"));
        assert_eq!(waiter.poll(), None);
        assert_eq!(next.waiter().poll(), Some(Err("lost")));
    }

    #[test]
    fn detach_during_recovery_suppresses_the_retired_frame() {
        let (entered, ready) = std::sync::mpsc::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        let session = FrameSession::new(Arc::new(()), move || {
            entered.send(()).unwrap();
            paused.recv().unwrap();
            Ok::<_, ()>(())
        });
        let mut waiter = session.waiter();
        let worker = std::thread::spawn(move || waiter.poll());
        ready.recv().unwrap();
        drop(session);
        resume.send(()).unwrap();
        assert_eq!(worker.join().unwrap(), None);
    }
}
