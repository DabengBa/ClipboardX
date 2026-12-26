//! Clipboard writes, auto-paste, and vault autofill dispatch for the in-process host.
//!
//! Strictly excludes `gpui_kit` and `cbx_ui_primitives`.

use std::sync::Arc;
use std::sync::mpsc::Sender;

use cbx_domain::AutofillAction;
use cbx_domain::{
    ClipboardPayload, ClipboardWriteBatch, ForegroundWindowToken, PlatformError, VaultEntryId,
};
use cbx_engine::CoreEngineActor;
use cbx_platform::PlatformBundle;

use super::maintenance_worker::{MaintenanceSignal, MaintenanceWorkerHandle};
use super::paste_executor::VaultAutofillRequest;
use super::{PendingToastSlot, UiEvent, UiWakeupSlot};
use crate::host::confidential_scrubber::ConfidentialClipboardScrubber;
use crate::host::paste_worker::PasteExecutor;

/// Clipboard writes, auto-paste and vault autofill dispatch, serialized on one paste executor.
pub struct ClipboardDispatch {
    pub platform: Arc<PlatformBundle>,
    pub engine: CoreEngineActor,
    pub paste_executor: PasteExecutor,
    pub confidential_scrubber: ConfidentialClipboardScrubber,
    pub maintenance_worker: Option<MaintenanceWorkerHandle>,
    pub pending_toast: PendingToastSlot,
    pub ui_tx: Sender<UiEvent>,
    pub ui_wakeup: UiWakeupSlot,
}

impl ClipboardDispatch {
    pub fn paste_executor(&self) -> &PasteExecutor {
        &self.paste_executor
    }

    pub fn write_clipboard_batch(&self, batch: &ClipboardWriteBatch) -> Result<(), PlatformError> {
        self.platform.write_clipboard_batch(batch)
    }

    pub fn write_clipboard_payload(&self, payload: &ClipboardPayload) -> Result<(), PlatformError> {
        self.platform.write_clipboard(payload)
    }

    pub fn write_confidential_text(&self, secret: &str) -> Result<(), PlatformError> {
        if let Some(ref worker) = self.maintenance_worker {
            worker.ensure_running().map_err(|err| {
                tracing::warn!(
                    error = %err,
                    "refusing confidential clipboard write: background maintenance scrubber unavailable"
                );
                PlatformError::clipboard(format!(
                    "confidential clipboard auto-clear worker unavailable: {err}"
                ))
            })?;
        }
        self.platform.write_confidential_text(secret)?;
        let seq = self.platform.clipboard.sequence_number();
        self.confidential_scrubber.arm(secret, seq);
        if let Some(ref worker) = self.maintenance_worker
            && !worker.send(MaintenanceSignal::ScrubberArmed)
        {
            tracing::warn!(
                "maintenance worker disconnected right after confidential write; clearing clipboard immediately"
            );
            let _ = self.platform.clear_clipboard();
            self.confidential_scrubber.disarm();
            return Err(PlatformError::clipboard(
                "confidential clipboard auto-clear worker unavailable".to_owned(),
            ));
        }
        Ok(())
    }

    pub fn dispatch_auto_paste(
        &self,
        target: Option<ForegroundWindowToken>,
        label: &'static str,
        guard: super::paste_executor::PasteSessionGuard,
    ) {
        self.paste_executor.enqueue_verify_and_paste(
            Arc::clone(&self.platform),
            target,
            label,
            guard,
            Arc::clone(&self.pending_toast),
            self.ui_tx.clone(),
            Arc::clone(&self.ui_wakeup),
        );
    }

    pub fn dispatch_auto_paste_sync(
        &self,
        target: Option<ForegroundWindowToken>,
        _label: &'static str,
    ) -> Result<(), PlatformError> {
        let Some(tok) = target else {
            return Err(PlatformError::input_simulation(
                "no foreground target window for auto-paste".to_owned(),
            ));
        };
        self.platform.verify_and_paste_rapid(tok)
    }

    pub fn dispatch_vault_autofill(
        &self,
        id: VaultEntryId,
        target: Option<ForegroundWindowToken>,
        action: AutofillAction,
        restore_clipboard: bool,
        sound_on_paste: bool,
        session: super::paste_executor::PasteSessionGuard,
    ) {
        self.paste_executor
            .enqueue_vault_autofill(VaultAutofillRequest {
                engine: self.engine.clone(),
                platform: Arc::clone(&self.platform),
                id,
                token: target,
                action,
                restore: restore_clipboard,
                sound_on_paste,
                session,
                toast_slot: Arc::clone(&self.pending_toast),
                ui_tx: self.ui_tx.clone(),
                ui_wakeup: Arc::clone(&self.ui_wakeup),
            });
    }

    /// Tells the maintenance worker that the configuration changed.
    pub fn notify_config_changed(&self) {
        if let Some(ref worker) = self.maintenance_worker {
            let _ = worker.send(MaintenanceSignal::ConfigChanged);
        }
    }
}
