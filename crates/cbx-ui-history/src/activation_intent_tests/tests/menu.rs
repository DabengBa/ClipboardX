use super::*;

#[gpui_kit::test]
fn dual_pane_clean_card_rejects_retargeted_paste_after_redraw_and_reopens_once(
    cx: &mut gpui_kit::TestAppContext,
) {
    use cbx_ui_core::test_support::{click_debug_selector, redraw_headless};
    use gpui_kit::Modifiers;
    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);
    let dir = IsolatedTestDir::new("clean-card-target");
    let root = dir.path();
    let paths = cbx_config::AppPaths::from_root_with_meta(
        root.clone(),
        root,
        cbx_config::DataDirSource::Portable,
    );
    let runtime = AppRuntime::new_for_headless_ui_test_with_paths(paths).expect("runtime");
    ingest_text(&runtime, "alpha bravo", "Notes", 1_700_000_001_000);
    let target = Arc::new(Mutex::new(Some(ForegroundWindowToken(1001))));
    let checked = Arc::new(Mutex::new(Vec::new()));
    let legacy = Arc::new(Mutex::new(Vec::new()));
    let after = Arc::new(AtomicUsize::new(0));
    let (mut vcx, panel) = open_spy_panel(cx, &runtime, &target, &checked, &legacy, &after);
    vcx.run_until_parked();
    let open = |vcx: &mut VisualTestContext| {
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.is_slim = false;
                p.execute_context_menu_action(
                    crate::ContextMenuAction::OpenTextCleanSubmenu,
                    window,
                    cx,
                );
            });
        });
        redraw_headless(vcx);
        assert!(vcx.debug_bounds("shared-text-clean-card").is_some());
    };
    open(&mut vcx);
    *target.lock().expect("target") = Some(ForegroundWindowToken(1002));
    click_debug_selector(&mut vcx, "clean-mode-copy", Modifiers::none());
    redraw_headless(&mut vcx);
    click_debug_selector(&mut vcx, "clean-mode-paste", Modifiers::none());
    redraw_headless(&mut vcx);
    click_debug_selector(&mut vcx, "ctx-clean-upper", Modifiers::none());
    assert!(checked.lock().expect("checked").is_empty());
    assert_eq!(after.load(Ordering::SeqCst), 0);
    open(&mut vcx);
    click_debug_selector(&mut vcx, "ctx-clean-upper", Modifiers::none());
    let calls = checked.lock().expect("checked");
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].1.expected_foreground,
        Some(ForegroundWindowToken(1002))
    );
    assert!(matches!(
        &calls[0].0,
        CheckedActivationKind::Clip {
            transform: Some(cbx_domain::TextTransformKind::Uppercase),
            explicit_plain: Some(true),
            copy_only: false,
            ..
        }
    ));
    assert_eq!(after.load(Ordering::SeqCst), 1);
    assert!(legacy.lock().expect("legacy").is_empty());
    drop(calls);
    runtime.history().shutdown();
}

#[gpui_kit::test]
fn context_menu_paste_keeps_original_target_and_copy_keeps_original_query(
    cx: &mut gpui_kit::TestAppContext,
) {
    use crate::overlays::ContextMenuSection;
    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);
    let dir = IsolatedTestDir::new("bound-context-actions");
    let root = dir.path();
    let paths = cbx_config::AppPaths::from_root_with_meta(
        root.clone(),
        root,
        cbx_config::DataDirSource::Portable,
    );
    let runtime = AppRuntime::new_for_headless_ui_test_with_paths(paths).expect("runtime");
    ingest_text(&runtime, "alpha bravo", "Notes", 1_700_000_001_000);
    let target = Arc::new(Mutex::new(Some(ForegroundWindowToken(1001))));
    let checked = Arc::new(Mutex::new(Vec::new()));
    let legacy = Arc::new(Mutex::new(Vec::new()));
    let after = Arc::new(AtomicUsize::new(0));
    let (mut vcx, panel) = open_spy_panel(cx, &runtime, &target, &checked, &legacy, &after);
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        panel.update(cx, |p, cx| {
            let menu = p.build_context_menu_for_row(0).expect("text menu");
            let action = |menu: &crate::overlays::BuiltContextMenu, id: &str| {
                menu.sections
                    .iter()
                    .find_map(|section| match section {
                        ContextMenuSection::Item(item) if item.id == id => {
                            Some(item.action.clone())
                        }
                        _ => None,
                    })
                    .expect("action")
            };
            *target.lock().expect("target") = Some(ForegroundWindowToken(1002));
            for id in ["ctx-paste", "ctx-paste-plain"] {
                p.execute_external_context_action(action(&menu, id), window, cx);
            }
            assert!(checked.lock().expect("checked").is_empty());
            *target.lock().expect("target") = Some(ForegroundWindowToken(1001));
            let initial = p.test_first_clip_id();
            p.search_input
                .update(cx, |input, cx| input.set_value("alpha", window, cx));
            p.test_set_search_query("alpha", cx);
            assert!(p.is_query_settled_for_activation());
            assert_eq!(initial, p.test_first_clip_id());
            p.execute_external_context_action(action(&menu, "ctx-copy-only"), window, cx);
            assert!(checked.lock().expect("checked").is_empty());
            let current = p.build_context_menu_for_row(0).expect("current menu");
            let fresh = action(&current, "ctx-paste");
            p.execute_external_context_action(fresh, window, cx);
        });
    });
    assert_eq!(checked.lock().expect("checked").len(), 1);
    assert_eq!(after.load(Ordering::SeqCst), 1);
    assert!(legacy.lock().expect("legacy").is_empty());
    runtime.history().shutdown();
}

#[test]
fn ocr_copy_rejects_unrelated_text_and_revoked_source_before_writing() {
    let dir = IsolatedTestDir::new("checked-ocr-payload");
    let root = dir.path();
    let paths = cbx_config::AppPaths::from_root_with_meta(
        root.clone(),
        root,
        cbx_config::DataDirSource::Portable,
    );
    let Ok(runtime) = AppRuntime::new_for_headless_ui_test_with_paths(paths) else {
        panic!("failed to construct headless runtime");
    };

    let img_id = runtime
        .history()
        .ingest_event(CapturedClipboardEvent {
            payload: ClipboardPayload::Image {
                png_bytes: synthetic_png_bytes(),
                width: 1,
                height: 1,
            },
            source_app_name: Some("Notes".to_owned()),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: 1_700_000_002_000,
            native_formats: Vec::new(),
        })
        .expect("ingest image")
        .expect("image id");
    runtime
        .engine
        .update_ocr_text(img_id, "OCR-TOKEN-9988")
        .expect("ocr");

    let snap = runtime.history().render_snapshot();
    let summary = snap
        .clips
        .iter()
        .find(|item| item.id == img_id)
        .expect("image");
    let (dataset_epoch, vault_epoch, privacy_epoch) = runtime.history().live_epochs();
    let run = |text: &str| {
        runtime.execute_checked_activation(
            CheckedActivationKind::ClipOcrText {
                version: ClipVersionFingerprint::from_summary(summary),
                ocr_text: text.to_owned(),
                copy_only: true,
            },
            ActivationPrecondition {
                dataset_epoch,
                vault_epoch,
                privacy_epoch,
                expected_foreground: None,
            },
        )
    };
    assert!(matches!(
        run("OCR-TOKEN-9988"),
        ActivationOutcome::Executed {
            stage2_enqueued: false
        }
    ));
    assert_eq!(
        run("unrelated"),
        ActivationOutcome::CancelledBeforeWrite {
            reason: ActivationCancelReason::ItemVersionMismatch
        }
    );
    runtime.engine.revocation_gate().bump_privacy_epoch();
    assert!(matches!(
        run("OCR-TOKEN-9988"),
        ActivationOutcome::CancelledBeforeWrite { .. }
    ));
    assert!(
        matches!(runtime.platform.read_clipboard_snapshot().expect("test clipboard"),
        Some(ClipboardPayload::Text{plain}) if plain=="OCR-TOKEN-9988")
    );
    runtime.history().shutdown();
}
#[gpui_kit::test]
fn copy_paths_rechecks_authorization_before_replacing_the_clipboard(
    cx: &mut gpui_kit::TestAppContext,
) {
    let _lock = acquire_headless_ui_test_lock();
    cx.update(gpui_kit::init);
    let dir = IsolatedTestDir::new("copy-paths-epochs");
    let root = dir.path();
    let file = root.join("sample.txt");
    std::fs::write(&file, b"fixture").expect("fixture file");
    let path = file.to_string_lossy().into_owned();
    let paths = cbx_config::AppPaths::from_root_with_meta(
        root.clone(),
        root,
        cbx_config::DataDirSource::Portable,
    );
    let runtime = AppRuntime::new_for_headless_ui_test_with_paths(paths).expect("runtime");
    runtime
        .history()
        .ingest_event(CapturedClipboardEvent {
            payload: ClipboardPayload::Files {
                paths: vec![path.clone()],
            },
            source_app_name: Some("Notes".to_owned()),
            source_app_id: None,
            source_window_title: None,
            native_formats: Vec::new(),
            captured_at_ms: 1_700_000_002_000,
        })
        .expect("ingest")
        .expect("id");
    let target = Arc::new(Mutex::new(Some(ForegroundWindowToken(1001))));
    let checked = Arc::new(Mutex::new(Vec::new()));
    let legacy = Arc::new(Mutex::new(Vec::new()));
    let after = Arc::new(AtomicUsize::new(0));
    let (mut vcx, panel) = open_spy_panel(cx, &runtime, &target, &checked, &legacy, &after);
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        panel.update(cx, |p, cx| {
            let menu = p.build_context_menu_for_row(0).expect("file menu");
            let copy = menu
                .sections
                .into_iter()
                .find_map(|section| match section {
                    crate::overlays::ContextMenuSection::Item(item)
                        if item.id == "ctx-copy-paths" =>
                    {
                        Some(item.action)
                    }
                    _ => None,
                })
                .expect("copy paths");
            p.execute_external_context_action(copy.clone(), window, cx);
            assert!(
                matches!(runtime.platform.read_clipboard_snapshot().expect("clipboard"),
                Some(ClipboardPayload::Text{plain}) if plain==path)
            );
            runtime
                .write_clipboard_with_copy_cue(&ClipboardPayload::Text {
                    plain: "preserve".into(),
                })
                .expect("sentinel");
            runtime.engine.revocation_gate().bump_privacy_epoch();
            p.execute_external_context_action(copy, window, cx);
            assert!(
                matches!(runtime.platform.read_clipboard_snapshot().expect("clipboard"),
                Some(ClipboardPayload::Text{plain}) if plain=="preserve")
            );
        });
    });
    runtime.history().shutdown();
}
