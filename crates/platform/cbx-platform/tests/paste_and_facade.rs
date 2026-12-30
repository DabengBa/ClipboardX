//! Integration tests for `PlatformBundle` two-stage paste orchestration, UAC/Secure-Input
//! gating, terminal paste shortcut routing, quirk hot-reload, and facade delegation.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cbx_domain::{
    ActiveWindowInfo, ClipboardEventHandler, ClipboardPayload, ClipboardWatchMode,
    ClipboardWriteBatch, DEFAULT_COLOR_PICKER_GRID_RADIUS, ForegroundWindowToken, HotkeyEventKind,
    HoverPopupPlacement, NativeTrayLabels, PlatformCapabilities, PlatformError, RgbColor,
    ScreenPixelGrid, ScreenPoint, ScreenRect, SimulatedKey, WindowResizeEdge,
};
use cbx_domain::{NativeDragBadgeVisual, NativeDragData, NativeDragOutcome};
use cbx_platform::{
    CaptureGate, ClipboardBackend, ClipboardWatchSubscription, DesktopBackend, DisplayBackend,
    DragBackend, ForegroundWindowProbe, HotkeyRegistrationIssueCallback, HotkeySubscription,
    InputBackend, PasteShortcut, PasteTiming, PlatformBackends, PlatformBundle,
    SelfWriteSuppressor, ShutdownFlushHook, ShutdownHookGuard, SystemBackend, TrayController,
    WindowFocusBackend, WindowFrameBackend, clamp_color_picker_grid_radius,
};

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
    modifiers: std::sync::atomic::AtomicBool,
    modifier_aware_paste: bool,
    conflicting_modifiers: std::sync::atomic::AtomicBool,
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
            modifiers: std::sync::atomic::AtomicBool::new(false),
            modifier_aware_paste: false,
            conflicting_modifiers: std::sync::atomic::AtomicBool::new(false),
            paste_calls: AtomicUsize::new(0),
            ctrl_shift_paste_calls: AtomicUsize::new(0),
            events: Mutex::new(Vec::new()),
        })
    }
}

struct MockAll(Arc<SharedMockState>);

impl WindowFrameBackend for MockAll {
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
        Err(PlatformError::unsupported("mock".to_owned()))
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
        self.0.modifiers.load(Ordering::Acquire)
    }
    fn supports_modifier_aware_paste(&self) -> bool {
        self.0.modifier_aware_paste
    }
    fn has_conflicting_modifiers_held(&self, _shortcut: PasteShortcut) -> bool {
        if self.0.modifier_aware_paste {
            self.0.conflicting_modifiers.load(Ordering::Acquire)
        } else {
            self.are_any_modifiers_held()
        }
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
        _target: Option<cbx_domain::ForegroundWindowToken>,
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
    fn register_global_hotkeys(
        &self,
        _: &cbx_platform_shared::GlobalHotkeySlots,
        _: Option<HotkeyEventKind>,
        _: HotkeyRegistrationIssueCallback,
    ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
        Err(PlatformError::unsupported("mock".to_owned()))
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
    fn create_tray(&self, _: &NativeTrayLabels) -> Result<Box<dyn TrayController>, PlatformError> {
        Err(PlatformError::unsupported("mock".to_owned()))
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

fn make_bundle(state: Arc<SharedMockState>) -> PlatformBundle {
    let m = Arc::new(MockAll(state));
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
fn queue_and_tokenless_dispatch_require_physical_release() {
    let state = SharedMockState::new(PlatformCapabilities::macos_cocoa(true), [true; 20]);
    let bundle = make_bundle(Arc::clone(&state));
    let target = ForegroundWindowToken(90);
    state.modifiers.store(true, Ordering::Release);
    assert!(matches!(
        bundle.verify_and_paste_rapid(target, &|send| send()),
        Err(PlatformError::ModifiersHeld)
    ));
    assert!(matches!(
        bundle.simulate_paste_with_shortcut(PasteShortcut::PrimaryV),
        Err(PlatformError::ModifiersHeld)
    ));
    state.modifiers.store(false, Ordering::Release);
    assert!(
        bundle
            .verify_and_paste_rapid(target, &|send| {
                state.modifiers.store(true, Ordering::Release);
                send()
            })
            .is_err()
    );
    assert_eq!(state.paste_calls.load(Ordering::Acquire), 0);
    state.modifiers.store(false, Ordering::Release);
    bundle
        .verify_and_paste_rapid(target, &|send| send())
        .expect("released chord");
    assert_eq!(state.paste_calls.load(Ordering::Acquire), 1);
}

#[test]
fn foreground_lost_while_dispatching_never_receives_the_shortcut() {
    let state = SharedMockState::new(PlatformCapabilities::macos_cocoa(true), [true; 20]);
    let bundle = make_bundle(Arc::clone(&state));
    let entered = std::cell::Cell::new(false);
    let result = bundle.verify_and_paste_rapid(ForegroundWindowToken(90), &|send| {
        entered.set(true);
        state
            .foreground_checks
            .lock()
            .expect("foreground trace")
            .clear();
        send()
    });
    assert!(entered.get());
    assert!(result.is_err());
    assert_eq!(state.paste_calls.load(Ordering::Acquire), 0);
}

#[test]
fn held_modifiers_never_dispatch_after_timeout_or_repress() {
    for held_at_start in [true, false] {
        let state =
            SharedMockState::new(PlatformCapabilities::macos_cocoa(true), [true, true, true]);
        let bundle = make_bundle(Arc::clone(&state));
        let mut timing = fast_timing();
        timing.modifier_max_wait = Duration::ZERO;
        let mut held = held_at_start;
        let result = bundle.verify_and_paste_with_timing(ForegroundWindowToken(90), timing, || {
            let sample = held;
            held = true;
            sample
        });
        assert_eq!(state.paste_calls.load(Ordering::Acquire), 0);
        assert!(result.is_err());
    }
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

    let mut wayland_caps =
        PlatformCapabilities::linux_wayland(false, ClipboardWatchMode::WaylandDataControlPolling);
    wayland_caps.auto_paste = true;
    let wayland_state = SharedMockState::new(wayland_caps, []);
    let wayland_bundle = make_bundle(Arc::clone(&wayland_state));
    assert!(matches!(
        wayland_bundle.verify_and_paste_with_timing(
            ForegroundWindowToken(91),
            fast_timing(),
            || false
        ),
        Err(PlatformError::Window(_))
    ));
    assert_eq!(wayland_state.paste_calls.load(Ordering::Acquire), 0);
    wayland_bundle
        .simulate_paste_with_shortcut(PasteShortcut::PrimaryV)
        .expect("explicit portal paste");
    assert_eq!(wayland_state.paste_calls.load(Ordering::Acquire), 1);
    assert_eq!(wayland_bundle.read_clipboard_batch_snapshot(), Ok(None));
    let batch = ClipboardWriteBatch::primary_only(ClipboardPayload::Text {
        plain: "ok".to_owned(),
    });
    assert_eq!(wayland_bundle.write_clipboard_batch(&batch), Ok(()));
}

#[test]
fn own_focus_release_quirk_reload_focus_bounce_and_facade_delegates_work() -> std::io::Result<()> {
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
        stuck_bundle
            .verify_and_paste_with_timing(ForegroundWindowToken(51), short_timeout, || false,),
        Err(PlatformError::window(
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
    assert!(office_bundle.clipboard_read_backoff_for_foreground() >= Duration::from_millis(100));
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

#[test]
fn own_focus_paste_rule_resolution_uses_pre_panel_fallback_app() {
    use cbx_domain::{AppPasteFormatMode, AppPasteRule};

    let rule = AppPasteRule::new("notepad");
    let mut rule = rule;
    rule.format_mode = AppPasteFormatMode::ForcePlainText;
    let rules = vec![rule];

    // Panel/worker currently owns foreground: query_active_window_info reports ClipboardX itself.
    let mut own_state =
        SharedMockState::new(PlatformCapabilities::windows_desktop(), [true, true, true]);
    if let Some(mut_ref) = Arc::get_mut(&mut own_state) {
        mut_ref.foreground_app = Some("clipboardx".to_owned());
        mut_ref.own_focus_checks = Mutex::new(VecDeque::from([true]));
    }
    let own_bundle = make_bundle(Arc::clone(&own_state));
    assert_eq!(
        own_bundle.resolve_foreground_app_paste_format(&rules, Some("notepad")),
        AppPasteFormatMode::ForcePlainText,
        "pre-panel target must drive the per-app rule while ClipboardX owns the foreground"
    );

    // External foreground (panel not focused): live query wins.
    let mut ext_state =
        SharedMockState::new(PlatformCapabilities::windows_desktop(), [true, true, true]);
    if let Some(mut_ref) = Arc::get_mut(&mut ext_state) {
        mut_ref.foreground_app = Some("notepad".to_owned());
        mut_ref.own_focus_checks = Mutex::new(VecDeque::from([false]));
    }
    let ext_bundle = make_bundle(Arc::clone(&ext_state));
    assert_eq!(
        ext_bundle.resolve_foreground_app_paste_format(&rules, Some("other-app")),
        AppPasteFormatMode::ForcePlainText
    );
}

#[test]
fn counterexample_modifier_aware_backend_pastes_immediately_with_ctrl_held_and_handles_conflict() {
    let mut state = SharedMockState::new(PlatformCapabilities::windows_desktop(), [true; 20]);
    if let Some(mut_ref) = Arc::get_mut(&mut state) {
        mut_ref.modifier_aware_paste = true;
    }
    let bundle = make_bundle(Arc::clone(&state));
    let target = ForegroundWindowToken(77);

    // 1. Holding `Ctrl` while triggering `Ctrl+1..5` (zero conflicting modifiers for PrimaryV):
    //    must dispatch immediately without waiting for modifier release or returning ModifiersHeld.
    state.modifiers.store(true, Ordering::Release);
    state.conflicting_modifiers.store(false, Ordering::Release);
    let started = std::time::Instant::now();
    bundle
        .verify_and_paste_with_timing(target, PasteTiming::DEFAULT, || {
            state.modifiers.load(Ordering::Acquire)
        })
        .expect("Ctrl-held paste must succeed immediately on modifier-aware backend");
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "non-conflicting held Ctrl must not incur full modifier wait: {:?}",
        started.elapsed()
    );
    assert_eq!(state.paste_calls.load(Ordering::Acquire), 1);

    state.conflicting_modifiers.store(true, Ordering::Release);
    assert_eq!(
        bundle.verify_and_paste_with_timing(target, fast_timing(), || true),
        Err(PlatformError::ModifiersHeld)
    );
    assert_eq!(
        bundle.simulate_paste_with_shortcut(PasteShortcut::PrimaryV),
        Err(PlatformError::ModifiersHeld)
    );
    for targeted in [false, true] {
        state.conflicting_modifiers.store(false, Ordering::Release);
        let inject = |send: &mut dyn FnMut() -> Result<(), PlatformError>| {
            state.conflicting_modifiers.store(true, Ordering::Release);
            send()
        };
        let result = if targeted {
            bundle.verify_and_paste_rapid(target, &inject)
        } else {
            bundle.simulate_paste_with_shortcut_guarded(PasteShortcut::PrimaryV, &inject)
        };
        assert_eq!(result, Err(PlatformError::ModifiersHeld));
    }
    assert_eq!(state.paste_calls.load(Ordering::Acquire), 1);
}

#[test]
fn facade_releases_only_the_acquired_transition_on_paint_cancel_and_early_return() {
    #[derive(Default)]
    struct Frame {
        starts: AtomicUsize,
        finishes: Mutex<Vec<(u64, bool)>>,
    }
    impl WindowFrameBackend for Frame {
        fn begin_atomic_window_transition(
            &self,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            flush: bool,
        ) -> Option<u64> {
            assert_eq!((x, y, width, height), (20, 30, 640, 480));
            let id = self.starts.fetch_add(1, Ordering::SeqCst) as u64;
            flush.then_some(id)
        }
        fn finish_atomic_window_transition(&self, token: u64, painted: bool) {
            self.finishes
                .lock()
                .expect("finish log")
                .push((token, painted));
        }
    }
    let mut bundle = make_bundle(SharedMockState::new(
        PlatformCapabilities::windows_desktop(),
        [true; 3],
    ));
    let enter = |bundle: &PlatformBundle, flush| {
        bundle.enter_atomic_window_transition(20, 30, 640, 480, flush)
    };
    assert!(!enter(&bundle, true).is_active());
    let frame = Arc::new(Frame::default());
    bundle.window_frame = frame.clone();
    enter(&bundle, false).finish_after_paint();
    let cancelled = enter(&bundle, true);
    let painted = enter(&bundle, true);
    assert!(painted.is_active());
    drop(cancelled);
    painted.finish_after_paint();
    let stop = || -> Option<()> {
        let _guard = enter(&bundle, true);
        None
    };
    assert_eq!(stop(), None);
    let last = enter(&bundle, true);
    drop(bundle);
    drop(last);
    assert_eq!(frame.starts.load(Ordering::SeqCst), 5);
    assert_eq!(
        *frame.finishes.lock().expect("finish log"),
        [(1, false), (2, true), (3, false), (4, false)]
    );
}
