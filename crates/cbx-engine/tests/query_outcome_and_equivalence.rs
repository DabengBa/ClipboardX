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

#[test]
fn cold_large_sqlite_query_recalls_unicode_matches_beyond_recent_rows() -> TestResult {
    use std::time::Instant;

    use cbx_storage::ColdSearchQuery;
    use rusqlite::Connection;

    for count in [10_000, 100_000] {
        let dir = TempDirGuard::new("large_cold_unicode_recall")?;
        let (store, _) = open_services(dir.path())?;
        let db_path = dir.path().join("history.db");
        let seed = Connection::open(&db_path)?;
        seed.execute(
            "INSERT INTO tags (id, name, created_at) VALUES (1, 'Équipe', 1)",
            [],
        )?;
        seed.execute(
            "WITH RECURSIVE entries(id) AS (
                VALUES (1) UNION ALL SELECT id + 1 FROM entries WHERE id < ?1
            )
            INSERT INTO clip_items (
                id, content_hash, kind, detected_subtype, preview_text, search_text,
                source_app_name, pinyin_index, created_at, updated_at
            )
            SELECT id, 'large-search-' || id,
                   CASE id % 9 WHEN 0 THEN 'image' ELSE 'text' END,
                   CASE id % 9 WHEN 2 THEN 'url' WHEN 3 THEN 'code' ELSE 'plain' END,
                   CASE WHEN id IN (1, 2) THEN 'Équipe release sentinel exact phrase'
                        ELSE 'ordinary release fixture ' || id END,
                   CASE WHEN id IN (1, 2) THEN 'Équipe release sentinel exact phrase'
                        ELSE 'ordinary release fixture ' || id END,
                   CASE WHEN id IN (1, 2) THEN 'Éditeur' ELSE 'Editor' END,
                   CASE WHEN id % 17 = 0 THEN 'jiance' ELSE '' END,
                   id, id
            FROM entries",
            [count],
        )?;
        seed.execute(
            "INSERT INTO item_tags (item_id, tag_id) VALUES (1, 1), (2, 1)",
            [],
        )?;
        let persisted_count: i64 =
            seed.query_row("SELECT COUNT(*) FROM clip_items", [], |row| row.get(0))?;
        assert_eq!(persisted_count, count);

        let tags = vec![vec!["équipe".to_owned()]];
        let mut actual = Vec::new();
        for (case, free_text, app_filter, tag_filters) in [
            (
                "unicode_text",
                "équipe release sentinel exact phrase",
                None,
                &[][..],
            ),
            ("unicode_only", "équipe", None, &[][..]),
            ("unicode_app", "", Some("éditeur"), &[][..]),
            ("unicode_tag", "", None, tags.as_slice()),
            (
                "unicode_no_match",
                "süpercalifragilistic unavailable",
                None,
                &[][..],
            ),
            ("ascii_recent", "ordinary release", None, &[][..]),
        ] {
            let spec = ColdSearchQuery {
                tab: FilterTab::All,
                group_id: None,
                free_text,
                tag_filters,
                app_filter,
                exclude_favorites: false,
                limit: 2,
            };
            for iteration in 0..11 {
                let started = Instant::now();
                let rows = store.clips().query_direct_candidates(spec)?;
                let elapsed = started.elapsed().as_micros();
                let ids: Vec<_> = rows.into_iter().map(|row| row.summary.id.0).collect();
                eprintln!(
                    "P10_SQLITE count={count} case={case} attempt={iteration} elapsed_us={elapsed} ids={ids:?}"
                );
                if iteration == 0 {
                    actual.push((count, case, ids));
                }
            }
        }
        for (size, case, ids) in actual {
            let expected = match case {
                "unicode_no_match" => vec![],
                "ascii_recent" => vec![size, size - 1],
                _ => vec![2, 1],
            };
            assert_eq!(ids, expected, "{size} rows, {case}");
        }

        let ctx = SearchContext {
            active_app: Some("Éditeur"),
            now_ms: 100_010,
        };
        for (case, query, expected) in [
            (
                "mixed_unicode_rank",
                "app:éditeur tag:équipe équipe",
                vec![2, 1],
            ),
            (
                "pinyin_rank",
                "jiance",
                vec![count - (count % 17), count - (count % 17) - 17],
            ),
            (
                "regex_stable_order",
                "/ordinary release fixture (5433|5434)$/",
                vec![5434, 5433],
            ),
        ] {
            let started = Instant::now();
            let rows = query_summaries_with_search_context(
                &store,
                FilterTab::All,
                None,
                query,
                false,
                ctx,
                2,
            )?;
            let elapsed = started.elapsed().as_micros();
            let ids: Vec<_> = rows.into_iter().map(|row| row.id.0).collect();
            eprintln!("P10_RANK count={count} case={case} elapsed_us={elapsed} ids={ids:?}");
            assert_eq!(ids, expected, "{count} rows, {case}");
        }
        let pattern = "ordinary release fixture (5433|5434)$";
        let query = format!("/{pattern}/");
        let compiled = cbx_content::compile_safe_regex(pattern).ok_or("invalid regex fixture")?;
        let parsed = cbx_content::parse_query(&query);
        let all_sqlite = ColdSearchQuery {
            tab: FilterTab::All,
            group_id: None,
            free_text: "",
            tag_filters: &[],
            app_filter: None,
            exclude_favorites: false,
            limit: usize::MAX / 2,
        };
        for pair in 0..5 {
            for candidate in if pair % 2 == 0 {
                [false, true]
            } else {
                [true, false]
            } {
                let started = Instant::now();
                let ids: Vec<_> = if candidate {
                    query_summaries_with_search_context(
                        &store,
                        FilterTab::All,
                        None,
                        &query,
                        false,
                        ctx,
                        2,
                    )?
                } else {
                    let candidates =
                        store
                            .clips()
                            .scan_search_candidates_matching(all_sqlite, |row| {
                                [
                                    row.summary.alias.as_str(),
                                    row.summary.preview_text.as_str(),
                                    row.summary.ocr_text.as_str(),
                                    row.search_text.as_str(),
                                ]
                                .into_iter()
                                .chain(row.summary.derived_text.as_deref())
                                .any(|text| compiled.is_match(text))
                            })?;
                    cbx_engine::search::filter_and_rank_candidates_with_context(
                        candidates, &parsed, ctx,
                    )
                    .into_iter()
                    .take(2)
                    .collect()
                }
                .into_iter()
                .map(|row| row.id.0)
                .collect();
                eprintln!(
                    "P10_REGEX_AB count={count} pair={pair} candidate={candidate} elapsed_us={} ids={ids:?}",
                    started.elapsed().as_micros()
                );
                assert_eq!(ids, vec![5434, 5433]);
            }
        }
    }
    Ok(())
}

#[test]
fn cancelling_active_sqlite_scan_keeps_wal_commit_and_following_query_valid() -> TestResult {
    use std::sync::mpsc;
    use std::time::Duration;

    use cbx_domain::StorageError;
    use cbx_storage::{ColdSearchQuery, SearchProgress};
    use rusqlite::Connection;

    let dir = TempDirGuard::new("query_cancel_wal")?;
    let (store, _) = open_services(dir.path())?;
    let db_path = dir.path().join("history.db");
    let writer = Connection::open(&db_path)?;
    writer.execute_batch(
        "WITH RECURSIVE entries(id) AS (
            VALUES (1) UNION ALL SELECT id + 1 FROM entries WHERE id < 10000
        )
        INSERT INTO clip_items (
            id, content_hash, kind, preview_text, search_text, created_at, updated_at
        )
        SELECT id, 'cancel-search-' || id, 'text', 'before', 'before', id, id FROM entries;
        PRAGMA wal_checkpoint(TRUNCATE);
        PRAGMA wal_autocheckpoint=0;",
    )?;
    let wal_path = dir.path().join("history.db-wal");
    let before_wal = std::fs::metadata(&wal_path)?.len();
    let spec = ColdSearchQuery {
        tab: FilterTab::All,
        group_id: None,
        free_text: "étiquette",
        tag_filters: &[],
        app_filter: None,
        exclude_favorites: false,
        limit: 2,
    };
    let (in_sql, wait_for_sql) = mpsc::sync_channel(1);
    let (cancel, wait_for_cancel) = mpsc::sync_channel(1);
    let wait_for_cancel = std::sync::Mutex::new(wait_for_cancel);
    let polls = std::sync::atomic::AtomicUsize::new(0);
    let interrupted = std::sync::atomic::AtomicBool::new(false);
    let progress: SearchProgress = Arc::new(move || {
        // The first check is before installation. The second is from the SQLite VM.
        if polls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 1 {
            let stop = in_sql.send(()).is_err()
                || wait_for_cancel.lock().map_or(true, |channel| {
                    channel.recv_timeout(Duration::from_secs(3)).unwrap_or(true)
                });
            interrupted.store(stop, std::sync::atomic::Ordering::Relaxed);
        }
        interrupted.load(std::sync::atomic::Ordering::Relaxed)
    });
    let reader_store = store.clone();
    let reader = std::thread::spawn(move || {
        reader_store
            .clips()
            .with_search_progress(&progress)
            .query_direct_candidates(spec)
    });
    let started = wait_for_sql.recv_timeout(Duration::from_secs(3));
    let commit = started.is_ok().then(|| {
        writer.execute_batch(
            "BEGIN IMMEDIATE;
             UPDATE clip_items SET search_text='Étiquette committed' WHERE id=10000;
             COMMIT;",
        )
    });
    let signal = cancel.send(true);
    let result = reader.join().map_err(|_| "reader panic")?;
    started?;
    signal?;
    assert!(matches!(result, Err(StorageError::QueryInterrupted)));
    let commit = commit.ok_or("writer did not start during the read")?;
    commit?;
    let committed_wal = std::fs::metadata(&wal_path)?.len();
    assert!(committed_wal > before_wal);

    let rows = store.clips().query_direct_candidates(spec)?;
    assert_eq!(
        rows.iter().map(|row| row.summary.id.0).collect::<Vec<_>>(),
        vec![10000]
    );
    let (busy, log, checkpointed): (i64, i64, i64) =
        writer.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    let final_wal = std::fs::metadata(&wal_path)?.len();
    eprintln!(
        "P10_SQLITE_CANCEL wal_before={before_wal} wal_committed={committed_wal} wal_after={final_wal} checkpoint={busy}/{log}/{checkpointed}"
    );
    assert_eq!((busy, final_wal), (0, 0));
    Ok(())
}

#[test]
fn actor_rejects_superseded_generation_without_affecting_another_view() -> TestResult {
    use std::sync::atomic::AtomicU64;

    let dir = TempDirGuard::new("query_view_cancellation_isolation")?;
    let (store, vault) = open_services(dir.path())?;
    let engine = CoreEngine::new(store, vault, AppConfig::default())?;
    let actor = CoreEngineActor::spawn(engine)?;
    let request = |view_id| QueryRequest {
        view_id: ViewInstanceId(view_id),
        query_gen: QueryGeneration(1),
        filter: ViewFilterState::default(),
        expected_dataset_epoch: None,
        expected_privacy_epoch: None,
        expected_vault_epoch: None,
    };
    assert_eq!(
        actor.execute_query_while_current(request(10), Some(Arc::new(AtomicU64::new(2)))),
        QueryOutcome::Stale {
            superseded_by: QueryGeneration(2)
        },
    );
    assert!(matches!(
        actor.execute_query_while_current(request(11), Some(Arc::new(AtomicU64::new(1)))),
        QueryOutcome::Applied(_),
    ));
    actor.shutdown();
    Ok(())
}

#[test]
fn superseded_or_revoked_query_waiting_for_publication_leaves_prior_filter_and_screen_intact()
-> TestResult {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    let dir = TempDirGuard::new("query_waiting_for_publication")?;
    let (store, vault) = open_services(dir.path())?;
    let actor = Arc::new(CoreEngineActor::spawn(CoreEngine::new(
        store,
        vault,
        AppConfig::default(),
    )?)?);
    let gate = actor.revocation_gate();
    let request = |generation, query: &str| {
        let epoch = gate.current_epochs();
        QueryRequest {
            view_id: ViewInstanceId(42),
            query_gen: QueryGeneration(generation),
            filter: ViewFilterState {
                search_query: query.to_owned(),
                ..ViewFilterState::default()
            },
            expected_dataset_epoch: Some(epoch.dataset),
            expected_privacy_epoch: Some(epoch.privacy),
            expected_vault_epoch: Some(epoch.vault),
        }
    };
    let latest = Arc::new(AtomicU64::new(1));
    assert!(matches!(
        actor.execute_query_while_current(request(1, "prior filter"), Some(Arc::clone(&latest))),
        QueryOutcome::Applied(_)
    ));
    for (generation, revoke) in [(2, false), (4, true)] {
        let before = actor.snapshot_handle().load_full();
        let before_first_screen = actor.current_first_screen();
        latest.store(generation, Ordering::Release);
        let waiting = request(generation, "never publish this filter");
        let worker_actor = Arc::clone(&actor);
        let worker_generation = Arc::clone(&latest);
        let (worker, dequeued) = gate.with_vault_transition_lock(|| {
            let worker = std::thread::spawn(move || {
                worker_actor.execute_query_while_current(waiting, Some(worker_generation))
            });
            let deadline = Instant::now() + Duration::from_secs(3);
            let dequeued = loop {
                let counters = actor.queue_metrics();
                if counters.work_current_bytes > 0 && counters.work_current_depth == 0 {
                    break true;
                }
                if worker.is_finished() || Instant::now() >= deadline {
                    break false;
                }
                std::thread::yield_now();
            };
            if revoke {
                gate.bump_privacy_epoch();
            } else {
                latest.store(generation + 1, Ordering::Release);
            }
            (worker, dequeued)
        });
        let outcome = worker.join().map_err(|_| "query worker panicked")?;
        assert!(
            dequeued,
            "the old query never reached the actor while publication was held"
        );
        if revoke {
            assert!(
                matches!(outcome, QueryOutcome::Revoked { .. }),
                "{outcome:?}"
            );
        } else {
            assert_eq!(
                outcome,
                QueryOutcome::Stale {
                    superseded_by: QueryGeneration(generation + 1)
                }
            );
        }
        let after = actor.snapshot_handle().load_full();
        assert_eq!(before.revision, after.revision);
        assert_eq!(before.search_query, after.search_query);
        if !revoke {
            assert!(Arc::ptr_eq(
                &before_first_screen,
                &actor.current_first_screen()
            ));
        }
    }

    // With both events already effective, revocation takes priority over supersession.
    let doubly_invalidated = request(6, "both revocation and supersession already active");
    gate.bump_privacy_epoch();
    latest.store(7, Ordering::Release);
    assert!(matches!(
        actor.execute_query_while_current(doubly_invalidated, Some(Arc::clone(&latest))),
        QueryOutcome::Revoked { .. },
    ));

    // An unrelated write uses the previously confirmed query filter, not the abandoned clone.
    actor.ingest_event(make_text_event("unrelated", "Editor", 1_700_000_001_000))?;
    assert_eq!(
        &*actor.snapshot_handle().load_full().search_query,
        "prior filter"
    );
    actor.shutdown();
    Ok(())
}

#[test]
fn streamed_unicode_direct_keeps_global_pin_rank_ties_and_future_reference_time() -> TestResult {
    use cbx_content::parse_query;
    use cbx_engine::search::filter_and_rank_candidates_with_context;
    use cbx_storage::ColdSearchQuery;
    use rusqlite::Connection;

    let dir = TempDirGuard::new("global_unicode_top_k")?;
    let (store, _) = open_services(dir.path())?;
    let writer = Connection::open(dir.path().join("history.db"))?;
    writer.execute_batch(
        "WITH RECURSIVE entries(id) AS (
            VALUES (1) UNION ALL SELECT id + 1 FROM entries WHERE id < 1200
        )
        INSERT INTO clip_items (
            id, content_hash, kind, preview_text, search_text, alias, source_app_name,
            is_pinned, pin_order, paste_count, created_at, updated_at, last_pasted_at
        )
        SELECT id, 'unicode-top-k-' || id, 'text', 'Équipe planning',
               'team body Équipe planning', CASE WHEN id % 251 = 0 THEN 'Équipe' ELSE '' END,
               CASE WHEN id % 13 = 0 THEN 'Browser' ELSE 'Éditeur' END,
               CASE WHEN id = 2 THEN 1 ELSE 0 END, CASE WHEN id = 2 THEN 1 END,
               id % 17, 10000, 10000,
               CASE WHEN id = 3 THEN 20000000000 ELSE 10000 END
        FROM entries;",
    )?;
    let query = "app:éditeur équipe";
    let parsed = parse_query(query);
    let mut ctx = SearchContext {
        active_app: Some("Éditeur"),
        now_ms: 11000,
    };
    let all = store.clips().query_direct_candidates(ColdSearchQuery {
        tab: FilterTab::All,
        group_id: None,
        free_text: &parsed.free_text,
        tag_filters: &parsed.tag_filters,
        app_filter: parsed.app_filter.as_deref(),
        exclude_favorites: false,
        limit: usize::MAX,
    })?;
    assert!(all.len() > 1024);
    let raw_ctx = ctx;
    ctx.now_ms = all.iter().fold(ctx.now_ms, |max, cand| {
        max.max(cand.summary.updated_at_ms)
            .max(cand.last_pasted_at_ms.unwrap_or(0))
    });
    let expected = filter_and_rank_candidates_with_context(all, &parsed, ctx);
    assert_eq!(expected.first().map(|summary| summary.id.0), Some(2));
    for limit in [1, 20, 256, 257] {
        let actual = query_summaries_with_search_context(
            &store,
            FilterTab::All,
            None,
            query,
            false,
            raw_ctx,
            limit,
        )?;
        assert_eq!(actual, expected[..limit]);
    }
    Ok(())
}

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
