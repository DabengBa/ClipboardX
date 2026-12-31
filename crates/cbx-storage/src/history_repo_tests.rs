use std::path::PathBuf;
use std::sync::mpsc;

use cbx_domain::FilterTab;

use super::*;
use crate::crypto::BlobStore;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!(
            "cbx_hist_repo_{label}_{}_{}",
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

fn sample_text_rec(hash: &str, text: &str, ts: i64, blob_ref: Option<String>) -> NewClipRecord {
    let formats = match blob_ref {
        Some(blob_hash) => vec![NewFormatRecord::canonical_blob(
            cbx_domain::CANONICAL_MIME_TEXT_PLAIN,
            blob_hash,
            text.len() as u64,
        )],
        None => vec![NewFormatRecord::canonical_inline(
            cbx_domain::CANONICAL_MIME_TEXT_PLAIN,
            text.as_bytes().to_vec(),
        )],
    };
    NewClipRecord {
        content_hash: hash.to_owned(),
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
        timestamp_ms: ts,
        formats,
    }
}

#[test]
fn reference_pages_progress_during_a_foreground_write_without_pinning_the_wal() -> TestResult {
    use crate::{CasAuditBudget, CasAuditCancelHandle, CasAuditStepOutcome, SegmentedCasAuditJob};

    let dir = TempDirGuard::new("audit_reader")?;
    let root = dir.path().join("blobs");
    let db = dir.path().join("history.db");
    let store = HistoryStore::open(&db, Arc::new(BlobStore::new(root.clone())?))?;
    let canon = root.canonicalize()?;
    for (ts, text) in [(1000, "a"), (1001, "b")] {
        store
            .clips()
            .upsert_item(&sample_text_rec(&text.repeat(64), text, ts, None))?;
    }
    let mut job = SegmentedCasAuditJob::with_defaults(
        store.clone(),
        root,
        canon.clone(),
        Duration::ZERO,
        CasAuditBudget {
            max_entries_per_slice: 1,
            ..CasAuditBudget::default()
        },
        CasAuditCancelHandle::new(canon),
    );
    let one_row = |job: &mut SegmentedCasAuditJob| {
        for _ in 0..4 {
            match job.step_slice() {
                CasAuditStepOutcome::Continue {
                    slice_entries: 1, ..
                } => return,
                CasAuditStepOutcome::Continue {
                    slice_entries: 0, ..
                } => {}
                other => panic!("unexpected page outcome: {other:?}"),
            }
        }
        panic!("reference paging blocked by the writer")
    };
    one_row(&mut job);
    {
        let mut foreground = store.lock_conn()?;
        let transaction =
            foreground.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        one_row(&mut job);
        transaction.rollback()?;
        let busy: i64 =
            foreground.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        assert_eq!(
            busy, 0,
            "a completed page must not retain its read transaction"
        );
    }
    store
        .clips()
        .upsert_item(&sample_text_rec(&"c".repeat(64), "c", 1002, None))?;
    for _ in 0..32 {
        match job.step_slice() {
            CasAuditStepOutcome::Continue { .. } => {}
            CasAuditStepOutcome::Completed(report) => {
                assert!(report.references_complete);
                assert_eq!(report.scanned_ref_rows, 6);
                return Ok(());
            }
            other => panic!("unexpected audit outcome: {other:?}"),
        }
    }
    panic!("reference scan did not finish")
}

#[test]
fn history_db_sets_busy_timeout_memory_temp_store_and_waits_out_transient_write_lock() -> TestResult
{
    let dir = TempDirGuard::new("busy_timeout")?;
    let db_path = dir.path().join("history.db");
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&db_path, blobs)?;

    assert_eq!(store.pragma_temp_store()?, 2);
    {
        let conn = store.lock_conn()?;
        let timeout_ms: i64 = conn.query_row("PRAGMA busy_timeout;", [], |r| r.get(0))?;
        let journal_limit: i64 = conn.query_row("PRAGMA journal_size_limit;", [], |r| r.get(0))?;
        assert_eq!(timeout_ms, 5_000);
        assert_eq!(journal_limit, crate::SQLITE_JOURNAL_SIZE_LIMIT_BYTES);
    }

    let (tx, rx) = mpsc::channel();
    let lock_path = db_path.clone();
    let locker = std::thread::spawn(move || -> Result<(), String> {
        let conn = Connection::open(&lock_path).map_err(|e| e.to_string())?;
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| e.to_string())?;
        tx.send(()).map_err(|e| e.to_string())?;
        std::thread::sleep(Duration::from_millis(150));
        conn.execute_batch("COMMIT;").map_err(|e| e.to_string())?;
        Ok(())
    });

    rx.recv()?;
    let rec = sample_text_rec(&"a".repeat(64), "hello busy timeout", 1_000, None);
    store.clips().upsert_item(&rec)?;

    let locker_res = locker
        .join()
        .map_err(|_| std::io::Error::other("locker thread panicked"))?;
    locker_res.map_err(std::io::Error::other)?;
    assert_eq!(store.clips().total_count()?, 1);

    Ok(())
}

#[test]
fn failed_trigger_refresh_rolls_back_and_preserves_fts_writes() -> TestResult {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    let dir = TempDirGuard::new("trigger_refresh_rollback")?;
    let db_path = dir.path().join("history.db");
    let blobs = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&db_path, blobs.clone())?;
    let mut conn = Connection::open(&db_path)?;
    let triggers = |conn: &Connection| -> rusqlite::Result<Vec<(String, String)>> {
        conn.prepare("SELECT name, sql FROM sqlite_master WHERE type = 'trigger' ORDER BY name")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect()
    };
    let before = triggers(&conn)?;
    assert!(before.iter().any(|(name, _)| name == "clip_items_au"));
    conn.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::CreateTrigger {
            trigger_name: "clip_items_au",
            ..
        } => Authorization::Deny,
        _ => Authorization::Allow,
    }))?;
    let outcome = migrate_history_db(&conn, blobs.as_ref());
    conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)?;
    assert!(outcome.is_err(), "the selected CREATE TRIGGER must fail");
    assert!(conn.is_autocommit());
    assert_eq!(triggers(&conn)?, before);
    store
        .clips()
        .upsert_item(&sample_text_rec(&"a".repeat(64), "rollbackfts", 1000, None))?;
    assert_eq!(fts_hit_count(&conn, "rollbackfts")?, 1);
    conn.execute("UPDATE clip_items SET search_text = 'replacedfts'", [])?;
    assert_eq!(fts_hit_count(&conn, "rollbackfts")?, 0);
    assert_eq!(fts_hit_count(&conn, "replacedfts")?, 1);
    conn.execute("DELETE FROM clip_items", [])?;
    assert_eq!(fts_hit_count(&conn, "replacedfts")?, 0);
    Ok(())
}

#[test]
fn concurrent_history_opens_keep_fts_in_sync() -> TestResult {
    let dir = TempDirGuard::new("concurrent_trigger_refresh")?;
    let path = dir.path().join("history.db");
    let blobs = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&path, blobs.clone())?;
    let opened = std::sync::Barrier::new(3);
    let rounds = 16;
    std::thread::scope(|scope| -> TestResult {
        let reopen = || {
            let mut result = Ok(());
            for _ in 0..rounds {
                opened.wait();
                let attempt = HistoryStore::open(&path, blobs.clone()).map(drop);
                result = result.and(attempt);
            }
            result
        };
        let first = scope.spawn(reopen);
        let second = scope.spawn(reopen);
        let mut writes = Ok(());
        for i in 1..=rounds {
            opened.wait();
            let record = sample_text_rec(&format!("{i:064x}"), "concurrentfts", i, None);
            writes = writes.and(store.clips().upsert_item(&record).map(drop));
        }
        let first = first.join().map_err(|_| "first history open panicked")?;
        let second = second.join().map_err(|_| "second history open panicked")?;
        first?;
        second?;
        writes?;
        Ok(())
    })?;
    let conn = Connection::open(&path)?;
    assert_eq!(fts_hit_count(&conn, "concurrentfts")?, rounds);
    conn.execute(
        "UPDATE clip_items SET search_text = 'postopenfts' WHERE id = 1",
        [],
    )?;
    assert_eq!(fts_hit_count(&conn, "concurrentfts")?, rounds - 1);
    assert_eq!(fts_hit_count(&conn, "postopenfts")?, 1);
    Ok(())
}

fn fts_hit_count(conn: &Connection, term: &str) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT count(*) FROM clip_items_fts WHERE clip_items_fts MATCH ?1",
        [term],
        |row| row.get(0),
    )
}

#[test]
fn touch_if_content_hash_exists_and_query_summary_rows_only_and_checkpoint_wal() -> TestResult {
    let dir = TempDirGuard::new("touch_and_summary_fastpath")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

    assert!(
        store
            .clips()
            .touch_if_content_hash_exists("missing_hash", 1_000, true)?
            .is_none()
    );

    let id1 = store
        .clips()
        .upsert_item(&sample_text_rec("hash_a", "alpha", 1_000, None))?;
    let id2 = store
        .clips()
        .upsert_item(&sample_text_rec("hash_b", "beta", 2_000, None))?;

    // move_to_top = false increments use_count without changing updated_at.
    let touched_stay = store
        .clips()
        .touch_if_content_hash_exists("hash_a", 5_000, false)?
        .ok_or("expected hash_a hit")?;
    assert_eq!(touched_stay.id, id1);
    assert_eq!(touched_stay.use_count, 2);
    assert_eq!(touched_stay.updated_at_ms, 1_000);
    assert!(!touched_stay.sync_uuid.is_empty());

    // move_to_top = true bumps updated_at and promotes item above id2.
    let touched_top = store
        .clips()
        .touch_if_content_hash_exists("hash_a", 6_000, true)?
        .ok_or("expected hash_a hit")?;
    assert_eq!(touched_top.use_count, 3);
    assert_eq!(touched_top.updated_at_ms, 6_000);

    let rows = store
        .clips()
        .query_summary_rows_only(FilterTab::All, None, true, 10)?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id, id1);
    assert_eq!(rows[1].id, id2);

    // Passive and truncating WAL checkpoints flush cleanly without error and persist across reopen.
    store.checkpoint_wal_passive();
    store.checkpoint_wal_truncate();
    drop(store);

    let blobs2: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let reopened = HistoryStore::open(&dir.path().join("history.db"), blobs2)?;
    assert_eq!(reopened.clips().total_count()?, 2);

    Ok(())
}

#[test]
fn counterexample_history_db_upgrades_sparse_indexes_drops_redundant_v1_index_and_caps_wal_autocheckpoint()
-> TestResult {
    let dir = TempDirGuard::new("sparse_indexes_and_wal")?;
    let db_path = dir.path().join("history.db");
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&db_path, Arc::clone(&blobs))?;

    // Simulate a legacy v1/v2 database that still carried the redundant full indexes.
    {
        let conn = store.lock_conn()?;
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_items_pinned_updated ON clip_items(is_pinned DESC, updated_at DESC);
             DROP INDEX IF EXISTS idx_items_group_updated;
             CREATE INDEX idx_items_group_updated ON clip_items(group_id, updated_at DESC);
             DROP INDEX IF EXISTS idx_items_source;
             CREATE INDEX idx_items_source ON clip_items(source_app_id);
             DROP INDEX IF EXISTS idx_items_last_pasted;
             CREATE INDEX idx_items_last_pasted ON clip_items(last_pasted_at DESC);",
        )?;
    }
    drop(store);

    let reopened = HistoryStore::open(&db_path, blobs)?;
    let conn = reopened.lock_conn()?;
    let wal_auto: i64 = conn.query_row("PRAGMA wal_autocheckpoint;", [], |r| r.get(0))?;
    assert_eq!(wal_auto, crate::SQLITE_WAL_AUTOCHECKPOINT_PAGES);

    let redundant: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'idx_items_pinned_updated'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    assert!(
        redundant.is_none(),
        "redundant v1 idx_items_pinned_updated must be dropped on migration"
    );

    for (idx_name, required_where) in [
        ("idx_items_group_updated", "WHERE group_id IS NOT NULL"),
        ("idx_items_source", "WHERE source_app_id IS NOT NULL"),
        ("idx_items_last_pasted", "WHERE last_pasted_at IS NOT NULL"),
    ] {
        let sql: String = conn.query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?1",
            params![idx_name],
            |r| r.get(0),
        )?;
        assert!(
            sql.contains(required_where),
            "{idx_name} must be upgraded to a partial sparse index ({required_where}), got: {sql}"
        );
    }
    Ok(())
}

#[test]
fn property_plain_text_ingest_preserves_formats_group_and_paste_queries_with_sparse_indexes()
-> TestResult {
    let dir = TempDirGuard::new("prop_sparse_index_queries")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;
    let group_id = store.taxonomy().create_group("Work", 1_000)?;

    let mut ids = Vec::new();
    for i in 0..48usize {
        let text = format!("plain clip payload #{i}");
        let hash = format!("hash_{i:04}");
        let rec = sample_text_rec(&hash, &text, 10_000 + i as i64, None);
        let id = store.clips().upsert_item(&rec)?;
        if i % 4 == 0 {
            store.taxonomy().assign_group(id, Some(group_id))?;
        }
        if i % 6 == 0 {
            let _ =
                store
                    .clips()
                    .record_paste_usage(id, Some("Terminal"), 20_000 + i as i64, false)?;
        }
        ids.push(id);
    }

    assert_eq!(store.clips().total_count()?, 48);
    let grouped =
        store
            .clips()
            .query_summary_rows_only(FilterTab::All, Some(group_id), false, 100)?;
    assert_eq!(grouped.len(), 12);
    for &id in &ids {
        let item = store.clips().get_item(id)?;
        assert!(
            !item.formats.is_empty(),
            "fresh insert must persist canonical item_formats for {id}"
        );
    }
    Ok(())
}
