//! Top metadata strip, context utility pills, and three-tier responsive bottom Action Dock
//! for [`super::render_preview_card`].

use std::rc::Rc;

use cbx_engine::format_bytes;
use cbx_model::{BadgeTone, ClipItem, ClipKind, SmartSubtype};
use cbx_ui_primitives::{
    ActionDockTier, AppIcon, COMPACT_TOOLTIP_SHOW_DELAY, KitIcon, ThemePalette,
    action_dock_icon_btn, action_dock_primary_btn, action_dock_secondary_btn, app_icon,
    build_compact_tooltip, kit_icon, spx, was_blind_drag_consumed,
};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, FontWeight, SharedString, div, px};

use crate::platform_bridge::ui_weight_bold;

use super::media_file::format_file_paths_for_copy;
use super::{
    MAX_PREVIEW_TEXT_BYTES, PreparedPreview, PreviewCallbacks, PreviewRenderProps,
    format_relative_time,
};

fn is_zh_locale() -> bool {
    crate::i18n::current_locale()
        .to_ascii_lowercase()
        .starts_with("zh")
}

fn render_top_utility_chip(
    id: &'static str,
    label: String,
    active_copied: bool,
    ui_scale: f32,
    palette: &ThemePalette,
    on_click: impl Fn(&mut App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .cursor_pointer()
        .px(px(spx(ui_scale, 8.0)))
        .py(px(spx(ui_scale, 3.0)))
        .rounded(px(spx(ui_scale, 6.0)))
        .bg(if active_copied {
            palette.accent_green_soft
        } else {
            palette.bg_control_secondary
        })
        .hover(|s| s.opacity(0.86))
        .text_size(px(spx(ui_scale, 10.0)))
        .line_height(px(spx(ui_scale, 14.0)))
        .font_weight(FontWeight::MEDIUM)
        .text_color(if active_copied {
            palette.accent_green_ink
        } else {
            palette.text_secondary
        })
        .on_click(move |_, _, cx| {
            if !was_blind_drag_consumed() {
                on_click(cx);
            }
        })
        .child(label)
        .into_any_element()
}

/// Renders the `h=20` top metadata header with colored type pill, optional group tag,
/// dimensions/size/time summary, and context utility pills (`Fit`/`1:1`, `Save PNG`, `Copy Paths`, `Minify`).
pub(super) fn render_clean_top_meta(
    item: &ClipItem,
    prep: &PreparedPreview,
    props: &PreviewRenderProps<'_>,
    palette: &ThemePalette,
    callbacks: &PreviewCallbacks,
) -> AnyElement {
    let ui_scale = props.ui_scale;
    let group_name = props.group_name;
    let image_actual_size = props.image_actual_size;
    let copied_badge = props.copied_badge;
    let summary = &item.summary;
    let source = summary.source_app_name.as_deref().unwrap_or("System");
    let alias_trimmed = summary.alias.trim();
    let has_alias = !alias_trimmed.is_empty();
    let zh = is_zh_locale();

    let (type_pill_text, type_tone) = match summary.kind {
        ClipKind::Image => (
            format!("{} · PNG", crate::t!("filter.image")),
            BadgeTone::Blue,
        ),
        ClipKind::Files => (crate::t!("filter.files").to_string(), BadgeTone::Slate),
        ClipKind::Text | ClipKind::RichText => match summary.subtype {
            SmartSubtype::Color => ("COLOR · WCAG".to_owned(), BadgeTone::Amber),
            SmartSubtype::Url => {
                let is_https = item
                    .full_text
                    .trim()
                    .to_ascii_lowercase()
                    .starts_with("https:");
                if is_https {
                    ("HTTPS · SAFE".to_owned(), BadgeTone::Green)
                } else {
                    ("HTTP · URL".to_owned(), BadgeTone::Blue)
                }
            }
            SmartSubtype::Jwt => {
                let alg = prep.jwt_parts.as_ref().map_or("HS256", |j| j.alg.as_str());
                (format!("JWT · {alg}"), BadgeTone::Purple)
            }
            SmartSubtype::Json => {
                let suffix = if zh { "行" } else { "lines" };
                (
                    format!("JSON · {} {suffix}", prep.code_total_lines),
                    BadgeTone::Purple,
                )
            }
            SmartSubtype::Code => {
                let lang = summary.detected_lang.as_deref().unwrap_or("Code");
                let suffix = if zh { "行" } else { "lines" };
                (
                    format!("{lang} · {} {suffix}", prep.code_total_lines),
                    BadgeTone::Purple,
                )
            }
            SmartSubtype::Timestamp => ("UNIX · TIME".to_owned(), BadgeTone::Amber),
            SmartSubtype::Base64 => ("BASE64".to_owned(), BadgeTone::Purple),
            SmartSubtype::Plain => {
                if summary.kind == ClipKind::RichText {
                    ("RTF".to_owned(), BadgeTone::Blue)
                } else {
                    (crate::t!("filter.text").to_string(), BadgeTone::Blue)
                }
            }
        },
    };
    let (pill_bg, pill_fg) = palette.badge_tone_colors(type_tone);

    let time_str = format_relative_time(summary.updated_at_ms);
    let size_bytes = format_bytes(summary.byte_size);
    let meta_summary = match summary.kind {
        ClipKind::Image => {
            let (w, h) = prep.image_dims;
            if w > 0 && h > 0 {
                format!("{w} × {h} · {size_bytes} · {time_str}")
            } else {
                format!("{size_bytes} · {time_str}")
            }
        }
        ClipKind::Text | ClipKind::RichText
            if matches!(summary.subtype, SmartSubtype::Code | SmartSubtype::Json) =>
        {
            format!("{size_bytes} · {source} · {time_str}")
        }
        _ => format!("{size_bytes} · {source} · {time_str}"),
    };

    let on_group = Rc::clone(&callbacks.on_edit_group);

    let utility_chip: Option<AnyElement> = match summary.kind {
        ClipKind::Image => {
            let set_fit_cb = Rc::clone(&callbacks.on_set_image_fit_mode);
            let toggle_cb = Rc::clone(&callbacks.on_toggle_image_scale);
            let save_cb = Rc::clone(&callbacks.on_save_image);
            let img_id = summary.id;
            let img_saved = copied_badge == Some("top-img-save-chip");
            let fit_active = !image_actual_size;
            let zoom_pct = (props.image_zoom_factor * 100.0).round() as u32;
            let fit_label = if zh {
                "适应窗口".to_owned()
            } else {
                crate::t!("preview.fit_scale").to_string()
            };
            let actual_label = if image_actual_size && zoom_pct != 100 {
                format!("{zoom_pct}%")
            } else {
                crate::t!("preview.actual_scale").to_string()
            };
            let save_label = if img_saved {
                format!("{} ✓", crate::t!("settings.saved"))
            } else {
                crate::t!("preview.save_png").to_string()
            };
            Some(
                div()
                    .flex()
                    .items_center()
                    .gap(px(spx(ui_scale, 4.0)))
                    .child(
                        div()
                            .id("top-img-fit-chip")
                            .debug_selector(|| "top-img-fit-chip".to_owned())
                            .cursor_pointer()
                            .px(px(spx(ui_scale, 7.5)))
                            .py(px(spx(ui_scale, 3.0)))
                            .rounded(px(spx(ui_scale, 6.0)))
                            .bg(if fit_active {
                                palette.accent_blue_soft
                            } else {
                                palette.bg_control_secondary
                            })
                            .hover(|s| s.opacity(0.86))
                            .text_size(px(spx(ui_scale, 10.0)))
                            .line_height(px(spx(ui_scale, 14.0)))
                            .font_weight(if fit_active {
                                ui_weight_bold()
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(if fit_active {
                                palette.accent_blue
                            } else {
                                palette.text_secondary
                            })
                            .on_click(move |_, _, cx| {
                                if !was_blind_drag_consumed() {
                                    set_fit_cb(false, cx);
                                }
                            })
                            .child(fit_label),
                    )
                    .child(
                        div()
                            .id("top-img-scale-chip")
                            .debug_selector(|| "top-img-scale-chip".to_owned())
                            .cursor_pointer()
                            .px(px(spx(ui_scale, 7.5)))
                            .py(px(spx(ui_scale, 3.0)))
                            .rounded(px(spx(ui_scale, 6.0)))
                            .bg(if image_actual_size {
                                palette.accent_blue_soft
                            } else {
                                palette.bg_control_secondary
                            })
                            .hover(|s| s.opacity(0.86))
                            .text_size(px(spx(ui_scale, 10.0)))
                            .line_height(px(spx(ui_scale, 14.0)))
                            .font_weight(if image_actual_size {
                                ui_weight_bold()
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(if image_actual_size {
                                palette.accent_blue
                            } else {
                                palette.text_secondary
                            })
                            .on_click({
                                let set_actual_cb = Rc::clone(&callbacks.on_set_image_fit_mode);
                                move |_, _, cx| {
                                    if !was_blind_drag_consumed() {
                                        if image_actual_size && zoom_pct != 100 {
                                            set_actual_cb(true, cx);
                                        } else {
                                            toggle_cb(cx);
                                        }
                                    }
                                }
                            })
                            .child(actual_label),
                    )
                    .child(render_top_utility_chip(
                        "top-img-save-chip",
                        save_label,
                        img_saved,
                        ui_scale,
                        palette,
                        move |cx| save_cb(img_id, cx),
                    ))
                    .into_any_element(),
            )
        }
        ClipKind::Text | ClipKind::RichText => {
            let mut text_chips: Vec<AnyElement> = Vec::new();
            if summary.has_derived_text() {
                let restore_cb = Rc::clone(&callbacks.on_restore_original);
                let restore_id = summary.id;
                text_chips.push(
                    div()
                        .id("top-restore-original-chip")
                        .debug_selector(|| "top-restore-original-chip".to_owned())
                        .cursor_pointer()
                        .px(px(spx(ui_scale, 8.0)))
                        .py(px(spx(ui_scale, 3.0)))
                        .rounded(px(spx(ui_scale, 6.0)))
                        .bg(palette.accent_amber_soft)
                        .hover(|s| s.opacity(0.86))
                        .text_size(px(spx(ui_scale, 10.0)))
                        .line_height(px(spx(ui_scale, 14.0)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.accent_amber_ink)
                        .on_click(move |_, win, cx| {
                            if !was_blind_drag_consumed() {
                                restore_cb(restore_id, win, cx);
                            }
                        })
                        .child(crate::t!("editor.restore_original").to_string())
                        .into_any_element(),
                );
            }
            let ext_cb = Rc::clone(&callbacks.on_open_external_editor);
            let ext_id = summary.id;
            text_chips.push(render_top_utility_chip(
                "top-open-external-editor-chip",
                crate::t!("editor.open_external").to_string(),
                false,
                ui_scale,
                palette,
                move |_| ext_cb(ext_id),
            ));

            if matches!(summary.subtype, SmartSubtype::Json | SmartSubtype::Code) {
                if let Some(minified) = prep.json_minified.clone() {
                    let cb_min = Rc::clone(&callbacks.on_copy_snippet);
                    let min_copied = copied_badge == Some("top-json-minify-chip");
                    let min_label = if min_copied {
                        format!("{} ✓", crate::t!("preview.copied"))
                    } else if zh {
                        "压缩".to_owned()
                    } else {
                        "Minify".to_owned()
                    };
                    text_chips.push(render_top_utility_chip(
                        "top-json-minify-chip",
                        min_label,
                        min_copied,
                        ui_scale,
                        palette,
                        move |cx| {
                            cb_min(
                                SharedString::from("top-json-minify-chip"),
                                minified.clone(),
                                cx,
                            )
                        },
                    ));
                }
                let cb = Rc::clone(&callbacks.on_copy_snippet);
                let text = if item.full_text.len() > MAX_PREVIEW_TEXT_BYTES {
                    item.full_text.clone()
                } else {
                    prep.code_formatted.clone()
                };
                let show_copied = copied_badge == Some("top-code-copy-chip");
                let copy_label = if show_copied {
                    format!("{} ✓", crate::t!("preview.copied"))
                } else if summary.subtype == SmartSubtype::Json {
                    crate::t!("preview.copy_formatted").to_string()
                } else {
                    crate::t!("preview.copy").to_string()
                };
                text_chips.push(render_top_utility_chip(
                    "top-code-copy-chip",
                    copy_label,
                    show_copied,
                    ui_scale,
                    palette,
                    move |cx| cb(SharedString::from("top-code-copy-chip"), text.clone(), cx),
                ));
            }

            Some(
                div()
                    .flex()
                    .items_center()
                    .gap(px(spx(ui_scale, 4.0)))
                    .children(text_chips)
                    .into_any_element(),
            )
        }
        ClipKind::Files => {
            let paths: Vec<String> = prep.file_entries.iter().map(|(p, _)| p.clone()).collect();
            if paths.is_empty() {
                None
            } else {
                let cb = Rc::clone(&callbacks.on_copy_snippet);
                let joined = format_file_paths_for_copy(&paths);
                let show_copied = copied_badge == Some("top-files-copy-paths");
                let label = if show_copied {
                    format!("{} ✓", crate::t!("preview.copied"))
                } else {
                    crate::t!("preview.copy_paths").to_string()
                };
                Some(render_top_utility_chip(
                    "top-files-copy-paths",
                    label,
                    show_copied,
                    ui_scale,
                    palette,
                    move |cx| {
                        cb(
                            SharedString::from("top-files-copy-paths"),
                            joined.clone(),
                            cx,
                        )
                    },
                ))
            }
        }
    };

    let jump_timeline_chip: Option<AnyElement> = props.show_jump_to_timeline.then(|| {
        let jump_cb = Rc::clone(&callbacks.on_jump_to_timeline);
        let jump_id = summary.id;
        div()
            .id("top-jump-timeline-chip")
            .debug_selector(|| "top-jump-timeline-chip".to_owned())
            .cursor_pointer()
            .px(px(spx(ui_scale, 7.5)))
            .py(px(spx(ui_scale, 3.0)))
            .rounded(px(spx(ui_scale, 6.0)))
            .bg(palette.accent_blue_soft)
            .hover(|s| s.opacity(0.86))
            .flex()
            .items_center()
            .gap(px(spx(ui_scale, 3.5)))
            .text_size(px(spx(ui_scale, 10.0)))
            .line_height(px(spx(ui_scale, 14.0)))
            .font_weight(FontWeight::MEDIUM)
            .text_color(palette.accent_blue)
            .on_click(move |_, win, cx| {
                if !was_blind_drag_consumed() {
                    jump_cb(jump_id, win, cx);
                }
            })
            .child(app_icon(
                AppIcon::Clock,
                spx(ui_scale, 10.5),
                palette.accent_blue,
            ))
            .child(crate::t!("preview.jump_to_timeline").to_string())
            .into_any_element()
    });

    let right_chips: Option<AnyElement> = match (jump_timeline_chip, utility_chip) {
        (Some(jump_chip), Some(util_chip)) => Some(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 4.0)))
                .child(jump_chip)
                .child(util_chip)
                .into_any_element(),
        ),
        (Some(jump_chip), None) => Some(div().flex_shrink_0().child(jump_chip).into_any_element()),
        (None, Some(util_chip)) => Some(div().flex_shrink_0().child(util_chip).into_any_element()),
        (None, None) => None,
    };

    let top_row = div()
        .w_full()
        .h(px(spx(ui_scale, 20.0)))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spx(ui_scale, 8.0)))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 6.0)))
                .min_w_0()
                .flex_1()
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(spx(ui_scale, 8.0)))
                        .py(px(spx(ui_scale, 3.0)))
                        .rounded(px(spx(ui_scale, 6.0)))
                        .bg(pill_bg)
                        .text_size(px(spx(ui_scale, 10.0)))
                        .line_height(px(spx(ui_scale, 14.0)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pill_fg)
                        .child(type_pill_text),
                )
                .when(summary.has_derived_text(), |el| {
                    el.child(
                        div()
                            .id("meta-derived-badge")
                            .debug_selector(|| "meta-derived-badge".to_owned())
                            .flex_shrink_0()
                            .px(px(spx(ui_scale, 7.0)))
                            .py(px(spx(ui_scale, 3.0)))
                            .rounded(px(spx(ui_scale, 6.0)))
                            .bg(palette.accent_amber_soft)
                            .text_size(px(spx(ui_scale, 10.0)))
                            .line_height(px(spx(ui_scale, 14.0)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.accent_amber_ink)
                            .child(crate::t!("editor.derived_badge").to_string()),
                    )
                })
                .when_some(group_name, |el, gname| {
                    let cb = Rc::clone(&on_group);
                    el.child(
                        div()
                            .id("meta-group-tag")
                            .cursor_pointer()
                            .flex_shrink_0()
                            .px(px(spx(ui_scale, 8.0)))
                            .py(px(spx(ui_scale, 3.0)))
                            .rounded(px(spx(ui_scale, 6.0)))
                            .bg(palette.accent_blue_soft)
                            .hover(|s| s.opacity(0.88))
                            .text_size(px(spx(ui_scale, 10.0)))
                            .line_height(px(spx(ui_scale, 14.0)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.accent_blue)
                            .on_click(move |_, win, cx| cb(win, cx))
                            .child(gname.to_owned()),
                    )
                })
                .when(has_alias, |el| {
                    el.child(
                        div()
                            .text_size(px(spx(ui_scale, 11.0)))
                            .line_height(px(spx(ui_scale, 15.0)))
                            .font_weight(ui_weight_bold())
                            .text_color(palette.text_primary)
                            .truncate()
                            .child(alias_trimmed.to_owned()),
                    )
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(spx(ui_scale, 10.5)))
                        .line_height(px(spx(ui_scale, 14.0)))
                        .text_color(palette.text_muted)
                        .truncate()
                        .child(meta_summary),
                ),
        )
        .when_some(right_chips, |el, chips| el.child(chips));

    let is_masked_sensitive = props.mask_sensitive
        && !props.reveal_sensitive
        && prep.semantic.sensitive.is_some()
        && summary.subtype != SmartSubtype::Jwt;
    let Some(source_title) = (!is_masked_sensitive)
        .then_some(prep.source_window_title.as_deref())
        .flatten()
    else {
        return top_row.into_any_element();
    };

    let tooltip_label: SharedString = source_title.to_owned().into();
    let tooltip_palette = palette.clone();
    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(spx(ui_scale, 4.0)))
        .child(top_row)
        .child(
            div()
                .id("preview-source-window-title")
                .debug_selector(|| "preview-source-window-title".to_owned())
                .w_full()
                .h(px(spx(ui_scale, 16.0)))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 5.0)))
                .min_w_0()
                .tooltip_show_delay(COMPACT_TOOLTIP_SHOW_DELAY)
                .tooltip(move |_, cx| {
                    build_compact_tooltip(
                        tooltip_label.clone(),
                        None,
                        ui_scale,
                        tooltip_palette.clone(),
                        cx,
                    )
                })
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(spx(ui_scale, 5.0)))
                        .py(px(spx(ui_scale, 1.0)))
                        .rounded(px(spx(ui_scale, 4.0)))
                        .bg(palette.bg_control_secondary)
                        .text_size(px(spx(ui_scale, 9.0)))
                        .line_height(px(spx(ui_scale, 12.0)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text_muted)
                        .child(crate::t!("preview.source_window").to_string()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(spx(ui_scale, 10.0)))
                        .line_height(px(spx(ui_scale, 14.0)))
                        .text_color(palette.text_muted)
                        .truncate()
                        .child(source_title.to_owned()),
                ),
        )
        .into_any_element()
}

/// Renders the three-tier responsive bottom Action Dock (`h=30 r=8`).
pub(super) fn render_clean_action_bar(
    item: &ClipItem,
    props: &PreviewRenderProps<'_>,
    palette: &ThemePalette,
    callbacks: &PreviewCallbacks,
) -> AnyElement {
    let ui_scale = props.ui_scale;
    // Account for the preview island's horizontal padding (`14px * 2 = 28px`) so secondary
    // buttons collapse cleanly before the rightmost delete button can ever clip.
    let dock_inner_norm = (props.right_pane_width / ui_scale.max(0.5)) - 28.0;
    let ultra_tight = dock_inner_norm < 292.0;
    let tier = if dock_inner_norm < 372.0 {
        ActionDockTier::Compact
    } else if dock_inner_norm >= 500.0 {
        ActionDockTier::Wide
    } else {
        ActionDockTier::Standard
    };
    let zh = is_zh_locale();

    let id = item.summary.id;
    let is_pinned = item.summary.is_pinned;
    let has_alias_or_group = !item.summary.alias.trim().is_empty()
        || item.summary.group_id.is_some()
        || !item.summary.tags.is_empty();
    let is_image = item.summary.kind == ClipKind::Image;
    let is_files = item.summary.kind == ClipKind::Files;
    let is_editable_text = matches!(item.summary.kind, ClipKind::Text | ClipKind::RichText);
    let ocr_trimmed = item.summary.ocr_text.trim();
    let has_ocr = !ocr_trimmed.is_empty();

    let on_paste = Rc::clone(&callbacks.on_copy);
    let on_paste_plain = Rc::clone(&callbacks.on_copy);
    let on_copy_snippet = Rc::clone(&callbacks.on_copy_snippet);
    let on_run_ocr = Rc::clone(&callbacks.on_run_ocr);
    let on_pin = Rc::clone(&callbacks.on_toggle_pin);
    let on_pin_screen = Rc::clone(&callbacks.on_pin_to_screen);
    let on_alias = Rc::clone(&callbacks.on_edit_alias);
    let on_edit = Rc::clone(&callbacks.on_edit_content);
    let on_del = Rc::clone(&callbacks.on_delete);

    let paste_label = crate::t!("footer.key_paste").to_string();
    let mut left_group = div()
        .flex()
        .items_center()
        .gap(px(spx(ui_scale, 6.0)))
        .child(action_dock_primary_btn(
            "preview-act-paste",
            Some(AppIcon::Paste),
            &paste_label,
            ui_scale,
            ui_weight_bold(),
            palette,
            move |_, _, _| on_paste(id, false),
        ));

    if let Some(snippet) = props.selected_snippet.clone() {
        let selected_copied = props.copied_badge == Some("preview-copy-selected");
        let label = if selected_copied {
            format!("{} ✓", crate::t!("preview.copied"))
        } else {
            crate::t!("preview.copy_selected").to_string()
        };
        let cb = Rc::clone(&on_copy_snippet);
        if tier == ActionDockTier::Compact {
            left_group = left_group.child(action_dock_icon_btn(
                "preview-act-copy-selected",
                app_icon(AppIcon::Copy, spx(ui_scale, 14.0), palette.accent_blue),
                false,
                Some((palette.accent_blue_soft, palette.accent_blue)),
                ui_scale,
                palette,
                move |_, _, cx| {
                    cb(
                        SharedString::from("preview-copy-selected"),
                        snippet.clone(),
                        cx,
                    )
                },
            ));
        } else {
            left_group = left_group.child(action_dock_secondary_btn(
                "preview-act-copy-selected",
                Some(app_icon(
                    AppIcon::Copy,
                    spx(ui_scale, 13.0),
                    if selected_copied {
                        palette.accent_green_ink
                    } else {
                        palette.text_secondary
                    },
                )),
                &label,
                false,
                ui_scale,
                palette,
                move |_, _, cx| {
                    cb(
                        SharedString::from("preview-copy-selected"),
                        snippet.clone(),
                        cx,
                    )
                },
            ));
        }
    } else if is_image {
        if has_ocr {
            let ocr_copied = props.copied_badge == Some("dock-copy-ocr");
            let ocr_val = ocr_trimmed.to_owned();
            let cb = Rc::clone(&on_copy_snippet);
            let label = if ocr_copied {
                format!("{} ✓", crate::t!("preview.copied"))
            } else if zh {
                "复制 OCR".to_owned()
            } else {
                "Copy OCR".to_owned()
            };
            if tier == ActionDockTier::Compact {
                left_group = left_group.child(action_dock_icon_btn(
                    "preview-act-copy-ocr",
                    app_icon(AppIcon::Copy, spx(ui_scale, 14.0), palette.text_secondary),
                    false,
                    ocr_copied.then_some((palette.accent_green_soft, palette.accent_green_ink)),
                    ui_scale,
                    palette,
                    move |_, _, cx| cb(SharedString::from("dock-copy-ocr"), ocr_val.clone(), cx),
                ));
            } else {
                left_group = left_group.child(action_dock_secondary_btn(
                    "preview-act-copy-ocr",
                    Some(app_icon(
                        AppIcon::Copy,
                        spx(ui_scale, 13.0),
                        palette.text_secondary,
                    )),
                    &label,
                    false,
                    ui_scale,
                    palette,
                    move |_, _, cx| cb(SharedString::from("dock-copy-ocr"), ocr_val.clone(), cx),
                ));
            }
        } else if props.ocr_engine_available && !props.ocr_running {
            let run_label = crate::t!("preview.ocr_run").to_string();
            if tier == ActionDockTier::Compact {
                left_group = left_group.child(action_dock_icon_btn(
                    "preview-act-run-ocr",
                    kit_icon(
                        KitIcon::ScanText,
                        spx(ui_scale, 14.0),
                        palette.text_secondary,
                    ),
                    false,
                    None,
                    ui_scale,
                    palette,
                    move |_, _, _| on_run_ocr(id),
                ));
            } else {
                left_group = left_group.child(action_dock_secondary_btn(
                    "preview-act-run-ocr",
                    Some(kit_icon(
                        KitIcon::ScanText,
                        spx(ui_scale, 13.0),
                        palette.text_secondary,
                    )),
                    &run_label,
                    false,
                    ui_scale,
                    palette,
                    move |_, _, _| on_run_ocr(id),
                ));
            }
        }
    } else if !is_files && is_editable_text {
        let plain_label = crate::t!("footer.paste_plain").to_string();
        if tier == ActionDockTier::Compact {
            left_group = left_group.child(action_dock_icon_btn(
                "preview-act-paste-plain",
                app_icon(AppIcon::Text, spx(ui_scale, 14.0), palette.text_secondary),
                false,
                None,
                ui_scale,
                palette,
                move |_, _, _| on_paste_plain(id, true),
            ));
        } else {
            left_group = left_group.child(action_dock_secondary_btn(
                "preview-act-paste-plain",
                Some(app_icon(
                    AppIcon::Text,
                    spx(ui_scale, 13.0),
                    palette.text_secondary,
                )),
                &plain_label,
                false,
                ui_scale,
                palette,
                move |_, _, _| on_paste_plain(id, true),
            ));
        }
    }

    let mut right_group = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(spx(ui_scale, if ultra_tight { 4.0 } else { 5.0 })));

    if tier == ActionDockTier::Wide {
        if is_editable_text {
            let edit_label = crate::t!("preview.edit").to_string();
            right_group = right_group.child(action_dock_secondary_btn(
                "preview-act-edit",
                Some(app_icon(
                    AppIcon::Edit,
                    spx(ui_scale, 13.0),
                    palette.text_secondary,
                )),
                &edit_label,
                false,
                ui_scale,
                palette,
                move |_, win, cx| on_edit(win, cx),
            ));
        }
        let pin_screen_label = crate::t!("preview.pin_to_screen").to_string();
        right_group = right_group.child(action_dock_secondary_btn(
            "preview-act-pin-screen",
            Some(app_icon(
                AppIcon::PinScreen,
                spx(ui_scale, 13.0),
                palette.text_secondary,
            )),
            &pin_screen_label,
            false,
            ui_scale,
            palette,
            move |_, _, _| on_pin_screen(id),
        ));
        let fav_label = if is_pinned {
            crate::t!("footer.favorited_state").to_string()
        } else {
            crate::t!("footer.favorite").to_string()
        };
        right_group = right_group.child(action_dock_secondary_btn(
            "preview-act-favorite",
            Some(kit_icon(
                if is_pinned {
                    KitIcon::StarFill
                } else {
                    KitIcon::Star
                },
                spx(ui_scale, 13.0),
                if is_pinned {
                    palette.accent_amber
                } else {
                    palette.text_secondary
                },
            )),
            &fav_label,
            false,
            ui_scale,
            palette,
            move |_, _, _| on_pin(id),
        ));
        let del_label = crate::t!("preview.delete").to_string();
        right_group = right_group.child(action_dock_secondary_btn(
            "preview-act-del",
            Some(kit_icon(
                KitIcon::Trash,
                spx(ui_scale, 13.0),
                palette.accent_red,
            )),
            &del_label,
            true,
            ui_scale,
            palette,
            move |_, _, cx| on_del(id, cx),
        ));
    } else {
        if tier == ActionDockTier::Standard {
            right_group = right_group.child(action_dock_icon_btn(
                "preview-act-alias",
                kit_icon(
                    KitIcon::Folder,
                    spx(ui_scale, 13.5),
                    if has_alias_or_group {
                        palette.accent_blue
                    } else {
                        palette.text_secondary
                    },
                ),
                false,
                has_alias_or_group.then_some((palette.accent_blue_soft, palette.accent_blue)),
                ui_scale,
                palette,
                move |_, win, cx| on_alias(win, cx),
            ));
        }
        if is_editable_text && !ultra_tight {
            right_group = right_group.child(action_dock_icon_btn(
                "preview-act-edit",
                app_icon(AppIcon::Edit, spx(ui_scale, 14.0), palette.text_secondary),
                false,
                None,
                ui_scale,
                palette,
                move |_, win, cx| on_edit(win, cx),
            ));
        }
        if !ultra_tight {
            right_group = right_group.child(action_dock_icon_btn(
                "preview-act-pin-screen",
                app_icon(
                    AppIcon::PinScreen,
                    spx(ui_scale, 14.0),
                    palette.text_secondary,
                ),
                false,
                None,
                ui_scale,
                palette,
                move |_, _, _| on_pin_screen(id),
            ));
        }
        right_group = right_group
            .child(action_dock_icon_btn(
                "preview-act-favorite",
                kit_icon(
                    if is_pinned {
                        KitIcon::StarFill
                    } else {
                        KitIcon::Star
                    },
                    spx(ui_scale, 14.0),
                    if is_pinned {
                        palette.accent_amber
                    } else {
                        palette.text_secondary
                    },
                ),
                false,
                is_pinned.then_some((palette.accent_amber_soft, palette.accent_amber)),
                ui_scale,
                palette,
                move |_, _, _| on_pin(id),
            ))
            .child(action_dock_icon_btn(
                "preview-act-del",
                kit_icon(KitIcon::Trash, spx(ui_scale, 14.0), palette.accent_red),
                true,
                None,
                ui_scale,
                palette,
                move |_, _, cx| on_del(id, cx),
            ));
    }

    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spx(ui_scale, 6.0)))
        .child(left_group)
        .child(right_group)
        .into_any_element()
}
