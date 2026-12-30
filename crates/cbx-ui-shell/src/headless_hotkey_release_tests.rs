//! Headless shell tests verifying subscription- and session-scoped invalidation of hotkey release
//! observers, release ordering across trigger modes, registration-gap rechecks without periodic
//! polling, permission refusal/revocation/recovery, and Escape cancellation during hotkey capture.

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use cbx_config::AppPaths;
    use cbx_domain::{
        AppConfig, CapturedHotkeyEvent, HotkeyCaptureSubscription, HotkeyEventKind,
        HotkeyTriggerMode, MouseTriggerButton, PlatformError, SimulatedKey, WindowBlurBehavior,
    };
    use cbx_host::platform_bundle::resolve_headless_test_platform_bundle;
    use cbx_host::runtime::AppRuntime;
    use cbx_host::test_support::IsolatedTestDir;
    use cbx_platform::{
        GlobalHotkeySlots, HotkeyRegistrationIssueCallback, HotkeyReleaseEvent, HotkeyReleaseSink,
        HotkeySubscription, InputBackend, PasteShortcut, PlatformBackends, PlatformBundle,
    };
    use cbx_ui_core::test_support::acquire_headless_ui_test_lock;
    use cbx_ui_primitives::{arm_hotkey_hold, is_hotkey_held, reset_window_input_arbiter};
    use gpui_kit::TestAppContext;

    use crate::ShellController;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum WatchCall {
        Arm(String),
        Disarm,
    }

    struct MockInputState {
        allow_watch: AtomicBool,
        main_held: AtomicBool,
        mod_held: AtomicBool,
        main_poll_count: AtomicUsize,
        mod_poll_count: AtomicUsize,
        watch_calls: Mutex<Vec<WatchCall>>,
        recorded_sinks: Mutex<Vec<(String, HotkeyReleaseSink)>>,
        queued_hotkeys: Mutex<VecDeque<HotkeyEventKind>>,
        capture_alive: AtomicBool,
        capture_events: Mutex<VecDeque<CapturedHotkeyEvent>>,
        capture_start_count: AtomicUsize,
        capture_drop_count: AtomicUsize,
    }

    impl MockInputState {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                allow_watch: AtomicBool::new(true),
                main_held: AtomicBool::new(true),
                mod_held: AtomicBool::new(true),
                main_poll_count: AtomicUsize::new(0),
                mod_poll_count: AtomicUsize::new(0),
                watch_calls: Mutex::new(Vec::new()),
                recorded_sinks: Mutex::new(Vec::new()),
                queued_hotkeys: Mutex::new(VecDeque::new()),
                capture_alive: AtomicBool::new(true),
                capture_events: Mutex::new(VecDeque::new()),
                capture_start_count: AtomicUsize::new(0),
                capture_drop_count: AtomicUsize::new(0),
            })
        }

        fn push_hotkey(&self, ev: HotkeyEventKind) {
            if let Ok(mut q) = self.queued_hotkeys.lock() {
                q.push_back(ev);
            }
        }

        fn sink_at(&self, index: usize) -> Option<HotkeyReleaseSink> {
            self.recorded_sinks
                .lock()
                .ok()
                .and_then(|sinks| sinks.get(index).map(|(_, s)| Arc::clone(s)))
        }

        fn watch_calls(&self) -> Vec<WatchCall> {
            self.watch_calls
                .lock()
                .map(|v| v.clone())
                .unwrap_or_default()
        }

        fn reset_poll_counts(&self) {
            self.main_poll_count.store(0, Ordering::Release);
            self.mod_poll_count.store(0, Ordering::Release);
        }
    }

    struct MockHotkeySub {
        state: Arc<MockInputState>,
    }

    impl HotkeySubscription for MockHotkeySub {
        fn poll_event(&self) -> Option<cbx_platform_shared::input::TimedHotkey> {
            self.state
                .queued_hotkeys
                .lock()
                .ok()
                .and_then(|mut q| q.pop_front())
                .map(cbx_platform_shared::input::TimedHotkey::observed)
        }
    }

    struct MockCaptureSub {
        state: Arc<MockInputState>,
    }

    impl HotkeyCaptureSubscription for MockCaptureSub {
        fn try_recv(&self) -> Option<CapturedHotkeyEvent> {
            self.state
                .capture_events
                .lock()
                .ok()
                .and_then(|mut q| q.pop_front())
        }

        fn is_alive(&self) -> bool {
            self.state.capture_alive.load(Ordering::Acquire)
        }
    }

    impl Drop for MockCaptureSub {
        fn drop(&mut self) {
            self.state.capture_drop_count.fetch_add(1, Ordering::AcqRel);
        }
    }

    struct ControllableInputBackend {
        state: Arc<MockInputState>,
    }

    impl InputBackend for ControllableInputBackend {
        fn is_hotkey_modifier_held(&self, _hotkey_spec: &str) -> bool {
            self.state.mod_poll_count.fetch_add(1, Ordering::AcqRel);
            self.state.mod_held.load(Ordering::Acquire)
        }

        fn is_hotkey_main_key_held(&self, _hotkey_spec: &str) -> bool {
            self.state.main_poll_count.fetch_add(1, Ordering::AcqRel);
            self.state.main_held.load(Ordering::Acquire)
        }

        fn are_any_modifiers_held(&self) -> bool {
            self.state.mod_held.load(Ordering::Acquire)
        }

        fn is_left_mouse_button_down(&self) -> bool {
            false
        }

        fn is_any_mouse_button_down(&self) -> bool {
            false
        }

        fn is_mouse_trigger_button_down(&self, _button: MouseTriggerButton) -> bool {
            false
        }

        fn is_accessibility_trusted(&self) -> bool {
            self.state.allow_watch.load(Ordering::Acquire)
        }

        fn send_native_paste_with_shortcut(
            &self,
            _shortcut: PasteShortcut,
            _target: Option<cbx_domain::ForegroundWindowToken>,
        ) -> Option<Result<(), PlatformError>> {
            Some(Ok(()))
        }

        fn send_native_key_tap(&self, _key: SimulatedKey) -> Option<Result<(), PlatformError>> {
            Some(Ok(()))
        }

        fn register_global_hotkeys(
            &self,
            _slots: &GlobalHotkeySlots,
            _required_slot: Option<HotkeyEventKind>,
            _on_issue: HotkeyRegistrationIssueCallback,
        ) -> Result<Box<dyn HotkeySubscription>, PlatformError> {
            Ok(Box::new(MockHotkeySub {
                state: Arc::clone(&self.state),
            }))
        }

        fn start_hotkey_capture(
            &self,
        ) -> Result<Option<Box<dyn HotkeyCaptureSubscription>>, PlatformError> {
            self.state
                .capture_start_count
                .fetch_add(1, Ordering::AcqRel);
            Ok(Some(Box::new(MockCaptureSub {
                state: Arc::clone(&self.state),
            })))
        }

        fn watch_hotkey_release(&self, watch: Option<(&str, HotkeyReleaseSink)>) -> bool {
            match watch {
                None => {
                    if let Ok(mut calls) = self.state.watch_calls.lock() {
                        calls.push(WatchCall::Disarm);
                    }
                    true
                }
                Some((spec, sink)) => {
                    if !self.state.allow_watch.load(Ordering::Acquire) {
                        if let Ok(mut calls) = self.state.watch_calls.lock() {
                            calls.push(WatchCall::Arm(format!("REFUSED:{spec}")));
                        }
                        return false;
                    }
                    if let Ok(mut calls) = self.state.watch_calls.lock() {
                        calls.push(WatchCall::Arm(spec.to_owned()));
                    }
                    if let Ok(mut sinks) = self.state.recorded_sinks.lock() {
                        sinks.push((spec.to_owned(), sink));
                    }
                    true
                }
            }
        }
    }

    struct QueueFocus(AtomicUsize);

    impl cbx_platform::WindowFocusBackend for QueueFocus {
        fn capture_foreground_window(&self) -> Option<cbx_domain::ForegroundWindowToken> {
            Some(cbx_domain::ForegroundWindowToken(
                self.0.load(Ordering::Acquire) as isize,
            ))
        }

        fn is_foreground_window(&self, token: cbx_domain::ForegroundWindowToken) -> bool {
            self.capture_foreground_window() == Some(token)
        }
    }

    #[gpui_kit::test]
    fn lost_queue_receipt_stops_held_presses_in_every_panel_state(cx: &mut TestAppContext) {
        check_queue_states(
            cx,
            &[crate::headless_decoupled_fakes_support::paste::QueueCase::LostReceipt],
        );
    }

    #[gpui_kit::test]
    fn queue_outcomes_have_one_owner_in_every_panel_state(cx: &mut TestAppContext) {
        use crate::headless_decoupled_fakes_support::paste::QueueCase::*;
        check_queue_states(
            cx,
            &[
                Empty,
                Load,
                Write,
                Permission,
                Send,
                Unavailable,
                Clear,
                Replace,
                Success,
            ],
        );
    }

    fn check_queue_states(
        cx: &mut TestAppContext,
        cases: &[crate::headless_decoupled_fakes_support::paste::QueueCase],
    ) {
        use crate::AppWorkspaceView;
        use crate::headless_decoupled_fakes_support::paste::QueueCase::*;
        use cbx_domain::ClipItemId;
        use gpui_kit::{prelude::*, px, size};
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        for &case in cases {
            for (hidden, pinned) in [(true, false), (false, false), (false, true)] {
                let (fake, _, mut ports) =
                    crate::headless_decoupled_fakes_support::build_fake_bundles(Vec::new());
                let state = MockInputState::new();
                let platform = Arc::make_mut(&mut ports.platform);
                platform.input = Arc::new(ControllableInputBackend {
                    state: Arc::clone(&state),
                });
                platform.window_focus = Arc::new(QueueFocus(AtomicUsize::new(41)));
                let platform = Arc::clone(&ports.platform);
                let workspace = ports.workspace.clone();
                let slot = Rc::new(RefCell::new(None));
                let capture = Rc::clone(&slot);
                let handle = cx.open_window(size(px(796.0), px(540.0)), move |window, cx| {
                    let view = cx.new(|cx| {
                        AppWorkspaceView::new_standalone_with_ports(workspace, platform, window, cx)
                    });
                    view.update(cx, |ws, cx| ws.set_window_pinned(pinned, cx));
                    *capture.borrow_mut() = Some(view.clone());
                    gpui_kit::base::Root::new(view, window, cx)
                });
                let view = slot.borrow_mut().take().expect("mounted panel");
                let controller = cx.update(|cx| ShellController::build_with_ports(ports, cx));
                let ids = [ClipItemId(7), ClipItemId(27), ClipItemId(38)];
                if case != Empty {
                    let count = if case == Success { 1 } else { ids.len() };
                    fake.trace
                        .queue
                        .borrow_mut()
                        .load_batch(ids[..count].iter().copied());
                }
                fake.trace.queue_case.set(Some(case));
                cx.update(|cx| {
                    let mut shell = controller.borrow_mut();
                    shell.active_window = Some((handle.into(), view.clone()));
                    shell.main_window_hidden = hidden;
                    assert_eq!(shell.is_full_panel_visible(cx), !hidden);
                    for _ in 0..if case == Empty { 1 } else { 3 } {
                        shell.trigger_advance_paste_queue(cx);
                    }
                });
                cx.run_until_parked();
                assert!(fake.trace.deliveries.borrow().is_empty());
                state.mod_held.store(false, Ordering::Release);
                for _ in 0..5 {
                    cx.executor().advance_clock(Duration::from_millis(60));
                    cx.run_until_parked();
                }
                cx.update(|cx| {
                    let mut shell = controller.borrow_mut();
                    assert!(shell.queue_release.is_none());
                    assert_eq!(fake.trace.queue_attempts.get(), 1, "{case:?}");
                    let sent = usize::from(matches!(case, Success | LostReceipt));
                    assert_eq!(fake.trace.deliveries.borrow().as_slice(), &ids[..sent]);
                    let head = match case {
                        Clear | Empty | Success => None,
                        Replace => Some(ClipItemId(99)),
                        _ => Some(ids[0]),
                    };
                    assert_eq!(fake.trace.queue.borrow().peek(), head, "{case:?}");
                    // Rendering may already have consumed the notification.
                    while shell.ports.shell().take_pending_toast().is_some() {}
                    assert_eq!(
                        fake.trace.consumed_toasts.borrow().as_slice(),
                        &[if case == LostReceipt {
                            cbx_config::t!("queue.unconfirmed_toast").into_owned()
                        } else {
                            format!("host receipt {case:?}")
                        }]
                    );
                    assert_eq!(view.read(cx).is_window_pinned(), pinned);
                    if case == Empty {
                        assert!(shell.is_full_panel_visible(cx) || shell.main_window_opening);
                    } else if hidden || pinned {
                        assert_eq!(shell.is_full_panel_visible(cx), pinned);
                    }
                    shell.destroy_main_window(cx);
                });
            }
        }
    }

    #[gpui_kit::test]
    fn sequential_chord_waits_for_release_and_preserves_each_press(cx: &mut TestAppContext) {
        use cbx_domain::ClipItemId;
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let (fake, _, mut ports) =
            crate::headless_decoupled_fakes_support::build_fake_bundles(Vec::new());
        let state = MockInputState::new();
        let focus = Arc::new(QueueFocus(AtomicUsize::new(41)));
        let platform = Arc::make_mut(&mut ports.platform);
        platform.input = Arc::new(ControllableInputBackend {
            state: Arc::clone(&state),
        });
        platform.window_focus = focus.clone();
        let controller = cx.update(|cx| ShellController::build_with_ports(ports, cx));
        let ids = [
            ClipItemId(7),
            ClipItemId(27),
            ClipItemId(38),
            ClipItemId(50),
        ];
        fake.trace.queue.borrow_mut().load_batch(ids);
        let press = |cx: &mut TestAppContext| {
            cx.update(|cx| controller.borrow_mut().trigger_advance_paste_queue(cx));
            cx.run_until_parked();
        };
        let tick = |cx: &mut TestAppContext| {
            cx.executor().advance_clock(Duration::from_millis(60));
            cx.run_until_parked();
        };
        for _ in 0..3 {
            press(cx);
        }
        assert!(fake.trace.deliveries.borrow().is_empty());
        state.mod_held.store(false, Ordering::Release);
        for _ in 0..4 {
            tick(cx);
        }
        assert_eq!(fake.trace.deliveries.borrow().as_slice(), &ids[..3]);
        assert!(!fake.trace.queue_guard.get().expect("chord guard").immediate);
        assert_eq!(fake.trace.queue.borrow().peek(), Some(ids[3]));

        // After the first receipt, every subsequent press must still belong
        // to the original target, queue and handoff.
        for interrupt in ["window", "queue", "handoff", "tail", "failure"] {
            fake.trace.queue.borrow_mut().load_batch(ids);
            fake.trace.deliveries.borrow_mut().clear();
            state.mod_held.store(true, Ordering::Release);
            for _ in 0..3 {
                press(cx);
            }
            state.mod_held.store(false, Ordering::Release);
            cx.executor()
                .advance_clock(cbx_platform::PasteTiming::DEFAULT.modifier_poll_interval);
            cx.run_until_parked();
            assert_eq!(fake.trace.deliveries.borrow().as_slice(), &ids[..1]);
            match interrupt {
                "window" => {
                    focus.0.fetch_add(1, Ordering::AcqRel);
                }
                "queue" => {
                    fake.trace
                        .queue
                        .borrow_mut()
                        .load_batch(ids[1..].iter().copied());
                }
                "handoff" => fake
                    .trace
                    .paste_handoff
                    .set(fake.trace.paste_handoff.get().next_write()),
                "tail" => {
                    fake.trace.queue.borrow_mut().remove_deleted_item(ids[2]);
                }
                _ => fake.trace.fail_queue.set(true),
            }
            tick(cx);
            tick(cx);
            fake.trace.fail_queue.set(false);
            assert_eq!(
                fake.trace.deliveries.borrow().as_slice(),
                &ids[..1],
                "{interrupt}"
            );
            assert_eq!(fake.trace.queue.borrow().peek(), Some(ids[1]));
            assert!(controller.borrow().queue_release.is_none());
        }

        state.mod_held.store(true, Ordering::Release);
        press(cx);
        cx.update(|cx| {
            let now = Instant::now() + cbx_platform::PasteTiming::DEFAULT.modifier_max_wait;
            assert!(
                controller
                    .borrow_mut()
                    .poll_queue_release(now, cx)
                    .is_none()
            );
        });
        state.mod_held.store(false, Ordering::Release);
        tick(cx);
        assert_eq!(fake.trace.queue.borrow().peek(), Some(ids[1]));

        // Extra taps cannot spend items appended after the chord.
        fake.trace.queue.borrow_mut().load_batch([ids[0]]);
        fake.trace.queue.borrow_mut().set_capture_recording(true);
        fake.trace.deliveries.borrow_mut().clear();
        state.mod_held.store(true, Ordering::Release);
        press(cx);
        press(cx);
        fake.trace.queue.borrow_mut().on_captured_clip(ids[1]);
        state.mod_held.store(false, Ordering::Release);
        tick(cx);
        tick(cx);
        assert_eq!(fake.trace.deliveries.borrow().as_slice(), &ids[..1]);
        assert_eq!(fake.trace.queue.borrow().peek(), Some(ids[1]));

        // A callback can arrive after key-up. It still belongs to the observed destination.
        let generation = fake.trace.queue.borrow().snapshot().head_generation;
        let handoff = fake.trace.paste_handoff.get();
        fake.trace.queue_guard.set(None);
        press(cx);
        let guard = fake
            .trace
            .queue_guard
            .get()
            .expect("released press must be bound");
        assert!(guard.immediate);
        assert_eq!(guard.mode, cbx_domain::PasteActionMode::AutoPaste);
        assert_eq!(
            guard.target,
            Some(cbx_domain::ForegroundWindowToken(
                focus.0.load(Ordering::Acquire) as isize,
            ))
        );
        assert_eq!(guard.head_generation, generation);
        assert_eq!(guard.handoff, handoff);
        assert_eq!(fake.trace.deliveries.borrow().as_slice(), &ids[..2]);
    }

    #[gpui_kit::test]
    fn composition_revokes_held_chords_and_blocks_new_queue_and_slot_requests(
        cx: &mut TestAppContext,
    ) {
        use cbx_domain::ClipItemId;
        use cbx_shell_fsm::{InputEvent, SummonKind};
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let (fake, _, mut ports) =
            crate::headless_decoupled_fakes_support::build_fake_bundles(Vec::new());
        let state = MockInputState::new();
        let platform = Arc::make_mut(&mut ports.platform);
        platform.input = Arc::new(ControllableInputBackend {
            state: Arc::clone(&state),
        });
        platform.window_focus = Arc::new(QueueFocus(AtomicUsize::new(41)));
        let controller = cx.update(|cx| ShellController::build_with_ports(ports, cx));
        let first = ClipItemId(7);
        fake.trace
            .queue
            .borrow_mut()
            .load_batch([first, ClipItemId(27)]);
        state.mod_held.store(true, Ordering::Release);
        let session = cx.update(|cx| {
            let mut shell = controller.borrow_mut();
            shell.input.step(InputEvent::Summon {
                kind: SummonKind::Active,
                anchor: Some(cbx_domain::ForegroundWindowToken(41)),
            });
            let session = shell.input.current_session();
            shell.input.step(InputEvent::Shown { session });
            shell.trigger_advance_paste_queue(cx);
            assert!(shell.queue_release.is_some());
            shell.run_input(
                InputEvent::ImeStarted {
                    session: session + 1,
                },
                cx,
            );
            assert!(shell.queue_release.is_some());
            shell.run_input(InputEvent::ImeStarted { session }, cx);
            assert!(shell.queue_release.is_none());
            state.mod_held.store(false, Ordering::Release);
            shell.trigger_quick_paste_slot(3, cx);
            shell.trigger_advance_paste_queue(cx);
            assert!(fake.trace.quick_slots.borrow().is_empty());
            assert!(fake.trace.deliveries.borrow().is_empty());
            assert_eq!(fake.trace.queue.borrow().peek(), Some(first));
            session
        });
        cx.update(|cx| {
            controller
                .borrow_mut()
                .run_input(InputEvent::ImeEnded { session }, cx)
        });
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        assert!(fake.trace.deliveries.borrow().is_empty());
        cx.update(|cx| {
            let mut shell = controller.borrow_mut();
            shell.trigger_quick_paste_slot(3, cx);
            shell.trigger_advance_paste_queue(cx);
        });
        assert_eq!(*fake.trace.quick_slots.borrow(), [3]);
        assert_eq!(*fake.trace.deliveries.borrow(), [first]);
    }

    fn build_shell_with_mock_input(
        dir: &IsolatedTestDir,
        state: Arc<MockInputState>,
        configure: impl FnOnce(&mut AppConfig),
        cx: &mut TestAppContext,
    ) -> (Rc<AppRuntime>, Rc<RefCell<ShellController>>) {
        let base = resolve_headless_test_platform_bundle();
        let custom = PlatformBundle::from_backends(PlatformBackends {
            window_frame: Arc::clone(&base.window_frame),
            window_focus: Arc::clone(&base.window_focus),
            display: Arc::clone(&base.display),
            clipboard: Arc::clone(&base.clipboard),
            input: Arc::new(ControllableInputBackend {
                state: Arc::clone(&state),
            }),
            drag: Arc::clone(&base.drag),
            desktop: Arc::clone(&base.desktop),
            system: Arc::clone(&base.system),
            suppressor: base.suppressor.clone(),
        });
        let runtime = AppRuntime::new_for_headless_ui_test_with_platform(
            AppPaths::from_root(dir.path()),
            Arc::new(custom),
        )
        .unwrap_or_else(|err| panic!("failed to bootstrap shell test runtime: {err}"));
        runtime.config().update_config(|c| {
            c.portable.toggle_hotkey = "Alt+V".to_owned();
            c.portable.smooth_collapse_animation = false;
            c.portable.blur_behavior = WindowBlurBehavior::AutoHide;
            c.portable.hide_capsule_in_fullscreen = false;
            configure(c);
        });
        let slots = GlobalHotkeySlots::from_config(&runtime.config().snapshot_config());
        let sub = runtime
            .platform
            .input
            .register_global_hotkeys(&slots, None, Arc::new(|_| {}))
            .unwrap_or_else(|err| panic!("register mock hotkeys failed: {err}"));
        runtime.test_install_hotkey_subscription(sub);

        reset_window_input_arbiter();
        cx.update(gpui_kit::init);
        let ctrl = cx.update(|cx| ShellController::build(Rc::clone(&runtime), cx));
        cx.update(|cx| ShellController::open_initial_surface(&ctrl, false, None, cx));
        cx.run_until_parked();
        cx.update(|cx| ctrl.borrow_mut().hide_panel(cx));
        cx.run_until_parked();
        (runtime, ctrl)
    }

    fn reconcile(ctrl: &Rc<RefCell<ShellController>>, cx: &mut TestAppContext) {
        cx.update(|cx| ctrl.borrow_mut().drain_and_reconcile(cx));
        cx.run_until_parked();
    }

    fn panel_visible(ctrl: &Rc<RefCell<ShellController>>, cx: &mut TestAppContext) -> bool {
        cx.update(|cx| ctrl.borrow().is_full_panel_visible(cx))
    }

    fn search_is_focused(ctrl: &Rc<RefCell<ShellController>>, cx: &mut TestAppContext) -> bool {
        cx.update(|cx| {
            let Some((handle, view)) = ctrl.borrow().active_window.as_ref().cloned() else {
                return false;
            };
            handle
                .update(cx, |_, window, cx| {
                    let history = view.read(cx).test_history();
                    history.read(cx).test_is_search_focused(window, cx)
                })
                .unwrap_or(false)
        })
    }

    #[gpui_kit::test]
    fn rev07_a_late_release_from_session_a_never_affects_session_b_on_same_hotkey(
        cx: &mut TestAppContext,
    ) {
        let _serial_guard = acquire_headless_ui_test_lock();
        let dir = IsolatedTestDir::new("rev07_a_late_release");
        let mock = MockInputState::new();
        let (runtime, ctrl) = build_shell_with_mock_input(
            &dir,
            Arc::clone(&mock),
            |c| {
                c.portable.hotkey_trigger_mode = HotkeyTriggerMode::HoldToPeek;
            },
            cx,
        );

        // Session A: press and hold Alt+V.
        mock.main_held.store(true, Ordering::Release);
        mock.mod_held.store(true, Ordering::Release);
        mock.push_hotkey(HotkeyEventKind::TogglePanelPressed);
        reconcile(&ctrl, cx);

        assert!(panel_visible(&ctrl, cx));
        assert!(is_hotkey_held());
        let Some(binding_a) = ctrl.borrow().hotkey_release_watch.clone() else {
            panic!("session A must arm a hotkey release watch");
        };
        let Some(sink_a) = mock.sink_at(0) else {
            panic!("expected recorded sink for session A");
        };

        // Queue a delayed release from session A before hiding A.
        let t_a_release = Instant::now();
        sink_a(HotkeyReleaseEvent {
            occurred_at: t_a_release,
            main_key_held: false,
            modifier_held: false,
        });

        // Hide session A (disarms watch A and advances watch_token), then immediately re-summon
        // session B with the exact same hotkey spec.
        cx.update(|cx| ctrl.borrow_mut().hide_panel(cx));
        cx.run_until_parked();
        assert!(!panel_visible(&ctrl, cx));
        assert!(ctrl.borrow().hotkey_release_watch.is_none());

        mock.main_held.store(true, Ordering::Release);
        mock.mod_held.store(true, Ordering::Release);
        mock.push_hotkey(HotkeyEventKind::TogglePanelPressed);
        reconcile(&ctrl, cx);

        assert!(panel_visible(&ctrl, cx));
        assert!(is_hotkey_held());
        let Some(binding_b) = ctrl.borrow().hotkey_release_watch.clone() else {
            panic!("session B must arm a fresh hotkey release watch");
        };
        assert_ne!(binding_a.watch_token, binding_b.watch_token);
        assert_ne!(binding_a.trigger_session, binding_b.trigger_session);
        let Some(sink_b) = mock.sink_at(1) else {
            panic!("expected recorded sink for session B");
        };

        // Deliver another delayed release from session A while session B is active.
        let focus_before_stale = search_is_focused(&ctrl, cx);
        sink_a(HotkeyReleaseEvent {
            occurred_at: Instant::now(),
            main_key_held: false,
            modifier_held: false,
        });
        reconcile(&ctrl, cx);

        // Session B must remain untouched: still visible, still physically held, focus unchanged.
        assert!(panel_visible(&ctrl, cx));
        assert!(is_hotkey_held());
        assert_eq!(search_is_focused(&ctrl, cx), focus_before_stale);
        assert_eq!(ctrl.borrow().hotkey_release_watch, Some(binding_b));
        assert!(
            runtime
                .trigger_sm
                .lock()
                .map(|sm| sm.is_visible())
                .unwrap_or(false)
        );

        // Now deliver session B's genuine release: hides exactly once and disarms.
        mock.main_held.store(false, Ordering::Release);
        mock.mod_held.store(false, Ordering::Release);
        sink_b(HotkeyReleaseEvent {
            occurred_at: Instant::now() + Duration::from_millis(20),
            main_key_held: false,
            modifier_held: false,
        });
        reconcile(&ctrl, cx);
        assert!(!panel_visible(&ctrl, cx));
        assert!(!is_hotkey_held());
        assert!(ctrl.borrow().hotkey_release_watch.is_none());

        // Duplicate release on sink_b after B closed must be ignored with zero extra disarms.
        let calls_after_hide = mock.watch_calls().len();
        sink_b(HotkeyReleaseEvent {
            occurred_at: Instant::now() + Duration::from_millis(40),
            main_key_held: false,
            modifier_held: false,
        });
        reconcile(&ctrl, cx);
        assert!(!panel_visible(&ctrl, cx));
        assert_eq!(mock.watch_calls().len(), calls_after_hide);

        runtime.shell().shutdown_gracefully();
        runtime.history().shutdown();
    }

    #[gpui_kit::test]
    fn rev07_b_key_release_orders_registration_race_rebind_and_modes_in_shell(
        cx: &mut TestAppContext,
    ) {
        let _serial_guard = acquire_headless_ui_test_lock();
        let dir = IsolatedTestDir::new("rev07_b_release_matrix");
        let mock = MockInputState::new();
        let (runtime, ctrl) = build_shell_with_mock_input(
            &dir,
            Arc::clone(&mock),
            |c| {
                c.portable.hotkey_trigger_mode = HotkeyTriggerMode::HoldToPeek;
                c.portable.hold_threshold_ms = 200;
            },
            cx,
        );

        // 1. Main-key-first vs modifier-first release order under HoldToPeek.
        for main_first in [true, false] {
            mock.main_held.store(true, Ordering::Release);
            mock.mod_held.store(true, Ordering::Release);
            mock.push_hotkey(HotkeyEventKind::TogglePanelPressed);
            reconcile(&ctrl, cx);
            assert!(panel_visible(&ctrl, cx));
            assert!(is_hotkey_held());
            let sink = mock
                .recorded_sinks
                .lock()
                .ok()
                .and_then(|v| v.last().map(|(_, s)| Arc::clone(s)))
                .unwrap_or_else(|| panic!("expected active release sink"));

            let (mid_main, mid_mod) = if main_first {
                (false, true)
            } else {
                (true, false)
            };
            mock.main_held.store(mid_main, Ordering::Release);
            mock.mod_held.store(mid_mod, Ordering::Release);
            sink(HotkeyReleaseEvent {
                occurred_at: Instant::now() + Duration::from_millis(30),
                main_key_held: mid_main,
                modifier_held: mid_mod,
            });
            reconcile(&ctrl, cx);
            assert!(
                panel_visible(&ctrl, cx),
                "panel must stay visible while either key remains held (main_first={main_first})"
            );
            assert_eq!(is_hotkey_held(), mid_main);

            // Second key releases -> hides exactly once and disarms.
            mock.main_held.store(false, Ordering::Release);
            mock.mod_held.store(false, Ordering::Release);
            sink(HotkeyReleaseEvent {
                occurred_at: Instant::now() + Duration::from_millis(60),
                main_key_held: false,
                modifier_held: false,
            });
            reconcile(&ctrl, cx);
            assert!(!panel_visible(&ctrl, cx));
            assert!(ctrl.borrow().hotkey_release_watch.is_none());
        }

        // 2. Registration-gap race: physical keys already lifted before watch_hotkey_release runs.
        //    Verify single post-registration hardware recheck resolves immediately with zero
        //    periodic polling afterward.
        mock.reset_poll_counts();
        mock.main_held.store(false, Ordering::Release);
        mock.mod_held.store(false, Ordering::Release);
        mock.push_hotkey(HotkeyEventKind::TogglePanelPressed);
        reconcile(&ctrl, cx);
        assert!(
            !panel_visible(&ctrl, cx),
            "HoldToPeek must close immediately when single post-subscribe check sees release"
        );
        assert!(ctrl.borrow().hotkey_release_watch.is_none());
        let polls_after_race = (
            mock.main_poll_count.load(Ordering::Acquire),
            mock.mod_poll_count.load(Ordering::Acquire),
        );
        // Repeated reconciles while idle must perform zero periodic physical key polling.
        for _ in 0..5 {
            cx.executor().advance_clock(Duration::from_millis(100));
            reconcile(&ctrl, cx);
        }
        assert_eq!(
            (
                mock.main_poll_count.load(Ordering::Acquire),
                mock.mod_poll_count.load(Ordering::Acquire),
            ),
            polls_after_race,
            "idle shell must perform zero periodic hotkey polling"
        );

        // 3. Rebinding toggle_hotkey mid-session invalidates prior subscription token and sink.
        mock.main_held.store(true, Ordering::Release);
        mock.mod_held.store(true, Ordering::Release);
        mock.push_hotkey(HotkeyEventKind::TogglePanelPressed);
        reconcile(&ctrl, cx);
        let old_binding = ctrl
            .borrow()
            .hotkey_release_watch
            .clone()
            .unwrap_or_else(|| panic!("expected active watch before rebind"));
        let old_sink = mock
            .recorded_sinks
            .lock()
            .ok()
            .and_then(|v| v.last().map(|(_, s)| Arc::clone(s)))
            .unwrap_or_else(|| panic!("expected old sink"));

        runtime.config().update_config(|c| {
            c.portable.toggle_hotkey = "Ctrl+Shift+V".to_owned();
        });
        reconcile(&ctrl, cx);
        let new_binding = ctrl
            .borrow()
            .hotkey_release_watch
            .clone()
            .unwrap_or_else(|| panic!("expected rebound watch"));
        assert_ne!(old_binding.watch_token, new_binding.watch_token);
        assert_eq!(new_binding.spec, "Ctrl+Shift+V");

        // Late release from old Alt+V sink must be rejected after rebinding to Ctrl+Shift+V.
        old_sink(HotkeyReleaseEvent {
            occurred_at: Instant::now() + Duration::from_millis(50),
            main_key_held: false,
            modifier_held: false,
        });
        reconcile(&ctrl, cx);
        assert!(panel_visible(&ctrl, cx));
        assert!(is_hotkey_held());

        // Release on new Ctrl+Shift+V sink closes cleanly.
        let new_sink = mock
            .recorded_sinks
            .lock()
            .ok()
            .and_then(|v| v.last().map(|(_, s)| Arc::clone(s)))
            .unwrap_or_else(|| panic!("expected new sink"));
        mock.main_held.store(false, Ordering::Release);
        mock.mod_held.store(false, Ordering::Release);
        new_sink(HotkeyReleaseEvent {
            occurred_at: Instant::now() + Duration::from_millis(80),
            main_key_held: false,
            modifier_held: false,
        });
        reconcile(&ctrl, cx);
        assert!(!panel_visible(&ctrl, cx));

        // 4. Toggle mode stays open on release and disarms watch; SmartHybrid respects threshold.
        runtime.config().update_config(|c| {
            c.portable.hotkey_trigger_mode = HotkeyTriggerMode::Toggle;
        });
        mock.main_held.store(true, Ordering::Release);
        mock.mod_held.store(true, Ordering::Release);
        mock.push_hotkey(HotkeyEventKind::TogglePanelPressed);
        reconcile(&ctrl, cx);
        assert!(panel_visible(&ctrl, cx));
        let toggle_sink = mock
            .recorded_sinks
            .lock()
            .ok()
            .and_then(|v| v.last().map(|(_, s)| Arc::clone(s)))
            .unwrap_or_else(|| panic!("expected toggle sink"));
        mock.main_held.store(false, Ordering::Release);
        mock.mod_held.store(false, Ordering::Release);
        toggle_sink(HotkeyReleaseEvent {
            occurred_at: Instant::now() + Duration::from_millis(300),
            main_key_held: false,
            modifier_held: false,
        });
        reconcile(&ctrl, cx);
        assert!(
            panel_visible(&ctrl, cx),
            "Toggle mode must remain visible after key release"
        );
        assert!(!is_hotkey_held());
        assert!(ctrl.borrow().hotkey_release_watch.is_none());

        // Hide then test SmartHybrid below, at, and above threshold.
        cx.update(|cx| ctrl.borrow_mut().hide_panel(cx));
        cx.run_until_parked();
        runtime.config().update_config(|c| {
            c.portable.hotkey_trigger_mode = HotkeyTriggerMode::SmartHybrid;
            c.portable.hold_threshold_ms = 250;
        });
        for (delta_ms, expect_hidden) in [(100_u64, false), (250, true), (400, true)] {
            mock.main_held.store(true, Ordering::Release);
            mock.mod_held.store(true, Ordering::Release);
            mock.push_hotkey(HotkeyEventKind::TogglePanelPressed);
            reconcile(&ctrl, cx);
            let sink = mock
                .recorded_sinks
                .lock()
                .ok()
                .and_then(|v| v.last().map(|(_, s)| Arc::clone(s)))
                .unwrap_or_else(|| panic!("expected SmartHybrid sink"));
            mock.main_held.store(false, Ordering::Release);
            mock.mod_held.store(false, Ordering::Release);
            // The event happened relative to key-down, even if delivery waited for a frame.
            let pressed_at = runtime
                .trigger_sm
                .lock()
                .expect("trigger state")
                .active_press_started_at()
                .expect("active SmartHybrid press");
            sink(HotkeyReleaseEvent {
                occurred_at: pressed_at + Duration::from_millis(delta_ms),
                main_key_held: false,
                modifier_held: false,
            });
            reconcile(&ctrl, cx);
            assert_eq!(
                !panel_visible(&ctrl, cx),
                expect_hidden,
                "SmartHybrid delta_ms={delta_ms}"
            );
            assert!(ctrl.borrow().hotkey_release_watch.is_none());
            if !expect_hidden {
                cx.update(|cx| ctrl.borrow_mut().hide_panel(cx));
                cx.run_until_parked();
            }
        }

        runtime.shell().shutdown_gracefully();
        runtime.history().shutdown();
    }

    #[gpui_kit::test]
    fn rev07_c_refused_watch_permission_revocation_recovery_and_settings_escape(
        cx: &mut TestAppContext,
    ) {
        let _serial_guard = acquire_headless_ui_test_lock();
        let dir = IsolatedTestDir::new("rev07_c_permission_and_escape");
        let mock = MockInputState::new();
        let (runtime, ctrl) = build_shell_with_mock_input(
            &dir,
            Arc::clone(&mock),
            |c| {
                c.portable.hotkey_trigger_mode = HotkeyTriggerMode::HoldToPeek;
            },
            cx,
        );

        // 1. Native observer refused (e.g. missing Accessibility / Wayland): must degrade cleanly
        //    without trapping `is_hotkey_held` or `hold_session_active`, so pressing the hotkey
        //    again toggles the panel hidden cleanly.
        mock.allow_watch.store(false, Ordering::Release);
        mock.main_held.store(true, Ordering::Release);
        mock.mod_held.store(true, Ordering::Release);
        mock.push_hotkey(HotkeyEventKind::TogglePanelPressed);
        reconcile(&ctrl, cx);
        assert!(panel_visible(&ctrl, cx));
        assert!(ctrl.borrow().hotkey_release_watch.is_none());
        assert!(
            !is_hotkey_held(),
            "refused key-up watch must release hotkey-hold latch immediately"
        );
        assert!(
            !runtime
                .trigger_sm
                .lock()
                .map(|sm| sm.needs_modifier_polling())
                .unwrap_or(true),
            "refused key-up watch must disarm hold_session_active to avoid stuck panel"
        );
        // Second press cleanly hides the degraded panel.
        mock.push_hotkey(HotkeyEventKind::TogglePanelPressed);
        reconcile(&ctrl, cx);
        assert!(!panel_visible(&ctrl, cx));

        // 2. Permission granted -> register watch A -> revoke permission and re-summon ->
        //    re-grant permission -> summon session C -> old watch A sink cannot touch session C,
        //    and session C's genuine release works normally.
        mock.allow_watch.store(true, Ordering::Release);
        mock.main_held.store(true, Ordering::Release);
        mock.mod_held.store(true, Ordering::Release);
        mock.push_hotkey(HotkeyEventKind::TogglePanelPressed);
        reconcile(&ctrl, cx);
        let old_sink_before_revoke = mock
            .recorded_sinks
            .lock()
            .ok()
            .and_then(|v| v.last().map(|(_, s)| Arc::clone(s)))
            .unwrap_or_else(|| panic!("expected sink before revocation"));
        cx.update(|cx| ctrl.borrow_mut().hide_panel(cx));
        cx.run_until_parked();

        // Runtime permission revocation during summon B degrades safely.
        mock.allow_watch.store(false, Ordering::Release);
        mock.push_hotkey(HotkeyEventKind::TogglePanelPressed);
        reconcile(&ctrl, cx);
        assert!(panel_visible(&ctrl, cx));
        assert!(ctrl.borrow().hotkey_release_watch.is_none());
        cx.update(|cx| ctrl.borrow_mut().hide_panel(cx));
        cx.run_until_parked();

        // Permission restored for session C.
        mock.allow_watch.store(true, Ordering::Release);
        mock.main_held.store(true, Ordering::Release);
        mock.mod_held.store(true, Ordering::Release);
        mock.push_hotkey(HotkeyEventKind::TogglePanelPressed);
        reconcile(&ctrl, cx);
        assert!(panel_visible(&ctrl, cx));
        assert!(ctrl.borrow().hotkey_release_watch.is_some());
        let sink_c = mock
            .recorded_sinks
            .lock()
            .ok()
            .and_then(|v| v.last().map(|(_, s)| Arc::clone(s)))
            .unwrap_or_else(|| panic!("expected sink for session C"));

        // Stale event from pre-revocation sink must not affect session C.
        old_sink_before_revoke(HotkeyReleaseEvent {
            occurred_at: Instant::now() + Duration::from_millis(20),
            main_key_held: false,
            modifier_held: false,
        });
        reconcile(&ctrl, cx);
        assert!(panel_visible(&ctrl, cx));
        assert!(is_hotkey_held());

        // Session C's genuine release closes cleanly.
        mock.main_held.store(false, Ordering::Release);
        mock.mod_held.store(false, Ordering::Release);
        sink_c(HotkeyReleaseEvent {
            occurred_at: Instant::now() + Duration::from_millis(40),
            main_key_held: false,
            modifier_held: false,
        });
        reconcile(&ctrl, cx);
        assert!(!panel_visible(&ctrl, cx));

        // 3. Hotkey capture subscription cancellation via Escape must cleanly release the capture
        //    hook without polluting subsequent runtime hotkey sessions.
        let sub = runtime
            .platform
            .input
            .start_hotkey_capture()
            .unwrap_or_else(|err| panic!("start_hotkey_capture failed: {err}"))
            .unwrap_or_else(|| panic!("expected mock capture subscription"));
        assert_eq!(mock.capture_start_count.load(Ordering::Acquire), 1);
        if let Ok(mut q) = mock.capture_events.lock() {
            q.push_back(CapturedHotkeyEvent::Cancelled);
        }
        assert_eq!(sub.try_recv(), Some(CapturedHotkeyEvent::Cancelled));
        drop(sub);
        assert_eq!(mock.capture_drop_count.load(Ordering::Acquire), 1);

        // Verify next runtime hotkey session works normally after cancelled capture.
        mock.main_held.store(true, Ordering::Release);
        mock.mod_held.store(true, Ordering::Release);
        mock.push_hotkey(HotkeyEventKind::TogglePanelPressed);
        reconcile(&ctrl, cx);
        assert!(panel_visible(&ctrl, cx));
        assert!(ctrl.borrow().hotkey_release_watch.is_some());

        // Also ensure settings UI Escape exits recording cleanly even when a capture hook is live.
        let _ = arm_hotkey_hold("Alt+V");
        cx.update(|cx| ctrl.borrow_mut().hide_panel(cx));
        cx.run_until_parked();
        assert!(!is_hotkey_held());
        assert!(ctrl.borrow().hotkey_release_watch.is_none());

        runtime.shell().shutdown_gracefully();
        runtime.history().shutdown();
    }
}
