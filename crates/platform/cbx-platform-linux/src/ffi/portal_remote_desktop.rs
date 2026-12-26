//! XDG Desktop Portal `RemoteDesktop` (`ConnectToEIS` + `0o600` `restore_token`) session manager
//! and sandbox detection helpers.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const PORTAL_TOKEN_REL_DIR: &str = "clipboardx";
const PORTAL_RESTORE_TOKEN_FILE: &str = "portal_remote_desktop.token";
const MAX_PORTAL_RESTORE_TOKEN_BYTES: u64 = 4096;

/// Returns `true` when the current process runs inside a Flatpak or Snap sandbox where the host
/// portal infers application identity directly from sandbox metadata instead of `Registry.Register`.
#[cfg(any(target_os = "linux", test))]
pub fn is_portal_sandboxed_env(has_flatpak_info: bool, snap_env: Option<&str>) -> bool {
    has_flatpak_info || snap_env.map(str::trim).is_some_and(|v| !v.is_empty())
}

#[cfg(target_os = "linux")]
pub(crate) fn is_running_in_portal_sandbox() -> bool {
    let has_flatpak = Path::new("/.flatpak-info").is_file();
    let snap = std::env::var("SNAP").ok();
    is_portal_sandboxed_env(has_flatpak, snap.as_deref())
}

/// Resolves the local persistence path for the XDG `RemoteDesktop` `restore_token` from
/// `$XDG_DATA_HOME/clipboardx/portal_remote_desktop.token` or
/// `$HOME/.local/share/clipboardx/portal_remote_desktop.token`.
pub fn resolve_portal_restore_token_path_from_env(
    xdg_data_home: Option<&str>,
    home: Option<&str>,
) -> Option<PathBuf> {
    if let Some(xdg) = xdg_data_home.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(
            PathBuf::from(xdg)
                .join(PORTAL_TOKEN_REL_DIR)
                .join(PORTAL_RESTORE_TOKEN_FILE),
        );
    }
    if let Some(h) = home.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(
            PathBuf::from(h)
                .join(".local")
                .join("share")
                .join(PORTAL_TOKEN_REL_DIR)
                .join(PORTAL_RESTORE_TOKEN_FILE),
        );
    }
    None
}

/// Resolves the active user's `RemoteDesktop` `restore_token` file path from process environment.
pub fn default_portal_restore_token_path() -> Option<PathBuf> {
    let xdg = std::env::var("XDG_DATA_HOME").ok();
    let home = std::env::var("HOME").ok();
    resolve_portal_restore_token_path_from_env(xdg.as_deref(), home.as_deref())
}

/// Validates that a POSIX file mode forbids all group and world access (`(mode & 0o077) == 0`).
pub const fn is_private_portal_token_mode(mode: u32) -> bool {
    (mode & 0o077) == 0
}

/// Reads and validates a persisted XDG `RemoteDesktop` `restore_token` from `path`, rejecting
/// missing, oversized, group/world-accessible, or control-character-tainted files.
pub fn read_portal_restore_token_at(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_PORTAL_RESTORE_TOKEN_BYTES {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if !is_private_portal_token_mode(meta.permissions().mode()) {
            return None;
        }
    }
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Atomically persists an XDG `RemoteDesktop` `restore_token` at `path` with strict `0o600`
/// permissions (and `0o700` parent directory permissions on Unix).
pub fn write_portal_restore_token_at(path: &Path, token: &str) -> io::Result<()> {
    let trimmed = token.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
        let _ = fs::remove_file(path);
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let tmp_path = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    if let Err(err) = file
        .write_all(trimmed.as_bytes())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) use linux_imp::send_wayland_portal_paste_shortcut;

#[cfg(target_os = "linux")]
mod linux_imp {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use cbx_domain::PlatformError;
    use cbx_platform_shared::{OrdinaryPasteDispatch, PasteShortcut};
    use zbus::blocking::{Connection, Proxy};
    use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

    use crate::ffi::dbus::has_live_dbus_session_bus;
    use crate::ffi::eis::{EisKeyboardSession, eis_paste_steps_with_v_keycode};
    use crate::ffi::portal::{
        CREATE_SESSION_TIMEOUT, PORTAL_DEST, PORTAL_OBJECT_PATH, PORTAL_REQUEST_IFACE,
        PORTAL_SESSION_IFACE, close_portal_object_best_effort, extract_session_handle,
        next_portal_token, register_portal_app_id_best_effort, subscribe_portal_signals,
        wait_for_portal_response,
    };

    const PORTAL_REMOTE_DESKTOP_IFACE: &str = "org.freedesktop.portal.RemoteDesktop";
    const REMOTE_DESKTOP_DEVICE_KEYBOARD: u32 = 1;
    const REMOTE_DESKTOP_PERSIST_UNTIL_REVOKED: u32 = 2;
    const REMOTE_DESKTOP_START_TIMEOUT: Duration = Duration::from_secs(25);
    const EIS_IO_TIMEOUT: Duration = Duration::from_secs(2);

    struct CachedRemoteDesktopEis {
        conn: Connection,
        session_path: String,
        eis: EisKeyboardSession<std::os::unix::net::UnixStream>,
    }

    impl Drop for CachedRemoteDesktopEis {
        fn drop(&mut self) {
            let _ = self.eis.disconnect();
            close_portal_object_best_effort(&self.conn, &self.session_path, PORTAL_SESSION_IFACE);
            let _ = self.conn.clone().close();
        }
    }

    static CACHED_REMOTE_DESKTOP_EIS: Mutex<Option<CachedRemoteDesktopEis>> = Mutex::new(None);

    fn extract_string_result(results: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
        let val = results.get(key)?;
        String::try_from(val.clone())
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    fn extract_u32_result(results: &HashMap<String, OwnedValue>, key: &str) -> Option<u32> {
        let val = results.get(key)?;
        u32::try_from(val.clone()).ok()
    }

    fn ensure_remote_desktop_version_supported(rd_proxy: &Proxy<'_>) -> Result<(), PlatformError> {
        let version: u32 = rd_proxy.get_property("version").map_err(|err| {
            PlatformError::unsupported(format!(
                "XDG Desktop Portal RemoteDesktop unavailable on this compositor: {err}"
            ))
        })?;
        if version < 2 {
            return Err(PlatformError::unsupported(format!(
                "XDG Desktop Portal RemoteDesktop v{version} lacks ConnectToEIS support (requires v2+)"
            )));
        }
        Ok(())
    }

    fn finish_remote_desktop_session(
        conn: &Connection,
        rd_proxy: &Proxy<'_>,
        session_path: &str,
        session_obj: zbus::zvariant::ObjectPath<'_>,
        token_path: Option<std::path::PathBuf>,
        start_results: &HashMap<String, OwnedValue>,
    ) -> Result<EisKeyboardSession<std::os::unix::net::UnixStream>, PlatformError> {
        let granted_devices = extract_u32_result(start_results, "devices").unwrap_or(0);
        if (granted_devices & REMOTE_DESKTOP_DEVICE_KEYBOARD) == 0 {
            close_portal_object_best_effort(conn, session_path, PORTAL_SESSION_IFACE);
            return Err(PlatformError::input_simulation(
                "Wayland RemoteDesktop session did not grant keyboard emulation permission"
                    .to_owned(),
            ));
        }

        if let (Some(path), Some(new_token)) = (
            token_path.as_deref(),
            extract_string_result(start_results, "restore_token"),
        ) {
            let _ = super::write_portal_restore_token_at(path, &new_token);
        }

        let eis_opts: HashMap<&str, Value<'_>> = HashMap::new();
        let zbus_fd = match rd_proxy
            .call::<_, _, zbus::zvariant::OwnedFd>("ConnectToEIS", &(session_obj, eis_opts))
        {
            Ok(fd) => fd,
            Err(err) => {
                close_portal_object_best_effort(conn, session_path, PORTAL_SESSION_IFACE);
                return Err(PlatformError::unsupported(format!(
                    "RemoteDesktop ConnectToEIS failed: {err}"
                )));
            }
        };

        let std_fd = std::os::fd::OwnedFd::from(zbus_fd);
        let stream = std::os::unix::net::UnixStream::from(std_fd);
        let _ = stream.set_read_timeout(Some(EIS_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(EIS_IO_TIMEOUT));

        let eis = match EisKeyboardSession::connect_and_bind_unix(stream) {
            Ok(session) => session,
            Err(err) => {
                close_portal_object_best_effort(conn, session_path, PORTAL_SESSION_IFACE);
                return Err(PlatformError::input_simulation(format!(
                    "EIS keyboard session handshake failed: {err}"
                )));
            }
        };
        Ok(eis)
    }

    fn establish_remote_desktop_eis(
        allow_saved_token: bool,
    ) -> Result<CachedRemoteDesktopEis, PlatformError> {
        let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        if !has_wayland {
            return Err(PlatformError::unsupported(
                "WAYLAND_DISPLAY is not active in the current session".to_owned(),
            ));
        }
        if !has_live_dbus_session_bus() {
            return Err(PlatformError::unsupported(
                "D-Bus session bus is unavailable".to_owned(),
            ));
        }

        let conn = Connection::session().map_err(|err| {
            PlatformError::unsupported(format!("D-Bus session unavailable: {err}"))
        })?;
        let _ = register_portal_app_id_best_effort(&conn);
        let rd_proxy = Proxy::new(
            &conn,
            PORTAL_DEST,
            PORTAL_OBJECT_PATH,
            PORTAL_REMOTE_DESKTOP_IFACE,
        )
        .map_err(|err| PlatformError::unsupported(format!("RemoteDesktop proxy failed: {err}")))?;

        ensure_remote_desktop_version_supported(&rd_proxy)?;

        let stop_never = AtomicBool::new(false);
        let mut sig_iter =
            subscribe_portal_signals(&conn, PORTAL_REQUEST_IFACE).map_err(|err| {
                PlatformError::input_simulation(format!(
                    "subscribe Portal Request signals failed: {err}"
                ))
            })?;

        let create_token = next_portal_token("rd_create");
        let session_token = next_portal_token("rd_sess");
        let mut create_opts: HashMap<&str, Value<'_>> = HashMap::new();
        create_opts.insert("handle_token", Value::from(create_token.as_str()));
        create_opts.insert("session_handle_token", Value::from(session_token.as_str()));

        let create_req_path = rd_proxy
            .call::<_, _, OwnedObjectPath>("CreateSession", &(create_opts,))
            .map_err(|err| {
                PlatformError::unsupported(format!("RemoteDesktop CreateSession failed: {err}"))
            })?;
        let session_path = match wait_for_portal_response(
            &conn,
            &mut sig_iter,
            create_req_path.as_str(),
            &stop_never,
            CREATE_SESSION_TIMEOUT,
        ) {
            Ok((0, results)) => extract_session_handle(&results).ok_or_else(|| {
                PlatformError::input_simulation(
                    "RemoteDesktop CreateSession returned empty session_handle".to_owned(),
                )
            })?,
            Ok((code, _)) => {
                return Err(PlatformError::input_simulation(format!(
                    "RemoteDesktop CreateSession rejected (code {code})"
                )));
            }
            Err(err) => return Err(PlatformError::input_simulation(err)),
        };

        let Ok(session_obj) = zbus::zvariant::ObjectPath::try_from(session_path.as_str()) else {
            close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
            return Err(PlatformError::input_simulation(
                "invalid RemoteDesktop session object path".to_owned(),
            ));
        };

        let token_path = super::default_portal_restore_token_path();
        let saved_token = allow_saved_token
            .then(|| {
                token_path
                    .as_deref()
                    .and_then(super::read_portal_restore_token_at)
            })
            .flatten();

        let select_token = next_portal_token("rd_select");
        let mut select_opts: HashMap<&str, Value<'_>> = HashMap::new();
        select_opts.insert("handle_token", Value::from(select_token.as_str()));
        select_opts.insert("types", Value::from(REMOTE_DESKTOP_DEVICE_KEYBOARD));
        select_opts.insert(
            "persist_mode",
            Value::from(REMOTE_DESKTOP_PERSIST_UNTIL_REVOKED),
        );
        if let Some(ref tok) = saved_token {
            select_opts.insert("restore_token", Value::from(tok.as_str()));
        }

        let select_req_path = match rd_proxy
            .call::<_, _, OwnedObjectPath>("SelectDevices", &(session_obj.clone(), select_opts))
        {
            Ok(p) => p,
            Err(err) => {
                close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
                return Err(PlatformError::input_simulation(format!(
                    "RemoteDesktop SelectDevices failed: {err}"
                )));
            }
        };
        if let Err(err) = match wait_for_portal_response(
            &conn,
            &mut sig_iter,
            select_req_path.as_str(),
            &stop_never,
            CREATE_SESSION_TIMEOUT,
        ) {
            Ok((0, _)) => Ok(()),
            Ok((code, _)) => Err(PlatformError::input_simulation(format!(
                "RemoteDesktop SelectDevices rejected (code {code})"
            ))),
            Err(reason) => Err(PlatformError::input_simulation(reason)),
        } {
            close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
            if saved_token.is_some() {
                if let Some(ref p) = token_path {
                    let _ = std::fs::remove_file(p);
                }
                return establish_remote_desktop_eis(false);
            }
            return Err(err);
        }

        let start_token = next_portal_token("rd_start");
        let mut start_opts: HashMap<&str, Value<'_>> = HashMap::new();
        start_opts.insert("handle_token", Value::from(start_token.as_str()));

        let start_req_path = match rd_proxy
            .call::<_, _, OwnedObjectPath>("Start", &(session_obj.clone(), "", start_opts))
        {
            Ok(p) => p,
            Err(err) => {
                close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
                return Err(PlatformError::input_simulation(format!(
                    "RemoteDesktop Start failed: {err}"
                )));
            }
        };

        let start_results = match wait_for_portal_response(
            &conn,
            &mut sig_iter,
            start_req_path.as_str(),
            &stop_never,
            REMOTE_DESKTOP_START_TIMEOUT,
        ) {
            Ok((0, results)) => results,
            Ok((1, _)) => {
                close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
                return Err(PlatformError::input_simulation(
                    "Wayland RemoteDesktop input permission was denied or cancelled".to_owned(),
                ));
            }
            Ok((code, _)) => {
                close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
                if saved_token.is_some() {
                    if let Some(ref p) = token_path {
                        let _ = std::fs::remove_file(p);
                    }
                    return establish_remote_desktop_eis(false);
                }
                return Err(PlatformError::input_simulation(format!(
                    "RemoteDesktop Start rejected (code {code})"
                )));
            }
            Err(reason) => {
                close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
                return Err(PlatformError::input_simulation(reason));
            }
        };
        drop(sig_iter);

        let eis = finish_remote_desktop_session(
            &conn,
            &rd_proxy,
            session_path.as_str(),
            session_obj,
            token_path,
            &start_results,
        )?;

        Ok(CachedRemoteDesktopEis {
            conn,
            session_path,
            eis,
        })
    }

    /// Sends a layout-aware Wayland paste chord (`Ctrl+V` or `Ctrl+Shift+V`) using the active
    /// `ei_keyboard.keymap`'s resolved `'v'` evdev keycode when available.
    pub(crate) fn send_wayland_portal_paste_shortcut(
        shortcut: PasteShortcut,
        dispatch: &OrdinaryPasteDispatch<'_>,
    ) -> Result<(), PlatformError> {
        let mut guard = CACHED_REMOTE_DESKTOP_EIS.lock().map_err(|_| {
            PlatformError::input_simulation("Wayland EIS session mutex poisoned".to_owned())
        })?;

        if let Some(active) = guard.as_mut() {
            if active.eis.pump_unix_pending_events().is_ok() {
                let steps =
                    eis_paste_steps_with_v_keycode(shortcut, active.eis.resolved_v_keycode());
                let mut attempted = false;
                let result = dispatch(&mut || {
                    attempted = true;
                    active.eis.send_key_steps(&steps).map_err(|err| {
                        PlatformError::input_simulation(format!(
                            "Wayland EIS key injection failed: {err}"
                        ))
                    })
                });
                if result.is_ok() || !attempted {
                    return result;
                }
            }
            *guard = None;
        }

        let mut fresh = establish_remote_desktop_eis(true)?;
        let steps = eis_paste_steps_with_v_keycode(shortcut, fresh.eis.resolved_v_keycode());
        let mut attempted = false;
        let result = dispatch(&mut || {
            attempted = true;
            fresh.eis.send_key_steps(&steps).map_err(|err| {
                PlatformError::input_simulation(format!("Wayland EIS key injection failed: {err}"))
            })
        });
        // Retain a negotiated session when clipboard authorization alone refused dispatch.
        if result.is_ok() || !attempted {
            *guard = Some(fresh);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counterexample_portal_sandbox_detector_identifies_flatpak_and_snap() {
        assert!(is_portal_sandboxed_env(true, None));
        assert!(is_portal_sandboxed_env(false, Some("/snap/clipboardx/12")));
        assert!(!is_portal_sandboxed_env(false, None));
        assert!(!is_portal_sandboxed_env(false, Some("   ")));
    }
}
