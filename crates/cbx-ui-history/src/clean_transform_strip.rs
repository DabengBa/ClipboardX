//! Shared borderless 14-action text cleaning and identifier case conversion panel
//! (`w=288 h=267 r=12 p=8 g=6`) reused identically between the dual-pane Action Dock
//! clean popover and the cascading hover submenu beside the right-click context menu.

use std::rc::Rc;

use cbx_content::apply_text_transform;
use cbx_domain::{ClipKind, DsRadius, DsType, SmartSubtype, TextTransformKind};
use cbx_ui_primitives::{
    AppIcon, ThemePalette, app_icon, mono_font_family, reset_blind_drag_click_guard, spx,
    was_blind_drag_consumed,
};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, FontWeight, MouseButton, Window, div, px};

use super::preview::estimate_text_action_dock_height_unscaled;
use super::shared_ui::dismissible_popover_backdrop;
use super::{ContextMenuAction, HistoryPanel};

pub type ContextActionDispatch = Rc<dyn Fn(ContextMenuAction, &mut Window, &mut App)>;
pub type CleanModeToggleCb = Rc<dyn Fn(bool, &mut Window, &mut App)>;
pub type CleanHoverKindCb = Rc<dyn Fn(Option<TextTransformKind>, &mut Window, &mut App)>;

pub const TEXT_CLEAN_CARD_WIDTH: f32 = 288.0;
const TEXT_CLEAN_CARD_MIN_COMFORT_WIDTH: f32 = 252.0;
const TEXT_CLEAN_OUTER_PAD: f32 = 8.0;
const TEXT_CLEAN_SECTION_GAP: f32 = 6.0;
const TEXT_CLEAN_HEAD_H: f32 = 20.0;
const TEXT_CLEAN_GRP_PT: f32 = 5.0;
const TEXT_CLEAN_GRP_PX: f32 = 8.0;
const TEXT_CLEAN_GRP_PB: f32 = 6.0;
const TEXT_CLEAN_GRP_GAP: f32 = 4.0;
const TEXT_CLEAN_GRP_LABEL_H: f32 = 12.0;
const TEXT_CLEAN_CHIP_H: f32 = 21.0;
const TEXT_CLEAN_CHIP_GAP: f32 = 4.0;
const TEXT_CLEAN_PREVIEW_H: f32 = 38.0;
const DUAL_CLEAN_POPOVER_DOCK_AIR_GAP: f32 = 10.0;
const LIVE_PREVIEW_SAMPLE_CHARS: usize = 240;
const LIVE_PREVIEW_DISPLAY_CHARS: usize = 96;

/// Computed viewport-clamped placement of the dual-pane text cleaning popover inside the
/// history panel root container.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DualPaneCleanPopoverLayout {
    pub left: f32,
    pub bottom: f32,
    pub width: f32,
}

/// Computes the exact horizontal and vertical bounds for the dual-pane text cleaning popover so
/// it stays inside the window/right-pane safe margins without right-edge clipping and floats with
/// a crisp `10px` air gap above the bottom Action Dock (even if the dock wraps on narrow panes).
pub fn compute_dual_pane_clean_popover_layout(
    effective_win_w: f32,
    left_list_width: f32,
    body_px: f32,
    body_gap: f32,
    right_pane_width: f32,
    ui_scale: f32,
) -> DualPaneCleanPopoverLayout {
    let scale = if ui_scale.is_finite() {
        ui_scale.max(0.5)
    } else {
        1.0
    };
    let full_w = spx(scale, TEXT_CLEAN_CARD_WIDTH);
    let min_comfort_w = spx(scale, TEXT_CLEAN_CARD_MIN_COMFORT_WIDTH);
    let edge_inset = spx(scale, 6.0);
    let pane_inset = spx(scale, 8.0);

    let win_min_left = body_px + edge_inset;
    let win_max_right = (effective_win_w - body_px - edge_inset).max(win_min_left + 120.0);
    let max_in_win = (win_max_right - win_min_left).max(120.0);

    let right_pane_left = body_px + left_list_width + body_gap;
    let right_pane_right = (right_pane_left + right_pane_width).min(effective_win_w - body_px);
    let avail_in_right = right_pane_width - pane_inset * 2.0;

    let width = if avail_in_right >= full_w {
        full_w
    } else {
        avail_in_right.clamp(min_comfort_w, full_w)
    }
    .min(max_in_win);

    let preferred_left = right_pane_left + spx(scale, 14.0);
    let max_left = (right_pane_right - pane_inset - width)
        .min(win_max_right - width)
        .max(win_min_left);
    let left = preferred_left.min(max_left).max(win_min_left);

    let dock_h = estimate_text_action_dock_height_unscaled(right_pane_width, scale);
    // Base stack beneath the Action Dock: `pb 9 + footer 18 + outer_gap 7 + island_pb 12 = 46px`.
    let bottom = spx(scale, 46.0 + dock_h + DUAL_CLEAN_POPOVER_DOCK_AIR_GAP);

    DualPaneCleanPopoverLayout {
        left,
        bottom,
        width,
    }
}

/// Returns `true` when a clip item supports offline text cleaning & case transforms.
/// Excludes structured color tokens (`#FFFFFF`) whose actions live on the color swatch card.
pub fn clip_supports_text_clean(kind: ClipKind, subtype: SmartSubtype) -> bool {
    matches!(kind, ClipKind::Text | ClipKind::RichText) && subtype != SmartSubtype::Color
}

/// Callbacks driving interactive mode toggle, hover preview, and action dispatch
/// inside the shared 14-action text cleaning card.
pub struct SharedTextCleanCallbacks {
    pub on_action: ContextActionDispatch,
    pub on_toggle_copy_only: CleanModeToggleCb,
    pub on_hover_kind: CleanHoverKindCb,
}

/// Visual state and source text snapshot rendered by [`render_shared_text_clean_card`].
pub struct SharedTextCleanProps<'a> {
    pub intent: &'a crate::CapturedClipIntent,
    pub source_text: &'a str,
    pub copy_only: bool,
    pub hovered_kind: Option<TextTransformKind>,
    pub ui_scale: f32,
    /// Optional explicit logical card width for narrow dual-pane popovers (`None` uses `288px`).
    pub width_override: Option<f32>,
}

/// Computes the exact DPI-snapped logical `(width, height)` (`288x267` at `100%` scale)
/// of the shared 14-action text cleaning card so popups match rendered bounds pixel-for-pixel.
pub fn compute_text_clean_card_size(ui_scale: f32) -> (f32, f32) {
    let w = spx(ui_scale, TEXT_CLEAN_CARD_WIDTH);
    let outer_pad = spx(ui_scale, TEXT_CLEAN_OUTER_PAD) * 2.0;
    let head_h = spx(ui_scale, TEXT_CLEAN_HEAD_H);
    let grp_base = spx(ui_scale, TEXT_CLEAN_GRP_PT)
        + spx(ui_scale, TEXT_CLEAN_GRP_PB)
        + spx(ui_scale, TEXT_CLEAN_GRP_LABEL_H);
    let grp_gap = spx(ui_scale, TEXT_CLEAN_GRP_GAP);
    let chip_h = spx(ui_scale, TEXT_CLEAN_CHIP_H);
    let single_row_grp = grp_base + grp_gap + chip_h;
    let two_row_grp = grp_base + grp_gap * 2.0 + chip_h * 2.0;
    let preview_h = spx(ui_scale, TEXT_CLEAN_PREVIEW_H);
    let gaps = spx(ui_scale, TEXT_CLEAN_SECTION_GAP) * 4.0;
    let h = outer_pad + head_h + single_row_grp * 2.0 + two_row_grp + preview_h + gaps;
    (w, h)
}

pub const fn transform_chip_id(kind: TextTransformKind) -> &'static str {
    match kind {
        TextTransformKind::Trim => "ctx-clean-trim",
        TextTransformKind::SingleLine => "ctx-clean-single-line",
        TextTransformKind::Lowercase => "ctx-clean-lower",
        TextTransformKind::Uppercase => "ctx-clean-upper",
        TextTransformKind::MergePdfLines => "ctx-clean-merge-pdf",
        TextTransformKind::DeduplicateSortLines => "ctx-clean-dedup-sort",
        TextTransformKind::SwapSlashes => "ctx-clean-swap-slashes",
        TextTransformKind::EscapeQuotes => "ctx-clean-escape-quotes",
        TextTransformKind::UnescapeQuotes => "ctx-clean-unescape-quotes",
        TextTransformKind::CamelCase => "ctx-case-camel",
        TextTransformKind::PascalCase => "ctx-case-pascal",
        TextTransformKind::SnakeCase => "ctx-case-snake",
        TextTransformKind::KebabCase => "ctx-case-kebab",
        TextTransformKind::ScreamingSnakeCase => "ctx-case-screaming-snake",
    }
}

pub fn transform_chip_label(kind: TextTransformKind) -> String {
    match kind {
        TextTransformKind::CamelCase => "camel".to_owned(),
        TextTransformKind::PascalCase => "Pascal".to_owned(),
        TextTransformKind::SnakeCase => "snake".to_owned(),
        TextTransformKind::KebabCase => "kebab".to_owned(),
        TextTransformKind::ScreamingSnakeCase => "UPPER".to_owned(),
        other => cbx_config::t!(other.i18n_key()).into_owned(),
    }
}

/// Computes a bounded single-line live preview string for the shared text-clean preview box.
pub fn compute_live_preview_line(
    source_text: &str,
    hovered_kind: Option<TextTransformKind>,
) -> String {
    let sample: String = source_text
        .chars()
        .take(LIVE_PREVIEW_SAMPLE_CHARS)
        .collect();
    let raw = match hovered_kind {
        Some(kind) => apply_text_transform(&sample, kind),
        None => sample,
    };
    let mut single_line = String::with_capacity(raw.len().min(LIVE_PREVIEW_DISPLAY_CHARS * 2));
    let mut chars_written = 0usize;
    let mut prev_was_cr = false;
    for ch in raw.chars() {
        if chars_written >= LIVE_PREVIEW_DISPLAY_CHARS {
            single_line.push('…');
            break;
        }
        match ch {
            '\r' => {
                single_line.push('↵');
                chars_written += 1;
                prev_was_cr = true;
            }
            '\n' => {
                if !prev_was_cr {
                    single_line.push('↵');
                    chars_written += 1;
                }
                prev_was_cr = false;
            }
            '\t' => {
                single_line.push(' ');
                chars_written += 1;
                prev_was_cr = false;
            }
            other => {
                single_line.push(other);
                chars_written += 1;
                prev_was_cr = false;
            }
        }
    }
    single_line
}

fn render_transform_chip_row(
    props: &SharedTextCleanProps<'_>,
    kinds: &[TextTransformKind],
    mono: bool,
    compact_horizontal: bool,
    palette: &ThemePalette,
    callbacks: &SharedTextCleanCallbacks,
) -> AnyElement {
    let copy_only = props.copy_only;
    let hovered_kind = props.hovered_kind;
    let ui_scale = props.ui_scale;
    let chip_gap = if compact_horizontal {
        3.0
    } else {
        TEXT_CLEAN_CHIP_GAP
    };
    let chip_px = if compact_horizontal { 3.0 } else { 5.0 };
    let mut row = div()
        .w_full()
        .h(px(spx(ui_scale, TEXT_CLEAN_CHIP_H)))
        .flex()
        .items_center()
        .gap(px(spx(ui_scale, chip_gap)));

    for &kind in kinds {
        let btn_id = transform_chip_id(kind);
        let label = transform_chip_label(kind);
        let is_hovered = hovered_kind == Some(kind);
        let intent = props.intent.clone();
        let on_action = Rc::clone(&callbacks.on_action);
        let on_hover = Rc::clone(&callbacks.on_hover_kind);
        let base_bg = if is_hovered {
            palette.accent_blue_soft
        } else {
            palette.bg_subcard
        };
        let base_fg = if is_hovered {
            palette.accent_blue_ink
        } else {
            palette.text_secondary
        };

        row = row.child(
            div()
                .id(btn_id)
                .debug_selector(move || btn_id.to_owned())
                .cursor_pointer()
                .flex_1()
                .min_w_0()
                .h_full()
                .px(px(spx(ui_scale, chip_px)))
                .rounded(px(spx(ui_scale, DsRadius::PILL)))
                .bg(base_bg)
                .hover(|s| {
                    s.bg(palette.accent_blue_soft)
                        .text_color(palette.accent_blue_ink)
                })
                .flex()
                .items_center()
                .justify_center()
                .when(mono, |el| el.font_family(mono_font_family()))
                .text_size(px(spx(ui_scale, DsType::CAPTION_PX)))
                .line_height(px(spx(ui_scale, DsType::CAPTION_LH)))
                .font_weight(if is_hovered {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(base_fg)
                .on_hover(move |hovered, win, cx| {
                    if *hovered {
                        on_hover(Some(kind), win, cx);
                    }
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    reset_blind_drag_click_guard();
                    cx.stop_propagation();
                })
                .on_click(move |_, win, cx| {
                    if !was_blind_drag_consumed() {
                        on_action(
                            ContextMenuAction::ClipCleanTransform {
                                intent: intent.clone(),
                                kind,
                                copy_only,
                            },
                            win,
                            cx,
                        );
                    }
                })
                .child(div().truncate().child(label)),
        );
    }

    row.into_any_element()
}

fn render_group_card(
    title: String,
    rows: Vec<AnyElement>,
    compact_horizontal: bool,
    ui_scale: f32,
    palette: &ThemePalette,
) -> AnyElement {
    let grp_px = if compact_horizontal {
        6.0
    } else {
        TEXT_CLEAN_GRP_PX
    };
    let mut card = div()
        .w_full()
        .rounded(px(spx(ui_scale, DsRadius::ROW)))
        .bg(palette.bg_surface)
        .pt(px(spx(ui_scale, TEXT_CLEAN_GRP_PT)))
        .px(px(spx(ui_scale, grp_px)))
        .pb(px(spx(ui_scale, TEXT_CLEAN_GRP_PB)))
        .flex()
        .flex_col()
        .gap(px(spx(ui_scale, TEXT_CLEAN_GRP_GAP)))
        .child(
            div()
                .h(px(spx(ui_scale, TEXT_CLEAN_GRP_LABEL_H)))
                .text_size(px(spx(ui_scale, DsType::MICRO_PX)))
                .line_height(px(spx(ui_scale, DsType::MICRO_LH)))
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text_placeholder)
                .truncate()
                .child(title),
        );
    for row in rows {
        card = card.child(row);
    }
    card.into_any_element()
}

/// Renders the shared borderless 14-action text cleaning and identifier naming card.
pub fn render_shared_text_clean_card(
    props: &SharedTextCleanProps<'_>,
    palette: &ThemePalette,
    callbacks: &SharedTextCleanCallbacks,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let ui_scale = props.ui_scale;
    let (default_w, card_h) = compute_text_clean_card_size(ui_scale);
    let card_w = props.width_override.unwrap_or(default_w);
    let compact_horizontal = card_w < spx(ui_scale, 274.0);

    let left_header = div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(spx(ui_scale, 5.0)))
        .child(app_icon(
            AppIcon::Sparkles,
            spx(ui_scale, 13.0),
            palette.accent_blue_ink,
        ))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(spx(ui_scale, DsType::BODY_PX)))
                .line_height(px(spx(ui_scale, DsType::BODY_LH)))
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text_primary)
                .child(cbx_config::t!("transform.panel_title").to_string()),
        );

    let mode_toggle = render_clean_mode_toggle(props, palette, callbacks);
    let [grp_basic, grp_symbol_path, grp_dev_naming] =
        render_clean_transform_groups(props, compact_horizontal, ui_scale, palette, callbacks);
    let live_preview_box = render_clean_live_preview_box(props, ui_scale, palette);

    div()
        .id("shared-text-clean-card")
        .debug_selector(|| "shared-text-clean-card".to_owned())
        .occlude()
        .w(px(card_w))
        .h(px(card_h))
        .rounded(px(spx(ui_scale, DsRadius::PANEL)))
        .bg(palette.bg_window)
        .shadow(palette.popover_shadows())
        .p(px(spx(ui_scale, TEXT_CLEAN_OUTER_PAD)))
        .flex()
        .flex_col()
        .gap(px(spx(ui_scale, TEXT_CLEAN_SECTION_GAP)))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(
            div()
                .w_full()
                .h(px(spx(ui_scale, TEXT_CLEAN_HEAD_H)))
                .px(px(spx(ui_scale, 2.0)))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spx(ui_scale, 6.0)))
                .child(left_header)
                .child(mode_toggle),
        )
        .child(grp_basic)
        .child(grp_symbol_path)
        .child(grp_dev_naming)
        .child(live_preview_box)
}

/// Renders the paste-vs-copy mode segmented toggle in the cleaning card header.
fn render_clean_mode_toggle(
    props: &SharedTextCleanProps<'_>,
    palette: &ThemePalette,
    callbacks: &SharedTextCleanCallbacks,
) -> AnyElement {
    let ui_scale = props.ui_scale;
    let on_mode_paste = Rc::clone(&callbacks.on_toggle_copy_only);
    let on_mode_copy = Rc::clone(&callbacks.on_toggle_copy_only);
    div()
        .id("clean-mode-toggle")
        .flex_shrink_0()
        .h(px(spx(ui_scale, TEXT_CLEAN_HEAD_H)))
        .p(px(spx(ui_scale, 2.0)))
        .rounded(px(spx(ui_scale, DsRadius::PILL)))
        .bg(palette.bg_surface)
        .flex()
        .items_center()
        .gap(px(spx(ui_scale, 1.0)))
        .child(
            div()
                .id("clean-mode-paste")
                .debug_selector(|| "clean-mode-paste".to_owned())
                .cursor_pointer()
                .h(px(spx(ui_scale, 16.0)))
                .px(px(spx(ui_scale, 7.0)))
                .rounded(px(spx(ui_scale, DsRadius::MICRO_BTN)))
                .bg(if !props.copy_only {
                    palette.bg_subcard
                } else {
                    gpui_kit::transparent_black()
                })
                .when(!props.copy_only, |el| {
                    el.shadow(palette.segmented_pill_shadows())
                })
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(spx(ui_scale, DsType::CAPTION_PX)))
                .line_height(px(spx(ui_scale, DsType::CAPTION_LH)))
                .font_weight(if !props.copy_only {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if !props.copy_only {
                    palette.accent_blue_ink
                } else {
                    palette.text_muted
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    reset_blind_drag_click_guard();
                    cx.stop_propagation();
                })
                .on_click(move |_, win, cx| {
                    if !was_blind_drag_consumed() {
                        on_mode_paste(false, win, cx);
                    }
                })
                .child(cbx_config::t!("transform.mode_paste").to_string()),
        )
        .child(
            div()
                .id("clean-mode-copy")
                .debug_selector(|| "clean-mode-copy".to_owned())
                .cursor_pointer()
                .h(px(spx(ui_scale, 16.0)))
                .px(px(spx(ui_scale, 7.0)))
                .rounded(px(spx(ui_scale, DsRadius::MICRO_BTN)))
                .bg(if props.copy_only {
                    palette.bg_subcard
                } else {
                    gpui_kit::transparent_black()
                })
                .when(props.copy_only, |el| {
                    el.shadow(palette.segmented_pill_shadows())
                })
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(spx(ui_scale, DsType::CAPTION_PX)))
                .line_height(px(spx(ui_scale, DsType::CAPTION_LH)))
                .font_weight(if props.copy_only {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if props.copy_only {
                    palette.accent_blue_ink
                } else {
                    palette.text_muted
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    reset_blind_drag_click_guard();
                    cx.stop_propagation();
                })
                .on_click(move |_, win, cx| {
                    if !was_blind_drag_consumed() {
                        on_mode_copy(true, win, cx);
                    }
                })
                .child(cbx_config::t!("transform.mode_copy").to_string()),
        )
        .into_any_element()
}

/// Renders the basic, symbol/path, and developer naming chip groups.
fn render_clean_transform_groups(
    props: &SharedTextCleanProps<'_>,
    compact_horizontal: bool,
    ui_scale: f32,
    palette: &ThemePalette,
    callbacks: &SharedTextCleanCallbacks,
) -> [AnyElement; 3] {
    let symbol_row_top = &TextTransformKind::SYMBOL_AND_PATH[..3];
    let symbol_row_bottom = &TextTransformKind::SYMBOL_AND_PATH[3..];

    let grp_basic = render_group_card(
        cbx_config::t!("transform.group_basic").to_string(),
        vec![render_transform_chip_row(
            props,
            TextTransformKind::BASIC_CLEANING,
            false,
            compact_horizontal,
            palette,
            callbacks,
        )],
        compact_horizontal,
        ui_scale,
        palette,
    );

    let grp_symbol_path = render_group_card(
        cbx_config::t!("transform.group_symbol_path").to_string(),
        vec![
            render_transform_chip_row(
                props,
                symbol_row_top,
                false,
                compact_horizontal,
                palette,
                callbacks,
            ),
            render_transform_chip_row(
                props,
                symbol_row_bottom,
                false,
                compact_horizontal,
                palette,
                callbacks,
            ),
        ],
        compact_horizontal,
        ui_scale,
        palette,
    );

    let grp_dev_naming = render_group_card(
        cbx_config::t!("transform.group_dev_naming").to_string(),
        vec![render_transform_chip_row(
            props,
            TextTransformKind::DEVELOPER_NAMING,
            true,
            compact_horizontal,
            palette,
            callbacks,
        )],
        compact_horizontal,
        ui_scale,
        palette,
    );

    [grp_basic, grp_symbol_path, grp_dev_naming].map(IntoElement::into_any_element)
}

/// Renders the live preview box with hovered-action title, mode hint, and transformed line.
fn render_clean_live_preview_box(
    props: &SharedTextCleanProps<'_>,
    ui_scale: f32,
    palette: &ThemePalette,
) -> AnyElement {
    let preview_title = match props.hovered_kind {
        Some(kind) => cbx_config::t!(
            "transform.live_preview_active",
            action = transform_chip_label(kind)
        )
        .to_string(),
        None => cbx_config::t!("transform.live_preview_idle").to_string(),
    };
    let mode_hint = if props.copy_only {
        cbx_config::t!("transform.click_to_copy").to_string()
    } else {
        cbx_config::t!("transform.click_to_paste").to_string()
    };
    let preview_line = compute_live_preview_line(props.source_text, props.hovered_kind);

    div()
        .id("clean-live-preview-box")
        .w_full()
        .h(px(spx(ui_scale, TEXT_CLEAN_PREVIEW_H)))
        .rounded(px(spx(ui_scale, DsRadius::ROW)))
        .bg(palette.bg_recessed)
        .py(px(spx(ui_scale, 5.0)))
        .px(px(spx(ui_scale, 8.0)))
        .flex()
        .flex_col()
        .justify_center()
        .gap(px(spx(ui_scale, 2.0)))
        .child(
            div()
                .w_full()
                .h(px(spx(ui_scale, 12.0)))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spx(ui_scale, 6.0)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(spx(ui_scale, DsType::MICRO_PX)))
                        .line_height(px(spx(ui_scale, DsType::MICRO_LH)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.accent_blue_ink)
                        .child(preview_title),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(spx(ui_scale, DsType::MICRO_PX)))
                        .line_height(px(spx(ui_scale, DsType::MICRO_LH)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text_placeholder)
                        .child(mode_hint),
                ),
        )
        .child(
            div()
                .w_full()
                .h(px(spx(ui_scale, 14.0)))
                .font_family(mono_font_family())
                .text_size(px(spx(ui_scale, DsType::MONO_CAPTION_PX)))
                .line_height(px(spx(ui_scale, DsType::MONO_CAPTION_LH)))
                .font_weight(FontWeight::NORMAL)
                .text_color(palette.text_primary)
                .truncate()
                .child(preview_line),
        )
        .into_any_element()
}

impl HistoryPanel {
    /// Renders the anchored dual-pane text cleaning popover strictly inside the window/right-pane
    /// horizontal bounds and cleanly above the bottom Action Dock without covering dock controls.
    #[expect(
        clippy::too_many_arguments,
        reason = "popover placement binds slim state, live window/column geometry, scale, theme palette, and entity context"
    )]
    pub(super) fn render_text_clean_popover_overlay(
        &self,
        slim_visual: bool,
        effective_win_w: f32,
        left_list_width: f32,
        body_px: f32,
        body_gap: f32,
        right_pane_width: f32,
        ui_scale: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        if slim_visual {
            return None;
        }
        let item = self.selected_item.as_ref()?;
        if !clip_supports_text_clean(item.summary.kind, item.summary.subtype) {
            return None;
        }

        let source_text = if item.full_text.is_empty() {
            item.summary.preview_text.as_str()
        } else {
            item.full_text.as_str()
        };

        // A redraw cannot rebind a paste to another item or foreground window.
        let session = self.text_clean_session.as_ref()?;
        if session.version != cbx_domain::ClipVersionFingerprint::from_summary(&item.summary) {
            return None;
        }
        let action_session = session.clone();
        let mode_session = session.clone();
        let hover_session = session.clone();
        let dismiss_session = session.clone();
        let outside_session = session.clone();
        let weak_act = cx.weak_entity();
        let weak_mode = cx.weak_entity();
        let weak_hover = cx.weak_entity();
        let callbacks = SharedTextCleanCallbacks {
            on_action: Rc::new(move |action, window, cx| {
                let _ = weak_act.update(cx, |panel, cx| {
                    if !panel.owns_text_clean_session(&action_session) {
                        return;
                    }
                    panel.text_clean_session = None;
                    panel.text_clean_hovered_kind = None;
                    cx.notify();
                    panel.execute_context_menu_action(action, window, cx);
                });
            }),
            on_toggle_copy_only: Rc::new(move |copy_only, _window, cx| {
                let _ = weak_mode.update(cx, |panel, cx| {
                    if !panel.owns_text_clean_session(&mode_session) {
                        return;
                    }
                    if panel.text_clean_copy_only != copy_only {
                        panel.text_clean_copy_only = copy_only;
                        cx.notify();
                    }
                });
            }),
            on_hover_kind: Rc::new(move |kind, _window, cx| {
                let _ = weak_hover.update(cx, |panel, cx| {
                    if !panel.owns_text_clean_session(&hover_session) {
                        return;
                    }
                    if panel.text_clean_hovered_kind != kind {
                        panel.text_clean_hovered_kind = kind;
                        cx.notify();
                    }
                });
            }),
        };

        let layout = compute_dual_pane_clean_popover_layout(
            effective_win_w,
            left_list_width,
            body_px,
            body_gap,
            right_pane_width,
            ui_scale,
        );
        let card = render_shared_text_clean_card(
            &SharedTextCleanProps {
                intent: session.as_ref(),
                source_text,
                copy_only: self.text_clean_copy_only,
                hovered_kind: self.text_clean_hovered_kind,
                ui_scale,
                width_override: Some(layout.width),
            },
            palette,
            &callbacks,
        )
        .absolute()
        .bottom(px(layout.bottom))
        .left(px(layout.left));

        Some(dismissible_popover_backdrop(
            "text-clean-popover-backdrop",
            card,
            cx.listener(move |this, _, _, cx| {
                if !this.owns_text_clean_session(&dismiss_session) {
                    return;
                }
                this.text_clean_session = None;
                this.text_clean_hovered_kind = None;
                cx.notify();
            }),
            cx.listener(move |this, _, _, cx| {
                if !this.owns_text_clean_session(&outside_session) {
                    return;
                }
                this.text_clean_session = None;
                this.text_clean_hovered_kind = None;
                cx.notify();
            }),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn shared_text_clean_card_covers_all_14_kinds_with_exact_geometry() {
        let mut ids = BTreeSet::new();
        let grouped: Vec<TextTransformKind> = TextTransformKind::BASIC_CLEANING
            .iter()
            .chain(TextTransformKind::SYMBOL_AND_PATH.iter())
            .chain(TextTransformKind::DEVELOPER_NAMING.iter())
            .copied()
            .collect();
        assert_eq!(grouped.len(), 14);
        assert_eq!(grouped.len(), TextTransformKind::ALL.len());
        for kind in grouped {
            assert!(ids.insert(transform_chip_id(kind)));
            assert!(!transform_chip_label(kind).is_empty());
        }
        assert_eq!(compute_text_clean_card_size(1.0), (288.0, 267.0));
        assert!(!clip_supports_text_clean(
            ClipKind::Text,
            SmartSubtype::Color
        ));
        assert!(clip_supports_text_clean(
            ClipKind::Text,
            SmartSubtype::Plain
        ));
    }

    #[test]
    fn live_preview_applies_swap_slashes_and_collapses_newlines() {
        let swapped = compute_live_preview_line(
            r"C:\Users\Guo\ClipboardX\src\main.rs",
            Some(TextTransformKind::SwapSlashes),
        );
        assert_eq!(swapped, "C:/Users/Guo/ClipboardX/src/main.rs");

        let idle = compute_live_preview_line("line1\r\nline2", None);
        assert_eq!(idle, "line1↵line2");
    }

    #[test]
    fn counterexample_narrow_dual_pane_275px_clean_popover_never_clips_right_edge_or_dock() {
        let win_w = 640.0;
        let body_px = 10.0;
        let left_w = 335.0;
        let body_gap = 10.0;
        let right_w = win_w - body_px * 2.0 - left_w - body_gap;
        assert_eq!(right_w, 275.0);

        let layout =
            compute_dual_pane_clean_popover_layout(win_w, left_w, body_px, body_gap, right_w, 1.0);
        assert!(layout.left >= body_px + 6.0);
        assert!(
            layout.left + layout.width <= win_w - body_px - 6.0,
            "clean popover right edge {} overflowed window right margin: {layout:?}",
            layout.left + layout.width
        );
        let dock_h = estimate_text_action_dock_height_unscaled(right_w, 1.0);
        assert!(
            layout.bottom >= 46.0 + dock_h + DUAL_CLEAN_POPOVER_DOCK_AIR_GAP - 0.1,
            "clean popover must float cleanly above the {dock_h}px Action Dock with 10px breathing room: {layout:?}"
        );
    }

    #[test]
    fn property_dual_pane_clean_popover_stays_within_window_bounds_across_all_sizes_and_scales() {
        for scale in [0.9_f32, 1.0, 1.15, 1.25, 1.5] {
            let body_px = spx(scale, 10.0);
            let body_gap = spx(scale, 10.0);
            for win_w in (640..=1200).step_by(40) {
                let win_w_f = win_w as f32;
                for left_w in (260..=360).step_by(20) {
                    let left_w_f =
                        (left_w as f32 * scale).min(win_w_f - body_px * 2.0 - body_gap - 200.0);
                    let right_w = (win_w_f - body_px * 2.0 - left_w_f - body_gap).max(200.0);
                    let layout = compute_dual_pane_clean_popover_layout(
                        win_w_f, left_w_f, body_px, body_gap, right_w, scale,
                    );
                    let margin = spx(scale, 6.0);
                    assert!(
                        layout.left >= body_px + margin - 0.5,
                        "left {} breached left safe edge at win={win_w_f}, scale={scale}",
                        layout.left
                    );
                    assert!(
                        layout.left + layout.width <= win_w_f - body_px - margin + 0.5,
                        "right {} breached window edge {} at win={win_w_f}, left={left_w_f}, right={right_w}, scale={scale}",
                        layout.left + layout.width,
                        win_w_f - body_px - margin
                    );
                    let min_dock_top = spx(
                        scale,
                        46.0 + estimate_text_action_dock_height_unscaled(right_w, scale),
                    );
                    assert!(
                        layout.bottom >= min_dock_top + spx(scale, 8.0),
                        "bottom {} overlapped Action Dock top {min_dock_top} at right={right_w}, scale={scale}",
                        layout.bottom
                    );
                }
            }
        }
    }
}
