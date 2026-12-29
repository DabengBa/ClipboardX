#![forbid(unsafe_code)]

//! Deterministic 50,000-item multi-format scale and latency benchmark gate verifying:
//! 1. Fast `< 2,500ms` startup hydration of [`HotIndex`] (`DEFAULT_HOT_INDEX_SOFT_CAP = 5,000`)
//!    over a 50,000-row multi-format SQLite repository (plain text, HTML rich text, source code,
//!    URLs, hex colors, and native raw formats) with 100% retention of early top-pinned,
//!    favorited, grouped, and `#tagged` records across both [`HotIndex`] and `prune_retention`.
//! 2. Five-dimensional search accuracy, latency budgets, and 100% result equivalence between
//!    full-mirror [`HotIndex`] queries, hybrid [`CoreEngine`] queries, and [`cbx_engine::cold_query`]
//!    SQLite cold-storage fallback across keyword + `u64` bitmask pre-filtering, pinyin recall,
//!    subsequence fuzzy matching, bounded `/regex/`, and multi-tag `tag:alpha tag:beta|gamma`
//!    `AND/OR` filtering.

mod common;
#[path = "common/services.rs"]
mod services;
use common::TempDirGuard;
use services::open_services;
use std::time::{Duration, Instant};

use cbx_content::build_pinyin_index;
use cbx_domain::{
    AppConfig, CANONICAL_MIME_TEXT_HTML, CANONICAL_MIME_TEXT_PLAIN, ClipItemId, ClipKind,
    FilterTab, FormatTier, HlcTimestamp, OsKind, RetentionPolicy, SmartSubtype, UuidV7,
};
use cbx_engine::{CoreEngine, DEFAULT_HOT_INDEX_SOFT_CAP, HotIndex, SearchContext};
use cbx_storage::MAX_PENDING_EVICTION_POOL_ITEMS;
use rusqlite::{Connection, TransactionBehavior, params};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const TOTAL_BENCHMARK_ITEMS: i64 = 50_000;
const HYDRATION_BUDGET: Duration = Duration::from_millis(2_500);
const HOT_QUERY_BUDGET: Duration = Duration::from_millis(350);

struct SeedRowSpec {
    kind: ClipKind,
    subtype: SmartSubtype,
    detected_lang: Option<&'static str>,
    preview_text: String,
    search_text: String,
    pinyin_index: String,
    payload_inline: String,
    html_format: Option<String>,
    include_win_native: bool,
}

fn build_seed_row(id: i64) -> SeedRowSpec {
    match id {
        120 | 49_100 => {
            let text = format!("distributed ledger entry {id} quantum_cas_sentinel verified");
            SeedRowSpec {
                kind: ClipKind::Text,
                subtype: SmartSubtype::Plain,
                detected_lang: None,
                preview_text: text.clone(),
                search_text: text.clone(),
                pinyin_index: String::new(),
                payload_inline: text,
                html_format: None,
                include_win_native: false,
            }
        }
        130 => {
            let text = "端到端零延迟直贴架构".to_owned();
            let py = build_pinyin_index(&text);
            SeedRowSpec {
                kind: ClipKind::Text,
                subtype: SmartSubtype::Plain,
                detected_lang: None,
                preview_text: text.clone(),
                search_text: text.clone(),
                pinyin_index: py,
                payload_inline: text,
                html_format: None,
                include_win_native: false,
            }
        }
        49_200 => {
            let text = "跨平台离线剪贴板基准引擎".to_owned();
            let py = build_pinyin_index(&text);
            SeedRowSpec {
                kind: ClipKind::Text,
                subtype: SmartSubtype::Plain,
                detected_lang: None,
                preview_text: text.clone(),
                search_text: text.clone(),
                pinyin_index: py,
                payload_inline: text,
                html_format: None,
                include_win_native: false,
            }
        }
        140 => {
            let text = "zygomorphic_merkle_proof".to_owned();
            SeedRowSpec {
                kind: ClipKind::Text,
                subtype: SmartSubtype::Code,
                detected_lang: Some("rust"),
                preview_text: text.clone(),
                search_text: text.clone(),
                pinyin_index: String::new(),
                payload_inline: text,
                html_format: None,
                include_win_native: false,
            }
        }
        49_300 => {
            let text = "hyperbolic_vector_quantizer".to_owned();
            SeedRowSpec {
                kind: ClipKind::Text,
                subtype: SmartSubtype::Code,
                detected_lang: Some("rust"),
                preview_text: text.clone(),
                search_text: text.clone(),
                pinyin_index: String::new(),
                payload_inline: text,
                html_format: None,
                include_win_native: false,
            }
        }
        150 => {
            let text =
                "fn dispatch_kernel_4826(payload: &[u8]) -> Result<usize, StorageError>".to_owned();
            SeedRowSpec {
                kind: ClipKind::Text,
                subtype: SmartSubtype::Code,
                detected_lang: Some("rust"),
                preview_text: text.clone(),
                search_text: text.clone(),
                pinyin_index: String::new(),
                payload_inline: text,
                html_format: None,
                include_win_native: false,
            }
        }
        49_400 => {
            let text =
                "fn dispatch_kernel_7391(payload: &[u8]) -> Result<usize, StorageError>".to_owned();
            SeedRowSpec {
                kind: ClipKind::Text,
                subtype: SmartSubtype::Code,
                detected_lang: Some("rust"),
                preview_text: text.clone(),
                search_text: text.clone(),
                pinyin_index: String::new(),
                payload_inline: text,
                html_format: None,
                include_win_native: false,
            }
        }
        _ => match id % 5 {
            0 => {
                let text = format!("plain note record #{id} with structured log summary");
                SeedRowSpec {
                    kind: ClipKind::Text,
                    subtype: SmartSubtype::Plain,
                    detected_lang: None,
                    preview_text: text.clone(),
                    search_text: text.clone(),
                    pinyin_index: String::new(),
                    payload_inline: text,
                    html_format: None,
                    include_win_native: false,
                }
            }
            1 => {
                let plain = format!("Rich document block #{id} CellA\tCellB");
                let html = format!("<div data-row=\"{id}\"><b>Rich document block #{id}</b></div>");
                let payload_inline = format!(
                    "{{\"plain\":\"Rich document block #{id} CellA\\tCellB\",\"html\":\"{html}\",\"rtf\":null}}"
                );
                SeedRowSpec {
                    kind: ClipKind::RichText,
                    subtype: SmartSubtype::Plain,
                    detected_lang: None,
                    preview_text: plain.clone(),
                    search_text: plain,
                    pinyin_index: String::new(),
                    payload_inline,
                    html_format: Some(html),
                    include_win_native: id % 25 == 1,
                }
            }
            2 => {
                let code = format!("pub const BENCH_CONST_{id}: u64 = {};", id * 3);
                SeedRowSpec {
                    kind: ClipKind::Text,
                    subtype: SmartSubtype::Code,
                    detected_lang: Some("rust"),
                    preview_text: code.clone(),
                    search_text: code.clone(),
                    pinyin_index: String::new(),
                    payload_inline: code,
                    html_format: None,
                    include_win_native: false,
                }
            }
            3 => {
                let url = format!("https://docs.example.org/handbook/section-{id}?rev=2");
                SeedRowSpec {
                    kind: ClipKind::Text,
                    subtype: SmartSubtype::Url,
                    detected_lang: None,
                    preview_text: url.clone(),
                    search_text: url.clone(),
                    pinyin_index: String::new(),
                    payload_inline: url,
                    html_format: None,
                    include_win_native: false,
                }
            }
            _ => {
                let rgb = ((id as u32).wrapping_mul(2654435761)) & 0x00FF_FFFF;
                let hex_color = format!("#{:06X}", rgb);
                let text = format!("{hex_color} /* palette swatch {id} */");
                SeedRowSpec {
                    kind: ClipKind::Text,
                    subtype: SmartSubtype::Color,
                    detected_lang: None,
                    preview_text: text.clone(),
                    search_text: text.clone(),
                    pinyin_index: String::new(),
                    payload_inline: text,
                    html_format: None,
                    include_win_native: false,
                }
            }
        },
    }
}

fn seed_50k_multiformat_rows(
    db_path: &std::path::Path,
    group_id: cbx_domain::GroupId,
) -> TestResult {
    // Batch-populate 50,000 multi-format rows inside one explicit SQLite transaction so FTS5
    // triggers, `item_formats`, `favorite_locks` triggers, and `item_tags` populate atomically.
    {
        let mut raw_conn = Connection::open(db_path)?;
        raw_conn.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON; PRAGMA temp_store = MEMORY;",
    )?;
        let tx = raw_conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        {
            let mut ins_clip = tx.prepare(
                "INSERT INTO clip_items (
                id, content_hash, kind, detected_subtype, detected_lang,
                preview_text, search_text, pinyin_index, ocr_text, alias,
                meta_json, source_app_name,
                is_pinned, pin_order, group_id, use_count, byte_size,
                created_at, updated_at, sync_uuid, lifecycle_state, hlc_clock
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, '', '',
                '{}', 'BenchEditor',
                ?9, ?10, ?11, 1, ?12,
                ?13, ?13, ?14, 'active', ?15
            )",
            )?;
            let mut ins_fmt = tx.prepare(
                "INSERT INTO item_formats (
                item_id, tier, os_kind, format_name, inline_data, blob_hash, byte_size, sort_order
            ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7)",
            )?;

            for id in 1..=TOTAL_BENCHMARK_ITEMS {
                let ts = 1_000_000 + id * 10;
                let spec = build_seed_row(id);
                let hash = format!("bench50k_sha256_{id:08x}");
                let uuid = UuidV7::deterministic_from_legacy_row(ts, id, &hash).to_string();
                let hlc = HlcTimestamp::new(ts as u64, 0, 0x00C0_FFEE).encode_sortable();

                let is_favorite = i64::from(id == 7);
                let pin_order: Option<i64> = match id {
                    3 => Some(1),
                    4 => Some(2),
                    _ => None,
                };
                let row_group: Option<i64> = (id == 11).then_some(group_id.0);
                let byte_size = spec.payload_inline.len() as i64;

                ins_clip.execute(params![
                    id,
                    hash,
                    spec.kind.as_str(),
                    spec.subtype.as_str(),
                    spec.detected_lang,
                    spec.preview_text,
                    spec.search_text,
                    spec.pinyin_index,
                    is_favorite,
                    pin_order,
                    row_group,
                    byte_size,
                    ts,
                    uuid,
                    hlc,
                ])?;

                let plain_bytes = spec.search_text.as_bytes();
                ins_fmt.execute(params![
                    id,
                    FormatTier::Canonical.as_str(),
                    Option::<&str>::None,
                    CANONICAL_MIME_TEXT_PLAIN,
                    plain_bytes,
                    plain_bytes.len() as i64,
                    0i64,
                ])?;

                if let Some(ref html) = spec.html_format {
                    let html_bytes = html.as_bytes();
                    ins_fmt.execute(params![
                        id,
                        FormatTier::Canonical.as_str(),
                        Option::<&str>::None,
                        CANONICAL_MIME_TEXT_HTML,
                        html_bytes,
                        html_bytes.len() as i64,
                        1i64,
                    ])?;
                }
                if spec.include_win_native {
                    let xml_sheet = format!("<Workbook row=\"{id}\"/>");
                    let native_bytes = xml_sheet.as_bytes();
                    ins_fmt.execute(params![
                        id,
                        FormatTier::NativeRaw.as_str(),
                        Some(OsKind::Windows.as_code()),
                        "XML Spreadsheet",
                        native_bytes,
                        native_bytes.len() as i64,
                        2i64,
                    ])?;
                }
            }
        }

        tx.commit()?;
    }
    Ok(())
}

fn attach_benchmark_tag_fixtures(store: &cbx_storage::HistoryStore) -> TestResult {
    // Attach `#tags` on both earliest cold-range IDs (`15, 19, 23, 27`) and a hot-window ID (`49_500`).
    store.taxonomy().set_item_tags(
        ClipItemId(15),
        &[
            "#alpha".to_owned(),
            "#beta".to_owned(),
            "#shield".to_owned(),
        ],
        1_600_000,
    )?;
    store.taxonomy().set_item_tags(
        ClipItemId(19),
        &["#alpha".to_owned(), "#gamma".to_owned()],
        1_600_001,
    )?;
    store
        .taxonomy()
        .set_item_tags(ClipItemId(23), &["#alpha".to_owned()], 1_600_002)?;
    store
        .taxonomy()
        .set_item_tags(ClipItemId(27), &["#beta".to_owned()], 1_600_003)?;
    store.taxonomy().set_item_tags(
        ClipItemId(49_500),
        &["#Alpha".to_owned(), "#Beta".to_owned()],
        1_600_004,
    )?;

    assert_eq!(store.clips().total_count()?, TOTAL_BENCHMARK_ITEMS as u64);
    Ok(())
}

fn verify_hot_index_query_parity(
    engine: &mut CoreEngine,
    full_mirror: &HotIndex,
    store: &cbx_storage::HistoryStore,
) -> TestResult {
    let fixed_ctx = SearchContext {
        active_app: Some("BenchEditor"),
        now_ms: 2_000_000,
    };

    // Dimension (a..e) queries exercised over HotIndex latency budget + full-mirror vs SQLite parity:
    let parity_queries: &[(&str, &[i64])] = &[
        // (1) Ordinary keyword + `u64` bitmask acceleration (hits both hot 49_100 and cold 120).
        ("quantum_cas_sentinel", &[49_100, 120]),
        // (2) Pinyin initials recall (hot 49_200 and cold 130).
        ("kptlxjtb", &[49_200]),
        ("dddllycz", &[130]),
        // (3) Subsequence fuzzy recall with zero contiguous FTS/LIKE hit (hot 49_300 and cold 140).
        ("hypvecqtz", &[49_300]),
        ("zygmklprf", &[140]),
        // (4) Bounded `/regex/` evaluation across both hot and cold partitions.
        ("/fn\\s+dispatch_kernel_[0-9]{4}\\(/", &[49_400, 150]),
        // (5) Multi-tag `AND/OR` filtering (`tag:alpha tag:beta|gamma` & `#` case-insensitive form).
        ("tag:alpha tag:beta|gamma", &[49_500, 19, 15]),
        ("tag:#Alpha tag:BETA|gamma", &[49_500, 19, 15]),
    ];

    for &(q, expected_ids) in parity_queries {
        // Measure resident `HotIndex` (`~5,006` entries) latency budget.
        let hot_t0 = Instant::now();
        let _resident_hits = engine
            .hot_index()
            .query(FilterTab::All, None, q, true, fixed_ctx, 50);
        let hot_elapsed = hot_t0.elapsed();
        assert!(
            hot_elapsed < HOT_QUERY_BUDGET,
            "HotIndex query `{q}` exceeded {:?} budget: {:?}",
            HOT_QUERY_BUDGET,
            hot_elapsed
        );

        let oracle_hits = full_mirror.query(FilterTab::All, None, q, true, fixed_ctx, 50);
        let sqlite_hits = cbx_engine::query_summaries_with_search_context(
            store,
            FilterTab::All,
            None,
            q,
            true,
            fixed_ctx,
            50,
        )?;
        let hybrid_hits =
            engine.query_summaries_hybrid(FilterTab::All, None, q, fixed_ctx.active_app, 50)?;

        let oracle_ids: Vec<i64> = oracle_hits.iter().map(|s| s.id.0).collect();
        let sqlite_ids: Vec<i64> = sqlite_hits.iter().map(|s| s.id.0).collect();
        let hybrid_ids: Vec<i64> = hybrid_hits.iter().map(|s| s.id.0).collect();

        assert_eq!(
            oracle_ids, expected_ids,
            "50k full-mirror HotIndex unexpected IDs for query `{q}`"
        );
        assert_eq!(
            sqlite_ids, oracle_ids,
            "ClipboardService SQLite query diverged from 50k full-mirror HotIndex for query `{q}`"
        );
        assert_eq!(
            hybrid_ids, oracle_ids,
            "CoreEngine hybrid query diverged from 50k full-mirror HotIndex for query `{q}`"
        );
    }
    Ok(())
}

#[test]
fn scale_50k_multiformat_hydration_five_dim_search_parity_and_protected_eviction_gate() -> TestResult
{
    let dir = TempDirGuard::new("gate_50k")?;
    let db_path = dir.path().join("history.db");
    let (service, vault) = open_services(dir.path())?;
    let store = &service;
    let group_id = store.taxonomy().create_group("CoreInfra", 500)?;

    seed_50k_multiformat_rows(&db_path, group_id)?;

    attach_benchmark_tag_fixtures(store)?;

    // 1. Measure `CoreEngine` + `HotIndex` (`DEFAULT_HOT_INDEX_SOFT_CAP = 5,000`) cold startup hydration.
    let config = AppConfig::default();

    let hydrate_start = Instant::now();
    let mut engine = CoreEngine::with_options(
        service.clone(),
        vault,
        config,
        DEFAULT_HOT_INDEX_SOFT_CAP,
        None,
    )?;
    let hydrate_elapsed = hydrate_start.elapsed();
    assert!(
        hydrate_elapsed < HYDRATION_BUDGET,
        "50k HotIndex hydration exceeded {:?} budget: {:?}",
        HYDRATION_BUDGET,
        hydrate_elapsed
    );

    engine.verify_hot_index_matches_sqlite()?;

    let early_protected_ids = [
        ClipItemId(3),
        ClipItemId(4),
        ClipItemId(7),
        ClipItemId(11),
        ClipItemId(15),
        ClipItemId(19),
        ClipItemId(23),
        ClipItemId(27),
    ];
    for &pid in &early_protected_ids {
        assert!(
            engine.hot_index().contains(pid),
            "early protected record {pid} missing from hydrated HotIndex"
        );
    }

    // 2. Build a 50,000-row full-mirror `HotIndex` oracle to verify 100% parity with SQLite fallback.
    let all_50k_candidates = store
        .clips()
        .load_hot_candidates(TOTAL_BENCHMARK_ITEMS as usize)?;
    assert_eq!(all_50k_candidates.len(), TOTAL_BENCHMARK_ITEMS as usize);
    let full_mirror = HotIndex::from_candidates(
        all_50k_candidates,
        TOTAL_BENCHMARK_ITEMS as u64,
        TOTAL_BENCHMARK_ITEMS as usize,
    );
    assert!(full_mirror.is_complete_mirror());

    verify_hot_index_query_parity(&mut engine, &full_mirror, store)?;

    // 3. Enforce `prune_retention` down to `max_items = 4,000`: every early `#tag`, favorite,
    //    top-pinned, and grouped item must survive with zero loss while the pending-eviction pool
    //    caps cleanly at `MAX_PENDING_EVICTION_POOL_ITEMS` (`500`).
    let mut next_cfg = engine.config().clone();
    next_cfg.portable.retention = RetentionPolicy {
        max_days: 0,
        max_items: 4_000,
        max_item_bytes: 20 * 1024 * 1024,
        ..RetentionPolicy::default()
    };
    engine.update_config(next_cfg)?;

    let pruned = engine.prune_retention()?;
    assert!(pruned > 40_000);
    engine.verify_hot_index_matches_sqlite()?;

    for &pid in &early_protected_ids {
        assert!(
            engine.hot_index().contains(pid),
            "protected record {pid} lost from HotIndex after 50k prune_retention"
        );
        assert!(
            store.clips().get_item(pid).is_ok(),
            "protected record {pid} lost from SQLite active state after 50k prune_retention"
        );
    }
    assert!(store.clips().get_item(ClipItemId(49_500)).is_ok());

    let snap = engine.current_snapshot();
    assert_eq!(
        snap.pending_eviction.item_count,
        MAX_PENDING_EVICTION_POOL_ITEMS as u64
    );

    Ok(())
}
