//! Idempotent SQLite schema definitions and lossless migrations for `history.db` and `vault.db`.

use std::collections::BTreeSet;

use cbx_model::{ClipKind, HlcTimestamp, OsKind, StorageError, UuidV7};
use rusqlite::{Connection, OptionalExtension, params};

use crate::history_formats::derive_canonical_formats_from_columns;

const HISTORY_SCHEMA_V1: &str = r#"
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
    payload_inline   TEXT,
    blob_ref         TEXT,
    thumb_ref        TEXT,
    meta_json        TEXT NOT NULL DEFAULT '{}',
    source_app_name  TEXT,
    source_app_id    TEXT,
    is_pinned        INTEGER NOT NULL DEFAULT 0,
    group_id         INTEGER REFERENCES groups(id) ON DELETE SET NULL,
    use_count        INTEGER NOT NULL DEFAULT 1,
    byte_size        INTEGER NOT NULL DEFAULT 0,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_items_group_updated  ON clip_items(group_id, updated_at DESC) WHERE group_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_items_kind           ON clip_items(kind, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_items_source         ON clip_items(source_app_id) WHERE source_app_id IS NOT NULL;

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

CREATE TRIGGER IF NOT EXISTS clip_items_ai AFTER INSERT ON clip_items BEGIN
    INSERT INTO clip_items_fts(rowid, search_text, alias, pinyin_index, ocr_text, source_app_name)
    VALUES (new.id, new.search_text, new.alias, new.pinyin_index, new.ocr_text, COALESCE(new.source_app_name, ''));
END;

CREATE TRIGGER IF NOT EXISTS clip_items_ad AFTER DELETE ON clip_items BEGIN
    INSERT INTO clip_items_fts(clip_items_fts, rowid, search_text, alias, pinyin_index, ocr_text, source_app_name)
    VALUES ('delete', old.id, old.search_text, old.alias, old.pinyin_index, old.ocr_text, COALESCE(old.source_app_name, ''));
END;

CREATE TRIGGER IF NOT EXISTS clip_items_au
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

INSERT OR REPLACE INTO schema_meta(key, value) VALUES ('version', '1');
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

/// Applies idempotent schema migrations for `history.db` (v1 -> v2 -> v3).
pub fn migrate_history_db(conn: &Connection) -> Result<(), StorageError> {
    conn.execute_batch(HISTORY_SCHEMA_V1)
        .map_err(|err| StorageError::Database(format!("history migration v1 failed: {err}")))?;
    migrate_history_v2(conn)?;
    migrate_history_v3(conn)
}

fn read_clip_items_columns(conn: &Connection) -> Result<BTreeSet<String>, StorageError> {
    let mut existing_cols = BTreeSet::new();
    let mut stmt = conn
        .prepare("PRAGMA table_info(clip_items)")
        .map_err(|err| StorageError::Database(format!("inspect clip_items schema: {err}")))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|err| StorageError::Database(format!("read clip_items columns: {err}")))?;
    for col in rows {
        existing_cols.insert(col.map_err(|err| StorageError::Database(err.to_string()))?);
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
                StorageError::Database(format!("history migration v2 add {col_name} failed: {err}"))
            })?;
        }
    }

    conn.execute_batch(
        r#"
        CREATE INDEX IF NOT EXISTS idx_items_last_pasted
            ON clip_items(last_pasted_at DESC) WHERE last_pasted_at IS NOT NULL;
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
        INSERT OR REPLACE INTO schema_meta(key, value) VALUES ('version', '2');
        "#,
    )
    .map_err(|err| StorageError::Database(format!("history migration v2 indexes failed: {err}")))?;

    Ok(())
}

/// Lossless v3 migration adding `UUIDv7` sync identity, HLC causality timestamps, tombstone
/// lifecycle columns, `1:N` `item_formats` multi-format table, `ON DELETE RESTRICT` lock guards
/// (`tags`, `item_tags`, `favorite_locks`), and the `sync_oplog` table.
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
                StorageError::Database(format!("history migration v3 add {col_name} failed: {err}"))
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
    .map_err(|err| StorageError::Database(format!("history migration v3 tables failed: {err}")))?;

    conn.execute_batch("SAVEPOINT cbx_migrate_v3_backfill;")
        .map_err(|err| {
            StorageError::Database(format!("begin migrate_v3 backfill savepoint: {err}"))
        })?;

    let backfill_res = (|| -> Result<(), StorageError> {
        // 1. Idempotently backfill deterministic UUIDv7 and HLC timestamps for legacy rows.
        let legacy_rows: Vec<(i64, String, i64, i64, Option<String>, String)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT id, content_hash, created_at, updated_at, sync_uuid, hlc_clock
                     FROM clip_items
                     WHERE sync_uuid IS NULL OR sync_uuid = '' OR hlc_clock = ''",
                )
                .map_err(|err| {
                    StorageError::Database(format!("prepare legacy sync_uuid scan: {err}"))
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
                    StorageError::Database(format!("query legacy sync_uuid scan: {err}"))
                })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|err| StorageError::Database(err.to_string()))?);
            }
            out
        };

        if !legacy_rows.is_empty() {
            let mut upd = conn
                .prepare("UPDATE clip_items SET sync_uuid = ?1, hlc_clock = ?2 WHERE id = ?3")
                .map_err(|err| {
                    StorageError::Database(format!("prepare legacy sync_uuid backfill: {err}"))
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
                        StorageError::Database(format!("backfill sync_uuid for {id}: {err}"))
                    })?;
            }
        }

        // 2. Idempotently backfill canonical 1:N item_formats rows for existing active items.
        struct BackfillFormatItemRow {
            id: i64,
            kind_raw: String,
            payload_inline: Option<String>,
            blob_ref: Option<String>,
            byte_size: i64,
            search_text: String,
        }

        let missing_format_items: Vec<BackfillFormatItemRow> = {
            let mut stmt = conn
                .prepare(
                    "SELECT c.id, c.kind, c.payload_inline, c.blob_ref, c.byte_size, c.search_text
                     FROM clip_items c
                     WHERE c.lifecycle_state = 'active'
                       AND NOT EXISTS (SELECT 1 FROM item_formats f WHERE f.item_id = c.id)",
                )
                .map_err(|err| {
                    StorageError::Database(format!("prepare item_formats backfill scan: {err}"))
                })?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(BackfillFormatItemRow {
                        id: r.get(0)?,
                        kind_raw: r.get(1)?,
                        payload_inline: r.get(2)?,
                        blob_ref: r.get(3)?,
                        byte_size: r.get(4)?,
                        search_text: r.get(5)?,
                    })
                })
                .map_err(|err| {
                    StorageError::Database(format!("query item_formats backfill scan: {err}"))
                })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|err| StorageError::Database(err.to_string()))?);
            }
            out
        };

        if !missing_format_items.is_empty() {
            let mut ins_fmt = conn
                .prepare(
                    "INSERT OR IGNORE INTO item_formats (
                        item_id, tier, os_kind, format_name, inline_data, blob_hash, byte_size, sort_order
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )
                .map_err(|err| {
                    StorageError::Database(format!("prepare item_formats backfill insert: {err}"))
                })?;

            for BackfillFormatItemRow {
                id,
                kind_raw,
                payload_inline,
                blob_ref,
                byte_size,
                search_text,
            } in missing_format_items
            {
                let kind = ClipKind::parse(&kind_raw).unwrap_or(ClipKind::Text);
                let derived = derive_canonical_formats_from_columns(
                    kind,
                    payload_inline.as_deref(),
                    blob_ref.as_deref(),
                    byte_size.max(0) as u64,
                    &search_text,
                );
                for (order, fmt) in derived.into_iter().enumerate() {
                    ins_fmt
                        .execute(params![
                            id,
                            fmt.tier.as_str(),
                            fmt.os_kind.map(OsKind::as_code),
                            fmt.format_name,
                            fmt.inline_data,
                            fmt.blob_hash,
                            fmt.byte_size as i64,
                            order as i64,
                        ])
                        .map_err(|err| {
                            StorageError::Database(format!(
                                "backfill item_format for clip {id}: {err}"
                            ))
                        })?;
                }
            }
        }

        crate::history_maintenance::compact_pin_orders(conn)?;

        // 3. Backfill favorite_locks for all existing favorited or top-pinned items.
        conn.execute(
            "INSERT OR IGNORE INTO favorite_locks(item_id, locked_at)
             SELECT id, updated_at
             FROM clip_items
             WHERE is_pinned != 0 OR pin_order IS NOT NULL",
            [],
        )
        .map_err(|err| StorageError::Database(format!("backfill favorite_locks failed: {err}")))?;

        Ok(())
    })();

    if let Err(err) = backfill_res {
        let _ = conn.execute_batch(
            "ROLLBACK TO SAVEPOINT cbx_migrate_v3_backfill; RELEASE SAVEPOINT cbx_migrate_v3_backfill;",
        );
        return Err(err);
    }

    conn.execute_batch(
        r#"
        RELEASE SAVEPOINT cbx_migrate_v3_backfill;
        DROP INDEX IF EXISTS idx_items_pinned_updated;
        CREATE UNIQUE INDEX IF NOT EXISTS idx_items_sync_uuid ON clip_items(sync_uuid);
        CREATE INDEX IF NOT EXISTS idx_items_lifecycle_updated
            ON clip_items(lifecycle_state, is_pinned DESC, updated_at DESC);
        CREATE INDEX IF NOT EXISTS idx_items_blob_ref
            ON clip_items(blob_ref) WHERE blob_ref IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_items_thumb_ref
            ON clip_items(thumb_ref) WHERE thumb_ref IS NOT NULL;
        INSERT OR REPLACE INTO schema_meta(key, value) VALUES ('version', '3');
        "#,
    )
    .map_err(|err| {
        StorageError::Database(format!(
            "history migration v3 finalize indexes failed: {err}"
        ))
    })?;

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
        .map_err(|err| StorageError::Database(format!("inspect index {index_name}: {err}")))?;

    if existing_sql
        .as_deref()
        .is_some_and(|sql| sql.contains(required_fragment))
    {
        return Ok(());
    }

    conn.execute_batch(&format!("DROP INDEX IF EXISTS {index_name}; {create_sql};"))
        .map_err(|err| StorageError::Database(format!("upgrade index {index_name}: {err}")))?;
    Ok(())
}

/// Applies idempotent schema migrations for `vault.db` (v1 -> v2).
pub fn migrate_vault_db(conn: &Connection) -> Result<(), StorageError> {
    conn.execute_batch(VAULT_SCHEMA_V1)
        .map_err(|err| StorageError::Database(format!("vault migration v1 failed: {err}")))?;
    migrate_vault_v2(conn)
}

fn migrate_vault_v2(conn: &Connection) -> Result<(), StorageError> {
    let mut existing_cols = BTreeSet::new();
    let mut stmt = conn
        .prepare("PRAGMA table_info(vault_entries)")
        .map_err(|err| StorageError::Database(format!("inspect vault_entries schema: {err}")))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|err| StorageError::Database(format!("read vault_entries columns: {err}")))?;
    for col in rows {
        existing_cols.insert(col.map_err(|err| StorageError::Database(err.to_string()))?);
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
                StorageError::Database(format!("vault migration v2 add {col_name} failed: {err}"))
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
    .map_err(|err| StorageError::Database(format!("vault migration v2 finalize failed: {err}")))?;

    Ok(())
}
