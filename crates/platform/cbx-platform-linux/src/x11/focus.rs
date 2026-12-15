//! Linux X11 / EWMH [`WindowFocusBackend`] implementation.
//!
//! Tracks active external applications (`_NET_ACTIVE_WINDOW`, `WM_CLASS`, `_NET_WM_NAME`,
//! `_NET_CLIENT_LIST`, `_NET_WM_STATE_FULLSCREEN`), verifies and restores foreground focus
//! (`_NET_ACTIVE_WINDOW` + `XSetInputFocus`), and positions/hit-tests the hover-preview and
//! tray popups via `cbx_model::{global_window_roles, global_window_chrome}`.

use cbx_model::{
    ActiveWindowInfo, ForegroundWindowToken, HoverPopupPlacement, PlatformError, ScreenRect,
    WindowRole, global_window_chrome, global_window_roles,
};
use cbx_platform_shared::WindowFocusBackend;
pub use cbx_platform_shared::{parse_net_workarea_quads, parse_wm_class_bytes};

/// Isolated Linux X11 foreground focus tracking and auxiliary popup coordination backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxX11WindowFocusBackend;

impl LinuxX11WindowFocusBackend {
    pub const fn new() -> Self {
        Self
    }
}

/// Validates an X11 `restore_foreground_window` / `is_foreground_window` token so zero or negative
/// XID tokens fail fast with [`PlatformError::Window`] consistently with Windows and macOS instead
/// of silently returning `Ok(())` or casting negative values into large XIDs.
pub fn validate_x11_restore_token(token: ForegroundWindowToken) -> Result<usize, PlatformError> {
    if token.0 <= 0 {
        return Err(PlatformError::Window(
            "invalid non-positive X11 target window token".to_owned(),
        ));
    }
    Ok(token.0 as usize)
}

/// Expands visual transient popup coordinates `(x, y, w, h)` by `shadow_margin` into outer X11
/// window bounds matching Windows and macOS popup chrome geometry (`min_edge >= 24`).
pub const fn compute_x11_transient_popup_outer_frame(
    phys_vis_x: i32,
    phys_vis_y: i32,
    phys_vis_w: i32,
    phys_vis_h: i32,
    phys_shadow_margin: i32,
) -> (i32, i32, i32, i32) {
    let pad = if phys_shadow_margin > 0 {
        phys_shadow_margin
    } else {
        0
    };
    let vis_w = if phys_vis_w > 24 { phys_vis_w } else { 24 };
    let vis_h = if phys_vis_h > 24 { phys_vis_h } else { 24 };
    let pad2 = pad.saturating_mul(2);
    (
        phys_vis_x.saturating_sub(pad),
        phys_vis_y.saturating_sub(pad),
        vis_w.saturating_add(pad2),
        vis_h.saturating_add(pad2),
    )
}

/// Resolves canonical `(app_name, app_id)` from `WM_CLASS` and `/proc/<pid>/comm`.
pub fn resolve_x11_app_identity(
    instance: Option<String>,
    class_name: Option<String>,
    proc_comm: Option<String>,
) -> (Option<String>, Option<String>) {
    let app_name = class_name
        .or_else(|| proc_comm.clone())
        .or_else(|| instance.clone());
    let app_id = instance.or(proc_comm);
    (app_name, app_id)
}

/// Combines EWMH `_NET_ACTIVE_WINDOW` ownership and X11 keyboard input focus ownership to
/// determine whether this process currently holds X11 foreground focus.
pub const fn is_own_x11_foreground_match(active_is_own: bool, input_focus_is_own: bool) -> bool {
    active_is_own || input_focus_is_own
}

#[cfg(target_os = "linux")]
mod imp {
    use std::collections::BTreeSet;
    use std::ffi::c_ulong;

    use cbx_model::{
        ActiveWindowInfo, BASE_DPI, ForegroundWindowToken, HoverPopupPlacement, PlatformError,
        RoundedBox, WindowRole, compute_hover_popup_layout, compute_transient_popup_origin,
        global_window_chrome, global_window_roles, point_in_rect, rect_covers_display,
        select_work_area_for_point,
    };

    use super::{
        compute_x11_transient_popup_outer_frame, parse_wm_class_bytes, resolve_x11_app_identity,
        validate_x11_restore_token,
    };
    use crate::ffi::x11::{XA_WINDOW, u64_to_ulong, ulong_to_usize, usize_to_ulong, with_x11};

    fn read_proc_comm(pid: u32) -> Option<String> {
        let raw = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }

    pub(super) fn query_active_window_info() -> ActiveWindowInfo {
        with_x11(|conn| {
            let Some(win) = conn.active_window() else {
                return ActiveWindowInfo::default();
            };
            let wm_class_atom = conn.atom("WM_CLASS");
            let (instance, class_name) =
                parse_wm_class_bytes(&conn.read_bytes_prop(win, wm_class_atom));
            let proc_comm = conn.window_pid(win).and_then(read_proc_comm);
            let (app_name, app_id) = resolve_x11_app_identity(instance, class_name, proc_comm);
            let window_title = conn.read_window_title(win);
            ActiveWindowInfo {
                app_name,
                app_id,
                window_title,
            }
        })
        .unwrap_or_default()
    }

    pub(super) fn capture_foreground_window() -> Option<ForegroundWindowToken> {
        with_x11(|conn| {
            let win = conn.active_window()?;
            let raw = ulong_to_usize(win);
            if conn.window_pid(win) == Some(std::process::id())
                || global_window_roles().role_of(raw).is_some()
            {
                return None;
            }
            Some(ForegroundWindowToken(raw as isize))
        })
        .flatten()
    }

    pub(super) fn restore_foreground_window(
        token: ForegroundWindowToken,
    ) -> Result<(), PlatformError> {
        let raw = validate_x11_restore_token(token)?;
        let win = usize_to_ulong(raw);
        let outcome = with_x11(|conn| {
            if conn.window_rect(win).is_none() {
                return Err(PlatformError::Window(
                    "target X11 window no longer exists".to_owned(),
                ));
            }
            conn.activate_window(win);
            Ok(())
        });
        match outcome {
            Some(res) => res,
            None => Err(PlatformError::Unsupported(
                "X11 display unavailable for focus restoration".to_owned(),
            )),
        }
    }

    pub(super) fn is_foreground_window(token: ForegroundWindowToken) -> bool {
        let Ok(raw) = validate_x11_restore_token(token) else {
            return false;
        };
        let target = usize_to_ulong(raw);
        with_x11(|conn| conn.active_window() == Some(target)).unwrap_or(false)
    }

    pub(super) fn is_own_process_foreground() -> bool {
        with_x11(|conn| {
            let self_pid = std::process::id();
            let is_own = |conn: &mut crate::ffi::x11_conn::X11Conn, win: c_ulong| {
                conn.window_pid(win) == Some(self_pid)
                    || global_window_roles().role_of(ulong_to_usize(win)).is_some()
            };
            let active_is_own = conn.active_window().is_some_and(|w| is_own(conn, w));
            let focus_is_own =
                !active_is_own && conn.input_focus_window().is_some_and(|w| is_own(conn, w));
            super::is_own_x11_foreground_match(active_is_own, focus_is_own)
        })
        .unwrap_or(false)
    }

    pub(super) fn list_running_desktop_apps() -> Vec<String> {
        with_x11(|conn| {
            let self_pid = std::process::id();
            let client_list_atom = conn.atom("_NET_CLIENT_LIST");
            let wm_class_atom = conn.atom("WM_CLASS");
            let clients = conn.read_u64_prop(conn.root(), client_list_atom, XA_WINDOW);
            let mut names = BTreeSet::new();
            for raw in clients {
                let win = u64_to_ulong(raw);
                if win == 0 || conn.window_pid(win) == Some(self_pid) {
                    continue;
                }
                let (instance, class_name) =
                    parse_wm_class_bytes(&conn.read_bytes_prop(win, wm_class_atom));
                let label = class_name
                    .or_else(|| conn.window_pid(win).and_then(read_proc_comm))
                    .or(instance);
                if let Some(name) = label
                    && !name.eq_ignore_ascii_case("clipboardx")
                    && !name.eq_ignore_ascii_case("clipboardx-app")
                {
                    names.insert(name);
                }
            }
            names.into_iter().collect()
        })
        .unwrap_or_default()
    }

    pub(super) fn is_fullscreen_app_active() -> bool {
        with_x11(|conn| {
            let Some(win) = conn.active_window() else {
                return false;
            };
            if conn.window_pid(win) == Some(std::process::id())
                || global_window_roles().role_of(ulong_to_usize(win)).is_some()
            {
                return false;
            }
            if conn.window_has_net_wm_state(win, "_NET_WM_STATE_FULLSCREEN") {
                return true;
            }
            let Some(win_rect) = conn.window_rect(win) else {
                return false;
            };
            if let Some(monitors) = conn.query_xrandr_displays() {
                return monitors
                    .into_iter()
                    .any(|mon| rect_covers_display(win_rect, mon, 2));
            }
            if let Some((w, h)) = conn.default_screen_dimensions() {
                return rect_covers_display(win_rect, (0, 0, w, h), 2);
            }
            false
        })
        .unwrap_or(false)
    }

    pub(super) fn register_hover_preview_window() {
        let _ = with_x11(|conn| {
            if let Some(win) = conn.find_own_window_for_role(WindowRole::HoverPreview) {
                global_window_roles().register(WindowRole::HoverPreview, ulong_to_usize(win));
                conn.set_window_skip_taskbar_and_pager(win);
            }
        });
    }

    pub(super) fn register_tray_popup_window() {
        let _ = with_x11(|conn| {
            if let Some(win) = conn.find_own_window_for_role(WindowRole::TrayMenu) {
                global_window_roles().register(WindowRole::TrayMenu, ulong_to_usize(win));
                conn.set_window_skip_taskbar_and_pager(win);
            }
        });
    }

    fn resolve_or_register_tray_popup(
        conn: &mut crate::ffi::x11_conn::X11Conn,
    ) -> Option<std::ffi::c_ulong> {
        if let Some(win) = conn.resolve_role_window(WindowRole::TrayMenu) {
            return Some(win);
        }
        let win = conn.find_own_window_for_role(WindowRole::TrayMenu)?;
        global_window_roles().register(WindowRole::TrayMenu, ulong_to_usize(win));
        Some(win)
    }

    pub(super) fn configure_transient_popup_window(
        phys_anchor_x: i32,
        phys_anchor_y: i32,
        phys_visual_w: i32,
        phys_visual_h: i32,
        phys_shadow_margin: i32,
    ) {
        let shadow_pad = phys_shadow_margin.max(0);
        global_window_chrome().set_tray_shadow_margin_phys(shadow_pad);
        let _ = with_x11(|conn| {
            let Some(win) = resolve_or_register_tray_popup(conn) else {
                return;
            };
            let vis_w = phys_visual_w.max(120);
            let vis_h = phys_visual_h.max(80);
            let areas = conn.query_all_monitor_work_areas();
            let work = select_work_area_for_point(&areas, phys_anchor_x, phys_anchor_y)
                .or_else(|| {
                    conn.query_pointer_root()
                        .and_then(|(cx, cy)| select_work_area_for_point(&areas, cx, cy))
                })
                .unwrap_or((0, 0, 1920, 1080));
            let (vis_x, vis_y) =
                compute_transient_popup_origin(phys_anchor_x, phys_anchor_y, vis_w, vis_h, work, 8);
            let (ox, oy, ow, oh) =
                compute_x11_transient_popup_outer_frame(vis_x, vis_y, vis_w, vis_h, shadow_pad);
            conn.set_window_above(win, true);
            conn.set_window_skip_taskbar_and_pager(win);
            conn.move_resize_window(win, ox, oy, ow, oh);
            conn.map_raised(win);
            conn.activate_window(win);
        });
    }

    pub(super) fn place_transient_popup_exact(
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_vis_w: i32,
        phys_vis_h: i32,
        phys_shadow_margin: i32,
        activate: bool,
        exclude_from_capture: bool,
    ) -> bool {
        let _ = exclude_from_capture;
        let shadow_pad = phys_shadow_margin.max(0);
        global_window_chrome().set_tray_shadow_margin_phys(shadow_pad);
        let _ = with_x11(|conn| {
            let Some(win) = resolve_or_register_tray_popup(conn) else {
                return;
            };
            let vis_w = phys_vis_w.max(64);
            let vis_h = phys_vis_h.max(64);
            let (ox, oy, ow, oh) = compute_x11_transient_popup_outer_frame(
                phys_vis_x, phys_vis_y, vis_w, vis_h, shadow_pad,
            );
            conn.set_window_above(win, true);
            conn.set_window_skip_taskbar_and_pager(win);
            conn.move_resize_window(win, ox, oy, ow, oh);
            conn.map_raised(win);
            if activate {
                conn.activate_window(win);
            }
        });
        // X11 has no per-window screen-capture exclusion primitive, so report `false` to let
        // callers such as the screen color loupe apply offset placement safely.
        false
    }

    pub(super) fn position_hover_preview_popup(placement: HoverPopupPlacement) -> bool {
        with_x11(|conn| {
            let Some(main_win) = conn.resolve_role_window(WindowRole::Main) else {
                return true;
            };
            let Some(outer_main) = conn.window_rect(main_win) else {
                return true;
            };
            let margin = global_window_chrome().main_shadow_margin_phys(BASE_DPI);
            let main_rect = if outer_main.2 - outer_main.0 > margin * 2
                && outer_main.3 - outer_main.1 > margin * 2
            {
                (
                    outer_main.0 + margin,
                    outer_main.1 + margin,
                    outer_main.2 - margin,
                    outer_main.3 - margin,
                )
            } else {
                outer_main
            };
            let areas = conn.query_all_monitor_work_areas();
            let work = select_work_area_for_point(
                &areas,
                main_rect.0 + (main_rect.2 - main_rect.0) / 2,
                main_rect.1 + (main_rect.3 - main_rect.1) / 2,
            )
            .unwrap_or((0, 0, 1920, 1080));
            let ((canvas_x, canvas_y), on_left, card_rect) =
                compute_hover_popup_layout(main_rect, work, placement);
            global_window_chrome().set_hover_card_rect_phys(Some(card_rect));
            if let Some(win) = conn.resolve_role_window(WindowRole::HoverPreview) {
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
        global_window_chrome().set_hover_card_rect_phys(None);
        let _ = with_x11(|conn| {
            if let Some(win) = conn.resolve_role_window(WindowRole::HoverPreview) {
                conn.unmap_window(win);
            }
        });
    }

    pub(super) fn activate_hover_preview_popup() {
        let _ = with_x11(|conn| {
            let Some(active) = conn.active_window() else {
                return;
            };
            if conn.window_pid(active) != Some(std::process::id())
                && global_window_roles()
                    .role_of(ulong_to_usize(active))
                    .is_none()
            {
                return;
            }
            if let Some(win) = conn.resolve_role_window(WindowRole::HoverPreview) {
                conn.activate_window(win);
            }
        });
    }

    pub(super) fn restore_main_window_focus_from_hover_preview() {
        let preview = usize_to_ulong(global_window_roles().get(WindowRole::HoverPreview));
        if preview == 0 {
            return;
        }
        let _ = with_x11(|conn| {
            if conn.active_window() == Some(preview)
                && let Some(main) = conn.resolve_role_window(WindowRole::Main)
            {
                conn.activate_window(main);
            }
        });
    }

    pub(super) fn is_cursor_over_main_window() -> Option<bool> {
        let chrome = global_window_chrome();
        let margin = chrome.main_shadow_margin_phys(BASE_DPI);
        let radius = chrome.main_corner_radius_phys(BASE_DPI);
        with_x11(|conn| {
            let win = conn.resolve_role_window(WindowRole::Main)?;
            let outer = conn.window_rect(win)?;
            let (cx, cy) = conn.query_pointer_root()?;
            let rect = if outer.2 - outer.0 > margin * 2 && outer.3 - outer.1 > margin * 2 {
                (
                    outer.0 + margin,
                    outer.1 + margin,
                    outer.2 - margin,
                    outer.3 - margin,
                )
            } else {
                outer
            };
            Some(RoundedBox::from_rect(rect, radius).contains_point(cx, cy, true))
        })
        .flatten()
    }

    pub(super) fn is_cursor_over_hover_preview() -> Option<bool> {
        let cached_card = global_window_chrome().hover_card_rect_phys();
        with_x11(|conn| {
            let (cx, cy) = conn.query_pointer_root()?;
            if let Some(rect) = cached_card {
                return Some(point_in_rect(rect, cx, cy));
            }
            let win = conn.resolve_role_window(WindowRole::HoverPreview)?;
            let rect = conn.window_rect(win)?;
            Some(point_in_rect(rect, cx, cy))
        })
        .flatten()
    }

    pub(super) fn is_cursor_over_tray_menu() -> Option<bool> {
        let margin = global_window_chrome().tray_shadow_margin_phys();
        with_x11(|conn| {
            let win = conn.resolve_role_window(WindowRole::TrayMenu)?;
            let outer = conn.window_rect(win)?;
            let (cx, cy) = conn.query_pointer_root()?;
            let rect = if outer.2 - outer.0 > margin * 2 && outer.3 - outer.1 > margin * 2 {
                (
                    outer.0 + margin,
                    outer.1 + margin,
                    outer.2 - margin,
                    outer.3 - margin,
                )
            } else {
                outer
            };
            Some(point_in_rect(rect, cx, cy))
        })
        .flatten()
    }
}

impl WindowFocusBackend for LinuxX11WindowFocusBackend {
    fn query_active_window_info(&self) -> ActiveWindowInfo {
        #[cfg(target_os = "linux")]
        {
            imp::query_active_window_info()
        }
        #[cfg(not(target_os = "linux"))]
        {
            ActiveWindowInfo::default()
        }
    }

    fn capture_foreground_window(&self) -> Option<ForegroundWindowToken> {
        #[cfg(target_os = "linux")]
        {
            imp::capture_foreground_window()
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    fn restore_foreground_window(&self, token: ForegroundWindowToken) -> Result<(), PlatformError> {
        #[cfg(target_os = "linux")]
        {
            imp::restore_foreground_window(token)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = validate_x11_restore_token(token)?;
            Err(PlatformError::Unsupported(
                "Linux X11 focus restoration unavailable on non-Linux target".to_owned(),
            ))
        }
    }

    fn is_foreground_window(&self, token: ForegroundWindowToken) -> bool {
        #[cfg(target_os = "linux")]
        {
            imp::is_foreground_window(token)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = token;
            false
        }
    }

    fn is_own_process_foreground(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            imp::is_own_process_foreground()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    fn list_running_desktop_apps(&self) -> Vec<String> {
        #[cfg(target_os = "linux")]
        {
            imp::list_running_desktop_apps()
        }
        #[cfg(not(target_os = "linux"))]
        {
            Vec::new()
        }
    }

    fn foreground_caret_screen_rect(&self) -> Option<ScreenRect> {
        None
    }

    fn is_fullscreen_app_active(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            imp::is_fullscreen_app_active()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    fn register_hover_preview_window(&self) {
        #[cfg(target_os = "linux")]
        imp::register_hover_preview_window();
    }

    fn reset_hover_preview_window(&self) {
        global_window_roles().unregister(WindowRole::HoverPreview);
        global_window_chrome().set_hover_card_rect_phys(None);
    }

    fn register_tray_popup_window(&self) {
        #[cfg(target_os = "linux")]
        imp::register_tray_popup_window();
    }

    fn reset_tray_popup_window(&self) {
        global_window_roles().unregister(WindowRole::TrayMenu);
        global_window_chrome().set_tray_shadow_margin_phys(0);
    }

    fn configure_transient_popup_window(
        &self,
        phys_anchor_x: i32,
        phys_anchor_y: i32,
        phys_visual_w: i32,
        phys_visual_h: i32,
        phys_shadow_margin: i32,
    ) {
        #[cfg(target_os = "linux")]
        imp::configure_transient_popup_window(
            phys_anchor_x,
            phys_anchor_y,
            phys_visual_w,
            phys_visual_h,
            phys_shadow_margin,
        );
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (phys_anchor_x, phys_anchor_y, phys_visual_w, phys_visual_h);
            global_window_chrome().set_tray_shadow_margin_phys(phys_shadow_margin.max(0));
        }
    }

    fn place_transient_popup_exact(
        &self,
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_vis_w: i32,
        phys_vis_h: i32,
        phys_shadow_margin: i32,
        activate: bool,
        exclude_from_capture: bool,
    ) -> bool {
        #[cfg(target_os = "linux")]
        {
            imp::place_transient_popup_exact(
                phys_vis_x,
                phys_vis_y,
                phys_vis_w,
                phys_vis_h,
                phys_shadow_margin,
                activate,
                exclude_from_capture,
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (
                phys_vis_x,
                phys_vis_y,
                phys_vis_w,
                phys_vis_h,
                activate,
                exclude_from_capture,
            );
            global_window_chrome().set_tray_shadow_margin_phys(phys_shadow_margin.max(0));
            false
        }
    }

    fn position_hover_preview_popup(&self, placement: HoverPopupPlacement) -> bool {
        #[cfg(target_os = "linux")]
        {
            imp::position_hover_preview_popup(placement)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = placement;
            true
        }
    }

    fn hide_hover_preview_popup(&self) {
        #[cfg(target_os = "linux")]
        imp::hide_hover_preview_popup();
        #[cfg(not(target_os = "linux"))]
        global_window_chrome().set_hover_card_rect_phys(None);
    }

    fn activate_hover_preview_popup(&self) {
        #[cfg(target_os = "linux")]
        imp::activate_hover_preview_popup();
    }

    fn restore_main_window_focus_from_hover_preview(&self) {
        #[cfg(target_os = "linux")]
        imp::restore_main_window_focus_from_hover_preview();
    }

    fn is_cursor_over_main_window(&self) -> Option<bool> {
        #[cfg(target_os = "linux")]
        {
            imp::is_cursor_over_main_window()
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    fn is_cursor_over_hover_preview(&self) -> Option<bool> {
        #[cfg(target_os = "linux")]
        {
            imp::is_cursor_over_hover_preview()
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    fn is_cursor_over_tray_menu(&self) -> Option<bool> {
        #[cfg(target_os = "linux")]
        {
            imp::is_cursor_over_tray_menu()
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wm_class_identity_and_workarea_parsers_handle_edge_cases() {
        assert_eq!(
            parse_wm_class_bytes(b"alacritty\0Alacritty\0"),
            (Some("alacritty".to_owned()), Some("Alacritty".to_owned()))
        );
        assert_eq!(parse_wm_class_bytes(b"\0\0"), (None, None));
        assert_eq!(
            resolve_x11_app_identity(
                Some("code".to_owned()),
                Some("Code".to_owned()),
                Some("electron".to_owned())
            ),
            (Some("Code".to_owned()), Some("code".to_owned()))
        );
        assert_eq!(
            resolve_x11_app_identity(None, None, Some("kitty".to_owned())),
            (Some("kitty".to_owned()), Some("kitty".to_owned()))
        );
        assert_eq!(
            parse_net_workarea_quads(&[0, 28, 2560, 1412]),
            vec![(0, 28, 2560, 1440)]
        );
    }

    #[test]
    fn focus_backend_resets_popup_roles_and_degrades_safely() {
        let backend = LinuxX11WindowFocusBackend::new();
        assert_eq!(backend.foreground_caret_screen_rect(), None);
        assert!(!backend.is_foreground_target_elevated(ForegroundWindowToken(42)));
        assert!(!backend.is_foreground_window(ForegroundWindowToken(0)));
        assert!(matches!(
            backend.restore_foreground_window(ForegroundWindowToken(0)),
            Err(PlatformError::Window(_))
        ));
        assert!(matches!(
            backend.restore_foreground_window(ForegroundWindowToken(-7)),
            Err(PlatformError::Window(_))
        ));
        assert_eq!(
            validate_x11_restore_token(ForegroundWindowToken(0x1234)),
            Ok(0x1234)
        );

        global_window_roles().register(WindowRole::HoverPreview, 0x2222);
        global_window_chrome().set_hover_card_rect_phys(Some((10, 10, 210, 210)));
        backend.reset_hover_preview_window();
        assert_eq!(global_window_roles().get(WindowRole::HoverPreview), 0);
        assert_eq!(global_window_chrome().hover_card_rect_phys(), None);

        global_window_roles().register(WindowRole::TrayMenu, 0x3333);
        backend.configure_transient_popup_window(100, 100, 200, 240, 12);
        assert_eq!(global_window_chrome().tray_shadow_margin_phys(), 12);
        backend.reset_tray_popup_window();
        assert_eq!(global_window_roles().get(WindowRole::TrayMenu), 0);
        assert_eq!(global_window_chrome().tray_shadow_margin_phys(), 0);
    }

    #[test]
    fn counterexample_x11_restore_rejects_zero_and_negative_tokens() {
        for invalid in [0_isize, -1, -42, isize::MIN] {
            assert!(matches!(
                validate_x11_restore_token(ForegroundWindowToken(invalid)),
                Err(PlatformError::Window(_))
            ));
        }
        assert_eq!(validate_x11_restore_token(ForegroundWindowToken(1)), Ok(1));
        assert_eq!(
            validate_x11_restore_token(ForegroundWindowToken(0x0400_0001)),
            Ok(0x0400_0001)
        );
    }

    #[test]
    fn property_x11_restore_token_only_accepts_positive_window_ids() {
        let mut seed: u64 = 0x7110_FACE_2026_0019;
        for _ in 0..512 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let raw = (seed as i32) as isize;
            let res = validate_x11_restore_token(ForegroundWindowToken(raw));
            if raw > 0 {
                assert_eq!(res, Ok(raw as usize));
            } else {
                assert!(matches!(res, Err(PlatformError::Window(_))));
            }
        }
    }

    #[test]
    fn counterexample_x11_transient_popup_outer_frame_expands_shadow_margin_and_clamps() {
        // Matches Windows/macOS transient popup outer bounds so GPUI custom shadow margins are
        // never clipped and `is_cursor_over_tray_menu` subtracts the exact same margin cleanly.
        assert_eq!(
            compute_x11_transient_popup_outer_frame(400, 300, 220, 180, 16),
            (384, 284, 252, 212)
        );
        assert_eq!(
            compute_x11_transient_popup_outer_frame(100, 200, 10, 8, -12),
            (100, 200, 24, 24)
        );
        assert_eq!(
            compute_x11_transient_popup_outer_frame(i32::MIN + 4, 0, 200, 100, 20),
            (i32::MIN, -20, 240, 140)
        );

        let backend = LinuxX11WindowFocusBackend::new();
        assert!(!backend.is_foreground_window(ForegroundWindowToken(-1)));
        assert!(!backend.is_foreground_window(ForegroundWindowToken(isize::MIN)));
        assert!(!backend.place_transient_popup_exact(300, 200, 180, 160, 14, false, true));
        assert_eq!(global_window_chrome().tray_shadow_margin_phys(), 14);
        assert!(!backend.place_transient_popup_exact(300, 200, 180, 160, -5, true, false));
        assert_eq!(global_window_chrome().tray_shadow_margin_phys(), 0);
        backend.reset_tray_popup_window();
    }

    #[test]
    fn property_x11_transient_popup_outer_frame_inverts_tray_hit_test_inset() {
        let mut seed: u64 = 0x51A0_2026_1213_0003;
        for _ in 0..256 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let vx = ((seed as i32) % 4000).clamp(-1920, 3840);
            let vy = (((seed >> 16) as i32) % 2500).clamp(-1080, 2160);
            let vw = (((seed >> 32) as u32 % 800) as i32) + 24;
            let vh = (((seed >> 44) as u32 % 600) as i32) + 24;
            let margin = ((seed >> 56) as u32 % 48) as i32;

            let (ox, oy, ow, oh) = compute_x11_transient_popup_outer_frame(vx, vy, vw, vh, margin);
            assert_eq!(ox + margin, vx);
            assert_eq!(oy + margin, vy);
            assert_eq!((ox + ow) - margin, vx + vw);
            assert_eq!((oy + oh) - margin, vy + vh);
        }
    }

    #[test]
    fn counterexample_own_x11_foreground_match_combines_active_and_input_focus() {
        assert!(!is_own_x11_foreground_match(false, false));
        assert!(is_own_x11_foreground_match(true, false));
        assert!(is_own_x11_foreground_match(false, true));
        assert!(is_own_x11_foreground_match(true, true));
    }
}
