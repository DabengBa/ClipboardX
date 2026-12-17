#![forbid(unsafe_code)]

//! Lean UI primitives, local static SVG/brand asset catalog, semantic theme projection,
//! second-order spring physics, and borderless Bento control widgets for ClipboardX.

pub mod assets;
pub mod bento;
pub mod controls;
pub mod spring;
pub mod theme;
pub mod tooltip;

pub use assets::{
    AppAssets, AppIcon, KitIcon, app_icon, brand_app_icon, brand_capsule_mark, kit_icon,
};
pub use bento::{
    ActionDockTier, KeycapTone, SeamlessRowGeometry, SegmentedTrackSpec, action_dock_icon_btn,
    action_dock_primary_btn, action_dock_secondary_btn, action_dock_soft_btn, bento_subcard,
    bento_switch_card, enter_keycap_pill, keycap_pill, micro_type_tag, seamless_list_row_shell,
    sec_head, segmented_track_bar, settings_close_button, type_badge_tile,
};
pub use controls::{
    CloseCallback, CopySelectedCallback, SegmentClickHandler, SelectableTextSpec, UiScale,
    allows_search_focus, arm_hotkey_hold, arm_shell_blind_drag, clean_segment_bar,
    clean_toggle_row, clean_toggle_row_stateful, evaluate_shell_blind_drag_move,
    finish_shell_blind_drag, handle_hotkey_key_down, input_shield, is_blind_dragging,
    is_hotkey_held, lang_pill, next_cycle, poll_hotkey_physical_release,
    render_selectable_text_box, request_active_input_promotion, reset_blind_drag_click_guard,
    reset_window_input_arbiter, scaled_toggle_track, section_header, selected_textarea_snippet,
    soft_group, spx, sync_readonly_textarea, take_active_input_promotion_request, textarea_shield,
    toggle_switch, was_blind_drag_consumed, with_input_arbiter,
};
pub use spring::{SpringConfig, SpringState};
pub use theme::{
    GlassTokensCache, MotionSpec, ThemePalette, ThemeSignature, UI_FONT_FAMILY_CANDIDATES,
    contrasting_fg_for_hex, ease_out_expo_cubic, ensure_embedded_fonts_registered,
    extract_color_swatch_hsla, hex_to_hsla, init_gpui_kit_with_fonts, inter_font_family, lerp_f32,
    lerp_hsla, mono_font_family, parse_hex_str_hsla, register_embedded_fonts, resolve_theme_id,
    select_ui_font_family, spring_overshoot, sync_component_theme, ui_font_family,
    ui_weight_bold_for,
};
pub use tooltip::{COMPACT_TOOLTIP_SHOW_DELAY, CompactTooltipView, build_compact_tooltip};
