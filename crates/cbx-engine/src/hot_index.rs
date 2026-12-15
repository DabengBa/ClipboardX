//! Structure-of-Arrays (SoA) in-memory hot index providing zero-SQLite-I/O category filtering,
//! `O(1)` `u64` character-bitmask zero-false-negative search pre-filtering, hybrid search
//! ranking, and protected-item eviction invariants.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use cbx_model::{ClipItemId, ClipKind, ClipSummary, FilterTab, GroupId, SmartSubtype};
use cbx_storage::SearchCandidate;

use crate::search::{
    SearchContext, columns_match_filter_tab, filter_and_rank_candidate_refs_top_k, parse_query,
    tags_match_filter_groups,
};

/// Default soft capacity of [`HotIndex`] before evicting oldest unprotected ordinary entries.
pub const DEFAULT_HOT_INDEX_SOFT_CAP: usize = 5_000;
/// Default heap byte budget (`8 MiB`) for resident [`HotIndex`] candidates before evicting
/// oldest unprotected ordinary entries so huge-text histories stay strictly memory-bounded.
pub const DEFAULT_HOT_INDEX_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Estimates the heap footprint in bytes of a resident [`SearchCandidate`].
#[inline]
pub fn estimate_candidate_bytes(cand: &SearchCandidate) -> usize {
    cbx_storage::estimate_search_candidate_bytes(cand)
}

#[derive(Clone, Copy)]
struct HotQuerySpec<'a> {
    tab: FilterTab,
    group_id: Option<GroupId>,
    query: &'a str,
    hide_favorites_in_all: bool,
    ctx: SearchContext<'a>,
    limit: usize,
}

const ALL_ASCII_ALNUM_MASK: u64 = (1u64 << 36) - 1;

#[inline]
const fn ascii_alnum_index(b: u8) -> Option<usize> {
    match b {
        b'a'..=b'z' => Some((b - b'a') as usize),
        b'A'..=b'Z' => Some((b - b'A') as usize),
        b'0'..=b'9' => Some(26 + (b - b'0') as usize),
        _ => None,
    }
}

#[inline]
const fn ordered_pair_bit(prev_idx: usize, next_idx: usize) -> u64 {
    1u64 << (((prev_idx * 37 + next_idx) * 17) & 63)
}

fn searchable_fields(c: &SearchCandidate) -> impl Iterator<Item = &str> {
    let s = &c.summary;
    [
        s.alias.as_str(),
        &s.preview_text,
        &c.search_text,
        s.derived_text.as_deref().unwrap_or_default(),
        &c.pinyin_index,
        &s.ocr_text,
        s.source_app_name.as_deref().unwrap_or_default(),
    ]
    .into_iter()
    .chain(s.tags.iter().map(String::as_str))
}

/// Computes both the 36-bit ASCII alphanumeric presence bitmask (`char_mask`) and the 64-bit
/// order-preserving subsequence-pair bitmask (`subseq_pair_mask`) in a single linear pass.
///
/// Whenever any non-ASCII byte (`>= 0x80`) appears in any searchable field, both masks saturate
/// (`ALL_ASCII_ALNUM_MASK`, `u64::MAX`) so `nucleo` diacritic/fullwidth/case folding preserves
/// strictly zero false negatives.
pub fn compute_haystack_masks(cand: &SearchCandidate) -> (u64, u64) {
    let mut char_mask = 0u64;
    let mut seen_before = [0u64; 36];
    for field in searchable_fields(cand) {
        for &byte in field.as_bytes() {
            if let Some(idx) = ascii_alnum_index(byte) {
                seen_before[idx] |= char_mask;
                char_mask |= 1u64 << idx;
            } else if !byte.is_ascii() {
                return (ALL_ASCII_ALNUM_MASK, u64::MAX);
            }
        }
    }

    let mut pair_mask = 0u64;
    for (next_idx, &prev_bits) in seen_before.iter().enumerate() {
        let mut bits = prev_bits;
        while bits != 0 {
            let prev_idx = bits.trailing_zeros() as usize;
            pair_mask |= ordered_pair_bit(prev_idx, next_idx);
            bits &= bits - 1;
        }
    }
    (char_mask, pair_mask)
}

/// Encodes searchable fields into the 36-bit ASCII alphanumeric presence bitmask (`'a'..='z'` in
/// bits `0..26`, `'0'..='9'` in bits `26..36`).
pub fn compute_haystack_char_mask(cand: &SearchCandidate) -> u64 {
    let mut mask = 0;
    for field in searchable_fields(cand) {
        for &byte in field.as_bytes() {
            if let Some(idx) = ascii_alnum_index(byte) {
                mask |= 1u64 << idx;
            } else if !byte.is_ascii() {
                return ALL_ASCII_ALNUM_MASK;
            }
        }
    }
    mask
}

/// Extracts required ASCII alphanumeric presence bits (`'a'..='z'` in `0..26`, `'0'..='9'` in
/// `26..36`) from `free_text`.
///
/// Conservatively returns `0` when an OR operator (`|`) is present and skips tokens containing
/// negation or escape syntax (`!`, `\`) so bitmask pre-filtering never drops valid matches.
pub fn compute_query_required_mask(free_text: &str) -> u64 {
    compute_query_required_masks(free_text).0
}

/// Extracts both `(required_char_mask, required_subseq_pair_mask)` from `free_text`.
///
/// Ordered pairs are accumulated strictly *within* each whitespace-separated positive token so
/// multi-token queries whose tokens match in reverse field order still guarantee zero false
/// negatives for both direct substring matching and `nucleo` subsequence fuzzy matching.
pub fn compute_query_required_masks(free_text: &str) -> (u64, u64) {
    if free_text.contains('|') {
        return (0, 0);
    }
    let mut char_mask = 0u64;
    let mut pair_mask = 0u64;
    for token in free_text.split_whitespace() {
        if token.is_empty() || token.contains('!') || token.contains('\\') {
            continue;
        }
        let mut token_seen = 0u64;
        for &b in token.as_bytes() {
            if let Some(idx) = ascii_alnum_index(b) {
                let mut prev_bits = token_seen;
                while prev_bits != 0 {
                    let prev_idx = prev_bits.trailing_zeros() as usize;
                    pair_mask |= ordered_pair_bit(prev_idx, idx);
                    prev_bits &= prev_bits - 1;
                }
                token_seen |= 1u64 << idx;
                char_mask |= 1u64 << idx;
            }
        }
    }
    (char_mask, pair_mask)
}

/// Structure-of-Arrays (SoA) hot resident index accelerating tab/group filtering and search
/// while permanently protecting top-pinned, favorited, grouped, and tagged entries from eviction.
#[derive(Debug, Clone)]
pub struct HotIndex {
    ids: Vec<ClipItemId>,
    kinds: Vec<ClipKind>,
    subtypes: Vec<SmartSubtype>,
    is_pinned: Vec<bool>,
    pin_orders: Vec<Option<i64>>,
    group_ids: Vec<Option<GroupId>>,
    updated_at_ms: Vec<i64>,
    char_masks: Vec<u64>,
    subseq_pair_masks: Vec<u64>,
    candidates: Vec<SearchCandidate>,
    id_to_slot: HashMap<ClipItemId, usize>,
    /// Slot indices kept strictly sorted by `(pin_order.is_none(), pin_order, Reverse(updated_at_ms), Reverse(id))`
    /// so empty-keyword browsing stops after collecting `limit` rows with zero per-query sorting.
    sorted_slots: Vec<usize>,
    // Upper bound on (updated_at_ms, id) for any nonresident ordinary row.
    cold_ceiling: Option<(i64, i64)>,
    total_db_count: u64,
    soft_cap: usize,
    resident_bytes: usize,
    max_bytes: usize,
}

fn recency(row: &ClipSummary) -> (i64, i64) {
    (row.updated_at_ms, row.id.0)
}

fn evictable(row: &ClipSummary) -> bool {
    row.pin_order.is_none() && !row.is_pinned && row.group_id.is_none() && row.tags.is_empty()
}

impl HotIndex {
    /// Creates an empty [`HotIndex`] configured with `soft_cap` and unbounded byte budget.
    pub fn new(soft_cap: usize) -> Self {
        Self::from_candidates_with_byte_budget(Vec::new(), 0, soft_cap, usize::MAX)
    }

    /// Creates an empty [`HotIndex`] configured with both `soft_cap` and `max_bytes`.
    pub fn with_byte_budget(soft_cap: usize, max_bytes: usize) -> Self {
        Self::from_candidates_with_byte_budget(Vec::new(), 0, soft_cap, max_bytes)
    }

    /// Hydrates a [`HotIndex`] from preloaded [`SearchCandidate`] rows, enforcing deduplication
    /// and count soft-cap eviction invariants immediately.
    pub fn from_candidates(
        candidates: Vec<SearchCandidate>,
        total_db_count: u64,
        soft_cap: usize,
    ) -> Self {
        Self::from_candidates_with_byte_budget(candidates, total_db_count, soft_cap, usize::MAX)
    }

    /// Hydrates a [`HotIndex`] with explicit count (`soft_cap`) and byte (`max_bytes`) budgets.
    pub fn from_candidates_with_byte_budget(
        mut candidates: Vec<SearchCandidate>,
        total_db_count: u64,
        soft_cap: usize,
        max_bytes: usize,
    ) -> Self {
        // Resolve duplicate IDs before selection: the last version determines protection and rank.
        let mut cold_ceiling = None;
        if candidates.len() > soft_cap {
            let mut seen = std::collections::HashSet::with_capacity(candidates.len());
            candidates.reverse();
            candidates.retain(|c| seen.insert(c.summary.id));
            let protected = candidates.iter().filter(|c| !evictable(&c.summary)).count();
            let keep = soft_cap.max(protected);
            if keep < candidates.len() {
                let (_, first_cold, _) = candidates.select_nth_unstable_by_key(keep, |c| {
                    (evictable(&c.summary), Reverse(recency(&c.summary)))
                });
                cold_ceiling = Some(recency(&first_cold.summary));
                candidates.truncate(keep);
            }
        }
        let cap_hint = candidates.len();
        let mut index = Self {
            ids: Vec::with_capacity(cap_hint),
            kinds: Vec::with_capacity(cap_hint),
            subtypes: Vec::with_capacity(cap_hint),
            is_pinned: Vec::with_capacity(cap_hint),
            pin_orders: Vec::with_capacity(cap_hint),
            group_ids: Vec::with_capacity(cap_hint),
            updated_at_ms: Vec::with_capacity(cap_hint),
            char_masks: Vec::with_capacity(cap_hint),
            subseq_pair_masks: Vec::with_capacity(cap_hint),
            candidates: Vec::with_capacity(cap_hint),
            id_to_slot: HashMap::with_capacity(cap_hint),
            sorted_slots: Vec::with_capacity(cap_hint),
            cold_ceiling,
            total_db_count,
            soft_cap,
            resident_bytes: 0,
            max_bytes: max_bytes.max(1),
        };
        for cand in candidates {
            index.push_or_replace_without_evict(cand);
        }
        index.rebuild_sorted_slots();
        index.evict_to_soft_cap();
        index
    }

    /// Hydrates an ordered SQLite prefix plus all protected records.
    #[cfg(test)]
    pub(crate) fn from_prefix(
        prefix: Vec<SearchCandidate>,
        protected: Vec<SearchCandidate>,
        count: u64,
        cap: usize,
    ) -> Self {
        Self::from_prefix_with_byte_budget(prefix, protected, count, cap, usize::MAX)
    }

    /// Hydrates an ordered SQLite prefix plus all protected records under an explicit byte budget.
    pub(crate) fn from_prefix_with_byte_budget(
        mut prefix: Vec<SearchCandidate>,
        protected: Vec<SearchCandidate>,
        count: u64,
        cap: usize,
        max_bytes: usize,
    ) -> Self {
        let boundary = prefix
            .last()
            .filter(|c| c.summary.pin_order.is_none())
            .map(|c| recency(&c.summary))
            .unwrap_or((i64::MAX, i64::MAX));
        prefix.extend(protected);
        let mut index = Self::from_candidates_with_byte_budget(prefix, count, cap, max_bytes);
        index.cold_ceiling = index.cold_ceiling.max(Some(boundary));
        index
    }

    /// A page ending strictly before all omitted rows is globally complete.
    pub(crate) fn covers_page_end(&self, last: &ClipSummary) -> bool {
        last.is_top_pinned() || self.cold_ceiling.is_some_and(|bound| recency(last) > bound)
    }

    /// Inserts or updates one row, preserving the order of all unaffected slots.
    pub fn upsert(&mut self, candidate: SearchCandidate) {
        let old = self.id_to_slot.get(&candidate.summary.id).copied();
        let reorder = old.is_none_or(|slot| {
            self.updated_at_ms[slot] != candidate.summary.updated_at_ms
                || self.pin_orders[slot] != candidate.summary.pin_order
        });
        if reorder && let Some(slot) = old {
            self.sorted_slots.remove(self.sorted_position(slot));
        }
        let slot = self.push_or_replace_without_evict(candidate);
        if reorder {
            self.sorted_slots.insert(self.sorted_position(slot), slot);
        }
        self.evict_to_soft_cap();
    }

    /// Removes the slot, repairing the only other position affected by swap removal.
    pub fn remove(&mut self, id: ClipItemId) -> bool {
        let Some(&slot) = self.id_to_slot.get(&id) else {
            return false;
        };
        self.sorted_slots.remove(self.sorted_position(slot));
        let last = self.len() - 1;
        if slot != last {
            let pos = self.sorted_position(last);
            self.sorted_slots[pos] = slot;
        }
        self.swap_remove_slot(slot);
        true
    }

    /// Resolve IDs after each swap and rebuild the ordered projection once for large batches.
    pub(crate) fn remove_many(&mut self, ids: &[ClipItemId]) {
        if ids.len() <= 8 {
            for &id in ids {
                self.remove(id);
            }
            return;
        }
        let before = self.len();
        for id in ids {
            if let Some(&slot) = self.id_to_slot.get(id) {
                self.swap_remove_slot(slot);
            }
        }
        if self.len() != before {
            self.rebuild_sorted_slots();
        }
    }

    /// Removes all unprotected entries (neither top-pinned, nor favorited, nor grouped, nor tagged).
    pub fn clear_unpinned(&mut self) {
        let mut i = self.ids.len();
        while i > 0 {
            i -= 1;
            if self.is_slot_evictable(i) {
                self.swap_remove_slot(i);
            }
        }
        self.cold_ceiling = None;
        self.rebuild_sorted_slots();
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub fn soft_cap(&self) -> usize {
        self.soft_cap
    }

    pub fn resident_bytes(&self) -> usize {
        self.resident_bytes
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn total_db_count(&self) -> u64 {
        self.total_db_count
    }

    pub fn set_total_db_count(&mut self, count: u64) {
        self.total_db_count = count;
    }

    /// Returns `true` when every active record stored in SQLite is currently resident in [`HotIndex`].
    pub fn is_complete_mirror(&self) -> bool {
        self.len() as u64 >= self.total_db_count
    }

    pub fn contains(&self, id: ClipItemId) -> bool {
        self.id_to_slot.contains_key(&id)
    }

    pub fn get_summary(&self, id: ClipItemId) -> Option<&ClipSummary> {
        self.id_to_slot
            .get(&id)
            .map(|&slot| &self.candidates[slot].summary)
    }

    pub fn get_candidate(&self, id: ClipItemId) -> Option<&SearchCandidate> {
        self.id_to_slot.get(&id).map(|&slot| &self.candidates[slot])
    }

    /// Iterates over all resident [`ClipSummary`] projections currently stored in [`HotIndex`].
    pub fn resident_summaries(&self) -> impl Iterator<Item = &ClipSummary> {
        self.candidates.iter().map(|c| &c.summary)
    }

    /// Updates the favorite (`is_pinned`) state of a resident item in place.
    pub fn update_favorite(&mut self, id: ClipItemId, pinned: bool) -> bool {
        let Some(&slot) = self.id_to_slot.get(&id) else {
            return false;
        };
        self.is_pinned[slot] = pinned;
        self.candidates[slot].summary.is_pinned = pinned;
        if !pinned {
            self.evict_to_soft_cap();
        }
        true
    }

    /// Updates the custom group assignment of a resident item in place.
    pub fn update_group(&mut self, id: ClipItemId, group_id: Option<GroupId>) -> bool {
        let Some(&slot) = self.id_to_slot.get(&id) else {
            return false;
        };
        self.group_ids[slot] = group_id;
        self.candidates[slot].summary.group_id = group_id;
        if group_id.is_none() {
            self.evict_to_soft_cap();
        }
        true
    }

    /// Clears `deleted_group_id` from all resident entries after a group deletion.
    pub fn clear_deleted_group(&mut self, deleted_group_id: GroupId) {
        let mut cleared_any = false;
        for slot in 0..self.group_ids.len() {
            if self.group_ids[slot] == Some(deleted_group_id) {
                self.group_ids[slot] = None;
                self.candidates[slot].summary.group_id = None;
                cleared_any = true;
            }
        }
        if cleared_any {
            self.evict_to_soft_cap();
        }
    }

    fn refresh_masks(&mut self, slot: usize) {
        (self.char_masks[slot], self.subseq_pair_masks[slot]) =
            compute_haystack_masks(&self.candidates[slot]);
    }

    /// Updates the searchable alias of a resident item in place and refreshes its search masks.
    pub fn update_alias(&mut self, id: ClipItemId, alias: &str) -> bool {
        let Some(&slot) = self.id_to_slot.get(&id) else {
            return false;
        };
        let old_bytes = estimate_candidate_bytes(&self.candidates[slot]);
        self.candidates[slot].summary.alias = alias.trim().to_owned();
        let new_bytes = estimate_candidate_bytes(&self.candidates[slot]);
        self.resident_bytes = self
            .resident_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        self.refresh_masks(slot);
        if new_bytes > old_bytes {
            self.evict_to_soft_cap();
        }
        true
    }

    /// Updates the recognized OCR text of a resident item in place and refreshes its search masks.
    pub fn update_ocr_text(&mut self, id: ClipItemId, ocr_text: &str) -> bool {
        let Some(&slot) = self.id_to_slot.get(&id) else {
            return false;
        };
        let old_bytes = estimate_candidate_bytes(&self.candidates[slot]);
        self.candidates[slot].summary.ocr_text = ocr_text.trim().to_owned();
        let new_bytes = estimate_candidate_bytes(&self.candidates[slot]);
        self.resident_bytes = self
            .resident_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        self.refresh_masks(slot);
        if new_bytes > old_bytes {
            self.evict_to_soft_cap();
        }
        true
    }

    /// Updates the sorted `#tag` set of a resident item in place, refreshes its search masks,
    /// and enforces the soft-cap eviction invariant when the item loses its last protecting tag.
    pub fn update_tags(&mut self, id: ClipItemId, mut tags: Vec<String>) -> bool {
        let Some(&slot) = self.id_to_slot.get(&id) else {
            return false;
        };
        let old_bytes = estimate_candidate_bytes(&self.candidates[slot]);
        tags.sort();
        tags.dedup();
        self.candidates[slot].summary.tags = tags;
        let new_bytes = estimate_candidate_bytes(&self.candidates[slot]);
        self.resident_bytes = self
            .resident_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        self.refresh_masks(slot);
        if self.candidates[slot].summary.tags.is_empty() || new_bytes > old_bytes {
            self.evict_to_soft_cap();
        }
        true
    }

    /// Synchronizes all `pin_order` slots (`1..=N`) with the authoritative ordered list of
    /// top-pinned IDs from storage, returning any pinned IDs not yet resident in [`HotIndex`].
    pub fn sync_pin_orders(&mut self, ordered_pinned_ids: &[ClipItemId]) -> Vec<ClipItemId> {
        for slot in 0..self.pin_orders.len() {
            self.pin_orders[slot] = None;
            self.candidates[slot].summary.pin_order = None;
        }

        let mut missing = Vec::new();
        for (idx, &pid) in ordered_pinned_ids.iter().enumerate() {
            let order = (idx + 1) as i64;
            if let Some(&slot) = self.id_to_slot.get(&pid) {
                self.pin_orders[slot] = Some(order);
                self.candidates[slot].summary.pin_order = Some(order);
            } else {
                missing.push(pid);
            }
        }

        self.rebuild_sorted_slots();
        self.evict_to_soft_cap();
        missing
    }

    /// Releases spare heap capacity across all SoA vectors and lookup maps during idle standby.
    pub fn shrink_to_fit(&mut self) {
        self.ids.shrink_to_fit();
        self.kinds.shrink_to_fit();
        self.subtypes.shrink_to_fit();
        self.is_pinned.shrink_to_fit();
        self.pin_orders.shrink_to_fit();
        self.group_ids.shrink_to_fit();
        self.updated_at_ms.shrink_to_fit();
        self.char_masks.shrink_to_fit();
        self.subseq_pair_masks.shrink_to_fit();
        self.candidates.shrink_to_fit();
        self.id_to_slot.shrink_to_fit();
        self.sorted_slots.shrink_to_fit();
    }

    /// Executes an in-memory filtered and ranked query over SoA columns.
    ///
    /// - Empty-keyword queries sort directly via SoA metadata columns without string allocations.
    /// - Keyword queries run an `O(1)` `(self.char_masks[slot] & required_mask) == required_mask`
    ///   pre-filter so non-matching rows skip `SearchCandidate::clone()` entirely.
    pub fn query(
        &self,
        tab: FilterTab,
        group_id: Option<GroupId>,
        query: &str,
        hide_favorites_in_all: bool,
        ctx: SearchContext<'_>,
        limit: usize,
    ) -> Vec<ClipSummary> {
        self.query_internal(
            HotQuerySpec {
                tab,
                group_id,
                query,
                hide_favorites_in_all,
                ctx,
                limit,
            },
            true,
        )
    }

    fn query_internal(
        &self,
        spec: HotQuerySpec<'_>,
        use_char_mask_prefilter: bool,
    ) -> Vec<ClipSummary> {
        let HotQuerySpec {
            tab,
            group_id,
            query,
            hide_favorites_in_all,
            ctx,
            limit,
        } = spec;
        if limit == 0 || tab == FilterTab::Accounts {
            return Vec::new();
        }

        let parsed = parse_query(query);
        let effective_tab = if tab == FilterTab::All {
            parsed.type_filter.unwrap_or(FilterTab::All)
        } else {
            tab
        };
        if effective_tab == FilterTab::Accounts {
            return Vec::new();
        }

        let exclude_favorites = hide_favorites_in_all
            && effective_tab == FilterTab::All
            && group_id.is_none()
            && !parsed.has_filters();

        let has_text_or_regex_or_app = !parsed.free_text.is_empty()
            || parsed.regex_pattern.is_some()
            || parsed.app_filter.is_some();

        let slots = self.sorted_slots.iter().copied().filter(|&slot| {
            let fits = |tab| {
                columns_match_filter_tab(
                    self.kinds[slot],
                    self.subtypes[slot],
                    self.is_pinned[slot],
                    tab,
                )
            };
            (!exclude_favorites || !self.is_pinned[slot])
                && group_id.is_none_or(|gid| self.group_ids[slot] == Some(gid))
                && fits(effective_tab)
                && parsed
                    .type_filter
                    .is_none_or(|tab| tab == effective_tab || fits(tab))
                && (parsed.tag_filters.is_empty()
                    || tags_match_filter_groups(
                        &self.candidates[slot].summary.tags,
                        &parsed.tag_filters,
                    ))
        });
        if !has_text_or_regex_or_app {
            let mut results = Vec::with_capacity(limit.min(self.len()));
            results.extend(
                slots
                    .take(limit)
                    .map(|slot| self.candidates[slot].summary.clone()),
            );
            return results;
        }

        let (required_char_mask, required_pair_mask) = if use_char_mask_prefilter
            && parsed.regex_pattern.is_none()
            && !parsed.free_text.is_empty()
        {
            compute_query_required_masks(&parsed.free_text)
        } else {
            (0, 0)
        };

        let mut matched_refs: Vec<&SearchCandidate> = Vec::with_capacity(self.ids.len().min(256));
        let mut max_cand_ts = ctx.now_ms;
        for slot in slots {
            if required_char_mask != 0
                && (self.char_masks[slot] & required_char_mask) != required_char_mask
            {
                continue;
            }
            if required_pair_mask != 0
                && (self.subseq_pair_masks[slot] & required_pair_mask) != required_pair_mask
            {
                continue;
            }

            let cand = &self.candidates[slot];
            let cand_ts = cand
                .last_pasted_at_ms
                .unwrap_or(cand.summary.updated_at_ms)
                .max(cand.summary.updated_at_ms);
            if cand_ts > max_cand_ts {
                max_cand_ts = cand_ts;
            }
            matched_refs.push(cand);
        }

        let sys_now_ms = if ctx.now_ms > 0 {
            ctx.now_ms
        } else {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0)
        };
        let effective_ctx = SearchContext {
            active_app: ctx.active_app,
            now_ms: sys_now_ms.max(max_cand_ts),
        };

        filter_and_rank_candidate_refs_top_k(&matched_refs, &parsed, effective_ctx, limit)
    }

    /// Returns the exact 0-based index of `id` inside the unfiltered timeline for `tab`,
    /// matching [`Self::query`] (`sorted_slots` ordering and `hide_favorites_in_all` filtering).
    pub fn locate_timeline_index(
        &self,
        id: ClipItemId,
        tab: FilterTab,
        hide_favorites_in_all: bool,
    ) -> Option<usize> {
        if tab == FilterTab::Accounts || !self.id_to_slot.contains_key(&id) {
            return None;
        }
        let exclude_favorites = hide_favorites_in_all && tab == FilterTab::All;
        let mut pos = 0usize;
        for &slot in &self.sorted_slots {
            if (exclude_favorites && self.is_pinned[slot])
                || !columns_match_filter_tab(
                    self.kinds[slot],
                    self.subtypes[slot],
                    self.is_pinned[slot],
                    tab,
                )
            {
                continue;
            }
            if self.ids[slot] == id {
                return Some(pos);
            }
            pos += 1;
        }
        None
    }

    /// Verifies structural SoA invariants, `char_masks` and `subseq_pair_masks` synchronization,
    /// `id_to_slot` bijection, `sorted_slots` ordering, and soft-cap eviction rules.
    pub fn validate_invariants(&self) -> Result<(), String> {
        let n = self.ids.len();
        if self.kinds.len() != n
            || self.subtypes.len() != n
            || self.is_pinned.len() != n
            || self.pin_orders.len() != n
            || self.group_ids.len() != n
            || self.updated_at_ms.len() != n
            || self.char_masks.len() != n
            || self.subseq_pair_masks.len() != n
            || self.candidates.len() != n
            || self.id_to_slot.len() != n
            || self.sorted_slots.len() != n
        {
            return Err(format!(
                "SoA column length mismatch: ids={n}, kinds={}, subtypes={}, is_pinned={}, pin_orders={}, group_ids={}, updated_at_ms={}, char_masks={}, pair_masks={}, candidates={}, map={}, sorted={}",
                self.kinds.len(),
                self.subtypes.len(),
                self.is_pinned.len(),
                self.pin_orders.len(),
                self.group_ids.len(),
                self.updated_at_ms.len(),
                self.char_masks.len(),
                self.subseq_pair_masks.len(),
                self.candidates.len(),
                self.id_to_slot.len(),
                self.sorted_slots.len(),
            ));
        }

        for slot in 0..n {
            let id = self.ids[slot];
            if self.id_to_slot.get(&id) != Some(&slot) {
                return Err(format!(
                    "id_to_slot mismatch for {id:?}: expected Some({slot}), got {:?}",
                    self.id_to_slot.get(&id)
                ));
            }
            let sum = &self.candidates[slot].summary;
            let (expected_mask, expected_pair_mask) =
                compute_haystack_masks(&self.candidates[slot]);
            if sum.id != id
                || sum.kind != self.kinds[slot]
                || sum.subtype != self.subtypes[slot]
                || sum.is_pinned != self.is_pinned[slot]
                || sum.pin_order != self.pin_orders[slot]
                || sum.group_id != self.group_ids[slot]
                || sum.updated_at_ms != self.updated_at_ms[slot]
                || expected_mask != self.char_masks[slot]
                || expected_pair_mask != self.subseq_pair_masks[slot]
            {
                return Err(format!(
                    "SoA column value out of sync with candidate summary at slot {slot} ({id:?})"
                ));
            }
        }

        // With n valid slots, strict order on keys ending in unique IDs implies a permutation.
        if self.sorted_slots.iter().any(|&slot| slot >= n) {
            return Err("sorted slot out of bounds".into());
        }
        for pair in self.sorted_slots.windows(2) {
            if self.slot_sort_key(pair[0]) >= self.slot_sort_key(pair[1]) {
                return Err(format!(
                    "sorted_slots out of order between slots {} and {}",
                    pair[0], pair[1]
                ));
            }
        }

        let actual_bytes: usize = self.candidates.iter().map(estimate_candidate_bytes).sum();
        if actual_bytes != self.resident_bytes {
            return Err(format!(
                "resident_bytes ({}) diverged from actual sum ({actual_bytes})",
                self.resident_bytes
            ));
        }

        if n > self.soft_cap {
            for slot in 0..n {
                if self.is_slot_evictable(slot) {
                    return Err(format!(
                        "len ({n}) exceeds soft_cap ({}) while evictable slot {slot} ({:?}) remains",
                        self.soft_cap, self.ids[slot]
                    ));
                }
            }
        }

        if self.resident_bytes > self.max_bytes {
            let evictable_count = (0..n).filter(|&slot| self.is_slot_evictable(slot)).count();
            if evictable_count > 1 {
                return Err(format!(
                    "resident_bytes ({}) exceeds max_bytes ({}) while {evictable_count} evictable slots remain",
                    self.resident_bytes, self.max_bytes
                ));
            }
        }

        Ok(())
    }

    #[inline]
    fn slot_sort_key(&self, slot: usize) -> (bool, Option<i64>, Reverse<i64>, Reverse<i64>) {
        (
            self.pin_orders[slot].is_none(),
            self.pin_orders[slot],
            Reverse(self.updated_at_ms[slot]),
            Reverse(self.ids[slot].0),
        )
    }

    fn sorted_position(&self, slot: usize) -> usize {
        let key = self.slot_sort_key(slot);
        self.sorted_slots
            .partition_point(|&other| self.slot_sort_key(other) < key)
    }

    fn rebuild_sorted_slots(&mut self) {
        let mut slots = std::mem::take(&mut self.sorted_slots);
        slots.clear();
        slots.extend(0..self.len());
        slots.sort_unstable_by_key(|&slot| self.slot_sort_key(slot));
        self.sorted_slots = slots;
    }

    fn push_or_replace_without_evict(&mut self, mut candidate: SearchCandidate) -> usize {
        candidate.summary.match_snippet = None;
        let id = candidate.summary.id;
        let incoming_bytes = estimate_candidate_bytes(&candidate);
        if let Some(&slot) = self.id_to_slot.get(&id) {
            let old_bytes = estimate_candidate_bytes(&self.candidates[slot]);
            if !searchable_fields(&self.candidates[slot]).eq(searchable_fields(&candidate)) {
                (self.char_masks[slot], self.subseq_pair_masks[slot]) =
                    compute_haystack_masks(&candidate);
            }
            self.kinds[slot] = candidate.summary.kind;
            self.subtypes[slot] = candidate.summary.subtype;
            self.is_pinned[slot] = candidate.summary.is_pinned;
            self.pin_orders[slot] = candidate.summary.pin_order;
            self.group_ids[slot] = candidate.summary.group_id;
            self.updated_at_ms[slot] = candidate.summary.updated_at_ms;
            self.candidates[slot] = candidate;
            self.resident_bytes = self
                .resident_bytes
                .saturating_sub(old_bytes)
                .saturating_add(incoming_bytes);
            return slot;
        }

        let slot = self.ids.len();
        let (char_mask, pair_mask) = compute_haystack_masks(&candidate);
        self.ids.push(id);
        self.kinds.push(candidate.summary.kind);
        self.subtypes.push(candidate.summary.subtype);
        self.is_pinned.push(candidate.summary.is_pinned);
        self.pin_orders.push(candidate.summary.pin_order);
        self.group_ids.push(candidate.summary.group_id);
        self.updated_at_ms.push(candidate.summary.updated_at_ms);
        self.char_masks.push(char_mask);
        self.subseq_pair_masks.push(pair_mask);
        self.candidates.push(candidate);
        self.id_to_slot.insert(id, slot);
        self.resident_bytes = self.resident_bytes.saturating_add(incoming_bytes);
        slot
    }

    fn is_slot_evictable(&self, slot: usize) -> bool {
        evictable(&self.candidates[slot].summary)
    }

    fn evict_to_soft_cap(&mut self) {
        let mut remaining_len = self.len();
        let mut remaining_bytes = self.resident_bytes;
        if remaining_len <= self.soft_cap && remaining_bytes <= self.max_bytes {
            return;
        }
        let mut remaining_evictable = (0..remaining_len)
            .filter(|&slot| self.is_slot_evictable(slot))
            .count();
        if remaining_evictable == 0 {
            return;
        }
        let mut victims: Vec<ClipItemId> = Vec::new();
        let mut newest_victim_slot: Option<usize> = None;
        for &slot in self.sorted_slots.iter().rev() {
            let over_count = remaining_len > self.soft_cap;
            let over_bytes = remaining_bytes > self.max_bytes && remaining_evictable > 1;
            if !over_count && !over_bytes {
                break;
            }
            if !self.is_slot_evictable(slot) {
                continue;
            }
            remaining_len = remaining_len.saturating_sub(1);
            remaining_bytes =
                remaining_bytes.saturating_sub(estimate_candidate_bytes(&self.candidates[slot]));
            remaining_evictable = remaining_evictable.saturating_sub(1);
            newest_victim_slot = Some(slot);
            victims.push(self.ids[slot]);
        }
        let Some(newest) = newest_victim_slot else {
            return;
        };
        // The newest victim bounds every omitted row in this batch.
        self.cold_ceiling = self
            .cold_ceiling
            .max(Some(recency(&self.candidates[newest].summary)));
        if victims.len() == 1 {
            self.remove(victims[0]);
        } else {
            self.remove_many(&victims);
        }
    }

    fn swap_remove_slot(&mut self, slot: usize) {
        let removed_id = self.ids.swap_remove(slot);
        let _ = self.kinds.swap_remove(slot);
        let _ = self.subtypes.swap_remove(slot);
        let _ = self.is_pinned.swap_remove(slot);
        let _ = self.pin_orders.swap_remove(slot);
        let _ = self.group_ids.swap_remove(slot);
        let _ = self.updated_at_ms.swap_remove(slot);
        let _ = self.char_masks.swap_remove(slot);
        let _ = self.subseq_pair_masks.swap_remove(slot);
        let removed_cand = self.candidates.swap_remove(slot);
        self.resident_bytes = self
            .resident_bytes
            .saturating_sub(estimate_candidate_bytes(&removed_cand));
        self.id_to_slot.remove(&removed_id);

        if slot < self.ids.len() {
            let moved_id = self.ids[slot];
            self.id_to_slot.insert(moved_id, slot);
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn make_candidate(id: i64, text: &str, ts: i64) -> SearchCandidate {
        SearchCandidate {
            summary: ClipSummary {
                id: ClipItemId(id),
                content_hash: format!("hash_{id}"),
                kind: ClipKind::Text,
                subtype: SmartSubtype::Plain,
                detected_lang: None,
                preview_text: text.to_owned(),
                alias: String::new(),
                ocr_text: String::new(),
                thumb_ref: None,
                source_app_name: Some("Editor".to_owned()),
                is_pinned: false,
                pin_order: None,
                group_id: None,
                use_count: 1,
                byte_size: text.len() as u64,
                meta_json: "{}".to_owned(),
                created_at_ms: ts,
                updated_at_ms: ts,
                sync_uuid: String::new(),
                derived_text: None,
                has_native_formats: false,
                tags: Vec::new(),
                match_snippet: None,
            },
            search_text: text.to_owned(),
            pinyin_index: String::new(),
            paste_count: 0,
            last_pasted_at_ms: None,
            paste_apps_json: "{}".to_owned(),
        }
    }

    #[test]
    fn evicts_oldest_ordinary_entries_while_preserving_pinned_favorited_and_grouped() -> TestResult
    {
        let mut hot = HotIndex::new(3);

        let mut fav = make_candidate(1, "fav", 10);
        fav.summary.is_pinned = true;

        let mut top_pin = make_candidate(2, "top-pin", 20);
        top_pin.summary.pin_order = Some(1);

        let mut grouped = make_candidate(3, "grouped", 30);
        grouped.summary.group_id = Some(GroupId(1));

        let old_plain = make_candidate(4, "old-plain", 40);
        let new_plain = make_candidate(5, "new-plain", 50);

        for c in [fav, top_pin, grouped, old_plain, new_plain] {
            hot.upsert(c);
        }
        hot.set_total_db_count(5);

        assert_eq!(hot.len(), 3);
        assert!(hot.contains(ClipItemId(1)));
        assert!(hot.contains(ClipItemId(2)));
        assert!(hot.contains(ClipItemId(3)));
        assert!(!hot.contains(ClipItemId(4)));
        assert!(!hot.contains(ClipItemId(5)));
        assert!(!hot.is_complete_mirror());
        hot.validate_invariants()?;

        assert!(hot.update_favorite(ClipItemId(1), false));
        hot.upsert(make_candidate(6, "fresh-plain", 60));
        assert_eq!(hot.len(), 3);
        assert!(!hot.contains(ClipItemId(1)));
        assert!(hot.contains(ClipItemId(6)));
        hot.validate_invariants()?;

        // Tagging item 6 protects it from soft-cap eviction; clearing tags evicts it once overflowed.
        assert!(hot.update_tags(ClipItemId(6), vec!["Backend".to_owned()]));
        hot.upsert(make_candidate(7, "newer-plain-7", 70));
        hot.upsert(make_candidate(8, "newer-plain-8", 80));
        assert!(hot.contains(ClipItemId(6)));
        let tag_hits = hot.query(
            FilterTab::All,
            None,
            "tag:#backend",
            false,
            SearchContext::default(),
            10,
        );
        assert_eq!(tag_hits.len(), 1);
        assert_eq!(tag_hits[0].id, ClipItemId(6));
        assert!(hot.update_tags(ClipItemId(6), Vec::new()));
        hot.upsert(make_candidate(9, "newest-plain-9", 90));
        assert!(!hot.contains(ClipItemId(6)));
        hot.validate_invariants()?;

        Ok(())
    }

    #[test]
    fn fast_soa_query_orders_top_pinned_first_and_respects_favorite_hiding() -> TestResult {
        let mut c1 = make_candidate(1, "older plain", 100);
        c1.summary.subtype = SmartSubtype::Code;
        let mut c2 = make_candidate(2, "favorite code", 200);
        c2.summary.is_pinned = true;
        c2.summary.subtype = SmartSubtype::Code;
        let c3 = make_candidate(3, "newest plain", 300);
        let mut c4 = make_candidate(4, "pinned top", 50);
        c4.summary.pin_order = Some(1);

        let hot = HotIndex::from_candidates(vec![c1, c2, c3, c4], 4, 10);
        assert!(hot.is_complete_mirror());
        hot.validate_invariants()?;

        let all_hidden = hot.query(FilterTab::All, None, "", true, SearchContext::default(), 10);
        let ids: Vec<i64> = all_hidden.iter().map(|s| s.id.0).collect();
        assert_eq!(ids, vec![4, 3, 1]);

        let code_all = hot.query(
            FilterTab::Code,
            None,
            "",
            true,
            SearchContext::default(),
            10,
        );
        let code_ids: Vec<i64> = code_all.iter().map(|s| s.id.0).collect();
        assert_eq!(code_ids, vec![2, 1]);

        let searched = hot.query(
            FilterTab::All,
            None,
            "favorite",
            true,
            SearchContext::default(),
            10,
        );
        assert_eq!(searched.len(), 1);
        assert_eq!(searched[0].id, ClipItemId(2));

        Ok(())
    }

    #[test]
    fn char_mask_saturates_alpha_bits_for_non_ascii_diacritics_and_handles_negation_or_syntax() {
        let eclair = make_candidate(1, "Éclair Café 2026", 100);
        let mask = compute_haystack_char_mask(&eclair);
        assert_eq!(mask & ALL_ASCII_ALNUM_MASK, ALL_ASCII_ALNUM_MASK);
        let req = compute_query_required_mask("eclair 2026");
        assert_eq!(mask & req, req);

        assert_eq!(compute_query_required_mask("alpha | beta"), 0);
        let neg_req = compute_query_required_mask("rust !python");
        let rust_only = compute_query_required_mask("rust");
        assert_eq!(neg_req, rust_only);
    }

    #[test]
    fn invariant_checker_rejects_duplicate_and_out_of_bounds_slots() {
        let mut hot = HotIndex::from_candidates(
            vec![make_candidate(1, "x", 0), make_candidate(2, "y", 0)],
            2,
            2,
        );
        hot.sorted_slots = vec![1, 1];
        assert!(hot.validate_invariants().is_err());
        hot.sorted_slots = vec![1, 2];
        assert!(hot.validate_invariants().is_err());
    }

    proptest! {
        #[test]
        fn bulk_delete_matches_single_removals_with_duplicate_and_missing_ids(
            ids in prop::collection::vec(0i64..64, 0..90)
        ) {
            let rows = (0..48).map(|i| make_candidate(i, "same", i % 4)).collect();
            let mut bulk = HotIndex::from_candidates(rows, 48, 48);
            let mut single = bulk.clone();
            let ids: Vec<_> = ids.into_iter().map(ClipItemId).collect();
            for &id in &ids {
                single.remove(id);
            }
            bulk.remove_many(&ids);
            prop_assert!(bulk.validate_invariants().is_ok());
            let query = |hot: &HotIndex| hot.query(FilterTab::All, None, "", false, SearchContext::default(), 48);
            prop_assert_eq!(query(&bulk), query(&single));
        }

        #[test]
        fn char_mask_prefilter_produces_identical_results_to_unfiltered_brute_force(
            entries in prop::collection::vec(
                (
                    "[A-Za-z0-9 _\\-./:ÉéÄäÖöÜüñøПривет剪贴板]{1,40}",
                    "[A-Za-z0-9 _\\-Éé]{0,16}",
                    "[a-z0-9 ]{0,16}",
                    "[A-Za-z0-9]{0,12}",
                ),
                1..32
            ),
            query in "[A-Za-z0-9 !|/_:\\-Éé剪]{0,24}",
            limit in 1usize..25,
        ) {
            let mut candidates = Vec::with_capacity(entries.len());
            for (idx, (body, alias, pinyin, ocr)) in entries.into_iter().enumerate() {
                let mut cand = make_candidate((idx + 1) as i64, &body, (idx as i64 + 1) * 100);
                cand.summary.alias = alias;
                cand.pinyin_index = pinyin;
                cand.summary.ocr_text = ocr;
                candidates.push(cand);
            }

            let count = candidates.len() as u64;
            let hot = HotIndex::from_candidates(candidates, count, 64);
            prop_assert!(hot.validate_invariants().is_ok());

            let ctx = SearchContext {
                active_app: Some("Editor"),
                now_ms: 100_000,
            };
            let spec = HotQuerySpec {
                tab: FilterTab::All,
                group_id: None,
                query: &query,
                hide_favorites_in_all: false,
                ctx,
                limit,
            };
            let with_mask = hot.query_internal(spec, true);
            let brute_force = hot.query_internal(spec, false);
            prop_assert_eq!(with_mask, brute_force);
        }
    }

    #[test]
    fn counterexample_clear_unpinned_resets_stale_max_cold_ceiling() {
        // When `from_prefix` receives a prefix composed entirely of top-pinned rows, it conservatively
        // sets `cold_ceiling = (i64::MAX, i64::MAX)`. After `clear_unpinned()`, that stale ceiling
        // must be cleared so subsequent ordinary evictions re-establish a tight ceiling and allow
        // hot-page coverage to work again.
        let mut pinned_prefix = Vec::new();
        for id in 1..=3 {
            let mut cand = make_candidate(id, &format!("pin-{id}"), id * 10);
            cand.summary.pin_order = Some(id);
            pinned_prefix.push(cand);
        }
        let mut hot = HotIndex::from_prefix(pinned_prefix, Vec::new(), 10, 3);
        assert_eq!(hot.cold_ceiling, Some((i64::MAX, i64::MAX)));

        hot.clear_unpinned();
        assert_eq!(hot.cold_ceiling, None);

        // Unpin items so ordinary rows can evict cleanly under soft_cap = 3.
        hot.sync_pin_orders(&[]);
        hot.clear_unpinned();
        hot.set_total_db_count(0);

        for id in 10..=15 {
            hot.upsert(make_candidate(id, &format!("row-{id}"), id * 100));
            hot.set_total_db_count((id - 9) as u64);
        }
        assert!(hot.validate_invariants().is_ok());
        let page = hot.query(FilterTab::All, None, "", false, SearchContext::default(), 2);
        assert_eq!(page.len(), 2);
        assert!(
            hot.covers_page_end(&page[1]),
            "stale MAX cold_ceiling must not permanently disable hot page coverage"
        );
    }

    #[test]
    fn property_clear_unpinned_never_retains_stale_cold_ceiling() {
        for soft_cap in [1usize, 2, 4, 8] {
            for total in (soft_cap + 1)..=(soft_cap + 6) {
                let mut rows = Vec::new();
                for i in 1..=total {
                    let mut cand = make_candidate(i as i64, &format!("item-{i}"), (i as i64) * 50);
                    if i == 1 {
                        cand.summary.is_pinned = true;
                    }
                    rows.push(cand);
                }
                let mut hot = HotIndex::from_candidates(rows, total as u64, soft_cap);
                assert!(hot.cold_ceiling.is_some());
                hot.clear_unpinned();
                assert_eq!(hot.cold_ceiling, None);
                assert!(hot.validate_invariants().is_ok());
            }
        }
    }

    #[test]
    fn counterexample_hot_index_byte_budget_bounds_huge_text_history_and_protects_pinned() {
        let mut rows = Vec::new();
        let big_chunk = "B".repeat(32 * 1024);
        for id in 1..=20_i64 {
            let mut cand = make_candidate(id, &format!("{id:03}-{big_chunk}"), id * 100);
            if id == 1 {
                cand.summary.is_pinned = true;
            }
            if id == 2 {
                cand.summary.pin_order = Some(1);
            }
            rows.push(cand);
        }

        let hot = HotIndex::from_candidates_with_byte_budget(rows, 20, 5_000, 200 * 1024);
        assert!(hot.validate_invariants().is_ok());
        assert!(
            hot.contains(ClipItemId(1)) && hot.contains(ClipItemId(2)),
            "protected favorite and top-pinned rows must never be evicted by byte budget"
        );
        assert!(
            hot.len() < 20,
            "byte budget must evict oldest unprotected huge-text rows before hitting count cap"
        );
        assert!(hot.resident_bytes() <= 200 * 1024);
        assert!(hot.cold_ceiling.is_some());
    }

    proptest! {
        #[test]
        fn property_hot_index_byte_budget_maintains_resident_bytes_and_invariants(
            ops in prop::collection::vec((0u8..4u8, 1i64..24i64, 0usize..4096usize, any::<bool>()), 1..64)
        ) {
            let mut hot = HotIndex::with_byte_budget(12, 12 * 1024);
            for (step, (op, id, payload_len, pinned)) in ops.into_iter().enumerate() {
                match op {
                    0 | 1 => {
                        let mut cand = make_candidate(id, &"z".repeat(payload_len), (step as i64 + 1) * 10);
                        cand.summary.is_pinned = pinned;
                        hot.upsert(cand);
                    }
                    2 => {
                        let _ = hot.update_alias(ClipItemId(id), &"a".repeat(payload_len / 4));
                    }
                    _ => {
                        let _ = hot.update_tags(
                            ClipItemId(id),
                            if pinned { vec!["keep".to_owned()] } else { Vec::new() },
                        );
                    }
                }
                prop_assert!(hot.validate_invariants().is_ok());
            }
        }
    }
}
