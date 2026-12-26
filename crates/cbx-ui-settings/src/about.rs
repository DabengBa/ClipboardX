//! About & Updates preferences page implementing the normal resting view (full brand card,
//! three-column architecture stack grid, up-to-date verification card, and update policy
//! controls) and the update-discovered summary view (compact single-line brand bar and
//! top-docked update summary card linking to the full-island Markdown release notes reader).

use std::sync::Arc;

use cbx_domain::{
    AppConfig, CapabilityBlockReason, CapabilityDegradeReason, CapabilityState,
    DesktopCompanionBridgeStatus, LayoutSpec, Locale, PlatformCapabilities, SelfUpdateStrategy,
    UpdateChannel, UpdateReleaseInfo,
};
use cbx_ipc::host::DesktopPort;
use cbx_ui_primitives::{
    KitIcon, ThemePalette, inter_font_family, kit_icon, reset_blind_drag_click_guard,
    was_blind_drag_consumed,
};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, FontWeight, Hsla, MouseButton, div, px};

use cbx_ipc::host::UpdateStatus;
use cbx_ui_core::platform_bridge::ui_weight_bold;

use super::SettingsView;

mod cards;

use self::cards::{AboutUpdateCardModel, render_about_stack_grid};
use super::release_notes::{parse_release_notes, render_summary_changelog_well};
use super::shared::{
    SegmentedTrackSpec, SettingsTypography, bento_horizontal_card, card_action_btn, spx,
    status_banner, tone_badge,
};

pub(super) const REPO_URL: &str = "https://github.com/GXSZone/ClipboardX";
const NOTICES_URL: &str = "https://github.com/GXSZone/ClipboardX/blob/main/LICENSE-MIT";

impl SettingsView {
    /// Renders the About & Updates settings page in either the normal state or the
    /// update-discovered summary state.
    pub(super) fn render_about_updates(
        &self,
        cfg: &AppConfig,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = cfg.ui_scale_factor();
        let bold = ui_weight_bold();
        let update_state = self.ports.updates().update_status();
        let env_warning = resolve_environment_capability_hint(
            &self.cached_capabilities,
            self.cached_update_strategy,
        );

        let (gap, top_cards) = if let Some(info) = update_state.release_info().cloned() {
            (
                8.0,
                self.render_about_update_available_cards(
                    cfg,
                    info,
                    &update_state,
                    s,
                    bold,
                    palette,
                    cx,
                ),
            )
        } else {
            (
                9.0,
                self.render_about_normal_cards(cfg, &update_state, s, bold, palette, cx),
            )
        };

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(spx(s, gap)))
            .children(top_cards)
            .child(self.config_switch_card(
                "toggle-bg-update",
                &cbx_config::t!("settings.about.bg_update"),
                &cbx_config::t!("settings.about.bg_update_sub"),
                cfg.local.background_auto_update,
                false,
                s,
                palette,
                cx,
                |c| c.local.background_auto_update = !c.local.background_auto_update,
            ))
            .child(self.render_update_channel_card(cfg, s, bold, palette, cx))
            .when_some(
                self.render_companion_bridge_card(s, bold, palette, cx),
                |el, card| el.child(card),
            )
            .child(self.render_diagnostics_logs_card(s, bold, palette, cx))
            .when_some(env_warning, |el, hint| {
                el.child(self.render_environment_hint(hint, s, palette))
            })
            .into_any_element()
    }

    /// Renders the capability warning banner; an Accessibility permission hint opens the OS
    /// settings page when clicked.
    fn render_environment_hint(
        &self,
        hint: EnvironmentHint,
        ui_scale: f32,
        palette: &ThemePalette,
    ) -> AnyElement {
        if !hint.opens_accessibility_settings {
            return status_banner(
                hint.message,
                palette.accent_amber_soft,
                palette.accent_amber_ink,
                ui_scale,
                false,
            )
            .into_any_element();
        }
        let message = format!(
            "{}{}",
            hint.message,
            cbx_config::t!("capabilities.open_accessibility_settings")
        );
        let desktop = self.ports.desktop();
        status_banner(
            message,
            palette.accent_amber_soft,
            palette.accent_amber_ink,
            ui_scale,
            false,
        )
        .id("capability-accessibility-hint")
        .debug_selector(|| "capability-accessibility-hint".to_owned())
        .cursor_pointer()
        .hover(|st| st.opacity(0.86))
        .on_mouse_down(MouseButton::Left, |_, _, _| {
            reset_blind_drag_click_guard();
        })
        .on_click(move |_, _, _| {
            if !was_blind_drag_consumed()
                && let Err(err) = desktop.open_accessibility_settings()
            {
                tracing::warn!(error = %err, "failed to open accessibility settings");
            }
        })
        .into_any_element()
    }

    fn render_credits_btn(
        &self,
        id: &'static str,
        _locale: Locale,
        ui_scale: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        div()
            .id(id)
            .debug_selector(move || id.to_owned())
            .cursor_pointer()
            .rounded(px(spx(ui_scale, 7.0)))
            .bg(palette.bg_control_secondary)
            .hover(|st| st.bg(palette.bg_hover))
            .py(px(spx(ui_scale, 4.5)))
            .px(px(spx(ui_scale, 9.5)))
            .text_size(px(spx(ui_scale, SettingsTypography::CONTROL_LABEL_PX)))
            .line_height(px(spx(ui_scale, SettingsTypography::CONTROL_LABEL_LH)))
            .font_weight(FontWeight::MEDIUM)
            .text_color(palette.text_secondary)
            .on_mouse_down(MouseButton::Left, |_, _, _| {
                reset_blind_drag_click_guard();
            })
            .on_click(cx.listener(|this, _, _, cx| {
                if !was_blind_drag_consumed() {
                    this.credits_expanded = true;
                    cx.notify();
                }
            }))
            .child(cbx_config::t!("settings.about.credits_btn").into_owned())
            .into_any_element()
    }

    fn render_about_normal_cards(
        &self,
        cfg: &AppConfig,
        update_state: &UpdateStatus,
        ui_scale: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Vec<AnyElement> {
        let s = ui_scale;
        let brand_card = self.render_about_brand_card(cfg, s, palette, cx);
        let stack_grid = render_about_stack_grid(s, bold_weight, palette);
        let up_to_date_card =
            self.render_about_up_to_date_card(update_state, s, bold_weight, palette, cx);
        vec![brand_card, stack_grid, up_to_date_card]
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "update-discovered cards bind config, release descriptor, live status, scale, weight, palette, and context"
    )]
    fn render_about_update_available_cards(
        &self,
        cfg: &AppConfig,
        info: UpdateReleaseInfo,
        update_state: &UpdateStatus,
        ui_scale: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Vec<AnyElement> {
        let s = ui_scale;
        let is_downloading = matches!(update_state, UpdateStatus::Downloading(_));
        let is_ready = matches!(update_state, UpdateStatus::ReadyToRestart { .. });
        let compact_brand_bar = self.render_about_update_brand_bar(cfg, s, palette, cx);
        let update_strategy = self.ports.updates().self_update_strategy();
        let is_external_manual = matches!(update_strategy, SelfUpdateStrategy::ExternalManual);
        let status_pill_label = super::shared::update_status_pill_label(
            update_strategy,
            cfg.portable.locale,
            &info.version,
            is_downloading,
            is_ready,
        );
        let (pill_bg, pill_fg) = if is_downloading {
            (palette.accent_blue_soft, palette.accent_blue)
        } else {
            (palette.accent_green_soft, palette.accent_green_ink)
        };
        let published_date = info.published_date().to_owned();
        let parsed_notes = parse_release_notes(&info.notes, cfg.portable.locale);
        let summary_well = render_summary_changelog_well(
            &parsed_notes,
            cfg.portable.locale,
            s,
            palette,
            cx.listener(|this, _, _, cx| {
                this.release_notes_expanded = true;
                cx.notify();
            }),
        );
        let primary_label =
            super::shared::update_primary_action_label(update_strategy, is_downloading, is_ready);
        let update_card = self.render_about_update_card(
            AboutUpdateCardModel {
                info,
                is_checking: matches!(update_state, UpdateStatus::Checking),
                is_downloading,
                is_ready,
                is_external_manual,
                status_pill_label,
                pill_bg,
                pill_fg,
                published_date,
                primary_label,
            },
            summary_well,
            s,
            bold_weight,
            palette,
            cx,
        );
        vec![compact_brand_bar, update_card]
    }

    fn render_update_channel_card(
        &self,
        cfg: &AppConfig,
        ui_scale: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let chan_spec = SegmentedTrackSpec {
            pill_pad_y: 3.5,
            pill_pad_x: 9.0,
            ..SegmentedTrackSpec::settings_compact(ui_scale)
        };
        bento_horizontal_card(
            &cbx_config::t!("settings.about.channel"),
            None,
            Some(&cbx_config::t!("settings.about.channel_sub")),
            self.config_enum_segmented(
                "about-channel-seg",
                chan_spec,
                bold_weight,
                palette,
                cfg.local.update_channel,
                [
                    (
                        cbx_config::t!("settings.about.channel_stable").into_owned(),
                        UpdateChannel::Stable,
                    ),
                    (
                        cbx_config::t!("settings.about.channel_beta").into_owned(),
                        UpdateChannel::Beta,
                    ),
                ],
                |c, ch| c.local.update_channel = ch,
                cx,
            ),
            SettingsTypography::CARD_PAD_Y,
            13.0,
            13.0,
            ui_scale,
            palette,
        )
    }

    fn render_diagnostics_logs_card(
        &self,
        ui_scale: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = ui_scale;
        let actions = div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(spx(s, 6.0)))
            .child(card_action_btn(
                "about-copy-diagnostics-btn",
                &cbx_config::t!("settings.about.copy_diag_btn"),
                26.0,
                10.5,
                SettingsTypography::CONTROL_LABEL_PX,
                palette.bg_selected,
                palette.accent_blue,
                bold_weight,
                false,
                false,
                s,
                cx.listener(|this, _, _, cx| {
                    let res = this.ports.data().copy_diagnostic_report_to_clipboard();
                    this.toast_diagnostic_result(res, "settings.about.diag_copied_toast", cx);
                }),
            ))
            .child(card_action_btn(
                "about-open-logs-btn",
                &cbx_config::t!("settings.about.open_logs_btn"),
                26.0,
                10.5,
                SettingsTypography::CONTROL_LABEL_PX,
                palette.bg_control_secondary,
                palette.text_secondary,
                FontWeight::MEDIUM,
                false,
                false,
                s,
                cx.listener(|this, _, _, cx| {
                    let res = this.ports.data().open_logs_directory();
                    this.toast_diagnostic_result(res, "settings.about.logs_opened_toast", cx);
                }),
            ))
            .into_any_element();

        bento_horizontal_card(
            &cbx_config::t!("settings.about.diag_card_title"),
            None,
            Some(&cbx_config::t!("settings.about.diag_card_sub")),
            actions,
            SettingsTypography::CARD_PAD_Y,
            13.0,
            13.0,
            s,
            palette,
        )
    }

    /// Renders the optional desktop-shell companion bridge card when applicable (e.g. GNOME
    /// Wayland sessions lacking native `ext-data-control-v1`).
    pub(super) fn render_companion_bridge_card(
        &self,
        ui_scale: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        if !self.cached_capabilities.shows_companion_bridge_card() {
            return None;
        }
        let s = ui_scale;
        let status = self.cached_capabilities.companion_bridge_status;
        let (badge_label, badge_bg, badge_fg, subtitle) = match status {
            DesktopCompanionBridgeStatus::NotApplicable => return None,
            DesktopCompanionBridgeStatus::NotInstalled => (
                cbx_config::t!("settings.about.companion_bridge_badge_missing").into_owned(),
                palette.accent_amber_soft,
                palette.accent_amber_ink,
                cbx_config::t!("settings.about.companion_bridge_sub_missing").into_owned(),
            ),
            DesktopCompanionBridgeStatus::InstalledOutdated => (
                cbx_config::t!("settings.about.companion_bridge_badge_outdated").into_owned(),
                palette.accent_amber_soft,
                palette.accent_amber_ink,
                cbx_config::t!("settings.about.companion_bridge_sub_outdated").into_owned(),
            ),
            DesktopCompanionBridgeStatus::InstalledInactive => (
                cbx_config::t!("settings.about.companion_bridge_badge_inactive").into_owned(),
                palette.bg_selected,
                palette.accent_blue,
                cbx_config::t!("settings.about.companion_bridge_sub_inactive").into_owned(),
            ),
            DesktopCompanionBridgeStatus::Active => (
                cbx_config::t!("settings.about.companion_bridge_badge_active").into_owned(),
                palette.accent_green_soft,
                palette.accent_green_ink,
                cbx_config::t!("settings.about.companion_bridge_sub_active").into_owned(),
            ),
        };

        let badge = tone_badge(
            badge_label,
            badge_bg,
            badge_fg,
            SettingsTypography::BADGE_PX,
            bold_weight,
            s,
        );

        let primary_label = if status == DesktopCompanionBridgeStatus::InstalledOutdated {
            cbx_config::t!("settings.about.companion_bridge_update_btn").into_owned()
        } else {
            cbx_config::t!("settings.about.companion_bridge_install_btn").into_owned()
        };

        let show_install_btn = status != DesktopCompanionBridgeStatus::Active;
        let actions = div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(spx(s, 6.0)))
            .when(show_install_btn, |el| {
                el.child(card_action_btn(
                    "companion-bridge-install-btn",
                    &primary_label,
                    26.0,
                    10.5,
                    SettingsTypography::CONTROL_LABEL_PX,
                    palette.bg_selected,
                    palette.accent_blue,
                    bold_weight,
                    false,
                    false,
                    s,
                    cx.listener(|this, _, _, cx| {
                        let res = this.ports.desktop().install_desktop_companion_bridge();
                        this.refresh_platform_capabilities(cx);
                        match res {
                            Ok(report) => {
                                let toast = if report.status_after.is_active() {
                                    cbx_config::t!("settings.about.companion_bridge_toast_active")
                                        .into_owned()
                                } else if report.restart_session_recommended {
                                    cbx_config::t!(
                                        "settings.about.companion_bridge_toast_relogin",
                                        dir = report.install_dir.as_str()
                                    )
                                    .into_owned()
                                } else {
                                    cbx_config::t!(
                                        "settings.about.companion_bridge_toast_installed",
                                        dir = report.install_dir.as_str()
                                    )
                                    .into_owned()
                                };
                                this.show_feedback_toast(toast, false, cx);
                            }
                            Err(err) => {
                                this.show_feedback_toast(
                                    cbx_config::t!(
                                        "settings.about.diag_action_failed_toast",
                                        error = err.to_string()
                                    )
                                    .into_owned(),
                                    true,
                                    cx,
                                );
                            }
                        }
                    }),
                ))
            })
            .child(card_action_btn(
                "companion-bridge-recheck-btn",
                &cbx_config::t!("settings.about.recheck_btn"),
                26.0,
                10.5,
                SettingsTypography::CONTROL_LABEL_PX,
                palette.bg_control_secondary,
                palette.text_secondary,
                FontWeight::MEDIUM,
                false,
                false,
                s,
                cx.listener(|this, _, _, cx| {
                    this.refresh_platform_capabilities(cx);
                    this.show_feedback_toast(
                        cbx_config::t!("settings.about.companion_bridge_toast_rechecked")
                            .into_owned(),
                        false,
                        cx,
                    );
                }),
            ))
            .into_any_element();

        Some(bento_horizontal_card(
            &cbx_config::t!("settings.about.companion_bridge_title"),
            Some(badge.into_any_element()),
            Some(&subtitle),
            actions,
            SettingsTypography::CARD_PAD_Y,
            13.0,
            13.0,
            s,
            palette,
        ))
    }

    fn toast_diagnostic_result<E: std::fmt::Display>(
        &mut self,
        res: Result<(), E>,
        ok_key: &str,
        cx: &mut Context<'_, Self>,
    ) {
        match res {
            Ok(()) => self.show_feedback_toast(
                cbx_config::i18n::translate(ok_key).into_owned(),
                false,
                cx,
            ),
            Err(err) => self.show_feedback_toast(
                cbx_config::t!(
                    "settings.about.diag_action_failed_toast",
                    error = err.to_string()
                )
                .into_owned(),
                true,
                cx,
            ),
        }
    }

    /// Renders an instant offline open-source credits reader inside the right content island.
    pub(super) fn render_full_island_credits(
        &self,
        cfg: &AppConfig,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = cfg.ui_scale_factor();
        let bold = ui_weight_bold();
        let system = self.ports.desktop();
        let credits = [
            (
                "GPUI & gpui-component",
                "Apache-2.0 / MIT",
                cbx_config::t!("settings.about.credit_gpui"),
            ),
            (
                "SQLite 3 & rusqlite",
                "Public Domain / MIT",
                cbx_config::t!("settings.about.credit_sqlite"),
            ),
            (
                "RustCrypto (ChaCha20-Poly1305 / Argon2 / Ed25519)",
                "Apache-2.0 / MIT",
                cbx_config::t!("settings.about.credit_rustcrypto"),
            ),
            (
                "Inter & Fira Code & Noto Sans SC",
                "SIL OFL 1.1",
                cbx_config::t!("settings.about.credit_fonts"),
            ),
            (
                "RapidOCR (ONNX Runtime Plugin)",
                "Apache-2.0",
                cbx_config::t!("settings.about.credit_rapidocr"),
            ),
        ];

        div()
            .id("settings-credits-island")
            .debug_selector(|| "settings-credits-island".to_owned())
            .flex_1()
            .min_w_0()
            .h_full()
            .rounded(px(spx(s, LayoutSpec::RIGHT_SURFACE_RADIUS)))
            .bg(palette.bg_surface)
            .pt(px(spx(s, 12.0)))
            .pb(px(spx(s, 12.0)))
            .px(px(spx(s, 14.0)))
            .flex()
            .flex_col()
            .gap(px(spx(s, 10.0)))
            .overflow_hidden()
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(spx(s, 8.0)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(spx(s, 8.0)))
                            .child(
                                div()
                                    .id("credits-back-btn")
                                    .debug_selector(|| "credits-back-btn".to_owned())
                                    .cursor_pointer()
                                    .size(px(spx(s, 26.0)))
                                    .rounded(px(spx(s, 7.0)))
                                    .bg(palette.bg_subcard)
                                    .hover(|st| st.bg(palette.bg_hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_mouse_down(MouseButton::Left, |_, _, _| {
                                        reset_blind_drag_click_guard();
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if !was_blind_drag_consumed() {
                                            this.credits_expanded = false;
                                            cx.notify();
                                        }
                                    }))
                                    .child(kit_icon(
                                        KitIcon::ChevronLeft,
                                        spx(s, 13.0),
                                        palette.text_secondary,
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(spx(s, 13.0)))
                                    .line_height(px(spx(s, 17.0)))
                                    .font_weight(bold)
                                    .text_color(palette.text_primary)
                                    .child(
                                        cbx_config::t!("settings.about.credits_heading")
                                            .into_owned(),
                                    ),
                            ),
                    )
                    .child(external_pill_btn(
                        "credits-license-external-btn",
                        &cbx_config::t!("settings.about.view_license_btn"),
                        NOTICES_URL,
                        false,
                        system,
                        s,
                        palette,
                    )),
            )
            .child(
                div()
                    .id("credits-scroll-list")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(spx(s, 7.0)))
                    .children(credits.iter().map(|(name, lic, desc)| {
                        div()
                            .w_full()
                            .rounded(px(spx(s, LayoutSpec::SETTINGS_CARD_RADIUS)))
                            .bg(palette.bg_subcard)
                            .py(px(spx(s, 9.0)))
                            .px(px(spx(s, 12.0)))
                            .flex()
                            .flex_col()
                            .gap(px(spx(s, 3.0)))
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(spx(s, 8.0)))
                                    .child(
                                        div()
                                            .font_family(inter_font_family())
                                            .text_size(px(spx(
                                                s,
                                                SettingsTypography::CARD_TITLE_PX,
                                            )))
                                            .line_height(px(spx(
                                                s,
                                                SettingsTypography::CARD_TITLE_LH,
                                            )))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(palette.text_primary)
                                            .child((*name).to_owned()),
                                    )
                                    .child(
                                        tone_badge(
                                            *lic,
                                            palette.bg_surface,
                                            palette.text_tertiary,
                                            SettingsTypography::BADGE_PX,
                                            FontWeight::MEDIUM,
                                            s,
                                        )
                                        .font_family(inter_font_family()),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(spx(s, SettingsTypography::CARD_SUBTITLE_PX)))
                                    .line_height(px(spx(s, SettingsTypography::CARD_SUBTITLE_LH)))
                                    .text_color(palette.text_tertiary)
                                    .child(desc.as_ref().to_owned()),
                            )
                    })),
            )
            .into_any_element()
    }
}

/// Capability warning shown at the bottom of the About page.
struct EnvironmentHint {
    message: String,
    /// The warning is about a missing Accessibility permission the OS settings can grant.
    opens_accessibility_settings: bool,
}

impl EnvironmentHint {
    fn for_state(message: String, state: CapabilityState) -> Self {
        Self {
            message,
            opens_accessibility_settings: matches!(
                state,
                CapabilityState::Degraded {
                    reason: CapabilityDegradeReason::RequiresAccessibilityPermission
                } | CapabilityState::Unsupported {
                    reason: CapabilityBlockReason::MissingAccessibilityPermission
                }
            ),
        }
    }
}

fn resolve_environment_capability_hint(
    caps: &PlatformCapabilities,
    update_strategy: SelfUpdateStrategy,
) -> Option<EnvironmentHint> {
    let watch_state = caps.clipboard_watch_state();
    let paste_state = caps.auto_paste_state();
    let translated = |key: &str| cbx_config::i18n::translate(key).into_owned();
    match watch_state {
        CapabilityState::Unsupported { reason } => Some(EnvironmentHint::for_state(
            translated(reason.locale_key()),
            watch_state,
        )),
        CapabilityState::Degraded { reason }
            if reason == CapabilityDegradeReason::RequiresClipboardAccessPermission =>
        {
            Some(EnvironmentHint::for_state(
                translated(reason.locale_key()),
                watch_state,
            ))
        }
        CapabilityState::Supported | CapabilityState::Degraded { .. } => {
            if let Some(reason_key) = paste_state.reason_locale_key() {
                Some(EnvironmentHint::for_state(
                    translated(reason_key),
                    paste_state,
                ))
            } else if let Some(reason_key) = watch_state.reason_locale_key() {
                Some(EnvironmentHint::for_state(
                    translated(reason_key),
                    watch_state,
                ))
            } else {
                (!update_strategy.supports_in_app_update()).then(|| EnvironmentHint {
                    message: cbx_config::t!("settings.about.readonly_install_hint").into_owned(),
                    opens_accessibility_settings: false,
                })
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "tech stack card binds badge label/colors, headline, description, scale, weight, and theme palette"
)]
fn tech_stack_card(
    badge: &str,
    badge_bg: Hsla,
    badge_fg: Hsla,
    headline: &str,
    subtitle: &str,
    ui_scale: f32,
    bold_weight: FontWeight,
    palette: &ThemePalette,
) -> AnyElement {
    div()
        .flex_1()
        .min_w_0()
        .min_h(px(spx(ui_scale, 72.0)))
        .rounded(px(spx(ui_scale, LayoutSpec::SETTINGS_CARD_RADIUS)))
        .bg(palette.bg_subcard)
        .pt(px(spx(ui_scale, SettingsTypography::CARD_PAD_Y)))
        .pb(px(spx(ui_scale, SettingsTypography::CARD_PAD_Y)))
        .px(px(spx(ui_scale, 11.0)))
        .flex()
        .flex_col()
        .items_start()
        .gap(px(spx(ui_scale, 4.5)))
        .child(tone_badge(
            badge,
            badge_bg,
            badge_fg,
            SettingsTypography::BADGE_PX,
            bold_weight,
            ui_scale,
        ))
        .child(
            div()
                .w_full()
                .text_size(px(spx(ui_scale, SettingsTypography::CARD_TITLE_PX)))
                .line_height(px(spx(ui_scale, SettingsTypography::CARD_TITLE_LH)))
                .font_weight(SettingsTypography::CARD_TITLE_WEIGHT)
                .text_color(palette.text_primary)
                .truncate()
                .child(headline.to_owned()),
        )
        .child(
            div()
                .w_full()
                .text_size(px(spx(ui_scale, SettingsTypography::CARD_SUBTITLE_PX)))
                .line_height(px(spx(ui_scale, SettingsTypography::CARD_SUBTITLE_LH)))
                .text_color(palette.text_tertiary)
                .truncate()
                .child(subtitle.to_owned()),
        )
        .into_any_element()
}

fn external_pill_btn(
    id: &'static str,
    label: &str,
    url: &'static str,
    latin_font: bool,
    system: Arc<dyn DesktopPort>,
    ui_scale: f32,
    palette: &ThemePalette,
) -> AnyElement {
    div()
        .id(id)
        .cursor_pointer()
        .rounded(px(spx(ui_scale, 7.0)))
        .bg(palette.bg_control_secondary)
        .hover(|st| st.opacity(0.86))
        .py(px(spx(ui_scale, 4.5)))
        .px(px(spx(ui_scale, 9.5)))
        .when(latin_font, |el| el.font_family(inter_font_family()))
        .text_size(px(spx(ui_scale, SettingsTypography::CONTROL_LABEL_PX)))
        .line_height(px(spx(ui_scale, SettingsTypography::CONTROL_LABEL_LH)))
        .font_weight(if latin_font {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        })
        .text_color(palette.text_secondary)
        .on_mouse_down(MouseButton::Left, |_, _, _| {
            reset_blind_drag_click_guard();
        })
        .on_click(move |_, _, _| {
            if !was_blind_drag_consumed() {
                let _ = system.open_external_url(url);
            }
        })
        .child(label.to_owned())
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use cbx_domain::{CapabilityBlockReason, CapabilityDegradeReason, CapabilityState};

    use super::EnvironmentHint;

    #[test]
    fn only_accessibility_permission_hints_open_the_settings_page() {
        let opens =
            |state| EnvironmentHint::for_state(String::new(), state).opens_accessibility_settings;
        assert!(opens(CapabilityState::Degraded {
            reason: CapabilityDegradeReason::RequiresAccessibilityPermission
        }));
        assert!(opens(CapabilityState::Unsupported {
            reason: CapabilityBlockReason::MissingAccessibilityPermission
        }));
        assert!(!opens(CapabilityState::Degraded {
            reason: CapabilityDegradeReason::RequiresClipboardAccessPermission
        }));
        assert!(!opens(CapabilityState::Supported));
    }
}
