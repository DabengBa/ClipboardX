//! Integration and equivalence tests for explicit [`QueryOutcome`] states and cold-read parity.
//!
//! Verifies:
//! 1. `CoreEngine::execute_query` matches direct SQLite cold reads across pinned ordering,
//!    Chinese pinyin search, valid/invalid `/regex/`, group filter, source app filter,
//!    pagination limits, and genuine zero-hit queries.
//! 2. Explicit terminal outcomes distinguish `Applied`, `ComputeFailed` (SQLite read fault),
//!    `RejectedNotEnqueued` (closed actor), and `Revoked` (epoch bump) without `Result::or`.

mod common;
#[path = "common/services.rs"]
mod services;

use std::sync::Arc;

use cbx_domain::{
    AppConfig, CapturedClipboardEvent, ClipItemId, ClipboardPayload, FilterTab, QueryGeneration,
    QueryOutcome, QueryRejectReason, QueryRequest, ViewFilterState, ViewInstanceId,
};
use cbx_engine::cold_query::query_summaries_with_search_context;
use cbx_engine::search::SearchContext;
use cbx_engine::{CoreEngine, CoreEngineActor};
use common::TempDirGuard;
use services::open_services;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn make_text_event(text: &str, app: &str, ts_ms: i64) -> CapturedClipboardEvent {
    CapturedClipboardEvent {
        payload: ClipboardPayload::Text {
            plain: text.to_owned(),
        },
        native_formats: Vec::new(),
        source_app_name: Some(app.to_owned()),
        source_app_id: None,
        source_window_title: None,
        captured_at_ms: ts_ms,
    }
}

#[test]
fn query_execute_matches_cold_sqlite_across_ordering_pinyin_regex_group_app_limit_and_empty()
-> TestResult {
    let dir = TempDirGuard::new("query_cold_parity")?;
    let (store, vault) = open_services(dir.path())?;
    let mut engine = CoreEngine::new(store.clone(), vault, AppConfig::default())?;
    let _ = engine.set_ui_visible(true);

    let g_work = engine.create_group("Work")?;
    let g_play = engine.create_group("Play")?;

    let id_cn = engine
        .ingest_event(make_text_event(
            "你好世界项目方案",
            "WeChat",
            1_700_000_001_000,
        ))?
        .ok_or("expected cn clip id")?;
    let id_pin = engine
        .ingest_event(make_text_event(
            "pinned-alpha-2026",
            "Code",
            1_700_000_002_000,
        ))?
        .ok_or("expected pinned clip id")?;
    let id_regex = engine
        .ingest_event(make_text_event(
            "order-9981-ready",
            "Browser",
            1_700_000_003_000,
        ))?
        .ok_or("expected regex clip id")?;
    let id_work = engine
        .ingest_event(make_text_event(
            "sprint-review-notes",
            "Code",
            1_700_000_004_000,
        ))?
        .ok_or("expected work clip id")?;
    let id_play = engine
        .ingest_event(make_text_event(
            "weekend-playlist",
            "Music",
            1_700_000_005_000,
        ))?
        .ok_or("expected play clip id")?;

    engine.pin_item(id_pin)?;
    engine.assign_group(id_cn, Some(g_work))?;
    engine.assign_group(id_work, Some(g_work))?;
    engine.assign_group(id_play, Some(g_play))?;

    let cases: Vec<(&str, ViewFilterState)> = vec![
        (
            "default_pinned_first_full",
            ViewFilterState {
                active_tab: FilterTab::All,
                active_group_id: None,
                search_query: String::new(),
                active_app: None,
                limit: 120,
            },
        ),
        (
            "paginated_limit_2",
            ViewFilterState {
                active_tab: FilterTab::All,
                active_group_id: None,
                search_query: String::new(),
                active_app: None,
                limit: 2,
            },
        ),
        (
            "pinyin_search_nihao",
            ViewFilterState {
                active_tab: FilterTab::All,
                active_group_id: None,
                search_query: "nhsj".to_owned(),
                active_app: None,
                limit: 50,
            },
        ),
        (
            "regex_search_digits",
            ViewFilterState {
                active_tab: FilterTab::All,
                active_group_id: None,
                search_query: "/order-\\d{4}-ready/".to_owned(),
                active_app: None,
                limit: 50,
            },
        ),
        (
            "group_work_filter",
            ViewFilterState {
                active_tab: FilterTab::All,
                active_group_id: Some(g_work),
                search_query: String::new(),
                active_app: None,
                limit: 50,
            },
        ),
        (
            "source_app_context",
            ViewFilterState {
                active_tab: FilterTab::All,
                active_group_id: None,
                search_query: "app:Code".to_owned(),
                active_app: Some("Code".to_owned()),
                limit: 50,
            },
        ),
        (
            "zero_hit_query",
            ViewFilterState {
                active_tab: FilterTab::All,
                active_group_id: None,
                search_query: "nonexistent-sentinel-xyz999".to_owned(),
                active_app: None,
                limit: 50,
            },
        ),
    ];

    for (idx, (label, filter)) in cases.into_iter().enumerate() {
        let req = QueryRequest {
            view_id: ViewInstanceId(1),
            query_gen: QueryGeneration((idx + 1) as u64),
            filter: filter.clone(),
            expected_dataset_epoch: None,
            expected_privacy_epoch: None,
            expected_vault_epoch: None,
        };
        let outcome = engine.execute_query(&req);
        let QueryOutcome::Applied(snap) = outcome else {
            return Err(format!("{label}: expected Applied outcome, got {outcome:?}").into());
        };
        assert!(
            snap.matches_full_filter(&filter),
            "{label}: snapshot metadata must match full filter"
        );
        let cold = query_summaries_with_search_context(
            &store,
            filter.active_tab,
            filter.active_group_id,
            &filter.search_query,
            false,
            SearchContext {
                active_app: filter.active_app.as_deref(),
                now_ms: 1_700_000_010_000,
            },
            filter.limit,
        )?;
        let engine_ids: Vec<ClipItemId> = snap.clips.iter().map(|c| c.id).collect();
        let cold_ids: Vec<ClipItemId> = cold.iter().map(|c| c.id).collect();
        assert_eq!(
            engine_ids, cold_ids,
            "{label}: hot/hybrid query result diverged from cold SQLite read"
        );
        if label == "default_pinned_first_full" {
            assert_eq!(engine_ids.first().copied(), Some(id_pin));
        } else if label == "pinyin_search_nihao" {
            assert_eq!(engine_ids, vec![id_cn]);
        } else if label == "regex_search_digits" {
            assert_eq!(engine_ids, vec![id_regex]);
        } else if label == "zero_hit_query" {
            assert!(engine_ids.is_empty());
        }
    }

    // Invalid regex must report `invalid_regex` explicitly while returning empty rows cleanly.
    let bad_regex_filter = ViewFilterState {
        active_tab: FilterTab::All,
        active_group_id: None,
        search_query: "/[unclosed/".to_owned(),
        active_app: None,
        limit: 50,
    };
    let bad_outcome = engine.execute_query(&QueryRequest {
        view_id: ViewInstanceId(1),
        query_gen: QueryGeneration(99),
        filter: bad_regex_filter.clone(),
        expected_dataset_epoch: None,
        expected_privacy_epoch: None,
        expected_vault_epoch: None,
    });
    let QueryOutcome::Applied(bad_snap) = bad_outcome else {
        return Err(format!(
            "invalid regex should return Applied with invalid_regex, got {bad_outcome:?}"
        )
        .into());
    };
    assert!(bad_snap.invalid_regex.is_some());
    assert!(bad_snap.clips.is_empty());
    assert!(bad_snap.matches_full_filter(&bad_regex_filter));

    Ok(())
}

#[test]
fn counterexample_execute_query_distinguishes_revoked_rejected_and_compute_failed() -> TestResult {
    let dir = TempDirGuard::new("query_terminal_outcomes")?;
    let (store, vault) = open_services(dir.path())?;
    let engine = CoreEngine::new(store, vault, AppConfig::default())?;
    let actor = CoreEngineActor::spawn(engine)?;

    let _ = actor.ingest_event(make_text_event("hello-world", "Editor", 1_700_000_001_000))?;
    let snap = actor.snapshot_handle().load_full();
    let stale_privacy = snap.privacy_epoch;

    // 1. Revoked privacy epoch returns `QueryOutcome::Revoked` cleanly.
    let _ = actor.revocation_gate().bump_privacy_epoch();
    let revoked = actor.execute_query(QueryRequest {
        view_id: ViewInstanceId(2),
        query_gen: QueryGeneration(1),
        filter: ViewFilterState {
            active_tab: FilterTab::All,
            active_group_id: None,
            search_query: String::new(),
            active_app: None,
            limit: 120,
        },
        expected_dataset_epoch: Some(snap.dataset_epoch),
        expected_privacy_epoch: Some(stale_privacy),
        expected_vault_epoch: None,
    });
    assert!(
        matches!(revoked, QueryOutcome::Revoked { .. }),
        "expected QueryOutcome::Revoked after privacy epoch bump, got {revoked:?}"
    );

    // 2. Closed actor returns `QueryOutcome::RejectedNotEnqueued { EngineClosed }`.
    actor.shutdown();
    let rejected = actor.execute_query(QueryRequest {
        view_id: ViewInstanceId(2),
        query_gen: QueryGeneration(2),
        filter: ViewFilterState {
            active_tab: FilterTab::All,
            active_group_id: None,
            search_query: "after-shutdown".to_owned(),
            active_app: None,
            limit: 120,
        },
        expected_dataset_epoch: None,
        expected_privacy_epoch: None,
        expected_vault_epoch: None,
    });
    assert_eq!(
        rejected,
        QueryOutcome::RejectedNotEnqueued {
            reason: QueryRejectReason::EngineClosed,
        }
    );

    // 3. Real SQLite cold-read failure returns `QueryOutcome::ComputeFailed` and clears rows.
    let cold_dir = TempDirGuard::new("query_cold_fault")?;
    let (cold_store, cold_vault) = open_services(cold_dir.path())?;
    let mut cold_engine =
        CoreEngine::with_options(cold_store, cold_vault, AppConfig::default(), 1, None)?;
    let _ = cold_engine.set_ui_visible(true);
    for i in 0..3 {
        let _ = cold_engine.ingest_event(make_text_event(
            &format!("cold-fault-row-{i}"),
            "Editor",
            1_700_000_001_000 + i,
        ))?;
    }
    let history_db = cold_dir.path().join("history.db");
    let break_conn = rusqlite::Connection::open(&history_db)?;
    break_conn.execute_batch("DROP TABLE clip_items;")?;
    drop(break_conn);
    let compute_failed = cold_engine.execute_query(&QueryRequest {
        view_id: ViewInstanceId(3),
        query_gen: QueryGeneration(1),
        filter: ViewFilterState {
            active_tab: FilterTab::All,
            active_group_id: None,
            search_query: "cold-fault".to_owned(),
            active_app: None,
            limit: 50,
        },
        expected_dataset_epoch: None,
        expected_privacy_epoch: None,
        expected_vault_epoch: None,
    });
    assert!(
        matches!(compute_failed, QueryOutcome::ComputeFailed { .. }),
        "expected QueryOutcome::ComputeFailed when cold SQLite read fails, got {compute_failed:?}"
    );
    let err_snap = cold_engine.snapshot_handle().load_full();
    assert!(
        err_snap.clips.is_empty() && err_snap.query_error.is_some() && !err_snap.confirmed,
        "compute failure must clear visible rows and mark snapshot unconfirmed"
    );

    // 4. Direct snapshot handle preserves explicit Arc type without panicking.
    let after: Arc<_> = actor.snapshot_handle().load_full();
    assert!(after.dataset_epoch.0 >= snap.dataset_epoch.0);
    Ok(())
}
