//! Right-side credential detail island (with on-demand password reveal, live RFC 6238 TOTP
//! token and countdown pill, single-field copy actions, and three-tier responsive action dock)
//! plus zero-border inline credential creation and editing form.

use std::rc::Rc;

use cbx_domain::AutofillAction;
use cbx_domain::{
    BadgeTone, LayoutSpec, TotpSnapshot, VaultCategory, VaultEntryId, VaultRowMeta,
    VaultUnlockPolicy, resolve_vault_monogram,
};
use cbx_ui_primitives::{
    ActionDockTier, AppIcon, KitIcon, ThemePalette, action_dock_icon_btn, action_dock_primary_btn,
    action_dock_secondary_btn, app_icon, bento_subcard, input_shield, kit_icon, mono_font_family,
    reset_blind_drag_click_guard, scaled_toggle_track, spx, type_badge_tile,
    was_blind_drag_consumed,
};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Entity, FontWeight, Hsla, MouseButton, SharedString, Window, div, px,
};

use cbx_ui_core::formatting::format_relative_time;
use cbx_ui_core::platform_bridge::ui_weight_bold;

use super::{
    VaultAction, VaultActionHandler, VaultUiState, evaluate_password_strength, is_english_locale,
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
    on_action: &VaultActionHandler,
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

    let on_copy_user = Rc::clone(on_action);
    let on_copy_pass = Rc::clone(on_action);
    let on_copy_totp = Rc::clone(on_action);
    let on_reveal = Rc::clone(on_action);
    let on_toggle_submit = Rc::clone(on_action);

    let copy_label = cbx_config::t!("preview.copy").into_owned();
    let reveal_label = if props.reveal_password {
        cbx_config::t!("vault.hide").into_owned()
    } else {
        cbx_config::t!("vault.show").into_owned()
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
            move |w, cx| on_copy_user(VaultAction::CopyUsername(entry_id), w, cx),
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
                move |w, cx| on_reveal(VaultAction::ToggleReveal, w, cx),
            ),
            detail_subcard_action_btn(
                "vault-copy-pass",
                copy_label.clone(),
                palette.text_secondary,
                s,
                palette,
                move |w, cx| on_copy_pass(VaultAction::CopyPassword(entry_id), w, cx),
            ),
        ],
        s,
        palette,
    );

    let totp_card = render_detail_totp_card(&props, copy_label, on_copy_totp, palette);

    let trimmed_note = entry.note.trim();
    let note_card = (!trimmed_note.is_empty()).then(|| {
        let note_title = cbx_config::t!("vault.note_card_label").into_owned();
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
            on_action,
        ))
        .into_any_element()
}

/// Renders the optional TOTP field subcard with countdown pill and copy action.
fn render_detail_totp_card(
    props: &DetailCardProps<'_>,
    copy_label: String,
    on_copy_totp: VaultActionHandler,
    palette: &ThemePalette,
) -> Option<AnyElement> {
    let s = props.ui_scale;
    let entry = props.entry;
    let entry_id = entry.id;
    let show_totp = entry.has_totp || props.active_totp.is_some();
    show_totp.then(|| {
        let grouped_code = props
            .active_totp
            .map_or_else(|| "••• •••".to_owned(), |snap| snap.grouped.clone());
        let totp_title = cbx_config::t!("vault.totp_label").into_owned();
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
            move |w, cx| on_copy_totp(VaultAction::CopyTotp(entry_id), w, cx),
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
    })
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
    on_toggle_submit: VaultActionHandler,
) -> AnyElement {
    let (cat_bg, cat_fg) = category_pill_colors(entry.category, palette);
    let cat_label = cbx_config::t!(entry.category.i18n_key()).into_owned();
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
                        .on_mouse_down(MouseButton::Left, |_, _, _| {
                            reset_blind_drag_click_guard();
                        })
                        .on_click(move |_, w, cx| {
                            if !was_blind_drag_consumed() {
                                on_toggle_submit(VaultAction::ToggleEntrySubmit(entry_id), w, cx);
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
    on_click: impl Fn(&mut Window, &mut App) + 'static,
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
        .on_mouse_down(MouseButton::Left, |_, _, _| {
            reset_blind_drag_click_guard();
        })
        .on_click(move |_, w, cx| {
            if !was_blind_drag_consumed() {
                on_click(w, cx);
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
    on_action: &VaultActionHandler,
) -> AnyElement {
    let on_autofill = Rc::clone(on_action);
    let on_edit = Rc::clone(on_action);
    let on_lock = Rc::clone(on_action);
    let on_delete = Rc::clone(on_action);

    let autofill_label = cbx_config::t!("vault.autofill_short").into_owned();
    let edit_label = cbx_config::t!("preview.edit").into_owned();
    let lock_label = cbx_config::t!("vault.lock_btn").into_owned();
    let delete_label = if confirm_delete {
        cbx_config::t!("vault.confirm_delete").into_owned()
    } else {
        cbx_config::t!("preview.delete").into_owned()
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
        move |_, w, cx| {
            on_autofill(
                VaultAction::Autofill(entry_id, AutofillAction::FullSequence),
                w,
                cx,
            );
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
                move |_, w, cx| on_edit(VaultAction::EditEntry(entry_id), w, cx),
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
                move |_, w, cx| on_lock(VaultAction::Lock, w, cx),
            ),
            action_dock_secondary_btn(
                "vault-del-btn",
                Some(kit_icon(KitIcon::Trash, spx(s, 13.0), palette.accent_red)),
                &delete_label,
                true,
                s,
                palette,
                move |_, w, cx| on_delete(VaultAction::DeleteEntry(entry_id), w, cx),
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
                move |_, w, cx| on_edit(VaultAction::EditEntry(entry_id), w, cx),
            );
            let lock_icon_btn = action_dock_icon_btn(
                "vault-lock-btn",
                app_icon(AppIcon::Lock, spx(s, 14.0), palette.text_secondary),
                false,
                None,
                s,
                palette,
                move |_, w, cx| on_lock(VaultAction::Lock, w, cx),
            );
            let del_btn = if confirm_delete {
                action_dock_secondary_btn(
                    "vault-del-btn",
                    Some(kit_icon(KitIcon::Trash, spx(s, 13.0), palette.accent_red)),
                    &delete_label,
                    true,
                    s,
                    palette,
                    move |_, w, cx| on_delete(VaultAction::DeleteEntry(entry_id), w, cx),
                )
            } else {
                action_dock_icon_btn(
                    "vault-del-btn",
                    kit_icon(KitIcon::Trash, spx(s, 14.0), palette.accent_red),
                    true,
                    None,
                    s,
                    palette,
                    move |_, w, cx| on_delete(VaultAction::DeleteEntry(entry_id), w, cx),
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

/// Prebuilt interactive extras rendered inside the credential editor's field column.
struct EditorFieldsExtras {
    pass_header_right: AnyElement,
    pass_input_trailing: AnyElement,
    auto_submit_card: AnyElement,
}

/// Renders the zero-border inline credential creation/editing form with category selector pills,
/// pure-white input blocks inside a cool-gray island, strong password generator, and strength meter.
pub(super) fn render_editor_card(
    state: &VaultUiState,
    password_value: &str,
    ui_scale: f32,
    palette: &ThemePalette,
    on_action: &VaultActionHandler,
) -> AnyElement {
    let s = ui_scale;
    let en = is_english_locale();

    let heading = if state.editing_id.is_some() {
        cbx_config::t!("vault.edit_encrypted_title").into_owned()
    } else {
        cbx_config::t!("vault.new_encrypted_title").into_owned()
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

    let category_pills = render_editor_category_pills(state, s, palette, on_action);
    let extras = EditorFieldsExtras {
        pass_header_right: render_editor_password_header(
            strength_color,
            strength_caption,
            s,
            palette,
            on_action,
        ),
        pass_input_trailing: render_editor_password_trailing(
            state.reveal_editor_password,
            s,
            palette,
            on_action,
        ),
        auto_submit_card: render_editor_auto_submit_card(
            state.editor_auto_submit,
            s,
            palette,
            on_action,
        ),
    };
    let fields_body =
        render_editor_fields_body(state, extras, strength_segs, strength_color, s, palette);
    let footer = render_editor_footer(s, palette, on_action);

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
                        .child(fields_body),
                ),
        )
        .child(footer)
        .into_any_element()
}

fn render_editor_category_pills(
    state: &VaultUiState,
    s: f32,
    palette: &ThemePalette,
    on_set_cat: &VaultActionHandler,
) -> AnyElement {
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(spx(s, 4.0)))
        .children(VaultCategory::ALL.iter().copied().map(|cat| {
            let active = state.editor_category == cat;
            let cb = Rc::clone(on_set_cat);
            let label = cbx_config::t!(cat.i18n_key()).into_owned();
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
                .on_mouse_down(MouseButton::Left, |_, _, _| {
                    reset_blind_drag_click_guard();
                })
                .on_click(move |_, w, cx| {
                    if !was_blind_drag_consumed() {
                        cb(VaultAction::SetEditorCategory(cat), w, cx);
                    }
                })
                .child(label)
        }))
        .into_any_element()
}

fn render_editor_password_header(
    strength_color: Hsla,
    strength_caption: String,
    s: f32,
    palette: &ThemePalette,
    on_gen: &VaultActionHandler,
) -> AnyElement {
    let on_gen = Rc::clone(on_gen);
    div()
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
                .on_mouse_down(MouseButton::Left, |_, _, _| {
                    reset_blind_drag_click_guard();
                })
                .on_click(move |_, w, cx| {
                    if !was_blind_drag_consumed() {
                        on_gen(VaultAction::GeneratePassword, w, cx);
                    }
                })
                .child(cbx_config::t!("vault.generate_strong_short").into_owned()),
        )
        .into_any_element()
}

fn render_editor_password_trailing(
    reveal_password: bool,
    s: f32,
    palette: &ThemePalette,
    on_mask: &VaultActionHandler,
) -> AnyElement {
    let on_mask = Rc::clone(on_mask);
    let eye_icon = if reveal_password {
        KitIcon::EyeOff
    } else {
        KitIcon::Eye
    };
    div()
        .id("vault-editor-toggle-mask")
        .cursor_pointer()
        .flex_shrink_0()
        .size(px(spx(s, 20.0)))
        .rounded(px(spx(s, 5.0)))
        .hover(|st| st.bg(palette.bg_control_secondary))
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(MouseButton::Left, |_, _, _| {
            reset_blind_drag_click_guard();
        })
        .on_click(move |_, w, cx| {
            if !was_blind_drag_consumed() {
                on_mask(VaultAction::ToggleEditorPassMask, w, cx);
            }
        })
        .child(kit_icon(eye_icon, spx(s, 12.5), palette.text_muted))
        .into_any_element()
}

fn render_editor_auto_submit_card(
    auto_submit: bool,
    s: f32,
    palette: &ThemePalette,
    on_toggle_submit: &VaultActionHandler,
) -> AnyElement {
    let on_toggle_submit = Rc::clone(on_toggle_submit);
    div()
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
        .on_mouse_down(MouseButton::Left, |_, _, _| {
            reset_blind_drag_click_guard();
        })
        .on_click(move |_, w, cx| {
            if !was_blind_drag_consumed() {
                on_toggle_submit(VaultAction::ToggleEditorSubmit, w, cx);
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
                .child(cbx_config::t!("vault.auto_submit_label").into_owned()),
        )
        .child(scaled_toggle_track(auto_submit, s, palette))
        .into_any_element()
}

fn render_editor_fields_body(
    state: &VaultUiState,
    extras: EditorFieldsExtras,
    strength_segs: u8,
    strength_color: Hsla,
    s: f32,
    palette: &ThemePalette,
) -> AnyElement {
    let Some(inputs) = state.inputs() else {
        return div().into_any_element();
    };
    let EditorFieldsExtras {
        pass_header_right,
        pass_input_trailing,
        auto_submit_card,
    } = extras;
    let en = is_english_locale();
    let title_label = cbx_config::t!("vault.title_label").into_owned();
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
    let url_label = cbx_config::t!("vault.url_label").into_owned();
    let totp_label = cbx_config::t!("vault.totp_secret_label").into_owned();
    let note_label = cbx_config::t!("vault.note_card_label").into_owned();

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
            &inputs.title_input,
            false,
            None,
            None,
            s,
            palette,
        ))
        .child(render_editor_field_block(
            "username",
            &user_label,
            &inputs.user_input,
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
                    &inputs.pass_input,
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
            &inputs.url_input,
            true,
            None,
            None,
            s,
            palette,
        ))
        .child(render_editor_field_block(
            "totp",
            &totp_label,
            &inputs.totp_input,
            true,
            None,
            None,
            s,
            palette,
        ))
        .child(render_editor_field_block(
            "note",
            &note_label,
            &inputs.note_input,
            false,
            None,
            None,
            s,
            palette,
        ))
        .child(auto_submit_card)
        .into_any_element()
}

fn render_editor_footer(
    s: f32,
    palette: &ThemePalette,
    on_action: &VaultActionHandler,
) -> AnyElement {
    let on_save = Rc::clone(on_action);
    let on_cancel = Rc::clone(on_action);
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
                .on_mouse_down(MouseButton::Left, |_, _, _| {
                    reset_blind_drag_click_guard();
                })
                .on_click(move |_, w, cx| {
                    if !was_blind_drag_consumed() {
                        on_cancel(VaultAction::CancelEditor, w, cx);
                    }
                })
                .child(cbx_config::t!("vault.cancel_btn").into_owned()),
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
                .on_mouse_down(MouseButton::Left, |_, _, _| {
                    reset_blind_drag_click_guard();
                })
                .on_click(move |_, w, cx| {
                    if !was_blind_drag_consumed() {
                        on_save(VaultAction::SaveEditor, w, cx);
                    }
                })
                .child(cbx_config::t!("vault.save_encrypted_btn").into_owned()),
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
