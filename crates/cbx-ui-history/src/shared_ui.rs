//! Shared floating modal shells, dismissible backdrops, and tonal action buttons reused
//! across history dialogs, batch operations, context menus, and the LAN quick-drop modal.

use cbx_domain::{BadgeTone, ClipKind, ClipSummary, ListItemStyle, SmartSubtype};
use cbx_shell_fsm::FocusTarget;
use cbx_ui_primitives::{
    ThemePalette, is_blind_dragging, reset_blind_drag_click_guard, spx, type_badge_tile,
    was_blind_drag_consumed,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, ClickEvent, Div, FontWeight, Hsla, MouseButton, MouseDownEvent, ObjectFit,
    SharedString, Stateful, Window, div, img, px,
};

use cbx_ui_core::image_registry::CachedGpuImage;

/// Placement of the content-type visual indicator on two-line list rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TwoLineTypeIndicator {
    /// Minimal two-line mode: semantic low-saturation micro-tag at the start of line 2.
    InlineMicroTag,
    /// Classic badge mode: `26x26 r=7` colored badge tile or image thumbnail on the far left.
    LeadingClassicTile,
}

/// Resolves the mutually exclusive type indicator placement for two-line rows so the classic
/// leading tile and the inline micro-tag are never duplicated on the same row.
pub(super) const fn resolve_two_line_type_indicator(style: ListItemStyle) -> TwoLineTypeIndicator {
    if style.shows_leading_type_badge() {
        TwoLineTypeIndicator::LeadingClassicTile
    } else {
        TwoLineTypeIndicator::InlineMicroTag
    }
}

/// Resolves the semantic color tone for the inline `14px` micro-tag used by
/// [`ListItemStyle::DefaultTwoLine`].
///
/// Keeps plain text subtle and neutral (`Slate`) in minimal two-line rows while lighting up
/// specialized types (links, images, files, code, colors, rich text, tokens) with their SSOT
/// semantic badge tone.
pub(super) fn resolve_inline_micro_tag_tone(summary: &ClipSummary) -> BadgeTone {
    if summary.kind == ClipKind::Text && summary.subtype == SmartSubtype::Plain {
        BadgeTone::Slate
    } else {
        summary.type_badge().1
    }
}

/// Renders the classic `26x26 r=7` leading visual anchor (image thumbnail, real color swatch, or
/// colored semantic type tile) used when [`ListItemStyle::ClassicBadgeTwoLine`] is selected.
pub(super) fn render_classic_clip_badge_anchor(
    summary: &ClipSummary,
    thumb: Option<CachedGpuImage>,
    color_swatch: Option<Hsla>,
    ui_scale: f32,
    palette: &ThemePalette,
) -> AnyElement {
    let anchor_sz = spx(ui_scale, 26.0);
    let anchor_r = spx(ui_scale, 7.0);
    if summary.kind == ClipKind::Image {
        if let Some(decoded) = thumb {
            div()
                .size(px(anchor_sz))
                .rounded(px(anchor_r))
                .overflow_hidden()
                .flex_shrink_0()
                .bg(palette.bg_recessed)
                .child(
                    img(decoded.into_image_source())
                        .size_full()
                        .object_fit(ObjectFit::Cover),
                )
                .into_any_element()
        } else {
            let (badge_label, badge_tone) = summary.type_badge();
            type_badge_tile(badge_label, badge_tone, 26.0, 7.0, 9.5, ui_scale, palette)
                .into_any_element()
        }
    } else if let Some(swatch) = color_swatch {
        div()
            .size(px(anchor_sz))
            .rounded(px(anchor_r))
            .flex_shrink_0()
            .bg(swatch)
            .border_1()
            .border_color(palette.divider_subtle)
            .into_any_element()
    } else {
        let (badge_label, badge_tone) = summary.type_badge();
        type_badge_tile(badge_label, badge_tone, 26.0, 7.0, 9.5, ui_scale, palette)
            .into_any_element()
    }
}

/// Single highest-priority transient overlay or inline editor active inside `HistoryPanel`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActiveOverlay {
    None,
    LanDrop,
    ColorPicker,
    BatchGroup,
    ConfirmClear,
    ToolboxPopover,
    TextCleanPopover,
    GroupPopover,
    ExternalContextMenu,
    VaultEditor,
    ContentEditor,
    OrganizeEditor,
}

impl ActiveOverlay {
    /// The history search editor must not receive text meant for a modal or vault field.
    pub(super) const fn allows_root_search_input(self, accounts: bool) -> bool {
        !accounts && matches!(self, Self::None)
    }

    pub(super) const fn focus_target(self) -> Option<FocusTarget> {
        match self {
            Self::None => None,
            Self::LanDrop
            | Self::ColorPicker
            | Self::BatchGroup
            | Self::ConfirmClear
            | Self::VaultEditor
            | Self::ContentEditor
            | Self::OrganizeEditor => Some(FocusTarget::ModalEditor),
            Self::ToolboxPopover
            | Self::TextCleanPopover
            | Self::GroupPopover
            | Self::ExternalContextMenu => Some(FocusTarget::ContextPopover),
        }
    }
}

/// Computes a deterministic content fingerprint for readonly preview textarea synchronization
/// without relying on heap pointer addresses that can alias after reallocations.
pub(super) fn preview_text_fingerprint(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in text.as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Borderless elevated floating modal card (`r=14 bg_window modal_menu_shadows`) that absorbs
/// pointer presses so clicking inside does not trigger the outer backdrop dismiss handler.
pub(super) fn floating_modal_card(
    id: &'static str,
    width_px: f32,
    pad_y: f32,
    pad_x: f32,
    gap_px: f32,
    ui_scale: f32,
    palette: &ThemePalette,
) -> Stateful<Div> {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .occlude()
        .w(px(spx(ui_scale, width_px)))
        .max_w_full()
        .rounded(px(spx(ui_scale, 14.0)))
        .bg(palette.bg_window)
        .shadow(palette.modal_menu_shadows())
        .py(px(spx(ui_scale, pad_y)))
        .px(px(spx(ui_scale, pad_x)))
        .flex()
        .flex_col()
        .gap(px(spx(ui_scale, gap_px)))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

/// Full-bleed transparent centering backdrop for floating modals that dismisses on outside click.
pub(super) fn centered_modal_overlay(
    backdrop_id: &'static str,
    pad_x: f32,
    card: impl IntoElement,
    ui_scale: f32,
    on_dismiss: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(backdrop_id)
        .occlude()
        .absolute()
        .inset_0()
        .px(px(spx(ui_scale, pad_x)))
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(MouseButton::Left, on_dismiss)
        .child(card)
        .into_any_element()
}

/// Full-bleed transparent popover backdrop that dismisses on either left or right outside clicks.
pub(super) fn dismissible_popover_backdrop(
    backdrop_id: &'static str,
    card: impl IntoElement,
    on_left_dismiss: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    on_right_dismiss: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(backdrop_id)
        .occlude()
        .absolute()
        .inset_0()
        .on_mouse_down(MouseButton::Left, on_left_dismiss)
        .on_mouse_down(MouseButton::Right, on_right_dismiss)
        .child(card)
        .into_any_element()
}

/// Borderless rounded action button used inside history modals and the inline content editor.
#[expect(
    clippy::too_many_arguments,
    reason = "modal action button binds selector id, label, dimensions, typography, colors, scale, and click handler"
)]
pub(super) fn modal_action_btn(
    id: impl Into<SharedString>,
    label: impl Into<String>,
    height_px: f32,
    pad_x: f32,
    font_px: f32,
    bg: Hsla,
    fg: Hsla,
    weight: FontWeight,
    ui_scale: f32,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let shared_id: SharedString = id.into();
    let debug_id = shared_id.clone();
    div()
        .id(shared_id)
        .debug_selector(move || debug_id.to_string())
        .cursor_pointer()
        .flex_shrink_0()
        .h(px(spx(ui_scale, height_px)))
        .px(px(spx(ui_scale, pad_x)))
        .rounded(px(spx(ui_scale, 8.0)))
        .bg(bg)
        .hover(|s| s.opacity(0.88))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(spx(ui_scale, font_px)))
        .line_height(px(spx(ui_scale, font_px + 3.5)))
        .font_weight(weight)
        .text_color(fg)
        .on_mouse_down(MouseButton::Left, |_, _, _| {
            reset_blind_drag_click_guard();
        })
        .on_click(move |ev, win, cx| {
            if !is_blind_dragging() && !was_blind_drag_consumed() {
                on_click(ev, win, cx);
            }
        })
        .child(label.into())
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_search_input_excludes_vault_and_every_transient_surface() {
        use ActiveOverlay as Overlay;
        assert!(Overlay::None.allows_root_search_input(false));
        assert!(!Overlay::None.allows_root_search_input(true));
        for overlay in [
            Overlay::LanDrop,
            Overlay::ColorPicker,
            Overlay::BatchGroup,
            Overlay::ConfirmClear,
            Overlay::ToolboxPopover,
            Overlay::TextCleanPopover,
            Overlay::GroupPopover,
            Overlay::ExternalContextMenu,
            Overlay::VaultEditor,
            Overlay::ContentEditor,
            Overlay::OrganizeEditor,
        ] {
            for accounts in [true, false] {
                assert!(!overlay.allows_root_search_input(accounts));
            }
        }
    }

    #[test]
    fn counterexample_classic_badge_mode_places_tile_on_left_without_duplicating_inline_tag() {
        assert_eq!(
            resolve_two_line_type_indicator(ListItemStyle::ClassicBadgeTwoLine),
            TwoLineTypeIndicator::LeadingClassicTile
        );
        assert_eq!(
            resolve_two_line_type_indicator(ListItemStyle::DefaultTwoLine),
            TwoLineTypeIndicator::InlineMicroTag
        );
    }

    #[test]
    fn counterexample_plain_text_keeps_minimal_micro_tag_neutral_while_classic_tile_uses_blue() {
        let mut summary = ClipSummary {
            id: cbx_domain::ClipItemId(1),
            content_hash: "h".to_owned(),
            kind: ClipKind::Text,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: "hello".to_owned(),
            alias: String::new(),
            ocr_text: String::new(),
            thumb_ref: None,
            source_app_name: None,
            is_favorite: false,
            pin_order: None,
            group_id: None,
            use_count: 1,
            byte_size: 5,
            meta_json: "{}".to_owned(),
            created_at_ms: 0,
            updated_at_ms: 0,
            sync_uuid: String::new(),
            derived_text: None,
            has_native_formats: false,
            tags: Vec::new(),
            match_snippet: None,
        };
        assert_eq!(summary.type_badge(), ("TXT", BadgeTone::Blue));
        assert_eq!(resolve_inline_micro_tag_tone(&summary), BadgeTone::Slate);

        summary.kind = ClipKind::Files;
        assert_eq!(summary.type_badge(), ("FIL", BadgeTone::Amber));
        assert_eq!(resolve_inline_micro_tag_tone(&summary), BadgeTone::Amber);

        summary.kind = ClipKind::Image;
        assert_eq!(summary.type_badge(), ("IMG", BadgeTone::Green));
        assert_eq!(resolve_inline_micro_tag_tone(&summary), BadgeTone::Green);
    }

    #[test]
    fn property_two_line_type_indicator_matches_leading_badge_capability_across_all_styles() {
        for &style in ListItemStyle::ALL {
            let indicator = resolve_two_line_type_indicator(style);
            assert_eq!(
                indicator == TwoLineTypeIndicator::LeadingClassicTile,
                style.shows_leading_type_badge()
            );
        }
    }
}
