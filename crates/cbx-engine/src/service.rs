//! Central clipboard history ingestion, multi-format `1:N` representation staging,
//! panic-isolated untrusted payload parsing, deduplication, query orchestration, undo snapshot
//! capture/restore, and `ClipboardWriteBatch` reconstruction for paste write-back.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use cbx_model::{
    AppConfig, CANONICAL_MIME_IMAGE_PNG, CANONICAL_MIME_TEXT_HTML, CANONICAL_MIME_TEXT_PLAIN,
    CANONICAL_MIME_TEXT_RTF, CANONICAL_MIME_URI_LIST, CapturedClipboardEvent, CapturedNativeFormat,
    ClipItem, ClipItemId, ClipKind, ClipSummary, ClipboardPayload, ClipboardWriteBatch,
    ClipboardXError, FilterTab, Group, GroupId, MAX_SINGLE_NATIVE_FORMAT_BYTES,
    MAX_TOTAL_NATIVE_BATCH_BYTES, OsKind, PinMoveDirection, RetentionPolicy, SemanticInsights,
    SmartSubtype, extract_visible_text_from_html,
};
use cbx_storage::{
    HistoryStore, ImportClipOptions, NewClipRecord, NewFormatRecord, SAME_PLAIN_MERGE_WINDOW_MS,
    SearchCandidate, sha256_hex,
};
use serde_json::{Map, Value, json};

use crate::ingest_coalesce::IngestEventOutcome;
use crate::inspector::inspect_text;
use crate::isolation_bulkhead::run_isolated_parser;
use crate::pinyin_index::build_pinyin_index;
use crate::search::SearchContext;
use crate::text_hygiene::{
    SEARCH_TEXT_INDEX_LIMIT_BYTES, attach_source_window_title_meta, truncate_preview,
    truncate_utf8_bytes,
};

pub use crate::text_hygiene::{
    format_bytes, is_high_confidence_secret_text, matches_any_ignore_regex,
    merge_plain_texts_in_order, sanitize_preview_text, validate_ignore_regex,
};

const INLINE_TEXT_LIMIT_BYTES: usize = 64 * 1024;

/// Lossless in-memory snapshot captured immediately before deleting a clip item so
/// short-lived undo can restore metadata, pin and group state, and small CAS payloads.
#[derive(Debug, Clone)]
pub struct DeletedClipSnapshot {
    pub item: ClipItem,
    pub blob_bytes: Option<Vec<u8>>,
    pub thumb_bytes: Option<Vec<u8>>,
}

/// Central application service orchestrating clipboard ingestion, deduplication,
/// query filtering, and multi-format payload reconstruction for paste write-back.
#[derive(Clone)]
pub struct ClipboardService {
    store: HistoryStore,
}

/// Memory and item-count budget bounding in-memory undo snapshot capture during bulk deletions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UndoCaptureBudget {
    pub max_items: usize,
    pub max_single_blob_bytes: usize,
    pub max_total_blob_bytes: usize,
}

impl ClipboardService {
    pub fn new(store: HistoryStore) -> Self {
        Self { store }
    }

    pub fn store(&self) -> &HistoryStore {
        &self.store
    }

    fn stage_canonical_bytes(
        &self,
        mime: &str,
        bytes: &[u8],
    ) -> Result<NewFormatRecord, ClipboardXError> {
        if bytes.len() <= INLINE_TEXT_LIMIT_BYTES {
            Ok(NewFormatRecord::canonical_inline(mime, bytes.to_vec()))
        } else {
            let hash = self.store.blobs().put_bytes(bytes)?;
            Ok(NewFormatRecord::canonical_blob(
                mime,
                hash,
                bytes.len() as u64,
            ))
        }
    }

    fn stage_native_formats(
        &self,
        native_formats: Vec<CapturedNativeFormat>,
    ) -> Result<Vec<NewFormatRecord>, ClipboardXError> {
        if native_formats.is_empty() {
            return Ok(Vec::new());
        }
        let mut staged = Vec::with_capacity(native_formats.len());
        let mut cumulative_bytes = 0usize;

        for nf in native_formats {
            let name = nf.format_name.trim();
            let len = nf.bytes.len();
            if name.is_empty() || len == 0 || len > MAX_SINGLE_NATIVE_FORMAT_BYTES {
                continue;
            }
            let Some(next_total) = cumulative_bytes.checked_add(len) else {
                break;
            };
            if next_total > MAX_TOTAL_NATIVE_BATCH_BYTES {
                break;
            }
            cumulative_bytes = next_total;

            if len <= INLINE_TEXT_LIMIT_BYTES {
                staged.push(NewFormatRecord::native_inline(
                    nf.os_kind,
                    name.to_owned(),
                    nf.bytes,
                ));
            } else {
                let hash = self.store.blobs().put_bytes(&nf.bytes)?;
                staged.push(NewFormatRecord::native_blob(
                    nf.os_kind,
                    name.to_owned(),
                    hash,
                    len as u64,
                ));
            }
        }
        Ok(staged)
    }

    /// Ingests a captured clipboard event, enforcing size guards, bulkhead-isolated smart
    /// inspection, pinyin indexing, CAS blob staging for large canonical/native formats,
    /// short-window progressive same-plain rich-format merging, and SHA-256 deduplication.
    pub fn ingest_event(
        &self,
        event: CapturedClipboardEvent,
        config: &AppConfig,
    ) -> Result<Option<ClipItemId>, ClipboardXError> {
        Ok(self
            .ingest_event_detailed(event, config, None)?
            .map(|out| out.id))
    }

    /// Detailed variant of [`Self::ingest_event`] returning whether the resulting item was newly
    /// created (`was_newly_created`) alongside its untrimmed plain-text SHA-256 digest so
    /// [`crate::CoreEngine`] can detect and retract `<= 300ms` transient clipboard borrows.
    pub fn ingest_event_detailed(
        &self,
        event: CapturedClipboardEvent,
        config: &AppConfig,
        revert_plain_target: Option<(ClipItemId, &str)>,
    ) -> Result<Option<IngestEventOutcome>, ClipboardXError> {
        let CapturedClipboardEvent {
            payload,
            native_formats,
            source_app_name,
            source_app_id,
            source_window_title,
            captured_at_ms,
        } = event;

        let raw_win_title = source_window_title.as_deref();
        let src_app = source_app_name.as_deref();
        let mut exact_plain_for_merge: Option<String> = None;
        let mut plain_sha256: Option<String> = None;

        let mut record = match payload {
            ClipboardPayload::Text { plain } => {
                if plain.trim().is_empty() {
                    return Ok(None);
                }
                let byte_size = plain.len() as u64;
                if byte_size > config.retention.max_item_bytes {
                    return Ok(None);
                }

                let hash = sha256_hex(plain.as_bytes());
                plain_sha256 = Some(hash.clone());
                let inspected =
                    run_isolated_parser("ingest_text_inspector", || inspect_text(&plain))?;
                let preview = if config.mask_sensitive_preview
                    && let Some(sensitive) = &inspected.insights.sensitive
                {
                    sanitize_preview_text(&sensitive.masked_preview)
                } else {
                    truncate_preview(&plain)
                };
                let indexed_text = truncate_utf8_bytes(&plain, SEARCH_TEXT_INDEX_LIMIT_BYTES);
                let pinyin_idx = build_pinyin_index(indexed_text);
                let (payload_inline, blob_ref, canonical_fmt) =
                    if plain.len() <= INLINE_TEXT_LIMIT_BYTES {
                        (
                            Some(plain.clone()),
                            None,
                            NewFormatRecord::canonical_inline(
                                CANONICAL_MIME_TEXT_PLAIN,
                                plain.as_bytes().to_vec(),
                            ),
                        )
                    } else {
                        let href = self.store.blobs().put_bytes(plain.as_bytes())?;
                        let fmt = NewFormatRecord::canonical_blob(
                            CANONICAL_MIME_TEXT_PLAIN,
                            href.clone(),
                            byte_size,
                        );
                        (None, Some(href), fmt)
                    };
                exact_plain_for_merge = Some(plain.clone());

                let mut formats = vec![canonical_fmt];
                formats.extend(self.stage_native_formats(native_formats)?);

                let mut meta = Map::new();
                meta.insert("chars".to_owned(), json!(plain.chars().count()));
                meta.insert("lines".to_owned(), json!(plain.lines().count().max(1)));
                meta.insert("color_hex".to_owned(), json!(inspected.color_hex));
                attach_semantic_meta(&mut meta, &inspected.insights);
                let mask_title =
                    config.mask_sensitive_preview && inspected.insights.sensitive.is_some();
                attach_source_window_title_meta(&mut meta, raw_win_title, src_app, mask_title);

                NewClipRecord {
                    content_hash: hash,
                    kind: ClipKind::Text,
                    subtype: inspected.subtype,
                    detected_lang: inspected.detected_lang,
                    preview_text: preview,
                    search_text: indexed_text.to_owned(),
                    pinyin_index: pinyin_idx,
                    payload_inline,
                    blob_ref,
                    thumb_ref: None,
                    meta_json: Value::Object(meta).to_string(),
                    source_app_name,
                    source_app_id,
                    byte_size,
                    timestamp_ms: captured_at_ms,
                    formats,
                }
            }
            ClipboardPayload::RichText { plain, html, rtf } => {
                let plain = if plain.trim().is_empty() {
                    if let Some(ref raw_html) = html {
                        run_isolated_parser("ingest_html_visible_text", || {
                            extract_visible_text_from_html(raw_html)
                        })?
                        .unwrap_or(plain)
                    } else {
                        plain
                    }
                } else {
                    plain
                };
                if plain.trim().is_empty() && html.is_none() && rtf.is_none() {
                    return Ok(None);
                }
                let serialized = json!({ "plain": plain, "html": html, "rtf": rtf }).to_string();
                let byte_size = serialized.len() as u64;
                if byte_size > config.retention.max_item_bytes {
                    return Ok(None);
                }

                if !plain.is_empty() {
                    plain_sha256 = Some(sha256_hex(plain.as_bytes()));
                    exact_plain_for_merge = Some(plain.clone());
                }

                let hash = sha256_hex(serialized.as_bytes());
                let inspected =
                    run_isolated_parser("ingest_richtext_inspector", || inspect_text(&plain))?;
                let preview = if config.mask_sensitive_preview
                    && let Some(sensitive) = &inspected.insights.sensitive
                {
                    sanitize_preview_text(&sensitive.masked_preview)
                } else {
                    truncate_preview(&plain)
                };
                let indexed_text = truncate_utf8_bytes(&plain, SEARCH_TEXT_INDEX_LIMIT_BYTES);
                let pinyin_idx = build_pinyin_index(indexed_text);

                let (payload_inline, blob_ref) = if serialized.len() <= INLINE_TEXT_LIMIT_BYTES {
                    (Some(serialized), None)
                } else {
                    let href = self.store.blobs().put_bytes(serialized.as_bytes())?;
                    (None, Some(href))
                };

                let mut formats = Vec::with_capacity(3 + native_formats.len());
                formats
                    .push(self.stage_canonical_bytes(CANONICAL_MIME_TEXT_PLAIN, plain.as_bytes())?);
                if let Some(ref h) = html
                    && !h.is_empty()
                {
                    formats
                        .push(self.stage_canonical_bytes(CANONICAL_MIME_TEXT_HTML, h.as_bytes())?);
                }
                if let Some(ref r) = rtf
                    && !r.is_empty()
                {
                    formats
                        .push(self.stage_canonical_bytes(CANONICAL_MIME_TEXT_RTF, r.as_bytes())?);
                }
                formats.extend(self.stage_native_formats(native_formats)?);

                let mut meta = Map::new();
                meta.insert("chars".to_owned(), json!(plain.chars().count()));
                meta.insert("lines".to_owned(), json!(plain.lines().count().max(1)));
                meta.insert("has_html".to_owned(), json!(html.is_some()));
                meta.insert("has_rtf".to_owned(), json!(rtf.is_some()));
                attach_semantic_meta(&mut meta, &inspected.insights);
                let mask_title =
                    config.mask_sensitive_preview && inspected.insights.sensitive.is_some();
                attach_source_window_title_meta(&mut meta, raw_win_title, src_app, mask_title);

                NewClipRecord {
                    content_hash: hash,
                    kind: ClipKind::RichText,
                    subtype: inspected.subtype,
                    detected_lang: inspected.detected_lang,
                    preview_text: preview,
                    search_text: indexed_text.to_owned(),
                    pinyin_index: pinyin_idx,
                    payload_inline,
                    blob_ref,
                    thumb_ref: None,
                    meta_json: Value::Object(meta).to_string(),
                    source_app_name,
                    source_app_id,
                    byte_size,
                    timestamp_ms: captured_at_ms,
                    formats,
                }
            }
            ClipboardPayload::Image {
                png_bytes,
                width,
                height,
            } => {
                let raw_size = png_bytes.len() as u64;
                if raw_size == 0 || raw_size > config.retention.max_item_bytes {
                    return Ok(None);
                }
                let hash = sha256_hex(&png_bytes);
                // Fast path: duplicate screenshot without extra native streams hits existing hash
                // directly, skipping PNG decoding, WebP/PNG transcoding, and thumbnail generation.
                if native_formats.is_empty()
                    && let Some(existing) =
                        self.store
                            .touch_if_content_hash_exists(&hash, captured_at_ms, true)?
                {
                    return Ok(Some(IngestEventOutcome {
                        id: existing.id,
                        was_newly_created: false,
                        plain_sha256: None,
                        captured_at_ms,
                    }));
                }
                let (blob_ref, stored_size, format_tag, thumb_ref) =
                    run_isolated_parser("ingest_image_optimize_and_thumb", || {
                        self.store
                            .blobs()
                            .put_optimized_image_with_thumbnail(&png_bytes)
                    })??;

                let mut formats = vec![NewFormatRecord::canonical_blob(
                    CANONICAL_MIME_IMAGE_PNG,
                    blob_ref.clone(),
                    stored_size,
                )];
                formats.extend(self.stage_native_formats(native_formats)?);

                let preview = format!("截图 {width}×{height} · {}", format_bytes(stored_size));
                let mut meta = Map::new();
                meta.insert("width".to_owned(), json!(width));
                meta.insert("height".to_owned(), json!(height));
                meta.insert("format".to_owned(), json!(format_tag));
                meta.insert("original_bytes".to_owned(), json!(raw_size));
                attach_source_window_title_meta(&mut meta, raw_win_title, src_app, false);

                NewClipRecord {
                    content_hash: hash,
                    kind: ClipKind::Image,
                    subtype: SmartSubtype::Plain,
                    detected_lang: None,
                    preview_text: preview,
                    search_text: format!("image {width}x{height}"),
                    pinyin_index: String::new(),
                    payload_inline: None,
                    blob_ref: Some(blob_ref),
                    thumb_ref,
                    meta_json: Value::Object(meta).to_string(),
                    source_app_name,
                    source_app_id,
                    byte_size: stored_size,
                    timestamp_ms: captured_at_ms,
                    formats,
                }
            }
            ClipboardPayload::Files { paths } => {
                if paths.is_empty() {
                    return Ok(None);
                }
                let joined = paths.join("\n");
                let serialized = serde_json::to_string(&paths)
                    .map_err(|err| ClipboardXError::Validation(err.to_string()))?;
                let hash = sha256_hex(serialized.as_bytes());
                let first_name = Path::new(&paths[0])
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&paths[0]);
                let preview = if paths.len() == 1 {
                    first_name.to_owned()
                } else {
                    format!("{} 个文件 · {first_name}", paths.len())
                };
                let indexed_text = truncate_utf8_bytes(&joined, SEARCH_TEXT_INDEX_LIMIT_BYTES);
                let pinyin_idx = build_pinyin_index(indexed_text);
                let mut meta = Map::new();
                meta.insert("file_count".to_owned(), json!(paths.len()));
                meta.insert("paths".to_owned(), json!(paths));
                attach_source_window_title_meta(&mut meta, raw_win_title, src_app, false);

                let mut formats =
                    vec![self.stage_canonical_bytes(CANONICAL_MIME_URI_LIST, joined.as_bytes())?];
                formats.extend(self.stage_native_formats(native_formats)?);

                NewClipRecord {
                    content_hash: hash,
                    kind: ClipKind::Files,
                    subtype: SmartSubtype::Plain,
                    detected_lang: None,
                    preview_text: preview,
                    search_text: indexed_text.to_owned(),
                    pinyin_index: pinyin_idx,
                    payload_inline: Some(serialized),
                    blob_ref: None,
                    thumb_ref: None,
                    meta_json: Value::Object(meta).to_string(),
                    source_app_name,
                    source_app_id,
                    byte_size: 0,
                    timestamp_ms: captured_at_ms,
                    formats,
                }
            }
        };

        // Sanitize preview text while keeping `payload_inline`, `blob_ref`, and `formats` lossless.
        record.preview_text = sanitize_preview_text(&record.preview_text);

        if let (Some((revert_id, expected_plain_hash)), Some(actual_plain), Some(actual_hash)) = (
            revert_plain_target,
            exact_plain_for_merge.as_deref(),
            plain_sha256.as_deref(),
        ) && actual_hash == expected_plain_hash
            && self.store.try_merge_into_active_item_by_exact_plain(
                revert_id,
                actual_plain,
                &record,
            )?
        {
            return Ok(Some(IngestEventOutcome {
                id: revert_id,
                was_newly_created: false,
                plain_sha256,
                captured_at_ms,
            }));
        }

        let write_out = self.store.ingest_record(
            &record,
            exact_plain_for_merge.as_deref(),
            SAME_PLAIN_MERGE_WINDOW_MS,
        )?;
        Ok(Some(IngestEventOutcome {
            id: write_out.id,
            was_newly_created: write_out.was_newly_created,
            plain_sha256,
            captured_at_ms,
        }))
    }

    pub fn query_summaries(
        &self,
        tab: FilterTab,
        group_id: Option<GroupId>,
        query: &str,
        hide_favorites_in_all: bool,
        limit: usize,
    ) -> Result<Vec<ClipSummary>, ClipboardXError> {
        self.query_summaries_with_context(tab, group_id, query, hide_favorites_in_all, None, limit)
    }

    /// Queries and ranks history summaries with optional foreground application context
    /// (`active_app`) for gentle contextual frecency fusion.
    pub fn query_summaries_with_context(
        &self,
        tab: FilterTab,
        group_id: Option<GroupId>,
        query: &str,
        hide_favorites_in_all: bool,
        active_app: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ClipSummary>, ClipboardXError> {
        self.query_summaries_with_search_context(
            tab,
            group_id,
            query,
            hide_favorites_in_all,
            SearchContext {
                active_app,
                now_ms: current_unix_ms(),
            },
            limit,
        )
    }

    pub fn load_hot_candidates(
        &self,
        limit: usize,
    ) -> Result<Vec<SearchCandidate>, ClipboardXError> {
        Ok(self.store.load_hot_candidates(limit)?)
    }

    pub fn load_hot_candidates_budgeted(
        &self,
        limit: usize,
        max_bytes: usize,
    ) -> Result<Vec<SearchCandidate>, ClipboardXError> {
        Ok(self.store.load_hot_candidates_budgeted(limit, max_bytes)?)
    }

    pub fn load_hot_candidate_by_id(
        &self,
        id: ClipItemId,
    ) -> Result<SearchCandidate, ClipboardXError> {
        Ok(self.store.load_hot_candidate_by_id(id)?)
    }

    pub fn total_count(&self) -> Result<u64, ClipboardXError> {
        Ok(self.store.total_count()?)
    }

    pub fn get_item(&self, id: ClipItemId) -> Result<ClipItem, ClipboardXError> {
        Ok(self.store.get_item(id)?)
    }

    pub fn toggle_pin(&self, id: ClipItemId) -> Result<bool, ClipboardXError> {
        Ok(self.store.toggle_pin(id)?)
    }

    pub fn pin_item(&self, id: ClipItemId) -> Result<i64, ClipboardXError> {
        Ok(self.store.pin_item(id)?)
    }

    pub fn unpin_item(&self, id: ClipItemId) -> Result<bool, ClipboardXError> {
        Ok(self.store.unpin_item(id)?)
    }

    pub fn move_pinned_item(
        &self,
        id: ClipItemId,
        direction: PinMoveDirection,
    ) -> Result<Option<i64>, ClipboardXError> {
        Ok(self.store.move_pinned_item(id, direction)?)
    }

    pub fn move_pinned_to(
        &self,
        id: ClipItemId,
        target_index: usize,
    ) -> Result<Option<i64>, ClipboardXError> {
        Ok(self.store.move_pinned_to(id, target_index)?)
    }

    pub fn list_pinned_ids(&self) -> Result<Vec<ClipItemId>, ClipboardXError> {
        Ok(self.store.list_pinned_ids()?)
    }

    pub fn record_paste_usage(
        &self,
        id: ClipItemId,
        target_app_name: Option<&str>,
        move_to_top: bool,
    ) -> Result<bool, ClipboardXError> {
        Ok(self
            .store
            .record_paste_usage(id, target_app_name, current_unix_ms(), move_to_top)?)
    }

    pub fn shrink_memory(&self) {
        self.store.shrink_memory();
    }

    pub fn reclaim_disk_space(&self) -> Result<(), ClipboardXError> {
        Ok(self.store.reclaim_disk_space()?)
    }

    pub fn checkpoint_wal_passive(&self) {
        self.store.checkpoint_wal_passive();
    }

    pub fn checkpoint_wal_truncate(&self) {
        self.store.checkpoint_wal_truncate();
    }

    /// Auto-burns detected OTP codes older than `ttl_seconds` (`0` = disabled).
    pub fn purge_expired_otp(&self, ttl_seconds: u32) -> Result<usize, ClipboardXError> {
        self.purge_expired_otp_at(ttl_seconds, current_unix_ms())
    }

    /// Deterministic timestamp variant of [`Self::purge_expired_otp`] for unit and integration testing.
    pub fn purge_expired_otp_at(
        &self,
        ttl_seconds: u32,
        now_ms: i64,
    ) -> Result<usize, ClipboardXError> {
        if ttl_seconds == 0 {
            return Ok(0);
        }
        let cutoff_ms = now_ms.saturating_sub(i64::from(ttl_seconds) * 1_000);
        Ok(self.store.purge_expired_otp(cutoff_ms)?)
    }

    pub fn update_alias(&self, id: ClipItemId, alias: &str) -> Result<(), ClipboardXError> {
        Ok(self.store.update_alias(id, alias.trim())?)
    }

    /// Sets or clears (`None`) a lossless derived-text override for `id`, leaving its underlying
    /// `1:N` canonical and OS-native formats untouched.
    pub fn set_derived_text(
        &self,
        id: ClipItemId,
        derived_text: Option<&str>,
    ) -> Result<(), ClipboardXError> {
        Ok(self
            .store
            .set_derived_text(id, derived_text, current_unix_ms())?)
    }

    /// Updates an existing text item's content in place, recomputing subtype, preview
    /// (with sensitive credential masking enabled by default), pinyin index, and FTS5 content.
    pub fn update_item_text(
        &self,
        id: ClipItemId,
        new_text: &str,
    ) -> Result<ClipItemId, ClipboardXError> {
        self.update_item_text_with_options(id, new_text, true)
    }

    /// Updates an existing text item's content in place with explicit `mask_sensitive_preview` control.
    pub fn update_item_text_with_options(
        &self,
        id: ClipItemId,
        new_text: &str,
        mask_sensitive_preview: bool,
    ) -> Result<ClipItemId, ClipboardXError> {
        let rec = self.build_text_record(
            new_text,
            Some("ClipboardX".to_owned()),
            current_unix_ms(),
            mask_sensitive_preview,
        )?;
        Ok(self.store.update_text_record(id, &rec)?)
    }

    /// Inserts a newly edited text entry as a fresh history item, optionally preserving
    /// an alias and group assignment (with sensitive credential masking enabled by default).
    pub fn create_text_item(
        &self,
        text: &str,
        alias: &str,
        group_id: Option<GroupId>,
    ) -> Result<ClipItemId, ClipboardXError> {
        self.create_text_item_with_options(text, alias, group_id, true)
    }

    /// Inserts a newly edited text entry with explicit `mask_sensitive_preview` control.
    pub fn create_text_item_with_options(
        &self,
        text: &str,
        alias: &str,
        group_id: Option<GroupId>,
        mask_sensitive_preview: bool,
    ) -> Result<ClipItemId, ClipboardXError> {
        let rec = self.build_text_record(
            text,
            Some("ClipboardX".to_owned()),
            current_unix_ms(),
            mask_sensitive_preview,
        )?;
        let id = self.store.upsert_item(&rec)?;
        if !alias.trim().is_empty() {
            let _ = self.store.update_alias(id, alias.trim());
        }
        if let Some(gid) = group_id {
            let _ = self.store.assign_group(id, Some(gid));
        }
        Ok(id)
    }

    fn build_text_record(
        &self,
        plain: &str,
        source_app_name: Option<String>,
        timestamp_ms: i64,
        mask_sensitive_preview: bool,
    ) -> Result<NewClipRecord, ClipboardXError> {
        let hash = sha256_hex(plain.as_bytes());
        let inspected = run_isolated_parser("build_text_inspector", || inspect_text(plain))?;
        let preview =
            if mask_sensitive_preview && let Some(sensitive) = &inspected.insights.sensitive {
                sanitize_preview_text(&sensitive.masked_preview)
            } else {
                truncate_preview(plain)
            };
        let indexed_text = truncate_utf8_bytes(plain, SEARCH_TEXT_INDEX_LIMIT_BYTES);
        let pinyin_idx = build_pinyin_index(indexed_text);
        let byte_size = plain.len() as u64;
        let (payload_inline, blob_ref, canonical_fmt) = if plain.len() <= INLINE_TEXT_LIMIT_BYTES {
            (
                Some(plain.to_owned()),
                None,
                NewFormatRecord::canonical_inline(
                    CANONICAL_MIME_TEXT_PLAIN,
                    plain.as_bytes().to_vec(),
                ),
            )
        } else {
            let href = self.store.blobs().put_bytes(plain.as_bytes())?;
            let fmt =
                NewFormatRecord::canonical_blob(CANONICAL_MIME_TEXT_PLAIN, href.clone(), byte_size);
            (None, Some(href), fmt)
        };
        let mut meta = Map::new();
        meta.insert("chars".to_owned(), json!(plain.chars().count()));
        meta.insert("lines".to_owned(), json!(plain.lines().count().max(1)));
        meta.insert("color_hex".to_owned(), json!(inspected.color_hex));
        attach_semantic_meta(&mut meta, &inspected.insights);
        Ok(NewClipRecord {
            content_hash: hash,
            kind: ClipKind::Text,
            subtype: inspected.subtype,
            detected_lang: inspected.detected_lang,
            preview_text: preview,
            search_text: indexed_text.to_owned(),
            pinyin_index: pinyin_idx,
            payload_inline,
            blob_ref,
            thumb_ref: None,
            meta_json: Value::Object(meta).to_string(),
            source_app_name,
            source_app_id: None,
            byte_size,
            timestamp_ms,
            formats: vec![canonical_fmt],
        })
    }

    pub fn update_ocr_text(&self, id: ClipItemId, ocr_text: &str) -> Result<(), ClipboardXError> {
        Ok(self.store.update_ocr_text(id, ocr_text)?)
    }

    pub fn delete_item(&self, id: ClipItemId) -> Result<(), ClipboardXError> {
        Ok(self.store.delete_item(id)?)
    }

    pub fn delete_items_batch(&self, ids: &[ClipItemId]) -> Result<usize, ClipboardXError> {
        Ok(self.store.delete_items_batch(ids)?)
    }

    /// Captures undo snapshots for `ids` only when `ids.len() <= budget.max_items`, enforcing both
    /// per-blob (`max_single_blob_bytes`) and aggregate (`max_total_blob_bytes`) byte caps so large
    /// multi-hundred-image clears never trigger unbounded disk reads or memory spikes.
    pub fn capture_items_for_undo_bounded(
        &self,
        ids: &[ClipItemId],
        budget: UndoCaptureBudget,
    ) -> Vec<DeletedClipSnapshot> {
        if ids.is_empty() || ids.len() > budget.max_items {
            return Vec::new();
        }
        let blobs = self.store.blobs();
        let mut seen = std::collections::BTreeSet::new();
        let mut total_blob_bytes = 0usize;
        let mut out = Vec::with_capacity(ids.len());
        for &id in ids {
            if !seen.insert(id.0) {
                continue;
            }
            let Ok(item) = self.store.get_item(id) else {
                continue;
            };
            let blob_bytes = item.blob_ref.as_deref().and_then(|hash| {
                let len = blobs.blob_file_len(hash);
                let next_total = total_blob_bytes.saturating_add(len as usize);
                if len > 0
                    && len <= budget.max_single_blob_bytes as u64
                    && next_total <= budget.max_total_blob_bytes
                {
                    let bytes = blobs.get_bytes(hash).ok()?;
                    total_blob_bytes = total_blob_bytes.saturating_add(bytes.len());
                    Some(bytes)
                } else {
                    None
                }
            });
            let thumb_bytes = item.summary.thumb_ref.as_deref().and_then(|hash| {
                let len = blobs.blob_file_len(hash);
                let next_total = total_blob_bytes.saturating_add(len as usize);
                if len > 0
                    && len <= budget.max_single_blob_bytes as u64
                    && next_total <= budget.max_total_blob_bytes
                {
                    let bytes = blobs.get_bytes(hash).ok()?;
                    total_blob_bytes = total_blob_bytes.saturating_add(bytes.len());
                    Some(bytes)
                } else {
                    None
                }
            });
            out.push(DeletedClipSnapshot {
                item,
                blob_bytes,
                thumb_bytes,
            });
        }
        out
    }

    /// Captures a full [`ClipItem`] plus its CAS blob and thumbnail payloads (when within
    /// `max_blob_bytes`) immediately prior to deletion so an in-memory undo stack can restore it.
    pub fn capture_item_for_undo(
        &self,
        id: ClipItemId,
        max_blob_bytes: usize,
    ) -> Result<DeletedClipSnapshot, ClipboardXError> {
        let item = self.store.get_item(id)?;
        let blobs = self.store.blobs();
        let blob_bytes = item.blob_ref.as_deref().and_then(|hash| {
            let len = blobs.blob_file_len(hash);
            if len > 0 && len <= max_blob_bytes as u64 {
                blobs.get_bytes(hash).ok()
            } else {
                None
            }
        });
        let thumb_bytes = item.summary.thumb_ref.as_deref().and_then(|hash| {
            let len = blobs.blob_file_len(hash);
            if len > 0 && len <= max_blob_bytes as u64 {
                blobs.get_bytes(hash).ok()
            } else {
                None
            }
        });
        Ok(DeletedClipSnapshot {
            item,
            blob_bytes,
            thumb_bytes,
        })
    }

    /// Restores a previously deleted clip item (including alias, group, favorite and top-pin state,
    /// OCR text, timestamps, and captured CAS blob/thumbnail bytes).
    pub fn restore_deleted_item(
        &self,
        snapshot: &DeletedClipSnapshot,
    ) -> Result<Option<ClipItemId>, ClipboardXError> {
        let item = &snapshot.item;
        let blobs = self.store.blobs();
        let blob_ref = if let Some(bytes) = snapshot.blob_bytes.as_deref() {
            Some(blobs.put_bytes(bytes)?)
        } else {
            item.blob_ref.clone()
        };
        let thumb_ref = if let Some(bytes) = snapshot.thumb_bytes.as_deref() {
            Some(blobs.put_bytes(bytes)?)
        } else {
            item.summary.thumb_ref.clone()
        };

        let valid_group_id = item.summary.group_id.filter(|gid| {
            self.store
                .list_groups()
                .ok()
                .is_some_and(|groups| groups.iter().any(|g| g.id == *gid))
        });

        let indexed_text = truncate_utf8_bytes(&item.full_text, SEARCH_TEXT_INDEX_LIMIT_BYTES);
        let pinyin_index = build_pinyin_index(indexed_text);
        let rec = NewClipRecord {
            content_hash: item.summary.content_hash.clone(),
            kind: item.summary.kind,
            subtype: item.summary.subtype,
            detected_lang: item.summary.detected_lang.clone(),
            preview_text: item.summary.preview_text.clone(),
            search_text: indexed_text.to_owned(),
            pinyin_index,
            payload_inline: item.payload_inline.clone(),
            blob_ref,
            thumb_ref,
            meta_json: item.summary.meta_json.clone(),
            source_app_name: item.summary.source_app_name.clone(),
            source_app_id: None,
            byte_size: item.summary.byte_size,
            timestamp_ms: item.summary.updated_at_ms,
            formats: Vec::new(),
        };
        let opts = ImportClipOptions {
            is_pinned: item.summary.is_pinned,
            pin_order: item.summary.pin_order,
            group_id: valid_group_id,
            alias: &item.summary.alias,
            ocr_text: &item.summary.ocr_text,
            created_at_ms: item.summary.created_at_ms,
        };
        let _ = self.store.import_item_with_options(&rec, &opts)?;

        let total = usize::try_from(self.store.total_count()?).unwrap_or(1024);
        let scan_limit = total.max(1024);
        let restored_id = self
            .store
            .query_summary_rows_only(FilterTab::All, None, false, scan_limit)?
            .into_iter()
            .find(|s| s.content_hash == item.summary.content_hash)
            .map(|s| s.id);
        Ok(restored_id)
    }

    pub fn list_groups(&self) -> Result<Vec<Group>, ClipboardXError> {
        Ok(self.store.list_groups()?)
    }

    pub fn create_group(&self, name: &str) -> Result<GroupId, ClipboardXError> {
        Ok(self.store.create_group(name, current_unix_ms())?)
    }

    pub fn delete_group(&self, id: GroupId) -> Result<(), ClipboardXError> {
        Ok(self.store.delete_group(id)?)
    }

    pub fn assign_group(
        &self,
        item_id: ClipItemId,
        group_id: Option<GroupId>,
    ) -> Result<(), ClipboardXError> {
        Ok(self.store.assign_group(item_id, group_id)?)
    }

    pub fn assign_group_batch(
        &self,
        ids: &[ClipItemId],
        group_id: Option<GroupId>,
    ) -> Result<usize, ClipboardXError> {
        Ok(self.store.assign_group_batch(ids, group_id)?)
    }

    pub fn prune_retention(&self, policy: &RetentionPolicy) -> Result<usize, ClipboardXError> {
        Ok(self.store.prune_retention(policy, current_unix_ms())?)
    }

    pub fn clear_unpinned(&self) -> Result<usize, ClipboardXError> {
        Ok(self.store.clear_unpinned()?)
    }

    /// Loads an image CAS blob (WebP or PNG), normalizing it to PNG bytes.
    pub fn load_blob_png_bytes(&self, blob_ref: &str) -> Result<Vec<u8>, ClipboardXError> {
        Ok(self.store.blobs().get_image_png_bytes(blob_ref)?)
    }

    /// Extracts plain-text representations for an ordered list of clip IDs and joins them with `separator`.
    pub fn load_merged_plain_text(
        &self,
        ids: &[ClipItemId],
        separator: &str,
    ) -> Result<String, ClipboardXError> {
        let mut segments = Vec::with_capacity(ids.len());
        for &id in ids {
            let Ok(item) = self.store.get_item(id) else {
                continue;
            };
            let text = match item.summary.kind {
                ClipKind::Text | ClipKind::RichText => {
                    match self.load_payload_for_paste(id, true) {
                        Ok(ClipboardPayload::Text { plain }) => plain,
                        _ => item.full_text,
                    }
                }
                ClipKind::Files => {
                    if let Some(raw) = item.payload_inline.as_deref()
                        && let Ok(paths) = serde_json::from_str::<Vec<String>>(raw)
                    {
                        paths.join("\n")
                    } else {
                        item.full_text
                    }
                }
                ClipKind::Image => item.summary.ocr_text.trim().to_owned(),
            };
            if !text.is_empty() {
                segments.push(text);
            }
        }
        Ok(merge_plain_texts_in_order(&segments, separator))
    }

    /// Reconstructs an atomic [`ClipboardWriteBatch`] combining canonical payload representations
    /// with optional platform-matching `NativeRaw` streams.
    pub fn load_write_batch(
        &self,
        id: ClipItemId,
        force_plain: bool,
        target_os: Option<OsKind>,
    ) -> Result<ClipboardWriteBatch, ClipboardXError> {
        Ok(self.store.load_write_batch(id, force_plain, target_os)?)
    }

    /// Reconstructs a canonical [`ClipboardPayload`] ready for OS clipboard write-back.
    pub fn load_payload_for_paste(
        &self,
        id: ClipItemId,
        plain_text_only: bool,
    ) -> Result<ClipboardPayload, ClipboardXError> {
        Ok(self
            .store
            .load_write_batch(id, plain_text_only, None)?
            .primary)
    }
}

fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn attach_semantic_meta(meta: &mut Map<String, Value>, insights: &SemanticInsights) {
    if insights.is_empty() {
        return;
    }
    let tags: Vec<&'static str> = insights.tags.iter().map(|t| t.as_str()).collect();
    meta.insert("semantic_tags".to_owned(), json!(tags));
    if let Some(cron) = &insights.cron {
        meta.insert("cron_zh".to_owned(), json!(cron.zh_cn));
        meta.insert("cron_en".to_owned(), json!(cron.en_us));
    }
    if let Some(cleaned_url) = &insights.cleaned_url {
        meta.insert("cleaned_url".to_owned(), json!(cleaned_url));
        meta.insert(
            "stripped_tracking_params".to_owned(),
            json!(insights.stripped_tracking_params),
        );
    }
    if let Some(otp) = &insights.otp_code {
        meta.insert("is_otp".to_owned(), json!(true));
        meta.insert("otp_code".to_owned(), json!(otp));
    }
    if let Some(sensitive) = &insights.sensitive {
        meta.insert("is_sensitive".to_owned(), json!(true));
        meta.insert("sensitive_label".to_owned(), json!(sensitive.label));
        meta.insert("masked_preview".to_owned(), json!(sensitive.masked_preview));
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::sync::Arc;

    use cbx_storage::BlobStore;
    use image::{ImageFormat, Rgba, RgbaImage};

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn temp_service_dir(label: &str) -> Result<PathBuf, std::io::Error> {
        let dir = std::env::temp_dir().join(format!(
            "cbx_service_unit_{label}_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn make_test_service(
        label: &str,
    ) -> Result<(PathBuf, ClipboardService), Box<dyn std::error::Error>> {
        let dir = temp_service_dir(label)?;
        let blobs = BlobStore::new(dir.join("blobs"))?;
        let store = HistoryStore::open(&dir.join("history.db"), Arc::new(blobs))?;
        Ok((dir, ClipboardService::new(store)))
    }

    fn make_png(w: u32, h: u32) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let mut img = RgbaImage::new(w, h);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255]);
        }
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)?;
        Ok(out)
    }

    #[test]
    fn sanitize_preview_text_strips_fffc_bidi_and_controls_while_preserving_payload() -> TestResult
    {
        let dirty = "Alpha\u{FFFC}\u{202E}exe.txt\u{202C}\u{2066}iso\u{2069}\u{200E}\u{200F}\u{061C}\u{0007}\r\n\t  Beta";
        let sanitized = sanitize_preview_text(dirty);
        assert_eq!(sanitized, "Alphaexe.txtiso Beta");
        assert!(!sanitized.contains('\u{FFFC}'));
        assert!(!sanitized.contains('\u{202E}'));
        assert!(!sanitized.contains('\u{2066}'));
        assert!(!sanitized.contains('\u{200E}'));
        assert!(!sanitized.contains('\u{061C}'));
        assert!(!sanitized.contains('\u{0007}'));

        let (dir, svc) = make_test_service("sanitize_preserve")?;
        let cfg = AppConfig::default();
        let id = svc
            .ingest_event(
                CapturedClipboardEvent {
                    payload: ClipboardPayload::Text {
                        plain: dirty.to_owned(),
                    },
                    native_formats: Vec::new(),
                    source_app_name: Some("Editor".to_owned()),
                    source_app_id: None,
                    source_window_title: None,
                    captured_at_ms: 1000,
                },
                &cfg,
            )?
            .ok_or("expected ingested item")?;
        let item = svc.get_item(id)?;
        assert_eq!(item.summary.preview_text, "Alphaexe.txtiso Beta");
        assert_eq!(item.payload_inline.as_deref(), Some(dirty));
        assert_eq!(
            svc.load_payload_for_paste(id, false)?,
            ClipboardPayload::Text {
                plain: dirty.to_owned()
            }
        );

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn build_text_record_masks_sensitive_preview_consistent_with_ingest() -> TestResult {
        let (dir, svc) = make_test_service("mask_build_text")?;
        let secret = "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz1234567890";

        let created_id = svc.create_text_item(secret, "", None)?;
        let created = svc.get_item(created_id)?;
        assert!(created.summary.preview_text.contains("••••"));
        assert!(!created.summary.preview_text.contains("IjKlMn"));
        assert_eq!(created.payload_inline.as_deref(), Some(secret));

        let plain_id = svc.create_text_item("ordinary note", "", None)?;
        let updated_id =
            svc.update_item_text(plain_id, "sk-ant-api03-AbCdEf1234567890XyZ98765432")?;
        let updated = svc.get_item(updated_id)?;
        assert!(updated.summary.preview_text.contains("••••"));
        assert!(!updated.summary.preview_text.contains("1234567890"));

        let unmasked_id = svc.create_text_item_with_options(
            "gho_ZyXwVuTsRqPoNmLkJiHgFeDcBa9876543210",
            "",
            None,
            false,
        )?;
        let unmasked = svc.get_item(unmasked_id)?;
        assert_eq!(
            unmasked.summary.preview_text,
            "gho_ZyXwVuTsRqPoNmLkJiHgFeDcBa9876543210"
        );

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn duplicate_image_ingest_hits_fast_path_without_regenerating_thumbnail() -> TestResult {
        let (dir, svc) = make_test_service("dup_img_fastpath")?;
        let cfg = AppConfig::default();
        let png = make_png(32, 24)?;

        let id1 = svc
            .ingest_event(
                CapturedClipboardEvent {
                    payload: ClipboardPayload::Image {
                        png_bytes: png.clone(),
                        width: 32,
                        height: 24,
                    },
                    native_formats: Vec::new(),
                    source_app_name: Some("SnippingTool".to_owned()),
                    source_app_id: None,
                    source_window_title: None,
                    captured_at_ms: 10_000,
                },
                &cfg,
            )?
            .ok_or("expected first image item")?;

        let first_item = svc.get_item(id1)?;
        let thumb_hash = first_item
            .summary
            .thumb_ref
            .clone()
            .ok_or("expected thumb_ref on first image")?;
        let thumb_path = dir
            .join("blobs")
            .join(&thumb_hash[..2])
            .join(format!("{thumb_hash}.blob"));
        assert!(thumb_path.exists());

        fs::remove_file(&thumb_path)?;
        assert!(!thumb_path.exists());

        let id2 = svc
            .ingest_event(
                CapturedClipboardEvent {
                    payload: ClipboardPayload::Image {
                        png_bytes: png,
                        width: 32,
                        height: 24,
                    },
                    native_formats: Vec::new(),
                    source_app_name: Some("SnippingTool".to_owned()),
                    source_app_id: None,
                    source_window_title: None,
                    captured_at_ms: 20_000,
                },
                &cfg,
            )?
            .ok_or("expected second image item")?;

        assert_eq!(id1, id2);
        assert!(
            !thumb_path.exists(),
            "duplicate image ingest must skip decoding and thumbnail regeneration"
        );
        let second_item = svc.get_item(id2)?;
        assert_eq!(second_item.summary.use_count, 2);
        assert_eq!(second_item.summary.updated_at_ms, 20_000);

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn large_text_richtext_and_native_formats_stage_to_blobs_and_roundtrip_losslessly() -> TestResult
    {
        let (dir, svc) = make_test_service("large_64k_lossless")?;
        let cfg = AppConfig::default();

        // 1. > 64 KiB multibyte UTF-8 text with both inline (<=64 KiB) and blob-backed (>64 KiB) native formats.
        let mut huge_text = "剪".repeat(25_000);
        huge_text.push_str("::TAIL_SENTINEL_TEXT_END");
        assert!(huge_text.len() > SEARCH_TEXT_INDEX_LIMIT_BYTES);

        let small_native = vec![0x42u8; 512];
        let large_native = vec![0x7Eu8; 90 * 1024];

        let text_id = svc
            .ingest_event(
                CapturedClipboardEvent {
                    payload: ClipboardPayload::Text {
                        plain: huge_text.clone(),
                    },
                    native_formats: vec![
                        CapturedNativeFormat {
                            os_kind: OsKind::Windows,
                            format_name: "Inline.Small".to_owned(),
                            bytes: small_native.clone(),
                        },
                        CapturedNativeFormat {
                            os_kind: OsKind::Windows,
                            format_name: "Blob.Large".to_owned(),
                            bytes: large_native.clone(),
                        },
                    ],
                    source_app_name: Some("Editor".to_owned()),
                    source_app_id: None,
                    source_window_title: None,
                    captured_at_ms: 1_000,
                },
                &cfg,
            )?
            .ok_or("expected large text item")?;

        let stored_text = svc.get_item(text_id)?;
        assert!(stored_text.full_text.len() <= SEARCH_TEXT_INDEX_LIMIT_BYTES);
        assert!(stored_text.blob_ref.is_some());
        assert!(stored_text.payload_inline.is_none());
        assert!(stored_text.summary.has_native_formats);
        assert_eq!(stored_text.formats.len(), 3);

        let batch = svc.load_write_batch(text_id, false, Some(OsKind::Windows))?;
        assert_eq!(
            batch.primary,
            ClipboardPayload::Text {
                plain: huge_text.clone()
            }
        );
        assert_eq!(batch.native_formats.len(), 2);
        assert_eq!(batch.native_formats[0].bytes, small_native);
        assert_eq!(batch.native_formats[1].bytes, large_native);

        let pasted_plain = svc.load_payload_for_paste(text_id, true)?;
        assert_eq!(
            pasted_plain,
            ClipboardPayload::Text {
                plain: huge_text.clone()
            }
        );

        // 2. Large RichText (> 64 KiB) pastes lossless plain text and lossless rich formats.
        let mut huge_rich_plain = "富".repeat(25_000);
        huge_rich_plain.push_str("::TAIL_SENTINEL_RICH_END");
        let rich_id = svc
            .ingest_event(
                CapturedClipboardEvent {
                    payload: ClipboardPayload::RichText {
                        plain: huge_rich_plain.clone(),
                        html: Some("<p>rich</p>".to_owned()),
                        rtf: None,
                    },
                    native_formats: Vec::new(),
                    source_app_name: Some("Browser".to_owned()),
                    source_app_id: None,
                    source_window_title: None,
                    captured_at_ms: 2_000,
                },
                &cfg,
            )?
            .ok_or("expected large rich item")?;

        let stored_rich = svc.get_item(rich_id)?;
        assert!(stored_rich.full_text.len() <= SEARCH_TEXT_INDEX_LIMIT_BYTES);
        assert!(stored_rich.blob_ref.is_some());
        assert_eq!(
            svc.load_payload_for_paste(rich_id, true)?,
            ClipboardPayload::Text {
                plain: huge_rich_plain
            }
        );

        let summaries = svc.query_summaries(FilterTab::All, None, "", true, 10)?;
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].id, rich_id);
        assert_eq!(summaries[1].id, text_id);

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn capture_and_restore_deleted_item_preserves_metadata_group_pins_and_blobs() -> TestResult {
        let (dir, svc) = make_test_service("undo_restore_lossless")?;
        let cfg = AppConfig::default();

        let gid = svc.create_group("Work")?;
        let huge_text = "Undo lossless blob ".repeat(5_000);
        assert!(huge_text.len() > INLINE_TEXT_LIMIT_BYTES);

        let orig_id = svc
            .ingest_event(
                CapturedClipboardEvent {
                    payload: ClipboardPayload::Text {
                        plain: huge_text.clone(),
                    },
                    native_formats: Vec::new(),
                    source_app_name: Some("Notes".to_owned()),
                    source_app_id: None,
                    source_window_title: None,
                    captured_at_ms: 5_000,
                },
                &cfg,
            )?
            .ok_or("expected ingested clip")?;
        svc.update_alias(orig_id, "Important Note")?;
        svc.assign_group(orig_id, Some(gid))?;
        svc.toggle_pin(orig_id)?;
        svc.pin_item(orig_id)?;

        let snapshot = svc.capture_item_for_undo(orig_id, 16 * 1024 * 1024)?;
        assert!(snapshot.blob_bytes.is_some());
        svc.delete_item(orig_id)?;
        assert!(svc.get_item(orig_id).is_err());

        let restored_id = svc
            .restore_deleted_item(&snapshot)?
            .ok_or("expected restored clip id")?;
        let restored = svc.get_item(restored_id)?;
        assert_eq!(restored.summary.alias, "Important Note");
        assert_eq!(restored.summary.group_id, Some(gid));
        assert!(restored.summary.is_pinned);
        assert!(restored.summary.is_top_pinned());
        assert_eq!(
            svc.load_payload_for_paste(restored_id, true)?,
            ClipboardPayload::Text { plain: huge_text }
        );

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn load_blob_png_bytes_reads_ingested_image_and_rejects_missing_ref() -> TestResult {
        let (dir, svc) = make_test_service("load_blob_png_bytes")?;
        let cfg = AppConfig::default();
        let png = make_png(24, 16)?;

        let id = svc
            .ingest_event(
                CapturedClipboardEvent {
                    payload: ClipboardPayload::Image {
                        png_bytes: png,
                        width: 24,
                        height: 16,
                    },
                    native_formats: Vec::new(),
                    source_app_name: Some("SnippingTool".to_owned()),
                    source_app_id: None,
                    source_window_title: None,
                    captured_at_ms: 42_000,
                },
                &cfg,
            )?
            .ok_or("expected ingested image item")?;

        let item = svc.get_item(id)?;
        let blob_ref = item.blob_ref.as_deref().ok_or("expected image blob_ref")?;
        let loaded = svc.load_blob_png_bytes(blob_ref)?;
        assert!(loaded.starts_with(b"\x89PNG\r\n\x1a\n"));

        let decoded = image::load_from_memory(&loaded)?;
        assert_eq!(decoded.width(), 24);
        assert_eq!(decoded.height(), 16);

        assert!(svc.load_blob_png_bytes("nonexistent-blob-ref").is_err());

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn html_only_rich_text_event_backfills_preview_search_and_plain_paste() -> TestResult {
        let (dir, svc) = make_test_service("html_only_backfill")?;
        let cfg = AppConfig::default();

        let id = svc
            .ingest_event(
                CapturedClipboardEvent {
                    payload: ClipboardPayload::RichText {
                        plain: String::new(),
                        html: Some("<p>飞书文档 <b>纯 HTML 片段</b></p>".to_owned()),
                        rtf: None,
                    },
                    native_formats: Vec::new(),
                    source_app_name: Some("Feishu".to_owned()),
                    source_app_id: None,
                    source_window_title: None,
                    captured_at_ms: 88_000,
                },
                &cfg,
            )?
            .ok_or("expected ingested RichText item")?;

        let item = svc.get_item(id)?;
        assert_eq!(item.summary.preview_text, "飞书文档 纯 HTML 片段");
        let hits = svc.query_summaries(FilterTab::All, None, "feishuwen", false, 10)?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, id);

        assert_eq!(
            svc.load_payload_for_paste(id, true)?,
            ClipboardPayload::Text {
                plain: "飞书文档 纯 HTML 片段".to_owned()
            }
        );

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }
}
