//! Headless GPUI regression tests for image zoom centering, slim-mode topbar stripping,
//! storage feedback controls, and dual-pane batch management workflows.

use std::cell::RefCell;
use std::rc::Rc;

use cbx_domain::{CapturedClipboardEvent, ClipboardPayload, SettingsTab};
use gpui_kit::{AppContext, Modifiers, Styled, TestAppContext, VisualTestContext, px, size};

use crate::AppWorkspaceView;
use cbx_host::test_support::{IsolatedTestDir, build_test_runtime, ingest_text};
use cbx_ui_core::test_support::acquire_headless_ui_test_lock;
use cbx_ui_core::test_support::{click_debug_selector, redraw_headless};

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn counterexample_slim_topbar_image_zoom_credits_and_settings_width_invariants(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("slim_topbar_img_zoom_credits");
    let runtime = build_test_runtime(&dir).expect("bootstrap isolated runtime");
    let prior_clip = runtime.platform.read_clipboard_snapshot().ok().flatten();
    runtime
        .config()
        .update_config(|c| c.portable.smooth_collapse_animation = false);

    let png_bytes = include_bytes!("../../../assets/brand/tray_icon_64.png").to_vec();
    let img_event = CapturedClipboardEvent {
        payload: ClipboardPayload::Image {
            png_bytes,
            width: 1080,
            height: 1920,
        },
        native_formats: Vec::new(),
        source_app_name: Some("Snipaste".to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: 1_700_000_500_000,
    };
    assert!(runtime.history().ingest_event(img_event).is_ok());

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
    let workspace = ws_slot.borrow_mut().take().expect("mount test entity");

    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    redraw_headless(&mut vcx);

    assert!(vcx.debug_bounds("top-img-fit-chip").is_some());
    assert!(vcx.debug_bounds("top-img-scale-chip").is_some());
    let fit_bounds = vcx.debug_bounds("preview-img-fit-box");
    assert!(
        fit_bounds
            .is_some_and(|b| f32::from(b.size.width) > 100.0 && f32::from(b.size.height) > 80.0),
        "fit image preview container collapsed: {fit_bounds:?}"
    );
    click_debug_selector(&mut vcx, "top-img-scale-chip", Modifiers::none());
    redraw_headless(&mut vcx);
    let scroll_bounds = vcx.debug_bounds("preview-img-actual-scroll");
    let node_bounds = vcx.debug_bounds("preview-img-actual-node");
    assert!(
        scroll_bounds
            .is_some_and(|b| f32::from(b.size.width) > 100.0 && f32::from(b.size.height) > 80.0),
        "1:1 actual-size image preview container collapsed to empty bounds: {scroll_bounds:?}"
    );
    if let (Some(sb), Some(nb)) = (scroll_bounds, node_bounds) {
        assert_eq!(
            (f32::from(nb.size.width), f32::from(nb.size.height)),
            (1080.0, 1920.0)
        );
        let sb_cx = f32::from(sb.origin.x) + f32::from(sb.size.width) * 0.5;
        let sb_cy = f32::from(sb.origin.y) + f32::from(sb.size.height) * 0.5;
        let nb_cx = f32::from(nb.origin.x) + f32::from(nb.size.width) * 0.5;
        let nb_cy = f32::from(nb.origin.y) + f32::from(nb.size.height) * 0.5;
        assert!(
            (nb_cx - sb_cx).abs() <= 1.5 && (nb_cy - sb_cy).abs() <= 1.5,
            "1:1 image node must center symmetrically inside viewport: viewport={sb:?}, node={nb:?}"
        );
    } else {
        panic!("missing 1:1 image node bounds: {node_bounds:?}");
    }
    click_debug_selector(&mut vcx, "top-img-fit-chip", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(vcx.debug_bounds("preview-img-fit-box").is_some());

    let history = vcx.read(|cx| workspace.read(cx).test_history());
    assert!(vcx.debug_bounds("topbar-toolbox-btn").is_some());
    click_debug_selector(&mut vcx, "topbar-toolbox-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(vcx.debug_bounds("topbar-queue-record-btn").is_some());
    assert!(vcx.debug_bounds("topbar-batch-manage-btn").is_some());
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.apply_slim_mode(true, window, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("topbar-toolbox-btn").is_some());
    assert!(vcx.debug_bounds("btn-compact").is_some());
    assert!(vcx.debug_bounds("btn-settings").is_none());
    assert!(vcx.debug_bounds("topbar-batch-manage-btn").is_none());

    runtime.config().update_config(|c| {
        c.window.is_compact_mode = true;
        c.portable.blur_behavior = cbx_domain::WindowBlurBehavior::AutoHide;
    });
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.open_settings(Some(SettingsTab::AboutUpdates), window, cx)
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.read(|cx| workspace.read(cx).is_on_settings()));
    assert!(vcx.debug_bounds("about-notices-btn").is_some());

    click_debug_selector(&mut vcx, "about-notices-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(vcx.debug_bounds("settings-credits-island").is_some());

    click_debug_selector(&mut vcx, "credits-back-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(vcx.debug_bounds("settings-credits-island").is_none());

    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.open_settings(Some(SettingsTab::StorageBackup), window, cx)
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("settings-prune-now").is_some());
    assert!(vcx.debug_bounds("settings-reclaim-disk-space").is_some());
    assert!(
        vcx.debug_bounds("settings-retention-status-banner")
            .is_none()
    );

    click_debug_selector(&mut vcx, "settings-prune-now", Modifiers::none());
    redraw_headless(&mut vcx);
    let island_bounds = vcx.debug_bounds("settings-content-island");
    let inline_banner = vcx.debug_bounds("settings-retention-status-banner");
    let toast_pill = vcx.debug_bounds("settings-feedback-toast");
    assert!(
        inline_banner.is_some() && toast_pill.is_some(),
        "storage prune button rendered no visible feedback: inline={inline_banner:?}, toast={toast_pill:?}"
    );
    if let (Some(ib), Some(tb)) = (island_bounds, toast_pill) {
        assert!(
            f32::from(tb.origin.y) + f32::from(tb.size.height)
                <= f32::from(ib.origin.y) + f32::from(ib.size.height) + 1.0,
            "floating feedback toast overflowed below visible settings island: island={ib:?}, toast={tb:?}"
        );
    }

    click_debug_selector(&mut vcx, "settings-reclaim-disk-space", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(
        vcx.debug_bounds("settings-retention-status-banner")
            .is_some()
    );
    assert!(vcx.debug_bounds("settings-feedback-toast").is_some());

    if let Some(prev) = prior_clip {
        let _ = runtime.platform.write_clipboard(&prev);
    }
    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn headless_dual_pane_batch_manage_select_delete_undo_and_slim_isolation(cx: &mut TestAppContext) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("dual_batch_manage_isolation");
    let runtime = build_test_runtime(&dir).expect("bootstrap isolated runtime");
    let prior_clip = runtime.platform.read_clipboard_snapshot().ok().flatten();
    runtime.config().update_config(|c| {
        c.portable.smooth_collapse_animation = false;
        c.portable.hide_favorites_in_all = false;
    });

    ingest_text(&runtime, "pinned-protected", "Notes", 1_700_000_001_000);
    ingest_text(&runtime, "starred-protected", "Notes", 1_700_000_002_000);
    ingest_text(&runtime, "temp-alpha", "Editor", 1_700_000_003_000);
    ingest_text(&runtime, "temp-beta", "Browser", 1_700_000_004_000);
    let _ = runtime.history().sync_barrier();
    let snap = runtime.history().render_snapshot();
    if let Some(pin_id) = snap
        .clips
        .iter()
        .find(|c| c.preview_text.contains("pinned-protected"))
        .map(|c| c.id)
    {
        let _ = runtime.history().pin_item(pin_id);
    }
    if let Some(fav_id) = snap
        .clips
        .iter()
        .find(|c| c.preview_text.contains("starred-protected"))
        .map(|c| c.id)
    {
        let _ = runtime.history().toggle_favorite(fav_id);
    }
    let _ = runtime.history().sync_barrier();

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
    let workspace = ws_slot.borrow_mut().take().expect("mount test entity");
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    redraw_headless(&mut vcx);
    let history = vcx.read(|cx| workspace.read(cx).test_history());
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_clip_count()), 4);

    click_debug_selector(&mut vcx, "topbar-toolbox-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    click_debug_selector(&mut vcx, "topbar-batch-manage-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(vcx.read(|cx| history.read(cx).test_is_batch_manage_mode()));
    assert!(vcx.debug_bounds("batch-manage-header-strip").is_some());
    assert!(vcx.debug_bounds("right-pane-batch-dock").is_some());

    click_debug_selector(&mut vcx, "batch-select-all-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    click_debug_selector(&mut vcx, "multi-batch-delete-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_clip_count()), 2);

    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.test_undo_last_delete(cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_clip_count()), 4);

    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.apply_slim_mode(true, window, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(!vcx.read(|cx| history.read(cx).test_is_batch_manage_mode()));
    assert!(vcx.debug_bounds("batch-manage-header-strip").is_none());
    assert!(vcx.debug_bounds("right-pane-batch-dock").is_none());

    if let Some(prev) = prior_clip {
        let _ = runtime.platform.write_clipboard(&prev);
    }
    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn counterexample_slim_mode_toolbox_and_shortcut_open_group_popover(cx: &mut TestAppContext) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("slim_group_popover");
    let runtime = build_test_runtime(&dir).expect("bootstrap isolated runtime");
    let prior_clip = runtime.platform.read_clipboard_snapshot().ok().flatten();
    runtime.config().update_config(|c| {
        c.portable.smooth_collapse_animation = false;
        c.portable.hide_favorites_in_all = false;
        c.window.is_compact_mode = true;
    });

    ingest_text(&runtime, "slim-alpha-clip", "Notes", 1_700_300_001_000);
    ingest_text(&runtime, "slim-beta-clip", "Editor", 1_700_300_002_000);
    let _ = runtime.history().sync_barrier();
    let snap = runtime.history().render_snapshot();
    let alpha_id = snap
        .clips
        .iter()
        .find(|c| c.preview_text.contains("slim-alpha-clip"))
        .map(|c| c.id);
    assert!(alpha_id.is_some(), "expected alpha clip id");

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(300.0), px(520.0)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt, window, cx));
        *ws_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let workspace = ws_slot.borrow_mut().take().expect("mount test entity");
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    redraw_headless(&mut vcx);

    let history = vcx.read(|cx| workspace.read(cx).test_history());
    assert!(vcx.read(|cx| history.read(cx).is_slim()));
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_clip_count()), 2);

    // 1. Click toolbox -> "Group Filter & Manage" in slim mode must visibly render the popover
    //    within the 300px slim viewport bounds.
    click_debug_selector(&mut vcx, "topbar-toolbox-btn", Modifiers::none());
    redraw_headless(&mut vcx);
    click_debug_selector(&mut vcx, "filter-group-dropdown-btn", Modifiers::none());
    redraw_headless(&mut vcx);

    let Some(pop_bounds) = vcx.debug_bounds("group-popover-card") else {
        panic!("group-popover-card must render in slim mode after clicking toolbox group item");
    };
    assert!(
        f32::from(pop_bounds.origin.x) >= 0.0 && f32::from(pop_bounds.right()) <= 300.0,
        "group-popover-card must stay inside 300px slim viewport without clipping: {pop_bounds:?}"
    );
    assert!(vcx.debug_bounds("group-pop-new").is_some());

    // 2. Create a new group inline inside the slim popover, assign a clip, and filter by it.
    click_debug_selector(&mut vcx, "group-pop-new", Modifiers::none());
    redraw_headless(&mut vcx);
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_set_group_input_text("SlimFocus", window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    click_debug_selector(&mut vcx, "group-pop-create-save", Modifiers::none());
    redraw_headless(&mut vcx);

    let created_group = vcx
        .read(|cx| history.read(cx).test_groups())
        .into_iter()
        .find(|g| g.name == "SlimFocus");
    let Some(group) = created_group else {
        panic!("expected newly created SlimFocus group in slim popover");
    };
    if let Some(cid) = alpha_id {
        assert!(runtime.history().assign_group(cid, Some(group.id)).is_ok());
        let _ = runtime.history().sync_barrier();
    }

    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.refresh_items(cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(group.id.0, 1, "first created group should have id 1");
    let Some(row_bounds) = vcx.debug_bounds("group-pop-1") else {
        panic!("expected `group-pop-1` row inside slim group popover");
    };
    vcx.simulate_mouse_down(
        row_bounds.center(),
        gpui_kit::MouseButton::Left,
        Modifiers::none(),
    );
    vcx.simulate_mouse_up(
        row_bounds.center(),
        gpui_kit::MouseButton::Left,
        Modifiers::none(),
    );
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_group()),
        Some(group.id),
        "clicking a group row inside slim popover must activate group filtering"
    );
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_visible_clip_count()),
        1,
        "group filter in slim mode must narrow list rows to the selected group"
    );
    assert!(
        vcx.debug_bounds("group-popover-card").is_none(),
        "selecting a group should dismiss the popover"
    );

    // 3. Pressing ToggleGroupFilter (`Ctrl/Cmd+K`) in slim mode must toggle the same popover.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            let _ = h.dispatch_shortcut_action(
                cbx_domain::ShortcutAction::ToggleGroupFilter,
                false,
                true,
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(
        vcx.debug_bounds("group-popover-card").is_some(),
        "ShortcutAction::ToggleGroupFilter must open group-popover-card in slim mode"
    );

    // 4. First Esc closes the popover, second Esc clears the active group filter in slim mode.
    vcx.simulate_keystrokes("escape");
    redraw_headless(&mut vcx);
    assert!(vcx.debug_bounds("group-popover-card").is_none());
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_group()),
        Some(group.id)
    );

    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            let _ = h.dispatch_shortcut_action(
                cbx_domain::ShortcutAction::HideOrClearSearch,
                false,
                true,
                window,
                cx,
            );
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(vcx.read(|cx| history.read(cx).test_active_group()), None);
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_clip_count()), 2);

    if let Some(prev) = prior_clip {
        let _ = runtime.platform.write_clipboard(&prev);
    }
    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}
#[gpui_kit::test]
fn counterexample_batch_tag_failure_preserves_tag_input_until_commit_succeeds(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("batch_tag_input_preservation");
    let runtime = build_test_runtime(&dir).expect("bootstrap isolated runtime");
    runtime.config().update_config(|c| {
        c.portable.smooth_collapse_animation = false;
    });

    let clip_id = match runtime.history().create_text_item(
        "tag-input-preservation-clip".to_owned(),
        String::new(),
        None,
    ) {
        Ok(id) => id,
        Err(err) => panic!("create_text_item failed: {err}"),
    };
    let clip_ok = match runtime.history().create_text_item(
        "tag-input-healthy-clip".to_owned(),
        String::new(),
        None,
    ) {
        Ok(id) => id,
        Err(err) => panic!("create_text_item failed: {err}"),
    };
    let _ = runtime.history().sync_barrier();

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
    let workspace = ws_slot.borrow_mut().take().expect("mount test entity");
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    redraw_headless(&mut vcx);

    let history = vcx.read(|cx| workspace.read(cx).test_history());

    // 1. Open tag modal for `clip_id`, then delete the clip underneath so `add_item_tags` fails.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_open_tag_modal_for_clip(clip_id, window, cx)
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(
        runtime
            .history()
            .execute_delete_item(cbx_domain::DeleteItemCommand::new(clip_id))
            .is_committed()
    );

    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_set_tag_input_and_commit("alpha, beta", window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_tag_input_value(cx)),
        "alpha, beta",
        "failed batch tag submission must keep the user's input intact"
    );

    // 2. Open tag modal on a healthy clip and commit the same batch; input clears and both tags persist.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_open_tag_modal_for_clip(clip_ok, window, cx)
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_set_tag_input_and_commit("alpha, beta", window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_tag_input_value(cx)),
        "",
        "successful batch tag submission must clear the tag input"
    );
    let persisted = runtime
        .history()
        .load_cold_clip(clip_ok)
        .map(|it| it.summary.tags)
        .unwrap_or_default();
    assert_eq!(persisted, vec!["alpha".to_owned(), "beta".to_owned()]);

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}
