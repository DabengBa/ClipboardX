//! Cross-platform facade integration tests verifying `PlatformBundle` autofill safety guards,
//! modifier-release waiting before synthetic key taps, `QuirkPlan` extra modifier wait propagation,
//! own-focus release gating, and live Wayland confidential-marker capability synchronization.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cbx_domain::{
    ActiveWindowInfo, CapabilitySet, ClipboardEventHandler, ClipboardPayload, ClipboardWatchMode,
    ForegroundWindowToken, HotkeyEventKind, HoverPopupPlacement, InputCapabilitySource,
    NativeTrayLabels, PlatformCapabilities, PlatformError, RuntimeCapabilityState, ScreenPoint,
    ScreenRect, SimulatedKey, WindowResizeEdge,
};
use cbx_domain::{NativeDragData, NativeDragOutcome};
use cbx_platform::{
    AutofillTargetDriver, CaptureGate, ClipboardBackend, ClipboardWatchSubscription,
    ClipboardWriteReceipt, DesktopBackend, DisplayBackend, DragBackend, ForegroundWindowProbe,
    HotkeyRegistrationIssueCallback, HotkeySubscription, InputBackend, OrdinaryPasteDispatch,
    PasteShortcut, PlatformBackends, PlatformBundle, SelfWriteSuppressor, ShutdownFlushHook,
    ShutdownHookGuard, SystemBackend, TrayController, WindowFocusBackend, WindowFrameBackend,
};

struct MockState {
    caps: PlatformCapabilities,
    watch_mode: ClipboardWatchMode,
    foreground_app: Option<String>,
    own_focus_checks: Mutex<VecDeque<bool>>,
    foreground_checks: Mutex<VecDeque<bool>>,
    modifier_checks: Mutex<VecDeque<bool>>,
    input_facts: Mutex<VecDeque<CapabilitySet>>,
    confidential_clipboard: AtomicBool,
    clipboard_sequence: AtomicU64,
    mark_clipboard_during_paste_preparation: AtomicBool,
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
            input_facts: Mutex::new(VecDeque::new()),
            confidential_clipboard: AtomicBool::new(false),
            clipboard_sequence: AtomicU64::new(1),
            mark_clipboard_during_paste_preparation: AtomicBool::new(false),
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
    fn set_main_window_topmost(&self, _: bool) {}
    fn set_main_window_capture_protection(&self, _: bool) -> bool {
        false
    }
    fn bring_main_window_to_front(&self, _: bool) {}
    fn configure_custom_shadow_window(&self, _: i32, _: i32) {}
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
        Some(self.0.clipboard_sequence.load(Ordering::Acquire))
    }
    fn write_owned_confidential_text(
        &self,
        _: &str,
        expected: Option<u64>,
        _: &SelfWriteSuppressor,
    ) -> Result<ClipboardWriteReceipt, PlatformError> {
        let before = self.0.clipboard_sequence.load(Ordering::Acquire);
        if expected.is_some_and(|seq| seq != before) {
            return Err(PlatformError::clipboard(
                "mock clipboard changed".to_owned(),
            ));
        }
        self.0
            .clipboard_sequence
            .store(before + 1, Ordering::Release);
        self.0.record("write_clipboard");
        Ok(ClipboardWriteReceipt {
            sequence: before + 1,
            owner: 1,
        })
    }
    fn finish_confidential_write(
        &self,
        receipt: ClipboardWriteReceipt,
        _: Option<&cbx_domain::ClipboardWriteBatch>,
        _: &SelfWriteSuppressor,
    ) -> Result<bool, PlatformError> {
        if self.sequence_number() != Some(receipt.sequence) {
            return Ok(false);
        }
        self.0.clipboard_sequence.fetch_add(1, Ordering::AcqRel);
        self.0.record("clear_clipboard");
        Ok(true)
    }
    fn has_confidential_marker(&self) -> bool {
        self.0.confidential_clipboard.load(Ordering::Acquire)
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
        self.0.record("write_clipboard");
        Ok(())
    }
    fn clear(&self, _: &SelfWriteSuppressor) -> Result<(), PlatformError> {
        self.0.record("clear_clipboard");
        Ok(())
    }
    fn start_watcher(
        &self,
        _: CaptureGate,
        _: SelfWriteSuppressor,
        _: ForegroundWindowProbe,
        _: ClipboardEventHandler,
    ) -> Result<Box<dyn ClipboardWatchSubscription>, PlatformError> {
        Err(PlatformError::unsupported("mock".to_owned()))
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
    fn probe_sensitive_input(&self, _target: Option<ForegroundWindowToken>) -> CapabilitySet {
        self.0.record("probe_input");
        self.0
            .input_facts
            .lock()
            .ok()
            .and_then(|mut q| q.pop_front())
            .unwrap_or_else(|| {
                if self.0.caps.session.is_wayland() {
                    CapabilitySet::sensitive_input(
                        RuntimeCapabilityState::Unsupported,
                        InputCapabilitySource::WaylandTargetVerification,
                    )
                } else if self.0.caps.os_kind().is_macos() {
                    let state = if self.0.caps.accessibility_granted {
                        RuntimeCapabilityState::Supported
                    } else {
                        RuntimeCapabilityState::PermissionRequired
                    };
                    CapabilitySet::sensitive_input(state, InputCapabilitySource::MacOsAccessibility)
                } else {
                    CapabilitySet::sensitive_input(
                        RuntimeCapabilityState::Supported,
                        InputCapabilitySource::WindowsInputDesktop,
                    )
                }
            })
    }
    fn send_native_paste_with_shortcut(
        &self,
        shortcut: PasteShortcut,
        _target: Option<cbx_domain::ForegroundWindowToken>,
    ) -> Option<Result<(), PlatformError>> {
        self.0.record("paste");
        if let Ok(mut guard) = self.0.pastes.lock() {
            guard.push(shortcut);
        }
        Some(Ok(()))
    }
    fn send_native_ordinary_paste(
        &self,
        shortcut: PasteShortcut,
        target: Option<cbx_domain::ForegroundWindowToken>,
        dispatch: &OrdinaryPasteDispatch<'_>,
    ) -> Result<(), PlatformError> {
        if self
            .0
            .mark_clipboard_during_paste_preparation
            .load(Ordering::Acquire)
        {
            self.0.confidential_clipboard.store(true, Ordering::Release);
        }
        dispatch(&mut || {
            self.send_native_paste_with_shortcut(shortcut, target)
                .ok_or_else(|| PlatformError::unsupported("test native paste unavailable"))?
        })
    }
    fn send_native_key_tap(&self, key: SimulatedKey) -> Option<Result<(), PlatformError>> {
        self.0.record("key_tap");
        if let Ok(mut guard) = self.0.key_taps.lock() {
            guard.push(key);
        }
        Some(Ok(()))
    }
    fn register_global_hotkeys(
        &self,
        _: &cbx_platform_shared::GlobalHotkeySlots,
        _: Option<HotkeyEventKind>,
        _: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
        Err(PlatformError::unsupported("mock".to_owned()))
    }
}

impl DragBackend for MockBackend {
    fn start_native_drag(&self, _: &NativeDragData) -> NativeDragOutcome {
        NativeDragOutcome::Dropped
    }
}

impl DesktopBackend for MockBackend {
    fn create_tray(&self, _: &NativeTrayLabels) -> Result<Box<dyn TrayController>, PlatformError> {
        Err(PlatformError::unsupported("mock".to_owned()))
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
    fn trim_allocator_caches(&self) {}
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
fn live_permission_is_rechecked_before_target_restore_and_after_modifier_wait() {
    let state = MockState::new(PlatformCapabilities::macos_cocoa(true));
    let bundle = bundle_from(Arc::clone(&state));
    let target = Some(ForegroundWindowToken(99));
    let secret = cbx_domain::VaultEntry {
        id: cbx_domain::VaultEntryId(2),
        title: "Test account".to_owned(),
        username: "demo-user".to_owned(),
        password: "demo-password".to_owned(),
        login_url: String::new(),
        category: cbx_domain::VaultCategory::Common,
        totp_secret: String::new(),
        note: String::new(),
        auto_submit: false,
        pinyin_index: String::new(),
        updated_at_ms: 0,
    }
    .to_secret_detail();
    let action = cbx_domain::AutofillAction::PasswordOnly;
    let fact =
        |status| CapabilitySet::sensitive_input(status, InputCapabilitySource::MacOsAccessibility);
    let set_facts = |facts| {
        *state.input_facts.lock().expect("test input facts") = facts;
        state.events.lock().expect("test events").clear();
    };

    for blocked in [
        CapabilitySet::unprobed(),
        fact(RuntimeCapabilityState::Denied),
        fact(RuntimeCapabilityState::Failed),
        CapabilitySet::sensitive_input(
            RuntimeCapabilityState::Unsupported,
            InputCapabilitySource::WaylandTargetVerification,
        ),
    ] {
        set_facts(VecDeque::from([blocked]));
        assert!(
            bundle
                .autofill_secret(target, &secret, action, false)
                .is_err()
        );
        assert_eq!(*state.events.lock().expect("test events"), ["probe_input"]);
    }
    set_facts(VecDeque::new());
    assert!(
        bundle
            .autofill_secret(None, &secret, action, false)
            .is_err()
    );
    assert_eq!(*state.events.lock().expect("test events"), ["probe_input"]);

    let granted = fact(RuntimeCapabilityState::Supported);
    set_facts(VecDeque::from([granted; 4]));
    assert!(
        bundle
            .autofill_secret(target, &secret, action, false)
            .is_ok()
    );
    assert_eq!(state.pastes.lock().expect("test pastes").len(), 1);

    let revoked = fact(RuntimeCapabilityState::Denied);
    set_facts(VecDeque::from([granted, granted, granted, revoked]));
    *state.modifier_checks.lock().expect("test modifiers") = VecDeque::from([true, false]);
    assert!(
        bundle
            .autofill_secret(target, &secret, action, false)
            .is_err()
    );
    {
        let events = state.events.lock().expect("test events");
        let last_poll = events.iter().rposition(|event| event == "poll_modifiers");
        let last_probe = events.iter().rposition(|event| event == "probe_input");
        assert!(matches!((last_poll, last_probe), (Some(poll), Some(probe)) if poll < probe));
        assert!(events.iter().any(|event| event == "clear_clipboard"));
        assert!(!events.iter().any(|event| event == "paste"));
    }
    assert_eq!(state.pastes.lock().expect("test pastes").len(), 1);

    set_facts(VecDeque::from([granted; 4]));
    assert!(
        bundle
            .autofill_secret(target, &secret, action, false)
            .is_ok()
    );
    assert_eq!(state.pastes.lock().expect("test pastes").len(), 2);
}

#[test]
fn targeted_paste_cannot_fall_back_to_an_unverified_portal_send() {
    let state = MockState::new(
        PlatformCapabilities::linux_wayland(false, ClipboardWatchMode::Unavailable)
            .with_wayland_portal_auto_paste(true),
    );
    let bundle = bundle_from(Arc::clone(&state));
    let target = ForegroundWindowToken(77);
    let entered = std::cell::Cell::new(false);
    assert!(bundle.restore_and_paste(target).is_err());
    assert!(bundle.verify_and_paste(target).is_err());
    assert!(
        bundle
            .verify_and_paste_rapid(target, &|send| {
                entered.set(true);
                send()
            })
            .is_err()
    );
    assert!(!entered.get());
    assert!(state.pastes.lock().expect("test pastes").is_empty());

    bundle
        .simulate_paste_with_shortcut(PasteShortcut::PrimaryV)
        .expect("explicit portal paste");
    assert_eq!(
        *state.pastes.lock().expect("test pastes"),
        [PasteShortcut::PrimaryV]
    );
}

#[test]
fn ordinary_targetless_paste_attests_clipboard_again_after_backend_preparation() {
    let state = MockState::new(
        PlatformCapabilities::linux_wayland(false, ClipboardWatchMode::Unavailable)
            .with_wayland_portal_auto_paste(true),
    );
    let bundle = bundle_from(Arc::clone(&state));
    let shortcut = PasteShortcut::PrimaryV;

    state.confidential_clipboard.store(true, Ordering::Release);
    assert!(bundle.simulate_paste_with_shortcut(shortcut).is_err());

    // An external ordinary copy replaces the sensitive one without using the platform facade.
    state.confidential_clipboard.store(false, Ordering::Release);
    assert!(bundle.simulate_paste_with_shortcut(shortcut).is_ok());
    state.pastes.lock().expect("test pastes").clear();

    state
        .mark_clipboard_during_paste_preparation
        .store(true, Ordering::Release);
    assert!(bundle.simulate_paste_with_shortcut(shortcut).is_err());
    assert!(state.pastes.lock().expect("test pastes").is_empty());

    state
        .mark_clipboard_during_paste_preparation
        .store(false, Ordering::Release);
    state.confidential_clipboard.store(false, Ordering::Release);
    assert!(bundle.simulate_paste_with_shortcut(shortcut).is_ok());
    assert_eq!(*state.pastes.lock().expect("test pastes"), [shortcut]);
}

#[test]
fn queue_dispatch_rechecks_confidential_marker_after_ownership_wait() {
    let state = MockState::new(PlatformCapabilities::windows_desktop());
    let bundle = bundle_from(Arc::clone(&state));
    let result = bundle.verify_and_paste_rapid(ForegroundWindowToken(77), &|send| {
        state.confidential_clipboard.store(true, Ordering::Release);
        send()
    });
    assert!(state.confidential_clipboard.load(Ordering::Acquire));
    assert!(matches!(result, Err(PlatformError::PasteConfidential)));
    assert!(state.pastes.lock().expect("test pastes").is_empty());
}

#[test]
fn ordinary_targeted_paste_refuses_marked_clipboard_contents() {
    let state = MockState::new(PlatformCapabilities::windows_desktop());
    let bundle = bundle_from(Arc::clone(&state));
    let target = ForegroundWindowToken(77);
    state.confidential_clipboard.store(true, Ordering::Release);
    assert!(bundle.verify_and_paste(target).is_err());
    assert!(state.pastes.lock().expect("test pastes").is_empty());
    state.confidential_clipboard.store(false, Ordering::Release);
    assert!(bundle.verify_and_paste(target).is_ok());
    assert_eq!(
        *state.pastes.lock().expect("test pastes"),
        [PasteShortcut::PrimaryV]
    );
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
    assert_eq!(
        bundle.simulate_key_tap(SimulatedKey::Tab, Some(ForegroundWindowToken(99))),
        Ok(())
    );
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
        sec_bundle.simulate_key_tap(SimulatedKey::Enter, Some(ForegroundWindowToken(99))),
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
    assert_eq!(
        rdp_bundle.simulate_paste_for_foreground(Some(ForegroundWindowToken(99))),
        Ok(())
    );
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
            Err(PlatformError::unsupported(
                "vault autofill unavailable (Unsupported, WaylandTargetVerification); use the vault copy action to paste manually",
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
            assert_eq!(
                bundle.simulate_key_tap(key, Some(ForegroundWindowToken(99))),
                expected
            );

            let paste_state = MockState::new(caps.clone());
            if secure_input && let Ok(mut q) = paste_state.secure_input_checks.lock() {
                *q = VecDeque::from([true; 32]);
            }
            let paste_bundle = bundle_from(Arc::clone(&paste_state));
            assert_eq!(
                paste_bundle.simulate_paste_for_foreground(Some(ForegroundWindowToken(99))),
                expected
            );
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
        paste_bundle.simulate_paste_for_foreground(Some(ForegroundWindowToken(99))),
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
        key_bundle.simulate_key_tap(SimulatedKey::Tab, Some(ForegroundWindowToken(99))),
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

#[test]
fn counterexample_autofill_paste_and_key_tap_abort_if_target_changes_during_modifier_wait() {
    use cbx_domain::VaultSecretDetail;
    use cbx_platform::execute_secret_autofill;

    // RDP-style app yields an extra modifier wait. After focus verification and restore, the
    // target switches away before injection: `foreground_checks` consumed by restore/verify and
    // the final pre-injection recheck returns false.
    let mut rdp_state = MockState::new(PlatformCapabilities::windows_desktop());
    if let Some(m) = Arc::get_mut(&mut rdp_state) {
        m.foreground_app = Some("mstsc.exe".to_owned());
    }
    // The direct call re-verifies the target after the extra modifier wait: false aborts.
    if let Ok(mut q) = rdp_state.foreground_checks.lock() {
        *q = VecDeque::from([false]);
    }
    let bundle = bundle_from(Arc::clone(&rdp_state));
    let err = bundle.simulate_paste_for_foreground(Some(ForegroundWindowToken(77)));
    assert!(
        matches!(err, Err(PlatformError::Window(_))),
        "paste must abort when target is no longer foreground after modifier wait, got {err:?}"
    );
    assert!(
        rdp_state
            .pastes
            .lock()
            .map(|g| g.is_empty())
            .unwrap_or(false),
        "no paste chord may be injected into the wrong window"
    );

    // Same for a synthetic key tap (Tab/Enter) with a known target.
    let tap_state = MockState::new(PlatformCapabilities::windows_desktop());
    if let Ok(mut q) = tap_state.foreground_checks.lock() {
        *q = VecDeque::from([false]);
    }
    let tap_bundle = bundle_from(Arc::clone(&tap_state));
    let err = tap_bundle.simulate_key_tap(SimulatedKey::Tab, Some(ForegroundWindowToken(78)));
    assert!(
        matches!(err, Err(PlatformError::Window(_))),
        "key tap must abort when target lost foreground, got {err:?}"
    );
    assert!(
        tap_state
            .key_taps
            .lock()
            .map(|g| g.is_empty())
            .unwrap_or(false),
        "no key tap may be injected into the wrong window"
    );

    // Control: when target stays foreground the same calls succeed and inject exactly once.
    let ok_state = MockState::new(PlatformCapabilities::windows_desktop());
    if let Ok(mut q) = ok_state.foreground_checks.lock() {
        *q = VecDeque::from([true; 8]);
    }
    let ok_bundle = bundle_from(Arc::clone(&ok_state));
    assert_eq!(
        ok_bundle.simulate_paste_for_foreground(Some(ForegroundWindowToken(79))),
        Ok(())
    );
    assert_eq!(
        ok_bundle.simulate_key_tap(SimulatedKey::Tab, Some(ForegroundWindowToken(79))),
        Ok(())
    );

    // Full autofill orchestration: when target switches during the 85ms sleep before Tab, the
    // guard must abort before injecting the password paste.
    let mut full_state = MockState::new(PlatformCapabilities::windows_desktop());
    if let Some(m) = Arc::get_mut(&mut full_state) {
        m.foreground_app = Some("mstsc.exe".to_owned());
    }
    // Checks consumed: restore_and_verify (2 true), username paste recheck (1 true), after 35ms
    // verify_target_still_focused (1 true), then target lost before Tab recheck (false).
    if let Ok(mut q) = full_state.foreground_checks.lock() {
        *q = VecDeque::from([true, true, true, true, false]);
    }
    let full_bundle = bundle_from(Arc::clone(&full_state));
    let secret = VaultSecretDetail {
        id: cbx_domain::VaultEntryId(1),
        title: "Example".to_owned(),
        username: "user@example.com".to_owned(),
        password: "s3cr3t-password".to_owned(),
        login_url: String::new(),
        category: cbx_domain::VaultCategory::Common,
        totp_secret: String::new(),
        note: String::new(),
        auto_submit: false,
    };
    let res = execute_secret_autofill(
        &full_bundle,
        &full_bundle.suppressor,
        Some(ForegroundWindowToken(80)),
        &secret,
        cbx_domain::AutofillAction::FullSequence,
        true,
    );
    assert!(
        res.is_err(),
        "full autofill must abort when target changes before Tab/password paste"
    );
    assert!(
        full_state
            .pastes
            .lock()
            .map(|g| g.len() <= 1)
            .unwrap_or(false),
        "password must never be pasted after target switch"
    );
}
