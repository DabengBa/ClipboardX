use cbx_domain::NewFormatRecord;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cbx_domain::{
    BlobStorePort, CANONICAL_MIME_IMAGE_PNG, CANONICAL_MIME_TEXT_HTML, CANONICAL_MIME_TEXT_PLAIN,
    CapturedNativeFormat, ClipKind, ClipboardPayload, FilterTab, OsKind, SmartSubtype,
};
use proptest::prelude::*;
use rusqlite::Connection;

use super::*;
use crate::crypto::{BlobStore, sha256_hex};
use crate::history_merge::SAME_PLAIN_MERGE_WINDOW_MS;
use crate::history_repo::{HistoryStore, NewClipRecord};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!(
            "cbx_evict_pool_{label}_{}_{}",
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

fn make_plain_record(plain: &str, app: &str, ts: i64) -> NewClipRecord {
    NewClipRecord {
        content_hash: sha256_hex(plain.as_bytes()),
        kind: ClipKind::Text,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: plain.to_owned(),
        search_text: plain.to_owned(),
        pinyin_index: String::new(),
        thumb_ref: None,
        meta_json: "{}".to_owned(),
        source_app_name: Some(app.to_owned()),
        source_app_id: None,
        byte_size: plain.len() as u64,
        timestamp_ms: ts,
        formats: vec![NewFormatRecord::canonical_inline(
            CANONICAL_MIME_TEXT_PLAIN,
            plain.as_bytes().to_vec(),
        )],
    }
}

#[test]
fn counterexample_reingest_duplicate_and_progressive_merge_preserve_item_tags_and_protect_from_eviction()
-> TestResult {
    let dir = TempDirGuard::new("reingest_merge_tags")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

    let plain = "critical tagged architecture snippet";
    let first_out = store.clips().ingest_record(
        &make_plain_record(plain, "Editor", 1_000),
        Some(plain),
        SAME_PLAIN_MERGE_WINDOW_MS,
        true,
    )?;
    assert!(first_out.was_newly_created);
    let item_id = first_out.id;

    // Attach `#important` tag via set_item_tags.
    let assigned = store
        .taxonomy()
        .set_item_tags(item_id, &["#important".to_owned()], 1_050)?;
    assert_eq!(assigned, vec!["important".to_owned()]);

    // 1. Progressive `<= 650ms` HTML rich-format merge with identical plain text must keep `#important`.
    let html = "<pre><code>critical tagged architecture snippet</code></pre>";
    let rich_json = json!({ "plain": plain, "html": html, "rtf": null }).to_string();
    let rich_rec = NewClipRecord {
        content_hash: sha256_hex(rich_json.as_bytes()),
        kind: ClipKind::RichText,
        subtype: SmartSubtype::Code,
        detected_lang: None,
        preview_text: plain.to_owned(),
        search_text: plain.to_owned(),
        pinyin_index: String::new(),
        thumb_ref: None,
        meta_json: "{}".to_owned(),
        source_app_name: Some("Editor".to_owned()),
        source_app_id: None,
        byte_size: rich_json.len() as u64,
        timestamp_ms: 1_250,
        formats: vec![
            NewFormatRecord::canonical_inline(CANONICAL_MIME_TEXT_PLAIN, plain.as_bytes().to_vec()),
            NewFormatRecord::canonical_inline(CANONICAL_MIME_TEXT_HTML, html.as_bytes().to_vec()),
        ],
    };
    let merged_out =
        store
            .clips()
            .ingest_record(&rich_rec, Some(plain), SAME_PLAIN_MERGE_WINDOW_MS, true)?;
    assert_eq!(merged_out.id, item_id);
    assert!(!merged_out.was_newly_created);
    assert_eq!(
        store.clips().get_item(item_id)?.summary.tags,
        vec!["important".to_owned()]
    );

    // 2. Subsequent exact-duplicate re-copy and within-window plain re-copy must also keep `#important`.
    let mut dup_rich = rich_rec.clone();
    dup_rich.timestamp_ms = 5_000;
    let dup_out =
        store
            .clips()
            .ingest_record(&dup_rich, Some(plain), SAME_PLAIN_MERGE_WINDOW_MS, true)?;
    assert_eq!(dup_out.id, item_id);
    assert_eq!(
        store.clips().get_item(item_id)?.summary.tags,
        vec!["important".to_owned()]
    );

    let plain_followup = store.clips().ingest_record(
        &make_plain_record(plain, "Editor", 5_200),
        Some(plain),
        SAME_PLAIN_MERGE_WINDOW_MS,
        true,
    )?;
    assert_eq!(plain_followup.id, item_id);
    assert_eq!(
        store.clips().get_item(item_id)?.summary.tags,
        vec!["important".to_owned()]
    );

    // 3. Insert newer untagged ordinary items and prune with `max_items = 1`:
    //    the older `#important` item must remain 100% exempt and active!
    let _untagged_1 =
        store
            .clips()
            .upsert_item(&make_plain_record("ephemeral 1", "Notes", 10_000))?;
    let untagged_2 =
        store
            .clips()
            .upsert_item(&make_plain_record("ephemeral 2", "Notes", 20_000))?;

    let strict_policy = RetentionPolicy {
        max_days: 0,
        max_items: 1,
        max_item_bytes: 1024 * 1024,
        ..RetentionPolicy::default()
    };
    let evicted = store.retention().prune_retention(&strict_policy, 30_000)?;
    assert_eq!(evicted, 1);
    assert_eq!(store.retention().pending_eviction_stats()?.item_count, 1);

    let surviving_tagged = store.clips().get_item(item_id)?;
    assert_eq!(surviving_tagged.summary.tags, vec!["important".to_owned()]);
    assert!(store.clips().get_item(untagged_2).is_ok());
    assert_eq!(
        store.taxonomy().list_all_tags()?,
        vec![TagSummary {
            name: "important".to_owned(),
            item_count: 1,
        }]
    );

    Ok(())
}

fn verify_immediate_purge_deletes_extra_blob(
    store: &HistoryStore,
    blobs: &Arc<dyn BlobStorePort>,
    policy: &RetentionPolicy,
    prune_at_ms: i64,
) -> TestResult {
    // Also verify immediate `purge_pending_eviction_now` deletes blobs without waiting 72h.
    let extra_blob = blobs.put_uncompressed_bytes(b"immediate-purge-blob-payload")?;
    let extra_id = store.clips().upsert_item(&NewClipRecord {
        content_hash: sha256_hex(b"immediate-purge-item"),
        kind: ClipKind::Text,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: "older purge target".to_owned(),
        search_text: "older purge target".to_owned(),
        pinyin_index: String::new(),
        thumb_ref: None,
        meta_json: "{}".to_owned(),
        source_app_name: None,
        source_app_id: None,
        byte_size: 28,
        timestamp_ms: 1_500,
        formats: vec![NewFormatRecord::canonical_blob(
            CANONICAL_MIME_TEXT_PLAIN,
            extra_blob.clone(),
            28,
        )],
    })?;
    assert_eq!(store.retention().prune_retention(policy, prune_at_ms)?, 1);
    assert!(store.clips().get_item(extra_id).is_err());
    assert!(blobs.get_bytes(&extra_blob).is_ok());

    assert_eq!(
        store
            .retention()
            .purge_pending_eviction_now(prune_at_ms + 100)?,
        1
    );
    assert_eq!(store.retention().pending_eviction_stats()?.item_count, 0);
    assert!(blobs.get_bytes(&extra_blob).is_err());
    Ok(())
}

#[test]
fn two_stage_pending_eviction_preserves_multiformat_blobs_allows_lossless_restore_and_gcs_after_grace()
-> TestResult {
    let dir = TempDirGuard::new("two_stage_multiformat_gc")?;
    let db_path = dir.path().join("history.db");
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&db_path, Arc::clone(&blobs))?;

    // 1. Persist a multi-format RichText + large Windows native blob item and a blob-backed Image item.
    let native_stream: Vec<u8> = (0..(80 * 1024))
        .map(|i| ((i * 17 + 3) & 0xFF) as u8)
        .collect();
    let native_blob_hash = blobs.put_bytes(&native_stream)?;
    let rich_plain = "Sheet1!A1:B2";
    let rich_html = "<table><tr><td>42</td></tr></table>";
    let rich_json = json!({ "plain": rich_plain, "html": rich_html, "rtf": null }).to_string();
    let rich_id = store.clips().upsert_item(&NewClipRecord {
        content_hash: sha256_hex(rich_json.as_bytes()),
        kind: ClipKind::RichText,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: rich_plain.to_owned(),
        search_text: rich_plain.to_owned(),
        pinyin_index: String::new(),
        thumb_ref: None,
        meta_json: "{}".to_owned(),
        source_app_name: Some("Calc".to_owned()),
        source_app_id: None,
        byte_size: rich_json.len() as u64,
        timestamp_ms: 1_000,
        formats: vec![
            NewFormatRecord::canonical_inline(
                CANONICAL_MIME_TEXT_PLAIN,
                rich_plain.as_bytes().to_vec(),
            ),
            NewFormatRecord::canonical_inline(
                CANONICAL_MIME_TEXT_HTML,
                rich_html.as_bytes().to_vec(),
            ),
            NewFormatRecord::native_blob(
                OsKind::Windows,
                "Biff12",
                native_blob_hash.clone(),
                native_stream.len() as u64,
            ),
        ],
    })?;

    let fake_png_bytes: Vec<u8> = b"\x89PNG\r\n\x1a\nsynthetic-image-payload-bytes".to_vec();
    let img_blob_hash = blobs.put_uncompressed_bytes(&fake_png_bytes)?;
    let thumb_bytes: Vec<u8> = b"synthetic-thumbnail-bytes".to_vec();
    let thumb_blob_hash = blobs.put_uncompressed_bytes(&thumb_bytes)?;
    let img_id = store.clips().upsert_item(&NewClipRecord {
        content_hash: sha256_hex(&fake_png_bytes),
        kind: ClipKind::Image,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: "Image 100x80".to_owned(),
        search_text: "image 100x80".to_owned(),
        pinyin_index: String::new(),
        thumb_ref: Some(thumb_blob_hash.clone()),
        meta_json: r#"{"width":100,"height":80}"#.to_owned(),
        source_app_name: Some("Capture".to_owned()),
        source_app_id: None,
        byte_size: fake_png_bytes.len() as u64,
        timestamp_ms: 2_000,
        formats: vec![NewFormatRecord::canonical_blob(
            CANONICAL_MIME_IMAGE_PNG,
            img_blob_hash.clone(),
            fake_png_bytes.len() as u64,
        )],
    })?;

    // Newer item pushes both `rich_id` and `img_id` past `max_items = 1`.
    let newest_id =
        store
            .clips()
            .upsert_item(&make_plain_record("newest keep", "Editor", 5_000))?;

    let policy = RetentionPolicy {
        max_days: 0,
        max_items: 1,
        max_item_bytes: 10 * 1024 * 1024,
        ..RetentionPolicy::default()
    };
    let t0 = 10_000;
    assert_eq!(store.retention().prune_retention(&policy, t0)?, 2);

    // Stage 1 verification: hidden from active queries, tracked in `pending_eviction_stats`,
    // and all CAS blobs remain untouched on disk.
    assert_eq!(store.clips().total_count()?, 1);
    assert!(store.clips().get_item(rich_id).is_err());
    assert!(store.clips().get_item(img_id).is_err());
    assert!(store.clips().get_item(newest_id).is_ok());

    let stats = store.retention().pending_eviction_stats()?;
    assert_eq!(stats.item_count, 2);
    assert!(stats.total_bytes >= native_stream.len() as u64);
    assert_eq!(stats.oldest_evicted_at_ms, Some(t0));
    assert_eq!(blobs.get_bytes(&native_blob_hash)?, native_stream);
    assert_eq!(blobs.get_bytes(&img_blob_hash)?, fake_png_bytes);
    assert_eq!(blobs.get_bytes(&thumb_blob_hash)?, thumb_bytes);

    // Lossless restoration brings both multi-format and image records back with 100% fidelity.
    assert_eq!(store.retention().restore_all_pending_eviction(t0 + 500)?, 2);
    assert_eq!(store.retention().pending_eviction_stats()?.item_count, 0);
    assert_eq!(store.clips().total_count()?, 3);

    let restored_batch = store
        .clips()
        .load_write_batch(rich_id, false, Some(OsKind::Windows))?;
    assert_eq!(
        restored_batch.primary,
        ClipboardPayload::RichText {
            plain: rich_plain.to_owned(),
            html: Some(rich_html.to_owned()),
            rtf: None,
        }
    );
    assert_eq!(
        restored_batch.native_formats,
        vec![CapturedNativeFormat {
            os_kind: OsKind::Windows,
            format_name: "Biff12".to_owned(),
            bytes: native_stream.clone(),
        }]
    );
    let restored_img_batch = store.clips().load_write_batch(img_id, false, None)?;
    let plain_requested = store
        .clips()
        .load_write_batch(img_id, true, Some(OsKind::Linux))?;
    assert_eq!(plain_requested.primary, restored_img_batch.primary);
    assert_eq!(
        restored_img_batch.primary,
        ClipboardPayload::Image {
            png_bytes: fake_png_bytes.clone(),
            width: 100,
            height: 80,
        }
    );

    // Evict again at `t1`, then advance past `t1 + PENDING_EVICTION_GRACE_MS + 1` -> Stage 2 tombstones & GCs blobs!
    let t1 = 50_000;
    assert_eq!(store.retention().prune_retention(&policy, t1)?, 2);
    assert_eq!(store.retention().pending_eviction_stats()?.item_count, 2);

    // Within grace period: 0 additional items affected, blobs still preserved.
    assert_eq!(
        store
            .retention()
            .prune_retention(&policy, t1 + PENDING_EVICTION_GRACE_MS - 1)?,
        0
    );
    assert_eq!(store.retention().pending_eviction_stats()?.item_count, 2);
    assert!(blobs.get_bytes(&native_blob_hash).is_ok());

    // Past 72h grace period: Stage 2 converts both to tombstones and deletes unreferenced `.blob` files.
    let expired_gc = store
        .retention()
        .prune_retention(&policy, t1 + PENDING_EVICTION_GRACE_MS + 1)?;
    assert_eq!(expired_gc, 2);
    assert_eq!(store.retention().pending_eviction_stats()?.item_count, 0);
    assert!(blobs.get_bytes(&native_blob_hash).is_err());
    assert!(blobs.get_bytes(&img_blob_hash).is_err());
    assert!(blobs.get_bytes(&thumb_blob_hash).is_err());

    let raw_conn = Connection::open(&db_path)?;
    for evicted_id in [rich_id.0, img_id.0] {
        let state: String = raw_conn.query_row(
            "SELECT lifecycle_state FROM clip_items WHERE id = ?1",
            params![evicted_id],
            |r| r.get(0),
        )?;
        assert_eq!(state, "tombstone");
    }

    verify_immediate_purge_deletes_extra_blob(
        &store,
        &blobs,
        &policy,
        t1 + PENDING_EVICTION_GRACE_MS + 100,
    )?;

    let _ = FilterTab::All;
    Ok(())
}

#[test]
fn counterexample_multibatch_prune_retention_converges_and_deduplicates_affected_ids() -> TestResult
{
    let dir = TempDirGuard::new("multibatch_prune")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

    let total = PRUNE_RETENTION_STAGE1_BATCH_LIMIT + 140;
    let keep = 20usize;
    let mut protected_id = ClipItemId(0);
    for idx in 0..total {
        let id = store.clips().upsert_item(&make_plain_record(
            &format!("batch-item-{idx}"),
            "Editor",
            10_000 + idx as i64,
        ))?;
        if idx == 0 {
            store.clips().toggle_favorite(id)?;
            protected_id = id;
        }
    }

    let policy = RetentionPolicy {
        max_days: 0,
        max_items: keep as u32,
        max_item_bytes: 1024 * 1024,
        ..RetentionPolicy::default()
    };
    let outcome = store
        .retention()
        .prune_retention_returning_ids(&policy, 900_000)?;
    let expected_evicted = total - 1 - keep;
    assert_eq!(outcome.removed_active_ids.len(), expected_evicted);
    assert_eq!(outcome.affected_count, expected_evicted);
    assert_eq!(store.clips().total_count()?, (keep + 1) as u64);
    assert!(store.clips().get_item(protected_id).is_ok());
    assert_eq!(
        store.retention().pending_eviction_stats()?.item_count,
        MAX_PENDING_EVICTION_POOL_ITEMS as u64
    );
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]
    #[test]
    fn proptest_two_stage_eviction_exempts_protected_items_and_restores_losslessly(
        flags in prop::collection::vec((0u8..5, 1u16..1000), 6..24),
        max_items in 1u32..5,
    ) {
        let Ok(dir) = TempDirGuard::new("prop_evict") else {
            return Err(TestCaseError::fail("temp dir creation failed"));
        };
        let Ok(blob_store) = BlobStore::new(dir.path().join("blobs")) else {
            return Err(TestCaseError::fail("blob store creation failed"));
        };
        let blobs: Arc<dyn BlobStorePort> = Arc::new(blob_store);
        let Ok(store) = HistoryStore::open(&dir.path().join("history.db"), blobs) else {
            return Err(TestCaseError::fail("history store open failed"));
        };
        let Ok(gid) = store.taxonomy().create_group("ProtectedGroup", 500) else {
            return Err(TestCaseError::fail("group creation failed"));
        };

        let mut protected_ids = BTreeSet::new();
        let total_inserted = flags.len();

        for (idx, (protection_kind, salt)) in flags.into_iter().enumerate() {
            let text = format!("prop-entry-{idx}-{salt}");
            let ts = 1_000 + (idx as i64) * 10;
            let Ok(id) = store.clips().upsert_item(&make_plain_record(&text, "PropApp", ts)) else {
                return Err(TestCaseError::fail("upsert failed"));
            };
            match protection_kind {
                1 => {
                    let _ = store.clips().toggle_favorite(id);
                    protected_ids.insert(id);
                }
                2 => {
                    let _ = store.clips().pin_item(id);
                    protected_ids.insert(id);
                }
                3 => {
                    let _ = store.taxonomy().assign_group(id, Some(gid));
                    protected_ids.insert(id);
                }
                4 => {
                    let _ = store.taxonomy().set_item_tags(id, &["#shield".to_owned()], ts + 1);
                    protected_ids.insert(id);
                }
                _ => {}
            }
        }

        let policy = RetentionPolicy {
            max_days: 0,
            max_items,
            max_item_bytes: 1024 * 1024,
            ..RetentionPolicy::default()
        };
        let Ok(evicted) = store.retention().prune_retention(&policy, 50_000) else {
            return Err(TestCaseError::fail("prune_retention failed"));
        };

        // Every protected item must remain active.
        for &pid in &protected_ids {
            prop_assert!(store.clips().get_item(pid).is_ok());
        }

        let Ok(stats) = store.retention().pending_eviction_stats() else {
            return Err(TestCaseError::fail("stats failed"));
        };
        prop_assert_eq!(stats.item_count as usize, evicted);

        // Restoring all pending-eviction records must bring active total_count back to 100%.
        let Ok(restored) = store.retention().restore_all_pending_eviction(51_000) else {
            return Err(TestCaseError::fail("restore failed"));
        };
        prop_assert_eq!(restored, evicted);
        let Ok(active_after_restore) = store.clips().total_count() else {
            return Err(TestCaseError::fail("total_count failed"));
        };
        prop_assert_eq!(active_after_restore as usize, total_inserted);
    }
}

#[test]
fn counterexample_batch_add_item_tags_rolls_back_all_tags_when_second_tag_fails() -> TestResult {
    let dir = TempDirGuard::new("atomic_batch_tags")?;
    let db_path = dir.path().join("history.db");
    let blobs = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&db_path, blobs)?;

    let rec = make_plain_record("batch-tag-target", "UnitTest", 1_700_000_000_000);
    let clip_id = store.clips().upsert_item(&rec)?;

    // Install a SQLite trigger that rejects linking the second tag (`forbidden-second`) so we
    // verify the first tag (`alpha`) is rolled back within the same transaction.
    let raw_conn = Connection::open(&db_path)?;
    raw_conn.execute_batch(
        "CREATE TRIGGER reject_second_tag
         BEFORE INSERT ON item_tags
         WHEN (SELECT name FROM tags WHERE id = NEW.tag_id) = 'forbidden-second'
         BEGIN
             SELECT RAISE(ABORT, 'simulated second tag write failure');
         END;",
    )?;

    let err =
        store
            .taxonomy()
            .add_item_tags(clip_id, &["alpha", "forbidden-second"], 1_700_000_005_000);
    assert!(
        err.is_err(),
        "batch tag insertion must fail when any tag write fails"
    );
    assert!(
        store.taxonomy().list_item_tags(clip_id)?.is_empty(),
        "first tag must be rolled back atomically when second tag fails"
    );

    // Removing the fault trigger allows the full batch to commit cleanly.
    raw_conn.execute_batch("DROP TRIGGER reject_second_tag;")?;
    let inserted = store.taxonomy().add_item_tags(
        clip_id,
        &["alpha", "ALPHA", "forbidden-second"],
        1_700_000_006_000,
    )?;
    assert_eq!(inserted, 2);
    assert_eq!(
        store.taxonomy().list_item_tags(clip_id)?,
        vec!["alpha".to_owned(), "forbidden-second".to_owned()]
    );

    Ok(())
}

fn make_image_record(
    blobs: &dyn BlobStorePort,
    label: &str,
    ts: i64,
) -> Result<(NewClipRecord, String), Box<dyn std::error::Error>> {
    let payload = format!("synthetic-png-bytes-{label}-{ts}").into_bytes();
    let hash = blobs.put_bytes(&payload)?;
    let rec = NewClipRecord {
        content_hash: hash.clone(),
        kind: ClipKind::Image,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: format!("Image {label}"),
        search_text: String::new(),
        pinyin_index: String::new(),
        thumb_ref: Some(hash.clone()),
        meta_json: "{}".to_owned(),
        source_app_name: Some("ScreenshotApp".to_owned()),
        source_app_id: None,
        byte_size: payload.len() as u64,
        timestamp_ms: ts,
        formats: vec![NewFormatRecord::canonical_blob(
            CANONICAL_MIME_IMAGE_PNG,
            hash.clone(),
            payload.len() as u64,
        )],
    };
    Ok((rec, hash))
}

#[test]
fn counterexample_separate_image_retention_prunes_images_without_crowding_out_text_and_respects_exemptions()
-> TestResult {
    let dir = TempDirGuard::new("separate_image_retention")?;
    let db_path = dir.path().join("history.db");
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&db_path, Arc::clone(&blobs))?;

    let day_ms = 86_400_000_i64;
    let base_ts = 1_700_000_000_000_i64;
    let now_ms = base_ts + 40 * day_ms;

    // Seed old unprotected text items (40 days old) and a newer text item (1 day old).
    let old_text_1 = store.clips().upsert_item(&make_plain_record(
        "long-lived text alpha",
        "Notes",
        base_ts,
    ))?;
    let old_text_2 = store.clips().upsert_item(&make_plain_record(
        "long-lived text beta",
        "Notes",
        base_ts + 1_000,
    ))?;
    let new_text = store.clips().upsert_item(&make_plain_record(
        "recent text gamma",
        "Notes",
        now_ms - day_ms,
    ))?;

    // Seed an expired unprotected image (40 days old) with OCR text, a protected favorite image
    // (40 days old), a protected pinned image (40 days old), and 4 recent unprotected screenshots.
    let (old_img_rec, old_img_hash) =
        make_image_record(blobs.as_ref(), "old-unprotected", base_ts)?;
    let old_img_id = store.clips().upsert_item(&old_img_rec)?;
    store
        .clips()
        .update_ocr_text(old_img_id, "screenshot ocr payload")?;

    let (fav_img_rec, _) = make_image_record(blobs.as_ref(), "old-favorite", base_ts + 100)?;
    let fav_img_id = store.clips().upsert_item(&fav_img_rec)?;
    store.clips().toggle_favorite(fav_img_id)?;

    let (pin_img_rec, _) = make_image_record(blobs.as_ref(), "old-pinned", base_ts + 200)?;
    let pin_img_id = store.clips().upsert_item(&pin_img_rec)?;
    store.clips().pin_item(pin_img_id)?;

    let mut recent_imgs = Vec::new();
    for idx in 0..4_i64 {
        let (rec, hash) = make_image_record(
            blobs.as_ref(),
            &format!("recent-{idx}"),
            now_ms - (4 - idx) * 60_000,
        )?;
        let id = store.clips().upsert_item(&rec)?;
        recent_imgs.push((id, hash));
    }

    // Separate image retention: text kept forever (max_days=0, max_items=0); images capped at
    // 30 days and 2 unprotected items.
    let split_policy = RetentionPolicy {
        max_days: 0,
        max_items: 0,
        max_item_bytes: 20 * 1024 * 1024,
        image_max_days: Some(30),
        image_max_items: Some(2),
    };
    let evicted = store.retention().prune_retention(&split_policy, now_ms)?;
    assert_eq!(evicted, 3);

    // All text items (including 40-day-old ones) remain active and untouched.
    assert!(store.clips().get_item(old_text_1).is_ok());
    assert!(store.clips().get_item(old_text_2).is_ok());
    assert!(store.clips().get_item(new_text).is_ok());
    // Protected old images remain active.
    assert!(store.clips().get_item(fav_img_id).is_ok());
    assert!(store.clips().get_item(pin_img_id).is_ok());
    // Newest 2 unprotected images survive; oldest 3 unprotected images moved to pending_eviction.
    assert!(store.clips().get_item(old_img_id).is_err());
    assert!(store.clips().get_item(recent_imgs[0].0).is_err());
    assert!(store.clips().get_item(recent_imgs[1].0).is_err());
    assert!(store.clips().get_item(recent_imgs[2].0).is_ok());
    assert!(store.clips().get_item(recent_imgs[3].0).is_ok());

    // After 72-hour grace period, tombstoning physically deletes expired image CAS blob and clears
    // row OCR text while preserving all text items.
    let after_grace = now_ms + PENDING_EVICTION_GRACE_MS + 1_000;
    let _ = store
        .retention()
        .prune_retention(&split_policy, after_grace)?;
    assert!(!blobs.exists(&old_img_hash));
    let conn = Connection::open(&db_path)?;
    let cleared_ocr: String = conn.query_row(
        "SELECT ocr_text FROM clip_items WHERE id = ?1",
        params![old_img_id.0],
        |r| r.get(0),
    )?;
    assert!(cleared_ocr.is_empty());
    assert!(store.clips().get_item(old_text_1).is_ok());
    assert!(store.clips().get_item(old_text_2).is_ok());

    // Disabling separate image retention falls back to shared global caps (images and text share
    // the same `max_items = 2` pool, so the two newer screenshots crowd out old text).
    let shared_policy = RetentionPolicy {
        max_days: 0,
        max_items: 2,
        max_item_bytes: 20 * 1024 * 1024,
        image_max_days: None,
        image_max_items: None,
    };
    let shared_evicted = store
        .retention()
        .prune_retention(&shared_policy, after_grace)?;
    assert_eq!(shared_evicted, 3);
    assert!(store.clips().get_item(old_text_1).is_err());
    assert!(store.clips().get_item(old_text_2).is_err());
    assert!(store.clips().get_item(new_text).is_err());
    assert!(store.clips().get_item(recent_imgs[2].0).is_ok());
    assert!(store.clips().get_item(recent_imgs[3].0).is_ok());
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]
    #[test]
    fn proptest_separate_image_retention_isolates_image_and_text_quotas(
        text_count in 2usize..8,
        image_count in 4usize..12,
        text_cap in 0u32..5,
        image_cap in 1u32..5,
    ) {
        let Ok(dir) = TempDirGuard::new("prop_split_ret") else {
            return Err(TestCaseError::fail("temp dir creation failed"));
        };
        let Ok(blob_store) = BlobStore::new(dir.path().join("blobs")) else {
            return Err(TestCaseError::fail("blob store creation failed"));
        };
        let blobs: Arc<dyn BlobStorePort> = Arc::new(blob_store);
        let Ok(store) = HistoryStore::open(&dir.path().join("history.db"), Arc::clone(&blobs)) else {
            return Err(TestCaseError::fail("history store open failed"));
        };

        let mut text_ids = Vec::new();
        for idx in 0..text_count {
            let ts = 1_000 + (idx as i64) * 10;
            let Ok(id) = store.clips().upsert_item(&make_plain_record(
                &format!("prop-text-{idx}"),
                "Editor",
                ts,
            )) else {
                return Err(TestCaseError::fail("insert text failed"));
            };
            text_ids.push(id);
        }

        // Insert all images strictly newer than all texts to verify screenshots never crowd out text.
        let mut img_ids = Vec::new();
        for idx in 0..image_count {
            let ts = 100_000 + (idx as i64) * 10;
            let Ok((rec, _)) = make_image_record(blobs.as_ref(), &format!("prop-img-{idx}"), ts) else {
                return Err(TestCaseError::fail("build image failed"));
            };
            let Ok(id) = store.clips().upsert_item(&rec) else {
                return Err(TestCaseError::fail("insert image failed"));
            };
            img_ids.push(id);
        }

        let policy = RetentionPolicy {
            max_days: 0,
            max_items: text_cap,
            max_item_bytes: 20 * 1024 * 1024,
            image_max_days: Some(0),
            image_max_items: Some(image_cap),
        };
        let Ok(_) = store.retention().prune_retention(&policy, 200_000) else {
            return Err(TestCaseError::fail("prune failed"));
        };

        let surviving_texts = text_ids
            .iter()
            .filter(|&&id| store.clips().get_item(id).is_ok())
            .count();
        let surviving_imgs = img_ids
            .iter()
            .filter(|&&id| store.clips().get_item(id).is_ok())
            .count();

        let expected_texts = if text_cap == 0 {
            text_count
        } else {
            text_count.min(text_cap as usize)
        };
        let expected_imgs = image_count.min(image_cap as usize);
        prop_assert_eq!(surviving_texts, expected_texts);
        prop_assert_eq!(surviving_imgs, expected_imgs);
    }
}
