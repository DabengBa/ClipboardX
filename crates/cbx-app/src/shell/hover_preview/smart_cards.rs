//! Smart subtype body renderers (color swatches, URL query decomposition, JWT claims,
//! Unix timestamps, Base64 payloads, selectable code/text) and password-free `VaultRowMeta`
//! hover cards for `HoverPreviewPopupView`.

use std::rc::Rc;

use cbx_model::{SmartSubtype, VaultRowMeta};
use cbx_ui_primitives::{
    SelectableTextSpec, ThemePalette, contrasting_fg_for_hex, inter_font_family, mono_font_family,
    parse_hex_str_hsla, render_selectable_text_box, spx, ui_font_family,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, FontWeight, MouseButton, MouseDownEvent, ObjectFit, SharedString,
    StyledText, div, hsla, img, px,
};

use crate::history::preview::{
    compute_color_formats, format_unix_timestamp_with_offset, parse_url_parts, tokens_to_highlights,
};
use crate::i18n::current_locale;
use crate::platform_bridge::{primary_modifier_is_command, ui_weight_bold};
use crate::shell::hover_preview::HoverPreviewPopupView;
use crate::shell::hover_preview::view::HoverPreviewRenderParams;
use crate::t;

impl HoverPreviewPopupView {
    pub(super) fn render_text_subtype_body(
        &self,
        params: HoverPreviewRenderParams<'_>,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let HoverPreviewRenderParams {
            item,
            prep,
            image,
            copied_key,
            palette,
            ..
        } = params;
        let use_cmd = primary_modifier_is_command();
        let is_zh = current_locale().to_ascii_lowercase().starts_with("zh");
        let ui_s = self.effective_ui_scale();

        match item.summary.subtype {
            SmartSubtype::Color => {
                let hex_str = &prep.color_hex;
                let swatch_bg = parse_hex_str_hsla(hex_str).unwrap_or(palette.accent_blue);
                let swatch_fg = contrasting_fg_for_hex(hex_str);
                let info = prep
                    .color_formats
                    .clone()
                    .unwrap_or_else(|| compute_color_formats(hex_str));
                let use_white = info.vs_white >= info.vs_black;
                let best_ratio = info.vs_white.max(info.vs_black);
                let grade = if best_ratio >= 7.0 {
                    "AAA"
                } else if best_ratio >= 4.5 {
                    "AA+"
                } else if best_ratio >= 3.0 {
                    "AA"
                } else {
                    "LOW"
                };
                let fg_prefix = if is_zh {
                    if use_white { "白字" } else { "黑字" }
                } else if use_white {
                    "White"
                } else {
                    "Dark"
                };
                let wcag_label = format!("{fg_prefix} {best_ratio:.2}:1 {grade}");

                let cells = [
                    (
                        "RGB",
                        compact_color_value(&info.rgb, "rgb("),
                        info.rgb.clone(),
                    ),
                    ("HSL", compact_color_value(&info.hsl, "hsl("), info.hsl),
                    (
                        "OKLCH",
                        compact_color_value(&info.oklch, "oklch("),
                        info.oklch,
                    ),
                ];
                let mut grid = div().w_full().flex().items_center().gap(px(spx(ui_s, 6.0)));
                for (idx, (label, short_val, copy_val)) in cells.into_iter().enumerate() {
                    let key_id = SharedString::from(format!("hov-clr-{idx}"));
                    let key_click = key_id.clone();
                    let is_copied = copied_key == Some(key_id.as_ref());
                    grid = grid.child(
                        div()
                            .id(key_id)
                            .cursor_pointer()
                            .flex_1()
                            .min_w_0()
                            .rounded(px(spx(ui_s, 8.0)))
                            .bg(if is_copied {
                                palette.accent_green_soft
                            } else {
                                palette.bg_control_secondary
                            })
                            .hover(|s| if is_copied { s } else { s.bg(palette.bg_hover) })
                            .px(px(spx(ui_s, 8.0)))
                            .py(px(spx(ui_s, 6.0)))
                            .flex()
                            .flex_col()
                            .gap(px(spx(ui_s, 2.0)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.copy_text_with_feedback(
                                    key_click.clone(),
                                    copy_val.clone(),
                                    cx,
                                );
                            }))
                            .child(
                                div()
                                    .font_family(inter_font_family())
                                    .text_size(px(spx(ui_s, 8.5)))
                                    .line_height(px(spx(ui_s, 11.0)))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if is_copied {
                                        palette.accent_green
                                    } else {
                                        palette.text_muted
                                    })
                                    .child(if is_copied {
                                        format!("{label} ✓")
                                    } else {
                                        label.to_owned()
                                    }),
                            )
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(px(spx(ui_s, 9.5)))
                                    .line_height(px(spx(ui_s, 13.0)))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.text_primary)
                                    .truncate()
                                    .child(short_val),
                            ),
                    );
                }

                let hex_copy = info.hex.clone();
                let rgb_copy = info.rgb;
                let hex_copied = copied_key == Some("hov-clr-btn-hex");
                let rgb_copied = copied_key == Some("hov-clr-btn-rgb");

                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .justify_between()
                    .gap(px(spx(ui_s, 8.0)))
                    .child(
                        div()
                            .w_full()
                            .h(px(spx(ui_s, 42.0)))
                            .flex_shrink_0()
                            .rounded(px(spx(ui_s, 10.0)))
                            .bg(swatch_bg)
                            .px(px(spx(ui_s, 12.0)))
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(px(spx(ui_s, 17.0)))
                                    .line_height(px(spx(ui_s, 22.0)))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(swatch_fg)
                                    .child(info.hex),
                            )
                            .child(
                                div()
                                    .px(px(spx(ui_s, 7.0)))
                                    .py(px(spx(ui_s, 2.5)))
                                    .rounded(px(spx(ui_s, 5.0)))
                                    .bg(hsla(swatch_fg.h, swatch_fg.s, swatch_fg.l, 0.18))
                                    .text_size(px(spx(ui_s, 9.0)))
                                    .line_height(px(spx(ui_s, 13.0)))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(swatch_fg)
                                    .child(wcag_label),
                            ),
                    )
                    .child(grid)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap(px(spx(ui_s, 6.0)))
                            .child(
                                div()
                                    .id("hov-clr-btn-hex")
                                    .cursor_pointer()
                                    .h(px(spx(ui_s, 26.0)))
                                    .px(px(spx(ui_s, 10.0)))
                                    .rounded(px(spx(ui_s, 8.0)))
                                    .bg(if hex_copied {
                                        palette.accent_green
                                    } else {
                                        palette.accent_blue
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(spx(ui_s, 10.0)))
                                    .line_height(px(spx(ui_s, 14.0)))
                                    .font_weight(ui_weight_bold())
                                    .text_color(palette.accent_on_primary)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.copy_text_with_feedback(
                                            "hov-clr-btn-hex",
                                            hex_copy.clone(),
                                            cx,
                                        );
                                    }))
                                    .child(if hex_copied {
                                        format!("{} ✓", t!("preview.copied"))
                                    } else if is_zh {
                                        "复制 HEX".to_owned()
                                    } else {
                                        "Copy HEX".to_owned()
                                    }),
                            )
                            .child(
                                div()
                                    .id("hov-clr-btn-rgb")
                                    .cursor_pointer()
                                    .h(px(spx(ui_s, 26.0)))
                                    .px(px(spx(ui_s, 9.0)))
                                    .rounded(px(spx(ui_s, 8.0)))
                                    .bg(if rgb_copied {
                                        palette.accent_green_soft
                                    } else {
                                        palette.bg_control_secondary
                                    })
                                    .hover(|s| {
                                        if rgb_copied {
                                            s
                                        } else {
                                            s.bg(palette.bg_hover)
                                        }
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(spx(ui_s, 10.0)))
                                    .line_height(px(spx(ui_s, 14.0)))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if rgb_copied {
                                        palette.accent_green
                                    } else {
                                        palette.text_secondary
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.copy_text_with_feedback(
                                            "hov-clr-btn-rgb",
                                            rgb_copy.clone(),
                                            cx,
                                        );
                                    }))
                                    .child(if rgb_copied {
                                        format!("{} ✓", t!("preview.copied"))
                                    } else if is_zh {
                                        "复制 RGB".to_owned()
                                    } else {
                                        "Copy RGB".to_owned()
                                    }),
                            ),
                    )
                    .into_any_element()
            }
            SmartSubtype::Url => {
                let raw_url = item.full_text.trim();
                let parsed = prep
                    .url_parts
                    .clone()
                    .unwrap_or_else(|| parse_url_parts(raw_url));
                let is_https = parsed.scheme.eq_ignore_ascii_case("https");
                let cleaned_tracking = prep.url_clean != raw_url;

                let mut param_rows = div().w_full().flex().flex_col().gap(px(3.5));
                for (idx, (k, v)) in parsed.params.iter().enumerate() {
                    let key_id = SharedString::from(format!("hov-url-p-{idx}"));
                    let key_click = key_id.clone();
                    let is_copied = copied_key == Some(key_id.as_ref());
                    let v_copy = v.clone();
                    let is_tracking = k.starts_with("utm_")
                        || matches!(
                            k.to_ascii_lowercase().as_str(),
                            "fbclid" | "gclid" | "spm" | "ref" | "igshid"
                        );
                    param_rows = param_rows.child(
                        div()
                            .id(key_id)
                            .cursor_pointer()
                            .w_full()
                            .flex_shrink_0()
                            .rounded(px(7.0))
                            .bg(if is_copied {
                                palette.accent_green_soft
                            } else {
                                palette.bg_surface
                            })
                            .hover(|s| {
                                if is_copied {
                                    s
                                } else {
                                    s.bg(palette.bg_control_secondary)
                                }
                            })
                            .px(px(8.0))
                            .py(px(4.0))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.copy_text_with_feedback(key_click.clone(), v_copy.clone(), cx);
                            }))
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(if is_tracking {
                                        palette.accent_amber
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
                                    .text_size(px(10.0))
                                    .text_color(if is_copied {
                                        palette.accent_green
                                    } else {
                                        palette.text_primary
                                    })
                                    .truncate()
                                    .text_right()
                                    .child(if is_copied {
                                        format!("{} ✓", t!("preview.copied"))
                                    } else {
                                        v.clone()
                                    }),
                            ),
                    );
                }

                let scheme_badge = if is_https {
                    (
                        if is_zh { "协议 HTTPS" } else { "HTTPS" }.to_owned(),
                        palette.accent_green_soft,
                        palette.accent_green_ink,
                    )
                } else {
                    (
                        format!(
                            "{} {}",
                            if is_zh { "协议" } else { "Scheme" },
                            parsed.scheme.to_uppercase()
                        ),
                        palette.accent_amber_soft,
                        palette.accent_amber_ink,
                    )
                };

                div()
                    .id("hover-url-scroll")
                    .debug_selector(|| "hover-url-scroll".to_owned())
                    .size_full()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(7.0))
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex_shrink_0()
                            .rounded(px(9.0))
                            .bg(palette.bg_control_secondary)
                            .px(px(10.0))
                            .py(px(8.0))
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .font_family(mono_font_family())
                                    .text_size(px(11.0))
                                    .line_height(px(15.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(palette.accent_blue)
                                    .truncate()
                                    .child(if parsed.host.is_empty() {
                                        prep.url_truncated.clone()
                                    } else {
                                        parsed.host
                                    }),
                            )
                            .child(
                                div()
                                    .id("hover-url-full-text")
                                    .debug_selector(|| "hover-url-full-text".to_owned())
                                    .w_full()
                                    .min_w_0()
                                    .font_family(mono_font_family())
                                    .text_size(px(9.5))
                                    .line_height(px(13.5))
                                    .text_color(palette.text_secondary)
                                    .whitespace_normal()
                                    .child(prep.url_truncated.clone()),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .px(px(7.0))
                                    .py(px(2.5))
                                    .rounded(px(5.0))
                                    .bg(scheme_badge.1)
                                    .text_size(px(9.0))
                                    .line_height(px(13.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(scheme_badge.2)
                                    .child(scheme_badge.0),
                            )
                            .when(cleaned_tracking, |el| {
                                el.child(
                                    div()
                                        .px(px(7.0))
                                        .py(px(2.5))
                                        .rounded(px(5.0))
                                        .bg(palette.accent_blue_soft)
                                        .text_size(px(9.0))
                                        .line_height(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(palette.accent_blue)
                                        .child(if is_zh {
                                            "参数已净化"
                                        } else {
                                            "Tracking stripped"
                                        }),
                                )
                            }),
                    )
                    .when(!parsed.params.is_empty(), |el| el.child(param_rows))
                    .into_any_element()
            }
            SmartSubtype::Jwt => {
                let Some(decoded) = prep.jwt_parts.as_ref() else {
                    return div().into_any_element();
                };
                let _ = decoded;
                let payload_vis = prep.jwt_payload_vis.clone();
                let payload_hl = tokens_to_highlights(&prep.jwt_payload_tokens, palette);

                div()
                    .id("hover-jwt-scroll")
                    .size_full()
                    .rounded(px(9.0))
                    .bg(palette.bg_control_secondary)
                    .px(px(10.0))
                    .py(px(8.0))
                    .overflow_y_scroll()
                    .font_family(mono_font_family())
                    .text_size(px(10.0))
                    .line_height(px(15.0))
                    .text_color(palette.text_primary)
                    .child(StyledText::new(payload_vis).with_highlights(payload_hl))
                    .into_any_element()
            }
            SmartSubtype::Timestamp => {
                let info = prep.timestamp_formats.clone().unwrap_or_else(|| {
                    format_unix_timestamp_with_offset(
                        item.full_text.trim(),
                        self.runtime.platform.system.local_utc_offset_seconds(),
                    )
                });
                let rows = [
                    (t!("preview.local_time").into_owned(), info.iso_local),
                    ("UTC".to_owned(), info.iso_utc),
                    ("Sec".to_owned(), info.seconds),
                    ("Ms".to_owned(), info.millis),
                ];
                let mut list = div().size_full().flex().flex_col().gap(px(4.0));
                for (idx, (k, v)) in rows.into_iter().enumerate() {
                    let key_id = SharedString::from(format!("hov-ts-{idx}"));
                    let key_click = key_id.clone();
                    let is_copied = copied_key == Some(key_id.as_ref());
                    let v_copy = v.clone();
                    list = list.child(
                        div()
                            .id(key_id)
                            .cursor_pointer()
                            .w_full()
                            .h(px(29.0))
                            .rounded(px(7.0))
                            .bg(if is_copied {
                                palette.accent_green_soft
                            } else {
                                palette.bg_surface
                            })
                            .hover(|s| {
                                if is_copied {
                                    s
                                } else {
                                    s.bg(palette.bg_control_secondary)
                                }
                            })
                            .px(px(9.0))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.copy_text_with_feedback(key_click.clone(), v_copy.clone(), cx);
                            }))
                            .child(
                                div()
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(palette.text_muted)
                                    .child(k),
                            )
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(px(10.5))
                                    .text_color(if is_copied {
                                        palette.accent_green
                                    } else {
                                        palette.text_primary
                                    })
                                    .child(if is_copied {
                                        format!("{} ✓", t!("preview.copied"))
                                    } else {
                                        v
                                    }),
                            ),
                    );
                }
                list.into_any_element()
            }
            SmartSubtype::Base64 => {
                if let Some(decoded_img) = image {
                    return div()
                        .size_full()
                        .rounded(px(9.0))
                        .bg(palette.bg_surface)
                        .p(px(8.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            img(decoded_img.into_image_source())
                                .max_w_full()
                                .max_h(px(148.0))
                                .rounded(px(7.0))
                                .object_fit(ObjectFit::Contain),
                        )
                        .into_any_element();
                }
                div()
                    .id("hover-b64-scroll")
                    .size_full()
                    .rounded(px(9.0))
                    .bg(palette.bg_surface)
                    .px(px(9.0))
                    .py(px(7.0))
                    .overflow_y_scroll()
                    .font_family(mono_font_family())
                    .text_size(px(10.5))
                    .line_height(px(15.0))
                    .text_color(palette.text_primary)
                    .child(prep.base64_decoded_truncated.clone())
                    .into_any_element()
            }
            SmartSubtype::Json | SmartSubtype::Code | SmartSubtype::Plain => {
                let is_code = matches!(
                    item.summary.subtype,
                    SmartSubtype::Json | SmartSubtype::Code
                );
                let (scroll_id, box_id, pad_x, pad_y, font_px, line_px, font_family, feedback_key) =
                    if is_code {
                        (
                            "hover-code-scroll",
                            "hover-code-selectable",
                            spx(ui_s, 10.0),
                            spx(ui_s, 8.0),
                            spx(ui_s, 10.5),
                            spx(ui_s, 15.5),
                            mono_font_family(),
                            "hov-copy-code",
                        )
                    } else {
                        (
                            "hover-plain-scroll",
                            "hover-plain-selectable",
                            spx(ui_s, 10.0),
                            spx(ui_s, 8.0),
                            spx(ui_s, 11.5),
                            spx(ui_s, 18.0),
                            ui_font_family(),
                            "hov-copy-plain",
                        )
                    };
                let weak_copy = cx.weak_entity();
                div()
                    .id(scroll_id)
                    .size_full()
                    .rounded(px(9.0))
                    .bg(palette.bg_surface)
                    .px(px(pad_x))
                    .py(px(pad_y))
                    .overflow_hidden()
                    .child(render_selectable_text_box(
                        box_id,
                        &self.selectable_text,
                        SelectableTextSpec {
                            font_px,
                            line_px,
                            font_family: font_family.into(),
                            text_color: palette.text_primary,
                            primary_modifier_is_command: use_cmd,
                        },
                        Rc::new(move |sel, cx| {
                            let _ = weak_copy.update(cx, |this, cx| {
                                this.copy_text_with_feedback(feedback_key, sel, cx);
                            });
                        }),
                    ))
                    .into_any_element()
            }
        }
    }

    pub(super) fn render_vault_hover_card(
        &self,
        entry: &VaultRowMeta,
        copied_key: Option<&str>,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let ui_s = self.effective_ui_scale();
        let zoom_pill = self.render_zoom_reset_pill(ui_s, palette, cx);
        let copy_label = t!("preview.copy");
        let user_copy_chip = self.copy_micro_chip(
            "hov-vault-user",
            copy_label.as_ref(),
            entry.username.clone(),
            copied_key,
            palette,
            cx,
        );
        let note_trimmed = entry.note.trim();
        let seq_text = if entry.auto_submit {
            "User → Tab → Pass → Enter"
        } else {
            "User → Tab → Pass"
        };

        div()
            .size_full()
            .rounded(px(self.spec.geometry.card_radius))
            .font_family(ui_font_family())
            .text_color(palette.text_primary)
            .pt(px(spx(ui_s, 12.0)))
            .px(px(spx(ui_s, 14.0)))
            .pb(px(spx(ui_s, 12.0)))
            .flex()
            .flex_col()
            .justify_between()
            .gap(px(spx(ui_s, 7.0)))
            .overflow_hidden()
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(spx(ui_s, 6.0)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                            if ev.click_count >= 2 {
                                cx.stop_propagation();
                                this.reset_zoom(window, cx);
                            }
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(spx(ui_s, 6.0)))
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .size(px(spx(ui_s, 7.0)))
                                    .rounded(px(999.0))
                                    .flex_shrink_0()
                                    .bg(palette.accent_amber),
                            )
                            .child(
                                div()
                                    .text_size(px(spx(ui_s, 12.0)))
                                    .font_weight(ui_weight_bold())
                                    .text_color(palette.text_primary)
                                    .truncate()
                                    .child(entry.title.clone()),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(spx(ui_s, 4.0)))
                            .when_some(zoom_pill, |d, pill| d.child(pill))
                            .child(
                                div()
                                    .px(px(spx(ui_s, 6.5)))
                                    .py(px(spx(ui_s, 1.5)))
                                    .rounded(px(spx(ui_s, 5.0)))
                                    .bg(palette.accent_amber_soft)
                                    .font_family(mono_font_family())
                                    .text_size(px(spx(ui_s, 9.0)))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(palette.accent_amber_ink)
                                    .child("VAULT"),
                            ),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .rounded(px(9.0))
                    .bg(palette.bg_surface)
                    .px(px(10.0))
                    .py(px(6.5))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(mono_font_family())
                            .text_size(px(11.0))
                            .text_color(palette.text_primary)
                            .truncate()
                            .child(entry.username.clone()),
                    )
                    .child(user_copy_chip),
            )
            .child(
                div()
                    .w_full()
                    .rounded(px(9.0))
                    .bg(palette.bg_control_secondary)
                    .px(px(10.0))
                    .py(px(6.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(px(11.0))
                            .text_color(palette.text_muted)
                            .child("••••••••••••"),
                    )
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(px(9.5))
                            .text_color(palette.accent_blue)
                            .child(seq_text),
                    ),
            )
            .when(!note_trimmed.is_empty(), |el| {
                el.child(
                    div()
                        .w_full()
                        .px(px(2.0))
                        .text_size(px(10.0))
                        .line_height(px(13.0))
                        .text_color(palette.text_muted)
                        .truncate()
                        .child(note_trimmed.to_owned()),
                )
            })
            .into_any_element()
    }
}

/// Strips outer CSS function wrappers (`rgb(37, 99, 235)` -> `37, 99, 235`) for compact grid cells.
fn compact_color_value(raw: &str, prefix_ci: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() > prefix_ci.len()
        && trimmed[..prefix_ci.len()].eq_ignore_ascii_case(prefix_ci)
        && let Some(inner) = trimmed[prefix_ci.len()..].strip_suffix(')')
    {
        return inner.replace(',', ", ").replace("  ", " ");
    }
    trimmed.to_owned()
}
