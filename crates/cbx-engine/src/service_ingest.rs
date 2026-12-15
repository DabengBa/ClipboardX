//! Clipboard ingestion pipeline, multi-format `1:N` representation staging, and semantic metadata
//! enrichment for [`ClipboardService`].

use std::path::Path;

use cbx_model::{
    AppConfig, CANONICAL_MIME_IMAGE_PNG, CANONICAL_MIME_TEXT_HTML, CANONICAL_MIME_TEXT_PLAIN,
    CANONICAL_MIME_TEXT_RTF, CANONICAL_MIME_URI_LIST, CapturedClipboardEvent, CapturedNativeFormat,
    ClipItemId, ClipKind, ClipboardPayload, ClipboardXError, MAX_SINGLE_NATIVE_FORMAT_BYTES,
    MAX_TOTAL_NATIVE_BATCH_BYTES, SemanticInsights, SmartSubtype, extract_visible_text_from_html,
};
use cbx_storage::{NewClipRecord, NewFormatRecord, SAME_PLAIN_MERGE_WINDOW_MS, sha256_hex};
use serde_json::{Map, Value, json};

use crate::ingest_coalesce::IngestEventOutcome;
use crate::inspector::inspect_text;
use crate::isolation_bulkhead::run_isolated_parser;
use crate::pinyin_index::build_pinyin_index;
use crate::service::{ClipboardService, INLINE_TEXT_LIMIT_BYTES};
use crate::text_hygiene::{
    SEARCH_TEXT_INDEX_LIMIT_BYTES, attach_source_window_title_meta, format_bytes,
    sanitize_preview_text, truncate_preview, truncate_utf8_bytes,
};

impl ClipboardService {
    pub(crate) fn stage_canonical_bytes(
        &self,
        mime: &str,
        bytes: &[u8],
    ) -> Result<NewFormatRecord, ClipboardXError> {
        if bytes.len() <= INLINE_TEXT_LIMIT_BYTES {
            Ok(NewFormatRecord::canonical_inline(mime, bytes.to_vec()))
        } else {
            let hash = self.store().blobs().put_bytes(bytes)?;
            Ok(NewFormatRecord::canonical_blob(
                mime,
                hash,
                bytes.len() as u64,
            ))
        }
    }

    pub(crate) fn stage_native_formats(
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
                let hash = self.store().blobs().put_bytes(&nf.bytes)?;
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
                        let href = self.store().blobs().put_bytes(plain.as_bytes())?;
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
                    let href = self.store().blobs().put_bytes(serialized.as_bytes())?;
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
                if native_formats.is_empty()
                    && let Some(existing) =
                        self.store()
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
                        self.store()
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

        record.preview_text = sanitize_preview_text(&record.preview_text);

        if let (Some((revert_id, expected_plain_hash)), Some(actual_plain), Some(actual_hash)) = (
            revert_plain_target,
            exact_plain_for_merge.as_deref(),
            plain_sha256.as_deref(),
        ) && actual_hash == expected_plain_hash
            && self.store().try_merge_into_active_item_by_exact_plain(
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

        let write_out = self.store().ingest_record(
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
}

pub(crate) fn attach_semantic_meta(meta: &mut Map<String, Value>, insights: &SemanticInsights) {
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
