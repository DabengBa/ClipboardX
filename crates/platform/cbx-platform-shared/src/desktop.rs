//! Pure-safe platform contract for system tray controllers, OS launch-at-startup registration
//! (guarding against Linux AppImage FUSE mounts and macOS App Translocation), kernel-backed
//! single-instance file locks, and secondary-instance wakeup signals.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use auto_launch::AutoLaunchBuilder;
use cbx_model::{
    CUSTOM_SHADOW_MARGIN_LOGICAL, NativeTrayLabels, OsKind, PlatformError, SingleInstanceWakeup,
    TrayAction,
};

/// Embedded 64x64 color icon for desktop trays and the standby capsule.
pub const BRAND_TRAY_ICON_PNG: &[u8] = include_bytes!("../../../../assets/brand/tray_icon_64.png");
/// Embedded 44x44 alpha mask for system-tinted tray icons.
pub const BRAND_TRAY_TEMPLATE_PNG: &[u8] =
    include_bytes!("../../../../assets/brand/tray_icon_macos_template_44.png");
pub const TRAY_ICON_ID: &str = "clipboardx";
pub const TRAY_APP_TITLE: &str = "ClipboardX";

const WAKEUP_SIGNAL_FILE_NAME: &str = "wakeup.signal";

/// Visual and interaction configuration for a resident zero-GPU native standby mini-capsule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeCapsuleStyle {
    pub visible: bool,
    pub is_dark: bool,
    pub visual_x: i32,
    pub visual_y: i32,
    pub visual_w: i32,
    pub visual_h: i32,
    pub expand_on_hover: bool,
    pub hover_open_delay_ms: u64,
    pub queue_remaining: usize,
    pub paused: bool,
    pub ui_scale_percent: u16,
    pub hide_from_screen_capture: bool,
}

impl Default for NativeCapsuleStyle {
    fn default() -> Self {
        Self {
            visible: false,
            is_dark: false,
            visual_x: 0,
            visual_y: 0,
            visual_w: 38,
            visual_h: 58,
            expand_on_hover: true,
            hover_open_delay_ms: 140,
            queue_remaining: 0,
            paused: false,
            ui_scale_percent: 100,
            hide_from_screen_capture: false,
        }
    }
}

/// Interaction events emitted by a resident native standby mini-capsule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeCapsuleEvent {
    /// User clicked or hovered long enough to summon the full floating panel.
    ExpandRequested,
    /// User began dragging the floating capsule across the desktop.
    DragStarted,
    /// User moved or released the floating capsule at physical visual origin `(visual_x, visual_y)`.
    Dragged {
        visual_x: i32,
        visual_y: i32,
        finished: bool,
    },
}

/// Logical pointer travel threshold (points) separating a click-to-expand tap from a capsule drag.
pub const NATIVE_CAPSULE_DRAG_THRESHOLD_PT: f64 = 3.5;

/// Duration (milliseconds) of the capture-confirmation glow pulse when a new clip arrives.
pub const NATIVE_CAPSULE_PULSE_DURATION_MS: u64 = 650;

/// Resolved liquid optical glass colors and shadow metrics for native zero-GPU standby capsules.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NativeCapsulePalette {
    pub gradient_top_left: [f64; 4],
    pub gradient_bottom_right: [f64; 4],
    pub border_rgba: [f64; 4],
    pub shadow_rgba: [f64; 4],
    pub shadow_radius: f64,
    pub shadow_offset_y: f64,
}

const fn capsule_rgba(hex: u32, a: f64) -> [f64; 4] {
    [
        ((hex >> 16) & 0xFF) as f64 / 255.0,
        ((hex >> 8) & 0xFF) as f64 / 255.0,
        (hex & 0xFF) as f64 / 255.0,
        a,
    ]
}

/// Resolves liquid optical glass material tokens matching the GPUI mini-capsule across light/dark
/// themes and idle, hovered, dragging, and capture-pulse states.
pub const fn resolve_native_capsule_palette(
    is_dark: bool,
    hovered: bool,
    dragging: bool,
    pulsing: bool,
) -> NativeCapsulePalette {
    if is_dark {
        if dragging {
            NativeCapsulePalette {
                gradient_top_left: capsule_rgba(0x313B52, 0.72),
                gradient_bottom_right: capsule_rgba(0x171D2A, 0.60),
                border_rgba: capsule_rgba(0xFFFFFF, 0.26),
                shadow_rgba: capsule_rgba(0x000000, 0.44),
                shadow_radius: 10.0,
                shadow_offset_y: -4.0,
            }
        } else if hovered {
            NativeCapsulePalette {
                gradient_top_left: capsule_rgba(0x3B4863, 0.68),
                gradient_bottom_right: capsule_rgba(0x1B2333, 0.54),
                border_rgba: capsule_rgba(0xBFE0FF, 0.36),
                shadow_rgba: capsule_rgba(0x3B82F6, 0.32),
                shadow_radius: 11.0,
                shadow_offset_y: -3.0,
            }
        } else if pulsing {
            NativeCapsulePalette {
                gradient_top_left: capsule_rgba(0x253D5C, 0.64),
                gradient_bottom_right: capsule_rgba(0x142235, 0.52),
                border_rgba: capsule_rgba(0x38BDF8, 0.44),
                shadow_rgba: capsule_rgba(0x38BDF8, 0.36),
                shadow_radius: 11.0,
                shadow_offset_y: -2.0,
            }
        } else {
            NativeCapsulePalette {
                gradient_top_left: capsule_rgba(0x2C3548, 0.58),
                gradient_bottom_right: capsule_rgba(0x141822, 0.46),
                border_rgba: capsule_rgba(0xFFFFFF, 0.20),
                shadow_rgba: capsule_rgba(0x000000, 0.36),
                shadow_radius: 9.0,
                shadow_offset_y: -3.0,
            }
        }
    } else if dragging {
        NativeCapsulePalette {
            gradient_top_left: capsule_rgba(0xFFFFFF, 0.84),
            gradient_bottom_right: capsule_rgba(0xE6EEF9, 0.68),
            border_rgba: capsule_rgba(0xFFFFFF, 0.90),
            shadow_rgba: capsule_rgba(0x0F172A, 0.24),
            shadow_radius: 10.0,
            shadow_offset_y: -4.0,
        }
    } else if hovered {
        NativeCapsulePalette {
            gradient_top_left: capsule_rgba(0xFFFFFF, 0.84),
            gradient_bottom_right: capsule_rgba(0xDCEAFF, 0.62),
            border_rgba: capsule_rgba(0x93C5FD, 0.72),
            shadow_rgba: capsule_rgba(0x3B82F6, 0.26),
            shadow_radius: 11.0,
            shadow_offset_y: -3.0,
        }
    } else if pulsing {
        NativeCapsulePalette {
            gradient_top_left: capsule_rgba(0xF0F9FF, 0.82),
            gradient_bottom_right: capsule_rgba(0xDBEAFE, 0.60),
            border_rgba: capsule_rgba(0x38BDF8, 0.68),
            shadow_rgba: capsule_rgba(0x38BDF8, 0.30),
            shadow_radius: 11.0,
            shadow_offset_y: -2.0,
        }
    } else {
        NativeCapsulePalette {
            gradient_top_left: capsule_rgba(0xFFFFFF, 0.74),
            gradient_bottom_right: capsule_rgba(0xDCE8FA, 0.50),
            border_rgba: capsule_rgba(0xFFFFFF, 0.78),
            shadow_rgba: capsule_rgba(0x0F172A, 0.18),
            shadow_radius: 9.0,
            shadow_offset_y: -3.0,
        }
    }
}

/// Computes the transparent panel dimensions `(panel_w, panel_h)` and centered inner pill rect
/// `(inner_x, inner_y, inner_w, inner_h)` in logical points reserving `CUSTOM_SHADOW_MARGIN_LOGICAL`.
pub fn compute_native_capsule_layout_pts(
    visual_w_pts: f64,
    visual_h_pts: f64,
) -> (f64, f64, f64, f64, f64, f64) {
    let margin = f64::from(CUSTOM_SHADOW_MARGIN_LOGICAL);
    let inner_w = visual_w_pts.max(24.0);
    let inner_h = visual_h_pts.max(24.0);
    (
        inner_w + margin * 2.0,
        inner_h + margin * 2.0,
        margin,
        margin,
        inner_w,
        inner_h,
    )
}

/// Returns `true` when pointer displacement `(dx, dy)` in logical points exceeds the drag threshold.
pub fn is_native_capsule_drag_past_threshold(dx: f64, dy: f64) -> bool {
    dx.hypot(dy) > NATIVE_CAPSULE_DRAG_THRESHOLD_PT
}

/// Evaluates whether hover-to-expand should fire on a native standby mini-capsule.
pub const fn should_trigger_native_hover_expand(
    expand_on_hover: bool,
    hovered: bool,
    dragging: bool,
    hover_triggered_this_entry: bool,
    hover_elapsed_ms: u64,
    hover_delay_ms: u64,
) -> bool {
    expand_on_hover
        && hovered
        && !dragging
        && !hover_triggered_this_entry
        && hover_elapsed_ms >= hover_delay_ms
}

/// Handle controlling a resident zero-GPU native standby mini-capsule window (main-thread safe).
pub trait NativeCapsuleController {
    /// Synchronizes visibility, geometry, liquid-glass theme colors, queue badge, and hover policy.
    fn sync(&mut self, style: &NativeCapsuleStyle);

    /// Triggers a brief capture-confirmation pulse animation when a new clipboard item arrives.
    fn trigger_capture_pulse(&mut self);

    /// Polls the next pending user interaction event without blocking.
    fn poll_event(&mut self) -> Option<NativeCapsuleEvent>;
}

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

    /// Initializes any lightweight main-thread accessory application host required by resident
    /// thin-daemon tray icons, global hotkeys, or native standby capsules (zero GPU/Metal).
    fn prepare_resident_daemon_host(&self) {}

    /// Pumps native main-thread OS events inside a resident thin daemon for at most `timeout`.
    fn pump_resident_daemon_events(&self, _timeout: Duration) {}

    /// Wakes a blocked main-thread `pump_resident_daemon_events` call immediately from a worker thread.
    fn wake_resident_daemon_event_pump(&self) {}

    /// Creates a resident zero-GPU native standby mini-capsule when supported by the OS.
    fn create_native_capsule(
        &self,
    ) -> Result<Option<Box<dyn NativeCapsuleController>>, PlatformError> {
        Ok(None)
    }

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

fn parse_wakeup_payload(raw: &str) -> Option<SingleInstanceWakeup> {
    let normalized = raw.trim_start_matches('\u{FEFF}').trim();
    if normalized.is_empty() {
        return None;
    }
    if normalized.eq_ignore_ascii_case("toggle") {
        Some(SingleInstanceWakeup::Toggle)
    } else {
        Some(SingleInstanceWakeup::Wake)
    }
}

pub fn send_single_instance_wakeup(
    data_dir: &Path,
    signal: SingleInstanceWakeup,
) -> io::Result<()> {
    static WAKEUP_TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    fs::create_dir_all(data_dir)?;
    let payload = match signal {
        SingleInstanceWakeup::Wake => "wake",
        SingleInstanceWakeup::Toggle => "toggle",
    };
    let target = wakeup_signal_path(data_dir);
    let seq = WAKEUP_TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = data_dir.join(format!(
        ".{WAKEUP_SIGNAL_FILE_NAME}.{}.{seq}.tmp",
        std::process::id()
    ));
    if let Err(err) = fs::write(&tmp, payload) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    match fs::rename(&tmp, &target) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            // On Windows, replacing an existing file via `rename` may collide briefly with a
            // concurrent reader; remove target and retry atomically once before cleanup.
            let _ = fs::remove_file(&target);
            match fs::rename(&tmp, &target) {
                Ok(()) => Ok(()),
                Err(_) => {
                    let _ = fs::remove_file(&tmp);
                    Err(rename_err)
                }
            }
        }
    }
}

pub fn clear_stale_single_instance_wakeup(data_dir: &Path) {
    let _ = fs::remove_file(wakeup_signal_path(data_dir));
}

pub fn poll_single_instance_wakeup(data_dir: &Path) -> Option<SingleInstanceWakeup> {
    static CLAIM_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = wakeup_signal_path(data_dir);
    if !path.exists() {
        return None;
    }
    let seq = CLAIM_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let claim = data_dir.join(format!(
        ".{WAKEUP_SIGNAL_FILE_NAME}.claim.{}.{seq}",
        std::process::id()
    ));
    let raw = if fs::rename(&path, &claim).is_ok() {
        let bytes = fs::read(&claim).ok();
        let _ = fs::remove_file(&claim);
        bytes?
    } else {
        let bytes = fs::read(&path).ok()?;
        let _ = fs::remove_file(&path);
        bytes
    };
    let text = String::from_utf8_lossy(&raw);
    parse_wakeup_payload(&text)
}

/// Resolves the persistent executable path registered for OS launch-at-startup.
///
/// On Linux and macOS dual-binary installations, normalizes UI worker binaries (`clipboardx`,
/// `ClipboardX-ui`) back to their resident thin daemon entrypoints (`clipboardx-daemon`,
/// `ClipboardX`) whenever the daemon sibling exists on disk, while honoring `$APPIMAGE` mounts
/// and rejecting macOS App Translocation paths.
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
            if let Some(name) = current_exe.file_name().and_then(|n| n.to_str())
                && !name.ends_with("-daemon")
            {
                let daemon_sibling = current_exe.with_file_name(format!("{name}-daemon"));
                if file_exists(&daemon_sibling) {
                    return Ok(daemon_sibling);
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
            if let Some(name) = current_exe.file_name().and_then(|n| n.to_str())
                && let Some(daemon_name) = name.strip_suffix("-ui")
                && !daemon_name.is_empty()
            {
                let daemon_sibling = current_exe.with_file_name(daemon_name);
                if file_exists(&daemon_sibling) {
                    return Ok(daemon_sibling);
                }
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

    #[test]
    fn native_capsule_palette_distinguishes_themes_and_interaction_states() {
        let light_idle = resolve_native_capsule_palette(false, false, false, false);
        let light_hover = resolve_native_capsule_palette(false, true, false, false);
        let dark_idle = resolve_native_capsule_palette(true, false, false, false);
        let dark_pulse = resolve_native_capsule_palette(true, false, false, true);

        assert_ne!(light_idle.gradient_top_left, dark_idle.gradient_top_left);
        assert_ne!(light_idle.border_rgba, light_hover.border_rgba);
        assert_ne!(dark_idle.border_rgba, dark_pulse.border_rgba);
        assert!(light_idle.gradient_top_left[3] > 0.5 && light_idle.gradient_top_left[3] < 1.0);
        assert!(dark_idle.gradient_top_left[3] > 0.4 && dark_idle.gradient_top_left[3] < 0.8);
    }

    #[test]
    fn native_capsule_layout_reserves_exact_custom_shadow_margin() {
        let (pw, ph, ix, iy, iw, ih) = compute_native_capsule_layout_pts(38.0, 58.0);
        let margin = f64::from(CUSTOM_SHADOW_MARGIN_LOGICAL);
        assert!((ix - margin).abs() < f64::EPSILON);
        assert!((iy - margin).abs() < f64::EPSILON);
        assert!((iw - 38.0).abs() < f64::EPSILON);
        assert!((ih - 58.0).abs() < f64::EPSILON);
        assert!((pw - (38.0 + margin * 2.0)).abs() < f64::EPSILON);
        assert!((ph - (58.0 + margin * 2.0)).abs() < f64::EPSILON);
    }

    #[test]
    fn property_native_capsule_drag_threshold_and_hover_expand_gate_are_deterministic() {
        assert!(!is_native_capsule_drag_past_threshold(0.0, 0.0));
        assert!(!is_native_capsule_drag_past_threshold(2.0, 2.0));
        assert!(is_native_capsule_drag_past_threshold(4.0, 0.0));
        assert!(is_native_capsule_drag_past_threshold(3.0, 3.0));

        assert!(!should_trigger_native_hover_expand(
            false, true, false, false, 500, 140
        ));
        assert!(!should_trigger_native_hover_expand(
            true, true, true, false, 500, 140
        ));
        assert!(!should_trigger_native_hover_expand(
            true, true, false, true, 500, 140
        ));
        assert!(!should_trigger_native_hover_expand(
            true, true, false, false, 139, 140
        ));
        assert!(should_trigger_native_hover_expand(
            true, true, false, false, 140, 140
        ));
    }

    #[test]
    fn counterexample_autostart_normalizes_dual_binary_targets_on_linux_and_macos() {
        // Linux non-AppImage: UI binary normalizes to sibling `clipboardx-daemon`.
        let linux_ui = Path::new("/usr/bin/clipboardx");
        let linux_daemon = Path::new("/usr/bin/clipboardx-daemon");
        assert_eq!(
            resolve_autostart_executable_path(OsKind::Linux, linux_ui, None, |p| {
                p == linux_daemon
            })
            .ok(),
            Some(linux_daemon.to_path_buf())
        );

        // Linux AppImage takes priority over inner FUSE binaries.
        let appimage_outer = Path::new("/home/user/Apps/ClipboardX.AppImage");
        assert_eq!(
            resolve_autostart_executable_path(
                OsKind::Linux,
                Path::new("/tmp/.mount_xyz/usr/bin/clipboardx"),
                Some("/home/user/Apps/ClipboardX.AppImage"),
                |p| p == appimage_outer
            )
            .ok(),
            Some(appimage_outer.to_path_buf())
        );

        // macOS dual-binary bundle: `ClipboardX-ui` normalizes to bundle daemon `ClipboardX`.
        let mac_ui = Path::new("/Applications/ClipboardX.app/Contents/MacOS/ClipboardX-ui");
        let mac_daemon = Path::new("/Applications/ClipboardX.app/Contents/MacOS/ClipboardX");
        assert_eq!(
            resolve_autostart_executable_path(OsKind::MacOs, mac_ui, None, |p| p == mac_daemon)
                .ok(),
            Some(mac_daemon.to_path_buf())
        );

        // Single-binary fallback keeps current_exe unchanged when daemon sibling is absent.
        assert_eq!(
            resolve_autostart_executable_path(OsKind::Linux, linux_ui, None, |_| false).ok(),
            Some(linux_ui.to_path_buf())
        );
    }

    #[test]
    fn counterexample_empty_or_truncated_wakeup_file_never_misclassifies_as_wake() {
        assert_eq!(parse_wakeup_payload(""), None);
        assert_eq!(parse_wakeup_payload("   \r\n"), None);
        assert_eq!(parse_wakeup_payload("\u{FEFF}"), None);
        assert_eq!(
            parse_wakeup_payload("toggle"),
            Some(SingleInstanceWakeup::Toggle)
        );
        assert_eq!(
            parse_wakeup_payload("wake"),
            Some(SingleInstanceWakeup::Wake)
        );
    }
}
