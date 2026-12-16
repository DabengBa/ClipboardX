//! AppKit `NSApplication`, `NSWorkspace`, `NSWindow` role management, heterogeneous multi-display
//! `NSScreen` coordinate mapping, and `NSPasteboard` / `NSBitmapImageRep` FFI helpers.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

use cbx_model::{
    CocoaMultiDisplaySpace, CocoaScreenMetrics, ScreenPoint, ScreenRect, SoundCue, WindowRole,
    cocoa_rect_to_top_left, expand_visual_bounds_by_shadow_margin, global_window_chrome,
    global_window_roles, inset_visual_rect_by_shadow_margin, sanitize_backing_scale,
    select_work_area_for_point, top_left_to_cocoa_origin,
};
use cbx_platform_shared::{sound_cue_wav_bytes, try_acquire_global_audio_cue_slot};

use super::ax_cg::{CGDisplayBounds, CGMainDisplayID};
use super::objc::{
    AutoreleasePool, CgPoint, CgRect, CgSize, cls, msg_bool0, msg_bool1_isize, msg_bool1_ptr,
    msg_f64_0, msg_init_rgba_bitmap_rep, msg_init_with_size, msg_isize0, msg_point0, msg_ptr0,
    msg_ptr1_ptr, msg_ptr1_usize, msg_rect0, msg_usize0, msg_void_set_frame, msg_void0,
    msg_void1_bool, msg_void1_isize, msg_void1_point, msg_void1_ptr, msg_void1_size,
    msg_void1_usize, rust_to_nsstring, sel, slice_to_nsdata,
};
pub(crate) use super::pasteboard::{
    MacosPasteboardReadResult, clear_general_pasteboard, convert_tiff_to_png_with_dims,
    general_pasteboard_change_count, query_general_pasteboard_access_behavior,
    read_general_pasteboard_types, read_pasteboard_raw, write_pasteboard_batch,
    write_pasteboard_payload,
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
    fn dispatch_sync_f(
        queue: *const DispatchQueueOpaque,
        context: *mut c_void,
        work: unsafe extern "C" fn(*mut c_void),
    );
}

/// Returns `true` when the calling thread is AppKit's main thread.
pub(crate) fn is_main_thread() -> bool {
    // SAFETY: `+[NSThread isMainThread]` is thread-safe and callable from any thread.
    unsafe { msg_bool0(cls(c"NSThread"), sel(c"isMainThread")) }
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

/// Executes `f` synchronously on the macOS main thread.
///
/// Calls `f` inline when already executing on the main thread (avoiding `dispatch_sync` deadlock),
/// otherwise hops onto `_dispatch_main_q` via `dispatch_sync_f` inside a fresh autorelease pool.
pub(crate) fn run_on_main_thread_sync<R: Send, F: FnOnce() -> R + Send>(f: F) -> R {
    if is_main_thread() {
        let _pool = AutoreleasePool::new();
        return f();
    }
    struct SyncEnvelope<F, R> {
        func: Option<F>,
        result: std::mem::MaybeUninit<R>,
    }
    unsafe extern "C" fn trampoline<F: FnOnce() -> R, R>(ctx: *mut c_void) {
        let _pool = AutoreleasePool::new();
        // SAFETY: `ctx` points to the stack-pinned `SyncEnvelope<F, R>` valid for the duration of
        // `dispatch_sync_f` on the caller stack frame.
        let envelope = unsafe { &mut *ctx.cast::<SyncEnvelope<F, R>>() };
        if let Some(func) = envelope.func.take() {
            envelope.result.write(func());
        }
    }
    let mut envelope = SyncEnvelope {
        func: Some(f),
        result: std::mem::MaybeUninit::uninit(),
    };
    // SAFETY: `dispatch_sync_f` blocks until `trampoline` runs `func()` to completion and writes
    // `envelope.result` exactly once before returning on the calling thread.
    unsafe {
        dispatch_sync_f(
            &raw const _dispatch_main_q,
            (&mut envelope as *mut SyncEnvelope<F, R>).cast::<c_void>(),
            trampoline::<F, R>,
        );
        envelope.result.assume_init()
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
        if is_main_thread() {
            let app = shared_application();
            let key = msg_ptr0(app, sel(c"keyWindow"));
            let holds = if key.is_null() {
                false
            } else {
                let is_key = msg_bool0(key, sel(c"isKeyWindow"));
                let is_vis = msg_bool0(key, sel(c"isVisible"));
                let style = msg_usize0(key, sel(c"styleMask"));
                let roles = global_window_roles();
                let key_addr = key as usize;
                let registered_role = roles.get(WindowRole::Main) == key_addr
                    || roles.get(WindowRole::HoverPreview) == key_addr
                    || roles.get(WindowRole::TrayMenu) == key_addr;
                is_own_visible_panel_key_with_role(is_key, is_vis, style, registered_role)
            };
            Some(holds)
        } else {
            None
        }
    };
    resolve_panel_key_focus(&OWN_PANEL_HOLDS_KEY, observed)
}

const fn is_own_visible_panel_key_with_role(
    is_key: bool,
    is_visible: bool,
    style: usize,
    registered_role: bool,
) -> bool {
    is_key && is_visible && (registered_role || is_main_panel_style(style))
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
        // SAFETY: Caller verified `win` is a live `NSWindow*`.
        unsafe {
            apply_window_sharing_type(win, NS_WINDOW_SHARING_NONE);
        }
    }
}

/// Applies screen-capture protection (`NSWindowSharingNone` vs `NSWindowSharingReadOnly`) to
/// every live registered ClipboardX window (main panel, hover preview, tray/context popups,
/// pin stickers, freeze curtain) plus any active native standby capsule.
pub(crate) unsafe fn apply_capture_protection_to_all_windows(
    enabled: bool,
    sharing_type: usize,
) -> bool {
    global_window_chrome().set_desired_capture_protection(enabled);
    let _pool = AutoreleasePool::new();
    let roles = global_window_roles();
    roles.prune_pin_stickers(|h| {
        // SAFETY: Validates cached sticker `NSWindow*` against `[NSApp windows]`.
        unsafe { is_nswindow_live(h as *mut c_void) }
    });
    let mut targets: Vec<*mut c_void> = roles
        .all_registered_handles()
        .into_iter()
        .map(|h| h as *mut c_void)
        .collect();
    // SAFETY: Resolves fallback main window and active native standby capsule inside an active
    // autorelease pool before updating `sharingType` on every live `NSWindow*`.
    unsafe {
        if let Some(main_win) = resolve_role_window(WindowRole::Main)
            && !targets.contains(&main_win)
        {
            targets.insert(0, main_win);
        }
        let app = shared_application();
        if !app.is_null() {
            let main_win = msg_ptr0(app, sel(c"mainWindow"));
            if !main_win.is_null()
                && !roles.is_reserved_for_other_role(main_win as usize, WindowRole::Main)
                && !targets.contains(&main_win)
            {
                targets.push(main_win);
            }
        }
        if let Some(capsule) = super::capsule::active_native_capsule_panel()
            && !targets.contains(&capsule)
        {
            targets.push(capsule);
        }
        let mut any_applied = false;
        for win in targets {
            if is_nswindow_live(win) {
                apply_window_sharing_type(win, sharing_type);
                any_applied = true;
            }
        }
        any_applied
    }
}

/// Applies floating transparent chrome, multi-Space visibility, and screen-capture protection
/// idempotently across every live registered pin-sticker window.
pub(crate) unsafe fn configure_all_live_pin_stickers(visible_collection_behavior: usize) {
    let roles = global_window_roles();
    roles.prune_pin_stickers(|h| {
        // SAFETY: Validates cached sticker `NSWindow*` against `[NSApp windows]`.
        unsafe { is_nswindow_live(h as *mut c_void) }
    });
    // SAFETY: Iterates only validated live pin-sticker `NSWindow*` handles on the main thread.
    unsafe {
        for raw in roles.pin_stickers() {
            let win = raw as *mut c_void;
            if !is_nswindow_live(win) {
                continue;
            }
            apply_transparent_custom_shadow_chrome(win);
            msg_void1_isize(win, sel(c"setLevel:"), NS_FLOATING_WINDOW_LEVEL);
            msg_void1_usize(
                win,
                sel(c"setCollectionBehavior:"),
                visible_collection_behavior,
            );
            preserve_capture_protection_if_enabled(win);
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
    }
    // SAFETY: `win` is a newly registered live `NSWindow*`; immediately apply capture exclusion
    // whenever global screen-capture hiding is active.
    unsafe {
        preserve_capture_protection_if_enabled(win);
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
    let existing_stickers = if role == WindowRole::PinSticker {
        global_window_roles().pin_stickers()
    } else {
        Vec::new()
    };
    // SAFETY: Captures the currently key or most recently added visible unreserved `NSWindow`.
    // For multi-instance `PinSticker`, prefer a newly opened window not already registered in
    // `pin_stickers` so opening a second sticker never overwrites or misses registration when an
    // older sticker still holds key status.
    unsafe {
        let app = shared_application();
        let key = msg_ptr0(app, sel(c"keyWindow"));
        let key_is_new_sticker =
            role != WindowRole::PinSticker || !existing_stickers.contains(&(key as usize));
        if key_is_new_sticker && is_role_window_candidate(key, role) {
            register_role_window(role, key);
            return;
        }
        let windows = msg_ptr0(app, sel(c"windows"));
        let count = msg_usize0(windows, sel(c"count"));
        let obj_at = sel(c"objectAtIndex:");
        let is_visible = sel(c"isVisible");
        let mut fallback: *mut c_void = std::ptr::null_mut();
        for i in (0..count).rev() {
            let win = msg_ptr1_usize(windows, obj_at, i);
            if is_role_window_candidate(win, role) && msg_bool0(win, is_visible) {
                if role != WindowRole::PinSticker || !existing_stickers.contains(&(win as usize)) {
                    register_role_window(role, win);
                    return;
                }
                if fallback.is_null() {
                    fallback = win;
                }
            }
        }
        if !fallback.is_null() {
            register_role_window(role, fallback);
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
///
/// Always marshals onto the AppKit main thread when called from background paste/autofill workers.
pub(crate) fn relinquish_all_own_key_windows() {
    run_on_main_thread_sync(|| {
        // SAFETY: Guaranteed to execute on the macOS main thread inside an autorelease pool;
        // restores `becomesKeyOnlyIfNeeded = true` on the main panel, resigns any active
        // `keyWindow`, and deactivates `NSApp`.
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
    });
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
    if !super::objc::is_main_thread() {
        return None;
    }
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

fn play_sound_cue_on_main_thread(cue: SoundCue) {
    static COPY_NS_SOUND: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    static PASTE_NS_SOUND: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

    let _pool = AutoreleasePool::new();
    let slot = match cue {
        SoundCue::CopyCaptured => &COPY_NS_SOUND,
        SoundCue::PasteDispatched => &PASTE_NS_SOUND,
    };
    let sound_addr = *slot.get_or_init(|| {
        let wav = sound_cue_wav_bytes(cue);
        // SAFETY: Allocates and retains a process-lifetime `NSSound*` on the main thread from
        // valid in-memory RIFF/WAVE bytes wrapped in a temporary `NSData*`.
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
    // SAFETY: `sound` is a retained `NSSound*` initialized once on the main thread; stopping any
    // overlapping playback before `[sound play]` restarts the short cue cleanly.
    unsafe {
        if msg_bool0(sound, sel(c"isPlaying")) {
            msg_void0(sound, sel(c"stop"));
        }
        let _ = msg_bool0(sound, sel(c"play"));
    }
}

unsafe extern "C" fn play_sound_cue_trampoline(ctx: *mut c_void) {
    let cue = match ctx as usize {
        1 => SoundCue::CopyCaptured,
        _ => SoundCue::PasteDispatched,
    };
    play_sound_cue_on_main_thread(cue);
}

/// Plays a cached in-memory RIFF/WAVE cue via AppKit `NSSound`, marshalling onto the AppKit main
/// thread whenever called from background clipboard watcher or paste worker threads.
pub(crate) fn play_sound_cue_appkit(cue: SoundCue) {
    if !try_acquire_global_audio_cue_slot() {
        return;
    }
    if is_main_thread() {
        play_sound_cue_on_main_thread(cue);
    } else {
        let tag: usize = match cue {
            SoundCue::CopyCaptured => 1,
            SoundCue::PasteDispatched => 2,
        };
        dispatch_main_async(tag as *mut c_void, play_sound_cue_trampoline);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::{
        AtomicBool, NS_WINDOW_STYLE_MASK_NONACTIVATING_PANEL, is_main_panel_style,
        is_own_visible_panel_key_with_role, resolve_panel_key_focus,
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
        assert!(!is_own_visible_panel_key_with_role(
            true,
            false,
            NS_WINDOW_STYLE_MASK_NONACTIVATING_PANEL,
            true
        ));
        assert!(!is_own_visible_panel_key_with_role(true, true, 0, false));
        assert!(is_own_visible_panel_key_with_role(
            true,
            true,
            NS_WINDOW_STYLE_MASK_NONACTIVATING_PANEL,
            false
        ));
        // Registered role windows (e.g. HoverPreview or TrayMenu) count even without nonactivating style.
        assert!(is_own_visible_panel_key_with_role(true, true, 0, true));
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
