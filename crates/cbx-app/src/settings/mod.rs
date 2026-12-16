//! Borderless nine-page settings center coordinating grouped sidebar navigation, live hotkey
//! capture, theme cross-fading, bilingual switching, and full-island release notes reading.

mod about;
mod app_rules;
mod appearance;
mod general;
mod hotkeys;
mod ocr;
mod privacy;
mod release_notes;
mod shared;
mod storage;
mod storage_location;
mod sync_card;
mod vault;
mod window_sticker;

use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use cbx_engine::detect_default_ditto_db_path;
use cbx_model::{
    AppConfig, LayoutSpec, Locale, PlatformCapabilities, SelfUpdateStrategy, SettingsTab,
};
use cbx_ocr::InstalledOcrPlugin;
use cbx_platform::{
    CapturedHotkeyEvent, HotkeyCaptureSubscription, is_reserved_system_hotkey, parse_hotkey,
};
use cbx_ui_primitives::{
    AppIcon, KitIcon, ThemePalette, app_icon, brand_app_icon, inter_font_family, kit_icon,
    reset_blind_drag_click_guard, settings_close_button, sync_component_theme, ui_font_family,
    was_blind_drag_consumed,
};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, FontWeight, Hsla, KeyDownEvent,
    MouseButton, Render, SharedString, Subscription, Window, div, px,
};

use crate::focus_driver::focus_raw_handle;
use crate::platform_bridge::{platform_meta_key_label, ui_weight_bold};
use crate::runtime::{AppRuntime, HotkeySlot, StorageBreakdown};

use self::privacy::push_unique_blacklist_app;
use self::shared::{CloseCallback, bi, set_input_placeholder, spx, subscribe_enter_submit};
use self::sync_card::build_sync_input_entities;

/// Borderless nine-page settings center with a three-group navigation rail and `L1` content island.
pub struct SettingsView {
    pub(super) runtime: Rc<AppRuntime>,
    pub(super) on_close: CloseCallback,
    focus_handle: FocusHandle,
    pub active_tab: SettingsTab,
    pub(super) release_notes_expanded: bool,
    pub(super) credits_expanded: bool,
    palette: ThemePalette,
    pub(super) blacklist_input: Entity<InputState>,
    pub(super) blacklist_adding: bool,
    pub(super) ignore_regex_input: Entity<InputState>,
    pub(super) ignore_regex_adding: bool,
    pub(super) ignore_regex_error: Option<String>,
    pub(super) ignore_title_input: Entity<InputState>,
    pub(super) ignore_title_adding: bool,
    pub(super) running_apps: Vec<String>,
    pub(super) recording_hotkey: Option<HotkeySlot>,
    hotkey_capture_guard: Option<Box<dyn HotkeyCaptureSubscription>>,
    hotkey_capture_epoch: u64,
    pub(super) hotkey_error: Option<String>,
    pub(super) vault_old_pass_input: Entity<InputState>,
    pub(super) vault_new_pass_input: Entity<InputState>,
    pub(super) vault_pass_changing: bool,
    pub(super) vault_pass_status: Option<(String, bool)>,
    pub(super) cbx_pass_input: Entity<InputState>,
    pub(super) sync_endpoint_input: Entity<InputState>,
    pub(super) sync_username_input: Entity<InputState>,
    pub(super) sync_remote_dir_input: Entity<InputState>,
    pub(super) sync_webdav_pass_input: Entity<InputState>,
    pub(super) sync_e2ee_pass_input: Entity<InputState>,
    pub(super) sync_in_progress: bool,
    pub(super) sync_activity_guard: Option<crate::runtime::ModalDialogGuard>,
    pub(super) sync_status: Option<(String, bool)>,
    pub(super) retention_action_status: Option<(String, bool)>,
    pub(super) storage_status: Option<(String, bool)>,
    pub(super) ocr_status: Option<String>,
    pub(super) feedback_toast: Option<(String, bool)>,
    pub(super) feedback_toast_epoch: u64,
    pub(super) cached_total_count: u64,
    pub(super) cached_storage_usage: StorageBreakdown,
    pub(super) cached_ditto_path: Option<PathBuf>,
    pub(super) ditto_importing: bool,
    pub(super) cached_ocr_plugins: Vec<InstalledOcrPlugin>,
    pub(super) cached_capabilities: PlatformCapabilities,
    pub(super) cached_update_strategy: SelfUpdateStrategy,
    pub(super) surface_hex_input: Entity<InputState>,
    pub(super) accent_hex_input: Entity<InputState>,
    pub(super) external_editor_input: Entity<InputState>,
    pub(super) app_rule_input: Entity<InputState>,
    pub(super) custom_color_error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for SettingsView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SettingsView {
    /// Initializes the nine-page settings center view and binds inline input submission listeners.
    pub fn new(
        runtime: Rc<AppRuntime>,
        on_close: cbx_ui_primitives::CloseCallback,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let cfg = runtime.snapshot_config();
        let palette = ThemePalette::resolve_for_config(&cfg, window.appearance());
        sync_component_theme(&palette, Some(window), cx);

        let focus_handle = cx.focus_handle();
        let make_input = |placeholder: String,
                          initial: Option<&str>,
                          masked: bool,
                          window: &mut Window,
                          cx: &mut Context<'_, Self>| {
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
            crate::t!("settings.vault_privacy.blacklist_placeholder").into_owned(),
            None,
            false,
            window,
            cx,
        );
        let ignore_regex_input = make_input(
            crate::t!("settings.vault_privacy.ignore_regex_placeholder").into_owned(),
            None,
            false,
            window,
            cx,
        );
        let ignore_title_input = make_input(
            crate::t!("settings.vault_privacy.ignore_titles_placeholder").into_owned(),
            None,
            false,
            window,
            cx,
        );
        let cbx_pass_input = make_input(
            crate::t!("settings.storage.cbx_pass_placeholder").into_owned(),
            None,
            true,
            window,
            cx,
        );
        let vault_old_pass_input = make_input(
            bi(
                cfg.locale,
                "输入当前主密码...",
                "Enter current master passphrase...",
            )
            .to_owned(),
            None,
            true,
            window,
            cx,
        );
        let vault_new_pass_input = make_input(
            bi(
                cfg.locale,
                "输入新主密码（至少 4 位）...",
                "Enter new master passphrase (min 4 chars)...",
            )
            .to_owned(),
            None,
            true,
            window,
            cx,
        );
        let surface_hex_input = make_input(
            "#FFFFFF".to_owned(),
            cfg.custom_surface_hex.as_deref(),
            false,
            window,
            cx,
        );
        let accent_hex_input = make_input(
            "#2563EB".to_owned(),
            cfg.custom_accent_hex.as_deref(),
            false,
            window,
            cx,
        );
        let external_editor_input = make_input(
            crate::t!("settings.general.external_editor_placeholder").into_owned(),
            Some(&cfg.external_editor_command),
            false,
            window,
            cx,
        );
        let app_rule_input = make_input(
            crate::t!("settings.app_rules.input_placeholder").into_owned(),
            None,
            false,
            window,
            cx,
        );
        let sync_inputs = build_sync_input_entities(&runtime, &cfg, window, cx);

        let sub = subscribe_enter_submit(&blacklist_input, window, cx, |this, state, win, cx| {
            let trimmed = state.read(cx).value().trim().to_owned();
            if !trimmed.is_empty() {
                this.runtime.update_config(|cfg| {
                    push_unique_blacklist_app(&mut cfg.app_blacklist, trimmed);
                });
                state.update(cx, |s, cx| s.set_value("", win, cx));
                this.blacklist_adding = false;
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
                    if this.runtime.snapshot_config().external_editor_command != val {
                        this.runtime
                            .update_config(|c| c.external_editor_command = val);
                        cx.notify();
                    }
                }
            },
        );
        let sub_app_rule =
            subscribe_enter_submit(&app_rule_input, window, cx, |this, _, win, cx| {
                this.submit_app_paste_rule(win, cx);
            });

        let cached_capabilities = runtime.capabilities();
        let cached_update_strategy = runtime.self_update_strategy();
        let running_apps = runtime.platform.window_focus.list_running_desktop_apps();

        Self {
            runtime,
            on_close,
            focus_handle,
            active_tab: SettingsTab::GeneralPaste,
            release_notes_expanded: false,
            credits_expanded: false,
            palette,
            blacklist_input,
            blacklist_adding: false,
            ignore_regex_input,
            ignore_regex_adding: false,
            ignore_regex_error: None,
            ignore_title_input,
            ignore_title_adding: false,
            running_apps,
            recording_hotkey: None,
            hotkey_capture_guard: None,
            hotkey_capture_epoch: 0,
            hotkey_error: None,
            vault_old_pass_input,
            vault_new_pass_input,
            vault_pass_changing: false,
            vault_pass_status: None,
            cbx_pass_input,
            sync_endpoint_input: sync_inputs.endpoint,
            sync_username_input: sync_inputs.username,
            sync_remote_dir_input: sync_inputs.remote_dir,
            sync_webdav_pass_input: sync_inputs.webdav_pass,
            sync_e2ee_pass_input: sync_inputs.e2ee_pass,
            sync_in_progress: false,
            sync_activity_guard: None,
            sync_status: None,
            retention_action_status: None,
            storage_status: None,
            ocr_status: None,
            feedback_toast: None,
            feedback_toast_epoch: 0,
            cached_total_count: 0,
            cached_storage_usage: StorageBreakdown::default(),
            cached_ditto_path: detect_default_ditto_db_path(),
            ditto_importing: false,
            cached_ocr_plugins: Vec::new(),
            cached_capabilities,
            cached_update_strategy,
            surface_hex_input,
            accent_hex_input,
            external_editor_input,
            app_rule_input,
            custom_color_error: None,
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

    /// Refreshes disk and capability metrics for the currently active tab outside animation frames.
    pub fn refresh_active_tab_metrics(&mut self) {
        self.refresh_tab_metrics(self.active_tab);
    }

    /// Displays a transient floating notification pill anchored at the bottom of the Settings
    /// content viewport so action confirmations remain immediately visible regardless of scroll position.
    pub(super) fn show_feedback_toast(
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
        self.active_tab = tab;
        self.release_notes_expanded = false;
        self.credits_expanded = false;
        self.retention_action_status = None;
        self.storage_status = None;
        self.feedback_toast = None;
        if !self.sync_in_progress {
            self.sync_status = None;
        }
        self.ocr_status = None;
        self.blacklist_adding = false;
        self.ignore_regex_adding = false;
        self.ignore_regex_error = None;
        self.ignore_title_adding = false;
        self.stop_hotkey_recording();
        self.hotkey_error = None;
        self.vault_pass_changing = false;
        self.vault_pass_status = None;
        self.refresh_tab_metrics(tab);
        cx.notify();
    }

    /// Switches directly into the full-island Markdown release notes reader on the About page.
    pub fn open_release_notes_expanded(&mut self, cx: &mut Context<'_, Self>) {
        self.select_tab(SettingsTab::AboutUpdates, cx);
        self.release_notes_expanded = true;
        cx.notify();
    }

    pub(super) fn refresh_tab_metrics(&mut self, tab: SettingsTab) {
        self.cached_capabilities = self.runtime.capabilities();
        match tab {
            SettingsTab::StorageBackup => {
                self.cached_total_count = self.runtime.render_snapshot().total_clip_count;
                self.cached_storage_usage = self.runtime.storage_breakdown();
                self.cached_ditto_path = detect_default_ditto_db_path();
            }
            SettingsTab::OcrPlugins => {
                self.cached_ocr_plugins = self.runtime.list_ocr_plugins();
            }
            SettingsTab::AboutUpdates => {
                self.cached_update_strategy = self.runtime.self_update_strategy();
            }
            SettingsTab::GeneralPaste | SettingsTab::PrivacyFilter => {
                self.running_apps = self
                    .runtime
                    .platform
                    .window_focus
                    .list_running_desktop_apps();
            }
            SettingsTab::WindowSticker
            | SettingsTab::Hotkeys
            | SettingsTab::AppearanceTheme
            | SettingsTab::AccountVault => {}
        }
    }

    /// Updates the rendered theme palette smoothly during theme cross-fade animations.
    pub fn set_animated_palette(&mut self, palette: ThemePalette, cx: &mut Context<'_, Self>) {
        self.palette = palette;
        cx.notify();
    }

    /// Synchronizes input placeholder texts after an interactive UI locale change.
    pub fn refresh_locale_placeholders(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let locale = self.runtime.snapshot_config().locale;
        for (input, text) in [
            (
                &self.blacklist_input,
                crate::t!("settings.vault_privacy.blacklist_placeholder").into_owned(),
            ),
            (
                &self.ignore_regex_input,
                crate::t!("settings.vault_privacy.ignore_regex_placeholder").into_owned(),
            ),
            (
                &self.ignore_title_input,
                crate::t!("settings.vault_privacy.ignore_titles_placeholder").into_owned(),
            ),
            (
                &self.cbx_pass_input,
                crate::t!("settings.storage.cbx_pass_placeholder").into_owned(),
            ),
            (
                &self.vault_old_pass_input,
                bi(
                    locale,
                    "输入当前主密码...",
                    "Enter current master passphrase...",
                )
                .to_owned(),
            ),
            (
                &self.vault_new_pass_input,
                bi(
                    locale,
                    "输入新主密码（至少 4 位）...",
                    "Enter new master passphrase (min 4 chars)...",
                )
                .to_owned(),
            ),
            (
                &self.external_editor_input,
                crate::t!("settings.general.external_editor_placeholder").into_owned(),
            ),
            (
                &self.app_rule_input,
                crate::t!("settings.app_rules.input_placeholder").into_owned(),
            ),
        ] {
            set_input_placeholder(input, text, window, cx);
        }
        self.refresh_sync_locale_placeholders(window, cx);
        cx.notify();
    }

    pub(super) fn sync_external_editor_input(&self, cx: &App) {
        if self.external_editor_input.read(cx).is_composing() {
            return;
        }
        let val = self
            .external_editor_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        if self.runtime.snapshot_config().external_editor_command != val {
            self.runtime
                .update_config(|c| c.external_editor_command = val);
        }
    }

    #[cfg(test)]
    pub(crate) fn test_focus_external_editor_input(&self, window: &mut Window, cx: &mut App) {
        crate::focus_driver::focus_text_input(&self.external_editor_input, None, window, cx);
    }

    fn has_active_ime_composition(&self, cx: &App) -> bool {
        [
            &self.blacklist_input,
            &self.ignore_regex_input,
            &self.cbx_pass_input,
            &self.vault_old_pass_input,
            &self.vault_new_pass_input,
            &self.surface_hex_input,
            &self.accent_hex_input,
            &self.external_editor_input,
            &self.app_rule_input,
        ]
        .into_iter()
        .any(|input| input.read(cx).is_composing())
            || self.has_sync_ime_composition(cx)
    }

    pub(super) fn stop_hotkey_recording(&mut self) {
        self.recording_hotkey = None;
        self.hotkey_capture_guard = None;
        self.hotkey_capture_epoch = self.hotkey_capture_epoch.wrapping_add(1);
    }

    pub(super) fn begin_hotkey_recording(
        &mut self,
        slot: HotkeySlot,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.hotkey_error = None;
        if self.recording_hotkey == Some(slot) {
            self.stop_hotkey_recording();
            self.focus_self(window, cx);
            cx.notify();
            return;
        }

        self.stop_hotkey_recording();
        self.recording_hotkey = Some(slot);
        self.focus_self(window, cx);

        if let Some(guard) = self.runtime.start_hotkey_capture() {
            self.hotkey_capture_guard = Some(guard);
            let epoch = self.hotkey_capture_epoch;
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(20))
                        .await;
                    let keep_running = this
                        .update(cx, |view, cx| {
                            if view.hotkey_capture_epoch != epoch {
                                return false;
                            }
                            let Some(active_slot) = view.recording_hotkey else {
                                view.stop_hotkey_recording();
                                return false;
                            };
                            if !view
                                .runtime
                                .platform
                                .window_focus
                                .is_own_process_foreground()
                            {
                                view.stop_hotkey_recording();
                                cx.notify();
                                return false;
                            }
                            let mut captured = None;
                            if let Some(guard) = view.hotkey_capture_guard.as_ref() {
                                while let Some(ev) = guard.try_recv() {
                                    captured = Some(ev);
                                }
                            } else {
                                return false;
                            }
                            if let Some(ev) = captured {
                                view.apply_captured_hotkey_event(active_slot, ev);
                                cx.notify();
                            }
                            view.recording_hotkey.is_some() && view.hotkey_capture_guard.is_some()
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
                self.hotkey_error = None;
            }
            CapturedHotkeyEvent::MissingModifier => {
                self.hotkey_error =
                    Some(crate::t!("settings.general.hotkey_err_missing_modifier").into_owned());
            }
            CapturedHotkeyEvent::ReservedBlocked(spec) => {
                self.stop_hotkey_recording();
                self.hotkey_error = Some(
                    crate::t!("settings.general.hotkey_err_reserved", hotkey = spec).into_owned(),
                );
            }
            CapturedHotkeyEvent::Unsupported(raw) => {
                self.hotkey_error = Some(
                    crate::t!("settings.general.hotkey_err_unsupported", key = raw).into_owned(),
                );
            }
            CapturedHotkeyEvent::Captured(spec) => {
                // Release the capture hook before registering the new runtime hotkey or hook.
                self.stop_hotkey_recording();
                if is_reserved_system_hotkey(&spec) {
                    self.hotkey_error = Some(
                        crate::t!("settings.general.hotkey_err_reserved", hotkey = spec)
                            .into_owned(),
                    );
                    return;
                }
                match self.runtime.update_hotkey(slot, spec) {
                    Ok(()) => {
                        self.hotkey_error = None;
                    }
                    Err(err) => {
                        self.hotkey_error = Some(
                            crate::t!("settings.general.hotkey_err_conflict", reason = err)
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
        if self.has_active_ime_composition(cx) {
            return;
        }

        if let Some(slot) = self.recording_hotkey {
            if self.hotkey_capture_guard.is_some() {
                cx.stop_propagation();
                return;
            }
            let key = ev.keystroke.key.as_str();
            if key == "escape" {
                self.stop_hotkey_recording();
                self.hotkey_error = None;
                cx.notify();
                cx.stop_propagation();
                return;
            }
            match format_recorded_hotkey(&ev.keystroke) {
                RecordedHotkeyOutcome::IgnoreModifierOnly => {
                    cx.stop_propagation();
                }
                RecordedHotkeyOutcome::MissingModifier => {
                    self.hotkey_error = Some(
                        crate::t!("settings.general.hotkey_err_missing_modifier").into_owned(),
                    );
                    cx.notify();
                    cx.stop_propagation();
                }
                RecordedHotkeyOutcome::Unsupported(raw) => {
                    self.hotkey_error = Some(
                        crate::t!("settings.general.hotkey_err_unsupported", key = raw)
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
            let dismissed_inline = if self.blacklist_adding
                || self.ignore_regex_adding
                || self.ignore_title_adding
            {
                self.blacklist_adding = false;
                self.ignore_regex_adding = false;
                self.ignore_regex_error = None;
                self.ignore_title_adding = false;
                true
            } else if self.vault_pass_changing {
                self.vault_pass_changing = false;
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
                (self.on_close)(window, cx);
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
        let bold = ui_weight_bold();
        let has_update_dot = self.runtime.update_status().has_actionable_update();
        let rt_zh = Rc::clone(&self.runtime);
        let rt_en = Rc::clone(&self.runtime);

        div()
            .id("settings-sidebar")
            .w(px(nav_width))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .justify_between()
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(spx(s, 9.0)))
                    // BrandHeader: Back button (24x24 r=7 bg_recessed) + AppIcon (20x20) + ClipboardX (12.5px Inter Bold)
                    .child(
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
                                            (this.on_close)(window, cx);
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
                            ),
                    )
                    // 3 semantic navigation groups (gap=6 between groups, gap=1.5 within group)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(spx(s, 6.0)))
                            .children(SettingsTab::GROUPS.iter().enumerate().map(
                                |(group_idx, group)| {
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
                                            let show_dot =
                                                tab == SettingsTab::AboutUpdates && has_update_dot;
                                            let icon_color = if active {
                                                palette.accent_blue
                                            } else {
                                                palette.text_muted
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
                                                .h(px(spx(s, 26.5)))
                                                .rounded(px(spx(s, 7.0)))
                                                .bg(if active {
                                                    palette.bg_selected
                                                } else {
                                                    gpui_kit::transparent_black()
                                                })
                                                .hover(|st| {
                                                    if active {
                                                        st
                                                    } else {
                                                        st.bg(palette.bg_hover)
                                                    }
                                                })
                                                .pl(px(spx(s, 9.0)))
                                                .pr(px(spx(s, 8.0)))
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .gap(px(spx(s, 7.0)))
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
                                                        .gap(px(spx(s, 7.0)))
                                                        .child(render_nav_tab_icon(
                                                            tab,
                                                            spx(s, 12.5),
                                                            icon_color,
                                                        ))
                                                        .child(
                                                            div()
                                                                .text_size(px(spx(s, 10.5)))
                                                                .line_height(px(spx(s, 13.5)))
                                                                .font_weight(if active {
                                                                    bold
                                                                } else {
                                                                    FontWeight::MEDIUM
                                                                })
                                                                .text_color(text_color)
                                                                .truncate()
                                                                .child(
                                                                    crate::t!(tab.i18n_key())
                                                                        .into_owned(),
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
                                },
                            )),
                    ),
            )
            .child(div().id("settings-nav-drag-spacer").flex_1().w_full())
            // SidebarFooter: bilingual segmented track (168x21 r=7) + version auto-save hint (8.5px)
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(spx(s, 5.0)))
                    .child(
                        div()
                            .w_full()
                            .h(px(spx(s, 21.0)))
                            .rounded(px(spx(s, 7.0)))
                            .bg(palette.bg_surface)
                            .p(px(spx(s, 2.0)))
                            .flex()
                            .items_center()
                            .gap(px(spx(s, 2.0)))
                            .child(sidebar_locale_seg(
                                "lang-zh",
                                "中文",
                                cfg.locale == Locale::ZhCn,
                                s,
                                bold,
                                palette,
                                cx.listener(move |this, _, win, cx| {
                                    rt_zh.update_config(|c| c.locale = Locale::ZhCn);
                                    this.refresh_locale_placeholders(win, cx);
                                }),
                            ))
                            .child(sidebar_locale_seg(
                                "lang-en",
                                "EN",
                                cfg.locale == Locale::EnUs,
                                s,
                                bold,
                                palette,
                                cx.listener(move |this, _, win, cx| {
                                    rt_en.update_config(|c| c.locale = Locale::EnUs);
                                    this.refresh_locale_placeholders(win, cx);
                                }),
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(spx(s, 8.5)))
                            .line_height(px(spx(s, 11.0)))
                            .text_color(palette.text_placeholder)
                            .truncate()
                            .child(
                                crate::t!(
                                    "settings.nav.auto_saved_hint",
                                    version = env!("CARGO_PKG_VERSION")
                                )
                                .into_owned(),
                            ),
                    ),
            )
            .into_any_element()
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        if self.recording_hotkey.is_some() && !window.is_window_active() {
            self.stop_hotkey_recording();
        }
        let palette = self.palette.clone();
        let cfg = self.runtime.snapshot_config();
        let s = cfg.ui_scale_factor();
        let bold = ui_weight_bold();

        let sidebar = self.render_sidebar(&cfg, &palette, cx);

        let right_island: AnyElement =
            if self.active_tab == SettingsTab::AboutUpdates && self.release_notes_expanded {
                self.render_full_island_release_notes(&cfg, &palette, cx)
            } else if self.active_tab == SettingsTab::AboutUpdates && self.credits_expanded {
                self.render_full_island_credits(&cfg, &palette, cx)
            } else {
                let title = crate::t!(self.active_tab.i18n_key()).into_owned();
                let subtitle = crate::t!(self.active_tab.subtitle_i18n_key()).into_owned();
                let content = match self.active_tab {
                    SettingsTab::GeneralPaste => self.render_general(&cfg, &palette, cx),
                    SettingsTab::WindowSticker => self.render_window_sticker(&cfg, &palette, cx),
                    SettingsTab::Hotkeys => self.render_hotkeys(&cfg, &palette, cx),
                    SettingsTab::AppearanceTheme => self.render_appearance(&cfg, &palette, cx),
                    SettingsTab::AccountVault => self.render_account_vault(&cfg, &palette, cx),
                    SettingsTab::PrivacyFilter => self.render_privacy_filter(&cfg, &palette, cx),
                    SettingsTab::StorageBackup => self.render_storage_backup(&cfg, &palette, cx),
                    SettingsTab::OcrPlugins => self.render_ocr_plugins(&cfg, &palette, cx),
                    SettingsTab::AboutUpdates => self.render_about_updates(&cfg, &palette, cx),
                };

                div()
                    .id("settings-content-island")
                    .debug_selector(|| "settings-content-island".to_owned())
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .rounded(px(spx(s, LayoutSpec::RIGHT_SURFACE_RADIUS)))
                    .bg(palette.bg_surface)
                    .pt(px(spx(s, 14.0)))
                    .pb(px(spx(s, 14.0)))
                    .px(px(spx(s, 16.0)))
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
                                    .id("settings-header-drag-title")
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(spx(s, 2.0)))
                                    .child(
                                        div()
                                            .text_size(px(spx(s, 14.0)))
                                            .line_height(px(spx(s, 18.0)))
                                            .font_weight(bold)
                                            .text_color(palette.text_primary)
                                            .truncate()
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(spx(s, 9.5)))
                                            .line_height(px(spx(s, 12.5)))
                                            .text_color(palette.text_muted)
                                            .truncate()
                                            .child(subtitle),
                                    ),
                            )
                            .child(settings_close_button(
                                "settings-back-btn",
                                s,
                                true,
                                &palette,
                                cx.listener(|this, _, window, cx| {
                                    (this.on_close)(window, cx);
                                }),
                            )),
                    )
                    .child(
                        div()
                            .id("settings-content-scroll")
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_y_scroll()
                            .child(div().w_full().child(content)),
                    )
                    .when_some(self.feedback_toast.clone(), |el, (msg, is_err)| {
                        let (pill_bg, pill_fg, icon_el) = if is_err {
                            (
                                palette.accent_red_soft,
                                palette.accent_red,
                                kit_icon(KitIcon::CircleAlert, spx(s, 12.5), palette.accent_red),
                            )
                        } else {
                            (
                                palette.accent_green_soft,
                                palette.accent_green_ink,
                                kit_icon(KitIcon::Check, spx(s, 12.5), palette.accent_green),
                            )
                        };
                        el.child(
                            div()
                                .id("settings-feedback-toast")
                                .debug_selector(|| "settings-feedback-toast".to_owned())
                                .occlude()
                                .cursor_pointer()
                                .absolute()
                                .bottom(px(spx(s, 12.0)))
                                .left(px(spx(s, 16.0)))
                                .right(px(spx(s, 16.0)))
                                .rounded(px(spx(s, 9.0)))
                                .bg(pill_bg)
                                .shadow(palette.modal_menu_shadows())
                                .py(px(spx(s, 7.0)))
                                .px(px(spx(s, 11.0)))
                                .flex()
                                .items_center()
                                .gap(px(spx(s, 7.0)))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    reset_blind_drag_click_guard();
                                    cx.stop_propagation();
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if !was_blind_drag_consumed() {
                                        this.feedback_toast = None;
                                        cx.notify();
                                    }
                                }))
                                .child(div().flex_shrink_0().child(icon_el))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(spx(s, 9.8)))
                                        .line_height(px(spx(s, 13.5)))
                                        .font_weight(bold)
                                        .text_color(pill_fg)
                                        .truncate()
                                        .child(msg),
                                ),
                        )
                    })
                    .into_any_element()
            };

        div()
            .id("settings-root")
            .track_focus(&self.focus_handle)
            .capture_key_down(cx.listener(Self::handle_capture_key_down))
            .size_full()
            .rounded(px(LayoutSpec::WINDOW_RADIUS))
            .bg(palette.bg_window)
            .font_family(ui_font_family())
            .text_color(palette.text_primary)
            .p(px(spx(s, 12.0)))
            .flex()
            .gap(px(spx(s, 12.0)))
            .overflow_hidden()
            .child(sidebar)
            .child(right_island)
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
    bold_weight: FontWeight,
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
        .text_size(px(spx(ui_scale, 9.2)))
        .line_height(px(spx(ui_scale, 11.5)))
        .font_weight(if active {
            bold_weight
        } else {
            FontWeight::MEDIUM
        })
        .text_color(if active {
            palette.accent_blue
        } else {
            palette.text_muted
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

fn format_recorded_hotkey(ks: &gpui_kit::Keystroke) -> RecordedHotkeyOutcome {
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
    if parse_hotkey(&spec).is_ok() {
        RecordedHotkeyOutcome::Valid(spec)
    } else {
        RecordedHotkeyOutcome::Unsupported(raw_key.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_recorder_rejects_bare_letters_and_normalizes_valid_combos() {
        let bare = gpui_kit::Keystroke {
            modifiers: gpui_kit::Modifiers::default(),
            key: "v".to_owned(),
            key_char: Some("v".to_owned()),
        };
        assert_eq!(
            format_recorded_hotkey(&bare),
            RecordedHotkeyOutcome::MissingModifier
        );

        let mod_only = gpui_kit::Keystroke {
            modifiers: gpui_kit::Modifiers {
                control: true,
                ..Default::default()
            },
            key: "control".to_owned(),
            key_char: None,
        };
        assert_eq!(
            format_recorded_hotkey(&mod_only),
            RecordedHotkeyOutcome::IgnoreModifierOnly
        );

        let combo = gpui_kit::Keystroke {
            modifiers: gpui_kit::Modifiers {
                control: true,
                shift: true,
                ..Default::default()
            },
            key: "\\".to_owned(),
            key_char: None,
        };
        assert_eq!(
            format_recorded_hotkey(&combo),
            RecordedHotkeyOutcome::Valid("Ctrl+Shift+\\".to_owned())
        );

        let fn_key = gpui_kit::Keystroke {
            modifiers: gpui_kit::Modifiers::default(),
            key: "f9".to_owned(),
            key_char: None,
        };
        assert_eq!(
            format_recorded_hotkey(&fn_key),
            RecordedHotkeyOutcome::Valid("F9".to_owned())
        );

        let unsupported = gpui_kit::Keystroke {
            modifiers: gpui_kit::Modifiers {
                alt: true,
                ..Default::default()
            },
            key: "media_play".to_owned(),
            key_char: None,
        };
        assert_eq!(
            format_recorded_hotkey(&unsupported),
            RecordedHotkeyOutcome::Unsupported("media_play".to_owned())
        );
    }
}
