#![forbid(unsafe_code)]

//! Pure-safe cross-platform assembly facade uniting the 8 orthogonal capability contracts
//! (`window-frame`, `window-focus`, `display`, `clipboard`, `input`, `drag`, `desktop`, `system`)
//! with conditional target OS platform crate wiring, verified two-stage auto-paste orchestration,
//! and account vault autofill execution.

use cbx_domain::{NativeDragBadgeVisual, NativeDragData, NativeDragOutcome};
use std::path::Path;
use std::sync::{Arc, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

/// Returns the process-lifetime shared [`PlatformBundle`] singleton so host runtime services and
/// UI platform bridges share a single [`SelfWriteSuppressor`] and [`QuirkEngine`] instance.
pub fn global_platform_bundle() -> &'static Arc<PlatformBundle> {
    static BUNDLE: OnceLock<Arc<PlatformBundle>> = OnceLock::new();
    BUNDLE.get_or_init(|| Arc::new(PlatformBundle::detect()))
}

use cbx_domain::{
    AppPasteFormatMode, AppPasteRule, AutofillAction, CapabilitySet, ClipboardEventHandler,
    ClipboardPayload, ClipboardWatchMode, ClipboardWriteBatch, ClipboardXError,
    DesktopCompanionBridgeStatus, ForegroundWindowToken, OsKind, PlatformCapabilities,
    PlatformError, ScreenPixelGrid, SimulatedKey, VaultEntry, VaultSecretDetail,
};
pub use cbx_platform_shared::*;

#[cfg(target_os = "linux")]
pub use cbx_platform_linux::configure_process_allocator;
#[cfg(target_os = "macos")]
pub use cbx_platform_macos::configure_process_allocator;
#[cfg(target_os = "windows")]
pub use cbx_platform_win::configure_process_allocator;

const QUIRKS_OVERRIDE_FILE_NAME: &str = "quirks.override.toml";

const FOCUS_VERIFY_MAX_WAIT: Duration = Duration::from_millis(180);
const FOCUS_VERIFY_POLL_INTERVAL: Duration = Duration::from_millis(15);
const FOCUS_SETTLE_DELAY: Duration = Duration::from_millis(25);
const AUTOFILL_FOCUS_SETTLE_DELAY: Duration = Duration::from_millis(35);
const SECURE_INPUT_GRACE_WAIT: Duration = Duration::from_millis(60);
const SECURE_INPUT_POLL_INTERVAL: Duration = Duration::from_millis(10);
const MODIFIER_RELEASE_MAX_WAIT: Duration = Duration::from_millis(220);
const MODIFIER_RELEASE_POLL_INTERVAL: Duration = Duration::from_millis(8);

/// Timing parameters governing focus verification, Secure Event Input grace polling,
/// and physical modifier key release waiting prior to synthetic paste emission.
#[derive(Debug, Clone, Copy)]
pub struct PasteTiming {
    pub focus_max_wait: Duration,
    pub focus_poll_interval: Duration,
    pub focus_settle_delay: Duration,
    pub secure_input_grace_wait: Duration,
    pub secure_input_poll_interval: Duration,
    pub modifier_max_wait: Duration,
    pub modifier_poll_interval: Duration,
}

impl PasteTiming {
    pub const DEFAULT: Self = Self {
        focus_max_wait: FOCUS_VERIFY_MAX_WAIT,
        focus_poll_interval: FOCUS_VERIFY_POLL_INTERVAL,
        focus_settle_delay: FOCUS_SETTLE_DELAY,
        secure_input_grace_wait: SECURE_INPUT_GRACE_WAIT,
        secure_input_poll_interval: SECURE_INPUT_POLL_INTERVAL,
        modifier_max_wait: MODIFIER_RELEASE_MAX_WAIT,
        modifier_poll_interval: MODIFIER_RELEASE_POLL_INTERVAL,
    };

    /// Check modifiers immediately for queue taps instead of waiting on the UI thread.
    pub const RAPID_CHORD: Self = Self {
        focus_max_wait: FOCUS_VERIFY_MAX_WAIT,
        focus_poll_interval: FOCUS_VERIFY_POLL_INTERVAL,
        focus_settle_delay: Duration::from_millis(10),
        secure_input_grace_wait: SECURE_INPUT_GRACE_WAIT,
        secure_input_poll_interval: SECURE_INPUT_POLL_INTERVAL,
        modifier_max_wait: Duration::ZERO,
        modifier_poll_interval: Duration::ZERO,
    };
}

fn wait_until_modifiers_clear(
    mut modifiers_held: impl FnMut() -> bool,
    max_wait: Duration,
    poll_interval: Duration,
) -> bool {
    let deadline = Instant::now() + max_wait;
    if !modifiers_held() {
        return true;
    }
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        if !poll_interval.is_zero() {
            thread::sleep(poll_interval.min(remaining));
        }
        if !modifiers_held() && Instant::now() < deadline {
            return true;
        }
    }
}

fn wait_for_modifiers_release(
    modifiers_held: impl FnMut() -> bool,
    max_wait: Duration,
    poll_interval: Duration,
) -> Result<(), PlatformError> {
    if wait_until_modifiers_clear(modifiers_held, max_wait, poll_interval) {
        Ok(())
    } else {
        Err(modifier_conflict())
    }
}

const fn modifier_conflict() -> PlatformError {
    PlatformError::ModifiersHeld
}

fn wait_until_own_focus_released(
    focus: &dyn WindowFocusBackend,
    caps: &PlatformCapabilities,
    max_wait: Duration,
    poll_interval: Duration,
) -> Result<(), PlatformError> {
    if !caps.foreground_window_capture {
        return Ok(());
    }
    let deadline = Instant::now() + max_wait;
    while focus.is_own_process_foreground() {
        if Instant::now() >= deadline {
            return Err(PlatformError::window(
                "ClipboardX panel still holds foreground focus; aborting paste".to_owned(),
            ));
        }
        if !poll_interval.is_zero() {
            thread::sleep(poll_interval);
        }
    }
    Ok(())
}

fn merge_quirk_plans(primary: QuirkPlan, secondary: QuirkPlan) -> QuirkPlan {
    QuirkPlan {
        paste_shortcut: primary.paste_shortcut.or(secondary.paste_shortcut),
        extra_modifier_wait_ms: primary
            .extra_modifier_wait_ms
            .max(secondary.extra_modifier_wait_ms),
        focus_bounce_before_paste: primary.focus_bounce_before_paste
            || secondary.focus_bounce_before_paste,
        clipboard_read_backoff_ms: primary
            .clipboard_read_backoff_ms
            .max(secondary.clipboard_read_backoff_ms),
    }
}

fn wait_for_secure_input_clear(
    system: &dyn SystemBackend,
    max_wait: Duration,
    poll_interval: Duration,
) -> bool {
    if !system.is_secure_event_input_enabled() {
        return true;
    }
    let deadline = Instant::now() + max_wait;
    while Instant::now() < deadline {
        if !poll_interval.is_zero() {
            thread::sleep(poll_interval);
        }
        if !system.is_secure_event_input_enabled() {
            return true;
        }
    }
    false
}

fn auto_paste_unavailable_error(caps: &PlatformCapabilities) -> PlatformError {
    if caps.is_restricted_wayland() {
        PlatformError::unsupported("Wayland session blocks synthetic input".to_owned())
    } else if caps.requires_accessibility_permission() || !caps.accessibility_granted {
        PlatformError::AccessibilityPermissionDenied
    } else {
        PlatformError::unsupported("synthetic input unavailable in current session".to_owned())
    }
}

/// Explicit capability backend collection used to construct a custom [`PlatformBundle`].
pub struct PlatformBackends {
    pub window_frame: Arc<dyn WindowFrameBackend>,
    pub window_focus: Arc<dyn WindowFocusBackend>,
    pub display: Arc<dyn DisplayBackend>,
    pub clipboard: Arc<dyn ClipboardBackend>,
    pub input: Arc<dyn InputBackend>,
    pub drag: Arc<dyn DragBackend>,
    pub desktop: Arc<dyn DesktopBackend>,
    pub system: Arc<dyn SystemBackend>,
    pub suppressor: SelfWriteSuppressor,
}

/// Assembled cross-platform OS capability bundle consumed by the runtime and application layers.
#[derive(Clone)]
pub struct PlatformBundle {
    pub window_frame: Arc<dyn WindowFrameBackend>,
    pub window_focus: Arc<dyn WindowFocusBackend>,
    pub display: Arc<dyn DisplayBackend>,
    pub clipboard: Arc<dyn ClipboardBackend>,
    pub input: Arc<dyn InputBackend>,
    pub drag: Arc<dyn DragBackend>,
    pub desktop: Arc<dyn DesktopBackend>,
    pub system: Arc<dyn SystemBackend>,
    pub suppressor: SelfWriteSuppressor,
    quirks: Arc<RwLock<QuirkEngine>>,
}

impl PlatformBundle {
    /// Assembles a [`PlatformBundle`] from explicit capability backends and built-in quirk rules.
    pub fn from_backends(backends: PlatformBackends) -> Self {
        Self {
            window_frame: backends.window_frame,
            window_focus: backends.window_focus,
            display: backends.display,
            clipboard: backends.clipboard,
            input: backends.input,
            drag: backends.drag,
            desktop: backends.desktop,
            system: backends.system,
            suppressor: backends.suppressor,
            quirks: Arc::new(RwLock::new(QuirkEngine::builtin())),
        }
    }

    /// Detects the active desktop session and wires the corresponding target OS platform crate.
    pub fn detect() -> Self {
        Self::detect_with_suppressor(SelfWriteSuppressor::new())
    }

    /// Detects the active desktop session using an externally shared [`SelfWriteSuppressor`].
    pub fn detect_with_suppressor(suppressor: SelfWriteSuppressor) -> Self {
        let quirks = Arc::new(RwLock::new(QuirkEngine::builtin()));
        #[cfg(target_os = "windows")]
        {
            Self {
                window_frame: Arc::new(cbx_platform_win::WinWindowFrameBackend::new()),
                window_focus: Arc::new(cbx_platform_win::WinWindowFocusBackend::new()),
                display: Arc::new(cbx_platform_win::WinDisplayBackend::new()),
                clipboard: Arc::new(cbx_platform_win::WinClipboardBackend::new()),
                input: Arc::new(cbx_platform_win::WinInputBackend::new()),
                drag: Arc::new(cbx_platform_win::WinDragBackend::new()),
                desktop: Arc::new(cbx_platform_win::WinDesktopBackend::new()),
                system: Arc::new(cbx_platform_win::WinSystemBackend::new()),
                suppressor,
                quirks,
            }
        }
        #[cfg(target_os = "macos")]
        {
            Self {
                window_frame: Arc::new(cbx_platform_macos::MacosWindowFrameBackend::new()),
                window_focus: Arc::new(cbx_platform_macos::MacosWindowFocusBackend::new()),
                display: Arc::new(cbx_platform_macos::MacosDisplayBackend::new()),
                clipboard: Arc::new(cbx_platform_macos::MacosClipboardBackend::new()),
                input: Arc::new(cbx_platform_macos::MacosInputBackend::new()),
                drag: Arc::new(cbx_platform_macos::MacosDragBackend::new()),
                desktop: Arc::new(cbx_platform_macos::MacosDesktopBackend::new()),
                system: Arc::new(cbx_platform_macos::MacosSystemBackend::new()),
                suppressor,
                quirks,
            }
        }
        #[cfg(target_os = "linux")]
        {
            let display = Arc::new(cbx_platform_linux::LinuxDisplayBackend::new());
            let desktop = Arc::new(cbx_platform_linux::LinuxDesktopBackend::new());
            let system = Arc::new(cbx_platform_linux::LinuxSystemBackend::new());
            if should_use_linux_wayland_backends_from_process() {
                Self {
                    window_frame: Arc::new(
                        cbx_platform_linux::LinuxWaylandWindowFrameBackend::new(),
                    ),
                    window_focus: Arc::new(
                        cbx_platform_linux::LinuxWaylandWindowFocusBackend::new(),
                    ),
                    display,
                    clipboard: Arc::new(cbx_platform_linux::LinuxWaylandClipboardBackend::new()),
                    input: Arc::new(cbx_platform_linux::LinuxWaylandInputBackend::new()),
                    drag: Arc::new(cbx_platform_linux::LinuxWaylandDragBackend::new()),
                    desktop,
                    system,
                    suppressor,
                    quirks,
                }
            } else {
                Self {
                    window_frame: Arc::new(cbx_platform_linux::LinuxX11WindowFrameBackend::new()),
                    window_focus: Arc::new(cbx_platform_linux::LinuxX11WindowFocusBackend::new()),
                    display,
                    clipboard: Arc::new(cbx_platform_linux::LinuxX11ClipboardBackend::new()),
                    input: Arc::new(cbx_platform_linux::LinuxX11InputBackend::new()),
                    drag: Arc::new(cbx_platform_linux::LinuxX11DragBackend::new()),
                    desktop,
                    system,
                    suppressor,
                    quirks,
                }
            }
        }
    }

    /// Queries live platform capabilities from the active [`SystemBackend`] and [`ClipboardBackend`].
    pub fn capabilities(&self) -> PlatformCapabilities {
        let mut caps = self.system.detect_capabilities();
        caps.clipboard_watch_mode = self.clipboard.detect_watch_mode();
        if caps.session.is_wayland() {
            caps.confidential_marker_probe = caps.clipboard_watch_mode.is_available();
            if caps.clipboard_watch_mode == ClipboardWatchMode::WaylandGnomeShellBridge {
                // The companion bridge reports active-window metadata but cannot capture opaque
                // foreground tokens or restore/verify focus. Do not claim foreground_window_capture:
                // token-dependent paste paths would then skip silently or misreport capability.
                caps.companion_bridge_status = DesktopCompanionBridgeStatus::Active;
            }
        }
        caps
    }

    /// Reads the current sensitive input capability without prompting or using stale facts.
    pub fn probe_sensitive_input(&self, target: Option<ForegroundWindowToken>) -> CapabilitySet {
        self.input.probe_sensitive_input(target)
    }

    /// Subscribes to desktop changes that can invalidate displayed capability information.
    pub fn watch_capability_changes(
        &self,
        on_change: DesktopCapabilityChangeSink,
    ) -> Result<Option<DesktopCapabilitySubscription>, PlatformError> {
        self.desktop.watch_capability_changes(on_change)
    }

    /// Creates an RAII guard around an atomic main-window transition.
    pub fn enter_atomic_window_transition(
        &self,
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_vis_w: i32,
        phys_vis_h: i32,
        flush_before_capture: bool,
    ) -> AtomicWindowTransitionGuard {
        AtomicWindowTransitionGuard::enter(
            Arc::clone(&self.window_frame),
            phys_vis_x,
            phys_vis_y,
            phys_vis_w,
            phys_vis_h,
            flush_before_capture,
        )
    }

    /// Starts the background OS clipboard watcher wired to live foreground window metadata.
    pub fn start_clipboard_watcher(
        &self,
        gate: CaptureGate,
        on_event: ClipboardEventHandler,
    ) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError> {
        let os = self.system.detect_capabilities().os_kind();
        let quirks = Arc::clone(&self.quirks);
        gate.set_read_backoff_resolver(Arc::new(move |app_name, app_id| {
            let eval_one = |candidate: &str| match quirks.read() {
                Ok(guard) => guard.evaluate(os, candidate).clipboard_read_backoff_ms,
                Err(poisoned) => {
                    poisoned
                        .into_inner()
                        .evaluate(os, candidate)
                        .clipboard_read_backoff_ms
                }
            };
            let by_name = app_name.map_or(0, eval_one);
            let by_id = app_id.map_or(0, eval_one);
            by_name.max(by_id)
        }));
        let focus = Arc::clone(&self.window_focus);
        let probe: ForegroundWindowProbe = Arc::new(move || focus.query_active_window_info());
        self.clipboard
            .start_watcher(gate, self.suppressor.clone(), probe, on_event)
    }

    /// Synchronizes the post-pause clipboard sequence and polling baseline without capturing.
    pub fn sync_resume_baseline(&self, gate: &CaptureGate) {
        gate.sync_resume_baseline(&self.suppressor, self.clipboard.sequence_number());
    }

    /// Resumes clipboard capture and synchronizes the live OS clipboard sequence baseline.
    pub fn resume_capture(&self, gate: &CaptureGate) {
        gate.resume_and_sync(&self.suppressor, self.clipboard.sequence_number());
    }

    /// Reads a point-in-time snapshot of the current OS clipboard contents.
    pub fn read_clipboard_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError> {
        self.clipboard.read_snapshot()
    }

    /// Reads a point-in-time multi-format snapshot (canonical payload + safe native raw formats).
    pub fn read_clipboard_batch_snapshot(
        &self,
    ) -> Result<Option<ClipboardWriteBatch>, PlatformError> {
        self.clipboard.read_batch_snapshot()
    }

    /// Writes `payload` to the OS clipboard under self-write suppression.
    pub fn write_clipboard(&self, payload: &ClipboardPayload) -> Result<(), PlatformError> {
        self.clipboard.write_payload(payload, &self.suppressor)
    }

    /// Atomically writes a multi-format batch (canonical payload + same-OS native raw formats)
    /// under self-write suppression.
    pub fn write_clipboard_batch(&self, batch: &ClipboardWriteBatch) -> Result<(), PlatformError> {
        self.clipboard.write_batch(batch, &self.suppressor)
    }

    /// Atomically writes sensitive credential text (vault passwords, TOTP codes, autofill secrets)
    /// to the OS clipboard with platform-standard confidential/history-exclusion markers and
    /// internal self-write loop suppression.
    pub fn write_confidential_text(
        &self,
        secret: &str,
        expected: Option<u64>,
    ) -> Result<ClipboardWriteReceipt, PlatformError> {
        self.clipboard
            .write_owned_confidential_text(secret, expected, &self.suppressor)
    }

    pub fn finish_confidential_write(
        &self,
        receipt: ClipboardWriteReceipt,
        restore: Option<&ClipboardWriteBatch>,
    ) -> Result<bool, PlatformError> {
        self.clipboard
            .finish_confidential_write(receipt, restore, &self.suppressor)
    }

    /// Clears the OS clipboard under self-write suppression.
    pub fn clear_clipboard(&self) -> Result<(), PlatformError> {
        self.clipboard.clear(&self.suppressor)
    }

    fn send_ordinary_paste(
        &self,
        shortcut: PasteShortcut,
        verified_target: Option<ForegroundWindowToken>,
        dispatch: &OrdinaryPasteDispatch<'_>,
    ) -> Result<(), PlatformError> {
        self.input.send_native_ordinary_paste(shortcut, &|send| {
            dispatch(&mut || {
                // The host may wait for ownership or recheck the queue before invoking us.
                if self.clipboard.has_confidential_marker() {
                    return Err(PlatformError::input_simulation(
                        "simulated paste cannot dispatch confidential clipboard contents; paste manually",
                    ));
                }
                if self.system.is_secure_event_input_enabled() {
                    return Err(PlatformError::SecureInputBlocked);
                }
                if !self.input.is_accessibility_trusted() {
                    return Err(PlatformError::AccessibilityPermissionDenied);
                }
                if !self.input.supports_modifier_aware_paste()
                    && self.input.are_any_modifiers_held()
                {
                    return Err(modifier_conflict());
                }
                if let Some(target) = verified_target {
                    if self.window_focus.is_foreground_target_elevated(target) {
                        return Err(PlatformError::ElevatedTargetBlocked);
                    }
                    if !self.window_focus.is_foreground_window(target) {
                        return Err(PlatformError::window("target foreground window changed before paste"));
                    }
                }
                send()
            })
        })
    }

    /// Resolves the foreground application display name or identifier for terminal paste routing.
    pub fn foreground_app_name(&self) -> Option<String> {
        let info = self.window_focus.query_active_window_info();
        info.app_name.or(info.app_id)
    }

    /// Reloads `<data_dir>/quirks.override.toml` in Fail-Closed mode into the active [`QuirkEngine`].
    pub fn reload_quirks_from_dir(&self, data_dir: &Path) {
        self.sync_user_app_paste_rules(data_dir, &[]);
    }

    /// Rebuilds the live [`QuirkEngine`] from built-in profiles, optional `<data_dir>/quirks.override.toml`,
    /// and the user's configured [`AppPasteRule`] list (highest precedence).
    pub fn sync_user_app_paste_rules(&self, data_dir: &Path, user_rules: &[AppPasteRule]) {
        let override_path = data_dir.join(QUIRKS_OVERRIDE_FILE_NAME);
        let refreshed = QuirkEngine::builtin()
            .with_override_file(&override_path)
            .with_user_app_paste_rules(user_rules);
        match self.quirks.write() {
            Ok(mut guard) => *guard = refreshed,
            Err(mut poisoned) => **poisoned.get_mut() = refreshed,
        }
    }

    /// Resolves the highest-priority enabled user [`AppPasteFormatMode`] for the current foreground app
    /// (or a fallback `last_app_name` captured before opening the panel).
    ///
    /// When ClipboardX itself (or its companion UI worker) owns the foreground — e.g. while the
    /// panel is active during an Enter paste — the live foreground query reports ClipboardX, not
    /// the external target application. In that case the pre-panel `fallback_app_name` is
    /// authoritative so per-app rules still match the real target.
    pub fn resolve_foreground_app_paste_format(
        &self,
        user_rules: &[AppPasteRule],
        fallback_app_name: Option<&str>,
    ) -> AppPasteFormatMode {
        if user_rules.is_empty() {
            return AppPasteFormatMode::FollowDefault;
        }
        if self.window_focus.is_own_process_foreground() {
            return cbx_platform_shared::resolve_user_app_paste_format(
                user_rules,
                fallback_app_name,
                None,
            );
        }
        let info = self.window_focus.query_active_window_info();
        let name = info.app_name.as_deref().or(fallback_app_name);
        cbx_platform_shared::resolve_user_app_paste_format(user_rules, name, info.app_id.as_deref())
    }

    /// Returns `true` when the active OS supports native Explorer `Win+V` registry takeover.
    pub fn supports_native_win_v_takeover(&self) -> bool {
        self.desktop.supports_native_win_v_takeover()
    }

    /// Queries whether Windows Explorer `DisabledHotkeys` currently releases `Win+V`.
    pub fn is_native_win_v_takeover_enabled(&self) -> bool {
        self.desktop.is_native_win_v_takeover_enabled()
    }

    /// Toggles `'V'` inside Windows Explorer `DisabledHotkeys` registry configuration.
    pub fn set_native_win_v_takeover(&self, enabled: bool) -> Result<(), PlatformError> {
        self.desktop.set_native_win_v_takeover(enabled)
    }

    /// Alias of [`Self::reload_quirks_from_dir`] loading `<data_dir>/quirks.override.toml`.
    pub fn load_quirk_overrides_from_dir(&self, data_dir: &Path) {
        self.reload_quirks_from_dir(data_dir);
    }

    fn evaluate_quirks_with_os(&self, os: OsKind, app_name: &str) -> QuirkPlan {
        match self.quirks.read() {
            Ok(guard) => guard.evaluate(os, app_name),
            Err(poisoned) => poisoned.into_inner().evaluate(os, app_name),
        }
    }

    /// Evaluates external-application compatibility rules for `app_name` on the active OS.
    pub fn evaluate_quirks_for_app(&self, app_name: &str) -> QuirkPlan {
        let os = self.system.detect_capabilities().os_kind();
        self.evaluate_quirks_with_os(os, app_name)
    }

    fn evaluate_quirks_for_foreground(&self, os: OsKind) -> QuirkPlan {
        let info = self.window_focus.query_active_window_info();
        let by_name = info
            .app_name
            .as_deref()
            .map(|name| self.evaluate_quirks_with_os(os, name))
            .unwrap_or_default();
        let by_id = info
            .app_id
            .as_deref()
            .map(|id| self.evaluate_quirks_with_os(os, id))
            .unwrap_or_default();
        merge_quirk_plans(by_name, by_id)
    }

    /// Returns the configured clipboard-read backoff duration for the current foreground app
    /// (preventing deferred-rendering stalls in Office, WPS, and large design suites).
    pub fn clipboard_read_backoff_for_foreground(&self) -> Duration {
        let os = self.system.detect_capabilities().os_kind();
        let plan = self.evaluate_quirks_for_foreground(os);
        Duration::from_millis(plan.clipboard_read_backoff_ms)
    }

    /// Initiates cross-application OS-native drag-out with an optional `28×28` rounded cursor badge.
    pub fn start_native_drag_with_badge(
        &self,
        data: &NativeDragData,
        badge: Option<&NativeDragBadgeVisual>,
    ) -> NativeDragOutcome {
        self.drag.start_native_drag_with_badge(data, badge)
    }

    /// Registers a synchronous persistence flush hook invoked on OS logoff/shutdown/termination.
    pub fn register_shutdown_flush(&self, hook: ShutdownFlushHook) -> ShutdownHookGuard {
        self.desktop.register_shutdown_flush(hook)
    }

    /// Queries whether the OS startup manager currently permits the registered autostart entry.
    pub fn is_launch_at_startup_approved(&self) -> Option<bool> {
        self.desktop.is_launch_at_startup_approved()
    }

    /// Returns `true` when the desktop session exposes an active system tray / StatusNotifier bus.
    pub fn has_tray_session_bus(&self) -> bool {
        self.desktop.has_tray_session_bus()
    }

    /// Returns `true` when the active desktop session supports reading screen pixels for the
    /// screen color picker magnifier.
    pub fn supports_screen_color_picker(&self) -> bool {
        self.display.supports_screen_color_picker()
    }

    /// Samples a `(2 * radius + 1) x (2 * radius + 1)` square pixel grid centered at
    /// `(center_x, center_y)` in global physical virtual-desktop coordinates.
    pub fn sample_screen_pixel_grid(
        &self,
        center_x: i32,
        center_y: i32,
        radius: u32,
    ) -> Option<ScreenPixelGrid> {
        self.display
            .sample_screen_pixel_grid(center_x, center_y, radius)
    }

    /// Samples a square pixel grid centered at the current OS cursor position.
    pub fn sample_cursor_pixel_grid(&self, radius: u32) -> Option<ScreenPixelGrid> {
        self.display.sample_cursor_pixel_grid(radius)
    }

    /// Simulates a paste chord with Secure Event Input, Accessibility, and modifier-release guards.
    pub fn simulate_paste_with_shortcut(
        &self,
        shortcut: PasteShortcut,
    ) -> Result<(), PlatformError> {
        self.simulate_paste_with_shortcut_guarded(shortcut, &|send| send())
    }

    /// Simulates ordinary paste only while the caller's clipboard write remains current.
    pub fn simulate_paste_with_shortcut_guarded(
        &self,
        shortcut: PasteShortcut,
        dispatch: &OrdinaryPasteDispatch<'_>,
    ) -> Result<(), PlatformError> {
        self.simulate_paste_with_plan(
            QuirkPlan {
                paste_shortcut: Some(shortcut),
                ..QuirkPlan::default()
            },
            None,
            &|| Ok(()),
            dispatch,
        )
    }

    fn simulate_paste_with_plan(
        &self,
        plan: QuirkPlan,
        target: Option<ForegroundWindowToken>,
        authorize: &dyn Fn() -> Result<(), PlatformError>,
        dispatch: &OrdinaryPasteDispatch<'_>,
    ) -> Result<(), PlatformError> {
        let caps = self.capabilities();
        if !caps.accessibility_granted {
            return Err(PlatformError::AccessibilityPermissionDenied);
        }
        if !caps.auto_paste {
            return Err(auto_paste_unavailable_error(&caps));
        }
        if !wait_for_secure_input_clear(
            self.system.as_ref(),
            SECURE_INPUT_GRACE_WAIT,
            SECURE_INPUT_POLL_INTERVAL,
        ) {
            return Err(PlatformError::SecureInputBlocked);
        }

        let shortcut = plan.paste_shortcut.unwrap_or(PasteShortcut::PrimaryV);
        if target.is_none() && self.input.supports_modifier_aware_paste() {
            // Modifier-aware backends (Windows / Linux X11) handle held chord modifiers
            // atomically; wait briefly only for conflicting modifiers and proceed either way.
            let _cleared = wait_until_modifiers_clear(
                || self.input.has_conflicting_modifiers_held(shortcut),
                MODIFIER_RELEASE_MAX_WAIT,
                MODIFIER_RELEASE_POLL_INTERVAL,
            );
        } else {
            wait_for_modifiers_release(
                || self.input.are_any_modifiers_held(),
                MODIFIER_RELEASE_MAX_WAIT,
                MODIFIER_RELEASE_POLL_INTERVAL,
            )?;
        }

        if plan.extra_modifier_wait_ms > 0 {
            let extra_wait =
                Duration::from_millis(plan.extra_modifier_wait_ms).min(MODIFIER_RELEASE_MAX_WAIT);
            if !extra_wait.is_zero() {
                thread::sleep(extra_wait);
            }
        }

        if caps.foreground_window_capture && self.window_focus.is_own_process_foreground() {
            return Err(PlatformError::window(
                "ClipboardX panel regained foreground focus; aborting paste".to_owned(),
            ));
        }
        // Re-verify the intended autofill target after the modifier-release wait and before
        // injecting any keystroke; a focus change during the wait must abort, not misdirect.
        if let Some(target) = target {
            require_vault_autofill_plan(
                self.probe_sensitive_input(Some(target)),
                Some(target),
                false,
            )?;
            self.verify_target_immediately_before_injection(&caps, target)?;
        }

        if self.system.is_secure_event_input_enabled() {
            return Err(PlatformError::SecureInputBlocked);
        }

        if target.is_none() {
            return self.send_ordinary_paste(shortcut, None, dispatch);
        }
        authorize()?;
        if self.input.are_any_modifiers_held() {
            return Err(modifier_conflict());
        }
        match self.input.send_native_paste_with_shortcut(shortcut) {
            Some(res) => res,
            None => Err(PlatformError::unsupported(
                "native OS paste backend unavailable".to_owned(),
            )),
        }
    }

    /// Restores focus to `target`, verifies activation and UAC/Secure-Input safety, and pastes.
    pub fn restore_and_paste(&self, target: ForegroundWindowToken) -> Result<(), PlatformError> {
        self.restore_and_paste_with_timing(target, PasteTiming::DEFAULT, || {
            self.input.are_any_modifiers_held()
        })
    }

    /// Verifies an already-restored target window and dispatches the appropriate paste shortcut.
    pub fn verify_and_paste(&self, target: ForegroundWindowToken) -> Result<(), PlatformError> {
        self.verify_and_paste_guarded(target, &|send| send())
    }

    /// Verifies the given target and gates native delivery at the emission boundary.
    pub fn verify_and_paste_guarded(
        &self,
        target: ForegroundWindowToken,
        dispatch: &OrdinaryPasteDispatch<'_>,
    ) -> Result<(), PlatformError> {
        self.verify_and_paste_with_timing_guarded(
            target,
            PasteTiming::DEFAULT,
            || self.input.are_any_modifiers_held(),
            dispatch,
        )
    }

    /// Queue taps never block the UI waiting for a held chord. The caller retains
    /// the queue slot when the user has not released the modifiers yet.
    pub fn verify_and_paste_rapid(
        &self,
        target: ForegroundWindowToken,
        dispatch: &OrdinaryPasteDispatch<'_>,
    ) -> Result<(), PlatformError> {
        self.verify_and_paste_with_timing_guarded(
            target,
            PasteTiming::RAPID_CHORD,
            || self.input.are_any_modifiers_held(),
            dispatch,
        )
    }

    pub fn restore_and_paste_with_timing(
        &self,
        target: ForegroundWindowToken,
        timing: PasteTiming,
        modifiers_held: impl FnMut() -> bool,
    ) -> Result<(), PlatformError> {
        let caps = self.capabilities();
        if !caps.accessibility_granted {
            tracing::warn!(
                target_token = target.0,
                "OS Accessibility permission denied; aborting simulated paste"
            );
            return Err(PlatformError::AccessibilityPermissionDenied);
        }
        if !caps.auto_paste {
            return Err(auto_paste_unavailable_error(&caps));
        }

        self.window_focus.restore_foreground_window(target)?;
        self.verify_and_paste_with_timing(target, timing, modifiers_held)
    }

    pub fn verify_and_paste_with_timing(
        &self,
        target: ForegroundWindowToken,
        timing: PasteTiming,
        modifiers_held: impl FnMut() -> bool,
    ) -> Result<(), PlatformError> {
        self.verify_and_paste_with_timing_guarded(target, timing, modifiers_held, &|send| send())
    }

    fn verify_and_paste_with_timing_guarded(
        &self,
        target: ForegroundWindowToken,
        timing: PasteTiming,
        mut modifiers_held: impl FnMut() -> bool,
        dispatch: &OrdinaryPasteDispatch<'_>,
    ) -> Result<(), PlatformError> {
        let caps = self.capabilities();
        if !caps.accessibility_granted {
            tracing::warn!(
                target_token = target.0,
                "OS Accessibility permission denied; aborting simulated paste"
            );
            return Err(PlatformError::AccessibilityPermissionDenied);
        }
        if !caps.auto_paste {
            return Err(auto_paste_unavailable_error(&caps));
        }

        wait_until_own_focus_released(
            self.window_focus.as_ref(),
            &caps,
            timing.focus_max_wait,
            timing.focus_poll_interval,
        )?;

        verify_foreground_active(
            self.window_focus.as_ref(),
            &caps,
            target,
            FocusVerifyTiming {
                max_wait: timing.focus_max_wait,
                poll_interval: timing.focus_poll_interval,
                settle_delay: timing.focus_settle_delay,
            },
        )?;

        let plan = self.evaluate_quirks_for_foreground(caps.os_kind());
        if plan.focus_bounce_before_paste {
            self.window_focus.restore_foreground_window(target)?;
            if !timing.focus_settle_delay.is_zero() {
                thread::sleep(timing.focus_settle_delay);
            }
        }

        if !wait_for_secure_input_clear(
            self.system.as_ref(),
            timing.secure_input_grace_wait,
            timing.secure_input_poll_interval,
        ) {
            tracing::warn!(
                target_token = target.0,
                "OS Secure Event Input remained enabled after focus restore; aborting simulated paste"
            );
            return Err(PlatformError::SecureInputBlocked);
        }

        let shortcut = plan.paste_shortcut.unwrap_or(PasteShortcut::PrimaryV);
        let modifier_aware = self.input.supports_modifier_aware_paste();
        if modifier_aware {
            // Backends implementing modifier-aware paste chords reuse non-conflicting modifiers
            // (such as holding `Ctrl` while tapping `Ctrl+1..5`) with zero wait, and only wait
            // briefly for conflicting modifiers before letting the atomic chord planner handle them.
            let _cleared = wait_until_modifiers_clear(
                || modifiers_held() && self.input.has_conflicting_modifiers_held(shortcut),
                timing.modifier_max_wait,
                timing.modifier_poll_interval,
            );
        } else {
            wait_for_modifiers_release(
                &mut modifiers_held,
                timing.modifier_max_wait,
                timing.modifier_poll_interval,
            )?;
        }

        if plan.extra_modifier_wait_ms > 0 {
            let extra_wait =
                Duration::from_millis(plan.extra_modifier_wait_ms).min(timing.modifier_max_wait);
            if !extra_wait.is_zero() {
                thread::sleep(extra_wait);
            }
        }

        if self.system.is_secure_event_input_enabled() {
            tracing::warn!(
                target_token = target.0,
                "OS Secure Event Input became enabled before simulated paste; aborting paste"
            );
            return Err(PlatformError::SecureInputBlocked);
        }

        if !modifier_aware && modifiers_held() {
            return Err(modifier_conflict());
        }
        self.send_ordinary_paste(
            shortcut,
            caps.foreground_window_capture.then_some(target),
            dispatch,
        )
    }

    /// Executes vault credential autofill using zeroizing [`VaultSecretDetail`].
    pub fn autofill_secret(
        &self,
        foreground: Option<ForegroundWindowToken>,
        secret: &VaultSecretDetail,
        action: AutofillAction,
        restore_clipboard: bool,
    ) -> Result<(), ClipboardXError> {
        execute_secret_autofill(
            self,
            &self.suppressor,
            foreground,
            secret,
            action,
            restore_clipboard,
        )
    }

    pub fn autofill_secret_guarded(
        &self,
        foreground: Option<ForegroundWindowToken>,
        secret: &VaultSecretDetail,
        action: AutofillAction,
        restore_clipboard: bool,
        authorize: &dyn Fn() -> Result<(), PlatformError>,
        write: &ConfidentialWrite<'_>,
    ) -> Result<(), ClipboardXError> {
        execute_secret_autofill_guarded(
            self,
            foreground,
            secret,
            action,
            restore_clipboard,
            authorize,
            write,
        )
    }

    /// Executes vault credential autofill from a full [`VaultEntry`].
    pub fn autofill_entry(
        &self,
        foreground: Option<ForegroundWindowToken>,
        entry: &VaultEntry,
        action: AutofillAction,
        restore_clipboard: bool,
    ) -> Result<(), ClipboardXError> {
        execute_account_autofill(
            self,
            &self.suppressor,
            foreground,
            entry,
            action,
            restore_clipboard,
        )
    }
}

impl PlatformBundle {
    /// Re-verifies that `target` still holds foreground focus and is not elevated immediately
    /// before an autofill keystroke injection, using a zero-wait timing profile.
    fn verify_target_immediately_before_injection(
        &self,
        caps: &PlatformCapabilities,
        target: ForegroundWindowToken,
    ) -> Result<(), PlatformError> {
        if !caps.foreground_window_capture {
            return Err(PlatformError::window(
                "the current desktop session cannot verify the vault autofill target",
            ));
        }
        verify_foreground_active(
            self.window_focus.as_ref(),
            caps,
            target,
            FocusVerifyTiming {
                max_wait: Duration::ZERO,
                poll_interval: Duration::ZERO,
                settle_delay: Duration::ZERO,
            },
        )
    }
}

impl AutofillTargetDriver for PlatformBundle {
    fn probe_sensitive_input(&self, target: Option<ForegroundWindowToken>) -> CapabilitySet {
        self.probe_sensitive_input(target)
    }

    fn clipboard_sequence(&self) -> Option<u64> {
        self.clipboard.sequence_number()
    }

    fn read_clipboard_batch_snapshot(&self) -> Result<Option<ClipboardWriteBatch>, PlatformError> {
        self.read_clipboard_batch_snapshot()
    }

    fn write_confidential_text(
        &self,
        secret: &str,
        expected: Option<u64>,
    ) -> Result<ClipboardWriteReceipt, PlatformError> {
        self.write_confidential_text(secret, expected)
    }

    fn finish_confidential_write(
        &self,
        receipt: ClipboardWriteReceipt,
        restore: Option<&ClipboardWriteBatch>,
    ) -> Result<bool, PlatformError> {
        self.finish_confidential_write(receipt, restore)
    }

    fn restore_and_verify_autofill_target(
        &self,
        target: ForegroundWindowToken,
    ) -> Result<(), PlatformError> {
        let caps = self.capabilities();
        if !caps.foreground_window_capture {
            return Err(PlatformError::window(
                "the current desktop session cannot verify the vault autofill target",
            ));
        }
        self.window_focus.restore_foreground_window(target)?;
        wait_until_own_focus_released(
            self.window_focus.as_ref(),
            &caps,
            FOCUS_VERIFY_MAX_WAIT,
            FOCUS_VERIFY_POLL_INTERVAL,
        )?;
        verify_foreground_active(
            self.window_focus.as_ref(),
            &caps,
            target,
            FocusVerifyTiming {
                max_wait: FOCUS_VERIFY_MAX_WAIT,
                poll_interval: FOCUS_VERIFY_POLL_INTERVAL,
                settle_delay: AUTOFILL_FOCUS_SETTLE_DELAY,
            },
        )?;
        let plan = self.evaluate_quirks_for_foreground(caps.os_kind());
        if plan.focus_bounce_before_paste {
            self.window_focus.restore_foreground_window(target)?;
            thread::sleep(AUTOFILL_FOCUS_SETTLE_DELAY);
        }
        Ok(())
    }

    fn is_foreground_window(&self, target: ForegroundWindowToken) -> bool {
        self.window_focus.is_foreground_window(target)
    }

    fn simulate_paste_for_foreground(
        &self,
        target: Option<ForegroundWindowToken>,
    ) -> Result<(), PlatformError> {
        self.paste_authorized(target, &|| Ok(()))
    }

    fn paste_authorized(
        &self,
        target: Option<ForegroundWindowToken>,
        authorize: &dyn Fn() -> Result<(), PlatformError>,
    ) -> Result<(), PlatformError> {
        require_vault_autofill_plan(self.probe_sensitive_input(target), target, false)?;
        let caps = self.capabilities();
        let plan = self.evaluate_quirks_for_foreground(caps.os_kind());
        // Inside, after the modifier-release wait and immediately before injection, the bundle
        // re-verifies `target` (when provided) so focus changes during the wait cannot misdirect.
        self.simulate_paste_with_plan(plan, target, authorize, &|send| send())
    }

    fn simulate_key_tap(
        &self,
        key: SimulatedKey,
        target: Option<ForegroundWindowToken>,
    ) -> Result<(), PlatformError> {
        self.key_tap_authorized(key, target, &|| Ok(()))
    }

    fn key_tap_authorized(
        &self,
        key: SimulatedKey,
        target: Option<ForegroundWindowToken>,
        authorize: &dyn Fn() -> Result<(), PlatformError>,
    ) -> Result<(), PlatformError> {
        let target =
            require_vault_autofill_plan(self.probe_sensitive_input(target), target, false)?.target;
        let caps = self.capabilities();
        if !caps.accessibility_granted {
            return Err(PlatformError::AccessibilityPermissionDenied);
        }
        if !caps.auto_paste {
            return Err(auto_paste_unavailable_error(&caps));
        }
        if !wait_for_secure_input_clear(
            self.system.as_ref(),
            SECURE_INPUT_GRACE_WAIT,
            SECURE_INPUT_POLL_INTERVAL,
        ) {
            return Err(PlatformError::SecureInputBlocked);
        }
        wait_for_modifiers_release(
            || self.input.are_any_modifiers_held(),
            MODIFIER_RELEASE_MAX_WAIT,
            MODIFIER_RELEASE_POLL_INTERVAL,
        )?;
        if caps.foreground_window_capture && self.window_focus.is_own_process_foreground() {
            return Err(PlatformError::window(
                "ClipboardX panel regained foreground focus; aborting key tap".to_owned(),
            ));
        }
        require_vault_autofill_plan(
            self.probe_sensitive_input(Some(target)),
            Some(target),
            false,
        )?;
        self.verify_target_immediately_before_injection(&caps, target)?;
        if self.system.is_secure_event_input_enabled() {
            return Err(PlatformError::SecureInputBlocked);
        }
        authorize()?;
        if self.input.are_any_modifiers_held() {
            return Err(modifier_conflict());
        }
        match self.input.send_native_key_tap(key) {
            Some(res) => res,
            None => Err(PlatformError::unsupported(
                "native OS key-tap backend unavailable".to_owned(),
            )),
        }
    }
}

/// Reserves a quiescent installed Windows executable against concurrent launches.
pub fn lock_windows_install_image(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    #[cfg(target_os = "windows")]
    {
        cbx_platform_win::system::lock_install_image(path)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

/// Places a new Windows image or replaces an existing one with a same-volume backup.
pub fn replace_windows_install_image(
    target: &std::path::Path,
    staged: &std::path::Path,
    displaced: Option<&std::path::Path>,
) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        cbx_platform_win::system::replace_install_image(target, staged, displaced)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (target, staged, displaced);
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

/// Checks the original Windows install registration before adopting a legacy installation.
pub fn windows_registered_installation_matches(root: &std::path::Path) -> std::io::Result<bool> {
    #[cfg(target_os = "windows")]
    {
        cbx_platform_win::system::registered_installation_matches(root)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = root;
        Err(std::io::ErrorKind::Unsupported.into())
    }
}
