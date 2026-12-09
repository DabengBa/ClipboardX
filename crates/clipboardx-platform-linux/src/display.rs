//! Linux X11 / XRandR [`DisplayBackend`] implementation.
//!
//! Combines `XRRGetMonitors` per-monitor geometry with EWMH `_NET_WORKAREA` intersections for
//! multi-monitor work areas and queries global root pointer coordinates via `XQueryPointer`.

use clipboardx_platform_shared::{DisplayBackend, ScreenPoint, ScreenRect};

use crate::LinuxBackend;

#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) use imp::query_all_monitor_work_areas;

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use clipboardx_platform_shared::{
        ScreenPoint, ScreenRect, WindowRole, intersect_monitor_with_workarea,
        parse_net_workarea_quads, select_work_area_for_point,
    };

    use crate::window::imp::resolve_role;
    use crate::window::with_own_x11_window;
    use crate::x11_dl::{SharedX11Conn, XA_CARDINAL, with_x11};

    /// Computes per-monitor usable work areas on an already-locked `SharedX11Conn`.
    pub(crate) fn query_all_monitor_work_areas(conn: &mut SharedX11Conn) -> Vec<ScreenRect> {
        let net_workarea_atom = conn.atom("_NET_WORKAREA");
        let global_workarea = parse_net_workarea_quads(&conn.read_u64_prop(
            conn.root(),
            net_workarea_atom,
            XA_CARDINAL,
        ))
        .into_iter()
        .next();

        if let Some(monitors) = conn.query_xrandr_monitors() {
            let areas: Vec<ScreenRect> = monitors
                .into_iter()
                .map(|rect| match global_workarea {
                    Some(wa) => intersect_monitor_with_workarea(rect, wa),
                    None => rect,
                })
                .collect();
            if !areas.is_empty() {
                return areas;
            }
        }

        if let Some(wa) = global_workarea {
            return vec![wa];
        }

        if let Some((w, h)) = conn.default_screen_dimensions() {
            vec![(0, 0, w, h)]
        } else {
            Vec::new()
        }
    }

    pub(super) fn cursor_screen_pos() -> Option<ScreenPoint> {
        with_x11(|conn| {
            let (rx, ry, _) = conn.query_pointer_root()?;
            Some((rx, ry))
        })
        .flatten()
    }

    pub(super) fn all_monitor_work_areas() -> Vec<ScreenRect> {
        with_x11(query_all_monitor_work_areas).unwrap_or_default()
    }

    pub(super) fn monitor_work_area_at(phys_x: i32, phys_y: i32) -> Option<ScreenRect> {
        let areas = all_monitor_work_areas();
        select_work_area_for_point(&areas, phys_x, phys_y)
    }

    pub(super) fn own_window_monitor_work_area() -> Option<ScreenRect> {
        with_own_x11_window(|conn| {
            let win = resolve_role(conn, WindowRole::Main)?;
            let (l, t, r, b) = conn.window_rect(win)?;
            let areas = query_all_monitor_work_areas(conn);
            select_work_area_for_point(&areas, l + (r - l) / 2, t + (b - t) / 2)
        })
        .flatten()
    }

    pub(super) fn cursor_monitor_work_area() -> Option<ScreenRect> {
        with_x11(|conn| {
            let (cx, cy, _) = conn.query_pointer_root()?;
            let areas = query_all_monitor_work_areas(conn);
            select_work_area_for_point(&areas, cx, cy)
        })
        .flatten()
    }
}

impl DisplayBackend for LinuxBackend {
    fn cursor_screen_pos() -> Option<ScreenPoint> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::cursor_screen_pos()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            None
        }
    }

    fn cursor_screen_y() -> Option<i32> {
        Self::cursor_screen_pos().map(|(_, y)| y)
    }

    fn own_window_monitor_work_area() -> Option<ScreenRect> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::own_window_monitor_work_area()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            None
        }
    }

    fn cursor_monitor_work_area() -> Option<ScreenRect> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::cursor_monitor_work_area()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            None
        }
    }

    fn monitor_work_area_at(phys_x: i32, phys_y: i32) -> Option<ScreenRect> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::monitor_work_area_at(phys_x, phys_y)
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = (phys_x, phys_y);
            None
        }
    }

    fn all_monitor_work_areas() -> Vec<ScreenRect> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::all_monitor_work_areas()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            Vec::new()
        }
    }
}
