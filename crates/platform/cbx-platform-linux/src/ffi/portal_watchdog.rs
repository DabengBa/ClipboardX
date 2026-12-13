//! Pure-safe RAII deadline watchdog for cancelling blocking XDG Desktop Portal D-Bus waits.
//!
//! Transitions atomically between `Armed`, `Cancelled`, and `TimedOut` under a short-lived mutex
//! and always invokes the timeout interrupt callback strictly outside the lock so blocking D-Bus
//! teardown RPCs never stall `was_timed_out()` or `disarm()` callers.

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
enum WatchdogState {
    Armed,
    Cancelled,
    TimedOut,
}

/// RAII deadline watchdog that interrupts a blocking portal wait if `timeout` elapses before
/// `disarm()` / drop, waking immediately without waiting for `timeout` on normal completion.
pub(crate) struct PortalWaitWatchdog {
    state: Arc<(Mutex<WatchdogState>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl PortalWaitWatchdog {
    pub(crate) fn arm(timeout: Duration, on_timeout: impl FnOnce() + Send + 'static) -> Self {
        let state = Arc::new((Mutex::new(WatchdogState::Armed), Condvar::new()));
        let st_bg = Arc::clone(&state);
        let handle = thread::Builder::new()
            .name("cbx-portal-watchdog".to_owned())
            .spawn(move || {
                let should_fire = {
                    let (lock, cvar) = &*st_bg;
                    match lock.lock() {
                        Ok(guard) => match cvar
                            .wait_timeout_while(guard, timeout, |s| *s == WatchdogState::Armed)
                        {
                            Ok((mut st, _)) if *st == WatchdogState::Armed => {
                                *st = WatchdogState::TimedOut;
                                true
                            }
                            _ => false,
                        },
                        Err(_) => false,
                    }
                };
                if should_fire {
                    on_timeout();
                }
            })
            .ok();
        Self { state, handle }
    }

    /// Cancels the watchdog and joins its worker thread. Returns `true` iff cancellation beat the
    /// deadline so `on_timeout` is guaranteed never to run; `false` means timeout already won.
    pub(crate) fn disarm(&mut self) -> bool {
        let cancelled = {
            let (lock, cvar) = &*self.state;
            match lock.lock() {
                Ok(mut st) => {
                    if *st == WatchdogState::Armed {
                        *st = WatchdogState::Cancelled;
                        cvar.notify_all();
                        true
                    } else {
                        *st == WatchdogState::Cancelled
                    }
                }
                Err(_) => false,
            }
        };
        if let Some(handle) = self.handle.take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
        cancelled
    }

    #[cfg(test)]
    pub(crate) fn was_timed_out(&self) -> bool {
        self.state
            .0
            .lock()
            .is_ok_and(|st| *st == WatchdogState::TimedOut)
    }
}

impl Drop for PortalWaitWatchdog {
    fn drop(&mut self) {
        let _ = self.disarm();
    }
}
