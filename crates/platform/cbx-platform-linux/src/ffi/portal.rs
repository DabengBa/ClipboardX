//! XDG Desktop Portal `GlobalShortcuts` D-Bus session helpers and shared portal request utilities.

use cbx_domain::HotkeyEventKind;
use cbx_platform_shared::{
    CanonicalKey, HotkeyRegistrationIssue, is_reserved_system_hotkey, parse_hotkey_spec,
};

pub use super::portal_desktop::{
    PORTAL_APP_ID, PORTAL_HOST_REGISTRY_IFACE, PORTAL_REGISTER_RETRY_DELAYS_AFTER_WRITE,
    PORTAL_REGISTER_RETRY_DELAYS_EXISTING, PortalRegisterOutcome,
    desktop_entry_search_paths_from_env, ensure_portal_desktop_entry_in,
    format_desktop_entry_exec_arg, is_portal_registry_already_registered,
    is_retryable_portal_registry_error, is_valid_portal_app_id, portal_registry_retry_delays,
    render_portal_desktop_entry, resolve_user_desktop_entry_path_from_env,
    run_portal_register_with_retry, should_retry_portal_session_once,
};
pub use super::portal_remote_desktop::{
    default_portal_restore_token_path, is_private_portal_token_mode, read_portal_restore_token_at,
    resolve_portal_restore_token_path_from_env, write_portal_restore_token_at,
};

pub const PORTAL_SHORTCUT_ID_TOGGLE: &str = "toggle_panel";
pub const PORTAL_SHORTCUT_ID_COMPACT: &str = "toggle_compact";
pub const PORTAL_SHORTCUT_ID_PAUSE: &str = "toggle_pause";
pub const PORTAL_SHORTCUT_ID_QUEUE: &str = "clipboardx-queue-advance";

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

#[cfg(any(target_os = "linux", test))]
pub(crate) use super::portal_watchdog::PortalWaitWatchdog;

#[cfg(target_os = "linux")]
pub(crate) use linux_imp::{
    CREATE_SESSION_TIMEOUT, PORTAL_DEST, PORTAL_OBJECT_PATH, PORTAL_REQUEST_IFACE,
    PORTAL_SESSION_IFACE, close_portal_object_best_effort, extract_session_handle,
    next_portal_token, register_portal_app_id_best_effort, subscribe_portal_signals,
    try_register_portal_hotkeys_with_queue, wait_for_portal_response,
};

#[cfg(target_os = "linux")]
mod linux_imp {
    use cbx_platform_shared::input::TimedHotkey;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use cbx_domain::{HotkeyEventKind, PlatformError};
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
    use crate::ffi::portal_desktop::{
        PortalRegisterOutcome, refresh_desktop_entry_caches_best_effort,
        run_portal_register_with_retry, should_retry_portal_session_once,
    };

    type HotkeyWakeupSlot = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync + 'static>>>>;

    pub(crate) const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
    pub(crate) const PORTAL_OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
    const PORTAL_GLOBAL_SHORTCUTS_IFACE: &str = "org.freedesktop.portal.GlobalShortcuts";
    pub(crate) const PORTAL_REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
    pub(crate) const PORTAL_SESSION_IFACE: &str = "org.freedesktop.portal.Session";

    fn ensure_default_portal_desktop_entry() -> bool {
        let xdg_data_home = std::env::var("XDG_DATA_HOME").ok();
        let home = std::env::var("HOME").ok();
        let xdg_data_dirs = std::env::var("XDG_DATA_DIRS").ok();
        let Some(user_target) =
            resolve_user_desktop_entry_path_from_env(xdg_data_home.as_deref(), home.as_deref())
        else {
            return false;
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
            return false;
        };
        match ensure_portal_desktop_entry_in(&search_paths, &user_target, &exec_path) {
            Ok(true) => {
                if let Some(apps_dir) = user_target.parent() {
                    refresh_desktop_entry_caches_best_effort(apps_dir);
                }
                tracing::debug!(
                    app_id = PORTAL_APP_ID,
                    "created user-level desktop entry for XDG Portal app_id registration"
                );
                true
            }
            Ok(false) => false,
            Err(err) => {
                tracing::debug!(
                    error = %err,
                    "skipped user-level desktop entry creation for XDG Portal"
                );
                false
            }
        }
    }

    /// Registers [`PORTAL_APP_ID`] with `org.freedesktop.host.portal.Registry` on `conn` before
    /// the first portal method call so unsandboxed tarballs/AppImages satisfy `xdg-desktop-portal`
    /// 1.18+ `GlobalShortcuts` / `RemoteDesktop` app-id checks.
    ///
    /// Returns `true` when the user-level `.desktop` file was freshly created or updated during
    /// this invocation.
    pub(crate) fn register_portal_app_id_best_effort(conn: &Connection) -> bool {
        if crate::ffi::portal_remote_desktop::is_running_in_portal_sandbox() {
            return false;
        }
        let desktop_entry_changed = ensure_default_portal_desktop_entry();
        let Ok(registry_proxy) = Proxy::new(
            conn,
            PORTAL_DEST,
            PORTAL_OBJECT_PATH,
            PORTAL_HOST_REGISTRY_IFACE,
        ) else {
            return desktop_entry_changed;
        };
        let outcome = run_portal_register_with_retry(
            desktop_entry_changed,
            || {
                let opts: HashMap<&str, Value<'_>> = HashMap::new();
                registry_proxy
                    .call::<_, _, ()>("Register", &(PORTAL_APP_ID, opts))
                    .map_err(|err| err.to_string())
            },
            thread::sleep,
        );
        match outcome {
            PortalRegisterOutcome::Registered { attempts } => tracing::info!(
                app_id = PORTAL_APP_ID,
                interface = PORTAL_HOST_REGISTRY_IFACE,
                attempts,
                "registered application ID with XDG Host Portal Registry"
            ),
            PortalRegisterOutcome::AlreadyRegistered { attempts } => tracing::debug!(
                app_id = PORTAL_APP_ID,
                interface = PORTAL_HOST_REGISTRY_IFACE,
                attempts,
                "application ID already registered with XDG Host Portal Registry"
            ),
            PortalRegisterOutcome::PermanentError { attempts, error } => tracing::warn!(
                app_id = PORTAL_APP_ID,
                interface = PORTAL_HOST_REGISTRY_IFACE,
                attempts,
                error = %error,
                "XDG Host Portal Registry.Register returned error"
            ),
            PortalRegisterOutcome::RetryExhausted {
                attempts,
                last_error,
            } => tracing::warn!(
                app_id = PORTAL_APP_ID,
                interface = PORTAL_HOST_REGISTRY_IFACE,
                attempts,
                error = %last_error,
                "XDG Host Portal Registry.Register failed after retries"
            ),
        }
        desktop_entry_changed
    }

    pub(crate) const CREATE_SESSION_TIMEOUT: Duration = Duration::from_secs(4);
    const BIND_SHORTCUTS_TIMEOUT: Duration = Duration::from_secs(30);

    static PORTAL_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

    pub(crate) fn next_portal_token(prefix: &str) -> String {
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

    pub(crate) fn subscribe_portal_signals(
        conn: &Connection,
        iface: &str,
    ) -> zbus::Result<MessageIterator> {
        let rule = zbus::MatchRule::builder()
            .msg_type(MessageType::Signal)
            .interface(iface)
            .and_then(|b| b.sender(PORTAL_DEST))
            .map(|b| b.build())
            .unwrap_or_else(|_| {
                zbus::MatchRule::builder()
                    .msg_type(MessageType::Signal)
                    .build()
            });
        MessageIterator::for_match_rule(rule, conn, Some(64))
    }

    pub(crate) fn close_portal_object_best_effort(conn: &Connection, path: &str, iface: &str) {
        if let Ok(proxy) = Proxy::new(conn, PORTAL_DEST, path, iface) {
            let _: Result<(), _> = proxy.call("Close", &());
        }
    }

    pub(crate) fn wait_for_portal_response(
        conn: &Connection,
        iter: &mut MessageIterator,
        request_path: &str,
        stop_flag: &AtomicBool,
        timeout: Duration,
    ) -> Result<(u32, HashMap<String, OwnedValue>), String> {
        let deadline = Instant::now() + timeout;
        let conn_timeout = conn.clone();
        let req_timeout = request_path.to_owned();
        let mut watchdog = super::PortalWaitWatchdog::arm(timeout, move || {
            close_portal_object_best_effort(&conn_timeout, &req_timeout, PORTAL_REQUEST_IFACE);
            let _ = conn_timeout.close();
        });
        while Instant::now() < deadline {
            if stop_flag.load(Ordering::Acquire) {
                let cancelled = watchdog.disarm();
                if cancelled {
                    close_portal_object_best_effort(conn, request_path, PORTAL_REQUEST_IFACE);
                }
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
                if !watchdog.disarm() {
                    return Err("timed out waiting for XDG Desktop Portal response".to_owned());
                }
                return Ok((code, results));
            }
        }
        let cancelled = watchdog.disarm();
        if stop_flag.load(Ordering::Acquire) && cancelled {
            close_portal_object_best_effort(conn, request_path, PORTAL_REQUEST_IFACE);
            return Err("Wayland portal request cancelled".to_owned());
        }
        if cancelled {
            close_portal_object_best_effort(conn, request_path, PORTAL_REQUEST_IFACE);
        }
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

    pub(crate) fn extract_session_handle(results: &HashMap<String, OwnedValue>) -> Option<String> {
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
        rx: Receiver<TimedHotkey>,
        active_conn: Arc<Mutex<Connection>>,
        stop_flag: Arc<AtomicBool>,
        toggle_held: Arc<AtomicBool>,
        active_request_path: Arc<Mutex<Option<String>>>,
        active_session_path: Arc<Mutex<Option<String>>>,
        wakeup: HotkeyWakeupSlot,
        worker: Mutex<Option<JoinHandle<()>>>,
    }

    impl HotkeySubscription for PortalHotkeySubscription {
        fn poll_event(&self) -> Option<TimedHotkey> {
            self.rx.try_recv().ok()
        }

        fn set_wakeup_callback(&self, callback: Arc<dyn Fn() + Send + Sync + 'static>) -> bool {
            if let Ok(mut slot) = self.wakeup.lock() {
                *slot = Some(callback);
                true
            } else {
                false
            }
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
            let conn_snap = self.active_conn.lock().ok().map(|g| g.clone());
            if let Some(conn) = conn_snap {
                if let Some(req) = req_path {
                    close_portal_object_best_effort(&conn, &req, PORTAL_REQUEST_IFACE);
                }
                if let Some(sess) = sess_path {
                    close_portal_object_best_effort(&conn, &sess, PORTAL_SESSION_IFACE);
                }
                // Closing the dedicated portal connection immediately terminates blocking
                // `MessageIterator::next()` calls in the worker thread so `join()` never deadlocks.
                let _ = conn.close();
            }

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
            .ok_or_else(|| PlatformError::hotkey(format!("unsupported hotkey '{toggle_spec}'")))?;
        let compact_trigger = to_xdg_portal_preferred_trigger(compact_spec)
            .ok_or_else(|| PlatformError::hotkey(format!("unsupported hotkey '{compact_spec}'")))?;
        let pause_trigger = to_xdg_portal_preferred_trigger(pause_spec)
            .ok_or_else(|| PlatformError::hotkey(format!("unsupported hotkey '{pause_spec}'")))?;
        let queue_pair = match queue_spec.map(str::trim).filter(|s| !s.is_empty()) {
            Some(q_spec) => {
                let q_trigger = to_xdg_portal_preferred_trigger(q_spec).ok_or_else(|| {
                    PlatformError::hotkey(format!("unsupported hotkey '{q_spec}'"))
                })?;
                Some((q_spec.to_owned(), q_trigger))
            }
            None => None,
        };

        if !has_live_dbus_session_bus() {
            return Err(PlatformError::unsupported(
                "D-Bus session bus is unavailable".to_owned(),
            ));
        }

        let conn = Connection::session().map_err(|err| {
            PlatformError::unsupported(format!("D-Bus session unavailable: {err}"))
        })?;
        let desktop_entry_changed = register_portal_app_id_best_effort(&conn);
        let portal_proxy = Proxy::new(
            &conn,
            PORTAL_DEST,
            PORTAL_OBJECT_PATH,
            PORTAL_GLOBAL_SHORTCUTS_IFACE,
        )
        .map_err(|err| PlatformError::unsupported(format!("Portal proxy failed: {err}")))?;

        let version: u32 = portal_proxy.get_property("version").map_err(|err| {
            PlatformError::unsupported(format!(
                "XDG Desktop Portal GlobalShortcuts unavailable on this compositor: {err}"
            ))
        })?;
        if version == 0 {
            return Err(PlatformError::unsupported(
                "XDG Desktop Portal GlobalShortcuts reported version 0".to_owned(),
            ));
        }

        let (tx, rx) = crossbeam_channel::bounded::<TimedHotkey>(32);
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

        let active_conn = Arc::new(Mutex::new(conn.clone()));
        let wakeup: HotkeyWakeupSlot = Arc::new(Mutex::new(None));
        let params = PortalWorkerParams {
            conn,
            active_conn: Arc::clone(&active_conn),
            desktop_entry_changed,
            specs: specs_owned,
            queue: queue_pair,
            required_slot,
            tx,
            stop_flag: worker_stop,
            toggle_held: worker_held,
            active_request_path: worker_req,
            active_session_path: worker_sess,
            wakeup: Arc::clone(&wakeup),
            on_issue,
        };

        let worker = thread::Builder::new()
            .name("cbx-wayland-portal-shortcuts".to_owned())
            .spawn(move || {
                run_portal_session_worker(params);
            })
            .map_err(|err| {
                PlatformError::hotkey(format!("spawn Wayland portal hotkey worker failed: {err}"))
            })?;

        Ok(Box::new(PortalHotkeySubscription {
            rx,
            active_conn,
            stop_flag,
            toggle_held,
            active_request_path,
            active_session_path,
            wakeup,
            worker: Mutex::new(Some(worker)),
        }))
    }

    struct PortalWorkerParams {
        conn: Connection,
        active_conn: Arc<Mutex<Connection>>,
        desktop_entry_changed: bool,
        specs: (String, String, String, String, String, String),
        queue: Option<(String, String)>,
        required_slot: Option<HotkeyEventKind>,
        tx: Sender<TimedHotkey>,
        stop_flag: Arc<AtomicBool>,
        toggle_held: Arc<AtomicBool>,
        active_request_path: Arc<Mutex<Option<String>>>,
        active_session_path: Arc<Mutex<Option<String>>>,
        wakeup: HotkeyWakeupSlot,
        on_issue: HotkeyRegistrationIssueCallback,
    }

    struct PortalSessionBindCtx<'a> {
        conn: &'a Connection,
        specs: &'a (String, String, String, String, String, String),
        queue: Option<&'a (String, String)>,
        required_slot: Option<HotkeyEventKind>,
        stop_flag: &'a AtomicBool,
        active_request_path: &'a Mutex<Option<String>>,
        active_session_path: &'a Mutex<Option<String>>,
    }

    fn build_portal_shortcuts_arg<'a>(
        toggle_trig: &'a str,
        compact_trig: &'a str,
        pause_trig: &'a str,
        queue_trig: Option<&'a str>,
    ) -> Vec<(&'static str, HashMap<&'static str, Value<'a>>)> {
        fn build_entry<'a>(desc: &'static str, trig: &'a str) -> HashMap<&'static str, Value<'a>> {
            let mut m = HashMap::new();
            m.insert("description", Value::from(desc));
            m.insert("preferred_trigger", Value::from(trig));
            m
        }
        let mut shortcuts_arg = vec![
            (
                PORTAL_SHORTCUT_ID_TOGGLE,
                build_entry("Toggle ClipboardX Panel", toggle_trig),
            ),
            (
                PORTAL_SHORTCUT_ID_COMPACT,
                build_entry("Toggle Compact Mode", compact_trig),
            ),
            (
                PORTAL_SHORTCUT_ID_PAUSE,
                build_entry("Pause or Resume Capture", pause_trig),
            ),
        ];
        if let Some(queue_trig) = queue_trig {
            shortcuts_arg.push((
                PORTAL_SHORTCUT_ID_QUEUE,
                build_entry("Advance Paste Queue", queue_trig),
            ));
        }
        shortcuts_arg
    }

    fn build_requested_portal_shortcuts<'a>(
        toggle_spec: &'a str,
        compact_spec: &'a str,
        pause_spec: &'a str,
        queue_spec: Option<&'a str>,
    ) -> Vec<(&'static str, HotkeyEventKind, &'a str)> {
        let mut requested_table = vec![
            (
                PORTAL_SHORTCUT_ID_TOGGLE,
                HotkeyEventKind::TogglePanelPressed,
                toggle_spec,
            ),
            (
                PORTAL_SHORTCUT_ID_COMPACT,
                HotkeyEventKind::ToggleCompactPressed,
                compact_spec,
            ),
            (
                PORTAL_SHORTCUT_ID_PAUSE,
                HotkeyEventKind::TogglePausePressed,
                pause_spec,
            ),
        ];
        if let Some(queue_spec) = queue_spec {
            requested_table.push((
                PORTAL_SHORTCUT_ID_QUEUE,
                HotkeyEventKind::AdvancePasteQueuePressed,
                queue_spec,
            ));
        }
        requested_table
    }

    fn try_create_and_bind_portal_session(
        ctx: PortalSessionBindCtx<'_>,
    ) -> Result<(String, Vec<HotkeyRegistrationIssue>), HotkeyRegistrationIssue> {
        let PortalSessionBindCtx {
            conn,
            specs,
            queue,
            required_slot,
            stop_flag,
            active_request_path,
            active_session_path,
        } = ctx;
        let (toggle_spec, toggle_trig, compact_spec, compact_trig, pause_spec, pause_trig) = specs;
        let portal_proxy = Proxy::new(
            conn,
            PORTAL_DEST,
            PORTAL_OBJECT_PATH,
            PORTAL_GLOBAL_SHORTCUTS_IFACE,
        )
        .map_err(|err| HotkeyRegistrationIssue {
            slot: required_slot,
            shortcut: toggle_spec.clone(),
            reason: format!("Portal proxy failed: {err}"),
        })?;

        let create_token = next_portal_token("req_create");
        let session_token = next_portal_token("sess");
        let Some(expected_create_req) = expected_request_path(conn, &create_token) else {
            return Err(HotkeyRegistrationIssue {
                slot: required_slot,
                shortcut: toggle_spec.clone(),
                reason: "D-Bus connection lacks unique sender name".to_owned(),
            });
        };
        let mut sig_iter = subscribe_portal_signals(conn, PORTAL_REQUEST_IFACE).map_err(|err| {
            HotkeyRegistrationIssue {
                slot: required_slot,
                shortcut: toggle_spec.clone(),
                reason: format!("Portal signal subscription failed: {err}"),
            }
        })?;

        if let Ok(mut g) = active_request_path.lock() {
            *g = Some(expected_create_req);
        }

        let mut create_opts: HashMap<&str, Value<'_>> = HashMap::new();
        create_opts.insert("handle_token", Value::from(create_token.as_str()));
        create_opts.insert("session_handle_token", Value::from(session_token.as_str()));

        let actual_create_path = portal_proxy
            .call::<_, _, OwnedObjectPath>("CreateSession", &(create_opts,))
            .map(|p| p.as_str().to_owned())
            .map_err(|err| HotkeyRegistrationIssue {
                slot: required_slot,
                shortcut: toggle_spec.clone(),
                reason: format!("Portal CreateSession failed: {err}"),
            })?;
        if let Ok(mut g) = active_request_path.lock() {
            *g = Some(actual_create_path.clone());
        }

        let session_path = match wait_for_portal_response(
            conn,
            &mut sig_iter,
            &actual_create_path,
            stop_flag,
            CREATE_SESSION_TIMEOUT,
        ) {
            Ok((0, results)) => match extract_session_handle(&results) {
                Some(s) => s,
                None => {
                    return Err(HotkeyRegistrationIssue {
                        slot: required_slot,
                        shortcut: toggle_spec.clone(),
                        reason: "Portal CreateSession returned empty session_handle".to_owned(),
                    });
                }
            },
            Ok((code, _)) => {
                return Err(HotkeyRegistrationIssue {
                    slot: required_slot,
                    shortcut: toggle_spec.clone(),
                    reason: format!("Portal CreateSession rejected (code {code})"),
                });
            }
            Err(err) => {
                return Err(HotkeyRegistrationIssue {
                    slot: required_slot,
                    shortcut: toggle_spec.clone(),
                    reason: err,
                });
            }
        };

        if let Ok(mut g) = active_request_path.lock() {
            *g = None;
        }
        if stop_flag.load(Ordering::Acquire) {
            close_portal_object_best_effort(conn, &session_path, PORTAL_SESSION_IFACE);
            return Err(HotkeyRegistrationIssue {
                slot: required_slot,
                shortcut: toggle_spec.clone(),
                reason: "Wayland portal request cancelled".to_owned(),
            });
        }
        if let Ok(mut g) = active_session_path.lock() {
            *g = Some(session_path.clone());
        }

        let bind_token = next_portal_token("req_bind");
        if let Some(exp_bind) = expected_request_path(conn, &bind_token)
            && let Ok(mut g) = active_request_path.lock()
        {
            *g = Some(exp_bind);
        }

        let shortcuts_arg = build_portal_shortcuts_arg(
            toggle_trig,
            compact_trig,
            pause_trig,
            queue.map(|(_, trig)| trig.as_str()),
        );
        let mut bind_opts: HashMap<&str, Value<'_>> = HashMap::new();
        bind_opts.insert("handle_token", Value::from(bind_token.as_str()));

        let Ok(session_obj_path) = zbus::zvariant::ObjectPath::try_from(session_path.as_str())
        else {
            close_portal_object_best_effort(conn, &session_path, PORTAL_SESSION_IFACE);
            return Err(HotkeyRegistrationIssue {
                slot: required_slot,
                shortcut: toggle_spec.clone(),
                reason: "invalid Portal session object path".to_owned(),
            });
        };

        let actual_bind_path = match portal_proxy.call::<_, _, OwnedObjectPath>(
            "BindShortcuts",
            &(session_obj_path, shortcuts_arg, "", bind_opts),
        ) {
            Ok(p) => p.as_str().to_owned(),
            Err(err) => {
                close_portal_object_best_effort(conn, &session_path, PORTAL_SESSION_IFACE);
                return Err(HotkeyRegistrationIssue {
                    slot: required_slot,
                    shortcut: toggle_spec.clone(),
                    reason: format!("Portal BindShortcuts failed: {err}"),
                });
            }
        };
        if let Ok(mut g) = active_request_path.lock() {
            *g = Some(actual_bind_path.clone());
        }

        let bind_outcome = wait_for_portal_response(
            conn,
            &mut sig_iter,
            &actual_bind_path,
            stop_flag,
            BIND_SHORTCUTS_TIMEOUT,
        );
        if let Ok(mut g) = active_request_path.lock() {
            *g = None;
        }

        let requested_table = build_requested_portal_shortcuts(
            toggle_spec.as_str(),
            compact_spec.as_str(),
            pause_spec.as_str(),
            queue.map(|(spec, _)| spec.as_str()),
        );

        match bind_outcome {
            Ok((code, results)) => {
                let bound_owned = extract_bound_shortcut_ids(&results);
                let bound_refs: Vec<&str> = bound_owned.iter().map(String::as_str).collect();
                match evaluate_portal_bound_shortcuts(&requested_table, &bound_refs, code) {
                    Ok(partial_issues) => Ok((session_path, partial_issues)),
                    Err((slot, shortcut, reason)) => {
                        close_portal_object_best_effort(conn, &session_path, PORTAL_SESSION_IFACE);
                        Err(HotkeyRegistrationIssue {
                            slot: slot.or(required_slot),
                            shortcut,
                            reason,
                        })
                    }
                }
            }
            Err(reason) => {
                close_portal_object_best_effort(conn, &session_path, PORTAL_SESSION_IFACE);
                Err(HotkeyRegistrationIssue {
                    slot: required_slot,
                    shortcut: toggle_spec.clone(),
                    reason,
                })
            }
        }
    }

    fn run_portal_session_worker(params: PortalWorkerParams) {
        let PortalWorkerParams {
            mut conn,
            active_conn,
            desktop_entry_changed,
            specs,
            queue,
            required_slot,
            tx,
            stop_flag,
            toggle_held,
            active_request_path,
            active_session_path,
            wakeup,
            on_issue,
        } = params;

        let mut attempt = 0usize;
        let session_path = loop {
            match try_create_and_bind_portal_session(PortalSessionBindCtx {
                conn: &conn,
                specs: &specs,
                queue: queue.as_ref(),
                required_slot,
                stop_flag: &stop_flag,
                active_request_path: &active_request_path,
                active_session_path: &active_session_path,
            }) {
                Ok((path, partial_issues)) => {
                    for issue in partial_issues {
                        on_issue(issue);
                    }
                    break path;
                }
                Err(issue) => {
                    if let Ok(mut g) = active_request_path.lock() {
                        *g = None;
                    }
                    if let Ok(mut g) = active_session_path.lock() {
                        *g = None;
                    }
                    if stop_flag.load(Ordering::Acquire) {
                        return;
                    }
                    if should_retry_portal_session_once(
                        attempt,
                        desktop_entry_changed,
                        &issue.reason,
                    ) {
                        attempt += 1;
                        tracing::info!(
                            attempt,
                            reason = %issue.reason,
                            "retrying XDG Desktop Portal GlobalShortcuts bind after desktop entry refresh"
                        );
                        if !cbx_platform_shared::sleep_interruptible(&stop_flag, 500) {
                            return;
                        }
                        if let Ok(fresh_conn) = Connection::session() {
                            let _ = register_portal_app_id_best_effort(&fresh_conn);
                            if let Ok(mut slot) = active_conn.lock() {
                                *slot = fresh_conn.clone();
                            }
                            conn = fresh_conn;
                            continue;
                        }
                    }
                    on_issue(issue);
                    return;
                }
            }
        };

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
                    let _ = tx.try_send(TimedHotkey::observed(ev));
                    let cb = wakeup.lock().ok().and_then(|g| g.clone());
                    if let Some(cb) = cb {
                        cb();
                    }
                }
            }
        }

        toggle_held.store(false, Ordering::Release);
        close_portal_object_best_effort(&conn, &session_path, PORTAL_SESSION_IFACE);
        let _ = conn.close();
    }
}
