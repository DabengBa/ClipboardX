//! Width-budgeted responsive bottom Action Dock for the right preview island.
//!
//! Keeps every dual-pane action (Paste, contextual secondaries, Pin to Screen, Top Pin,
//! Favorite, Group/Note, Edit, and Delete) continuously reachable without horizontal clipping
//! or overflow popups across narrow, standard, and wide dual-pane widths.

use std::rc::Rc;

use cbx_config::i18n::is_zh_locale;

use cbx_domain::{ClipItem, ClipKind, DsRadius, DsType, LayoutSpec, SmartSubtype};
use cbx_ui_primitives::{
    AppIcon, COMPACT_TOOLTIP_SHOW_DELAY, KitIcon, ThemePalette, action_dock_secondary_btn,
    action_dock_soft_btn, app_icon, build_compact_tooltip, kit_icon, reset_blind_drag_click_guard,
    spx, was_blind_drag_consumed,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, ClickEvent, FontWeight, Hsla, MouseButton, SharedString, Window, div, px,
};

use super::{PreparedPreview, PreviewCallbacks, PreviewRenderProps};

/// Responsive label/icon collapse tier for the right-pane Action Dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DockSecondaryStyle {
    /// Primary CTA + full labeled secondary buttons + `26px` right-cluster icons.
    FullLabels,
    /// Primary CTA + one labeled secondary button + one `26px` icon secondary + `26px` right icons.
    OneSecondaryLabel,
    /// Compact labeled primary CTA + `24px` icon secondaries + `24px` right icons.
    CompactIcons,
    /// Ultra-narrow pane: compact or icon-only primary CTA + `22px` icons across all actions.
    UltraCompactIcons,
}

/// Deterministic pixel-budgeted layout metrics for the dual-pane right Action Dock.
///
/// Guarantees every action (including Group, Edit, and Delete) remains accessible without
/// horizontal clipping across narrow, standard, and stretched dual-pane widths.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PreviewDockLayout {
    pub(crate) style: DockSecondaryStyle,
    pub(crate) primary_icon_only: bool,
    pub(crate) primary_show_icon: bool,
    pub(crate) primary_pad_x: f32,
    /// Unified button height shared strictly across the primary Paste CTA, secondary buttons,
    /// and every right-cluster icon control (`26.0`, `24.0`, or `22.0`).
    pub(crate) control_height: f32,
    pub(crate) left_gap: f32,
    pub(crate) right_gap: f32,
    pub(crate) dock_gap: f32,
    pub(crate) estimated_total_width: f32,
    pub(crate) may_wrap: bool,
}

impl PreviewDockLayout {
    /// Right preview island horizontal padding (`14px` left + `14px` right).
    pub(crate) const ISLAND_HORIZONTAL_PAD: f32 = 28.0;

    /// Computes the tightest responsive dock configuration whose worst-case bilingual button width
    /// fits within the live right preview island inner width without hiding or clipping controls.
    pub(crate) fn compute(
        right_pane_width: f32,
        ui_scale: f32,
        left_secondary_count: usize,
        has_edit_action: bool,
    ) -> Self {
        let scale = if ui_scale.is_finite() {
            ui_scale.max(0.5)
        } else {
            1.0
        };
        let normalized_right = if right_pane_width.is_finite() {
            (right_pane_width / scale).max(0.0)
        } else {
            LayoutSpec::RIGHT_PREVIEW_WIDTH
        };
        let inner_w = (normalized_right - Self::ISLAND_HORIZONTAL_PAD).max(0.0);
        let right_count = if has_edit_action { 6.0 } else { 5.0 };
        let sec_count = (left_secondary_count.min(2)) as f32;

        // Tier 1: Full labeled buttons + 26px right icons (matches default 732px dual pane: 422 - 28 = 394px).
        let right_w_26 = right_count * 26.0 + (right_count - 1.0) * 4.0;
        let full_left_w = match left_secondary_count {
            0 => 68.0,
            1 => 152.0,
            _ => 206.0,
        };
        let full_total = full_left_w + 6.0 + right_w_26;
        if inner_w >= full_total {
            return Self {
                style: DockSecondaryStyle::FullLabels,
                primary_icon_only: false,
                primary_show_icon: true,
                primary_pad_x: 9.0,
                control_height: LayoutSpec::ACTION_DOCK_HEIGHT,
                left_gap: 5.0,
                right_gap: 4.0,
                dock_gap: 6.0,
                estimated_total_width: full_total,
                may_wrap: false,
            };
        }

        // Tier 2: When two left secondaries exist, keep the key one labeled and fold the auxiliary
        // one into a 26px tooltip icon button.
        if left_secondary_count >= 2 {
            let one_left_w = 66.0 + 4.0 + 26.0 + 4.0 + 64.0;
            let one_total = one_left_w + 6.0 + right_w_26;
            if inner_w >= one_total {
                return Self {
                    style: DockSecondaryStyle::OneSecondaryLabel,
                    primary_icon_only: false,
                    primary_show_icon: true,
                    primary_pad_x: 9.0,
                    control_height: LayoutSpec::ACTION_DOCK_HEIGHT,
                    left_gap: 4.0,
                    right_gap: 4.0,
                    dock_gap: 6.0,
                    estimated_total_width: one_total,
                    may_wrap: false,
                };
            }
        }

        // Tier 3: Compact labeled primary CTA + 24px icon secondaries + 24px right icons.
        let right_w_24 = right_count * 24.0 + (right_count - 1.0) * 3.0;
        let compact_left_w = 60.0 + sec_count * (24.0 + 3.0);
        let compact_total = compact_left_w + 4.0 + right_w_24;
        if inner_w >= compact_total {
            return Self {
                style: DockSecondaryStyle::CompactIcons,
                primary_icon_only: false,
                primary_show_icon: true,
                primary_pad_x: 8.0,
                control_height: 24.0,
                left_gap: 3.0,
                right_gap: 3.0,
                dock_gap: 4.0,
                estimated_total_width: compact_total,
                may_wrap: false,
            };
        }

        // Tier 4: Ultra-narrow pane (< 307px for editable text): 22px icons across both clusters.
        // Drop the primary icon first so the short label stays readable; fall back to a 24px
        // icon-only CTA below 240px inner width, and permit clean multi-row wrapping only if even
        // the 218px icon floor cannot fit.
        let right_w_22 = right_count * 22.0 + (right_count - 1.0) * 2.0;
        let sec_w_22 = sec_count * (22.0 + 2.0);
        let text_only_primary_total = 46.0 + sec_w_22 + 4.0 + right_w_22;
        if inner_w >= text_only_primary_total {
            return Self {
                style: DockSecondaryStyle::UltraCompactIcons,
                primary_icon_only: false,
                primary_show_icon: false,
                primary_pad_x: 7.0,
                control_height: 22.0,
                left_gap: 2.0,
                right_gap: 2.0,
                dock_gap: 4.0,
                estimated_total_width: text_only_primary_total,
                may_wrap: false,
            };
        }

        let icon_only_primary_total = 22.0 + sec_w_22 + 4.0 + right_w_22;
        Self {
            style: DockSecondaryStyle::UltraCompactIcons,
            primary_icon_only: true,
            primary_show_icon: true,
            primary_pad_x: 0.0,
            control_height: 22.0,
            left_gap: 2.0,
            right_gap: 2.0,
            dock_gap: 4.0,
            estimated_total_width: icon_only_primary_total,
            may_wrap: inner_w + 0.5 < icon_only_primary_total,
        }
    }
}

/// Estimates the unscaled logical height occupied by the right-pane Action Dock for text items
/// so anchored popovers (such as the text cleaning card) clear the dock even when it wraps.
pub(crate) fn estimate_text_action_dock_height_unscaled(
    right_pane_width: f32,
    ui_scale: f32,
) -> f32 {
    let layout = PreviewDockLayout::compute(right_pane_width, ui_scale, 2, true);
    if layout.may_wrap {
        layout.control_height * 2.0 + 4.0
    } else {
        layout.control_height
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "adaptive dock icon button binds id, glyph, dimensions, semantic styling, tooltip, scale, palette, and click handler"
)]
fn adaptive_dock_icon_btn(
    id: &'static str,
    icon: AnyElement,
    size_px: f32,
    danger: bool,
    active_tint: Option<(Hsla, Hsla)>,
    tooltip_text: String,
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
    let radius = if size_px < LayoutSpec::ACTION_DOCK_HEIGHT {
        DsRadius::PILL
    } else {
        LayoutSpec::ACTION_DOCK_RADIUS
    };
    let tip_label: SharedString = tooltip_text.into();
    let tip_palette = palette.clone();
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .cursor_pointer()
        .size(px(spx(ui_scale, size_px)))
        .rounded(px(spx(ui_scale, radius)))
        .bg(bg)
        .when(is_elevated_neutral, |el| el.shadow(shadows))
        .hover(|s| s.opacity(0.88))
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .tooltip_show_delay(COMPACT_TOOLTIP_SHOW_DELAY)
        .tooltip(move |_, cx| {
            build_compact_tooltip(tip_label.clone(), None, ui_scale, tip_palette.clone(), cx)
        })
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

fn adaptive_dock_primary_btn(
    id: &'static str,
    label: &str,
    layout: &PreviewDockLayout,
    ui_scale: f32,
    palette: &ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let tip_label: SharedString = label.to_owned().into();
    let tip_palette = palette.clone();
    let radius = if layout.control_height < LayoutSpec::ACTION_DOCK_HEIGHT {
        DsRadius::PILL
    } else {
        LayoutSpec::ACTION_DOCK_RADIUS
    };
    let mut btn = div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .cursor_pointer()
        .h(px(spx(ui_scale, layout.control_height)))
        .rounded(px(spx(ui_scale, radius)))
        .bg(palette.accent_blue)
        .hover(|s| s.opacity(0.92))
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
        });

    let primary_icon_px = if layout.control_height <= 22.0 {
        11.5
    } else {
        12.0
    };
    if layout.primary_icon_only {
        btn = btn
            .w(px(spx(ui_scale, layout.control_height)))
            .tooltip_show_delay(COMPACT_TOOLTIP_SHOW_DELAY)
            .tooltip(move |_, cx| {
                build_compact_tooltip(tip_label.clone(), None, ui_scale, tip_palette.clone(), cx)
            })
            .child(app_icon(
                AppIcon::Paste,
                spx(ui_scale, primary_icon_px),
                palette.accent_on_primary,
            ));
    } else {
        let (text_px, line_h) = if layout.control_height <= 22.0 {
            (DsType::CAPTION_PX, DsType::CAPTION_LH)
        } else {
            (DsType::SUB_PX, DsType::SUB_LH)
        };
        btn = btn
            .px(px(spx(ui_scale, layout.primary_pad_x)))
            .gap(px(spx(ui_scale, 4.5)))
            .text_size(px(spx(ui_scale, text_px)))
            .line_height(px(spx(ui_scale, line_h)))
            .font_weight(FontWeight::MEDIUM)
            .text_color(palette.accent_on_primary)
            .when(layout.primary_show_icon, |el| {
                el.child(app_icon(
                    AppIcon::Paste,
                    spx(ui_scale, primary_icon_px),
                    palette.accent_on_primary,
                ))
            })
            .child(label.to_owned());
    }
    btn.into_any_element()
}

fn clean_action_right_cluster(
    item: &ClipItem,
    layout: &PreviewDockLayout,
    palette: &ThemePalette,
    props: &PreviewRenderProps<'_>,
    callbacks: &PreviewCallbacks,
) -> AnyElement {
    let ui_scale = props.ui_scale;
    let id = item.summary.id;
    let is_color = item.summary.subtype == SmartSubtype::Color;
    let is_favorited = item.summary.is_favorite;
    let is_top_pinned = item.summary.is_top_pinned();
    let has_alias_or_group = !item.summary.alias.trim().is_empty()
        || item.summary.group_id.is_some()
        || !item.summary.tags.is_empty();
    let is_editable_text =
        matches!(item.summary.kind, ClipKind::Text | ClipKind::RichText) && !is_color;
    let ic_btn = spx(
        ui_scale,
        if layout.control_height <= 22.0 {
            11.5
        } else if layout.control_height <= 24.0 {
            12.5
        } else {
            13.0
        },
    );

    let on_fav = Rc::clone(&callbacks.on_toggle_pin);
    let on_top_pin = Rc::clone(&callbacks.on_toggle_top_pin);
    let on_pin_screen = Rc::clone(&callbacks.on_pin_to_screen);
    let on_alias = Rc::clone(&callbacks.on_edit_alias);
    let on_edit = Rc::clone(&callbacks.on_edit_content);
    let on_del = Rc::clone(&callbacks.on_delete);
    let pin_tip = if is_top_pinned {
        cbx_config::t!("preview.unpin_top").to_string()
    } else {
        cbx_config::t!("preview.pin_top").to_string()
    };

    // Always expose every right-cluster action ([PinScreen][TopPin][Favorite][Group][Edit][Delete])
    // across all dual-pane widths since dual-pane omits overflow/context popups.
    let mut right_group = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(spx(ui_scale, layout.right_gap)))
        .child(adaptive_dock_icon_btn(
            "preview-act-pin-screen",
            app_icon(AppIcon::PinScreen, ic_btn, palette.text_muted),
            layout.control_height,
            false,
            None,
            cbx_config::t!("context_menu.pin_to_screen").to_string(),
            ui_scale,
            palette,
            move |_, _, _| on_pin_screen(id),
        ))
        .child(adaptive_dock_icon_btn(
            "preview-act-top-pin",
            kit_icon(
                KitIcon::Pin,
                ic_btn,
                if is_top_pinned {
                    palette.accent_blue_ink
                } else {
                    palette.text_muted
                },
            ),
            layout.control_height,
            false,
            is_top_pinned.then_some((palette.accent_blue_soft, palette.accent_blue_ink)),
            pin_tip,
            ui_scale,
            palette,
            move |_, _, cx| on_top_pin(id, is_top_pinned, cx),
        ))
        .child(adaptive_dock_icon_btn(
            "preview-act-favorite",
            kit_icon(
                if is_favorited {
                    KitIcon::StarFill
                } else {
                    KitIcon::Star
                },
                ic_btn,
                if is_favorited {
                    palette.accent_amber
                } else {
                    palette.text_muted
                },
            ),
            layout.control_height,
            false,
            is_favorited.then_some((palette.accent_amber_soft, palette.accent_amber)),
            cbx_config::t!("filter.favorites").to_string(),
            ui_scale,
            palette,
            move |_, _, _| on_fav(id),
        ))
        .child(adaptive_dock_icon_btn(
            "preview-act-alias",
            kit_icon(
                KitIcon::Folder,
                ic_btn,
                if has_alias_or_group {
                    palette.accent_blue_ink
                } else {
                    palette.text_muted
                },
            ),
            layout.control_height,
            false,
            has_alias_or_group.then_some((palette.accent_blue_soft, palette.accent_blue_ink)),
            cbx_config::t!("context_menu.organize_item").to_string(),
            ui_scale,
            palette,
            move |_, win, cx| on_alias(win, cx),
        ));

    if is_editable_text {
        right_group = right_group.child(adaptive_dock_icon_btn(
            "preview-act-edit",
            app_icon(AppIcon::Edit, ic_btn, palette.text_muted),
            layout.control_height,
            false,
            None,
            cbx_config::t!("context_menu.edit_content").to_string(),
            ui_scale,
            palette,
            move |_, win, cx| on_edit(win, cx),
        ));
    }
    right_group = right_group.child(adaptive_dock_icon_btn(
        "preview-act-del",
        kit_icon(KitIcon::Trash, ic_btn, palette.accent_red_ink),
        layout.control_height,
        true,
        None,
        cbx_config::t!("context_menu.delete").to_string(),
        ui_scale,
        palette,
        move |_, _, cx| on_del(id, cx),
    ));
    right_group.into_any_element()
}

fn append_selected_snippet_actions<T: ParentElement>(
    mut left_group: T,
    layout: &PreviewDockLayout,
    palette: &ThemePalette,
    props: &PreviewRenderProps<'_>,
    callbacks: &PreviewCallbacks,
) -> T {
    let ui_scale = props.ui_scale;
    let ic_sm = spx(ui_scale, 12.0);
    let ic_btn = spx(
        ui_scale,
        if layout.control_height <= 22.0 {
            11.5
        } else if layout.control_height <= 24.0 {
            12.5
        } else {
            13.0
        },
    );

    let on_copy_snippet = Rc::clone(&callbacks.on_copy_snippet);
    let Some(snippet) = props.selected_snippet.clone() else {
        return left_group;
    };
    let selected_copied = props.copied_badge == Some("preview-copy-selected");
    let label = if selected_copied {
        format!("{} ✓", cbx_config::t!("preview.copied"))
    } else {
        cbx_config::t!("preview.copy_selected").to_string()
    };
    let cb = Rc::clone(&on_copy_snippet);
    if matches!(
        layout.style,
        DockSecondaryStyle::FullLabels | DockSecondaryStyle::OneSecondaryLabel
    ) {
        left_group = left_group.child(action_dock_secondary_btn(
            "preview-act-copy-selected",
            Some(app_icon(
                AppIcon::Copy,
                ic_sm,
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
    } else {
        left_group = left_group.child(adaptive_dock_icon_btn(
            "preview-act-copy-selected",
            app_icon(AppIcon::Copy, ic_btn, palette.accent_blue_ink),
            layout.control_height,
            false,
            Some((palette.accent_blue_soft, palette.accent_blue_ink)),
            label,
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
    left_group
}

fn append_url_secondary_actions<T: ParentElement>(
    mut left_group: T,
    layout: &PreviewDockLayout,
    palette: &ThemePalette,
    item: &ClipItem,
    prep: &PreparedPreview,
    props: &PreviewRenderProps<'_>,
    callbacks: &PreviewCallbacks,
) -> T {
    let ui_scale = props.ui_scale;
    let ic_sm = spx(ui_scale, 12.0);
    let ic_btn = spx(
        ui_scale,
        if layout.control_height <= 22.0 {
            11.5
        } else if layout.control_height <= 24.0 {
            12.5
        } else {
            13.0
        },
    );

    let on_copy_snippet = Rc::clone(&callbacks.on_copy_snippet);
    let on_open_url = Rc::clone(&callbacks.on_open_url);
    let clean_url = if prep.url_clean.is_empty() {
        item.full_text.trim().to_owned()
    } else {
        prep.url_clean.clone()
    };
    let open_target = clean_url.clone();
    let open_label = cbx_config::t!("preview.url_open_short").to_string();
    let clean_copied = props.copied_badge == Some("url-btn-clean");
    let clean_label = if clean_copied {
        format!("{} ✓", cbx_config::t!("preview.copied"))
    } else {
        cbx_config::t!("preview.url_clean_short").to_string()
    };
    let clean_tip = cbx_config::t!("preview.semantic_clean_url").to_string();
    match layout.style {
        DockSecondaryStyle::FullLabels => {
            left_group = left_group
                .child(action_dock_secondary_btn(
                    "url-btn-open",
                    Some(app_icon(AppIcon::External, ic_sm, palette.text_secondary)),
                    &open_label,
                    false,
                    ui_scale,
                    palette,
                    move |_, _, _| on_open_url(open_target.clone()),
                ))
                .child(action_dock_secondary_btn(
                    "url-btn-clean",
                    None,
                    &clean_label,
                    false,
                    ui_scale,
                    palette,
                    move |_, _, cx| {
                        on_copy_snippet(SharedString::from("url-btn-clean"), clean_url.clone(), cx)
                    },
                ));
        }
        DockSecondaryStyle::OneSecondaryLabel => {
            left_group = left_group
                .child(action_dock_secondary_btn(
                    "url-btn-open",
                    Some(app_icon(AppIcon::External, ic_sm, palette.text_secondary)),
                    &open_label,
                    false,
                    ui_scale,
                    palette,
                    move |_, _, _| on_open_url(open_target.clone()),
                ))
                .child(adaptive_dock_icon_btn(
                    "url-btn-clean",
                    app_icon(
                        AppIcon::Link,
                        ic_btn,
                        if clean_copied {
                            palette.accent_green_ink
                        } else {
                            palette.text_secondary
                        },
                    ),
                    layout.control_height,
                    false,
                    clean_copied.then_some((palette.accent_green_soft, palette.accent_green_ink)),
                    clean_tip,
                    ui_scale,
                    palette,
                    move |_, _, cx| {
                        on_copy_snippet(SharedString::from("url-btn-clean"), clean_url.clone(), cx)
                    },
                ));
        }
        DockSecondaryStyle::CompactIcons | DockSecondaryStyle::UltraCompactIcons => {
            left_group = left_group
                .child(adaptive_dock_icon_btn(
                    "url-btn-open",
                    app_icon(AppIcon::External, ic_btn, palette.text_secondary),
                    layout.control_height,
                    false,
                    None,
                    open_label,
                    ui_scale,
                    palette,
                    move |_, _, _| on_open_url(open_target.clone()),
                ))
                .child(adaptive_dock_icon_btn(
                    "url-btn-clean",
                    app_icon(
                        AppIcon::Link,
                        ic_btn,
                        if clean_copied {
                            palette.accent_green_ink
                        } else {
                            palette.text_secondary
                        },
                    ),
                    layout.control_height,
                    false,
                    clean_copied.then_some((palette.accent_green_soft, palette.accent_green_ink)),
                    clean_tip,
                    ui_scale,
                    palette,
                    move |_, _, cx| {
                        on_copy_snippet(SharedString::from("url-btn-clean"), clean_url.clone(), cx)
                    },
                ));
        }
    }
    left_group
}

fn append_ocr_actions<T: ParentElement>(
    mut left_group: T,
    layout: &PreviewDockLayout,
    palette: &ThemePalette,
    item: &ClipItem,
    props: &PreviewRenderProps<'_>,
    callbacks: &PreviewCallbacks,
) -> T {
    let ui_scale = props.ui_scale;
    let id = item.summary.id;
    let zh = is_zh_locale();
    let ocr_trimmed = item.summary.ocr_text.trim();
    let has_ocr = !ocr_trimmed.is_empty();
    let ic_sm = spx(ui_scale, 12.0);
    let ic_btn = spx(
        ui_scale,
        if layout.control_height <= 22.0 {
            11.5
        } else if layout.control_height <= 24.0 {
            12.5
        } else {
            13.0
        },
    );
    let on_copy_snippet = Rc::clone(&callbacks.on_copy_snippet);
    let on_run_ocr = Rc::clone(&callbacks.on_run_ocr);
    if has_ocr {
        let ocr_copied = props.copied_badge == Some("dock-copy-ocr");
        let ocr_val = ocr_trimmed.to_owned();
        let cb = Rc::clone(&on_copy_snippet);
        let label = if ocr_copied {
            format!("{} ✓", cbx_config::t!("preview.copied"))
        } else if zh {
            "复制 OCR".to_owned()
        } else {
            "Copy OCR".to_owned()
        };
        if matches!(
            layout.style,
            DockSecondaryStyle::FullLabels | DockSecondaryStyle::OneSecondaryLabel
        ) {
            left_group = left_group.child(action_dock_secondary_btn(
                "preview-act-copy-ocr",
                Some(app_icon(AppIcon::Copy, ic_sm, palette.text_secondary)),
                &label,
                false,
                ui_scale,
                palette,
                move |_, _, cx| cb(SharedString::from("dock-copy-ocr"), ocr_val.clone(), cx),
            ));
        } else {
            left_group = left_group.child(adaptive_dock_icon_btn(
                "preview-act-copy-ocr",
                app_icon(AppIcon::Copy, ic_btn, palette.text_secondary),
                layout.control_height,
                false,
                ocr_copied.then_some((palette.accent_green_soft, palette.accent_green_ink)),
                cbx_config::t!("context_menu.copy_ocr").to_string(),
                ui_scale,
                palette,
                move |_, _, cx| cb(SharedString::from("dock-copy-ocr"), ocr_val.clone(), cx),
            ));
        }
    } else if props.ocr_engine_available && !props.ocr_running {
        let run_label = cbx_config::t!("preview.ocr_run").to_string();
        if matches!(
            layout.style,
            DockSecondaryStyle::FullLabels | DockSecondaryStyle::OneSecondaryLabel
        ) {
            left_group = left_group.child(action_dock_secondary_btn(
                "preview-act-run-ocr",
                Some(kit_icon(KitIcon::ScanText, ic_sm, palette.text_secondary)),
                &run_label,
                false,
                ui_scale,
                palette,
                move |_, _, _| on_run_ocr(id),
            ));
        } else {
            left_group = left_group.child(adaptive_dock_icon_btn(
                "preview-act-run-ocr",
                kit_icon(KitIcon::ScanText, ic_btn, palette.text_secondary),
                layout.control_height,
                false,
                None,
                run_label,
                ui_scale,
                palette,
                move |_, _, _| on_run_ocr(id),
            ));
        }
    }
    left_group
}

fn append_plain_clean_actions<T: ParentElement>(
    mut left_group: T,
    layout: &PreviewDockLayout,
    palette: &ThemePalette,
    item: &ClipItem,
    props: &PreviewRenderProps<'_>,
    callbacks: &PreviewCallbacks,
) -> T {
    let ui_scale = props.ui_scale;
    let id = item.summary.id;
    let ic_sm = spx(ui_scale, 12.0);
    let ic_btn = spx(
        ui_scale,
        if layout.control_height <= 22.0 {
            11.5
        } else if layout.control_height <= 24.0 {
            12.5
        } else {
            13.0
        },
    );
    let on_paste_plain = Rc::clone(&callbacks.on_paste);
    let on_toggle_clean = Rc::clone(&callbacks.on_toggle_text_clean);
    let plain_label = cbx_config::t!("footer.paste_plain").to_string();
    let plain_tip = cbx_config::t!("context_menu.paste_plain").to_string();
    let clean_label = cbx_config::t!("preview.clean_short").to_string();
    let clean_tip = cbx_config::t!("context_menu.clean_and_transform").to_string();
    match layout.style {
        DockSecondaryStyle::FullLabels => {
            left_group = left_group
                .child(action_dock_secondary_btn(
                    "preview-act-paste-plain",
                    Some(app_icon(AppIcon::Text, ic_sm, palette.text_secondary)),
                    &plain_label,
                    false,
                    ui_scale,
                    palette,
                    move |_, _, cx| on_paste_plain(id, true, cx),
                ))
                .child(action_dock_soft_btn(
                    "preview-act-clean",
                    Some(app_icon(AppIcon::Sparkles, ic_sm, palette.accent_blue_ink)),
                    &clean_label,
                    ui_scale,
                    palette,
                    move |_, _, cx| on_toggle_clean(cx),
                ));
        }
        DockSecondaryStyle::OneSecondaryLabel => {
            left_group = left_group
                .child(adaptive_dock_icon_btn(
                    "preview-act-paste-plain",
                    app_icon(AppIcon::Text, ic_btn, palette.text_secondary),
                    layout.control_height,
                    false,
                    None,
                    plain_tip,
                    ui_scale,
                    palette,
                    move |_, _, cx| on_paste_plain(id, true, cx),
                ))
                .child(action_dock_soft_btn(
                    "preview-act-clean",
                    Some(app_icon(AppIcon::Sparkles, ic_sm, palette.accent_blue_ink)),
                    &clean_label,
                    ui_scale,
                    palette,
                    move |_, _, cx| on_toggle_clean(cx),
                ));
        }
        DockSecondaryStyle::CompactIcons | DockSecondaryStyle::UltraCompactIcons => {
            left_group = left_group
                .child(adaptive_dock_icon_btn(
                    "preview-act-paste-plain",
                    app_icon(AppIcon::Text, ic_btn, palette.text_secondary),
                    layout.control_height,
                    false,
                    None,
                    plain_tip,
                    ui_scale,
                    palette,
                    move |_, _, cx| on_paste_plain(id, true, cx),
                ))
                .child(adaptive_dock_icon_btn(
                    "preview-act-clean",
                    app_icon(AppIcon::Sparkles, ic_btn, palette.accent_blue_ink),
                    layout.control_height,
                    false,
                    Some((palette.accent_blue_soft, palette.accent_blue_ink)),
                    clean_tip,
                    ui_scale,
                    palette,
                    move |_, _, cx| on_toggle_clean(cx),
                ));
        }
    }
    left_group
}

/// Renders the width-budgeted responsive bottom Action Dock (`h=26 r=7`, compacting smoothly to
/// `24px`/`22px` icon clusters on narrow panes without hiding Group/Edit/Delete or clipping edges).
pub(super) fn render_clean_action_bar(
    item: &ClipItem,
    prep: &PreparedPreview,
    props: &PreviewRenderProps<'_>,
    palette: &ThemePalette,
    callbacks: &PreviewCallbacks,
) -> AnyElement {
    let ui_scale = props.ui_scale;

    let id = item.summary.id;
    let is_image = item.summary.kind == ClipKind::Image;
    let is_files = item.summary.kind == ClipKind::Files;
    let is_color = item.summary.subtype == SmartSubtype::Color;
    let is_editable_text =
        matches!(item.summary.kind, ClipKind::Text | ClipKind::RichText) && !is_color;
    let is_url = is_editable_text && item.summary.subtype == SmartSubtype::Url;
    let ocr_trimmed = item.summary.ocr_text.trim();
    let has_ocr = !ocr_trimmed.is_empty();

    let left_secondary_count = if props.selected_snippet.is_some() {
        1
    } else if is_url {
        2
    } else if is_image {
        usize::from(has_ocr || (props.ocr_engine_available && !props.ocr_running))
    } else if !is_files && is_editable_text {
        2
    } else {
        0
    };
    let layout = PreviewDockLayout::compute(
        props.right_pane_width,
        ui_scale,
        left_secondary_count,
        is_editable_text,
    );

    let on_paste = Rc::clone(&callbacks.on_paste);

    let paste_label = cbx_config::t!("footer.key_paste").to_string();
    let mut left_group = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(spx(ui_scale, layout.left_gap)))
        .child(adaptive_dock_primary_btn(
            "preview-act-paste",
            &paste_label,
            &layout,
            ui_scale,
            palette,
            move |_, _, cx| on_paste(id, false, cx),
        ));

    if props.selected_snippet.is_some() {
        left_group =
            append_selected_snippet_actions(left_group, &layout, palette, props, callbacks);
    } else if is_url {
        left_group = append_url_secondary_actions(
            left_group, &layout, palette, item, prep, props, callbacks,
        );
    } else if is_image {
        left_group = append_ocr_actions(left_group, &layout, palette, item, props, callbacks);
    } else if !is_files && is_editable_text {
        left_group =
            append_plain_clean_actions(left_group, &layout, palette, item, props, callbacks);
    }

    let right_group = clean_action_right_cluster(item, &layout, palette, props, callbacks);

    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_x(px(spx(ui_scale, layout.dock_gap)))
        .gap_y(px(spx(ui_scale, 4.0)))
        .child(left_group)
        .child(right_group)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counterexample_narrow_dual_pane_250px_fits_all_nine_text_actions_without_clipping() {
        let layout = PreviewDockLayout::compute(250.0, 1.0, 2, true);
        assert_eq!(layout.style, DockSecondaryStyle::UltraCompactIcons);
        assert!(layout.primary_icon_only);
        assert_eq!(layout.control_height, 22.0);
        assert!(!layout.may_wrap);
        assert!(
            layout.estimated_total_width <= 250.0 - PreviewDockLayout::ISLAND_HORIZONTAL_PAD,
            "narrow 250px right pane must fit all 9 controls inside inner width without clipping: {layout:?}"
        );
    }

    #[test]
    fn counterexample_compact_and_ultra_compact_paste_button_matches_sibling_icon_height() {
        // Reproduces the 2px primary-button height step reported on narrow image/text panes.
        let compact = PreviewDockLayout::compute(320.0, 1.0, 1, false);
        assert_eq!(compact.style, DockSecondaryStyle::CompactIcons);
        assert_eq!(compact.control_height, 24.0);

        let ultra_text = PreviewDockLayout::compute(235.0, 1.0, 1, false);
        assert_eq!(ultra_text.style, DockSecondaryStyle::UltraCompactIcons);
        assert!(!ultra_text.primary_icon_only);
        assert_eq!(ultra_text.control_height, 22.0);

        let ultra_icon = PreviewDockLayout::compute(205.0, 1.0, 1, false);
        assert_eq!(ultra_icon.style, DockSecondaryStyle::UltraCompactIcons);
        assert!(ultra_icon.primary_icon_only);
        assert_eq!(ultra_icon.control_height, 22.0);
    }

    #[test]
    fn property_action_dock_fits_or_marks_wrap_monotonically_across_widths_and_scales() {
        for scale in [0.9_f32, 1.0, 1.15, 1.25, 1.5] {
            for left_sec in 0..=2 {
                for has_edit in [false, true] {
                    for w_norm in (180..=640).step_by(8) {
                        let right_w = w_norm as f32 * scale;
                        let layout = PreviewDockLayout::compute(right_w, scale, left_sec, has_edit);
                        let expected_h = match layout.style {
                            DockSecondaryStyle::FullLabels
                            | DockSecondaryStyle::OneSecondaryLabel => {
                                LayoutSpec::ACTION_DOCK_HEIGHT
                            }
                            DockSecondaryStyle::CompactIcons => 24.0,
                            DockSecondaryStyle::UltraCompactIcons => 22.0,
                        };
                        assert_eq!(
                            layout.control_height, expected_h,
                            "primary CTA and sibling icon buttons must share one strict control height"
                        );
                        let inner_w =
                            (w_norm as f32 - PreviewDockLayout::ISLAND_HORIZONTAL_PAD).max(0.0);
                        if !layout.may_wrap {
                            assert!(
                                layout.estimated_total_width <= inner_w + 0.5,
                                "unwrapped dock width {} exceeded inner_w {inner_w} at w_norm={w_norm}, scale={scale}, sec={left_sec}, edit={has_edit}",
                                layout.estimated_total_width
                            );
                        }
                    }
                    // Default 732px dual pane (right_pane_width = 422px) always gets full labels.
                    let default_layout = PreviewDockLayout::compute(
                        LayoutSpec::RIGHT_PREVIEW_WIDTH * scale,
                        scale,
                        left_sec,
                        has_edit,
                    );
                    assert_eq!(default_layout.style, DockSecondaryStyle::FullLabels);
                    assert_eq!(
                        default_layout.control_height,
                        LayoutSpec::ACTION_DOCK_HEIGHT
                    );
                    assert!(!default_layout.may_wrap);
                }
            }
        }
    }
}
