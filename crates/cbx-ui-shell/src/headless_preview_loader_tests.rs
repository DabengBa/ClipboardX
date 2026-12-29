//! Headless GPUI end-to-end regression tests for [`cbx_ui_history::HistoryPanel`] preview
//! loading, image zoom/pan preservation across list refreshes, and exhaustive summary staleness checks.

use std::cell::RefCell;
use std::rc::Rc;

use cbx_domain::{CapturedClipboardEvent, ClipboardPayload};
use gpui_kit::{AppContext, Modifiers, Styled, TestAppContext, VisualTestContext, px, size};

use crate::AppWorkspaceView;
use cbx_host::test_support::{IsolatedTestDir, build_test_runtime, ingest_text};
use cbx_ui_core::test_support::acquire_headless_ui_test_lock;
use cbx_ui_core::test_support::{click_debug_selector, redraw_headless};

fn verify_empty_filter_clears_selection(
    vcx: &mut VisualTestContext,
    history: &gpui_kit::Entity<cbx_ui_history::HistoryPanel>,
) {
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
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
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
    runtime.config().update_config(|c| {
        c.portable.smooth_collapse_animation = false;
        c.portable.hide_favorites_in_all = false;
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
    let text_res = runtime.history().ingest_event(text_event);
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
    let img_res = runtime.history().ingest_event(img_event);
    assert!(img_res.is_ok(), "image ingest should succeed: {img_res:?}");
    let Some(img_id) = img_res.ok().flatten() else {
        panic!("expected image clip id");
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
    let Some(workspace) = ws_slot.borrow_mut().take() else {
        return;
    };
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    vcx.run_until_parked();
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
    let _ = runtime.history().sync_barrier();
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
            .history()
            .update_alias(img_id, "screenshot-alias".to_owned())
            .is_ok()
    );
    assert!(
        runtime
            .engine
            .update_ocr_text(img_id, "recognized-ocr-line")
            .is_ok()
    );
    assert!(runtime.history().toggle_favorite(img_id).is_ok());
    assert!(
        runtime
            .history()
            .add_item_tag(img_id, "design".to_owned())
            .is_ok()
    );
    let _ = runtime.history().sync_barrier();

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
    assert!(updated_img.summary.is_favorite);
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
            .history()
            .set_derived_text(text_id, Some("edited-derived-body".to_owned()))
            .is_ok()
    );
    let _ = runtime.history().sync_barrier();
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

    verify_empty_filter_clears_selection(&mut vcx, &history);

    if let Some(prev) = prior_clip {
        let _ = runtime.platform.write_clipboard(&prev);
    }
    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

fn verify_hover_url_preview_wraps(
    cx: &mut TestAppContext,
    runtime: &Rc<cbx_host::runtime::AppRuntime>,
    outlook_item: &cbx_domain::ClipItem,
) {
    // 5. Slim-mode hover preview URL card must also wrap unbroken long URLs within its width.
    let hover_content = cbx_ui_history::HoverPreviewContent::Clip {
        prepared: Rc::new(cbx_ui_history::preview::PreparedPreview::from_item(
            outlook_item,
        )),
        item: Rc::new(outlook_item.clone()),
        image: None,
        image_orig_dims: (0, 0),
    };
    let hover_geom = crate::hover_preview::compute_spec_geometry(&hover_content);
    let hover_spec = crate::hover_preview::HoverPreviewSpec {
        content: hover_content,
        geometry: hover_geom,
        opened_on_left: false,
        anchor_row_center_y: 120,
    };
    let hover_port: Rc<dyn cbx_ui_core::view_ports::HoverPreviewPort> =
        crate::host_adapters::adapt_view_ports(
            Rc::clone(runtime) as Rc<dyn cbx_ipc::host::HostPorts>,
            std::sync::Arc::clone(&runtime.platform),
        );
    let hover_handle = cx.open_window(
        size(
            px(crate::hover_preview::HOVER_POPUP_CANVAS_WIDTH),
            px(crate::hover_preview::HOVER_POPUP_CANVAS_HEIGHT),
        ),
        move |window, cx| {
            let view = cx.new(|cx| {
                crate::hover_preview::HoverPreviewPopupView::new(
                    hover_port,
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
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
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
    runtime.config().update_config(|c| {
        c.portable.smooth_collapse_animation = false;
        c.window.is_compact_mode = false;
        c.portable.hide_favorites_in_all = false;
    });

    let ingest_url = |url: &str, ts_ms: i64| -> cbx_domain::ClipItemId {
        let res = runtime.history().ingest_event(CapturedClipboardEvent {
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
    let Some(workspace) = ws_slot.borrow_mut().take() else {
        return;
    };
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    let history = vcx.read(|cx| workspace.read(cx).test_history());

    let assert_actions_inside_card = |vcx: &mut VisualTestContext, label: &str| {
        let Some(card) = vcx.debug_bounds("preview-url-card") else {
            panic!("{label}: missing preview-url-card bounds");
        };
        for btn in ["url-btn-open", "url-btn-clean"] {
            let Some(b) = vcx.debug_bounds(btn) else {
                panic!("{label}: missing `{btn}` bounds");
            };
            assert!(
                f32::from(b.size.height) >= 20.0 && f32::from(b.size.width) >= 32.0,
                "{label}: `{btn}` collapsed in unified Action Dock: {b:?}"
            );
            assert!(
                f32::from(b.bottom()) <= 540.0,
                "{label}: `{btn}` clipped below viewport ({:?})",
                b.bottom()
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

    verify_hover_url_preview_wraps(cx, &runtime, &outlook_item);

    if let Some(prev) = prior_clip {
        let _ = runtime.platform.write_clipboard(&prev);
    }
    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

fn verify_summon_passive_hover_and_search(
    vcx: &mut VisualTestContext,
    history: &gpui_kit::Entity<cbx_ui_history::HistoryPanel>,
    workspace: &gpui_kit::Entity<AppWorkspaceView>,
    seeded_ids: &[cbx_domain::ClipItemId],
) {
    // Passive hover delivered under a stationary cursor right after summon must not hijack index 0.
    let now = std::time::Instant::now();
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_simulate_pointer_move((40.0, 200.0));
            h.test_simulate_row_hover(6, true, now, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_index()),
        Some(0),
        "stationary pointer hover immediately after summon must not steal selection from row 0"
    );

    // Active search query is preserved on summon while still resetting scroll and selection to row 0.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_set_search_query("alpha-query", cx);
            h.test_select_clip_by_id(seeded_ids[5], cx);
            h.test_scroll_to_item(4, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_selected_clip_id()),
        Some(seeded_ids[5])
    );
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| ws.reset_history_for_panel_summon(cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_search_query().to_owned()),
        "alpha-query",
        "panel summon must keep an active search query intact"
    );
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_index()),
        Some(0),
        "panel summon with active search query must select the top matching row"
    );
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_selected_clip_id()),
        Some(seeded_ids[30]),
        "top matching alpha-query clip should be selected on summon"
    );
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_logical_scroll_top_item()),
        0
    );
}

fn verify_summon_protections_during_batch_and_edit(
    vcx: &mut VisualTestContext,
    history: &gpui_kit::Entity<cbx_ui_history::HistoryPanel>,
    workspace: &gpui_kit::Entity<AppWorkspaceView>,
    old_clip_id: cbx_domain::ClipItemId,
) {
    // Reverse invariant 2: batch multi-select mode protects selection and scroll from summon reset.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_set_search_query("", cx);
            h.test_select_clip_by_id(old_clip_id, cx);
            h.test_scroll_to_item(12, cx);
            let _ = h.test_select_all_visible_clips(cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(vcx.read(|cx| history.read(cx).test_is_batch_manage_mode()));
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| ws.reset_history_for_panel_summon(cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_selected_clip_id()),
        Some(old_clip_id),
        "batch multi-select mode must not lose current selection on summon"
    );
    assert!(
        vcx.read(|cx| history.read(cx).test_logical_scroll_top_item()) >= 10,
        "batch multi-select mode must not reset scroll viewport on summon"
    );

    // Reverse invariant 3: active inline content editing also protects selection and scroll.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_exit_batch_manage_mode(cx);
            h.test_select_clip_by_id(old_clip_id, cx);
            h.test_scroll_to_item(12, cx);
            h.test_begin_content_edit(window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| ws.reset_history_for_panel_summon(cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_selected_clip_id()),
        Some(old_clip_id),
        "inline content editing must not lose current selection on summon"
    );
    assert!(
        vcx.read(|cx| history.read(cx).test_logical_scroll_top_item()) >= 10,
        "inline content editing must not reset scroll viewport on summon"
    );
}

#[gpui_kit::test]
fn counterexample_panel_summon_resets_scroll_selection_and_fetch_limit_to_top(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("panel_summon_reset_to_top");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    let prior_clip = runtime.platform.read_clipboard_snapshot().ok().flatten();
    runtime.config().update_config(|c| {
        c.portable.smooth_collapse_animation = false;
        c.portable.hide_favorites_in_all = false;
        c.window.is_compact_mode = false;
    });

    let ingest_text_id = |body: &str, app: &str, ts_ms: i64| -> cbx_domain::ClipItemId {
        let res = runtime.history().ingest_event(CapturedClipboardEvent {
            payload: ClipboardPayload::Text {
                plain: body.to_owned(),
            },
            native_formats: Vec::new(),
            source_app_name: Some(app.to_owned()),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: ts_ms,
        });
        assert!(res.is_ok(), "ingest_text_id failed: {res:?}");
        let Some(id) = res.ok().flatten() else {
            panic!("expected ClipItemId for `{body}`");
        };
        id
    };

    let mut seeded_ids = Vec::new();
    for i in 0..35usize {
        let body = if i % 5 == 0 {
            format!("alpha-query-clip-{i:02}")
        } else {
            format!("history-clip-{i:02}")
        };
        let id = ingest_text_id(&body, "Editor", 1_700_200_000_000 + (i as i64) * 1_000);
        seeded_ids.push(id);
    }
    let _ = runtime.history().sync_barrier();

    cx.update(gpui_kit::init);
    let ws_slot: Rc<RefCell<Option<gpui_kit::Entity<AppWorkspaceView>>>> =
        Rc::new(RefCell::new(None));
    let ws_capture = Rc::clone(&ws_slot);
    let rt = Rc::clone(&runtime);
    let handle = cx.open_window(size(px(760.0), px(520.0)), move |window, cx| {
        let view = cx.new(|cx| AppWorkspaceView::new_standalone(rt, window, cx));
        *ws_capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let Some(workspace) = ws_slot.borrow_mut().take() else {
        return;
    };
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    let history = vcx.read(|cx| workspace.read(cx).test_history());
    let initial_fetch_limit = vcx.read(|cx| history.read(cx).test_fetch_limit());
    let old_clip_id = seeded_ids[8];
    let latest_initial_id = seeded_ids[34];
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_selected_clip_id()),
        Some(latest_initial_id)
    );

    // Scroll deep into history, expand pagination, and select an older clip.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.test_set_fetch_limit(240, cx);
            h.test_select_clip_by_id(old_clip_id, cx);
            h.test_scroll_to_item(20, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_selected_clip_id()),
        Some(old_clip_id)
    );
    assert!(
        vcx.read(|cx| history.read(cx).test_logical_scroll_top_item()) >= 15,
        "precondition: list must be scrolled well past row 0 before testing summon reset"
    );

    // Reverse invariant 1: live refresh while the panel stays visible preserves anchor and scroll.
    let live_new_id = ingest_text_id("live-visible-clip", "Browser", 1_700_200_100_000);
    let _ = runtime.history().sync_barrier();
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.refresh_items(cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_selected_clip_id()),
        Some(old_clip_id),
        "live refresh while panel remains visible must anchor the currently selected older clip"
    );
    assert!(
        vcx.read(|cx| history.read(cx).test_logical_scroll_top_item()) >= 15,
        "live refresh while panel remains visible must preserve scroll offset"
    );
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_first_clip_id()),
        Some(live_new_id)
    );

    // Explicit counterexample: waking the panel after copying newer clips must reset scroll,
    // active selection, preview, and fetch_limit back to the newest top item (index 0).
    let wake_newest_id = ingest_text_id("wake-newest-clip", "Terminal", 1_700_200_200_000);
    let _ = runtime.history().sync_barrier();
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| ws.reset_history_for_panel_summon(cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_index()),
        Some(0),
        "panel summon must select index 0"
    );
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_selected_clip_id()),
        Some(wake_newest_id),
        "panel summon must select the newest top clip"
    );
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_prepared_preview_item_id()),
        Some(wake_newest_id),
        "panel summon must synchronize the right-pane preview to the newest top clip"
    );
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_logical_scroll_top_item()),
        0,
        "panel summon must reset scroll viewport to top item 0"
    );
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_fetch_limit()),
        initial_fetch_limit,
        "panel summon must collapse expanded pagination back to initial fetch limit"
    );

    verify_summon_passive_hover_and_search(&mut vcx, &history, &workspace, &seeded_ids);
    verify_summon_protections_during_batch_and_edit(&mut vcx, &history, &workspace, old_clip_id);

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
fn counterexample_slim_and_dual_fit_use_thumb_cache_and_load_full_only_on_inspection(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("image_thumb_vs_full_tier");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    let prior_clip = runtime.platform.read_clipboard_snapshot().ok().flatten();
    runtime.config().update_config(|c| {
        c.portable.smooth_collapse_animation = false;
        c.window.is_compact_mode = true;
        c.portable.hide_favorites_in_all = false;
    });

    // Build a synthetic 1024x768 PNG so storage persists a separate 256px `thumb_ref` and full
    // `primary_blob_ref` on disk.
    let mut png_bytes = Vec::new();
    let img_buf = image::RgbaImage::from_fn(1024, 768, |x, y| {
        image::Rgba([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8, 255])
    });
    let dyn_img = image::DynamicImage::ImageRgba8(img_buf);
    let encode_res = dyn_img.write_to(
        &mut std::io::Cursor::new(&mut png_bytes),
        image::ImageFormat::Png,
    );
    assert!(encode_res.is_ok(), "synthetic PNG encoding should succeed");

    let img_event = CapturedClipboardEvent {
        payload: ClipboardPayload::Image {
            png_bytes,
            width: 1024,
            height: 768,
        },
        native_formats: Vec::new(),
        source_app_name: Some("Snipaste".to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: 1_700_009_000_000,
    };
    let img_res = runtime.history().ingest_event(img_event);
    assert!(img_res.is_ok(), "image ingest should succeed: {img_res:?}");
    let Some(img_id) = img_res.ok().flatten() else {
        panic!("expected image clip id");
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
    let Some(workspace) = ws_slot.borrow_mut().take() else {
        return;
    };
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    vcx.simulate_scale_factor_change(1.0);
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    let history = vcx.read(|cx| workspace.read(cx).test_history());
    let images = vcx.read(|cx| history.read(cx).image_registry());

    // 1. Slim mode hover resolution must strictly reuse the thumbnail cache without touching full cache.
    let hover = vcx.update(|_, cx| {
        history.update(cx, |h, cx| {
            h.resolve_hover_preview_content(cbx_ui_history::HoverPreviewTarget::Clip(img_id), cx)
        })
    });
    let Some(cbx_ui_history::HoverPreviewContent::Clip {
        image: Some(hover_img),
        image_orig_dims,
        ..
    }) = hover
    else {
        panic!("slim hover preview should resolve an image thumbnail handle");
    };
    assert_eq!(image_orig_dims, (1024, 768));
    let Some(cached_thumb) = images.cached_image_thumb(img_id) else {
        panic!("slim hover preview must populate the shared thumbnail cache");
    };
    assert!(
        hover_img.ptr_eq(&cached_thumb.image),
        "slim hover preview must share the exact GPU thumbnail cache handle"
    );
    assert!(
        images.cached_image_full(img_id).is_none(),
        "slim mode must never decode or populate the full-resolution image cache"
    );

    // 2. Switching to dual-pane fit-to-pane mode still uses only the thumbnail cache.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.apply_slim_mode(false, window, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(!vcx.read(|cx| history.read(cx).test_cached_image_full_res()));
    assert!(
        images.cached_image_full(img_id).is_none(),
        "dual-pane fit browsing must stay on the thumbnail cache until full inspection is requested"
    );

    // 3. Explicitly clicking 1:1 actual-size in dual-pane loads the full-resolution image on demand.
    click_debug_selector(&mut vcx, "top-img-scale-chip", Modifiers::none());
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert!(vcx.read(|cx| history.read(cx).test_image_zoom_pan_state().0));
    assert!(
        vcx.read(|cx| history.read(cx).test_cached_image_full_res()),
        "dual-pane 1:1 inspection must promote the active preview to full resolution"
    );
    assert!(
        images.cached_image_full(img_id).is_some(),
        "dual-pane 1:1 inspection must populate the dedicated full-resolution cache"
    );

    // 4. Returning to fit mode immediately releases the full-resolution cache and falls back to thumbnail.
    click_debug_selector(&mut vcx, "top-img-scale-chip", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(!vcx.read(|cx| history.read(cx).test_image_zoom_pan_state().0));
    assert!(!vcx.read(|cx| history.read(cx).test_cached_image_full_res()));
    assert!(
        images.cached_image_full(img_id).is_none(),
        "returning to fit mode must release the full-resolution cache"
    );

    // Moving between standard and dense displays changes fit quality without a zoom gesture.
    vcx.simulate_scale_factor_change(2.0);
    redraw_headless(&mut vcx);
    vcx.run_until_parked();
    assert!(vcx.read(|cx| history.read(cx).test_cached_image_full_res()));
    assert!(images.cached_image_full(img_id).is_some());
    vcx.simulate_scale_factor_change(1.0);
    redraw_headless(&mut vcx);
    vcx.run_until_parked();
    assert!(!vcx.read(|cx| history.read(cx).test_cached_image_full_res()));
    assert!(images.cached_image_full(img_id).is_none());

    // 5. Re-entering 1:1 full inspection and switching back to slim mode must release full cache cleanly.
    click_debug_selector(&mut vcx, "top-img-scale-chip", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(images.cached_image_full(img_id).is_some());
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.apply_slim_mode(true, window, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(!vcx.read(|cx| history.read(cx).test_cached_image_full_res()));
    assert!(
        images.cached_image_full(img_id).is_none(),
        "switching back to slim mode must immediately drain the full-resolution cache"
    );

    if let Some(prev) = prior_clip {
        let _ = runtime.platform.write_clipboard(&prev);
    }
    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[gpui_kit::test]
fn counterexample_issue65_hover_preview_persists_independent_image_and_text_zoom_steps(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("issue65_hover_zoom_memory");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime.config().update_config(|c| {
        c.portable.smooth_collapse_animation = false;
        c.window.is_compact_mode = true;
    });

    let mut png_bytes = Vec::new();
    let img_buf = image::RgbaImage::from_fn(320, 180, |x, y| {
        image::Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255])
    });
    let encode_res = image::DynamicImage::ImageRgba8(img_buf).write_to(
        &mut std::io::Cursor::new(&mut png_bytes),
        image::ImageFormat::Png,
    );
    assert!(encode_res.is_ok());

    let img_id = runtime
        .history()
        .ingest_event(CapturedClipboardEvent {
            payload: ClipboardPayload::Image {
                png_bytes,
                width: 1920,
                height: 1080,
            },
            native_formats: Vec::new(),
            source_app_name: Some("Snipaste".to_owned()),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: 1_700_010_000_000,
        })
        .ok()
        .flatten()
        .unwrap_or_else(|| panic!("expected image clip id"));
    let text_id = runtime
        .history()
        .ingest_event(CapturedClipboardEvent {
            payload: ClipboardPayload::Text {
                plain: "plain text hover preview sample".to_owned(),
            },
            native_formats: Vec::new(),
            source_app_name: Some("Editor".to_owned()),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: 1_700_010_001_000,
        })
        .ok()
        .flatten()
        .unwrap_or_else(|| panic!("expected text clip id"));
    let _ = runtime.history().sync_barrier();

    let img_item = runtime
        .history()
        .load_cold_clip(img_id)
        .unwrap_or_else(|e| panic!("failed to load image clip: {e}"));
    let text_item = runtime
        .history()
        .load_cold_clip(text_id)
        .unwrap_or_else(|e| panic!("failed to load text clip: {e}"));

    let img_content = cbx_ui_history::HoverPreviewContent::Clip {
        prepared: Rc::new(cbx_ui_history::preview::PreparedPreview::from_item(
            &img_item,
        )),
        item: Rc::new(img_item),
        image: None,
        image_orig_dims: (1920, 1080),
    };
    let text_content = cbx_ui_history::HoverPreviewContent::Clip {
        prepared: Rc::new(cbx_ui_history::preview::PreparedPreview::from_item(
            &text_item,
        )),
        item: Rc::new(text_item),
        image: None,
        image_orig_dims: (0, 0),
    };

    cx.update(gpui_kit::init);
    let view_slot: Rc<
        RefCell<Option<gpui_kit::Entity<crate::hover_preview::HoverPreviewPopupView>>>,
    > = Rc::new(RefCell::new(None));
    let capture = Rc::clone(&view_slot);
    let hover_port: Rc<dyn cbx_ui_core::view_ports::HoverPreviewPort> =
        crate::host_adapters::adapt_view_ports(
            Rc::clone(&runtime) as Rc<dyn cbx_ipc::host::HostPorts>,
            std::sync::Arc::clone(&runtime.platform),
        );
    let initial_spec = crate::hover_preview::HoverPreviewSpec {
        content: img_content.clone(),
        geometry: crate::hover_preview::compute_spec_geometry(&img_content),
        opened_on_left: false,
        anchor_row_center_y: 200,
    };
    let handle = cx.open_window(size(px(500.0), px(540.0)), move |window, cx| {
        let op_gen = Rc::new(std::cell::Cell::new(1_u64));
        let view = cx.new(|cx| {
            crate::hover_preview::HoverPreviewPopupView::new(
                hover_port,
                initial_spec,
                op_gen,
                window,
                cx,
            )
        });
        *capture.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
    });
    let Some(popup) = view_slot.borrow_mut().take() else {
        return;
    };
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    // 1. Default 16:9 image hover card uses the enlarged 160px height (284x160).
    let base_geom = vcx.read(|cx| popup.read(cx).test_current_geometry());
    assert_eq!(base_geom.card_w, 284.0);
    assert_eq!(base_geom.card_h, 160.0);

    // 2. Zooming the image card to +3 persists only `hover_image_zoom_steps`.
    vcx.update(|window, cx| {
        popup.update(cx, |v, cx| v.test_step_zoom(3, window, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(vcx.read(|cx| popup.read(cx).current_zoom_steps()), 3);
    assert_eq!(
        runtime
            .config()
            .snapshot_config()
            .window
            .hover_image_zoom_steps,
        3
    );
    assert_eq!(
        runtime
            .config()
            .snapshot_config()
            .window
            .hover_text_zoom_steps,
        0
    );

    // 3. Switching to a text card keeps text zoom at 0 (no cross-contamination from image zoom).
    vcx.update(|window, cx| {
        popup.update(cx, |v, cx| {
            let spec = crate::hover_preview::HoverPreviewSpec {
                content: text_content.clone(),
                geometry: crate::hover_preview::compute_spec_geometry(&text_content),
                opened_on_left: false,
                anchor_row_center_y: 240,
            };
            v.update_spec(spec, false, window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(vcx.read(|cx| popup.read(cx).current_zoom_steps()), 0);

    // 4. Zooming text to +1, hiding/leaving/standby-clearing, and re-opening image card restores +3.
    vcx.update(|window, cx| {
        popup.update(cx, |v, cx| {
            v.test_step_zoom(1, window, cx);
            let _ = v.clear_for_standby_or_lock(window, cx);
            let spec = crate::hover_preview::HoverPreviewSpec {
                content: img_content.clone(),
                geometry: crate::hover_preview::compute_spec_geometry(&img_content),
                opened_on_left: false,
                anchor_row_center_y: 200,
            };
            v.update_spec(spec, true, window, cx);
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(vcx.read(|cx| popup.read(cx).current_zoom_steps()), 3);
    assert!(vcx.read(|cx| popup.read(cx).test_current_geometry().card_h) > 160.0);

    // 5. Resetting image zoom resets only image steps while preserving text steps (+1).
    vcx.update(|window, cx| {
        popup.update(cx, |v, cx| v.test_reset_zoom(window, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        runtime
            .config()
            .snapshot_config()
            .window
            .hover_image_zoom_steps,
        0
    );
    assert_eq!(
        runtime
            .config()
            .snapshot_config()
            .window
            .hover_text_zoom_steps,
        1
    );

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn counterexample_transient_full_blob_failure_does_not_poison_full_image_cache(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("transient_full_blob_fallback");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    let prior_clip = runtime.platform.read_clipboard_snapshot().ok().flatten();
    runtime.config().update_config(|c| {
        c.portable.smooth_collapse_animation = false;
    });

    // Build a 640x480 synthetic PNG larger than the 256px thumbnail edge so `primary_blob_ref`
    // and `thumb_ref` are stored as two distinct CAS blobs.
    let mut img_buf = image::RgbaImage::new(640, 480);
    for (x, y, px_out) in img_buf.enumerate_pixels_mut() {
        *px_out = image::Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255]);
    }
    let mut png_bytes = Vec::new();
    let encoded = image::DynamicImage::ImageRgba8(img_buf).write_to(
        &mut std::io::Cursor::new(&mut png_bytes),
        image::ImageFormat::Png,
    );
    assert!(encoded.is_ok(), "encode test PNG failed: {encoded:?}");

    let img_event = CapturedClipboardEvent {
        payload: ClipboardPayload::Image {
            png_bytes,
            width: 640,
            height: 480,
        },
        native_formats: Vec::new(),
        source_app_name: Some("Snipaste".to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: 1_700_000_700_000,
    };
    let img_res = runtime.history().ingest_event(img_event);
    assert!(img_res.is_ok(), "image ingest should succeed: {img_res:?}");
    let Some(img_id) = img_res.ok().flatten() else {
        panic!("expected image clip id");
    };
    let _ = runtime.history().sync_barrier();

    let cold_item = match runtime.history().load_cold_clip(img_id) {
        Ok(item) => item,
        Err(err) => panic!("load_cold_clip failed: {err}"),
    };
    let Some(primary_hash) = cold_item.primary_blob_ref().map(str::to_owned) else {
        panic!("expected primary_blob_ref for ingested PNG");
    };
    assert_ne!(
        cold_item.summary.thumb_ref.as_deref(),
        Some(primary_hash.as_str()),
        "640x480 PNG should generate a distinct thumbnail blob"
    );

    let blobs_dir = runtime.paths.data_dir.join("blobs");
    let primary_blob_path = blobs_dir
        .join(&primary_hash[..2])
        .join(format!("{primary_hash}.blob"));
    let hidden_blob_path = blobs_dir.join(format!("{primary_hash}.temporarily_unavailable"));
    assert!(
        primary_blob_path.is_file(),
        "primary blob file should exist on disk before fault injection"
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
    vcx.simulate_scale_factor_change(1.0);
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    let history = vcx.read(|cx| workspace.read(cx).test_history());
    let images = vcx.read(|cx| history.read(cx).image_registry());

    // 1. Temporarily move the full-resolution blob aside while keeping the thumbnail intact, then
    //    enter 1:1 full-image inspection.
    assert!(std::fs::rename(&primary_blob_path, &hidden_blob_path).is_ok());
    click_debug_selector(&mut vcx, "top-img-scale-chip", Modifiers::none());
    redraw_headless(&mut vcx);

    assert!(
        !vcx.read(|cx| history.read(cx).test_cached_image_full_res()),
        "thumbnail fallback must not mark the active preview as full resolution"
    );
    assert!(
        images.cached_image_full(img_id).is_none(),
        "thumbnail fallback must never be inserted into full_image_cache"
    );

    // 2. Restore the full-resolution blob on disk and re-sync active resolution; the preview must
    //    now load and cache the true full-resolution image.
    assert!(std::fs::rename(&hidden_blob_path, &primary_blob_path).is_ok());
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| {
            h.sync_active_image_resolution(cx);
            cx.notify();
        });
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();

    assert!(
        vcx.read(|cx| history.read(cx).test_cached_image_full_res()),
        "restoring the full blob must promote the active preview to full resolution"
    );
    assert!(
        images.cached_image_full(img_id).is_some(),
        "restored full blob must populate full_image_cache"
    );

    if let Some(prev) = prior_clip {
        let _ = runtime.platform.write_clipboard(&prev);
    }
    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}

fn assert_file_image_canvas_rendered(vcx: &mut VisualTestContext, phase: &str) {
    assert!(
        vcx.debug_bounds("preview-file-image-stack").is_some(),
        "{phase}: single image file clip must use the file row + image canvas layout"
    );
    let fit = vcx.debug_bounds("preview-img-fit-box");
    assert!(
        fit.is_some_and(|b| f32::from(b.size.width) > 100.0 && f32::from(b.size.height) > 80.0),
        "{phase}: image canvas for the file clip collapsed or missing: {fit:?}"
    );
}

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn single_local_image_file_clip_previews_on_image_canvas_and_reloads_after_release(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("file_image_preview");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime
        .config()
        .update_config(|c| c.portable.smooth_collapse_animation = false);

    let shot = dir.path().join("CleanShot 2026-12-11 at 21.20.41@2x.png");
    let written = std::fs::write(
        &shot,
        include_bytes!("../../../assets/brand/tray_icon_64.png"),
    );
    assert!(written.is_ok(), "write screenshot fixture: {written:?}");
    let event = CapturedClipboardEvent {
        payload: ClipboardPayload::Files {
            paths: vec![shot.to_string_lossy().into_owned()],
        },
        native_formats: Vec::new(),
        source_app_name: Some("CleanShot X".to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: 1_700_000_600_000,
    };
    let Some(file_id) = runtime.history().ingest_event(event).ok().flatten() else {
        panic!("expected single image file clip ingest to succeed");
    };

    cx.update(cbx_ui_primitives::init_gpui_kit_with_fonts);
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
    vcx.simulate_scale_factor_change(1.0);
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_file_image_canvas_rendered(&mut vcx, "first open");
    let history = vcx.read(|cx| workspace.read(cx).test_history());
    let images = vcx.read(|cx| history.read(cx).image_registry());
    assert!(
        !vcx.read(|cx| history.read(cx).test_cached_image_full_res()),
        "dual-pane fit preview for a file image must start in ThumbnailCacheOnly tier"
    );
    assert!(images.cached_image_thumb(file_id).is_some());
    assert!(images.cached_image_full(file_id).is_none());

    // Entering 1:1 inspection promotes the file image to `FullResolutionOnDemand`.
    vcx.update(|_, cx| {
        history.update(cx, |h, cx| {
            h.test_set_image_zoom_pan_state(true, 1.0, (0.0, 0.0));
            cx.notify();
        });
    });
    redraw_headless(&mut vcx);
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert!(
        vcx.read(|cx| history.read(cx).test_cached_image_full_res()),
        "dual-pane 1:1 inspection must promote file image to full resolution"
    );
    assert!(images.cached_image_full(file_id).is_some());

    // Returning to fit mode immediately releases the full-resolution cache.
    vcx.update(|_, cx| {
        history.update(cx, |h, cx| {
            h.test_set_image_zoom_pan_state(false, 1.0, (0.0, 0.0));
            cx.notify();
        });
    });
    redraw_headless(&mut vcx);
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert!(!vcx.read(|cx| history.read(cx).test_cached_image_full_res()));
    assert!(images.cached_image_full(file_id).is_none());

    // Hiding the panel releases the preview handle while the selection survives; the next frame
    // must reload the file image cleanly instead of leaving the canvas stuck on "loading".
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.release_window_preview_images(window, cx);
            cx.notify();
        });
    });
    redraw_headless(&mut vcx);
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_file_image_canvas_rendered(&mut vcx, "after release");

    // Removing the file from disk and draining caches falls back to the plain file list cleanly
    // instead of retrying the read every frame.
    let _ = std::fs::remove_file(&shot);
    let _ = images.drain_image_cache();
    vcx.update(|window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.release_window_preview_images(window, cx);
            cx.notify();
        });
    });
    redraw_headless(&mut vcx);
    assert!(
        vcx.debug_bounds("preview-file-image-stack").is_none(),
        "missing local image file must fall back to the plain file list"
    );

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}
