//! Account Vault preferences page covering live `vault.db` lock status, inline master
//! passphrase rotation, system keychain / idle-timeout / session unlock policy, and
//! post-autofill clipboard restoration.

use std::rc::Rc;

use cbx_model::{AppConfig, LayoutSpec, Locale, VaultUnlockPolicy};
use cbx_ui_primitives::{AppIcon, ThemePalette, app_icon};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, FontWeight, Window, div, px};

use crate::focus_driver::focus_text_input;
use crate::platform_bridge::ui_weight_bold;
use crate::runtime::UiEvent;

use super::SettingsView;
use super::shared::{
    SegmentClickHandler, SegmentedTrackSpec, bento_horizontal_card, bento_subcard, card_action_btn,
    recessed_input_slot, sec_head, segmented_track_bar, spx, status_banner, title_subtitle_stack,
};

const VAULT_TIMEOUT_OPTIONS: &[u32] = &[5, 10, 15, 30, 60];

impl SettingsView {
    pub(super) fn submit_vault_passphrase_change(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let old_pass =
            zeroize::Zeroizing::new(self.vault_old_pass_input.read(cx).value().to_string());
        let new_pass =
            zeroize::Zeroizing::new(self.vault_new_pass_input.read(cx).value().to_string());
        if new_pass.len() < 4 {
            self.vault_pass_status =
                Some((crate::t!("vault.passphrase_too_short").into_owned(), false));
            cx.notify();
            return;
        }

        let snap = self.runtime.render_snapshot();
        let res = if snap.vault_has_passphrase {
            self.runtime
                .engine
                .change_vault_passphrase(old_pass.as_bytes(), new_pass.as_bytes())
        } else {
            let cfg = self.runtime.snapshot_config();
            let cache_trusted = self.cached_capabilities.secret_store_state().is_supported()
                && cfg.vault_unlock_policy == VaultUnlockPolicy::TrustedDeviceNoPrompt;
            if snap.vault_unlocked {
                self.runtime
                    .engine
                    .attach_vault_passphrase_while_unlocked(new_pass.as_bytes())
            } else {
                self.runtime
                    .engine
                    .init_vault_with_passphrase(new_pass.as_bytes(), cache_trusted)
            }
        };

        match res {
            Ok(()) => {
                self.runtime.sync_daemon_vault_dek_after_unlock();
                self.vault_old_pass_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.vault_new_pass_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.vault_pass_changing = false;
                let msg = crate::t!("settings.vault_privacy.pass_updated").into_owned();
                self.vault_pass_status = Some((msg.clone(), true));
                self.focus_self(window, cx);
                self.show_feedback_toast(msg, false, cx);
            }
            Err(_) => {
                let msg = crate::t!("vault.wrong_passphrase").into_owned();
                self.vault_pass_status = Some((msg.clone(), false));
                self.show_feedback_toast(msg, true, cx);
            }
        }
        cx.notify();
    }

    /// Renders the Account Vault settings page.
    pub(super) fn render_account_vault(
        &self,
        cfg: &AppConfig,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = cfg.ui_scale_factor();
        let bold = ui_weight_bold();

        let snap = self.runtime.render_snapshot();
        let unlocked = snap.vault_unlocked;
        let has_envelope = snap.vault_has_passphrase;
        let entry_count = snap.vault_rows.len();

        let (tile_bg, tile_fg) = if unlocked {
            (palette.accent_green_soft, palette.accent_green)
        } else {
            (palette.accent_amber_soft, palette.accent_amber_ink)
        };
        let status_headline = if unlocked {
            format!(
                "vault.db {} · {}",
                crate::t!("vault.status_unlocked"),
                crate::t!("vault.count_entries", count = entry_count)
            )
        } else {
            crate::t!("vault.status_locked_pill").into_owned()
        };
        let status_sub = crate::t!("settings.vault_privacy.vault_envelope_sub");

        let pw_btn_label = if has_envelope {
            crate::t!("settings.vault_privacy.change_pass").into_owned()
        } else {
            crate::t!("settings.vault_privacy.set_pass").into_owned()
        };

        let rt_lock = Rc::clone(&self.runtime);
        let status_card = div()
            .w_full()
            .min_h(px(spx(s, 54.0)))
            .rounded(px(spx(s, LayoutSpec::SETTINGS_CARD_RADIUS)))
            .bg(palette.bg_subcard)
            .py(px(spx(s, 12.0)))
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
                            .size(px(spx(s, 30.0)))
                            .rounded(px(spx(s, 8.0)))
                            .bg(tile_bg)
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .child(app_icon(AppIcon::Lock, spx(s, 15.0), tile_fg)),
                    )
                    .child(title_subtitle_stack(
                        status_headline,
                        Some(status_sub.into_owned()),
                        11.0,
                        9.0,
                        bold,
                        true,
                        s,
                        palette,
                    )),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(spx(s, 6.0)))
                    .child(card_action_btn(
                        "settings-vault-change-pw-toggle",
                        &pw_btn_label,
                        24.0,
                        9.0,
                        9.5,
                        palette.bg_control_secondary,
                        palette.text_secondary,
                        FontWeight::MEDIUM,
                        false,
                        false,
                        s,
                        cx.listener(move |this, _, window, cx| {
                            this.vault_pass_changing = !this.vault_pass_changing;
                            this.vault_pass_status = None;
                            if this.vault_pass_changing {
                                let target = if has_envelope {
                                    &this.vault_old_pass_input
                                } else {
                                    &this.vault_new_pass_input
                                };
                                focus_text_input(target, None, window, cx);
                            }
                            cx.notify();
                        }),
                    ))
                    .child(card_action_btn(
                        "settings-vault-lock-now",
                        &crate::t!("settings.vault_privacy.lock_now"),
                        24.0,
                        9.0,
                        9.5,
                        palette.accent_amber_soft,
                        palette.accent_amber_ink,
                        bold,
                        !unlocked,
                        false,
                        s,
                        cx.listener(move |this, _, _, cx| {
                            let _ = rt_lock.engine.lock_vault();
                            rt_lock.notify_daemon_vault_locked();
                            rt_lock.notify_ui(UiEvent::HistoryUpdated);
                            let msg =
                                crate::t!("settings.vault_privacy.locked_wiped_toast").into_owned();
                            this.show_feedback_toast(msg, false, cx);
                        }),
                    )),
            )
            .into_any_element();

        let secret_store_state = self.cached_capabilities.secret_store_state();
        let supports_trusted = secret_store_state.is_supported();
        let policy_sub = secret_store_state
            .reason_locale_key()
            .map(|k| crate::i18n::translate(k).into_owned())
            .unwrap_or_else(|| {
                crate::t!("settings.vault_privacy.unlock_strategy_sub").into_owned()
            });

        let timeout_seg_label = match cfg.locale {
            Locale::ZhCn => format!("超时 {} 分", cfg.vault_timeout_minutes),
            Locale::EnUs => format!("{}m Timeout", cfg.vault_timeout_minutes),
        };
        let rt_pol = Rc::clone(&self.runtime);
        let pol_spec = SegmentedTrackSpec {
            pill_pad_y: 3.0,
            pill_pad_x: 7.0,
            ..SegmentedTrackSpec::settings_compact(s)
        };
        let pol_items: Vec<(String, bool, SegmentClickHandler)> = vec![
            (
                crate::t!("settings.vault_privacy.policy_trusted_short").into_owned(),
                supports_trusted
                    && cfg.vault_unlock_policy == VaultUnlockPolicy::TrustedDeviceNoPrompt,
                Rc::new(cx.listener({
                    let rt = Rc::clone(&rt_pol);
                    move |_, _, _, cx| {
                        if !supports_trusted {
                            return;
                        }
                        let cur_snap = rt.render_snapshot();
                        if cur_snap.vault_unlocked {
                            let _ = rt.engine.enable_vault_trusted_while_unlocked();
                        } else if cur_snap.vault_exists
                            && rt.engine.try_unlock_vault_trusted().unwrap_or(false)
                        {
                            rt.sync_daemon_vault_dek_after_unlock();
                        }
                        rt.update_config(|c| {
                            c.vault_unlock_policy = VaultUnlockPolicy::TrustedDeviceNoPrompt;
                        });
                        cx.notify();
                    }
                })),
            ),
            (
                timeout_seg_label,
                cfg.vault_unlock_policy == VaultUnlockPolicy::PromptWithTimeout,
                Rc::new(cx.listener({
                    let rt = Rc::clone(&rt_pol);
                    move |_, _, _, cx| {
                        let _ = rt.engine.clear_vault_trusted_cache();
                        rt.update_config(|c| {
                            c.vault_unlock_policy = VaultUnlockPolicy::PromptWithTimeout;
                        });
                        cx.notify();
                    }
                })),
            ),
            (
                crate::t!("settings.vault_privacy.policy_session_short").into_owned(),
                cfg.vault_unlock_policy == VaultUnlockPolicy::OncePerSession,
                Rc::new(cx.listener(move |_, _, _, cx| {
                    let _ = rt_pol.engine.clear_vault_trusted_cache();
                    rt_pol.update_config(|c| {
                        c.vault_unlock_policy = VaultUnlockPolicy::OncePerSession;
                    });
                    cx.notify();
                })),
            ),
        ];

        let unlock_policy_card = bento_horizontal_card(
            &crate::t!("settings.vault_privacy.unlock_strategy_label"),
            None,
            Some(&policy_sub),
            segmented_track_bar("vault-policy-seg", pol_spec, bold, pol_items, palette),
            11.0,
            13.0,
            12.0,
            s,
            bold,
            palette,
        );

        let restore_card = self.config_switch_card(
            "toggle-restore-after-fill",
            &crate::t!("settings.vault_privacy.restore_clipboard"),
            &crate::t!("settings.vault_privacy.restore_clipboard_sub"),
            cfg.restore_clipboard_after_autofill,
            false,
            s,
            bold,
            palette,
            cx,
            |c| c.restore_clipboard_after_autofill = !c.restore_clipboard_after_autofill,
        );

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(spx(s, 10.0)))
            .child(status_card)
            .when(self.vault_pass_changing, |el| {
                el.child(self.render_passphrase_form(has_envelope, s, bold, palette, cx))
            })
            .when_some(self.vault_pass_status.clone(), |el, (msg, ok)| {
                let (bg, fg) = if ok {
                    (palette.accent_green_soft, palette.accent_green_ink)
                } else {
                    (palette.accent_red_soft, palette.accent_red)
                };
                el.child(status_banner(msg, bg, fg, s, false))
            })
            .child(sec_head(
                &crate::t!("settings.vault_privacy.section_unlock_head"),
                None,
                s,
                bold,
                palette,
            ))
            .child(unlock_policy_card)
            .when(
                cfg.vault_unlock_policy == VaultUnlockPolicy::PromptWithTimeout,
                |el| {
                    el.child(
                        bento_subcard(6.0, 10.0, 0.0, LayoutSpec::SETTINGS_CARD_RADIUS, s, palette)
                            .child(self.config_enum_segmented(
                                "vault-timeout-mins-seg",
                                SegmentedTrackSpec::settings_full_width(s),
                                bold,
                                palette,
                                cfg.vault_timeout_minutes,
                                VAULT_TIMEOUT_OPTIONS.iter().copied().map(|mins| {
                                    let lbl = match cfg.locale {
                                        Locale::ZhCn => format!("{mins} 分钟"),
                                        Locale::EnUs => format!("{mins} min"),
                                    };
                                    (lbl, mins)
                                }),
                                |c, mins| c.vault_timeout_minutes = mins,
                                cx,
                            )),
                    )
                },
            )
            .child(sec_head(
                &crate::t!("settings.vault_privacy.section_autofill_head"),
                None,
                s,
                bold,
                palette,
            ))
            .child(restore_card)
            .into_any_element()
    }

    fn render_passphrase_form(
        &self,
        has_envelope: bool,
        ui_scale: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        bento_subcard(
            10.0,
            12.0,
            7.0,
            LayoutSpec::SETTINGS_CARD_RADIUS,
            ui_scale,
            palette,
        )
        .when(has_envelope, |card| {
            card.child(recessed_input_slot(
                "vault-old-pass-shield",
                &self.vault_old_pass_input,
                28.0,
                10.0,
                false,
                None,
                ui_scale,
                palette,
            ))
        })
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 6.0)))
                .child(div().flex_1().min_w_0().child(recessed_input_slot(
                    "vault-new-pass-shield",
                    &self.vault_new_pass_input,
                    28.0,
                    10.0,
                    false,
                    None,
                    ui_scale,
                    palette,
                )))
                .child(card_action_btn(
                    "vault-save-pass-btn",
                    &crate::t!("preview.alias_save"),
                    28.0,
                    12.0,
                    10.0,
                    palette.accent_blue,
                    palette.accent_on_primary,
                    bold_weight,
                    false,
                    false,
                    ui_scale,
                    cx.listener(|this, _, win, cx| {
                        this.submit_vault_passphrase_change(win, cx);
                    }),
                )),
        )
        .into_any_element()
    }
}
