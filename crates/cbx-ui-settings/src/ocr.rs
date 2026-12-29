//! OCR & Plugins preferences page covering native OS OCR capability probing, automatic
//! asynchronous screenshot recognition, preferred recognition language strategy
//! (`OcrLanguageStrategy`), RapidOCR ONNX offline plugin lifecycle with streaming SHA-256
//! integrity verification, air-gapped archive import, and cross-platform strategy summary.

use std::sync::Arc;

use cbx_domain::InstalledOcrPlugin;
use cbx_domain::{AppConfig, LayoutSpec, OcrLanguageStrategy};
use cbx_ui_primitives::{ThemePalette, inter_font_family};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, FontWeight, SharedString, div, px};

use cbx_ipc::host::OcrDownloadStatus;
use cbx_ui_core::platform_bridge::ui_weight_bold;

use super::SettingsView;
use super::shared::{
    SegmentedTrackSpec, SettingsTitleStyle, SettingsTypography, bento_horizontal_card,
    bento_subcard, card_action_btn, sec_head, spx, status_banner, title_subtitle_stack, tone_badge,
};

impl SettingsView {
    pub(super) fn open_ocr_zip_picker(&mut self, cx: &mut Context<'_, Self>) {
        self.prompt_single_path(
            true,
            false,
            cbx_config::t!("settings.ocr.choose_zip_prompt").into_owned(),
            cx,
            |view, path, cx| {
                view.ports.ocr().begin_ocr_plugin_change();
                let plugins = view.ports.ocr().ocr_plugin_installer();
                view.run_settings_background_job(
                    cx,
                    move || plugins.install_from_local_zip(&path),
                    |view, install_res, cx| {
                        match view.ports.ocr().finish_ocr_plugin_install(install_res) {
                            Ok(p) => {
                                let msg = cbx_config::t!(
                                    "settings.ocr.installed_ok",
                                    name = p.manifest.name,
                                    version = p.manifest.version
                                )
                                .into_owned();
                                view.ocr_status = Some(msg.clone());
                                view.cached_ocr_plugins = view.ports.ocr().list_ocr_plugins();
                                view.show_feedback_toast(msg, false, cx);
                            }
                            Err(err) => {
                                let msg = err.to_string();
                                view.ocr_status = Some(msg.clone());
                                view.show_feedback_toast(msg, true, cx);
                            }
                        }
                        cx.notify();
                    },
                );
            },
        );
    }

    /// Renders the OCR & Plugins settings page.
    pub(super) fn render_ocr_plugins(
        &self,
        cfg: &AppConfig,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = cfg.ui_scale_factor();
        let bold = ui_weight_bold();

        let native_section = self.render_native_ocr_cards(cfg, s, bold, palette, cx);
        let plugins = self.cached_ocr_plugins.clone();
        let dl_status = self.ports.ocr().ocr_download_status();

        let plugin_cards: AnyElement = if plugins.is_empty() {
            self.render_rapid_download_card(&dl_status, s, bold, palette, cx)
        } else {
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(spx(s, 6.0)))
                .children(plugins.into_iter().enumerate().map(|(idx, plugin)| {
                    self.render_installed_plugin_card(idx, plugin, cfg, s, bold, palette, cx)
                }))
                .into_any_element()
        };

        let offline_strategy_card =
            self.render_offline_import_and_strategy_card(cfg, s, bold, palette, cx);

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(spx(s, 7.5)))
            .child(sec_head(
                &cbx_config::t!("settings.ocr.native_section_head"),
                None,
                s,
                palette,
            ))
            .child(native_section)
            .child(sec_head(
                &cbx_config::t!("settings.ocr.plugin_section_title"),
                None,
                s,
                palette,
            ))
            .child(plugin_cards)
            .when_some(self.ocr_status.clone(), |el, msg| {
                el.child(status_banner(
                    msg,
                    palette.bg_selected,
                    palette.accent_blue,
                    s,
                    true,
                ))
            })
            .child(sec_head(
                &cbx_config::t!("settings.ocr.platform_strategy_title"),
                None,
                s,
                palette,
            ))
            .child(offline_strategy_card)
            .child(
                status_banner(
                    format!("● {}", cbx_config::t!("settings.ocr.security_banner")),
                    palette.accent_green_soft,
                    palette.accent_green_ink,
                    s,
                    false,
                )
                .font_weight(FontWeight::MEDIUM),
            )
            .into_any_element()
    }

    fn render_native_ocr_cards(
        &self,
        cfg: &AppConfig,
        ui_scale: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = ui_scale;
        let native_badge_name = self.ports.ocr().native_ocr_short_name();
        let (pill_bg, pill_fg, pill_text) = if self.ports.ocr().native_ocr_available() {
            (
                palette.accent_green_soft,
                palette.accent_green_ink,
                format!(
                    "● {}",
                    cbx_config::t!("settings.ocr.native_ready_badge", name = native_badge_name)
                ),
            )
        } else {
            (
                palette.accent_amber_soft,
                palette.accent_amber_ink,
                format!(
                    "● {}",
                    cbx_config::t!("settings.ocr.native_unavailable_badge")
                ),
            )
        };

        let status_pill = tone_badge(
            pill_text,
            pill_bg,
            pill_fg,
            SettingsTypography::BADGE_PX,
            FontWeight::MEDIUM,
            s,
        )
        .rounded(px(spx(s, 6.0)))
        .py(px(spx(s, 3.0)))
        .px(px(spx(s, 8.5)))
        .into_any_element();

        let probe_card = bento_horizontal_card(
            &cbx_config::t!("settings.ocr.native_status_label"),
            None,
            Some(&cbx_config::t!("settings.ocr.native_status_sub")),
            status_pill,
            SettingsTypography::CARD_PAD_Y,
            12.0,
            12.0,
            s,
            palette,
        );

        let auto_ocr_card = self.config_switch_card(
            "toggle-auto-ocr",
            &cbx_config::t!("settings.ocr.auto_native_sub"),
            &cbx_config::t!("settings.ocr.auto_ocr_short_sub"),
            cfg.portable.auto_ocr_native,
            false,
            s,
            palette,
            cx,
            |c| c.portable.auto_ocr_native = !c.portable.auto_ocr_native,
        );

        let lang_spec = SegmentedTrackSpec {
            pill_pad_y: 3.5,
            pill_pad_x: 8.0,
            ..SegmentedTrackSpec::settings_compact(s)
        };
        let lang_card = bento_horizontal_card(
            &cbx_config::t!("settings.ocr.lang_strategy_title"),
            None,
            None,
            self.config_enum_segmented(
                "ocr-lang-strategy-seg",
                lang_spec,
                bold_weight,
                palette,
                cfg.portable.ocr_language_strategy,
                OcrLanguageStrategy::ALL
                    .iter()
                    .copied()
                    .map(|st| (cbx_config::t!(st.i18n_key()).into_owned(), st)),
                |c, st| c.portable.ocr_language_strategy = st,
                cx,
            ),
            SettingsTypography::CARD_PAD_Y,
            12.0,
            12.0,
            s,
            palette,
        );

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(spx(s, 6.0)))
            .child(probe_card)
            .child(auto_ocr_card)
            .child(lang_card)
            .into_any_element()
    }

    fn render_rapid_download_card(
        &self,
        dl_status: &OcrDownloadStatus,
        ui_scale: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = ui_scale;
        let rt_dl = self.ports.clone();
        let (btn_bg, btn_fg, btn_label, is_busy) = match dl_status {
            OcrDownloadStatus::Idle => (
                palette.accent_blue,
                palette.accent_on_primary,
                cbx_config::t!("settings.ocr.download_load_btn").into_owned(),
                false,
            ),
            OcrDownloadStatus::Downloading {
                stage,
                downloaded_bytes,
                total_bytes,
            } => {
                let label = if stage == "connecting" {
                    cbx_config::t!("settings.ocr.connecting_btn").into_owned()
                } else if stage == "verifying" || stage == "extracting" {
                    cbx_config::t!("settings.ocr.verifying_btn").into_owned()
                } else if let Some(pct) = ocr_download_percent(*downloaded_bytes, *total_bytes) {
                    cbx_config::t!("settings.ocr.downloading_btn", pct = pct).into_owned()
                } else {
                    cbx_config::t!("settings.ocr.connecting_btn").into_owned()
                };
                (palette.bg_selected, palette.accent_blue, label, true)
            }
            OcrDownloadStatus::Error(_) => (
                palette.accent_blue,
                palette.accent_on_primary,
                cbx_config::t!("settings.ocr.retry_download_btn").into_owned(),
                false,
            ),
        };

        let auto_download_supported = self.ports.ocr().supports_automatic_rapidocr_download();
        let rapid_subtitle = if auto_download_supported {
            format!(
                "{} · {}",
                cbx_config::t!("settings.ocr.rapid_meta"),
                cbx_config::t!("settings.ocr.rapid_sub")
            )
        } else {
            cbx_config::t!("settings.ocr.rapid_manual_import_hint").into_owned()
        };

        let mut card = bento_subcard(
            10.0,
            12.0,
            8.0,
            LayoutSpec::SETTINGS_CARD_RADIUS,
            s,
            palette,
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spx(s, 10.0)))
                .child(title_subtitle_stack(
                    cbx_config::t!("settings.ocr.rapid_title").into_owned(),
                    Some(rapid_subtitle),
                    SettingsTitleStyle::Card,
                    false,
                    s,
                    palette,
                ))
                .child(if auto_download_supported {
                    card_action_btn(
                        "ocr-download-primary-btn",
                        &btn_label,
                        27.0,
                        11.5,
                        SettingsTypography::CONTROL_LABEL_PX,
                        btn_bg,
                        btn_fg,
                        bold_weight,
                        is_busy,
                        false,
                        s,
                        cx.listener(move |this, _, _, cx| {
                            this.ocr_status = None;
                            rt_dl.ocr().download_rapidocr_async();
                            cx.notify();
                        }),
                    )
                } else {
                    tone_badge(
                        cbx_config::t!("settings.ocr.rapid_windows_only_badge").into_owned(),
                        palette.bg_control_secondary,
                        palette.text_tertiary,
                        SettingsTypography::BADGE_PX,
                        FontWeight::MEDIUM,
                        s,
                    )
                    .rounded(px(spx(s, 6.0)))
                    .py(px(spx(s, 3.5)))
                    .px(px(spx(s, 9.0)))
                    .into_any_element()
                }),
        );

        if let OcrDownloadStatus::Downloading {
            downloaded_bytes,
            total_bytes,
            ..
        } = dl_status
        {
            let ratio = ocr_download_bar_ratio(*downloaded_bytes, *total_bytes);
            card = card.child(
                div()
                    .w_full()
                    .h(px(spx(s, 5.0)))
                    .rounded(px(999.0))
                    .bg(palette.bg_surface)
                    .overflow_hidden()
                    .child(
                        div()
                            .w(gpui_kit::relative(ratio))
                            .min_w(px(spx(s, 6.0)))
                            .h_full()
                            .rounded(px(999.0))
                            .bg(palette.accent_blue),
                    ),
            );
        } else if let OcrDownloadStatus::Error(err_msg) = dl_status {
            card = card.child(
                div()
                    .text_size(px(spx(s, SettingsTypography::CONTROL_LABEL_PX)))
                    .line_height(px(spx(s, SettingsTypography::CONTROL_LABEL_LH)))
                    .text_color(palette.accent_red)
                    // Keep the actionable cause at the end of long installer errors visible.
                    .w_full()
                    .child(err_msg.clone()),
            );
        }

        card.into_any_element()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "plugin card binds index, installed plugin descriptor, config, scale, weight, palette, and view context"
    )]
    fn render_installed_plugin_card(
        &self,
        idx: usize,
        plugin: InstalledOcrPlugin,
        cfg: &AppConfig,
        ui_scale: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = ui_scale;
        let plugin_id = plugin.manifest.id.clone();
        let active = cfg.local.active_ocr_plugin.as_deref() == Some(plugin_id.as_str());
        let desc = if plugin.manifest.description.is_empty() {
            format!(
                "v{} · {}",
                plugin.manifest.version,
                cbx_config::t!("settings.ocr.rapid_sub")
            )
        } else {
            format!(
                "v{} · {}",
                plugin.manifest.version, plugin.manifest.description
            )
        };

        let status_badge = tone_badge(
            if active {
                cbx_config::t!("settings.ocr.enabled_badge").into_owned()
            } else {
                cbx_config::t!("settings.ocr.installed_badge").into_owned()
            },
            if active {
                palette.accent_blue_soft
            } else {
                palette.bg_control_secondary
            },
            if active {
                palette.accent_blue
            } else {
                palette.text_tertiary
            },
            SettingsTypography::BADGE_PX,
            FontWeight::MEDIUM,
            s,
        );

        let rt_switch = self.ports.clone();
        let id_switch = plugin_id.clone();
        let switch_label = if active {
            cbx_config::t!("settings.ocr.use_native").into_owned()
        } else {
            cbx_config::t!("settings.ocr.activate_btn").into_owned()
        };

        let plugin_for_verify = plugin.clone();
        let verifier = self.ports.ocr().ocr_plugin_installer();
        let rt_rem = self.ports.clone();
        let id_remove = plugin_id;

        bento_subcard(
            10.0,
            12.0,
            8.0,
            LayoutSpec::SETTINGS_CARD_RADIUS,
            s,
            palette,
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spx(s, 8.0)))
                .child(title_subtitle_stack(
                    plugin.manifest.name.clone(),
                    Some(desc),
                    SettingsTitleStyle::Card,
                    false,
                    s,
                    palette,
                ))
                .child(status_badge),
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(spx(s, 6.0)))
                .child(card_action_btn(
                    SharedString::from(format!("ocr-toggle-plugin-{idx}")),
                    &switch_label,
                    26.0,
                    10.0,
                    9.5,
                    if active {
                        palette.bg_control_secondary
                    } else {
                        palette.accent_blue_soft
                    },
                    if active {
                        palette.text_secondary
                    } else {
                        palette.accent_blue
                    },
                    if active {
                        FontWeight::MEDIUM
                    } else {
                        bold_weight
                    },
                    false,
                    false,
                    s,
                    cx.listener(move |_, _, _, cx| {
                        let target_id = id_switch.clone();
                        rt_switch.config().update_config(|c| {
                            c.local.active_ocr_plugin = (!active).then_some(target_id);
                        });
                        cx.notify();
                    }),
                ))
                .child(card_action_btn(
                    SharedString::from(format!("ocr-verify-sha256-{idx}")),
                    &cbx_config::t!("settings.ocr.verify_sha256_btn"),
                    26.0,
                    10.0,
                    9.5,
                    palette.bg_control_secondary,
                    palette.text_secondary,
                    FontWeight::MEDIUM,
                    false,
                    false,
                    s,
                    cx.listener(move |_, _, _, cx| {
                        let path = plugin_for_verify.clone();
                        let verifier = Arc::clone(&verifier);
                        cx.spawn(async move |this, cx| {
                            let result = cx
                                .background_executor()
                                .spawn(async move { verifier.verify_integrity(&path) })
                                .await;
                            let _ = this.update(cx, |this, cx| match result {
                                Ok(digest) => {
                                    let short = digest.get(..12).unwrap_or(&digest);
                                    let msg = format!(
                                        "{} ({short}…)",
                                        cbx_config::t!("settings.ocr.sha256_verified_ok")
                                    );
                                    this.ocr_status = Some(msg.clone());
                                    this.show_feedback_toast(msg, false, cx);
                                }
                                Err(err) => {
                                    this.ocr_status = Some(err.clone());
                                    this.show_feedback_toast(err, true, cx);
                                }
                            });
                        })
                        .detach();
                    }),
                ))
                .child(div().flex_1())
                .child(card_action_btn(
                    SharedString::from(format!("ocr-uninstall-plugin-{idx}")),
                    &cbx_config::t!("settings.ocr.uninstall_btn"),
                    26.0,
                    10.0,
                    9.5,
                    palette.accent_red_soft,
                    palette.accent_red,
                    FontWeight::MEDIUM,
                    false,
                    false,
                    s,
                    cx.listener(move |this, _, _, cx| {
                        rt_rem.ocr().clear_ocr_download_error();
                        this.ocr_status = rt_rem
                            .ocr()
                            .uninstall_ocr_plugin(&id_remove)
                            .err()
                            .map(|e| e.to_string());
                        this.cached_ocr_plugins = rt_rem.ocr().list_ocr_plugins();
                        cx.notify();
                    }),
                )),
        )
        .into_any_element()
    }

    fn render_offline_import_and_strategy_card(
        &self,
        _cfg: &AppConfig,
        ui_scale: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = ui_scale;
        bento_subcard(9.0, 12.0, 7.0, LayoutSpec::SETTINGS_CARD_RADIUS, s, palette)
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(spx(s, 8.0)))
                    .child(title_subtitle_stack(
                        cbx_config::t!("settings.ocr.import_card_title").into_owned(),
                        Some(cbx_config::t!("settings.ocr.import_card_sub").into_owned()),
                        SettingsTitleStyle::Card,
                        false,
                        s,
                        palette,
                    ))
                    .child(card_action_btn(
                        "ocr-import-zip-btn",
                        &cbx_config::t!("settings.ocr.import_btn"),
                        26.0,
                        10.5,
                        SettingsTypography::CONTROL_LABEL_PX,
                        palette.accent_blue_soft,
                        palette.accent_blue,
                        bold_weight,
                        false,
                        false,
                        s,
                        cx.listener(|this, _, _, cx| {
                            this.open_ocr_zip_picker(cx);
                        }),
                    )),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_stretch()
                    .gap(px(spx(s, 6.0)))
                    .child(platform_strategy_tile(
                        "Windows",
                        &cbx_config::t!("settings.ocr.platform_win_engine"),
                        s,
                        palette,
                    ))
                    .child(platform_strategy_tile(
                        "macOS",
                        &cbx_config::t!("settings.ocr.platform_macos_engine"),
                        s,
                        palette,
                    ))
                    .child(platform_strategy_tile(
                        "Linux",
                        "RapidOCR / Tesseract",
                        s,
                        palette,
                    )),
            )
            .into_any_element()
    }
}

fn platform_strategy_tile(
    os_name: &str,
    strategy_text: &str,
    ui_scale: f32,
    palette: &ThemePalette,
) -> AnyElement {
    div()
        .flex_1()
        .min_w_0()
        .rounded(px(spx(ui_scale, 7.0)))
        .bg(palette.bg_surface)
        .py(px(spx(ui_scale, 6.0)))
        .px(px(spx(ui_scale, 8.5)))
        .flex()
        .flex_col()
        .gap(px(spx(ui_scale, 2.5)))
        .child(
            div()
                .font_family(inter_font_family())
                .text_size(px(spx(ui_scale, SettingsTypography::BADGE_PX)))
                .line_height(px(spx(ui_scale, SettingsTypography::BADGE_LH)))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.text_tertiary)
                .child(os_name.to_owned()),
        )
        .child(
            div()
                .text_size(px(spx(ui_scale, SettingsTypography::CONTROL_LABEL_PX)))
                .line_height(px(spx(ui_scale, SettingsTypography::CONTROL_LABEL_LH)))
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text_secondary)
                .truncate()
                .child(strategy_text.to_owned()),
        )
        .into_any_element()
}

fn ocr_download_percent(downloaded_bytes: u64, total_bytes: Option<u64>) -> Option<u32> {
    total_bytes
        .filter(|&v| v > 0)
        .map(|total| ((downloaded_bytes as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as u32)
}

fn ocr_download_bar_ratio(downloaded_bytes: u64, total_bytes: Option<u64>) -> f32 {
    total_bytes
        .filter(|&v| v > 0)
        .map(|total| (downloaded_bytes as f32 / total as f32).clamp(0.06, 1.0))
        .unwrap_or(0.18)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ocr_download_progress_clamps_bounds_and_handles_unknown_total() {
        assert_eq!(ocr_download_percent(50, Some(200)), Some(25));
        assert_eq!(ocr_download_percent(300, Some(200)), Some(100));
        assert_eq!(ocr_download_percent(50, Some(0)), None);
        assert_eq!(ocr_download_percent(50, None), None);

        assert_eq!(ocr_download_bar_ratio(0, Some(100)), 0.06);
        assert_eq!(ocr_download_bar_ratio(50, Some(100)), 0.5);
        assert_eq!(ocr_download_bar_ratio(200, Some(100)), 1.0);
        assert_eq!(ocr_download_bar_ratio(50, None), 0.18);
    }
}
