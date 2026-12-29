//! Integration tests covering independent top-pin compaction, v1-to-v2 schema migration,
//! paste frecency telemetry, hot-index hydration, and transparent CAS blob integration.

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cbx_domain::NewFormatRecord;
use cbx_domain::{
    BlobStorePort, CANONICAL_MIME_TEXT_PLAIN, ClipKind, FilterTab, GroupId, MAX_GROUP_NAME_CHARS,
    PinMoveDirection, RetentionPolicy, SmartSubtype, StorageError,
};
use cbx_storage::{BlobStore, HistoryStore, NewClipRecord, sha256_hex, validate_group_name};
use rusqlite::Connection;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!(
            "cbx_storage_feat_{label}_{}_{}",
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

fn make_text_record(text: &str, ts: i64) -> NewClipRecord {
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
        timestamp_ms: ts,
        formats: vec![NewFormatRecord::canonical_inline(
            CANONICAL_MIME_TEXT_PLAIN,
            text.as_bytes().to_vec(),
        )],
    }
}

#[test]
fn pin_ordering_compaction_moves_hot_candidates_and_eviction_exemption() -> TestResult {
    let dir = TempDirGuard::new("pin_order")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;
    assert_eq!(store.pragma_temp_store()?, 2);

    let id_a = store
        .clips()
        .upsert_item(&make_text_record("alpha item", 1_000))?;
    let id_b = store
        .clips()
        .upsert_item(&make_text_record("beta item", 2_000))?;
    let id_c = store
        .clips()
        .upsert_item(&make_text_record("gamma item", 3_000))?;
    let id_d = store
        .clips()
        .upsert_item(&make_text_record("delta item", 4_000))?;

    // Pin A, C, B in that order -> slots 1, 2, 3.
    assert_eq!(store.clips().pin_item(id_a)?, 1);
    assert_eq!(store.clips().pin_item(id_c)?, 2);
    assert_eq!(store.clips().pin_item(id_b)?, 3);
    // Re-pinning an already-pinned item is idempotent.
    assert_eq!(store.clips().pin_item(id_c)?, 2);
    assert_eq!(store.clips().list_pinned_ids()?, vec![id_a, id_c, id_b]);

    // Move B up -> [A, B, C].
    assert_eq!(
        store.clips().move_pinned_item(id_b, PinMoveDirection::Up)?,
        Some(2)
    );
    assert_eq!(store.clips().list_pinned_ids()?, vec![id_a, id_b, id_c]);

    // Move C to top -> [C, A, B].
    assert_eq!(
        store
            .clips()
            .move_pinned_item(id_c, PinMoveDirection::Top)?,
        Some(1)
    );
    assert_eq!(store.clips().list_pinned_ids()?, vec![id_c, id_a, id_b]);

    // Move C down -> [A, C, B].
    assert_eq!(
        store
            .clips()
            .move_pinned_item(id_c, PinMoveDirection::Down)?,
        Some(2)
    );
    assert_eq!(store.clips().list_pinned_ids()?, vec![id_a, id_c, id_b]);

    // Move B directly to index 0 -> [B, A, C].
    assert_eq!(store.clips().move_pinned_to(id_b, 0)?, Some(1));
    assert_eq!(store.clips().list_pinned_ids()?, vec![id_b, id_a, id_c]);

    // Moving unpinned D returns None.
    assert_eq!(store.clips().move_pinned_to(id_d, 0)?, None);

    // Hot candidates and summary queries place top-pinned items first in pin_order ASC.
    let hot = store.clips().load_hot_candidates(10)?;
    let hot_ids: Vec<_> = hot.iter().map(|c| c.summary.id).collect();
    assert_eq!(hot_ids, vec![id_b, id_a, id_c, id_d]);

    let listed = store
        .clips()
        .query_summaries(FilterTab::All, None, "", 10)?;
    let ids: Vec<_> = listed.iter().map(|s| s.id).collect();
    assert_eq!(ids, vec![id_b, id_a, id_c, id_d]);
    assert_eq!(listed[0].pin_order, Some(1));
    assert_eq!(listed[1].pin_order, Some(2));
    assert_eq!(listed[2].pin_order, Some(3));
    assert_eq!(listed[3].pin_order, None);

    // Unpin middle item A -> remaining [B, C] compact to slots 1, 2.
    assert!(store.clips().unpin_item(id_a)?);
    assert!(!store.clips().unpin_item(id_a)?);
    assert_eq!(store.clips().list_pinned_ids()?, vec![id_b, id_c]);
    assert_eq!(store.clips().get_item(id_b)?.summary.pin_order, Some(1));
    assert_eq!(store.clips().get_item(id_c)?.summary.pin_order, Some(2));
    assert_eq!(store.clips().get_item(id_a)?.summary.pin_order, None);

    // Retention pruning and clear_unpinned must never delete top-pinned B & C.
    let aggressive = RetentionPolicy {
        max_days: 1,
        max_items: 1,
        max_item_bytes: 1024 * 1024,
        ..RetentionPolicy::default()
    };
    let pruned = store
        .retention()
        .prune_retention(&aggressive, 100 * 86_400_000)?;
    assert_eq!(pruned, 2);
    assert_eq!(store.clips().total_count()?, 2);

    // Re-insert an unpinned item and clear_unpinned -> only the unpinned item is removed.
    let _id_e = store
        .clips()
        .upsert_item(&make_text_record("ephemeral item", 5_000))?;
    assert_eq!(store.retention().clear_unprotected()?, 1);
    assert_eq!(store.clips().list_pinned_ids()?, vec![id_b, id_c]);

    // Deleting a top-pinned item compacts remaining pin_order slots with no gaps (#1, #2 -> #1).
    store.clips().delete_item(id_b)?;
    assert_eq!(store.clips().list_pinned_ids()?, vec![id_c]);
    assert_eq!(store.clips().get_item(id_c)?.summary.pin_order, Some(1));

    Ok(())
}

#[test]
fn lossless_v1_to_v2_migration_paste_usage_and_disk_reclaim() -> TestResult {
    let dir = TempDirGuard::new("v1_migrate")?;
    let db_path = dir.path().join("history.db");

    // Manually construct a plaintext v1 schema database lacking v2/v3 columns.
    {
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            r#"
            CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            CREATE TABLE groups (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL UNIQUE,
                color TEXT,
                sort_order INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE clip_items (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                content_hash TEXT NOT NULL UNIQUE,
                kind TEXT NOT NULL,
                detected_subtype TEXT NOT NULL DEFAULT 'plain',
                detected_lang TEXT,
                preview_text TEXT NOT NULL,
                search_text TEXT NOT NULL,
                pinyin_index TEXT NOT NULL DEFAULT '',
                ocr_text TEXT NOT NULL DEFAULT '',
                alias TEXT NOT NULL DEFAULT '',
                payload_inline TEXT,
                blob_ref TEXT,
                thumb_ref TEXT,
                meta_json TEXT NOT NULL DEFAULT '{}',
                source_app_name TEXT,
                source_app_id TEXT,
                is_pinned INTEGER NOT NULL DEFAULT 0,
                group_id INTEGER REFERENCES groups(id) ON DELETE SET NULL,
                use_count INTEGER NOT NULL DEFAULT 1,
                byte_size INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            INSERT INTO clip_items (
                content_hash, kind, preview_text, search_text, payload_inline,
                source_app_name, byte_size, created_at, updated_at
            ) VALUES ('legacyhash1', 'text', 'legacy row', 'legacy row', 'legacy row', 'Notes', 10, 100, 100);
            INSERT INTO schema_meta(key, value) VALUES ('version', '1');
            "#,
        )?;
    }

    // Reopen through HistoryStore::open -> upgrades v1 -> v2 -> v3 losslessly.
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&db_path, blobs)?;
    assert_eq!(store.pragma_temp_store()?, 2);

    let candidates = store
        .clips()
        .query_search_candidates(FilterTab::All, None, "", false, 10)?;
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].summary.preview_text, "legacy row");
    assert_eq!(candidates[0].summary.pin_order, None);
    assert_eq!(candidates[0].paste_count, 0);
    assert_eq!(candidates[0].paste_apps_json, "{}");

    let legacy_id = candidates[0].summary.id;
    assert!(
        store
            .clips()
            .record_paste_usage(legacy_id, Some("VSCode"), 5_000, true)?
    );
    assert!(
        store
            .clips()
            .record_paste_usage(legacy_id, Some("vscode"), 6_000, true)?
    );
    assert!(
        !store
            .clips()
            .record_paste_usage(legacy_id, Some("Terminal"), 7_000, false)?
    );

    let updated = store
        .clips()
        .query_search_candidates(FilterTab::All, None, "", false, 10)?;
    assert_eq!(updated[0].paste_count, 3);
    assert_eq!(updated[0].last_pasted_at_ms, Some(7_000));
    let apps: std::collections::HashMap<String, u32> =
        serde_json::from_str(&updated[0].paste_apps_json)?;
    assert_eq!(apps.get("vscode").copied(), Some(2));
    assert_eq!(apps.get("terminal").copied(), Some(1));

    // Reclaim disk space executes cleanly without errors.
    store.reclaim_disk_space()?;

    Ok(())
}

#[test]
fn blob_transparent_keyless_compression_raw_passthrough_and_image_slimming() -> TestResult {
    let dir = TempDirGuard::new("blob_compress")?;
    let blobs = BlobStore::new(dir.path().join("blobs"))?;

    // 1. Large repetitive text (> 512 bytes) uses CXPZ keyless compressed format and shrinks on disk.
    let large_text =
        "ClipboardX plaintext history payload line with repetitive json fields.\n".repeat(40);
    let comp_hash = blobs.put_bytes(large_text.as_bytes())?;
    let comp_disk_len = blobs.blob_file_len(&comp_hash);
    assert!(
        comp_disk_len < (large_text.len() as u64) / 2,
        "expected CXPZ blob to shrink >50%, got {comp_disk_len} vs {}",
        large_text.len()
    );
    let comp_raw = fs::read(
        dir.path()
            .join("blobs")
            .join(&comp_hash[..2])
            .join(format!("{comp_hash}.blob")),
    )?;
    assert_eq!(&comp_raw[..4], b"CXPZ");
    assert_eq!(blobs.get_bytes(&comp_hash)?, large_text.as_bytes());

    // 2. Uncompressed blob is stored directly as raw plaintext bytes on disk.
    let raw_payload = "raw uncompressed blob payload ".repeat(30);
    let raw_hash = blobs.put_uncompressed_bytes(raw_payload.as_bytes())?;
    let on_disk_raw = fs::read(
        dir.path()
            .join("blobs")
            .join(&raw_hash[..2])
            .join(format!("{raw_hash}.blob")),
    )?;
    assert_eq!(on_disk_raw, raw_payload.as_bytes());
    assert_eq!(blobs.get_bytes(&raw_hash)?, raw_payload.as_bytes());

    // 3. Oversized PNG (> 256 KB) slims cleanly via lossless WebP when savings >= 10% and decodes identically.
    let mut img = image::RgbaImage::new(512, 512);
    for y in 0..512u32 {
        for x in 0..512u32 {
            let r = ((x.wrapping_mul(7) ^ y.wrapping_mul(13)) & 0xFF) as u8;
            let g = ((x + y * 3) & 0xFF) as u8;
            let b = ((x ^ (y >> 1)) & 0xFF) as u8;
            img.put_pixel(x, y, image::Rgba([r, g, b, 255]));
        }
    }
    let mut png_cursor = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img).write_to(&mut png_cursor, image::ImageFormat::Png)?;
    let png_bytes = png_cursor.into_inner();
    assert!(png_bytes.len() > 256 * 1024);

    let (img_hash, stored_len, fmt_tag) = blobs.put_optimized_image(&png_bytes)?;
    let restored_bytes = blobs.get_bytes(&img_hash)?;
    assert_eq!(restored_bytes.len() as u64, stored_len);
    assert!(matches!(fmt_tag, "WEBP" | "PNG"));
    let decoded_back = image::load_from_memory(&restored_bytes)?;
    assert_eq!(decoded_back.width(), 512);
    assert_eq!(decoded_back.height(), 512);

    Ok(())
}

#[test]
fn move_to_top_on_use_promotes_unpinned_and_preserves_pinned_order() -> TestResult {
    let dir = TempDirGuard::new("move_to_top")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

    let pin_first = store
        .clips()
        .upsert_item(&make_text_record("pinned first", 1_000))?;
    let pin_second = store
        .clips()
        .upsert_item(&make_text_record("pinned second", 2_000))?;
    let old_unpinned = store
        .clips()
        .upsert_item(&make_text_record("old unpinned", 3_000))?;
    let new_unpinned = store
        .clips()
        .upsert_item(&make_text_record("new unpinned", 4_000))?;

    store.clips().pin_item(pin_first)?;
    store.clips().pin_item(pin_second)?;

    // Disabled: using an older unpinned item keeps its original position.
    assert!(
        !store
            .clips()
            .record_paste_usage(old_unpinned, Some("Notes"), 5_000, false)?
    );
    let ids_after_disabled: Vec<_> = store
        .clips()
        .query_search_candidates(FilterTab::All, None, "", false, 10)?
        .into_iter()
        .map(|c| c.summary.id)
        .collect();
    assert_eq!(
        ids_after_disabled,
        vec![pin_first, pin_second, new_unpinned, old_unpinned]
    );

    // Enabled: using an older unpinned item moves it to the top of unpinned items (below pinned).
    assert!(
        store
            .clips()
            .record_paste_usage(old_unpinned, Some("Notes"), 3_500, true)?
    );
    let ids_after_enabled: Vec<_> = store
        .clips()
        .query_search_candidates(FilterTab::All, None, "", false, 10)?
        .into_iter()
        .map(|c| c.summary.id)
        .collect();
    assert_eq!(
        ids_after_enabled,
        vec![pin_first, pin_second, old_unpinned, new_unpinned]
    );

    // Using the second pinned item with move_to_top=true must NOT alter pinned item order.
    assert!(
        !store
            .clips()
            .record_paste_usage(pin_second, Some("Notes"), 9_000, true)?
    );
    let ids_after_pinned_use: Vec<_> = store
        .clips()
        .query_search_candidates(FilterTab::All, None, "", false, 10)?
        .into_iter()
        .map(|c| c.summary.id)
        .collect();
    assert_eq!(
        ids_after_pinned_use,
        vec![pin_first, pin_second, old_unpinned, new_unpinned]
    );

    Ok(())
}

#[test]
fn counterexample_touch_promotes_monotonically_and_orphan_blob_sweep_protects_live_refs()
-> TestResult {
    let dir = TempDirGuard::new("touch_and_orphan_gc")?;
    let blobs_dir = dir.path().join("blobs");
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(blobs_dir.clone())?);
    let store = HistoryStore::open(&dir.path().join("history.db"), Arc::clone(&blobs))?;

    let older_rec = make_text_record("older item", 1_000);
    let newer_rec = make_text_record("newer item", 10_000);
    let older_id = store.clips().upsert_item(&older_rec)?;
    let _newer_id = store.clips().upsert_item(&newer_rec)?;

    // Even if system clock regresses (now_ms = 5_000 < 10_000), move_to_top must strictly promote
    // `older_id` above `newer_id`.
    let touched = store
        .clips()
        .touch_if_content_hash_exists(&older_rec.content_hash, 5_000, true)?
        .ok_or("expected touched item")?;
    assert_eq!(touched.id, older_id);
    assert!(touched.updated_at_ms > 10_000);

    // Seed one live CAS blob referenced by an item and one unreferenced orphan `.blob` on disk.
    let live_hash = blobs.put_bytes(b"live-payload-bytes")?;
    let mut live_rec = make_text_record("live blob holder", 20_000);
    live_rec.formats = vec![NewFormatRecord::canonical_blob(
        CANONICAL_MIME_TEXT_PLAIN,
        live_hash.clone(),
        b"live-payload-bytes".len() as u64,
    )];
    store.clips().upsert_item(&live_rec)?;

    let orphan_hash = "ab".repeat(32);
    let orphan_dir = blobs_dir.join("ab");
    std::fs::create_dir_all(&orphan_dir)?;
    let orphan_path = orphan_dir.join(format!("{orphan_hash}.blob"));
    std::fs::write(&orphan_path, b"crash-orphaned-bytes")?;

    // With a 1-hour min_age, the freshly written orphan is protected from premature GC.
    assert_eq!(
        store
            .retention()
            .sweep_orphan_blobs(&blobs_dir, std::time::Duration::from_secs(3_600))?,
        0
    );
    assert!(orphan_path.exists());

    // With min_age == 0, the unreferenced orphan is swept while the live blob remains intact.
    assert_eq!(
        store
            .retention()
            .sweep_orphan_blobs(&blobs_dir, std::time::Duration::ZERO)?,
        1
    );
    assert!(!orphan_path.exists());
    assert_eq!(blobs.get_bytes(&live_hash)?, b"live-payload-bytes");
    Ok(())
}

#[test]
fn counterexample_rename_and_delete_group_enforce_constraints_and_emit_sync_oplog() -> TestResult {
    let dir = TempDirGuard::new("group_rename_delete_oplog")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

    let work_id = store.taxonomy().create_group("Work", 1_000)?;
    let personal_id = store.taxonomy().create_group("Personal", 2_000)?;
    let clip_a = store
        .clips()
        .upsert_item(&make_text_record("grouped alpha", 3_000))?;
    let clip_b = store
        .clips()
        .upsert_item(&make_text_record("grouped beta", 4_000))?;
    store
        .taxonomy()
        .assign_group_batch(&[clip_a, clip_b], Some(work_id))?;

    // Advance watermark past initial creation/assignment.
    let (_, baseline_seq) = store
        .sync_oplog()
        .export_sync_events_since(0, i64::MAX, 0, 100)?;

    // Reject empty, whitespace, control characters, overlong names, conflicts, and unknown IDs.
    assert!(matches!(
        store.taxonomy().rename_group(work_id, "   \t "),
        Err(StorageError::Database(_))
    ));
    assert!(matches!(
        store.taxonomy().rename_group(work_id, "Work\nInjected"),
        Err(StorageError::Database(_))
    ));
    let too_long = "g".repeat(MAX_GROUP_NAME_CHARS + 1);
    assert!(matches!(
        store.taxonomy().rename_group(work_id, &too_long),
        Err(StorageError::Database(_))
    ));
    assert!(matches!(
        store.taxonomy().rename_group(work_id, "Personal"),
        Err(StorageError::Conflict(_))
    ));
    assert!(matches!(
        store.taxonomy().rename_group(GroupId(99_999), "Ghost"),
        Err(StorageError::NotFound(_))
    ));

    // Idempotent rename with surrounding whitespace emits zero extra oplog rows.
    assert_eq!(store.taxonomy().rename_group(work_id, "  Work  ")?, "Work");
    let (idempotent_events, idempotent_seq) =
        store
            .sync_oplog()
            .export_sync_events_since(baseline_seq, i64::MAX, baseline_seq, 100)?;
    assert!(idempotent_events.is_empty());
    assert_eq!(idempotent_seq, baseline_seq);

    // Valid rename updates group row, preserves clip group membership, and emits sync oplog rows.
    assert_eq!(
        store.taxonomy().rename_group(work_id, "  Engineering  ")?,
        "Engineering"
    );
    let groups = store.taxonomy().list_groups()?;
    assert!(
        groups
            .iter()
            .any(|g| g.id == work_id && g.name == "Engineering")
    );
    assert!(
        groups
            .iter()
            .any(|g| g.id == personal_id && g.name == "Personal")
    );
    assert_eq!(
        store.clips().get_item(clip_a)?.summary.group_id,
        Some(work_id)
    );
    assert_eq!(
        store.clips().get_item(clip_b)?.summary.group_id,
        Some(work_id)
    );

    let (rename_events, after_rename_seq) =
        store
            .sync_oplog()
            .export_sync_events_since(baseline_seq, i64::MAX, baseline_seq, 100)?;
    assert_eq!(rename_events.len(), 3);
    assert!(rename_events.iter().any(|ev| {
        ev.group_op
            == Some(cbx_storage::SyncGroupOp::Rename {
                from_name: "Work".to_owned(),
                to_name: "Engineering".to_owned(),
            })
    }));
    let rename_clip_events: Vec<_> = rename_events
        .iter()
        .filter(|ev| ev.clip.is_some())
        .collect();
    assert_eq!(rename_clip_events.len(), 2);
    for ev in &rename_clip_events {
        assert_eq!(
            ev.clip.as_ref().and_then(|c| c.group_name.as_deref()),
            Some("Engineering")
        );
    }

    // Deleting the group preserves both clips as ungrouped and emits sync oplog updates clearing group_name.
    store.taxonomy().delete_group(work_id)?;
    assert!(
        !store
            .taxonomy()
            .list_groups()?
            .iter()
            .any(|g| g.id == work_id)
    );
    assert_eq!(store.clips().get_item(clip_a)?.summary.group_id, None);
    assert_eq!(store.clips().get_item(clip_b)?.summary.group_id, None);

    let (delete_events, _) = store.sync_oplog().export_sync_events_since(
        after_rename_seq,
        i64::MAX,
        after_rename_seq,
        100,
    )?;
    assert_eq!(delete_events.len(), 3);
    assert!(delete_events.iter().any(|ev| {
        ev.group_op
            == Some(cbx_storage::SyncGroupOp::Delete {
                name: "Engineering".to_owned(),
            })
    }));
    let delete_clip_events: Vec<_> = delete_events
        .iter()
        .filter(|ev| ev.clip.is_some())
        .collect();
    assert_eq!(delete_clip_events.len(), 2);
    for ev in &delete_clip_events {
        assert_eq!(ev.clip.as_ref().and_then(|c| c.group_name.as_deref()), None);
    }

    Ok(())
}

#[test]
fn property_validate_group_name_enforces_trim_control_and_length_invariants() {
    for len in [
        0usize,
        1,
        16,
        MAX_GROUP_NAME_CHARS,
        MAX_GROUP_NAME_CHARS + 1,
    ] {
        let ascii = "x".repeat(len);
        let padded = format!("  {ascii}  ");
        let res = validate_group_name(&padded);
        if len == 0 || len > MAX_GROUP_NAME_CHARS {
            assert!(res.is_err(), "expected error for ascii len={len}");
        } else {
            assert_eq!(res.ok(), Some(ascii.as_str()));
        }

        let unicode = "组".repeat(len);
        let ures = validate_group_name(&unicode);
        if len == 0 || len > MAX_GROUP_NAME_CHARS {
            assert!(ures.is_err(), "expected error for unicode len={len}");
        } else {
            assert_eq!(ures.ok(), Some(unicode.as_str()));
        }
    }

    for ctrl in ['\0', '\n', '\r', '\t', '\x1b'] {
        let candidate = format!("foo{ctrl}bar");
        assert!(
            validate_group_name(&candidate).is_err(),
            "control char {ctrl:?} must be rejected"
        );
    }
}

#[test]
fn counterexample_reclaim_disk_space_surfaces_busy_wal_checkpoint_while_reader_active() -> TestResult
{
    let dir = TempDirGuard::new("wal_checkpoint_busy")?;
    let db_path = dir.path().join("history.db");
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&db_path, blobs)?;

    // Seed an initial clip so WAL exists and a reader snapshot can pin the WAL frame.
    store
        .clips()
        .upsert_item(&make_text_record("seed-wal-clip", 1_700_000_001_000))?;

    // Hold a read transaction on a second SQLite connection to block WAL truncation.
    let reader = Connection::open(&db_path)?;
    reader.execute_batch("BEGIN DEFERRED;")?;
    let _count: i64 = reader.query_row("SELECT COUNT(*) FROM clip_items;", [], |r| r.get(0))?;

    // Write another clip while the reader transaction holds an older WAL snapshot.
    store
        .clips()
        .upsert_item(&make_text_record("second-wal-clip", 1_700_000_002_000))?;

    let busy_outcome = store.reclaim_disk_space()?;
    assert!(
        busy_outcome.wal_checkpoint_busy,
        "reclaim_disk_space must report wal_checkpoint_busy=true while a reader holds a transaction"
    );

    // Release the read transaction and retry: WAL checkpoint must succeed and truncate cleanly.
    reader.execute_batch("COMMIT;")?;
    drop(reader);

    let clear_outcome = store.reclaim_disk_space()?;
    assert!(
        !clear_outcome.wal_checkpoint_busy,
        "reclaim_disk_space must report wal_checkpoint_busy=false once readers finish"
    );
    let wal_path = db_path.with_file_name("history.db-wal");
    let wal_len = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
    assert_eq!(wal_len, 0, "WAL file must be truncated to 0 bytes");

    Ok(())
}
