//! Deterministic compatibility fixtures for `history.db` schemas v1/v3 -> v4 and `vault.db`
//! v1 -> v2, asserting schema versions, lossless field/tag/pin/favorite/format preservation,
//! legacy masked-preview restoration, >64 KiB rich-text unpacking, deterministic UUIDv7/HLC
//! backfill, idempotent re-open, and fail-closed corrupt/malformed counterexamples.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cbx_domain::{
    BlobStorePort, CANONICAL_MIME_IMAGE_PNG, CANONICAL_MIME_TEXT_HTML, CANONICAL_MIME_TEXT_PLAIN,
    CANONICAL_MIME_TEXT_RTF, ClipItemId, ClipKind, FilterTab, FormatTier, GroupId, HlcTimestamp,
    UuidV7,
};
use cbx_storage::{BlobStore, HistoryStore, migrate_history_db, migrate_vault_db, sha256_hex};
use rusqlite::Connection;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const FIXTURE_ROOT: &str = "tests/fixtures/compat";
const LARGE_RICH_HASH: &str = "c0b5a2c698fc0ea5591d5e52d2f5ff11acd979d88837ab0fb80c05b13d811529";
const IMAGE_BLOB_HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> std::io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "cbx_compat_storage_{label}_{}_{nanos}",
            std::process::id()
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

fn fixture_path(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(FIXTURE_ROOT)
        .join(rel)
}

fn materialize_sql_db(db_path: &Path, sql_fixture: &str) -> Result<(), Box<dyn std::error::Error>> {
    let sql = fs::read_to_string(fixture_path(sql_fixture))?;
    let conn = Connection::open(db_path)?;
    conn.execute_batch(&sql)?;
    Ok(())
}

fn open_store(dir: &Path) -> Result<HistoryStore, Box<dyn std::error::Error>> {
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.join("blobs"))?);
    Ok(HistoryStore::open(&dir.join("history.db"), blobs)?)
}

fn assert_deterministic_legacy_identity(
    store: &HistoryStore,
    id: i64,
    created_at_ms: i64,
    content_hash: &str,
    updated_at_ms: i64,
) -> TestResult {
    let item = store.clips().get_item(ClipItemId(id))?;
    let expected_uuid =
        UuidV7::deterministic_from_legacy_row(created_at_ms, id, content_hash).to_string();
    assert_eq!(
        item.summary.sync_uuid, expected_uuid,
        "deterministic UUIDv7 backfill for item {id}"
    );
    assert!(UuidV7::parse(&item.summary.sync_uuid).is_some());
    assert_eq!(item.summary.created_at_ms, created_at_ms);
    assert_eq!(item.summary.updated_at_ms, updated_at_ms);
    Ok(())
}

#[test]
fn history_v1_fixture_migrates_losslessly_to_v4_and_reopens_idempotently() -> TestResult {
    let dir = TempDirGuard::new("v1")?;
    let db_path = dir.path().join("history.db");
    materialize_sql_db(&db_path, "history_v1.sql")?;

    let store = open_store(dir.path())?;
    assert_eq!(store.pragma_temp_store()?, 2);
    assert_eq!(store.clips().total_count()?, 2);

    let item1 = store.clips().get_item(ClipItemId(1))?;
    assert_eq!(item1.summary.preview_text, "legacy v1 plain note");
    assert_eq!(item1.full_text, "legacy v1 plain note");
    assert_eq!(item1.summary.alias, "Old note");
    assert_eq!(item1.summary.ocr_text, "ocr-legacy");
    assert_eq!(item1.summary.source_app_name.as_deref(), Some("Notepad"));
    assert_eq!(item1.summary.group_id, Some(GroupId(1)));
    assert!(item1.summary.is_favorite);
    assert_eq!(item1.summary.pin_order, None);
    assert_eq!(item1.summary.use_count, 3);
    assert_deterministic_legacy_identity(
        &store,
        1,
        1_700_000_000_000,
        "legacy_v1_text_hash_0001",
        1_700_000_001_000,
    )?;
    let formats1 = store.clips().load_item_formats(ClipItemId(1))?;
    assert_eq!(formats1.len(), 1);
    assert_eq!(formats1[0].tier, FormatTier::Canonical);
    assert_eq!(formats1[0].format_name, CANONICAL_MIME_TEXT_PLAIN);
    assert_eq!(
        formats1[0].inline_data.as_deref(),
        Some(b"legacy v1 plain note".as_slice())
    );

    let item2 = store.clips().get_item(ClipItemId(2))?;
    assert_eq!(item2.summary.kind, ClipKind::RichText);
    assert_deterministic_legacy_identity(
        &store,
        2,
        1_700_000_002_000,
        "legacy_v1_rich_hash_0002",
        1_700_000_002_000,
    )?;
    let formats2 = store.clips().load_item_formats(ClipItemId(2))?;
    assert_eq!(formats2.len(), 3);
    assert_eq!(formats2[0].format_name, CANONICAL_MIME_TEXT_PLAIN);
    assert_eq!(
        formats2[0].inline_data.as_deref(),
        Some(b"Legacy rich summary".as_slice())
    );
    assert_eq!(formats2[1].format_name, CANONICAL_MIME_TEXT_HTML);
    assert_eq!(
        formats2[1].inline_data.as_deref(),
        Some(b"<b>Legacy rich summary</b>".as_slice())
    );
    assert_eq!(formats2[2].format_name, CANONICAL_MIME_TEXT_RTF);

    let groups = store.taxonomy().list_groups()?;
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].id, GroupId(1));
    assert_eq!(groups[0].name, "LegacyWork");
    assert_eq!(groups[0].color.as_deref(), Some("#336699"));
    assert_eq!(groups[0].sort_order, 2);

    assert_eq!(store.clips().list_pinned_ids()?, Vec::<ClipItemId>::new());
    drop(store);

    // Inspect migrated schema directly after closing the store.
    let conn = Connection::open(&db_path)?;
    let version: String = conn.query_row(
        "SELECT value FROM schema_meta WHERE key = 'version'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(version, "4");
    for obsolete in ["payload_inline", "blob_ref"] {
        let present: i64 = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('clip_items') WHERE name = ?1)",
            [obsolete],
            |row| row.get(0),
        )?;
        assert_eq!(present, 0, "obsolete column {obsolete} must be dropped");
    }
    let hlc1: String =
        conn.query_row("SELECT hlc_clock FROM clip_items WHERE id = 1", [], |row| {
            row.get(0)
        })?;
    assert_eq!(
        hlc1,
        HlcTimestamp::initial_for_wall_ms(1_700_000_001_000).encode_sortable()
    );
    let fav_locked: i64 = conn.query_row(
        "SELECT locked_at FROM favorite_locks WHERE item_id = 1",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(fav_locked, 1_700_000_001_000);
    let trigger_count: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'clip_items_%'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        trigger_count, 6,
        "all v4 FTS and favorite-lock triggers restored"
    );
    drop(conn);

    // Re-open is idempotent: same row count, same deterministic UUIDs and formats.
    let reopened = open_store(dir.path())?;
    assert_eq!(reopened.clips().total_count()?, 2);
    assert_deterministic_legacy_identity(
        &reopened,
        1,
        1_700_000_000_000,
        "legacy_v1_text_hash_0001",
        1_700_000_001_000,
    )?;
    assert_eq!(reopened.clips().load_item_formats(ClipItemId(2))?.len(), 3);
    Ok(())
}

#[test]
fn history_v3_fixture_migrates_to_v4_preserving_pins_tags_favorites_previews_and_formats()
-> TestResult {
    let dir = TempDirGuard::new("v3")?;
    let db_path = dir.path().join("history.db");
    materialize_sql_db(&db_path, "history_v3.sql")?;

    // Seed the legacy CAS blob referenced by the >64 KiB rich-text row before opening.
    let payload_bytes = fs::read(fixture_path("v3_large_rich_payload.json"))?;
    assert_eq!(sha256_hex(&payload_bytes), LARGE_RICH_HASH);
    let blob_store = BlobStore::new(dir.path().join("blobs"))?;
    assert_eq!(blob_store.put_bytes(&payload_bytes)?, LARGE_RICH_HASH);
    let blobs: Arc<dyn BlobStorePort> = Arc::new(blob_store);
    let store = HistoryStore::open(&db_path, blobs)?;

    assert_eq!(store.clips().total_count()?, 7);
    let pinned = store.clips().list_pinned_ids()?;

    assert_v3_pins_taxonomy_and_masked_previews(&store)?;
    assert_v3_formats_and_identities(&store, &payload_bytes)?;

    // Close and inspect schema/favorite_locks/sync_oplog persistence.
    drop(store);
    let conn = Connection::open(&db_path)?;
    let version: String = conn.query_row(
        "SELECT value FROM schema_meta WHERE key = 'version'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(version, "4");
    let lock10: i64 = conn.query_row(
        "SELECT locked_at FROM favorite_locks WHERE item_id = 10",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(lock10, 1_700_000_003_000);
    let lock11: i64 = conn.query_row(
        "SELECT locked_at FROM favorite_locks WHERE item_id = 11",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        lock11, 1_700_000_005_500,
        "existing favorite lock timestamp is preserved"
    );
    let oplog_rows: i64 =
        conn.query_row("SELECT count(*) FROM sync_oplog", [], |row| row.get(0))?;
    assert!(oplog_rows >= 1, "legacy sync_oplog rows survive migration");
    let payload_columns: i64 = conn.query_row(
        "SELECT count(*) FROM pragma_table_info('clip_items') WHERE name IN ('payload_inline', 'blob_ref')",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(payload_columns, 0);
    drop(conn);

    // Scenario integration: open -> list/search/snapshot -> close -> reopen.
    let reopened = open_store(dir.path())?;
    // Default `All` list hides favorites; including favorites returns all 7 active rows.
    let default_listed = reopened
        .clips()
        .query_summaries(FilterTab::All, None, "", 50)?;
    assert_eq!(default_listed.len(), 6);
    assert_eq!(default_listed[0].id, ClipItemId(10));
    assert!(
        default_listed
            .iter()
            .all(|summary| summary.id != ClipItemId(11)),
        "favorite row 11 is hidden by default All view"
    );
    let listed = reopened
        .clips()
        .query_summary_rows_only(FilterTab::All, None, false, 50)?;
    assert_eq!(listed.len(), 7);
    assert_eq!(listed[0].id, ClipItemId(10));
    assert_eq!(listed[1].id, ClipItemId(11));
    let searched =
        reopened
            .clips()
            .query_search_candidates(FilterTab::All, None, "pinned", false, 10)?;
    let searched_ids: Vec<ClipItemId> = searched.iter().map(|c| c.summary.id).collect();
    assert_eq!(searched_ids, vec![ClipItemId(10), ClipItemId(11)]);
    let snapshot = reopened.clips().export_all_items_with_formats()?;
    assert_eq!(snapshot.len(), 7);
    let snap14 = snapshot
        .iter()
        .find(|(item, _)| item.summary.id == ClipItemId(14))
        .ok_or("item 14 missing from snapshot")?;
    assert_eq!(snap14.1.len(), 3);
    assert!(
        snap14
            .1
            .iter()
            .any(|fmt| fmt.format_name == CANONICAL_MIME_TEXT_HTML && fmt.blob_hash.is_some())
    );
    drop(reopened);

    let final_open = open_store(dir.path())?;
    assert_eq!(final_open.clips().total_count()?, 7);
    assert_eq!(final_open.clips().list_pinned_ids()?, pinned);
    final_open
        .clips()
        .update_alias(ClipItemId(10), "restored-alias")?;
    let expected = final_open.clips().export_all_items_with_formats()?;
    let projection = final_open
        .clips()
        .query_summary_rows_only(FilterTab::All, None, false, 50)?;
    assert_eq!(
        projection.iter().map(|row| row.id.0).collect::<Vec<_>>(),
        [10, 11, 16, 15, 14, 13, 12]
    );
    assert_eq!(projection[0].alias, "restored-alias");
    drop(final_open);

    // Interrupt an uncommitted mutation, then rebuild the actual external-content FTS index.
    {
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            "BEGIN IMMEDIATE; UPDATE clip_items SET alias = 'incomplete' WHERE id = 10;",
        )?;
    }
    {
        let conn = Connection::open(&db_path)?;
        conn.execute_batch("INSERT INTO clip_items_fts(clip_items_fts) VALUES ('rebuild');
                            INSERT INTO clip_items_fts(clip_items_fts, rank) VALUES ('integrity-check', 1);")?;
        assert_eq!(
            conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
            "ok"
        );
    }
    for _ in 0..2 {
        let cold = open_store(dir.path())?;
        assert_eq!(cold.clips().export_all_items_with_formats()?, expected);
        assert_eq!(
            cold.clips()
                .query_summary_rows_only(FilterTab::All, None, false, 50)?,
            projection
        );
        assert_eq!(cold.clips().list_pinned_ids()?, pinned);
        assert_eq!(
            BlobStore::new(dir.path().join("blobs"))?.get_bytes(LARGE_RICH_HASH)?,
            payload_bytes
        );
    }
    Ok(())
}

#[test]
fn vault_v1_fixture_migrates_to_v2_losslessly_and_idempotently() -> TestResult {
    let dir = TempDirGuard::new("vault")?;
    let db_path = dir.path().join("vault.db");
    materialize_sql_db(&db_path, "vault_v1.sql")?;

    let conn = Connection::open(&db_path)?;
    migrate_vault_db(&conn)?;
    let version: String = conn.query_row(
        "SELECT value FROM vault_meta WHERE key = 'version'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(version, "2");
    let columns: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(vault_entries)")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
        let mut out = Vec::new();
        for col in rows {
            out.push(col?);
        }
        out
    };
    for expected in ["login_url", "category", "totp_secret"] {
        assert!(columns.iter().any(|c| c == expected), "missing {expected}");
    }
    let (title, username, login_url, category, totp, auto_submit, updated_at): (
        String,
        String,
        String,
        String,
        String,
        i64,
        i64,
    ) = conn.query_row(
        "SELECT title, username, login_url, category, totp_secret, auto_submit, updated_at
         FROM vault_entries WHERE id = 1",
        [],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        },
    )?;
    assert_eq!(title, "Legacy Bank");
    assert_eq!(username, "alice@example.com");
    assert_eq!(login_url, "");
    assert_eq!(category, "common");
    assert_eq!(totp, "");
    assert_eq!(auto_submit, 1);
    assert_eq!(updated_at, 1_700_000_011_000);
    let entry2_auto_submit: i64 = conn.query_row(
        "SELECT auto_submit FROM vault_entries WHERE id = 2",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(entry2_auto_submit, 0);

    // Re-running migration is idempotent and preserves both rows.
    migrate_vault_db(&conn)?;
    let count: i64 = conn.query_row("SELECT count(*) FROM vault_entries", [], |row| row.get(0))?;
    assert_eq!(count, 2);
    let version_after: String = conn.query_row(
        "SELECT value FROM vault_meta WHERE key = 'version'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(version_after, "2");
    Ok(())
}

#[test]
fn corrupt_and_malformed_counterexamples_fail_closed_without_resetting_data() -> TestResult {
    // Corrupt non-SQLite history.db must be rejected before any schema mutation.
    let dir = TempDirGuard::new("corrupt_history")?;
    let db_path = dir.path().join("history.db");
    let corrupt_fixture = fixture_path("counterexamples/history_corrupt.db");
    fs::copy(&corrupt_fixture, &db_path)?;
    let before = fs::read(&db_path)?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let res = HistoryStore::open(&db_path, blobs);
    assert!(res.is_err(), "corrupt history.db must fail closed");
    assert_eq!(fs::read(&db_path)?, before);

    // Malformed legacy schema missing required `byte_size` column must fail migration.
    let dir = TempDirGuard::new("malformed_history_schema")?;
    let db_path = dir.path().join("history.db");
    materialize_sql_db(
        &db_path,
        "counterexamples/history_v3_missing_required_column.sql",
    )?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let res = HistoryStore::open(&db_path, blobs);
    assert!(res.is_err(), "malformed legacy schema must fail closed");
    let conn = Connection::open(&db_path)?;
    let rows: i64 = conn.query_row("SELECT count(*) FROM clip_items", [], |row| row.get(0))?;
    assert_eq!(rows, 1, "source row must not be deleted or reset");
    drop(conn);

    // Corrupt vault.db fails migration without truncating the file.
    let dir = TempDirGuard::new("corrupt_vault")?;
    let vault_path = dir.path().join("vault.db");
    let corrupt_vault = fixture_path("counterexamples/vault_corrupt.db");
    fs::copy(&corrupt_vault, &vault_path)?;
    let before = fs::read(&vault_path)?;
    let conn = Connection::open(&vault_path)?;
    let res = migrate_vault_db(&conn);
    assert!(res.is_err(), "corrupt vault.db must fail closed");
    drop(conn);
    assert_eq!(fs::read(&vault_path)?, before);

    // Direct `migrate_history_db` corrupt input also fails closed.
    let conn = Connection::open_in_memory()?;
    conn.execute_batch("CREATE TABLE clip_items (id INTEGER);")?;
    let mem_blobs = BlobStore::new(dir.path().join("mem_blobs"))?;
    let res = migrate_history_db(&conn, &mem_blobs);
    assert!(res.is_err());
    Ok(())
}

#[test]
fn future_history_and_vault_schema_versions_fail_closed_without_rewriting_metadata() -> TestResult {
    let dir = TempDirGuard::new("future_schema")?;

    let history_path = dir.path().join("history_future.db");
    materialize_sql_db(&history_path, "counterexamples/history_future_v9.sql")?;
    let history_blobs = BlobStore::new(dir.path().join("history_blobs"))?;
    let conn = Connection::open(&history_path)?;
    let err = migrate_history_db(&conn, &history_blobs)
        .err()
        .ok_or("future history schema must be rejected")?;
    assert!(
        err.to_string()
            .contains("unsupported history schema version 9"),
        "unexpected history error: {err}"
    );
    let version: String = conn.query_row(
        "SELECT value FROM schema_meta WHERE key = 'version'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        version, "9",
        "future history version must not be overwritten"
    );
    drop(conn);

    let vault_path = dir.path().join("vault_future.db");
    materialize_sql_db(&vault_path, "counterexamples/vault_future_v9.sql")?;
    let conn = Connection::open(&vault_path)?;
    let err = migrate_vault_db(&conn)
        .err()
        .ok_or("future vault schema must be rejected")?;
    assert!(
        err.to_string()
            .contains("unsupported vault schema version 9"),
        "unexpected vault error: {err}"
    );
    let version: String = conn.query_row(
        "SELECT value FROM vault_meta WHERE key = 'version'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(version, "9", "future vault version must not be overwritten");
    drop(conn);

    // Corrupt version metadata must also fail closed instead of resetting to current schema.
    let corrupt_path = dir.path().join("history_corrupt_version.db");
    let conn = Connection::open(&corrupt_path)?;
    conn.execute_batch(
        "CREATE TABLE schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         INSERT INTO schema_meta (key, value) VALUES ('version', 'not-a-number');
         CREATE TABLE clip_items (id INTEGER PRIMARY KEY);",
    )?;
    let corrupted_blobs = BlobStore::new(dir.path().join("corrupt_blobs"))?;
    let res = migrate_history_db(&conn, &corrupted_blobs);
    assert!(res.is_err(), "non-numeric schema version must fail closed");
    Ok(())
}

fn assert_v3_pins_taxonomy_and_masked_previews(store: &HistoryStore) -> TestResult {
    // Duplicate pin slots compact deterministically to 1, 2 ordered by id.
    let pinned = store.clips().list_pinned_ids()?;
    assert_eq!(pinned, vec![ClipItemId(10), ClipItemId(11)]);
    let item10 = store.clips().get_item(ClipItemId(10))?;
    let item11 = store.clips().get_item(ClipItemId(11))?;
    assert_eq!(item10.summary.pin_order, Some(1));
    assert_eq!(item11.summary.pin_order, Some(2));
    assert!(
        !item10.summary.is_favorite,
        "pin_order is orthogonal to favorite"
    );
    assert!(item11.summary.is_favorite);
    assert_eq!(item10.summary.group_id, Some(GroupId(1)));
    assert_eq!(item10.summary.alias, "Alpha alias");
    assert_eq!(item10.summary.use_count, 2);
    assert_eq!(item10.summary.preview_text, "pinned alpha");

    // Tags, groups, and locks survive unchanged.
    let tags10 = store.taxonomy().list_item_tags(ClipItemId(10))?;
    assert_eq!(tags10, vec!["work".to_owned()]);
    let tags11 = store.taxonomy().list_item_tags(ClipItemId(11))?;
    assert_eq!(tags11, vec!["urgent".to_owned()]);
    let all_tags = store.taxonomy().list_all_tags()?;
    assert_eq!(all_tags.len(), 2);
    let groups = store.taxonomy().list_groups()?;
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].name, "Projects");

    // Legacy masked previews (boolean and string markers) restore sanitized search text.
    let masked_bool = store.clips().get_item(ClipItemId(12))?;
    assert_eq!(
        masked_bool.summary.preview_text,
        "secret recovery token alpha beta"
    );
    assert!(!masked_bool.summary.meta_json.contains("masked_preview"));
    assert!(
        masked_bool
            .summary
            .meta_json
            .contains("\"source\":\"legacy\"")
    );
    let masked_str = store.clips().get_item(ClipItemId(13))?;
    assert_eq!(
        masked_str.summary.preview_text,
        "Recovered rich secret preview text"
    );
    assert!(!masked_str.summary.meta_json.contains("masked_preview"));

    Ok(())
}

fn assert_v3_formats_and_identities(store: &HistoryStore, payload_bytes: &[u8]) -> TestResult {
    // Existing formats are preserved; missing ones are backfilled from legacy columns.
    let formats10 = store.clips().load_item_formats(ClipItemId(10))?;
    assert_eq!(formats10.len(), 1);
    assert_eq!(
        formats10[0].inline_data.as_deref(),
        Some(b"pinned alpha".as_slice())
    );
    let formats16 = store.clips().load_item_formats(ClipItemId(16))?;
    assert_eq!(formats16.len(), 1);
    assert_eq!(
        formats16[0].inline_data.as_deref(),
        Some(b"kept format".as_slice()),
        "pre-existing item_formats row must not be overwritten by legacy payload_inline"
    );

    // >64 KiB rich text blob_ref is unpacked into canonical plain/html/rtf formats.
    let payload_json: serde_json::Value = serde_json::from_slice(payload_bytes)?;
    let expected_html = payload_json["html"].as_str().ok_or("html field missing")?;
    assert!(expected_html.len() > 64 * 1024);
    let formats14 = store.clips().load_item_formats(ClipItemId(14))?;
    assert_eq!(formats14.len(), 3);
    assert_eq!(formats14[0].format_name, CANONICAL_MIME_TEXT_PLAIN);
    assert_eq!(
        formats14[0].inline_data.as_deref(),
        Some(b"Legacy rich text baseline".as_slice())
    );
    assert_eq!(formats14[1].format_name, CANONICAL_MIME_TEXT_HTML);
    let html_hash = formats14[1]
        .blob_hash
        .as_deref()
        .ok_or("html must be blob-backed")?;
    assert_eq!(html_hash, sha256_hex(expected_html.as_bytes()));
    assert_eq!(
        store.blobs().get_bytes(html_hash)?,
        expected_html.as_bytes()
    );
    assert_eq!(formats14[1].byte_size, expected_html.len() as u64);
    assert_eq!(formats14[2].format_name, CANONICAL_MIME_TEXT_RTF);
    assert_eq!(
        formats14[2].inline_data.as_deref(),
        Some(b"{\\rtf1 legacy}".as_slice())
    );

    // Image blob_ref maps to canonical image/png blob format.
    let formats15 = store.clips().load_item_formats(ClipItemId(15))?;
    assert_eq!(formats15.len(), 1);
    assert_eq!(formats15[0].format_name, CANONICAL_MIME_IMAGE_PNG);
    assert_eq!(formats15[0].blob_hash.as_deref(), Some(IMAGE_BLOB_HASH));
    assert_eq!(formats15[0].byte_size, 12_345);

    // Legacy UUIDv7/HLC backfill is deterministic for every row that lacked sync identity.
    assert_deterministic_legacy_identity(
        store,
        10,
        1_700_000_003_000,
        "v3_pinned_alpha_hash",
        1_700_000_003_000,
    )?;
    assert_deterministic_legacy_identity(
        store,
        14,
        1_700_000_008_000,
        "v3_large_rich_hash",
        1_700_000_008_000,
    )?;
    assert_deterministic_legacy_identity(
        store,
        15,
        1_700_000_009_000,
        "v3_image_hash",
        1_700_000_009_000,
    )?;

    Ok(())
}
