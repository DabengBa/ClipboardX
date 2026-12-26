//! macOS capability refresh hints on the existing AppKit main run loop.

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use cbx_domain::PlatformError;
use cbx_platform_shared::{DesktopCapabilityChangeSink, DesktopCapabilitySubscription};

use super::appkit::{dispatch_main_async, is_main_thread};
use super::objc::{
    AutoreleasePool, class_addMethod, cls, msg_ptr0, msg_void0, msg_void1_ptr, msg_void4_ptr,
    objc_allocateClassPair, objc_registerClassPair, rust_to_nsstring, sel,
};

static RESERVED: AtomicBool = AtomicBool::new(false);
static WATCH: Mutex<Option<Watch>> = Mutex::new(None);

struct Watch {
    observer: usize,
    center: usize,
    sink: Option<DesktopCapabilityChangeSink>,
}

const NOTIFICATIONS: [&str; 3] = [
    "NSWorkspaceDidWakeNotification",
    "NSWorkspaceSessionDidBecomeActiveNotification",
    "NSWorkspaceSessionDidResignActiveNotification",
];

pub(crate) fn watch(
    sink: DesktopCapabilityChangeSink,
) -> Result<DesktopCapabilitySubscription, PlatformError> {
    if !is_main_thread() {
        return Err(PlatformError::window(
            "desktop capability watch must be registered on the AppKit main thread",
        ));
    }
    if RESERVED.swap(true, Ordering::AcqRel) {
        return Err(PlatformError::window(
            "desktop capability watcher is already registered",
        ));
    }
    let subscription = DesktopCapabilitySubscription::new(stop_watch);
    let watch = match install(sink) {
        Ok(watch) => watch,
        Err(error) => {
            RESERVED.store(false, Ordering::Release);
            return Err(error);
        }
    };
    let Ok(mut slot) = WATCH.lock() else {
        remove(watch);
        return Err(PlatformError::window(
            "desktop capability watcher state is unavailable",
        ));
    };
    *slot = Some(watch);
    Ok(subscription)
}

fn install(sink: DesktopCapabilityChangeSink) -> Result<Watch, PlatformError> {
    let unavailable = || PlatformError::window("AppKit desktop notification registration failed");
    let _pool = AutoreleasePool::new();
    // SAFETY: Called on the AppKit main thread. The callback has the Objective-C selector
    // ABI `void self,_cmd,notification`. NSWorkspace's notification center is process-owned.
    unsafe {
        let workspace = msg_ptr0(cls(c"NSWorkspace"), sel(c"sharedWorkspace"));
        let center = msg_ptr0(workspace, sel(c"notificationCenter"));
        if center.is_null() {
            return Err(unavailable());
        }
        let mut names = [std::ptr::null_mut(); NOTIFICATIONS.len()];
        for (slot, name) in names.iter_mut().zip(NOTIFICATIONS) {
            *slot = rust_to_nsstring(name).ok_or_else(unavailable)?;
        }
        let class_name = c"ClipboardXDesktopCapabilityObserver";
        let mut class = cls(class_name);
        let callback = sel(c"cbxDesktopCapabilityChanged:");
        if class.is_null() {
            class = objc_allocateClassPair(cls(c"NSObject"), class_name.as_ptr(), 0);
            if class.is_null() {
                return Err(unavailable());
            }
            let added = class_addMethod(
                class,
                callback,
                on_change as *const c_void,
                c"v@:@".as_ptr(),
            );
            objc_registerClassPair(class);
            if !added.into_bool() {
                return Err(unavailable());
            }
        }
        let observer = msg_ptr0(msg_ptr0(class, sel(c"alloc")), sel(c"init"));
        if observer.is_null() {
            return Err(unavailable());
        }
        for name in names {
            msg_void4_ptr(
                center,
                sel(c"addObserver:selector:name:object:"),
                observer,
                callback,
                name,
                workspace,
            );
        }
        Ok(Watch {
            observer: observer as usize,
            center: center as usize,
            sink: Some(sink),
        })
    }
}

extern "C" fn on_change(observer: *mut c_void, _: *mut c_void, _: *mut c_void) {
    let sink = WATCH.lock().ok().and_then(|slot| {
        slot.as_ref()
            .filter(|watch| watch.observer == observer as usize)
            .and_then(|watch| watch.sink.clone())
    });
    if let Some(sink) = sink {
        sink();
    }
}

fn stop_watch() {
    if let Ok(mut slot) = WATCH.lock()
        && let Some(watch) = slot.as_mut()
    {
        watch.sink = None;
    }
    if is_main_thread() {
        finish_removal();
    } else {
        dispatch_main_async(std::ptr::null_mut(), remove_on_main);
    }
}

unsafe extern "C" fn remove_on_main(_: *mut c_void) {
    finish_removal();
}

fn finish_removal() {
    let watch = WATCH.lock().ok().and_then(|mut slot| slot.take());
    if let Some(watch) = watch {
        remove(watch);
    }
    RESERVED.store(false, Ordering::Release);
}

fn remove(watch: Watch) {
    let _pool = AutoreleasePool::new();
    // SAFETY: Runs on the AppKit main thread. The notification center has application
    // lifetime and the observer is owned by watch. Remove the registration before releasing it.
    unsafe {
        let observer = watch.observer as *mut c_void;
        msg_void1_ptr(
            watch.center as *mut c_void,
            sel(c"removeObserver:"),
            observer,
        );
        msg_void0(observer, sel(c"release"));
    }
}
