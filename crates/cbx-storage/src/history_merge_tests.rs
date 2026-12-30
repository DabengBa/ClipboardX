use crate::history_repo::HistoryStore;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cbx_domain::{
    BlobStorePort, CANONICAL_MIME_TEXT_HTML, CANONICAL_MIME_TEXT_RTF, ClipboardPayload, OsKind,
    SmartSubtype,
};
use proptest::collection::vec as prop_vec;
use proptest::prelude::any;
use proptest::test_runner::{Config, TestCaseError, TestRunner};

use super::*;
use crate::crypto::{BlobStore, sha256_hex};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!(
            "cbx_hist_merge_{label}_{}_{}",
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

fn make_plain_rec(plain: &str, app: Option<&str>, ts: i64) -> NewClipRecord {
    NewClipRecord {
        content_hash: sha256_hex(plain.as_bytes()),
        kind: ClipKind::Text,
        subtype: SmartSubtype::Code,
        detected_lang: Some("rust".to_owned()),
        preview_text: plain.trim().to_owned(),
        search_text: plain.to_owned(),
        pinyin_index: String::new(),
        thumb_ref: None,
        meta_json: json!({ "chars": plain.chars().count() }).to_string(),
        source_app_name: app.map(str::to_owned),
        source_app_id: None,
        byte_size: plain.len() as u64,
        timestamp_ms: ts,
        formats: vec![NewFormatRecord::canonical_inline(
            CANONICAL_MIME_TEXT_PLAIN,
            plain.as_bytes().to_vec(),
        )],
    }
}

fn make_rich_rec(
    plain: &str,
    html: Option<&str>,
    rtf: Option<&str>,
    native: Vec<NewFormatRecord>,
    app: Option<&str>,
    ts: i64,
) -> NewClipRecord {
    let serialized = json!({ "plain": plain, "html": html, "rtf": rtf }).to_string();
    let mut formats = vec![NewFormatRecord::canonical_inline(
        CANONICAL_MIME_TEXT_PLAIN,
        plain.as_bytes().to_vec(),
    )];
    if let Some(h) = html {
        formats.push(NewFormatRecord::canonical_inline(
            CANONICAL_MIME_TEXT_HTML,
            h.as_bytes().to_vec(),
        ));
    }
    if let Some(r) = rtf {
        formats.push(NewFormatRecord::canonical_inline(
            CANONICAL_MIME_TEXT_RTF,
            r.as_bytes().to_vec(),
        ));
    }
    formats.extend(native);

    NewClipRecord {
        content_hash: sha256_hex(serialized.as_bytes()),
        kind: ClipKind::RichText,
        subtype: SmartSubtype::Code,
        detected_lang: Some("rust".to_owned()),
        preview_text: plain.trim().to_owned(),
        search_text: plain.to_owned(),
        pinyin_index: String::new(),
        thumb_ref: None,
        meta_json: json!({ "has_html": html.is_some(), "has_rtf": rtf.is_some() }).to_string(),
        source_app_name: app.map(str::to_owned),
        source_app_id: None,
        byte_size: serialized.len() as u64,
        timestamp_ms: ts,
        formats,
    }
}

#[test]
fn checked_write_batch_rejects_edits_without_changing_sort_order_or_original_hash() -> TestResult {
    let dir = TempDirGuard::new("checked_write_batch")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;
    let clips = store.clips();
    let original = make_plain_rec("original", Some("Notes"), 1000);
    let id = clips
        .ingest_record(
            &original,
            Some("original"),
            SAME_PLAIN_MERGE_WINDOW_MS,
            false,
        )?
        .id;
    let before = clips.get_item(id)?.summary;
    let old = cbx_domain::ClipVersionFingerprint::from_summary(&before);
    assert!(
        clips
            .load_versioned_write_batch(&old, false, None)?
            .is_some()
    );
    clips.set_derived_text(id, Some("replacement"), 2000)?;
    let after = clips.get_item(id)?.summary;
    assert_eq!(before.updated_at_ms, after.updated_at_ms);
    assert_eq!(before.content_hash, after.content_hash);
    assert!(!old.matches_summary(&after));
    let current = cbx_domain::ClipVersionFingerprint::from_summary(&after);
    assert!(!format!("{current:?}").contains("replacement"));
    for plain in [false, true] {
        assert!(
            clips
                .load_versioned_write_batch(&old, plain, None)?
                .is_none()
        );
        let batch = clips
            .load_versioned_write_batch(&current, plain, None)?
            .ok_or("missing batch")?;
        assert_eq!(
            batch.primary,
            cbx_domain::ClipboardPayload::Text {
                plain: "replacement".into()
            }
        );
        assert!(batch.native_formats.is_empty());
    }
    assert!(clips.record_paste_usage(id, None, 2500, true)?);
    assert_ne!(
        after.updated_at_ms,
        clips.get_item(id)?.summary.updated_at_ms
    );
    assert!(
        clips
            .load_versioned_write_batch(&current, false, None)?
            .is_some()
    );
    clips.set_derived_text(id, None, 3000)?;
    assert!(
        clips
            .load_versioned_write_batch(&current, false, None)?
            .is_none()
    );
    Ok(())
}

#[test]
fn disabled_promotion_preserves_order_across_format_upgrade_and_clipboard_reversion() -> TestResult
{
    let dir = TempDirGuard::new("keep_capture_order")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;
    let clips = store.clips();
    let text = "Folder name";
    let initial = make_plain_rec(text, Some("Explorer"), 1000);
    let id = clips
        .ingest_record(&initial, Some(text), SAME_PLAIN_MERGE_WINDOW_MS, false)?
        .id;
    let rich = make_rich_rec(
        text,
        Some("<b>Folder name</b>"),
        None,
        Vec::new(),
        Some("Explorer"),
        1050,
    );
    assert_eq!(
        clips
            .ingest_record(&rich, Some(text), SAME_PLAIN_MERGE_WINDOW_MS, false)?
            .id,
        id
    );
    let merged = clips.get_item(id)?;
    assert_eq!(merged.summary.kind, ClipKind::RichText);
    assert_eq!(merged.summary.updated_at_ms, 1000);
    let restored = make_plain_rec(text, Some("Explorer"), 1300);
    assert!(clips.try_merge_into_active_item_by_exact_plain(id, text, &restored, false)?);
    assert_eq!(clips.get_item(id)?.summary.updated_at_ms, 1000);
    assert!(clips.try_merge_into_active_item_by_exact_plain(id, text, &restored, true)?);
    assert_eq!(clips.get_item(id)?.summary.updated_at_ms, 1300);
    Ok(())
}

#[test]
fn counterexample_progressive_text_to_richtext_preserves_all_user_attributes_and_whitespace()
-> TestResult {
    let dir = TempDirGuard::new("upgrade_preserve_attrs")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

    let indented_code = "    fn compute() -> i32 {\n        42\n    }\n";
    let mut step1 = make_plain_rec(indented_code, Some("Code.exe"), 1_000);
    step1.formats.push(NewFormatRecord::native_inline(
        OsKind::Windows,
        "Editor.SyntaxTokens",
        vec![0x11, 0x22],
    ));

    let out1 = store.clips().ingest_record(
        &step1,
        Some(indented_code),
        SAME_PLAIN_MERGE_WINDOW_MS,
        true,
    )?;
    assert!(out1.was_newly_created);
    let id = out1.id;

    // Attach every user-managed attribute before step 2 arrives.
    let gid = store.taxonomy().create_group("Snippets", 1_010)?;
    store.clips().toggle_favorite(id)?;
    let pin_slot = store.clips().pin_item(id)?;
    store.taxonomy().assign_group(id, Some(gid))?;
    store.clips().update_alias(id, "core helper")?;
    store.clips().update_ocr_text(id, "ocr-marker")?;
    store
        .clips()
        .set_derived_text(id, Some("derived-override"), 1_020)?;
    store.taxonomy().add_item_tag(id, "rust", 1_025)?;
    store.taxonomy().add_item_tag(id, "critical", 1_026)?;

    let oplog_before = store.sync_oplog().list_sync_oplog_since(0, 100)?.len();

    // Step 2 arrives 80ms after step 1 from case-differing same app (`code.exe`) with HTML + Biff12.
    let step2 = make_rich_rec(
        indented_code,
        Some("<pre><code>    fn compute() -&gt; i32</code></pre>"),
        Some("{\\rtf1\\ansi fn compute}"),
        vec![NewFormatRecord::native_inline(
            OsKind::Windows,
            "ClipboardX.Biff12",
            vec![0xB1, 0xFF],
        )],
        Some("code.exe"),
        1_080,
    );
    let out2 = store.clips().ingest_record(
        &step2,
        Some(indented_code),
        SAME_PLAIN_MERGE_WINDOW_MS,
        true,
    )?;
    assert_eq!(out2.id, id);
    assert!(!out2.was_newly_created);
    assert_eq!(store.clips().total_count()?, 1);

    let merged = store.clips().get_item(id)?;
    assert_eq!(merged.summary.kind, ClipKind::RichText);
    assert!(merged.summary.is_favorite);
    assert_eq!(merged.summary.pin_order, Some(pin_slot));
    assert_eq!(merged.summary.group_id, Some(gid));
    assert_eq!(merged.summary.alias, "core helper");
    assert_eq!(merged.summary.ocr_text, "ocr-marker");
    assert_eq!(
        merged.summary.derived_text.as_deref(),
        Some("derived-override")
    );
    assert_eq!(
        merged.summary.tags,
        vec!["critical".to_owned(), "rust".to_owned()]
    );
    assert_eq!(merged.summary.updated_at_ms, 1_080);

    // Clear `derived_text` so `load_write_batch` reconstructs the underlying merged RichText + NativeRaw.
    store.clips().set_derived_text(id, None, 1_090)?;
    let batch = store
        .clips()
        .load_write_batch(id, false, Some(OsKind::Windows))?;
    assert_eq!(
        batch.primary,
        ClipboardPayload::RichText {
            plain: indented_code.to_owned(),
            html: Some("<pre><code>    fn compute() -&gt; i32</code></pre>".to_owned()),
            rtf: Some("{\\rtf1\\ansi fn compute}".to_owned()),
        }
    );
    assert_eq!(batch.native_formats.len(), 2);

    let oplogs = store.sync_oplog().list_sync_oplog_since(0, 100)?;
    assert!(oplogs.len() > oplog_before);

    Ok(())
}

#[test]
fn counterexample_richtext_followed_by_same_plain_text_never_downgrades_and_respects_boundaries()
-> TestResult {
    let dir = TempDirGuard::new("no_downgrade_and_boundaries")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

    let raw_plain = "  SELECT * FROM items;  ";
    let rich_first = make_rich_rec(
        raw_plain,
        Some("<b>SELECT * FROM items;</b>"),
        None,
        Vec::new(),
        Some("Browser"),
        2_000,
    );
    let out1 = store.clips().ingest_record(
        &rich_first,
        Some(raw_plain),
        SAME_PLAIN_MERGE_WINDOW_MS,
        true,
    )?;
    assert!(out1.was_newly_created);

    // 1. Follow-up plain `Text` with `None` source app within 120ms must NOT downgrade `RichText`.
    let mut plain_second = make_plain_rec(raw_plain, None, 2_120);
    plain_second.formats.push(NewFormatRecord::native_inline(
        OsKind::Windows,
        "Custom.Extra",
        vec![0x77],
    ));
    let out2 = store.clips().ingest_record(
        &plain_second,
        Some(raw_plain),
        SAME_PLAIN_MERGE_WINDOW_MS,
        true,
    )?;
    assert_eq!(out2.id, out1.id);
    assert!(!out2.was_newly_created);

    // 2. Follow-up `RichText` adding RTF within 200ms merges RTF alongside existing HTML.
    let rtf_third = make_rich_rec(
        raw_plain,
        None,
        Some("{\\rtf1 SELECT}"),
        Vec::new(),
        Some("browser"),
        2_200,
    );
    let out3 = store.clips().ingest_record(
        &rtf_third,
        Some(raw_plain),
        SAME_PLAIN_MERGE_WINDOW_MS,
        true,
    )?;
    assert_eq!(out3.id, out1.id);
    assert!(!out3.was_newly_created);

    let item = store.clips().get_item(out1.id)?;
    assert_eq!(item.summary.kind, ClipKind::RichText);
    let batch = store
        .clips()
        .load_write_batch(out1.id, false, Some(OsKind::Windows))?;
    assert_eq!(
        batch.primary,
        ClipboardPayload::RichText {
            plain: raw_plain.to_owned(),
            html: Some("<b>SELECT * FROM items;</b>".to_owned()),
            rtf: Some("{\\rtf1 SELECT}".to_owned()),
        }
    );
    assert_eq!(batch.native_formats.len(), 1);

    // 3. Trimmed variant (`"SELECT * FROM items;"`) differs in whitespace and MUST NOT merge!
    let trimmed_plain = raw_plain.trim();
    let trimmed_rec = make_plain_rec(trimmed_plain, Some("Browser"), 2_250);
    let out_trimmed = store.clips().ingest_record(
        &trimmed_rec,
        Some(trimmed_plain),
        SAME_PLAIN_MERGE_WINDOW_MS,
        true,
    )?;
    assert!(out_trimmed.was_newly_created);
    assert_ne!(out_trimmed.id, out1.id);

    // 4. Different source app (`"Terminal"` vs `"Browser"`) MUST NOT merge!
    let diff_app_plain = "unique-cross-app-line";
    let app_a = store.clips().ingest_record(
        &make_plain_rec(diff_app_plain, Some("Browser"), 3_000),
        Some(diff_app_plain),
        SAME_PLAIN_MERGE_WINDOW_MS,
        true,
    )?;
    let app_b = store.clips().ingest_record(
        &make_rich_rec(
            diff_app_plain,
            Some("<i>x</i>"),
            None,
            Vec::new(),
            Some("Terminal"),
            3_050,
        ),
        Some(diff_app_plain),
        SAME_PLAIN_MERGE_WINDOW_MS,
        true,
    )?;
    assert!(app_b.was_newly_created);
    assert_ne!(app_a.id, app_b.id);

    // 5. Capture outside 650ms window (`3_050 + 651 = 3_701`) MUST NOT merge into `app_b`!
    let late_plain = "window-expiry-line";
    let early = store.clips().ingest_record(
        &make_plain_rec(late_plain, Some("Editor"), 4_000),
        Some(late_plain),
        SAME_PLAIN_MERGE_WINDOW_MS,
        true,
    )?;
    let expired = store.clips().ingest_record(
        &make_rich_rec(
            late_plain,
            Some("<em>late</em>"),
            None,
            Vec::new(),
            Some("Editor"),
            4_651,
        ),
        Some(late_plain),
        SAME_PLAIN_MERGE_WINDOW_MS,
        true,
    )?;
    assert!(expired.was_newly_created);
    assert_ne!(early.id, expired.id);

    Ok(())
}

#[test]
fn proptest_progressive_plain_merge_never_clobbers_user_metadata_or_downgrades_richtext()
-> TestResult {
    let mut cfg = Config::with_cases(32);
    cfg.failure_persistence = None;
    let mut runner = TestRunner::new(cfg);

    // Tuple: (order_mode, lead_spaces, trail_spaces, delta_ms_raw, attr_mask, app_mode)
    let strategy = prop_vec(
        (any::<u8>(), 0u8..5, 0u8..5, 0u16..900, any::<u8>(), 0u8..4),
        8..20,
    );

    runner
        .run(&strategy, |cases| {
            let dir = TempDirGuard::new("prop_merge")
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let blobs: Arc<dyn BlobStorePort> = Arc::new(
                BlobStore::new(dir.path().join("blobs"))
                    .map_err(|e| TestCaseError::fail(e.to_string()))?,
            );
            let store = HistoryStore::open(&dir.path().join("history.db"), blobs)
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let gid = store.taxonomy().create_group("PropGroup", 100)
                .map_err(|e| TestCaseError::fail(e.to_string()))?;

            let mut clock = 10_000i64;
            for (idx, (order_mode, lead_sp, trail_sp, delta_raw, attr_mask, app_mode)) in
                cases.into_iter().enumerate()
            {
                clock += 2_000;
                let plain = format!(
                    "{}payload_body_{idx}{}",
                    " ".repeat(usize::from(lead_sp)),
                    "\t".repeat(usize::from(trail_sp))
                );
                let (app1, app2) = match app_mode {
                    0 => (Some("VSCode"), Some("vscode")),
                    1 => (Some("VSCode"), None),
                    2 => (None, Some("VSCode")),
                    _ => (Some("VSCode"), Some("Alacritty")),
                };

                let first_is_text = order_mode.is_multiple_of(2);
                let rec1 = if first_is_text {
                    make_plain_rec(&plain, app1, clock)
                } else {
                    make_rich_rec(&plain, Some("<b>rich</b>"), None, Vec::new(), app1, clock)
                };

                let out1 = store.clips().ingest_record(&rec1, Some(&plain), SAME_PLAIN_MERGE_WINDOW_MS, true)
                    .map_err(|e| TestCaseError::fail(e.to_string()))?;
                let id1 = out1.id;

                let want_fav = (attr_mask & 1) != 0;
                let want_top_pin = (attr_mask & 2) != 0;
                let want_group = (attr_mask & 4) != 0;
                let want_alias = (attr_mask & 8) != 0;
                let want_derived = (attr_mask & 16) != 0;
                let want_tag = (attr_mask & 32) != 0;

                if want_fav {
                    store.clips().toggle_favorite(id1)
                        .map_err(|e| TestCaseError::fail(e.to_string()))?;
                }
                if want_top_pin {
                    store.clips().pin_item(id1)
                        .map_err(|e| TestCaseError::fail(e.to_string()))?;
                }
                if want_group {
                    store.taxonomy().assign_group(id1, Some(gid))
                        .map_err(|e| TestCaseError::fail(e.to_string()))?;
                }
                if want_alias {
                    store.clips().update_alias(id1, "prop-alias")
                        .map_err(|e| TestCaseError::fail(e.to_string()))?;
                }
                if want_derived {
                    store.clips().set_derived_text(id1, Some("prop-derived"), clock + 1)
                        .map_err(|e| TestCaseError::fail(e.to_string()))?;
                }
                if want_tag {
                    store.taxonomy().add_item_tag(id1, "prop-tag", clock + 2)
                        .map_err(|e| TestCaseError::fail(e.to_string()))?;
                }

                let delta = i64::from(delta_raw);
                let ts2 = clock + delta;
                let rec2 = if first_is_text {
                    make_rich_rec(&plain, Some("<b>rich</b>"), None, Vec::new(), app2, ts2)
                } else {
                    make_plain_rec(&plain, app2, ts2)
                };

                let out2 = store.clips().ingest_record(&rec2, Some(&plain), SAME_PLAIN_MERGE_WINDOW_MS, true)
                    .map_err(|e| TestCaseError::fail(e.to_string()))?;

                let should_merge =
                    delta <= SAME_PLAIN_MERGE_WINDOW_MS && source_apps_compatible(app1, app2);
                if should_merge {
                    if out2.id != id1 || out2.was_newly_created {
                        return Err(TestCaseError::fail(format!(
                            "expected merge into {id1:?} at delta={delta}ms, got {out2:?}"
                        )));
                    }
                } else if out2.id == id1 || !out2.was_newly_created {
                    return Err(TestCaseError::fail(format!(
                        "expected distinct item at delta={delta}ms apps=({app1:?},{app2:?}), got {out2:?}"
                    )));
                }

                let after = store.clips().get_item(id1)
                    .map_err(|e| TestCaseError::fail(e.to_string()))?;
                if should_merge && after.summary.kind != ClipKind::RichText {
                    return Err(TestCaseError::fail(
                        "merged item must be RichText without ever downgrading to Text"
                            .to_owned(),
                    ));
                }
                if after.summary.is_favorite != want_fav
                    || after.summary.pin_order.is_some() != want_top_pin
                    || after.summary.group_id != want_group.then_some(gid)
                    || after.summary.alias != (if want_alias { "prop-alias" } else { "" })
                    || after.summary.derived_text.as_deref()
                        != want_derived.then_some("prop-derived")
                    || after.summary.tags
                        != (if want_tag {
                            vec!["prop-tag".to_owned()]
                        } else {
                            Vec::new()
                        })
                {
                    return Err(TestCaseError::fail(format!(
                        "user metadata clobbered on {id1:?}: summary={:?}",
                        after.summary
                    )));
                }
            }
            Ok(())
        })
        .map_err(|e| std::io::Error::other(e.to_string()))?;

    Ok(())
}

#[test]
fn counterexample_dedup_refreshes_source_window_title_without_losing_existing_meta() -> TestResult {
    let dir = TempDirGuard::new("dedup_source_title")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

    let mut rec1 = make_plain_rec("shared snippet", Some("Chrome"), 1_000);
    rec1.meta_json = json!({
        "chars": 14,
        "lines": 1,
        META_KEY_SOURCE_WINDOW_TITLE: "Page A"
    })
    .to_string();
    let out1 = store.clips().ingest_record(
        &rec1,
        Some("shared snippet"),
        SAME_PLAIN_MERGE_WINDOW_MS,
        true,
    )?;

    // Re-copying the exact same snippet from Page B refreshes `source_window_title` while
    // keeping `chars` and `lines` intact.
    let mut rec2 = make_plain_rec("shared snippet", Some("Chrome"), 5_000);
    rec2.meta_json = json!({
        "chars": 14,
        "lines": 1,
        META_KEY_SOURCE_WINDOW_TITLE: "Page B"
    })
    .to_string();
    let out2 = store.clips().ingest_record(
        &rec2,
        Some("shared snippet"),
        SAME_PLAIN_MERGE_WINDOW_MS,
        true,
    )?;
    assert_eq!(out2.id, out1.id);
    assert!(!out2.was_newly_created);

    let item_after_b = store.clips().get_item(out1.id)?;
    let meta_b: Value = serde_json::from_str(&item_after_b.summary.meta_json)?;
    assert_eq!(meta_b[META_KEY_SOURCE_WINDOW_TITLE], "Page B");
    assert_eq!(meta_b["chars"], 14);
    assert_eq!(meta_b["lines"], 1);

    // Re-copying from an environment without window title (e.g. Wayland) keeps Page B intact.
    let mut rec3 = make_plain_rec("shared snippet", Some("Chrome"), 9_000);
    rec3.meta_json = json!({ "chars": 14, "lines": 1 }).to_string();
    let out3 = store.clips().ingest_record(
        &rec3,
        Some("shared snippet"),
        SAME_PLAIN_MERGE_WINDOW_MS,
        true,
    )?;
    assert_eq!(out3.id, out1.id);
    let item_after_c = store.clips().get_item(out1.id)?;
    let meta_c: Value = serde_json::from_str(&item_after_c.summary.meta_json)?;
    assert_eq!(meta_c[META_KEY_SOURCE_WINDOW_TITLE], "Page B");
    Ok(())
}
