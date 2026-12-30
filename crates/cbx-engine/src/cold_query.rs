//! Zero-miss cold-storage summary queries with `tag:` `AND/OR` pushdown, bounded `/regex/`
//! cursor streaming, and global subsequence fallback when FTS5/LIKE yields no direct hits.

use cbx_content::{ParsedQuery, parse_query};
use cbx_domain::{ClipSummary, ClipboardXError, FilterTab, GroupId};
use cbx_storage::{
    ClipRepo, ColdSearchQuery, HistoryStore, SearchCandidate, estimate_search_candidate_bytes,
};
use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use crate::clip_ops::current_unix_ms;
use crate::hot_index::{compute_haystack_char_mask, compute_query_required_mask};
use crate::search::{
    RankedSummary, SearchContext, compare_ranked_summaries, filter_and_rank_candidate_refs_top_k,
    rank_candidate_refs_top_k, write_fuzzy_haystack_into,
};

/// Queries and ranks cold history summaries without foreground application context.
pub fn query_summaries(
    store: &HistoryStore,
    tab: FilterTab,
    group_id: Option<GroupId>,
    query: &str,
    hide_favorites_in_all: bool,
    limit: usize,
) -> Result<Vec<ClipSummary>, ClipboardXError> {
    query_summaries_with_search_context(
        store,
        tab,
        group_id,
        query,
        hide_favorites_in_all,
        SearchContext {
            active_app: None,
            now_ms: current_unix_ms(),
        },
        limit,
    )
}

/// Executes a SQLite-backed summary query with full `tag:` `AND/OR` pushdown, bounded `/regex/`
/// cursor streaming, and global subsequence fallback for short queries without direct hits.
pub fn query_summaries_with_search_context(
    store: &HistoryStore,
    tab: FilterTab,
    group_id: Option<GroupId>,
    query: &str,
    hide_favorites_in_all: bool,
    ctx: SearchContext<'_>,
    limit: usize,
) -> Result<Vec<ClipSummary>, ClipboardXError> {
    query_summaries_using_repo(
        store.clips(),
        tab,
        group_id,
        query,
        hide_favorites_in_all,
        ctx,
        limit,
    )
}

pub(crate) fn query_summaries_using_repo(
    clips: ClipRepo<'_>,
    tab: FilterTab,
    group_id: Option<GroupId>,
    query: &str,
    hide_favorites_in_all: bool,
    ctx: SearchContext<'_>,
    limit: usize,
) -> Result<Vec<ClipSummary>, ClipboardXError> {
    if limit == 0 || tab == FilterTab::Accounts {
        return Ok(Vec::new());
    }

    let parsed = parse_query(query);
    let effective_tab = if tab == FilterTab::All {
        parsed.type_filter.unwrap_or(FilterTab::All)
    } else {
        tab
    };
    if effective_tab == FilterTab::Accounts {
        return Ok(Vec::new());
    }

    let exclude_favorites = hide_favorites_in_all
        && effective_tab == FilterTab::All
        && group_id.is_none()
        && !parsed.has_filters();

    let type_conflict = parsed
        .type_filter
        .is_some_and(|want_tab| want_tab != effective_tab);

    if parsed.free_text.is_empty()
        && parsed.regex_pattern.is_none()
        && parsed.app_filter.is_none()
        && parsed.tag_filters.is_empty()
        && !type_conflict
    {
        return Ok(clips.query_summary_rows_only(
            effective_tab,
            group_id,
            exclude_favorites,
            limit,
        )?);
    }

    let spec = ColdSearchQuery {
        tab: effective_tab,
        group_id,
        free_text: "",
        tag_filters: &parsed.tag_filters,
        app_filter: parsed.app_filter.as_deref(),
        exclude_favorites,
        limit: usize::MAX / 2,
    };
    let candidates = if let Some(ref pat) = parsed.regex_pattern {
        let Some(regex) = cbx_content::compile_safe_regex(pat) else {
            return Ok(Vec::new());
        };
        clips.query_regex_candidates(
            ColdSearchQuery {
                limit: if type_conflict { spec.limit } else { limit },
                ..spec
            },
            move |text| regex.is_match(text),
        )?
    } else if parsed.free_text.is_empty() {
        clips.query_direct_candidates(ColdSearchQuery {
            limit: if type_conflict { spec.limit } else { limit },
            ..spec
        })?
    } else {
        let direct_spec = ColdSearchQuery {
            free_text: &parsed.free_text,
            ..spec
        };
        let ranked_direct = if direct_spec.requires_unicode_folding() {
            rank_streamed_direct(clips, direct_spec, &parsed, ctx, limit)?
        } else {
            let direct = clips.query_all_direct_candidates_for_ranking(direct_spec)?;
            clips.check_search_progress()?;
            rank_cold_candidates(direct, &parsed, ctx, limit)
        };
        clips.check_search_progress()?;
        if !ranked_direct.is_empty() || parsed.free_text.trim().chars().count() > 24 {
            return Ok(ranked_direct);
        }

        let required_mask = compute_query_required_mask(&parsed.free_text);
        let min_fuzzy_score = (parsed.free_text.chars().count() as i64 * 18).max(32);
        let mut matcher = Matcher::new(Config::DEFAULT);
        let pattern = Pattern::new(
            &parsed.free_text,
            CaseMatching::Ignore,
            Normalization::Smart,
            AtomKind::Fuzzy,
        );
        let mut utf32_buf = Vec::new();
        let mut haystack_buf = String::with_capacity(512);

        clips.scan_search_candidates_matching(spec, |cand| {
            if required_mask != 0
                && (compute_haystack_char_mask(cand) & required_mask) != required_mask
            {
                return false;
            }
            write_fuzzy_haystack_into(cand, &mut haystack_buf);
            pattern
                .score(Utf32Str::new(&haystack_buf, &mut utf32_buf), &mut matcher)
                .is_some_and(|score| i64::from(score) >= min_fuzzy_score)
        })?
    };

    clips.check_search_progress()?;
    let ranked = rank_cold_candidates(candidates, &parsed, ctx, limit);
    clips.check_search_progress()?;
    Ok(ranked)
}

fn rank_streamed_direct(
    clips: ClipRepo<'_>,
    spec: ColdSearchQuery<'_>,
    parsed: &ParsedQuery,
    ctx: SearchContext<'_>,
    limit: usize,
) -> Result<Vec<ClipSummary>, ClipboardXError> {
    const BATCH_SIZE: usize = 256;
    const BATCH_BYTES: usize = 4 * 1024 * 1024;
    let base_now_ms = if ctx.now_ms > 0 {
        ctx.now_ms
    } else {
        current_unix_ms()
    };
    let mut batch = Vec::with_capacity(BATCH_SIZE);
    let mut best = Vec::<RankedSummary>::new();
    let mut now_ms = base_now_ms;
    let mut batch_bytes = 0usize;
    let merge = |batch: &mut Vec<SearchCandidate>, best: &mut Vec<RankedSummary>, now_ms| {
        let refs: Vec<_> = batch.iter().collect();
        best.extend(rank_candidate_refs_top_k(
            &refs,
            parsed,
            SearchContext {
                active_app: ctx.active_app,
                now_ms,
            },
            limit,
        ));
        if best.len() > limit {
            best.select_nth_unstable_by(limit, compare_ranked_summaries);
            best.truncate(limit);
        }
        batch.clear();
    };
    clips.visit_direct_rank_candidates(spec, |candidate, latest_activity| {
        now_ms = base_now_ms.max(latest_activity);
        let candidate_bytes = estimate_search_candidate_bytes(&candidate);
        if !batch.is_empty()
            && (batch.len() == BATCH_SIZE
                || batch_bytes.saturating_add(candidate_bytes) > BATCH_BYTES)
        {
            merge(&mut batch, &mut best, now_ms);
            batch_bytes = 0;
        }
        batch.push(candidate);
        batch_bytes = batch_bytes.saturating_add(candidate_bytes);
    })?;
    if !batch.is_empty() {
        merge(&mut batch, &mut best, now_ms);
    }
    best.sort_unstable_by(compare_ranked_summaries);
    Ok(best.into_iter().map(|entry| entry.summary).collect())
}

fn rank_cold_candidates(
    candidates: Vec<SearchCandidate>,
    parsed: &ParsedQuery,
    ctx: SearchContext<'_>,
    limit: usize,
) -> Vec<ClipSummary> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let base_now_ms = if ctx.now_ms > 0 {
        ctx.now_ms
    } else {
        current_unix_ms()
    };
    let max_cand_ts = candidates
        .iter()
        .map(|c| {
            c.last_pasted_at_ms
                .unwrap_or(c.summary.updated_at_ms)
                .max(c.summary.updated_at_ms)
        })
        .max()
        .unwrap_or(base_now_ms);
    let effective_ctx = SearchContext {
        active_app: ctx.active_app,
        now_ms: base_now_ms.max(max_cand_ts),
    };
    let refs: Vec<&SearchCandidate> = candidates.iter().collect();
    filter_and_rank_candidate_refs_top_k(&refs, parsed, effective_ctx, limit)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    use cbx_domain::{
        AppConfig, CapturedClipboardEvent, ClipItemId, ClipboardPayload, RetentionPolicy,
        SecretStore, StorageError, TagSummary,
    };
    use cbx_storage::{BlobStore, HistoryStore, VaultStore};
    use zeroize::Zeroizing;

    use crate::{CoreEngine, CoreEngineActor, VaultService};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct DummySecretStore;

    impl SecretStore for DummySecretStore {
        fn get_or_create_master_key(&self) -> Result<Zeroizing<Vec<u8>>, StorageError> {
            Ok(Zeroizing::new(vec![0x33; 32]))
        }

        fn save_vault_trusted_dek(&self, _: &[u8]) -> Result<(), StorageError> {
            Ok(())
        }

        fn load_vault_trusted_dek(&self) -> Result<Option<Zeroizing<Vec<u8>>>, StorageError> {
            Ok(None)
        }

        fn clear_vault_trusted_dek(&self) -> Result<(), StorageError> {
            Ok(())
        }
    }

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> std::io::Result<Self> {
            let dir = std::env::temp_dir().join(format!(
                "cbx_cold_query_{label}_{}_{}",
                std::process::id(),
                rand::random::<u64>()
            ));
            fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn actor_tags_and_pending_eviction_roundtrip_updates_hot_index_and_snapshots() -> TestResult {
        let dir = TempDirGuard::new("actor_tags_evict")?;
        let blobs = BlobStore::new(dir.0.join("blobs"))?;
        let store = HistoryStore::open(&dir.0.join("history.db"), Arc::new(blobs))?;
        let vault = VaultService::new(
            VaultStore::new(dir.0.join("vault.db")),
            Arc::new(DummySecretStore),
        );

        let mut cfg = AppConfig::default();
        cfg.portable.retention = RetentionPolicy {
            max_days: 0,
            max_items: 1,
            max_item_bytes: 1024 * 1024,
            ..RetentionPolicy::default()
        };

        let engine = CoreEngine::with_options(store, vault, cfg, 4, None)?;
        let actor = CoreEngineActor::spawn(engine)?;

        let id1 = actor
            .ingest_event(CapturedClipboardEvent {
                payload: ClipboardPayload::Text {
                    plain: "first rust backend clip".to_owned(),
                },
                native_formats: Vec::new(),
                source_app_name: Some("Editor".to_owned()),
                source_app_id: None,
                source_window_title: None,
                captured_at_ms: 1_000,
            })?
            .ok_or("expected id1")?;
        let id2 = actor
            .ingest_event(CapturedClipboardEvent {
                payload: ClipboardPayload::Text {
                    plain: "second ordinary clip".to_owned(),
                },
                native_formats: Vec::new(),
                source_app_name: Some("Editor".to_owned()),
                source_app_id: None,
                source_window_title: None,
                captured_at_ms: 2_000,
            })?
            .ok_or("expected id2")?;
        let id3 = actor
            .ingest_event(CapturedClipboardEvent {
                payload: ClipboardPayload::Text {
                    plain: "third latest clip".to_owned(),
                },
                native_formats: Vec::new(),
                source_app_name: Some("Editor".to_owned()),
                source_app_id: None,
                source_window_title: None,
                captured_at_ms: 3_000,
            })?
            .ok_or("expected id3")?;

        assert_eq!(actor.add_item_tag(id1, "#work")?, vec!["work".to_owned()]);
        assert_eq!(
            actor.set_item_tags(id1, vec!["#work".to_owned(), "#Rust".to_owned()])?,
            vec!["Rust".to_owned(), "work".to_owned()]
        );

        let snap_tagged = actor.current_snapshot();
        assert_eq!(
            &*snap_tagged.all_tags,
            &[
                TagSummary {
                    name: "Rust".to_owned(),
                    item_count: 1,
                },
                TagSummary {
                    name: "work".to_owned(),
                    item_count: 1,
                },
            ]
        );

        assert_eq!(actor.prune_retention()?, 1);
        let snap_pruned = actor.current_snapshot();
        assert_eq!(snap_pruned.pending_eviction.item_count, 1);
        assert_eq!(snap_pruned.total_clip_count, 2);
        let pruned_ids: Vec<ClipItemId> = snap_pruned.clips.iter().map(|c| c.id).collect();
        assert_eq!(pruned_ids, vec![id3, id1]);

        assert_eq!(actor.restore_all_pending_eviction()?, 1);
        let snap_restored = actor.current_snapshot();
        assert_eq!(snap_restored.pending_eviction.item_count, 0);
        assert_eq!(snap_restored.total_clip_count, 3);
        let restored_ids: Vec<ClipItemId> = snap_restored.clips.iter().map(|c| c.id).collect();
        assert_eq!(restored_ids, vec![id3, id2, id1]);

        assert_eq!(actor.prune_retention()?, 1);
        assert_eq!(actor.purge_pending_eviction_now()?, 1);
        let snap_purged = actor.current_snapshot();
        assert_eq!(snap_purged.pending_eviction.item_count, 0);
        assert_eq!(snap_purged.total_clip_count, 2);

        assert_eq!(actor.remove_item_tag(id1, "rust")?, vec!["work".to_owned()]);
        assert_eq!(actor.current_snapshot().all_tags.len(), 1);

        actor.shutdown();
        Ok(())
    }
}
