//! Adaptive card geometry, `160px` aspect-ratio image hover sizing, scroll-wheel zoom scaling
//! with independent image/non-image step resolution, CJK line-wrapping estimation, and
//! selectable-text extraction for the pooled slim-mode hover preview popup.

use cbx_domain::{AppConfig, ClipKind, SmartSubtype};
pub use cbx_shell_fsm::HOVER_CARD_GAP;

use cbx_ui_history::HoverPreviewContent;
use cbx_ui_history::preview::clamp_textarea_preview_text;

/// Fixed outer visual canvas width of the pooled hover preview window (`480px`), providing
/// transparent hit-test-passthrough headroom for scroll-wheel enlarged cards.
pub const HOVER_POPUP_CANVAS_WIDTH: f32 = 480.0;

/// Fixed outer visual canvas height of the pooled hover preview window (`520px`).
pub const HOVER_POPUP_CANVAS_HEIGHT: f32 = 520.0;

/// Minimum discrete scroll-wheel zoom step (`-2` -> `84%`).
pub const HOVER_ZOOM_STEP_MIN: i32 = AppConfig::HOVER_ZOOM_STEP_MIN;

/// Maximum discrete scroll-wheel zoom step (`+5` -> `140%` typography/width + expanded height).
pub const HOVER_ZOOM_STEP_MAX: i32 = AppConfig::HOVER_ZOOM_STEP_MAX;

/// Fixed default outer height of the compact borderless image hover card (`160px`).
pub const HOVER_IMG_DEFAULT_HEIGHT: f32 = 160.0;

/// Minimum outer width of the compact borderless image hover card (`96px` for tall portrait images).
pub const HOVER_IMG_MIN_WIDTH: f32 = 96.0;

/// Maximum outer width of the compact borderless image hover card (`320px`, aligned with text cards).
pub const HOVER_IMG_MAX_WIDTH: f32 = 320.0;

/// Maximum height constant retained for enlarged custom-height image hover cards.
pub const HOVER_IMG_MAX_HEIGHT: f32 = 420.0;

/// Minimum side fallback retained for degenerate image dimensions.
pub const HOVER_IMG_MIN_SIDE: f32 = HOVER_IMG_MIN_WIDTH;

/// Outer corner radius of structured smart hover preview cards (`14px`).
pub const HOVER_CARD_RADIUS: f32 = 14.0;

/// Outer corner radius of the compact borderless image hover card (`10px`).
pub const HOVER_IMAGE_CARD_RADIUS: f32 = 10.0;

/// Inner image slot corner radius inside the compact image hover card (`7px`).
pub const HOVER_IMAGE_INNER_RADIUS: f32 = 7.0;

/// Uniform frame padding around the image inside the compact image hover card (`6px`).
pub const HOVER_IMAGE_CARD_PADDING: f32 = 6.0;

/// Height threshold at which a wheel-enlarged image card with OCR text expands into split view.
const HOVER_IMG_OCR_SPLIT_MIN_HEIGHT: f32 = 200.0;

/// Returns `true` when `content` represents an image clip that tracks its own hover zoom step
/// independently from text, file, color, URL, code, and vault preview cards.
pub fn hover_content_is_image(content: &HoverPreviewContent) -> bool {
    matches!(
        content,
        HoverPreviewContent::Clip { item, .. } if item.summary.kind == ClipKind::Image
    )
}

/// Resolves the clamped persisted scroll-wheel zoom step for `content` from separate image and
/// non-image preferences so resizing image hover cards never alters text card geometry and vice versa.
pub fn resolve_hover_zoom_steps_for_content(
    content: &HoverPreviewContent,
    image_zoom_steps: i32,
    text_zoom_steps: i32,
) -> i32 {
    if hover_content_is_image(content) {
        clamp_hover_zoom_steps(image_zoom_steps)
    } else {
        clamp_hover_zoom_steps(text_zoom_steps)
    }
}

/// Logical dimensions and frame styling mode of the active preview card inside the pooled canvas.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HoverCardGeometry {
    pub card_w: f32,
    pub card_h: f32,
    pub card_radius: f32,
    pub compact_image: bool,
}

impl HoverCardGeometry {
    pub const fn structured(card_w: f32, card_h: f32) -> Self {
        Self {
            card_w,
            card_h,
            card_radius: HOVER_CARD_RADIUS,
            compact_image: false,
        }
    }

    pub const fn compact_image(card_w: f32, card_h: f32) -> Self {
        Self {
            card_w,
            card_h,
            card_radius: HOVER_IMAGE_CARD_RADIUS,
            compact_image: true,
        }
    }
}

/// Complete render specification passed to `HoverPreviewPopupView`.
#[derive(Clone)]
pub struct HoverPreviewSpec {
    pub content: HoverPreviewContent,
    pub geometry: HoverCardGeometry,
    pub opened_on_left: bool,
    pub anchor_row_center_y: i32,
}

/// Estimates visual wrapped line count for mixed CJK/ASCII text inside a line budget measured
/// in full-width CJK character units.
fn estimate_hover_wrapped_lines(text: &str, max_units_per_line: f32) -> usize {
    let budget = max_units_per_line.max(8.0);
    let mut total_lines: usize = 0;

    for raw_line in text.split('\n') {
        let trimmed = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if trimmed.is_empty() {
            total_lines += 1;
            continue;
        }
        let mut units = 0.0_f32;
        for ch in trimmed.chars() {
            units += if ch == '\t' {
                2.0
            } else if ch.is_ascii() {
                0.58
            } else {
                1.0
            };
        }
        total_lines += ((units / budget).ceil() as usize).max(1);
    }

    total_lines.max(1)
}

/// Clamps a discrete scroll-wheel zoom step into `[HOVER_ZOOM_STEP_MIN, HOVER_ZOOM_STEP_MAX]`.
pub fn clamp_hover_zoom_steps(steps: i32) -> i32 {
    steps.clamp(HOVER_ZOOM_STEP_MIN, HOVER_ZOOM_STEP_MAX)
}

/// Returns the proportional UI typography/chrome scale factor (`0.84..=1.38`) for `zoom_steps`.
pub fn hover_zoom_ui_scale(zoom_steps: i32) -> f32 {
    let s = clamp_hover_zoom_steps(zoom_steps);
    if s <= 0 {
        1.0 + s as f32 * 0.08
    } else {
        (1.0 + s as f32 * 0.08).min(1.38)
    }
}

/// Combines global `AppConfig::ui_scale_factor()` with per-card scroll-wheel `zoom_steps`
/// into the effective hover preview typography/layout scale clamped into `[0.72, 1.95]`.
pub fn effective_hover_ui_scale(global_ui_scale: f32, zoom_steps: i32) -> f32 {
    let base = if global_ui_scale.is_finite() && global_ui_scale > 0.0 {
        global_ui_scale.clamp(0.75, 1.6)
    } else {
        1.0
    };
    (base * hover_zoom_ui_scale(zoom_steps)).clamp(0.72, 1.95)
}

/// Returns the user-facing zoom percentage (`84%..=150%`) displayed in the header reset pill.
pub fn hover_zoom_percent(zoom_steps: i32) -> u32 {
    let s = clamp_hover_zoom_steps(zoom_steps);
    (100_i32 + s * 10).max(50) as u32
}

/// Computes adaptive card dimensions combining global `global_ui_scale` (`AppConfig::ui_scale_factor`)
/// and scroll-wheel `zoom_steps`, bounded cleanly within the pooled hover popup canvas.
pub fn compute_spec_geometry_for_scale(
    content: &HoverPreviewContent,
    global_ui_scale: f32,
    zoom_steps: i32,
) -> HoverCardGeometry {
    let g = compute_spec_geometry_with_zoom(content, zoom_steps);
    let scale = if global_ui_scale.is_finite() && global_ui_scale > 0.0 {
        global_ui_scale.clamp(0.75, 1.6)
    } else {
        1.0
    };
    if (scale - 1.0).abs() <= 0.005 {
        return g;
    }
    let min_w = if g.compact_image { 44.0 } else { 210.0 };
    let min_h = if g.compact_image { 56.0 } else { 88.0 };
    HoverCardGeometry {
        card_w: (g.card_w * scale)
            .round()
            .clamp(min_w, HOVER_POPUP_CANVAS_WIDTH - 8.0),
        card_h: (g.card_h * scale)
            .round()
            .clamp(min_h, HOVER_POPUP_CANVAS_HEIGHT - 12.0),
        card_radius: (g.card_radius * scale.clamp(0.85, 1.25)).round(),
        compact_image: g.compact_image,
    }
}

/// Computes adaptive card dimensions scaled smoothly by `zoom_steps` across every clipboard
/// and vault hover preview card subtype.
pub fn compute_spec_geometry_with_zoom(
    content: &HoverPreviewContent,
    zoom_steps: i32,
) -> HoverCardGeometry {
    let steps = clamp_hover_zoom_steps(zoom_steps);
    let base = compute_spec_geometry(content);
    if steps == 0 {
        return base;
    }

    if let HoverPreviewContent::Clip {
        item,
        image_orig_dims,
        ..
    } = content
        && item.summary.kind == ClipKind::Image
    {
        let target_h = match steps {
            i32::MIN..=-2 => 96.0,
            -1 => 124.0,
            0 => HOVER_IMG_DEFAULT_HEIGHT,
            1 => 204.0,
            2 => 252.0,
            3 => 304.0,
            4 => 360.0,
            _ => HOVER_IMG_MAX_HEIGHT,
        };
        let has_ocr = !item.summary.ocr_text.trim().is_empty();
        if has_ocr && target_h >= HOVER_IMG_OCR_SPLIT_MIN_HEIGHT {
            let ui_s = hover_zoom_ui_scale(steps);
            let split_w = (332.0 * ui_s)
                .round()
                .clamp(320.0, HOVER_POPUP_CANVAS_WIDTH - 8.0);
            return HoverCardGeometry::structured(
                split_w,
                target_h.min(HOVER_POPUP_CANVAS_HEIGHT - 12.0),
            );
        }
        let (orig_w, orig_h) = *image_orig_dims;
        let aspect = if orig_w > 0 && orig_h > 0 {
            (orig_w as f32 / orig_h as f32).clamp(0.28, 4.2)
        } else {
            1.4
        };
        let max_img_w = if steps > 0 {
            HOVER_POPUP_CANVAS_WIDTH - 12.0
        } else {
            HOVER_IMG_MAX_WIDTH
        };
        let min_img_w = if steps < 0 { 64.0 } else { HOVER_IMG_MIN_WIDTH };
        let scaled_w = (target_h * aspect).round().clamp(min_img_w, max_img_w);
        return HoverCardGeometry::compact_image(scaled_w, target_h);
    }

    let ui_s = hover_zoom_ui_scale(steps);
    let scaled_w = (base.card_w * ui_s)
        .round()
        .clamp(228.0, HOVER_POPUP_CANVAS_WIDTH - 8.0);

    let expandable_lines = match content {
        HoverPreviewContent::Clip { item, image, .. } => match item.summary.kind {
            ClipKind::Files => true,
            ClipKind::Image => false,
            ClipKind::Text | ClipKind::RichText => match item.summary.subtype {
                SmartSubtype::Color | SmartSubtype::Timestamp => false,
                SmartSubtype::Base64 => image.is_none(),
                SmartSubtype::Plain
                | SmartSubtype::Code
                | SmartSubtype::Json
                | SmartSubtype::Url
                | SmartSubtype::Jwt => true,
            },
        },
        HoverPreviewContent::Vault(_) => false,
    };

    let extra_h = if expandable_lines && steps > 0 {
        steps as f32 * 22.0
    } else {
        0.0
    };
    let min_h = if steps < 0 { 88.0 } else { 104.0 };
    let scaled_h = (base.card_h * ui_s + extra_h)
        .round()
        .clamp(min_h, HOVER_POPUP_CANVAS_HEIGHT - 12.0);

    HoverCardGeometry {
        card_w: scaled_w,
        card_h: scaled_h,
        card_radius: (base.card_radius * ui_s.clamp(0.90, 1.15)).round(),
        compact_image: base.compact_image,
    }
}

/// Computes `160px` fixed-height, aspect-ratio-adaptive dimensions for compact image hover cards
/// (`16:9` -> `284x160`, `1:1` -> `160x160`, `9:16` -> `96x160`, clamped within `[96, 320]`).
pub fn compute_hover_image_geometry(orig_w: u32, orig_h: u32) -> HoverCardGeometry {
    if orig_w == 0 || orig_h == 0 {
        return HoverCardGeometry::compact_image(224.0, HOVER_IMG_DEFAULT_HEIGHT);
    }
    let aspect = orig_w as f32 / orig_h as f32;
    let fitted_w = (HOVER_IMG_DEFAULT_HEIGHT * aspect)
        .round()
        .clamp(HOVER_IMG_MIN_WIDTH, HOVER_IMG_MAX_WIDTH);
    HoverCardGeometry::compact_image(fitted_w, HOVER_IMG_DEFAULT_HEIGHT)
}

/// Computes default adaptive card dimensions for any clipboard item or unlocked vault row metadata.
pub fn compute_spec_geometry(content: &HoverPreviewContent) -> HoverCardGeometry {
    match content {
        HoverPreviewContent::Clip {
            item,
            prepared,
            image,
            image_orig_dims,
        } => {
            let source_title_extra = if prepared.source_window_title.is_some() {
                18.0
            } else {
                0.0
            };
            match item.summary.kind {
                ClipKind::Image => {
                    let (w, h) = *image_orig_dims;
                    compute_hover_image_geometry(w, h)
                }
                ClipKind::Files => {
                    let rows = prepared.file_entries.len().clamp(1, 5) as f32;
                    let has_ocr = !item.summary.ocr_text.trim().is_empty();
                    let ocr_extra = if has_ocr { 104.0 } else { 0.0 };
                    let h =
                        (66.0 + rows * 31.0 + ocr_extra + source_title_extra).clamp(110.0, 314.0);
                    HoverCardGeometry::structured(320.0, h)
                }
                ClipKind::Text | ClipKind::RichText => match item.summary.subtype {
                    SmartSubtype::Color => {
                        HoverCardGeometry::structured(320.0, 178.0 + source_title_extra)
                    }
                    SmartSubtype::Url => {
                        let param_rows = prepared
                            .url_parts
                            .as_ref()
                            .map_or(0, |p| p.params.len())
                            .min(4) as f32;
                        let url_wrapped_lines =
                            estimate_hover_wrapped_lines(&prepared.url_truncated, 28.0).clamp(1, 8)
                                as f32;
                        let extra_url_h = (url_wrapped_lines - 1.0) * 13.5;
                        let h = if param_rows == 0.0 {
                            (152.0 + extra_url_h + source_title_extra).clamp(152.0, 294.0)
                        } else {
                            (162.0 + extra_url_h.min(68.0) + param_rows * 26.0 + source_title_extra)
                                .clamp(184.0, 326.0)
                        };
                        HoverCardGeometry::structured(328.0, h)
                    }
                    SmartSubtype::Jwt => {
                        HoverCardGeometry::structured(336.0, 224.0 + source_title_extra)
                    }
                    SmartSubtype::Timestamp => {
                        HoverCardGeometry::structured(308.0, 176.0 + source_title_extra)
                    }
                    SmartSubtype::Base64 => {
                        if image.is_some() {
                            HoverCardGeometry::structured(280.0, 204.0 + source_title_extra)
                        } else {
                            HoverCardGeometry::structured(320.0, 204.0 + source_title_extra)
                        }
                    }
                    SmartSubtype::Json | SmartSubtype::Code => {
                        let wrapped = if prepared.code_visible.is_empty() {
                            prepared.code_total_lines
                        } else {
                            estimate_hover_wrapped_lines(&prepared.code_visible, 28.0)
                        };
                        let lines = wrapped.max(prepared.code_total_lines).clamp(3, 14) as f32;
                        let h = (76.0 + lines * 16.5 + source_title_extra)
                            .round()
                            .clamp(128.0, 334.0);
                        HoverCardGeometry::structured(340.0, h)
                    }
                    SmartSubtype::Plain => {
                        let sample = if prepared.plain_truncated.is_empty() {
                            item.summary.preview_text.as_str()
                        } else {
                            prepared.plain_truncated.as_str()
                        };
                        let est_wrapped =
                            estimate_hover_wrapped_lines(sample, 23.0).max(prepared.line_count);
                        let lines = est_wrapped.clamp(2, 13) as f32;
                        let rtf_extra = if item.summary.kind == ClipKind::RichText {
                            6.0
                        } else {
                            0.0
                        };
                        let h = (76.0 + lines * 18.0 + rtf_extra + source_title_extra)
                            .round()
                            .clamp(112.0, 334.0);
                        HoverCardGeometry::structured(320.0, h)
                    }
                },
            }
        }
        HoverPreviewContent::Vault(entry) => {
            let has_note = !entry.note.trim().is_empty();
            HoverCardGeometry::structured(296.0, if has_note { 178.0 } else { 148.0 })
        }
    }
}

/// Extracts bounded selectable body text for the hover popup's read-only `TextareaState`.
pub(super) fn extract_hover_selectable_text(
    spec: &HoverPreviewSpec,
    mask_sensitive: bool,
) -> String {
    let raw = match &spec.content {
        HoverPreviewContent::Clip { item, prepared, .. } => {
            if mask_sensitive && let Some(sensitive) = prepared.semantic.sensitive.as_ref() {
                return sensitive.masked_preview.clone();
            }
            match item.summary.kind {
                ClipKind::Text | ClipKind::RichText => match item.summary.subtype {
                    SmartSubtype::Plain => prepared.plain_truncated.as_str(),
                    SmartSubtype::Code | SmartSubtype::Json => prepared.code_visible.as_str(),
                    SmartSubtype::Base64 => prepared.base64_decoded_truncated.as_str(),
                    _ => "",
                },
                ClipKind::Image | ClipKind::Files => item.summary.ocr_text.trim(),
            }
        }
        HoverPreviewContent::Vault(_) => "",
    };
    clamp_textarea_preview_text(raw)
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use cbx_domain::{ClipItem, ClipItemId, ClipSummary, VaultEntryId, VaultRowMeta};

    use super::*;
    use cbx_ui_history::preview::PreparedPreview;

    fn dummy_clip_item(kind: ClipKind, subtype: SmartSubtype, text: &str) -> ClipItem {
        ClipItem {
            summary: ClipSummary {
                id: ClipItemId(1),
                kind,
                subtype,
                content_hash: "h".to_owned(),
                preview_text: text.lines().next().unwrap_or("").to_owned(),
                alias: String::new(),
                ocr_text: String::new(),
                source_app_name: Some("Code".to_owned()),
                byte_size: text.len() as u64,
                is_favorite: false,
                pin_order: None,
                group_id: None,
                created_at_ms: 0,
                updated_at_ms: 0,
                meta_json: "{}".to_owned(),
                use_count: 1,
                thumb_ref: None,
                detected_lang: Some("rust".to_owned()),
                sync_uuid: String::new(),
                derived_text: None,
                has_native_formats: false,
                tags: Vec::new(),
                match_snippet: None,
            },
            full_text: text.to_owned(),
            formats: Vec::new(),
        }
    }

    #[test]
    fn computes_fixed_160px_aspect_ratio_image_hover_dimensions() {
        let g16_9 = compute_hover_image_geometry(1920, 1080);
        assert_eq!(g16_9.card_w, 284.0);
        assert_eq!(g16_9.card_h, 160.0);
        assert_eq!(g16_9.card_radius, 10.0);
        assert!(g16_9.compact_image);

        let g1_1 = compute_hover_image_geometry(1024, 1024);
        assert_eq!(g1_1.card_w, 160.0);
        assert_eq!(g1_1.card_h, 160.0);

        let g9_16 = compute_hover_image_geometry(1080, 1920);
        assert_eq!(g9_16.card_w, 96.0);
        assert_eq!(g9_16.card_h, 160.0);

        let g32_9 = compute_hover_image_geometry(3840, 1080);
        assert_eq!(g32_9.card_w, 320.0);
        assert_eq!(g32_9.card_h, 160.0);
    }

    #[test]
    fn computes_bounded_adaptive_geometry_for_clip_and_vault_kinds() {
        let short_txt = dummy_clip_item(ClipKind::Text, SmartSubtype::Plain, "hello");
        let prep_short = PreparedPreview::from_item(&short_txt);
        let g_short = compute_spec_geometry(&HoverPreviewContent::Clip {
            item: Rc::new(short_txt),
            prepared: Rc::new(prep_short),
            image: None,
            image_orig_dims: (0, 0),
        });
        assert_eq!(g_short.card_w, 320.0);
        assert_eq!(g_short.card_radius, 14.0);
        assert!(g_short.card_h >= 104.0 && g_short.card_h <= HOVER_POPUP_CANVAS_HEIGHT);

        let long_code = dummy_clip_item(
            ClipKind::Text,
            SmartSubtype::Code,
            &(0..50)
                .map(|i| format!("let line_{i} = {i};"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let prep_code = PreparedPreview::from_item(&long_code);
        let g_code = compute_spec_geometry(&HoverPreviewContent::Clip {
            item: Rc::new(long_code),
            prepared: Rc::new(prep_code),
            image: None,
            image_orig_dims: (0, 0),
        });
        assert_eq!(g_code.card_w, 340.0);
        assert!(g_code.card_h <= HOVER_POPUP_CANVAS_HEIGHT);

        let vault_meta = VaultRowMeta {
            id: VaultEntryId(3),
            title: "GitHub".to_owned(),
            username: "octocat".to_owned(),
            login_url: String::new(),
            category: cbx_domain::VaultCategory::Common,
            has_totp: false,
            note: "work".to_owned(),
            auto_submit: true,
            pinyin_index: "github".to_owned(),
            updated_at_ms: 0,
        };
        let g_vault = compute_spec_geometry(&HoverPreviewContent::Vault(Rc::new(vault_meta)));
        assert_eq!(g_vault.card_w, 296.0);
        assert_eq!(g_vault.card_h, 178.0);
    }

    #[test]
    fn counterexample_color_and_vault_hover_cards_scale_via_scroll_wheel_alongside_images_and_text()
    {
        let mut img_item = dummy_clip_item(ClipKind::Image, SmartSubtype::Plain, "");
        img_item.summary.ocr_text = "recognized screenshot text".to_owned();
        let img_prep = PreparedPreview::from_item(&img_item);
        let img_content = HoverPreviewContent::Clip {
            item: Rc::new(img_item),
            prepared: Rc::new(img_prep),
            image: None,
            image_orig_dims: (1920, 1080),
        };

        let default_geom = compute_spec_geometry_with_zoom(&img_content, 0);
        assert_eq!(default_geom.card_w, 284.0);
        assert_eq!(default_geom.card_h, 160.0);
        assert!(default_geom.compact_image);

        let enlarged_img = compute_spec_geometry_with_zoom(&img_content, 1);
        assert!(enlarged_img.card_h >= 200.0);
        assert!(!enlarged_img.compact_image);

        // Previously `SmartSubtype::Color` and `Vault` hover cards rejected resizing entirely;
        // wheel zooming now scales them proportionally in both directions.
        let mut color_item = dummy_clip_item(ClipKind::Text, SmartSubtype::Color, "#FFFFFF");
        color_item.summary.meta_json = r##"{"color_hex":"#FFFFFF"}"##.to_owned();
        let color_prep = PreparedPreview::from_item(&color_item);
        let color_content = HoverPreviewContent::Clip {
            item: Rc::new(color_item),
            prepared: Rc::new(color_prep),
            image: None,
            image_orig_dims: (0, 0),
        };
        let color_shrunk = compute_spec_geometry_with_zoom(&color_content, -2);
        let color_base = compute_spec_geometry_with_zoom(&color_content, 0);
        let color_grown = compute_spec_geometry_with_zoom(&color_content, 3);
        assert!(color_shrunk.card_w < color_base.card_w && color_shrunk.card_h < color_base.card_h);
        assert!(color_grown.card_w > color_base.card_w && color_grown.card_h > color_base.card_h);
    }

    #[test]
    fn property_hover_wheel_zoom_geometry_stays_monotonic_and_within_pooled_canvas() {
        let samples = [
            HoverPreviewContent::Clip {
                item: Rc::new(dummy_clip_item(ClipKind::Image, SmartSubtype::Plain, "")),
                prepared: Rc::new(PreparedPreview::from_item(&dummy_clip_item(
                    ClipKind::Image,
                    SmartSubtype::Plain,
                    "",
                ))),
                image: None,
                image_orig_dims: (2560, 1440),
            },
            HoverPreviewContent::Clip {
                item: Rc::new(dummy_clip_item(
                    ClipKind::Text,
                    SmartSubtype::Color,
                    "#2563EB",
                )),
                prepared: Rc::new(PreparedPreview::from_item(&dummy_clip_item(
                    ClipKind::Text,
                    SmartSubtype::Color,
                    "#2563EB",
                ))),
                image: None,
                image_orig_dims: (0, 0),
            },
            HoverPreviewContent::Clip {
                item: Rc::new(dummy_clip_item(
                    ClipKind::Text,
                    SmartSubtype::Code,
                    "fn main() {\n    println!(\"hi\");\n}",
                )),
                prepared: Rc::new(PreparedPreview::from_item(&dummy_clip_item(
                    ClipKind::Text,
                    SmartSubtype::Code,
                    "fn main() {\n    println!(\"hi\");\n}",
                ))),
                image: None,
                image_orig_dims: (0, 0),
            },
            HoverPreviewContent::Vault(Rc::new(VaultRowMeta {
                id: VaultEntryId(9),
                title: "Google".to_owned(),
                username: "user@gmail.com".to_owned(),
                login_url: String::new(),
                category: cbx_domain::VaultCategory::Common,
                has_totp: false,
                note: "primary".to_owned(),
                auto_submit: true,
                pinyin_index: "google".to_owned(),
                updated_at_ms: 0,
            })),
        ];

        for content in &samples {
            let mut prev_w = 0.0_f32;
            let mut prev_h = 0.0_f32;
            for step in (HOVER_ZOOM_STEP_MIN - 3)..=(HOVER_ZOOM_STEP_MAX + 3) {
                let g = compute_spec_geometry_with_zoom(content, step);
                assert!(g.card_w >= 44.0 && g.card_w <= HOVER_POPUP_CANVAS_WIDTH);
                assert!(g.card_h >= 56.0 && g.card_h <= HOVER_POPUP_CANVAS_HEIGHT);
                if (HOVER_ZOOM_STEP_MIN..=HOVER_ZOOM_STEP_MAX).contains(&step) {
                    assert!(g.card_w >= prev_w - 0.5);
                    assert!(g.card_h >= prev_h - 0.5);
                    prev_w = g.card_w;
                    prev_h = g.card_h;
                }
            }
        }
    }

    #[test]
    fn counterexample_hover_preview_follows_global_ui_scale_and_stays_in_canvas() {
        let item = dummy_clip_item(ClipKind::Text, SmartSubtype::Plain, "hello scaled world");
        let content = HoverPreviewContent::Clip {
            prepared: Rc::new(PreparedPreview::from_item(&item)),
            item: Rc::new(item),
            image: None,
            image_orig_dims: (0, 0),
        };
        let g100 = compute_spec_geometry_for_scale(&content, 1.0, 0);
        let g125 = compute_spec_geometry_for_scale(&content, 1.25, 0);
        assert!(g125.card_w > g100.card_w);
        assert!(g125.card_h > g100.card_h);
        assert!(g125.card_w <= HOVER_POPUP_CANVAS_WIDTH);
        assert!(g125.card_h <= HOVER_POPUP_CANVAS_HEIGHT);
        assert!((effective_hover_ui_scale(1.25, 0) - 1.25).abs() < 0.001);
        assert!(effective_hover_ui_scale(1.25, 2) > effective_hover_ui_scale(1.0, 2));
    }

    #[test]
    fn counterexample_preview_applies_ui_scale_and_fractional_display_scale_once_each() {
        let item = dummy_clip_item(ClipKind::Image, SmartSubtype::Plain, "");
        let content = HoverPreviewContent::Clip {
            prepared: Rc::new(PreparedPreview::from_item(&item)),
            item: Rc::new(item),
            image: None,
            image_orig_dims: (96, 160),
        };
        let base = compute_spec_geometry(&content);
        let ui_scale = cbx_ui_primitives::UiScale::from_percent(150);
        let geom = compute_spec_geometry_for_scale(&content, ui_scale.factor(), 0);
        let placement =
            super::super::hover_popup_placement(geom, (geom.card_w, geom.card_h), 0.0, 310, 1.5);
        assert_eq!(base.card_w, 96.0);
        assert_eq!(geom.card_w, 144.0);
        assert_eq!(placement.phys_card_w, 216);
        assert_eq!(placement.phys_canvas_w, placement.phys_card_w);
        assert_eq!(placement.phys_row_center_y, 310);
    }

    #[test]
    fn counterexample_long_unbroken_url_expands_hover_card_height_within_bounds() {
        let short_item = dummy_clip_item(
            ClipKind::Text,
            SmartSubtype::Url,
            "https://outlook.live.com/mail",
        );
        let short_content = HoverPreviewContent::Clip {
            prepared: Rc::new(PreparedPreview::from_item(&short_item)),
            item: Rc::new(short_item),
            image: None,
            image_orig_dims: (0, 0),
        };
        let long_url = format!(
            "https://outlook.live.com/mail/0/inbox/id/{}",
            "AAkALgAAAAAAHYQDEapmEc2byACqAC".repeat(8)
        );
        let long_item = dummy_clip_item(ClipKind::Text, SmartSubtype::Url, &long_url);
        let long_content = HoverPreviewContent::Clip {
            prepared: Rc::new(PreparedPreview::from_item(&long_item)),
            item: Rc::new(long_item),
            image: None,
            image_orig_dims: (0, 0),
        };
        let g_short = compute_spec_geometry_with_zoom(&short_content, 0);
        let g_long = compute_spec_geometry_with_zoom(&long_content, 0);
        assert_eq!(g_short.card_h, 152.0);
        assert!(
            g_long.card_h > g_short.card_h,
            "wrapped long URL should expand hover card height: short={}, long={}",
            g_short.card_h,
            g_long.card_h
        );
        assert!(g_long.card_h <= 294.0);
        for step in HOVER_ZOOM_STEP_MIN..=HOVER_ZOOM_STEP_MAX {
            let zoomed = compute_spec_geometry_with_zoom(&long_content, step);
            assert!(zoomed.card_w <= HOVER_POPUP_CANVAS_WIDTH);
            assert!(zoomed.card_h <= HOVER_POPUP_CANVAS_HEIGHT);
        }
    }

    #[test]
    fn property_and_counterexample_image_and_text_hover_zoom_steps_are_isolated_and_clamped() {
        let img_item = dummy_clip_item(ClipKind::Image, SmartSubtype::Plain, "");
        let img_content = HoverPreviewContent::Clip {
            prepared: Rc::new(PreparedPreview::from_item(&img_item)),
            item: Rc::new(img_item),
            image: None,
            image_orig_dims: (1920, 1080),
        };
        let text_item = dummy_clip_item(ClipKind::Text, SmartSubtype::Plain, "hello");
        let text_content = HoverPreviewContent::Clip {
            prepared: Rc::new(PreparedPreview::from_item(&text_item)),
            item: Rc::new(text_item),
            image: None,
            image_orig_dims: (0, 0),
        };
        let file_item = dummy_clip_item(ClipKind::Files, SmartSubtype::Plain, "/tmp/a.png");
        let file_content = HoverPreviewContent::Clip {
            prepared: Rc::new(PreparedPreview::from_item(&file_item)),
            item: Rc::new(file_item),
            image: None,
            image_orig_dims: (0, 0),
        };

        // Counterexample for Issue #65: zooming images to +4 must leave text and file cards at 0.
        assert!(hover_content_is_image(&img_content));
        assert!(!hover_content_is_image(&text_content));
        assert!(!hover_content_is_image(&file_content));
        assert_eq!(resolve_hover_zoom_steps_for_content(&img_content, 4, 0), 4);
        assert_eq!(resolve_hover_zoom_steps_for_content(&text_content, 4, 0), 0);
        assert_eq!(resolve_hover_zoom_steps_for_content(&file_content, 4, 0), 0);

        for raw_img in (HOVER_ZOOM_STEP_MIN - 4)..=(HOVER_ZOOM_STEP_MAX + 4) {
            for raw_txt in (HOVER_ZOOM_STEP_MIN - 4)..=(HOVER_ZOOM_STEP_MAX + 4) {
                let got_img = resolve_hover_zoom_steps_for_content(&img_content, raw_img, raw_txt);
                let got_txt = resolve_hover_zoom_steps_for_content(&text_content, raw_img, raw_txt);
                assert_eq!(got_img, clamp_hover_zoom_steps(raw_img));
                assert_eq!(got_txt, clamp_hover_zoom_steps(raw_txt));
            }
        }
    }
}
