//! Right-pane smart preview island assembling precomputed content analysis,
//! semantic smart cards, type-specific preview bodies, and the responsive Action Dock.

mod action_dock;
mod header_footer;
pub mod media_file;
pub mod semantic_cards;
pub mod smart_cards;
pub mod text_code;

use std::ops::Range;
use std::path::Path;
use std::rc::Rc;

pub use cbx_content::format_bytes;
pub use cbx_content::parsers::{
    ColorFormats, JwtParts, SyntaxTokenKind, TimestampFormats, UrlParts, compute_color_formats,
    decode_base64_bytes, decode_base64_utf8, decode_jwt, format_unix_timestamp_with_offset,
    parse_url_parts, tokenize_syntax,
};
use cbx_content::{analyze_semantics, strip_tracking_params};
use cbx_domain::{ClipItem, ClipItemId, ClipKind, LayoutSpec, SemanticInsights, SmartSubtype};
use cbx_platform_shared::{PreviewableImageFile, probe_previewable_image_file};
use cbx_ui_primitives::{ThemePalette, mono_font_family, spx};
use gpui_kit::component::input::TextareaState;
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Entity, FontWeight, Pixels, Point, SharedString, Window, div, px};

use cbx_ui_core::image_registry::CachedGpuImage;
use cbx_ui_core::platform_bridge::ui_weight_bold;

pub(crate) use self::action_dock::estimate_text_action_dock_height_unscaled;
use self::action_dock::render_clean_action_bar;
use self::header_footer::render_clean_top_meta;
pub(crate) use self::media_file::{extract_file_paths_from_item, format_file_paths_for_copy};
use self::media_file::{render_file_image_main, render_files_main, render_image_main};
use self::semantic_cards::{
    render_base64_card, render_cron_card, render_masked_sensitive_body, render_otp_card,
    render_semantic_insights_strip, render_timestamp_card,
};
use self::smart_cards::{render_color_main, render_jwt_card, render_url_card};
pub use self::text_code::{build_query_highlights, tokens_to_highlights};
use self::text_code::{line_number_gutter_width, render_code_main, render_plain_text_main};

/// Maximum UTF-8 byte window loaded into UI preview widgets and `TextareaState` (`64 KiB`),
/// preventing multi-megabyte log or JSON clips from spiking UI memory while full lossless payloads
/// remain in SQLite for paste operations.
pub const MAX_PREVIEW_TEXT_BYTES: usize = 64 * 1024;

/// Returns a UTF-8 char-boundary-safe prefix slice capped at `max_bytes`, plus a flag indicating
/// whether truncation occurred.
pub fn slice_utf8_preview_window(input: &str, max_bytes: usize) -> (&str, bool) {
    if input.len() <= max_bytes {
        return (input, false);
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    (&input[..end], true)
}

/// Alias of [`slice_utf8_preview_window`] returning a UTF-8 char-boundary-safe prefix slice.
#[inline]
pub fn slice_utf8_preview_text(input: &str, max_bytes: usize) -> (&str, bool) {
    slice_utf8_preview_window(input, max_bytes)
}

/// Caps text loaded into read-only `TextareaState` widgets strictly to `MAX_PREVIEW_TEXT_BYTES`
/// (appending an ellipsis when truncated while keeping total byte length `<= 64 KiB`).
pub fn clamp_textarea_preview_text(input: &str) -> String {
    let (prefix, truncated) = slice_utf8_preview_text(input, MAX_PREVIEW_TEXT_BYTES);
    if !truncated {
        return prefix.to_owned();
    }
    let ellipsis = "…";
    let (tight, _) = slice_utf8_preview_text(
        prefix,
        MAX_PREVIEW_TEXT_BYTES.saturating_sub(ellipsis.len()),
    );
    let mut out = String::with_capacity(tight.len() + ellipsis.len());
    out.push_str(tight);
    out.push_str(ellipsis);
    out
}

/// Shared callback aliases for preview card interactive actions.
pub type WindowAction = Rc<dyn Fn(&mut Window, &mut App)>;
pub type ClipWindowAction = Rc<dyn Fn(ClipItemId, &mut Window, &mut App)>;
pub type AppAction = Rc<dyn Fn(&mut App)>;
pub type BoolAppAction = Rc<dyn Fn(bool, &mut App)>;
pub type FloatAppAction = Rc<dyn Fn(f32, &mut App)>;
pub type PointAppAction = Rc<dyn Fn(Point<Pixels>, &mut App)>;
pub type StringAction = Rc<dyn Fn(String)>;
pub type PreviewPasteAction = Rc<dyn Fn(ClipItemId, bool, &mut App)>;
pub type SnippetCopyAction = Rc<dyn Fn(SharedString, String, &mut App)>;
pub type SaveImageAction = Rc<dyn Fn(ClipItemId, &mut App)>;
pub type ToggleTopPinAction = Rc<dyn Fn(ClipItemId, bool, &mut App)>;

/// Actions emitted from interactive buttons inside the right preview pane.
#[derive(Clone)]
pub struct PreviewCallbacks {
    pub on_paste: PreviewPasteAction,
    pub on_copy_snippet: SnippetCopyAction,
    pub on_open_url: StringAction,
    pub on_reveal_file: StringAction,
    pub on_save_image: SaveImageAction,
    pub on_toggle_image_scale: AppAction,
    pub on_set_image_fit_mode: BoolAppAction,
    pub on_wheel_image_zoom: FloatAppAction,
    pub on_image_pan_start: PointAppAction,
    pub on_image_pan_move: PointAppAction,
    pub on_image_pan_end: AppAction,
    pub on_run_ocr: Rc<dyn Fn(ClipItemId)>,
    pub on_toggle_pin: Rc<dyn Fn(ClipItemId)>,
    pub on_toggle_top_pin: ToggleTopPinAction,
    pub on_pin_to_screen: Rc<dyn Fn(ClipItemId)>,
    pub on_jump_to_timeline: ClipWindowAction,
    pub on_edit_alias: WindowAction,
    pub on_edit_group: WindowAction,
    pub on_edit_content: WindowAction,
    pub on_restore_original: ClipWindowAction,
    pub on_open_external_editor: Rc<dyn Fn(ClipItemId)>,
    pub on_toggle_text_clean: AppAction,
    pub on_delete: SaveImageAction,
    pub on_toggle_reveal_sensitive: AppAction,
}

/// Precomputed heavy preview artifacts (JSON formatting/minification, JWT decoding, URL parsing,
/// color math, lexical token spans, filesystem `Path::exists()` checks, and header-only image file
/// probes) cached once when a clip item is selected so VSync animations and rapid hover frames
/// execute with zero disk I/O.
#[derive(Clone)]
pub struct PreparedPreview {
    pub item_id: ClipItemId,
    pub char_count: usize,
    pub line_count: usize,
    pub image_dims: (u64, u64),
    pub color_hex: String,
    pub color_formats: Option<ColorFormats>,
    pub file_entries: Vec<(String, bool)>,
    /// Single local image file a `Files` clip points at, previewed on the image canvas.
    pub file_image: Option<PreviewableImageFile>,
    pub url_clean: String,
    pub url_parts: Option<UrlParts>,
    pub url_truncated: String,
    pub timestamp_formats: Option<TimestampFormats>,
    pub jwt_parts: Option<JwtParts>,
    pub jwt_header_compact: String,
    pub jwt_header_tokens: Vec<(Range<usize>, SyntaxTokenKind)>,
    pub jwt_payload_vis: String,
    pub jwt_payload_tokens: Vec<(Range<usize>, SyntaxTokenKind)>,
    pub code_formatted: String,
    pub json_minified: Option<String>,
    pub code_visible: String,
    pub code_tokens: Vec<(Range<usize>, SyntaxTokenKind)>,
    pub code_total_lines: usize,
    pub code_line_numbers: String,
    pub code_gutter_width: f32,
    pub plain_truncated: String,
    pub base64_decoded_full: Option<String>,
    pub base64_decoded_truncated: String,
    pub base64_raw_truncated: String,
    pub source_window_title: Option<String>,
    pub semantic: SemanticInsights,
}

impl PreparedPreview {
    pub fn from_item(item: &ClipItem) -> Self {
        let meta: serde_json::Value =
            serde_json::from_str(&item.summary.meta_json).unwrap_or_default();
        let image_dims = (
            meta["width"].as_u64().unwrap_or(0),
            meta["height"].as_u64().unwrap_or(0),
        );
        let source_window_title = cbx_content::extract_source_window_title_from_meta(
            &item.summary.meta_json,
            item.summary.source_app_name.as_deref(),
        );
        let (char_count, line_count) =
            if matches!(item.summary.kind, ClipKind::Text | ClipKind::RichText)
                && item.summary.subtype != SmartSubtype::Color
            {
                (
                    item.full_text.chars().count(),
                    item.full_text.lines().count().max(1),
                )
            } else {
                (0, 1)
            };

        let mut prep = Self {
            item_id: item.summary.id,
            char_count,
            line_count,
            image_dims,
            color_hex: String::new(),
            color_formats: None,
            file_entries: Vec::new(),
            file_image: None,
            url_clean: String::new(),
            url_parts: None,
            url_truncated: String::new(),
            timestamp_formats: None,
            jwt_parts: None,
            jwt_header_compact: String::new(),
            jwt_header_tokens: Vec::new(),
            jwt_payload_vis: String::new(),
            jwt_payload_tokens: Vec::new(),
            code_formatted: String::new(),
            json_minified: None,
            code_visible: String::new(),
            code_tokens: Vec::new(),
            code_total_lines: 1,
            code_line_numbers: String::new(),
            code_gutter_width: 18.0,
            plain_truncated: String::new(),
            base64_decoded_full: None,
            base64_decoded_truncated: String::new(),
            base64_raw_truncated: String::new(),
            source_window_title,
            semantic: if matches!(item.summary.kind, ClipKind::Text | ClipKind::RichText) {
                analyze_semantics(&item.full_text)
            } else {
                SemanticInsights::default()
            },
        };

        match item.summary.kind {
            ClipKind::Image => {}
            ClipKind::Files => {
                let paths = extract_file_paths_from_item(item);
                prep.file_entries = paths
                    .into_iter()
                    .enumerate()
                    .map(|(idx, p)| {
                        let exists = probe_preview_file_entry_exists(idx, &p);
                        (p, exists)
                    })
                    .collect();
                prep.file_image = match prep.file_entries.as_slice() {
                    [(path, true)] => probe_previewable_image_file(Path::new(path)),
                    _ => None,
                };
                if let Some(file) = &prep.file_image {
                    prep.image_dims = (u64::from(file.width), u64::from(file.height));
                }
            }
            ClipKind::Text | ClipKind::RichText => match item.summary.subtype {
                SmartSubtype::Color => {
                    let hex_str = meta["color_hex"]
                        .as_str()
                        .unwrap_or(item.full_text.trim())
                        .to_owned();
                    prep.color_formats = Some(compute_color_formats(&hex_str));
                    prep.color_hex = hex_str;
                }
                SmartSubtype::Url => {
                    let raw_url = item.full_text.trim();
                    prep.url_clean = strip_tracking_params(raw_url);
                    prep.url_parts = Some(parse_url_parts(raw_url));
                    prep.url_truncated = truncate_preview_block(raw_url, 80, 8_000);
                }
                SmartSubtype::Jwt => {
                    let decoded = decode_jwt(item.full_text.trim());
                    prep.jwt_header_compact = decoded.header.replace('\n', " ");
                    prep.jwt_header_tokens = tokenize_syntax(&prep.jwt_header_compact, true);
                    prep.jwt_payload_vis = truncate_preview_block(&decoded.payload, 200, 16_000);
                    prep.jwt_payload_tokens = tokenize_syntax(&prep.jwt_payload_vis, true);
                    prep.jwt_parts = Some(decoded);
                }
                SmartSubtype::Timestamp => {
                    let offset = cbx_ui_core::platform_bridge::global_platform_bundle()
                        .system
                        .local_utc_offset_seconds();
                    prep.timestamp_formats = Some(format_unix_timestamp_with_offset(
                        item.full_text.trim(),
                        offset,
                    ));
                }
                SmartSubtype::Base64 => {
                    let raw = item.full_text.trim();
                    let decoded_opt = if raw.len() <= MAX_PREVIEW_TEXT_BYTES * 2 {
                        decode_base64_utf8(raw)
                    } else {
                        None
                    };
                    let decoded_display =
                        decoded_opt.as_deref().unwrap_or("<binary base64 payload>");
                    prep.base64_decoded_truncated =
                        truncate_preview_block(decoded_display, 200, 16_000);
                    prep.base64_decoded_full = decoded_opt;
                    prep.base64_raw_truncated = truncate_preview_block(raw, 4, 600);
                }
                SmartSubtype::Json | SmartSubtype::Code => {
                    let is_json = item.summary.subtype == SmartSubtype::Json;
                    let total_lines = if item.full_text.is_empty() {
                        1
                    } else {
                        item.full_text
                            .as_bytes()
                            .iter()
                            .filter(|&&b| b == b'\n')
                            .count()
                            + 1
                    };
                    let formatted = if item.full_text.len() <= MAX_PREVIEW_TEXT_BYTES {
                        if is_json {
                            match serde_json::from_str::<serde_json::Value>(item.full_text.trim()) {
                                Ok(val) => {
                                    prep.json_minified = serde_json::to_string(&val).ok();
                                    let pretty = serde_json::to_string_pretty(&val)
                                        .unwrap_or_else(|_| item.full_text.clone());
                                    clamp_textarea_preview_text(&pretty)
                                }
                                Err(_) => item.full_text.clone(),
                            }
                        } else {
                            item.full_text.clone()
                        }
                    } else {
                        clamp_textarea_preview_text(&item.full_text)
                    };
                    let visible = truncate_preview_block(&formatted, 400, 32_000);
                    let vis_lines = visible.lines().count().max(1);
                    prep.code_gutter_width = line_number_gutter_width(vis_lines);
                    prep.code_line_numbers = (1..=vis_lines)
                        .map(|n| n.to_string())
                        .collect::<Vec<_>>()
                        .join("\n");
                    prep.code_total_lines = if item.full_text.len() <= MAX_PREVIEW_TEXT_BYTES {
                        formatted.lines().count().max(1)
                    } else {
                        total_lines
                    };
                    prep.code_tokens = tokenize_syntax(&visible, is_json);
                    prep.code_visible = visible;
                    prep.code_formatted = formatted;
                }
                SmartSubtype::Plain => {
                    let (windowed, _) =
                        slice_utf8_preview_window(&item.full_text, MAX_PREVIEW_TEXT_BYTES);
                    prep.plain_truncated = truncate_preview_block(windowed, 500, 24_000);
                }
            },
        }
        prep
    }
}

/// Bundled render inputs keeping `render_preview_card` clean without excessive arguments.
pub struct PreviewRenderProps<'a> {
    pub item: Option<&'a ClipItem>,
    pub prepared: Option<&'a PreparedPreview>,
    pub has_items: bool,
    pub image_preview: Option<CachedGpuImage>,
    pub image_actual_size: bool,
    pub image_zoom_factor: f32,
    pub image_pan: (f32, f32),
    pub image_panning: bool,
    pub group_name: Option<&'a str>,
    pub copied_badge: Option<&'a str>,
    pub native_ocr_tag: &'a str,
    pub ocr_engine_available: bool,
    pub ocr_running: bool,
    pub search_query: &'a str,
    pub ui_scale: f32,
    pub right_pane_width: f32,
    pub selectable_textarea: Option<&'a Entity<TextareaState>>,
    pub selected_snippet: Option<String>,
    pub mask_sensitive: bool,
    pub reveal_sensitive: bool,
    pub show_jump_to_timeline: bool,
    pub custom_bottom_dock: Option<AnyElement>,
}

/// Renders the right-side preview island (`bg_surface`, radius `12px`, `p=[12,14,12,14]`, `gap=10`).
pub fn render_preview_card(
    mut props: PreviewRenderProps<'_>,
    palette: &ThemePalette,
    callbacks: &PreviewCallbacks,
) -> AnyElement {
    let ui_scale = props.ui_scale;
    let custom_bottom_dock = props.custom_bottom_dock.take();
    let Some(item) = props.item else {
        let (title_text, hint_text) = if props.has_items {
            (
                cbx_config::t!("preview.idle_title").to_string(),
                cbx_config::t!("preview.idle_hint").to_string(),
            )
        } else {
            (
                cbx_config::t!("search.empty_title").to_string(),
                cbx_config::t!("search.empty_hint").to_string(),
            )
        };
        let empty_center = div()
            .flex_1()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(spx(ui_scale, 6.0)))
            .px(px(spx(ui_scale, 24.0)))
            .child(
                div()
                    .size(px(spx(ui_scale, 36.0)))
                    .rounded(px(spx(ui_scale, 10.0)))
                    .bg(palette.accent_blue_soft)
                    .flex()
                    .items_center()
                    .justify_center()
                    .font_family(mono_font_family())
                    .text_size(px(spx(ui_scale, 13.0)))
                    .font_weight(FontWeight::BOLD)
                    .text_color(palette.accent_blue)
                    .child("CX"),
            )
            .child(
                div()
                    .text_size(px(spx(ui_scale, 13.0)))
                    .font_weight(ui_weight_bold())
                    .text_color(palette.text_primary)
                    .child(title_text),
            )
            .child(
                div()
                    .text_size(px(spx(ui_scale, 11.0)))
                    .text_color(palette.text_muted)
                    .text_center()
                    .child(hint_text),
            );
        return if let Some(dock) = custom_bottom_dock {
            div()
                .size_full()
                .rounded(px(spx(ui_scale, LayoutSpec::RIGHT_SURFACE_RADIUS)))
                .bg(palette.bg_surface)
                .overflow_hidden()
                .pt(px(spx(ui_scale, 12.0)))
                .px(px(spx(ui_scale, 14.0)))
                .pb(px(spx(ui_scale, 12.0)))
                .flex()
                .flex_col()
                .gap(px(spx(ui_scale, 10.0)))
                .child(empty_center)
                .child(dock)
                .into_any_element()
        } else {
            div()
                .size_full()
                .rounded(px(spx(ui_scale, LayoutSpec::RIGHT_SURFACE_RADIUS)))
                .bg(palette.bg_surface)
                .flex()
                .flex_col()
                .child(empty_center)
                .into_any_element()
        };
    };

    let fallback_prep;
    let prep = if let Some(p) = props.prepared.filter(|p| p.item_id == item.summary.id) {
        p
    } else {
        fallback_prep = PreparedPreview::from_item(item);
        &fallback_prep
    };

    let is_dedicated_cron_card = item.summary.subtype == SmartSubtype::Plain
        && prep.semantic.cron.is_some()
        && prep.line_count <= 2;
    let is_dedicated_otp_card = item.summary.subtype == SmartSubtype::Plain
        && prep.semantic.otp_code.is_some()
        && prep.char_count <= 160;

    let is_masked_sensitive = props.mask_sensitive
        && !props.reveal_sensitive
        && prep.semantic.sensitive.is_some()
        && item.summary.subtype != SmartSubtype::Jwt;

    let top_meta = render_clean_top_meta(item, prep, &props, palette, callbacks);
    let semantic_strip = render_semantic_insights_strip(
        item.summary.subtype,
        is_dedicated_cron_card,
        is_dedicated_otp_card,
        prep,
        props.copied_badge,
        props.mask_sensitive,
        props.reveal_sensitive,
        ui_scale,
        palette,
        callbacks,
    );

    let main_body = if is_masked_sensitive && let Some(sensitive) = prep.semantic.sensitive.as_ref()
    {
        render_masked_sensitive_body(sensitive, ui_scale, palette, callbacks)
    } else if is_dedicated_cron_card && let Some(cron) = prep.semantic.cron.as_ref() {
        render_cron_card(
            cron,
            props.copied_badge,
            ui_scale,
            palette,
            &callbacks.on_copy_snippet,
        )
    } else if is_dedicated_otp_card && let Some(otp) = prep.semantic.otp_code.as_deref() {
        render_otp_card(
            otp,
            &prep.plain_truncated,
            props.copied_badge,
            ui_scale,
            palette,
            &callbacks.on_copy_snippet,
        )
    } else {
        render_main_section(item, prep, &props, palette, callbacks)
    };

    let bottom_actions = custom_bottom_dock
        .unwrap_or_else(|| render_clean_action_bar(item, prep, &props, palette, callbacks));
    div()
        .size_full()
        .rounded(px(spx(ui_scale, LayoutSpec::RIGHT_SURFACE_RADIUS)))
        .bg(palette.bg_surface)
        .overflow_hidden()
        .pt(px(spx(ui_scale, 12.0)))
        .px(px(spx(ui_scale, 14.0)))
        .pb(px(spx(ui_scale, 12.0)))
        .flex()
        .flex_col()
        .gap(px(spx(ui_scale, 10.0)))
        .child(top_meta)
        .when_some(semantic_strip, |el, strip| el.child(strip))
        .child(
            div()
                .flex_1()
                .w_full()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .child(main_body),
        )
        .child(bottom_actions)
        .into_any_element()
}

fn render_main_section(
    item: &ClipItem,
    prep: &PreparedPreview,
    props: &PreviewRenderProps<'_>,
    palette: &ThemePalette,
    callbacks: &PreviewCallbacks,
) -> AnyElement {
    let copied_badge = props.copied_badge;
    let ui_scale = props.ui_scale;
    let selectable_textarea = props.selectable_textarea;
    match item.summary.kind {
        ClipKind::Image => render_image_main(item, prep, props, palette, callbacks),
        ClipKind::Files if prep.file_image.is_some() => {
            render_file_image_main(item, prep, props, palette, callbacks)
        }
        ClipKind::Files => render_files_main(prep, copied_badge, ui_scale, palette, callbacks),
        ClipKind::Text | ClipKind::RichText => match item.summary.subtype {
            SmartSubtype::Color => render_color_main(
                item.summary.id,
                prep,
                copied_badge,
                ui_scale,
                palette,
                callbacks,
            ),
            SmartSubtype::Url => render_url_card(
                item,
                prep,
                copied_badge,
                props.mask_sensitive && !props.reveal_sensitive,
                ui_scale,
                palette,
                &callbacks.on_copy_snippet,
            ),
            SmartSubtype::Jwt => render_jwt_card(
                prep,
                copied_badge,
                props.mask_sensitive && !props.reveal_sensitive,
                ui_scale,
                palette,
                callbacks,
            ),
            SmartSubtype::Timestamp => render_timestamp_card(
                item,
                prep,
                copied_badge,
                ui_scale,
                palette,
                &callbacks.on_copy_snippet,
            ),
            SmartSubtype::Base64 => render_base64_card(
                prep,
                props.image_preview.clone(),
                copied_badge,
                ui_scale,
                palette,
                &callbacks.on_copy_snippet,
            ),
            SmartSubtype::Json | SmartSubtype::Code => render_code_main(
                item,
                prep,
                selectable_textarea,
                ui_scale,
                palette,
                callbacks,
            ),
            SmartSubtype::Plain => render_plain_text_main(item, prep, props, palette, callbacks),
        },
    }
}

pub(crate) fn truncate_preview_block(input: &str, max_lines: usize, max_chars: usize) -> String {
    let (windowed, byte_capped) = slice_utf8_preview_window(input, MAX_PREVIEW_TEXT_BYTES);
    let mut lines = Vec::new();
    let mut more_lines = false;
    for (idx, line) in windowed.lines().enumerate() {
        if idx >= max_lines {
            more_lines = true;
            break;
        }
        lines.push(line);
    }
    if more_lines || byte_capped {
        lines.push("...");
    }
    let out = lines.join("\n");
    if out.chars().count() > max_chars {
        let mut s: String = out.chars().take(max_chars).collect();
        s.push('…');
        return clamp_textarea_preview_text(&s);
    }
    clamp_textarea_preview_text(&out)
}

/// Checks local file existence for the first 128 preview entries while bypassing synchronous
/// SMB/UNC network probes so selecting an offline NAS history entry never stalls the UI thread.
fn probe_preview_file_entry_exists(idx: usize, raw_path: &str) -> bool {
    idx < 128
        && (cbx_platform_shared::is_network_unc_path(raw_path) || Path::new(raw_path).exists())
}

#[cfg(test)]
mod tests {
    use cbx_domain::ClipSummary;

    use super::*;

    #[test]
    fn prepared_preview_caches_json_color_and_url_artifacts() {
        let json_item = ClipItem {
            summary: ClipSummary {
                id: ClipItemId(7),
                kind: ClipKind::Text,
                subtype: SmartSubtype::Json,
                content_hash: "h".to_owned(),
                preview_text: "{\"a\":1}".to_owned(),
                alias: String::new(),
                ocr_text: String::new(),
                source_app_name: None,
                byte_size: 7,
                is_favorite: false,
                pin_order: None,
                group_id: None,
                created_at_ms: 0,
                updated_at_ms: 0,
                use_count: 1,
                thumb_ref: None,
                detected_lang: Some("json".to_owned()),
                meta_json: "{}".to_owned(),
                sync_uuid: String::new(),
                derived_text: None,
                has_native_formats: false,
                tags: Vec::new(),
                match_snippet: None,
            },
            full_text: "{ \"a\" : 1 , \"b\" : 2 }".to_owned(),
            formats: Vec::new(),
        };
        let prep_json = PreparedPreview::from_item(&json_item);
        assert_eq!(prep_json.item_id, ClipItemId(7));
        assert_eq!(prep_json.code_total_lines, 4);
        assert_eq!(prep_json.code_line_numbers, "1\n2\n3\n4");
        assert_eq!(
            prep_json.json_minified.as_deref(),
            Some("{\"a\":1,\"b\":2}")
        );

        let mut url_item = json_item;
        url_item.summary.id = ClipItemId(8);
        url_item.summary.subtype = SmartSubtype::Url;
        url_item.full_text = "https://example.com/path?utm_source=x&key=val".to_owned();
        let prep_url = PreparedPreview::from_item(&url_item);
        assert_eq!(prep_url.url_clean, "https://example.com/path?key=val");
        assert_eq!(
            prep_url.url_parts.as_ref().map(|p| p.host.as_str()),
            Some("example.com")
        );
    }

    #[test]
    fn large_text_and_code_previews_cap_at_64kb_utf8_boundary() {
        let huge_cjk = "剪贴板超大日志测试内容\n".repeat(3600);
        assert!(huge_cjk.len() > MAX_PREVIEW_TEXT_BYTES);

        let (sliced, truncated) = slice_utf8_preview_window(&huge_cjk, MAX_PREVIEW_TEXT_BYTES);
        assert!(truncated);
        assert!(sliced.len() <= MAX_PREVIEW_TEXT_BYTES);
        assert!(huge_cjk.is_char_boundary(sliced.len()));

        let clamped = clamp_textarea_preview_text(&huge_cjk);
        assert!(clamped.len() <= MAX_PREVIEW_TEXT_BYTES);
        assert!(clamped.ends_with('…'));

        let big_code_item = ClipItem {
            summary: ClipSummary {
                id: ClipItemId(99),
                kind: ClipKind::Text,
                subtype: SmartSubtype::Code,
                content_hash: "big".to_owned(),
                preview_text: "log".to_owned(),
                alias: String::new(),
                ocr_text: String::new(),
                source_app_name: None,
                byte_size: huge_cjk.len() as u64,
                is_favorite: false,
                pin_order: None,
                group_id: None,
                created_at_ms: 0,
                updated_at_ms: 0,
                use_count: 1,
                thumb_ref: None,
                detected_lang: Some("log".to_owned()),
                meta_json: "{}".to_owned(),
                sync_uuid: String::new(),
                derived_text: None,
                has_native_formats: false,
                tags: Vec::new(),
                match_snippet: None,
            },
            full_text: huge_cjk,
            formats: Vec::new(),
        };
        let prep = PreparedPreview::from_item(&big_code_item);
        assert!(prep.code_formatted.len() <= MAX_PREVIEW_TEXT_BYTES);
        assert!(prep.code_visible.len() <= MAX_PREVIEW_TEXT_BYTES);
        assert!(prep.code_total_lines >= 3600);
    }

    #[test]
    fn prepared_preview_populates_semantic_insights_for_cron_url_otp_and_secrets() {
        let make_item = |text: &str, subtype: SmartSubtype| ClipItem {
            summary: ClipSummary {
                id: ClipItemId(101),
                kind: ClipKind::Text,
                subtype,
                content_hash: "sem".to_owned(),
                preview_text: text.to_owned(),
                alias: String::new(),
                ocr_text: String::new(),
                source_app_name: None,
                byte_size: text.len() as u64,
                is_favorite: false,
                pin_order: None,
                group_id: None,
                created_at_ms: 0,
                updated_at_ms: 0,
                use_count: 1,
                thumb_ref: None,
                detected_lang: None,
                meta_json: "{}".to_owned(),
                sync_uuid: String::new(),
                derived_text: None,
                has_native_formats: false,
                tags: Vec::new(),
                match_snippet: None,
            },
            full_text: text.to_owned(),
            formats: Vec::new(),
        };

        let cron_prep = PreparedPreview::from_item(&make_item("0 9 * * 1-5", SmartSubtype::Plain));
        assert!(cron_prep.semantic.cron.is_some());

        let url_prep = PreparedPreview::from_item(&make_item(
            "https://example.com/p?utm_source=x&fbclid=1&id=42",
            SmartSubtype::Url,
        ));
        assert_eq!(
            url_prep.semantic.cleaned_url.as_deref(),
            Some("https://example.com/p?id=42")
        );
        assert_eq!(url_prep.semantic.stripped_tracking_params.len(), 2);

        let otp_prep = PreparedPreview::from_item(&make_item("482910", SmartSubtype::Plain));
        assert_eq!(otp_prep.semantic.otp_code.as_deref(), Some("482910"));

        let secret_prep = PreparedPreview::from_item(&make_item(
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            SmartSubtype::Plain,
        ));
        assert!(secret_prep.semantic.sensitive.is_some());
    }

    #[test]
    fn prepared_preview_probes_single_local_image_file_for_the_image_canvas() {
        let dir =
            std::env::temp_dir().join(format!("cbx-app-file-image-prep-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let png = include_bytes!("../../../../assets/brand/tray_icon_64.png");
        let shot = dir.join("shot.png");
        let second = dir.join("second.png");
        let notes = dir.join("notes.txt");
        assert!(std::fs::write(&shot, png).is_ok());
        assert!(std::fs::write(&second, png).is_ok());
        assert!(std::fs::write(&notes, b"plain text").is_ok());

        let files_item = |paths: &[&Path]| {
            let paths: Vec<String> = paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            ClipItem {
                summary: ClipSummary {
                    id: ClipItemId(301),
                    kind: ClipKind::Files,
                    subtype: SmartSubtype::Plain,
                    content_hash: "files".to_owned(),
                    preview_text: paths.join("\n"),
                    alias: String::new(),
                    ocr_text: String::new(),
                    source_app_name: None,
                    byte_size: 0,
                    is_favorite: false,
                    pin_order: None,
                    group_id: None,
                    created_at_ms: 0,
                    updated_at_ms: 0,
                    use_count: 1,
                    thumb_ref: None,
                    detected_lang: None,
                    meta_json: serde_json::json!({ "paths": paths }).to_string(),
                    sync_uuid: String::new(),
                    derived_text: None,
                    has_native_formats: false,
                    tags: Vec::new(),
                    match_snippet: None,
                },
                full_text: paths.join("\n"),
                formats: Vec::new(),
            }
        };

        let single = PreparedPreview::from_item(&files_item(&[&shot]));
        assert_eq!(
            single
                .file_image
                .as_ref()
                .map(|f| (f.width, f.height, f.byte_len)),
            Some((64, 64, png.len() as u64))
        );
        assert_eq!(single.image_dims, (64, 64));

        let several = PreparedPreview::from_item(&files_item(&[&shot, &second]));
        assert!(several.file_image.is_none());
        assert_eq!(several.image_dims, (0, 0));
        assert!(
            PreparedPreview::from_item(&files_item(&[&notes]))
                .file_image
                .is_none()
        );
        assert!(
            PreparedPreview::from_item(&files_item(&[&dir.join("gone.png")]))
                .file_image
                .is_none()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_file_entry_probe_skips_blocking_exists_on_unc_shares() {
        assert!(probe_preview_file_entry_exists(
            0,
            r"\\nas-offline\design\banner.png"
        ));
        assert!(probe_preview_file_entry_exists(
            0,
            r"\\?\UNC\nas-offline\design\banner.png"
        ));
        assert!(!probe_preview_file_entry_exists(
            128,
            r"\\nas-offline\design\banner.png"
        ));
        assert!(!probe_preview_file_entry_exists(
            0,
            r"C:\nonexistent_cbx_unit_test_dir_998877\missing.txt"
        ));
    }
}
