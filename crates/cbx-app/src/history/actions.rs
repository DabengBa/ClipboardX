//! Keyboard shortcut dispatch, search debounce policy, row activation, and context menu execution.

use std::time::{Duration, Instant};

use cbx_model::{
    ClipItemId, ClipKind, ClipboardPayload, FilterTab, HotkeyKeyDecision, PinMoveDirection,
    ShortcutAction, resolve_panel_shortcut,
};
use cbx_platform::AutofillAction;
use cbx_shell_fsm::SearchFocusTrigger;
use cbx_ui_primitives::handle_hotkey_key_down;
use gpui_kit::{App, Context, Focusable, Global, KeyBinding, KeyDownEvent, Window};

use super::{
    ContextMenuAction, HistoryPanel, INITIAL_FETCH_LIMIT, PanelRequest, RowEntry,
    SEARCH_DEBOUNCE_MS,
};

gpui_kit::actions!(cbx_history_panel, [CycleNextFilterTab, CyclePrevFilterTab]);

/// Key-binding context active on the history panel root whenever no inline editor or modal
/// subform owns focus, allowing `Tab` / `Shift+Tab` (and `Ctrl+Tab` / `Ctrl+Shift+Tab`) to cycle
/// top filter tabs ahead of `gpui-kit`'s outer `Root` focus-traversal bindings.
pub(super) const HISTORY_PANEL_KEY_CONTEXT: &str = "ClipboardXHistoryPanel";

struct HistoryPanelKeyBindingsInstalled;
impl Global for HistoryPanelKeyBindingsInstalled {}

pub(super) fn ensure_history_panel_key_bindings(cx: &mut App) {
    if cx.has_global::<HistoryPanelKeyBindingsInstalled>() {
        return;
    }
    cx.set_global(HistoryPanelKeyBindingsInstalled);
    cx.bind_keys([
        KeyBinding::new("tab", CycleNextFilterTab, Some(HISTORY_PANEL_KEY_CONTEXT)),
        KeyBinding::new(
            "ctrl-tab",
            CycleNextFilterTab,
            Some(HISTORY_PANEL_KEY_CONTEXT),
        ),
        KeyBinding::new(
            "shift-tab",
            CyclePrevFilterTab,
            Some(HISTORY_PANEL_KEY_CONTEXT),
        ),
        KeyBinding::new(
            "ctrl-shift-tab",
            CyclePrevFilterTab,
            Some(HISTORY_PANEL_KEY_CONTEXT),
        ),
    ]);
}

/// Returns the search debounce delay in milliseconds:
/// `0ms` for clearing the search query (immediate reset), `60ms` for non-empty typing.
pub(crate) fn search_debounce_delay_ms(query: &str) -> u64 {
    if query.is_empty() {
        0
    } else {
        SEARCH_DEBOUNCE_MS
    }
}

/// Decides whether `Ctrl/Cmd+Z` should trigger deleted-clip undo rather than native text-input undo:
/// - Never intercepts while an inline subform (alias/group/content/vault editor) is active.
/// - Never intercepts while the user is actively typing a non-empty search query in the search box.
/// - Triggers undo when a valid non-expired undo batch exists and the search box is either unfocused or empty.
pub(crate) fn should_handle_undo_shortcut(
    in_subform: bool,
    search_focused: bool,
    search_empty: bool,
    has_pending_undo: bool,
) -> bool {
    !in_subform && has_pending_undo && (!search_focused || search_empty)
}

/// Extracts a single printable character eligible for list-focused type-to-search promotion.
///
/// Enforces two strict safety invariants across Windows, macOS, and Linux:
/// 1. Any active IME composition (`is_composing`) or modifier chord (`ctrl` / `alt` / `platform`)
///    returns `None` so CJK candidate input and system/app shortcuts are never intercepted.
/// 2. Whitespace (such as Space, reserved for quick preview) and control/named keys (`enter`,
///    `escape`, `tab`, `backspace`, `up`, `f2`, etc.) return `None`.
pub(crate) fn extract_type_to_search_char(
    key: &str,
    key_char: Option<&str>,
    ctrl: bool,
    alt: bool,
    platform: bool,
    is_composing: bool,
) -> Option<char> {
    if is_composing || ctrl || alt || platform {
        return None;
    }
    let single_printable = |s: &str| -> Option<char> {
        let mut chars = s.chars();
        let ch = chars.next()?;
        if chars.next().is_some() || ch.is_control() || ch.is_whitespace() {
            return None;
        }
        Some(ch)
    };
    key_char
        .and_then(single_printable)
        .or_else(|| single_printable(key))
}

impl HistoryPanel {
    /// Schedules search refresh: `0ms` immediate reset when clearing input, `60ms` debounce for typing.
    pub(super) fn schedule_search_query(&mut self, text: String, cx: &mut Context<'_, Self>) {
        let delay_ms = search_debounce_delay_ms(&text);
        if delay_ms == 0 {
            self.pending_search_query = None;
            self.search_debounce_task = None;
            if text != self.search_query {
                self.search_query = text;
                self.fetch_limit = INITIAL_FETCH_LIMIT;
                self.active_index = None;
                self.pointer_hovered_index = None;
                self.multi_selection.clear();
                self.refresh_items_with_scroll(cx, true);
            }
            return;
        }
        if self.pending_search_query.as_deref() == Some(text.as_str())
            || (self.pending_search_query.is_none() && self.search_query == text)
        {
            return;
        }
        self.pending_search_query = Some(text.clone());
        self.search_debounce_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(delay_ms))
                .await;
            let _ = weak.update(cx, |panel, cx| {
                if panel.pending_search_query.as_deref() == Some(text.as_str()) {
                    panel.flush_pending_search(cx);
                }
            });
        }));
    }

    /// Synchronously applies any pending debounced search query (called before `Enter` / paste
    /// activation so fast typists never paste a stale pre-filter entry).
    pub(crate) fn flush_pending_search(&mut self, cx: &mut Context<'_, Self>) -> bool {
        self.search_debounce_task = None;
        let pending = self.pending_search_query.take();
        let live_text = self.search_input.read(cx).value().to_string();
        let next = pending.unwrap_or(live_text);
        if next == self.search_query {
            return false;
        }
        self.search_query = next;
        self.fetch_limit = INITIAL_FETCH_LIMIT;
        self.active_index = None;
        self.pointer_hovered_index = None;
        self.multi_selection.clear();
        self.refresh_items_with_scroll(cx, true);
        true
    }

    /// Flushes any pending debounced search before activating the currently highlighted entry,
    /// locking the concrete `ClipItemId` so asynchronous `move_to_top_on_use` reorders never mis-paste.
    pub(super) fn activate_selected(&mut self, shift: bool, cx: &mut Context<'_, Self>) {
        self.flush_pending_search(cx);
        let Some(idx) = self.active_index else {
            return;
        };
        let Some(row) = self.rows.get(idx).cloned() else {
            return;
        };
        self.activate_row_entry(row, shift);
    }

    /// Activates a specific clip locked by `ClipItemId` (never re-indexing into a shifting row list).
    pub(super) fn activate_clip_by_id(
        &mut self,
        clip_id: ClipItemId,
        shift: bool,
        cx: &mut Context<'_, Self>,
    ) {
        self.flush_pending_search(cx);
        let matched = self
            .rows
            .iter()
            .enumerate()
            .find_map(|(idx, row)| match row {
                RowEntry::Clip(summary) if summary.id == clip_id => Some((idx, summary.clone())),
                _ => None,
            });
        if let Some((cur_idx, summary)) = matched {
            self.select_index(cur_idx, cx);
            self.activate_row_entry(RowEntry::Clip(summary), shift);
            return;
        }
        if let Err(err) = self.runtime.execute_paste(clip_id, shift, false) {
            tracing::warn!(error = %err, "clip activation by id failed");
        }
        (self.on_request)(PanelRequest::AfterPaste);
    }

    pub(super) fn activate_row_entry(&self, row: RowEntry, shift: bool) {
        match row {
            RowEntry::Clip(summary) => {
                if shift && summary.kind == ClipKind::Image && !summary.ocr_text.trim().is_empty() {
                    self.runtime
                        .execute_raw_text_paste(summary.ocr_text.trim().to_owned());
                    self.runtime.commit_clip_usage(summary.id);
                    (self.on_request)(PanelRequest::AfterPaste);
                    return;
                }
                if let Err(err) = self.runtime.execute_paste(summary.id, shift, false) {
                    tracing::warn!(error = %err, "paste execution failed");
                }
                (self.on_request)(PanelRequest::AfterPaste);
            }
            RowEntry::Vault(entry) => {
                let action = if shift {
                    AutofillAction::PasswordOnly
                } else {
                    AutofillAction::FullSequence
                };
                self.runtime.execute_vault_autofill(entry.id, action);
                (self.on_request)(PanelRequest::AfterPaste);
            }
        }
    }

    pub(super) fn activate_slot(&mut self, one_based_slot: usize, cx: &mut Context<'_, Self>) {
        self.flush_pending_search(cx);
        let Some(idx) = one_based_slot.checked_sub(1) else {
            return;
        };
        let Some(row) = self.rows.get(idx).cloned() else {
            return;
        };
        self.activate_row_entry(row, false);
    }

    pub(super) fn execute_context_menu_action(
        &mut self,
        action: ContextMenuAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match action {
            ContextMenuAction::ClipPaste { id, plain } => {
                if plain {
                    let _ = self.runtime.execute_paste_with_mode(id, true, false);
                } else {
                    let _ = self.runtime.execute_paste(id, false, false);
                }
                (self.on_request)(PanelRequest::AfterPaste);
            }
            ContextMenuAction::ClipCopyOnly(id) => {
                let _ = self.runtime.execute_paste_with_mode(id, false, true);
                cx.notify();
            }
            ContextMenuAction::ClipCopyFilePaths(id) => {
                self.copy_file_paths_for_clip(id, cx);
            }
            ContextMenuAction::OpenTextCleanSubmenu => {
                if !self.is_slim {
                    self.close_transient_overlays_for_open();
                    self.text_clean_popover_open = true;
                    cx.notify();
                }
            }
            ContextMenuAction::ClipCleanTransform {
                id,
                kind,
                copy_only,
            } => {
                self.clean_transform_text_clip(id, kind, copy_only, cx);
            }
            ContextMenuAction::ClipPinToScreen(id) => {
                (self.on_request)(PanelRequest::PinToScreen(id));
                cx.notify();
            }
            ContextMenuAction::ClipJumpToTimeline(id) => {
                let _ = self.jump_to_clip_in_timeline(id, window, cx);
            }
            ContextMenuAction::ClipMovePinned { id, direction } => {
                self.move_pinned_and_follow(id, direction, cx);
            }
            ContextMenuAction::ClipCopyOcr(ocr_text) => {
                let payload = ClipboardPayload::Text { plain: ocr_text };
                let _ = self.runtime.write_clipboard_with_copy_cue(&payload);
                self.record_copied_feedback("ocr".to_owned(), cx);
            }
            ContextMenuAction::ClipEditAlias => {
                self.begin_alias_edit(window, cx);
            }
            ContextMenuAction::ClipAssignGroup => {
                self.begin_group_edit(window, cx);
            }
            ContextMenuAction::ClipEditContent => {
                self.begin_content_edit(window, cx);
            }
            ContextMenuAction::ClipOpenExternalEditor(id) => {
                self.open_clip_in_external_editor(id, window, cx);
            }
            ContextMenuAction::ClipDelete(id) => {
                self.delete_clip_with_undo(id, cx);
            }
            ContextMenuAction::VaultAutofill { id, action } => {
                self.runtime.execute_vault_autofill(id, action);
                (self.on_request)(PanelRequest::AfterPaste);
            }
            ContextMenuAction::VaultEdit(row_meta) => {
                if self.is_slim {
                    self.toggle_compact(window, cx);
                }
                match self.runtime.engine.load_vault_secret(row_meta.id) {
                    Ok(secret) => {
                        self.vault_ui.open_edit(&row_meta, &secret, window, cx);
                        cx.notify();
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "load vault secret for context edit failed");
                        self.revealed_vault_secret = None;
                        self.refresh_items(cx);
                    }
                }
            }
            ContextMenuAction::VaultDelete(id) => {
                let _ = self.runtime.engine.delete_vault_entry(id);
                if self
                    .revealed_vault_secret
                    .as_ref()
                    .is_some_and(|(vid, _)| *vid == id)
                {
                    self.revealed_vault_secret = None;
                }
                self.refresh_items(cx);
            }
        }
    }

    pub(crate) fn is_subform_focused(&self, window: &Window, cx: &App) -> bool {
        if self.vault_ui.editor_open
            || self.alias_editing_id.is_some()
            || self.group_editing_id.is_some()
            || self.content_editing_id.is_some()
            || self.confirm_clear_open
            || self.batch_group_modal_open
            || self.is_group_popover_interactive_submode()
            || self.is_color_picker_open()
            || self.is_lan_drop_open()
        {
            return true;
        }
        let pass_focus = self.vault_ui.passphrase_input.read(cx).focus_handle(cx);
        pass_focus.is_focused(window)
    }

    pub(super) fn has_active_ime_composition(&self, cx: &App) -> bool {
        if [
            &self.search_input,
            &self.alias_input,
            &self.group_input,
            &self.tag_input,
        ]
        .into_iter()
        .any(|input| input.read(cx).is_composing())
        {
            return true;
        }
        if self.content_editing_id.is_some() && self.content_input.read(cx).is_composing() {
            return true;
        }
        self.vault_ui.has_ime_composition(cx)
    }

    pub(super) fn handle_cycle_next_filter_tab(
        &mut self,
        _: &CycleNextFilterTab,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.has_active_ime_composition(cx) || self.is_subform_focused(window, cx) {
            return;
        }
        let search_focused = self.is_search_focused(window, cx);
        let search_empty = self.search_input.read(cx).value().is_empty();
        let _ = self.dispatch_shortcut_action(
            ShortcutAction::NextFilterTab,
            search_focused,
            search_empty,
            window,
            cx,
        );
    }

    pub(super) fn handle_cycle_prev_filter_tab(
        &mut self,
        _: &CyclePrevFilterTab,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.has_active_ime_composition(cx) || self.is_subform_focused(window, cx) {
            return;
        }
        let search_focused = self.is_search_focused(window, cx);
        let search_empty = self.search_input.read(cx).value().is_empty();
        let _ = self.dispatch_shortcut_action(
            ShortcutAction::PrevFilterTab,
            search_focused,
            search_empty,
            window,
            cx,
        );
    }

    /// Runs the unified `Escape` dismissal cascade for nested modals, popovers, inline editors,
    /// external context menu, and vault passphrase focus—shared identically between the active
    /// GPUI key handler and the non-activating passive-overlay keyboard router.
    ///
    /// Returns `true` when an inner layer consumed `Escape` (so the caller must NOT dismiss the
    /// main panel).
    pub(crate) fn handle_escape_cascade(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if self.is_lan_drop_open() {
            self.close_lan_drop_modal(window, cx);
            return true;
        }
        if self.is_color_picker_open() {
            self.close_color_picker(window, cx);
            return true;
        }
        if self.batch_group_modal_open {
            self.close_batch_group_modal(window, cx);
            return true;
        }
        if self.confirm_clear_open {
            self.confirm_clear_open = false;
            self.scoped_clear_ids = None;
            self.focus_for_trigger(SearchFocusTrigger::SubmodalDismissed, window, cx);
            cx.notify();
            return true;
        }
        if self.close_toolbox_popover() {
            cx.notify();
            return true;
        }
        if self.text_clean_popover_open {
            self.text_clean_popover_open = false;
            self.text_clean_hovered_kind = None;
            cx.notify();
            return true;
        }
        if self.is_group_popover_open() {
            if self.is_group_popover_interactive_submode() {
                self.cancel_popover_group_mode(window, cx);
            } else {
                self.close_group_popover();
                cx.notify();
            }
            return true;
        }
        if self.external_context_anchor_row.is_some() {
            self.external_context_anchor_row = None;
            (self.on_request)(PanelRequest::CloseExternalContextMenu);
            cx.notify();
            return true;
        }
        if self.vault_ui.editor_open {
            self.vault_ui.clear_sensitive_editor(window, cx);
            self.focus_for_trigger(SearchFocusTrigger::SubmodalDismissed, window, cx);
            cx.notify();
            return true;
        }
        if self.content_editing_id.is_some() {
            self.close_content_editor(window, cx);
            return true;
        }
        if self.alias_editing_id.is_some() || self.group_editing_id.is_some() {
            self.close_note_and_group_editor(window, cx);
            return true;
        }
        let pass_focused = self
            .vault_ui
            .passphrase_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        if pass_focused {
            let has_val = !self.vault_ui.passphrase_input.read(cx).value().is_empty();
            if has_val {
                self.vault_ui
                    .passphrase_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
            } else {
                self.active_tab = FilterTab::All;
                self.retarget_tab_spring(FilterTab::All);
                self.revealed_vault_secret = None;
                self.focus_for_trigger(SearchFocusTrigger::SubmodalDismissed, window, cx);
                self.refresh_items_with_scroll(cx, true);
            }
            return true;
        }
        false
    }

    pub(super) fn handle_capture_key_down(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.has_active_ime_composition(cx) {
            return;
        }

        let key = ev.keystroke.key.as_str();
        let mods = ev.keystroke.modifiers;
        let secondary = mods.secondary(cx);

        match handle_hotkey_key_down(key) {
            HotkeyKeyDecision::SwallowRepeat => {
                cx.stop_propagation();
                return;
            }
            HotkeyKeyDecision::ReleasedAndFocusSearch => {
                self.restore_root_focus_if_unlocked(window, cx);
            }
            HotkeyKeyDecision::PassThrough => {}
        }

        if key == "escape" && self.handle_escape_cascade(window, cx) {
            cx.stop_propagation();
            return;
        }

        if key == "enter" && self.confirm_clear_open {
            self.confirm_clear_unpinned_history(window, cx);
            cx.stop_propagation();
            return;
        }

        if key == "enter" && self.handle_popover_group_confirm_key(window, cx) {
            cx.stop_propagation();
            return;
        }

        if key == "enter" && secondary && self.content_editing_id.is_some() {
            self.save_content_edit(false, mods.shift, window, cx);
            cx.stop_propagation();
            return;
        }

        let search_focused = self
            .search_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        let search_empty = self.search_input.read(cx).value().is_empty();
        let in_subform = self.is_subform_focused(window, cx);

        if key == "z" && secondary && !mods.shift && !mods.alt {
            let has_undo = self.undo_stack.has_valid_at(Instant::now());
            if should_handle_undo_shortcut(in_subform, search_focused, search_empty, has_undo) {
                self.undo_last_delete(cx);
                cx.stop_propagation();
                return;
            }
        }

        if self.is_color_picker_open() {
            match key {
                "enter" => {
                    self.commit_active_color_picker(window, cx);
                    cx.stop_propagation();
                }
                "up" => {
                    self.nudge_color_picker(0, -1, cx);
                    cx.stop_propagation();
                }
                "down" => {
                    self.nudge_color_picker(0, 1, cx);
                    cx.stop_propagation();
                }
                "left" => {
                    self.nudge_color_picker(-1, 0, cx);
                    cx.stop_propagation();
                }
                "right" => {
                    self.nudge_color_picker(1, 0, cx);
                    cx.stop_propagation();
                }
                _ => {}
            }
            return;
        }

        if in_subform {
            return;
        }

        let primary_is_cmd = self
            .runtime
            .platform
            .capabilities()
            .primary_modifier_is_command;
        let unhandled_super_or_raw_ctrl = (!primary_is_cmd && mods.platform)
            || (primary_is_cmd && mods.control && !key.eq_ignore_ascii_case("tab"));
        if unhandled_super_or_raw_ctrl {
            return;
        }

        if let Some(action) = resolve_panel_shortcut(key, secondary, mods.shift, mods.alt)
            && self.dispatch_shortcut_action(action, search_focused, search_empty, window, cx)
        {
            cx.stop_propagation();
            return;
        }

        // Direct type-to-search while list/panel root holds focus (consistent across Windows,
        // macOS, and Linux, while guarding CJK IME composition and modifier shortcuts).
        if !search_focused
            && let Some(ch) = extract_type_to_search_char(
                key,
                ev.keystroke.key_char.as_deref(),
                mods.control,
                mods.alt,
                mods.platform,
                self.has_active_ime_composition(cx),
            )
        {
            self.promote_and_type_into_search(ch, window, cx);
            cx.stop_propagation();
        }
    }

    /// Appends `ch` to the search box, moves the caret to the end of the inserted character,
    /// focuses the search input (requesting [`cbx_shell_fsm::PanelFocusMode::ActiveInput`]
    /// promotion), and flushes the initial filter query immediately.
    pub(crate) fn promote_and_type_into_search(
        &mut self,
        ch: char,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let token = ch.to_string();
        if matches!(
            handle_hotkey_key_down(&token),
            HotkeyKeyDecision::SwallowRepeat
        ) {
            return;
        }
        self.focus_for_trigger(SearchFocusTrigger::ExplicitShortcut, window, cx);
        self.search_input.update(cx, |state, cx| {
            state.insert(token, window, cx);
        });
        let _ = self.flush_pending_search(cx);
    }

    /// Executes a canonical [`ShortcutAction`] resolved from either a GPUI `KeyDownEvent` or the
    /// non-activating passive-overlay keyboard router, returning `true` when consumed.
    pub(crate) fn dispatch_shortcut_action(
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
            ShortcutAction::UndoDelete => {
                if self.undo_stack.has_valid_at(Instant::now()) {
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
                    .is_some_and(|it| it.summary.kind == ClipKind::Image)
                {
                    self.image_viewport.toggle_actual_size();
                    self.sync_active_image_resolution();
                    cx.notify();
                }
                true
            }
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
                if let Some(idx) = self.active_index {
                    match self.rows.get(idx).cloned() {
                        Some(RowEntry::Clip(summary)) => {
                            let id = summary.id;
                            let _ = self.runtime.execute_paste_with_mode(id, false, true);
                            self.record_copied_feedback("clip".to_owned(), cx);
                            return true;
                        }
                        Some(RowEntry::Vault(entry)) => {
                            self.copy_vault_password_by_id(entry.id, cx);
                            self.record_copied_feedback("vault_password".to_owned(), cx);
                            return true;
                        }
                        None => {}
                    }
                }
                false
            }
            ShortcutAction::CopyOnlyAndDismiss => {
                self.flush_pending_search(cx);
                if self.is_dual_batch_mode() {
                    if self.multi_selection.has_selection() {
                        self.execute_multi_merge_copy_only_and_dismiss("\n", cx);
                    }
                    return true;
                }
                if let Some(idx) = self.active_index {
                    match self.rows.get(idx).cloned() {
                        Some(RowEntry::Clip(summary)) => {
                            let id = summary.id;
                            let _ = self.runtime.execute_paste_with_mode(id, false, true);
                            self.record_copied_feedback("clip".to_owned(), cx);
                            (self.on_request)(PanelRequest::AfterPaste);
                            return true;
                        }
                        Some(RowEntry::Vault(entry)) => {
                            self.copy_vault_password_by_id(entry.id, cx);
                            self.record_copied_feedback("vault_password".to_owned(), cx);
                            (self.on_request)(PanelRequest::AfterPaste);
                            return true;
                        }
                        None => {}
                    }
                }
                false
            }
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
                    self.refresh_items_with_scroll(cx, true);
                } else if !self.search_query.is_empty() || self.pending_search_query.is_some() {
                    self.pending_search_query = None;
                    self.search_debounce_task = None;
                    self.search_query.clear();
                    self.fetch_limit = INITIAL_FETCH_LIMIT;
                    self.search_input
                        .update(cx, |state, cx| state.set_value("", window, cx));
                    self.focus_panel_host(window, cx);
                    self.refresh_items_with_scroll(cx, true);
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
                    if self.is_slim {
                        self.begin_group_edit(window, cx);
                    } else {
                        self.toggle_group_popover(window, cx);
                    }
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
            ShortcutAction::CopyOcrText => {
                if let Some(idx) = self.active_index
                    && let Some(RowEntry::Clip(summary)) = self.rows.get(idx)
                    && !summary.ocr_text.trim().is_empty()
                {
                    let payload = ClipboardPayload::Text {
                        plain: summary.ocr_text.trim().to_owned(),
                    };
                    let _ = self.runtime.write_clipboard_with_copy_cue(&payload);
                    self.record_copied_feedback("ocr".to_owned(), cx);
                }
                true
            }
            ShortcutAction::PasteVaultUsername => {
                if let Some(idx) = self.active_index
                    && let Some(RowEntry::Vault(entry)) = self.rows.get(idx)
                {
                    self.runtime
                        .execute_vault_autofill(entry.id, AutofillAction::UsernameOnly);
                    (self.on_request)(PanelRequest::AfterPaste);
                }
                true
            }
            ShortcutAction::EditContentOrVault => {
                if let Some(idx) = self.active_index {
                    match self.rows.get(idx).cloned() {
                        Some(RowEntry::Vault(row_meta)) => {
                            if self.is_slim {
                                self.toggle_compact(window, cx);
                            }
                            if let Ok(secret) = self.runtime.engine.load_vault_secret(row_meta.id) {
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
                if self.runtime.render_snapshot().vault_unlocked {
                    if self.is_slim {
                        self.toggle_compact(window, cx);
                    }
                    self.vault_ui.open_new(window, cx);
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
            ShortcutAction::ClearUnpinnedPrompt => {
                if self.active_tab != FilterTab::Accounts && !self.is_slim {
                    self.open_clear_unpinned_prompt(cx);
                } else {
                    self.delete_selected(cx);
                }
                true
            }
            ShortcutAction::FocusSearch => {
                (self.on_request)(PanelRequest::CloseExternalContextMenu);
                self.runtime
                    .platform
                    .window_frame
                    .set_main_window_no_activate_click(false);
                self.focus_for_trigger(SearchFocusTrigger::ExplicitShortcut, window, cx);
                true
            }
            ShortcutAction::QuickPasteIndex(slot) => {
                self.activate_slot(usize::from(slot), cx);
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
        }
    }
}

#[cfg(test)]
impl HistoryPanel {
    pub(crate) fn test_is_content_editing(&self) -> bool {
        self.content_editing_id.is_some()
    }

    pub(crate) fn test_copied_feedback_key(&self) -> Option<&str> {
        self.copied_feedback.as_ref().map(|(key, _)| key.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_debounce_is_immediate_for_clear_and_60ms_for_non_empty() {
        assert_eq!(search_debounce_delay_ms(""), 0);
        assert_eq!(search_debounce_delay_ms("r"), 60);
        assert_eq!(search_debounce_delay_ms("rust"), 60);
    }

    #[test]
    fn undo_shortcut_respects_subform_and_active_search_input() {
        assert!(!should_handle_undo_shortcut(true, false, true, true));
        assert!(!should_handle_undo_shortcut(false, true, false, true));
        assert!(!should_handle_undo_shortcut(false, false, true, false));
        assert!(should_handle_undo_shortcut(false, false, false, true));
        assert!(should_handle_undo_shortcut(false, true, true, true));
    }

    #[test]
    fn counterexample_ctrl_t_routes_to_pin_to_screen_instead_of_hiding_item_into_favorites() {
        assert_eq!(
            resolve_panel_shortcut("t", true, false, false),
            Some(ShortcutAction::PinToScreen),
        );
        assert_eq!(
            resolve_panel_shortcut("p", true, false, false),
            Some(ShortcutAction::ToggleTopPin),
        );
        assert_eq!(
            resolve_panel_shortcut("s", true, false, false),
            Some(ShortcutAction::ToggleFavorite),
        );
        assert_eq!(
            resolve_panel_shortcut("c", true, false, false),
            Some(ShortcutAction::CopyOnly),
        );
    }

    #[test]
    fn property_search_yield_guard_preserves_typing_when_search_non_empty() {
        for action in [
            ShortcutAction::CopyOnly,
            ShortcutAction::ToggleBatchSelectAll,
            ShortcutAction::UndoDelete,
            ShortcutAction::ToggleSpacePreview,
            ShortcutAction::DeleteItem,
            ShortcutAction::BackspaceDelete,
            ShortcutAction::SelectFirst,
            ShortcutAction::SelectLast,
        ] {
            assert!(action.yields_to_non_empty_focused_search());
        }
        for action in [
            ShortcutAction::PinToScreen,
            ShortcutAction::ToggleTopPin,
            ShortcutAction::ToggleFavorite,
            ShortcutAction::PasteOrAutofill,
            ShortcutAction::ToggleCompactMode,
            ShortcutAction::QuickPasteIndex(1),
        ] {
            assert!(!action.yields_to_non_empty_focused_search());
        }
    }

    #[test]
    fn counterexample_cjk_ime_and_modifier_chords_never_trigger_type_to_search() {
        assert_eq!(
            extract_type_to_search_char("a", Some("a"), false, false, false, true),
            None
        );
        assert_eq!(
            extract_type_to_search_char("c", Some("c"), true, false, false, false),
            None
        );
        assert_eq!(
            extract_type_to_search_char("v", Some("v"), false, true, false, false),
            None
        );
        assert_eq!(
            extract_type_to_search_char("f", Some("f"), false, false, true, false),
            None
        );
        // Space stays reserved for ToggleSpacePreview; named navigation keys never type text.
        assert_eq!(
            extract_type_to_search_char("space", Some(" "), false, false, false, false),
            None
        );
        assert_eq!(
            extract_type_to_search_char("enter", None, false, false, false, false),
            None
        );
        assert_eq!(
            extract_type_to_search_char("escape", None, false, false, false, false),
            None
        );
        assert_eq!(
            extract_type_to_search_char("a", Some("A"), false, false, false, false),
            Some('A')
        );
        assert_eq!(
            extract_type_to_search_char("3", Some("#"), false, false, false, false),
            Some('#')
        );
    }

    #[test]
    fn property_extract_type_to_search_char_respects_modifiers_ime_and_printable_chars() {
        for ch in ['a', 'Z', '0', '9', '#', ':', '-', '/', '.', '中'] {
            let s = ch.to_string();
            assert_eq!(
                extract_type_to_search_char(&s, Some(&s), false, false, false, false),
                Some(ch)
            );
            for (ctrl, alt, plat, ime) in [
                (true, false, false, false),
                (false, true, false, false),
                (false, false, true, false),
                (false, false, false, true),
            ] {
                assert_eq!(
                    extract_type_to_search_char(&s, Some(&s), ctrl, alt, plat, ime),
                    None
                );
            }
        }
    }
}
