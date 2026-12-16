//! Platform-neutral synchronization envelope types, metadata sanitization, stable node identity,
//! and monotonic watermark persistence for [`HistoryStore`].

use std::collections::BTreeSet;

use cbx_model::{ClipKind, SmartSubtype, StorageError, SyncOpKind, UuidV7};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::crypto::sha256_hex;
use crate::history_formats::append_sync_oplog_tx;
use crate::history_repo::{HistoryStore, current_unix_ms};

/// Maximum inline byte budget (`64 KiB`) for canonical text/rich-text representations inside a
/// [`SyncFormatPayload`]; larger payloads and all `image/png` representations reference CAS blobs.
pub const SYNC_INLINE_FORMAT_MAX_BYTES: usize = 64 * 1024;

/// Reserved `sync_oplog.sync_uuid` prefix for causal custom-group lifecycle operations.
pub const GROUP_SYNC_OP_UUID_PREFIX: &str = "group-op:";

const SYNC_NODE_ID_META_KEY: &str = "sync_node_id";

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
        .map_err(|err| StorageError::Database(format!("serialize SyncGroupOp: {err}")))?;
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
    pub is_pinned: bool,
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
        cbx_model::META_KEY_SOURCE_WINDOW_TITLE,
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

impl HistoryStore {
    /// Reads the stable 16-character lowercase hex synchronization node ID from `schema_meta`,
    /// generating and persisting one via [`UuidV7`] if not yet initialized.
    pub fn local_sync_node_id(&self) -> Result<String, StorageError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| StorageError::Database(format!("local_sync_node_id tx: {err}")))?;

        let existing: Option<String> = tx
            .query_row(
                "SELECT value FROM schema_meta WHERE key = ?1",
                params![SYNC_NODE_ID_META_KEY],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| StorageError::Database(format!("read sync_node_id: {err}")))?;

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
        .map_err(|err| StorageError::Database(format!("persist sync_node_id: {err}")))?;
        tx.commit()
            .map_err(|err| StorageError::Database(format!("commit sync_node_id: {err}")))?;
        Ok(node_id)
    }

    /// Reads a monotonic synchronization sequence watermark from `schema_meta`, defaulting to `0`
    /// when `key` has not been recorded yet.
    pub fn get_sync_watermark(&self, key: &str) -> Result<i64, StorageError> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return Err(StorageError::Database(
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
                StorageError::Database(format!("read sync watermark {trimmed}: {err}"))
            })?;

        match raw {
            None => Ok(0),
            Some(val) => val.trim().parse::<i64>().map_err(|err| {
                StorageError::Database(format!("invalid sync watermark {trimmed}={val:?}: {err}"))
            }),
        }
    }

    /// Persists a synchronization sequence watermark into `schema_meta`.
    pub fn set_sync_watermark(&self, key: &str, seq: i64) -> Result<(), StorageError> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return Err(StorageError::Database(
                "sync watermark key cannot be empty".to_owned(),
            ));
        }
        let conn = self.lock_conn()?;
        conn.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
            params![trimmed, seq.to_string()],
        )
        .map_err(|err| StorageError::Database(format!("write sync watermark {trimmed}: {err}")))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use cbx_model::{
        BlobStorePort, CANONICAL_MIME_TEXT_HTML, CANONICAL_MIME_TEXT_PLAIN, FilterTab, OsKind,
        RetentionPolicy,
    };
    use serde_json::json;

    use super::*;
    use crate::crypto::BlobStore;
    use crate::history_formats::NewFormatRecord;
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

        let node_a1 = store_a.local_sync_node_id()?;
        let node_a2 = store_a.local_sync_node_id()?;
        assert_eq!(node_a1.len(), 16);
        assert_eq!(node_a1, node_a2);
        assert_ne!(node_a1, store_b.local_sync_node_id()?);

        assert_eq!(store_a.get_sync_watermark("sync_local_pushed_seq")?, 0);
        store_a.set_sync_watermark("sync_local_pushed_seq", 42)?;
        assert_eq!(store_a.get_sync_watermark("sync_local_pushed_seq")?, 42);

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
            payload_inline: Some(rich_json),
            blob_ref: None,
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
        let id_a = store_a.upsert_item(&rec)?;
        let grp_a = store_a.create_group("Architecture", 1_010)?;
        store_a.assign_group(id_a, Some(grp_a))?;
        store_a.set_item_tags(id_a, &["#sync".to_owned(), "#rust".to_owned()], 1_020)?;
        store_a.update_alias(id_a, "important note")?;

        let (exported, max_seq) = store_a.export_sync_events_since(0, 100)?;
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

        assert!(store_b.apply_remote_sync_event(ev, 2_000)?);
        assert!(!store_b.apply_remote_sync_event(ev, 2_001)?);
        assert!(store_b.list_sync_oplog_since(0, 10)?.is_empty());

        let rows_b = store_b.query_summary_rows_only(FilterTab::All, None, false, 10)?;
        assert_eq!(rows_b.len(), 1);
        assert_eq!(rows_b[0].alias, "important note");
        assert_eq!(rows_b[0].tags, vec!["rust".to_owned(), "sync".to_owned()]);
        assert!(!rows_b[0].has_native_formats);
        assert_eq!(store_b.list_groups()?[0].name, "Architecture");

        store_b.delete_item(rows_b[0].id)?;
        assert!(!store_b.apply_remote_sync_event(ev, 3_000)?);
        assert_eq!(store_b.total_count()?, 0);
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
            payload_inline: Some("482910".to_owned()),
            blob_ref: None,
            thumb_ref: None,
            meta_json: json!({ "is_otp": true, "otp_code": "482910" }).to_string(),
            source_app_name: None,
            source_app_id: None,
            byte_size: 6,
            timestamp_ms: 1_000,
            formats: Vec::new(),
        };
        store.upsert_item(&otp_rec)?;

        // 2. Machine-local file paths: must never leak to remote WebDAV.
        let files_rec = NewClipRecord {
            content_hash: sha256_hex(b"C:\\Users\\Alice\\secret.docx"),
            kind: ClipKind::Files,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: "secret.docx".to_owned(),
            search_text: "C:\\Users\\Alice\\secret.docx".to_owned(),
            pinyin_index: String::new(),
            payload_inline: Some("[\"C:\\\\Users\\\\Alice\\\\secret.docx\"]".to_owned()),
            blob_ref: None,
            thumb_ref: None,
            meta_json: "{}".to_owned(),
            source_app_name: None,
            source_app_id: None,
            byte_size: 30,
            timestamp_ms: 2_000,
            formats: Vec::new(),
        };
        store.upsert_item(&files_rec)?;

        // 3. Regular text item moved to PendingEviction by retention pruning: must not export.
        let pruned_rec = NewClipRecord {
            content_hash: sha256_hex(b"old-pruned-item"),
            kind: ClipKind::Text,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: "old-pruned-item".to_owned(),
            search_text: "old-pruned-item".to_owned(),
            pinyin_index: String::new(),
            payload_inline: Some("old-pruned-item".to_owned()),
            blob_ref: None,
            thumb_ref: None,
            meta_json: "{}".to_owned(),
            source_app_name: None,
            source_app_id: None,
            byte_size: 15,
            timestamp_ms: 3_000,
            formats: Vec::new(),
        };
        store.upsert_item(&pruned_rec)?;

        // 4. Eligible normal text item: MUST export.
        let ok_rec = NewClipRecord {
            content_hash: sha256_hex(b"sync-eligible-note"),
            kind: ClipKind::Text,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: "sync-eligible-note".to_owned(),
            search_text: "sync-eligible-note".to_owned(),
            pinyin_index: String::new(),
            payload_inline: Some("sync-eligible-note".to_owned()),
            blob_ref: None,
            thumb_ref: None,
            meta_json: "{}".to_owned(),
            source_app_name: None,
            source_app_id: None,
            byte_size: 18,
            timestamp_ms: 199_000_000,
            formats: Vec::new(),
        };
        store.upsert_item(&ok_rec)?;

        // Prune items older than 1 day relative to `now_ms = 200_000_000`, pushing `old-pruned-item`
        // into `pending_eviction`.
        let policy = RetentionPolicy {
            max_items: 0,
            max_days: 1,
            ..RetentionPolicy::default()
        };
        let _ = store.prune_retention(&policy, 200_000_000)?;

        let (exported, _) = store.export_sync_events_since(0, 100)?;
        assert_eq!(
            exported.len(),
            1,
            "only the eligible active text clip may export"
        );
        let clip = exported[0].clip.as_ref().ok_or("expected clip")?;
        assert_eq!(clip.preview_text, "sync-eligible-note");
        Ok(())
    }
}
