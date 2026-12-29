//! Integration tests verifying `1:N` `item_formats` storage, `ON DELETE RESTRICT` foreign-key
//! guards on favorited/pinned/tagged items, soft-delete tombstones and hash resurrection,
//! same-transaction `sync_oplog` causality, lossless `derived_text` overrides, and legacy
//! schema migration backfill.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cbx_domain::NewFormatRecord;
use cbx_domain::{
    BlobStorePort, CANONICAL_MIME_IMAGE_PNG, CANONICAL_MIME_TEXT_HTML, CANONICAL_MIME_TEXT_PLAIN,
    CANONICAL_MIME_TEXT_RTF, CANONICAL_MIME_URI_LIST, CapturedNativeFormat, ClipKind,
    ClipboardPayload, FilterTab, FormatTier, HlcTimestamp, OsKind, RetentionPolicy, SmartSubtype,
    SyncOpKind, UuidV7,
};
use cbx_storage::{BlobStore, HistoryStore, NewClipRecord, sha256_hex};
use rusqlite::{Connection, params};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!(
            "cbx_storage_mf_{label}_{}_{}",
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

fn make_rich_record_with_formats(
    plain: &str,
    html: &str,
    rtf: &str,
    formats: Vec<NewFormatRecord>,
    ts: i64,
) -> NewClipRecord {
    let serialized = serde_json::json!({
        "plain": plain,
        "html": html,
        "rtf": rtf,
    })
    .to_string();
    NewClipRecord {
        content_hash: sha256_hex(serialized.as_bytes()),
        kind: ClipKind::RichText,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: plain.to_owned(),
        search_text: plain.to_owned(),
        pinyin_index: String::new(),
        thumb_ref: None,
        meta_json: "{}".to_owned(),
        source_app_name: Some("Excel".to_owned()),
        source_app_id: None,
        byte_size: serialized.len() as u64,
        timestamp_ms: ts,
        formats,
    }
}

#[test]
fn multiformat_write_batch_large_native_blobs_and_lossless_derived_text_roundtrip() -> TestResult {
    let dir = TempDirGuard::new("multiformat_derived")?;
    let db_path = dir.path().join("history.db");
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&db_path, Arc::clone(&blobs))?;

    let plain = "A1\tB1\n100\t200";
    let html = "<table><tr><td>A1</td><td>B1</td></tr></table>";
    let rtf = "{\\rtf1\\ansi A1 B1}";
    let win_xml_inline = b"<Workbook><Sheet name=\"Q4\"/></Workbook>".to_vec();
    let large_biff12: Vec<u8> = (0..(96 * 1024))
        .map(|i| ((i * 31 + 7) & 0xFF) as u8)
        .collect();
    let biff12_blob_hash = blobs.put_bytes(&large_biff12)?;
    let mac_tabular = b"public.utf8-tab-separated-values-text-payload".to_vec();

    let formats = vec![
        NewFormatRecord::canonical_inline(CANONICAL_MIME_TEXT_PLAIN, plain.as_bytes().to_vec()),
        NewFormatRecord::canonical_inline(CANONICAL_MIME_TEXT_HTML, html.as_bytes().to_vec()),
        NewFormatRecord::canonical_inline(CANONICAL_MIME_TEXT_RTF, rtf.as_bytes().to_vec()),
        NewFormatRecord::native_inline(OsKind::Windows, "XML Spreadsheet", win_xml_inline.clone()),
        NewFormatRecord::native_blob(
            OsKind::Windows,
            "Biff12",
            biff12_blob_hash.clone(),
            large_biff12.len() as u64,
        ),
        NewFormatRecord::native_inline(
            OsKind::MacOs,
            "com.apple.traditional-mac-plain-text",
            mac_tabular.clone(),
        ),
    ];

    let rec = make_rich_record_with_formats(plain, html, rtf, formats, 10_000);
    let item_id = store.clips().upsert_item(&rec)?;

    let loaded = store.clips().get_item(item_id)?;
    assert!(UuidV7::parse(&loaded.summary.sync_uuid).is_some());
    assert!(loaded.summary.has_native_formats);
    assert_eq!(loaded.summary.derived_text, None);
    assert_eq!(loaded.formats.len(), 6);
    assert_eq!(
        loaded
            .formats
            .iter()
            .filter(|f| f.tier == FormatTier::NativeRaw)
            .count(),
        3
    );

    // 1. Windows target_os receives canonical RichText plus both inline & blob-backed Windows raw formats.
    let win_batch = store
        .clips()
        .load_write_batch(item_id, false, Some(OsKind::Windows))?;
    assert_eq!(
        win_batch.primary,
        ClipboardPayload::RichText {
            plain: plain.to_owned(),
            html: Some(html.to_owned()),
            rtf: Some(rtf.to_owned()),
        }
    );
    assert_eq!(
        win_batch.native_formats,
        vec![
            CapturedNativeFormat {
                os_kind: OsKind::Windows,
                format_name: "XML Spreadsheet".to_owned(),
                bytes: win_xml_inline.clone(),
            },
            CapturedNativeFormat {
                os_kind: OsKind::Windows,
                format_name: "Biff12".to_owned(),
                bytes: large_biff12.clone(),
            },
        ]
    );

    // 2. macOS target_os receives only macOS native raw formats; Linux receives zero native raw formats.
    let mac_batch = store
        .clips()
        .load_write_batch(item_id, false, Some(OsKind::MacOs))?;
    assert_eq!(mac_batch.native_formats.len(), 1);
    assert_eq!(mac_batch.native_formats[0].bytes, mac_tabular);

    let linux_batch = store
        .clips()
        .load_write_batch(item_id, false, Some(OsKind::Linux))?;
    assert!(linux_batch.native_formats.is_empty());

    // 3. force_plain strips rich and native formats without modifying persisted data.
    let forced_plain = store
        .clips()
        .load_write_batch(item_id, true, Some(OsKind::Windows))?;
    assert_eq!(
        forced_plain.primary,
        ClipboardPayload::Text {
            plain: plain.to_owned()
        }
    );
    assert!(forced_plain.native_formats.is_empty());

    // 4. set_derived_text(Some) overrides get_item.full_text and load_write_batch while keeping 1:N formats intact.
    store
        .clips()
        .set_derived_text(item_id, Some("A1,B1\n100,200"), 12_000)?;
    let with_derived = store.clips().get_item(item_id)?;
    assert_eq!(
        with_derived.summary.derived_text.as_deref(),
        Some("A1,B1\n100,200")
    );
    assert_eq!(with_derived.full_text, "A1,B1\n100,200");
    assert_eq!(with_derived.formats.len(), 6);

    let derived_batch = store
        .clips()
        .load_write_batch(item_id, false, Some(OsKind::Windows))?;
    assert_eq!(
        derived_batch.primary,
        ClipboardPayload::Text {
            plain: "A1,B1\n100,200".to_owned()
        }
    );
    assert!(derived_batch.native_formats.is_empty());

    // 5. set_derived_text(None) losslessly restores the original RichText + Biff12 + XML Spreadsheet batch!
    store.clips().set_derived_text(item_id, None, 13_000)?;
    let restored_item = store.clips().get_item(item_id)?;
    assert_eq!(restored_item.summary.derived_text, None);
    assert_eq!(restored_item.full_text, plain);

    let restored_batch = store
        .clips()
        .load_write_batch(item_id, false, Some(OsKind::Windows))?;
    assert_eq!(restored_batch, win_batch);

    Ok(())
}

#[test]
fn foreign_key_restrict_guards_physically_reject_raw_delete_on_pinned_favorited_and_tagged_items()
-> TestResult {
    let dir = TempDirGuard::new("fk_restrict_guards")?;
    let db_path = dir.path().join("history.db");
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&db_path, blobs)?;

    let make_plain = |text: &str, ts: i64| NewClipRecord {
        content_hash: sha256_hex(text.as_bytes()),
        kind: ClipKind::Text,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: text.to_owned(),
        search_text: text.to_owned(),
        pinyin_index: String::new(),
        thumb_ref: None,
        meta_json: "{}".to_owned(),
        source_app_name: None,
        source_app_id: None,
        byte_size: text.len() as u64,
        timestamp_ms: ts,
        formats: vec![NewFormatRecord::canonical_inline(
            CANONICAL_MIME_TEXT_PLAIN,
            text.as_bytes().to_vec(),
        )],
    };

    let fav_id = store
        .clips()
        .upsert_item(&make_plain("favorited row", 1_000))?;
    let pin_id = store
        .clips()
        .upsert_item(&make_plain("top-pinned row", 2_000))?;
    let tag_id = store
        .clips()
        .upsert_item(&make_plain("tagged row", 3_000))?;

    assert!(store.clips().toggle_favorite(fav_id)?);
    assert_eq!(store.clips().pin_item(pin_id)?, 1);
    store.taxonomy().add_item_tag(tag_id, "work", 3_100)?;
    store.taxonomy().add_item_tag(tag_id, "#alpha", 3_200)?;

    assert_eq!(
        store.clips().get_item(tag_id)?.summary.tags,
        vec!["alpha".to_owned(), "work".to_owned()]
    );

    // Open an independent SQLite connection with foreign_keys = ON and attempt raw DELETEs.
    let raw_conn = Connection::open(&db_path)?;
    raw_conn.execute_batch("PRAGMA foreign_keys = ON;")?;

    for protected_id in [fav_id, pin_id, tag_id] {
        let Err(err) = raw_conn.execute(
            "DELETE FROM clip_items WHERE id = ?1",
            params![protected_id.0],
        ) else {
            return Err(
                "SQLite ON DELETE RESTRICT must reject raw DELETE of protected rows".into(),
            );
        };
        assert!(
            err.to_string().contains("FOREIGN KEY constraint failed"),
            "unexpected error for {protected_id}: {err}"
        );
    }

    // Unfavoriting and unpinning automatically releases `favorite_locks` via trigger.
    assert!(!store.clips().toggle_favorite(fav_id)?);
    let lock_count_fav: i64 = raw_conn.query_row(
        "SELECT count(*) FROM favorite_locks WHERE item_id = ?1",
        params![fav_id.0],
        |r| r.get(0),
    )?;
    assert_eq!(lock_count_fav, 0);

    // Tagged item is also exempt from retention pruning and clear_unpinned.
    let aggressive = RetentionPolicy {
        max_days: 1,
        max_items: 0,
        max_item_bytes: 1024 * 1024,
        ..RetentionPolicy::default()
    };
    assert_eq!(
        store
            .retention()
            .prune_retention(&aggressive, 100 * 86_400_000)?,
        1
    ); // only unlocked fav_id pruned
    assert_eq!(store.retention().clear_unprotected()?, 0);
    assert!(store.clips().get_item(pin_id).is_ok());
    assert!(store.clips().get_item(tag_id).is_ok());

    Ok(())
}

#[test]
fn soft_delete_tombstone_resurrection_dedup_format_merge_and_atomic_sync_oplog() -> TestResult {
    let dir = TempDirGuard::new("tombstone_oplog")?;
    let db_path = dir.path().join("history.db");
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&db_path, Arc::clone(&blobs))?;

    let native_blob_bytes = vec![0xABu8; 70 * 1024];
    let native_hash = blobs.put_bytes(&native_blob_bytes)?;

    let mut rec = NewClipRecord {
        content_hash: sha256_hex(b"hello sync world"),
        kind: ClipKind::Text,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: "hello sync world".to_owned(),
        search_text: "hello sync world".to_owned(),
        pinyin_index: String::new(),
        thumb_ref: None,
        meta_json: "{}".to_owned(),
        source_app_name: Some("Notes".to_owned()),
        source_app_id: None,
        byte_size: 16,
        timestamp_ms: 1_000,
        formats: vec![NewFormatRecord::canonical_inline(
            CANONICAL_MIME_TEXT_PLAIN,
            b"hello sync world".to_vec(),
        )],
    };

    let id = store.clips().upsert_item(&rec)?;
    let grp = store.taxonomy().create_group("Team", 1_100)?;
    store.taxonomy().assign_group(id, Some(grp))?;
    assert!(store.clips().toggle_favorite(id)?);
    store.clips().update_alias(id, "protected-alias")?;
    store.clips().update_ocr_text(id, "ocr-keep")?;
    store
        .clips()
        .set_derived_text(id, Some("derived-keep"), 1_200)?;
    store.taxonomy().add_item_tag(id, "important", 1_300)?;

    // Duplicate upsert with an additional NativeRaw format merges the new format WITHOUT overwriting
    // favorite, group, alias, ocr_text, derived_text, or item_tags!
    rec.timestamp_ms = 2_000;
    rec.formats.push(NewFormatRecord::native_blob(
        OsKind::Windows,
        "Custom.NativeFormat",
        native_hash.clone(),
        native_blob_bytes.len() as u64,
    ));
    let dup_id = store.clips().upsert_item(&rec)?;
    assert_eq!(dup_id, id);

    let after_merge = store.clips().get_item(id)?;
    assert!(after_merge.summary.is_favorite);
    assert_eq!(after_merge.summary.group_id, Some(grp));
    assert_eq!(after_merge.summary.alias, "protected-alias");
    assert_eq!(after_merge.summary.ocr_text, "ocr-keep");
    assert_eq!(
        after_merge.summary.derived_text.as_deref(),
        Some("derived-keep")
    );
    assert_eq!(after_merge.summary.tags, vec!["important".to_owned()]);
    assert!(after_merge.summary.has_native_formats);
    assert_eq!(after_merge.formats.len(), 2);
    assert_eq!(store.taxonomy().group_counts()?.get(&grp).copied(), Some(1));

    // Soft-delete converts the row into a tombstone, hides it from all queries, GCs its format blob,
    // and records SyncOpKind::Tombstone in sync_oplog.
    let orig_uuid = after_merge.summary.sync_uuid.clone();
    store.clips().delete_item(id)?;

    assert_eq!(store.clips().total_count()?, 0);
    assert!(store.taxonomy().group_counts()?.is_empty());
    assert!(store.clips().get_item(id).is_err());
    assert!(
        store
            .clips()
            .query_summaries(FilterTab::All, None, "", 10)?
            .is_empty()
    );
    assert!(store.clips().load_hot_candidates(10)?.is_empty());
    assert!(
        store
            .clips()
            .touch_if_content_hash_exists(&rec.content_hash, 3_000, true)?
            .is_none()
    );
    assert!(
        blobs.get_bytes(&native_hash).is_err(),
        "unreferenced item_formats blob must be garbage-collected after tombstone"
    );

    // Physical row remains in SQLite with lifecycle_state = 'tombstone'.
    let raw_conn = Connection::open(&db_path)?;
    let (state, deleted_at): (String, Option<i64>) = raw_conn.query_row(
        "SELECT lifecycle_state, deleted_at FROM clip_items WHERE id = ?1",
        params![id.0],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(state, "tombstone");
    assert!(deleted_at.is_some());

    // Re-copying the exact same content hash resurrects the tombstone back to 'active'.
    let mut resurrect_rec = rec.clone();
    resurrect_rec.timestamp_ms = 4_000;
    resurrect_rec.formats = vec![NewFormatRecord::canonical_inline(
        CANONICAL_MIME_TEXT_PLAIN,
        b"hello sync world".to_vec(),
    )];
    let resurrected_id = store.clips().upsert_item(&resurrect_rec)?;
    assert_eq!(resurrected_id, id);
    assert_eq!(store.clips().total_count()?, 1);
    let resurrected = store.clips().get_item(id)?;
    assert_eq!(resurrected.summary.sync_uuid, orig_uuid);
    assert_eq!(resurrected.summary.use_count, 1);

    // Verify sync_oplog monotonicity and complete lifecycle sequence.
    let oplog = store.sync_oplog().list_sync_oplog_since(0, 100)?;
    assert!(oplog.len() >= 9);
    for pair in oplog.windows(2) {
        assert!(pair[0].seq < pair[1].seq, "seq must strictly increase");
        assert!(
            pair[0].hlc_clock < pair[1].hlc_clock,
            "encoded HLC timestamps must increase lexicographically: {} vs {}",
            pair[0].hlc_clock,
            pair[1].hlc_clock
        );
        assert!(HlcTimestamp::parse_sortable(&pair[0].hlc_clock).is_some());
    }
    let op_kinds: Vec<&str> = oplog.iter().map(|e| e.op_kind.as_str()).collect();
    assert_eq!(op_kinds.first().copied(), Some(SyncOpKind::Upsert.as_str()));
    assert!(op_kinds.contains(&SyncOpKind::Metadata.as_str()));
    assert!(op_kinds.contains(&SyncOpKind::Tombstone.as_str()));
    assert_eq!(op_kinds.last().copied(), Some(SyncOpKind::Upsert.as_str()));

    Ok(())
}

#[test]
fn v2_legacy_rows_backfill_deterministic_uuidv7_canonical_formats_and_favorite_locks() -> TestResult
{
    let dir = TempDirGuard::new("v2_to_v3_backfill")?;
    let db_path = dir.path().join("history.db");

    // Build a pre-v3 plaintext database containing text, rich_text, image, and files rows.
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
                group_id INTEGER,
                use_count INTEGER NOT NULL DEFAULT 1,
                byte_size INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                pin_order INTEGER,
                paste_count INTEGER NOT NULL DEFAULT 0,
                last_pasted_at INTEGER,
                paste_apps_json TEXT NOT NULL DEFAULT '{}'
            );
            INSERT INTO clip_items (id, content_hash, kind, preview_text, search_text, payload_inline, is_pinned, byte_size, created_at, updated_at)
            VALUES (1, 'h_txt', 'text', 'hello', 'hello', 'hello', 1, 5, 100, 150);
            INSERT INTO clip_items (id, content_hash, kind, preview_text, search_text, payload_inline, is_pinned, byte_size, created_at, updated_at)
            VALUES (2, 'h_rich', 'rich_text', 'bold', 'bold', '{"plain":"bold","html":"<b>bold</b>","rtf":"{\\rtf1 bold}"}', 0, 58, 200, 250);
            INSERT INTO clip_items (id, content_hash, kind, preview_text, search_text, blob_ref, pin_order, byte_size, created_at, updated_at)
            VALUES (3, 'h_img', 'image', 'img', 'image 10x10', 'img_blob_sha', 1, 1024, 300, 350);
            INSERT INTO clip_items (id, content_hash, kind, preview_text, search_text, payload_inline, byte_size, created_at, updated_at)
            VALUES (4, 'h_files', 'files', 'a.txt', 'a.txt', '["/tmp/a.txt","/tmp/b.txt"]', 0, 400, 450);
            INSERT INTO schema_meta(key, value) VALUES ('version', '2');
            "#,
        )?;
    }

    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&db_path, blobs)?;

    let expected_uuid_1 = UuidV7::deterministic_from_legacy_row(100, 1, "h_txt").to_string();
    let item1 = store.clips().get_item(cbx_domain::ClipItemId(1))?;
    assert_eq!(item1.summary.sync_uuid, expected_uuid_1);
    assert_eq!(item1.formats.len(), 1);
    assert_eq!(item1.formats[0].format_name, CANONICAL_MIME_TEXT_PLAIN);

    let item2 = store.clips().get_item(cbx_domain::ClipItemId(2))?;
    let fmt_names_2: Vec<&str> = item2
        .formats
        .iter()
        .map(|f| f.format_name.as_str())
        .collect();
    assert_eq!(
        fmt_names_2,
        vec![
            CANONICAL_MIME_TEXT_PLAIN,
            CANONICAL_MIME_TEXT_HTML,
            CANONICAL_MIME_TEXT_RTF,
        ]
    );

    let item3 = store.clips().get_item(cbx_domain::ClipItemId(3))?;
    assert_eq!(item3.formats.len(), 1);
    assert_eq!(item3.formats[0].format_name, CANONICAL_MIME_IMAGE_PNG);

    let item4 = store.clips().get_item(cbx_domain::ClipItemId(4))?;
    assert_eq!(item4.formats.len(), 1);
    assert_eq!(item4.formats[0].format_name, CANONICAL_MIME_URI_LIST);
    let files_native_batch =
        store
            .clips()
            .load_write_batch(cbx_domain::ClipItemId(4), false, None)?;
    assert_eq!(
        files_native_batch.primary,
        ClipboardPayload::Files {
            paths: vec!["/tmp/a.txt".to_owned(), "/tmp/b.txt".to_owned()],
        }
    );
    let files_plain_batch =
        store
            .clips()
            .load_write_batch(cbx_domain::ClipItemId(4), true, None)?;
    assert_eq!(
        files_plain_batch.primary,
        ClipboardPayload::Text {
            plain: "/tmp/a.txt\n/tmp/b.txt".to_owned(),
        }
    );

    // Both legacy favorited item 1 and legacy top-pinned item 3 received favorite_locks rows.
    let raw_conn = Connection::open(&db_path)?;
    raw_conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    assert!(
        raw_conn
            .execute("DELETE FROM clip_items WHERE id = 1", [])
            .is_err()
    );
    assert!(
        raw_conn
            .execute("DELETE FROM clip_items WHERE id = 3", [])
            .is_err()
    );

    Ok(())
}

fn create_legacy_v3_schema(conn: &Connection) -> TestResult {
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
                updated_at INTEGER NOT NULL,
                pin_order INTEGER,
                paste_count INTEGER NOT NULL DEFAULT 0,
                last_pasted_at INTEGER,
                paste_apps_json TEXT NOT NULL DEFAULT '{}',
                sync_uuid TEXT NOT NULL,
                derived_text TEXT,
                lifecycle_state TEXT NOT NULL DEFAULT 'active',
                deleted_at INTEGER,
                hlc_clock TEXT NOT NULL DEFAULT ''
            );
            CREATE TABLE item_formats (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                item_id INTEGER NOT NULL REFERENCES clip_items(id) ON DELETE CASCADE,
                tier TEXT NOT NULL,
                os_kind TEXT,
                format_name TEXT NOT NULL,
                inline_data BLOB,
                blob_hash TEXT,
                byte_size INTEGER NOT NULL DEFAULT 0,
                sort_order INTEGER NOT NULL DEFAULT 0,
                UNIQUE(item_id, tier, format_name)
            );
            CREATE TABLE tags (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL UNIQUE,
                color TEXT,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE item_tags (
                item_id INTEGER NOT NULL REFERENCES clip_items(id) ON DELETE RESTRICT,
                tag_id INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
                PRIMARY KEY (item_id, tag_id)
            );
            CREATE TABLE favorite_locks (
                item_id INTEGER PRIMARY KEY REFERENCES clip_items(id) ON DELETE RESTRICT,
                locked_at INTEGER NOT NULL
            );
            CREATE TABLE sync_oplog (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                sync_uuid TEXT NOT NULL,
                op_kind TEXT NOT NULL,
                hlc_clock TEXT NOT NULL,
                payload_json TEXT NOT NULL DEFAULT '{}',
                created_at INTEGER NOT NULL
            );
            INSERT INTO schema_meta(key, value) VALUES ('version', '3');
            "#,
    )?;
    Ok(())
}

#[test]
fn counterexample_v3_to_v4_migration_unpacks_large_richtext_blob_restores_masked_preview_and_drops_legacy_columns()
-> TestResult {
    let dir = TempDirGuard::new("v3_to_v4_ssot")?;
    let db_path = dir.path().join("history.db");
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);

    // Prepare a > 64 KiB legacy RichText JSON payload stored in `clip_items.blob_ref` while
    // `item_formats` only had a stale `text/plain` row (the exact pre-v4 data-loss failure mode).
    let large_html = format!(
        "<article>{}</article>",
        "<p>Rich paragraph</p>".repeat(4_000)
    );
    let large_rtf = format!("{{\\rtf1\\ansi {}}}", "Formatted line\\par ".repeat(3_500));
    let large_plain = "Large rich document summary";
    let legacy_rich_json = serde_json::json!({
        "plain": large_plain,
        "html": large_html,
        "rtf": large_rtf,
    })
    .to_string();
    assert!(legacy_rich_json.len() > 64 * 1024);
    let legacy_rich_blob = blobs.put_bytes(legacy_rich_json.as_bytes())?;

    let legacy_secret = "export   API_KEY=ghp_AbCdEfGhIjKlMnOpQrStUvWxYz1234567890";
    let masked_preview = "export   API_KEY=ghp_••••7890";
    let masked_meta = serde_json::json!({
        "masked_preview": masked_preview,
        "custom_tag": "preserved"
    })
    .to_string();

    {
        let conn = Connection::open(&db_path)?;
        create_legacy_v3_schema(&conn)?;

        conn.execute(
            "INSERT INTO clip_items (
                id, content_hash, kind, preview_text, search_text, blob_ref,
                byte_size, created_at, updated_at, sync_uuid, hlc_clock
             ) VALUES (1, 'h_big_rich', 'rich_text', ?1, ?1, ?2, ?3, 1000, 1000, ?4, ?5)",
            params![
                large_plain,
                legacy_rich_blob,
                legacy_rich_json.len() as i64,
                UuidV7::deterministic_from_legacy_row(1000, 1, "h_big_rich").to_string(),
                HlcTimestamp::initial_for_wall_ms(1000).encode_sortable(),
            ],
        )?;
        // Simulate legacy v3 partial backfill that only wrote text/plain and omitted html/rtf.
        conn.execute(
            "INSERT INTO item_formats (item_id, tier, format_name, inline_data, byte_size, sort_order)
             VALUES (1, 'canonical', 'text/plain', ?1, ?2, 0)",
            params![large_plain.as_bytes(), large_plain.len() as i64],
        )?;

        conn.execute(
            "INSERT INTO clip_items (
                id, content_hash, kind, preview_text, search_text, payload_inline, meta_json,
                byte_size, created_at, updated_at, sync_uuid, hlc_clock
             ) VALUES (2, 'h_masked', 'text', ?1, ?2, ?2, ?3, ?4, 2000, 2000, ?5, ?6)",
            params![
                masked_preview,
                legacy_secret,
                masked_meta,
                legacy_secret.len() as i64,
                UuidV7::deterministic_from_legacy_row(2000, 2, "h_masked").to_string(),
                HlcTimestamp::initial_for_wall_ms(2000).encode_sortable(),
            ],
        )?;
    }

    let store = HistoryStore::open(&db_path, Arc::clone(&blobs))?;

    // 1. Schema version is now 4 and legacy dual-track columns are physically gone.
    let raw_conn = Connection::open(&db_path)?;
    let version: String = raw_conn.query_row(
        "SELECT value FROM schema_meta WHERE key = 'version'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(version, "4");
    let mut stmt = raw_conn.prepare("PRAGMA table_info(clip_items)")?;
    let col_names: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    assert!(!col_names.iter().any(|c| c == "payload_inline"));
    assert!(!col_names.iter().any(|c| c == "blob_ref"));

    // 2. Large RichText item has all three canonical formats losslessly reconstructed via item_formats.
    let rich_batch = store
        .clips()
        .load_write_batch(cbx_domain::ClipItemId(1), false, None)?;
    assert_eq!(
        rich_batch.primary,
        ClipboardPayload::RichText {
            plain: large_plain.to_owned(),
            html: Some(large_html),
            rtf: Some(large_rtf),
        }
    );

    // 3. Legacy masked_preview row has its sanitized preview restored and legacy meta_json flag removed.
    let unmasked = store.clips().get_item(cbx_domain::ClipItemId(2))?;
    assert_eq!(
        unmasked.summary.preview_text,
        "export API_KEY=ghp_AbCdEfGhIjKlMnOpQrStUvWxYz1234567890"
    );
    let meta: serde_json::Value = serde_json::from_str(&unmasked.summary.meta_json)?;
    assert!(meta.get("masked_preview").is_none());
    assert_eq!(
        meta.get("custom_tag").and_then(|v| v.as_str()),
        Some("preserved")
    );
    assert_eq!(
        store
            .clips()
            .load_write_batch(cbx_domain::ClipItemId(2), false, None)?
            .primary,
        ClipboardPayload::Text {
            plain: legacy_secret.to_owned(),
        }
    );

    Ok(())
}
