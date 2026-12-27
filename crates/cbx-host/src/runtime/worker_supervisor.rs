//! Unified supervised worker primitives for single-process and GUI background tasks.
//!
//! Centralizes named thread spawning, compile-time mandatory spawn-error handling
//! ([`spawn_tracked_task`]), and self-healing message-driven actors ([`SelfHealingActor`]) with
//! fail-closed preconditions and idle-heartbeat respawn so background subsystems never stay
//! silently dead after transient `EAGAIN` thread creation failures.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::thread;

/// Standard OS thread spawner used by all supervised background tasks in `cbx-app`.
pub fn spawn_named_worker(name: &str, task: Box<dyn FnOnce() + Send>) -> std::io::Result<()> {
    thread::Builder::new()
        .name(name.to_owned())
        .spawn(task)
        .map(|_| ())
}

/// Spawns a one-shot background task while enforcing explicit `on_spawn_err` recovery at compile
/// time so UI states such as `Checking` or `Downloading` can never stall on thread spawn failure.
pub fn spawn_tracked_task<F, E>(name: &str, task: F, on_spawn_err: E) -> bool
where
    F: FnOnce() + Send + 'static,
    E: FnOnce(std::io::Error),
{
    spawn_tracked_task_with(
        name,
        task,
        |boxed| spawn_named_worker(name, boxed),
        on_spawn_err,
    )
}

pub fn spawn_tracked_task_with<F, S, E>(
    name: &str,
    task: F,
    spawn_worker: S,
    on_spawn_err: E,
) -> bool
where
    F: FnOnce() + Send + 'static,
    S: FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    E: FnOnce(std::io::Error),
{
    match spawn_worker(Box::new(task)) {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(worker = name, error = %err, "failed to spawn tracked background task");
            on_spawn_err(err);
            false
        }
    }
}

/// Non-owning notification handle back to a [`SelfHealingActor`] that never prevents clean
/// channel disconnection when the owning actor handle is dropped.
pub struct ActorWeakSender<Msg> {
    tx: Weak<Mutex<Option<Sender<Msg>>>>,
}

impl<Msg> Clone for ActorWeakSender<Msg> {
    fn clone(&self) -> Self {
        Self {
            tx: Weak::clone(&self.tx),
        }
    }
}

impl<Msg> Default for ActorWeakSender<Msg> {
    fn default() -> Self {
        Self { tx: Weak::new() }
    }
}

impl<Msg: Send + 'static> ActorWeakSender<Msg> {
    pub fn try_send(&self, msg: Msg) -> bool {
        let Some(tx_arc) = self.tx.upgrade() else {
            return false;
        };
        let Ok(slot) = tx_arc.lock() else {
            return false;
        };
        slot.as_ref().is_some_and(|tx| tx.send(msg).is_ok())
    }
}

/// Self-healing supervisor handle for a long-lived channel-backed background worker thread.
///
/// Tracks `needs_respawn` atomically so idle UI heartbeats can check health in O(1) without
/// locking and automatically respawn the worker once OS thread quota recovers, while
/// [`Self::ensure_running`] provides a fail-closed gate for security-critical callers.
#[derive(Default)]
struct WorkerLifecycle {
    closed: bool,
    completion: Option<Receiver<()>>,
}

pub struct SelfHealingActor<Msg, Deps> {
    deps: Arc<Mutex<Option<Deps>>>,
    tx: Arc<Mutex<Option<Sender<Msg>>>>,
    needs_respawn: Arc<AtomicBool>,
    lifecycle: Arc<Mutex<WorkerLifecycle>>,
}

impl<Msg, Deps> Clone for SelfHealingActor<Msg, Deps> {
    fn clone(&self) -> Self {
        Self {
            deps: Arc::clone(&self.deps),
            tx: Arc::clone(&self.tx),
            needs_respawn: Arc::clone(&self.needs_respawn),
            lifecycle: Arc::clone(&self.lifecycle),
        }
    }
}

impl<Msg, Deps> Default for SelfHealingActor<Msg, Deps> {
    fn default() -> Self {
        Self {
            deps: Arc::new(Mutex::new(None)),
            tx: Arc::new(Mutex::new(None)),
            needs_respawn: Arc::new(AtomicBool::new(false)),
            lifecycle: Arc::new(Mutex::new(WorkerLifecycle::default())),
        }
    }
}

impl<Msg, Deps> SelfHealingActor<Msg, Deps>
where
    Msg: Send + 'static,
    Deps: Clone + Send + 'static,
{
    pub fn new_unattached() -> Self {
        Self::default()
    }

    /// Returns `true` when the actor has attached dependencies but its worker thread is not
    /// currently running and should be respawned by an idle heartbeat or next signal.
    pub fn needs_respawn(&self) -> bool {
        self.needs_respawn.load(Ordering::Acquire)
    }

    /// Returns a non-owning weak notification handle back to this actor.
    pub fn weak_sender(&self) -> ActorWeakSender<Msg> {
        ActorWeakSender {
            tx: Arc::downgrade(&self.tx),
        }
    }

    /// Stores dependencies without creating an idle worker.
    pub fn attach(&self, deps: Deps) {
        if let Ok(state) = self.lifecycle.lock()
            && !state.closed
            && let Ok(mut slot) = self.deps.lock()
        {
            *slot = Some(deps);
        }
    }

    /// Closes admission and wakes the actor by disconnecting the last sender.
    pub fn close(&self) {
        let mut state = self
            .lifecycle
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.closed = true;
        if let Ok(mut slot) = self.tx.lock() {
            slot.take();
        }
        self.needs_respawn.store(false, Ordering::Release);
    }

    pub fn wait_until_stopped(&self) {
        self.close();
        let completion = self
            .lifecycle
            .lock()
            .ok()
            .and_then(|mut state| state.completion.take());
        if let Some(completion) = completion {
            let _ = completion.recv();
        }
    }

    /// Wakes a running worker without ever spawning it.
    pub fn send_existing(&self, msg: Msg) -> bool {
        self.weak_sender().try_send(msg)
    }

    pub fn attach_and_start<L, E>(&self, name: &str, deps: Deps, run_loop: L, on_err: E)
    where
        L: FnOnce(Deps, Receiver<Msg>) + Send + 'static,
        E: FnOnce(&Deps, &std::io::Error),
    {
        self.attach_and_start_with(
            deps,
            run_loop,
            |boxed| spawn_named_worker(name, boxed),
            on_err,
        );
    }

    pub fn attach_and_start_with<L, S, E>(
        &self,
        deps: Deps,
        run_loop: L,
        spawn_worker: S,
        on_err: E,
    ) where
        L: FnOnce(Deps, Receiver<Msg>) + Send + 'static,
        S: FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
        E: FnOnce(&Deps, &std::io::Error),
    {
        let Ok(mut lifecycle) = self.lifecycle.lock() else {
            return;
        };
        if lifecycle.closed {
            return;
        }
        if let Ok(mut slot) = self.deps.lock() {
            *slot = Some(deps.clone());
        }
        let (tx, rx) = mpsc::channel();
        let deps_for_thread = deps.clone();
        match spawn_observed_worker(&mut lifecycle, spawn_worker, move || {
            run_loop(deps_for_thread, rx)
        }) {
            Ok(()) => {
                if let Ok(mut slot) = self.tx.lock() {
                    *slot = Some(tx);
                }
                self.needs_respawn.store(false, Ordering::Release);
            }
            Err(err) => {
                self.needs_respawn.store(true, Ordering::Release);
                on_err(&deps, &err);
            }
        }
    }

    pub fn ensure_running<L>(&self, name: &str, run_loop: L) -> Result<(), std::io::Error>
    where
        L: FnOnce(Deps, Receiver<Msg>) + Send + 'static,
    {
        self.ensure_running_with(run_loop, |boxed| spawn_named_worker(name, boxed))
    }

    pub fn ensure_running_with<L, S>(
        &self,
        run_loop: L,
        spawn_worker: S,
    ) -> Result<(), std::io::Error>
    where
        L: FnOnce(Deps, Receiver<Msg>) + Send + 'static,
        S: FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    {
        let mut lifecycle = self
            .lifecycle
            .lock()
            .map_err(|_| std::io::Error::other("actor lifecycle poisoned"))?;
        if lifecycle.closed {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "supervised actor closed",
            ));
        }
        let mut slot = self
            .tx
            .lock()
            .map_err(|_| std::io::Error::other("actor lock poisoned"))?;
        if slot.is_some() {
            return Ok(());
        }
        let Some(deps) = self.deps.lock().ok().and_then(|g| g.clone()) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "supervised actor not attached",
            ));
        };
        let (tx, rx) = mpsc::channel();
        spawn_observed_worker(&mut lifecycle, spawn_worker, move || run_loop(deps, rx))?;
        *slot = Some(tx);
        self.needs_respawn.store(false, Ordering::Release);
        Ok(())
    }

    pub fn send<L, E>(&self, name: &str, msg: Msg, run_loop: L, on_err: E) -> bool
    where
        L: FnOnce(Deps, Receiver<Msg>) + Send + 'static,
        E: FnOnce(&Deps, &std::io::Error),
    {
        self.send_with(
            msg,
            run_loop,
            |boxed| spawn_named_worker(name, boxed),
            on_err,
        )
    }

    pub fn send_with<L, S, E>(&self, msg: Msg, run_loop: L, spawn_worker: S, on_err: E) -> bool
    where
        L: FnOnce(Deps, Receiver<Msg>) + Send + 'static,
        S: FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
        E: FnOnce(&Deps, &std::io::Error),
    {
        let Ok(mut lifecycle) = self.lifecycle.lock() else {
            return false;
        };
        if lifecycle.closed {
            return false;
        }
        let mut msg = Some(msg);
        if let Ok(mut slot) = self.tx.lock()
            && let Some(existing) = slot.as_ref()
            && let Some(pending) = msg.take()
        {
            match existing.send(pending) {
                Ok(()) => return true,
                Err(rejected) => {
                    msg = Some(rejected.0);
                    *slot = None;
                    self.needs_respawn.store(true, Ordering::Release);
                }
            }
        }
        let Some(pending) = msg.take() else {
            return false;
        };
        let Some(deps) = self.deps.lock().ok().and_then(|g| g.clone()) else {
            return false;
        };
        let (tx, rx) = mpsc::channel();
        let deps_for_thread = deps.clone();
        match spawn_observed_worker(&mut lifecycle, spawn_worker, move || {
            run_loop(deps_for_thread, rx)
        }) {
            Ok(()) => {
                let delivered = tx.send(pending).is_ok();
                if delivered {
                    if let Ok(mut slot) = self.tx.lock() {
                        *slot = Some(tx);
                    }
                    self.needs_respawn.store(false, Ordering::Release);
                } else {
                    self.needs_respawn.store(true, Ordering::Release);
                }
                delivered
            }
            Err(err) => {
                self.needs_respawn.store(true, Ordering::Release);
                on_err(&deps, &err);
                false
            }
        }
    }

    /// Attempts to respawn the actor during idle health polling when a previous spawn failed.
    /// Returns `true` when a newly respawned worker thread was successfully started.
    pub fn poll_health<L>(&self, name: &str, run_loop: L) -> bool
    where
        L: FnOnce(Deps, Receiver<Msg>) + Send + 'static,
    {
        self.poll_health_with(run_loop, |boxed| spawn_named_worker(name, boxed))
    }

    pub fn poll_health_with<L, S>(&self, run_loop: L, spawn_worker: S) -> bool
    where
        L: FnOnce(Deps, Receiver<Msg>) + Send + 'static,
        S: FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    {
        let Ok(mut lifecycle) = self.lifecycle.lock() else {
            return false;
        };
        if lifecycle.closed {
            return false;
        }
        if !self.needs_respawn.load(Ordering::Acquire) {
            return false;
        }
        let Ok(mut slot) = self.tx.lock() else {
            return false;
        };
        if slot.is_some() {
            self.needs_respawn.store(false, Ordering::Release);
            return false;
        }
        let Some(deps) = self.deps.lock().ok().and_then(|g| g.clone()) else {
            return false;
        };
        let (tx, rx) = mpsc::channel();
        match spawn_observed_worker(&mut lifecycle, spawn_worker, move || run_loop(deps, rx)) {
            Ok(()) => {
                *slot = Some(tx);
                self.needs_respawn.store(false, Ordering::Release);
                true
            }
            Err(_) => false,
        }
    }

    #[cfg(test)]
    pub fn is_running(&self) -> bool {
        self.tx.lock().is_ok_and(|slot| slot.is_some())
    }
}

fn spawn_observed_worker(
    lifecycle: &mut WorkerLifecycle,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    run: impl FnOnce() + Send + 'static,
) -> std::io::Result<()> {
    let (done, completion) = mpsc::channel();
    spawn(Box::new(move || {
        let _completion_guard = done;
        run();
    }))?;
    lifecycle.completion = Some(completion);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn closing_supervisor_disables_signal_and_heartbeat_respawn() {
        let actor = SelfHealingActor::<u32, ()>::new_unattached();
        let (exited, wait_exited) = mpsc::channel();
        actor.attach_and_start(
            "test-close-supervisor",
            (),
            move |(), receiver| {
                while receiver.recv().is_ok() {}
                let _ = exited.send(());
            },
            |_, err| panic!("worker failed to start: {err}"),
        );
        let weak = actor.weak_sender();
        assert!(weak.try_send(1));
        actor.close();
        actor.close();
        actor.wait_until_stopped();
        assert!(
            wait_exited
                .recv_timeout(std::time::Duration::from_secs(1))
                .is_ok()
        );
        assert!(!weak.try_send(2));
        assert!(!actor.needs_respawn());
        assert!(!actor.poll_health("test-close-supervisor", |(), _| unreachable!()));
        assert!(
            actor
                .ensure_running("test-close-supervisor", |(), _| unreachable!())
                .is_err()
        );
    }

    #[test]
    fn counterexample_self_healing_actor_recovers_via_idle_poll_without_external_signals() {
        let actor: SelfHealingActor<u32, Arc<AtomicUsize>> = SelfHealingActor::new_unattached();
        let started_count = Arc::new(AtomicUsize::new(0));
        let err_count = Arc::new(AtomicUsize::new(0));
        let err_ref = Arc::clone(&err_count);

        actor.attach_and_start_with(
            Arc::clone(&started_count),
            |counter, rx| {
                counter.fetch_add(1, Ordering::AcqRel);
                let _ = rx.recv();
            },
            |_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "EAGAIN",
                ))
            },
            move |_, _| {
                err_ref.fetch_add(1, Ordering::AcqRel);
            },
        );
        assert!(actor.needs_respawn());
        assert!(!actor.is_running());
        assert_eq!(err_count.load(Ordering::Acquire), 1);

        // Persistent EAGAIN during idle poll keeps needs_respawn armed.
        assert!(!actor.poll_health_with(
            |counter, rx| {
                counter.fetch_add(1, Ordering::AcqRel);
                let _ = rx.recv();
            },
            |_| Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "EAGAIN"
            )),
        ));
        assert!(actor.needs_respawn());

        // Once EAGAIN clears, idle poll respawns the actor without needing a user signal.
        let (done_tx, done_rx) = mpsc::channel();
        assert!(
            actor.poll_health("test-self-heal-actor", move |counter, rx| {
                counter.fetch_add(1, Ordering::AcqRel);
                let _ = done_tx.send(());
                let _ = rx.recv();
            })
        );
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .is_ok()
        );
        assert!(!actor.needs_respawn());
        assert!(actor.is_running());
        assert_eq!(started_count.load(Ordering::Acquire), 1);
    }

    #[test]
    fn counterexample_spawn_tracked_task_invokes_error_handler_on_eagain() {
        let saw_err = Arc::new(AtomicBool::new(false));
        let saw_err_ref = Arc::clone(&saw_err);
        let ok = spawn_tracked_task_with(
            "test-tracked-task",
            || unreachable!("task must not run when spawn fails"),
            |_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "EAGAIN",
                ))
            },
            move |err| {
                assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
                saw_err_ref.store(true, Ordering::Release);
            },
        );
        assert!(!ok);
        assert!(saw_err.load(Ordering::Acquire));
    }
}
