//! Linux X11 / EWMH [`WindowBackend`] implementation.
//!
//! Coordinates the mutually exclusive [`WindowRoleRegistry`] across Main, HoverPreview,
//! TrayMenu, and PinSticker roles, applies EWMH `_NET_WM_STATE_ABOVE` /
//! `_NET_WM_STATE_SKIP_TASKBAR` / `_NET_WM_STATE_SKIP_PAGER` and `_NET_WM_MOVERESIZE`
//! client messages, and activates windows cleanly via `XMapRaised` + `_NET_ACTIVE_WINDOW`.

use clipboardx_platform_shared::{
    HoverPopupPlacement, ScreenPoint, ScreenRect, WindowBackend, WindowResizeEdge,
};

use crate::LinuxBackend;

#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) use imp::with_own_x11_window;

#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) mod imp {
    use std::ffi::c_ulong;
    use std::sync::Mutex;

    use clipboardx_platform_shared::{
        HoverPopupPlacement, ScreenPoint, ScreenRect, WindowResizeEdge, WindowRole,
        WindowRoleRegistry, clamp_origin_in_work_area, compute_hover_popup_layout,
        compute_transient_popup_origin, point_in_rect, select_work_area_for_point,
        x11_moveresize_direction,
    };

    use crate::display::query_all_monitor_work_areas;
    use crate::x11_dl::{
        NET_WM_MOVERESIZE_MOVE, SharedX11Conn, XA_WINDOW, cint_to_clong, i64_to_clong,
        u64_to_ulong, ulong_to_usize, usize_to_ulong, with_x11,
    };

    static WINDOW_ROLES: WindowRoleRegistry = WindowRoleRegistry::new();
    static HOVER_CARD_RECT_PHYS: Mutex<Option<ScreenRect>> = Mutex::new(None);

    /// Returns `true` when ClipboardX's own GPUI windows are backed by X11 and can be queried
    /// or managed via EWMH. Matches `gpui-pre-linux`'s backend selection: GPUI uses native
    /// Wayland (`wl_surface`, never present in XWayland's `_NET_CLIENT_LIST`) iff
    /// `WAYLAND_DISPLAY` is set and non-empty, regardless of `XDG_SESSION_TYPE`.
    pub(crate) fn should_use_x11_own_window_bridge(wayland_display: Option<&str>) -> bool {
        wayland_display.is_none_or(str::is_empty)
    }

    /// Runs `f` against `SharedX11Conn` only when ClipboardX's own windows live on X11.
    pub(crate) fn with_own_x11_window<R>(f: impl FnOnce(&mut SharedX11Conn) -> R) -> Option<R> {
        let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
        if !should_use_x11_own_window_bridge(wayland_display.as_deref()) {
            return None;
        }
        with_x11(f)
    }

    fn find_own_window_for_role(conn: &mut SharedX11Conn, role: WindowRole) -> Option<c_ulong> {
        let self_pid = std::process::id();
        if let Some(active) = conn.active_window()
            && conn.window_pid(active) == Some(self_pid)
            && !WINDOW_ROLES.is_reserved_for_other_role(ulong_to_usize(active), role)
        {
            return Some(active);
        }
        let client_list_atom = conn.atom("_NET_CLIENT_LIST");
        let clients = conn.read_u64_prop(conn.root(), client_list_atom, XA_WINDOW);
        for &raw in clients.iter().rev() {
            let win = u64_to_ulong(raw);
            if win != 0
                && conn.window_pid(win) == Some(self_pid)
                && !WINDOW_ROLES.is_reserved_for_other_role(ulong_to_usize(win), role)
            {
                return Some(win);
            }
        }
        None
    }

    pub(crate) fn resolve_role(conn: &mut SharedX11Conn, role: WindowRole) -> Option<c_ulong> {
        let cached = usize_to_ulong(WINDOW_ROLES.get(role));
        if cached != 0 && conn.window_rect(cached).is_some() {
            return Some(cached);
        }
        if role == WindowRole::Main
            && let Some(found) = find_own_window_for_role(conn, role)
        {
            WINDOW_ROLES.register(role, ulong_to_usize(found));
            return Some(found);
        }
        None
    }

    pub(super) fn remember_own_window_hwnd() {
        let _ = with_own_x11_window(|conn| {
            if let Some(win) = find_own_window_for_role(conn, WindowRole::Main) {
                WINDOW_ROLES.register(WindowRole::Main, ulong_to_usize(win));
            }
        });
    }

    pub(super) fn reset_own_window_hwnd() {
        WINDOW_ROLES.unregister(WindowRole::Main);
    }

    pub(super) fn register_hover_preview_hwnd() {
        let _ = with_own_x11_window(|conn| {
            if let Some(win) = find_own_window_for_role(conn, WindowRole::HoverPreview) {
                WINDOW_ROLES.register(WindowRole::HoverPreview, ulong_to_usize(win));
                conn.set_window_skip_taskbar_and_pager(win);
            }
        });
    }

    pub(super) fn reset_hover_preview_popup_hwnd() {
        WINDOW_ROLES.unregister(WindowRole::HoverPreview);
        if let Ok(mut guard) = HOVER_CARD_RECT_PHYS.lock() {
            *guard = None;
        }
    }

    pub(super) fn register_tray_popup_hwnd() {
        let _ = with_own_x11_window(|conn| {
            if let Some(win) = find_own_window_for_role(conn, WindowRole::TrayMenu) {
                WINDOW_ROLES.register(WindowRole::TrayMenu, ulong_to_usize(win));
                conn.set_window_skip_taskbar_and_pager(win);
            }
        });
    }

    pub(super) fn reset_transient_popup_hwnd() {
        WINDOW_ROLES.unregister(WindowRole::TrayMenu);
    }

    pub(super) fn set_own_window_topmost(topmost: bool) {
        let _ = with_own_x11_window(|conn| {
            if let Some(win) = resolve_role(conn, WindowRole::Main) {
                conn.set_window_above(win, topmost);
            }
        });
    }

    pub(super) fn bring_own_window_to_front(keep_topmost: bool) {
        let _ = with_own_x11_window(|conn| {
            if let Some(win) = resolve_role(conn, WindowRole::Main) {
                conn.set_window_above(win, keep_topmost);
                conn.activate_window(win);
            }
        });
    }

    pub(super) fn configure_transient_popup_window(
        phys_anchor_x: i32,
        phys_anchor_y: i32,
        phys_visual_w: i32,
        phys_visual_h: i32,
        phys_shadow_margin: i32,
    ) {
        let _ = with_own_x11_window(|conn| {
            let Some(win) = resolve_role(conn, WindowRole::TrayMenu) else {
                return;
            };
            let areas = query_all_monitor_work_areas(conn);
            let work = select_work_area_for_point(&areas, phys_anchor_x, phys_anchor_y)
                .or_else(|| {
                    conn.query_pointer_root()
                        .and_then(|(cx, cy, _)| select_work_area_for_point(&areas, cx, cy))
                })
                .unwrap_or((0, 0, 1920, 1080));
            let (x, y) = compute_transient_popup_origin(
                phys_anchor_x,
                phys_anchor_y,
                phys_visual_w,
                phys_visual_h,
                work,
                phys_shadow_margin.max(8),
            );
            conn.set_window_above(win, true);
            conn.set_window_skip_taskbar_and_pager(win);
            conn.move_resize_window(win, x, y, phys_visual_w, phys_visual_h);
            conn.map_raised(win);
            conn.activate_window(win);
        });
    }

    pub(super) fn configure_pin_sticker_window() {
        let _ = with_own_x11_window(|conn| {
            if let Some(win) = find_own_window_for_role(conn, WindowRole::PinSticker) {
                WINDOW_ROLES.register_with_liveness(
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
        let _ = with_own_x11_window(|conn| {
            let Some(win) = resolve_role(conn, WindowRole::Main) else {
                return;
            };
            let Some((rx, ry, _)) = conn.query_pointer_root() else {
                return;
            };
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
        let _ = with_own_x11_window(|conn| {
            let Some(win) = resolve_role(conn, WindowRole::Main) else {
                return;
            };
            let Some((rx, ry, _)) = conn.query_pointer_root() else {
                return;
            };
            let atom = conn.atom("_NET_WM_MOVERESIZE");
            let dir = i64_to_clong(x11_moveresize_direction(edge));
            conn.send_root_client_msg(win, atom, [cint_to_clong(rx), cint_to_clong(ry), dir, 1, 1]);
        });
    }

    pub(super) fn own_window_visual_rect() -> Option<ScreenRect> {
        with_own_x11_window(|conn| {
            let win = resolve_role(conn, WindowRole::Main)?;
            conn.window_rect(win)
        })
        .flatten()
    }

    pub(super) fn move_own_window_visual_to(phys_visual_x: i32, phys_visual_y: i32) -> bool {
        with_own_x11_window(|conn| {
            let Some(win) = resolve_role(conn, WindowRole::Main) else {
                return false;
            };
            conn.move_window(win, phys_visual_x, phys_visual_y);
            true
        })
        .unwrap_or(false)
    }

    pub(super) fn apply_own_window_visual_bounds(
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_vis_w: i32,
        phys_vis_h: i32,
        topmost: Option<bool>,
    ) -> bool {
        with_own_x11_window(|conn| {
            let Some(win) = resolve_role(conn, WindowRole::Main) else {
                return false;
            };
            if let Some(top) = topmost {
                conn.set_window_above(win, top);
            }
            conn.move_resize_window(win, phys_vis_x, phys_vis_y, phys_vis_w, phys_vis_h);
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
        with_own_x11_window(|conn| {
            let preferred = preferred_visual_origin.or_else(|| {
                let win = resolve_role(conn, WindowRole::Main)?;
                let (l, t, _, _) = conn.window_rect(win)?;
                Some((l, t))
            })?;
            let areas = query_all_monitor_work_areas(conn);
            let work =
                select_work_area_for_point(&areas, preferred.0, preferred.1).or_else(|| {
                    conn.query_pointer_root()
                        .and_then(|(cx, cy, _)| select_work_area_for_point(&areas, cx, cy))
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

    pub(super) fn resize_own_window_clamped(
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
        if apply_own_window_visual_bounds(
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

    pub(super) fn position_hover_preview_popup(placement: HoverPopupPlacement) -> bool {
        with_own_x11_window(|conn| {
            let Some(main_win) = resolve_role(conn, WindowRole::Main) else {
                return true;
            };
            let Some(main_rect) = conn.window_rect(main_win) else {
                return true;
            };
            let areas = query_all_monitor_work_areas(conn);
            let work = select_work_area_for_point(
                &areas,
                main_rect.0 + (main_rect.2 - main_rect.0) / 2,
                main_rect.1 + (main_rect.3 - main_rect.1) / 2,
            )
            .unwrap_or((0, 0, 1920, 1080));
            let ((canvas_x, canvas_y), on_left, card_rect) =
                compute_hover_popup_layout(main_rect, work, placement);
            if let Ok(mut guard) = HOVER_CARD_RECT_PHYS.lock() {
                *guard = Some(card_rect);
            }
            if let Some(win) = resolve_role(conn, WindowRole::HoverPreview) {
                conn.set_window_above(win, true);
                conn.set_window_skip_taskbar_and_pager(win);
                conn.move_resize_window(
                    win,
                    canvas_x,
                    canvas_y,
                    placement.phys_canvas_w,
                    placement.phys_canvas_h,
                );
                conn.map_raised(win);
            }
            on_left
        })
        .unwrap_or(true)
    }

    pub(super) fn hide_hover_preview_popup() {
        restore_main_window_focus_from_hover_preview();
        if let Ok(mut guard) = HOVER_CARD_RECT_PHYS.lock() {
            *guard = None;
        }
        let _ = with_own_x11_window(|conn| {
            if let Some(win) = resolve_role(conn, WindowRole::HoverPreview) {
                conn.unmap_window(win);
            }
        });
    }

    pub(super) fn activate_hover_preview_popup() {
        let _ = with_own_x11_window(|conn| {
            let Some(active) = conn.active_window() else {
                return;
            };
            if conn.window_pid(active) != Some(std::process::id()) {
                return;
            }
            if let Some(win) = resolve_role(conn, WindowRole::HoverPreview) {
                conn.activate_window(win);
            }
        });
    }

    pub(super) fn restore_main_window_focus_from_hover_preview() {
        let preview = usize_to_ulong(WINDOW_ROLES.get(WindowRole::HoverPreview));
        if preview == 0 {
            return;
        }
        let _ = with_own_x11_window(|conn| {
            if conn.active_window() == Some(preview)
                && let Some(main) = resolve_role(conn, WindowRole::Main)
            {
                conn.activate_window(main);
            }
        });
    }

    pub(super) fn is_cursor_over_own_window() -> Option<bool> {
        with_own_x11_window(|conn| {
            let win = resolve_role(conn, WindowRole::Main)?;
            let rect = conn.window_rect(win)?;
            let (cx, cy, _) = conn.query_pointer_root()?;
            Some(point_in_rect(rect, cx, cy))
        })
        .flatten()
    }

    pub(super) fn is_cursor_over_hover_preview() -> Option<bool> {
        let cached_card = HOVER_CARD_RECT_PHYS.lock().ok().and_then(|g| *g);
        with_own_x11_window(|conn| {
            let (cx, cy, _) = conn.query_pointer_root()?;
            if let Some(rect) = cached_card {
                return Some(point_in_rect(rect, cx, cy));
            }
            let win = resolve_role(conn, WindowRole::HoverPreview)?;
            let rect = conn.window_rect(win)?;
            Some(point_in_rect(rect, cx, cy))
        })
        .flatten()
    }
}

impl WindowBackend for LinuxBackend {
    fn remember_own_window_hwnd() {
        #[cfg(all(unix, not(target_os = "macos")))]
        imp::remember_own_window_hwnd();
    }

    fn reset_own_window_hwnd() {
        #[cfg(all(unix, not(target_os = "macos")))]
        imp::reset_own_window_hwnd();
    }

    fn register_hover_preview_hwnd() {
        #[cfg(all(unix, not(target_os = "macos")))]
        imp::register_hover_preview_hwnd();
    }

    fn reset_hover_preview_popup_hwnd() {
        #[cfg(all(unix, not(target_os = "macos")))]
        imp::reset_hover_preview_popup_hwnd();
    }

    fn register_tray_popup_hwnd() {
        #[cfg(all(unix, not(target_os = "macos")))]
        imp::register_tray_popup_hwnd();
    }

    fn reset_transient_popup_hwnd() {
        #[cfg(all(unix, not(target_os = "macos")))]
        imp::reset_transient_popup_hwnd();
    }

    fn set_own_window_topmost(topmost: bool) {
        #[cfg(all(unix, not(target_os = "macos")))]
        imp::set_own_window_topmost(topmost);
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = topmost;
        }
    }

    fn set_own_window_capture_protection(enabled: bool) -> bool {
        let _ = enabled;
        false
    }

    fn bring_own_window_to_front(keep_topmost: bool) {
        #[cfg(all(unix, not(target_os = "macos")))]
        imp::bring_own_window_to_front(keep_topmost);
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = keep_topmost;
        }
    }

    fn configure_custom_shadow_window(phys_shadow_margin: i32, phys_corner_radius: i32) {
        let _ = (phys_shadow_margin, phys_corner_radius);
    }

    fn configure_transient_popup_window(
        phys_anchor_x: i32,
        phys_anchor_y: i32,
        phys_visual_w: i32,
        phys_visual_h: i32,
        phys_shadow_margin: i32,
    ) {
        #[cfg(all(unix, not(target_os = "macos")))]
        imp::configure_transient_popup_window(
            phys_anchor_x,
            phys_anchor_y,
            phys_visual_w,
            phys_visual_h,
            phys_shadow_margin,
        );
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = (
                phys_anchor_x,
                phys_anchor_y,
                phys_visual_w,
                phys_visual_h,
                phys_shadow_margin,
            );
        }
    }

    fn configure_pin_sticker_window() {
        #[cfg(all(unix, not(target_os = "macos")))]
        imp::configure_pin_sticker_window();
    }

    fn begin_native_window_drag() {
        #[cfg(all(unix, not(target_os = "macos")))]
        imp::begin_native_window_drag();
    }

    fn begin_native_window_resize(edge: WindowResizeEdge) {
        #[cfg(all(unix, not(target_os = "macos")))]
        imp::begin_native_window_resize(edge);
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = edge;
        }
    }

    fn own_window_visual_rect() -> Option<ScreenRect> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::own_window_visual_rect()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            None
        }
    }

    fn own_window_visual_origin() -> Option<ScreenPoint> {
        Self::own_window_visual_rect().map(|(l, t, _, _)| (l, t))
    }

    fn move_own_window_visual_to(phys_visual_x: i32, phys_visual_y: i32) -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::move_own_window_visual_to(phys_visual_x, phys_visual_y)
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = (phys_visual_x, phys_visual_y);
            false
        }
    }

    fn apply_own_window_visual_bounds(
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_vis_w: i32,
        phys_vis_h: i32,
        topmost: Option<bool>,
    ) -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::apply_own_window_visual_bounds(
                phys_vis_x, phys_vis_y, phys_vis_w, phys_vis_h, topmost,
            )
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = (phys_vis_x, phys_vis_y, phys_vis_w, phys_vis_h, topmost);
            false
        }
    }

    fn predict_clamped_visual_origin(
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<ScreenPoint>,
        phys_edge_margin: i32,
    ) -> Option<ScreenPoint> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::predict_clamped_visual_origin(
                phys_visual_width,
                phys_visual_height,
                preferred_visual_origin,
                phys_edge_margin,
            )
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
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

    fn resize_own_window_clamped(
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<ScreenPoint>,
        phys_edge_margin: i32,
    ) -> Option<ScreenPoint> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::resize_own_window_clamped(
                phys_visual_width,
                phys_visual_height,
                preferred_visual_origin,
                phys_edge_margin,
            )
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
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

    fn flush_own_window_paint() {}

    fn begin_atomic_window_transition(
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

    fn finish_atomic_window_transition(wait_vsync: bool) {
        let _ = wait_vsync;
    }

    fn position_hover_preview_popup(placement: HoverPopupPlacement) -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::position_hover_preview_popup(placement)
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = placement;
            true
        }
    }

    fn hide_hover_preview_popup() {
        #[cfg(all(unix, not(target_os = "macos")))]
        imp::hide_hover_preview_popup();
    }

    fn activate_hover_preview_popup() {
        #[cfg(all(unix, not(target_os = "macos")))]
        imp::activate_hover_preview_popup();
    }

    fn restore_main_window_focus_from_hover_preview() {
        #[cfg(all(unix, not(target_os = "macos")))]
        imp::restore_main_window_focus_from_hover_preview();
    }

    fn is_cursor_over_own_window() -> Option<bool> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::is_cursor_over_own_window()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            None
        }
    }

    fn is_cursor_over_hover_preview() -> Option<bool> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::is_cursor_over_hover_preview()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            None
        }
    }
}

#[cfg(all(test, unix, not(target_os = "macos")))]
mod tests {
    use super::imp::should_use_x11_own_window_bridge;

    #[test]
    fn x11_own_window_bridge_matches_gpui_wayland_backend_selection() {
        // Native Wayland sessions (non-empty WAYLAND_DISPLAY): GPUI opens wl_surface windows.
        assert!(!should_use_x11_own_window_bridge(Some("wayland-0")));
        assert!(!should_use_x11_own_window_bridge(Some("wayland-1")));
        // Pure X11 or XWayland-forced launches (WAYLAND_DISPLAY unset or empty, even when
        // XDG_SESSION_TYPE=wayland): GPUI opens X11 windows that require EWMH management.
        assert!(should_use_x11_own_window_bridge(None));
        assert!(should_use_x11_own_window_bridge(Some("")));
    }
}
