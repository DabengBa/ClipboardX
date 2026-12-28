//! Read-side projections, hot-index hydration, FTS5 + Unicode `LIKE` search queries,
//! cold payload loading, and archive export queries for [`HistoryStore`].

use std::collections::HashMap;

use cbx_domain::{
    ClipItem, ClipItemId, ClipKind, ClipSummary, FilterTab, GroupId, SmartSubtype, StorageError,
};
use rusqlite::functions::{Context, FunctionFlags};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::history_formats::load_format_descriptors_conn;
use crate::history_repo::{ClipRepo, RetentionRepo};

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

impl ColdSearchQuery<'_> {
    pub fn requires_unicode_folding(&self) -> bool {
        self.free_text
            .split_whitespace()
            .take(8)
            .any(has_non_ascii_cased_char)
            || self.app_filter.is_some_and(has_non_ascii_cased_char)
            || self
                .tag_filters
                .iter()
                .flatten()
                .any(|tag| has_non_ascii_cased_char(tag))
    }
}

const CANDIDATE_EXTRA_COLUMNS: &str =
    "c.search_text, c.pinyin_index, c.paste_count, c.last_pasted_at, c.paste_apps_json";
const ACTIVE_ORDER_BY: &str =
    "ORDER BY (c.pin_order IS NULL) ASC, c.pin_order ASC, c.updated_at DESC, c.id DESC";
const ASCII_WORD_MAX_BYTES: usize = 24;
const ASCII_WORD_FIELD_MAX_BYTES: usize = 16 * 1024;

enum CandidateOrder {
    Storage,
    GlobalRanking,
}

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
        .map_err(|err| search_sql_error(err, context))?;
    let rows = stmt
        .query_map(params, map_row)
        .map_err(|err| search_sql_error(err, context))?;
    let mut out = Vec::with_capacity(capacity_hint);
    for row in rows {
        out.push(row.map_err(|err| search_sql_error(err, context))?);
    }
    Ok(out)
}

fn search_sql_error(err: rusqlite::Error, context: &str) -> StorageError {
    if err.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted) {
        StorageError::QueryInterrupted
    } else {
        StorageError::database(format!("{context} failed: {err}"))
    }
}

struct SearchProgressGuard<'a>(&'a mut Connection);

impl Drop for SearchProgressGuard<'_> {
    fn drop(&mut self) {
        if let Err(err) = self.0.progress_handler(0, None::<fn() -> bool>) {
            tracing::error!(%err, "failed to remove SQLite search progress handler");
        }
    }
}

impl<'a> ClipRepo<'a> {
    /// Attach a cancellation check only to repository search statements.
    pub fn with_search_progress(mut self, check: &'a crate::history_repo::SearchProgress) -> Self {
        self.1 = Some(check);
        self
    }

    pub fn check_search_progress(&self) -> Result<(), StorageError> {
        if self.1.is_some_and(|check| check()) {
            Err(StorageError::QueryInterrupted)
        } else {
            Ok(())
        }
    }

    fn read_search<T>(
        &self,
        read: impl FnOnce(&Connection) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        let mut conn = self.lock_conn()?;
        let Some(check) = self.1 else {
            return read(&conn);
        };
        self.check_search_progress()?;
        let check = std::sync::Arc::clone(check);
        conn.progress_handler(1_000, Some(move || check()))
            .map_err(|err| search_sql_error(err, "install history search progress handler"))?;
        let guard = SearchProgressGuard(&mut conn);
        read(guard.0)
    }
}

struct PreparedStructuralFilters {
    clauses: Vec<String>,
    bind_vals: Vec<rusqlite::types::Value>,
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

        append_tag_filter_clauses(spec.tag_filters, &mut clauses, &mut bind_vals);
        append_app_filter_clause(spec.app_filter, &mut clauses, &mut bind_vals);

        Self { clauses, bind_vals }
    }
}

pub(crate) fn register_search_functions(conn: &Connection) -> Result<(), StorageError> {
    let flags = search_function_flags();
    conn.create_scalar_function("cbx_unicode_lower", 1, flags, |ctx| {
        Ok(ctx
            .get::<Option<String>>(0)?
            .map(|text| text.to_lowercase()))
    })
    .map_err(|err| search_sql_error(err, "register history search lower"))?;
    conn.create_scalar_function("cbx_unicode_contains", 2, flags, |ctx| {
        let needle = ctx
            .get_raw(1)
            .as_str()
            .map_err(|err| rusqlite::Error::UserFunctionError(Box::new(err)))?;
        let haystack = ctx
            .get_raw(0)
            .as_str_or_null()
            .map_err(|err| rusqlite::Error::UserFunctionError(Box::new(err)))?;
        Ok(haystack.is_some_and(|haystack| {
            if needle.is_empty() {
                true
            } else if haystack.is_ascii() {
                needle.is_ascii()
                    && haystack
                        .as_bytes()
                        .windows(needle.len())
                        .any(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
            } else {
                haystack.to_lowercase().contains(needle)
            }
        }))
    })
    .map_err(|err| search_sql_error(err, "register history search contains"))?;
    conn.create_scalar_function("cbx_ascii_word_matches", 7, flags, |ctx| {
        let needle = optional_search_text(ctx, 0)?.unwrap_or_default().as_bytes();
        for index in 1..ctx.len() {
            match ctx.get_raw(index) {
                ValueRef::Text(text) if text.len() <= ASCII_WORD_FIELD_MAX_BYTES => {
                    if sqlite_ascii_word_contains(text, needle) {
                        return Ok(Some(true));
                    }
                }
                ValueRef::Null => {}
                // Leave long fields and SQLite's non-text coercion to the native matcher.
                _ => return Ok(None),
            }
        }
        Ok(Some(false))
    })
    .map_err(|err| search_sql_error(err, "register ASCII history word matcher"))
}

fn sqlite_ascii_word_contains(text: &[u8], needle: &[u8]) -> bool {
    let Some(&first) = needle.first() else {
        return true;
    };
    let tail_index = needle.len() - 1;
    let last = needle[tail_index];
    for window in text.windows(needle.len()) {
        let head = window[0];
        // LIKE treats an embedded NUL as the end of text.
        if head == 0 {
            break;
        }
        if head.to_ascii_lowercase() == first
            && window[tail_index].to_ascii_lowercase() == last
            && window.eq_ignore_ascii_case(needle)
        {
            return true;
        }
    }
    false
}

fn search_function_flags() -> FunctionFlags {
    FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_DIRECTONLY
}

fn optional_search_text<'a>(
    ctx: &'a Context<'_>,
    index: usize,
) -> rusqlite::Result<Option<&'a str>> {
    ctx.get_raw(index)
        .as_str_or_null()
        .map_err(|err| rusqlite::Error::UserFunctionError(Box::new(err)))
}

const REGEX_SEARCH_FUNCTION: &str = "cbx_history_regex";
const REGEX_SEARCH_FIELDS: i32 = 5;

struct SearchRegexGuard<'a>(&'a Connection);

impl Drop for SearchRegexGuard<'_> {
    fn drop(&mut self) {
        if let Err(err) = self
            .0
            .remove_function(REGEX_SEARCH_FUNCTION, REGEX_SEARCH_FIELDS)
        {
            tracing::error!(%err, "failed to remove SQLite history regex function");
        }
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

impl ClipRepo<'_> {
    /// Efficiently loads up to `limit` active hot-index candidates ordered by independent top-pin
    /// order first and then `updated_at DESC`, omitting `item_formats` joins for fast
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
            .map_err(|err| StorageError::database(format!("load_hot_candidates failed: {err}")))?;
        let rows = stmt
            .query_map(params![limit as i64], map_search_candidate_row)
            .map_err(|err| StorageError::database(format!("load_hot_candidates failed: {err}")))?;

        let mut out = Vec::with_capacity(limit.min(512));
        let mut used_bytes = 0usize;
        let mut ordinary_count = 0usize;
        for row in rows {
            let cand = row.map_err(|err| StorageError::database(err.to_string()))?;
            let is_ordinary = cand.summary.pin_order.is_none()
                && !cand.summary.is_favorite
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
        self.read_search(|conn| {
            collect_mapped_rows(
                conn,
                &sql,
                rusqlite::params_from_iter(bind_vals),
                "summary_rows_only",
                0,
                map_summary_row,
            )
        })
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
                StorageError::database(format!("prepare search_texts_by_id failed: {err}"))
            })?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(bind_vals), |row| {
                    Ok((ClipItemId(row.get(0)?), row.get::<_, String>(1)?))
                })
                .map_err(|err| {
                    StorageError::database(format!("execute search_texts_by_id failed: {err}"))
                })?;
            for row in rows {
                let (id, text) = row.map_err(|err| StorageError::database(err.to_string()))?;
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
                StorageError::database(format!("locate_clip_timeline_index target failed: {err}"))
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
                StorageError::database(format!("locate_clip_timeline_index rank failed: {err}"))
            })?;
        Ok(Some(before_count.max(0) as usize))
    }
}

impl RetentionRepo<'_> {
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
                      AND NOT EXISTS (
                          SELECT 1 FROM item_tags t WHERE t.item_id = clip_items.id
                      )
                      AND meta_json LIKE '%\"is_otp\":true%'
                )",
                [],
                |row| row.get(0),
            )
            .map_err(|err| StorageError::database(format!("has_active_otp_items failed: {err}")))?;
        Ok(exists != 0)
    }
}

impl ClipRepo<'_> {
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
        self.read_search(|conn| self.run_candidate_query(conn, spec, CandidateOrder::Storage))
    }

    /// Returns every direct candidate so the caller can apply a global ranking.
    /// A zero limit disables the query. All other limits leave pagination to the caller.
    pub fn query_all_direct_candidates_for_ranking(
        &self,
        mut spec: ColdSearchQuery<'_>,
    ) -> Result<Vec<SearchCandidate>, StorageError> {
        if spec.tab == FilterTab::Accounts || spec.limit == 0 {
            return Ok(Vec::new());
        }
        spec.free_text = spec.free_text.trim();
        self.read_search(|conn| self.run_candidate_query(conn, spec, CandidateOrder::GlobalRanking))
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

        let filters = PreparedStructuralFilters::from_spec(spec);
        let where_sql = format!("WHERE {}", filters.clauses.join(" AND "));
        let sql = format!(
            "SELECT {SUMMARY_SELECT_COLUMNS}, {CANDIDATE_EXTRA_COLUMNS}
             FROM clip_items c
             {where_sql}
             {ACTIVE_ORDER_BY}"
        );

        self.read_search(|conn| {
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|err| search_sql_error(err, "prepare candidate scan"))?;
            let rows = stmt
                .query_map(
                    rusqlite::params_from_iter(filters.bind_vals.iter()),
                    map_search_candidate_row,
                )
                .map_err(|err| search_sql_error(err, "execute candidate scan"))?;
            let mut out = Vec::new();
            for row in rows {
                let cand = row.map_err(|err| search_sql_error(err, "read candidate scan"))?;
                self.check_search_progress()?;
                if predicate(&cand) {
                    out.push(cand);
                    if out.len() >= spec.limit {
                        break;
                    }
                }
            }
            Ok(out)
        })
    }

    /// Select the first matching regex candidates in timeline order without materializing misses.
    pub fn query_regex_candidates(
        &self,
        spec: ColdSearchQuery<'_>,
        pattern: &str,
    ) -> Result<Vec<SearchCandidate>, StorageError> {
        if spec.tab == FilterTab::Accounts || spec.limit == 0 {
            return Ok(Vec::new());
        }
        let Some(regex) = cbx_content::compile_safe_regex(pattern) else {
            return Ok(Vec::new());
        };
        let mut filters = PreparedStructuralFilters::from_spec(spec);
        filters.clauses.push(format!(
            "{REGEX_SEARCH_FUNCTION}(c.alias, c.preview_text, c.ocr_text, c.search_text, c.derived_text)"
        ));
        let (sql, bind_vals) = ordered_candidate_query(filters, spec.limit);
        self.read_search(|conn| {
            conn.create_scalar_function(
                REGEX_SEARCH_FUNCTION,
                REGEX_SEARCH_FIELDS,
                search_function_flags(),
                move |ctx| {
                    for index in 0..ctx.len() {
                        if optional_search_text(ctx, index)?
                            .is_some_and(|text| regex.is_match(text))
                        {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                },
            )
            .map_err(|err| search_sql_error(err, "register history regex"))?;
            let guard = SearchRegexGuard(conn);
            collect_mapped_rows(
                guard.0,
                &sql,
                rusqlite::params_from_iter(bind_vals),
                "regex search candidates",
                0,
                map_search_candidate_row,
            )
        })
    }

    fn run_candidate_query(
        &self,
        conn: &Connection,
        spec: ColdSearchQuery<'_>,
        order: CandidateOrder,
    ) -> Result<Vec<SearchCandidate>, StorageError> {
        let filters = direct_candidate_predicates(spec);
        let (sql, bind_vals) = match order {
            CandidateOrder::Storage => ordered_candidate_query(filters, spec.limit),
            CandidateOrder::GlobalRanking if is_broad_ascii_search(spec) => {
                let scan_table = prefer_direct_table_scan(conn)?;
                self.check_search_progress()?;
                if scan_table {
                    let predicate = filters.clauses.join(" AND ");
                    let sql = format!(
                        "SELECT {SUMMARY_SELECT_COLUMNS}, {CANDIDATE_EXTRA_COLUMNS}
                         FROM clip_items c NOT INDEXED WHERE {predicate}"
                    );
                    (sql, filters.bind_vals)
                } else {
                    ordered_candidate_query(filters, usize::MAX)
                }
            }
            CandidateOrder::GlobalRanking => ordered_candidate_query(filters, usize::MAX),
        };
        collect_mapped_rows(
            conn,
            &sql,
            rusqlite::params_from_iter(bind_vals),
            "direct search candidates",
            0,
            map_search_candidate_row,
        )
    }

    /// Streams direct matches and their shared latest activity time in one SQLite read snapshot.
    /// The consumer must only compute in memory until the statement releases the connection.
    pub fn visit_direct_rank_candidates(
        &self,
        mut spec: ColdSearchQuery<'_>,
        mut visit: impl FnMut(SearchCandidate, i64),
    ) -> Result<(), StorageError> {
        if spec.tab == FilterTab::Accounts || spec.limit == 0 {
            return Ok(());
        }
        spec.free_text = spec.free_text.trim();
        let filters = direct_candidate_predicates(spec);
        let sql = ranked_direct_candidate_sql(&filters);
        self.read_search(|conn| {
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|err| search_sql_error(err, "prepare ranked search"))?;
            let time_index = stmt.column_count() - 1;
            let rows = stmt
                .query_map(
                    rusqlite::params_from_iter(filters.bind_vals.iter()),
                    |row| Ok((map_search_candidate_row(row)?, row.get(time_index)?)),
                )
                .map_err(|err| search_sql_error(err, "execute ranked search"))?;
            for row in rows {
                let (cand, latest_activity) =
                    row.map_err(|err| search_sql_error(err, "read ranked search"))?;
                self.check_search_progress()?;
                visit(cand, latest_activity);
            }
            self.check_search_progress()
        })
    }
}

fn ordered_candidate_query(
    mut filters: PreparedStructuralFilters,
    limit: usize,
) -> (String, Vec<rusqlite::types::Value>) {
    let where_sql = format!("WHERE {}", filters.clauses.join(" AND "));
    filters.bind_vals.push(rusqlite::types::Value::Integer(
        i64::try_from(limit).unwrap_or(i64::MAX),
    ));
    let limit_idx = filters.bind_vals.len();
    let sql = format!(
        "SELECT {SUMMARY_SELECT_COLUMNS}, {CANDIDATE_EXTRA_COLUMNS}
         FROM clip_items c
         {where_sql}
         {ACTIVE_ORDER_BY}
         LIMIT ?{limit_idx}"
    );
    (sql, filters.bind_vals)
}

fn is_bounded_ascii_word(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= ASCII_WORD_MAX_BYTES
        && text.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn is_broad_ascii_search(spec: ColdSearchQuery<'_>) -> bool {
    spec.tab == FilterTab::All
        && spec.group_id.is_none()
        && spec.app_filter.is_none()
        && spec.tag_filters.is_empty()
        && !spec.exclude_favorites
        && is_bounded_ascii_word(spec.free_text)
}

fn prefer_direct_table_scan(conn: &Connection) -> Result<bool, StorageError> {
    const MIN_ACTIVE_ROWS: i64 = 10_000;
    const MAX_INACTIVE_ROWS: i64 = 1_024;
    // Probe indexed ranges only until each threshold is known. Histories with
    // many inactive rows keep the lifecycle index for the text scan.
    conn.query_row(
        "SELECT CASE WHEN EXISTS (
             SELECT 1 FROM (
                 SELECT 1 FROM clip_items WHERE lifecycle_state > 'active'
                 UNION ALL
                 SELECT 1 FROM clip_items WHERE lifecycle_state < 'active'
             )
             LIMIT 1 OFFSET ?1
         ) THEN 0 ELSE EXISTS (
             SELECT 1 FROM clip_items WHERE lifecycle_state = 'active' LIMIT 1 OFFSET ?2
         ) END",
        [MAX_INACTIVE_ROWS, MIN_ACTIVE_ROWS - 1],
        |row| row.get(0),
    )
    .map_err(|err| search_sql_error(err, "select search plan from history lifecycle ranges"))
}

fn ranked_direct_candidate_sql(filters: &PreparedStructuralFilters) -> String {
    let predicate = filters.clauses.join(" AND ");
    // Both SELECTs evaluate the same predicates against the same SQLite read snapshot.
    format!(
        "SELECT {SUMMARY_SELECT_COLUMNS}, {CANDIDATE_EXTRA_COLUMNS},
            (SELECT MAX(MAX(c.updated_at, COALESCE(c.last_pasted_at, c.updated_at)))
             FROM clip_items c WHERE {predicate})
         FROM clip_items c WHERE {predicate}"
    )
}

fn direct_candidate_predicates(spec: ColdSearchQuery<'_>) -> PreparedStructuralFilters {
    let mut filters = PreparedStructuralFilters::from_spec(spec);
    let tokens: Vec<&str> = spec.free_text.split_whitespace().take(8).collect();
    let mut token_clauses = Vec::with_capacity(tokens.len());
    let mut unicode_clauses = Vec::new();
    if let [token] = tokens.as_slice()
        && is_bounded_ascii_word(token)
    {
        token_clauses.push(build_ascii_word_clause(token, &mut filters.bind_vals));
    } else {
        for token in &tokens {
            if has_non_ascii_cased_char(token) {
                unicode_clauses.push(build_unicode_token_clause(token, &mut filters.bind_vals));
            } else {
                token_clauses.push(build_single_token_like_clause(
                    token,
                    &mut filters.bind_vals,
                ));
            }
        }
    }
    let has_unicode_case_folding = !unicode_clauses.is_empty();
    token_clauses.extend(unicode_clauses);
    if !token_clauses.is_empty() {
        let combined = token_clauses.join(" AND ");
        if let Some(fts_expr) = (!has_unicode_case_folding)
            .then(|| build_fts5_match_expr(&tokens))
            .flatten()
        {
            filters
                .bind_vals
                .push(rusqlite::types::Value::Text(fts_expr));
            let fts_idx = filters.bind_vals.len();
            filters.clauses.push(format!(
                    "(c.id IN (SELECT rowid FROM clip_items_fts WHERE clip_items_fts MATCH ?{fts_idx}) OR ({combined}))"
                ));
        } else {
            filters.clauses.push(format!("({combined})"));
        }
    }
    filters
}

impl ClipRepo<'_> {
    /// Loads total active history item count for the filter strip counter.
    pub fn total_count(&self) -> Result<u64, StorageError> {
        let conn = self.lock_conn()?;
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM clip_items WHERE lifecycle_state = 'active'",
                [],
                |r| r.get(0),
            )
            .map_err(|err| StorageError::database(format!("count query failed: {err}")))?;
        Ok(count.max(0) as u64)
    }

    /// Loads a full active item by ID together with its `1:N` format descriptors.
    pub fn get_item(&self, id: ClipItemId) -> Result<ClipItem, StorageError> {
        let conn = self.lock_conn()?;
        let sql = format!(
            "SELECT {SUMMARY_SELECT_COLUMNS},
                    c.search_text
             FROM clip_items c
             WHERE c.id = ?1 AND c.lifecycle_state = 'active'"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|err| StorageError::database(format!("prepare get_item failed: {err}")))?;

        let item_opt = stmt
            .query_row(params![id.0], map_clip_item_row)
            .optional()
            .map_err(|err| StorageError::database(format!("get_item failed: {err}")))?;

        let mut item = item_opt.ok_or_else(|| StorageError::not_found(id.to_string()))?;
        item.formats = load_format_descriptors_conn(&conn, id.0)?;
        Ok(item)
    }

    /// Looks up whether an active clip matching `id` or `content_hash` already exists in storage,
    /// returning `Ok(Some((live_id, updated_at_ms)))` when present, `Ok(None)` when absent, and
    /// propagating any database read failure as `Err` so read errors are never misclassified as
    /// absent rows.
    pub fn lookup_active_item_for_restore(
        &self,
        id: ClipItemId,
        content_hash: &str,
    ) -> Result<Option<(ClipItemId, i64)>, StorageError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT id, updated_at
                 FROM clip_items
                 WHERE lifecycle_state = 'active' AND (id = ?1 OR content_hash = ?2)
                 ORDER BY updated_at DESC, id DESC
                 LIMIT 1",
            )
            .map_err(|err| {
                StorageError::database(format!(
                    "prepare lookup_active_item_for_restore failed: {err}"
                ))
            })?;
        stmt.query_row(params![id.0, content_hash], |r| {
            Ok((ClipItemId(r.get::<_, i64>(0)?), r.get::<_, i64>(1)?))
        })
        .optional()
        .map_err(|err| {
            StorageError::database(format!("lookup_active_item_for_restore failed: {err}"))
        })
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

    /// Exports all active stored history items with their format descriptors.
    pub fn export_all_items(&self) -> Result<Vec<ClipItem>, StorageError> {
        Ok(self
            .export_all_items_with_formats()?
            .into_iter()
            .map(|(item, _)| item)
            .collect())
    }

    /// Exports all active stored history items together with their full `1:N` `item_formats` rows
    /// (inline payloads and CAS blob references) for lossless `.cbx` v2 archiving.
    pub fn export_all_items_with_formats(
        &self,
    ) -> Result<Vec<(ClipItem, Vec<cbx_domain::NewFormatRecord>)>, StorageError> {
        let conn = self.lock_conn()?;
        let sql = format!(
            "SELECT {SUMMARY_SELECT_COLUMNS},
                    c.search_text
             FROM clip_items c
             WHERE c.lifecycle_state = 'active'
             ORDER BY (c.pin_order IS NULL) ASC, c.pin_order ASC, c.updated_at ASC"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|err| StorageError::database(format!("export prepare failed: {err}")))?;

        let rows = stmt
            .query_map([], map_clip_item_row)
            .map_err(|err| StorageError::database(format!("export query failed: {err}")))?;

        let mut out = Vec::new();
        for row in rows {
            let mut item = row.map_err(|err| StorageError::database(err.to_string()))?;
            let formats = crate::history_formats::load_item_formats_conn(&conn, item.summary.id.0)?;
            item.formats = formats
                .iter()
                .map(|f| cbx_domain::ClipFormatDescriptor {
                    tier: f.tier,
                    os_kind: f.os_kind,
                    format_name: f.format_name.clone(),
                    byte_size: f.byte_size,
                    blob_hash: f.blob_hash.clone(),
                })
                .collect();
            out.push((item, formats));
        }
        Ok(out)
    }
}

pub(crate) fn map_summary_row(row: &Row<'_>) -> rusqlite::Result<ClipSummary> {
    let kind_str: String = row.get(2)?;
    let subtype_str: String = row.get(3)?;
    let group_id_opt: Option<i64> = row.get(11)?;
    let is_favorite: i64 = row.get(10)?;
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
        is_favorite: is_favorite != 0,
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
    Ok(ClipItem {
        summary,
        full_text,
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
        "({} OR EXISTS (SELECT 1 FROM item_tags it JOIN tags t ON t.id = it.tag_id
                       WHERE it.item_id = c.id AND t.name LIKE ?{tag_idx} ESCAPE '\\'))",
        text_like_clause(idx)
    )
}

fn build_ascii_word_clause(token: &str, bind_vals: &mut Vec<rusqlite::types::Value>) -> String {
    let word = token.to_ascii_lowercase();
    bind_vals.push(rusqlite::types::Value::Text(format!("%{word}%")));
    let like_index = bind_vals.len();
    bind_vals.push(rusqlite::types::Value::Text(word));
    let word_index = bind_vals.len();
    let fallback = text_like_clause(like_index);
    // Score and projection stay with the caller. The shared tag set is evaluated once per query.
    format!(
        "(COALESCE(cbx_ascii_word_matches(?{word_index}, c.pinyin_index, c.search_text,
                                         c.derived_text, c.alias, c.ocr_text, c.source_app_name),
                   ({fallback}))
          OR c.id IN (SELECT it.item_id FROM item_tags it WHERE it.tag_id IN
                      (SELECT t.id FROM tags t WHERE t.name LIKE ?{like_index} ESCAPE '\\')))"
    )
}

fn text_like_clause(index: usize) -> String {
    format!(
        "c.search_text LIKE ?{index} ESCAPE '\\' OR COALESCE(c.derived_text, '') LIKE ?{index} ESCAPE '\\'
         OR c.alias LIKE ?{index} ESCAPE '\\' OR c.pinyin_index LIKE ?{index} ESCAPE '\\'
         OR c.ocr_text LIKE ?{index} ESCAPE '\\' OR COALESCE(c.source_app_name, '') LIKE ?{index} ESCAPE '\\'"
    )
}

fn append_tag_filter_clauses(
    tag_filters: &[Vec<String>],
    clauses: &mut Vec<String>,
    bind_vals: &mut Vec<rusqlite::types::Value>,
) {
    for group in tag_filters {
        if group.is_empty() {
            continue;
        }
        let unicode = group.iter().any(|t| has_non_ascii_cased_char(t));
        let mut placeholders = Vec::with_capacity(group.len());
        for tag in group {
            let folded = if unicode {
                tag.to_lowercase()
            } else {
                tag.to_ascii_lowercase()
            };
            bind_vals.push(rusqlite::types::Value::Text(folded));
            placeholders.push(format!("?{}", bind_vals.len()));
        }
        let placeholders = placeholders.join(", ");
        if unicode {
            clauses.push(format!(
                "EXISTS (SELECT 1 FROM item_tags it WHERE it.item_id = c.id AND it.tag_id IN
                         (SELECT t.id FROM tags t WHERE cbx_unicode_lower(t.name) IN ({placeholders})))"
            ));
        } else {
            clauses.push(format!(
                "EXISTS (SELECT 1 FROM item_tags it JOIN tags t ON t.id = it.tag_id WHERE it.item_id = c.id AND LOWER(t.name) IN ({placeholders}))"
            ));
        }
    }
}

fn append_app_filter_clause(
    app_filter: Option<&str>,
    clauses: &mut Vec<String>,
    bind_vals: &mut Vec<rusqlite::types::Value>,
) {
    let Some(app_raw) = app_filter.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    if has_non_ascii_cased_char(app_raw) {
        bind_vals.push(rusqlite::types::Value::Text(app_raw.to_lowercase()));
        clauses.push(format!(
            "cbx_unicode_contains(c.source_app_name, ?{})",
            bind_vals.len()
        ));
    } else {
        let escaped = escape_like_token(app_raw);
        bind_vals.push(rusqlite::types::Value::Text(format!("%{escaped}%")));
        let idx = bind_vals.len();
        clauses.push(format!(
            "COALESCE(c.source_app_name, '') LIKE ?{idx} ESCAPE '\\'"
        ));
    }
}

pub(crate) fn has_non_ascii_cased_char(s: &str) -> bool {
    s.chars()
        .any(|c| !c.is_ascii() && c.to_lowercase().ne(c.to_uppercase()))
}

fn build_unicode_token_clause(tok: &str, bind_vals: &mut Vec<rusqlite::types::Value>) -> String {
    bind_vals.push(rusqlite::types::Value::Text(tok.to_lowercase()));
    let idx = bind_vals.len();
    let tag_tok = tok.trim_start_matches('#');
    let tag_idx = if tag_tok == tok {
        idx
    } else {
        bind_vals.push(rusqlite::types::Value::Text(tag_tok.to_lowercase()));
        bind_vals.len()
    };
    format!(
        "(cbx_unicode_contains(c.search_text, ?{idx})
         OR cbx_unicode_contains(c.derived_text, ?{idx})
         OR cbx_unicode_contains(c.preview_text, ?{idx})
         OR cbx_unicode_contains(c.alias, ?{idx})
         OR cbx_unicode_contains(c.pinyin_index, ?{idx})
         OR cbx_unicode_contains(c.ocr_text, ?{idx})
         OR cbx_unicode_contains(c.source_app_name, ?{idx})
         OR EXISTS (SELECT 1 FROM item_tags it WHERE it.item_id = c.id AND it.tag_id IN
                    (SELECT t.id FROM tags t WHERE cbx_unicode_contains(t.name, ?{tag_idx}))))"
    )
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
#[path = "history_queries_tests.rs"]
mod tests;
