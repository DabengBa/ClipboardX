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

#[gpui_kit::test]
fn headless_url_preview_wraps_long_unbroken_links_without_overflow_or_clipping_actions(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("url_preview_wrap");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    let prior_clip = runtime.platform.read_clipboard_snapshot().ok().flatten();
    runtime.update_config(|c| {
        c.smooth_collapse_animation = false;
        c.is_compact_mode = false;
        c.hide_favorites_in_all = false;
    });

    let ingest_url = |url: &str, ts_ms: i64| -> cbx_model::ClipItemId {
        let res = runtime.engine.ingest_event(CapturedClipboardEvent {
            payload: ClipboardPayload::Text {
                plain: url.to_owned(),
            },
            native_formats: Vec::new(),
            source_app_name: Some("Edge".to_owned()),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: ts_ms,
        });
        assert!(res.is_ok(), "url ingest should succeed: {res:?}");
        let Some(id) = res.ok().flatten() else {
            panic!("expected url clip id");
        };
        id
    };

    let short_url = "https://example.com/docs";
    let outlook_url = "https://outlook.live.com/mail/0/inbox/id/AAkALgAAAAAAHYQDEapmEc2byACqAC%2FEWg0AoF83v2l1rU6L7Q2e9zP4vQAAQ9x1AA%3D%3DAAkALgAAAAAAHYQDEapmEc2byACqAC%2FEWg0AoF83v2l1rU6L7Q2e9zP4vQAAQ9x1BB%3D%3D";
    let params_url = format!(
        "https://shop.example.com/checkout/session/{}?utm_source=newsletter&utm_medium=email&item=clipx&region=cn&ref=issue52&token=tok_1234567890abcdef",
        "abcdef0123456789".repeat(12)
    );
    let extreme_url = format!(
        "https://outlook.live.com/mail/0/inbox/id/{}",
        "AAkALgAAAAAAHYQDEapmEc2byACqAC".repeat(80)
    );

    let short_id = ingest_url(short_url, 1_700_001_100_000);
    let outlook_id = ingest_url(outlook_url, 1_700_001_200_000);
    let params_id = ingest_url(&params_url, 1_700_001_300_000);
    let extreme_id = ingest_url(&extreme_url, 1_700_001_400_000);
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

    let assert_actions_inside_card = |vcx: &mut VisualTestContext, label: &str| {
        let Some(card) = vcx.debug_bounds("preview-url-card") else {
            panic!("{label}: missing preview-url-card bounds");
        };
        for btn in ["url-btn-open", "url-btn-clean", "url-btn-md"] {
            let Some(b) = vcx.debug_bounds(btn) else {
                panic!("{label}: missing `{btn}` bounds");
            };
            assert!(
                f32::from(b.size.height) > 10.0 && f32::from(b.size.width) > 20.0,
                "{label}: `{btn}` collapsed: {b:?}"
            );
            assert!(
                f32::from(b.bottom()) <= f32::from(card.bottom()) + 1.0,
                "{label}: `{btn}` clipped past card bottom ({:?} > {:?})",
                b.bottom(),
                card.bottom()
            );
        }
        card
    };

    // 1. Extreme 2,400+ char unbroken URL must wrap into many lines, stay horizontally bounded,
    //    cap its scroll box height, and keep bottom action buttons visible inside the card.
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_selected_clip_id()),
        Some(extreme_id)
    );
    let card = assert_actions_inside_card(&mut vcx, "extreme_url");
    let Some(scroll) = vcx.debug_bounds("preview-url-full-scroll") else {
        panic!("extreme_url: missing preview-url-full-scroll bounds");
    };
    let Some(text) = vcx.debug_bounds("preview-url-full-text") else {
        panic!("extreme_url: missing preview-url-full-text bounds");
    };
    assert!(
        f32::from(text.size.height) > f32::from(scroll.size.height),
        "extreme_url should wrap taller than scroll viewport so vertical scrolling activates: text={text:?}, scroll={scroll:?}"
    );
    assert!(
        f32::from(scroll.size.height) <= 234.0,
        "extreme_url scroll viewport must respect its max_h budget: {scroll:?}"
    );
    assert!(
        f32::from(text.right()) <= f32::from(card.right()) + 1.0,
        "extreme_url text must not overflow card right edge: text={text:?}, card={card:?}"
    );

    // 2. Typical unbroken Outlook URL (Issue #52 counterexample) must wrap across multiple lines.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.test_select_clip_by_id(outlook_id, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    let Some(outlook_item) = vcx.read(|cx| history.read(cx).test_selected_item_snapshot()) else {
        panic!("outlook_url: expected selected item snapshot");
    };
    let card = assert_actions_inside_card(&mut vcx, "outlook_url");
    let Some(scroll) = vcx.debug_bounds("preview-url-full-scroll") else {
        panic!("outlook_url: missing preview-url-full-scroll bounds");
    };
    let Some(text) = vcx.debug_bounds("preview-url-full-text") else {
        panic!("outlook_url: missing preview-url-full-text bounds");
    };
    assert!(
        f32::from(text.size.height) >= 36.0,
        "unbroken Outlook URL must wrap onto multiple lines instead of single-line truncation: text={text:?}"
    );
    assert!(
        f32::from(text.right()) <= f32::from(scroll.right()) + 1.0
            && f32::from(text.right()) <= f32::from(card.right()) + 1.0,
        "outlook_url text must stay within scroll and card width: text={text:?}, scroll={scroll:?}, card={card:?}"
    );

    // 3. Long parameterized URL must wrap within a compact scroll budget while preserving
    //    room for the query-parameter inspector list and bottom buttons.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.test_select_clip_by_id(params_id, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    let card = assert_actions_inside_card(&mut vcx, "params_url");
    let Some(scroll) = vcx.debug_bounds("preview-url-full-scroll") else {
        panic!("params_url: missing preview-url-full-scroll bounds");
    };
    let Some(text) = vcx.debug_bounds("preview-url-full-text") else {
        panic!("params_url: missing preview-url-full-text bounds");
    };
    let Some(params_scroll) = vcx.debug_bounds("preview-url-params-scroll") else {
        panic!("params_url: missing preview-url-params-scroll bounds");
    };
    assert!(
        f32::from(text.size.height) >= 36.0,
        "parameterized long URL must wrap onto multiple lines: text={text:?}"
    );
    assert!(
        f32::from(scroll.size.height) <= 110.0,
        "parameterized URL scroll box must cap height to protect parameter table: {scroll:?}"
    );
    assert!(
        f32::from(params_scroll.size.height) >= 40.0,
        "query parameter list must retain usable viewport height: {params_scroll:?}"
    );
    assert!(
        f32::from(text.right()) <= f32::from(card.right()) + 1.0,
        "params_url text must not overflow card width: text={text:?}, card={card:?}"
    );

    // 4. Short URL stays compact on a single line without inflating empty padding.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.test_select_clip_by_id(short_id, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    let _card = assert_actions_inside_card(&mut vcx, "short_url");
    let Some(short_text) = vcx.debug_bounds("preview-url-full-text") else {
        panic!("short_url: missing preview-url-full-text bounds");
    };
    assert!(
        f32::from(short_text.size.height) > 10.0 && f32::from(short_text.size.height) < 26.0,
        "short URL should remain a compact single line: {short_text:?}"
    );

    // 5. Slim-mode hover preview URL card must also wrap unbroken long URLs within its width.
    let hover_content = crate::history::HoverPreviewContent::Clip {
        prepared: Rc::new(crate::history::preview::PreparedPreview::from_item(
            &outlook_item,
        )),
        item: Rc::new(outlook_item),
        image: None,
        image_orig_dims: (0, 0),
    };
    let hover_geom = crate::shell::hover_preview::compute_spec_geometry(&hover_content);
    let hover_spec = crate::shell::hover_preview::HoverPreviewSpec {
        content: hover_content,
        geometry: hover_geom,
        opened_on_left: false,
        anchor_row_center_y: 120,
    };
    let hover_rt = Rc::clone(&runtime);
    let hover_handle = cx.open_window(
        size(
            px(crate::shell::hover_preview::HOVER_POPUP_CANVAS_WIDTH),
            px(crate::shell::hover_preview::HOVER_POPUP_CANVAS_HEIGHT),
        ),
        move |window, cx| {
            let view = cx.new(|cx| {
                crate::shell::hover_preview::HoverPreviewPopupView::new(
                    hover_rt,
                    hover_spec,
                    Rc::new(std::cell::Cell::new(1)),
                    window,
                    cx,
                )
            });
            gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
        },
    );
    let mut hover_vcx = VisualTestContext::from_window(hover_handle.into(), cx);
    redraw_headless(&mut hover_vcx);
    let Some(hover_scroll) = hover_vcx.debug_bounds("hover-url-scroll") else {
        panic!("hover_url: missing hover-url-scroll bounds");
    };
    let Some(hover_text) = hover_vcx.debug_bounds("hover-url-full-text") else {
        panic!("hover_url: missing hover-url-full-text bounds");
    };
    assert!(
        f32::from(hover_text.size.height) >= 36.0,
        "slim hover preview URL must wrap unbroken links onto multiple lines: {hover_text:?}"
    );
    assert!(
        f32::from(hover_text.right()) <= f32::from(hover_scroll.right()) + 1.0,
        "slim hover preview URL must not overflow its scroll container: text={hover_text:?}, scroll={hover_scroll:?}"
    );

    if let Some(prev) = prior_clip {
        let _ = runtime.platform.write_clipboard(&prev);
    }
    runtime.shutdown_gracefully();
    runtime.engine.shutdown();
}
