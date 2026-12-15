//! Headless GPUI end-to-end regression tests for real `MouseButton::Right` context-menu
//! interactions across both dual-pane inline overlays (clips & vault credentials) and
//! slim-mode external side-docked popup routing.

use std::cell::RefCell;
use std::rc::Rc;

use cbx_model::{FilterTab, ShortcutAction, VaultCategory, VaultEntryDraft};
use cbx_shell_fsm::SearchFocusTrigger;
use gpui_kit::{
    AppContext, Modifiers, MouseButton, Styled, TestAppContext, VisualTestContext, point, px, size,
};

use crate::headless_ui_tests::{
    IsolatedTestDir, acquire_headless_ui_test_lock, build_test_runtime, click_debug_selector,
    ingest_text, redraw_headless,
};
use crate::shell::AppWorkspaceView;

fn right_click_debug_selector(vcx: &mut VisualTestContext, selector: &'static str) {
    let bounds = vcx.debug_bounds(selector);
    assert!(
        bounds.is_some(),
        "missing rendered bounds for right-click target `{selector}`"
    );
    if let Some(b) = bounds {
        vcx.simulate_mouse_down(b.center(), MouseButton::Right, Modifiers::none());
        vcx.simulate_mouse_up(b.center(), MouseButton::Right, Modifiers::none());
        vcx.run_until_parked();
        redraw_headless(vcx);
    }
}

#[gpui_kit::test]
fn counterexample_headless_dual_pane_right_click_opens_executes_and_dismisses_context_menu(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("dual_pane_right_click_context_menu");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.update_config(|c| {
        c.is_compact_mode = false;
        c.smooth_collapse_animation = false;
    });

    ingest_text(&runtime, "first-dual-clip", "Editor", 1_700_000_010_000);
    ingest_text(&runtime, "second-dual-clip", "Browser", 1_700_000_020_000);

    let pass = "DualCtxVault!2026";
    assert!(
        runtime
            .engine
            .init_vault_with_passphrase(pass.as_bytes(), false)
            .is_ok()
    );
    assert!(
        runtime
            .engine
            .create_vault_entry(VaultEntryDraft {
                title: "GitHub Staging".to_owned(),
                username: "alice".to_owned(),
                password: "vault-secret-value".to_owned(),
                login_url: "https://github.com/login".to_owned(),
                category: VaultCategory::Work,
                totp_secret: String::new(),
                note: String::new(),
                auto_submit: false,
            })
            .is_ok()
    );
    let _ = runtime.engine.cas_thumb_bytes();

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let viewport_w = px(820.0);
    let viewport_h = px(540.0);
    let handle = cx.open_window(size(viewport_w, viewport_h), move |window, cx| {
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

    // 1. Real MouseButton::Right click on the second clip row opens the inline context menu
    //    within the viewport and selects that row.
    assert!(vcx.debug_bounds("context-menu-card").is_none());
    right_click_debug_selector(&mut vcx, "clip-row-ix-1");
    assert_eq!(vcx.read(|cx| history.read(cx).test_active_index()), Some(1));
    let card_bounds = vcx.debug_bounds("context-menu-card");
    assert!(
        card_bounds.is_some(),
        "right-clicking a dual-pane clip row must render context-menu-card"
    );
    if let Some(cb) = card_bounds {
        assert!(
            cb.origin.x >= px(0.0)
                && cb.origin.y >= px(0.0)
                && cb.right() <= viewport_w
                && cb.bottom() <= viewport_h,
            "dual-pane context menu overflowed viewport: {cb:?}"
        );
    }
    for item_sel in [
        "ctx-paste",
        "ctx-copy-only",
        "ctx-top-pin",
        "ctx-favorite",
        "ctx-clean-trim",
        "ctx-del",
    ] {
        assert!(
            vcx.debug_bounds(item_sel).is_some(),
            "expected dual-pane context menu item `{item_sel}` to be rendered"
        );
    }

    // 2. Clicking outside the context menu dismisses it immediately.
    vcx.simulate_mouse_down(
        point(px(760.0), px(480.0)),
        MouseButton::Left,
        Modifiers::none(),
    );
    vcx.simulate_mouse_up(
        point(px(760.0), px(480.0)),
        MouseButton::Left,
        Modifiers::none(),
    );
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert!(
        vcx.debug_bounds("context-menu-card").is_none(),
        "left-clicking outside must dismiss the dual-pane context menu"
    );

    // 3. Pressing Escape (and passive-overlay HideOrClearSearch) closes the open context menu.
    right_click_debug_selector(&mut vcx, "clip-row-ix-0");
    assert!(vcx.debug_bounds("context-menu-card").is_some());
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert!(
        vcx.debug_bounds("context-menu-card").is_none(),
        "Escape key must dismiss the open dual-pane context menu"
    );

    right_click_debug_selector(&mut vcx, "clip-row-ix-0");
    assert!(vcx.debug_bounds("context-menu-card").is_some());
    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            let consumed = panel.dispatch_shortcut_action(
                ShortcutAction::HideOrClearSearch,
                false,
                true,
                window,
                cx,
            );
            assert!(consumed);
        });
    });
    redraw_headless(&mut vcx);
    assert!(
        vcx.debug_bounds("context-menu-card").is_none(),
        "passive HideOrClearSearch must dismiss the open inline context menu before hiding the panel"
    );

    // 4. Right-clicking row 0 and left-clicking `ctx-top-pin` executes the action and closes the menu.
    right_click_debug_selector(&mut vcx, "clip-row-ix-0");
    assert!(vcx.debug_bounds("ctx-top-pin").is_some());
    click_debug_selector(&mut vcx, "ctx-top-pin", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(
        vcx.debug_bounds("context-menu-card").is_none(),
        "executing a context menu item must dismiss the menu"
    );
    assert!(
        vcx.read(|cx| {
            history
                .read(cx)
                .test_first_clip_summary()
                .is_some_and(|s| s.is_top_pinned())
        }),
        "clicking `ctx-top-pin` inside the dual-pane context menu must top-pin row 0"
    );

    // 5. Switch to Accounts tab (vault unlocked) and right-click a credential row.
    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.test_switch_filter_tab(FilterTab::Accounts, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    right_click_debug_selector(&mut vcx, "vault-row-ix-0");
    assert!(
        vcx.debug_bounds("context-menu-card").is_some(),
        "right-clicking an unlocked dual-pane vault row must render context-menu-card"
    );
    for item_sel in ["ctx-v-autofill", "ctx-v-user", "ctx-v-pass"] {
        assert!(
            vcx.debug_bounds(item_sel).is_some(),
            "expected vault context menu item `{item_sel}` to be rendered"
        );
    }
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert!(vcx.debug_bounds("context-menu-card").is_none());

    runtime.shutdown_gracefully();
    runtime.engine.shutdown();
}

#[gpui_kit::test]
fn counterexample_headless_slim_mode_right_click_keeps_external_popup_routing_without_inline_overlap(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("slim_right_click_external_routing");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.update_config(|c| {
        c.is_compact_mode = true;
        c.smooth_collapse_animation = false;
    });
    ingest_text(&runtime, "slim-context-clip", "Terminal", 1_700_000_030_000);

    cx.update(gpui_kit::init);
    let requests: Rc<RefCell<Vec<crate::view_types::PanelRequest>>> =
        Rc::new(RefCell::new(Vec::new()));
    let req_sink = Rc::clone(&requests);
    let panel_slot: Rc<RefCell<Option<gpui_kit::Entity<crate::history::HistoryPanel>>>> =
        Rc::new(RefCell::new(None));
    let panel_capture = Rc::clone(&panel_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(360.0), px(480.0)), move |window, cx| {
        cbx_ui_primitives::sync_component_theme(
            &cbx_ui_primitives::ThemePalette::resolve_for_config(
                &rt.snapshot_config(),
                window.appearance(),
            ),
            Some(window),
            cx,
        );
        let view = cx.new(|cx| {
            let p = crate::history::HistoryPanel::new(
                rt,
                Rc::new(move |req| req_sink.borrow_mut().push(req)),
                window,
                cx,
            );
            p.focus_for_trigger(SearchFocusTrigger::PanelSummonOrRestore, window, cx);
            p
        });
        *panel_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let Some(history) = panel_slot.borrow_mut().take() else {
        return;
    };
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    redraw_headless(&mut vcx);

    right_click_debug_selector(&mut vcx, "clip-row-ix-0");
    assert!(
        vcx.debug_bounds("context-menu-card").is_none(),
        "slim mode must NOT render an overlapping inline context menu"
    );
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_external_context_anchor_row()),
        Some(0)
    );
    assert!(
        requests.borrow().iter().any(|req| matches!(
            req,
            crate::view_types::PanelRequest::OpenExternalContextMenu { row_index: 0, .. }
        )),
        "slim mode right-click must still emit PanelRequest::OpenExternalContextMenu"
    );

    // Pressing Escape while the slim external context menu is anchored must request closing
    // the external menu first rather than hiding the main panel.
    requests.borrow_mut().clear();
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_external_context_anchor_row()),
        None
    );
    assert!(
        requests.borrow().iter().any(|req| matches!(
            req,
            crate::view_types::PanelRequest::CloseExternalContextMenu
        )),
        "Escape while external context menu is open must emit CloseExternalContextMenu"
    );
    assert!(
        !requests
            .borrow()
            .iter()
            .any(|req| matches!(req, crate::view_types::PanelRequest::HideWindow)),
        "Escape while external context menu is open must not hide the main panel"
    );

    runtime.shutdown_gracefully();
    runtime.engine.shutdown();
}
