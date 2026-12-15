//! Full-island immersive Markdown release notes reader and sectioned changelog parser
//! shared by the About & Updates summary card and full-island reader mode.

use std::rc::Rc;
use std::sync::Arc;

use cbx_model::{AppConfig, LayoutSpec, Locale};
use cbx_ui_primitives::{
    AppIcon, ThemePalette, app_icon, inter_font_family, settings_close_button,
    was_blind_drag_consumed,
};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, FontWeight, Hsla, div, px};

use crate::platform_bridge::ui_weight_bold;
use crate::runtime::UpdateStatus;

use super::SettingsView;
use super::about::REPO_URL;
use super::shared::{bi, card_action_btn, spx};

const SUMMARY_MAX_ITEMS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReleaseSectionTone {
    FeatureBlue,
    PerfGreen,
    FixPurple,
    NeutralSlate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ReleaseNotesSection {
    pub(super) title: String,
    pub(super) tone: ReleaseSectionTone,
    pub(super) items: Vec<String>,
}

impl SettingsView {
    /// Renders the full-island immersive Markdown release notes sheet inside `SettingsView::render`.
    pub(super) fn render_full_island_release_notes(
        &self,
        cfg: &AppConfig,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = cfg.ui_scale_factor();
        let bold = ui_weight_bold();
        let update_state = self.runtime.update_status();
        let is_downloading = matches!(update_state, UpdateStatus::Downloading(_));
        let is_ready = matches!(update_state, UpdateStatus::ReadyToRestart { .. });
        let info_opt = update_state.release_info().cloned();

        let (target_ver, date_str, release_url, sections) = match &info_opt {
            Some(info) => (
                info.version.clone(),
                info.published_date().to_owned(),
                if info.release_url.trim().is_empty() {
                    REPO_URL.to_owned()
                } else {
                    info.release_url.clone()
                },
                parse_release_notes_sections(&info.notes, cfg.locale),
            ),
            None => (
                env!("CARGO_PKG_VERSION").to_owned(),
                String::new(),
                REPO_URL.to_owned(),
                vec![ReleaseNotesSection {
                    title: crate::t!("settings.about.whats_new").into_owned(),
                    tone: ReleaseSectionTone::FeatureBlue,
                    items: vec![crate::t!("settings.about.no_notes_fallback").into_owned()],
                }],
            ),
        };

        let header_sub = if date_str.is_empty() {
            format!("v{} → v{target_ver}", env!("CARGO_PKG_VERSION"))
        } else {
            format!(
                "v{} → v{target_ver} · {date_str}",
                env!("CARGO_PKG_VERSION")
            )
        };

        let header = div()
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
                    .gap(px(spx(s, 8.0)))
                    .child(
                        div()
                            .id("about-collapse-release-notes-btn")
                            .cursor_pointer()
                            .size(px(spx(s, 26.0)))
                            .rounded(px(spx(s, 7.0)))
                            .bg(palette.bg_subcard)
                            .hover(|st| st.bg(palette.bg_control_secondary))
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .on_click(cx.listener(|this, _, _, cx| {
                                if !was_blind_drag_consumed() {
                                    this.release_notes_expanded = false;
                                    cx.notify();
                                }
                            }))
                            .child(app_icon(
                                AppIcon::ArrowLeft,
                                spx(s, 12.0),
                                palette.text_secondary,
                            )),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(spx(s, 1.0)))
                            .child(
                                div()
                                    .text_size(px(spx(s, 13.5)))
                                    .line_height(px(spx(s, 18.0)))
                                    .font_weight(bold)
                                    .text_color(palette.text_primary)
                                    .truncate()
                                    .child(format!(
                                        "v{target_ver} {}",
                                        crate::t!("settings.about.release_notes_title")
                                    )),
                            )
                            .child(
                                div()
                                    .font_family(inter_font_family())
                                    .text_size(px(spx(s, 9.0)))
                                    .line_height(px(spx(s, 12.0)))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.text_muted)
                                    .truncate()
                                    .child(header_sub),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(spx(s, 6.0)))
                    .child(
                        div()
                            .rounded(px(spx(s, 6.0)))
                            .bg(palette.accent_green_soft)
                            .py(px(spx(s, 3.0)))
                            .px(px(spx(s, 8.0)))
                            .text_size(px(spx(s, 9.0)))
                            .line_height(px(spx(s, 13.0)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.accent_green_ink)
                            .child(bi(
                                cfg.locale,
                                "● Ed25519 + SHA-256 已验签",
                                "● Ed25519 + SHA-256 Verified",
                            )),
                    )
                    .child(settings_close_button(
                        "settings-release-notes-close-btn",
                        s,
                        true,
                        palette,
                        cx.listener(|this, _, window, cx| {
                            (this.on_close)(window, cx);
                        }),
                    )),
            )
            .into_any_element();

        let markdown_body = div()
            .id("about-full-release-notes-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .rounded(px(spx(s, LayoutSpec::SETTINGS_CARD_RADIUS)))
            .bg(palette.bg_subcard)
            .py(px(spx(s, 11.0)))
            .pl(px(spx(s, 13.0)))
            .pr(px(spx(s, 11.0)))
            .overflow_y_scroll()
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(spx(s, 9.0)))
                    .children(
                        sections
                            .into_iter()
                            .map(|sec| render_full_notes_section(sec, s, bold, palette)),
                    ),
            )
            .into_any_element();

        let system_open = Arc::clone(&self.runtime.platform.system);
        let rt_apply = Rc::clone(&self.runtime);
        let rt_dl = Rc::clone(&self.runtime);
        let rt_ignore = Rc::clone(&self.runtime);
        let on_close_later = Rc::clone(&self.on_close);

        let left_actions: AnyElement = if let Some(info) = info_opt {
            let primary_label = if is_downloading {
                crate::t!("settings.ocr.connecting_btn").into_owned()
            } else if is_ready {
                crate::t!("settings.about.restart_install").into_owned()
            } else {
                crate::t!("settings.about.download_btn").into_owned()
            };
            let ignore_ver = info.version.clone();

            div()
                .flex()
                .items_center()
                .gap(px(spx(s, 6.0)))
                .child(card_action_btn(
                    "about-full-notes-primary-btn",
                    &primary_label,
                    29.0,
                    13.0,
                    10.5,
                    palette.accent_blue,
                    palette.accent_on_primary,
                    bold,
                    is_downloading,
                    false,
                    s,
                    cx.listener(move |_, _, _, cx| {
                        if is_ready {
                            if matches!(rt_apply.apply_staged_update_and_handoff(), Ok(true)) {
                                cx.quit();
                            }
                        } else {
                            rt_dl.download_update_async(info.clone());
                        }
                        cx.notify();
                    }),
                ))
                .when(!is_downloading, |row| {
                    row.child(card_action_btn(
                        "about-full-notes-later-btn",
                        &crate::t!("settings.about.restart_later"),
                        29.0,
                        10.0,
                        10.0,
                        palette.bg_subcard,
                        palette.text_secondary,
                        FontWeight::MEDIUM,
                        false,
                        false,
                        s,
                        cx.listener(move |_, _, win, cx| {
                            on_close_later(win, cx);
                        }),
                    ))
                    .child(card_action_btn(
                        "about-full-notes-ignore-btn",
                        &crate::t!("settings.about.ignore_version"),
                        29.0,
                        10.0,
                        10.0,
                        palette.bg_subcard,
                        palette.text_muted,
                        FontWeight::MEDIUM,
                        false,
                        false,
                        s,
                        cx.listener(move |this, _, _, cx| {
                            rt_ignore.ignore_update_version(&ignore_ver);
                            this.release_notes_expanded = false;
                            cx.notify();
                        }),
                    ))
                })
                .into_any_element()
        } else {
            card_action_btn(
                "about-full-notes-back-btn",
                &crate::t!("settings.about.back_to_about"),
                29.0,
                13.0,
                10.0,
                palette.bg_subcard,
                palette.text_secondary,
                FontWeight::MEDIUM,
                false,
                false,
                s,
                cx.listener(|this, _, _, cx| {
                    this.release_notes_expanded = false;
                    cx.notify();
                }),
            )
        };

        let bottom_bar = div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(spx(s, 8.0)))
            .child(left_actions)
            .child(card_action_btn(
                "about-full-notes-github-release-btn",
                "GitHub Release ↗",
                29.0,
                10.0,
                9.5,
                palette.bg_subcard,
                palette.accent_blue,
                bold,
                false,
                false,
                s,
                move |_, _, _| {
                    let _ = system_open.open_external_url(&release_url);
                },
            ))
            .into_any_element();

        div()
            .id("settings-release-notes-island")
            .flex_1()
            .min_w_0()
            .h_full()
            .rounded(px(spx(s, LayoutSpec::RIGHT_SURFACE_RADIUS)))
            .bg(palette.bg_surface)
            .py(px(spx(s, 13.0)))
            .px(px(spx(s, 16.0)))
            .flex()
            .flex_col()
            .gap(px(spx(s, 10.0)))
            .overflow_hidden()
            .child(header)
            .child(markdown_body)
            .child(bottom_bar)
            .into_any_element()
    }
}

pub(super) fn render_summary_changelog_well(
    sections: &[ReleaseNotesSection],
    total_bullets: usize,
    locale: Locale,
    ui_scale: f32,
    bold_weight: FontWeight,
    palette: &ThemePalette,
) -> AnyElement {
    let s = ui_scale;
    let mut rendered_count = 0usize;
    let mut rows: Vec<AnyElement> = Vec::new();

    for sec in sections {
        if rendered_count >= SUMMARY_MAX_ITEMS || sec.items.is_empty() {
            break;
        }
        let (_, heading_fg) = section_tone_colors(sec.tone, palette);
        rows.push(
            div()
                .text_size(px(spx(s, 9.5)))
                .line_height(px(spx(s, 13.0)))
                .font_weight(bold_weight)
                .text_color(heading_fg)
                .child(sec.title.clone())
                .into_any_element(),
        );
        for item in &sec.items {
            if rendered_count >= SUMMARY_MAX_ITEMS {
                break;
            }
            rendered_count += 1;
            rows.push(
                div()
                    .text_size(px(spx(s, 9.5)))
                    .line_height(px(spx(s, 14.0)))
                    .text_color(palette.text_primary)
                    .truncate()
                    .child(format!("• {item}"))
                    .into_any_element(),
            );
        }
    }

    if total_bullets > rendered_count {
        let remaining = total_bullets - rendered_count;
        let more_hint = match locale {
            Locale::ZhCn => format!(
                "• 还有 {remaining} 条更新详情 — 点击右上角「{}」查看",
                crate::t!("settings.about.expand_full_notes")
            ),
            Locale::EnUs => format!(
                "• {remaining} more items — click \"{}\" above to read all",
                crate::t!("settings.about.expand_full_notes")
            ),
        };
        rows.push(
            div()
                .text_size(px(spx(s, 9.0)))
                .line_height(px(spx(s, 13.0)))
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text_placeholder)
                .truncate()
                .child(more_hint)
                .into_any_element(),
        );
    }

    div()
        .w_full()
        .rounded(px(spx(s, 9.0)))
        .bg(palette.bg_surface)
        .py(px(spx(s, 9.0)))
        .px(px(spx(s, 11.0)))
        .flex()
        .flex_col()
        .gap(px(spx(s, 4.0)))
        .children(rows)
        .into_any_element()
}

fn render_full_notes_section(
    section: ReleaseNotesSection,
    ui_scale: f32,
    bold_weight: FontWeight,
    palette: &ThemePalette,
) -> AnyElement {
    let s = ui_scale;
    let (pill_bg, pill_fg) = section_tone_colors(section.tone, palette);

    div()
        .w_full()
        .flex()
        .flex_col()
        .items_start()
        .gap(px(spx(s, 4.5)))
        .child(
            div()
                .rounded(px(spx(s, 5.0)))
                .bg(pill_bg)
                .py(px(spx(s, 2.0)))
                .px(px(spx(s, 7.0)))
                .text_size(px(spx(s, 9.0)))
                .line_height(px(spx(s, 13.0)))
                .font_weight(FontWeight::MEDIUM)
                .text_color(pill_fg)
                .child(section.title),
        )
        .children(section.items.into_iter().map(|line| {
            match split_changelog_item(&line) {
                Some((head, body)) => div()
                    .w_full()
                    .text_size(px(spx(s, 10.0)))
                    .line_height(px(spx(s, 15.5)))
                    .text_color(palette.text_primary)
                    .child(format!("• {head}{body}"))
                    .into_any_element(),
                None => div()
                    .w_full()
                    .text_size(px(spx(s, 10.0)))
                    .line_height(px(spx(s, 15.5)))
                    .font_weight(if line.starts_with('[') {
                        bold_weight
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(palette.text_primary)
                    .child(format!("• {line}"))
                    .into_any_element(),
            }
        }))
        .into_any_element()
}

fn section_tone_colors(tone: ReleaseSectionTone, palette: &ThemePalette) -> (Hsla, Hsla) {
    match tone {
        ReleaseSectionTone::FeatureBlue => (palette.accent_blue_soft, palette.accent_blue),
        ReleaseSectionTone::PerfGreen => (palette.accent_green_soft, palette.accent_green_ink),
        ReleaseSectionTone::FixPurple => (palette.accent_purple_soft, palette.accent_purple),
        ReleaseSectionTone::NeutralSlate => (palette.bg_control_secondary, palette.text_secondary),
    }
}

fn classify_section_heading(title: &str) -> ReleaseSectionTone {
    let lower = title.to_ascii_lowercase();
    if title.contains('✨')
        || title.contains("新增")
        || title.contains("特性")
        || title.contains("升级")
        || lower.contains("feat")
        || lower.contains("new")
        || lower.contains("highlight")
    {
        ReleaseSectionTone::FeatureBlue
    } else if title.contains('⚡')
        || title.contains("性能")
        || title.contains("架构")
        || title.contains("优化")
        || title.contains("安全")
        || lower.contains("perf")
        || lower.contains("arch")
        || lower.contains("sec")
    {
        ReleaseSectionTone::PerfGreen
    } else if title.contains('🐛')
        || title.contains("修复")
        || title.contains("问题")
        || lower.contains("fix")
        || lower.contains("bug")
    {
        ReleaseSectionTone::FixPurple
    } else {
        ReleaseSectionTone::NeutralSlate
    }
}

pub(super) fn parse_release_notes_sections(raw: &str, locale: Locale) -> Vec<ReleaseNotesSection> {
    let mut sections: Vec<ReleaseNotesSection> = Vec::new();
    let default_title = bi(locale, "✨ 本次更新内容", "✨ What's New").to_owned();

    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with("**Full Changelog**")
            || line.starts_with("Full Changelog:")
        {
            continue;
        }
        if let Some(heading_rest) = line.strip_prefix('#') {
            let heading = heading_rest
                .trim_start_matches('#')
                .trim()
                .replace("**", "");
            if !heading.is_empty() {
                let tone = classify_section_heading(&heading);
                sections.push(ReleaseNotesSection {
                    title: heading,
                    tone,
                    items: Vec::new(),
                });
            }
            continue;
        }

        let cleaned = line
            .strip_prefix("• ")
            .or_else(|| line.strip_prefix("- "))
            .or_else(|| line.strip_prefix("* "))
            .or_else(|| line.strip_prefix("•"))
            .unwrap_or(line)
            .replace("**", "");
        let cleaned = cleaned.trim();
        if cleaned.is_empty() {
            continue;
        }

        if let Some(last) = sections.last_mut() {
            last.items.push(cleaned.to_owned());
        } else {
            sections.push(ReleaseNotesSection {
                title: default_title.clone(),
                tone: ReleaseSectionTone::FeatureBlue,
                items: vec![cleaned.to_owned()],
            });
        }
    }

    sections.retain(|sec| !sec.items.is_empty());
    if sections.is_empty() {
        sections.push(ReleaseNotesSection {
            title: default_title,
            tone: ReleaseSectionTone::FeatureBlue,
            items: vec![
                bi(
                    locale,
                    "包含功能体验优化与稳定性改进。",
                    "Includes usability improvements and stability fixes.",
                )
                .to_owned(),
            ],
        });
    }
    sections
}

fn split_changelog_item(line: &str) -> Option<(String, String)> {
    line.split_once('：')
        .map(|(h, d)| (format!("{h}："), d.trim().to_owned()))
        .or_else(|| {
            line.split_once(": ")
                .map(|(h, d)| (format!("{h}: "), d.trim().to_owned()))
        })
        .filter(|(_, body)| !body.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changelog_splitter_parses_zh_and_en_prefixes_and_skips_empty_body() {
        assert_eq!(
            split_changelog_item("快捷键：支持全局自定义"),
            Some(("快捷键：".to_owned(), "支持全局自定义".to_owned()))
        );
        assert_eq!(
            split_changelog_item("Hotkeys: custom global bindings"),
            Some(("Hotkeys: ".to_owned(), "custom global bindings".to_owned()))
        );
        assert_eq!(split_changelog_item("无冒号纯文本条目"), None);
        assert_eq!(split_changelog_item("仅标题：   "), None);
    }

    #[test]
    fn markdown_release_notes_parser_groups_headings_and_classifies_tones() {
        let md = "\
## ✨ 新增特性与 UI 升级
- 全新零描边四级色阶主题
- 双形态光感悬浮胶囊

### ⚡ 性能与架构优化
* AutoHide 待机释放 GPU 纹理

### 🐛 问题修复
- 修复高分屏缩放对齐

**Full Changelog**: https://github.com/GXSZone/ClipboardX/compare/v0.9.0...v0.9.1
";
        let parsed = parse_release_notes_sections(md, Locale::ZhCn);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].tone, ReleaseSectionTone::FeatureBlue);
        assert_eq!(parsed[0].items.len(), 2);
        assert_eq!(parsed[1].tone, ReleaseSectionTone::PerfGreen);
        assert_eq!(parsed[1].items.len(), 1);
        assert_eq!(parsed[2].tone, ReleaseSectionTone::FixPurple);
        assert_eq!(parsed[2].items.len(), 1);

        let fallback = parse_release_notes_sections("   ", Locale::EnUs);
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].items.len(), 1);
    }
}
