#![forbid(unsafe_code)]

//! Account vault UI state, hot/cold credential view contracts, password strength evaluation,
//! and right-pane routing across lock, editor, empty, and detail surfaces.

mod detail_editor;
mod list_pane;
mod unlock_panel;

use std::rc::Rc;

use cbx_content::generate_strong_password;
use cbx_domain::AutofillAction;
use cbx_domain::{
    LayoutSpec, TotpSnapshot, VaultCategory, VaultEntryDraft, VaultEntryId, VaultFilterTab,
    VaultRowMeta, VaultSecretDetail, VaultUnlockPolicy,
};
use cbx_ui_primitives::{AppIcon, ThemePalette, app_icon, spx};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, Entity, Subscription, Window, div, px};

use cbx_ui_core::focus_driver::focus_text_input;
use cbx_ui_core::platform_bridge::ui_weight_bold;

use self::detail_editor::{DetailCardProps, render_editor_card, render_entry_detail_card};
use self::unlock_panel::{LockedCardProps, render_locked_card};

pub use self::list_pane::{VaultRowRenderSpec, render_vault_category_tabs, render_vault_list_row};

/// Local UI state managing vault unlock prompts, inline credential editor fields,
/// category selection, and password masking visibility.
pub struct VaultUiState {
    inputs: Option<Box<VaultInputs>>,
    pub editor_open: bool,
    pub editing_id: Option<VaultEntryId>,
    pub editing_updated_at_ms: Option<i64>,
    pub editor_session_id: u64,
    pub save_in_flight: bool,
    pub delete_in_flight_id: Option<VaultEntryId>,
    pub editor_category: VaultCategory,
    pub active_category_tab: VaultFilterTab,
    pub editor_auto_submit: bool,
    pub editor_error: Option<String>,
    pub unlock_in_flight: bool,
    pub unlock_error: Option<String>,
    pub unlock_key_mismatch: bool,
    pub reveal_password: bool,
    pub reveal_unlock_passphrase: bool,
    pub reveal_editor_password: bool,
    pub confirm_delete_id: Option<VaultEntryId>,
}

pub struct VaultInputs {
    pub passphrase_input: Entity<InputState>,
    pub title_input: Entity<InputState>,
    pub user_input: Entity<InputState>,
    pub pass_input: Entity<InputState>,
    pub url_input: Entity<InputState>,
    pub totp_input: Entity<InputState>,
    pub note_input: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl VaultInputs {
    /// Initializes masked passphrase and credential editor `InputState` entities.
    pub fn new<V: 'static>(
        window: &mut Window,
        cx: &mut Context<'_, V>,
        on_ime: fn(&mut V, &mut Context<'_, V>),
        on_unlock_submit: impl Fn(&mut V, &mut Window, &mut Context<'_, V>) + 'static,
        on_editor_submit: impl Fn(&mut V, &mut Window, &mut Context<'_, V>) + 'static,
    ) -> Self {
        let passphrase_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(cbx_config::t!("vault.passphrase_placeholder").into_owned())
        });
        let title_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(cbx_config::t!("vault.title_label").into_owned())
        });
        let user_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(cbx_config::t!("vault.username_label").into_owned())
        });
        let pass_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(cbx_config::t!("vault.password_label").into_owned())
        });
        let url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(cbx_config::t!("vault.url_placeholder").into_owned())
        });
        let totp_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(cbx_config::t!("vault.totp_secret_placeholder").into_owned())
        });
        let note_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(cbx_config::t!("vault.note_label").into_owned())
        });

        let sub_unlock =
            cx.subscribe_in(&passphrase_input, window, move |view, st, ev, win, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) && !st.read(cx).is_composing() {
                    on_unlock_submit(view, win, cx);
                }
            });

        let editor_cb = Rc::new(on_editor_submit);
        let mut subs = vec![sub_unlock];
        for field in [
            &title_input,
            &user_input,
            &pass_input,
            &url_input,
            &totp_input,
            &note_input,
        ] {
            let cb = Rc::clone(&editor_cb);
            subs.push(
                cx.subscribe_in(field, window, move |view, st, ev, win, cx| {
                    if matches!(ev, InputEvent::PressEnter { .. }) && !st.read(cx).is_composing() {
                        cb(view, win, cx);
                    }
                }),
            );
        }

        for input in [
            &passphrase_input,
            &title_input,
            &user_input,
            &pass_input,
            &url_input,
            &totp_input,
            &note_input,
        ] {
            subs.push(cx.observe(input, move |view, _, cx| on_ime(view, cx)));
        }
        Self {
            passphrase_input,
            title_input,
            user_input,
            pass_input,
            url_input,
            totp_input,
            note_input,
            _subscriptions: subs,
        }
    }
}
impl Default for VaultUiState {
    fn default() -> Self {
        Self {
            inputs: None,
            editor_open: false,
            editing_id: None,
            editing_updated_at_ms: None,
            editor_session_id: 0,
            save_in_flight: false,
            delete_in_flight_id: None,
            editor_category: VaultCategory::Common,
            active_category_tab: VaultFilterTab::All,
            editor_auto_submit: true,
            editor_error: None,
            unlock_in_flight: false,
            unlock_error: None,
            unlock_key_mismatch: false,
            reveal_password: false,
            reveal_unlock_passphrase: false,
            reveal_editor_password: false,
            confirm_delete_id: None,
        }
    }
}
impl VaultUiState {
    pub fn inputs(&self) -> Option<&VaultInputs> {
        self.inputs.as_deref()
    }
    pub fn mount(&mut self, build: impl FnOnce() -> VaultInputs) {
        self.inputs.get_or_insert_with(|| Box::new(build()));
    }

    pub fn clear_passphrase(&self, window: &mut Window, cx: &mut App) {
        if let Some(inputs) = self.inputs() {
            inputs
                .passphrase_input
                .update(cx, |s, cx| s.set_value("", window, cx));
        }
    }

    /// Returns whether any vault input field currently has an active IME preedit composition.
    pub fn has_ime_composition(&self, cx: &App) -> bool {
        let Some(inputs) = &self.inputs else {
            return false;
        };
        [
            &inputs.passphrase_input,
            &inputs.title_input,
            &inputs.user_input,
            &inputs.pass_input,
            &inputs.url_input,
            &inputs.totp_input,
            &inputs.note_input,
        ]
        .into_iter()
        .any(|input| input.read(cx).is_composing())
    }

    /// Resets and opens the inline editor for creating a new vault entry.
    pub fn open_new(&mut self, window: &mut Window, cx: &mut App) {
        let Some(inputs) = &self.inputs else {
            return;
        };
        self.editor_session_id = self.editor_session_id.wrapping_add(1);
        self.save_in_flight = false;
        self.editor_open = true;
        self.editing_id = None;
        self.editing_updated_at_ms = None;
        self.editor_category = default_category_for_tab(self.active_category_tab);
        self.editor_auto_submit = true;
        self.editor_error = None;
        self.confirm_delete_id = None;
        self.reveal_editor_password = false;
        inputs
            .pass_input
            .update(cx, |s, cx| s.set_masked(true, window, cx));
        inputs
            .title_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        inputs
            .user_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        inputs
            .pass_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        inputs
            .url_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        inputs
            .totp_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        inputs
            .note_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        focus_text_input(&inputs.title_input, None, window, cx);
    }

    /// Populates and opens the inline editor from password-free row metadata and an on-demand secret.
    pub fn open_edit(
        &mut self,
        row: &VaultRowMeta,
        secret: &VaultSecretDetail,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(inputs) = &self.inputs else {
            return;
        };
        self.editor_session_id = self.editor_session_id.wrapping_add(1);
        self.save_in_flight = false;
        self.editor_open = true;
        self.editing_id = Some(row.id);
        self.editing_updated_at_ms = Some(row.updated_at_ms);
        self.editor_category = row.category;
        self.editor_auto_submit = row.auto_submit;
        self.editor_error = None;
        self.confirm_delete_id = None;
        self.reveal_editor_password = false;
        let resolved_url = if secret.login_url.is_empty() {
            row.login_url.clone()
        } else {
            secret.login_url.clone()
        };
        inputs
            .pass_input
            .update(cx, |s, cx| s.set_masked(true, window, cx));
        inputs
            .title_input
            .update(cx, |s, cx| s.set_value(row.title.clone(), window, cx));
        inputs
            .user_input
            .update(cx, |s, cx| s.set_value(row.username.clone(), window, cx));
        inputs
            .pass_input
            .update(cx, |s, cx| s.set_value(secret.password.clone(), window, cx));
        inputs
            .url_input
            .update(cx, |s, cx| s.set_value(resolved_url, window, cx));
        inputs.totp_input.update(cx, |s, cx| {
            s.set_value(secret.totp_secret.clone(), window, cx)
        });
        inputs
            .note_input
            .update(cx, |s, cx| s.set_value(row.note.clone(), window, cx));
        focus_text_input(&inputs.title_input, None, window, cx);
    }

    /// Toggles password masking on the vault unlock passphrase input.
    pub fn toggle_passphrase_mask(&mut self, window: &mut Window, cx: &mut App) {
        let Some(inputs) = &self.inputs else {
            return;
        };
        self.reveal_unlock_passphrase = !self.reveal_unlock_passphrase;
        let masked = !self.reveal_unlock_passphrase;
        inputs
            .passphrase_input
            .update(cx, |s, cx| s.set_masked(masked, window, cx));
    }

    /// Toggles password masking on the credential editor password input.
    pub fn toggle_editor_pass_mask(&mut self, window: &mut Window, cx: &mut App) {
        let Some(inputs) = &self.inputs else {
            return;
        };
        self.reveal_editor_password = !self.reveal_editor_password;
        let masked = !self.reveal_editor_password;
        inputs
            .pass_input
            .update(cx, |s, cx| s.set_masked(masked, window, cx));
    }

    /// Fills the editor password input with a newly generated 16-character strong password
    /// and reveals it so the user can verify before saving.
    pub fn fill_generated_password(&mut self, window: &mut Window, cx: &mut App) {
        let Some(inputs) = &self.inputs else {
            return;
        };
        let generated = generate_strong_password(16);
        self.reveal_editor_password = true;
        inputs.pass_input.update(cx, |s, cx| {
            s.set_masked(false, window, cx);
            s.set_value(generated, window, cx);
        });
    }

    /// Retire inactive controls only after pending edits and input composition have settled.
    pub fn retire_inactive_inputs(&mut self, window: &mut Window, cx: &mut App) {
        if self.inputs.is_none()
            || self.editor_open
            || self.save_in_flight
            || self.delete_in_flight_id.is_some()
            || self.unlock_in_flight
            || self.has_ime_composition(cx)
        {
            return;
        }
        self.clear_sensitive_editor(window, cx);
        self.inputs = None;
    }

    /// Clears every sensitive credential editor field (including unlock passphrase, URL, and TOTP
    /// secret) and resets editor/reveal state whenever the vault locks or an edit is cancelled.
    pub fn clear_sensitive_editor(&mut self, window: &mut Window, cx: &mut App) {
        self.editor_session_id = self.editor_session_id.wrapping_add(1);
        self.save_in_flight = false;
        self.delete_in_flight_id = None;
        self.editor_open = false;
        self.editing_id = None;
        self.editing_updated_at_ms = None;
        self.editor_category = VaultCategory::Common;
        self.editor_error = None;
        self.reveal_password = false;
        self.reveal_unlock_passphrase = false;
        self.reveal_editor_password = false;
        self.confirm_delete_id = None;
        let Some(inputs) = &self.inputs else {
            return;
        };
        inputs.passphrase_input.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.set_masked(true, window, cx);
        });
        inputs
            .title_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        inputs
            .user_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        inputs.pass_input.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.set_masked(true, window, cx);
        });
        inputs
            .url_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        inputs
            .totp_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        inputs
            .note_input
            .update(cx, |s, cx| s.set_value("", window, cx));
    }

    /// Reads the current inline credential editor form values into a zeroizing draft.
    pub fn read_draft(&self, cx: &App) -> Option<VaultEntryDraft> {
        let inputs = self.inputs()?;
        Some(VaultEntryDraft {
            title: inputs.title_input.read(cx).value().to_string(),
            username: inputs.user_input.read(cx).value().to_string(),
            password: inputs.pass_input.read(cx).value().to_string(),
            login_url: inputs.url_input.read(cx).value().trim().to_owned(),
            category: self.editor_category,
            totp_secret: inputs.totp_input.read(cx).value().trim().to_owned(),
            note: inputs.note_input.read(cx).value().to_string(),
            auto_submit: self.editor_auto_submit,
        })
    }
}

pub(crate) const fn default_category_for_tab(tab: VaultFilterTab) -> VaultCategory {
    match tab {
        VaultFilterTab::Work => VaultCategory::Work,
        VaultFilterTab::Server => VaultCategory::Server,
        VaultFilterTab::All | VaultFilterTab::Common => VaultCategory::Common,
    }
}

/// Callback type aliases for vault list row interactions and unified pane action dispatch.
pub type VaultEntryActionCb = Rc<dyn Fn(VaultEntryId, &mut App)>;
pub type RowIndexCb = Rc<dyn Fn(usize, &mut App)>;
pub type RowHoverCb = Rc<dyn Fn(usize, bool, &mut App)>;
pub type RowContextMenuCb = Rc<dyn Fn(usize, gpui_kit::Point<gpui_kit::Pixels>, &mut App)>;
pub type VaultFilterTabCb = Rc<dyn Fn(VaultFilterTab, &mut App)>;

/// Single typed action enum emitted by vault lock, detail, and editor surfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultAction {
    UnlockPassphrase,
    UnlockTrusted,
    ResetVault,
    Lock,
    Autofill(VaultEntryId, AutofillAction),
    ToggleReveal,
    ToggleEntrySubmit(VaultEntryId),
    EditEntry(VaultEntryId),
    DeleteEntry(VaultEntryId),
    SaveEditor,
    CancelEditor,
    ToggleEditorSubmit,
    TogglePassphraseMask,
    ToggleEditorPassMask,
    GeneratePassword,
    SetEditorCategory(VaultCategory),
    CopyUsername(VaultEntryId),
    CopyPassword(VaultEntryId),
    CopyTotp(VaultEntryId),
}

/// Shared single-closure dispatcher replacing the former 19-field vault callback bag.
pub type VaultActionHandler = Rc<dyn Fn(VaultAction, &mut Window, &mut App)>;

/// Interaction callbacks wired to each rendered vault list row.
pub struct VaultRowActions {
    pub on_activate: RowIndexCb,
    pub on_hover: RowHoverCb,
    pub on_context_menu: RowContextMenuCb,
    pub on_autofill_inline: Option<Rc<dyn Fn(VaultEntryId, AutofillAction)>>,
    pub on_copy_username_inline: Option<VaultEntryActionCb>,
    pub on_copy_password_inline: Option<VaultEntryActionCb>,
}

/// Bundled password-free metadata, on-demand revealed secret, live TOTP snapshot,
/// and responsive layout metrics for rendering the right vault surface.
pub struct VaultPaneProps<'a> {
    pub vault_unlocked: bool,
    pub vault_initialized: bool,
    pub has_passphrase: bool,
    pub policy: VaultUnlockPolicy,
    pub supports_trusted_keyring: bool,
    pub selected_entry: Option<&'a VaultRowMeta>,
    pub revealed_password: Option<&'a str>,
    pub editor_password_value: &'a str,
    pub active_totp: Option<TotpSnapshot>,
    pub ui_scale: f32,
    pub right_pane_width: f32,
}

/// Deterministic view-mode decision for the right-side vault pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultRightPaneMode {
    Locked,
    Editor,
    Empty,
    Detail,
}

/// Resolves which card the right-side vault pane must render.
///
/// Security invariant: when `vault_unlocked == false`, this always resolves to
/// [`VaultRightPaneMode::Locked`], even if `editor_open` remained `true` across an auto-lock.
pub const fn resolve_vault_right_pane_mode(
    vault_unlocked: bool,
    editor_open: bool,
    has_selected_entry: bool,
) -> VaultRightPaneMode {
    if !vault_unlocked {
        VaultRightPaneMode::Locked
    } else if editor_open {
        VaultRightPaneMode::Editor
    } else if !has_selected_entry {
        VaultRightPaneMode::Empty
    } else {
        VaultRightPaneMode::Detail
    }
}

pub(crate) fn is_english_locale() -> bool {
    !cbx_config::i18n::is_zh_locale()
}

/// Evaluates password strength into `(segments 0..=4, label)` based on length and character diversity.
pub(crate) fn evaluate_password_strength(pw: &str) -> (u8, &'static str) {
    let en = is_english_locale();
    let len = pw.chars().count();
    if len == 0 {
        return (0, if en { "Empty" } else { "未输入" });
    }
    let has_lower = pw.chars().any(|c| c.is_ascii_lowercase());
    let has_upper = pw.chars().any(|c| c.is_ascii_uppercase());
    let has_digit = pw.chars().any(|c| c.is_ascii_digit());
    let has_symbol = pw.chars().any(|c| !c.is_ascii_alphanumeric());
    let classes =
        u8::from(has_lower) + u8::from(has_upper) + u8::from(has_digit) + u8::from(has_symbol);

    let score = if len >= 14 && classes >= 3 {
        4
    } else if len >= 10 && classes >= 3 {
        3
    } else if len >= 8 && classes >= 2 {
        2
    } else {
        1
    };

    let label = match (score, en) {
        (4, false) => "高强度",
        (4, true) => "Strong",
        (3, false) => "较强",
        (3, true) => "Good",
        (2, false) => "一般",
        (2, true) => "Fair",
        (_, false) => "偏弱",
        (_, true) => "Weak",
    };
    (score, label)
}

pub(crate) const fn normalize_ui_scale(raw: f32) -> f32 {
    if raw > 0.1 && raw < 3.0 { raw } else { 1.0 }
}

/// Renders the right-side vault surface (lock prompt first when locked, then editor, empty state, or credential detail).
pub fn render_vault_right_pane(
    props: VaultPaneProps<'_>,
    state: &VaultUiState,
    palette: &ThemePalette,
    on_action: &VaultActionHandler,
) -> AnyElement {
    let ui_scale = normalize_ui_scale(props.ui_scale);
    let locked_props = LockedCardProps {
        vault_initialized: props.vault_initialized,
        has_passphrase: props.has_passphrase,
        policy: props.policy,
        supports_trusted_keyring: props.supports_trusted_keyring,
        ui_scale,
    };

    match resolve_vault_right_pane_mode(
        props.vault_unlocked,
        state.editor_open,
        props.selected_entry.is_some(),
    ) {
        VaultRightPaneMode::Locked => render_locked_card(locked_props, state, palette, on_action),
        VaultRightPaneMode::Editor => render_editor_card(
            state,
            props.editor_password_value,
            ui_scale,
            palette,
            on_action,
        ),
        VaultRightPaneMode::Empty => render_empty_vault_island(ui_scale, palette),
        VaultRightPaneMode::Detail => {
            if let Some(entry) = props.selected_entry {
                let effective_right_w = if props.right_pane_width > 1.0 {
                    props.right_pane_width
                } else {
                    LayoutSpec::RIGHT_PREVIEW_WIDTH * ui_scale
                };
                render_entry_detail_card(
                    DetailCardProps {
                        entry,
                        policy: props.policy,
                        reveal_password: state.reveal_password,
                        revealed_password: props.revealed_password,
                        active_totp: props.active_totp.as_ref(),
                        confirm_delete: state.confirm_delete_id == Some(entry.id),
                        ui_scale,
                        right_pane_width: effective_right_w,
                    },
                    palette,
                    on_action,
                )
            } else {
                render_locked_card(locked_props, state, palette, on_action)
            }
        }
    }
}

fn render_empty_vault_island(ui_scale: f32, palette: &ThemePalette) -> AnyElement {
    div()
        .size_full()
        .rounded(px(spx(ui_scale, LayoutSpec::RIGHT_SURFACE_RADIUS)))
        .bg(palette.bg_surface)
        .p(px(spx(ui_scale, 24.0)))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(spx(ui_scale, 10.0)))
        .child(
            div()
                .size(px(spx(ui_scale, 48.0)))
                .rounded(px(spx(ui_scale, LayoutSpec::MODAL_RADIUS)))
                .bg(palette.accent_blue_soft)
                .flex()
                .items_center()
                .justify_center()
                .child(app_icon(
                    AppIcon::Key,
                    spx(ui_scale, 22.0),
                    palette.accent_blue,
                )),
        )
        .child(
            div()
                .text_size(px(spx(ui_scale, 13.5)))
                .line_height(px(spx(ui_scale, 18.0)))
                .font_weight(ui_weight_bold())
                .text_color(palette.text_primary)
                .child(cbx_config::t!("vault.empty_title").into_owned()),
        )
        .child(
            div()
                .text_size(px(spx(ui_scale, 10.5)))
                .line_height(px(spx(ui_scale, 15.0)))
                .text_color(palette.text_muted)
                .text_center()
                .child(cbx_config::t!("vault.empty_hint").into_owned()),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use cbx_domain::{BadgeTone, resolve_vault_monogram};

    use super::*;

    #[test]
    fn deterministic_monogram_resolves_known_services_and_fallbacks() {
        assert_eq!(
            resolve_vault_monogram("GitHub Enterprise"),
            ("GH".to_owned(), BadgeTone::Ink)
        );
        assert_eq!(
            resolve_vault_monogram("AWS Production"),
            ("AW".to_owned(), BadgeTone::Amber)
        );
        assert_eq!(
            resolve_vault_monogram("Cloudflare Edge"),
            ("CF".to_owned(), BadgeTone::Blue)
        );
        assert_eq!(
            resolve_vault_monogram("Figma Team Org"),
            ("FG".to_owned(), BadgeTone::Purple)
        );
    }

    #[test]
    fn password_strength_ranks_weak_to_strong() {
        assert_eq!(evaluate_password_strength("").0, 0);
        assert_eq!(evaluate_password_strength("12345").0, 1);
        assert_eq!(evaluate_password_strength("Abcd1234").0, 2);
        assert_eq!(evaluate_password_strength("Abcd1234!x").0, 3);
        assert_eq!(evaluate_password_strength("Kp9#vL2m!xR8qW4z").0, 4);
    }

    #[test]
    fn default_category_inherits_active_filter_tab_cleanly() {
        assert_eq!(
            default_category_for_tab(VaultFilterTab::All),
            VaultCategory::Common
        );
        assert_eq!(
            default_category_for_tab(VaultFilterTab::Common),
            VaultCategory::Common
        );
        assert_eq!(
            default_category_for_tab(VaultFilterTab::Work),
            VaultCategory::Work
        );
        assert_eq!(
            default_category_for_tab(VaultFilterTab::Server),
            VaultCategory::Server
        );
    }

    #[test]
    fn locked_vault_always_takes_precedence_over_open_editor() {
        // Security regression guard: even if `editor_open == true` survived across
        // an auto-lock timeout or settings lock, locked state must render the lock card.
        assert_eq!(
            resolve_vault_right_pane_mode(false, true, true),
            VaultRightPaneMode::Locked
        );
        assert_eq!(
            resolve_vault_right_pane_mode(false, true, false),
            VaultRightPaneMode::Locked
        );
        assert_eq!(
            resolve_vault_right_pane_mode(false, false, true),
            VaultRightPaneMode::Locked
        );

        // Unlocked vault routes cleanly to editor, empty, or detail view.
        assert_eq!(
            resolve_vault_right_pane_mode(true, true, true),
            VaultRightPaneMode::Editor
        );
        assert_eq!(
            resolve_vault_right_pane_mode(true, false, false),
            VaultRightPaneMode::Empty
        );
        assert_eq!(
            resolve_vault_right_pane_mode(true, false, true),
            VaultRightPaneMode::Detail
        );
    }
}
