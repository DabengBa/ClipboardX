//! Clipboard writes, auto-paste, and vault autofill dispatch for the in-process host.
//!
//! Strictly excludes `gpui_kit` and `cbx_ui_primitives`.

use std::sync::Arc;
use std::sync::mpsc::Sender;

use cbx_domain::{AutofillAction, DatasetEpoch, VaultEpoch};
use cbx_domain::{
    ClipboardPayload, ClipboardWriteBatch, ForegroundWindowToken, PlatformError, VaultEntryId,
};
use cbx_engine::CoreEngineActor;
use cbx_platform::{ClipboardWriteReceipt, PlatformBundle};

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

#[derive(Clone)]
pub(super) struct ConfidentialClipboardWriter {
    platform: Arc<PlatformBundle>,
    scrubber: ConfidentialClipboardScrubber,
    maintenance_worker: Option<MaintenanceWorkerHandle>,
}

impl ConfidentialClipboardWriter {
    pub(super) fn check_open(&self) -> Result<(), PlatformError> {
        self.scrubber.check_open()
    }

    pub(super) fn write(
        &self,
        secret: &str,
        expected: Option<u64>,
        authorize: &dyn Fn() -> Result<(), PlatformError>,
        epochs: (DatasetEpoch, VaultEpoch),
    ) -> Result<ClipboardWriteReceipt, PlatformError> {
        let unavailable = || {
            PlatformError::clipboard(
                "confidential clipboard auto-clear worker unavailable".to_owned(),
            )
        };
        let worker = self.maintenance_worker.as_ref().ok_or_else(unavailable)?;
        worker.ensure_running().map_err(|err| {
            tracing::warn!(error = %err, "confidential clipboard worker unavailable");
            unavailable()
        })?;
        self.scrubber.write_and_arm(
            epochs,
            || {
                authorize()?;
                self.platform.write_confidential_text(secret, expected)
            },
            || {
                authorize()?;
                if worker.send(MaintenanceSignal::ScrubberArmed) {
                    Ok(())
                } else {
                    Err(unavailable())
                }
            },
            |receipt| self.platform.finish_confidential_write(receipt, None),
        )
    }
}

impl ClipboardDispatch {
    pub fn write_clipboard_batch(&self, batch: &ClipboardWriteBatch) -> Result<(), PlatformError> {
        self.platform.write_clipboard_batch(batch)
    }

    pub fn write_clipboard_payload(&self, payload: &ClipboardPayload) -> Result<(), PlatformError> {
        self.platform.write_clipboard(payload)
    }

    pub fn write_confidential_text(
        &self,
        secret: &str,
        authorize: &dyn Fn() -> Result<(), PlatformError>,
        epochs: (DatasetEpoch, VaultEpoch),
    ) -> Result<(), PlatformError> {
        self.confidential_writer()
            .write(secret, None, authorize, epochs)
            .map(|_| ())
    }

    fn confidential_writer(&self) -> ConfidentialClipboardWriter {
        ConfidentialClipboardWriter {
            platform: Arc::clone(&self.platform),
            scrubber: self.confidential_scrubber.clone(),
            maintenance_worker: self.maintenance_worker.clone(),
        }
    }

    pub fn revoke_confidential_clipboard(&self) {
        if let Err(err) = self
            .confidential_scrubber
            .poll_and_scrub_due(&self.platform, || {
                let (dataset, vault, _) = self.engine.snapshot_handle().live_epochs();
                (dataset, vault)
            })
        {
            super::push_toast_to_slot(
                &self.pending_toast,
                &self.ui_tx,
                &self.ui_wakeup,
                err.to_string(),
            );
            if let Some(worker) = &self.maintenance_worker {
                worker.send(MaintenanceSignal::ScrubberArmed);
            }
        }
    }

    pub fn dispatch_auto_paste(
        &self,
        target: Option<ForegroundWindowToken>,
        label: &'static str,
        guard: super::paste_executor::PasteSessionGuard,
    ) -> bool {
        self.paste_executor.enqueue_verify_and_paste(
            Arc::clone(&self.platform),
            target,
            label,
            guard,
            Arc::clone(&self.pending_toast),
            self.ui_tx.clone(),
            Arc::clone(&self.ui_wakeup),
        )
    }

    pub fn dispatch_auto_paste_sync(
        &self,
        target: Option<ForegroundWindowToken>,
        guard: super::paste_executor::PasteSessionGuard,
        current: &dyn Fn() -> bool,
    ) -> Result<(), PlatformError> {
        let Some(tok) = target else {
            return Err(PlatformError::input_simulation(
                "no foreground target window for auto-paste".to_owned(),
            ));
        };
        self.platform.verify_and_paste_rapid(tok, &|send| {
            guard.send_if_current(&self.platform, "sequential-queue-paste", &mut || {
                if !current() {
                    return Err(super::paste_handoff::superseded_paste());
                }
                send()
            })
        })
    }

    pub fn dispatch_vault_autofill(
        &self,
        id: VaultEntryId,
        target: Option<ForegroundWindowToken>,
        action: AutofillAction,
        restore_clipboard: bool,
        sound_on_paste: bool,
        authorization: (
            (DatasetEpoch, VaultEpoch),
            super::paste_executor::PasteSessionGuard,
        ),
    ) {
        let (epochs, session) = authorization;
        self.paste_executor
            .enqueue_vault_autofill(VaultAutofillRequest {
                engine: self.engine.clone(),
                platform: Arc::clone(&self.platform),
                id,
                token: target,
                action,
                restore: restore_clipboard,
                sound_on_paste,
                epochs,
                confidential_writer: self.confidential_writer(),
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
