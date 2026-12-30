//! Paste and queue behavior for isolated shell tests.

use super::{
    ActivationOutcome, ActivationPrecondition, AutofillAction, CheckedActivationKind, ClipItemId,
    ClipboardXError, FakePortsImpl, ForegroundWindowToken, PastePort, PasteQueueSnapshot,
    PlatformError, QueueAdvanceOutcome, QuickPasteTargetOverride, VaultEntryId,
};

impl PastePort for FakePortsImpl {
    fn execute_checked_activation(
        &self,
        _kind: CheckedActivationKind,
        _precondition: ActivationPrecondition,
    ) -> ActivationOutcome {
        ActivationOutcome::Executed {
            stage2_enqueued: true,
        }
    }
    fn execute_paste(
        &self,
        _id: ClipItemId,
        _shift_held: bool,
        _copy_only: bool,
    ) -> Result<(), ClipboardXError> {
        Ok(())
    }
    fn execute_raw_text_paste(&self, _plain: String) -> Result<(), PlatformError> {
        Ok(())
    }
    fn write_vault_secret_to_clipboard(
        &self,
        _id: cbx_domain::VaultEntryId,
        _field: cbx_domain::VaultCopyField,
        _epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) -> Result<bool, cbx_domain::ClipboardXError> {
        Ok(true)
    }
    fn execute_vault_autofill(
        &self,
        _id: VaultEntryId,
        _action: AutofillAction,
        _epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) {
    }
    fn execute_quick_paste_slot(
        &self,
        slot: u8,
        _target_override: Option<QuickPasteTargetOverride>,
    ) {
        self.trace.quick_slots.borrow_mut().push(slot);
    }
    fn pending_paste_handoff(&self) -> cbx_ipc::host::PasteHandoff {
        self.trace.paste_handoff.get()
    }
    fn dispatch_pending_auto_paste(
        &self,
        handoff: cbx_ipc::host::PasteHandoff,
        _target: Option<cbx_domain::ForegroundWindowToken>,
    ) {
        self.trace.dispatched_paste.borrow_mut().push(handoff);
    }
    fn discard_pending_auto_paste(&self, handoff: cbx_ipc::host::PasteHandoff) {
        self.trace.discarded_paste.borrow_mut().push(handoff);
    }
    fn publish_input_session(&self, _session: u64) {}
    fn restore_foreground_now(&self) {
        self.trace
            .foreground_restores
            .set(self.trace.foreground_restores.get() + 1);
    }
    fn restore_foreground_target_now(&self, target: Option<ForegroundWindowToken>) {
        self.trace.restored_paste_targets.borrow_mut().push(target);
        self.restore_foreground_now();
    }
    fn emit_paste_sound_cue_if_enabled(&self) {}
    fn commit_clip_usage(&self, _id: ClipItemId) {}
    fn paste_queue_snapshot(&self) -> PasteQueueSnapshot {
        self.trace.queue.borrow().snapshot()
    }
    fn reconcile_paste_queue(&self) {
        self.trace
            .reconcile_queue_calls
            .set(self.trace.reconcile_queue_calls.get() + 1);
    }
    fn advance_sequential_paste_queue(
        &self,
        expected: Option<cbx_ipc::host::QueuePasteGuard>,
    ) -> Result<QueueAdvanceOutcome, ClipboardXError> {
        self.trace.queue_guard.set(expected);
        if self.trace.fail_queue.get() {
            self.trace
                .toasts
                .borrow_mut()
                .push("synthetic queue failure".into());
            return Err(ClipboardXError::validation("queue unavailable"));
        }
        if self.trace.drop_queue_receipt.get() {
            let id = self.trace.queue.borrow().peek().expect("pending delivery");
            self.trace.deliveries.borrow_mut().push(id);
            self.trace
                .paste_handoff
                .set(self.trace.paste_handoff.get().next_write());
            self.trace
                .toasts
                .borrow_mut()
                .push(cbx_config::t!("queue.unconfirmed_toast").into_owned());
            return Err(ClipboardXError::validation("confirmation lost"));
        }
        let outcome = self.trace.queue.borrow_mut().advance();
        if let QueueAdvanceOutcome::Advanced { item_id, .. }
        | QueueAdvanceOutcome::Completed { item_id, .. } = outcome
        {
            self.trace.deliveries.borrow_mut().push(item_id);
            let mut handoff = self.trace.paste_handoff.get();
            handoff.watermark = handoff.watermark.wrapping_add(1);
            self.trace.paste_handoff.set(handoff);
        }
        Ok(outcome)
    }
    fn toggle_sequential_queue_recording(&self) -> bool {
        false
    }
    fn clear_sequential_paste_queue(&self) {}
    fn enqueue_sequential_paste(&self, ordered_ids: Vec<ClipItemId>) -> usize {
        ordered_ids.len()
    }
    fn notify_clip_deleted_for_queue(&self, _id: ClipItemId) {}
}
