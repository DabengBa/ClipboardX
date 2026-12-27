//! Bidirectional client-side E2EE incremental synchronization coordinator ([`E2eeSyncCoordinator`]).
//!
//! Coordinates zero-trust repository bootstrap (`repo_meta.json` + encrypted `key_check.cxs`),
//! dual-channel peer node discovery (encrypted `manifest.cxs` + WebDAV `PROPFIND` over `nodes/`),
//! CAS blob deduplication & encryption (`blobs/<sha256>.cxb`), and causal HLC oplog batch push/pull.

use cbx_domain::{SyncApplyReceipt, SyncDirection, SyncRunReport};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use cbx_domain::BlobStorePort;
use cbx_storage::{HistoryStore, SyncBatchEvent, collect_sync_batch_blob_hashes};
use serde::{Deserialize, Serialize};

use crate::cache::{CachedNodeBatchDescriptor, CachedNodeFingerprint, SyncRuntimeCache};
use crate::e2ee::{E2eeMasterKey, seal_e2ee_payload};
use crate::error::SyncError;
use crate::plan_budget::DEFAULT_SYNC_STAGE_MAX_BYTES;
use crate::webdav::SyncTransport;

#[path = "engine_commit.rs"]
mod engine_commit;
#[path = "engine_pull.rs"]
mod engine_pull;
use engine_pull::execute_pull_stage;
#[path = "engine_repo.rs"]
mod engine_repo;
#[path = "watermark_v1.rs"]
mod watermark_v1;
pub use engine_commit::{PeerBatchCommitSummary, SyncPlanCommitOutcome};
pub(crate) use engine_repo::bootstrap_or_verify_repository;
use engine_repo::{
    compact_local_batches_if_needed, compute_repo_epoch, discover_known_nodes_from_root_manifest,
    load_node_manifest, save_node_manifest_cached, save_root_manifest_cached,
};

const REPO_PROTOCOL_VERSION: u32 = 1;
pub(super) const REPO_META_PATH: &str = "repo_meta.json";
pub(super) const KEY_CHECK_PATH: &str = "key_check.cxs";
pub(super) const ROOT_MANIFEST_PATH: &str = "manifest.cxs";

pub(super) const AAD_KEY_CHECK: &[u8] = b"meta:key_check";
const AAD_ROOT_MANIFEST: &[u8] = b"meta:manifest";
pub(super) const KEY_CHECK_MAGIC: &str = "clipboardx-e2ee-key-check-v1";

pub(super) const LOCAL_MANIFEST_WATERMARK_KEY: &str = "sync_local_manifest_seq";
const LOCAL_PUSHED_WATERMARK_KEY: &str = "sync_local_pushed_seq";
const REMOTE_PEER_WATERMARK_PREFIX: &str = "sync_remote_seq:";
const GROUP_CLOCK_REPLAY_PEER_PREFIX: &str = "sync_group_clock_replay_seq:";
pub(super) const GROUP_CLOCK_REPLAY_PENDING_KEY: &str = "sync_group_clock_replay_pending";
pub(super) fn watermark_key(scope: &str, key: &str) -> String {
    format!("sync_v2:{scope}:{key}")
}

const EXPORT_BATCH_LIMIT: usize = 200;
const MAX_SNAPSHOT_PUSH_BATCHES: usize = 512;
pub(super) const MAX_UNCOMPACTED_NODE_BATCHES: usize = 32;
pub(super) const COMPACT_OLDEST_BATCH_COUNT: usize = 16;
pub(super) const MAX_COMPACTED_BATCH_EVENTS: usize = 4_000;

/// Incremental local `sync_oplog` batch snapshotted in Stage 1 for off-actor encryption & upload.
#[derive(Debug, Clone)]
pub struct StagedPushBatch {
    pub prev_seq: i64,
    pub max_seq: i64,
    pub events: Vec<SyncBatchEvent>,
}

/// Read-only local synchronization state captured in Stage 1 so Stage 2 can execute Argon2id
/// key derivation and all WebDAV HTTP I/O completely off the single-writer engine thread.
pub struct LocalSyncSnapshot {
    pub watermark_scope: String,
    pub frozen_push_seq: i64,
    pub local_node_id: String,
    pub device_name: Option<String>,
    pub stored_repo_epoch: i64,
    pub local_pushed_seq: i64,
    pub local_manifest_seq: i64,
    pub peer_watermarks: BTreeMap<String, i64>,
    pub replay_peer_watermarks: BTreeMap<String, i64>,
    pub pending_batches: Vec<StagedPushBatch>,
    pub trailing_empty_max_seq: Option<i64>,
    pub reset_watermarks: bool,
    pub replay_group_clocks: bool,
    pub blobs: Arc<dyn BlobStorePort>,
}

/// Decrypted remote peer oplog batch downloaded & verified in Stage 2 for Stage 3 SQLite commit.
#[derive(Debug, Clone)]
pub struct PulledPeerBatch {
    pub peer_node_id: String,
    pub max_seq: i64,
    pub events: Vec<SyncBatchEvent>,
    pub is_group_clock_replay: bool,
}

/// Pure data commit plan produced by Stage 2 and applied atomically in Stage 3.
#[derive(Debug, Clone)]
pub struct SyncCommitPlan {
    pub watermark_scope: String,
    pub push_remaining: bool,
    pub repo_epoch: i64,
    pub repo_reset: bool,
    pub replayed_group_clocks: bool,
    pub pushed_watermark_seq: Option<i64>,
    pub manifest_watermark_seq: Option<i64>,
    pub pulled_batches: Vec<PulledPeerBatch>,
    pub replay_skipped_peers: BTreeMap<String, i64>,
    pub candidate_peer_fingerprints: BTreeMap<String, Option<CachedNodeFingerprint>>,
    pub pushed_events: usize,
    pub pushed_blobs: usize,
    pub pulled_blobs: usize,
    pub truncated_by_budget: bool,
}

/// Result of Stage 2 off-actor network synchronization.
pub enum SyncNetworkPhaseResult {
    /// Remote repository epoch changed or local manifest was wiped; caller should capture a fresh
    /// Stage 1 snapshot with `reset_watermarks = true` and re-run Stage 2 once.
    NeedsFullRescan,
    /// Network push and pull completed; ready for brief Stage 3 SQLite commit.
    ReadyToCommit(SyncCommitPlan),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct RepoMeta {
    protocol_version: u32,
    repo_salt_hex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct KeyCheckPayload {
    magic: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct RootManifest {
    nodes: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct NodeBatchDescriptor {
    prev_seq: i64,
    max_seq: i64,
    rel_path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct NodeManifest {
    node_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device_name: Option<String>,
    latest_seq: i64,
    batches: Vec<NodeBatchDescriptor>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct EncryptedBatchPayload {
    node_id: String,
    prev_seq: i64,
    max_seq: i64,
    created_at_ms: i64,
    events: Vec<SyncBatchEvent>,
}

/// Stateless orchestrator executing client-side E2EE push/pull synchronization against any
/// [`SyncTransport`].
pub struct E2eeSyncCoordinator;

/// Explicit phase state machine for one cached E2EE synchronization cycle.
///
/// Transitions: `Prepare -> Network -> Commit -> Done`; `Network` may instead yield `Rescan`
/// once when the remote repository epoch changed, which re-enters `Prepare` with watermarks reset
/// and a bidirectional direction. A second `NeedsFullRescan` after the rescan is a hard error.
enum SyncStage {
    Prepare {
        direction: SyncDirection,
        reset_watermarks: bool,
        after_rescan: bool,
    },
    Network {
        direction: SyncDirection,
        after_rescan: bool,
    },
    Rescan,
    Commit(SyncCommitPlan),
    Done,
}

impl E2eeSyncCoordinator {
    /// Whether the local durable queue contains work beyond this remote's confirmation.
    pub fn has_pending_upload(store: &HistoryStore, scope: &str) -> Result<bool, SyncError> {
        let oplog = store.sync_oplog();
        let confirmed =
            oplog.get_sync_watermark(&watermark_key(scope, LOCAL_PUSHED_WATERMARK_KEY))?;
        Ok(oplog.latest_sync_sequence()? > confirmed)
    }

    /// Executes one atomic push-then-pull E2EE synchronization cycle:
    /// 1. Bootstraps or validates `repo_meta.json` and verifies passphrase consistency via `key_check.cxs`.
    /// 2. Pushes local incremental `sync_oplog` batches and referenced CAS blobs under path-bound AEAD.
    /// 3. Discovers all peer node manifests, downloads missing CAS blobs, applies remote events in
    ///    causal HLC order without echo oplogs, and advances per-peer watermarks.
    pub fn sync_once(
        store: &HistoryStore,
        transport: &dyn SyncTransport,
        passphrase: &[u8],
        now_ms: i64,
    ) -> Result<SyncRunReport, SyncError> {
        Self::sync_once_with_device_name(store, transport, passphrase, now_ms, None)
    }

    /// Executes one atomic push-then-pull E2EE synchronization cycle, recording an optional
    /// human-readable `device_name` inside the encrypted local node manifest.
    pub fn sync_once_with_device_name(
        store: &HistoryStore,
        transport: &dyn SyncTransport,
        passphrase: &[u8],
        now_ms: i64,
        device_name: Option<&str>,
    ) -> Result<SyncRunReport, SyncError> {
        let mut ephemeral_cache = SyncRuntimeCache::default();
        Self::sync_once_cached(
            store,
            transport,
            passphrase,
            now_ms,
            device_name,
            SyncDirection::Bidirectional,
            &mut ephemeral_cache,
        )
    }

    /// Executes one E2EE synchronization cycle using a caller-owned [`SyncRuntimeCache`] and
    /// explicit [`SyncDirection`] (`PushOnly`, `PullOnly`, or `Bidirectional`) for zero-Argon2id,
    /// 1-RTT steady-state performance.
    ///
    /// The cycle is driven by the explicit [`SyncStage`] state machine: a fast local snapshot
    /// (Stage 1), an off-actor network push/pull (Stage 2), an optional one-shot rescan when the
    /// remote repository epoch changed, and the atomic local commit (Stage 3).
    pub fn sync_once_cached(
        store: &HistoryStore,
        transport: &dyn SyncTransport,
        passphrase: &[u8],
        now_ms: i64,
        device_name: Option<&str>,
        direction: SyncDirection,
        cache: &mut SyncRuntimeCache,
    ) -> Result<SyncRunReport, SyncError> {
        let mut stage = SyncStage::Prepare {
            direction,
            reset_watermarks: false,
            after_rescan: false,
        };
        let mut snapshot: Option<LocalSyncSnapshot> = None;
        let mut commit_plan: Option<SyncCommitPlan> = None;
        let frozen_push_seq = store.sync_oplog().latest_sync_sequence()?;
        loop {
            stage = match stage {
                SyncStage::Prepare {
                    direction,
                    reset_watermarks,
                    after_rescan,
                } => {
                    snapshot = Some(Self::prepare_local_snapshot_through(
                        store,
                        transport.watermark_scope(),
                        device_name,
                        reset_watermarks,
                        direction,
                        frozen_push_seq,
                    )?);
                    SyncStage::Network {
                        direction,
                        after_rescan,
                    }
                }
                SyncStage::Network {
                    direction,
                    after_rescan,
                } => {
                    let Some(prepared) = snapshot.as_ref() else {
                        return Err(SyncError::Transport(
                            "sync network stage started without a prepared local snapshot".into(),
                        ));
                    };
                    match Self::execute_network_stage_cached(
                        prepared, transport, passphrase, now_ms, direction, cache,
                    )? {
                        SyncNetworkPhaseResult::ReadyToCommit(plan) => SyncStage::Commit(plan),
                        SyncNetworkPhaseResult::NeedsFullRescan if after_rescan => {
                            return Err(SyncError::ReconciliationRequired);
                        }
                        SyncNetworkPhaseResult::NeedsFullRescan => SyncStage::Rescan,
                    }
                }
                SyncStage::Rescan => {
                    snapshot = None;
                    SyncStage::Prepare {
                        direction,
                        reset_watermarks: true,
                        after_rescan: true,
                    }
                }
                SyncStage::Commit(plan) => {
                    commit_plan = Some(plan);
                    SyncStage::Done
                }
                SyncStage::Done => break,
            };
        }
        let Some(plan) = commit_plan else {
            return Err(SyncError::Transport(
                "sync stage machine finished without a commit plan".into(),
            ));
        };
        let committed_repo_epoch = plan.repo_epoch;
        let was_repo_reset = plan.repo_reset;
        let outcome = engine_commit::commit_remote_stage_direct_outcome(store, plan, now_ms)?;
        if was_repo_reset {
            cbx_config::fault_point::notify_and_park_if_armed(
                "sync_reset_after_commit_before_cache_save",
                &format!("epoch={committed_repo_epoch}"),
            );
        }
        cache.persisted.apply_confirmed_peer_fingerprints(
            committed_repo_epoch,
            outcome.candidate_peer_fingerprints,
            &outcome.failed_peers,
        );
        if let Some(err) = outcome.first_error {
            return Err(SyncError::Storage(cbx_domain::StorageError::database(err)));
        }
        Ok(outcome.report)
    }

    /// Stage 1 (fast local SQLite read, zero network I/O): snapshots pending incremental
    /// `sync_oplog` batches, watermarks, and CAS blob store handle so Stage 2 can run completely
    /// off the single-writer engine thread.
    pub fn prepare_local_snapshot(
        store: &HistoryStore,
        scope: &str,
        device_name: Option<&str>,
        reset_watermarks: bool,
    ) -> Result<LocalSyncSnapshot, SyncError> {
        Self::prepare_local_snapshot_for_direction(
            store,
            scope,
            device_name,
            reset_watermarks,
            SyncDirection::Bidirectional,
        )
    }

    /// Stage 1 variant tailored to [`SyncDirection`], skipping local `sync_oplog` export queries
    /// during steady-state `PullOnly` probes.
    pub fn prepare_local_snapshot_for_direction(
        store: &HistoryStore,
        scope: &str,
        device_name: Option<&str>,
        reset_watermarks: bool,
        direction: SyncDirection,
    ) -> Result<LocalSyncSnapshot, SyncError> {
        let frozen_push_seq = store.sync_oplog().latest_sync_sequence()?;
        Self::prepare_local_snapshot_through(
            store,
            scope,
            device_name,
            reset_watermarks,
            direction,
            frozen_push_seq,
        )
    }

    /// Replans a repository reset inside an already admitted local upload interval.
    pub fn prepare_local_snapshot_through(
        store: &HistoryStore,
        scope: &str,
        device_name: Option<&str>,
        reset_watermarks: bool,
        direction: SyncDirection,
        frozen_push_seq: i64,
    ) -> Result<LocalSyncSnapshot, SyncError> {
        let local_node_id = store.sync_oplog().local_sync_node_id()?;
        let repo_epoch_key = watermark_key(scope, "sync_repo_epoch:current");
        let stored_repo_epoch = store.sync_oplog().get_sync_watermark(&repo_epoch_key)?;
        let local_pushed_seq = if reset_watermarks {
            0
        } else {
            store
                .sync_oplog()
                .get_sync_watermark(&watermark_key(scope, LOCAL_PUSHED_WATERMARK_KEY))?
        };
        let local_manifest_seq = if reset_watermarks {
            0
        } else {
            store
                .sync_oplog()
                .get_sync_watermark(&watermark_key(scope, LOCAL_MANIFEST_WATERMARK_KEY))?
        };
        let peer_watermarks = if reset_watermarks || direction == SyncDirection::PushOnly {
            BTreeMap::new()
        } else {
            store
                .sync_oplog()
                .list_sync_watermarks_with_prefix(&watermark_key(
                    scope,
                    REMOTE_PEER_WATERMARK_PREFIX,
                ))?
        };

        let mut pending_batches = Vec::new();
        let mut trailing_empty_max_seq = None;
        if direction != SyncDirection::PullOnly {
            let mut cursor = local_pushed_seq;
            for _ in 0..MAX_SNAPSHOT_PUSH_BATCHES {
                if cursor >= frozen_push_seq {
                    break;
                }
                let (events, batch_max_seq) = store.sync_oplog().export_sync_events_since(
                    cursor,
                    frozen_push_seq,
                    local_pushed_seq,
                    EXPORT_BATCH_LIMIT,
                )?;
                if batch_max_seq == cursor {
                    break;
                }
                if events.is_empty() {
                    trailing_empty_max_seq = Some(batch_max_seq);
                } else {
                    pending_batches.push(StagedPushBatch {
                        prev_seq: cursor,
                        max_seq: batch_max_seq,
                        events,
                    });
                    trailing_empty_max_seq = None;
                }
                cursor = batch_max_seq;
            }
        }

        let replay_group_clocks = if direction == SyncDirection::PushOnly || reset_watermarks {
            false
        } else {
            watermark_v1::group_replay_pending(&store.sync_oplog(), scope)?
        };
        let replay_peer_watermarks = if replay_group_clocks {
            store
                .sync_oplog()
                .list_sync_watermarks_with_prefix(&watermark_key(
                    scope,
                    GROUP_CLOCK_REPLAY_PEER_PREFIX,
                ))?
        } else {
            BTreeMap::new()
        };

        let normalized_device_name = device_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        Ok(LocalSyncSnapshot {
            watermark_scope: scope.to_owned(),
            frozen_push_seq,
            local_node_id,
            device_name: normalized_device_name,
            stored_repo_epoch,
            local_pushed_seq,
            local_manifest_seq,
            peer_watermarks,
            replay_peer_watermarks,
            pending_batches,
            trailing_empty_max_seq,
            reset_watermarks,
            replay_group_clocks,
            blobs: Arc::clone(store.blobs()),
        })
    }

    /// Stage 2 (off-actor background network & crypto, zero SQLite locks): executes Argon2id
    /// derivation, repository verification, encrypted blob/batch upload, peer discovery, and
    /// remote batch download/decryption + CAS blob staging under the default staging byte budget.
    pub fn execute_network_stage(
        snapshot: &LocalSyncSnapshot,
        transport: &dyn SyncTransport,
        passphrase: &[u8],
        now_ms: i64,
    ) -> Result<SyncNetworkPhaseResult, SyncError> {
        Self::execute_network_stage_with_budget(
            snapshot,
            transport,
            passphrase,
            now_ms,
            DEFAULT_SYNC_STAGE_MAX_BYTES,
        )
    }

    /// Stage 2 variant enforcing an explicit in-memory `max_stage_bytes` staging cap.
    pub fn execute_network_stage_with_budget(
        snapshot: &LocalSyncSnapshot,
        transport: &dyn SyncTransport,
        passphrase: &[u8],
        now_ms: i64,
        max_stage_bytes: usize,
    ) -> Result<SyncNetworkPhaseResult, SyncError> {
        let mut ephemeral_cache = SyncRuntimeCache::default();
        Self::execute_network_stage_cached_with_budget(
            snapshot,
            transport,
            passphrase,
            now_ms,
            SyncDirection::Bidirectional,
            &mut ephemeral_cache,
            max_stage_bytes,
        )
    }

    /// Stage 2 variant backed by [`SyncRuntimeCache`] and [`SyncDirection`] under the default
    /// staging byte cap.
    pub fn execute_network_stage_cached(
        snapshot: &LocalSyncSnapshot,
        transport: &dyn SyncTransport,
        passphrase: &[u8],
        now_ms: i64,
        direction: SyncDirection,
        cache: &mut SyncRuntimeCache,
    ) -> Result<SyncNetworkPhaseResult, SyncError> {
        Self::execute_network_stage_cached_with_budget(
            snapshot,
            transport,
            passphrase,
            now_ms,
            direction,
            cache,
            DEFAULT_SYNC_STAGE_MAX_BYTES,
        )
    }

    /// Stage 2 variant backed by [`SyncRuntimeCache`] and [`SyncDirection`] enforcing
    /// `max_stage_bytes` across staged pulled batches and candidate fingerprints before Stage 3.
    pub fn execute_network_stage_cached_with_budget(
        snapshot: &LocalSyncSnapshot,
        transport: &dyn SyncTransport,
        passphrase: &[u8],
        now_ms: i64,
        direction: SyncDirection,
        cache: &mut SyncRuntimeCache,
        max_stage_bytes: usize,
    ) -> Result<SyncNetworkPhaseResult, SyncError> {
        if snapshot.watermark_scope != transport.watermark_scope() {
            return Err(SyncError::InvalidConfig(
                "sync snapshot does not match the remote identity".to_owned(),
            ));
        }
        let cache_owner = format!("{}:{}", snapshot.local_node_id, snapshot.watermark_scope);
        if cache.persisted.scope_hash != cache_owner {
            *cache = SyncRuntimeCache::for_scope(cache_owner);
        }
        let cache_epoch_mismatch = if snapshot.stored_repo_epoch != 0 {
            cache.persisted.repo_epoch != snapshot.stored_repo_epoch
        } else {
            cache.persisted.repo_epoch != 0 || !cache.persisted.node_fingerprints.is_empty()
        };
        if snapshot.reset_watermarks || cache_epoch_mismatch {
            cache.invalidate_for_reverify();
        }

        for attempt in 0..2 {
            let using_cached_session = attempt == 0
                && !snapshot.reset_watermarks
                && cache.persisted.dirs_ensured
                && cache.matching_verified_key(passphrase).is_some();

            let outcome = execute_network_stage_attempt(
                &NetworkAttemptCtx {
                    snapshot,
                    transport,
                    passphrase,
                    now_ms,
                    direction,
                    using_cached_session,
                    max_stage_bytes,
                },
                cache,
            );

            match outcome {
                Ok(StageAttemptOutcome::Done(result)) => return Ok(result),
                Ok(StageAttemptOutcome::RetryAfterInvalidate) if using_cached_session => {
                    cache.invalidate_for_reverify();
                    continue;
                }
                Ok(StageAttemptOutcome::RetryAfterInvalidate) => {
                    return Ok(SyncNetworkPhaseResult::NeedsFullRescan);
                }
                Err(SyncError::AuthenticationFailed(_)) if using_cached_session => {
                    cache.invalidate_for_reverify();
                    continue;
                }
                Err(err) => return Err(err),
            }
        }

        Err(SyncError::Transport(
            "sync network stage exhausted cache revalidation retries".to_owned(),
        ))
    }

    /// Stage 3 (fast local SQLite commit, zero network I/O) driven by a caller-supplied
    /// authoritative batch applier (for example `CoreEngine::execute_sync_apply_batch`).
    pub fn commit_remote_stage_with_applier<F>(
        store: &HistoryStore,
        plan: SyncCommitPlan,
        apply_batch: F,
    ) -> Result<SyncPlanCommitOutcome, SyncError>
    where
        F: FnMut(&PulledPeerBatch) -> Result<SyncApplyReceipt, SyncError>,
    {
        engine_commit::commit_remote_stage_with_applier(store, plan, apply_batch)
    }

    /// Stage 3 (fast local SQLite commit, zero network I/O) using direct store event application
    /// for standalone protocol tests; engine/host callers route through
    /// [`Self::commit_remote_stage_with_applier`].
    pub fn commit_remote_stage(
        store: &HistoryStore,
        plan: SyncCommitPlan,
        now_ms: i64,
    ) -> Result<SyncRunReport, SyncError> {
        engine_commit::commit_remote_stage_direct(store, plan, now_ms)
    }
}

enum StageAttemptOutcome {
    Done(SyncNetworkPhaseResult),
    RetryAfterInvalidate,
}

fn ensure_all_dirs(transport: &dyn SyncTransport) -> Result<(), SyncError> {
    transport.ensure_dir("")?;
    transport.ensure_dir("batches")?;
    transport.ensure_dir("blobs")?;
    transport.ensure_dir("nodes")?;
    Ok(())
}

pub(super) fn put_with_dir_fallback(
    transport: &dyn SyncTransport,
    rel_path: &str,
    bytes: &[u8],
    dirs_ensured: &mut bool,
) -> Result<(), SyncError> {
    if *dirs_ensured {
        if transport.put_bytes_direct(rel_path, bytes)? {
            return Ok(());
        }
        ensure_all_dirs(transport)?;
        *dirs_ensured = true;
    }
    transport.put_bytes(rel_path, bytes)
}

fn store_local_manifest_in_cache(cache: &mut SyncRuntimeCache, manifest: &NodeManifest) {
    cache.persisted.local_node_id = Some(manifest.node_id.clone());
    cache.persisted.local_device_name = manifest.device_name.clone();
    cache.persisted.local_latest_seq = manifest.latest_seq;
    cache.persisted.local_manifest_loaded = true;
    cache.persisted.local_batches = manifest
        .batches
        .iter()
        .map(|b| CachedNodeBatchDescriptor {
            prev_seq: b.prev_seq,
            max_seq: b.max_seq,
            rel_path: b.rel_path.clone(),
        })
        .collect();
}

struct NetworkAttemptCtx<'a> {
    snapshot: &'a LocalSyncSnapshot,
    transport: &'a dyn SyncTransport,
    passphrase: &'a [u8],
    now_ms: i64,
    direction: SyncDirection,
    using_cached_session: bool,
    max_stage_bytes: usize,
}

struct PushStageOutcome {
    pushed_events: usize,
    pushed_blobs: usize,
    pushed_watermark_seq: Option<i64>,
    manifest_watermark_seq: Option<i64>,
    need_root_manifest_reconcile: bool,
    needs_full_rescan: bool,
}

struct PeerDiscoveryOutcome {
    known_nodes: BTreeSet<String>,
    remote_meta_by_node: BTreeMap<String, CachedNodeFingerprint>,
}

fn execute_network_stage_attempt(
    ctx: &NetworkAttemptCtx<'_>,
    cache: &mut SyncRuntimeCache,
) -> Result<StageAttemptOutcome, SyncError> {
    let Some((master_key, repo_epoch)) = resolve_session_key_and_epoch(ctx, cache)? else {
        return Ok(StageAttemptOutcome::RetryAfterInvalidate);
    };

    let repo_changed =
        ctx.snapshot.stored_repo_epoch != 0 && ctx.snapshot.stored_repo_epoch != repo_epoch;
    if !ctx.snapshot.reset_watermarks && repo_changed {
        return Ok(StageAttemptOutcome::Done(
            SyncNetworkPhaseResult::NeedsFullRescan,
        ));
    }

    if is_fast_push_only_noop(ctx, cache) {
        return Ok(StageAttemptOutcome::Done(
            SyncNetworkPhaseResult::ReadyToCommit(SyncCommitPlan {
                watermark_scope: ctx.snapshot.watermark_scope.clone(),
                push_remaining: false,
                repo_epoch,
                repo_reset: false,
                replayed_group_clocks: false,
                pushed_watermark_seq: None,
                manifest_watermark_seq: None,
                pulled_batches: Vec::new(),
                replay_skipped_peers: BTreeMap::new(),
                candidate_peer_fingerprints: BTreeMap::new(),
                pushed_events: 0,
                pushed_blobs: 0,
                pulled_blobs: 0,
                truncated_by_budget: false,
            }),
        ));
    }

    let push_out = execute_push_stage(ctx, &master_key, cache)?;
    if push_out.needs_full_rescan {
        return Ok(StageAttemptOutcome::Done(
            SyncNetworkPhaseResult::NeedsFullRescan,
        ));
    }

    if ctx.direction == SyncDirection::PushOnly {
        reconcile_root_manifest_for_push_only(
            ctx,
            &master_key,
            cache,
            push_out.need_root_manifest_reconcile,
        )?;
        return Ok(StageAttemptOutcome::Done(
            SyncNetworkPhaseResult::ReadyToCommit(SyncCommitPlan {
                watermark_scope: ctx.snapshot.watermark_scope.clone(),
                push_remaining: push_remaining(ctx, &push_out),
                repo_epoch,
                repo_reset: repo_changed || ctx.snapshot.reset_watermarks,
                replayed_group_clocks: false,
                pushed_watermark_seq: push_out.pushed_watermark_seq,
                manifest_watermark_seq: push_out.manifest_watermark_seq,
                pulled_batches: Vec::new(),
                replay_skipped_peers: BTreeMap::new(),
                candidate_peer_fingerprints: BTreeMap::new(),
                pushed_events: push_out.pushed_events,
                pushed_blobs: push_out.pushed_blobs,
                pulled_blobs: 0,
                truncated_by_budget: false,
            }),
        ));
    }

    let Some(discovery) = discover_remote_peer_nodes(
        ctx,
        &master_key,
        cache,
        push_out.need_root_manifest_reconcile || ctx.snapshot.replay_group_clocks,
    )?
    else {
        return Ok(StageAttemptOutcome::RetryAfterInvalidate);
    };

    let pull_out = execute_pull_stage(
        ctx,
        &master_key,
        cache,
        &discovery,
        repo_changed || ctx.snapshot.reset_watermarks,
    )?;

    Ok(StageAttemptOutcome::Done(
        SyncNetworkPhaseResult::ReadyToCommit(SyncCommitPlan {
            watermark_scope: ctx.snapshot.watermark_scope.clone(),
            push_remaining: push_remaining(ctx, &push_out),
            repo_epoch,
            repo_reset: repo_changed || ctx.snapshot.reset_watermarks,
            replayed_group_clocks: ctx.snapshot.replay_group_clocks,
            pushed_watermark_seq: push_out.pushed_watermark_seq,
            manifest_watermark_seq: push_out.manifest_watermark_seq,
            pulled_batches: pull_out.pulled_batches,
            replay_skipped_peers: pull_out.replay_skipped_peers,
            candidate_peer_fingerprints: pull_out.candidate_peer_fingerprints,
            pushed_events: push_out.pushed_events,
            pushed_blobs: push_out.pushed_blobs,
            pulled_blobs: pull_out.pulled_blobs,
            truncated_by_budget: pull_out.truncated_by_budget,
        }),
    ))
}

/// Resolves the verified E2EE master key and repository epoch, reusing cached key
/// material when valid or bootstrapping/verifying `repo_meta.json` + `key_check.cxs`.
fn resolve_session_key_and_epoch(
    ctx: &NetworkAttemptCtx<'_>,
    cache: &mut SyncRuntimeCache,
) -> Result<Option<(E2eeMasterKey, i64)>, SyncError> {
    if ctx.using_cached_session {
        return Ok(cache
            .matching_verified_key(ctx.passphrase)
            .map(|(key, _salt, epoch)| (key.clone(), epoch)));
    }
    ensure_all_dirs(ctx.transport)?;
    cache.persisted.dirs_ensured = true;
    let (key, salt_hex) = bootstrap_or_verify_repository(ctx.transport, ctx.passphrase)?;
    let epoch = compute_repo_epoch(&salt_hex);
    cache.record_verified_key(ctx.passphrase, salt_hex, epoch, key.clone());
    Ok(Some((key, epoch)))
}

fn is_fast_push_only_noop(ctx: &NetworkAttemptCtx<'_>, cache: &SyncRuntimeCache) -> bool {
    let device_name_needs_update = ctx.snapshot.device_name.is_some()
        && cache.persisted.local_device_name != ctx.snapshot.device_name;
    ctx.direction == SyncDirection::PushOnly
        && ctx.using_cached_session
        && ctx.snapshot.pending_batches.is_empty()
        && ctx.snapshot.trailing_empty_max_seq.is_none()
        && cache.persisted.local_manifest_loaded
        && cache.persisted.local_node_id.as_deref() == Some(ctx.snapshot.local_node_id.as_str())
        && !device_name_needs_update
}

/// Pushes staged local batches and deduplicated CAS blobs and updates the local node manifest.
fn push_remaining(ctx: &NetworkAttemptCtx<'_>, outcome: &PushStageOutcome) -> bool {
    ctx.direction != SyncDirection::PullOnly
        && outcome
            .pushed_watermark_seq
            .unwrap_or(ctx.snapshot.local_pushed_seq)
            < ctx.snapshot.frozen_push_seq
}

fn execute_push_stage(
    ctx: &NetworkAttemptCtx<'_>,
    master_key: &E2eeMasterKey,
    cache: &mut SyncRuntimeCache,
) -> Result<PushStageOutcome, SyncError> {
    let local_node_id = &ctx.snapshot.local_node_id;
    let mut pushed_events = 0usize;
    let mut pushed_blobs = 0usize;
    let mut pushed_watermark_seq = ctx.snapshot.reset_watermarks.then_some(0);
    let need_root_manifest_reconcile = !cache.persisted.root_manifest_synced
        || !cache.persisted.known_nodes.contains(local_node_id);

    if ctx.direction == SyncDirection::PullOnly {
        return Ok(PushStageOutcome {
            pushed_events,
            pushed_blobs,
            pushed_watermark_seq,
            manifest_watermark_seq: None,
            need_root_manifest_reconcile,
            needs_full_rescan: false,
        });
    }

    // Every network push reconciles the authenticated manifest. An ambiguous PUT can leave
    // behind a newer remote manifest even while a reusable transport session stays alive.
    let loaded = load_node_manifest(ctx.transport, master_key, local_node_id)?;
    let remote_local_existed = loaded.is_some();
    let mut local_manifest = loaded.unwrap_or_else(|| NodeManifest {
        node_id: local_node_id.clone(),
        device_name: ctx.snapshot.device_name.clone(),
        latest_seq: 0,
        batches: Vec::new(),
    });
    if !ctx.snapshot.reset_watermarks && local_manifest.latest_seq < ctx.snapshot.local_manifest_seq
    {
        return Ok(PushStageOutcome {
            pushed_events: 0,
            pushed_blobs: 0,
            pushed_watermark_seq: None,
            manifest_watermark_seq: None,
            need_root_manifest_reconcile,
            needs_full_rescan: true,
        });
    }
    store_local_manifest_in_cache(cache, &local_manifest);

    let mut uploaded_blobs_this_run = BTreeSet::new();
    let mut wrote_local_node_manifest = false;
    let mut node_manifest_dirty = false;
    if ctx.snapshot.device_name.is_some() && local_manifest.device_name != ctx.snapshot.device_name
    {
        local_manifest
            .device_name
            .clone_from(&ctx.snapshot.device_name);
        node_manifest_dirty = true;
    }

    // A verified local manifest also acknowledges uploads when the process died before SQLite
    // commit or this repository has no scoped watermark from an earlier client version.
    let acknowledged_remote = local_manifest.latest_seq;
    if local_manifest.node_id != *local_node_id
        || acknowledged_remote > ctx.snapshot.frozen_push_seq
        || acknowledged_remote < 0
        || local_manifest
            .batches
            .last()
            .map_or(0, |batch| batch.max_seq)
            != acknowledged_remote
        || local_manifest
            .batches
            .iter()
            .any(|batch| batch.prev_seq < 0 || batch.prev_seq >= batch.max_seq)
        || local_manifest
            .batches
            .windows(2)
            .any(|pair| pair[0].max_seq > pair[1].prev_seq)
    {
        return Err(SyncError::ReconciliationRequired);
    }
    if acknowledged_remote > ctx.snapshot.local_pushed_seq {
        return Ok(PushStageOutcome {
            pushed_events,
            pushed_blobs,
            pushed_watermark_seq: Some(acknowledged_remote),
            manifest_watermark_seq: Some(acknowledged_remote),
            need_root_manifest_reconcile,
            needs_full_rescan: false,
        });
    }
    for batch in &ctx.snapshot.pending_batches {
        pushed_blobs += upload_missing_batch_blobs(
            ctx,
            master_key,
            &batch.events,
            &mut uploaded_blobs_this_run,
            &mut cache.persisted.dirs_ensured,
        )?;

        let event_count = batch.events.len();
        let batch_rel = format!("batches/{local_node_id}-{}.cxs", batch.max_seq);
        let batch_aad = format!("batch:{local_node_id}:{}", batch.max_seq);
        let batch_payload = EncryptedBatchPayload {
            node_id: local_node_id.clone(),
            prev_seq: batch.prev_seq,
            max_seq: batch.max_seq,
            created_at_ms: ctx.now_ms,
            events: batch.events.clone(),
        };
        let batch_json = zeroize::Zeroizing::new(
            serde_json::to_vec(&batch_payload)
                .map_err(|err| SyncError::Crypto(format!("serialize sync batch: {err}")))?,
        );
        let sealed_batch = seal_e2ee_payload(master_key, batch_aad.as_bytes(), &batch_json)?;
        put_with_dir_fallback(
            ctx.transport,
            &batch_rel,
            &sealed_batch,
            &mut cache.persisted.dirs_ensured,
        )?;

        local_manifest.node_id.clone_from(local_node_id);
        local_manifest.latest_seq = batch.max_seq;
        local_manifest
            .batches
            .retain(|b| b.max_seq != batch.max_seq);
        local_manifest.batches.push(NodeBatchDescriptor {
            prev_seq: batch.prev_seq,
            max_seq: batch.max_seq,
            rel_path: batch_rel,
        });
        local_manifest.batches.sort_by_key(|b| b.max_seq);
        let _compacted = compact_local_batches_if_needed(
            ctx.transport,
            master_key,
            local_node_id,
            &mut local_manifest,
            ctx.now_ms,
        )?;
        save_node_manifest_cached(
            ctx.transport,
            master_key,
            &local_manifest,
            &mut cache.persisted.dirs_ensured,
        )?;
        store_local_manifest_in_cache(cache, &local_manifest);
        wrote_local_node_manifest = true;
        node_manifest_dirty = false;

        pushed_watermark_seq = Some(batch.max_seq);
        pushed_events += event_count;
    }

    if let Some(empty_max) = ctx.snapshot.trailing_empty_max_seq {
        pushed_watermark_seq =
            Some(pushed_watermark_seq.map_or(empty_max, |prev| prev.max(empty_max)));
    }

    if (!remote_local_existed && !wrote_local_node_manifest && local_manifest.batches.is_empty())
        || node_manifest_dirty
    {
        save_node_manifest_cached(
            ctx.transport,
            master_key,
            &local_manifest,
            &mut cache.persisted.dirs_ensured,
        )?;
        store_local_manifest_in_cache(cache, &local_manifest);
    }

    Ok(PushStageOutcome {
        pushed_events,
        pushed_blobs,
        pushed_watermark_seq,
        manifest_watermark_seq: (local_manifest.latest_seq != ctx.snapshot.local_manifest_seq)
            .then_some(local_manifest.latest_seq),
        need_root_manifest_reconcile,
        needs_full_rescan: false,
    })
}

fn upload_missing_batch_blobs(
    ctx: &NetworkAttemptCtx<'_>,
    master_key: &E2eeMasterKey,
    events: &[SyncBatchEvent],
    uploaded_blobs_this_run: &mut BTreeSet<String>,
    dirs_ensured: &mut bool,
) -> Result<usize, SyncError> {
    let mut uploaded = 0usize;
    for blob_hash in collect_sync_batch_blob_hashes(events) {
        if !is_valid_sha256_hex(&blob_hash) || uploaded_blobs_this_run.contains(&blob_hash) {
            continue;
        }
        let blob_rel = format!("blobs/{blob_hash}.cxb");
        if !ctx.transport.exists(&blob_rel)? {
            let plain_blob = ctx.snapshot.blobs.get_bytes(&blob_hash)?;
            let blob_aad = format!("blob:{blob_hash}");
            let sealed_blob = seal_e2ee_payload(master_key, blob_aad.as_bytes(), &plain_blob)?;
            put_with_dir_fallback(ctx.transport, &blob_rel, &sealed_blob, dirs_ensured)?;
            uploaded += 1;
        }
        uploaded_blobs_this_run.insert(blob_hash);
    }
    Ok(uploaded)
}

fn reconcile_root_manifest_for_push_only(
    ctx: &NetworkAttemptCtx<'_>,
    master_key: &E2eeMasterKey,
    cache: &mut SyncRuntimeCache,
    need_reconcile: bool,
) -> Result<(), SyncError> {
    if !need_reconcile {
        return Ok(());
    }
    let local_node_id = &ctx.snapshot.local_node_id;
    let (mut known, remote_manifest_nodes) =
        discover_known_nodes_from_root_manifest(ctx.transport, master_key)?;
    known.extend(cache.persisted.known_nodes.iter().cloned());
    known.insert(local_node_id.clone());
    if remote_manifest_nodes.as_ref() != Some(&known) {
        save_root_manifest_cached(
            ctx.transport,
            master_key,
            &known,
            &mut cache.persisted.dirs_ensured,
        )?;
    }
    cache.persisted.known_nodes = known;
    cache.persisted.root_manifest_synced = true;
    Ok(())
}

/// Discovers remote peer node manifests via 1-RTT `PROPFIND Depth: 1 nodes/`, detecting
/// silent remote wipes and keeping `manifest.cxs` reconciled without redundant GETs.
fn discover_remote_peer_nodes(
    ctx: &NetworkAttemptCtx<'_>,
    master_key: &E2eeMasterKey,
    cache: &mut SyncRuntimeCache,
    mut need_root_manifest_reconcile: bool,
) -> Result<Option<PeerDiscoveryOutcome>, SyncError> {
    let local_node_id = &ctx.snapshot.local_node_id;
    let propfind_entries = ctx.transport.list_dir_entries("nodes")?;
    let mut remote_meta_by_node: BTreeMap<String, CachedNodeFingerprint> = BTreeMap::new();
    let mut propfind_nodes: BTreeSet<String> = BTreeSet::new();
    for entry in propfind_entries {
        if let Some(stem) = entry.name.strip_suffix(".cxs")
            && is_safe_node_id(stem)
        {
            propfind_nodes.insert(stem.to_owned());
            remote_meta_by_node.insert(
                stem.to_owned(),
                CachedNodeFingerprint {
                    etag: entry.etag,
                    last_modified: entry.last_modified,
                    content_length: entry.content_length,
                },
            );
        }
    }

    if ctx.using_cached_session && propfind_nodes.is_empty() && cache.persisted.root_manifest_synced
    {
        let (_, root_opt) = discover_known_nodes_from_root_manifest(ctx.transport, master_key)?;
        if root_opt.is_none() {
            return Ok(None);
        }
    }

    let mut known_nodes: BTreeSet<String> =
        if ctx.using_cached_session && !propfind_nodes.is_empty() {
            let mut set = propfind_nodes.clone();
            set.insert(local_node_id.clone());
            set
        } else {
            let (mut from_root, remote_manifest_nodes) =
                discover_known_nodes_from_root_manifest(ctx.transport, master_key)?;
            from_root.extend(propfind_nodes.iter().cloned());
            from_root.insert(local_node_id.clone());
            if remote_manifest_nodes.as_ref() != Some(&from_root) {
                save_root_manifest_cached(
                    ctx.transport,
                    master_key,
                    &from_root,
                    &mut cache.persisted.dirs_ensured,
                )?;
            }
            cache.persisted.root_manifest_synced = true;
            need_root_manifest_reconcile = false;
            from_root
        };

    if need_root_manifest_reconcile && !ctx.using_cached_session {
        let (mut from_root, remote_manifest_nodes) =
            discover_known_nodes_from_root_manifest(ctx.transport, master_key)?;
        from_root.extend(known_nodes.iter().cloned());
        from_root.insert(local_node_id.clone());
        if remote_manifest_nodes.as_ref() != Some(&from_root) {
            save_root_manifest_cached(
                ctx.transport,
                master_key,
                &from_root,
                &mut cache.persisted.dirs_ensured,
            )?;
        }
        known_nodes = from_root;
        cache.persisted.root_manifest_synced = true;
    } else if !propfind_nodes.is_empty() && !propfind_nodes.is_subset(&cache.persisted.known_nodes)
    {
        cache
            .persisted
            .known_nodes
            .extend(known_nodes.iter().cloned());
    } else {
        cache.persisted.known_nodes.insert(local_node_id.clone());
    }

    Ok(Some(PeerDiscoveryOutcome {
        known_nodes,
        remote_meta_by_node,
    }))
}

pub(super) fn is_safe_node_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn is_valid_sha256_hex(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}
