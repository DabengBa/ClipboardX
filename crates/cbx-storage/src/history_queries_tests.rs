use crate::history_repo::HistoryStore;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cbx_domain::BlobStorePort;

use super::*;
use crate::crypto::BlobStore;
use crate::history_repo::NewClipRecord;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn legacy_word_candidates(
    clips: &ClipRepo<'_>,
    spec: ColdSearchQuery<'_>,
) -> Result<Vec<SearchCandidate>, StorageError> {
    let mut legacy = PreparedStructuralFilters::from_spec(spec);
    let like = build_single_token_like_clause(spec.free_text, &mut legacy.bind_vals);
    if let Some(fts) = build_fts5_match_expr(&[spec.free_text]) {
        legacy.bind_vals.push(rusqlite::types::Value::Text(fts));
        legacy.clauses.push(format!(
            "(c.id IN (SELECT rowid FROM clip_items_fts WHERE clip_items_fts MATCH ?{}) OR ({like}))",
            legacy.bind_vals.len()
        ));
    } else {
        legacy.clauses.push(like);
    }
    let (sql, binds) = ordered_candidate_query(legacy, spec.limit);
    clips.read_search(|conn| {
        collect_mapped_rows(
            conn,
            &sql,
            rusqlite::params_from_iter(binds),
            "legacy pinyin candidates",
            0,
            map_search_candidate_row,
        )
    })
}

fn ids(rows: Vec<SearchCandidate>) -> Vec<i64> {
    rows.into_iter().map(|row| row.summary.id.0).collect()
}

#[test]
fn direct_scan_probes_both_lifecycle_thresholds_and_short_circuits() -> TestResult {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = TempDirGuard::new("direct_scan_thresholds")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;
    let insert = |first, last, active| -> TestResult {
        store.lock_conn()?.execute(
            "WITH RECURSIVE entries(id) AS (
                VALUES (?1) UNION ALL SELECT id + 1 FROM entries WHERE id < ?2
            )
            INSERT INTO clip_items (
                id, content_hash, kind, preview_text, search_text, created_at, updated_at,
                lifecycle_state
            )
            SELECT id, 'direct-scan-threshold-' || id, 'text', 'fixture', 'fixture', id, id,
                CASE WHEN ?3 THEN 'active' WHEN id % 2 = 0 THEN 'pending_eviction' ELSE 'tombstone' END
            FROM entries",
            params![first, last, active],
        )?;
        Ok(())
    };
    let check = || -> Result<(bool, usize), StorageError> {
        let polls = Arc::new(AtomicUsize::new(0));
        let callback_polls = Arc::clone(&polls);
        let progress: crate::SearchProgress = Arc::new(move || {
            callback_polls.fetch_add(1, Ordering::Relaxed);
            false
        });
        let use_table_scan = store
            .clips()
            .with_search_progress(&progress)
            .read_search(prefer_direct_table_scan)?;
        Ok((use_table_scan, polls.load(Ordering::Relaxed)))
    };

    insert(1, 9_999, true)?;
    assert!(!check()?.0);
    insert(10_000, 10_000, true)?;
    assert!(check()?.0);
    insert(10_001, 11_024, false)?;
    let (at_limit, full_probe) = check()?;
    assert!(at_limit);
    insert(11_025, 11_025, false)?;
    let (over_limit, short_probe) = check()?;
    assert!(!over_limit);
    assert!(
        short_probe * 3 < full_probe,
        "{short_probe} vs {full_probe}"
    );
    store.lock_conn()?.execute(
        "UPDATE clip_items SET lifecycle_state = 'pending_eviction' WHERE id > 1000",
        [],
    )?;
    let (mostly_inactive, low_active_probe) = check()?;
    assert!(!mostly_inactive);
    assert!(
        low_active_probe * 3 < full_probe,
        "{low_active_probe} vs {full_probe}"
    );
    eprintln!(
        "DIRECT_SCAN_THRESHOLD_POLLS full={full_probe} over_inactive_limit={short_probe} low_active={low_active_probe}"
    );
    Ok(())
}

#[test]
fn ascii_word_candidates_preserve_legacy_matches_with_fewer_vm_steps() -> TestResult {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = TempDirGuard::new("ascii_word_candidate_cost")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;
    store.lock_conn()?.execute_batch(
        "WITH RECURSIVE entries(id) AS (
            VALUES (1) UNION ALL SELECT id + 1 FROM entries WHERE id < 10000
        )
        INSERT INTO clip_items (
            id, content_hash, kind, preview_text, search_text, alias, derived_text, pinyin_index,
            source_app_name, ocr_text, created_at, updated_at
        )
        SELECT id, 'pinyin-fields-' || id, 'text', 'ordinary fixture',
            CASE id WHEN 5 THEN 'prefixJIA' ELSE 'ordinary fixture' END,
            CASE id WHEN 5 THEN 'NCEsuffix' WHEN 8 THEN 'jiancé' ELSE '' END,
            CASE id WHEN 3 THEN 'a' || char(0) || 'jiance'
                WHEN 4 THEN 'JIANCE' || char(0) || 'a'
                WHEN 9 THEN CAST('unrelated' AS BLOB) END,
            CASE id WHEN 1 THEN 'zcj zhongJIANCE' WHEN 2 THEN 'jc jiance' ELSE '' END,
            CASE id WHEN 6 THEN 'app-jiance' END, CASE id WHEN 10 THEN 'ocrjiance' ELSE '' END,
            id, id
        FROM entries;
        INSERT INTO tags (id, name, created_at) VALUES (1, 'anything-jiance', 1);
        INSERT INTO item_tags (item_id, tag_id) VALUES (7, 1);",
    )?;

    let spec = ColdSearchQuery {
        tab: FilterTab::All,
        group_id: None,
        free_text: "JiAnCe",
        tag_filters: &[],
        app_filter: None,
        exclude_favorites: false,
        limit: 20,
    };
    let polls = Arc::new(AtomicUsize::new(0));
    let search_polls = Arc::clone(&polls);
    let progress: crate::SearchProgress = Arc::new(move || {
        search_polls.fetch_add(1, Ordering::Relaxed);
        false
    });
    let clips = store.clips().with_search_progress(&progress);
    let expected = ids(legacy_word_candidates(&clips, spec)?);
    let legacy_polls = polls.swap(0, Ordering::Relaxed);
    let current = clips.query_direct_candidates(spec)?;
    let current_polls = polls.load(Ordering::Relaxed);
    assert_eq!(ids(current), expected);
    for recalled in [1, 2, 4, 6, 7, 8, 10] {
        assert!(
            expected.contains(&recalled),
            "missing fixture row {recalled}"
        );
    }
    for excluded in [3, 5] {
        assert!(
            !expected.contains(&excluded),
            "unexpected fixture row {excluded}"
        );
    }
    assert!(
        current_polls * 4 < legacy_polls * 3,
        "candidate query polled {current_polls} times, legacy query polled {legacy_polls} times"
    );
    eprintln!("ASCII_WORD_VM_POLLS legacy={legacy_polls} current={current_polls}");
    let (sql, binds) = ordered_candidate_query(direct_candidate_predicates(spec), spec.limit);
    let conn = store.lock_conn()?;
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
    for detail in stmt.query_map(rusqlite::params_from_iter(binds), |row| {
        row.get::<_, String>(3)
    })? {
        eprintln!("ASCII_WORD_QUERY_PLAN {}", detail?);
    }
    Ok(())
}

#[test]
fn ascii_word_bounds_preserve_long_fields_dense_tags_and_interruption() -> TestResult {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = TempDirGuard::new("ascii_word_bounds")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;
    let prefix = "a".repeat(ASCII_WORD_MAX_BYTES - 1);
    let bounded_word = format!("{prefix}x");
    let long_word = format!("{prefix}ay");
    let repeated_prefix = "a".repeat(4096);
    let oversized_field = "a".repeat(ASCII_WORD_FIELD_MAX_BYTES);
    let conn = store.lock_conn()?;
    conn.execute(
        "WITH RECURSIVE entries(id) AS (
            VALUES (1) UNION ALL SELECT id + 1 FROM entries WHERE id < 800
        )
        INSERT INTO clip_items (id, content_hash, kind, preview_text, search_text,
            derived_text, created_at, updated_at)
        SELECT id, 'ascii-word-bounds-' || id, 'text', '', '',
            CASE id WHEN 1 THEN ?1 || ?2 WHEN 2 THEN ?1 || ?3 ELSE ?4 END, id, id
        FROM entries",
        params![oversized_field, bounded_word, long_word, repeated_prefix],
    )?;
    conn.execute_batch(
        "INSERT INTO tags(id, name, created_at) VALUES (1, 'densetag', 1);
         INSERT INTO item_tags(item_id, tag_id) SELECT id, 1 FROM clip_items WHERE id % 5 <> 0;",
    )?;
    drop(conn);

    let clips = store.clips();
    for (term, accelerated, expected) in [
        (bounded_word.as_str(), true, &[1][..]),
        (long_word.as_str(), false, &[2]),
        ("a", true, &[800, 799, 798]),
        ("DENSEtag", true, &[799, 798, 797]),
        ("missing_needle%", false, &[]),
    ] {
        let spec = ColdSearchQuery {
            tab: FilterTab::All,
            group_id: None,
            free_text: term,
            tag_filters: &[],
            app_filter: None,
            exclude_favorites: false,
            limit: 3,
        };
        let filters = direct_candidate_predicates(spec);
        assert_eq!(
            filters.clauses.join(" ").contains("cbx_ascii_word_matches"),
            accelerated,
            "{term}"
        );
        assert_eq!(
            ids(legacy_word_candidates(&clips, spec)?),
            expected,
            "{term}"
        );
        assert_eq!(
            ids(clips.query_direct_candidates(spec)?),
            expected,
            "{term}"
        );
    }

    let absent = format!("{prefix}z");
    let spec = ColdSearchQuery {
        tab: FilterTab::All,
        group_id: None,
        free_text: &absent,
        tag_filters: &[],
        app_filter: None,
        exclude_favorites: false,
        limit: 3,
    };
    let polls = AtomicUsize::new(0);
    let cancel: crate::SearchProgress =
        Arc::new(move || polls.fetch_add(1, Ordering::Relaxed) >= 2);
    assert!(matches!(
        store
            .clips()
            .with_search_progress(&cancel)
            .query_direct_candidates(spec),
        Err(StorageError::QueryInterrupted)
    ));
    assert!(clips.query_direct_candidates(spec)?.is_empty());
    Ok(())
}

#[test]
#[ignore = "manual release comparison of candidate SQL costs on synthetic databases"]
fn ascii_word_release_missing_and_dense_controls() -> TestResult {
    use std::time::Instant;

    for count in [10_000, 100_000] {
        let dir = TempDirGuard::new("ascii_word_release_controls")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;
        let conn = store.lock_conn()?;
        conn.execute(
            "WITH RECURSIVE entries(id) AS (
                VALUES (1) UNION ALL SELECT id + 1 FROM entries WHERE id < ?1
            )
            INSERT INTO clip_items (
                id, content_hash, kind, preview_text, search_text, pinyin_index, derived_text,
                created_at, updated_at
            )
            SELECT id, 'ascii-word-control-' || id, 'text', 'ordinary fixture', 'ordinary fixture ' || id,
                CASE WHEN id % 17 = 0 THEN 'jc jiance' ELSE '' END,
                CASE WHEN id % 200 = 0 THEN ?2 END, id, id
            FROM entries",
            params![count, "a".repeat(4096)],
        )?;
        conn.execute_batch(
            "INSERT INTO tags(id, name, created_at) VALUES (1, 'densetag', 1);
             INSERT INTO item_tags(item_id, tag_id) SELECT id, 1 FROM clip_items WHERE id % 5 <> 0;",
        )?;
        drop(conn);

        let clips = store.clips();
        let repeated = format!("{}z", "a".repeat(ASCII_WORD_MAX_BYTES - 1));
        let long = format!("a{repeated}");
        let newest = count - count % 17;
        for (term, expected) in [
            ("missingword", &[][..]),
            ("jc", &[newest, newest - 17]),
            ("densetag", &[count - 1, count - 2]),
            (repeated.as_str(), &[]),
            (long.as_str(), &[]),
        ] {
            let spec = ColdSearchQuery {
                tab: FilterTab::All,
                group_id: None,
                free_text: term,
                tag_filters: &[],
                app_filter: None,
                exclude_favorites: false,
                limit: 2,
            };
            for pair in 0..7 {
                let paths = if pair % 2 == 0 {
                    [false, true]
                } else {
                    [true, false]
                };
                for accelerated in paths {
                    let started = Instant::now();
                    let rows = if accelerated {
                        clips.query_direct_candidates(spec)?
                    } else {
                        legacy_word_candidates(&clips, spec)?
                    };
                    let elapsed_us = started.elapsed().as_micros();
                    let result = ids(rows);
                    eprintln!(
                        "ASCII_WORD_SQL_SAMPLE count={count} term={term} pair={pair} candidate={accelerated} elapsed_us={elapsed_us} ids={result:?}"
                    );
                    assert_eq!(result, expected, "{count} {term}");
                }
            }
        }
    }
    Ok(())
}

#[test]
fn regex_query_preserves_fields_order_and_case_and_removes_cancelled_matcher() -> TestResult {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = TempDirGuard::new("regex_fields_scope")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;
    store.lock_conn()?.execute_batch(
        "WITH RECURSIVE entries(id) AS (
            VALUES (1) UNION ALL SELECT id + 1 FROM entries WHERE id < 10000
        )
        INSERT INTO clip_items (
            id, content_hash, kind, preview_text, search_text, alias, ocr_text,
            derived_text, is_pinned, pin_order, created_at, updated_at
        )
        SELECT id, 'regex-fields-' || id, 'text',
            CASE WHEN id=2 THEN 'Needle' ELSE 'unrelated' END,
            CASE WHEN id=3 THEN 'Needle' ELSE 'unrelated' END,
            CASE WHEN id=1 THEN 'Needle' WHEN id=6 THEN 'needle' ELSE '' END,
            CASE WHEN id=4 THEN 'Needle' ELSE '' END,
            CASE WHEN id=5 THEN 'Needle' END,
            CASE WHEN id=1 THEN 1 ELSE 0 END, CASE WHEN id=1 THEN 1 END, id, id
        FROM entries;",
    )?;
    let spec = ColdSearchQuery {
        tab: FilterTab::All,
        group_id: None,
        free_text: "",
        tag_filters: &[],
        app_filter: None,
        exclude_favorites: false,
        limit: 5,
    };
    let ids = |rows: Vec<SearchCandidate>| {
        rows.into_iter()
            .map(|candidate| candidate.summary.id.0)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(store
            .clips()
            .query_regex_candidates(spec, |text| text == "Needle")?),
        [1, 5, 4, 3, 2]
    );
    assert_eq!(
        ids(store
            .clips()
            .query_regex_candidates(spec, |text| text == "needle")?),
        [6]
    );
    assert_eq!(
        ids(store
            .clips()
            .query_regex_candidates(ColdSearchQuery { limit: 2, ..spec }, |text| text
                .eq_ignore_ascii_case("needle"))?),
        [1, 6]
    );

    let polls = AtomicUsize::new(0);
    let progress: crate::SearchProgress =
        Arc::new(move || polls.fetch_add(1, Ordering::Relaxed) > 0);
    assert!(matches!(
        store
            .clips()
            .with_search_progress(&progress)
            .query_regex_candidates(spec, |text| text == "no-such-value"),
        Err(StorageError::QueryInterrupted)
    ));
    assert!(
        store
            .lock_conn()?
            .prepare("SELECT cbx_history_regex('', '', '', '', '')")
            .is_err()
    );
    assert_eq!(
        ids(store
            .clips()
            .query_regex_candidates(spec, |text| text == "needle")?),
        [6]
    );
    assert!(
        store
            .clips()
            .query_regex_candidates(spec, |_| false)?
            .is_empty()
    );
    Ok(())
}

#[test]
fn unicode_ranked_query_plan_streams_rows_without_global_sort() -> TestResult {
    let dir = TempDirGuard::new("unicode_rank_plan")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;
    let tags = vec![vec!["équipe".to_owned()]];
    let filters = direct_candidate_predicates(ColdSearchQuery {
        tab: FilterTab::All,
        group_id: None,
        free_text: "équipe",
        tag_filters: &tags,
        app_filter: Some("éditeur"),
        exclude_favorites: false,
        limit: 40,
    });
    let sql = ranked_direct_candidate_sql(&filters);
    let conn = store.lock_conn()?;
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
    let details = stmt
        .query_map(rusqlite::params_from_iter(&filters.bind_vals), |row| {
            Ok((row.get::<_, i64>(1)?, row.get::<_, String>(3)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (parent, detail) in &details {
        eprintln!("P10_RANK_PLAN parent={parent} {detail}");
    }
    assert!(
        details
            .iter()
            .any(|(parent, detail)| *parent == 0 && detail.starts_with("SCALAR SUBQUERY"))
    );
    assert!(
        !details
            .iter()
            .any(|(parent, detail)| *parent == 0 && detail.contains("TEMP B-TREE FOR ORDER BY"))
    );
    Ok(())
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!(
            "cbx_hist_queries_{label}_{}_{}",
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

fn sample_text_rec(hash: &str, text: &str, ts: i64) -> NewClipRecord {
    NewClipRecord {
        content_hash: hash.to_owned(),
        kind: ClipKind::Text,
        subtype: SmartSubtype::Plain,
        detected_lang: None,
        preview_text: text.to_owned(),
        search_text: text.to_owned(),
        pinyin_index: String::new(),
        thumb_ref: None,
        meta_json: "{}".to_owned(),
        source_app_name: Some("Editor".to_owned()),
        source_app_id: None,
        byte_size: text.len() as u64,
        timestamp_ms: ts,
        formats: vec![cbx_domain::NewFormatRecord::canonical_inline(
            cbx_domain::CANONICAL_MIME_TEXT_PLAIN,
            text.as_bytes().to_vec(),
        )],
    }
}

#[test]
fn unicode_case_folding_search_recalls_cyrillic_greek_and_diacritics() -> TestResult {
    let dir = TempDirGuard::new("unicode_case_fold")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

    let id_ru = store
        .clips()
        .upsert_item(&sample_text_rec("h_ru", "Привет Мир", 100))?;
    let id_de = store
        .clips()
        .upsert_item(&sample_text_rec("h_de", "Äpfel und Öl", 200))?;
    let id_fr = store
        .clips()
        .upsert_item(&sample_text_rec("h_fr", "Éclair Café", 300))?;
    let id_gr = store
        .clips()
        .upsert_item(&sample_text_rec("h_gr", "ΩMEGA Signal", 400))?;

    // Insert newer noise entries beyond small query limit to verify streaming filter recall.
    for i in 0..15 {
        store.clips().upsert_item(&sample_text_rec(
            &format!("h_noise_{i}"),
            &format!("unrelated ascii entry {i}"),
            1_000 + i,
        ))?;
    }

    let ru_hits =
        store
            .clips()
            .query_search_candidates(FilterTab::All, None, "привет", false, 5)?;
    assert_eq!(ru_hits.len(), 1);
    assert_eq!(ru_hits[0].summary.id, id_ru);

    let ru_sub = store
        .clips()
        .query_search_candidates(FilterTab::All, None, "РИВЕТ", false, 5)?;
    assert_eq!(ru_sub.len(), 1);
    assert_eq!(ru_sub[0].summary.id, id_ru);

    let de_hits = store
        .clips()
        .query_search_candidates(FilterTab::All, None, "äpfel", false, 5)?;
    assert_eq!(de_hits.len(), 1);
    assert_eq!(de_hits[0].summary.id, id_de);

    let fr_hits =
        store
            .clips()
            .query_search_candidates(FilterTab::All, None, "éclair", false, 5)?;
    assert_eq!(fr_hits.len(), 1);
    assert_eq!(fr_hits[0].summary.id, id_fr);

    let gr_hits = store
        .clips()
        .query_search_candidates(FilterTab::All, None, "ωmega", false, 5)?;
    assert_eq!(gr_hits.len(), 1);
    assert_eq!(gr_hits[0].summary.id, id_gr);

    Ok(())
}

#[test]
fn unicode_post_filter_does_not_truncate_results_past_sql_candidate_window() -> TestResult {
    let dir = TempDirGuard::new("unicode_limit_regression")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

    let target = store.clips().upsert_item(&sample_text_rec(
        "h_unicode_oldest",
        "Ωmega historic target",
        1,
    ))?;
    for i in 0..4_100_i64 {
        store.clips().upsert_item(&sample_text_rec(
            &format!("h_unicode_noise_{i}"),
            &format!("unrelated ascii entry {i}"),
            10_000 + i,
        ))?;
    }

    let hits = store
        .clips()
        .query_search_candidates(FilterTab::All, None, "ωmega", false, 5)?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].summary.id, target);
    Ok(())
}

#[test]
fn load_hot_candidates_orders_top_pinned_first_then_updated_desc_and_includes_favorites()
-> TestResult {
    let dir = TempDirGuard::new("hot_candidates")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

    assert!(store.clips().load_hot_candidates(0)?.is_empty());

    let id_old_pin = store
        .clips()
        .upsert_item(&sample_text_rec("h_old_pin", "pinned old", 100))?;
    let id_fav = store
        .clips()
        .upsert_item(&sample_text_rec("h_fav", "favorite item", 200))?;
    let id_recent = store
        .clips()
        .upsert_item(&sample_text_rec("h_recent", "recent item", 300))?;
    let id_new_pin =
        store
            .clips()
            .upsert_item(&sample_text_rec("h_new_pin", "pinned second", 150))?;

    store.clips().pin_item(id_old_pin)?;
    store.clips().pin_item(id_new_pin)?;
    store.clips().toggle_favorite(id_fav)?;

    let hot = store.clips().load_hot_candidates(3)?;
    assert_eq!(hot.len(), 3);
    let ids: Vec<ClipItemId> = hot.iter().map(|c| c.summary.id).collect();
    assert_eq!(ids, vec![id_old_pin, id_new_pin, id_recent]);

    let all_hot = store.clips().load_hot_candidates(10)?;
    let all_ids: Vec<ClipItemId> = all_hot.iter().map(|c| c.summary.id).collect();
    assert_eq!(all_ids, vec![id_old_pin, id_new_pin, id_recent, id_fav]);
    assert!(all_hot[3].summary.is_favorite);

    Ok(())
}

#[test]
fn counterexample_query_search_candidates_returns_empty_instead_of_recent_sample() -> TestResult {
    let dir = TempDirGuard::new("direct_only_short_query")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

    let _ = store
        .clips()
        .upsert_item(&sample_text_rec("h1", "Quantum Xylophone Zebra", 100))?;
    let _ = store
        .clips()
        .upsert_item(&sample_text_rec("h2", "plain unrelated note", 200))?;

    // Direct storage query must not fabricate a truncated recent-row sample for short queries
    // with zero direct FTS/LIKE hits; global fuzzy recall belongs to cbx-engine.
    let hits = store
        .clips()
        .query_search_candidates(FilterTab::All, None, "qxz", false, 10)?;
    assert!(hits.is_empty());
    Ok(())
}

#[test]
fn counterexample_load_hot_candidates_budgeted_stops_streaming_at_byte_cap() -> TestResult {
    let dir = TempDirGuard::new("budgeted_hot_stream")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

    let huge_payload = "A".repeat(16 * 1024);
    for i in 1..=20_i64 {
        store.clips().upsert_item(&sample_text_rec(
            &format!("h_big_{i}"),
            &format!("{i:04}_{huge_payload}"),
            1_000 + i,
        ))?;
    }

    // Budget of 40 KiB allows at most two ~16 KiB candidates while streaming stops early.
    let budgeted = store.clips().load_hot_candidates_budgeted(100, 40 * 1024)?;
    assert!(
        budgeted.len() <= 3 && !budgeted.is_empty(),
        "expected streaming byte cap to stop early, got {} rows",
        budgeted.len()
    );
    let total_bytes: usize = budgeted.iter().map(estimate_search_candidate_bytes).sum();
    assert!(total_bytes <= 40 * 1024 || budgeted.len() == 1);
    Ok(())
}

#[test]
fn property_locate_clip_timeline_index_matches_query_summary_order_exactly() -> TestResult {
    let dir = TempDirGuard::new("locate_timeline_rank")?;
    let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

    let mut ids = Vec::new();
    for i in 0..48_i64 {
        // Deliberately create tied timestamps across multiple rows to exercise `id DESC`.
        let ts = 10_000 + (i / 3) * 100;
        let id = store.clips().upsert_item(&sample_text_rec(
            &format!("h_tl_{i}"),
            &format!("timeline entry {i}"),
            ts,
        ))?;
        ids.push(id);
    }
    // Pin three rows to the top and favorite four rows (including one top-pinned favorite).
    store.clips().pin_item(ids[5])?;
    store.clips().pin_item(ids[22])?;
    store.clips().pin_item(ids[37])?;
    for &fav_idx in &[5_usize, 11, 29, 44] {
        store.clips().toggle_favorite(ids[fav_idx])?;
    }

    for (tab, exclude_favorites) in [
        (FilterTab::All, false),
        (FilterTab::All, true),
        (FilterTab::Favorites, false),
        (FilterTab::Text, false),
    ] {
        let ordered = store
            .clips()
            .query_summary_rows_only(tab, None, exclude_favorites, 200)?;
        for (expected_idx, summary) in ordered.iter().enumerate() {
            let located =
                store
                    .clips()
                    .locate_clip_timeline_index(summary.id, tab, exclude_favorites)?;
            assert_eq!(
                located,
                Some(expected_idx),
                "rank mismatch for id {:?} on tab {tab:?} (exclude_favorites={exclude_favorites})",
                summary.id
            );
        }
        for &id in &ids {
            if !ordered.iter().any(|s| s.id == id) {
                assert_eq!(
                    store
                        .clips()
                        .locate_clip_timeline_index(id, tab, exclude_favorites)?,
                    None
                );
            }
        }
    }
    assert_eq!(
        store
            .clips()
            .locate_clip_timeline_index(ClipItemId(999_999), FilterTab::All, false)?,
        None
    );
    assert_eq!(
        store
            .clips()
            .locate_clip_timeline_index(ids[0], FilterTab::Accounts, false)?,
        None
    );
    Ok(())
}

#[test]
fn counterexample_has_active_otp_items_excludes_tagged_otps_matching_purge_predicate() -> TestResult
{
    let dir = TempDirGuard::new("otp_tagged_idle")?;
    let blobs = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

    let mut otp_rec = sample_text_rec("otp-tagged-hash", "123456", 1_000);
    otp_rec.meta_json = r#"{"is_otp":true}"#.to_owned();
    let otp_id = store.clips().upsert_item(&otp_rec)?;
    assert!(store.retention().has_active_otp_items()?);

    // Once tagged, `purge_expired_otp` protects the item; `has_active_otp_items`
    // must also return `false` so idle maintenance loops do not spin forever.
    store.taxonomy().add_item_tag(otp_id, "keep", 2_000)?;
    assert!(!store.retention().has_active_otp_items()?);
    assert_eq!(store.retention().purge_expired_otp(10_000)?, 0);

    store.taxonomy().remove_item_tag(otp_id, "keep", 3_000)?;
    assert!(store.retention().has_active_otp_items()?);
    assert_eq!(store.retention().purge_expired_otp(10_000)?, 1);
    assert!(!store.retention().has_active_otp_items()?);
    Ok(())
}
