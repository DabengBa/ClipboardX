//! OCR & Plugins preferences page covering native OS OCR capability probing, automatic
//! asynchronous screenshot recognition, preferred recognition language strategy
//! (`OcrLanguageStrategy`), RapidOCR ONNX offline plugin lifecycle with streaming SHA-256
//! integrity verification, air-gapped archive import, and cross-platform strategy summary.

use std::rc::Rc;

use cbx_model::{AppConfig, LayoutSpec, OcrLanguageStrategy};
use cbx_ocr::{InstalledOcrPlugin, verify_installed_plugin_integrity};
use cbx_ui_primitives::{ThemePalette, inter_font_family};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, FontWeight, SharedString, div, px};

use crate::platform_bridge::ui_weight_bold;
use crate::runtime::OcrDownloadStatus;

use super::SettingsView;
use super::shared::{
    SegmentedTrackSpec, bento_horizontal_card, bento_subcard, bi, card_action_btn, sec_head, spx,
    status_banner, title_subtitle_stack, tone_badge,
};

impl SettingsView {
    pub(super) fn open_ocr_zip_picker(&mut self, cx: &mut Context<'_, Self>) {
        self.prompt_single_path(
            true,
            false,
            crate::t!("settings.ocr.choose_zip_prompt").into_owned(),
            cx,
            |view, path, cx| {
                let path_str = path.to_string_lossy();
                match view.runtime.install_ocr_plugin(&path_str, None) {
                    Ok(p) => {
                        let msg = crate::t!(
                            "settings.ocr.installed_ok",
                            name = p.manifest.name,
                            version = p.manifest.version
                        )
                        .into_owned();
                        view.ocr_status = Some(msg.clone());
                        view.cached_ocr_plugins = view.runtime.list_ocr_plugins();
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
        let dl_status = self.runtime.ocr_download_status();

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
            .gap(px(spx(s, 6.5)))
            .child(sec_head(
                bi(
                    cfg.locale,
                    "系统原生 OCR（零额外体积 · 真实能力探针）",
                    "System Native OCR (Zero-Footprint Probe)",
                ),
                None,
                s,
                bold,
                palette,
            ))
            .child(native_section)
            .child(sec_head(
                &crate::t!("settings.ocr.plugin_section_title"),
                None,
                s,
                bold,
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
                &crate::t!("settings.ocr.platform_strategy_title"),
                None,
                s,
                bold,
                palette,
            ))
            .child(offline_strategy_card)
            .child(
                status_banner(
                    format!("● {}", crate::t!("settings.ocr.security_banner")),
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
        let native_badge_name = self.runtime.native_ocr_short_name();
        let (pill_bg, pill_fg, pill_text) = if self.runtime.native_ocr_available() {
            (
                palette.accent_green_soft,
                palette.accent_green_ink,
                format!(
                    "● {}",
                    crate::t!("settings.ocr.native_ready_badge", name = native_badge_name)
                ),
            )
        } else {
            (
                palette.accent_amber_soft,
                palette.accent_amber_ink,
                format!("● {}", crate::t!("settings.ocr.native_unavailable_badge")),
            )
        };

        let status_pill = tone_badge(pill_text, pill_bg, pill_fg, 9.2, FontWeight::MEDIUM, s)
            .rounded(px(spx(s, 6.0)))
            .py(px(spx(s, 3.0)))
            .px(px(spx(s, 8.0)))
            .into_any_element();

        let probe_card = bento_horizontal_card(
            bi(cfg.locale, "当前原生引擎状态", "Native Engine Status"),
            None,
            Some(bi(
                cfg.locale,
                "后台异步探测，绝不阻塞主界面帧率",
                "Probed asynchronously off the UI thread",
            )),
            status_pill,
            8.0,
            12.0,
            12.0,
            s,
            bold_weight,
            palette,
        );

        let auto_ocr_card = self.config_switch_card(
            "toggle-auto-ocr",
            &crate::t!("settings.ocr.auto_native_sub"),
            bi(
                cfg.locale,
                "检索框可直接秒搜历史截图文字",
                "Instantly search recognized screenshot text",
            ),
            cfg.auto_ocr_native,
            false,
            s,
            bold_weight,
            palette,
            cx,
            |c| c.auto_ocr_native = !c.auto_ocr_native,
        );

        let lang_spec = SegmentedTrackSpec {
            pill_pad_y: 3.0,
            pill_pad_x: 8.0,
            font_px: 9.2,
            ..SegmentedTrackSpec::settings_compact(s)
        };
        let lang_card = bento_horizontal_card(
            &crate::t!("settings.ocr.lang_strategy_title"),
            None,
            None,
            self.config_enum_segmented(
                "ocr-lang-strategy-seg",
                lang_spec,
                bold_weight,
                palette,
                cfg.ocr_language_strategy,
                OcrLanguageStrategy::ALL
                    .iter()
                    .copied()
                    .map(|st| (crate::t!(st.i18n_key()).into_owned(), st)),
                |c, st| c.ocr_language_strategy = st,
                cx,
            ),
            8.0,
            12.0,
            12.0,
            s,
            bold_weight,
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
        let rt_dl = Rc::clone(&self.runtime);
        let (btn_bg, btn_fg, btn_label, is_busy) = match dl_status {
            OcrDownloadStatus::Idle => (
                palette.accent_blue,
                palette.accent_on_primary,
                crate::t!("settings.ocr.download_load_btn").into_owned(),
                false,
            ),
            OcrDownloadStatus::Downloading {
                stage,
                downloaded_bytes,
                total_bytes,
            } => {
                let label = if stage == "connecting" {
                    crate::t!("settings.ocr.connecting_btn").into_owned()
                } else if stage == "verifying" || stage == "extracting" {
                    crate::t!("settings.ocr.verifying_btn").into_owned()
                } else if let Some(pct) = ocr_download_percent(*downloaded_bytes, *total_bytes) {
                    crate::t!("settings.ocr.downloading_btn", pct = pct).into_owned()
                } else {
                    crate::t!("settings.ocr.connecting_btn").into_owned()
                };
                (palette.bg_selected, palette.accent_blue, label, true)
            }
            OcrDownloadStatus::Error(_) => (
                palette.accent_blue,
                palette.accent_on_primary,
                crate::t!("settings.ocr.retry_download_btn").into_owned(),
                false,
            ),
        };

        let auto_download_supported = self.runtime.supports_automatic_rapidocr_download();
        let rapid_subtitle = if auto_download_supported {
            format!(
                "{} · {}",
                crate::t!("settings.ocr.rapid_meta"),
                crate::t!("settings.ocr.rapid_sub")
            )
        } else {
            crate::t!("settings.ocr.rapid_manual_import_hint").into_owned()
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
                    crate::t!("settings.ocr.rapid_title").into_owned(),
                    Some(rapid_subtitle),
                    10.5,
                    9.0,
                    bold_weight,
                    true,
                    s,
                    palette,
                ))
                .child(if auto_download_supported {
                    card_action_btn(
                        "ocr-download-primary-btn",
                        &btn_label,
                        26.0,
                        11.0,
                        9.5,
                        btn_bg,
                        btn_fg,
                        bold_weight,
                        is_busy,
                        false,
                        s,
                        cx.listener(move |this, _, _, cx| {
                            this.ocr_status = None;
                            rt_dl.download_rapidocr_async();
                            cx.notify();
                        }),
                    )
                } else {
                    tone_badge(
                        crate::t!("settings.ocr.rapid_windows_only_badge").into_owned(),
                        palette.bg_control_secondary,
                        palette.text_muted,
                        9.0,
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
                    .text_size(px(spx(s, 9.2)))
                    .line_height(px(spx(s, 12.5)))
                    .text_color(palette.accent_red)
                    .truncate()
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
        let active = cfg.active_ocr_plugin.as_deref() == Some(plugin_id.as_str());
        let desc = if plugin.manifest.description.is_empty() {
            format!(
                "v{} · {}",
                plugin.manifest.version,
                crate::t!("settings.ocr.rapid_sub")
            )
        } else {
            format!(
                "v{} · {}",
                plugin.manifest.version, plugin.manifest.description
            )
        };

        let status_badge = tone_badge(
            if active {
                crate::t!("settings.ocr.enabled_badge").into_owned()
            } else {
                bi(cfg.locale, "已安装", "Installed").to_owned()
            },
            if active {
                palette.accent_blue_soft
            } else {
                palette.bg_control_secondary
            },
            if active {
                palette.accent_blue
            } else {
                palette.text_muted
            },
            9.0,
            FontWeight::MEDIUM,
            s,
        );

        let rt_switch = Rc::clone(&self.runtime);
        let id_switch = plugin_id.clone();
        let switch_label = if active {
            crate::t!("settings.ocr.use_native").into_owned()
        } else {
            crate::t!("settings.ocr.activate_btn").into_owned()
        };

        let plugin_for_verify = plugin.clone();
        let rt_rem = Rc::clone(&self.runtime);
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
                    10.5,
                    9.0,
                    bold_weight,
                    true,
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
                        rt_switch.update_config(|c| {
                            c.active_ocr_plugin = (!active).then_some(target_id);
                        });
                        cx.notify();
                    }),
                ))
                .child(card_action_btn(
                    SharedString::from(format!("ocr-verify-sha256-{idx}")),
                    &crate::t!("settings.ocr.verify_sha256_btn"),
                    26.0,
                    10.0,
                    9.5,
                    palette.bg_control_secondary,
                    palette.text_secondary,
                    FontWeight::MEDIUM,
                    false,
                    false,
                    s,
                    cx.listener(move |this, _, _, cx| {
                        match verify_installed_plugin_sha256(&plugin_for_verify) {
                            Ok(digest) => {
                                let short = digest.get(..12).unwrap_or(&digest);
                                let msg = format!(
                                    "{} ({short}…)",
                                    crate::t!("settings.ocr.sha256_verified_ok")
                                );
                                this.ocr_status = Some(msg.clone());
                                this.show_feedback_toast(msg, false, cx);
                            }
                            Err(err) => {
                                this.ocr_status = Some(err.clone());
                                this.show_feedback_toast(err, true, cx);
                            }
                        }
                    }),
                ))
                .child(div().flex_1())
                .child(card_action_btn(
                    SharedString::from(format!("ocr-uninstall-plugin-{idx}")),
                    &crate::t!("settings.ocr.uninstall_btn"),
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
                        rt_rem.clear_ocr_download_error();
                        this.ocr_status = rt_rem
                            .uninstall_ocr_plugin(&id_remove)
                            .err()
                            .map(|e| e.to_string());
                        this.cached_ocr_plugins = rt_rem.list_ocr_plugins();
                        cx.notify();
                    }),
                )),
        )
        .into_any_element()
    }

    fn render_offline_import_and_strategy_card(
        &self,
        cfg: &AppConfig,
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
                        crate::t!("settings.ocr.import_card_title").into_owned(),
                        Some(crate::t!("settings.ocr.import_card_sub").into_owned()),
                        10.5,
                        9.0,
                        bold_weight,
                        true,
                        s,
                        palette,
                    ))
                    .child(card_action_btn(
                        "ocr-import-zip-btn",
                        &crate::t!("settings.ocr.import_btn"),
                        25.0,
                        10.0,
                        9.5,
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
                        bi(
                            cfg.locale,
                            "WinRT 原生 / RapidOCR",
                            "WinRT Native / RapidOCR",
                        ),
                        s,
                        palette,
                    ))
                    .child(platform_strategy_tile(
                        "macOS",
                        bi(cfg.locale, "Apple Vision 原生", "Apple Vision Native"),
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
        .py(px(spx(ui_scale, 5.0)))
        .px(px(spx(ui_scale, 8.0)))
        .flex()
        .flex_col()
        .gap(px(spx(ui_scale, 1.0)))
        .child(
            div()
                .font_family(inter_font_family())
                .text_size(px(spx(ui_scale, 8.5)))
                .line_height(px(spx(ui_scale, 11.0)))
                .font_weight(FontWeight::BOLD)
                .text_color(palette.text_placeholder)
                .child(os_name.to_owned()),
        )
        .child(
            div()
                .text_size(px(spx(ui_scale, 9.0)))
                .line_height(px(spx(ui_scale, 12.0)))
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

/// Validates sandbox confinement of an installed OCR plugin executable and verifies its current
/// SHA-256 digest against the installation baseline recorded in `executable.sha256`.
fn verify_installed_plugin_sha256(plugin: &InstalledOcrPlugin) -> Result<String, String> {
    verify_installed_plugin_integrity(plugin).map_err(|err| err.to_string())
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

    #[test]
    fn file_sha256_matches_rfc6234_test_vectors() {
        let dir = std::env::temp_dir().join(format!("cbx_ocr_sha256_vec_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(std::fs::create_dir_all(&dir).is_ok());

        let vectors: &[(&str, &[u8], &str)] = &[
            (
                "empty.bin",
                b"",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                "abc.bin",
                b"abc",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                "multi.bin",
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
                "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
            ),
        ];
        for (name, bytes, expected) in vectors {
            let p = dir.join(name);
            assert!(std::fs::write(&p, bytes).is_ok());
            assert_eq!(
                cbx_ocr::compute_file_sha256_hex(&p).ok().as_deref(),
                Some(*expected)
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
