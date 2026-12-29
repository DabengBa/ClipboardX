//! Single-flight asynchronous query coordinator for [`HistoryPanel`].
//!
//! Enforces at most one in-flight query and one coalesced latest pending request per view
//! instance, validates full filter coordinates and revocation epochs before applying results,
//! and surfaces enqueue rejections separately from storage/compute failures without any
//! `sync_barrier()` or `Result::or` error coalescing.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cbx_domain::{
    ClipItemId, DatasetEpoch, FilterTab, HistoryProjection, HistoryQueryOutcome as QueryOutcome,
    PrivacyEpoch, ProjectionRevision, QueryGeneration, QueryRejectReason, QueryRequest, VaultEpoch,
    ViewFilterState, ViewInstanceId,
};
use gpui_kit::{Context, px};

use crate::preview_cache::{filter_vault_rows_for_accounts_tab, resolve_anchored_active_index};
use crate::{HistoryPanel, PanelRequest, RowEntry};

static NEXT_VIEW_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

/// Allocates a process-unique [`ViewInstanceId`] for a history panel instance.
pub(crate) fn allocate_view_instance_id() -> ViewInstanceId {
    ViewInstanceId(NEXT_VIEW_INSTANCE_ID.fetch_add(1, Ordering::Relaxed))
}

fn expected_vault_epoch(filter: &ViewFilterState, epoch: VaultEpoch) -> Option<VaultEpoch> {
    (filter.active_tab == FilterTab::Accounts
        || (filter.search_query.contains("type:")
            && cbx_content::parse_query(&filter.search_query).type_filter
                == Some(FilterTab::Accounts)))
    .then_some(epoch)
}

/// Dispatch envelope paired with UI scroll/anchor preferences for one logical query generation.
#[derive(Debug, Clone)]
pub(crate) struct PendingQueryDispatch {
    pub(crate) request: QueryRequest,
    pub(crate) reset_scroll: bool,
    pub(crate) anchor: Option<ClipItemId>,
    pub(crate) center_on_anchor: bool,
}

/// Deterministic decision produced when a query outcome arrives at the view.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum QueryApplyDecision {
    /// Snapshot matches the latest generation, full filter, all epochs, and monotonic revision.
    AcceptSnapshot(Arc<HistoryProjection>),
    /// Only `VaultEpoch` advanced: non-vault rows remain valid after stripping vault data, and
    /// `refresh_vault` indicates whether a fresh authorized query should be dispatched.
    AcceptSanitizedNonVault {
        snap: Arc<HistoryProjection>,
        refresh_vault: bool,
    },
    /// Vault tab response carried a revoked `VaultEpoch`; clear vault UI and trigger a fresh
    /// authorized query without re-stamping old rows to the new epoch.
    ClearVaultRevokedAndRefresh,
    /// Request was rejected before entering the engine queue.
    ShowRejected { reason: QueryRejectReason },
    /// Engine attempted to evaluate the query and reported a compute or storage error.
    ShowComputeFailed { message: String },
    /// Dataset or privacy epoch advanced; clear rows and caches and require a fresh confirmed query.
    ClearRevoked,
    /// Stale or superseded response; discard without mutating visible UI state.
    IgnoreStale,
}

/// Pure per-view state machine enforcing single-flight execution (`<= 1` in-flight, `<= 1` latest
/// pending) plus strict generation, filter, epoch, and projection-revision monotonicity checks.
#[derive(Debug)]
pub(crate) struct SingleFlightQueryCoordinator {
    view_id: ViewInstanceId,
    latest_gen: u64,
    latest_submitted: Arc<AtomicU64>,
    in_flight: Option<PendingQueryDispatch>,
    latest_pending: Option<PendingQueryDispatch>,
    applied_gen: QueryGeneration,
    applied_filter: Option<ViewFilterState>,
    provisional: bool,
    applied_dataset_epoch: DatasetEpoch,
    applied_vault_epoch: VaultEpoch,
    applied_privacy_epoch: PrivacyEpoch,
    applied_projection_revision: ProjectionRevision,
}

impl SingleFlightQueryCoordinator {
    pub(crate) fn new(view_id: ViewInstanceId) -> Self {
        Self {
            view_id,
            latest_gen: 0,
            latest_submitted: Arc::new(AtomicU64::new(0)),
            in_flight: None,
            latest_pending: None,
            applied_gen: QueryGeneration(0),
            applied_filter: None,
            provisional: false,
            applied_dataset_epoch: DatasetEpoch(0),
            applied_vault_epoch: VaultEpoch(0),
            applied_privacy_epoch: PrivacyEpoch(0),
            applied_projection_revision: ProjectionRevision(0),
        }
    }

    fn advance_generation(&mut self) {
        self.latest_gen = self.latest_gen.saturating_add(1);
        self.latest_submitted
            .store(self.latest_gen, Ordering::Release);
    }

    /// Returns `true` while an asynchronous query is actively running or waiting to run.
    pub(crate) fn has_in_flight(&self) -> bool {
        self.in_flight.is_some() || self.latest_pending.is_some()
    }

    /// Returns `true` when the currently displayed rows come from a provisional first-screen
    /// fallback that has not yet been confirmed against the full normalized query context.
    pub(crate) const fn is_provisional(&self) -> bool {
        self.provisional
    }

    /// Returns the full normalized filter confirmed by the currently applied snapshot, if any.
    pub(crate) fn applied_filter(&self) -> Option<&ViewFilterState> {
        self.applied_filter.as_ref()
    }

    /// Returns the currently applied monotonic query generation.
    pub(crate) const fn applied_generation(&self) -> QueryGeneration {
        self.applied_gen
    }

    /// Returns the process-unique view instance identifier owning this coordinator.
    pub(crate) const fn view_id(&self) -> ViewInstanceId {
        self.view_id
    }

    /// Returns the `(dataset, vault, privacy)` epochs of the currently rendered snapshot.
    pub(crate) const fn applied_epochs(&self) -> (DatasetEpoch, VaultEpoch, PrivacyEpoch) {
        (
            self.applied_dataset_epoch,
            self.applied_vault_epoch,
            self.applied_privacy_epoch,
        )
    }

    /// Records epochs/revision when a wait-free already-matching snapshot is applied directly.
    pub(crate) fn note_direct_snapshot(
        &mut self,
        snap: &HistoryProjection,
        filter: ViewFilterState,
    ) {
        self.advance_generation();
        self.in_flight = None;
        self.latest_pending = None;
        self.applied_gen = QueryGeneration(self.latest_gen);
        self.applied_filter = Some(filter);
        self.provisional = false;
        self.applied_dataset_epoch = snap.dataset_epoch;
        self.applied_vault_epoch = snap.vault_epoch;
        self.applied_privacy_epoch = snap.privacy_epoch;
        self.applied_projection_revision = snap.projection_revision;
    }

    /// Records epochs when a bounded provisional first-screen projection or safe empty fallback
    /// is applied prior to full-context cold query confirmation.
    pub(crate) fn note_provisional_projection(
        &mut self,
        dataset: DatasetEpoch,
        vault: VaultEpoch,
        privacy: PrivacyEpoch,
        projection_revision: ProjectionRevision,
    ) {
        self.applied_filter = None;
        self.provisional = true;
        self.applied_dataset_epoch = dataset;
        self.applied_vault_epoch = vault;
        self.applied_privacy_epoch = privacy;
        self.applied_projection_revision = projection_revision;
    }

    /// Submits a new normalized filter query for this view.
    ///
    /// Returns `Some(dispatch)` when the caller should spawn the query immediately, or `None` when
    /// an earlier query is already in flight and this request has replaced the single pending slot.
    pub(crate) fn submit(
        &mut self,
        filter: ViewFilterState,
        live_epochs: (DatasetEpoch, VaultEpoch, PrivacyEpoch),
        reset_scroll: bool,
        anchor: Option<ClipItemId>,
        center_on_anchor: bool,
    ) -> Option<PendingQueryDispatch> {
        self.advance_generation();
        let expected_vault_epoch = expected_vault_epoch(&filter, live_epochs.1);
        let dispatch = PendingQueryDispatch {
            request: QueryRequest {
                view_id: self.view_id,
                query_gen: QueryGeneration(self.latest_gen),
                filter,
                expected_dataset_epoch: Some(live_epochs.0),
                expected_privacy_epoch: Some(live_epochs.2),
                expected_vault_epoch,
            },
            reset_scroll,
            anchor,
            center_on_anchor,
        };
        if self.in_flight.is_some() {
            self.latest_pending = Some(dispatch);
            None
        } else {
            self.in_flight = Some(dispatch.clone());
            Some(dispatch)
        }
    }

    /// Processes a completed query outcome, validating against both the dispatched filter and
    /// the view's `current_filter` at completion time, returning the UI decision and any
    /// coalesced follow-up dispatch that should launch next.
    pub(crate) fn complete(
        &mut self,
        completed_gen: QueryGeneration,
        outcome: QueryOutcome,
        current_filter: &ViewFilterState,
        live_epochs: (DatasetEpoch, VaultEpoch, PrivacyEpoch),
    ) -> (QueryApplyDecision, Option<PendingQueryDispatch>) {
        let finished_dispatch = if self
            .in_flight
            .as_ref()
            .is_some_and(|d| d.request.query_gen == completed_gen)
        {
            self.in_flight.take()
        } else {
            None
        };

        let next_dispatch = if self.in_flight.is_none() {
            self.latest_pending.take().inspect(|pending| {
                self.in_flight = Some(pending.clone());
            })
        } else {
            None
        };

        // Any response older than the latest submitted generation is strictly stale.
        if completed_gen.0 < self.latest_gen || completed_gen.0 < self.applied_gen.0 {
            return (QueryApplyDecision::IgnoreStale, next_dispatch);
        }

        let Some(dispatch) = finished_dispatch else {
            return (QueryApplyDecision::IgnoreStale, next_dispatch);
        };

        let decision = match outcome {
            QueryOutcome::Stale { .. } => QueryApplyDecision::IgnoreStale,
            QueryOutcome::RejectedNotEnqueued { reason } => {
                self.applied_gen = completed_gen;
                self.applied_filter = None;
                self.provisional = true;
                QueryApplyDecision::ShowRejected { reason }
            }
            QueryOutcome::ComputeFailed { message } => {
                self.applied_gen = completed_gen;
                self.applied_filter = None;
                self.provisional = true;
                QueryApplyDecision::ShowComputeFailed { message }
            }
            QueryOutcome::Revoked {
                dataset_epoch,
                vault_epoch,
                privacy_epoch,
            } => {
                self.applied_gen = completed_gen;
                self.applied_filter = None;
                self.provisional = true;
                self.applied_dataset_epoch = dataset_epoch;
                self.applied_vault_epoch = vault_epoch;
                self.applied_privacy_epoch = privacy_epoch;
                self.applied_projection_revision = ProjectionRevision(0);
                QueryApplyDecision::ClearRevoked
            }
            QueryOutcome::Applied(snap) => {
                if !snap.matches_full_filter(&dispatch.request.filter)
                    || !snap.matches_full_filter(current_filter)
                {
                    QueryApplyDecision::IgnoreStale
                } else if !snap.matches_dataset_and_privacy(live_epochs.0, live_epochs.2) {
                    self.applied_gen = completed_gen;
                    self.applied_filter = None;
                    self.provisional = true;
                    self.applied_dataset_epoch = live_epochs.0;
                    self.applied_vault_epoch = VaultEpoch(0);
                    self.applied_privacy_epoch = live_epochs.2;
                    self.applied_projection_revision = ProjectionRevision(0);
                    QueryApplyDecision::ClearRevoked
                } else if snap.dataset_epoch < self.applied_dataset_epoch
                    || (snap.dataset_epoch == self.applied_dataset_epoch
                        && snap.projection_revision < self.applied_projection_revision)
                {
                    QueryApplyDecision::IgnoreStale
                } else if !snap.matches_vault_epoch(live_epochs.1) {
                    // VaultEpoch advanced (locked, or locked then re-unlocked): never stamp the
                    // stale snapshot with `live_epochs.1` or allow old vault rows into the UI.
                    self.applied_gen = completed_gen;
                    self.applied_dataset_epoch = snap.dataset_epoch;
                    self.applied_vault_epoch = snap.vault_epoch;
                    self.applied_privacy_epoch = snap.privacy_epoch;
                    if dispatch.request.filter.active_tab == FilterTab::Accounts {
                        self.applied_filter = None;
                        self.provisional = true;
                        self.applied_projection_revision = ProjectionRevision(0);
                        QueryApplyDecision::ClearVaultRevokedAndRefresh
                    } else {
                        self.applied_filter = Some(dispatch.request.filter.clone());
                        self.provisional = false;
                        self.applied_projection_revision = snap.projection_revision;
                        let mut stripped = (*snap).clone();
                        stripped.vault_unlocked = false;
                        let refresh_vault = dispatch.request.filter.active_tab == FilterTab::All
                            && !dispatch.request.filter.search_query.trim().is_empty();
                        QueryApplyDecision::AcceptSanitizedNonVault {
                            snap: Arc::new(stripped),
                            refresh_vault,
                        }
                    }
                } else {
                    self.applied_gen = completed_gen;
                    self.applied_filter = Some(dispatch.request.filter.clone());
                    self.provisional = false;
                    self.applied_dataset_epoch = snap.dataset_epoch;
                    self.applied_vault_epoch = snap.vault_epoch;
                    self.applied_privacy_epoch = snap.privacy_epoch;
                    self.applied_projection_revision = snap.projection_revision;
                    QueryApplyDecision::AcceptSnapshot(snap)
                }
            }
        };

        (decision, next_dispatch)
    }
}

impl Drop for SingleFlightQueryCoordinator {
    fn drop(&mut self) {
        self.latest_submitted.store(u64::MAX, Ordering::Release);
    }
}

impl HistoryPanel {
    /// Bind a plain Enter to the exact row and query already being confirmed.
    /// Never execute against a provisional projection or transfer the key to a newer query.
    pub(super) fn defer_first_screen_enter(&mut self) -> bool {
        let q = &self.query_coordinator;
        let Some(dispatch) = &q.in_flight else {
            return false;
        };
        let filter = self.current_view_filter();
        if !q.is_provisional()
            || !matches!(self.active_overlay(), crate::ActiveOverlay::None)
            || q.latest_pending.is_some()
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
        let Some(RowEntry::Clip(row)) = self.active_index.and_then(|i| self.rows.get(i)) else {
            return false;
        };
        let Some(target) = self.ports.capture().current_foreground_target() else {
            return false;
        };
        let (dataset_epoch, vault_epoch, privacy_epoch) = q.applied_epochs();
        let intent = crate::CapturedClipIntent {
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
        self.pending_enter = Some((intent, std::time::Instant::now()));
        true
    }

    /// Builds the full normalized [`ViewFilterState`] representing this panel's current query.
    pub(crate) fn current_view_filter(&self) -> ViewFilterState {
        ViewFilterState {
            active_tab: self.active_tab,
            active_group_id: self.active_group,
            search_query: self.search_query.clone(),
            active_app: self.ports.capture().last_foreground_app_name(),
            limit: self.fetch_limit,
        }
    }

    /// Returns `true` when the displayed rows are confirmed against the exact current full
    /// normalized filter context (tab, group, search query, source app, and pagination limit)
    /// with no pending search text, in-flight query, provisional projection, or query error.
    pub(crate) fn is_query_settled_for_activation(&self) -> bool {
        self.pending_search_query.is_none()
            && self.list_query_error.is_none()
            && !self.query_coordinator.has_in_flight()
            && !self.query_coordinator.is_provisional()
            && self
                .query_coordinator
                .applied_filter()
                .is_some_and(|applied| *applied == self.current_view_filter())
    }

    pub(super) fn is_waiting_for_confirmed_rows(&self) -> bool {
        !self.first_screen_confirmed && self.query_coordinator.has_in_flight()
    }

    /// Schedules a single-flight asynchronous query for the panel's current filter without ever
    /// blocking the UI thread on `sync_barrier()`.
    pub(crate) fn schedule_single_flight_query(
        &mut self,
        cx: &mut Context<'_, Self>,
        reset_scroll: bool,
        anchor: Option<ClipItemId>,
        center_on_anchor: bool,
    ) {
        let filter = self.current_view_filter();
        let live_epochs = self.ports.query().live_epochs();
        let raw_snap = self.ports.query().render_snapshot();
        let snap = self.ports.query().sanitize_stale_snapshot(&raw_snap);

        if !self.query_coordinator.has_in_flight()
            && snap.confirmed
            && snap.query_error.is_none()
            && snap.matches_full_filter(&filter)
            && snap.matches_dataset_and_privacy(live_epochs.0, live_epochs.2)
            && snap.matches_vault_epoch(live_epochs.1)
        {
            self.query_task = None;
            self.query_coordinator.note_direct_snapshot(&snap, filter);
            self.apply_snapshot_rows(&snap, reset_scroll, anchor, center_on_anchor, cx);
            return;
        }

        self.enqueue_single_flight_query(
            cx,
            filter,
            live_epochs,
            reset_scroll,
            anchor,
            center_on_anchor,
        );
    }

    pub(super) fn enqueue_single_flight_query(
        &mut self,
        cx: &mut Context<'_, Self>,
        filter: ViewFilterState,
        live_epochs: (DatasetEpoch, VaultEpoch, PrivacyEpoch),
        reset_scroll: bool,
        anchor: Option<ClipItemId>,
        center_on_anchor: bool,
    ) {
        // Preserve the bound generation when a passive refresh repeats the same request.
        // A new filter, epoch, anchor or explicit scroll reset still supersedes it.
        let q = &self.query_coordinator;
        if let Some((intent, _)) = &self.pending_enter
            && let Some(active) = &q.in_flight
            && intent.query_gen == active.request.query_gen
            && q.latest_pending.is_none()
            && q.is_provisional()
            && active.request.filter == filter
            && active.request.expected_dataset_epoch == Some(live_epochs.0)
            && active.request.expected_privacy_epoch == Some(live_epochs.2)
            && active.request.expected_vault_epoch == expected_vault_epoch(&filter, live_epochs.1)
            && active.anchor == anchor
            && active.center_on_anchor == center_on_anchor
            && !reset_scroll
        {
            return;
        }
        self.pending_enter = None;
        if let Some(dispatch) = self.query_coordinator.submit(
            filter,
            live_epochs,
            reset_scroll,
            anchor,
            center_on_anchor,
        ) {
            self.launch_query_dispatch(dispatch, cx);
        }
    }

    /// Executes the current filter query through [`SingleFlightQueryCoordinator`] synchronously
    /// for deterministic headless test hooks without calling `sync_barrier()`.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn run_single_flight_query_for_test(
        &mut self,
        cx: &mut Context<'_, Self>,
        reset_scroll: bool,
        anchor: Option<ClipItemId>,
        center_on_anchor: bool,
    ) {
        let filter = self.current_view_filter();
        let live_epochs = self.ports.query().live_epochs();
        let mut next = self.query_coordinator.submit(
            filter,
            live_epochs,
            reset_scroll,
            anchor,
            center_on_anchor,
        );
        if next.is_none() {
            self.query_task = None;
            let live = self.ports.query().live_epochs();
            let filter = self.current_view_filter();
            let expected_vault_epoch = expected_vault_epoch(&filter, live.1);
            let req = QueryRequest {
                view_id: allocate_view_instance_id(),
                query_gen: QueryGeneration(1),
                filter,
                expected_dataset_epoch: Some(live.0),
                expected_privacy_epoch: Some(live.2),
                expected_vault_epoch,
            };
            let outcome = self.ports.query().execute_query(req);
            if let QueryOutcome::Applied(raw_snap) = outcome {
                let live = self.ports.query().live_epochs();
                let snap = self.ports.query().sanitize_stale_snapshot(&raw_snap);
                if snap.matches_dataset_and_privacy(live.0, live.2)
                    && snap.matches_vault_epoch(live.1)
                    && snap.matches_full_filter(&self.current_view_filter())
                {
                    let cur = self.current_view_filter();
                    self.query_coordinator.note_direct_snapshot(&snap, cur);
                    self.apply_snapshot_rows(&snap, reset_scroll, anchor, center_on_anchor, cx);
                } else {
                    self.clear_revoked_rows(cx);
                }
            }
            return;
        }
        while let Some(dispatch) = next {
            let raw_outcome = self.ports.query().execute_query(dispatch.request.clone());
            let outcome = match raw_outcome {
                QueryOutcome::Applied(snap) => {
                    QueryOutcome::Applied(self.ports.query().sanitize_stale_snapshot(&snap))
                }
                other => other,
            };
            let live = self.ports.query().live_epochs();
            let current_filter = self.current_view_filter();
            let (decision, follow_up) = self.query_coordinator.complete(
                dispatch.request.query_gen,
                outcome,
                &current_filter,
                live,
            );
            self.apply_query_decision(
                decision,
                dispatch.reset_scroll,
                dispatch.anchor,
                dispatch.center_on_anchor,
                cx,
            );
            next = follow_up;
        }
    }

    /// Launches one single-flight background query task and chains any coalesced follow-up on
    /// completion.
    fn launch_query_dispatch(
        &mut self,
        dispatch: PendingQueryDispatch,
        cx: &mut Context<'_, Self>,
    ) {
        let history = self.ports.query();
        let latest_submitted = Arc::clone(&self.query_coordinator.latest_submitted);
        let request = dispatch.request;
        let query_gen = request.query_gen;
        let reset_scroll = dispatch.reset_scroll;
        let anchor = dispatch.anchor;
        let center_on_anchor = dispatch.center_on_anchor;
        self.query_task = Some(cx.spawn(async move |weak, cx| {
            let outcome = cx
                .background_executor()
                .spawn(
                    async move { history.execute_query_while_current(request, latest_submitted) },
                )
                .await;
            let _ = weak.update(cx, |panel, cx| {
                panel.finish_query_dispatch(
                    query_gen,
                    outcome,
                    reset_scroll,
                    anchor,
                    center_on_anchor,
                    cx,
                );
            });
        }));
    }

    /// Applies a completed query outcome through [`SingleFlightQueryCoordinator`], strictly
    /// preserving monotonic generations, full filter matching, and separate error states.
    pub(crate) fn finish_query_dispatch(
        &mut self,
        query_gen: QueryGeneration,
        outcome: QueryOutcome,
        reset_scroll: bool,
        anchor: Option<ClipItemId>,
        center_on_anchor: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let pending = self.pending_enter.take().filter(|(intent, _)| {
            intent.query_gen == query_gen && self.active_index.is_some_and(|i| {
                matches!(self.rows.get(i), Some(RowEntry::Clip(row)) if intent.version.matches_summary(row))
            })
        });
        let sanitized_outcome = match outcome {
            QueryOutcome::Applied(snap) => {
                QueryOutcome::Applied(self.ports.query().sanitize_stale_snapshot(&snap))
            }
            other => other,
        };
        let live_epochs = self.ports.query().live_epochs();
        let current_filter = self.current_view_filter();
        let (decision, next_dispatch) = self.query_coordinator.complete(
            query_gen,
            sanitized_outcome,
            &current_filter,
            live_epochs,
        );

        let needs_follow_up_refresh = matches!(
            decision,
            QueryApplyDecision::ClearVaultRevokedAndRefresh
                | QueryApplyDecision::AcceptSanitizedNonVault {
                    refresh_vault: true,
                    ..
                }
        );

        let confirmed = matches!(decision, QueryApplyDecision::AcceptSnapshot(_));
        self.apply_query_decision(decision, reset_scroll, anchor, center_on_anchor, cx);
        if confirmed
            && next_dispatch.is_none()
            && let Some((intent, started)) = pending
            && started.elapsed() < std::time::Duration::from_millis(500)
            && matches!(self.active_overlay(), crate::ActiveOverlay::None)
            && self.pressed_clip_intent.is_none()
            && !self.has_active_ime_composition(cx)
            && !self.is_dual_batch_mode()
            && let Some(RowEntry::Clip(row)) = self.active_index.and_then(|i| self.rows.get(i))
            && self.capture_clip_intent_for_id(row.id).as_ref() == Some(&intent)
        {
            let _ = self.activate_captured_clip_intent(intent, false, None, false, cx);
        }

        if let Some(next) = next_dispatch {
            self.launch_query_dispatch(next, cx);
        } else if needs_follow_up_refresh {
            let filter = self.current_view_filter();
            let fresh_epochs = self.ports.query().live_epochs();
            if let Some(refresh_dispatch) = self.query_coordinator.submit(
                filter,
                fresh_epochs,
                reset_scroll,
                anchor,
                center_on_anchor,
            ) {
                self.launch_query_dispatch(refresh_dispatch, cx);
            }
        }
    }

    fn apply_query_decision(
        &mut self,
        decision: QueryApplyDecision,
        reset_scroll: bool,
        anchor: Option<ClipItemId>,
        center_on_anchor: bool,
        cx: &mut Context<'_, Self>,
    ) {
        match decision {
            QueryApplyDecision::AcceptSnapshot(snap) => {
                self.apply_snapshot_rows(&snap, reset_scroll, anchor, center_on_anchor, cx);
            }
            QueryApplyDecision::AcceptSanitizedNonVault { snap, .. } => {
                self.selected_vault = None;
                self.revealed_vault_secret = None;
                self.vault_ui.reveal_password = false;
                self.vault_ui.confirm_delete_id = None;
                self.apply_snapshot_rows(&snap, reset_scroll, anchor, center_on_anchor, cx);
            }
            QueryApplyDecision::ClearVaultRevokedAndRefresh => {
                self.clear_revoked_rows(cx);
            }
            QueryApplyDecision::ShowRejected { reason } => {
                tracing::warn!(
                    reason = reason.label(),
                    "history query rejected before enqueue"
                );
                self.apply_query_error_state(format!("Query rejected: {}", reason.label()), cx);
            }
            QueryApplyDecision::ShowComputeFailed { message } => {
                tracing::warn!(error = %message, "history query compute failed");
                self.apply_query_error_state(message, cx);
            }
            QueryApplyDecision::ClearRevoked => {
                self.clear_revoked_rows(cx);
            }
            QueryApplyDecision::IgnoreStale => {}
        }
    }

    /// Applies an accepted, revocation-checked [`HistoryProjection`] into visible panel rows while
    /// preserving the anchored [`ClipItemId`] and scroll offset when appropriate.
    pub(crate) fn apply_snapshot_rows(
        &mut self,
        raw_snap: &Arc<HistoryProjection>,
        reset_scroll: bool,
        anchor: Option<ClipItemId>,
        center_on_anchor: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let history = self.ports.query();
        let snap = history.sanitize_stale_snapshot(raw_snap);
        let live_epochs = history.live_epochs();
        let now = std::time::Instant::now();
        self.undo_stack.prune_and_invalidate_at(now, live_epochs);
        if !self.undo_stack.has_valid_at(now, live_epochs)
            && self.toast_banner.as_ref().is_some_and(|b| b.undoable)
        {
            self.toast_banner = None;
        }
        if !snap.matches_dataset_and_privacy(live_epochs.0, live_epochs.2) {
            self.clear_revoked_rows(cx);
            return;
        }
        // Evict any cached preview items whose clip ID or epoch is no longer authorized.
        self.item_cache
            .retain(|id| history.authorize_clip_access(id, live_epochs.0, live_epochs.2));
        let vault_authorized = snap.vault_unlocked && snap.matches_vault_epoch(live_epochs.1);
        if !vault_authorized {
            self.selected_vault = None;
            self.revealed_vault_secret = None;
            self.vault_ui.reveal_password = false;
            self.vault_ui.confirm_delete_id = None;
        }

        let live_anchor = anchor.or_else(|| {
            (!reset_scroll)
                .then(|| {
                    self.active_index
                        .and_then(|idx| self.rows.get(idx))
                        .and_then(|row| match row {
                            RowEntry::Clip(summary) => Some(summary.id),
                            RowEntry::Vault(_) => None,
                        })
                })
                .flatten()
        });
        let prev_scroll = self.list_state.logical_scroll_top();
        let cfg = self.ports.config().snapshot_config();
        let tab = self.active_tab;
        let query = self.search_query.clone();

        self.pointer_hovered_index = None;
        self.pressed_clip_intent = None;
        self.row_icon_drag = None;
        self.groups = snap.groups.to_vec();
        let vault_unlocked = vault_authorized;
        self.vault_initialized = snap.vault_exists;
        self.vault_has_passphrase = snap.vault_has_passphrase;
        if !vault_unlocked {
            self.revealed_vault_secret = None;
            self.vault_ui.reveal_password = false;
        }

        self.list_invalid_regex = snap.invalid_regex.as_deref().map(str::to_owned);
        self.list_query_error = snap.query_error.as_deref().map(str::to_owned);
        self.first_screen_confirmed = self.list_query_error.is_none() && snap.confirmed;

        let mut combined = Vec::new();
        if self.list_query_error.is_some() {
            self.total_count = 0;
        } else if tab == FilterTab::Accounts {
            if vault_unlocked {
                let filtered = filter_vault_rows_for_accounts_tab(
                    &self.ports.vault_data().vault_rows_for(&snap),
                    self.vault_ui.active_category_tab,
                    &query,
                    200,
                );
                for entry in filtered {
                    if history.authorize_vault_access(entry.id, live_epochs.0, live_epochs.1) {
                        combined.push(RowEntry::Vault(entry));
                    }
                }
                self.total_count = combined.len() as u64;
            } else {
                self.total_count = 0;
            }
        } else {
            for clip in snap.clips.iter().take(self.fetch_limit) {
                if history.authorize_clip_access(clip.id, live_epochs.0, live_epochs.2) {
                    combined.push(RowEntry::Clip(Box::new(clip.clone())));
                }
            }
            self.total_count = snap.total_clip_count;
        }

        self.rows = Rc::from(combined);
        self.multi_selection.retain_in_rows(&self.rows);
        let row_stride = self.current_list_row_stride(&cfg);
        self.list_state
            .reset_with_uniform_height(self.rows.len(), px(row_stride));
        if !reset_scroll
            && !self.rows.is_empty()
            && (prev_scroll.item_ix > 0 || f32::from(prev_scroll.offset_in_item) > 0.5)
        {
            let mut clamped_scroll = prev_scroll;
            clamped_scroll.item_ix = clamped_scroll.item_ix.min(self.rows.len() - 1);
            self.list_state.scroll_to(clamped_scroll);
        }

        if self.rows.is_empty() {
            self.clear_preview_and_selection_state();
        } else {
            self.active_index =
                resolve_anchored_active_index(&self.rows, self.active_index, live_anchor);
            if center_on_anchor
                && let Some(target_id) = live_anchor
                && let Some(new_idx) = self.active_index.filter(
                    |&ix| matches!(self.rows.get(ix), Some(RowEntry::Clip(s)) if s.id == target_id),
                )
            {
                self.center_timeline_jump_on_index(new_idx, cx);
            }
            let start = if reset_scroll {
                self.active_index.unwrap_or(0)
            } else {
                0
            };
            self.image_load_attempted = None;
            self.warm_visible_thumbnails(start, cx);
            self.load_preview_entry(cx);
        }
        cx.notify();
    }

    fn apply_query_error_state(&mut self, message: String, cx: &mut Context<'_, Self>) {
        let cfg = self.ports.config().snapshot_config();
        self.list_invalid_regex = None;
        self.list_query_error = Some(message);
        self.first_screen_confirmed = false;
        self.total_count = 0;
        self.rows = Rc::from([]);
        self.multi_selection.clear();
        let row_stride = self.current_list_row_stride(&cfg);
        self.list_state.reset_with_uniform_height(0, px(row_stride));
        self.clear_preview_and_selection_state();
        cx.notify();
    }

    fn clear_revoked_rows(&mut self, cx: &mut Context<'_, Self>) {
        let cfg = self.ports.config().snapshot_config();
        self.list_invalid_regex = None;
        self.list_query_error = None;
        self.first_screen_confirmed = false;
        self.total_count = 0;
        self.rows = Rc::from([]);
        self.multi_selection.clear();
        self.item_cache.clear();
        self.undo_stack
            .invalidate_for_epochs(self.ports.query().live_epochs());
        if self.toast_banner.as_ref().is_some_and(|b| b.undoable) {
            self.toast_banner = None;
        }
        self.pressed_clip_intent = None;
        self.row_icon_drag = None;
        self.cancel_all_async_cold_loads();
        let row_stride = self.current_list_row_stride(&cfg);
        self.list_state.reset_with_uniform_height(0, px(row_stride));
        self.clear_preview_and_selection_state();
        cx.notify();
    }

    fn clear_preview_and_selection_state(&mut self) {
        self.active_index = None;
        self.pointer_hovered_index = None;
        self.replace_selected_item(None);
        self.prepared_preview = None;
        self.selected_vault = None;
        self.revealed_vault_secret = None;
        self.vault_ui.reveal_password = false;
        if self.cached_image_full_res {
            for img in self.images.drain_full_image_cache() {
                self.images.enqueue_evicted_gpu_image(img);
            }
        }
        self.replace_cached_image(None, false);
        self.image_viewport.reset();
        if self.is_slim {
            (self.on_request)(PanelRequest::HoverPreview(None));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cbx_domain::{ClipKind, ClipSummary, DataRevision, GroupId, SmartSubtype};

    fn make_filter(
        tab: FilterTab,
        group: Option<GroupId>,
        query: &str,
        app: Option<&str>,
        limit: usize,
    ) -> ViewFilterState {
        ViewFilterState {
            active_tab: tab,
            active_group_id: group,
            search_query: query.to_owned(),
            active_app: app.map(str::to_owned),
            limit,
        }
    }

    fn make_snapshot(
        filter: &ViewFilterState,
        dataset: u64,
        vault: u64,
        privacy: u64,
        proj_rev: u64,
        label: &str,
    ) -> Arc<HistoryProjection> {
        let mut snap = HistoryProjection::empty();
        snap.confirmed = true;
        snap.dataset_epoch = DatasetEpoch(dataset);
        snap.vault_epoch = VaultEpoch(vault);
        snap.privacy_epoch = PrivacyEpoch(privacy);
        snap.data_revision = DataRevision(proj_rev);
        snap.projection_revision = ProjectionRevision(proj_rev);
        snap.active_tab = filter.active_tab;
        snap.active_group_id = filter.active_group_id;
        snap.search_query = Arc::from(filter.search_query.as_str());
        snap.active_app = filter.active_app.as_deref().map(Arc::from);
        snap.query_limit = filter.limit;
        snap.clips = Arc::from([ClipSummary {
            id: ClipItemId(proj_rev as i64 + 1),
            content_hash: format!("h-{label}"),
            kind: ClipKind::Text,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: label.to_owned(),
            alias: String::new(),
            ocr_text: String::new(),
            thumb_ref: None,
            source_app_name: filter.active_app.clone(),
            is_favorite: false,
            pin_order: None,
            group_id: filter.active_group_id,
            use_count: 1,
            byte_size: label.len() as u64,
            meta_json: "{}".to_owned(),
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_000,
            sync_uuid: format!("u-{label}"),
            derived_text: None,
            has_native_formats: false,
            tags: Vec::new(),
            match_snippet: None,
        }]);
        snap.total_clip_count = 1;
        Arc::new(snap)
    }

    #[test]
    fn counterexample_out_of_order_c_b_a_delivery_across_group_app_and_limit_keeps_only_current_result()
     {
        let epochs = (DatasetEpoch(1), VaultEpoch(1), PrivacyEpoch(1));
        let mut coord = SingleFlightQueryCoordinator::new(ViewInstanceId(7));

        let filter_a = make_filter(FilterTab::All, Some(GroupId(1)), "alpha", Some("Code"), 20);
        let filter_b = make_filter(
            FilterTab::Text,
            Some(GroupId(2)),
            "beta",
            Some("Browser"),
            60,
        );
        let filter_c = make_filter(FilterTab::All, None, "gamma", Some("Terminal"), 120);

        // Submit A (in flight), then B (queued in latest_pending), then C (overwrites B in pending).
        let disp_a = coord.submit(filter_a.clone(), epochs, true, None, false);
        assert!(disp_a.is_some());
        let Some(disp_a) = disp_a else { return };
        assert!(
            coord
                .submit(filter_b.clone(), epochs, true, None, false)
                .is_none()
        );
        assert!(
            coord
                .submit(filter_c.clone(), epochs, true, None, false)
                .is_none()
        );

        // B was superseded by C before dispatch; completing A must ignore A's stale snapshot and
        // immediately launch C.
        let snap_a = make_snapshot(&filter_a, 1, 1, 1, 10, "row-A");
        let (dec_a, next_after_a) = coord.complete(
            disp_a.request.query_gen,
            QueryOutcome::Applied(snap_a),
            &filter_c,
            epochs,
        );
        assert_eq!(dec_a, QueryApplyDecision::IgnoreStale);
        let Some(disp_c) = next_after_a else {
            panic!("expected coalesced latest request C to launch next");
        };
        assert_eq!(disp_c.request.filter, filter_c);

        // Complete C cleanly: C is accepted.
        let snap_c = make_snapshot(&filter_c, 1, 1, 1, 12, "row-C");
        let (dec_c, next_after_c) = coord.complete(
            disp_c.request.query_gen,
            QueryOutcome::Applied(Arc::clone(&snap_c)),
            &filter_c,
            epochs,
        );
        assert_eq!(dec_c, QueryApplyDecision::AcceptSnapshot(snap_c));
        assert!(next_after_c.is_none());

        // Replaying late B or late A after C has already applied must be discarded.
        let snap_b = make_snapshot(&filter_b, 1, 1, 1, 11, "row-B");
        let (dec_late_b, _) = coord.complete(
            QueryGeneration(disp_a.request.query_gen.0 + 1),
            QueryOutcome::Applied(snap_b),
            &filter_c,
            epochs,
        );
        assert_eq!(dec_late_b, QueryApplyDecision::IgnoreStale);

        let snap_a_late = make_snapshot(&filter_a, 1, 1, 1, 13, "row-A-late");
        let (dec_late_a, _) = coord.complete(
            disp_a.request.query_gen,
            QueryOutcome::Applied(snap_a_late),
            &filter_c,
            epochs,
        );
        assert_eq!(dec_late_a, QueryApplyDecision::IgnoreStale);

        // Changing only pagination limit, source app, or group makes a mismatched snapshot invalid.
        let filter_d = make_filter(FilterTab::All, None, "gamma", Some("Terminal"), 240);
        let Some(disp_d) = coord.submit(filter_d.clone(), epochs, false, None, false) else {
            panic!("expected D to launch immediately");
        };
        let wrong_limit_snap = make_snapshot(&filter_c, 1, 1, 1, 14, "wrong-limit");
        let (dec_d, _) = coord.complete(
            disp_d.request.query_gen,
            QueryOutcome::Applied(wrong_limit_snap),
            &filter_d,
            epochs,
        );
        assert_eq!(dec_d, QueryApplyDecision::IgnoreStale);
    }

    #[test]
    fn counterexample_rejected_and_compute_failed_outcomes_surface_distinct_errors_without_coalescing()
     {
        let epochs = (DatasetEpoch(1), VaultEpoch(1), PrivacyEpoch(1));
        let mut coord = SingleFlightQueryCoordinator::new(ViewInstanceId(9));

        // 1. Enqueue rejection must surface ShowRejected rather than masquerading as compute error.
        let f1 = make_filter(FilterTab::All, None, "q1", None, 120);
        let Some(d1) = coord.submit(f1.clone(), epochs, true, None, false) else {
            return;
        };
        let (dec1, _) = coord.complete(
            d1.request.query_gen,
            QueryOutcome::RejectedNotEnqueued {
                reason: QueryRejectReason::QueueFull,
            },
            &f1,
            epochs,
        );
        assert_eq!(
            dec1,
            QueryApplyDecision::ShowRejected {
                reason: QueryRejectReason::QueueFull,
            }
        );

        // 2. Compute failure must surface ShowComputeFailed with exact message.
        let f2 = make_filter(FilterTab::All, None, "q2", None, 120);
        let Some(d2) = coord.submit(f2.clone(), epochs, true, None, false) else {
            return;
        };
        let (dec2, _) = coord.complete(
            d2.request.query_gen,
            QueryOutcome::ComputeFailed {
                message: "sqlite disk I/O error".to_owned(),
            },
            &f2,
            epochs,
        );
        assert_eq!(
            dec2,
            QueryApplyDecision::ShowComputeFailed {
                message: "sqlite disk I/O error".to_owned(),
            }
        );

        // 3. Epoch revocation during flight must clear rows instead of accepting stale data.
        let f3 = make_filter(FilterTab::All, None, "q3", None, 120);
        let Some(d3) = coord.submit(f3.clone(), epochs, true, None, false) else {
            return;
        };
        let snap3 = make_snapshot(&f3, 1, 1, 1, 20, "row-3");
        let revoked_epochs = (DatasetEpoch(1), VaultEpoch(1), PrivacyEpoch(2));
        let (dec3, _) = coord.complete(
            d3.request.query_gen,
            QueryOutcome::Applied(snap3),
            &f3,
            revoked_epochs,
        );
        assert_eq!(dec3, QueryApplyDecision::ClearRevoked);
    }

    #[test]
    fn property_single_flight_coordinator_bounds_inflight_and_pending_to_one_each_and_stays_monotonic()
     {
        let epochs = (DatasetEpoch(1), VaultEpoch(1), PrivacyEpoch(1));
        let mut coord = SingleFlightQueryCoordinator::new(ViewInstanceId(11));

        let first = coord.submit(
            make_filter(FilterTab::All, None, "q0", None, 40),
            epochs,
            true,
            None,
            false,
        );
        assert!(first.is_some());
        let Some(first) = first else { return };

        // Flood 50 rapid filter mutations while the first query is still running.
        let mut last_filter = first.request.filter.clone();
        for i in 1..=50 {
            let f = make_filter(
                FilterTab::All,
                if i % 3 == 0 {
                    Some(GroupId(i as i64))
                } else {
                    None
                },
                &format!("q{i}"),
                Some("Editor"),
                40 + i,
            );
            last_filter = f.clone();
            assert!(
                coord.submit(f, epochs, true, None, false).is_none(),
                "must never spawn a second concurrent in-flight query"
            );
        }

        // Finishing the first query must ignore its stale result and dispatch only q50.
        let snap0 = make_snapshot(&first.request.filter, 1, 1, 1, 1, "q0");
        let (dec0, next) = coord.complete(
            first.request.query_gen,
            QueryOutcome::Applied(snap0),
            &last_filter,
            epochs,
        );
        assert_eq!(dec0, QueryApplyDecision::IgnoreStale);
        let Some(last) = next else {
            panic!("expected coalesced q50 dispatch");
        };
        assert_eq!(last.request.filter.search_query, "q50");
        assert_eq!(last.request.filter.limit, 90);

        let snap50 = make_snapshot(&last.request.filter, 1, 1, 1, 50, "q50");
        let (dec50, after_last) = coord.complete(
            last.request.query_gen,
            QueryOutcome::Applied(Arc::clone(&snap50)),
            &last_filter,
            epochs,
        );
        assert_eq!(dec50, QueryApplyDecision::AcceptSnapshot(snap50));
        assert!(after_last.is_none());

        // Regression check: a lower projection_revision within the same dataset epoch is rejected.
        let f_next = make_filter(FilterTab::All, None, "q51", None, 90);
        let Some(d_next) = coord.submit(f_next.clone(), epochs, true, None, false) else {
            return;
        };
        let regressed_snap = make_snapshot(&f_next, 1, 1, 1, 49, "regressed");
        let (dec_reg, _) = coord.complete(
            d_next.request.query_gen,
            QueryOutcome::Applied(regressed_snap),
            &f_next,
            epochs,
        );
        assert_eq!(dec_reg, QueryApplyDecision::IgnoreStale);
    }

    #[test]
    fn counterexample_vault_epoch_only_revocation_never_restamps_or_backfills_old_vault_rows() {
        let unlocked_epochs = (DatasetEpoch(1), VaultEpoch(1), PrivacyEpoch(1));
        let locked_epochs = (DatasetEpoch(1), VaultEpoch(2), PrivacyEpoch(1));
        let reunlocked_epochs = (DatasetEpoch(1), VaultEpoch(3), PrivacyEpoch(1));

        // 1. Accounts tab: stale unlocked snapshot arriving after lock OR after lock+re-unlock
        //    must clear vault rows and request refresh, never re-stamping applied_vault_epoch.
        for live in [locked_epochs, reunlocked_epochs] {
            let mut coord = SingleFlightQueryCoordinator::new(ViewInstanceId(31));
            let acc_filter = make_filter(FilterTab::Accounts, None, "Canary", None, 120);
            let Some(disp) = coord.submit(acc_filter.clone(), unlocked_epochs, true, None, false)
            else {
                panic!("expected accounts query dispatch");
            };
            let mut stale = (*make_snapshot(&acc_filter, 1, 1, 1, 10, "unused")).clone();
            stale.vault_unlocked = true;
            let (decision, _) = coord.complete(
                disp.request.query_gen,
                QueryOutcome::Applied(Arc::new(stale)),
                &acc_filter,
                live,
            );
            assert_eq!(decision, QueryApplyDecision::ClearVaultRevokedAndRefresh);
            assert_ne!(
                coord.applied_epochs().1,
                live.1,
                "stale accounts snapshot must never stamp applied_vault_epoch to live epoch"
            );
        }

        // 2. All tab with search query: stale unlocked snapshot strips old vault rows and keeps
        //    valid non-vault clip rows while requesting vault refresh, never re-stamping epoch.
        for live in [locked_epochs, reunlocked_epochs] {
            let mut coord = SingleFlightQueryCoordinator::new(ViewInstanceId(32));
            let all_filter = make_filter(FilterTab::All, None, "Canary", None, 120);
            let Some(disp) = coord.submit(all_filter.clone(), unlocked_epochs, true, None, false)
            else {
                panic!("expected all-tab query dispatch");
            };
            let mut stale = (*make_snapshot(&all_filter, 1, 1, 1, 11, "public-clip")).clone();
            stale.vault_unlocked = true;
            let (decision, _) = coord.complete(
                disp.request.query_gen,
                QueryOutcome::Applied(Arc::new(stale)),
                &all_filter,
                live,
            );
            match decision {
                QueryApplyDecision::AcceptSanitizedNonVault {
                    snap,
                    refresh_vault,
                } => {
                    assert!(refresh_vault);
                    assert!(!snap.vault_unlocked);
                    assert_eq!(snap.clips.len(), 1);
                    assert_eq!(snap.clips[0].preview_text, "public-clip");
                }
                other => panic!("expected AcceptSanitizedNonVault, got {other:?}"),
            }
            assert_ne!(
                coord.applied_epochs().1,
                live.1,
                "stale all-tab snapshot must not claim live vault authorization"
            );
        }
    }
}
