//! Headless GPUI regression tests for image zoom centering, slim-mode topbar stripping,
//! storage feedback controls, and dual-pane batch management workflows.

use std::cell::RefCell;
use std::rc::Rc;

use cbx_model::{CapturedClipboardEvent, ClipboardPayload, SettingsTab};
use gpui_kit::{AppContext, Modifiers, Styled, TestAppContext, VisualTestContext, px, size};

use crate::headless_ui_tests::{
    IsolatedTestDir, acquire_headless_ui_test_lock, build_test_runtime, click_debug_selector,
    ingest_text, redraw_headless,
};
use crate::shell::AppWorkspaceView;

#[gpui_kit::test]
fn counterexample_slim_topbar_image_zoom_credits_and_settings_width_invariants(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("slim_topbar_img_zoom_credits");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    let prior_clip = runtime.platform.read_clipboard_snapshot().ok().flatten();
    runtime.update_config(|c| c.smooth_collapse_animation = false);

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
    assert!(runtime.engine.ingest_event(img_event).is_ok());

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

    runtime.update_config(|c| {
        c.is_compact_mode = true;
        c.blur_behavior = cbx_model::WindowBlurBehavior::AutoHide;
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
    runtime.shutdown_gracefully();
    runtime.engine.shutdown();
}

#[gpui_kit::test]
fn headless_dual_pane_batch_manage_select_delete_undo_and_slim_isolation(cx: &mut TestAppContext) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("dual_batch_manage_isolation");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    let prior_clip = runtime.platform.read_clipboard_snapshot().ok().flatten();
    runtime.update_config(|c| {
        c.smooth_collapse_animation = false;
        c.hide_favorites_in_all = false;
    });

    ingest_text(&runtime, "pinned-protected", "Notes", 1_700_000_001_000);
    ingest_text(&runtime, "starred-protected", "Notes", 1_700_000_002_000);
    ingest_text(&runtime, "temp-alpha", "Editor", 1_700_000_003_000);
    ingest_text(&runtime, "temp-beta", "Browser", 1_700_000_004_000);
    let _ = runtime.engine.sync_barrier();
    let snap = runtime.render_snapshot();
    if let Some(pin_id) = snap
        .clips
        .iter()
        .find(|c| c.preview_text.contains("pinned-protected"))
        .map(|c| c.id)
    {
        let _ = runtime.engine.pin_item(pin_id);
    }
    if let Some(fav_id) = snap
        .clips
        .iter()
        .find(|c| c.preview_text.contains("starred-protected"))
        .map(|c| c.id)
    {
        let _ = runtime.engine.toggle_favorite(fav_id);
    }
    let _ = runtime.engine.sync_barrier();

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
    runtime.shutdown_gracefully();
    runtime.engine.shutdown();
}
