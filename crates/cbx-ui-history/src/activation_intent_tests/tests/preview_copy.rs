use super::*;

#[gpui_kit::test]
fn held_confirmation_cannot_commit_again_after_the_query_settles(
    cx: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::{KeyDownEvent, Keystroke, Modifiers};

    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);
    let dir = IsolatedTestDir::new("held-confirmation");
    let root = dir.path();
    let paths = cbx_config::AppPaths::from_root_with_meta(
        root.clone(),
        root,
        cbx_config::DataDirSource::Portable,
    );
    let runtime = AppRuntime::new_for_headless_ui_test_with_paths(paths).expect("runtime");
    ingest_text(&runtime, "older", "Notes", 1_700_000_001_000);
    ingest_text(&runtime, "latest", "Notes", 1_700_000_002_000);
    let target = Arc::new(Mutex::new(Some(ForegroundWindowToken(1001))));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let legacy = Arc::new(Mutex::new(Vec::new()));
    let dismissed = Arc::new(AtomicUsize::new(0));
    let (mut vcx, panel) = open_spy_panel(cx, &runtime, &target, &calls, &legacy, &dismissed);
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        panel.update(cx, |p, cx| {
            p.select_index(0, cx);
            assert!(p.is_query_settled_for_activation());
            let mut press = |key: &str, shift, primary, is_held| {
                let command = p.ports.shell().capabilities().primary_modifier_is_command;
                p.handle_capture_key_down(
                    &KeyDownEvent {
                        keystroke: Keystroke {
                            modifiers: Modifiers {
                                shift,
                                control: primary && !command,
                                platform: primary && command,
                                ..Default::default()
                            },
                            key: key.into(),
                            key_char: None,
                        },
                        is_held,
                        prefer_character_input: false,
                    },
                    window,
                    cx,
                );
            };
            for (key, shift, primary) in [
                ("enter", false, false),
                ("enter", true, false),
                ("enter", false, true),
                ("1", false, true),
                ("c", false, true),
                ("o", false, true),
                ("u", false, true),
                ("delete", false, true),
                ("backspace", true, true),
                ("return", false, false),
            ] {
                press(key, shift, primary, true);
            }
            assert!(calls.lock().expect("calls").is_empty());
            assert!(legacy.lock().expect("legacy").is_empty());
            assert_eq!(dismissed.load(Ordering::Acquire), 0);
            press("down", false, false, true);
            press("enter", false, false, false);
            assert_eq!(p.active_index, Some(1));
            assert!(!p.confirm_clear_open);
            assert_eq!(p.rows.len(), 2);
            assert_eq!(calls.lock().expect("calls").len(), 1);
            p.confirm_clear_open = true;
            p.handle_capture_key_down(
                &KeyDownEvent {
                    keystroke: Keystroke {
                        modifiers: Modifiers::default(),
                        key: "enter".into(),
                        key_char: None,
                    },
                    is_held: true,
                    prefer_character_input: false,
                },
                window,
                cx,
            );
            assert!(p.confirm_clear_open);
        });
    });
    runtime.history().shutdown();
}

#[gpui_kit::test]
fn preview_paste_and_copy_shortcuts_bind_the_displayed_version_and_commit_once(
    cx: &mut gpui_kit::TestAppContext,
) {
    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);
    let dir = IsolatedTestDir::new("checked-preview-copy");
    let root = dir.path();
    let paths = cbx_config::AppPaths::from_root_with_meta(
        root.clone(),
        root,
        cbx_config::DataDirSource::Portable,
    );
    let runtime = AppRuntime::new_for_headless_ui_test_with_paths(paths).expect("runtime");
    ingest_text(&runtime, "older", "Notes", 1_700_000_001_000);
    ingest_text(&runtime, "latest", "Notes", 1_700_000_002_000);
    let target = Arc::new(Mutex::new(Some(ForegroundWindowToken(1001))));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let legacy = Arc::new(Mutex::new(Vec::new()));
    let dismissed = Arc::new(AtomicUsize::new(0));
    let (mut vcx, panel) = open_spy_panel(cx, &runtime, &target, &calls, &legacy, &dismissed);
    vcx.run_until_parked();
    let (id, paste) = vcx.update(|_, cx| {
        panel.update(cx, |p, cx| {
            p.select_index(0, cx);
            let crate::RowEntry::Clip(row) = &p.rows[0] else {
                panic!("expected clip")
            };
            let id = row.id;
            p.selected_item = Some(runtime.engine.load_cold_clip(id).expect("preview"));
            (id, p.preview_paste_action(cx))
        })
    });
    *target.lock().expect("target") = Some(ForegroundWindowToken(2002));
    vcx.update(|_, cx| paste(id, false, cx));
    *target.lock().expect("target") = Some(ForegroundWindowToken(1001));
    vcx.update(|_, cx| {
        panel.update(cx, |p, _| p.active_index = Some(1));
        paste(id, true, cx);
        panel.update(cx, |p, _| {
            p.active_index = Some(0);
            p.selected_item
                .as_mut()
                .expect("preview")
                .summary
                .content_hash
                .push('x');
        });
        paste(id, false, cx);
        panel.update(cx, |p, _| {
            p.selected_item = Some(runtime.engine.load_cold_clip(id).expect("restore"));
        });
    });
    assert!(calls.lock().expect("calls").is_empty());
    assert_eq!(dismissed.load(Ordering::Acquire), 0);
    for plain in [false, true] {
        vcx.update(|_, cx| paste(id, plain, cx));
        let mut recorded = calls.lock().expect("calls");
        assert_eq!(recorded.len(), 1);
        let (kind, pre) = recorded.remove(0);
        assert!(
            matches!(kind, CheckedActivationKind::Clip { version, explicit_plain, copy_only:false, .. }
            if version.id == id && explicit_plain == plain.then_some(true))
        );
        assert_eq!(pre.expected_foreground, Some(ForegroundWindowToken(1001)));
    }
    assert_eq!(dismissed.load(Ordering::Acquire), 2);
    for action in [ShortcutAction::CopyOnly, ShortcutAction::CopyOnlyAndDismiss] {
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                assert!(p.dispatch_shortcut_action(action, false, true, window, cx));
            })
        });
        let mut recorded = calls.lock().expect("calls");
        assert_eq!(recorded.len(), 1);
        assert!(matches!(recorded.remove(0).0, CheckedActivationKind::Clip {
            version, explicit_plain: Some(false), copy_only:true, .. } if version.id == id));
        assert_eq!(
            dismissed.load(Ordering::Acquire),
            if action == ShortcutAction::CopyOnly {
                2
            } else {
                3
            }
        );
    }
    vcx.update(|window, cx| {
        panel.update(cx, |p, cx| {
            p.test_set_search_query("older", cx);
            p.active_index = Some(0);
            p.selected_item = Some(runtime.engine.load_cold_clip(id).expect("obsolete preview"));
            p.pending_search_query = Some("missing".into());
            assert!(p.dispatch_shortcut_action(
                ShortcutAction::CopyOnlyAndDismiss,
                false,
                true,
                window,
                cx
            ));
        });
        paste(id, false, cx);
    });
    assert!(calls.lock().expect("calls").is_empty());
    assert!(legacy.lock().expect("legacy").is_empty());
    assert_eq!(dismissed.load(Ordering::Acquire), 3);
    runtime.history().shutdown();
}
