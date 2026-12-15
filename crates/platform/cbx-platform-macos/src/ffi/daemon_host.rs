//! Lightweight zero-GPU `NSApplication` accessory event-loop host for the resident macOS thin
//! daemon, keeping menu-bar status items, Carbon global hotkeys, AppleEvent termination handling
//! (`CbxDaemonAppDelegate::applicationShouldTerminate:`), and native standby capsules responsive
//! without initializing Metal or GPUI.

use std::time::Duration;

#[cfg(target_os = "macos")]
use std::ffi::c_void;
#[cfg(target_os = "macos")]
use std::ptr::null_mut;
#[cfg(target_os = "macos")]
use std::sync::OnceLock;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[cfg(target_os = "macos")]
use super::appkit::{ensure_accessory_activation_policy, shared_application};
#[cfg(target_os = "macos")]
use super::objc::{
    AutoreleasePool, CgPoint, class_addMethod, cls, msg_next_event_matching_mask, msg_ptr0,
    msg_ptr1_f64, msg_void0, msg_void1_ptr, objc_allocateClassPair, objc_registerClassPair, sel,
};

#[cfg(target_os = "macos")]
const NS_EVENT_TYPE_APPLICATION_DEFINED: usize = 15;
#[cfg(target_os = "macos")]
const MAX_DRAIN_EVENTS_PER_PUMP: usize = 64;
#[cfg(target_os = "macos")]
const NS_TERMINATE_NOW: usize = 1;

#[cfg(target_os = "macos")]
static DAEMON_APP_LAUNCHED: AtomicBool = AtomicBool::new(false);
#[cfg(target_os = "macos")]
static DAEMON_DELEGATE_INSTANCE: OnceLock<usize> = OnceLock::new();
#[cfg(target_os = "macos")]
static TERMINATE_CALLBACK_PTR: AtomicUsize = AtomicUsize::new(0);

#[cfg(target_os = "macos")]
#[cfg_attr(target_vendor = "apple", link(name = "Foundation", kind = "framework"))]
unsafe extern "C" {
    static NSDefaultRunLoopMode: *mut c_void;
}

/// Registers the process-wide shutdown flush callback invoked when AppKit receives an external
/// quit AppleEvent (such as Homebrew Cask `uninstall quit: "dev.clipboardx.app"` or Activity
/// Monitor Quit).
#[cfg(target_os = "macos")]
pub(crate) fn set_daemon_terminate_callback(cb: fn()) {
    TERMINATE_CALLBACK_PTR.store(cb as *const () as usize, Ordering::Release);
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn daemon_application_should_terminate(
    _this: *mut c_void,
    _cmd: *mut c_void,
    _sender: *mut c_void,
) -> usize {
    let raw = TERMINATE_CALLBACK_PTR.load(Ordering::Acquire);
    if raw != 0 {
        // SAFETY: `raw` was stored by `set_daemon_terminate_callback` from a `fn()` pointer.
        let cb: fn() = unsafe { std::mem::transmute(raw) };
        cb();
    }
    NS_TERMINATE_NOW
}

#[cfg(target_os = "macos")]
unsafe fn install_daemon_app_delegate(app: *mut c_void) {
    let delegate_addr = *DAEMON_DELEGATE_INSTANCE.get_or_init(|| {
        // SAFETY: Registers a single `CbxDaemonAppDelegate : NSObject` class implementing
        // `applicationShouldTerminate:` and retains one process-lifetime instance.
        unsafe {
            let delegate_cls = {
                let existing = cls(c"CbxDaemonAppDelegate");
                if !existing.is_null() {
                    existing
                } else {
                    let superclass = cls(c"NSObject");
                    let pair =
                        objc_allocateClassPair(superclass, c"CbxDaemonAppDelegate".as_ptr(), 0);
                    if pair.is_null() {
                        return 0;
                    }
                    let _ = class_addMethod(
                        pair,
                        sel(c"applicationShouldTerminate:"),
                        daemon_application_should_terminate as *const c_void,
                        c"Q@:@".as_ptr(),
                    );
                    objc_registerClassPair(pair);
                    pair
                }
            };
            let raw = msg_ptr0(delegate_cls, sel(c"alloc"));
            if raw.is_null() {
                return 0;
            }
            msg_ptr0(raw, sel(c"init")) as usize
        }
    });
    if delegate_addr != 0 && !app.is_null() {
        // SAFETY: Attaches the retained `CbxDaemonAppDelegate` instance to `[NSApplication sharedApplication]`.
        unsafe {
            msg_void1_ptr(app, sel(c"setDelegate:"), delegate_addr as *mut c_void);
        }
    }
}

#[cfg(target_os = "macos")]
unsafe fn make_wakeup_application_defined_event() -> *mut c_void {
    type OtherEventFn = unsafe extern "C" fn(
        *mut c_void,
        *mut c_void,
        usize,
        CgPoint,
        usize,
        f64,
        isize,
        *mut c_void,
        i16,
        isize,
        isize,
    ) -> *mut c_void;

    #[cfg_attr(target_vendor = "apple", link(name = "objc"))]
    unsafe extern "C" {
        fn objc_msgSend();
    }

    // SAFETY: Exact non-variadic signature for
    // `+[NSEvent otherEventWithType:location:modifierFlags:timestamp:windowNumber:context:subtype:data1:data2:]`.
    let f: OtherEventFn = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: `NSEvent` class object and selector match the exact signature above.
    unsafe {
        let ev_cls = cls(c"NSEvent");
        if ev_cls.is_null() {
            return null_mut();
        }
        f(
            ev_cls,
            sel(c"otherEventWithType:location:modifierFlags:timestamp:windowNumber:context:subtype:data1:data2:"),
            NS_EVENT_TYPE_APPLICATION_DEFINED,
            CgPoint { x: 0.0, y: 0.0 },
            0,
            0.0,
            0,
            null_mut(),
            0,
            0,
            0,
        )
    }
}

#[cfg(target_os = "macos")]
unsafe fn post_event_at_start(app: *mut c_void, event: *mut c_void, at_start: bool) {
    type PostEventFn = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, bool);

    #[cfg_attr(target_vendor = "apple", link(name = "objc"))]
    unsafe extern "C" {
        fn objc_msgSend();
    }

    if app.is_null() || event.is_null() {
        return;
    }
    // SAFETY: Exact non-variadic signature for `-[NSApplication postEvent:atStart:]`.
    let f: PostEventFn = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: `app` is `NSApplication` and `event` is a valid `NSEvent`.
    unsafe { f(app, sel(c"postEvent:atStart:"), event, at_start) };
}

/// Initializes `[NSApplication sharedApplication]` in `Accessory` activation policy (no Dock icon),
/// installs `CbxDaemonAppDelegate` for graceful AppleEvent termination, and marks launching
/// finished so status-bar menus, Carbon hotkeys, and native panels run cleanly inside the thin daemon.
pub(crate) fn prepare_accessory_daemon_app() {
    #[cfg(target_os = "macos")]
    {
        let _pool = AutoreleasePool::new();
        // SAFETY: Invoked on the daemon main thread before creating status-bar items or panels.
        unsafe {
            let app = shared_application();
            if app.is_null() {
                return;
            }
            install_daemon_app_delegate(app);
            ensure_accessory_activation_policy();
            if !DAEMON_APP_LAUNCHED.swap(true, Ordering::AcqRel) {
                msg_void0(app, sel(c"finishLaunching"));
                ensure_accessory_activation_policy();
            }
        }
    }
}

/// Pumps pending main-thread AppKit / Carbon events for at most `timeout`, blocking in the kernel
/// mach port while idle (zero busy-spin) and draining any burst of queued events immediately.
pub(crate) fn pump_appkit_events(timeout: Duration) {
    #[cfg(target_os = "macos")]
    {
        let _pool = AutoreleasePool::new();
        // SAFETY: Runs on the daemon main thread against the initialized `NSApplication` instance.
        unsafe {
            let app = shared_application();
            if app.is_null() {
                return;
            }
            let mode = NSDefaultRunLoopMode;
            if mode.is_null() {
                return;
            }
            let until = if timeout.is_zero() {
                null_mut()
            } else {
                msg_ptr1_f64(
                    cls(c"NSDate"),
                    sel(c"dateWithTimeIntervalSinceNow:"),
                    timeout.as_secs_f64(),
                )
            };
            let first = msg_next_event_matching_mask(app, usize::MAX, until, mode, true);
            if first.is_null() {
                return;
            }
            let send_sel = sel(c"sendEvent:");
            msg_void1_ptr(app, send_sel, first);
            for _ in 0..MAX_DRAIN_EVENTS_PER_PUMP {
                let next = msg_next_event_matching_mask(app, usize::MAX, null_mut(), mode, true);
                if next.is_null() {
                    break;
                }
                msg_void1_ptr(app, send_sel, next);
            }
            msg_void0(app, sel(c"updateWindows"));
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = timeout;
    }
}

/// Thread-safely interrupts a sleeping `pump_appkit_events` wait on the main thread when a worker
/// thread posts a new `DaemonEvent` (clipboard capture, IPC message, or shutdown signal).
pub(crate) fn wake_appkit_event_pump() {
    #[cfg(target_os = "macos")]
    {
        if !DAEMON_APP_LAUNCHED.load(Ordering::Acquire) {
            return;
        }
        let _pool = AutoreleasePool::new();
        // SAFETY: `-[NSApplication postEvent:atStart:]` is explicitly documented by Apple as
        // thread-safe for waking the main thread's event loop from background threads.
        unsafe {
            let app = shared_application();
            if app.is_null() {
                return;
            }
            let ev = make_wakeup_application_defined_event();
            if !ev.is_null() {
                post_event_at_start(app, ev, false);
            }
        }
    }
}
