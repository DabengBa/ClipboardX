//! Pure-safe Linux native Wayland [`WindowFrameBackend`] and [`WindowFocusBackend`] implementations.
//!
//! Under native Wayland, the compositor owns global window placement and focus arbitration.
//! When the optional GNOME Shell companion bridge (`org.clipboardx.GnomeBridge`) is active,
//! foreground application metadata, fullscreen detection, own-window focus checks, and running
//! desktop application lists are queried live over the local D-Bus session bus; otherwise these
//! operations degrade cleanly to `None`, `false`, or `Err(PlatformError::Unsupported)` without
//! panicking or reporting false success.

use cbx_domain::{ActiveWindowInfo, BASE_DPI, WindowRole};
use cbx_platform_shared::{NativeWindowHandle, WindowFocusBackend, WindowFrameBackend};
use cbx_platform_shared::{global_window_chrome, global_window_roles};

/// Isolated pure-safe Linux native Wayland window framing backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxWaylandWindowFrameBackend;

impl LinuxWaylandWindowFrameBackend {
    pub const fn new() -> Self {
        Self
    }
}

/// Isolated pure-safe Linux native Wayland foreground focus and auxiliary popup backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxWaylandWindowFocusBackend;

impl LinuxWaylandWindowFocusBackend {
    pub const fn new() -> Self {
        Self
    }
}

impl WindowFrameBackend for LinuxWaylandWindowFrameBackend {
    fn bind_window_role(&self, role: WindowRole, handle: NativeWindowHandle) {
        if let NativeWindowHandle::WaylandSurface(nz) = handle
            && matches!(role, WindowRole::Main | WindowRole::PinSticker)
        {
            global_window_roles().register(role, nz.get());
        }
    }

    fn unbind_window_role(&self, role: WindowRole, expected: Option<NativeWindowHandle>) {
        let exp = match expected {
            None => None,
            Some(NativeWindowHandle::WaylandSurface(nz)) => Some(nz.get()),
            Some(_) => return,
        };
        let _ = global_window_roles().unbind_role(role, exp);
    }

    fn set_main_window_capture_protection(&self, enabled: bool) -> bool {
        global_window_chrome().set_desired_capture_protection(enabled);
        false
    }

    fn configure_custom_shadow_window(&self, phys_shadow_margin: i32, phys_corner_radius: i32) {
        global_window_chrome().record_main_chrome(phys_shadow_margin, phys_corner_radius, BASE_DPI);
    }
}

impl WindowFocusBackend for LinuxWaylandWindowFocusBackend {
    fn query_active_window_info(&self) -> ActiveWindowInfo {
        #[cfg(target_os = "linux")]
        if let Some(rec) = crate::ffi::gnome_bridge::gnome_bridge_query_active_window() {
            return crate::ffi::gnome_bridge::map_gnome_active_window(&rec);
        }
        ActiveWindowInfo::default()
    }

    fn is_own_process_foreground(&self) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(rec) = crate::ffi::gnome_bridge::gnome_bridge_query_active_window() {
            return crate::ffi::gnome_bridge::is_own_clipboardx_window(&rec, std::process::id());
        }
        false
    }

    fn list_running_desktop_apps(&self) -> Vec<String> {
        #[cfg(target_os = "linux")]
        {
            crate::ffi::gnome_bridge::gnome_bridge_list_running_apps()
        }
        #[cfg(not(target_os = "linux"))]
        {
            Vec::new()
        }
    }

    fn is_fullscreen_app_active(&self) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(rec) = crate::ffi::gnome_bridge::gnome_bridge_query_active_window() {
            return rec.is_fullscreen;
        }
        false
    }

    fn bind_popup_window_role(&self, role: WindowRole, handle: NativeWindowHandle) {
        if let NativeWindowHandle::WaylandSurface(nz) = handle
            && (role == WindowRole::HoverPreview || role.is_transient_popup())
        {
            global_window_roles().register(role, nz.get());
        }
    }

    fn unbind_popup_window_role(&self, role: WindowRole, expected: Option<NativeWindowHandle>) {
        let exp = match expected {
            None => None,
            Some(NativeWindowHandle::WaylandSurface(nz)) => Some(nz.get()),
            Some(_) => return,
        };
        crate::ffi::unbind_popup_role(role, exp);
    }

    fn configure_transient_popup_window(
        &self,
        _phys_anchor_x: i32,
        _phys_anchor_y: i32,
        _phys_visual_w: i32,
        _phys_visual_h: i32,
        phys_shadow_margin: i32,
    ) {
        global_window_chrome().set_tray_shadow_margin_phys(phys_shadow_margin);
    }

    fn hide_hover_preview_popup(&self) {
        global_window_chrome().set_hover_card_rect_phys(None);
    }
}

#[cfg(test)]
mod tests {
    use cbx_domain::{ForegroundWindowToken, HoverPopupPlacement, PlatformError};

    use super::*;

    #[test]
    fn wayland_window_frame_records_chrome_and_reports_honest_compositor_limits() {
        let frame = LinuxWaylandWindowFrameBackend::new();
        frame.configure_custom_shadow_window(12, 16);
        assert_eq!(global_window_chrome().main_shadow_margin_phys(BASE_DPI), 12);
        assert_eq!(global_window_chrome().main_corner_radius_phys(BASE_DPI), 16);
        assert!(!frame.set_main_window_capture_protection(true));
        assert!(global_window_chrome().desired_capture_protection());
        assert!(!frame.set_main_window_visible(true));
        assert_eq!(frame.main_window_visual_rect(), None);
        assert_eq!(frame.main_window_visual_origin(), None);
        assert!(!frame.move_main_window_visual_to(100, 100));
        assert!(!frame.apply_main_window_visual_bounds(0, 0, 400, 500, Some(true)));
        assert_eq!(
            frame.predict_clamped_visual_origin(400, 500, Some((50, 50)), 8),
            None
        );
        assert_eq!(
            frame.resize_main_window_clamped(400, 500, Some((50, 50)), 8),
            None
        );
        assert!(
            frame
                .begin_atomic_window_transition(0, 0, 400, 500, true)
                .is_none()
        );
    }

    #[test]
    fn wayland_window_focus_never_fakes_focus_restoration_or_global_coordinates() {
        let focus = LinuxWaylandWindowFocusBackend::new();
        assert_eq!(
            focus.query_active_window_info(),
            ActiveWindowInfo::default()
        );
        assert_eq!(focus.capture_foreground_window(), None);
        assert!(matches!(
            focus.restore_foreground_window(ForegroundWindowToken(99)),
            Err(PlatformError::Unsupported(_))
        ));
        assert!(!focus.is_foreground_window(ForegroundWindowToken(99)));
        assert!(!focus.is_own_process_foreground());
        assert!(focus.list_running_desktop_apps().is_empty());
        assert_eq!(focus.foreground_caret_screen_rect(), None);
        assert!(!focus.is_fullscreen_app_active());
        assert_eq!(focus.is_cursor_over_main_window(), None);
        assert_eq!(focus.is_cursor_over_hover_preview(), None);
        assert_eq!(focus.is_cursor_over_tray_menu(), None);
        assert!(!focus.position_hover_preview_popup(HoverPopupPlacement {
            phys_canvas_w: 320,
            phys_canvas_h: 240,
            phys_card_w: 300,
            phys_card_h: 220,
            phys_card_radius: 12,
            phys_shadow_margin: 0,
            phys_row_center_y: 120,
            gap_phys: 8,
        }));
    }
}
