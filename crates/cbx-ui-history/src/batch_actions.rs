//! Dual-pane batch management mode, order-preserving multi-select operations (newline/space
//! merge paste, bulk group assignment, scoped unpinned clearing, and atomic undoable bulk delete),
//! top-pin slot reordering, and text-cleaning paste.

#[path = "batch_actions_render.rs"]
mod batch_actions_render;

use std::time::Instant;

use cbx_content::apply_text_transform;
use cbx_domain::{
    ClipItemId, ClipKind, ClipboardPayload, FilterTab, GroupId, PinMoveDirection, TextTransformKind,
};
use cbx_domain::{UndoCaptureBudget, ViewFilterState};
use gpui_kit::Window;
use gpui_kit::prelude::*;

use crate::drag_paste::{MultiSelection, merge_clip_texts};
use crate::preview::{extract_file_paths_from_item, format_file_paths_for_copy};
use crate::undo::{UNDO_MAX_BLOB_BYTES, UndoBatch};
use cbx_ui_core::focus_driver::focus_text_input;
use cbx_ui_core::platform_bridge::primary_shortcut_modifier_label;

/// Decides whether toggling a clip's favorite state should emit a localized Toast explaining
/// why the item disappeared from the active list (`hide_favorites_in_all == true`).
pub(crate) const fn should_notify_moved_to_favorites(
    now_favorited: bool,
    hide_favorites_in_all: bool,
    still_visible_in_rows: bool,
) -> bool {
    now_favorited && hide_favorites_in_all && !still_visible_in_rows
}

use super::{HistoryPanel, MAX_FETCH_LIMIT, PanelRequest, RowEntry};

/// Maximum number of clips captured into the in-memory `UndoBatch` during a bulk delete or scoped
/// clear so small batches remain undoable via `Ctrl/Cmd+Z` without unbounded disk reads.
const BATCH_UNDO_MAX_ITEMS: usize = 64;

/// Aggregate CAS blob byte ceiling (`32 MiB`) across one `UndoBatch` capture.
const BATCH_UNDO_MAX_TOTAL_BLOB_BYTES: usize = 32 * 1024 * 1024;

const fn default_batch_undo_budget() -> UndoCaptureBudget {
    UndoCaptureBudget {
        max_items: BATCH_UNDO_MAX_ITEMS,
        max_single_blob_bytes: UNDO_MAX_BLOB_BYTES,
        max_total_blob_bytes: BATCH_UNDO_MAX_TOTAL_BLOB_BYTES,
    }
}

impl HistoryPanel {
    /// Returns `true` when dual-pane history batch management mode is active.
    ///
    /// Single-column slim mode and the isolated `Accounts` vault tab never activate batch mode.
    pub(super) fn is_dual_batch_mode(&self) -> bool {
        !self.is_slim && self.active_tab != FilterTab::Accounts && self.batch_manage_mode
    }

    pub(super) fn enter_batch_manage_mode(&mut self, cx: &mut Context<'_, Self>) {
        if self.is_slim || self.active_tab == FilterTab::Accounts {
            return;
        }
        self.close_group_popover();
        self.batch_manage_mode = true;
        cx.notify();
    }

    pub(super) fn exit_batch_manage_mode(&mut self, cx: &mut Context<'_, Self>) {
        self.batch_manage_mode = false;
        self.batch_group_modal_open = false;
        self.multi_selection.clear();
        cx.notify();
    }

    pub(super) fn toggle_batch_manage_mode(&mut self, cx: &mut Context<'_, Self>) {
        if self.is_dual_batch_mode() {
            self.exit_batch_manage_mode(cx);
        } else {
            self.enter_batch_manage_mode(cx);
        }
    }

    fn collect_multi_selected_plain_text(&self, separator: &str) -> (String, Vec<ClipItemId>) {
        let ids: Vec<ClipItemId> = self.multi_selection.ordered_ids().to_vec();
        if ids.is_empty() {
            return (String::new(), Vec::new());
        }
        let mut parts = Vec::with_capacity(ids.len());
        let mut used_ids = Vec::with_capacity(ids.len());
        for id in ids {
            let Ok(item) = self.ports.query().load_cold_clip(id) else {
                continue;
            };
            let text = match item.summary.kind {
                ClipKind::Text | ClipKind::RichText => {
                    match self.ports.commands().load_paste_payload(id, true) {
                        Ok(ClipboardPayload::Text { plain }) => plain,
                        _ => item.full_text,
                    }
                }
                ClipKind::Files => {
                    let paths = extract_file_paths_from_item(&item);
                    format_file_paths_for_copy(&paths)
                }
                ClipKind::Image => item.summary.ocr_text.trim().to_owned(),
            };
            if !text.is_empty() {
                parts.push(text);
                used_ids.push(id);
            }
        }
        (merge_clip_texts(&parts, separator), used_ids)
    }

    /// Concatenates the plain-text representation of all multi-selected clips in selection order,
    /// pastes the merged string, records usage for each contributing clip, and exits batch mode.
    pub(super) fn execute_multi_merge_paste(
        &mut self,
        separator: &str,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.multi_selection.has_selection() {
            return;
        }
        let (merged, used_ids) = self.collect_multi_selected_plain_text(separator);
        self.exit_batch_manage_mode(cx);
        if merged.is_empty() {
            self.show_toast(cbx_config::t!("toast.merge_paste_empty").to_string(), cx);
            return;
        }
        if let Err(err) = self.ports.paste().execute_raw_text_paste(merged) {
            tracing::warn!(error = %err, "multi-select merge paste failed");
            self.show_toast(
                cbx_config::t!("preview.copy_failed_toast", error = err.to_string()).into_owned(),
                cx,
            );
            return;
        }
        for id in used_ids {
            self.ports.paste().commit_clip_usage(id);
        }
        cx.notify();
        (self.on_request)(PanelRequest::AfterPaste);
    }

    /// Concatenates the plain-text representation of all multi-selected clips in selection order,
    /// writes the merged string to the clipboard without auto-pasting, records usage for each
    /// contributing clip, and dismisses the panel.
    pub(super) fn execute_multi_merge_copy_only_and_dismiss(
        &mut self,
        separator: &str,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.multi_selection.has_selection() {
            return;
        }
        let (merged, used_ids) = self.collect_multi_selected_plain_text(separator);
        self.exit_batch_manage_mode(cx);
        if merged.is_empty() {
            self.show_toast(cbx_config::t!("toast.merge_paste_empty").to_string(), cx);
            return;
        }
        if let Err(err) = self.ports.paste().execute_raw_text_copy_only(merged) {
            tracing::warn!(error = %err, "multi-select merge copy-only failed");
            self.show_toast(
                cbx_config::t!("preview.copy_failed_toast", error = err.to_string()).into_owned(),
                cx,
            );
            return;
        }
        for id in used_ids {
            self.ports.paste().commit_clip_usage(id);
        }
        self.record_copied_feedback("clip".to_owned(), cx);
        (self.on_request)(PanelRequest::AfterPaste);
    }

    /// Toggles the favorite (`★`) state of `id`, refreshes the list, and emits a clarifying
    /// Toast whenever `hide_favorites_in_all` filters the newly favorited clip out of view.
    pub(super) fn toggle_favorite_and_notify(
        &mut self,
        id: ClipItemId,
        cx: &mut Context<'_, Self>,
    ) {
        match self.ports.commands().toggle_favorite(id) {
            Ok(now_favorited) => {
                self.item_cache.remove(&id);
                self.refresh_items(cx);
                let hide_fav = self
                    .ports
                    .config()
                    .snapshot_config()
                    .portable
                    .hide_favorites_in_all;
                let still_visible = self
                    .rows
                    .iter()
                    .any(|r| matches!(r, RowEntry::Clip(s) if s.id == id));
                if should_notify_moved_to_favorites(now_favorited, hide_fav, still_visible) {
                    self.show_toast(cbx_config::t!("toast.moved_to_favorites").into_owned(), cx);
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "toggle favorite failed");
                self.show_toast(err.to_string(), cx);
            }
        }
    }

    pub(super) fn toggle_top_pin_and_follow(
        &mut self,
        id: ClipItemId,
        is_top_pinned: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let (dataset_epoch, _, _) = self.ports.query().live_epochs();
        let cmd =
            cbx_domain::PinItemCommand::new(id, !is_top_pinned).with_dataset_epoch(dataset_epoch);
        match self.ports.commands().execute_pin_item(cmd) {
            cbx_domain::WriteOutcome::Committed { .. } => {}
            cbx_domain::WriteOutcome::CommittedProjectionPending { pending, error, .. } => {
                tracing::warn!(
                    ?pending,
                    error = %error,
                    item_id = id.0,
                    "pin toggle committed with pending projection refresh; rebuilding read model"
                );
                let rebuild_projections = self.ports.rebuild_projections_fn();
                cx.spawn(async move |weak, cx| {
                    let _ = cx
                        .background_executor()
                        .spawn(async move { rebuild_projections() })
                        .await;
                    let _ = weak.update(cx, |panel, cx| panel.refresh_items(cx));
                })
                .detach();
            }
            cbx_domain::WriteOutcome::Rejected { reason, .. } => {
                tracing::warn!(
                    reason = %reason.description(),
                    item_id = id.0,
                    is_top_pinned,
                    "toggle top pin rejected"
                );
                self.show_toast(reason.description(), cx);
                return;
            }
            cbx_domain::WriteOutcome::NotCommitted { reason, .. } => {
                tracing::warn!(
                    reason = %reason,
                    item_id = id.0,
                    is_top_pinned,
                    "toggle top pin failed"
                );
                self.show_toast(reason, cx);
                return;
            }
            cbx_domain::WriteOutcome::UnknownOutcome { reason, .. } => {
                tracing::warn!(
                    reason = %reason,
                    item_id = id.0,
                    is_top_pinned,
                    "toggle top pin outcome unknown; refreshing view without replaying"
                );
                self.show_toast(reason, cx);
                self.refresh_items(cx);
                return;
            }
        }
        self.item_cache.remove(&id);
        self.refresh_items(cx);
        self.select_clip_by_id(id, cx);
    }

    pub(super) fn move_pinned_and_follow(
        &mut self,
        id: ClipItemId,
        direction: PinMoveDirection,
        cx: &mut Context<'_, Self>,
    ) {
        match self.ports.commands().move_pinned_item(id, direction) {
            Ok(_) => {
                self.item_cache.clear();
                self.refresh_items(cx);
                self.select_clip_by_id(id, cx);
            }
            Err(err) => {
                tracing::warn!(error = %err, item_id = id.0, "move pinned item failed");
                self.show_toast(err.to_string(), cx);
            }
        }
    }

    /// Deletes a single clip item after capturing a lossless in-memory undo snapshot (`<= 30s` TTL)
    /// and displays a bottom Toast capsule with an interactive Undo button.
    pub(super) fn delete_clip_with_undo(&mut self, id: ClipItemId, cx: &mut Context<'_, Self>) {
        let expected_epochs = self.ports.query().live_epochs();
        self.undo_stack.invalidate_for_epochs(expected_epochs);
        let generation = self.undo_stack.generation();
        let snapshot = self
            .ports
            .commands()
            .capture_undo_snapshot(id, UNDO_MAX_BLOB_BYTES)
            .ok()
            .flatten();
        let (dataset_epoch, _, _) = expected_epochs;
        let cmd = cbx_domain::DeleteItemCommand::new(id).with_dataset_epoch(dataset_epoch);
        match self.ports.commands().execute_delete_item(cmd) {
            cbx_domain::WriteOutcome::Committed { .. } => {}
            cbx_domain::WriteOutcome::CommittedProjectionPending { pending, error, .. } => {
                tracing::warn!(
                    ?pending,
                    error = %error,
                    clip_id = id.0,
                    "delete committed with pending projection refresh; scheduling read-model rebuild"
                );
                let rebuild_projections = self.ports.rebuild_projections_fn();
                cx.spawn(async move |weak, cx| {
                    let _ = cx
                        .background_executor()
                        .spawn(async move { rebuild_projections() })
                        .await;
                    let _ = weak.update(cx, |panel, cx| panel.refresh_items(cx));
                })
                .detach();
            }
            cbx_domain::WriteOutcome::Rejected { reason, .. } => {
                tracing::warn!(
                    reason = %reason.description(),
                    clip_id = id.0,
                    "delete clip item rejected before commit"
                );
                self.show_toast(reason.description(), cx);
                return;
            }
            cbx_domain::WriteOutcome::NotCommitted { reason, .. } => {
                tracing::warn!(
                    reason = %reason,
                    clip_id = id.0,
                    "delete clip item rolled back without committing"
                );
                self.show_toast(reason, cx);
                return;
            }
            cbx_domain::WriteOutcome::UnknownOutcome { reason, .. } => {
                tracing::warn!(
                    reason = %reason,
                    clip_id = id.0,
                    "delete clip item outcome unknown; refreshing view without replaying"
                );
                self.show_toast(reason, cx);
                self.refresh_items(cx);
                return;
            }
        }
        self.ports.paste().notify_clip_deleted_for_queue(id);
        self.item_cache.remove(&id);
        if let Some(snap) = snapshot {
            let now = Instant::now();
            let live_epochs = self.ports.query().live_epochs();
            if self.undo_stack.retain(
                generation,
                UndoBatch::new(vec![snap], now, expected_epochs),
                now,
                live_epochs,
                cx,
            ) {
                let modifier = primary_shortcut_modifier_label();
                self.show_undo_toast(
                    cbx_config::t!("toast.deleted_undo_single", modifier = modifier).to_string(),
                    cx,
                );
            }
        }
        self.refresh_items(cx);
    }

    /// Executes an asynchronous atomic batch delete with bounded undo snapshot capture, shared
    /// between multi-select bulk deletion and scoped filter clearing.
    fn spawn_batch_delete_with_undo(
        &mut self,
        ids: Vec<ClipItemId>,
        reset_scroll: bool,
        exit_batch_if_empty: bool,
        log_context: &'static str,
        cx: &mut Context<'_, Self>,
    ) {
        let query = self.ports.query();
        let commands = self.ports.commands();
        let reclaim_disk = self.ports.reclaim_disk_space_fn();
        let rebuild_proj = self.ports.rebuild_projections_fn();
        let expected_epochs = query.live_epochs();
        let owner = self.undo_stack.clone();
        owner.invalidate_for_epochs(expected_epochs);
        let generation = owner.generation();
        let paste_commands = self.ports.commands.clone();
        let (dataset_epoch, _, _) = expected_epochs;
        let budget = default_batch_undo_budget();
        let ids_for_cache = ids.clone();
        let cmd = cbx_domain::BatchDeleteCommand::new(ids, Some(budget))
            .with_dataset_epoch(dataset_epoch);
        cx.spawn(async move |this, cx| {
            let (mut outcome, deleted_at) = cx
                .background_executor()
                .spawn(async move {
                    let out = commands.execute_delete_items_batch(cmd);
                    let deleted_at = Instant::now();
                    if let Some((deleted_count, snaps)) = out.value()
                        && *deleted_count > 0
                        && snaps.is_empty()
                    {
                        match reclaim_disk() {
                            Ok(outcome) if outcome.wal_checkpoint_busy => {
                                tracing::info!(
                                    "post-batch-delete WAL truncation deferred due to active reader"
                                );
                            }
                            Ok(_) => {}
                            Err(err) => {
                                tracing::warn!(
                                    error = %err,
                                    "post-batch-delete disk reclaim failed"
                                );
                            }
                        }
                    }
                    if out.needs_projection_rebuild() {
                        let _ = rebuild_proj();
                    }
                    (out, deleted_at)
                })
                .await;
            let live_epochs = query.live_epochs();
            let retained = match &mut outcome {
                cbx_domain::WriteOutcome::Committed {
                    value: (_, snapshots),
                    ..
                }
                | cbx_domain::WriteOutcome::CommittedProjectionPending {
                    value: (_, snapshots),
                    ..
                } => {
                    if live_epochs.0 == expected_epochs.0 {
                        paste_commands.paste().reconcile_paste_queue();
                    }
                    let now = Instant::now();
                    let batch =
                        UndoBatch::new(std::mem::take(snapshots), deleted_at, expected_epochs);
                    cx.update(|cx| owner.retain(generation, batch, now, live_epochs, cx))
                }
                cbx_domain::WriteOutcome::Rejected { reason, .. } => {
                    tracing::warn!(reason = %reason.description(), "{log_context}");
                    false
                }
                cbx_domain::WriteOutcome::NotCommitted { reason, .. }
                | cbx_domain::WriteOutcome::UnknownOutcome { reason, .. } => {
                    tracing::warn!(reason = %reason, "{log_context}");
                    false
                }
            };
            let _ = this.update(cx, |panel, cx| {
                match outcome {
                    cbx_domain::WriteOutcome::Committed {
                        value: (deleted_count, _),
                        ..
                    }
                    | cbx_domain::WriteOutcome::CommittedProjectionPending {
                        value: (deleted_count, _),
                        ..
                    } => {
                        for id in &ids_for_cache {
                            panel.item_cache.remove(id);
                        }
                        if reset_scroll {
                            panel.refresh_items_with_scroll(cx, true);
                        } else {
                            panel.refresh_items(cx);
                        }
                        if exit_batch_if_empty && panel.rows.is_empty() {
                            panel.batch_manage_mode = false;
                        }
                        if retained {
                            let modifier = primary_shortcut_modifier_label();
                            let msg = if deleted_count == 1 {
                                cbx_config::t!("toast.deleted_undo_single", modifier = modifier)
                                    .to_string()
                            } else {
                                cbx_config::t!(
                                    "toast.deleted_undo_batch",
                                    count = deleted_count,
                                    modifier = modifier
                                )
                                .to_string()
                            };
                            panel.show_undo_toast(msg, cx);
                        } else if deleted_count > 0 || reset_scroll {
                            panel.show_toast(
                                cbx_config::t!(
                                    "settings.storage.clear_unpinned_msg",
                                    count = deleted_count as u64
                                )
                                .to_string(),
                                cx,
                            );
                        }
                    }
                    cbx_domain::WriteOutcome::Rejected { reason, .. } => {
                        panel.show_toast(reason.description(), cx);
                    }
                    cbx_domain::WriteOutcome::NotCommitted { reason, .. } => {
                        panel.show_toast(reason, cx);
                    }
                    cbx_domain::WriteOutcome::UnknownOutcome { reason, .. } => {
                        panel.show_toast(reason, cx);
                        panel.refresh_items(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Deletes all multi-selected clips asynchronously inside a single atomic engine transaction
    /// without blocking the GPUI UI thread, capturing bounded undo snapshots when within budget.
    pub(super) fn delete_multi_selected_with_undo(&mut self, cx: &mut Context<'_, Self>) {
        let ids: Vec<ClipItemId> = self.multi_selection.ordered_ids().to_vec();
        if ids.is_empty() {
            return;
        }
        self.batch_group_modal_open = false;
        self.multi_selection.clear();
        cx.notify();
        self.spawn_batch_delete_with_undo(
            ids,
            false,
            true,
            "batch delete multi-selected clips failed",
            cx,
        );
    }

    /// Restores the most recent non-expired deletion batch asynchronously under the partitioned
    /// [`cbx_domain::BatchRestoreOutcome`] contract, retaining any failed or not-executed items on
    /// the undo stack for follow-up retry while preventing concurrent duplicate submissions.
    pub(super) fn undo_last_delete(&mut self, cx: &mut Context<'_, Self>) {
        let owner = self.undo_stack.clone();
        if owner.is_restoring() {
            return;
        }
        let now = Instant::now();
        let query = self.ports.query();
        let live_epochs = query.live_epochs();
        let Some((ticket, submitted_snapshots)) = owner.begin_restore(now, live_epochs) else {
            self.toast_banner = None;
            cx.notify();
            return;
        };
        self.toast_banner = None;
        cx.notify();

        let engine = self.ports.commands();
        let rebuild = self.ports.rebuild_projections_fn();
        let (dataset_epoch, _, _) = live_epochs;
        let cmd = cbx_domain::RestoreDeletedBatchCommand::new(submitted_snapshots)
            .with_dataset_epoch(dataset_epoch);
        let worker_query = query.clone();
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    if worker_query.live_epochs() != live_epochs {
                        return None;
                    }
                    let out = engine.execute_restore_deleted_batch(cmd);
                    if out.needs_projection_rebuild() {
                        let _ = rebuild();
                    }
                    Some(out)
                })
                .await;
            let settle_epochs = query.live_epochs();
            let remaining = match &outcome {
                Some(cbx_domain::WriteOutcome::Committed { value, .. }
                    | cbx_domain::WriteOutcome::CommittedProjectionPending { value, .. }) => {
                    Some(value.remaining_indices())
                }
                Some(cbx_domain::WriteOutcome::Rejected { .. }) => Some(Vec::new()),
                _ => None,
            };
            let remaining_count = owner.finish_restore(
                ticket, remaining.as_deref(), live_epochs, settle_epochs,
            );
            let (Some(outcome), Some(remaining_count)) = (outcome, remaining_count) else {
                return;
            };
            let _ = this.update(cx, |panel, cx| {
                match outcome {
                    cbx_domain::WriteOutcome::Committed { value: report, .. }
                    | cbx_domain::WriteOutcome::CommittedProjectionPending { value: report, .. } => {
                        panel.item_cache.clear();
                        panel.refresh_items(cx);
                        if let Some(restored_id) = report.first_restored_id {
                            panel.select_clip_by_id(restored_id, cx);
                        }
                        let completed = report.restored_count + report.already_restored_count;
                        if remaining_count > 0 {
                            let is_zh = cbx_config::i18n::current_locale()
                                .to_ascii_lowercase()
                                .starts_with("zh");
                            let msg = if is_zh {
                                format!(
                                    "已恢复 {completed} 项，剩余 {remaining_count} 项未完成，可再次撤销重试"
                                )
                            } else {
                                format!(
                                    "Restored {completed} item(s); {remaining_count} remaining — undo again to retry"
                                )
                            };
                            panel.show_undo_toast(msg, cx);
                        } else if report.restored_count > 0 {
                            let msg = if report.restored_count == 1 {
                                cbx_config::t!("toast.undo_restored_single").to_string()
                            } else {
                                cbx_config::t!(
                                    "toast.undo_restored_batch",
                                    count = report.restored_count
                                )
                                .to_string()
                            };
                            panel.show_toast(msg, cx);
                        } else if report.skipped_conflict_count > 0 {
                            let is_zh = cbx_config::i18n::current_locale()
                                .to_ascii_lowercase()
                                .starts_with("zh");
                            panel.show_toast(
                                if is_zh {
                                    "目标条目已存在更新版本，未覆盖".to_owned()
                                } else {
                                    "Newer version already exists; undo skipped".to_owned()
                                },
                                cx,
                            );
                        }
                    }
                    cbx_domain::WriteOutcome::Rejected { reason, .. } => {
                        tracing::warn!(reason = %reason.description(), "restore deleted clip batch rejected");
                        panel.show_toast(reason.description(), cx);
                    }
                    cbx_domain::WriteOutcome::NotCommitted { reason, .. } => {
                        tracing::warn!(reason = %reason, "restore deleted clip batch rolled back; retaining batch for retry");
                        if owner.has_valid_at(Instant::now(), settle_epochs) {
                            panel.show_undo_toast(reason, cx);
                        } else {
                            panel.show_toast(reason, cx);
                        }
                    }
                    cbx_domain::WriteOutcome::UnknownOutcome { reason, .. } => {
                        tracing::warn!(reason = %reason, "restore deleted clip batch unknown outcome; retaining batch for reconciliation");
                        if owner.has_valid_at(Instant::now(), settle_epochs) {
                            panel.show_undo_toast(reason, cx);
                        } else {
                            panel.show_toast(reason, cx);
                        }
                        panel.refresh_items(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Single entry point for vault entry deletion: requires the two-step confirm state that
    /// the vault detail pane uses, and reports failures instead of swallowing them.
    pub(super) fn request_vault_delete(
        &mut self,
        id: cbx_domain::VaultEntryId,
        cx: &mut Context<'_, Self>,
    ) {
        let (dataset_epoch, vault_epoch, _) = self.query_coordinator.applied_epochs();
        if !self
            .ports
            .query()
            .authorize_vault_access(id, dataset_epoch, vault_epoch)
        {
            return;
        }
        if self.vault_ui.confirm_delete_id == Some(id) {
            if self.vault_ui.delete_in_flight_id == Some(id) {
                return;
            }
            self.vault_ui.confirm_delete_id = None;
            self.vault_delete_confirm_task = None;
            self.vault_ui.delete_in_flight_id = Some(id);
            let session_id = self.vault_ui.editor_session_id;
            let cmd = cbx_domain::DeleteVaultEntryCommand::new(id)
                .with_epochs(dataset_epoch, vault_epoch);
            let history = self.ports.vault_data();
            cx.notify();

            cx.spawn(async move |weak, cx| {
                let outcome = cx
                    .background_executor()
                    .spawn(async move { history.execute_delete_vault_entry(cmd) })
                    .await;
                let _ = weak.update(cx, |panel, cx| {
                    if panel.vault_ui.delete_in_flight_id == Some(id) {
                        panel.vault_ui.delete_in_flight_id = None;
                    }
                    let (live_ds, live_vault, _) = panel.ports.query().live_epochs();
                    let auth_still_valid = live_ds == dataset_epoch && live_vault == vault_epoch;
                    if !auth_still_valid {
                        // Vault locked or dataset switched before reply arrived: never revive
                        // stale vault surfaces; still rebuild projections if commit succeeded.
                        if let cbx_domain::WriteOutcome::CommittedProjectionPending {
                            pending,
                            error,
                            ..
                        } = &outcome
                        {
                            tracing::warn!(
                                ?pending,
                                error = %error,
                                vault_entry_id = id.0,
                                "vault delete committed with pending projection after auth change; rebuilding"
                            );
                            let rebuild_history = panel.ports.rebuild_projections_fn();
                            cx.spawn(async move |weak, cx| {
                                let _ = cx
                                    .background_executor()
                                    .spawn(async move { rebuild_history() })
                                    .await;
                                let _ = weak.update(cx, |panel, cx| panel.refresh_items(cx));
                            })
                            .detach();
                        }
                        return;
                    }

                    match outcome {
                        cbx_domain::WriteOutcome::Committed { .. } => {}
                        cbx_domain::WriteOutcome::CommittedProjectionPending {
                            pending,
                            error,
                            ..
                        } => {
                            tracing::warn!(
                                ?pending,
                                error = %error,
                                vault_entry_id = id.0,
                                "vault delete committed with pending projection refresh; rebuilding"
                            );
                            let rebuild_history = panel.ports.rebuild_projections_fn();
                            cx.spawn(async move |weak, cx| {
                                let _ = cx
                                    .background_executor()
                                    .spawn(async move { rebuild_history() })
                                    .await;
                                let _ = weak.update(cx, |panel, cx| panel.refresh_items(cx));
                            })
                            .detach();
                        }
                        cbx_domain::WriteOutcome::Rejected { reason, .. } => {
                            tracing::warn!(reason = %reason.description(), "delete vault entry rejected");
                            if panel.vault_ui.editor_session_id == session_id {
                                panel.show_toast(
                                    cbx_config::t!(
                                        "settings.about.diag_action_failed_toast",
                                        error = reason.description()
                                    )
                                    .into_owned(),
                                    cx,
                                );
                            }
                            cx.notify();
                            return;
                        }
                        cbx_domain::WriteOutcome::NotCommitted { reason, .. } => {
                            tracing::warn!(reason = %reason, "delete vault entry failed");
                            if panel.vault_ui.editor_session_id == session_id {
                                panel.show_toast(
                                    cbx_config::t!(
                                        "settings.about.diag_action_failed_toast",
                                        error = reason
                                    )
                                    .into_owned(),
                                    cx,
                                );
                            }
                            cx.notify();
                            return;
                        }
                        cbx_domain::WriteOutcome::UnknownOutcome { reason, .. } => {
                            tracing::warn!(
                                reason = %reason,
                                "delete vault entry outcome unknown; refreshing view without replaying"
                            );
                            panel.show_toast(
                                cbx_config::t!(
                                    "settings.about.diag_action_failed_toast",
                                    error = reason
                                )
                                .into_owned(),
                                cx,
                            );
                            panel.refresh_items(cx);
                            return;
                        }
                    }
                    if panel
                        .revealed_vault_secret
                        .as_ref()
                        .is_some_and(|(vid, _)| *vid == id)
                    {
                        panel.revealed_vault_secret = None;
                    }
                    panel.refresh_items(cx);
                });
            })
            .detach();
        } else {
            self.vault_ui.confirm_delete_id = Some(id);
            cx.notify();
            self.vault_delete_confirm_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(3))
                    .await;
                let _ = this.update(cx, |panel, cx| {
                    if panel.vault_ui.confirm_delete_id == Some(id) {
                        panel.vault_ui.confirm_delete_id = None;
                        cx.notify();
                    }
                });
            }));
        }
    }

    pub(super) fn delete_selected(&mut self, cx: &mut Context<'_, Self>) {
        if self.is_dual_batch_mode() {
            // In dual-pane batch management mode, Delete strictly removes explicitly checked
            // items and never deletes an unchecked hovered row by mistake.
            if self.multi_selection.has_selection() {
                self.delete_multi_selected_with_undo(cx);
            }
            return;
        }
        if self.multi_selection.has_selection() {
            self.delete_multi_selected_with_undo(cx);
            return;
        }
        let Some(idx) = self.active_index else {
            return;
        };
        match self.rows.get(idx).cloned() {
            Some(RowEntry::Clip(summary)) => {
                self.delete_clip_with_undo(summary.id, cx);
            }
            Some(RowEntry::Vault(entry)) => {
                self.request_vault_delete(entry.id, cx);
            }
            _ => {}
        }
    }

    pub(super) fn has_scoped_clear_filter(&self) -> bool {
        self.active_tab != FilterTab::All
            || self.active_group.is_some()
            || !self.search_query.trim().is_empty()
    }

    fn collect_current_filter_unprotected_ids(&self) -> Vec<ClipItemId> {
        if self.active_tab == FilterTab::Accounts || self.active_tab == FilterTab::Favorites {
            return Vec::new();
        }
        self.ports
            .query()
            .query_unprotected_ids_for_filter(ViewFilterState {
                active_tab: self.active_tab,
                active_group_id: self.active_group,
                search_query: self.search_query.clone(),
                active_app: self.ports.capture().last_foreground_app_name(),
                limit: MAX_FETCH_LIMIT,
            })
            .unwrap_or_default()
    }

    /// Opens the unpinned-clear confirmation modal, adapting automatically between global clear
    /// (`All` tab with no group/search filter) and scoped filter clear.
    pub(super) fn open_clear_unpinned_prompt(&mut self, cx: &mut Context<'_, Self>) {
        if self.is_slim || self.active_tab == FilterTab::Accounts {
            return;
        }
        self.batch_group_modal_open = false;
        self.close_group_popover();
        if self.has_scoped_clear_filter() {
            let ids = self.collect_current_filter_unprotected_ids();
            if ids.is_empty() {
                self.scoped_clear_ids = None;
                self.confirm_clear_open = false;
                self.show_toast(
                    cbx_config::t!("multi_select.clear_scoped_empty").to_string(),
                    cx,
                );
                return;
            }
            self.scoped_clear_ids = Some(ids);
        } else {
            let total_unprotected = MultiSelection::count_unprotected_clips(&self.rows);
            if self.rows.is_empty()
                || (self.rows.len() < self.fetch_limit && total_unprotected == 0)
            {
                self.scoped_clear_ids = None;
                self.confirm_clear_open = false;
                self.show_toast(
                    cbx_config::t!("multi_select.clear_scoped_empty").to_string(),
                    cx,
                );
                return;
            }
            self.scoped_clear_ids = None;
        }
        self.confirm_clear_open = true;
        cx.notify();
    }

    pub(super) fn execute_scoped_clear_unpinned(
        &mut self,
        ids: Vec<ClipItemId>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if ids.is_empty() {
            return;
        }
        self.multi_selection.clear();
        self.batch_manage_mode = false;
        self.focus_for_trigger(
            cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
            window,
            cx,
        );
        cx.notify();
        self.spawn_batch_delete_with_undo(
            ids,
            true,
            false,
            "scoped clear unpinned items failed",
            cx,
        );
    }

    pub(super) fn open_batch_group_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.multi_selection.has_selection() {
            return;
        }
        self.close_group_popover();
        self.confirm_clear_open = false;
        self.scoped_clear_ids = None;
        self.alias_editing_id = None;
        self.group_editing_id = None;
        self.content_editing_id = None;
        self.batch_group_modal_open = true;
        self.group_input.update(cx, |s, cx| {
            s.set_placeholder(
                cbx_config::t!("groups.create_placeholder").to_string(),
                window,
                cx,
            );
            s.set_value("", window, cx);
        });
        focus_text_input(&self.group_input, None, window, cx);
        cx.notify();
    }

    pub(super) fn close_batch_group_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.batch_group_modal_open = false;
        self.focus_for_trigger(
            cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
            window,
            cx,
        );
        cx.notify();
    }

    pub(super) fn assign_multi_selected_group(
        &mut self,
        group_id: Option<GroupId>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let ids: Vec<ClipItemId> = self.multi_selection.ordered_ids().to_vec();
        if ids.is_empty() {
            self.close_batch_group_modal(window, cx);
            return;
        }
        self.batch_group_modal_open = false;
        self.focus_for_trigger(
            cbx_shell_fsm::SearchFocusTrigger::SubmodalDismissed,
            window,
            cx,
        );
        cx.notify();

        let engine = self.ports.commands();
        let ids_for_cache = ids.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { engine.assign_group_batch(ids, group_id) })
                .await;
            let _ = this.update(cx, |panel, cx| match result {
                Ok(updated) => {
                    for id in &ids_for_cache {
                        panel.item_cache.remove(id);
                    }
                    panel.refresh_items(cx);
                    if updated > 0 {
                        let group_name = group_id.and_then(|gid| {
                            panel
                                .groups
                                .iter()
                                .find(|g| g.id == gid)
                                .map(|g| g.name.clone())
                        });
                        let msg = if let Some(gname) = group_name {
                            cbx_config::t!(
                                "multi_select.assigned_group_toast",
                                count = updated,
                                group = gname
                            )
                            .to_string()
                        } else {
                            cbx_config::t!("multi_select.removed_group_toast", count = updated)
                                .to_string()
                        };
                        panel.show_toast(msg, cx);
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "batch assign group failed");
                    panel.show_toast(err.to_string(), cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn commit_batch_group_create(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let name = self.group_input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            return;
        }
        if let Ok(gid) = self.ports.commands().create_group(name) {
            self.group_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.refresh_items(cx);
            self.assign_multi_selected_group(Some(gid), window, cx);
        }
    }

    pub(super) fn copy_file_paths_for_clip(&mut self, id: ClipItemId, cx: &mut Context<'_, Self>) {
        let Ok(item) = self.ports.query().load_cold_clip(id) else {
            return;
        };
        let paths = extract_file_paths_from_item(&item);
        let joined = format_file_paths_for_copy(&paths);
        if joined.is_empty() {
            return;
        }
        let payload = ClipboardPayload::Text { plain: joined };
        if let Err(err) = self.ports.paste().write_clipboard_with_copy_cue(&payload) {
            tracing::warn!(error = %err, "copy file paths to clipboard failed");
            return;
        }
        self.show_toast(cbx_config::t!("toast.copied_file_paths").to_string(), cx);
    }

    pub(super) fn clean_transform_text_clip(
        &mut self,
        id: ClipItemId,
        kind: TextTransformKind,
        copy_only: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let raw = match self.ports.commands().load_paste_payload(id, true) {
            Ok(ClipboardPayload::Text { plain }) => plain,
            _ => match self.ports.query().load_cold_clip(id) {
                Ok(item) => item.full_text,
                Err(_) => return,
            },
        };
        let transformed = apply_text_transform(&raw, kind);
        if copy_only {
            let payload = ClipboardPayload::Text { plain: transformed };
            match self.ports.paste().write_clipboard_with_copy_cue(&payload) {
                Ok(()) => {
                    self.ports.paste().commit_clip_usage(id);
                    self.record_copied_feedback("clean".to_owned(), cx);
                    self.show_toast(cbx_config::t!("preview.copied").to_string(), cx);
                }
                Err(err) => {
                    tracing::warn!(error = %err, "clean-transform copy-only failed");
                    self.show_toast(
                        cbx_config::t!("preview.copy_failed_toast", error = err.to_string())
                            .into_owned(),
                        cx,
                    );
                }
            }
            return;
        }
        if let Err(err) = self.ports.paste().execute_raw_text_paste(transformed) {
            tracing::warn!(error = %err, "clean-transform paste failed");
            self.show_toast(
                cbx_config::t!("preview.copy_failed_toast", error = err.to_string()).into_owned(),
                cx,
            );
            return;
        }
        self.ports.paste().commit_clip_usage(id);
        cx.notify();
        (self.on_request)(PanelRequest::AfterPaste);
    }
}

#[cfg(test)]
#[path = "batch_actions_tests.rs"]
mod tests;
