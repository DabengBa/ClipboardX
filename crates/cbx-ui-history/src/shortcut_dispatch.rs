//! Shortcut action dispatch stages for [`HistoryPanel`]: grouped handlers for navigation,
//! clipboard/copy, edit, and panel/action shortcuts.

use std::time::Instant;

use cbx_domain::AutofillAction;
use cbx_domain::{ClipKind, FilterTab, PinMoveDirection, ShortcutAction};
use cbx_shell_fsm::SearchFocusTrigger;
use gpui_kit::{Context, Window};

use super::{HistoryPanel, INITIAL_FETCH_LIMIT, PanelRequest, RowEntry};

impl HistoryPanel {
    /// Executes a canonical [`ShortcutAction`] resolved from either a GPUI `KeyDownEvent` or the
    /// non-activating passive-overlay keyboard router, returning `true` when consumed.
    pub fn dispatch_shortcut_action(
        &mut self,
        action: ShortcutAction,
        search_focused: bool,
        search_empty: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if search_focused && !search_empty && action.yields_to_non_empty_focused_search() {
            return false;
        }

        match action {
            ShortcutAction::UndoDelete
            | ShortcutAction::MovePinnedUp
            | ShortcutAction::MovePinnedDown
            | ShortcutAction::ExtendSelectionUp
            | ShortcutAction::ExtendSelectionDown
            | ShortcutAction::SelectPrev
            | ShortcutAction::SelectNext
            | ShortcutAction::SelectPageUp
            | ShortcutAction::SelectPageDown
            | ShortcutAction::SelectFirst
            | ShortcutAction::SelectLast
            | ShortcutAction::ToggleSpacePreview => self.dispatch_navigation_shortcut(action, cx),
            ShortcutAction::PasteOrAutofill
            | ShortcutAction::PastePlainOrPasswordOnly
            | ShortcutAction::CopyOnly
            | ShortcutAction::CopyOnlyAndDismiss
            | ShortcutAction::CopyOcrText
            | ShortcutAction::PasteVaultUsername
            | ShortcutAction::QuickPasteIndex(_) => self.dispatch_clipboard_shortcut(action, cx),
            ShortcutAction::EditContentOrVault
            | ShortcutAction::EditAlias
            | ShortcutAction::MoveToGroup
            | ShortcutAction::NewVaultEntry => self.dispatch_edit_shortcut(action, window, cx),
            ShortcutAction::HideOrClearSearch
            | ShortcutAction::ToggleCompactMode
            | ShortcutAction::ToggleGroupFilter
            | ShortcutAction::PinToScreen
            | ShortcutAction::ToggleTopPin
            | ShortcutAction::ToggleFavorite
            | ShortcutAction::ToggleBatchSelectAll
            | ShortcutAction::DeleteItem
            | ShortcutAction::ForceDeleteItem
            | ShortcutAction::BackspaceDelete
            | ShortcutAction::ClearUnprotectedPrompt
            | ShortcutAction::FocusSearch
            | ShortcutAction::NextFilterTab
            | ShortcutAction::PrevFilterTab => {
                self.dispatch_panel_action_shortcut(action, window, cx)
            }
        }
    }

    fn dispatch_navigation_shortcut(
        &mut self,
        action: ShortcutAction,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        match action {
            ShortcutAction::UndoDelete => {
                let live_epochs = self.ports.query().live_epochs();
                if self.undo_stack.has_valid_at(Instant::now(), live_epochs) {
                    self.undo_last_delete(cx);
                    return true;
                }
                false
            }
            ShortcutAction::MovePinnedUp => {
                if let Some(idx) = self.active_index
                    && let Some(RowEntry::Clip(summary)) = self.rows.get(idx)
                    && summary.is_top_pinned()
                {
                    let id = summary.id;
                    self.move_pinned_and_follow(id, PinMoveDirection::Up, cx);
                }
                true
            }
            ShortcutAction::MovePinnedDown => {
                if let Some(idx) = self.active_index
                    && let Some(RowEntry::Clip(summary)) = self.rows.get(idx)
                    && summary.is_top_pinned()
                {
                    let id = summary.id;
                    self.move_pinned_and_follow(id, PinMoveDirection::Down, cx);
                }
                true
            }
            ShortcutAction::ExtendSelectionUp => {
                if !self.is_slim && !self.rows.is_empty() && self.active_tab != FilterTab::Accounts
                {
                    self.batch_manage_mode = true;
                    let cur = self.active_index.unwrap_or(0);
                    let next = cur.saturating_sub(1);
                    self.multi_selection.select_range(&self.rows, cur, next);
                    self.select_index(next, cx);
                }
                true
            }
            ShortcutAction::ExtendSelectionDown => {
                if !self.is_slim && !self.rows.is_empty() && self.active_tab != FilterTab::Accounts
                {
                    self.batch_manage_mode = true;
                    if self
                        .active_index
                        .is_some_and(|cur| cur + 4 >= self.rows.len())
                    {
                        let _ = self.maybe_load_more(cx);
                    }
                    let cur = self.active_index.unwrap_or(0);
                    let next = (cur + 1).min(self.rows.len() - 1);
                    self.multi_selection.select_range(&self.rows, cur, next);
                    self.select_index(next, cx);
                }
                true
            }
            ShortcutAction::SelectPrev => {
                if !self.rows.is_empty() {
                    if !self.is_dual_batch_mode() {
                        self.multi_selection.clear();
                    }
                    let next = match self.active_index {
                        Some(cur) => cur.saturating_sub(1),
                        None => self.rows.len() - 1,
                    };
                    self.select_index(next, cx);
                }
                true
            }
            ShortcutAction::SelectNext => {
                if !self.rows.is_empty() {
                    if !self.is_dual_batch_mode() {
                        self.multi_selection.clear();
                    }
                    if self
                        .active_index
                        .is_some_and(|cur| cur + 4 >= self.rows.len())
                    {
                        let _ = self.maybe_load_more(cx);
                    }
                    let next = match self.active_index {
                        Some(cur) => (cur + 1).min(self.rows.len() - 1),
                        None => 0,
                    };
                    self.select_index(next, cx);
                }
                true
            }
            ShortcutAction::SelectPageUp => {
                if !self.rows.is_empty() {
                    self.multi_selection.clear();
                    let next = self.active_index.unwrap_or(0).saturating_sub(7);
                    self.select_index(next, cx);
                }
                true
            }
            ShortcutAction::SelectPageDown => {
                if !self.rows.is_empty() {
                    self.multi_selection.clear();
                    if self
                        .active_index
                        .is_some_and(|cur| cur + 10 >= self.rows.len())
                    {
                        let _ = self.maybe_load_more(cx);
                    }
                    let next = (self.active_index.unwrap_or(0) + 7).min(self.rows.len() - 1);
                    self.select_index(next, cx);
                }
                true
            }
            ShortcutAction::SelectFirst => {
                if !self.search_query.is_empty() {
                    return false;
                }
                if !self.rows.is_empty() {
                    self.multi_selection.clear();
                    self.select_index(0, cx);
                }
                true
            }
            ShortcutAction::SelectLast => {
                if !self.search_query.is_empty() {
                    return false;
                }
                if !self.rows.is_empty() {
                    self.multi_selection.clear();
                    let _ = self.maybe_load_more(cx);
                    self.select_index(self.rows.len() - 1, cx);
                }
                true
            }
            ShortcutAction::ToggleSpacePreview => {
                if self.is_slim {
                    if let Some(idx) = self.active_index {
                        let req = self.hover_preview_request_for_index(idx, true);
                        (self.on_request)(PanelRequest::HoverPreview(req));
                    }
                } else if self
                    .selected_item
                    .as_ref()
                    .is_some_and(|it| self.clip_shows_image_canvas(it.summary.id, it.summary.kind))
                {
                    self.image_viewport.toggle_actual_size();
                    self.sync_active_image_resolution(cx);
                    cx.notify();
                }
                true
            }
            _ => false,
        }
    }

    fn dispatch_clipboard_shortcut(
        &mut self,
        action: ShortcutAction,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        match action {
            ShortcutAction::PasteOrAutofill | ShortcutAction::PastePlainOrPasswordOnly => {
                let shift = matches!(action, ShortcutAction::PastePlainOrPasswordOnly);
                if self.is_dual_batch_mode() {
                    if self.multi_selection.has_selection() {
                        let sep = if shift { " " } else { "\n" };
                        self.execute_multi_merge_paste(sep, cx);
                    }
                } else {
                    self.activate_selected(shift, cx);
                }
                true
            }
            ShortcutAction::CopyOnly => {
                if !self.is_query_settled_for_activation() {
                    return true;
                }
                let (applied_ds, applied_vault, _applied_priv) =
                    self.query_coordinator.applied_epochs();
                if let Some(idx) = self.active_index {
                    match self.rows.get(idx).cloned() {
                        Some(RowEntry::Clip(summary)) => {
                            if let Some(intent) = self.capture_clip_intent_for_id(summary.id) {
                                let _ = self.activate_captured_clip_intent(
                                    intent,
                                    false,
                                    Some(false),
                                    true,
                                    cx,
                                );
                            }
                            return true;
                        }
                        Some(RowEntry::Vault(entry)) => {
                            if !self.ports.query().authorize_vault_access(
                                entry.id,
                                applied_ds,
                                applied_vault,
                            ) {
                                return true;
                            }
                            if self.copy_vault_password_by_id(entry.id, cx) {
                                self.record_copied_feedback("vault_password".to_owned(), cx);
                            }
                            return true;
                        }
                        None => {}
                    }
                }
                false
            }
            ShortcutAction::CopyOnlyAndDismiss => {
                self.flush_pending_search(cx);
                if !self.is_query_settled_for_activation() {
                    return true;
                }
                if self.is_dual_batch_mode() {
                    if self.multi_selection.has_selection() {
                        self.execute_multi_merge_copy_only_and_dismiss("\n", cx);
                    }
                    return true;
                }
                let (applied_ds, applied_vault, applied_priv) =
                    self.query_coordinator.applied_epochs();
                if let Some(idx) = self.active_index {
                    match self.rows.get(idx).cloned() {
                        Some(RowEntry::Clip(summary)) => {
                            let id = summary.id;
                            if !self.ports.query().authorize_clip_access(
                                id,
                                applied_ds,
                                applied_priv,
                            ) {
                                return true;
                            }
                            match self.ports.paste().execute_paste_with_mode(id, false, true) {
                                Ok(()) => {
                                    self.record_copied_feedback("clip".to_owned(), cx);
                                    (self.on_request)(PanelRequest::AfterPaste);
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        error = %err,
                                        "shortcut copy-only-and-dismiss failed"
                                    );
                                    self.show_toast(
                                        cbx_config::t!(
                                            "preview.copy_failed_toast",
                                            error = err.to_string()
                                        )
                                        .into_owned(),
                                        cx,
                                    );
                                }
                            }
                            return true;
                        }
                        Some(RowEntry::Vault(entry)) => {
                            if !self.ports.query().authorize_vault_access(
                                entry.id,
                                applied_ds,
                                applied_vault,
                            ) {
                                return true;
                            }
                            if self.copy_vault_password_by_id(entry.id, cx) {
                                self.record_copied_feedback("vault_password".to_owned(), cx);
                                (self.on_request)(PanelRequest::AfterPaste);
                            }
                            return true;
                        }
                        None => {}
                    }
                }
                false
            }
            ShortcutAction::CopyOcrText => {
                if !self.is_query_settled_for_activation() {
                    return true;
                }
                if let Some(idx) = self.active_index
                    && let Some(RowEntry::Clip(summary)) = self.rows.get(idx).cloned()
                    && !summary.ocr_text.trim().is_empty()
                    && let Some(intent) = self.capture_clip_intent_for_id(summary.id)
                {
                    let outcome = self.ports.paste().execute_checked_activation(
                        cbx_domain::CheckedActivationKind::ClipOcrText {
                            version: intent.version,
                            ocr_text: summary.ocr_text.trim().to_owned(),
                            copy_only: true,
                        },
                        intent.precondition,
                    );
                    match outcome {
                        cbx_domain::ActivationOutcome::Executed { .. } => {
                            self.record_copied_feedback("ocr".to_owned(), cx);
                        }
                        cbx_domain::ActivationOutcome::CancelledBeforeWrite { .. } => {}
                        cbx_domain::ActivationOutcome::FailedBeforeWrite { error } => {
                            tracing::warn!(error = %error, "shortcut copy OCR text failed");
                            self.show_toast(
                                cbx_config::t!("preview.copy_failed_toast", error = error)
                                    .into_owned(),
                                cx,
                            );
                        }
                    }
                }
                true
            }
            ShortcutAction::PasteVaultUsername => {
                if !self.is_query_settled_for_activation() {
                    return true;
                }
                if let Some(idx) = self.active_index
                    && let Some(RowEntry::Vault(entry)) = self.rows.get(idx).cloned()
                {
                    let _ =
                        self.activate_vault_entry_checked(&entry, AutofillAction::UsernameOnly, cx);
                }
                true
            }
            ShortcutAction::QuickPasteIndex(slot) => {
                self.activate_slot(usize::from(slot), cx);
                true
            }
            _ => false,
        }
    }

    fn dispatch_edit_shortcut(
        &mut self,
        action: ShortcutAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        match action {
            ShortcutAction::EditContentOrVault => {
                if let Some(idx) = self.active_index {
                    match self.rows.get(idx).cloned() {
                        Some(RowEntry::Vault(row_meta)) => {
                            if self.is_slim {
                                self.toggle_compact(window, cx);
                            }
                            if let Ok(secret) = self
                                .ports
                                .vault_data()
                                .load_vault_secret(row_meta.id, self.vault_view_epoch)
                            {
                                self.ensure_vault_inputs(window, cx);
                                self.vault_ui.open_edit(&row_meta, &secret, window, cx);
                                cx.notify();
                            }
                        }
                        Some(RowEntry::Clip(summary)) => {
                            if matches!(summary.kind, ClipKind::Text | ClipKind::RichText) {
                                self.begin_content_edit(window, cx);
                            } else {
                                self.begin_alias_edit(window, cx);
                            }
                        }
                        None => {}
                    }
                }
                true
            }
            ShortcutAction::EditAlias => {
                self.begin_alias_edit(window, cx);
                true
            }
            ShortcutAction::MoveToGroup => {
                self.begin_group_edit(window, cx);
                true
            }
            ShortcutAction::NewVaultEntry => {
                self.active_tab = FilterTab::Accounts;
                self.retarget_tab_spring(FilterTab::Accounts);
                self.revealed_vault_secret = None;
                self.refresh_items_with_scroll(cx, true);
                if self.ports.query().render_snapshot().vault_unlocked {
                    if self.is_slim {
                        self.toggle_compact(window, cx);
                    }
                    self.ensure_vault_inputs(window, cx);
                    self.vault_ui.open_new(window, cx);
                }
                true
            }
            _ => false,
        }
    }

    fn dispatch_panel_action_shortcut(
        &mut self,
        action: ShortcutAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        match action {
            ShortcutAction::HideOrClearSearch => {
                if self.external_context_anchor_row.is_some() {
                    self.external_context_anchor_row = None;
                    (self.on_request)(PanelRequest::CloseExternalContextMenu);
                    cx.notify();
                    return true;
                }
                if self.is_dual_batch_mode() {
                    self.exit_batch_manage_mode(cx);
                } else if self.multi_selection.clear() {
                    cx.notify();
                } else if self.active_group.is_some() {
                    self.active_group = None;
                    self.fetch_limit = INITIAL_FETCH_LIMIT;
                    self.apply_nonblocking_summon_projection(cx, true);
                } else if !self.search_query.is_empty() || self.pending_search_query.is_some() {
                    self.pending_search_query = None;
                    self.search_debounce_task = None;
                    self.search_query.clear();
                    self.fetch_limit = INITIAL_FETCH_LIMIT;
                    self.search_input
                        .update(cx, |state, cx| state.set_value("", window, cx));
                    self.focus_panel_host(window, cx);
                    self.apply_search_clear_projection(cx);
                } else {
                    self.request_hide_window(cx);
                }
                true
            }
            ShortcutAction::ToggleCompactMode => {
                self.toggle_compact(window, cx);
                true
            }
            ShortcutAction::ToggleGroupFilter => {
                if self.active_tab != FilterTab::Accounts {
                    self.toggle_group_popover(window, cx);
                }
                true
            }
            ShortcutAction::PinToScreen => {
                if let Some(idx) = self.active_index
                    && let Some(RowEntry::Clip(summary)) = self.rows.get(idx)
                {
                    (self.on_request)(PanelRequest::PinToScreen(summary.id));
                }
                true
            }
            ShortcutAction::ToggleTopPin => {
                if let Some(idx) = self.active_index
                    && let Some(RowEntry::Clip(summary)) = self.rows.get(idx).cloned()
                {
                    self.toggle_top_pin_and_follow(summary.id, summary.is_top_pinned(), cx);
                }
                true
            }
            ShortcutAction::ToggleFavorite => {
                if let Some(idx) = self.active_index
                    && let Some(RowEntry::Clip(summary)) = self.rows.get(idx)
                {
                    let id = summary.id;
                    self.toggle_favorite_and_notify(id, cx);
                }
                true
            }
            ShortcutAction::ToggleBatchSelectAll => {
                if !self.is_slim && self.active_tab != FilterTab::Accounts && !self.rows.is_empty()
                {
                    self.batch_manage_mode = true;
                    let _ = self.multi_selection.toggle_all_unprotected(&self.rows);
                    cx.notify();
                    return true;
                }
                false
            }
            ShortcutAction::DeleteItem | ShortcutAction::ForceDeleteItem => {
                self.delete_selected(cx);
                true
            }
            ShortcutAction::BackspaceDelete => {
                if self.is_dual_batch_mode() {
                    self.delete_selected(cx);
                    return true;
                }
                false
            }
            ShortcutAction::ClearUnprotectedPrompt => {
                if self.active_tab != FilterTab::Accounts && !self.is_slim {
                    self.open_clear_unpinned_prompt(cx);
                } else {
                    self.delete_selected(cx);
                }
                true
            }
            ShortcutAction::FocusSearch => {
                (self.on_request)(PanelRequest::CloseExternalContextMenu);
                self.ports
                    .desktop()
                    .set_main_window_no_activate_click(false);
                self.focus_for_trigger(SearchFocusTrigger::ExplicitShortcut, window, cx);
                true
            }
            ShortcutAction::NextFilterTab => {
                let next = self.active_tab.next();
                self.switch_filter_tab(next, cx);
                true
            }
            ShortcutAction::PrevFilterTab => {
                let prev = self.active_tab.prev();
                self.switch_filter_tab(prev, cx);
                true
            }
            _ => false,
        }
    }
}
