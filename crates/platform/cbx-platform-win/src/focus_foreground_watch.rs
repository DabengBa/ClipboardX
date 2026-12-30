//! Foreground and window lifetime events share a single message loop.
use std::sync::Mutex;
use std::time::Instant;

use cbx_domain::PlatformError;
use cbx_platform_shared::{ForegroundChange, ForegroundChangeSink};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    CHILDID_SELF, EVENT_OBJECT_DESTROY, EVENT_SYSTEM_FOREGROUND, OBJID_WINDOW,
    WINEVENT_OUTOFCONTEXT,
};

use crate::ffi::event_thread::{EventThread, occurred_at};

static SINK: Mutex<Option<ForegroundChangeSink>> = Mutex::new(None);
static WATCHER: Mutex<Option<EventThread>> = Mutex::new(None);

/// Installs, replaces or removes the foreground-change sink.
pub(super) fn watch(sink: Option<ForegroundChangeSink>) -> bool {
    let start = sink.is_some();
    if let Ok(mut slot) = SINK.lock() {
        *slot = sink;
    }
    let Ok(mut watcher) = WATCHER.lock() else {
        return false;
    };
    if !start {
        *watcher = None;
        return true;
    }
    if watcher.is_none() {
        match EventThread::start("clipboardx-foreground-watch", install, drop) {
            Ok(thread) => *watcher = Some(thread),
            Err(err) => {
                tracing::warn!(error = %err, "foreground change events are unavailable");
                return false;
            }
        }
    }
    true
}

struct Hook(HWINEVENTHOOK);

impl Hook {
    fn new(event: u32) -> Result<Self, PlatformError> {
        // SAFETY: This thread pumps events and owns the hook until shutdown.
        let hook = unsafe {
            SetWinEventHook(
                event,
                event,
                None,
                Some(on_event),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        if hook.0.is_null() {
            return Err(PlatformError::window(format!(
                "SetWinEventHook({event}) failed"
            )));
        }
        Ok(Self(hook))
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        // SAFETY: The installing thread drops each handle once, including partial setup.
        unsafe {
            let _ = UnhookWinEvent(self.0);
        }
    }
}

fn install() -> Result<[Hook; 2], PlatformError> {
    Ok([
        Hook::new(EVENT_OBJECT_DESTROY)?,
        Hook::new(EVENT_SYSTEM_FOREGROUND)?,
    ])
}

fn is_window_destroy(event: u32, object: i32, child: i32) -> bool {
    event == EVENT_OBJECT_DESTROY && object == OBJID_WINDOW.0 && child == CHILDID_SELF as i32
}

unsafe extern "system" fn on_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _thread: u32,
    event_time_ms: u32,
) {
    if event != EVENT_SYSTEM_FOREGROUND {
        if is_window_destroy(event, object, child) && !hwnd.0.is_null() {
            // A destroyed handle cannot be queried for its previous owner.
            crate::ffi::foreground_target::destroyed(hwnd);
        }
        return;
    }
    let Some(sink) = SINK.lock().ok().and_then(|slot| slot.clone()) else {
        return;
    };
    let now = Instant::now();
    let owner = crate::ffi::foreground_target::Target::read(hwnd);
    let own_process = owner.is_some_and(|target| target.process == std::process::id());
    let window = owner.and_then(crate::ffi::foreground_target::remember);
    sink(ForegroundChange {
        occurred_at: occurred_at(event_time_ms, now),
        window,
        own_process,
    });
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn watcher_starts_with_a_sink_and_stops_without_one() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let sink: ForegroundChangeSink = Arc::new(move |_| {
            seen.fetch_add(1, Ordering::Relaxed);
        });
        assert!(watch(Some(sink)));
        assert!(WATCHER.lock().is_ok_and(|w| w.is_some()));
        assert!(watch(None));
        assert!(WATCHER.lock().is_ok_and(|w| w.is_none()));
    }

    #[test]
    fn child_and_accessibility_object_changes_do_not_retire_the_window() {
        assert!(is_window_destroy(EVENT_OBJECT_DESTROY, 0, 0));
        assert!(!is_window_destroy(EVENT_OBJECT_DESTROY, 0, 1));
        assert!(!is_window_destroy(EVENT_OBJECT_DESTROY, -4, 0));
        assert!(!is_window_destroy(EVENT_SYSTEM_FOREGROUND, 0, 0));
    }
}
