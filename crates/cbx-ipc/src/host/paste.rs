//! Paste, copy and the sequential paste queue.
use cbx_domain::{
    ActivationOutcome, ActivationPrecondition, AutofillAction, CheckedActivationKind, ClipItemId,
    ClipboardPayload, ClipboardXError, PlatformError, QuickPasteTargetOverride, VaultEntryId,
};
use cbx_shell_fsm::{PasteQueueSnapshot, QueueAdvanceOutcome};

/// Narrow clipboard copy surface for preview consumers without secret-clipboard or autofill
/// authority.
pub trait PreviewCopyPort {
    /// Copies text that is not a history item.
    fn execute_raw_text_copy_only(&self, plain: String) -> Result<(), PlatformError>;
    /// Writes `payload` to the clipboard and plays the copy cue.
    fn write_clipboard_with_copy_cue(
        &self,
        payload: &ClipboardPayload,
    ) -> Result<(), PlatformError>;
}

/// Writes to the clipboard, pastes into the remembered target and drives the paste queue.
pub trait PastePort: PreviewCopyPort {
    /// Verifies authorization epochs, persisted item version, and foreground target immediately
    /// before executing any clipboard write, usage commit, or Stage-2 synthetic keystroke.
    fn execute_checked_activation(
        &self,
        kind: CheckedActivationKind,
        precondition: ActivationPrecondition,
    ) -> ActivationOutcome;
    /// Pastes `id` (plain text when `shift_held` and the config say so), or only copies it.
    fn execute_paste(
        &self,
        id: ClipItemId,
        shift_held: bool,
        copy_only: bool,
    ) -> Result<(), ClipboardXError>;
    /// Pastes `id` with an explicit plain-text decision, or only copies it.
    fn execute_paste_with_mode(
        &self,
        id: ClipItemId,
        effective_plain: bool,
        copy_only: bool,
    ) -> Result<(), ClipboardXError>;
    /// Pastes text that is not a history item.
    fn execute_raw_text_paste(&self, plain: String) -> Result<(), PlatformError>;
    /// Writes a secret through the confidential clipboard channel.
    fn write_vault_secret_to_clipboard(
        &self,
        id: VaultEntryId,
        field: cbx_domain::VaultCopyField,
        epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) -> Result<bool, ClipboardXError>;
    /// Autofills the vault entry `id` into the remembered target.
    fn execute_vault_autofill(
        &self,
        id: VaultEntryId,
        action: AutofillAction,
        epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    );
    /// Pastes history slot `slot` (1..=9) without opening the panel.
    fn execute_quick_paste_slot(&self, slot: u8, target_override: Option<QuickPasteTargetOverride>);
    /// Sends the paste keystroke queued for input `session`; it is dropped if the shell has
    /// started another session by the time the paste worker reaches it.
    fn dispatch_pending_auto_paste(&self, session: u64);
    /// Drops the queued paste keystroke.
    fn discard_pending_auto_paste(&self);
    /// Records the input session the shell currently runs.
    fn publish_input_session(&self, session: u64);
    /// Gives focus back to the remembered target immediately.
    fn restore_foreground_now(&self);
    /// Plays the paste sound when enabled.
    fn emit_paste_sound_cue_if_enabled(&self);
    /// Records that `id` was used (move-to-top and frecency).
    fn commit_clip_usage(&self, id: ClipItemId);

    /// Current paste queue state.
    fn paste_queue_snapshot(&self) -> PasteQueueSnapshot;
    /// Drops queued items that no longer exist.
    fn reconcile_paste_queue(&self);
    /// Pastes the next queued item.
    fn advance_sequential_paste_queue(&self) -> Result<QueueAdvanceOutcome, ClipboardXError>;
    /// Toggles capture-into-queue recording; returns the new state.
    fn toggle_sequential_queue_recording(&self) -> bool;
    /// Empties the queue.
    fn clear_sequential_paste_queue(&self);
    /// Replaces the queue with `ordered_ids`; returns the queue length.
    fn enqueue_sequential_paste(&self, ordered_ids: Vec<ClipItemId>) -> usize;
    /// Removes a deleted item from the queue.
    fn notify_clip_deleted_for_queue(&self, id: ClipItemId);
}
