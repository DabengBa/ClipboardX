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
pub(crate) mod gpu_affinity;
#[cfg(any(target_os = "linux", test))]
pub(crate) mod libc_ext;
pub(crate) mod portal;
pub(crate) mod portal_desktop;
pub(crate) mod portal_remote_desktop;
#[cfg(any(target_os = "linux", test))]
pub(crate) mod portal_watchdog;
#[cfg(any(target_os = "linux", test))]
pub(crate) mod wayland_data_control;
#[cfg(any(target_os = "linux", test))]
pub(crate) mod wayland_wire;
#[cfg(target_os = "linux")]
pub(crate) mod x11;
#[cfg(target_os = "linux")]
pub(crate) mod x11_clipboard;
#[cfg(target_os = "linux")]
pub(crate) mod x11_conn;

use cbx_model::{ScreenRect, intersect_monitor_with_workarea};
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
