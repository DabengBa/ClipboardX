//! Bounded dual-channel queue limits, byte-budget accounting, cancellation generations, and
//! observability metrics for [`crate::actor::CoreEngineActor`].

use arc_swap::ArcSwapOption;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};

use cbx_domain::{
    BatchDeleteCommand, CreateTextCommand, RestoreDeletedBatchCommand, UpdateItemTextCommand,
    VaultEntryDraft, VaultLockReason,
};
use cbx_storage::SyncBatchEvent;
use crossbeam_channel::{SendError, Sender, TrySendError};

use crate::engine::CoreEngine;

#[inline]
fn checked_acc(total: usize, add: usize) -> usize {
    total.saturating_add(add)
}

pub(crate) fn vector_bytes<T>(capacity: usize) -> usize {
    capacity.saturating_mul(std::mem::size_of::<T>())
}

pub(crate) fn string_list_bytes(capacity: usize, strings: &[String]) -> usize {
    strings
        .iter()
        .fold(vector_bytes::<String>(capacity), |total, s| {
            total.saturating_add(s.capacity())
        })
}

pub(crate) fn restore_bytes(
    capacity: usize,
    snapshots: &[cbx_domain::DeletedClipSnapshot],
) -> usize {
    let spare =
        vector_bytes::<cbx_domain::DeletedClipSnapshot>(capacity.saturating_sub(snapshots.len()));
    snapshots.iter().fold(spare, |total, snap| {
        total.saturating_add(snap.estimated_bytes())
    })
}

/// Conservative byte cost of a [`CreateTextCommand`] including command envelope and string buffers.
pub fn estimate_create_text_bytes(cmd: &CreateTextCommand) -> usize {
    let mut total = std::mem::size_of::<CreateTextCommand>();
    total = checked_acc(total, cmd.text.capacity());
    checked_acc(total, cmd.alias.capacity())
}

/// Conservative byte cost of an [`UpdateItemTextCommand`].
pub fn estimate_update_item_text_bytes(cmd: &UpdateItemTextCommand) -> usize {
    checked_acc(
        std::mem::size_of::<UpdateItemTextCommand>(),
        cmd.new_text.capacity(),
    )
}

/// Conservative byte cost of a [`BatchDeleteCommand`].
pub fn estimate_batch_delete_bytes(cmd: &BatchDeleteCommand) -> usize {
    let ids_bytes = cmd
        .ids
        .capacity()
        .saturating_mul(std::mem::size_of::<cbx_domain::ClipItemId>());
    checked_acc(std::mem::size_of::<BatchDeleteCommand>(), ids_bytes)
}

/// Conservative byte cost of a [`RestoreDeletedBatchCommand`], covering every snapshot's nested
/// text, tags, inline formats, canonical/native format blobs, and PNG thumbnail bytes.
pub fn estimate_restore_batch_bytes(cmd: &RestoreDeletedBatchCommand) -> usize {
    checked_acc(
        std::mem::size_of::<RestoreDeletedBatchCommand>(),
        restore_bytes(cmd.snapshots.capacity(), &cmd.snapshots),
    )
}

/// Conservative byte cost of a [`VaultEntryDraft`] covering all credential string fields.
pub fn estimate_vault_draft_bytes(draft: &VaultEntryDraft) -> usize {
    let mut total = std::mem::size_of::<VaultEntryDraft>();
    for len in [
        draft.title.capacity(),
        draft.username.capacity(),
        draft.password.capacity(),
        draft.login_url.capacity(),
        draft.totp_secret.capacity(),
        draft.note.capacity(),
    ] {
        total = checked_acc(total, len);
    }
    total
}

/// Overflow-checked conservative byte cost of a slice of [`SyncBatchEvent`]s covering envelopes,
/// metadata strings, tag vectors, inline format payloads, blob references, and group operations.
///
/// Returns `usize::MAX` as an explicit admission-rejection sentinel on arithmetic overflow.
pub fn estimate_sync_batch_events_bytes(events: &[SyncBatchEvent]) -> usize {
    fn checked_step(total: usize, add: usize) -> Option<usize> {
        total.checked_add(add)
    }

    let mut total = std::mem::size_of::<Vec<SyncBatchEvent>>();
    for ev in events {
        let Some(next) = (|| -> Option<usize> {
            let mut t = checked_step(total, std::mem::size_of::<SyncBatchEvent>())?;
            t = checked_step(t, ev.sync_uuid.len())?;
            t = checked_step(t, ev.hlc_clock.len())?;
            if let Some(clip) = &ev.clip {
                t = checked_step(t, std::mem::size_of::<cbx_storage::SyncClipEnvelope>())?;
                for len in [
                    clip.content_hash.len(),
                    clip.detected_lang.as_ref().map_or(0, String::len),
                    clip.preview_text.len(),
                    clip.search_text.len(),
                    clip.pinyin_index.len(),
                    clip.ocr_text.len(),
                    clip.alias.len(),
                    clip.derived_text.as_ref().map_or(0, String::len),
                    clip.group_name.as_ref().map_or(0, String::len),
                    clip.meta_json.len(),
                ] {
                    t = checked_step(t, len)?;
                }
                for tag in &clip.tags {
                    t = checked_step(t, std::mem::size_of::<String>())?;
                    t = checked_step(t, tag.len())?;
                }
                for fmt in &clip.formats {
                    t = checked_step(t, std::mem::size_of::<cbx_storage::SyncFormatPayload>())?;
                    t = checked_step(t, fmt.format_name.len())?;
                    t = checked_step(t, fmt.inline_data.as_ref().map_or(0, Vec::len))?;
                    t = checked_step(t, fmt.blob_hash.as_ref().map_or(0, String::len))?;
                }
            }
            if let Some(group_op) = &ev.group_op {
                t = checked_step(t, std::mem::size_of::<cbx_storage::SyncGroupOp>())?;
                match group_op {
                    cbx_storage::SyncGroupOp::Create { name }
                    | cbx_storage::SyncGroupOp::Delete { name } => {
                        t = checked_step(t, name.len())?;
                    }
                    cbx_storage::SyncGroupOp::Rename { from_name, to_name } => {
                        t = checked_step(t, from_name.len())?;
                        t = checked_step(t, to_name.len())?;
                    }
                }
            }
            Some(t)
        })() else {
            return usize::MAX;
        };
        total = next;
    }
    total
}

/// RAII lease holding an in-flight task's reserved payload bytes until the task finishes executing
/// or is dropped on cancellation/shutdown, ensuring every reservation is released exactly once.
pub(crate) struct InFlightByteGuard<'a> {
    accounting: &'a EngineQueueAccounting,
    cost: usize,
}

impl InFlightByteGuard<'_> {
    /// Settles the budget before waking the caller. The task has already consumed its input.
    pub(crate) fn reply<T>(self, tx: Sender<T>, response: T) -> Result<(), SendError<T>> {
        drop(self);
        tx.send(response)
    }
}

impl Drop for InFlightByteGuard<'_> {
    fn drop(&mut self) {
        self.accounting.release_bytes(self.cost);
    }
}

/// Default capacity of the priority control channel (visibility, vault lock, cancel, shutdown).
pub const ENGINE_CONTROL_QUEUE_CAPACITY: usize = 64;

/// Default capacity of the bounded work channel (queries, interactive writes, background jobs).
pub const ENGINE_WORK_QUEUE_CAPACITY: usize = 256;

/// Default cumulative payload byte budget across all queued work items (`64 MiB`).
pub const ENGINE_WORK_QUEUE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Explicit capacity and byte-budget limits governing [`crate::actor::CoreEngineActor`] queues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineQueueLimits {
    pub control_capacity: usize,
    pub work_capacity: usize,
    pub work_max_bytes: usize,
}

impl Default for EngineQueueLimits {
    fn default() -> Self {
        Self {
            control_capacity: ENGINE_CONTROL_QUEUE_CAPACITY,
            work_capacity: ENGINE_WORK_QUEUE_CAPACITY,
            work_max_bytes: ENGINE_WORK_QUEUE_MAX_BYTES,
        }
    }
}

/// Priority and cancellation class of a queued engine work item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineTaskClass {
    /// View query: rejected immediately with `QueueFull` under backpressure.
    Query,
    /// Accepted user/capture write: once enqueued, must run to a terminal reply before shutdown.
    InteractiveWrite,
    /// Low-priority background work (OCR writeback, memory trim, fire-and-forget filter):
    /// rejected under backpressure and skipped immediately on cancellation or shutdown.
    BackgroundWork,
}

/// Read-only snapshot of bounded queue peaks, rejections, cancellations, and completed writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EngineQueueMetricsSnapshot {
    pub control_capacity: usize,
    pub work_capacity: usize,
    pub work_max_bytes: usize,
    pub work_current_depth: usize,
    pub work_peak_depth: usize,
    pub work_current_bytes: usize,
    pub work_peak_bytes: usize,
    pub rejected_queries: u64,
    pub rejected_writes: u64,
    pub rejected_background: u64,
    pub cancelled_tasks: u64,
    pub completed_writes: u64,
}

/// High-priority control commands processed strictly ahead of queued work items.
pub(crate) enum ControlCommand {
    Visibility,
    LockVault,
    CancelBackground,
    WalCheckpointTruncate(Sender<()>),
    Shutdown,
}

/// Actor work that can settle its byte reservation before publishing a result.
pub(crate) type ReservedEngineTask = Box<dyn FnOnce(&mut CoreEngine, InFlightByteGuard<'_>) + Send>;

/// Work item enqueued on the bounded work channel with explicit class, byte cost, and cancel epoch.
pub(crate) struct WorkEnvelope {
    pub(crate) class: EngineTaskClass,
    pub(crate) estimated_bytes: usize,
    pub(crate) cancel_gen: u64,
    pub(crate) task: ReservedEngineTask,
}

/// Reason a work item could not enter the bounded engine queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnqueueReject {
    QueueFull,
    ByteBudgetExceeded,
    EngineClosed,
}

/// Lock-free accounting and cancellation state shared between producers and the engine loop.
pub(crate) struct EngineQueueAccounting {
    limits: EngineQueueLimits,
    cancel_generation: AtomicU64,
    work_depth: AtomicUsize,
    work_peak_depth: AtomicUsize,
    work_bytes: AtomicUsize,
    work_peak_bytes: AtomicUsize,
    rejected_queries: AtomicU64,
    rejected_writes: AtomicU64,
    rejected_background: AtomicU64,
    cancelled_tasks: AtomicU64,
    completed_writes: AtomicU64,
}

impl EngineQueueAccounting {
    pub(crate) fn new(limits: EngineQueueLimits) -> Self {
        Self {
            limits,
            cancel_generation: AtomicU64::new(0),
            work_depth: AtomicUsize::new(0),
            work_peak_depth: AtomicUsize::new(0),
            work_bytes: AtomicUsize::new(0),
            work_peak_bytes: AtomicUsize::new(0),
            rejected_queries: AtomicU64::new(0),
            rejected_writes: AtomicU64::new(0),
            rejected_background: AtomicU64::new(0),
            cancelled_tasks: AtomicU64::new(0),
            completed_writes: AtomicU64::new(0),
        }
    }

    pub(crate) fn limits(&self) -> EngineQueueLimits {
        self.limits
    }

    pub(crate) fn bump_cancel_generation(&self) -> u64 {
        self.cancel_generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub(crate) fn current_cancel_generation(&self) -> u64 {
        self.cancel_generation.load(Ordering::Acquire)
    }

    pub(crate) fn record_cancelled(&self) {
        self.cancelled_tasks.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_completed_write(&self) {
        self.completed_writes.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_rejection(&self, class: EngineTaskClass) {
        match class {
            EngineTaskClass::Query => {
                self.rejected_queries.fetch_add(1, Ordering::Relaxed);
            }
            EngineTaskClass::InteractiveWrite => {
                self.rejected_writes.fetch_add(1, Ordering::Relaxed);
            }
            EngineTaskClass::BackgroundWork => {
                self.rejected_background.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Reserves byte budget and enqueues `envelope` via non-blocking `try_send`.
    pub(crate) fn try_enqueue(
        &self,
        ingress: &ArcSwapOption<Sender<WorkEnvelope>>,
        envelope: WorkEnvelope,
    ) -> Result<(), EnqueueReject> {
        let class = envelope.class;
        // A live sender pins the drain until this admission publishes or rolls back.
        let Some(tx) = ingress.load_full() else {
            self.record_rejection(class);
            return Err(EnqueueReject::EngineClosed);
        };

        self.publish_admitted(tx, envelope)
    }

    pub(crate) fn publish_admitted(
        &self,
        tx: std::sync::Arc<Sender<WorkEnvelope>>,
        envelope: WorkEnvelope,
    ) -> Result<(), EnqueueReject> {
        let class = envelope.class;
        if !self.try_reserve_slot() {
            self.record_rejection(class);
            drop(tx);
            return Err(EnqueueReject::QueueFull);
        }

        let cost = envelope.estimated_bytes;
        if !self.try_reserve_bytes(cost) {
            self.work_depth.fetch_sub(1, Ordering::AcqRel);
            self.record_rejection(class);
            drop(tx);
            return Err(EnqueueReject::ByteBudgetExceeded);
        }

        let outcome = tx.try_send(envelope);
        let rejection = match &outcome {
            Ok(()) => return Ok(()),
            Err(TrySendError::Full(_)) => EnqueueReject::QueueFull,
            Err(TrySendError::Disconnected(_)) => EnqueueReject::EngineClosed,
        };
        self.work_depth.fetch_sub(1, Ordering::AcqRel);
        self.release_bytes(cost);
        self.record_rejection(class);
        // Release admission before dropping user captures that may initiate shutdown.
        drop(tx);
        Err(rejection)
    }

    /// Decrements queued task depth when popped by the engine loop and returns an RAII
    /// [`InFlightByteGuard`] that retains the reserved byte budget until the task finishes
    /// executing or is dropped on cancellation/shutdown.
    pub(crate) fn on_dequeue_for_execution(&self, estimated_bytes: usize) -> InFlightByteGuard<'_> {
        self.work_depth.fetch_sub(1, Ordering::AcqRel);
        InFlightByteGuard {
            accounting: self,
            cost: estimated_bytes,
        }
    }

    pub(crate) fn snapshot(&self) -> EngineQueueMetricsSnapshot {
        EngineQueueMetricsSnapshot {
            control_capacity: self.limits.control_capacity,
            work_capacity: self.limits.work_capacity,
            work_max_bytes: self.limits.work_max_bytes,
            work_current_depth: self.work_depth.load(Ordering::Acquire),
            work_peak_depth: self.work_peak_depth.load(Ordering::Acquire),
            work_current_bytes: self.work_bytes.load(Ordering::Acquire),
            work_peak_bytes: self.work_peak_bytes.load(Ordering::Acquire),
            rejected_queries: self.rejected_queries.load(Ordering::Relaxed),
            rejected_writes: self.rejected_writes.load(Ordering::Relaxed),
            rejected_background: self.rejected_background.load(Ordering::Relaxed),
            cancelled_tasks: self.cancelled_tasks.load(Ordering::Relaxed),
            completed_writes: self.completed_writes.load(Ordering::Relaxed),
        }
    }

    fn try_reserve_slot(&self) -> bool {
        let max_depth = self.limits.work_capacity.max(1);
        let mut cur = self.work_depth.load(Ordering::Acquire);
        loop {
            if cur >= max_depth {
                return false;
            }
            let next = cur + 1;
            match self.work_depth.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    update_atomic_max(&self.work_peak_depth, next);
                    return true;
                }
                Err(observed) => cur = observed,
            }
        }
    }

    fn try_reserve_bytes(&self, cost: usize) -> bool {
        if cost == 0 {
            return true;
        }
        let max_bytes = self.limits.work_max_bytes;
        if cost == usize::MAX || cost > max_bytes {
            return false;
        }
        let mut cur = self.work_bytes.load(Ordering::Acquire);
        loop {
            let Some(next) = cur.checked_add(cost) else {
                return false;
            };
            if next > max_bytes {
                return false;
            }
            match self.work_bytes.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    update_atomic_max(&self.work_peak_bytes, next);
                    return true;
                }
                Err(observed) => cur = observed,
            }
        }
    }

    fn release_bytes(&self, cost: usize) {
        if cost > 0 {
            self.work_bytes.fetch_sub(cost, Ordering::AcqRel);
        }
    }
}

fn update_atomic_max(slot: &AtomicUsize, candidate: usize) {
    let mut prev = slot.load(Ordering::Acquire);
    while candidate > prev {
        match slot.compare_exchange_weak(prev, candidate, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(observed) => prev = observed,
        }
    }
}

/// Explicit receipt returned immediately by [`crate::CoreEngineActor::lock_vault_with_receipt`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultLockReceipt {
    /// Read authorization was revoked immediately via `VaultEpoch` bump and the coalesced lock
    /// request `request_gen` is guaranteed to execute on the single writer without requiring
    /// extra control messages.
    Accepted {
        request_gen: u64,
        control_wakeup_queued: bool,
    },
    /// The actor control channel was already closed; local read authorization remains revoked,
    /// and the caller must not assume the actor executed the lock.
    Closed { reason: String },
}

impl VaultLockReceipt {
    /// Returns `true` when the actor accepted the coalesced lock request.
    pub const fn is_accepted(&self) -> bool {
        matches!(self, Self::Accepted { .. })
    }
}

/// Lock-free observable status of the actor's coalesced vault-lock control channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultLockControlState {
    pub desired_gen: u64,
    pub applied_gen: u64,
    pub real_lock_executions: u64,
    pub last_error: Option<String>,
    pub closed: bool,
}

/// Coalesced atomic control state ensuring high-priority lock-vault and shutdown requests never
/// block on a saturated control channel and always converge once the writer unblocks.
#[derive(Debug, Default)]
pub(crate) struct PendingControlState {
    lock_vault_desired_gen: AtomicU64,
    lock_vault_applied_gen: AtomicU64,
    lock_reason: AtomicU8,
    real_lock_executions: AtomicU64,
    lock_vault_last_error: std::sync::Mutex<Option<String>>,
    shutdown_requested: AtomicBool,
    actor_closed: AtomicBool,
}

impl PendingControlState {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set_lock_reason(&self, reason: VaultLockReason) {
        self.lock_reason.store(reason.to_u8(), Ordering::SeqCst);
    }

    pub(crate) fn lock_reason(&self) -> VaultLockReason {
        VaultLockReason::from_u8(self.lock_reason.load(Ordering::SeqCst))
    }

    pub(crate) fn allows_auto_trusted_unlock(&self) -> bool {
        self.lock_reason().allows_auto_trusted_unlock()
    }

    pub(crate) fn request_lock_vault_with_reason(&self, reason: VaultLockReason) -> u64 {
        self.lock_reason.store(reason.to_u8(), Ordering::SeqCst);
        self.lock_vault_desired_gen
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1)
    }

    pub(crate) fn desired_lock_gen(&self) -> u64 {
        self.lock_vault_desired_gen.load(Ordering::SeqCst)
    }

    pub(crate) fn applied_lock_gen(&self) -> u64 {
        self.lock_vault_applied_gen.load(Ordering::Acquire)
    }

    pub(crate) fn mark_lock_applied(&self, applied_up_to: u64, executed_real_lock: bool) {
        if executed_real_lock {
            self.real_lock_executions.fetch_add(1, Ordering::AcqRel);
        }
        let mut cur = self.lock_vault_applied_gen.load(Ordering::Acquire);
        while applied_up_to > cur {
            match self.lock_vault_applied_gen.compare_exchange_weak(
                cur,
                applied_up_to,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(observed) => cur = observed,
            }
        }
    }

    pub(crate) fn set_lock_error(&self, err: Option<String>) {
        if let Ok(mut slot) = self.lock_vault_last_error.lock() {
            *slot = err;
        }
    }

    pub(crate) fn request_shutdown(&self) {
        self.shutdown_requested.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_shutdown_requested(&self) -> bool {
        self.shutdown_requested.load(Ordering::SeqCst)
    }

    pub(crate) fn mark_closed(&self) {
        self.actor_closed.store(true, Ordering::Release);
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.actor_closed.load(Ordering::Acquire)
    }

    pub(crate) fn snapshot(&self) -> VaultLockControlState {
        VaultLockControlState {
            desired_gen: self.desired_lock_gen(),
            applied_gen: self.applied_lock_gen(),
            real_lock_executions: self.real_lock_executions.load(Ordering::Acquire),
            last_error: self
                .lock_vault_last_error
                .lock()
                .ok()
                .and_then(|slot| slot.clone()),
            closed: self.is_closed(),
        }
    }
}

/// Explicit receipt returned immediately by [`crate::CoreEngineActor::set_ui_visible_with_receipt`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisibilityUpdateReceipt {
    /// The latest desired visibility generation was recorded atomically and will converge on
    /// the single-writer actor without requiring any subsequent notification.
    Accepted {
        desired_gen: u64,
        desired_visible: bool,
        control_wakeup_queued: bool,
    },
    /// The actor control channel was already closed; the latest desired generation was recorded
    /// locally, and the caller must not assume the actor applied it.
    Closed {
        desired_gen: u64,
        desired_visible: bool,
        reason: String,
    },
}

impl VisibilityUpdateReceipt {
    /// Returns `true` when the actor accepted the coalesced visibility update.
    pub const fn is_accepted(&self) -> bool {
        matches!(self, Self::Accepted { .. })
    }
}

/// Lock-free, side-effect-free snapshot of the actor's coalesced visibility control state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibilityControlState {
    pub desired_visible: bool,
    pub desired_gen: u64,
    pub applied_visible: bool,
    pub applied_gen: u64,
    pub engine_visible: bool,
    pub apply_executions: u64,
    pub loop_wakeups: u64,
    pub last_error: Option<String>,
    pub closed: bool,
}

#[inline]
const fn pack_visibility(generation: u64, visible: bool) -> u64 {
    (generation << 1) | (visible as u64)
}

#[inline]
const fn unpack_visibility(packed: u64) -> (u64, bool) {
    (packed >> 1, (packed & 1) != 0)
}

/// Coalesces rapid UI visibility transitions into a single linearizable generation-stamped
/// atomic state so summoning or hiding the panel never blocks on the single-writer engine
/// thread and never drops the final transition under control-channel saturation or
/// producer/consumer wakeup-flag interleavings.
pub(crate) struct VisibilityCoalescer {
    packed_desired: AtomicU64,
    packed_applied: AtomicU64,
    engine_visible: AtomicBool,
    wakeup_queued: AtomicBool,
    apply_executions: AtomicU64,
    loop_wakeups: AtomicU64,
    last_error: std::sync::Mutex<Option<String>>,
    closed: AtomicBool,
}

impl VisibilityCoalescer {
    pub(crate) fn new(initial_visible: bool) -> Self {
        let initial = pack_visibility(0, initial_visible);
        Self {
            packed_desired: AtomicU64::new(initial),
            packed_applied: AtomicU64::new(initial),
            engine_visible: AtomicBool::new(initial_visible),
            wakeup_queued: AtomicBool::new(false),
            apply_executions: AtomicU64::new(0),
            loop_wakeups: AtomicU64::new(0),
            last_error: std::sync::Mutex::new(None),
            closed: AtomicBool::new(false),
        }
    }

    /// Atomically advances the desired visibility generation with `visible` and returns
    /// `(desired_gen, should_send_wakeup)`.
    ///
    /// Uses `SeqCst` ordering paired with the consumer's clear-then-recheck sequence in
    /// [`Self::drain_into`] so no concurrent transition can be lost between reading the desired
    /// state and clearing `wakeup_queued`.
    pub(crate) fn record_desired(&self, visible: bool) -> (u64, bool) {
        let mut cur = self.packed_desired.load(Ordering::SeqCst);
        let desired_gen = loop {
            let (cur_gen, _) = unpack_visibility(cur);
            let next_gen = cur_gen.saturating_add(1);
            let next_packed = pack_visibility(next_gen, visible);
            match self.packed_desired.compare_exchange_weak(
                cur,
                next_packed,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break next_gen,
                Err(observed) => cur = observed,
            }
        };
        let should_wake = self
            .wakeup_queued
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        (desired_gen, should_wake)
    }

    /// Atomically records `visible`, attempts a non-blocking control-channel wakeup when needed,
    /// and returns an explicit receipt distinguishing acceptance from a closed actor.
    pub(crate) fn notify_control(
        &self,
        visible: bool,
        control_tx: &Sender<ControlCommand>,
        control_state: &PendingControlState,
        closed_reason: impl FnOnce() -> String,
    ) -> VisibilityUpdateReceipt {
        let (desired_gen, should_wake) = self.record_desired(visible);
        if self.is_closed() || control_state.is_closed() {
            self.clear_wakeup_queued();
            return VisibilityUpdateReceipt::Closed {
                desired_gen,
                desired_visible: visible,
                reason: closed_reason(),
            };
        }
        if !should_wake {
            if self.is_closed() && self.applied_generation() < desired_gen {
                return VisibilityUpdateReceipt::Closed {
                    desired_gen,
                    desired_visible: visible,
                    reason: closed_reason(),
                };
            }
            return VisibilityUpdateReceipt::Accepted {
                desired_gen,
                desired_visible: visible,
                control_wakeup_queued: false,
            };
        }
        match control_tx.try_send(ControlCommand::Visibility) {
            Ok(()) => {
                if self.is_closed() && self.applied_generation() < desired_gen {
                    VisibilityUpdateReceipt::Closed {
                        desired_gen,
                        desired_visible: visible,
                        reason: closed_reason(),
                    }
                } else {
                    VisibilityUpdateReceipt::Accepted {
                        desired_gen,
                        desired_visible: visible,
                        control_wakeup_queued: true,
                    }
                }
            }
            Err(TrySendError::Full(_)) => {
                // Control channel already holds queued control signals that will wake the actor
                // loop, which unconditionally drains coalesced visibility on every cycle.
                self.clear_wakeup_queued();
                if self.is_closed() && self.applied_generation() < desired_gen {
                    VisibilityUpdateReceipt::Closed {
                        desired_gen,
                        desired_visible: visible,
                        reason: closed_reason(),
                    }
                } else {
                    VisibilityUpdateReceipt::Accepted {
                        desired_gen,
                        desired_visible: visible,
                        control_wakeup_queued: false,
                    }
                }
            }
            Err(TrySendError::Disconnected(_)) => {
                self.clear_wakeup_queued();
                self.mark_closed();
                control_state.mark_closed();
                VisibilityUpdateReceipt::Closed {
                    desired_gen,
                    desired_visible: visible,
                    reason: closed_reason(),
                }
            }
        }
    }

    /// Clears `wakeup_queued` after a non-blocking control send failed because the channel was
    /// full or disconnected; existing queued control commands will still trigger `drain_into`.
    pub(crate) fn clear_wakeup_queued(&self) {
        self.wakeup_queued.store(false, Ordering::SeqCst);
    }

    /// Drains the latest coalesced visibility generation into `engine` inside the single-writer
    /// actor loop until `applied_gen == desired_gen` and `wakeup_queued` is cleanly released.
    pub(crate) fn drain_into(&self, engine: &mut crate::CoreEngine) {
        self.drain_with_apply(
            |desired| {
                let res = engine.set_ui_visible(desired);
                (res, engine.is_ui_visible())
            },
            || {},
            || {},
        );
    }

    fn drain_with_apply<F, H1, H2>(
        &self,
        mut apply_fn: F,
        mut after_read_hook: H1,
        mut after_clear_hook: H2,
    ) where
        F: FnMut(bool) -> (Result<(), cbx_domain::ClipboardXError>, bool),
        H1: FnMut(),
        H2: FnMut(),
    {
        let initial_desired_gen = unpack_visibility(self.packed_desired.load(Ordering::SeqCst)).0;
        let initial_applied_gen = unpack_visibility(self.packed_applied.load(Ordering::Acquire)).0;
        if initial_desired_gen <= initial_applied_gen && !self.wakeup_queued.load(Ordering::SeqCst)
        {
            return;
        }

        loop {
            let desired_packed = self.packed_desired.load(Ordering::SeqCst);
            let (desired_gen, desired_visible) = unpack_visibility(desired_packed);
            after_read_hook();

            let applied_gen = unpack_visibility(self.packed_applied.load(Ordering::Acquire)).0;
            if desired_gen > applied_gen {
                let (res, actual_visible) = apply_fn(desired_visible);
                match res {
                    Ok(()) => self.set_last_error(None),
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            desired = desired_visible,
                            desired_gen,
                            "CoreEngineActor coalesced set_ui_visible failed"
                        );
                        self.set_last_error(Some(err.to_string()));
                    }
                }
                self.apply_executions.fetch_add(1, Ordering::AcqRel);
                self.engine_visible.store(actual_visible, Ordering::Release);
                self.packed_applied.store(
                    pack_visibility(desired_gen, desired_visible),
                    Ordering::Release,
                );
            }

            self.wakeup_queued.store(false, Ordering::SeqCst);
            after_clear_hook();

            let recheck_gen = unpack_visibility(self.packed_desired.load(Ordering::SeqCst)).0;
            let current_applied_gen =
                unpack_visibility(self.packed_applied.load(Ordering::Acquire)).0;
            if recheck_gen <= current_applied_gen {
                break;
            }
            if self
                .wakeup_queued
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                // Another producer already claimed the wakeup slot while we loop to apply the
                // newer generation directly; any follow-up control wakeup will be a no-op.
            }
        }
    }

    pub(crate) fn sync_engine_visible(&self, visible: bool) {
        self.engine_visible.store(visible, Ordering::Release);
    }

    pub(crate) fn record_loop_wakeup(&self) {
        self.loop_wakeups.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn mark_closed(&self) {
        self.closed.store(true, Ordering::Release);
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(crate) fn generation(&self) -> u64 {
        unpack_visibility(self.packed_desired.load(Ordering::Acquire)).0
    }

    pub(crate) fn applied_generation(&self) -> u64 {
        unpack_visibility(self.packed_applied.load(Ordering::Acquire)).0
    }

    pub(crate) fn snapshot(&self) -> VisibilityControlState {
        let (desired_gen, desired_visible) =
            unpack_visibility(self.packed_desired.load(Ordering::Acquire));
        let (applied_gen, applied_visible) =
            unpack_visibility(self.packed_applied.load(Ordering::Acquire));
        VisibilityControlState {
            desired_visible,
            desired_gen,
            applied_visible,
            applied_gen,
            engine_visible: self.engine_visible.load(Ordering::Acquire),
            apply_executions: self.apply_executions.load(Ordering::Acquire),
            loop_wakeups: self.loop_wakeups.load(Ordering::Acquire),
            last_error: self.last_error.lock().ok().and_then(|slot| slot.clone()),
            closed: self.is_closed(),
        }
    }

    fn set_last_error(&self, err: Option<String>) {
        if let Ok(mut slot) = self.last_error.lock() {
            *slot = err;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalescer_interleaving_around_read_and_clear_always_converges_to_final_state() {
        let sequences: &[&[bool]] = &[
            &[false],
            &[true],
            &[false, true],
            &[true, false],
            &[false, true, false],
            &[true, false, true],
            &[false, false, true, true],
            &[true, true, false, false],
        ];

        for &initial in &[false, true] {
            for &after_read_seq in sequences {
                for &after_clear_seq in sequences {
                    let coalescer = VisibilityCoalescer::new(initial);
                    let mut engine_visible = initial;
                    let mut observed_history = Vec::new();
                    let _ = coalescer.record_desired(!initial);

                    let mut read_injected = false;
                    let mut clear_injected = false;
                    let expected_final = std::cell::Cell::new(!initial);
                    let extra_wakeup_claimed = std::cell::Cell::new(false);

                    coalescer.drain_with_apply(
                        |desired| {
                            engine_visible = desired;
                            observed_history.push(desired);
                            (Ok(()), engine_visible)
                        },
                        || {
                            if !read_injected {
                                read_injected = true;
                                for &v in after_read_seq {
                                    let (_, wake) = coalescer.record_desired(v);
                                    if wake {
                                        extra_wakeup_claimed.set(true);
                                    }
                                    expected_final.set(v);
                                }
                            }
                        },
                        || {
                            if !clear_injected {
                                clear_injected = true;
                                for &v in after_clear_seq {
                                    let (_, wake) = coalescer.record_desired(v);
                                    if wake {
                                        extra_wakeup_claimed.set(true);
                                    }
                                    expected_final.set(v);
                                }
                            }
                        },
                    );

                    let expected = expected_final.get();
                    // Even if an extra control wakeup arrives later, draining again must be an
                    // idempotent no-op with zero state regression.
                    let state_before_noop = coalescer.snapshot();
                    assert_eq!(state_before_noop.applied_gen, state_before_noop.desired_gen);
                    assert_eq!(state_before_noop.applied_visible, expected);
                    assert_eq!(state_before_noop.engine_visible, expected);
                    assert_eq!(engine_visible, expected);

                    let apply_count_before = state_before_noop.apply_executions;
                    if extra_wakeup_claimed.get() {
                        coalescer.drain_with_apply(
                            |desired| {
                                engine_visible = desired;
                                (Ok(()), engine_visible)
                            },
                            || {},
                            || {},
                        );
                    }
                    let state_after_noop = coalescer.snapshot();
                    assert_eq!(state_after_noop.apply_executions, apply_count_before);
                    assert_eq!(state_after_noop.engine_visible, expected);
                    assert_eq!(state_after_noop.applied_gen, state_after_noop.desired_gen);
                }
            }
        }
    }

    #[test]
    fn counterexample_byte_budget_rejects_overflow_and_releases_once_on_drop() {
        let accounting = EngineQueueAccounting::new(EngineQueueLimits {
            control_capacity: 4,
            work_capacity: 4,
            work_max_bytes: usize::MAX,
        });
        assert!(accounting.try_reserve_bytes(1024));
        // cur (1024) + usize::MAX overflows checked_add -> MUST be rejected even when max_bytes == usize::MAX.
        assert!(!accounting.try_reserve_bytes(usize::MAX));
        assert!(!accounting.try_reserve_bytes(usize::MAX - 512));
        assert_eq!(accounting.snapshot().work_current_bytes, 1024);
        accounting.release_bytes(1024);
        assert_eq!(accounting.snapshot().work_current_bytes, 0);

        // Verify RAII guard releases reserved bytes strictly on drop.
        let (tx, rx) = crossbeam_channel::bounded(4);
        let tx = ArcSwapOption::from_pointee(tx);
        accounting
            .try_enqueue(
                &tx,
                WorkEnvelope {
                    class: EngineTaskClass::InteractiveWrite,
                    estimated_bytes: 2048,
                    cancel_gen: 0,
                    task: Box::new(|_, _reservation| {}),
                },
            )
            .expect("enqueue");
        assert_eq!(accounting.snapshot().work_current_depth, 1);
        assert_eq!(accounting.snapshot().work_current_bytes, 2048);
        let env = rx.recv().expect("recv");
        {
            let _guard = accounting.on_dequeue_for_execution(env.estimated_bytes);
            assert_eq!(accounting.snapshot().work_current_depth, 0);
            assert_eq!(accounting.snapshot().work_current_bytes, 2048);
        }
        assert_eq!(accounting.snapshot().work_current_bytes, 0);
    }
}
