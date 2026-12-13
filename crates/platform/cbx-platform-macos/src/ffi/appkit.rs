//! AppKit `NSApplication`, `NSWorkspace`, `NSWindow` role management, heterogeneous multi-display
//! `NSScreen` coordinate mapping, and `NSPasteboard` / `NSBitmapImageRep` FFI helpers.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

use cbx_model::{
    CapturedNativeFormat, ClipboardPayload, ClipboardSensitivity, ClipboardWriteBatch,
    CocoaMultiDisplaySpace, CocoaScreenMetrics, MAX_SINGLE_NATIVE_FORMAT_BYTES,
    MAX_TOTAL_NATIVE_BATCH_BYTES, OsKind, PlatformError, ScreenPoint, ScreenRect, SoundCue,
    WindowRole, cocoa_rect_to_top_left, expand_visual_bounds_by_shadow_margin,
    global_window_chrome, global_window_roles, inset_visual_rect_by_shadow_margin,
    sanitize_backing_scale, select_work_area_for_point, top_left_to_cocoa_origin,
};
use cbx_platform_shared::{
    MACOS_FILE_URL_PASTEBOARD_TYPES, MACOS_HTML_PASTEBOARD_TYPES,
    MACOS_LEGACY_FILENAMES_PASTEBOARD_TYPES, MACOS_PLAIN_TEXT_PASTEBOARD_TYPES,
    MACOS_PNG_PASTEBOARD_TYPES, MACOS_RTF_PASTEBOARD_TYPES, MACOS_TIFF_PASTEBOARD_TYPES,
    MacosBoundedReadOutcome, NativeFormatBudgetCollector, decode_macos_utf16_pasteboard_bytes,
    is_forbidden_native_raw_format, is_macos_utf16_pasteboard_uti, is_pasteboard_change_count_torn,
    macos_emitted_confidential_markers, macos_utf16_raw_byte_budget,
    normalize_html_for_clipboard_write, plan_macos_pasteboard_read, read_first_declared_macos_uti,
    read_png_ihdr_dimensions, select_declared_macos_pasteboard_utis, should_fallback_to_macos_tiff,
    sound_cue_wav_bytes, try_acquire_global_audio_cue_slot, validate_macos_richtext_write_outcome,
};

use super::ax_cg::{CGDisplayBounds, CGMainDisplayID};
use super::objc::{
    AutoreleasePool, CgPoint, CgRect, CgSize, cls, is_nsarray_instance, is_nsdata_instance,
    is_nsstring_instance, msg_bool0, msg_bool1_isize, msg_bool1_ptr, msg_bool2_ptr_ptr, msg_f64_0,
    msg_init_rgba_bitmap_rep, msg_init_with_size, msg_isize0, msg_point0, msg_ptr0, msg_ptr1_ptr,
    msg_ptr1_usize, msg_ptr2_usize_ptr, msg_rect0, msg_usize0, msg_void_set_frame, msg_void0,
    msg_void1_bool, msg_void1_point, msg_void1_ptr, msg_void1_size, msg_void1_usize, nsdata_to_vec,
    nsdata_to_vec_bounded, nsstring_to_rust_bounded, nsstring_to_rust_lossless, rust_to_nsstring,
    sel, slice_to_nsdata,
};

#[repr(C)]
struct DispatchQueueOpaque {
    _private: [u8; 0],
}

unsafe extern "C" {
    static _dispatch_main_q: DispatchQueueOpaque;
    fn dispatch_async_f(
        queue: *const DispatchQueueOpaque,
        context: *mut c_void,
        work: unsafe extern "C" fn(*mut c_void),
    );
}

/// Schedules a non-reentrant callback on the macOS main GCD queue so AppKit modal tracking loops
/// execute after active GPUI `App` borrows have been released.
pub(crate) fn dispatch_main_async(context: *mut c_void, work: unsafe extern "C" fn(*mut c_void)) {
    // SAFETY: `_dispatch_main_q` is the process-lifetime libdispatch main queue singleton;
    // `dispatch_async_f` invokes `work(context)` asynchronously on the main thread.
    unsafe {
        dispatch_async_f(&raw const _dispatch_main_q, context, work);
    }
}

pub(crate) const NS_NORMAL_WINDOW_LEVEL: isize = 0;
pub(crate) const NS_FLOATING_WINDOW_LEVEL: isize = 3;
pub(crate) const NS_APPLICATION_ACTIVATION_POLICY_REGULAR: isize = 0;
pub(crate) const NS_APPLICATION_ACTIVATE_ALL_WINDOWS: usize = 1 << 0;
pub(crate) const NS_APPLICATION_ACTIVATE_IGNORING_OTHER_APPS: usize = 1 << 1;

static OWN_PANEL_HOLDS_KEY: AtomicBool = AtomicBool::new(false);

/// Records whether any ClipboardX `NSPanel` / `NSWindow` currently holds AppKit `keyWindow` focus.
///
/// On macOS, a `NonactivatingPanel` (`WindowKind::PopUp`) can hold `[NSApp keyWindow]` keyboard
/// routing while `[NSWorkspace frontmostApplication]` still reports the underlying external editor
/// PID; tracking key-window ownership explicitly ensures synthetic `Cmd+V` paste never fires into
/// ClipboardX's own shrinking capsule panel.
pub(crate) fn set_own_panel_holds_key(holds_key: bool) {
    OWN_PANEL_HOLDS_KEY.store(holds_key, Ordering::Release);
}

pub(crate) fn own_panel_holds_key() -> bool {
    let _pool = AutoreleasePool::new();
    // SAFETY: Only query AppKit windows on the main thread. The paste worker reads the cache.
    let observed = unsafe {
        if msg_bool0(cls(c"NSThread"), sel(c"isMainThread")) {
            let app = shared_application();
            let key = msg_ptr0(app, sel(c"keyWindow"));
            let holds = if key.is_null() {
                false
            } else {
                let is_key = msg_bool0(key, sel(c"isKeyWindow"));
                let is_vis = msg_bool0(key, sel(c"isVisible"));
                let style = msg_usize0(key, sel(c"styleMask"));
                is_own_visible_panel_key(is_key, is_vis, style)
            };
            Some(holds)
        } else {
            None
        }
    };
    resolve_panel_key_focus(&OWN_PANEL_HOLDS_KEY, observed)
}

const fn is_own_visible_panel_key(is_key: bool, is_visible: bool, style: usize) -> bool {
    is_key && is_visible && is_main_panel_style(style)
}

/// Raises `win` to the front of its assigned window level and grants AppKit `keyWindow` focus
/// without requiring process activation, preventing `makeKeyAndOrderFront:` from ordering a
/// nonactivating panel behind an overlapping frontmost external window.
pub(crate) unsafe fn order_panel_front_and_make_key(win: *mut c_void) {
    if win.is_null() {
        return;
    }
    // SAFETY: Caller verified `win` is a live ClipboardX `NSPanel` / `NSWindow`.
    unsafe {
        set_window_becomes_key_only_if_needed(win, false);
        msg_void0(win, sel(c"orderFrontRegardless"));
        msg_void0(win, sel(c"makeKeyWindow"));
    }
    set_own_panel_holds_key(true);
}

fn resolve_panel_key_focus(cache: &AtomicBool, observed: Option<bool>) -> bool {
    if let Some(holds_key) = observed {
        cache.store(holds_key, Ordering::Release);
        holds_key
    } else {
        cache.load(Ordering::Acquire)
    }
}

const NS_APPLICATION_ACTIVATION_POLICY_ACCESSORY: isize = 1;
pub(crate) const NS_WINDOW_SHARING_NONE: usize = 0;
pub(crate) const NS_WINDOW_SHARING_READ_ONLY: usize = 1;
const NS_BITMAP_IMAGE_FILE_TYPE_PNG: usize = 4;

pub(crate) struct MacosRawPasteboard {
    pub(crate) formats: Vec<String>,
    pub(crate) os_confidential: bool,
    pub(crate) deferred_word_link_object: bool,
    pub(crate) files: Vec<String>,
    pub(crate) plain_text: Option<String>,
    pub(crate) html: Option<String>,
    pub(crate) rtf: Option<String>,
    pub(crate) native_png: Option<Vec<u8>>,
    pub(crate) raw_tiff: Option<Vec<u8>>,
    pub(crate) native_formats: Vec<CapturedNativeFormat>,
}

pub(crate) enum MacosPasteboardReadResult {
    Ready(MacosRawPasteboard),
    ConfidentialBlocked,
    TornChangeCount,
    Unavailable,
}

pub(crate) unsafe fn shared_application() -> *mut c_void {
    // SAFETY: Queries `[NSApplication sharedApplication]`.
    unsafe { msg_ptr0(cls(c"NSApplication"), sel(c"sharedApplication")) }
}

pub(crate) unsafe fn shared_workspace() -> *mut c_void {
    // SAFETY: Queries `[NSWorkspace sharedWorkspace]`.
    unsafe { msg_ptr0(cls(c"NSWorkspace"), sel(c"sharedWorkspace")) }
}

/// Keeps ClipboardX in `NSApplicationActivationPolicyAccessory` (`1`) so it lives cleanly
/// in the macOS menu bar without leaving an unresponsive Dock icon when windows hide.
pub(crate) unsafe fn ensure_accessory_activation_policy() {
    // SAFETY: Queries and updates `NSApplication.activationPolicy` on the running app instance.
    unsafe {
        let app = shared_application();
        if !app.is_null()
            && msg_isize0(app, sel(c"activationPolicy"))
                != NS_APPLICATION_ACTIVATION_POLICY_ACCESSORY
        {
            let _ = msg_bool1_isize(
                app,
                sel(c"setActivationPolicy:"),
                NS_APPLICATION_ACTIVATION_POLICY_ACCESSORY,
            );
        }
    }
}

pub(crate) unsafe fn is_nswindow_live(ptr: *mut c_void) -> bool {
    if ptr.is_null() {
        return false;
    }
    // SAFETY: Verifies `ptr` is still present in `[NSApp windows]` before messaging it.
    unsafe {
        let app = shared_application();
        let windows = msg_ptr0(app, sel(c"windows"));
        let count = msg_usize0(windows, sel(c"count"));
        let obj_at = sel(c"objectAtIndex:");
        for i in 0..count {
            if msg_ptr1_usize(windows, obj_at, i) == ptr {
                return true;
            }
        }
        false
    }
}

pub(crate) unsafe fn apply_window_sharing_type(win: *mut c_void, sharing_type: usize) {
    if win.is_null() {
        return;
    }
    // SAFETY: Caller verified `win` is a live `NSWindow*`; `setSharingType:` accepts `NSWindowSharingType`.
    unsafe {
        msg_void1_usize(win, sel(c"setSharingType:"), sharing_type);
    }
}

pub(crate) unsafe fn preserve_capture_protection_if_enabled(win: *mut c_void) {
    if global_window_chrome().desired_capture_protection() {
        // SAFETY: Caller verified `win` is a live main `NSWindow*`.
        unsafe {
            apply_window_sharing_type(win, NS_WINDOW_SHARING_NONE);
        }
    }
}

unsafe fn register_role_window(role: WindowRole, win: *mut c_void) {
    if win.is_null() {
        return;
    }
    let roles = global_window_roles();
    if role == WindowRole::PinSticker {
        roles.register_with_liveness(role, win as usize, |h| {
            // SAFETY: Validates cached sticker `NSWindow*` against `[NSApp windows]`.
            unsafe { is_nswindow_live(h as *mut c_void) }
        });
    } else {
        roles.register(role, win as usize);
        if role == WindowRole::Main {
            // SAFETY: `win` is a newly registered live main `NSWindow*`.
            unsafe {
                preserve_capture_protection_if_enabled(win);
            }
        }
    }
}

// GPUI creates the ClipboardX main window as a nonactivating NSPanel.
const NS_WINDOW_STYLE_MASK_NONACTIVATING_PANEL: usize = 1 << 7;

pub(crate) const fn is_main_panel_style(style: usize) -> bool {
    style & NS_WINDOW_STYLE_MASK_NONACTIVATING_PANEL != 0
}

/// Tests unregistered AppKit windows before treating them as a ClipboardX window role.
unsafe fn is_role_window_candidate(win: *mut c_void, role: WindowRole) -> bool {
    if win.is_null() || global_window_roles().is_reserved_for_other_role(win as usize, role) {
        return false;
    }
    // SAFETY: The caller obtained this live NSWindow from NSApplication. The style mask
    // distinguishes the main panel from native status-item and utility windows.
    role != WindowRole::Main || unsafe { is_main_panel_style(msg_usize0(win, sel(c"styleMask"))) }
}

pub(crate) unsafe fn resolve_role_window(role: WindowRole) -> Option<*mut c_void> {
    let roles = global_window_roles();
    let cached = roles.get(role) as *mut c_void;
    // SAFETY: Checks whether the cached `NSWindow*` is still live inside `[NSApp windows]`.
    if !cached.is_null() && unsafe { is_nswindow_live(cached) } {
        return Some(cached);
    }
    if role != WindowRole::Main {
        return None;
    }
    // SAFETY: Falls back to key or first visible `NSWindow` not reserved for another role.
    unsafe {
        let app = shared_application();
        let key = msg_ptr0(app, sel(c"keyWindow"));
        if is_role_window_candidate(key, role) {
            register_role_window(role, key);
            return Some(key);
        }
        let windows = msg_ptr0(app, sel(c"windows"));
        let count = msg_usize0(windows, sel(c"count"));
        let obj_at = sel(c"objectAtIndex:");
        let is_visible = sel(c"isVisible");
        for i in 0..count {
            let win = msg_ptr1_usize(windows, obj_at, i);
            if is_role_window_candidate(win, role) && msg_bool0(win, is_visible) {
                register_role_window(role, win);
                return Some(win);
            }
        }
        None
    }
}

pub(crate) fn capture_active_window_for_role(role: WindowRole) {
    let _pool = AutoreleasePool::new();
    // SAFETY: Captures the currently key or most recently added visible unreserved `NSWindow`.
    unsafe {
        let app = shared_application();
        let key = msg_ptr0(app, sel(c"keyWindow"));
        if is_role_window_candidate(key, role) {
            register_role_window(role, key);
            return;
        }
        let windows = msg_ptr0(app, sel(c"windows"));
        let count = msg_usize0(windows, sel(c"count"));
        let obj_at = sel(c"objectAtIndex:");
        let is_visible = sel(c"isVisible");
        for i in (0..count).rev() {
            let win = msg_ptr1_usize(windows, obj_at, i);
            if is_role_window_candidate(win, role) && msg_bool0(win, is_visible) {
                register_role_window(role, win);
                return;
            }
        }
    }
}

fn primary_display_height_pts() -> f64 {
    // SAFETY: `CGMainDisplayID` and `CGDisplayBounds` are read-only CoreGraphics queries.
    let bounds = unsafe { CGDisplayBounds(CGMainDisplayID()) };
    if bounds.size.height > 1.0 {
        bounds.size.height
    } else {
        1080.0
    }
}

/// Snapshots `(primary_height_pts, CocoaMultiDisplaySpace)` across all active `NSScreen` displays.
pub(crate) fn snapshot_display_space() -> (f64, CocoaMultiDisplaySpace) {
    let _pool = AutoreleasePool::new();
    let mut primary_h = primary_display_height_pts();
    let mut raw_screens = Vec::new();

    // SAFETY: Enumerates `[NSScreen screens]` and reads `frame`, `visibleFrame`, and
    // `backingScaleFactor` for each screen within an active autorelease pool.
    unsafe {
        let screens = msg_ptr0(cls(c"NSScreen"), sel(c"screens"));
        let count = msg_usize0(screens, sel(c"count"));
        let obj_at = sel(c"objectAtIndex:");
        let frame_sel = sel(c"frame");
        let vis_sel = sel(c"visibleFrame");
        let scale_sel = sel(c"backingScaleFactor");

        if count > 0 {
            let first = msg_ptr1_usize(screens, obj_at, 0);
            if !first.is_null() {
                let first_frame = msg_rect0(first, frame_sel);
                if first_frame.size.height > 1.0 {
                    primary_h = first_frame.size.height;
                }
            }
        }

        for i in 0..count {
            let scr = msg_ptr1_usize(screens, obj_at, i);
            if scr.is_null() {
                continue;
            }
            let frame = msg_rect0(scr, frame_sel);
            if frame.size.width <= 1.0 || frame.size.height <= 1.0 {
                continue;
            }
            let vf = msg_rect0(scr, vis_sel);
            let visible = if vf.size.width > 1.0 && vf.size.height > 1.0 {
                vf
            } else {
                frame
            };
            let backing_scale = sanitize_backing_scale(msg_f64_0(scr, scale_sel));
            raw_screens.push(CocoaScreenMetrics::from_cocoa_frames(
                primary_h,
                (
                    frame.origin.x,
                    frame.origin.y,
                    frame.size.width,
                    frame.size.height,
                ),
                (
                    visible.origin.x,
                    visible.origin.y,
                    visible.size.width,
                    visible.size.height,
                ),
                backing_scale,
            ));
        }
    }

    (primary_h, CocoaMultiDisplaySpace::new(&raw_screens))
}

fn cocoa_frame_to_phys_rect(frame: CgRect) -> ScreenRect {
    let (primary_h, space) = snapshot_display_space();
    let rect_pts = cocoa_rect_to_top_left(
        primary_h,
        frame.origin.x,
        frame.origin.y,
        frame.size.width,
        frame.size.height,
    );
    space.rect_pts_to_phys(rect_pts).unwrap_or(rect_pts)
}

fn phys_rect_to_cocoa(phys_x: i32, phys_y: i32, phys_w: i32, phys_h: i32) -> CgRect {
    let (primary_h, space) = snapshot_display_space();
    let safe_w = phys_w.max(24);
    let safe_h = phys_h.max(24);
    if let Some((cx, cy, cw, ch)) =
        space.rect_phys_to_cocoa_frame(primary_h, phys_x, phys_y, safe_w, safe_h)
    {
        return CgRect {
            origin: CgPoint { x: cx, y: cy },
            size: CgSize {
                width: cw.max(24.0),
                height: ch.max(24.0),
            },
        };
    }

    let (cx, cy) = top_left_to_cocoa_origin(primary_h, phys_x, phys_y, safe_h);
    CgRect {
        origin: CgPoint { x: cx, y: cy },
        size: CgSize {
            width: f64::from(safe_w),
            height: f64::from(safe_h),
        },
    }
}

/// Configures `NSPanel.becomesKeyOnlyIfNeeded` when supported so passive capsule and overlay clicks
/// never steal `[NSApp keyWindow]` from the underlying target editor.
pub(crate) unsafe fn set_window_becomes_key_only_if_needed(win: *mut c_void, enabled: bool) {
    if win.is_null() {
        return;
    }
    // SAFETY: Guards `setBecomesKeyOnlyIfNeeded:` behind `respondsToSelector:` so regular
    // non-`NSPanel` windows ignore the call safely.
    unsafe {
        let s = sel(c"setBecomesKeyOnlyIfNeeded:");
        if msg_bool1_ptr(win, sel(c"respondsToSelector:"), s) {
            msg_void1_bool(win, s, enabled);
        }
    }
}

/// Synchronously relinquishes AppKit `keyWindow` status across all ClipboardX panels and
/// deactivates `NSApp` so synthetic `Cmd+V` keystrokes land cleanly in the external paste target.
pub(crate) unsafe fn relinquish_all_own_key_windows() {
    // SAFETY: Executes on an AppKit-capable thread inside an active autorelease pool; restores
    // `becomesKeyOnlyIfNeeded = true` on the main panel, resigns any active `keyWindow`, and
    // clears `OWN_PANEL_HOLDS_KEY`.
    unsafe {
        if let Some(main_win) = resolve_role_window(WindowRole::Main) {
            set_window_becomes_key_only_if_needed(main_win, true);
            if msg_bool0(main_win, sel(c"isKeyWindow")) {
                msg_void0(main_win, sel(c"resignKeyWindow"));
            }
        }
        let app = shared_application();
        if !app.is_null() {
            let key = msg_ptr0(app, sel(c"keyWindow"));
            if !key.is_null() {
                msg_void0(key, sel(c"resignKeyWindow"));
            }
            if msg_bool0(app, sel(c"isActive")) {
                msg_void0(app, sel(c"deactivate"));
            }
        }
    }
    set_own_panel_holds_key(false);
}

/// Configures an AppKit `NSWindow` for GPUI-rendered custom drop shadows by enforcing zero-alpha
/// `[NSColor clearColor]` background (overriding GPUI's `0.0001` alpha workaround so transparent
/// outer shadow margins pass through mouse clicks naturally), clearing any residual layer clipping,
/// and disabling WindowServer's native drop shadow (`setHasShadow: false`) so `NSWindowStyleMask::Titled`
/// never draws a 1px dark rim border around borderless floating cards.
pub(crate) unsafe fn apply_transparent_custom_shadow_chrome(win: *mut c_void) {
    if win.is_null() {
        return;
    }
    // SAFETY: Caller verified `win` is a live `NSWindow*` inside an active autorelease pool.
    unsafe {
        msg_void1_bool(win, sel(c"setOpaque:"), false);
        let clear = msg_ptr0(cls(c"NSColor"), sel(c"clearColor"));
        if !clear.is_null() {
            msg_void1_ptr(win, sel(c"setBackgroundColor:"), clear);
        }
        let content_view = msg_ptr0(win, sel(c"contentView"));
        if !content_view.is_null() {
            let layer = msg_ptr0(content_view, sel(c"layer"));
            if !layer.is_null() {
                msg_void1_bool(layer, sel(c"setMasksToBounds:"), false);
            }
        }
        msg_void1_bool(win, sel(c"setHasShadow:"), false);
    }
}

/// Applies `[win setContentMinSize:]` in AppKit logical points to enforce stage-aware minimum
/// resize tracking dimensions including both sides of the custom shadow margin.
pub(crate) unsafe fn apply_window_min_content_size_pts(
    win: *mut c_void,
    min_logical_w: f64,
    min_logical_h: f64,
    shadow_margin_pt: f64,
) {
    if win.is_null() {
        return;
    }
    let pad = shadow_margin_pt.max(0.0) * 2.0;
    let size = CgSize {
        width: (min_logical_w.max(24.0) + pad).max(24.0),
        height: (min_logical_h.max(24.0) + pad).max(24.0),
    };
    // SAFETY: Caller verified `win` is a live `NSWindow*`; `setContentMinSize:` accepts `NSSize`.
    unsafe {
        msg_void1_size(win, sel(c"setContentMinSize:"), size);
    }
}

pub(crate) unsafe fn nswindow_dpi(win: *mut c_void) -> u32 {
    if win.is_null() {
        return 96;
    }
    // SAFETY: Caller verified `win` is a live `NSWindow*`.
    let scale = sanitize_backing_scale(unsafe { msg_f64_0(win, sel(c"backingScaleFactor")) });
    (scale * 96.0).round().clamp(48.0, 768.0) as u32
}

fn dpi_at_phys_point(space: &CocoaMultiDisplaySpace, phys_x: i32, phys_y: i32) -> u32 {
    let scale = space.scale_for_point_phys(phys_x, phys_y);
    (scale * 96.0).round().clamp(48.0, 768.0) as u32
}

pub(crate) fn inset_rect_by_margin(rect: ScreenRect, margin: i32) -> ScreenRect {
    inset_visual_rect_by_shadow_margin(rect, margin)
}

pub(crate) fn expand_bounds_by_margin(
    vis_x: i32,
    vis_y: i32,
    vis_w: i32,
    vis_h: i32,
    margin: i32,
) -> (i32, i32, i32, i32) {
    expand_visual_bounds_by_shadow_margin(vis_x, vis_y, vis_w, vis_h, margin)
}

pub(crate) unsafe fn window_frame_rect_phys(win: *mut c_void) -> ScreenRect {
    // SAFETY: Caller verified `win` is a live `NSWindow*`.
    let frame = unsafe { msg_rect0(win, sel(c"frame")) };
    cocoa_frame_to_phys_rect(frame)
}

/// Synchronously renders layer-backed GPUI content subviews inside the active `CATransaction`
/// so Metal `presentsWithTransaction` commits the newly sized drawable atomically with the frame.
unsafe fn display_window_content_layers_sync(win: *mut c_void) {
    if win.is_null() {
        return;
    }
    // SAFETY: Caller verified `win` is a live `NSWindow*` on the main thread inside an autorelease
    // pool. Only subviews implementing `displayLayer:` (GPUI's backing `NSView`) are redrawn.
    unsafe {
        let content_view = msg_ptr0(win, sel(c"contentView"));
        if content_view.is_null() {
            return;
        }
        msg_void0(content_view, sel(c"layoutSubtreeIfNeeded"));
        let subviews = msg_ptr0(content_view, sel(c"subviews"));
        if subviews.is_null() {
            return;
        }
        let count = msg_usize0(subviews, sel(c"count"));
        let obj_at = sel(c"objectAtIndex:");
        let responds_sel = sel(c"respondsToSelector:");
        let display_layer_sel = sel(c"displayLayer:");
        let layer_sel = sel(c"layer");
        let set_needs_display_sel = sel(c"setNeedsDisplay");
        let display_if_needed_sel = sel(c"displayIfNeeded");
        for i in 0..count {
            let subview = msg_ptr1_usize(subviews, obj_at, i);
            if subview.is_null() || !msg_bool1_ptr(subview, responds_sel, display_layer_sel) {
                continue;
            }
            let layer = msg_ptr0(subview, layer_sel);
            if !layer.is_null() {
                msg_void0(layer, set_needs_display_sel);
                msg_void0(layer, display_if_needed_sel);
            }
        }
    }
}

/// Applies `target` to `win` inside a zero-animation CoreAnimation transaction.
///
/// Pure translations use `setFrameOrigin:` without forcing a redundant Metal redraw. Size changes
/// disable implicit CoreAnimation actions, apply `setFrame:display:NO animate:NO`, and synchronously
/// trigger the GPUI backing layer's `displayLayer:` (`presentsWithTransaction = YES`) before
/// committing the transaction so WindowServer presents the new bounds and drawable atomically.
pub(crate) unsafe fn apply_cocoa_frame_in_ca_transaction(win: *mut c_void, target: CgRect) {
    if win.is_null() {
        return;
    }
    // SAFETY: Caller verified `win` is a live `NSWindow*` on the main thread with no GPUI `App`
    // borrow held, so `setFrameSize:` and `displayLayer:` callbacks are reentrancy-safe.
    unsafe {
        let old = msg_rect0(win, sel(c"frame"));
        let size_changed = (old.size.width - target.size.width).abs() > 0.01
            || (old.size.height - target.size.height).abs() > 0.01;
        if !size_changed {
            let origin_changed = (old.origin.x - target.origin.x).abs() > 0.01
                || (old.origin.y - target.origin.y).abs() > 0.01;
            if origin_changed {
                msg_void1_point(win, sel(c"setFrameOrigin:"), target.origin);
            }
            return;
        }
        let ca_tx = cls(c"CATransaction");
        if ca_tx.is_null() {
            msg_void_set_frame(win, target, true, false);
            return;
        }
        msg_void0(ca_tx, sel(c"begin"));
        msg_void1_bool(ca_tx, sel(c"setDisableActions:"), true);
        msg_void_set_frame(win, target, false, false);
        display_window_content_layers_sync(win);
        msg_void0(ca_tx, sel(c"commit"));
    }
}

/// Flushes any pending CoreAnimation transaction on the main thread so committed frame and Metal
/// drawable updates reach WindowServer immediately.
pub(crate) fn flush_ca_transaction() {
    let _pool = AutoreleasePool::new();
    // SAFETY: Guards `[CATransaction flush]` behind `NSThread.isMainThread`.
    unsafe {
        if !msg_bool0(cls(c"NSThread"), sel(c"isMainThread")) {
            return;
        }
        let ca_tx = cls(c"CATransaction");
        if !ca_tx.is_null() {
            msg_void0(ca_tx, sel(c"flush"));
        }
    }
}

pub(crate) unsafe fn set_window_frame_phys(win: *mut c_void, x: i32, y: i32, w: i32, h: i32) {
    let rect = phys_rect_to_cocoa(x, y, w, h);
    // SAFETY: Caller verified `win` is a live `NSWindow*` outside active GPUI borrows.
    unsafe {
        apply_cocoa_frame_in_ca_transaction(win, rect);
    }
}

pub(crate) unsafe fn main_window_visual_rect_phys(win: *mut c_void) -> ScreenRect {
    // SAFETY: Caller verified `win` is a live `NSWindow*`.
    let outer = unsafe { window_frame_rect_phys(win) };
    let (_, space) = snapshot_display_space();
    let cx = outer.0.saturating_add((outer.2 - outer.0) / 2);
    let cy = outer.1.saturating_add((outer.3 - outer.1) / 2);
    let dpi = dpi_at_phys_point(&space, cx, cy);
    let margin = global_window_chrome().main_shadow_margin_phys(dpi);
    inset_rect_by_margin(outer, margin)
}

pub(crate) fn main_window_corner_radius_phys_at(phys_x: i32, phys_y: i32) -> i32 {
    let (_, space) = snapshot_display_space();
    let dpi = dpi_at_phys_point(&space, phys_x, phys_y);
    global_window_chrome().main_corner_radius_phys(dpi)
}

pub(crate) fn main_window_resize_hit_slop_phys_at(phys_x: i32, phys_y: i32) -> i32 {
    let (_, space) = snapshot_display_space();
    let dpi = dpi_at_phys_point(&space, phys_x, phys_y);
    global_window_chrome().main_resize_hit_slop_phys(dpi)
}

pub(crate) unsafe fn set_main_window_visual_bounds_phys(
    win: *mut c_void,
    vis_x: i32,
    vis_y: i32,
    vis_w: i32,
    vis_h: i32,
) {
    let (_, space) = snapshot_display_space();
    let cx = vis_x.saturating_add(vis_w.max(24) / 2);
    let cy = vis_y.saturating_add(vis_h.max(24) / 2);
    let dpi = dpi_at_phys_point(&space, cx, cy);
    let margin = global_window_chrome().main_shadow_margin_phys(dpi);
    let (ox, oy, ow, oh) = expand_bounds_by_margin(vis_x, vis_y, vis_w, vis_h, margin);
    // SAFETY: Caller verified `win` is a live `NSWindow*`.
    unsafe {
        set_window_frame_phys(win, ox, oy, ow, oh);
    }
}

pub(crate) fn cursor_screen_pos_phys() -> Option<ScreenPoint> {
    let _pool = AutoreleasePool::new();
    let (primary_h, space) = snapshot_display_space();
    // SAFETY: `[NSEvent mouseLocation]` is a read-only class property returning global Cocoa coordinates.
    let loc = unsafe { msg_point0(cls(c"NSEvent"), sel(c"mouseLocation")) };
    let top_left_y = primary_h - loc.y;
    Some(
        space
            .point_pts_to_phys(loc.x, top_left_y)
            .unwrap_or((loc.x.round() as i32, top_left_y.round() as i32)),
    )
}

pub(crate) fn monitor_work_area_at_phys(phys_x: i32, phys_y: i32) -> Option<ScreenRect> {
    let (_, space) = snapshot_display_space();
    space.work_area_at_phys(phys_x, phys_y).or_else(|| {
        let areas = space.all_work_areas_phys();
        select_work_area_for_point(&areas, phys_x, phys_y)
    })
}

unsafe fn resolve_live_main_nswindow_readonly() -> Option<*mut c_void> {
    let roles = global_window_roles();
    let cached = roles.get(WindowRole::Main) as *mut c_void;
    // SAFETY: Verifies cached main `NSWindow*` against `[NSApp windows]`, falling back to
    // unreserved `keyWindow` or first visible window without mutating the role table.
    unsafe {
        let app = shared_application();
        if app.is_null() {
            return None;
        }
        let windows = msg_ptr0(app, sel(c"windows"));
        let count = msg_usize0(windows, sel(c"count"));
        let obj_at = sel(c"objectAtIndex:");
        if !cached.is_null() {
            for i in 0..count {
                if msg_ptr1_usize(windows, obj_at, i) == cached {
                    return Some(cached);
                }
            }
        }
        let key = msg_ptr0(app, sel(c"keyWindow"));
        if is_role_window_candidate(key, WindowRole::Main) {
            return Some(key);
        }
        let is_vis = sel(c"isVisible");
        for i in 0..count {
            let win = msg_ptr1_usize(windows, obj_at, i);
            if is_role_window_candidate(win, WindowRole::Main) && msg_bool0(win, is_vis) {
                return Some(win);
            }
        }
        None
    }
}

pub(crate) fn main_window_center_phys(
    primary_h: f64,
    space: &CocoaMultiDisplaySpace,
) -> Option<ScreenPoint> {
    let _pool = AutoreleasePool::new();
    // SAFETY: Reads `frame` on a validated live main `NSWindow*`.
    let frame = unsafe {
        let win = resolve_live_main_nswindow_readonly()?;
        msg_rect0(win, sel(c"frame"))
    };
    let rect_pts = cocoa_rect_to_top_left(
        primary_h,
        frame.origin.x,
        frame.origin.y,
        frame.size.width,
        frame.size.height,
    );
    let (l, t, r, b) = space.rect_pts_to_phys(rect_pts).unwrap_or(rect_pts);
    Some((l + (r - l) / 2, t + (b - t) / 2))
}

pub(crate) fn general_pasteboard_change_count() -> Option<u64> {
    let _pool = AutoreleasePool::new();
    // SAFETY: Queries `[[NSPasteboard generalPasteboard] changeCount]` (`NSInteger`).
    let count = unsafe {
        let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
        if pb.is_null() {
            return None;
        }
        msg_isize0(pb, sel(c"changeCount"))
    };
    u64::try_from(count).ok()
}

/// Queries macOS 15.4+ / Tahoe `[[NSPasteboard generalPasteboard] accessBehavior]`, returning
/// `None` on earlier macOS releases where the selector is absent.
pub(crate) fn query_general_pasteboard_access_behavior() -> Option<isize> {
    let _pool = AutoreleasePool::new();
    // SAFETY: Guards `accessBehavior` behind `respondsToSelector:` so older AppKit runtimes never
    // raise an unrecognized-selector exception.
    unsafe {
        let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
        if pb.is_null() {
            return None;
        }
        let access_sel = sel(c"accessBehavior");
        if !msg_bool1_ptr(pb, sel(c"respondsToSelector:"), access_sel) {
            return None;
        }
        Some(msg_isize0(pb, access_sel))
    }
}

/// Constructs an autoreleased `NSImage` backed by an AppKit-owned `NSBitmapImageRep` populated
/// from top-down premultiplied 32-bit RGBA pixels.
///
/// # Safety
/// Must be called within an active Objective-C [`AutoreleasePool`] on an AppKit-capable thread.
pub(crate) unsafe fn build_nsimage_from_premultiplied_rgba(
    width: usize,
    height: usize,
    rgba_pixels: &[u8],
) -> Option<*mut c_void> {
    let expected_len = width.checked_mul(height)?.checked_mul(4)?;
    if width == 0 || height == 0 || rgba_pixels.len() != expected_len {
        return None;
    }
    let w_isize = isize::try_from(width).ok()?;
    let h_isize = isize::try_from(height).ok()?;
    let row_bytes = isize::try_from(width.checked_mul(4)?).ok()?;

    // SAFETY: Allocates an `NSBitmapImageRep` with AppKit-owned pixel planes (`planes = NULL`),
    // copies `expected_len` premultiplied RGBA bytes into `[rep bitmapData]`, and attaches the
    // representation to an autoreleased `NSImage` of matching point dimensions.
    unsafe {
        let color_space = rust_to_nsstring("NSCalibratedRGBColorSpace")?;
        let alloc_sel = sel(c"alloc");
        let autorelease_sel = sel(c"autorelease");
        let raw_rep = msg_init_rgba_bitmap_rep(
            msg_ptr0(cls(c"NSBitmapImageRep"), alloc_sel),
            w_isize,
            h_isize,
            row_bytes,
            color_space,
        );
        let rep = msg_ptr0(raw_rep, autorelease_sel);
        if rep.is_null() {
            return None;
        }
        let dst = msg_ptr0(rep, sel(c"bitmapData")).cast::<u8>();
        if dst.is_null() {
            return None;
        }
        std::ptr::copy_nonoverlapping(rgba_pixels.as_ptr(), dst, expected_len);

        let size = CgSize {
            width: width as f64,
            height: height as f64,
        };
        let raw_img = msg_init_with_size(
            msg_ptr0(cls(c"NSImage"), alloc_sel),
            sel(c"initWithSize:"),
            size,
        );
        let img = msg_ptr0(raw_img, autorelease_sel);
        if img.is_null() {
            return None;
        }
        msg_void1_ptr(img, sel(c"addRepresentation:"), rep);
        Some(img)
    }
}

pub(crate) fn read_general_pasteboard_types() -> Vec<String> {
    let _pool = AutoreleasePool::new();
    // SAFETY: Reads `[NSPasteboard generalPasteboard].types` inside an active autorelease pool.
    unsafe {
        let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
        if pb.is_null() {
            return Vec::new();
        }
        read_types_from_pasteboard_ptr(pb)
    }
}

unsafe fn read_types_from_pasteboard_ptr(pb: *mut c_void) -> Vec<String> {
    // SAFETY: Caller guarantees `pb` is a live `NSPasteboard*` within an autorelease pool.
    unsafe {
        let types = msg_ptr0(pb, sel(c"types"));
        if !is_nsarray_instance(types) {
            return Vec::new();
        }
        let count = msg_usize0(types, sel(c"count"));
        let obj_at = sel(c"objectAtIndex:");
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let item = msg_ptr1_usize(types, obj_at, i);
            if let Some(name) = nsstring_to_rust_lossless(item) {
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_owned());
                }
            }
        }
        out
    }
}

const MAX_MACOS_FILE_PATH_BYTES: usize = 32_768;

pub(crate) fn read_pasteboard_raw(
    check_confidential: bool,
    max_text_bytes: usize,
    max_image_bytes: usize,
    collect_native_raw: bool,
) -> MacosPasteboardReadResult {
    let _pool = AutoreleasePool::new();
    // SAFETY: Reads `NSPasteboard.generalPasteboard` types, changeCount, items, strings, and data
    // buffers within a single autorelease pool scope on this thread.
    unsafe {
        let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
        if pb.is_null() {
            return MacosPasteboardReadResult::Unavailable;
        }
        let change_sel = sel(c"changeCount");
        let change_before = u64::try_from(msg_isize0(pb, change_sel)).ok();
        let formats = read_types_from_pasteboard_ptr(pb);
        let plan = plan_macos_pasteboard_read(&formats, check_confidential, collect_native_raw);
        if plan.block_confidential {
            return MacosPasteboardReadResult::ConfidentialBlocked;
        }

        let mut files = Vec::new();
        if plan.read_files {
            if let Some(&file_uti_name) =
                select_declared_macos_pasteboard_utis(&formats, MACOS_FILE_URL_PASTEBOARD_TYPES)
                    .first()
                && let Some(file_uti) = rust_to_nsstring(file_uti_name)
            {
                let items = msg_ptr0(pb, sel(c"pasteboardItems"));
                if is_nsarray_instance(items) {
                    let item_count = msg_usize0(items, sel(c"count")).min(4_096);
                    let obj_at = sel(c"objectAtIndex:");
                    let str_for_type = sel(c"stringForType:");
                    let url_cls = cls(c"NSURL");
                    let url_with_str = sel(c"URLWithString:");
                    let file_path_url_sel = sel(c"filePathURL");
                    let path_sel = sel(c"path");

                    for i in 0..item_count {
                        let pb_item = msg_ptr1_usize(items, obj_at, i);
                        let url_ns_str = msg_ptr1_ptr(pb_item, str_for_type, file_uti.cast_const());
                        if !is_nsstring_instance(url_ns_str) {
                            continue;
                        }
                        let ns_url = msg_ptr1_ptr(url_cls, url_with_str, url_ns_str.cast_const());
                        if ns_url.is_null() {
                            continue;
                        }
                        let resolved_url = {
                            let fp = msg_ptr0(ns_url, file_path_url_sel);
                            if fp.is_null() { ns_url } else { fp }
                        };
                        let path_ns = msg_ptr0(resolved_url, path_sel);
                        if let Some(p) =
                            nsstring_to_rust_bounded(path_ns, MAX_MACOS_FILE_PATH_BYTES)
                                .into_ready()
                            && !p.trim().is_empty()
                        {
                            files.push(p);
                        }
                    }
                }
            }
            if files.is_empty()
                && let Some(&legacy_uti_name) = select_declared_macos_pasteboard_utis(
                    &formats,
                    MACOS_LEGACY_FILENAMES_PASTEBOARD_TYPES,
                )
                .first()
                && let Some(legacy_uti) = rust_to_nsstring(legacy_uti_name)
            {
                let plist = msg_ptr1_ptr(pb, sel(c"propertyListForType:"), legacy_uti.cast_const());
                if is_nsarray_instance(plist) {
                    let count = msg_usize0(plist, sel(c"count")).min(4_096);
                    let obj_at = sel(c"objectAtIndex:");
                    for i in 0..count {
                        let elem = msg_ptr1_usize(plist, obj_at, i);
                        if let Some(p) =
                            nsstring_to_rust_bounded(elem, MAX_MACOS_FILE_PATH_BYTES).into_ready()
                            && !p.trim().is_empty()
                        {
                            files.push(p);
                        }
                    }
                }
            }
        }

        let str_for_type = sel(c"stringForType:");
        let data_for_type = sel(c"dataForType:");

        let read_first_string =
            |candidates: &[&str], limit: usize| -> MacosBoundedReadOutcome<String> {
                read_first_declared_macos_uti(&formats, candidates, |uti_name| {
                    let Some(uti) = rust_to_nsstring(uti_name) else {
                        return MacosBoundedReadOutcome::EmptyOrInvalid;
                    };
                    let str_outcome = nsstring_to_rust_bounded(
                        msg_ptr1_ptr(pb, str_for_type, uti.cast_const()),
                        limit,
                    );
                    if !matches!(str_outcome, MacosBoundedReadOutcome::EmptyOrInvalid)
                        || !is_macos_utf16_pasteboard_uti(uti_name)
                    {
                        return str_outcome;
                    }
                    match nsdata_to_vec_bounded(
                        msg_ptr1_ptr(pb, data_for_type, uti.cast_const()),
                        macos_utf16_raw_byte_budget(limit),
                    ) {
                        MacosBoundedReadOutcome::Ready(raw) => {
                            decode_macos_utf16_pasteboard_bytes(uti_name, &raw, limit)
                        }
                        MacosBoundedReadOutcome::Oversized => MacosBoundedReadOutcome::Oversized,
                        MacosBoundedReadOutcome::EmptyOrInvalid => {
                            MacosBoundedReadOutcome::EmptyOrInvalid
                        }
                    }
                })
            };

        let read_first_data =
            |candidates: &[&str], limit: usize| -> MacosBoundedReadOutcome<Vec<u8>> {
                read_first_declared_macos_uti(&formats, candidates, |uti_name| {
                    let Some(uti) = rust_to_nsstring(uti_name) else {
                        return MacosBoundedReadOutcome::EmptyOrInvalid;
                    };
                    nsdata_to_vec_bounded(msg_ptr1_ptr(pb, data_for_type, uti.cast_const()), limit)
                })
            };

        let plain_text = if plan.read_plain_text {
            read_first_string(MACOS_PLAIN_TEXT_PASTEBOARD_TYPES, max_text_bytes).into_ready()
        } else {
            None
        };

        let html = if plan.read_html {
            read_first_string(MACOS_HTML_PASTEBOARD_TYPES, max_text_bytes).into_ready()
        } else {
            None
        };

        let rtf = if plan.read_rtf {
            read_first_data(MACOS_RTF_PASTEBOARD_TYPES, max_text_bytes)
                .into_ready()
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .filter(|s| !s.is_empty())
        } else {
            None
        };

        let png_outcome = if plan.read_png {
            read_first_data(MACOS_PNG_PASTEBOARD_TYPES, max_image_bytes)
        } else {
            MacosBoundedReadOutcome::EmptyOrInvalid
        };

        let raw_tiff = if should_fallback_to_macos_tiff(plan.allow_tiff_fallback, &png_outcome) {
            read_first_data(MACOS_TIFF_PASTEBOARD_TYPES, max_image_bytes).into_ready()
        } else {
            None
        };
        let native_png = png_outcome.into_ready();

        let mut collector = NativeFormatBudgetCollector::new(OsKind::MacOs);
        if plan.collect_native_raw {
            let length_sel = sel(c"length");
            for fmt in &formats {
                let remaining = collector.remaining_budget_bytes();
                if remaining == 0 || !collector.can_accept_name(fmt) {
                    continue;
                }
                let Some(ns_uti) = rust_to_nsstring(fmt) else {
                    continue;
                };
                let ns_data = msg_ptr1_ptr(pb, data_for_type, ns_uti.cast_const());
                if !is_nsdata_instance(ns_data) {
                    continue;
                }
                let byte_len = msg_usize0(ns_data, length_sel);
                if !collector.can_accept_len(byte_len) {
                    continue;
                }
                let limit = remaining.min(MAX_SINGLE_NATIVE_FORMAT_BYTES);
                if let Some(bytes) = nsdata_to_vec(ns_data, limit) {
                    let _ = collector.try_push(fmt.clone(), bytes);
                }
            }
        }

        let change_after = u64::try_from(msg_isize0(pb, change_sel)).ok();
        if is_pasteboard_change_count_torn(change_before, change_after) {
            return MacosPasteboardReadResult::TornChangeCount;
        }

        MacosPasteboardReadResult::Ready(MacosRawPasteboard {
            formats,
            os_confidential: plan.os_confidential,
            deferred_word_link_object: plan.deferred_word_link_object,
            files,
            plain_text,
            html,
            rtf,
            native_png,
            raw_tiff,
            native_formats: collector.finish(),
        })
    }
}

pub(crate) fn convert_tiff_to_png_with_dims(
    tiff_bytes: &[u8],
    max_image_bytes: usize,
) -> Option<(Vec<u8>, u32, u32)> {
    let _pool = AutoreleasePool::new();
    // SAFETY: Converts `NSData` TIFF bytes via AppKit `NSBitmapImageRep` into PNG bytes.
    let png_bytes = unsafe {
        let tiff_data = slice_to_nsdata(tiff_bytes)?;
        let rep = msg_ptr1_ptr(
            cls(c"NSBitmapImageRep"),
            sel(c"imageRepWithData:"),
            tiff_data.cast_const(),
        );
        if rep.is_null() {
            return None;
        }
        let empty_dict = msg_ptr0(cls(c"NSDictionary"), sel(c"dictionary"));
        let png_data = msg_ptr2_usize_ptr(
            rep,
            sel(c"representationUsingType:properties:"),
            NS_BITMAP_IMAGE_FILE_TYPE_PNG,
            empty_dict,
        );
        nsdata_to_vec(png_data, max_image_bytes)?
    };
    let (w, h) = read_png_ihdr_dimensions(&png_bytes)?;
    Some((png_bytes, w, h))
}

pub(crate) fn clear_general_pasteboard() -> Result<(), PlatformError> {
    let _pool = AutoreleasePool::new();
    // SAFETY: Invokes `[[NSPasteboard generalPasteboard] clearContents]`.
    unsafe {
        let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
        if pb.is_null() {
            return Err(PlatformError::Clipboard(
                "NSPasteboard.generalPasteboard unavailable".to_owned(),
            ));
        }
        let _ = msg_isize0(pb, sel(c"clearContents"));
    }
    Ok(())
}

fn write_pasteboard_transaction(
    payload: &ClipboardPayload,
    native_formats: &[CapturedNativeFormat],
    staged_file_paths: &[String],
    sensitivity: ClipboardSensitivity,
) -> Result<(), PlatformError> {
    let _pool = AutoreleasePool::new();
    // SAFETY: Clears `NSPasteboard.generalPasteboard` once and populates canonical UTI
    // representations, optional staged file URLs for dual-channel image paste, and validated
    // macOS-native custom pasteboard types.
    unsafe {
        let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
        if pb.is_null() {
            return Err(PlatformError::Clipboard(
                "NSPasteboard.generalPasteboard unavailable".to_owned(),
            ));
        }
        let _ = msg_isize0(pb, sel(c"clearContents"));

        let set_str = sel(c"setString:forType:");
        let set_data = sel(c"setData:forType:");

        match payload {
            ClipboardPayload::Text { plain } => {
                let ns_str = rust_to_nsstring(plain).ok_or_else(|| {
                    PlatformError::Clipboard("encode UTF-8 text failed".to_owned())
                })?;
                let uti = rust_to_nsstring("public.utf8-plain-text")
                    .ok_or_else(|| PlatformError::Clipboard("encode UTI failed".to_owned()))?;
                if !msg_bool2_ptr_ptr(pb, set_str, ns_str, uti) {
                    return Err(PlatformError::Clipboard(
                        "NSPasteboard setString:forType: failed".to_owned(),
                    ));
                }
            }
            ClipboardPayload::RichText { plain, html, rtf } => {
                let mut wrote_plain = false;
                let mut wrote_html = false;
                let mut wrote_rtf = false;
                if let (Some(ns_str), Some(uti)) = (
                    rust_to_nsstring(plain),
                    rust_to_nsstring("public.utf8-plain-text"),
                ) {
                    wrote_plain = msg_bool2_ptr_ptr(pb, set_str, ns_str, uti);
                }
                if let Some(h) = html {
                    let clean_html = normalize_html_for_clipboard_write(h);
                    if !clean_html.is_empty()
                        && let (Some(ns_html), Some(uti)) = (
                            rust_to_nsstring(&clean_html),
                            rust_to_nsstring("public.html"),
                        )
                    {
                        wrote_html = msg_bool2_ptr_ptr(pb, set_str, ns_html, uti);
                    }
                }
                if let Some(r) = rtf
                    && !r.is_empty()
                    && let (Some(ns_rtf), Some(uti)) = (
                        slice_to_nsdata(r.as_bytes()),
                        rust_to_nsstring("public.rtf"),
                    )
                {
                    wrote_rtf = msg_bool2_ptr_ptr(pb, set_data, ns_rtf, uti);
                }
                validate_macos_richtext_write_outcome(wrote_plain, wrote_html, wrote_rtf)?;
            }
            ClipboardPayload::Image { png_bytes, .. } => {
                let ns_png = slice_to_nsdata(png_bytes)
                    .ok_or_else(|| PlatformError::Clipboard("encode NSData failed".to_owned()))?;
                let uti = rust_to_nsstring("public.png")
                    .ok_or_else(|| PlatformError::Clipboard("encode PNG UTI failed".to_owned()))?;
                if !msg_bool2_ptr_ptr(pb, set_data, ns_png, uti) {
                    return Err(PlatformError::Clipboard(
                        "NSPasteboard setData:forType: public.png failed".to_owned(),
                    ));
                }
                if let Some(first_path) = staged_file_paths
                    .iter()
                    .map(|p| p.trim())
                    .find(|p| !p.is_empty())
                    && let Some(ns_path) = rust_to_nsstring(first_path)
                {
                    let ns_url = msg_ptr1_ptr(
                        cls(c"NSURL"),
                        sel(c"fileURLWithPath:"),
                        ns_path.cast_const(),
                    );
                    if !ns_url.is_null() {
                        let abs_url_str = msg_ptr0(ns_url, sel(c"absoluteString"));
                        if !abs_url_str.is_null()
                            && let Some(file_uti) = rust_to_nsstring("public.file-url")
                        {
                            let _ = msg_bool2_ptr_ptr(pb, set_str, abs_url_str, file_uti);
                        }
                    }
                }
            }
            ClipboardPayload::Files { paths } => {
                let arr = msg_ptr0(cls(c"NSMutableArray"), sel(c"array"));
                let add_obj = sel(c"addObject:");
                let url_cls = cls(c"NSURL");
                let file_url_sel = sel(c"fileURLWithPath:");
                for p in paths {
                    let trimmed = p.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Some(ns_path) = rust_to_nsstring(trimmed) {
                        let ns_url = msg_ptr1_ptr(url_cls, file_url_sel, ns_path.cast_const());
                        if !ns_url.is_null() {
                            msg_void1_ptr(arr, add_obj, ns_url);
                        }
                    }
                }
                if msg_usize0(arr, sel(c"count")) == 0
                    || !msg_bool1_ptr(pb, sel(c"writeObjects:"), arr)
                {
                    return Err(PlatformError::Clipboard(
                        "NSPasteboard writeObjects: file URLs failed".to_owned(),
                    ));
                }
            }
        }

        let mut seen_types: Vec<&str> = Vec::new();
        let mut total_written: usize = 0;
        for nf in native_formats {
            if nf.os_kind != OsKind::MacOs {
                continue;
            }
            let trimmed = nf.format_name.trim();
            if trimmed.is_empty()
                || nf.bytes.is_empty()
                || nf.bytes.len() > MAX_SINGLE_NATIVE_FORMAT_BYTES
                || is_forbidden_native_raw_format(trimmed)
                || seen_types
                    .iter()
                    .any(|prev| prev.eq_ignore_ascii_case(trimmed))
            {
                continue;
            }
            let Some(next_total) = total_written.checked_add(nf.bytes.len()) else {
                continue;
            };
            if next_total > MAX_TOTAL_NATIVE_BATCH_BYTES {
                continue;
            }
            if let (Some(ns_raw), Some(ns_uti)) =
                (slice_to_nsdata(&nf.bytes), rust_to_nsstring(trimmed))
            {
                let _ = msg_bool2_ptr_ptr(pb, set_data, ns_raw, ns_uti);
                seen_types.push(trimmed);
                total_written = next_total;
            }
        }
        if sensitivity.is_confidential() {
            for marker in macos_emitted_confidential_markers() {
                let ns_data = slice_to_nsdata(marker.payload).ok_or_else(|| {
                    PlatformError::Clipboard(format!(
                        "encode NSData for macOS privacy UTI `{}` failed",
                        marker.format_name
                    ))
                })?;
                let ns_uti = rust_to_nsstring(marker.format_name).ok_or_else(|| {
                    PlatformError::Clipboard(format!(
                        "encode macOS privacy UTI `{}` failed",
                        marker.format_name
                    ))
                })?;
                if !msg_bool2_ptr_ptr(pb, set_data, ns_data, ns_uti) {
                    return Err(PlatformError::Clipboard(format!(
                        "NSPasteboard setData:forType: `{}` failed",
                        marker.format_name
                    )));
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn write_pasteboard_payload(payload: &ClipboardPayload) -> Result<(), PlatformError> {
    write_pasteboard_transaction(payload, &[], &[], ClipboardSensitivity::Standard)
}

pub(crate) fn write_pasteboard_batch(batch: &ClipboardWriteBatch) -> Result<(), PlatformError> {
    write_pasteboard_transaction(
        &batch.primary,
        &batch.native_formats,
        &batch.staged_file_paths,
        batch.sensitivity,
    )
}

/// Plays a cached in-memory RIFF/WAVE cue asynchronously via AppKit `NSSound` without spawning
/// external subprocesses or holding open a persistent CoreAudio device stream.
pub(crate) fn play_sound_cue_appkit(cue: SoundCue) {
    static COPY_NS_SOUND: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    static PASTE_NS_SOUND: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

    if !try_acquire_global_audio_cue_slot() {
        return;
    }

    let _pool = AutoreleasePool::new();
    let slot = match cue {
        SoundCue::CopyCaptured => &COPY_NS_SOUND,
        SoundCue::PasteDispatched => &PASTE_NS_SOUND,
    };
    let sound_addr = *slot.get_or_init(|| {
        let wav = sound_cue_wav_bytes(cue);
        // SAFETY: Allocates and retains a process-lifetime `NSSound*` initialized from valid
        // in-memory RIFF/WAVE bytes wrapped in a temporary `NSData*`.
        unsafe {
            let Some(data) = slice_to_nsdata(wav) else {
                return 0;
            };
            let raw = msg_ptr0(cls(c"NSSound"), sel(c"alloc"));
            if raw.is_null() {
                return 0;
            }
            let initialized = msg_ptr1_ptr(raw, sel(c"initWithData:"), data.cast_const());
            initialized as usize
        }
    });
    if sound_addr == 0 {
        return;
    }
    let sound = sound_addr as *mut c_void;
    // SAFETY: `sound` is a retained `NSSound*` initialized once for the lifetime of the process;
    // stopping any overlapping playback before `[sound play]` restarts the short cue cleanly.
    unsafe {
        if msg_bool0(sound, sel(c"isPlaying")) {
            msg_void0(sound, sel(c"stop"));
        }
        let _ = msg_bool0(sound, sel(c"play"));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::{
        AtomicBool, NS_WINDOW_STYLE_MASK_NONACTIVATING_PANEL, is_main_panel_style,
        is_own_visible_panel_key, resolve_panel_key_focus,
    };

    #[test]
    fn ordinary_status_window_cannot_be_captured_as_the_main_panel() {
        let borderless_style = 0;
        assert!(!is_main_panel_style(borderless_style));
        assert!(is_main_panel_style(
            NS_WINDOW_STYLE_MASK_NONACTIVATING_PANEL
        ));
    }

    #[test]
    fn native_key_focus_overrides_stale_cache_after_external_focus_change() {
        let cached = AtomicBool::new(true);

        // A nonactivating panel can receive keystrokes while an external editor is foreground.
        assert!(resolve_panel_key_focus(&cached, Some(true)));
        assert!(resolve_panel_key_focus(&cached, None));

        // After AppKit reports key loss, the old true value must not keep the panel open.
        assert!(!resolve_panel_key_focus(&cached, Some(false)));
        assert!(!resolve_panel_key_focus(&cached, None));
    }

    #[test]
    fn counterexample_hidden_or_status_bar_window_never_counts_as_holding_panel_key() {
        assert!(!is_own_visible_panel_key(
            true,
            false,
            NS_WINDOW_STYLE_MASK_NONACTIVATING_PANEL
        ));
        assert!(!is_own_visible_panel_key(true, true, 0));
        assert!(is_own_visible_panel_key(
            true,
            true,
            NS_WINDOW_STYLE_MASK_NONACTIVATING_PANEL
        ));
    }

    #[test]
    fn property_panel_key_focus_cache_synchronizes_all_observations() {
        for initial in [false, true] {
            for observed in [None, Some(false), Some(true)] {
                let cache = AtomicBool::new(initial);
                let out = resolve_panel_key_focus(&cache, observed);
                let expected = observed.unwrap_or(initial);
                assert_eq!(out, expected);
                assert_eq!(cache.load(Ordering::Acquire), expected);
            }
        }
    }
}
