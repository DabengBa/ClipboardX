//! Structured smart preview cards for color WCAG contrast inspection, URL component &
//! tracking-parameter sanitization, and offline JWT claims decoding, plus shared card controls.

use std::rc::Rc;

use cbx_engine::{compute_color_formats, parse_url_parts};
use cbx_model::{ClipItem, ClipItemId};
use cbx_ui_primitives::{
    ThemePalette, bento_subcard, contrasting_fg_for_hex, inter_font_family, mono_font_family,
    parse_hex_str_hsla, spx, was_blind_drag_consumed,
};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, FontWeight, Hsla, SharedString, StyledText, div, hsla, px};

use crate::platform_bridge::ui_weight_bold;

use super::text_code::tokens_to_highlights;
use super::{PreparedPreview, PreviewCallbacks, SnippetCopyAction, StringAction};

pub(super) fn is_zh_locale() -> bool {
    crate::i18n::current_locale()
        .to_ascii_lowercase()
        .starts_with("zh")
}

pub(super) fn smart_card_header(
    title: &str,
    badge_text: &str,
    badge_bg: Hsla,
    badge_fg: Hsla,
    ui_scale: f32,
    palette: &ThemePalette,
) -> AnyElement {
    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spx(ui_scale, 8.0)))
        .child(
            div()
                .text_size(px(spx(ui_scale, 12.0)))
                .line_height(px(spx(ui_scale, 16.0)))
                .font_weight(ui_weight_bold())
                .text_color(palette.text_primary)
                .truncate()
                .child(title.to_owned()),
        )
        .child(
            div()
                .flex_shrink_0()
                .px(px(spx(ui_scale, 7.0)))
                .py(px(spx(ui_scale, 2.0)))
                .rounded(px(spx(ui_scale, 5.0)))
                .bg(badge_bg)
                .text_size(px(spx(ui_scale, 9.0)))
                .line_height(px(spx(ui_scale, 12.0)))
                .font_weight(FontWeight::MEDIUM)
                .text_color(badge_fg)
                .child(badge_text.to_owned()),
        )
        .into_any_element()
}

pub(super) fn smart_card_primary_btn(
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
        .h(px(spx(ui_scale, 26.0)))
        .px(px(spx(ui_scale, 10.0)))
        .rounded(px(spx(ui_scale, 8.0)))
        .bg(if active_copied {
            palette.accent_green
        } else {
            palette.accent_blue
        })
        .hover(|s| s.opacity(0.92))
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .text_size(px(spx(ui_scale, 10.0)))
        .line_height(px(spx(ui_scale, 14.0)))
        .font_weight(ui_weight_bold())
        .text_color(palette.accent_on_primary)
        .on_click(move |_, _, cx| {
            if !was_blind_drag_consumed() {
                on_click(cx);
            }
        })
        .child(label)
        .into_any_element()
}

pub(super) fn smart_card_secondary_btn(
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
        .h(px(spx(ui_scale, 26.0)))
        .px(px(spx(ui_scale, 9.0)))
        .rounded(px(spx(ui_scale, 8.0)))
        .bg(if active_copied {
            palette.accent_green_soft
        } else {
            palette.bg_control_secondary
        })
        .hover(|s| s.opacity(0.86))
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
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

/// Renders the WCAG color swatch card with contrast ratio badge, three-column `RGB/HSL/OKLCH` grid,
/// and quick copy / screen-pin actions.
pub(super) fn render_color_main(
    item_id: ClipItemId,
    prep: &PreparedPreview,
    copied_badge: Option<&str>,
    ui_scale: f32,
    palette: &ThemePalette,
    callbacks: &PreviewCallbacks,
) -> AnyElement {
    let zh = is_zh_locale();
    let hex_str = &prep.color_hex;
    let swatch_bg = parse_hex_str_hsla(hex_str).unwrap_or(palette.accent_blue);
    let swatch_fg = contrasting_fg_for_hex(hex_str);
    let info = prep
        .color_formats
        .clone()
        .unwrap_or_else(|| compute_color_formats(hex_str));

    let use_white_ink = info.vs_white >= info.vs_black;
    let best_ratio = info.vs_white.max(info.vs_black);
    let grade = if best_ratio >= 7.0 {
        "AAA"
    } else if best_ratio >= 4.5 {
        "AA+"
    } else {
        "AA"
    };
    let wcag_pill_text = if zh {
        let fg_word = if use_white_ink { "白字" } else { "黑字" };
        format!("{fg_word} {best_ratio:.2}:1 {grade}")
    } else {
        let fg_word = if use_white_ink { "White" } else { "Black" };
        format!("{fg_word} {best_ratio:.2}:1 {grade}")
    };
    let wcag_pill_bg = if use_white_ink {
        hsla(0.0, 0.0, 1.0, 0.18)
    } else {
        hsla(0.0, 0.0, 0.0, 0.12)
    };

    let grid_cells = [
        (
            "RGB",
            format!("{}, {}, {}", info.r, info.g, info.b),
            info.rgb.clone(),
        ),
        (
            "HSL",
            info.hsl
                .trim_start_matches("hsl(")
                .trim_end_matches(')')
                .to_owned(),
            info.hsl.clone(),
        ),
        (
            "OKLCH",
            info.oklch
                .trim_start_matches("oklch(")
                .trim_end_matches(')')
                .to_owned(),
            info.oklch.clone(),
        ),
    ];

    let mut three_col_grid = div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(spx(ui_scale, 6.0)));

    for (idx, (tag, short_val, copy_val)) in grid_cells.into_iter().enumerate() {
        let cb = Rc::clone(&callbacks.on_copy_snippet);
        let cell_key = SharedString::from(format!("color-grid-{idx}"));
        let cell_key_click = cell_key.clone();
        let is_copied = copied_badge == Some(cell_key.as_ref());
        three_col_grid = three_col_grid.child(
            div()
                .id(cell_key)
                .cursor_pointer()
                .flex_1()
                .min_w_0()
                .h(px(spx(ui_scale, 38.0)))
                .rounded(px(spx(ui_scale, 8.0)))
                .bg(if is_copied {
                    palette.accent_green_soft
                } else {
                    palette.bg_control_secondary
                })
                .hover(|s| s.opacity(0.88))
                .py(px(spx(ui_scale, 6.0)))
                .px(px(spx(ui_scale, 8.0)))
                .flex()
                .flex_col()
                .justify_center()
                .gap(px(spx(ui_scale, 2.0)))
                .on_click(move |_, _, cx| {
                    if !was_blind_drag_consumed() {
                        cb(cell_key_click.clone(), copy_val.clone(), cx);
                    }
                })
                .child(
                    div()
                        .font_family(inter_font_family())
                        .text_size(px(spx(ui_scale, 8.5)))
                        .line_height(px(spx(ui_scale, 11.0)))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(if is_copied {
                            palette.accent_green_ink
                        } else {
                            palette.text_placeholder
                        })
                        .child(if is_copied {
                            format!("{tag} ✓")
                        } else {
                            tag.to_owned()
                        }),
                )
                .child(
                    div()
                        .font_family(mono_font_family())
                        .text_size(px(spx(ui_scale, 9.5)))
                        .line_height(px(spx(ui_scale, 13.0)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text_primary)
                        .truncate()
                        .child(short_val),
                ),
        );
    }

    let hex_copied = copied_badge == Some("color-btn-hex");
    let rgb_copied = copied_badge == Some("color-btn-rgb");
    let hex_val = info.hex.clone();
    let rgb_val = info.rgb.clone();
    let cb_hex = Rc::clone(&callbacks.on_copy_snippet);
    let cb_rgb = Rc::clone(&callbacks.on_copy_snippet);
    let cb_pin = Rc::clone(&callbacks.on_pin_to_screen);

    let title_str = if zh {
        "色值智能解析卡"
    } else {
        "Color & WCAG Card"
    };
    let copy_hex_label = if hex_copied {
        format!("{} ✓", crate::t!("preview.copied"))
    } else if zh {
        "复制 HEX".to_owned()
    } else {
        "Copy HEX".to_owned()
    };
    let copy_rgb_label = if rgb_copied {
        format!("{} ✓", crate::t!("preview.copied"))
    } else if zh {
        "复制 RGB".to_owned()
    } else {
        "Copy RGB".to_owned()
    };
    let pin_swatch_label = if zh {
        "贴色卡".to_owned()
    } else {
        "Pin Swatch".to_owned()
    };

    bento_subcard(12.0, 14.0, 9.0, 12.0, ui_scale, palette)
        .id("smart-card-color-scroll")
        .h_full()
        .overflow_y_scroll()
        .child(smart_card_header(
            title_str,
            "COLOR · WCAG",
            palette.accent_amber_soft,
            palette.accent_amber_ink,
            ui_scale,
            palette,
        ))
        .child(
            div()
                .w_full()
                .h(px(spx(ui_scale, 42.0)))
                .flex_shrink_0()
                .rounded(px(spx(ui_scale, 10.0)))
                .bg(swatch_bg)
                .px(px(spx(ui_scale, 12.0)))
                .py(px(spx(ui_scale, 10.0)))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spx(ui_scale, 8.0)))
                .child(
                    div()
                        .font_family(mono_font_family())
                        .text_size(px(spx(ui_scale, 17.0)))
                        .line_height(px(spx(ui_scale, 22.0)))
                        .font_weight(FontWeight::BOLD)
                        .text_color(swatch_fg)
                        .child(info.hex),
                )
                .child(
                    div()
                        .px(px(spx(ui_scale, 7.0)))
                        .py(px(spx(ui_scale, 2.5)))
                        .rounded(px(spx(ui_scale, 5.0)))
                        .bg(wcag_pill_bg)
                        .text_size(px(spx(ui_scale, 9.0)))
                        .line_height(px(spx(ui_scale, 12.0)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(swatch_fg)
                        .child(wcag_pill_text),
                ),
        )
        .child(three_col_grid)
        .child(
            div()
                .w_full()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 6.0)))
                .child(smart_card_primary_btn(
                    "color-btn-hex",
                    copy_hex_label,
                    hex_copied,
                    ui_scale,
                    palette,
                    move |cx| cb_hex(SharedString::from("color-btn-hex"), hex_val.clone(), cx),
                ))
                .child(smart_card_secondary_btn(
                    "color-btn-rgb",
                    copy_rgb_label,
                    rgb_copied,
                    ui_scale,
                    palette,
                    move |cx| cb_rgb(SharedString::from("color-btn-rgb"), rgb_val.clone(), cx),
                ))
                .child(smart_card_secondary_btn(
                    "color-btn-pin-swatch",
                    pin_swatch_label,
                    false,
                    ui_scale,
                    palette,
                    move |_| cb_pin(item_id),
                )),
        )
        .into_any_element()
}

/// Returns the concise single-line header label for the URL inspector card.
fn url_card_header_title(host: &str, clean_url: &str) -> String {
    if host.is_empty() {
        clean_url.to_owned()
    } else {
        host.to_owned()
    }
}

/// Computes the bounded scroll height for the wrapped URL body so long links stay readable
/// without pushing the query parameter list or action buttons off-screen.
fn url_card_scroll_max_height(has_params: bool, ui_scale: f32) -> f32 {
    let base = if has_params { 108.0 } else { 232.0 };
    spx(ui_scale, base)
}

/// Bounds extremely large URL strings at a safe UTF-8 boundary for preview layout while keeping
/// full copy and open targets untouched.
fn format_url_preview_display(clean_url: &str) -> String {
    super::truncate_preview_block(clean_url, 80, 8_000)
}

/// Renders the URL component breakdown and tracking-parameter sanitizer card.
pub(super) fn render_url_card(
    item: &ClipItem,
    prep: &PreparedPreview,
    copied_badge: Option<&str>,
    ui_scale: f32,
    palette: &ThemePalette,
    on_copy_snippet: &SnippetCopyAction,
    on_open_url: &StringAction,
) -> AnyElement {
    let zh = is_zh_locale();
    let raw_url = item.full_text.trim().to_owned();
    let parsed = prep
        .url_parts
        .clone()
        .unwrap_or_else(|| parse_url_parts(&raw_url));
    let clean_url = if prep.url_clean.is_empty() {
        raw_url.clone()
    } else {
        prep.url_clean.clone()
    };
    let is_https = parsed.scheme.eq_ignore_ascii_case("https");
    let stripped_count = prep.semantic.stripped_tracking_params.len();
    let has_params = !parsed.params.is_empty();
    let header_title = url_card_header_title(&parsed.host, &clean_url);
    let display_url = format_url_preview_display(&clean_url);
    let url_scroll_max_h = url_card_scroll_max_height(has_params, ui_scale);
    let markdown_link = format!(
        "[{}]({})",
        if parsed.host.is_empty() {
            "link"
        } else {
            parsed.host.as_str()
        },
        clean_url
    );

    let mut query_list = div().w_full().flex().flex_col().gap(px(spx(ui_scale, 4.0)));
    for (idx, (k, v)) in parsed.params.iter().enumerate() {
        let cb = Rc::clone(on_copy_snippet);
        let v_copy = v.clone();
        let row_key = SharedString::from(format!("url-param-{idx}"));
        let row_key_click = row_key.clone();
        let show_copied = copied_badge == Some(row_key.as_ref());
        let is_tracking = cbx_engine::is_tracking_query_key(k);
        query_list = query_list.child(
            div()
                .id(row_key)
                .cursor_pointer()
                .w_full()
                .flex_shrink_0()
                .rounded(px(spx(ui_scale, 7.0)))
                .bg(if show_copied {
                    palette.accent_green_soft
                } else {
                    palette.bg_control_secondary
                })
                .hover(|s| s.opacity(0.88))
                .px(px(spx(ui_scale, 9.0)))
                .py(px(spx(ui_scale, 5.0)))
                .on_click(move |_, _, cx| cb(row_key_click.clone(), v_copy.clone(), cx))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spx(ui_scale, 8.0)))
                .child(
                    div()
                        .font_family(mono_font_family())
                        .text_size(px(spx(ui_scale, 9.5)))
                        .line_height(px(spx(ui_scale, 13.0)))
                        .font_weight(FontWeight::BOLD)
                        .text_color(if is_tracking {
                            palette.accent_amber_ink
                        } else {
                            palette.accent_blue
                        })
                        .child(k.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(mono_font_family())
                        .text_size(px(spx(ui_scale, 9.5)))
                        .line_height(px(spx(ui_scale, 13.0)))
                        .text_color(if show_copied {
                            palette.accent_green_ink
                        } else if is_tracking {
                            palette.text_muted
                        } else {
                            palette.text_primary
                        })
                        .truncate()
                        .text_right()
                        .child(if show_copied {
                            format!("{} ✓", crate::t!("preview.copied"))
                        } else if is_tracking {
                            if zh {
                                format!("{v} · 追踪参数")
                            } else {
                                format!("{v} · tracking")
                            }
                        } else {
                            v.clone()
                        }),
                ),
        );
    }

    let clean_copied = copied_badge == Some("url-btn-clean");
    let md_copied = copied_badge == Some("url-btn-md");
    let open_target = clean_url.clone();
    let clean_for_btn = clean_url.clone();
    let cb_open = Rc::clone(on_open_url);
    let cb_clean = Rc::clone(on_copy_snippet);
    let cb_md = Rc::clone(on_copy_snippet);

    let card_title = if zh {
        "URL 链接解析卡"
    } else {
        "URL Inspector Card"
    };
    let (badge_txt, badge_bg, badge_fg) = if is_https {
        (
            "HTTPS · SAFE",
            palette.accent_green_soft,
            palette.accent_green_ink,
        )
    } else {
        ("HTTP · URL", palette.accent_blue_soft, palette.accent_blue)
    };
    let open_label = if zh {
        "浏览器打开".to_owned()
    } else {
        crate::t!("url.open_browser").to_string()
    };
    let copy_clean_label = if clean_copied {
        format!("{} ✓", crate::t!("preview.copied"))
    } else if zh {
        "复制纯链接".to_owned()
    } else {
        "Clean URL".to_owned()
    };
    let copy_md_label = if md_copied {
        format!("{} ✓", crate::t!("preview.copied"))
    } else {
        "Markdown".to_owned()
    };

    let proto_tag = format!(
        "{} {}",
        if zh { "协议" } else { "Scheme" },
        parsed.scheme.to_uppercase()
    );

    bento_subcard(12.0, 14.0, 9.0, 12.0, ui_scale, palette)
        .id("preview-url-card")
        .debug_selector(|| "preview-url-card".to_owned())
        .h_full()
        .overflow_hidden()
        .child(smart_card_header(
            card_title, badge_txt, badge_bg, badge_fg, ui_scale, palette,
        ))
        .child(
            div()
                .w_full()
                .min_w_0()
                .when(has_params, |el| el.flex_shrink_0())
                .when(!has_params, |el| el.flex_shrink(1.0).min_h_0())
                .rounded(px(spx(ui_scale, 9.0)))
                .bg(palette.bg_control_secondary)
                .py(px(spx(ui_scale, 8.0)))
                .px(px(spx(ui_scale, 10.0)))
                .flex()
                .flex_col()
                .gap(px(spx(ui_scale, 4.0)))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex_shrink_0()
                        .font_family(mono_font_family())
                        .text_size(px(spx(ui_scale, 11.0)))
                        .line_height(px(spx(ui_scale, 15.0)))
                        .font_weight(FontWeight::BOLD)
                        .text_color(palette.accent_blue)
                        .truncate()
                        .child(header_title),
                )
                .child(
                    div()
                        .id("preview-url-full-scroll")
                        .debug_selector(|| "preview-url-full-scroll".to_owned())
                        .w_full()
                        .min_w_0()
                        .min_h_0()
                        .flex_shrink(1.0)
                        .max_h(px(url_scroll_max_h))
                        .overflow_y_scroll()
                        .child(
                            div()
                                .id("preview-url-full-text")
                                .debug_selector(|| "preview-url-full-text".to_owned())
                                .w_full()
                                .min_w_0()
                                .font_family(mono_font_family())
                                .text_size(px(spx(ui_scale, 10.0)))
                                .line_height(px(spx(ui_scale, 14.5)))
                                .text_color(palette.text_secondary)
                                .whitespace_normal()
                                .child(display_url),
                        ),
                ),
        )
        .child(
            div()
                .w_full()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 6.0)))
                .child(
                    div()
                        .px(px(spx(ui_scale, 7.0)))
                        .py(px(spx(ui_scale, 2.0)))
                        .rounded(px(spx(ui_scale, 5.0)))
                        .bg(if is_https {
                            palette.accent_green_soft
                        } else {
                            palette.bg_control_secondary
                        })
                        .text_size(px(spx(ui_scale, 9.0)))
                        .line_height(px(spx(ui_scale, 12.0)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if is_https {
                            palette.accent_green_ink
                        } else {
                            palette.text_secondary
                        })
                        .child(proto_tag),
                )
                .when(stripped_count > 0, |row| {
                    let clean_tag = if zh {
                        "参数已净化".to_owned()
                    } else {
                        "Sanitized".to_owned()
                    };
                    let strip_tag =
                        crate::t!("preview.semantic_tracking_stripped", count = stripped_count)
                            .to_string();
                    row.child(
                        div()
                            .px(px(spx(ui_scale, 7.0)))
                            .py(px(spx(ui_scale, 2.0)))
                            .rounded(px(spx(ui_scale, 5.0)))
                            .bg(palette.accent_blue_soft)
                            .text_size(px(spx(ui_scale, 9.0)))
                            .line_height(px(spx(ui_scale, 12.0)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.accent_blue)
                            .child(clean_tag),
                    )
                    .child(
                        div()
                            .px(px(spx(ui_scale, 7.0)))
                            .py(px(spx(ui_scale, 2.0)))
                            .rounded(px(spx(ui_scale, 5.0)))
                            .bg(palette.bg_control_secondary)
                            .text_size(px(spx(ui_scale, 9.0)))
                            .line_height(px(spx(ui_scale, 12.0)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text_muted)
                            .truncate()
                            .child(strip_tag),
                    )
                }),
        )
        .when(!parsed.params.is_empty(), |el| {
            el.child(
                div()
                    .id("preview-url-params-scroll")
                    .debug_selector(|| "preview-url-params-scroll".to_owned())
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .child(query_list),
            )
        })
        .when(parsed.params.is_empty(), |el| {
            el.child(div().flex_1().min_h_0())
        })
        .child(
            div()
                .w_full()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 6.0)))
                .child(smart_card_primary_btn(
                    "url-btn-open",
                    open_label,
                    false,
                    ui_scale,
                    palette,
                    move |_| cb_open(open_target.clone()),
                ))
                .child(smart_card_secondary_btn(
                    "url-btn-clean",
                    copy_clean_label,
                    clean_copied,
                    ui_scale,
                    palette,
                    move |cx| {
                        cb_clean(
                            SharedString::from("url-btn-clean"),
                            clean_for_btn.clone(),
                            cx,
                        )
                    },
                ))
                .child(smart_card_secondary_btn(
                    "url-btn-md",
                    copy_md_label,
                    md_copied,
                    ui_scale,
                    palette,
                    move |cx| cb_md(SharedString::from("url-btn-md"), markdown_link.clone(), cx),
                )),
        )
        .into_any_element()
}

/// Renders the offline JWT header/payload decoder card with expiration badge and claims masking.
pub(super) fn render_jwt_card(
    prep: &PreparedPreview,
    copied_badge: Option<&str>,
    masked: bool,
    ui_scale: f32,
    palette: &ThemePalette,
    callbacks: &PreviewCallbacks,
) -> AnyElement {
    let Some(decoded) = prep.jwt_parts.as_ref() else {
        return div().into_any_element();
    };
    let zh = is_zh_locale();
    let card_title = if zh {
        "JWT 离线解码卡"
    } else {
        "JWT Offline Decoder"
    };
    let (badge_text, badge_bg, badge_fg) = match decoded.is_expired {
        Some(false) => (
            if zh {
                format!("{} · 有效", decoded.alg)
            } else {
                format!("{} · Valid", decoded.alg)
            },
            palette.accent_purple_soft,
            palette.accent_purple,
        ),
        Some(true) => (
            if zh {
                format!("{} · 已过期", decoded.alg)
            } else {
                format!("{} · Expired", decoded.alg)
            },
            palette.accent_red_soft,
            palette.accent_red,
        ),
        None => (
            format!("{} · Claims", decoded.alg),
            palette.accent_purple_soft,
            palette.accent_purple,
        ),
    };

    let header_compact = prep.jwt_header_compact.clone();
    let header_hl = tokens_to_highlights(&prep.jwt_header_tokens, palette);
    let payload_vis = prep.jwt_payload_vis.clone();
    let payload_hl = tokens_to_highlights(&prep.jwt_payload_tokens, palette);

    let json_copied = copied_badge == Some("jwt-copy-json");
    let copy_payload = decoded.payload.clone();
    let cb_copy = Rc::clone(&callbacks.on_copy_snippet);
    let cb_toggle_mask = Rc::clone(&callbacks.on_toggle_reveal_sensitive);

    let copy_btn_label = if json_copied {
        format!("{} ✓", crate::t!("preview.copied"))
    } else if zh {
        "复制 Payload JSON".to_owned()
    } else {
        "Copy Payload JSON".to_owned()
    };
    let mask_btn_label = if masked {
        crate::t!("preview.semantic_reveal").to_string()
    } else if zh {
        "掩码隐藏".to_owned()
    } else {
        "Mask Claims".to_owned()
    };

    bento_subcard(12.0, 14.0, 9.0, 12.0, ui_scale, palette)
        .h_full()
        .overflow_hidden()
        .child(smart_card_header(
            card_title,
            &badge_text,
            badge_bg,
            badge_fg,
            ui_scale,
            palette,
        ))
        .child(
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .rounded(px(spx(ui_scale, 9.0)))
                .bg(palette.bg_control_secondary)
                .py(px(spx(ui_scale, 8.0)))
                .px(px(spx(ui_scale, 10.0)))
                .overflow_hidden()
                .flex()
                .flex_col()
                .gap(px(spx(ui_scale, 5.0)))
                .child(
                    div()
                        .w_full()
                        .flex_shrink_0()
                        .font_family(mono_font_family())
                        .text_size(px(spx(ui_scale, 9.5)))
                        .line_height(px(spx(ui_scale, 13.0)))
                        .text_color(palette.text_secondary)
                        .truncate()
                        .child(StyledText::new(header_compact).with_highlights(header_hl)),
                )
                .child(
                    div()
                        .id("jwt-payload-scroll")
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .overflow_y_scroll()
                        .font_family(mono_font_family())
                        .text_size(px(spx(ui_scale, 10.0)))
                        .line_height(px(spx(ui_scale, 14.5)))
                        .text_color(palette.text_primary)
                        .child(if masked {
                            StyledText::new(
                                "{\n  \"sub\": \"••••••••\",\n  \"claims\": \"[masked]\"\n}",
                            )
                            .into_any_element()
                        } else {
                            StyledText::new(payload_vis)
                                .with_highlights(payload_hl)
                                .into_any_element()
                        }),
                ),
        )
        .child(
            div()
                .w_full()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 6.0)))
                .child(smart_card_primary_btn(
                    "jwt-copy-json",
                    copy_btn_label,
                    json_copied,
                    ui_scale,
                    palette,
                    move |cx| {
                        cb_copy(
                            SharedString::from("jwt-copy-json"),
                            copy_payload.clone(),
                            cx,
                        )
                    },
                ))
                .child(smart_card_secondary_btn(
                    "jwt-toggle-mask",
                    mask_btn_label,
                    false,
                    ui_scale,
                    palette,
                    move |cx| cb_toggle_mask(cx),
                )),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counterexample_long_unbroken_outlook_url_preserves_full_text_and_concise_host_header() {
        let outlook_url = "https://outlook.live.com/mail/0/inbox/id/AAkALgAAAAAAHYQDEapmEc2byACqAC%2FEWg0AoF83v2l1rU6L7Q2e9zP4vQAAQ9x1AA%3D%3D";
        let parsed = parse_url_parts(outlook_url);
        assert_eq!(
            url_card_header_title(&parsed.host, outlook_url),
            "outlook.live.com"
        );
        assert_eq!(format_url_preview_display(outlook_url), outlook_url);
        assert_eq!(url_card_header_title("", outlook_url), outlook_url);
    }

    #[test]
    fn property_url_card_scroll_budget_scales_monotonically_and_reserves_param_room() {
        let scales = [0.85_f32, 0.9, 1.0, 1.15, 1.25, 1.5];
        for has_params in [false, true] {
            let mut prev = 0.0_f32;
            for scale in scales {
                let h = url_card_scroll_max_height(has_params, scale);
                assert!(h > prev, "scroll max height must increase with ui_scale");
                prev = h;
            }
        }
        for scale in scales {
            assert!(
                url_card_scroll_max_height(false, scale) > url_card_scroll_max_height(true, scale),
                "parameterless URLs should get a larger wrap viewport than parameterized URLs"
            );
        }
    }

    #[test]
    fn property_url_preview_display_preserves_utf8_boundaries_and_caps_extreme_inputs() {
        let short_unicode = "https://example.com/文档/🚀测试?name=剪贴板";
        assert_eq!(format_url_preview_display(short_unicode), short_unicode);

        let huge_unicode = format!("https://example.com/{}", "路径🚀参数".repeat(2500));
        let displayed = format_url_preview_display(&huge_unicode);
        assert!(!displayed.is_empty());
        assert!(displayed.chars().count() <= 8_001);
        assert!(displayed.ends_with('…'));
    }
}
