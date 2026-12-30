//! Headless GPUI counterexample regression tests for Issue #63:
//! deterministic `NativeWindowHandle` extraction, zero split-brain 3-state `PanelFocusMode`
//! (`PassiveOverlay` / `ActiveInput` / `PinnedBystander`), and residual summon-modifier
//! passive keyboard navigation + passive type-to-search.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use cbx_domain::{
    PassivePanelKeyEvent, PasteActionMode, ShortcutAction,
    classify_passive_overlay_key_with_residual,
};
use std::time::{Duration, Instant};

use cbx_shell_fsm::{
    FocusEffect, FocusInput, FocusPolicyCaps, PanelExemptions, PanelFocusMode, PointerPress,
    ShellFocusPolicy,
};
use gpui_kit::{AppContext, Modifiers, Styled, TestAppContext, VisualTestContext, px, size};

use crate::AppWorkspaceView;
use cbx_host::test_support::{IsolatedTestDir, build_test_runtime, ingest_text};
use cbx_ui_core::platform_bridge::extract_native_window_handle;
use cbx_ui_core::test_support::acquire_headless_ui_test_lock;
use cbx_ui_core::test_support::{click_debug_selector, redraw_headless};

/// What the focus policy decides when another window takes the foreground and the user then
/// clicks outside a passive panel with the given exemptions.
fn passive_panel_reaction(window_pinned: bool, transient_hold: bool) -> Vec<FocusEffect> {
    let t0 = Instant::now();
    let at = |ms| t0 + Duration::from_millis(ms);
    let mut policy = ShellFocusPolicy::new(
        FocusPolicyCaps {
            strict_os_foreground_focus: true,
            passive_key_hook: true,
        },
        t0,
    );
    policy.step(
        at(0),
        FocusInput::PanelOpened {
            mode: PanelFocusMode::PassiveOverlay,
            has_anchor: true,
            focused: false,
        },
    );
    policy.step(
        at(10),
        FocusInput::Exemptions(PanelExemptions {
            window_pinned,
            transient_hold,
            ..PanelExemptions::default()
        }),
    );
    let mut effects = policy.step(
        at(500),
        FocusInput::Foreground {
            own_process: false,
            anchor_in_front: false,
        },
    );
    effects.extend(policy.step(
        at(600),
        FocusInput::PointerPressed(PointerPress {
            over_panel: Some(false),
            over_tray_menu: None,
            over_context_menu: None,
        }),
    ));
    effects
}

fn verify_handoff_focus_leaves_input_to_the_native_path(
    vcx: &mut VisualTestContext,
    history: &gpui_kit::Entity<cbx_ui_history::HistoryPanel>,
) {
    // 5. A text-input hand-off only focuses the search input: the held OS keys then arrive
    // through normal text input (e.g. IME composition), nothing is inserted directly.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.focus_search_for_typing(window, cx);
        });
    });
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_search_query_str().to_owned()),
        "b",
        "focusing for a hand-off must not insert anything"
    );
    vcx.simulate_input("x");
    vcx.run_until_parked();
    vcx.update(|_, cx| {
        history.update(cx, |h, cx| {
            let _ = h.flush_pending_search(cx);
        });
    });
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_search_query_str().to_owned()),
        "bx"
    );
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn counterexample_issue63_headless_passive_overlay_routes_navigation_and_avoids_split_brain(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("issue63_passive_overlay_authority");
    let runtime = build_test_runtime(&dir).expect("bootstrap isolated runtime");
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = false;
        c.portable.paste_mode = PasteActionMode::CopyOnly;
        c.portable.smooth_collapse_animation = false;
    });

    ingest_text(&runtime, "clip-alpha", "Edge", 1_700_100_001_000);
    ingest_text(&runtime, "clip-beta", "Edge", 1_700_100_002_000);
    ingest_text(&runtime, "clip-gamma", "Edge", 1_700_100_003_000);

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let probe_ran = Rc::new(Cell::new(false));
    let probe_ran_cap = Rc::clone(&probe_ran);
    let handle = cx.open_window(size(px(860.0), px(560.0)), move |window, cx| {
        assert_eq!(
            extract_native_window_handle(window),
            None,
            "virtual TestAppContext window carries no OS window handle and must return None cleanly"
        );
        probe_ran_cap.set(true);
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt, window, cx));
        *ws_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    assert!(probe_ran.get());

    let workspace = ws_slot.borrow_mut().take().expect("mount test entity");
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    redraw_headless(&mut vcx);
    let history = vcx.read(|cx| workspace.read(cx).test_history());

    // 1. Default summon starts in passive non-search-focused state with 3 visible items.
    assert!(!vcx.update(|window, cx| history.read(cx).test_is_search_focused(window, cx)));
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_clip_count()), 3);

    // 2. Residual summon-chord modifiers (e.g. Win still held after Win+V, or Ctrl+Shift still
    //    held after Ctrl+Shift+V) must classify Down/Up/Enter as passive navigation actions and
    //    advance selection inside HistoryPanel without leaking to Edge.
    let down_ev = classify_passive_overlay_key_with_residual(
        "down", false, false, false, true, false, false, false, true,
    );
    assert_eq!(
        down_ev,
        Some(PassivePanelKeyEvent::Action(ShortcutAction::SelectNext))
    );

    let up_ev = classify_passive_overlay_key_with_residual(
        "up", true, true, false, false, true, true, false, false,
    );
    assert_eq!(
        up_ev,
        Some(PassivePanelKeyEvent::Action(ShortcutAction::SelectPrev))
    );

    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            let _ = h.dispatch_shortcut_action(ShortcutAction::SelectNext, false, true, window, cx);
        });
    });
    redraw_headless(&mut vcx);

    // 3. Transient in-panel exemptions (such as batch-clear confirmation modal while unpinned)
    //    must set `is_transient_hold_exempt == true` while `is_window_pinned == false`, so the
    //    focus policy keeps the passive panel (never disarming keyboard capture).
    click_debug_selector(&mut vcx, "topbar-toolbox-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    click_debug_selector(&mut vcx, "topbar-batch-manage-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    click_debug_selector(&mut vcx, "batch-clear-unpinned-btn", Modifiers::none());
    redraw_headless(&mut vcx);

    let (pinned, transient_exempt) = vcx.read(|cx| {
        let ws = workspace.read(cx);
        (
            ws.is_effectively_window_pinned(cx),
            ws.is_transient_hold_exempt(cx),
        )
    });
    assert!(!pinned);
    assert!(
        transient_exempt,
        "confirmation modal must mark transient hold exemption without pinning window"
    );

    let transient_reaction = passive_panel_reaction(pinned, transient_exempt);
    assert!(
        !transient_reaction
            .iter()
            .any(|e| matches!(e, FocusEffect::DismissPanel | FocusEffect::YieldToBystander)),
        "unpinned transient modal must never silently disarm passive keyboard capture"
    );

    // Dismiss modal via Esc cascade, then exit batch mode via HideOrClearSearch and verify
    // explicit window pin transitions to PinnedBystander.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            assert!(h.handle_escape_cascade(window, cx));
            assert!(!h.handle_escape_cascade(window, cx));
            let _ = h.dispatch_shortcut_action(
                ShortcutAction::HideOrClearSearch,
                false,
                true,
                window,
                cx,
            );
        });
    });
    redraw_headless(&mut vcx);

    click_debug_selector(&mut vcx, "topbar-brand-pin-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(vcx.read(|cx| workspace.read(cx).is_effectively_window_pinned(cx)));

    let pinned_reaction = passive_panel_reaction(true, false);
    assert!(pinned_reaction.contains(&FocusEffect::YieldToBystander));
    assert!(!pinned_reaction.contains(&FocusEffect::DismissPanel));

    // 4. Passive TypeToSearch focuses search in place and inserts the character literally.
    let _ = cbx_ui_primitives::take_active_input_promotion_request();
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.type_search_char_in_place('b', window, cx);
        });
    });
    assert!(
        !cbx_ui_primitives::take_active_input_promotion_request(),
        "passive literal typing must not ask for activation"
    );
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert!(vcx.update(|window, cx| history.read(cx).test_is_search_focused(window, cx)));
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_search_query_str().to_owned()),
        "b"
    );

    verify_handoff_focus_leaves_input_to_the_native_path(&mut vcx, &history);

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}
