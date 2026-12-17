//! Shared zero-border Bento subcards, section headers, segmented tracks, keycaps,
//! type badges, responsive action dock buttons, and parameterized seamless list rows.
//!
//! Centralizes every reusable control across the dual-pane history panel, slim quick-paste
//! window, account vault, and nine-page settings center so cross-view geometry and tokens
//! stay strictly consistent.

use cbx_model::{BadgeTone, DsRadius, DsType, LayoutSpec};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, ClickEvent, Div, ElementId, FontWeight, Hsla, MouseButton, SharedString,
    Stateful, Styled, Window, div, px,
};

use crate::assets::{AppIcon, KitIcon, app_icon, kit_icon};
use crate::controls::{
    SegmentClickHandler, reset_blind_drag_click_guard, scaled_toggle_track, spx,
    was_blind_drag_consumed,
};
use crate::theme::{ThemePalette, inter_font_family};

/// Section heading inside a `ContentIsland`, featuring a `3x10 r=1.5` accent vertical bar
/// on the left (`10.5px Bold`) and an optional right-aligned accessory node.
pub fn sec_head(
    label: &str,
    right: Option<AnyElement>,
    ui_scale: f32,
    bold_weight: FontWeight,
    palette: &ThemePalette,
) -> AnyElement {
    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spx(ui_scale, 8.0)))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 6.0)))
                .child(
                    div()
                        .w(px(spx(ui_scale, 3.0)))
                        .h(px(spx(ui_scale, 10.0)))
                        .rounded(px(spx(ui_scale, 1.5)))
                        .bg(palette.accent_blue)
                        .flex_shrink_0(),
                )
                .child(
                    div()
                        .text_size(px(spx(ui_scale, 10.5)))
                        .line_height(px(spx(ui_scale, 13.5)))
                        .font_weight(bold_weight)
                        .text_color(palette.text_secondary)
                        .child(label.to_owned()),
                ),
        )
        .when_some(right, |el, node| el.child(node))
        .into_any_element()
}

/// Zero-border Bento subcard container (`bg_subcard`, default `r=10`) placed inside an `L1` island.
pub fn bento_subcard(
    pad_y: f32,
    pad_x: f32,
    gap: f32,
    radius: f32,
    ui_scale: f32,
    palette: &ThemePalette,
) -> Div {
    div()
        .w_full()
        .rounded(px(spx(ui_scale, radius)))
        .bg(palette.bg_subcard)
        .py(px(spx(ui_scale, pad_y)))
        .px(px(spx(ui_scale, pad_x)))
        .flex()
        .flex_col()
        .gap(px(spx(ui_scale, gap)))
}

/// Bento toggle preference card (`r=10`, `bg_subcard`, `p=[9, 11, 9, 12]`, `30x17` green/slate switch).
#[expect(
    clippy::too_many_arguments,
    reason = "preference card binds identity, bilingual labels, state flags, scale, theme, and click callback"
)]
pub fn bento_switch_card(
    id: impl Into<ElementId>,
    label: &str,
    sublabel: &str,
    enabled: bool,
    disabled: bool,
    ui_scale: f32,
    bold_weight: FontWeight,
    palette: &ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .when(!disabled, |el| el.cursor_pointer())
        .when(disabled, |el| el.opacity(0.52))
        .w_full()
        .rounded(px(spx(ui_scale, LayoutSpec::SETTINGS_CARD_RADIUS)))
        .bg(palette.bg_subcard)
        .when(!disabled, |el| el.hover(|s| s.bg(palette.accent_blue_soft)))
        .pt(px(spx(ui_scale, 9.0)))
        .pb(px(spx(ui_scale, 9.0)))
        .pl(px(spx(ui_scale, 12.0)))
        .pr(px(spx(ui_scale, 11.0)))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spx(ui_scale, 8.0)))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            reset_blind_drag_click_guard();
            cx.stop_propagation();
        })
        .on_click(move |ev, win, cx| {
            if !disabled && !was_blind_drag_consumed() {
                on_click(ev, win, cx);
            }
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(spx(ui_scale, 1.5)))
                .child(
                    div()
                        .text_size(px(spx(ui_scale, 10.2)))
                        .line_height(px(spx(ui_scale, 13.5)))
                        .font_weight(bold_weight)
                        .text_color(palette.text_primary)
                        .truncate()
                        .child(label.to_owned()),
                )
                .when(!sublabel.is_empty(), |el| {
                    el.child(
                        div()
                            .text_size(px(spx(ui_scale, 8.8)))
                            .line_height(px(spx(ui_scale, 12.0)))
                            .text_color(palette.text_muted)
                            .truncate()
                            .child(sublabel.to_owned()),
                    )
                }),
        )
        .child(scaled_toggle_track(enabled, ui_scale, palette))
        .into_any_element()
}

/// Configuration for [`segmented_track_bar`].
#[derive(Clone, Copy, Debug)]
pub struct SegmentedTrackSpec {
    pub track_radius: f32,
    pub pill_radius: f32,
    pub track_pad: f32,
    pub pill_pad_y: f32,
    pub pill_pad_x: f32,
    pub gap: f32,
    pub font_px: f32,
    pub line_px: f32,
    pub equal_width: bool,
    pub ui_scale: f32,
}

impl SegmentedTrackSpec {
    /// Standard compact settings segmented control (`r=7`, pill `r=5.5`, `9.2px`).
    pub const fn settings_compact(ui_scale: f32) -> Self {
        Self {
            track_radius: 7.0,
            pill_radius: 5.5,
            track_pad: 2.0,
            pill_pad_y: 3.5,
            pill_pad_x: 10.0,
            gap: 2.0,
            font_px: 9.2,
            line_px: 12.0,
            equal_width: false,
            ui_scale,
        }
    }

    /// Full-width equal-columns segmented bar inside a card (`r=7`, pill `r=5.5`, `9.5px`).
    pub const fn settings_full_width(ui_scale: f32) -> Self {
        Self {
            equal_width: true,
            font_px: 9.5,
            ..Self::settings_compact(ui_scale)
        }
    }
}

/// Shared zero-border segmented track (`bg_surface` track + `bg_subcard` active pill with
/// subtle `blur=2` elevation shadow and `accent_blue` bold label).
pub fn segmented_track_bar(
    id_prefix: &str,
    spec: SegmentedTrackSpec,
    bold_weight: FontWeight,
    items: Vec<(String, bool, SegmentClickHandler)>,
    palette: &ThemePalette,
) -> AnyElement {
    let s = spec.ui_scale;
    let track_debug_id = id_prefix.to_owned();
    div()
        .debug_selector(move || track_debug_id.clone())
        .when(spec.equal_width, |el| el.w_full())
        .rounded(px(spx(s, spec.track_radius)))
        .bg(palette.bg_surface)
        .p(px(spx(s, spec.track_pad)))
        .flex()
        .items_center()
        .gap(px(spx(s, spec.gap)))
        .children(
            items
                .into_iter()
                .enumerate()
                .map(|(idx, (label, active, cb))| {
                    let pill_shadows = palette.segmented_pill_shadows();
                    let pill_id = SharedString::from(format!("{id_prefix}-{idx}"));
                    let pill_debug_id = pill_id.clone();
                    div()
                        .id(pill_id)
                        .debug_selector(move || pill_debug_id.to_string())
                        .cursor_pointer()
                        .when(spec.equal_width, |el| el.flex_1())
                        .py(px(spx(s, spec.pill_pad_y)))
                        .px(px(spx(s, spec.pill_pad_x)))
                        .rounded(px(spx(s, spec.pill_radius)))
                        .bg(if active {
                            palette.bg_subcard
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .when(active, |el| el.shadow(pill_shadows))
                        .hover(|st| if active { st } else { st.bg(palette.bg_hover) })
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(spx(s, spec.font_px)))
                        .line_height(px(spx(s, spec.line_px)))
                        .font_weight(if active {
                            bold_weight
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if active {
                            palette.accent_blue_ink
                        } else {
                            palette.text_muted
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            reset_blind_drag_click_guard();
                            cx.stop_propagation();
                        })
                        .on_click(move |ev, win, cx| {
                            if !was_blind_drag_consumed() {
                                cb(ev, win, cx);
                            }
                        })
                        .child(label)
                }),
        )
        .into_any_element()
}

/// Shared `26x26 r=7` close button for the settings center header and modal headers.
pub fn settings_close_button(
    id: impl Into<ElementId>,
    ui_scale: f32,
    on_island: bool,
    palette: &ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let base_bg = if on_island {
        palette.bg_subcard
    } else {
        palette.bg_recessed
    };
    div()
        .id(id)
        .cursor_pointer()
        .size(px(spx(ui_scale, LayoutSpec::SETTINGS_CLOSE_BTN_SIZE)))
        .rounded(px(spx(ui_scale, LayoutSpec::SETTINGS_CLOSE_BTN_RADIUS)))
        .bg(base_bg)
        .hover(|s| s.bg(palette.bg_control_secondary))
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            reset_blind_drag_click_guard();
            cx.stop_propagation();
        })
        .on_click(move |ev, win, cx| {
            if !was_blind_drag_consumed() {
                on_click(ev, win, cx);
            }
        })
        .child(app_icon(
            AppIcon::Close,
            spx(ui_scale, 11.5),
            palette.text_muted,
        ))
        .into_any_element()
}

/// Visual tone for [`keycap_pill`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeycapTone {
    /// Standard search / footer / hover keycap (`#E5EAF2`, text `#64748B`).
    Default,
    /// Quiet resting list-row keycap (`#F1F5F9`, text `#64748B`).
    Muted,
    /// Selected list-row / primary menu item `↵` keycap (`#D6E6FF`, text `#2563EB`).
    Selected,
    /// Compact `31px` selected `↵` keycap (`#2563EB`, text `#FFFFFF`).
    SolidBlue,
}

/// Compact `r=4` keyboard shortcut keycap badge rendered in `Inter`.
pub fn keycap_pill(
    label: &str,
    tone: KeycapTone,
    font_px: f32,
    ui_scale: f32,
    palette: &ThemePalette,
) -> AnyElement {
    let (bg, fg, weight) = match tone {
        KeycapTone::Default => (
            palette.bg_keycap,
            palette.text_placeholder,
            FontWeight::MEDIUM,
        ),
        KeycapTone::Muted => (
            palette.bg_keycap_muted,
            palette.text_placeholder,
            FontWeight::MEDIUM,
        ),
        KeycapTone::Selected => (
            palette.bg_selected_keycap,
            palette.accent_blue_ink,
            FontWeight::MEDIUM,
        ),
        KeycapTone::SolidBlue => (
            palette.accent_blue,
            palette.accent_on_primary,
            FontWeight::SEMIBOLD,
        ),
    };
    div()
        .rounded(px(spx(ui_scale, DsRadius::KEYCAP)))
        .bg(bg)
        .py(px(spx(ui_scale, 2.0)))
        .px(px(spx(ui_scale, 4.0)))
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .font_family(inter_font_family())
        .text_size(px(spx(ui_scale, font_px)))
        .line_height(px(spx(ui_scale, font_px + 3.0)))
        .font_weight(weight)
        .text_color(fg)
        .child(label.to_owned())
        .into_any_element()
}

/// Inline `14px` type micro-tag (`r=4, px=4, 9/12 Medium`) placed at the start of a list row's
/// secondary metadata line. Elevates from `bg_recessed` to `bg_subcard` when the row is active
/// or hovered so the tag never blends into tinted row fills.
pub fn micro_type_tag(
    label: &str,
    elevated: bool,
    swatch: Option<Hsla>,
    ui_scale: f32,
    palette: &ThemePalette,
) -> Div {
    let bg = if elevated {
        palette.bg_subcard
    } else {
        palette.bg_recessed
    };
    let is_ascii = label.is_ascii();
    let tag = div()
        .h(px(spx(ui_scale, 14.0)))
        .px(px(spx(ui_scale, 4.0)))
        .rounded(px(spx(ui_scale, DsRadius::KEYCAP)))
        .bg(bg)
        .flex()
        .items_center()
        .justify_center()
        .gap(px(spx(ui_scale, 3.0)))
        .flex_shrink_0()
        .when(is_ascii, |el| el.font_family(inter_font_family()))
        .text_size(px(spx(ui_scale, DsType::MICRO_PX)))
        .line_height(px(spx(ui_scale, DsType::MICRO_LH)))
        .font_weight(FontWeight::MEDIUM)
        .text_color(palette.text_muted);

    match swatch {
        Some(color) => tag
            .child(
                div()
                    .size(px(spx(ui_scale, 7.0)))
                    .rounded_full()
                    .bg(color)
                    .flex_shrink_0(),
            )
            .child(label.to_owned()),
        None => tag.child(label.to_owned()),
    }
}

/// Vector `Icon/Enter` keycap badge (`19.5x15.0, r=4`) matching the active list-row
/// and primary context-menu return indicator.
pub fn enter_keycap_pill(tone: KeycapTone, ui_scale: f32, palette: &ThemePalette) -> AnyElement {
    let (bg, fg) = match tone {
        KeycapTone::Default => (palette.bg_keycap, palette.text_muted),
        KeycapTone::Muted => (palette.bg_keycap_muted, palette.text_muted),
        KeycapTone::Selected => (palette.bg_selected_keycap, palette.accent_blue),
        KeycapTone::SolidBlue => (palette.accent_blue, palette.accent_on_primary),
    };
    div()
        .w(px(spx(ui_scale, 19.5)))
        .h(px(spx(ui_scale, 15.0)))
        .rounded(px(spx(ui_scale, 4.0)))
        .bg(bg)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .child(kit_icon(KitIcon::CornerDownLeft, spx(ui_scale, 9.5), fg))
        .into_any_element()
}

/// Semantic colored badge tile (`26x26 r=7` on list rows, `36x36 r=10` on vault detail header).
pub fn type_badge_tile(
    label: &str,
    tone: BadgeTone,
    size_px: f32,
    radius_px: f32,
    font_px: f32,
    ui_scale: f32,
    palette: &ThemePalette,
) -> Div {
    let (bg, fg) = palette.badge_tone_colors(tone);
    div()
        .size(px(spx(ui_scale, size_px)))
        .rounded(px(spx(ui_scale, radius_px)))
        .bg(bg)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .font_family(inter_font_family())
        .text_size(px(spx(ui_scale, font_px)))
        .line_height(px(spx(ui_scale, font_px + 2.5)))
        .font_weight(FontWeight::BOLD)
        .text_color(fg)
        .child(label.to_owned())
}

/// Responsive breakpoint tier for the right-island bottom Action Dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionDockTier {
    /// Right pane `< 380px`: primary CTA + `30x30` icon-only secondary buttons.
    Compact,
    /// Right pane `380..520px` (default `700x440` window): primary CTA + 1 labeled secondary + `30x30` icons.
    Standard,
    /// Right pane `>= 520px` (stretched wide window): secondary actions expand text labels.
    Wide,
}

impl ActionDockTier {
    pub fn from_right_pane_width(right_w_logical: f32, ui_scale: f32) -> Self {
        let normalized = right_w_logical / ui_scale.max(0.5);
        if normalized < LayoutSpec::ACTION_DOCK_TIER_COMPACT_MAX {
            Self::Compact
        } else if normalized >= LayoutSpec::ACTION_DOCK_TIER_WIDE_MIN {
            Self::Wide
        } else {
            Self::Standard
        }
    }
}

/// Primary `#2563EB` CTA button (`h=26, r=7`) inside an island Action Dock.
pub fn action_dock_primary_btn(
    id: impl Into<ElementId>,
    icon: Option<AppIcon>,
    label: &str,
    ui_scale: f32,
    _bold_weight: FontWeight,
    palette: &ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let eid: ElementId = id.into();
    let debug_id = eid.to_string();
    div()
        .id(eid)
        .debug_selector(move || debug_id.clone())
        .cursor_pointer()
        .h(px(spx(ui_scale, LayoutSpec::ACTION_DOCK_HEIGHT)))
        .px(px(spx(ui_scale, 10.0)))
        .rounded(px(spx(ui_scale, LayoutSpec::ACTION_DOCK_RADIUS)))
        .bg(palette.accent_blue)
        .hover(|s| s.opacity(0.92))
        .flex()
        .items_center()
        .justify_center()
        .gap(px(spx(ui_scale, 5.0)))
        .flex_shrink_0()
        .text_size(px(spx(ui_scale, DsType::SUB_PX)))
        .line_height(px(spx(ui_scale, DsType::SUB_LH)))
        .font_weight(FontWeight::MEDIUM)
        .text_color(palette.accent_on_primary)
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            reset_blind_drag_click_guard();
            cx.stop_propagation();
        })
        .on_click(move |ev, win, cx| {
            if !was_blind_drag_consumed() {
                on_click(ev, win, cx);
            }
        })
        .when_some(icon, |el, ic| {
            el.child(app_icon(ic, spx(ui_scale, 12.0), palette.accent_on_primary))
        })
        .child(label.to_owned())
        .into_any_element()
}

/// Secondary card-elevated (`bg_subcard` + subtle pill shadow) labeled button (`h=26, r=7`) inside an Action Dock.
pub fn action_dock_secondary_btn(
    id: impl Into<ElementId>,
    icon: Option<AnyElement>,
    label: &str,
    danger: bool,
    ui_scale: f32,
    palette: &ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let (bg, fg) = if danger {
        (palette.accent_red_soft, palette.accent_red_ink)
    } else {
        (palette.bg_subcard, palette.text_secondary)
    };
    let shadows = palette.segmented_pill_shadows();
    let eid: ElementId = id.into();
    let debug_id = eid.to_string();
    div()
        .id(eid)
        .debug_selector(move || debug_id.clone())
        .cursor_pointer()
        .h(px(spx(ui_scale, LayoutSpec::ACTION_DOCK_HEIGHT)))
        .px(px(spx(ui_scale, 10.0)))
        .rounded(px(spx(ui_scale, LayoutSpec::ACTION_DOCK_RADIUS)))
        .bg(bg)
        .when(!danger, |el| el.shadow(shadows))
        .hover(|s| s.opacity(0.88))
        .flex()
        .items_center()
        .justify_center()
        .gap(px(spx(ui_scale, 5.0)))
        .flex_shrink_0()
        .text_size(px(spx(ui_scale, DsType::SUB_PX)))
        .line_height(px(spx(ui_scale, DsType::SUB_LH)))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            reset_blind_drag_click_guard();
            cx.stop_propagation();
        })
        .on_click(move |ev, win, cx| {
            if !was_blind_drag_consumed() {
                on_click(ev, win, cx);
            }
        })
        .when_some(icon, |el, ic| el.child(ic))
        .child(label.to_owned())
        .into_any_element()
}

/// Soft-blue accent button (`h=26, r=7, bg=accent_blue_soft, fg=accent_blue_ink`) inside an Action Dock,
/// used for contextual workflows such as opening the text cleaning & transform popover.
pub fn action_dock_soft_btn(
    id: impl Into<ElementId>,
    icon: Option<AnyElement>,
    label: &str,
    ui_scale: f32,
    palette: &ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let eid: ElementId = id.into();
    let debug_id = eid.to_string();
    div()
        .id(eid)
        .debug_selector(move || debug_id.clone())
        .cursor_pointer()
        .h(px(spx(ui_scale, LayoutSpec::ACTION_DOCK_HEIGHT)))
        .px(px(spx(ui_scale, 10.0)))
        .rounded(px(spx(ui_scale, LayoutSpec::ACTION_DOCK_RADIUS)))
        .bg(palette.accent_blue_soft)
        .hover(|s| s.opacity(0.88))
        .flex()
        .items_center()
        .justify_center()
        .gap(px(spx(ui_scale, 5.0)))
        .flex_shrink_0()
        .text_size(px(spx(ui_scale, DsType::SUB_PX)))
        .line_height(px(spx(ui_scale, DsType::SUB_LH)))
        .font_weight(FontWeight::MEDIUM)
        .text_color(palette.accent_blue_ink)
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            reset_blind_drag_click_guard();
            cx.stop_propagation();
        })
        .on_click(move |ev, win, cx| {
            if !was_blind_drag_consumed() {
                on_click(ev, win, cx);
            }
        })
        .when_some(icon, |el, ic| el.child(ic))
        .when(!label.is_empty(), |el| el.child(label.to_owned()))
        .into_any_element()
}

/// Square `26x26 r=7` card-elevated (or tinted/danger) icon button inside an Action Dock.
pub fn action_dock_icon_btn(
    id: impl Into<ElementId>,
    icon: AnyElement,
    danger: bool,
    active_tint: Option<(Hsla, Hsla)>,
    ui_scale: f32,
    palette: &ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let is_elevated_neutral = active_tint.is_none() && !danger;
    let bg = if let Some((abg, _)) = active_tint {
        abg
    } else if danger {
        palette.accent_red_soft
    } else {
        palette.bg_subcard
    };
    let shadows = palette.segmented_pill_shadows();
    let eid: ElementId = id.into();
    let debug_id = eid.to_string();
    div()
        .id(eid)
        .debug_selector(move || debug_id.clone())
        .cursor_pointer()
        .size(px(spx(ui_scale, LayoutSpec::ACTION_DOCK_HEIGHT)))
        .rounded(px(spx(ui_scale, LayoutSpec::ACTION_DOCK_RADIUS)))
        .bg(bg)
        .when(is_elevated_neutral, |el| el.shadow(shadows))
        .hover(|s| s.opacity(0.88))
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            reset_blind_drag_click_guard();
            cx.stop_propagation();
        })
        .on_click(move |ev, win, cx| {
            if !was_blind_drag_consumed() {
                on_click(ev, win, cx);
            }
        })
        .child(icon)
        .into_any_element()
}

/// Exact per-view geometry preset for the shared `SeamlessListRow` SSOT container.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SeamlessRowGeometry {
    pub base_height: f32,
    pub radius: f32,
    pub pad_top: f32,
    pub pad_right: f32,
    pub pad_bottom: f32,
    pub pad_left: f32,
    pub item_gap: f32,
    pub micro_btn_size: f32,
}

impl SeamlessRowGeometry {
    /// Dual-pane main history list row (`w=280, h=46, r=8, p=[6,8,6,10], g=8, btn=18`).
    pub const DUAL_HISTORY: Self = Self {
        base_height: LayoutSpec::LIST_ROW_HEIGHT,
        radius: LayoutSpec::LIST_ROW_RADIUS,
        pad_top: 6.0,
        pad_right: 8.0,
        pad_bottom: 6.0,
        pad_left: 10.0,
        item_gap: 8.0,
        micro_btn_size: 18.0,
    };

    /// Dual-pane account vault list row (`w=280, h=46, r=8, p=[6,8,6,10], g=8, btn=18`).
    pub const DUAL_VAULT: Self = Self {
        base_height: LayoutSpec::LIST_ROW_VAULT_HEIGHT,
        ..Self::DUAL_HISTORY
    };

    /// Slim quick-paste list row (`w=280, h=46, r=8, p=[6,8,6,10], g=8, btn=18`).
    pub const SLIM_QUICK_PASTE: Self = Self {
        base_height: LayoutSpec::LIST_ROW_SLIM_HEIGHT,
        ..Self::DUAL_HISTORY
    };

    /// Slim account row (`w=280, h=46, r=8, p=[6,8,6,10], g=8, btn=18`).
    pub const SLIM_ACCOUNT: Self = Self {
        base_height: LayoutSpec::LIST_ROW_SLIM_ACCOUNT_HEIGHT,
        ..Self::SLIM_QUICK_PASTE
    };

    /// Compact single-line geek row (`h=31, r=7, p=[0,8,0,10], g=6, btn=18`).
    pub const COMPACT_SINGLE_31: Self = Self {
        base_height: LayoutSpec::LIST_ROW_COMPACT_SINGLE_HEIGHT,
        radius: LayoutSpec::LIST_ROW_COMPACT_RADIUS,
        pad_top: 0.0,
        pad_right: 8.0,
        pad_bottom: 0.0,
        pad_left: 10.0,
        item_gap: 6.0,
        micro_btn_size: 18.0,
    };
}

/// Constructs the shared borderless `SeamlessListRow` outer frame with exact per-view
/// geometry, zero vertical selection bar, `#E8F1FF` selected fill, and `#F3F6FA` hover fill.
pub fn seamless_list_row_shell(
    id: impl Into<ElementId>,
    geom: SeamlessRowGeometry,
    scaled_height: f32,
    selected: bool,
    hovered: bool,
    ui_scale: f32,
    palette: &ThemePalette,
) -> Stateful<Div> {
    let fill = if selected {
        palette.bg_selected
    } else if hovered {
        palette.bg_hover
    } else {
        gpui_kit::transparent_black()
    };
    let hover_bg = if selected {
        palette.bg_selected
    } else {
        palette.bg_hover
    };

    let v_pad_scale = ui_scale.min(1.0);

    div()
        .id(id)
        .w_full()
        .h(px(scaled_height))
        .rounded(px(spx(ui_scale, geom.radius)))
        .bg(fill)
        .hover(move |s| s.bg(hover_bg))
        .pt(px(spx(v_pad_scale, geom.pad_top)))
        .pr(px(spx(ui_scale, geom.pad_right)))
        .pb(px(spx(v_pad_scale, geom.pad_bottom)))
        .pl(px(spx(ui_scale, geom.pad_left)))
        .flex()
        .items_center()
        .gap(px(spx(ui_scale, geom.item_gap)))
        .cursor_pointer()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_dock_breakpoints_follow_three_tier_contract() {
        assert_eq!(
            ActionDockTier::from_right_pane_width(350.0, 1.0),
            ActionDockTier::Compact
        );
        assert_eq!(
            ActionDockTier::from_right_pane_width(422.0, 1.0),
            ActionDockTier::Standard
        );
        assert_eq!(
            ActionDockTier::from_right_pane_width(500.0, 1.0),
            ActionDockTier::Wide
        );
        // Under 125% UiScale, thresholds scale proportionally.
        assert_eq!(
            ActionDockTier::from_right_pane_width(422.0 * 1.25, 1.25),
            ActionDockTier::Standard
        );
    }

    #[test]
    fn seamless_row_presets_match_exact_per_frame_heights() {
        assert_eq!(SeamlessRowGeometry::DUAL_HISTORY.base_height, 46.0);
        assert_eq!(SeamlessRowGeometry::DUAL_HISTORY.pad_left, 10.0);
        assert_eq!(SeamlessRowGeometry::DUAL_HISTORY.pad_right, 8.0);
        assert_eq!(SeamlessRowGeometry::DUAL_HISTORY.micro_btn_size, 18.0);
        assert_eq!(SeamlessRowGeometry::DUAL_VAULT.base_height, 46.0);
        assert_eq!(SeamlessRowGeometry::SLIM_QUICK_PASTE.base_height, 46.0);
        assert_eq!(SeamlessRowGeometry::SLIM_QUICK_PASTE.micro_btn_size, 18.0);
        assert_eq!(
            SeamlessRowGeometry::SLIM_QUICK_PASTE,
            SeamlessRowGeometry::DUAL_HISTORY
        );
        assert_eq!(SeamlessRowGeometry::SLIM_ACCOUNT.base_height, 46.0);
        assert_eq!(SeamlessRowGeometry::COMPACT_SINGLE_31.base_height, 31.0);
        assert_eq!(SeamlessRowGeometry::COMPACT_SINGLE_31.radius, 7.0);
    }
}
