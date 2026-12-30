//! Retain the displayed row until initial confirmation or a matching passive refresh completes.
use crate::{HistoryPanel, RowEntry};
use cbx_domain::FilterTab;
use gpui_kit::Context;

impl HistoryPanel {
    /// Bind the selected or numbered shortcut to the exact row and query already being confirmed.
    /// Never execute against a provisional projection or transfer the key to a newer query.
    pub(crate) fn defer_displayed_activation(
        &mut self,
        binding: crate::DeferredActivationTarget,
    ) -> bool {
        let q = &self.query_coordinator;
        let Some(dispatch) = q.confirmation_dispatch() else {
            return false;
        };
        let filter = self.current_view_filter();
        if !matches!(self.active_overlay(), crate::ActiveOverlay::None)
            || !self.first_screen_confirmed
            || self.pending_search_query.is_some()
            || self.list_query_error.is_some()
            || self.is_dual_batch_mode()
            || filter.active_tab != FilterTab::All
            || filter.active_group_id.is_some()
            || !filter.search_query.is_empty()
            || dispatch.request.filter != filter
            || self.pressed_clip_intent.is_some()
        {
            return false;
        }
        let Some(RowEntry::Clip(row)) = binding
            .index(self.active_index)
            .and_then(|i| self.rows.get(i))
        else {
            return false;
        };
        let Some(target) = self.ports.capture().current_foreground_target() else {
            return false;
        };
        let (dataset_epoch, vault_epoch, privacy_epoch) = q.applied_epochs();
        let intent = crate::CapturedClipIntent {
            transform: None,
            view_id: q.view_id(),
            query_gen: dispatch.request.query_gen,
            version: cbx_domain::ClipVersionFingerprint::from_summary(row),
            precondition: cbx_domain::ActivationPrecondition {
                dataset_epoch,
                vault_epoch,
                privacy_epoch,
                expected_foreground: Some(target),
            },
        };
        self.pending_activation = Some(crate::PendingActivation {
            intent,
            target: binding,
            started: std::time::Instant::now(),
        });
        true
    }

    pub(super) fn confirm_displayed_activation(
        &mut self,
        pending: crate::PendingActivation,
        cx: &mut Context<'_, Self>,
    ) {
        let crate::PendingActivation {
            intent,
            target,
            started,
        } = pending;
        if started.elapsed() < std::time::Duration::from_millis(500)
            && matches!(self.active_overlay(), crate::ActiveOverlay::None)
            && self.pressed_clip_intent.is_none()
            && !self.has_active_ime_composition(cx)
            && !self.is_dual_batch_mode()
            && let Some(RowEntry::Clip(row)) = target
                .index(self.active_index)
                .and_then(|i| self.rows.get(i))
            && self.capture_clip_intent_for_id(row.id).as_ref() == Some(&intent)
        {
            let copy_only = matches!(target, crate::DeferredActivationTarget::CopyAndDismiss);
            let outcome = self.activate_captured_clip_intent(
                intent,
                false,
                copy_only.then_some(false),
                copy_only,
                cx,
            );
            if copy_only && outcome.is_executed() {
                (self.on_request)(crate::PanelRequest::AfterPaste);
            }
        }
    }
}
