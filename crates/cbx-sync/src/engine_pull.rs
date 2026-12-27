//! Discovers and stages the next confirmed prefix of each remote peer's changes.

use std::collections::BTreeMap;

use cbx_storage::{SyncBatchEvent, collect_sync_batch_blob_hashes, sha256_hex};

use crate::batch_decode::BorrowedBatch;
use crate::cache::{CachedNodeFingerprint, SyncRuntimeCache};
use crate::e2ee::{E2eeMasterKey, open_e2ee_payload_zeroizing};
use crate::error::SyncError;
use crate::plan_budget::PullBudgetTracker;
use crate::webdav::ConditionalGetResult;
use crate::webdav_body::{MAX_WEBDAV_MANIFEST_BYTES, MAX_WEBDAV_OBJECT_BYTES};

use super::{
    NetworkAttemptCtx, NodeManifest, PeerDiscoveryOutcome, PulledPeerBatch, is_safe_node_id,
    is_valid_sha256_hex,
};

pub(super) struct PullStageOutcome {
    pub(super) pulled_batches: Vec<PulledPeerBatch>,
    pub(super) replay_skipped_peers: BTreeMap<String, i64>,
    pub(super) candidate_peer_fingerprints: BTreeMap<String, Option<CachedNodeFingerprint>>,
    pub(super) pulled_blobs: usize,
    pub(super) truncated_by_budget: bool,
}

pub(super) fn execute_pull_stage(
    ctx: &NetworkAttemptCtx<'_>,
    master_key: &E2eeMasterKey,
    cache: &SyncRuntimeCache,
    discovery: &PeerDiscoveryOutcome,
    force_full_pull: bool,
) -> Result<PullStageOutcome, SyncError> {
    let local_node_id = &ctx.snapshot.local_node_id;
    let mut pulled_batches = Vec::new();
    let mut replay_skipped_peers = BTreeMap::new();
    let mut candidate_peer_fingerprints = BTreeMap::new();
    let mut pulled_blobs = 0usize;
    let mut budget = PullBudgetTracker::new(ctx.max_stage_bytes);
    let batch_wire_limit = ctx
        .max_stage_bytes
        .saturating_mul(4)
        .min(MAX_WEBDAV_OBJECT_BYTES);

    'peers: for peer_node_id in &discovery.known_nodes {
        if peer_node_id == local_node_id || !is_safe_node_id(peer_node_id) {
            continue;
        }
        let done_seq = if force_full_pull {
            0
        } else {
            ctx.snapshot
                .peer_watermarks
                .get(peer_node_id)
                .copied()
                .unwrap_or(0)
        };
        let replay_done_seq = if force_full_pull {
            0
        } else {
            ctx.snapshot
                .replay_peer_watermarks
                .get(peer_node_id)
                .copied()
                .unwrap_or(0)
        };

        let replay_groups_only = ctx.snapshot.replay_group_clocks && !force_full_pull;
        let remote_fp = discovery.remote_meta_by_node.get(peer_node_id);
        let cached_fp = cache.persisted.node_fingerprints.get(peer_node_id);
        if ctx.using_cached_session
            && !force_full_pull
            && !replay_groups_only
            && let (Some(rem), Some(prev)) = (remote_fp, cached_fp)
            && rem.matches(prev)
        {
            continue;
        }

        let if_none_match = if ctx.using_cached_session && !force_full_pull && !replay_groups_only {
            cached_fp.and_then(|fp| fp.etag.as_deref())
        } else {
            None
        };

        let rel = format!("nodes/{peer_node_id}.cxs");
        let (sealed_manifest, fetched_fp) = match ctx.transport.get_conditional_bounded(
            &rel,
            if_none_match,
            MAX_WEBDAV_MANIFEST_BYTES,
        )? {
            ConditionalGetResult::NotModified => {
                if !replay_groups_only
                    && let Some(rem) = remote_fp
                    && rem.has_any_signal()
                    && budget.try_admit_fingerprint(peer_node_id, Some(rem))
                {
                    candidate_peer_fingerprints.insert(peer_node_id.clone(), Some(rem.clone()));
                }
                continue;
            }
            ConditionalGetResult::NotFound if discovery.using_registry || remote_fp.is_some() => {
                return Err(SyncError::RootDiscoveryUnavailable);
            }
            ConditionalGetResult::NotFound => {
                if !replay_groups_only && budget.try_admit_fingerprint(peer_node_id, None) {
                    candidate_peer_fingerprints.insert(peer_node_id.clone(), None);
                }
                continue;
            }
            ConditionalGetResult::Found {
                bytes,
                etag,
                last_modified,
                content_length,
            } => {
                let merged_fp = CachedNodeFingerprint {
                    etag: etag.or_else(|| remote_fp.and_then(|r| r.etag.clone())),
                    last_modified: last_modified
                        .or_else(|| remote_fp.and_then(|r| r.last_modified.clone())),
                    content_length: content_length
                        .or_else(|| remote_fp.and_then(|r| r.content_length)),
                };
                (bytes, merged_fp)
            }
        };

        let aad = format!("node:{peer_node_id}");
        let plain = open_e2ee_payload_zeroizing(master_key, aad.as_bytes(), &sealed_manifest)?;
        drop(sealed_manifest);
        let mut peer_manifest: NodeManifest = serde_json::from_slice(&plain)
            .map_err(|err| SyncError::Crypto(format!("corrupt node manifest {rel}: {err}")))?;
        drop(plain);
        peer_manifest.batches.sort_by_key(|b| b.max_seq);

        for desc in peer_manifest.batches {
            let already_consumed = desc.max_seq <= done_seq;
            if already_consumed && (!replay_groups_only || desc.max_seq <= replay_done_seq) {
                continue;
            }
            let made_progress = !pulled_batches.is_empty() || !replay_skipped_peers.is_empty();
            if !made_progress && !candidate_peer_fingerprints.is_empty() {
                // A cache optimization cannot consume the only space available for real work.
                budget.discard_fingerprints();
                candidate_peer_fingerprints.clear();
            }
            let incoming = fetch_batch_events(
                ctx,
                master_key,
                peer_node_id,
                &desc,
                batch_wire_limit,
                budget
                    .event_decode_remaining()
                    .saturating_sub(std::mem::size_of::<PulledPeerBatch>() + peer_node_id.len()),
                already_consumed,
            );
            let mut events = match incoming {
                Ok(events) => events,
                Err(SyncError::PayloadBudgetExceeded { .. }) if made_progress => {
                    budget.truncate();
                    break 'peers;
                }
                Err(err) => return Err(err),
            };

            if already_consumed && events.is_empty() {
                if !replay_skipped_peers.contains_key(peer_node_id)
                    && !budget.try_admit_replay_cursor(peer_node_id, made_progress)?
                {
                    break 'peers;
                }
                replay_skipped_peers.insert(peer_node_id.clone(), desc.max_seq);
                continue;
            }
            events.sort_by(|a, b| a.hlc_clock.cmp(&b.hlc_clock));
            let candidate_batch = PulledPeerBatch {
                peer_node_id: peer_node_id.clone(),
                max_seq: desc.max_seq,
                events,
                is_group_clock_replay: already_consumed,
            };
            if !budget.try_admit_batch(&candidate_batch, made_progress)? {
                break 'peers;
            }
            if !already_consumed {
                pulled_blobs += fetch_missing_peer_blobs(ctx, master_key, &candidate_batch.events)?;
            }
            pulled_batches.push(candidate_batch);
        }

        if !replay_groups_only
            && fetched_fp.has_any_signal()
            && budget.try_admit_fingerprint(peer_node_id, Some(&fetched_fp))
        {
            candidate_peer_fingerprints.insert(peer_node_id.clone(), Some(fetched_fp));
        }
    }

    Ok(PullStageOutcome {
        pulled_batches,
        replay_skipped_peers,
        candidate_peer_fingerprints,
        pulled_blobs,
        truncated_by_budget: budget.is_truncated(),
    })
}

fn fetch_batch_events(
    ctx: &NetworkAttemptCtx<'_>,
    master_key: &E2eeMasterKey,
    peer_node_id: &str,
    descriptor: &super::NodeBatchDescriptor,
    wire_limit: usize,
    event_limit: usize,
    groups_only: bool,
) -> Result<Vec<SyncBatchEvent>, SyncError> {
    let raw = ctx
        .transport
        .get_optional_bounded(&descriptor.rel_path, wire_limit)?
        .ok_or_else(|| {
            SyncError::Transport(format!(
                "referenced peer sync batch missing at {}",
                descriptor.rel_path
            ))
        })?;
    let aad = format!("batch:{peer_node_id}:{}", descriptor.max_seq);
    let plain = open_e2ee_payload_zeroizing(master_key, aad.as_bytes(), &raw)?;
    drop(raw);
    let batch: BorrowedBatch<'_> = serde_json::from_slice(&plain)
        .map_err(|err| SyncError::Crypto(format!("corrupt decrypted sync batch JSON: {err}")))?;
    if batch.node_id != peer_node_id || batch.max_seq != descriptor.max_seq {
        return Err(SyncError::AuthenticationFailed(
            "decrypted sync batch metadata does not match envelope identity".to_owned(),
        ));
    }
    batch.decode_events(event_limit, groups_only)
}

fn fetch_missing_peer_blobs(
    ctx: &NetworkAttemptCtx<'_>,
    master_key: &E2eeMasterKey,
    events: &[SyncBatchEvent],
) -> Result<usize, SyncError> {
    let mut fetched = 0usize;
    for blob_hash in collect_sync_batch_blob_hashes(events) {
        if !is_valid_sha256_hex(&blob_hash) {
            return Err(SyncError::Crypto(format!(
                "malformed remote blob SHA-256 hash {blob_hash:?}"
            )));
        }
        if ctx.snapshot.blobs.exists(&blob_hash) {
            continue;
        }
        let blob_rel = format!("blobs/{blob_hash}.cxb");
        let sealed_blob = ctx
            .transport
            .get_optional_bounded(&blob_rel, MAX_WEBDAV_OBJECT_BYTES)?
            .ok_or_else(|| SyncError::Transport(format!("missing remote CAS blob {blob_rel}")))?;
        let blob_aad = format!("blob:{blob_hash}");
        let plain_blob =
            open_e2ee_payload_zeroizing(master_key, blob_aad.as_bytes(), &sealed_blob)?;
        drop(sealed_blob);
        let actual_hash = sha256_hex(&plain_blob);
        if actual_hash != blob_hash {
            return Err(SyncError::AuthenticationFailed(format!(
                "decrypted blob digest mismatch: expected {blob_hash}, got {actual_hash}"
            )));
        }
        ctx.snapshot.blobs.put_bytes(&plain_blob)?;
        fetched += 1;
    }
    Ok(fetched)
}
