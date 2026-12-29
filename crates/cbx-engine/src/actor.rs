//! Background single-writer engine actor ([`CoreEngineActor`]) decoupling UI threads from
//! SQLite locks via a compact closure command channel ([`EngineCommand`]).

use arc_swap::ArcSwapOption;
use cbx_domain::{
    BatchDeleteCommand, BatchDeleteOutcome, BatchRestoreOutcome, CbxExportStats, CbxImportStats,
    CommandId, CreateTextCommand, CreateVaultEntryCommand, DatasetEpoch, DeleteItemCommand,
    DeleteItemSummary, DeleteVaultEntryCommand, DeletedClipSnapshot, FirstScreenProjection,
    PinItemCommand, ProjectionHealth, ProjectionRevision, QueryGeneration, QueryOutcome,
    QueryRejectReason, QueryRequest, RenderSnapshot, RestoreDeletedBatchCommand, SyncApplyReceipt,
    UndoCaptureBudget, UpdateItemTextCommand, UpdateVaultEntryCommand, ViewFilterState,
    WriteOutcome, WriteRejectReason,
};
mod preview;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cbx_domain::{
    AppConfig, CapturedClipboardEvent, ClipItem, ClipItemId, ClipboardPayload, ClipboardWriteBatch,
    ClipboardXError, FilterTab, GroupId, OsKind, PinMoveDirection, StorageError, VaultEntryDraft,
    VaultEntryId, VaultSecretDetail,
};
use crossbeam_channel::{Receiver, Sender};
use zeroize::Zeroizing;

use crate::actor_queue::{
    ControlCommand, EngineQueueAccounting, EngineQueueLimits, EngineQueueMetricsSnapshot,
    EngineTaskClass, EnqueueReject, PendingControlState, ReservedEngineTask, VisibilityCoalescer,
    VisibilityControlState, VisibilityUpdateReceipt, WorkEnvelope,
};
use crate::clip_ops::load_merged_plain_text;
pub use crate::engine::{CoreEngine, EngineWakeup};
use crate::snapshot::{SnapshotReadHandle, SnapshotRevocationGate};

type BoxedEngineTask = Box<dyn FnOnce(&mut CoreEngine) + Send + 'static>;

/// Compact serialized command envelope processed sequentially by [`CoreEngineActor`].
pub enum EngineCommand {
    Task(BoxedEngineTask),
    Shutdown,
}

/// Background single-writer engine actor handle keeping UI threads completely decoupled
/// from SQLite locks while offering lock-free [`SnapshotReadHandle`] reads and typed RPC helpers.
#[derive(Clone)]
pub struct CoreEngineActor {
    pub(crate) control_tx: Sender<ControlCommand>,
    pub(crate) work_tx: Arc<ArcSwapOption<Sender<WorkEnvelope>>>,
    pub(crate) accounting: Arc<EngineQueueAccounting>,
    pub(crate) control_state: Arc<PendingControlState>,
    pub(crate) snapshot: SnapshotReadHandle,
    visibility: Arc<VisibilityCoalescer>,
    worker: Arc<Mutex<Option<JoinHandle<()>>>>,
    pub(crate) vault_auth_hook: Arc<Mutex<Option<crate::actor_vault::VaultAuthStageHook>>>,
    #[cfg(feature = "sync")]
    sync_mutex: Arc<Mutex<()>>,
    #[cfg(feature = "sync")]
    sync_session: Arc<Mutex<crate::service_sync::EngineSyncSessionState>>,
}

impl CoreEngineActor {
    /// Spawns a dedicated background worker thread owning `engine` with default queue limits.
    pub fn spawn(engine: CoreEngine) -> Result<Self, ClipboardXError> {
        Self::spawn_with_limits(engine, EngineQueueLimits::default())
    }

    /// Spawns a dedicated background worker thread owning `engine` with explicit queue capacity
    /// and byte-budget limits.
    pub fn spawn_with_limits(
        engine: CoreEngine,
        limits: EngineQueueLimits,
    ) -> Result<Self, ClipboardXError> {
        let snapshot = engine.snapshot_handle();
        let visibility = Arc::new(VisibilityCoalescer::new(engine.is_ui_visible()));
        let accounting = Arc::new(EngineQueueAccounting::new(limits));
        let control_state = Arc::new(PendingControlState::new());
        let (control_tx, control_rx) = crossbeam_channel::bounded(limits.control_capacity.max(4));
        let (work_tx, work_rx) = crossbeam_channel::bounded(limits.work_capacity.max(1));
        let loop_visibility = Arc::clone(&visibility);
        let loop_accounting = Arc::clone(&accounting);
        let loop_control_state = Arc::clone(&control_state);
        let handle = thread::Builder::new()
            .name("cbx-core-engine".to_owned())
            .spawn(move || {
                run_actor_loop(
                    engine,
                    control_rx,
                    work_rx,
                    loop_visibility,
                    loop_accounting,
                    loop_control_state,
                )
            })
            .map_err(|err| {
                ClipboardXError::Storage(StorageError::database(format!(
                    "spawn CoreEngineActor thread failed: {err}"
                )))
            })?;
        Ok(Self {
            control_tx,
            work_tx: Arc::new(ArcSwapOption::from_pointee(work_tx)),
            accounting,
            control_state,
            snapshot,
            visibility,
            worker: Arc::new(Mutex::new(Some(handle))),
            vault_auth_hook: Arc::new(Mutex::new(None)),
            #[cfg(feature = "sync")]
            sync_mutex: Arc::new(Mutex::new(())),
            #[cfg(feature = "sync")]
            sync_session: Arc::new(Mutex::new(
                crate::service_sync::EngineSyncSessionState::default(),
            )),
        })
    }

    /// Returns a point-in-time snapshot of queue depths, peaks, rejections, and cancellations.
    pub fn queue_metrics(&self) -> EngineQueueMetricsSnapshot {
        self.accounting.snapshot()
    }

    /// Immediately invalidates all queued low-priority background work (`BackgroundWork`) without
    /// dropping any already-accepted interactive writes.
    pub fn cancel_background_work(&self) {
        self.accounting.bump_cancel_generation();
        if self
            .control_tx
            .try_send(ControlCommand::CancelBackground)
            .is_err()
        {
            tracing::debug!("control channel full or closed while queueing CancelBackground");
        }
    }

    /// Acquires the off-actor synchronization serializer lock without blocking the engine thread.
    #[cfg(feature = "sync")]
    pub(crate) fn lock_sync_pipeline(&self) -> std::sync::MutexGuard<'_, ()> {
        self.sync_mutex
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Acquires the engine-owned reusable WebDAV transport and derived-key cache state.
    #[cfg(feature = "sync")]
    pub(crate) fn lock_sync_session(
        &self,
    ) -> std::sync::MutexGuard<'_, crate::service_sync::EngineSyncSessionState> {
        self.sync_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Immediately clears and zeroizes the in-memory cached `WebDavTransport` and `E2eeMasterKey`
    /// session (called when WebDAV URL/directory/passphrase changes or sync is disabled).
    #[cfg(feature = "sync")]
    pub fn invalidate_sync_session_cache(&self) {
        self.lock_sync_session().clear();
    }

    /// Returns a wait-free [`SnapshotReadHandle`] for UI rendering.
    pub fn snapshot_handle(&self) -> SnapshotReadHandle {
        self.snapshot.clone()
    }

    /// Loads the latest immutable [`RenderSnapshot`] filtered through the revocation gate
    /// without blocking on the actor thread.
    pub fn current_snapshot(&self) -> Arc<RenderSnapshot> {
        self.snapshot.load_full()
    }

    /// Loads the bounded first-screen safe projection (`<= 40` rows, `<= 128 KiB`) without
    /// blocking on the actor thread.
    pub fn current_first_screen(&self) -> Arc<FirstScreenProjection> {
        self.snapshot.load_first_screen()
    }

    /// Returns the shared revocation gate governing epoch and suppression checks.
    pub fn revocation_gate(&self) -> Arc<SnapshotRevocationGate> {
        Arc::clone(self.snapshot.gate())
    }

    /// Enqueues an [`EngineCommand`] asynchronously onto the appropriate priority channel.
    pub fn send(&self, cmd: EngineCommand) -> Result<(), ClipboardXError> {
        match cmd {
            EngineCommand::Task(task) => self.enqueue_work(
                EngineTaskClass::InteractiveWrite,
                256,
                Box::new(move |engine, _reservation| task(engine)),
            ),
            EngineCommand::Shutdown => self.request_shutdown(),
        }
    }

    fn request_shutdown(&self) -> Result<(), ClipboardXError> {
        // Detach admission for all actor clones. The last sender wakes a blocked drain.
        let last = self.work_tx.swap(None);
        self.accounting.bump_cancel_generation();
        self.control_state.request_shutdown();
        let wake = self.control_tx.try_send(ControlCommand::Shutdown);
        drop(last);
        match wake {
            Ok(()) | Err(crossbeam_channel::TrySendError::Full(_)) => Ok(()),
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                self.control_state.mark_closed();
                Err(actor_closed_error())
            }
        }
    }

    /// Enqueues a cancellable low-priority background job under the bounded work queue budget.
    pub fn send_background_task(
        &self,
        estimated_bytes: usize,
        task: impl FnOnce(&mut CoreEngine) + Send + 'static,
    ) -> Result<(), ClipboardXError> {
        self.enqueue_work(
            EngineTaskClass::BackgroundWork,
            estimated_bytes,
            Box::new(move |engine, _reservation| task(engine)),
        )
    }

    fn enqueue_work(
        &self,
        class: EngineTaskClass,
        estimated_bytes: usize,
        task: ReservedEngineTask,
    ) -> Result<(), ClipboardXError> {
        let cancel_gen = self.accounting.current_cancel_generation();
        self.accounting
            .try_enqueue(
                &self.work_tx,
                WorkEnvelope {
                    class,
                    estimated_bytes,
                    cancel_gen,
                    task,
                },
            )
            .map_err(enqueue_reject_to_error)
    }

    /// Executes a read-only cold lookup on the single-writer engine thread under the
    /// `EngineTaskClass::Query` priority class so backpressure rejects immediately without
    /// consuming write metrics and shutdown cancels cleanly.
    fn exec_query<T: Send + 'static>(
        &self,
        estimated_bytes: usize,
        f: impl FnOnce(&mut CoreEngine) -> Result<T, ClipboardXError> + Send + 'static,
    ) -> Result<T, ClipboardXError> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.enqueue_work(
            EngineTaskClass::Query,
            estimated_bytes,
            Box::new(move |engine, reservation| {
                let result = f(engine);
                if reservation.reply(reply_tx, result).is_err() {
                    tracing::debug!("engine query caller dropped before reply");
                }
            }),
        )?;
        reply_rx.recv().map_err(|_| actor_closed_error())?
    }

    /// Executes `f` synchronously on the single-writer engine thread and returns its `Result`.
    pub(crate) fn exec<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut CoreEngine) -> Result<T, ClipboardXError> + Send + 'static,
    ) -> Result<T, ClipboardXError> {
        self.exec_sized(256, f)
    }

    pub(crate) fn exec_sized<T: Send + 'static>(
        &self,
        estimated_bytes: usize,
        f: impl FnOnce(&mut CoreEngine) -> Result<T, ClipboardXError> + Send + 'static,
    ) -> Result<T, ClipboardXError> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.enqueue_work(
            EngineTaskClass::InteractiveWrite,
            estimated_bytes,
            Box::new(move |engine, reservation| {
                let result = f(engine);
                if reservation.reply(reply_tx, result).is_err() {
                    tracing::debug!("synchronous engine caller dropped before reply");
                }
            }),
        )?;
        reply_rx.recv().map_err(|_| actor_closed_error())?
    }

    /// Returns the configured bounded queue capacity and byte-budget limits for this actor.
    pub fn queue_limits(&self) -> EngineQueueLimits {
        self.accounting.limits()
    }

    /// Executes an infallible closure `f` synchronously on the engine thread and returns its value.
    fn exec_val<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut CoreEngine) -> T + Send + 'static,
    ) -> Result<T, ClipboardXError> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.enqueue_work(
            EngineTaskClass::InteractiveWrite,
            128,
            Box::new(move |engine, reservation| {
                let result = f(engine);
                if reservation.reply(reply_tx, result).is_err() {
                    tracing::debug!("synchronous engine caller dropped before reply");
                }
            }),
        )?;
        reply_rx.recv().map_err(|_| actor_closed_error())
    }

    /// Dispatches a fire-and-forget low-priority job onto the bounded work queue, logging errors.
    fn fire_logged(
        &self,
        op: &'static str,
        f: impl FnOnce(&mut CoreEngine) -> Result<(), ClipboardXError> + Send + 'static,
    ) -> Result<(), ClipboardXError> {
        self.enqueue_work(
            EngineTaskClass::BackgroundWork,
            128,
            Box::new(move |engine, _reservation| {
                if let Err(err) = f(engine) {
                    tracing::warn!(error = %err, "CoreEngineActor {op} failed");
                }
            }),
        )
    }

    pub fn ingest_event(
        &self,
        event: CapturedClipboardEvent,
    ) -> Result<Option<ClipItemId>, ClipboardXError> {
        let estimated_bytes = estimate_captured_event_bytes(&event);
        self.exec_sized(estimated_bytes, move |e| e.ingest_event(event))
    }

    pub fn set_filter(&self, filter: ViewFilterState) -> Result<(), ClipboardXError> {
        self.fire_logged("set_filter", move |e| e.set_filter(filter))
    }

    /// Executes a normalized [`QueryRequest`] on the single-writer engine and returns an explicit
    /// terminal [`QueryOutcome`] distinguishing enqueue rejection from compute failure.
    pub fn execute_query(&self, request: QueryRequest) -> QueryOutcome {
        self.execute_query_while_current(request, None)
    }

    /// Executes a query only while its generation remains current for this view.
    pub fn execute_query_while_current(
        &self,
        request: QueryRequest,
        latest: Option<Arc<AtomicU64>>,
    ) -> QueryOutcome {
        let generation = request.query_gen.0;
        let superseded = || {
            latest
                .as_ref()
                .map(|latest| latest.load(Ordering::Acquire))
                .filter(|&new| new > generation)
                .map(|new| QueryOutcome::Stale {
                    superseded_by: QueryGeneration(new),
                })
        };
        let revoked = crate::engine::query_epoch_guard(&request);
        let invalidated = || revoked(self.snapshot.gate().current_epochs()).or_else(superseded);
        if let Some(outcome) = invalidated() {
            return outcome;
        }
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        let cancel_gen = self.accounting.current_cancel_generation();
        let estimated_bytes = request.filter.search_query.len().saturating_add(128);
        let task_generation = latest.clone();
        let send_res = self.accounting.try_enqueue(
            &self.work_tx,
            WorkEnvelope {
                class: EngineTaskClass::Query,
                estimated_bytes,
                cancel_gen,
                task: Box::new(move |engine, reservation| {
                    let outcome =
                        engine.execute_query_with_generation(&request, task_generation.as_ref());
                    drop(request);
                    if reservation.reply(reply_tx, outcome).is_err() {
                        tracing::debug!("history query caller dropped before reply");
                    }
                }),
            },
        );
        if let Err(reject) = send_res {
            if let Some(outcome) = invalidated() {
                return outcome;
            }
            let reason = match reject {
                EnqueueReject::QueueFull | EnqueueReject::ByteBudgetExceeded => {
                    QueryRejectReason::QueueFull
                }
                EnqueueReject::EngineClosed => QueryRejectReason::EngineClosed,
            };
            return QueryOutcome::RejectedNotEnqueued { reason };
        }
        match reply_rx.recv() {
            Ok(outcome @ QueryOutcome::Applied(_)) => invalidated().unwrap_or(outcome),
            Ok(outcome) => outcome,
            Err(_) => invalidated().unwrap_or_else(|| QueryOutcome::ComputeFailed {
                message: "history engine query channel closed before reply".to_owned(),
            }),
        }
    }

    pub fn set_active_tab(&self, tab: FilterTab) -> Result<(), ClipboardXError> {
        self.fire_logged("set_active_tab", move |e| e.set_active_tab(tab))
    }

    pub fn set_active_group(&self, group_id: Option<GroupId>) -> Result<(), ClipboardXError> {
        self.fire_logged("set_active_group", move |e| e.set_active_group(group_id))
    }

    pub fn set_search_query(&self, query: impl Into<String>) -> Result<(), ClipboardXError> {
        let query = query.into();
        self.fire_logged("set_search_query", move |e| e.set_search_query(query))
    }

    pub fn set_active_app(&self, app: Option<String>) -> Result<(), ClipboardXError> {
        self.fire_logged("set_active_app", move |e| e.set_active_app(app))
    }

    pub fn toggle_favorite(&self, id: ClipItemId) -> Result<bool, ClipboardXError> {
        self.exec(move |e| e.toggle_favorite(id))
    }

    pub fn pin_item(&self, id: ClipItemId) -> Result<i64, ClipboardXError> {
        self.exec(move |e| e.pin_item(id))
    }

    pub fn unpin_item(&self, id: ClipItemId) -> Result<bool, ClipboardXError> {
        self.exec(move |e| e.unpin_item(id))
    }

    pub fn move_pinned_item(
        &self,
        id: ClipItemId,
        direction: PinMoveDirection,
    ) -> Result<Option<i64>, ClipboardXError> {
        self.exec(move |e| e.move_pinned_item(id, direction))
    }

    pub fn move_pinned_to(
        &self,
        id: ClipItemId,
        target_index: usize,
    ) -> Result<Option<i64>, ClipboardXError> {
        self.exec(move |e| e.move_pinned_to(id, target_index))
    }

    pub fn record_paste_usage(
        &self,
        id: ClipItemId,
        target_app_name: Option<String>,
        move_to_top: bool,
    ) -> Result<bool, ClipboardXError> {
        self.exec(move |e| e.record_paste_usage(id, target_app_name.as_deref(), move_to_top))
    }

    pub fn update_alias(
        &self,
        id: ClipItemId,
        alias: impl Into<String>,
    ) -> Result<(), ClipboardXError> {
        let alias = alias.into();
        self.exec(move |e| e.update_alias(id, &alias))
    }

    pub fn resolve_quick_paste_slot_clip_id(
        &self,
        slot: u8,
    ) -> Result<Option<ClipItemId>, ClipboardXError> {
        self.exec(move |e| e.resolve_quick_paste_slot_clip_id(slot))
    }

    pub fn update_ocr_text(
        &self,
        id: ClipItemId,
        ocr_text: impl Into<String>,
    ) -> Result<(), ClipboardXError> {
        let ocr_text = ocr_text.into();
        self.exec(move |e| e.update_ocr_text(id, &ocr_text))
    }

    pub fn create_text_item(
        &self,
        text: impl Into<String>,
        alias: impl Into<String>,
        group_id: Option<GroupId>,
    ) -> Result<ClipItemId, ClipboardXError> {
        let text = text.into();
        let alias = alias.into();
        self.exec(move |e| e.create_text_item(&text, &alias, group_id))
    }

    pub fn update_item_text(
        &self,
        id: ClipItemId,
        new_text: impl Into<String>,
    ) -> Result<ClipItemId, ClipboardXError> {
        let new_text = new_text.into();
        self.exec(move |e| e.update_item_text(id, &new_text))
    }

    pub fn create_group(&self, name: impl Into<String>) -> Result<GroupId, ClipboardXError> {
        let name = name.into();
        self.exec(move |e| e.create_group(&name))
    }

    pub fn rename_group(
        &self,
        id: GroupId,
        new_name: impl Into<String>,
    ) -> Result<String, ClipboardXError> {
        let new_name = new_name.into();
        self.exec(move |e| e.rename_group(id, &new_name))
    }

    pub fn delete_group(&self, id: GroupId) -> Result<(), ClipboardXError> {
        self.exec(move |e| e.delete_group(id))
    }

    pub fn assign_group(
        &self,
        item_id: ClipItemId,
        group_id: Option<GroupId>,
    ) -> Result<(), ClipboardXError> {
        self.exec(move |e| e.assign_group(item_id, group_id))
    }

    pub fn assign_group_batch(
        &self,
        ids: Vec<ClipItemId>,
        group_id: Option<GroupId>,
    ) -> Result<usize, ClipboardXError> {
        self.exec(move |e| e.assign_group_batch(&ids, group_id))
    }

    pub fn add_item_tags(
        &self,
        id: ClipItemId,
        tags: Vec<String>,
    ) -> Result<Vec<String>, ClipboardXError> {
        self.exec(move |e| e.add_item_tags(id, tags))
    }

    pub fn add_item_tag(
        &self,
        id: ClipItemId,
        tag: impl Into<String>,
    ) -> Result<Vec<String>, ClipboardXError> {
        let tag = tag.into();
        self.exec(move |e| e.add_item_tag(id, &tag))
    }

    pub fn remove_item_tag(
        &self,
        id: ClipItemId,
        tag: impl Into<String>,
    ) -> Result<Vec<String>, ClipboardXError> {
        let tag = tag.into();
        self.exec(move |e| e.remove_item_tag(id, &tag))
    }

    pub fn set_item_tags(
        &self,
        id: ClipItemId,
        tags: Vec<String>,
    ) -> Result<Vec<String>, ClipboardXError> {
        self.exec(move |e| e.set_item_tags(id, tags))
    }

    /// Executes a checked single-item deletion under the five-state [`WriteOutcome`] contract,
    /// explicitly distinguishing queue/closed rejection from lost reply (`UnknownOutcome`).
    pub fn execute_delete_item(&self, cmd: DeleteItemCommand) -> WriteOutcome<DeleteItemSummary> {
        self.exec_write_outcome(cmd.command_id, 256, move |e| e.execute_delete_item(cmd))
    }

    pub fn execute_create_text(&self, cmd: CreateTextCommand) -> WriteOutcome<ClipItemId> {
        let bytes = crate::actor_queue::estimate_create_text_bytes(&cmd);
        self.exec_write_outcome(cmd.command_id, bytes, move |e| e.execute_create_text(cmd))
    }

    pub fn execute_update_item_text(&self, cmd: UpdateItemTextCommand) -> WriteOutcome<ClipItemId> {
        let bytes = crate::actor_queue::estimate_update_item_text_bytes(&cmd);
        self.exec_write_outcome(cmd.command_id, bytes, move |e| {
            e.execute_update_item_text(cmd)
        })
    }

    pub fn execute_pin_item(&self, cmd: PinItemCommand) -> WriteOutcome<Option<i64>> {
        self.exec_write_outcome(
            cmd.command_id,
            std::mem::size_of::<PinItemCommand>(),
            move |e| e.execute_pin_item(cmd),
        )
    }

    pub fn execute_delete_items_batch(
        &self,
        cmd: BatchDeleteCommand,
    ) -> WriteOutcome<BatchDeleteOutcome> {
        let bytes = crate::actor_queue::estimate_batch_delete_bytes(&cmd);
        self.exec_write_outcome(cmd.command_id, bytes, move |e| {
            e.execute_delete_items_batch(cmd)
        })
    }

    pub fn execute_restore_deleted_batch(
        &self,
        cmd: RestoreDeletedBatchCommand,
    ) -> WriteOutcome<BatchRestoreOutcome> {
        let bytes = crate::actor_queue::estimate_restore_batch_bytes(&cmd);
        self.exec_write_outcome(cmd.command_id, bytes, move |e| {
            e.execute_restore_deleted_batch(cmd)
        })
    }

    pub fn execute_create_vault_entry(
        &self,
        cmd: CreateVaultEntryCommand,
    ) -> WriteOutcome<VaultEntryId> {
        let bytes = crate::actor_queue::estimate_vault_draft_bytes(&cmd.draft);
        self.exec_write_outcome(cmd.command_id, bytes, move |e| {
            e.execute_create_vault_entry(cmd)
        })
    }

    pub fn execute_update_vault_entry(&self, cmd: UpdateVaultEntryCommand) -> WriteOutcome<()> {
        let bytes = crate::actor_queue::estimate_vault_draft_bytes(&cmd.draft);
        self.exec_write_outcome(cmd.command_id, bytes, move |e| {
            e.execute_update_vault_entry(cmd)
        })
    }

    pub fn execute_delete_vault_entry(&self, cmd: DeleteVaultEntryCommand) -> WriteOutcome<()> {
        self.exec_write_outcome(
            cmd.command_id,
            std::mem::size_of::<DeleteVaultEntryCommand>(),
            move |e| e.execute_delete_vault_entry(cmd),
        )
    }

    pub fn execute_sync_apply_batch(
        &self,
        command_id: CommandId,
        expected_dataset_epoch: Option<DatasetEpoch>,
        events: Vec<cbx_storage::SyncBatchEvent>,
    ) -> WriteOutcome<SyncApplyReceipt> {
        let bytes = crate::actor_queue::estimate_sync_batch_events_bytes(&events);
        self.exec_write_outcome(command_id, bytes, move |e| {
            e.execute_sync_apply_batch(command_id, expected_dataset_epoch, &events)
        })
    }

    fn exec_write_outcome<T: Send + 'static>(
        &self,
        command_id: CommandId,
        estimated_bytes: usize,
        f: impl FnOnce(&mut CoreEngine) -> WriteOutcome<T> + Send + 'static,
    ) -> WriteOutcome<T> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        let cancel_gen = self.accounting.current_cancel_generation();
        let send_res = self.accounting.try_enqueue(
            &self.work_tx,
            WorkEnvelope {
                class: EngineTaskClass::InteractiveWrite,
                estimated_bytes,
                cancel_gen,
                task: Box::new(move |engine, reservation| {
                    let outcome = f(engine);
                    if reservation.reply(reply_tx, outcome).is_err() {
                        tracing::debug!(
                            command_id = command_id.0,
                            "write command caller dropped before receipt delivery"
                        );
                    }
                }),
            },
        );
        if let Err(reject) = send_res {
            let reason = match reject {
                EnqueueReject::QueueFull | EnqueueReject::ByteBudgetExceeded => {
                    WriteRejectReason::QueueBusy { retry_after_ms: 50 }
                }
                EnqueueReject::EngineClosed => WriteRejectReason::EngineClosed,
            };
            return WriteOutcome::Rejected { command_id, reason };
        }
        match reply_rx.recv() {
            Ok(outcome) => outcome,
            Err(_) => WriteOutcome::UnknownOutcome {
                command_id,
                reason: "engine reply channel closed before write receipt arrived".to_owned(),
            },
        }
    }

    /// Rebuilds all derived read projections from authoritative SQLite data.
    pub fn rebuild_projections(&self) -> Result<ProjectionRevision, ClipboardXError> {
        self.exec(CoreEngine::rebuild_projections_from_authority)
    }

    /// Returns the engine's current projection-rebuild health diagnostics.
    pub fn projection_health(&self) -> Result<ProjectionHealth, ClipboardXError> {
        self.exec_val(|e| e.projection_health())
    }

    pub fn delete_items_batch(
        &self,
        ids: Vec<ClipItemId>,
        undo_budget: Option<UndoCaptureBudget>,
    ) -> Result<BatchDeleteOutcome, ClipboardXError> {
        self.exec(move |e| e.delete_items_batch(&ids, undo_budget))
    }

    pub fn restore_deleted_item(
        &self,
        snapshot: DeletedClipSnapshot,
    ) -> Result<Option<ClipItemId>, ClipboardXError> {
        self.exec(move |e| e.restore_deleted_item(&snapshot))
    }

    pub fn restore_deleted_items_batch(
        &self,
        snapshots: Vec<DeletedClipSnapshot>,
    ) -> Result<BatchRestoreOutcome, ClipboardXError> {
        self.exec(move |e| e.restore_deleted_items_batch(&snapshots))
    }

    pub fn clear_unprotected(&self) -> Result<usize, ClipboardXError> {
        self.exec(CoreEngine::clear_unprotected)
    }

    pub fn update_config(&self, config: AppConfig) -> Result<(), ClipboardXError> {
        self.refresh_config(move || config)
    }

    /// Loads the latest configuration on the writer so queued updates cannot restore older settings.
    pub fn refresh_config(
        &self,
        load: impl FnOnce() -> AppConfig + Send + 'static,
    ) -> Result<(), ClipboardXError> {
        self.fire_logged("update_config", move |e| e.update_config(load()))
    }

    pub fn purge_expired_otp(&self) -> Result<usize, ClipboardXError> {
        self.exec(CoreEngine::purge_expired_otp)
    }

    pub fn has_active_otp_items(&self) -> Result<bool, ClipboardXError> {
        self.exec(|e| e.has_active_otp_items())
    }

    pub fn prune_retention(&self) -> Result<usize, ClipboardXError> {
        self.exec(CoreEngine::prune_retention)
    }

    pub fn restore_all_pending_eviction(&self) -> Result<usize, ClipboardXError> {
        self.exec(CoreEngine::restore_all_pending_eviction)
    }

    pub fn purge_pending_eviction_now(&self) -> Result<usize, ClipboardXError> {
        self.exec(CoreEngine::purge_pending_eviction_now)
    }

    pub fn shrink_memory(&self) -> Result<(), ClipboardXError> {
        self.send_background_task(64, |e| e.shrink_memory())
    }

    /// Zero-I/O FIFO round-trip barrier ensuring all previously queued fire-and-forget commands
    /// (such as `set_filter` or `lock_vault`) have been applied to the published snapshot.
    pub fn sync_barrier(&self) -> Result<(), ClipboardXError> {
        self.exec(|_| Ok(()))
    }

    /// Non-blocking generation-coalesced UI visibility notification delivered on the priority
    /// control channel with an explicit receipt distinguishing acceptance from a closed actor.
    pub fn set_ui_visible_with_receipt(&self, visible: bool) -> VisibilityUpdateReceipt {
        self.visibility
            .notify_control(visible, &self.control_tx, &self.control_state, || {
                actor_closed_error().to_string()
            })
    }

    /// Non-blocking generation-coalesced UI visibility notification delivered on the priority
    /// control channel so heavy work backlogs never stall show/hide visibility updates.
    pub fn set_ui_visible(&self, visible: bool) {
        if let VisibilityUpdateReceipt::Closed { reason, .. } =
            self.set_ui_visible_with_receipt(visible)
        {
            tracing::debug!(
                visible,
                reason = %reason,
                "CoreEngineActor visibility update observed closed actor"
            );
        }
    }

    /// Returns a lock-free, side-effect-free snapshot of desired vs applied visibility
    /// generations, actual engine visibility, and loop wakeup count without sending any message.
    pub fn visibility_state(&self) -> VisibilityControlState {
        self.visibility.snapshot()
    }

    /// Returns the monotonic visibility notification generation recorded on this actor handle.
    pub fn visibility_generation(&self) -> u64 {
        self.visibility.generation()
    }

    pub fn reload_from_storage(&self) -> Result<(), ClipboardXError> {
        let control_state = Arc::clone(&self.control_state);
        self.exec(move |engine| {
            let res = engine.reload_from_storage();
            if res.is_ok() {
                control_state.set_lock_reason(cbx_domain::VaultLockReason::DatasetSwitched);
            }
            res
        })
    }

    pub fn create_vault_entry(
        &self,
        draft: VaultEntryDraft,
    ) -> Result<VaultEntryId, ClipboardXError> {
        self.exec(move |e| e.create_vault_entry(&draft))
    }

    pub fn update_vault_entry(
        &self,
        id: VaultEntryId,
        draft: VaultEntryDraft,
    ) -> Result<(), ClipboardXError> {
        self.exec(move |e| e.update_vault_entry(id, &draft))
    }

    pub fn toggle_vault_auto_submit(
        &self,
        id: VaultEntryId,
        epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) -> Result<bool, ClipboardXError> {
        let snapshot = self.snapshot.clone();
        self.exec(move |engine| {
            if !snapshot.authorize_vault_access(id, epochs.0, epochs.1) {
                return Err(ClipboardXError::Storage(StorageError::VaultLocked));
            }
            engine.toggle_vault_auto_submit(id)
        })
    }

    pub fn delete_vault_entry(&self, id: VaultEntryId) -> Result<(), ClipboardXError> {
        self.exec(move |e| e.delete_vault_entry(id))
    }

    pub fn load_cold_clip(&self, id: ClipItemId) -> Result<ClipItem, ClipboardXError> {
        self.exec_query(128, move |e| e.load_cold_clip(id))
    }

    /// Returns all unprotected (neither favorited nor top-pinned) clip IDs matching `filter`
    /// without mutating the actor's active view filter or publishing a snapshot.
    pub fn query_unprotected_ids_for_filter(
        &self,
        filter: ViewFilterState,
    ) -> Result<Vec<ClipItemId>, ClipboardXError> {
        self.exec(move |e| e.query_unprotected_ids_for_filter(&filter))
    }

    /// Resolves the exact 0-based index of `id` in the unfiltered timeline for `tab`.
    pub fn locate_clip_timeline_index(
        &self,
        id: ClipItemId,
        tab: FilterTab,
    ) -> Result<Option<usize>, ClipboardXError> {
        self.exec(move |e| e.locate_clip_timeline_index(id, tab))
    }

    /// Checks membership independently of the current view filters and snapshot limit.
    pub fn missing_clip_ids(
        &self,
        ids: HashSet<ClipItemId>,
    ) -> Result<HashSet<ClipItemId>, ClipboardXError> {
        self.exec(move |engine| {
            let mut missing = HashSet::new();
            for id in ids {
                if engine.hot_index().contains(id) {
                    continue;
                }
                match engine.store().clips().load_hot_candidate_by_id(id) {
                    Ok(_) => {}
                    Err(StorageError::NotFound(_)) => {
                        missing.insert(id);
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            Ok(missing)
        })
    }

    pub fn load_paste_payload(
        &self,
        id: ClipItemId,
        plain_text_only: bool,
    ) -> Result<ClipboardPayload, ClipboardXError> {
        self.exec_query(128, move |e| e.load_paste_payload(id, plain_text_only))
    }

    pub fn load_write_batch(
        &self,
        id: ClipItemId,
        force_plain: bool,
        target_os: Option<OsKind>,
    ) -> Result<ClipboardWriteBatch, ClipboardXError> {
        self.exec(move |e| e.load_write_batch(id, force_plain, target_os))
    }

    pub fn set_derived_text(
        &self,
        id: ClipItemId,
        derived_text: Option<String>,
    ) -> Result<(), ClipboardXError> {
        self.exec(move |e| e.set_derived_text(id, derived_text.as_deref()))
    }

    pub fn capture_undo_snapshot(
        &self,
        id: ClipItemId,
        max_blob_bytes: usize,
    ) -> Result<Option<DeletedClipSnapshot>, ClipboardXError> {
        self.exec(move |e| e.capture_undo_snapshot(id, max_blob_bytes))
    }

    pub fn load_vault_secret(
        &self,
        id: VaultEntryId,
    ) -> Result<VaultSecretDetail, ClipboardXError> {
        self.exec(move |e| e.load_vault_secret(id))
    }

    /// Resolves an explicit action only while its accepted vault generation remains authorized.
    pub fn load_vault_secret_for_epoch(
        &self,
        id: VaultEntryId,
        epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) -> Result<VaultSecretDetail, ClipboardXError> {
        self.load_authorized_vault_secret(id, epochs, CoreEngine::load_vault_secret)
    }

    pub fn load_vault_secret_passive_for_epoch(
        &self,
        id: VaultEntryId,
        epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
    ) -> Result<VaultSecretDetail, ClipboardXError> {
        self.load_authorized_vault_secret(id, epochs, CoreEngine::load_vault_secret_passive)
    }

    fn load_authorized_vault_secret(
        &self,
        id: VaultEntryId,
        epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
        load: fn(&mut CoreEngine, VaultEntryId) -> Result<VaultSecretDetail, ClipboardXError>,
    ) -> Result<VaultSecretDetail, ClipboardXError> {
        let snapshot = self.snapshot.clone();
        self.exec(move |engine| {
            if !snapshot.authorize_vault_access(id, epochs.0, epochs.1) {
                return Err(ClipboardXError::Storage(
                    cbx_domain::StorageError::VaultLocked,
                ));
            }
            let secret = load(engine, id)?;
            if !snapshot.authorize_vault_access(id, epochs.0, epochs.1) {
                return Err(ClipboardXError::Storage(
                    cbx_domain::StorageError::VaultLocked,
                ));
            }
            Ok(secret)
        })
    }

    pub fn load_vault_secret_passive(
        &self,
        id: VaultEntryId,
    ) -> Result<VaultSecretDetail, ClipboardXError> {
        self.exec(move |e| e.load_vault_secret_passive(id))
    }

    pub fn load_blob_png(&self, blob_ref: impl Into<String>) -> Result<Vec<u8>, ClipboardXError> {
        let blob_ref = blob_ref.into();
        let bytes = blob_ref.len().saturating_add(128);
        self.exec_query(bytes, move |e| {
            Ok(e.store().blobs().get_image_png_bytes(&blob_ref)?)
        })
    }

    pub fn load_merged_plain_text(
        &self,
        ids: Vec<ClipItemId>,
        separator: impl Into<String>,
    ) -> Result<String, ClipboardXError> {
        let separator = separator.into();
        self.exec(move |e| load_merged_plain_text(e.store(), &ids, &separator))
    }

    pub fn reclaim_disk_space(&self) -> Result<cbx_domain::DiskReclaimOutcome, ClipboardXError> {
        self.exec(|e| e.reclaim_disk_space())
    }

    pub fn cas_thumb_bytes(&self) -> u64 {
        self.exec_val(|e| e.cas_thumb_bytes()).unwrap_or(0)
    }

    pub fn checkpoint_wal_passive(&self) {
        let _ = self.exec_val(|e| e.checkpoint_wal_passive());
    }

    /// Requests a synchronous `WAL TRUNCATE` checkpoint on the priority control channel with
    /// a bounded `1500ms` timeout so OS shutdown hooks never block behind queued background work.
    pub fn checkpoint_wal_truncate(&self) {
        const SHUTDOWN_WAL_TIMEOUT: Duration = Duration::from_millis(1500);
        let started = std::time::Instant::now();
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        if self
            .control_tx
            .send_timeout(
                ControlCommand::WalCheckpointTruncate(reply_tx),
                SHUTDOWN_WAL_TIMEOUT,
            )
            .is_ok()
        {
            let _ = reply_rx.recv_timeout(SHUTDOWN_WAL_TIMEOUT.saturating_sub(started.elapsed()));
        }
    }

    pub fn export_cbx(
        &self,
        path: &Path,
        passphrase: Option<&[u8]>,
    ) -> Result<CbxExportStats, ClipboardXError> {
        let pass = passphrase.map(|p| Zeroizing::new(p.to_vec()));
        let target = path.to_path_buf();
        self.exec(move |e| e.export_cbx(&target, pass.as_deref().map(Vec::as_slice)))
    }

    pub fn import_cbx(
        &self,
        path: &Path,
        passphrase: Option<&[u8]>,
    ) -> Result<(CbxImportStats, Option<cbx_domain::PortablePreferences>), ClipboardXError> {
        let pass = passphrase.map(|p| Zeroizing::new(p.to_vec()));
        let target = path.to_path_buf();
        self.exec(move |e| e.import_cbx(&target, pass.as_deref().map(Vec::as_slice)))
    }

    /// Opens `path` for an incremental import; each step applies one bounded batch on the
    /// engine thread so other commands interleave with the import.
    pub fn begin_ditto_import(
        &self,
        path: &Path,
    ) -> Result<crate::ditto::DittoImportJob, ClipboardXError> {
        crate::ditto::DittoImportJob::open(self.clone(), path)
    }

    /// Signals ordered shutdown on the priority control channel: stops accepting new work,
    /// cancels queued background jobs, drains every already-accepted interactive write to a
    /// terminal reply, checkpoints WAL, and joins the engine thread.
    pub fn shutdown(&self) {
        if self.request_shutdown().is_err() {
            tracing::debug!("CoreEngineActor control channel already closed during shutdown");
        }
        if let Ok(mut guard) = self.worker.lock()
            && let Some(handle) = guard.take()
            && handle.join().is_err()
        {
            tracing::warn!("CoreEngineActor worker thread panicked during shutdown");
        }
        self.visibility.mark_closed();
        self.control_state.mark_closed();
    }
}

pub(crate) fn actor_closed_error() -> ClipboardXError {
    ClipboardXError::Storage(StorageError::database(
        "CoreEngineActor command channel is closed".to_owned(),
    ))
}

pub(crate) fn enqueue_reject_to_error(reject: EnqueueReject) -> ClipboardXError {
    match reject {
        EnqueueReject::QueueFull => ClipboardXError::Storage(StorageError::database(
            "CoreEngineActor work queue is full".to_owned(),
        )),
        EnqueueReject::ByteBudgetExceeded => ClipboardXError::Storage(StorageError::database(
            "CoreEngineActor work queue byte budget exceeded".to_owned(),
        )),
        EnqueueReject::EngineClosed => actor_closed_error(),
    }
}

fn estimate_captured_event_bytes(event: &CapturedClipboardEvent) -> usize {
    let payload_bytes = match &event.payload {
        ClipboardPayload::Text { plain } => plain.len(),
        ClipboardPayload::RichText { plain, html, rtf } => plain
            .len()
            .saturating_add(html.as_ref().map_or(0, String::len))
            .saturating_add(rtf.as_ref().map_or(0, String::len)),
        ClipboardPayload::Image { png_bytes, .. } => png_bytes.len(),
        ClipboardPayload::Files { paths } => paths.iter().map(String::len).sum(),
    };
    let formats_bytes: usize = event.native_formats.iter().map(|f| f.bytes.len()).sum();
    payload_bytes
        .saturating_add(formats_bytes)
        .saturating_add(256)
}

fn drain_pending_lock_vault(engine: &mut CoreEngine, control_state: &PendingControlState) {
    loop {
        let desired = control_state.desired_lock_gen();
        let applied = control_state.applied_lock_gen();
        if desired <= applied {
            break;
        }
        let was_unlocked =
            engine.is_vault_unlocked() || engine.snapshot_handle().load_full().vault_unlocked;
        if was_unlocked {
            match engine.apply_actor_lock_vault() {
                Ok(()) => control_state.set_lock_error(None),
                Err(err) => {
                    tracing::warn!(error = %err, "CoreEngineActor priority lock_vault failed");
                    control_state.set_lock_error(Some(err.to_string()));
                }
            }
        }
        control_state.mark_lock_applied(desired, was_unlocked);
    }
}

fn handle_control_command(
    engine: &mut CoreEngine,
    cmd: ControlCommand,
    visibility: &VisibilityCoalescer,
    accounting: &EngineQueueAccounting,
    control_state: &PendingControlState,
) -> bool {
    match cmd {
        ControlCommand::Visibility => {
            visibility.drain_into(engine);
            false
        }
        ControlCommand::LockVault => {
            drain_pending_lock_vault(engine, control_state);
            false
        }
        ControlCommand::CancelBackground => {
            accounting.current_cancel_generation();
            false
        }
        ControlCommand::WalCheckpointTruncate(reply_tx) => {
            engine.checkpoint_wal_truncate();
            if reply_tx.send(()).is_err() {
                tracing::debug!("WAL truncate caller dropped before reply");
            }
            false
        }
        ControlCommand::Shutdown => {
            control_state.request_shutdown();
            true
        }
    }
}

fn process_work_envelope(
    engine: &mut CoreEngine,
    envelope: WorkEnvelope,
    accounting: &EngineQueueAccounting,
    draining_for_shutdown: bool,
) {
    let reservation = accounting.on_dequeue_for_execution(envelope.estimated_bytes);
    match envelope.class {
        EngineTaskClass::BackgroundWork => {
            if draining_for_shutdown || envelope.cancel_gen < accounting.current_cancel_generation()
            {
                accounting.record_cancelled();
                return;
            }
            (envelope.task)(engine, reservation);
        }
        EngineTaskClass::Query => {
            if draining_for_shutdown {
                accounting.record_cancelled();
                return;
            }
            (envelope.task)(engine, reservation);
        }
        EngineTaskClass::InteractiveWrite => {
            // Every accepted interactive write always completes and delivers its terminal reply.
            (envelope.task)(engine, reservation);
            accounting.record_completed_write();
        }
    }
}

fn drain_pending_controls(
    engine: &mut CoreEngine,
    visibility: &VisibilityCoalescer,
    control_state: &PendingControlState,
) {
    drain_pending_lock_vault(engine, control_state);
    visibility.drain_into(engine);
    visibility.sync_engine_visible(engine.is_ui_visible());
}

fn run_actor_loop(
    mut engine: CoreEngine,
    control_rx: Receiver<ControlCommand>,
    work_rx: Receiver<WorkEnvelope>,
    visibility: Arc<VisibilityCoalescer>,
    accounting: Arc<EngineQueueAccounting>,
    control_state: Arc<PendingControlState>,
) {
    let mut shutting_down = false;
    while !shutting_down {
        drain_pending_controls(&mut engine, &visibility, &control_state);
        if control_state.is_shutdown_requested() {
            break;
        }
        while let Ok(ctrl) = control_rx.try_recv() {
            if handle_control_command(&mut engine, ctrl, &visibility, &accounting, &control_state) {
                shutting_down = true;
                break;
            }
            drain_pending_controls(&mut engine, &visibility, &control_state);
            if control_state.is_shutdown_requested() {
                shutting_down = true;
                break;
            }
        }
        if shutting_down {
            break;
        }
        crossbeam_channel::select_biased! {
            recv(control_rx) -> msg => match msg {
                Ok(ctrl) => {
                    visibility.record_loop_wakeup();
                    if handle_control_command(&mut engine, ctrl, &visibility, &accounting, &control_state) {
                        shutting_down = true;
                    }
                    drain_pending_controls(&mut engine, &visibility, &control_state);
                }
                Err(_) => break,
            },
            recv(work_rx) -> msg => match msg {
                Ok(env) => {
                    visibility.record_loop_wakeup();
                    process_work_envelope(&mut engine, env, &accounting, control_state.is_shutdown_requested());
                    drain_pending_controls(&mut engine, &visibility, &control_state);
                }
                Err(_) => break,
            },
        }
        if control_state.is_shutdown_requested() {
            shutting_down = true;
        }
    }

    // Drain any already-accepted interactive writes to terminal completion while cancelling
    // remaining background jobs and queries, then apply any coalesced lock_vault and visibility
    // updates before marking the actor closed.
    drain_pending_controls(&mut engine, &visibility, &control_state);
    // A transiently empty channel may still have an admitted publisher.
    for env in &work_rx {
        process_work_envelope(&mut engine, env, &accounting, true);
    }
    while let Ok(ctrl) = control_rx.try_recv() {
        handle_control_command(&mut engine, ctrl, &visibility, &accounting, &control_state);
    }
    drain_pending_controls(&mut engine, &visibility, &control_state);
    visibility.mark_closed();
    control_state.mark_closed();
    engine.checkpoint_wal_passive();
}
