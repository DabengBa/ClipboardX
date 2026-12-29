//! Linux X11 / EWMH [`WindowFrameBackend`] implementation.
//!
//! Manages the main floating panel and pin-sticker windows via EWMH `_NET_ACTIVE_WINDOW`,
//! `_NET_WM_PID`, `_NET_WM_STATE_ABOVE`, `_NET_WM_STATE_SKIP_TASKBAR`, `_NET_WM_STATE_SKIP_PAGER`,
//! `_NET_WM_MOVERESIZE`, `XMapRaised`, `XUnmapWindow`, and `XMoveResizeWindow`, coordinating
//! handles and chrome metrics through `cbx_platform_shared::{global_window_roles, global_window_chrome}`.

use cbx_domain::{BASE_DPI, ScreenPoint, ScreenRect, WindowResizeEdge, WindowRole};
use cbx_platform_shared::{NativeWindowHandle, WindowFrameBackend};
use cbx_platform_shared::{global_window_chrome, global_window_roles};
pub use cbx_platform_shared::{parse_net_workarea_quads, x11_moveresize_direction};

/// Isolated Linux X11 window framing, visibility, topmost, and move/resize backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxX11WindowFrameBackend;

impl LinuxX11WindowFrameBackend {
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(any(test, target_os = "linux"))]
mod managed {
    pub(super) const NORMAL: u64 = 1;
    pub(super) const ICONIC: u64 = 3;

    pub(super) fn eligible(
        state: &[u64],
        can_minimize: bool,
        skip_taskbar: bool,
        skip_pager: bool,
    ) -> bool {
        matches!(state, [NORMAL, _]) && can_minimize && skip_taskbar && skip_pager
    }

    pub(super) fn confirmed(state: &[u64], hidden: bool) -> bool {
        matches!(state, [ICONIC, _]) && hidden
    }
}

/// Returns the `_MOTIF_WM_HINTS` 32-bit tuple (`flags = MWM_HINTS_DECORATIONS`, `decorations = 0`)
/// used to strip X11 server titlebars/borders on WM-managed floating windows.
pub const fn motif_borderless_hints() -> [u32; 5] {
    [1 << 1, 0, 0, 0, 0]
}

/// Converts a visual card box `(x, y, w, h)` and transparent shadow margin into outer X11 bounds.
pub const fn visual_to_outer_frame(
    vis_x: i32,
    vis_y: i32,
    vis_w: i32,
    vis_h: i32,
    margin: i32,
) -> (i32, i32, i32, i32) {
    let m = if margin < 0 { 0 } else { margin };
    (
        vis_x.saturating_sub(m),
        vis_y.saturating_sub(m),
        vis_w.saturating_add(m.saturating_mul(2)),
        vis_h.saturating_add(m.saturating_mul(2)),
    )
}

/// Insets an outer X11 window rectangle by `margin` to recover the visual card rectangle.
pub const fn outer_to_visual_rect(outer: ScreenRect, margin: i32) -> ScreenRect {
    let m = if margin < 0 { 0 } else { margin };
    let l = outer.0.saturating_add(m);
    let t = outer.1.saturating_add(m);
    let r = outer.2.saturating_sub(m);
    let b = outer.3.saturating_sub(m);
    if r > l && b > t { (l, t, r, b) } else { outer }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::sync::Mutex;

    use cbx_domain::{
        BASE_DPI, ScreenPoint, ScreenRect, WindowResizeEdge, WindowRole, WindowSpec,
        clamp_origin_in_work_area, select_work_area_for_point,
    };
    use cbx_platform_shared::{global_window_chrome, global_window_roles};

    use super::{
        managed, motif_borderless_hints, outer_to_visual_rect, visual_to_outer_frame,
        x11_moveresize_direction,
    };
    use crate::ffi::x11::{
        NET_WM_MOVERESIZE_MOVE, XA_ATOM, cint_to_clong, i64_to_clong, ulong_to_u64, usize_to_ulong,
        with_x11,
    };

    #[derive(Debug, PartialEq)]
    struct MainWindowSizing {
        raw: usize,
        scale: f32,
        minimum: Option<(f32, f32)>,
    }

    impl MainWindowSizing {
        const fn for_window(raw: usize) -> Self {
            Self {
                raw,
                scale: 1.0,
                minimum: None,
            }
        }

        fn update(&mut self, raw: usize, scale: Option<f32>, minimum: Option<(f32, f32)>) -> bool {
            let previous = (self.raw, self.scale, self.minimum);
            if self.raw != raw {
                *self = Self::for_window(raw);
            }
            if let Some(scale) = scale {
                self.scale = scale;
            }
            if let Some(minimum) = minimum {
                self.minimum = Some(minimum);
            }
            previous != (self.raw, self.scale, self.minimum)
        }
    }

    static MAIN_WINDOW_SIZING: Mutex<MainWindowSizing> =
        Mutex::new(MainWindowSizing::for_window(0));

    fn update_main_window_sizing(scale: Option<f32>, minimum: Option<(f32, f32)>) {
        let raw = global_window_roles().main_handle_lock_free();
        let Ok(mut sizing) = MAIN_WINDOW_SIZING.lock() else {
            return;
        };
        if !sizing.update(raw, scale, minimum) || raw == 0 {
            return;
        }
        let Some((logical_w, logical_h)) = sizing.minimum else {
            return;
        };
        let scale = sizing.scale;
        let dpi = (BASE_DPI as f32 * scale).round() as u32;
        let pad = global_window_chrome()
            .main_shadow_margin_phys(dpi)
            .saturating_mul(2);
        let min_w = WindowSpec::physical_length(logical_w, scale).saturating_add(pad);
        let min_h = WindowSpec::physical_length(logical_h, scale).saturating_add(pad);
        let _ = with_x11(|conn| {
            if let Some(win) = conn
                .resolve_main_window()
                .filter(|&win| win == usize_to_ulong(raw))
            {
                conn.set_window_minimum_size(win, min_w, min_h);
            }
        });
    }

    pub(super) fn set_main_window_visual_scale(scale: f32) {
        if scale.is_finite() && scale > 0.0 {
            update_main_window_sizing(Some(scale), None);
        }
    }

    pub(super) fn set_main_window_min_visual_size(logical_w: f32, logical_h: f32) {
        update_main_window_sizing(None, Some((logical_w, logical_h)));
    }

    pub(super) fn clear_main_window_sizing() {
        update_main_window_sizing(None, None);
    }

    pub(super) fn apply_bound_role_chrome(role: WindowRole, raw: usize) {
        let win = usize_to_ulong(raw);
        let _ = with_x11(|conn| {
            if conn.window_rect(win).is_none() {
                return;
            }
            match role {
                WindowRole::Main => {
                    conn.apply_borderless_floating_chrome(win, motif_borderless_hints());
                }
                WindowRole::PinSticker => {
                    conn.set_window_above(win, true);
                    conn.set_window_skip_taskbar_and_pager(win);
                }
                _ => {}
            }
        });
    }

    pub(super) fn set_main_window_topmost(topmost: bool) {
        let _ = with_x11(|conn| {
            if let Some(win) = conn.resolve_main_window() {
                conn.set_window_above(win, topmost);
            }
        });
    }

    pub(super) fn request_managed_hide() -> Option<Box<dyn FnOnce()>> {
        let win = with_x11(|conn| {
            let win = conn.resolve_main_window()?;
            let state = conn.atom("WM_STATE");
            let current = conn.read_u64_prop(win, state, state);
            if current.is_empty() {
                return None;
            }
            let actions = conn.atom("_NET_WM_ALLOWED_ACTIONS");
            let minimize = conn.atom("_NET_WM_ACTION_MINIMIZE");
            if !managed::eligible(
                &current,
                conn.read_u64_prop(win, actions, XA_ATOM)
                    .contains(&ulong_to_u64(minimize)),
                conn.window_has_net_wm_state(win, "_NET_WM_STATE_SKIP_TASKBAR"),
                conn.window_has_net_wm_state(win, "_NET_WM_STATE_SKIP_PAGER"),
            ) {
                return None;
            }
            // Withdrawing the client forces a new management cycle before the next focus request.
            let change = conn.atom("WM_CHANGE_STATE");
            conn.send_root_client_msg(win, change, [managed::ICONIC as _, 0, 0, 0, 0]);
            Some(win)
        })??;
        Some(Box::new(move || {
            let _ = with_x11(|conn| {
                if conn.resolve_main_window() != Some(win) {
                    return;
                }
                let state = conn.atom("WM_STATE");
                if !managed::confirmed(
                    &conn.read_u64_prop(win, state, state),
                    conn.window_has_net_wm_state(win, "_NET_WM_STATE_HIDDEN"),
                ) {
                    conn.unmap_window(win);
                }
            });
        }))
    }

    pub(super) fn set_main_window_visible(visible: bool) -> bool {
        with_x11(|conn| {
            let Some(win) = conn.resolve_main_window() else {
                return false;
            };
            if visible {
                conn.set_window_borderless_motif_hints(win, motif_borderless_hints());
                conn.pre_map_net_wm_state(win, false);
                conn.map_raised(win);
                conn.set_window_skip_taskbar_and_pager(win);
            } else {
                conn.unmap_window(win);
            }
            true
        })
        .unwrap_or(false)
    }

    pub(super) fn bring_main_window_to_front(keep_topmost: bool) {
        let _ = with_x11(|conn| {
            if let Some(win) = conn.resolve_main_window() {
                conn.set_window_borderless_motif_hints(win, motif_borderless_hints());
                conn.pre_map_net_wm_state(win, keep_topmost);
                // Activation already maps and raises the window before requesting focus.
                conn.activate_window(win);
                conn.set_window_skip_taskbar_and_pager(win);
                conn.set_window_above(win, keep_topmost);
            }
        });
    }

    pub(super) fn show_main_window_no_activate(keep_topmost: bool) {
        let _ = with_x11(|conn| {
            if let Some(win) = conn.resolve_main_window() {
                conn.set_window_borderless_motif_hints(win, motif_borderless_hints());
                conn.pre_map_net_wm_state(win, keep_topmost);
                conn.map_raised(win);
                conn.set_window_skip_taskbar_and_pager(win);
                conn.set_window_above(win, keep_topmost);
            }
        });
    }

    pub(super) fn begin_native_window_drag() {
        let _ = with_x11(|conn| {
            let target = conn
                .active_window()
                .filter(|&w| conn.window_pid(w) == Some(std::process::id()))
                .or_else(|| conn.resolve_main_window());
            let Some(win) = target else {
                return;
            };
            let Some((rx, ry)) = conn.query_pointer_root() else {
                return;
            };
            conn.ungrab_pointer();
            let atom = conn.atom("_NET_WM_MOVERESIZE");
            conn.send_root_client_msg(
                win,
                atom,
                [
                    cint_to_clong(rx),
                    cint_to_clong(ry),
                    NET_WM_MOVERESIZE_MOVE,
                    1,
                    1,
                ],
            );
        });
    }

    pub(super) fn begin_native_window_resize(edge: WindowResizeEdge) {
        let _ = with_x11(|conn| {
            let Some(win) = conn.resolve_main_window() else {
                return;
            };
            let Some((rx, ry)) = conn.query_pointer_root() else {
                return;
            };
            conn.ungrab_pointer();
            let atom = conn.atom("_NET_WM_MOVERESIZE");
            let dir = i64_to_clong(x11_moveresize_direction(edge));
            conn.send_root_client_msg(win, atom, [cint_to_clong(rx), cint_to_clong(ry), dir, 1, 1]);
        });
    }

    pub(super) fn main_window_visual_rect() -> Option<ScreenRect> {
        let margin = global_window_chrome().main_shadow_margin_phys(BASE_DPI);
        with_x11(|conn| {
            let (_, outer) = conn.resolve_main_geometry()?;
            Some(outer_to_visual_rect(outer, margin))
        })
        .flatten()
    }

    pub(super) fn move_main_window_visual_to(phys_visual_x: i32, phys_visual_y: i32) -> bool {
        let margin = global_window_chrome().main_shadow_margin_phys(BASE_DPI);
        let (outer_x, outer_y, _, _) =
            visual_to_outer_frame(phys_visual_x, phys_visual_y, 0, 0, margin);
        with_x11(|conn| {
            let Some(win) = conn.resolve_main_window() else {
                return false;
            };
            conn.move_window(win, outer_x, outer_y);
            true
        })
        .unwrap_or(false)
    }

    pub(super) fn apply_main_window_visual_bounds(
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_vis_w: i32,
        phys_vis_h: i32,
        topmost: Option<bool>,
    ) -> bool {
        let margin = global_window_chrome().main_shadow_margin_phys(BASE_DPI);
        let (outer_x, outer_y, outer_w, outer_h) =
            visual_to_outer_frame(phys_vis_x, phys_vis_y, phys_vis_w, phys_vis_h, margin);
        with_x11(|conn| {
            let Some(win) = conn.resolve_main_window() else {
                return false;
            };
            if let Some(top) = topmost {
                conn.set_window_above(win, top);
            }
            conn.move_resize_window(win, outer_x, outer_y, outer_w, outer_h);
            true
        })
        .unwrap_or(false)
    }

    pub(super) fn predict_clamped_visual_origin(
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<ScreenPoint>,
        phys_edge_margin: i32,
    ) -> Option<ScreenPoint> {
        let margin = global_window_chrome().main_shadow_margin_phys(BASE_DPI);
        with_x11(|conn| {
            let preferred = preferred_visual_origin.or_else(|| {
                let (_, outer) = conn.resolve_main_geometry()?;
                let (l, t, _, _) = outer_to_visual_rect(outer, margin);
                Some((l, t))
            })?;
            let areas = conn.query_all_monitor_work_areas();
            let work =
                select_work_area_for_point(&areas, preferred.0, preferred.1).or_else(|| {
                    conn.query_pointer_root()
                        .and_then(|(cx, cy)| select_work_area_for_point(&areas, cx, cy))
                })?;
            Some(clamp_origin_in_work_area(
                work,
                phys_visual_width,
                phys_visual_height,
                preferred,
                phys_edge_margin,
            ))
        })
        .flatten()
    }

    pub(super) fn resize_main_window_clamped(
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<ScreenPoint>,
        phys_edge_margin: i32,
    ) -> Option<ScreenPoint> {
        let origin = predict_clamped_visual_origin(
            phys_visual_width,
            phys_visual_height,
            preferred_visual_origin,
            phys_edge_margin,
        )?;
        if apply_main_window_visual_bounds(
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

    pub(super) fn flush_main_window_paint() {
        let _ = with_x11(|conn| conn.flush());
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn stage_minimum_is_reapplied_after_scale_change_but_not_rebound_to_the_next_window() {
            let mut sizing = MainWindowSizing::for_window(42);
            assert!(sizing.update(42, None, Some((38.0, 58.0))));
            assert!(sizing.update(42, Some(1.5), None));
            assert_eq!(sizing.minimum, Some((38.0, 58.0)));
            assert!(!sizing.update(42, Some(1.5), None));
            assert!(sizing.update(43, Some(2.0), None));
            assert_eq!(sizing.minimum, None);
            assert_eq!(sizing.scale, 2.0);
        }
    }
}

impl WindowFrameBackend for LinuxX11WindowFrameBackend {
    #[cfg(target_os = "linux")]
    fn request_managed_hide(&self) -> Option<Box<dyn FnOnce()>> {
        imp::request_managed_hide()
    }

    fn can_activate_resident_inline(&self, handle: NativeWindowHandle) -> bool {
        // This backend sends requests on a separate X connection. GPUI observes events later.
        matches!(handle, NativeWindowHandle::X11Window(id)
            if id.get() as usize == global_window_roles().main_handle_lock_free())
    }

    fn bind_window_role(&self, role: WindowRole, handle: NativeWindowHandle) {
        let NativeWindowHandle::X11Window(nz) = handle else {
            return;
        };
        if !matches!(role, WindowRole::Main | WindowRole::PinSticker) {
            return;
        }
        let raw = nz.get() as usize;
        // A resident panel keeps its utility type until unbound. Reapplying initial
        // chrome on every summon also clears the current above-state before mapping.
        if role == WindowRole::Main && global_window_roles().main_handle_lock_free() == raw {
            return;
        }
        global_window_roles().register(role, raw);
        #[cfg(target_os = "linux")]
        imp::apply_bound_role_chrome(role, raw);
    }

    fn unbind_window_role(&self, role: WindowRole, expected: Option<NativeWindowHandle>) {
        let exp_raw = match expected {
            None => None,
            Some(NativeWindowHandle::X11Window(nz)) => Some(nz.get() as usize),
            Some(_) => return,
        };
        let unbound = global_window_roles().unbind_role(role, exp_raw);
        #[cfg(target_os = "linux")]
        if role == WindowRole::Main && unbound {
            imp::clear_main_window_sizing();
        }
        #[cfg(not(target_os = "linux"))]
        let _ = unbound;
    }

    fn set_main_window_topmost(&self, topmost: bool) {
        #[cfg(target_os = "linux")]
        imp::set_main_window_topmost(topmost);
        #[cfg(not(target_os = "linux"))]
        {
            let _ = topmost;
        }
    }

    fn set_main_window_visible(&self, visible: bool) -> bool {
        #[cfg(target_os = "linux")]
        {
            imp::set_main_window_visible(visible)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = visible;
            false
        }
    }

    fn set_main_window_capture_protection(&self, enabled: bool) -> bool {
        global_window_chrome().set_desired_capture_protection(enabled);
        false
    }

    fn bring_main_window_to_front(&self, keep_topmost: bool) {
        #[cfg(target_os = "linux")]
        imp::bring_main_window_to_front(keep_topmost);
        #[cfg(not(target_os = "linux"))]
        {
            let _ = keep_topmost;
        }
    }

    fn show_main_window_no_activate(&self, keep_topmost: bool) {
        #[cfg(target_os = "linux")]
        imp::show_main_window_no_activate(keep_topmost);
        #[cfg(not(target_os = "linux"))]
        {
            let _ = keep_topmost;
        }
    }

    fn configure_custom_shadow_window(&self, phys_shadow_margin: i32, phys_corner_radius: i32) {
        global_window_chrome().record_main_chrome(phys_shadow_margin, phys_corner_radius, BASE_DPI);
    }

    fn set_main_window_visual_scale(&self, scale: f32) {
        #[cfg(target_os = "linux")]
        imp::set_main_window_visual_scale(scale);
        #[cfg(not(target_os = "linux"))]
        let _ = scale;
    }

    fn set_main_window_min_visual_size(&self, min_logical_w: f32, min_logical_h: f32) {
        global_window_chrome().set_main_min_visual_size_logical(min_logical_w, min_logical_h);
        #[cfg(target_os = "linux")]
        imp::set_main_window_min_visual_size(min_logical_w, min_logical_h);
    }

    fn begin_native_window_drag(&self) {
        #[cfg(target_os = "linux")]
        imp::begin_native_window_drag();
    }

    fn begin_native_window_resize(&self, edge: WindowResizeEdge) {
        #[cfg(target_os = "linux")]
        imp::begin_native_window_resize(edge);
        #[cfg(not(target_os = "linux"))]
        {
            let _ = edge;
        }
    }

    fn main_window_visual_rect(&self) -> Option<ScreenRect> {
        #[cfg(target_os = "linux")]
        {
            imp::main_window_visual_rect()
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    fn move_main_window_visual_to(&self, phys_visual_x: i32, phys_visual_y: i32) -> bool {
        #[cfg(target_os = "linux")]
        {
            imp::move_main_window_visual_to(phys_visual_x, phys_visual_y)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (phys_visual_x, phys_visual_y);
            false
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
        #[cfg(target_os = "linux")]
        {
            imp::apply_main_window_visual_bounds(
                phys_vis_x, phys_vis_y, phys_vis_w, phys_vis_h, topmost,
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (phys_vis_x, phys_vis_y, phys_vis_w, phys_vis_h, topmost);
            false
        }
    }

    fn predict_clamped_visual_origin(
        &self,
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<ScreenPoint>,
        phys_edge_margin: i32,
    ) -> Option<ScreenPoint> {
        #[cfg(target_os = "linux")]
        {
            imp::predict_clamped_visual_origin(
                phys_visual_width,
                phys_visual_height,
                preferred_visual_origin,
                phys_edge_margin,
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (
                phys_visual_width,
                phys_visual_height,
                preferred_visual_origin,
                phys_edge_margin,
            );
            None
        }
    }

    fn resize_main_window_clamped(
        &self,
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<ScreenPoint>,
        phys_edge_margin: i32,
    ) -> Option<ScreenPoint> {
        #[cfg(target_os = "linux")]
        {
            imp::resize_main_window_clamped(
                phys_visual_width,
                phys_visual_height,
                preferred_visual_origin,
                phys_edge_margin,
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (
                phys_visual_width,
                phys_visual_height,
                preferred_visual_origin,
                phys_edge_margin,
            );
            None
        }
    }

    fn flush_main_window_paint(&self) {
        #[cfg(target_os = "linux")]
        imp::flush_main_window_paint();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_hide_requires_a_skipped_minimizable_client_and_both_hidden_receipts() {
        for mask in 0..8 {
            assert_eq!(
                managed::eligible(&[1, 0], mask & 1 != 0, mask & 2 != 0, mask & 4 != 0),
                mask == 7
            );
        }
        for state in [&[][..], &[1], &[0, 0], &[1, 0, 0], &[3, 0]] {
            assert!(!managed::eligible(state, true, true, true));
        }
        assert!(managed::confirmed(&[3, 0], true));
        assert!(!managed::confirmed(&[3, 0], false));
        assert!(!managed::confirmed(&[1, 0], true));
        assert!(!managed::confirmed(&[], true));
    }

    #[test]
    fn moveresize_directions_workarea_quads_and_visual_frame_conversion_roundtrip() {
        assert_eq!(x11_moveresize_direction(WindowResizeEdge::TopLeft), 0);
        assert_eq!(x11_moveresize_direction(WindowResizeEdge::BottomRight), 4);
        assert_eq!(x11_moveresize_direction(WindowResizeEdge::Left), 7);

        assert_eq!(
            parse_net_workarea_quads(&[0, 32, 1920, 1048, 0, 0, 0, 0]),
            vec![(0, 32, 1920, 1080)]
        );

        let (ox, oy, ow, oh) = visual_to_outer_frame(100, 200, 420, 560, 16);
        assert_eq!((ox, oy, ow, oh), (84, 184, 452, 592));
        assert_eq!(
            outer_to_visual_rect((ox, oy, ox + ow, oy + oh), 16),
            (100, 200, 520, 760)
        );
    }

    #[test]
    fn chrome_metrics_and_role_reset_update_shared_model_state() {
        let backend = LinuxX11WindowFrameBackend::new();
        backend.configure_custom_shadow_window(0, 14);
        assert_eq!(global_window_chrome().main_shadow_margin_phys(BASE_DPI), 0);
        assert_eq!(global_window_chrome().main_corner_radius_phys(BASE_DPI), 14);
        assert!(!backend.set_main_window_capture_protection(true));
        assert!(global_window_chrome().desired_capture_protection());
        assert!(!backend.begin_atomic_window_transition(0, 0, 400, 500, false));

        if let Some(h) = NativeWindowHandle::from_x11_window(0xABCD) {
            backend.bind_window_role(WindowRole::Main, h);
            assert_eq!(global_window_roles().get(WindowRole::Main), 0xABCD);
            assert!(backend.can_activate_resident_inline(h));
            if let Some(other) = NativeWindowHandle::from_x11_window(0xABCE) {
                assert!(!backend.can_activate_resident_inline(other));
            }
            backend.unbind_window_role(WindowRole::Main, Some(h));
            assert!(!backend.can_activate_resident_inline(h));
            assert_eq!(global_window_roles().get(WindowRole::Main), 0);
        }
        assert_eq!(motif_borderless_hints(), [2, 0, 0, 0, 0]);
    }
}
