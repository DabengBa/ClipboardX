//! Differential tests and zero-false-negative invariant checks for [`HotIndex`],
//! character-mask pre-filtering, and hot-vs-cold SQLite search isomorphism.

use std::sync::Arc;
mod common;
use common::TempDirGuard;

use cbx_engine::hot_index::{
    HotIndex, compute_haystack_char_mask, compute_haystack_masks, compute_query_required_mask,
    compute_query_required_masks,
};
use cbx_engine::search::{SearchContext, filter_and_rank_candidates_with_context, parse_query};
use cbx_engine::service::ClipboardService;
use cbx_model::{
    AppConfig, CapturedClipboardEvent, ClipItemId, ClipKind, ClipSummary, ClipboardPayload,
    FilterTab, SmartSubtype,
};
use cbx_storage::{BlobStore, HistoryStore, SearchCandidate};
use proptest::prelude::*;

fn make_candidate(
    id: i64,
    text: &str,
    alias: &str,
    ocr: &str,
    derived: Option<&str>,
    app: Option<&str>,
    tags: Vec<String>,
) -> SearchCandidate {
    SearchCandidate {
        summary: ClipSummary {
            id: ClipItemId(id),
            sync_uuid: format!("uuid-{id}"),
            content_hash: format!("hash-{id}"),
            kind: ClipKind::Text,
            subtype: SmartSubtype::Plain,
            detected_lang: None,
            preview_text: text.to_owned(),
            alias: alias.to_owned(),
            ocr_text: ocr.to_owned(),
            derived_text: derived.map(str::to_owned),
            thumb_ref: None,
            source_app_name: app.map(str::to_owned),
            is_pinned: false,
            pin_order: None,
            group_id: None,
            tags,
            use_count: 1,
            byte_size: text.len() as u64,
            meta_json: "{}".to_owned(),
            created_at_ms: 1_700_000_000_000 + id * 1_000,
            updated_at_ms: 1_700_000_000_000 + id * 1_000,
            has_native_formats: false,
            match_snippet: None,
        },
        search_text: text.to_owned(),
        pinyin_index: String::new(),
        paste_count: 0,
        last_pasted_at_ms: None,
        paste_apps_json: "[]".to_owned(),
    }
}

#[test]
fn counterexample_fullwidth_and_diacritic_unicode_never_trigger_char_mask_false_negative() {
    let cases = [
        // Fullwidth digits normalized by nucleo Normalization::Smart to ASCII digits.
        ("订单编号 ０１２３４５", "123"),
        // Superscript digits normalized by Unicode compatibility folding.
        ("area m² value ³", "23"),
        // Diacritic Latin folding.
        ("Éclair Crème Brûlée", "eclair"),
        // Turkish dotted capital I lowercase folding.
        ("İstanbul gateway", "istanbul"),
    ];

    for (idx, (haystack, query)) in cases.iter().enumerate() {
        let cand = make_candidate((idx + 1) as i64, haystack, "", "", None, None, Vec::new());
        let parsed = parse_query(query);
        let ctx = SearchContext {
            active_app: None,
            now_ms: 1_800_000_000_000,
        };
        let direct = filter_and_rank_candidates_with_context(vec![cand.clone()], &parsed, ctx);
        let hay_mask = compute_haystack_char_mask(&cand);
        let req_mask = compute_query_required_mask(&parsed.free_text);
        if !direct.is_empty() {
            assert_eq!(
                hay_mask & req_mask,
                req_mask,
                "char_mask dropped valid Unicode match for haystack={haystack:?} query={query:?}"
            );
        }
        let mut hot = HotIndex::new(32);
        hot.upsert(cand);
        let hot_hits = hot.query(FilterTab::All, None, query, false, ctx, 20);
        assert_eq!(
            hot_hits.len(),
            direct.len(),
            "HotIndex diverged from direct ranker for haystack={haystack:?} query={query:?}"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    /// Checks that for arbitrary ASCII, Unicode, fullwidth, accented, and tagged haystacks paired
    /// with arbitrary free-text queries, `char_masks` pre-filtering has strictly zero false
    /// negatives relative to `filter_and_rank_candidates_with_context`.
    #[test]
    fn property_char_mask_prefilter_has_strictly_zero_false_negatives(
        haystack in "[a-zA-Z0-9 _\\-éÉİ０１２３４５６７８９²³中文]{0,40}",
        alias in "[a-zA-Z0-9 _é０１中文]{0,16}",
        ocr in "[a-zA-Z0-9 _é２３]{0,16}",
        tag in "[a-zA-Z0-9_]{0,10}",
        query in "[a-zA-Z0-9 |!\\\\]{1,12}",
    ) {
        let tags = if tag.is_empty() { Vec::new() } else { vec![tag] };
        let cand = make_candidate(1, &haystack, &alias, &ocr, None, Some("Code"), tags);
        let parsed = parse_query(&query);
        let ctx = SearchContext {
            active_app: None,
            now_ms: 1_800_000_000_000,
        };
        prop_assert_eq!(compute_haystack_char_mask(&cand), compute_haystack_masks(&cand).0);
        let ranked = filter_and_rank_candidates_with_context(vec![cand.clone()], &parsed, ctx);
        if !ranked.is_empty() {
            let (hay_mask, hay_pair_mask) = compute_haystack_masks(&cand);
            let (req_mask, req_pair_mask) = compute_query_required_masks(&parsed.free_text);
            prop_assert_eq!(hay_mask & req_mask, req_mask);
            prop_assert_eq!(hay_pair_mask & req_pair_mask, req_pair_mask);
        }
    }

    #[test]
    fn bulk_selection_matches_last_write_wins_and_full_sort(
        cap in 0usize..16,
        inputs in prop::collection::vec((0i64..24, 0i64..4, 0u8..8), 0..64),
    ) {
        let mut expected = std::collections::BTreeMap::new();
        let mut rows = Vec::new();
        for (id, ts, mode) in inputs {
            let mut row = make_candidate(id, "row", "", "", None, None, Vec::new());
            row.summary.updated_at_ms = ts;
            match mode {
                1 => row.summary.pin_order = Some(id + 1),
                2 => row.summary.is_pinned = true,
                3 => row.summary.group_id = Some(cbx_model::GroupId(1)),
                4 => row.summary.tags.push("keep".to_owned()),
                _ => {}
            }
            expected.insert(id, (row.summary.clone(), (1..=4).contains(&mode)));
            rows.push(row);
        }
        let hot = HotIndex::from_candidates(rows, expected.len() as u64, cap);
        prop_assert!(hot.validate_invariants().is_ok());
        let mut rows: Vec<_> = expected.into_values().collect();
        rows.sort_by(|(a,_), (b,_)| b.updated_at_ms.cmp(&a.updated_at_ms).then(b.id.cmp(&a.id)));
        let mut remaining = cap.saturating_sub(rows.iter().filter(|(_,keep)| *keep).count());
        rows.retain(|(_,keep)| {
            if *keep { return true; }
            if remaining == 0 { return false; }
            remaining -= 1;
            true
        });
        rows.sort_by_key(|(s,_)| s.pin_order.unwrap_or(i64::MAX));
        let expected: Vec<_> = rows.into_iter().map(|(s,_)| s).collect();
        prop_assert_eq!(hot.query(FilterTab::All, None, "", false, SearchContext::default(), 64), expected);
    }

    /// Checks that protected items (top-pinned, favorited, grouped, or tagged) are never evicted
    /// even when total items exceed `soft_cap`, and every SoA invariant holds after all mutations.
    #[test]
    fn property_hot_index_preserves_all_protected_items_and_soa_bijection(
        soft_cap in 2usize..12,
        total_items in 5usize..36,
        protect_mask in prop::collection::vec(0u8..5, 36),
    ) {
        let mut hot = HotIndex::new(soft_cap);
        let mut protected_ids = Vec::new();
        for (i, &mode) in protect_mask.iter().enumerate().take(total_items) {
            let id = ClipItemId((i + 1) as i64);
            let mut cand = make_candidate(
                id.0,
                &format!("payload item {i} token{}", i % 7),
                "",
                "",
                None,
                Some("Editor"),
                if mode == 4 { vec!["keep".to_owned()] } else { Vec::new() },
            );
            match mode {
                1 => cand.summary.is_pinned = true,
                2 => cand.summary.pin_order = Some(i as i64),
                3 => cand.summary.group_id = Some(cbx_model::GroupId(1)),
                _ => {}
            }
            if mode != 0 {
                protected_ids.push(id);
            }
            hot.upsert(cand);
            prop_assert!(hot.validate_invariants().is_ok());
        }

        for pid in protected_ids {
            prop_assert!(hot.contains(pid), "protected item {:?} was evicted", pid);
        }
        prop_assert!(hot.validate_invariants().is_ok());
    }
}

#[test]
fn formal_differential_hot_index_matches_cold_sqlite_query_across_mixed_filters()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDirGuard::new("hot_cold_iso")?;
    let blobs = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;
    let service = ClipboardService::new(store.clone());
    let cfg = AppConfig::default();
    let group_id = service.create_group("Engineering")?;

    let fixtures = [
        (
            "fn compute_sum(a: i32) -> i32 { a + 1 }",
            "VSCode",
            true,
            true,
            true,
            vec!["rust", "work"],
        ),
        ("#2563EB", "Figma", false, false, false, vec!["design"]),
        (
            "https://example.com/docs/search?v=42",
            "Chrome",
            false,
            true,
            false,
            vec!["docs"],
        ),
        (
            "订单编号 ０１２３４５ 快递单",
            "WeChat",
            false,
            false,
            true,
            vec!["order"],
        ),
        (
            "Éclair recipe notes for café",
            "Notes",
            true,
            false,
            false,
            vec!["food"],
        ),
        (
            "ordinary plain note alpha beta gamma",
            "Notepad",
            false,
            false,
            false,
            vec![],
        ),
        (
            "SELECT id, name FROM clip_items WHERE active = 1;",
            "DataGrip",
            false,
            false,
            true,
            vec!["sql", "work"],
        ),
    ];

    for (idx, (text, app, top_pin, fav, in_group, tags)) in fixtures.iter().enumerate() {
        let ev = CapturedClipboardEvent {
            payload: ClipboardPayload::Text {
                plain: (*text).to_owned(),
            },
            native_formats: Vec::new(),
            source_app_name: Some((*app).to_owned()),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: 1_750_000_000_000 + (idx as i64) * 5_000,
        };
        let id = service
            .ingest_event(ev, &cfg)?
            .ok_or("fixture was skipped")?;
        if *top_pin {
            service.pin_item(id)?;
        }
        if *fav {
            service.toggle_pin(id)?;
        }
        if *in_group {
            service.assign_group(id, Some(group_id))?;
        }
        if !tags.is_empty() {
            let owned: Vec<String> = tags.iter().map(|s| (*s).to_owned()).collect();
            service.set_item_tags(id, &owned)?;
        }
    }

    let total = store.total_count()?;
    assert_eq!(total, fixtures.len() as u64);
    let cands = store.load_hot_candidates(64)?;
    let hot = HotIndex::from_candidates(cands, total, 64);
    assert!(hot.is_complete_mirror());
    assert!(hot.validate_invariants().is_ok());

    let ctx = SearchContext {
        active_app: Some("VSCode"),
        now_ms: 1_750_000_500_000,
    };

    let tabs = [
        FilterTab::All,
        FilterTab::Favorites,
        FilterTab::Text,
        FilterTab::Code,
        FilterTab::Color,
    ];
    let groups = [None, Some(group_id)];
    let queries = [
        "",
        "123",
        "eclair",
        "tag:work",
        "tag:rust|sql",
        "app:vscode",
        "type:color #2563",
        "compute",
        "/SELECT .* FROM/",
    ];

    for tab in tabs {
        for gid in groups {
            for query in queries {
                for hide_fav in [false, true] {
                    let hot_ids: Vec<ClipItemId> = hot
                        .query(tab, gid, query, hide_fav, ctx, 25)
                        .into_iter()
                        .map(|s| s.id)
                        .collect();
                    let cold_ids: Vec<ClipItemId> = service
                        .query_summaries_with_search_context(tab, gid, query, hide_fav, ctx, 25)?
                        .into_iter()
                        .map(|s| s.id)
                        .collect();
                    assert_eq!(
                        hot_ids, cold_ids,
                        "HotIndex vs Cold SQLite mismatch for tab={tab:?} group={gid:?} query={query:?} hide_fav={hide_fav}"
                    );
                }
            }
        }
    }

    Ok(())
}

#[test]
fn fuzzy_hits_do_not_depend_on_recent_window() -> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDirGuard::new("fuzzy_window")?;
    let blobs = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
    let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;
    let service = ClipboardService::new(store.clone());
    let cfg = AppConfig::default();
    for i in 0..=245 {
        let plain = if i == 0 || i == 245 {
            format!("Quantum Xylophone Zebra {i}")
        } else {
            format!("misc note {i}")
        };
        let id = service.ingest_event(
            CapturedClipboardEvent {
                payload: ClipboardPayload::Text { plain },
                native_formats: Vec::new(),
                source_app_name: None,
                source_app_id: None,
                source_window_title: None,
                captured_at_ms: 1_750_000_000_000 + i * 5_000,
            },
            &cfg,
        )?;
        assert!(id.is_some());
    }
    let all = HotIndex::from_candidates(store.load_hot_candidates(300)?, 246, 300);
    let ctx = SearchContext {
        active_app: None,
        now_ms: 1_750_100_000_000,
    };
    let expected = all.query(FilterTab::All, None, "qxz", false, ctx, 10);
    assert_eq!(expected.len(), 2);
    let actual =
        service.query_summaries_with_search_context(FilterTab::All, None, "qxz", false, ctx, 10)?;
    assert_eq!(actual, expected);
    Ok(())
}
