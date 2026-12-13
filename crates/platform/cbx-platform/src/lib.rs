#![forbid(unsafe_code)]

//! Pure-safe cross-platform assembly facade uniting the 8 orthogonal capability contracts
//! (`window-frame`, `window-focus`, `display`, `clipboard`, `input`, `drag`, `desktop`, `system`)
//! with conditional target OS platform crate wiring, verified two-stage auto-paste orchestration,
//! and account vault autofill execution.

use std::path::Path;
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use cbx_model::{
    AppPasteFormatMode, AppPasteRule, ClipboardEventHandler, ClipboardPayload, ClipboardWriteBatch,
    ClipboardXError, ForegroundWindowToken, OsKind, PlatformCapabilities, PlatformError,
    ScreenPixelGrid, SimulatedKey, VaultEntry, VaultSecretDetail,
};
pub use cbx_platform_shared::*;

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
}

fn wait_for_modifiers_release(
    mut modifiers_held: impl FnMut() -> bool,
    max_wait: Duration,
    poll_interval: Duration,
) {
    let deadline = Instant::now() + max_wait;
    while modifiers_held() && Instant::now() < deadline {
        if !poll_interval.is_zero() {
            thread::sleep(poll_interval);
        }
    }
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
            return Err(PlatformError::Window(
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
        PlatformError::Unsupported("Wayland session blocks synthetic input".to_owned())
    } else if caps.requires_accessibility_permission() || !caps.accessibility_granted {
        PlatformError::AccessibilityPermissionDenied
    } else {
        PlatformError::Unsupported("synthetic input unavailable in current session".to_owned())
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
        }
        caps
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
    pub fn write_confidential_text(&self, secret: &str) -> Result<(), PlatformError> {
        let batch = ClipboardWriteBatch::confidential_text(secret);
        self.clipboard.write_batch(&batch, &self.suppressor)
    }

    /// Clears the OS clipboard under self-write suppression.
    pub fn clear_clipboard(&self) -> Result<(), PlatformError> {
        self.clipboard.clear(&self.suppressor)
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
    pub fn resolve_foreground_app_paste_format(
        &self,
        user_rules: &[AppPasteRule],
        fallback_app_name: Option<&str>,
    ) -> AppPasteFormatMode {
        if user_rules.is_empty() {
            return AppPasteFormatMode::FollowDefault;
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
        self.simulate_paste_with_plan(QuirkPlan {
            paste_shortcut: Some(shortcut),
            ..QuirkPlan::default()
        })
    }

    fn simulate_paste_with_plan(&self, plan: QuirkPlan) -> Result<(), PlatformError> {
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
        );

        if plan.extra_modifier_wait_ms > 0 {
            let extra_wait =
                Duration::from_millis(plan.extra_modifier_wait_ms).min(MODIFIER_RELEASE_MAX_WAIT);
            if !extra_wait.is_zero() {
                thread::sleep(extra_wait);
            }
        }

        if self.system.is_secure_event_input_enabled() {
            return Err(PlatformError::SecureInputBlocked);
        }

        let shortcut = plan.paste_shortcut.unwrap_or(PasteShortcut::PrimaryV);
        match self.input.send_native_paste_with_shortcut(shortcut) {
            Some(res) => res,
            None => Err(PlatformError::Unsupported(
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
        self.verify_and_paste_with_timing(target, PasteTiming::DEFAULT, || {
            self.input.are_any_modifiers_held()
        })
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

        wait_for_modifiers_release(
            modifiers_held,
            timing.modifier_max_wait,
            timing.modifier_poll_interval,
        );

        if plan.extra_modifier_wait_ms > 0 {
            let extra_wait =
                Duration::from_millis(plan.extra_modifier_wait_ms).min(timing.modifier_max_wait);
            if !extra_wait.is_zero() {
                thread::sleep(extra_wait);
            }
        }

        if caps.foreground_window_capture && !self.window_focus.is_foreground_window(target) {
            tracing::warn!(
                target_token = target.0,
                "foreground window changed while waiting for modifiers to release; aborting paste"
            );
            return Err(PlatformError::Window(
                "target foreground window changed before paste".to_owned(),
            ));
        }

        if self.system.is_secure_event_input_enabled() {
            tracing::warn!(
                target_token = target.0,
                "OS Secure Event Input became enabled before simulated paste; aborting paste"
            );
            return Err(PlatformError::SecureInputBlocked);
        }

        let shortcut = plan.paste_shortcut.unwrap_or(PasteShortcut::PrimaryV);
        match self.input.send_native_paste_with_shortcut(shortcut) {
            Some(res) => res,
            None => Err(PlatformError::Unsupported(
                "native OS paste backend unavailable".to_owned(),
            )),
        }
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

impl AutofillTargetDriver for PlatformBundle {
    fn capabilities(&self) -> PlatformCapabilities {
        self.capabilities()
    }

    fn read_clipboard_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError> {
        self.read_clipboard_snapshot()
    }

    fn write_clipboard(&self, payload: &ClipboardPayload) -> Result<(), PlatformError> {
        self.write_clipboard(payload)
    }

    fn write_confidential_text(&self, secret: &str) -> Result<(), PlatformError> {
        self.write_confidential_text(secret)
    }

    fn clear_clipboard(&self) -> Result<(), PlatformError> {
        self.clear_clipboard()
    }

    fn restore_and_verify_autofill_target(
        &self,
        target: ForegroundWindowToken,
    ) -> Result<(), PlatformError> {
        let caps = self.capabilities();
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
        )
    }

    fn is_foreground_window(&self, target: ForegroundWindowToken) -> bool {
        self.window_focus.is_foreground_window(target)
    }

    fn simulate_paste_for_foreground(&self) -> Result<(), PlatformError> {
        let caps = self.capabilities();
        let plan = self.evaluate_quirks_for_foreground(caps.os_kind());
        self.simulate_paste_with_plan(plan)
    }

    fn simulate_key_tap(&self, key: SimulatedKey) -> Result<(), PlatformError> {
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
        );
        if self.system.is_secure_event_input_enabled() {
            return Err(PlatformError::SecureInputBlocked);
        }
        match self.input.send_native_key_tap(key) {
            Some(res) => res,
            None => Err(PlatformError::Unsupported(
                "native OS key-tap backend unavailable".to_owned(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use cbx_model::{
        ActiveWindowInfo, ClipboardWatchMode, DEFAULT_COLOR_PICKER_GRID_RADIUS, HotkeyEventKind,
        HoverPopupPlacement, NativeTrayLabels, RgbColor, ScreenPoint, ScreenRect, WindowResizeEdge,
    };

    use super::*;

    struct SharedMockState {
        caps: PlatformCapabilities,
        foreground_checks: Mutex<VecDeque<bool>>,
        own_focus_checks: Mutex<VecDeque<bool>>,
        target_elevated: bool,
        secure_input_enabled: bool,
        secure_input_checks: Mutex<VecDeque<bool>>,
        foreground_app: Option<String>,
        startup_approved: Option<bool>,
        tray_bus_available: bool,
        color_picker_supported: bool,
        cursor_pos: Option<ScreenPoint>,
        last_drag_badge_label: Mutex<Option<String>>,
        shutdown_hook_registrations: AtomicUsize,
        restore_calls: AtomicUsize,
        paste_calls: AtomicUsize,
        ctrl_shift_paste_calls: AtomicUsize,
        events: Mutex<Vec<&'static str>>,
    }

    impl SharedMockState {
        fn new(caps: PlatformCapabilities, checks: impl IntoIterator<Item = bool>) -> Arc<Self> {
            Arc::new(Self {
                caps,
                foreground_checks: Mutex::new(checks.into_iter().collect()),
                own_focus_checks: Mutex::new(VecDeque::new()),
                target_elevated: false,
                secure_input_enabled: false,
                secure_input_checks: Mutex::new(VecDeque::new()),
                foreground_app: None,
                startup_approved: Some(true),
                tray_bus_available: true,
                color_picker_supported: false,
                cursor_pos: None,
                last_drag_badge_label: Mutex::new(None),
                shutdown_hook_registrations: AtomicUsize::new(0),
                restore_calls: AtomicUsize::new(0),
                paste_calls: AtomicUsize::new(0),
                ctrl_shift_paste_calls: AtomicUsize::new(0),
                events: Mutex::new(Vec::new()),
            })
        }
    }

    struct MockAll(Arc<SharedMockState>);

    impl WindowFrameBackend for MockAll {
        fn remember_main_window(&self) {}
        fn reset_main_window(&self) {}
        fn set_main_window_topmost(&self, _: bool) {}
        fn set_main_window_capture_protection(&self, _: bool) -> bool {
            false
        }
        fn bring_main_window_to_front(&self, _: bool) {}
        fn configure_custom_shadow_window(&self, _: i32, _: i32) {}
        fn configure_pin_sticker_window(&self) {}
        fn begin_native_window_drag(&self) {}
        fn begin_native_window_resize(&self, _: WindowResizeEdge) {}
        fn main_window_visual_rect(&self) -> Option<ScreenRect> {
            None
        }
        fn move_main_window_visual_to(&self, _: i32, _: i32) -> bool {
            false
        }
        fn apply_main_window_visual_bounds(
            &self,
            _: i32,
            _: i32,
            _: i32,
            _: i32,
            _: Option<bool>,
        ) -> bool {
            false
        }
        fn predict_clamped_visual_origin(
            &self,
            _: i32,
            _: i32,
            _: Option<ScreenPoint>,
            _: i32,
        ) -> Option<ScreenPoint> {
            None
        }
        fn resize_main_window_clamped(
            &self,
            _: i32,
            _: i32,
            _: Option<ScreenPoint>,
            _: i32,
        ) -> Option<ScreenPoint> {
            None
        }
        fn flush_main_window_paint(&self) {}
        fn begin_atomic_window_transition(&self, _: i32, _: i32, _: i32, _: i32, _: bool) -> bool {
            false
        }
        fn finish_atomic_window_transition(&self, _: bool) {}
    }

    impl WindowFocusBackend for MockAll {
        fn query_active_window_info(&self) -> ActiveWindowInfo {
            ActiveWindowInfo {
                app_name: self.0.foreground_app.clone(),
                app_id: None,
                window_title: None,
            }
        }
        fn capture_foreground_window(&self) -> Option<ForegroundWindowToken> {
            None
        }
        fn restore_foreground_window(&self, _: ForegroundWindowToken) -> Result<(), PlatformError> {
            self.0.restore_calls.fetch_add(1, Ordering::AcqRel);
            if let Ok(mut ev) = self.0.events.lock() {
                ev.push("restore");
            }
            Ok(())
        }
        fn is_foreground_window(&self, _: ForegroundWindowToken) -> bool {
            self.0
                .foreground_checks
                .lock()
                .ok()
                .and_then(|mut q| q.pop_front())
                .unwrap_or(false)
        }
        fn is_foreground_target_elevated(&self, _: ForegroundWindowToken) -> bool {
            self.0.target_elevated
        }
        fn is_own_process_foreground(&self) -> bool {
            self.0
                .own_focus_checks
                .lock()
                .ok()
                .and_then(|mut q| q.pop_front())
                .unwrap_or(false)
        }
        fn list_running_desktop_apps(&self) -> Vec<String> {
            Vec::new()
        }
        fn foreground_caret_screen_rect(&self) -> Option<ScreenRect> {
            None
        }
        fn register_hover_preview_window(&self) {}
        fn reset_hover_preview_window(&self) {}
        fn register_tray_popup_window(&self) {}
        fn reset_tray_popup_window(&self) {}
        fn configure_transient_popup_window(&self, _: i32, _: i32, _: i32, _: i32, _: i32) {}
        fn position_hover_preview_popup(&self, _: HoverPopupPlacement) -> bool {
            false
        }
        fn hide_hover_preview_popup(&self) {}
        fn activate_hover_preview_popup(&self) {}
        fn restore_main_window_focus_from_hover_preview(&self) {}
        fn is_cursor_over_main_window(&self) -> Option<bool> {
            None
        }
        fn is_cursor_over_hover_preview(&self) -> Option<bool> {
            None
        }
    }

    impl DisplayBackend for MockAll {
        fn cursor_screen_pos(&self) -> Option<ScreenPoint> {
            self.0.cursor_pos
        }
        fn main_window_monitor_work_area(&self) -> Option<ScreenRect> {
            None
        }
        fn monitor_work_area_at(&self, _: i32, _: i32) -> Option<ScreenRect> {
            None
        }
        fn all_monitor_work_areas(&self) -> Vec<ScreenRect> {
            Vec::new()
        }
        fn supports_screen_color_picker(&self) -> bool {
            self.0.color_picker_supported
        }
        fn sample_screen_pixel_grid(
            &self,
            center_x: i32,
            center_y: i32,
            radius: u32,
        ) -> Option<ScreenPixelGrid> {
            if !self.0.color_picker_supported {
                return None;
            }
            let r = clamp_color_picker_grid_radius(radius);
            let side = (r * 2 + 1) as usize;
            ScreenPixelGrid::new(
                center_x,
                center_y,
                r,
                vec![RgbColor::new(0x3B, 0x82, 0xF6); side * side],
            )
        }
    }

    impl ClipboardBackend for MockAll {
        fn detect_watch_mode(&self) -> ClipboardWatchMode {
            self.0.caps.clipboard_watch_mode
        }
        fn sequence_number(&self) -> Option<u64> {
            None
        }
        fn has_confidential_marker(&self) -> bool {
            false
        }
        fn native_png_format_name(&self) -> &'static str {
            "PNG"
        }
        fn read_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError> {
            Ok(None)
        }
        fn write_payload(
            &self,
            _: &ClipboardPayload,
            _: &SelfWriteSuppressor,
        ) -> Result<(), PlatformError> {
            Ok(())
        }
        fn clear(&self, _: &SelfWriteSuppressor) -> Result<(), PlatformError> {
            Ok(())
        }
        fn start_watcher(
            &self,
            _: CaptureGate,
            _: SelfWriteSuppressor,
            _: ForegroundWindowProbe,
            _: ClipboardEventHandler,
        ) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError> {
            Err(PlatformError::Unsupported("mock".to_owned()))
        }
    }

    impl InputBackend for MockAll {
        fn is_hotkey_modifier_held(&self, _: &str) -> bool {
            false
        }
        fn is_hotkey_main_key_held(&self, _: &str) -> bool {
            false
        }
        fn are_any_modifiers_held(&self) -> bool {
            false
        }
        fn is_left_mouse_button_down(&self) -> bool {
            false
        }
        fn is_any_mouse_button_down(&self) -> bool {
            false
        }
        fn is_accessibility_trusted(&self) -> bool {
            self.0.caps.accessibility_granted
        }
        fn send_native_paste_with_shortcut(
            &self,
            shortcut: PasteShortcut,
        ) -> Option<Result<(), PlatformError>> {
            match shortcut {
                PasteShortcut::PrimaryV => {
                    self.0.paste_calls.fetch_add(1, Ordering::AcqRel);
                    if let Ok(mut ev) = self.0.events.lock() {
                        ev.push("paste");
                    }
                }
                PasteShortcut::CtrlShiftV => {
                    self.0.ctrl_shift_paste_calls.fetch_add(1, Ordering::AcqRel);
                }
            }
            Some(Ok(()))
        }
        fn send_native_key_tap(&self, _: SimulatedKey) -> Option<Result<(), PlatformError>> {
            Some(Ok(()))
        }
        fn register_hotkeys(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: Option<HotkeyEventKind>,
            _: HotkeyRegistrationIssueCallback,
        ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
            Err(PlatformError::Unsupported("mock".to_owned()))
        }
    }

    impl DragBackend for MockAll {
        fn start_native_drag(&self, _: &NativeDragData) -> NativeDragOutcome {
            NativeDragOutcome::Unsupported
        }

        fn start_native_drag_with_badge(
            &self,
            _: &NativeDragData,
            badge: Option<&NativeDragBadgeVisual>,
        ) -> NativeDragOutcome {
            if let Ok(mut slot) = self.0.last_drag_badge_label.lock() {
                *slot = badge.map(|b| b.label.clone());
            }
            if badge.is_some() {
                NativeDragOutcome::Dropped
            } else {
                NativeDragOutcome::Cancelled
            }
        }
    }

    impl DesktopBackend for MockAll {
        fn try_acquire_single_instance(&self) -> Option<Box<dyn Send>> {
            None
        }
        fn sync_launch_at_startup(&self, _: bool) -> Result<(), PlatformError> {
            Ok(())
        }
        fn is_launch_at_startup_approved(&self) -> Option<bool> {
            self.0.startup_approved
        }
        fn has_tray_session_bus(&self) -> bool {
            self.0.tray_bus_available
        }
        fn register_shutdown_flush(&self, hook: ShutdownFlushHook) -> ShutdownHookGuard {
            self.0
                .shutdown_hook_registrations
                .fetch_add(1, Ordering::AcqRel);
            hook();
            ShutdownHookGuard::noop()
        }
        fn create_tray(
            &self,
            _: &NativeTrayLabels,
        ) -> Result<Box<dyn TrayController>, PlatformError> {
            Err(PlatformError::Unsupported("mock".to_owned()))
        }
    }

    impl SystemBackend for MockAll {
        fn detect_capabilities(&self) -> PlatformCapabilities {
            self.0.caps.clone()
        }
        fn is_secure_event_input_enabled(&self) -> bool {
            if let Ok(mut ev) = self.0.events.lock() {
                ev.push("secure_check");
            }
            self.0
                .secure_input_checks
                .lock()
                .ok()
                .and_then(|mut q| q.pop_front())
                .unwrap_or(self.0.secure_input_enabled)
        }
        fn local_utc_offset_seconds(&self) -> i32 {
            0
        }
        fn trim_process_working_set(&self) {}
        fn show_native_confirm_dialog(&self, _: &str, _: &str, _: &str) -> io::Result<bool> {
            Ok(false)
        }
        fn open_external_url(&self, _: &str) -> Result<(), PlatformError> {
            Ok(())
        }
        fn reveal_file_in_os(&self, _: &str) -> Result<(), PlatformError> {
            Ok(())
        }
    }

    fn make_bundle(state: Arc<SharedMockState>) -> PlatformBundle {
        let m = Arc::new(MockAll(state));
        PlatformBundle {
            window_frame: m.clone(),
            window_focus: m.clone(),
            display: m.clone(),
            clipboard: m.clone(),
            input: m.clone(),
            drag: m.clone(),
            desktop: m.clone(),
            system: m,
            suppressor: SelfWriteSuppressor::new(),
            quirks: Arc::new(RwLock::new(QuirkEngine::builtin())),
        }
    }

    fn fast_timing() -> PasteTiming {
        PasteTiming {
            focus_max_wait: Duration::from_millis(250),
            focus_poll_interval: Duration::from_millis(1),
            focus_settle_delay: Duration::from_millis(0),
            secure_input_grace_wait: Duration::from_millis(250),
            secure_input_poll_interval: Duration::from_millis(1),
            modifier_max_wait: Duration::from_millis(250),
            modifier_poll_interval: Duration::from_millis(1),
        }
    }

    #[test]
    fn restore_and_paste_blocks_elevated_uac_and_routes_terminals_to_ctrl_shift_v() {
        let mut elevated_state =
            SharedMockState::new(PlatformCapabilities::windows_desktop(), [true, true, true]);
        if let Some(mut_ref) = Arc::get_mut(&mut elevated_state) {
            mut_ref.target_elevated = true;
        }
        let elevated_bundle = make_bundle(Arc::clone(&elevated_state));
        assert_eq!(
            elevated_bundle.restore_and_paste_with_timing(
                ForegroundWindowToken(77),
                fast_timing(),
                || false,
            ),
            Err(PlatformError::ElevatedTargetBlocked)
        );
        assert_eq!(elevated_state.paste_calls.load(Ordering::Acquire), 0);

        let mut term_state =
            SharedMockState::new(PlatformCapabilities::linux_x11(), [true, true, true]);
        if let Some(mut_ref) = Arc::get_mut(&mut term_state) {
            mut_ref.foreground_app = Some("Alacritty".to_owned());
        }
        let term_bundle = make_bundle(Arc::clone(&term_state));
        assert!(
            term_bundle
                .restore_and_paste_with_timing(ForegroundWindowToken(10), fast_timing(), || false)
                .is_ok()
        );
        assert_eq!(term_state.ctrl_shift_paste_calls.load(Ordering::Acquire), 1);
        assert_eq!(term_state.paste_calls.load(Ordering::Acquire), 0);
    }

    #[test]
    fn restore_and_paste_handles_secure_input_grace_missing_ax_and_modifier_switch() {
        let mut grace_state =
            SharedMockState::new(PlatformCapabilities::macos_cocoa(true), [true, true, true]);
        if let Some(mut_ref) = Arc::get_mut(&mut grace_state) {
            mut_ref.secure_input_checks = Mutex::new(VecDeque::from([true, true, false, false]));
        }
        let grace_bundle = make_bundle(Arc::clone(&grace_state));
        assert!(
            grace_bundle
                .restore_and_paste_with_timing(ForegroundWindowToken(88), fast_timing(), || false)
                .is_ok()
        );
        assert_eq!(grace_state.restore_calls.load(Ordering::Acquire), 1);
        assert_eq!(grace_state.paste_calls.load(Ordering::Acquire), 1);
        let events = grace_state
            .events
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        assert_eq!(events.first().copied(), Some("restore"));

        let no_ax_state =
            SharedMockState::new(PlatformCapabilities::macos_cocoa(false), [true, true, true]);
        let no_ax_bundle = make_bundle(Arc::clone(&no_ax_state));
        assert_eq!(
            no_ax_bundle.restore_and_paste_with_timing(
                ForegroundWindowToken(89),
                fast_timing(),
                || false,
            ),
            Err(PlatformError::AccessibilityPermissionDenied)
        );

        let switched_state =
            SharedMockState::new(PlatformCapabilities::macos_cocoa(true), [true, true, false]);
        let switched_bundle = make_bundle(Arc::clone(&switched_state));
        let mut polls = 0_u8;
        assert!(matches!(
            switched_bundle.restore_and_paste_with_timing(
                ForegroundWindowToken(90),
                fast_timing(),
                || {
                    polls += 1;
                    polls <= 2
                },
            ),
            Err(PlatformError::Window(_))
        ));
        assert_eq!(switched_state.paste_calls.load(Ordering::Acquire), 0);

        let mut wayland_caps = PlatformCapabilities::linux_wayland(
            false,
            ClipboardWatchMode::WaylandDataControlPolling,
        );
        wayland_caps.auto_paste = true;
        let wayland_state = SharedMockState::new(wayland_caps, []);
        let wayland_bundle = make_bundle(Arc::clone(&wayland_state));
        assert!(
            wayland_bundle
                .verify_and_paste_with_timing(ForegroundWindowToken(91), fast_timing(), || false)
                .is_ok()
        );
        assert_eq!(wayland_bundle.read_clipboard_batch_snapshot(), Ok(None));
        let batch = ClipboardWriteBatch::primary_only(ClipboardPayload::Text {
            plain: "ok".to_owned(),
        });
        assert_eq!(wayland_bundle.write_clipboard_batch(&batch), Ok(()));
    }

    #[test]
    fn own_focus_release_quirk_reload_focus_bounce_and_facade_delegates_work() -> std::io::Result<()>
    {
        use std::time::{SystemTime, UNIX_EPOCH};

        // 1. Abort paste cleanly if ClipboardX panel never releases foreground focus.
        let mut stuck_own_state =
            SharedMockState::new(PlatformCapabilities::windows_desktop(), [true, true, true]);
        if let Some(mut_ref) = Arc::get_mut(&mut stuck_own_state) {
            mut_ref.own_focus_checks = Mutex::new(VecDeque::from([true; 64]));
        }
        let stuck_bundle = make_bundle(Arc::clone(&stuck_own_state));
        let mut short_timeout = fast_timing();
        short_timeout.focus_max_wait = Duration::from_millis(15);
        assert_eq!(
            stuck_bundle.verify_and_paste_with_timing(
                ForegroundWindowToken(51),
                short_timeout,
                || false,
            ),
            Err(PlatformError::Window(
                "ClipboardX panel still holds foreground focus; aborting paste".to_owned()
            ))
        );
        assert_eq!(stuck_own_state.paste_calls.load(Ordering::Acquire), 0);

        // 2. Focus bounce + extra modifier wait + clipboard read backoff via QuirkEngine.
        let mut bounce_state =
            SharedMockState::new(PlatformCapabilities::macos_cocoa(true), [true, true, true]);
        if let Some(mut_ref) = Arc::get_mut(&mut bounce_state) {
            mut_ref.own_focus_checks = Mutex::new(VecDeque::from([true, false]));
            mut_ref.foreground_app = Some("chrome-remote-desktop".to_owned());
        }
        let bounce_bundle = make_bundle(Arc::clone(&bounce_state));
        assert!(
            bounce_bundle
                .restore_and_paste_with_timing(ForegroundWindowToken(52), fast_timing(), || false)
                .is_ok()
        );
        assert_eq!(bounce_state.restore_calls.load(Ordering::Acquire), 2);
        assert_eq!(bounce_state.paste_calls.load(Ordering::Acquire), 1);

        let mut office_state =
            SharedMockState::new(PlatformCapabilities::windows_desktop(), [true, true, true]);
        if let Some(mut_ref) = Arc::get_mut(&mut office_state) {
            mut_ref.foreground_app = Some("WINWORD.EXE".to_owned());
            mut_ref.startup_approved = Some(false);
            mut_ref.tray_bus_available = false;
            mut_ref.color_picker_supported = true;
            mut_ref.cursor_pos = Some((-1440, -240));
        }
        let office_bundle = make_bundle(Arc::clone(&office_state));
        assert!(
            office_bundle.clipboard_read_backoff_for_foreground() >= Duration::from_millis(100)
        );
        assert_eq!(office_bundle.is_launch_at_startup_approved(), Some(false));
        assert!(!office_bundle.has_tray_session_bus());
        assert!(office_bundle.supports_screen_color_picker());
        let cursor_grid = office_bundle.sample_cursor_pixel_grid(DEFAULT_COLOR_PICKER_GRID_RADIUS);
        assert!(cursor_grid.is_some());
        if let Some(grid) = cursor_grid {
            assert_eq!((grid.center_x, grid.center_y), (-1440, -240));
            assert_eq!(grid.center_color(), Some(RgbColor::new(0x3B, 0x82, 0xF6)));
        }
        assert_eq!(
            office_bundle
                .sample_screen_pixel_grid(12, 34, 1)
                .and_then(|g| g.center_color()),
            Some(RgbColor::new(0x3B, 0x82, 0xF6))
        );

        let badge = NativeDragBadgeVisual::new("PNG", 0xDCFCE7, 0x166534);
        assert_eq!(
            office_bundle.start_native_drag_with_badge(
                &NativeDragData::Text("payload".to_owned()),
                Some(&badge),
            ),
            NativeDragOutcome::Dropped
        );
        assert_eq!(
            office_state
                .last_drag_badge_label
                .lock()
                .ok()
                .and_then(|g| g.clone()),
            Some("PNG".to_owned())
        );

        let flushed = Arc::new(AtomicUsize::new(0));
        let flushed_clone = Arc::clone(&flushed);
        let _guard = office_bundle.register_shutdown_flush(Arc::new(move || {
            flushed_clone.fetch_add(1, Ordering::AcqRel);
        }));
        assert_eq!(flushed.load(Ordering::Acquire), 1);
        assert_eq!(
            office_state
                .shutdown_hook_registrations
                .load(Ordering::Acquire),
            1
        );

        // 3. Hot-reload `quirks.override.toml` (valid override + Fail-Closed malformed fallback).
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "cbx-platform-quirks-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir)?;
        let override_file = dir.join("quirks.override.toml");
        std::fs::write(
            &override_file,
            r#"
[[rules]]
id = "custom.term"
apps = ["my-weird-shell"]
os = "windows_or_linux"
action = { kind = "paste_shortcut", ctrl_shift_v = true }
"#,
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&override_file, std::fs::Permissions::from_mode(0o600))?;
        }

        let mut custom_state =
            SharedMockState::new(PlatformCapabilities::windows_desktop(), [true, true, true]);
        if let Some(mut_ref) = Arc::get_mut(&mut custom_state) {
            mut_ref.foreground_app = Some("my-weird-shell.exe".to_owned());
        }
        let custom_bundle = make_bundle(Arc::clone(&custom_state));
        custom_bundle.reload_quirks_from_dir(&dir);
        assert_eq!(
            custom_bundle
                .evaluate_quirks_for_app("my-weird-shell.exe")
                .paste_shortcut,
            Some(PasteShortcut::CtrlShiftV)
        );
        assert!(
            custom_bundle
                .verify_and_paste_with_timing(ForegroundWindowToken(53), fast_timing(), || false)
                .is_ok()
        );
        assert_eq!(
            custom_state.ctrl_shift_paste_calls.load(Ordering::Acquire),
            1
        );

        std::fs::write(&override_file, "[[rules]\nbroken =")?;
        custom_bundle.load_quirk_overrides_from_dir(&dir);
        assert_eq!(
            custom_bundle
                .evaluate_quirks_for_app("alacritty.exe")
                .paste_shortcut,
            Some(PasteShortcut::CtrlShiftV)
        );
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
