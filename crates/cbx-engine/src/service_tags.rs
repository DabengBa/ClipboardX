#![forbid(unsafe_code)]

//! Multi-tag CRUD, two-stage pending-eviction pool operations, and zero-miss cold-storage
//! search orchestration for [`ClipboardService`].

use std::time::{SystemTime, UNIX_EPOCH};

use cbx_model::{
    ClipItemId, ClipSummary, ClipboardXError, FilterTab, GroupId, PendingEvictionStats, TagSummary,
};
use cbx_storage::{ColdSearchQuery, SearchCandidate};
use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use crate::hot_index::{compute_haystack_char_mask, compute_query_required_mask};
use crate::search::{
    SearchContext, compile_safe_regex, filter_and_rank_candidate_refs_top_k, parse_query,
    regex_matches_candidate, write_fuzzy_haystack_into,
};
use crate::service::ClipboardService;

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl ClipboardService {
    /// Attaches `tag` (stripping optional leading `#`) to `id` and returns its updated sorted tags.
    pub fn add_item_tag(&self, id: ClipItemId, tag: &str) -> Result<Vec<String>, ClipboardXError> {
        self.store().add_item_tag(id, tag, now_unix_ms())?;
        Ok(self.store().list_item_tags(id)?)
    }

    /// Removes `tag` (case-insensitively, stripping optional leading `#`) from `id` and returns
    /// its remaining sorted tags.
    pub fn remove_item_tag(
        &self,
        id: ClipItemId,
        tag: &str,
    ) -> Result<Vec<String>, ClipboardXError> {
        let _ = self.store().remove_item_tag(id, tag, now_unix_ms())?;
        Ok(self.store().list_item_tags(id)?)
    }

    /// Idempotently replaces the tag set of `id` with normalized deduplicated `tags` and returns
    /// the resulting sorted tag list.
    pub fn set_item_tags(
        &self,
        id: ClipItemId,
        tags: &[String],
    ) -> Result<Vec<String>, ClipboardXError> {
        Ok(self.store().set_item_tags(id, tags, now_unix_ms())?)
    }

    /// Lists all active `#tags` attached to `id` sorted alphabetically.
    pub fn list_item_tags(&self, id: ClipItemId) -> Result<Vec<String>, ClipboardXError> {
        Ok(self.store().list_item_tags(id)?)
    }

    /// Lists every active `#tag` across the repository paired with its active clip count.
    pub fn list_all_tags(&self) -> Result<Vec<TagSummary>, ClipboardXError> {
        Ok(self.store().list_all_tags()?)
    }

    /// Queries live metrics for the two-stage `pending_eviction` buffer.
    pub fn pending_eviction_stats(&self) -> Result<PendingEvictionStats, ClipboardXError> {
        Ok(self.store().pending_eviction_stats()?)
    }

    /// Losslessly restores all entries currently inside the `pending_eviction` buffer back to
    /// `active` status with every `1:N` format and CAS blob preserved.
    pub fn restore_all_pending_eviction(&self) -> Result<usize, ClipboardXError> {
        Ok(self.store().restore_all_pending_eviction(now_unix_ms())?)
    }

    /// Losslessly restores a single `pending_eviction` item back to `active` status.
    pub fn restore_pending_eviction_item(&self, id: ClipItemId) -> Result<bool, ClipboardXError> {
        Ok(self
            .store()
            .restore_pending_eviction_item(id, now_unix_ms())?)
    }

    /// Immediately tombstones all `pending_eviction` entries and garbage-collects unreferenced blobs.
    pub fn purge_pending_eviction_now(&self) -> Result<usize, ClipboardXError> {
        Ok(self.store().purge_pending_eviction_now(now_unix_ms())?)
    }

    /// Executes a SQLite-backed summary query with full `tag:` `AND/OR` pushdown, bounded `/regex/`
    /// cursor streaming, and global subsequence fallback for short queries without direct hits.
    pub fn query_summaries_with_search_context(
        &self,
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

        // 1. Pure unparsed browse path (no keywords, no regex, no app/tag/conflicting-type filters).
        if parsed.free_text.is_empty()
            && parsed.regex_pattern.is_none()
            && parsed.app_filter.is_none()
            && parsed.tag_filters.is_empty()
            && !type_conflict
        {
            let mut rows = self.store().query_summary_rows_only(
                effective_tab,
                group_id,
                exclude_favorites,
                limit,
            )?;
            self.restore_legacy_summary_previews(&mut rows)?;
            return Ok(rows);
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
            let Some(re) = compile_safe_regex(pat) else {
                return Ok(Vec::new());
            };
            self.store()
                .scan_search_candidates_matching(spec, |cand| regex_matches_candidate(&re, cand))?
        } else if parsed.free_text.is_empty() {
            self.store().query_direct_candidates(ColdSearchQuery {
                limit: if type_conflict { spec.limit } else { limit },
                ..spec
            })?
        } else {
            let direct = self.store().query_direct_candidates(ColdSearchQuery {
                free_text: &parsed.free_text,
                ..spec
            })?;
            let mut ranked_direct = rank_cold_candidates(direct, &parsed, ctx, limit);
            if !ranked_direct.is_empty() || parsed.free_text.trim().chars().count() > 24 {
                self.restore_legacy_summary_previews(&mut ranked_direct)?;
                return Ok(ranked_direct);
            }

            // Full-store streaming subsequence fuzzy fallback when FTS5/LIKE recall yields zero hits.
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

            self.store().scan_search_candidates_matching(spec, |cand| {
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

        let mut ranked = rank_cold_candidates(candidates, &parsed, ctx, limit);
        self.restore_legacy_summary_previews(&mut ranked)?;
        Ok(ranked)
    }
}

fn rank_cold_candidates(
    candidates: Vec<SearchCandidate>,
    parsed: &crate::search::ParsedQuery,
    ctx: SearchContext<'_>,
    limit: usize,
) -> Vec<ClipSummary> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let base_now_ms = if ctx.now_ms > 0 {
        ctx.now_ms
    } else {
        now_unix_ms()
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

    use cbx_model::{
        AppConfig, CapturedClipboardEvent, ClipboardPayload, RetentionPolicy, SecretStore,
        StorageError, TagSummary,
    };
    use cbx_storage::{BlobStore, HistoryStore, VaultStore};
    use zeroize::Zeroizing;

    use super::*;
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
                "cbx_svc_tags_{label}_{}_{}",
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
        let service = ClipboardService::new(store);
        let vault = VaultService::new(
            VaultStore::new(dir.0.join("vault.db")),
            Arc::new(DummySecretStore),
        );

        let cfg = AppConfig {
            retention: RetentionPolicy {
                max_days: 0,
                max_items: 1,
                max_item_bytes: 1024 * 1024,
            },
            ..Default::default()
        };

        let engine = CoreEngine::with_options(service, vault, cfg, 4, None)?;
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

        // Tag `id1` with `#work` and `#Rust` -> snapshot exposes `all_tags` and exempts `id1`.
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

        // `max_items = 1` prunes unprotected `id2` into `pending_eviction` while keeping `id1` & `id3`.
        assert_eq!(actor.prune_retention()?, 1);
        let snap_pruned = actor.current_snapshot();
        assert_eq!(snap_pruned.pending_eviction.item_count, 1);
        assert_eq!(snap_pruned.total_clip_count, 2);
        let pruned_ids: Vec<ClipItemId> = snap_pruned.clips.iter().map(|c| c.id).collect();
        assert_eq!(pruned_ids, vec![id3, id1]);

        // Restoring pending eviction rehydrates `HotIndex` and brings `id2` right back into the snapshot.
        assert_eq!(actor.restore_all_pending_eviction()?, 1);
        let snap_restored = actor.current_snapshot();
        assert_eq!(snap_restored.pending_eviction.item_count, 0);
        assert_eq!(snap_restored.total_clip_count, 3);
        let restored_ids: Vec<ClipItemId> = snap_restored.clips.iter().map(|c| c.id).collect();
        assert_eq!(restored_ids, vec![id3, id2, id1]);

        // Re-prune and purge buffer immediately.
        assert_eq!(actor.prune_retention()?, 1);
        assert_eq!(actor.purge_pending_eviction_now()?, 1);
        let snap_purged = actor.current_snapshot();
        assert_eq!(snap_purged.pending_eviction.item_count, 0);
        assert_eq!(snap_purged.total_clip_count, 2);

        // Remove `#Rust` tag and verify `all_tags` updates cleanly.
        assert_eq!(actor.remove_item_tag(id1, "rust")?, vec!["work".to_owned()]);
        assert_eq!(actor.current_snapshot().all_tags.len(), 1);

        actor.shutdown();
        Ok(())
    }
}
