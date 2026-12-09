//! Linux X11 / Wayland [`FocusBackend`] implementation.
//!
//! Queries `_NET_ACTIVE_WINDOW` (falling back to `XGetInputFocus`), `WM_CLASS`, `_NET_WM_PID`,
//! and `_NET_CLIENT_LIST` through the persistent X11 connection, and provides exact foreground
//! window verification (`is_foreground_window`) prior to synthetic paste injection.

use clipboardx_model::{ForegroundWindowToken, PlatformError};
use clipboardx_platform_shared::{ActiveWindowInfo, FocusBackend, ScreenRect};

use crate::LinuxBackend;

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use std::collections::BTreeSet;

    use clipboardx_model::{ForegroundWindowToken, PlatformError};
    use clipboardx_platform_shared::{ActiveWindowInfo, parse_wm_class_bytes, rect_covers_display};

    use crate::window::with_own_x11_window;
    use crate::x11_dl::{XA_WINDOW, u64_to_ulong, ulong_to_usize, usize_to_ulong, with_x11};

    fn read_proc_comm(pid: u32) -> Option<String> {
        let raw = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }

    pub(super) fn query_active_window_info() -> ActiveWindowInfo {
        with_x11(|conn| {
            let Some(win) = conn.active_window() else {
                return ActiveWindowInfo::default();
            };
            let wm_class_atom = conn.atom("WM_CLASS");
            let (instance, class_name) =
                parse_wm_class_bytes(&conn.read_bytes_prop(win, wm_class_atom));
            let proc_name = conn.window_pid(win).and_then(read_proc_comm);
            let app_name = class_name
                .or_else(|| proc_name.clone())
                .or(instance.clone());
            let app_id = instance.or(proc_name);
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
            if conn.window_pid(win) == Some(std::process::id()) {
                return None;
            }
            Some(ForegroundWindowToken(ulong_to_usize(win) as isize))
        })
        .flatten()
    }

    pub(super) fn restore_foreground_window(
        token: ForegroundWindowToken,
    ) -> Result<(), PlatformError> {
        let raw = token.0 as usize;
        if raw == 0 {
            return Ok(());
        }
        let win = usize_to_ulong(raw);
        let restored = with_x11(|conn| {
            conn.activate_window(win);
        })
        .is_some();
        if restored {
            Ok(())
        } else {
            Err(PlatformError::Unsupported(
                "X11 display unavailable for focus restoration".to_owned(),
            ))
        }
    }

    pub(super) fn is_foreground_window(token: ForegroundWindowToken) -> bool {
        let raw = token.0 as usize;
        if raw == 0 {
            return false;
        }
        let target = usize_to_ulong(raw);
        with_x11(|conn| conn.active_window() == Some(target)).unwrap_or(false)
    }

    pub(super) fn is_own_process_foreground() -> bool {
        with_own_x11_window(|conn| {
            let Some(active) = conn.active_window() else {
                return false;
            };
            conn.window_pid(active) == Some(std::process::id())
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
            if conn.window_pid(win) == Some(std::process::id()) {
                return false;
            }
            if conn.window_has_net_wm_state(win, "_NET_WM_STATE_FULLSCREEN") {
                return true;
            }
            let Some(win_rect) = conn.window_rect(win) else {
                return false;
            };
            if let Some(monitors) = conn.query_xrandr_monitors() {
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
}

impl FocusBackend for LinuxBackend {
    fn query_active_window_info() -> ActiveWindowInfo {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::query_active_window_info()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            ActiveWindowInfo::default()
        }
    }

    fn capture_foreground_window() -> Option<ForegroundWindowToken> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::capture_foreground_window()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            None
        }
    }

    fn restore_foreground_window(token: ForegroundWindowToken) -> Result<(), PlatformError> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::restore_foreground_window(token)
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = token;
            Ok(())
        }
    }

    fn is_foreground_window(token: ForegroundWindowToken) -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::is_foreground_window(token)
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = token;
            false
        }
    }

    fn is_foreground_target_elevated(_token: ForegroundWindowToken) -> bool {
        false
    }

    fn is_own_process_foreground() -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::is_own_process_foreground()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            false
        }
    }

    fn list_running_desktop_apps() -> Vec<String> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::list_running_desktop_apps()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            Vec::new()
        }
    }

    fn foreground_caret_screen_rect() -> Option<ScreenRect> {
        None
    }

    fn is_fullscreen_app_active() -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::is_fullscreen_app_active()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            false
        }
    }
}
