//! Integration tests verifying open standard plaintext SQLite 3 `history.db` storage,
//! zero-keyring 0ms startup, deduplication, and retention pruning.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cbx_domain::NewFormatRecord;
use cbx_domain::{
    BlobStorePort, CANONICAL_MIME_TEXT_PLAIN, ClipKind, RetentionPolicy, SmartSubtype,
};
use cbx_storage::{BlobStore, HistoryStore, NewClipRecord, SQLITE3_PLAINTEXT_HEADER, sha256_hex};
use rusqlite::Connection;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "cbx_it_plain_hist_{label}_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn fresh_and_existing_plaintext_history_open_directly_and_reject_corrupt_headers() -> TestResult {
    let dir = TempDirGuard::new("plain_zero_keyring")?;
    let db_path = dir.path().join("history.db");
    let blob_dir = dir.path().join("blobs");

    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(blob_dir)?);
    let store = HistoryStore::open(&db_path, blobs)?;
    assert_eq!(store.pragma_temp_store()?, 2);

    let marker = "OPEN_SQLITE3_CLIPBOARD_RECORD_ALPHA";
    store.clips().upsert_item(&NewClipRecord {
        content_hash: sha256_hex(marker.as_bytes()),
        kind: ClipKind::Text,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: marker.to_owned(),
        search_text: marker.to_owned(),
        pinyin_index: String::new(),
        thumb_ref: None,
        meta_json: "{}".to_owned(),
        source_app_name: Some("IntegrationTest".to_owned()),
        source_app_id: Some("test.app".to_owned()),
        byte_size: marker.len() as u64,
        timestamp_ms: 1_763_800_000_000,
        formats: vec![NewFormatRecord::canonical_inline(
            CANONICAL_MIME_TEXT_PLAIN,
            marker.as_bytes().to_vec(),
        )],
    })?;

    store.checkpoint_wal_passive();
    drop(store);

    // 1. On-disk database starts with the standard 16-byte `"SQLite format 3\0"` magic header.
    let raw_db = fs::read(&db_path)?;
    assert!(raw_db.starts_with(SQLITE3_PLAINTEXT_HEADER));

    // 2. External standard SQLite 3 clients can inspect `history.db` directly without any cipher key.
    let external_sqlite = Connection::open(&db_path)?;
    let count: i64 =
        external_sqlite.query_row("SELECT count(*) FROM clip_items", [], |r| r.get(0))?;
    assert_eq!(count, 1);

    // 3. Reopening the existing plaintext database succeeds directly with zero keyring access.
    let blobs_reopen: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let reopened = HistoryStore::open(&db_path, blobs_reopen)?;
    assert_eq!(reopened.clips().total_count()?, 1);

    // 4. Non-SQLite binary headers are rejected cleanly without clobbering the file.
    let corrupt_path = dir.path().join("corrupt.db");
    let corrupt_bytes = vec![0x8F; 64];
    fs::write(&corrupt_path, &corrupt_bytes)?;
    let blobs_corrupt: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    assert!(HistoryStore::open(&corrupt_path, blobs_corrupt).is_err());
    assert_eq!(fs::read(&corrupt_path)?, corrupt_bytes);

    Ok(())
}

#[test]
fn deduplication_and_retention_exempt_pinned_items() -> TestResult {
    let dir = TempDirGuard::new("retention")?;
    let db_path = dir.path().join("history.db");
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&db_path, blobs)?;

    let id1 = store.clips().upsert_item(&NewClipRecord {
        content_hash: sha256_hex(b"pinned-item"),
        kind: ClipKind::Text,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: "pinned-item".to_owned(),
        search_text: "pinned-item".to_owned(),
        pinyin_index: String::new(),
        thumb_ref: None,
        meta_json: "{}".to_owned(),
        source_app_name: None,
        source_app_id: None,
        byte_size: 11,
        timestamp_ms: 1000,
        formats: vec![NewFormatRecord::canonical_inline(
            CANONICAL_MIME_TEXT_PLAIN,
            b"pinned-item".to_vec(),
        )],
    })?;

    assert!(store.clips().toggle_favorite(id1)?);
    store.clips().update_alias(id1, "keep-forever")?;

    // Duplicate insertion bumps timestamp while preserving pin and alias.
    let id1_dup = store.clips().upsert_item(&NewClipRecord {
        content_hash: sha256_hex(b"pinned-item"),
        kind: ClipKind::Text,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: "pinned-item".to_owned(),
        search_text: "pinned-item".to_owned(),
        pinyin_index: String::new(),
        thumb_ref: None,
        meta_json: "{}".to_owned(),
        source_app_name: Some("Terminal".to_owned()),
        source_app_id: None,
        byte_size: 11,
        timestamp_ms: 2000,
        formats: vec![NewFormatRecord::canonical_inline(
            CANONICAL_MIME_TEXT_PLAIN,
            b"pinned-item".to_vec(),
        )],
    })?;
    assert_eq!(id1, id1_dup);

    // Insert an old unpinned item that should be pruned.
    store.clips().upsert_item(&NewClipRecord {
        content_hash: sha256_hex(b"old-unpinned"),
        kind: ClipKind::Text,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: "old-unpinned".to_owned(),
        search_text: "old-unpinned".to_owned(),
        pinyin_index: String::new(),
        thumb_ref: None,
        meta_json: "{}".to_owned(),
        source_app_name: None,
        source_app_id: None,
        byte_size: 12,
        timestamp_ms: 500,
        formats: vec![NewFormatRecord::canonical_inline(
            CANONICAL_MIME_TEXT_PLAIN,
            b"old-unpinned".to_vec(),
        )],
    })?;

    let policy = RetentionPolicy {
        max_days: 30,
        max_items: 2000,
        max_item_bytes: 1024 * 1024,
        ..RetentionPolicy::default()
    };
    let pruned = store
        .retention()
        .prune_retention(&policy, 500 + 35 * 86_400_000)?;
    assert_eq!(pruned, 1);

    let loaded = store.clips().get_item(id1)?;
    assert!(loaded.summary.is_favorite);
    assert_eq!(loaded.summary.alias, "keep-forever");
    assert_eq!(loaded.summary.use_count, 2);

    Ok(())
}

#[test]
fn retention_zero_disables_day_and_item_pruning() -> TestResult {
    let dir = TempDirGuard::new("retention_zero")?;
    let db_path = dir.path().join("history.db");
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&db_path, blobs)?;

    for idx in 0..3u64 {
        let text = format!("item-{idx}");
        store.clips().upsert_item(&NewClipRecord {
            content_hash: sha256_hex(text.as_bytes()),
            kind: ClipKind::Text,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: text.clone(),
            search_text: text.clone(),
            pinyin_index: String::new(),
            thumb_ref: None,
            meta_json: "{}".to_owned(),
            source_app_name: None,
            source_app_id: None,
            byte_size: text.len() as u64,
            timestamp_ms: 1_000 + (idx as i64) * 1_000,
            formats: vec![NewFormatRecord::canonical_inline(
                CANONICAL_MIME_TEXT_PLAIN,
                text.as_bytes().to_vec(),
            )],
        })?;
    }

    let far_future = 1_000 + 365 * 86_400_000;

    // 1. Both max_days = 0 and max_items = 0: never prune anything.
    let never_policy = RetentionPolicy {
        max_days: 0,
        max_items: 0,
        max_item_bytes: 1024 * 1024,
        ..RetentionPolicy::default()
    };
    assert_eq!(
        store
            .retention()
            .prune_retention(&never_policy, far_future)?,
        0
    );

    // 2. max_days = 0 with max_items = 2: skip age pruning, only cap by count.
    let count_only_policy = RetentionPolicy {
        max_days: 0,
        max_items: 2,
        max_item_bytes: 1024 * 1024,
        ..RetentionPolicy::default()
    };
    assert_eq!(
        store
            .retention()
            .prune_retention(&count_only_policy, far_future)?,
        1
    );

    // 3. max_days = 30 with max_items = 0: prune old items by age only.
    let days_only_policy = RetentionPolicy {
        max_days: 30,
        max_items: 0,
        max_item_bytes: 1024 * 1024,
        ..RetentionPolicy::default()
    };
    assert_eq!(
        store
            .retention()
            .prune_retention(&days_only_policy, far_future)?,
        2
    );

    Ok(())
}
