//! Linux X11 / XRandR [`DisplayBackend`] implementation with graceful pure-Wayland fallback.
//!
//! Combines `libXrandr` CRTC and monitor enumeration (`XRRGetScreenResourcesCurrent` /
//! `XRRGetCrtcInfo` and `XRRGetMonitors`) with EWMH `_NET_WORKAREA` intersections, queries
//! global root pointer coordinates via `XQueryPointer`, and samples clipped root-window pixel
//! grids via `XGetImage` when an X11 connection is available.

use cbx_domain::{ScreenPixelGrid, ScreenPoint, ScreenRect};
use cbx_platform_shared::{DisplayBackend, display::PopupWorkAreas};

pub use crate::ffi::resolve_linux_monitor_work_areas;

/// Decides whether the X11 root-window `XGetImage` screen color picker may be advertised and used
/// on Linux.
///
/// Native Wayland compositors isolate compositor surfaces from XWayland's X11 root window, so
/// `XGetImage(root)` returns solid-black frames even when `DISPLAY` is exported alongside
/// `WAYLAND_DISPLAY`. Keep the picker disabled whenever Wayland backends are active.
pub const fn should_enable_linux_x11_color_picker(
    use_wayland_backends: bool,
    x11_get_image_available: bool,
) -> bool {
    !use_wayland_backends && x11_get_image_available
}

/// Isolated Linux display geometry and pointer coordinate backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxDisplayBackend;

impl LinuxDisplayBackend {
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use cbx_domain::{ScreenPixelGrid, ScreenPoint, ScreenRect, select_work_area_for_point};

    use crate::ffi::x11::{
        sample_x11_root_pixel_grid, supports_x11_screen_color_picker, with_own_x11_window, with_x11,
    };

    pub(super) fn cursor_screen_pos() -> Option<ScreenPoint> {
        with_x11(|conn| conn.query_pointer_root()).flatten()
    }

    pub(super) fn all_monitor_work_areas() -> Vec<ScreenRect> {
        with_x11(|conn| conn.query_all_monitor_work_areas()).unwrap_or_default()
    }

    pub(super) fn monitor_work_area_at(phys_x: i32, phys_y: i32) -> Option<ScreenRect> {
        let areas = all_monitor_work_areas();
        select_work_area_for_point(&areas, phys_x, phys_y)
    }

    pub(super) fn main_window_rect() -> Option<ScreenRect> {
        with_own_x11_window(|conn| conn.resolve_main_geometry().map(|(_, rect)| rect)).flatten()
    }

    pub(super) fn supports_screen_color_picker() -> bool {
        let use_wayland = cbx_platform_shared::should_use_linux_wayland_backends_from_process();
        super::should_enable_linux_x11_color_picker(use_wayland, supports_x11_screen_color_picker())
    }

    pub(super) fn sample_screen_pixel_grid(
        center_x: i32,
        center_y: i32,
        radius: u32,
    ) -> Option<ScreenPixelGrid> {
        if cbx_platform_shared::should_use_linux_wayland_backends_from_process() {
            return None;
        }
        sample_x11_root_pixel_grid(center_x, center_y, radius)
    }
}

fn main_area(rect: ScreenRect, areas: &[ScreenRect]) -> Option<ScreenRect> {
    let (l, t, r, b) = rect;
    cbx_domain::select_work_area_for_point(areas, l + (r - l) / 2, t + (b - t) / 2)
}

fn popup_areas(
    all: Vec<ScreenRect>,
    cursor: Option<ScreenPoint>,
    main: Option<ScreenRect>,
) -> PopupWorkAreas {
    PopupWorkAreas {
        cursor: cursor.and_then(|(x, y)| cbx_domain::select_work_area_for_point(&all, x, y)),
        main: main.and_then(|rect| main_area(rect, &all)),
        all,
    }
}

impl DisplayBackend for LinuxDisplayBackend {
    fn popup_work_areas(&self, cursor: Option<ScreenPoint>) -> PopupWorkAreas {
        #[cfg(target_os = "linux")]
        let main = imp::main_window_rect();
        #[cfg(not(target_os = "linux"))]
        let main = None;
        popup_areas(self.all_monitor_work_areas(), cursor, main)
    }

    fn cursor_screen_pos(&self) -> Option<ScreenPoint> {
        #[cfg(target_os = "linux")]
        {
            imp::cursor_screen_pos()
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    fn main_window_monitor_work_area(&self) -> Option<ScreenRect> {
        #[cfg(target_os = "linux")]
        {
            main_area(imp::main_window_rect()?, &imp::all_monitor_work_areas())
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    fn monitor_work_area_at(&self, phys_x: i32, phys_y: i32) -> Option<ScreenRect> {
        #[cfg(target_os = "linux")]
        {
            imp::monitor_work_area_at(phys_x, phys_y)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (phys_x, phys_y);
            None
        }
    }

    fn all_monitor_work_areas(&self) -> Vec<ScreenRect> {
        #[cfg(target_os = "linux")]
        {
            imp::all_monitor_work_areas()
        }
        #[cfg(not(target_os = "linux"))]
        {
            Vec::new()
        }
    }

    fn supports_screen_color_picker(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            imp::supports_screen_color_picker()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    fn sample_screen_pixel_grid(
        &self,
        center_x: i32,
        center_y: i32,
        radius: u32,
    ) -> Option<ScreenPixelGrid> {
        #[cfg(target_os = "linux")]
        {
            imp::sample_screen_pixel_grid(center_x, center_y, radius)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (center_x, center_y, radius);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use cbx_domain::select_work_area_for_point;

    use super::*;

    #[test]
    fn popup_uses_one_topology_for_the_cursor_and_migration_source() {
        let left = (-1920, 0, 0, 1040);
        let right = (0, 0, 2560, 1400);
        let rect = Some((-500, 0, 100, 300));
        let areas = popup_areas(vec![left, right], Some((800, 300)), rect);
        assert_eq!((areas.cursor, areas.main), (Some(right), Some(left)));
        let unplugged = popup_areas(vec![right], Some((-300, 300)), rect);
        assert_eq!(
            (unplugged.cursor, unplugged.main),
            (Some(right), Some(right))
        );
        let missing = popup_areas(Vec::new(), None, None);
        assert_eq!((missing.cursor, missing.main), (None, None));
    }

    #[test]
    fn resolves_multi_monitor_work_areas_with_ewmh_panel_insets_and_fallbacks() {
        let monitors = [(0, 0, 1920, 1080), (1920, 0, 3840, 1080)];
        let net_workarea = [0, 32, 3840, 1048];
        let areas = resolve_linux_monitor_work_areas(Some(&monitors), &net_workarea, None);
        assert_eq!(areas, vec![(0, 32, 1920, 1080), (1920, 32, 3840, 1080)]);
        assert_eq!(
            select_work_area_for_point(&areas, 2500, 400),
            Some((1920, 32, 3840, 1080))
        );

        let fallback_wa = resolve_linux_monitor_work_areas(None, &[0, 28, 2560, 1412], None);
        assert_eq!(fallback_wa, vec![(0, 28, 2560, 1440)]);

        let fallback_screen = resolve_linux_monitor_work_areas(None, &[], Some((1920, 1080)));
        assert_eq!(fallback_screen, vec![(0, 0, 1920, 1080)]);

        let pure_wayland_empty = resolve_linux_monitor_work_areas(None, &[], None);
        assert!(pure_wayland_empty.is_empty());
    }

    #[test]
    fn x11_own_window_bridge_matches_gpui_wayland_backend_selection() {
        use cbx_platform_shared::should_use_x11_own_window_bridge;

        assert!(!should_use_x11_own_window_bridge(Some("wayland-0")));
        assert!(!should_use_x11_own_window_bridge(Some("wayland-1")));
        assert!(should_use_x11_own_window_bridge(None));
        assert!(should_use_x11_own_window_bridge(Some("")));
    }

    #[test]
    fn counterexample_wayland_with_xwayland_disables_black_frame_x11_color_picker() {
        use cbx_platform_shared::should_use_linux_wayland_backends;

        // Native Wayland session exporting XWayland (`DISPLAY=:0`) still runs Wayland backends
        // where `XGetImage(root)` captures black frames; color picker must stay disabled.
        let native_wayland_with_xwayland = should_use_linux_wayland_backends(true, true, true);
        assert!(native_wayland_with_xwayland);
        assert!(!should_enable_linux_x11_color_picker(
            native_wayland_with_xwayland,
            true
        ));

        // Forced XWayland launch (`WAYLAND_DISPLAY=""`, `DISPLAY=":0"`) routes to X11 backends.
        let forced_xwayland = should_use_linux_wayland_backends(false, true, true);
        assert!(!forced_xwayland);
        assert!(should_enable_linux_x11_color_picker(forced_xwayland, true));
        assert!(!should_enable_linux_x11_color_picker(
            forced_xwayland,
            false
        ));
    }

    #[test]
    fn property_linux_color_picker_only_enabled_on_non_wayland_with_x11_get_image() {
        for use_wayland in [false, true] {
            for x11_available in [false, true] {
                assert_eq!(
                    should_enable_linux_x11_color_picker(use_wayland, x11_available),
                    !use_wayland && x11_available
                );
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn non_linux_host_degrades_cleanly_without_panicking() {
        use cbx_domain::DEFAULT_COLOR_PICKER_GRID_RADIUS;

        let backend = LinuxDisplayBackend::new();
        assert_eq!(backend.cursor_screen_pos(), None);
        assert_eq!(backend.cursor_screen_y(), None);
        assert_eq!(backend.main_window_monitor_work_area(), None);
        assert_eq!(backend.cursor_monitor_work_area(), None);
        assert_eq!(backend.monitor_work_area_at(100, 200), None);
        assert!(backend.all_monitor_work_areas().is_empty());
        assert!(!backend.supports_screen_color_picker());
        assert_eq!(
            backend.sample_screen_pixel_grid(0, 0, DEFAULT_COLOR_PICKER_GRID_RADIUS),
            None
        );
        assert_eq!(
            backend.sample_cursor_pixel_grid(DEFAULT_COLOR_PICKER_GRID_RADIUS),
            None
        );
    }
}
