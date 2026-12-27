//! Repository bootstrap, verification and key-check helpers for the E2EE sync coordinator.
//!
//! Moved verbatim from `sync/engine.rs`; behavior is unchanged.

use std::collections::BTreeSet;

use cbx_storage::SyncBatchEvent;

use crate::e2ee::{
    E2EE_REPO_SALT_LEN, E2eeMasterKey, generate_repo_salt, open_e2ee_payload, seal_e2ee_payload,
};
use crate::error::SyncError;
use crate::webdav::SyncTransport;
use crate::webdav_body::{
    MAX_WEBDAV_MANIFEST_BYTES, MAX_WEBDAV_OBJECT_BYTES, MAX_WEBDAV_REPO_METADATA_BYTES,
};

use super::{
    AAD_KEY_CHECK, AAD_ROOT_MANIFEST, COMPACT_OLDEST_BATCH_COUNT, EncryptedBatchPayload,
    KEY_CHECK_MAGIC, KEY_CHECK_PATH, KeyCheckPayload, MAX_COMPACTED_BATCH_EVENTS,
    MAX_UNCOMPACTED_NODE_BATCHES, NodeBatchDescriptor, NodeManifest, REPO_META_PATH,
    REPO_PROTOCOL_VERSION, ROOT_MANIFEST_PATH, RepoMeta, RootManifest, is_safe_node_id,
    put_with_dir_fallback,
};

pub(crate) fn bootstrap_or_verify_repository(
    transport: &dyn SyncTransport,
    passphrase: &[u8],
) -> Result<(E2eeMasterKey, String), SyncError> {
    if let Some(meta_bytes) =
        transport.get_optional_bounded(REPO_META_PATH, MAX_WEBDAV_REPO_METADATA_BYTES)?
    {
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

    let winner_meta = transport
        .get_optional_bounded(REPO_META_PATH, MAX_WEBDAV_REPO_METADATA_BYTES)?
        .ok_or_else(|| {
            SyncError::Transport(
                "repo_meta.json disappeared after conditional bootstrap conflict".to_owned(),
            )
        })?;
    verify_existing_repository_meta(transport, passphrase, &winner_meta)
}

pub(super) fn verify_existing_repository_meta(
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

    let master_key = E2eeMasterKey::derive_legacy(passphrase, &salt)?;
    if let Some(check_bytes) =
        transport.get_optional_bounded(KEY_CHECK_PATH, MAX_WEBDAV_REPO_METADATA_BYTES)?
    {
        verify_key_check_bytes(&master_key, &check_bytes)?;
    } else {
        // `repo_meta.json` exists but `key_check.cxs` is missing (e.g. crash between the two
        // bootstrap writes, or the server lost the file). Never bind the verifier to an
        // unverified passphrase: first prove knowledge of the key by opening an existing
        // encrypted repository object, then publish the verifier create-if-absent so two
        // devices racing to repair it converge on the first valid writer.
        verify_key_against_existing_repository_objects(transport, &master_key)?;
        let sealed = seal_key_check(&master_key)?;
        if !transport.put_bytes_if_absent(KEY_CHECK_PATH, &sealed)? {
            let winner = transport
                .get_optional_bounded(KEY_CHECK_PATH, MAX_WEBDAV_REPO_METADATA_BYTES)?
                .ok_or_else(|| {
                    SyncError::Transport(
                        "key_check.cxs disappeared after conditional repair conflict".to_owned(),
                    )
                })?;
            verify_key_check_bytes(&master_key, &winner)?;
        }
    }

    Ok((master_key, hex::encode(salt)))
}

pub(super) fn verify_key_check_bytes(
    master_key: &E2eeMasterKey,
    check_bytes: &[u8],
) -> Result<(), SyncError> {
    let plain = open_e2ee_payload(master_key, AAD_KEY_CHECK, check_bytes).map_err(|_| {
        SyncError::InvalidPassphrase(
            "E2EE passphrase does not match remote repository key_check.cxs".to_owned(),
        )
    })?;
    let parsed: KeyCheckPayload = serde_json::from_slice(&plain)
        .map_err(|_| SyncError::InvalidPassphrase("corrupt key_check.cxs payload".to_owned()))?;
    if parsed.magic != KEY_CHECK_MAGIC {
        return Err(SyncError::InvalidPassphrase(
            "unexpected key_check.cxs verifier magic".to_owned(),
        ));
    }
    Ok(())
}

/// Proves `master_key` matches an existing repository by authenticating at least one encrypted
/// object that already exists remotely (root manifest, a node manifest, or a batch). If no such
/// object exists, there is nothing to prove knowledge against and repair is refused.
pub(super) fn verify_key_against_existing_repository_objects(
    transport: &dyn SyncTransport,
    master_key: &E2eeMasterKey,
) -> Result<(), SyncError> {
    if let Some(sealed_root) =
        transport.get_optional_bounded(ROOT_MANIFEST_PATH, MAX_WEBDAV_MANIFEST_BYTES)?
    {
        return open_e2ee_payload(master_key, AAD_ROOT_MANIFEST, &sealed_root)
            .map(|_| ())
            .map_err(|_| {
                SyncError::InvalidPassphrase(
                    "E2EE passphrase does not match the existing remote repository (manifest.cxs)"
                        .to_owned(),
                )
            });
    }
    for file in transport.list_dir_files("nodes")?.into_iter().take(8) {
        let Some(node_id) = file.strip_suffix(".cxs") else {
            continue;
        };
        let rel = format!("nodes/{node_id}.cxs");
        if let Some(sealed) = transport.get_optional_bounded(&rel, MAX_WEBDAV_MANIFEST_BYTES)? {
            let aad = format!("node:{node_id}");
            return open_e2ee_payload(master_key, aad.as_bytes(), &sealed)
                .map(|_| ())
                .map_err(|_| {
                    SyncError::InvalidPassphrase(
                        "E2EE passphrase does not match the existing remote repository (node manifest)"
                            .to_owned(),
                    )
                });
        }
    }
    Err(SyncError::InvalidPassphrase(
        "cannot verify E2EE passphrase: key_check.cxs is missing and no existing encrypted repository object is available to authenticate against"
            .to_owned(),
    ))
}

pub(super) fn seal_key_check(master_key: &E2eeMasterKey) -> Result<Vec<u8>, SyncError> {
    let verifier = KeyCheckPayload {
        magic: KEY_CHECK_MAGIC.to_owned(),
    };
    let plain = serde_json::to_vec(&verifier)
        .map_err(|err| SyncError::Crypto(format!("serialize key_check: {err}")))?;
    seal_e2ee_payload(master_key, AAD_KEY_CHECK, &plain)
}

pub(super) fn write_key_check(
    transport: &dyn SyncTransport,
    master_key: &E2eeMasterKey,
) -> Result<(), SyncError> {
    let sealed = seal_key_check(master_key)?;
    transport.put_bytes(KEY_CHECK_PATH, &sealed)
}

/// Derives a deterministic non-zero integer fingerprint from `repo_salt_hex` so switching to a
/// wiped or brand-new remote repository cleanly resets stale watermarks.
pub(super) fn compute_repo_epoch(repo_salt_hex: &str) -> i64 {
    i64::from_str_radix(&repo_salt_hex[..12.min(repo_salt_hex.len())], 16)
        .unwrap_or(1)
        .max(1)
}

pub(super) fn discover_known_nodes_from_root_manifest(
    transport: &dyn SyncTransport,
    master_key: &E2eeMasterKey,
) -> Result<(BTreeSet<String>, Option<BTreeSet<String>>), SyncError> {
    let mut nodes = BTreeSet::new();
    let mut manifest_nodes = None;

    if let Some(sealed_root) =
        transport.get_optional_bounded(ROOT_MANIFEST_PATH, MAX_WEBDAV_MANIFEST_BYTES)?
    {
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

    Ok((nodes, manifest_nodes))
}

/// Compacts the oldest `COMPACT_OLDEST_BATCH_COUNT` entries of `local_manifest.batches` into a
/// single deduplicated batch file whenever the batch list exceeds `MAX_UNCOMPACTED_NODE_BATCHES`,
/// keeping node manifest size bounded while preserving idempotent `max_seq` watermarks for peers.
pub(super) fn compact_local_batches_if_needed(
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
        let Some(raw) = transport.get_optional_bounded(&desc.rel_path, MAX_WEBDAV_OBJECT_BYTES)?
        else {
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

pub(super) fn save_root_manifest_cached(
    transport: &dyn SyncTransport,
    master_key: &E2eeMasterKey,
    nodes: &BTreeSet<String>,
    dirs_ensured: &mut bool,
) -> Result<(), SyncError> {
    let root = RootManifest {
        nodes: nodes.clone(),
    };
    let plain = serde_json::to_vec(&root)
        .map_err(|err| SyncError::Crypto(format!("serialize manifest.cxs: {err}")))?;
    let sealed = seal_e2ee_payload(master_key, AAD_ROOT_MANIFEST, &plain)?;
    put_with_dir_fallback(transport, ROOT_MANIFEST_PATH, &sealed, dirs_ensured)
}

pub(super) fn load_node_manifest(
    transport: &dyn SyncTransport,
    master_key: &E2eeMasterKey,
    node_id: &str,
) -> Result<Option<NodeManifest>, SyncError> {
    let rel = format!("nodes/{node_id}.cxs");
    let Some(sealed) = transport.get_optional_bounded(&rel, MAX_WEBDAV_MANIFEST_BYTES)? else {
        return Ok(None);
    };
    let aad = format!("node:{node_id}");
    let plain = open_e2ee_payload(master_key, aad.as_bytes(), &sealed)?;
    let manifest: NodeManifest = serde_json::from_slice(&plain)
        .map_err(|err| SyncError::Crypto(format!("corrupt node manifest {rel}: {err}")))?;
    Ok(Some(manifest))
}

pub(super) fn save_node_manifest_cached(
    transport: &dyn SyncTransport,
    master_key: &E2eeMasterKey,
    manifest: &NodeManifest,
    dirs_ensured: &mut bool,
) -> Result<(), SyncError> {
    let rel = format!("nodes/{}.cxs", manifest.node_id);
    let aad = format!("node:{}", manifest.node_id);
    let plain = serde_json::to_vec(manifest)
        .map_err(|err| SyncError::Crypto(format!("serialize node manifest {rel}: {err}")))?;
    let sealed = seal_e2ee_payload(master_key, aad.as_bytes(), &plain)?;
    put_with_dir_fallback(transport, &rel, &sealed, dirs_ensured)
}
