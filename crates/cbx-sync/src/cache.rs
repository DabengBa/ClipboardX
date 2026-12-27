//! Lightweight cross-process WebDAV sync metadata cache (`webdav_sync_cache.json`) and
//! RAII cross-process lock (`webdav_sync.lock`) eliminating redundant `MKCOL`, `GET`, and
//! `Argon2id` work across steady-state in-app and `--sync-webdav-once` runs.
//!
//! Never persists plaintext clipboard contents, WebDAV passwords, or E2EE passphrases.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use cbx_storage::CachedDerivedSyncKey;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::e2ee::E2eeMasterKey;
use crate::error::SyncError;

/// Filename inside `data_dir` storing endpoint-scoped non-sensitive WebDAV sync cache metadata.
pub const WEBDAV_SYNC_CACHE_FILENAME: &str = "webdav_sync_cache.json";

/// Filename inside `data_dir` providing exclusive cross-process WebDAV synchronization locking.
pub const WEBDAV_SYNC_LOCK_FILENAME: &str = "webdav_sync.lock";

const CACHE_SCHEMA_VERSION: u32 = 1;
const LOCK_POLL_STEP: Duration = Duration::from_millis(25);

/// Cached remote HTTP/WebDAV fingerprint for a single `nodes/<peer>.cxs` manifest object.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedNodeFingerprint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_length: Option<u64>,
}

impl CachedNodeFingerprint {
    /// Returns `true` when at least one RFC 9110 §8.8 HTTP validator (`ETag` or `Last-Modified`)
    /// is populated. `Content-Length` alone is never a change validator because distinct encrypted
    /// manifests may share the exact same byte length.
    pub fn has_any_signal(&self) -> bool {
        self.etag.is_some() || self.last_modified.is_some()
    }

    /// Returns `true` only when both fingerprints carry an RFC 9110 validator (`ETag` or
    /// `Last-Modified`) and every present field matches without contradiction.
    pub fn matches(&self, other: &Self) -> bool {
        if !self.has_any_signal() || !other.has_any_signal() {
            return false;
        }
        if let (Some(a), Some(b)) = (&self.etag, &other.etag) {
            if a != b {
                return false;
            }
            if let (Some(len_a), Some(len_b)) = (self.content_length, other.content_length)
                && len_a != len_b
            {
                return false;
            }
            return true;
        }
        self.etag.is_none()
            && other.etag.is_none()
            && self.last_modified.is_some()
            && self.last_modified == other.last_modified
            && self.content_length == other.content_length
    }
}

/// Cached local node batch descriptor persisted so steady-state `PushOnly` cycles avoid
/// re-downloading `nodes/<local>.cxs` on every clipboard copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedNodeBatchDescriptor {
    pub prev_seq: i64,
    pub max_seq: i64,
    pub rel_path: String,
}

/// Non-sensitive endpoint-bound sync cache persisted in `<data_dir>/webdav_sync_cache.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedSyncCache {
    #[serde(default = "default_cache_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub scope_hash: String,
    #[serde(default)]
    pub dirs_ensured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_salt_hex: Option<String>,
    #[serde(default)]
    pub repo_epoch: i64,
    #[serde(default)]
    pub key_check_verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_device_name: Option<String>,
    #[serde(default)]
    pub local_latest_seq: i64,
    #[serde(default)]
    pub local_manifest_loaded: bool,
    #[serde(default)]
    pub local_batches: Vec<CachedNodeBatchDescriptor>,
    #[serde(default)]
    pub known_nodes: BTreeSet<String>,
    #[serde(default)]
    pub root_manifest_synced: bool,
    #[serde(default)]
    pub node_fingerprints: BTreeMap<String, CachedNodeFingerprint>,
}

const fn default_cache_version() -> u32 {
    CACHE_SCHEMA_VERSION
}

impl PersistedSyncCache {
    /// Creates an empty cache bound to `scope_hash`.
    pub fn new_for_scope(scope_hash: impl Into<String>) -> Self {
        Self {
            schema_version: CACHE_SCHEMA_VERSION,
            scope_hash: scope_hash.into(),
            ..Self::default()
        }
    }

    /// Resets all remote assumptions while preserving `scope_hash`.
    pub fn reset(&mut self) {
        let scope = std::mem::take(&mut self.scope_hash);
        *self = Self::new_for_scope(scope);
    }

    /// Promotes Stage-2 candidate peer manifest fingerprints into the confirmed cache strictly
    /// after Stage-3 local SQLite commit and watermark persistence succeeded for each peer.
    ///
    /// Peers present in `failed_peers` are explicitly evicted so the next synchronization cycle
    /// re-fetches and applies their remaining unconfirmed suffix.
    pub fn apply_confirmed_peer_fingerprints(
        &mut self,
        committed_repo_epoch: i64,
        candidates: BTreeMap<String, Option<CachedNodeFingerprint>>,
        failed_peers: &BTreeSet<String>,
    ) {
        if self.repo_epoch != 0 && self.repo_epoch != committed_repo_epoch {
            self.node_fingerprints.clear();
        }
        self.repo_epoch = committed_repo_epoch;
        for (peer_node_id, candidate) in candidates {
            if failed_peers.contains(&peer_node_id) {
                self.node_fingerprints.remove(&peer_node_id);
                continue;
            }
            match candidate {
                Some(fp) if fp.has_any_signal() => {
                    self.node_fingerprints.insert(peer_node_id, fp);
                }
                Some(_) | None => {
                    self.node_fingerprints.remove(&peer_node_id);
                }
            }
        }
        for failed_peer in failed_peers {
            self.node_fingerprints.remove(failed_peer);
        }
    }
}

/// In-memory verified E2EE master key session paired with passphrase fingerprint and repo salt.
#[derive(Clone)]
pub struct CachedKeySession {
    pub passphrase_sha256_hex: String,
    pub repo_salt_hex: String,
    pub repo_epoch: i64,
    pub master_key: E2eeMasterKey,
    pub key_check_verified: bool,
}

/// Combined runtime cache holding non-sensitive persisted remote metadata plus an optional
/// zeroizing in-memory [`E2eeMasterKey`] session for zero-Argon2id steady-state cycles.
#[derive(Clone, Default)]
pub struct SyncRuntimeCache {
    pub persisted: PersistedSyncCache,
    pub key_session: Option<CachedKeySession>,
    pub derived_key_updated: bool,
    pub(crate) root_registration_checked: bool,
}

impl SyncRuntimeCache {
    /// Initializes a runtime cache scoped to the endpoint, account and collection.
    pub fn for_scope(scope_hash: impl Into<String>) -> Self {
        Self {
            persisted: PersistedSyncCache::new_for_scope(scope_hash),
            key_session: None,
            derived_key_updated: false,
            root_registration_checked: false,
        }
    }

    /// Rehydrates a runtime cache from disk metadata and an optional sealed keyring derived key.
    pub fn from_persisted(
        mut persisted: PersistedSyncCache,
        scope_hash: &str,
        seeded_key: Option<&CachedDerivedSyncKey>,
    ) -> Self {
        if persisted.schema_version != CACHE_SCHEMA_VERSION || persisted.scope_hash != scope_hash {
            persisted = PersistedSyncCache::new_for_scope(scope_hash);
        }
        let mut cache = Self {
            persisted,
            key_session: None,
            derived_key_updated: false,
            root_registration_checked: false,
        };
        if let Some(seed) = seeded_key {
            cache.seed_derived_key(seed);
        }
        cache
    }

    /// Seeds the in-memory key session from a sealed keyring [`CachedDerivedSyncKey`] if its
    /// repository salt matches the persisted cache and `key_check_verified` is set.
    pub fn seed_derived_key(&mut self, seed: &CachedDerivedSyncKey) {
        if !self.persisted.key_check_verified {
            return;
        }
        if self.persisted.repo_salt_hex.as_deref() != Some(seed.repo_salt_hex.as_str()) {
            return;
        }
        self.key_session = Some(CachedKeySession {
            passphrase_sha256_hex: seed.passphrase_sha256_hex.clone(),
            repo_salt_hex: seed.repo_salt_hex.clone(),
            repo_epoch: self.persisted.repo_epoch,
            master_key: E2eeMasterKey::from_raw_key(*seed.aead_key),
            key_check_verified: true,
        });
    }

    /// Exports the verified derived key when ready to be sealed inside [`cbx_storage::OsSecretStore`].
    pub fn export_derived_key(&self) -> Option<CachedDerivedSyncKey> {
        let session = self.key_session.as_ref()?;
        if !session.key_check_verified {
            return None;
        }
        Some(CachedDerivedSyncKey {
            passphrase_sha256_hex: session.passphrase_sha256_hex.clone(),
            repo_salt_hex: session.repo_salt_hex.clone(),
            aead_key: session.master_key.to_raw_key(),
        })
    }

    /// Returns the verified cached [`E2eeMasterKey`] if `passphrase` matches the cached session.
    pub fn matching_verified_key(&self, passphrase: &[u8]) -> Option<(&E2eeMasterKey, &str, i64)> {
        let session = self.key_session.as_ref()?;
        if !session.key_check_verified || !self.persisted.key_check_verified {
            return None;
        }
        if self.persisted.repo_salt_hex.as_deref() != Some(session.repo_salt_hex.as_str()) {
            return None;
        }
        let fp = E2eeMasterKey::passphrase_fingerprint_hex(passphrase);
        if session.passphrase_sha256_hex != fp {
            return None;
        }
        Some((
            &session.master_key,
            session.repo_salt_hex.as_str(),
            session.repo_epoch,
        ))
    }

    /// Records a newly verified `(master_key, repo_salt_hex, repo_epoch)` into both memory and
    /// persisted non-sensitive metadata.
    pub fn record_verified_key(
        &mut self,
        passphrase: &[u8],
        repo_salt_hex: String,
        repo_epoch: i64,
        master_key: E2eeMasterKey,
    ) {
        let fp = E2eeMasterKey::passphrase_fingerprint_hex(passphrase);
        let changed = self
            .key_session
            .as_ref()
            .is_none_or(|s| s.passphrase_sha256_hex != fp || s.repo_salt_hex != repo_salt_hex);
        self.persisted.repo_salt_hex = Some(repo_salt_hex.clone());
        self.persisted.repo_epoch = repo_epoch;
        self.persisted.key_check_verified = true;
        self.key_session = Some(CachedKeySession {
            passphrase_sha256_hex: fp,
            repo_salt_hex,
            repo_epoch,
            master_key,
            key_check_verified: true,
        });
        if changed {
            self.derived_key_updated = true;
        }
    }

    /// Invalidates cached key, directory, and manifest assumptions so the next step falls back to
    /// full `MKCOL` + `repo_meta.json` + `Argon2id` + `key_check.cxs` verification.
    pub fn invalidate_for_reverify(&mut self) {
        self.root_registration_checked = false;
        self.key_session = None;
        self.persisted.reset();
        self.derived_key_updated = false;
    }
}

/// Computes a deterministic scope for the endpoint, account and collection.
pub fn compute_sync_scope_hash(endpoint_url: &str, account: &str, remote_dir: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(endpoint_url.trim().trim_end_matches('/').as_bytes());
    hasher.update([0u8]);
    hasher.update(account.as_bytes());
    hasher.update([0u8]);
    hasher.update(remote_dir.trim().trim_matches('/').as_bytes());
    hex::encode(hasher.finalize())
}

/// Resolves `<data_dir>/webdav_sync_cache.json`.
pub fn webdav_sync_cache_path(data_dir: &Path) -> PathBuf {
    data_dir.join(WEBDAV_SYNC_CACHE_FILENAME)
}

/// Resolves `<data_dir>/webdav_sync.lock`.
pub fn webdav_sync_lock_path(data_dir: &Path) -> PathBuf {
    data_dir.join(WEBDAV_SYNC_LOCK_FILENAME)
}

/// Loads persisted WebDAV sync metadata for `scope_hash`, returning a fresh cache if missing,
/// corrupt, or belonging to a different endpoint/directory.
pub fn load_persisted_sync_cache(data_dir: &Path, scope_hash: &str) -> PersistedSyncCache {
    let path = webdav_sync_cache_path(data_dir);
    let Ok(raw) = fs::read_to_string(&path) else {
        return PersistedSyncCache::new_for_scope(scope_hash);
    };
    match serde_json::from_str::<PersistedSyncCache>(&raw) {
        Ok(cache)
            if cache.schema_version == CACHE_SCHEMA_VERSION && cache.scope_hash == scope_hash =>
        {
            cache
        }
        _ => PersistedSyncCache::new_for_scope(scope_hash),
    }
}

/// Atomically persists non-sensitive WebDAV sync cache metadata to `<data_dir>/webdav_sync_cache.json`.
pub fn save_persisted_sync_cache(
    data_dir: &Path,
    cache: &PersistedSyncCache,
) -> std::io::Result<()> {
    fs::create_dir_all(data_dir)?;
    let target = webdav_sync_cache_path(data_dir);
    let tmp = data_dir.join(format!(
        ".{WEBDAV_SYNC_CACHE_FILENAME}.tmp.{}.{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    let bytes = serde_json::to_vec_pretty(cache)
        .map_err(|err| std::io::Error::other(format!("serialize sync cache: {err}")))?;
    fs::write(&tmp, bytes)?;
    if let Err(err) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Removes `<data_dir>/webdav_sync_cache.json` when sync credentials/endpoint change or sync is disabled.
pub fn clear_persisted_sync_cache(data_dir: &Path) {
    let _ = fs::remove_file(webdav_sync_cache_path(data_dir));
}

/// Exclusive cross-process RAII file lock (`<data_dir>/webdav_sync.lock`) serializing background
/// `--sync-webdav-once` processes against in-app UI manual/auto WebDAV synchronization.
///
/// Explicitly invokes [`File::unlock`] in [`Drop`] so locks are released immediately even when
/// concurrent `posix_spawn` briefly inherits open file descriptors on Unix/macOS.
pub struct WebDavSyncProcessLock {
    file: File,
}

impl WebDavSyncProcessLock {
    /// Attempts to acquire the exclusive cross-process sync lock without blocking.
    /// Returns `Ok(None)` if another process currently holds the lock.
    pub fn try_acquire(data_dir: &Path) -> Result<Option<Self>, SyncError> {
        fs::create_dir_all(data_dir).map_err(|err| {
            SyncError::Transport(format!("create sync lock directory failed: {err}"))
        })?;
        let lock_path = webdav_sync_lock_path(data_dir);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|err| SyncError::Transport(format!("open webdav_sync.lock failed: {err}")))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(err)) => Err(SyncError::Transport(format!(
                "lock webdav_sync.lock failed: {err}"
            ))),
        }
    }

    /// Acquires the exclusive cross-process sync lock, polling briefly up to `timeout`.
    pub fn acquire_with_timeout(
        data_dir: &Path,
        timeout: Duration,
    ) -> Result<Option<Self>, SyncError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(guard) = Self::try_acquire(data_dir)? {
                return Ok(Some(guard));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            thread::sleep(LOCK_POLL_STEP);
        }
    }
}

impl Drop for WebDavSyncProcessLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn counterexample_process_lock_enforces_mutual_exclusion_and_releases_on_drop() -> TestResult {
        let dir = std::env::temp_dir().join(format!(
            "cbx_sync_lock_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let first =
            WebDavSyncProcessLock::try_acquire(&dir)?.ok_or("first acquire must succeed")?;

        // Second concurrent acquire must immediately observe contention.
        assert!(WebDavSyncProcessLock::try_acquire(&dir)?.is_none());
        assert!(
            WebDavSyncProcessLock::acquire_with_timeout(&dir, Duration::from_millis(60))?.is_none()
        );

        // Explicit Drop unlock must release the file lock immediately.
        drop(first);
        let second =
            WebDavSyncProcessLock::try_acquire(&dir)?.ok_or("acquire after drop must succeed")?;
        drop(second);
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn counterexample_persisted_cache_resets_when_endpoint_or_remote_dir_scope_changes()
    -> TestResult {
        let dir = std::env::temp_dir().join(format!(
            "cbx_sync_cache_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let scope_a =
            compute_sync_scope_hash("https://dav.example.com/dav", "alice", "ClipboardX-Sync");
        let scope_b = compute_sync_scope_hash("https://dav.example.com/dav", "alice", "Other-Dir");

        let mut cache = PersistedSyncCache::new_for_scope(&scope_a);
        cache.dirs_ensured = true;
        cache.repo_salt_hex = Some("0123456789abcdef0123456789abcdef".to_owned());
        cache.key_check_verified = true;
        save_persisted_sync_cache(&dir, &cache)?;

        let loaded_same = load_persisted_sync_cache(&dir, &scope_a);
        assert!(loaded_same.dirs_ensured);
        assert!(loaded_same.key_check_verified);

        let loaded_other = load_persisted_sync_cache(&dir, &scope_b);
        assert!(!loaded_other.dirs_ensured);
        assert!(!loaded_other.key_check_verified);
        assert!(loaded_other.repo_salt_hex.is_none());

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn counterexample_content_length_alone_never_matches_or_skips_manifest_get() {
        let len_only_a = CachedNodeFingerprint {
            etag: None,
            last_modified: None,
            content_length: Some(512),
        };
        let len_only_b = CachedNodeFingerprint {
            etag: None,
            last_modified: None,
            content_length: Some(512),
        };
        assert!(!len_only_a.has_any_signal());
        assert!(!len_only_a.matches(&len_only_b));

        let with_etag_a = CachedNodeFingerprint {
            etag: Some("\"v1\"".to_owned()),
            last_modified: None,
            content_length: Some(512),
        };
        let with_etag_b = CachedNodeFingerprint {
            etag: Some("\"v1\"".to_owned()),
            last_modified: None,
            content_length: Some(512),
        };
        assert!(with_etag_a.has_any_signal());
        assert!(with_etag_a.matches(&with_etag_b));

        let with_lm = CachedNodeFingerprint {
            etag: None,
            last_modified: Some("Sun, 20 Dec 2026 12:00:00 GMT".to_owned()),
            content_length: Some(512),
        };
        assert!(with_lm.matches(&with_lm));
        assert!(!with_lm.matches(&with_etag_a));
    }
}
