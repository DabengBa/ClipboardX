//! Paste, copy and the sequential paste queue.
use cbx_domain::{
    ActivationOutcome, ActivationPrecondition, AutofillAction, CheckedActivationKind, ClipItemId,
    ClipboardPayload, ClipboardXError, ForegroundWindowToken, PlatformError,
    QuickPasteTargetOverride, VaultEntryId,
};
use cbx_shell_fsm::{PasteQueueSnapshot, QueueAdvanceOutcome};

/// Identifies the input session and its prepared auto-paste at panel callback emission.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PasteHandoff {
    pub session: u64,
    pub request: Option<u64>,
    pub target: Option<ForegroundWindowToken>,
    /// Latest request watermark, retained even when there is no pending request.
    pub watermark: u64,
}

impl PasteHandoff {
    /// The next clipboard write supersedes any pending delivery in this session.
    pub fn next_write(self) -> Self {
        Self {
            session: self.session,
            watermark: self.watermark.wrapping_add(1),
            ..Self::default()
        }
    }
}

/// Bind every occupied queue press before the shell changes focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueuePasteGuard {
    pub mode: cbx_domain::PasteActionMode,
    /// Only an immediate press can use compositor focus on tokenless platforms.
    pub immediate: bool,
    pub head_generation: u64,
    pub handoff: PasteHandoff,
    pub target: Option<ForegroundWindowToken>,
}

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
    /// Snapshots the prepared request when the panel emits its handoff callback.
    fn pending_paste_handoff(&self) -> PasteHandoff;
    /// Sends the matching queued paste after confirming its session and target.
    fn dispatch_pending_auto_paste(
        &self,
        handoff: PasteHandoff,
        target: Option<ForegroundWindowToken>,
    );
    /// Drops only the paste request identified by the callback.
    fn discard_pending_auto_paste(&self, handoff: PasteHandoff);
    /// Records the input session the shell currently runs.
    fn publish_input_session(&self, session: u64);
    /// Gives focus back to the remembered target immediately.
    fn restore_foreground_now(&self);
    /// Gives focus back to the target bound to this paste, without consulting a newer snapshot.
    fn restore_foreground_target_now(&self, target: Option<ForegroundWindowToken>);
    /// Plays the paste sound when enabled.
    fn emit_paste_sound_cue_if_enabled(&self);
    /// Records that `id` was used (move-to-top and frecency).
    fn commit_clip_usage(&self, id: ClipItemId);

    /// Current paste queue state.
    fn paste_queue_snapshot(&self) -> PasteQueueSnapshot;
    /// Drops queued items that no longer exist.
    fn reconcile_paste_queue(&self);
    /// A missing guard reports an empty press and never spends a later capture.
    fn advance_sequential_paste_queue(
        &self,
        expected: Option<QueuePasteGuard>,
    ) -> Result<QueueAdvanceOutcome, ClipboardXError>;
    /// Toggles capture-into-queue recording; returns the new state.
    fn toggle_sequential_queue_recording(&self) -> bool;
    /// Empties the queue.
    fn clear_sequential_paste_queue(&self);
    /// Replaces the queue with `ordered_ids`; returns the queue length.
    fn enqueue_sequential_paste(&self, ordered_ids: Vec<ClipItemId>) -> usize;
    /// Removes a deleted item from the queue.
    fn notify_clip_deleted_for_queue(&self, id: ClipItemId);
}
