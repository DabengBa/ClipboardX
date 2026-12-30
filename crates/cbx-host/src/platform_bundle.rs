//! Zero-GPUI platform bundle resolution and capability queries shared by runtime bootstrap,
//! daemon host modules, and the GPUI desktop bridge.

use std::process::Command;
use std::sync::{Arc, OnceLock};

use cbx_domain::{AppConfig, PlatformCapabilities, WindowBlurBehavior, WindowRole};
pub use cbx_platform::{PlatformBundle, global_platform_bundle};
use cbx_platform_shared::wayland_window_app_id;
use cbx_shell_fsm::{
    hover_popup_canvas_size_for, hover_popup_shadow_margin_for, platform_meta_key_label_for,
    primary_shortcut_modifier_label_for, resolve_main_panel_app_id,
    should_remember_window_on_launch_for, should_use_toolkit_window_move_for_blind_drag,
    uses_custom_hover_popup_shadow_for, uses_fixed_hover_popup_canvas_for,
};

/// Resolves the [`PlatformBundle`] for [`crate::runtime::AppRuntime`].
///
/// Production runtimes (`isolated = false`) share the process-wide [`global_platform_bundle`]
/// instance; isolated smoke/headless test runtimes (`isolated = true`) allocate a fresh bundle
/// so parallel tests do not share mutable quirk or suppressor state.
pub fn resolve_runtime_platform_bundle(isolated: bool) -> Arc<PlatformBundle> {
    if isolated {
        Arc::new(PlatformBundle::detect())
    } else {
        Arc::clone(global_platform_bundle())
    }
}

/// Builds an isolated [`PlatformBundle`] for headless unit and GPUI UI tests with an in-memory
/// clipboard and tray so tests can exercise shell behavior without a native desktop thread.
#[cfg(any(test, feature = "test-support"))]
pub fn resolve_headless_test_platform_bundle() -> Arc<PlatformBundle> {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    use cbx_domain::{
        ClipboardEventHandler, ClipboardPayload, ClipboardSensitivity, ClipboardWriteBatch,
        NativeTrayLabels, PlatformError, TrayAction,
    };
    use cbx_platform::{
        CaptureGate, ClipboardBackend, ClipboardWatchSubscription, ClipboardWriteReceipt,
        DesktopBackend, ForegroundWindowProbe, SelfWriteSuppressor, TrayController,
    };

    // GPUI test windows have no native handle. Never query a real desktop or
    // interpret a failed native hide as destruction of the in-memory window.
    struct HeadlessWindow;

    impl cbx_platform_shared::WindowFrameBackend for HeadlessWindow {
        fn set_main_window_visible(&self, _visible: bool) -> bool {
            true
        }
    }

    impl cbx_platform_shared::WindowFocusBackend for HeadlessWindow {}

    struct HeadlessTestTray;

    impl TrayController for HeadlessTestTray {
        fn poll_action(&self) -> Option<TrayAction> {
            None
        }

        fn sync_labels(&self, _labels: &NativeTrayLabels) {}
    }

    struct HeadlessTestDesktop;

    impl DesktopBackend for HeadlessTestDesktop {
        fn try_acquire_single_instance(&self) -> Option<Box<dyn Send>> {
            Some(Box::new(()))
        }

        fn sync_launch_at_startup(&self, _enabled: bool) -> Result<(), PlatformError> {
            Ok(())
        }

        fn create_tray(
            &self,
            _labels: &NativeTrayLabels,
        ) -> Result<Box<dyn TrayController>, PlatformError> {
            Ok(Box::new(HeadlessTestTray))
        }
    }

    struct InMemoryTestClipboard {
        seq: AtomicU64,
        batch: Mutex<Option<ClipboardWriteBatch>>,
        png_format: &'static str,
    }

    impl ClipboardBackend for InMemoryTestClipboard {
        fn write_owned_confidential_text(
            &self,
            secret: &str,
            expected: Option<u64>,
            suppressor: &SelfWriteSuppressor,
        ) -> Result<ClipboardWriteReceipt, PlatformError> {
            let mut batch = self
                .batch
                .lock()
                .map_err(|_| PlatformError::clipboard("test clipboard lock poisoned".to_owned()))?;
            if expected.is_some() && self.sequence_number() != expected {
                return Err(PlatformError::clipboard(
                    "test clipboard changed".to_owned(),
                ));
            }
            *batch = Some(ClipboardWriteBatch::confidential_text(secret));
            let sequence = self.seq.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
            suppressor.suppress_observed_sequence(Some(sequence));
            Ok(ClipboardWriteReceipt { sequence, owner: 1 })
        }

        fn finish_confidential_write(
            &self,
            receipt: ClipboardWriteReceipt,
            restore: Option<&ClipboardWriteBatch>,
            suppressor: &SelfWriteSuppressor,
        ) -> Result<bool, PlatformError> {
            let mut batch = self
                .batch
                .lock()
                .map_err(|_| PlatformError::clipboard("test clipboard lock poisoned".to_owned()))?;
            if self.sequence_number() != Some(receipt.sequence) || receipt.owner != 1 {
                return Ok(false);
            }
            *batch = restore.cloned();
            let sequence = self.seq.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
            suppressor.suppress_observed_sequence(Some(sequence));
            Ok(true)
        }
        fn sequence_number(&self) -> Option<u64> {
            Some(self.seq.load(Ordering::Acquire))
        }

        fn has_confidential_marker(&self) -> bool {
            self.batch.lock().ok().is_some_and(|guard| {
                guard
                    .as_ref()
                    .is_some_and(|b| b.sensitivity == ClipboardSensitivity::Confidential)
            })
        }

        fn native_png_format_name(&self) -> &'static str {
            self.png_format
        }

        fn read_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError> {
            let guard = self
                .batch
                .lock()
                .map_err(|_| PlatformError::clipboard("test clipboard lock poisoned".to_owned()))?;
            Ok(guard.as_ref().map(|b| b.primary.clone()))
        }

        fn read_batch_snapshot(&self) -> Result<Option<ClipboardWriteBatch>, PlatformError> {
            let guard = self
                .batch
                .lock()
                .map_err(|_| PlatformError::clipboard("test clipboard lock poisoned".to_owned()))?;
            Ok(guard.clone())
        }

        fn write_payload(
            &self,
            payload: &ClipboardPayload,
            suppressor: &SelfWriteSuppressor,
        ) -> Result<(), PlatformError> {
            self.write_batch(
                &ClipboardWriteBatch::primary_only(payload.clone()),
                suppressor,
            )
        }

        fn write_batch(
            &self,
            batch: &ClipboardWriteBatch,
            suppressor: &SelfWriteSuppressor,
        ) -> Result<(), PlatformError> {
            let mut guard = self
                .batch
                .lock()
                .map_err(|_| PlatformError::clipboard("test clipboard lock poisoned".to_owned()))?;
            *guard = Some(batch.clone());
            let next_seq = self.seq.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
            suppressor.suppress_observed_sequence(Some(next_seq));
            Ok(())
        }

        fn clear(&self, suppressor: &SelfWriteSuppressor) -> Result<(), PlatformError> {
            let mut guard = self
                .batch
                .lock()
                .map_err(|_| PlatformError::clipboard("test clipboard lock poisoned".to_owned()))?;
            *guard = None;
            let next_seq = self.seq.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
            suppressor.suppress_observed_sequence(Some(next_seq));
            Ok(())
        }

        fn start_watcher(
            &self,
            _gate: CaptureGate,
            _suppressor: SelfWriteSuppressor,
            _foreground_probe: ForegroundWindowProbe,
            _on_event: ClipboardEventHandler,
        ) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError> {
            Err(PlatformError::unsupported(
                "in-memory headless test clipboard does not run an OS watcher".to_owned(),
            ))
        }
    }

    let mut bundle = PlatformBundle::detect();
    let png_format = bundle.clipboard.native_png_format_name();
    bundle.clipboard = Arc::new(InMemoryTestClipboard {
        seq: AtomicU64::new(1),
        batch: Mutex::new(None),
        png_format,
    });
    bundle.desktop = Arc::new(HeadlessTestDesktop);
    // Simulated window events must not compete with motion on the host desktop.
    bundle.display = Arc::new(cbx_platform_shared::NoopDisplayBackend);
    bundle.window_frame = Arc::new(HeadlessWindow);
    bundle.window_focus = Arc::new(HeadlessWindow);
    Arc::new(bundle)
}

/// Process-lifetime immutable subset of desktop capabilities cached on first access.
pub fn static_capabilities() -> &'static PlatformCapabilities {
    static CAPS: OnceLock<PlatformCapabilities> = OnceLock::new();
    CAPS.get_or_init(|| global_platform_bundle().capabilities())
}

/// Queries live desktop capabilities (including dynamic accessibility trust status).
pub fn live_capabilities() -> PlatformCapabilities {
    global_platform_bundle().capabilities()
}

/// Returns `true` when the active desktop session supports client-driven screen-edge capsule docking.
pub fn supports_edge_capsule_docking() -> bool {
    static_capabilities().edge_capsule_docking
}

/// Resolves the runtime focus-loss behavior, degrading `DockRightCapsule` to `AutoHide` on
/// Wayland sessions that cannot dock floating capsules to screen edges.
pub fn effective_blur_behavior(cfg: &AppConfig) -> WindowBlurBehavior {
    cfg.effective_blur_behavior(static_capabilities())
}

/// Returns the outer transparent shadow expansion margin in logical pixels around custom-shadow
/// main/menu windows (`14.0` on Windows and macOS; `0.0` on Linux).
pub fn window_shadow_margin() -> f32 {
    static_capabilities().custom_shadow_margin_logical
}

/// Returns the outer transparent shadow margin for the hover preview popup window (`14.0` on
/// custom-shadow platforms such as Windows and macOS; `0.0` on `FitToCardNativeShadow` platforms).
pub fn hover_popup_shadow_margin() -> f32 {
    hover_popup_shadow_margin_for(static_capabilities())
}

/// Returns whether the hover preview popup uses a fixed maximum-size canvas with transparent
/// hit-test passthrough outside the card.
pub fn uses_fixed_hover_popup_canvas() -> bool {
    uses_fixed_hover_popup_canvas_for(static_capabilities())
}

/// Returns whether the hover preview popup renders GPUI custom shadows inside its outer margin.
pub fn uses_custom_hover_popup_shadow() -> bool {
    uses_custom_hover_popup_shadow_for(static_capabilities())
}

/// Resolves the logical visual canvas `(width, height)` for a hover preview popup card according
/// to the active platform's `hover_popup_strategy`.
pub fn hover_popup_canvas_size(card_w: f32, card_h: f32, fixed_w: f32, fixed_h: f32) -> (f32, f32) {
    hover_popup_canvas_size_for(static_capabilities(), card_w, card_h, fixed_w, fixed_h)
}

/// Returns whether bold UI headings should use `FontWeight::SEMIBOLD` (600) to compensate
/// for DirectWrite variable-font synthetic bold weight inflation.
pub fn prefer_semibold_for_ui_bold() -> bool {
    static_capabilities().prefer_semibold_for_ui_bold
}

/// Returns whether the OS supports excluding ClipboardX windows from screen capture.
pub fn capture_protection_supported() -> bool {
    static_capabilities().capture_protection_supported
}

/// Returns whether the platform's primary shortcut modifier key is Command (`Cmd`).
pub fn primary_modifier_is_command() -> bool {
    static_capabilities().primary_modifier_is_command
}

/// Returns the platform primary shortcut modifier label (`"Cmd"` or `"Ctrl"`).
pub fn primary_shortcut_modifier_label() -> &'static str {
    primary_shortcut_modifier_label_for(static_capabilities())
}

/// Returns the platform meta/super modifier key token (`"Cmd"` or `"Win"`).
pub fn platform_meta_key_label() -> &'static str {
    platform_meta_key_label_for(static_capabilities())
}

/// Returns `true` when the GPUI application should initialize in headless accessory windowing mode.
pub fn should_remember_window_on_launch() -> bool {
    should_remember_window_on_launch_for(static_capabilities())
}

/// Returns `true` when blind-drag native fallback should invoke GPUI's `Window::start_window_move()`
/// (native Wayland) rather than `WindowFrameBackend::begin_native_window_drag()` (Win/macOS/X11).
pub fn uses_toolkit_window_move_for_blind_drag() -> bool {
    should_use_toolkit_window_move_for_blind_drag(static_capabilities())
}

/// Returns whether the platform relies strictly on OS foreground process state for focus checks.
pub fn uses_strict_os_foreground_focus() -> bool {
    static_capabilities().strict_os_foreground_focus
}

/// Resolves the `WindowOptions::app_id` for a specific [`WindowRole`] on native Wayland,
/// returning `None` on X11, Windows, and macOS so `WM_CLASS` / native classes stay untouched.
pub fn resolve_window_role_app_id(compositor_name: &str, role: WindowRole) -> Option<String> {
    if role == WindowRole::Main {
        resolve_main_panel_app_id(compositor_name)
    } else {
        wayland_window_app_id(compositor_name, role)
    }
}

/// Configures a short-lived background helper child process via [`SystemBackend`] without `target_os`.
pub fn configure_background_child_command(cmd: &mut Command) {
    global_platform_bundle()
        .system
        .configure_background_child_command(cmd);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shadow_margin_and_runtime_policy_match_capabilities_contract() {
        let caps = live_capabilities();
        assert_eq!(window_shadow_margin(), caps.custom_shadow_margin_logical);
        assert_eq!(
            capture_protection_supported(),
            caps.capture_protection_supported
        );
        assert_eq!(
            primary_modifier_is_command(),
            caps.primary_modifier_is_command
        );
    }

    #[test]
    fn window_role_app_ids_target_wayland_compositor_distinctly() {
        assert_eq!(
            resolve_window_role_app_id("Wayland", WindowRole::Main),
            Some(cbx_domain::WAYLAND_DESKTOP_APP_ID.to_owned())
        );
        assert_eq!(
            resolve_window_role_app_id("Wayland", WindowRole::PinSticker),
            Some(cbx_domain::WAYLAND_DESKTOP_APP_ID.to_owned())
        );
        assert_eq!(resolve_window_role_app_id("X11", WindowRole::Main), None);
    }

    #[test]
    fn counterexample_production_runtime_shares_single_global_platform_bundle() {
        let shared = resolve_runtime_platform_bundle(false);
        assert!(Arc::ptr_eq(&shared, global_platform_bundle()));

        let isolated = resolve_runtime_platform_bundle(true);
        assert!(!Arc::ptr_eq(&isolated, global_platform_bundle()));
    }

    #[test]
    fn headless_windows_never_read_the_physical_cursor_or_monitors() {
        let bundle = resolve_headless_test_platform_bundle();
        assert_eq!(bundle.display.cursor_screen_pos(), None);
        assert!(bundle.display.all_monitor_work_areas().is_empty());
    }

    #[test]
    fn headless_bundle_creates_tray_on_the_test_thread() -> Result<(), cbx_domain::PlatformError> {
        let bundle = resolve_headless_test_platform_bundle();
        let labels = cbx_domain::NativeTrayLabels {
            show_hide: "Show".to_owned(),
            pause_toggle: "Pause".to_owned(),
            ignore_next_copy: "Ignore".to_owned(),
            settings: "Settings".to_owned(),
            quit: "Quit".to_owned(),
        };
        let tray = bundle.desktop.create_tray(&labels)?;
        tray.sync_labels(&labels);
        assert!(tray.poll_action().is_none());
        Ok(())
    }
}
