//! Idempotent SQLite schema definitions and lossless migrations for `history.db` and `vault.db`.
//!
//! Schema v4 establishes `item_formats` as the single source of truth for all canonical and
//! OS-native clipboard payloads, backfilling legacy `> 64 KiB` rich-text JSON blobs and
//! restoring legacy masked previews before dropping the obsolete `payload_inline` and
//! `blob_ref` columns from `clip_items`.

use cbx_domain::NewFormatRecord;
use std::collections::BTreeSet;

use cbx_domain::{
    BlobStorePort, CANONICAL_MIME_IMAGE_PNG, CANONICAL_MIME_TEXT_HTML, CANONICAL_MIME_TEXT_PLAIN,
    CANONICAL_MIME_TEXT_RTF, CANONICAL_MIME_URI_LIST, ClipKind, HlcTimestamp, OsKind, StorageError,
    UuidV7,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

const LEGACY_INLINE_FORMAT_LIMIT_BYTES: usize = 64 * 1024;
const MIGRATION_PREVIEW_MAX_CHARS: usize = 240;

const HISTORY_SCHEMA_V4_FRESH: &str = r#"
CREATE TABLE IF NOT EXISTS schema_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS groups (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT NOT NULL UNIQUE,
    color       TEXT,
    sort_order  INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS clip_items (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    content_hash     TEXT NOT NULL UNIQUE,
    kind             TEXT NOT NULL,
    detected_subtype TEXT NOT NULL DEFAULT 'plain',
    detected_lang    TEXT,
    preview_text     TEXT NOT NULL,
    search_text      TEXT NOT NULL,
    pinyin_index     TEXT NOT NULL DEFAULT '',
    ocr_text         TEXT NOT NULL DEFAULT '',
    alias            TEXT NOT NULL DEFAULT '',
    thumb_ref        TEXT,
    meta_json        TEXT NOT NULL DEFAULT '{}',
    source_app_name  TEXT,
    source_app_id    TEXT,
    is_pinned        INTEGER NOT NULL DEFAULT 0,
    group_id         INTEGER REFERENCES groups(id) ON DELETE SET NULL,
    use_count        INTEGER NOT NULL DEFAULT 1,
    byte_size        INTEGER NOT NULL DEFAULT 0,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL,
    pin_order        INTEGER,
    paste_count      INTEGER NOT NULL DEFAULT 0,
    last_pasted_at   INTEGER,
    paste_apps_json  TEXT NOT NULL DEFAULT '{}',
    sync_uuid        TEXT,
    derived_text     TEXT,
    lifecycle_state  TEXT NOT NULL DEFAULT 'active',
    deleted_at       INTEGER,
    hlc_clock        TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS item_formats (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    item_id     INTEGER NOT NULL REFERENCES clip_items(id) ON DELETE CASCADE,
    tier        TEXT NOT NULL,
    os_kind     TEXT,
    format_name TEXT NOT NULL,
    inline_data BLOB,
    blob_hash   TEXT,
    byte_size   INTEGER NOT NULL DEFAULT 0,
    sort_order  INTEGER NOT NULL DEFAULT 0,
    UNIQUE(item_id, tier, format_name)
);
CREATE INDEX IF NOT EXISTS idx_item_formats_item ON item_formats(item_id, sort_order ASC);
CREATE INDEX IF NOT EXISTS idx_item_formats_blob ON item_formats(blob_hash) WHERE blob_hash IS NOT NULL;

CREATE TABLE IF NOT EXISTS tags (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    name       TEXT NOT NULL UNIQUE,
    color      TEXT,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS item_tags (
    item_id INTEGER NOT NULL REFERENCES clip_items(id) ON DELETE RESTRICT,
    tag_id  INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    PRIMARY KEY (item_id, tag_id)
);
CREATE INDEX IF NOT EXISTS idx_item_tags_tag ON item_tags(tag_id);

CREATE TABLE IF NOT EXISTS favorite_locks (
    item_id   INTEGER PRIMARY KEY REFERENCES clip_items(id) ON DELETE RESTRICT,
    locked_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS sync_oplog (
    seq          INTEGER PRIMARY KEY AUTOINCREMENT,
    sync_uuid    TEXT NOT NULL,
    op_kind      TEXT NOT NULL,
    hlc_clock    TEXT NOT NULL,
    payload_json TEXT NOT NULL DEFAULT '{}',
    created_at   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sync_oplog_hlc ON sync_oplog(hlc_clock ASC);

CREATE TABLE IF NOT EXISTS sync_group_clocks (
    group_name TEXT PRIMARY KEY,
    last_hlc   TEXT NOT NULL,
    is_deleted INTEGER NOT NULL DEFAULT 0
);

CREATE VIRTUAL TABLE IF NOT EXISTS clip_items_fts USING fts5(
    search_text,
    alias,
    pinyin_index,
    ocr_text,
    source_app_name,
    content='clip_items',
    content_rowid='id',
    tokenize='unicode61 remove_diacritics 2'
);
"#;

const CLIP_ITEMS_INDEXES_AND_TRIGGERS_V4: &str = r#"
CREATE INDEX IF NOT EXISTS idx_items_kind ON clip_items(kind, updated_at DESC);
CREATE UNIQUE INDEX IF NOT EXISTS idx_items_sync_uuid ON clip_items(sync_uuid);
CREATE INDEX IF NOT EXISTS idx_items_lifecycle_updated
    ON clip_items(lifecycle_state, is_pinned DESC, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_items_thumb_ref
    ON clip_items(thumb_ref) WHERE thumb_ref IS NOT NULL;

DROP TRIGGER IF EXISTS clip_items_ai;
CREATE TRIGGER clip_items_ai AFTER INSERT ON clip_items BEGIN
    INSERT INTO clip_items_fts(rowid, search_text, alias, pinyin_index, ocr_text, source_app_name)
    VALUES (new.id, new.search_text, new.alias, new.pinyin_index, new.ocr_text, COALESCE(new.source_app_name, ''));
END;

DROP TRIGGER IF EXISTS clip_items_ad;
CREATE TRIGGER clip_items_ad AFTER DELETE ON clip_items BEGIN
    INSERT INTO clip_items_fts(clip_items_fts, rowid, search_text, alias, pinyin_index, ocr_text, source_app_name)
    VALUES ('delete', old.id, old.search_text, old.alias, old.pinyin_index, old.ocr_text, COALESCE(old.source_app_name, ''));
END;

DROP TRIGGER IF EXISTS clip_items_au;
CREATE TRIGGER clip_items_au
AFTER UPDATE OF search_text, alias, pinyin_index, ocr_text, source_app_name ON clip_items
WHEN OLD.search_text IS NOT NEW.search_text
  OR OLD.alias IS NOT NEW.alias
  OR OLD.pinyin_index IS NOT NEW.pinyin_index
  OR OLD.ocr_text IS NOT NEW.ocr_text
  OR OLD.source_app_name IS NOT NEW.source_app_name
BEGIN
    INSERT INTO clip_items_fts(clip_items_fts, rowid, search_text, alias, pinyin_index, ocr_text, source_app_name)
    VALUES ('delete', old.id, old.search_text, old.alias, old.pinyin_index, old.ocr_text, COALESCE(old.source_app_name, ''));
    INSERT INTO clip_items_fts(rowid, search_text, alias, pinyin_index, ocr_text, source_app_name)
    VALUES (new.id, new.search_text, new.alias, new.pinyin_index, new.ocr_text, COALESCE(new.source_app_name, ''));
END;

DROP TRIGGER IF EXISTS clip_items_fav_lock_ai;
CREATE TRIGGER clip_items_fav_lock_ai
AFTER INSERT ON clip_items
WHEN NEW.is_pinned != 0 OR NEW.pin_order IS NOT NULL
BEGIN
    INSERT OR IGNORE INTO favorite_locks(item_id, locked_at)
    VALUES (NEW.id, NEW.updated_at);
END;

DROP TRIGGER IF EXISTS clip_items_fav_lock_au_lock;
CREATE TRIGGER clip_items_fav_lock_au_lock
AFTER UPDATE OF is_pinned, pin_order ON clip_items
WHEN NEW.is_pinned != 0 OR NEW.pin_order IS NOT NULL
BEGIN
    INSERT OR IGNORE INTO favorite_locks(item_id, locked_at)
    VALUES (NEW.id, NEW.updated_at);
END;

DROP TRIGGER IF EXISTS clip_items_fav_lock_au_unlock;
CREATE TRIGGER clip_items_fav_lock_au_unlock
AFTER UPDATE OF is_pinned, pin_order ON clip_items
WHEN NEW.is_pinned = 0 AND NEW.pin_order IS NULL
BEGIN
    DELETE FROM favorite_locks WHERE item_id = NEW.id;
END;
"#;

const VAULT_SCHEMA_V1: &str = r#"
CREATE TABLE IF NOT EXISTS vault_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS vault_entries (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    title        TEXT NOT NULL,
    username     TEXT NOT NULL,
    password     TEXT NOT NULL,
    note         TEXT NOT NULL DEFAULT '',
    auto_submit  INTEGER NOT NULL DEFAULT 1,
    pinyin_index TEXT NOT NULL DEFAULT '',
    updated_at   INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_vault_updated ON vault_entries(updated_at DESC);

INSERT OR REPLACE INTO vault_meta(key, value) VALUES ('version', '1');
"#;

fn reject_future_meta_version(
    conn: &Connection,
    meta_table: &str,
    max_supported: u32,
    label: &str,
) -> Result<(), StorageError> {
    if !table_exists(conn, meta_table)? {
        return Ok(());
    }
    let raw: Option<String> = conn
        .query_row(
            &format!("SELECT value FROM {meta_table} WHERE key = 'version'"),
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| {
            StorageError::database(format!("read {label} {meta_table} version failed: {err}"))
        })?;
    let Some(raw) = raw else {
        return Ok(());
    };
    let parsed = raw.trim().parse::<u32>().map_err(|_| {
        StorageError::database(format!(
            "corrupt {label} {meta_table} version {raw:?}: expected unsigned integer"
        ))
    })?;
    if parsed > max_supported {
        return Err(StorageError::database(format!(
            "unsupported {label} schema version {parsed}: newer than supported v{max_supported}"
        )));
    }
    Ok(())
}

fn table_exists(conn: &Connection, table_name: &str) -> Result<bool, StorageError> {
    let exists: i64 = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            params![table_name],
            |row| row.get(0),
        )
        .map_err(|err| StorageError::database(format!("inspect table {table_name}: {err}")))?;
    Ok(exists != 0)
}

/// Applies idempotent schema migrations for `history.db` (fresh v4 or lossless v1 -> v2 -> v3 -> v4).
pub fn migrate_history_db(
    conn: &Connection,
    blobs: &dyn BlobStorePort,
) -> Result<(), StorageError> {
    reject_future_meta_version(conn, "schema_meta", 4, "history")?;
    if !table_exists(conn, "clip_items")? {
        refresh_history_v4_triggers(conn, true)?;
        ensure_v4_covering_indexes(conn)?;
        ensure_sync_group_clocks_table(conn)?;
        conn.execute_batch(
            "INSERT OR REPLACE INTO schema_meta(key, value) VALUES ('version', '4');",
        )
        .map_err(|err| {
            StorageError::database(format!("history schema v4 version stamp failed: {err}"))
        })?;
        return Ok(());
    }

    let existing_cols = read_clip_items_columns(conn)?;
    if existing_cols.contains("payload_inline") || existing_cols.contains("blob_ref") {
        migrate_history_v2(conn)?;
        migrate_history_v3(conn)?;
        migrate_history_v4(conn, blobs)?;
        ensure_sync_group_clocks_table(conn)?;
    } else {
        refresh_history_v4_triggers(conn, false)?;
        crate::history_maintenance::compact_pin_orders(conn)?;
        ensure_v4_covering_indexes(conn)?;
        ensure_sync_group_clocks_table(conn)?;
        conn.execute_batch(
            "INSERT OR REPLACE INTO schema_meta(key, value) VALUES ('version', '4');",
        )
        .map_err(|err| {
            StorageError::database(format!("history schema v4 version update failed: {err}"))
        })?;
    }

    Ok(())
}

fn refresh_history_v4_triggers(conn: &Connection, initialize: bool) -> Result<(), StorageError> {
    // Hold the write lock across all DROP/CREATE pairs so no writer sees a partial trigger set.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate).map_err(|err| {
        StorageError::database(format!(
            "begin history schema v4 trigger refresh failed: {err}"
        ))
    })?;
    if initialize {
        tx.execute_batch(HISTORY_SCHEMA_V4_FRESH).map_err(|err| {
            StorageError::database(format!("history schema v4 init failed: {err}"))
        })?;
    }
    tx.execute_batch(CLIP_ITEMS_INDEXES_AND_TRIGGERS_V4)
        .map_err(|err| {
            StorageError::database(format!("history schema v4 trigger refresh failed: {err}"))
        })?;
    tx.commit().map_err(|err| {
        StorageError::database(format!(
            "commit history schema v4 trigger refresh failed: {err}"
        ))
    })
}

fn ensure_sync_group_clocks_table(conn: &Connection) -> Result<(), StorageError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS sync_group_clocks (
            group_name TEXT PRIMARY KEY,
            last_hlc   TEXT NOT NULL,
            is_deleted INTEGER NOT NULL DEFAULT 0
        );",
    )
    .map_err(|err| {
        StorageError::database(format!("ensure sync_group_clocks table failed: {err}"))
    })?;

    let checked: Option<String> = conn
        .query_row(
            "SELECT value FROM schema_meta WHERE key = 'group_hlc_backfill_checked'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(|err| StorageError::database(format!("read group_hlc_backfill_checked: {err}")))?;
    if checked.as_deref() == Some("1") {
        return Ok(());
    }

    let has_remote_cursors: i64 = conn
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM schema_meta
                WHERE key LIKE 'sync_remote_seq:%' AND CAST(value AS INTEGER) > 0
            )",
            [],
            |r| r.get(0),
        )
        .map_err(|err| {
            StorageError::database(format!("check legacy remote sync cursors: {err}"))
        })?;
    let has_group_clocks: i64 = conn
        .query_row("SELECT EXISTS(SELECT 1 FROM sync_group_clocks)", [], |r| {
            r.get(0)
        })
        .map_err(|err| StorageError::database(format!("check sync_group_clocks rows: {err}")))?;

    if has_remote_cursors != 0 && has_group_clocks == 0 {
        conn.execute(
            "INSERT OR REPLACE INTO schema_meta(key, value) VALUES ('sync_group_clock_replay_pending', '1')",
            [],
        )
        .map_err(|err| {
            StorageError::database(format!("mark sync_group_clock_replay_pending: {err}"))
        })?;
    }
    conn.execute(
        "INSERT OR REPLACE INTO schema_meta(key, value) VALUES ('group_hlc_backfill_checked', '1')",
        [],
    )
    .map_err(|err| StorageError::database(format!("mark group_hlc_backfill_checked: {err}")))?;
    Ok(())
}

fn read_clip_items_columns(conn: &Connection) -> Result<BTreeSet<String>, StorageError> {
    let mut existing_cols = BTreeSet::new();
    let mut stmt = conn
        .prepare("PRAGMA table_info(clip_items)")
        .map_err(|err| StorageError::database(format!("inspect clip_items schema: {err}")))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|err| StorageError::database(format!("read clip_items columns: {err}")))?;
    for col in rows {
        existing_cols.insert(col.map_err(|err| StorageError::database(err.to_string()))?);
    }
    Ok(existing_cols)
}

/// Lossless v2 migration adding independent top-pin ordering and paste frecency telemetry columns.
fn migrate_history_v2(conn: &Connection) -> Result<(), StorageError> {
    let existing_cols = read_clip_items_columns(conn)?;

    let additions = [
        (
            "pin_order",
            "ALTER TABLE clip_items ADD COLUMN pin_order INTEGER",
        ),
        (
            "paste_count",
            "ALTER TABLE clip_items ADD COLUMN paste_count INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "last_pasted_at",
            "ALTER TABLE clip_items ADD COLUMN last_pasted_at INTEGER",
        ),
        (
            "paste_apps_json",
            "ALTER TABLE clip_items ADD COLUMN paste_apps_json TEXT NOT NULL DEFAULT '{}'",
        ),
    ];

    for (col_name, ddl) in additions {
        if !existing_cols.contains(col_name) {
            conn.execute_batch(ddl).map_err(|err| {
                StorageError::database(format!("history migration v2 add {col_name} failed: {err}"))
            })?;
        }
    }

    conn.execute_batch(
        r#"
        CREATE VIRTUAL TABLE IF NOT EXISTS clip_items_fts USING fts5(
            search_text,
            alias,
            pinyin_index,
            ocr_text,
            source_app_name,
            content='clip_items',
            content_rowid='id',
            tokenize='unicode61 remove_diacritics 2'
        );
        INSERT OR REPLACE INTO schema_meta(key, value) VALUES ('version', '2');
        "#,
    )
    .map_err(|err| {
        StorageError::database(format!("history migration v2 finalize failed: {err}"))
    })?;

    Ok(())
}

/// Lossless v3 migration adding `UUIDv7` sync identity, HLC causality timestamps, tombstone
/// lifecycle columns, `1:N` `item_formats` table, `tags`, `item_tags`, `favorite_locks`,
/// and `sync_oplog`.
fn migrate_history_v3(conn: &Connection) -> Result<(), StorageError> {
    let existing_cols = read_clip_items_columns(conn)?;

    let additions = [
        (
            "sync_uuid",
            "ALTER TABLE clip_items ADD COLUMN sync_uuid TEXT",
        ),
        (
            "derived_text",
            "ALTER TABLE clip_items ADD COLUMN derived_text TEXT",
        ),
        (
            "lifecycle_state",
            "ALTER TABLE clip_items ADD COLUMN lifecycle_state TEXT NOT NULL DEFAULT 'active'",
        ),
        (
            "deleted_at",
            "ALTER TABLE clip_items ADD COLUMN deleted_at INTEGER",
        ),
        (
            "hlc_clock",
            "ALTER TABLE clip_items ADD COLUMN hlc_clock TEXT NOT NULL DEFAULT ''",
        ),
    ];

    for (col_name, ddl) in additions {
        if !existing_cols.contains(col_name) {
            conn.execute_batch(ddl).map_err(|err| {
                StorageError::database(format!("history migration v3 add {col_name} failed: {err}"))
            })?;
        }
    }

    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS item_formats (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            item_id     INTEGER NOT NULL REFERENCES clip_items(id) ON DELETE CASCADE,
            tier        TEXT NOT NULL,
            os_kind     TEXT,
            format_name TEXT NOT NULL,
            inline_data BLOB,
            blob_hash   TEXT,
            byte_size   INTEGER NOT NULL DEFAULT 0,
            sort_order  INTEGER NOT NULL DEFAULT 0,
            UNIQUE(item_id, tier, format_name)
        );
        CREATE INDEX IF NOT EXISTS idx_item_formats_item ON item_formats(item_id, sort_order ASC);
        CREATE INDEX IF NOT EXISTS idx_item_formats_blob ON item_formats(blob_hash) WHERE blob_hash IS NOT NULL;

        CREATE TABLE IF NOT EXISTS tags (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            name       TEXT NOT NULL UNIQUE,
            color      TEXT,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS item_tags (
            item_id INTEGER NOT NULL REFERENCES clip_items(id) ON DELETE RESTRICT,
            tag_id  INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
            PRIMARY KEY (item_id, tag_id)
        );
        CREATE INDEX IF NOT EXISTS idx_item_tags_tag ON item_tags(tag_id);

        CREATE TABLE IF NOT EXISTS favorite_locks (
            item_id   INTEGER PRIMARY KEY REFERENCES clip_items(id) ON DELETE RESTRICT,
            locked_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS sync_oplog (
            seq          INTEGER PRIMARY KEY AUTOINCREMENT,
            sync_uuid    TEXT NOT NULL,
            op_kind      TEXT NOT NULL,
            hlc_clock    TEXT NOT NULL,
            payload_json TEXT NOT NULL DEFAULT '{}',
            created_at   INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_sync_oplog_hlc ON sync_oplog(hlc_clock ASC);
        "#,
    )
    .map_err(|err| StorageError::database(format!("history migration v3 tables failed: {err}")))?;

    conn.execute_batch("SAVEPOINT cbx_migrate_v3_backfill;")
        .map_err(|err| {
            StorageError::database(format!("begin migrate_v3 backfill savepoint: {err}"))
        })?;

    let backfill_res = (|| -> Result<(), StorageError> {
        let legacy_rows: Vec<(i64, String, i64, i64, Option<String>, String)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT id, content_hash, created_at, updated_at, sync_uuid, hlc_clock
                     FROM clip_items
                     WHERE sync_uuid IS NULL OR sync_uuid = '' OR hlc_clock = ''",
                )
                .map_err(|err| {
                    StorageError::database(format!("prepare legacy sync_uuid scan: {err}"))
                })?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                })
                .map_err(|err| {
                    StorageError::database(format!("query legacy sync_uuid scan: {err}"))
                })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|err| StorageError::database(err.to_string()))?);
            }
            out
        };

        if !legacy_rows.is_empty() {
            let mut upd = conn
                .prepare("UPDATE clip_items SET sync_uuid = ?1, hlc_clock = ?2 WHERE id = ?3")
                .map_err(|err| {
                    StorageError::database(format!("prepare legacy sync_uuid backfill: {err}"))
                })?;
            for (id, content_hash, created_at, updated_at, cur_uuid, cur_hlc) in legacy_rows {
                let next_uuid = match cur_uuid.filter(|s| !s.is_empty()) {
                    Some(existing) => existing,
                    None => UuidV7::deterministic_from_legacy_row(created_at, id, &content_hash)
                        .to_string(),
                };
                let next_hlc = if cur_hlc.is_empty() {
                    HlcTimestamp::initial_for_wall_ms(updated_at).encode_sortable()
                } else {
                    cur_hlc
                };
                upd.execute(params![next_uuid, next_hlc, id])
                    .map_err(|err| {
                        StorageError::database(format!("backfill sync_uuid for {id}: {err}"))
                    })?;
            }
        }

        crate::history_maintenance::compact_pin_orders(conn)?;

        conn.execute(
            "INSERT OR IGNORE INTO favorite_locks(item_id, locked_at)
             SELECT id, updated_at
             FROM clip_items
             WHERE is_pinned != 0 OR pin_order IS NOT NULL",
            [],
        )
        .map_err(|err| StorageError::database(format!("backfill favorite_locks failed: {err}")))?;

        Ok(())
    })();

    if let Err(err) = backfill_res {
        if let Err(rollback_err) = conn.execute_batch(
            "ROLLBACK TO SAVEPOINT cbx_migrate_v3_backfill; RELEASE SAVEPOINT cbx_migrate_v3_backfill;",
        ) {
            tracing::warn!(error = %rollback_err, "migrate_v3 backfill rollback failed");
        }
        return Err(err);
    }

    conn.execute_batch("RELEASE SAVEPOINT cbx_migrate_v3_backfill;")
        .map_err(|err| StorageError::database(format!("release migrate_v3 savepoint: {err}")))?;

    Ok(())
}

fn stage_migration_format(
    blobs: &dyn BlobStorePort,
    mime: &str,
    bytes: &[u8],
) -> Result<NewFormatRecord, StorageError> {
    if bytes.len() <= LEGACY_INLINE_FORMAT_LIMIT_BYTES {
        Ok(NewFormatRecord::canonical_inline(mime, bytes.to_vec()))
    } else {
        let hash = blobs.put_bytes(bytes)?;
        Ok(NewFormatRecord::canonical_blob(
            mime,
            hash,
            bytes.len() as u64,
        ))
    }
}

/// Derives canonical `item_formats` rows from legacy v1-v3 `payload_inline`/`blob_ref` columns,
/// including unpacking `> 64 KiB` rich-text JSON blobs so HTML/RTF formats are never lost.
fn backfill_formats_from_legacy_columns(
    blobs: &dyn BlobStorePort,
    kind: ClipKind,
    payload_inline: Option<&str>,
    blob_ref: Option<&str>,
    byte_size: u64,
    search_text: &str,
) -> Result<Vec<NewFormatRecord>, StorageError> {
    match kind {
        ClipKind::Text => {
            if let Some(hash) = blob_ref {
                Ok(vec![NewFormatRecord::canonical_blob(
                    CANONICAL_MIME_TEXT_PLAIN,
                    hash.to_owned(),
                    byte_size,
                )])
            } else {
                let text = payload_inline.unwrap_or(search_text);
                Ok(vec![NewFormatRecord::canonical_inline(
                    CANONICAL_MIME_TEXT_PLAIN,
                    text.as_bytes().to_vec(),
                )])
            }
        }
        ClipKind::RichText => {
            let raw_json_owned = match (payload_inline, blob_ref) {
                (Some(inline), _) => Some(inline.to_owned()),
                (None, Some(hash)) => blobs
                    .get_bytes(hash)
                    .ok()
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()),
                (None, None) => None,
            };
            if let Some(raw_json) = raw_json_owned
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw_json)
            {
                let mut rows = Vec::with_capacity(3);
                let plain = val["plain"].as_str().unwrap_or(search_text);
                rows.push(stage_migration_format(
                    blobs,
                    CANONICAL_MIME_TEXT_PLAIN,
                    plain.as_bytes(),
                )?);
                if let Some(html) = val["html"].as_str().filter(|s| !s.is_empty()) {
                    rows.push(stage_migration_format(
                        blobs,
                        CANONICAL_MIME_TEXT_HTML,
                        html.as_bytes(),
                    )?);
                }
                if let Some(rtf) = val["rtf"].as_str().filter(|s| !s.is_empty()) {
                    rows.push(stage_migration_format(
                        blobs,
                        CANONICAL_MIME_TEXT_RTF,
                        rtf.as_bytes(),
                    )?);
                }
                return Ok(rows);
            }
            Ok(vec![NewFormatRecord::canonical_inline(
                CANONICAL_MIME_TEXT_PLAIN,
                search_text.as_bytes().to_vec(),
            )])
        }
        ClipKind::Image => {
            if let Some(hash) = blob_ref {
                Ok(vec![NewFormatRecord::canonical_blob(
                    CANONICAL_MIME_IMAGE_PNG,
                    hash.to_owned(),
                    byte_size,
                )])
            } else {
                Ok(Vec::new())
            }
        }
        ClipKind::Files => {
            let uri_list = payload_inline
                .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
                .map(|paths| paths.join("\n"))
                .unwrap_or_else(|| payload_inline.unwrap_or(search_text).to_owned());
            Ok(vec![stage_migration_format(
                blobs,
                CANONICAL_MIME_URI_LIST,
                uri_list.as_bytes(),
            )?])
        }
    }
}

fn sanitize_migrated_preview(raw: &str) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut prev_space = true;
    for ch in raw.chars() {
        let normalized = if ch.is_whitespace() || ch.is_control() {
            ' '
        } else {
            ch
        };
        if normalized == ' ' {
            if !prev_space && count < MIGRATION_PREVIEW_MAX_CHARS {
                out.push(' ');
                count += 1;
            }
            prev_space = true;
        } else if count < MIGRATION_PREVIEW_MAX_CHARS {
            out.push(normalized);
            count += 1;
            prev_space = false;
        } else {
            break;
        }
    }
    out.trim().to_owned()
}

/// Lossless v4 migration:
/// 1. Backfills all missing `item_formats` rows and unpacks legacy `> 64 KiB` rich-text JSON
///    blobs into canonical `text/plain`, `text/html`, and `text/rtf` format rows.
/// 2. One-time restores legacy rows whose `preview_text` was overwritten with `masked_preview`.
/// 3. Rebuilds `clip_items` without the obsolete `payload_inline` and `blob_ref` columns while
///    preserving `rowid`, FTS5 index, triggers, foreign keys, and partial covering indexes.
fn migrate_history_v4(conn: &Connection, blobs: &dyn BlobStorePort) -> Result<(), StorageError> {
    v4_backfill_formats(conn, blobs)?;
    v4_restore_masked_previews(conn)?;
    v4_rebuild_clip_items(conn)
}

fn v4_backfill_formats(conn: &Connection, blobs: &dyn BlobStorePort) -> Result<(), StorageError> {
    struct LegacyRow {
        id: i64,
        kind_raw: String,
        payload_inline: Option<String>,
        blob_ref: Option<String>,
        byte_size: i64,
        search_text: String,
    }

    // 1. Backfill missing formats and repair any v3 >64 KiB rich-text rows whose HTML/RTF lived
    //    only inside the legacy JSON `blob_ref`.
    let backfill_rows: Vec<LegacyRow> = {
        let mut stmt = conn
            .prepare(
                "SELECT c.id, c.kind, c.payload_inline, c.blob_ref, c.byte_size, c.search_text
             FROM clip_items c
             WHERE c.lifecycle_state = 'active'
               AND (
                   NOT EXISTS (SELECT 1 FROM item_formats f WHERE f.item_id = c.id)
                   OR (
                       c.kind = 'rich_text'
                       AND c.blob_ref IS NOT NULL
                       AND NOT EXISTS (
                           SELECT 1 FROM item_formats f
                           WHERE f.item_id = c.id
                             AND f.tier = 'canonical'
                             AND f.format_name IN ('text/html', 'text/rtf')
                       )
                   )
               )",
            )
            .map_err(|err| StorageError::database(format!("prepare v4 format backfill: {err}")))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(LegacyRow {
                    id: r.get(0)?,
                    kind_raw: r.get(1)?,
                    payload_inline: r.get(2)?,
                    blob_ref: r.get(3)?,
                    byte_size: r.get(4)?,
                    search_text: r.get(5)?,
                })
            })
            .map_err(|err| StorageError::database(format!("query v4 format backfill: {err}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|err| StorageError::database(err.to_string()))?);
        }
        out
    };

    if !backfill_rows.is_empty() {
        let mut ins_fmt = conn
            .prepare(
                "INSERT OR REPLACE INTO item_formats (
                item_id, tier, os_kind, format_name, inline_data, blob_hash, byte_size, sort_order
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )
            .map_err(|err| StorageError::database(format!("prepare v4 format insert: {err}")))?;
        for row in backfill_rows {
            let kind = ClipKind::parse(&row.kind_raw).unwrap_or(ClipKind::Text);
            let derived = backfill_formats_from_legacy_columns(
                blobs,
                kind,
                row.payload_inline.as_deref(),
                row.blob_ref.as_deref(),
                row.byte_size.max(0) as u64,
                &row.search_text,
            )?;
            for (order, fmt) in derived.into_iter().enumerate() {
                ins_fmt
                    .execute(params![
                        row.id,
                        fmt.tier.as_str(),
                        fmt.os_kind.map(OsKind::as_code),
                        fmt.format_name,
                        fmt.inline_data,
                        fmt.blob_hash,
                        fmt.byte_size as i64,
                        order as i64,
                    ])
                    .map_err(|err| {
                        StorageError::database(format!(
                            "backfill v4 format for clip {}: {err}",
                            row.id
                        ))
                    })?;
            }
        }
    }
    Ok(())
}

fn v4_restore_masked_previews(conn: &Connection) -> Result<(), StorageError> {
    // 2. One-time cleanup of legacy rows whose persisted `preview_text` was overwritten with
    //    static masked strings before display-time redaction was introduced.
    let masked_rows: Vec<(i64, String, String, String)> = {
        let mut stmt = conn
            .prepare(
                "SELECT id, preview_text, search_text, meta_json
             FROM clip_items
             WHERE lifecycle_state = 'active'
               AND kind IN ('text', 'rich_text')
               AND meta_json LIKE '%\"masked_preview\"%'",
            )
            .map_err(|err| {
                StorageError::database(format!("prepare v4 masked_preview scan: {err}"))
            })?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map_err(|err| {
                StorageError::database(format!("query v4 masked_preview scan: {err}"))
            })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|err| StorageError::database(err.to_string()))?);
        }
        out
    };

    if !masked_rows.is_empty() {
        let mut upd = conn
            .prepare("UPDATE clip_items SET preview_text = ?1, meta_json = ?2 WHERE id = ?3")
            .map_err(|err| {
                StorageError::database(format!("prepare v4 masked_preview update: {err}"))
            })?;
        for (id, preview_text, search_text, meta_json) in masked_rows {
            let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&meta_json) else {
                continue;
            };
            let Some(obj) = val.as_object_mut() else {
                continue;
            };
            let legacy_masked = obj.remove("masked_preview");
            let should_restore = match legacy_masked {
                Some(serde_json::Value::Bool(true)) => true,
                Some(serde_json::Value::String(ref masked)) if !masked.is_empty() => {
                    preview_text == *masked || preview_text == sanitize_migrated_preview(masked)
                }
                _ => false,
            };
            let next_preview = if should_restore && !search_text.trim().is_empty() {
                let restored = sanitize_migrated_preview(&search_text);
                if restored.is_empty() {
                    preview_text
                } else {
                    restored
                }
            } else {
                preview_text
            };
            let next_meta = serde_json::Value::Object(std::mem::take(obj)).to_string();
            upd.execute(params![next_preview, next_meta, id])
                .map_err(|err| {
                    StorageError::database(format!("update v4 masked_preview {id}: {err}"))
                })?;
        }
    }
    Ok(())
}

fn v4_rebuild_clip_items(conn: &Connection) -> Result<(), StorageError> {
    conn.execute_batch("PRAGMA foreign_keys = OFF;")
        .map_err(|err| StorageError::database(format!("disable fk for v4 rebuild: {err}")))?;

    let rebuild_res = (|| -> Result<(), StorageError> {
        conn.execute_batch(
            r#"
        BEGIN IMMEDIATE;

        DROP TRIGGER IF EXISTS clip_items_ai;
        DROP TRIGGER IF EXISTS clip_items_ad;
        DROP TRIGGER IF EXISTS clip_items_au;
        DROP TRIGGER IF EXISTS clip_items_fav_lock_ai;
        DROP TRIGGER IF EXISTS clip_items_fav_lock_au_lock;
        DROP TRIGGER IF EXISTS clip_items_fav_lock_au_unlock;

        DROP TABLE IF EXISTS clip_items_v4;
        CREATE TABLE clip_items_v4 (
            id               INTEGER PRIMARY KEY AUTOINCREMENT,
            content_hash     TEXT NOT NULL UNIQUE,
            kind             TEXT NOT NULL,
            detected_subtype TEXT NOT NULL DEFAULT 'plain',
            detected_lang    TEXT,
            preview_text     TEXT NOT NULL,
            search_text      TEXT NOT NULL,
            pinyin_index     TEXT NOT NULL DEFAULT '',
            ocr_text         TEXT NOT NULL DEFAULT '',
            alias            TEXT NOT NULL DEFAULT '',
            thumb_ref        TEXT,
            meta_json        TEXT NOT NULL DEFAULT '{}',
            source_app_name  TEXT,
            source_app_id    TEXT,
            is_pinned        INTEGER NOT NULL DEFAULT 0,
            group_id         INTEGER REFERENCES groups(id) ON DELETE SET NULL,
            use_count        INTEGER NOT NULL DEFAULT 1,
            byte_size        INTEGER NOT NULL DEFAULT 0,
            created_at       INTEGER NOT NULL,
            updated_at       INTEGER NOT NULL,
            pin_order        INTEGER,
            paste_count      INTEGER NOT NULL DEFAULT 0,
            last_pasted_at   INTEGER,
            paste_apps_json  TEXT NOT NULL DEFAULT '{}',
            sync_uuid        TEXT,
            derived_text     TEXT,
            lifecycle_state  TEXT NOT NULL DEFAULT 'active',
            deleted_at       INTEGER,
            hlc_clock        TEXT NOT NULL DEFAULT ''
        );

        INSERT INTO clip_items_v4 (
            id, content_hash, kind, detected_subtype, detected_lang,
            preview_text, search_text, pinyin_index, ocr_text, alias,
            thumb_ref, meta_json, source_app_name, source_app_id,
            is_pinned, group_id, use_count, byte_size, created_at, updated_at,
            pin_order, paste_count, last_pasted_at, paste_apps_json,
            sync_uuid, derived_text, lifecycle_state, deleted_at, hlc_clock
        )
        SELECT
            id, content_hash, kind, detected_subtype, detected_lang,
            preview_text, search_text, pinyin_index, ocr_text, alias,
            thumb_ref, meta_json, source_app_name, source_app_id,
            is_pinned, group_id, use_count, byte_size, created_at, updated_at,
            pin_order, paste_count, last_pasted_at, paste_apps_json,
            sync_uuid, derived_text, lifecycle_state, deleted_at, hlc_clock
        FROM clip_items;

        DROP TABLE clip_items;
        ALTER TABLE clip_items_v4 RENAME TO clip_items;
        "#,
        )
        .map_err(|err| StorageError::database(format!("v4 clip_items rebuild failed: {err}")))?;

        conn.execute_batch(CLIP_ITEMS_INDEXES_AND_TRIGGERS_V4)
            .map_err(|err| StorageError::database(format!("v4 restore triggers failed: {err}")))?;
        conn.execute_batch(
            "INSERT INTO clip_items_fts(clip_items_fts) VALUES ('rebuild');
         INSERT OR REPLACE INTO schema_meta(key, value) VALUES ('version', '4');
         COMMIT;",
        )
        .map_err(|err| StorageError::database(format!("v4 commit failed: {err}")))?;
        Ok(())
    })();

    if let Err(err) = rebuild_res {
        if let Err(rollback_err) = conn.execute_batch("ROLLBACK;") {
            tracing::warn!(error = %rollback_err, "v4 rebuild rollback failed");
        }
        if let Err(fk_err) = conn.execute_batch("PRAGMA foreign_keys = ON;") {
            tracing::warn!(error = %fk_err, "re-enable foreign_keys after v4 rollback failed");
        }
        return Err(err);
    }

    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .map_err(|err| StorageError::database(format!("re-enable fk after v4 rebuild: {err}")))?;

    let fk_violation: Option<String> = conn
        .query_row("PRAGMA foreign_key_check", [], |r| r.get::<_, String>(0))
        .optional()
        .map_err(|err| StorageError::database(format!("v4 foreign_key_check failed: {err}")))?;
    if let Some(table) = fk_violation {
        return Err(StorageError::database(format!(
            "v4 migration detected foreign key violation in table {table}"
        )));
    }

    ensure_v4_covering_indexes(conn)
}

fn ensure_v4_covering_indexes(conn: &Connection) -> Result<(), StorageError> {
    conn.execute_batch(
        "DROP INDEX IF EXISTS idx_items_pinned_updated;
         DROP INDEX IF EXISTS idx_items_blob_ref;",
    )
    .map_err(|err| StorageError::database(format!("drop obsolete legacy indexes: {err}")))?;
    ensure_index_definition(
        conn,
        "idx_items_group_updated",
        "WHERE group_id IS NOT NULL",
        "CREATE INDEX idx_items_group_updated
            ON clip_items(group_id, updated_at DESC)
            WHERE group_id IS NOT NULL",
    )?;
    ensure_index_definition(
        conn,
        "idx_items_source",
        "WHERE source_app_id IS NOT NULL",
        "CREATE INDEX idx_items_source
            ON clip_items(source_app_id)
            WHERE source_app_id IS NOT NULL",
    )?;
    ensure_index_definition(
        conn,
        "idx_items_last_pasted",
        "WHERE last_pasted_at IS NOT NULL",
        "CREATE INDEX idx_items_last_pasted
            ON clip_items(last_pasted_at DESC)
            WHERE last_pasted_at IS NOT NULL",
    )?;
    ensure_index_definition(
        conn,
        "idx_items_pin_order",
        "(lifecycle_state, pin_order ASC, id ASC)",
        "CREATE INDEX idx_items_pin_order
            ON clip_items(lifecycle_state, pin_order ASC, id ASC)
            WHERE lifecycle_state = 'active' AND pin_order IS NOT NULL",
    )?;
    ensure_index_definition(
        conn,
        "idx_items_unpinned_updated",
        "(lifecycle_state, updated_at DESC)",
        "CREATE INDEX idx_items_unpinned_updated
            ON clip_items(lifecycle_state, updated_at DESC)
            WHERE lifecycle_state = 'active' AND pin_order IS NULL",
    )?;
    Ok(())
}

/// Ensures a named SQLite index exists with an up-to-date covering definition,
/// rebuilding it only when missing or upgraded from an older partial-index layout.
fn ensure_index_definition(
    conn: &Connection,
    index_name: &str,
    required_fragment: &str,
    create_sql: &str,
) -> Result<(), StorageError> {
    let existing_sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?1",
            params![index_name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| StorageError::database(format!("inspect index {index_name}: {err}")))?;

    if existing_sql
        .as_deref()
        .is_some_and(|sql| sql.contains(required_fragment))
    {
        return Ok(());
    }

    conn.execute_batch(&format!("DROP INDEX IF EXISTS {index_name}; {create_sql};"))
        .map_err(|err| StorageError::database(format!("upgrade index {index_name}: {err}")))?;
    Ok(())
}

/// Applies idempotent schema migrations for `vault.db` (v1 -> v2).
pub fn migrate_vault_db(conn: &Connection) -> Result<(), StorageError> {
    reject_future_meta_version(conn, "vault_meta", 2, "vault")?;
    conn.execute_batch(VAULT_SCHEMA_V1)
        .map_err(|err| StorageError::database(format!("vault migration v1 failed: {err}")))?;
    migrate_vault_v2(conn)
}

fn migrate_vault_v2(conn: &Connection) -> Result<(), StorageError> {
    let mut existing_cols = BTreeSet::new();
    let mut stmt = conn
        .prepare("PRAGMA table_info(vault_entries)")
        .map_err(|err| StorageError::database(format!("inspect vault_entries schema: {err}")))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|err| StorageError::database(format!("read vault_entries columns: {err}")))?;
    for col in rows {
        existing_cols.insert(col.map_err(|err| StorageError::database(err.to_string()))?);
    }

    let additions = [
        (
            "login_url",
            "ALTER TABLE vault_entries ADD COLUMN login_url TEXT NOT NULL DEFAULT ''",
        ),
        (
            "category",
            "ALTER TABLE vault_entries ADD COLUMN category TEXT NOT NULL DEFAULT 'common'",
        ),
        (
            "totp_secret",
            "ALTER TABLE vault_entries ADD COLUMN totp_secret TEXT NOT NULL DEFAULT ''",
        ),
    ];

    for (col_name, ddl) in additions {
        if !existing_cols.contains(col_name) {
            conn.execute_batch(ddl).map_err(|err| {
                StorageError::database(format!("vault migration v2 add {col_name} failed: {err}"))
            })?;
        }
    }

    conn.execute_batch(
        r#"
        CREATE INDEX IF NOT EXISTS idx_vault_category_updated
            ON vault_entries(category, updated_at DESC);
        INSERT OR REPLACE INTO vault_meta(key, value) VALUES ('version', '2');
        "#,
    )
    .map_err(|err| StorageError::database(format!("vault migration v2 finalize failed: {err}")))?;

    Ok(())
}
