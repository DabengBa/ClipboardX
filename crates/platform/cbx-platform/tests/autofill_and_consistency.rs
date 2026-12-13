//! Cross-platform facade integration tests verifying `PlatformBundle` autofill safety guards,
//! modifier-release waiting before synthetic key taps, `QuirkPlan` extra modifier wait propagation,
//! own-focus release gating, and live Wayland confidential-marker capability synchronization.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cbx_model::{
    ActiveWindowInfo, ClipboardEventHandler, ClipboardPayload, ClipboardWatchMode,
    ForegroundWindowToken, HotkeyEventKind, HoverPopupPlacement, NativeTrayLabels,
    PlatformCapabilities, PlatformError, ScreenPoint, ScreenRect, SimulatedKey, WindowResizeEdge,
};
use cbx_platform::{
    AutofillTargetDriver, CaptureGate, ClipboardBackend, ClipboardWatchSubscription,
    DesktopBackend, DisplayBackend, DragBackend, ForegroundWindowProbe,
    HotkeyRegistrationIssueCallback, HotkeySubscription, InputBackend, NativeDragData,
    NativeDragOutcome, PasteShortcut, PlatformBackends, PlatformBundle, SelfWriteSuppressor,
    ShutdownFlushHook, ShutdownHookGuard, SystemBackend, TrayController, WindowFocusBackend,
    WindowFrameBackend,
};

struct MockState {
    caps: PlatformCapabilities,
    watch_mode: ClipboardWatchMode,
    foreground_app: Option<String>,
    own_focus_checks: Mutex<VecDeque<bool>>,
    foreground_checks: Mutex<VecDeque<bool>>,
    modifier_checks: Mutex<VecDeque<bool>>,
    secure_input_checks: Mutex<VecDeque<bool>>,
    events: Mutex<Vec<String>>,
    key_taps: Mutex<Vec<SimulatedKey>>,
    pastes: Mutex<Vec<PasteShortcut>>,
    modifier_polls: AtomicUsize,
}

impl MockState {
    fn new(caps: PlatformCapabilities) -> Arc<Self> {
        let watch_mode = caps.clipboard_watch_mode;
        Arc::new(Self {
            caps,
            watch_mode,
            foreground_app: None,
            own_focus_checks: Mutex::new(VecDeque::new()),
            foreground_checks: Mutex::new(VecDeque::from([true, true, true])),
            modifier_checks: Mutex::new(VecDeque::new()),
            secure_input_checks: Mutex::new(VecDeque::new()),
            events: Mutex::new(Vec::new()),
            key_taps: Mutex::new(Vec::new()),
            pastes: Mutex::new(Vec::new()),
            modifier_polls: AtomicUsize::new(0),
        })
    }

    fn record(&self, tag: impl Into<String>) {
        if let Ok(mut guard) = self.events.lock() {
            guard.push(tag.into());
        }
    }
}

struct MockBackend(Arc<MockState>);

impl WindowFrameBackend for MockBackend {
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

impl WindowFocusBackend for MockBackend {
    fn query_active_window_info(&self) -> ActiveWindowInfo {
        ActiveWindowInfo {
            app_name: self.0.foreground_app.clone(),
            app_id: self.0.foreground_app.clone(),
            ..ActiveWindowInfo::default()
        }
    }
    fn capture_foreground_window(&self) -> Option<ForegroundWindowToken> {
        None
    }
    fn restore_foreground_window(&self, _: ForegroundWindowToken) -> Result<(), PlatformError> {
        self.0.record("restore");
        Ok(())
    }
    fn is_foreground_window(&self, _: ForegroundWindowToken) -> bool {
        self.0
            .foreground_checks
            .lock()
            .ok()
            .and_then(|mut q| q.pop_front())
            .unwrap_or(true)
    }
    fn is_own_process_foreground(&self) -> bool {
        self.0.record("check_own_focus");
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

impl DisplayBackend for MockBackend {
    fn cursor_screen_pos(&self) -> Option<ScreenPoint> {
        None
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
}

impl ClipboardBackend for MockBackend {
    fn detect_watch_mode(&self) -> ClipboardWatchMode {
        self.0.watch_mode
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

impl InputBackend for MockBackend {
    fn is_hotkey_modifier_held(&self, _: &str) -> bool {
        false
    }
    fn is_hotkey_main_key_held(&self, _: &str) -> bool {
        false
    }
    fn are_any_modifiers_held(&self) -> bool {
        self.0.modifier_polls.fetch_add(1, Ordering::AcqRel);
        self.0.record("poll_modifiers");
        self.0
            .modifier_checks
            .lock()
            .ok()
            .and_then(|mut q| q.pop_front())
            .unwrap_or(false)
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
        self.0.record("paste");
        if let Ok(mut guard) = self.0.pastes.lock() {
            guard.push(shortcut);
        }
        Some(Ok(()))
    }
    fn send_native_key_tap(&self, key: SimulatedKey) -> Option<Result<(), PlatformError>> {
        self.0.record("key_tap");
        if let Ok(mut guard) = self.0.key_taps.lock() {
            guard.push(key);
        }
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

impl DragBackend for MockBackend {
    fn start_native_drag(&self, _: &NativeDragData) -> NativeDragOutcome {
        NativeDragOutcome::Dropped
    }
}

impl DesktopBackend for MockBackend {
    fn create_tray(&self, _: &NativeTrayLabels) -> Result<Box<dyn TrayController>, PlatformError> {
        Err(PlatformError::Unsupported("mock".to_owned()))
    }
    fn sync_launch_at_startup(&self, _: bool) -> Result<(), PlatformError> {
        Ok(())
    }
    fn try_acquire_single_instance(&self) -> Option<Box<dyn Send + 'static>> {
        None
    }
    fn register_shutdown_flush(&self, _: ShutdownFlushHook) -> ShutdownHookGuard {
        ShutdownHookGuard::noop()
    }
}

impl SystemBackend for MockBackend {
    fn detect_capabilities(&self) -> PlatformCapabilities {
        self.0.caps.clone()
    }
    fn is_secure_event_input_enabled(&self) -> bool {
        self.0.record("check_secure_input");
        self.0
            .secure_input_checks
            .lock()
            .ok()
            .and_then(|mut q| q.pop_front())
            .unwrap_or(false)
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

fn bundle_from(state: Arc<MockState>) -> PlatformBundle {
    let m = Arc::new(MockBackend(state));
    PlatformBundle::from_backends(PlatformBackends {
        window_frame: m.clone(),
        window_focus: m.clone(),
        display: m.clone(),
        clipboard: m.clone(),
        input: m.clone(),
        drag: m.clone(),
        desktop: m.clone(),
        system: m,
        suppressor: SelfWriteSuppressor::new(),
    })
}

#[test]
fn counterexample_autofill_key_tap_waits_for_modifiers_release_and_rechecks_secure_input() {
    // 1. User triggered autofill with a chord leaving `Shift` briefly held; `simulate_key_tap`
    //    must wait until modifiers release before emitting `Tab` (preventing `Shift+Tab`).
    let state = MockState::new(PlatformCapabilities::macos_cocoa(true));
    if let Ok(mut q) = state.modifier_checks.lock() {
        *q = VecDeque::from([true, true, false]);
    }
    let bundle = bundle_from(Arc::clone(&state));
    assert_eq!(bundle.simulate_key_tap(SimulatedKey::Tab), Ok(()));
    assert!(state.modifier_polls.load(Ordering::Acquire) >= 3);
    let events = state.events.lock().map(|g| g.clone()).unwrap_or_default();
    let last_poll = events.iter().rposition(|e| e == "poll_modifiers");
    let tap_idx = events.iter().position(|e| e == "key_tap");
    assert!(matches!((last_poll, tap_idx), (Some(p), Some(t)) if p < t));
    assert_eq!(
        state.key_taps.lock().map(|g| g.clone()).unwrap_or_default(),
        vec![SimulatedKey::Tab]
    );

    // 2. If Secure Event Input engages while waiting for modifiers to release, abort cleanly.
    let sec_state = MockState::new(PlatformCapabilities::macos_cocoa(true));
    if let Ok(mut q) = sec_state.secure_input_checks.lock() {
        *q = VecDeque::from([false, true]);
    }
    if let Ok(mut q) = sec_state.modifier_checks.lock() {
        *q = VecDeque::from([true, false]);
    }
    let sec_bundle = bundle_from(Arc::clone(&sec_state));
    assert_eq!(
        sec_bundle.simulate_key_tap(SimulatedKey::Enter),
        Err(PlatformError::SecureInputBlocked)
    );
    assert!(
        sec_state
            .key_taps
            .lock()
            .map(|g| g.is_empty())
            .unwrap_or(false)
    );
}

#[test]
fn counterexample_autofill_target_restore_waits_for_own_focus_release_and_applies_rdp_quirks() {
    // 1. Own focus never releases -> autofill restore aborts before verification/paste.
    let stuck = MockState::new(PlatformCapabilities::windows_desktop());
    if let Ok(mut q) = stuck.own_focus_checks.lock() {
        *q = VecDeque::from([true; 64]);
    }
    let stuck_bundle = bundle_from(Arc::clone(&stuck));
    assert!(matches!(
        stuck_bundle.restore_and_verify_autofill_target(ForegroundWindowToken(99)),
        Err(PlatformError::Window(_))
    ));

    // 2. RDP foreground app receives extra modifier wait from `QuirkEngine` during autofill paste.
    let mut rdp_state = MockState::new(PlatformCapabilities::windows_desktop());
    if let Some(m) = Arc::get_mut(&mut rdp_state) {
        m.foreground_app = Some("mstsc.exe".to_owned());
    }
    let rdp_bundle = bundle_from(Arc::clone(&rdp_state));
    let expected_extra = rdp_bundle
        .evaluate_quirks_for_app("mstsc.exe")
        .extra_modifier_wait_ms;
    assert!(expected_extra >= 40);
    let started = Instant::now();
    assert_eq!(rdp_bundle.simulate_paste_for_foreground(), Ok(()));
    assert!(
        started.elapsed() >= Duration::from_millis(expected_extra.saturating_sub(10)),
        "autofill paste skipped QuirkEngine extra_modifier_wait_ms ({expected_extra}ms)"
    );
}

#[test]
fn counterexample_facade_syncs_live_wayland_confidential_probe_with_clipboard_watch_mode() {
    let mut restricted = MockState::new(PlatformCapabilities::linux_wayland(
        true,
        ClipboardWatchMode::WaylandDataControlEventStream,
    ));
    if let Some(m) = Arc::get_mut(&mut restricted) {
        m.watch_mode = ClipboardWatchMode::WaylandCompositorRestricted;
    }
    let restricted_bundle = bundle_from(restricted);
    let live = restricted_bundle.capabilities();
    assert_eq!(
        live.clipboard_watch_mode,
        ClipboardWatchMode::WaylandCompositorRestricted
    );
    assert!(!live.confidential_marker_probe);

    let mut pure_stream = MockState::new(PlatformCapabilities::linux_wayland(
        false,
        ClipboardWatchMode::Unavailable,
    ));
    if let Some(m) = Arc::get_mut(&mut pure_stream) {
        m.watch_mode = ClipboardWatchMode::WaylandDataControlEventStream;
    }
    let pure_bundle = bundle_from(pure_stream);
    let live_pure = pure_bundle.capabilities();
    assert!(live_pure.confidential_marker_probe);
}

#[test]
fn property_autofill_paste_and_key_tap_enforce_identical_permission_and_security_gates() {
    let presets = [
        (PlatformCapabilities::windows_desktop(), false, Ok(())),
        (
            PlatformCapabilities::macos_cocoa(false),
            false,
            Err(PlatformError::AccessibilityPermissionDenied),
        ),
        (
            PlatformCapabilities::macos_cocoa(true),
            true,
            Err(PlatformError::SecureInputBlocked),
        ),
        (
            PlatformCapabilities::linux_wayland(
                false,
                ClipboardWatchMode::WaylandDataControlEventStream,
            ),
            false,
            Err(PlatformError::Unsupported(
                "Wayland session blocks synthetic input".to_owned(),
            )),
        ),
    ];

    for (caps, secure_input, expected) in presets {
        for key in [SimulatedKey::Tab, SimulatedKey::Enter] {
            let state = MockState::new(caps.clone());
            if secure_input && let Ok(mut q) = state.secure_input_checks.lock() {
                *q = VecDeque::from([true; 32]);
            }
            let bundle = bundle_from(Arc::clone(&state));
            assert_eq!(bundle.simulate_key_tap(key), expected);

            let paste_state = MockState::new(caps.clone());
            if secure_input && let Ok(mut q) = paste_state.secure_input_checks.lock() {
                *q = VecDeque::from([true; 32]);
            }
            let paste_bundle = bundle_from(Arc::clone(&paste_state));
            assert_eq!(paste_bundle.simulate_paste_for_foreground(), expected);
        }
    }
}

#[test]
fn counterexample_autofill_target_restore_honors_focus_bounce_and_blocks_own_focus_injection() {
    // 1. `chrome-remote-desktop` triggers `focus_bounce_before_paste` during autofill restore.
    let mut bounce_state = MockState::new(PlatformCapabilities::macos_cocoa(true));
    if let Some(m) = Arc::get_mut(&mut bounce_state) {
        m.foreground_app = Some("chrome-remote-desktop".to_owned());
    }
    let bounce_bundle = bundle_from(Arc::clone(&bounce_state));
    assert_eq!(
        bounce_bundle.restore_and_verify_autofill_target(ForegroundWindowToken(55)),
        Ok(())
    );
    let restore_count = bounce_state
        .events
        .lock()
        .map(|g| g.iter().filter(|e| e.as_str() == "restore").count())
        .unwrap_or(0);
    assert_eq!(restore_count, 2);

    // 2. If ClipboardX regains focus while waiting for modifiers to release, both synthetic paste
    //    and synthetic key tap abort instead of injecting credentials into our own panel.
    let paste_state = MockState::new(PlatformCapabilities::windows_desktop());
    if let Ok(mut q) = paste_state.own_focus_checks.lock() {
        *q = VecDeque::from([true]);
    }
    let paste_bundle = bundle_from(Arc::clone(&paste_state));
    assert!(matches!(
        paste_bundle.simulate_paste_for_foreground(),
        Err(PlatformError::Window(_))
    ));
    assert!(
        paste_state
            .pastes
            .lock()
            .map(|g| g.is_empty())
            .unwrap_or(false)
    );

    let key_state = MockState::new(PlatformCapabilities::windows_desktop());
    if let Ok(mut q) = key_state.own_focus_checks.lock() {
        *q = VecDeque::from([true]);
    }
    let key_bundle = bundle_from(Arc::clone(&key_state));
    assert!(matches!(
        key_bundle.simulate_key_tap(SimulatedKey::Tab),
        Err(PlatformError::Window(_))
    ));
    assert!(
        key_state
            .key_taps
            .lock()
            .map(|g| g.is_empty())
            .unwrap_or(false)
    );
}
