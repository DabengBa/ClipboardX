//! Scoped history query execution and cancellation for the single-writer engine.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cbx_domain::{
    ClipSummary, ClipboardXError, FilterTab, GroupId, QueryGeneration, QueryOutcome, QueryRequest,
    StorageError,
};
use cbx_storage::SearchProgress;

use crate::clip_ops::current_unix_ms;
use crate::cold_query::query_summaries_using_repo;
use crate::search::SearchContext;
use crate::snapshot::RevocationEpochs;

use super::CoreEngine;

pub(crate) fn query_epoch_guard(
    request: &QueryRequest,
) -> impl Fn(RevocationEpochs) -> Option<QueryOutcome> + use<> {
    let (dataset, vault, privacy) = (
        request.expected_dataset_epoch,
        request.expected_vault_epoch,
        request.expected_privacy_epoch,
    );
    move |epochs| {
        let revoked = dataset.is_some_and(|value| value != epochs.dataset)
            || privacy.is_some_and(|value| value != epochs.privacy)
            || vault.is_some_and(|value| value != epochs.vault);
        revoked.then_some(QueryOutcome::Revoked {
            dataset_epoch: epochs.dataset,
            vault_epoch: epochs.vault,
            privacy_epoch: epochs.privacy,
        })
    }
}

impl CoreEngine {
    pub fn query_summaries_hybrid(
        &self,
        tab: FilterTab,
        group_id: Option<GroupId>,
        query: &str,
        active_app: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ClipSummary>, ClipboardXError> {
        self.query_summaries_hybrid_with_progress(tab, group_id, query, active_app, limit, None)
    }

    pub(super) fn query_summaries_hybrid_with_progress(
        &self,
        tab: FilterTab,
        group_id: Option<GroupId>,
        query: &str,
        active_app: Option<&str>,
        limit: usize,
        progress: Option<&SearchProgress>,
    ) -> Result<Vec<ClipSummary>, ClipboardXError> {
        if limit == 0 || tab == FilterTab::Accounts {
            return Ok(Vec::new());
        }

        let ctx = SearchContext {
            active_app,
            now_ms: current_unix_ms(),
        };
        let hide = self.config.portable.hide_favorites_in_all;
        let mut clips = self.store.clips();
        if let Some(progress) = progress {
            clips = clips.with_search_progress(progress);
            clips.check_search_progress()?;
        }
        let complete = self.hot_index.is_complete_mirror();
        if complete
            || (query.trim().is_empty() && group_id.is_none() && tab != FilterTab::Favorites)
        {
            let page = self.hot_index.query(tab, group_id, query, hide, ctx, limit);
            clips.check_search_progress()?;
            if complete
                || (page.len() == limit
                    && page
                        .last()
                        .is_some_and(|end| self.hot_index.covers_page_end(end)))
            {
                return Ok(page);
            }
        }
        query_summaries_using_repo(clips, tab, group_id, query, hide, ctx, limit)
    }

    /// Executes an explicit [`QueryRequest`] and returns a terminal [`QueryOutcome`].
    ///
    /// Always checks live revocation epochs before returning `Applied` and publishes a cleared
    /// error snapshot when query evaluation fails so stale rows are never reused across filters.
    pub fn execute_query(&mut self, request: &QueryRequest) -> QueryOutcome {
        self.execute_query_with_generation(request, None)
    }

    pub(crate) fn execute_query_with_generation(
        &mut self,
        request: &QueryRequest,
        latest: Option<&Arc<AtomicU64>>,
    ) -> QueryOutcome {
        let superseded = || {
            latest
                .map(|latest| latest.load(Ordering::Acquire))
                .filter(|&current| current > request.query_gen.0)
                .map(|current| QueryOutcome::Stale {
                    superseded_by: QueryGeneration(current),
                })
        };
        let revoked = query_epoch_guard(request);
        let pre_epochs = self.revocation_gate.current_epochs();
        if let Some(outcome) = revoked(pre_epochs).or_else(superseded) {
            return outcome;
        }

        let current_snap = self.snapshot_cell.load_full();
        let needs_publish = self.snapshot_dirty
            || !current_snap.confirmed
            || current_snap.query_error.is_some()
            || !current_snap.matches_full_filter(&request.filter)
            || !current_snap.matches_dataset_and_privacy(pre_epochs.dataset, pre_epochs.privacy)
            || !current_snap.matches_vault_epoch(pre_epochs.vault);

        let prior_visible = std::mem::replace(&mut self.ui_visible, true);
        let prior_filter = std::mem::replace(&mut self.view_filter, request.filter.clone());
        if needs_publish {
            let latest = latest.cloned();
            let generation = request.query_gen.0;
            let gate = Arc::clone(&self.revocation_gate);
            let epoch_guard = query_epoch_guard(request);
            let progress: SearchProgress = Arc::new(move || {
                latest
                    .as_ref()
                    .is_some_and(|latest| latest.load(Ordering::Acquire) > generation)
                    || epoch_guard(gate.current_epochs()).is_some()
            });
            if let Err(err) = self.publish_snapshot_with_progress(Some(request), Some(&progress)) {
                let invalidated =
                    revoked(self.revocation_gate.current_epochs()).or_else(superseded);
                if invalidated.is_some() {
                    self.ui_visible = prior_visible;
                    self.view_filter = prior_filter;
                }
                if matches!(
                    err,
                    ClipboardXError::Storage(StorageError::QueryInterrupted)
                ) && let Some(outcome) = invalidated
                {
                    return outcome;
                }
                return QueryOutcome::ComputeFailed {
                    message: err.to_string(),
                };
            }
        }

        let post_epochs = self.revocation_gate.current_epochs();
        if let Some(outcome) = revoked(post_epochs).or_else(superseded) {
            if !needs_publish {
                self.ui_visible = prior_visible;
                self.view_filter = prior_filter;
            }
            return outcome;
        }

        let sanitized = self
            .revocation_gate
            .sanitize_render_snapshot(&self.snapshot_cell.load_full());
        if !sanitized.confirmed || !sanitized.matches_full_filter(&request.filter) {
            return QueryOutcome::Revoked {
                dataset_epoch: post_epochs.dataset,
                vault_epoch: post_epochs.vault,
                privacy_epoch: post_epochs.privacy,
            };
        }
        QueryOutcome::Applied(sanitized)
    }
}
