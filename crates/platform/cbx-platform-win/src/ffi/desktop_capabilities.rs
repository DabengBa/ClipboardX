//! Windows desktop capability hints received by the existing desktop lifecycle HWND.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use cbx_domain::PlatformError;
use cbx_platform_shared::{DesktopCapabilityChangeSink, DesktopCapabilitySubscription};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::UI::WindowsAndMessaging::{
    PBT_APMRESUMEAUTOMATIC, WM_POWERBROADCAST, WM_WTSSESSION_CHANGE, WTS_CONSOLE_CONNECT,
    WTS_CONSOLE_DISCONNECT, WTS_REMOTE_CONNECT, WTS_REMOTE_DISCONNECT, WTS_SESSION_LOCK,
    WTS_SESSION_LOGOFF, WTS_SESSION_LOGON, WTS_SESSION_REMOTE_CONTROL, WTS_SESSION_UNLOCK,
};

static RESERVED: AtomicBool = AtomicBool::new(false);
static REGISTERED_WINDOW: AtomicUsize = AtomicUsize::new(0);
static SINK: Mutex<Option<DesktopCapabilityChangeSink>> = Mutex::new(None);

pub(crate) fn watch(
    hwnd: HWND,
    sink: DesktopCapabilityChangeSink,
) -> Result<DesktopCapabilitySubscription, PlatformError> {
    if RESERVED.swap(true, Ordering::AcqRel) {
        return Err(PlatformError::window(
            "desktop capability watcher is already registered",
        ));
    }
    let hwnd_raw = hwnd.0 as usize;
    let subscription = DesktopCapabilitySubscription::new(move || {
        if let Ok(mut slot) = SINK.lock() {
            *slot = None;
        }
        unregister(HWND(hwnd_raw as *mut _));
        RESERVED.store(false, Ordering::Release);
    });

    // SAFETY: The caller provides an existing top-level desktop lifecycle window. Request events
    // for the app's own session only and pair this call with native unregister on cleanup.
    if let Err(error) = unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) } {
        RESERVED.store(false, Ordering::Release);
        return Err(PlatformError::window(format!(
            "register desktop session notifications: {error}"
        )));
    }
    REGISTERED_WINDOW.store(hwnd_raw, Ordering::Release);
    let Ok(mut slot) = SINK.lock() else {
        unregister(hwnd);
        RESERVED.store(false, Ordering::Release);
        return Err(PlatformError::window(
            "desktop capability watcher state is unavailable",
        ));
    };
    *slot = Some(sink);
    Ok(subscription)
}

pub(crate) fn unregister(hwnd: HWND) {
    let raw = hwnd.0 as usize;
    if raw != 0
        && REGISTERED_WINDOW
            .compare_exchange(raw, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        // SAFETY: This HWND was registered by watch and only one cleanup path takes its entry.
        if let Err(error) = unsafe { WTSUnRegisterSessionNotification(hwnd) } {
            tracing::debug!(%error, "could not unregister desktop session notifications");
        }
    }
}

pub(crate) fn report_if_changed(msg: u32, code: u32) {
    if is_capability_change(msg, code) {
        let sink = SINK.lock().ok().and_then(|slot| slot.clone());
        if let Some(sink) = sink {
            sink();
        }
    }
}

const fn is_capability_change(msg: u32, code: u32) -> bool {
    match msg {
        // PBT_APMRESUMESUSPEND may follow the automatic resume when user activity wakes the PC.
        WM_POWERBROADCAST => code == PBT_APMRESUMEAUTOMATIC,
        WM_WTSSESSION_CHANGE => matches!(
            code,
            WTS_CONSOLE_CONNECT
                | WTS_CONSOLE_DISCONNECT
                | WTS_REMOTE_CONNECT
                | WTS_REMOTE_DISCONNECT
                | WTS_SESSION_LOGON
                | WTS_SESSION_LOGOFF
                | WTS_SESSION_LOCK
                | WTS_SESSION_UNLOCK
                | WTS_SESSION_REMOTE_CONTROL
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{PBT_APMRESUMESUSPEND, PBT_APMSUSPEND};

    #[test]
    fn desktop_capability_refresh_filters_duplicate_and_unrelated_messages() {
        assert!(is_capability_change(
            WM_POWERBROADCAST,
            PBT_APMRESUMEAUTOMATIC
        ));
        assert!(!is_capability_change(
            WM_POWERBROADCAST,
            PBT_APMRESUMESUSPEND
        ));
        assert!(!is_capability_change(WM_POWERBROADCAST, PBT_APMSUSPEND));
        assert!(is_capability_change(WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK));
        assert!(is_capability_change(
            WM_WTSSESSION_CHANGE,
            WTS_SESSION_UNLOCK
        ));
        assert!(is_capability_change(
            WM_WTSSESSION_CHANGE,
            WTS_REMOTE_CONNECT
        ));
        assert!(!is_capability_change(WM_WTSSESSION_CHANGE, 0));
        assert!(!is_capability_change(0, WTS_SESSION_LOCK));
    }
}
