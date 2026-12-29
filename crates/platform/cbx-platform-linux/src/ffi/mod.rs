//! Deduplicated internal FFI and session-protocol infrastructure for `cbx-platform-linux`.
//!
//! Centralizes dynamic `dlopen` X11/XRandR/XFixes/XTest loading with a single process-wide
//! `XInitThreads()` initialization guard, pure-Rust `zbus` D-Bus probes and file-manager RPCs,
//! XDG Desktop Portal `GlobalShortcuts` session workers, and glibc/kernel syscall helpers.

#[cfg(any(target_os = "linux", test))]
pub(crate) mod child_reaper;
pub(crate) mod dbus;
pub(crate) mod eis;
#[cfg(any(target_os = "linux", test))]
pub(crate) mod eis_keymap;
pub(crate) mod eis_wire;
pub(crate) mod gnome_bridge;
pub(crate) mod gnome_extension;
#[cfg(any(target_os = "linux", test))]
pub(crate) mod libc_ext;
pub(crate) mod portal;
pub(crate) mod portal_clipboard;
pub(crate) mod portal_desktop;
pub(crate) mod portal_remote_desktop;
#[cfg(any(target_os = "linux", test))]
pub(crate) mod portal_watchdog;
#[cfg(any(target_os = "linux", test))]
pub(crate) mod unix_ancillary;
#[cfg(any(target_os = "linux", test))]
pub(crate) mod wayland_data_control;
pub(crate) mod wayland_mime;
#[cfg(any(target_os = "linux", test))]
pub(crate) mod wayland_wire;
pub(crate) mod wl_cli;
#[cfg(target_os = "linux")]
pub(crate) mod x11;
#[cfg(target_os = "linux")]
pub(crate) mod x11_clipboard;
#[cfg(target_os = "linux")]
pub(crate) mod x11_conn;
#[cfg(target_os = "linux")]
pub(crate) mod x11_desktop_events;
pub(crate) mod x11_incr;

use cbx_domain::{ScreenRect, intersect_monitor_with_workarea};
use cbx_platform_shared::parse_net_workarea_quads;

/// Resolves per-monitor usable work areas by intersecting physical monitor rectangles with the
/// active EWMH `_NET_WORKAREA` desktop quad, falling back to default screen dimensions.
pub fn resolve_linux_monitor_work_areas(
    monitors: Option<&[ScreenRect]>,
    net_workarea_values: &[u64],
    default_screen: Option<(i32, i32)>,
) -> Vec<ScreenRect> {
    let global_workarea = parse_net_workarea_quads(net_workarea_values)
        .into_iter()
        .next();

    if let Some(mon_list) = monitors {
        let areas: Vec<ScreenRect> = mon_list
            .iter()
            .copied()
            .filter(|&(l, t, r, b)| r > l && b > t)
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

    match default_screen {
        Some((w, h)) if w > 0 && h > 0 => vec![(0, 0, w, h)],
        _ => Vec::new(),
    }
}

/// Retire the matching popup and its hit geometry together, even when X11 detects loss first.
pub(crate) fn unbind_popup_role(role: cbx_domain::WindowRole, expected: Option<usize>) {
    use cbx_platform_shared::{global_window_chrome, global_window_roles};

    let roles = global_window_roles();
    if !roles.unbind_role(role, expected) {
        return;
    }
    if role == cbx_domain::WindowRole::HoverPreview {
        global_window_chrome().set_hover_card_rect_phys(None);
    } else if role.is_transient_popup() && roles.active_transient_popup() == 0 {
        global_window_chrome().set_tray_shadow_margin_phys(0);
        global_window_chrome().set_transient_popup_hit_rects_phys(None);
    }
}
