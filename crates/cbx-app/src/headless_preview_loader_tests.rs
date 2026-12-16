//! Headless GPUI end-to-end regression tests for [`crate::history::HistoryPanel`] preview
//! loading, image zoom/pan preservation across list refreshes, and exhaustive summary staleness checks.

use std::cell::RefCell;
use std::rc::Rc;

use cbx_model::{CapturedClipboardEvent, ClipboardPayload};
use gpui_kit::{AppContext, Modifiers, Styled, TestAppContext, VisualTestContext, px, size};

use crate::headless_ui_tests::{
    IsolatedTestDir, acquire_headless_ui_test_lock, build_test_runtime, click_debug_selector,
    ingest_text, redraw_headless,
};
use crate::shell::AppWorkspaceView;

#[gpui_kit::test]
fn headless_refresh_rows_preserves_image_zoom_pan_and_reloads_metadata_updates(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("refresh_rows_preview_guard");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    let prior_clip = runtime.platform.read_clipboard_snapshot().ok().flatten();
    runtime.update_config(|c| {
        c.smooth_collapse_animation = false;
        c.hide_favorites_in_all = false;
    });

    let text_event = CapturedClipboardEvent {
        payload: ClipboardPayload::Text {
            plain: "original-text-body".to_owned(),
        },
        native_formats: Vec::new(),
        source_app_name: Some("Editor".to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: 1_700_000_100_000,
    };
    let text_res = runtime.engine.ingest_event(text_event);
    assert!(text_res.is_ok(), "text ingest should succeed: {text_res:?}");
    let Some(text_id) = text_res.ok().flatten() else {
        panic!("expected text clip id");
    };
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
        captured_at_ms: 1_700_000_200_000,
    };
    let img_res = runtime.engine.ingest_event(img_event);
    assert!(img_res.is_ok(), "image ingest should succeed: {img_res:?}");
    let Some(img_id) = img_res.ok().flatten() else {
        panic!("expected image clip id");
    };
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
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_selected_clip_id()),
        Some(img_id)
    );

    // 1. Switch the active image clip to 1:1 zoomed + panned state and trigger a list refresh.
    click_debug_selector(&mut vcx, "top-img-scale-chip", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(vcx.debug_bounds("preview-img-actual-scroll").is_some());
    vcx.update(|window, cx| {
        history.update(cx, |h, _| {
            h.test_set_image_zoom_pan_state(true, 1.75, (42.0, -18.0));
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    ingest_text(
        &runtime,
        "background-unrelated",
        "Terminal",
        1_700_000_050_000,
    );
    let _ = runtime.engine.sync_barrier();
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.refresh_items(cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    assert_eq!(
        vcx.read(|cx| history.read(cx).test_selected_clip_id()),
        Some(img_id)
    );
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_image_zoom_pan_state()),
        (true, 1.75, (42.0, -18.0)),
        "refresh_rows must preserve image zoom/pan state while the same clip remains selected"
    );
    assert!(
        vcx.debug_bounds("preview-img-actual-scroll").is_some(),
        "1:1 actual-size viewport must stay active after refresh_rows on the same clip"
    );

    // 2. Updating metadata on the same selected image clip must reload `selected_item` while
    //    preserving active zoom/pan state.
    assert!(
        runtime
            .engine
            .update_alias(img_id, "screenshot-alias")
            .is_ok()
    );
    assert!(
        runtime
            .engine
            .update_ocr_text(img_id, "recognized-ocr-line")
            .is_ok()
    );
    assert!(runtime.engine.toggle_favorite(img_id).is_ok());
    assert!(runtime.engine.add_item_tag(img_id, "design").is_ok());
    let _ = runtime.engine.sync_barrier();

    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.refresh_items(cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    let Some(updated_img) = vcx.read(|cx| history.read(cx).test_selected_item_snapshot()) else {
        panic!("selected image item should remain loaded");
    };
    assert_eq!(updated_img.summary.id, img_id);
    assert_eq!(updated_img.summary.alias, "screenshot-alias");
    assert_eq!(updated_img.summary.ocr_text, "recognized-ocr-line");
    assert!(updated_img.summary.is_pinned);
    assert_eq!(updated_img.summary.tags, vec!["design".to_owned()]);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_image_zoom_pan_state()),
        (true, 1.75, (42.0, -18.0)),
        "metadata refresh on the same image clip must keep image zoom/pan intact"
    );

    // 3. Switching to a different clip resets image zoom/pan, and updating derived_text reloads preview.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.test_select_clip_by_id(text_id, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_selected_clip_id()),
        Some(text_id)
    );
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_image_zoom_pan_state()),
        (false, 1.0, (0.0, 0.0)),
        "switching to a different clip must reset image zoom/pan state"
    );

    assert!(
        runtime
            .engine
            .set_derived_text(text_id, Some("edited-derived-body".to_owned()))
            .is_ok()
    );
    let _ = runtime.engine.sync_barrier();
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.refresh_items(cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    let Some(updated_text) = vcx.read(|cx| history.read(cx).test_selected_item_snapshot()) else {
        panic!("selected text item should remain loaded");
    };
    assert_eq!(
        updated_text.summary.derived_text.as_deref(),
        Some("edited-derived-body")
    );

    // 4. Filtering to an empty row list clears selected_item and prepared_preview cleanly.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_set_live_search_input_focused("no-such-clip-zz999", window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(vcx.read(|cx| history.read(cx).test_visible_clip_count()), 0);
    assert!(
        vcx.read(|cx| history.read(cx).test_selected_item_snapshot())
            .is_none()
    );
    assert!(
        vcx.read(|cx| history.read(cx).test_prepared_preview_item_id())
            .is_none()
    );

    if let Some(prev) = prior_clip {
        let _ = runtime.platform.write_clipboard(&prev);
    }
    runtime.shutdown_gracefully();
    runtime.engine.shutdown();
}
