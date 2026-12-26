//! General & Paste preferences page covering default paste/copy behavior, plain-text stripping,
//! list reordering on use, favorite filtering in the All stream, and system startup/tray toggles.

use std::rc::Rc;

use cbx_domain::{AppConfig, LayoutSpec, PasteActionMode, SoundCue};
use cbx_ui_primitives::ThemePalette;
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, div, px};

use cbx_ui_core::platform_bridge::ui_weight_bold;

use super::SettingsView;
use super::shared::{
    SegmentClickHandler, SegmentedTrackSpec, SettingsTitleStyle, SettingsTypography,
    bento_horizontal_card, bento_subcard, bento_switch_card, recessed_input_slot, sec_head,
    segmented_track_bar, spx, status_banner, title_subtitle_stack, two_col_row,
};

impl SettingsView {
    /// Renders the General & Paste settings page.
    pub(super) fn render_general(
        &self,
        cfg: &AppConfig,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = cfg.ui_scale_factor();
        let bold = ui_weight_bold();

        let paste_mode_card = self.render_paste_mode_card(cfg, bold, palette, cx);
        let (row_a, dual_image_card, hide_fav_card) =
            self.render_paste_behavior_switches(cfg, s, palette, cx);
        let sound_cues_row = self.render_sound_cue_switches_row(cfg, s, palette, cx);
        let external_editor_card = self.render_external_editor_card(s, palette);
        let row_b = self.render_startup_and_tray_row(cfg, s, palette, cx);

        let show_bridge_card = self.cached_capabilities.shows_companion_bridge_card()
            && !self.cached_capabilities.clipboard_watch_state().is_usable();

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(spx(s, 10.0)))
            .when(show_bridge_card, |el| {
                el.when_some(
                    self.render_companion_bridge_card(s, bold, palette, cx),
                    |inner, card| inner.child(card),
                )
            })
            .child(sec_head(
                &cbx_config::t!("settings.general.paste_section_title"),
                None,
                s,
                palette,
            ))
            .child(paste_mode_card)
            .child(row_a)
            .child(dual_image_card)
            .child(hide_fav_card)
            .child(sound_cues_row)
            .child(external_editor_card)
            .child(sec_head(
                &cbx_config::t!("settings.general.tray_startup_section_title"),
                None,
                s,
                palette,
            ))
            .child(row_b)
            .when(
                cfg.local.launch_at_startup
                    && self.cached_capabilities.requires_autostart_portal_hint(),
                |el| {
                    el.child(
                        status_banner(
                            cbx_config::t!("settings.general.wayland_autostart_hint").into_owned(),
                            palette.accent_blue_soft,
                            palette.accent_blue,
                            s,
                            false,
                        )
                        .id("wayland-autostart-hint")
                        .debug_selector(|| "wayland-autostart-hint".to_owned()),
                    )
                },
            )
            .when(!cfg.portable.show_tray_icon, |el| {
                el.child(status_banner(
                    cbx_config::t!(
                        "settings.general.show_tray_hidden_hint",
                        hotkey = cfg.portable.toggle_hotkey.as_str()
                    )
                    .into_owned(),
                    palette.accent_amber_soft,
                    palette.accent_amber_ink,
                    s,
                    false,
                ))
            })
            .child(self.render_app_paste_rules_section(cfg, palette, cx))
            .into_any_element()
    }

    /// Renders the paste action mode (auto-paste vs copy-only) segmented card.
    fn render_paste_mode_card(
        &self,
        cfg: &AppConfig,
        bold: gpui_kit::FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = cfg.ui_scale_factor();
        let auto_paste_state = self.cached_capabilities.auto_paste_state();
        let auto_paste_usable = auto_paste_state.is_usable();
        let paste_subtitle = auto_paste_state
            .reason_locale_key()
            .map(|k| cbx_config::i18n::translate(k).into_owned())
            .unwrap_or_else(|| cbx_config::t!("settings.general.paste_auto_sub").into_owned());

        let rt_paste = self.ports.clone();
        let paste_segments: Vec<(String, bool, SegmentClickHandler)> = vec![
            (
                cbx_config::t!("settings.general.paste_auto_short").into_owned(),
                auto_paste_usable && cfg.portable.paste_mode == PasteActionMode::AutoPaste,
                Rc::new(cx.listener({
                    let rt = rt_paste.clone();
                    move |this, _, _, cx| {
                        this.refresh_platform_capabilities(cx);
                        if this.cached_capabilities.auto_paste_state().is_usable() {
                            rt.config().update_config(|c| {
                                c.portable.paste_mode = PasteActionMode::AutoPaste
                            });
                            cx.notify();
                        }
                    }
                })),
            ),
            (
                cbx_config::t!("settings.general.paste_copy_short").into_owned(),
                !auto_paste_usable || cfg.portable.paste_mode == PasteActionMode::CopyOnly,
                Rc::new(cx.listener(move |_, _, _, cx| {
                    rt_paste
                        .config()
                        .update_config(|c| c.portable.paste_mode = PasteActionMode::CopyOnly);
                    cx.notify();
                })),
            ),
        ];

        bento_horizontal_card(
            &cbx_config::t!("settings.general.paste_mode"),
            None,
            Some(&paste_subtitle),
            segmented_track_bar(
                "paste-mode-seg",
                SegmentedTrackSpec::settings_compact(s),
                bold,
                paste_segments,
                palette,
            ),
            SettingsTypography::CARD_PAD_Y,
            13.0,
            12.0,
            s,
            palette,
        )
    }

    /// Renders the paste plain/move-to-top switch row plus dual-image and hide-favorite switches.
    fn render_paste_behavior_switches(
        &self,
        cfg: &AppConfig,
        s: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> (AnyElement, AnyElement, AnyElement) {
        let row_a = two_col_row(
            self.config_switch_card(
                "toggle-paste-plain-default",
                &cbx_config::t!("settings.general.paste_plain_label"),
                &cbx_config::t!("settings.general.paste_plain_short_sub"),
                cfg.portable.paste_plain_text_by_default,
                false,
                s,
                palette,
                cx,
                |c| {
                    c.portable.paste_plain_text_by_default = !c.portable.paste_plain_text_by_default
                },
            ),
            self.config_switch_card(
                "toggle-move-to-top",
                &cbx_config::t!("settings.general.move_top_label"),
                &cbx_config::t!("settings.general.move_top_short_sub"),
                cfg.portable.move_to_top_on_use,
                false,
                s,
                palette,
                cx,
                |c| c.portable.move_to_top_on_use = !c.portable.move_to_top_on_use,
            ),
            8.0,
            s,
        );

        let dual_image_card = self.config_switch_card(
            "toggle-dual-image-paste",
            &cbx_config::t!("settings.general.dual_image_paste"),
            &cbx_config::t!("settings.general.dual_image_paste_sub"),
            cfg.portable.dual_channel_image_paste,
            false,
            s,
            palette,
            cx,
            |c| c.portable.dual_channel_image_paste = !c.portable.dual_channel_image_paste,
        );

        let hide_fav_card = self.config_switch_card(
            "toggle-hide-fav-all",
            &cbx_config::t!("settings.general.hide_favorites_in_all"),
            &cbx_config::t!("settings.general.hide_favorites_in_all_sub"),
            cfg.portable.hide_favorites_in_all,
            false,
            s,
            palette,
            cx,
            |c| c.portable.hide_favorites_in_all = !c.portable.hide_favorites_in_all,
        );
        (row_a, dual_image_card, hide_fav_card)
    }

    /// Renders the copy/paste sound cue switch row.
    fn render_sound_cue_switches_row(
        &self,
        cfg: &AppConfig,
        s: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        two_col_row(
            self.render_sound_cue_switch(
                "toggle-sound-on-copy",
                &cbx_config::t!("settings.general.sound_on_copy"),
                &cbx_config::t!("settings.general.sound_on_copy_sub"),
                cfg.portable.sound_on_copy,
                SoundCue::CopyCaptured,
                s,
                palette,
                cx,
                |c| {
                    c.portable.sound_on_copy = !c.portable.sound_on_copy;
                    c.portable.sound_on_copy
                },
            ),
            self.render_sound_cue_switch(
                "toggle-sound-on-paste",
                &cbx_config::t!("settings.general.sound_on_paste"),
                &cbx_config::t!("settings.general.sound_on_paste_sub"),
                cfg.portable.sound_on_paste,
                SoundCue::PasteDispatched,
                s,
                palette,
                cx,
                |c| {
                    c.portable.sound_on_paste = !c.portable.sound_on_paste;
                    c.portable.sound_on_paste
                },
            ),
            8.0,
            s,
        )
    }

    /// Renders the external editor command input card.
    fn render_external_editor_card(&self, s: f32, palette: &ThemePalette) -> AnyElement {
        bento_subcard(
            SettingsTypography::CARD_PAD_Y,
            13.0,
            7.0,
            LayoutSpec::SETTINGS_CARD_RADIUS,
            s,
            palette,
        )
        .id("external-editor-card")
        .debug_selector(|| "external-editor-card".to_owned())
        .child(title_subtitle_stack(
            cbx_config::t!("settings.general.external_editor").into_owned(),
            Some(cbx_config::t!("settings.general.external_editor_sub").into_owned()),
            SettingsTitleStyle::Card,
            false,
            s,
            palette,
        ))
        .child(recessed_input_slot(
            "external-editor-input-shield",
            &self.external_editor_input,
            27.0,
            SettingsTypography::CONTROL_LABEL_PX,
            true,
            None,
            s,
            palette,
        ))
        .into_any_element()
    }

    /// Renders the launch-at-startup and show-tray-icon switch row.
    fn render_startup_and_tray_row(
        &self,
        cfg: &AppConfig,
        s: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let rt_startup = self.ports.clone();
        two_col_row(
            bento_switch_card(
                "toggle-launch-startup",
                &cbx_config::t!("settings.general.launch_startup_label"),
                &cbx_config::t!("settings.general.launch_startup_short_sub"),
                cfg.local.launch_at_startup,
                false,
                s,
                palette,
                cx.listener(move |this, _, _, cx| {
                    let next = !rt_startup.config().snapshot_config().local.launch_at_startup;
                    if let Err(err) = rt_startup.config().set_launch_at_startup(next) {
                        tracing::warn!(error = %err, target = next, "launch-at-startup toggle failed");
                        this.show_feedback_toast(
                            cbx_config::t!(
                                "settings.general.launch_startup_failed_toast",
                                error = err
                            )
                            .into_owned(),
                            true,
                            cx,
                        );
                    }
                    cx.notify();
                }),
            ),
            self.config_switch_card(
                "toggle-show-tray-icon",
                &cbx_config::t!("settings.general.tray_resident_label"),
                &cbx_config::t!("settings.general.tray_resident_sub"),
                cfg.portable.show_tray_icon,
                false,
                s,
                palette,
                cx,
                |c| c.portable.show_tray_icon = !c.portable.show_tray_icon,
            ),
            8.0,
            s,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "sound cue switch binds id, localized labels, active state, preview cue, scale, palette, context, and toggle mutator"
    )]
    fn render_sound_cue_switch(
        &self,
        id: &'static str,
        title: &str,
        subtitle: &str,
        checked: bool,
        cue: SoundCue,
        ui_scale: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
        toggle: impl Fn(&mut AppConfig) -> bool + 'static,
    ) -> AnyElement {
        let rt = self.ports.clone();
        div()
            .w_full()
            .debug_selector(move || id.to_owned())
            .child(bento_switch_card(
                id,
                title,
                subtitle,
                checked,
                false,
                ui_scale,
                palette,
                cx.listener(move |_, _, _, cx| {
                    let mut enabled_now = false;
                    rt.config().update_config(|c| enabled_now = toggle(c));
                    if enabled_now {
                        rt.desktop().play_sound_cue(cue);
                    }
                    cx.notify();
                }),
            ))
            .into_any_element()
    }
}
