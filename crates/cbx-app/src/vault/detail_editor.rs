//! Right-side credential detail island (with on-demand password reveal, live RFC 6238 TOTP
//! token and countdown pill, single-field copy actions, and three-tier responsive action dock)
//! plus zero-border inline credential creation and editing form.

use std::rc::Rc;

use cbx_model::{
    BadgeTone, LayoutSpec, TotpSnapshot, VaultCategory, VaultEntryId, VaultRowMeta,
    VaultUnlockPolicy, resolve_vault_monogram,
};
use cbx_platform::AutofillAction;
use cbx_ui_primitives::{
    ActionDockTier, AppIcon, KitIcon, ThemePalette, action_dock_icon_btn, action_dock_primary_btn,
    action_dock_secondary_btn, app_icon, bento_subcard, input_shield, kit_icon, mono_font_family,
    scaled_toggle_track, spx, type_badge_tile, was_blind_drag_consumed,
};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Entity, FontWeight, Hsla, SharedString, div, px};

use crate::history::preview::format_relative_time;
use crate::platform_bridge::ui_weight_bold;

use super::{
    VaultCallbacks, VaultEntryActionCb, VaultUiState, evaluate_password_strength, is_english_locale,
};

const MASKED_PASSWORD_DOTS: &str = "••••••••••••••••••••";

/// Bundled render inputs for [`render_entry_detail_card`].
pub(super) struct DetailCardProps<'a> {
    pub entry: &'a VaultRowMeta,
    pub policy: VaultUnlockPolicy,
    pub reveal_password: bool,
    pub revealed_password: Option<&'a str>,
    pub active_totp: Option<&'a TotpSnapshot>,
    pub confirm_delete: bool,
    pub ui_scale: f32,
    pub right_pane_width: f32,
}

/// Renders the unlocked credential detail island consuming password-free metadata,
/// an optional on-demand decrypted password slice, and an optional live TOTP snapshot.
pub(super) fn render_entry_detail_card(
    props: DetailCardProps<'_>,
    palette: &ThemePalette,
    callbacks: &VaultCallbacks,
) -> AnyElement {
    let s = props.ui_scale;
    let entry = props.entry;
    let entry_id = entry.id;
    let en = is_english_locale();

    let (monogram, badge_tone) = resolve_vault_monogram(&entry.title);
    let subtitle = format_detail_subtitle(entry, props.policy, en);

    let masked_or_plain_pw = match (props.reveal_password, props.revealed_password) {
        (true, Some(pw)) => pw.to_owned(),
        _ => MASKED_PASSWORD_DOTS.to_owned(),
    };

    let username_card_title = if en {
        "Username / Email"
    } else {
        "账号 / 邮箱"
    };
    let password_card_title = if en {
        "Login Password (ChaCha20 Encrypted)"
    } else {
        "登录密码（ChaCha20 透明加密）"
    };

    let on_copy_user = Rc::clone(&callbacks.on_copy_username);
    let on_copy_pass = Rc::clone(&callbacks.on_copy_password);
    let on_copy_totp = Rc::clone(&callbacks.on_copy_totp);
    let on_reveal = Rc::clone(&callbacks.on_toggle_reveal);
    let on_toggle_submit = Rc::clone(&callbacks.on_toggle_entry_submit);

    let copy_label = crate::t!("preview.copy").into_owned();
    let reveal_label = if props.reveal_password {
        crate::t!("vault.hide").into_owned()
    } else {
        crate::t!("vault.show").into_owned()
    };

    let user_card = render_detail_field_subcard(
        username_card_title,
        div()
            .font_family(mono_font_family())
            .text_size(px(spx(s, 11.5)))
            .line_height(px(spx(s, 16.0)))
            .font_weight(FontWeight::MEDIUM)
            .text_color(palette.text_primary)
            .truncate()
            .child(entry.username.clone())
            .into_any_element(),
        vec![detail_subcard_action_btn(
            "vault-copy-user",
            copy_label.clone(),
            palette.text_secondary,
            s,
            palette,
            move |cx| on_copy_user(entry_id, cx),
        )],
        s,
        palette,
    );

    let pass_card = render_detail_field_subcard(
        password_card_title,
        div()
            .font_family(mono_font_family())
            .text_size(px(spx(s, 11.5)))
            .line_height(px(spx(s, 16.0)))
            .font_weight(FontWeight::MEDIUM)
            .text_color(palette.text_primary)
            .truncate()
            .child(masked_or_plain_pw)
            .into_any_element(),
        vec![
            detail_subcard_action_btn(
                "vault-reveal-pw",
                reveal_label,
                palette.text_muted,
                s,
                palette,
                move |cx| on_reveal(cx),
            ),
            detail_subcard_action_btn(
                "vault-copy-pass",
                copy_label.clone(),
                palette.text_secondary,
                s,
                palette,
                move |cx| on_copy_pass(entry_id, cx),
            ),
        ],
        s,
        palette,
    );

    let show_totp = entry.has_totp || props.active_totp.is_some();
    let totp_card = show_totp.then(|| {
        let grouped_code = props
            .active_totp
            .map_or_else(|| "••• •••".to_owned(), |snap| snap.grouped.clone());
        let totp_title = crate::t!("vault.totp_label").into_owned();
        let mut totp_actions = Vec::with_capacity(2);
        if let Some(snap) = props.active_totp {
            totp_actions.push(
                div()
                    .flex_shrink_0()
                    .h(px(spx(s, 24.0)))
                    .px(px(spx(s, 8.0)))
                    .rounded(px(spx(s, 8.0)))
                    .bg(palette.accent_blue_soft)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(spx(s, 10.0)))
                    .line_height(px(spx(s, 14.0)))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(palette.accent_blue)
                    .child(format!("{}s", snap.remaining_secs))
                    .into_any_element(),
            );
        }
        totp_actions.push(detail_subcard_action_btn(
            "vault-copy-totp",
            copy_label,
            palette.text_secondary,
            s,
            palette,
            move |cx| on_copy_totp(entry_id, cx),
        ));

        render_detail_field_subcard(
            &totp_title,
            div()
                .font_family(mono_font_family())
                .text_size(px(spx(s, 12.5)))
                .line_height(px(spx(s, 16.0)))
                .font_weight(FontWeight::BOLD)
                .text_color(palette.accent_blue)
                .truncate()
                .child(grouped_code)
                .into_any_element(),
            totp_actions,
            s,
            palette,
        )
    });

    let trimmed_note = entry.note.trim();
    let note_card = (!trimmed_note.is_empty()).then(|| {
        let note_title = crate::t!("vault.note_card_label").into_owned();
        render_detail_field_subcard(
            &note_title,
            div()
                .text_size(px(spx(s, 11.5)))
                .line_height(px(spx(s, 16.0)))
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text_primary)
                .child(trimmed_note.to_owned())
                .into_any_element(),
            Vec::new(),
            s,
            palette,
        )
    });

    let dock_tier = ActionDockTier::from_right_pane_width(props.right_pane_width, s);

    div()
        .size_full()
        .rounded(px(spx(s, LayoutSpec::RIGHT_SURFACE_RADIUS)))
        .bg(palette.bg_surface)
        .overflow_hidden()
        .py(px(spx(s, 12.0)))
        .px(px(spx(s, 14.0)))
        .flex()
        .flex_col()
        .gap(px(spx(s, 10.0)))
        .child(render_detail_header(
            entry,
            &monogram,
            badge_tone,
            subtitle,
            s,
            palette,
            on_toggle_submit,
        ))
        .child(
            div()
                .id("vault-detail-fields-scroll")
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_y_scroll()
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(spx(s, 7.0)))
                        .child(user_card)
                        .child(pass_card)
                        .when_some(totp_card, |el, card| el.child(card))
                        .when_some(note_card, |el, card| el.child(card)),
                ),
        )
        .child(render_responsive_vault_action_dock(
            entry_id,
            props.confirm_delete,
            dock_tier,
            s,
            palette,
            callbacks,
        ))
        .into_any_element()
}

fn format_detail_subtitle(entry: &VaultRowMeta, policy: VaultUnlockPolicy, en: bool) -> String {
    let url = entry.login_url.trim();
    if entry.updated_at_ms > 0 {
        let rel = format_relative_time(entry.updated_at_ms);
        let updated_str = if en {
            format!("Updated {rel}")
        } else {
            format!("更新于 {rel}")
        };
        if !url.is_empty() {
            return format!("{url} · {updated_str}");
        }
        let mode_str = match (policy, en) {
            (VaultUnlockPolicy::TrustedDeviceNoPrompt, false) => "本机可信密钥链",
            (VaultUnlockPolicy::TrustedDeviceNoPrompt, true) => "Trusted Keyring",
            (_, false) => "vault.db 独立加密",
            (_, true) => "Encrypted vault.db",
        };
        format!("{mode_str} · {updated_str}")
    } else if !url.is_empty() {
        url.to_owned()
    } else if en {
        "Encrypted vault.db · Offline only".to_owned()
    } else {
        "vault.db 独立加密 · 纯离线本地存储".to_owned()
    }
}

fn category_pill_colors(category: VaultCategory, palette: &ThemePalette) -> (Hsla, Hsla) {
    match category {
        VaultCategory::Work => (palette.accent_blue_soft, palette.accent_blue),
        VaultCategory::Common => (palette.accent_amber_soft, palette.accent_amber_ink),
        VaultCategory::Server => (palette.accent_purple_soft, palette.accent_purple),
    }
}

fn render_detail_header(
    entry: &VaultRowMeta,
    monogram: &str,
    badge_tone: BadgeTone,
    subtitle: String,
    s: f32,
    palette: &ThemePalette,
    on_toggle_submit: VaultEntryActionCb,
) -> AnyElement {
    let (cat_bg, cat_fg) = category_pill_colors(entry.category, palette);
    let cat_label = crate::t!(entry.category.i18n_key()).into_owned();
    let entry_id = entry.id;
    let en = is_english_locale();

    let (submit_bg, submit_fg, submit_label) = if entry.auto_submit {
        (
            palette.accent_green_soft,
            palette.accent_green_ink,
            if en { "↵ Auto" } else { "↵ 自动回车" },
        )
    } else {
        (
            palette.bg_control_secondary,
            palette.text_muted,
            if en { "No Enter" } else { "仅填密码" },
        )
    };

    div()
        .w_full()
        .flex_shrink_0()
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
                .gap(px(spx(s, 10.0)))
                .child(type_badge_tile(
                    monogram, badge_tone, 36.0, 10.0, 13.0, s, palette,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(spx(s, 2.0)))
                        .child(
                            div()
                                .text_size(px(spx(s, 14.0)))
                                .line_height(px(spx(s, 18.0)))
                                .font_weight(ui_weight_bold())
                                .text_color(palette.text_primary)
                                .truncate()
                                .child(entry.title.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(spx(s, 10.0)))
                                .line_height(px(spx(s, 14.0)))
                                .text_color(palette.text_muted)
                                .truncate()
                                .child(subtitle),
                        ),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(spx(s, 5.0)))
                .child(
                    div()
                        .rounded(px(spx(s, 6.0)))
                        .py(px(spx(s, 2.5)))
                        .px(px(spx(s, 7.0)))
                        .bg(cat_bg)
                        .text_size(px(spx(s, 9.5)))
                        .line_height(px(spx(s, 13.5)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(cat_fg)
                        .child(cat_label),
                )
                .child(
                    div()
                        .id("vault-detail-auto-submit")
                        .cursor_pointer()
                        .rounded(px(spx(s, 6.0)))
                        .py(px(spx(s, 2.5)))
                        .px(px(spx(s, 7.0)))
                        .bg(submit_bg)
                        .hover(|st| st.opacity(0.88))
                        .text_size(px(spx(s, 9.5)))
                        .line_height(px(spx(s, 13.5)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(submit_fg)
                        .on_click(move |_, _, cx| {
                            if !was_blind_drag_consumed() {
                                on_toggle_submit(entry_id, cx);
                            }
                        })
                        .child(submit_label),
                ),
        )
        .into_any_element()
}

fn render_detail_field_subcard(
    label: &str,
    value_element: AnyElement,
    actions: Vec<AnyElement>,
    s: f32,
    palette: &ThemePalette,
) -> AnyElement {
    let has_actions = !actions.is_empty();
    bento_subcard(7.0, 9.0, 8.0, LayoutSpec::SUBCARD_RADIUS, s, palette)
        .pl(px(spx(s, 11.0)))
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(spx(s, 2.0)))
                .child(
                    div()
                        .text_size(px(spx(s, 9.5)))
                        .line_height(px(spx(s, 13.0)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text_muted)
                        .truncate()
                        .child(label.to_owned()),
                )
                .child(value_element),
        )
        .when(has_actions, |el| {
            el.child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(spx(s, 5.0)))
                    .children(actions),
            )
        })
        .into_any_element()
}

fn detail_subcard_action_btn(
    id: &'static str,
    label: String,
    fg: Hsla,
    s: f32,
    palette: &ThemePalette,
    on_click: impl Fn(&mut App) + 'static,
) -> AnyElement {
    let hover_bg = palette.bg_keycap;
    div()
        .id(id)
        .cursor_pointer()
        .flex_shrink_0()
        .h(px(spx(s, 24.0)))
        .px(px(spx(s, 8.0)))
        .rounded(px(spx(s, 8.0)))
        .bg(palette.bg_control_secondary)
        .hover(move |st| st.bg(hover_bg))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(spx(s, 10.0)))
        .line_height(px(spx(s, 14.0)))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .on_click(move |_, _, cx| {
            if !was_blind_drag_consumed() {
                on_click(cx);
            }
        })
        .child(label)
        .into_any_element()
}

fn render_responsive_vault_action_dock(
    entry_id: VaultEntryId,
    confirm_delete: bool,
    tier: ActionDockTier,
    s: f32,
    palette: &ThemePalette,
    callbacks: &VaultCallbacks,
) -> AnyElement {
    let on_autofill = Rc::clone(&callbacks.on_autofill);
    let on_edit = Rc::clone(&callbacks.on_edit_entry);
    let on_lock = Rc::clone(&callbacks.on_lock);
    let on_delete = Rc::clone(&callbacks.on_delete_entry);

    let autofill_label = crate::t!("vault.autofill_short").into_owned();
    let edit_label = crate::t!("preview.edit").into_owned();
    let lock_label = crate::t!("vault.lock_btn").into_owned();
    let delete_label = if confirm_delete {
        crate::t!("vault.confirm_delete").into_owned()
    } else {
        crate::t!("preview.delete").into_owned()
    };

    let primary_icon = if tier == ActionDockTier::Compact {
        None
    } else {
        Some(AppIcon::Paste)
    };
    let primary_btn = action_dock_primary_btn(
        "vault-autofill-cta",
        primary_icon,
        &autofill_label,
        s,
        ui_weight_bold(),
        palette,
        move |_, _, _| {
            on_autofill(entry_id, AutofillAction::FullSequence);
        },
    );

    let (edit_btn, lock_btn, delete_btn) = match tier {
        ActionDockTier::Wide => (
            action_dock_secondary_btn(
                "vault-edit-btn",
                Some(app_icon(
                    AppIcon::Edit,
                    spx(s, 13.0),
                    palette.text_secondary,
                )),
                &edit_label,
                false,
                s,
                palette,
                move |_, w, cx| on_edit(entry_id, w, cx),
            ),
            action_dock_secondary_btn(
                "vault-lock-btn",
                Some(app_icon(
                    AppIcon::Lock,
                    spx(s, 13.0),
                    palette.text_secondary,
                )),
                &lock_label,
                false,
                s,
                palette,
                move |_, w, cx| on_lock(w, cx),
            ),
            action_dock_secondary_btn(
                "vault-del-btn",
                Some(kit_icon(KitIcon::Trash, spx(s, 13.0), palette.accent_red)),
                &delete_label,
                true,
                s,
                palette,
                move |_, _, cx| on_delete(entry_id, cx),
            ),
        ),
        ActionDockTier::Compact | ActionDockTier::Standard => {
            let edit_icon_btn = action_dock_icon_btn(
                "vault-edit-btn",
                app_icon(AppIcon::Edit, spx(s, 14.0), palette.text_secondary),
                false,
                None,
                s,
                palette,
                move |_, w, cx| on_edit(entry_id, w, cx),
            );
            let lock_icon_btn = action_dock_icon_btn(
                "vault-lock-btn",
                app_icon(AppIcon::Lock, spx(s, 14.0), palette.text_secondary),
                false,
                None,
                s,
                palette,
                move |_, w, cx| on_lock(w, cx),
            );
            let del_btn = if confirm_delete {
                action_dock_secondary_btn(
                    "vault-del-btn",
                    Some(kit_icon(KitIcon::Trash, spx(s, 13.0), palette.accent_red)),
                    &delete_label,
                    true,
                    s,
                    palette,
                    move |_, _, cx| on_delete(entry_id, cx),
                )
            } else {
                action_dock_icon_btn(
                    "vault-del-btn",
                    kit_icon(KitIcon::Trash, spx(s, 14.0), palette.accent_red),
                    true,
                    None,
                    s,
                    palette,
                    move |_, _, cx| on_delete(entry_id, cx),
                )
            };
            (edit_icon_btn, lock_icon_btn, del_btn)
        }
    };

    div()
        .w_full()
        .flex_shrink_0()
        .h(px(spx(s, LayoutSpec::ACTION_DOCK_HEIGHT)))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spx(s, 6.0)))
        .child(primary_btn)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spx(s, 5.0)))
                .child(edit_btn)
                .child(lock_btn)
                .child(delete_btn),
        )
        .into_any_element()
}

/// Renders the zero-border inline credential creation/editing form with category selector pills,
/// pure-white input blocks inside a cool-gray island, strong password generator, and strength meter.
pub(super) fn render_editor_card(
    state: &VaultUiState,
    password_value: &str,
    ui_scale: f32,
    palette: &ThemePalette,
    callbacks: &VaultCallbacks,
) -> AnyElement {
    let s = ui_scale;
    let en = is_english_locale();

    let heading = if state.editing_id.is_some() {
        crate::t!("vault.edit_encrypted_title").into_owned()
    } else {
        crate::t!("vault.new_encrypted_title").into_owned()
    };

    let (strength_segs, strength_label) = evaluate_password_strength(password_value);
    let pw_len = password_value.chars().count();
    let strength_color = match strength_segs {
        4 => palette.accent_green,
        3 => palette.accent_blue,
        2 => palette.accent_amber_ink,
        1 => palette.accent_red,
        _ => palette.text_muted,
    };
    let strength_caption = if pw_len > 0 {
        if en {
            format!("{strength_label} · {pw_len} chars")
        } else {
            format!("{strength_label} · {pw_len} 位")
        }
    } else if en {
        "16-char strong generator".to_owned()
    } else {
        "支持 16 位强随机密码".to_owned()
    };

    let on_save = Rc::clone(&callbacks.on_save_editor);
    let on_cancel = Rc::clone(&callbacks.on_cancel_editor);
    let on_toggle_submit = Rc::clone(&callbacks.on_toggle_editor_submit);
    let on_gen = Rc::clone(&callbacks.on_generate_password);
    let on_mask = Rc::clone(&callbacks.on_toggle_editor_pass_mask);
    let on_set_cat = Rc::clone(&callbacks.on_set_editor_category);

    let category_pills = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(spx(s, 4.0)))
        .children(VaultCategory::ALL.iter().copied().map(|cat| {
            let active = state.editor_category == cat;
            let cb = Rc::clone(&on_set_cat);
            let label = crate::t!(cat.i18n_key()).into_owned();
            div()
                .id(SharedString::from(format!(
                    "vault-editor-cat-{}",
                    cat.as_str()
                )))
                .cursor_pointer()
                .rounded(px(spx(s, 6.0)))
                .py(px(spx(s, 2.5)))
                .px(px(spx(s, 8.0)))
                .bg(if active {
                    palette.accent_blue_soft
                } else {
                    palette.bg_surface
                })
                .hover(|st| {
                    if active {
                        st
                    } else {
                        st.bg(palette.bg_control_secondary)
                    }
                })
                .text_size(px(spx(s, 9.5)))
                .line_height(px(spx(s, 13.5)))
                .font_weight(if active {
                    ui_weight_bold()
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if active {
                    palette.accent_blue
                } else {
                    palette.text_muted
                })
                .on_click(move |_, _, cx| {
                    if !was_blind_drag_consumed() {
                        cb(cat, cx);
                    }
                })
                .child(label)
        }));

    let pass_header_right = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(spx(s, 6.0)))
        .child(
            div()
                .text_size(px(spx(s, 8.5)))
                .line_height(px(spx(s, 12.5)))
                .font_weight(FontWeight::MEDIUM)
                .text_color(strength_color)
                .child(strength_caption),
        )
        .child(
            div()
                .id("vault-gen-strong-pw")
                .cursor_pointer()
                .rounded(px(spx(s, 5.0)))
                .py(px(spx(s, 1.5)))
                .px(px(spx(s, 6.0)))
                .bg(palette.accent_green_soft)
                .hover(|st| st.opacity(0.88))
                .text_size(px(spx(s, 8.5)))
                .line_height(px(spx(s, 12.5)))
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.accent_green_ink)
                .on_click(move |_, w, cx| {
                    if !was_blind_drag_consumed() {
                        on_gen(w, cx);
                    }
                })
                .child(crate::t!("vault.generate_strong_short").into_owned()),
        )
        .into_any_element();

    let eye_icon = if state.reveal_editor_password {
        KitIcon::EyeOff
    } else {
        KitIcon::Eye
    };
    let pass_input_trailing = div()
        .id("vault-editor-toggle-mask")
        .cursor_pointer()
        .flex_shrink_0()
        .size(px(spx(s, 20.0)))
        .rounded(px(spx(s, 5.0)))
        .hover(|st| st.bg(palette.bg_control_secondary))
        .flex()
        .items_center()
        .justify_center()
        .on_click(move |_, w, cx| {
            if !was_blind_drag_consumed() {
                on_mask(w, cx);
            }
        })
        .child(kit_icon(eye_icon, spx(s, 12.5), palette.text_muted))
        .into_any_element();

    let title_label = crate::t!("vault.title_label").into_owned();
    let user_label = if en {
        "Username / Email".to_owned()
    } else {
        "登录账号 / 邮箱".to_owned()
    };
    let pass_label = if en {
        "Strong Password".to_owned()
    } else {
        "强密码".to_owned()
    };
    let url_label = crate::t!("vault.url_label").into_owned();
    let totp_label = crate::t!("vault.totp_secret_label").into_owned();
    let note_label = crate::t!("vault.note_card_label").into_owned();

    let auto_submit_card = div()
        .id("vault-editor-auto-submit")
        .cursor_pointer()
        .w_full()
        .rounded(px(spx(s, 8.0)))
        .bg(palette.bg_subcard)
        .py(px(spx(s, 7.0)))
        .px(px(spx(s, 10.0)))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spx(s, 8.0)))
        .on_click(move |_, _, cx| {
            if !was_blind_drag_consumed() {
                on_toggle_submit(cx);
            }
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(spx(s, 10.0)))
                .line_height(px(spx(s, 14.0)))
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text_secondary)
                .truncate()
                .child(crate::t!("vault.auto_submit_label").into_owned()),
        )
        .child(scaled_toggle_track(state.editor_auto_submit, s, palette));

    div()
        .size_full()
        .flex()
        .flex_col()
        .gap(px(spx(s, 10.0)))
        .child(
            div()
                .w_full()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spx(s, 8.0)))
                .child(
                    div()
                        .text_size(px(spx(s, 13.5)))
                        .line_height(px(spx(s, 18.0)))
                        .font_weight(ui_weight_bold())
                        .text_color(palette.text_primary)
                        .truncate()
                        .child(heading),
                )
                .child(category_pills),
        )
        .child(
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .rounded(px(spx(s, LayoutSpec::RIGHT_SURFACE_RADIUS)))
                .bg(palette.bg_surface)
                .overflow_hidden()
                .child(
                    div()
                        .id("vault-editor-fields-scroll")
                        .size_full()
                        .overflow_y_scroll()
                        .p(px(spx(s, 12.0)))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_col()
                                .gap(px(spx(s, 8.0)))
                                .when_some(state.editor_error.clone(), |el, err| {
                                    el.child(
                                        div()
                                            .w_full()
                                            .rounded(px(spx(s, 7.0)))
                                            .py(px(spx(s, 5.0)))
                                            .px(px(spx(s, 9.0)))
                                            .bg(palette.accent_red_soft)
                                            .text_size(px(spx(s, 10.0)))
                                            .line_height(px(spx(s, 14.0)))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(palette.accent_red)
                                            .child(err),
                                    )
                                })
                                .child(render_editor_field_block(
                                    "title",
                                    &title_label,
                                    &state.title_input,
                                    false,
                                    None,
                                    None,
                                    s,
                                    palette,
                                ))
                                .child(render_editor_field_block(
                                    "username",
                                    &user_label,
                                    &state.user_input,
                                    true,
                                    None,
                                    None,
                                    s,
                                    palette,
                                ))
                                .child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .flex_col()
                                        .gap(px(spx(s, 4.0)))
                                        .child(render_editor_field_block(
                                            "password",
                                            &pass_label,
                                            &state.pass_input,
                                            true,
                                            Some(pass_header_right),
                                            Some(pass_input_trailing),
                                            s,
                                            palette,
                                        ))
                                        .child(render_strength_bars(
                                            strength_segs,
                                            strength_color,
                                            s,
                                            palette,
                                        )),
                                )
                                .child(render_editor_field_block(
                                    "url",
                                    &url_label,
                                    &state.url_input,
                                    true,
                                    None,
                                    None,
                                    s,
                                    palette,
                                ))
                                .child(render_editor_field_block(
                                    "totp",
                                    &totp_label,
                                    &state.totp_input,
                                    true,
                                    None,
                                    None,
                                    s,
                                    palette,
                                ))
                                .child(render_editor_field_block(
                                    "note",
                                    &note_label,
                                    &state.note_input,
                                    false,
                                    None,
                                    None,
                                    s,
                                    palette,
                                ))
                                .child(auto_submit_card),
                        ),
                ),
        )
        .child(
            div()
                .w_full()
                .flex_shrink_0()
                .h(px(spx(s, 32.0)))
                .flex()
                .items_center()
                .gap(px(spx(s, 8.0)))
                .child(
                    div()
                        .id("vault-editor-cancel")
                        .cursor_pointer()
                        .flex_shrink_0()
                        .h_full()
                        .px(px(spx(s, 14.0)))
                        .rounded(px(spx(s, 8.0)))
                        .bg(palette.bg_recessed)
                        .hover(|st| st.bg(palette.bg_control_secondary))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(spx(s, 11.0)))
                        .line_height(px(spx(s, 15.0)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text_secondary)
                        .on_click(move |_, w, cx| {
                            if !was_blind_drag_consumed() {
                                on_cancel(w, cx);
                            }
                        })
                        .child(crate::t!("vault.cancel_btn").into_owned()),
                )
                .child(
                    div()
                        .id("vault-editor-save")
                        .cursor_pointer()
                        .flex_1()
                        .h_full()
                        .px(px(spx(s, 14.0)))
                        .rounded(px(spx(s, 8.0)))
                        .bg(palette.accent_blue)
                        .hover(|st| st.opacity(0.92))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(spx(s, 11.0)))
                        .line_height(px(spx(s, 15.0)))
                        .font_weight(ui_weight_bold())
                        .text_color(palette.accent_on_primary)
                        .on_click(move |_, w, cx| {
                            if !was_blind_drag_consumed() {
                                on_save(w, cx);
                            }
                        })
                        .child(crate::t!("vault.save_encrypted_btn").into_owned()),
                ),
        )
        .into_any_element()
}

#[expect(
    clippy::too_many_arguments,
    reason = "form field helper binds shield key, label, input entity, monospace flag, header/trailing slots, scale, and theme"
)]
fn render_editor_field_block(
    field_key: &str,
    label: &str,
    input: &Entity<InputState>,
    monospace: bool,
    header_right: Option<AnyElement>,
    input_trailing: Option<AnyElement>,
    s: f32,
    palette: &ThemePalette,
) -> AnyElement {
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(spx(s, 4.0)))
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spx(s, 6.0)))
                .child(
                    div()
                        .text_size(px(spx(s, 10.0)))
                        .line_height(px(spx(s, 14.0)))
                        .font_weight(ui_weight_bold())
                        .text_color(palette.text_secondary)
                        .child(label.to_owned()),
                )
                .when_some(header_right, |el, slot| el.child(slot)),
        )
        .child(
            div()
                .w_full()
                .h(px(spx(s, 30.0)))
                .rounded(px(spx(s, 8.0)))
                .bg(palette.bg_subcard)
                .px(px(spx(s, 10.0)))
                .flex()
                .items_center()
                .gap(px(spx(s, 6.0)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .when(monospace, |el| el.font_family(mono_font_family()))
                        .text_size(px(spx(s, 10.5)))
                        .line_height(px(spx(s, 15.0)))
                        .child(input_shield(
                            SharedString::from(format!("vault-field-{field_key}")),
                            Input::new(input)
                                .appearance(false)
                                .bordered(false)
                                .focus_bordered(false)
                                .text_size(px(spx(s, 10.5)))
                                .into_any_element(),
                        )),
                )
                .when_some(input_trailing, |el, slot| el.child(slot)),
        )
        .into_any_element()
}

fn render_strength_bars(
    segs: u8,
    active_color: Hsla,
    s: f32,
    palette: &ThemePalette,
) -> AnyElement {
    div()
        .w_full()
        .px(px(spx(s, 2.0)))
        .flex()
        .items_center()
        .gap(px(spx(s, 4.0)))
        .children((1..=4u8).map(|idx| {
            let fill = if idx <= segs {
                active_color
            } else {
                palette.bg_control_secondary
            };
            div()
                .flex_1()
                .h(px(spx(s, 3.5)))
                .rounded(px(999.0))
                .bg(fill)
        }))
        .into_any_element()
}
