//! Pure-Rust D-Bus session helpers powered by `zbus::blocking` with bounded worker timeouts.
//!
//! Replaces external child-process D-Bus CLI calls with in-process `zbus` session RPCs for
//! fail-closed `org.freedesktop.secrets` unlock probing, XDG Desktop Portal `GlobalShortcuts`
//! version probing, and `org.freedesktop.FileManager1.ShowItems` file reveal.

use std::path::Path;

/// Verifies whether a D-Bus session bus socket is reachable from `DBUS_SESSION_BUS_ADDRESS`
/// or `$XDG_RUNTIME_DIR/bus`.
pub fn has_dbus_session_bus_with<F>(
    dbus_addr: Option<&str>,
    xdg_runtime_dir: Option<&str>,
    mut path_exists: F,
) -> bool
where
    F: FnMut(&Path) -> bool,
{
    let check_xdg_bus = |xdg: Option<&str>, exists: &mut F| -> bool {
        xdg.map(str::trim)
            .filter(|dir| !dir.is_empty())
            .is_some_and(|dir| exists(&Path::new(dir).join("bus")))
    };

    let trimmed_addr = dbus_addr.map(str::trim).filter(|s| !s.is_empty());
    let Some(addr) = trimmed_addr else {
        return check_xdg_bus(xdg_runtime_dir, &mut path_exists);
    };

    for entry in addr.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(params) = entry.strip_prefix("unix:") {
            for param in params.split(',') {
                if let Some(sock_path) = param.strip_prefix("path=") {
                    if !sock_path.is_empty() && path_exists(Path::new(sock_path)) {
                        return true;
                    }
                } else if let Some(abstract_name) = param.strip_prefix("abstract=") {
                    if !abstract_name.is_empty() {
                        return true;
                    }
                } else if param == "runtime=yes" && check_xdg_bus(xdg_runtime_dir, &mut path_exists)
                {
                    return true;
                }
            }
        }
    }

    false
}

/// Evaluates a typed `org.freedesktop.Secret.Collection.Locked` property query fail-closed,
/// returning `true` exclusively when the default collection exists and `Locked == false`.
pub const fn is_secret_collection_unlocked(locked_property: Option<bool>) -> bool {
    matches!(locked_property, Some(false))
}

/// Evaluates a typed `org.freedesktop.portal.GlobalShortcuts.version` property query,
/// returning `true` exclusively when the portal interface reports `version >= 1`.
pub const fn is_portal_global_shortcuts_supported(version_property: Option<u32>) -> bool {
    matches!(version_property, Some(ver) if ver >= 1)
}

/// Evaluates a typed `org.freedesktop.portal.RemoteDesktop.version` property query,
/// returning `true` exclusively when the portal interface reports `version >= 2`
/// (`ConnectToEIS` and persistent `restore_token` support).
pub const fn is_portal_remote_desktop_supported(version_property: Option<u32>) -> bool {
    matches!(version_property, Some(ver) if ver >= 2)
}

/// Parses a D-Bus `Properties.Get("org.freedesktop.Secret.Collection", "Locked")` text reply,
/// returning `true` exclusively when the query succeeded and confirmed `Locked == false`.
pub fn parse_secret_collection_unlocked_reply(exit_ok: bool, stdout: &str) -> bool {
    if !exit_ok {
        return false;
    }
    stdout
        .split_whitespace()
        .collect::<Vec<_>>()
        .windows(2)
        .any(|pair| pair == ["boolean", "false"])
}

/// Parses a D-Bus `Properties.Get("org.freedesktop.portal.GlobalShortcuts", "version")` text
/// reply, returning `true` exclusively when the interface reports `uint32 >= 1`.
pub fn parse_portal_global_shortcuts_version_reply(exit_ok: bool, stdout: &str) -> bool {
    if !exit_ok {
        return false;
    }
    stdout
        .split_whitespace()
        .collect::<Vec<_>>()
        .windows(2)
        .any(|pair| pair[0] == "uint32" && pair[1].parse::<u32>().is_ok_and(|ver| ver >= 1))
}

/// Encodes an absolute Linux local path into an RFC 3986 `file://` URI suitable for D-Bus
/// `org.freedesktop.FileManager1.ShowItems`, preserving literal POSIX backslashes as `%5C`.
pub fn encode_dbus_file_uri(path: &Path) -> Option<String> {
    let raw = path.as_os_str().to_string_lossy();
    cbx_platform_shared::encode_local_path_to_file_uri(&raw)
}

#[cfg(target_os = "linux")]
pub(crate) use linux_imp::{
    has_live_dbus_session_bus, probe_portal_global_shortcuts, probe_portal_remote_desktop,
    probe_secret_service_unlocked, probe_status_notifier_watcher, try_file_manager_show_item,
};

#[cfg(target_os = "linux")]
mod linux_imp {
    use std::path::Path;
    use std::sync::{OnceLock, mpsc};
    use std::thread;
    use std::time::Duration;

    use zbus::blocking::{Connection, Proxy};

    use super::{
        encode_dbus_file_uri, has_dbus_session_bus_with, is_portal_global_shortcuts_supported,
        is_portal_remote_desktop_supported, is_secret_collection_unlocked,
    };

    const DBUS_PROBE_TIMEOUT: Duration = Duration::from_millis(200);
    const DBUS_FILE_MANAGER_TIMEOUT: Duration = Duration::from_millis(800);
    const MAX_INFLIGHT_DBUS_WORKERS: usize = 4;

    static INFLIGHT_DBUS_WORKERS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    struct DbusWorkerSlotGuard;

    impl DbusWorkerSlotGuard {
        fn try_acquire() -> Option<Self> {
            let mut cur = INFLIGHT_DBUS_WORKERS.load(std::sync::atomic::Ordering::Acquire);
            loop {
                if cur >= MAX_INFLIGHT_DBUS_WORKERS {
                    return None;
                }
                match INFLIGHT_DBUS_WORKERS.compare_exchange_weak(
                    cur,
                    cur + 1,
                    std::sync::atomic::Ordering::AcqRel,
                    std::sync::atomic::Ordering::Acquire,
                ) {
                    Ok(_) => return Some(Self),
                    Err(next) => cur = next,
                }
            }
        }
    }

    impl Drop for DbusWorkerSlotGuard {
        fn drop(&mut self) {
            INFLIGHT_DBUS_WORKERS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
    }

    pub(crate) fn has_live_dbus_session_bus() -> bool {
        let dbus_addr = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok();
        let xdg_runtime_dir = std::env::var("XDG_RUNTIME_DIR").ok();
        has_dbus_session_bus_with(dbus_addr.as_deref(), xdg_runtime_dir.as_deref(), |path| {
            path.exists()
        })
    }

    fn run_dbus_session_with_timeout<T, F>(timeout: Duration, op: F) -> Option<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Option<T> + Send + 'static,
    {
        if !has_live_dbus_session_bus() {
            return None;
        }
        let slot = DbusWorkerSlotGuard::try_acquire()?;
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("cbx-dbus-rpc".to_owned())
            .spawn(move || {
                let _slot = slot;
                let outcome = Connection::session().ok().and_then(|conn| op(&conn));
                let _ = tx.send(outcome);
            })
            .ok()?;
        rx.recv_timeout(timeout).ok().flatten()
    }

    pub(crate) fn probe_secret_service_unlocked() -> bool {
        static SECRET_READY: OnceLock<bool> = OnceLock::new();
        *SECRET_READY.get_or_init(|| {
            let locked = run_dbus_session_with_timeout(DBUS_PROBE_TIMEOUT, |conn| {
                for collection_path in [
                    "/org/freedesktop/secrets/aliases/default",
                    "/org/freedesktop/secrets/collection/default",
                ] {
                    if let Ok(proxy) = Proxy::new(
                        conn,
                        "org.freedesktop.secrets",
                        collection_path,
                        "org.freedesktop.Secret.Collection",
                    ) && let Ok(is_locked) = proxy.get_property::<bool>("Locked")
                    {
                        return Some(is_locked);
                    }
                }
                None
            });
            is_secret_collection_unlocked(locked)
        })
    }

    pub(crate) fn probe_portal_global_shortcuts() -> bool {
        static PORTAL_READY: OnceLock<bool> = OnceLock::new();
        *PORTAL_READY.get_or_init(|| {
            let version = run_dbus_session_with_timeout(DBUS_PROBE_TIMEOUT, |conn| {
                let proxy = Proxy::new(
                    conn,
                    "org.freedesktop.portal.Desktop",
                    "/org/freedesktop/portal/desktop",
                    "org.freedesktop.portal.GlobalShortcuts",
                )
                .ok()?;
                proxy.get_property::<u32>("version").ok()
            });
            is_portal_global_shortcuts_supported(version)
        })
    }

    pub(crate) fn probe_portal_remote_desktop() -> bool {
        static PORTAL_RD_READY: OnceLock<bool> = OnceLock::new();
        *PORTAL_RD_READY.get_or_init(|| {
            let version = run_dbus_session_with_timeout(DBUS_PROBE_TIMEOUT, |conn| {
                let proxy = Proxy::new(
                    conn,
                    "org.freedesktop.portal.Desktop",
                    "/org/freedesktop/portal/desktop",
                    "org.freedesktop.portal.RemoteDesktop",
                )
                .ok()?;
                proxy.get_property::<u32>("version").ok()
            });
            is_portal_remote_desktop_supported(version)
        })
    }

    pub(crate) fn probe_status_notifier_watcher() -> bool {
        run_dbus_session_with_timeout(DBUS_PROBE_TIMEOUT, |conn| {
            let dbus = Proxy::new(
                conn,
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
            )
            .ok()?;
            for name in [
                "org.kde.StatusNotifierWatcher",
                "org.freedesktop.StatusNotifierWatcher",
            ] {
                if dbus
                    .call::<_, _, bool>("NameHasOwner", &(name,))
                    .unwrap_or(false)
                {
                    return Some(true);
                }
            }
            Some(false)
        })
        .unwrap_or(false)
    }

    pub(crate) fn try_file_manager_show_item(target: &Path) -> bool {
        let resolved = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
        let Some(uri) = encode_dbus_file_uri(&resolved) else {
            return false;
        };
        run_dbus_session_with_timeout(DBUS_FILE_MANAGER_TIMEOUT, move |conn| {
            let proxy = Proxy::new(
                conn,
                "org.freedesktop.FileManager1",
                "/org/freedesktop/FileManager1",
                "org.freedesktop.FileManager1",
            )
            .ok()?;
            let items = vec![uri.as_str()];
            proxy.call::<_, _, ()>("ShowItems", &(items, "")).ok()
        })
        .is_some()
    }
}
