//! Client-side E2EE WebDAV synchronization Bento preference card inside Storage & Backup settings.
//!
//! Persists non-secret endpoint/username/directory settings in `AppConfig` while isolating the
//! WebDAV application password and Argon2id E2EE master passphrase strictly inside
//! host sync credential store. All network probes and incremental push/pull runs
//! execute asynchronously on `cx.background_executor()` off the GPUI UI thread.

use cbx_ipc::host::{SyncService, WebDavSyncRequest};
use std::rc::Rc;

use cbx_domain::{AppConfig, LayoutSpec, SettingsTab, WebDavSyncCadence};
use cbx_ui_core::formatting::format_last_sync_summary;
use cbx_ui_primitives::{
    ThemePalette, reset_blind_drag_click_guard, scaled_toggle_track, was_blind_drag_consumed,
};
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, Entity, FontWeight, MouseButton, Window, div, px};
use zeroize::Zeroizing;

use cbx_ipc::host::UiEvent;

use super::SettingsView;
use super::shared::{
    SegmentClickHandler, SegmentedTrackSpec, SettingsTitleStyle, SettingsTypography, bento_subcard,
    bento_switch_card, card_action_btn, recessed_input_slot, sec_head, segmented_track_bar,
    set_input_placeholder, spx, status_banner, title_subtitle_stack, tone_badge, two_col_row,
};

const DEFAULT_WEBDAV_REMOTE_DIR: &str = "ClipboardX-Sync";
const MIN_E2EE_PASSPHRASE_CHARS: usize = 8;
const MIN_E2EE_PASSPHRASE_BYTES: usize = 8;

/// Distinguishes the active in-flight WebDAV card operation so the user receives immediate,
/// accurate progress feedback without blocking tab switching or window dismissal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SyncBusyAction {
    SavingCredentials,
    TestingConnection,
    SyncingBidirectional,
}

impl SyncBusyAction {
    const fn status_locale_key(self) -> &'static str {
        match self {
            Self::SavingCredentials => "sync.saving_creds_status",
            Self::TestingConnection => "sync.testing_status",
            Self::SyncingBidirectional => "sync.syncing_status",
        }
    }
}

pub(super) struct SyncInputEntities {
    pub(super) endpoint: Entity<InputState>,
    pub(super) username: Entity<InputState>,
    pub(super) remote_dir: Entity<InputState>,
    pub(super) webdav_pass: Entity<InputState>,
    pub(super) e2ee_pass: Entity<InputState>,
}

struct SyncFormValues {
    endpoint_url: String,
    username: String,
    remote_dir: String,
    webdav_password: Zeroizing<String>,
    e2ee_passphrase: Zeroizing<String>,
}

// Only a run using the saved target and saved secrets can update its durable status.
struct SavedSyncTarget {
    endpoint: String,
    username: String,
    directory: String,
}

impl SavedSyncTarget {
    fn matches(&self, cfg: &AppConfig) -> bool {
        let local = &cfg.local;
        let directory = local.webdav_remote_dir.trim();
        self.endpoint == local.webdav_endpoint_url.trim()
            && self.username == local.webdav_username.trim()
            && self.directory
                == if directory.is_empty() {
                    DEFAULT_WEBDAV_REMOTE_DIR
                } else {
                    directory
                }
    }
}

impl SyncFormValues {
    fn saved_target(&self, cfg: &AppConfig) -> Option<SavedSyncTarget> {
        if !self.webdav_password.is_empty() || !self.e2ee_passphrase.is_empty() {
            return None;
        }
        let target = SavedSyncTarget {
            endpoint: self.endpoint_url.clone(),
            username: self.username.clone(),
            directory: self.remote_dir.clone(),
        };
        target.matches(cfg).then_some(target)
    }
}

fn sync_result_message(message: String, temporary: bool) -> String {
    if temporary {
        format!("{} {message}", cbx_config::t!("sync.temporary_notice"))
    } else {
        message
    }
}

fn new_prefilled_input(
    placeholder: String,
    initial: Option<&str>,
    masked: bool,
    window: &mut Window,
    cx: &mut Context<'_, SettingsView>,
) -> Entity<InputState> {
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
}

pub(super) fn build_sync_input_entities(
    cfg: &AppConfig,
    window: &mut Window,
    cx: &mut Context<'_, SettingsView>,
) -> SyncInputEntities {
    // Secret fields are write-only and never populated from saved credentials.
    SyncInputEntities {
        endpoint: new_prefilled_input(
            cbx_config::t!("sync.endpoint_placeholder").into_owned(),
            Some(&cfg.local.webdav_endpoint_url),
            false,
            window,
            cx,
        ),
        username: new_prefilled_input(
            cbx_config::t!("sync.username_placeholder").into_owned(),
            Some(&cfg.local.webdav_username),
            false,
            window,
            cx,
        ),
        remote_dir: new_prefilled_input(
            cbx_config::t!("sync.remote_dir_placeholder").into_owned(),
            Some(&cfg.local.webdav_remote_dir),
            false,
            window,
            cx,
        ),
        webdav_pass: new_prefilled_input(
            cbx_config::t!("sync.password_placeholder").into_owned(),
            None,
            true,
            window,
            cx,
        ),
        e2ee_pass: new_prefilled_input(
            cbx_config::t!("sync.e2ee_pass_placeholder").into_owned(),
            None,
            true,
            window,
            cx,
        ),
    }
}

fn is_valid_e2ee_passphrase(passphrase: &str) -> bool {
    passphrase.len() >= MIN_E2EE_PASSPHRASE_BYTES
        && passphrase.chars().count() >= MIN_E2EE_PASSPHRASE_CHARS
}

fn matches_saved_legacy_e2ee_passphrase(creds_store: &dyn SyncService, passphrase: &str) -> bool {
    creds_store
        .load_credentials()
        .ok()
        .flatten()
        .is_some_and(|(_, saved)| {
            saved.len() >= cbx_domain::MIN_LEGACY_AEAD_PASSPHRASE_BYTES
                && saved.as_slice() == passphrase.as_bytes()
        })
}

/// Optional busy banner and last-run summary rendered at the bottom of the sync card.
struct SyncStatusElements {
    banner: Option<AnyElement>,
    last_summary: Option<AnyElement>,
}

impl SettingsView {
    pub(super) fn refresh_sync_locale_placeholders(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        for (input, key) in [
            (&self.sync.endpoint_input, "sync.endpoint_placeholder"),
            (&self.sync.username_input, "sync.username_placeholder"),
            (&self.sync.remote_dir_input, "sync.remote_dir_placeholder"),
            (&self.sync.webdav_pass_input, "sync.password_placeholder"),
            (&self.sync.e2ee_pass_input, "sync.e2ee_pass_placeholder"),
        ] {
            set_input_placeholder(
                input,
                cbx_config::i18n::translate(key).into_owned(),
                window,
                cx,
            );
        }
    }

    pub(super) fn has_sync_ime_composition(&self, cx: &App) -> bool {
        self.sync
            .inputs()
            .into_iter()
            .any(|input| input.read(cx).is_composing())
    }

    fn read_sync_form_values(&self, cx: &App) -> SyncFormValues {
        let endpoint_url = self.sync.endpoint_input.read(cx).value().trim().to_owned();
        let username = self.sync.username_input.read(cx).value().trim().to_owned();
        let raw_dir = self
            .sync
            .remote_dir_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        let remote_dir = if raw_dir.is_empty() {
            DEFAULT_WEBDAV_REMOTE_DIR.to_owned()
        } else {
            raw_dir
        };
        let webdav_password =
            Zeroizing::new(self.sync.webdav_pass_input.read(cx).value().to_string());
        let e2ee_passphrase =
            Zeroizing::new(self.sync.e2ee_pass_input.read(cx).value().to_string());

        SyncFormValues {
            endpoint_url,
            username,
            remote_dir,
            webdav_password,
            e2ee_passphrase,
        }
    }

    fn begin_sync_action(&mut self, action: SyncBusyAction, cx: &mut Context<'_, Self>) {
        self.sync.in_progress = true;
        self.sync.busy_action = Some(action);
        self.sync.activity_guard = Some(self.ports.sync().enter_sync_operation());
        self.sync.status = None;
        cx.notify();
    }

    fn finish_sync_action(
        &mut self,
        msg: String,
        is_err: bool,
        show_toast: bool,
        cx: &mut Context<'_, Self>,
    ) {
        self.sync.in_progress = false;
        self.sync.busy_action = None;
        self.sync.activity_guard = None;
        self.sync.status = Some((msg.clone(), is_err));
        if show_toast {
            self.show_feedback_toast(msg, is_err, cx);
        }
        cx.notify();
    }

    pub(super) fn save_sync_credentials_action(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.sync.in_progress || self.has_sync_ime_composition(cx) {
            return;
        }
        let vals = self.read_sync_form_values(cx);
        let creds_store = self.ports.sync().sync_service();
        if !is_valid_e2ee_passphrase(&vals.e2ee_passphrase)
            && !matches_saved_legacy_e2ee_passphrase(&*creds_store, &vals.e2ee_passphrase)
        {
            self.sync.status = Some((
                cbx_config::t!("sync.missing_e2ee_pass_err").into_owned(),
                true,
            ));
            cx.notify();
            return;
        }

        self.begin_sync_action(SyncBusyAction::SavingCredentials, cx);
        let (endpoint_url, username, remote_dir) =
            (vals.endpoint_url, vals.username, vals.remote_dir);
        let webdav_pw = vals.webdav_password;
        let e2ee_pw = Zeroizing::new(vals.e2ee_passphrase.as_bytes().to_vec());

        cx.spawn_in(window, async move |this, cx| {
            let request = WebDavSyncRequest {
                endpoint_url: endpoint_url.clone(),
                username: username.clone(),
                password: webdav_pw,
                remote_dir: remote_dir.clone(),
                e2ee_passphrase: e2ee_pw,
            };
            let result = cx
                .background_executor()
                .spawn(async move { creds_store.save_credentials(request) })
                .await;
            let _ = this.update_in(cx, |view, window, cx| match result {
                Ok(()) => {
                    view.sync.clear_secrets(window, cx);
                    view.ports.config().update_config(|cfg| {
                        cfg.local.webdav_endpoint_url = endpoint_url;
                        cfg.local.webdav_username = username;
                        cfg.local.webdav_remote_dir = remote_dir;
                    });
                    view.ports.sync().invalidate_webdav_sync_caches();
                    view.finish_sync_action(
                        cbx_config::t!("sync.creds_saved_ok").into_owned(),
                        false,
                        true,
                        cx,
                    );
                }
                Err(err) => view.finish_sync_action(err.to_string(), true, true, cx),
            });
        })
        .detach();
    }

    fn clear_sync_credentials_action(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.sync.in_progress || self.has_sync_ime_composition(cx) {
            return;
        }
        self.begin_sync_action(SyncBusyAction::SavingCredentials, cx);
        let store = self.ports.sync().sync_service();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { store.clear_credentials() })
                .await;
            let _ = this.update_in(cx, |view, window, cx| match result {
                Ok(()) => {
                    view.sync.clear_secrets(window, cx);
                    view.ports.sync().invalidate_webdav_sync_caches();
                    view.finish_sync_action(
                        cbx_config::t!("sync.creds_cleared_ok").into_owned(),
                        false,
                        true,
                        cx,
                    );
                }
                Err(error) => view.finish_sync_action(error.to_string(), true, true, cx),
            });
        })
        .detach();
    }

    pub fn test_webdav_connection_action(&mut self, cx: &mut Context<'_, Self>) {
        if self.sync.in_progress || self.has_sync_ime_composition(cx) {
            return;
        }
        let vals = self.read_sync_form_values(cx);
        if vals.endpoint_url.is_empty() {
            self.sync.status = Some((
                cbx_config::t!("sync.missing_endpoint_err").into_owned(),
                true,
            ));
            cx.notify();
            return;
        }

        let temporary = vals
            .saved_target(&self.ports.config().snapshot_config())
            .is_none();
        self.begin_sync_action(SyncBusyAction::TestingConnection, cx);
        let creds_store = self.ports.sync().sync_service();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    creds_store.test_webdav_connection(
                        vals.endpoint_url,
                        vals.username,
                        vals.webdav_password,
                        vals.remote_dir,
                    )
                })
                .await;
            let _ = this.update(cx, |view, cx| match result {
                Ok(()) => view.finish_sync_action(
                    sync_result_message(cbx_config::t!("sync.test_ok").into_owned(), temporary),
                    false,
                    true,
                    cx,
                ),
                Err(error) => view.finish_sync_action(error.to_string(), true, true, cx),
            });
        })
        .detach();
    }

    pub(super) fn run_webdav_sync_now_action(&mut self, cx: &mut Context<'_, Self>) {
        if self.sync.in_progress || self.has_sync_ime_composition(cx) {
            return;
        }
        let vals = self.read_sync_form_values(cx);
        if vals.endpoint_url.is_empty() {
            self.sync.status = Some((
                cbx_config::t!("sync.missing_endpoint_err").into_owned(),
                true,
            ));
            cx.notify();
            return;
        }
        let creds_store = self.ports.sync().sync_service();
        if !vals.e2ee_passphrase.is_empty()
            && !is_valid_e2ee_passphrase(&vals.e2ee_passphrase)
            && !matches_saved_legacy_e2ee_passphrase(&*creds_store, &vals.e2ee_passphrase)
        {
            self.sync.status = Some((
                cbx_config::t!("sync.missing_e2ee_pass_err").into_owned(),
                true,
            ));
            cx.notify();
            return;
        }

        let target = vals.saved_target(&self.ports.config().snapshot_config());
        self.begin_sync_action(SyncBusyAction::SyncingBidirectional, cx);
        let e2ee_bytes = Zeroizing::new(vals.e2ee_passphrase.as_bytes().to_vec());
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    creds_store.run_manual_webdav_sync(WebDavSyncRequest {
                        endpoint_url: vals.endpoint_url,
                        username: vals.username,
                        password: vals.webdav_password,
                        remote_dir: vals.remote_dir,
                        e2ee_passphrase: e2ee_bytes,
                    })
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                let saved = target
                    .is_some_and(|target| target.matches(&view.ports.config().snapshot_config()));
                if saved {
                    let record = view
                        .ports
                        .sync()
                        .record_manual_webdav_sync_outcome(result.as_ref().copied());
                    view.sync.cached_last_status = Some(record);
                    view.ports.shell().notify_ui(UiEvent::UpdateStateChanged);
                }
                match result {
                    Ok(report) => {
                        view.refresh_tab_metrics(SettingsTab::StorageBackup);
                        view.ports.shell().notify_ui(UiEvent::HistoryUpdated);
                        let message = if report.is_complete() {
                            cbx_config::t!(
                                "sync.sync_ok",
                                pushed = report.pushed_events,
                                pulled = report.pulled_events
                            )
                        } else {
                            cbx_config::t!(
                                "sync.sync_partial",
                                pushed = report.pushed_events,
                                pulled = report.pulled_events
                            )
                        };
                        view.finish_sync_action(
                            sync_result_message(message.into_owned(), !saved),
                            false,
                            false,
                            cx,
                        );
                    }
                    Err(error) => view.finish_sync_action(error.to_string(), true, false, cx),
                }
            });
        })
        .detach();
    }

    /// Renders the section header and borderless Bento card for client-side E2EE WebDAV sync.
    pub(super) fn render_e2ee_webdav_sync_section(
        &self,
        cfg: &AppConfig,
        ui_scale: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let s = ui_scale;
        let busy = self.sync.in_progress;

        let e2ee_badge = tone_badge(
            "Argon2id + XChaCha20",
            palette.accent_blue_soft,
            palette.accent_blue,
            SettingsTypography::BADGE_PX,
            FontWeight::MEDIUM,
            s,
        )
        .into_any_element();

        let cadence_card = self.render_sync_cadence_card(cfg, s, bold_weight, palette, cx);

        let rt_summon = self.ports.clone();
        let pull_on_summon_card = bento_switch_card(
            "sync-pull-on-summon-toggle",
            &cbx_config::t!("sync.pull_on_summon_label"),
            &cbx_config::t!("sync.pull_on_summon_sub"),
            cfg.local.webdav_pull_on_summon,
            false,
            s,
            palette,
            cx.listener(move |_, _, _, cx| {
                rt_summon.config().update_config(|c| {
                    c.local.webdav_pull_on_summon = !c.local.webdav_pull_on_summon;
                });
                rt_summon.sync().notify_sync_config_changed();
                cx.notify();
            }),
        );

        let status = self.build_sync_status_elements(busy, palette, s);
        let credentials_card = bento_subcard(
            SettingsTypography::CARD_PAD_Y,
            12.0,
            8.0,
            LayoutSpec::SETTINGS_CARD_RADIUS,
            s,
            palette,
        )
        .id("settings-e2ee-webdav-sync-card")
        .debug_selector(|| "settings-e2ee-webdav-sync-card".to_owned())
        .child(self.render_sync_enable_header(cfg, s, palette, cx))
        .child(recessed_input_slot(
            "sync-endpoint-shield",
            &self.sync.endpoint_input,
            27.0,
            SettingsTypography::CONTROL_LABEL_PX,
            true,
            None,
            s,
            palette,
        ))
        .child(two_col_row(
            recessed_input_slot(
                "sync-username-shield",
                &self.sync.username_input,
                27.0,
                SettingsTypography::CONTROL_LABEL_PX,
                false,
                None,
                s,
                palette,
            )
            .into_any_element(),
            recessed_input_slot(
                "sync-remote-dir-shield",
                &self.sync.remote_dir_input,
                27.0,
                SettingsTypography::CONTROL_LABEL_PX,
                true,
                None,
                s,
                palette,
            )
            .into_any_element(),
            7.0,
            s,
        ))
        .child(recessed_input_slot(
            "sync-webdav-pass-shield",
            &self.sync.webdav_pass_input,
            27.0,
            SettingsTypography::CONTROL_LABEL_PX,
            false,
            None,
            s,
            palette,
        ))
        .child(recessed_input_slot(
            "sync-e2ee-pass-shield",
            &self.sync.e2ee_pass_input,
            27.0,
            SettingsTypography::CONTROL_LABEL_PX,
            false,
            Some(e2ee_badge),
            s,
            palette,
        ))
        .child(self.render_sync_action_buttons(busy, bold_weight, s, palette, cx))
        .when_some(status.banner, |el, banner| el.child(banner))
        .when_some(status.last_summary, |el, summary| el.child(summary))
        .into_any_element();

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(spx(s, 8.0)))
            .child(sec_head(
                &cbx_config::t!("sync.section_title"),
                None,
                s,
                palette,
            ))
            .child(credentials_card)
            .child(cadence_card)
            .child(pull_on_summon_card)
            .into_any_element()
    }

    /// Renders the sync cadence selector subcard and its explanatory subtitle.
    fn render_sync_cadence_card(
        &self,
        cfg: &AppConfig,
        s: f32,
        bold_weight: FontWeight,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let rt_cadence = self.ports.clone();
        let cadence_segments: Vec<(String, bool, SegmentClickHandler)> = WebDavSyncCadence::ALL
            .iter()
            .copied()
            .map(|preset| {
                let label = match preset {
                    WebDavSyncCadence::OnDemand => cbx_config::t!("sync.cadence_on_demand"),
                    WebDavSyncCadence::PowerSaver => cbx_config::t!("sync.cadence_power_saver"),
                    WebDavSyncCadence::Realtime => cbx_config::t!("sync.cadence_realtime"),
                }
                .into_owned();
                let rt = rt_cadence.clone();
                let handler: SegmentClickHandler = Rc::new(cx.listener(move |_, _, _, cx| {
                    rt.config()
                        .update_config(|c| c.local.webdav_sync_cadence = preset);
                    rt.sync().notify_sync_config_changed();
                    cx.notify();
                }));
                (label, cfg.local.webdav_sync_cadence == preset, handler)
            })
            .collect();

        let cadence_sub = match cfg.local.webdav_sync_cadence {
            WebDavSyncCadence::OnDemand => cbx_config::t!("sync.cadence_on_demand_sub"),
            WebDavSyncCadence::PowerSaver => cbx_config::t!("sync.cadence_power_saver_sub"),
            WebDavSyncCadence::Realtime => cbx_config::t!("sync.cadence_realtime_sub"),
        }
        .into_owned();

        bento_subcard(
            SettingsTypography::CARD_PAD_Y,
            12.0,
            8.0,
            LayoutSpec::SETTINGS_CARD_RADIUS,
            s,
            palette,
        )
        .id("sync-cadence-card")
        .debug_selector(|| "sync-cadence-card".to_owned())
        .child(title_subtitle_stack(
            cbx_config::t!("sync.cadence_label").into_owned(),
            Some(cadence_sub),
            SettingsTitleStyle::Card,
            false,
            s,
            palette,
        ))
        .child(segmented_track_bar(
            "sync-cadence-seg",
            SegmentedTrackSpec::settings_full_width(s),
            bold_weight,
            cadence_segments,
            palette,
        ))
        .into_any_element()
    }

    /// Renders the credentials card header with title, subtitle, and the enable toggle.
    fn render_sync_enable_header(
        &self,
        cfg: &AppConfig,
        s: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let rt_toggle = self.ports.clone();
        div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(spx(s, 10.0)))
            .child(title_subtitle_stack(
                cbx_config::t!("sync.card_title").into_owned(),
                Some(cbx_config::t!("sync.card_sub").into_owned()),
                SettingsTitleStyle::Card,
                false,
                s,
                palette,
            ))
            .child(
                div()
                    .id("sync-enable-toggle")
                    .debug_selector(|| "sync-enable-toggle".to_owned())
                    .cursor_pointer()
                    .flex_shrink_0()
                    .py(px(spx(s, 2.0)))
                    .flex()
                    .items_center()
                    .gap(px(spx(s, 7.0)))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        reset_blind_drag_click_guard();
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(move |_, _, _, cx| {
                        if !was_blind_drag_consumed() {
                            rt_toggle.config().update_config(|c| {
                                c.local.webdav_sync_enabled = !c.local.webdav_sync_enabled;
                            });
                            rt_toggle.sync().notify_sync_config_changed();
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .text_size(px(spx(s, SettingsTypography::CONTROL_LABEL_PX)))
                            .line_height(px(spx(s, SettingsTypography::CONTROL_LABEL_LH)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text_secondary)
                            .child(cbx_config::t!("sync.enable_label").into_owned()),
                    )
                    .child(scaled_toggle_track(
                        cfg.local.webdav_sync_enabled,
                        s,
                        palette,
                    )),
            )
            .into_any_element()
    }

    /// Renders the save, test connection, and sync-now action button row.
    fn render_sync_action_buttons(
        &self,
        busy: bool,
        bold_weight: FontWeight,
        s: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(spx(s, 7.0)))
            .child(card_action_btn(
                "sync-save-creds-btn",
                &cbx_config::t!("sync.save_creds_btn"),
                27.0,
                10.0,
                SettingsTypography::CONTROL_LABEL_PX,
                palette.bg_control_secondary,
                palette.text_primary,
                FontWeight::MEDIUM,
                busy,
                true,
                s,
                cx.listener(|this, _, window, cx| this.save_sync_credentials_action(window, cx)),
            ))
            .child(card_action_btn(
                "sync-clear-creds-btn",
                &cbx_config::t!("sync.clear_creds_btn"),
                27.0,
                10.0,
                SettingsTypography::CONTROL_LABEL_PX,
                palette.bg_control_secondary,
                palette.text_primary,
                FontWeight::MEDIUM,
                busy,
                true,
                s,
                cx.listener(|this, _, window, cx| this.clear_sync_credentials_action(window, cx)),
            ))
            .child(card_action_btn(
                "sync-test-conn-btn",
                &cbx_config::t!("sync.test_btn"),
                27.0,
                10.0,
                SettingsTypography::CONTROL_LABEL_PX,
                palette.bg_control_secondary,
                palette.text_primary,
                FontWeight::MEDIUM,
                busy,
                true,
                s,
                cx.listener(|this, _, _, cx| this.test_webdav_connection_action(cx)),
            ))
            .child(card_action_btn(
                "sync-run-now-btn",
                &cbx_config::t!("sync.sync_now_btn"),
                27.0,
                10.0,
                SettingsTypography::CONTROL_LABEL_PX,
                palette.accent_blue,
                palette.accent_on_primary,
                bold_weight,
                busy,
                true,
                s,
                cx.listener(|this, _, _, cx| this.run_webdav_sync_now_action(cx)),
            ))
            .into_any_element()
    }

    /// Builds the optional busy/status banner and last-run summary elements for the card.
    fn build_sync_status_elements(
        &self,
        busy: bool,
        palette: &ThemePalette,
        s: f32,
    ) -> SyncStatusElements {
        let banner_data = if busy {
            let key = self
                .sync
                .busy_action
                .unwrap_or(SyncBusyAction::SyncingBidirectional)
                .status_locale_key();
            Some((
                cbx_config::i18n::translate(key).into_owned(),
                palette.accent_blue_soft,
                palette.accent_blue,
            ))
        } else {
            self.sync.status.as_ref().map(|(msg, is_err)| {
                let (bg, fg) = if *is_err {
                    (palette.accent_red_soft, palette.accent_red)
                } else {
                    (palette.accent_green_soft, palette.accent_green_ink)
                };
                (msg.clone(), bg, fg)
            })
        };
        let banner = banner_data.map(|(msg, bg, fg)| {
            status_banner(msg, bg, fg, s, false)
                .id("sync-status-banner")
                .debug_selector(|| "sync-status-banner".to_owned())
                .font_weight(FontWeight::MEDIUM)
                .into_any_element()
        });
        let last_sync_summary = self
            .sync
            .cached_last_status
            .as_ref()
            .map(format_last_sync_summary);
        let last_summary = last_sync_summary.map(|(summary_text, is_err)| {
            let dot_color = if is_err {
                palette.accent_red
            } else {
                palette.accent_green
            };
            div()
                .id("sync-last-run-summary")
                .debug_selector(|| "sync-last-run-summary".to_owned())
                .w_full()
                .pt(px(spx(s, 2.0)))
                .flex()
                .items_center()
                .gap(px(spx(s, 6.0)))
                .child(
                    div()
                        .size(px(spx(s, 6.0)))
                        .rounded_full()
                        .bg(dot_color)
                        .flex_shrink_0(),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(spx(s, SettingsTypography::CARD_SUBTITLE_PX)))
                        .line_height(px(spx(s, SettingsTypography::CARD_SUBTITLE_LH)))
                        .text_color(if is_err {
                            palette.accent_red
                        } else {
                            palette.text_tertiary
                        })
                        .truncate()
                        .child(summary_text),
                )
                .into_any_element()
        });
        SyncStatusElements {
            banner,
            last_summary,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_set_sync_form_inputs(
        &mut self,
        fields: (&str, &str, &str, &str, &str),
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let (endpoint, username, remote_dir, webdav_pass, e2ee_pass) = fields;
        for (entity, val) in [
            (&self.sync.endpoint_input, endpoint),
            (&self.sync.username_input, username),
            (&self.sync.remote_dir_input, remote_dir),
            (&self.sync.webdav_pass_input, webdav_pass),
            (&self.sync.e2ee_pass_input, e2ee_pass),
        ] {
            entity.update(cx, |s, cx| s.set_value(val.to_owned(), window, cx));
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_sync_status(&self) -> Option<(String, bool)> {
        self.sync.status.clone()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_is_sync_in_progress(&self) -> bool {
        self.sync.in_progress
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_sync_prefilled_secrets(&self, cx: &App) -> (String, String) {
        (
            self.sync.webdav_pass_input.read(cx).value().to_string(),
            self.sync.e2ee_pass_input.read(cx).value().to_string(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temporary_secrets_and_target_changes_cannot_publish_saved_sync_status() {
        let mut cfg = AppConfig::default();
        cfg.local.webdav_endpoint_url = "https://dav.example.test/".into();
        cfg.local.webdav_username = "alice".into();
        cfg.local.webdav_remote_dir.clear();
        let mut form = SyncFormValues {
            endpoint_url: cfg.local.webdav_endpoint_url.clone(),
            username: cfg.local.webdav_username.clone(),
            remote_dir: DEFAULT_WEBDAV_REMOTE_DIR.into(),
            webdav_password: Zeroizing::new(String::new()),
            e2ee_passphrase: Zeroizing::new(String::new()),
        };
        let target = form.saved_target(&cfg).expect("saved defaults");
        form.webdav_password.push('x');
        assert!(form.saved_target(&cfg).is_none());
        form.webdav_password.clear();
        form.e2ee_passphrase.push('x');
        assert!(form.saved_target(&cfg).is_none());
        form.e2ee_passphrase.clear();
        for field in 0..3 {
            let mut changed = cfg.clone();
            match field {
                0 => changed.local.webdav_endpoint_url.push('x'),
                1 => changed.local.webdav_username.push('x'),
                _ => changed.local.webdav_remote_dir.push('x'),
            }
            assert!(form.saved_target(&changed).is_none());
            assert!(!target.matches(&changed));
        }
    }

    #[test]
    fn e2ee_passphrase_validator_enforces_minimum_six_chars_and_bytes() {
        assert!(!is_valid_e2ee_passphrase(""));
        assert!(!is_valid_e2ee_passphrase("12345"));
        // Two 3-byte CJK characters equal 6 bytes but only 2 characters -> must reject (< 6 chars).
        assert!(!is_valid_e2ee_passphrase("加密"));
        assert!(is_valid_e2ee_passphrase("12345678"));
        assert!(is_valid_e2ee_passphrase("端到端加密主口令"));
    }
}
