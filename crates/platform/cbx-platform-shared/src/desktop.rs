//! Pure-safe platform contract for system tray controllers, OS launch-at-startup registration
//! (guarding against Linux AppImage FUSE mounts and macOS App Translocation), kernel-backed
//! single-instance file locks, and secondary-instance wakeup signals.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use auto_launch::AutoLaunchBuilder;
use cbx_domain::{
    NativeTrayLabels, OsKind, PlatformError, SingleInstanceWakeup, TrayAction,
    is_valid_quick_paste_slot, parse_quick_paste_slot,
};

/// Embedded 64x64 color icon for desktop trays.
pub const BRAND_TRAY_ICON_PNG: &[u8] = include_bytes!("../../../../assets/brand/tray_icon_64.png");
/// Embedded 44x44 alpha mask for system-tinted tray icons.
pub const BRAND_TRAY_TEMPLATE_PNG: &[u8] =
    include_bytes!("../../../../assets/brand/tray_icon_macos_template_44.png");
pub const TRAY_ICON_ID: &str = "clipboardx";
pub const TRAY_APP_TITLE: &str = "ClipboardX";

const WAKEUP_QUEUE_DIR_NAME: &str = "wakeup_queue";
/// Canonical single-instance lock filename when anchored inside a stable per-user directory.
pub const SINGLE_INSTANCE_LOCK_FILE_NAME: &str = "clipboardx-instance.lock";

/// Active system tray controller handle (main-thread safe; removes tray icon when dropped).
pub trait TrayController {
    /// Polls the next pending tray click or native tray menu action without blocking.
    fn poll_action(&self) -> Option<TrayAction>;

    /// Updates localized menu item labels on platforms using OS-native tray menus.
    fn sync_labels(&self, labels: &NativeTrayLabels);

    /// Installs an optional wake callback invoked whenever a tray action is queued, returning
    /// `true` when the backend pushes wakeups instead of requiring periodic polling.
    fn set_wakeup_callback(&self, _callback: Arc<dyn Fn() + Send + Sync + 'static>) -> bool {
        false
    }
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

/// Notification that the desktop environment changed and platform facts may need refreshing.
pub type DesktopCapabilityChangeSink = Arc<dyn Fn() + Send + Sync + 'static>;

/// Owns a desktop capability change registration.
pub struct DesktopCapabilitySubscription {
    cleanup: Option<Box<dyn FnOnce() + Send>>,
}

impl DesktopCapabilitySubscription {
    pub fn new(cleanup: impl FnOnce() + Send + 'static) -> Self {
        Self {
            cleanup: Some(Box::new(cleanup)),
        }
    }
}

impl Drop for DesktopCapabilitySubscription {
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup.take() {
            cleanup();
        }
    }
}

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

/// Optional extension for platforms supporting native `Win+V` shortcut takeover (Windows).
pub trait WinVTakeover: Send + Sync {
    fn is_win_v_takeover_enabled(&self) -> bool;
    fn set_win_v_takeover(&self, enabled: bool) -> Result<(), PlatformError>;
}

/// Platform backend contract for single-instance locking, launch-at-startup, system tray,
/// and OS shutdown/logoff flush hooks.
pub trait DesktopBackend: Send + Sync {
    /// Subscribes to available desktop capability change hints without probing or prompting.
    /// Native callbacks should only forward the hint. A callback already in flight may finish
    /// after the subscription is released. Returns `None` if no source is available.
    fn watch_capability_changes(
        &self,
        _on_change: DesktopCapabilityChangeSink,
    ) -> Result<Option<DesktopCapabilitySubscription>, PlatformError> {
        Ok(None)
    }

    /// Returns the optional Windows-only `Win+V` takeover extension when supported.
    fn win_v_takeover(&self) -> Option<&dyn WinVTakeover> {
        None
    }

    /// Claims the per-user single-instance lock, returning an opaque RAII handle held for the
    /// process lifetime, or `None` if another ClipboardX instance is already running.
    fn try_acquire_single_instance(&self) -> Option<Box<dyn Send>>;

    /// Fallible variant of [`Self::try_acquire_single_instance`] that distinguishes "another
    /// instance is running" (`Ok(None)`) from a real lock I/O failure (`Err`). Callers must not
    /// treat an I/O failure as an existing instance and forward a wakeup to nobody.
    fn try_acquire_single_instance_checked(
        &self,
    ) -> Result<Option<Box<dyn Send>>, SingleInstanceLockError> {
        match self.try_acquire_single_instance() {
            Some(guard) => Ok(Some(guard)),
            None => Err(SingleInstanceLockError::AlreadyRunning),
        }
    }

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
        self.win_v_takeover().is_some()
    }

    /// Queries whether `Explorer\Advanced\DisabledHotkeys` currently contains `'V'`.
    fn is_native_win_v_takeover_enabled(&self) -> bool {
        self.win_v_takeover()
            .is_some_and(WinVTakeover::is_win_v_takeover_enabled)
    }

    /// Adds or removes `'V'` in `HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced\DisabledHotkeys`
    /// using native OS registry APIs without spawning external shell interpreters.
    fn set_native_win_v_takeover(&self, enabled: bool) -> Result<(), PlatformError> {
        match self.win_v_takeover() {
            Some(ext) => ext.set_win_v_takeover(enabled),
            None => Err(PlatformError::unsupported(
                "native Explorer Win+V takeover is only available on Windows".to_owned(),
            )),
        }
    }
}

/// Resolves the canonical per-user single-instance lock path for `os` from environment variables.
///
/// - macOS anchors the lock inside `$HOME/Library/Application Support/ClipboardX/` so differing
///   `TMPDIR` or `USER` values across `launchd` LaunchAgents, Finder/Launchpad, and terminals
///   always contend on the exact same lock file.
/// - Linux prefers `$XDG_RUNTIME_DIR` and falls back to `$XDG_CACHE_HOME/clipboardx` or
///   `$HOME/.cache/clipboardx` before using the system temp directory.
/// - Windows fallback uses `$LOCALAPPDATA/ClipboardX` before the system temp directory.
pub fn resolve_single_instance_lock_path_with_env<F>(
    os: OsKind,
    get_env: F,
    fallback_temp_dir: &Path,
) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    let non_empty_env = |key: &str| -> Option<PathBuf> {
        get_env(key)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let user_tag = get_env("USER")
        .or_else(|| get_env("USERNAME"))
        .unwrap_or_else(|| "user".to_owned());

    match os {
        OsKind::MacOs => {
            if let Some(home) = non_empty_env("HOME") {
                return home
                    .join("Library")
                    .join("Application Support")
                    .join("ClipboardX")
                    .join(SINGLE_INSTANCE_LOCK_FILE_NAME);
            }
            FileSingleInstanceLock::lock_path_for(fallback_temp_dir, &user_tag)
        }
        OsKind::Linux => {
            if let Some(runtime_dir) = non_empty_env("XDG_RUNTIME_DIR") {
                return FileSingleInstanceLock::lock_path_for(&runtime_dir, &user_tag);
            }
            if let Some(cache_home) = non_empty_env("XDG_CACHE_HOME") {
                return cache_home
                    .join("clipboardx")
                    .join(SINGLE_INSTANCE_LOCK_FILE_NAME);
            }
            if let Some(home) = non_empty_env("HOME") {
                return home
                    .join(".cache")
                    .join("clipboardx")
                    .join(SINGLE_INSTANCE_LOCK_FILE_NAME);
            }
            FileSingleInstanceLock::lock_path_for(fallback_temp_dir, &user_tag)
        }
        OsKind::Windows => {
            if let Some(local_app_data) = non_empty_env("LOCALAPPDATA") {
                return local_app_data
                    .join("ClipboardX")
                    .join(SINGLE_INSTANCE_LOCK_FILE_NAME);
            }
            FileSingleInstanceLock::lock_path_for(fallback_temp_dir, &user_tag)
        }
    }
}

/// Returns the explicitly requested data directory: the last non-empty `--data-dir <PATH>` or
/// `--data-dir=<PATH>` argument, otherwise a non-empty `CLIPBOARDX_DATA_DIR`. Mirrors the rule the
/// engine uses to resolve the active data directory, so every single-instance primitive keys on
/// the same directory the instance actually opens.
pub fn explicit_data_dir_from<F>(args: &[String], get_env: F) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    let mut found = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let value = if arg == "--data-dir" {
            iter.next().map(String::as_str)
        } else {
            arg.strip_prefix("--data-dir=")
        };
        if let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) {
            found = Some(value.to_owned());
        }
    }
    found.or_else(|| {
        get_env("CLIPBOARDX_DATA_DIR")
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    })
}

/// Normalizes an explicit data directory so the hash stays identical before and after the
/// directory is created on disk, stripping Windows extended-length prefixes and resolving the
/// deepest existing ancestor when the leaf does not exist yet.
pub fn normalize_explicit_data_dir_with(
    os: OsKind,
    raw: &str,
    canonicalize: impl Fn(&Path) -> io::Result<PathBuf>,
    current_dir: impl Fn() -> io::Result<PathBuf>,
) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let is_abs = match os {
        OsKind::Windows => Path::new(trimmed).is_absolute(),
        OsKind::MacOs | OsKind::Linux => trimmed.starts_with('/'),
    };
    let abs = if is_abs {
        PathBuf::from(trimmed)
    } else if let Ok(cwd) = current_dir() {
        cwd.join(trimmed)
    } else {
        PathBuf::from(trimmed)
    };

    let resolved = if let Ok(canon) = canonicalize(&abs) {
        canon.to_string_lossy().into_owned()
    } else {
        let mut cursor = abs.as_path();
        let mut tail = Vec::new();
        let mut base = None;
        while let Some(parent) = cursor.parent() {
            if let Some(name) = cursor.file_name() {
                tail.push(name.to_string_lossy().into_owned());
            }
            if let Ok(canon_parent) = canonicalize(parent) {
                base = Some(canon_parent.to_string_lossy().into_owned());
                break;
            }
            if parent == cursor {
                break;
            }
            cursor = parent;
        }
        if let Some(mut rebuilt) = base {
            let sep = match os {
                OsKind::Windows => '\\',
                OsKind::MacOs | OsKind::Linux => '/',
            };
            for seg in tail.into_iter().rev() {
                if !rebuilt.ends_with(sep) {
                    rebuilt.push(sep);
                }
                rebuilt.push_str(&seg);
            }
            rebuilt
        } else {
            abs.to_string_lossy().into_owned()
        }
    };

    normalize_instance_dir_string(os, &resolved)
}

fn normalize_instance_dir_string(os: OsKind, raw: &str) -> String {
    let trimmed = raw.trim();
    match os {
        OsKind::Windows => {
            let replaced = trimmed.replace('/', "\\");
            let stripped = if let Some(unc) = replaced
                .strip_prefix(r"\\?\UNC\")
                .or_else(|| replaced.strip_prefix(r"\\?\unc\"))
            {
                format!(r"\\{unc}")
            } else if let Some(plain) = replaced.strip_prefix(r"\\?\") {
                plain.to_owned()
            } else {
                replaced
            };
            // Preserve drive roots such as `C:\` while stripping trailing separators elsewhere.
            let mut end = stripped.len();
            while end > 3 && stripped.as_bytes()[end - 1] == b'\\' {
                end -= 1;
            }
            stripped[..end].to_owned()
        }
        OsKind::MacOs | OsKind::Linux => {
            let mut end = trimmed.len();
            while end > 1 && trimmed.as_bytes()[end - 1] == b'/' {
                end -= 1;
            }
            trimmed[..end].to_owned()
        }
    }
}

/// Returns the explicitly requested data directory of the current process, normalized consistently
/// whether or not the directory has already been created on disk.
pub fn current_explicit_data_dir() -> Option<String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let os = OsKind::from_std_env();
    explicit_data_dir_from(&args, |key| std::env::var(key).ok()).map(|raw| {
        normalize_explicit_data_dir_with(os, &raw, |p| fs::canonicalize(p), std::env::current_dir)
    })
}

/// FNV-1a hash identifying an explicit data directory. Windows paths compare case-insensitively
/// with `/` and `\` treated alike and extended-length prefixes stripped; Unix paths compare
/// byte-for-byte after trimming redundant trailing slashes.
pub fn data_dir_instance_hash(os: OsKind, dir: &str) -> u64 {
    let normalized = normalize_instance_dir_string(os, dir);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in normalized.bytes() {
        let norm = match os {
            OsKind::Windows => b.to_ascii_lowercase(),
            OsKind::MacOs | OsKind::Linux => b,
        };
        hash ^= u64::from(norm);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Derives the lock file used by an instance with an explicit data directory from the default
/// lock path, keeping the same parent directory (`clipboardx-instance.lock` becomes
/// `clipboardx-instance-<hash>.lock`).
pub fn lock_path_for_data_dir(default_path: &Path, dir_hash: u64) -> PathBuf {
    let stem = default_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clipboardx-instance");
    default_path.with_file_name(format!("{stem}-{dir_hash:016x}.lock"))
}

/// Failure to claim the per-user single-instance lock. Distinguishes a genuine lock held by
/// another running instance from an I/O failure that must be surfaced instead of treated as
/// "already running".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SingleInstanceLockError {
    /// Another ClipboardX instance already holds the lock.
    AlreadyRunning,
    /// The lock path could not be created, opened, or locked due to an OS error.
    Io(String),
}

impl std::fmt::Display for SingleInstanceLockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyRunning => f.write_str("another ClipboardX instance is already running"),
            Self::Io(msg) => write!(f, "single-instance lock I/O failure: {msg}"),
        }
    }
}

impl std::error::Error for SingleInstanceLockError {}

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

    /// Lock path for the current process: the per-user default, or a data-directory-specific
    /// sibling when `--data-dir` / `CLIPBOARDX_DATA_DIR` selects an explicit directory.
    pub fn default_lock_path_for_os(os: OsKind) -> PathBuf {
        let default_path = resolve_single_instance_lock_path_with_env(
            os,
            |key| std::env::var(key).ok(),
            &std::env::temp_dir(),
        );
        match current_explicit_data_dir() {
            Some(dir) => lock_path_for_data_dir(&default_path, data_dir_instance_hash(os, &dir)),
            None => default_path,
        }
    }

    /// Attempts to acquire the single-instance lock file without blocking.
    ///
    /// Returns `Ok(Some(lock))` when acquired, `Ok(None)` when another instance already holds
    /// the lock (`WouldBlock`), and `Err(io_error)` for any real I/O failure (permission denied,
    /// read-only filesystem, invalid path) so callers never mistake an I/O error for a running
    /// instance and silently forward a wakeup to nobody.
    pub fn try_acquire_at(path: &Path) -> io::Result<Option<Self>> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { file: Some(file) })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(err)) => Err(err),
        }
    }

    pub fn try_acquire_for_os(os: OsKind) -> io::Result<Option<Self>> {
        Self::try_acquire_at(&Self::default_lock_path_for_os(os))
    }

    /// Typed variant of [`Self::try_acquire_for_os`] for [`DesktopBackend`] implementations.
    pub fn acquire_for_os(os: OsKind) -> Result<Option<Self>, SingleInstanceLockError> {
        match Self::try_acquire_for_os(os) {
            Ok(lock) => Ok(lock),
            Err(err) => Err(SingleInstanceLockError::Io(err.to_string())),
        }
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

/// One owner per desktop session. Worker restarts reuse the same inbox.
pub struct FileWakeupInbox {
    queue_dir: PathBuf,
    prefix: String,
    _lease: File,
}

impl FileWakeupInbox {
    pub fn open(data_dir: &Path) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let queue_dir = data_dir.join(WAKEUP_QUEUE_DIR_NAME);
        fs::create_dir_all(&queue_dir)?;
        if active_wakeup_prefix(&queue_dir)?.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "file wakeup receiver already active",
            ));
        }
        // The process already owns the desktop instance lock. Never replay a past session.
        for entry in fs::read_dir(&queue_dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let stem = name
                .trim_start_matches('.')
                .split('.')
                .next()
                .unwrap_or_default();
            if !stem.contains('-') || !stem.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
                continue;
            }
            if name.ends_with(".cmd")
                || name.ends_with(".ready")
                || name.ends_with(".cmd.claim")
                || name.ends_with(".cmd.tmp")
                || name.ends_with(".ready.tmp")
            {
                let _ = fs::remove_file(entry.path());
            }
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        let prefix = format!(
            "{nanos}-{}-{}-",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let tmp = queue_dir.join(format!("{prefix}.ready.tmp"));
        let lease = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&tmp)?;
        lease.try_lock().map_err(io::Error::from)?;
        fs::rename(tmp, queue_dir.join(format!("{prefix}.ready")))?;
        Ok(Self {
            queue_dir,
            prefix,
            _lease: lease,
        })
    }

    pub fn poll(&self) -> Option<SingleInstanceWakeup> {
        let queue_dir = &self.queue_dir;
        if let Ok(entries) = fs::read_dir(queue_dir) {
            let mut pending: Vec<(String, PathBuf)> = entries
                .flatten()
                .filter_map(|entry| {
                    let name = entry.file_name().into_string().ok()?;
                    if name.starts_with(&self.prefix) && name.ends_with(".cmd") {
                        Some((name, entry.path()))
                    } else {
                        None
                    }
                })
                .collect();
            pending.sort_by(|a, b| a.0.cmp(&b.0));
            for (_, entry_path) in pending {
                if let Some(raw) = claim_wakeup(&entry_path) {
                    let text = String::from_utf8_lossy(&raw);
                    if let Some(signal) = parse_wakeup_payload(&text) {
                        return Some(signal);
                    }
                }
            }
        }

        None
    }
}

// Only the receiver holds an exclusive lock. Concurrent senders never imply readiness.
fn active_wakeup_prefix(dir: &Path) -> io::Result<Option<String>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(prefix) = name.to_str().and_then(|s| s.strip_suffix(".ready")) else {
            continue;
        };
        if !prefix.ends_with('-')
            || !prefix.bytes().all(|b| b.is_ascii_digit() || b == b'-')
            || !entry.file_type()?.is_file()
        {
            continue;
        }
        let file = match File::open(entry.path()) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        match file.try_lock_shared() {
            Ok(()) => continue,
            Err(fs::TryLockError::WouldBlock) => return Ok(Some(prefix.to_owned())),
            Err(fs::TryLockError::Error(err)) => return Err(err),
        }
    }
    Ok(None)
}

fn claim_wakeup(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let claim = path.with_extension("cmd.claim");
    fs::rename(path, &claim).ok()?;
    let result = (|| {
        if !fs::symlink_metadata(&claim).ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        File::open(&claim)
            .ok()?
            .take(65)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() <= 64).then_some(bytes)
    })();
    let _ = fs::remove_file(claim);
    result
}

fn parse_wakeup_payload(raw: &str) -> Option<SingleInstanceWakeup> {
    let normalized = raw.trim_start_matches('\u{FEFF}').trim();
    if normalized.is_empty() {
        return None;
    }
    if normalized.eq_ignore_ascii_case("toggle") {
        return Some(SingleInstanceWakeup::Toggle);
    }
    if let Some((prefix, rest)) = normalized.split_once(':')
        && prefix.eq_ignore_ascii_case("paste-slot")
    {
        return parse_quick_paste_slot(rest).map(SingleInstanceWakeup::PasteSlot);
    }
    normalized
        .eq_ignore_ascii_case("wake")
        .then_some(SingleInstanceWakeup::Wake)
}

pub fn send_single_instance_wakeup(
    data_dir: &Path,
    signal: SingleInstanceWakeup,
) -> io::Result<()> {
    static WAKEUP_ENQUEUE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let queue_dir = data_dir.join(WAKEUP_QUEUE_DIR_NAME);
    let prefix = active_wakeup_prefix(&queue_dir)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotConnected,
            "no active file wakeup receiver",
        )
    })?;
    let payload: String = match signal {
        SingleInstanceWakeup::Wake => "wake".to_owned(),
        SingleInstanceWakeup::Toggle => "toggle".to_owned(),
        SingleInstanceWakeup::PasteSlot(slot) => {
            if !is_valid_quick_paste_slot(slot) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("quick-paste slot {slot} out of range 1..=9"),
                ));
            }
            format!("paste-slot:{slot}")
        }
    };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let seq = WAKEUP_ENQUEUE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let entry_name = format!("{prefix}{nanos:024}-{pid:010}-{seq:010}.cmd");
    let target = queue_dir.join(&entry_name);
    let tmp = queue_dir.join(format!(".{entry_name}.tmp"));
    if let Err(err) = fs::write(&tmp, payload) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(rename_err) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(rename_err);
    }
    Ok(())
}

/// Resolves the persistent executable path registered for OS launch-at-startup: the running
/// executable, or the outer `$APPIMAGE` file on Linux; macOS App Translocation paths are rejected.
pub fn resolve_autostart_executable_path(
    os: OsKind,
    current_exe: &Path,
    appimage_env: Option<&str>,
    file_exists: impl Fn(&Path) -> bool,
) -> Result<PathBuf, PlatformError> {
    match os {
        OsKind::Linux => {
            if let Some(raw_appimage) = appimage_env.map(str::trim).filter(|s| !s.is_empty()) {
                let candidate = PathBuf::from(raw_appimage);
                if file_exists(&candidate) {
                    return Ok(candidate);
                }
            }
            if current_exe.file_name().and_then(|n| n.to_str()) == Some("clipboardx-daemon") {
                let primary = current_exe.with_file_name("clipboardx");
                if file_exists(&primary) {
                    return Ok(primary);
                }
            }
            Ok(current_exe.to_path_buf())
        }
        OsKind::MacOs => {
            let exe_text = current_exe.to_string_lossy();
            if exe_text.contains("/AppTranslocation/") {
                return Err(PlatformError::unsupported(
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
        PlatformError::unsupported("autostart executable path is not valid UTF-8".to_owned())
    })?;
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err(PlatformError::unsupported(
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
        PlatformError::unsupported(format!("resolve executable path failed: {err}"))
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
        .map_err(|err| PlatformError::unsupported(format!("build auto-launch failed: {err}")))?;

    if enabled {
        launcher.enable().map_err(|err| {
            PlatformError::unsupported(format!("enable launch at startup failed: {err}"))
        })?;
    } else if launcher.is_enabled().unwrap_or(false) {
        launcher.disable().map_err(|err| {
            PlatformError::unsupported(format!("disable launch at startup failed: {err}"))
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
