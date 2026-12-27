//! Card shell, header badges, quick-copy micro chips, and image/file body renderers
//! for smart clipboard hover previews (`HoverPreviewPopupView`).

use std::rc::Rc;

use cbx_content::format_bytes;
use cbx_domain::{ClipItem, ClipKind, SmartSubtype};
use cbx_ui_primitives::{
    SelectableTextSpec, ThemePalette, inter_font_family, mono_font_family,
    render_selectable_text_box, selected_textarea_snippet, spx, ui_font_family,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, FontWeight, Hsla, MouseButton, MouseDownEvent, ObjectFit, SharedString,
    div, img, px,
};

use crate::hover_preview::HoverPreviewPopupView;
use crate::hover_preview::spec::{
    HOVER_IMAGE_CARD_PADDING, HOVER_IMAGE_INNER_RADIUS, hover_zoom_percent,
};
use cbx_config::i18n::current_locale;
use cbx_config::t;
use cbx_ui_core::formatting::format_relative_time;
use cbx_ui_core::image_registry::CachedGpuImage;
use cbx_ui_core::platform_bridge::{primary_modifier_is_command, ui_weight_bold};
use cbx_ui_history::HoverPreviewContent;
use cbx_ui_history::preview::{MAX_PREVIEW_TEXT_BYTES, PreparedPreview};

/// Bundled rendering inputs for hover clip cards and type-specific bodies.
pub(super) struct HoverPreviewRenderParams<'a> {
    pub(super) item: &'a ClipItem,
    pub(super) prep: &'a PreparedPreview,
    pub(super) image: Option<CachedGpuImage>,
    pub(super) image_orig_dims: (u32, u32),
    pub(super) copied_key: Option<&'a str>,
    pub(super) palette: &'a ThemePalette,
}

/// Display strings and badge metadata for the structured hover preview card header row.
struct HoverStructuredHeaderInfo {
    kind_label: String,
    dot_color: Hsla,
    source: String,
    metric: String,
    time_str: String,
    has_alias: bool,
    alias_trimmed: String,
}

impl HoverPreviewPopupView {
    pub(super) fn render_card_interior(
        &mut self,
        copied_key: Option<&str>,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        match &self.spec.content.clone() {
            HoverPreviewContent::Clip {
                item,
                prepared,
                image,
                image_orig_dims,
            } => {
                // Compact borderless white image hover card with 6px frame and r=7 inner slot,
                // smoothly scaling via mouse wheel without bottom drag handles.
                if item.summary.kind == ClipKind::Image && self.spec.geometry.compact_image {
                    let fit = if self.spec.geometry.card_h <= 96.0 {
                        ObjectFit::Cover
                    } else {
                        ObjectFit::Contain
                    };
                    let (w, h) = *image_orig_dims;
                    let slot_content = if let Some(decoded) = image {
                        img(decoded.clone().into_image_source())
                            .size_full()
                            .rounded(px(HOVER_IMAGE_INNER_RADIUS))
                            .object_fit(fit)
                            .into_any_element()
                    } else {
                        let label = if w > 0 && h > 0 {
                            format!("{w} × {h}")
                        } else {
                            "IMG".to_owned()
                        };
                        div()
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .font_family(inter_font_family())
                            .text_size(px(10.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(palette.accent_blue)
                            .child(label)
                            .into_any_element()
                    };
                    let zoom_pill =
                        self.render_zoom_reset_pill(self.effective_ui_scale(), palette, cx);

                    return div()
                        .relative()
                        .size_full()
                        .rounded(px(self.spec.geometry.card_radius))
                        .p(px(HOVER_IMAGE_CARD_PADDING))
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
                                .size_full()
                                .rounded(px(HOVER_IMAGE_INNER_RADIUS))
                                .bg(palette.bg_surface)
                                .overflow_hidden()
                                .child(slot_content),
                        )
                        .when_some(zoom_pill, |el, pill| {
                            el.child(div().absolute().top(px(8.0)).right(px(8.0)).child(pill))
                        })
                        .into_any_element();
                }

                self.render_structured_clip_card(
                    HoverPreviewRenderParams {
                        item,
                        prep: prepared,
                        image: image.clone(),
                        image_orig_dims: *image_orig_dims,
                        copied_key,
                        palette,
                    },
                    cx,
                )
            }
            HoverPreviewContent::Vault(entry) => {
                self.render_vault_hover_card(entry, copied_key, palette, cx)
            }
        }
    }

    fn render_structured_clip_card(
        &mut self,
        params: HoverPreviewRenderParams<'_>,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let HoverPreviewRenderParams {
            item,
            prep,
            image,
            image_orig_dims,
            copied_key,
            palette,
        } = params;
        let summary = &item.summary;
        let source = summary.source_app_name.as_deref().unwrap_or("System");
        let alias_trimmed = summary.alias.trim();
        let has_alias = !alias_trimmed.is_empty();
        let time_str = format_relative_time(summary.updated_at_ms);

        let (kind_label, dot_color) = Self::hover_clip_kind_label(item, palette);
        let is_zh = current_locale().to_ascii_lowercase().starts_with("zh");
        let metric = Self::hover_clip_metric(item, prep, image_orig_dims, is_zh);

        let ui_s = self.effective_ui_scale();
        let zoom_pill = self.render_zoom_reset_pill(ui_s, palette, cx);
        let header_action = self.render_header_chip(item, prep, copied_key, palette, cx);
        let body = self.render_clip_body(
            HoverPreviewRenderParams {
                item,
                prep,
                image,
                image_orig_dims,
                copied_key,
                palette,
            },
            cx,
        );
        let hover_semantic_badge = Self::hover_semantic_badge(prep, is_zh, palette);

        let mask_sensitive = self.port.snapshot_config().portable.mask_sensitive_preview
            && prep.semantic.sensitive.is_some()
            && summary.subtype != SmartSubtype::Jwt;
        let hover_source_title: Option<String> = (!mask_sensitive)
            .then_some(prep.source_window_title.as_deref())
            .flatten()
            .map(str::to_owned);

        let header_info = HoverStructuredHeaderInfo {
            kind_label,
            dot_color,
            source: source.to_owned(),
            metric,
            time_str,
            has_alias,
            alias_trimmed: alias_trimmed.to_owned(),
        };
        let header_row = self.render_structured_header_row(
            ui_s,
            palette,
            &header_info,
            zoom_pill,
            header_action,
            cx,
        );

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
            .gap(px(spx(ui_s, 8.0)))
            .overflow_hidden()
            .child(header_row)
            .when_some(hover_source_title, |el, title| {
                el.child(
                    div()
                        .id("hover-source-window-title")
                        .debug_selector(|| "hover-source-window-title".to_owned())
                        .w_full()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(spx(ui_s, 4.5)))
                        .min_w_0()
                        .child(
                            div()
                                .flex_shrink_0()
                                .px(px(spx(ui_s, 4.5)))
                                .py(px(spx(ui_s, 0.5)))
                                .rounded(px(spx(ui_s, 3.5)))
                                .bg(palette.bg_surface)
                                .text_size(px(spx(ui_s, 8.5)))
                                .line_height(px(spx(ui_s, 11.5)))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.text_muted)
                                .child(t!("preview.source_window").into_owned()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(spx(ui_s, 9.5)))
                                .line_height(px(spx(ui_s, 13.0)))
                                .text_color(palette.text_muted)
                                .truncate()
                                .child(title),
                        ),
                )
            })
            .when_some(
                hover_semantic_badge,
                |el, (tag, detail, pill_bg, pill_fg)| {
                    el.child(
                        div()
                            .w_full()
                            .flex_shrink_0()
                            .rounded(px(7.0))
                            .bg(palette.bg_surface)
                            .px(px(7.0))
                            .py(px(4.0))
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(5.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(pill_bg)
                                    .text_size(px(8.5))
                                    .line_height(px(11.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(pill_fg)
                                    .child(tag),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(10.0))
                                    .line_height(px(13.0))
                                    .text_color(palette.text_secondary)
                                    .truncate()
                                    .child(detail),
                            ),
                    )
                },
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(body),
            )
            .into_any_element()
    }

    /// Dispatches the kind badge text and indicator dot color for a structured hover card.
    fn hover_clip_kind_label(item: &ClipItem, palette: &ThemePalette) -> (String, Hsla) {
        let summary = &item.summary;
        match summary.kind {
            ClipKind::Image => (t!("filter.image").into_owned(), palette.accent_purple),
            ClipKind::Files => (t!("filter.files").into_owned(), palette.text_secondary),
            ClipKind::Text | ClipKind::RichText => match summary.subtype {
                SmartSubtype::Color => (t!("filter.color").into_owned(), palette.accent_blue),
                SmartSubtype::Url => ("URL".to_owned(), palette.accent_blue),
                SmartSubtype::Jwt => ("JWT".to_owned(), palette.accent_amber),
                SmartSubtype::Json => ("JSON".to_owned(), palette.accent_green),
                SmartSubtype::Code => (
                    summary
                        .detected_lang
                        .as_deref()
                        .unwrap_or("CODE")
                        .to_uppercase(),
                    palette.accent_purple,
                ),
                SmartSubtype::Timestamp => ("TIMESTAMP".to_owned(), palette.accent_amber),
                SmartSubtype::Base64 => ("BASE64".to_owned(), palette.accent_purple),
                SmartSubtype::Plain => {
                    if summary.kind == ClipKind::RichText {
                        ("RTF".to_owned(), palette.accent_blue)
                    } else {
                        (t!("filter.text").into_owned(), palette.accent_blue)
                    }
                }
            },
        }
    }

    /// Formats the per-kind metric label (`WxH`, item count, or line/char stats) for the header.
    fn hover_clip_metric(
        item: &ClipItem,
        prep: &PreparedPreview,
        image_orig_dims: (u32, u32),
        is_zh: bool,
    ) -> String {
        let summary = &item.summary;
        match summary.kind {
            ClipKind::Image => {
                let (w, h) = image_orig_dims;
                if w > 0 && h > 0 {
                    format!("{w}×{h}")
                } else {
                    format_bytes(summary.byte_size)
                }
            }
            ClipKind::Files => {
                if is_zh {
                    format!("{} 项", prep.file_entries.len())
                } else {
                    format!("{} items", prep.file_entries.len())
                }
            }
            ClipKind::Text | ClipKind::RichText => match summary.subtype {
                SmartSubtype::Color => String::new(),
                SmartSubtype::Json | SmartSubtype::Code => {
                    if is_zh {
                        format!("{} 行 · {} ch", prep.code_total_lines, prep.char_count)
                    } else {
                        format!("{} ln · {} ch", prep.code_total_lines, prep.char_count)
                    }
                }
                _ => {
                    if is_zh {
                        format!("{} 行 · {} ch", prep.line_count, prep.char_count)
                    } else {
                        format!("{} ln · {} ch", prep.line_count, prep.char_count)
                    }
                }
            },
        }
    }

    /// Picks the highest-priority hover semantic badge (cron, sensitive, or OTP) if present.
    fn hover_semantic_badge(
        prep: &PreparedPreview,
        is_zh: bool,
        palette: &ThemePalette,
    ) -> Option<(String, String, Hsla, Hsla)> {
        if let Some(cron) = prep.semantic.cron.as_ref() {
            Some((
                t!("preview.semantic_cron").into_owned(),
                if is_zh {
                    cron.zh_cn.clone()
                } else {
                    cron.en_us.clone()
                },
                palette.accent_blue_soft,
                palette.accent_blue,
            ))
        } else if let Some(sens) = prep.semantic.sensitive.as_ref() {
            Some((
                t!("preview.semantic_sensitive_badge").into_owned(),
                sens.label.clone(),
                palette.accent_amber_soft,
                palette.accent_amber,
            ))
        } else {
            prep.semantic.otp_code.as_ref().map(|otp| {
                (
                    t!("preview.semantic_otp_badge").into_owned(),
                    otp.clone(),
                    palette.accent_amber_soft,
                    palette.accent_amber,
                )
            })
        }
    }

    /// Renders the top header row with kind dot, alias/kind title, source/metric meta, and chips.
    fn render_structured_header_row(
        &self,
        ui_s: f32,
        palette: &ThemePalette,
        info: &HoverStructuredHeaderInfo,
        zoom_pill: Option<AnyElement>,
        header_action: Option<AnyElement>,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        div()
            .w_full()
            .flex_shrink_0()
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
                    .gap(px(spx(ui_s, 5.0)))
                    .min_w_0()
                    .flex_1()
                    .child(
                        div()
                            .size(px(spx(ui_s, 6.5)))
                            .rounded(px(999.0))
                            .flex_shrink_0()
                            .bg(info.dot_color),
                    )
                    .child(
                        div()
                            .text_size(px(spx(ui_s, 11.0)))
                            .line_height(px(spx(ui_s, 14.0)))
                            .font_weight(if info.has_alias {
                                ui_weight_bold()
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(palette.text_primary)
                            .truncate()
                            .child(if info.has_alias {
                                info.alias_trimmed.clone()
                            } else {
                                info.kind_label.clone()
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(spx(ui_s, 10.0)))
                            .line_height(px(spx(ui_s, 13.0)))
                            .text_color(palette.text_muted)
                            .truncate()
                            .child(if info.metric.is_empty() {
                                format!("· {} · {}", info.source, info.time_str)
                            } else {
                                format!("· {} · {}", info.source, info.metric)
                            }),
                    ),
            )
            .when(zoom_pill.is_some() || header_action.is_some(), |el| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(spx(ui_s, 4.0)))
                        .when_some(zoom_pill, |d, pill| d.child(pill))
                        .when_some(header_action, |d, chip| d.child(chip)),
                )
            })
            .into_any_element()
    }

    pub(super) fn render_zoom_reset_pill(
        &self,
        ui_s: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        if self.zoom_steps == 0 {
            return None;
        }
        let pct = hover_zoom_percent(self.zoom_steps);
        Some(
            div()
                .id("hov-zoom-reset-chip")
                .debug_selector(|| "hov-zoom-reset-chip".to_owned())
                .cursor_pointer()
                .flex_shrink_0()
                .px(px(spx(ui_s, 6.0)))
                .py(px(spx(ui_s, 2.0)))
                .rounded(px(spx(ui_s, 5.0)))
                .bg(palette.accent_blue_soft)
                .hover(|s| s.opacity(0.86))
                .font_family(mono_font_family())
                .text_size(px(spx(ui_s, 9.0)))
                .line_height(px(spx(ui_s, 12.0)))
                .font_weight(FontWeight::BOLD)
                .text_color(palette.accent_blue)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    this.reset_zoom(window, cx);
                }))
                .child(format!("{pct}%"))
                .into_any_element(),
        )
    }

    fn render_header_chip(
        &self,
        item: &ClipItem,
        prep: &PreparedPreview,
        copied_key: Option<&str>,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        match item.summary.kind {
            ClipKind::Image | ClipKind::Files => {
                let ocr = item.summary.ocr_text.trim().to_owned();
                if ocr.is_empty() {
                    return None;
                }
                let selected = selected_textarea_snippet(&self.selectable_text, cx);
                let (label, payload) = if let Some(sel) = selected {
                    (t!("preview.copy_selected").into_owned(), sel)
                } else {
                    (t!("preview.ocr_copy").into_owned(), ocr)
                };
                Some(self.copy_micro_chip("hov-copy-ocr", &label, payload, copied_key, palette, cx))
            }
            ClipKind::Text | ClipKind::RichText => match item.summary.subtype {
                SmartSubtype::Json | SmartSubtype::Code => {
                    let selected = selected_textarea_snippet(&self.selectable_text, cx);
                    let full_payload = if item.full_text.len() > MAX_PREVIEW_TEXT_BYTES {
                        item.full_text.clone()
                    } else {
                        prep.code_formatted.clone()
                    };
                    let (label, payload) = if let Some(sel) = selected {
                        (t!("preview.copy_selected").into_owned(), sel)
                    } else if item.summary.subtype == SmartSubtype::Json {
                        (t!("preview.copy_formatted").into_owned(), full_payload)
                    } else {
                        (t!("preview.copy").into_owned(), full_payload)
                    };
                    Some(self.copy_micro_chip(
                        "hov-copy-code",
                        &label,
                        payload,
                        copied_key,
                        palette,
                        cx,
                    ))
                }
                SmartSubtype::Url => {
                    let raw_url = item.full_text.trim().to_owned();
                    let port = Rc::clone(&self.port);
                    let clean_label = t!("url.copy_clean");
                    let clean_chip = self.copy_micro_chip(
                        "hov-copy-clean-url",
                        clean_label.as_ref(),
                        prep.url_clean.clone(),
                        copied_key,
                        palette,
                        cx,
                    );
                    Some(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .child(clean_chip)
                            .child(
                                div()
                                    .id("hov-open-url")
                                    .cursor_pointer()
                                    .px(px(6.5))
                                    .py(px(2.0))
                                    .rounded(px(5.0))
                                    .bg(palette.accent_blue_soft)
                                    .hover(|s| s.bg(palette.bg_hover))
                                    .text_size(px(9.5))
                                    .line_height(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.accent_blue)
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        let _ = port.open_external_url(&raw_url);
                                    })
                                    .child(t!("url.open_browser").into_owned()),
                            )
                            .into_any_element(),
                    )
                }
                SmartSubtype::Jwt => self.render_jwt_header_chip(prep, copied_key, palette, cx),
                SmartSubtype::Base64 => {
                    let decoded = prep.base64_decoded_full.clone()?;
                    let label = t!("preview.copy_decoded");
                    Some(self.copy_micro_chip(
                        "hov-copy-b64",
                        label.as_ref(),
                        decoded,
                        copied_key,
                        palette,
                        cx,
                    ))
                }
                SmartSubtype::Plain => {
                    let selected = selected_textarea_snippet(&self.selectable_text, cx);
                    let (label, payload) = if let Some(sel) = selected {
                        (t!("preview.copy_selected").into_owned(), sel)
                    } else if item.summary.kind == ClipKind::RichText {
                        (
                            t!("footer.paste_plain").into_owned(),
                            item.full_text.clone(),
                        )
                    } else {
                        (t!("preview.copy").into_owned(), item.full_text.clone())
                    };
                    Some(self.copy_micro_chip(
                        "hov-copy-plain",
                        &label,
                        payload,
                        copied_key,
                        palette,
                        cx,
                    ))
                }
                SmartSubtype::Color => Some(
                    div()
                        .flex_shrink_0()
                        .px(px(7.0))
                        .py(px(2.0))
                        .rounded(px(5.0))
                        .bg(palette.accent_amber_soft)
                        .text_size(px(9.0))
                        .line_height(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.accent_amber_ink)
                        .child("COLOR · WCAG")
                        .into_any_element(),
                ),
                SmartSubtype::Timestamp => None,
            },
        }
    }

    fn render_jwt_header_chip(
        &self,
        prep: &PreparedPreview,
        copied_key: Option<&str>,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        let is_zh = current_locale().to_ascii_lowercase().starts_with("zh");
        let (badge_text, badge_bg, badge_fg) = if let Some(decoded) = prep.jwt_parts.as_ref() {
            match decoded.is_expired {
                Some(true) => (
                    format!(
                        "{} · {}",
                        decoded.alg,
                        if is_zh { "已过期" } else { "Expired" }
                    ),
                    palette.accent_red_soft,
                    palette.accent_red,
                ),
                _ => (
                    format!("{} · {}", decoded.alg, if is_zh { "有效" } else { "Valid" }),
                    palette.accent_purple_soft,
                    palette.accent_purple,
                ),
            }
        } else {
            (
                "JWT".to_owned(),
                palette.accent_purple_soft,
                palette.accent_purple,
            )
        };
        let payload = prep
            .jwt_parts
            .as_ref()
            .map(|p| p.payload.clone())
            .unwrap_or_default();
        let label = t!("preview.copy_json");
        let copy_chip = self.copy_micro_chip(
            "hov-copy-jwt",
            label.as_ref(),
            payload,
            copied_key,
            palette,
            cx,
        );
        Some(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(5.0))
                .child(
                    div()
                        .px(px(7.0))
                        .py(px(2.0))
                        .rounded(px(5.0))
                        .bg(badge_bg)
                        .text_size(px(9.0))
                        .line_height(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(badge_fg)
                        .child(badge_text),
                )
                .child(copy_chip)
                .into_any_element(),
        )
    }

    pub(super) fn copy_micro_chip(
        &self,
        id: &'static str,
        label: &str,
        payload: String,
        copied_key: Option<&str>,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        self.copy_micro_chip_with(id, label, copied_key, palette, cx, move |this, cx| {
            this.copy_text_with_feedback(id, payload.clone(), cx)
        })
    }

    pub(super) fn copy_micro_chip_with(
        &self,
        id: &'static str,
        label: &str,
        copied_key: Option<&str>,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
        copy: impl Fn(&mut Self, &mut Context<'_, Self>) + 'static,
    ) -> AnyElement {
        let is_copied = copied_key == Some(id);
        div()
            .id(id)
            .cursor_pointer()
            .flex_shrink_0()
            .px(px(6.5))
            .py(px(2.0))
            .rounded(px(5.0))
            .bg(if is_copied {
                palette.accent_green_soft
            } else {
                palette.bg_control_secondary
            })
            .hover(|s| if is_copied { s } else { s.bg(palette.bg_hover) })
            .text_size(px(9.5))
            .line_height(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(if is_copied {
                palette.accent_green
            } else {
                palette.text_secondary
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                copy(this, cx);
            }))
            .child(if is_copied {
                format!("{} ✓", t!("preview.copied"))
            } else {
                label.to_owned()
            })
            .into_any_element()
    }

    fn render_clip_body(
        &self,
        params: HoverPreviewRenderParams<'_>,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let use_cmd = primary_modifier_is_command();
        match params.item.summary.kind {
            ClipKind::Image => self.render_image_clip_body(params, use_cmd, cx),
            ClipKind::Files => self.render_files_clip_body(params, use_cmd, cx),
            ClipKind::Text | ClipKind::RichText => self.render_text_subtype_body(params, cx),
        }
    }

    /// Renders the image preview body with its optional selectable OCR text pane.
    fn render_image_clip_body(
        &self,
        params: HoverPreviewRenderParams<'_>,
        use_cmd: bool,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let (w, h) = params.image_orig_dims;
        let palette = params.palette;
        let weak_copy = cx.weak_entity();
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .flex_1()
                    .min_h(px(88.0))
                    .w_full()
                    .rounded(px(9.0))
                    .bg(palette.bg_surface)
                    .p(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .child(if let Some(decoded) = params.image {
                        img(decoded.into_image_source())
                            .max_w_full()
                            .max_h_full()
                            .rounded(px(6.0))
                            .object_fit(ObjectFit::Contain)
                            .into_any_element()
                    } else {
                        div()
                            .font_family(mono_font_family())
                            .text_size(px(10.5))
                            .text_color(palette.text_muted)
                            .child(format!("PNG {w} × {h}"))
                            .into_any_element()
                    }),
            )
            .child(
                div()
                    .id("hover-img-ocr-scroll")
                    .w_full()
                    .flex_1()
                    .min_h(px(74.0))
                    .rounded(px(9.0))
                    .bg(palette.bg_surface)
                    .px(px(9.0))
                    .py(px(7.0))
                    .overflow_hidden()
                    .child(render_selectable_text_box(
                        "hover-img-ocr-selectable",
                        &self.selectable_text,
                        SelectableTextSpec {
                            font_px: 10.5,
                            line_px: 15.5,
                            font_family: ui_font_family().into(),
                            text_color: palette.text_primary,
                            primary_modifier_is_command: use_cmd,
                        },
                        Rc::new(move |sel, cx| {
                            let _ = weak_copy.update(cx, |this, cx| {
                                this.copy_text_with_feedback("hov-copy-ocr", sel, cx);
                            });
                        }),
                    )),
            )
            .into_any_element()
    }

    /// Renders the file list preview body with per-row copy/reveal actions and OCR pane.
    fn render_files_clip_body(
        &self,
        params: HoverPreviewRenderParams<'_>,
        use_cmd: bool,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let palette = params.palette;
        let has_ocr = !params.item.summary.ocr_text.trim().is_empty();
        let mut list = div()
            .id("hover-files-scroll")
            .w_full()
            .when(has_ocr, |el| el.flex_shrink_0().max_h(px(116.0)))
            .when(!has_ocr, |el| el.size_full())
            .rounded(px(9.0))
            .bg(palette.bg_surface)
            .p(px(6.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(4.0));
        for (idx, (path, exists)) in params.prep.file_entries.iter().enumerate() {
            let exists = *exists;
            let row_id = SharedString::from(format!("hov-file-{idx}"));
            let row_id_click = row_id.clone();
            let is_copied = params.copied_key == Some(row_id.as_ref());
            let path_copy = path.clone();
            let path_reveal = path.clone();
            let port = Rc::clone(&self.port);
            list = list.child(
                div()
                    .id(row_id)
                    .cursor_pointer()
                    .w_full()
                    .flex_shrink_0()
                    .rounded(px(6.0))
                    .bg(if is_copied {
                        palette.accent_green_soft
                    } else {
                        palette.bg_control_secondary
                    })
                    .hover(|s| if is_copied { s } else { s.bg(palette.bg_hover) })
                    .px(px(7.0))
                    .py(px(4.5))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.copy_text_with_feedback(row_id_click.clone(), path_copy.clone(), cx);
                    }))
                    .child(
                        div()
                            .size(px(5.5))
                            .rounded(px(999.0))
                            .flex_shrink_0()
                            .bg(if exists {
                                palette.accent_green
                            } else {
                                palette.text_muted
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(mono_font_family())
                            .text_size(px(10.5))
                            .line_height(px(14.0))
                            .text_color(if exists {
                                palette.text_primary
                            } else {
                                palette.text_muted
                            })
                            .truncate()
                            .child(path.clone()),
                    )
                    .when(is_copied, |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(9.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.accent_green)
                                .child("✓"),
                        )
                    })
                    .when(exists && !is_copied, |el| {
                        el.child(
                            div()
                                .id(SharedString::from(format!("hov-reveal-{idx}")))
                                .cursor_pointer()
                                .flex_shrink_0()
                                .px(px(5.5))
                                .py(px(1.5))
                                .rounded(px(4.0))
                                .bg(palette.bg_surface)
                                .hover(|s| {
                                    s.bg(palette.accent_blue_soft)
                                        .text_color(palette.accent_blue)
                                })
                                .text_size(px(9.0))
                                .line_height(px(12.0))
                                .text_color(palette.text_secondary)
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    let _ = port.reveal_file_in_os(&path_reveal);
                                })
                                .child(t!("preview.reveal_file").into_owned()),
                        )
                    }),
            );
        }
        if has_ocr {
            let weak_copy = cx.weak_entity();
            div()
                .size_full()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(list)
                .child(
                    div()
                        .id("hover-file-ocr-scroll")
                        .flex_1()
                        .min_h(px(72.0))
                        .w_full()
                        .rounded(px(9.0))
                        .bg(palette.bg_surface)
                        .px(px(9.0))
                        .py(px(7.0))
                        .overflow_hidden()
                        .child(render_selectable_text_box(
                            "hover-file-ocr-selectable",
                            &self.selectable_text,
                            SelectableTextSpec {
                                font_px: 10.5,
                                line_px: 15.5,
                                font_family: ui_font_family().into(),
                                text_color: palette.text_primary,
                                primary_modifier_is_command: use_cmd,
                            },
                            Rc::new(move |sel, cx| {
                                let _ = weak_copy.update(cx, |this, cx| {
                                    this.copy_text_with_feedback("hov-copy-ocr", sel, cx);
                                });
                            }),
                        )),
                )
                .into_any_element()
        } else {
            list.into_any_element()
        }
    }
}
