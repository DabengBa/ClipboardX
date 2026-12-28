//! Serial single-consumer paste and credential autofill executor preventing focus and keystroke
//! interleaving races across rapid consecutive paste triggers.

use cbx_domain::QuickPasteTargetOverride;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;

use cbx_domain::AutofillAction;
use cbx_domain::{
    ActivationCancelReason, ActivationOutcome, ActivationPrecondition, AppConfig,
    AppPasteFormatMode, CheckedActivationKind, ClipItemId, ClipboardPayload, ClipboardXError,
    ForegroundWindowToken, PasteActionMode, PlatformError, SoundCue, VaultEntryId,
};
use cbx_engine::CoreEngineActor;
use cbx_ipc::host::PasteHandoff;
use cbx_platform::PlatformBundle;

pub use crate::host::paste_worker::PasteExecutor;
pub use crate::host::quick_paste::{
    AutoPasteDispatch, HeadlessQuickPasteOutcome, attach_dual_channel_staged_image,
    classify_auto_paste_dispatch, execute_headless_quick_paste_slot,
    resolve_app_rule_paste_plain_mode, resolve_sound_cue_for_action,
};

use super::components::AutoPasteState;
use super::config_persister::{push_toast_to_slot, toast_message_for_platform_error};
use super::paste_handoff::superseded_paste;
use super::{AppRuntime, PendingToastSlot, UiEvent, UiWakeupSlot};

pub(super) struct VaultAutofillRequest {
    pub(super) engine: CoreEngineActor,
    pub(super) platform: Arc<PlatformBundle>,
    pub(super) id: VaultEntryId,
    pub(super) epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    pub(super) confidential_writer: super::clipboard_dispatch::ConfidentialClipboardWriter,
    pub(super) token: Option<ForegroundWindowToken>,
    pub(super) action: AutofillAction,
    pub(super) restore: bool,
    pub(super) session: PasteSessionGuard,
    pub(super) sound_on_paste: bool,
    pub(super) toast_slot: PendingToastSlot,
    pub(super) ui_tx: Sender<UiEvent>,
    pub(super) ui_wakeup: UiWakeupSlot,
}

/// How a deferred auto-paste request should be injected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoPasteRoute {
    /// A captured foreground token is available: verify it before injecting.
    Targeted(ForegroundWindowToken),
    /// The platform supports synthetic input but cannot capture foreground tokens (e.g. a pure
    /// Wayland session with RemoteDesktop/EIS or the GNOME companion bridge). Inject directly into
    /// the compositor's active focus instead of silently skipping.
    TokenlessDirect,
    /// No target and no tokenless injection support: stay clipboard-only.
    SkipNoTarget,
}

pub const fn resolve_auto_paste_route(
    caps: &cbx_domain::PlatformCapabilities,
    token: Option<ForegroundWindowToken>,
) -> AutoPasteRoute {
    match token {
        Some(target) => AutoPasteRoute::Targeted(target),
        None if caps.auto_paste && !caps.foreground_window_capture => {
            AutoPasteRoute::TokenlessDirect
        }
        None => AutoPasteRoute::SkipNoTarget,
    }
}

/// Input session that asked for a paste. The injection is dropped when the shell has moved on to
/// another session (the panel was summoned again) before the serial paste worker reached it.
#[derive(Debug, Clone)]
pub struct PasteSessionGuard {
    pub(super) current: Arc<AtomicU64>,
    pub(super) requested: u64,
    pub(super) ordinary: Option<(Arc<AutoPasteState>, u64)>,
}

impl PasteSessionGuard {
    fn send_if_current(
        &self,
        label: &'static str,
        send: &mut dyn FnMut() -> Result<(), PlatformError>,
    ) -> Result<(), PlatformError> {
        let Some((state, watermark)) = &self.ordinary else {
            return Err(superseded_paste());
        };
        let _transfer = state.transfer.try_lock().map_err(|_| superseded_paste())?;
        let current = state
            .current
            .lock()
            .map_err(|_| superseded_paste())?
            .watermark;
        if current != *watermark || !self.still_current(label) {
            return Err(superseded_paste());
        }
        send()
    }

    pub(super) fn still_current(&self, label: &'static str) -> bool {
        let current = self.current.load(Ordering::Acquire) == self.requested;
        if !current {
            tracing::info!(
                action = label,
                "auto-paste dropped: a newer panel session started"
            );
        }
        current
    }
}

impl PasteExecutor {
    /// Enqueues a Stage-2 foreground focus verification and native paste shortcut emission.
    #[expect(
        clippy::too_many_arguments,
        reason = "the queued paste carries its target, session guard and toast delivery channel"
    )]
    pub(super) fn enqueue_verify_and_paste(
        &self,
        platform: Arc<PlatformBundle>,
        token: Option<ForegroundWindowToken>,
        label: &'static str,
        guard: PasteSessionGuard,
        toast_slot: PendingToastSlot,
        ui_tx: Sender<UiEvent>,
        ui_wakeup: UiWakeupSlot,
    ) {
        let caps = platform.capabilities();
        match resolve_auto_paste_route(&caps, token) {
            AutoPasteRoute::Targeted(target) => {
                if let Err(err) = self.enqueue(move || {
                    if !guard.still_current(label) {
                        return;
                    }
                    if let Err(err) = platform.verify_and_paste_guarded(target, &|send| {
                        guard.send_if_current(label, send)
                    }) {
                        tracing::warn!(
                            action = label,
                            error = %err,
                            "auto-paste verify/inject failed; degrading to clipboard-only copy"
                        );
                        if let Some(msg) = toast_message_for_platform_error(&err) {
                            push_toast_to_slot(&toast_slot, &ui_tx, &ui_wakeup, msg);
                        }
                    }
                }) {
                    tracing::warn!(
                        action = label,
                        error = %err,
                        "failed to enqueue auto-paste task; degrading to clipboard-only copy"
                    );
                }
            }
            AutoPasteRoute::TokenlessDirect => {
                if let Err(err) = self.enqueue(move || {
                    if !guard.still_current(label) {
                        return;
                    }
                    if let Err(err) = platform
                        .simulate_paste_with_shortcut_guarded(cbx_platform::PasteShortcut::PrimaryV, &|send| guard.send_if_current(label, send))
                    {
                        tracing::warn!(
                            action = label,
                            error = %err,
                            "tokenless auto-paste direct injection failed; clipboard remains updated"
                        );
                        if let Some(msg) = toast_message_for_platform_error(&err) {
                            push_toast_to_slot(&toast_slot, &ui_tx, &ui_wakeup, msg);
                        }
                    }
                }) {
                    tracing::warn!(
                        action = label,
                        error = %err,
                        "failed to enqueue tokenless auto-paste task; degrading to clipboard-only copy"
                    );
                }
            }
            AutoPasteRoute::SkipNoTarget => {
                tracing::debug!(
                    action = label,
                    "skipping simulated paste: no prior foreground window"
                );
            }
        }
    }

    /// Enqueues an on-demand zeroizing vault credential lookup and autofill sequence on the same
    /// serial queue so autofill keystrokes never overlap with pending auto-paste jobs.
    pub(super) fn enqueue_vault_autofill(&self, req: VaultAutofillRequest) {
        let VaultAutofillRequest {
            engine,
            platform,
            id,
            epochs,
            confidential_writer,
            token,
            action,
            restore,
            session,
            sound_on_paste,
            toast_slot,
            ui_tx,
            ui_wakeup,
        } = req;
        let toast_on_err = Arc::clone(&toast_slot);
        let ui_tx_on_err = ui_tx.clone();
        let ui_wakeup_on_err = Arc::clone(&ui_wakeup);
        if let Err(err) = self.enqueue(move || {
            if !session.still_current("vault autofill") {
                return;
            }
            let secret = match engine.load_vault_secret_for_epoch(id, epochs) {
                Ok(secret) => secret,
                Err(err) => {
                    tracing::warn!(error = %err, "vault secret on-demand lookup failed");
                    push_toast_to_slot(
                        &toast_slot,
                        &ui_tx,
                        &ui_wakeup,
                        cbx_config::t!("vault.autofill_failed_toast", error = err.to_string())
                            .into_owned(),
                    );
                    return;
                }
            };
            if !session.still_current("vault autofill")
                || !engine
                    .snapshot_handle()
                    .authorize_vault_access(id, epochs.0, epochs.1)
            {
                return;
            }
            let snapshot = engine.snapshot_handle();
            let authorize = || {
                confidential_writer.check_open()?;
                if session.still_current("vault autofill")
                    && snapshot.authorize_vault_access(id, epochs.0, epochs.1)
                {
                    Ok(())
                } else {
                    Err(PlatformError::clipboard(
                        "vault autofill authorization expired",
                    ))
                }
            };
            match platform.autofill_secret_guarded(
                token,
                &secret,
                action,
                restore,
                &authorize,
                &|text, expected| confidential_writer.write(text, expected, &authorize, epochs),
            ) {
                Ok(()) => {
                    if sound_on_paste {
                        platform.system.play_sound_cue(SoundCue::PasteDispatched);
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "vault autofill failed");
                    let msg = match err {
                        ClipboardXError::Platform(PlatformError::ElevatedTargetBlocked) => {
                            cbx_config::t!("vault.autofill_elevated_target").into_owned()
                        }
                        ClipboardXError::Platform(PlatformError::SecureInputBlocked) => {
                            cbx_config::t!("vault.autofill_secure_input").into_owned()
                        }
                        ClipboardXError::Platform(PlatformError::AccessibilityPermissionDenied) => {
                            cbx_config::t!("vault.autofill_accessibility_required").into_owned()
                        }
                        err => {
                            cbx_config::t!("vault.autofill_failed_toast", error = err.to_string())
                                .into_owned()
                        }
                    };
                    push_toast_to_slot(&toast_slot, &ui_tx, &ui_wakeup, msg);
                }
            }
        }) {
            tracing::warn!(error = %err, "failed to enqueue vault autofill task");
            push_toast_to_slot(
                &toast_on_err,
                &ui_tx_on_err,
                &ui_wakeup_on_err,
                cbx_config::t!("vault.autofill_failed_toast", error = err.to_string()).into_owned(),
            );
        }
    }
}

impl AppRuntime {
    /// Synchronously hides any lingering hover preview popup, relinquishes ClipboardX's own
    /// key-window / passive-overlay focus, and restores OS foreground focus to the last captured
    /// external application on the UI thread.
    pub fn restore_foreground_now(&self) {
        self.relinquish_focus_for_restoration();
        if let Some(target) = self.current_foreground_target() {
            let _ = self.platform.window_focus.restore_foreground_window(target);
        }
    }

    pub fn restore_foreground_target_now(&self, target: Option<ForegroundWindowToken>) {
        self.relinquish_focus_for_restoration();
        if let Some(target) = target {
            let _ = self.platform.window_focus.restore_foreground_window(target);
        }
    }

    fn relinquish_focus_for_restoration(&self) {
        self.platform.input.disarm_passive_overlay_capture();
        self.platform.window_focus.hide_hover_preview_popup();
        self.platform.window_focus.relinquish_own_window_focus();
    }

    /// Returns `true` when Stage-2 synthetic auto-paste is currently queued.
    #[cfg(any(test, feature = "test-support"))]
    pub fn test_has_pending_auto_paste(&self) -> bool {
        self.ui
            .auto_paste
            .current
            .lock()
            .ok()
            .is_some_and(|guard| guard.pending.is_some())
    }

    /// Resolves whether a paste invocation should strip rich formatting into plain text:
    /// - When `plain_by_default == false` (default): `Enter` preserves rich format, `Shift+Enter` pastes plain text.
    /// - When `plain_by_default == true`: `Enter` pastes plain text, `Shift+Enter` inverts back to rich format.
    pub const fn resolve_paste_plain_mode(plain_by_default: bool, shift_held: bool) -> bool {
        plain_by_default ^ shift_held
    }

    /// Combines a matched per-application [`AppPasteFormatMode`] with the global plain-text default
    /// and applies `shift_held` as an XOR temporary inversion override.
    pub const fn resolve_app_rule_paste_plain_mode(
        app_format_mode: AppPasteFormatMode,
        global_plain_by_default: bool,
        shift_held: bool,
    ) -> bool {
        resolve_app_rule_paste_plain_mode(app_format_mode, global_plain_by_default, shift_held)
    }

    /// Evaluates effective plain-text paste mode for the active target application and `shift_held`.
    pub fn resolve_effective_paste_plain(
        &self,
        cfg: &AppConfig,
        shift_held: bool,
        copy_only: bool,
    ) -> bool {
        if copy_only {
            return shift_held;
        }
        let app_format = self.platform.resolve_foreground_app_paste_format(
            &cfg.portable.app_paste_rules,
            self.last_foreground_app_name().as_deref(),
        );
        Self::resolve_app_rule_paste_plain_mode(
            app_format,
            cfg.portable.paste_plain_text_by_default,
            shift_held,
        )
    }

    /// Unified precondition-checked activation entry shared by keyboard Enter, numeric shortcuts,
    /// mouse clicks, drag-fallback clicks, context menus, OCR paste, and vault autofill.
    ///
    /// Re-verifies revocation epochs, single-item suppression, persisted item version, and
    /// remembered foreground target immediately before any external clipboard write or Stage-2
    /// paste dispatch. Once the external write succeeds, returns [`ActivationOutcome::Executed`]
    /// and never auto-replays or claims non-execution on later revocation.
    pub fn execute_checked_activation(
        &self,
        kind: CheckedActivationKind,
        precondition: ActivationPrecondition,
    ) -> ActivationOutcome {
        let gate = self.engine.revocation_gate();
        let copy_only = matches!(
            kind,
            CheckedActivationKind::Clip {
                copy_only: true,
                ..
            } | CheckedActivationKind::ClipOcrText {
                copy_only: true,
                ..
            }
        );

        let verify_foreground = || -> bool {
            copy_only
                || precondition.expected_foreground.is_none()
                || self.current_foreground_target() == precondition.expected_foreground
        };

        if !verify_foreground() {
            return ActivationOutcome::CancelledBeforeWrite {
                reason: ActivationCancelReason::ForegroundTargetChanged,
            };
        }

        match kind {
            CheckedActivationKind::Clip {
                version,
                shift_held,
                explicit_plain,
                copy_only,
            } => {
                let origin = self.pending_paste_handoff();
                let target = precondition
                    .expected_foreground
                    .or_else(|| self.current_foreground_target());
                if !gate.authorize_clip_access(
                    version.id,
                    precondition.dataset_epoch,
                    precondition.privacy_epoch,
                ) {
                    return ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::AuthorizationRevoked,
                    };
                }
                let loaded = match self.engine.load_cold_clip(version.id) {
                    Ok(item) => item,
                    Err(_) => {
                        return ActivationOutcome::CancelledBeforeWrite {
                            reason: ActivationCancelReason::ItemMissingFromCurrentView,
                        };
                    }
                };
                if !version.matches_summary(&loaded.summary) {
                    return ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::ItemVersionMismatch,
                    };
                }
                let cfg = self.snapshot_config();
                let effective_plain = explicit_plain.unwrap_or_else(|| {
                    self.resolve_effective_paste_plain(&cfg, shift_held, copy_only)
                });
                let mut batch = match self.engine.load_write_batch(
                    version.id,
                    effective_plain,
                    Some(self.cached_capabilities.os_kind()),
                ) {
                    Ok(batch) => batch,
                    Err(err) => {
                        return ActivationOutcome::FailedBeforeWrite {
                            error: err.to_string(),
                        };
                    }
                };
                attach_dual_channel_staged_image(
                    &mut batch,
                    cfg.portable.dual_channel_image_paste,
                    effective_plain,
                    &self.paths.data_dir.join("paste_staging"),
                );

                // Final re-check immediately before external clipboard write.
                if !gate.authorize_clip_access(
                    version.id,
                    precondition.dataset_epoch,
                    precondition.privacy_epoch,
                ) {
                    return ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::AuthorizationRevoked,
                    };
                }
                if !verify_foreground() {
                    return ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::ForegroundTargetChanged,
                    };
                }

                let origin = match self
                    .write_for_paste_handoff(origin, || self.write_clipboard_batch_checked(&batch))
                {
                    Ok(origin) => origin,
                    Err(err) => {
                        return ActivationOutcome::FailedBeforeWrite {
                            error: err.to_string(),
                        };
                    }
                };

                // External clipboard write has now committed: record usage and enqueue Stage-2
                // without ever auto-replaying or misreporting as cancelled.
                self.commit_clip_usage(version.id);
                self.emit_paste_or_copy_sound_cue(&cfg, copy_only);
                let stage2_enqueued = if verify_foreground() {
                    self.handle_auto_paste_dispatch(
                        copy_only,
                        cfg.portable.paste_mode,
                        origin,
                        target,
                        "checked auto-paste",
                    )
                } else {
                    self.discard_pending_auto_paste(origin);
                    false
                };
                ActivationOutcome::Executed { stage2_enqueued }
            }
            CheckedActivationKind::ClipOcrText {
                version,
                ocr_text,
                copy_only,
            } => {
                if !gate.authorize_clip_access(
                    version.id,
                    precondition.dataset_epoch,
                    precondition.privacy_epoch,
                ) {
                    return ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::AuthorizationRevoked,
                    };
                }
                let loaded = match self.engine.load_cold_clip(version.id) {
                    Ok(item) => item,
                    Err(_) => {
                        return ActivationOutcome::CancelledBeforeWrite {
                            reason: ActivationCancelReason::ItemMissingFromCurrentView,
                        };
                    }
                };
                if !version.matches_summary(&loaded.summary) {
                    return ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::ItemVersionMismatch,
                    };
                }
                let text = ocr_text.trim().to_owned();
                if text.is_empty() {
                    return ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::ItemVersionMismatch,
                    };
                }
                if !gate.authorize_clip_access(
                    version.id,
                    precondition.dataset_epoch,
                    precondition.privacy_epoch,
                ) {
                    return ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::AuthorizationRevoked,
                    };
                }
                if !verify_foreground() {
                    return ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::ForegroundTargetChanged,
                    };
                }
                let write_res = if copy_only {
                    self.execute_raw_text_copy_only(text)
                } else {
                    self.execute_raw_text_paste(text)
                };
                match write_res {
                    Ok(()) => {
                        if !copy_only {
                            self.commit_clip_usage(version.id);
                        }
                        let stage2_enqueued = !copy_only
                            && self
                                .ui
                                .auto_paste
                                .current
                                .lock()
                                .ok()
                                .is_some_and(|g| g.pending.is_some());
                        ActivationOutcome::Executed { stage2_enqueued }
                    }
                    Err(err) => ActivationOutcome::FailedBeforeWrite {
                        error: err.to_string(),
                    },
                }
            }
            CheckedActivationKind::VaultAutofill {
                id,
                updated_at_ms,
                action,
            } => {
                if !gate.authorize_vault_access(
                    id,
                    precondition.dataset_epoch,
                    precondition.vault_epoch,
                ) {
                    return ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::AuthorizationRevoked,
                    };
                }
                let snap = self.engine.current_snapshot();
                let matching_meta = snap
                    .vault_rows
                    .iter()
                    .find(|v| v.id == id && v.updated_at_ms == updated_at_ms);
                if matching_meta.is_none() {
                    return ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::ItemVersionMismatch,
                    };
                }
                if !verify_foreground() {
                    return ActivationOutcome::CancelledBeforeWrite {
                        reason: ActivationCancelReason::ForegroundTargetChanged,
                    };
                }
                self.execute_vault_autofill_for_epoch(
                    id,
                    action,
                    (precondition.dataset_epoch, precondition.vault_epoch),
                    precondition.expected_foreground,
                );
                ActivationOutcome::Executed {
                    stage2_enqueued: true,
                }
            }
        }
    }

    /// Writes `id`'s payload to the OS clipboard respecting per-application paste rules, the global
    /// default-plain toggle, and `shift_held` XOR inversion, then queues Stage-2 verified paste.
    #[must_use = "surface clipboard write failure to the user instead of dismissing silently"]
    pub fn execute_paste(
        &self,
        id: ClipItemId,
        shift_held: bool,
        copy_only: bool,
    ) -> Result<(), ClipboardXError> {
        let cfg = self.snapshot_config();
        let effective_plain = self.resolve_effective_paste_plain(&cfg, shift_held, copy_only);
        self.execute_paste_with_mode(id, effective_plain, copy_only)
    }

    /// Records clip usage frequency (and optional `move_to_top_on_use` reordering) through one
    /// canonical sink shared by regular paste, plain-text paste, OCR paste, clean-transform paste,
    /// multi-select merge paste, and completed native drag-out drops.
    pub fn commit_clip_usage(&self, id: ClipItemId) {
        let cfg = self.snapshot_config();
        let active_app = self.last_foreground_app_name();
        if self
            .engine
            .record_paste_usage(id, active_app, cfg.portable.move_to_top_on_use)
            .unwrap_or(false)
        {
            self.notify_ui(UiEvent::HistoryUpdated);
        }
    }

    /// Writes `id`'s canonical and same-OS native raw formats to the OS clipboard in a single
    /// lock acquisition with an explicit plain-text override.
    #[must_use = "surface clipboard write failure to the user before showing copied feedback"]
    pub fn execute_paste_with_mode(
        &self,
        id: ClipItemId,
        effective_plain: bool,
        copy_only: bool,
    ) -> Result<(), ClipboardXError> {
        let origin = self.pending_paste_handoff();
        let target = self.current_foreground_target();
        let cfg = self.snapshot_config();
        let mut batch = self.engine.load_write_batch(
            id,
            effective_plain,
            Some(self.cached_capabilities.os_kind()),
        )?;
        attach_dual_channel_staged_image(
            &mut batch,
            cfg.portable.dual_channel_image_paste,
            effective_plain,
            &self.paths.data_dir.join("paste_staging"),
        );
        let origin =
            self.write_for_paste_handoff(origin, || self.write_clipboard_batch_checked(&batch))?;

        self.commit_clip_usage(id);

        self.emit_paste_or_copy_sound_cue(&cfg, copy_only);
        self.handle_auto_paste_dispatch(
            copy_only,
            cfg.portable.paste_mode,
            origin,
            target,
            "auto-paste",
        );

        Ok(())
    }

    /// Writes an ad-hoc plain-text string (such as extracted image OCR text or merged multi-select
    /// text) to the OS clipboard and queues Stage-2 verification + paste when `AutoPaste` is enabled.
    #[must_use = "handle raw text clipboard write failures before recording usage or dismissing"]
    pub fn execute_raw_text_paste(&self, plain: String) -> Result<(), PlatformError> {
        let origin = self.pending_paste_handoff();
        let target = self.current_foreground_target();
        let payload = ClipboardPayload::Text { plain };
        let origin = self
            .write_for_paste_handoff(origin, || self.write_clipboard_payload_checked(&payload))?;
        let cfg = self.snapshot_config();
        self.emit_paste_or_copy_sound_cue(&cfg, false);
        self.handle_auto_paste_dispatch(
            false,
            cfg.portable.paste_mode,
            origin,
            target,
            "raw text auto-paste",
        );
        Ok(())
    }

    /// Writes an ad-hoc plain-text string to the OS clipboard without dispatching auto-paste.
    #[must_use = "handle raw text clipboard write failures before showing copied feedback"]
    pub fn execute_raw_text_copy_only(&self, plain: String) -> Result<(), PlatformError> {
        let origin = self.pending_paste_handoff();
        let payload = ClipboardPayload::Text { plain };
        self.write_for_paste_handoff(origin, || self.write_clipboard_payload_checked(&payload))?;
        let cfg = self.snapshot_config();
        self.emit_paste_or_copy_sound_cue(&cfg, true);
        Ok(())
    }

    /// Atomically writes sensitive vault text (password or TOTP code) to the OS clipboard with
    /// platform-standard confidential/history-exclusion markers, silent copy (no audio cue),
    /// and a 30-second auto-clear scrub if the clipboard content remains unchanged.
    #[must_use = "surface confidential clipboard write failure (including fail-closed scrubber checks)"]
    pub fn write_vault_secret_to_clipboard(
        &self,
        id: VaultEntryId,
        field: cbx_domain::VaultCopyField,
        epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) -> Result<bool, ClipboardXError> {
        use cbx_domain::VaultCopyField;
        let secret = self.engine.load_vault_secret_for_epoch(id, epochs)?;
        let totp;
        let text = match field {
            VaultCopyField::Username => secret.username.as_str(),
            VaultCopyField::Password => secret.password.as_str(),
            VaultCopyField::Totp => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |duration| duration.as_secs());
                let Some(mut snapshot) = cbx_domain::evaluate_totp_at(&secret.totp_secret, now)
                else {
                    return Ok(false);
                };
                totp = zeroize::Zeroizing::new(std::mem::take(&mut snapshot.digits));
                totp.as_str()
            }
        };
        if text.is_empty() {
            return Ok(false);
        }
        let snapshot = self.engine.snapshot_handle();
        let authorize = || {
            if snapshot.authorize_vault_access(id, epochs.0, epochs.1) {
                Ok(())
            } else {
                Err(PlatformError::clipboard("vault copy authorization expired"))
            }
        };
        self.dispatch
            .write_confidential_text(text, &authorize, epochs)?;
        Ok(true)
    }

    /// Writes `payload` to the OS clipboard with internal loop-guard marking and plays
    /// [`SoundCue::CopyCaptured`] when `sound_on_copy` is enabled, unifying keyboard and mouse
    /// copy feedback across all panels, popups, and utility controls.
    #[must_use = "handle clipboard write failures before showing copied feedback"]
    pub fn write_clipboard_with_copy_cue(
        &self,
        payload: &ClipboardPayload,
    ) -> Result<(), PlatformError> {
        self.write_for_paste_handoff(self.pending_paste_handoff(), || {
            self.write_clipboard_payload_checked(payload)
        })?;
        if self.snapshot_config().portable.sound_on_copy {
            self.platform.system.play_sound_cue(SoundCue::CopyCaptured);
        }
        Ok(())
    }

    /// Plays [`SoundCue::PasteDispatched`] when `sound_on_paste` is enabled (used for completed
    /// native drag-and-drop paste operations).
    pub fn emit_paste_sound_cue_if_enabled(&self) {
        if self.snapshot_config().portable.sound_on_paste {
            self.platform
                .system
                .play_sound_cue(SoundCue::PasteDispatched);
        }
    }

    pub(super) fn emit_paste_or_copy_sound_cue(&self, cfg: &AppConfig, copy_only: bool) {
        if let Some(cue) = resolve_sound_cue_for_action(
            copy_only,
            cfg.portable.paste_mode,
            cfg.portable.sound_on_copy,
            cfg.portable.sound_on_paste,
        ) {
            self.platform.system.play_sound_cue(cue);
        }
    }

    fn handle_auto_paste_dispatch(
        &self,
        copy_only: bool,
        paste_mode: PasteActionMode,
        origin: PasteHandoff,
        target: Option<ForegroundWindowToken>,
        label: &'static str,
    ) -> bool {
        let caps = self.capabilities();
        match classify_auto_paste_dispatch(copy_only, paste_mode, &caps) {
            AutoPasteDispatch::SkipCopyOnly | AutoPasteDispatch::DegradeSilentUnsupported => {
                self.discard_pending_auto_paste(origin);
                false
            }
            AutoPasteDispatch::EnqueueVerifyAndPaste => {
                self.queue_auto_paste(origin, target, label)
            }
            AutoPasteDispatch::BlockedMissingAccessibility => {
                if self
                    .platform
                    .input
                    .request_accessibility_permission_prompt()
                {
                    self.queue_auto_paste(origin, target, label)
                } else {
                    self.discard_pending_auto_paste(origin);
                    tracing::warn!(
                        action = label,
                        "Accessibility permission missing for auto-paste; triggered system prompt and copied item to clipboard"
                    );
                    if let Some(msg) = toast_message_for_platform_error(
                        &PlatformError::AccessibilityPermissionDenied,
                    ) {
                        self.push_toast(msg);
                    }
                    false
                }
            }
        }
    }

    /// Loads `id`'s zeroizing [`cbx_domain::VaultSecretDetail`] on demand off the GPUI render
    /// thread and runs credential autofill (or single-field paste) on the serial [`PasteExecutor`]
    /// with RAII prior-clipboard snapshot restoration so plaintext passwords never reside in list state.
    pub fn execute_vault_autofill(
        &self,
        id: VaultEntryId,
        action: AutofillAction,
        epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) {
        self.execute_vault_autofill_for_epoch(id, action, epochs, self.current_foreground_target());
    }

    fn execute_vault_autofill_for_epoch(
        &self,
        id: VaultEntryId,
        action: AutofillAction,
        epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
        token: Option<ForegroundWindowToken>,
    ) {
        let cfg = self.snapshot_config();
        let restore = cfg.portable.restore_clipboard_after_autofill;
        let session = PasteSessionGuard {
            current: Arc::clone(&self.ui.input_session),
            requested: self.ui.input_session.load(Ordering::Acquire),
            ordinary: None,
        };
        self.dispatch.dispatch_vault_autofill(
            id,
            token,
            action,
            restore,
            cfg.portable.sound_on_paste,
            (epochs, session),
        );
    }
    /// Executes an out-of-panel `1..=9` history slot paste via the shared zero-GUI pipeline.
    pub fn execute_quick_paste_slot(
        &self,
        slot: u8,
        target_override: Option<QuickPasteTargetOverride>,
    ) {
        let cfg = self.snapshot_config();
        match execute_headless_quick_paste_slot(
            &self.engine,
            &self.platform,
            self.dispatch.paste_executor(),
            &cfg,
            &self.paths.data_dir.join("paste_staging"),
            slot,
            target_override,
            || self.notify_ui(UiEvent::HistoryUpdated),
        ) {
            Ok(HeadlessQuickPasteOutcome::CopiedMissingAccessibility) => {
                let _ = self
                    .platform
                    .input
                    .request_accessibility_permission_prompt();
                if let Some(msg) =
                    toast_message_for_platform_error(&PlatformError::AccessibilityPermissionDenied)
                {
                    self.push_toast(msg);
                }
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(slot, error = %err, "quick-paste slot execution failed");
            }
        }
    }
}

#[cfg(test)]
#[path = "tests/paste_handoff_tests.rs"]
mod handoff_tests;

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use crate::runtime::components::PendingAutoPaste;
    use crate::runtime::paste_handoff::{matches_handoff_target, take_pending_paste};
    use cbx_domain::{ClipboardWriteBatch, PlatformCapabilities};

    use super::*;

    #[test]
    fn deferred_handoff_cannot_take_a_newer_request_or_change_its_target() {
        let stale = PasteHandoff {
            session: 1,
            request: Some(9),
            target: Some(ForegroundWindowToken(15)),
            watermark: 10,
        };
        let target = Some(ForegroundWindowToken(15));
        let current = PasteHandoff {
            session: 2,
            request: Some(10),
            target,
            watermark: 11,
        };
        let mut queue = Some(PendingAutoPaste {
            handoff: current,
            label: "test paste",
        });
        assert!(take_pending_paste(&mut queue, stale).is_none());
        assert!(
            take_pending_paste(
                &mut queue,
                PasteHandoff {
                    session: 2,
                    request: Some(9),
                    target,
                    watermark: 10,
                },
            )
            .is_none()
        );
        let request =
            take_pending_paste(&mut queue, current).expect("current paste remains queued");
        assert!(!matches_handoff_target(
            &request,
            Some(ForegroundWindowToken(16))
        ));
        assert!(!matches_handoff_target(&request, None));
        assert!(matches_handoff_target(&request, target));
        let tokenless = PendingAutoPaste {
            handoff: PasteHandoff {
                target: None,
                ..request.handoff
            },
            ..request
        };
        assert!(matches_handoff_target(&tokenless, None));
        assert!(!matches_handoff_target(&tokenless, target));
        assert!(queue.is_none());
    }

    #[test]
    fn paste_executor_serializes_rapid_back_to_back_jobs_without_interleaving() {
        let executor = PasteExecutor::new();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let completed_order = Arc::new(Mutex::new(Vec::<usize>::new()));
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);

        for seq in 0..12usize {
            let in_flight_ref = Arc::clone(&in_flight);
            let max_ref = Arc::clone(&max_concurrent);
            let order_ref = Arc::clone(&completed_order);
            let done_ref = (seq == 11).then(|| done_tx.clone());

            assert!(
                executor
                    .enqueue(move || {
                        let active = in_flight_ref.fetch_add(1, Ordering::AcqRel) + 1;
                        max_ref.fetch_max(active, Ordering::AcqRel);
                        thread::sleep(Duration::from_millis(3));
                        if let Ok(mut list) = order_ref.lock() {
                            list.push(seq);
                        }
                        in_flight_ref.fetch_sub(1, Ordering::AcqRel);
                        if let Some(tx) = done_ref {
                            let _ = tx.send(());
                        }
                    })
                    .is_ok()
            );
        }

        assert!(done_rx.recv_timeout(Duration::from_secs(3)).is_ok());
        assert_eq!(max_concurrent.load(Ordering::Acquire), 1);
        let observed = completed_order
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        assert_eq!(observed, (0..12).collect::<Vec<_>>());
    }

    #[test]
    fn dual_channel_image_paste_stages_png_when_enabled_and_degrades_cleanly_on_io_error() {
        let dir = std::env::temp_dir().join(format!(
            "cbx_paste_dual_img_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let staging_dir = dir.join("paste_staging");
        let sample_png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec();

        // Disabled toggle leaves `staged_file_paths` empty.
        let mut disabled_batch = ClipboardWriteBatch::primary_only(ClipboardPayload::Image {
            png_bytes: sample_png.clone(),
            width: 16,
            height: 16,
        });
        attach_dual_channel_staged_image(&mut disabled_batch, false, false, &staging_dir);
        assert!(disabled_batch.staged_file_paths.is_empty());

        // Plain-text mode leaves `staged_file_paths` empty.
        let mut plain_batch = ClipboardWriteBatch::primary_only(ClipboardPayload::Image {
            png_bytes: sample_png.clone(),
            width: 16,
            height: 16,
        });
        attach_dual_channel_staged_image(&mut plain_batch, true, true, &staging_dir);
        assert!(plain_batch.staged_file_paths.is_empty());

        // Enabled image paste populates `staged_file_paths` with a live on-disk PNG.
        let mut active_batch = ClipboardWriteBatch::primary_only(ClipboardPayload::Image {
            png_bytes: sample_png.clone(),
            width: 16,
            height: 16,
        });
        attach_dual_channel_staged_image(&mut active_batch, true, false, &staging_dir);
        assert_eq!(active_batch.staged_file_paths.len(), 1);
        assert!(Path::new(&active_batch.staged_file_paths[0]).is_file());

        // Blocking staging directory with a regular file degrades gracefully without panicking.
        let blocked_parent = dir.join("not_a_dir");
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(&blocked_parent, b"file");
        let mut fallback_batch = ClipboardWriteBatch::primary_only(ClipboardPayload::Image {
            png_bytes: sample_png,
            width: 16,
            height: 16,
        });
        attach_dual_channel_staged_image(&mut fallback_batch, true, false, &blocked_parent);
        assert!(fallback_batch.staged_file_paths.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn app_rule_paste_plain_mode_honors_rule_override_and_shift_xor() {
        assert!(!AppRuntime::resolve_app_rule_paste_plain_mode(
            AppPasteFormatMode::FollowDefault,
            false,
            false,
        ));
        assert!(AppRuntime::resolve_app_rule_paste_plain_mode(
            AppPasteFormatMode::FollowDefault,
            true,
            false,
        ));
        assert!(AppRuntime::resolve_app_rule_paste_plain_mode(
            AppPasteFormatMode::ForcePlainText,
            false,
            false,
        ));
        assert!(!AppRuntime::resolve_app_rule_paste_plain_mode(
            AppPasteFormatMode::ForcePlainText,
            false,
            true,
        ));
        assert!(!AppRuntime::resolve_app_rule_paste_plain_mode(
            AppPasteFormatMode::PreferRichAndNative,
            true,
            false,
        ));
        assert!(AppRuntime::resolve_app_rule_paste_plain_mode(
            AppPasteFormatMode::PreferRichAndNative,
            true,
            true,
        ));
    }

    #[test]
    fn counterexample_macos_untrusted_accessibility_emits_guidance_instead_of_silent_skip() {
        let macos_untrusted = PlatformCapabilities::macos_cocoa(false);
        assert!(!macos_untrusted.auto_paste);
        assert!(macos_untrusted.requires_accessibility_permission());
        assert_eq!(
            classify_auto_paste_dispatch(false, PasteActionMode::AutoPaste, &macos_untrusted),
            AutoPasteDispatch::BlockedMissingAccessibility,
        );
        assert!(
            toast_message_for_platform_error(&PlatformError::AccessibilityPermissionDenied)
                .is_some()
        );
    }

    #[test]
    fn property_auto_paste_dispatch_invariants_across_modes_and_capabilities() {
        let sessions = [
            PlatformCapabilities::windows_desktop(),
            PlatformCapabilities::macos_cocoa(true),
            PlatformCapabilities::macos_cocoa(false),
            PlatformCapabilities::linux_x11(),
            PlatformCapabilities::linux_wayland(
                false,
                cbx_domain::ClipboardWatchMode::WaylandDataControlEventStream,
            ),
            PlatformCapabilities::linux_wayland(
                false,
                cbx_domain::ClipboardWatchMode::WaylandDataControlEventStream,
            )
            .with_wayland_portal_auto_paste(true),
        ];
        for caps in &sessions {
            for copy_only in [false, true] {
                for paste_mode in [PasteActionMode::AutoPaste, PasteActionMode::CopyOnly] {
                    let outcome = classify_auto_paste_dispatch(copy_only, paste_mode, caps);
                    if copy_only || paste_mode == PasteActionMode::CopyOnly {
                        assert_eq!(outcome, AutoPasteDispatch::SkipCopyOnly);
                    } else if caps.auto_paste {
                        assert_eq!(outcome, AutoPasteDispatch::EnqueueVerifyAndPaste);
                    } else if caps.requires_accessibility_permission() {
                        assert_eq!(outcome, AutoPasteDispatch::BlockedMissingAccessibility);
                    } else {
                        assert_eq!(outcome, AutoPasteDispatch::DegradeSilentUnsupported);
                    }
                }
            }
        }
    }

    #[test]
    fn counterexample_mouse_copy_only_and_paste_actions_emit_consistent_sound_cues() {
        assert_eq!(
            resolve_sound_cue_for_action(true, PasteActionMode::AutoPaste, true, false),
            Some(SoundCue::CopyCaptured)
        );
        assert_eq!(
            resolve_sound_cue_for_action(false, PasteActionMode::CopyOnly, true, true),
            Some(SoundCue::CopyCaptured)
        );
        assert_eq!(
            resolve_sound_cue_for_action(false, PasteActionMode::AutoPaste, false, true),
            Some(SoundCue::PasteDispatched)
        );
        assert_eq!(
            resolve_sound_cue_for_action(true, PasteActionMode::AutoPaste, false, true),
            None
        );
    }

    #[test]
    fn property_sound_cue_resolution_is_total_and_respects_independent_toggles() {
        for copy_only in [false, true] {
            for paste_mode in [PasteActionMode::AutoPaste, PasteActionMode::CopyOnly] {
                for sound_on_copy in [false, true] {
                    for sound_on_paste in [false, true] {
                        let cue = resolve_sound_cue_for_action(
                            copy_only,
                            paste_mode,
                            sound_on_copy,
                            sound_on_paste,
                        );
                        let is_copy_semantic = copy_only || paste_mode == PasteActionMode::CopyOnly;
                        if is_copy_semantic {
                            assert_eq!(cue, sound_on_copy.then_some(SoundCue::CopyCaptured));
                        } else {
                            assert_eq!(cue, sound_on_paste.then_some(SoundCue::PasteDispatched));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn counterexample_gnome_bridge_reports_no_foreground_capture_and_tokenless_route_pastes_directly()
     {
        use cbx_domain::{ClipboardWatchMode, DesktopCompanionBridgeStatus};
        // Model the real Linux classifier output: bridge Active + RemoteDesktop/EIS available.
        let bridged =
            PlatformCapabilities::linux_wayland(true, ClipboardWatchMode::WaylandGnomeShellBridge)
                .with_wayland_portal_auto_paste(true)
                .with_companion_bridge_status(DesktopCompanionBridgeStatus::Active);
        assert!(
            !bridged.foreground_window_capture,
            "GNOME companion bridge must not claim foreground token capture"
        );
        assert!(
            bridged.auto_paste,
            "RemoteDesktop/EIS enables synthetic input"
        );
        assert_eq!(
            resolve_auto_paste_route(&bridged, None),
            AutoPasteRoute::TokenlessDirect,
            "tokenless GNOME/EIS auto-paste must inject directly instead of silently skipping"
        );
        assert_eq!(
            resolve_auto_paste_route(&bridged, Some(ForegroundWindowToken(42))),
            AutoPasteRoute::Targeted(ForegroundWindowToken(42))
        );
        // Pure Wayland without auto_paste remains clipboard-only when no token exists.
        let restricted = PlatformCapabilities::linux_wayland(
            false,
            ClipboardWatchMode::WaylandDataControlEventStream,
        );
        assert!(!restricted.auto_paste);
        assert_eq!(
            resolve_auto_paste_route(&restricted, None),
            AutoPasteRoute::SkipNoTarget
        );
    }

    #[test]
    fn counterexample_queued_paste_is_dropped_once_a_newer_session_starts() {
        let current = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(7));
        let guard = super::PasteSessionGuard {
            current: std::sync::Arc::clone(&current),
            requested: 7,
            ordinary: None,
        };
        assert!(
            guard.still_current("test"),
            "the requesting session may paste"
        );
        current.store(8, Ordering::Release);
        assert!(
            !guard.still_current("test"),
            "a re-summon before the worker runs must cancel the paste"
        );
    }
}
