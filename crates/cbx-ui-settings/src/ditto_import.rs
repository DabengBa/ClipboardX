//! Ditto migration driver for the storage page: drives the single-writer [`DittoImportRun`]
//! batch-receipt pipeline on the background executor, separates scanned progress from committed
//! items/batches, supports mid-import cancellation, and classifies terminal receipts cleanly.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cbx_config::t;
use cbx_domain::{
    BatchCommitStepReceipt, ClipboardXError, DittoImportStats, DittoImportStep, SettingsTab,
    WriteOutcome,
};
use cbx_ipc::host::UiEvent;
use gpui_kit::Context;

use super::SettingsView;

/// Structured terminal outcome observed by the settings UI after driving [`DittoImportRun`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DittoImportUiOutcome {
    OpenFailed(String),
    Finished {
        stats: DittoImportStats,
        committed_batches: usize,
        projection_pending: bool,
    },
    Cancelled {
        stats: DittoImportStats,
        committed_batches: usize,
        remaining: usize,
        projection_pending: bool,
    },
    BatchFailed {
        failed_batch_index: usize,
        committed_batches: usize,
        committed_items: usize,
        committed_groups: usize,
        reason: String,
    },
    OutcomeUnknown {
        batch_index: usize,
        committed_batches: usize,
        reason: String,
    },
    Rejected {
        reason: String,
    },
}

impl SettingsView {
    /// Requests cancellation of an in-flight Ditto import between bounded batches.
    pub(super) fn cancel_ditto_import(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(flag) = &self.storage.ditto_cancel_flag {
            flag.store(true, Ordering::Release);
            cx.notify();
        }
    }

    /// Drives an incremental Ditto import one bounded batch receipt at a time on the background
    /// executor. Progress distinguishes scanned source rows from persisted commitments.
    pub(super) fn run_ditto_import(&mut self, path: PathBuf, cx: &mut Context<'_, Self>) {
        if self.storage.ditto_importing {
            return;
        }
        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.storage.ditto_importing = true;
        self.storage.ditto_cancel_flag = Some(Arc::clone(&cancel_flag));
        self.storage.status = Some((t!("settings.storage.ditto_importing").into_owned(), false));
        cx.notify();

        let history = self.ports.maintenance();
        cx.spawn(async move |this, cx| {
            let opened: Result<Box<dyn cbx_domain::DittoImportRun>, ClipboardXError> = cx
                .background_executor()
                .spawn(async move { history.begin_ditto_import(&path) })
                .await;

            let outcome = match opened {
                Ok(mut run) => {
                    let mut last_committed_items = 0usize;
                    let mut last_committed_groups = 0usize;
                    loop {
                        let cancel_requested = cancel_flag.load(Ordering::Acquire);
                        let (returned, receipt): (
                            Box<dyn cbx_domain::DittoImportRun>,
                            BatchCommitStepReceipt<DittoImportStep>,
                        ) = cx
                            .background_executor()
                            .spawn(async move {
                                let receipt = if cancel_requested {
                                    run.cancel()
                                } else {
                                    run.step()
                                };
                                (run, receipt)
                            })
                            .await;
                        run = returned;

                        match receipt.outcome {
                            WriteOutcome::Committed {
                                value:
                                    DittoImportStep::Progress {
                                        processed,
                                        total,
                                        committed_items,
                                        committed_groups,
                                        ..
                                    },
                                ..
                            } => {
                                last_committed_items = committed_items;
                                last_committed_groups = committed_groups;
                                let batches = receipt.committed_batches;
                                let _ = this.update(cx, |view, cx| {
                                    view.storage.status = Some((
                                        t!(
                                            "settings.storage.ditto_import_progress",
                                            processed = processed,
                                            total = total,
                                            committed = committed_items,
                                            batches = batches
                                        )
                                        .into_owned(),
                                        false,
                                    ));
                                    cx.notify();
                                });
                            }
                            WriteOutcome::Committed {
                                value: DittoImportStep::Finished(stats),
                                ..
                            } => {
                                drop(run);
                                break DittoImportUiOutcome::Finished {
                                    stats,
                                    committed_batches: receipt.committed_batches,
                                    projection_pending: false,
                                };
                            }
                            WriteOutcome::CommittedProjectionPending {
                                value: DittoImportStep::Finished(stats),
                                ..
                            } => {
                                drop(run);
                                break DittoImportUiOutcome::Finished {
                                    stats,
                                    committed_batches: receipt.committed_batches,
                                    projection_pending: true,
                                };
                            }
                            WriteOutcome::Committed {
                                value:
                                    DittoImportStep::Cancelled {
                                        stats, remaining, ..
                                    },
                                ..
                            } => {
                                drop(run);
                                break DittoImportUiOutcome::Cancelled {
                                    stats,
                                    committed_batches: receipt.committed_batches,
                                    remaining,
                                    projection_pending: false,
                                };
                            }
                            WriteOutcome::CommittedProjectionPending {
                                value:
                                    DittoImportStep::Cancelled {
                                        stats, remaining, ..
                                    },
                                ..
                            } => {
                                drop(run);
                                break DittoImportUiOutcome::Cancelled {
                                    stats,
                                    committed_batches: receipt.committed_batches,
                                    remaining,
                                    projection_pending: true,
                                };
                            }
                            WriteOutcome::CommittedProjectionPending {
                                value:
                                    DittoImportStep::Progress {
                                        committed_items,
                                        committed_groups,
                                        ..
                                    },
                                ..
                            } => {
                                last_committed_items = committed_items;
                                last_committed_groups = committed_groups;
                            }
                            WriteOutcome::NotCommitted { reason, .. } => {
                                drop(run);
                                break DittoImportUiOutcome::BatchFailed {
                                    failed_batch_index: receipt.batch_index,
                                    committed_batches: receipt.committed_batches,
                                    committed_items: last_committed_items,
                                    committed_groups: last_committed_groups,
                                    reason,
                                };
                            }
                            WriteOutcome::UnknownOutcome { reason, .. } => {
                                drop(run);
                                break DittoImportUiOutcome::OutcomeUnknown {
                                    batch_index: receipt.batch_index,
                                    committed_batches: receipt.committed_batches,
                                    reason,
                                };
                            }
                            WriteOutcome::Rejected { reason, .. } => {
                                drop(run);
                                break DittoImportUiOutcome::Rejected {
                                    reason: format!("{reason:?}"),
                                };
                            }
                        }
                    }
                }
                Err(err) => DittoImportUiOutcome::OpenFailed(err.to_string()),
            };
            let _ = this.update(cx, |view, cx| view.finish_ditto_import(outcome, cx));
        })
        .detach();
    }

    fn finish_ditto_import(&mut self, outcome: DittoImportUiOutcome, cx: &mut Context<'_, Self>) {
        self.storage.ditto_importing = false;
        self.storage.ditto_cancel_flag = None;
        // Always refresh metrics and history UI even on mid-stream errors or cancellation because
        // earlier batches are already durably committed in SQLite.
        self.refresh_tab_metrics(SettingsTab::StorageBackup);
        self.ports.shell().notify_ui(UiEvent::HistoryUpdated);

        match outcome {
            DittoImportUiOutcome::Finished {
                stats,
                committed_batches,
                projection_pending,
            } => {
                if projection_pending {
                    let msg = t!(
                        "settings.storage.ditto_import_projection_pending",
                        imported = stats.imported_items,
                        groups = stats.groups_created,
                        batches = committed_batches
                    )
                    .into_owned();
                    self.set_storage_feedback(msg, true, false, cx);
                } else {
                    let msg = if stats.skipped_unsupported > 0 {
                        t!(
                            "settings.storage.ditto_import_ok_unsupported",
                            imported = stats.imported_items,
                            groups = stats.groups_created,
                            skipped = stats.skipped_duplicates,
                            unsupported = stats.skipped_unsupported
                        )
                        .into_owned()
                    } else {
                        t!(
                            "settings.storage.ditto_import_ok",
                            imported = stats.imported_items,
                            groups = stats.groups_created,
                            skipped = stats.skipped_duplicates
                        )
                        .into_owned()
                    };
                    self.set_storage_feedback(msg, false, false, cx);
                }
            }
            DittoImportUiOutcome::Cancelled {
                stats,
                committed_batches,
                remaining,
                projection_pending,
            } => {
                let msg = t!(
                    "settings.storage.ditto_import_cancelled",
                    batches = committed_batches,
                    imported = stats.imported_items,
                    groups = stats.groups_created,
                    remaining = remaining
                )
                .into_owned();
                self.set_storage_feedback(msg, projection_pending, false, cx);
            }
            DittoImportUiOutcome::BatchFailed {
                failed_batch_index,
                committed_batches,
                committed_items,
                committed_groups,
                reason,
            } => {
                let msg = t!(
                    "settings.storage.ditto_import_failed_partial",
                    batch = failed_batch_index + 1,
                    reason = reason,
                    batches = committed_batches,
                    imported = committed_items,
                    groups = committed_groups
                )
                .into_owned();
                self.set_storage_feedback(msg, true, false, cx);
            }
            DittoImportUiOutcome::OutcomeUnknown {
                batch_index,
                committed_batches,
                reason,
            } => {
                let msg = t!(
                    "settings.storage.ditto_import_unknown",
                    batch = batch_index + 1,
                    reason = reason,
                    batches = committed_batches
                )
                .into_owned();
                self.set_storage_feedback(msg, true, false, cx);
            }
            DittoImportUiOutcome::OpenFailed(reason)
            | DittoImportUiOutcome::Rejected { reason } => {
                self.set_storage_feedback(reason, true, false, cx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use cbx_domain::{
        BatchCommitStepReceipt, BatchDeleteCommand, BatchDeleteOutcome, BatchRestoreOutcome,
        CapturedClipboardEvent, CbxExportStats, CbxImportStats, ClipItem, ClipItemId,
        ClipboardPayload, ClipboardXError, CommandId, CreateTextCommand, CreateVaultEntryCommand,
        DataRevision, DatasetEpoch, DeleteItemCommand, DeleteItemSummary, DeleteVaultEntryCommand,
        DeletedClipSnapshot, DiskReclaimOutcome, DittoImportRun, DittoImportStats, DittoImportStep,
        FilterTab, FirstScreenProjection, GroupId, HistoryProjection,
        HistoryQueryOutcome as QueryOutcome, PinItemCommand, PinMoveDirection, PortablePreferences,
        PrivacyEpoch, ProjectionPendingKind, ProjectionRevision, QueryRequest,
        RestoreDeletedBatchCommand, UndoCaptureBudget, UpdateItemTextCommand,
        UpdateVaultEntryCommand, VaultEntryDraft, VaultEntryId, VaultEpoch, VaultFailureKind,
        VaultPassphraseChangePlan, VaultSecretDetail, ViewFilterState, WriteOutcome,
    };
    use cbx_host::runtime::AppRuntime;
    use cbx_host::test_support::IsolatedTestDir;
    use cbx_ipc::host::{
        CapturePort, ConfigPort, DataPort, DesktopPort, HistoryService, HostPorts, HotkeyPort,
        OcrPort, PastePort, ShellPort, SyncPort, UpdatePort, VaultSessionPort,
    };
    use cbx_ui_core::test_support::acquire_headless_ui_test_lock;
    use gpui_kit::{AppContext, VisualTestContext, px, size};

    use crate::SettingsView;

    #[derive(Default)]
    struct DittoSpyMetrics {
        begin_hits: AtomicUsize,
        step_hits: AtomicUsize,
        cancel_hits: AtomicUsize,
        run_drops: AtomicUsize,
    }

    struct ScriptedDittoRun {
        steps: VecDeque<BatchCommitStepReceipt<DittoImportStep>>,
        cancel_receipt: Option<BatchCommitStepReceipt<DittoImportStep>>,
        metrics: Arc<DittoSpyMetrics>,
    }

    impl DittoImportRun for ScriptedDittoRun {
        fn step(&mut self) -> BatchCommitStepReceipt<DittoImportStep> {
            self.metrics.step_hits.fetch_add(1, Ordering::AcqRel);
            self.steps
                .pop_front()
                .unwrap_or_else(|| BatchCommitStepReceipt {
                    batch_index: 99,
                    committed_batches: 0,
                    outcome: WriteOutcome::NotCommitted {
                        command_id: CommandId::next(),
                        reason: "unexpected extra step".to_owned(),
                    },
                })
        }

        fn cancel(&mut self) -> BatchCommitStepReceipt<DittoImportStep> {
            self.metrics.cancel_hits.fetch_add(1, Ordering::AcqRel);
            self.cancel_receipt
                .take()
                .unwrap_or_else(|| BatchCommitStepReceipt {
                    batch_index: 0,
                    committed_batches: 0,
                    outcome: WriteOutcome::Committed {
                        command_id: CommandId::next(),
                        data_revision: DataRevision(1),
                        projection_revision: ProjectionRevision(1),
                        cleanup_warning: None,
                        value: DittoImportStep::Cancelled {
                            stats: DittoImportStats::default(),
                            processed: 0,
                            total: 0,
                            remaining: 0,
                        },
                    },
                })
        }
    }

    impl Drop for ScriptedDittoRun {
        fn drop(&mut self) {
            self.metrics.run_drops.fetch_add(1, Ordering::AcqRel);
        }
    }

    struct CountingHistoryPort {
        inner: Arc<dyn HistoryService>,
        next_run: Mutex<Option<Result<Box<dyn DittoImportRun>, ClipboardXError>>>,
        metrics: Arc<DittoSpyMetrics>,
    }

    impl cbx_ipc::host::HistoryQueryPort for CountingHistoryPort {
        fn render_snapshot(&self) -> Arc<HistoryProjection> {
            self.inner.render_snapshot()
        }
        fn first_screen_projection(&self) -> Arc<FirstScreenProjection> {
            self.inner.first_screen_projection()
        }
        fn sanitize_stale_snapshot(
            &self,
            stale: &Arc<HistoryProjection>,
        ) -> Arc<HistoryProjection> {
            self.inner.sanitize_stale_snapshot(stale)
        }
        fn live_epochs(&self) -> (DatasetEpoch, VaultEpoch, PrivacyEpoch) {
            self.inner.live_epochs()
        }
        fn execute_query(&self, request: QueryRequest) -> QueryOutcome {
            self.inner.execute_query(request)
        }
        fn set_filter(&self, filter: ViewFilterState) -> Result<(), ClipboardXError> {
            self.inner.set_filter(filter)
        }
        fn load_cold_clip(&self, id: ClipItemId) -> Result<ClipItem, ClipboardXError> {
            self.inner.load_cold_clip(id)
        }
        fn load_preview_source(
            &self,
            id: cbx_domain::ClipItemId,
            hash: String,
        ) -> Result<Option<Vec<u8>>, cbx_domain::ClipboardXError> {
            self.inner.load_preview_source(id, hash)
        }
        fn load_blob_png(&self, blob_ref: String) -> Result<Vec<u8>, ClipboardXError> {
            self.inner.load_blob_png(blob_ref)
        }
        fn locate_clip_timeline_index(
            &self,
            id: ClipItemId,
            tab: FilterTab,
        ) -> Result<Option<usize>, ClipboardXError> {
            self.inner.locate_clip_timeline_index(id, tab)
        }
        fn query_unprotected_ids_for_filter(
            &self,
            filter: ViewFilterState,
        ) -> Result<Vec<ClipItemId>, ClipboardXError> {
            self.inner.query_unprotected_ids_for_filter(filter)
        }
    }

    impl cbx_ipc::host::EngineLifecyclePort for CountingHistoryPort {
        fn set_ui_visible(&self, visible: bool) {
            self.inner.set_ui_visible(visible)
        }
        fn sync_barrier(&self) -> Result<(), ClipboardXError> {
            self.inner.sync_barrier()
        }
        fn shutdown(&self) {
            self.inner.shutdown()
        }
    }

    impl cbx_ipc::host::HistoryCommandPort for CountingHistoryPort {
        fn load_paste_payload(
            &self,
            id: ClipItemId,
            plain_text_only: bool,
        ) -> Result<ClipboardPayload, ClipboardXError> {
            self.inner.load_paste_payload(id, plain_text_only)
        }
        fn ingest_event(
            &self,
            event: CapturedClipboardEvent,
        ) -> Result<Option<ClipItemId>, ClipboardXError> {
            self.inner.ingest_event(event)
        }
        fn create_text_item(
            &self,
            text: String,
            alias: String,
            group_id: Option<GroupId>,
        ) -> Result<ClipItemId, ClipboardXError> {
            self.inner.create_text_item(text, alias, group_id)
        }
        fn capture_undo_snapshot(
            &self,
            id: ClipItemId,
            max_blob_bytes: usize,
        ) -> Result<Option<DeletedClipSnapshot>, ClipboardXError> {
            self.inner.capture_undo_snapshot(id, max_blob_bytes)
        }
        fn execute_delete_item(&self, cmd: DeleteItemCommand) -> WriteOutcome<DeleteItemSummary> {
            self.inner.execute_delete_item(cmd)
        }
        fn execute_create_text(&self, cmd: CreateTextCommand) -> WriteOutcome<ClipItemId> {
            self.inner.execute_create_text(cmd)
        }
        fn execute_update_item_text(&self, cmd: UpdateItemTextCommand) -> WriteOutcome<ClipItemId> {
            self.inner.execute_update_item_text(cmd)
        }
        fn execute_pin_item(&self, cmd: PinItemCommand) -> WriteOutcome<Option<i64>> {
            self.inner.execute_pin_item(cmd)
        }
        fn execute_delete_items_batch(
            &self,
            cmd: BatchDeleteCommand,
        ) -> WriteOutcome<BatchDeleteOutcome> {
            self.inner.execute_delete_items_batch(cmd)
        }
        fn execute_restore_deleted_batch(
            &self,
            cmd: RestoreDeletedBatchCommand,
        ) -> WriteOutcome<BatchRestoreOutcome> {
            self.inner.execute_restore_deleted_batch(cmd)
        }
        fn delete_items_batch(
            &self,
            ids: Vec<ClipItemId>,
            undo_budget: Option<UndoCaptureBudget>,
        ) -> Result<BatchDeleteOutcome, ClipboardXError> {
            self.inner.delete_items_batch(ids, undo_budget)
        }
        fn restore_deleted_items_batch(
            &self,
            snapshots: Vec<DeletedClipSnapshot>,
        ) -> Result<BatchRestoreOutcome, ClipboardXError> {
            self.inner.restore_deleted_items_batch(snapshots)
        }
        fn pin_item(&self, id: ClipItemId) -> Result<i64, ClipboardXError> {
            self.inner.pin_item(id)
        }
        fn unpin_item(&self, id: ClipItemId) -> Result<bool, ClipboardXError> {
            self.inner.unpin_item(id)
        }
        fn move_pinned_item(
            &self,
            id: ClipItemId,
            direction: PinMoveDirection,
        ) -> Result<Option<i64>, ClipboardXError> {
            self.inner.move_pinned_item(id, direction)
        }
        fn move_pinned_to(
            &self,
            id: ClipItemId,
            target_index: usize,
        ) -> Result<Option<i64>, ClipboardXError> {
            self.inner.move_pinned_to(id, target_index)
        }
        fn toggle_favorite(&self, id: ClipItemId) -> Result<bool, ClipboardXError> {
            self.inner.toggle_favorite(id)
        }
        fn update_alias(&self, id: ClipItemId, alias: String) -> Result<(), ClipboardXError> {
            self.inner.update_alias(id, alias)
        }
        fn set_derived_text(
            &self,
            id: ClipItemId,
            derived_text: Option<String>,
        ) -> Result<(), ClipboardXError> {
            self.inner.set_derived_text(id, derived_text)
        }
        fn add_item_tag(
            &self,
            id: ClipItemId,
            tag: String,
        ) -> Result<Vec<String>, ClipboardXError> {
            self.inner.add_item_tag(id, tag)
        }
        fn add_item_tags(
            &self,
            id: ClipItemId,
            tags: Vec<String>,
        ) -> Result<Vec<String>, ClipboardXError> {
            self.inner.add_item_tags(id, tags)
        }
        fn remove_item_tag(
            &self,
            id: ClipItemId,
            tag: String,
        ) -> Result<Vec<String>, ClipboardXError> {
            self.inner.remove_item_tag(id, tag)
        }
        fn create_group(&self, name: String) -> Result<GroupId, ClipboardXError> {
            self.inner.create_group(name)
        }
        fn rename_group(&self, id: GroupId, new_name: String) -> Result<String, ClipboardXError> {
            self.inner.rename_group(id, new_name)
        }
        fn delete_group(&self, id: GroupId) -> Result<(), ClipboardXError> {
            self.inner.delete_group(id)
        }
        fn assign_group(
            &self,
            item_id: ClipItemId,
            group_id: Option<GroupId>,
        ) -> Result<(), ClipboardXError> {
            self.inner.assign_group(item_id, group_id)
        }
        fn assign_group_batch(
            &self,
            ids: Vec<ClipItemId>,
            group_id: Option<GroupId>,
        ) -> Result<usize, ClipboardXError> {
            self.inner.assign_group_batch(ids, group_id)
        }
    }

    impl cbx_ipc::host::VaultDataPort for CountingHistoryPort {
        fn load_vault_secret(
            &self,
            id: VaultEntryId,
            epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
        ) -> Result<VaultSecretDetail, ClipboardXError> {
            self.inner.load_vault_secret(id, epochs)
        }
        fn load_vault_secret_passive(
            &self,
            id: VaultEntryId,
            epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
        ) -> Result<VaultSecretDetail, ClipboardXError> {
            self.inner.load_vault_secret_passive(id, epochs)
        }
        fn init_vault_with_passphrase(
            &self,
            passphrase: &[u8],
            cache_trusted: bool,
        ) -> Result<(), ClipboardXError> {
            self.inner
                .init_vault_with_passphrase(passphrase, cache_trusted)
        }
        fn enable_vault_trusted_while_unlocked(&self) -> Result<(), ClipboardXError> {
            self.inner.enable_vault_trusted_while_unlocked()
        }
        fn execute_create_vault_entry(
            &self,
            cmd: CreateVaultEntryCommand,
        ) -> WriteOutcome<VaultEntryId> {
            self.inner.execute_create_vault_entry(cmd)
        }
        fn execute_update_vault_entry(&self, cmd: UpdateVaultEntryCommand) -> WriteOutcome<()> {
            self.inner.execute_update_vault_entry(cmd)
        }
        fn execute_delete_vault_entry(&self, cmd: DeleteVaultEntryCommand) -> WriteOutcome<()> {
            self.inner.execute_delete_vault_entry(cmd)
        }
        fn create_vault_entry(
            &self,
            draft: VaultEntryDraft,
        ) -> Result<VaultEntryId, ClipboardXError> {
            self.inner.create_vault_entry(draft)
        }
        fn update_vault_entry(
            &self,
            id: VaultEntryId,
            draft: VaultEntryDraft,
        ) -> Result<(), ClipboardXError> {
            self.inner.update_vault_entry(id, draft)
        }
        fn delete_vault_entry(&self, id: VaultEntryId) -> Result<(), ClipboardXError> {
            self.inner.delete_vault_entry(id)
        }
        fn toggle_vault_auto_submit(
            &self,
            id: VaultEntryId,
            epochs: (cbx_domain::DatasetEpoch, cbx_domain::VaultEpoch),
        ) -> Result<bool, ClipboardXError> {
            self.inner.toggle_vault_auto_submit(id, epochs)
        }
        fn clear_vault_trusted_cache(&self) -> Result<(), ClipboardXError> {
            self.inner.clear_vault_trusted_cache()
        }
    }

    impl cbx_ipc::host::HistoryMaintenancePort for CountingHistoryPort {
        fn maintenance_status(&self) -> cbx_ipc::host::HistoryMaintenanceStatus {
            self.inner.maintenance_status()
        }
        fn rebuild_projections(&self) -> Result<ProjectionRevision, ClipboardXError> {
            self.inner.rebuild_projections()
        }
        fn apply_vault_passphrase_change(
            &self,
            plan: VaultPassphraseChangePlan,
            current: &[u8],
            next: &[u8],
        ) -> Result<(), VaultFailureKind> {
            self.inner
                .apply_vault_passphrase_change(plan, current, next)
        }
        fn export_cbx(
            &self,
            path: &Path,
            passphrase: Option<&[u8]>,
        ) -> Result<CbxExportStats, ClipboardXError> {
            self.inner.export_cbx(path, passphrase)
        }
        fn import_cbx(
            &self,
            path: &Path,
            passphrase: Option<&[u8]>,
        ) -> Result<(CbxImportStats, Option<PortablePreferences>), ClipboardXError> {
            self.inner.import_cbx(path, passphrase)
        }
        fn begin_ditto_import(
            &self,
            path: &Path,
        ) -> Result<Box<dyn DittoImportRun>, ClipboardXError> {
            self.metrics.begin_hits.fetch_add(1, Ordering::AcqRel);
            if let Ok(mut slot) = self.next_run.lock()
                && let Some(scripted) = slot.take()
            {
                return scripted;
            }
            self.inner.begin_ditto_import(path)
        }
        fn prune_retention(&self) -> Result<usize, ClipboardXError> {
            self.inner.prune_retention()
        }
        fn reclaim_disk_space(&self) -> Result<DiskReclaimOutcome, ClipboardXError> {
            self.inner.reclaim_disk_space()
        }
        fn clear_unprotected(&self) -> Result<usize, ClipboardXError> {
            self.inner.clear_unprotected()
        }
        fn restore_all_pending_eviction(&self) -> Result<usize, ClipboardXError> {
            self.inner.restore_all_pending_eviction()
        }
        fn purge_pending_eviction_now(&self) -> Result<usize, ClipboardXError> {
            self.inner.purge_pending_eviction_now()
        }
    }

    struct CountingHost {
        runtime: Rc<AppRuntime>,
        history: Arc<CountingHistoryPort>,
    }

    impl HostPorts for CountingHost {
        fn updates(&self) -> &dyn UpdatePort {
            self.runtime.updates()
        }
        fn ocr(&self) -> &dyn OcrPort {
            self.runtime.ocr()
        }
        fn config(&self) -> &dyn ConfigPort {
            self.runtime.config()
        }
        fn capture(&self) -> &dyn CapturePort {
            self.runtime.capture()
        }
        fn paste(&self) -> &dyn PastePort {
            self.runtime.paste()
        }
        fn sync(&self) -> &dyn SyncPort {
            self.runtime.sync()
        }
        fn hotkeys(&self) -> &dyn HotkeyPort {
            self.runtime.hotkeys()
        }
        fn data(&self) -> &dyn DataPort {
            self.runtime.data()
        }
        fn vault(&self) -> &dyn VaultSessionPort {
            self.runtime.vault()
        }
        fn shell(&self) -> &dyn ShellPort {
            self.runtime.shell()
        }
        fn history(&self) -> Arc<dyn HistoryService> {
            Arc::clone(&self.history) as Arc<dyn HistoryService>
        }
        fn desktop(&self) -> Arc<dyn DesktopPort> {
            self.runtime.desktop()
        }
    }

    #[gpui_kit::test]
    fn settings_view_ditto_import_drives_batch_receipt_pipeline_for_partial_failure_projection_pending_and_cancel(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let _lock = acquire_headless_ui_test_lock();
        cx.update(gpui_kit::init);
        let dir = IsolatedTestDir::new("settings_ditto_receipt_pipeline");
        let Ok(runtime) = AppRuntime::new_for_headless_ui_test(dir.path()) else {
            panic!("failed to create headless settings runtime");
        };
        let metrics = Arc::new(DittoSpyMetrics::default());
        let counting_history = Arc::new(CountingHistoryPort {
            inner: runtime.history(),
            next_run: Mutex::new(None),
            metrics: Arc::clone(&metrics),
        });
        let host = Rc::new(CountingHost {
            runtime: Rc::clone(&runtime),
            history: Arc::clone(&counting_history),
        });

        let view_slot: Rc<RefCell<Option<gpui_kit::Entity<SettingsView>>>> =
            Rc::new(RefCell::new(None));
        let view_capture = Rc::clone(&view_slot);
        let host_for_view = Rc::clone(&host);
        let handle = cx.open_window(size(px(860.0), px(620.0)), move |window, cx| {
            let view = cx.new(|cx| {
                SettingsView::new(
                    crate::ports::test_ports_from_host(&cbx_client::Host::new(host_for_view)),
                    Rc::new(|_, _| {}),
                    window,
                    cx,
                )
            });
            *view_capture.borrow_mut() = Some(view.clone());
            cbx_ui_primitives::BorderlessWindowRoot::new(view, window, cx)
        });
        let mut vcx = VisualTestContext::from_window(handle.into(), cx);
        let Some(view) = view_slot.borrow().clone() else {
            panic!("expected SettingsView handle");
        };

        // 1. Batch-2 NotCommitted after batch-1 committed: reports committed batch 1 + releases handle.
        {
            let run = ScriptedDittoRun {
                steps: VecDeque::from([
                    BatchCommitStepReceipt {
                        batch_index: 0,
                        committed_batches: 1,
                        outcome: WriteOutcome::Committed {
                            command_id: CommandId::next(),
                            data_revision: DataRevision(10),
                            projection_revision: ProjectionRevision(10),
                            cleanup_warning: None,
                            value: DittoImportStep::Progress {
                                processed: 64,
                                total: 120,
                                remaining: 56,
                                committed_items: 58,
                                committed_groups: 1,
                                skipped_duplicates: 4,
                                skipped_unsupported: 2,
                            },
                        },
                    },
                    BatchCommitStepReceipt {
                        batch_index: 1,
                        committed_batches: 1,
                        outcome: WriteOutcome::NotCommitted {
                            command_id: CommandId::next(),
                            reason: "injected batch 2 sqlite failure".to_owned(),
                        },
                    },
                ]),
                cancel_receipt: None,
                metrics: Arc::clone(&metrics),
            };
            if let Ok(mut slot) = counting_history.next_run.lock() {
                *slot = Some(Ok(Box::new(run)));
            }
            vcx.update(|_, cx| {
                view.update(cx, |v, cx| {
                    v.run_ditto_import(PathBuf::from("synthetic-batch2-fail.db"), cx);
                });
            });
            vcx.run_until_parked();
            vcx.read(|cx| {
                let v = view.read(cx);
                assert!(!v.storage.ditto_importing);
                assert!(v.storage.ditto_cancel_flag.is_none());
                let Some((msg, is_err)) = v.storage.status.as_ref() else {
                    panic!("expected status message");
                };
                assert!(*is_err);
                assert!(
                    msg.contains("58"),
                    "status should preserve batch-1 committed count: {msg}"
                );
                assert!(
                    msg.contains("1"),
                    "status should preserve committed batch count: {msg}"
                );
            });
            assert_eq!(metrics.begin_hits.load(Ordering::Acquire), 1);
            assert_eq!(metrics.step_hits.load(Ordering::Acquire), 2);
            assert_eq!(metrics.run_drops.load(Ordering::Acquire), 1);
        }

        // 2. Post-commit projection pending: distinguishes committed persistence from refresh error.
        {
            let run = ScriptedDittoRun {
                steps: VecDeque::from([BatchCommitStepReceipt {
                    batch_index: 1,
                    committed_batches: 2,
                    outcome: WriteOutcome::CommittedProjectionPending {
                        command_id: CommandId::next(),
                        data_revision: DataRevision(12),
                        pending: ProjectionPendingKind::HotIndexReload,
                        error: "tags table locked".to_owned(),
                        cleanup_warning: None,
                        value: DittoImportStep::Finished(DittoImportStats {
                            imported_items: 42,
                            skipped_duplicates: 3,
                            groups_created: 2,
                            skipped_unsupported: 0,
                        }),
                    },
                }]),
                cancel_receipt: None,
                metrics: Arc::clone(&metrics),
            };
            if let Ok(mut slot) = counting_history.next_run.lock() {
                *slot = Some(Ok(Box::new(run)));
            }
            vcx.update(|_, cx| {
                view.update(cx, |v, cx| {
                    v.run_ditto_import(PathBuf::from("synthetic-proj-pending.db"), cx);
                });
            });
            vcx.run_until_parked();
            vcx.read(|cx| {
                let v = view.read(cx);
                assert!(!v.storage.ditto_importing);
                let Some((msg, is_err)) = v.storage.status.as_ref() else {
                    panic!("expected status message");
                };
                assert!(*is_err);
                assert!(
                    msg.contains("42"),
                    "status must show committed items: {msg}"
                );
                assert!(
                    msg.contains("2"),
                    "status must show committed batches: {msg}"
                );
            });
            assert_eq!(metrics.begin_hits.load(Ordering::Acquire), 2);
            assert_eq!(metrics.step_hits.load(Ordering::Acquire), 3);
            assert_eq!(metrics.run_drops.load(Ordering::Acquire), 2);
        }

        // 3. Cancellation via SettingsView::cancel_ditto_import invokes run.cancel() and drops run.
        {
            let run = ScriptedDittoRun {
                steps: VecDeque::new(),
                cancel_receipt: Some(BatchCommitStepReceipt {
                    batch_index: 1,
                    committed_batches: 1,
                    outcome: WriteOutcome::Committed {
                        command_id: CommandId::next(),
                        data_revision: DataRevision(13),
                        projection_revision: ProjectionRevision(13),
                        cleanup_warning: None,
                        value: DittoImportStep::Cancelled {
                            stats: DittoImportStats {
                                imported_items: 64,
                                skipped_duplicates: 0,
                                groups_created: 1,
                                skipped_unsupported: 0,
                            },
                            processed: 64,
                            total: 200,
                            remaining: 136,
                        },
                    },
                }),
                metrics: Arc::clone(&metrics),
            };
            if let Ok(mut slot) = counting_history.next_run.lock() {
                *slot = Some(Ok(Box::new(run)));
            }
            vcx.update(|_, cx| {
                view.update(cx, |v, cx| {
                    v.run_ditto_import(PathBuf::from("synthetic-cancel.db"), cx);
                    v.cancel_ditto_import(cx);
                });
            });
            vcx.run_until_parked();
            vcx.read(|cx| {
                let v = view.read(cx);
                assert!(!v.storage.ditto_importing);
                assert!(v.storage.ditto_cancel_flag.is_none());
                let Some((msg, is_err)) = v.storage.status.as_ref() else {
                    panic!("expected status message");
                };
                assert!(!*is_err);
                assert!(
                    msg.contains("64") && msg.contains("136"),
                    "cancel feedback must include committed and remaining: {msg}"
                );
            });
            assert_eq!(metrics.begin_hits.load(Ordering::Acquire), 3);
            assert_eq!(metrics.cancel_hits.load(Ordering::Acquire), 1);
            assert_eq!(metrics.run_drops.load(Ordering::Acquire), 3);
        }

        // 4. Corrupt/missing file falls through to real AppRuntime::begin_ditto_import and fails cleanly.
        vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.run_ditto_import(dir.path().join("does-not-exist-ditto.db"), cx);
            });
        });
        vcx.run_until_parked();
        vcx.read(|cx| {
            let v = view.read(cx);
            assert!(!v.storage.ditto_importing);
            let Some((_, is_err)) = v.storage.status.as_ref() else {
                panic!("expected status message");
            };
            assert!(*is_err);
        });
        assert_eq!(metrics.begin_hits.load(Ordering::Acquire), 4);

        runtime.shell().shutdown_gracefully();
        runtime.history().shutdown();
    }
}
