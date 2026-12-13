//! XDG Desktop Portal `GlobalShortcuts` and `RemoteDesktop` (`ConnectToEIS` + `0o600`
//! `restore_token`) D-Bus session helpers.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use cbx_model::HotkeyEventKind;
use cbx_platform_shared::{
    CanonicalKey, HotkeyRegistrationIssue, is_reserved_system_hotkey, parse_hotkey_spec,
};

pub const PORTAL_APP_ID: &str = "dev.clipboardx.ClipboardX";
pub const PORTAL_HOST_REGISTRY_IFACE: &str = "org.freedesktop.host.portal.Registry";
pub const PORTAL_SHORTCUT_ID_TOGGLE: &str = "toggle_panel";
pub const PORTAL_SHORTCUT_ID_COMPACT: &str = "toggle_compact";
pub const PORTAL_SHORTCUT_ID_PAUSE: &str = "toggle_pause";
pub const PORTAL_SHORTCUT_ID_QUEUE: &str = "clipboardx-queue-advance";

const PORTAL_DESKTOP_FILENAME: &str = "dev.clipboardx.ClipboardX.desktop";
const DEFAULT_XDG_DATA_DIRS: &str = "/usr/local/share:/usr/share";

/// Validates that `app_id` satisfies Freedesktop / `xdg-desktop-portal` reverse-DNS application ID
/// rules (at least two dot-separated segments, ASCII identifier characters, `<= 255` bytes).
pub fn is_valid_portal_app_id(app_id: &str) -> bool {
    if app_id.is_empty() || app_id.len() > 255 || !app_id.contains('.') {
        return false;
    }
    let mut segments = 0usize;
    for seg in app_id.split('.') {
        let mut bytes = seg.bytes();
        let Some(first) = bytes.next() else {
            return false;
        };
        if !(first.is_ascii_alphabetic() || first == b'_') {
            return false;
        }
        if !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            return false;
        }
        segments += 1;
    }
    segments >= 2
}

/// Resolves the user-level `.desktop` entry path for [`PORTAL_APP_ID`] under
/// `$XDG_DATA_HOME/applications/` or `$HOME/.local/share/applications/`.
pub fn resolve_user_desktop_entry_path_from_env(
    xdg_data_home: Option<&str>,
    home: Option<&str>,
) -> Option<PathBuf> {
    if let Some(xdg) = xdg_data_home.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(
            PathBuf::from(xdg)
                .join("applications")
                .join(PORTAL_DESKTOP_FILENAME),
        );
    }
    if let Some(h) = home.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(
            PathBuf::from(h)
                .join(".local")
                .join("share")
                .join("applications")
                .join(PORTAL_DESKTOP_FILENAME),
        );
    }
    None
}

/// Builds the ordered XDG desktop-entry search paths for [`PORTAL_APP_ID`] across user and system
/// data directories.
pub fn desktop_entry_search_paths_from_env(
    xdg_data_home: Option<&str>,
    home: Option<&str>,
    xdg_data_dirs: Option<&str>,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(user_path) = resolve_user_desktop_entry_path_from_env(xdg_data_home, home) {
        paths.push(user_path);
    }
    let dirs = xdg_data_dirs
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_XDG_DATA_DIRS);
    for dir in dirs.split(':') {
        let trimmed = dir.trim();
        if trimmed.is_empty() {
            continue;
        }
        let candidate = PathBuf::from(trimmed)
            .join("applications")
            .join(PORTAL_DESKTOP_FILENAME);
        if !paths.contains(&candidate) {
            paths.push(candidate);
        }
    }
    paths
}

/// Formats an executable path for a Freedesktop Desktop Entry `Exec=` value, rejecting control
/// characters and applying Desktop Entry quoting and `%` escaping when needed.
pub fn format_desktop_entry_exec_arg(exec_path: &Path) -> Option<String> {
    cbx_platform_shared::format_freedesktop_desktop_exec_arg(exec_path)
}

const PORTAL_MANAGED_DESKTOP_MARKER: &str = "# Managed by ClipboardX";

/// Renders a hidden (`NoDisplay=true`) user-level Freedesktop `.desktop` file so bare tarballs and
/// AppImages can register [`PORTAL_APP_ID`] with `org.freedesktop.portal.Registry` without
/// polluting the desktop launcher menu.
pub fn render_portal_desktop_entry(exec_path: &Path) -> Option<String> {
    let exec_arg = format_desktop_entry_exec_arg(exec_path)?;
    Some(format!(
        "[Desktop Entry]\n{PORTAL_MANAGED_DESKTOP_MARKER}\nType=Application\nName=ClipboardX\nComment=Offline-first clipboard manager\nExec={exec_arg}\nStartupWMClass=clipboardx\nNoDisplay=true\nCategories=Utility;\n"
    ))
}

/// Ensures a `.desktop` entry for [`PORTAL_APP_ID`] exists in `search_paths`.
///
/// - Never creates or modifies a user entry when a system-level entry already exists in another
///   XDG data directory.
/// - Never overwrites a hand-authored or externally managed `user_target` lacking the managed
///   marker comment (fail-closed on unreadable files).
/// - Atomically refreshes a ClipboardX-managed `user_target` when the executable path changes
///   (e.g. moving a portable tarball or upgrading a versioned `.AppImage`).
pub fn ensure_portal_desktop_entry_in(
    search_paths: &[PathBuf],
    user_target: &Path,
    exec_path: &Path,
) -> io::Result<bool> {
    if search_paths.iter().any(|p| p != user_target && p.is_file()) {
        return Ok(false);
    }
    let Some(content) = render_portal_desktop_entry(exec_path) else {
        return Ok(false);
    };
    if user_target.is_file() {
        let Ok(existing) = fs::read_to_string(user_target) else {
            return Ok(false);
        };
        if !existing.contains(PORTAL_MANAGED_DESKTOP_MARKER) || existing == content {
            return Ok(false);
        }
    }
    if let Some(parent) = user_target.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_path = user_target.with_extension(format!("desktop.tmp.{}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp_path)?;
    if let Err(err) = file
        .write_all(content.as_bytes())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp_path, user_target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(true)
}

/// Sanitizes a D-Bus unique connection name (e.g. `":1.142"`) into the XDG Portal sender token
/// format (`"1_142"`).
pub fn sanitize_dbus_sender_token(unique_name: &str) -> String {
    unique_name
        .trim_start_matches(':')
        .chars()
        .map(|ch| if ch == '.' { '_' } else { ch })
        .collect()
}

/// Converts a ClipboardX shortcut specification (e.g. `"Alt+V"`, `"Ctrl+\\"`, `"Win+Shift+V"`,
/// `"F8"`) into an XDG Desktop Portal `GlobalShortcuts` `preferred_trigger` string (e.g.
/// `"ALT+v"`, `"CTRL+backslash"`, `"LOGO+SHIFT+v"`, `"F8"`).
///
/// Matches the cross-platform hotkey policy: requires at least one modifier unless the key is a
/// standalone function key (`F1..=F12`), and always rejects reserved system shortcuts.
pub fn to_xdg_portal_preferred_trigger(spec: &str) -> Option<String> {
    if is_reserved_system_hotkey(spec) {
        return None;
    }
    let parsed = parse_hotkey_spec(spec)?;
    let key_sym = portal_keysym_name(parsed.key)?;
    let mut parts = Vec::with_capacity(5);
    if parsed.modifiers.meta {
        parts.push("LOGO");
    }
    if parsed.modifiers.ctrl {
        parts.push("CTRL");
    }
    if parsed.modifiers.alt {
        parts.push("ALT");
    }
    if parsed.modifiers.shift {
        parts.push("SHIFT");
    }
    let is_fkey =
        key_sym.starts_with('F') && key_sym.as_bytes().get(1).is_some_and(u8::is_ascii_digit);
    if parts.is_empty() && !is_fkey {
        return None;
    }
    parts.push(key_sym);
    Some(parts.join("+"))
}

const fn portal_keysym_name(key: CanonicalKey) -> Option<&'static str> {
    match key {
        CanonicalKey::KeyA => Some("a"),
        CanonicalKey::KeyB => Some("b"),
        CanonicalKey::KeyC => Some("c"),
        CanonicalKey::KeyD => Some("d"),
        CanonicalKey::KeyE => Some("e"),
        CanonicalKey::KeyF => Some("f"),
        CanonicalKey::KeyG => Some("g"),
        CanonicalKey::KeyH => Some("h"),
        CanonicalKey::KeyI => Some("i"),
        CanonicalKey::KeyJ => Some("j"),
        CanonicalKey::KeyK => Some("k"),
        CanonicalKey::KeyL => Some("l"),
        CanonicalKey::KeyM => Some("m"),
        CanonicalKey::KeyN => Some("n"),
        CanonicalKey::KeyO => Some("o"),
        CanonicalKey::KeyP => Some("p"),
        CanonicalKey::KeyQ => Some("q"),
        CanonicalKey::KeyR => Some("r"),
        CanonicalKey::KeyS => Some("s"),
        CanonicalKey::KeyT => Some("t"),
        CanonicalKey::KeyU => Some("u"),
        CanonicalKey::KeyV => Some("v"),
        CanonicalKey::KeyW => Some("w"),
        CanonicalKey::KeyX => Some("x"),
        CanonicalKey::KeyY => Some("y"),
        CanonicalKey::KeyZ => Some("z"),
        CanonicalKey::Digit0 => Some("0"),
        CanonicalKey::Digit1 => Some("1"),
        CanonicalKey::Digit2 => Some("2"),
        CanonicalKey::Digit3 => Some("3"),
        CanonicalKey::Digit4 => Some("4"),
        CanonicalKey::Digit5 => Some("5"),
        CanonicalKey::Digit6 => Some("6"),
        CanonicalKey::Digit7 => Some("7"),
        CanonicalKey::Digit8 => Some("8"),
        CanonicalKey::Digit9 => Some("9"),
        CanonicalKey::F1 => Some("F1"),
        CanonicalKey::F2 => Some("F2"),
        CanonicalKey::F3 => Some("F3"),
        CanonicalKey::F4 => Some("F4"),
        CanonicalKey::F5 => Some("F5"),
        CanonicalKey::F6 => Some("F6"),
        CanonicalKey::F7 => Some("F7"),
        CanonicalKey::F8 => Some("F8"),
        CanonicalKey::F9 => Some("F9"),
        CanonicalKey::F10 => Some("F10"),
        CanonicalKey::F11 => Some("F11"),
        CanonicalKey::F12 => Some("F12"),
        CanonicalKey::Space => Some("space"),
        CanonicalKey::Tab => Some("Tab"),
        CanonicalKey::Enter => Some("Return"),
        CanonicalKey::Backspace => Some("BackSpace"),
        CanonicalKey::Escape => None,
        CanonicalKey::Insert => Some("Insert"),
        CanonicalKey::Delete => Some("Delete"),
        CanonicalKey::Home => Some("Home"),
        CanonicalKey::End => Some("End"),
        CanonicalKey::PageUp => Some("Prior"),
        CanonicalKey::PageDown => Some("Next"),
        CanonicalKey::ArrowUp => Some("Up"),
        CanonicalKey::ArrowDown => Some("Down"),
        CanonicalKey::ArrowLeft => Some("Left"),
        CanonicalKey::ArrowRight => Some("Right"),
        CanonicalKey::Backslash => Some("backslash"),
        CanonicalKey::Backquote => Some("grave"),
        CanonicalKey::Minus => Some("minus"),
        CanonicalKey::Equal => Some("equal"),
        CanonicalKey::BracketLeft => Some("bracketleft"),
        CanonicalKey::BracketRight => Some("bracketright"),
        CanonicalKey::Semicolon => Some("semicolon"),
        CanonicalKey::Quote => Some("apostrophe"),
        CanonicalKey::Comma => Some("comma"),
        CanonicalKey::Period => Some("period"),
        CanonicalKey::Slash => Some("slash"),
    }
}

/// Maps XDG Portal `Activated` / `Deactivated` shortcut identifiers to [`HotkeyEventKind`].
pub fn map_portal_shortcut_signal(shortcut_id: &str, activated: bool) -> Option<HotkeyEventKind> {
    match (shortcut_id, activated) {
        (PORTAL_SHORTCUT_ID_TOGGLE, true) => Some(HotkeyEventKind::TogglePanelPressed),
        (PORTAL_SHORTCUT_ID_TOGGLE, false) => Some(HotkeyEventKind::TogglePanelReleased),
        (PORTAL_SHORTCUT_ID_COMPACT, true) => Some(HotkeyEventKind::ToggleCompactPressed),
        (PORTAL_SHORTCUT_ID_PAUSE, true) => Some(HotkeyEventKind::TogglePausePressed),
        (PORTAL_SHORTCUT_ID_QUEUE, true) => Some(HotkeyEventKind::AdvancePasteQueuePressed),
        _ => None,
    }
}

/// Evaluates a Portal `BindShortcuts` response (`response_code`, `bound_ids`) against the
/// requested shortcut slots, surfacing user cancellation (`response_code == 1`), primary toggle
/// failure, or partial secondary slot omissions as structured [`HotkeyRegistrationIssue`] items.
pub fn evaluate_portal_bound_shortcuts(
    requested: &[(&str, HotkeyEventKind, &str)],
    bound_ids: &[&str],
    response_code: u32,
) -> Result<Vec<HotkeyRegistrationIssue>, (Option<HotkeyEventKind>, String, String)> {
    let primary_shortcut = requested
        .first()
        .map(|(_, _, spec)| (*spec).to_owned())
        .unwrap_or_default();
    if response_code == 1 {
        return Err((
            Some(HotkeyEventKind::TogglePanelPressed),
            primary_shortcut,
            "Wayland GlobalShortcuts portal prompt was cancelled by the user".to_owned(),
        ));
    }
    if response_code != 0 {
        return Err((
            Some(HotkeyEventKind::TogglePanelPressed),
            primary_shortcut,
            format!(
                "Wayland GlobalShortcuts portal rejected shortcut binding (code {response_code})"
            ),
        ));
    }

    let mut partial_issues = Vec::new();
    for &(id, slot, spec) in requested {
        let is_bound = bound_ids.contains(&id);
        if !is_bound {
            if id == PORTAL_SHORTCUT_ID_TOGGLE {
                return Err((
                    Some(slot),
                    spec.to_owned(),
                    format!("primary toggle shortcut '{spec}' was not bound by the desktop portal"),
                ));
            }
            partial_issues.push(HotkeyRegistrationIssue {
                slot: Some(slot),
                shortcut: spec.to_owned(),
                reason: format!(
                    "secondary shortcut '{spec}' was left unbound or conflicted in the desktop portal"
                ),
            });
        }
    }
    Ok(partial_issues)
}

const PORTAL_TOKEN_REL_DIR: &str = "clipboardx";
const PORTAL_RESTORE_TOKEN_FILE: &str = "portal_remote_desktop.token";
const MAX_PORTAL_RESTORE_TOKEN_BYTES: u64 = 4096;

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

/// RAII deadline watchdog that interrupts a blocking portal wait if `timeout` elapses before
/// the guard is dropped, waking immediately without waiting for `timeout` on normal completion.
#[cfg(any(target_os = "linux", test))]
pub(crate) struct PortalWaitWatchdog {
    state: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    timed_out: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(any(target_os = "linux", test))]
impl PortalWaitWatchdog {
    pub(crate) fn arm(
        timeout: std::time::Duration,
        on_timeout: impl FnOnce() + Send + 'static,
    ) -> Self {
        let state = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let timed_out = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let st_bg = std::sync::Arc::clone(&state);
        let to_bg = std::sync::Arc::clone(&timed_out);
        let handle = std::thread::Builder::new()
            .name("cbx-portal-watchdog".to_owned())
            .spawn(move || {
                let (lock, cvar) = &*st_bg;
                if let Ok(guard) = lock.lock()
                    && let Ok((cancelled, _)) = cvar.wait_timeout_while(guard, timeout, |c| !*c)
                    && !*cancelled
                {
                    to_bg.store(true, std::sync::atomic::Ordering::Release);
                    on_timeout();
                }
            })
            .ok();
        Self {
            state,
            timed_out,
            handle,
        }
    }

    pub(crate) fn was_timed_out(&self) -> bool {
        self.timed_out.load(std::sync::atomic::Ordering::Acquire)
    }
}

#[cfg(any(target_os = "linux", test))]
impl Drop for PortalWaitWatchdog {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut cancelled) = lock.lock() {
            *cancelled = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take()
            && handle.thread().id() != std::thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux_imp::{send_wayland_portal_eis_steps, try_register_portal_hotkeys_with_queue};

#[cfg(target_os = "linux")]
mod linux_imp {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use cbx_model::{HotkeyEventKind, PlatformError};
    use cbx_platform_shared::{
        HotkeyRegistrationIssue, HotkeyRegistrationIssueCallback, HotkeySubscription,
    };
    use crossbeam_channel::{Receiver, Sender};
    use zbus::blocking::{Connection, MessageIterator, Proxy};
    use zbus::message::Type as MessageType;
    use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

    use super::{
        PORTAL_APP_ID, PORTAL_HOST_REGISTRY_IFACE, PORTAL_SHORTCUT_ID_COMPACT,
        PORTAL_SHORTCUT_ID_PAUSE, PORTAL_SHORTCUT_ID_QUEUE, PORTAL_SHORTCUT_ID_TOGGLE,
        desktop_entry_search_paths_from_env, ensure_portal_desktop_entry_in,
        evaluate_portal_bound_shortcuts, map_portal_shortcut_signal,
        resolve_user_desktop_entry_path_from_env, sanitize_dbus_sender_token,
        to_xdg_portal_preferred_trigger,
    };
    use crate::ffi::dbus::has_live_dbus_session_bus;

    const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
    const PORTAL_OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
    const PORTAL_GLOBAL_SHORTCUTS_IFACE: &str = "org.freedesktop.portal.GlobalShortcuts";
    const PORTAL_REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
    const PORTAL_SESSION_IFACE: &str = "org.freedesktop.portal.Session";

    fn ensure_default_portal_desktop_entry() {
        let xdg_data_home = std::env::var("XDG_DATA_HOME").ok();
        let home = std::env::var("HOME").ok();
        let xdg_data_dirs = std::env::var("XDG_DATA_DIRS").ok();
        let Some(user_target) =
            resolve_user_desktop_entry_path_from_env(xdg_data_home.as_deref(), home.as_deref())
        else {
            return;
        };
        let search_paths = desktop_entry_search_paths_from_env(
            xdg_data_home.as_deref(),
            home.as_deref(),
            xdg_data_dirs.as_deref(),
        );
        let exec_path = std::env::var_os("APPIMAGE")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_file())
            .or_else(|| std::env::current_exe().ok());
        let Some(exec_path) = exec_path else {
            return;
        };
        match ensure_portal_desktop_entry_in(&search_paths, &user_target, &exec_path) {
            Ok(true) => tracing::debug!(
                app_id = PORTAL_APP_ID,
                "created user-level desktop entry for XDG Portal app_id registration"
            ),
            Ok(false) => {}
            Err(err) => tracing::debug!(
                error = %err,
                "skipped user-level desktop entry creation for XDG Portal"
            ),
        }
    }

    /// Registers [`PORTAL_APP_ID`] with `org.freedesktop.host.portal.Registry` on `conn` before
    /// the first portal method call so unsandboxed tarballs/AppImages satisfy `xdg-desktop-portal`
    /// 1.18+ `GlobalShortcuts` / `RemoteDesktop` app-id checks.
    fn register_portal_app_id_best_effort(conn: &Connection) {
        ensure_default_portal_desktop_entry();
        let Ok(registry_proxy) = Proxy::new(
            conn,
            PORTAL_DEST,
            PORTAL_OBJECT_PATH,
            PORTAL_HOST_REGISTRY_IFACE,
        ) else {
            return;
        };
        let opts: HashMap<&str, Value<'_>> = HashMap::new();
        match registry_proxy.call::<_, _, ()>("Register", &(PORTAL_APP_ID, opts)) {
            Ok(()) => tracing::info!(
                app_id = PORTAL_APP_ID,
                interface = PORTAL_HOST_REGISTRY_IFACE,
                "registered application ID with XDG Host Portal Registry"
            ),
            Err(err) => tracing::warn!(
                app_id = PORTAL_APP_ID,
                interface = PORTAL_HOST_REGISTRY_IFACE,
                error = %err,
                "XDG Host Portal Registry.Register returned error"
            ),
        }
    }

    const CREATE_SESSION_TIMEOUT: Duration = Duration::from_secs(4);
    const BIND_SHORTCUTS_TIMEOUT: Duration = Duration::from_secs(30);

    static PORTAL_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

    fn next_portal_token(prefix: &str) -> String {
        let seq = PORTAL_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
        format!("cbx_{prefix}_{}_{seq}", std::process::id())
    }

    fn expected_request_path(conn: &Connection, token: &str) -> Option<String> {
        let unique = conn.unique_name()?;
        let sender = sanitize_dbus_sender_token(unique.as_str());
        Some(format!(
            "/org/freedesktop/portal/desktop/request/{sender}/{token}"
        ))
    }

    fn subscribe_portal_signals(conn: &Connection, iface: &str) -> zbus::Result<MessageIterator> {
        let rule = zbus::MatchRule::builder()
            .msg_type(MessageType::Signal)
            .interface(iface)
            .map(|b| b.build())
            .unwrap_or_else(|_| {
                zbus::MatchRule::builder()
                    .msg_type(MessageType::Signal)
                    .build()
            });
        MessageIterator::for_match_rule(rule, conn, Some(64))
    }

    fn close_portal_object_best_effort(conn: &Connection, path: &str, iface: &str) {
        if let Ok(proxy) = Proxy::new(conn, PORTAL_DEST, path, iface) {
            let _: Result<(), _> = proxy.call("Close", &());
        }
    }

    fn wait_for_portal_response(
        conn: &Connection,
        iter: &mut MessageIterator,
        request_path: &str,
        stop_flag: &AtomicBool,
        timeout: Duration,
    ) -> Result<(u32, HashMap<String, OwnedValue>), String> {
        let deadline = Instant::now() + timeout;
        let conn_timeout = conn.clone();
        let req_timeout = request_path.to_owned();
        let watchdog = super::PortalWaitWatchdog::arm(timeout, move || {
            close_portal_object_best_effort(&conn_timeout, &req_timeout, PORTAL_REQUEST_IFACE);
            let _ = conn_timeout.close();
        });
        while Instant::now() < deadline {
            if stop_flag.load(Ordering::Acquire) {
                drop(watchdog);
                close_portal_object_best_effort(conn, request_path, PORTAL_REQUEST_IFACE);
                return Err("Wayland portal request cancelled".to_owned());
            }
            let Some(msg_res) = iter.next() else {
                break;
            };
            let Ok(msg) = msg_res else {
                continue;
            };
            let header = msg.header();
            if header.message_type() != MessageType::Signal {
                continue;
            }
            let path_matches = header.path().is_some_and(|p| p.as_str() == request_path);
            let iface_matches = header
                .interface()
                .is_some_and(|i| i.as_str() == PORTAL_REQUEST_IFACE);
            let member_matches = header.member().is_some_and(|m| m.as_str() == "Response");
            if path_matches
                && iface_matches
                && member_matches
                && let Ok((code, results)) = msg
                    .body()
                    .deserialize::<(u32, HashMap<String, OwnedValue>)>()
            {
                return Ok((code, results));
            }
        }
        let timed_out = watchdog.was_timed_out();
        drop(watchdog);
        if stop_flag.load(Ordering::Acquire) && !timed_out {
            close_portal_object_best_effort(conn, request_path, PORTAL_REQUEST_IFACE);
            return Err("Wayland portal request cancelled".to_owned());
        }
        close_portal_object_best_effort(conn, request_path, PORTAL_REQUEST_IFACE);
        Err("timed out waiting for XDG Desktop Portal response".to_owned())
    }

    fn extract_bound_shortcut_ids(results: &HashMap<String, OwnedValue>) -> Vec<String> {
        let Some(val) = results.get("shortcuts") else {
            return Vec::new();
        };
        if let Ok(entries) = <Vec<(String, HashMap<String, OwnedValue>)>>::try_from(val.clone()) {
            return entries.into_iter().map(|(id, _)| id).collect();
        }
        Vec::new()
    }

    fn extract_session_handle(results: &HashMap<String, OwnedValue>) -> Option<String> {
        let val = results.get("session_handle")?;
        if let Ok(s) = String::try_from(val.clone())
            && !s.is_empty()
        {
            return Some(s);
        }
        if let Ok(p) = OwnedObjectPath::try_from(val.clone()) {
            let s = p.as_str().to_owned();
            if !s.is_empty() {
                return Some(s);
            }
        }
        None
    }

    struct PortalHotkeySubscription {
        rx: Receiver<HotkeyEventKind>,
        conn: Connection,
        stop_flag: Arc<AtomicBool>,
        toggle_held: Arc<AtomicBool>,
        active_request_path: Arc<Mutex<Option<String>>>,
        active_session_path: Arc<Mutex<Option<String>>>,
        worker: Mutex<Option<JoinHandle<()>>>,
    }

    impl HotkeySubscription for PortalHotkeySubscription {
        fn poll_event(&self) -> Option<HotkeyEventKind> {
            self.rx.try_recv().ok()
        }
    }

    impl Drop for PortalHotkeySubscription {
        fn drop(&mut self) {
            self.stop_flag.store(true, Ordering::Release);
            self.toggle_held.store(false, Ordering::Release);

            let req_path = self
                .active_request_path
                .lock()
                .ok()
                .and_then(|mut g| g.take());
            let sess_path = self
                .active_session_path
                .lock()
                .ok()
                .and_then(|mut g| g.take());
            if let Some(req) = req_path {
                close_portal_object_best_effort(&self.conn, &req, PORTAL_REQUEST_IFACE);
            }
            if let Some(sess) = sess_path {
                close_portal_object_best_effort(&self.conn, &sess, PORTAL_SESSION_IFACE);
            }
            // Closing the dedicated portal connection immediately terminates blocking
            // `MessageIterator::next()` calls in the worker thread so `join()` never deadlocks.
            let _ = self.conn.clone().close();

            if let Ok(mut slot) = self.worker.lock()
                && let Some(handle) = slot.take()
                && handle.thread().id() != thread::current().id()
            {
                let _ = handle.join();
            }
        }
    }

    pub(crate) fn try_register_portal_hotkeys_with_queue(
        toggle_spec: &str,
        compact_spec: &str,
        pause_spec: &str,
        queue_spec: Option<&str>,
        required_slot: Option<HotkeyEventKind>,
        toggle_held: Arc<AtomicBool>,
        on_issue: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
        let toggle_trigger = to_xdg_portal_preferred_trigger(toggle_spec)
            .ok_or_else(|| PlatformError::Hotkey(format!("unsupported hotkey '{toggle_spec}'")))?;
        let compact_trigger = to_xdg_portal_preferred_trigger(compact_spec)
            .ok_or_else(|| PlatformError::Hotkey(format!("unsupported hotkey '{compact_spec}'")))?;
        let pause_trigger = to_xdg_portal_preferred_trigger(pause_spec)
            .ok_or_else(|| PlatformError::Hotkey(format!("unsupported hotkey '{pause_spec}'")))?;
        let queue_pair = match queue_spec.map(str::trim).filter(|s| !s.is_empty()) {
            Some(q_spec) => {
                let q_trigger = to_xdg_portal_preferred_trigger(q_spec).ok_or_else(|| {
                    PlatformError::Hotkey(format!("unsupported hotkey '{q_spec}'"))
                })?;
                Some((q_spec.to_owned(), q_trigger))
            }
            None => None,
        };

        if !has_live_dbus_session_bus() {
            return Err(PlatformError::Unsupported(
                "D-Bus session bus is unavailable".to_owned(),
            ));
        }

        let conn = Connection::session().map_err(|err| {
            PlatformError::Unsupported(format!("D-Bus session unavailable: {err}"))
        })?;
        register_portal_app_id_best_effort(&conn);
        let portal_proxy = Proxy::new(
            &conn,
            PORTAL_DEST,
            PORTAL_OBJECT_PATH,
            PORTAL_GLOBAL_SHORTCUTS_IFACE,
        )
        .map_err(|err| PlatformError::Unsupported(format!("Portal proxy failed: {err}")))?;

        let version: u32 = portal_proxy.get_property("version").map_err(|err| {
            PlatformError::Unsupported(format!(
                "XDG Desktop Portal GlobalShortcuts unavailable on this compositor: {err}"
            ))
        })?;
        if version == 0 {
            return Err(PlatformError::Unsupported(
                "XDG Desktop Portal GlobalShortcuts reported version 0".to_owned(),
            ));
        }

        let (tx, rx) = crossbeam_channel::bounded::<HotkeyEventKind>(32);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let active_request_path = Arc::new(Mutex::new(None));
        let active_session_path = Arc::new(Mutex::new(None));

        let worker_stop = Arc::clone(&stop_flag);
        let worker_held = Arc::clone(&toggle_held);
        let worker_req = Arc::clone(&active_request_path);
        let worker_sess = Arc::clone(&active_session_path);
        let specs_owned = (
            toggle_spec.to_owned(),
            toggle_trigger,
            compact_spec.to_owned(),
            compact_trigger,
            pause_spec.to_owned(),
            pause_trigger,
        );

        let sub_conn = conn.clone();
        let params = PortalWorkerParams {
            conn,
            specs: specs_owned,
            queue: queue_pair,
            required_slot,
            tx,
            stop_flag: worker_stop,
            toggle_held: worker_held,
            active_request_path: worker_req,
            active_session_path: worker_sess,
            on_issue,
        };

        let worker = thread::Builder::new()
            .name("cbx-wayland-portal-shortcuts".to_owned())
            .spawn(move || {
                run_portal_session_worker(params);
            })
            .map_err(|err| {
                PlatformError::Hotkey(format!("spawn Wayland portal hotkey worker failed: {err}"))
            })?;

        Ok(Box::new(PortalHotkeySubscription {
            rx,
            conn: sub_conn,
            stop_flag,
            toggle_held,
            active_request_path,
            active_session_path,
            worker: Mutex::new(Some(worker)),
        }))
    }

    struct PortalWorkerParams {
        conn: Connection,
        specs: (String, String, String, String, String, String),
        queue: Option<(String, String)>,
        required_slot: Option<HotkeyEventKind>,
        tx: Sender<HotkeyEventKind>,
        stop_flag: Arc<AtomicBool>,
        toggle_held: Arc<AtomicBool>,
        active_request_path: Arc<Mutex<Option<String>>>,
        active_session_path: Arc<Mutex<Option<String>>>,
        on_issue: HotkeyRegistrationIssueCallback,
    }

    fn run_portal_session_worker(params: PortalWorkerParams) {
        let PortalWorkerParams {
            conn,
            specs,
            queue,
            required_slot,
            tx,
            stop_flag,
            toggle_held,
            active_request_path,
            active_session_path,
            on_issue,
        } = params;
        let (toggle_spec, toggle_trig, compact_spec, compact_trig, pause_spec, pause_trig) = specs;
        let Ok(portal_proxy) = Proxy::new(
            &conn,
            PORTAL_DEST,
            PORTAL_OBJECT_PATH,
            PORTAL_GLOBAL_SHORTCUTS_IFACE,
        ) else {
            return;
        };

        let create_token = next_portal_token("req_create");
        let session_token = next_portal_token("sess");
        let Some(expected_create_req) = expected_request_path(&conn, &create_token) else {
            return;
        };
        let Ok(mut sig_iter) = subscribe_portal_signals(&conn, PORTAL_REQUEST_IFACE) else {
            return;
        };

        if let Ok(mut g) = active_request_path.lock() {
            *g = Some(expected_create_req);
        }

        let mut create_opts: HashMap<&str, Value<'_>> = HashMap::new();
        create_opts.insert("handle_token", Value::from(create_token.as_str()));
        create_opts.insert("session_handle_token", Value::from(session_token.as_str()));

        let actual_create_path =
            match portal_proxy.call::<_, _, OwnedObjectPath>("CreateSession", &(create_opts,)) {
                Ok(p) => p.as_str().to_owned(),
                Err(err) => {
                    on_issue(HotkeyRegistrationIssue {
                        slot: required_slot,
                        shortcut: toggle_spec,
                        reason: format!("Portal CreateSession failed: {err}"),
                    });
                    return;
                }
            };
        if let Ok(mut g) = active_request_path.lock() {
            *g = Some(actual_create_path.clone());
        }

        let session_path = match wait_for_portal_response(
            &conn,
            &mut sig_iter,
            &actual_create_path,
            &stop_flag,
            CREATE_SESSION_TIMEOUT,
        ) {
            Ok((0, results)) => match extract_session_handle(&results) {
                Some(s) => s,
                None => {
                    on_issue(HotkeyRegistrationIssue {
                        slot: required_slot,
                        shortcut: toggle_spec,
                        reason: "Portal CreateSession returned empty session_handle".to_owned(),
                    });
                    return;
                }
            },
            Ok((code, _)) => {
                on_issue(HotkeyRegistrationIssue {
                    slot: required_slot,
                    shortcut: toggle_spec,
                    reason: format!("Portal CreateSession rejected (code {code})"),
                });
                return;
            }
            Err(err) => {
                if !stop_flag.load(Ordering::Acquire) {
                    on_issue(HotkeyRegistrationIssue {
                        slot: required_slot,
                        shortcut: toggle_spec,
                        reason: err,
                    });
                }
                return;
            }
        };

        if let Ok(mut g) = active_request_path.lock() {
            *g = None;
        }
        if stop_flag.load(Ordering::Acquire) {
            close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
            return;
        }
        if let Ok(mut g) = active_session_path.lock() {
            *g = Some(session_path.clone());
        }

        let bind_token = next_portal_token("req_bind");
        if let Some(exp_bind) = expected_request_path(&conn, &bind_token)
            && let Ok(mut g) = active_request_path.lock()
        {
            *g = Some(exp_bind);
        }

        fn build_entry<'a>(desc: &'static str, trig: &'a str) -> HashMap<&'static str, Value<'a>> {
            let mut m = HashMap::new();
            m.insert("description", Value::from(desc));
            m.insert("preferred_trigger", Value::from(trig));
            m
        }
        let mut shortcuts_arg = vec![
            (
                PORTAL_SHORTCUT_ID_TOGGLE,
                build_entry("Toggle ClipboardX Panel", &toggle_trig),
            ),
            (
                PORTAL_SHORTCUT_ID_COMPACT,
                build_entry("Toggle Compact Mode", &compact_trig),
            ),
            (
                PORTAL_SHORTCUT_ID_PAUSE,
                build_entry("Pause or Resume Capture", &pause_trig),
            ),
        ];
        if let Some((_, ref queue_trig)) = queue {
            shortcuts_arg.push((
                PORTAL_SHORTCUT_ID_QUEUE,
                build_entry("Advance Paste Queue", queue_trig),
            ));
        }
        let mut bind_opts: HashMap<&str, Value<'_>> = HashMap::new();
        bind_opts.insert("handle_token", Value::from(bind_token.as_str()));

        let Ok(session_obj_path) = zbus::zvariant::ObjectPath::try_from(session_path.as_str())
        else {
            close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
            return;
        };

        let actual_bind_path = match portal_proxy.call::<_, _, OwnedObjectPath>(
            "BindShortcuts",
            &(session_obj_path, shortcuts_arg, "", bind_opts),
        ) {
            Ok(p) => p.as_str().to_owned(),
            Err(err) => {
                on_issue(HotkeyRegistrationIssue {
                    slot: required_slot,
                    shortcut: toggle_spec,
                    reason: format!("Portal BindShortcuts failed: {err}"),
                });
                close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
                return;
            }
        };
        if let Ok(mut g) = active_request_path.lock() {
            *g = Some(actual_bind_path.clone());
        }

        let bind_outcome = wait_for_portal_response(
            &conn,
            &mut sig_iter,
            &actual_bind_path,
            &stop_flag,
            BIND_SHORTCUTS_TIMEOUT,
        );
        if let Ok(mut g) = active_request_path.lock() {
            *g = None;
        }

        let mut requested_table = vec![
            (
                PORTAL_SHORTCUT_ID_TOGGLE,
                HotkeyEventKind::TogglePanelPressed,
                toggle_spec.as_str(),
            ),
            (
                PORTAL_SHORTCUT_ID_COMPACT,
                HotkeyEventKind::ToggleCompactPressed,
                compact_spec.as_str(),
            ),
            (
                PORTAL_SHORTCUT_ID_PAUSE,
                HotkeyEventKind::TogglePausePressed,
                pause_spec.as_str(),
            ),
        ];
        if let Some((ref queue_spec, _)) = queue {
            requested_table.push((
                PORTAL_SHORTCUT_ID_QUEUE,
                HotkeyEventKind::AdvancePasteQueuePressed,
                queue_spec.as_str(),
            ));
        }

        match bind_outcome {
            Ok((code, results)) => {
                let bound_owned = extract_bound_shortcut_ids(&results);
                let bound_refs: Vec<&str> = bound_owned.iter().map(String::as_str).collect();
                match evaluate_portal_bound_shortcuts(&requested_table, &bound_refs, code) {
                    Ok(partial_issues) => {
                        for issue in partial_issues {
                            on_issue(issue);
                        }
                    }
                    Err((slot, shortcut, reason)) => {
                        on_issue(HotkeyRegistrationIssue {
                            slot: slot.or(required_slot),
                            shortcut,
                            reason,
                        });
                        close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
                        return;
                    }
                }
            }
            Err(reason) => {
                if !stop_flag.load(Ordering::Acquire) {
                    on_issue(HotkeyRegistrationIssue {
                        slot: required_slot,
                        shortcut: toggle_spec,
                        reason,
                    });
                }
                close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
                return;
            }
        }

        drop(sig_iter);
        let Ok(mut shortcut_signals) =
            subscribe_portal_signals(&conn, PORTAL_GLOBAL_SHORTCUTS_IFACE)
        else {
            close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
            return;
        };

        while !stop_flag.load(Ordering::Acquire) {
            let Some(msg_res) = shortcut_signals.next() else {
                break;
            };
            if stop_flag.load(Ordering::Acquire) {
                break;
            }
            let Ok(msg) = msg_res else {
                continue;
            };
            let header = msg.header();
            let Some(member) = header.member().map(|m| m.as_str()) else {
                continue;
            };
            let is_activated = match member {
                "Activated" => true,
                "Deactivated" => false,
                _ => continue,
            };
            if let Ok((sess_obj, shortcut_id, _ts, _opts)) =
                msg.body()
                    .deserialize::<(OwnedObjectPath, String, u64, HashMap<String, OwnedValue>)>()
                && sess_obj.as_str() == session_path
            {
                if shortcut_id == PORTAL_SHORTCUT_ID_TOGGLE {
                    toggle_held.store(is_activated, Ordering::Release);
                }
                if let Some(ev) = map_portal_shortcut_signal(&shortcut_id, is_activated) {
                    let _ = tx.try_send(ev);
                }
            }
        }

        toggle_held.store(false, Ordering::Release);
        close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
    }

    const PORTAL_REMOTE_DESKTOP_IFACE: &str = "org.freedesktop.portal.RemoteDesktop";
    const REMOTE_DESKTOP_DEVICE_KEYBOARD: u32 = 1;
    const REMOTE_DESKTOP_PERSIST_UNTIL_REVOKED: u32 = 2;
    const REMOTE_DESKTOP_START_TIMEOUT: Duration = Duration::from_secs(25);
    const EIS_IO_TIMEOUT: Duration = Duration::from_secs(2);

    struct CachedRemoteDesktopEis {
        conn: Connection,
        session_path: String,
        eis: crate::ffi::eis::EisKeyboardSession<std::os::unix::net::UnixStream>,
    }

    impl Drop for CachedRemoteDesktopEis {
        fn drop(&mut self) {
            let _ = self.eis.disconnect();
            close_portal_object_best_effort(&self.conn, &self.session_path, PORTAL_SESSION_IFACE);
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

    fn establish_remote_desktop_eis(
        allow_saved_token: bool,
    ) -> Result<CachedRemoteDesktopEis, PlatformError> {
        let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        if !has_wayland {
            return Err(PlatformError::Unsupported(
                "WAYLAND_DISPLAY is not active in the current session".to_owned(),
            ));
        }
        if !has_live_dbus_session_bus() {
            return Err(PlatformError::Unsupported(
                "D-Bus session bus is unavailable".to_owned(),
            ));
        }

        let conn = Connection::session().map_err(|err| {
            PlatformError::Unsupported(format!("D-Bus session unavailable: {err}"))
        })?;
        register_portal_app_id_best_effort(&conn);
        let rd_proxy = Proxy::new(
            &conn,
            PORTAL_DEST,
            PORTAL_OBJECT_PATH,
            PORTAL_REMOTE_DESKTOP_IFACE,
        )
        .map_err(|err| PlatformError::Unsupported(format!("RemoteDesktop proxy failed: {err}")))?;

        let version: u32 = rd_proxy.get_property("version").map_err(|err| {
            PlatformError::Unsupported(format!(
                "XDG Desktop Portal RemoteDesktop unavailable on this compositor: {err}"
            ))
        })?;
        if version < 2 {
            return Err(PlatformError::Unsupported(format!(
                "XDG Desktop Portal RemoteDesktop v{version} lacks ConnectToEIS support (requires v2+)"
            )));
        }

        let stop_never = AtomicBool::new(false);
        let mut sig_iter =
            subscribe_portal_signals(&conn, PORTAL_REQUEST_IFACE).map_err(|err| {
                PlatformError::InputSimulation(format!(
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
                PlatformError::Unsupported(format!("RemoteDesktop CreateSession failed: {err}"))
            })?;
        let session_path = match wait_for_portal_response(
            &conn,
            &mut sig_iter,
            create_req_path.as_str(),
            &stop_never,
            CREATE_SESSION_TIMEOUT,
        ) {
            Ok((0, results)) => extract_session_handle(&results).ok_or_else(|| {
                PlatformError::InputSimulation(
                    "RemoteDesktop CreateSession returned empty session_handle".to_owned(),
                )
            })?,
            Ok((code, _)) => {
                return Err(PlatformError::InputSimulation(format!(
                    "RemoteDesktop CreateSession rejected (code {code})"
                )));
            }
            Err(err) => return Err(PlatformError::InputSimulation(err)),
        };

        let Ok(session_obj) = zbus::zvariant::ObjectPath::try_from(session_path.as_str()) else {
            close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
            return Err(PlatformError::InputSimulation(
                "invalid RemoteDesktop session object path".to_owned(),
            ));
        };

        let token_path = super::default_portal_restore_token_path();
        let saved_token = if allow_saved_token {
            token_path
                .as_deref()
                .and_then(super::read_portal_restore_token_at)
        } else {
            None
        };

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
                return Err(PlatformError::InputSimulation(format!(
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
            Ok((code, _)) => Err(PlatformError::InputSimulation(format!(
                "RemoteDesktop SelectDevices rejected (code {code})"
            ))),
            Err(reason) => Err(PlatformError::InputSimulation(reason)),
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
                return Err(PlatformError::InputSimulation(format!(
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
                return Err(PlatformError::InputSimulation(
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
                return Err(PlatformError::InputSimulation(format!(
                    "RemoteDesktop Start rejected (code {code})"
                )));
            }
            Err(reason) => {
                close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
                return Err(PlatformError::InputSimulation(reason));
            }
        };
        drop(sig_iter);

        let granted_devices = extract_u32_result(&start_results, "devices").unwrap_or(0);
        if (granted_devices & REMOTE_DESKTOP_DEVICE_KEYBOARD) == 0 {
            close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
            return Err(PlatformError::InputSimulation(
                "Wayland RemoteDesktop session did not grant keyboard emulation permission"
                    .to_owned(),
            ));
        }

        if let (Some(path), Some(new_token)) = (
            token_path.as_deref(),
            extract_string_result(&start_results, "restore_token"),
        ) {
            let _ = super::write_portal_restore_token_at(path, &new_token);
        }

        let eis_opts: HashMap<&str, Value<'_>> = HashMap::new();
        let zbus_fd = match rd_proxy
            .call::<_, _, zbus::zvariant::OwnedFd>("ConnectToEIS", &(session_obj, eis_opts))
        {
            Ok(fd) => fd,
            Err(err) => {
                close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
                return Err(PlatformError::Unsupported(format!(
                    "RemoteDesktop ConnectToEIS failed: {err}"
                )));
            }
        };

        let std_fd = std::os::fd::OwnedFd::from(zbus_fd);
        let stream = std::os::unix::net::UnixStream::from(std_fd);
        let _ = stream.set_read_timeout(Some(EIS_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(EIS_IO_TIMEOUT));

        let eis = match crate::ffi::eis::EisKeyboardSession::connect_and_bind(stream) {
            Ok(session) => session,
            Err(err) => {
                close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
                return Err(PlatformError::InputSimulation(format!(
                    "EIS keyboard session handshake failed: {err}"
                )));
            }
        };

        Ok(CachedRemoteDesktopEis {
            conn,
            session_path,
            eis,
        })
    }

    pub(crate) fn send_wayland_portal_eis_steps(
        steps: &[crate::ffi::eis::EisKeyStep],
    ) -> Result<(), PlatformError> {
        let mut guard = CACHED_REMOTE_DESKTOP_EIS.lock().map_err(|_| {
            PlatformError::InputSimulation("Wayland EIS session mutex poisoned".to_owned())
        })?;

        if let Some(active) = guard.as_mut() {
            if active
                .eis
                .pump_unix_pending_events()
                .and_then(|()| active.eis.send_key_steps(steps))
                .is_ok()
            {
                return Ok(());
            }
            *guard = None;
        }

        let mut fresh = establish_remote_desktop_eis(true)?;
        fresh.eis.send_key_steps(steps).map_err(|err| {
            PlatformError::InputSimulation(format!("Wayland EIS key injection failed: {err}"))
        })?;
        *guard = Some(fresh);
        Ok(())
    }
}
