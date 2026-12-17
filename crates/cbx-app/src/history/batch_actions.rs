//! Dual-pane batch management mode, order-preserving multi-select operations (newline/space
//! merge paste, bulk group assignment, scoped unpinned clearing, and atomic undoable bulk delete),
//! top-pin slot reordering, and text-cleaning paste.

use std::time::Instant;

use cbx_engine::{UndoCaptureBudget, ViewFilterState, apply_text_transform};
use cbx_model::{
    ClipItemId, ClipKind, ClipboardPayload, FilterTab, GroupId, PinMoveDirection, TextTransformKind,
};
use cbx_ui_primitives::{
    AppIcon, KitIcon, ThemePalette, app_icon, input_shield, kit_icon, reset_blind_drag_click_guard,
    settings_close_button, spx, was_blind_drag_consumed,
};
use gpui_kit::component::input::Input;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, FontWeight, MouseButton, SharedString, Window, div, px,
};

use crate::focus_driver::focus_text_input;
use crate::history::drag_paste::{MultiSelection, merge_clip_texts};
use crate::history::preview::{extract_file_paths_from_item, format_file_paths_for_copy};
use crate::history::undo::{UNDO_MAX_BLOB_BYTES, UndoBatch};
use crate::platform_bridge::{primary_shortcut_modifier_label, ui_weight_bold};

/// Decides whether toggling a clip's favorite state should emit a localized Toast explaining
/// why the item disappeared from the active list (`hide_favorites_in_all == true`).
pub(crate) const fn should_notify_moved_to_favorites(
    now_favorited: bool,
    hide_favorites_in_all: bool,
    still_visible_in_rows: bool,
) -> bool {
    now_favorited && hide_favorites_in_all && !still_visible_in_rows
}

use super::shared_ui::{centered_modal_overlay, floating_modal_card, modal_action_btn};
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
            let Ok(item) = self.runtime.engine.load_cold_clip(id) else {
                continue;
            };
            let text = match item.summary.kind {
                ClipKind::Text | ClipKind::RichText => {
                    match self.runtime.engine.load_paste_payload(id, true) {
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
            self.show_toast(crate::t!("toast.merge_paste_empty").to_string(), cx);
            return;
        }
        self.runtime.execute_raw_text_paste(merged);
        for id in used_ids {
            self.runtime.commit_clip_usage(id);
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
            self.show_toast(crate::t!("toast.merge_paste_empty").to_string(), cx);
            return;
        }
        self.runtime.execute_raw_text_copy_only(merged);
        for id in used_ids {
            self.runtime.commit_clip_usage(id);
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
        match self.runtime.engine.toggle_favorite(id) {
            Ok(now_favorited) => {
                self.item_cache.remove(&id);
                self.refresh_items(cx);
                let hide_fav = self.runtime.snapshot_config().hide_favorites_in_all;
                let still_visible = self
                    .rows
                    .iter()
                    .any(|r| matches!(r, RowEntry::Clip(s) if s.id == id));
                if should_notify_moved_to_favorites(now_favorited, hide_fav, still_visible) {
                    self.show_toast(crate::t!("toast.moved_to_favorites").into_owned(), cx);
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "toggle favorite failed");
            }
        }
    }

    pub(super) fn toggle_top_pin_and_follow(
        &mut self,
        id: ClipItemId,
        is_top_pinned: bool,
        cx: &mut Context<'_, Self>,
    ) {
        if is_top_pinned {
            let _ = self.runtime.engine.unpin_item(id);
        } else {
            let _ = self.runtime.engine.pin_item(id);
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
        if self.runtime.engine.move_pinned_item(id, direction).is_ok() {
            self.item_cache.clear();
            self.refresh_items(cx);
            self.select_clip_by_id(id, cx);
        }
    }

    /// Deletes a single clip item after capturing a lossless in-memory undo snapshot (`<= 30s` TTL)
    /// and displays a bottom Toast capsule with an interactive Undo button.
    pub(super) fn delete_clip_with_undo(&mut self, id: ClipItemId, cx: &mut Context<'_, Self>) {
        let snapshot = self
            .runtime
            .engine
            .capture_undo_snapshot(id, UNDO_MAX_BLOB_BYTES)
            .ok();
        if let Err(err) = self.runtime.engine.delete_item(id) {
            tracing::warn!(error = %err, "delete clip item failed");
            return;
        }
        self.runtime.notify_clip_deleted_for_queue(id);
        self.item_cache.remove(&id);
        if let Some(snap) = snapshot {
            let now = Instant::now();
            self.undo_stack
                .push_at(UndoBatch::new(vec![snap], now), now);
            let modifier = primary_shortcut_modifier_label();
            self.show_undo_toast(
                crate::t!("toast.deleted_undo_single", modifier = modifier).to_string(),
                cx,
            );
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
        let engine = self.runtime.engine.clone();
        let budget = default_batch_undo_budget();
        let ids_for_cache = ids.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let out = engine.delete_items_batch(ids, Some(budget))?;
                    if out.0 > 0 && out.1.is_empty() {
                        let _ = engine.reclaim_disk_space();
                    }
                    Ok::<_, cbx_model::ClipboardXError>(out)
                })
                .await;
            let _ = this.update(cx, |panel, cx| {
                match result {
                    Ok((deleted_count, snapshots)) => {
                        for id in &ids_for_cache {
                            panel.item_cache.remove(id);
                        }
                        panel.runtime.reconcile_paste_queue();
                        if reset_scroll {
                            panel.refresh_items_with_scroll(cx, true);
                        } else {
                            panel.refresh_items(cx);
                        }
                        if exit_batch_if_empty && panel.rows.is_empty() {
                            panel.batch_manage_mode = false;
                        }
                        if !snapshots.is_empty() {
                            let now = Instant::now();
                            panel
                                .undo_stack
                                .push_at(UndoBatch::new(snapshots, now), now);
                            let modifier = primary_shortcut_modifier_label();
                            let msg = if deleted_count == 1 {
                                crate::t!("toast.deleted_undo_single", modifier = modifier)
                                    .to_string()
                            } else {
                                crate::t!(
                                    "toast.deleted_undo_batch",
                                    count = deleted_count,
                                    modifier = modifier
                                )
                                .to_string()
                            };
                            panel.show_undo_toast(msg, cx);
                        } else if deleted_count > 0 || reset_scroll {
                            panel.show_toast(
                                crate::t!(
                                    "settings.storage.clear_unpinned_msg",
                                    count = deleted_count as u64
                                )
                                .to_string(),
                                cx,
                            );
                        }
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "{log_context}");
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

    /// Restores the most recent non-expired deletion batch asynchronously in a single engine batch
    /// command, refreshes the history list, and selects the restored entry.
    pub(super) fn undo_last_delete(&mut self, cx: &mut Context<'_, Self>) {
        let now = Instant::now();
        let Some(batch) = self.undo_stack.pop_valid_at(now) else {
            self.toast_banner = None;
            cx.notify();
            return;
        };
        self.toast_banner = None;
        cx.notify();

        let reversed_snapshots: Vec<_> = batch.items.into_iter().rev().collect();
        let engine = self.runtime.engine.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { engine.restore_deleted_items_batch(reversed_snapshots) })
                .await;
            let _ = this.update(cx, |panel, cx| match result {
                Ok((restored_count, restored_first)) => {
                    panel.item_cache.clear();
                    panel.refresh_items(cx);
                    if let Some(restored_id) = restored_first {
                        panel.select_clip_by_id(restored_id, cx);
                    }
                    if restored_count > 0 {
                        let msg = if restored_count == 1 {
                            crate::t!("toast.undo_restored_single").to_string()
                        } else {
                            crate::t!("toast.undo_restored_batch", count = restored_count)
                                .to_string()
                        };
                        panel.show_toast(msg, cx);
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "restore deleted clip batch failed");
                }
            });
        })
        .detach();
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
            Some(RowEntry::Vault(entry))
                if self.runtime.engine.delete_vault_entry(entry.id).is_ok() =>
            {
                if self
                    .revealed_vault_secret
                    .as_ref()
                    .is_some_and(|(vid, _)| *vid == entry.id)
                {
                    self.revealed_vault_secret = None;
                }
                self.refresh_items(cx);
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
        let _ = self.runtime.engine.set_filter(ViewFilterState {
            active_tab: self.active_tab,
            active_group_id: self.active_group,
            search_query: self.search_query.clone(),
            active_app: self.runtime.last_foreground_app_name(),
            limit: MAX_FETCH_LIMIT,
        });
        let _ = self.runtime.engine.sync_barrier();
        let snap = self.runtime.render_snapshot();
        let ids: Vec<ClipItemId> = snap
            .clips
            .iter()
            .filter(|clip| MultiSelection::is_clip_unprotected(clip))
            .map(|clip| clip.id)
            .collect();
        let _ = self.runtime.engine.set_filter(ViewFilterState {
            active_tab: self.active_tab,
            active_group_id: self.active_group,
            search_query: self.search_query.clone(),
            active_app: self.runtime.last_foreground_app_name(),
            limit: self.fetch_limit,
        });
        let _ = self.runtime.engine.sync_barrier();
        ids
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
                self.show_toast(crate::t!("multi_select.clear_scoped_empty").to_string(), cx);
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
                self.show_toast(crate::t!("multi_select.clear_scoped_empty").to_string(), cx);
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
                crate::t!("groups.create_placeholder").to_string(),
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

        let engine = self.runtime.engine.clone();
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
                            crate::t!(
                                "multi_select.assigned_group_toast",
                                count = updated,
                                group = gname
                            )
                            .to_string()
                        } else {
                            crate::t!("multi_select.removed_group_toast", count = updated)
                                .to_string()
                        };
                        panel.show_toast(msg, cx);
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "batch assign group failed");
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
        if let Ok(gid) = self.runtime.engine.create_group(name) {
            self.group_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.refresh_items(cx);
            self.assign_multi_selected_group(Some(gid), window, cx);
        }
    }

    pub(super) fn copy_file_paths_for_clip(&mut self, id: ClipItemId, cx: &mut Context<'_, Self>) {
        let Ok(item) = self.runtime.engine.load_cold_clip(id) else {
            return;
        };
        let paths = extract_file_paths_from_item(&item);
        let joined = format_file_paths_for_copy(&paths);
        if joined.is_empty() {
            return;
        }
        let payload = ClipboardPayload::Text { plain: joined };
        if let Err(err) = self.runtime.write_clipboard_with_copy_cue(&payload) {
            tracing::warn!(error = %err, "copy file paths to clipboard failed");
            return;
        }
        self.show_toast(crate::t!("toast.copied_file_paths").to_string(), cx);
    }

    pub(super) fn clean_transform_text_clip(
        &mut self,
        id: ClipItemId,
        kind: TextTransformKind,
        copy_only: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let raw = match self.runtime.engine.load_paste_payload(id, true) {
            Ok(ClipboardPayload::Text { plain }) => plain,
            _ => match self.runtime.engine.load_cold_clip(id) {
                Ok(item) => item.full_text,
                Err(_) => return,
            },
        };
        let transformed = apply_text_transform(&raw, kind);
        if copy_only {
            let payload = ClipboardPayload::Text { plain: transformed };
            if self.runtime.write_clipboard_with_copy_cue(&payload).is_ok() {
                self.runtime.commit_clip_usage(id);
                self.record_copied_feedback("clean".to_owned(), cx);
                self.show_toast(crate::t!("preview.copied").to_string(), cx);
            }
            return;
        }
        self.runtime.execute_raw_text_paste(transformed);
        self.runtime.commit_clip_usage(id);
        cx.notify();
        (self.on_request)(PanelRequest::AfterPaste);
    }

    /// Renders the compact `26px` batch management toolbar directly above the left history list
    /// when dual-pane batch management mode is active.
    pub(super) fn render_batch_manage_header_strip(
        &self,
        slim_visual: bool,
        is_accounts: bool,
        ui_scale: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        if slim_visual || is_accounts || !self.is_dual_batch_mode() {
            return None;
        }
        let count = self.multi_selection.len();
        let all_unprotected_selected = self
            .multi_selection
            .are_all_unprotected_selected(&self.rows);
        let select_all_label = if all_unprotected_selected {
            crate::t!("multi_select.deselect_all").to_string()
        } else {
            crate::t!("multi_select.select_all_unprotected").to_string()
        };

        Some(
            div()
                .id("batch-manage-header-strip")
                .debug_selector(|| "batch-manage-header-strip".to_owned())
                .w_full()
                .h(px(spx(ui_scale, 26.0)))
                .px(px(spx(ui_scale, 7.5)))
                .rounded(px(spx(ui_scale, 7.0)))
                .bg(palette.bg_surface)
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spx(ui_scale, 5.0)))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spx(ui_scale, 5.0)))
                        .min_w_0()
                        .child(
                            div()
                                .px(px(spx(ui_scale, 6.0)))
                                .py(px(spx(ui_scale, 1.5)))
                                .rounded(px(spx(ui_scale, 5.0)))
                                .bg(if count > 0 {
                                    palette.accent_blue_soft
                                } else {
                                    palette.bg_control_secondary
                                })
                                .text_size(px(spx(ui_scale, 9.5)))
                                .line_height(px(spx(ui_scale, 13.0)))
                                .font_weight(ui_weight_bold())
                                .text_color(if count > 0 {
                                    palette.accent_blue
                                } else {
                                    palette.text_secondary
                                })
                                .child(
                                    crate::t!("multi_select.selected_count", count = count)
                                        .to_string(),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spx(ui_scale, 4.5)))
                        .flex_shrink_0()
                        .child(batch_strip_chip(
                            "batch-select-all-btn",
                            select_all_label,
                            if all_unprotected_selected {
                                palette.accent_blue_soft
                            } else {
                                palette.bg_control_secondary
                            },
                            if all_unprotected_selected {
                                palette.accent_blue
                            } else {
                                palette.text_primary
                            },
                            ui_scale,
                            cx.listener(|this, _, _, cx| {
                                if !was_blind_drag_consumed() {
                                    let _ = this.multi_selection.toggle_all_unprotected(&this.rows);
                                    cx.notify();
                                }
                            }),
                        ))
                        .child(batch_strip_chip(
                            "batch-clear-unpinned-btn",
                            crate::t!("multi_select.clear_unprotected").to_string(),
                            palette.accent_red_soft,
                            palette.accent_red,
                            ui_scale,
                            cx.listener(|this, _, _, cx| {
                                if !was_blind_drag_consumed() {
                                    this.open_clear_unpinned_prompt(cx);
                                }
                            }),
                        )),
                )
                .into_any_element(),
        )
    }

    /// Renders the bottom batch Action Dock inside the right preview pane while keeping the upper
    /// live image/text preview intact.
    pub(super) fn render_right_pane_batch_dock(
        &self,
        ui_scale: f32,
        right_pane_width: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        if !self.is_dual_batch_mode() {
            return None;
        }
        let count = self.multi_selection.len();
        let has_sel = count > 0;
        let compact_dock = right_pane_width < spx(ui_scale, 390.0);
        let btn_h = spx(ui_scale, 28.0);
        let btn_r = spx(ui_scale, 8.0);

        let del_label = if count > 0 {
            crate::t!("multi_select.batch_delete_count", count = count).to_string()
        } else {
            crate::t!("multi_select.batch_delete").to_string()
        };

        let left_group = div()
            .flex()
            .items_center()
            .gap(px(spx(ui_scale, 5.5)))
            .min_w_0()
            .child(
                div()
                    .id("multi-batch-delete-btn")
                    .debug_selector(|| "multi-batch-delete-btn".to_owned())
                    .when(has_sel, |d| d.cursor_pointer().hover(|s| s.opacity(0.9)))
                    .when(!has_sel, |d| d.opacity(0.45))
                    .h(px(btn_h))
                    .px(px(spx(ui_scale, 10.5)))
                    .rounded(px(btn_r))
                    .bg(if has_sel {
                        palette.accent_red
                    } else {
                        palette.accent_red_soft
                    })
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(spx(ui_scale, 5.0)))
                    .on_mouse_down(MouseButton::Left, |_, _, _| {
                        reset_blind_drag_click_guard();
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if has_sel && !was_blind_drag_consumed() {
                            this.delete_multi_selected_with_undo(cx);
                        }
                    }))
                    .child(kit_icon(
                        KitIcon::Trash,
                        spx(ui_scale, 12.5),
                        if has_sel {
                            palette.accent_on_primary
                        } else {
                            palette.accent_red
                        },
                    ))
                    .child(
                        div()
                            .text_size(px(spx(ui_scale, 10.5)))
                            .line_height(px(spx(ui_scale, 14.0)))
                            .font_weight(ui_weight_bold())
                            .text_color(if has_sel {
                                palette.accent_on_primary
                            } else {
                                palette.accent_red
                            })
                            .child(del_label),
                    ),
            )
            .child(batch_dock_secondary_btn(
                "multi-assign-group-btn",
                Some(kit_icon(
                    KitIcon::Folder,
                    spx(ui_scale, 12.5),
                    palette.text_secondary,
                )),
                if compact_dock {
                    String::new()
                } else {
                    crate::t!("multi_select.assign_group").to_string()
                },
                has_sel,
                btn_h,
                btn_r,
                ui_scale,
                palette,
                cx.listener(move |this, _, win, cx| {
                    if has_sel && !was_blind_drag_consumed() {
                        this.open_batch_group_modal(win, cx);
                    }
                }),
            ))
            .child(batch_dock_secondary_btn(
                "multi-merge-newline-btn",
                Some(app_icon(
                    AppIcon::Copy,
                    spx(ui_scale, 12.5),
                    palette.text_secondary,
                )),
                crate::t!("multi_select.merge_newline_short").to_string(),
                has_sel,
                btn_h,
                btn_r,
                ui_scale,
                palette,
                cx.listener(move |this, ev: &ClickEvent, _, cx| {
                    if has_sel && !was_blind_drag_consumed() {
                        let sep = if ev.modifiers().shift { " " } else { "\n" };
                        this.execute_multi_merge_paste(sep, cx);
                    }
                }),
            ))
            .child(batch_dock_secondary_btn(
                "multi-enqueue-sequential-btn",
                Some(app_icon(
                    AppIcon::Paste,
                    spx(ui_scale, 12.5),
                    palette.accent_blue,
                )),
                if compact_dock {
                    String::new()
                } else {
                    crate::t!("multi_select.enqueue_sequential").to_string()
                },
                has_sel,
                btn_h,
                btn_r,
                ui_scale,
                palette,
                cx.listener(move |this, _, _, cx| {
                    if has_sel && !was_blind_drag_consumed() {
                        let ids = this.multi_selection.ordered_ids().to_vec();
                        this.exit_batch_manage_mode(cx);
                        if this.runtime.enqueue_sequential_paste(ids) > 0 {
                            cx.notify();
                            (this.on_request)(PanelRequest::HideWindow);
                        }
                    }
                }),
            ));

        let right_exit = batch_dock_secondary_btn(
            "multi-cancel-btn",
            None,
            crate::t!("multi_select.exit_manage").to_string(),
            true,
            btn_h,
            btn_r,
            ui_scale,
            palette,
            cx.listener(|this, _, _, cx| {
                if !was_blind_drag_consumed() {
                    this.exit_batch_manage_mode(cx);
                }
            }),
        );

        Some(
            div()
                .id("right-pane-batch-dock")
                .debug_selector(|| "right-pane-batch-dock".to_owned())
                .w_full()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spx(ui_scale, 6.0)))
                .child(left_group)
                .child(right_exit)
                .into_any_element(),
        )
    }

    /// Renders the zero-border floating modal for assigning all checked clips to an existing
    /// or newly created custom group.
    pub(super) fn render_batch_group_modal(
        &self,
        ui_scale: f32,
        palette: &ThemePalette,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        if !self.batch_group_modal_open {
            return None;
        }
        let count = self.multi_selection.len();
        let title_str = crate::t!("multi_select.assign_group_title", count = count).to_string();

        let mut chips = div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(spx(ui_scale, 6.0)))
            .child(
                div()
                    .id("batch-group-chip-none")
                    .cursor_pointer()
                    .px(px(spx(ui_scale, 9.5)))
                    .py(px(spx(ui_scale, 4.5)))
                    .rounded(px(spx(ui_scale, 7.0)))
                    .bg(palette.bg_surface)
                    .hover(|s| s.bg(palette.bg_hover))
                    .text_size(px(spx(ui_scale, 10.5)))
                    .line_height(px(spx(ui_scale, 14.0)))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(palette.text_secondary)
                    .on_click(cx.listener(|this, _, win, cx| {
                        if !was_blind_drag_consumed() {
                            this.assign_multi_selected_group(None, win, cx);
                        }
                    }))
                    .child(crate::t!("multi_select.remove_from_group").to_string()),
            );

        for group in &self.groups {
            let gid = group.id;
            let gname = group.name.clone();
            chips = chips.child(
                div()
                    .id(SharedString::from(format!("batch-group-chip-{}", gid.0)))
                    .cursor_pointer()
                    .px(px(spx(ui_scale, 9.5)))
                    .py(px(spx(ui_scale, 4.5)))
                    .rounded(px(spx(ui_scale, 7.0)))
                    .bg(palette.accent_blue_soft)
                    .hover(|s| s.opacity(0.88))
                    .text_size(px(spx(ui_scale, 10.5)))
                    .line_height(px(spx(ui_scale, 14.0)))
                    .font_weight(ui_weight_bold())
                    .text_color(palette.accent_blue)
                    .on_click(cx.listener(move |this, _, win, cx| {
                        if !was_blind_drag_consumed() {
                            this.assign_multi_selected_group(Some(gid), win, cx);
                        }
                    }))
                    .child(gname),
            );
        }

        let card = floating_modal_card(
            "batch-group-modal-card",
            384.0,
            13.0,
            15.0,
            10.0,
            ui_scale,
            palette,
        )
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spx(ui_scale, 8.0)))
                .child(
                    div()
                        .text_size(px(spx(ui_scale, 12.5)))
                        .line_height(px(spx(ui_scale, 17.0)))
                        .font_weight(ui_weight_bold())
                        .text_color(palette.text_primary)
                        .child(title_str),
                )
                .child(settings_close_button(
                    "batch-group-modal-close",
                    ui_scale,
                    false,
                    palette,
                    cx.listener(|this, _, win, cx| {
                        this.close_batch_group_modal(win, cx);
                    }),
                )),
        )
        .child(chips)
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(spx(ui_scale, 6.0)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h(px(spx(ui_scale, 28.0)))
                        .px(px(spx(ui_scale, 8.5)))
                        .rounded(px(spx(ui_scale, 7.5)))
                        .bg(palette.bg_recessed)
                        .flex()
                        .items_center()
                        .child(input_shield(
                            "batch-group-input-shield",
                            Input::new(&self.group_input)
                                .appearance(false)
                                .cleanable(false)
                                .text_size(px(spx(ui_scale, 11.0)))
                                .into_any_element(),
                        )),
                )
                .child(modal_action_btn(
                    "batch-group-create-submit",
                    crate::t!("multi_select.create_and_assign").to_string(),
                    28.0,
                    11.0,
                    10.5,
                    palette.accent_blue,
                    palette.accent_on_primary,
                    ui_weight_bold(),
                    ui_scale,
                    cx.listener(|this, _, win, cx| {
                        this.commit_batch_group_create(win, cx);
                    }),
                )),
        );

        Some(centered_modal_overlay(
            "batch-group-modal-backdrop",
            12.0,
            card,
            ui_scale,
            cx.listener(|this, _, win, cx| {
                this.close_batch_group_modal(win, cx);
            }),
        ))
    }
}

fn batch_strip_chip(
    id: &'static str,
    label: String,
    bg: gpui_kit::Hsla,
    fg: gpui_kit::Hsla,
    ui_scale: f32,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .cursor_pointer()
        .h(px(spx(ui_scale, 19.5)))
        .px(px(spx(ui_scale, 6.5)))
        .rounded(px(spx(ui_scale, 5.0)))
        .bg(bg)
        .hover(|s| s.opacity(0.86))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(spx(ui_scale, 9.5)))
        .line_height(px(spx(ui_scale, 13.0)))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .on_mouse_down(MouseButton::Left, |_, _, _| {
            reset_blind_drag_click_guard();
        })
        .on_click(on_click)
        .child(label)
        .into_any_element()
}

#[expect(
    clippy::too_many_arguments,
    reason = "renders compact borderless secondary buttons inside the right-pane batch dock"
)]
fn batch_dock_secondary_btn(
    id: &'static str,
    icon: Option<AnyElement>,
    label: String,
    enabled: bool,
    btn_h: f32,
    btn_r: f32,
    ui_scale: f32,
    palette: &ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let icon_only = label.is_empty();
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .when(enabled, |d| {
            d.cursor_pointer().hover(|s| s.bg(palette.bg_hover))
        })
        .when(!enabled, |d| d.opacity(0.45))
        .h(px(btn_h))
        .px(px(spx(ui_scale, if icon_only { 8.0 } else { 9.0 })))
        .rounded(px(btn_r))
        .bg(palette.bg_control_secondary)
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(spx(ui_scale, 4.5)))
        .on_mouse_down(MouseButton::Left, |_, _, _| {
            reset_blind_drag_click_guard();
        })
        .on_click(on_click)
        .when_some(icon, |el, ic| el.child(ic))
        .when(!icon_only, |el| {
            el.child(
                div()
                    .text_size(px(spx(ui_scale, 10.5)))
                    .line_height(px(spx(ui_scale, 14.0)))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(palette.text_primary)
                    .child(label),
            )
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_transforms_handle_cleaning_extensions_and_developer_naming() {
        let sample = "  Hello\t  World \r\n\n  Rust 2024  ";
        assert_eq!(
            apply_text_transform(sample, TextTransformKind::Trim),
            "Hello\t  World \r\n\n  Rust 2024"
        );
        assert_eq!(
            apply_text_transform(sample, TextTransformKind::SingleLine),
            "Hello World Rust 2024"
        );
        assert_eq!(
            apply_text_transform("AbC 剪贴板", TextTransformKind::Lowercase),
            "abc 剪贴板"
        );
        assert_eq!(
            apply_text_transform("AbC 剪贴板", TextTransformKind::Uppercase),
            "ABC 剪贴板"
        );
        assert_eq!(
            apply_text_transform("b\na\nb\n", TextTransformKind::DeduplicateSortLines),
            "a\nb"
        );
        assert_eq!(
            apply_text_transform("parseHTTPResponse", TextTransformKind::SnakeCase),
            "parse_http_response"
        );
    }

    #[test]
    fn counterexample_favoriting_in_all_tab_with_hide_favorites_enabled_emits_toast() {
        assert!(should_notify_moved_to_favorites(true, true, false));
        // When `hide_favorites_in_all` is disabled or the item stays visible (e.g. search/group/favorites tab), skip toast.
        assert!(!should_notify_moved_to_favorites(true, false, false));
        assert!(!should_notify_moved_to_favorites(true, true, true));
        // Unfavoriting never claims the item moved into favorites.
        assert!(!should_notify_moved_to_favorites(false, true, false));
    }

    #[test]
    fn property_moved_to_favorites_toast_fires_iff_favorited_hidden_and_absent_from_rows() {
        for now_fav in [false, true] {
            for hide_in_all in [false, true] {
                for still_visible in [false, true] {
                    assert_eq!(
                        should_notify_moved_to_favorites(now_fav, hide_in_all, still_visible),
                        now_fav && hide_in_all && !still_visible,
                    );
                }
            }
        }
    }
}
