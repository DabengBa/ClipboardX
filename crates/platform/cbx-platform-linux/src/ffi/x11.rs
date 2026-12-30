//! Unified dynamic `dlopen` loader for `libX11.so.6` and optional `libXrandr.so.2`,
//! `libXfixes.so.3`, and `libXtst.so.6` extensions.
//!
//! Guarantees a single process-wide idempotent `XInitThreads()` initialization before any
//! `XOpenDisplay` call across display geometry, window framing, focus tracking, clipboard
//! ownership/watching, XTest synthetic input, and XDND v5 drag-out.

use std::ffi::{c_char, c_int, c_long, c_uchar, c_uint, c_ulong, c_ushort, c_void};
use std::ptr::{null, null_mut};
use std::sync::{Mutex, Once, OnceLock};

mod x11_loader;

#[cfg(target_os = "linux")]
pub(crate) use super::x11_conn::with_own_x11_window;
pub(crate) use super::x11_conn::with_x11;

const RTLD_LAZY: c_int = 1;
const RTLD_LOCAL: c_int = 0;
const POLLIN: i16 = 0x0001;

pub(crate) const CURRENT_TIME: c_ulong = 0;
pub(crate) const NONE: c_ulong = 0;
pub(crate) const ANY_PROPERTY_TYPE: c_ulong = 0;
pub(crate) const PROP_MODE_REPLACE: c_int = 0;
pub(crate) const PROP_MODE_APPEND: c_int = 2;
pub(crate) const GRAB_MODE_ASYNC: c_int = 1;
pub(crate) const PROPERTY_NEW_VALUE: c_int = 0;
pub(crate) const PROPERTY_DELETE: c_int = 1;

pub(crate) const XA_ATOM: c_ulong = 4;
pub(crate) const XA_CARDINAL: c_ulong = 6;
pub(crate) const XA_INTEGER: c_ulong = 19;
pub(crate) const XA_STRING: c_ulong = 31;
pub(crate) const XA_WINDOW: c_ulong = 33;

pub(crate) const BUTTON_PRESS: c_int = 4;
pub(crate) const BUTTON_RELEASE: c_int = 5;
pub(crate) const MOTION_NOTIFY: c_int = 6;
pub(crate) const EVENT_PROPERTY_NOTIFY: c_int = 28;
pub(crate) const EVENT_SELECTION_CLEAR: c_int = 29;
pub(crate) const SELECTION_REQUEST: c_int = 30;
pub(crate) const SELECTION_NOTIFY: c_int = 31;
pub(crate) const CLIENT_MESSAGE: c_int = 33;

pub(crate) const BUTTON_PRESS_MASK: c_long = 1 << 2;
pub(crate) const BUTTON_RELEASE_MASK: c_long = 1 << 3;
pub(crate) const POINTER_MOTION_MASK: c_long = 1 << 6;
pub(crate) const PROPERTY_CHANGE_MASK: c_long = 1 << 22;

pub(crate) const BUTTON1_MASK: c_uint = 1 << 8;
pub(crate) const BUTTON2_MASK: c_uint = 1 << 9;
pub(crate) const BUTTON3_MASK: c_uint = 1 << 10;

pub(crate) const NET_WM_MOVERESIZE_MOVE: c_long = 8;
pub(crate) const XFIXES_SET_SELECTION_OWNER_NOTIFY_MASK: c_ulong = 1;
const ALL_PLANES: c_ulong = !0;
const Z_PIXMAP: c_int = 2;

type XErrorHandler = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;

#[repr(C)]
struct XErrorEvent {
    event_type: c_int,
    display: *mut c_void,
    resource_id: c_ulong,
    serial: c_ulong,
    error_code: u8,
    request_code: u8,
    minor_code: u8,
}

static PREV_X11_ERROR_HANDLER: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

const MAX_OWNED_X11_DISPLAYS: usize = 32;
static OWNED_X11_DISPLAYS: [std::sync::atomic::AtomicUsize; MAX_OWNED_X11_DISPLAYS] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; MAX_OWNED_X11_DISPLAYS];

fn register_owned_x11_display(dpy: *mut c_void) {
    let addr = dpy as usize;
    if addr == 0 {
        return;
    }
    for slot in &OWNED_X11_DISPLAYS {
        if slot.load(std::sync::atomic::Ordering::Acquire) == addr {
            return;
        }
    }
    for slot in &OWNED_X11_DISPLAYS {
        if slot
            .compare_exchange(
                0,
                addr,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
        {
            return;
        }
    }
}

fn unregister_owned_x11_display(dpy: *mut c_void) {
    let addr = dpy as usize;
    if addr == 0 {
        return;
    }
    for slot in &OWNED_X11_DISPLAYS {
        let _ = slot.compare_exchange(
            addr,
            0,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        );
    }
}

fn is_owned_x11_display(dpy: *mut c_void) -> bool {
    let addr = dpy as usize;
    if addr == 0 {
        return false;
    }
    OWNED_X11_DISPLAYS
        .iter()
        .any(|slot| slot.load(std::sync::atomic::Ordering::Acquire) == addr)
}

/// Decides whether an asynchronous X11 protocol error should be absorbed by ClipboardX.
///
/// Only transient window/atom disappearance errors (`BadWindow(3)`, `BadAtom(5)`, `BadMatch(8)`,
/// `BadDrawable(9)`, `BadAccess(10)`) on **ClipboardX-owned** `Display*` connections are absorbed;
/// errors on foreign toolkit `Display*` connections (such as GPUI) and genuine request framing
/// bugs (`BadLength(16)`) are always forwarded to the previous X11 error handler.
pub(crate) const fn should_swallow_x11_async_error(is_owned_display: bool, error_code: u8) -> bool {
    is_owned_display && matches!(error_code, 3 | 5 | 8 | 9 | 10)
}

unsafe extern "C" fn x11_chained_error_handler(dpy: *mut c_void, err: *mut c_void) -> c_int {
    if !err.is_null() {
        // SAFETY: Xlib guarantees `err` points to a valid `XErrorEvent` during error dispatch.
        let ev = unsafe { &*(err.cast::<XErrorEvent>()) };
        let target_dpy = if !dpy.is_null() { dpy } else { ev.display };
        if should_swallow_x11_async_error(is_owned_x11_display(target_dpy), ev.error_code) {
            return 0;
        }
    }
    let prev = PREV_X11_ERROR_HANDLER.load(std::sync::atomic::Ordering::Acquire);
    if prev != 0 && prev != (x11_chained_error_handler as *const () as usize) {
        // SAFETY: `prev` is the non-null `XErrorHandler` previously returned by `XSetErrorHandler`.
        let prev_fn: XErrorHandler = unsafe { std::mem::transmute(prev) };
        return unsafe { prev_fn(dpy, err) };
    }
    if prev == 0 {
        tracing::error!(
            "unhandled X11 protocol error on a foreign display (no previous handler installed)"
        );
    }
    0
}

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

unsafe extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
}

/// Polls an X11 socket file descriptor for readability up to `timeout_ms` milliseconds.
pub(crate) fn poll_readable(fd: c_int, timeout_ms: c_int) {
    let mut pfd = PollFd {
        fd,
        events: POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` is a valid stack-allocated `pollfd` struct with `nfds == 1`.
    unsafe {
        let _ = poll(&mut pfd, 1, timeout_ms);
    }
}

trait X11ULongExt: Copy {
    fn to_u64(self) -> u64;
    fn from_u64(v: u64) -> Self;
    fn to_usize(self) -> usize;
    fn from_usize(v: usize) -> Self;
}

impl X11ULongExt for u64 {
    fn to_u64(self) -> u64 {
        self
    }

    fn from_u64(v: u64) -> Self {
        v
    }

    fn to_usize(self) -> usize {
        self as usize
    }

    fn from_usize(v: usize) -> Self {
        v as u64
    }
}

impl X11ULongExt for u32 {
    fn to_u64(self) -> u64 {
        u64::from(self)
    }

    fn from_u64(v: u64) -> Self {
        v as u32
    }

    fn to_usize(self) -> usize {
        self as usize
    }

    fn from_usize(v: usize) -> Self {
        v as u32
    }
}

trait X11LongExt: Copy {
    fn to_i64(self) -> i64;
    fn from_i64(v: i64) -> Self;
    fn from_cint(v: c_int) -> Self;
    fn from_u32(v: u32) -> Self;
}

impl X11LongExt for i64 {
    fn to_i64(self) -> i64 {
        self
    }

    fn from_i64(v: i64) -> Self {
        v
    }

    fn from_cint(v: c_int) -> Self {
        i64::from(v)
    }

    fn from_u32(v: u32) -> Self {
        i64::from(v)
    }
}

impl X11LongExt for i32 {
    fn to_i64(self) -> i64 {
        i64::from(self)
    }

    fn from_i64(v: i64) -> Self {
        v as i32
    }

    fn from_cint(v: c_int) -> Self {
        v
    }

    fn from_u32(v: u32) -> Self {
        v as i32
    }
}

pub(crate) fn ulong_to_u64(v: c_ulong) -> u64 {
    X11ULongExt::to_u64(v)
}

pub(crate) fn u64_to_ulong(v: u64) -> c_ulong {
    X11ULongExt::from_u64(v)
}

pub(crate) fn ulong_to_usize(v: c_ulong) -> usize {
    X11ULongExt::to_usize(v)
}

pub(crate) fn usize_to_ulong(v: usize) -> c_ulong {
    X11ULongExt::from_usize(v)
}

pub(crate) fn clong_to_i64(v: c_long) -> i64 {
    X11LongExt::to_i64(v)
}

pub(crate) fn i64_to_clong(v: i64) -> c_long {
    X11LongExt::from_i64(v)
}

pub(crate) fn cint_to_clong(v: c_int) -> c_long {
    X11LongExt::from_cint(v)
}

pub(crate) fn u32_to_clong(v: u32) -> c_long {
    X11LongExt::from_u32(v)
}

pub(crate) fn ulong_to_clong(v: c_ulong) -> c_long {
    i64_to_clong(ulong_to_u64(v) as i64)
}

pub(crate) fn clong_to_ulong(v: c_long) -> c_ulong {
    u64_to_ulong(clong_to_i64(v) as u64)
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct XClientMessageData {
    pub(crate) l: [c_long; 5],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct XClientMessageEvent {
    pub(crate) event_type: c_int,
    pub(crate) _serial: c_ulong,
    pub(crate) _send_event: c_int,
    pub(crate) _display: *mut c_void,
    pub(crate) _window: c_ulong,
    pub(crate) message_type: c_ulong,
    pub(crate) _format: c_int,
    pub(crate) data: XClientMessageData,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct XButtonEvent {
    pub(crate) _event_type: c_int,
    pub(crate) _serial: c_ulong,
    pub(crate) _send_event: c_int,
    pub(crate) _display: *mut c_void,
    pub(crate) _window: c_ulong,
    pub(crate) _root: c_ulong,
    pub(crate) _subwindow: c_ulong,
    pub(crate) time: c_ulong,
    pub(crate) _x: c_int,
    pub(crate) _y: c_int,
    pub(crate) _x_root: c_int,
    pub(crate) _y_root: c_int,
    pub(crate) _state: c_uint,
    pub(crate) button: c_uint,
    pub(crate) _same_screen: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct XMotionEvent {
    pub(crate) _event_type: c_int,
    pub(crate) _serial: c_ulong,
    pub(crate) _send_event: c_int,
    pub(crate) _display: *mut c_void,
    pub(crate) _window: c_ulong,
    pub(crate) _root: c_ulong,
    pub(crate) _subwindow: c_ulong,
    pub(crate) time: c_ulong,
    pub(crate) _x: c_int,
    pub(crate) _y: c_int,
    pub(crate) x_root: c_int,
    pub(crate) y_root: c_int,
    pub(crate) _state: c_uint,
    pub(crate) _is_hint: c_char,
    pub(crate) _same_screen: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct XPropertyEvent {
    pub(crate) _event_type: c_int,
    pub(crate) _serial: c_ulong,
    pub(crate) _send_event: c_int,
    pub(crate) _display: *mut c_void,
    pub(crate) window: c_ulong,
    pub(crate) atom: c_ulong,
    pub(crate) time: c_ulong,
    pub(crate) state: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct XSelectionRequestEvent {
    pub(crate) _event_type: c_int,
    pub(crate) _serial: c_ulong,
    pub(crate) _send_event: c_int,
    pub(crate) _display: *mut c_void,
    pub(crate) _owner: c_ulong,
    pub(crate) requestor: c_ulong,
    pub(crate) selection: c_ulong,
    pub(crate) target: c_ulong,
    pub(crate) property: c_ulong,
    pub(crate) time: c_ulong,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct XSelectionEvent {
    pub(crate) event_type: c_int,
    pub(crate) _serial: c_ulong,
    pub(crate) _send_event: c_int,
    pub(crate) _display: *mut c_void,
    pub(crate) _requestor: c_ulong,
    pub(crate) selection: c_ulong,
    pub(crate) target: c_ulong,
    pub(crate) property: c_ulong,
    pub(crate) _time: c_ulong,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) union XEvent {
    pub(crate) event_type: c_int,
    pub(crate) button: XButtonEvent,
    pub(crate) motion: XMotionEvent,
    pub(crate) property: XPropertyEvent,
    pub(crate) client: XClientMessageEvent,
    pub(crate) sel_req: XSelectionRequestEvent,
    pub(crate) sel_notify: XSelectionEvent,
    pub(crate) pad: [c_long; 24],
}

#[repr(C)]
pub(super) struct XrrMonitorInfo {
    _name: c_ulong,
    _primary: c_int,
    _automatic: c_int,
    _noutput: c_int,
    pub(super) x: c_int,
    pub(super) y: c_int,
    pub(super) width: c_int,
    pub(super) height: c_int,
    _mwidth: c_int,
    _mheight: c_int,
    _outputs: *mut c_ulong,
}

#[repr(C)]
pub(super) struct XrrScreenResources {
    _timestamp: c_ulong,
    _config_timestamp: c_ulong,
    pub(super) ncrtc: c_int,
    pub(super) crtcs: *mut c_ulong,
    _noutput: c_int,
    _outputs: *mut c_ulong,
    _nmode: c_int,
    _modes: *mut c_void,
}

#[repr(C)]
pub(super) struct XrrCrtcInfo {
    _timestamp: c_ulong,
    pub(super) x: c_int,
    pub(super) y: c_int,
    pub(super) width: c_uint,
    pub(super) height: c_uint,
    pub(super) mode: c_ulong,
    _rotation: c_ushort,
    pub(super) noutput: c_int,
    _outputs: *mut c_ulong,
    _rotations: c_ushort,
    _npossible: c_int,
    _possible: *mut c_ulong,
}

type XrrGetMonitorsFn =
    unsafe extern "C" fn(*mut c_void, c_ulong, c_int, *mut c_int) -> *mut XrrMonitorInfo;
type XrrFreeMonitorsFn = unsafe extern "C" fn(*mut XrrMonitorInfo);
type XrrGetScreenResourcesCurrentFn =
    unsafe extern "C" fn(*mut c_void, c_ulong) -> *mut XrrScreenResources;
type XrrFreeScreenResourcesFn = unsafe extern "C" fn(*mut XrrScreenResources);
type XrrGetCrtcInfoFn =
    unsafe extern "C" fn(*mut c_void, *mut XrrScreenResources, c_ulong) -> *mut XrrCrtcInfo;
type XrrFreeCrtcInfoFn = unsafe extern "C" fn(*mut XrrCrtcInfo);
type XrrQueryExtensionFn = unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_int;
type XrrQueryVersionFn = unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_int;
type XrrSelectInputFn = unsafe extern "C" fn(*mut c_void, c_ulong, c_int);

#[derive(Clone, Copy)]
pub(super) struct XrandrEventApi {
    pub(super) query_extension: XrrQueryExtensionFn,
    pub(super) query_version: XrrQueryVersionFn,
    pub(super) select_input: XrrSelectInputFn,
}

type XFixesQueryExtensionFn = unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_int;
type XFixesSelectSelectionInputFn = unsafe extern "C" fn(*mut c_void, c_ulong, c_ulong, c_ulong);

type XTestQueryExtensionFn =
    unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int, *mut c_int, *mut c_int) -> c_int;
type XTestFakeKeyEventFn = unsafe extern "C" fn(*mut c_void, c_uint, c_int, c_ulong) -> c_int;

#[repr(C)]
struct XImageFuncs {
    _create_image: *const c_void,
    destroy_image: Option<unsafe extern "C" fn(*mut XImage) -> c_int>,
    get_pixel: Option<unsafe extern "C" fn(*mut XImage, c_int, c_int) -> c_ulong>,
    _put_pixel: *const c_void,
    _sub_image: *const c_void,
    _add_pixel: *const c_void,
}

#[repr(C)]
pub(crate) struct XImage {
    pub(crate) width: c_int,
    pub(crate) height: c_int,
    _xoffset: c_int,
    _format: c_int,
    _data: *mut c_char,
    _byte_order: c_int,
    _bitmap_unit: c_int,
    _bitmap_bit_order: c_int,
    _bitmap_pad: c_int,
    _depth: c_int,
    _bytes_per_line: c_int,
    _bits_per_pixel: c_int,
    pub(crate) red_mask: c_ulong,
    pub(crate) green_mask: c_ulong,
    pub(crate) blue_mask: c_ulong,
    _obdata: *mut c_char,
    f: XImageFuncs,
}

type XGetImageFn = unsafe extern "C" fn(
    *mut c_void,
    c_ulong,
    c_int,
    c_int,
    c_uint,
    c_uint,
    c_ulong,
    c_int,
) -> *mut XImage;
type XGetPixelFn = unsafe extern "C" fn(*mut XImage, c_int, c_int) -> c_ulong;
type XDestroyImageFn = unsafe extern "C" fn(*mut XImage) -> c_int;

pub(crate) struct X11Api {
    init_threads: unsafe extern "C" fn() -> c_int,
    open_display: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    close_display: unsafe extern "C" fn(*mut c_void) -> c_int,
    set_error_handler: unsafe extern "C" fn(Option<XErrorHandler>) -> Option<XErrorHandler>,
    pub(crate) connection_number: unsafe extern "C" fn(*mut c_void) -> c_int,
    pub(crate) default_root_window: unsafe extern "C" fn(*mut c_void) -> c_ulong,
    pub(super) default_screen: unsafe extern "C" fn(*mut c_void) -> c_int,
    pub(super) display_width: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    pub(super) display_height: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    pub(crate) intern_atom: unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_ulong,
    pub(crate) get_atom_name: unsafe extern "C" fn(*mut c_void, c_ulong) -> *mut c_char,
    pub(crate) get_window_property: unsafe extern "C" fn(
        *mut c_void,
        c_ulong,
        c_ulong,
        c_long,
        c_long,
        c_int,
        c_ulong,
        *mut c_ulong,
        *mut c_int,
        *mut c_ulong,
        *mut c_ulong,
        *mut *mut c_uchar,
    ) -> c_int,
    pub(crate) change_property: unsafe extern "C" fn(
        *mut c_void,
        c_ulong,
        c_ulong,
        c_ulong,
        c_int,
        c_int,
        *const c_uchar,
        c_int,
    ) -> c_int,
    pub(crate) delete_property: unsafe extern "C" fn(*mut c_void, c_ulong, c_ulong) -> c_int,
    pub(crate) create_simple_window: unsafe extern "C" fn(
        *mut c_void,
        c_ulong,
        c_int,
        c_int,
        c_uint,
        c_uint,
        c_uint,
        c_ulong,
        c_ulong,
    ) -> c_ulong,
    pub(crate) destroy_window: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
    pub(crate) select_input: unsafe extern "C" fn(*mut c_void, c_ulong, c_long) -> c_int,
    pub(crate) convert_selection:
        unsafe extern "C" fn(*mut c_void, c_ulong, c_ulong, c_ulong, c_ulong, c_ulong) -> c_int,
    pub(crate) get_selection_owner: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_ulong,
    pub(crate) set_selection_owner:
        unsafe extern "C" fn(*mut c_void, c_ulong, c_ulong, c_ulong) -> c_int,
    pub(crate) query_pointer: unsafe extern "C" fn(
        *mut c_void,
        c_ulong,
        *mut c_ulong,
        *mut c_ulong,
        *mut c_int,
        *mut c_int,
        *mut c_int,
        *mut c_int,
        *mut c_uint,
    ) -> c_int,
    pub(super) get_geometry: unsafe extern "C" fn(
        *mut c_void,
        c_ulong,
        *mut c_ulong,
        *mut c_int,
        *mut c_int,
        *mut c_uint,
        *mut c_uint,
        *mut c_uint,
        *mut c_uint,
    ) -> c_int,
    pub(crate) translate_coordinates: unsafe extern "C" fn(
        *mut c_void,
        c_ulong,
        c_ulong,
        c_int,
        c_int,
        *mut c_int,
        *mut c_int,
        *mut c_ulong,
    ) -> c_int,
    pub(super) move_window: unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_int) -> c_int,
    pub(super) move_resize_window:
        unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_int, c_uint, c_uint) -> c_int,
    pub(super) raise_window: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
    pub(super) map_raised: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
    pub(super) unmap_window: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
    pub(super) set_input_focus: unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_ulong) -> c_int,
    pub(super) query_tree: unsafe extern "C" fn(
        *mut c_void,
        c_ulong,
        *mut c_ulong,
        *mut c_ulong,
        *mut *mut c_ulong,
        *mut c_uint,
    ) -> c_int,
    pub(super) get_input_focus:
        unsafe extern "C" fn(*mut c_void, *mut c_ulong, *mut c_int) -> c_int,

    pub(crate) grab_pointer: unsafe extern "C" fn(
        *mut c_void,
        c_ulong,
        c_int,
        c_uint,
        c_int,
        c_int,
        c_ulong,
        c_ulong,
        c_ulong,
    ) -> c_int,
    pub(crate) ungrab_pointer: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
    pub(crate) query_keymap: unsafe extern "C" fn(*mut c_void, *mut c_char) -> c_int,
    pub(crate) keysym_to_keycode: unsafe extern "C" fn(*mut c_void, c_ulong) -> u8,
    pub(crate) send_event:
        unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_long, *mut XEvent) -> c_int,
    pub(crate) pending: unsafe extern "C" fn(*mut c_void) -> c_int,
    pub(crate) next_event: unsafe extern "C" fn(*mut c_void, *mut XEvent) -> c_int,
    pub(crate) flush: unsafe extern "C" fn(*mut c_void) -> c_int,
    pub(super) sync: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    pub(crate) free: unsafe extern "C" fn(*mut c_void) -> c_int,
    pub(super) xrr_get_monitors: Option<XrrGetMonitorsFn>,
    pub(super) xrr_free_monitors: Option<XrrFreeMonitorsFn>,
    pub(super) xrr_get_screen_resources_current: Option<XrrGetScreenResourcesCurrentFn>,
    pub(super) xrr_free_screen_resources: Option<XrrFreeScreenResourcesFn>,
    pub(super) xrr_get_crtc_info: Option<XrrGetCrtcInfoFn>,
    pub(super) xrr_free_crtc_info: Option<XrrFreeCrtcInfoFn>,
    pub(super) xrandr_events: Option<XrandrEventApi>,
    pub(crate) xfixes_query_extension: Option<XFixesQueryExtensionFn>,
    pub(crate) xfixes_select_selection_input: Option<XFixesSelectSelectionInputFn>,
    xtest_query_extension: Option<XTestQueryExtensionFn>,
    xtest_fake_key_event: Option<XTestFakeKeyEventFn>,
    get_image: Option<XGetImageFn>,
    get_pixel: Option<XGetPixelFn>,
    destroy_image: Option<XDestroyImageFn>,
}

// SAFETY: Resolved dynamic library function pointers remain immutable for the process lifetime.
unsafe impl Send for X11Api {}
// SAFETY: Function pointers are stateless; individual `Display*` connections are either locked or private.
unsafe impl Sync for X11Api {}

static X11_API: OnceLock<Option<X11Api>> = OnceLock::new();
// XInitThreads protects Xlib, but libXtst shares extension records across displays.
// XCloseDisplay runs the removal callback even on a private probe connection.
static XTEST_REGISTRY: Mutex<()> = Mutex::new(());
static X11_THREADS_INIT: Once = Once::new();
static X11_ERR_HANDLER_INIT: Once = Once::new();

pub(crate) fn has_display_env() -> bool {
    std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
}

fn ensure_x11_threads_initialized(api: &X11Api) {
    X11_THREADS_INIT.call_once(|| {
        // SAFETY: `XInitThreads` is idempotent in libX11 and enables internal Xlib locking before
        // any `XOpenDisplay` call across the entire process.
        unsafe {
            let _ = (api.init_threads)();
        }
    });
}

/// Ensures `XInitThreads()` has been invoked before external X11 consumers (such as
/// `global-hotkey`) open their own Xlib connections.
pub(crate) fn init_x11_threads_if_available() {
    if let Some(api) = load_x11_api() {
        ensure_x11_threads_initialized(api);
    }
}

/// Opens a new X11 `Display*` connection after guaranteeing `XInitThreads()` has run and `$DISPLAY`
/// is configured.
pub(crate) fn open_x11_display(api: &X11Api) -> *mut c_void {
    if !has_display_env() {
        return null_mut();
    }
    ensure_x11_threads_initialized(api);
    // SAFETY: `XInitThreads` has been invoked via `ensure_x11_threads_initialized`; passing null
    // connects to the active `$DISPLAY` server.
    let dpy = unsafe { (api.open_display)(null()) };
    if !dpy.is_null() {
        // A reused address must not be published until the previous close has retired it.
        let _registry = XTEST_REGISTRY.lock().unwrap_or_else(|err| err.into_inner());
        register_owned_x11_display(dpy);
    }
    dpy
}

/// Closes a ClipboardX-owned `Display*` connection and removes it from `OWNED_X11_DISPLAYS`
/// *after* `XCloseDisplay` flushes any pending protocol errors.
pub(crate) unsafe fn close_x11_display(api: &X11Api, dpy: *mut c_void) {
    if !dpy.is_null() {
        // SAFETY: Caller passes an active `Display*` handle returned by `open_x11_display`.
        unsafe {
            let _registry = XTEST_REGISTRY.lock().unwrap_or_else(|err| err.into_inner());
            let _ = (api.close_display)(dpy);
            unregister_owned_x11_display(dpy);
        }
    }
}

pub(crate) fn load_x11_api() -> Option<&'static X11Api> {
    X11_API
        .get_or_init(|| {
            // SAFETY: Dynamically resolves `libX11.so.6` and optional `libXrandr.so.2`,
            // `libXfixes.so.3`, and `libXtst.so.6` symbols once for the process lifetime.
            unsafe { x11_loader::resolve_x11_api() }
        })
        .as_ref()
}

struct ProbeDisplay {
    api: &'static X11Api,
    dpy: *mut c_void,
}

impl ProbeDisplay {
    fn open() -> Option<Self> {
        if !has_display_env() {
            return None;
        }
        let api = load_x11_api()?;
        let dpy = open_x11_display(api);
        if dpy.is_null() {
            return None;
        }
        Some(Self { api, dpy })
    }

    fn supports_xtest(&self) -> bool {
        // SAFETY: This private display remains live for the entire borrow.
        unsafe { query_xtest(self.api, self.dpy) }
    }
}

impl Drop for ProbeDisplay {
    fn drop(&mut self) {
        // SAFETY: This guard uniquely owns the display returned by open_x11_display.
        unsafe { close_x11_display(self.api, self.dpy) }
    }
}

/// Check the live server without retaining a capability result across sessions.
pub(crate) fn probe_x11_and_xtest(check_xtest: bool) -> (bool, bool) {
    let Some(display) = ProbeDisplay::open() else {
        return (false, false);
    };
    (true, check_xtest && display.supports_xtest())
}

/// The caller must keep the display open for the duration of the query.
pub(super) unsafe fn query_xtest(api: &X11Api, dpy: *mut c_void) -> bool {
    let (Some(query), Some(_)) = (api.xtest_query_extension, api.xtest_fake_key_event) else {
        return false;
    };
    let (mut event, mut error, mut major, mut minor) = (0, 0, 0, 0);
    let _registry = XTEST_REGISTRY.lock().unwrap_or_else(|err| err.into_inner());
    // SAFETY: The caller owns the live display and each output points to a distinct integer.
    unsafe { query(dpy, &mut event, &mut error, &mut major, &mut minor) != 0 }
}

/// The caller must own a live display for the duration of the request.
pub(super) unsafe fn send_xtest_key(
    api: &X11Api,
    dpy: *mut c_void,
    keycode: u8,
    pressed: bool,
) -> bool {
    let Some(send) = api.xtest_fake_key_event else {
        return false;
    };
    if keycode == 0 {
        return false;
    }
    let _registry = XTEST_REGISTRY.lock().unwrap_or_else(|err| err.into_inner());
    // SAFETY: The caller owns the live display and the keycode is nonzero.
    unsafe {
        send(
            dpy,
            c_uint::from(keycode),
            c_int::from(pressed),
            CURRENT_TIME,
        ) != 0
    }
}

/// Reads a single format-32 X11 property word on an arbitrary `Display*` connection.
pub(crate) fn read_single_long_prop_raw(
    api: &X11Api,
    dpy: *mut c_void,
    win: c_ulong,
    prop: c_ulong,
    req_type: c_ulong,
) -> Option<c_long> {
    let mut actual_type: c_ulong = 0;
    let mut actual_format: c_int = 0;
    let mut nitems: c_ulong = 0;
    let mut bytes_after: c_ulong = 0;
    let mut data: *mut c_uchar = null_mut();
    // SAFETY: Queries a single format-32 property value on `win` and frees the buffer via `XFree`.
    let status = unsafe {
        (api.get_window_property)(
            dpy,
            win,
            prop,
            0,
            1,
            0,
            req_type,
            &mut actual_type,
            &mut actual_format,
            &mut nitems,
            &mut bytes_after,
            &mut data,
        )
    };
    if status != 0 || data.is_null() {
        return None;
    }
    let val = if nitems >= 1 && actual_format == 32 {
        // SAFETY: `actual_format == 32` stores at least 1 `c_long`; `read_unaligned` avoids alignment UB.
        Some(unsafe { std::ptr::read_unaligned(data.cast::<c_long>()) })
    } else {
        None
    };
    // SAFETY: Releases the property buffer allocated by `XGetWindowProperty`.
    unsafe {
        let _ = (api.free)(data.cast());
    }
    val
}

#[path = "x11_pixel_sampler.rs"]
mod x11_pixel_sampler;
pub(crate) use x11_pixel_sampler::{sample_x11_root_pixel_grid, supports_x11_screen_color_picker};

#[cfg(test)]
#[path = "x11_tests.rs"]
mod tests;
