use super::*;

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn counterexample_headless_passive_overlay_active_input_promotion_and_type_to_search(
    cx: &mut TestAppContext,
) {
    use cbx_ui_primitives::{
        arm_hotkey_hold, poll_hotkey_physical_release, reset_window_input_arbiter,
        take_active_input_promotion_request,
    };

    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("passive_overlay_promotion_and_type_search");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = true;
        c.portable.paste_mode = PasteActionMode::CopyOnly;
    });
    ingest_text(&runtime, "quick-open-item", "IntelliJ", 1_700_000_050_000);

    reset_window_input_arbiter();
    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(360.0), px(540.0)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt, window, cx));
        *ws_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let Some(workspace) = ws_slot.borrow_mut().take() else {
        return;
    };
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    redraw_headless(&mut vcx);
    let history = vcx.read(|cx| workspace.read(cx).test_history());

    // 1. Passive overlay summon must not request OS active-input promotion on creation.
    assert!(
        !take_active_input_promotion_request(),
        "passive overlay creation must not request OS foreground activation"
    );

    // 2. Clicking the search bar automatically requests promotion to `ActiveInput`.
    click_debug_selector(&mut vcx, "topbar-search-box", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(
        take_active_input_promotion_request(),
        "clicking the search input must request promotion to ActiveInput"
    );
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.focus_panel_host(window, cx));
    });
    let _ = take_active_input_promotion_request();

    // 3. Residual auto-repeat of the summon hotkey main character (`'v'` after `Win+V`) must be
    //    swallowed without polluting or focusing the search bar or requesting active-input promotion.
    assert!(arm_hotkey_hold("Win+V"));
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.promote_and_type_into_search('v', window, cx));
    });
    redraw_headless(&mut vcx);
    assert!(!take_active_input_promotion_request());
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_search_query_str().to_owned()),
        ""
    );
    assert!(!vcx.update(|window, cx| history.read(cx).test_is_search_focused(window, cx)));

    // A native hand-off attaches the editor without requesting a second activation.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.focus_search_for_typing(window, cx));
    });
    assert!(vcx.update(|window, cx| history.read(cx).test_is_search_focused(window, cx)));
    assert!(!take_active_input_promotion_request());
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.focus_panel_host(window, cx));
    });

    // An explicit focus action can arrive before the summon release callback.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            assert!(h.dispatch_shortcut_action(
                cbx_domain::ShortcutAction::FocusSearch,
                false,
                true,
                window,
                cx,
            ));
        });
    });
    assert!(
        take_active_input_promotion_request(),
        "explicit search lost its activation request"
    );
    assert!(vcx.update(|window, cx| history.read(cx).test_is_search_focused(window, cx)));
    assert!(cbx_ui_primitives::is_hotkey_held());
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.focus_panel_host(window, cx));
    });
    redraw_headless(&mut vcx);
    click_debug_selector(&mut vcx, "topbar-search-box", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(take_active_input_promotion_request());
    assert!(vcx.update(|window, cx| history.read(cx).test_is_search_focused(window, cx)));
    assert!(cbx_ui_primitives::is_hotkey_held());
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.focus_panel_host(window, cx));
    });

    // 4. Once the summon key is released, typing any printable character promotes focus to search,
    //    seeds the query immediately, and leaves the caret at the end so subsequent typing appends cleanly.
    let _ = poll_hotkey_physical_release(false);
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.promote_and_type_into_search('q', window, cx));
    });
    redraw_headless(&mut vcx);
    assert!(take_active_input_promotion_request());
    assert!(vcx.update(|window, cx| history.read(cx).test_is_search_focused(window, cx)));
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_search_query_str().to_owned()),
        "q"
    );
    vcx.simulate_input("uick");
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        history.update(cx, |h, cx| {
            let _ = h.flush_pending_search(cx);
        });
    });
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_search_query_str().to_owned()),
        "quick"
    );

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}
