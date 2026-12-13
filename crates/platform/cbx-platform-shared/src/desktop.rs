//! Pure-safe platform contract for system tray controllers, OS launch-at-startup registration
//! (guarding against Linux AppImage FUSE mounts and macOS App Translocation), kernel-backed
//! single-instance file locks, and secondary-instance wakeup signals.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use auto_launch::AutoLaunchBuilder;
use cbx_model::{NativeTrayLabels, OsKind, PlatformError, SingleInstanceWakeup, TrayAction};

/// Embedded 64x64 RGBA brand tray icon shared across desktop tray implementations.
pub const BRAND_TRAY_ICON_PNG: &[u8] = include_bytes!("../../../../assets/brand/tray_icon_64.png");
pub const TRAY_ICON_ID: &str = "clipboardx";
pub const TRAY_APP_TITLE: &str = "ClipboardX";

const WAKEUP_SIGNAL_FILE_NAME: &str = "wakeup.signal";

/// Active system tray controller handle (main-thread safe; removes tray icon when dropped).
pub trait TrayController {
    /// Polls the next pending tray click or native tray menu action without blocking.
    fn poll_action(&self) -> Option<TrayAction>;

    /// Updates localized menu item labels on platforms using OS-native tray menus.
    fn sync_labels(&self, labels: &NativeTrayLabels);
}

/// Ensures at most one active tray event consumer drains global static tray receivers at a time.
pub struct TrayCallbackDispatchSlot {
    claimed: AtomicBool,
}

impl Default for TrayCallbackDispatchSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl TrayCallbackDispatchSlot {
    pub const fn new() -> Self {
        Self {
            claimed: AtomicBool::new(false),
        }
    }

    pub fn ensure_single_dispatcher(&self) -> bool {
        !self.claimed.swap(true, Ordering::AcqRel)
    }

    pub fn release_dispatcher(&self) {
        self.claimed.store(false, Ordering::Release);
    }
}

/// Synchronous bounded callback invoked on OS session logoff/shutdown (`WM_ENDSESSION`,
/// `NSApplicationWillTerminateNotification`, POSIX `SIGTERM`) to flush `config.toml` and SQLite WAL.
pub type ShutdownFlushHook = Arc<dyn Fn() + Send + Sync + 'static>;

/// RAII registration guard that unregisters a [`ShutdownFlushHook`] when dropped.
pub struct ShutdownHookGuard {
    cleanup: Option<Box<dyn FnOnce() + Send>>,
}

impl ShutdownHookGuard {
    pub fn new(cleanup: impl FnOnce() + Send + 'static) -> Self {
        Self {
            cleanup: Some(Box::new(cleanup)),
        }
    }

    pub const fn noop() -> Self {
        Self { cleanup: None }
    }
}

impl Drop for ShutdownHookGuard {
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup.take() {
            cleanup();
        }
    }
}

/// Generation-keyed registry storing at most one active [`ShutdownFlushHook`] and executing it
/// outside the internal mutex so callbacks can never deadlock on re-entrant registration or drop.
pub struct ShutdownFlushSlot {
    next_id: AtomicU64,
    active: Mutex<Option<(u64, ShutdownFlushHook)>>,
}

impl Default for ShutdownFlushSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl ShutdownFlushSlot {
    pub const fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            active: Mutex::new(None),
        }
    }

    pub fn register(&'static self, hook: ShutdownFlushHook) -> ShutdownHookGuard {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut guard) = self.active.lock() {
            *guard = Some((id, hook));
        }
        ShutdownHookGuard::new(move || {
            if let Ok(mut guard) = self.active.lock()
                && guard.as_ref().is_some_and(|(cur_id, _)| *cur_id == id)
            {
                *guard = None;
            }
        })
    }

    pub fn invoke_lock_free(&self) {
        let cloned = self
            .active
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|(_, hook)| Arc::clone(hook)));
        if let Some(hook) = cloned {
            hook();
        }
    }
}

/// Evaluates a raw Windows `HKCU\...\Explorer\StartupApproved\Run` binary value:
/// - Empty or missing data indicates Task Manager has not overridden the `Run` key (`true`).
/// - Even leading status bytes (e.g. `0x02`, `0x06`) indicate approved/enabled (`true`).
/// - Odd leading status bytes (e.g. `0x01`, `0x03`) indicate disabled in Task Manager (`false`).
pub const fn is_windows_startup_approved_bytes(raw: &[u8]) -> bool {
    match raw.first() {
        None => true,
        Some(&status) => (status & 1) == 0,
    }
}

/// Returns `true` when a Windows `Explorer\Advanced\DisabledHotkeys` string disables `Win+V`
/// (case-insensitive check for `'V'`).
pub fn is_explorer_win_v_disabled_in_value(existing: Option<&str>) -> bool {
    existing.is_some_and(|s| s.chars().any(|c| c.eq_ignore_ascii_case(&'V')))
}

/// Non-destructively adds or removes `'V'` inside a Windows `Explorer\Advanced\DisabledHotkeys`
/// `REG_SZ` string while preserving all other user-disabled letters:
/// - Returns `Some(updated)` when the resulting registry string should be written.
/// - Returns `None` when the resulting string becomes empty and the `DisabledHotkeys` value
///   should be deleted cleanly.
pub fn update_explorer_disabled_hotkeys_value(
    existing: Option<&str>,
    disable_v: bool,
) -> Option<String> {
    let mut kept = String::new();
    if let Some(raw) = existing {
        for ch in raw.chars() {
            if ch.is_control() || ch.is_whitespace() {
                continue;
            }
            if !disable_v && ch.eq_ignore_ascii_case(&'V') {
                continue;
            }
            if !kept.chars().any(|prev| prev.eq_ignore_ascii_case(&ch)) {
                kept.push(ch.to_ascii_uppercase());
            }
        }
    }
    if disable_v && !kept.chars().any(|c| c.eq_ignore_ascii_case(&'V')) {
        kept.push('V');
    }
    if kept.is_empty() { None } else { Some(kept) }
}

/// Platform backend contract for single-instance locking, launch-at-startup, system tray,
/// and OS shutdown/logoff flush hooks.
pub trait DesktopBackend: Send + Sync {
    /// Claims the per-user single-instance lock, returning an opaque RAII handle held for the
    /// process lifetime, or `None` if another ClipboardX instance is already running.
    fn try_acquire_single_instance(&self) -> Option<Box<dyn Send>>;

    /// Delivers a sub-millisecond secondary-instance wakeup directly to a running instance over
    /// an OS-native local socket when supported; returns `false` so callers fall back to file signals.
    fn send_wakeup_fast(&self, _data_dir: &Path, _signal: SingleInstanceWakeup) -> bool {
        false
    }

    /// Starts an event-driven zero-idle-CPU local wakeup listener for secondary CLI launches
    /// (`clipboardx --toggle` / `clipboardx`), returning an RAII stop guard when supported.
    fn start_wakeup_listener(
        &self,
        _data_dir: &Path,
        _on_wakeup: Arc<dyn Fn(SingleInstanceWakeup) + Send + Sync>,
    ) -> Option<Box<dyn Send>> {
        None
    }

    /// Synchronizes OS launch-at-startup registration for the current executable.
    fn sync_launch_at_startup(&self, enabled: bool) -> Result<(), PlatformError>;

    /// Queries whether the OS startup manager currently permits the registered autostart entry
    /// (for example, Windows Task Manager `StartupApproved\Run`), returning `None` if unprobed.
    fn is_launch_at_startup_approved(&self) -> Option<bool> {
        None
    }

    /// Returns `true` when the desktop session exposes an active tray / StatusNotifier bus.
    fn has_tray_session_bus(&self) -> bool {
        true
    }

    /// Registers a synchronous flush hook executed when the OS signals session shutdown/termination.
    fn register_shutdown_flush(&self, _hook: ShutdownFlushHook) -> ShutdownHookGuard {
        ShutdownHookGuard::noop()
    }

    /// Creates the OS system tray / status-bar item with initial localized menu labels.
    fn create_tray(
        &self,
        initial_labels: &NativeTrayLabels,
    ) -> Result<Box<dyn TrayController>, PlatformError>;

    /// Returns `true` when the OS supports releasing its built-in `Win+V` clipboard shortcut via
    /// user-hive configuration (Windows `Explorer\Advanced\DisabledHotkeys`).
    fn supports_native_win_v_takeover(&self) -> bool {
        false
    }

    /// Queries whether `Explorer\Advanced\DisabledHotkeys` currently contains `'V'`.
    fn is_native_win_v_takeover_enabled(&self) -> bool {
        false
    }

    /// Adds or removes `'V'` in `HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced\DisabledHotkeys`
    /// using native OS registry APIs without spawning external shell interpreters.
    fn set_native_win_v_takeover(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(
            "native Explorer Win+V takeover is only available on Windows".to_owned(),
        ))
    }
}

/// Kernel-enforced single-instance lock backed by `std::fs::File::try_lock`.
#[derive(Debug)]
pub struct FileSingleInstanceLock {
    file: Option<File>,
}

impl FileSingleInstanceLock {
    pub fn lock_path_for(base_dir: &Path, user_tag: &str) -> PathBuf {
        let safe_user: String = user_tag
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(32)
            .collect();
        let suffix = if safe_user.is_empty() {
            "user"
        } else {
            safe_user.as_str()
        };
        base_dir.join(format!("clipboardx-instance-{suffix}.lock"))
    }

    pub fn default_lock_path() -> PathBuf {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let user_tag = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "user".to_owned());
        Self::lock_path_for(&base, &user_tag)
    }

    pub fn try_acquire_at(path: &Path) -> Option<Self> {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .ok()?;
        file.try_lock().ok()?;
        Some(Self { file: Some(file) })
    }

    pub fn try_acquire_default() -> Option<Self> {
        Self::try_acquire_at(&Self::default_lock_path())
    }

    pub fn release(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
        }
    }
}

impl Drop for FileSingleInstanceLock {
    fn drop(&mut self) {
        self.release();
    }
}

fn wakeup_signal_path(data_dir: &Path) -> PathBuf {
    data_dir.join(WAKEUP_SIGNAL_FILE_NAME)
}

fn parse_wakeup_payload(raw: &str) -> SingleInstanceWakeup {
    let normalized = raw.trim_start_matches('\u{FEFF}').trim();
    if normalized.eq_ignore_ascii_case("toggle") {
        SingleInstanceWakeup::Toggle
    } else {
        SingleInstanceWakeup::Wake
    }
}

pub fn send_single_instance_wakeup(
    data_dir: &Path,
    signal: SingleInstanceWakeup,
) -> io::Result<()> {
    fs::create_dir_all(data_dir)?;
    let payload = match signal {
        SingleInstanceWakeup::Wake => "wake",
        SingleInstanceWakeup::Toggle => "toggle",
    };
    fs::write(wakeup_signal_path(data_dir), payload)
}

pub fn clear_stale_single_instance_wakeup(data_dir: &Path) {
    let _ = fs::remove_file(wakeup_signal_path(data_dir));
}

pub fn poll_single_instance_wakeup(data_dir: &Path) -> Option<SingleInstanceWakeup> {
    let path = wakeup_signal_path(data_dir);
    let raw = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(_) => return None,
    };
    let _ = fs::remove_file(&path);
    let text = String::from_utf8_lossy(&raw);
    Some(parse_wakeup_payload(&text))
}

/// Resolves the persistent executable path registered for OS launch-at-startup.
pub fn resolve_autostart_executable_path(
    os: OsKind,
    current_exe: &Path,
    appimage_env: Option<&str>,
    appimage_exists: impl Fn(&Path) -> bool,
) -> Result<PathBuf, PlatformError> {
    match os {
        OsKind::Linux => {
            if let Some(raw_appimage) = appimage_env.map(str::trim).filter(|s| !s.is_empty()) {
                let candidate = PathBuf::from(raw_appimage);
                if appimage_exists(&candidate) {
                    return Ok(candidate);
                }
            }
            Ok(current_exe.to_path_buf())
        }
        OsKind::MacOs => {
            let exe_text = current_exe.to_string_lossy();
            if exe_text.contains("/AppTranslocation/") {
                return Err(PlatformError::Unsupported(
                    "ClipboardX is running under macOS App Translocation; please move ClipboardX.app into /Applications before enabling launch at startup".to_owned(),
                ));
            }
            Ok(current_exe.to_path_buf())
        }
        OsKind::Windows => Ok(current_exe.to_path_buf()),
    }
}

/// Formats an executable path for direct insertion into a Freedesktop Desktop Entry `Exec=`
/// line, rejecting control characters and applying the two-layer escaping required by the Desktop
/// Entry Specification (Key File string unescaping followed by `Exec` argument quoting and `%` ->
/// `%%` field-code doubling).
pub fn format_freedesktop_desktop_exec_arg(exec_path: &Path) -> Option<String> {
    let raw = exec_path.to_str()?;
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    let needs_quoting = raw.chars().any(|c| {
        matches!(
            c,
            ' ' | '\t'
                | '"'
                | '\\'
                | '$'
                | '`'
                | ';'
                | '&'
                | '|'
                | '<'
                | '>'
                | '('
                | ')'
                | '\''
                | '*'
                | '?'
                | '~'
                | '#'
                | '='
                | '['
                | ']'
                | '{'
                | '}'
                | '!'
        )
    });
    if !needs_quoting {
        return Some(raw.replace('%', "%%"));
    }
    // Desktop Entry string-value unescaping runs before `Exec=` argument splitting:
    // - `\\\\` -> key-file `\\` -> exec literal `\`
    // - `\\"` / `\\$` / `` \\` `` -> key-file `\"` / `\$` / `` \` `` -> exec literal `"`, `$`, `` ` ``
    let mut out = String::with_capacity(raw.len() + 12);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\\\\\"),
            '"' | '`' | '$' => {
                out.push_str("\\\\");
                out.push(ch);
            }
            '%' => out.push_str("%%"),
            other => out.push(other),
        }
    }
    out.push('"');
    Some(out)
}

/// Validates that `resolved_path` is non-empty and free of control characters before writing an
/// OS launch-at-startup registration entry.
pub fn validate_autostart_executable_path(resolved_path: &Path) -> Result<&str, PlatformError> {
    let raw = resolved_path.to_str().ok_or_else(|| {
        PlatformError::Unsupported("autostart executable path is not valid UTF-8".to_owned())
    })?;
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err(PlatformError::Unsupported(
            "autostart executable path is empty or contains control characters".to_owned(),
        ));
    }
    Ok(raw)
}

/// Formats `resolved_path` for `auto-launch` (`0.6.1+`) across OSes.
///
/// - Windows: wraps paths containing whitespace in a single surrounding quote pair (explicitly
///   accepted by `auto-launch`'s Windows command-line builder).
/// - Linux: returns the raw unescaped path because `auto-launch` (`0.6.1+`) already applies full
///   Desktop Entry quoting and `%` -> `%%` escaping inside `enable_xdg_autostart`; pre-quoting
///   or doubling `%` here would double-escape the generated `Exec=` line and break autostart.
/// - macOS: returns the raw absolute path required by `Path::exists()` validation in `auto-launch`.
pub fn format_autostart_app_path(os: OsKind, resolved_path: &Path) -> String {
    let raw = resolved_path.to_string_lossy().into_owned();
    match os {
        OsKind::Windows => {
            if raw.chars().any(char::is_whitespace) && !(raw.starts_with('"') && raw.ends_with('"'))
            {
                format!("\"{raw}\"")
            } else {
                raw
            }
        }
        OsKind::Linux | OsKind::MacOs => raw,
    }
}

/// Shared launch-at-startup synchronization logic parameterized by [`OsKind`].
pub fn sync_launch_at_startup_for_os(os: OsKind, enabled: bool) -> Result<(), PlatformError> {
    let current_exe = std::env::current_exe().map_err(|err| {
        PlatformError::Unsupported(format!("resolve executable path failed: {err}"))
    })?;
    let appimage_env = std::env::var("APPIMAGE").ok();

    let resolved_path =
        match resolve_autostart_executable_path(os, &current_exe, appimage_env.as_deref(), |p| {
            p.is_file()
        }) {
            Ok(path) => path,
            Err(_) if !enabled => current_exe,
            Err(err) => return Err(err),
        };
    if enabled {
        let _ = validate_autostart_executable_path(&resolved_path)?;
    }
    let exe_str = format_autostart_app_path(os, &resolved_path);

    let launcher = AutoLaunchBuilder::new()
        .set_app_name("ClipboardX")
        .set_app_path(&exe_str)
        .set_args(&["--minimized"])
        .build()
        .map_err(|err| PlatformError::Unsupported(format!("build auto-launch failed: {err}")))?;

    if enabled {
        launcher.enable().map_err(|err| {
            PlatformError::Unsupported(format!("enable launch at startup failed: {err}"))
        })?;
    } else if launcher.is_enabled().unwrap_or(false) {
        launcher.disable().map_err(|err| {
            PlatformError::Unsupported(format!("disable launch at startup failed: {err}"))
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use proptest::prelude::*;

    use super::*;

    #[test]
    fn single_instance_lock_and_wakeup_roundtrip() -> io::Result<()> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "cbx-plat-desktop-test-{}-{nanos}",
            std::process::id()
        ));
        let lock_path = FileSingleInstanceLock::lock_path_for(&dir, "../alice_01!");
        let first = FileSingleInstanceLock::try_acquire_at(&lock_path);
        assert!(first.is_some());
        assert!(FileSingleInstanceLock::try_acquire_at(&lock_path).is_none());
        drop(first);
        assert!(FileSingleInstanceLock::try_acquire_at(&lock_path).is_some());

        send_single_instance_wakeup(&dir, SingleInstanceWakeup::Toggle)?;
        assert_eq!(
            poll_single_instance_wakeup(&dir),
            Some(SingleInstanceWakeup::Toggle)
        );
        assert_eq!(poll_single_instance_wakeup(&dir), None);
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn autostart_path_handles_appimage_translocation_and_spaces() {
        let current = Path::new("/tmp/.mount_cbx/usr/bin/clipboardx");
        let outer = "/home/u/Apps/ClipboardX.AppImage";
        assert_eq!(
            resolve_autostart_executable_path(OsKind::Linux, current, Some(outer), |_| true)
                .ok()
                .as_deref(),
            Some(Path::new(outer))
        );

        let translocated = Path::new(
            "/private/var/folders/xx/AppTranslocation/UUID/d/ClipboardX.app/Contents/MacOS/clipboardx",
        );
        assert!(
            resolve_autostart_executable_path(OsKind::MacOs, translocated, None, |_| false)
                .is_err()
        );

        assert_eq!(
            format_autostart_app_path(
                OsKind::Windows,
                Path::new(r"C:\Program Files\CBX\clipboardx.exe")
            ),
            r#""C:\Program Files\CBX\clipboardx.exe""#
        );
        assert_eq!(
            format_autostart_app_path(
                OsKind::MacOs,
                Path::new("/Applications/My Apps/ClipboardX.app")
            ),
            "/Applications/My Apps/ClipboardX.app"
        );

        assert!(is_windows_startup_approved_bytes(&[]));
        assert!(is_windows_startup_approved_bytes(&[0x02, 0, 0, 0]));
        assert!(is_windows_startup_approved_bytes(&[0x06, 0, 0, 0]));
        assert!(!is_windows_startup_approved_bytes(&[0x03, 0, 0, 0]));
        assert!(!is_windows_startup_approved_bytes(&[0x01, 0, 0, 0]));
    }

    #[test]
    fn counterexample_explorer_disabled_hotkeys_preserves_other_keys_and_deletes_when_empty() {
        assert!(!is_explorer_win_v_disabled_in_value(None));
        assert!(!is_explorer_win_v_disabled_in_value(Some("")));
        assert!(!is_explorer_win_v_disabled_in_value(Some("SC")));
        assert!(is_explorer_win_v_disabled_in_value(Some("v")));
        assert!(is_explorer_win_v_disabled_in_value(Some("scV")));

        assert_eq!(
            update_explorer_disabled_hotkeys_value(None, true),
            Some("V".to_owned())
        );
        assert_eq!(update_explorer_disabled_hotkeys_value(None, false), None);
        assert_eq!(
            update_explorer_disabled_hotkeys_value(Some("V"), false),
            None
        );
        assert_eq!(
            update_explorer_disabled_hotkeys_value(Some("vV \t\r\n\0"), false),
            None
        );

        // Counterexample: user previously disabled Win+S and Win+C; toggling Win+V on and off
        // must never clobber existing 'S' and 'C' entries.
        assert_eq!(
            update_explorer_disabled_hotkeys_value(Some("SC"), true),
            Some("SCV".to_owned())
        );
        assert_eq!(
            update_explorer_disabled_hotkeys_value(Some("SCV"), false),
            Some("SC".to_owned())
        );
        assert_eq!(
            update_explorer_disabled_hotkeys_value(Some(" s c v S "), false),
            Some("SC".to_owned())
        );
    }

    /// Reference two-layer Freedesktop Desktop Entry `Exec=` single-argument decoder:
    /// 1. Key File string value unescaping (`\\`, `\s`, `\n`, `\t`, `\r`);
    /// 2. `Exec=` argument unquoting (`\"`, `\$`, `` \` ``, `\\`) and `%%` -> `%` unescaping.
    fn decode_desktop_entry_single_exec_arg(encoded: &str) -> Result<String, String> {
        // Layer 1: Key File string value unescaping.
        let mut keyfile_decoded = String::with_capacity(encoded.len());
        let mut chars = encoded.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('\\') => keyfile_decoded.push('\\'),
                    Some('s') => keyfile_decoded.push(' '),
                    Some('n') => keyfile_decoded.push('\n'),
                    Some('t') => keyfile_decoded.push('\t'),
                    Some('r') => keyfile_decoded.push('\r'),
                    Some(other) => {
                        return Err(format!("invalid Key File escape sequence `\\{other}`"));
                    }
                    None => return Err("dangling backslash in Key File string".to_owned()),
                }
            } else {
                keyfile_decoded.push(ch);
            }
        }

        // Layer 2: Exec argument unquoting and `%%` field-code expansion.
        let mut exec_decoded = String::with_capacity(keyfile_decoded.len());
        let mut in_quotes = false;
        let mut exec_chars = keyfile_decoded.chars();
        while let Some(ch) = exec_chars.next() {
            if in_quotes {
                match ch {
                    '"' => in_quotes = false,
                    '\\' => match exec_chars.next() {
                        Some(esc @ ('"' | '`' | '$' | '\\')) => exec_decoded.push(esc),
                        Some(other) => {
                            return Err(format!("invalid quoted Exec escape `\\{other}`"));
                        }
                        None => return Err("dangling backslash inside quoted Exec arg".to_owned()),
                    },
                    '%' => match exec_chars.next() {
                        Some('%') => exec_decoded.push('%'),
                        Some(other) => {
                            return Err(format!("unescaped Exec field code `%{other}`"));
                        }
                        None => return Err("dangling `%` inside quoted Exec arg".to_owned()),
                    },
                    other => exec_decoded.push(other),
                }
            } else {
                match ch {
                    '"' => in_quotes = true,
                    ' ' | '\t' => {
                        return Err("unquoted whitespace split Exec argument".to_owned());
                    }
                    '%' => match exec_chars.next() {
                        Some('%') => exec_decoded.push('%'),
                        Some(other) => {
                            return Err(format!("unescaped Exec field code `%{other}`"));
                        }
                        None => return Err("dangling `%` in Exec arg".to_owned()),
                    },
                    other => exec_decoded.push(other),
                }
            }
        }
        if in_quotes {
            return Err("unterminated double quote in Exec arg".to_owned());
        }
        Ok(exec_decoded)
    }

    #[test]
    fn counterexample_linux_autostart_passes_raw_path_and_desktop_entry_uses_two_layer_escaping() {
        // 1. `auto-launch 0.6.1` already runs `quote_xdg_exec_argument` on Linux `app_path`.
        //    Passing pre-quoted or `%%`-escaped text would double-escape into `Exec="\"...\""`
        //    or `%%%%` and break Linux autostart with ENOENT.
        let spaced_and_percent = Path::new("/home/alice/My Apps (v2)/ClipboardX_100%#1.AppImage");
        assert_eq!(
            format_autostart_app_path(OsKind::Linux, spaced_and_percent),
            "/home/alice/My Apps (v2)/ClipboardX_100%#1.AppImage"
        );
        assert!(validate_autostart_executable_path(Path::new("/tmp/evil\nExec=sh")).is_err());
        assert!(validate_autostart_executable_path(Path::new("")).is_err());
        assert!(validate_autostart_executable_path(spaced_and_percent).is_ok());

        // 2. Direct `.desktop` file rendering (`format_freedesktop_desktop_exec_arg`) must escape
        //    both the Key File string layer and the Exec quoting layer so `gio`/systemd launch
        //    decodes back to the exact original path.
        let tricky = Path::new(r#"/opt/My Apps/a"b\c$d`e 100%.AppImage"#);
        let encoded = format_freedesktop_desktop_exec_arg(tricky);
        assert_eq!(
            encoded.as_deref(),
            Some(r#""/opt/My Apps/a\\"b\\\\c\\$d\\`e 100%%.AppImage""#)
        );
        assert_eq!(
            decode_desktop_entry_single_exec_arg(encoded.as_deref().unwrap_or_default()),
            Ok(tricky.to_string_lossy().into_owned())
        );
        assert_eq!(
            format_freedesktop_desktop_exec_arg(Path::new("/tmp/evil\nExec=sh")),
            None
        );
    }

    proptest! {
        #[test]
        fn property_desktop_entry_exec_arg_roundtrips_through_two_layer_keyfile_and_exec_decode(
            seg_a in "[a-zA-Z0-9._%()#&=+ -]{1,12}",
            seg_b in "[a-zA-Z0-9._%\"$`\\\\ -]{1,12}",
        ) {
            let raw = format!("/opt/{seg_a}/{seg_b}/clipboardx");
            let formatted = format_freedesktop_desktop_exec_arg(Path::new(&raw));
            prop_assert!(formatted.is_some());
            if let Some(encoded) = formatted {
                prop_assert!(!encoded.chars().any(char::is_control));
                prop_assert_eq!(
                    decode_desktop_entry_single_exec_arg(&encoded),
                    Ok(raw.clone())
                );
            }
            // Linux `format_autostart_app_path` must preserve the raw path without pre-escaping
            // so `auto-launch 0.6.1` never double-quotes or quadruple-escapes `%`.
            prop_assert_eq!(format_autostart_app_path(OsKind::Linux, Path::new(&raw)), raw);
        }
        #[test]
        fn explorer_disabled_hotkeys_update_is_idempotent(
            existing in proptest::option::of("[A-Za-z0-9 \\t\\r\\n]{0,24}"),
            disable_v in any::<bool>(),
        ) {
            let once = update_explorer_disabled_hotkeys_value(existing.as_deref(), disable_v);
            let twice = update_explorer_disabled_hotkeys_value(once.as_deref(), disable_v);
            prop_assert_eq!(&once, &twice);
            prop_assert_eq!(
                is_explorer_win_v_disabled_in_value(once.as_deref()),
                disable_v
            );
        }

        #[test]
        fn explorer_disabled_hotkeys_preserves_all_non_v_letters_and_strips_v_on_disable(
            raw in "[A-Za-z0-9 \\t\\r\\n]{0,32}",
            disable_v in any::<bool>(),
        ) {
            let mut expected_non_v: Vec<char> = Vec::new();
            for ch in raw.chars() {
                if ch.is_control() || ch.is_whitespace() || ch.eq_ignore_ascii_case(&'V') {
                    continue;
                }
                let upper = ch.to_ascii_uppercase();
                if !expected_non_v.contains(&upper) {
                    expected_non_v.push(upper);
                }
            }

            let updated = update_explorer_disabled_hotkeys_value(Some(&raw), disable_v);
            if !disable_v {
                if expected_non_v.is_empty() {
                    prop_assert_eq!(updated, None);
                } else {
                    let expected_str: String = expected_non_v.iter().collect();
                    prop_assert_eq!(updated.as_deref(), Some(expected_str.as_str()));
                    prop_assert!(!is_explorer_win_v_disabled_in_value(updated.as_deref()));
                }
            } else {
                let text = updated.unwrap_or_default();
                prop_assert!(text.chars().any(|c| c == 'V'));
                for ch in &expected_non_v {
                    prop_assert!(text.contains(*ch));
                }
                let actual_non_v: Vec<char> = text.chars().filter(|&c| c != 'V').collect();
                prop_assert_eq!(actual_non_v, expected_non_v);
            }
        }
    }
}
