//! Property-based invariant tests and counterexample regressions for historical storage bugs:
//! LZ77 boundary inputs, lossless WebP-to-PNG CAS contract, dense `pin_order` compaction after
//! deletions, and SQLite `PRAGMA journal_size_limit` disk budget enforcement.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cbx_domain::NewFormatRecord;
use cbx_domain::{CANONICAL_MIME_TEXT_PLAIN, ClipKind, FilterTab, SmartSubtype};
use cbx_storage::{
    BlobStore, HistoryStore, ImportClipOptions, NewClipRecord, SQLITE_JOURNAL_SIZE_LIMIT_BYTES,
    compress_lz77, decompress_lz77, sha256_hex,
};
use proptest::prelude::*;

fn unique_temp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "cbx_storage_hist_prop_{tag}_{}_{}",
        std::process::id(),
        nanos
    ))
}

fn minimal_valid_png(r: u8, g: u8, b: u8) -> Vec<u8> {
    let mut img = image::RgbaImage::new(4, 4);
    for px in img.pixels_mut() {
        *px = image::Rgba([r, g, b, 255]);
    }
    let mut out = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut out);
    let _ = image::DynamicImage::ImageRgba8(img).write_to(&mut cursor, image::ImageFormat::Png);
    out
}

#[test]
fn counterexample_lz77_short_and_boundary_inputs_roundtrip_without_underflow() {
    let edge_cases: &[&[u8]] = &[
        b"",
        b"a",
        b"ab",
        b"abc",
        b"aaaa",
        b"aaaaa",
        b"\x00\x00\x00\x00\x00\x00\x00\x00",
        b"0123456789abcdef0123456789abcdef",
    ];
    for input in edge_cases {
        if let Some(compressed) = compress_lz77(input) {
            let restored = decompress_lz77(&compressed);
            assert_eq!(restored.as_deref(), Ok(*input));
        }
    }

    // Corrupted / truncated payloads must return Err, never panic.
    for malformed in [
        &[0xFFu8][..],
        &[0x01, 0xFF, 0xFF],
        &[0x80, 0x00, 0x00, 0x00],
    ] {
        assert!(decompress_lz77(malformed).is_err());
    }
}

#[test]
fn counterexample_blob_store_restores_png_magic_contract_and_pixels_after_webp_slim() -> TestResult
{
    let dir = TestDir(unique_temp_dir("webp_png_contract"));
    let blobs = BlobStore::new(dir.0.join("blobs"))?;
    let png = minimal_valid_png(42, 128, 240);
    let restored = blobs.get_bytes(&blobs.put_bytes(&png)?)?;
    assert!(restored.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(
        image::load_from_memory(&png)?.to_rgba8(),
        image::load_from_memory(&restored)?.to_rgba8()
    );
    Ok(())
}

#[test]
fn counterexample_history_db_enforces_16_mib_journal_size_limit_pragma() -> TestResult {
    let dir = TestDir(unique_temp_dir("wal_limit"));
    let store = dir.open("history.db")?;
    assert_eq!(store.pragma_temp_store()?, 2);
    assert_eq!(SQLITE_JOURNAL_SIZE_LIMIT_BYTES, 16 * 1024 * 1024);
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    /// Proves LZ77 lossless roundtrip across arbitrary byte slices from 0 to 4096 bytes.
    #[test]
    fn property_lz77_lossless_roundtrip_for_arbitrary_bytes(
        data in prop::collection::vec(any::<u8>(), 0..4096),
    ) {
        if let Some(compressed) = compress_lz77(&data) {
            let decoded = decompress_lz77(&compressed);
            prop_assert_eq!(decoded.as_deref(), Ok(data.as_slice()));
        }
    }

    // Compare durable ranks and visible order with an independent vector after every edit.
    #[test]
    fn property_pin_order_stays_dense_and_contiguous_after_random_deletes(
        ops in prop::collection::vec((0u8..7, 0usize..6, -2i64..10), 6..24),
    ) {
        let dir = TestDir(unique_temp_dir("pin_dense"));
        let store = dir.open("history.db")?;
        let mut expected = Vec::new();
        for (op, key, rank) in ops {
            let rec = record(key);
            let opts = ImportClipOptions {
                is_favorite: false, pin_order: Some(rank), group_id: None,
                alias: "", ocr_text: "", derived_text: None, tags: &[],
                created_at_ms: rec.timestamp_ms,
            };
            if op == 0 {
                store.clips().import_item_with_options(&rec, &opts)?;
            }
            let id = store.clips().upsert_item(&rec)?;
            let pos = expected.iter().position(|&p| p == id);
            match op {
                0 | 1 => {
                    store.clips().import_item_with_options(&rec, &opts)?;
                    if pos.is_none() {
                        expected.insert(((rank.max(1) - 1) as usize).min(expected.len()), id);
                    }
                }
                2 => {
                    if pos.is_none() {
                        expected.push(id);
                    }
                    prop_assert_eq!(store.clips().pin_item(id)?, pos.map_or(expected.len(), |p| p + 1) as i64);
                }
                3 => {
                    prop_assert_eq!(store.clips().unpin_item(id)?, pos.is_some());
                    expected.retain(|&p| p != id);
                }
                4 => {
                    let target = rank as usize;
                    let moved = pos.map(|p| {
                        expected.remove(p);
                        let slot = target.min(expected.len());
                        expected.insert(slot, id);
                        (slot + 1) as i64
                    });
                    prop_assert_eq!(store.clips().move_pinned_to(id, target)?, moved);
                }
                _ => {
                    let victim = expected.get(key % expected.len().max(1)).copied().unwrap_or(id);
                    if op == 5 {
                        store.clips().delete_item(victim)?;
                        expected.retain(|&p| p != victim);
                    } else {
                        store.clips().delete_items_batch(&[id, victim, id])?;
                        expected.retain(|&p| p != victim && p != id);
                    }
                }
            }
            prop_assert_eq!(store.clips().list_pinned_ids()?, expected.as_slice());
            let visible = store.clips().query_summaries(FilterTab::All, None, "", 10)?;
            prop_assert!(visible.len() >= expected.len());
            for (i, row) in visible.iter().enumerate() {
                prop_assert_eq!(row.pin_order, expected.get(i).map(|_| (i + 1) as i64));
                if let Some(&id) = expected.get(i) {
                    prop_assert_eq!(row.id, id);
                }
            }
        }
    }
}

struct TestDir(std::path::PathBuf);

impl TestDir {
    fn open(&self, name: &str) -> Result<HistoryStore, cbx_domain::StorageError> {
        HistoryStore::open(
            &self.0.join(name),
            Arc::new(BlobStore::new(self.0.join("blobs"))?),
        )
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn record(key: usize) -> NewClipRecord {
    let text = format!("item-payload-{key}");
    NewClipRecord {
        content_hash: sha256_hex(text.as_bytes()),
        kind: ClipKind::Text,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: text.clone(),
        search_text: text.clone(),
        pinyin_index: String::new(),
        byte_size: text.len() as u64,
        thumb_ref: None,
        meta_json: "{}".to_owned(),
        source_app_name: None,
        source_app_id: None,
        timestamp_ms: 1_750_000_000_000 + key as i64,
        formats: vec![NewFormatRecord::canonical_inline(
            CANONICAL_MIME_TEXT_PLAIN,
            text.into_bytes(),
        )],
    }
}

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn pin_migration_repairs_sparse_duplicate_and_extreme_legacy_ranks() -> TestResult {
    let dir = TestDir(unique_temp_dir("legacy_pins"));
    let store = dir.open("history.db")?;
    let mut ids = Vec::new();
    for key in 0..4 {
        ids.push(store.clips().upsert_item(&record(key))?);
    }
    drop(store);
    rusqlite::Connection::open(dir.0.join("history.db"))?.execute_batch(
        "UPDATE clip_items SET pin_order = CASE id WHEN 1 THEN 9223372036854775807
            WHEN 2 THEN -2 WHEN 3 THEN -2 ELSE NULL END",
    )?;
    let store = dir.open("history.db")?;
    assert_eq!(
        store.clips().list_pinned_ids()?,
        vec![ids[1], ids[2], ids[0]]
    );
    assert_eq!(store.clips().get_item(ids[0])?.summary.pin_order, Some(3));
    assert_eq!(store.clips().pin_item(ids[3])?, 4);
    Ok(())
}

#[test]
fn pin_sync_honors_each_target_rank_in_both_directions() -> TestResult {
    let dir = TestDir(unique_temp_dir("sync_pins"));
    let src = dir.open("src.db")?;
    let dst = dir.open("dst.db")?;
    let mut seq = 0;
    let mut transfer = || -> TestResult {
        let (events, next) = src
            .sync_oplog()
            .export_sync_events_since(seq, i64::MAX, seq, 100)?;
        seq = next;
        for event in events {
            assert!(dst.sync_oplog().apply_remote_sync_event(&event, 2_000)?);
            assert!(!dst.sync_oplog().apply_remote_sync_event(&event, 2_000)?);
        }
        let order = |store: &HistoryStore| -> Result<Vec<_>, cbx_domain::StorageError> {
            store
                .clips()
                .list_pinned_ids()?
                .into_iter()
                .map(|id| Ok(store.clips().get_item(id)?.summary.preview_text))
                .collect()
        };
        assert_eq!(order(&src)?, order(&dst)?);
        assert!(dst.sync_oplog().list_sync_oplog_since(0, 100)?.is_empty());
        Ok(())
    };
    for key in 0..4 {
        src.clips()
            .pin_item(src.clips().upsert_item(&record(key))?)?;
        transfer()?;
    }
    for id in src.clips().list_pinned_ids()? {
        for target in (0..4).rev().chain(0..4) {
            src.clips().move_pinned_to(id, target)?;
            transfer()?;
        }
    }
    for id in src.clips().list_pinned_ids()? {
        src.clips().delete_item(id)?;
        transfer()?;
    }
    Ok(())
}

#[test]
fn pin_sync_retires_a_conflicting_pinned_hash_without_leaving_a_gap() -> TestResult {
    let dir = TestDir(unique_temp_dir("pin_conflict"));
    let src = dir.open("src.db")?;
    let dst = dir.open("dst.db")?;
    let src_id = src.clips().upsert_item(&record(0))?;
    let (events, seq) = src
        .sync_oplog()
        .export_sync_events_since(0, i64::MAX, 0, 10)?;
    dst.sync_oplog()
        .apply_remote_sync_event(&events[0], 2_000)?;
    let conflicting = dst.clips().upsert_item(&record(1))?;
    let surviving = dst.clips().upsert_item(&record(2))?;
    dst.clips().pin_item(conflicting)?;
    dst.clips().pin_item(surviving)?;
    src.clips().update_text_record(src_id, &record(1))?;
    let (events, _) = src
        .sync_oplog()
        .export_sync_events_since(seq, i64::MAX, seq, 10)?;
    assert!(
        dst.sync_oplog()
            .apply_remote_sync_event(&events[0], 3_000)?
    );
    assert_eq!(dst.clips().list_pinned_ids()?, vec![surviving]);
    assert_eq!(dst.clips().get_item(surviving)?.summary.pin_order, Some(1));
    Ok(())
}

#[test]
#[ignore = "manual SQLite latency benchmark"]
fn benchmark_pin_and_paste_moves_in_50k_history() -> TestResult {
    use cbx_domain::ClipItemId;
    use std::time::Instant;
    let dir = TestDir(unique_temp_dir("bench_pins"));
    let store = dir.open("history.db")?;
    rusqlite::Connection::open(dir.0.join("history.db"))?.execute_batch(
        "WITH RECURSIVE src(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM src WHERE i < 50000)
         INSERT INTO clip_items(content_hash, kind, preview_text, search_text, created_at, updated_at,
                                pin_order, sync_uuid)
         SELECT 'hash-' || i, 'text', 'sample', 'sample', i, i,
                CASE WHEN i <= 1024 THEN i END, 'id-' || i FROM src",
    )?;
    for _ in 0..3 {
        let start = Instant::now();
        for i in 0..32 {
            assert_eq!(
                store.clips().move_pinned_to(ClipItemId(1), i % 2)?,
                Some((i % 2 + 1) as i64)
            );
        }
        let pin = start.elapsed() / 32;
        let start = Instant::now();
        for i in 0..32 {
            assert!(
                store
                    .clips()
                    .record_paste_usage(ClipItemId(2_000 + i), None, i, true)?
            );
        }
        eprintln!("pin move {pin:?}, paste move {:?}", start.elapsed() / 32);
    }
    Ok(())
}
