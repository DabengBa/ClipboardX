//! Platform-neutral synchronization envelope types, metadata sanitization, stable node identity,
//! and monotonic watermark persistence for [`HistoryStore`].

use std::collections::{BTreeMap, BTreeSet};

use cbx_domain::{ClipKind, SmartSubtype, StorageError, SyncOpKind, UuidV7};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::crypto::sha256_hex;
use crate::history_formats::append_sync_oplog_tx;
use crate::history_repo::{SyncOplogRepo, current_unix_ms};

/// Maximum inline byte budget (`64 KiB`) for canonical text/rich-text representations inside a
/// [`SyncFormatPayload`]; larger payloads and all `image/png` representations reference CAS blobs.
pub const SYNC_INLINE_FORMAT_MAX_BYTES: usize = 64 * 1024;

/// Reserved `sync_oplog.sync_uuid` prefix for causal custom-group lifecycle operations.
pub const GROUP_SYNC_OP_UUID_PREFIX: &str = "group-op:";

const SYNC_NODE_ID_META_KEY: &str = "sync_node_id";

/// Specification for atomically transitioning the repository epoch and synchronization
/// watermarks inside a single SQLite `IMMEDIATE` transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncEpochTransition {
    pub repo_epoch_key: String,
    pub repo_epoch: i64,
    pub reset_remote_prefix: Option<String>,
    pub reset_replay_prefix: Option<String>,
    pub clear_replay_pending_key: Option<String>,
    pub local_pushed_key: String,
    pub local_pushed_seq: Option<i64>,
    pub force_local_pushed_reset: bool,
    pub manifest_watermark: Option<(String, i64)>,
}

fn clear_sync_replay(
    tx: &rusqlite::Transaction<'_>,
    pending_key: &str,
    cursor_prefix: &str,
) -> Result<(), StorageError> {
    tx.execute(
        "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, '0')",
        params![pending_key],
    )
    .map_err(|err| StorageError::database(format!("clear sync replay pending: {err}")))?;
    tx.execute(
        "DELETE FROM schema_meta WHERE substr(key, 1, length(?1)) = ?1",
        params![cursor_prefix],
    )
    .map_err(|err| StorageError::database(format!("clear sync replay cursors: {err}")))?;
    Ok(())
}

/// Cross-device custom group lifecycle operation carried inside [`SyncBatchEvent::group_op`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SyncGroupOp {
    Create { name: String },
    Rename { from_name: String, to_name: String },
    Delete { name: String },
}

/// Records a causal custom-group lifecycle operation in `sync_oplog` inside an active transaction.
pub(crate) fn append_group_sync_op_tx(
    tx: &rusqlite::Transaction<'_>,
    hlc_clock: &str,
    op: &SyncGroupOp,
    now_ms: i64,
) -> Result<(), StorageError> {
    let sync_uuid = format!("{GROUP_SYNC_OP_UUID_PREFIX}{hlc_clock}");
    let payload = serde_json::to_string(op)
        .map_err(|err| StorageError::database(format!("serialize SyncGroupOp: {err}")))?;
    append_sync_oplog_tx(
        tx,
        &sync_uuid,
        SyncOpKind::Metadata,
        hlc_clock,
        &payload,
        now_ms,
    )
}

/// Cross-platform canonical format representation carried inside a [`SyncClipEnvelope`].
///
/// Heterogeneous OS-private `FormatTier::NativeRaw` streams are never serialized into sync batches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncFormatPayload {
    pub format_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_data: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_hash: Option<String>,
    pub byte_size: u64,
}

/// Complete platform-neutral clipboard item snapshot carried by non-delete [`SyncBatchEvent`]s.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncClipEnvelope {
    pub kind: ClipKind,
    pub content_hash: String,
    pub subtype: SmartSubtype,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_lang: Option<String>,
    pub preview_text: String,
    pub search_text: String,
    pub pinyin_index: String,
    pub ocr_text: String,
    pub alias: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derived_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(rename = "is_pinned", alias = "is_favorite")]
    pub is_favorite: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_order: Option<i64>,
    pub meta_json: String,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub formats: Vec<SyncFormatPayload>,
}

/// Coalesced incremental synchronization event exported from `sync_oplog`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncBatchEvent {
    pub sync_uuid: String,
    pub op_kind: SyncOpKind,
    pub hlc_clock: String,
    pub created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip: Option<SyncClipEnvelope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_op: Option<SyncGroupOp>,
}

impl SyncBatchEvent {
    /// Collects deduplicated CAS `blob_hash` digests referenced by this event's canonical formats.
    pub fn referenced_blob_hashes(&self) -> Vec<String> {
        let Some(ref clip) = self.clip else {
            return Vec::new();
        };
        let mut set = BTreeSet::new();
        for fmt in &clip.formats {
            if let Some(ref hash) = fmt.blob_hash
                && !hash.is_empty()
            {
                set.insert(hash.clone());
            }
        }
        set.into_iter().collect()
    }
}

/// Collects all unique CAS `blob_hash` digests referenced across a slice of [`SyncBatchEvent`]s.
pub fn collect_sync_batch_blob_hashes(events: &[SyncBatchEvent]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for ev in events {
        if let Some(ref clip) = ev.clip {
            for fmt in &clip.formats {
                if let Some(ref hash) = fmt.blob_hash
                    && !hash.is_empty()
                {
                    set.insert(hash.clone());
                }
            }
        }
    }
    set.into_iter().collect()
}

/// Strips any machine-local window geometry, OS handle, or global shortcut keys if ever present in
/// `meta_json` while preserving pure content descriptors (`width`, `height`, `chars`, `lines`, etc.).
pub fn sanitize_meta_json_for_sync(raw: &str) -> String {
    let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(raw) else {
        return "{}".to_owned();
    };
    const FORBIDDEN_MACHINE_KEYS: &[&str] = &[
        cbx_domain::META_KEY_SOURCE_WINDOW_TITLE,
        "window_origin",
        "remembered_window_origin",
        "window_bounds",
        "window_rect",
        "window_handle",
        "hwnd",
        "hotkey",
        "toggle_hotkey",
        "compact_hotkey",
        "pause_hotkey",
        "queue_paste_hotkey",
    ];
    for key in FORBIDDEN_MACHINE_KEYS {
        map.remove(*key);
    }
    Value::Object(map).to_string()
}

impl SyncOplogRepo<'_> {
    /// Reads the stable 16-character lowercase hex synchronization node ID from `schema_meta`,
    /// generating and persisting one via [`UuidV7`] if not yet initialized.
    pub fn local_sync_node_id(&self) -> Result<String, StorageError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::database(format!("local_sync_node_id tx: {err}")))?;

        let existing: Option<String> = tx
            .query_row(
                "SELECT value FROM schema_meta WHERE key = ?1",
                params![SYNC_NODE_ID_META_KEY],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| StorageError::database(format!("read sync_node_id: {err}")))?;

        if let Some(id) =
            existing.filter(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Ok(id.to_ascii_lowercase());
        }

        let uuid = UuidV7::generate(current_unix_ms());
        let digest = sha256_hex(uuid.as_bytes());
        let node_id = digest[..16].to_owned();

        tx.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
            params![SYNC_NODE_ID_META_KEY, node_id],
        )
        .map_err(|err| StorageError::database(format!("persist sync_node_id: {err}")))?;
        tx.commit()
            .map_err(|err| StorageError::database(format!("commit sync_node_id: {err}")))?;
        Ok(node_id)
    }

    /// Reads a monotonic synchronization sequence watermark from `schema_meta`, defaulting to `0`
    /// when `key` has not been recorded yet.
    pub fn get_sync_watermark(&self, key: &str) -> Result<i64, StorageError> {
        Ok(self.find_sync_watermark(key)?.unwrap_or_default())
    }

    /// Reads a watermark while preserving the distinction between absent and confirmed zero.
    pub fn find_sync_watermark(&self, key: &str) -> Result<Option<i64>, StorageError> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return Err(StorageError::database(
                "sync watermark key cannot be empty".to_owned(),
            ));
        }
        let conn = self.lock_conn()?;
        let raw: Option<String> = conn
            .query_row(
                "SELECT value FROM schema_meta WHERE key = ?1",
                params![trimmed],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| {
                StorageError::database(format!("read sync watermark {trimmed}: {err}"))
            })?;

        raw.map(|value| {
            value.trim().parse::<i64>().map_err(|error| {
                StorageError::database(format!(
                    "invalid sync watermark {trimmed}={value:?}: {error}"
                ))
            })
        })
        .transpose()
    }

    /// Lists all integer synchronization watermarks in `schema_meta` whose keys start with
    /// `prefix`, returning a deterministic map of `(suffix_after_prefix -> seq)`.
    pub fn list_sync_watermarks_with_prefix(
        &self,
        prefix: &str,
    ) -> Result<BTreeMap<String, i64>, StorageError> {
        let conn = self.lock_conn()?;
        let like_pattern = format!("{prefix}%");
        let mut stmt = conn
            .prepare("SELECT key, value FROM schema_meta WHERE key LIKE ?1")
            .map_err(|err| {
                StorageError::database(format!("prepare list sync watermarks: {err}"))
            })?;
        let rows = stmt
            .query_map(params![like_pattern], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|err| StorageError::database(format!("query list sync watermarks: {err}")))?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (key, val) = row.map_err(|err| StorageError::database(err.to_string()))?;
            if let Some(suffix) = key.strip_prefix(prefix)
                && let Ok(seq) = val.trim().parse::<i64>()
            {
                out.insert(suffix.to_owned(), seq);
            }
        }
        Ok(out)
    }

    /// Persists a synchronization sequence watermark into `schema_meta`.
    pub fn set_sync_watermark(&self, key: &str, seq: i64) -> Result<(), StorageError> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return Err(StorageError::database(
                "sync watermark key cannot be empty".to_owned(),
            ));
        }
        let conn = self.lock_conn()?;
        conn.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
            params![trimmed, seq.to_string()],
        )
        .map_err(|err| StorageError::database(format!("write sync watermark {trimmed}: {err}")))?;
        Ok(())
    }

    /// Clears the replay request and its per-peer cursors in one transaction.
    pub fn complete_sync_watermark_replay(
        &self,
        pending_key: &str,
        cursor_prefix: &str,
    ) -> Result<(), StorageError> {
        if pending_key.is_empty() || cursor_prefix.is_empty() {
            return Err(StorageError::database(
                "sync replay watermark key and prefix cannot be empty".to_owned(),
            ));
        }
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|err| StorageError::database(format!("begin sync replay cleanup: {err}")))?;
        clear_sync_replay(&tx, pending_key, cursor_prefix)?;
        tx.commit()
            .map_err(|err| StorageError::database(format!("commit sync replay cleanup: {err}")))
    }

    /// Atomically updates the repository epoch, optional remote peer watermark reset, optional
    /// group-clock replay cursor reset, and local pushed sequence watermark inside a single SQLite
    /// `IMMEDIATE` transaction on one connection.
    ///
    /// Either the entire group commits together or SQLite rolls back every key on error or crash.
    pub fn commit_repo_epoch_transition(
        &self,
        spec: &SyncEpochTransition,
    ) -> Result<(), StorageError> {
        let epoch_key = spec.repo_epoch_key.trim();
        let pushed_key = spec.local_pushed_key.trim();
        if epoch_key.is_empty() || pushed_key.is_empty() {
            return Err(StorageError::database(
                "sync epoch transition keys cannot be empty".to_owned(),
            ));
        }

        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::database(format!("sync epoch transition tx: {err}")))?;

        tx.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
            params![epoch_key, spec.repo_epoch.to_string()],
        )
        .map_err(|err| {
            StorageError::database(format!("write sync repo epoch {epoch_key}: {err}"))
        })?;

        let is_reset = spec.reset_remote_prefix.is_some();
        if is_reset {
            cbx_config::fault_point::notify_and_park_if_armed(
                "sync_reset_after_epoch_write",
                &format!("epoch={}", spec.repo_epoch),
            );
        }

        if let Some(prefix) = spec.reset_remote_prefix.as_deref() {
            let like_pattern = format!("{prefix}%");
            let peer_keys: Vec<String> = {
                let mut stmt = tx
                    .prepare("SELECT key FROM schema_meta WHERE key LIKE ?1 ORDER BY key ASC")
                    .map_err(|err| {
                        StorageError::database(format!("prepare list peer watermarks: {err}"))
                    })?;
                let rows = stmt
                    .query_map(params![like_pattern], |r| r.get::<_, String>(0))
                    .map_err(|err| {
                        StorageError::database(format!("query list peer watermarks: {err}"))
                    })?;
                let mut keys = Vec::new();
                for row in rows {
                    let key = row.map_err(|err| StorageError::database(err.to_string()))?;
                    if key.starts_with(prefix) {
                        keys.push(key);
                    }
                }
                keys
            };

            for (idx, peer_key) in peer_keys.iter().enumerate() {
                tx.execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
                    params![peer_key, "0"],
                )
                .map_err(|err| {
                    StorageError::database(format!("reset peer watermark {peer_key}: {err}"))
                })?;
                if idx == 0 {
                    cbx_config::fault_point::notify_and_park_if_armed(
                        "sync_reset_after_first_peer_zero",
                        &format!("peer_key={peer_key}"),
                    );
                }
            }
        }

        if let Some(replay_prefix) = spec.reset_replay_prefix.as_deref()
            && let Some(pending_key) = spec.clear_replay_pending_key.as_deref()
        {
            clear_sync_replay(&tx, pending_key, replay_prefix)?;
        }

        if spec.force_local_pushed_reset {
            let target_seq = spec.local_pushed_seq.unwrap_or(0);
            tx.execute(
                "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
                params![pushed_key, target_seq.to_string()],
            )
            .map_err(|err| {
                StorageError::database(format!("reset local pushed watermark {pushed_key}: {err}"))
            })?;
            cbx_config::fault_point::notify_and_park_if_armed(
                "sync_reset_after_local_pushed_write",
                &format!("seq={target_seq}"),
            );
        } else if let Some(pushed_seq) = spec.local_pushed_seq {
            let raw_current: Option<String> = tx
                .query_row(
                    "SELECT value FROM schema_meta WHERE key = ?1",
                    params![pushed_key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|err| {
                    StorageError::database(format!(
                        "read local pushed watermark {pushed_key}: {err}"
                    ))
                })?;
            let current_pushed = match raw_current {
                None => 0,
                Some(val) => val.trim().parse::<i64>().map_err(|err| {
                    StorageError::database(format!(
                        "invalid sync watermark {pushed_key}={val:?}: {err}"
                    ))
                })?,
            };
            if pushed_seq > current_pushed {
                tx.execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
                    params![pushed_key, pushed_seq.to_string()],
                )
                .map_err(|err| {
                    StorageError::database(format!(
                        "advance local pushed watermark {pushed_key}: {err}"
                    ))
                })?;
            }
        }

        if let Some((manifest_key, seq)) = &spec.manifest_watermark {
            tx.execute(
                "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
                params![manifest_key, seq.to_string()],
            )
            .map_err(|error| {
                StorageError::database(format!("write sync manifest watermark: {error}"))
            })?;
        }

        if is_reset {
            cbx_config::fault_point::notify_and_park_if_armed(
                "sync_reset_before_tx_commit",
                &format!("epoch={}", spec.repo_epoch),
            );
        }

        tx.commit().map_err(|err| {
            StorageError::database(format!("commit sync epoch transition: {err}"))
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::history_repo::HistoryStore;
    use cbx_domain::NewFormatRecord;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use cbx_domain::{
        BlobStorePort, CANONICAL_MIME_TEXT_HTML, CANONICAL_MIME_TEXT_PLAIN, FilterTab, OsKind,
        RetentionPolicy,
    };
    use serde_json::json;

    use super::*;
    use crate::crypto::BlobStore;
    use crate::history_repo::NewClipRecord;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> std::io::Result<Self> {
            let path = std::env::temp_dir().join(format!(
                "cbx_hist_sync_{label}_{}_{}",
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

    #[test]
    fn node_id_watermarks_native_stripping_lww_and_tombstone_anti_resurrection() -> TestResult {
        let dir_a = TempDirGuard::new("node_a")?;
        let dir_b = TempDirGuard::new("node_b")?;
        let blobs_a: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir_a.path().join("blobs"))?);
        let blobs_b: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir_b.path().join("blobs"))?);
        let store_a = HistoryStore::open(&dir_a.path().join("history.db"), blobs_a)?;
        let store_b = HistoryStore::open(&dir_b.path().join("history.db"), blobs_b)?;

        let node_a1 = store_a.sync_oplog().local_sync_node_id()?;
        let node_a2 = store_a.sync_oplog().local_sync_node_id()?;
        assert_eq!(node_a1.len(), 16);
        assert_eq!(node_a1, node_a2);
        assert_ne!(node_a1, store_b.sync_oplog().local_sync_node_id()?);

        assert_eq!(
            store_a
                .sync_oplog()
                .get_sync_watermark("sync_local_pushed_seq")?,
            0
        );
        store_a
            .sync_oplog()
            .set_sync_watermark("sync_local_pushed_seq", 42)?;
        assert_eq!(
            store_a
                .sync_oplog()
                .get_sync_watermark("sync_local_pushed_seq")?,
            42
        );

        let plain = "cross-device synced rich snippet";
        let html = "<b>cross-device synced rich snippet</b>";
        let rich_json = json!({ "plain": plain, "html": html, "rtf": null }).to_string();
        let rec = NewClipRecord {
            content_hash: sha256_hex(rich_json.as_bytes()),
            kind: ClipKind::RichText,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: plain.to_owned(),
            search_text: plain.to_owned(),
            pinyin_index: String::new(),
            thumb_ref: None,
            meta_json: json!({
                "chars": plain.len(),
                "source_window_title": "Confidential Spec - Google Chrome",
                "window_origin": [120, 340],
                "toggle_hotkey": "Alt+V"
            })
            .to_string(),
            source_app_name: Some("Editor".to_owned()),
            source_app_id: None,
            byte_size: plain.len() as u64,
            timestamp_ms: 1_000,
            formats: vec![
                NewFormatRecord::canonical_inline(
                    CANONICAL_MIME_TEXT_PLAIN,
                    plain.as_bytes().to_vec(),
                ),
                NewFormatRecord::canonical_inline(
                    CANONICAL_MIME_TEXT_HTML,
                    html.as_bytes().to_vec(),
                ),
                NewFormatRecord::native_inline(
                    OsKind::Windows,
                    "Biff12",
                    vec![0xDE, 0xAD, 0xBE, 0xEF],
                ),
            ],
        };
        let id_a = store_a.clips().upsert_item(&rec)?;
        let grp_a = store_a.taxonomy().create_group("Architecture", 1_010)?;
        store_a.taxonomy().assign_group(id_a, Some(grp_a))?;
        store_a
            .taxonomy()
            .set_item_tags(id_a, &["#sync".to_owned(), "#rust".to_owned()], 1_020)?;
        store_a.clips().update_alias(id_a, "important note")?;

        let (exported, max_seq) =
            store_a
                .sync_oplog()
                .export_sync_events_since(0, i64::MAX, 0, 100)?;
        assert!(max_seq >= 4);
        assert_eq!(exported.len(), 2);
        assert!(exported.iter().any(|e| {
            e.group_op
                == Some(SyncGroupOp::Create {
                    name: "Architecture".to_owned(),
                })
        }));

        let ev = exported
            .iter()
            .find(|e| e.clip.is_some())
            .ok_or("expected clip sync event")?;
        let clip = ev.clip.as_ref().ok_or("expected clip envelope")?;
        assert_eq!(clip.formats.len(), 2, "NativeRaw stream must be stripped");
        assert!(clip.formats.iter().all(|f| f.format_name != "Biff12"));
        assert!(!clip.meta_json.contains("source_window_title"));
        assert!(!clip.meta_json.contains("window_origin"));
        assert!(!clip.meta_json.contains("toggle_hotkey"));
        assert_eq!(clip.group_name.as_deref(), Some("Architecture"));
        assert_eq!(clip.tags, vec!["rust".to_owned(), "sync".to_owned()]);

        assert!(store_b.sync_oplog().apply_remote_sync_event(ev, 2_000)?);
        assert!(!store_b.sync_oplog().apply_remote_sync_event(ev, 2_001)?);
        assert!(
            store_b
                .sync_oplog()
                .list_sync_oplog_since(0, 10)?
                .is_empty()
        );

        let rows_b = store_b
            .clips()
            .query_summary_rows_only(FilterTab::All, None, false, 10)?;
        assert_eq!(rows_b.len(), 1);
        assert_eq!(rows_b[0].alias, "important note");
        assert_eq!(rows_b[0].tags, vec!["rust".to_owned(), "sync".to_owned()]);
        assert!(!rows_b[0].has_native_formats);
        assert_eq!(store_b.taxonomy().list_groups()?[0].name, "Architecture");

        store_b.clips().delete_item(rows_b[0].id)?;
        assert!(!store_b.sync_oplog().apply_remote_sync_event(ev, 3_000)?);
        assert_eq!(store_b.clips().total_count()?, 0);
        Ok(())
    }

    #[test]
    fn counterexample_sync_export_excludes_pending_eviction_otp_and_local_files() -> TestResult {
        let dir = TempDirGuard::new("export_filter")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

        // 1. Ephemeral OTP code: must never be exported.
        let otp_rec = NewClipRecord {
            content_hash: sha256_hex(b"482910"),
            kind: ClipKind::Text,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: "482910".to_owned(),
            search_text: "482910".to_owned(),
            pinyin_index: String::new(),
            thumb_ref: None,
            meta_json: json!({ "is_otp": true, "otp_code": "482910" }).to_string(),
            source_app_name: None,
            source_app_id: None,
            byte_size: 6,
            timestamp_ms: 1_000,
            formats: vec![NewFormatRecord::canonical_inline(
                CANONICAL_MIME_TEXT_PLAIN,
                b"482910".to_vec(),
            )],
        };
        store.clips().upsert_item(&otp_rec)?;

        // 2. Machine-local file paths: must never leak to remote WebDAV.
        let files_rec = NewClipRecord {
            content_hash: sha256_hex(b"C:\\Users\\Alice\\secret.docx"),
            kind: ClipKind::Files,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: "secret.docx".to_owned(),
            search_text: "C:\\Users\\Alice\\secret.docx".to_owned(),
            pinyin_index: String::new(),
            thumb_ref: None,
            meta_json: "{}".to_owned(),
            source_app_name: None,
            source_app_id: None,
            byte_size: 30,
            timestamp_ms: 2_000,
            formats: vec![NewFormatRecord::canonical_inline(
                cbx_domain::CANONICAL_MIME_URI_LIST,
                b"C:\\Users\\Alice\\secret.docx".to_vec(),
            )],
        };
        store.clips().upsert_item(&files_rec)?;

        // 3. Regular text item moved to PendingEviction by retention pruning: must not export.
        let pruned_rec = NewClipRecord {
            content_hash: sha256_hex(b"old-pruned-item"),
            kind: ClipKind::Text,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: "old-pruned-item".to_owned(),
            search_text: "old-pruned-item".to_owned(),
            pinyin_index: String::new(),
            thumb_ref: None,
            meta_json: "{}".to_owned(),
            source_app_name: None,
            source_app_id: None,
            byte_size: 15,
            timestamp_ms: 3_000,
            formats: vec![NewFormatRecord::canonical_inline(
                CANONICAL_MIME_TEXT_PLAIN,
                b"old-pruned-item".to_vec(),
            )],
        };
        store.clips().upsert_item(&pruned_rec)?;

        // 4. Eligible normal text item: MUST export.
        let ok_rec = NewClipRecord {
            content_hash: sha256_hex(b"sync-eligible-note"),
            kind: ClipKind::Text,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: "sync-eligible-note".to_owned(),
            search_text: "sync-eligible-note".to_owned(),
            pinyin_index: String::new(),
            thumb_ref: None,
            meta_json: "{}".to_owned(),
            source_app_name: None,
            source_app_id: None,
            byte_size: 18,
            timestamp_ms: 199_000_000,
            formats: vec![NewFormatRecord::canonical_inline(
                CANONICAL_MIME_TEXT_PLAIN,
                b"sync-eligible-note".to_vec(),
            )],
        };
        store.clips().upsert_item(&ok_rec)?;

        // Prune items older than 1 day relative to `now_ms = 200_000_000`, pushing `old-pruned-item`
        // into `pending_eviction`.
        let policy = RetentionPolicy {
            max_items: 0,
            max_days: 1,
            ..RetentionPolicy::default()
        };
        let _ = store.retention().prune_retention(&policy, 200_000_000)?;

        let (exported, _) = store
            .sync_oplog()
            .export_sync_events_since(0, i64::MAX, 0, 100)?;
        assert_eq!(
            exported.len(),
            1,
            "only the eligible active text clip may export"
        );
        let clip = exported[0].clip.as_ref().ok_or("expected clip")?;
        assert_eq!(clip.preview_text, "sync-eligible-note");
        Ok(())
    }

    #[test]
    fn counterexample_corrupt_outbound_group_oplog_fails_closed_until_repaired() -> TestResult {
        let dir = TempDirGuard::new("corrupt_group_oplog")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let db_path = dir.path().join("history.db");
        let store = HistoryStore::open(&db_path, blobs)?;

        let _gid = store
            .taxonomy()
            .create_group("OpsGroup", 1_760_000_000_000)?;
        let like_pattern = format!("{GROUP_SYNC_OP_UUID_PREFIX}%");
        let orig_payload: String = {
            let conn = rusqlite::Connection::open(&db_path)?;
            let raw: String = conn.query_row(
                "SELECT payload_json FROM sync_oplog WHERE sync_uuid LIKE ?1 LIMIT 1",
                rusqlite::params![&like_pattern],
                |r| r.get(0),
            )?;
            conn.execute(
                "UPDATE sync_oplog SET payload_json = '{corrupt' WHERE sync_uuid LIKE ?1",
                rusqlite::params![&like_pattern],
            )?;
            raw
        };

        // Exporting a corrupt group op must return Err so callers never advance the pushed cursor.
        let bad = store
            .sync_oplog()
            .export_sync_events_since(0, i64::MAX, 0, 50);
        assert!(
            bad.is_err(),
            "corrupt outbound group op JSON must fail closed instead of skipping"
        );

        // Repairing the JSON in place allows the exact same row to export cleanly.
        {
            let conn = rusqlite::Connection::open(&db_path)?;
            conn.execute(
                "UPDATE sync_oplog SET payload_json = ?1 WHERE sync_uuid LIKE ?2",
                rusqlite::params![orig_payload, &like_pattern],
            )?;
        }
        let (events, max_seq) = store
            .sync_oplog()
            .export_sync_events_since(0, i64::MAX, 0, 50)?;
        assert_eq!(events.len(), 1);
        assert!(max_seq > 0);
        assert!(events[0].group_op.is_some());
        Ok(())
    }

    #[test]
    fn counterexample_legacy_db_upgrade_arms_group_clock_replay_when_cursors_exist() -> TestResult {
        let dir = TempDirGuard::new("legacy_group_replay_flag")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let db_path = dir.path().join("history.db");
        {
            let store = HistoryStore::open(&db_path, Arc::clone(&blobs))?;
            store
                .sync_oplog()
                .set_sync_watermark("sync_remote_seq:peer-a", 4)?;
        }
        // Simulate pre-upgrade DB: remove backfill marker and empty sync_group_clocks.
        {
            let conn = rusqlite::Connection::open(&db_path)?;
            conn.execute(
                "DELETE FROM schema_meta WHERE key IN ('group_hlc_backfill_checked', 'sync_group_clock_replay_pending')",
                [],
            )?;
            conn.execute("DELETE FROM sync_group_clocks", [])?;
        }
        let reopened = HistoryStore::open(&db_path, blobs)?;
        assert_eq!(
            reopened
                .sync_oplog()
                .get_sync_watermark("sync_group_clock_replay_pending")?,
            1,
            "upgrading a synced legacy DB with empty sync_group_clocks must arm one-shot replay"
        );
        Ok(())
    }
    #[test]
    fn counterexample_item_edited_into_otp_via_upsert_path_is_retracted_with_tombstone()
    -> TestResult {
        let dir = TempDirGuard::new("otp_upsert_retract")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

        let plain_rec = |text: &str, meta: &str, ts: i64| NewClipRecord {
            content_hash: sha256_hex(text.as_bytes()),
            kind: ClipKind::Text,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: text.to_owned(),
            search_text: text.to_owned(),
            pinyin_index: String::new(),
            thumb_ref: None,
            meta_json: meta.to_owned(),
            source_app_name: None,
            source_app_id: None,
            byte_size: text.len() as u64,
            timestamp_ms: ts,
            formats: vec![NewFormatRecord::canonical_inline(
                CANONICAL_MIME_TEXT_PLAIN,
                text.as_bytes().to_vec(),
            )],
        };

        // Path A: a previously synced item is edited in place into an OTP (update_text_record
        // emits Upsert), which must still retract the old remote copy.
        let id_a = store
            .clips()
            .upsert_item(&plain_rec("482910-secret-code", "{}", 1_000))?;
        let (events, wm1) = store
            .sync_oplog()
            .export_sync_events_since(0, i64::MAX, 0, 100)?;
        assert!(events.iter().any(|e| e.clip.is_some()));
        assert!(wm1 > 0);
        store
            .sync_oplog()
            .set_sync_watermark("sync_local_pushed_seq", wm1)?;

        let _ = store.clips().update_text_record(
            id_a,
            &plain_rec(
                "482910-secret-code",
                &json!({ "is_otp": true, "otp_code": "482910" }).to_string(),
                2_000,
            ),
        )?;
        let (events, _) = store
            .sync_oplog()
            .export_sync_events_since(wm1, i64::MAX, wm1, 100)?;
        assert!(
            events
                .iter()
                .any(|e| e.op_kind == SyncOpKind::Tombstone && e.clip.is_none()),
            "in-place edit into OTP must emit a retracting tombstone, got {events:?}"
        );

        // Path B: a synced item is re-copied (Upsert) and then only Metadata rows follow before
        // OTP derivation; retraction must not depend on latest_op/saw_upsert of the current window.
        let id_b = store
            .clips()
            .upsert_item(&plain_rec("111222-third-party-code", "{}", 3_000))?;
        let (_, wm2) = store
            .sync_oplog()
            .export_sync_events_since(wm1, i64::MAX, wm1, 100)?;
        assert!(wm2 > wm1);
        store
            .sync_oplog()
            .set_sync_watermark("sync_local_pushed_seq", wm2)?;
        store
            .clips()
            .set_derived_text(id_b, Some("111222"), 3_200)?;
        let _ = store.clips().update_text_record(
            id_b,
            &plain_rec(
                "111222-third-party-code",
                &json!({ "is_otp": true, "otp_code": "111222" }).to_string(),
                3_300,
            ),
        )?;
        let (events, wm3) = store
            .sync_oplog()
            .export_sync_events_since(wm2, i64::MAX, wm2, 100)?;
        assert!(
            events
                .iter()
                .any(|e| e.op_kind == SyncOpKind::Tombstone && e.clip.is_none()),
            "previously synced item later carrying Metadata/OTP must be retracted, got {events:?}"
        );

        // Newly captured OTP (never exported) must remain local-only with no tombstone.
        let _ = store.clips().upsert_item(&plain_rec(
            "999000-fresh-otp",
            &json!({ "is_otp": true, "otp_code": "999000" }).to_string(),
            4_000,
        ))?;
        let (events, _) = store
            .sync_oplog()
            .export_sync_events_since(wm3, i64::MAX, wm3, 100)?;
        assert!(
            events
                .iter()
                .all(|e| e.op_kind != SyncOpKind::Tombstone && e.clip.is_none()),
            "newly captured OTP must stay local without any event, got {events:?}"
        );
        Ok(())
    }
}
