//! Regression coverage for list, delayed fit, inspection and fallback transitions.
use super::*;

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

    // Moving between displays must never opt the user into reading the original.
    vcx.simulate_scale_factor_change(2.0);
    redraw_headless(&mut vcx);
    vcx.run_until_parked();
    vcx.background_executor
        .advance_clock(std::time::Duration::from_millis(150));
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_preview_width()),
        Some(768)
    );
    assert!(!vcx.read(|cx| history.read(cx).test_cached_image_full_res()));
    assert!(images.cached_image_full(img_id).is_none());
    vcx.simulate_scale_factor_change(1.0);
    redraw_headless(&mut vcx);
    vcx.run_until_parked();
    assert!(!vcx.read(|cx| history.read(cx).test_cached_image_full_res()));
    assert!(images.cached_image_full(img_id).is_none());

    // 5. Re-entering 1:1 full inspection and switching back to slim mode must release full cache cleanly.
    click_debug_selector(&mut vcx, "top-img-scale-chip", Modifiers::none());
    redraw_headless(&mut vcx);
    assert!(images.cached_image_full(img_id).is_some());
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_preview_width()),
        Some(1024)
    );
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
    let img_buf = image::RgbaImage::from_fn(960, 540, |x, y| {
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
                width: 960,
                height: 540,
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
        image: cbx_ui_core::image_registry::CachedGpuImage::from_bgra_image(
            256,
            144,
            vec![128; 256 * 144 * 4],
        ),
        image_orig_dims: (960, 540),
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
    let query = cbx_ipc::host::projection::project_history_query(runtime.as_ref());
    assert!(
        query
            .load_preview_source(img_id, "stale".into())
            .unwrap()
            .is_none()
    );
    let handle = cx.open_window(size(px(500.0), px(540.0)), move |window, cx| {
        let op_gen = Rc::new(std::cell::Cell::new(1_u64));
        let view = cx.new(|cx| {
            let mut popup = crate::hover_preview::HoverPreviewPopupView::new(
                hover_port,
                initial_spec,
                op_gen,
                window,
                cx,
            );
            popup.image_query = Some(query);
            popup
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
    vcx.simulate_scale_factor_change(1.5);
    redraw_headless(&mut vcx);
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| popup.read(cx).test_texture_width()),
        Some(256)
    );
    vcx.background_executor
        .advance_clock(std::time::Duration::from_millis(150));
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| popup.read(cx).test_texture_width()),
        Some(768)
    );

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
    vcx.background_executor
        .advance_clock(std::time::Duration::from_millis(150));
    vcx.run_until_parked();
    assert_eq!(vcx.read(|cx| popup.read(cx).test_texture_width()), None);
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

    // A summary alone cannot decode the embedded PNG. Only a stable target may publish it.
    let embedded_id = runtime.history().ingest_event(CapturedClipboardEvent {
        payload: ClipboardPayload::Text { plain: "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAA8AAAAACCAIAAAAYfCLuAAAAJUlEQVR4nO3OQQkAAAgEMKNfc63gT4TBAqwqDQAAbN0PAAAgbwzcnDkm5Ecu3gAAAABJRU5ErkJggg==".to_owned() },
        native_formats: Vec::new(),
        source_app_name: None,
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: 1_700_010_002_000,
    }).unwrap().unwrap();
    runtime.history().sync_barrier().unwrap();
    let mut embedded = runtime.history().load_cold_clip(embedded_id).unwrap();
    assert_eq!(embedded.summary.subtype, cbx_domain::SmartSubtype::Base64);
    embedded.full_text.truncate(26);
    let content = cbx_ui_history::HoverPreviewContent::Clip {
        prepared: Rc::new(cbx_ui_history::preview::PreparedPreview::from_item(
            &embedded,
        )),
        item: Rc::new(embedded),
        image: None,
        image_orig_dims: (0, 0),
    };
    for cancel in [true, false] {
        vcx.update(|window, cx| {
            popup.update(cx, |v, cx| {
                v.update_spec(
                    crate::hover_preview::HoverPreviewSpec {
                        content: content.clone(),
                        geometry: crate::hover_preview::compute_spec_geometry(&content),
                        opened_on_left: false,
                        anchor_row_center_y: 200,
                    },
                    false,
                    window,
                    cx,
                )
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        assert_eq!(vcx.read(|cx| popup.read(cx).test_texture_width()), None);
        if cancel {
            vcx.update(|window, cx| {
                popup.update(cx, |v, cx| {
                    let _ = v.clear_for_standby_or_lock(window, cx);
                })
            });
        }
        vcx.background_executor
            .advance_clock(std::time::Duration::from_millis(150));
        vcx.run_until_parked();
        redraw_headless(&mut vcx);
        assert_eq!(
            vcx.read(|cx| popup.read(cx).test_texture_width()),
            (!cancel).then_some(768)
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

    // Build a 960x720 synthetic PNG larger than the 256px thumbnail edge so `primary_blob_ref`
    // and `thumb_ref` are stored as two distinct CAS blobs.
    let mut img_buf = image::RgbaImage::new(960, 720);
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
            width: 960,
            height: 720,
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
        "960x720 PNG should generate a distinct thumbnail blob"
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

    let mut missing_thumb = cold_item.clone();
    missing_thumb.summary.thumb_ref = None;
    let _ = images.drain_image_cache();
    assert!(images.warm_image_thumb_from_item(&missing_thumb).is_none());
    assert!(
        images
            .warm_image_thumb_from_summary(&missing_thumb.summary)
            .is_none()
    );
    assert!(images.warm_image_thumb_from_item(&cold_item).is_some());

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
        include_bytes!("../../../../assets/brand/tray_icon_64.png"),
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

#[cfg_attr(
    not(debug_assertions),
    ignore = "GPUI debug selectors stripped in release"
)]
#[gpui_kit::test]
fn counterexample_large_local_file_image_refines_to_fit_tier_and_cancels_on_fast_switch(
    cx: &mut TestAppContext,
) {
    let _serial_guard = acquire_headless_ui_test_lock();
    let dir = IsolatedTestDir::new("file_image_fit_tier_debounce");
    let Some(runtime) = build_test_runtime(&dir) else {
        return;
    };
    runtime
        .config()
        .update_config(|c| c.portable.smooth_collapse_animation = false);

    // Ingest a text item first and a large local screenshot file second so row 0 is the image
    // file and row 1 is plain text.
    let text_id = runtime
        .history()
        .ingest_event(CapturedClipboardEvent {
            payload: ClipboardPayload::Text {
                plain: "plain text target for fast switch".to_owned(),
            },
            native_formats: Vec::new(),
            source_app_name: Some("Editor".to_owned()),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: 1_700_011_000_000,
        })
        .ok()
        .flatten()
        .unwrap_or_else(|| panic!("expected text clip id"));

    let shot = dir.path().join("HiResShot.png");
    let large_buf = image::RgbaImage::from_fn(1024, 768, |x, y| {
        image::Rgba([(x % 256) as u8, (y % 256) as u8, 200, 255])
    });
    assert!(
        large_buf
            .save_with_format(&shot, image::ImageFormat::Png)
            .is_ok()
    );
    let file_id = runtime
        .history()
        .ingest_event(CapturedClipboardEvent {
            payload: ClipboardPayload::Files {
                paths: vec![shot.to_string_lossy().into_owned()],
            },
            native_formats: Vec::new(),
            source_app_name: Some("CleanShot X".to_owned()),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: 1_700_011_001_000,
        })
        .ok()
        .flatten()
        .unwrap_or_else(|| panic!("expected file image clip id"));
    let _ = runtime.history().sync_barrier();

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
    vcx.simulate_scale_factor_change(2.0);
    vcx.run_until_parked();
    redraw_headless(&mut vcx);

    let history = vcx.read(|cx| workspace.read(cx).test_history());
    let images = vcx.read(|cx| history.read(cx).image_registry());

    // 1. Immediately on selection, dual-pane renders the 256px thumbnail placeholder without
    //    jumping straight to 2048px full resolution even on a 2x display.
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_preview_width()),
        Some(256)
    );
    assert!(!vcx.read(|cx| history.read(cx).test_cached_image_full_res()));

    // 2. After the 90ms settle debounce, the single-slot preview upgrades smoothly to 768px.
    vcx.background_executor
        .advance_clock(std::time::Duration::from_millis(150));
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_preview_width()),
        Some(768)
    );
    assert!(!vcx.read(|cx| history.read(cx).test_cached_image_full_res()));
    assert_eq!(images.full_image_cache_len(), 1);

    // 3. Switching away to the plain text row immediately drains the single-slot fit cache.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.test_select_clip_by_id(text_id, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(images.full_image_cache_len(), 0);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_preview_width()),
        None
    );

    // 4. Scrubbing onto the image file and moving away before the 90ms debounce cancels
    //    refinement so no stale 768px texture lands after the timer elapses.
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.test_select_clip_by_id(file_id, cx));
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    vcx.update(|window, cx| {
        history.update(cx, |h, cx| h.test_select_clip_by_id(text_id, cx));
        let _ = window.draw(cx);
    });
    vcx.background_executor
        .advance_clock(std::time::Duration::from_millis(150));
    vcx.run_until_parked();
    redraw_headless(&mut vcx);
    assert_eq!(images.full_image_cache_len(), 0);
    assert_eq!(
        vcx.read(|cx| history.read(cx).test_active_preview_width()),
        None
    );

    runtime.shell().shutdown_gracefully();
    runtime.history().shutdown();
}
