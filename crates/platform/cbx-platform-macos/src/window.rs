//! macOS AppKit `NSWindow` framing, menu-bar Accessory activation policy, multi-Space floating
//! z-order, screen-capture exclusion, pin-sticker chrome, and multi-monitor visual bounds clamping.

use cbx_model::WindowResizeEdge;
#[cfg(not(target_os = "macos"))]
use cbx_model::{ScreenPoint, ScreenRect};
#[cfg(any(not(target_os = "macos"), test))]
use cbx_platform_shared::WindowFrameBackend;

/// `NSWindowCollectionBehaviorCanJoinAllSpaces` (`1 << 0`).
pub const NS_WINDOW_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES: usize = 1 << 0;
/// `NSWindowCollectionBehaviorMoveToActiveSpace` (`1 << 1`).
pub const NS_WINDOW_COLLECTION_BEHAVIOR_MOVE_TO_ACTIVE_SPACE: usize = 1 << 1;
/// `NSWindowCollectionBehaviorStationary` (`1 << 4`).
pub const NS_WINDOW_COLLECTION_BEHAVIOR_STATIONARY: usize = 1 << 4;
/// `NSWindowCollectionBehaviorFullScreenAuxiliary` (`1 << 8`).
pub const NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY: usize = 1 << 8;

/// `NSWindowSharingNone` (`0`): excludes window content from screen capture and screen sharing.
pub const NS_WINDOW_SHARING_NONE: usize = 0;
/// `NSWindowSharingReadOnly` (`1`): default macOS window sharing mode.
pub const NS_WINDOW_SHARING_READ_ONLY: usize = 1;

/// Collection behavior applied when hiding the main panel so subsequent invocations relocate
/// cleanly onto the active display Space instead of remaining pinned to an inactive Space.
pub const MAIN_WINDOW_HIDDEN_COLLECTION_BEHAVIOR: usize = NS_WINDOW_COLLECTION_BEHAVIOR_STATIONARY
    | NS_WINDOW_COLLECTION_BEHAVIOR_MOVE_TO_ACTIVE_SPACE
    | NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY;

/// Collection behavior applied when showing or foregrounding the main panel so it floats above
/// full-screen apps and secondary monitors across Spaces.
pub const MAIN_WINDOW_VISIBLE_COLLECTION_BEHAVIOR: usize = NS_WINDOW_COLLECTION_BEHAVIOR_STATIONARY
    | NS_WINDOW_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES
    | NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY;

/// Returns the AppKit `NSWindowCollectionBehavior` bitmask for the main panel's visibility state.
pub const fn main_window_collection_behavior(visible: bool) -> usize {
    if visible {
        MAIN_WINDOW_VISIBLE_COLLECTION_BEHAVIOR
    } else {
        MAIN_WINDOW_HIDDEN_COLLECTION_BEHAVIOR
    }
}

/// Maps ClipboardX capture-protection state to AppKit `NSWindowSharingType`.
pub const fn sharing_type_for_capture_protection(enabled: bool) -> usize {
    if enabled {
        NS_WINDOW_SHARING_NONE
    } else {
        NS_WINDOW_SHARING_READ_ONLY
    }
}

/// Converts a physical corner radius in pixels into AppKit logical points using `backing_scale`.
pub fn logical_corner_radius(phys_radius: i32, backing_scale: f64) -> f64 {
    let scale = if backing_scale.is_finite() && (0.5..=8.0).contains(&backing_scale) {
        backing_scale
    } else {
        1.0
    };
    (f64::from(phys_radius.max(0)) / scale).max(0.0)
}

/// Computes the AppKit `contentMinSize` `(outer_min_w_pt, outer_min_h_pt)` in logical points by
/// combining the stage's minimum visual dimensions with both sides of the custom shadow margin.
pub fn content_min_size_points(
    min_logical_w: f32,
    min_logical_h: f32,
    shadow_margin_pt: f32,
) -> (f64, f64) {
    let w = if min_logical_w.is_finite() {
        f64::from(min_logical_w.max(24.0))
    } else {
        38.0
    };
    let h = if min_logical_h.is_finite() {
        f64::from(min_logical_h.max(24.0))
    } else {
        38.0
    };
    let pad = if shadow_margin_pt.is_finite() {
        f64::from(shadow_margin_pt.max(0.0)) * 2.0
    } else {
        0.0
    };
    ((w + pad).max(24.0), (h + pad).max(24.0))
}

/// Computes the interactive outer maximum size `(outer_max_w_pt, outer_max_h_pt)` in AppKit logical
/// points by expanding the stage's maximum visual dimensions by both sides of the shadow margin.
pub fn content_max_size_points(
    max_logical_w: f32,
    max_logical_h: f32,
    shadow_margin_pt: f32,
) -> (f64, f64) {
    let w = if max_logical_w.is_finite() {
        f64::from(max_logical_w.clamp(24.0, 8192.0))
    } else {
        1280.0
    };
    let h = if max_logical_h.is_finite() {
        f64::from(max_logical_h.clamp(24.0, 8192.0))
    } else {
        1400.0
    };
    let pad = if shadow_margin_pt.is_finite() {
        f64::from(shadow_margin_pt.max(0.0)) * 2.0
    } else {
        0.0
    };
    ((w + pad).max(24.0), (h + pad).max(24.0))
}

/// AppKit Cocoa-space window frame in logical points (origin at bottom-left, +Y upward).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CocoaFrameRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

fn sanitize_bound_pt(val: f64, fallback: f64) -> f64 {
    if val.is_finite() && val >= 24.0 {
        val
    } else {
        fallback.max(24.0)
    }
}

/// Computes the next Cocoa window frame for an interactive borderless 8-edge resize drag.
///
/// Cocoa screen coordinates place `+X` right and `+Y` upward, so `frame.y` is the bottom edge
/// and `frame.y + frame.height` is the top edge. The edge opposite the dragged handle stays
/// strictly pinned while the dragged dimension clamps to `[min_outer, max_outer]`.
pub fn compute_cocoa_resize_frame(
    start: CocoaFrameRect,
    start_mouse: (f64, f64),
    current_mouse: (f64, f64),
    edge: WindowResizeEdge,
    min_outer: (f64, f64),
    max_outer: (f64, f64),
) -> CocoaFrameRect {
    if !start.x.is_finite()
        || !start.y.is_finite()
        || !start.width.is_finite()
        || !start.height.is_finite()
        || !start_mouse.0.is_finite()
        || !start_mouse.1.is_finite()
        || !current_mouse.0.is_finite()
        || !current_mouse.1.is_finite()
    {
        return start;
    }

    let min_w = sanitize_bound_pt(min_outer.0, 24.0);
    let min_h = sanitize_bound_pt(min_outer.1, 24.0);
    let max_w = sanitize_bound_pt(max_outer.0, min_w).max(min_w);
    let max_h = sanitize_bound_pt(max_outer.1, min_h).max(min_h);

    let dx = current_mouse.0 - start_mouse.0;
    let dy = current_mouse.1 - start_mouse.1;

    let anchor_left = start.x;
    let anchor_right = start.x + start.width;
    let anchor_bottom = start.y;
    let anchor_top = start.y + start.height;

    let (new_x, new_w) = match edge {
        WindowResizeEdge::Right | WindowResizeEdge::TopRight | WindowResizeEdge::BottomRight
            if dx.abs() > f64::EPSILON =>
        {
            let w = (start.width + dx).clamp(min_w, max_w);
            (anchor_left, w)
        }
        WindowResizeEdge::Left | WindowResizeEdge::TopLeft | WindowResizeEdge::BottomLeft
            if dx.abs() > f64::EPSILON =>
        {
            let w = (start.width - dx).clamp(min_w, max_w);
            (anchor_right - w, w)
        }
        _ => (start.x, start.width),
    };

    let (new_y, new_h) = match edge {
        // Cocoa +Y points upward: dragging the top edge up (+dy) grows height with bottom pinned.
        WindowResizeEdge::Top | WindowResizeEdge::TopLeft | WindowResizeEdge::TopRight
            if dy.abs() > f64::EPSILON =>
        {
            let h = (start.height + dy).clamp(min_h, max_h);
            (anchor_bottom, h)
        }
        // Dragging the bottom edge down (-dy) grows height with top pinned at `anchor_top`.
        WindowResizeEdge::Bottom | WindowResizeEdge::BottomLeft | WindowResizeEdge::BottomRight
            if dy.abs() > f64::EPSILON =>
        {
            let h = (start.height - dy).clamp(min_h, max_h);
            (anchor_top - h, h)
        }
        _ => (start.y, start.height),
    };

    CocoaFrameRect {
        x: new_x,
        y: new_y,
        width: new_w,
        height: new_h,
    }
}

/// Returns `true` when two Cocoa frames differ by at least `0.25pt` on any edge.
pub fn cocoa_frames_differ(a: CocoaFrameRect, b: CocoaFrameRect) -> bool {
    (a.x - b.x).abs() >= 0.25
        || (a.y - b.y).abs() >= 0.25
        || (a.width - b.width).abs() >= 0.25
        || (a.height - b.height).abs() >= 0.25
}

/// Encodes [`WindowResizeEdge`] into a non-zero integer token for pointer-sized FFI dispatch.
pub const fn encode_resize_edge(edge: WindowResizeEdge) -> usize {
    match edge {
        WindowResizeEdge::Top => 1,
        WindowResizeEdge::TopRight => 2,
        WindowResizeEdge::Right => 3,
        WindowResizeEdge::BottomRight => 4,
        WindowResizeEdge::Bottom => 5,
        WindowResizeEdge::BottomLeft => 6,
        WindowResizeEdge::Left => 7,
        WindowResizeEdge::TopLeft => 8,
    }
}

/// Decodes a non-zero integer token produced by [`encode_resize_edge`] back into [`WindowResizeEdge`].
pub const fn decode_resize_edge(raw: usize) -> Option<WindowResizeEdge> {
    match raw {
        1 => Some(WindowResizeEdge::Top),
        2 => Some(WindowResizeEdge::TopRight),
        3 => Some(WindowResizeEdge::Right),
        4 => Some(WindowResizeEdge::BottomRight),
        5 => Some(WindowResizeEdge::Bottom),
        6 => Some(WindowResizeEdge::BottomLeft),
        7 => Some(WindowResizeEdge::Left),
        8 => Some(WindowResizeEdge::TopLeft),
        _ => None,
    }
}

/// Idle poll interval (seconds) inside AppKit `NSEventTrackingRunLoopMode` so interactive
/// resizing tracks `[NSEvent mouseLocation]` at ~120 Hz even when coalesced drag events pause.
pub const RESIZE_TRACKING_POLL_INTERVAL_SECS: f64 = 0.008;

/// Evaluates whether the primary (left) mouse button is still held using both AppKit's
/// `[NSEvent pressedMouseButtons]` bitmask (bit 0) and CoreGraphics's session button query.
///
/// Relying solely on `CGEventSourceButtonState` can return false negatives under macOS VMs
/// (`usb-tablet` pointer injection) or three-finger trackpad drags; combining both signals keeps
/// active resize tracking reliable while still exiting promptly once the physical button releases.
pub const fn is_primary_mouse_button_held(
    pressed_mouse_buttons_mask: usize,
    cg_left_button_down: bool,
) -> bool {
    (pressed_mouse_buttons_mask & 1) != 0 || cg_left_button_down
}

/// AppKit `NSEventTypeLeftMouseDown` raw enum value (`1`).
pub const NS_EVENT_TYPE_LEFT_MOUSE_DOWN: usize = 1;

/// Drag initiation strategy selected for macOS [`WindowFrameBackend::begin_native_window_drag`].
///
/// `-[NSWindow performWindowDragWithEvent:]` requires a live hardware `NSEventTypeLeftMouseDown`
/// event while the primary mouse button is physically pressed; passing `LeftMouseDragged`,
/// `MouseMoved`, `AppKitDefined`, or synthetic events raises an Objective-C exception in AppKit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacosWindowDragStrategy {
    Abort,
    NativePerformDrag,
    ManualTrackingFallback,
}

/// Selects a crash-free window drag strategy from current primary button state,
/// `[NSApp currentEvent].type`, and whether the event belongs to the target window.
pub const fn select_macos_window_drag_strategy(
    primary_button_held: bool,
    current_event_type: Option<usize>,
    event_matches_target_window: bool,
) -> MacosWindowDragStrategy {
    if !primary_button_held {
        return MacosWindowDragStrategy::Abort;
    }
    match (current_event_type, event_matches_target_window) {
        (Some(NS_EVENT_TYPE_LEFT_MOUSE_DOWN), true) => MacosWindowDragStrategy::NativePerformDrag,
        _ => MacosWindowDragStrategy::ManualTrackingFallback,
    }
}

/// Computes the translated AppKit bottom-left frame for manual drag tracking, preserving window
/// dimensions and failing closed on non-finite cursor samples.
pub fn compute_cocoa_drag_frame(
    start: CocoaFrameRect,
    start_mouse: (f64, f64),
    cur_mouse: (f64, f64),
) -> CocoaFrameRect {
    if !start_mouse.0.is_finite()
        || !start_mouse.1.is_finite()
        || !cur_mouse.0.is_finite()
        || !cur_mouse.1.is_finite()
    {
        return start;
    }
    CocoaFrameRect {
        x: start.x + (cur_mouse.0 - start_mouse.0),
        y: start.y + (cur_mouse.1 - start_mouse.1),
        width: start.width,
        height: start.height,
    }
}

/// macOS AppKit backend implementing [`WindowFrameBackend`] for the main panel and pin stickers.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacosWindowFrameBackend;

impl MacosWindowFrameBackend {
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::sync::atomic::{AtomicBool, Ordering};

    use cbx_model::{
        BASE_DPI, CUSTOM_SHADOW_MARGIN_LOGICAL, ScreenPoint, ScreenRect, WindowResizeEdge,
        WindowRole, clamp_origin_in_work_area, global_window_chrome, global_window_roles,
    };
    use cbx_platform_shared::WindowFrameBackend;

    use super::{
        CocoaFrameRect, MAIN_WINDOW_VISIBLE_COLLECTION_BEHAVIOR, MacosWindowDragStrategy,
        MacosWindowFrameBackend, RESIZE_TRACKING_POLL_INTERVAL_SECS, cocoa_frames_differ,
        compute_cocoa_drag_frame, compute_cocoa_resize_frame, content_max_size_points,
        content_min_size_points, decode_resize_edge, encode_resize_edge,
        is_primary_mouse_button_held, main_window_collection_behavior,
        select_macos_window_drag_strategy, sharing_type_for_capture_protection,
    };
    use crate::ffi::appkit::{
        NS_FLOATING_WINDOW_LEVEL, NS_NORMAL_WINDOW_LEVEL, apply_cocoa_frame_in_ca_transaction,
        apply_transparent_custom_shadow_chrome, apply_window_min_content_size_pts,
        apply_window_sharing_type, capture_active_window_for_role, cursor_screen_pos_phys,
        dispatch_main_async, ensure_accessory_activation_policy, flush_ca_transaction,
        is_nswindow_live, main_window_visual_rect_phys, monitor_work_area_at_phys, nswindow_dpi,
        order_panel_front_and_make_key, preserve_capture_protection_if_enabled,
        resolve_role_window, set_main_window_visual_bounds_phys, set_own_panel_holds_key,
        set_window_becomes_key_only_if_needed, shared_application,
    };
    use crate::ffi::ax_cg::{
        K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, cg_event_source_button_state,
    };
    use crate::ffi::objc::{
        AutoreleasePool, CgPoint, CgRect, CgSize, NSEventTrackingRunLoopMode, cls, msg_bool0,
        msg_isize0, msg_next_event_matching_mask, msg_point0, msg_ptr0, msg_ptr1_f64, msg_rect0,
        msg_u16_0, msg_usize0, msg_void0, msg_void1_bool, msg_void1_isize, msg_void1_ptr,
        msg_void1_usize, sel,
    };

    const NS_EVENT_TYPE_LEFT_MOUSE_UP: usize = 2;
    const NS_EVENT_TYPE_RIGHT_MOUSE_DOWN: usize = 3;
    const NS_EVENT_TYPE_LEFT_MOUSE_DRAGGED: usize = 6;
    const NS_EVENT_TYPE_KEY_DOWN: usize = 10;
    const NS_EVENT_MASK_RESIZE_TRACKING: usize = (1 << NS_EVENT_TYPE_LEFT_MOUSE_UP)
        | (1 << NS_EVENT_TYPE_RIGHT_MOUSE_DOWN)
        | (1 << NS_EVENT_TYPE_LEFT_MOUSE_DRAGGED)
        | (1 << NS_EVENT_TYPE_KEY_DOWN);
    const MAC_VK_ESCAPE: u16 = 53;

    static RESIZE_SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);

    struct ResizeSessionGuard;

    impl Drop for ResizeSessionGuard {
        fn drop(&mut self) {
            RESIZE_SESSION_ACTIVE.store(false, Ordering::Release);
        }
    }

    fn cg_rect_to_cocoa(rect: CgRect) -> CocoaFrameRect {
        CocoaFrameRect {
            x: rect.origin.x,
            y: rect.origin.y,
            width: rect.size.width,
            height: rect.size.height,
        }
    }

    fn cocoa_to_cg_rect(rect: CocoaFrameRect) -> CgRect {
        CgRect {
            origin: CgPoint {
                x: rect.x,
                y: rect.y,
            },
            size: CgSize {
                width: rect.width,
                height: rect.height,
            },
        }
    }

    unsafe fn primary_mouse_button_is_held(
        ns_event_cls: *mut c_void,
        pressed_buttons_sel: *mut c_void,
    ) -> bool {
        // SAFETY: `[NSEvent pressedMouseButtons]` and `CGEventSourceButtonState` are read-only
        // AppKit/CoreGraphics queries safe on the main thread inside an active autorelease pool.
        let pressed_mask = unsafe { msg_usize0(ns_event_cls, pressed_buttons_sel) };
        let cg_down =
            unsafe { cg_event_source_button_state(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, 0) };
        is_primary_mouse_button_held(pressed_mask, cg_down)
    }

    /// Runs a non-reentrant AppKit `NSEventTrackingRunLoopMode` loop on the main queue after GPUI
    /// releases its `App` borrow, updating the main window frame through `compute_frame`.
    unsafe fn run_interactive_frame_tracking_session(
        flush_end: bool,
        compute_frame: impl Fn(CocoaFrameRect, (f64, f64), (f64, f64)) -> CocoaFrameRect,
    ) {
        if RESIZE_SESSION_ACTIVE.swap(true, Ordering::AcqRel) {
            return;
        }
        let _guard = ResizeSessionGuard;
        let _outer_pool = AutoreleasePool::new();

        // SAFETY: Dispatched onto `_dispatch_main_q` outside any GPUI `App` borrow. Validates
        // primary mouse button state and live `NSWindow*` before entering `NSEventTrackingRunLoopMode`.
        unsafe {
            let ns_event_cls = cls(c"NSEvent");
            let pressed_buttons_sel = sel(c"pressedMouseButtons");
            if !primary_mouse_button_is_held(ns_event_cls, pressed_buttons_sel) {
                return;
            }
            let Some(win) = resolve_role_window(WindowRole::Main) else {
                return;
            };
            if !is_nswindow_live(win) || !msg_bool0(win, sel(c"isVisible")) {
                return;
            }
            let app = shared_application();
            let tracking_mode = NSEventTrackingRunLoopMode;
            if app.is_null() || tracking_mode.is_null() {
                return;
            }

            let start_frame = cg_rect_to_cocoa(msg_rect0(win, sel(c"frame")));
            let start_loc = msg_point0(ns_event_cls, sel(c"mouseLocation"));
            let start_mouse = (start_loc.x, start_loc.y);
            let mut last_frame = start_frame;
            let ns_date_cls = cls(c"NSDate");
            let date_sel = sel(c"dateWithTimeIntervalSinceNow:");
            let mouse_loc_sel = sel(c"mouseLocation");
            let event_type_sel = sel(c"type");
            let key_code_sel = sel(c"keyCode");
            let is_visible_sel = sel(c"isVisible");
            let send_event_sel = sel(c"sendEvent:");

            loop {
                let _iter_pool = AutoreleasePool::new();
                if !is_nswindow_live(win) || !msg_bool0(win, is_visible_sel) {
                    break;
                }
                let deadline =
                    msg_ptr1_f64(ns_date_cls, date_sel, RESIZE_TRACKING_POLL_INTERVAL_SECS);
                let event = msg_next_event_matching_mask(
                    app,
                    NS_EVENT_MASK_RESIZE_TRACKING,
                    deadline,
                    tracking_mode,
                    true,
                );
                if event.is_null() {
                    if !primary_mouse_button_is_held(ns_event_cls, pressed_buttons_sel) {
                        break;
                    }
                    let loc = msg_point0(ns_event_cls, mouse_loc_sel);
                    let next = compute_frame(start_frame, start_mouse, (loc.x, loc.y));
                    if cocoa_frames_differ(last_frame, next) {
                        apply_cocoa_frame_in_ca_transaction(win, cocoa_to_cg_rect(next));
                        last_frame = next;
                    }
                    continue;
                }

                match msg_usize0(event, event_type_sel) {
                    NS_EVENT_TYPE_LEFT_MOUSE_DRAGGED => {
                        let loc = msg_point0(ns_event_cls, mouse_loc_sel);
                        let next = compute_frame(start_frame, start_mouse, (loc.x, loc.y));
                        if cocoa_frames_differ(last_frame, next) {
                            apply_cocoa_frame_in_ca_transaction(win, cocoa_to_cg_rect(next));
                            last_frame = next;
                        }
                    }
                    NS_EVENT_TYPE_LEFT_MOUSE_UP => {
                        let loc = msg_point0(ns_event_cls, mouse_loc_sel);
                        let next = compute_frame(start_frame, start_mouse, (loc.x, loc.y));
                        if cocoa_frames_differ(last_frame, next) {
                            apply_cocoa_frame_in_ca_transaction(win, cocoa_to_cg_rect(next));
                        }
                        // Forward `LeftMouseUp` back to `NSApplication` so GPUI clears its
                        // retained `last_left_mouse_down_event` and pressed-drag state cleanly.
                        msg_void1_ptr(app, send_event_sel, event);
                        break;
                    }
                    NS_EVENT_TYPE_KEY_DOWN => {
                        if msg_u16_0(event, key_code_sel) == MAC_VK_ESCAPE {
                            if cocoa_frames_differ(last_frame, start_frame) {
                                apply_cocoa_frame_in_ca_transaction(
                                    win,
                                    cocoa_to_cg_rect(start_frame),
                                );
                            }
                            break;
                        }
                    }
                    NS_EVENT_TYPE_RIGHT_MOUSE_DOWN => break,
                    _ => {}
                }
            }
            if flush_end {
                flush_ca_transaction();
            }
        }
    }

    unsafe extern "C" fn run_interactive_resize_session(context: *mut c_void) {
        let Some(edge) = decode_resize_edge(context as usize) else {
            return;
        };
        let (min_vis_w, min_vis_h) = global_window_chrome().main_min_visual_size_logical();
        let (max_vis_w, max_vis_h) = global_window_chrome().main_max_visual_size_logical();
        let min_outer = content_min_size_points(min_vis_w, min_vis_h, CUSTOM_SHADOW_MARGIN_LOGICAL);
        let max_outer = content_max_size_points(max_vis_w, max_vis_h, CUSTOM_SHADOW_MARGIN_LOGICAL);
        // SAFETY: Runs on `_dispatch_main_q` outside active GPUI borrows.
        unsafe {
            run_interactive_frame_tracking_session(true, |start, origin_mouse, cur_mouse| {
                compute_cocoa_resize_frame(
                    start,
                    origin_mouse,
                    cur_mouse,
                    edge,
                    min_outer,
                    max_outer,
                )
            });
        }
    }

    unsafe extern "C" fn run_interactive_drag_session(_context: *mut c_void) {
        // SAFETY: Runs on `_dispatch_main_q` outside active GPUI borrows.
        unsafe {
            run_interactive_frame_tracking_session(false, compute_cocoa_drag_frame);
        }
    }

    unsafe fn apply_collection_behavior_to_nswindow(win: *mut c_void, visible: bool) {
        if win.is_null() {
            return;
        }
        // SAFETY: Caller verified `win` is a live `NSWindow*`; `setCollectionBehavior:` accepts
        // mutually consistent `NSWindowCollectionBehavior` bitflags (`NSUInteger`).
        unsafe {
            msg_void1_usize(
                win,
                sel(c"setCollectionBehavior:"),
                main_window_collection_behavior(visible),
            );
        }
    }

    impl WindowFrameBackend for MacosWindowFrameBackend {
        fn remember_main_window(&self) {
            let _pool = AutoreleasePool::new();
            // SAFETY: Preserves Accessory policy and validates the cached `NSWindow*` against AppKit.
            unsafe {
                ensure_accessory_activation_policy();
                let cached = global_window_roles().get(WindowRole::Main) as *mut c_void;
                if is_nswindow_live(cached) {
                    return;
                }
            }
            capture_active_window_for_role(WindowRole::Main);
        }

        fn reset_main_window(&self) {
            let _pool = AutoreleasePool::new();
            let roles = global_window_roles();
            // SAFETY: Switches any still-live main `NSWindow` to hidden-state MoveToActiveSpace
            // behavior before unregistering the role handle, preserving capture protection and
            // Accessory activation policy so no dead Dock icon remains.
            unsafe {
                let cached = roles.get(WindowRole::Main) as *mut c_void;
                if !cached.is_null() && is_nswindow_live(cached) {
                    apply_collection_behavior_to_nswindow(cached, false);
                    preserve_capture_protection_if_enabled(cached);
                }
                roles.unregister(WindowRole::Main);
                set_own_panel_holds_key(false);
                ensure_accessory_activation_policy();
            }
        }

        fn set_main_window_topmost(&self, topmost: bool) {
            let _pool = AutoreleasePool::new();
            // SAFETY: Updates main `NSWindow` level and visible full-screen Spaces behavior.
            unsafe {
                if let Some(win) = resolve_role_window(WindowRole::Main) {
                    let level = if topmost {
                        NS_FLOATING_WINDOW_LEVEL
                    } else {
                        NS_NORMAL_WINDOW_LEVEL
                    };
                    msg_void1_isize(win, sel(c"setLevel:"), level);
                    let visible = msg_bool0(win, sel(c"isVisible"));
                    apply_collection_behavior_to_nswindow(win, visible);
                    preserve_capture_protection_if_enabled(win);
                }
            }
        }

        fn set_main_window_visible(&self, visible: bool) -> bool {
            let _pool = AutoreleasePool::new();
            // SAFETY: Toggles resident main `NSWindow` visibility via `orderFrontRegardless` or
            // `orderOut:` while keeping Space collection behavior and Accessory policy consistent.
            unsafe {
                ensure_accessory_activation_policy();
                let Some(win) = resolve_role_window(WindowRole::Main) else {
                    return false;
                };
                if visible {
                    apply_collection_behavior_to_nswindow(win, true);
                    preserve_capture_protection_if_enabled(win);
                    msg_void0(win, sel(c"orderFrontRegardless"));
                } else {
                    apply_collection_behavior_to_nswindow(win, false);
                    preserve_capture_protection_if_enabled(win);
                    set_window_becomes_key_only_if_needed(win, true);
                    msg_void1_ptr(win, sel(c"orderOut:"), null_mut());
                    set_own_panel_holds_key(false);
                    ensure_accessory_activation_policy();
                }
                true
            }
        }

        fn set_main_window_capture_protection(&self, enabled: bool) -> bool {
            global_window_chrome().set_desired_capture_protection(enabled);
            let _pool = AutoreleasePool::new();
            let roles = global_window_roles();
            // SAFETY: Applies `NSWindow.setSharingType:` to the registered main window, falling
            // back to `[NSApp mainWindow]` when unreserved for any auxiliary role.
            unsafe {
                let target = resolve_role_window(WindowRole::Main).or_else(|| {
                    let app = shared_application();
                    let main_win = msg_ptr0(app, sel(c"mainWindow"));
                    (!main_win.is_null()
                        && !roles.is_reserved_for_other_role(main_win as usize, WindowRole::Main))
                    .then_some(main_win)
                });
                let Some(win) = target else {
                    return false;
                };
                apply_window_sharing_type(win, sharing_type_for_capture_protection(enabled));
                true
            }
        }

        fn bring_main_window_to_front(&self, keep_topmost: bool) {
            self.set_main_window_topmost(keep_topmost);
            let _pool = AutoreleasePool::new();
            // SAFETY: Full active-input promotion (e.g. search typing / IME or Settings): activates
            // ClipboardX, clears `becomesKeyOnlyIfNeeded`, and makes the main `NSPanel` key.
            unsafe {
                ensure_accessory_activation_policy();
                let app = shared_application();
                msg_void1_bool(app, sel(c"activateIgnoringOtherApps:"), true);
                if let Some(win) = resolve_role_window(WindowRole::Main) {
                    apply_collection_behavior_to_nswindow(win, true);
                    preserve_capture_protection_if_enabled(win);
                    order_panel_front_and_make_key(win);
                }
            }
        }

        fn show_main_window_no_activate(&self, keep_topmost: bool) {
            self.set_main_window_topmost(keep_topmost);
            let _pool = AutoreleasePool::new();
            // SAFETY: Non-activating capsule standby and hover-expand path: raises the main
            // `NSPanel` with `becomesKeyOnlyIfNeeded = true` and `orderFrontRegardless` so neither
            // `frontmostApplication` nor `[NSApp keyWindow]` is stolen from the underlying editor.
            unsafe {
                ensure_accessory_activation_policy();
                if let Some(win) = resolve_role_window(WindowRole::Main) {
                    apply_collection_behavior_to_nswindow(win, true);
                    preserve_capture_protection_if_enabled(win);
                    set_window_becomes_key_only_if_needed(win, true);
                    msg_void0(win, sel(c"orderFrontRegardless"));
                    set_own_panel_holds_key(false);
                }
            }
        }

        fn show_main_window_passive_key(&self, keep_topmost: bool) {
            self.set_main_window_topmost(keep_topmost);
            let _pool = AutoreleasePool::new();
            // SAFETY: Passive hotkey summon on macOS: makes the `NSNonactivatingPanelMask` panel key
            // for arrow/Enter keyboard navigation WITHOUT calling `activateIgnoringOtherApps:`, so
            // external apps never receive `applicationDidResignActive`, while tracking `OWN_PANEL_HOLDS_KEY`
            // so `relinquish_own_window_focus` drains key status synchronously before `Cmd+V`.
            unsafe {
                ensure_accessory_activation_policy();
                if let Some(win) = resolve_role_window(WindowRole::Main) {
                    apply_collection_behavior_to_nswindow(win, true);
                    preserve_capture_protection_if_enabled(win);
                    order_panel_front_and_make_key(win);
                }
            }
        }

        fn set_main_window_no_activate_click(&self, enabled: bool) {
            let _pool = AutoreleasePool::new();
            // SAFETY: Synchronizes `NSPanel.becomesKeyOnlyIfNeeded` so clicks on history rows in
            // passive/hover-expanded mode never steal keyWindow focus from the paste target.
            unsafe {
                if let Some(win) = resolve_role_window(WindowRole::Main) {
                    set_window_becomes_key_only_if_needed(win, enabled);
                }
            }
        }

        fn configure_custom_shadow_window(&self, phys_shadow_margin: i32, phys_corner_radius: i32) {
            let _pool = AutoreleasePool::new();
            // SAFETY: Preserves Accessory policy and capture protection while disabling native
            // WindowServer shadow and enforcing zero-alpha `[NSColor clearColor]` transparency on
            // the main `NSWindow` so GPUI renders smooth morphing shadows inside the 14pt margin.
            unsafe {
                ensure_accessory_activation_policy();
                if let Some(win) = resolve_role_window(WindowRole::Main) {
                    let dpi = nswindow_dpi(win);
                    global_window_chrome().record_main_chrome(
                        phys_shadow_margin,
                        phys_corner_radius,
                        dpi,
                    );
                    apply_transparent_custom_shadow_chrome(win);
                    let (min_w, min_h) = global_window_chrome().main_min_visual_size_logical();
                    apply_window_min_content_size_pts(
                        win,
                        f64::from(min_w),
                        f64::from(min_h),
                        f64::from(CUSTOM_SHADOW_MARGIN_LOGICAL),
                    );
                    apply_collection_behavior_to_nswindow(win, true);
                    preserve_capture_protection_if_enabled(win);
                } else {
                    global_window_chrome().record_main_chrome(
                        phys_shadow_margin,
                        phys_corner_radius,
                        BASE_DPI,
                    );
                }
            }
        }

        fn set_main_window_min_visual_size(&self, min_logical_w: f32, min_logical_h: f32) {
            global_window_chrome().set_main_min_visual_size_logical(min_logical_w, min_logical_h);
            let (outer_w, outer_h) =
                content_min_size_points(min_logical_w, min_logical_h, CUSTOM_SHADOW_MARGIN_LOGICAL);
            let _pool = AutoreleasePool::new();
            // SAFETY: Updates `contentMinSize` on the live main `NSWindow` when present.
            unsafe {
                if let Some(win) = resolve_role_window(WindowRole::Main) {
                    apply_window_min_content_size_pts(win, outer_w, outer_h, 0.0);
                }
            }
        }

        fn configure_pin_sticker_window(&self) {
            let _pool = AutoreleasePool::new();
            capture_active_window_for_role(WindowRole::PinSticker);
            // SAFETY: Marks the newly active pin-sticker `NSWindow` as floating across all Spaces
            // with zero-alpha clear background and GPUI-owned custom shadow margin.
            unsafe {
                if let Some(win) = resolve_role_window(WindowRole::PinSticker) {
                    apply_transparent_custom_shadow_chrome(win);
                    msg_void1_isize(win, sel(c"setLevel:"), NS_FLOATING_WINDOW_LEVEL);
                    msg_void1_usize(
                        win,
                        sel(c"setCollectionBehavior:"),
                        MAIN_WINDOW_VISIBLE_COLLECTION_BEHAVIOR,
                    );
                }
            }
        }

        fn begin_native_window_drag(&self) {
            let _pool = AutoreleasePool::new();
            // SAFETY: Verifies live main window visibility, primary mouse button state,
            // `NSEventTypeLeftMouseDown`, and matching `windowNumber` before invoking
            // `performWindowDragWithEvent:`, falling back to manual tracking otherwise.
            unsafe {
                let Some(win) = resolve_role_window(WindowRole::Main)
                    .filter(|&w| is_nswindow_live(w) && msg_bool0(w, sel(c"isVisible")))
                else {
                    return;
                };
                let ns_event_cls = cls(c"NSEvent");
                let primary_held =
                    primary_mouse_button_is_held(ns_event_cls, sel(c"pressedMouseButtons"));
                let app = shared_application();
                let event = if app.is_null() {
                    null_mut()
                } else {
                    msg_ptr0(app, sel(c"currentEvent"))
                };
                let event_type = (!event.is_null()).then(|| msg_usize0(event, sel(c"type")));
                let win_num_sel = sel(c"windowNumber");
                let target_win_num = msg_isize0(win, win_num_sel);
                let event_matches_target = !event.is_null()
                    && target_win_num > 0
                    && msg_isize0(event, win_num_sel) == target_win_num;
                match select_macos_window_drag_strategy(
                    primary_held,
                    event_type,
                    event_matches_target,
                ) {
                    MacosWindowDragStrategy::Abort => {}
                    MacosWindowDragStrategy::NativePerformDrag => {
                        msg_void1_ptr(win, sel(c"performWindowDragWithEvent:"), event);
                    }
                    MacosWindowDragStrategy::ManualTrackingFallback => {
                        dispatch_main_async(null_mut(), run_interactive_drag_session);
                    }
                }
            }
        }

        fn begin_native_window_resize(&self, edge: WindowResizeEdge) {
            dispatch_main_async(
                encode_resize_edge(edge) as *mut c_void,
                run_interactive_resize_session,
            );
        }

        fn main_window_visual_rect(&self) -> Option<ScreenRect> {
            let _pool = AutoreleasePool::new();
            // SAFETY: Queries validated main `NSWindow` visual rect inset by its custom shadow margin.
            unsafe {
                let win = resolve_role_window(WindowRole::Main)?;
                Some(main_window_visual_rect_phys(win))
            }
        }

        fn move_main_window_visual_to(&self, phys_visual_x: i32, phys_visual_y: i32) -> bool {
            let _pool = AutoreleasePool::new();
            // SAFETY: Translates main `NSWindow` visual origin while preserving its inner visual size.
            unsafe {
                let Some(win) = resolve_role_window(WindowRole::Main) else {
                    return false;
                };
                let (l, t, r, b) = main_window_visual_rect_phys(win);
                set_main_window_visual_bounds_phys(
                    win,
                    phys_visual_x,
                    phys_visual_y,
                    (r - l).max(24),
                    (b - t).max(24),
                );
                true
            }
        }

        fn apply_main_window_visual_bounds(
            &self,
            phys_vis_x: i32,
            phys_vis_y: i32,
            phys_vis_w: i32,
            phys_vis_h: i32,
            topmost: Option<bool>,
        ) -> bool {
            if let Some(top) = topmost {
                self.set_main_window_topmost(top);
            }
            let _pool = AutoreleasePool::new();
            // SAFETY: Atomically repositions and resizes the main `NSWindow` expanded by its
            // target-display custom shadow margin.
            unsafe {
                let Some(win) = resolve_role_window(WindowRole::Main) else {
                    return false;
                };
                set_main_window_visual_bounds_phys(
                    win, phys_vis_x, phys_vis_y, phys_vis_w, phys_vis_h,
                );
                true
            }
        }

        fn predict_clamped_visual_origin(
            &self,
            phys_visual_width: i32,
            phys_visual_height: i32,
            preferred_visual_origin: Option<ScreenPoint>,
            phys_edge_margin: i32,
        ) -> Option<ScreenPoint> {
            let preferred = preferred_visual_origin.or_else(|| self.main_window_visual_origin())?;
            let work = monitor_work_area_at_phys(preferred.0, preferred.1)
                .or_else(|| {
                    let (l, t, r, b) = self.main_window_visual_rect()?;
                    monitor_work_area_at_phys(l + (r - l) / 2, t + (b - t) / 2)
                })
                .or_else(|| {
                    let (cx, cy) = cursor_screen_pos_phys()?;
                    monitor_work_area_at_phys(cx, cy)
                })?;
            Some(clamp_origin_in_work_area(
                work,
                phys_visual_width,
                phys_visual_height,
                preferred,
                phys_edge_margin,
            ))
        }

        fn resize_main_window_clamped(
            &self,
            phys_visual_width: i32,
            phys_visual_height: i32,
            preferred_visual_origin: Option<ScreenPoint>,
            phys_edge_margin: i32,
        ) -> Option<ScreenPoint> {
            let origin = self.predict_clamped_visual_origin(
                phys_visual_width,
                phys_visual_height,
                preferred_visual_origin,
                phys_edge_margin,
            )?;
            if self.apply_main_window_visual_bounds(
                origin.0,
                origin.1,
                phys_visual_width,
                phys_visual_height,
                None,
            ) {
                Some(origin)
            } else {
                None
            }
        }

        fn flush_main_window_paint(&self) {
            flush_ca_transaction();
        }

        fn begin_atomic_window_transition(
            &self,
            phys_vis_x: i32,
            phys_vis_y: i32,
            phys_vis_w: i32,
            phys_vis_h: i32,
            flush_before_capture: bool,
        ) -> bool {
            let _ = (
                phys_vis_x,
                phys_vis_y,
                phys_vis_w,
                phys_vis_h,
                flush_before_capture,
            );
            false
        }

        fn finish_atomic_window_transition(&self, wait_vsync: bool) {
            let _ = wait_vsync;
        }
    }
}

#[cfg(not(target_os = "macos"))]
impl WindowFrameBackend for MacosWindowFrameBackend {
    fn remember_main_window(&self) {}

    fn reset_main_window(&self) {}

    fn set_main_window_topmost(&self, _topmost: bool) {}

    fn set_main_window_visible(&self, _visible: bool) -> bool {
        false
    }

    fn set_main_window_capture_protection(&self, enabled: bool) -> bool {
        cbx_model::global_window_chrome().set_desired_capture_protection(enabled);
        false
    }

    fn bring_main_window_to_front(&self, _keep_topmost: bool) {}

    fn configure_custom_shadow_window(&self, phys_shadow_margin: i32, phys_corner_radius: i32) {
        cbx_model::global_window_chrome().record_main_chrome(
            phys_shadow_margin,
            phys_corner_radius,
            cbx_model::BASE_DPI,
        );
    }

    fn configure_pin_sticker_window(&self) {}

    fn begin_native_window_drag(&self) {}

    fn begin_native_window_resize(&self, _edge: WindowResizeEdge) {}

    fn main_window_visual_rect(&self) -> Option<ScreenRect> {
        None
    }

    fn move_main_window_visual_to(&self, _phys_visual_x: i32, _phys_visual_y: i32) -> bool {
        false
    }

    fn apply_main_window_visual_bounds(
        &self,
        _phys_vis_x: i32,
        _phys_vis_y: i32,
        _phys_vis_w: i32,
        _phys_vis_h: i32,
        _topmost: Option<bool>,
    ) -> bool {
        false
    }

    fn predict_clamped_visual_origin(
        &self,
        _phys_visual_width: i32,
        _phys_visual_height: i32,
        _preferred_visual_origin: Option<ScreenPoint>,
        _phys_edge_margin: i32,
    ) -> Option<ScreenPoint> {
        None
    }

    fn resize_main_window_clamped(
        &self,
        _phys_visual_width: i32,
        _phys_visual_height: i32,
        _preferred_visual_origin: Option<ScreenPoint>,
        _phys_edge_margin: i32,
    ) -> Option<ScreenPoint> {
        None
    }

    fn flush_main_window_paint(&self) {}

    fn begin_atomic_window_transition(
        &self,
        _phys_vis_x: i32,
        _phys_vis_y: i32,
        _phys_vis_w: i32,
        _phys_vis_h: i32,
        _flush_before_capture: bool,
    ) -> bool {
        false
    }

    fn finish_atomic_window_transition(&self, _wait_vsync: bool) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_protection_maps_to_nswindow_sharing_types() {
        assert_eq!(
            sharing_type_for_capture_protection(true),
            NS_WINDOW_SHARING_NONE
        );
        assert_eq!(
            sharing_type_for_capture_protection(false),
            NS_WINDOW_SHARING_READ_ONLY
        );
    }

    #[test]
    fn logical_corner_radius_converts_retina_and_handles_invalid_scale() {
        assert_eq!(logical_corner_radius(24, 2.0), 12.0);
        assert_eq!(logical_corner_radius(12, 1.0), 12.0);
        assert_eq!(logical_corner_radius(12, 0.0), 12.0);
        assert_eq!(logical_corner_radius(-8, 2.0), 0.0);
    }

    #[test]
    fn space_collection_behavior_toggles_cleanly_between_hidden_and_visible_states() {
        let hidden = main_window_collection_behavior(false);
        let visible = main_window_collection_behavior(true);

        assert_eq!(hidden, MAIN_WINDOW_HIDDEN_COLLECTION_BEHAVIOR);
        assert_eq!(visible, MAIN_WINDOW_VISIBLE_COLLECTION_BEHAVIOR);
        assert_ne!(hidden, visible);

        assert_ne!(hidden & NS_WINDOW_COLLECTION_BEHAVIOR_STATIONARY, 0);
        assert_ne!(
            hidden & NS_WINDOW_COLLECTION_BEHAVIOR_MOVE_TO_ACTIVE_SPACE,
            0
        );
        assert_ne!(
            hidden & NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY,
            0
        );
        assert_eq!(
            hidden & NS_WINDOW_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES,
            0,
            "AppKit forbids combining MoveToActiveSpace with CanJoinAllSpaces"
        );

        assert_ne!(visible & NS_WINDOW_COLLECTION_BEHAVIOR_STATIONARY, 0);
        assert_ne!(
            visible & NS_WINDOW_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES,
            0
        );
        assert_ne!(
            visible & NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY,
            0
        );
        assert_eq!(
            visible & NS_WINDOW_COLLECTION_BEHAVIOR_MOVE_TO_ACTIVE_SPACE,
            0,
            "AppKit forbids combining CanJoinAllSpaces with MoveToActiveSpace"
        );

        let backend = MacosWindowFrameBackend::new();
        assert!(!backend.begin_atomic_window_transition(0, 0, 320, 480, false));
    }

    #[test]
    fn content_min_size_points_accounts_for_custom_shadow_margins_across_stages() {
        assert_eq!(content_min_size_points(38.0, 38.0, 14.0), (66.0, 66.0));
        assert_eq!(content_min_size_points(280.0, 320.0, 14.0), (308.0, 348.0));
        assert_eq!(content_min_size_points(560.0, 320.0, 14.0), (588.0, 348.0));
        assert_eq!(content_min_size_points(f32::NAN, -10.0, -5.0), (38.0, 24.0));
        assert_eq!(
            content_max_size_points(640.0, 1400.0, 14.0),
            (668.0, 1428.0)
        );
        assert_eq!(
            content_max_size_points(f32::NAN, f32::INFINITY, -2.0),
            (1280.0, 1400.0)
        );
    }

    #[test]
    fn counterexample_cocoa_y_up_top_and_bottom_resize_edges_do_not_invert() {
        let start = CocoaFrameRect {
            x: 200.0,
            y: 300.0,
            width: 728.0,
            height: 468.0,
        };
        let min_outer = (588.0, 368.0);
        let max_outer = (1308.0, 1428.0);

        // Cocoa +Y points upward: dragging Top upward (+80) expands height while bottom stays 300.
        let top_grown = compute_cocoa_resize_frame(
            start,
            (500.0, 768.0),
            (500.0, 848.0),
            WindowResizeEdge::Top,
            min_outer,
            max_outer,
        );
        assert_eq!(top_grown.x, start.x);
        assert_eq!(top_grown.width, start.width);
        assert_eq!(top_grown.y, 300.0);
        assert_eq!(top_grown.height, 548.0);

        // Dragging Bottom downward (-80) expands height while top edge (300 + 468 = 768) stays fixed.
        let bottom_grown = compute_cocoa_resize_frame(
            start,
            (500.0, 300.0),
            (500.0, 220.0),
            WindowResizeEdge::Bottom,
            min_outer,
            max_outer,
        );
        assert_eq!(bottom_grown.x, start.x);
        assert_eq!(bottom_grown.width, start.width);
        assert_eq!(bottom_grown.y, 220.0);
        assert_eq!(bottom_grown.height, 548.0);
        assert_eq!(bottom_grown.y + bottom_grown.height, start.y + start.height);

        // Dragging Left far past minimum width must clamp without pushing the pinned right edge.
        let left_clamped = compute_cocoa_resize_frame(
            start,
            (200.0, 500.0),
            (900.0, 500.0),
            WindowResizeEdge::Left,
            min_outer,
            max_outer,
        );
        assert_eq!(left_clamped.width, min_outer.0);
        assert_eq!(left_clamped.x + left_clamped.width, start.x + start.width);
        assert_eq!(left_clamped.y, start.y);
        assert_eq!(left_clamped.height, start.height);

        // Non-finite pointer samples must fail closed and leave the frame unchanged.
        let invalid = compute_cocoa_resize_frame(
            start,
            (200.0, 500.0),
            (f64::NAN, f64::INFINITY),
            WindowResizeEdge::TopLeft,
            min_outer,
            max_outer,
        );
        assert_eq!(invalid, start);
    }

    #[test]
    fn prop_cocoa_resize_preserves_anchor_edges_and_size_bounds() {
        let edges = [
            WindowResizeEdge::Top,
            WindowResizeEdge::TopRight,
            WindowResizeEdge::Right,
            WindowResizeEdge::BottomRight,
            WindowResizeEdge::Bottom,
            WindowResizeEdge::BottomLeft,
            WindowResizeEdge::Left,
            WindowResizeEdge::TopLeft,
        ];
        for edge in edges {
            let encoded = encode_resize_edge(edge);
            assert_eq!(decode_resize_edge(encoded), Some(edge));
        }
        assert_eq!(decode_resize_edge(0), None);
        assert_eq!(decode_resize_edge(9), None);

        let mut seed: u64 = 0x5EED_C0CA_2026_1213;
        let mut next_u64 = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            seed
        };
        let mut next_range = |lo: f64, hi: f64| -> f64 {
            let unit = (next_u64() >> 11) as f64 / ((1u64 << 53) as f64);
            lo + (hi - lo) * unit
        };

        for _ in 0..600 {
            let min_w = next_range(280.0, 620.0);
            let min_h = next_range(340.0, 520.0);
            let max_w = min_w + next_range(0.0, 900.0);
            let max_h = min_h + next_range(0.0, 900.0);
            let start = CocoaFrameRect {
                x: next_range(-1920.0, 3840.0),
                y: next_range(-1080.0, 2160.0),
                width: next_range(min_w, max_w),
                height: next_range(min_h, max_h),
            };
            let start_mouse = (next_range(-1920.0, 3840.0), next_range(-1080.0, 2160.0));
            let dx = next_range(-1600.0, 1600.0);
            let dy = next_range(-1600.0, 1600.0);
            let cur_mouse = (start_mouse.0 + dx, start_mouse.1 + dy);

            for edge in edges {
                // Zero-delta invariant: initial click never snaps or shifts the window.
                let zero = compute_cocoa_resize_frame(
                    start,
                    start_mouse,
                    start_mouse,
                    edge,
                    (min_w, min_h),
                    (max_w, max_h),
                );
                assert_eq!(zero, start);

                let next = compute_cocoa_resize_frame(
                    start,
                    start_mouse,
                    cur_mouse,
                    edge,
                    (min_w, min_h),
                    (max_w, max_h),
                );
                assert!(next.width >= min_w - 1e-6 && next.width <= max_w + 1e-6);
                assert!(next.height >= min_h - 1e-6 && next.height <= max_h + 1e-6);

                match edge {
                    WindowResizeEdge::Right
                    | WindowResizeEdge::TopRight
                    | WindowResizeEdge::BottomRight => {
                        assert!((next.x - start.x).abs() < 1e-6);
                    }
                    WindowResizeEdge::Left
                    | WindowResizeEdge::TopLeft
                    | WindowResizeEdge::BottomLeft => {
                        let start_right = start.x + start.width;
                        let next_right = next.x + next.width;
                        assert!((next_right - start_right).abs() < 1e-6);
                    }
                    WindowResizeEdge::Top | WindowResizeEdge::Bottom => {
                        assert_eq!(next.x, start.x);
                        assert_eq!(next.width, start.width);
                    }
                }

                match edge {
                    WindowResizeEdge::Top
                    | WindowResizeEdge::TopLeft
                    | WindowResizeEdge::TopRight => {
                        assert!((next.y - start.y).abs() < 1e-6);
                    }
                    WindowResizeEdge::Bottom
                    | WindowResizeEdge::BottomLeft
                    | WindowResizeEdge::BottomRight => {
                        let start_top = start.y + start.height;
                        let next_top = next.y + next.height;
                        assert!((next_top - start_top).abs() < 1e-6);
                    }
                    WindowResizeEdge::Left | WindowResizeEdge::Right => {
                        assert_eq!(next.y, start.y);
                        assert_eq!(next.height, start.height);
                    }
                }
            }
        }
    }

    #[test]
    fn counterexample_macos_resize_stays_active_when_cg_button_lags_appkit_mask() {
        // Reproduces macOS VM (`usb-tablet`) / three-finger drag sessions where
        // `CGEventSourceButtonState(..., 0)` briefly reports `false` while AppKit's
        // `[NSEvent pressedMouseButtons]` bit 0 is set.
        assert!(is_primary_mouse_button_held(0b0001, false));
        assert!(is_primary_mouse_button_held(0b0000, true));
        assert!(!is_primary_mouse_button_held(0b0010, false));
        assert!(!is_primary_mouse_button_held(0b0000, false));
        const {
            assert!(
                RESIZE_TRACKING_POLL_INTERVAL_SECS > 0.0
                    && RESIZE_TRACKING_POLL_INTERVAL_SECS <= 0.016
            );
        }
    }

    #[test]
    fn property_primary_mouse_button_held_matches_bit0_or_cg_signal() {
        for mask in 0_usize..64 {
            let bit0 = (mask & 1) != 0;
            assert_eq!(is_primary_mouse_button_held(mask, false), bit0);
            assert!(is_primary_mouse_button_held(mask, true));
        }
    }

    #[test]
    fn counterexample_macos_window_drag_guards_perform_drag_against_non_mousedown_events() {
        // Async GPUI dispatch often arrives when `[NSApp currentEvent]` is `LeftMouseDragged` (6),
        // `MouseMoved` (5), `AppKitDefined` (13), `nil`, or belongs to a different window; passing
        // those to `performWindowDragWithEvent:` raises an AppKit ObjC exception or drags the
        // wrong surface.
        assert_eq!(
            select_macos_window_drag_strategy(true, Some(NS_EVENT_TYPE_LEFT_MOUSE_DOWN), true),
            MacosWindowDragStrategy::NativePerformDrag
        );
        assert_eq!(
            select_macos_window_drag_strategy(true, Some(NS_EVENT_TYPE_LEFT_MOUSE_DOWN), false),
            MacosWindowDragStrategy::ManualTrackingFallback
        );
        for non_down in [None, Some(2), Some(5), Some(6), Some(13)] {
            assert_eq!(
                select_macos_window_drag_strategy(true, non_down, true),
                MacosWindowDragStrategy::ManualTrackingFallback
            );
        }
        assert_eq!(
            select_macos_window_drag_strategy(false, Some(NS_EVENT_TYPE_LEFT_MOUSE_DOWN), true),
            MacosWindowDragStrategy::Abort
        );
        assert_eq!(
            select_macos_window_drag_strategy(false, None, false),
            MacosWindowDragStrategy::Abort
        );

        let start = CocoaFrameRect {
            x: 120.0,
            y: 340.0,
            width: 420.0,
            height: 600.0,
        };
        assert_eq!(
            compute_cocoa_drag_frame(start, (200.0, 500.0), (245.5, 470.0)),
            CocoaFrameRect {
                x: 165.5,
                y: 310.0,
                width: 420.0,
                height: 600.0,
            }
        );
        assert_eq!(
            compute_cocoa_drag_frame(start, (200.0, 500.0), (f64::NAN, 470.0)),
            start
        );
    }

    #[test]
    fn property_macos_window_drag_strategy_and_translation_preserve_size_and_safety() {
        for ev_type in 0_usize..=40 {
            for same_win in [false, true] {
                assert_eq!(
                    select_macos_window_drag_strategy(false, Some(ev_type), same_win),
                    MacosWindowDragStrategy::Abort
                );
                let expected = if ev_type == NS_EVENT_TYPE_LEFT_MOUSE_DOWN && same_win {
                    MacosWindowDragStrategy::NativePerformDrag
                } else {
                    MacosWindowDragStrategy::ManualTrackingFallback
                };
                assert_eq!(
                    select_macos_window_drag_strategy(true, Some(ev_type), same_win),
                    expected
                );
            }
        }

        let start = CocoaFrameRect {
            x: -1440.0,
            y: 120.0,
            width: 480.0,
            height: 640.0,
        };
        let mut seed: u64 = 0xD2A6_2026_1213_0001;
        for _ in 0..256 {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let dx = ((seed & 0xFFFF) as i16) as f64 / 16.0;
            let dy = (((seed >> 16) & 0xFFFF) as i16) as f64 / 16.0;
            let origin_mouse = (300.0, 400.0);
            let moved = compute_cocoa_drag_frame(
                start,
                origin_mouse,
                (origin_mouse.0 + dx, origin_mouse.1 + dy),
            );
            assert_eq!(moved.width, start.width);
            assert_eq!(moved.height, start.height);
            assert!((moved.x - (start.x + dx)).abs() < 1e-9);
            assert!((moved.y - (start.y + dy)).abs() < 1e-9);
            let back = compute_cocoa_drag_frame(
                moved,
                (origin_mouse.0 + dx, origin_mouse.1 + dy),
                origin_mouse,
            );
            assert!((back.x - start.x).abs() < 1e-9);
            assert!((back.y - start.y).abs() < 1e-9);
        }
    }
}
