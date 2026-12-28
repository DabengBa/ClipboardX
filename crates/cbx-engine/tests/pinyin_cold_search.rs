mod common;
#[path = "common/services.rs"]
mod services;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use cbx_domain::{ClipboardXError, FilterTab};
use cbx_engine::cold_query::query_summaries_with_search_context;
use cbx_engine::search::{SearchContext, filter_and_rank_candidate_refs_top_k};
use cbx_storage::{ColdSearchQuery, HistoryStore};
use common::TempDirGuard;
use rusqlite::{Connection, TransactionBehavior, params};
use services::open_services;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const CONTEXT: SearchContext<'_> = SearchContext {
    active_app: None,
    now_ms: 120_000,
};

fn cold_ids(store: &HistoryStore, query: &str, limit: usize) -> Result<Vec<i64>, ClipboardXError> {
    Ok(query_summaries_with_search_context(
        store,
        FilterTab::All,
        None,
        query,
        false,
        CONTEXT,
        limit,
    )?
    .into_iter()
    .map(|row| row.id.0)
    .collect())
}

#[test]
fn cold_pinyin_preserves_initials_infix_multifield_unicode_and_rank() -> TestResult {
    let dir = TempDirGuard::new("pinyin_recall")?;
    let (store, _) = open_services(dir.path())?;
    let seed = Connection::open(dir.path().join("history.db"))?;
    for (id, text, app, pin_order) in [
        (1, "重检测 容器", "Éditeur", Some(1)),
        (2, "检测", "Other", None),
        (3, "Ordinary", "Other", None),
    ] {
        let pinyin_index = cbx_content::build_pinyin_index(text);
        seed.execute(
            "INSERT INTO clip_items(id, content_hash, kind, preview_text, search_text,
                pinyin_index, source_app_name, pin_order, created_at, updated_at)
             VALUES (?1, 'pinyin-' || ?1, 'text', ?2, ?2, ?3, ?4, ?5, ?1, ?1)",
            params![id, text, pinyin_index, app, pin_order],
        )?;
    }
    seed.execute_batch(
        "UPDATE clip_items SET alias = 'review target' WHERE id = 1;
         UPDATE clip_items SET alias = 'prefixjia', derived_text = 'ncesuffix' WHERE id = 3;
         INSERT INTO tags (id, name, created_at) VALUES (1, 'Équipe', 1);
         INSERT INTO item_tags (item_id, tag_id) VALUES (1, 1);",
    )?;
    for (query, expected) in [
        ("JiAnCe", &[1, 2][..]),
        ("iance", &[1, 2]),
        ("j", &[1, 3, 2]),
        ("jc", &[1, 2]),
        ("jiance review", &[1]),
        ("jiance 容器", &[1]),
        ("app:éditeur tag:équipe jiance", &[1]),
        ("süpercalifragilistic-absent-marker", &[]),
    ] {
        assert_eq!(cold_ids(&store, query, 5)?, expected, "{query}");
    }
    assert_eq!(cold_ids(&store, "jiance", 1)?, [1]);
    Ok(())
}

fn seed_large_pinyin_history(seed: &Connection, count: i64) -> rusqlite::Result<()> {
    seed.execute(
        "WITH RECURSIVE entries(id) AS (
            VALUES (1) UNION ALL SELECT id + 1 FROM entries WHERE id < ?1
        )
        INSERT INTO clip_items (id, content_hash, kind, preview_text, search_text,
            pinyin_index, source_app_name, created_at, updated_at)
        SELECT id, 'pinyin-scale-' || id, 'text', 'ordinary release fixture ' || id,
            'ordinary release fixture ' || id,
            CASE WHEN id % 17 = 0 THEN ?2 WHEN id = 1 THEN 'rs raresuffix' ELSE '' END,
            'Editor', id, id
        FROM entries",
        params![count, cbx_content::build_pinyin_index("检测")],
    )?;
    Ok(())
}

#[test]
fn cold_global_rank_matches_ranked_storage_order_for_shuffled_dense_history() -> TestResult {
    let dir = TempDirGuard::new("direct_global_rank")?;
    let (store, _) = open_services(dir.path())?;
    let seed = Connection::open(dir.path().join("history.db"))?;
    seed_large_pinyin_history(&seed, 10_002)?;
    seed.execute_batch(
        "UPDATE clip_items SET updated_at = (id * 11197) % 10007;
         UPDATE clip_items SET is_pinned = 1 WHERE id = 1;
         UPDATE clip_items SET pin_order = 1 WHERE id = 17;
         UPDATE clip_items SET lifecycle_state = 'tombstone' WHERE id = 34;
         UPDATE clip_items SET lifecycle_state = 'pending_eviction' WHERE id = 51;
         UPDATE clip_items SET updated_at = 110000 WHERE id IN (68, 85);
         UPDATE clip_items SET paste_count = 19, last_pasted_at = 150000, source_app_name = 'Review'
         WHERE id = 102;
         INSERT INTO tags(id,name,created_at) VALUES (1,'focus',1);
         INSERT INTO item_tags VALUES (17,1), (34,1), (51,1), (102,1);",
    )?;
    let clips = store.clips();
    let ctx = SearchContext {
        active_app: Some("Review"),
        now_ms: 120_000,
    };
    for (phrase, count) in [
        ("jiance", 586),
        ("jc", 586),
        ("raresuffix", 1),
        ("release", 10_000),
        ("lease", 10_000),
        ("app:review tag:focus jiance", 1),
    ] {
        let parsed = cbx_content::parse_query(phrase);
        let spec = ColdSearchQuery {
            tab: FilterTab::All,
            group_id: None,
            free_text: &parsed.free_text,
            tag_filters: &parsed.tag_filters,
            app_filter: parsed.app_filter.as_deref(),
            exclude_favorites: false,
            limit: usize::MAX / 2,
        };
        let ordered = clips.query_direct_candidates(spec)?;
        assert_eq!(ordered.len(), count, "{phrase}");
        let now_ms = ordered.iter().fold(ctx.now_ms, |latest, candidate| {
            latest.max(candidate.summary.updated_at_ms).max(
                candidate
                    .last_pasted_at_ms
                    .unwrap_or(candidate.summary.updated_at_ms),
            )
        });
        let expected = filter_and_rank_candidate_refs_top_k(
            &ordered.iter().collect::<Vec<_>>(),
            &parsed,
            SearchContext { now_ms, ..ctx },
            32,
        );
        let actual = query_summaries_with_search_context(
            &store,
            FilterTab::All,
            None,
            phrase,
            true,
            ctx,
            32,
        )?;
        assert_eq!(actual, expected, "{phrase}");
    }

    let spec = ColdSearchQuery {
        tab: FilterTab::All,
        group_id: None,
        free_text: "raresuffix",
        tag_filters: &[],
        app_filter: None,
        exclude_favorites: true,
        limit: 1,
    };
    assert!(
        clips
            .query_all_direct_candidates_for_ranking(spec)?
            .is_empty()
    );
    let should_not_read: cbx_storage::SearchProgress =
        std::sync::Arc::new(|| panic!("zero limit must finish before reading"));
    let disabled = clips
        .with_search_progress(&should_not_read)
        .query_all_direct_candidates_for_ranking(ColdSearchQuery { limit: 0, ..spec })?;
    assert!(disabled.is_empty());
    Ok(())
}

#[test]
#[ignore = "manual release benchmark on synthetic databases"]
fn cold_pinyin_release_samples() -> TestResult {
    for count in [10_000, 100_000] {
        let dir = TempDirGuard::new("pinyin_release_sample")?;
        let (store, _) = open_services(dir.path())?;
        let seed = Connection::open(dir.path().join("history.db"))?;
        seed_large_pinyin_history(&seed, count)?;
        let newest = count - count % 17;
        for (term, expected) in [
            ("jiance", &[newest, newest - 17][..]),
            ("jc", &[newest, newest - 17]),
            ("raresuffix", &[1]),
        ] {
            for _ in 0..2 {
                assert_eq!(
                    cold_ids(&store, term, 2)?,
                    expected,
                    "warmup {count} {term}"
                );
            }
            let started = Instant::now();
            let ids = cold_ids(&store, term, 2)?;
            let query_us = started.elapsed().as_micros();
            assert_eq!(ids, expected, "cold route {count} {term}");

            let parsed = cbx_content::parse_query(term);
            let started = Instant::now();
            let candidates = store.clips().query_direct_candidates(ColdSearchQuery {
                tab: FilterTab::All,
                group_id: None,
                free_text: &parsed.free_text,
                tag_filters: &parsed.tag_filters,
                app_filter: parsed.app_filter.as_deref(),
                exclude_favorites: false,
                limit: usize::MAX / 2,
            })?;
            let ordered_sqlite_us = started.elapsed().as_micros();
            let started = Instant::now();
            let refs: Vec<_> = candidates.iter().collect();
            let ranked = filter_and_rank_candidate_refs_top_k(&refs, &parsed, CONTEXT, 2);
            let ranking_us = started.elapsed().as_micros();
            assert_eq!(ranked.iter().map(|row| row.id.0).collect::<Vec<_>>(), ids);
            eprintln!(
                "PINYIN_COLD_SAMPLE count={count} term={term} query_us={query_us} ordered_sqlite_us={ordered_sqlite_us} ranking_us={ranking_us} candidate_rows={} ids={ids:?}",
                candidates.len()
            );
        }
    }
    Ok(())
}

#[test]
#[ignore = "manual release concurrency diagnostic on synthetic databases"]
fn cold_pinyin_release_under_wal_batch_import() -> TestResult {
    for count in [10_000, 100_000] {
        let dir = TempDirGuard::new("pinyin_concurrent_sample")?;
        let (store, _) = open_services(dir.path())?;
        let path = dir.path().join("history.db");
        let seed = Connection::open(&path)?;
        seed_large_pinyin_history(&seed, count)?;
        let journal_mode: String = seed.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        assert_eq!(journal_mode, "wal");
        let wal_path = path.with_extension("db-wal");
        let wal_before = std::fs::metadata(&wal_path)?.len();
        let newest = count - count % 17;
        let expected = [newest, newest - 17];
        assert_eq!(cold_ids(&store, "jiance", 2)?, expected);
        let commits = AtomicUsize::new(0);
        let writer_done = AtomicBool::new(false);
        let (ready, start) = mpsc::sync_channel(0);
        std::thread::scope(|scope| -> TestResult {
            let writer = scope.spawn(|| -> rusqlite::Result<()> {
                let mut conn = Connection::open(&path)?;
                conn.busy_timeout(Duration::from_secs(4))?;
                for batch in 0..1_024_i64 {
                    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    tx.execute(
                        "WITH RECURSIVE entries(id) AS (
                            VALUES (?1) UNION ALL SELECT id + 1 FROM entries WHERE id < ?2
                        )
                        INSERT INTO clip_items (id, content_hash, kind, preview_text, search_text,
                            created_at, updated_at)
                        SELECT id, 'pinyin-import-' || id, 'text', 'concurrent import',
                            'concurrent import ' || id, id, id
                        FROM entries",
                        [count + batch * 48 + 1, count + (batch + 1) * 48],
                    )?;
                    tx.commit()?;
                    commits.fetch_add(1, Ordering::Release);
                    if batch == 0 && ready.send(()).is_err() {
                        break;
                    }
                    if writer_done.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Ok(())
            });
            let read = (|| -> TestResult {
                start.recv_timeout(Duration::from_secs(5))?;
                let mut overlapping = 0_usize;
                for sample in 0..16 {
                    let before = commits.load(Ordering::Acquire);
                    let started = Instant::now();
                    let ids = cold_ids(&store, "jiance", 2)?;
                    let elapsed_us = started.elapsed().as_micros();
                    let after = commits.load(Ordering::Acquire);
                    eprintln!(
                        "PINYIN_WAL_SAMPLE count={count} sample={sample} elapsed_us={elapsed_us} commits_before={before} commits_after={after} ids={ids:?}"
                    );
                    if ids != expected {
                        return Err(format!("unexpected concurrent result: {ids:?}").into());
                    }
                    overlapping += usize::from(after > before);
                }
                if overlapping == 0 {
                    return Err("no writer commit overlapped a search".into());
                }
                Ok(())
            })();
            writer_done.store(true, Ordering::Release);
            writer.join().map_err(|_| "import writer panicked")??;
            read
        })?;
        let total = commits.load(Ordering::Acquire);
        let total_rows: i64 =
            seed.query_row("SELECT COUNT(*) FROM clip_items", [], |row| row.get(0))?;
        assert_eq!(total_rows, count + (total * 48) as i64);
        assert_eq!(cold_ids(&store, "jiance", 2)?, expected);
        let wal_after = std::fs::metadata(&wal_path)?.len();
        eprintln!(
            "PINYIN_WAL_RESULT count={count} commits={total} row_count={total_rows} wal_before={wal_before} wal_after={wal_after}"
        );
    }
    Ok(())
}
