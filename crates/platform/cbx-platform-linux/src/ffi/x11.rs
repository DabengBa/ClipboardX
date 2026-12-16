//! Unified dynamic `dlopen` loader for `libX11.so.6` and optional `libXrandr.so.2`,
//! `libXfixes.so.3`, and `libXtst.so.6` extensions.
//!
//! Guarantees a single process-wide idempotent `XInitThreads()` initialization before any
//! `XOpenDisplay` call across display geometry, window framing, focus tracking, clipboard
//! ownership/watching, XTest synthetic input, and XDND v5 drag-out.

use std::ffi::{c_char, c_int, c_long, c_uchar, c_uint, c_ulong, c_ushort, c_void};
use std::ptr::{null, null_mut};
use std::sync::{Mutex, Once, OnceLock};

use cbx_model::{RgbColor, ScreenPixelGrid};
use cbx_platform_shared::{compute_root_clipped_grid_region, extract_masked_pixel_rgb};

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
pub(crate) const GRAB_MODE_ASYNC: c_int = 1;
pub(crate) const PROPERTY_NEW_VALUE: c_int = 0;
pub(crate) const PROPERTY_DELETE: c_int = 1;

pub(crate) const XA_ATOM: c_ulong = 4;
pub(crate) const XA_CARDINAL: c_ulong = 6;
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

const fn is_benign_x11_async_error_code(error_code: u8) -> bool {
    // BadWindow(3), BadAtom(5), BadMatch(8), BadDrawable(9), BadAccess(10), BadLength(16)
    matches!(error_code, 3 | 5 | 8 | 9 | 10 | 16)
}

unsafe extern "C" fn x11_chained_error_handler(dpy: *mut c_void, err: *mut c_void) -> c_int {
    if !err.is_null() {
        // SAFETY: Xlib guarantees `err` points to a valid `XErrorEvent` during error dispatch.
        let code = unsafe { (*(err.cast::<XErrorEvent>())).error_code };
        if is_benign_x11_async_error_code(code) {
            return 0;
        }
    }
    let prev = PREV_X11_ERROR_HANDLER.load(std::sync::atomic::Ordering::Acquire);
    if prev != 0 && prev != (x11_chained_error_handler as *const () as usize) {
        // SAFETY: `prev` is the non-null `XErrorHandler` previously returned by `XSetErrorHandler`.
        let prev_fn: XErrorHandler = unsafe { std::mem::transmute(prev) };
        return unsafe { prev_fn(dpy, err) };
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
    pub(crate) _time: c_ulong,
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
    pub(crate) close_display: unsafe extern "C" fn(*mut c_void) -> c_int,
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
    pub(super) get_input_focus:
        unsafe extern "C" fn(*mut c_void, *mut c_ulong, *mut c_int) -> c_int,
    pub(crate) query_tree: unsafe extern "C" fn(
        *mut c_void,
        c_ulong,
        *mut c_ulong,
        *mut c_ulong,
        *mut *mut c_ulong,
        *mut c_uint,
    ) -> c_int,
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
    pub(crate) xfixes_query_extension: Option<XFixesQueryExtensionFn>,
    pub(crate) xfixes_select_selection_input: Option<XFixesSelectSelectionInputFn>,
    pub(super) xtest_query_extension: Option<XTestQueryExtensionFn>,
    pub(super) xtest_fake_key_event: Option<XTestFakeKeyEventFn>,
    get_image: Option<XGetImageFn>,
    get_pixel: Option<XGetPixelFn>,
    destroy_image: Option<XDestroyImageFn>,
}

// SAFETY: Resolved dynamic library function pointers remain immutable for the process lifetime.
unsafe impl Send for X11Api {}
// SAFETY: Function pointers are stateless; individual `Display*` connections are either locked or private.
unsafe impl Sync for X11Api {}

static X11_API: OnceLock<Option<X11Api>> = OnceLock::new();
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
    unsafe { (api.open_display)(null()) }
}

pub(crate) fn load_x11_api() -> Option<&'static X11Api> {
    X11_API
        .get_or_init(|| {
            // SAFETY: Dynamically resolves `libX11.so.6` and optional `libXrandr.so.2`,
            // `libXfixes.so.3`, and `libXtst.so.6` symbols once for the process lifetime.
            unsafe {
                let lib = dlopen(c"libX11.so.6".as_ptr(), RTLD_LAZY | RTLD_LOCAL);
                if lib.is_null() {
                    return None;
                }
                macro_rules! sym {
                    ($name:expr, $ty:ty) => {{
                        let p = dlsym(lib, $name.as_ptr());
                        if p.is_null() {
                            return None;
                        }
                        std::mem::transmute::<*mut c_void, $ty>(p)
                    }};
                }

                let xrr = dlopen(c"libXrandr.so.2".as_ptr(), RTLD_LAZY | RTLD_LOCAL);
                let (
                    xrr_get_monitors,
                    xrr_free_monitors,
                    xrr_get_screen_resources_current,
                    xrr_free_screen_resources,
                    xrr_get_crtc_info,
                    xrr_free_crtc_info,
                ) = if !xrr.is_null() {
                    let gm = dlsym(xrr, c"XRRGetMonitors".as_ptr());
                    let fm = dlsym(xrr, c"XRRFreeMonitors".as_ptr());
                    let mon_pair = if !gm.is_null() && !fm.is_null() {
                        (
                            Some(std::mem::transmute::<*mut c_void, XrrGetMonitorsFn>(gm)),
                            Some(std::mem::transmute::<*mut c_void, XrrFreeMonitorsFn>(fm)),
                        )
                    } else {
                        (None, None)
                    };

                    let gsr = dlsym(xrr, c"XRRGetScreenResourcesCurrent".as_ptr());
                    let fsr = dlsym(xrr, c"XRRFreeScreenResources".as_ptr());
                    let gci = dlsym(xrr, c"XRRGetCrtcInfo".as_ptr());
                    let fci = dlsym(xrr, c"XRRFreeCrtcInfo".as_ptr());
                    let crtc_tuple = if !gsr.is_null()
                        && !fsr.is_null()
                        && !gci.is_null()
                        && !fci.is_null()
                    {
                        (
                            Some(std::mem::transmute::<
                                *mut c_void,
                                XrrGetScreenResourcesCurrentFn,
                            >(gsr)),
                            Some(std::mem::transmute::<*mut c_void, XrrFreeScreenResourcesFn>(fsr)),
                            Some(std::mem::transmute::<*mut c_void, XrrGetCrtcInfoFn>(gci)),
                            Some(std::mem::transmute::<*mut c_void, XrrFreeCrtcInfoFn>(fci)),
                        )
                    } else {
                        (None, None, None, None)
                    };
                    (
                        mon_pair.0,
                        mon_pair.1,
                        crtc_tuple.0,
                        crtc_tuple.1,
                        crtc_tuple.2,
                        crtc_tuple.3,
                    )
                } else {
                    (None, None, None, None, None, None)
                };

                let xfixes = dlopen(c"libXfixes.so.3".as_ptr(), RTLD_LAZY | RTLD_LOCAL);
                let (xfixes_query_extension, xfixes_select_selection_input) = if !xfixes.is_null() {
                    let q = dlsym(xfixes, c"XFixesQueryExtension".as_ptr());
                    let s = dlsym(xfixes, c"XFixesSelectSelectionInput".as_ptr());
                    if !q.is_null() && !s.is_null() {
                        (
                            Some(std::mem::transmute::<*mut c_void, XFixesQueryExtensionFn>(
                                q,
                            )),
                            Some(std::mem::transmute::<
                                *mut c_void,
                                XFixesSelectSelectionInputFn,
                            >(s)),
                        )
                    } else {
                        (None, None)
                    }
                } else {
                    (None, None)
                };

                let xtst = dlopen(c"libXtst.so.6".as_ptr(), RTLD_LAZY | RTLD_LOCAL);
                let (xtest_query_extension, xtest_fake_key_event) = if !xtst.is_null() {
                    let q = dlsym(xtst, c"XTestQueryExtension".as_ptr());
                    let fk = dlsym(xtst, c"XTestFakeKeyEvent".as_ptr());
                    if !q.is_null() && !fk.is_null() {
                        (
                            Some(std::mem::transmute::<*mut c_void, XTestQueryExtensionFn>(q)),
                            Some(std::mem::transmute::<*mut c_void, XTestFakeKeyEventFn>(fk)),
                        )
                    } else {
                        (None, None)
                    }
                } else {
                    (None, None)
                };

                let get_image_ptr = dlsym(lib, c"XGetImage".as_ptr());
                let get_image = if !get_image_ptr.is_null() {
                    Some(std::mem::transmute::<*mut c_void, XGetImageFn>(
                        get_image_ptr,
                    ))
                } else {
                    None
                };
                let get_pixel_ptr = dlsym(lib, c"XGetPixel".as_ptr());
                let get_pixel = if !get_pixel_ptr.is_null() {
                    Some(std::mem::transmute::<*mut c_void, XGetPixelFn>(
                        get_pixel_ptr,
                    ))
                } else {
                    None
                };
                let destroy_image_ptr = dlsym(lib, c"XDestroyImage".as_ptr());
                let destroy_image = if !destroy_image_ptr.is_null() {
                    Some(std::mem::transmute::<*mut c_void, XDestroyImageFn>(
                        destroy_image_ptr,
                    ))
                } else {
                    None
                };

                let api = X11Api {
                    init_threads: sym!(c"XInitThreads", unsafe extern "C" fn() -> c_int),
                    open_display: sym!(
                        c"XOpenDisplay",
                        unsafe extern "C" fn(*const c_char) -> *mut c_void
                    ),
                    close_display: sym!(
                        c"XCloseDisplay",
                        unsafe extern "C" fn(*mut c_void) -> c_int
                    ),
                    set_error_handler: sym!(
                        c"XSetErrorHandler",
                        unsafe extern "C" fn(Option<XErrorHandler>) -> Option<XErrorHandler>
                    ),
                    connection_number: sym!(
                        c"XConnectionNumber",
                        unsafe extern "C" fn(*mut c_void) -> c_int
                    ),
                    default_root_window: sym!(
                        c"XDefaultRootWindow",
                        unsafe extern "C" fn(*mut c_void) -> c_ulong
                    ),
                    default_screen: sym!(
                        c"XDefaultScreen",
                        unsafe extern "C" fn(*mut c_void) -> c_int
                    ),
                    display_width: sym!(
                        c"XDisplayWidth",
                        unsafe extern "C" fn(*mut c_void, c_int) -> c_int
                    ),
                    display_height: sym!(
                        c"XDisplayHeight",
                        unsafe extern "C" fn(*mut c_void, c_int) -> c_int
                    ),
                    intern_atom: sym!(
                        c"XInternAtom",
                        unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_ulong
                    ),
                    get_atom_name: sym!(
                        c"XGetAtomName",
                        unsafe extern "C" fn(*mut c_void, c_ulong) -> *mut c_char
                    ),
                    get_window_property: sym!(
                        c"XGetWindowProperty",
                        unsafe extern "C" fn(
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
                        ) -> c_int
                    ),
                    change_property: sym!(
                        c"XChangeProperty",
                        unsafe extern "C" fn(
                            *mut c_void,
                            c_ulong,
                            c_ulong,
                            c_ulong,
                            c_int,
                            c_int,
                            *const c_uchar,
                            c_int,
                        ) -> c_int
                    ),
                    delete_property: sym!(
                        c"XDeleteProperty",
                        unsafe extern "C" fn(*mut c_void, c_ulong, c_ulong) -> c_int
                    ),
                    create_simple_window: sym!(
                        c"XCreateSimpleWindow",
                        unsafe extern "C" fn(
                            *mut c_void,
                            c_ulong,
                            c_int,
                            c_int,
                            c_uint,
                            c_uint,
                            c_uint,
                            c_ulong,
                            c_ulong,
                        ) -> c_ulong
                    ),
                    destroy_window: sym!(
                        c"XDestroyWindow",
                        unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int
                    ),
                    select_input: sym!(
                        c"XSelectInput",
                        unsafe extern "C" fn(*mut c_void, c_ulong, c_long) -> c_int
                    ),
                    convert_selection: sym!(
                        c"XConvertSelection",
                        unsafe extern "C" fn(
                            *mut c_void,
                            c_ulong,
                            c_ulong,
                            c_ulong,
                            c_ulong,
                            c_ulong,
                        ) -> c_int
                    ),
                    get_selection_owner: sym!(
                        c"XGetSelectionOwner",
                        unsafe extern "C" fn(*mut c_void, c_ulong) -> c_ulong
                    ),
                    set_selection_owner: sym!(
                        c"XSetSelectionOwner",
                        unsafe extern "C" fn(*mut c_void, c_ulong, c_ulong, c_ulong) -> c_int
                    ),
                    query_pointer: sym!(
                        c"XQueryPointer",
                        unsafe extern "C" fn(
                            *mut c_void,
                            c_ulong,
                            *mut c_ulong,
                            *mut c_ulong,
                            *mut c_int,
                            *mut c_int,
                            *mut c_int,
                            *mut c_int,
                            *mut c_uint,
                        ) -> c_int
                    ),
                    get_geometry: sym!(
                        c"XGetGeometry",
                        unsafe extern "C" fn(
                            *mut c_void,
                            c_ulong,
                            *mut c_ulong,
                            *mut c_int,
                            *mut c_int,
                            *mut c_uint,
                            *mut c_uint,
                            *mut c_uint,
                            *mut c_uint,
                        ) -> c_int
                    ),
                    translate_coordinates: sym!(
                        c"XTranslateCoordinates",
                        unsafe extern "C" fn(
                            *mut c_void,
                            c_ulong,
                            c_ulong,
                            c_int,
                            c_int,
                            *mut c_int,
                            *mut c_int,
                            *mut c_ulong,
                        ) -> c_int
                    ),
                    move_window: sym!(
                        c"XMoveWindow",
                        unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_int) -> c_int
                    ),
                    move_resize_window: sym!(
                        c"XMoveResizeWindow",
                        unsafe extern "C" fn(
                            *mut c_void,
                            c_ulong,
                            c_int,
                            c_int,
                            c_uint,
                            c_uint,
                        ) -> c_int
                    ),
                    raise_window: sym!(
                        c"XRaiseWindow",
                        unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int
                    ),
                    map_raised: sym!(
                        c"XMapRaised",
                        unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int
                    ),
                    unmap_window: sym!(
                        c"XUnmapWindow",
                        unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int
                    ),
                    set_input_focus: sym!(
                        c"XSetInputFocus",
                        unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_ulong) -> c_int
                    ),
                    get_input_focus: sym!(
                        c"XGetInputFocus",
                        unsafe extern "C" fn(*mut c_void, *mut c_ulong, *mut c_int) -> c_int
                    ),
                    query_tree: sym!(
                        c"XQueryTree",
                        unsafe extern "C" fn(
                            *mut c_void,
                            c_ulong,
                            *mut c_ulong,
                            *mut c_ulong,
                            *mut *mut c_ulong,
                            *mut c_uint,
                        ) -> c_int
                    ),
                    grab_pointer: sym!(
                        c"XGrabPointer",
                        unsafe extern "C" fn(
                            *mut c_void,
                            c_ulong,
                            c_int,
                            c_uint,
                            c_int,
                            c_int,
                            c_ulong,
                            c_ulong,
                            c_ulong,
                        ) -> c_int
                    ),
                    ungrab_pointer: sym!(
                        c"XUngrabPointer",
                        unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int
                    ),
                    query_keymap: sym!(
                        c"XQueryKeymap",
                        unsafe extern "C" fn(*mut c_void, *mut c_char) -> c_int
                    ),
                    keysym_to_keycode: sym!(
                        c"XKeysymToKeycode",
                        unsafe extern "C" fn(*mut c_void, c_ulong) -> u8
                    ),
                    send_event: sym!(
                        c"XSendEvent",
                        unsafe extern "C" fn(
                            *mut c_void,
                            c_ulong,
                            c_int,
                            c_long,
                            *mut XEvent,
                        ) -> c_int
                    ),
                    pending: sym!(c"XPending", unsafe extern "C" fn(*mut c_void) -> c_int),
                    next_event: sym!(
                        c"XNextEvent",
                        unsafe extern "C" fn(*mut c_void, *mut XEvent) -> c_int
                    ),
                    flush: sym!(c"XFlush", unsafe extern "C" fn(*mut c_void) -> c_int),
                    sync: sym!(c"XSync", unsafe extern "C" fn(*mut c_void, c_int) -> c_int),
                    free: sym!(c"XFree", unsafe extern "C" fn(*mut c_void) -> c_int),
                    xrr_get_monitors,
                    xrr_free_monitors,
                    xrr_get_screen_resources_current,
                    xrr_free_screen_resources,
                    xrr_get_crtc_info,
                    xrr_free_crtc_info,
                    xfixes_query_extension,
                    xfixes_select_selection_input,
                    xtest_query_extension,
                    xtest_fake_key_event,
                    get_image,
                    get_pixel,
                    destroy_image,
                };

                ensure_x11_threads_initialized(&api);
                X11_ERR_HANDLER_INIT.call_once(|| {
                    if let Some(prev) = (api.set_error_handler)(Some(x11_chained_error_handler)) {
                        let prev_addr = prev as *const () as usize;
                        if prev_addr != (x11_chained_error_handler as *const () as usize) {
                            PREV_X11_ERROR_HANDLER
                                .store(prev_addr, std::sync::atomic::Ordering::Release);
                        }
                    }
                });
                Some(api)
            }
        })
        .as_ref()
}

/// Probes whether `$DISPLAY` connects to a live X11 server and (when `check_xtest` is `true`)
/// whether `libXtst.so.6` and the server-side `XTEST` extension are available.
pub(crate) fn probe_x11_and_xtest(check_xtest: bool) -> (bool, bool) {
    if !has_display_env() {
        return (false, false);
    }
    let Some(api) = load_x11_api() else {
        return (false, false);
    };
    let dpy = open_x11_display(api);
    if dpy.is_null() {
        return (false, false);
    }
    // SAFETY: `dpy` was opened via `open_x11_display` (after `XInitThreads`); queries XTEST
    // extension availability when requested and closes `dpy` immediately.
    unsafe {
        let has_xtest = if check_xtest && api.xtest_fake_key_event.is_some() {
            if let Some(query_ext) = api.xtest_query_extension {
                let mut ev_base: c_int = 0;
                let mut err_base: c_int = 0;
                let mut major: c_int = 0;
                let mut minor: c_int = 0;
                query_ext(dpy, &mut ev_base, &mut err_base, &mut major, &mut minor) != 0
            } else {
                false
            }
        } else {
            false
        };
        let _ = (api.close_display)(dpy);
        (true, has_xtest)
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

struct XImageGuard {
    api: &'static X11Api,
    img: *mut XImage,
}

impl Drop for XImageGuard {
    fn drop(&mut self) {
        if !self.img.is_null() {
            // SAFETY: `self.img` is an owned `XImage*` returned by `XGetImage`; frees both the
            // pixel plane and header structure via `XDestroyImage` (or its vtable fallback).
            unsafe {
                if let Some(destroy_fn) = self.api.destroy_image {
                    let _ = destroy_fn(self.img);
                } else if let Some(vtable_destroy) = (*self.img).f.destroy_image {
                    let _ = vtable_destroy(self.img);
                }
            }
            self.img = null_mut();
        }
    }
}

struct X11PixelSampler {
    api: &'static X11Api,
    dpy: *mut c_void,
}

// SAFETY: `X11PixelSampler` is accessed exclusively under `X11_PIXEL_SAMPLER`'s `Mutex`.
unsafe impl Send for X11PixelSampler {}

impl Drop for X11PixelSampler {
    fn drop(&mut self) {
        if !self.dpy.is_null() {
            // SAFETY: Closes the dedicated X11 `Display*` connection opened by `open_x11_display`.
            unsafe {
                let _ = (self.api.close_display)(self.dpy);
            }
            self.dpy = null_mut();
        }
    }
}

static X11_PIXEL_SAMPLER: Mutex<Option<X11PixelSampler>> = Mutex::new(None);

fn with_pixel_sampler<R>(f: impl FnOnce(&mut X11PixelSampler) -> R) -> Option<R> {
    if !has_display_env() {
        return None;
    }
    let api = load_x11_api()?;
    let mut guard = X11_PIXEL_SAMPLER.lock().ok()?;
    if guard.is_none() {
        let dpy = open_x11_display(api);
        if dpy.is_null() {
            return None;
        }
        *guard = Some(X11PixelSampler { api, dpy });
    }
    guard.as_mut().map(f)
}

impl X11PixelSampler {
    fn root_dimensions(&self, root: c_ulong) -> Option<(i32, i32)> {
        let mut geom_root: c_ulong = 0;
        let mut x: c_int = 0;
        let mut y: c_int = 0;
        let mut w: c_uint = 0;
        let mut h: c_uint = 0;
        let mut border: c_uint = 0;
        let mut depth: c_uint = 0;
        // SAFETY: Queries current geometry of `root` on `self.dpy`.
        let ok = unsafe {
            (self.api.get_geometry)(
                self.dpy,
                root,
                &mut geom_root,
                &mut x,
                &mut y,
                &mut w,
                &mut h,
                &mut border,
                &mut depth,
            )
        };
        if ok != 0
            && let (Ok(rw), Ok(rh)) = (i32::try_from(w), i32::try_from(h))
            && rw > 0
            && rh > 0
        {
            return Some((rw, rh));
        }
        // SAFETY: Falls back to default X11 screen dimensions when `XGetGeometry` fails.
        let (dw, dh) = unsafe {
            let scr = (self.api.default_screen)(self.dpy);
            (
                (self.api.display_width)(self.dpy, scr),
                (self.api.display_height)(self.dpy, scr),
            )
        };
        if dw > 0 && dh > 0 {
            Some((dw, dh))
        } else {
            None
        }
    }
}

/// Returns `true` when an X11 display connection and `XGetImage` are genuinely available
/// (returning `false` in pure-Wayland sessions without an X11 display connection).
pub(crate) fn supports_x11_screen_color_picker() -> bool {
    with_pixel_sampler(|sampler| sampler.api.get_image.is_some()).unwrap_or(false)
}

/// Samples a `(2 * radius + 1)^2` pixel grid around `(center_x, center_y)` from the X11 root
/// window, clipping against `(0, 0, root_w, root_h)` first to prevent `BadMatch` XErrors and
/// filling out-of-bounds edge pixels with black (`#000000`).
pub(crate) fn sample_x11_root_pixel_grid(
    center_x: i32,
    center_y: i32,
    radius: u32,
) -> Option<ScreenPixelGrid> {
    with_pixel_sampler(|sampler| {
        let get_image = sampler.api.get_image?;
        // SAFETY: Queries the default root window XID on `sampler.dpy`.
        let root = unsafe { (sampler.api.default_root_window)(sampler.dpy) };
        let (root_w, root_h) = sampler.root_dimensions(root)?;
        let region = compute_root_clipped_grid_region(center_x, center_y, radius, root_w, root_h)?;

        let side = region.side_len as usize;
        let mut pixels = vec![RgbColor::new(0, 0, 0); side.checked_mul(side)?];

        if let Some((src_x, src_y, sub_w, sub_h)) = region.root_subrect {
            // SAFETY: `(src_x, src_y, sub_w, sub_h)` has been clipped strictly within
            // `[0, root_w) x [0, root_h)`; `XImageGuard` frees the returned `XImage*` on exit.
            let raw_img = unsafe {
                get_image(
                    sampler.dpy,
                    root,
                    src_x,
                    src_y,
                    sub_w,
                    sub_h,
                    ALL_PLANES,
                    Z_PIXMAP,
                )
            };
            if raw_img.is_null() {
                return None;
            }
            let guard = XImageGuard {
                api: sampler.api,
                img: raw_img,
            };

            // SAFETY: `guard.img` is non-null and remains valid until `guard` drops at block end.
            let (actual_w, actual_h, rm, gm, bm, vtable_get_pixel) = unsafe {
                let img_ref = &*guard.img;
                let w = u32::try_from(img_ref.width).ok()?.min(sub_w);
                let h = u32::try_from(img_ref.height).ok()?.min(sub_h);
                (
                    w,
                    h,
                    ulong_to_u64(img_ref.red_mask),
                    ulong_to_u64(img_ref.green_mask),
                    ulong_to_u64(img_ref.blue_mask),
                    img_ref.f.get_pixel,
                )
            };
            let pixel_fn = sampler.api.get_pixel.or(vtable_get_pixel)?;

            for row in 0..actual_h {
                for col in 0..actual_w {
                    // SAFETY: `col < actual_w` and `row < actual_h` stay within `guard.img` dimensions.
                    let raw_px = unsafe { pixel_fn(guard.img, col as c_int, row as c_int) };
                    let color = extract_masked_pixel_rgb(ulong_to_u64(raw_px), rm, gm, bm);
                    let dst_row = (region.dst_offset.1 + row) as usize;
                    let dst_col = (region.dst_offset.0 + col) as usize;
                    if let Some(slot) = pixels.get_mut(dst_row * side + dst_col) {
                        *slot = color;
                    }
                }
            }
        }

        ScreenPixelGrid::new(center_x, center_y, region.radius, pixels)
    })
    .flatten()
}
