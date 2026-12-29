use super::*;

#[test]
fn hotkey_recorder_rejects_bare_letters_and_normalizes_valid_combos() {
    let bare = gpui_kit::Keystroke {
        modifiers: gpui_kit::Modifiers::default(),
        key: "v".to_owned(),
        key_char: Some("v".to_owned()),
    };
    assert_eq!(
        format_recorded_hotkey(&bare, &platform_valid_spec),
        RecordedHotkeyOutcome::MissingModifier
    );

    let mod_only = gpui_kit::Keystroke {
        modifiers: gpui_kit::Modifiers {
            control: true,
            ..Default::default()
        },
        key: "control".to_owned(),
        key_char: None,
    };
    assert_eq!(
        format_recorded_hotkey(&mod_only, &platform_valid_spec),
        RecordedHotkeyOutcome::IgnoreModifierOnly
    );

    let combo = gpui_kit::Keystroke {
        modifiers: gpui_kit::Modifiers {
            control: true,
            shift: true,
            ..Default::default()
        },
        key: "\\".to_owned(),
        key_char: None,
    };
    assert_eq!(
        format_recorded_hotkey(&combo, &platform_valid_spec),
        RecordedHotkeyOutcome::Valid("Ctrl+Shift+\\".to_owned())
    );

    let fn_key = gpui_kit::Keystroke {
        modifiers: gpui_kit::Modifiers::default(),
        key: "f9".to_owned(),
        key_char: None,
    };
    assert_eq!(
        format_recorded_hotkey(&fn_key, &platform_valid_spec),
        RecordedHotkeyOutcome::Valid("F9".to_owned())
    );

    let backquote = gpui_kit::Keystroke {
        modifiers: gpui_kit::Modifiers {
            control: true,
            ..Default::default()
        },
        key: "`".to_owned(),
        key_char: Some("`".to_owned()),
    };
    assert_eq!(
        format_recorded_hotkey(&backquote, &platform_valid_spec),
        RecordedHotkeyOutcome::Valid("Ctrl+`".to_owned())
    );

    let unsupported = gpui_kit::Keystroke {
        modifiers: gpui_kit::Modifiers {
            alt: true,
            ..Default::default()
        },
        key: "media_play".to_owned(),
        key_char: None,
    };
    assert_eq!(
        format_recorded_hotkey(&unsupported, &platform_valid_spec),
        RecordedHotkeyOutcome::Unsupported("media_play".to_owned())
    );
}

fn platform_valid_spec(spec: &str) -> bool {
    cbx_platform_shared::parse_hotkey(spec).is_ok()
}

#[test]
fn recording_respects_first_terminal_event_in_a_single_native_poll() {
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    use cbx_domain::{CapturedHotkeyEvent, HotkeyCaptureSubscription};

    struct QueuedCapture {
        events: RefCell<VecDeque<CapturedHotkeyEvent>>,
        polls: Cell<usize>,
    }

    impl HotkeyCaptureSubscription for QueuedCapture {
        fn try_recv(&self) -> Option<CapturedHotkeyEvent> {
            self.polls.set(self.polls.get() + 1);
            self.events.borrow_mut().pop_front()
        }
    }

    use CapturedHotkeyEvent::{Cancelled, Captured, MissingModifier, ReservedBlocked, Unsupported};
    for terminal in [
        Captured("Ctrl+`".into()),
        Cancelled,
        ReservedBlocked("Win+L".into()),
    ] {
        let capture = QueuedCapture {
            events: RefCell::new(VecDeque::from([
                MissingModifier,
                terminal.clone(),
                Unsupported("unrelated".into()),
                Captured("Ctrl+V".into()),
            ])),
            polls: Cell::new(0),
        };
        assert_eq!(crate::hotkeys::poll_capture_event(&capture), Some(terminal));
        assert_eq!(capture.polls.get(), 2);
    }

    let only_invalid = QueuedCapture {
        events: RefCell::new(VecDeque::from([
            MissingModifier,
            Unsupported("last".into()),
        ])),
        polls: Cell::new(0),
    };
    assert_eq!(
        crate::hotkeys::poll_capture_event(&only_invalid),
        Some(Unsupported("last".into()))
    );
}

#[gpui_kit::test]
fn counterexample_settings_hotkey_recording_escape_and_disconnected_hook_exit_cleanly(
    cx: &mut gpui_kit::TestAppContext,
) {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use cbx_domain::{CapturedHotkeyEvent, HotkeyCaptureSubscription};
    use cbx_host::runtime::AppRuntime;
    use cbx_host::test_support::IsolatedTestDir;
    use cbx_ui_core::test_support::acquire_headless_ui_test_lock;
    use gpui_kit::{
        AppContext, EntityInputHandler, KeyDownEvent, Keystroke, VisualTestContext, px, size,
    };

    struct StubCapture {
        alive: Arc<AtomicBool>,
        drops: Arc<AtomicUsize>,
    }

    impl HotkeyCaptureSubscription for StubCapture {
        fn try_recv(&self) -> Option<CapturedHotkeyEvent> {
            None
        }

        fn is_alive(&self) -> bool {
            self.alive.load(Ordering::Acquire)
        }
    }

    impl Drop for StubCapture {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::AcqRel);
        }
    }

    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);
    let dir = IsolatedTestDir::new("settings_hotkey_recording_escape");
    let Ok(runtime) = AppRuntime::new_for_headless_ui_test(dir.path()) else {
        panic!("failed to create headless settings runtime");
    };
    let view_slot: Rc<RefCell<Option<gpui_kit::Entity<SettingsView>>>> =
        Rc::new(RefCell::new(None));
    let view_capture = Rc::clone(&view_slot);
    let closes = Rc::new(Cell::new(0));
    let close_calls = Rc::clone(&closes);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(860.0), px(620.0)), move |window, cx| {
        let view = cx.new(|cx| {
            SettingsView::new(
                crate::ports::test_ports_from_host(&cbx_client::Host::new(rt.clone())),
                Rc::new(move |_, _| close_calls.set(close_calls.get() + 1)),
                window,
                cx,
            )
        });
        *view_capture.borrow_mut() = Some(view.clone());
        cbx_ui_primitives::BorderlessWindowRoot::new(view, window, cx)
    });
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    let Some(view) = view_slot.borrow().clone() else {
        panic!("expected SettingsView handle");
    };

    // 1. Escape exits recording immediately even while an OS capture hook reports alive.
    let alive = Arc::new(AtomicBool::new(true));
    let drops = Arc::new(AtomicUsize::new(0));
    vcx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.hotkeys.recording_hotkey = Some(HotkeySlot::Toggle);
            v.hotkeys.capture_guard = Some(Box::new(StubCapture {
                alive: Arc::clone(&alive),
                drops: Arc::clone(&drops),
            }));
            v.focus_self(window, cx);
        });
        let _ = window.draw(cx);
        if let Ok(esc) = Keystroke::parse("escape") {
            window.dispatch_keystroke(esc, cx);
        }
    });
    vcx.read(|cx| {
        let v = view.read(cx);
        assert_eq!(v.hotkeys.recording_hotkey, None);
        assert!(v.hotkeys.capture_guard.is_none());
        assert_eq!(v.hotkeys.error, None);
    });
    assert_eq!(drops.load(Ordering::Acquire), 1);

    // 2. Disconnected capture hook exits recording with an explicit error on key input and
    //    never traps subsequent Escape or hotkey recording sessions.
    alive.store(false, Ordering::Release);
    vcx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.hotkeys.recording_hotkey = Some(HotkeySlot::Toggle);
            v.hotkeys.capture_guard = Some(Box::new(StubCapture {
                alive: Arc::clone(&alive),
                drops: Arc::clone(&drops),
            }));
            v.focus_self(window, cx);
        });
        if let Ok(k) = Keystroke::parse("ctrl-v") {
            window.dispatch_keystroke(k, cx);
        }
    });
    vcx.read(|cx| {
        let v = view.read(cx);
        assert_eq!(v.hotkeys.recording_hotkey, None);
        assert!(v.hotkeys.capture_guard.is_none());
        assert!(v.hotkeys.error.is_some());
    });
    assert_eq!(drops.load(Ordering::Acquire), 2);

    // A live but silent hook must not swallow the focused window's key event.
    alive.store(true, Ordering::Release);
    vcx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.hotkeys.error = None;
            v.hotkeys.recording_hotkey = Some(HotkeySlot::Toggle);
            v.hotkeys.capture_guard = Some(Box::new(StubCapture {
                alive: Arc::clone(&alive),
                drops: Arc::clone(&drops),
            }));
            v.handle_capture_key_down(
                &KeyDownEvent {
                    keystroke: Keystroke::parse("a").expect("plain letter"),
                    is_held: false,
                    prefer_character_input: false,
                },
                window,
                cx,
            );
            assert_eq!(
                v.hotkeys.error.as_deref(),
                Some(cbx_config::t!("settings.general.hotkey_err_missing_modifier").as_ref())
            );
            assert_eq!(v.hotkeys.recording_hotkey, Some(HotkeySlot::Toggle));
            v.stop_hotkey_recording();
        });
    });
    assert_eq!(drops.load(Ordering::Acquire), 3);

    // Marked text in another field cannot prevent Escape from releasing the recorder.
    alive.store(true, Ordering::Release);
    vcx.update(|window, cx| {
        view.update(cx, |v, cx| {
            let input = v.sync.endpoint_input.clone();
            input.update(cx, |state, cx| {
                state.replace_and_mark_text_in_range(None, "ni", Some(2..2), window, cx);
            });
            assert!(v.has_active_ime_composition(cx));
            v.hotkeys.recording_hotkey = Some(HotkeySlot::Toggle);
            v.hotkeys.capture_guard = Some(Box::new(StubCapture {
                alive: Arc::clone(&alive),
                drops: Arc::clone(&drops),
            }));
            v.handle_capture_key_down(
                &KeyDownEvent {
                    keystroke: Keystroke::parse("escape").expect("valid Escape keystroke"),
                    is_held: false,
                    prefer_character_input: false,
                },
                window,
                cx,
            );
            assert!(v.has_active_ime_composition(cx));
        });
    });
    vcx.read(|cx| {
        let v = view.read(cx);
        assert_eq!(v.hotkeys.recording_hotkey, None);
        assert!(v.hotkeys.capture_guard.is_none());
        assert_eq!(v.hotkeys.error, None);
    });
    assert_eq!(drops.load(Ordering::Acquire), 4);
    let previous_closes = closes.get();
    vcx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.handle_capture_key_down(
                &KeyDownEvent {
                    keystroke: Keystroke::parse("escape").expect("valid Escape keystroke"),
                    is_held: false,
                    prefer_character_input: false,
                },
                window,
                cx,
            );
            assert!(v.has_active_ime_composition(cx));
        });
    });
    assert_eq!(closes.get(), previous_closes);

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}
