//! macOS AppKit `NSWindow` framing, menu-bar Accessory activation policy, multi-Space floating
//! z-order, screen-capture exclusion, pin-sticker chrome, and multi-monitor visual bounds clamping.

use cbx_domain::WindowResizeEdge;
#[cfg(not(target_os = "macos"))]
use cbx_domain::{ScreenPoint, ScreenRect, WindowRole};
#[cfg(not(target_os = "macos"))]
use cbx_platform_shared::NativeWindowHandle;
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

    use cbx_domain::{
        BASE_DPI, CUSTOM_SHADOW_MARGIN_LOGICAL, ScreenPoint, ScreenRect, WindowResizeEdge,
        WindowRole, clamp_origin_in_work_area,
    };
    use cbx_platform_shared::{NativeWindowHandle, WindowFrameBackend};
    use cbx_platform_shared::{global_window_chrome, global_window_roles};

    use super::{
        CocoaFrameRect, MAIN_WINDOW_VISIBLE_COLLECTION_BEHAVIOR, MacosWindowDragStrategy,
        MacosWindowFrameBackend, RESIZE_TRACKING_POLL_INTERVAL_SECS, cocoa_frames_differ,
        compute_cocoa_drag_frame, compute_cocoa_resize_frame, content_max_size_points,
        content_min_size_points, decode_resize_edge, encode_resize_edge,
        is_primary_mouse_button_held, main_window_collection_behavior,
        select_macos_window_drag_strategy, sharing_type_for_capture_protection,
    };
    use crate::ffi::appkit::{
        NS_FLOATING_WINDOW_LEVEL, NS_NORMAL_WINDOW_LEVEL, apply_capture_protection_to_all_windows,
        apply_cocoa_frame_in_ca_transaction, apply_transparent_custom_shadow_chrome,
        apply_window_min_content_size_pts, bind_role_handle, configure_all_live_pin_stickers,
        cursor_screen_pos_phys, dispatch_main_async, ensure_accessory_activation_policy,
        flush_ca_transaction, is_nswindow_live, main_window_visual_rect_phys,
        monitor_work_area_at_phys, nswindow_dpi, order_panel_front_and_make_key,
        preserve_capture_protection_if_enabled, resolve_role_window,
        set_main_window_visual_bounds_phys, set_own_panel_holds_key,
        set_window_becomes_key_only_if_needed, shared_application, unbind_role_handle,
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
        start_mouse_override: Option<(f64, f64)>,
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
            struct SizeMoveGuard;
            impl Drop for SizeMoveGuard {
                fn drop(&mut self) {
                    global_window_chrome().set_main_os_size_move_active(false);
                }
            }
            global_window_chrome().set_main_os_size_move_active(true);
            let _size_move_guard = SizeMoveGuard;

            let start_frame = cg_rect_to_cocoa(msg_rect0(win, sel(c"frame")));
            let start_mouse = start_mouse_override.unwrap_or_else(|| {
                let start_loc = msg_point0(ns_event_cls, sel(c"mouseLocation"));
                (start_loc.x, start_loc.y)
            });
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
                        msg_void1_ptr(app, send_event_sel, event);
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
            run_interactive_frame_tracking_session(true, None, |start, origin_mouse, cur_mouse| {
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

    unsafe extern "C" fn run_interactive_drag_session(context: *mut c_void) {
        // SAFETY: Context is a Box<(f64, f64)> allocated by begin_native_window_drag; it is
        // reclaimed exactly once here before entering the tracking loop.
        let start_mouse = if context.is_null() {
            None
        } else {
            Some(*unsafe { Box::from_raw(context.cast::<(f64, f64)>()) })
        };
        // SAFETY: Runs on `_dispatch_main_q` outside active GPUI borrows.
        unsafe {
            run_interactive_frame_tracking_session(false, start_mouse, compute_cocoa_drag_frame);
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
        fn bind_window_role(&self, role: WindowRole, handle: NativeWindowHandle) {
            if !matches!(role, WindowRole::Main | WindowRole::PinSticker) {
                return;
            }
            let _pool = AutoreleasePool::new();
            // SAFETY: Preserves Accessory policy and applies transparent chrome to the explicitly
            // bound `NSWindow*` resolved from `handle`.
            unsafe {
                ensure_accessory_activation_policy();
                let live_win = bind_role_handle(role, handle);
                if role == WindowRole::PinSticker {
                    configure_all_live_pin_stickers(MAIN_WINDOW_VISIBLE_COLLECTION_BEHAVIOR);
                } else if let Some(win) = live_win {
                    apply_transparent_custom_shadow_chrome(win);
                    preserve_capture_protection_if_enabled(win);
                }
            }
        }

        fn unbind_window_role(&self, role: WindowRole, expected: Option<NativeWindowHandle>) {
            let _pool = AutoreleasePool::new();
            let cached_main = if role == WindowRole::Main {
                global_window_roles().get(WindowRole::Main) as *mut c_void
            } else {
                null_mut()
            };
            if !unbind_role_handle(role, expected) {
                return;
            }
            if role == WindowRole::Main {
                // SAFETY: Switches any still-live unbound main `NSWindow` to hidden-state
                // MoveToActiveSpace behavior and preserves Accessory activation policy.
                unsafe {
                    if !cached_main.is_null() && is_nswindow_live(cached_main) {
                        apply_collection_behavior_to_nswindow(cached_main, false);
                        preserve_capture_protection_if_enabled(cached_main);
                    }
                    set_own_panel_holds_key(false);
                    ensure_accessory_activation_policy();
                }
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
            // SAFETY: Updates `sharingType` across the main window, all auxiliary popups/stickers,
            // and any active native standby capsule on the main thread.
            unsafe {
                apply_capture_protection_to_all_windows(
                    enabled,
                    sharing_type_for_capture_protection(enabled),
                )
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
                        let loc = msg_point0(ns_event_cls, sel(c"mouseLocation"));
                        let baseline = Box::into_raw(Box::new((loc.x, loc.y)));
                        dispatch_main_async(
                            baseline.cast::<c_void>(),
                            run_interactive_drag_session,
                        );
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
    }
}

#[cfg(not(target_os = "macos"))]
impl WindowFrameBackend for MacosWindowFrameBackend {
    fn bind_window_role(&self, role: WindowRole, handle: NativeWindowHandle) {
        if let NativeWindowHandle::AppKitNsView(nz) = handle
            && matches!(role, WindowRole::Main | WindowRole::PinSticker)
        {
            cbx_platform_shared::global_window_roles().register(role, nz.get());
        }
    }

    fn unbind_window_role(&self, role: WindowRole, expected: Option<NativeWindowHandle>) {
        let exp = match expected {
            None => None,
            Some(NativeWindowHandle::AppKitNsView(nz)) => Some(nz.get()),
            Some(_) => return,
        };
        let _ = cbx_platform_shared::global_window_roles().unbind_role(role, exp);
    }

    fn set_main_window_topmost(&self, _topmost: bool) {}

    fn set_main_window_visible(&self, _visible: bool) -> bool {
        false
    }

    fn set_main_window_capture_protection(&self, enabled: bool) -> bool {
        cbx_platform_shared::global_window_chrome().set_desired_capture_protection(enabled);
        false
    }

    fn bring_main_window_to_front(&self, _keep_topmost: bool) {}

    fn configure_custom_shadow_window(&self, phys_shadow_margin: i32, phys_corner_radius: i32) {
        cbx_platform_shared::global_window_chrome().record_main_chrome(
            phys_shadow_margin,
            phys_corner_radius,
            cbx_domain::BASE_DPI,
        );
    }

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
}

#[cfg(test)]
#[path = "window_tests.rs"]
mod tests;
