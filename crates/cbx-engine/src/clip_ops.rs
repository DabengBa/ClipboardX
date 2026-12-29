//! Stateless clipboard clip ingestion, text creation/update, bounded undo snapshot capture and
//! lossless restoration, OTP expiry purge, and ordered multi-clip plain-text merging backed
//! directly by [`HistoryStore`].

use cbx_domain::{DeletedClipSnapshot, UndoCaptureBudget};
use std::collections::{BTreeSet, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

use cbx_domain::NewFormatRecord;
use cbx_domain::{
    AppConfig, CANONICAL_MIME_TEXT_PLAIN, CapturedClipboardEvent, ClipItem, ClipItemId, ClipKind,
    ClipboardPayload, ClipboardXError, GroupId, StorageError,
};
use cbx_storage::{
    HistoryStore, ImportClipOptions, NewClipRecord, SAME_PLAIN_MERGE_WINDOW_MS, sha256_hex,
};

use crate::ingest_coalesce::IngestEventOutcome;
use crate::record_builder::{ClipBuildRequest, build_clip_record, build_plain_text_record};
use cbx_content::pinyin_index::build_pinyin_index;
use cbx_content::text_hygiene::{
    SEARCH_TEXT_INDEX_LIMIT_BYTES, merge_plain_texts_in_order, truncate_utf8_bytes,
};

pub(crate) const INLINE_TEXT_LIMIT_BYTES: usize = 64 * 1024;

pub(crate) fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Ingests a captured clipboard event into `store`, enforcing size guards, bulkhead-isolated smart
/// inspection, pinyin indexing, CAS blob staging, short-window progressive rich-format merging,
/// and SHA-256 deduplication.
pub fn ingest_event(
    store: &HistoryStore,
    event: CapturedClipboardEvent,
    config: &AppConfig,
) -> Result<Option<ClipItemId>, ClipboardXError> {
    Ok(ingest_event_detailed(store, event, config, None)?.map(|out| out.id))
}

/// Detailed variant of [`ingest_event`] returning whether the resulting item was newly created
/// alongside its untrimmed plain-text SHA-256 digest for transient clipboard borrow retraction.
pub fn ingest_event_detailed(
    store: &HistoryStore,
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

    let clips = store.clips();

    // Fast path for duplicate screenshots without extra native formats: avoid image
    // re-decoding and thumbnail regeneration when the SHA-256 hash is already stored.
    if native_formats.is_empty()
        && let ClipboardPayload::Image { ref png_bytes, .. } = payload
    {
        let raw_size = png_bytes.len() as u64;
        if raw_size == 0 || raw_size > config.portable.retention.max_item_bytes {
            return Ok(None);
        }
        let hash = sha256_hex(png_bytes);
        if let Some(existing) = clips.touch_if_content_hash_exists(
            &hash,
            captured_at_ms,
            config.portable.move_to_top_on_use,
        )? {
            return Ok(Some(IngestEventOutcome {
                id: existing.id,
                was_newly_created: false,
                plain_sha256: None,
                captured_at_ms,
            }));
        }
    }

    let Some(built) = build_clip_record(
        store.blobs().as_ref(),
        ClipBuildRequest {
            payload,
            native_formats,
            source_app_name,
            source_app_id,
            source_window_title: source_window_title.as_deref(),
            timestamp_ms: captured_at_ms,
            max_item_bytes: Some(config.portable.retention.max_item_bytes),
            mask_sensitive_title: config.portable.mask_sensitive_preview,
            optimize_images: true,
        },
    )?
    else {
        return Ok(None);
    };

    if let (Some((revert_id, expected_plain_hash)), Some(actual_plain), Some(actual_hash)) = (
        revert_plain_target,
        built.exact_plain_for_merge.as_deref(),
        built.plain_sha256.as_deref(),
    ) && actual_hash == expected_plain_hash
        && clips.try_merge_into_active_item_by_exact_plain(
            revert_id,
            actual_plain,
            &built.record,
            config.portable.move_to_top_on_use,
        )?
    {
        return Ok(Some(IngestEventOutcome {
            id: revert_id,
            was_newly_created: false,
            plain_sha256: built.plain_sha256,
            captured_at_ms,
        }));
    }

    let write_out = clips.ingest_record(
        &built.record,
        built.exact_plain_for_merge.as_deref(),
        SAME_PLAIN_MERGE_WINDOW_MS,
        config.portable.move_to_top_on_use,
    )?;
    Ok(Some(IngestEventOutcome {
        id: write_out.id,
        was_newly_created: write_out.was_newly_created,
        plain_sha256: built.plain_sha256,
        captured_at_ms,
    }))
}

/// Inserts a newly edited text entry as a fresh history item together with its optional alias
/// and group assignment inside a single atomic SQLite transaction.
pub fn create_text_item(
    store: &HistoryStore,
    text: &str,
    alias: &str,
    group_id: Option<GroupId>,
) -> Result<ClipItemId, ClipboardXError> {
    let rec = build_plain_text_record(
        store.blobs().as_ref(),
        text,
        Some("ClipboardX".to_owned()),
        current_unix_ms(),
    )?;
    let trimmed_alias = (!alias.trim().is_empty()).then_some(alias.trim());
    Ok(store
        .clips()
        .upsert_item_with_metadata(&rec, trimmed_alias, group_id)?)
}

/// Updates an existing text item's content in place, recomputing subtype, clean preview,
/// pinyin index, and FTS5 content.
pub fn update_item_text(
    store: &HistoryStore,
    id: ClipItemId,
    new_text: &str,
) -> Result<ClipItemId, ClipboardXError> {
    let rec = build_plain_text_record(
        store.blobs().as_ref(),
        new_text,
        Some("ClipboardX".to_owned()),
        current_unix_ms(),
    )?;
    Ok(store.clips().update_text_record(id, &rec)?)
}

/// Auto-burns detected OTP codes older than `ttl_seconds` (`0` = disabled) at `now_ms`.
pub fn purge_expired_otp_at(
    store: &HistoryStore,
    ttl_seconds: u32,
    now_ms: i64,
) -> Result<usize, ClipboardXError> {
    if ttl_seconds == 0 {
        return Ok(0);
    }
    let cutoff_ms = now_ms.saturating_sub(i64::from(ttl_seconds) * 1_000);
    Ok(store.retention().purge_expired_otp(cutoff_ms)?)
}

fn capture_single_item_blobs(
    store: &HistoryStore,
    mut item: ClipItem,
    formats: Vec<NewFormatRecord>,
    max_single_blob_bytes: usize,
    max_total_blob_bytes: Option<usize>,
    total_blob_bytes: &mut usize,
) -> Option<DeletedClipSnapshot> {
    let blobs = store.blobs();
    let mut format_blobs = Vec::new();
    let mut seen_hashes = BTreeSet::new();
    let mut staged_total_bytes = *total_blob_bytes;

    let mut try_read_blob = |hash: &str| -> Option<Vec<u8>> {
        let len = blobs.blob_file_len(hash);
        if len == 0 || len > max_single_blob_bytes as u64 {
            return None;
        }
        if let Some(cap) = max_total_blob_bytes
            && staged_total_bytes.saturating_add(len as usize) > cap
        {
            return None;
        }
        let bytes = blobs.get_bytes(hash).ok()?;
        staged_total_bytes = staged_total_bytes.saturating_add(bytes.len());
        Some(bytes)
    };

    // Every referenced format blob must be captured losslessly; otherwise skip creating a broken
    // undo snapshot that would later reinsert dangling blob references after GC.
    for fmt in &formats {
        let Some(hash) = fmt.blob_hash.as_deref() else {
            continue;
        };
        if !seen_hashes.insert(hash.to_owned()) {
            continue;
        }
        let bytes = try_read_blob(hash)?;
        format_blobs.push((hash.to_owned(), bytes));
    }

    let thumb_bytes = if let Some(thumb_hash) = item.summary.thumb_ref.clone() {
        if let Some(bytes) = try_read_blob(&thumb_hash) {
            Some(bytes)
        } else if item.summary.kind == ClipKind::Image {
            return None;
        } else {
            item.summary.thumb_ref = None;
            None
        }
    } else {
        None
    };

    let inline_payload_bytes: usize = if format_blobs.is_empty() && thumb_bytes.is_none() {
        let inline_fmt_bytes: usize = formats.iter().fold(0usize, |acc, f| {
            acc.saturating_add(f.inline_data.as_ref().map_or(0, Vec::len))
        });
        item.full_text
            .len()
            .saturating_add(item.summary.ocr_text.len())
            .saturating_add(item.summary.derived_text.as_ref().map_or(0, String::len))
            .saturating_add(inline_fmt_bytes)
    } else {
        0
    };
    let next_total = staged_total_bytes.saturating_add(inline_payload_bytes);
    if inline_payload_bytes > max_single_blob_bytes {
        return None;
    }
    if let Some(cap) = max_total_blob_bytes
        && next_total > cap
    {
        return None;
    }
    *total_blob_bytes = next_total;
    Some(DeletedClipSnapshot {
        item,
        formats,
        format_blobs,
        thumb_bytes,
    })
}

/// Captures lossless undo snapshots for `ids` only when `ids.len() <= budget.max_items`,
/// enforcing both per-blob (`max_single_blob_bytes`) and aggregate (`max_total_blob_bytes`) byte
/// caps and omitting any item whose referenced CAS blobs cannot be captured in full.
pub fn capture_items_for_undo_bounded(
    store: &HistoryStore,
    ids: &[ClipItemId],
    budget: UndoCaptureBudget,
) -> Vec<DeletedClipSnapshot> {
    if ids.is_empty() || ids.len() > budget.max_items {
        return Vec::new();
    }
    let clips = store.clips();
    let mut seen = BTreeSet::new();
    let mut total_blob_bytes = 0usize;
    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        if !seen.insert(id.0) {
            continue;
        }
        let Ok(item) = clips.get_item(id) else {
            continue;
        };
        let Ok(formats) = clips.load_item_formats(id) else {
            continue;
        };
        if let Some(snap) = capture_single_item_blobs(
            store,
            item,
            formats,
            budget.max_single_blob_bytes,
            Some(budget.max_total_blob_bytes),
            &mut total_blob_bytes,
        ) {
            out.push(snap);
        }
    }
    out
}

/// Captures a full [`ClipItem`] plus its `1:N` `item_formats` rows, CAS format blobs, and
/// thumbnail payload (when within `max_blob_bytes`) immediately prior to deletion.
/// Returns `Ok(None)` when any referenced blob exceeds `max_blob_bytes` or is unreadable.
pub fn capture_item_for_undo(
    store: &HistoryStore,
    id: ClipItemId,
    max_blob_bytes: usize,
) -> Result<Option<DeletedClipSnapshot>, ClipboardXError> {
    let clips = store.clips();
    let item = clips.get_item(id)?;
    let formats = clips.load_item_formats(id)?;
    let mut total = 0usize;
    Ok(capture_single_item_blobs(
        store,
        item,
        formats,
        max_blob_bytes,
        None,
        &mut total,
    ))
}

/// Restores a previously deleted clip item (including `1:N` formats, alias, tags, `derived_text`,
/// group, favorite/top-pin state, OCR text, timestamps, and captured CAS blobs).
///
/// Refuses to write dangling blob references when a format blob is neither captured in the
/// snapshot nor still present in the CAS blob store.
pub fn restore_deleted_item(
    store: &HistoryStore,
    snapshot: &DeletedClipSnapshot,
) -> Result<Option<ClipItemId>, ClipboardXError> {
    let item = &snapshot.item;
    let blobs = store.blobs();
    let mut blob_remap: HashMap<String, String> = HashMap::new();
    for (old_hash, bytes) in &snapshot.format_blobs {
        let new_hash = blobs.put_bytes(bytes)?;
        blob_remap.insert(old_hash.clone(), new_hash);
    }

    let mut restored_formats: Vec<NewFormatRecord> = Vec::with_capacity(snapshot.formats.len());
    for fmt in &snapshot.formats {
        let mut next = fmt.clone();
        if let Some(old_hash) = next.blob_hash.as_ref() {
            if let Some(new_hash) = blob_remap.get(old_hash) {
                next.blob_hash = Some(new_hash.clone());
            } else if blobs.blob_file_len(old_hash) == 0 {
                return Err(ClipboardXError::Storage(StorageError::database(format!(
                    "cannot restore deleted clip: referenced format blob '{old_hash}' is missing"
                ))));
            }
        }
        restored_formats.push(next);
    }

    let thumb_ref = if let Some(bytes) = snapshot.thumb_bytes.as_deref() {
        Some(blobs.put_bytes(bytes)?)
    } else if let Some(existing_hash) = item.summary.thumb_ref.as_deref() {
        if blobs.blob_file_len(existing_hash) > 0 {
            Some(existing_hash.to_owned())
        } else if item.summary.kind == ClipKind::Image {
            return Err(ClipboardXError::Storage(StorageError::database(format!(
                "cannot restore deleted image clip: thumbnail blob '{existing_hash}' is missing"
            ))));
        } else {
            None
        }
    } else {
        None
    };
    if restored_formats.is_empty() && !item.full_text.is_empty() {
        restored_formats.push(NewFormatRecord::canonical_inline(
            CANONICAL_MIME_TEXT_PLAIN,
            item.full_text.as_bytes().to_vec(),
        ));
    }

    let valid_group_id = item.summary.group_id.filter(|gid| {
        store
            .taxonomy()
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
        thumb_ref,
        meta_json: item.summary.meta_json.clone(),
        source_app_name: item.summary.source_app_name.clone(),
        source_app_id: None,
        byte_size: item.summary.byte_size,
        timestamp_ms: item.summary.updated_at_ms,
        formats: restored_formats,
    };
    let opts = ImportClipOptions {
        is_favorite: item.summary.is_favorite,
        pin_order: item.summary.pin_order,
        group_id: valid_group_id,
        alias: &item.summary.alias,
        ocr_text: &item.summary.ocr_text,
        derived_text: item.summary.derived_text.as_deref(),
        tags: &item.summary.tags,
        created_at_ms: item.summary.created_at_ms,
    };
    let (restored_id, _) = store.clips().import_item_returning_id(&rec, &opts)?;
    Ok(Some(restored_id))
}

/// Extracts plain-text representations for an ordered list of clip IDs and joins them with `separator`.
pub fn load_merged_plain_text(
    store: &HistoryStore,
    ids: &[ClipItemId],
    separator: &str,
) -> Result<String, ClipboardXError> {
    let clips = store.clips();
    let mut segments = Vec::with_capacity(ids.len());
    for &id in ids {
        let Ok(item) = clips.get_item(id) else {
            continue;
        };
        let text = match item.summary.kind {
            ClipKind::Text | ClipKind::RichText | ClipKind::Files => {
                match clips.load_write_batch(id, true, None).map(|b| b.primary) {
                    Ok(ClipboardPayload::Text { plain }) => plain,
                    _ => item.full_text,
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::sync::Arc;

    use cbx_domain::{AppConfig, CapturedClipboardEvent, CapturedNativeFormat, FilterTab, OsKind};
    use cbx_storage::BlobStore;
    use image::{ImageFormat, Rgba, RgbaImage};

    use super::*;
    use crate::cold_query::query_summaries;
    use cbx_content::text_hygiene::sanitize_preview_text;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn make_test_store(label: &str) -> Result<(PathBuf, HistoryStore), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!(
            "cbx_clip_ops_unit_{label}_{}_{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&dir)?;
        let blobs = BlobStore::new(dir.join("blobs"))?;
        let store = HistoryStore::open(&dir.join("history.db"), Arc::new(blobs))?;
        Ok((dir, store))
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

        let (dir, store) = make_test_store("sanitize_preserve")?;
        let cfg = AppConfig::default();
        let id = ingest_event(
            &store,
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
        let item = store.clips().get_item(id)?;
        assert_eq!(item.summary.preview_text, "Alphaexe.txtiso Beta");
        assert_eq!(
            store.clips().load_write_batch(id, false, None)?.primary,
            ClipboardPayload::Text {
                plain: dirty.to_owned()
            }
        );

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn build_text_record_persists_clean_preview_for_display_time_redaction() -> TestResult {
        let (dir, store) = make_test_store("clean_preview_display_redaction")?;
        let secret = "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz1234567890";

        let created_id = create_text_item(&store, secret, "", None)?;
        let created = store.clips().get_item(created_id)?;
        assert_eq!(created.summary.preview_text, secret);
        assert_eq!(
            store
                .clips()
                .load_write_batch(created_id, false, None)?
                .primary,
            ClipboardPayload::Text {
                plain: secret.to_owned()
            }
        );
        assert!(!created.summary.meta_json.contains("masked_preview"));
        let redacted = cbx_content::redact_preview_text(&created.summary.preview_text)
            .ok_or("display-time redactor must mask persisted secret summary")?;
        assert!(redacted.masked_text.contains("••••"));
        assert!(!redacted.masked_text.contains("IjKlMn"));

        let plain_id = create_text_item(&store, "ordinary note", "", None)?;
        let updated_secret = "sk-ant-api03-AbCdEf1234567890XyZ98765432";
        let updated_id = update_item_text(&store, plain_id, updated_secret)?;
        let updated = store.clips().get_item(updated_id)?;
        assert_eq!(updated.summary.preview_text, updated_secret);

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn duplicate_capture_respects_use_order_for_text_and_images() -> TestResult {
        let (dir, store) = make_test_store("duplicate_order")?;
        let mut cfg = AppConfig::default();
        for (expected_top, payload) in [
            (
                30000,
                ClipboardPayload::Text {
                    plain: "older".to_owned(),
                },
            ),
            (
                30001,
                ClipboardPayload::Image {
                    png_bytes: make_png(32, 24)?,
                    width: 32,
                    height: 24,
                },
            ),
            (
                30002,
                ClipboardPayload::Text {
                    plain: "another older item".to_owned(),
                },
            ),
        ] {
            let event = |captured_at_ms| CapturedClipboardEvent {
                payload: payload.clone(),
                native_formats: Vec::new(),
                source_app_name: None,
                source_app_id: None,
                source_window_title: None,
                captured_at_ms,
            };
            cfg.portable.move_to_top_on_use = false;
            let id = ingest_event(&store, event(1000), &cfg)?.ok_or("missing original")?;
            assert_eq!(ingest_event(&store, event(20000), &cfg)?, Some(id));
            let retained = store.clips().get_item(id)?.summary;
            assert_eq!((retained.updated_at_ms, retained.use_count), (1000, 2));
            cfg.portable.move_to_top_on_use = true;
            assert_eq!(ingest_event(&store, event(30000), &cfg)?, Some(id));
            let promoted = store.clips().get_item(id)?.summary;
            assert_eq!(
                (promoted.updated_at_ms, promoted.use_count),
                (expected_top, 3)
            );
        }
        drop(store);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn duplicate_image_ingest_hits_fast_path_without_regenerating_thumbnail() -> TestResult {
        let (dir, store) = make_test_store("dup_img_fastpath")?;
        let cfg = AppConfig::default();
        let png = make_png(32, 24)?;

        let id1 = ingest_event(
            &store,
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

        let first_item = store.clips().get_item(id1)?;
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

        let id2 = ingest_event(
            &store,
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
        assert!(!thumb_path.exists());
        let second_item = store.clips().get_item(id2)?;
        assert_eq!(second_item.summary.use_count, 2);
        assert_eq!(second_item.summary.updated_at_ms, 20_000);

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn large_text_richtext_and_native_formats_stage_to_blobs_and_roundtrip_losslessly() -> TestResult
    {
        let (dir, store) = make_test_store("large_64k_lossless")?;
        let cfg = AppConfig::default();

        let mut huge_text = "剪".repeat(25_000);
        huge_text.push_str("::TAIL_SENTINEL_TEXT_END");
        let small_native = vec![0x42u8; 512];
        let large_native = vec![0x7Eu8; 90 * 1024];

        let text_id = ingest_event(
            &store,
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

        let stored_text = store.clips().get_item(text_id)?;
        assert!(stored_text.full_text.len() <= SEARCH_TEXT_INDEX_LIMIT_BYTES);
        assert!(stored_text.primary_blob_ref().is_some());
        assert!(stored_text.summary.has_native_formats);
        assert_eq!(stored_text.formats.len(), 3);

        let batch = store
            .clips()
            .load_write_batch(text_id, false, Some(OsKind::Windows))?;
        assert_eq!(
            batch.primary,
            ClipboardPayload::Text {
                plain: huge_text.clone()
            }
        );
        assert_eq!(batch.native_formats[0].bytes, small_native);
        assert_eq!(batch.native_formats[1].bytes, large_native);
        assert_eq!(
            store.clips().load_write_batch(text_id, true, None)?.primary,
            ClipboardPayload::Text { plain: huge_text }
        );

        let mut huge_rich_plain = "富".repeat(25_000);
        huge_rich_plain.push_str("::TAIL_SENTINEL_RICH_END");
        let rich_id = ingest_event(
            &store,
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

        assert_eq!(
            store.clips().load_write_batch(rich_id, true, None)?.primary,
            ClipboardPayload::Text {
                plain: huge_rich_plain
            }
        );

        let summaries = query_summaries(&store, FilterTab::All, None, "", true, 10)?;
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].id, rich_id);
        assert_eq!(summaries[1].id, text_id);

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn capture_and_restore_deleted_item_preserves_metadata_group_pins_and_blobs() -> TestResult {
        let (dir, store) = make_test_store("undo_restore_lossless")?;
        let cfg = AppConfig::default();

        let gid = store.taxonomy().create_group("Work", 5_000)?;
        let huge_text = "Undo lossless blob ".repeat(5_000);
        assert!(huge_text.len() > INLINE_TEXT_LIMIT_BYTES);

        let orig_id = ingest_event(
            &store,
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
        store.clips().update_alias(orig_id, "Important Note")?;
        store.taxonomy().assign_group(orig_id, Some(gid))?;
        store.clips().toggle_favorite(orig_id)?;
        store.clips().pin_item(orig_id)?;
        store.taxonomy().add_item_tag(orig_id, "undo-tag", 5_100)?;
        store
            .clips()
            .set_derived_text(orig_id, Some("derived-override"), 5_200)?;

        let snapshot = capture_item_for_undo(&store, orig_id, 16 * 1024 * 1024)?
            .ok_or("expected lossless undo snapshot within byte budget")?;
        assert!(!snapshot.format_blobs.is_empty());
        store.clips().delete_item(orig_id)?;
        assert!(store.clips().get_item(orig_id).is_err());

        let restored_id =
            restore_deleted_item(&store, &snapshot)?.ok_or("expected restored clip id")?;
        let restored = store.clips().get_item(restored_id)?;
        assert_eq!(restored.summary.alias, "Important Note");
        assert_eq!(restored.summary.group_id, Some(gid));
        assert!(restored.summary.is_favorite);
        assert!(restored.summary.is_top_pinned());
        assert_eq!(restored.summary.tags, vec!["undo-tag".to_owned()]);
        assert_eq!(
            restored.summary.derived_text.as_deref(),
            Some("derived-override")
        );
        store.clips().set_derived_text(restored_id, None, 5_300)?;
        assert_eq!(
            store
                .clips()
                .load_write_batch(restored_id, true, None)?
                .primary,
            ClipboardPayload::Text { plain: huge_text }
        );

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn html_only_rich_text_event_backfills_preview_search_and_plain_paste() -> TestResult {
        let (dir, store) = make_test_store("html_only_backfill")?;
        let cfg = AppConfig::default();

        let id = ingest_event(
            &store,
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

        let item = store.clips().get_item(id)?;
        assert_eq!(item.summary.preview_text, "飞书文档 纯 HTML 片段");
        let hits = query_summaries(&store, FilterTab::All, None, "feishuwen", false, 10)?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, id);
        assert_eq!(
            store.clips().load_write_batch(id, true, None)?.primary,
            ClipboardPayload::Text {
                plain: "飞书文档 纯 HTML 片段".to_owned()
            }
        );

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn counterexample_create_text_item_rolls_back_when_group_is_missing() -> TestResult {
        let (dir, store) = make_test_store("create_text_atomic_group_rollback")?;
        let missing_group = GroupId(999_999);
        let err = create_text_item(
            &store,
            "should never persist",
            "my alias",
            Some(missing_group),
        )
        .expect_err("missing group must fail text creation atomically");
        assert!(err.to_string().contains("group"));
        assert_eq!(
            store.clips().total_count()?,
            0,
            "failed group assignment must roll back clip row insertion"
        );

        let valid_group = store.taxonomy().create_group("Engineering", 6_000)?;
        let created_id = create_text_item(
            &store,
            "atomic note with alias and group",
            "Design Doc",
            Some(valid_group),
        )?;
        let saved = store.clips().get_item(created_id)?;
        assert_eq!(saved.summary.alias, "Design Doc");
        assert_eq!(saved.summary.group_id, Some(valid_group));

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn counterexample_undo_skips_oversized_blobs_and_rejects_dangling_blob_restore() -> TestResult {
        let (dir, store) = make_test_store("undo_oversized_blob_integrity")?;
        let cfg = AppConfig::default();
        let huge_text = "Large blob payload ".repeat(6_000);
        assert!(huge_text.len() > INLINE_TEXT_LIMIT_BYTES);

        let orig_id = ingest_event(
            &store,
            CapturedClipboardEvent {
                payload: ClipboardPayload::Text {
                    plain: huge_text.clone(),
                },
                native_formats: Vec::new(),
                source_app_name: Some("Notes".to_owned()),
                source_app_id: None,
                source_window_title: None,
                captured_at_ms: 9_000,
            },
            &cfg,
        )?
        .ok_or("expected ingested clip")?;

        // 1. Tight budget smaller than the format blob must omit the item instead of creating an
        //    incomplete undo snapshot.
        let skipped = capture_item_for_undo(&store, orig_id, 1024)?;
        assert!(
            skipped.is_none(),
            "oversized blob must not produce a partial undo snapshot"
        );
        let batch_skipped = capture_items_for_undo_bounded(
            &store,
            &[orig_id],
            UndoCaptureBudget {
                max_items: 10,
                max_single_blob_bytes: 1024,
                max_total_blob_bytes: 2048,
            },
        );
        assert!(batch_skipped.is_empty());

        // 2. Capture full snapshot, delete item (GC removes blob), strip blob bytes to simulate a
        //    corrupted/incomplete snapshot, and verify restore refuses to write dangling refs.
        let mut corrupt_snap = capture_item_for_undo(&store, orig_id, 16 * 1024 * 1024)?
            .ok_or("expected valid undo snapshot")?;
        store.clips().delete_item(orig_id)?;
        corrupt_snap.format_blobs.clear();
        let restore_err = restore_deleted_item(&store, &corrupt_snap)
            .expect_err("restore must reject snapshots whose referenced blobs are missing");
        assert!(restore_err.to_string().contains("missing"));
        assert_eq!(store.clips().total_count()?, 0);

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }
}
