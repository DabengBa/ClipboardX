//! Headless GPUI test inspection and driving helpers for [`HistoryPanel`].

use cbx_model::{ClipItemId, ClipRowMeta, FilterTab};
use gpui_kit::{App, Context, Window};

use super::{HistoryPanel, RowEntry};

impl HistoryPanel {
    pub(crate) fn test_visible_row_count(&self) -> usize {
        self.rows.len()
    }

    pub(crate) fn test_active_tab(&self) -> FilterTab {
        self.active_tab
    }

    pub(crate) fn test_switch_filter_tab(&mut self, tab: FilterTab, cx: &mut Context<'_, Self>) {
        self.switch_filter_tab(tab, cx);
    }

    pub(crate) fn test_set_search_query(&mut self, query: &str, cx: &mut Context<'_, Self>) {
        self.search_query = query.to_owned();
        self.pending_search_query = None;
        self.search_debounce_task = None;
        self.refresh_items(cx);
    }

    pub(crate) fn test_first_clip_id(&self) -> Option<ClipItemId> {
        self.rows.iter().find_map(|row| match row {
            RowEntry::Clip(summary) => Some(summary.id),
            RowEntry::Vault(_) => None,
        })
    }

    pub(crate) fn test_delete_clip_with_undo(
        &mut self,
        id: ClipItemId,
        cx: &mut Context<'_, Self>,
    ) {
        self.delete_clip_with_undo(id, cx);
    }

    pub(crate) fn test_undo_last_delete(&mut self, cx: &mut Context<'_, Self>) {
        self.undo_last_delete(cx);
    }

    pub(crate) fn test_has_undo_banner(&self) -> bool {
        self.toast_banner.as_ref().is_some_and(|b| b.undoable)
    }

    pub(crate) fn test_selected_vault_is_some(&self) -> bool {
        self.selected_vault.is_some()
    }

    pub(crate) fn test_begin_content_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.begin_content_edit(window, cx);
    }

    pub(crate) fn test_content_editor_value(&self, cx: &App) -> String {
        self.content_input.read(cx).value().to_string()
    }

    pub(crate) fn test_set_content_editor_value(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.content_input
            .update(cx, |s, cx| s.set_value(text.to_owned(), window, cx));
    }

    pub(crate) fn test_save_content_edit_in_place(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.save_content_edit(false, false, window, cx);
    }

    pub(crate) fn test_restore_original_content(
        &mut self,
        id: ClipItemId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.restore_original_content(id, window, cx);
    }

    pub(crate) fn test_select_all_visible_clips(&mut self, cx: &mut Context<'_, Self>) -> usize {
        self.multi_selection.clear();
        if self.is_slim || self.active_tab == FilterTab::Accounts {
            self.batch_manage_mode = false;
            cx.notify();
            return 0;
        }
        self.batch_manage_mode = true;
        for (idx, row) in self.rows.iter().enumerate() {
            if let RowEntry::Clip(summary) = row {
                self.multi_selection.toggle(summary.id, idx);
            }
        }
        cx.notify();
        self.multi_selection.len()
    }

    pub(crate) fn test_is_batch_manage_mode(&self) -> bool {
        self.is_dual_batch_mode()
    }

    pub(crate) fn test_visible_clip_count(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| matches!(r, RowEntry::Clip(_)))
            .count()
    }

    pub(crate) fn test_is_search_focused(&self, window: &Window, cx: &App) -> bool {
        self.is_search_focused(window, cx)
    }

    pub(crate) fn test_active_index(&self) -> Option<usize> {
        self.active_index
    }

    pub(crate) fn test_external_context_anchor_row(&self) -> Option<usize> {
        self.external_context_anchor_row
    }

    pub(crate) fn test_first_clip_summary(&self) -> Option<ClipRowMeta> {
        self.rows.iter().find_map(|r| match r {
            RowEntry::Clip(s) => Some((**s).clone()),
            RowEntry::Vault(_) => None,
        })
    }

    pub(crate) fn test_toast_message(&self) -> Option<String> {
        self.toast_banner.as_ref().map(|b| b.message.clone())
    }
}
