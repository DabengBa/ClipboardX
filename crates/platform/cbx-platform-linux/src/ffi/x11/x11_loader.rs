//! Dynamic symbol resolution for [`X11Api`]: opens `libX11.so.6` plus optional
//! `libXrandr.so.2`, `libXfixes.so.3`, and `libXtst.so.6` and wires every function pointer.

use std::ffi::{c_char, c_int, c_long, c_uchar, c_uint, c_ulong, c_void};

use super::{
    PREV_X11_ERROR_HANDLER, RTLD_LAZY, RTLD_LOCAL, X11_ERR_HANDLER_INIT, X11Api, XDestroyImageFn,
    XErrorHandler, XEvent, XFixesQueryExtensionFn, XFixesSelectSelectionInputFn, XGetImageFn,
    XGetPixelFn, XTestFakeKeyEventFn, XTestQueryExtensionFn, XrandrEventApi, XrrFreeCrtcInfoFn,
    XrrFreeMonitorsFn, XrrFreeScreenResourcesFn, XrrGetCrtcInfoFn, XrrGetMonitorsFn,
    XrrGetScreenResourcesCurrentFn, XrrQueryExtensionFn, XrrQueryVersionFn, XrrSelectInputFn,
    dlopen, dlsym, ensure_x11_threads_initialized, x11_chained_error_handler,
};

type InitThreadsFn = unsafe extern "C" fn() -> c_int;
type OpenDisplayFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type CloseDisplayFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type SetErrorHandlerFn = unsafe extern "C" fn(Option<XErrorHandler>) -> Option<XErrorHandler>;
type ConnectionNumberFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type DefaultRootWindowFn = unsafe extern "C" fn(*mut c_void) -> c_ulong;
type DefaultScreenFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type DisplayWidthFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type DisplayHeightFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type InternAtomFn = unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_ulong;
type GetAtomNameFn = unsafe extern "C" fn(*mut c_void, c_ulong) -> *mut c_char;
type GetWindowPropertyFn = unsafe extern "C" fn(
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
) -> c_int;
type ChangePropertyFn = unsafe extern "C" fn(
    *mut c_void,
    c_ulong,
    c_ulong,
    c_ulong,
    c_int,
    c_int,
    *const c_uchar,
    c_int,
) -> c_int;
type DeletePropertyFn = unsafe extern "C" fn(*mut c_void, c_ulong, c_ulong) -> c_int;
type CreateSimpleWindowFn = unsafe extern "C" fn(
    *mut c_void,
    c_ulong,
    c_int,
    c_int,
    c_uint,
    c_uint,
    c_uint,
    c_ulong,
    c_ulong,
) -> c_ulong;
type DestroyWindowFn = unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int;
type SelectInputFn = unsafe extern "C" fn(*mut c_void, c_ulong, c_long) -> c_int;
type ConvertSelectionFn =
    unsafe extern "C" fn(*mut c_void, c_ulong, c_ulong, c_ulong, c_ulong, c_ulong) -> c_int;
type GetSelectionOwnerFn = unsafe extern "C" fn(*mut c_void, c_ulong) -> c_ulong;
type SetSelectionOwnerFn = unsafe extern "C" fn(*mut c_void, c_ulong, c_ulong, c_ulong) -> c_int;
type QueryPointerFn = unsafe extern "C" fn(
    *mut c_void,
    c_ulong,
    *mut c_ulong,
    *mut c_ulong,
    *mut c_int,
    *mut c_int,
    *mut c_int,
    *mut c_int,
    *mut c_uint,
) -> c_int;
type GetGeometryFn = unsafe extern "C" fn(
    *mut c_void,
    c_ulong,
    *mut c_ulong,
    *mut c_int,
    *mut c_int,
    *mut c_uint,
    *mut c_uint,
    *mut c_uint,
    *mut c_uint,
) -> c_int;
type TranslateCoordinatesFn = unsafe extern "C" fn(
    *mut c_void,
    c_ulong,
    c_ulong,
    c_int,
    c_int,
    *mut c_int,
    *mut c_int,
    *mut c_ulong,
) -> c_int;
type MoveWindowFn = unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_int) -> c_int;
type MoveResizeWindowFn =
    unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_int, c_uint, c_uint) -> c_int;
type RaiseWindowFn = unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int;
type MapRaisedFn = unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int;
type UnmapWindowFn = unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int;
type SetInputFocusFn = unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_ulong) -> c_int;
type QueryTreeFn = unsafe extern "C" fn(
    *mut c_void,
    c_ulong,
    *mut c_ulong,
    *mut c_ulong,
    *mut *mut c_ulong,
    *mut c_uint,
) -> c_int;
type GetInputFocusFn = unsafe extern "C" fn(*mut c_void, *mut c_ulong, *mut c_int) -> c_int;
type GrabPointerFn = unsafe extern "C" fn(
    *mut c_void,
    c_ulong,
    c_int,
    c_uint,
    c_int,
    c_int,
    c_ulong,
    c_ulong,
    c_ulong,
) -> c_int;
type UngrabPointerFn = unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int;
type QueryKeymapFn = unsafe extern "C" fn(*mut c_void, *mut c_char) -> c_int;
type KeysymToKeycodeFn = unsafe extern "C" fn(*mut c_void, c_ulong) -> u8;
type SendEventFn = unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_long, *mut XEvent) -> c_int;
type PendingFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type NextEventFn = unsafe extern "C" fn(*mut c_void, *mut XEvent) -> c_int;
type FlushFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type SyncFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type FreeFn = unsafe extern "C" fn(*mut c_void) -> c_int;

/// Optional RandR symbols resolved from `libXrandr.so.2` when available.
pub(super) struct XrandrSymbols {
    get_monitors: Option<XrrGetMonitorsFn>,
    free_monitors: Option<XrrFreeMonitorsFn>,
    get_screen_resources_current: Option<XrrGetScreenResourcesCurrentFn>,
    free_screen_resources: Option<XrrFreeScreenResourcesFn>,
    get_crtc_info: Option<XrrGetCrtcInfoFn>,
    free_crtc_info: Option<XrrFreeCrtcInfoFn>,
    events: Option<XrandrEventApi>,
}

/// Optional XFixes symbols resolved from `libXfixes.so.3` when available.
pub(super) struct XfixesSymbols {
    query_extension: Option<XFixesQueryExtensionFn>,
    select_selection_input: Option<XFixesSelectSelectionInputFn>,
}

/// Optional XTest symbols resolved from `libXtst.so.6` when available.
pub(super) struct XtstSymbols {
    query_extension: Option<XTestQueryExtensionFn>,
    fake_key_event: Option<XTestFakeKeyEventFn>,
}

/// Resolves every X11 entry point once for the process lifetime.
///
/// # Safety
/// All returned pointers must refer to the loaded system X11 libraries; callers must only invoke
/// the function pointers with matching ABI arguments.
pub(super) unsafe fn resolve_x11_api() -> Option<X11Api> {
    // SAFETY: Loading `libX11.so.6` and resolving process-wide C symbols; failed lookups return
    // `None` and successful pointers are transmuted to their exact C signatures.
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

        let xrandr = load_xrandr_symbols();
        let xfixes = load_xfixes_symbols();
        let xtst = load_xtst_symbols();
        let (get_image, get_pixel, destroy_image) = load_ximage_symbols(lib);

        let api = X11Api {
            init_threads: sym!(c"XInitThreads", InitThreadsFn),
            open_display: sym!(c"XOpenDisplay", OpenDisplayFn),
            close_display: sym!(c"XCloseDisplay", CloseDisplayFn),
            set_error_handler: sym!(c"XSetErrorHandler", SetErrorHandlerFn),
            connection_number: sym!(c"XConnectionNumber", ConnectionNumberFn),
            default_root_window: sym!(c"XDefaultRootWindow", DefaultRootWindowFn),
            default_screen: sym!(c"XDefaultScreen", DefaultScreenFn),
            display_width: sym!(c"XDisplayWidth", DisplayWidthFn),
            display_height: sym!(c"XDisplayHeight", DisplayHeightFn),
            intern_atom: sym!(c"XInternAtom", InternAtomFn),
            get_atom_name: sym!(c"XGetAtomName", GetAtomNameFn),
            get_window_property: sym!(c"XGetWindowProperty", GetWindowPropertyFn),
            change_property: sym!(c"XChangeProperty", ChangePropertyFn),
            delete_property: sym!(c"XDeleteProperty", DeletePropertyFn),
            create_simple_window: sym!(c"XCreateSimpleWindow", CreateSimpleWindowFn),
            destroy_window: sym!(c"XDestroyWindow", DestroyWindowFn),
            select_input: sym!(c"XSelectInput", SelectInputFn),
            convert_selection: sym!(c"XConvertSelection", ConvertSelectionFn),
            get_selection_owner: sym!(c"XGetSelectionOwner", GetSelectionOwnerFn),
            set_selection_owner: sym!(c"XSetSelectionOwner", SetSelectionOwnerFn),
            query_pointer: sym!(c"XQueryPointer", QueryPointerFn),
            get_geometry: sym!(c"XGetGeometry", GetGeometryFn),
            translate_coordinates: sym!(c"XTranslateCoordinates", TranslateCoordinatesFn),
            move_window: sym!(c"XMoveWindow", MoveWindowFn),
            move_resize_window: sym!(c"XMoveResizeWindow", MoveResizeWindowFn),
            raise_window: sym!(c"XRaiseWindow", RaiseWindowFn),
            map_raised: sym!(c"XMapRaised", MapRaisedFn),
            unmap_window: sym!(c"XUnmapWindow", UnmapWindowFn),
            set_input_focus: sym!(c"XSetInputFocus", SetInputFocusFn),
            query_tree: sym!(c"XQueryTree", QueryTreeFn),
            get_input_focus: sym!(c"XGetInputFocus", GetInputFocusFn),
            grab_pointer: sym!(c"XGrabPointer", GrabPointerFn),
            ungrab_pointer: sym!(c"XUngrabPointer", UngrabPointerFn),
            query_keymap: sym!(c"XQueryKeymap", QueryKeymapFn),
            keysym_to_keycode: sym!(c"XKeysymToKeycode", KeysymToKeycodeFn),
            send_event: sym!(c"XSendEvent", SendEventFn),
            pending: sym!(c"XPending", PendingFn),
            next_event: sym!(c"XNextEvent", NextEventFn),
            flush: sym!(c"XFlush", FlushFn),
            sync: sym!(c"XSync", SyncFn),
            free: sym!(c"XFree", FreeFn),
            xrr_get_monitors: xrandr.get_monitors,
            xrr_free_monitors: xrandr.free_monitors,
            xrr_get_screen_resources_current: xrandr.get_screen_resources_current,
            xrr_free_screen_resources: xrandr.free_screen_resources,
            xrr_get_crtc_info: xrandr.get_crtc_info,
            xrr_free_crtc_info: xrandr.free_crtc_info,
            xrandr_events: xrandr.events,
            xfixes_query_extension: xfixes.query_extension,
            xfixes_select_selection_input: xfixes.select_selection_input,
            xtest_query_extension: xtst.query_extension,
            xtest_fake_key_event: xtst.fake_key_event,
            get_image,
            get_pixel,
            destroy_image,
        };

        ensure_x11_threads_initialized(&api);
        X11_ERR_HANDLER_INIT.call_once(|| {
            // SAFETY: `set_error_handler` points to `XSetErrorHandler`; the chained handler keeps
            // its signature and forwards to any previously installed handler.
            if let Some(prev) = (api.set_error_handler)(Some(x11_chained_error_handler)) {
                let prev_addr = prev as *const () as usize;
                if prev_addr != (x11_chained_error_handler as *const () as usize) {
                    PREV_X11_ERROR_HANDLER.store(prev_addr, std::sync::atomic::Ordering::Release);
                }
            }
        });
        Some(api)
    }
}

unsafe fn load_xrandr_symbols() -> XrandrSymbols {
    // SAFETY: Loading the optional `libXrandr.so.2` symbols; each pointer is checked for null
    // before being transmuted to its C signature.
    unsafe {
        let xrr = dlopen(c"libXrandr.so.2".as_ptr(), RTLD_LAZY | RTLD_LOCAL);
        if xrr.is_null() {
            return XrandrSymbols {
                get_monitors: None,
                free_monitors: None,
                get_screen_resources_current: None,
                free_screen_resources: None,
                get_crtc_info: None,
                free_crtc_info: None,
                events: None,
            };
        }
        let gm = dlsym(xrr, c"XRRGetMonitors".as_ptr());
        let fm = dlsym(xrr, c"XRRFreeMonitors".as_ptr());
        let (get_monitors, free_monitors) = if !gm.is_null() && !fm.is_null() {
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
        let (get_screen_resources_current, free_screen_resources, get_crtc_info, free_crtc_info) =
            if !gsr.is_null() && !fsr.is_null() && !gci.is_null() && !fci.is_null() {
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
        let query_extension = dlsym(xrr, c"XRRQueryExtension".as_ptr());
        let query_version = dlsym(xrr, c"XRRQueryVersion".as_ptr());
        let select_input = dlsym(xrr, c"XRRSelectInput".as_ptr());
        let events = if query_extension.is_null()
            || query_version.is_null()
            || select_input.is_null()
        {
            None
        } else {
            Some(XrandrEventApi {
                query_extension: std::mem::transmute::<*mut c_void, XrrQueryExtensionFn>(
                    query_extension,
                ),
                query_version: std::mem::transmute::<*mut c_void, XrrQueryVersionFn>(query_version),
                select_input: std::mem::transmute::<*mut c_void, XrrSelectInputFn>(select_input),
            })
        };
        XrandrSymbols {
            get_monitors,
            free_monitors,
            get_screen_resources_current,
            free_screen_resources,
            get_crtc_info,
            free_crtc_info,
            events,
        }
    }
}

unsafe fn load_xfixes_symbols() -> XfixesSymbols {
    // SAFETY: Loading the optional `libXfixes.so.3` symbols; each pointer is checked for null
    // before being transmuted to its C signature.
    unsafe {
        let xfixes = dlopen(c"libXfixes.so.3".as_ptr(), RTLD_LAZY | RTLD_LOCAL);
        if xfixes.is_null() {
            return XfixesSymbols {
                query_extension: None,
                select_selection_input: None,
            };
        }
        let q = dlsym(xfixes, c"XFixesQueryExtension".as_ptr());
        let s = dlsym(xfixes, c"XFixesSelectSelectionInput".as_ptr());
        if !q.is_null() && !s.is_null() {
            XfixesSymbols {
                query_extension: Some(std::mem::transmute::<*mut c_void, XFixesQueryExtensionFn>(
                    q,
                )),
                select_selection_input: Some(std::mem::transmute::<
                    *mut c_void,
                    XFixesSelectSelectionInputFn,
                >(s)),
            }
        } else {
            XfixesSymbols {
                query_extension: None,
                select_selection_input: None,
            }
        }
    }
}

unsafe fn load_xtst_symbols() -> XtstSymbols {
    // SAFETY: Loading the optional `libXtst.so.6` symbols; each pointer is checked for null
    // before being transmuted to its C signature.
    unsafe {
        let xtst = dlopen(c"libXtst.so.6".as_ptr(), RTLD_LAZY | RTLD_LOCAL);
        if xtst.is_null() {
            return XtstSymbols {
                query_extension: None,
                fake_key_event: None,
            };
        }
        let q = dlsym(xtst, c"XTestQueryExtension".as_ptr());
        let fk = dlsym(xtst, c"XTestFakeKeyEvent".as_ptr());
        if !q.is_null() && !fk.is_null() {
            XtstSymbols {
                query_extension: Some(std::mem::transmute::<*mut c_void, XTestQueryExtensionFn>(q)),
                fake_key_event: Some(std::mem::transmute::<*mut c_void, XTestFakeKeyEventFn>(fk)),
            }
        } else {
            XtstSymbols {
                query_extension: None,
                fake_key_event: None,
            }
        }
    }
}

unsafe fn load_ximage_symbols(
    lib: *mut c_void,
) -> (
    Option<XGetImageFn>,
    Option<XGetPixelFn>,
    Option<XDestroyImageFn>,
) {
    // SAFETY: Resolving optional `XGetImage`/`XGetPixel`/`XDestroyImage` symbols from `libX11`;
    // each pointer is checked for null before being transmuted to its C signature.
    unsafe {
        let get_image = optional_symbol::<XGetImageFn>(lib, c"XGetImage");
        let get_pixel = optional_symbol::<XGetPixelFn>(lib, c"XGetPixel");
        let destroy_image = optional_symbol::<XDestroyImageFn>(lib, c"XDestroyImage");
        (get_image, get_pixel, destroy_image)
    }
}

unsafe fn optional_symbol<T>(lib: *mut c_void, name: &std::ffi::CStr) -> Option<T> {
    // SAFETY: `lib` is a valid library handle; null symbols map to `None`.
    let ptr = unsafe { dlsym(lib, name.as_ptr()) };
    if ptr.is_null() {
        None
    } else {
        // SAFETY: Caller guarantees `T` is the exact function pointer type for `name`.
        Some(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&ptr) })
    }
}
