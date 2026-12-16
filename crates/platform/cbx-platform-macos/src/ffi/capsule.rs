//! Pure native zero-Metal macOS standby mini-capsule (`NSPanel` + `NSVisualEffectView` +
//! `CAGradientLayer` + `CALayer` + `NSImageView`) matching the ClipboardX liquid optical glass
//! aesthetic while consuming < 1 MiB incremental physical footprint with zero `IOAccelerator` pages.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use cbx_model::{
    CUSTOM_SHADOW_MARGIN_LOGICAL, PlatformError, cocoa_rect_to_top_left, sanitize_backing_scale,
};
use cbx_platform_shared::{
    BRAND_TRAY_ICON_PNG, NATIVE_CAPSULE_PULSE_DURATION_MS, NativeCapsuleController,
    NativeCapsuleEvent, NativeCapsuleStyle, compute_native_capsule_layout_pts,
    is_native_capsule_drag_past_threshold, resolve_native_capsule_palette,
    should_trigger_native_hover_expand,
};

use crate::ffi::appkit::{
    NS_WINDOW_SHARING_NONE, NS_WINDOW_SHARING_READ_ONLY, apply_window_sharing_type,
    ensure_accessory_activation_policy, flush_ca_transaction,
    preserve_capture_protection_if_enabled, set_window_becomes_key_only_if_needed,
    snapshot_display_space,
};
use crate::ffi::objc::{
    AutoreleasePool, CgPoint, CgRect, CgSize, class_addMethod, cls, msg_f64_0, msg_ptr0,
    msg_ptr1_ptr, msg_rect0, msg_void_set_frame, msg_void0, msg_void1_bool, msg_void1_isize,
    msg_void1_point, msg_void1_ptr, msg_void1_size, msg_void1_usize, objc_allocateClassPair,
    objc_registerClassPair, rust_to_nsstring, sel, slice_to_nsdata,
};

const NS_WINDOW_STYLE_MASK_BORDERLESS: usize = 0;
const NS_WINDOW_STYLE_MASK_NONACTIVATING_PANEL: usize = 1 << 7;
const NS_BACKING_STORE_BUFFERED: usize = 2;
const NS_FLOATING_WINDOW_LEVEL: isize = 3;
const NS_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES: usize = 1 << 0;
const NS_COLLECTION_BEHAVIOR_STATIONARY: usize = 1 << 4;
const NS_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY: usize = 1 << 8;
const NS_VISUAL_EFFECT_BLENDING_BEHIND_WINDOW: isize = 0;
const NS_VISUAL_EFFECT_MATERIAL_POPOVER: isize = 6;
const NS_VISUAL_EFFECT_STATE_ACTIVE: isize = 1;
const NS_TRACKING_MOUSE_ENTERED_AND_EXITED: usize = 0x01;
const NS_TRACKING_ACTIVE_ALWAYS: usize = 0x80;
const NS_TRACKING_IN_VISIBLE_RECT: usize = 0x200;

#[cfg_attr(
    target_vendor = "apple",
    link(name = "CoreGraphics", kind = "framework")
)]
unsafe extern "C" {
    fn CGColorCreateSRGB(r: f64, g: f64, b: f64, a: f64) -> *mut c_void;
    fn CGColorRelease(color: *mut c_void);
}

#[cfg_attr(target_vendor = "apple", link(name = "objc"))]
unsafe extern "C" {
    fn objc_msgSend();
}

#[derive(Default)]
struct SharedCapsuleState {
    active_panel_addr: usize,
    hovered: bool,
    hover_entered_at: Option<Instant>,
    hover_triggered: bool,
    mouse_down: bool,
    dragging: bool,
    drag_start_mouse_cocoa: CgPoint,
    drag_start_panel_origin: CgPoint,
    visual_dirty: bool,
    events: VecDeque<NativeCapsuleEvent>,
}

static SHARED: OnceLock<Mutex<SharedCapsuleState>> = OnceLock::new();
static VIEW_CLASS: OnceLock<usize> = OnceLock::new();

fn shared_state() -> &'static Mutex<SharedCapsuleState> {
    SHARED.get_or_init(|| Mutex::new(SharedCapsuleState::default()))
}

/// Returns the active native standby capsule `NSPanel*` when created and still alive.
pub(crate) fn active_native_capsule_panel() -> Option<*mut c_void> {
    let addr = shared_state().lock().ok()?.active_panel_addr;
    (addr != 0).then_some(addr as *mut c_void)
}

unsafe fn msg_init_panel(
    panel: *mut c_void,
    rect: CgRect,
    style: usize,
    backing: usize,
    defer: bool,
) -> *mut c_void {
    type FnType =
        unsafe extern "C" fn(*mut c_void, *mut c_void, CgRect, usize, usize, bool) -> *mut c_void;
    // SAFETY: Exact non-variadic signature for
    // `-[NSPanel initWithContentRect:styleMask:backing:defer:]`.
    let f: FnType = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller supplies allocated `NSPanel` and valid arguments.
    unsafe {
        f(
            panel,
            sel(c"initWithContentRect:styleMask:backing:defer:"),
            rect,
            style,
            backing,
            defer,
        )
    }
}

unsafe fn msg_init_with_frame(obj: *mut c_void, rect: CgRect) -> *mut c_void {
    type FnType = unsafe extern "C" fn(*mut c_void, *mut c_void, CgRect) -> *mut c_void;
    // SAFETY: Exact non-variadic signature for `-[NSView initWithFrame:]`.
    let f: FnType = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller supplies allocated `NSView` subclass and valid `CgRect`.
    unsafe { f(obj, sel(c"initWithFrame:"), rect) }
}

unsafe fn msg_void_set_rect(obj: *mut c_void, selector: *mut c_void, rect: CgRect) {
    type FnType = unsafe extern "C" fn(*mut c_void, *mut c_void, CgRect);
    // SAFETY: Exact non-variadic signature for `-(void)setFrame:(CGRect)` / `setBounds:`.
    let f: FnType = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` accepts a single `CgRect` argument.
    unsafe { f(obj, selector, rect) };
}

unsafe fn msg_void1_f64(obj: *mut c_void, selector: *mut c_void, val: f64) {
    type FnType = unsafe extern "C" fn(*mut c_void, *mut c_void, f64);
    // SAFETY: Exact non-variadic signature for `-(void)setFoo:(CGFloat)`.
    let f: FnType = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `selector` accept one `CGFloat`.
    unsafe { f(obj, selector, val) };
}

unsafe fn msg_void1_f32(obj: *mut c_void, selector: *mut c_void, val: f32) {
    type FnType = unsafe extern "C" fn(*mut c_void, *mut c_void, f32);
    // SAFETY: Exact non-variadic signature for `-(void)setShadowOpacity:(float)` / `setOpacity:`.
    let f: FnType = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller guarantees `obj` and `selector` accept one `f32`.
    unsafe { f(obj, selector, val) };
}

unsafe fn msg_init_tracking_area(
    obj: *mut c_void,
    rect: CgRect,
    options: usize,
    owner: *mut c_void,
    user_info: *mut c_void,
) -> *mut c_void {
    type FnType = unsafe extern "C" fn(
        *mut c_void,
        *mut c_void,
        CgRect,
        usize,
        *mut c_void,
        *mut c_void,
    ) -> *mut c_void;
    // SAFETY: Exact non-variadic signature for
    // `-[NSTrackingArea initWithRect:options:owner:userInfo:]`.
    let f: FnType = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller supplies allocated `NSTrackingArea` and valid owner.
    unsafe {
        f(
            obj,
            sel(c"initWithRect:options:owner:userInfo:"),
            rect,
            options,
            owner,
            user_info,
        )
    }
}

unsafe fn msg_nsarray_with_two(a: *mut c_void, b: *mut c_void) -> *mut c_void {
    type FnType =
        unsafe extern "C" fn(*mut c_void, *mut c_void, *const *mut c_void, usize) -> *mut c_void;
    // SAFETY: Exact non-variadic signature for `+[NSArray arrayWithObjects:count:]`.
    let f: FnType = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    let items = [a, b];
    // SAFETY: `items` contains two non-null object pointers matching `count = 2`.
    unsafe {
        f(
            cls(c"NSArray"),
            sel(c"arrayWithObjects:count:"),
            items.as_ptr(),
            2,
        )
    }
}

unsafe fn msg_add_animation(layer: *mut c_void, anim: *mut c_void, key: *mut c_void) {
    type FnType = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void);
    // SAFETY: Exact non-variadic signature for `-[CALayer addAnimation:forKey:]`.
    let f: FnType = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: Caller supplies valid `CALayer`, `CAAnimation`, and key `NSString`.
    unsafe { f(layer, sel(c"addAnimation:forKey:"), anim, key) };
}

unsafe fn msg_mouse_location() -> CgPoint {
    type FnType = unsafe extern "C" fn(*mut c_void, *mut c_void) -> CgPoint;
    // SAFETY: Exact non-variadic signature for `+[NSEvent mouseLocation]`.
    let f: FnType = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    // SAFETY: `NSEvent` class supports `+mouseLocation` returning `NSPoint`.
    unsafe { f(cls(c"NSEvent"), sel(c"mouseLocation")) }
}

unsafe fn panel_visual_origin_phys(panel: *mut c_void) -> Option<(i32, i32)> {
    if panel.is_null() {
        return None;
    }
    // SAFETY: Queries `[panel frame]` on the live `NSPanel` on the main thread.
    let frame = unsafe { msg_rect0(panel, sel(c"frame")) };
    let margin = f64::from(CUSTOM_SHADOW_MARGIN_LOGICAL);
    let visual_x_pt = frame.origin.x + margin;
    let visual_y_cocoa = frame.origin.y + margin;
    let visual_w_pt = (frame.size.width - margin * 2.0).max(1.0);
    let visual_h_pt = (frame.size.height - margin * 2.0).max(1.0);
    let (primary_h, space) = snapshot_display_space();
    let top_left = cocoa_rect_to_top_left(
        primary_h,
        visual_x_pt,
        visual_y_cocoa,
        visual_w_pt,
        visual_h_pt,
    );
    space.point_pts_to_phys(f64::from(top_left.0), f64::from(top_left.1))
}

unsafe extern "C" fn capsule_accepts_first_mouse(
    _this: *mut c_void,
    _cmd: *mut c_void,
    _event: *mut c_void,
) -> bool {
    true
}

unsafe extern "C" fn capsule_mouse_entered(
    this: *mut c_void,
    _cmd: *mut c_void,
    _event: *mut c_void,
) {
    // SAFETY: Queries owning `NSWindow*` of the live `CbxNativeCapsuleView`.
    let panel = unsafe { msg_ptr0(this, sel(c"window")) } as usize;
    if let Ok(mut state) = shared_state().lock()
        && state.active_panel_addr == panel
        && panel != 0
    {
        state.hovered = true;
        state.hover_entered_at = Some(Instant::now());
        state.hover_triggered = false;
        state.visual_dirty = true;
    }
}

unsafe extern "C" fn capsule_mouse_exited(
    this: *mut c_void,
    _cmd: *mut c_void,
    _event: *mut c_void,
) {
    // SAFETY: Queries owning `NSWindow*` of the live `CbxNativeCapsuleView`.
    let panel = unsafe { msg_ptr0(this, sel(c"window")) } as usize;
    if let Ok(mut state) = shared_state().lock()
        && state.active_panel_addr == panel
        && panel != 0
    {
        state.hovered = false;
        state.hover_entered_at = None;
        state.hover_triggered = false;
        state.visual_dirty = true;
    }
}

unsafe extern "C" fn capsule_mouse_down(this: *mut c_void, _cmd: *mut c_void, _event: *mut c_void) {
    // SAFETY: Queries owning `NSPanel*`, its frame, and global mouse location on main thread.
    let panel = unsafe { msg_ptr0(this, sel(c"window")) };
    let panel_addr = panel as usize;
    if panel_addr == 0 {
        return;
    }
    // SAFETY: Reads current panel frame and global screen mouse coordinates.
    let (frame, mouse) = unsafe { (msg_rect0(panel, sel(c"frame")), msg_mouse_location()) };
    if let Ok(mut state) = shared_state().lock()
        && state.active_panel_addr == panel_addr
    {
        state.mouse_down = true;
        state.dragging = false;
        state.hover_entered_at = None;
        state.drag_start_mouse_cocoa = mouse;
        state.drag_start_panel_origin = frame.origin;
    }
}

unsafe extern "C" fn capsule_mouse_dragged(
    this: *mut c_void,
    _cmd: *mut c_void,
    _event: *mut c_void,
) {
    // SAFETY: Queries owning `NSPanel*` and global mouse location on main thread.
    let panel = unsafe { msg_ptr0(this, sel(c"window")) };
    let panel_addr = panel as usize;
    if panel_addr == 0 {
        return;
    }
    // SAFETY: Reads global mouse location on main thread.
    let mouse = unsafe { msg_mouse_location() };
    let next_origin = {
        let Ok(mut state) = shared_state().lock() else {
            return;
        };
        if state.active_panel_addr != panel_addr || !state.mouse_down {
            return;
        }
        let dx = mouse.x - state.drag_start_mouse_cocoa.x;
        let dy = mouse.y - state.drag_start_mouse_cocoa.y;
        if !state.dragging {
            if !is_native_capsule_drag_past_threshold(dx, dy) {
                return;
            }
            state.dragging = true;
            state.visual_dirty = true;
            state.events.push_back(NativeCapsuleEvent::DragStarted);
        }
        CgPoint {
            x: state.drag_start_panel_origin.x + dx,
            y: state.drag_start_panel_origin.y + dy,
        }
    };
    // SAFETY: Moves the live `NSPanel` smoothly to follow the dragged cursor without activating.
    unsafe { msg_void1_point(panel, sel(c"setFrameOrigin:"), next_origin) };
    // SAFETY: Queries visual origin of the live `NSPanel`.
    if let Some((vx, vy)) = unsafe { panel_visual_origin_phys(panel) }
        && let Ok(mut state) = shared_state().lock()
        && state.active_panel_addr == panel_addr
    {
        state.events.push_back(NativeCapsuleEvent::Dragged {
            visual_x: vx,
            visual_y: vy,
            finished: false,
        });
    }
}

unsafe extern "C" fn capsule_mouse_up(this: *mut c_void, _cmd: *mut c_void, _event: *mut c_void) {
    // SAFETY: Queries owning `NSPanel*` on main thread.
    let panel = unsafe { msg_ptr0(this, sel(c"window")) };
    let panel_addr = panel as usize;
    if panel_addr == 0 {
        return;
    }
    let was_dragging = {
        let Ok(mut state) = shared_state().lock() else {
            return;
        };
        if state.active_panel_addr != panel_addr {
            return;
        }
        let dragging = state.dragging;
        state.mouse_down = false;
        state.dragging = false;
        state.visual_dirty = true;
        if !dragging {
            state.events.push_back(NativeCapsuleEvent::ExpandRequested);
        }
        dragging
    };
    if was_dragging
        // SAFETY: Queries visual origin of the live `NSPanel`.
        && let Some((vx, vy)) = unsafe { panel_visual_origin_phys(panel) }
        && let Ok(mut state) = shared_state().lock()
        && state.active_panel_addr == panel_addr
    {
        state.events.push_back(NativeCapsuleEvent::Dragged {
            visual_x: vx,
            visual_y: vy,
            finished: true,
        });
    }
}

fn ensure_capsule_view_class() -> *mut c_void {
    *VIEW_CLASS.get_or_init(|| {
        // SAFETY: Registers a single Objective-C subclass `CbxNativeCapsuleView : NSView`
        // once per process before instantiating any native standby capsule panel.
        unsafe {
            let existing = cls(c"CbxNativeCapsuleView");
            if !existing.is_null() {
                return existing as usize;
            }
            let superclass = cls(c"NSView");
            let pair = objc_allocateClassPair(superclass, c"CbxNativeCapsuleView".as_ptr(), 0);
            if pair.is_null() {
                return superclass as usize;
            }
            let _ = class_addMethod(
                pair,
                sel(c"acceptsFirstMouse:"),
                capsule_accepts_first_mouse as *const c_void,
                c"B@:@".as_ptr(),
            );
            let _ = class_addMethod(
                pair,
                sel(c"mouseEntered:"),
                capsule_mouse_entered as *const c_void,
                c"v@:@".as_ptr(),
            );
            let _ = class_addMethod(
                pair,
                sel(c"mouseExited:"),
                capsule_mouse_exited as *const c_void,
                c"v@:@".as_ptr(),
            );
            let _ = class_addMethod(
                pair,
                sel(c"mouseDown:"),
                capsule_mouse_down as *const c_void,
                c"v@:@".as_ptr(),
            );
            let _ = class_addMethod(
                pair,
                sel(c"mouseDragged:"),
                capsule_mouse_dragged as *const c_void,
                c"v@:@".as_ptr(),
            );
            let _ = class_addMethod(
                pair,
                sel(c"mouseUp:"),
                capsule_mouse_up as *const c_void,
                c"v@:@".as_ptr(),
            );
            objc_registerClassPair(pair);
            pair as usize
        }
    }) as *mut c_void
}

struct MacosNativeCapsule {
    panel: *mut c_void,
    root_view: *mut c_void,
    shadow_host: *mut c_void,
    glass_view: *mut c_void,
    gradient_layer: *mut c_void,
    icon_view: *mut c_void,
    badge_layer: *mut c_void,
    badge_text_layer: *mut c_void,
    tracking_area: *mut c_void,
    style: NativeCapsuleStyle,
    pulse_until: Option<Instant>,
    last_hovered: bool,
    last_dragging: bool,
    last_pulsing: bool,
}

impl MacosNativeCapsule {
    fn new() -> Result<Self, PlatformError> {
        let _pool = AutoreleasePool::new();
        // SAFETY: Allocates and configures an offscreen zero-Metal `NSPanel` and `CALayer`
        // sub-hierarchy on the main thread.
        unsafe {
            ensure_accessory_activation_policy();
            let (panel_w, panel_h, inner_x, inner_y, inner_w, inner_h) =
                compute_native_capsule_layout_pts(38.0, 58.0);
            let init_rect = CgRect {
                origin: CgPoint { x: 100.0, y: 100.0 },
                size: CgSize {
                    width: panel_w,
                    height: panel_h,
                },
            };
            let panel_alloc = msg_ptr0(cls(c"NSPanel"), sel(c"alloc"));
            let panel = msg_init_panel(
                panel_alloc,
                init_rect,
                NS_WINDOW_STYLE_MASK_BORDERLESS | NS_WINDOW_STYLE_MASK_NONACTIVATING_PANEL,
                NS_BACKING_STORE_BUFFERED,
                false,
            );
            if panel.is_null() {
                return Err(PlatformError::Window(
                    "failed to create native macOS standby capsule NSPanel".to_owned(),
                ));
            }
            msg_void1_bool(panel, sel(c"setOpaque:"), false);
            let clear = msg_ptr0(cls(c"NSColor"), sel(c"clearColor"));
            msg_void1_ptr(panel, sel(c"setBackgroundColor:"), clear);
            msg_void1_bool(panel, sel(c"setHasShadow:"), false);
            msg_void1_isize(panel, sel(c"setLevel:"), NS_FLOATING_WINDOW_LEVEL);
            msg_void1_usize(
                panel,
                sel(c"setCollectionBehavior:"),
                NS_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES
                    | NS_COLLECTION_BEHAVIOR_STATIONARY
                    | NS_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY,
            );
            msg_void1_bool(panel, sel(c"setIgnoresMouseEvents:"), false);
            msg_void1_bool(panel, sel(c"setMovableByWindowBackground:"), false);
            msg_void1_bool(panel, sel(c"setReleasedWhenClosed:"), false);
            msg_void1_bool(panel, sel(c"setHidesOnDeactivate:"), false);
            set_window_becomes_key_only_if_needed(panel, true);
            preserve_capture_protection_if_enabled(panel);

            let root_bounds = CgRect {
                origin: CgPoint { x: 0.0, y: 0.0 },
                size: CgSize {
                    width: panel_w,
                    height: panel_h,
                },
            };
            let view_cls = ensure_capsule_view_class();
            let root_view = msg_init_with_frame(msg_ptr0(view_cls, sel(c"alloc")), root_bounds);
            msg_void1_bool(root_view, sel(c"setWantsLayer:"), true);

            let inner_rect = CgRect {
                origin: CgPoint {
                    x: inner_x,
                    y: inner_y,
                },
                size: CgSize {
                    width: inner_w,
                    height: inner_h,
                },
            };

            let shadow_host =
                msg_init_with_frame(msg_ptr0(cls(c"NSView"), sel(c"alloc")), inner_rect);
            msg_void1_bool(shadow_host, sel(c"setWantsLayer:"), true);
            let shadow_layer = msg_ptr0(shadow_host, sel(c"layer"));
            if !shadow_layer.is_null() {
                msg_void1_bool(shadow_layer, sel(c"setMasksToBounds:"), false);
                msg_void1_f32(shadow_layer, sel(c"setShadowOpacity:"), 1.0);
            }

            let glass_view = msg_init_with_frame(
                msg_ptr0(cls(c"NSVisualEffectView"), sel(c"alloc")),
                inner_rect,
            );
            msg_void1_isize(
                glass_view,
                sel(c"setBlendingMode:"),
                NS_VISUAL_EFFECT_BLENDING_BEHIND_WINDOW,
            );
            msg_void1_isize(
                glass_view,
                sel(c"setMaterial:"),
                NS_VISUAL_EFFECT_MATERIAL_POPOVER,
            );
            msg_void1_isize(glass_view, sel(c"setState:"), NS_VISUAL_EFFECT_STATE_ACTIVE);
            msg_void1_bool(glass_view, sel(c"setWantsLayer:"), true);
            let glass_layer = msg_ptr0(glass_view, sel(c"layer"));
            let gradient_layer = msg_ptr0(cls(c"CAGradientLayer"), sel(c"layer"));
            if !gradient_layer.is_null() && !glass_layer.is_null() {
                msg_void1_point(
                    gradient_layer,
                    sel(c"setStartPoint:"),
                    CgPoint { x: 0.0, y: 1.0 },
                );
                msg_void1_point(
                    gradient_layer,
                    sel(c"setEndPoint:"),
                    CgPoint { x: 1.0, y: 0.0 },
                );
                msg_void1_ptr(glass_layer, sel(c"addSublayer:"), gradient_layer);
            }

            let icon_rect = CgRect {
                origin: CgPoint {
                    x: (inner_w - 20.0) * 0.5,
                    y: (inner_h - 20.0) * 0.5,
                },
                size: CgSize {
                    width: 20.0,
                    height: 20.0,
                },
            };
            let icon_view =
                msg_init_with_frame(msg_ptr0(cls(c"NSImageView"), sel(c"alloc")), icon_rect);
            msg_void1_usize(icon_view, sel(c"setImageScaling:"), 3);
            if let Some(png_data) = slice_to_nsdata(BRAND_TRAY_ICON_PNG) {
                let img_alloc = msg_ptr0(cls(c"NSImage"), sel(c"alloc"));
                let ns_img = msg_ptr1_ptr(img_alloc, sel(c"initWithData:"), png_data);
                if !ns_img.is_null() {
                    msg_void1_size(
                        ns_img,
                        sel(c"setSize:"),
                        CgSize {
                            width: 20.0,
                            height: 20.0,
                        },
                    );
                    msg_void1_ptr(icon_view, sel(c"setImage:"), ns_img);
                    msg_void0(ns_img, sel(c"release"));
                }
            }
            msg_void1_ptr(glass_view, sel(c"addSubview:"), icon_view);

            let badge_layer = msg_ptr0(cls(c"CALayer"), sel(c"layer"));
            let badge_text_layer = msg_ptr0(cls(c"CATextLayer"), sel(c"layer"));
            if !badge_layer.is_null() && !badge_text_layer.is_null() && !glass_layer.is_null() {
                let blue = CGColorCreateSRGB(0.231, 0.510, 0.965, 0.96);
                msg_void1_ptr(badge_layer, sel(c"setBackgroundColor:"), blue);
                CGColorRelease(blue);
                msg_void1_f64(badge_layer, sel(c"setCornerRadius:"), 7.0);
                msg_void1_bool(badge_layer, sel(c"setHidden:"), true);

                let white = CGColorCreateSRGB(1.0, 1.0, 1.0, 1.0);
                msg_void1_ptr(badge_text_layer, sel(c"setForegroundColor:"), white);
                CGColorRelease(white);
                msg_void1_f64(badge_text_layer, sel(c"setFontSize:"), 9.0);
                let init_scale =
                    sanitize_backing_scale(msg_f64_0(panel, sel(c"backingScaleFactor")));
                msg_void1_f64(badge_text_layer, sel(c"setContentsScale:"), init_scale);
                if let Some(center) = rust_to_nsstring("center") {
                    msg_void1_ptr(badge_text_layer, sel(c"setAlignmentMode:"), center);
                }
                msg_void1_ptr(badge_layer, sel(c"addSublayer:"), badge_text_layer);
                msg_void1_ptr(glass_layer, sel(c"addSublayer:"), badge_layer);
            }

            msg_void1_ptr(root_view, sel(c"addSubview:"), shadow_host);
            msg_void1_ptr(root_view, sel(c"addSubview:"), glass_view);
            msg_void1_ptr(panel, sel(c"setContentView:"), root_view);

            // Attach the tracking area to the inner visual pill (`glass_view`) with `root_view` as
            // owner so hovering over the transparent outer shadow margin never triggers expansion.
            let glass_local_bounds = CgRect {
                origin: CgPoint { x: 0.0, y: 0.0 },
                size: CgSize {
                    width: inner_w,
                    height: inner_h,
                },
            };
            let tracking_area = msg_init_tracking_area(
                msg_ptr0(cls(c"NSTrackingArea"), sel(c"alloc")),
                glass_local_bounds,
                NS_TRACKING_MOUSE_ENTERED_AND_EXITED
                    | NS_TRACKING_ACTIVE_ALWAYS
                    | NS_TRACKING_IN_VISIBLE_RECT,
                root_view,
                null_mut(),
            );
            if !tracking_area.is_null() {
                msg_void1_ptr(glass_view, sel(c"addTrackingArea:"), tracking_area);
            }

            if let Ok(mut shared) = shared_state().lock() {
                *shared = SharedCapsuleState {
                    active_panel_addr: panel as usize,
                    ..SharedCapsuleState::default()
                };
            }

            let mut capsule = Self {
                panel,
                root_view,
                shadow_host,
                glass_view,
                gradient_layer,
                icon_view,
                badge_layer,
                badge_text_layer,
                tracking_area,
                style: NativeCapsuleStyle::default(),
                pulse_until: None,
                last_hovered: false,
                last_dragging: false,
                last_pulsing: false,
            };
            capsule.apply_visual_appearance(false, false, false);
            Ok(capsule)
        }
    }

    fn apply_visual_appearance(&mut self, hovered: bool, dragging: bool, pulsing: bool) {
        let _pool = AutoreleasePool::new();
        let palette =
            resolve_native_capsule_palette(self.style.is_dark, hovered, dragging, pulsing);
        // SAFETY: Updates subview frames and CoreAnimation layer styling on the main thread.
        unsafe {
            let frame = msg_rect0(self.panel, sel(c"frame"));
            let margin = f64::from(CUSTOM_SHADOW_MARGIN_LOGICAL);
            let inner_w = (frame.size.width - margin * 2.0).max(24.0);
            let inner_h = (frame.size.height - margin * 2.0).max(24.0);
            let radius = inner_w.min(inner_h) * 0.5;
            let inner_rect = CgRect {
                origin: CgPoint {
                    x: margin,
                    y: margin,
                },
                size: CgSize {
                    width: inner_w,
                    height: inner_h,
                },
            };
            let local_bounds = CgRect {
                origin: CgPoint { x: 0.0, y: 0.0 },
                size: CgSize {
                    width: inner_w,
                    height: inner_h,
                },
            };

            msg_void_set_rect(self.shadow_host, sel(c"setFrame:"), inner_rect);
            msg_void_set_rect(self.glass_view, sel(c"setFrame:"), inner_rect);

            let shadow_layer = msg_ptr0(self.shadow_host, sel(c"layer"));
            if !shadow_layer.is_null() {
                let bg = CGColorCreateSRGB(
                    palette.gradient_top_left[0],
                    palette.gradient_top_left[1],
                    palette.gradient_top_left[2],
                    0.08,
                );
                let sc = CGColorCreateSRGB(
                    palette.shadow_rgba[0],
                    palette.shadow_rgba[1],
                    palette.shadow_rgba[2],
                    palette.shadow_rgba[3],
                );
                msg_void1_ptr(shadow_layer, sel(c"setBackgroundColor:"), bg);
                msg_void1_f64(shadow_layer, sel(c"setCornerRadius:"), radius);
                msg_void1_ptr(shadow_layer, sel(c"setShadowColor:"), sc);
                msg_void1_f64(
                    shadow_layer,
                    sel(c"setShadowRadius:"),
                    palette.shadow_radius,
                );
                msg_void1_size(
                    shadow_layer,
                    sel(c"setShadowOffset:"),
                    CgSize {
                        width: 0.0,
                        height: palette.shadow_offset_y,
                    },
                );
                CGColorRelease(bg);
                CGColorRelease(sc);
            }

            let glass_layer = msg_ptr0(self.glass_view, sel(c"layer"));
            if !glass_layer.is_null() {
                msg_void1_f64(glass_layer, sel(c"setCornerRadius:"), radius);
                msg_void1_bool(glass_layer, sel(c"setMasksToBounds:"), true);
                msg_void1_f64(glass_layer, sel(c"setBorderWidth:"), 1.0);
                let border = CGColorCreateSRGB(
                    palette.border_rgba[0],
                    palette.border_rgba[1],
                    palette.border_rgba[2],
                    palette.border_rgba[3],
                );
                msg_void1_ptr(glass_layer, sel(c"setBorderColor:"), border);
                CGColorRelease(border);
            }

            if !self.gradient_layer.is_null() {
                msg_void_set_rect(self.gradient_layer, sel(c"setFrame:"), local_bounds);
                let tl = CGColorCreateSRGB(
                    palette.gradient_top_left[0],
                    palette.gradient_top_left[1],
                    palette.gradient_top_left[2],
                    palette.gradient_top_left[3],
                );
                let br = CGColorCreateSRGB(
                    palette.gradient_bottom_right[0],
                    palette.gradient_bottom_right[1],
                    palette.gradient_bottom_right[2],
                    palette.gradient_bottom_right[3],
                );
                let colors = msg_nsarray_with_two(tl, br);
                msg_void1_ptr(self.gradient_layer, sel(c"setColors:"), colors);
                CGColorRelease(tl);
                CGColorRelease(br);
            }

            let icon_sz = (inner_w.min(inner_h) * 0.54).clamp(16.0, 26.0);
            let icon_rect = CgRect {
                origin: CgPoint {
                    x: (inner_w - icon_sz) * 0.5,
                    y: (inner_h - icon_sz) * 0.5,
                },
                size: CgSize {
                    width: icon_sz,
                    height: icon_sz,
                },
            };
            msg_void_set_rect(self.icon_view, sel(c"setFrame:"), icon_rect);
            msg_void1_f64(
                self.icon_view,
                sel(c"setAlphaValue:"),
                if self.style.paused { 0.42 } else { 0.96 },
            );

            if !self.badge_layer.is_null() && !self.badge_text_layer.is_null() {
                let backing_scale =
                    sanitize_backing_scale(msg_f64_0(self.panel, sel(c"backingScaleFactor")));
                msg_void1_f64(
                    self.badge_text_layer,
                    sel(c"setContentsScale:"),
                    backing_scale,
                );
                let show_badge = self.style.queue_remaining > 0;
                msg_void1_bool(self.badge_layer, sel(c"setHidden:"), !show_badge);
                if show_badge {
                    let badge_rect = CgRect {
                        origin: CgPoint {
                            x: (inner_w - 15.0).max(2.0),
                            y: 3.0,
                        },
                        size: CgSize {
                            width: 14.0,
                            height: 14.0,
                        },
                    };
                    msg_void_set_rect(self.badge_layer, sel(c"setFrame:"), badge_rect);
                    msg_void_set_rect(
                        self.badge_text_layer,
                        sel(c"setFrame:"),
                        CgRect {
                            origin: CgPoint { x: 0.0, y: 1.0 },
                            size: CgSize {
                                width: 14.0,
                                height: 12.0,
                            },
                        },
                    );
                    let label = if self.style.queue_remaining > 99 {
                        "99".to_owned()
                    } else {
                        self.style.queue_remaining.to_string()
                    };
                    if let Some(ns_label) = rust_to_nsstring(&label) {
                        msg_void1_ptr(self.badge_text_layer, sel(c"setString:"), ns_label);
                    }
                }
            }
            flush_ca_transaction();
        }
        self.last_hovered = hovered;
        self.last_dragging = dragging;
        self.last_pulsing = pulsing;
    }

    fn trigger_scale_bounce(&self, peak_scale: f64, duration_secs: f64) {
        let _pool = AutoreleasePool::new();
        // SAFETY: Adds a short `CABasicAnimation` on `transform.scale` of the live glass layer.
        unsafe {
            let glass_layer = msg_ptr0(self.glass_view, sel(c"layer"));
            if glass_layer.is_null() {
                return;
            }
            let Some(key_path) = rust_to_nsstring("transform.scale") else {
                return;
            };
            let anim = msg_ptr1_ptr(
                cls(c"CABasicAnimation"),
                sel(c"animationWithKeyPath:"),
                key_path,
            );
            if anim.is_null() {
                return;
            }
            let num_cls = cls(c"NSNumber");
            let num_sel = sel(c"numberWithDouble:");
            type NumFn = unsafe extern "C" fn(*mut c_void, *mut c_void, f64) -> *mut c_void;
            let make_num: NumFn = std::mem::transmute(objc_msgSend as *const c_void);
            let from_val = make_num(num_cls, num_sel, 1.0);
            let to_val = make_num(num_cls, num_sel, peak_scale);
            msg_void1_ptr(anim, sel(c"setFromValue:"), from_val);
            msg_void1_ptr(anim, sel(c"setToValue:"), to_val);
            msg_void1_f64(anim, sel(c"setDuration:"), duration_secs);
            msg_void1_bool(anim, sel(c"setAutoreverses:"), true);
            if let Some(anim_key) = rust_to_nsstring("cbxCapsulePulse") {
                msg_add_animation(glass_layer, anim, anim_key);
            }
        }
    }
}

impl NativeCapsuleController for MacosNativeCapsule {
    fn sync(&mut self, style: &NativeCapsuleStyle) {
        let prev_visible = self.style.visible;
        let prev_hide_capture = self.style.hide_from_screen_capture;
        let geom_changed = self.style.visual_x != style.visual_x
            || self.style.visual_y != style.visual_y
            || self.style.visual_w != style.visual_w
            || self.style.visual_h != style.visual_h;
        let style_changed = self.style != *style;
        self.style = style.clone();

        let _pool = AutoreleasePool::new();
        // SAFETY: Updates `NSPanel` frame and visibility on the main thread using `CocoaMultiDisplaySpace`.
        unsafe {
            if geom_changed || (style.visible && !prev_visible) {
                let (primary_h, space) = snapshot_display_space();
                let scale = space.scale_for_point_phys(style.visual_x, style.visual_y);
                let margin_phys = (f64::from(CUSTOM_SHADOW_MARGIN_LOGICAL) * scale).round() as i32;
                let total_w = style.visual_w.max(24) + margin_phys * 2;
                let total_h = style.visual_h.max(24) + margin_phys * 2;
                if let Some((cx, cy, cw, ch)) = space.rect_phys_to_cocoa_frame(
                    primary_h,
                    style.visual_x - margin_phys,
                    style.visual_y - margin_phys,
                    total_w,
                    total_h,
                ) {
                    msg_void_set_frame(
                        self.panel,
                        CgRect {
                            origin: CgPoint { x: cx, y: cy },
                            size: CgSize {
                                width: cw,
                                height: ch,
                            },
                        },
                        true,
                        false,
                    );
                }
            }

            if style.hide_from_screen_capture != prev_hide_capture
                || (style.visible && !prev_visible)
            {
                let sharing = if style.hide_from_screen_capture {
                    NS_WINDOW_SHARING_NONE
                } else {
                    NS_WINDOW_SHARING_READ_ONLY
                };
                apply_window_sharing_type(self.panel, sharing);
            }
            if style.visible && !prev_visible {
                ensure_accessory_activation_policy();
                msg_void0(self.panel, sel(c"orderFrontRegardless"));
            } else if !style.visible && prev_visible {
                msg_void1_ptr(self.panel, sel(c"orderOut:"), null_mut());
                if let Ok(mut shared) = shared_state().lock()
                    && shared.active_panel_addr == self.panel as usize
                {
                    shared.hovered = false;
                    shared.hover_entered_at = None;
                    shared.hover_triggered = false;
                    shared.mouse_down = false;
                    shared.dragging = false;
                }
            }
        }

        if style_changed || geom_changed {
            let (hovered, dragging) = shared_state()
                .lock()
                .ok()
                .filter(|s| s.active_panel_addr == self.panel as usize)
                .map(|s| (s.hovered, s.dragging))
                .unwrap_or((false, false));
            let pulsing = self.pulse_until.is_some_and(|t| Instant::now() < t);
            self.apply_visual_appearance(hovered, dragging, pulsing);
        }
    }

    fn trigger_capture_pulse(&mut self) {
        if !self.style.visible {
            return;
        }
        self.pulse_until =
            Some(Instant::now() + Duration::from_millis(NATIVE_CAPSULE_PULSE_DURATION_MS));
        self.apply_visual_appearance(self.last_hovered, self.last_dragging, true);
        self.trigger_scale_bounce(1.07, 0.16);
    }

    fn poll_event(&mut self) -> Option<NativeCapsuleEvent> {
        let now = Instant::now();
        let pulsing = self.pulse_until.is_some_and(|t| now < t);
        if !pulsing {
            self.pulse_until = None;
        }

        let (ev, hovered, dragging, visual_dirty) = {
            let Ok(mut shared) = shared_state().lock() else {
                return None;
            };
            if shared.active_panel_addr != self.panel as usize {
                return None;
            }
            if self.style.visible
                && let Some(entered) = shared.hover_entered_at
            {
                let elapsed_ms = now.saturating_duration_since(entered).as_millis() as u64;
                if should_trigger_native_hover_expand(
                    self.style.expand_on_hover,
                    shared.hovered,
                    shared.dragging,
                    shared.hover_triggered,
                    elapsed_ms,
                    self.style.hover_open_delay_ms,
                ) {
                    shared.hover_triggered = true;
                    shared.events.push_back(NativeCapsuleEvent::ExpandRequested);
                }
            }
            let dirty = shared.visual_dirty;
            shared.visual_dirty = false;
            (
                shared.events.pop_front(),
                shared.hovered,
                shared.dragging,
                dirty,
            )
        };

        if visual_dirty
            || hovered != self.last_hovered
            || dragging != self.last_dragging
            || pulsing != self.last_pulsing
        {
            let newly_hovered = hovered && !self.last_hovered;
            self.apply_visual_appearance(hovered, dragging, pulsing);
            if newly_hovered && !dragging {
                self.trigger_scale_bounce(1.06, 0.12);
            }
        }

        ev
    }
}

impl Drop for MacosNativeCapsule {
    fn drop(&mut self) {
        if let Ok(mut shared) = shared_state().lock()
            && shared.active_panel_addr == self.panel as usize
        {
            shared.active_panel_addr = 0;
            shared.events.clear();
        }
        let _pool = AutoreleasePool::new();
        // SAFETY: Orders out, closes, and releases owned Objective-C objects once on drop.
        unsafe {
            if !self.glass_view.is_null() && !self.tracking_area.is_null() {
                msg_void1_ptr(
                    self.glass_view,
                    sel(c"removeTrackingArea:"),
                    self.tracking_area,
                );
                msg_void0(self.tracking_area, sel(c"release"));
            }
            if !self.panel.is_null() {
                msg_void1_ptr(self.panel, sel(c"orderOut:"), null_mut());
                msg_void0(self.panel, sel(c"close"));
                msg_void0(self.panel, sel(c"release"));
            }
            if !self.icon_view.is_null() {
                msg_void0(self.icon_view, sel(c"release"));
            }
            if !self.glass_view.is_null() {
                msg_void0(self.glass_view, sel(c"release"));
            }
            if !self.shadow_host.is_null() {
                msg_void0(self.shadow_host, sel(c"release"));
            }
            if !self.root_view.is_null() {
                msg_void0(self.root_view, sel(c"release"));
            }
        }
    }
}

/// Creates the resident zero-Metal macOS standby mini-capsule controller on the main thread.
pub(crate) fn create_macos_native_capsule()
-> Result<Option<Box<dyn NativeCapsuleController>>, PlatformError> {
    Ok(Some(Box::new(MacosNativeCapsule::new()?)))
}
