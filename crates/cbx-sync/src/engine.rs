//! Bidirectional client-side E2EE incremental synchronization coordinator ([`E2eeSyncCoordinator`]).
//!
//! Coordinates zero-trust repository bootstrap (`repo_meta.json` + encrypted `key_check.cxs`),
//! dual-channel peer node discovery (encrypted `manifest.cxs` + WebDAV `PROPFIND` over `nodes/`),
//! CAS blob deduplication & encryption (`blobs/<sha256>.cxb`), and causal HLC oplog batch push/pull.

use std::collections::BTreeSet;

use cbx_storage::{HistoryStore, SyncBatchEvent, collect_sync_batch_blob_hashes, sha256_hex};
use serde::{Deserialize, Serialize};

use crate::e2ee::{
    E2EE_REPO_SALT_LEN, E2eeMasterKey, generate_repo_salt, open_e2ee_payload, seal_e2ee_payload,
};
use crate::error::SyncError;
use crate::webdav::SyncTransport;

const REPO_PROTOCOL_VERSION: u32 = 1;
const REPO_META_PATH: &str = "repo_meta.json";
const KEY_CHECK_PATH: &str = "key_check.cxs";
const ROOT_MANIFEST_PATH: &str = "manifest.cxs";

const AAD_KEY_CHECK: &[u8] = b"meta:key_check";
const AAD_ROOT_MANIFEST: &[u8] = b"meta:manifest";
const KEY_CHECK_MAGIC: &str = "clipboardx-e2ee-key-check-v1";

const LOCAL_PUSHED_WATERMARK_KEY: &str = "sync_local_pushed_seq";
const LOCAL_REPO_SALT_WATERMARK_PREFIX: &str = "sync_repo_epoch:";
const EXPORT_BATCH_LIMIT: usize = 200;
const MAX_UNCOMPACTED_NODE_BATCHES: usize = 32;
const COMPACT_OLDEST_BATCH_COUNT: usize = 16;
const MAX_COMPACTED_BATCH_EVENTS: usize = 4_000;

/// Summary metrics emitted by a single bidirectional [`E2eeSyncCoordinator::sync_once`] cycle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncRunReport {
    pub pushed_events: usize,
    pub pulled_events: usize,
    pub pushed_blobs: usize,
    pub pulled_blobs: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RepoMeta {
    protocol_version: u32,
    repo_salt_hex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct KeyCheckPayload {
    magic: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct RootManifest {
    nodes: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct NodeBatchDescriptor {
    prev_seq: i64,
    max_seq: i64,
    rel_path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct NodeManifest {
    node_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device_name: Option<String>,
    latest_seq: i64,
    batches: Vec<NodeBatchDescriptor>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EncryptedBatchPayload {
    node_id: String,
    prev_seq: i64,
    max_seq: i64,
    created_at_ms: i64,
    events: Vec<SyncBatchEvent>,
}

/// Stateless orchestrator executing client-side E2EE push/pull synchronization against any
/// [`SyncTransport`].
pub struct E2eeSyncCoordinator;

impl E2eeSyncCoordinator {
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
        transport.ensure_dir("")?;
        transport.ensure_dir("batches")?;
        transport.ensure_dir("blobs")?;
        transport.ensure_dir("nodes")?;

        let (master_key, repo_salt_hex) = bootstrap_or_verify_repository(transport, passphrase)?;
        let repo_changed = check_and_record_repo_epoch(store, &repo_salt_hex)?;

        let local_node_id = store.local_sync_node_id()?;
        let (mut known_nodes, remote_manifest_nodes) =
            discover_known_nodes_with_manifest(transport, &master_key)?;
        let added_self = known_nodes.insert(local_node_id.clone());

        let normalized_device_name = device_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let mut local_manifest = load_node_manifest(transport, &master_key, &local_node_id)?
            .unwrap_or_else(|| NodeManifest {
                node_id: local_node_id.clone(),
                device_name: normalized_device_name.clone(),
                latest_seq: 0,
                batches: Vec::new(),
            });
        let mut node_manifest_dirty = false;
        if normalized_device_name.is_some() && local_manifest.device_name != normalized_device_name
        {
            local_manifest.device_name = normalized_device_name;
            node_manifest_dirty = true;
        }

        let mut report = SyncRunReport::default();

        // Reset local push watermark if the remote repository was freshly recreated.
        let mut last_pushed_seq = if repo_changed
            || (local_manifest.batches.is_empty() && local_manifest.latest_seq == 0)
        {
            store.set_sync_watermark(LOCAL_PUSHED_WATERMARK_KEY, 0)?;
            0
        } else {
            store.get_sync_watermark(LOCAL_PUSHED_WATERMARK_KEY)?
        };

        let mut uploaded_blobs_this_run = BTreeSet::new();
        let mut wrote_local_node_manifest = false;

        // Push stage: export and upload local incremental oplog batches (up to 200 rows per batch).
        loop {
            let (events, batch_max_seq) =
                store.export_sync_events_since(last_pushed_seq, EXPORT_BATCH_LIMIT)?;
            if events.is_empty() {
                if batch_max_seq > last_pushed_seq {
                    store.set_sync_watermark(LOCAL_PUSHED_WATERMARK_KEY, batch_max_seq)?;
                }
                break;
            }

            for blob_hash in collect_sync_batch_blob_hashes(&events) {
                if !is_valid_sha256_hex(&blob_hash) || uploaded_blobs_this_run.contains(&blob_hash)
                {
                    continue;
                }
                let blob_rel = format!("blobs/{blob_hash}.cxb");
                if !transport.exists(&blob_rel)? {
                    let plain_blob = store.blobs().get_bytes(&blob_hash)?;
                    let blob_aad = format!("blob:{blob_hash}");
                    let sealed_blob =
                        seal_e2ee_payload(&master_key, blob_aad.as_bytes(), &plain_blob)?;
                    transport.put_bytes(&blob_rel, &sealed_blob)?;
                    report.pushed_blobs += 1;
                }
                uploaded_blobs_this_run.insert(blob_hash);
            }

            let event_count = events.len();
            let batch_rel = format!("batches/{local_node_id}-{batch_max_seq}.cxs");
            let batch_aad = format!("batch:{local_node_id}:{batch_max_seq}");
            let batch_payload = EncryptedBatchPayload {
                node_id: local_node_id.clone(),
                prev_seq: last_pushed_seq,
                max_seq: batch_max_seq,
                created_at_ms: now_ms,
                events,
            };
            let batch_json = zeroize::Zeroizing::new(
                serde_json::to_vec(&batch_payload)
                    .map_err(|err| SyncError::Crypto(format!("serialize sync batch: {err}")))?,
            );
            let sealed_batch = seal_e2ee_payload(&master_key, batch_aad.as_bytes(), &batch_json)?;
            transport.put_bytes(&batch_rel, &sealed_batch)?;

            local_manifest.node_id.clone_from(&local_node_id);
            local_manifest.latest_seq = batch_max_seq;
            local_manifest
                .batches
                .retain(|b| b.max_seq != batch_max_seq);
            local_manifest.batches.push(NodeBatchDescriptor {
                prev_seq: last_pushed_seq,
                max_seq: batch_max_seq,
                rel_path: batch_rel,
            });
            local_manifest.batches.sort_by_key(|b| b.max_seq);
            let _ = compact_local_batches_if_needed(
                transport,
                &master_key,
                &local_node_id,
                &mut local_manifest,
                now_ms,
            );
            save_node_manifest(transport, &master_key, &local_manifest)?;
            wrote_local_node_manifest = true;
            node_manifest_dirty = false;

            store.set_sync_watermark(LOCAL_PUSHED_WATERMARK_KEY, batch_max_seq)?;
            report.pushed_events += event_count;
            last_pushed_seq = batch_max_seq;
        }

        if (added_self && !wrote_local_node_manifest && local_manifest.batches.is_empty())
            || node_manifest_dirty
        {
            save_node_manifest(transport, &master_key, &local_manifest)?;
        }
        // Only write `manifest.cxs` when node membership actually changed (or the root manifest
        // is missing), preventing unconditional overwrites from racing with concurrent peers.
        if remote_manifest_nodes.as_ref() != Some(&known_nodes) {
            if let Ok((fresh_nodes, _)) = discover_known_nodes_with_manifest(transport, &master_key)
            {
                known_nodes.extend(fresh_nodes);
            }
            known_nodes.insert(local_node_id.clone());
            save_root_manifest(transport, &master_key, &known_nodes)?;
        }

        // Pull stage: fetch unseen batches from all peer nodes in causal HLC order.
        for peer_node_id in &known_nodes {
            if peer_node_id == &local_node_id || !is_safe_node_id(peer_node_id) {
                continue;
            }
            let wm_key = format!("sync_remote_seq:{peer_node_id}");
            let done_seq = if repo_changed {
                store.set_sync_watermark(&wm_key, 0)?;
                0
            } else {
                store.get_sync_watermark(&wm_key)?
            };

            let Some(mut peer_manifest) = load_node_manifest(transport, &master_key, peer_node_id)?
            else {
                continue;
            };
            peer_manifest.batches.sort_by_key(|b| b.max_seq);

            for desc in peer_manifest.batches {
                if desc.max_seq <= done_seq {
                    continue;
                }
                let raw_batch = transport.get_optional(&desc.rel_path)?.ok_or_else(|| {
                    SyncError::Transport(format!(
                        "referenced peer sync batch missing at {}",
                        desc.rel_path
                    ))
                })?;
                let expected_aad = format!("batch:{peer_node_id}:{}", desc.max_seq);
                let batch_plain = zeroize::Zeroizing::new(open_e2ee_payload(
                    &master_key,
                    expected_aad.as_bytes(),
                    &raw_batch,
                )?);
                let mut batch: EncryptedBatchPayload = serde_json::from_slice(&batch_plain)
                    .map_err(|err| {
                        SyncError::Crypto(format!("corrupt decrypted sync batch JSON: {err}"))
                    })?;

                if batch.node_id != *peer_node_id || batch.max_seq != desc.max_seq {
                    return Err(SyncError::AuthenticationFailed(
                        "decrypted sync batch metadata does not match envelope identity".to_owned(),
                    ));
                }

                // Fetch and content-verify all referenced CAS blobs missing locally before
                // mutating SQLite rows.
                for blob_hash in collect_sync_batch_blob_hashes(&batch.events) {
                    if !is_valid_sha256_hex(&blob_hash) {
                        return Err(SyncError::Crypto(format!(
                            "malformed remote blob SHA-256 hash {blob_hash:?}"
                        )));
                    }
                    if store.blobs().get_bytes(&blob_hash).is_ok() {
                        continue;
                    }
                    let blob_rel = format!("blobs/{blob_hash}.cxb");
                    let sealed_blob = transport.get_optional(&blob_rel)?.ok_or_else(|| {
                        SyncError::Transport(format!("missing remote CAS blob {blob_rel}"))
                    })?;
                    let blob_aad = format!("blob:{blob_hash}");
                    let plain_blob = zeroize::Zeroizing::new(open_e2ee_payload(
                        &master_key,
                        blob_aad.as_bytes(),
                        &sealed_blob,
                    )?);
                    let actual_hash = sha256_hex(&plain_blob);
                    if actual_hash != blob_hash {
                        return Err(SyncError::AuthenticationFailed(format!(
                            "decrypted blob digest mismatch: expected {blob_hash}, got {actual_hash}"
                        )));
                    }
                    store.blobs().put_bytes(&plain_blob)?;
                    report.pulled_blobs += 1;
                }

                batch.events.sort_by(|a, b| a.hlc_clock.cmp(&b.hlc_clock));
                for ev in &batch.events {
                    if store.apply_remote_sync_event(ev, now_ms)? {
                        report.pulled_events += 1;
                    }
                }

                store.set_sync_watermark(&wm_key, desc.max_seq)?;
            }
        }

        Ok(report)
    }
}

fn bootstrap_or_verify_repository(
    transport: &dyn SyncTransport,
    passphrase: &[u8],
) -> Result<(E2eeMasterKey, String), SyncError> {
    if let Some(meta_bytes) = transport.get_optional(REPO_META_PATH)? {
        return verify_existing_repository_meta(transport, passphrase, &meta_bytes);
    }

    let salt = generate_repo_salt();
    let salt_hex = hex::encode(salt);
    let master_key = E2eeMasterKey::derive(passphrase, &salt)?;
    let meta = RepoMeta {
        protocol_version: REPO_PROTOCOL_VERSION,
        repo_salt_hex: salt_hex.clone(),
    };
    let meta_json = serde_json::to_vec_pretty(&meta)
        .map_err(|err| SyncError::Crypto(format!("serialize repo_meta.json: {err}")))?;

    // Claim `repo_meta.json` atomically (`If-None-Match: *`) before writing `key_check.cxs`
    // so two devices initializing an empty repository simultaneously converge on the winner's salt.
    if transport.put_bytes_if_absent(REPO_META_PATH, &meta_json)? {
        write_key_check(transport, &master_key)?;
        return Ok((master_key, salt_hex));
    }

    let winner_meta = transport.get_optional(REPO_META_PATH)?.ok_or_else(|| {
        SyncError::Transport(
            "repo_meta.json disappeared after conditional bootstrap conflict".to_owned(),
        )
    })?;
    verify_existing_repository_meta(transport, passphrase, &winner_meta)
}

fn verify_existing_repository_meta(
    transport: &dyn SyncTransport,
    passphrase: &[u8],
    meta_bytes: &[u8],
) -> Result<(E2eeMasterKey, String), SyncError> {
    let meta: RepoMeta = serde_json::from_slice(meta_bytes).map_err(|err| {
        SyncError::InvalidConfig(format!("malformed remote repo_meta.json: {err}"))
    })?;
    if meta.protocol_version != REPO_PROTOCOL_VERSION {
        return Err(SyncError::InvalidConfig(format!(
            "unsupported remote sync repository version {}",
            meta.protocol_version
        )));
    }
    let salt_vec = hex::decode(meta.repo_salt_hex.trim()).map_err(|err| {
        SyncError::InvalidConfig(format!("invalid repo_salt_hex in repo_meta.json: {err}"))
    })?;
    if salt_vec.len() != E2EE_REPO_SALT_LEN {
        return Err(SyncError::InvalidConfig(
            "repo_salt_hex must decode to 16 bytes".to_owned(),
        ));
    }
    let mut salt = [0u8; E2EE_REPO_SALT_LEN];
    salt.copy_from_slice(&salt_vec);

    let master_key = E2eeMasterKey::derive(passphrase, &salt)?;
    if let Some(check_bytes) = transport.get_optional(KEY_CHECK_PATH)? {
        let plain = open_e2ee_payload(&master_key, AAD_KEY_CHECK, &check_bytes).map_err(|_| {
            SyncError::InvalidPassphrase(
                "E2EE passphrase does not match remote repository key_check.cxs".to_owned(),
            )
        })?;
        let parsed: KeyCheckPayload = serde_json::from_slice(&plain).map_err(|_| {
            SyncError::InvalidPassphrase("corrupt key_check.cxs payload".to_owned())
        })?;
        if parsed.magic != KEY_CHECK_MAGIC {
            return Err(SyncError::InvalidPassphrase(
                "unexpected key_check.cxs verifier magic".to_owned(),
            ));
        }
    } else {
        write_key_check(transport, &master_key)?;
    }

    Ok((master_key, hex::encode(salt)))
}

fn write_key_check(
    transport: &dyn SyncTransport,
    master_key: &E2eeMasterKey,
) -> Result<(), SyncError> {
    let verifier = KeyCheckPayload {
        magic: KEY_CHECK_MAGIC.to_owned(),
    };
    let plain = serde_json::to_vec(&verifier)
        .map_err(|err| SyncError::Crypto(format!("serialize key_check: {err}")))?;
    let sealed = seal_e2ee_payload(master_key, AAD_KEY_CHECK, &plain)?;
    transport.put_bytes(KEY_CHECK_PATH, &sealed)
}

/// Tracks a deterministic integer fingerprint of `repo_salt_hex` inside `schema_meta` so switching
/// to a wiped or brand-new remote repository cleanly resets stale watermarks.
fn check_and_record_repo_epoch(
    store: &HistoryStore,
    repo_salt_hex: &str,
) -> Result<bool, SyncError> {
    let epoch_num = i64::from_str_radix(&repo_salt_hex[..12.min(repo_salt_hex.len())], 16)
        .unwrap_or(1)
        .max(1);
    let key = format!("{LOCAL_REPO_SALT_WATERMARK_PREFIX}current");
    let prev = store.get_sync_watermark(&key)?;
    if prev == epoch_num {
        return Ok(false);
    }
    store.set_sync_watermark(&key, epoch_num)?;
    Ok(prev != 0)
}

fn discover_known_nodes_with_manifest(
    transport: &dyn SyncTransport,
    master_key: &E2eeMasterKey,
) -> Result<(BTreeSet<String>, Option<BTreeSet<String>>), SyncError> {
    let mut nodes = BTreeSet::new();
    let mut manifest_nodes = None;

    if let Some(sealed_root) = transport.get_optional(ROOT_MANIFEST_PATH)? {
        let plain = open_e2ee_payload(master_key, AAD_ROOT_MANIFEST, &sealed_root)?;
        let root: RootManifest = serde_json::from_slice(&plain)
            .map_err(|err| SyncError::Crypto(format!("corrupt manifest.cxs: {err}")))?;
        let mut from_manifest = BTreeSet::new();
        for n in root.nodes {
            if is_safe_node_id(&n) {
                nodes.insert(n.clone());
                from_manifest.insert(n);
            }
        }
        manifest_nodes = Some(from_manifest);
    }

    if let Ok(propfind_files) = transport.list_dir_files("nodes") {
        for file_name in propfind_files {
            if let Some(stem) = file_name.strip_suffix(".cxs")
                && is_safe_node_id(stem)
            {
                nodes.insert(stem.to_owned());
            }
        }
    }

    Ok((nodes, manifest_nodes))
}

/// Compacts the oldest `COMPACT_OLDEST_BATCH_COUNT` entries of `local_manifest.batches` into a
/// single deduplicated batch file whenever the batch list exceeds `MAX_UNCOMPACTED_NODE_BATCHES`,
/// keeping node manifest size bounded while preserving idempotent `max_seq` watermarks for peers.
fn compact_local_batches_if_needed(
    transport: &dyn SyncTransport,
    master_key: &E2eeMasterKey,
    local_node_id: &str,
    local_manifest: &mut NodeManifest,
    now_ms: i64,
) -> Result<bool, SyncError> {
    if local_manifest.batches.len() <= MAX_UNCOMPACTED_NODE_BATCHES {
        return Ok(false);
    }

    let merge_count = COMPACT_OLDEST_BATCH_COUNT.min(local_manifest.batches.len());
    if merge_count < 2 {
        return Ok(false);
    }

    let prefix = &local_manifest.batches[..merge_count];
    let first_prev = prefix[0].prev_seq;
    let last_max = prefix[merge_count - 1].max_seq;

    let mut latest_clip_by_uuid: std::collections::BTreeMap<String, SyncBatchEvent> =
        std::collections::BTreeMap::new();
    let mut group_ops: Vec<SyncBatchEvent> = Vec::new();
    let mut seen_group_uuids: BTreeSet<String> = BTreeSet::new();

    for desc in prefix {
        let Some(raw) = transport.get_optional(&desc.rel_path)? else {
            return Ok(false);
        };
        let aad = format!("batch:{local_node_id}:{}", desc.max_seq);
        let plain = zeroize::Zeroizing::new(open_e2ee_payload(master_key, aad.as_bytes(), &raw)?);
        let batch: EncryptedBatchPayload = serde_json::from_slice(&plain).map_err(|err| {
            SyncError::Crypto(format!("corrupt local sync batch during compaction: {err}"))
        })?;
        for ev in batch.events {
            if ev.group_op.is_some() {
                if seen_group_uuids.insert(ev.sync_uuid.clone()) {
                    group_ops.push(ev);
                }
            } else {
                match latest_clip_by_uuid.get(&ev.sync_uuid) {
                    Some(existing) if existing.hlc_clock >= ev.hlc_clock => {}
                    _ => {
                        latest_clip_by_uuid.insert(ev.sync_uuid.clone(), ev);
                    }
                }
            }
        }
        if latest_clip_by_uuid.len().saturating_add(group_ops.len()) > MAX_COMPACTED_BATCH_EVENTS {
            return Ok(false);
        }
    }

    let mut merged_events: Vec<SyncBatchEvent> =
        latest_clip_by_uuid.into_values().chain(group_ops).collect();
    merged_events.sort_by(|a, b| a.hlc_clock.cmp(&b.hlc_clock));

    let compacted_rel = format!("batches/{local_node_id}-{last_max}.cxs");
    let compacted_aad = format!("batch:{local_node_id}:{last_max}");
    let compacted_payload = EncryptedBatchPayload {
        node_id: local_node_id.to_owned(),
        prev_seq: first_prev,
        max_seq: last_max,
        created_at_ms: now_ms,
        events: merged_events,
    };
    let compacted_json = zeroize::Zeroizing::new(
        serde_json::to_vec(&compacted_payload)
            .map_err(|err| SyncError::Crypto(format!("serialize compacted sync batch: {err}")))?,
    );
    let sealed = seal_e2ee_payload(master_key, compacted_aad.as_bytes(), &compacted_json)?;
    transport.put_bytes(&compacted_rel, &sealed)?;

    local_manifest.batches.drain(..merge_count);
    local_manifest.batches.insert(
        0,
        NodeBatchDescriptor {
            prev_seq: first_prev,
            max_seq: last_max,
            rel_path: compacted_rel,
        },
    );
    Ok(true)
}

fn save_root_manifest(
    transport: &dyn SyncTransport,
    master_key: &E2eeMasterKey,
    nodes: &BTreeSet<String>,
) -> Result<(), SyncError> {
    let root = RootManifest {
        nodes: nodes.clone(),
    };
    let plain = serde_json::to_vec(&root)
        .map_err(|err| SyncError::Crypto(format!("serialize manifest.cxs: {err}")))?;
    let sealed = seal_e2ee_payload(master_key, AAD_ROOT_MANIFEST, &plain)?;
    transport.put_bytes(ROOT_MANIFEST_PATH, &sealed)
}

fn load_node_manifest(
    transport: &dyn SyncTransport,
    master_key: &E2eeMasterKey,
    node_id: &str,
) -> Result<Option<NodeManifest>, SyncError> {
    let rel = format!("nodes/{node_id}.cxs");
    let Some(sealed) = transport.get_optional(&rel)? else {
        return Ok(None);
    };
    let aad = format!("node:{node_id}");
    let plain = open_e2ee_payload(master_key, aad.as_bytes(), &sealed)?;
    let manifest: NodeManifest = serde_json::from_slice(&plain)
        .map_err(|err| SyncError::Crypto(format!("corrupt node manifest {rel}: {err}")))?;
    Ok(Some(manifest))
}

fn save_node_manifest(
    transport: &dyn SyncTransport,
    master_key: &E2eeMasterKey,
    manifest: &NodeManifest,
) -> Result<(), SyncError> {
    let rel = format!("nodes/{}.cxs", manifest.node_id);
    let aad = format!("node:{}", manifest.node_id);
    let plain = serde_json::to_vec(manifest)
        .map_err(|err| SyncError::Crypto(format!("serialize node manifest {rel}: {err}")))?;
    let sealed = seal_e2ee_payload(master_key, aad.as_bytes(), &plain)?;
    transport.put_bytes(&rel, &sealed)
}

fn is_safe_node_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn is_valid_sha256_hex(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}
