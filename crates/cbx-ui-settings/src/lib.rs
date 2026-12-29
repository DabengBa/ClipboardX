#![forbid(unsafe_code)]

//! Borderless nine-page settings center coordinating grouped sidebar navigation, live hotkey
//! capture, theme cross-fading, bilingual switching, and full-island release notes reading.

mod about;
mod app_rules;
mod appearance;
mod ditto_import;
mod general;
mod hotkeys;
mod ocr;
mod ports;
mod privacy;
mod refresh;
mod release_notes;
mod release_notes_md;
#[path = "settings_render.rs"]
mod settings_render;
mod shared;
mod state;
mod storage;
mod storage_location;
mod storage_retention;
mod sync_card;
mod vault;
mod window_sticker;

use std::time::Duration;

use cbx_domain::CapturedHotkeyEvent;
use cbx_domain::InstalledOcrPlugin;
use cbx_domain::{
    AppConfig, LayoutSpec, Locale, PlatformCapabilities, SelfUpdateStrategy, SettingsTab,
};
use cbx_ui_primitives::{
    AppIcon, KitIcon, SettingsTypography, ThemePalette, app_icon, brand_app_icon,
    inter_font_family, kit_icon, reset_blind_drag_click_guard, settings_close_button,
    sync_component_theme, ui_font_family, was_blind_drag_consumed,
};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, FontWeight, Hsla, KeyDownEvent,
    MouseButton, Render, SharedString, Subscription, Window, div, px,
};

pub use self::ports::SettingsViewPorts;
use cbx_ipc::host::{HotkeySlot, StorageBreakdown};
use cbx_ui_core::focus_driver::focus_raw_handle;
use cbx_ui_core::platform_bridge::platform_meta_key_label;

use self::privacy::push_unique_blacklist_app;
use self::shared::{CloseCallback, set_input_placeholder, spx, subscribe_enter_submit};
use self::state::{
    AppearancePageState, HotkeyPageState, PrivacyPageState, StoragePageState, SyncPageState,
    VaultPageState,
};
use self::sync_card::{SyncInputEntities, build_sync_input_entities};

/// Borderless nine-page settings center with a three-group navigation rail and `L1` content island.
pub struct SettingsView {
    pub(crate) ports: SettingsViewPorts,
    pub(crate) on_close: CloseCallback,
    focus_handle: FocusHandle,
    pub active_tab: SettingsTab,
    pub(crate) release_notes_expanded: bool,
    pub(crate) credits_expanded: bool,
    palette: ThemePalette,
    pending_secret_sync: bool,
    privacy: PrivacyPageState,
    hotkeys: HotkeyPageState,
    vault: VaultPageState,
    sync: SyncPageState,
    storage: StoragePageState,
    appearance: AppearancePageState,
    pub(crate) ocr_status: Option<String>,
    pub(crate) feedback_toast: Option<(String, bool)>,
    pub(crate) feedback_toast_epoch: u64,
    pub(crate) cached_ocr_plugins: Vec<InstalledOcrPlugin>,
    pub(crate) cached_capabilities: PlatformCapabilities,
    pub(crate) cached_update_strategy: SelfUpdateStrategy,
    pub(crate) external_editor_input: Entity<InputState>,
    pub(crate) app_rule_input: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for SettingsView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

struct SettingsInputEntities {
    blacklist_input: Entity<InputState>,
    ignore_regex_input: Entity<InputState>,
    ignore_title_input: Entity<InputState>,
    cbx_pass_input: Entity<InputState>,
    vault_old_pass_input: Entity<InputState>,
    vault_new_pass_input: Entity<InputState>,
    surface_hex_input: Entity<InputState>,
    accent_hex_input: Entity<InputState>,
    external_editor_input: Entity<InputState>,
    app_rule_input: Entity<InputState>,
    sync_inputs: SyncInputEntities,
}

/// Creates all settings text input entities and subscribes state from current config.
fn build_settings_input_entities(
    cfg: &AppConfig,
    window: &mut Window,
    cx: &mut Context<'_, SettingsView>,
) -> SettingsInputEntities {
    let make_input = |placeholder: String,
                      initial: Option<&str>,
                      masked: bool,
                      window: &mut Window,
                      cx: &mut Context<'_, SettingsView>| {
        let init_owned = initial.filter(|s| !s.is_empty()).map(str::to_owned);
        cx.new(|cx| {
            let mut st = InputState::new(window, cx)
                .masked(masked)
                .placeholder(placeholder);
            if let Some(val) = init_owned {
                st.set_value(val, window, cx);
            }
            st
        })
    };

    let blacklist_input = make_input(
        cbx_config::t!("settings.vault_privacy.blacklist_placeholder").into_owned(),
        None,
        false,
        window,
        cx,
    );
    let ignore_regex_input = make_input(
        cbx_config::t!("settings.vault_privacy.ignore_regex_placeholder").into_owned(),
        None,
        false,
        window,
        cx,
    );
    let ignore_title_input = make_input(
        cbx_config::t!("settings.vault_privacy.ignore_titles_placeholder").into_owned(),
        None,
        false,
        window,
        cx,
    );
    let cbx_pass_input = make_input(
        cbx_config::t!("settings.storage.cbx_pass_placeholder").into_owned(),
        None,
        true,
        window,
        cx,
    );
    let vault_old_pass_input = make_input(
        cbx_config::t!("settings.vault_privacy.old_pass_placeholder").into_owned(),
        None,
        true,
        window,
        cx,
    );
    let vault_new_pass_input = make_input(
        cbx_config::t!("settings.vault_privacy.new_pass_placeholder").into_owned(),
        None,
        true,
        window,
        cx,
    );
    let surface_hex_input = make_input(
        "#FFFFFF".to_owned(),
        cfg.portable.custom_surface_hex.as_deref(),
        false,
        window,
        cx,
    );
    let accent_hex_input = make_input(
        "#2563EB".to_owned(),
        cfg.portable.custom_accent_hex.as_deref(),
        false,
        window,
        cx,
    );
    let external_editor_input = make_input(
        cbx_config::t!("settings.general.external_editor_placeholder").into_owned(),
        Some(&cfg.local.external_editor_command),
        false,
        window,
        cx,
    );
    let app_rule_input = make_input(
        cbx_config::t!("settings.app_rules.input_placeholder").into_owned(),
        None,
        false,
        window,
        cx,
    );
    let sync_inputs = build_sync_input_entities(cfg, window, cx);
    SettingsInputEntities {
        blacklist_input,
        ignore_regex_input,
        ignore_title_input,
        cbx_pass_input,
        vault_old_pass_input,
        vault_new_pass_input,
        surface_hex_input,
        accent_hex_input,
        external_editor_input,
        app_rule_input,
        sync_inputs,
    }
}

impl SettingsView {
    /// Initializes the nine-page settings center view and binds inline input submission listeners.
    pub fn new(
        ports: SettingsViewPorts,
        on_close: cbx_ui_primitives::CloseCallback,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let cfg = ports.config().snapshot_config();
        let palette = ThemePalette::resolve_for_config(&cfg, window.appearance());
        sync_component_theme(&palette, Some(window), cx);

        let focus_handle = cx.focus_handle();
        let SettingsInputEntities {
            blacklist_input,
            ignore_regex_input,
            ignore_title_input,
            cbx_pass_input,
            vault_old_pass_input,
            vault_new_pass_input,
            surface_hex_input,
            accent_hex_input,
            external_editor_input,
            app_rule_input,
            sync_inputs,
        } = build_settings_input_entities(&cfg, window, cx);

        let sub = subscribe_enter_submit(&blacklist_input, window, cx, |this, state, win, cx| {
            let trimmed = state.read(cx).value().trim().to_owned();
            if !trimmed.is_empty() {
                this.ports.config().update_config(|cfg| {
                    push_unique_blacklist_app(&mut cfg.portable.app_blacklist, trimmed);
                });
                state.update(cx, |s, cx| s.set_value("", win, cx));
                this.privacy.blacklist_adding = false;
                cx.notify();
            }
        });
        let sub_ignore_regex =
            subscribe_enter_submit(&ignore_regex_input, window, cx, |this, _, win, cx| {
                this.submit_ignore_regex_rule(win, cx);
            });
        let sub_ignore_title =
            subscribe_enter_submit(&ignore_title_input, window, cx, |this, _, win, cx| {
                this.submit_ignored_window_title_rule(win, cx);
            });
        let sub_vault_pw =
            subscribe_enter_submit(&vault_new_pass_input, window, cx, |this, _, win, cx| {
                this.submit_vault_passphrase_change(win, cx);
            });
        let sub_surface_hex =
            subscribe_enter_submit(&surface_hex_input, window, cx, |this, _, win, cx| {
                this.apply_surface_hex_input(win, cx);
            });
        let sub_accent_hex =
            subscribe_enter_submit(&accent_hex_input, window, cx, |this, _, win, cx| {
                this.apply_accent_hex_input(win, cx);
            });
        let sub_external_editor = cx.subscribe_in(
            &external_editor_input,
            window,
            |this, state, ev, _win, cx| {
                if matches!(
                    ev,
                    InputEvent::Change | InputEvent::Blur | InputEvent::PressEnter { .. }
                ) && !state.read(cx).is_composing()
                {
                    let val = state.read(cx).value().trim().to_owned();
                    if this
                        .ports
                        .config()
                        .snapshot_config()
                        .local
                        .external_editor_command
                        != val
                    {
                        this.ports
                            .config()
                            .update_config(|c| c.local.external_editor_command = val);
                        cx.notify();
                    }
                }
            },
        );
        let sub_app_rule =
            subscribe_enter_submit(&app_rule_input, window, cx, |this, _, win, cx| {
                this.submit_app_paste_rule(win, cx);
            });

        let cached_capabilities = ports.shell().capabilities();
        let cached_update_strategy = ports.updates().self_update_strategy();
        let running_apps = ports.desktop().list_running_desktop_apps();

        let cached_last_sync_status = ports.sync().load_last_webdav_sync_status();
        let cached_ditto_path = ports.data().default_ditto_db_path();
        Self {
            ports,
            on_close,
            focus_handle,
            active_tab: SettingsTab::GeneralPaste,
            release_notes_expanded: false,
            credits_expanded: false,
            palette,
            pending_secret_sync: false,
            privacy: PrivacyPageState {
                blacklist_input,
                blacklist_adding: false,
                ignore_regex_input,
                ignore_regex_adding: false,
                ignore_regex_error: None,
                ignore_title_input,
                ignore_title_adding: false,
                running_apps,
            },
            hotkeys: HotkeyPageState::new(),
            vault: VaultPageState {
                old_pass_input: vault_old_pass_input,
                new_pass_input: vault_new_pass_input,
                pass_changing: false,
                pass_submitting: false,
                pass_status: None,
                policy_op_gen: 0,
                policy_op_in_flight: false,
                policy_op_task: None,
            },
            sync: SyncPageState {
                endpoint_input: sync_inputs.endpoint,
                username_input: sync_inputs.username,
                remote_dir_input: sync_inputs.remote_dir,
                webdav_pass_input: sync_inputs.webdav_pass,
                e2ee_pass_input: sync_inputs.e2ee_pass,
                in_progress: false,
                busy_action: None,
                activity_guard: None,
                status: None,
                cached_last_status: cached_last_sync_status,
            },
            storage: StoragePageState {
                cbx_pass_input,
                retention_action_status: None,
                status: None,
                cached_total_count: 0,
                cached_usage: StorageBreakdown::default(),
                cached_ditto_path,
                ditto_importing: false,
                ditto_cancel_flag: None,
            },
            appearance: AppearancePageState {
                surface_hex_input,
                accent_hex_input,
                custom_color_error: None,
            },
            ocr_status: None,
            feedback_toast: None,
            feedback_toast_epoch: 0,
            cached_ocr_plugins: Vec::new(),
            cached_capabilities,
            cached_update_strategy,
            external_editor_input,
            app_rule_input,
            _subscriptions: vec![
                sub,
                sub_ignore_regex,
                sub_ignore_title,
                sub_vault_pw,
                sub_surface_hex,
                sub_accent_hex,
                sub_external_editor,
                sub_app_rule,
            ],
        }
    }

    /// Transfers keyboard focus to the root settings view handle via the focus driver.
    pub fn focus_self(&self, window: &mut Window, cx: &mut App) {
        focus_raw_handle(&self.focus_handle, window, cx);
    }

    /// Displays a transient floating notification pill anchored at the bottom of the Settings
    /// content viewport so action confirmations remain immediately visible regardless of scroll position.
    pub(crate) fn show_feedback_toast(
        &mut self,
        message: impl Into<String>,
        is_error: bool,
        cx: &mut Context<'_, Self>,
    ) {
        self.feedback_toast = Some((message.into(), is_error));
        self.feedback_toast_epoch = self.feedback_toast_epoch.wrapping_add(1);
        let epoch = self.feedback_toast_epoch;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(3600))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.feedback_toast_epoch == epoch {
                    view.feedback_toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Switches the settings center to `tab`, clearing transient inline forms and full-island reader mode.
    pub fn select_tab(&mut self, tab: SettingsTab, cx: &mut Context<'_, Self>) {
        self.sync_external_editor_input(cx);
        let tab_changed = self.active_tab != tab;
        self.active_tab = tab;
        self.release_notes_expanded = false;
        self.credits_expanded = false;
        self.feedback_toast = None;
        self.ocr_status = None;
        self.privacy.clear_transient();
        self.hotkeys.clear_transient();
        self.vault.clear_transient();
        self.sync.clear_transient();
        self.storage.clear_transient();
        self.appearance.clear_transient();
        if tab_changed || tab == SettingsTab::StorageBackup {
            self.pending_secret_sync = true;
        }
        self.refresh_tab_metrics(tab);
        cx.notify();
    }

    fn sync_sensitive_inputs_for_tab(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if !self.pending_secret_sync {
            return;
        }
        self.pending_secret_sync = false;
        if self.active_tab != SettingsTab::StorageBackup {
            self.sync.clear_secrets(window, cx);
            self.storage.clear_secrets(window, cx);
        }
        if self.active_tab != SettingsTab::AccountVault {
            self.vault.clear_secrets(window, cx);
        }
    }

    /// Wipes every resident password input before closing the settings view.
    pub(crate) fn close_settings(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.sync.clear_secrets(window, cx);
        self.storage.clear_secrets(window, cx);
        self.vault.clear_secrets(window, cx);
        self.pending_secret_sync = false;
        (self.on_close)(window, cx);
    }

    /// Switches directly into the full-island Markdown release notes reader on the About page.
    pub fn open_release_notes_expanded(&mut self, cx: &mut Context<'_, Self>) {
        self.select_tab(SettingsTab::AboutUpdates, cx);
        self.release_notes_expanded = true;
        cx.notify();
    }

    /// Updates the rendered theme palette smoothly during theme cross-fade animations.
    pub fn set_animated_palette(&mut self, palette: ThemePalette, cx: &mut Context<'_, Self>) {
        self.palette = palette;
        cx.notify();
    }

    /// Synchronizes input placeholder texts after an interactive UI locale change.
    pub fn refresh_locale_placeholders(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        for (input, text) in [
            (
                &self.privacy.blacklist_input,
                cbx_config::t!("settings.vault_privacy.blacklist_placeholder").into_owned(),
            ),
            (
                &self.privacy.ignore_regex_input,
                cbx_config::t!("settings.vault_privacy.ignore_regex_placeholder").into_owned(),
            ),
            (
                &self.privacy.ignore_title_input,
                cbx_config::t!("settings.vault_privacy.ignore_titles_placeholder").into_owned(),
            ),
            (
                &self.storage.cbx_pass_input,
                cbx_config::t!("settings.storage.cbx_pass_placeholder").into_owned(),
            ),
            (
                &self.vault.old_pass_input,
                cbx_config::t!("settings.vault_privacy.old_pass_placeholder").into_owned(),
            ),
            (
                &self.vault.new_pass_input,
                cbx_config::t!("settings.vault_privacy.new_pass_placeholder").into_owned(),
            ),
            (
                &self.external_editor_input,
                cbx_config::t!("settings.general.external_editor_placeholder").into_owned(),
            ),
            (
                &self.app_rule_input,
                cbx_config::t!("settings.app_rules.input_placeholder").into_owned(),
            ),
        ] {
            set_input_placeholder(input, text, window, cx);
        }
        self.refresh_sync_locale_placeholders(window, cx);
        cx.notify();
    }

    pub(crate) fn sync_external_editor_input(&self, cx: &App) {
        if self.external_editor_input.read(cx).is_composing() {
            return;
        }
        let val = self
            .external_editor_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        if self
            .ports
            .config()
            .snapshot_config()
            .local
            .external_editor_command
            != val
        {
            self.ports
                .config()
                .update_config(|c| c.local.external_editor_command = val);
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_focus_external_editor_input(&self, window: &mut Window, cx: &mut App) {
        cbx_ui_core::focus_driver::focus_text_input(&self.external_editor_input, None, window, cx);
    }

    /// Single source of truth listing every text input inside the settings center.
    fn all_inputs(&self) -> [&Entity<InputState>; 15] {
        [
            &self.privacy.blacklist_input,
            &self.privacy.ignore_regex_input,
            &self.privacy.ignore_title_input,
            &self.vault.old_pass_input,
            &self.vault.new_pass_input,
            &self.sync.endpoint_input,
            &self.sync.username_input,
            &self.sync.remote_dir_input,
            &self.sync.webdav_pass_input,
            &self.sync.e2ee_pass_input,
            &self.storage.cbx_pass_input,
            &self.appearance.surface_hex_input,
            &self.appearance.accent_hex_input,
            &self.external_editor_input,
            &self.app_rule_input,
        ]
    }

    fn has_active_ime_composition(&self, cx: &App) -> bool {
        self.all_inputs()
            .into_iter()
            .any(|input| input.read(cx).is_composing())
    }

    pub(crate) fn stop_hotkey_recording(&mut self) {
        self.hotkeys.stop_recording();
    }

    pub(crate) fn begin_hotkey_recording(
        &mut self,
        slot: HotkeySlot,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.hotkeys.error = None;
        if self.hotkeys.recording_hotkey == Some(slot) {
            self.stop_hotkey_recording();
            self.focus_self(window, cx);
            cx.notify();
            return;
        }

        self.stop_hotkey_recording();
        self.hotkeys.recording_hotkey = Some(slot);
        self.focus_self(window, cx);

        if let Some(guard) = self.ports.hotkeys().start_hotkey_capture() {
            self.hotkeys.capture_guard = Some(guard);
            let epoch = self.hotkeys.capture_epoch;
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(20))
                        .await;
                    let keep_running = this
                        .update(cx, |view, cx| {
                            if view.hotkeys.capture_epoch != epoch {
                                return false;
                            }
                            let Some(active_slot) = view.hotkeys.recording_hotkey else {
                                view.stop_hotkey_recording();
                                return false;
                            };
                            if !view.ports.desktop().is_own_process_foreground() {
                                view.stop_hotkey_recording();
                                cx.notify();
                                return false;
                            }
                            let Some(guard) = view.hotkeys.capture_guard.as_ref() else {
                                return false;
                            };
                            let alive = guard.is_alive();
                            if let Some(ev) = hotkeys::poll_capture_event(guard.as_ref()) {
                                view.apply_captured_hotkey_event(active_slot, ev);
                                cx.notify();
                            } else if !alive {
                                view.stop_hotkey_recording();
                                view.hotkeys.error = Some(
                                    cbx_config::t!(
                                        "settings.general.hotkey_err_conflict",
                                        reason = "hotkey capture listener disconnected"
                                    )
                                    .into_owned(),
                                );
                                cx.notify();
                                return false;
                            }
                            view.hotkeys.recording_hotkey.is_some()
                                && view.hotkeys.capture_guard.is_some()
                        })
                        .unwrap_or(false);
                    if !keep_running {
                        break;
                    }
                }
            })
            .detach();
        }

        cx.notify();
    }

    fn apply_captured_hotkey_event(&mut self, slot: HotkeySlot, event: CapturedHotkeyEvent) {
        match event {
            CapturedHotkeyEvent::Cancelled => {
                self.stop_hotkey_recording();
                self.hotkeys.error = None;
            }
            CapturedHotkeyEvent::MissingModifier => {
                self.hotkeys.error = Some(
                    cbx_config::t!("settings.general.hotkey_err_missing_modifier").into_owned(),
                );
            }
            CapturedHotkeyEvent::ReservedBlocked(spec) => {
                self.stop_hotkey_recording();
                self.hotkeys.error = Some(
                    cbx_config::t!("settings.general.hotkey_err_reserved", hotkey = spec)
                        .into_owned(),
                );
            }
            CapturedHotkeyEvent::Unsupported(raw) => {
                self.hotkeys.error = Some(
                    cbx_config::t!("settings.general.hotkey_err_unsupported", key = raw)
                        .into_owned(),
                );
            }
            CapturedHotkeyEvent::Captured(spec) => {
                // Release the capture hook before registering the new runtime hotkey or hook.
                self.stop_hotkey_recording();
                if self.ports.hotkeys().is_reserved_system_hotkey(&spec) {
                    self.hotkeys.error = Some(
                        cbx_config::t!("settings.general.hotkey_err_reserved", hotkey = spec)
                            .into_owned(),
                    );
                    return;
                }
                match self.ports.hotkeys().update_hotkey(slot, spec) {
                    Ok(()) => {
                        self.hotkeys.error = None;
                    }
                    Err(err) => {
                        self.hotkeys.error = Some(
                            cbx_config::t!("settings.general.hotkey_err_conflict", reason = err)
                                .into_owned(),
                        );
                    }
                }
            }
        }
    }

    fn handle_capture_key_down(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        // Recording owns Escape even if another field still holds marked text or the hook stalled.
        if self.hotkeys.recording_hotkey.is_some() && ev.keystroke.key.as_str() == "escape" {
            self.stop_hotkey_recording();
            self.hotkeys.error = None;
            cx.notify();
            cx.stop_propagation();
            return;
        }
        if self.has_active_ime_composition(cx) {
            return;
        }

        if let Some(slot) = self.hotkeys.recording_hotkey {
            if let Some(guard) = self.hotkeys.capture_guard.as_ref() {
                // A running native hook may miss a chord delivered to the focused window.
                // Drain its decision first so reserved keys cannot bypass platform policy.
                if let Some(event) = hotkeys::poll_capture_event(guard.as_ref()) {
                    self.apply_captured_hotkey_event(slot, event);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                if !guard.is_alive() {
                    self.stop_hotkey_recording();
                    self.hotkeys.error = Some(
                        cbx_config::t!(
                            "settings.general.hotkey_err_conflict",
                            reason = "hotkey capture listener disconnected"
                        )
                        .into_owned(),
                    );
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                if ev.is_held {
                    cx.stop_propagation();
                    return;
                }
            }
            let runtime = self.ports.clone();
            let outcome = format_recorded_hotkey(&ev.keystroke, &|spec| {
                runtime.hotkeys().is_valid_hotkey_spec(spec)
            });
            match outcome {
                RecordedHotkeyOutcome::IgnoreModifierOnly => {
                    cx.stop_propagation();
                }
                RecordedHotkeyOutcome::MissingModifier => {
                    self.hotkeys.error = Some(
                        cbx_config::t!("settings.general.hotkey_err_missing_modifier").into_owned(),
                    );
                    cx.notify();
                    cx.stop_propagation();
                }
                RecordedHotkeyOutcome::Unsupported(raw) => {
                    self.hotkeys.error = Some(
                        cbx_config::t!("settings.general.hotkey_err_unsupported", key = raw)
                            .into_owned(),
                    );
                    cx.notify();
                    cx.stop_propagation();
                }
                RecordedHotkeyOutcome::Valid(spec) => {
                    self.apply_captured_hotkey_event(slot, CapturedHotkeyEvent::Captured(spec));
                    cx.notify();
                    cx.stop_propagation();
                }
            }
            return;
        }

        if ev.keystroke.key.as_str() == "escape" {
            let dismissed_inline = if self.privacy.has_open_inline_form() {
                self.privacy.clear_transient();
                true
            } else if self.vault.pass_changing {
                self.vault.pass_changing = false;
                true
            } else if self.active_tab == SettingsTab::AboutUpdates && self.credits_expanded {
                self.credits_expanded = false;
                true
            } else if self.active_tab == SettingsTab::AboutUpdates && self.release_notes_expanded {
                self.release_notes_expanded = false;
                true
            } else {
                false
            };
            if dismissed_inline {
                self.focus_self(window, cx);
                cx.notify();
            } else {
                self.close_settings(window, cx);
            }
            cx.stop_propagation();
        }
    }

    fn render_sidebar(
        &self,
        cfg: &AppConfig,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = cfg.ui_scale_factor();
        let nav_width = cfg.scaled_settings_nav_width();
        let has_update_dot = self.ports.updates().update_status().has_actionable_update();

        div()
            .id("settings-sidebar")
            .w(px(nav_width))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .justify_between()
            .child(self.render_sidebar_top(has_update_dot, s, palette, cx))
            .child(div().id("settings-nav-drag-spacer").flex_1().w_full())
            .child(self.render_sidebar_footer(cfg, s, palette, cx))
            .into_any_element()
    }

    /// Renders the sidebar top stack containing the brand header and navigation groups.
    fn render_sidebar_top(
        &self,
        has_update_dot: bool,
        s: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(spx(s, 9.0)))
            // BrandHeader: Back button (24x24 r=7 bg_recessed) + AppIcon (20x20) + ClipboardX (12.5px Inter Bold)
            .child(self.render_sidebar_brand(s, palette, cx))
            // 3 semantic navigation groups (gap=6 between groups, gap=1.5 within group)
            .child(self.render_sidebar_nav_groups(has_update_dot, s, palette, cx))
            .into_any_element()
    }

    /// Renders the sidebar brand header with back button, app icon, and product name.
    fn render_sidebar_brand(
        &self,
        s: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        div()
            .id("settings-nav-brand-drag")
            .w_full()
            .h(px(spx(s, 24.0)))
            .flex()
            .items_center()
            .gap(px(spx(s, 7.0)))
            .child(
                div()
                    .id("settings-sidebar-back-btn")
                    .cursor_pointer()
                    .size(px(spx(s, 24.0)))
                    .rounded(px(spx(s, 7.0)))
                    .bg(palette.bg_recessed)
                    .hover(|st| st.bg(palette.bg_control_secondary))
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .on_mouse_down(MouseButton::Left, |_, _, _| {
                        reset_blind_drag_click_guard();
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        if !was_blind_drag_consumed() {
                            this.close_settings(window, cx);
                        }
                    }))
                    .child(kit_icon(
                        KitIcon::ChevronLeft,
                        spx(s, 12.0),
                        palette.text_tertiary,
                    )),
            )
            .child(brand_app_icon(spx(s, 20.0)))
            .child(
                div()
                    .font_family(inter_font_family())
                    .text_size(px(spx(s, 12.5)))
                    .line_height(px(spx(s, 15.0)))
                    .font_weight(FontWeight::BOLD)
                    .text_color(palette.text_primary)
                    .truncate()
                    .child("ClipboardX"),
            )
            .into_any_element()
    }

    /// Renders the three semantic navigation groups with active highlight and update dot.
    fn render_sidebar_nav_groups(
        &self,
        has_update_dot: bool,
        s: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(spx(s, 6.0)))
            .children(
                SettingsTab::GROUPS
                    .iter()
                    .enumerate()
                    .map(|(group_idx, group)| {
                        div()
                            .id(SharedString::from(format!(
                                "settings-nav-group-{group_idx}"
                            )))
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(spx(s, 1.5)))
                            .children(group.iter().copied().map(|tab| {
                                let active = self.active_tab == tab;
                                let show_dot = tab == SettingsTab::AboutUpdates && has_update_dot;
                                let icon_color = if active {
                                    palette.accent_blue
                                } else {
                                    palette.text_tertiary
                                };
                                let text_color = if active {
                                    palette.accent_blue
                                } else {
                                    palette.text_secondary
                                };
                                div()
                                    .id(SharedString::from(format!(
                                        "settings-nav-{}",
                                        tab.i18n_key()
                                    )))
                                    .cursor_pointer()
                                    .w_full()
                                    .h(px(spx(s, SettingsTypography::NAV_ITEM_HEIGHT)))
                                    .rounded(px(spx(s, 7.0)))
                                    .bg(if active {
                                        palette.bg_selected
                                    } else {
                                        gpui_kit::transparent_black()
                                    })
                                    .hover(|st| if active { st } else { st.bg(palette.bg_hover) })
                                    .pl(px(spx(s, 9.0)))
                                    .pr(px(spx(s, 8.0)))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(spx(s, 7.0)))
                                    .on_mouse_down(MouseButton::Left, |_, _, _| {
                                        reset_blind_drag_click_guard();
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if !was_blind_drag_consumed()
                                            && (this.active_tab != tab
                                                || this.release_notes_expanded)
                                        {
                                            this.select_tab(tab, cx);
                                        }
                                    }))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .gap(px(spx(s, 7.5)))
                                            .child(render_nav_tab_icon(
                                                tab,
                                                spx(s, 13.0),
                                                icon_color,
                                            ))
                                            .child(
                                                div()
                                                    .text_size(px(spx(
                                                        s,
                                                        SettingsTypography::NAV_ITEM_PX,
                                                    )))
                                                    .line_height(px(spx(
                                                        s,
                                                        SettingsTypography::NAV_ITEM_LH,
                                                    )))
                                                    .font_weight(if active {
                                                        FontWeight::SEMIBOLD
                                                    } else {
                                                        FontWeight::MEDIUM
                                                    })
                                                    .text_color(text_color)
                                                    .truncate()
                                                    .child(
                                                        cbx_config::t!(tab.i18n_key()).into_owned(),
                                                    ),
                                            ),
                                    )
                                    .when(show_dot, |el| {
                                        el.child(
                                            div()
                                                .size(px(spx(s, 5.5)))
                                                .rounded(px(999.0))
                                                .bg(palette.accent_green)
                                                .flex_shrink_0(),
                                        )
                                    })
                            }))
                    }),
            )
            .into_any_element()
    }

    /// Renders the bilingual locale segmented control and auto-save version hint.
    fn render_sidebar_footer(
        &self,
        cfg: &AppConfig,
        s: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let rt_zh = self.ports.clone();
        let rt_en = self.ports.clone();
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(spx(s, 5.5)))
            .child(
                div()
                    .w_full()
                    .h(px(spx(s, 23.0)))
                    .rounded(px(spx(s, 7.0)))
                    .bg(palette.bg_surface)
                    .p(px(spx(s, 2.0)))
                    .flex()
                    .items_center()
                    .gap(px(spx(s, 2.0)))
                    .child(sidebar_locale_seg(
                        "lang-zh",
                        "中文",
                        cfg.portable.locale == Locale::ZhCn,
                        s,
                        palette,
                        cx.listener(move |this, _, win, cx| {
                            rt_zh
                                .config()
                                .update_config(|c| c.portable.locale = Locale::ZhCn);
                            this.refresh_locale_placeholders(win, cx);
                        }),
                    ))
                    .child(sidebar_locale_seg(
                        "lang-en",
                        "EN",
                        cfg.portable.locale == Locale::EnUs,
                        s,
                        palette,
                        cx.listener(move |this, _, win, cx| {
                            rt_en
                                .config()
                                .update_config(|c| c.portable.locale = Locale::EnUs);
                            this.refresh_locale_placeholders(win, cx);
                        }),
                    )),
            )
            .child(
                div()
                    .text_size(px(spx(s, SettingsTypography::HINT_PX)))
                    .line_height(px(spx(s, SettingsTypography::HINT_LH)))
                    .text_color(palette.text_tertiary)
                    .truncate()
                    .child(
                        cbx_config::t!(
                            "settings.nav.auto_saved_hint",
                            version = env!("CARGO_PKG_VERSION")
                        )
                        .into_owned(),
                    ),
            )
            .into_any_element()
    }
}

fn render_nav_tab_icon(tab: SettingsTab, size_px: f32, color: Hsla) -> AnyElement {
    match tab {
        SettingsTab::GeneralPaste => app_icon(AppIcon::Sliders, size_px, color),
        SettingsTab::WindowSticker => kit_icon(KitIcon::WindowMaximize, size_px, color),
        SettingsTab::Hotkeys => app_icon(AppIcon::Key, size_px, color),
        SettingsTab::AppearanceTheme => app_icon(AppIcon::Palette, size_px, color),
        SettingsTab::AccountVault => app_icon(AppIcon::Lock, size_px, color),
        SettingsTab::PrivacyFilter => app_icon(AppIcon::Shield, size_px, color),
        SettingsTab::StorageBackup => app_icon(AppIcon::Database, size_px, color),
        SettingsTab::OcrPlugins => kit_icon(KitIcon::ScanText, size_px, color),
        SettingsTab::AboutUpdates => kit_icon(KitIcon::Info, size_px, color),
    }
}

fn sidebar_locale_seg(
    id: &'static str,
    label: &'static str,
    active: bool,
    ui_scale: f32,
    palette: &ThemePalette,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let shadows = palette.segmented_pill_shadows();
    div()
        .id(id)
        .cursor_pointer()
        .flex_1()
        .h_full()
        .rounded(px(spx(ui_scale, 5.5)))
        .bg(if active {
            palette.bg_subcard
        } else {
            gpui_kit::transparent_black()
        })
        .when(active, |el| el.shadow(shadows))
        .hover(|st| if active { st } else { st.bg(palette.bg_hover) })
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(spx(ui_scale, SettingsTypography::SEGMENT_COMPACT_PX)))
        .line_height(px(spx(ui_scale, SettingsTypography::SEGMENT_COMPACT_LH)))
        .font_weight(if active {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .text_color(if active {
            palette.accent_blue
        } else {
            palette.text_tertiary
        })
        .on_mouse_down(MouseButton::Left, |_, _, _| {
            reset_blind_drag_click_guard();
        })
        .on_click(move |ev, win, cx| {
            if !was_blind_drag_consumed() {
                on_click(ev, win, cx);
            }
        })
        .child(label)
        .into_any_element()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RecordedHotkeyOutcome {
    IgnoreModifierOnly,
    MissingModifier,
    Unsupported(String),
    Valid(String),
}

fn format_recorded_hotkey(
    ks: &gpui_kit::Keystroke,
    is_valid_spec: &dyn Fn(&str) -> bool,
) -> RecordedHotkeyOutcome {
    let raw_key = ks.key.trim();
    let lower = raw_key.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "control"
            | "ctrl"
            | "alt"
            | "option"
            | "shift"
            | "platform"
            | "cmd"
            | "super"
            | "win"
            | "capslock"
    ) {
        return RecordedHotkeyOutcome::IgnoreModifierOnly;
    }

    let is_fn_key = lower.starts_with('f')
        && lower[1..]
            .parse::<u8>()
            .is_ok_and(|n| (1..=12).contains(&n));
    let has_primary_mod = ks.modifiers.control || ks.modifiers.alt || ks.modifiers.platform;
    if !has_primary_mod && !is_fn_key {
        return RecordedHotkeyOutcome::MissingModifier;
    }

    let canonical_key = match lower.as_str() {
        "a" | "b" | "c" | "d" | "e" | "f" | "g" | "h" | "i" | "j" | "k" | "l" | "m" | "n" | "o"
        | "p" | "q" | "r" | "s" | "t" | "u" | "v" | "w" | "x" | "y" | "z" | "0" | "1" | "2"
        | "3" | "4" | "5" | "6" | "7" | "8" | "9" => raw_key.to_ascii_uppercase(),
        _ if is_fn_key => raw_key.to_ascii_uppercase(),
        "space" | " " => "Space".to_owned(),
        "tab" => "Tab".to_owned(),
        "enter" | "return" => "Enter".to_owned(),
        "backspace" => "Backspace".to_owned(),
        "insert" => "Insert".to_owned(),
        "delete" => "Delete".to_owned(),
        "home" => "Home".to_owned(),
        "end" => "End".to_owned(),
        "pageup" => "PageUp".to_owned(),
        "pagedown" => "PageDown".to_owned(),
        "up" => "Up".to_owned(),
        "down" => "Down".to_owned(),
        "left" => "Left".to_owned(),
        "right" => "Right".to_owned(),
        "\\" | "backslash" => "\\".to_owned(),
        "`" | "backquote" => "`".to_owned(),
        "-" | "minus" => "-".to_owned(),
        "=" | "equal" => "=".to_owned(),
        "[" => "[".to_owned(),
        "]" => "]".to_owned(),
        ";" => ";".to_owned(),
        "'" => "'".to_owned(),
        "," => ",".to_owned(),
        "." => ".".to_owned(),
        "/" => "/".to_owned(),
        _ => return RecordedHotkeyOutcome::Unsupported(raw_key.to_owned()),
    };

    let mut parts = Vec::with_capacity(5);
    if ks.modifiers.control {
        parts.push("Ctrl".to_owned());
    }
    if ks.modifiers.alt {
        parts.push("Alt".to_owned());
    }
    if ks.modifiers.shift {
        parts.push("Shift".to_owned());
    }
    if ks.modifiers.platform {
        parts.push(platform_meta_key_label().to_owned());
    }
    parts.push(canonical_key);

    let spec = parts.join("+");
    if is_valid_spec(&spec) {
        RecordedHotkeyOutcome::Valid(spec)
    } else {
        RecordedHotkeyOutcome::Unsupported(raw_key.to_owned())
    }
}

#[cfg(test)]
#[path = "settings_tests.rs"]
mod tests;
