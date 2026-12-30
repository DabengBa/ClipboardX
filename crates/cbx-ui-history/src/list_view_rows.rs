//! Row rendering for clipboard and vault lists: shared row shell wrapper, two-line rows, compact
//! single-line rows, and the empty-state placeholder.
//!
//! Moved verbatim from `history/list_view.rs`; behavior is unchanged.

use super::list_row_widgets::{
    RowMicroBtnStyle, derived_badge_pill, highlighted_styled_text, render_batch_checkbox,
    row_micro_action_btn,
};

use std::ops::Range;
use std::rc::Rc;

use cbx_domain::{ClipKind, DsRadius, DsType, ListItemStyle, SmartSubtype};
use cbx_ui_primitives::{
    AppIcon, KeycapTone, KitIcon, SeamlessRowGeometry, ThemePalette, app_icon,
    extract_color_swatch_hsla, inter_font_family, is_blind_dragging, keycap_pill, kit_icon,
    micro_type_tag, mono_font_family, reset_blind_drag_click_guard, seamless_list_row_shell, spx,
    was_blind_drag_consumed,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, FontWeight, HighlightStyle, MouseButton, ObjectFit, SharedString, div, img, px, rgb,
};

use crate::preview::build_query_highlights;
use cbx_ui_core::platform_bridge::ui_weight_bold;

use super::super::preview_cache::{
    build_two_line_meta_parts, resolve_display_preview, resolve_micro_type_tag_label,
};
use super::super::shared_ui::{
    TwoLineTypeIndicator, render_classic_clip_badge_anchor, resolve_inline_micro_tag_tone,
    resolve_two_line_type_indicator,
};
use super::super::tag_editor::render_list_row_tag_pills;
use super::{ClipRowActions, ClipRowProps, compact_source_pill_text, slot_keycap_label};

/// Wraps a rendered inner row shell with shared multi-select, drag-source, pin-drop indicator,
/// and pointer interaction bindings across both two-line and compact single-line row layouts.
pub(super) fn wrap_clip_row_shell(
    props: &ClipRowProps<'_>,
    shell_id_prefix: &'static str,
    geom: SeamlessRowGeometry,
    drop_inset: f32,
    palette: &ThemePalette,
    actions: &ClipRowActions,
    populate: impl FnOnce(gpui_kit::Stateful<gpui_kit::Div>) -> gpui_kit::Stateful<gpui_kit::Div>,
) -> AnyElement {
    let id = props.summary.id;
    let ix = props.ix;
    let on_press = Rc::clone(&actions.on_press);
    let on_activate = Rc::clone(&actions.on_activate);
    let on_hover = Rc::clone(&actions.on_hover);
    let on_ctx = Rc::clone(&actions.on_context_menu);

    let mut shell = seamless_list_row_shell(
        SharedString::from(format!("{shell_id_prefix}-{}", id.0)),
        geom,
        props.row_height,
        props.is_active || props.is_multi_selected,
        props.is_pointer_hovered,
        props.ui_scale,
        palette,
    )
    .relative()
    .when(props.is_multi_selected && !props.is_active, |el| {
        el.bg(palette.accent_blue_soft)
    })
    .when(props.is_drag_source, |el| el.opacity(0.55));

    if props.is_pin_drop_target {
        shell = shell.child(
            div()
                .absolute()
                .top(px(0.0))
                .left(px(drop_inset))
                .right(px(drop_inset))
                .h(px(2.0))
                .rounded(px(99.0))
                .bg(palette.accent_blue),
        );
    }

    div()
        .id(SharedString::from(format!("clip-row-{}", id.0)))
        .debug_selector(move || format!("clip-row-ix-{ix}"))
        .w_full()
        .h(px(props.row_height + props.row_gap))
        .pb(px(props.row_gap))
        // A row under the pointer on mount receives no new enter event on in-row travel.
        .when(actions.guard_active, |row| {
            let resume = Rc::clone(&actions.on_hover);
            row.on_mouse_move(move |ev, _, cx| {
                if ev.pressed_button.is_none() && !is_blind_dragging() {
                    resume(ix, true, cx);
                }
            })
        })
        .on_hover(move |hovered, _, cx| {
            if !is_blind_dragging() {
                on_hover(ix, *hovered, cx);
            }
        })
        .on_mouse_down(MouseButton::Left, move |ev, _, cx| {
            reset_blind_drag_click_guard();
            on_press(id, ix, ev.modifiers.secondary(cx), ev.modifiers.shift, cx);
        })
        .on_mouse_up(MouseButton::Left, move |ev, _, cx| {
            if !ev.modifiers.secondary(cx) && !is_blind_dragging() && !was_blind_drag_consumed() {
                on_activate(id, ev.modifiers.shift, cx);
            }
        })
        .on_mouse_down(MouseButton::Right, move |ev, _, cx| {
            cx.stop_propagation();
            on_ctx(ix, ev.position, cx);
        })
        .child(populate(shell))
        .into_any_element()
}

/// Renders a single clipboard history row in either two-line seamless style or compact 31px style.
pub(super) fn render_clip_row(
    props: ClipRowProps<'_>,
    palette: &ThemePalette,
    actions: &ClipRowActions,
) -> AnyElement {
    if props.list_item_style == ListItemStyle::CompactSingleLine {
        return render_clip_row_compact_single(props, palette, actions);
    }

    let summary = props.summary;
    let id = summary.id;
    let ui_scale = props.ui_scale;
    let has_alias = !summary.alias.trim().is_empty();
    let is_color = summary.subtype == SmartSubtype::Color;
    let is_mono_title = !has_alias
        && (is_color
            || matches!(
                summary.subtype,
                SmartSubtype::Code
                    | SmartSubtype::Json
                    | SmartSubtype::Jwt
                    | SmartSubtype::Timestamp
            ));

    let (display_title, is_sensitive_row) = resolve_display_preview(summary, props.mask_sensitive);
    let title_highlights = if props.mask_sensitive && is_sensitive_row {
        Vec::new()
    } else {
        build_query_highlights(&display_title, props.search_query, palette)
    };
    let (meta_body, rel_time, allow_subtitle_highlights) = build_two_line_meta_parts(
        summary,
        props.group_label,
        props.mask_sensitive,
        is_sensitive_row,
    );
    let subtitle_highlights = if allow_subtitle_highlights {
        build_query_highlights(&meta_body, props.search_query, palette)
    } else {
        Vec::new()
    };

    let geom = SeamlessRowGeometry::DUAL_HISTORY;
    let elevated_row = props.is_active || props.is_pointer_hovered || props.is_multi_selected;

    let left_checkbox: Option<AnyElement> = if props.batch_mode || props.is_multi_selected {
        Some(render_batch_checkbox(
            props.is_multi_selected,
            props.is_pointer_hovered,
            15.5,
            4.5,
            ui_scale,
            palette,
        ))
    } else {
        None
    };

    let title_px = if is_mono_title {
        DsType::MONO_BODY_PX
    } else {
        DsType::BODY_PX
    };
    let title_lh = if is_mono_title {
        DsType::MONO_BODY_LH
    } else {
        DsType::BODY_LH
    };

    let title_div = div()
        .w_full()
        .when(is_mono_title, |el| el.font_family(mono_font_family()))
        .text_size(px(spx(ui_scale, title_px)))
        .line_height(px(spx(ui_scale, title_lh)))
        .font_weight(FontWeight::MEDIUM)
        .text_color(palette.text_primary)
        .truncate()
        .child(highlighted_styled_text(display_title, title_highlights));

    let (leading_classic_badge, inline_micro_tag) =
        render_two_line_type_indicators(&props, elevated_row, palette, actions);
    let tag_pills = render_list_row_tag_pills(
        id,
        &summary.tags,
        false,
        ui_scale,
        palette,
        &actions.on_click_tag,
    );
    let subtitle_row = render_two_line_subtitle_row(
        TwoLineSubtitleText {
            body: meta_body,
            highlights: subtitle_highlights,
        },
        rel_time,
        summary.has_derived_text(),
        inline_micro_tag,
        tag_pills,
        ui_scale,
        palette,
    );
    let right_slot = render_two_line_right_slot(&props, actions, geom, palette);

    wrap_clip_row_shell(
        &props,
        "clip-row-shell",
        geom,
        8.0,
        palette,
        actions,
        |shell| {
            shell
                .when_some(left_checkbox, |el, cb| el.child(cb))
                .when_some(leading_classic_badge, |el, badge| el.child(badge))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .justify_center()
                        .gap(px(spx(ui_scale.min(1.0), 3.0)))
                        .child(title_div)
                        .child(subtitle_row),
                )
                .child(right_slot)
        },
    )
}

fn render_two_line_type_indicators(
    props: &ClipRowProps<'_>,
    elevated_row: bool,
    palette: &ThemePalette,
    actions: &ClipRowActions,
) -> (Option<AnyElement>, Option<AnyElement>) {
    let summary = props.summary;
    let id = summary.id;
    let ix = props.ix;
    let ui_scale = props.ui_scale;
    let is_top_pinned = summary.is_top_pinned();
    let is_color = summary.subtype == SmartSubtype::Color;
    let tag_label = resolve_micro_type_tag_label(summary);
    let inline_badge_tone = resolve_inline_micro_tag_tone(summary);
    let color_swatch = is_color.then(|| {
        extract_color_swatch_hsla(&summary.preview_text, &summary.meta_json)
            .unwrap_or(palette.accent_blue)
    });
    let on_icon_drag = Rc::clone(&actions.on_icon_drag_start);
    let wrap_drag_handle = |inner: AnyElement, debug_name: Option<&'static str>| {
        div()
            .id(SharedString::from(format!("clip-row-drag-{}", id.0)))
            .when_some(debug_name, |el, name| {
                el.debug_selector(move || format!("{name}-ix-{ix}"))
            })
            .flex_shrink_0()
            .when(!props.batch_mode, |el| {
                el.cursor_grab()
                    .on_mouse_down(MouseButton::Left, move |ev, _, cx| {
                        if ev.modifiers.secondary(cx) {
                            return;
                        }
                        cx.stop_propagation();
                        on_icon_drag(ix, id, is_top_pinned, ev.position, cx);
                    })
            })
            .child(inner)
            .into_any_element()
    };
    match resolve_two_line_type_indicator(props.list_item_style) {
        TwoLineTypeIndicator::LeadingClassicTile => (
            Some(wrap_drag_handle(
                render_classic_clip_badge_anchor(
                    summary,
                    props.thumb.clone(),
                    color_swatch,
                    ui_scale,
                    palette,
                ),
                Some("clip-row-classic-badge"),
            )),
            None,
        ),
        TwoLineTypeIndicator::InlineMicroTag => (
            None,
            Some(wrap_drag_handle(
                micro_type_tag(
                    &tag_label,
                    inline_badge_tone,
                    elevated_row,
                    color_swatch,
                    ui_scale,
                    palette,
                )
                .into_any_element(),
                Some("clip-row-micro-tag"),
            )),
        ),
    }
}

/// Meta body text paired with query-highlight ranges for the two-line subtitle row.
struct TwoLineSubtitleText {
    body: String,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
}

fn render_two_line_subtitle_row(
    text: TwoLineSubtitleText,
    rel_time: String,
    has_derived_text: bool,
    inline_micro_tag: Option<AnyElement>,
    tag_pills: Vec<AnyElement>,
    ui_scale: f32,
    palette: &ThemePalette,
) -> AnyElement {
    let TwoLineSubtitleText {
        body: meta_body,
        highlights: subtitle_highlights,
    } = text;
    let meta_px = spx(ui_scale, DsType::CAPTION_PX);
    let meta_lh = spx(ui_scale, DsType::CAPTION_LH);
    let has_meta_body = !meta_body.is_empty();
    let has_rel_time = !rel_time.is_empty();
    div()
        .w_full()
        .h(px(spx(ui_scale, 14.0)))
        .min_w_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .gap(px(spx(ui_scale, 5.0)))
        .when_some(inline_micro_tag, |el, tag| el.child(tag))
        .when(has_derived_text, |el| {
            el.child(derived_badge_pill(false, ui_scale, palette))
        })
        .children(tag_pills)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 4.0)))
                .when(has_meta_body, |el| {
                    el.child(
                        div()
                            .min_w_0()
                            .text_size(px(meta_px))
                            .line_height(px(meta_lh))
                            .font_weight(FontWeight::NORMAL)
                            .text_color(palette.text_muted)
                            .truncate()
                            .child(highlighted_styled_text(meta_body, subtitle_highlights)),
                    )
                })
                .when(has_meta_body && has_rel_time, |el| {
                    el.child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(meta_px))
                            .line_height(px(meta_lh))
                            .font_weight(FontWeight::NORMAL)
                            .text_color(palette.text_muted)
                            .child("·"),
                    )
                })
                .when(has_rel_time, |el| {
                    el.child(
                        div()
                            .flex_shrink_0()
                            .when(rel_time.is_ascii(), |t| t.font_family(inter_font_family()))
                            .text_size(px(meta_px))
                            .line_height(px(meta_lh))
                            .font_weight(FontWeight::NORMAL)
                            .text_color(palette.text_muted)
                            .child(rel_time),
                    )
                }),
        )
        .into_any_element()
}

fn render_two_line_right_slot(
    props: &ClipRowProps<'_>,
    actions: &ClipRowActions,
    geom: SeamlessRowGeometry,
    palette: &ThemePalette,
) -> AnyElement {
    let summary = props.summary;
    let id = summary.id;
    let ix = props.ix;
    let ui_scale = props.ui_scale;
    let is_favorite = summary.is_favorite;
    let is_top_pinned = summary.is_top_pinned();
    let show_micro_actions = (props.is_active || props.is_pointer_hovered)
        && !props.is_multi_selected
        && !props.batch_mode;
    let btn_sz = spx(ui_scale, geom.micro_btn_size);
    let btn_r = spx(ui_scale, DsRadius::MICRO_BTN);
    let btn_ic_sz = spx(ui_scale, 10.0);

    if show_micro_actions {
        let on_toggle_pin = Rc::clone(&actions.on_toggle_pin);
        let on_toggle_fav = Rc::clone(&actions.on_toggle_fav);
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(spx(ui_scale, 3.0)))
            .child(row_micro_action_btn(
                format!("clip-row-pin-{}", id.0),
                RowMicroBtnStyle {
                    size: btn_sz,
                    radius: btn_r,
                    bg: if is_top_pinned {
                        palette.accent_blue_soft
                    } else {
                        palette.bg_subcard
                    },
                    hover_bg: palette.accent_blue_soft,
                    elevated: !is_top_pinned,
                },
                palette,
                kit_icon(
                    KitIcon::Pin,
                    btn_ic_sz,
                    if is_top_pinned {
                        palette.accent_blue
                    } else {
                        palette.text_muted
                    },
                ),
                move |cx| on_toggle_pin(id, is_top_pinned, cx),
            ))
            .child(row_micro_action_btn(
                format!("clip-row-fav-{}", id.0),
                RowMicroBtnStyle {
                    size: btn_sz,
                    radius: btn_r,
                    bg: if is_favorite {
                        palette.accent_amber_soft
                    } else {
                        palette.bg_subcard
                    },
                    hover_bg: palette.accent_amber_soft,
                    elevated: !is_favorite,
                },
                palette,
                kit_icon(
                    if is_favorite {
                        KitIcon::StarFill
                    } else {
                        KitIcon::Star
                    },
                    btn_ic_sz,
                    if is_favorite {
                        palette.accent_amber
                    } else {
                        palette.text_muted
                    },
                ),
                move |cx| on_toggle_fav(id, cx),
            ))
            .into_any_element()
    } else {
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(spx(ui_scale, 5.0)))
            .when(is_top_pinned, |el| {
                el.child(
                    div()
                        .opacity(0.8)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(kit_icon(
                            KitIcon::Pin,
                            spx(ui_scale, 9.0),
                            palette.accent_blue,
                        )),
                )
            })
            .when(is_favorite, |el| {
                el.child(
                    div()
                        .opacity(0.8)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(kit_icon(
                            KitIcon::StarFill,
                            spx(ui_scale, 9.0),
                            palette.accent_amber,
                        )),
                )
            })
            .when(
                !props.is_multi_selected && !props.batch_mode && ix < 9,
                |el| {
                    let k = slot_keycap_label(ix, props.use_command_mod);
                    el.child(keycap_pill(
                        &k,
                        KeycapTone::Default,
                        DsType::MICRO_PX,
                        ui_scale,
                        palette,
                    ))
                },
            )
            .into_any_element()
    }
}

/// Renders the compact 31px single-line geek variant (`SeamlessRowGeometry::COMPACT_SINGLE_31`).
pub(super) fn render_clip_row_compact_single(
    props: ClipRowProps<'_>,
    palette: &ThemePalette,
    actions: &ClipRowActions,
) -> AnyElement {
    let summary = props.summary;
    let id = summary.id;
    let ix = props.ix;
    let ui_scale = props.ui_scale;
    let is_top_pinned = summary.is_top_pinned();
    let has_alias = !summary.alias.trim().is_empty();
    let (display_title, is_sensitive) = resolve_display_preview(summary, props.mask_sensitive);
    let is_color = summary.subtype == SmartSubtype::Color;
    let is_mono = !has_alias
        && (is_color
            || is_sensitive
            || matches!(
                summary.subtype,
                SmartSubtype::Code
                    | SmartSubtype::Json
                    | SmartSubtype::Jwt
                    | SmartSubtype::Timestamp
            ));

    let ic_sz = spx(ui_scale, 13.0);
    let left_visual: AnyElement = if props.is_multi_selected && !props.batch_mode {
        div()
            .size(px(spx(ui_scale, 14.0)))
            .rounded(px(spx(ui_scale, 4.0)))
            .bg(palette.accent_blue)
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(spx(ui_scale, 9.0)))
            .font_weight(FontWeight::BOLD)
            .text_color(palette.accent_on_primary)
            .child("✓")
            .into_any_element()
    } else if is_color {
        let swatch = extract_color_swatch_hsla(&summary.preview_text, &summary.meta_json)
            .unwrap_or(palette.accent_blue);
        div()
            .size(px(ic_sz))
            .rounded(px(spx(ui_scale, 4.0)))
            .bg(swatch)
            .into_any_element()
    } else if summary.kind == ClipKind::Image {
        if let Some(decoded) = props.thumb.clone() {
            div()
                .size(px(spx(ui_scale, 16.0)))
                .rounded(px(spx(ui_scale, 4.0)))
                .overflow_hidden()
                .bg(palette.bg_recessed)
                .child(
                    img(decoded.into_image_source())
                        .size_full()
                        .object_fit(ObjectFit::Cover),
                )
                .into_any_element()
        } else {
            kit_icon(KitIcon::Image, ic_sz, palette.accent_blue)
        }
    } else if is_sensitive || summary.subtype == SmartSubtype::Jwt {
        app_icon(AppIcon::Shield, ic_sz, palette.accent_red)
    } else if summary.subtype == SmartSubtype::Url {
        app_icon(AppIcon::Link, ic_sz, palette.accent_green)
    } else if matches!(summary.subtype, SmartSubtype::Code | SmartSubtype::Json) {
        app_icon(AppIcon::Code, ic_sz, palette.accent_purple)
    } else if summary.subtype == SmartSubtype::Timestamp {
        let cyan_fg = if palette.is_dark {
            rgb(0x38BDF8).into()
        } else {
            rgb(0x0284C7).into()
        };
        app_icon(AppIcon::Clock, ic_sz, cyan_fg)
    } else if summary.kind == ClipKind::Files {
        app_icon(AppIcon::File, ic_sz, palette.text_tertiary)
    } else {
        app_icon(AppIcon::Text, ic_sz, palette.text_muted)
    };

    let on_icon_drag = Rc::clone(&actions.on_icon_drag_start);
    let left_slot = if props.batch_mode {
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(spx(ui_scale, 5.5)))
            .child(render_batch_checkbox(
                props.is_multi_selected,
                props.is_pointer_hovered,
                13.5,
                4.0,
                ui_scale,
                palette,
            ))
            .child(left_visual)
            .into_any_element()
    } else {
        div()
            .id(SharedString::from(format!("clip-row-drag-{}", id.0)))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .cursor_grab()
            .on_mouse_down(MouseButton::Left, move |ev, _, cx| {
                if ev.modifiers.secondary(cx) {
                    return;
                }
                cx.stop_propagation();
                on_icon_drag(ix, id, is_top_pinned, ev.position, cx);
            })
            .child(left_visual)
            .into_any_element()
    };

    let title_highlights = if props.mask_sensitive && is_sensitive {
        Vec::new()
    } else {
        build_query_highlights(&display_title, props.search_query, palette)
    };
    let pill_label = compact_source_pill_text(summary);

    wrap_clip_row_shell(
        &props,
        "clip-row-compact",
        SeamlessRowGeometry::COMPACT_SINGLE_31,
        6.0,
        palette,
        actions,
        |shell| {
            shell
                .child(left_slot)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .when(is_mono, |el| el.font_family(mono_font_family()))
                        .text_size(px(spx(ui_scale, 10.8)))
                        .line_height(px(spx(ui_scale, 14.0)))
                        .font_weight(if props.is_active || props.is_multi_selected {
                            ui_weight_bold()
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(palette.text_primary)
                        .truncate()
                        .child(highlighted_styled_text(display_title, title_highlights)),
                )
                .when(summary.has_derived_text(), |el| {
                    el.child(derived_badge_pill(true, ui_scale, palette))
                })
                .children(render_list_row_tag_pills(
                    id,
                    &summary.tags,
                    true,
                    ui_scale,
                    palette,
                    &actions.on_click_tag,
                ))
                .child(
                    div()
                        .flex_shrink_0()
                        .rounded(px(spx(ui_scale, 4.0)))
                        .bg(if props.is_active {
                            palette.bg_subcard
                        } else {
                            palette.bg_control_secondary
                        })
                        .px(px(spx(ui_scale, 5.0)))
                        .py(px(spx(ui_scale, 1.5)))
                        .font_family(inter_font_family())
                        .text_size(px(spx(ui_scale, 8.5)))
                        .line_height(px(spx(ui_scale, 11.0)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text_muted)
                        .child(pill_label),
                )
                .when(
                    !props.is_active && !props.is_multi_selected && ix < 9,
                    |el| {
                        let k = slot_keycap_label(ix, props.use_command_mod);
                        el.child(keycap_pill(&k, KeycapTone::Default, 8.5, ui_scale, palette))
                    },
                )
        },
    )
}

pub(super) fn render_list_empty_state(
    is_accounts: bool,
    invalid_regex: Option<&str>,
    query_error: Option<&str>,
    waiting_for_rows: bool,
    ui_scale: f32,
    palette: &ThemePalette,
) -> AnyElement {
    if waiting_for_rows {
        return div()
            .size_full()
            .rounded(px(spx(ui_scale, 10.0)))
            .bg(palette.bg_surface)
            .flex()
            .items_center()
            .justify_center()
            .child(kit_icon(
                KitIcon::LoaderCircle,
                spx(ui_scale, 18.0),
                palette.text_muted,
            ))
            .into_any_element();
    }
    let (badge, badge_bg, badge_fg, title, hint) = if let Some(err) = query_error {
        (
            "ERR",
            palette.accent_red_soft,
            palette.accent_red,
            cbx_config::t!("search.query_error_title").to_string(),
            err.to_owned(),
        )
    } else if invalid_regex.is_some() {
        (
            "/RE/",
            palette.accent_amber_soft,
            palette.accent_amber_ink,
            cbx_config::t!("search.invalid_regex_title").to_string(),
            cbx_config::t!("search.invalid_regex_hint").to_string(),
        )
    } else if is_accounts {
        (
            "KEY",
            palette.accent_amber_soft,
            palette.accent_amber_ink,
            cbx_config::t!("vault.empty_title").to_string(),
            cbx_config::t!("vault.empty_hint").to_string(),
        )
    } else {
        (
            "CX",
            palette.accent_blue_soft,
            palette.accent_blue,
            cbx_config::t!("search.empty_title").to_string(),
            cbx_config::t!("search.empty_hint").to_string(),
        )
    };

    div()
        .size_full()
        .rounded(px(spx(ui_scale, 10.0)))
        .bg(palette.bg_surface)
        .px(px(spx(ui_scale, 20.0)))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(spx(ui_scale, 6.0)))
        .child(
            div()
                .size(px(spx(ui_scale, 34.0)))
                .rounded(px(spx(ui_scale, 10.0)))
                .bg(badge_bg)
                .flex()
                .items_center()
                .justify_center()
                .font_family(mono_font_family())
                .text_size(px(spx(ui_scale, 11.0)))
                .font_weight(FontWeight::BOLD)
                .text_color(badge_fg)
                .child(badge),
        )
        .child(
            div()
                .text_size(px(spx(ui_scale, 12.5)))
                .font_weight(ui_weight_bold())
                .text_color(palette.text_primary)
                .child(title),
        )
        .child(
            div()
                .text_size(px(spx(ui_scale, 10.5)))
                .line_height(px(spx(ui_scale, 15.0)))
                .text_color(palette.text_muted)
                .text_center()
                .child(hint),
        )
        .into_any_element()
}
