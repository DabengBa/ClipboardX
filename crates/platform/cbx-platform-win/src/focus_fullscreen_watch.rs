//! Event-driven Win32 fullscreen detection via `SHAppBarMessage(ABM_NEW)` / `ABN_FULLSCREENAPP`.
//!
//! Receives immediate notifications even when the foreground application toggles fullscreen
//! without changing foreground windows (such as browser F11 or borderless video playback).
//! The hidden AppBar window and its message thread exist only while a sink is installed.

use std::mem::size_of;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use cbx_domain::PlatformError;
use cbx_platform_shared::{FullscreenChange, FullscreenChangeSink};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    ABM_NEW, ABM_REMOVE, ABN_FULLSCREENAPP, APPBARDATA, SHAppBarMessage,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, WINDOW_EX_STYLE, WNDCLASSW,
    WS_POPUP,
};
use windows::core::PCWSTR;

use crate::ffi::event_thread::EventThread;

const WM_APP_FULLSCREEN_NOTIFY: u32 = 0x80F1;

const FULLSCREEN_CLASS_UTF16: &[u16] = &[
    b'C' as u16,
    b'l' as u16,
    b'i' as u16,
    b'p' as u16,
    b'b' as u16,
    b'o' as u16,
    b'a' as u16,
    b'r' as u16,
    b'd' as u16,
    b'X' as u16,
    b'F' as u16,
    b's' as u16,
    b'B' as u16,
    b'a' as u16,
    b'r' as u16,
    0,
];

static SINK: Mutex<Option<FullscreenChangeSink>> = Mutex::new(None);
static WATCHER: Mutex<WatchState> = Mutex::new(WatchState::new());

struct WatchState {
    thread: Option<EventThread>,
    retry_at: Option<Instant>,
    delay: Duration,
}

impl WatchState {
    const INITIAL_DELAY: Duration = Duration::from_secs(2);

    const fn new() -> Self {
        Self {
            thread: None,
            retry_at: None,
            delay: Self::INITIAL_DELAY,
        }
    }

    fn reconcile(
        &mut self,
        slot: &Mutex<Option<FullscreenChangeSink>>,
        sink: Option<FullscreenChangeSink>,
        now: Instant,
        start: impl FnOnce() -> Result<EventThread, PlatformError>,
    ) -> bool {
        let Some(sink) = sink else {
            let Ok(mut current) = slot.lock() else {
                return false;
            };
            *current = None;
            // The worker can be delivering its last message while the thread is joined.
            drop(current);
            *self = Self::new();
            return true;
        };
        if self.thread.is_none() {
            // Retry only on a later reconciliation, without scheduling a periodic wake.
            if self.retry_at.is_some_and(|deadline| now < deadline) {
                return false;
            }
            match start() {
                Ok(thread) => {
                    self.thread = Some(thread);
                    self.retry_at = None;
                    self.delay = Self::INITIAL_DELAY;
                }
                Err(err) => {
                    self.retry_at = now.checked_add(self.delay);
                    self.delay = (self.delay * 2).min(Duration::from_secs(30));
                    tracing::warn!(error = %err, "fullscreen AppBar events are unavailable");
                    return false;
                }
            }
        }
        let Ok(mut current) = slot.lock() else {
            return false;
        };
        *current = Some(sink);
        true
    }
}

/// Only publish a callback once the AppBar has registered successfully.
pub(super) fn watch(sink: Option<FullscreenChangeSink>) -> bool {
    let Ok(mut watcher) = WATCHER.lock() else {
        return false;
    };
    watcher.reconcile(&SINK, sink, Instant::now(), || {
        EventThread::start("clipboardx-fullscreen-watch", install, uninstall)
    })
}

unsafe extern "system" fn fullscreen_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_APP_FULLSCREEN_NOTIFY && wparam.0 == ABN_FULLSCREENAPP as usize {
        let fullscreen = lparam.0 != 0;
        if let Some(sink) = SINK.lock().ok().and_then(|slot| slot.clone()) {
            sink(FullscreenChange {
                occurred_at: Instant::now(),
                fullscreen,
            });
        }
        return LRESULT(0);
    }
    // SAFETY: Standard default message processing for unhandled messages.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn install() -> Result<isize, PlatformError> {
    // SAFETY: Registers a lightweight private window class and creates a hidden 0x0 top-level
    // popup window (AppBar notifications require a top-level HWND, not `HWND_MESSAGE`) on the
    // dedicated event thread, then registers it with `SHAppBarMessage(ABM_NEW)`.
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None)
            .map(HINSTANCE::from)
            .unwrap_or_default();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(fullscreen_wndproc),
            hInstance: hinst,
            lpszClassName: PCWSTR(FULLSCREEN_CLASS_UTF16.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(FULLSCREEN_CLASS_UTF16.as_ptr()),
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst),
            None,
        )
        .map_err(|err| {
            PlatformError::window(format!("CreateWindowExW(fullscreen) failed: {err}"))
        })?;

        let mut abd = APPBARDATA {
            cbSize: size_of::<APPBARDATA>() as u32,
            hWnd: hwnd,
            uCallbackMessage: WM_APP_FULLSCREEN_NOTIFY,
            ..Default::default()
        };
        if SHAppBarMessage(ABM_NEW, &mut abd) == 0 {
            let _ = DestroyWindow(hwnd);
            return Err(PlatformError::window(
                "SHAppBarMessage(ABM_NEW) returned 0".to_owned(),
            ));
        }
        Ok(hwnd.0 as isize)
    }
}

fn uninstall(raw_hwnd: isize) {
    let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
    // SAFETY: `hwnd` was created and registered on this thread in `install`.
    unsafe {
        let mut abd = APPBARDATA {
            cbSize: size_of::<APPBARDATA>() as u32,
            hWnd: hwnd,
            ..Default::default()
        };
        let _ = SHAppBarMessage(ABM_REMOVE, &mut abd);
        let _ = DestroyWindow(hwnd);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn rejected_registration_releases_the_sink_and_limits_worker_creation() {
        let mut state = WatchState::new();
        let slot = Mutex::new(None);
        let base = Instant::now();
        let attempts = std::cell::Cell::new(0);
        let fail = || {
            attempts.set(attempts.get() + 1);
            Err(PlatformError::window("AppBar unavailable".to_owned()))
        };
        for seconds in [0, 0, 1, 2, 5, 6, 13, 14, 29, 30, 59, 60] {
            let sink: FullscreenChangeSink = Arc::new(|_| {});
            let witness = Arc::downgrade(&sink);
            let now = base + Duration::from_secs(seconds);
            assert!(!state.reconcile(&slot, Some(sink), now, fail));
            assert!(witness.upgrade().is_none());
            assert!(state.thread.is_none());
        }
        assert_eq!(attempts.get(), 6);
        let now = base + Duration::from_secs(61);
        assert!(state.reconcile(&slot, None, now, fail));
        assert!(!state.reconcile(&slot, Some(Arc::new(|_| {})), now, fail));
        assert_eq!(attempts.get(), 7);
        assert_eq!(state.retry_at, Some(now + Duration::from_secs(2)));
    }

    #[test]
    fn fullscreen_watcher_exists_only_while_a_sink_is_set() {
        let sink: FullscreenChangeSink = Arc::new(|_| {});
        assert!(watch(Some(sink)));
        assert!(WATCHER.lock().is_ok_and(|w| w.thread.is_some()));
        assert!(watch(None));
        assert!(WATCHER.lock().is_ok_and(|w| w.thread.is_none()));
    }
}
