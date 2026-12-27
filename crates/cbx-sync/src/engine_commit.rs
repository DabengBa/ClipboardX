//! Stage-3 local SQLite commit coordinator for pulled peer synchronization batches.
//!
//! Enforces gap-safe peer watermark progression: a peer's remote sequence watermark advances
//! strictly in batch order and only when every event in the batch was confirmed (`Applied` or
//! `SkippedIdempotent`) via the caller-supplied authoritative applier.

use std::collections::{BTreeMap, BTreeSet};

use cbx_domain::{
    StorageError, SyncApplyReceipt, SyncCompletionStatus, SyncEventApplyOutcome,
    SyncEventApplyStatus, SyncRunReport,
};
use cbx_storage::{HistoryStore, SyncEpochTransition};

use crate::{cache::CachedNodeFingerprint, error::SyncError};

use super::{
    GROUP_CLOCK_REPLAY_PEER_PREFIX, GROUP_CLOCK_REPLAY_PENDING_KEY, LOCAL_MANIFEST_WATERMARK_KEY,
    LOCAL_PUSHED_WATERMARK_KEY, PulledPeerBatch, REMOTE_PEER_WATERMARK_PREFIX, SyncCommitPlan,
    watermark_key,
};

/// Per-batch commit summary returned by [`super::E2eeSyncCoordinator::commit_remote_stage_with_applier`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerBatchCommitSummary {
    pub peer_node_id: String,
    pub max_seq: i64,
    pub receipt: SyncApplyReceipt,
    pub watermark_advanced: bool,
    pub watermark_error: Option<String>,
}

/// Full outcome of Stage 3 local commit across all pulled peer batches.
#[derive(Debug, Clone)]
pub struct SyncPlanCommitOutcome {
    pub report: SyncRunReport,
    pub batch_summaries: Vec<PeerBatchCommitSummary>,
    pub failed_peers: BTreeSet<String>,
    pub first_error: Option<String>,
    pub candidate_peer_fingerprints: BTreeMap<String, Option<CachedNodeFingerprint>>,
}

impl SyncPlanCommitOutcome {
    /// Returns `true` when all discoverable work completed and all watermarks succeeded.
    pub fn is_complete(&self) -> bool {
        self.report.is_complete() && self.failed_peers.is_empty() && self.first_error.is_none()
    }
}

pub(super) fn commit_remote_stage_with_applier<F>(
    store: &HistoryStore,
    plan: SyncCommitPlan,
    mut apply_batch: F,
) -> Result<SyncPlanCommitOutcome, SyncError>
where
    F: FnMut(&PulledPeerBatch) -> Result<SyncApplyReceipt, SyncError>,
{
    let scope = &plan.watermark_scope;
    let repo_epoch_key = watermark_key(scope, "sync_repo_epoch:current");
    let remote_prefix = watermark_key(scope, REMOTE_PEER_WATERMARK_PREFIX);
    let replay_prefix = watermark_key(scope, GROUP_CLOCK_REPLAY_PEER_PREFIX);
    let replay_pending = watermark_key(scope, GROUP_CLOCK_REPLAY_PENDING_KEY);
    let transition = SyncEpochTransition {
        repo_epoch_key,
        repo_epoch: plan.repo_epoch,
        reset_remote_prefix: plan.repo_reset.then(|| remote_prefix.clone()),
        reset_replay_prefix: plan.repo_reset.then(|| replay_prefix.clone()),
        clear_replay_pending_key: plan.repo_reset.then(|| replay_pending.clone()),
        local_pushed_key: watermark_key(scope, LOCAL_PUSHED_WATERMARK_KEY),
        local_pushed_seq: plan.pushed_watermark_seq,
        force_local_pushed_reset: plan.repo_reset,
        manifest_watermark: plan
            .manifest_watermark_seq
            .or(plan.repo_reset.then_some(0))
            .map(|seq| (watermark_key(scope, LOCAL_MANIFEST_WATERMARK_KEY), seq)),
    };
    store
        .sync_oplog()
        .commit_repo_epoch_transition(&transition)?;

    let mut pulled_events = 0usize;
    let mut batch_summaries = Vec::with_capacity(plan.pulled_batches.len());
    let mut failed_peers: BTreeSet<String> = BTreeSet::new();
    let mut first_error: Option<String> = None;

    for batch in plan.pulled_batches {
        if failed_peers.contains(&batch.peer_node_id) {
            let skipped_items = batch
                .events
                .iter()
                .enumerate()
                .map(|(index, ev)| SyncEventApplyOutcome {
                    index,
                    sync_uuid: ev.sync_uuid.clone(),
                    status: SyncEventApplyStatus::NotExecuted,
                })
                .collect();
            batch_summaries.push(PeerBatchCommitSummary {
                peer_node_id: batch.peer_node_id.clone(),
                max_seq: batch.max_seq,
                receipt: SyncApplyReceipt::from_items(skipped_items),
                watermark_advanced: false,
                watermark_error: None,
            });
            continue;
        }

        let receipt = match apply_batch(&batch) {
            Ok(r) => r,
            Err(err) => {
                let msg = err.to_string();
                if first_error.is_none() {
                    first_error = Some(msg.clone());
                }
                failed_peers.insert(batch.peer_node_id.clone());
                let items = batch
                    .events
                    .iter()
                    .enumerate()
                    .map(|(index, ev)| SyncEventApplyOutcome {
                        index,
                        sync_uuid: ev.sync_uuid.clone(),
                        status: if index == 0 {
                            SyncEventApplyStatus::Failed {
                                reason: msg.clone(),
                            }
                        } else {
                            SyncEventApplyStatus::NotExecuted
                        },
                    })
                    .collect();
                batch_summaries.push(PeerBatchCommitSummary {
                    peer_node_id: batch.peer_node_id.clone(),
                    max_seq: batch.max_seq,
                    receipt: SyncApplyReceipt::from_items(items),
                    watermark_advanced: false,
                    watermark_error: None,
                });
                continue;
            }
        };

        pulled_events += receipt.applied_ops;

        if !receipt.all_confirmed() {
            failed_peers.insert(batch.peer_node_id.clone());
            if first_error.is_none() {
                let detail = receipt
                    .items
                    .iter()
                    .find_map(|item| match &item.status {
                        SyncEventApplyStatus::Failed { reason } => Some(reason.clone()),
                        _ => None,
                    })
                    .unwrap_or_else(|| "remote sync batch partially failed".to_owned());
                first_error = Some(format!(
                    "peer {} batch seq {} confirmed {}/{} events before failure: {}",
                    batch.peer_node_id,
                    batch.max_seq,
                    receipt.contiguous_confirmed_len,
                    receipt.total_accounted(),
                    detail
                ));
            }
            batch_summaries.push(PeerBatchCommitSummary {
                peer_node_id: batch.peer_node_id.clone(),
                max_seq: batch.max_seq,
                receipt,
                watermark_advanced: false,
                watermark_error: None,
            });
            continue;
        }

        cbx_config::fault_point::notify_and_park_if_armed(
            "sync_commit_after_batch_apply_before_watermark",
            &format!("peer={} seq={}", batch.peer_node_id, batch.max_seq),
        );

        let wm_res = (|| -> Result<bool, SyncError> {
            if batch.is_group_clock_replay {
                let replay_key = format!("{replay_prefix}{}", batch.peer_node_id);
                let current_replay_seq = store.sync_oplog().get_sync_watermark(&replay_key)?;
                if batch.max_seq > current_replay_seq {
                    store
                        .sync_oplog()
                        .set_sync_watermark(&replay_key, batch.max_seq)?;
                    Ok(true)
                } else {
                    Ok(false)
                }
            } else {
                let wm_key = format!("{remote_prefix}{}", batch.peer_node_id);
                let current_peer_seq = store.sync_oplog().get_sync_watermark(&wm_key)?;
                let advanced = if batch.max_seq > current_peer_seq || plan.repo_reset {
                    store
                        .sync_oplog()
                        .set_sync_watermark(&wm_key, batch.max_seq)?;
                    true
                } else {
                    false
                };
                if plan.replayed_group_clocks && !plan.repo_reset {
                    let replay_key = format!("{replay_prefix}{}", batch.peer_node_id);
                    let current_replay_seq = store.sync_oplog().get_sync_watermark(&replay_key)?;
                    if batch.max_seq > current_replay_seq {
                        store
                            .sync_oplog()
                            .set_sync_watermark(&replay_key, batch.max_seq)?;
                    }
                }
                Ok(advanced)
            }
        })();

        match wm_res {
            Ok(advanced) => {
                batch_summaries.push(PeerBatchCommitSummary {
                    peer_node_id: batch.peer_node_id.clone(),
                    max_seq: batch.max_seq,
                    receipt,
                    watermark_advanced: advanced,
                    watermark_error: None,
                });
            }
            Err(err) => {
                let msg = err.to_string();
                if first_error.is_none() {
                    first_error = Some(format!(
                        "peer {} batch seq {} applied cleanly but watermark confirmation failed: {}",
                        batch.peer_node_id, batch.max_seq, msg
                    ));
                }
                failed_peers.insert(batch.peer_node_id.clone());
                batch_summaries.push(PeerBatchCommitSummary {
                    peer_node_id: batch.peer_node_id.clone(),
                    max_seq: batch.max_seq,
                    receipt,
                    watermark_advanced: false,
                    watermark_error: Some(msg),
                });
            }
        }
    }

    if plan.replayed_group_clocks && !plan.repo_reset {
        for (peer_id, skipped_seq) in &plan.replay_skipped_peers {
            if failed_peers.contains(peer_id) {
                continue;
            }
            let replay_key = format!("{replay_prefix}{peer_id}");
            let current_replay_seq = store.sync_oplog().get_sync_watermark(&replay_key)?;
            if *skipped_seq > current_replay_seq {
                store
                    .sync_oplog()
                    .set_sync_watermark(&replay_key, *skipped_seq)?;
            }
        }
    }

    let replay_completed = plan.replayed_group_clocks
        && !plan.repo_reset
        && !plan.truncated_by_budget
        && failed_peers.is_empty();
    if replay_completed {
        cbx_config::fault_point::notify_and_park_if_armed(
            "sync_commit_before_clear_replay_pending",
            &format!("epoch={}", plan.repo_epoch),
        );
        store
            .sync_oplog()
            .complete_sync_watermark_replay(&replay_pending, &replay_prefix)?;
        cbx_config::fault_point::notify_and_park_if_armed(
            "sync_commit_after_clear_replay_pending",
            &format!("epoch={}", plan.repo_epoch),
        );
    }

    let replay_remaining = plan.replayed_group_clocks && !plan.repo_reset && !replay_completed;
    let has_more_pending = plan.push_remaining || plan.truncated_by_budget || replay_remaining;
    let made_progress = pulled_events > 0
        || plan.pushed_events > 0
        || plan.pushed_watermark_seq.is_some()
        || !batch_summaries.is_empty()
        || !plan.replay_skipped_peers.is_empty();
    let status = if !failed_peers.is_empty() || first_error.is_some() {
        SyncCompletionStatus::Failed
    } else if has_more_pending {
        if made_progress {
            SyncCompletionStatus::PartialProgress
        } else {
            SyncCompletionStatus::DeferredByBudget
        }
    } else {
        SyncCompletionStatus::Complete
    };

    Ok(SyncPlanCommitOutcome {
        report: SyncRunReport {
            pushed_events: plan.pushed_events,
            pulled_events,
            pushed_blobs: plan.pushed_blobs,
            pulled_blobs: plan.pulled_blobs,
            status,
            has_more_pending,
            replay_remaining,
        },
        batch_summaries,
        failed_peers,
        first_error,
        candidate_peer_fingerprints: plan.candidate_peer_fingerprints,
    })
}

pub(super) fn commit_remote_stage_direct_outcome(
    store: &HistoryStore,
    plan: SyncCommitPlan,
    now_ms: i64,
) -> Result<SyncPlanCommitOutcome, SyncError> {
    commit_remote_stage_with_applier(store, plan, |batch| {
        let mut items = Vec::with_capacity(batch.events.len());
        let mut halted = false;
        for (index, ev) in batch.events.iter().enumerate() {
            if halted {
                items.push(SyncEventApplyOutcome {
                    index,
                    sync_uuid: ev.sync_uuid.clone(),
                    status: SyncEventApplyStatus::NotExecuted,
                });
                continue;
            }
            match store.sync_oplog().apply_remote_sync_event(ev, now_ms) {
                Ok(true) => items.push(SyncEventApplyOutcome {
                    index,
                    sync_uuid: ev.sync_uuid.clone(),
                    status: SyncEventApplyStatus::Applied,
                }),
                Ok(false) => items.push(SyncEventApplyOutcome {
                    index,
                    sync_uuid: ev.sync_uuid.clone(),
                    status: SyncEventApplyStatus::SkippedIdempotent,
                }),
                Err(err) => {
                    halted = true;
                    items.push(SyncEventApplyOutcome {
                        index,
                        sync_uuid: ev.sync_uuid.clone(),
                        status: SyncEventApplyStatus::Failed {
                            reason: err.to_string(),
                        },
                    });
                }
            }
        }
        Ok(SyncApplyReceipt::from_items(items))
    })
}

pub(super) fn commit_remote_stage_direct(
    store: &HistoryStore,
    plan: SyncCommitPlan,
    now_ms: i64,
) -> Result<SyncRunReport, SyncError> {
    let outcome = commit_remote_stage_direct_outcome(store, plan, now_ms)?;
    if let Some(err) = outcome.first_error {
        return Err(SyncError::Storage(StorageError::database(err)));
    }
    Ok(outcome.report)
}
