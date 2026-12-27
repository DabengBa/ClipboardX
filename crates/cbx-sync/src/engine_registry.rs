//! Atomic enrollment for the authenticated WebDAV node registry.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::e2ee::{E2eeMasterKey, open_e2ee_payload, seal_e2ee_payload};
use crate::error::SyncError;
use crate::webdav::{
    ConditionalGetResult, RegistryCondition, RegistryWrite, RemoteFileMeta, SyncTransport,
    strong_etag,
};
use crate::webdav_body::MAX_WEBDAV_MANIFEST_BYTES;

use super::{AAD_ROOT_MANIFEST, ROOT_MANIFEST_PATH, is_safe_node_id};

const MAX_REGISTRY_ATTEMPTS: usize = 4;
const FALLBACK_DISABLED_PATH: &str = ".clipboardx-directory-required";
const AAD_DIRECTORY_REQUIRED: &[u8] = b"meta:directory-required";

#[derive(Deserialize, Serialize)]
struct Registry {
    nodes: BTreeSet<String>,
    #[serde(default)]
    complete_directory_observed: bool,
}

struct RemoteRegistry {
    document: Registry,
    etag: Option<String>,
}

pub(super) fn listed_nodes(entries: &[RemoteFileMeta]) -> BTreeSet<String> {
    entries
        .iter()
        .filter_map(|entry| {
            let name = entry.name.strip_suffix(".cxs")?;
            is_safe_node_id(name).then(|| name.to_owned())
        })
        .collect()
}

fn read_registry(
    transport: &dyn SyncTransport,
    key: &E2eeMasterKey,
) -> Result<Option<RemoteRegistry>, SyncError> {
    match transport.get_conditional_bounded(ROOT_MANIFEST_PATH, None, MAX_WEBDAV_MANIFEST_BYTES)? {
        ConditionalGetResult::Found { bytes, etag, .. } => {
            let plain = open_e2ee_payload(key, AAD_ROOT_MANIFEST, &bytes)?;
            let document: Registry = serde_json::from_slice(&plain)
                .map_err(|_| SyncError::Crypto("invalid authenticated node registry".into()))?;
            if !document.nodes.iter().all(|node| is_safe_node_id(node)) {
                return Err(SyncError::RootDiscoveryUnavailable);
            }
            Ok(Some(RemoteRegistry {
                document,
                etag: etag.filter(|value| strong_etag(value)),
            }))
        }
        ConditionalGetResult::NotFound => Ok(None),
        ConditionalGetResult::NotModified => Err(SyncError::RootDiscoveryUnavailable),
    }
}

pub(super) fn fallback_nodes(
    transport: &dyn SyncTransport,
    key: &E2eeMasterKey,
) -> Result<BTreeSet<String>, SyncError> {
    let registry = read_registry(transport, key)?.ok_or(SyncError::RootDiscoveryUnavailable)?;
    if registry.etag.is_none()
        || !registry.document.complete_directory_observed
        || transport.exists(FALLBACK_DISABLED_PATH)?
    {
        return Err(SyncError::RootDiscoveryUnavailable);
    }
    Ok(registry.document.nodes)
}

pub(super) fn empty_listing_conflicts(
    transport: &dyn SyncTransport,
    key: &E2eeMasterKey,
) -> Result<bool, SyncError> {
    Ok(
        read_registry(transport, key)?.is_some_and(|current| !current.document.nodes.is_empty())
            || transport.exists(FALLBACK_DISABLED_PATH)?,
    )
}

/// Registers before the node manifest is published. A registered but unpublished node
/// prevents a fallback reader from declaring completion until its manifest is visible.
pub(super) fn register_node(
    transport: &dyn SyncTransport,
    key: &E2eeMasterKey,
    local_node: &str,
) -> Result<(), SyncError> {
    let mut listing = None;
    let mut allow_directory_only = false;
    for attempt in 0..MAX_REGISTRY_ATTEMPTS {
        let remote = read_registry(transport, key)?;
        let verified = remote.as_ref().filter(|current| {
            current.document.complete_directory_observed && current.etag.is_some()
        });
        if attempt == 0 && transport.exists(FALLBACK_DISABLED_PATH)? {
            if transport.list_complete_directory("nodes")?.is_some() {
                return Ok(());
            }
            return Err(SyncError::RootDiscoveryUnavailable);
        }
        if verified.is_some_and(|current| current.document.nodes.contains(local_node)) {
            return Ok(());
        }
        let mut nodes = if let Some(current) = verified {
            current.document.nodes.clone()
        } else {
            if listing.is_none() {
                listing = transport
                    .list_registry_directory("nodes")?
                    .map(|entries| listed_nodes(&entries));
            }
            let Some(nodes) = &listing else {
                allow_directory_only = true;
                break;
            };
            if remote
                .as_ref()
                .is_some_and(|current| !current.document.nodes.is_subset(nodes))
            {
                allow_directory_only = true;
                break;
            }
            nodes.clone()
        };
        nodes.insert(local_node.to_owned());
        let condition = match &remote {
            None => RegistryCondition::Absent,
            Some(current) => match current.etag.as_deref() {
                Some(tag) => RegistryCondition::Matches(tag),
                None => {
                    allow_directory_only = true;
                    break;
                }
            },
        };
        let document = Registry {
            nodes,
            complete_directory_observed: true,
        };
        let plain = serde_json::to_vec(&document)
            .map_err(|_| SyncError::Crypto("cannot encode node registry".into()))?;
        let sealed = seal_e2ee_payload(key, AAD_ROOT_MANIFEST, &plain)?;
        match transport.put_registry(ROOT_MANIFEST_PATH, &sealed, condition) {
            Ok(RegistryWrite::Stored) => return Ok(()),
            Ok(RegistryWrite::Conflict) | Err(SyncError::RemoteWriteUnknown) => (),
            Ok(RegistryWrite::Unsupported) => {
                allow_directory_only = true;
                break;
            }
            Err(error) => return Err(error),
        }
    }
    if !allow_directory_only {
        // The last acknowledged or indeterminate request may have registered this node.
        if read_registry(transport, key)?.is_some_and(|current| {
            current.etag.is_some()
                && current.document.complete_directory_observed
                && current.document.nodes.contains(local_node)
        }) {
            return Ok(());
        }
        return Err(SyncError::RootDiscoveryUnavailable);
    }
    if listing.is_none() && transport.list_complete_directory("nodes")?.is_none() {
        return Err(SyncError::RootDiscoveryUnavailable);
    }
    // A listing-only writer can publish only after disqualifying fallback for this collection.
    // The marker is monotonic: a concurrent writer might still be between this step and publication.
    if !transport.exists(FALLBACK_DISABLED_PATH)? {
        let marker = seal_e2ee_payload(key, AAD_DIRECTORY_REQUIRED, b"1")?;
        transport.put_bytes(FALLBACK_DISABLED_PATH, &marker)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;
    use crate::webdav::InMemorySyncTransport;

    #[derive(Default)]
    struct Faults {
        inner: InMemorySyncTransport,
        directory_available: AtomicBool,
        hide_etag: AtomicBool,
        reject_conditions: AtomicBool,
        lose_reply: AtomicBool,
        force_conflict: AtomicBool,
        stop_publish: AtomicBool,
        attempts: AtomicUsize,
    }

    impl SyncTransport for Faults {
        fn watermark_scope(&self) -> &str {
            self.inner.watermark_scope()
        }

        fn ensure_dir(&self, dir: &str) -> Result<(), SyncError> {
            self.inner.ensure_dir(dir)
        }

        fn get_optional(&self, path: &str) -> Result<Option<Vec<u8>>, SyncError> {
            self.inner.get_optional(path)
        }

        fn get_conditional_bounded(
            &self,
            path: &str,
            tag: Option<&str>,
            limit: usize,
        ) -> Result<ConditionalGetResult, SyncError> {
            let mut object = self.inner.get_conditional_bounded(path, tag, limit)?;
            if path == ROOT_MANIFEST_PATH
                && self.hide_etag.load(Ordering::Relaxed)
                && let ConditionalGetResult::Found { etag, .. } = &mut object
            {
                *etag = Some("W/\"weak\"".into());
            }
            Ok(object)
        }

        fn put_bytes(&self, path: &str, bytes: &[u8]) -> Result<(), SyncError> {
            assert_ne!(
                path, ROOT_MANIFEST_PATH,
                "registry must never be blindly overwritten"
            );
            if path.starts_with("nodes/") && self.stop_publish.load(Ordering::Relaxed) {
                return Err(SyncError::RemoteWriteUnknown);
            }
            self.inner.put_bytes(path, bytes)
        }

        fn put_registry(
            &self,
            path: &str,
            bytes: &[u8],
            condition: RegistryCondition<'_>,
        ) -> Result<RegistryWrite, SyncError> {
            self.attempts.fetch_add(1, Ordering::Relaxed);
            if self.reject_conditions.load(Ordering::Relaxed) {
                return Ok(RegistryWrite::Unsupported);
            }
            if self.force_conflict.load(Ordering::Relaxed) {
                return Ok(RegistryWrite::Conflict);
            }
            let result = self.inner.put_registry(path, bytes, condition)?;
            if result == RegistryWrite::Stored && self.lose_reply.swap(false, Ordering::Relaxed) {
                return Err(SyncError::RemoteWriteUnknown);
            }
            Ok(result)
        }

        fn list_complete_directory(
            &self,
            dir: &str,
        ) -> Result<Option<Vec<RemoteFileMeta>>, SyncError> {
            if self.directory_available.load(Ordering::Relaxed) {
                self.inner.list_dir_entries(dir).map(Some)
            } else {
                Ok(None)
            }
        }
    }

    fn key() -> E2eeMasterKey {
        E2eeMasterKey::from_raw_key([0x22; 32])
    }

    #[test]
    fn retries_preconditions_are_bounded_and_lost_reply_is_read_back() -> Result<(), SyncError> {
        let remote = Faults::default();
        remote.directory_available.store(true, Ordering::Relaxed);
        register_node(&remote, &key(), "aa")?;
        remote.lose_reply.store(true, Ordering::Relaxed);
        register_node(&remote, &key(), "bb")?;
        assert_eq!(remote.attempts.load(Ordering::Relaxed), 2);
        assert_eq!(
            fallback_nodes(&remote, &key())?,
            ["aa".to_owned(), "bb".to_owned()].into_iter().collect()
        );
        remote.force_conflict.store(true, Ordering::Relaxed);
        assert_eq!(
            register_node(&remote, &key(), "cc"),
            Err(SyncError::RootDiscoveryUnavailable)
        );
        assert_eq!(
            remote.attempts.load(Ordering::Relaxed),
            2 + MAX_REGISTRY_ATTEMPTS
        );
        Ok(())
    }

    #[test]
    fn weak_or_rejected_conditions_leave_registry_unchanged_and_disqualify_fallback()
    -> Result<(), SyncError> {
        for weak in [false, true] {
            let remote = Faults::default();
            remote.directory_available.store(true, Ordering::Relaxed);
            register_node(&remote, &key(), "aa")?;
            let initial = remote.inner.raw_file(ROOT_MANIFEST_PATH)?;
            remote.hide_etag.store(weak, Ordering::Relaxed);
            remote.reject_conditions.store(!weak, Ordering::Relaxed);
            register_node(&remote, &key(), "bb")?;
            assert_eq!(remote.inner.raw_file(ROOT_MANIFEST_PATH)?, initial);
            assert_eq!(
                fallback_nodes(&remote, &key()),
                Err(SyncError::RootDiscoveryUnavailable)
            );
            remote.directory_available.store(false, Ordering::Relaxed);
            assert_eq!(
                register_node(&remote, &key(), "aa"),
                Err(SyncError::RootDiscoveryUnavailable)
            );
            assert_eq!(
                register_node(&remote, &key(), "cc"),
                Err(SyncError::RootDiscoveryUnavailable)
            );
            remote.directory_available.store(true, Ordering::Relaxed);
            remote.inner.reset_call_counts();
            register_node(&remote, &key(), "bb")?;
            assert_eq!(remote.inner.put_call_count(), 0);
        }
        Ok(())
    }

    #[test]
    fn an_old_registry_cannot_pass_fallback_even_with_a_strong_validator() -> Result<(), SyncError>
    {
        let remote = Faults::default();
        let key = key();
        let sealed = seal_e2ee_payload(&key, AAD_ROOT_MANIFEST, br#"{"nodes":["aa"]}"#)?;
        remote.inner.put_bytes(ROOT_MANIFEST_PATH, &sealed)?;
        assert_eq!(
            fallback_nodes(&remote, &key),
            Err(SyncError::RootDiscoveryUnavailable)
        );
        assert_eq!(
            register_node(&remote, &key, "bb"),
            Err(SyncError::RootDiscoveryUnavailable)
        );
        remote.directory_available.store(true, Ordering::Relaxed);
        remote.inner.put_bytes("nodes/aa.cxs", b"present")?;
        remote.inner.put_bytes("nodes/cc.cxs", b"present")?;
        register_node(&remote, &key, "bb")?;
        assert_eq!(
            fallback_nodes(&remote, &key)?,
            ["aa", "bb", "cc"].map(str::to_owned).into_iter().collect()
        );
        Ok(())
    }
    #[test]
    fn a_directory_missing_legacy_nodes_cannot_certify_or_replace_the_registry()
    -> Result<(), SyncError> {
        let remote = Faults::default();
        remote.directory_available.store(true, Ordering::Relaxed);
        let key = key();
        let original = seal_e2ee_payload(&key, AAD_ROOT_MANIFEST, br#"{"nodes":["aa"]}"#)?;
        remote.inner.put_bytes(ROOT_MANIFEST_PATH, &original)?;
        register_node(&remote, &key, "bb")?;
        assert_eq!(remote.inner.raw_file(ROOT_MANIFEST_PATH)?, Some(original));
        assert_eq!(remote.attempts.load(Ordering::Relaxed), 0);
        assert_eq!(
            fallback_nodes(&remote, &key),
            Err(SyncError::RootDiscoveryUnavailable)
        );
        Ok(())
    }

    #[test]
    fn interrupted_enrollment_keeps_fallback_incomplete_until_the_same_node_publishes()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::{fs, path::PathBuf, sync::Arc};

        use cbx_domain::SyncDirection;
        use cbx_storage::{BlobStore, HistoryStore};

        use crate::{E2eeSyncCoordinator, SyncRuntimeCache};

        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let path =
            std::env::temp_dir().join(format!("cbx-registry-{:016x}", rand::random::<u64>()));
        fs::create_dir(&path)?;
        let scratch = Scratch(path);
        let open = |label: &str| {
            HistoryStore::open(
                &scratch.0.join(format!("{label}.db")),
                Arc::new(BlobStore::new(scratch.0.join(label))?),
            )
        };
        let writer = open("writer")?;
        let reader = open("reader")?;
        writer
            .taxonomy()
            .create_group("pending enrollment", 1_700_000_000_000)?;
        let remote = Faults::default();
        remote.directory_available.store(true, Ordering::Relaxed);
        remote.stop_publish.store(true, Ordering::Relaxed);
        let sync = |store: &HistoryStore, direction| {
            E2eeSyncCoordinator::sync_once_cached(
                store,
                &remote,
                b"registry interrupted enrollment",
                1_700_000_000_000,
                None,
                direction,
                &mut SyncRuntimeCache::default(),
            )
        };
        assert_eq!(
            sync(&writer, SyncDirection::PushOnly),
            Err(SyncError::RemoteWriteUnknown)
        );
        assert!(remote.inner.raw_file(ROOT_MANIFEST_PATH)?.is_some());
        remote.directory_available.store(false, Ordering::Relaxed);
        assert_eq!(
            sync(&reader, SyncDirection::PullOnly),
            Err(SyncError::RootDiscoveryUnavailable)
        );
        assert!(reader.taxonomy().list_groups()?.is_empty());

        remote.stop_publish.store(false, Ordering::Relaxed);
        assert!(sync(&writer, SyncDirection::PushOnly)?.is_complete());
        assert!(sync(&reader, SyncDirection::PullOnly)?.is_complete());
        assert_eq!(
            reader.taxonomy().list_groups()?[0].name,
            "pending enrollment"
        );
        remote.inner.reset_call_counts();
        assert_eq!(sync(&reader, SyncDirection::PullOnly)?.pulled_events, 0);
        assert_eq!(remote.inner.put_call_count(), 0);
        Ok(())
    }
}
