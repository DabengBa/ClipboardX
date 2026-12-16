//! Objective-C runtime FFI bindings, autorelease pool RAII guard, ABI-accurate `objc_msgSend`
//! wrappers, dynamic class registration, and Foundation `NSString`/`NSData` conversions.

use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr::null_mut;

use cbx_platform_shared::{MacosBoundedReadOutcome, is_macos_nsstring_within_byte_budget};

const NS_UTF8_STRING_ENCODING: usize = 4;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CgPoint {
    pub(crate) x: f64,
    pub(crate) y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CgSize {
    pub(crate) width: f64,
    pub(crate) height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CgRect {
    pub(crate) origin: CgPoint,
    pub(crate) size: CgSize,
}

#[cfg_attr(target_vendor = "apple", link(name = "AppKit", kind = "framework"))]
unsafe extern "C" {
    pub(crate) static NSEventTrackingRunLoopMode: *mut c_void;
}

#[cfg_attr(target_vendor = "apple", link(name = "Foundation", kind = "framework"))]
unsafe extern "C" {}

#[cfg_attr(target_vendor = "apple", link(name = "QuartzCore", kind = "framework"))]
unsafe extern "C" {}

#[cfg_attr(target_vendor = "apple", link(name = "objc"))]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> *mut c_void;
    fn sel_registerName(name: *const c_char) -> *mut c_void;
    pub(crate) fn objc_allocateClassPair(
        superclass: *mut c_void,
        name: *const c_char,
        extra_bytes: usize,
    ) -> *mut c_void;
    pub(crate) fn objc_registerClassPair(cls: *mut c_void);
    pub(crate) fn class_addMethod(
        cls: *mut c_void,
        name: *mut c_void,
        imp: *const c_void,
        types: *const c_char,
    ) -> u8;
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
    fn objc_msgSend();
    #[cfg(all(target_arch = "x86_64", not(target_arch = "aarch64")))]
    fn objc_msgSend_stret();
}

/// RAII Objective-C autorelease pool guard pairing push and pop on the current thread.
pub(crate) struct AutoreleasePool(*mut c_void);

impl AutoreleasePool {
    pub(crate) fn new() -> Self {
        // SAFETY: Pairs `objc_autoreleasePoolPush` with `objc_autoreleasePoolPop` on drop.
        Self(unsafe { objc_autoreleasePoolPush() })
    }
}

impl Drop for AutoreleasePool {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Releases the pool pushed on this thread in `AutoreleasePool::new`.
            unsafe {
                objc_autoreleasePoolPop(self.0);
            }
            self.0 = null_mut();
        }
    }
}

pub(crate) unsafe fn cls(name: &CStr) -> *mut c_void {
    // SAFETY: `name` is a valid NUL-terminated CStr.
    unsafe { objc_getClass(name.as_ptr()) }
}

pub(crate) unsafe fn sel(name: &CStr) -> *mut c_void {
    // SAFETY: `name` is a valid NUL-terminated CStr.
    unsafe { sel_registerName(name.as_ptr()) }
}

pub(crate) unsafe fn msg_ptr0(obj: *mut c_void, s: *mut c_void) -> *mut c_void {
    if obj.is_null() {
        return null_mut();
    }
    // SAFETY: Casts `objc_msgSend` to exact non-variadic `(id, SEL) -> id` ABI signature.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` match `(id, SEL) -> id`.
    unsafe { f(obj, s) }
}

pub(crate) unsafe fn msg_ptr1_ptr(
    obj: *mut c_void,
    s: *mut c_void,
    a1: *const c_void,
) -> *mut c_void {
    if obj.is_null() {
        return null_mut();
    }
    // SAFETY: Exact non-variadic `(id, SEL, const void*) -> id` signature.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void) -> *mut c_void =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` accept one pointer argument and return `id`.
    unsafe { f(obj, s, a1) }
}

pub(crate) unsafe fn msg_ptr1_usize(obj: *mut c_void, s: *mut c_void, a1: usize) -> *mut c_void {
    if obj.is_null() {
        return null_mut();
    }
    // SAFETY: Exact non-variadic Objective-C message send taking one `NSUInteger`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` accept one `NSUInteger` and return `id`.
    unsafe { f(obj, s, a1) }
}

pub(crate) unsafe fn msg_ptr1_i32(obj: *mut c_void, s: *mut c_void, a1: i32) -> *mut c_void {
    if obj.is_null() {
        return null_mut();
    }
    // SAFETY: Exact non-variadic Objective-C message send taking one `pid_t` (`i32`).
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, i32) -> *mut c_void =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` accept one `i32` and return `id`.
    unsafe { f(obj, s, a1) }
}

pub(crate) unsafe fn msg_ptr1_f64(obj: *mut c_void, s: *mut c_void, a1: f64) -> *mut c_void {
    if obj.is_null() {
        return null_mut();
    }
    // SAFETY: Exact non-variadic Objective-C message send taking one `NSTimeInterval` (`f64`).
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, f64) -> *mut c_void =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` accept one `f64` and return `id`.
    unsafe { f(obj, s, a1) }
}

pub(crate) unsafe fn msg_next_event_matching_mask(
    app: *mut c_void,
    mask: usize,
    until_date: *mut c_void,
    in_mode: *mut c_void,
    dequeue: bool,
) -> *mut c_void {
    if app.is_null() || in_mode.is_null() {
        return null_mut();
    }
    type NextEventFn = unsafe extern "C" fn(
        *mut c_void,
        *mut c_void,
        usize,
        *mut c_void,
        *mut c_void,
        u8,
    ) -> *mut c_void;
    // SAFETY: Exact non-variadic signature for
    // `-[NSApplication nextEventMatchingMask:untilDate:inMode:dequeue:]`.
    let f: NextEventFn = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `app` is `NSApplication`, `until_date` is `NSDate` or nil,
    // and `in_mode` is a valid `NSRunLoopMode` `NSString*`.
    unsafe {
        f(
            app,
            sel(c"nextEventMatchingMask:untilDate:inMode:dequeue:"),
            mask,
            until_date,
            in_mode,
            u8::from(dequeue),
        )
    }
}

pub(crate) unsafe fn msg_ptr2_bytes_len(
    obj: *mut c_void,
    s: *mut c_void,
    bytes: *const c_void,
    len: usize,
) -> *mut c_void {
    if obj.is_null() {
        return null_mut();
    }
    // SAFETY: Exact non-variadic `(id, SEL, const void*, NSUInteger) -> id` signature.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void, usize) -> *mut c_void =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `bytes` is valid for `len` bytes during the call.
    unsafe { f(obj, s, bytes, len) }
}

pub(crate) unsafe fn msg_ptr2_usize_ptr(
    obj: *mut c_void,
    s: *mut c_void,
    a1: usize,
    a2: *mut c_void,
) -> *mut c_void {
    if obj.is_null() {
        return null_mut();
    }
    // SAFETY: Exact non-variadic `(id, SEL, NSUInteger, id) -> id` signature.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, usize, *mut c_void) -> *mut c_void =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees arguments match `(NSUInteger, id) -> id`.
    unsafe { f(obj, s, a1, a2) }
}

pub(crate) unsafe fn msg_ptr3_ptr(
    obj: *mut c_void,
    s: *mut c_void,
    a1: *mut c_void,
    a2: *mut c_void,
    a3: *mut c_void,
) -> *mut c_void {
    if obj.is_null() {
        return null_mut();
    }
    type MsgPtr3Fn = unsafe extern "C" fn(
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut c_void,
    ) -> *mut c_void;
    // SAFETY: Exact non-variadic Objective-C message send taking three pointer arguments.
    let f: MsgPtr3Fn = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` accept three pointer arguments and return `id`.
    unsafe { f(obj, s, a1, a2, a3) }
}

pub(crate) unsafe fn msg_usize0(obj: *mut c_void, s: *mut c_void) -> usize {
    if obj.is_null() {
        return 0;
    }
    // SAFETY: Exact non-variadic Objective-C message send returning `NSUInteger`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> usize =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` return `NSUInteger`.
    unsafe { f(obj, s) }
}

pub(crate) unsafe fn msg_usize1_usize(obj: *mut c_void, s: *mut c_void, a1: usize) -> usize {
    if obj.is_null() {
        return 0;
    }
    // SAFETY: Exact non-variadic Objective-C message send `(NSUInteger) -> NSUInteger`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> usize =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` accept `NSUInteger` and return `NSUInteger`.
    unsafe { f(obj, s, a1) }
}

pub(crate) unsafe fn msg_isize0(obj: *mut c_void, s: *mut c_void) -> isize {
    if obj.is_null() {
        return 0;
    }
    // SAFETY: Exact non-variadic Objective-C message send returning `NSInteger`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> isize =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` return `NSInteger`.
    unsafe { f(obj, s) }
}

pub(crate) unsafe fn msg_i32_0(obj: *mut c_void, s: *mut c_void) -> i32 {
    if obj.is_null() {
        return 0;
    }
    // SAFETY: Exact non-variadic Objective-C message send returning `pid_t` (`i32`).
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32 =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` return `i32`.
    unsafe { f(obj, s) }
}

pub(crate) unsafe fn msg_u16_0(obj: *mut c_void, s: *mut c_void) -> u16 {
    if obj.is_null() {
        return 0;
    }
    // SAFETY: Exact non-variadic Objective-C message send returning `unsigned short` (`u16`).
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> u16 =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` return `u16` (e.g. `NSEvent.keyCode`).
    unsafe { f(obj, s) }
}

pub(crate) unsafe fn msg_f64_0(obj: *mut c_void, s: *mut c_void) -> f64 {
    if obj.is_null() {
        return 0.0;
    }
    // SAFETY: Exact non-variadic Objective-C message send returning `CGFloat` / `NSTimeInterval`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> f64 =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` return `f64`.
    unsafe { f(obj, s) }
}

pub(crate) unsafe fn msg_bool0(obj: *mut c_void, s: *mut c_void) -> bool {
    if obj.is_null() {
        return false;
    }
    // SAFETY: On both arm64 (`bool`) and x86_64 (`signed char`), `u8 != 0` safely reads ObjC `BOOL`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> u8 =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` return `BOOL`.
    unsafe { f(obj, s) != 0 }
}

/// Returns `true` when executing on the AppKit main thread (`[NSThread isMainThread]`).
pub(crate) fn is_main_thread() -> bool {
    // SAFETY: `+[NSThread isMainThread]` is thread-safe and returns ObjC `BOOL`.
    unsafe { msg_bool0(cls(c"NSThread"), sel(c"isMainThread")) }
}

/// Safely deserializes a Foundation property-list `NSData*` via `NSPropertyListSerialization`
/// without raising an uncaught Objective-C `NSException` on malformed pasteboard payloads.
pub(crate) unsafe fn msg_property_list_from_data(data: *mut c_void) -> *mut c_void {
    if data.is_null() {
        return null_mut();
    }
    type PlistWithDataFn = unsafe extern "C" fn(
        *mut c_void,
        *mut c_void,
        *mut c_void,
        usize,
        *mut usize,
        *mut *mut c_void,
    ) -> *mut c_void;
    // SAFETY: Exact non-variadic signature for
    // `+[NSPropertyListSerialization propertyListWithData:options:format:error:]`.
    let f: PlistWithDataFn = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: `data` is a valid `NSData*`; passing null `format`/`error` out-pointers returns
    // `nil` on malformed data without throwing an Objective-C exception.
    unsafe {
        let plist_cls = cls(c"NSPropertyListSerialization");
        if plist_cls.is_null() {
            return null_mut();
        }
        f(
            plist_cls,
            sel(c"propertyListWithData:options:format:error:"),
            data,
            0,
            null_mut(),
            null_mut(),
        )
    }
}

pub(crate) unsafe fn msg_bool1_ptr(obj: *mut c_void, s: *mut c_void, a1: *mut c_void) -> bool {
    if obj.is_null() {
        return false;
    }
    // SAFETY: On both arm64 (`bool`) and x86_64 (`signed char`), `u8 != 0` safely reads ObjC `BOOL`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> u8 =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` match `(id, SEL, id) -> BOOL`.
    unsafe { f(obj, s, a1) != 0 }
}

pub(crate) unsafe fn msg_bool1_usize(obj: *mut c_void, s: *mut c_void, a1: usize) -> bool {
    if obj.is_null() {
        return false;
    }
    // SAFETY: On both arm64 (`bool`) and x86_64 (`signed char`), `u8 != 0` safely reads ObjC `BOOL`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> u8 =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` match `(NSUInteger) -> BOOL`.
    unsafe { f(obj, s, a1) != 0 }
}

pub(crate) unsafe fn msg_bool1_isize(obj: *mut c_void, s: *mut c_void, a1: isize) -> bool {
    if obj.is_null() {
        return false;
    }
    // SAFETY: On both arm64 (`bool`) and x86_64 (`signed char`), `u8 != 0` safely reads ObjC `BOOL`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, isize) -> u8 =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` match `(NSInteger) -> BOOL`.
    unsafe { f(obj, s, a1) != 0 }
}

pub(crate) unsafe fn msg_bool2_ptr_ptr(
    obj: *mut c_void,
    s: *mut c_void,
    a1: *mut c_void,
    a2: *mut c_void,
) -> bool {
    if obj.is_null() {
        return false;
    }
    // SAFETY: On both arm64 (`bool`) and x86_64 (`signed char`), `u8 != 0` safely reads ObjC `BOOL`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> u8 =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj`, `s`, `a1`, `a2` match `(id, id) -> BOOL`.
    unsafe { f(obj, s, a1, a2) != 0 }
}

pub(crate) unsafe fn msg_void0(obj: *mut c_void, s: *mut c_void) {
    if obj.is_null() {
        return;
    }
    // SAFETY: Exact non-variadic Objective-C message send `() -> void`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void) =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` match `() -> void`.
    unsafe { f(obj, s) };
}

pub(crate) unsafe fn msg_void1_ptr(obj: *mut c_void, s: *mut c_void, a1: *mut c_void) {
    if obj.is_null() {
        return;
    }
    // SAFETY: Exact non-variadic Objective-C message send `(id) -> void`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` match `(id) -> void`.
    unsafe { f(obj, s, a1) };
}

pub(crate) unsafe fn msg_void1_isize(obj: *mut c_void, s: *mut c_void, a1: isize) {
    if obj.is_null() {
        return;
    }
    // SAFETY: Exact non-variadic Objective-C message send `(NSInteger) -> void`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, isize) =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` match `(NSInteger) -> void`.
    unsafe { f(obj, s, a1) };
}

pub(crate) unsafe fn msg_void1_usize(obj: *mut c_void, s: *mut c_void, a1: usize) {
    if obj.is_null() {
        return;
    }
    // SAFETY: Exact non-variadic Objective-C message send `(NSUInteger) -> void`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` match `(NSUInteger) -> void`.
    unsafe { f(obj, s, a1) };
}

pub(crate) unsafe fn msg_void1_bool(obj: *mut c_void, s: *mut c_void, a1: bool) {
    if obj.is_null() {
        return;
    }
    // SAFETY: Exact non-variadic Objective-C message send `(BOOL) -> void`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, bool) =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` match `(BOOL) -> void`.
    unsafe { f(obj, s, a1) };
}

pub(crate) unsafe fn msg_void1_size(obj: *mut c_void, s: *mut c_void, size: CgSize) {
    if obj.is_null() {
        return;
    }
    // SAFETY: 16-byte `NSSize` (`CgSize`) passes in registers on both x86_64 and aarch64 macOS.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, CgSize) =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` match `(NSSize) -> void`.
    unsafe { f(obj, s, size) };
}

pub(crate) unsafe fn msg_void1_point(obj: *mut c_void, s: *mut c_void, point: CgPoint) {
    if obj.is_null() {
        return;
    }
    // SAFETY: 16-byte `NSPoint` (`CgPoint`) passes in registers on both x86_64 and aarch64 macOS.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, CgPoint) =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` match `(NSPoint) -> void`.
    unsafe { f(obj, s, point) };
}

pub(crate) unsafe fn msg_point0(obj: *mut c_void, s: *mut c_void) -> CgPoint {
    if obj.is_null() {
        return CgPoint::default();
    }
    // SAFETY: 16-byte `NSPoint` is returned in registers on both x86_64 and aarch64 macOS.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> CgPoint =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `s` return `NSPoint`.
    unsafe { f(obj, s) }
}

pub(crate) unsafe fn msg_rect0(obj: *mut c_void, s: *mut c_void) -> CgRect {
    if obj.is_null() {
        return CgRect::default();
    }
    #[cfg(all(target_arch = "x86_64", not(target_arch = "aarch64")))]
    {
        let mut out = CgRect::default();
        // SAFETY: On x86_64 macOS, 32-byte `NSRect` struct returns require `objc_msgSend_stret`.
        let f: unsafe extern "C" fn(*mut CgRect, *mut c_void, *mut c_void) =
            unsafe { std::mem::transmute(objc_msgSend_stret as *const c_void) };
        // SAFETY: `out` is valid writable storage matching `NSRect` layout.
        unsafe { f(&mut out, obj, s) };
        out
    }
    #[cfg(any(target_arch = "aarch64", not(target_arch = "x86_64")))]
    {
        // SAFETY: On aarch64 macOS, all struct returns use `objc_msgSend` directly.
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> CgRect =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        // SAFETY: Caller guarantees `obj` and `s` return `NSRect`.
        unsafe { f(obj, s) }
    }
}

pub(crate) unsafe fn msg_void_set_frame(
    obj: *mut c_void,
    frame: CgRect,
    display: bool,
    animate: bool,
) {
    if obj.is_null() {
        return;
    }
    // SAFETY: Exact non-variadic Objective-C message send for `setFrame:display:animate:`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, CgRect, bool, bool) =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` is a live `NSWindow` instance.
    unsafe {
        f(
            obj,
            sel(c"setFrame:display:animate:"),
            frame,
            display,
            animate,
        );
    }
}

pub(crate) unsafe fn msg_convert_point(
    view: *mut c_void,
    s: *mut c_void,
    pt: CgPoint,
    from_view: *mut c_void,
) -> CgPoint {
    if view.is_null() {
        return pt;
    }
    // SAFETY: Exact non-variadic Objective-C message send for `convertPoint:fromView:`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, CgPoint, *mut c_void) -> CgPoint =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `view` is a live `NSView` and `s` is `convertPoint:fromView:`.
    unsafe { f(view, s, pt, from_view) }
}

pub(crate) unsafe fn msg_set_dragging_frame(
    item: *mut c_void,
    s: *mut c_void,
    rect: CgRect,
    contents: *mut c_void,
) {
    if item.is_null() {
        return;
    }
    // SAFETY: Exact non-variadic Objective-C message send for `setDraggingFrame:contents:`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, CgRect, *mut c_void) =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `item` is a live `NSDraggingItem`.
    unsafe { f(item, s, rect, contents) };
}

pub(crate) unsafe fn msg_init_with_size(
    obj: *mut c_void,
    s: *mut c_void,
    size: CgSize,
) -> *mut c_void {
    if obj.is_null() {
        return null_mut();
    }
    // SAFETY: Exact non-variadic Objective-C message send for `initWithSize:` (`NSSize` = 2x f64).
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, CgSize) -> *mut c_void =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` is an allocated `NSImage` instance.
    unsafe { f(obj, s, size) }
}

pub(crate) unsafe fn msg_init_rgba_bitmap_rep(
    obj: *mut c_void,
    width: isize,
    height: isize,
    bytes_per_row: isize,
    color_space_name: *mut c_void,
) -> *mut c_void {
    if obj.is_null() || color_space_name.is_null() {
        return null_mut();
    }
    type InitBitmapRepFn = unsafe extern "C" fn(
        *mut c_void,
        *mut c_void,
        *mut *mut u8,
        isize,
        isize,
        isize,
        isize,
        bool,
        bool,
        *mut c_void,
        isize,
        isize,
    ) -> *mut c_void;
    // SAFETY: Exact non-variadic signature for `NSBitmapImageRep` 10-argument initializer.
    let f: InitBitmapRepFn = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Passing `NULL` for `planes` instructs AppKit to allocate and own the backing pixel
    // buffer inside the `NSBitmapImageRep` instance.
    unsafe {
        let init_sel = sel(
            c"initWithBitmapDataPlanes:pixelsWide:pixelsHigh:bitsPerSample:samplesPerPixel:hasAlpha:isPlanar:colorSpaceName:bytesPerRow:bitsPerPixel:",
        );
        f(
            obj,
            init_sel,
            null_mut(),
            width,
            height,
            8,
            4,
            true,
            false,
            color_space_name,
            bytes_per_row,
            32,
        )
    }
}

pub(crate) unsafe fn msg_make_mouse_event(
    nsevent_cls: *mut c_void,
    event_type: usize,
    location: CgPoint,
    timestamp: f64,
    window_number: isize,
) -> *mut c_void {
    if nsevent_cls.is_null() {
        return null_mut();
    }
    type MakeMouseEventFn = unsafe extern "C" fn(
        *mut c_void,
        *mut c_void,
        usize,
        CgPoint,
        usize,
        f64,
        isize,
        *mut c_void,
        isize,
        isize,
        f32,
    ) -> *mut c_void;
    // SAFETY: Exact non-variadic signature for `NSEvent +mouseEventWithType:location:...`.
    let make_fn: MakeMouseEventFn = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Invokes `NSEvent` factory class method within an active autorelease pool.
    unsafe {
        let make_sel = sel(
            c"mouseEventWithType:location:modifierFlags:timestamp:windowNumber:context:eventNumber:clickCount:pressure:",
        );
        make_fn(
            nsevent_cls,
            make_sel,
            event_type,
            location,
            0,
            timestamp,
            window_number,
            null_mut(),
            0,
            1,
            1.0,
        )
    }
}

pub(crate) unsafe fn rust_to_nsstring(text: &str) -> Option<*mut c_void> {
    let cleaned: String = if text.contains('\0') {
        text.chars().filter(|&c| c != '\0').collect()
    } else {
        text.to_owned()
    };
    let cstr = CString::new(cleaned).ok()?;
    // SAFETY: Creates an autoreleased `NSString*` from a valid NUL-terminated UTF-8 CString.
    let obj = unsafe {
        msg_ptr1_ptr(
            cls(c"NSString"),
            sel(c"stringWithUTF8String:"),
            cstr.as_ptr().cast::<c_void>(),
        )
    };
    (!obj.is_null()).then_some(obj)
}

pub(crate) unsafe fn is_nsarray_instance(obj: *mut c_void) -> bool {
    if obj.is_null() {
        return false;
    }
    // SAFETY: Queries Objective-C runtime class membership before invoking `NSArray` selectors.
    unsafe {
        let ns_array_cls = cls(c"NSArray");
        !ns_array_cls.is_null() && msg_bool1_ptr(obj, sel(c"isKindOfClass:"), ns_array_cls)
    }
}

pub(crate) unsafe fn is_nsdata_instance(obj: *mut c_void) -> bool {
    if obj.is_null() {
        return false;
    }
    // SAFETY: Queries Objective-C runtime class membership before invoking `NSData` selectors.
    unsafe {
        let ns_data_cls = cls(c"NSData");
        !ns_data_cls.is_null() && msg_bool1_ptr(obj, sel(c"isKindOfClass:"), ns_data_cls)
    }
}

pub(crate) unsafe fn is_nsstring_instance(obj: *mut c_void) -> bool {
    if obj.is_null() {
        return false;
    }
    // SAFETY: Queries Objective-C runtime class membership before sending `NSString` selectors so
    // malformed plist or pasteboard objects can never raise an unrecognized-selector exception.
    unsafe {
        let ns_string_cls = cls(c"NSString");
        !ns_string_cls.is_null() && msg_bool1_ptr(obj, sel(c"isKindOfClass:"), ns_string_cls)
    }
}

pub(crate) unsafe fn nsstring_to_rust_lossless(ns_str: *mut c_void) -> Option<String> {
    // SAFETY: Guards against non-`NSString` objects before invoking `UTF8String`.
    if !unsafe { is_nsstring_instance(ns_str) } {
        return None;
    }
    // SAFETY: `UTF8String` returns a NUL-terminated UTF-8 C string owned by the autorelease pool.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *const c_char =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Verified `ns_str` is an `NSString` instance above.
    let ptr = unsafe { f(ns_str, sel(c"UTF8String")) };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `ptr` is a valid NUL-terminated UTF-8 pointer returned by `NSString::UTF8String`.
    Some(
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned(),
    )
}

pub(crate) unsafe fn nsstring_to_rust_bounded(
    ns_str: *mut c_void,
    max_bytes: usize,
) -> MacosBoundedReadOutcome<String> {
    // SAFETY: Guards against non-`NSString` objects before querying length or UTF-8 bytes.
    if !unsafe { is_nsstring_instance(ns_str) } {
        return MacosBoundedReadOutcome::EmptyOrInvalid;
    }
    // SAFETY: Verified `ns_str` is a live `NSString` inside the caller's autorelease pool.
    unsafe {
        let utf16_len = msg_usize0(ns_str, sel(c"length"));
        if utf16_len == 0 {
            return MacosBoundedReadOutcome::EmptyOrInvalid;
        }
        if !is_macos_nsstring_within_byte_budget(utf16_len, None, max_bytes) {
            return MacosBoundedReadOutcome::Oversized;
        }
        let estimated_utf8 = msg_usize1_usize(
            ns_str,
            sel(c"lengthOfBytesUsingEncoding:"),
            NS_UTF8_STRING_ENCODING,
        );
        // `lengthOfBytesUsingEncoding:` returns `0` when the string cannot be losslessly encoded
        // (e.g. unpaired surrogate); when non-zero, enforce the exact UTF-8 byte ceiling before
        // allocating via `UTF8String`.
        if estimated_utf8 > 0
            && !is_macos_nsstring_within_byte_budget(utf16_len, Some(estimated_utf8), max_bytes)
        {
            return MacosBoundedReadOutcome::Oversized;
        }
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *const c_char =
            std::mem::transmute(objc_msgSend as *const c_void);
        let ptr = f(ns_str, sel(c"UTF8String"));
        if ptr.is_null() {
            return MacosBoundedReadOutcome::EmptyOrInvalid;
        }
        let raw_bytes = CStr::from_ptr(ptr).to_bytes();
        if raw_bytes.is_empty() {
            return MacosBoundedReadOutcome::EmptyOrInvalid;
        }
        if !is_macos_nsstring_within_byte_budget(utf16_len, Some(raw_bytes.len()), max_bytes) {
            return MacosBoundedReadOutcome::Oversized;
        }
        MacosBoundedReadOutcome::Ready(String::from_utf8_lossy(raw_bytes).into_owned())
    }
}

pub(crate) unsafe fn nsstring_to_rust_trimmed(ns_str: *mut c_void) -> Option<String> {
    // SAFETY: Delegates to `nsstring_to_rust_lossless` under the same `NSString*` invariant.
    let raw = unsafe { nsstring_to_rust_lossless(ns_str) }?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

pub(crate) unsafe fn nsdata_to_vec_bounded(
    ns_data: *mut c_void,
    max_bytes: usize,
) -> MacosBoundedReadOutcome<Vec<u8>> {
    // SAFETY: Verifies `NSData` class membership before querying `[data length]` and `[data bytes]`.
    if !unsafe { is_nsdata_instance(ns_data) } {
        return MacosBoundedReadOutcome::EmptyOrInvalid;
    }
    // SAFETY: Verified `ns_data` is a live `NSData` inside the caller's autorelease pool.
    unsafe {
        let len = msg_usize0(ns_data, sel(c"length"));
        if len == 0 {
            return MacosBoundedReadOutcome::EmptyOrInvalid;
        }
        if len > max_bytes {
            return MacosBoundedReadOutcome::Oversized;
        }
        let ptr = msg_ptr0(ns_data, sel(c"bytes"));
        if ptr.is_null() {
            return MacosBoundedReadOutcome::EmptyOrInvalid;
        }
        MacosBoundedReadOutcome::Ready(std::slice::from_raw_parts(ptr.cast::<u8>(), len).to_vec())
    }
}

pub(crate) unsafe fn nsdata_to_vec(ns_data: *mut c_void, max_bytes: usize) -> Option<Vec<u8>> {
    // SAFETY: Delegates to `nsdata_to_vec_bounded` under the same `NSData*` invariant.
    unsafe { nsdata_to_vec_bounded(ns_data, max_bytes).into_ready() }
}

pub(crate) unsafe fn slice_to_nsdata(bytes: &[u8]) -> Option<*mut c_void> {
    // SAFETY: Creates an autoreleased `NSData*` by copying `bytes`.
    let obj = unsafe {
        msg_ptr2_bytes_len(
            cls(c"NSData"),
            sel(c"dataWithBytes:length:"),
            bytes.as_ptr().cast::<c_void>(),
            bytes.len(),
        )
    };
    (!obj.is_null()).then_some(obj)
}
