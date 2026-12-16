//! Semantic smart preview cards for Unix timestamps, Base64 payloads, Cron schedules,
//! verification codes, supplementary insight strips, and masked sensitive credentials.

use std::rc::Rc;

use cbx_engine::format_unix_timestamp_with_offset;
use cbx_model::{ClipItem, CronDescription, SensitiveMatch, SmartSubtype};
use cbx_ui_primitives::{ThemePalette, bento_subcard, mono_font_family, spx};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, FontWeight, ObjectFit, SharedString, div, img, px};

use crate::image_registry::CachedGpuImage;
use crate::platform_bridge::ui_weight_bold;

use super::smart_cards::{
    is_zh_locale, smart_card_header, smart_card_primary_btn, smart_card_secondary_btn,
};
use super::{PreparedPreview, PreviewCallbacks, SnippetCopyAction};

/// Renders the Unix timestamp dual-timezone conversion card.
pub(super) fn render_timestamp_card(
    item: &ClipItem,
    prep: &PreparedPreview,
    copied_badge: Option<&str>,
    ui_scale: f32,
    palette: &ThemePalette,
    on_copy_snippet: &SnippetCopyAction,
) -> AnyElement {
    let zh = is_zh_locale();
    let info = prep.timestamp_formats.clone().unwrap_or_else(|| {
        let offset = crate::platform_bridge::global_platform_bundle()
            .system
            .local_utc_offset_seconds();
        format_unix_timestamp_with_offset(item.full_text.trim(), offset)
    });
    let rows = [
        (crate::t!("preview.local_time").to_string(), info.iso_local),
        ("ISO 8601 (UTC)".to_owned(), info.iso_utc),
        ("Unix (s)".to_owned(), info.seconds),
        ("Unix (ms)".to_owned(), info.millis),
    ];

    let card_title = if zh {
        "时间戳双时区解析卡"
    } else {
        "Unix Timestamp Card"
    };

    let mut list = div()
        .id("preview-ts-scroll")
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(spx(ui_scale, 6.0)));

    for (idx, (label, val)) in rows.into_iter().enumerate() {
        let cb = Rc::clone(on_copy_snippet);
        let val_copy = val.clone();
        let row_key = SharedString::from(format!("ts-row-{idx}"));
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
                } else {
                    palette.bg_control_secondary
                })
                .hover(|s| s.opacity(0.88))
                .px(px(spx(ui_scale, 10.0)))
                .py(px(spx(ui_scale, 7.0)))
                .on_click(move |_, _, cx| cb(row_key_click.clone(), val_copy.clone(), cx))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spx(ui_scale, 8.0)))
                .child(
                    div()
                        .text_size(px(spx(ui_scale, 10.0)))
                        .line_height(px(spx(ui_scale, 13.0)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text_muted)
                        .child(label),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spx(ui_scale, 8.0)))
                        .child(
                            div()
                                .font_family(mono_font_family())
                                .text_size(px(spx(ui_scale, 10.5)))
                                .line_height(px(spx(ui_scale, 14.5)))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.text_primary)
                                .child(val),
                        )
                        .child(
                            div()
                                .px(px(spx(ui_scale, 6.0)))
                                .py(px(spx(ui_scale, 1.5)))
                                .rounded(px(spx(ui_scale, 4.5)))
                                .bg(palette.bg_subcard)
                                .text_size(px(spx(ui_scale, 9.0)))
                                .line_height(px(spx(ui_scale, 12.0)))
                                .text_color(if show_copied {
                                    palette.accent_green_ink
                                } else {
                                    palette.text_secondary
                                })
                                .child(if show_copied {
                                    format!("{} ✓", crate::t!("preview.copied"))
                                } else {
                                    crate::t!("preview.copy").to_string()
                                }),
                        ),
                ),
        );
    }

    bento_subcard(12.0, 14.0, 9.0, 12.0, ui_scale, palette)
        .h_full()
        .overflow_hidden()
        .child(smart_card_header(
            card_title,
            "UNIX · UTC / LOCAL",
            palette.accent_amber_soft,
            palette.accent_amber_ink,
            ui_scale,
            palette,
        ))
        .child(list)
        .into_any_element()
}

/// Renders the Base64 offline decoder card (inline image raster preview or UTF-8 text well).
pub(super) fn render_base64_card(
    prep: &PreparedPreview,
    inline_image: Option<CachedGpuImage>,
    copied_badge: Option<&str>,
    ui_scale: f32,
    palette: &ThemePalette,
    on_copy_snippet: &SnippetCopyAction,
) -> AnyElement {
    let zh = is_zh_locale();
    let card_title = if zh {
        "Base64 离线解码卡"
    } else {
        "Base64 Decoder Card"
    };

    if let Some(decoded_img) = inline_image {
        return bento_subcard(12.0, 14.0, 9.0, 12.0, ui_scale, palette)
            .h_full()
            .overflow_hidden()
            .child(smart_card_header(
                card_title,
                &crate::t!("preview.inline_image"),
                palette.accent_purple_soft,
                palette.accent_purple,
                ui_scale,
                palette,
            ))
            .child(
                div()
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .rounded(px(spx(ui_scale, 9.0)))
                    .bg(palette.bg_control_secondary)
                    .p(px(spx(ui_scale, 10.0)))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        img(decoded_img.into_image_source())
                            .max_w_full()
                            .max_h(px(spx(ui_scale, 180.0)))
                            .object_fit(ObjectFit::Contain)
                            .rounded(px(spx(ui_scale, 6.0))),
                    ),
            )
            .into_any_element();
    }

    let decoded_copied = copied_badge == Some("base64-copy-decoded");
    let copy_cb = Rc::clone(on_copy_snippet);
    let full_decoded = prep.base64_decoded_full.clone();

    bento_subcard(12.0, 14.0, 9.0, 12.0, ui_scale, palette)
        .h_full()
        .overflow_hidden()
        .child(smart_card_header(
            card_title,
            "BASE64 · UTF-8",
            palette.accent_purple_soft,
            palette.accent_purple,
            ui_scale,
            palette,
        ))
        .child(
            div()
                .id("base64-decoded-scroll")
                .flex_1()
                .min_h_0()
                .w_full()
                .rounded(px(spx(ui_scale, 9.0)))
                .bg(palette.bg_control_secondary)
                .p(px(spx(ui_scale, 10.0)))
                .overflow_y_scroll()
                .font_family(mono_font_family())
                .text_size(px(spx(ui_scale, 10.5)))
                .line_height(px(spx(ui_scale, 15.0)))
                .text_color(palette.text_primary)
                .child(prep.base64_decoded_truncated.clone()),
        )
        .when_some(full_decoded, |el, decoded_str| {
            let btn_label = if decoded_copied {
                format!("{} ✓", crate::t!("preview.copied"))
            } else {
                crate::t!("preview.copy_decoded").to_string()
            };
            el.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(spx(ui_scale, 6.0)))
                    .child(smart_card_primary_btn(
                        "base64-copy-decoded",
                        btn_label,
                        decoded_copied,
                        ui_scale,
                        palette,
                        move |cx| {
                            copy_cb(
                                SharedString::from("base64-copy-decoded"),
                                decoded_str.clone(),
                                cx,
                            )
                        },
                    )),
            )
        })
        .into_any_element()
}

/// Renders the Cron schedule bilingual interpretation card.
pub(super) fn render_cron_card(
    cron: &CronDescription,
    copied_badge: Option<&str>,
    ui_scale: f32,
    palette: &ThemePalette,
    on_copy_snippet: &SnippetCopyAction,
) -> AnyElement {
    let zh = is_zh_locale();
    let card_title = if zh {
        "Cron 定时表达式解析卡"
    } else {
        "Cron Schedule Card"
    };
    let (primary_desc, secondary_desc) = if zh {
        (&cron.zh_cn, &cron.en_us)
    } else {
        (&cron.en_us, &cron.zh_cn)
    };

    let expr_copied = copied_badge == Some("cron-copy-expr");
    let desc_copied = copied_badge == Some("cron-copy-desc");
    let expr_val = cron.expression.clone();
    let desc_val = primary_desc.clone();
    let cb_expr = Rc::clone(on_copy_snippet);
    let cb_desc = Rc::clone(on_copy_snippet);

    let copy_expr_label = if expr_copied {
        format!("{} ✓", crate::t!("preview.copied"))
    } else if zh {
        "复制表达式".to_owned()
    } else {
        "Copy Cron".to_owned()
    };
    let copy_desc_label = if desc_copied {
        format!("{} ✓", crate::t!("preview.copied"))
    } else if zh {
        "复制语义解读".to_owned()
    } else {
        "Copy Summary".to_owned()
    };

    bento_subcard(12.0, 14.0, 9.0, 12.0, ui_scale, palette)
        .id("smart-card-cron-scroll")
        .h_full()
        .overflow_y_scroll()
        .child(smart_card_header(
            card_title,
            &crate::t!("preview.semantic_cron"),
            palette.accent_blue_soft,
            palette.accent_blue,
            ui_scale,
            palette,
        ))
        .child(
            div()
                .w_full()
                .rounded(px(spx(ui_scale, 9.0)))
                .bg(palette.bg_control_secondary)
                .py(px(spx(ui_scale, 10.0)))
                .px(px(spx(ui_scale, 12.0)))
                .font_family(mono_font_family())
                .text_size(px(spx(ui_scale, 15.0)))
                .line_height(px(spx(ui_scale, 20.0)))
                .font_weight(FontWeight::BOLD)
                .text_color(palette.accent_blue)
                .child(cron.expression.clone()),
        )
        .child(
            div()
                .w_full()
                .rounded(px(spx(ui_scale, 9.0)))
                .bg(palette.bg_surface)
                .py(px(spx(ui_scale, 9.0)))
                .px(px(spx(ui_scale, 11.0)))
                .flex()
                .flex_col()
                .gap(px(spx(ui_scale, 4.0)))
                .child(
                    div()
                        .text_size(px(spx(ui_scale, 11.5)))
                        .line_height(px(spx(ui_scale, 16.0)))
                        .font_weight(ui_weight_bold())
                        .text_color(palette.text_primary)
                        .child(primary_desc.clone()),
                )
                .child(
                    div()
                        .text_size(px(spx(ui_scale, 10.0)))
                        .line_height(px(spx(ui_scale, 14.0)))
                        .text_color(palette.text_muted)
                        .child(secondary_desc.clone()),
                ),
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 6.0)))
                .child(smart_card_primary_btn(
                    "cron-copy-expr",
                    copy_expr_label,
                    expr_copied,
                    ui_scale,
                    palette,
                    move |cx| cb_expr(SharedString::from("cron-copy-expr"), expr_val.clone(), cx),
                ))
                .child(smart_card_secondary_btn(
                    "cron-copy-desc",
                    copy_desc_label,
                    desc_copied,
                    ui_scale,
                    palette,
                    move |cx| cb_desc(SharedString::from("cron-copy-desc"), desc_val.clone(), cx),
                )),
        )
        .into_any_element()
}

/// Renders the verification code quick-copy card.
pub(super) fn render_otp_card(
    otp: &str,
    source_text: &str,
    copied_badge: Option<&str>,
    ui_scale: f32,
    palette: &ThemePalette,
    on_copy_snippet: &SnippetCopyAction,
) -> AnyElement {
    let zh = is_zh_locale();
    let card_title = if zh {
        "验证码智能提取卡"
    } else {
        "Verification Code Card"
    };
    let otp_copied = copied_badge == Some("otp-card-copy");
    let otp_val = otp.to_owned();
    let cb = Rc::clone(on_copy_snippet);
    let btn_label = if otp_copied {
        format!("{} ✓", crate::t!("preview.copied"))
    } else {
        crate::t!("preview.semantic_copy_otp").to_string()
    };

    bento_subcard(12.0, 14.0, 9.0, 12.0, ui_scale, palette)
        .id("smart-card-otp-scroll")
        .h_full()
        .overflow_y_scroll()
        .child(smart_card_header(
            card_title,
            &crate::t!("preview.semantic_otp_badge"),
            palette.accent_amber_soft,
            palette.accent_amber_ink,
            ui_scale,
            palette,
        ))
        .child(
            div()
                .w_full()
                .rounded(px(spx(ui_scale, 10.0)))
                .bg(palette.bg_control_secondary)
                .py(px(spx(ui_scale, 12.0)))
                .px(px(spx(ui_scale, 14.0)))
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .font_family(mono_font_family())
                        .text_size(px(spx(ui_scale, 20.0)))
                        .line_height(px(spx(ui_scale, 25.0)))
                        .font_weight(FontWeight::BOLD)
                        .text_color(palette.accent_blue)
                        .child(otp.to_owned()),
                )
                .child(smart_card_primary_btn(
                    "otp-card-copy",
                    btn_label,
                    otp_copied,
                    ui_scale,
                    palette,
                    move |cx| cb(SharedString::from("otp-card-copy"), otp_val.clone(), cx),
                )),
        )
        .child(
            div()
                .w_full()
                .rounded(px(spx(ui_scale, 8.0)))
                .bg(palette.bg_surface)
                .py(px(spx(ui_scale, 8.0)))
                .px(px(spx(ui_scale, 10.0)))
                .text_size(px(spx(ui_scale, 10.5)))
                .line_height(px(spx(ui_scale, 15.5)))
                .text_color(palette.text_secondary)
                .child(source_text.to_owned()),
        )
        .into_any_element()
}

/// Renders a compact semantic insight strip above plain or code bodies when an item embeds
/// supplementary Cron, tracking URL, OTP, or sensitive-credential hints without using a dedicated card.
#[expect(
    clippy::too_many_arguments,
    reason = "strip filters redundant pills against active subtype and binds copy/reveal callbacks"
)]
pub(super) fn render_semantic_insights_strip(
    subtype: SmartSubtype,
    is_dedicated_cron_card: bool,
    is_dedicated_otp_card: bool,
    prep: &PreparedPreview,
    copied_badge: Option<&str>,
    mask_sensitive: bool,
    reveal_sensitive: bool,
    ui_scale: f32,
    palette: &ThemePalette,
    callbacks: &PreviewCallbacks,
) -> Option<AnyElement> {
    let semantic = &prep.semantic;
    let show_cron = !is_dedicated_cron_card && semantic.cron.is_some();
    let show_tracking_url = subtype != SmartSubtype::Url
        && semantic.cleaned_url.is_some()
        && !semantic.stripped_tracking_params.is_empty();
    let show_otp = !is_dedicated_otp_card && semantic.otp_code.is_some();
    let show_sensitive = subtype != SmartSubtype::Jwt && semantic.sensitive.is_some();
    if !show_cron && !show_tracking_url && !show_otp && !show_sensitive {
        return None;
    }

    let is_zh = is_zh_locale();
    let mut strip = div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(spx(ui_scale, 6.0)));

    if show_cron && let Some(cron) = semantic.cron.as_ref() {
        let desc = if is_zh { &cron.zh_cn } else { &cron.en_us };
        strip = strip.child(
            div()
                .w_full()
                .rounded(px(spx(ui_scale, 8.0)))
                .bg(palette.bg_subcard)
                .px(px(spx(ui_scale, 9.0)))
                .py(px(spx(ui_scale, 6.0)))
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 7.0)))
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(spx(ui_scale, 6.0)))
                        .py(px(spx(ui_scale, 1.5)))
                        .rounded(px(spx(ui_scale, 4.0)))
                        .bg(palette.accent_blue_soft)
                        .text_size(px(spx(ui_scale, 9.0)))
                        .line_height(px(spx(ui_scale, 12.0)))
                        .font_weight(FontWeight::BOLD)
                        .text_color(palette.accent_blue)
                        .child(crate::t!("preview.semantic_cron").to_string()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(spx(ui_scale, 10.5)))
                        .line_height(px(spx(ui_scale, 14.0)))
                        .text_color(palette.text_primary)
                        .truncate()
                        .child(desc.clone()),
                ),
        );
    }

    if show_tracking_url
        && let Some(clean_url) = semantic
            .cleaned_url
            .as_ref()
            .filter(|_| !semantic.stripped_tracking_params.is_empty())
    {
        let clean_copied = copied_badge == Some("semantic-copy-clean-url");
        let on_copy = Rc::clone(&callbacks.on_copy_snippet);
        let url_val = clean_url.clone();
        let count = semantic.stripped_tracking_params.len();
        strip = strip.child(
            div()
                .w_full()
                .rounded(px(spx(ui_scale, 8.0)))
                .bg(palette.bg_subcard)
                .px(px(spx(ui_scale, 9.0)))
                .py(px(spx(ui_scale, 6.0)))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spx(ui_scale, 8.0)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(spx(ui_scale, 10.0)))
                        .line_height(px(spx(ui_scale, 13.5)))
                        .text_color(palette.accent_green_ink)
                        .truncate()
                        .child(
                            crate::t!("preview.semantic_tracking_stripped", count = count)
                                .to_string(),
                        ),
                )
                .child(
                    div()
                        .id("semantic-copy-clean-url")
                        .cursor_pointer()
                        .flex_shrink_0()
                        .px(px(spx(ui_scale, 8.0)))
                        .py(px(spx(ui_scale, 2.5)))
                        .rounded(px(spx(ui_scale, 5.0)))
                        .bg(if clean_copied {
                            palette.accent_green_soft
                        } else {
                            palette.accent_blue_soft
                        })
                        .text_size(px(spx(ui_scale, 9.5)))
                        .line_height(px(spx(ui_scale, 13.0)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if clean_copied {
                            palette.accent_green_ink
                        } else {
                            palette.accent_blue
                        })
                        .on_click(move |_, _, cx| {
                            on_copy(
                                SharedString::from("semantic-copy-clean-url"),
                                url_val.clone(),
                                cx,
                            );
                        })
                        .child(if clean_copied {
                            format!("{} ✓", crate::t!("preview.copied"))
                        } else {
                            crate::t!("preview.semantic_clean_url").to_string()
                        }),
                ),
        );
    }

    if show_otp && let Some(otp) = semantic.otp_code.as_ref() {
        let otp_copied = copied_badge == Some("semantic-copy-otp");
        let on_copy = Rc::clone(&callbacks.on_copy_snippet);
        let otp_val = otp.clone();
        strip = strip.child(
            div()
                .w_full()
                .rounded(px(spx(ui_scale, 8.0)))
                .bg(palette.bg_subcard)
                .px(px(spx(ui_scale, 9.0)))
                .py(px(spx(ui_scale, 6.0)))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spx(ui_scale, 8.0)))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spx(ui_scale, 7.0)))
                        .child(
                            div()
                                .px(px(spx(ui_scale, 6.0)))
                                .py(px(spx(ui_scale, 1.5)))
                                .rounded(px(spx(ui_scale, 4.0)))
                                .bg(palette.accent_amber_soft)
                                .text_size(px(spx(ui_scale, 9.0)))
                                .line_height(px(spx(ui_scale, 12.0)))
                                .font_weight(FontWeight::BOLD)
                                .text_color(palette.accent_amber_ink)
                                .child(crate::t!("preview.semantic_otp_badge").to_string()),
                        )
                        .child(
                            div()
                                .font_family(mono_font_family())
                                .text_size(px(spx(ui_scale, 12.0)))
                                .line_height(px(spx(ui_scale, 15.0)))
                                .font_weight(FontWeight::BOLD)
                                .text_color(palette.text_primary)
                                .child(otp.clone()),
                        ),
                )
                .child(
                    div()
                        .id("semantic-copy-otp")
                        .cursor_pointer()
                        .flex_shrink_0()
                        .px(px(spx(ui_scale, 8.0)))
                        .py(px(spx(ui_scale, 2.5)))
                        .rounded(px(spx(ui_scale, 5.0)))
                        .bg(if otp_copied {
                            palette.accent_green_soft
                        } else {
                            palette.bg_control_secondary
                        })
                        .text_size(px(spx(ui_scale, 9.5)))
                        .line_height(px(spx(ui_scale, 13.0)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if otp_copied {
                            palette.accent_green_ink
                        } else {
                            palette.text_secondary
                        })
                        .on_click(move |_, _, cx| {
                            on_copy(SharedString::from("semantic-copy-otp"), otp_val.clone(), cx);
                        })
                        .child(if otp_copied {
                            format!("{} ✓", crate::t!("preview.copied"))
                        } else {
                            crate::t!("preview.semantic_copy_otp").to_string()
                        }),
                ),
        );
    }

    if show_sensitive && let Some(sensitive) = semantic.sensitive.as_ref() {
        let on_toggle = Rc::clone(&callbacks.on_toggle_reveal_sensitive);
        strip = strip.child(
            div()
                .w_full()
                .rounded(px(spx(ui_scale, 8.0)))
                .bg(palette.bg_subcard)
                .px(px(spx(ui_scale, 9.0)))
                .py(px(spx(ui_scale, 6.0)))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spx(ui_scale, 8.0)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(spx(ui_scale, 6.0)))
                        .child(
                            div()
                                .flex_shrink_0()
                                .px(px(spx(ui_scale, 6.0)))
                                .py(px(spx(ui_scale, 1.5)))
                                .rounded(px(spx(ui_scale, 4.0)))
                                .bg(palette.accent_red_soft)
                                .text_size(px(spx(ui_scale, 9.0)))
                                .line_height(px(spx(ui_scale, 12.0)))
                                .font_weight(FontWeight::BOLD)
                                .text_color(palette.accent_red)
                                .child(crate::t!("preview.semantic_sensitive_badge").to_string()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(spx(ui_scale, 10.0)))
                                .line_height(px(spx(ui_scale, 13.5)))
                                .text_color(palette.text_secondary)
                                .truncate()
                                .child(sensitive.label.clone()),
                        ),
                )
                .when(mask_sensitive, |row| {
                    row.child(
                        div()
                            .id("semantic-toggle-reveal")
                            .cursor_pointer()
                            .flex_shrink_0()
                            .px(px(spx(ui_scale, 8.0)))
                            .py(px(spx(ui_scale, 2.5)))
                            .rounded(px(spx(ui_scale, 5.0)))
                            .bg(palette.bg_control_secondary)
                            .text_size(px(spx(ui_scale, 9.5)))
                            .line_height(px(spx(ui_scale, 13.0)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text_secondary)
                            .on_click(move |_, _, cx| on_toggle(cx))
                            .child(if reveal_sensitive {
                                crate::t!("preview.semantic_hide").to_string()
                            } else {
                                crate::t!("preview.semantic_reveal").to_string()
                            }),
                    )
                }),
        );
    }

    Some(strip.into_any_element())
}

/// Renders the masked sensitive credential shield body with one-click reveal toggle.
pub(super) fn render_masked_sensitive_body(
    sensitive: &SensitiveMatch,
    ui_scale: f32,
    palette: &ThemePalette,
    callbacks: &PreviewCallbacks,
) -> AnyElement {
    let on_toggle = Rc::clone(&callbacks.on_toggle_reveal_sensitive);
    let is_multiline = sensitive.masked_preview.contains('\n');
    let preview_box = if is_multiline {
        div()
            .id("masked-body-multiline-scroll")
            .w_full()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(spx(ui_scale, 12.0)))
            .py(px(spx(ui_scale, 9.0)))
            .rounded(px(spx(ui_scale, 8.0)))
            .bg(palette.bg_control_secondary)
            .font_family(mono_font_family())
            .text_size(px(spx(ui_scale, 11.0)))
            .line_height(px(spx(ui_scale, 16.0)))
            .text_color(palette.text_primary)
            .child(sensitive.masked_preview.clone())
            .into_any_element()
    } else {
        div()
            .w_full()
            .px(px(spx(ui_scale, 12.0)))
            .py(px(spx(ui_scale, 9.0)))
            .rounded(px(spx(ui_scale, 8.0)))
            .bg(palette.bg_control_secondary)
            .font_family(mono_font_family())
            .text_size(px(spx(ui_scale, 12.0)))
            .line_height(px(spx(ui_scale, 16.0)))
            .text_color(palette.text_primary)
            .text_center()
            .truncate()
            .child(sensitive.masked_preview.clone())
            .into_any_element()
    };

    div()
        .size_full()
        .rounded(px(spx(ui_scale, 10.0)))
        .bg(palette.bg_subcard)
        .p(px(spx(ui_scale, 14.0)))
        .flex()
        .flex_col()
        .items_center()
        .when(!is_multiline, |el| el.justify_center())
        .gap(px(spx(ui_scale, 10.0)))
        .child(preview_box)
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(spx(ui_scale, 10.5)))
                .line_height(px(spx(ui_scale, 14.0)))
                .text_color(palette.text_muted)
                .text_center()
                .child(crate::t!("preview.semantic_masked_hint").to_string()),
        )
        .child(smart_card_secondary_btn(
            "masked-body-reveal-btn",
            crate::t!("preview.semantic_reveal").to_string(),
            false,
            ui_scale,
            palette,
            move |cx| on_toggle(cx),
        ))
        .into_any_element()
}
