//! Read-side projections, hot-index hydration, FTS5 + Unicode `LIKE` search queries,
//! cold payload loading, and archive export queries for [`HistoryStore`].

use std::collections::HashMap;

use cbx_model::{
    ClipItem, ClipItemId, ClipKind, ClipSummary, FilterTab, GroupId, SmartSubtype, StorageError,
};
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::history_formats::load_format_descriptors_conn;
use crate::history_repo::HistoryStore;

/// Shared 22-column SQL projection (`0..=21`) mapping `clip_items c` onto [`ClipSummary`].
pub(crate) const SUMMARY_SELECT_COLUMNS: &str = "
    c.id, c.content_hash, c.kind, c.detected_subtype, c.detected_lang,
    c.preview_text, c.alias, c.ocr_text, c.thumb_ref, c.source_app_name,
    c.is_pinned, c.group_id, c.use_count, c.byte_size, c.meta_json,
    c.created_at, c.updated_at, c.pin_order,
    COALESCE(c.sync_uuid, ''),
    c.derived_text,
    EXISTS(
        SELECT 1 FROM item_formats f
        WHERE f.item_id = c.id AND f.tier = 'native_raw'
    ),
    (
        SELECT GROUP_CONCAT(tag_name, char(31))
        FROM (
            SELECT t.name AS tag_name
            FROM item_tags it
            JOIN tags t ON t.id = it.tag_id
            WHERE it.item_id = c.id
            ORDER BY t.name ASC
        )
    )
";

/// Candidate row returned for full-text, pinyin, regex, frecency, and fuzzy search ranking.
#[derive(Debug, Clone)]
pub struct SearchCandidate {
    pub summary: ClipSummary,
    pub search_text: String,
    pub pinyin_index: String,
    pub paste_count: u32,
    pub last_pasted_at_ms: Option<i64>,
    pub paste_apps_json: String,
}

/// Structured cold-storage query specification pushing tab, group, multi-tag `AND/OR`,
/// source-application, and FTS5/`LIKE` predicates directly into SQLite.
#[derive(Debug, Clone, Copy)]
pub struct ColdSearchQuery<'a> {
    pub tab: FilterTab,
    pub group_id: Option<GroupId>,
    pub free_text: &'a str,
    pub tag_filters: &'a [Vec<String>],
    pub app_filter: Option<&'a str>,
    pub exclude_favorites: bool,
    pub limit: usize,
}

const CANDIDATE_EXTRA_COLUMNS: &str =
    "c.search_text, c.pinyin_index, c.paste_count, c.last_pasted_at, c.paste_apps_json";
const ACTIVE_ORDER_BY: &str =
    "ORDER BY (c.pin_order IS NULL) ASC, c.pin_order ASC, c.updated_at DESC, c.id DESC";

pub(crate) fn collect_mapped_rows<T, P, F>(
    conn: &Connection,
    sql: &str,
    params: P,
    context: &str,
    capacity_hint: usize,
    map_row: F,
) -> Result<Vec<T>, StorageError>
where
    P: rusqlite::Params,
    F: FnMut(&Row<'_>) -> rusqlite::Result<T>,
{
    let mut stmt = conn
        .prepare(sql)
        .map_err(|err| StorageError::Database(format!("prepare {context} failed: {err}")))?;
    let rows = stmt
        .query_map(params, map_row)
        .map_err(|err| StorageError::Database(format!("execute {context} failed: {err}")))?;
    let mut out = Vec::with_capacity(capacity_hint);
    for row in rows {
        out.push(row.map_err(|err| StorageError::Database(err.to_string()))?);
    }
    Ok(out)
}

struct PreparedStructuralFilters {
    clauses: Vec<String>,
    bind_vals: Vec<rusqlite::types::Value>,
    unicode_tag_groups: Vec<Vec<String>>,
    unicode_app_lower: Option<String>,
}

impl PreparedStructuralFilters {
    fn from_spec(spec: ColdSearchQuery<'_>) -> Self {
        let mut clauses = Vec::new();
        let mut bind_vals = Vec::new();
        append_base_filter_clauses(
            spec.tab,
            spec.group_id,
            spec.exclude_favorites,
            &mut clauses,
            &mut bind_vals,
        );

        let mut unicode_tag_groups = Vec::new();
        append_tag_filter_clauses(
            spec.tag_filters,
            &mut clauses,
            &mut bind_vals,
            &mut unicode_tag_groups,
        );

        let mut unicode_app_lower = None;
        append_app_filter_clause(
            spec.app_filter,
            &mut clauses,
            &mut bind_vals,
            &mut unicode_app_lower,
        );

        Self {
            clauses,
            bind_vals,
            unicode_tag_groups,
            unicode_app_lower,
        }
    }

    fn matches_unicode_post_filters(&self, cand: &SearchCandidate) -> bool {
        if let Some(ref app_sub) = self.unicode_app_lower
            && !cand
                .summary
                .source_app_name
                .as_deref()
                .is_some_and(|n| n.to_lowercase().contains(app_sub))
        {
            return false;
        }
        self.unicode_tag_groups.is_empty()
            || candidate_matches_unicode_tag_groups(cand, &self.unicode_tag_groups)
    }
}

/// Estimates the heap footprint in bytes of a resident [`SearchCandidate`] for bounded hot-index
/// hydration and eviction.
pub fn estimate_search_candidate_bytes(cand: &SearchCandidate) -> usize {
    let summary = &cand.summary;
    let tag_bytes: usize = summary.tags.iter().map(String::len).sum();
    cand.search_text
        .len()
        .saturating_add(cand.pinyin_index.len())
        .saturating_add(summary.preview_text.len())
        .saturating_add(summary.ocr_text.len())
        .saturating_add(summary.meta_json.len())
        .saturating_add(summary.alias.len())
        .saturating_add(summary.derived_text.as_deref().map_or(0, str::len))
        .saturating_add(tag_bytes)
        .saturating_add(256)
}

impl HistoryStore {
    /// Efficiently loads up to `limit` active hot-index candidates ordered by independent top-pin
    /// order first and then `updated_at DESC`, omitting cold `payload_inline` columns for fast
    /// startup hydration.
    pub fn load_hot_candidates(&self, limit: usize) -> Result<Vec<SearchCandidate>, StorageError> {
        self.load_hot_candidates_budgeted(limit, usize::MAX)
    }

    /// Streams active hot-index candidates ordered by `ACTIVE_ORDER_BY`, stopping as soon as
    /// `limit` rows have been collected or the accumulated estimated candidate heap size reaches
    /// `max_bytes` (always retaining at least one ordinary row when present).
    pub fn load_hot_candidates_budgeted(
        &self,
        limit: usize,
        max_bytes: usize,
    ) -> Result<Vec<SearchCandidate>, StorageError> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let conn = self.lock_conn()?;
        let sql = format!(
            "SELECT {SUMMARY_SELECT_COLUMNS}, {CANDIDATE_EXTRA_COLUMNS}
             FROM clip_items c
             WHERE c.lifecycle_state = 'active'
             {ACTIVE_ORDER_BY}
             LIMIT ?1"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|err| StorageError::Database(format!("load_hot_candidates failed: {err}")))?;
        let rows = stmt
            .query_map(params![limit as i64], map_search_candidate_row)
            .map_err(|err| StorageError::Database(format!("load_hot_candidates failed: {err}")))?;

        let mut out = Vec::with_capacity(limit.min(512));
        let mut used_bytes = 0usize;
        let mut ordinary_count = 0usize;
        for row in rows {
            let cand = row.map_err(|err| StorageError::Database(err.to_string()))?;
            let is_ordinary = cand.summary.pin_order.is_none()
                && !cand.summary.is_pinned
                && cand.summary.group_id.is_none()
                && cand.summary.tags.is_empty();
            let est = estimate_search_candidate_bytes(&cand);
            if is_ordinary && ordinary_count >= 1 && used_bytes.saturating_add(est) > max_bytes {
                break;
            }
            used_bytes = used_bytes.saturating_add(est);
            if is_ordinary {
                ordinary_count += 1;
            }
            out.push(cand);
        }
        Ok(out)
    }

    /// Loads every protected active candidate (top-pinned, favorited, grouped, or `#tagged`) in a
    /// single indexed query so [`crate::HistoryStore`] startup hydration preserves 100% of old
    /// protected entries even when total database rows far exceed the hot-index soft cap.
    pub fn load_protected_hot_candidates(&self) -> Result<Vec<SearchCandidate>, StorageError> {
        let conn = self.lock_conn()?;
        let sql = format!(
            "SELECT {SUMMARY_SELECT_COLUMNS}, {CANDIDATE_EXTRA_COLUMNS}
             FROM clip_items c
             WHERE c.lifecycle_state = 'active'
               AND (
                   c.is_pinned != 0
                   OR c.pin_order IS NOT NULL
                   OR c.group_id IS NOT NULL
                   OR EXISTS (SELECT 1 FROM item_tags it WHERE it.item_id = c.id)
               )
             {ACTIVE_ORDER_BY}"
        );
        collect_mapped_rows(
            &conn,
            &sql,
            [],
            "load_protected_hot_candidates",
            0,
            map_search_candidate_row,
        )
    }

    /// Queries lightweight list summaries filtered by tab, optional group, and optional query.
    pub fn query_summaries(
        &self,
        tab: FilterTab,
        group_id: Option<GroupId>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<ClipSummary>, StorageError> {
        let trimmed = query.trim();
        let exclude_favorites = tab == FilterTab::All && group_id.is_none() && trimmed.is_empty();
        if trimmed.is_empty() {
            return self.query_summary_rows_only(tab, group_id, exclude_favorites, limit);
        }
        let candidates =
            self.query_search_candidates(tab, group_id, trimmed, exclude_favorites, limit)?;
        Ok(candidates.into_iter().map(|c| c.summary).collect())
    }

    /// Lightweight summary-only query path for empty searches that omits `search_text`,
    /// `pinyin_index`, and `paste_apps_json` columns to avoid allocating large full-text payloads
    /// when rendering the main list.
    pub fn query_summary_rows_only(
        &self,
        tab: FilterTab,
        group_id: Option<GroupId>,
        exclude_favorites: bool,
        limit: usize,
    ) -> Result<Vec<ClipSummary>, StorageError> {
        if tab == FilterTab::Accounts || limit == 0 {
            return Ok(Vec::new());
        }

        let conn = self.lock_conn()?;
        let mut clauses = Vec::new();
        let mut bind_vals: Vec<rusqlite::types::Value> = Vec::new();
        append_base_filter_clauses(
            tab,
            group_id,
            exclude_favorites,
            &mut clauses,
            &mut bind_vals,
        );

        let where_sql = format!("WHERE {}", clauses.join(" AND "));
        bind_vals.push(rusqlite::types::Value::Integer(limit as i64));
        let limit_idx = bind_vals.len();

        let sql = format!(
            "SELECT {SUMMARY_SELECT_COLUMNS}
             FROM clip_items c
             {where_sql}
             {ACTIVE_ORDER_BY}
             LIMIT ?{limit_idx}"
        );
        collect_mapped_rows(
            &conn,
            &sql,
            rusqlite::params_from_iter(bind_vals),
            "summary_rows_only",
            0,
            map_summary_row,
        )
    }

    /// Loads `search_text` payloads for a batch of active item IDs to restore clean previews
    /// for legacy rows that persisted masked previews in `clip_items.preview_text`.
    pub fn search_texts_by_id(
        &self,
        ids: &[ClipItemId],
    ) -> Result<HashMap<ClipItemId, String>, StorageError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let conn = self.lock_conn()?;
        let mut out = HashMap::with_capacity(ids.len());
        for chunk in ids.chunks(200) {
            let placeholders = (1..=chunk.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql =
                format!("SELECT id, search_text FROM clip_items WHERE id IN ({placeholders})");
            let bind_vals: Vec<rusqlite::types::Value> = chunk
                .iter()
                .map(|id| rusqlite::types::Value::Integer(id.0))
                .collect();
            let mut stmt = conn.prepare(&sql).map_err(|err| {
                StorageError::Database(format!("prepare search_texts_by_id failed: {err}"))
            })?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(bind_vals), |row| {
                    Ok((ClipItemId(row.get(0)?), row.get::<_, String>(1)?))
                })
                .map_err(|err| {
                    StorageError::Database(format!("execute search_texts_by_id failed: {err}"))
                })?;
            for row in rows {
                let (id, text) = row.map_err(|err| StorageError::Database(err.to_string()))?;
                out.insert(id, text);
            }
        }
        Ok(out)
    }

    /// Returns the exact 0-based row index of `id` inside the unfiltered timeline ordered by
    /// `ACTIVE_ORDER_BY` for `(tab, exclude_favorites)`, or `Ok(None)` if the item is missing,
    /// inactive, or excluded by `(tab, exclude_favorites)`.
    pub fn locate_clip_timeline_index(
        &self,
        id: ClipItemId,
        tab: FilterTab,
        exclude_favorites: bool,
    ) -> Result<Option<usize>, StorageError> {
        if tab == FilterTab::Accounts {
            return Ok(None);
        }

        let conn = self.lock_conn()?;
        let mut target_clauses = Vec::new();
        let mut target_binds: Vec<rusqlite::types::Value> = Vec::new();
        append_base_filter_clauses(
            tab,
            None,
            exclude_favorites,
            &mut target_clauses,
            &mut target_binds,
        );
        target_binds.push(rusqlite::types::Value::Integer(id.0));
        let id_bind_idx = target_binds.len();
        target_clauses.push(format!("c.id = ?{id_bind_idx}"));

        let target_sql = format!(
            "SELECT c.pin_order, c.updated_at FROM clip_items c WHERE {}",
            target_clauses.join(" AND ")
        );
        let target: Option<(Option<i64>, i64)> = conn
            .query_row(
                &target_sql,
                rusqlite::params_from_iter(target_binds.iter()),
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|err| {
                StorageError::Database(format!("locate_clip_timeline_index target failed: {err}"))
            })?;
        let Some((pin_order, updated_at)) = target else {
            return Ok(None);
        };

        let mut rank_clauses = Vec::new();
        let mut rank_binds: Vec<rusqlite::types::Value> = Vec::new();
        append_base_filter_clauses(
            tab,
            None,
            exclude_favorites,
            &mut rank_clauses,
            &mut rank_binds,
        );
        if let Some(po) = pin_order {
            rank_binds.push(rusqlite::types::Value::Integer(po));
            let po_idx = rank_binds.len();
            rank_binds.push(rusqlite::types::Value::Integer(updated_at));
            let upd_idx = rank_binds.len();
            rank_binds.push(rusqlite::types::Value::Integer(id.0));
            let cid_idx = rank_binds.len();
            rank_clauses.push(format!(
                "(c.pin_order IS NOT NULL AND (c.pin_order < ?{po_idx} OR (c.pin_order = ?{po_idx} AND (c.updated_at > ?{upd_idx} OR (c.updated_at = ?{upd_idx} AND c.id > ?{cid_idx})))))"
            ));
        } else {
            rank_binds.push(rusqlite::types::Value::Integer(updated_at));
            let upd_idx = rank_binds.len();
            rank_binds.push(rusqlite::types::Value::Integer(id.0));
            let cid_idx = rank_binds.len();
            rank_clauses.push(format!(
                "(c.pin_order IS NOT NULL OR c.updated_at > ?{upd_idx} OR (c.updated_at = ?{upd_idx} AND c.id > ?{cid_idx}))"
            ));
        }

        let rank_sql = format!(
            "SELECT COUNT(*) FROM clip_items c WHERE {}",
            rank_clauses.join(" AND ")
        );
        let before_count: i64 = conn
            .query_row(
                &rank_sql,
                rusqlite::params_from_iter(rank_binds.iter()),
                |row| row.get(0),
            )
            .map_err(|err| {
                StorageError::Database(format!("locate_clip_timeline_index rank failed: {err}"))
            })?;
        Ok(Some(before_count.max(0) as usize))
    }

    /// Returns `true` when at least one unprotected active OTP item currently exists, allowing
    /// background maintenance loops to skip periodic OTP expiration scans during idle periods.
    pub fn has_active_otp_items(&self) -> Result<bool, StorageError> {
        let conn = self.lock_conn()?;
        let exists: i64 = conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM clip_items
                    WHERE lifecycle_state = 'active'
                      AND is_pinned = 0
                      AND pin_order IS NULL
                      AND group_id IS NULL
                      AND meta_json LIKE '%\"is_otp\":true%'
                )",
                [],
                |row| row.get(0),
            )
            .map_err(|err| StorageError::Database(format!("has_active_otp_items failed: {err}")))?;
        Ok(exists != 0)
    }

    /// Queries full active search candidates (including full `search_text` and `pinyin_index`)
    /// using direct SQL FTS5 prefix matching and escaped multi-token `LIKE` recall.
    ///
    /// Global subsequence fuzzy fallback is coordinated in `cbx-engine` via
    /// [`Self::scan_search_candidates_matching`] so storage queries never return truncated
    /// recent-row samples.
    pub fn query_search_candidates(
        &self,
        tab: FilterTab,
        group_id: Option<GroupId>,
        query: &str,
        exclude_favorites: bool,
        limit: usize,
    ) -> Result<Vec<SearchCandidate>, StorageError> {
        self.query_direct_candidates(ColdSearchQuery {
            tab,
            group_id,
            free_text: query,
            tag_filters: &[],
            app_filter: None,
            exclude_favorites,
            limit,
        })
    }

    /// Returns direct SQL matches without any recent-row sample. The engine ranks fuzzy matches globally.
    pub fn query_direct_candidates(
        &self,
        mut spec: ColdSearchQuery<'_>,
    ) -> Result<Vec<SearchCandidate>, StorageError> {
        if spec.tab == FilterTab::Accounts || spec.limit == 0 {
            return Ok(Vec::new());
        }
        spec.free_text = spec.free_text.trim();
        let conn = self.lock_conn()?;
        self.run_candidate_query(&conn, spec)
    }

    /// Streams all active candidates matching SQL-pushed structural filters (`tab`, `group_id`,
    /// `tag_filters`, `app_filter`, `exclude_favorites`) through `predicate`, collecting up to
    /// `spec.limit` matching rows without materializing non-matching candidates in memory.
    pub fn scan_search_candidates_matching(
        &self,
        spec: ColdSearchQuery<'_>,
        mut predicate: impl FnMut(&SearchCandidate) -> bool,
    ) -> Result<Vec<SearchCandidate>, StorageError> {
        if spec.tab == FilterTab::Accounts || spec.limit == 0 {
            return Ok(Vec::new());
        }

        let conn = self.lock_conn()?;
        let filters = PreparedStructuralFilters::from_spec(spec);
        let where_sql = format!("WHERE {}", filters.clauses.join(" AND "));
        let sql = format!(
            "SELECT {SUMMARY_SELECT_COLUMNS}, {CANDIDATE_EXTRA_COLUMNS}
             FROM clip_items c
             {where_sql}
             {ACTIVE_ORDER_BY}"
        );

        let mut stmt = conn
            .prepare(&sql)
            .map_err(|err| StorageError::Database(format!("prepare scan query failed: {err}")))?;
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(filters.bind_vals.iter()),
                map_search_candidate_row,
            )
            .map_err(|err| StorageError::Database(format!("execute scan query failed: {err}")))?;

        let mut out = Vec::new();
        for row in rows {
            let cand = row.map_err(|err| StorageError::Database(err.to_string()))?;
            if filters.matches_unicode_post_filters(&cand) && predicate(&cand) {
                out.push(cand);
                if out.len() >= spec.limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    fn run_candidate_query(
        &self,
        conn: &Connection,
        spec: ColdSearchQuery<'_>,
    ) -> Result<Vec<SearchCandidate>, StorageError> {
        let mut filters = PreparedStructuralFilters::from_spec(spec);
        let trimmed_query = spec.free_text;
        let mut unicode_tokens_lower: Vec<String> = Vec::new();
        if !trimmed_query.is_empty() {
            let tokens: Vec<&str> = trimmed_query
                .split_whitespace()
                .filter(|t| !t.is_empty())
                .take(8)
                .collect();

            let has_unicode_case_folding = tokens.iter().any(|t| has_non_ascii_cased_char(t));
            if has_unicode_case_folding {
                // SQLite `LIKE` is ASCII-only case-insensitive: keep SQL pre-filtering for tokens
                // without non-ASCII cased letters, and filter non-ASCII cased tokens in Rust using
                // full Unicode `.to_lowercase()` so queries like `Ä`/`É`/`Привет` never miss rows.
                let mut ascii_like_clauses = Vec::new();
                for tok in &tokens {
                    if has_non_ascii_cased_char(tok) {
                        unicode_tokens_lower.push(tok.to_lowercase());
                    } else {
                        ascii_like_clauses
                            .push(build_single_token_like_clause(tok, &mut filters.bind_vals));
                    }
                }
                if !ascii_like_clauses.is_empty() {
                    filters
                        .clauses
                        .push(format!("({})", ascii_like_clauses.join(" AND ")));
                }
            } else {
                let mut token_like_clauses = Vec::with_capacity(tokens.len());
                for tok in &tokens {
                    token_like_clauses
                        .push(build_single_token_like_clause(tok, &mut filters.bind_vals));
                }
                let combined_like = token_like_clauses.join(" AND ");

                if let Some(fts_expr) = build_fts5_match_expr(&tokens) {
                    filters
                        .bind_vals
                        .push(rusqlite::types::Value::Text(fts_expr));
                    let fts_idx = filters.bind_vals.len();
                    filters.clauses.push(format!(
                        "(c.id IN (SELECT rowid FROM clip_items_fts WHERE clip_items_fts MATCH ?{fts_idx}) OR ({combined_like}))"
                    ));
                } else if !combined_like.is_empty() {
                    filters.clauses.push(format!("({combined_like})"));
                }
            }
        }

        let where_sql = format!("WHERE {}", filters.clauses.join(" AND "));
        let needs_rust_post_filter = !unicode_tokens_lower.is_empty()
            || !filters.unicode_tag_groups.is_empty()
            || filters.unicode_app_lower.is_some();
        let limit_sql = if !needs_rust_post_filter {
            filters
                .bind_vals
                .push(rusqlite::types::Value::Integer(spec.limit as i64));
            format!("LIMIT ?{}", filters.bind_vals.len())
        } else {
            String::new()
        };

        let sql = format!(
            "SELECT {SUMMARY_SELECT_COLUMNS}, {CANDIDATE_EXTRA_COLUMNS}
             FROM clip_items c
             {where_sql}
             {ACTIVE_ORDER_BY}
             {limit_sql}"
        );

        let mut stmt = conn
            .prepare(&sql)
            .map_err(|err| StorageError::Database(format!("prepare query failed: {err}")))?;
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(filters.bind_vals.iter()),
                map_search_candidate_row,
            )
            .map_err(|err| StorageError::Database(format!("execute query failed: {err}")))?;

        let mut out = Vec::new();
        for row in rows {
            let cand = row.map_err(|err| StorageError::Database(err.to_string()))?;
            if filters.matches_unicode_post_filters(&cand)
                && (unicode_tokens_lower.is_empty()
                    || candidate_matches_unicode_tokens(&cand, &unicode_tokens_lower))
            {
                out.push(cand);
                if out.len() >= spec.limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Loads total active history item count for the filter strip counter.
    pub fn total_count(&self) -> Result<u64, StorageError> {
        let conn = self.lock_conn()?;
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM clip_items WHERE lifecycle_state = 'active'",
                [],
                |r| r.get(0),
            )
            .map_err(|err| StorageError::Database(format!("count query failed: {err}")))?;
        Ok(count.max(0) as u64)
    }

    /// Loads a full active item by ID, reading inline/blob metadata and `1:N` format descriptors.
    pub fn get_item(&self, id: ClipItemId) -> Result<ClipItem, StorageError> {
        let conn = self.lock_conn()?;
        let sql = format!(
            "SELECT {SUMMARY_SELECT_COLUMNS},
                    c.search_text, c.payload_inline, c.blob_ref
             FROM clip_items c
             WHERE c.id = ?1 AND c.lifecycle_state = 'active'"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|err| StorageError::Database(format!("prepare get_item failed: {err}")))?;

        let item_opt = stmt
            .query_row(params![id.0], map_clip_item_row)
            .optional()
            .map_err(|err| StorageError::Database(format!("get_item failed: {err}")))?;

        let mut item = item_opt.ok_or_else(|| StorageError::NotFound(id.to_string()))?;
        item.formats = load_format_descriptors_conn(&conn, id.0)?;
        Ok(item)
    }

    /// Returns distinct thumbnail blob hashes currently referenced by active `clip_items`.
    pub fn distinct_thumb_refs(&self) -> Result<Vec<String>, StorageError> {
        let conn = self.lock_conn()?;
        collect_mapped_rows(
            &conn,
            "SELECT DISTINCT thumb_ref
             FROM clip_items
             WHERE lifecycle_state = 'active' AND thumb_ref IS NOT NULL",
            [],
            "distinct_thumb_refs",
            0,
            |r| r.get::<_, String>(0),
        )
    }

    /// Exports all active stored history items with inline payloads, blob references, and format descriptors.
    pub fn export_all_items(&self) -> Result<Vec<ClipItem>, StorageError> {
        let conn = self.lock_conn()?;
        let sql = format!(
            "SELECT {SUMMARY_SELECT_COLUMNS},
                    c.search_text, c.payload_inline, c.blob_ref
             FROM clip_items c
             WHERE c.lifecycle_state = 'active'
             ORDER BY (c.pin_order IS NULL) ASC, c.pin_order ASC, c.updated_at ASC"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|err| StorageError::Database(format!("export prepare failed: {err}")))?;

        let rows = stmt
            .query_map([], map_clip_item_row)
            .map_err(|err| StorageError::Database(format!("export query failed: {err}")))?;

        let mut out = Vec::new();
        for row in rows {
            let mut item = row.map_err(|err| StorageError::Database(err.to_string()))?;
            item.formats = load_format_descriptors_conn(&conn, item.summary.id.0)?;
            out.push(item);
        }
        Ok(out)
    }
}

pub(crate) fn map_summary_row(row: &Row<'_>) -> rusqlite::Result<ClipSummary> {
    let kind_str: String = row.get(2)?;
    let subtype_str: String = row.get(3)?;
    let group_id_opt: Option<i64> = row.get(11)?;
    let is_pinned: i64 = row.get(10)?;
    let use_count: i64 = row.get(12)?;
    let byte_size: i64 = row.get(13)?;
    let pin_order: Option<i64> = row.get(17)?;
    let sync_uuid: String = row.get(18)?;
    let derived_text: Option<String> = row.get(19)?;
    let has_native_int: i64 = row.get(20)?;
    let joined_tags: Option<String> = row.get(21)?;
    let tags = joined_tags
        .map(|s| {
            s.split('\x1F')
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    Ok(ClipSummary {
        id: ClipItemId(row.get(0)?),
        content_hash: row.get(1)?,
        kind: ClipKind::parse(&kind_str).unwrap_or(ClipKind::Text),
        subtype: SmartSubtype::parse(&subtype_str),
        detected_lang: row.get(4)?,
        preview_text: row.get(5)?,
        alias: row.get(6)?,
        ocr_text: row.get(7)?,
        thumb_ref: row.get(8)?,
        source_app_name: row.get(9)?,
        is_pinned: is_pinned != 0,
        pin_order,
        group_id: group_id_opt.map(GroupId),
        use_count: use_count.max(0) as u32,
        byte_size: byte_size.max(0) as u64,
        meta_json: row.get(14)?,
        created_at_ms: row.get(15)?,
        updated_at_ms: row.get(16)?,
        sync_uuid,
        derived_text,
        has_native_formats: has_native_int != 0,
        tags,
        match_snippet: None,
    })
}

fn map_search_candidate_row(row: &Row<'_>) -> rusqlite::Result<SearchCandidate> {
    let summary = map_summary_row(row)?;
    let search_text: String = row.get(22)?;
    let pinyin_index: String = row.get(23)?;
    let paste_count: i64 = row.get(24)?;
    let last_pasted_at_ms: Option<i64> = row.get(25)?;
    let paste_apps_json: String = row.get(26)?;
    Ok(SearchCandidate {
        summary,
        search_text,
        pinyin_index,
        paste_count: paste_count.max(0) as u32,
        last_pasted_at_ms,
        paste_apps_json,
    })
}

fn map_clip_item_row(row: &Row<'_>) -> rusqlite::Result<ClipItem> {
    let summary = map_summary_row(row)?;
    let search_text: String = row.get(22)?;
    let full_text = summary.derived_text.clone().unwrap_or(search_text);
    let payload_inline: Option<String> = row.get(23)?;
    let blob_ref: Option<String> = row.get(24)?;
    Ok(ClipItem {
        summary,
        full_text,
        payload_inline,
        blob_ref,
        formats: Vec::new(),
    })
}

fn append_base_filter_clauses(
    tab: FilterTab,
    group_id: Option<GroupId>,
    exclude_favorites: bool,
    clauses: &mut Vec<String>,
    bind_vals: &mut Vec<rusqlite::types::Value>,
) {
    clauses.push("c.lifecycle_state = 'active'".to_owned());

    match tab {
        FilterTab::All | FilterTab::Accounts => {}
        FilterTab::Text => clauses.push("(c.kind = 'text' OR c.kind = 'rich_text')".to_owned()),
        FilterTab::Image => clauses.push("c.kind = 'image'".to_owned()),
        FilterTab::Code => {
            clauses.push(
                "(c.detected_subtype = 'code' OR c.detected_subtype = 'json' OR c.detected_subtype = 'jwt')"
                    .to_owned(),
            );
        }
        FilterTab::Color => clauses.push("c.detected_subtype = 'color'".to_owned()),
        FilterTab::Files => clauses.push("c.kind = 'files'".to_owned()),
        FilterTab::Favorites => clauses.push("c.is_pinned = 1".to_owned()),
    }

    if exclude_favorites {
        clauses.push("c.is_pinned = 0".to_owned());
    }

    if let Some(gid) = group_id {
        bind_vals.push(rusqlite::types::Value::Integer(gid.0));
        clauses.push(format!("c.group_id = ?{}", bind_vals.len()));
    }
}

fn build_single_token_like_clause(
    tok: &str,
    bind_vals: &mut Vec<rusqlite::types::Value>,
) -> String {
    let escaped = escape_like_token(tok);
    let like_pattern = format!("%{escaped}%");
    bind_vals.push(rusqlite::types::Value::Text(like_pattern));
    let idx = bind_vals.len();

    let tag_stripped = tok.trim_start_matches('#');
    let tag_idx = if tag_stripped != tok && !tag_stripped.is_empty() {
        let escaped_tag = escape_like_token(tag_stripped);
        bind_vals.push(rusqlite::types::Value::Text(format!("%{escaped_tag}%")));
        bind_vals.len()
    } else {
        idx
    };

    format!(
        "(c.search_text LIKE ?{idx} ESCAPE '\\' OR COALESCE(c.derived_text, '') LIKE ?{idx} ESCAPE '\\' OR c.alias LIKE ?{idx} ESCAPE '\\' OR c.pinyin_index LIKE ?{idx} ESCAPE '\\' OR c.ocr_text LIKE ?{idx} ESCAPE '\\' OR COALESCE(c.source_app_name, '') LIKE ?{idx} ESCAPE '\\' OR EXISTS (SELECT 1 FROM item_tags it JOIN tags t ON t.id = it.tag_id WHERE it.item_id = c.id AND t.name LIKE ?{tag_idx} ESCAPE '\\'))"
    )
}

fn append_tag_filter_clauses(
    tag_filters: &[Vec<String>],
    clauses: &mut Vec<String>,
    bind_vals: &mut Vec<rusqlite::types::Value>,
    unicode_tag_groups: &mut Vec<Vec<String>>,
) {
    for group in tag_filters {
        if group.is_empty() {
            continue;
        }
        if group.iter().any(|t| has_non_ascii_cased_char(t)) {
            unicode_tag_groups.push(group.iter().map(|t| t.to_lowercase()).collect());
            continue;
        }
        let mut placeholders = Vec::with_capacity(group.len());
        for tag in group {
            bind_vals.push(rusqlite::types::Value::Text(tag.to_ascii_lowercase()));
            placeholders.push(format!("?{}", bind_vals.len()));
        }
        clauses.push(format!(
            "EXISTS (SELECT 1 FROM item_tags it JOIN tags t ON t.id = it.tag_id WHERE it.item_id = c.id AND LOWER(t.name) IN ({}))",
            placeholders.join(", ")
        ));
    }
}

fn append_app_filter_clause(
    app_filter: Option<&str>,
    clauses: &mut Vec<String>,
    bind_vals: &mut Vec<rusqlite::types::Value>,
    unicode_app_lower: &mut Option<String>,
) {
    let Some(app_raw) = app_filter.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    if has_non_ascii_cased_char(app_raw) {
        *unicode_app_lower = Some(app_raw.to_lowercase());
    } else {
        let escaped = escape_like_token(app_raw);
        bind_vals.push(rusqlite::types::Value::Text(format!("%{escaped}%")));
        let idx = bind_vals.len();
        clauses.push(format!(
            "COALESCE(c.source_app_name, '') LIKE ?{idx} ESCAPE '\\'"
        ));
    }
}

fn candidate_matches_unicode_tag_groups(
    cand: &SearchCandidate,
    unicode_tag_groups: &[Vec<String>],
) -> bool {
    if cand.summary.tags.is_empty() {
        return false;
    }
    let item_tags_lower: Vec<String> = cand.summary.tags.iter().map(|t| t.to_lowercase()).collect();
    unicode_tag_groups
        .iter()
        .all(|or_group| or_group.iter().any(|want| item_tags_lower.contains(want)))
}

pub(crate) fn has_non_ascii_cased_char(s: &str) -> bool {
    s.chars()
        .any(|c| !c.is_ascii() && c.to_lowercase().ne(c.to_uppercase()))
}

fn candidate_matches_unicode_tokens(cand: &SearchCandidate, tokens_lower: &[String]) -> bool {
    let search_l = cand.search_text.to_lowercase();
    let derived_l = cand
        .summary
        .derived_text
        .as_deref()
        .unwrap_or("")
        .to_lowercase();
    let preview_l = cand.summary.preview_text.to_lowercase();
    let alias_l = cand.summary.alias.to_lowercase();
    let pinyin_l = cand.pinyin_index.to_lowercase();
    let ocr_l = cand.summary.ocr_text.to_lowercase();
    let app_l = cand
        .summary
        .source_app_name
        .as_deref()
        .unwrap_or("")
        .to_lowercase();
    let tags_l: Vec<String> = cand.summary.tags.iter().map(|t| t.to_lowercase()).collect();

    tokens_lower.iter().all(|tok| {
        let tag_tok = tok.trim_start_matches('#');
        search_l.contains(tok)
            || derived_l.contains(tok)
            || preview_l.contains(tok)
            || alias_l.contains(tok)
            || pinyin_l.contains(tok)
            || ocr_l.contains(tok)
            || app_l.contains(tok)
            || (!tag_tok.is_empty() && tags_l.iter().any(|t| t.contains(tag_tok)))
    })
}

pub(crate) fn escape_like_token(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn build_fts5_match_expr(tokens: &[&str]) -> Option<String> {
    let mut fts_terms = Vec::new();
    for tok in tokens {
        let cleaned: String = tok
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if cleaned.chars().count() >= 2 {
            fts_terms.push(format!("\"{cleaned}\"*"));
        }
    }
    if fts_terms.is_empty() {
        None
    } else {
        Some(fts_terms.join(" AND "))
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use cbx_model::BlobStorePort;

    use super::*;
    use crate::crypto::BlobStore;
    use crate::history_repo::NewClipRecord;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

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
            payload_inline: Some(format!("cold-inline-{text}")),
            blob_ref: None,
            thumb_ref: None,
            meta_json: "{}".to_owned(),
            source_app_name: Some("Editor".to_owned()),
            source_app_id: None,
            byte_size: text.len() as u64,
            timestamp_ms: ts,
            formats: Vec::new(),
        }
    }

    #[test]
    fn unicode_case_folding_search_recalls_cyrillic_greek_and_diacritics() -> TestResult {
        let dir = TempDirGuard::new("unicode_case_fold")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

        let id_ru = store.upsert_item(&sample_text_rec("h_ru", "Привет Мир", 100))?;
        let id_de = store.upsert_item(&sample_text_rec("h_de", "Äpfel und Öl", 200))?;
        let id_fr = store.upsert_item(&sample_text_rec("h_fr", "Éclair Café", 300))?;
        let id_gr = store.upsert_item(&sample_text_rec("h_gr", "ΩMEGA Signal", 400))?;

        // Insert newer noise entries beyond small query limit to verify streaming filter recall.
        for i in 0..15 {
            store.upsert_item(&sample_text_rec(
                &format!("h_noise_{i}"),
                &format!("unrelated ascii entry {i}"),
                1_000 + i,
            ))?;
        }

        let ru_hits = store.query_search_candidates(FilterTab::All, None, "привет", false, 5)?;
        assert_eq!(ru_hits.len(), 1);
        assert_eq!(ru_hits[0].summary.id, id_ru);

        let ru_sub = store.query_search_candidates(FilterTab::All, None, "РИВЕТ", false, 5)?;
        assert_eq!(ru_sub.len(), 1);
        assert_eq!(ru_sub[0].summary.id, id_ru);

        let de_hits = store.query_search_candidates(FilterTab::All, None, "äpfel", false, 5)?;
        assert_eq!(de_hits.len(), 1);
        assert_eq!(de_hits[0].summary.id, id_de);

        let fr_hits = store.query_search_candidates(FilterTab::All, None, "éclair", false, 5)?;
        assert_eq!(fr_hits.len(), 1);
        assert_eq!(fr_hits[0].summary.id, id_fr);

        let gr_hits = store.query_search_candidates(FilterTab::All, None, "ωmega", false, 5)?;
        assert_eq!(gr_hits.len(), 1);
        assert_eq!(gr_hits[0].summary.id, id_gr);

        Ok(())
    }

    #[test]
    fn load_hot_candidates_orders_top_pinned_first_then_updated_desc_and_includes_favorites()
    -> TestResult {
        let dir = TempDirGuard::new("hot_candidates")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

        assert!(store.load_hot_candidates(0)?.is_empty());

        let id_old_pin = store.upsert_item(&sample_text_rec("h_old_pin", "pinned old", 100))?;
        let id_fav = store.upsert_item(&sample_text_rec("h_fav", "favorite item", 200))?;
        let id_recent = store.upsert_item(&sample_text_rec("h_recent", "recent item", 300))?;
        let id_new_pin = store.upsert_item(&sample_text_rec("h_new_pin", "pinned second", 150))?;

        store.pin_item(id_old_pin)?;
        store.pin_item(id_new_pin)?;
        store.toggle_pin(id_fav)?;

        let hot = store.load_hot_candidates(3)?;
        assert_eq!(hot.len(), 3);
        let ids: Vec<ClipItemId> = hot.iter().map(|c| c.summary.id).collect();
        assert_eq!(ids, vec![id_old_pin, id_new_pin, id_recent]);

        let all_hot = store.load_hot_candidates(10)?;
        let all_ids: Vec<ClipItemId> = all_hot.iter().map(|c| c.summary.id).collect();
        assert_eq!(all_ids, vec![id_old_pin, id_new_pin, id_recent, id_fav]);
        assert!(all_hot[3].summary.is_pinned);

        Ok(())
    }

    #[test]
    fn counterexample_query_search_candidates_returns_empty_instead_of_recent_sample() -> TestResult
    {
        let dir = TempDirGuard::new("direct_only_short_query")?;
        let blobs: Arc<dyn BlobStorePort> = Arc::new(BlobStore::new(dir.path().join("blobs"))?);
        let store = HistoryStore::open(&dir.path().join("history.db"), blobs)?;

        let _ = store.upsert_item(&sample_text_rec("h1", "Quantum Xylophone Zebra", 100))?;
        let _ = store.upsert_item(&sample_text_rec("h2", "plain unrelated note", 200))?;

        // Direct storage query must not fabricate a truncated recent-row sample for short queries
        // with zero direct FTS/LIKE hits; global fuzzy recall belongs to cbx-engine.
        let hits = store.query_search_candidates(FilterTab::All, None, "qxz", false, 10)?;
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
            store.upsert_item(&sample_text_rec(
                &format!("h_big_{i}"),
                &format!("{i:04}_{huge_payload}"),
                1_000 + i,
            ))?;
        }

        // Budget of 40 KiB allows at most two ~16 KiB candidates while streaming stops early.
        let budgeted = store.load_hot_candidates_budgeted(100, 40 * 1024)?;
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
            let id = store.upsert_item(&sample_text_rec(
                &format!("h_tl_{i}"),
                &format!("timeline entry {i}"),
                ts,
            ))?;
            ids.push(id);
        }
        // Pin three rows to the top and favorite four rows (including one top-pinned favorite).
        store.pin_item(ids[5])?;
        store.pin_item(ids[22])?;
        store.pin_item(ids[37])?;
        for &fav_idx in &[5_usize, 11, 29, 44] {
            store.toggle_pin(ids[fav_idx])?;
        }

        for (tab, exclude_favorites) in [
            (FilterTab::All, false),
            (FilterTab::All, true),
            (FilterTab::Favorites, false),
            (FilterTab::Text, false),
        ] {
            let ordered = store.query_summary_rows_only(tab, None, exclude_favorites, 200)?;
            for (expected_idx, summary) in ordered.iter().enumerate() {
                let located =
                    store.locate_clip_timeline_index(summary.id, tab, exclude_favorites)?;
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
                        store.locate_clip_timeline_index(id, tab, exclude_favorites)?,
                        None
                    );
                }
            }
        }
        assert_eq!(
            store.locate_clip_timeline_index(ClipItemId(999_999), FilterTab::All, false)?,
            None
        );
        assert_eq!(
            store.locate_clip_timeline_index(ids[0], FilterTab::Accounts, false)?,
            None
        );
        Ok(())
    }
}
