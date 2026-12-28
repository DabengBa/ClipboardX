//! Non-blocking off-UI-thread vault authentication and initialization scheduling for
//! [`HistoryPanel`].
//!
//! Moves auto trusted-device unlock, explicit trusted unlock, passphrase unlock, and vault
//! initialization onto GPUI background executors with single-flight coalescing, operation
//! generation guards, dataset/vault epoch reconciliation, and immediate passphrase zeroization.

use cbx_domain::{FilterTab, VaultAuthOrigin, VaultFailureKind};
use cbx_ipc::host::VaultAsyncAuthOutcome;
use gpui_kit::{Context, Window};
use zeroize::Zeroizing;

use crate::HistoryPanel;

/// Distinguishes concurrent vault authentication triggers for coalescing and priority rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VaultAuthRequestKind {
    AutoTrusted,
    ExplicitTrusted,
    Passphrase,
}

fn format_vault_auth_failure(kind: VaultFailureKind) -> (bool, String) {
    match kind {
        VaultFailureKind::PassphraseTooShort => (
            false,
            cbx_config::t!("vault.passphrase_too_short").to_string(),
        ),
        VaultFailureKind::KeyMismatch => (true, cbx_config::t!("vault.key_mismatch").to_string()),
        VaultFailureKind::WrongPassphrase => {
            (false, cbx_config::t!("vault.wrong_passphrase").to_string())
        }
        VaultFailureKind::Locked => (false, cbx_config::t!("vault.unlock_hint").to_string()),
        VaultFailureKind::Other(reason) => {
            let lowered = reason.to_ascii_lowercase();
            let is_busy = lowered.contains("queue is full")
                || lowered.contains("byte budget exceeded")
                || lowered.contains("queue busy");
            if is_busy {
                let is_zh = cbx_config::i18n::current_locale()
                    .to_ascii_lowercase()
                    .starts_with("zh");
                let msg = if is_zh {
                    "后台队列繁忙，请稍后重试".to_owned()
                } else {
                    "Service is busy, please try again".to_owned()
                };
                (false, msg)
            } else {
                (false, cbx_config::t!("vault.wrong_passphrase").to_string())
            }
        }
    }
}

impl HistoryPanel {
    #[cfg(feature = "perf-probe")]
    pub fn probe_vault_lifetime(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<impl Fn() -> bool + use<>> {
        if self.vault_ui.inputs().is_some() {
            return None;
        }
        self.ensure_vault_inputs(window, cx);
        let i = self.vault_ui.inputs()?;
        let fields = [
            &i.passphrase_input,
            &i.title_input,
            &i.user_input,
            &i.pass_input,
            &i.url_input,
            &i.totp_input,
            &i.note_input,
        ]
        .map(|input| input.downgrade());
        Some(move || fields.iter().all(|field| field.upgrade().is_none()))
    }

    pub(super) fn ensure_vault_inputs(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.vault_ui.mount(|| {
            cbx_ui_vault::VaultInputs::new(
                window,
                cx,
                |panel, cx| panel.sync_ime_composition(cx),
                |panel, window, cx| panel.submit_vault_unlock_passphrase(window, cx),
                |panel, window, cx| panel.save_vault_editor(window, cx),
            )
        });
    }

    /// Cancels any in-flight off-thread vault authentication task and advances the operation
    /// generation so late completions cannot update UI state or caches.
    pub(crate) fn cancel_in_flight_vault_auth(&mut self) {
        self.vault_auth_gen = self.vault_auth_gen.wrapping_add(1);
        self.vault_auth_in_flight = None;
        self.vault_auth_task = None;
        self.vault_ui.unlock_in_flight = false;
    }

    /// Dispatches a silent trusted-device unlock attempt on a background thread when the Accounts
    /// tab is active, locked, and the authoritative lock reason permits automatic unlock,
    /// coalescing duplicate refresh requests while one is in flight.
    pub(crate) fn schedule_auto_trusted_vault_unlock(&mut self, cx: &mut Context<'_, Self>) {
        if !self.ports.vault().supports_trusted_vault_keyring()
            || self.vault_auth_in_flight.is_some()
            || !self.ports.vault().allows_auto_trusted_unlock()
        {
            return;
        }
        let pre_snap = self.ports.query().render_snapshot();
        if pre_snap.vault_unlocked {
            return;
        }
        let captured_ds = pre_snap.dataset_epoch;
        let captured_vault = pre_snap.vault_epoch;
        self.vault_auth_gen = self.vault_auth_gen.wrapping_add(1);
        let op_id = self.vault_auth_gen;
        self.vault_auth_in_flight = Some(VaultAuthRequestKind::AutoTrusted);

        let ticket = self
            .ports
            .vault()
            .begin_vault_auth_ticket(VaultAuthOrigin::AutoTrustedRefresh);
        let auth = self.ports.vault().auth_service();
        self.vault_auth_task = Some(cx.spawn(async move |weak, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move { auth.try_unlock_vault_trusted(ticket) })
                .await;

            let _ = weak.update(cx, |panel, cx| {
                if panel.vault_auth_gen != op_id {
                    return;
                }
                panel.vault_auth_in_flight = None;
                panel.vault_auth_task = None;

                let live_snap = panel.ports.query().render_snapshot();
                if live_snap.dataset_epoch != captured_ds {
                    return;
                }
                if let Ok(VaultAsyncAuthOutcome::Unlocked {
                    dataset_epoch,
                    vault_epoch,
                }) = outcome
                    && live_snap.vault_unlocked
                    && live_snap.dataset_epoch == dataset_epoch
                    && live_snap.vault_epoch == vault_epoch
                    && captured_vault != vault_epoch
                {
                    panel.vault_ui.unlock_error = None;
                    panel.vault_ui.unlock_key_mismatch = false;
                    if panel.active_tab == FilterTab::Accounts {
                        panel.schedule_single_flight_query(cx, false, None, false);
                    }
                    cx.notify();
                }
            });
        }));
    }

    /// Dispatches an explicit user-initiated trusted-device unlock onto a background thread,
    /// coalescing duplicate clicks while preserving immediate UI responsiveness.
    pub(crate) fn schedule_explicit_trusted_vault_unlock(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.ports.vault().supports_trusted_vault_keyring() {
            return;
        }
        if matches!(
            self.vault_auth_in_flight,
            Some(VaultAuthRequestKind::ExplicitTrusted | VaultAuthRequestKind::Passphrase)
        ) {
            return;
        }
        let pre_snap = self.ports.query().render_snapshot();
        if pre_snap.vault_unlocked {
            self.refresh_items(cx);
            return;
        }
        let captured_ds = pre_snap.dataset_epoch;
        self.vault_auth_gen = self.vault_auth_gen.wrapping_add(1);
        let op_id = self.vault_auth_gen;
        self.vault_auth_in_flight = Some(VaultAuthRequestKind::ExplicitTrusted);
        self.vault_ui.unlock_in_flight = true;
        self.vault_ui.unlock_error = None;
        self.vault_ui.unlock_key_mismatch = false;
        cx.notify();

        let ticket = self
            .ports
            .vault()
            .begin_vault_auth_ticket(VaultAuthOrigin::ExplicitTrusted);
        let auth = self.ports.vault().auth_service();
        self.vault_auth_task = Some(cx.spawn_in(window, async move |weak, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move { auth.try_unlock_vault_trusted(ticket) })
                .await;

            let _ = weak.update_in(cx, |panel, window, cx| {
                if panel.vault_auth_gen != op_id {
                    return;
                }
                panel.vault_auth_in_flight = None;
                panel.vault_auth_task = None;
                panel.vault_ui.unlock_in_flight = false;

                let live_snap = panel.ports.query().render_snapshot();
                if live_snap.dataset_epoch != captured_ds {
                    return;
                }

                match outcome {
                    Ok(VaultAsyncAuthOutcome::Unlocked {
                        dataset_epoch,
                        vault_epoch,
                    }) if live_snap.vault_unlocked
                        && live_snap.dataset_epoch == dataset_epoch
                        && live_snap.vault_epoch == vault_epoch =>
                    {
                        panel.vault_ui.unlock_error = None;
                        panel.vault_ui.unlock_key_mismatch = false;
                        panel.focus_for_trigger(
                            cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
                            window,
                            cx,
                        );
                        panel.refresh_items(cx);
                    }
                    Ok(VaultAsyncAuthOutcome::Unlocked { .. })
                    | Ok(VaultAsyncAuthOutcome::SupersededByLock { .. }) => {
                        panel.vault_ui.unlock_key_mismatch = false;
                        panel.vault_ui.unlock_error =
                            Some(cbx_config::t!("vault.unlock_hint").to_string());
                        cx.notify();
                    }
                    Ok(VaultAsyncAuthOutcome::NotUnlocked) => {
                        panel.vault_has_passphrase = live_snap.vault_has_passphrase;
                        if !live_snap.vault_exists {
                            panel.vault_ui.unlock_key_mismatch = false;
                            panel.vault_ui.unlock_error =
                                Some(cbx_config::t!("vault.init_hint").to_string());
                        } else {
                            panel.vault_ui.unlock_key_mismatch = !panel.vault_has_passphrase;
                            panel.vault_ui.unlock_error =
                                Some(if panel.vault_ui.unlock_key_mismatch {
                                    cbx_config::t!("vault.key_mismatch").to_string()
                                } else {
                                    cbx_config::t!("vault.unlock_hint").to_string()
                                });
                        }
                        cx.notify();
                    }
                    Err(kind) => {
                        let (is_mismatch, message) = format_vault_auth_failure(kind);
                        panel.vault_ui.unlock_key_mismatch = is_mismatch;
                        panel.vault_ui.unlock_error = Some(message);
                        cx.notify();
                    }
                }
            });
        }));
    }

    /// Dispatches passphrase unlock or vault initialization onto a background thread, zeroizing
    /// the passphrase buffer immediately after use and guarding UI completion by operation ID,
    /// dataset epoch, and live engine unlock authorization.
    pub(crate) fn submit_vault_unlock_passphrase(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.vault_auth_in_flight == Some(VaultAuthRequestKind::Passphrase) {
            return;
        }
        let Some(inputs) = self.vault_ui.inputs() else {
            return;
        };
        let pass_str = Zeroizing::new(inputs.passphrase_input.read(cx).value().to_string());
        let pass_bytes = Zeroizing::new(pass_str.as_bytes().to_vec());
        drop(pass_str);

        if pass_bytes.len() < 4 {
            self.vault_ui.unlock_key_mismatch = false;
            self.vault_ui.unlock_error =
                Some(cbx_config::t!("vault.passphrase_too_short").to_string());
            cx.notify();
            return;
        }

        let pre_snap = self.ports.query().render_snapshot();
        let captured_ds = pre_snap.dataset_epoch;
        self.vault_auth_gen = self.vault_auth_gen.wrapping_add(1);
        let op_id = self.vault_auth_gen;
        self.vault_auth_in_flight = Some(VaultAuthRequestKind::Passphrase);
        self.vault_ui.unlock_in_flight = true;
        self.vault_ui.unlock_error = None;
        self.vault_ui.unlock_key_mismatch = false;
        cx.notify();

        let auth_origin = if pre_snap.vault_unlocked && !pre_snap.vault_has_passphrase {
            VaultAuthOrigin::AttachPassphrase
        } else {
            VaultAuthOrigin::ExplicitPassphrase
        };
        let ticket = self.ports.vault().begin_vault_auth_ticket(auth_origin);
        let auth = self.ports.vault().auth_service();
        self.vault_auth_task = Some(cx.spawn_in(window, async move |weak, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move { auth.unlock_or_init_vault_with_passphrase(ticket, pass_bytes) })
                .await;

            let _ = weak.update_in(cx, |panel, window, cx| {
                if panel.vault_auth_gen != op_id {
                    return;
                }
                panel.vault_auth_in_flight = None;
                panel.vault_auth_task = None;
                panel.vault_ui.unlock_in_flight = false;

                let live_snap = panel.ports.query().render_snapshot();
                if live_snap.dataset_epoch != captured_ds {
                    return;
                }

                match outcome {
                    Ok(VaultAsyncAuthOutcome::Unlocked {
                        dataset_epoch,
                        vault_epoch,
                    }) if live_snap.vault_unlocked
                        && live_snap.dataset_epoch == dataset_epoch
                        && live_snap.vault_epoch == vault_epoch =>
                    {
                        panel.vault_ui.unlock_error = None;
                        panel.vault_ui.unlock_key_mismatch = false;
                        panel.vault_ui.clear_passphrase(window, cx);
                        panel.focus_for_trigger(
                            cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
                            window,
                            cx,
                        );
                        panel.refresh_items(cx);
                    }
                    Ok(VaultAsyncAuthOutcome::SupersededByLock { persisted_init }) => {
                        if persisted_init {
                            panel.vault_initialized = true;
                        }
                        panel.vault_ui.unlock_key_mismatch = false;
                        panel.vault_ui.unlock_error =
                            Some(cbx_config::t!("vault.unlock_hint").to_string());
                        panel.vault_ui.clear_passphrase(window, cx);
                        cx.notify();
                    }
                    Ok(VaultAsyncAuthOutcome::Unlocked { .. })
                    | Ok(VaultAsyncAuthOutcome::NotUnlocked) => {
                        panel.vault_ui.unlock_key_mismatch = false;
                        panel.vault_ui.unlock_error =
                            Some(cbx_config::t!("vault.unlock_hint").to_string());
                        cx.notify();
                    }
                    Err(kind) => {
                        let (is_mismatch, message) = format_vault_auth_failure(kind);
                        panel.vault_ui.unlock_key_mismatch = is_mismatch;
                        panel.vault_ui.unlock_error = Some(message);
                        cx.notify();
                    }
                }
            });
        }));
    }
}
