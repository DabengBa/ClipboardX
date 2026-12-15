//! Freedesktop `.desktop` entry provisioning, desktop database cache refresh, and
//! bounded retry policies for `org.freedesktop.host.portal.Registry.Register`.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const PORTAL_APP_ID: &str = cbx_model::WAYLAND_DESKTOP_APP_ID;
pub const PORTAL_HOST_REGISTRY_IFACE: &str = "org.freedesktop.host.portal.Registry";

const PORTAL_DESKTOP_FILENAME: &str = "dev.clipboardx.ClipboardX.desktop";
const DEFAULT_XDG_DATA_DIRS: &str = "/usr/local/share:/usr/share";
const PORTAL_MANAGED_DESKTOP_MARKER: &str = "# Managed by ClipboardX";

/// Retry backoff schedule after creating or updating the user-level `.desktop` file so
/// `xdg-desktop-portal` and KDE `kbuildsycoca` have time to index the newly written entry.
pub const PORTAL_REGISTER_RETRY_DELAYS_AFTER_WRITE: &[Duration] = &[
    Duration::from_millis(150),
    Duration::from_millis(300),
    Duration::from_millis(600),
    Duration::from_millis(1_000),
];

/// Shorter retry backoff schedule when the `.desktop` file already existed on disk but the
/// portal service is still warming up right after session login.
pub const PORTAL_REGISTER_RETRY_DELAYS_EXISTING: &[Duration] =
    &[Duration::from_millis(200), Duration::from_millis(500)];

/// Outcome of attempting to register [`PORTAL_APP_ID`] with `org.freedesktop.host.portal.Registry`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortalRegisterOutcome {
    Registered { attempts: usize },
    AlreadyRegistered { attempts: usize },
    PermanentError { attempts: usize, error: String },
    RetryExhausted { attempts: usize, last_error: String },
}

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

/// Renders a hidden (`NoDisplay=true`) user-level Freedesktop `.desktop` file so bare tarballs and
/// AppImages can register [`PORTAL_APP_ID`] with `org.freedesktop.portal.Registry` without
/// polluting the desktop launcher menu.
pub fn render_portal_desktop_entry(exec_path: &Path) -> Option<String> {
    let exec_arg = format_desktop_entry_exec_arg(exec_path)?;
    Some(format!(
        "[Desktop Entry]\n{PORTAL_MANAGED_DESKTOP_MARKER}\nType=Application\nName=ClipboardX\nComment=Offline-first clipboard manager\nExec={exec_arg}\nStartupWMClass={PORTAL_APP_ID}\nNoDisplay=true\nCategories=Utility;\n"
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

/// Returns `true` when `Registry.Register` reported that this D-Bus connection already owns a
/// registered application ID, which is idempotent success rather than a failure.
pub fn is_portal_registry_already_registered(err_msg: &str) -> bool {
    let lower = err_msg.to_ascii_lowercase();
    lower.contains("already registered") || lower.contains("alreadyregistered")
}

/// Returns `true` when a `Registry.Register` error indicates the portal or desktop database has
/// not yet indexed the newly written `.desktop` entry and a short retry is worthwhile.
pub fn is_retryable_portal_registry_error(err_msg: &str) -> bool {
    if is_portal_registry_already_registered(err_msg) {
        return false;
    }
    let lower = err_msg.to_ascii_lowercase();
    if lower.contains("unknowninterface")
        || lower.contains("unknownmethod")
        || lower.contains("unknownobject")
        || lower.contains("serviceunknown")
        || lower.contains("accessdenied")
        || lower.contains("invalidargs")
        || lower.contains("invalid app id")
    {
        return false;
    }
    lower.contains("app info not found")
        || lower.contains("failed to find app")
        || lower.contains("no desktop file")
        || lower.contains("desktop file not found")
        || (lower.contains("application") && lower.contains("not found"))
        || lower.contains("temporarily unavailable")
}

/// Selects the bounded retry backoff schedule for `Registry.Register`.
pub const fn portal_registry_retry_delays(desktop_entry_changed: bool) -> &'static [Duration] {
    if desktop_entry_changed {
        PORTAL_REGISTER_RETRY_DELAYS_AFTER_WRITE
    } else {
        PORTAL_REGISTER_RETRY_DELAYS_EXISTING
    }
}

/// Executes `Registry.Register` with bounded short-interval backoff on transient
/// `App info not found` responses while failing fast on permanent or unsupported errors.
pub fn run_portal_register_with_retry<F, S>(
    desktop_entry_changed: bool,
    mut attempt_register: F,
    mut sleep_fn: S,
) -> PortalRegisterOutcome
where
    F: FnMut() -> Result<(), String>,
    S: FnMut(Duration),
{
    let delays = portal_registry_retry_delays(desktop_entry_changed);
    let mut attempts = 0usize;

    loop {
        attempts += 1;
        match attempt_register() {
            Ok(()) => return PortalRegisterOutcome::Registered { attempts },
            Err(err) if is_portal_registry_already_registered(&err) => {
                return PortalRegisterOutcome::AlreadyRegistered { attempts };
            }
            Err(err) if !is_retryable_portal_registry_error(&err) => {
                return PortalRegisterOutcome::PermanentError {
                    attempts,
                    error: err,
                };
            }
            Err(err) => {
                let retry_index = attempts - 1;
                let Some(&delay) = delays.get(retry_index) else {
                    return PortalRegisterOutcome::RetryExhausted {
                        attempts,
                        last_error: err,
                    };
                };
                sleep_fn(delay);
            }
        }
    }
}

/// Returns `true` when a `GlobalShortcuts` session setup failure right after writing a fresh
/// `.desktop` entry should perform one short bounded retry instead of giving up permanently.
pub fn should_retry_portal_session_once(
    attempt: usize,
    desktop_entry_changed: bool,
    reason: &str,
) -> bool {
    if attempt > 0 || !desktop_entry_changed {
        return false;
    }
    let lower = reason.to_ascii_lowercase();
    if lower.contains("cancelled") {
        return false;
    }
    lower.contains("timed out")
        || lower.contains("app info not found")
        || lower.contains("rejected")
        || lower.contains("empty session_handle")
}

#[cfg(target_os = "linux")]
pub(crate) fn refresh_desktop_entry_caches_best_effort(apps_dir: &Path) {
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::Instant;

    const CACHE_REFRESH_TIMEOUT: Duration = Duration::from_millis(1_200);

    fn run_bounded_silent(program: &str, args: &[&std::ffi::OsStr], timeout: Duration) -> bool {
        let Ok(mut child) = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return false;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
            }
        }
    }

    let q_flag = std::ffi::OsStr::new("-q");
    let _ = run_bounded_silent(
        "update-desktop-database",
        &[q_flag, apps_dir.as_os_str()],
        CACHE_REFRESH_TIMEOUT,
    );
    if !run_bounded_silent("kbuildsycoca6", &[], CACHE_REFRESH_TIMEOUT) {
        let _ = run_bounded_silent("kbuildsycoca5", &[], CACHE_REFRESH_TIMEOUT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counterexample_kde_first_login_app_info_not_found_recovers_within_bounded_retries() {
        // Real KDE Wayland first-login error emitted right after writing
        // `~/.local/share/applications/dev.clipboardx.ClipboardX.desktop`.
        let err = "org.freedesktop.portal.Error.Failed: App info not found for 'dev.clipboardx.ClipboardX'";
        assert!(is_retryable_portal_registry_error(err));
        assert!(!is_portal_registry_already_registered(err));

        let mut calls = 0usize;
        let mut sleeps = Vec::new();
        let outcome = run_portal_register_with_retry(
            true,
            || {
                calls += 1;
                if calls < 3 {
                    Err(err.to_owned())
                } else {
                    Ok(())
                }
            },
            |d| sleeps.push(d),
        );
        assert_eq!(outcome, PortalRegisterOutcome::Registered { attempts: 3 });
        assert_eq!(
            sleeps,
            vec![Duration::from_millis(150), Duration::from_millis(300)]
        );
        assert!(should_retry_portal_session_once(
            0,
            true,
            "timed out waiting for XDG Desktop Portal response"
        ));
        assert!(!should_retry_portal_session_once(
            0,
            true,
            "Wayland GlobalShortcuts portal prompt was cancelled by the user"
        ));
        assert!(!should_retry_portal_session_once(
            1,
            true,
            "timed out waiting for XDG Desktop Portal response"
        ));
    }

    #[test]
    fn property_portal_register_retry_is_strictly_bounded_and_never_retries_permanent_errors() {
        let permanent_cases = [
            "org.freedesktop.DBus.Error.UnknownInterface: No such interface",
            "org.freedesktop.DBus.Error.UnknownMethod: Method Register not found",
            "org.freedesktop.DBus.Error.ServiceUnknown: org.freedesktop.portal.Desktop",
            "org.freedesktop.DBus.Error.AccessDenied: denied",
            "org.freedesktop.DBus.Error.InvalidArgs: invalid app id",
        ];
        for desktop_changed in [false, true] {
            for err in permanent_cases {
                assert!(
                    !is_retryable_portal_registry_error(err),
                    "permanent error must not retry: {err}"
                );
                let mut sleeps = 0usize;
                let outcome = run_portal_register_with_retry(
                    desktop_changed,
                    || Err(err.to_owned()),
                    |_| sleeps += 1,
                );
                assert_eq!(sleeps, 0);
                assert!(matches!(
                    outcome,
                    PortalRegisterOutcome::PermanentError { attempts: 1, .. }
                ));
            }

            let expected_delays = portal_registry_retry_delays(desktop_changed);
            let mut recorded_sleeps = Vec::new();
            let exhausted = run_portal_register_with_retry(
                desktop_changed,
                || Err("App info not found for 'dev.clipboardx.ClipboardX'".to_owned()),
                |d| recorded_sleeps.push(d),
            );
            assert_eq!(recorded_sleeps, expected_delays);
            assert_eq!(
                exhausted,
                PortalRegisterOutcome::RetryExhausted {
                    attempts: expected_delays.len() + 1,
                    last_error: "App info not found for 'dev.clipboardx.ClipboardX'".to_owned(),
                }
            );
            let total_wait: Duration = recorded_sleeps.iter().copied().sum();
            assert!(
                total_wait <= Duration::from_secs(3),
                "retry backoff must stay bounded well under 30s bind timeout: {total_wait:?}"
            );

            let already = run_portal_register_with_retry(
                desktop_changed,
                || Err("Connection already registered".to_owned()),
                |_| panic!("already-registered must not sleep"),
            );
            assert_eq!(
                already,
                PortalRegisterOutcome::AlreadyRegistered { attempts: 1 }
            );
        }
    }
}
