//! Window & Sticker preferences page covering main panel popup positioning, focus-blur
//! capsule docking, pointer-leave collapse delay, edge snapping, fullscreen avoidance,
//! and desktop pin-sticker behavior.

use std::rc::Rc;

use cbx_model::{
    AppConfig, CapabilityState, CapsuleExpandTrigger, WindowBlurBehavior, WindowPopupPosition,
};
use cbx_ui_primitives::ThemePalette;
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, div, px};

use crate::platform_bridge::ui_weight_bold;

use super::SettingsView;
use super::shared::{
    SegmentClickHandler, SegmentedTrackSpec, bento_horizontal_card, sec_head, segmented_track_bar,
    spx, two_col_row, vertical_seg_subcard,
};

impl SettingsView {
    /// Renders the Window & Sticker settings page.
    pub(super) fn render_window_sticker(
        &self,
        cfg: &AppConfig,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = cfg.ui_scale_factor();
        let bold = ui_weight_bold();

        let caret_state = self.cached_capabilities.foreground_caret_state();
        let popup_sub = if cfg.popup_position == WindowPopupPosition::FollowCaret {
            match caret_state {
                CapabilityState::Supported => {
                    crate::t!(cfg.popup_position.desc_i18n_key()).into_owned()
                }
                CapabilityState::Degraded { reason } => {
                    crate::i18n::translate(reason.locale_key()).into_owned()
                }
                CapabilityState::Unsupported { .. } => {
                    crate::t!("settings.general.popup_pos_caret_fallback_sub").into_owned()
                }
            }
        } else {
            crate::t!(cfg.popup_position.desc_i18n_key()).into_owned()
        };

        let popup_spec = SegmentedTrackSpec {
            pill_pad_y: 3.0,
            pill_pad_x: 7.0,
            ..SegmentedTrackSpec::settings_compact(s)
        };
        let popup_pos_card = bento_horizontal_card(
            &crate::t!("settings.general.popup_position"),
            None,
            Some(&popup_sub),
            self.config_enum_segmented(
                "popup-pos-seg",
                popup_spec,
                bold,
                palette,
                cfg.popup_position,
                WindowPopupPosition::ALL.iter().copied().map(|pos| {
                    let label = match pos {
                        WindowPopupPosition::FollowCaret => {
                            crate::t!("settings.general.pos_caret_short").into_owned()
                        }
                        WindowPopupPosition::RememberLast => {
                            crate::t!("settings.general.pos_remember_short").into_owned()
                        }
                        _ => crate::t!(pos.i18n_key()).into_owned(),
                    };
                    (label, pos)
                }),
                |c, pos| c.popup_position = pos,
                cx,
            ),
            9.0,
            12.0,
            11.0,
            s,
            bold,
            palette,
        );

        let full_seg_spec = SegmentedTrackSpec {
            pill_pad_y: 3.0,
            pill_pad_x: 7.0,
            font_px: 9.2,
            ..SegmentedTrackSpec::settings_full_width(s)
        };
        let capsule_supported = self.cached_capabilities.edge_capsule_docking;
        let effective_blur = cfg.effective_blur_behavior(&self.cached_capabilities);
        let rt_blur = Rc::clone(&self.runtime);
        let blur_title = if capsule_supported {
            crate::t!("settings.general.blur_behavior").into_owned()
        } else {
            format!(
                "{} · {}",
                crate::t!("settings.general.blur_behavior"),
                crate::t!("settings.general.wayland_autohide_badge")
            )
        };
        let blur_card = vertical_seg_subcard(
            &blur_title,
            segmented_track_bar(
                "win-blur-seg",
                full_seg_spec,
                bold,
                vec![
                    (
                        crate::t!("settings.general.blur_capsule_short").into_owned(),
                        effective_blur == WindowBlurBehavior::DockRightCapsule,
                        Rc::new(cx.listener({
                            let rt = Rc::clone(&rt_blur);
                            move |_, _, _, cx| {
                                if capsule_supported {
                                    rt.update_config(|c| {
                                        c.blur_behavior = WindowBlurBehavior::DockRightCapsule;
                                    });
                                    cx.notify();
                                }
                            }
                        })) as SegmentClickHandler,
                    ),
                    (
                        crate::t!("settings.general.blur_autohide_short").into_owned(),
                        effective_blur == WindowBlurBehavior::AutoHide,
                        Rc::new(cx.listener(move |_, _, _, cx| {
                            rt_blur.update_config(|c| {
                                c.blur_behavior = WindowBlurBehavior::AutoHide;
                            });
                            cx.notify();
                        })) as SegmentClickHandler,
                    ),
                ],
                palette,
            ),
            s,
            bold,
            palette,
        );

        let expand_card = vertical_seg_subcard(
            &crate::t!("settings.general.capsule_trigger"),
            self.config_enum_segmented(
                "capsule-expand-seg",
                full_seg_spec,
                bold,
                palette,
                cfg.capsule_expand_trigger,
                [
                    (
                        crate::t!("settings.general.capsule_trigger_hover").into_owned(),
                        CapsuleExpandTrigger::Hover,
                    ),
                    (
                        crate::t!("settings.general.capsule_trigger_click").into_owned(),
                        CapsuleExpandTrigger::Click,
                    ),
                ],
                |c, trig| c.capsule_expand_trigger = trig,
                cx,
            ),
            s,
            bold,
            palette,
        );
        let win_seg_row = two_col_row(blur_card, expand_card, 8.0, s);

        let delay_spec = SegmentedTrackSpec {
            pill_pad_y: 3.0,
            pill_pad_x: 6.5,
            ..SegmentedTrackSpec::settings_compact(s)
        };
        let delay_card = bento_horizontal_card(
            &crate::t!("settings.general.capsule_collapse_delay"),
            None,
            Some(&crate::t!("settings.general.capsule_collapse_delay_sub")),
            self.config_enum_segmented(
                "capsule-delay-seg",
                delay_spec,
                bold,
                palette,
                cfg.capsule_collapse_delay_ms,
                AppConfig::CAPSULE_COLLAPSE_DELAY_PRESETS_MS
                    .iter()
                    .copied()
                    .map(|ms| (format_collapse_delay_label(ms), ms)),
                |c, ms| c.capsule_collapse_delay_ms = ms,
                cx,
            ),
            8.0,
            12.0,
            11.0,
            s,
            bold,
            palette,
        );

        let win_sw_row = two_col_row(
            self.config_switch_card(
                "toggle-edge-snap",
                &crate::t!("settings.general.capsule_snap_label"),
                &crate::t!("settings.general.capsule_snap_sub"),
                cfg.auto_edge_snap,
                !capsule_supported,
                s,
                bold,
                palette,
                cx,
                |c| c.auto_edge_snap = !c.auto_edge_snap,
            ),
            self.config_switch_card(
                "toggle-hide-capsule-fullscreen",
                &crate::t!("settings.general.capsule_fullscreen_label"),
                &crate::t!("settings.general.capsule_fullscreen_short_sub"),
                cfg.hide_capsule_in_fullscreen,
                false,
                s,
                bold,
                palette,
                cx,
                |c| c.hide_capsule_in_fullscreen = !c.hide_capsule_in_fullscreen,
            ),
            8.0,
            s,
        );

        let opacity_spec = SegmentedTrackSpec {
            pill_pad_y: 3.0,
            pill_pad_x: 7.0,
            ..SegmentedTrackSpec::settings_compact(s)
        };
        let pin_opacity_card = bento_horizontal_card(
            &crate::t!("settings.general.pin_default_opacity"),
            None,
            Some(&crate::t!("settings.general.pin_default_opacity_sub")),
            self.config_enum_segmented(
                "pin-opacity-seg",
                opacity_spec,
                bold,
                palette,
                cfg.pin_default_opacity_percent,
                AppConfig::PIN_OPACITY_PRESETS
                    .iter()
                    .copied()
                    .map(|pct| (format!("{pct}%"), pct)),
                |c, pct| c.pin_default_opacity_percent = pct,
                cx,
            ),
            8.0,
            12.0,
            11.0,
            s,
            bold,
            palette,
        );

        let pin_sw_row = two_col_row(
            self.config_switch_card(
                "toggle-pin-dblclick",
                &crate::t!("settings.general.pin_dblclick_close"),
                &crate::t!("settings.general.pin_dblclick_short_sub"),
                cfg.pin_double_click_close,
                false,
                s,
                bold,
                palette,
                cx,
                |c| c.pin_double_click_close = !c.pin_double_click_close,
            ),
            self.config_switch_card(
                "toggle-pin-hide-panel",
                &crate::t!("settings.general.pin_hide_short_label"),
                &crate::t!("settings.general.pin_hide_short_sub"),
                cfg.pin_hide_panel_after_pin,
                false,
                s,
                bold,
                palette,
                cx,
                |c| c.pin_hide_panel_after_pin = !c.pin_hide_panel_after_pin,
            ),
            8.0,
            s,
        );

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(spx(s, 8.0)))
            .child(sec_head(
                &crate::t!("settings.general.window_capsule_section_title"),
                None,
                s,
                bold,
                palette,
            ))
            .child(popup_pos_card)
            .child(win_seg_row)
            .child(delay_card)
            .child(win_sw_row)
            .child(sec_head(
                &crate::t!("settings.general.pin_sticker_title"),
                None,
                s,
                bold,
                palette,
            ))
            .child(pin_opacity_card)
            .child(pin_sw_row)
            .into_any_element()
    }
}

fn format_collapse_delay_label(ms: u64) -> String {
    format!("{ms}ms")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapse_delay_presets_cover_four_configured_tiers_without_300ms() {
        let labels: Vec<String> = AppConfig::CAPSULE_COLLAPSE_DELAY_PRESETS_MS
            .iter()
            .copied()
            .map(format_collapse_delay_label)
            .collect();
        assert_eq!(labels, vec!["0ms", "650ms", "1000ms", "2000ms"]);
    }
}
