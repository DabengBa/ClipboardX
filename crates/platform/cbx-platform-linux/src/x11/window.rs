//! Linux X11 / EWMH [`WindowFrameBackend`] implementation.
//!
//! Manages the main floating panel and pin-sticker windows via EWMH `_NET_ACTIVE_WINDOW`,
//! `_NET_WM_PID`, `_NET_WM_STATE_ABOVE`, `_NET_WM_STATE_SKIP_TASKBAR`, `_NET_WM_STATE_SKIP_PAGER`,
//! `_NET_WM_MOVERESIZE`, `XMapRaised`, `XUnmapWindow`, and `XMoveResizeWindow`, coordinating
//! handles and chrome metrics through `cbx_model::{global_window_roles, global_window_chrome}`.

use cbx_model::{
    BASE_DPI, ScreenPoint, ScreenRect, WindowResizeEdge, WindowRole, global_window_chrome,
    global_window_roles,
};
use cbx_platform_shared::WindowFrameBackend;
pub use cbx_platform_shared::{parse_net_workarea_quads, x11_moveresize_direction};

/// Isolated Linux X11 window framing, visibility, topmost, and move/resize backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxX11WindowFrameBackend;

impl LinuxX11WindowFrameBackend {
    pub const fn new() -> Self {
        Self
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
    use cbx_model::{
        BASE_DPI, ScreenPoint, ScreenRect, WindowResizeEdge, WindowRole, clamp_origin_in_work_area,
        global_window_chrome, global_window_roles, select_work_area_for_point,
    };

    use super::{
        motif_borderless_hints, outer_to_visual_rect, visual_to_outer_frame,
        x11_moveresize_direction,
    };
    use crate::ffi::x11::{
        NET_WM_MOVERESIZE_MOVE, cint_to_clong, i64_to_clong, ulong_to_usize, usize_to_ulong,
        with_x11,
    };

    pub(super) fn remember_main_window() {
        let _ = with_x11(|conn| {
            if let Some(win) = conn.find_own_window_for_role(WindowRole::Main) {
                global_window_roles().register(WindowRole::Main, ulong_to_usize(win));
                conn.apply_borderless_floating_chrome(win, motif_borderless_hints());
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
                conn.map_raised(win);
                conn.set_window_skip_taskbar_and_pager(win);
                conn.set_window_above(win, keep_topmost);
                conn.activate_window(win);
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

    pub(super) fn configure_pin_sticker_window() {
        let _ = with_x11(|conn| {
            if let Some(win) = conn.find_own_window_for_role(WindowRole::PinSticker) {
                global_window_roles().register_with_liveness(
                    WindowRole::PinSticker,
                    ulong_to_usize(win),
                    |h| conn.window_rect(usize_to_ulong(h)).is_some(),
                );
                conn.set_window_above(win, true);
                conn.set_window_skip_taskbar_and_pager(win);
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
            let win = conn.resolve_main_window()?;
            let outer = conn.window_rect(win)?;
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
                let win = conn.resolve_main_window()?;
                let outer = conn.window_rect(win)?;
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
}

impl WindowFrameBackend for LinuxX11WindowFrameBackend {
    fn remember_main_window(&self) {
        #[cfg(target_os = "linux")]
        imp::remember_main_window();
    }

    fn reset_main_window(&self) {
        global_window_roles().unregister(WindowRole::Main);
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

    fn configure_pin_sticker_window(&self) {
        #[cfg(target_os = "linux")]
        imp::configure_pin_sticker_window();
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

        global_window_roles().register(WindowRole::Main, 0xABCD);
        backend.reset_main_window();
        assert_eq!(global_window_roles().get(WindowRole::Main), 0);
        assert_eq!(motif_borderless_hints(), [2, 0, 0, 0, 0]);
    }
}
