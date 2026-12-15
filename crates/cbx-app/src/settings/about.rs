//! About & Updates preferences page implementing the normal resting view (full brand card,
//! three-column architecture stack grid, up-to-date verification card, and update policy
//! controls) and the update-discovered summary view (compact single-line brand bar and
//! top-docked update summary card linking to the full-island Markdown release notes reader).

use std::rc::Rc;
use std::sync::Arc;

use cbx_model::{
    AppConfig, CapabilityDegradeReason, CapabilityState, LayoutSpec, Locale, PlatformCapabilities,
    SelfUpdateStrategy, UpdateChannel, UpdateReleaseInfo,
};
use cbx_platform::SystemBackend;
use cbx_ui_primitives::{
    AppIcon, KitIcon, ThemePalette, app_icon, brand_app_icon, inter_font_family, kit_icon,
    reset_blind_drag_click_guard, was_blind_drag_consumed,
};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, FontWeight, Hsla, MouseButton, div, px};

use crate::platform_bridge::ui_weight_bold;
use crate::runtime::UpdateStatus;

use super::SettingsView;
use super::release_notes::{parse_release_notes_sections, render_summary_changelog_well};
use super::shared::{
    SegmentedTrackSpec, bento_horizontal_card, bi, card_action_btn, spx, status_banner,
    title_subtitle_stack, tone_badge,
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
        let update_state = self.runtime.update_status();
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
                &crate::t!("settings.about.bg_update"),
                &crate::t!("settings.about.bg_update_sub"),
                cfg.background_auto_update,
                false,
                s,
                bold,
                palette,
                cx,
                |c| c.background_auto_update = !c.background_auto_update,
            ))
            .child(self.render_update_channel_card(cfg, s, bold, palette, cx))
            .child(self.render_diagnostics_logs_card(s, bold, palette, cx))
            .when_some(env_warning, |el, warn| {
                el.child(status_banner(
                    warn,
                    palette.accent_amber_soft,
                    palette.accent_amber_ink,
                    s,
                    false,
                ))
            })
            .into_any_element()
    }

    fn render_credits_btn(
        &self,
        id: &'static str,
        locale: Locale,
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
            .px(px(spx(ui_scale, 9.0)))
            .text_size(px(spx(ui_scale, 9.5)))
            .line_height(px(spx(ui_scale, 12.0)))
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
            .child(bi(locale, "致谢", "Credits"))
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
        let system = &self.runtime.platform.system;
        let is_checking = matches!(update_state, UpdateStatus::Checking);

        let brand_card = div()
            .w_full()
            .min_h(px(spx(s, 62.0)))
            .rounded(px(spx(s, LayoutSpec::SETTINGS_CARD_RADIUS)))
            .bg(palette.bg_subcard)
            .py(px(spx(s, 12.0)))
            .px(px(spx(s, 14.0)))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(spx(s, 12.0)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(spx(s, 12.0)))
                    .child(brand_app_icon(spx(s, 38.0)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(spx(s, 3.0)))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(spx(s, 6.0)))
                                    .child(
                                        div()
                                            .font_family(inter_font_family())
                                            .text_size(px(spx(s, 14.0)))
                                            .line_height(px(spx(s, 17.0)))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(palette.text_primary)
                                            .child("ClipboardX"),
                                    )
                                    .child(
                                        tone_badge(
                                            format!("v{}", env!("CARGO_PKG_VERSION")),
                                            palette.bg_selected,
                                            palette.accent_blue,
                                            9.0,
                                            FontWeight::BOLD,
                                            s,
                                        )
                                        .font_family(inter_font_family()),
                                    )
                                    .child(tone_badge(
                                        bi(cfg.locale, "MIT 开源", "MIT OSS"),
                                        palette.bg_surface,
                                        palette.text_muted,
                                        8.8,
                                        FontWeight::MEDIUM,
                                        s,
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(spx(s, 9.8)))
                                    .line_height(px(spx(s, 13.0)))
                                    .text_color(palette.text_muted)
                                    .truncate()
                                    .child(crate::t!("settings.about.zero_telemetry").into_owned()),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(spx(s, 6.0)))
                    .child(external_pill_btn(
                        "about-github-btn",
                        "GitHub ↗",
                        REPO_URL,
                        true,
                        Arc::clone(system),
                        s,
                        palette,
                    ))
                    .child(self.render_credits_btn(
                        "about-notices-btn",
                        cfg.locale,
                        s,
                        palette,
                        cx,
                    )),
            )
            .into_any_element();

        let stack_grid = div()
            .w_full()
            .flex()
            .items_stretch()
            .gap(px(spx(s, 8.0)))
            .child(tech_stack_card(
                &crate::t!("settings.about.stack_engine"),
                palette.bg_selected,
                palette.accent_blue,
                "Rust 2024 + GPUI",
                &crate::t!("settings.about.stack_engine_val"),
                s,
                bold_weight,
                palette,
            ))
            .child(tech_stack_card(
                &crate::t!("settings.about.stack_crypto"),
                palette.accent_green_soft,
                palette.accent_green_ink,
                &crate::t!("settings.about.stack_crypto_val"),
                bi(
                    cfg.locale,
                    "极速 FTS5 检索 · 凭证独立加密",
                    "Fast SQLite FTS5 · Encrypted Vault",
                ),
                s,
                bold_weight,
                palette,
            ))
            .child(tech_stack_card(
                &crate::t!("settings.about.stack_os"),
                palette.accent_purple_soft,
                palette.accent_purple,
                &crate::t!("settings.about.stack_arch_val"),
                bi(
                    cfg.locale,
                    "三端物理隔离 · 零遥测纯离线",
                    "Strict 14-Crate DAG · Offline",
                ),
                s,
                bold_weight,
                palette,
            ))
            .into_any_element();

        let (icon_bg, icon_el, status_title, status_sub) = match update_state {
            UpdateStatus::Checking => (
                palette.bg_selected,
                app_icon(AppIcon::CheckUpdate, spx(s, 13.0), palette.accent_blue),
                crate::t!("settings.about.checking").into_owned(),
                crate::t!("settings.about.idle_title").into_owned(),
            ),
            UpdateStatus::Error(err) => (
                palette.accent_red_soft,
                kit_icon(KitIcon::CircleAlert, spx(s, 13.0), palette.accent_red),
                bi(cfg.locale, "检测更新未完成", "Update check incomplete").to_owned(),
                err.clone(),
            ),
            UpdateStatus::AppliedPendingRelaunch(_) => (
                palette.accent_green_soft,
                kit_icon(KitIcon::Check, spx(s, 13.0), palette.accent_green),
                crate::t!("settings.about.restarted_msg").into_owned(),
                crate::t!("settings.about.idle_title").into_owned(),
            ),
            _ => (
                palette.accent_green_soft,
                kit_icon(KitIcon::Check, spx(s, 13.0), palette.accent_green),
                bi(cfg.locale, "当前已是最新版本", "ClipboardX is up to date").to_owned(),
                format!(
                    "v{} · {} · {}",
                    env!("CARGO_PKG_VERSION"),
                    self.cached_capabilities.display_label(),
                    crate::t!("settings.about.idle_title")
                ),
            ),
        };

        let rt_check = Rc::clone(&self.runtime);
        let check_label = if is_checking {
            crate::t!("settings.ocr.connecting_btn").into_owned()
        } else {
            crate::t!("settings.about.check_now").into_owned()
        };
        let up_to_date_card = div()
            .w_full()
            .min_h(px(spx(s, 49.0)))
            .rounded(px(spx(s, LayoutSpec::SETTINGS_CARD_RADIUS)))
            .bg(palette.bg_subcard)
            .py(px(spx(s, 11.0)))
            .px(px(spx(s, 13.0)))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(spx(s, 10.0)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(spx(s, 9.0)))
                    .child(
                        div()
                            .size(px(spx(s, 26.0)))
                            .rounded(px(spx(s, 7.0)))
                            .bg(icon_bg)
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .child(icon_el),
                    )
                    .child(title_subtitle_stack(
                        status_title,
                        Some(status_sub),
                        11.5,
                        9.2,
                        bold_weight,
                        true,
                        s,
                        palette,
                    )),
            )
            .child(card_action_btn(
                "about-check-update-btn",
                &check_label,
                25.0,
                11.0,
                10.0,
                palette.bg_selected,
                palette.accent_blue,
                bold_weight,
                is_checking,
                false,
                s,
                cx.listener(move |_, _, _, cx| {
                    rt_check.check_updates_manual();
                    cx.notify();
                }),
            ))
            .into_any_element();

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
        let system = &self.runtime.platform.system;
        let is_checking = matches!(update_state, UpdateStatus::Checking);
        let is_downloading = matches!(update_state, UpdateStatus::Downloading(_));
        let is_ready = matches!(update_state, UpdateStatus::ReadyToRestart { .. });

        let compact_brand_bar = div()
            .w_full()
            .min_h(px(spx(s, 36.0)))
            .rounded(px(spx(s, 9.0)))
            .bg(palette.bg_subcard)
            .py(px(spx(s, 7.0)))
            .px(px(spx(s, 10.0)))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(spx(s, 8.0)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(spx(s, 8.0)))
                    .child(brand_app_icon(spx(s, 22.0)))
                    .child(
                        div()
                            .font_family(inter_font_family())
                            .text_size(px(spx(s, 11.5)))
                            .line_height(px(spx(s, 15.0)))
                            .font_weight(FontWeight::BOLD)
                            .text_color(palette.text_primary)
                            .truncate()
                            .child(format!("ClipboardX v{}", env!("CARGO_PKG_VERSION"))),
                    )
                    .child(tone_badge(
                        bi(cfg.locale, "MIT 开源 · 零遥测", "MIT OSS · Zero Telemetry"),
                        palette.bg_surface,
                        palette.text_muted,
                        8.5,
                        FontWeight::MEDIUM,
                        s,
                    )),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(spx(s, 5.0)))
                    .child(external_pill_btn(
                        "about-compact-github-btn",
                        "GitHub ↗",
                        REPO_URL,
                        true,
                        Arc::clone(system),
                        s,
                        palette,
                    ))
                    .child(self.render_credits_btn(
                        "about-compact-notices-btn",
                        cfg.locale,
                        s,
                        palette,
                        cx,
                    )),
            )
            .into_any_element();

        let status_pill_label = if is_downloading {
            format!("● {}", crate::t!("settings.about.downloading"))
        } else if is_ready {
            match cfg.locale {
                Locale::ZhCn => format!("● v{} 已验签就绪", info.version),
                Locale::EnUs => format!("● v{} Verified & Ready", info.version),
            }
        } else {
            format!(
                "● {}",
                crate::t!("settings.about.banner_available", version = info.version)
            )
        };
        let (pill_bg, pill_fg) = if is_downloading {
            (palette.accent_blue_soft, palette.accent_blue)
        } else {
            (palette.accent_green_soft, palette.accent_green_ink)
        };
        let published_date = info.published_date().to_owned();
        let sections = parse_release_notes_sections(&info.notes, cfg.locale);
        let total_bullets: usize = sections.iter().map(|sec| sec.items.len()).sum();

        let summary_well = render_summary_changelog_well(
            &sections,
            total_bullets,
            cfg.locale,
            s,
            bold_weight,
            palette,
        );

        let rt_apply = Rc::clone(&self.runtime);
        let rt_dl = Rc::clone(&self.runtime);
        let rt_ignore = Rc::clone(&self.runtime);
        let rt_recheck = Rc::clone(&self.runtime);
        let on_close_later = Rc::clone(&self.on_close);
        let ignore_ver = info.version.clone();
        let dl_info = info;

        let primary_label = if is_downloading {
            crate::t!("settings.ocr.connecting_btn").into_owned()
        } else if is_ready {
            crate::t!("settings.about.restart_install").into_owned()
        } else {
            crate::t!("settings.about.download_btn").into_owned()
        };

        let update_card = div()
            .w_full()
            .rounded(px(spx(s, 11.0)))
            .bg(palette.bg_subcard)
            .py(px(spx(s, 10.0)))
            .px(px(spx(s, 12.0)))
            .flex()
            .flex_col()
            .gap(px(spx(s, 8.0)))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(spx(s, 8.0)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(spx(s, 6.0)))
                            .child(
                                tone_badge(
                                    status_pill_label,
                                    pill_bg,
                                    pill_fg,
                                    9.0,
                                    FontWeight::MEDIUM,
                                    s,
                                )
                                .truncate(),
                            )
                            .when(!published_date.is_empty(), |el| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .font_family(inter_font_family())
                                        .text_size(px(spx(s, 9.0)))
                                        .line_height(px(spx(s, 12.0)))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(palette.text_placeholder)
                                        .child(published_date),
                                )
                            }),
                    )
                    .child(card_action_btn(
                        "about-expand-release-notes-btn",
                        &crate::t!("settings.about.expand_full_notes"),
                        23.0,
                        9.0,
                        9.5,
                        palette.accent_blue_soft,
                        palette.accent_blue,
                        bold_weight,
                        false,
                        false,
                        s,
                        cx.listener(|this, _, _, cx| {
                            this.release_notes_expanded = true;
                            cx.notify();
                        }),
                    )),
            )
            .child(summary_well)
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(spx(s, 6.0)))
                    .child(card_action_btn(
                        "about-update-primary-btn",
                        &primary_label,
                        27.0,
                        12.0,
                        10.0,
                        palette.accent_blue,
                        palette.accent_on_primary,
                        bold_weight,
                        is_downloading,
                        false,
                        s,
                        cx.listener(move |_, _, _, cx| {
                            if is_ready {
                                if matches!(rt_apply.apply_staged_update_and_handoff(), Ok(true)) {
                                    cx.quit();
                                }
                            } else {
                                rt_dl.download_update_async(dl_info.clone());
                            }
                            cx.notify();
                        }),
                    ))
                    .when(!is_downloading, |row| {
                        let later_cb = Rc::clone(&on_close_later);
                        let ver_for_ignore = ignore_ver.clone();
                        let rt_ig = Rc::clone(&rt_ignore);
                        row.child(card_action_btn(
                            "about-update-later-btn",
                            &crate::t!("settings.about.restart_later"),
                            27.0,
                            9.0,
                            9.5,
                            palette.bg_control_secondary,
                            palette.text_secondary,
                            FontWeight::MEDIUM,
                            false,
                            false,
                            s,
                            cx.listener(move |_, _, win, cx| {
                                later_cb(win, cx);
                            }),
                        ))
                        .child(card_action_btn(
                            "about-update-ignore-btn",
                            &crate::t!("settings.about.ignore_version"),
                            27.0,
                            9.0,
                            9.5,
                            palette.bg_control_secondary,
                            palette.text_muted,
                            FontWeight::MEDIUM,
                            false,
                            false,
                            s,
                            cx.listener(move |this, _, _, cx| {
                                rt_ig.ignore_update_version(&ver_for_ignore);
                                this.release_notes_expanded = false;
                                cx.notify();
                            }),
                        ))
                    })
                    .child(div().flex_1())
                    .child(card_action_btn(
                        "about-update-recheck-btn",
                        &crate::t!("settings.about.recheck_btn"),
                        27.0,
                        9.0,
                        9.5,
                        palette.bg_control_secondary,
                        palette.text_secondary,
                        FontWeight::MEDIUM,
                        is_checking || is_downloading,
                        false,
                        s,
                        cx.listener(move |_, _, _, cx| {
                            rt_recheck.check_updates_manual();
                            cx.notify();
                        }),
                    )),
            )
            .into_any_element();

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
            pill_pad_y: 3.0,
            pill_pad_x: 9.0,
            font_px: 9.2,
            ..SegmentedTrackSpec::settings_compact(ui_scale)
        };
        bento_horizontal_card(
            &crate::t!("settings.about.channel"),
            None,
            Some(&crate::t!("settings.about.channel_sub")),
            self.config_enum_segmented(
                "about-channel-seg",
                chan_spec,
                bold_weight,
                palette,
                cfg.update_channel,
                [
                    (
                        crate::t!("settings.about.channel_stable").into_owned(),
                        UpdateChannel::Stable,
                    ),
                    (
                        crate::t!("settings.about.channel_beta").into_owned(),
                        UpdateChannel::Beta,
                    ),
                ],
                |c, ch| c.update_channel = ch,
                cx,
            ),
            8.0,
            13.0,
            13.0,
            ui_scale,
            bold_weight,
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
                &crate::t!("settings.about.copy_diag_btn"),
                25.0,
                10.0,
                9.5,
                palette.bg_selected,
                palette.accent_blue,
                bold_weight,
                false,
                false,
                s,
                cx.listener(|this, _, _, cx| {
                    let res = this.runtime.copy_diagnostic_report_to_clipboard();
                    this.toast_diagnostic_result(res, "settings.about.diag_copied_toast", cx);
                }),
            ))
            .child(card_action_btn(
                "about-open-logs-btn",
                &crate::t!("settings.about.open_logs_btn"),
                25.0,
                10.0,
                9.5,
                palette.bg_control_secondary,
                palette.text_secondary,
                FontWeight::MEDIUM,
                false,
                false,
                s,
                cx.listener(|this, _, _, cx| {
                    let res = this.runtime.open_logs_directory();
                    this.toast_diagnostic_result(res, "settings.about.logs_opened_toast", cx);
                }),
            ))
            .into_any_element();

        bento_horizontal_card(
            &crate::t!("settings.about.diag_card_title"),
            None,
            Some(&crate::t!("settings.about.diag_card_sub")),
            actions,
            8.0,
            13.0,
            13.0,
            s,
            bold_weight,
            palette,
        )
    }

    fn toast_diagnostic_result<E: std::fmt::Display>(
        &mut self,
        res: Result<(), E>,
        ok_key: &str,
        cx: &mut Context<'_, Self>,
    ) {
        match res {
            Ok(()) => {
                self.show_feedback_toast(crate::i18n::translate(ok_key).into_owned(), false, cx)
            }
            Err(err) => self.show_feedback_toast(
                crate::t!(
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
        let system = Arc::clone(&self.runtime.platform.system);
        let credits: &[(&str, &str, &str)] = &[
            (
                "GPUI & gpui-component",
                "Apache-2.0 / MIT",
                bi(
                    cfg.locale,
                    "硬件加速跨平台桌面 UI 渲染与基础交互组件",
                    "Hardware-accelerated cross-platform desktop UI toolkit",
                ),
            ),
            (
                "SQLite 3 & rusqlite",
                "Public Domain / MIT",
                bi(
                    cfg.locale,
                    "嵌入式明文历史数据库、FTS5 全文索引与多格式持久化",
                    "Embedded history database and FTS5 full-text search engine",
                ),
            ),
            (
                "RustCrypto (ChaCha20-Poly1305 / Argon2 / Ed25519)",
                "Apache-2.0 / MIT",
                bi(
                    cfg.locale,
                    "独立保险箱加密、端到端加密同步信封与更新包签名核验",
                    "Vault encryption, E2EE sync envelopes, and update signature verification",
                ),
            ),
            (
                "Inter & Fira Code & Noto Sans SC",
                "SIL OFL 1.1",
                bi(
                    cfg.locale,
                    "跨平台统一开源 UI 排版、徽章键帽与等宽代码字体家族",
                    "Open-source UI, badge/keycap, and monospace code font families",
                ),
            ),
            (
                "RapidOCR (ONNX Runtime Plugin)",
                "Apache-2.0",
                bi(
                    cfg.locale,
                    "可选离线高精度中英混合图像文字识别插件引擎",
                    "Optional offline high-accuracy CJK/Latin OCR plugin engine",
                ),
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
                                    .child(bi(
                                        cfg.locale,
                                        "开源组件与社区致谢",
                                        "Open-Source Credits & Licenses",
                                    )),
                            ),
                    )
                    .child(external_pill_btn(
                        "credits-license-external-btn",
                        bi(cfg.locale, "查看许可证 ↗", "MIT License ↗"),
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
                                            .text_size(px(spx(s, 10.5)))
                                            .line_height(px(spx(s, 14.0)))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(palette.text_primary)
                                            .child((*name).to_owned()),
                                    )
                                    .child(
                                        tone_badge(
                                            *lic,
                                            palette.bg_surface,
                                            palette.text_muted,
                                            8.5,
                                            FontWeight::SEMIBOLD,
                                            s,
                                        )
                                        .font_family(inter_font_family()),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(spx(s, 9.2)))
                                    .line_height(px(spx(s, 13.0)))
                                    .text_color(palette.text_muted)
                                    .child((*desc).to_owned()),
                            )
                    })),
            )
            .into_any_element()
    }
}

fn resolve_environment_capability_hint(
    caps: &PlatformCapabilities,
    update_strategy: SelfUpdateStrategy,
) -> Option<String> {
    let watch_state = caps.clipboard_watch_state();
    let paste_state = caps.auto_paste_state();
    match watch_state {
        CapabilityState::Unsupported { reason } => {
            Some(crate::i18n::translate(reason.locale_key()).into_owned())
        }
        CapabilityState::Degraded { reason }
            if reason == CapabilityDegradeReason::RequiresClipboardAccessPermission =>
        {
            Some(crate::i18n::translate(reason.locale_key()).into_owned())
        }
        CapabilityState::Supported | CapabilityState::Degraded { .. } => {
            if let Some(reason_key) = paste_state.reason_locale_key() {
                Some(crate::i18n::translate(reason_key).into_owned())
            } else if let Some(reason_key) = watch_state.reason_locale_key() {
                Some(crate::i18n::translate(reason_key).into_owned())
            } else {
                (!update_strategy.supports_in_app_update())
                    .then(|| crate::t!("settings.about.readonly_install_hint").into_owned())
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
        .min_h(px(spx(ui_scale, 66.0)))
        .rounded(px(spx(ui_scale, LayoutSpec::SETTINGS_CARD_RADIUS)))
        .bg(palette.bg_subcard)
        .pt(px(spx(ui_scale, 9.0)))
        .pb(px(spx(ui_scale, 10.0)))
        .px(px(spx(ui_scale, 10.0)))
        .flex()
        .flex_col()
        .items_start()
        .gap(px(spx(ui_scale, 4.0)))
        .child(tone_badge(
            badge,
            badge_bg,
            badge_fg,
            8.5,
            bold_weight,
            ui_scale,
        ))
        .child(
            div()
                .w_full()
                .text_size(px(spx(ui_scale, 10.5)))
                .line_height(px(spx(ui_scale, 13.5)))
                .font_weight(bold_weight)
                .text_color(palette.text_primary)
                .truncate()
                .child(headline.to_owned()),
        )
        .child(
            div()
                .w_full()
                .text_size(px(spx(ui_scale, 9.0)))
                .line_height(px(spx(ui_scale, 12.5)))
                .text_color(palette.text_muted)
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
    system: Arc<dyn SystemBackend>,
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
        .px(px(spx(ui_scale, 9.0)))
        .when(latin_font, |el| el.font_family(inter_font_family()))
        .text_size(px(spx(ui_scale, 9.5)))
        .line_height(px(spx(ui_scale, 12.0)))
        .font_weight(if latin_font {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        })
        .text_color(palette.text_secondary)
        .on_click(move |_, _, _| {
            if !was_blind_drag_consumed() {
                let _ = system.open_external_url(url);
            }
        })
        .child(label.to_owned())
        .into_any_element()
}
