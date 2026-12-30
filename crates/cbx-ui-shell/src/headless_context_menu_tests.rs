//! Headless GPUI end-to-end regression tests for real `MouseButton::Right` routing and
//! search/filter jump-to-timeline interactions across dual-pane and slim modes.

use std::cell::RefCell;
use std::rc::Rc;

use cbx_domain::{
    CapturedClipboardEvent, ClipItemId, ClipboardPayload, FilterTab, GroupId, VaultCategory,
    VaultEntryDraft,
};
use cbx_shell_fsm::SearchFocusTrigger;
use gpui_kit::{
    AppContext, Modifiers, MouseButton, Styled, TestAppContext, VisualTestContext, px, size,
};

use crate::AppWorkspaceView;
use cbx_host::runtime::AppRuntime;
use cbx_host::test_support::{IsolatedTestDir, build_test_runtime, ingest_text};
use cbx_ui_core::test_support::acquire_headless_ui_test_lock;
use cbx_ui_core::test_support::{click_debug_selector, redraw_headless};
use cbx_ui_history::ContextMenuAction;
use cbx_ui_history::overlays::{BuiltContextMenu, ContextMenuItem, ContextMenuSection};
use cbx_ui_history::preview_cache::{
    compute_centered_scroll_top_index, compute_timeline_jump_fetch_limit,
    resolve_timeline_jump_target,
};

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

fn ingest_text_id(rt: &AppRuntime, text: &str, app_name: &str, ts_ms: i64) -> Option<ClipItemId> {
    let event = CapturedClipboardEvent {
        payload: ClipboardPayload::Text {
            plain: text.to_owned(),
        },
        native_formats: Vec::new(),
        source_app_name: Some(app_name.to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: ts_ms,
    };
    let res = rt.history().ingest_event(event);
    assert!(
        res.is_ok(),
        "ingest_event should succeed for test fixture: {res:?}"
    );
    res.ok().flatten()
}

fn find_menu_item(menu: &BuiltContextMenu, id: &str) -> Option<ContextMenuItem> {
    menu.sections.iter().find_map(|sec| match sec {
        ContextMenuSection::Item(item) if item.id == id => Some((**item).clone()),
        _ => None,
    })
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn counterexample_headless_dual_pane_right_click_keeps_context_menu_disabled(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("dual_pane_right_click_disabled");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = false;
        c.portable.smooth_collapse_animation = false;
    });

    ingest_text(&runtime, "first-dual-clip", "Editor", 1_700_000_010_000);
    let pass = "DualCtxVault!2026";
    assert!(
        runtime
            .history()
            .init_vault_with_passphrase(pass.as_bytes(), false)
            .is_ok()
    );
    assert!(
        runtime
            .history()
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

    // Dual-pane clip row right-click must NOT pop an inline or external context menu.
    right_click_debug_selector(&mut vcx, "clip-row-ix-0");
    assert!(vcx.debug_bounds("context-menu-card").is_none());
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_external_context_anchor_row()),
        None
    );

    // Dual-pane unlocked vault row right-click also keeps context menus disabled.
    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.test_switch_filter_tab(FilterTab::Accounts, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    right_click_debug_selector(&mut vcx, "vault-row-ix-0");
    assert!(vcx.debug_bounds("context-menu-card").is_none());
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_external_context_anchor_row()),
        None
    );

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn counterexample_headless_slim_mode_right_click_keeps_external_popup_routing_without_inline_overlap(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("slim_right_click_external_routing");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = true;
        c.portable.smooth_collapse_animation = false;
    });
    ingest_text(
        &runtime,
        "older-context-entry",
        "Terminal",
        1_700_000_020_000,
    );
    ingest_text(&runtime, "slim-context-clip", "Terminal", 1_700_000_030_000);

    cx.update(gpui_kit::init);
    let requests: Rc<RefCell<Vec<cbx_ui_core::view_types::PanelRequest>>> =
        Rc::new(RefCell::new(Vec::new()));
    let req_sink = Rc::clone(&requests);
    let panel_slot: Rc<RefCell<Option<gpui_kit::Entity<cbx_ui_history::HistoryPanel>>>> =
        Rc::new(RefCell::new(None));
    let panel_capture = Rc::clone(&panel_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(360.0), px(480.0)), move |window, cx| {
        cbx_ui_primitives::sync_component_theme(
            &cbx_ui_primitives::ThemePalette::resolve_for_config(
                &rt.config().snapshot_config(),
                window.appearance(),
            ),
            Some(window),
            cx,
        );
        let view = cx.new(|cx| {
            let mut p = crate::headless_harness_tests::test_history_panel(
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

    right_click_debug_selector(&mut vcx, "clip-row-ix-0");
    assert!(
        vcx.debug_bounds("context-menu-card").is_none(),
        "slim mode must NOT render an overlapping inline context menu"
    );
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_external_context_anchor_row()),
        Some(0)
    );
    use cbx_ui_core::view_types::PanelRequest::{
        CloseExternalContextMenu, OpenExternalContextMenu,
    };
    let last_open = || {
        requests
            .borrow()
            .iter()
            .rev()
            .find_map(|req| match req {
                OpenExternalContextMenu {
                    request_id,
                    row_index: 0,
                    ..
                } => Some(*request_id),
                _ => None,
            })
            .expect("right click emitted an open request for the first row")
    };
    let first = last_open();
    requests.borrow_mut().clear();
    right_click_debug_selector(&mut vcx, "clip-row-ix-0");
    let current = last_open();
    assert!(!requests.borrow().contains(&CloseExternalContextMenu));
    assert_ne!(first, current);
    vcx.update(|_, cx| {
        history.update(cx, |panel, cx| {
            assert!(panel.take_external_context_menu(first, 0, cx).is_none());
            assert!(panel.take_external_context_menu(current, 0, cx).is_some());
            assert!(panel.take_external_context_menu(current, 0, cx).is_none());
        });
    });
    right_click_debug_selector(&mut vcx, "clip-row-ix-0");
    let stale = last_open();
    vcx.update(|_, cx| {
        history.update(cx, |panel, cx| {
            let old_id = panel.test_first_clip_id().expect("original row");
            panel.test_set_search_query("older", cx);
            assert_ne!(old_id, panel.test_first_clip_id().expect("replacement row"));
            assert!(panel.build_context_menu_for_row(0).is_some());
            assert!(panel.take_external_context_menu(stale, 0, cx).is_none());
            assert_eq!(panel.test_external_context_anchor_row(), None);
            panel.test_set_search_query("", cx);
        });
    });
    redraw_headless(&mut vcx);
    right_click_debug_selector(&mut vcx, "clip-row-ix-0");
    let canceled = last_open();

    // Pressing Escape while the slim external context menu is anchored must request closing
    // the external menu first rather than hiding the main panel.
    requests.borrow_mut().clear();
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    vcx.update(|_, cx| {
        history.update(cx, |panel, cx| {
            assert!(panel.take_external_context_menu(canceled, 0, cx).is_none());
        });
    });
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_external_context_anchor_row()),
        None
    );
    assert!(requests.borrow().contains(&CloseExternalContextMenu));
    assert!(
        !requests
            .borrow()
            .contains(&cbx_ui_core::view_types::PanelRequest::HideWindow)
    );

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[test]
fn property_timeline_jump_policy_limit_and_centering_invariants() {
    // Unfiltered default `All` view hides the jump action for ordinary clips.
    assert_eq!(
        resolve_timeline_jump_target(FilterTab::All, None, "", None, false, true),
        None
    );
    assert_eq!(
        resolve_timeline_jump_target(FilterTab::All, None, "   ", None, false, false),
        None
    );

    // Any active search query (live or pending), group filter, or non-`All` tab enables jumping
    // ordinary clips back to the unfiltered `All` timeline.
    for (tab, group, query, pending) in [
        (FilterTab::All, None, "needle", None),
        (FilterTab::All, None, "#rust", None),
        (FilterTab::All, None, "", Some("pending")),
        (FilterTab::All, Some(GroupId(1)), "", None),
        (FilterTab::Text, None, "", None),
        (FilterTab::Image, None, "", None),
        (FilterTab::Code, None, "", None),
        (FilterTab::Files, None, "", None),
    ] {
        assert_eq!(
            resolve_timeline_jump_target(tab, group, query, pending, false, true),
            Some(FilterTab::All),
            "ordinary clip must jump to All from tab={tab:?} group={group:?} query={query:?} pending={pending:?}"
        );
    }

    // Favorited clips respect `hide_favorites_in_all`: when hidden from `All`, they never jump
    // into `All` (where they would vanish); instead they jump to `Favorites` only while filtered.
    assert_eq!(
        resolve_timeline_jump_target(FilterTab::Favorites, None, "", None, true, true),
        None
    );
    assert_eq!(
        resolve_timeline_jump_target(FilterTab::Favorites, None, "secret", None, true, true),
        Some(FilterTab::Favorites)
    );
    assert_eq!(
        resolve_timeline_jump_target(FilterTab::All, None, "fav-hit", None, true, true),
        Some(FilterTab::Favorites)
    );
    assert_eq!(
        resolve_timeline_jump_target(FilterTab::Favorites, None, "", None, true, false),
        Some(FilterTab::All)
    );

    // Fetch limit expansion always covers `pos + 1` plus trailing context within bounds.
    for pos in [0usize, 10, 119, 120, 150, 500, 2500, 9980] {
        let limit = compute_timeline_jump_fetch_limit(Some(pos), 120);
        assert!(limit >= 120);
        assert!(limit > pos);
        assert!(limit <= 10_000);
    }

    // Centered scroll top stays within `[0, total_rows - visible]` and keeps target centered.
    for total in [0usize, 1, 5, 12, 160] {
        for visible in [1usize, 6, 10] {
            for target in 0..total {
                let top = compute_centered_scroll_top_index(target, total, visible);
                assert!(top <= target);
                assert!(top <= total.saturating_sub(visible));
                assert!(target < top + visible || total <= visible);
            }
        }
    }
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn counterexample_headless_dual_pane_jump_to_timeline_from_search_loads_deep_history_and_hides_in_all(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("dual_pane_jump_to_timeline");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = false;
        c.portable.smooth_collapse_animation = false;
    });

    // Ingest 150 items (> INITIAL_FETCH_LIMIT = 120) so the sentinel lives deep in history (index 145).
    let mut deep_id = None;
    for i in 0..150_i64 {
        let text = if i == 4 {
            "ANCIENT_TIMELINE_SENTINEL_145 payload".to_owned()
        } else {
            format!("ordinary timeline clip #{i:03}")
        };
        let id = ingest_text_id(&runtime, &text, "Editor", 1_700_000_000_000 + i * 1_000);
        if i == 4 {
            deep_id = id;
        }
    }
    assert!(deep_id.is_some());
    let Some(deep_id) = deep_id else {
        return;
    };
    let group_res = runtime
        .history()
        .create_group("TimelineJumpGroup".to_owned());
    assert!(group_res.is_ok());
    let Ok(group_id) = group_res else {
        return;
    };
    assert!(
        runtime
            .history()
            .assign_group(deep_id, Some(group_id))
            .is_ok()
    );

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(860.0), px(540.0)), move |window, cx| {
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

    // 1. Default unfiltered `All` view must NOT render the jump-to-timeline button.
    assert!(
        vcx.debug_bounds("top-jump-timeline-chip").is_none(),
        "unfiltered All timeline must keep the right preview pane free of jump-to-timeline button"
    );
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_visible_row_count()),
        120
    );

    // 2. Filtering by group + live focused search input surfaces the deep sentinel and reveals `top-jump-timeline-chip`.
    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.test_set_active_group(Some(group_id), cx);
            panel.test_set_live_search_input_focused("ANCIENT_TIMELINE_SENTINEL_145", window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    vcx.update(|window, cx| {
        let p = history.read(cx);
        assert_eq!(p.test_selected_clip_id(), Some(deep_id));
        assert_eq!(
            p.test_search_input_value(cx),
            "ANCIENT_TIMELINE_SENTINEL_145"
        );
        assert!(p.test_is_search_focused(window, cx));
    });
    assert!(
        vcx.debug_bounds("top-jump-timeline-chip").is_some(),
        "filtered search result in dual-pane mode must render `top-jump-timeline-chip`"
    );

    // 3. Clicking `top-jump-timeline-chip` clears search/group/input, returns focus to panel host,
    //    switches to `All`, auto-expands past 120 rows, selects the exact deep item, scrolls to it,
    //    and hides the button again.
    click_debug_selector(&mut vcx, "top-jump-timeline-chip", Modifiers::none());
    redraw_headless(&mut vcx);

    vcx.update(|window, cx| {
        let p = history.read(cx);
        assert_eq!(p.test_active_tab(), FilterTab::All);
        assert_eq!(p.test_active_group(), None);
        assert_eq!(p.test_search_query(), "");
        assert_eq!(p.test_search_input_value(cx), "");
        assert!(
            !p.test_is_search_focused(window, cx),
            "jumping to timeline must return keyboard focus to panel root for immediate Up/Down browsing"
        );
        assert_eq!(p.test_selected_clip_id(), Some(deep_id));
        assert!(
            p.test_visible_row_count() >= 150,
            "jump to deep history must expand fetch window past INITIAL_FETCH_LIMIT, got {}",
            p.test_visible_row_count()
        );
        assert_eq!(p.test_active_index(), Some(145));
        assert!(
            p.test_logical_scroll_top_item() > 100,
            "list must scroll near the jumped deep row, got top={}",
            p.test_logical_scroll_top_item()
        );
    });
    assert!(
        vcx.debug_bounds("top-jump-timeline-chip").is_none(),
        "returning to unfiltered All timeline must hide `top-jump-timeline-chip`"
    );

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[gpui_kit::test]
fn counterexample_headless_slim_mode_context_menu_jump_to_timeline_and_filter_visibility(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("slim_jump_to_timeline");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = true;
        c.portable.smooth_collapse_animation = false;
    });

    let mut deep_id = None;
    for i in 0..136_i64 {
        let text = if i == 5 {
            "SLIM_DEEP_TIMELINE_NEEDLE_130".to_owned()
        } else {
            format!("slim history row #{i:03}")
        };
        let id = ingest_text_id(&runtime, &text, "Terminal", 1_700_100_000_000 + i * 1_000);
        if i == 5 {
            deep_id = id;
        }
    }
    assert!(deep_id.is_some());
    let Some(deep_id) = deep_id else {
        return;
    };

    cx.update(gpui_kit::init);
    let panel_slot: Rc<RefCell<Option<gpui_kit::Entity<cbx_ui_history::HistoryPanel>>>> =
        Rc::new(RefCell::new(None));
    let panel_capture = Rc::clone(&panel_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(360.0), px(480.0)), move |window, cx| {
        cbx_ui_primitives::sync_component_theme(
            &cbx_ui_primitives::ThemePalette::resolve_for_config(
                &rt.config().snapshot_config(),
                window.appearance(),
            ),
            Some(window),
            cx,
        );
        let view = cx.new(|cx| {
            crate::headless_harness_tests::test_history_panel(&rt, Rc::new(|_| {}), window, cx)
        });
        *panel_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let Some(history) = panel_slot.borrow_mut().take() else {
        return;
    };
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    redraw_headless(&mut vcx);

    // 1. Default unfiltered `All` timeline omits `ctx-jump-timeline`.
    let default_menu = vcx.read(|cx| history.read(cx).build_context_menu_for_row(0));
    assert!(default_menu.is_some());
    if let Some(menu) = default_menu {
        assert!(
            find_menu_item(&menu, "ctx-jump-timeline").is_none(),
            "unfiltered All timeline in slim mode must not show Jump to Timeline"
        );
    }

    // 2. Non-All tab (`Text`) and search state expose `ctx-jump-timeline`.
    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.test_switch_filter_tab(FilterTab::Text, cx);
            panel.test_set_search_query("SLIM_DEEP_TIMELINE_NEEDLE_130", cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    let filtered_menu = vcx.read(|cx| history.read(cx).build_context_menu_for_row(0));
    assert!(filtered_menu.is_some());
    if let Some(menu) = filtered_menu {
        assert!(
            find_menu_item(&menu, "ctx-jump-timeline").is_some(),
            "filtered slim context menu must expose ctx-jump-timeline"
        );
    }

    // 3. Executing the external context-menu action jumps to the deep timeline entry.
    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.execute_external_context_action(
                ContextMenuAction::ClipJumpToTimeline(deep_id),
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    let active_idx = vcx.read(|cx| {
        let p = history.read(cx);
        assert_eq!(p.test_active_tab(), FilterTab::All);
        assert_eq!(p.test_active_group(), None);
        assert_eq!(p.test_search_query(), "");
        assert_eq!(p.test_selected_clip_id(), Some(deep_id));
        assert!(p.test_visible_row_count() >= 136);
        assert_eq!(p.test_active_index(), Some(130));
        p.test_active_index().unwrap_or(0)
    });

    // 4. Once back on the unfiltered `All` timeline, the menu hides `ctx-jump-timeline` again.
    let post_jump_menu = vcx.read(|cx| history.read(cx).build_context_menu_for_row(active_idx));
    assert!(post_jump_menu.is_some());
    if let Some(menu) = post_jump_menu {
        assert!(
            find_menu_item(&menu, "ctx-jump-timeline").is_none(),
            "post-jump unfiltered All timeline must hide Jump to Timeline again"
        );
    }

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn counterexample_headless_source_window_title_renders_only_in_right_preview_and_hover_card(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("source_window_title_preview_and_hover");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = false;
        c.portable.smooth_collapse_animation = false;
        c.portable.mask_sensitive_preview = true;
    });

    let ingest_with_title =
        |text: &str, app: &str, title: Option<&str>, ts_ms: i64| -> Option<ClipItemId> {
            runtime
                .history()
                .ingest_event(CapturedClipboardEvent {
                    payload: ClipboardPayload::Text {
                        plain: text.to_owned(),
                    },
                    native_formats: Vec::new(),
                    source_app_name: Some(app.to_owned()),
                    source_app_id: None,
                    source_window_title: title.map(str::to_owned),
                    captured_at_ms: ts_ms,
                })
                .ok()
                .flatten()
        };

    // Row 2 (oldest): sensitive credential whose window title must be suppressed when masked.
    let sensitive_id = ingest_with_title(
        "ghp_0123456789abcdef0123456789abcdef0123",
        "chrome.exe",
        Some("API Tokens - GitHub - Google Chrome"),
        1_700_200_010_000,
    );
    // Row 1 (middle): pure app title redundant with `source_app_name` -> must stay hidden.
    let redundant_id = ingest_with_title(
        "redundant-app-title-clip",
        "Code",
        Some("Visual Studio Code"),
        1_700_200_020_000,
    );
    // Row 0 (newest): distinct cleaned window title -> visible in right preview & hover card only.
    let titled_id = ingest_with_title(
        "distinct-window-title-clip",
        "chrome.exe",
        Some("Issue #12 · GXSZone/ClipboardX - Google Chrome"),
        1_700_200_030_000,
    );
    assert!(sensitive_id.is_some() && redundant_id.is_some() && titled_id.is_some());
    let (Some(titled_id), Some(redundant_id), Some(sensitive_id)) =
        (titled_id, redundant_id, sensitive_id)
    else {
        return;
    };

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(860.0), px(540.0)), move |window, cx| {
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

    // 1. Dual-pane right preview renders `preview-source-window-title` for row 0 (distinct title).
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_selected_clip_id()),
        Some(titled_id)
    );
    assert!(
        vcx.debug_bounds("preview-source-window-title").is_some(),
        "right preview pane must render `preview-source-window-title` for distinct cleaned window title"
    );

    // 2. Selecting row 1 (redundant pure-app title) hides `preview-source-window-title`.
    vcx.simulate_keystrokes("down");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_selected_clip_id()),
        Some(redundant_id)
    );
    assert!(
        vcx.debug_bounds("preview-source-window-title").is_none(),
        "redundant pure-app window title must not render `preview-source-window-title`"
    );

    // 3. Selecting row 2 (masked sensitive token) suppresses `preview-source-window-title`.
    vcx.simulate_keystrokes("down");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_selected_clip_id()),
        Some(sensitive_id)
    );
    assert!(
        vcx.debug_bounds("preview-source-window-title").is_none(),
        "masked sensitive credential clip must suppress `preview-source-window-title`"
    );

    // 4. Verify slim HoverPreviewPopupView renders `hover-source-window-title` ONLY for titled_id.
    let render_hover_has_title = |target_id: ClipItemId, cx: &mut TestAppContext| -> bool {
        let Ok(item) = runtime.history().load_cold_clip(target_id) else {
            return false;
        };
        let prepared = cbx_ui_history::preview::PreparedPreview::from_item(&item);
        let content = cbx_ui_history::HoverPreviewContent::Clip {
            item: Rc::new(item),
            prepared: Rc::new(prepared),
            image: None,
            image_orig_dims: (0, 0),
        };
        let geometry = crate::hover_preview::compute_spec_geometry(&content);
        let spec = crate::hover_preview::HoverPreviewSpec {
            content,
            geometry,
            opened_on_left: false,
            anchor_row_center_y: 120,
        };
        let hover_port: Rc<dyn cbx_ui_core::view_ports::HoverPreviewPort> =
            crate::host_adapters::adapt_view_ports(
                Rc::clone(&runtime) as Rc<dyn cbx_ipc::host::HostPorts>,
                std::sync::Arc::clone(&runtime.platform),
            );
        let hov_handle = cx.open_window(size(px(480.0), px(520.0)), move |window, cx| {
            let view = cx.new(|cx| {
                crate::hover_preview::HoverPreviewPopupView::new(
                    hover_port,
                    spec,
                    Rc::new(std::cell::Cell::new(1)),
                    window,
                    cx,
                )
            });
            gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
        });
        let mut hov_vcx = VisualTestContext::from_window(hov_handle.into(), cx);
        redraw_headless(&mut hov_vcx);
        hov_vcx.debug_bounds("hover-source-window-title").is_some()
    };

    assert!(
        render_hover_has_title(titled_id, cx),
        "slim HoverPreviewPopupView must render `hover-source-window-title` for distinct cleaned window title"
    );
    assert!(
        !render_hover_has_title(redundant_id, cx),
        "slim HoverPreviewPopupView must omit `hover-source-window-title` when redundant with source_app_name"
    );
    assert!(
        !render_hover_has_title(sensitive_id, cx),
        "slim HoverPreviewPopupView must suppress `hover-source-window-title` for masked sensitive clips"
    );

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[gpui_kit::test]
fn counterexample_headless_timeline_jump_protects_selection_highlight_against_immediate_hover(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("timeline_jump_hover_guard");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = true;
        c.portable.smooth_collapse_animation = false;
    });

    let mut deep_id = None;
    for i in 0..40 {
        let body = if i == 10 {
            "HOVER_GUARD_TARGET_CLIP".to_owned()
        } else {
            format!("hover-guard-filler-{i:03}")
        };
        let id = runtime
            .history()
            .ingest_event(CapturedClipboardEvent {
                payload: ClipboardPayload::Text { plain: body },
                native_formats: Vec::new(),
                source_app_name: Some("Editor".to_owned()),
                source_app_id: None,
                source_window_title: None,
                captured_at_ms: 1_700_300_000_000 + i64::from(i) * 1000,
            })
            .ok()
            .flatten();
        if i == 10 {
            deep_id = id;
        }
    }
    let Some(deep_id) = deep_id else {
        return;
    };

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(380.0), px(460.0)), move |window, cx| {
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

    // Filter down to the target clip, then jump to the unfiltered All timeline.
    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.test_set_search_query("HOVER_GUARD_TARGET_CLIP", cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.execute_external_context_action(
                ContextMenuAction::ClipJumpToTimeline(deep_id),
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    let target_idx = vcx.read(|cx| history.read(cx).test_active_index());
    assert_eq!(target_idx, Some(29));

    // Immediate passive hover over an unrelated row (even 2s later without moving the pointer)
    // must NOT steal `active_index` away from the jumped target row.
    let other_row = 24usize;
    vcx.update(|_, cx| {
        history.update(cx, |panel, cx| {
            panel.test_simulate_pointer_move((100.0, 100.0));
            panel.test_simulate_row_hover(other_row, true, std::time::Instant::now(), cx);
        });
    });
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_index()),
        Some(29),
        "immediate hover after timeline jump must keep target row highlighted"
    );

    // Deliberate pointer movement >= 6pt causally releases the deadzone guard with zero wait so
    // normal hover selection resumes immediately.
    vcx.update(|_, cx| {
        history.update(cx, |panel, cx| {
            panel.test_simulate_pointer_move((112.0, 100.0));
            panel.test_simulate_row_hover(other_row, true, std::time::Instant::now(), cx);
        });
    });
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_index()),
        Some(other_row),
        "hover must update active_index immediately once pointer moves beyond the 6pt deadzone"
    );

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[gpui_kit::test]
fn counterexample_headless_reclicking_active_filter_tab_scrolls_history_and_vault_to_top(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("reclick_active_tab_scroll_top");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = false;
        c.portable.smooth_collapse_animation = false;
    });

    for i in 0..45 {
        ingest_text(
            &runtime,
            &format!("scroll-top-item-{i:03}"),
            "Editor",
            1_700_400_000_000 + i * 1000,
        );
    }

    // Also populate vault accounts so `FilterTab::Accounts` re-click scroll-to-top is verified.
    let vault_ready = runtime
        .history()
        .init_vault_with_passphrase(b"TestPassphrase#123", false)
        .is_ok();
    assert!(vault_ready);
    for i in 0..25 {
        let _ = runtime.history().create_vault_entry(VaultEntryDraft {
            title: format!("Account {i:02}"),
            username: format!("user{i:02}@example.test"),
            password: format!("Secret#{i:02}"),
            login_url: format!("https://example-{i:02}.test"),
            category: VaultCategory::Common,
            totp_secret: String::new(),
            note: String::new(),
            auto_submit: false,
        });
    }

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(820.0), px(480.0)), move |window, cx| {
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

    // 1. Ordinary history tab (`All`): scroll down, re-click `All` -> jumps back to row 0.
    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.test_scroll_to_item(25, cx);
        });
        let _ = window.draw(cx);
    });
    redraw_headless(&mut vcx);
    assert!(
        vcx.read(|cx| history.read(cx).test_logical_scroll_top_item()) > 0,
        "precondition: history list must be scrolled away from top"
    );

    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.test_switch_filter_tab(FilterTab::All, cx);
        });
        let _ = window.draw(cx);
    });
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_tab()),
        FilterTab::All
    );
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_logical_scroll_top_item()),
        0,
        "re-clicking active All tab must scroll history list back to top"
    );

    // 2. Vault accounts tab (`Accounts`): switch, scroll down, re-click `Accounts` -> jumps back to row 0.
    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.test_switch_filter_tab(FilterTab::Accounts, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert!(vcx.read(|cx| history.read(cx).test_visible_row_count()) >= 20);

    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.test_scroll_to_item(15, cx);
        });
        let _ = window.draw(cx);
    });
    redraw_headless(&mut vcx);
    assert!(
        vcx.read(|cx| history.read(cx).test_logical_scroll_top_item()) > 0,
        "precondition: vault list must be scrolled away from top"
    );

    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.test_switch_filter_tab(FilterTab::Accounts, cx);
        });
        let _ = window.draw(cx);
    });
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_tab()),
        FilterTab::Accounts
    );
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_logical_scroll_top_item()),
        0,
        "re-clicking active Accounts tab must scroll vault list back to top"
    );

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

fn verify_popover_duplicate_create_and_escape(
    vcx: &mut VisualTestContext,
    history: &gpui_kit::Entity<cbx_ui_history::HistoryPanel>,
) {
    use cbx_ui_history::group_popover::GroupPopoverMode;

    // 2. Duplicate create surfaces an inline error, and first Esc exits only Creating while keeping
    //    the popover open; second Esc dismisses the popover.
    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.test_begin_popover_group_create(window, cx);
            panel.test_set_group_input_text("  Work  ", window, cx);
            panel.test_commit_group_input(window, cx);
        });
        let _ = window.draw(cx);
    });
    redraw_headless(vcx);
    let (open, mode, err) = vcx.read(|cx| history.read(cx).test_group_popover_state());
    assert!(open);
    assert_eq!(mode, GroupPopoverMode::Creating);
    assert!(err.is_some());

    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    redraw_headless(vcx);
    let (open, mode, err) = vcx.read(|cx| history.read(cx).test_group_popover_state());
    assert!(
        open,
        "first Esc must return to Browse without closing popover"
    );
    assert_eq!(mode, GroupPopoverMode::Browse);
    assert!(err.is_none());

    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    redraw_headless(vcx);
    let (open, _, _) = vcx.read(|cx| history.read(cx).test_group_popover_state());
    assert!(!open, "second Esc must close the popover");
}

#[gpui_kit::test]
fn counterexample_headless_group_popover_supports_inline_create_rename_conflict_and_delete_confirm(
    cx: &mut TestAppContext,
) {
    use cbx_ui_history::group_popover::GroupPopoverMode;

    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("group_popover_crud_and_escape");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = false;
        c.portable.smooth_collapse_animation = false;
    });

    cx.update(gpui_kit::init);
    let panel_slot: Rc<RefCell<Option<gpui_kit::Entity<cbx_ui_history::HistoryPanel>>>> =
        Rc::new(RefCell::new(None));
    let panel_capture = Rc::clone(&panel_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(800.0), px(520.0)), move |window, cx| {
        cbx_ui_primitives::sync_component_theme(
            &cbx_ui_primitives::ThemePalette::resolve_for_config(
                &rt.config().snapshot_config(),
                window.appearance(),
            ),
            Some(window),
            cx,
        );
        let view = cx.new(|cx| {
            crate::headless_harness_tests::test_history_panel(&rt, Rc::new(|_| {}), window, cx)
        });
        *panel_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let Some(history) = panel_slot.borrow_mut().take() else {
        return;
    };
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    redraw_headless(&mut vcx);

    // 1. Even with zero history items, creating a group directly from the popover works.
    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.test_open_group_popover(window, cx);
            panel.test_begin_popover_group_create(window, cx);
            assert!(panel.is_editing_inline_form());
            assert!(panel.is_subform_focused(window, cx));
            panel.test_set_group_input_text("Work", window, cx);
            panel.test_commit_group_input(window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    let (open, mode, err, groups) = vcx.read(|cx| {
        let p = history.read(cx);
        let (o, m, e) = p.test_group_popover_state();
        (o, m, e, p.test_groups())
    });
    assert!(open);
    assert_eq!(mode, GroupPopoverMode::Browse);
    assert!(err.is_none());
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].name, "Work");
    let work_gid = groups[0].id;

    verify_popover_duplicate_create_and_escape(&mut vcx, &history);

    // 3. Seed a second group and an assigned clip, filter by Work, then test duplicate rename block
    //    and successful inline rename.
    let personal_gid = runtime
        .history()
        .create_group("Personal".to_owned())
        .unwrap_or(cbx_domain::GroupId(0));
    let clip_id = ingest_text_id(&runtime, "grouped-ui-clip", "Editor", 1_700_500_000_000);
    assert!(clip_id.is_some());
    if let Some(cid) = clip_id {
        let _ = runtime.history().assign_group(cid, Some(work_gid));
    }

    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.test_set_active_group(Some(work_gid), cx);
            panel.test_open_group_popover(window, cx);
            panel.test_begin_popover_group_rename(work_gid, window, cx);
            panel.test_set_group_input_text("Personal", window, cx);
            panel.test_commit_group_input(window, cx);
        });
        let _ = window.draw(cx);
    });
    redraw_headless(&mut vcx);
    let (_, mode, err) = vcx.read(|cx| history.read(cx).test_group_popover_state());
    assert_eq!(mode, GroupPopoverMode::Renaming(work_gid));
    assert!(
        err.is_some(),
        "renaming to existing sibling must report conflict"
    );

    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.test_set_group_input_text("Architecture", window, cx);
            panel.test_commit_group_input(window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    let (mode, err, groups, active_grp, visible_rows) = vcx.read(|cx| {
        let p = history.read(cx);
        let (_, m, e) = p.test_group_popover_state();
        (
            m,
            e,
            p.test_groups(),
            p.test_active_group(),
            p.test_visible_row_count(),
        )
    });
    assert_eq!(mode, GroupPopoverMode::Browse);
    assert!(err.is_none());
    assert!(
        groups
            .iter()
            .any(|g| g.id == work_gid && g.name == "Architecture")
    );
    assert!(
        groups
            .iter()
            .any(|g| g.id == personal_gid && g.name == "Personal")
    );
    assert_eq!(active_grp, Some(work_gid));
    assert_eq!(visible_rows, 1);

    // 4. Delete requires explicit confirmation: entering ConfirmDelete keeps the group until
    //    confirmed, Esc cancels cleanly, and confirming deletes the group while preserving the clip.
    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.test_begin_popover_group_delete_confirm(work_gid, window, cx);
        });
        let _ = window.draw(cx);
    });
    redraw_headless(&mut vcx);
    let (_, mode, _) = vcx.read(|cx| history.read(cx).test_group_popover_state());
    assert_eq!(mode, GroupPopoverMode::ConfirmDelete(work_gid));
    assert!(
        vcx.read(|cx| history.read(cx).test_groups())
            .iter()
            .any(|g| g.id == work_gid)
    );

    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_group_popover_state().1),
        GroupPopoverMode::Browse
    );
    assert!(
        vcx.read(|cx| history.read(cx).test_groups())
            .iter()
            .any(|g| g.id == work_gid),
        "Esc during delete confirmation must cancel without deleting group"
    );

    vcx.update(|window, cx| {
        history.update(cx, |panel, cx| {
            panel.test_begin_popover_group_delete_confirm(work_gid, window, cx);
            panel.test_confirm_popover_group_delete(work_gid, window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    vcx.read(|cx| {
        let p = history.read(cx);
        assert_eq!(p.test_group_popover_state().1, GroupPopoverMode::Browse);
        assert!(!p.test_groups().iter().any(|g| g.id == work_gid));
        assert_eq!(
            p.test_active_group(),
            None,
            "deleting the active filtered group must reset active_group to None"
        );
        assert_eq!(
            p.test_visible_row_count(),
            1,
            "clips in a deleted group must remain in history as ungrouped"
        );
    });

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn counterexample_headless_narrow_dual_pane_dock_and_clean_popover_stay_within_bounds(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("narrow_dual_dock_clean_bounds");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = false;
        c.portable.smooth_collapse_animation = false;
        c.window.remembered_slim_width = Some(350.0);
        c.window.remembered_dual_width = Some(640.0);
    });

    ingest_text(
        &runtime,
        "narrow dual pane action dock and text clean popover bounds check",
        "Editor",
        1_700_000_050_000,
    );
    let _ = runtime.history().sync_barrier();

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let pad = cbx_ui_core::platform_bridge::window_shadow_margin() * 2.0;
    let total_w = 640.0 + pad;
    let total_h = 480.0 + pad;
    let handle = cx.open_window(size(px(total_w), px(total_h)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt, window, cx));
        *ws_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let Some(_workspace) = ws_slot.borrow_mut().take() else {
        return;
    };
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    redraw_headless(&mut vcx);

    let max_visible_right = px(total_w - cbx_ui_core::platform_bridge::window_shadow_margin());
    let expected_dock_ids = [
        "preview-act-paste",
        "preview-act-paste-plain",
        "preview-act-clean",
        "preview-act-pin-screen",
        "preview-act-top-pin",
        "preview-act-favorite",
        "preview-act-alias",
        "preview-act-edit",
        "preview-act-del",
    ];
    for selector in expected_dock_ids {
        let bounds = vcx.debug_bounds(selector);
        assert!(
            bounds.is_some(),
            "narrow dual pane must still render `{selector}` without dropping actions"
        );
        if let Some(b) = bounds {
            assert!(
                b.right() <= max_visible_right + px(0.5),
                "narrow dual pane button `{selector}` clipped past right edge: right={:?}, limit={max_visible_right:?}",
                b.right()
            );
        }
    }

    let paste_bounds = vcx.debug_bounds("preview-act-paste");
    if let Some(paste) = paste_bounds {
        for sibling in [
            "preview-act-paste-plain",
            "preview-act-clean",
            "preview-act-pin-screen",
            "preview-act-top-pin",
            "preview-act-favorite",
            "preview-act-alias",
            "preview-act-edit",
            "preview-act-del",
        ] {
            if let Some(sb) = vcx.debug_bounds(sibling) {
                let delta = (f32::from(paste.size.height) - f32::from(sb.size.height)).abs();
                assert!(
                    delta <= 0.5,
                    "primary Paste height ({:?}) must match sibling `{sibling}` height ({:?}) across narrow dock tiers",
                    paste.size.height,
                    sb.size.height
                );
            }
        }
    }
    click_debug_selector(&mut vcx, "preview-act-clean", Modifiers::none());
    let clean_card_bounds = vcx.debug_bounds("shared-text-clean-card");
    assert!(
        clean_card_bounds.is_some(),
        "clicking preview-act-clean must open shared-text-clean-card"
    );
    if let (Some(card), Some(paste)) = (clean_card_bounds, paste_bounds) {
        assert!(
            card.right() <= max_visible_right + px(0.5),
            "clean popover clipped past right window edge: right={:?}, limit={max_visible_right:?}",
            card.right()
        );
        assert!(
            card.bottom() <= paste.top() - px(6.0),
            "clean popover overlapped bottom Action Dock: card_bottom={:?}, paste_top={:?}",
            card.bottom(),
            paste.top()
        );
    }

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[gpui_kit::test]
fn counterexample_headless_border_resize_blocks_capsule_collapse_and_heals_oversized_capsule(
    cx: &mut TestAppContext,
) {
    use std::time::{Duration, Instant};

    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("resize_blocks_capsule_collapse");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.config().update_config(|c| {
        c.window.is_compact_mode = false;
        c.portable.smooth_collapse_animation = false;
        c.portable.capsule_collapse_delay_ms = 0;
    });

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let pad = cbx_ui_core::platform_bridge::window_shadow_margin() * 2.0;
    let handle = cx.open_window(size(px(700.0 + pad), px(440.0 + pad)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt, window, cx));
        *ws_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let Some(workspace) = ws_slot.borrow_mut().take() else {
        return;
    };
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    redraw_headless(&mut vcx);

    // 1. Hover-expanded panel with an active OS border resize loop must NEVER collapse to capsule
    //    even when the cursor swings outside the right edge or `enter_mini_capsule_idle` is called.
    cbx_platform_shared::global_window_chrome().set_main_os_size_move_active(true);
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.test_simulate_hover_expanded_with_passive_focus(cx);
            assert!(ws.is_blur_exempt(cx));
            let now = Instant::now();
            let _ = ws.tick_capsule_hover(now, Some(false), window, cx);
            let _ =
                ws.tick_capsule_hover(now + Duration::from_millis(250), Some(false), window, cx);
            ws.enter_mini_capsule_idle(window, cx);
            assert!(
                !ws.test_is_mini_capsule_idle() && !ws.test_is_closing_to_capsule_idle(),
                "active OS border resize must block capsule collapse and morphing"
            );
        });
    });
    cbx_platform_shared::global_window_chrome().set_main_os_size_move_active(false);

    // 2. Render self-healing invariant: if `MiniCapsuleIdle` is ever paired with a full 700x440
    //    viewport while the user is holding an OS border resize, rendering immediately heals it
    //    back to `FullPanel` instead of stretching a white capsule across the entire window.
    cbx_platform_shared::global_window_chrome().set_main_os_size_move_active(true);
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.test_enter_capsule_stage_immediate(window, cx);
            assert!(ws.test_is_mini_capsule_idle());
        });
    });
    redraw_headless(&mut vcx);
    cbx_platform_shared::global_window_chrome().set_main_os_size_move_active(false);
    vcx.read(|cx| {
        assert!(
            !workspace.read(cx).test_is_mini_capsule_idle(),
            "oversized 700x440 viewport in MiniCapsuleIdle during resize must self-heal back to FullPanel"
        );
    });

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}
