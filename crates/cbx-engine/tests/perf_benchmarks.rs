//! Reproducible hot-path performance benchmarks covering `HotIndex` empty/common/rare search
//! latency on 5,000-entry datasets, lock-free `ArcSwap<AppConfig>` read throughput, and
//! `CoreEngine` background ingestion latency.

mod common;
use common::TempDirGuard;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use arc_swap::ArcSwap;
use cbx_engine::hot_index::HotIndex;
use cbx_engine::search::SearchContext;
use cbx_model::{AppConfig, ClipItemId, ClipKind, ClipSummary, FilterTab, SmartSubtype};
use cbx_storage::SearchCandidate;

fn build_large_hot_index(count: usize) -> HotIndex {
    let mut cands = Vec::with_capacity(count);
    for i in 0..count {
        let id = (i + 1) as i64;
        let is_http = i % 3 == 0;
        let text = if i == count - 7 {
            "quarterly-invoice982-settlement-report https://billing.internal/982".to_owned()
        } else if is_http {
            format!(
                "https://api.service.example.com/v2/items/{i}?return=json&token=alpha_{} some longer body text simulating real clipboard code or logs line {}",
                i % 97,
                i
            )
        } else {
            format!(
                "fn process_record_{i}(value: usize) -> usize {{ let next = value + {}; return next; }}",
                i % 31
            )
        };
        let preview = text.chars().take(120).collect::<String>();
        cands.push(SearchCandidate {
            summary: ClipSummary {
                id: ClipItemId(id),
                sync_uuid: format!("uuid-{id}"),
                content_hash: format!("hash-{id}"),
                kind: ClipKind::Text,
                subtype: if is_http {
                    SmartSubtype::Url
                } else {
                    SmartSubtype::Code
                },
                detected_lang: Some("rust".to_owned()),
                preview_text: preview,
                alias: if i % 25 == 0 {
                    format!("snippet-{i}")
                } else {
                    String::new()
                },
                ocr_text: String::new(),
                derived_text: None,
                thumb_ref: None,
                source_app_name: Some(if i % 2 == 0 {
                    "VSCode".to_owned()
                } else {
                    "Chrome".to_owned()
                }),
                is_pinned: i % 50 == 0,
                pin_order: (i < 5).then_some((i + 1) as i64),
                group_id: None,
                tags: if i % 10 == 0 {
                    vec!["work".to_owned(), "rust".to_owned()]
                } else {
                    Vec::new()
                },
                use_count: (i % 12) as u32,
                byte_size: text.len() as u64,
                meta_json: "{}".to_owned(),
                created_at_ms: 1_750_000_000_000 + id * 1_000,
                updated_at_ms: 1_750_000_000_000 + id * 1_000,
                has_native_formats: false,
                match_snippet: None,
            },
            search_text: text,
            pinyin_index: String::new(),
            paste_count: (i % 8) as u32,
            last_pasted_at_ms: Some(1_750_000_000_000 + id * 1_000),
            paste_apps_json: "[\"VSCode\"]".to_owned(),
        });
    }
    HotIndex::from_candidates(cands, count as u64, count)
}

#[test]
fn perf_hot_index_and_config_read_smoke_budget() {
    let hot = build_large_hot_index(5_000);
    let ctx = SearchContext {
        active_app: Some("VSCode"),
        now_ms: 1_750_010_000_000,
    };

    // Warmup
    let _ = hot.query(FilterTab::All, None, "", false, ctx, 200);
    let _ = hot.query(FilterTab::All, None, "http", false, ctx, 50);
    let _ = hot.query(FilterTab::All, None, "invoice982", false, ctx, 50);

    let iters = 20u32;
    let t0 = Instant::now();
    let mut sink = 0usize;
    for _ in 0..iters {
        sink += hot.query(FilterTab::All, None, "", false, ctx, 200).len();
    }
    let empty_us = t0.elapsed().as_micros() / u128::from(iters);

    let t1 = Instant::now();
    for _ in 0..iters {
        sink += hot
            .query(FilterTab::All, None, "http", false, ctx, 50)
            .len();
    }
    let common_us = t1.elapsed().as_micros() / u128::from(iters);

    let t2 = Instant::now();
    for _ in 0..iters {
        sink += hot
            .query(FilterTab::All, None, "invoice982", false, ctx, 50)
            .len();
    }
    let rare_us = t2.elapsed().as_micros() / u128::from(iters);

    let cfg_mutex = Arc::new(Mutex::new(AppConfig::default()));
    let cfg_swap = Arc::new(ArcSwap::from_pointee(AppConfig::default()));
    let cfg_iters = 50_000u32;

    let t3 = Instant::now();
    let mut cfg_sink = 0u64;
    for _ in 0..cfg_iters {
        if let Ok(g) = cfg_mutex.lock() {
            let cloned = g.clone();
            cfg_sink = cfg_sink.wrapping_add(u64::from(cloned.retention.max_items));
        }
    }
    let mutex_clone_ns = t3.elapsed().as_nanos() / u128::from(cfg_iters);

    let t4 = Instant::now();
    for _ in 0..cfg_iters {
        let loaded = cfg_swap.load();
        cfg_sink = cfg_sink.wrapping_add(u64::from(loaded.retention.max_items));
    }
    let arcswap_ns = t4.elapsed().as_nanos() / u128::from(cfg_iters);

    eprintln!(
        "BENCH_5K: empty_query={empty_us}us common_query(http)={common_us}us rare_query(invoice982)={rare_us}us mutex_cfg_clone={mutex_clone_ns}ns arcswap_cfg_load={arcswap_ns}ns sink={sink}/{cfg_sink}"
    );
    assert!(sink > 0);
}

#[test]
fn perf_lazy_hidden_snapshot_materializes_on_wakeup_and_cuts_background_write_overhead()
-> Result<(), Box<dyn std::error::Error>> {
    use cbx_engine::engine::CoreEngine;
    use cbx_engine::service::ClipboardService;
    use cbx_engine::vault_service::VaultService;
    use cbx_model::VaultUnlockPolicy;
    use cbx_storage::{BlobStore, HistoryStore, OsSecretStore, VaultStore};

    let dir = TempDirGuard::new("lazy_bench")?;
    let root = dir.path();
    let blobs = BlobStore::new(root.join("blobs"))?;
    let store = HistoryStore::open(&root.join("history.db"), Arc::new(blobs))?;
    let service = ClipboardService::new(store);
    let vault_store = VaultStore::new(root.join("vault.db"));
    vault_store.set_lock_config(VaultUnlockPolicy::OncePerSession, 15);
    vault_store.init_with_passphrase(b"BenchVaultPass#2026", None)?;
    let vault = VaultService::new(
        vault_store,
        Arc::new(OsSecretStore::local_file_only(root.to_path_buf())),
    );
    let cfg = AppConfig::default();

    let mut engine = CoreEngine::new(service, vault, cfg)?;

    // Seed 300 entries first so snapshot publication work is non-trivial.
    for i in 0..300 {
        engine.create_text_item(&format!("seed-item-{i}"), "", None)?;
    }

    // Measure 40 visible writes (eager snapshot publication each time).
    assert!(engine.set_ui_visible(true).is_ok());
    let t_vis = Instant::now();
    for i in 0..40 {
        engine.create_text_item(&format!("visible-write-{i}"), "", None)?;
    }
    let vis_us_per_write = t_vis.elapsed().as_micros() / 40;

    // Measure 40 hidden background captures (lazy snapshot dirty mark + single wakeup materialization).
    assert!(engine.set_ui_visible(false).is_ok());
    let rev_before = engine.snapshot_handle().load().revision;
    let base_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1_800_000_000_000, |d| d.as_millis() as i64)
        + 10_000;
    let t_hid = Instant::now();
    for i in 0..40 {
        engine.ingest_event(cbx_model::CapturedClipboardEvent {
            payload: cbx_model::ClipboardPayload::Text {
                plain: format!("hidden-write-{i}"),
            },
            native_formats: Vec::new(),
            source_app_name: Some("BenchApp".to_owned()),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: base_ms + i as i64,
        })?;
    }
    let hid_us_per_write = t_hid.elapsed().as_micros() / 40;
    // Snapshot was not needlessly rebuilt while hidden.
    assert_eq!(engine.snapshot_handle().load().revision, rev_before);

    // Waking the panel immediately materializes all 40 hidden writes in one shot.
    let t_wake = Instant::now();
    assert!(engine.set_ui_visible(true).is_ok());
    let wake_us = t_wake.elapsed().as_micros();
    let snap = engine.snapshot_handle().load();
    assert_eq!(snap.total_clip_count, 380);
    assert!(
        snap.clips
            .first()
            .is_some_and(|c| c.preview_text.contains("hidden-write-39"))
    );

    eprintln!(
        "BENCH_LAZY_SNAPSHOT: visible_write={vis_us_per_write}us/op hidden_write={hid_us_per_write}us/op wakeup_materialize={wake_us}us"
    );
    Ok(())
}

/// Setup, allocations for the input fixtures and invariant checks are outside the timer.
#[test]
#[ignore = "release microbenchmark; run alone with --ignored --nocapture"]
fn perf_hot_mutations_and_bulk_eviction() -> Result<(), Box<dyn std::error::Error>> {
    let mut updates = [0u128; 5];
    let mut deletes = updates;
    let mut hydration = updates;
    for i in 0..updates.len() {
        let mut hot = build_large_hot_index(5_000);
        let mut rows = Vec::with_capacity(500);
        for j in 0..500 {
            let id = ClipItemId(1 + j * 7919 % 5000);
            let mut row = hot
                .get_candidate(id)
                .ok_or("missing update fixture")?
                .clone();
            row.summary.updated_at_ms += 10_000_000 + j;
            rows.push(row);
        }
        let start = Instant::now();
        for row in rows {
            hot.upsert(row);
        }
        updates[i] = start.elapsed().as_nanos() / 500;
        hot.validate_invariants()?;

        let mut rows = Vec::with_capacity(25_000);
        for id in 1..=25_000 {
            let mut row = hot
                .get_candidate(ClipItemId(1 + id % 5000))
                .ok_or("missing fixture")?
                .clone();
            row.summary.id = ClipItemId(id);
            rows.push(row);
        }
        let start = Instant::now();
        let hydrated = HotIndex::from_candidates(rows, 25_000, 5_000);
        hydration[i] = start.elapsed().as_micros();
        assert_eq!(hydrated.len(), 5_000);
        hydrated.validate_invariants()?;

        let start = Instant::now();
        for j in 0..500 {
            assert!(hot.remove(ClipItemId(1 + j * 7919 % 5000)));
        }
        deletes[i] = start.elapsed().as_nanos() / 500;
        hot.validate_invariants()?;
    }
    updates.sort_unstable();
    deletes.sort_unstable();
    hydration.sort_unstable();
    eprintln!(
        "BENCH_MUTATIONS: upsert_ns={updates:?} remove_ns={deletes:?} hydrate_us={hydration:?}"
    );
    Ok(())
}
