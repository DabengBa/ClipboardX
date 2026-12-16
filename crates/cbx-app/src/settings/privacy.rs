//! Privacy & Filter preferences page covering screen-capture protection, secret
//! and private-window filtering (enabled out of the box), sensitive credential masking,
//! OTP auto-expiration, bounded ignore-regex chips, and application blacklist management.

use std::rc::Rc;

use cbx_model::{AppConfig, LayoutSpec};
use cbx_ui_primitives::{ThemePalette, was_blind_drag_consumed};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, FontWeight, SharedString, Window, div, px};

use crate::focus_driver::focus_text_input;
use crate::platform_bridge::ui_weight_bold;
use crate::runtime::UiEvent;

use super::SettingsView;
use super::shared::{
    SegmentedTrackSpec, bento_horizontal_card, bento_subcard, bento_switch_card, bi,
    card_action_btn, colored_removable_chip, recessed_input_slot, sec_head, sec_pill_btn, spx,
    two_col_row,
};

const MAX_IGNORE_REGEX_PATTERN_BYTES: usize = 512;

const OTP_EXPIRE_OPTIONS: &[(u32, &str)] = &[
    (0, "settings.vault_privacy.otp_expire_off"),
    (60, "settings.vault_privacy.otp_expire_60s"),
    (180, "settings.vault_privacy.otp_expire_180s"),
    (300, "settings.vault_privacy.otp_expire_300s"),
];

/// Validation error returned when adding a custom ignore regular-expression rule.
#[derive(Debug, Clone, PartialEq, Eq)]
enum IgnoreRegexValidationError {
    Empty,
    TooLong,
    Duplicate,
    InvalidSyntax(String),
}

impl SettingsView {
    pub(super) fn submit_ignore_regex_rule(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let raw = self.ignore_regex_input.read(cx).value().to_string();
        let mut candidate_list = self.runtime.snapshot_config().ignore_regex_rules.clone();
        match validate_and_push_ignore_regex(&mut candidate_list, &raw) {
            Ok(added) => {
                self.runtime.update_config(|cfg| {
                    let _ = validate_and_push_ignore_regex(&mut cfg.ignore_regex_rules, &added);
                });
                self.ignore_regex_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.ignore_regex_error = None;
                self.ignore_regex_adding = false;
            }
            Err(err) => {
                self.ignore_regex_error = Some(format_ignore_regex_error(&err));
            }
        }
        cx.notify();
    }

    pub(super) fn submit_ignored_window_title_rule(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let raw = self.ignore_title_input.read(cx).value().to_string();
        let trimmed = raw.trim().to_owned();
        if !trimmed.is_empty() {
            self.runtime.update_config(|cfg| {
                push_unique_ignored_window_title(&mut cfg.ignored_window_titles, trimmed);
            });
            self.ignore_title_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.ignore_title_adding = false;
            cx.notify();
        }
    }

    pub(super) fn open_blacklist_app_picker(&mut self, cx: &mut Context<'_, Self>) {
        self.prompt_single_path(
            true,
            false,
            crate::t!("settings.vault_privacy.blacklist_browse_prompt").into_owned(),
            cx,
            |view, path, cx| {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    let name = stem.trim().to_owned();
                    if !name.is_empty() {
                        view.runtime.update_config(|cfg| {
                            push_unique_blacklist_app(&mut cfg.app_blacklist, name);
                        });
                        view.blacklist_adding = false;
                        cx.notify();
                    }
                }
            },
        );
    }

    /// Renders the Privacy & Filter settings page.
    pub(super) fn render_privacy_filter(
        &self,
        cfg: &AppConfig,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = cfg.ui_scale_factor();
        let bold = ui_weight_bold();

        let capture_state = self.cached_capabilities.capture_protection_state();
        let supports_capture = capture_state.is_supported();
        let capture_sub = capture_state
            .reason_locale_key()
            .map(|k| crate::i18n::translate(k).into_owned())
            .unwrap_or_else(|| {
                bi(
                    cfg.locale,
                    "共享桌面时自动隐身",
                    "Hide panel during screen share",
                )
                .to_owned()
            });

        let rt_capture = Rc::clone(&self.runtime);
        let sw_row_1 = two_col_row(
            bento_switch_card(
                "toggle-hide-screen-capture",
                bi(
                    cfg.locale,
                    "防录屏 / 共享屏幕保护",
                    "Screen Capture Protection",
                ),
                &capture_sub,
                supports_capture && cfg.hide_from_screen_capture,
                !supports_capture,
                s,
                bold,
                palette,
                cx.listener(move |_, _, _, cx| {
                    if !supports_capture {
                        return;
                    }
                    let updated = rt_capture.update_config(|c| {
                        c.hide_from_screen_capture = !c.hide_from_screen_capture;
                    });
                    let _ = rt_capture
                        .platform
                        .window_frame
                        .set_main_window_capture_protection(updated.hide_from_screen_capture);
                    cx.notify();
                }),
            ),
            self.config_switch_card(
                "toggle-filter-sensitive-secrets",
                bi(cfg.locale, "跳过高危密钥与私钥", "Skip High-Risk Secrets"),
                bi(
                    cfg.locale,
                    "拦截 PEM / AWS / GitHub",
                    "Drop PEM, AWS, and GitHub keys",
                ),
                cfg.filter_sensitive_secrets,
                false,
                s,
                bold,
                palette,
                cx,
                |c| c.filter_sensitive_secrets = !c.filter_sensitive_secrets,
            ),
            8.0,
            s,
        );

        let sw_row_2 = two_col_row(
            self.config_switch_card(
                "toggle-ignore-confidential",
                bi(cfg.locale, "忽略密码管理器协议", "Honor Confidential Flag"),
                bi(
                    cfg.locale,
                    "ConcealedType 原生跳过",
                    "Skip OS concealed clipboard marks",
                ),
                cfg.ignore_confidential_clipboard,
                false,
                s,
                bold,
                palette,
                cx,
                |c| c.ignore_confidential_clipboard = !c.ignore_confidential_clipboard,
            ),
            self.config_switch_card(
                "toggle-ignore-private-browsing",
                bi(cfg.locale, "忽略浏览器无痕窗口", "Ignore Private Browsing"),
                bi(
                    cfg.locale,
                    "跳过 InPrivate 隐私窗",
                    "Skip Incognito & InPrivate copies",
                ),
                cfg.ignore_private_browsing,
                false,
                s,
                bold,
                palette,
                cx,
                |c| c.ignore_private_browsing = !c.ignore_private_browsing,
            ),
            8.0,
            s,
        );

        let rt_mask = Rc::clone(&self.runtime);
        let sw_row_3 = two_col_row(
            bento_switch_card(
                "toggle-mask-sensitive-preview",
                bi(cfg.locale, "敏感凭据列表脱敏", "Mask Sensitive Previews"),
                &crate::t!("settings.vault_privacy.mask_sensitive_sub"),
                cfg.mask_sensitive_preview,
                false,
                s,
                bold,
                palette,
                cx.listener(move |_, _, _, cx| {
                    rt_mask.update_config(|c| {
                        c.mask_sensitive_preview = !c.mask_sensitive_preview;
                    });
                    rt_mask.notify_ui(UiEvent::HistoryUpdated);
                    cx.notify();
                }),
            ),
            self.config_switch_card(
                "toggle-capture-file-manager-files",
                &crate::t!("settings.vault_privacy.capture_file_manager_files"),
                &crate::t!("settings.vault_privacy.capture_file_manager_files_sub"),
                cfg.capture_file_manager_files,
                false,
                s,
                bold,
                palette,
                cx,
                |c| c.capture_file_manager_files = !c.capture_file_manager_files,
            ),
            8.0,
            s,
        );

        let otp_spec = SegmentedTrackSpec {
            pill_pad_y: 3.0,
            pill_pad_x: 7.0,
            ..SegmentedTrackSpec::settings_compact(s)
        };
        let otp_card = bento_horizontal_card(
            &crate::t!("settings.vault_privacy.otp_expire_title"),
            None,
            Some(&crate::t!("settings.vault_privacy.otp_expire_sub")),
            self.config_enum_segmented(
                "otp-expire-seg",
                otp_spec,
                bold,
                palette,
                cfg.auto_expire_otp_seconds,
                OTP_EXPIRE_OPTIONS
                    .iter()
                    .copied()
                    .map(|(secs, key)| (crate::t!(key).into_owned(), secs)),
                |c, secs| c.auto_expire_otp_seconds = secs,
                cx,
            ),
            8.0,
            12.0,
            11.0,
            s,
            bold,
            palette,
        );

        let add_regex_pill = sec_pill_btn(
            "regex-toggle-add-btn",
            &crate::t!("settings.vault_privacy.ignore_regex_add"),
            palette.bg_selected,
            palette.accent_blue,
            Some(bold),
            s,
            cx.listener(|this, _, window, cx| {
                let pending = this.ignore_regex_input.read(cx).value().trim().to_owned();
                if !pending.is_empty() {
                    this.submit_ignore_regex_rule(window, cx);
                } else {
                    this.ignore_regex_adding = true;
                    this.ignore_regex_error = None;
                    focus_text_input(&this.ignore_regex_input, None, window, cx);
                    cx.notify();
                }
            }),
        );

        let regex_card =
            bento_subcard(9.0, 11.0, 7.0, LayoutSpec::SETTINGS_CARD_RADIUS, s, palette)
                .child(recessed_input_slot(
                    "regex-input-shield",
                    &self.ignore_regex_input,
                    23.0,
                    9.2,
                    true,
                    None,
                    s,
                    palette,
                ))
                .when_some(self.ignore_regex_error.clone(), |el, err| {
                    el.child(
                        div()
                            .text_size(px(spx(s, 9.0)))
                            .line_height(px(spx(s, 12.0)))
                            .text_color(palette.accent_red)
                            .child(err),
                    )
                })
                .when(!cfg.ignore_regex_rules.is_empty(), |el| {
                    el.child(
                        div()
                            .w_full()
                            .flex()
                            .flex_wrap()
                            .gap(px(spx(s, 6.0)))
                            .children(cfg.ignore_regex_rules.iter().enumerate().map(
                                |(idx, pat)| {
                                    let pat_cmp = pat.clone();
                                    let rt_rm = Rc::clone(&self.runtime);
                                    colored_removable_chip(
                                        SharedString::from(format!("regex-chip-{idx}")),
                                        format!("{pat}  ×"),
                                        palette.accent_purple_soft,
                                        palette.accent_purple,
                                        true,
                                        8.8,
                                        s,
                                        cx.listener(move |_, _, _, cx| {
                                            rt_rm.update_config(|c| {
                                                c.ignore_regex_rules
                                                    .retain(|item| item != &pat_cmp);
                                            });
                                            cx.notify();
                                        }),
                                    )
                                },
                            )),
                    )
                })
                .into_any_element();

        let add_title_pill = sec_pill_btn(
            "title-toggle-add-btn",
            &crate::t!("settings.vault_privacy.ignore_titles_add"),
            palette.bg_selected,
            palette.accent_blue,
            Some(bold),
            s,
            cx.listener(|this, _, window, cx| {
                let pending = this.ignore_title_input.read(cx).value().trim().to_owned();
                if !pending.is_empty() {
                    this.submit_ignored_window_title_rule(window, cx);
                } else {
                    this.ignore_title_adding = true;
                    focus_text_input(&this.ignore_title_input, None, window, cx);
                    cx.notify();
                }
            }),
        );

        let title_card =
            bento_subcard(9.0, 11.0, 7.0, LayoutSpec::SETTINGS_CARD_RADIUS, s, palette)
                .child(recessed_input_slot(
                    "title-input-shield",
                    &self.ignore_title_input,
                    23.0,
                    9.2,
                    false,
                    None,
                    s,
                    palette,
                ))
                .when(!cfg.ignored_window_titles.is_empty(), |el| {
                    el.child(
                        div()
                            .w_full()
                            .flex()
                            .flex_wrap()
                            .gap(px(spx(s, 6.0)))
                            .children(cfg.ignored_window_titles.iter().enumerate().map(
                                |(idx, kw)| {
                                    let kw_cmp = kw.clone();
                                    let rt_rm = Rc::clone(&self.runtime);
                                    colored_removable_chip(
                                        SharedString::from(format!("title-chip-{idx}")),
                                        format!("{kw}  ×"),
                                        palette.accent_amber_soft,
                                        palette.accent_amber_ink,
                                        false,
                                        8.8,
                                        s,
                                        cx.listener(move |_, _, _, cx| {
                                            rt_rm.update_config(|c| {
                                                c.ignored_window_titles
                                                    .retain(|item| item != &kw_cmp);
                                            });
                                            cx.notify();
                                        }),
                                    )
                                },
                            )),
                    )
                })
                .into_any_element();

        let rt_preset = Rc::clone(&self.runtime);
        let blacklist_actions = div()
            .flex()
            .items_center()
            .gap(px(spx(s, 6.0)))
            .child(sec_pill_btn(
                "bl-fill-presets-btn",
                &crate::t!("settings.vault_privacy.blacklist_fill_presets"),
                palette.bg_selected,
                palette.accent_blue,
                Some(bold),
                s,
                cx.listener(move |_, _, _, cx| {
                    rt_preset.update_config(|c| {
                        for app in AppConfig::preset_password_manager_blacklist() {
                            push_unique_blacklist_app(&mut c.app_blacklist, app);
                        }
                    });
                    cx.notify();
                }),
            ))
            .child(sec_pill_btn(
                "bl-browse-app-btn",
                &crate::t!("settings.vault_privacy.blacklist_browse_app"),
                palette.bg_control_secondary,
                palette.text_secondary,
                None,
                s,
                cx.listener(|this, _, _, cx| {
                    this.open_blacklist_app_picker(cx);
                }),
            ))
            .into_any_element();

        let available_apps = filter_available_apps(&self.running_apps, &cfg.app_blacklist);
        let blacklist_card =
            bento_subcard(9.0, 11.0, 7.0, LayoutSpec::SETTINGS_CARD_RADIUS, s, palette)
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(spx(s, 6.0)))
                        .children(cfg.app_blacklist.iter().enumerate().map(|(idx, app)| {
                            let app_cmp = app.clone();
                            let rt_rm = Rc::clone(&self.runtime);
                            colored_removable_chip(
                                SharedString::from(format!("bl-chip-{idx}")),
                                format!("{app} ×"),
                                palette.bg_selected,
                                palette.accent_blue,
                                false,
                                9.0,
                                s,
                                cx.listener(move |_, _, _, cx| {
                                    rt_rm.update_config(|c| {
                                        c.app_blacklist.retain(|item| item != &app_cmp);
                                    });
                                    cx.notify();
                                }),
                            )
                        }))
                        .child(sec_pill_btn(
                            "bl-toggle-add-btn",
                            &crate::t!("settings.vault_privacy.add_btn"),
                            palette.bg_selected,
                            palette.accent_blue,
                            Some(bold),
                            s,
                            cx.listener(|this, _, window, cx| {
                                this.blacklist_adding = !this.blacklist_adding;
                                if this.blacklist_adding {
                                    this.running_apps = this
                                        .runtime
                                        .platform
                                        .window_focus
                                        .list_running_desktop_apps();
                                    focus_text_input(&this.blacklist_input, None, window, cx);
                                }
                                cx.notify();
                            }),
                        )),
                )
                .when(self.blacklist_adding, |el| {
                    let rt_submit = Rc::clone(&self.runtime);
                    el.child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap(px(spx(s, 6.0)))
                            .child(div().flex_1().min_w_0().child(recessed_input_slot(
                                "bl-input-shield",
                                &self.blacklist_input,
                                24.0,
                                9.2,
                                false,
                                None,
                                s,
                                palette,
                            )))
                            .child(card_action_btn(
                                "bl-input-submit-btn",
                                &crate::t!("preview.alias_save"),
                                24.0,
                                9.0,
                                9.0,
                                palette.accent_blue,
                                palette.accent_on_primary,
                                FontWeight::MEDIUM,
                                false,
                                false,
                                s,
                                cx.listener(move |this, _, win, cx| {
                                    let raw =
                                        this.blacklist_input.read(cx).value().trim().to_owned();
                                    if !raw.is_empty() {
                                        rt_submit.update_config(|c| {
                                            push_unique_blacklist_app(&mut c.app_blacklist, raw);
                                        });
                                        this.blacklist_input
                                            .update(cx, |st, cx| st.set_value("", win, cx));
                                        this.blacklist_adding = false;
                                        cx.notify();
                                    }
                                }),
                            )),
                    )
                    .when(!available_apps.is_empty(), |card| {
                        card.child(
                            div()
                                .w_full()
                                .flex()
                                .flex_wrap()
                                .gap(px(spx(s, 5.0)))
                                .children(available_apps.into_iter().take(12).enumerate().map(
                                    |(idx, app)| {
                                        let rt_add = Rc::clone(&self.runtime);
                                        let chip_label = format!("+ {app}");
                                        div()
                                            .id(SharedString::from(format!("bl-pick-{idx}")))
                                            .cursor_pointer()
                                            .rounded(px(spx(s, 5.0)))
                                            .bg(palette.bg_surface)
                                            .hover(|st| st.bg(palette.bg_selected))
                                            .py(px(spx(s, 3.0)))
                                            .px(px(spx(s, 7.0)))
                                            .text_size(px(spx(s, 9.0)))
                                            .line_height(px(spx(s, 12.0)))
                                            .text_color(palette.text_secondary)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if was_blind_drag_consumed() {
                                                    return;
                                                }
                                                let name = app.clone();
                                                rt_add.update_config(|c| {
                                                    push_unique_blacklist_app(
                                                        &mut c.app_blacklist,
                                                        name,
                                                    );
                                                });
                                                this.blacklist_adding = false;
                                                cx.notify();
                                            }))
                                            .child(chip_label)
                                    },
                                )),
                        )
                    })
                })
                .into_any_element();

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(spx(s, 8.0)))
            .child(sec_head(
                bi(
                    cfg.locale,
                    "隐私防误采与安全防护",
                    "Privacy Capture & Secret Filtering",
                ),
                None,
                s,
                bold,
                palette,
            ))
            .child(sw_row_1)
            .child(sw_row_2)
            .child(sw_row_3)
            .child(otp_card)
            .child(sec_head(
                &crate::t!("settings.vault_privacy.ignore_regex_title"),
                Some(add_regex_pill),
                s,
                bold,
                palette,
            ))
            .child(regex_card)
            .child(sec_head(
                &crate::t!("settings.vault_privacy.ignore_titles_title"),
                Some(add_title_pill),
                s,
                bold,
                palette,
            ))
            .child(title_card)
            .child(sec_head(
                &crate::t!("settings.vault_privacy.blacklist_title"),
                Some(blacklist_actions),
                s,
                bold,
                palette,
            ))
            .child(blacklist_card)
            .into_any_element()
    }
}

/// Validates a candidate ignore regular expression against safety bounds and syntax rules,
/// appending it to `rules` on success.
fn validate_and_push_ignore_regex(
    rules: &mut Vec<String>,
    raw: &str,
) -> Result<String, IgnoreRegexValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(IgnoreRegexValidationError::Empty);
    }
    if trimmed.len() > MAX_IGNORE_REGEX_PATTERN_BYTES {
        return Err(IgnoreRegexValidationError::TooLong);
    }
    if rules.iter().any(|existing| existing == trimmed) {
        return Err(IgnoreRegexValidationError::Duplicate);
    }
    cbx_engine::validate_ignore_regex(trimmed)
        .map_err(IgnoreRegexValidationError::InvalidSyntax)?;
    let owned = trimmed.to_owned();
    rules.push(owned.clone());
    Ok(owned)
}

fn format_ignore_regex_error(err: &IgnoreRegexValidationError) -> String {
    match err {
        IgnoreRegexValidationError::Empty => {
            crate::t!("settings.vault_privacy.ignore_regex_empty").into_owned()
        }
        IgnoreRegexValidationError::TooLong => {
            crate::t!("settings.vault_privacy.ignore_regex_too_long").into_owned()
        }
        IgnoreRegexValidationError::Duplicate => {
            crate::t!("settings.vault_privacy.ignore_regex_duplicate").into_owned()
        }
        IgnoreRegexValidationError::InvalidSyntax(reason) => crate::t!(
            "settings.vault_privacy.ignore_regex_invalid",
            error = reason
        )
        .into_owned(),
    }
}

pub(super) fn push_unique_blacklist_app(blacklist: &mut Vec<String>, candidate: String) -> bool {
    let trimmed = candidate.trim();
    if trimmed.is_empty()
        || blacklist
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(trimmed))
    {
        return false;
    }
    blacklist.push(trimmed.to_owned());
    true
}

pub(super) fn push_unique_ignored_window_title(
    titles: &mut Vec<String>,
    candidate: String,
) -> bool {
    let trimmed = candidate.trim();
    if trimmed.is_empty()
        || titles
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(trimmed))
    {
        return false;
    }
    titles.push(trimmed.to_owned());
    true
}

fn filter_available_apps(running: &[String], blacklist: &[String]) -> Vec<String> {
    running
        .iter()
        .filter(|app| !blacklist.iter().any(|b| b.eq_ignore_ascii_case(app)))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blacklist_helpers_deduplicate_case_insensitively_and_apply_presets() {
        let mut list = vec!["1Password".to_owned()];
        assert!(!push_unique_blacklist_app(
            &mut list,
            "1password".to_owned()
        ));
        assert!(!push_unique_blacklist_app(&mut list, "   ".to_owned()));
        assert!(push_unique_blacklist_app(
            &mut list,
            " KeePassXC ".to_owned()
        ));
        assert_eq!(list, vec!["1Password", "KeePassXC"]);

        let running = vec![
            "1password".to_owned(),
            "Bitwarden".to_owned(),
            "keepassxc".to_owned(),
        ];
        assert_eq!(filter_available_apps(&running, &list), vec!["Bitwarden"]);

        for preset in AppConfig::preset_password_manager_blacklist() {
            push_unique_blacklist_app(&mut list, preset);
        }
        assert_eq!(list.len(), 11);
    }

    #[test]
    fn ignore_regex_validator_accepts_valid_and_rejects_invalid_duplicate_or_oversized() {
        let mut rules = Vec::new();
        assert_eq!(
            validate_and_push_ignore_regex(&mut rules, "   "),
            Err(IgnoreRegexValidationError::Empty)
        );
        assert!(matches!(
            validate_and_push_ignore_regex(&mut rules, "[unclosed("),
            Err(IgnoreRegexValidationError::InvalidSyntax(_))
        ));
        let huge = "a".repeat(MAX_IGNORE_REGEX_PATTERN_BYTES + 1);
        assert_eq!(
            validate_and_push_ignore_regex(&mut rules, &huge),
            Err(IgnoreRegexValidationError::TooLong)
        );
        assert_eq!(
            validate_and_push_ignore_regex(&mut rules, "  ^SECRET_[0-9]+$  "),
            Ok("^SECRET_[0-9]+$".to_owned())
        );
        assert_eq!(
            validate_and_push_ignore_regex(&mut rules, "^SECRET_[0-9]+$"),
            Err(IgnoreRegexValidationError::Duplicate)
        );
        assert_eq!(rules, vec!["^SECRET_[0-9]+$".to_owned()]);
    }

    #[test]
    fn counterexample_ignored_window_titles_deduplicate_and_ignore_blank_input() {
        let mut titles = Vec::new();
        assert!(!push_unique_ignored_window_title(
            &mut titles,
            "   ".to_owned()
        ));
        assert!(push_unique_ignored_window_title(
            &mut titles,
            " Banking Portal ".to_owned()
        ));
        assert!(!push_unique_ignored_window_title(
            &mut titles,
            "banking portal".to_owned()
        ));
        assert!(push_unique_ignored_window_title(
            &mut titles,
            "工资单".to_owned()
        ));
        assert_eq!(titles, vec!["Banking Portal", "工资单"]);
    }
}
