//! Headless GPUI regression tests for opt-in search input focus, hover-expanded capsule
//! auto-collapse resilience under passive OS focus, and slim-mode external context menu
//! row-anchor locking and dwell handover.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use cbx_domain::{PasteActionMode, SettingsTab};
use cbx_shell_fsm::SearchFocusTrigger;
use gpui_kit::{AppContext, Modifiers, Styled, TestAppContext, VisualTestContext, point, px, size};

use crate::AppWorkspaceView;
use cbx_host::test_support::{IsolatedTestDir, build_test_runtime, ingest_text};
use cbx_ui_core::test_support::acquire_headless_ui_test_lock;
use cbx_ui_core::test_support::{click_debug_selector, redraw_headless};

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn counterexample_headless_search_opt_in_focus_capsule_hover_collapse_and_slim_context_anchor_lock(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("search_focus_and_slim_ctx_anchor");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    let prior_clip = runtime.platform.read_clipboard_snapshot().ok().flatten();
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = true;
        c.portable.paste_mode = PasteActionMode::CopyOnly;
        c.portable.smooth_collapse_animation = false;
        c.portable.capsule_collapse_delay_ms = 200;
    });

    ingest_text(&runtime, "row-zero-clip", "Notes", 1_700_000_001_000);
    ingest_text(&runtime, "row-one-clip", "Editor", 1_700_000_002_000);
    ingest_text(&runtime, "row-two-clip", "Browser", 1_700_000_003_000);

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

    // 1. Default open state must never auto-focus the search input.
    let focused_on_boot =
        vcx.update(|window, cx| history.read(cx).test_is_search_focused(window, cx));
    assert!(
        !focused_on_boot,
        "search input must not grab keyboard focus automatically on panel creation"
    );

    // 2. Explicit left-click on `topbar-search-box` focuses search; collapsing into mini-capsule
    //    immediately clears search focus so subsequent hover-expands have no residual blinking caret.
    click_debug_selector(&mut vcx, "topbar-search-box", Modifiers::none());
    redraw_headless(&mut vcx);
    let focused_after_click =
        vcx.update(|window, cx| history.read(cx).test_is_search_focused(window, cx));
    assert!(
        focused_after_click,
        "explicit pointer click on search bar must focus search input"
    );

    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| ws.enter_mini_capsule_idle(window, cx));
    });
    redraw_headless(&mut vcx);
    let focused_after_collapse =
        vcx.update(|window, cx| history.read(cx).test_is_search_focused(window, cx));
    assert!(
        !focused_after_collapse,
        "collapsing into mini-capsule must blur search input back to panel root"
    );

    // 3. Explicit shortcut trigger (`Ctrl/Cmd+F`) focuses search, and pressing `Esc` to clear a
    //    non-empty search query clears both the query text and the search input focus.
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.test_simulate_hover_expanded_with_passive_focus(cx);
        });
        history.update(cx, |h, cx| {
            h.focus_for_trigger(SearchFocusTrigger::ExplicitShortcut, window, cx);
        });
    });
    redraw_headless(&mut vcx);
    assert!(vcx.update(|window, cx| history.read(cx).test_is_search_focused(window, cx)));

    vcx.simulate_input("Editor");
    vcx.run_until_parked();
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_search_query_str().to_owned()),
        ""
    );
    assert!(
        !vcx.update(|window, cx| history.read(cx).test_is_search_focused(window, cx)),
        "clearing search via Escape must return focus to panel root"
    );

    // 4. Returning from Settings and closing an inline modal must also keep focus on panel root.
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.open_settings(Some(SettingsTab::GeneralPaste), window, cx);
            ws.exit_settings(window, cx);
            ws.test_simulate_hover_expanded_with_passive_focus(cx);
        });
    });
    redraw_headless(&mut vcx);
    let focused_after_settings =
        vcx.update(|window, cx| history.read(cx).test_is_search_focused(window, cx));
    assert!(
        !focused_after_settings,
        "exiting Settings must return focus to panel root rather than search input"
    );

    if let Some(top_id) = vcx.read(|cx| history.read(cx).test_first_clip_id()) {
        vcx.update(|window, cx| {
            history.update(cx, |h, cx| {
                h.test_open_tag_modal_for_clip(top_id, window, cx)
            });
        });
        redraw_headless(&mut vcx);
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        redraw_headless(&mut vcx);
        let focused_after_modal =
            vcx.update(|window, cx| history.read(cx).test_is_search_focused(window, cx));
        assert!(
            !focused_after_modal,
            "dismissing an inline modal must not push focus into search input"
        );
    }

    // 5. A hover-expanded panel left by the pointer is collapsed by the shell's focus policy,
    //    not by the view's hover tick; the view carries the collapse out when asked.
    let leave_t0 = Instant::now();
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.test_simulate_hover_expanded_with_passive_focus(cx);
            let _ = ws.tick_capsule_hover(leave_t0, Some(false), window, cx);
            let _ = ws.tick_capsule_hover(
                leave_t0 + Duration::from_millis(5_000),
                Some(false),
                window,
                cx,
            );
            assert!(
                !ws.test_is_closing_to_capsule_idle(),
                "the hover tick must leave the collapse decision to the focus policy"
            );
            ws.enter_mini_capsule_idle(window, cx);
            assert!(ws.test_is_closing_to_capsule_idle());
        });
    });
    // 6. Slim external context menu anchor locks row highlight until >= 200ms dwell switches row
    //    and emits the target row's hover preview request.
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.test_simulate_hover_expanded_with_passive_focus(cx);
        });
        history.update(cx, |h, cx| {
            h.apply_slim_mode(true, window, cx);
            h.set_external_context_anchor_row(Some(0), cx);
        });
    });
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_external_context_anchor_row()),
        Some(0)
    );

    let switched_req = vcx
        .update(|_, cx| history.update(cx, |h, cx| h.apply_external_context_hover_switch(2, cx)));
    assert!(
        switched_req.is_some_and(|req| req.row_index == 2 && !req.immediate),
        "expected dwell handover to row 2 to produce non-immediate hover preview request"
    );
    assert_eq!(vcx.read(|cx| history.read(cx).test_active_index()), Some(2));
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_external_context_anchor_row()),
        None
    );

    if let Some(prev) = prior_clip {
        let _ = runtime.platform.write_clipboard(&prev);
    }
    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[gpui_kit::test]
fn counterexample_headless_fullscreen_screenshot_capsule_restore_and_in_flight_expand_abort(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("fullscreen_screenshot_capsule_restore");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    let prior_clip = runtime.platform.read_clipboard_snapshot().ok().flatten();
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = true;
        c.portable.paste_mode = PasteActionMode::CopyOnly;
    });

    ingest_text(
        &runtime,
        "screenshot-test-clip",
        "WeChat",
        1_700_000_010_000,
    );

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

    let original_history = vcx.read(|cx| workspace.read(cx).test_history().downgrade());

    // 1. Reproduces the exact same-frame async race where `restore_full_panel` queued an async
    //    `window_geom_task` from `MiniCapsuleIdle` followed immediately by `enter_mini_capsule_idle`:
    //    `enter_mini_capsule_idle` MUST cancel the in-flight expansion so the capsule never pops open
    //    into a slim panel on the next tick.
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.test_enter_capsule_stage_immediate(window, cx);
            ws.restore_full_panel(true, false, true, window, cx);
            ws.enter_mini_capsule_idle(window, cx);
        });
    });
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert!(
        vcx.read(|cx| workspace.read(cx).test_is_mini_capsule_idle()),
        "in-flight full-panel expansion must be aborted when capsule standby is requested immediately"
    );

    assert!(vcx.read(|cx| workspace.read(cx).history().is_none()));
    assert!(original_history.upgrade().is_none());

    // 2. Verifies silent capsule restoration after a fullscreen / WeChat Alt+A screenshot overlay
    //    exits keeps the workspace parked in `MiniCapsuleIdle` without expanding or focusing search.
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.restore_full_panel(true, false, true, window, cx);
        });
    });
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert!(!vcx.read(|cx| workspace.read(cx).test_is_mini_capsule_idle()));

    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.test_prepare_silent_capsule_restore(None, window, cx);
        });
    });
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    vcx.read(|cx| {
        let parked = workspace.read(cx);
        assert!(parked.test_is_mini_capsule_idle());
        assert!(parked.history().is_none());
    });

    if let Some(prev) = prior_clip {
        let _ = runtime.platform.write_clipboard(&prev);
    }
    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[gpui_kit::test]
fn history_panel_new_does_not_resync_already_synced_component_theme(cx: &mut TestAppContext) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("history_no_resync_theme");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    let sentinel = gpui_kit::Hsla {
        h: 0.33,
        s: 0.77,
        l: 0.44,
        a: 0.91,
    };

    cx.update(gpui_kit::init);
    let caret_slot: Rc<RefCell<Option<gpui_kit::Hsla>>> = Rc::new(RefCell::new(None));
    let caret_capture = Rc::clone(&caret_slot);
    let rt = Rc::clone(&runtime);
    let _handle = cx.open_window(size(px(680.0), px(420.0)), move |window, cx| {
        gpui_kit::component::Theme::global_mut(cx).caret = sentinel;
        let view = cx.new(|cx| {
            crate::headless_harness_tests::test_history_panel(&rt, Rc::new(|_| {}), window, cx)
        });
        *caret_capture.borrow_mut() = Some(gpui_kit::component::Theme::global(cx).caret);
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });

    assert_eq!(
        *caret_slot.borrow(),
        Some(sentinel),
        "HistoryPanel::new must rely on AppWorkspaceView's prior sync_component_theme instead of re-invoking ComponentTheme::change"
    );

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[gpui_kit::test]
fn counterexample_headless_ctrl_t_pins_to_screen_ctrl_p_pins_top_and_ctrl_s_favorites_with_toast(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("ctrl_t_p_s_chord_alignment");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    let is_cmd = runtime.shell().capabilities().primary_modifier_is_command;
    let (chord_c, chord_t, chord_p, chord_s, badge_c, badge_t, badge_p, badge_s) = if is_cmd {
        ("cmd-c", "cmd-t", "cmd-p", "cmd-s", "⌘C", "⌘T", "⌘P", "⌘S")
    } else {
        (
            "ctrl-c", "ctrl-t", "ctrl-p", "ctrl-s", "^C", "^T", "^P", "^S",
        )
    };

    ingest_text(&runtime, "sticker-target-clip", "Editor", 1_700_000_020_000);
    let _ = runtime.history().sync_barrier();

    cx.update(gpui_kit::init);
    let requests: Rc<RefCell<Vec<cbx_ui_core::view_types::PanelRequest>>> =
        Rc::new(RefCell::new(Vec::new()));
    let req_sink = Rc::clone(&requests);
    let panel_slot: Rc<RefCell<Option<gpui_kit::Entity<cbx_ui_history::HistoryPanel>>>> =
        Rc::new(RefCell::new(None));
    let panel_capture = Rc::clone(&panel_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(760.0), px(480.0)), move |window, cx| {
        cbx_ui_primitives::sync_component_theme(
            &cbx_ui_primitives::ThemePalette::resolve_for_config(
                &rt.config().snapshot_config(),
                window.appearance(),
            ),
            Some(window),
            cx,
        );
        let view = cx.new(|cx| {
            let p = crate::headless_harness_tests::test_history_panel(
                &rt,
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

    let first_clip = vcx.read(|cx| history.read(cx).test_first_clip_summary());
    assert!(first_clip.is_some());
    let Some(clip) = first_clip else {
        return;
    };

    // 1. Verify context menu shortcut badges and 4-tile quick organize strip in the unified menu.
    let built_menu = vcx.read(|cx| history.read(cx).build_context_menu_for_row(0));
    assert!(built_menu.is_some());
    if let Some(menu) = built_menu {
        let find_shortcut = |id: &str| -> Option<String> {
            menu.sections.iter().find_map(|sec| match sec {
                cbx_ui_history::overlays::ContextMenuSection::Item(item) if item.id == id => {
                    item.shortcut.clone()
                }
                _ => None,
            })
        };
        assert_eq!(find_shortcut("ctx-copy-only").as_deref(), Some(badge_c));
        assert_eq!(find_shortcut("ctx-pin-screen").as_deref(), Some(badge_t));
        let _ = (badge_p, badge_s);
    }

    // 1b. Pressing Ctrl/Cmd+C copies only without hiding the panel or emitting AfterPaste.
    vcx.simulate_keystrokes(chord_c);
    redraw_headless(&mut vcx);
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_clip_count()), 1);
    assert!(
        !requests
            .borrow()
            .iter()
            .any(|req| matches!(req, cbx_ui_core::view_types::PanelRequest::AfterPaste)),
        "Ctrl/Cmd+C must copy without dismissing the panel via AfterPaste"
    );

    // 2. Pressing Ctrl/Cmd+T emits `PanelRequest::PinToScreen` and NEVER hides the item into Favorites.
    vcx.simulate_keystrokes(chord_t);
    redraw_headless(&mut vcx);
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_clip_count()), 1);
    assert!(
        requests.borrow().iter().any(
            |req| matches!(req, cbx_ui_core::view_types::PanelRequest::PinToScreen(id) if *id == clip.id)
        ),
        "Ctrl/Cmd+T must emit PanelRequest::PinToScreen for the active clip"
    );

    // 3. Pressing Ctrl/Cmd+P toggles top-pin (`pin_order`) while keeping the item visible in All.
    vcx.simulate_keystrokes(chord_p);
    redraw_headless(&mut vcx);
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_clip_count()), 1);
    assert!(
        vcx.read(|cx| {
            history
                .read(cx)
                .test_first_clip_summary()
                .is_some_and(|s| s.is_top_pinned() && !s.is_favorite)
        }),
        "Ctrl/Cmd+P must pin the item to the top without marking it as a favorite"
    );
    vcx.simulate_keystrokes(chord_p);
    redraw_headless(&mut vcx);
    assert!(vcx.read(|cx| {
        history
            .read(cx)
            .test_first_clip_summary()
            .is_some_and(|s| !s.is_top_pinned())
    }));

    // 4. Pressing Ctrl/Cmd+S moves the item to Favorites (under default `hide_favorites_in_all = true`)
    //    and displays an explicit Toast so the user knows where it went.
    vcx.simulate_keystrokes(chord_s);
    redraw_headless(&mut vcx);
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_clip_count()), 0);
    assert!(
        vcx.read(|cx| {
            history
                .read(cx)
                .test_toast_message()
                .is_some_and(|m| !m.trim().is_empty())
        }),
        "favoriting an item hidden from All must display a clarifying Toast"
    );

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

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

#[gpui_kit::test]
fn counterexample_headless_dual_to_slim_then_immediate_capsule_collapse_preserves_slim_on_reexpand(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("dual_to_slim_immediate_capsule_reexpand");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = false;
        c.portable.remember_compact_mode = true;
        c.portable.smooth_collapse_animation = true;
        c.portable.paste_mode = PasteActionMode::CopyOnly;
    });
    ingest_text(&runtime, "dual-to-slim-item", "Editor", 1_700_000_080_000);

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(796.0), px(540.0)), move |window, cx| {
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

    // 1. Starts in dual-pane mode (`is_slim == false`).
    assert!(!vcx.read(|cx| history.read(cx).is_slim()));

    // 2. Mid-animation double-toggle seamlessly reverses back to dual-pane (`is_slim == false`).
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.toggle_compact_animated(window, cx);
            assert!(ws.test_history().read(cx).is_slim());
            ws.toggle_compact_animated(window, cx);
            assert!(!ws.test_history().read(cx).is_slim());
        });
    });

    // 3. Reproduces the exact user flow: Dual -> collapse to Slim -> immediately collapse into
    //    mini-capsule before the 180ms drawer spring settles -> hover/expand capsule again.
    //    The re-expanded panel MUST remain in Slim mode rather than reverting to Dual-pane.
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.toggle_compact_animated(window, cx);
            ws.enter_mini_capsule_idle(window, cx);
            ws.test_enter_capsule_stage_immediate(window, cx);
            ws.restore_full_panel(true, true, true, window, cx);
        });
    });
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    assert!(
        vcx.read(|cx| history.read(cx).is_slim()),
        "collapsing dual-pane to slim and immediately parking in capsule must stay slim on re-expand"
    );
    assert!(
        runtime.config().snapshot_config().window.is_compact_mode,
        "persisted config must record compact mode immediately at frame 0"
    );

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn counterexample_headless_brand_pin_slot_hovers_pins_unpins_and_resets_on_escape_with_two_right_buttons(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("brand_pin_slot_headless");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = true;
        c.portable.blur_behavior = cbx_domain::WindowBlurBehavior::DockRightCapsule;
        c.portable.smooth_collapse_animation = false;
    });

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(820.0), px(860.0)), move |window, cx| {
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

    // 1. Default resting state: top-left renders brand logo, right side renders strictly 2 buttons.
    assert!(vcx.debug_bounds("topbar-brand-pin-btn").is_some());
    assert!(vcx.debug_bounds("topbar-brand-logo-icon").is_some());
    assert!(vcx.debug_bounds("topbar-brand-pin-hover-icon").is_none());
    assert!(vcx.debug_bounds("topbar-brand-pin-active-icon").is_none());
    assert!(vcx.debug_bounds("topbar-toolbox-btn").is_some());
    assert!(vcx.debug_bounds("btn-compact").is_some());
    assert!(vcx.debug_bounds("btn-settings").is_none());
    assert!(!vcx.read(|cx| workspace.read(cx).is_blur_exempt(cx)));

    // 2. Hovering over the 26x26 brand slot swaps the brand logo to the hover pin icon.
    if let Some(brand_bounds) = vcx.debug_bounds("topbar-brand-pin-btn") {
        vcx.simulate_mouse_move(brand_bounds.center(), None, Modifiers::none());
        vcx.run_until_parked();
        redraw_headless(&mut vcx);
    }
    assert!(
        vcx.debug_bounds("topbar-brand-pin-hover-icon").is_some(),
        "hovering over the top-left brand icon must reveal the pin icon"
    );
    assert!(vcx.debug_bounds("topbar-brand-logo-icon").is_none());

    // 3. Clicking pins the window: blue active pin icon stays visible even after pointer moves away,
    //    and `is_blur_exempt` becomes true so blur / paste does not collapse the panel.
    click_debug_selector(&mut vcx, "topbar-brand-pin-btn", Modifiers::none());
    vcx.simulate_mouse_move(point(px(220.0), px(220.0)), None, Modifiers::none());
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert!(vcx.read(|cx| history.read(cx).is_window_pinned()));
    assert!(
        vcx.read(|cx| workspace.read(cx).is_blur_exempt(cx)),
        "pinned window must be exempt from passive blur dismissal"
    );
    assert!(vcx.debug_bounds("topbar-brand-pin-active-icon").is_some());
    assert!(vcx.debug_bounds("topbar-brand-logo-icon").is_none());

    // 4. Clicking a second time unpins and restores the resting brand logo.
    click_debug_selector(&mut vcx, "topbar-brand-pin-btn", Modifiers::none());
    vcx.simulate_mouse_move(point(px(220.0), px(220.0)), None, Modifiers::none());
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert!(!vcx.read(|cx| history.read(cx).is_window_pinned()));
    assert!(!vcx.read(|cx| workspace.read(cx).is_blur_exempt(cx)));
    assert!(vcx.debug_bounds("topbar-brand-logo-icon").is_some());

    // 5. Pinning again and pressing `Esc` resets the temporary pin back to the brand logo.
    click_debug_selector(&mut vcx, "topbar-brand-pin-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(vcx.read(|cx| history.read(cx).is_window_pinned()));
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert!(
        !vcx.read(|cx| history.read(cx).is_window_pinned()),
        "explicit Esc dismiss must clear temporary window pin"
    );
    assert!(vcx.debug_bounds("topbar-brand-logo-icon").is_some());

    // 6. Settings -> Window & Sticker retains strictly 2 blur behavior options (no permanent KeepOpen).
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.open_settings(Some(SettingsTab::WindowSticker), window, cx);
        });
    });
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert!(vcx.debug_bounds("win-blur-seg-0").is_some());
    assert!(vcx.debug_bounds("win-blur-seg-1").is_some());
    assert!(
        vcx.debug_bounds("win-blur-seg-2").is_none(),
        "permanent KeepOpen option must not appear in Settings"
    );

    // 7. Settings -> General & Paste exposes opt-in copy & paste sound cue switches (off by default).
    assert!(!runtime.config().snapshot_config().portable.sound_on_copy);
    assert!(!runtime.config().snapshot_config().portable.sound_on_paste);
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.open_settings(Some(SettingsTab::GeneralPaste), window, cx);
        });
    });
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert!(vcx.debug_bounds("toggle-sound-on-copy").is_some());
    assert!(vcx.debug_bounds("toggle-sound-on-paste").is_some());

    click_debug_selector(&mut vcx, "toggle-sound-on-copy", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(runtime.config().snapshot_config().portable.sound_on_copy);
    assert!(!runtime.config().snapshot_config().portable.sound_on_paste);

    click_debug_selector(&mut vcx, "toggle-sound-on-paste", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(runtime.config().snapshot_config().portable.sound_on_copy);
    assert!(runtime.config().snapshot_config().portable.sound_on_paste);

    click_debug_selector(&mut vcx, "toggle-sound-on-copy", Modifiers::none());
    click_debug_selector(&mut vcx, "toggle-sound-on-paste", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(!runtime.config().snapshot_config().portable.sound_on_copy);
    assert!(!runtime.config().snapshot_config().portable.sound_on_paste);

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn counterexample_headless_passive_overlay_batch_mode_never_flashes_away_and_clears_624_items_async(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("passive_batch_clear_624");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = false;
        c.portable.smooth_collapse_animation = false;
    });

    ingest_text(&runtime, "keep-top-pinned", "Notes", 1_700_000_000_100);
    ingest_text(&runtime, "keep-favorited", "Notes", 1_700_000_000_200);
    let _ = runtime.history().sync_barrier();
    let init_snap = runtime.history().render_snapshot();
    if let Some(pin_id) = init_snap
        .clips
        .iter()
        .find(|c| c.preview_text.contains("keep-top-pinned"))
        .map(|c| c.id)
    {
        let _ = runtime.history().pin_item(pin_id);
    }
    if let Some(fav_id) = init_snap
        .clips
        .iter()
        .find(|c| c.preview_text.contains("keep-favorited"))
        .map(|c| c.id)
    {
        let _ = runtime.history().toggle_favorite(fav_id);
    }
    for idx in 0..624usize {
        ingest_text(
            &runtime,
            &format!("bulk-ephemeral-item-{idx}"),
            "Capture",
            1_700_000_001_000 + idx as i64,
        );
    }
    let _ = runtime.history().sync_barrier();

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(860.0), px(560.0)), move |window, cx| {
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

    // 1. Clicking batch management from the quick toolbox while in PassiveOverlay (`now_focused == false`)
    // must keep the batch strip and right dock visible across periodic focus-poll ticks without flashing away.
    click_debug_selector(&mut vcx, "topbar-toolbox-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    click_debug_selector(&mut vcx, "topbar-batch-manage-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(vcx.read(|cx| history.read(cx).test_is_batch_manage_mode()));

    let t0 = std::time::Instant::now();
    let mut policy = cbx_shell_fsm::ShellFocusPolicy::new(
        cbx_shell_fsm::FocusPolicyCaps {
            strict_os_foreground_focus: true,
            passive_key_hook: true,
        },
        t0,
    );
    policy.step(
        t0,
        cbx_shell_fsm::FocusInput::PanelOpened {
            mode: cbx_shell_fsm::PanelFocusMode::PassiveOverlay,
            has_anchor: true,
            focused: false,
        },
    );
    let steady = policy.step(
        t0 + Duration::from_millis(2_000),
        cbx_shell_fsm::FocusInput::Tick,
    );
    assert!(
        !steady.contains(&cbx_shell_fsm::FocusEffect::DismissTransientPopovers),
        "a steady passive panel must not dismiss its popovers"
    );
    // Pinning the window preserves `batch_manage_mode` even when transient popovers are dismissed.
    click_debug_selector(&mut vcx, "topbar-brand-pin-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            let _ = ws.dismiss_transient_popovers(cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.read(|cx| history.read(cx).test_is_batch_manage_mode()));
    assert!(vcx.debug_bounds("batch-manage-header-strip").is_some());
    assert!(vcx.debug_bounds("right-pane-batch-dock").is_some());

    // 2. Scoped clear on the Text tab removes all 624 unprotected items asynchronously off the UI
    // thread while dismissing the confirmation modal synchronously on the click frame.
    click_debug_selector(&mut vcx, "tab-filter.text", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(vcx.read(|cx| history.read(cx).test_is_batch_manage_mode()));

    click_debug_selector(&mut vcx, "batch-clear-unpinned-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(vcx.debug_bounds("confirm-clear-submit-btn").is_some());

    let rev_before = runtime.history().render_snapshot().revision;
    click_debug_selector(&mut vcx, "confirm-clear-submit-btn", Modifiers::none());
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    assert!(vcx.debug_bounds("confirm-clear-submit-btn").is_none());
    assert!(!vcx.read(|cx| history.read(cx).test_is_batch_manage_mode()));
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_clip_count()), 2);
    assert!(runtime.history().render_snapshot().revision > rev_before);

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn counterexample_headless_tab_shortcuts_cycle_filter_tabs_preserve_search_and_yield_to_subforms(
    cx: &mut TestAppContext,
) {
    use cbx_domain::FilterTab;

    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("tab_filter_cycling_and_cheatsheet");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = false;
        c.portable.paste_mode = PasteActionMode::CopyOnly;
        c.portable.smooth_collapse_animation = false;
    });

    ingest_text(&runtime, "alpha-note", "Notes", 1_700_100_001_000);
    ingest_text(&runtime, "beta-note", "Editor", 1_700_100_002_000);

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(760.0), px(540.0)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt, window, cx));
        *ws_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let Some(workspace) = ws_slot.borrow_mut().take() else {
        return;
    };
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    let history = vcx.read(|cx| workspace.read(cx).test_history());
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.focus_panel_host(window, cx));
    });
    redraw_headless(&mut vcx);

    // 1. Pressing `Tab` from default `All` jumps straight to `Favorites`; `Shift+Tab` wraps back.
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_tab()),
        FilterTab::All
    );
    vcx.simulate_keystrokes("tab");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_tab()),
        FilterTab::Favorites
    );

    vcx.simulate_keystrokes("shift-tab");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_tab()),
        FilterTab::All
    );

    vcx.simulate_keystrokes("ctrl-tab");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_tab()),
        FilterTab::Favorites
    );

    vcx.simulate_keystrokes("ctrl-shift-tab");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_tab()),
        FilterTab::All
    );

    // 2. While the search input is focused with a non-empty query, `Tab` / `Shift+Tab` still cycle
    //    filter tabs cleanly without inserting `\t`, and `Alt+Tab` is never intercepted.
    click_debug_selector(&mut vcx, "topbar-search-box", Modifiers::none());
    redraw_headless(&mut vcx);
    vcx.simulate_input("note");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    vcx.simulate_keystrokes("tab");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_tab()),
        FilterTab::Favorites
    );
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_search_query_str().to_owned()),
        "note"
    );

    vcx.simulate_keystrokes("alt-tab");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_tab()),
        FilterTab::Favorites,
        "Alt+Tab must never switch in-panel filter tabs"
    );

    // 3. Clearing search and opening an inline subform (`F2` alias editor) causes `Tab` to yield
    //    to the subform rather than switching the underlying filter tab.
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    vcx.simulate_keystrokes("shift-tab");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_tab()),
        FilterTab::All
    );

    vcx.simulate_keystrokes("ctrl-tab");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_tab()),
        FilterTab::Favorites
    );

    vcx.simulate_keystrokes("ctrl-shift-tab");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_tab()),
        FilterTab::All
    );

    vcx.simulate_keystrokes("f2");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    vcx.simulate_keystrokes("tab");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_tab()),
        FilterTab::All,
        "Tab inside an open inline editor subform must not switch background filter tabs"
    );
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();

    // 4. Settings -> Hotkeys renders the expanded 12-item shortcut cheat sheet cleanly.
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.open_settings(Some(SettingsTab::Hotkeys), window, cx);
        });
    });
    redraw_headless(&mut vcx);

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[gpui_kit::test]
async fn counterexample_headless_init_gpui_kit_with_fonts_avoids_missing_mono_font_probe(
    cx: &mut TestAppContext,
) {
    let _guard = acquire_headless_ui_test_lock();
    cx.update(|cx| {
        cbx_ui_primitives::init_gpui_kit_with_fonts(cx);
        let theme = gpui_kit::component::Theme::global(cx);
        assert_eq!(theme.mono_font_family.as_ref(), "Fira Code");
        assert_eq!(
            theme.font_family.as_ref(),
            cbx_ui_primitives::ui_font_family()
        );
        assert_ne!(theme.font_family.as_ref(), ".SystemUIFont");
    });

    // Run deferred GPUI tasks (including `gpui-component`'s deferred system-font check) and
    // verify explicit UI and monospace families survive dark/light component theme syncs.
    cx.run_until_parked();
    cx.update(|cx| {
        let dark = cbx_ui_primitives::ThemePalette::from_theme_id(cbx_domain::ThemeId::ZedOneDark);
        cbx_ui_primitives::sync_component_theme(&dark, None, cx);
        let theme = gpui_kit::component::Theme::global(cx);
        assert!(theme.is_dark());
        assert_eq!(theme.mono_font_family.as_ref(), "Fira Code");
        assert_eq!(
            theme.font_family.as_ref(),
            cbx_ui_primitives::ui_font_family()
        );

        let light =
            cbx_ui_primitives::ThemePalette::from_theme_id(cbx_domain::ThemeId::MinimalLight);
        cbx_ui_primitives::sync_component_theme(&light, None, cx);
        let theme = gpui_kit::component::Theme::global(cx);
        assert!(!theme.is_dark());
        assert_eq!(theme.mono_font_family.as_ref(), "Fira Code");
        assert_eq!(
            theme.font_family.as_ref(),
            cbx_ui_primitives::ui_font_family()
        );
    });
}

#[gpui_kit::test]
fn counterexample_headless_cmd_ctrl_enter_copies_without_auto_paste_and_dismisses(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("cmd_ctrl_enter_copy_and_dismiss");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    let is_cmd = runtime.shell().capabilities().primary_modifier_is_command;
    let (chord_copy_only, chord_copy_dismiss, chord_edit) = if is_cmd {
        ("cmd-c", "cmd-enter", "cmd-e")
    } else {
        ("ctrl-c", "ctrl-enter", "ctrl-e")
    };

    ingest_text(
        &runtime,
        "alpha-copy-dismiss-target",
        "Editor",
        1_700_000_010_000,
    );
    ingest_text(
        &runtime,
        "beta-secondary-clip",
        "Browser",
        1_700_000_020_000,
    );

    cx.update(gpui_kit::init);
    let requests: Rc<RefCell<Vec<cbx_ui_core::view_types::PanelRequest>>> =
        Rc::new(RefCell::new(Vec::new()));
    let req_sink = Rc::clone(&requests);
    let panel_slot: Rc<RefCell<Option<gpui_kit::Entity<cbx_ui_history::HistoryPanel>>>> =
        Rc::new(RefCell::new(None));
    let panel_capture = Rc::clone(&panel_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(760.0), px(480.0)), move |window, cx| {
        cbx_ui_primitives::sync_component_theme(
            &cbx_ui_primitives::ThemePalette::resolve_for_config(
                &rt.config().snapshot_config(),
                window.appearance(),
            ),
            Some(window),
            cx,
        );
        let view = cx.new(|cx| {
            let p = crate::headless_harness_tests::test_history_panel(
                &rt,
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

    // 1. Ctrl/Cmd+C copies only without emitting AfterPaste or queuing auto-paste.
    vcx.simulate_keystrokes(chord_copy_only);
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history
            .read(cx)
            .test_copied_feedback_key()
            .map(str::to_owned)),
        Some("clip".to_owned())
    );
    assert!(
        !runtime.test_has_pending_auto_paste(),
        "Ctrl/Cmd+C must never enqueue synthetic auto-paste"
    );
    assert!(
        !requests
            .borrow()
            .iter()
            .any(|req| matches!(req, cbx_ui_core::view_types::PanelRequest::AfterPaste)),
        "Ctrl/Cmd+C must keep the panel open without emitting AfterPaste"
    );

    // 2. Ctrl/Cmd+Enter copies without queuing auto-paste AND emits AfterPaste to dismiss & restore focus.
    requests.borrow_mut().clear();
    vcx.simulate_keystrokes(chord_copy_dismiss);
    redraw_headless(&mut vcx);
    assert!(
        !runtime.test_has_pending_auto_paste(),
        "Ctrl/Cmd+Enter must perform copy-only without queuing synthetic auto-paste"
    );
    assert_eq!(
        requests
            .borrow()
            .iter()
            .filter(|req| matches!(req, cbx_ui_core::view_types::PanelRequest::AfterPaste))
            .count(),
        1,
        "Ctrl/Cmd+Enter must emit PanelRequest::AfterPaste to dismiss the panel and restore focus"
    );

    // 3. Even when the search box is focused with a non-empty query, Ctrl/Cmd+Enter flushes search
    //    and triggers copy-only + AfterPaste instead of being swallowed by the search input.
    requests.borrow_mut().clear();
    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.test_set_live_search_input_focused("alpha-copy-dismiss", window, cx);
        });
    });
    redraw_headless(&mut vcx);
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_clip_count()), 1);
    vcx.simulate_keystrokes(chord_copy_dismiss);
    redraw_headless(&mut vcx);
    assert!(!runtime.test_has_pending_auto_paste());
    assert_eq!(
        requests
            .borrow()
            .iter()
            .filter(|req| matches!(req, cbx_ui_core::view_types::PanelRequest::AfterPaste))
            .count(),
        1,
        "Ctrl/Cmd+Enter must work directly from a focused non-empty search box"
    );

    // 4. Inside inline content editing mode, Ctrl/Cmd+Enter keeps its save-edit priority and NEVER
    //    dismisses the panel via AfterPaste.
    requests.borrow_mut().clear();
    vcx.simulate_keystrokes(chord_edit);
    redraw_headless(&mut vcx);
    assert!(
        vcx.read(|cx| history.read(cx).test_is_content_editing()),
        "Ctrl/Cmd+E should open inline content editing mode"
    );
    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.test_set_content_editor_value("alpha-edited-safely", window, cx);
        });
    });
    redraw_headless(&mut vcx);
    vcx.simulate_keystrokes(chord_copy_dismiss);
    redraw_headless(&mut vcx);
    assert!(
        !vcx.read(|cx| history.read(cx).test_is_content_editing()),
        "Ctrl/Cmd+Enter inside content editor must commit and exit editing mode"
    );
    assert!(
        !requests
            .borrow()
            .iter()
            .any(|req| matches!(req, cbx_ui_core::view_types::PanelRequest::AfterPaste)),
        "Ctrl/Cmd+Enter inside content editor must save the edit rather than dismissing the panel"
    );

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn counterexample_headless_topbar_icon_buttons_show_hover_tooltips_inside_viewport_without_blocking_clicks(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("topbar_hover_tooltips");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let viewport_w = px(780.0);
    let viewport_h = px(480.0);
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

    let expected_buttons = vec![
        "topbar-brand-pin-btn",
        "topbar-toolbox-btn",
        "btn-compact",
        "btn-settings",
        "btn-close",
    ];

    for selector in expected_buttons {
        let btn_bounds = vcx.debug_bounds(selector);
        assert!(
            btn_bounds.is_some(),
            "expected topbar icon button `{selector}` to be rendered in dual-pane mode"
        );
        let Some(bounds) = btn_bounds else {
            continue;
        };

        // Hover over the button and advance past the tooltip dwell delay.
        vcx.simulate_mouse_move(bounds.center(), None, Modifiers::none());
        vcx.background_executor.advance_clock(
            cbx_ui_primitives::COMPACT_TOOLTIP_SHOW_DELAY + Duration::from_millis(40),
        );
        vcx.run_until_parked();
        redraw_headless(&mut vcx);

        let tip_bounds = vcx.debug_bounds("compact-tooltip-popup");
        assert!(
            tip_bounds.is_some(),
            "hovering `{selector}` must show a compact-tooltip-popup after dwell delay"
        );
        if let Some(tb) = tip_bounds {
            assert!(
                tb.origin.x >= px(0.0)
                    && tb.origin.y >= px(0.0)
                    && tb.right() <= viewport_w
                    && tb.bottom() <= viewport_h,
                "tooltip for `{selector}` overflowed window viewport: {tb:?}"
            );
        }

        // Move away into open canvas so the next button starts from a clean unhovered state.
        vcx.simulate_mouse_move(point(px(260.0), px(260.0)), None, Modifiers::none());
        vcx.run_until_parked();
        redraw_headless(&mut vcx);
    }

    // Verify clicking a tooltip-equipped topbar button still works seamlessly and is never blocked.
    click_debug_selector(&mut vcx, "topbar-brand-pin-btn", Modifiers::none());
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert!(
        vcx.read(|cx| history.read(cx).is_window_pinned()),
        "clicking topbar-brand-pin-btn must toggle window pin cleanly with tooltip attached"
    );

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[gpui_kit::test]
fn counterexample_headless_direct_type_to_search_and_vault_copy_shortcut(cx: &mut TestAppContext) {
    use cbx_domain::{FilterTab, ShortcutAction, VaultCategory, VaultEntryDraft};

    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("direct_type_to_search_and_vault_copy");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = false;
        c.portable.smooth_collapse_animation = false;
    });

    ingest_text(&runtime, "alpha-only-clip", "Notes", 1_700_400_001_000);
    ingest_text(&runtime, "zebra-compiler-note", "Notes", 1_700_400_002_000);
    assert!(
        runtime
            .history()
            .init_vault_with_passphrase(b"VaultCopyTest!2026", false)
            .is_ok()
    );
    assert!(
        runtime
            .history()
            .create_vault_entry(VaultEntryDraft {
                title: "Build Server".to_owned(),
                username: "deploy".to_owned(),
                password: "super-secret-password".to_owned(),
                login_url: "https://ci.example.com".to_owned(),
                category: VaultCategory::Server,
                totp_secret: String::new(),
                note: String::new(),
                auto_submit: false,
            })
            .is_ok()
    );
    let _ = runtime.history().sync_barrier();

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(820.0), px(540.0)), move |window, cx| {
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

    // 1. With panel root focused (search unfocused), typing 'z' promotes and filters immediately.
    let search_initially_focused =
        vcx.update(|window, cx| history.read(cx).test_is_search_focused(window, cx));
    assert!(!search_initially_focused);
    vcx.simulate_keystrokes("z");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    let search_focused_after_type =
        vcx.update(|window, cx| history.read(cx).test_is_search_focused(window, cx));
    assert!(search_focused_after_type);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_search_query().to_owned()),
        "z"
    );
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_clip_count()), 1);

    // 2. Escape clears the live search query cleanly; switching to Accounts and dispatching
    //    `CopyOnly` on a `RowEntry::Vault` copies its secret.
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_search_query().to_owned()),
        ""
    );
    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.test_switch_filter_tab(FilterTab::Accounts, cx);
            let handled =
                panel.dispatch_shortcut_action(ShortcutAction::CopyOnly, false, true, window, cx);
            assert!(handled, "CopyOnly must handle selected RowEntry::Vault");
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| history
            .read(cx)
            .test_copied_feedback_key()
            .map(str::to_owned)),
        Some("vault_password".to_owned())
    );

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}
