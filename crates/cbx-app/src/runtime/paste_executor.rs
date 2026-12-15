//! Serial single-consumer paste and credential autofill executor preventing focus and keystroke
//! interleaving races across rapid consecutive paste triggers.

use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::Sender;

use cbx_engine::{CoreEngineActor, ImagePasteStaging};
use cbx_model::{
    AppConfig, AppPasteFormatMode, ClipItemId, ClipboardPayload, ClipboardWriteBatch,
    ClipboardXError, ForegroundWindowToken, PasteActionMode, PlatformCapabilities, PlatformError,
    SoundCue, VaultEntryId,
};
use cbx_platform::{AutofillAction, PlatformBundle};

pub(crate) use crate::daemon::paste_worker::PasteExecutor;

use super::confidential_scrubber::ConfidentialClipboardScrubber;
use super::config_persister::{push_toast_to_slot, toast_message_for_platform_error};
use super::{AppRuntime, PendingToastSlot, UiEvent, UiWakeupSlot};

/// Pure dispatch decision for Stage-2 synthetic auto-paste after Stage-1 clipboard write succeeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AutoPasteDispatch {
    /// Explicit copy-only invocation or user selected `CopyOnly` paste mode.
    SkipCopyOnly,
    /// Platform supports auto-paste right now; enqueue focus verification and keystroke emission.
    EnqueueVerifyAndPaste,
    /// Auto-paste is blocked solely because OS Accessibility permission has not been granted yet.
    BlockedMissingAccessibility,
    /// Auto-paste is unsupported by the display server (for example pure Wayland without EIS).
    DegradeSilentUnsupported,
}

/// Resolves which [`SoundCue`], if any, should play for an explicit clipboard copy or paste
/// invocation across keyboard shortcuts, mouse clicks, sequential queues, and drag-out actions.
pub(crate) const fn resolve_sound_cue_for_action(
    copy_only: bool,
    paste_mode: PasteActionMode,
    sound_on_copy: bool,
    sound_on_paste: bool,
) -> Option<SoundCue> {
    if copy_only || matches!(paste_mode, PasteActionMode::CopyOnly) {
        if sound_on_copy {
            Some(SoundCue::CopyCaptured)
        } else {
            None
        }
    } else if sound_on_paste {
        Some(SoundCue::PasteDispatched)
    } else {
        None
    }
}

/// Classifies how Stage-2 auto-paste should proceed without hiding missing Accessibility trust.
pub(crate) const fn classify_auto_paste_dispatch(
    copy_only: bool,
    paste_mode: PasteActionMode,
    caps: &PlatformCapabilities,
) -> AutoPasteDispatch {
    if copy_only || !matches!(paste_mode, PasteActionMode::AutoPaste) {
        AutoPasteDispatch::SkipCopyOnly
    } else if caps.auto_paste {
        AutoPasteDispatch::EnqueueVerifyAndPaste
    } else if caps.requires_accessibility_permission() {
        AutoPasteDispatch::BlockedMissingAccessibility
    } else {
        AutoPasteDispatch::DegradeSilentUnsupported
    }
}

pub(super) struct VaultAutofillRequest {
    pub(super) engine: CoreEngineActor,
    pub(super) platform: Arc<PlatformBundle>,
    pub(super) confidential_scrubber: ConfidentialClipboardScrubber,
    pub(super) id: VaultEntryId,
    pub(super) token: Option<ForegroundWindowToken>,
    pub(super) action: AutofillAction,
    pub(super) restore: bool,
    pub(super) toast_slot: PendingToastSlot,
    pub(super) ui_tx: Sender<UiEvent>,
    pub(super) ui_wakeup: UiWakeupSlot,
}

impl PasteExecutor {
    /// Enqueues a Stage-2 foreground focus verification and native paste shortcut emission.
    pub(super) fn enqueue_verify_and_paste(
        &self,
        platform: Arc<PlatformBundle>,
        token: Option<ForegroundWindowToken>,
        label: &'static str,
        toast_slot: PendingToastSlot,
        ui_tx: Sender<UiEvent>,
        ui_wakeup: UiWakeupSlot,
    ) {
        let Some(target) = token else {
            tracing::debug!(
                action = label,
                "skipping simulated paste: no prior foreground window"
            );
            return;
        };
        self.enqueue(move || {
            if let Err(err) = platform.verify_and_paste(target) {
                tracing::warn!(
                    action = label,
                    error = %err,
                    "auto-paste verify/inject failed; degrading to clipboard-only copy"
                );
                if let Some(msg) = toast_message_for_platform_error(&err) {
                    push_toast_to_slot(&toast_slot, &ui_tx, &ui_wakeup, msg);
                }
            }
        });
    }

    /// Enqueues an on-demand zeroizing vault credential lookup and autofill sequence on the same
    /// serial queue so autofill keystrokes never overlap with pending auto-paste jobs.
    pub(super) fn enqueue_vault_autofill(&self, req: VaultAutofillRequest) {
        let VaultAutofillRequest {
            engine,
            platform,
            confidential_scrubber,
            id,
            token,
            action,
            restore,
            toast_slot,
            ui_tx,
            ui_wakeup,
        } = req;
        self.enqueue(move || {
            let secret = match engine.load_vault_secret(id) {
                Ok(secret) => secret,
                Err(err) => {
                    tracing::warn!(error = %err, "vault secret on-demand lookup failed");
                    let _ = ui_tx.send(UiEvent::HistoryUpdated);
                    super::trigger_ui_wakeup(&ui_wakeup);
                    return;
                }
            };
            let degraded_password_copy = !platform.capabilities().auto_paste
                && matches!(
                    action,
                    AutofillAction::FullSequence | AutofillAction::PasswordOnly
                );
            match platform.autofill_secret(token, &secret, action, restore) {
                Ok(()) => {
                    if degraded_password_copy {
                        confidential_scrubber
                            .arm(&secret.password, platform.clipboard.sequence_number());
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "vault autofill failed");
                    if let ClipboardXError::Platform(ref perr) = err
                        && let Some(msg) = toast_message_for_platform_error(perr)
                    {
                        push_toast_to_slot(&toast_slot, &ui_tx, &ui_wakeup, msg);
                    }
                }
            }
        });
    }
}

impl AppRuntime {
    /// Synchronously hides any lingering hover preview popup, relinquishes ClipboardX's own
    /// key-window / passive-overlay focus, and restores OS foreground focus to the last captured
    /// external application on the UI thread.
    pub fn restore_foreground_now(&self) {
        self.platform.input.set_passive_overlay_key_capture(false);
        self.platform.window_focus.hide_hover_preview_popup();
        self.platform.window_focus.relinquish_own_window_focus();
        if let Some(target) = self.current_foreground_target() {
            let _ = self.platform.window_focus.restore_foreground_window(target);
        }
    }

    /// Enqueues Stage-2 background foreground verification and native paste injection onto the
    /// serial [`PasteExecutor`] after the UI thread has hidden the panel and restored focus.
    pub fn dispatch_pending_auto_paste(&self) {
        let pending = self
            .pending_auto_paste
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if let Some((token, label)) = pending {
            if let Some(ipc) = self.worker_ipc.as_ref() {
                ipc.auto_paste(token, label);
                return;
            }
            self.paste_executor.enqueue_verify_and_paste(
                Arc::clone(&self.platform),
                token,
                label,
                Arc::clone(&self.pending_toast),
                self.ui_tx.clone(),
                Arc::clone(&self.ui_wakeup),
            );
        }
    }

    /// Returns `true` when Stage-2 synthetic auto-paste is currently queued.
    #[cfg(test)]
    pub(crate) fn test_has_pending_auto_paste(&self) -> bool {
        self.pending_auto_paste
            .lock()
            .ok()
            .is_some_and(|guard| guard.is_some())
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
        let base_plain = match app_format_mode {
            AppPasteFormatMode::FollowDefault => global_plain_by_default,
            AppPasteFormatMode::ForcePlainText => true,
            AppPasteFormatMode::PreferRichAndNative => false,
        };
        base_plain ^ shift_held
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
            &cfg.app_paste_rules,
            self.last_foreground_app_name().as_deref(),
        );
        Self::resolve_app_rule_paste_plain_mode(
            app_format,
            cfg.paste_plain_text_by_default,
            shift_held,
        )
    }

    /// Writes `id`'s payload to the OS clipboard respecting per-application paste rules, the global
    /// default-plain toggle, and `shift_held` XOR inversion, then queues Stage-2 verified paste.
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
            .record_paste_usage(id, active_app, cfg.move_to_top_on_use)
            .unwrap_or(false)
        {
            self.notify_ui(UiEvent::HistoryUpdated);
        }
    }

    /// Writes `id`'s canonical and same-OS native raw formats to the OS clipboard in a single
    /// lock acquisition with an explicit plain-text override.
    pub fn execute_paste_with_mode(
        &self,
        id: ClipItemId,
        effective_plain: bool,
        copy_only: bool,
    ) -> Result<(), ClipboardXError> {
        let cfg = self.snapshot_config();
        let mut batch = self.engine.load_write_batch(
            id,
            effective_plain,
            Some(self.cached_capabilities.os_kind()),
        )?;
        attach_dual_channel_staged_image(
            &mut batch,
            cfg.dual_channel_image_paste,
            effective_plain,
            &self.data_dir.join("paste_staging"),
        );
        self.write_clipboard_batch_checked(&batch)?;

        self.commit_clip_usage(id);

        self.emit_paste_or_copy_sound_cue(&cfg, copy_only);
        self.handle_auto_paste_dispatch(copy_only, cfg.paste_mode, "auto-paste");

        Ok(())
    }

    /// Writes an ad-hoc plain-text string (such as extracted image OCR text or merged multi-select
    /// text) to the OS clipboard and queues Stage-2 verification + paste when `AutoPaste` is enabled.
    pub fn execute_raw_text_paste(&self, plain: String) {
        let payload = ClipboardPayload::Text { plain };
        if let Err(err) = self.write_clipboard_payload_checked(&payload) {
            tracing::warn!(error = %err, "write raw text payload failed");
            return;
        }
        let cfg = self.snapshot_config();
        self.emit_paste_or_copy_sound_cue(&cfg, false);
        self.handle_auto_paste_dispatch(false, cfg.paste_mode, "raw text auto-paste");
    }

    /// Writes an ad-hoc plain-text string to the OS clipboard without dispatching auto-paste.
    pub fn execute_raw_text_copy_only(&self, plain: String) {
        let payload = ClipboardPayload::Text { plain };
        if let Err(err) = self.write_clipboard_payload_checked(&payload) {
            tracing::warn!(error = %err, "write raw text copy-only payload failed");
            return;
        }
        let cfg = self.snapshot_config();
        self.emit_paste_or_copy_sound_cue(&cfg, true);
    }

    /// Atomically writes sensitive vault text (password or TOTP code) to the OS clipboard with
    /// platform-standard confidential/history-exclusion markers, silent copy (no audio cue),
    /// and a 30-second auto-clear scrub if the clipboard content remains unchanged.
    pub fn write_vault_secret_to_clipboard(&self, secret: &str) -> Result<(), PlatformError> {
        if let Some(ipc) = self.worker_ipc.as_ref() {
            return ipc.write_confidential_text(secret);
        }
        self.platform.write_confidential_text(secret)?;
        let seq = self.platform.clipboard.sequence_number();
        self.confidential_scrubber.arm(secret, seq);
        Ok(())
    }

    /// Writes `payload` to the OS clipboard with internal loop-guard marking and plays
    /// [`SoundCue::CopyCaptured`] when `sound_on_copy` is enabled, unifying keyboard and mouse
    /// copy feedback across all panels, popups, and utility controls.
    pub fn write_clipboard_with_copy_cue(
        &self,
        payload: &ClipboardPayload,
    ) -> Result<(), PlatformError> {
        self.write_clipboard_payload_checked(payload)?;
        if self.snapshot_config().sound_on_copy {
            self.platform.system.play_sound_cue(SoundCue::CopyCaptured);
        }
        Ok(())
    }

    /// Plays [`SoundCue::PasteDispatched`] when `sound_on_paste` is enabled (used for completed
    /// native drag-and-drop paste operations).
    pub fn emit_paste_sound_cue_if_enabled(&self) {
        if self.snapshot_config().sound_on_paste {
            self.platform
                .system
                .play_sound_cue(SoundCue::PasteDispatched);
        }
    }

    pub(super) fn emit_paste_or_copy_sound_cue(&self, cfg: &AppConfig, copy_only: bool) {
        if let Some(cue) = resolve_sound_cue_for_action(
            copy_only,
            cfg.paste_mode,
            cfg.sound_on_copy,
            cfg.sound_on_paste,
        ) {
            self.platform.system.play_sound_cue(cue);
        }
    }

    fn handle_auto_paste_dispatch(
        &self,
        copy_only: bool,
        paste_mode: PasteActionMode,
        label: &'static str,
    ) {
        let caps = self.capabilities();
        match classify_auto_paste_dispatch(copy_only, paste_mode, &caps) {
            AutoPasteDispatch::SkipCopyOnly | AutoPasteDispatch::DegradeSilentUnsupported => {}
            AutoPasteDispatch::EnqueueVerifyAndPaste => {
                let token = self.current_foreground_target();
                if let Ok(mut guard) = self.pending_auto_paste.lock() {
                    *guard = Some((token, label));
                }
            }
            AutoPasteDispatch::BlockedMissingAccessibility => {
                if self
                    .platform
                    .input
                    .request_accessibility_permission_prompt()
                {
                    let token = self.current_foreground_target();
                    if let Ok(mut guard) = self.pending_auto_paste.lock() {
                        *guard = Some((token, label));
                    }
                } else {
                    tracing::warn!(
                        action = label,
                        "Accessibility permission missing for auto-paste; triggered system prompt and copied item to clipboard"
                    );
                    if let Some(msg) = toast_message_for_platform_error(
                        &PlatformError::AccessibilityPermissionDenied,
                    ) {
                        self.push_toast(msg);
                    }
                }
            }
        }
    }

    /// Loads `id`'s zeroizing [`cbx_model::VaultSecretDetail`] on demand off the GPUI render
    /// thread and runs credential autofill (or single-field paste) on the serial [`PasteExecutor`]
    /// with RAII prior-clipboard snapshot restoration so plaintext passwords never reside in list state.
    pub fn execute_vault_autofill(&self, id: VaultEntryId, action: AutofillAction) {
        let cfg = self.snapshot_config();
        if cfg.sound_on_paste {
            self.platform
                .system
                .play_sound_cue(SoundCue::PasteDispatched);
        }
        let restore = cfg.restore_clipboard_after_autofill;
        let token = self.current_foreground_target();
        if let Some(ipc) = self.worker_ipc.as_ref().cloned() {
            let engine = self.engine.clone();
            let ui_tx = self.ui_tx.clone();
            let ui_wakeup = Arc::clone(&self.ui_wakeup);
            self.paste_executor
                .enqueue(move || match engine.load_vault_secret(id) {
                    Ok(secret) => ipc.vault_autofill(token, &secret, action, restore),
                    Err(err) => {
                        tracing::warn!(error = %err, "vault secret on-demand lookup failed");
                        let _ = ui_tx.send(UiEvent::HistoryUpdated);
                        super::trigger_ui_wakeup(&ui_wakeup);
                    }
                });
            return;
        }
        self.paste_executor
            .enqueue_vault_autofill(VaultAutofillRequest {
                engine: self.engine.clone(),
                platform: Arc::clone(&self.platform),
                confidential_scrubber: self.confidential_scrubber.clone(),
                id,
                token,
                action,
                restore,
                toast_slot: Arc::clone(&self.pending_toast),
                ui_tx: self.ui_tx.clone(),
                ui_wakeup: Arc::clone(&self.ui_wakeup),
            });
    }
}

pub(super) fn attach_dual_channel_staged_image(
    batch: &mut ClipboardWriteBatch,
    dual_channel_enabled: bool,
    effective_plain: bool,
    staging_dir: &Path,
) {
    if !dual_channel_enabled || effective_plain {
        return;
    }
    let ClipboardPayload::Image { ref png_bytes, .. } = batch.primary else {
        return;
    };
    match ImagePasteStaging::stage_png(staging_dir, png_bytes) {
        Ok(staged_path) => {
            batch
                .staged_file_paths
                .push(staged_path.to_string_lossy().into_owned());
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "dual-channel image paste staging failed; continuing with image-only clipboard write"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::*;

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

            executor.enqueue(move || {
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
            });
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
                cbx_model::ClipboardWatchMode::WaylandDataControlEventStream,
            ),
            PlatformCapabilities::linux_wayland(
                false,
                cbx_model::ClipboardWatchMode::WaylandDataControlEventStream,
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
}
