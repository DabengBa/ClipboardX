//! Regression coverage for cached PushOnly sync repairing a remotely missing local node manifest.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cbx_domain::NewFormatRecord;
use cbx_domain::SyncDirection;
use cbx_domain::{BlobStorePort, CANONICAL_MIME_TEXT_PLAIN, ClipKind, SmartSubtype};
use cbx_storage::{BlobStore, HistoryStore, NewClipRecord, sha256_hex};
use cbx_sync::{
    E2eeSyncCoordinator, InMemorySyncTransport, SyncRuntimeCache, compute_sync_scope_hash,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "cbx_sync_repair_{label}_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn open_device_store(dir: &TempDirGuard) -> Result<HistoryStore, Box<dyn std::error::Error>> {
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    Ok(HistoryStore::open(&dir.path().join("history.db"), blobs)?)
}

fn make_plain_text_record(text: &str, ts_ms: i64) -> NewClipRecord {
    NewClipRecord {
        content_hash: sha256_hex(text.as_bytes()),
        kind: ClipKind::Text,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: text.to_owned(),
        search_text: text.to_owned(),
        pinyin_index: String::new(),
        thumb_ref: None,
        meta_json: "{}".to_owned(),
        source_app_name: Some("Editor".to_owned()),
        source_app_id: None,
        byte_size: text.len() as u64,
        timestamp_ms: ts_ms,
        formats: vec![NewFormatRecord::canonical_inline(
            CANONICAL_MIME_TEXT_PLAIN,
            text.as_bytes().to_vec(),
        )],
    }
}

#[test]
fn counterexample_cached_push_only_repairs_missing_remote_node_manifest() -> TestResult {
    let dir_a = TempDirGuard::new("push_repair_a")?;
    let dir_b = TempDirGuard::new("push_repair_b")?;
    let store_a = open_device_store(&dir_a)?;
    let store_b = open_device_store(&dir_b)?;
    let transport = InMemorySyncTransport::new();
    let pass = b"push-only-remote-wipe-pass";
    let scope = compute_sync_scope_hash("https://dav.example.com/dav", "alice", "ClipboardX-Sync");
    let mut cache_a = SyncRuntimeCache::for_scope(&scope);
    let mut cache_b = SyncRuntimeCache::for_scope(&scope);

    store_a
        .clips()
        .upsert_item(&make_plain_text_record("first-push-only-clip", 1_000))?;
    let first = E2eeSyncCoordinator::sync_once_cached(
        &store_a,
        &transport,
        pass,
        1_010,
        Some("Dev-A"),
        SyncDirection::PushOnly,
        &mut cache_a,
    )?;
    assert_eq!(first.pushed_events, 1);
    let local_node_id = store_a.sync_oplog().local_sync_node_id()?;
    let local_manifest_rel = format!("nodes/{local_node_id}.cxs");
    assert!(
        transport.raw_file(&local_manifest_rel)?.is_some(),
        "initial push must have uploaded the local node manifest"
    );

    // Simulate external loss of this device's remote node manifest while the in-memory cache
    // still believes it was loaded. The next cached PushOnly with new events must detect the
    // absence via an authenticated manifest read instead of trusting the cache, rewrite the manifest, and allow a
    // fresh peer to discover every previously pushed batch.
    assert!(transport.remove_file(&local_manifest_rel)?);
    store_a
        .clips()
        .upsert_item(&make_plain_text_record("second-push-only-clip", 2_000))?;
    transport.reset_call_counts();
    let second = E2eeSyncCoordinator::sync_once_cached(
        &store_a,
        &transport,
        pass,
        2_010,
        Some("Dev-A"),
        SyncDirection::PushOnly,
        &mut cache_a,
    )?;
    assert!(
        transport.get_call_count() >= 1,
        "cached push-only must fetch the current remote node manifest before pushing"
    );
    assert_eq!(
        second.pushed_events, 2,
        "detecting the missing remote manifest must force a full rescan that re-uploads both batches"
    );
    assert!(
        transport.raw_file(&local_manifest_rel)?.is_some(),
        "missing remote node manifest must be rewritten by cached push-only"
    );

    // A brand-new device B must now receive BOTH clips, proving the regenerated manifest still
    // describes the previously uploaded batch as well as the new one.
    let pulled_b = E2eeSyncCoordinator::sync_once_cached(
        &store_b,
        &transport,
        pass,
        2_020,
        Some("Dev-B"),
        SyncDirection::PullOnly,
        &mut cache_b,
    )?;
    assert_eq!(
        pulled_b.pulled_events, 2,
        "rebuilt local manifest must retain the earlier batch after remote manifest loss"
    );
    assert_eq!(store_b.clips().total_count()?, 2);
    Ok(())
}
