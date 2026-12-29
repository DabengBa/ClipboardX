//! Characterization tests locking storage maintenance, merge, retention and CAS lifecycle behavior
//! as a refactor safety net. These tests are intentionally additive and assert only
//! externally observable contracts (database state, blob presence, returned values).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cbx_domain::NewFormatRecord;
use cbx_domain::{
    BlobStorePort, CANONICAL_MIME_TEXT_PLAIN, ClipKind, FilterTab, GroupId, RetentionPolicy,
    SmartSubtype, StorageError, SyncOpKind,
};
use cbx_storage::{BlobStore, HistoryStore, NewClipRecord, sha256_hex};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!(
            "cbx_storage_char_{label}_{}_{}",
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

fn open_store(
    dir: &TempDirGuard,
) -> Result<(HistoryStore, Arc<dyn BlobStorePort>), Box<dyn std::error::Error>> {
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), Arc::clone(&blobs))?;
    Ok((store, blobs))
}

fn text_record(tag: &str, text: &str, ts: i64, meta_json: &str) -> NewClipRecord {
    NewClipRecord {
        content_hash: sha256_hex(format!("{tag}:{text}").as_bytes()),
        kind: ClipKind::Text,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: text.to_string(),
        search_text: text.to_string(),
        pinyin_index: String::new(),
        thumb_ref: None,
        meta_json: meta_json.to_string(),
        source_app_name: Some("Editor".to_string()),
        source_app_id: None,
        byte_size: text.len() as u64,
        timestamp_ms: ts,
        formats: vec![NewFormatRecord::canonical_inline(
            CANONICAL_MIME_TEXT_PLAIN,
            text.as_bytes().to_vec(),
        )],
    }
}

fn blob_record(tag: &str, text: &str, blob_hash: &str, ts: i64) -> NewClipRecord {
    NewClipRecord {
        content_hash: sha256_hex(format!("{tag}:{text}").as_bytes()),
        kind: ClipKind::Text,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: text.to_string(),
        search_text: text.to_string(),
        pinyin_index: String::new(),
        thumb_ref: None,
        meta_json: "{}".to_string(),
        source_app_name: Some("Editor".to_string()),
        source_app_id: None,
        byte_size: text.len() as u64,
        timestamp_ms: ts,
        formats: vec![NewFormatRecord::canonical_blob(
            CANONICAL_MIME_TEXT_PLAIN,
            blob_hash.to_string(),
            text.len() as u64,
        )],
    }
}

// ---------------------------------------------------------------------------
// C1a: marker refresh / stale marker / marker-clear failure (RES-001 follow-up)
// ---------------------------------------------------------------------------

#[test]
fn characterization_reused_hash_marker_is_refreshed_and_stale_marker_expires() -> TestResult {
    use std::fs::OpenOptions;
    use std::time::{Duration, SystemTime};

    let dir = TempDirGuard::new("marker_refresh")?;
    let (store, blobs) = open_store(&dir)?;
    let root = dir.path().join("blobs");
    let payload = b"characterization reused-hash payload";
    let hash = blobs.put_bytes(payload)?;
    let marker = root.join(".pending").join(format!("{hash}.pending"));
    assert!(
        store.blobs().is_blob_pending(&hash),
        "fresh marker protects staged blob"
    );

    // Age the existing marker beyond the 600s grace window, then re-stage the same content.
    let old = SystemTime::now() - Duration::from_secs(7200);
    let file = OpenOptions::new().write(true).open(&marker)?;
    file.set_modified(old)?;
    drop(file);
    assert!(
        !store.blobs().is_blob_pending(&hash),
        "stale marker must not protect forever"
    );

    let restaged = blobs.put_bytes(payload)?;
    assert_eq!(restaged, hash, "same content must hash identically");
    assert!(
        store.blobs().is_blob_pending(&hash),
        "re-staging an existing hash must refresh the pending marker"
    );

    // With the marker stale again, sweep reclaims the unreferenced blob.
    let file = OpenOptions::new().write(true).open(&marker)?;
    file.set_modified(old)?;
    drop(file);
    let removed = store
        .retention()
        .sweep_orphan_blobs(&root, Duration::ZERO)?;
    assert_eq!(removed, 1);
    assert_eq!(blobs.blob_file_len(&hash), 0);
    Ok(())
}

#[cfg(windows)]
#[test]
fn characterization_commit_succeeds_when_marker_cleanup_is_blocked_and_gc_defers_reclaim()
-> TestResult {
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::Duration;

    let dir = TempDirGuard::new("clear_failure")?;
    let (store, blobs) = open_store(&dir)?;
    let root = dir.path().join("blobs");
    let staged = blobs.put_bytes(b"marker held open during commit")?;
    let marker = root.join(".pending").join(format!("{staged}.pending"));

    // Hold the marker without delete sharing so the post-commit cleanup cannot unlink it.
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&marker)?;
    let id = store
        .clips()
        .upsert_item(&blob_record("held", "held marker", &staged, 1_000))?;
    assert!(
        marker.exists(),
        "blocked marker cleanup must leave the marker file behind"
    );
    assert!(
        store.blobs().is_blob_pending(&staged),
        "a leftover fresh marker still reports pending"
    );

    // Even after the row is removed, GC skips the blob while the fresh marker remains.
    store.clips().delete_item(id)?;
    store
        .retention()
        .sweep_orphan_blobs(&root, Duration::ZERO)?;
    let staged_len = blobs.blob_file_len(&staged);
    assert!(
        staged_len > 0,
        "fresh leftover marker defers reclaim (documented baseline finding)"
    );

    drop(held);
    fs::remove_file(&marker)?;
    let removed = store
        .retention()
        .sweep_orphan_blobs(&root, Duration::ZERO)?;
    assert_eq!(
        removed, 1,
        "once the marker is gone the orphan blob is reclaimed"
    );
    assert_eq!(blobs.blob_file_len(&staged), 0);
    Ok(())
}

#[test]
fn characterization_lifecycle_lease_serializes_staging_until_released() -> TestResult {
    use std::sync::Arc as StdArc;
    use std::time::{Duration, Instant};

    let dir = TempDirGuard::new("lease_blocks")?;
    let blobs: StdArc<BlobStore> = StdArc::new(BlobStore::new(dir.path().join("blobs"))?);
    let lease = blobs.lock_blob_lifecycle()?;
    let start = Instant::now();
    let writer = StdArc::clone(&blobs);
    let handle = std::thread::spawn(move || {
        let res = writer.put_bytes(b"serialized staging writer");
        (res, start.elapsed())
    });
    std::thread::sleep(Duration::from_millis(250));
    drop(lease);
    let (result, waited) = handle.join().map_err(|_| "writer thread panicked")?;
    let hash = result?;
    assert_eq!(hash.len(), 64);
    assert!(
        waited >= Duration::from_millis(200),
        "staging must wait for the lifecycle lease, waited {waited:?}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// C1b: maintenance semantics (clear_unprotected, OTP purge, batch delete, pin compaction)
// ---------------------------------------------------------------------------

#[test]
fn characterization_clear_unprotected_preserves_favorite_pinned_grouped_tagged_and_reclaims_blobs()
-> TestResult {
    let dir = TempDirGuard::new("clear_unprotected")?;
    let (store, blobs) = open_store(&dir)?;

    let plain_blob = blobs.put_bytes(b"unprotected blob payload")?;
    let favorite_blob = blobs.put_bytes(b"favorite blob payload")?;
    let pinned_blob = blobs.put_bytes(b"pinned blob payload")?;
    let grouped_blob = blobs.put_bytes(b"grouped blob payload")?;
    let tagged_blob = blobs.put_bytes(b"tagged blob payload")?;

    let plain_id = store
        .clips()
        .upsert_item(&blob_record("plain", "plain", &plain_blob, 1_000))?;
    let favorite_id =
        store
            .clips()
            .upsert_item(&blob_record("fav", "fav", &favorite_blob, 1_001))?;
    let pinned_id = store
        .clips()
        .upsert_item(&blob_record("pin", "pin", &pinned_blob, 1_002))?;
    let grouped_id = store
        .clips()
        .upsert_item(&blob_record("grp", "grp", &grouped_blob, 1_003))?;
    let tagged_id = store
        .clips()
        .upsert_item(&blob_record("tag", "tag", &tagged_blob, 1_004))?;

    assert!(store.clips().toggle_favorite(favorite_id)?);
    assert_eq!(store.clips().pin_item(pinned_id)?, 1);
    let group_id = store.taxonomy().create_group("char-group", 1_010)?;
    store.taxonomy().assign_group(grouped_id, Some(group_id))?;
    assert_eq!(
        store
            .taxonomy()
            .add_item_tags(tagged_id, &["keep"], 1_010)?,
        1
    );

    let cleared = store.retention().clear_unprotected()?;
    assert_eq!(cleared, 1, "only the plain unprotected item is cleared");

    // Cleared item is tombstoned; protected items remain active.
    // Note: FilterTab::All excludes favorites by contract, so inspect export_all_items instead.
    let active = store.clips().export_all_items()?;
    let ids: Vec<i64> = active.iter().map(|i| i.summary.id.0).collect();
    assert!(!ids.contains(&plain_id.0));
    assert!(matches!(
        store.clips().get_item(plain_id),
        Err(StorageError::NotFound(_))
    ));
    for kept in [favorite_id, pinned_id, grouped_id, tagged_id] {
        assert!(
            ids.contains(&kept.0),
            "protected item {kept:?} must remain active"
        );
        assert!(store.clips().get_item(kept).is_ok());
    }

    // CAS blob of the cleared item is reclaimed; protected blobs survive.
    assert_eq!(blobs.blob_file_len(&plain_blob), 0);
    assert!(blobs.blob_file_len(&favorite_blob) > 0);
    assert!(blobs.blob_file_len(&pinned_blob) > 0);
    assert!(blobs.blob_file_len(&grouped_blob) > 0);
    assert!(blobs.blob_file_len(&tagged_blob) > 0);

    // Tombstone sync oplog was appended for the cleared item.
    let ops = store.sync_oplog().list_sync_oplog_since(0, 100)?;
    assert!(
        ops.iter()
            .any(|op| op.op_kind == SyncOpKind::Tombstone.as_str())
    );
    Ok(())
}

#[test]
fn characterization_purge_expired_otp_only_removes_old_unprotected_otp_entries() -> TestResult {
    let dir = TempDirGuard::new("purge_otp")?;
    let (store, blobs) = open_store(&dir)?;

    let otp_old = store.clips().upsert_item(&text_record(
        "otp_old",
        "111222",
        1_000,
        "{\"is_otp\":true}",
    ))?;
    let otp_new = store.clips().upsert_item(&text_record(
        "otp_new",
        "333444",
        5_000,
        "{\"is_otp\":true}",
    ))?;
    let otp_pinned = store.clips().upsert_item(&text_record(
        "otp_pin",
        "555666",
        1_000,
        "{\"is_otp\":true}",
    ))?;
    let plain_old = store
        .clips()
        .upsert_item(&text_record("plain_old", "not otp", 1_000, "{}"))?;
    assert_eq!(store.clips().pin_item(otp_pinned)?, 1);

    let purged = store.retention().purge_expired_otp(2_000)?;
    assert_eq!(purged, 1, "only the old unprotected OTP entry expires");

    let remaining = store
        .clips()
        .query_summaries(FilterTab::All, None, "", 100)?;
    let ids: Vec<i64> = remaining.iter().map(|i| i.id.0).collect();
    assert!(!ids.contains(&otp_old.0));
    assert!(ids.contains(&otp_new.0));
    assert!(ids.contains(&otp_pinned.0));
    assert!(ids.contains(&plain_old.0));
    // OTP entries are inline text, so no CAS blob is involved here; sanity check the store stays usable.
    assert!(
        store.retention().purge_expired_otp(2_000)? == 0,
        "second purge is a no-op"
    );
    assert_eq!(blobs.blob_file_len(&sha256_hex(b"111222")), 0);
    Ok(())
}

#[test]
fn characterization_batch_delete_deduplicates_compacts_pins_and_reclaims_only_orphans() -> TestResult
{
    let dir = TempDirGuard::new("batch_delete")?;
    let (store, blobs) = open_store(&dir)?;

    let shared = blobs.put_bytes(b"shared blob across two items")?;
    let only_a = blobs.put_bytes(b"blob only referenced by A")?;
    let only_b = blobs.put_bytes(b"blob only referenced by B")?;

    let id_a = store
        .clips()
        .upsert_item(&blob_record("a", "alpha", &shared, 1_000))?;
    let id_b = store
        .clips()
        .upsert_item(&blob_record("b", "beta", &shared, 1_001))?;
    let id_c = store
        .clips()
        .upsert_item(&blob_record("c", "gamma", &only_a, 1_002))?;
    let id_d = store
        .clips()
        .upsert_item(&blob_record("d", "delta", &only_b, 1_003))?;

    assert_eq!(store.clips().pin_item(id_a)?, 1);
    assert_eq!(store.clips().pin_item(id_c)?, 2);
    assert_eq!(store.clips().pin_item(id_b)?, 3);

    // Duplicate IDs in the request are processed once; a repeated call returns 0.
    let deleted = store
        .clips()
        .delete_items_batch(&[id_a, id_a, id_c, id_c])?;
    assert_eq!(deleted, 2);
    assert_eq!(
        store.clips().delete_items_batch(&[id_a, id_c])?,
        0,
        "already tombstoned"
    );

    // Remaining pins are compacted without gaps: B was slot 3 -> now slot 1.
    assert_eq!(store.clips().list_pinned_ids()?, vec![id_b]);
    // Shared blob survives through B; blobs referenced only by deleted rows are reclaimed.
    assert!(blobs.blob_file_len(&shared) > 0);
    assert_eq!(blobs.blob_file_len(&only_a), 0);
    assert!(
        blobs.blob_file_len(&only_b) > 0,
        "B still references only_b"
    );

    // Deleting B releases shared (now unreferenced) but only_b survives through D.
    assert_eq!(store.clips().delete_items_batch(&[id_b])?, 1);
    assert_eq!(blobs.blob_file_len(&shared), 0);
    assert!(
        blobs.blob_file_len(&only_b) > 0,
        "D still references only_b"
    );
    let remaining = store.clips().export_all_items()?;
    let ids: Vec<i64> = remaining.iter().map(|i| i.summary.id.0).collect();
    assert_eq!(ids, vec![id_d.0]);

    // Deleting D releases the last reference to only_b.
    assert_eq!(store.clips().delete_items_batch(&[id_d])?, 1);
    assert_eq!(blobs.blob_file_len(&only_b), 0);
    assert!(store.clips().export_all_items()?.is_empty());
    Ok(())
}

#[test]
fn characterization_two_stage_prune_moves_overflow_to_pending_then_tombstones_after_grace()
-> TestResult {
    let dir = TempDirGuard::new("prune_two_stage")?;
    let (store, blobs) = open_store(&dir)?;

    let mut ids = Vec::new();
    for i in 0..4u32 {
        let payload = format!("prune payload {i}");
        let hash = blobs.put_bytes(payload.as_bytes())?;
        let id = store.clips().upsert_item(&blob_record(
            &format!("prune{i}"),
            &payload,
            &hash,
            1_000 + i as i64,
        ))?;
        ids.push((id, hash));
    }
    // Keep the newest item pinned so the overflow targets the two oldest unprotected entries.
    let newest = ids[3].0;
    assert_eq!(store.clips().pin_item(newest)?, 1);

    let policy = RetentionPolicy {
        max_days: 0,
        max_items: 2,
        max_item_bytes: 0,
        ..RetentionPolicy::default()
    };
    let now_ms = 10_000_000_000i64;
    let outcome = store
        .retention()
        .prune_retention_returning_ids(&policy, now_ms)?;
    // Active unprotected items = 3 (newest pinned is exempt), max_items = 2 -> 1 overflows to pending.
    assert_eq!(
        outcome.affected_count, 1,
        "only one unprotected item overflows the limit"
    );
    assert_eq!(outcome.removed_active_ids, vec![ids[0].0]);
    let stats = store.retention().pending_eviction_stats()?;
    assert_eq!(stats.item_count, 1);
    // Pending-eviction item still has its blob until the grace period passes.
    assert!(blobs.blob_file_len(&ids[0].1) > 0);

    // Within the 72h grace window nothing is tombstoned.
    let again = store
        .retention()
        .prune_retention_returning_ids(&policy, now_ms + 60_000)?;
    assert_eq!(again.affected_count, 0);

    // After the grace window the pending item is physically tombstoned and its blob reclaimed.
    let after_grace = now_ms + cbx_storage::PENDING_EVICTION_GRACE_MS + 1_000;
    let final_outcome = store
        .retention()
        .prune_retention_returning_ids(&policy, after_grace)?;
    assert_eq!(final_outcome.affected_count, 1);
    assert_eq!(store.retention().pending_eviction_stats()?.item_count, 0);
    assert_eq!(
        blobs.blob_file_len(&ids[0].1),
        0,
        "tombstoned blob must be reclaimed"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// C1c: merge semantics (same-plain progressive merge, source app compatibility, metadata preservation)
// ---------------------------------------------------------------------------

#[test]
fn characterization_same_plain_merge_preserves_metadata_and_rejects_incompatible_source_app()
-> TestResult {
    let dir = TempDirGuard::new("merge")?;
    let (store, _blobs) = open_store(&dir)?;

    let plain = "hello merged";
    let first = text_record("m1", plain, 1_000, "{}");
    let first_out = store.clips().ingest_record(
        &first,
        Some(plain),
        cbx_storage::SAME_PLAIN_MERGE_WINDOW_MS,
        true,
    )?;
    assert!(first_out.was_newly_created);
    let first_id = first_out.id;
    // Make the first item pinned + favorited + aliased + tagged to prove merge preserves user metadata.
    assert_eq!(store.clips().pin_item(first_id)?, 1);
    assert!(store.clips().toggle_favorite(first_id)?);
    store.clips().update_alias(first_id, "my-alias")?;
    store
        .taxonomy()
        .set_item_tags(first_id, &["keep".to_string()], 1_050)?;

    // Same plain text from the same source app within the merge window merges into the first item.
    let mut second = text_record("m2", plain, 1_500, "{}");
    second.source_app_name = Some("Editor".to_string());
    let second_out = store.clips().ingest_record(
        &second,
        Some(plain),
        cbx_storage::SAME_PLAIN_MERGE_WINDOW_MS,
        true,
    )?;
    assert_eq!(
        second_out.id, first_id,
        "same-plain re-copy must merge into the existing row"
    );
    assert!(!second_out.was_newly_created);
    let merged = store.clips().get_item(first_id)?;
    assert!(
        merged.summary.is_favorite,
        "merge must preserve favorite flag"
    );
    assert_eq!(
        merged.summary.alias, "my-alias",
        "merge must preserve alias"
    );
    assert_eq!(
        merged.summary.pin_order,
        Some(1),
        "merge must preserve pin slot"
    );
    assert_eq!(
        merged.summary.tags,
        vec!["keep".to_string()],
        "merge must preserve tags"
    );
    assert_eq!(
        store.clips().total_count()?,
        1,
        "merge must not create a second active row"
    );

    // A different source app is not compatible and must create a separate row.
    let mut other_app = text_record("m3", plain, 1_600, "{}");
    other_app.source_app_name = Some("Terminal".to_string());
    let other_out = store.clips().ingest_record(
        &other_app,
        Some(plain),
        cbx_storage::SAME_PLAIN_MERGE_WINDOW_MS,
        true,
    )?;
    assert_ne!(
        other_out.id, first_id,
        "incompatible source app must not merge"
    );
    assert_eq!(store.clips().total_count()?, 2);
    Ok(())
}

#[test]
fn characterization_group_lifecycle_rename_conflict_delete_and_ungroup_sync_ops() -> TestResult {
    let dir = TempDirGuard::new("groups")?;
    let (store, _blobs) = open_store(&dir)?;

    // validate_group_name rejects empty, control characters, and overlong names.
    assert!(matches!(
        cbx_storage::validate_group_name("   "),
        Err(StorageError::Database(_))
    ));
    assert!(matches!(
        cbx_storage::validate_group_name("a\u{0007}b"),
        Err(StorageError::Database(_))
    ));
    assert_eq!(cbx_storage::validate_group_name("  work  ")?, "work");

    let id = store
        .clips()
        .upsert_item(&text_record("g1", "grouped clip", 1_000, "{}"))?;
    let work = store.taxonomy().create_group("work", 1_000)?;
    let personal = store.taxonomy().create_group("personal", 1_001)?;
    // Creating the same name again is idempotent.
    assert_eq!(store.taxonomy().create_group("work", 1_002)?, work);
    assert_eq!(store.taxonomy().list_groups()?.len(), 2);

    store.taxonomy().assign_group(id, Some(work))?;
    // Renaming to an existing name conflicts.
    assert!(matches!(
        store.taxonomy().rename_group(work, "personal"),
        Err(StorageError::Conflict(_))
    ));
    // Renaming a missing group is NotFound.
    assert!(matches!(
        store.taxonomy().rename_group(GroupId(99_999), "x"),
        Err(StorageError::NotFound(_))
    ));
    // Rename emits a metadata oplog entry for the assigned active item.
    let before_ops = store.sync_oplog().list_sync_oplog_since(0, 1000)?.len();
    assert_eq!(store.taxonomy().rename_group(work, "office")?, "office");
    let after_ops = store.sync_oplog().list_sync_oplog_since(0, 1000)?.len();
    assert!(
        after_ops > before_ops,
        "rename_group must append metadata sync ops for members"
    );

    // Deleting a group ungroups its members and emits metadata oplog for them.
    let before_delete = store.sync_oplog().list_sync_oplog_since(0, 1000)?.len();
    store.taxonomy().delete_group(work)?;
    let after_delete = store.sync_oplog().list_sync_oplog_since(0, 1000)?.len();
    assert!(
        after_delete > before_delete,
        "delete_group must append metadata sync ops"
    );
    let item = store.clips().get_item(id)?;
    assert_eq!(
        item.summary.group_id, None,
        "deleted group must ungroup its members"
    );
    let names: Vec<String> = store
        .taxonomy()
        .list_groups()?
        .into_iter()
        .map(|g| g.name)
        .collect();
    assert_eq!(names, vec!["personal".to_string()]);
    assert_ne!(personal.0, 0);
    Ok(())
}

#[test]
fn characterization_update_text_record_and_ocr_text_update_search_and_clear_derived_on_edit()
-> TestResult {
    let dir = TempDirGuard::new("update_text")?;
    let (store, _blobs) = open_store(&dir)?;
    let id = store
        .clips()
        .upsert_item(&text_record("u1", "original text", 1_000, "{}"))?;

    // Updating text rewrites searchable content and appends a sync op.
    let before = store.sync_oplog().list_sync_oplog_since(0, 1000)?.len();
    let updated = text_record("u1b", "rewritten content", 2_000, "{}");
    let surviving = store.clips().update_text_record(id, &updated)?;
    assert_eq!(surviving, id);
    let after = store.sync_oplog().list_sync_oplog_since(0, 1000)?.len();
    assert!(after > before, "text update must append a sync op");
    let item = store.clips().get_item(id)?;
    assert_eq!(item.summary.preview_text, "rewritten content");
    let found = store
        .clips()
        .query_summaries(FilterTab::All, None, "", 100)?;
    assert!(found.iter().any(|i| i.id == id));

    // OCR text can be attached and later cleared without touching the primary text.
    store.clips().update_ocr_text(id, "ocr-derived words")?;
    let with_ocr = store.clips().get_item(id)?;
    assert_eq!(with_ocr.summary.preview_text, "rewritten content");
    assert_eq!(with_ocr.summary.ocr_text, "ocr-derived words");
    store.clips().update_ocr_text(id, "")?;
    let cleared = store.clips().get_item(id)?;
    assert_eq!(cleared.summary.preview_text, "rewritten content");
    assert_eq!(cleared.summary.ocr_text, "");
    Ok(())
}

// ---------------------------------------------------------------------------
// R-01: lifecycle lease reentrancy, marker error propagation and cleanup observability
// ---------------------------------------------------------------------------

#[test]
fn r01_lifecycle_lease_is_reentrant_on_same_thread_and_excludes_other_threads() -> TestResult {
    use std::sync::Arc as StdArc;
    use std::time::{Duration, Instant};

    let dir = TempDirGuard::new("lease_reentrant")?;
    let blobs: StdArc<BlobStore> = StdArc::new(BlobStore::new(dir.path().join("blobs"))?);
    // Outer lease on this thread.
    let outer = blobs.lock_blob_lifecycle()?;
    // Nested acquisitions on the same thread must succeed immediately instead of deadlocking on
    // the non-reentrant OS file lock (e.g. GC lease held while staging inline images).
    let started = Instant::now();
    let nested_a = blobs.lock_blob_lifecycle()?;
    let nested_b = blobs.lock_blob_lifecycle()?;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "nested acquisition must not block"
    );

    // Another thread still contends on the OS lock while any lease on this thread is alive.
    let start = Instant::now();
    let probe = StdArc::clone(&blobs);
    let handle = std::thread::spawn(move || {
        let res = probe.lock_blob_lifecycle();
        (res.is_ok(), start.elapsed())
    });
    std::thread::sleep(Duration::from_millis(200));
    drop(nested_b);
    drop(nested_a);
    std::thread::sleep(Duration::from_millis(100));
    // Outer lease is still held, so the other thread must still be waiting.
    drop(outer);
    let (ok, waited) = handle.join().map_err(|_| "probe thread panicked")?;
    assert!(ok);
    assert!(
        waited >= Duration::from_millis(250),
        "other thread must wait for outer lease, waited {waited:?}"
    );

    // After the outer lease drops, the same thread can acquire again without leftover depth.
    let again = blobs.lock_blob_lifecycle()?;
    drop(again);
    Ok(())
}

#[test]
fn r01_mark_blob_pending_propagates_marker_open_failure() -> TestResult {
    let dir = TempDirGuard::new("marker_error")?;
    let root = dir.path().join("blobs");
    let blobs = BlobStore::new(root.clone())?;
    let payload = b"marker open failure payload";
    let hash = sha256_hex(payload);
    // Make the marker path a directory so creating/opening the marker file must fail.
    let marker = root.join(".pending").join(format!("{hash}.pending"));
    fs::create_dir_all(&marker)?;
    let res = blobs.put_bytes(payload);
    assert!(
        matches!(res, Err(StorageError::BlobIo(_))),
        "marker failure must surface as BlobIo, got {res:?}"
    );
    assert_eq!(
        blobs.blob_file_len(&hash),
        0,
        "blob is not written when its marker cannot be published"
    );
    // Cleanup: remove the blocking directory so TempDirGuard can remove the tree.
    fs::remove_dir(&marker)?;
    Ok(())
}

#[cfg(windows)]
#[test]
fn r01_marker_cleanup_failure_is_observable_and_does_not_break_commit() -> TestResult {
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::Duration;

    let dir = TempDirGuard::new("cleanup_observable")?;
    let (store, blobs) = open_store(&dir)?;
    let root = dir.path().join("blobs");
    let staged = blobs.put_bytes(b"cleanup observability payload")?;
    let marker = root.join(".pending").join(format!("{staged}.pending"));
    // Hold the marker without delete sharing so post-commit cleanup cannot remove it.
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&marker)?;
    let id = store
        .clips()
        .upsert_item(&blob_record("obs", "observable", &staged, 1_000))?;
    assert!(marker.exists());
    // The row is committed and readable even though marker cleanup failed.
    assert!(store.clips().get_item(id).is_ok());
    // While the fresh marker survives, GC defers reclaim even after the row is deleted.
    store.clips().delete_item(id)?;
    assert!(
        blobs.blob_file_len(&staged) > 0,
        "fresh leftover marker defers reclaim"
    );
    drop(held);
    fs::remove_file(&marker)?;
    let removed = store
        .retention()
        .sweep_orphan_blobs(&root, Duration::ZERO)?;
    assert_eq!(removed, 1);
    assert_eq!(blobs.blob_file_len(&staged), 0);
    Ok(())
}

#[test]
fn r04_lifecycle_lock_acquisition_times_out_when_held_by_another_thread() -> TestResult {
    use std::sync::Arc as StdArc;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let dir = TempDirGuard::new("lease_timeout")?;
    let blobs: StdArc<BlobStore> = StdArc::new(BlobStore::new(dir.path().join("blobs"))?);
    let holder = StdArc::clone(&blobs);
    let (locked_tx, locked_rx) = mpsc::channel::<bool>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let handle = std::thread::spawn(move || {
        let lease = holder.lock_blob_lifecycle().ok();
        let _ = locked_tx.send(lease.is_some());
        let _ = release_rx.recv();
        drop(lease);
    });
    match locked_rx.recv() {
        Ok(true) => {}
        _ => return Err("holder did not acquire the lifecycle lease".into()),
    }
    let started = Instant::now();
    let res = blobs.lock_blob_lifecycle_with_timeout(Duration::from_millis(120));
    let elapsed = started.elapsed();
    assert!(
        matches!(res, Err(StorageError::BlobIo(_))),
        "contended acquisition must time out as BlobIo"
    );
    if let Err(StorageError::BlobIo(detail)) = &res {
        assert!(
            detail.message().contains("timed out"),
            "unexpected timeout detail: {}",
            detail.message()
        );
    }
    assert!(
        elapsed >= Duration::from_millis(100),
        "must actually wait for the timeout, waited {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "bounded wait must not hang, waited {elapsed:?}"
    );
    let _ = release_tx.send(());
    let _ = handle.join();
    // After the holder releases, acquisition succeeds again on this thread.
    let again = blobs.lock_blob_lifecycle_with_timeout(Duration::from_millis(500))?;
    drop(again);
    Ok(())
}
