//! Image preview subcard (fit vs. original zoom and offline OCR card) and file list preview
//! subcard with missing-path detection, UNC non-blocking guard, and native file manager reveal.

use std::rc::Rc;

use cbx_model::ClipItem;
use cbx_ui_primitives::{KitIcon, ThemePalette, kit_icon, mono_font_family, spx};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, CursorStyle, FontWeight, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ObjectFit, ScrollDelta, ScrollEvent, SharedString, div, img, px,
};

use super::{
    PreparedPreview, PreviewCallbacks, PreviewRenderProps, SnippetCopyAction, StringAction,
};

fn is_zh_locale() -> bool {
    crate::i18n::current_locale()
        .to_ascii_lowercase()
        .starts_with("zh")
}

/// Extracts canonical file path entries from a `ClipKind::Files` clip item (`meta_json["paths"]`
/// falling back to non-empty lines of `full_text`).
pub(crate) fn extract_file_paths_from_item(item: &ClipItem) -> Vec<String> {
    let meta: serde_json::Value = serde_json::from_str(&item.summary.meta_json).unwrap_or_default();
    let from_meta = meta["paths"].as_array().map(|arr| {
        arr.iter()
            .filter_map(|v| v.as_str().map(str::trim))
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    });
    match from_meta {
        Some(paths) if !paths.is_empty() => paths,
        _ => item
            .full_text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
    }
}

/// Joins one or more file paths with `\n` for plain-text "Copy file paths only" actions.
pub(crate) fn format_file_paths_for_copy(paths: &[String]) -> String {
    paths
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Counts how many entries in `PreparedPreview::file_entries` no longer exist on disk.
pub(crate) fn count_missing_file_entries(entries: &[(String, bool)]) -> usize {
    entries.iter().filter(|(_, exists)| !*exists).count()
}

/// Returns the logical pixel upper bound `(max_w, max_h)` for "Fit" image preview mode so
/// small images/icons are never upscaled past their native logical dimensions, while returning
/// `None` when image dimensions are unavailable so the canvas falls back to unconstrained contain.
pub(crate) fn image_fit_logical_cap(orig_w: u64, orig_h: u64) -> Option<(f32, f32)> {
    if orig_w == 0 || orig_h == 0 {
        return None;
    }
    Some(((orig_w as f32).max(1.0), (orig_h as f32).max(1.0)))
}

/// Computes the exact rendered logical dimensions of an image inside an available preview canvas
/// `(avail_w, avail_h)` under `ObjectFit::Contain` with the native-size cap enforced.
#[cfg(test)]
fn compute_image_fit_rendered_size(
    orig_w: u64,
    orig_h: u64,
    avail_w: f32,
    avail_h: f32,
) -> Option<(f32, f32)> {
    if avail_w <= 0.0 || avail_h <= 0.0 {
        return None;
    }
    let (cap_w, cap_h) = image_fit_logical_cap(orig_w, orig_h)?;
    let box_w = avail_w.min(cap_w);
    let box_h = avail_h.min(cap_h);
    let scale = (box_w / cap_w).min(box_h / cap_h).min(1.0);
    Some((cap_w * scale, cap_h * scale))
}

/// Minimum interactive zoom factor (`20%`) for right-pane image preview wheel zooming.
pub(crate) const PREVIEW_IMAGE_ZOOM_MIN: f32 = 0.20;

/// Maximum interactive zoom factor (`400%`) for right-pane image preview wheel zooming.
pub(crate) const PREVIEW_IMAGE_ZOOM_MAX: f32 = 4.00;

/// Multiplicative wheel zoom step (`1.18x` per notch).
const PREVIEW_IMAGE_ZOOM_STEP_RATIO: f32 = 1.18;

/// Estimates the baseline `Contain` scale ratio of `(orig_w, orig_h)` inside `approx_viewport`.
pub(crate) fn estimate_image_fit_scale(orig_dims: (u64, u64), approx_viewport: (f32, f32)) -> f32 {
    let (orig_w, orig_h) = orig_dims;
    let (vp_w, vp_h) = (approx_viewport.0.max(80.0), approx_viewport.1.max(60.0));
    if orig_w == 0 || orig_h == 0 {
        return 1.0;
    }
    let ratio = (vp_w / orig_w as f32).min(vp_h / orig_h as f32).min(1.0);
    ratio.clamp(PREVIEW_IMAGE_ZOOM_MIN, 1.0)
}

/// Steps the right-pane image preview zoom smoothly from either `Fit` mode (`!actual_size`) or
/// active zoomed/actual mode (`actual_size`), returning `(next_actual_size, next_zoom_factor)`.
///
/// Zooming down to or below the baseline `Fit` ratio while shrinking automatically snaps back
/// into clean `Fit` mode (`(false, 1.0)`) so the user never gets stuck in a tiny floating stamp.
pub(crate) fn step_preview_image_zoom(
    actual_size: bool,
    current_zoom: f32,
    wheel_steps: f32,
    orig_dims: (u64, u64),
    approx_viewport: (f32, f32),
) -> (bool, f32) {
    if !wheel_steps.is_finite() || wheel_steps.abs() < 0.01 {
        return (
            actual_size,
            current_zoom.clamp(PREVIEW_IMAGE_ZOOM_MIN, PREVIEW_IMAGE_ZOOM_MAX),
        );
    }
    let fit_scale = estimate_image_fit_scale(orig_dims, approx_viewport);
    if !actual_size && wheel_steps < 0.0 {
        return (false, 1.0);
    }
    let start_zoom = if actual_size {
        current_zoom.clamp(PREVIEW_IMAGE_ZOOM_MIN, PREVIEW_IMAGE_ZOOM_MAX)
    } else {
        fit_scale
    };
    let factor = PREVIEW_IMAGE_ZOOM_STEP_RATIO.powf(wheel_steps.clamp(-4.0, 4.0));
    let next = (start_zoom * factor).clamp(PREVIEW_IMAGE_ZOOM_MIN, PREVIEW_IMAGE_ZOOM_MAX);
    if wheel_steps < 0.0 && next <= fit_scale + 0.008 {
        (false, 1.0)
    } else {
        (true, next)
    }
}

/// Clamps interactive pan offset `(pan_x, pan_y)` so at least `64px` (or half the image) always
/// remains visible inside `approx_viewport`, keeping center `(0.0, 0.0)` when the image fits.
pub(crate) fn clamp_preview_image_pan(
    pan: (f32, f32),
    scaled_size: (f32, f32),
    approx_viewport: (f32, f32),
) -> (f32, f32) {
    let vp_w = approx_viewport.0.max(80.0);
    let vp_h = approx_viewport.1.max(60.0);
    let max_x = ((scaled_size.0 - vp_w * 0.45).max(0.0) * 0.5 + vp_w * 0.25).max(0.0);
    let max_y = ((scaled_size.1 - vp_h * 0.45).max(0.0) * 0.5 + vp_h * 0.25).max(0.0);
    let lim_x = if scaled_size.0 <= vp_w { 0.0 } else { max_x };
    let lim_y = if scaled_size.1 <= vp_h { 0.0 } else { max_y };
    (
        if pan.0.is_finite() {
            pan.0.clamp(-lim_x, lim_x)
        } else {
            0.0
        },
        if pan.1.is_finite() {
            pan.1.clamp(-lim_y, lim_y)
        } else {
            0.0
        },
    )
}

/// Renders the recessed cool-gray framed image preview canvas subcard (supporting wheel zoom,
/// centered `1:1` view, and drag-to-pan) alongside the offline OCR subcard.
pub(super) fn render_image_main(
    item: &ClipItem,
    prep: &PreparedPreview,
    props: &PreviewRenderProps<'_>,
    palette: &ThemePalette,
    callbacks: &PreviewCallbacks,
) -> AnyElement {
    let image_preview = props.image_preview.clone();
    let actual_size = props.image_actual_size;
    let zoom_factor = props
        .image_zoom_factor
        .clamp(PREVIEW_IMAGE_ZOOM_MIN, PREVIEW_IMAGE_ZOOM_MAX);
    let (pan_x, pan_y) = props.image_pan;
    let is_panning = props.image_panning;
    let copied_badge = props.copied_badge;
    let native_ocr_tag = props.native_ocr_tag;
    let ocr_engine_available = props.ocr_engine_available;
    let ocr_running = props.ocr_running;
    let ui_scale = props.ui_scale;
    let zh = is_zh_locale();
    let (w, h) = prep.image_dims;
    let ocr_cb = Rc::clone(&callbacks.on_run_ocr);
    let copy_ocr_cb = Rc::clone(&callbacks.on_copy_snippet);
    let wheel_zoom_cb = Rc::clone(&callbacks.on_wheel_image_zoom);
    let toggle_scale_cb = Rc::clone(&callbacks.on_toggle_image_scale);
    let pan_start_cb = Rc::clone(&callbacks.on_image_pan_start);
    let pan_move_cb = Rc::clone(&callbacks.on_image_pan_move);
    let pan_end_cb = Rc::clone(&callbacks.on_image_pan_end);
    let item_id = item.summary.id;
    let ocr_text = item.summary.ocr_text.trim().to_owned();
    let has_ocr = !ocr_text.is_empty();
    let ocr_copied = copied_badge == Some("img-copy-ocr-btn");
    let zoom_pct = (zoom_factor * 100.0).round() as u32;
    let hud_badge = if actual_size {
        if zh {
            format!("{zoom_pct}% · 滚轮缩放 · 拖拽漫游")
        } else {
            format!("{zoom_pct}% · Wheel zoom · Drag pan")
        }
    } else if zh {
        "滚轮放大 · 双击 1:1".to_owned()
    } else {
        "Wheel to zoom · Double-click 1:1".to_owned()
    };

    let engine_caption = if zh {
        format!("{native_ocr_tag} · 本地引擎")
    } else {
        format!("{native_ocr_tag} · Local Engine")
    };
    let ocr_ready_pill = if zh {
        "● 离线 OCR 已识别".to_owned()
    } else {
        "● Offline OCR Ready".to_owned()
    };

    div()
        .size_full()
        .min_w_0()
        .min_h_0()
        .flex()
        .flex_col()
        .gap(px(spx(ui_scale, 10.0)))
        .child(
            div()
                .flex_1()
                .min_h(px(spx(ui_scale, 128.0)))
                .w_full()
                .min_w_0()
                .rounded(px(spx(ui_scale, 10.0)))
                .bg(palette.bg_subcard)
                .p(px(spx(ui_scale, 8.0)))
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(
                    div()
                        .id("preview-img-canvas-well")
                        .relative()
                        .flex_1()
                        .w_full()
                        .min_w_0()
                        .min_h_0()
                        .rounded(px(spx(ui_scale, 8.0)))
                        .bg(palette.bg_surface)
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .on_scroll(move |ev: &ScrollEvent, _, cx| {
                            let dy = match ev.delta {
                                ScrollDelta::Lines(p) => p.y,
                                ScrollDelta::Pixels(p) => f32::from(p.y) / 36.0,
                            };
                            if dy.abs() >= 0.01 {
                                cx.stop_propagation();
                                let step = if dy > 0.0 { 1.0 } else { -1.0 };
                                wheel_zoom_cb(step, cx);
                            }
                        })
                        .child(if let Some(decoded) = image_preview {
                            let mut image_el =
                                img(decoded.into_image_source()).rounded(px(spx(ui_scale, 6.0)));
                            if !actual_size {
                                image_el = image_el
                                    .min_w_0()
                                    .min_h_0()
                                    .size_full()
                                    .object_fit(ObjectFit::Contain);
                                if let Some((cap_w, cap_h)) = image_fit_logical_cap(w, h) {
                                    image_el = image_el.max_w(px(cap_w)).max_h(px(cap_h));
                                }
                                let dbl_cb = Rc::clone(&toggle_scale_cb);
                                div()
                                    .id("preview-img-fit-box")
                                    .debug_selector(|| "preview-img-fit-box".to_owned())
                                    .flex_1()
                                    .w_full()
                                    .min_w_0()
                                    .min_h_0()
                                    .p(px(spx(ui_scale, 6.0)))
                                    .overflow_hidden()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        move |ev: &MouseDownEvent, _, cx| {
                                            if ev.click_count >= 2 {
                                                cx.stop_propagation();
                                                dbl_cb(cx);
                                            }
                                        },
                                    )
                                    .child(image_el)
                                    .into_any_element()
                            } else if w > 0 && h > 0 {
                                let img_w = (w as f32 * zoom_factor).round().max(16.0);
                                let img_h = (h as f32 * zoom_factor).round().max(16.0);
                                image_el = image_el.size_full();
                                let dbl_cb = Rc::clone(&toggle_scale_cb);
                                let pan_end_move = Rc::clone(&pan_end_cb);
                                div()
                                    .id("preview-img-actual-scroll")
                                    .debug_selector(|| "preview-img-actual-scroll".to_owned())
                                    .cursor(if is_panning {
                                        CursorStyle::ClosedHand
                                    } else {
                                        CursorStyle::OpenHand
                                    })
                                    .relative()
                                    .flex_1()
                                    .w_full()
                                    .min_w_0()
                                    .min_h_0()
                                    .overflow_hidden()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        move |ev: &MouseDownEvent, _, cx| {
                                            cx.stop_propagation();
                                            if ev.click_count >= 2 {
                                                dbl_cb(cx);
                                            } else {
                                                pan_start_cb(ev.position, cx);
                                            }
                                        },
                                    )
                                    .on_mouse_move(move |ev: &MouseMoveEvent, _, cx| {
                                        if is_panning {
                                            cx.stop_propagation();
                                            if ev.pressed_button == Some(MouseButton::Left) {
                                                pan_move_cb(ev.position, cx);
                                            } else {
                                                pan_end_move(cx);
                                            }
                                        }
                                    })
                                    .on_mouse_up(
                                        MouseButton::Left,
                                        move |_: &MouseUpEvent, _, cx| {
                                            if is_panning {
                                                cx.stop_propagation();
                                                pan_end_cb(cx);
                                            }
                                        },
                                    )
                                    .child(
                                        div()
                                            .debug_selector(|| "preview-img-actual-node".to_owned())
                                            .relative()
                                            .left(px(pan_x))
                                            .top(px(pan_y))
                                            .w(px(img_w))
                                            .h(px(img_h))
                                            .flex_shrink_0()
                                            .child(image_el),
                                    )
                                    .into_any_element()
                            } else {
                                image_el = image_el
                                    .min_w_0()
                                    .min_h_0()
                                    .size_full()
                                    .object_fit(ObjectFit::Contain);
                                div()
                                    .id("preview-img-actual-scroll")
                                    .debug_selector(|| "preview-img-actual-scroll".to_owned())
                                    .flex_1()
                                    .w_full()
                                    .min_w_0()
                                    .min_h_0()
                                    .overflow_hidden()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(image_el)
                                    .into_any_element()
                            }
                        } else {
                            div()
                                .flex_1()
                                .flex()
                                .items_center()
                                .justify_center()
                                .font_family(mono_font_family())
                                .text_size(px(spx(ui_scale, 11.0)))
                                .text_color(palette.text_muted)
                                .child(crate::t!("preview.image_loading").to_string())
                                .into_any_element()
                        })
                        .child(
                            div()
                                .absolute()
                                .right(px(spx(ui_scale, 7.0)))
                                .bottom(px(spx(ui_scale, 6.0)))
                                .px(px(spx(ui_scale, 7.0)))
                                .py(px(spx(ui_scale, 2.0)))
                                .rounded(px(999.0))
                                .bg(palette.bg_subcard.opacity(0.86))
                                .text_size(px(spx(ui_scale, 9.5)))
                                .line_height(px(spx(ui_scale, 13.0)))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if actual_size {
                                    palette.accent_blue
                                } else {
                                    palette.text_muted
                                })
                                .child(hud_badge),
                        ),
                ),
        )
        .child(
            div()
                .w_full()
                .flex_shrink_0()
                .max_h(px(spx(ui_scale, 88.0)))
                .rounded(px(spx(ui_scale, 10.0)))
                .bg(palette.bg_subcard)
                .pt(px(spx(ui_scale, 9.0)))
                .px(px(spx(ui_scale, 12.0)))
                .pb(px(spx(ui_scale, 10.0)))
                .flex()
                .flex_col()
                .gap(px(spx(ui_scale, 5.0)))
                .overflow_hidden()
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spx(ui_scale, 6.0)))
                        .child(if has_ocr {
                            div()
                                .px(px(spx(ui_scale, 7.0)))
                                .py(px(spx(ui_scale, 2.0)))
                                .rounded(px(spx(ui_scale, 5.0)))
                                .bg(palette.accent_green_soft)
                                .text_size(px(spx(ui_scale, 9.5)))
                                .line_height(px(spx(ui_scale, 13.0)))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.accent_green_ink)
                                .child(ocr_ready_pill)
                                .into_any_element()
                        } else if ocr_running {
                            div()
                                .id("img-ocr-running-chip")
                                .px(px(spx(ui_scale, 7.0)))
                                .py(px(spx(ui_scale, 2.0)))
                                .rounded(px(spx(ui_scale, 5.0)))
                                .bg(palette.accent_purple_soft)
                                .text_size(px(spx(ui_scale, 9.5)))
                                .line_height(px(spx(ui_scale, 13.0)))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.accent_purple)
                                .child(crate::t!("preview.ocr_running").to_string())
                                .into_any_element()
                        } else if !ocr_engine_available {
                            div()
                                .id("img-ocr-unavailable-chip")
                                .px(px(spx(ui_scale, 7.0)))
                                .py(px(spx(ui_scale, 2.0)))
                                .rounded(px(spx(ui_scale, 5.0)))
                                .bg(palette.accent_amber_soft)
                                .text_size(px(spx(ui_scale, 9.5)))
                                .line_height(px(spx(ui_scale, 13.0)))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.accent_amber_ink)
                                .child(crate::t!("preview.ocr_unavailable_badge").to_string())
                                .into_any_element()
                        } else {
                            div()
                                .id("img-run-ocr-btn")
                                .cursor_pointer()
                                .px(px(spx(ui_scale, 8.0)))
                                .py(px(spx(ui_scale, 2.0)))
                                .rounded(px(spx(ui_scale, 5.0)))
                                .bg(palette.bg_control_secondary)
                                .hover(|s| s.opacity(0.86))
                                .flex()
                                .items_center()
                                .gap(px(spx(ui_scale, 4.0)))
                                .text_size(px(spx(ui_scale, 9.5)))
                                .line_height(px(spx(ui_scale, 13.0)))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.text_secondary)
                                .on_click(move |_, _, _| ocr_cb(item_id))
                                .child(kit_icon(
                                    KitIcon::ScanText,
                                    spx(ui_scale, 10.5),
                                    palette.text_secondary,
                                ))
                                .child(crate::t!("preview.ocr_run").to_string())
                                .into_any_element()
                        })
                        .child(if has_ocr {
                            let text_for_copy = ocr_text.clone();
                            div()
                                .id("img-copy-ocr-btn")
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .gap(px(spx(ui_scale, 6.0)))
                                .on_click(move |_, _, cx| {
                                    copy_ocr_cb(
                                        SharedString::from("img-copy-ocr-btn"),
                                        text_for_copy.clone(),
                                        cx,
                                    )
                                })
                                .child(
                                    div()
                                        .text_size(px(spx(ui_scale, 9.5)))
                                        .line_height(px(spx(ui_scale, 13.0)))
                                        .text_color(if ocr_copied {
                                            palette.accent_green_ink
                                        } else {
                                            palette.text_placeholder
                                        })
                                        .child(if ocr_copied {
                                            format!("{} ✓", crate::t!("preview.copied"))
                                        } else {
                                            engine_caption
                                        }),
                                )
                                .into_any_element()
                        } else {
                            div()
                                .text_size(px(spx(ui_scale, 9.5)))
                                .line_height(px(spx(ui_scale, 13.0)))
                                .text_color(palette.text_placeholder)
                                .child(engine_caption)
                                .into_any_element()
                        }),
                )
                .child(
                    div()
                        .id("img-ocr-text-scroll")
                        .w_full()
                        .max_h(px(spx(ui_scale, 48.0)))
                        .overflow_y_scroll()
                        .text_size(px(spx(ui_scale, 11.0)))
                        .line_height(px(spx(ui_scale, 16.0)))
                        .text_color(if has_ocr {
                            palette.text_secondary
                        } else if ocr_running {
                            palette.accent_purple
                        } else if !ocr_engine_available {
                            palette.accent_amber_ink
                        } else {
                            palette.text_muted
                        })
                        .child(if has_ocr {
                            ocr_text
                        } else if ocr_running {
                            crate::t!("preview.ocr_running").to_string()
                        } else if !ocr_engine_available {
                            crate::t!("preview.ocr_unavailable").to_string()
                        } else {
                            crate::t!("preview.ocr_empty").to_string()
                        }),
                ),
        )
        .into_any_element()
}

/// Renders the pure-white file list preview subcard, dimming missing or moved paths with an
/// explicit status hint badge while preserving click-to-copy-path and native OS reveal.
pub(super) fn render_files_main(
    prep: &PreparedPreview,
    copied_badge: Option<&str>,
    ui_scale: f32,
    palette: &ThemePalette,
    on_copy_snippet: &SnippetCopyAction,
    on_reveal_file: &StringAction,
) -> AnyElement {
    let missing_count = count_missing_file_entries(&prep.file_entries);
    let mut list = div()
        .id("preview-files-scroll")
        .size_full()
        .rounded(px(spx(ui_scale, 10.0)))
        .bg(palette.bg_subcard)
        .p(px(spx(ui_scale, 10.0)))
        .flex()
        .flex_col()
        .gap(px(spx(ui_scale, 6.0)))
        .overflow_y_scroll();

    if missing_count > 0 {
        list = list.child(
            div()
                .w_full()
                .flex_shrink_0()
                .rounded(px(spx(ui_scale, 7.0)))
                .bg(palette.accent_amber_soft)
                .px(px(spx(ui_scale, 9.0)))
                .py(px(spx(ui_scale, 5.0)))
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 6.0)))
                .child(
                    div()
                        .size(px(spx(ui_scale, 6.0)))
                        .rounded(px(999.0))
                        .flex_shrink_0()
                        .bg(palette.accent_amber),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(spx(ui_scale, 10.0)))
                        .line_height(px(spx(ui_scale, 13.5)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.accent_amber_ink)
                        .truncate()
                        .child(
                            crate::t!("preview.missing_files_summary", count = missing_count)
                                .to_string(),
                        ),
                ),
        );
    }

    for (idx, (path, exists)) in prep.file_entries.iter().enumerate() {
        let exists = *exists;
        let cb = Rc::clone(on_copy_snippet);
        let reveal_cb = Rc::clone(on_reveal_file);
        let path_copy = path.clone();
        let path_reveal = path.clone();
        let row_key = SharedString::from(format!("file-row-{idx}"));
        let row_key_click = row_key.clone();
        let show_copied = copied_badge == Some(row_key.as_ref());
        list = list.child(
            div()
                .id(row_key)
                .cursor_pointer()
                .w_full()
                .flex_shrink_0()
                .rounded(px(spx(ui_scale, 8.0)))
                .bg(if show_copied {
                    palette.accent_green_soft
                } else if exists {
                    palette.bg_control_secondary
                } else {
                    palette.bg_surface
                })
                .when(!exists && !show_copied, |el| el.opacity(0.68))
                .hover(|s| s.opacity(0.88))
                .px(px(spx(ui_scale, 9.0)))
                .py(px(spx(ui_scale, 6.0)))
                .on_click(move |_, _, cx| cb(row_key_click.clone(), path_copy.clone(), cx))
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 8.0)))
                .child(
                    div()
                        .px(px(spx(ui_scale, 5.5)))
                        .py(px(spx(ui_scale, 1.5)))
                        .rounded(px(spx(ui_scale, 4.5)))
                        .bg(if exists {
                            palette.accent_green_soft
                        } else {
                            palette.accent_amber_soft
                        })
                        .font_family(mono_font_family())
                        .text_size(px(spx(ui_scale, 9.0)))
                        .line_height(px(spx(ui_scale, 12.0)))
                        .font_weight(FontWeight::BOLD)
                        .text_color(if exists {
                            palette.accent_green_ink
                        } else {
                            palette.accent_amber_ink
                        })
                        .child(if exists {
                            "FILE".to_owned()
                        } else {
                            crate::t!("preview.missing_file").to_string()
                        }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(mono_font_family())
                        .text_size(px(spx(ui_scale, 10.5)))
                        .line_height(px(spx(ui_scale, 15.0)))
                        .text_color(if exists {
                            palette.text_primary
                        } else {
                            palette.text_muted
                        })
                        .truncate()
                        .child(path.clone()),
                )
                .when(show_copied, |el| {
                    el.child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(spx(ui_scale, 10.0)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.accent_green_ink)
                            .child(format!("{} ✓", crate::t!("preview.copied"))),
                    )
                })
                .when(!exists && !show_copied, |el| {
                    el.child(
                        div()
                            .flex_shrink_0()
                            .px(px(spx(ui_scale, 6.0)))
                            .py(px(spx(ui_scale, 1.5)))
                            .rounded(px(spx(ui_scale, 4.0)))
                            .bg(palette.bg_subcard)
                            .text_size(px(spx(ui_scale, 9.0)))
                            .line_height(px(spx(ui_scale, 12.0)))
                            .text_color(palette.text_muted)
                            .child(crate::t!("preview.missing_file_hint").to_string()),
                    )
                })
                .when(exists && !show_copied, |el| {
                    el.child(
                        div()
                            .id(SharedString::from(format!("file-reveal-{idx}")))
                            .cursor_pointer()
                            .flex_shrink_0()
                            .px(px(spx(ui_scale, 7.0)))
                            .py(px(spx(ui_scale, 2.0)))
                            .rounded(px(spx(ui_scale, 5.0)))
                            .bg(palette.bg_subcard)
                            .hover(|s| {
                                s.bg(palette.accent_blue_soft)
                                    .text_color(palette.accent_blue)
                            })
                            .text_size(px(spx(ui_scale, 9.5)))
                            .line_height(px(spx(ui_scale, 12.0)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text_secondary)
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                reveal_cb(path_reveal.clone());
                            })
                            .child(crate::t!("preview.reveal_file").to_string()),
                    )
                }),
        );
    }

    list.into_any_element()
}

#[cfg(test)]
mod tests {
    use cbx_model::{ClipItemId, ClipKind, ClipSummary, SmartSubtype};

    use super::*;

    #[test]
    fn image_fit_preview_scales_dynamically_with_container_without_upscaling_small_images() {
        let compact = compute_image_fit_rendered_size(1920, 1080, 354.0, 150.0);
        let tiled = compute_image_fit_rendered_size(1920, 1080, 1200.0, 720.0);
        assert!(compact.is_some() && tiled.is_some());
        if let (Some((cw, ch)), Some((tw, th))) = (compact, tiled) {
            assert!((ch - 150.0).abs() < 0.01);
            assert!((cw / ch - 1920.0 / 1080.0).abs() < 0.01);
            assert!((tw - 1200.0).abs() < 0.01);
            assert!((th - 675.0).abs() < 0.01);
            assert!(tw > 340.0 && th > 134.0);
        }

        assert_eq!(
            compute_image_fit_rendered_size(1920, 1080, 2560.0, 1440.0),
            Some((1920.0, 1080.0))
        );
        assert_eq!(image_fit_logical_cap(48, 48), Some((48.0, 48.0)));
        assert_eq!(
            compute_image_fit_rendered_size(48, 48, 900.0, 600.0),
            Some((48.0, 48.0))
        );

        let portrait = compute_image_fit_rendered_size(200, 800, 354.0, 150.0);
        assert!(portrait.is_some());
        if let Some((pw, ph)) = portrait {
            assert!((ph - 150.0).abs() < 0.01);
            assert!((pw - 37.5).abs() < 0.01);
        }

        assert_eq!(image_fit_logical_cap(0, 100), None);
        assert_eq!(image_fit_logical_cap(100, 0), None);
        assert_eq!(image_fit_logical_cap(0, 0), None);
    }

    #[test]
    fn file_path_extraction_copy_join_and_missing_count_behave_deterministically() {
        let item = ClipItem {
            summary: ClipSummary {
                id: ClipItemId(12),
                kind: ClipKind::Files,
                subtype: SmartSubtype::Plain,
                content_hash: "files".to_owned(),
                preview_text: "a.txt".to_owned(),
                alias: String::new(),
                ocr_text: String::new(),
                source_app_name: None,
                byte_size: 0,
                is_pinned: false,
                pin_order: None,
                group_id: None,
                created_at_ms: 0,
                updated_at_ms: 0,
                use_count: 1,
                thumb_ref: None,
                detected_lang: None,
                meta_json: r#"{"paths":["/tmp/one.txt","  /tmp/two.rs  ",""]}"#.to_owned(),
                sync_uuid: String::new(),
                derived_text: None,
                has_native_formats: false,
                tags: Vec::new(),
                match_snippet: None,
            },
            full_text: "/fallback/ignored.txt".to_owned(),
            payload_inline: None,
            blob_ref: None,
            formats: Vec::new(),
        };
        let paths = extract_file_paths_from_item(&item);
        assert_eq!(paths, vec!["/tmp/one.txt", "/tmp/two.rs"]);
        assert_eq!(
            format_file_paths_for_copy(&paths),
            "/tmp/one.txt\n/tmp/two.rs"
        );

        let entries = vec![
            ("/existing/a.txt".to_owned(), true),
            ("/missing/b.txt".to_owned(), false),
            ("/missing/c.txt".to_owned(), false),
        ];
        assert_eq!(count_missing_file_entries(&entries), 2);
    }

    #[test]
    fn counterexample_preview_image_wheel_zoom_steps_continuously_from_fit_and_snaps_back() {
        let orig = (1632_u64, 1155_u64);
        let vp = (362.0_f32, 210.0_f32);
        let fit = estimate_image_fit_scale(orig, vp);
        assert!(fit > 0.18 && fit < 0.25);

        // Scrolling down while already in Fit stays in Fit cleanly.
        assert_eq!(
            step_preview_image_zoom(false, 1.0, -1.0, orig, vp),
            (false, 1.0)
        );
        // Scrolling up one notch from Fit starts smoothly from `fit` instead of jumping 4x to 100%.
        let (actual1, z1) = step_preview_image_zoom(false, 1.0, 1.0, orig, vp);
        assert!(actual1);
        assert!(z1 > fit && z1 < fit * 1.25);

        // Scrolling back down one notch snaps cleanly back into Fit mode (`(false, 1.0)`).
        let (actual_back, z_back) = step_preview_image_zoom(actual1, z1, -1.0, orig, vp);
        assert!(!actual_back);
        assert_eq!(z_back, 1.0);
    }

    #[test]
    fn property_preview_image_zoom_and_pan_stay_bounded_and_reversible() {
        for &(ow, oh) in &[
            (1920_u64, 1080),
            (1080, 1920),
            (64, 64),
            (3840, 2160),
            (0, 0),
        ] {
            let vp = (360.0_f32, 210.0_f32);
            let mut actual = false;
            let mut z = 1.0_f32;
            for _ in 0..24 {
                let (na, nz) = step_preview_image_zoom(actual, z, 1.0, (ow, oh), vp);
                assert!(na);
                assert!((PREVIEW_IMAGE_ZOOM_MIN..=PREVIEW_IMAGE_ZOOM_MAX).contains(&nz));
                assert!(nz >= z - 1e-4 || !actual);
                actual = na;
                z = nz;
            }
            for _ in 0..32 {
                let (na, nz) = step_preview_image_zoom(actual, z, -1.0, (ow, oh), vp);
                assert!((PREVIEW_IMAGE_ZOOM_MIN..=PREVIEW_IMAGE_ZOOM_MAX).contains(&nz));
                actual = na;
                z = nz;
            }
            assert!(!actual);
            assert_eq!(z, 1.0);

            let (px_c, py_c) =
                clamp_preview_image_pan((99_999.0, -99_999.0), (ow as f32, oh as f32), vp);
            assert!(px_c.is_finite() && py_c.is_finite());
            if (ow as f32) <= vp.0 && (oh as f32) <= vp.1 {
                assert_eq!((px_c, py_c), (0.0, 0.0));
            }
        }
    }
}
