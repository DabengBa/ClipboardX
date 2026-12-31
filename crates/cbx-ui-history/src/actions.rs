//! Keyboard shortcut dispatch, search debounce policy, row activation, and context menu execution.

use std::time::{Duration, Instant};

use cbx_domain::AutofillAction;
use cbx_domain::shortcuts::EditorShortcut;
use cbx_domain::{
    ClipItemId, ClipKind, FilterTab, HotkeyKeyDecision, ShortcutAction, resolve_panel_shortcut,
};
use cbx_shell_fsm::SearchFocusTrigger;
use cbx_ui_primitives::handle_hotkey_key_down;
use gpui_kit::component::input::InputEditsEvent;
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

/// Delay for edits that do not qualify for the first-key fast path. Clearing is immediate.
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
    /// Drives the existing search editor and its real query scheduler with fixture input.
    #[cfg(feature = "perf-probe")]
    pub fn perf_probe_search(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.search_input
            .update(cx, |input, cx| input.set_value(text.to_owned(), window, cx));
        self.flush_pending_search(cx);
    }

    /// Returns a count only after the given query settled on the live view and matched its rows.
    #[cfg(feature = "perf-probe")]
    pub fn perf_probe_search_result(&self, text: &str) -> Option<usize> {
        if self.search_query != text || !self.is_query_settled_for_activation() {
            return None;
        }
        Some(
            self.rows
                .iter()
                .filter(|row| matches!(row, RowEntry::Clip(row) if row.preview_text.contains(text)))
                .count(),
        )
    }

    fn can_dispatch_first_focused_search(&self) -> bool {
        self.search_query.is_empty()
            && self.search_debounce_task.is_none()
            && self.first_screen_confirmed
            && self.is_query_settled_for_activation()
            && self.query_coordinator.applied_epochs() == self.ports.query().live_epochs()
    }

    pub(super) fn handle_search_input_edit(
        &mut self,
        event: &InputEditsEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.pending_activation = None;
        let input = self.search_input.read(cx);
        let text = input.value().to_string();
        // A key packet can precede the committed edit (for example, WM_CHAR on Windows).
        // The edit snapshot must be an insertion into an empty, still-focused editor.
        if let Some(key) = self.focused_search_first_key.take()
            && let [(edit, committed)] = event.edits()
            && edit.start_byte == 0
            && edit.old_end_byte == 0
            && edit.new_end_byte == 1
            && committed == input.text()
            && text.as_bytes() == [key]
            && self.is_search_focused(window, cx)
            && !self.has_active_ime_composition(cx)
            && self.can_dispatch_first_focused_search()
        {
            self.pending_search_query = Some(text);
            self.flush_pending_search(cx);
            return;
        }

        self.schedule_search_query(text, cx);
    }

    /// Clears immediately and coalesces other edits before requesting a query.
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
                self.apply_search_clear_projection(cx);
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
    pub fn flush_pending_search(&mut self, cx: &mut Context<'_, Self>) -> bool {
        self.focused_search_first_key = None;
        self.search_debounce_task = None;
        let next = self
            .pending_search_query
            .take()
            .unwrap_or_else(|| self.search_input.read(cx).value().to_string());
        if next == self.search_query {
            return false;
        }
        self.search_query = next;
        self.fetch_limit = INITIAL_FETCH_LIMIT;
        self.active_index = None;
        self.pointer_hovered_index = None;
        self.multi_selection.clear();
        if self.search_query.is_empty() {
            self.apply_search_clear_projection(cx);
        } else {
            self.refresh_items_with_scroll(cx, true);
        }
        true
    }

    /// Captures an immutable activation intent for `clip_id` from the current settled view,
    /// binding its persisted version fingerprint, view/query generation, authorization epochs,
    /// and remembered foreground target.
    pub(crate) fn capture_clip_intent_for_id(
        &self,
        clip_id: ClipItemId,
    ) -> Option<crate::CapturedClipIntent> {
        if !self.is_query_settled_for_activation() {
            return None;
        }
        let summary = self.rows.iter().find_map(|row| match row {
            RowEntry::Clip(s) if s.id == clip_id => Some(s),
            _ => None,
        })?;
        let (applied_ds, applied_vault, applied_priv) = self.query_coordinator.applied_epochs();
        if !self
            .ports
            .query()
            .authorize_clip_access(clip_id, applied_ds, applied_priv)
        {
            return None;
        }
        Some(self.bind_clip_intent(
            cbx_domain::ClipVersionFingerprint::from_summary(summary),
            (applied_ds, applied_vault, applied_priv),
        ))
    }

    /// Binds the rendered version without reloading its content or resolving a new row.
    pub(super) fn bind_clip_intent(
        &self,
        version: cbx_domain::ClipVersionFingerprint,
        (applied_ds, applied_vault, applied_priv): (
            cbx_domain::DatasetEpoch,
            cbx_domain::VaultEpoch,
            cbx_domain::PrivacyEpoch,
        ),
    ) -> crate::CapturedClipIntent {
        crate::CapturedClipIntent {
            transform: None,
            version,
            view_id: self.query_coordinator.view_id(),
            query_gen: self.query_coordinator.applied_generation(),
            precondition: cbx_domain::ActivationPrecondition {
                dataset_epoch: applied_ds,
                vault_epoch: applied_vault,
                privacy_epoch: applied_priv,
                expected_foreground: self.ports.capture().current_foreground_target(),
            },
        }
    }

    pub(super) fn validate_clip_intent(
        &self,
        intent: &crate::CapturedClipIntent,
        require_foreground: bool,
    ) -> Result<(usize, &cbx_domain::ClipSummary), cbx_domain::ActivationCancelReason> {
        if !self.is_query_settled_for_activation() {
            return Err(cbx_domain::ActivationCancelReason::QueryUnsettled);
        }
        if intent.view_id != self.query_coordinator.view_id()
            || intent.query_gen != self.query_coordinator.applied_generation()
        {
            return Err(cbx_domain::ActivationCancelReason::ViewOrQueryGenerationMismatch);
        }
        let Some((cur_idx, summary)) =
            self.rows
                .iter()
                .enumerate()
                .find_map(|(idx, row)| match row {
                    RowEntry::Clip(s) if s.id == intent.version.id => Some((idx, s.as_ref())),
                    _ => None,
                })
        else {
            return Err(cbx_domain::ActivationCancelReason::ItemMissingFromCurrentView);
        };
        if !intent.version.matches_summary(summary) {
            return Err(cbx_domain::ActivationCancelReason::ItemVersionMismatch);
        }
        let history = self.ports.query();
        let (live_ds, _live_vault, live_priv) = history.live_epochs();
        if live_ds != intent.precondition.dataset_epoch
            || live_priv != intent.precondition.privacy_epoch
            || !history.authorize_clip_access(
                summary.id,
                intent.precondition.dataset_epoch,
                intent.precondition.privacy_epoch,
            )
        {
            tracing::warn!(
                clip_id = summary.id.0,
                "blocked clip activation because item or epoch was revoked"
            );
            return Err(cbx_domain::ActivationCancelReason::AuthorizationRevoked);
        }
        if require_foreground
            && intent.precondition.expected_foreground.is_some()
            && self.ports.capture().current_foreground_target()
                != intent.precondition.expected_foreground
        {
            return Err(cbx_domain::ActivationCancelReason::ForegroundTargetChanged);
        }

        Ok((cur_idx, summary))
    }

    pub(super) fn copy_checked_ocr(
        &mut self,
        intent: crate::CapturedClipIntent,
        cx: &mut Context<'_, Self>,
    ) {
        self.flush_pending_search(cx);
        let Ok((_, summary)) = self.validate_clip_intent(&intent, false) else {
            return;
        };
        let ocr_text = summary.ocr_text.trim().to_owned();
        if ocr_text.is_empty() {
            return;
        }
        let outcome = self.ports.paste().execute_checked_activation(
            cbx_domain::CheckedActivationKind::ClipOcrText {
                version: intent.version,
                ocr_text,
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
                tracing::warn!(error = %error, "copy OCR text failed");
                self.show_toast(
                    cbx_config::t!("preview.copy_failed_toast", error = error).into_owned(),
                    cx,
                );
            }
        }
    }

    /// Unified activation pipeline for mouse clicks, drag-fallback clicks, keyboard Enter,
    /// numeric shortcuts, context-menu paste/copy, and OCR text activation.
    ///
    /// Rejects stale query generations, missing rows, persisted version mismatches (including
    /// cross-dataset ID reuse), revoked authorization epochs, and foreground target changes
    /// before performing any external write, usage commit, or dismissal.
    pub(crate) fn activate_captured_clip_intent(
        &mut self,
        intent: crate::CapturedClipIntent,
        shift: bool,
        explicit_plain: Option<bool>,
        copy_only: bool,
        cx: &mut Context<'_, Self>,
    ) -> cbx_domain::ActivationOutcome {
        self.flush_pending_search(cx);
        let (cur_idx, summary) = match self.validate_clip_intent(&intent, !copy_only) {
            Ok(row) => row,
            Err(reason) => return cbx_domain::ActivationOutcome::CancelledBeforeWrite { reason },
        };
        let clip_id = summary.id;

        let kind = if shift
            && explicit_plain.is_none()
            && summary.kind == ClipKind::Image
            && !summary.ocr_text.trim().is_empty()
        {
            cbx_domain::CheckedActivationKind::ClipOcrText {
                version: intent.version,
                ocr_text: summary.ocr_text.trim().to_owned(),
                copy_only,
            }
        } else {
            cbx_domain::CheckedActivationKind::Clip {
                version: intent.version,
                shift_held: shift,
                transform: intent.transform,
                explicit_plain,
                copy_only,
            }
        };

        self.select_index(cur_idx, cx);
        let outcome = self
            .ports
            .paste()
            .execute_checked_activation(kind, intent.precondition);
        match &outcome {
            cbx_domain::ActivationOutcome::Executed { .. } => {
                if copy_only {
                    self.record_copied_feedback(
                        if intent.transform.is_some() {
                            "clean"
                        } else {
                            "clip"
                        }
                        .to_owned(),
                        cx,
                    );
                } else {
                    (self.on_request)(PanelRequest::AfterPaste);
                }
            }
            cbx_domain::ActivationOutcome::CancelledBeforeWrite { reason } => {
                tracing::debug!(
                    clip_id = clip_id.0,
                    ?reason,
                    "clip activation cancelled before external write"
                );
            }
            cbx_domain::ActivationOutcome::FailedBeforeWrite { error } => {
                tracing::warn!(
                    clip_id = clip_id.0,
                    error = %error,
                    "checked clip activation failed before commit"
                );
                self.show_toast(
                    cbx_config::t!("preview.copy_failed_toast", error = error).into_owned(),
                    cx,
                );
            }
        }
        outcome
    }

    /// Flushes any pending debounced search before activating the currently highlighted entry,
    /// refusing to paste stale rows while a new query is unsettled and routing through the
    /// unified checked activation pipeline.
    pub(super) fn activate_selected(&mut self, shift: bool, cx: &mut Context<'_, Self>) {
        self.flush_pending_search(cx);
        if !self.is_query_settled_for_activation() {
            return;
        }
        let Some(idx) = self.active_index else {
            return;
        };
        let Some(row) = self.rows.get(idx).cloned() else {
            return;
        };
        self.activate_row_entry(row, shift, cx);
    }

    pub(super) fn activate_row_entry(
        &mut self,
        row: RowEntry,
        shift: bool,
        cx: &mut Context<'_, Self>,
    ) {
        match row {
            RowEntry::Clip(summary) => {
                let Some(intent) = self.capture_clip_intent_for_id(summary.id) else {
                    return;
                };
                if !intent.version.matches_summary(&summary) {
                    return;
                }
                let _ = self.activate_captured_clip_intent(intent, shift, None, false, cx);
            }
            RowEntry::Vault(entry) => {
                let action = if shift {
                    AutofillAction::PasswordOnly
                } else {
                    AutofillAction::FullSequence
                };
                let _ = self.activate_vault_entry_checked(&entry, action, cx);
            }
        }
    }

    /// Executes a precondition-checked vault autofill intent tied to the entry's version, active
    /// vault session epoch, and remembered foreground target.
    pub(crate) fn activate_vault_entry_checked(
        &mut self,
        entry: &cbx_domain::VaultRowMeta,
        action: AutofillAction,
        cx: &mut Context<'_, Self>,
    ) -> cbx_domain::ActivationOutcome {
        if !self.is_query_settled_for_activation() {
            return cbx_domain::ActivationOutcome::CancelledBeforeWrite {
                reason: cbx_domain::ActivationCancelReason::QueryUnsettled,
            };
        }
        let (applied_ds, applied_vault, applied_priv) = self.query_coordinator.applied_epochs();
        let history = self.ports.query();
        let (live_ds, live_vault, _live_priv) = history.live_epochs();
        if live_ds != applied_ds
            || live_vault != applied_vault
            || !history.authorize_vault_access(entry.id, applied_ds, applied_vault)
        {
            tracing::warn!(
                vault_id = entry.id.0,
                "blocked vault autofill because vault session or entry was revoked"
            );
            return cbx_domain::ActivationOutcome::CancelledBeforeWrite {
                reason: cbx_domain::ActivationCancelReason::AuthorizationRevoked,
            };
        }
        let still_present = self.rows.iter().any(|row| {
            matches!(
                row,
                RowEntry::Vault(v) if v.id == entry.id && v.updated_at_ms == entry.updated_at_ms
            )
        });
        if !still_present {
            return cbx_domain::ActivationOutcome::CancelledBeforeWrite {
                reason: cbx_domain::ActivationCancelReason::ItemMissingFromCurrentView,
            };
        }
        let precondition = cbx_domain::ActivationPrecondition {
            dataset_epoch: applied_ds,
            vault_epoch: applied_vault,
            privacy_epoch: applied_priv,
            expected_foreground: self.ports.capture().current_foreground_target(),
        };
        let outcome = self.ports.paste().execute_checked_activation(
            cbx_domain::CheckedActivationKind::VaultAutofill {
                id: entry.id,
                updated_at_ms: entry.updated_at_ms,
                action,
            },
            precondition,
        );
        match &outcome {
            cbx_domain::ActivationOutcome::Executed { .. } => {
                (self.on_request)(PanelRequest::AfterPaste);
            }
            cbx_domain::ActivationOutcome::CancelledBeforeWrite { reason } => {
                tracing::debug!(
                    vault_id = entry.id.0,
                    ?reason,
                    "vault autofill cancelled before external side effect"
                );
            }
            cbx_domain::ActivationOutcome::FailedBeforeWrite { error } => {
                self.show_toast(
                    cbx_config::t!("preview.copy_failed_toast", error = error).into_owned(),
                    cx,
                );
            }
        }
        outcome
    }

    pub(super) fn activate_slot(&mut self, one_based_slot: usize, cx: &mut Context<'_, Self>) {
        let Some(idx) = one_based_slot.checked_sub(1) else {
            return;
        };
        self.flush_pending_search(cx);
        if !self.is_query_settled_for_activation() {
            if !self.has_active_ime_composition(cx) {
                self.defer_displayed_activation(crate::DeferredActivationTarget::Slot(idx));
            }
            return;
        }
        let Some(row) = self.rows.get(idx).cloned() else {
            return;
        };
        self.activate_row_entry(row, false, cx);
    }

    pub(super) fn execute_context_menu_action(
        &mut self,
        action: ContextMenuAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match action {
            ContextMenuAction::ClipPaste { intent, plain } => {
                let _ = self.activate_captured_clip_intent(
                    intent,
                    false,
                    plain.then_some(true),
                    false,
                    cx,
                );
            }
            ContextMenuAction::ClipCopyOnly(intent) => {
                let _ = self.activate_captured_clip_intent(intent, false, Some(false), true, cx);
            }
            ContextMenuAction::ClipCopyFilePaths(intent) => {
                self.copy_file_paths_for_clip(intent, cx);
            }
            ContextMenuAction::OpenTextCleanSubmenu => {
                if !self.is_slim {
                    self.open_text_clean_session();
                    cx.notify();
                }
            }
            ContextMenuAction::ClipCleanTransform {
                mut intent,
                kind,
                copy_only,
            } => {
                intent.transform = Some(kind);
                let outcome =
                    self.activate_captured_clip_intent(intent, false, Some(true), copy_only, cx);
                if copy_only && matches!(outcome, cbx_domain::ActivationOutcome::Executed { .. }) {
                    self.show_toast(cbx_config::t!("preview.copied").to_string(), cx);
                }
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
            ContextMenuAction::ClipCopyOcr(intent) => self.copy_checked_ocr(intent, cx),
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
                if let Some(entry) = self.rows.iter().find_map(|row| match row {
                    RowEntry::Vault(entry) if entry.id == id => Some(entry.clone()),
                    _ => None,
                }) {
                    let _ = self.activate_vault_entry_checked(&entry, action, cx);
                }
            }
            ContextMenuAction::VaultEdit(row_meta) => {
                if self.is_slim {
                    self.toggle_compact(window, cx);
                }
                match self
                    .ports
                    .vault_data()
                    .load_vault_secret(row_meta.id, self.vault_view_epoch)
                {
                    Ok(secret) => {
                        self.ensure_vault_inputs(window, cx);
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
                self.request_vault_delete(id, cx);
            }
        }
    }

    pub fn is_subform_focused(&self, window: &Window, cx: &App) -> bool {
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
        self.vault_ui.inputs().is_some_and(|inputs| {
            inputs
                .passphrase_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        })
    }

    /// Reports IME composition edges in the panel's text inputs to the shell's input session.
    pub(super) fn sync_ime_composition(&mut self, cx: &App) {
        let composing = self.has_active_ime_composition(cx);
        if composing {
            // Even a cancelled composition supersedes a deferred paste.
            self.pending_activation = None;
            self.focused_search_first_key = None;
        }
        if composing != self.ime_composing {
            self.ime_composing = composing;
            (self.on_request)(PanelRequest::ImeComposition(composing));
        }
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
    pub fn handle_escape_cascade(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        self.sync_focus_stack();
        match self.active_overlay() {
            super::ActiveOverlay::LanDrop => {
                self.close_lan_drop_modal(window, cx);
                self.sync_focus_stack();
                return true;
            }
            super::ActiveOverlay::ColorPicker => {
                self.close_color_picker(window, cx);
                self.sync_focus_stack();
                return true;
            }
            super::ActiveOverlay::BatchGroup => {
                self.close_batch_group_modal(window, cx);
                self.sync_focus_stack();
                return true;
            }
            super::ActiveOverlay::ConfirmClear => {
                self.confirm_clear_open = false;
                self.scoped_clear_ids = None;
                self.focus_for_trigger(SearchFocusTrigger::SubmodalDismissed, window, cx);
                self.sync_focus_stack();
                cx.notify();
                return true;
            }
            super::ActiveOverlay::ToolboxPopover => {
                if self.close_toolbox_popover() {
                    self.sync_focus_stack();
                    cx.notify();
                }
                return true;
            }
            super::ActiveOverlay::TextCleanPopover => {
                self.text_clean_session = None;
                self.text_clean_hovered_kind = None;
                self.sync_focus_stack();
                cx.notify();
                return true;
            }
            super::ActiveOverlay::GroupPopover => {
                if self.is_group_popover_interactive_submode() {
                    self.cancel_popover_group_mode(window, cx);
                } else {
                    self.close_group_popover();
                    cx.notify();
                }
                self.sync_focus_stack();
                return true;
            }
            super::ActiveOverlay::ExternalContextMenu => {
                self.external_context_anchor_row = None;
                (self.on_request)(PanelRequest::CloseExternalContextMenu);
                self.sync_focus_stack();
                cx.notify();
                return true;
            }
            super::ActiveOverlay::VaultEditor => {
                self.vault_ui.clear_sensitive_editor(window, cx);
                self.focus_for_trigger(SearchFocusTrigger::SubmodalDismissed, window, cx);
                self.sync_focus_stack();
                cx.notify();
                return true;
            }
            super::ActiveOverlay::ContentEditor => {
                self.close_content_editor(window, cx);
                self.sync_focus_stack();
                return true;
            }
            super::ActiveOverlay::OrganizeEditor => {
                self.close_note_and_group_editor(window, cx);
                self.sync_focus_stack();
                return true;
            }
            super::ActiveOverlay::None => {}
        }
        if let Some(inputs) = self.vault_ui.inputs()
            && inputs
                .passphrase_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        {
            if !inputs.passphrase_input.read(cx).value().is_empty() {
                self.vault_ui.clear_passphrase(window, cx);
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
        self.focused_search_first_key = None;
        if self.has_active_ime_composition(cx) {
            self.pending_activation = None;
            return;
        }

        let key = ev.keystroke.key.as_str();
        let mods = ev.keystroke.modifiers;
        let secondary = mods.secondary(cx);
        let action = resolve_panel_shortcut(key, secondary, mods.shift, mods.alt);

        // A repeat can outlive preedit, a pending query or even the confirmation dialog.
        // Only a fresh press may confirm another action.
        if ev.is_held
            && (key.eq_ignore_ascii_case("enter")
                || key.eq_ignore_ascii_case("return")
                || self.pending_activation.as_ref().is_some_and(|pending| {
                    matches!(pending.target, crate::DeferredActivationTarget::Slot(index)
                        if key.parse::<usize>().ok() == index.checked_add(1))
                }))
        {
            cx.stop_propagation();
            return;
        }
        self.pending_activation = None;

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

        if self.content_editing_id.is_some()
            && let Some(shortcut) = EditorShortcut::resolve(key, secondary, mods.shift)
        {
            self.save_content_edit(false, shortcut == EditorShortcut::SaveAndPaste, window, cx);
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
            let live_epochs = self.ports.query().live_epochs();
            let has_undo = self.undo_stack.has_valid_at(Instant::now(), live_epochs);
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
            .ports
            .shell()
            .capabilities()
            .primary_modifier_is_command;
        let unhandled_super_or_raw_ctrl = (!primary_is_cmd && mods.platform)
            || (primary_is_cmd && mods.control && !key.eq_ignore_ascii_case("tab"));
        if unhandled_super_or_raw_ctrl {
            return;
        }

        // Preserve native editor shortcuts, but never repeat a clipboard write or forced removal.
        if ev.is_held
            && let Some(
                command @ (ShortcutAction::QuickPasteIndex(_)
                | ShortcutAction::CopyOnly
                | ShortcutAction::CopyOcrText
                | ShortcutAction::PasteVaultUsername
                | ShortcutAction::ForceDeleteItem
                | ShortcutAction::ClearUnprotectedPrompt),
            ) = action
        {
            if !(search_focused && !search_empty && command.yields_to_non_empty_focused_search()) {
                cx.stop_propagation();
            }
            return;
        }
        if key == "enter" || key == "return" {
            let binding = match action {
                Some(ShortcutAction::PasteOrAutofill) => {
                    Some(crate::DeferredActivationTarget::Selection)
                }
                Some(ShortcutAction::CopyOnlyAndDismiss) => {
                    Some(crate::DeferredActivationTarget::CopyAndDismiss)
                }
                _ => None,
            };
            if binding.is_some_and(|target| self.defer_displayed_activation(target)) {
                cx.stop_propagation();
                return;
            }
        }
        if let Some(action) = action
            && self.dispatch_shortcut_action(action, search_focused, search_empty, window, cx)
        {
            cx.stop_propagation();
            return;
        }

        if search_focused
            && search_empty
            && !ev.is_held
            && !mods.control
            && !mods.alt
            && !mods.platform
            && let Some([key]) = ev.keystroke.key_char.as_deref().map(str::as_bytes)
            && key.is_ascii_alphanumeric()
            && self.can_dispatch_first_focused_search()
        {
            self.focused_search_first_key = Some(*key);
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

    /// Types `ch` from the panel's own key handling: a residual summon-hotkey auto-repeat is
    /// swallowed, anything else goes through [`Self::type_search_char`].
    pub fn promote_and_type_into_search(
        &mut self,
        ch: char,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if matches!(
            handle_hotkey_key_down(&ch.to_string()),
            HotkeyKeyDecision::SwallowRepeat
        ) {
            return;
        }
        self.type_search_char(ch, window, cx);
    }

    /// Focuses the search box and types `ch`. When the focused window received `ch` outside a
    /// text field, the platform may take the key over so the search box's input method
    /// composes it; otherwise the character is inserted literally and the filter runs at once.
    pub fn type_search_char(&mut self, ch: char, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.focus_for_trigger(SearchFocusTrigger::TypedCharacter, window, cx);
        if window.is_window_active() && self.ports.desktop().hand_off_typed_char(ch) {
            return;
        }
        self.search_input.update(cx, |state, cx| {
            state.insert(ch.to_string(), window, cx);
        });
        let _ = self.flush_pending_search(cx);
    }

    /// Types `ch`, routed by the passive hook, into the search box literally; the panel keeps
    /// its OS focus state.
    pub fn type_search_char_in_place(
        &mut self,
        ch: char,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.focus_search_in_place(window, cx);
        self.search_input.update(cx, |state, cx| {
            state.insert(ch.to_string(), window, cx);
        });
        let _ = self.flush_pending_search(cx);
    }

    /// Deletes the trailing character from the search box while keeping the panel passive,
    /// returning `true` when a character was removed.
    pub fn backspace_search_char_in_place(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let mut current = self.search_input.read(cx).value().to_string();
        if current.pop().is_none() {
            return false;
        }
        self.focus_search_in_place(window, cx);
        self.search_input.update(cx, |state, cx| {
            state.set_value(current, window, cx);
        });
        let _ = self.flush_pending_search(cx);
        true
    }

    /// Focuses the search box ahead of a text-input hand-off; the input session activates the
    /// window itself.
    pub fn focus_search_for_typing(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        // The hook already accepted this key. The session owns OS activation.
        self.pending_activation = None;
        super::focus_text_input_in_place(&self.search_input, window, cx);
    }
}

#[cfg(any(test, feature = "test-support"))]
impl HistoryPanel {
    pub fn test_is_content_editing(&self) -> bool {
        self.content_editing_id.is_some()
    }

    pub fn test_copied_feedback_key(&self) -> Option<&str> {
        self.copied_feedback.as_ref().map(|(key, _)| key.as_str())
    }
}

#[cfg(test)]
#[path = "actions_tests.rs"]
mod tests;
