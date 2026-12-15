//! Snapshot list synchronization, vault category filtering, thumbnail warming,
//! two-tier standby cache reclamation, hover-preview resolution, active entry loading,
//! and transient feedback for [`HistoryPanel`].

use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cbx_engine::{ViewFilterState, parse_data_image_uri, parse_query};
use cbx_model::{
    ClipItem, ClipItemId, ClipKind, FilterTab, GroupId, SmartSubtype, VaultFilterTab, VaultRowMeta,
};
use cbx_storage::downscale_image_for_gpu_budget;
use cbx_ui_primitives::sync_readonly_textarea;
use gpui_kit::{Context, Image, ImageFormat, ListOffset, Window, px};

use crate::history::preview::{PreparedPreview, decode_base64_bytes};
use crate::history::undo::UNDO_TTL;
use crate::image_registry::{PREVIEW_GPU_MAX_EDGE, THUMB_GPU_MAX_EDGE};
use crate::platform_bridge::supports_trusted_vault_keyring;

use super::{
    HistoryPanel, HoverPreviewContent, HoverPreviewRequest, HoverPreviewTarget,
    INITIAL_FETCH_LIMIT, MAX_FETCH_LIMIT, PanelRequest, RowEntry, SLIM_LIST_TOP_LOGICAL_Y,
    ToastBanner, WARM_THUMB_BATCH,
};

/// Maximum number of prepared clip preview pairs retained in [`BoundedPreviewCache`].
pub(crate) const MAX_ITEM_CACHE_ENTRIES: usize = 8;
/// Maximum total estimated RAM bytes retained across [`BoundedPreviewCache`] (`2 MiB`).
pub(crate) const MAX_ITEM_CACHE_BYTES: usize = 2 * 1024 * 1024;
/// Single items larger than `512 KiB` bypass preview caching so switching away frees their heap
/// payload immediately rather than pinning megabytes of raw logs or JSON in RAM.
pub(crate) const MAX_SINGLE_CACHED_ITEM_BYTES: usize = 512 * 1024;
/// Maximum encoded Base64 payload size accepted for inline `data:image/*` preview rendering.
const MAX_DATA_URI_IMAGE_CHARS: usize = 16 * 1024 * 1024;
/// Extra trailing rows loaded beyond a jumped clip so surrounding history context is immediately
/// scrollable below the focused item.
const TIMELINE_JUMP_TRAILING_BUFFER: usize = 40;
/// Hard ceiling for automatic window expansion during a deep-history timeline jump.
const TIMELINE_JUMP_MAX_FETCH_LIMIT: usize = 10_000;

/// Determines which unfiltered timeline tab a clip item can jump to from the current view.
///
/// Returns `None` when the panel is already displaying that clip's unfiltered timeline so the
/// action stays hidden during ordinary browsing:
/// - Ordinary clips (and favorited clips when `hide_favorites_in_all == false`) jump to
///   `FilterTab::All` whenever the active tab is not `All`, a group filter is active, or the
///   search query (committed or pending) is non-empty.
/// - Favorited clips when `hide_favorites_in_all == true` are intentionally excluded from the
///   unfiltered `All` timeline, so they jump to the unfiltered `FilterTab::Favorites` timeline
///   only while a search query, group filter, or non-`Favorites` tab narrows the list.
pub(crate) fn resolve_timeline_jump_target(
    active_tab: FilterTab,
    active_group: Option<GroupId>,
    search_query: &str,
    pending_search_query: Option<&str>,
    clip_is_favorited: bool,
    hide_favorites_in_all: bool,
) -> Option<FilterTab> {
    let effective_query = pending_search_query.unwrap_or(search_query);
    let has_query = !effective_query.trim().is_empty();
    let has_group = active_group.is_some();
    let target_tab = if clip_is_favorited && hide_favorites_in_all {
        FilterTab::Favorites
    } else {
        FilterTab::All
    };
    if active_tab == target_tab && !has_group && !has_query {
        None
    } else {
        Some(target_tab)
    }
}

/// Computes the list fetch limit needed so a clip at 0-based `target_pos` is loaded along with
/// trailing timeline context rows.
pub(crate) fn compute_timeline_jump_fetch_limit(
    target_pos: Option<usize>,
    current_limit: usize,
) -> usize {
    match target_pos {
        Some(pos) => pos
            .saturating_add(1)
            .saturating_add(TIMELINE_JUMP_TRAILING_BUFFER)
            .clamp(INITIAL_FETCH_LIMIT, TIMELINE_JUMP_MAX_FETCH_LIMIT),
        None => current_limit.clamp(INITIAL_FETCH_LIMIT, MAX_FETCH_LIMIT),
    }
}

/// Computes the top row index that centers `target_idx` within a viewport showing `visible_rows`
/// rows without overscrolling past the tail of `total_rows`.
pub(crate) fn compute_centered_scroll_top_index(
    target_idx: usize,
    total_rows: usize,
    visible_rows: usize,
) -> usize {
    if total_rows == 0 {
        return 0;
    }
    let visible = visible_rows.max(1);
    let max_top = total_rows.saturating_sub(visible);
    target_idx.saturating_sub(visible / 2).min(max_top)
}

/// Estimates the heap footprint in bytes of a cached `(ClipItem, PreparedPreview)` pair.
pub(crate) fn estimate_cached_preview_bytes(item: &ClipItem, prep: &PreparedPreview) -> usize {
    let format_bytes: usize = item
        .formats
        .iter()
        .map(|f| f.format_name.len().saturating_add(64))
        .sum();
    item.full_text
        .len()
        .saturating_add(item.payload_inline.as_deref().map_or(0, str::len))
        .saturating_add(format_bytes)
        .saturating_add(item.summary.preview_text.len())
        .saturating_add(item.summary.ocr_text.len())
        .saturating_add(item.summary.meta_json.len())
        .saturating_add(prep.plain_truncated.len())
        .saturating_add(prep.code_formatted.len())
        .saturating_add(prep.code_visible.len())
        .saturating_add(prep.json_minified.as_deref().map_or(0, str::len))
        .saturating_add(prep.base64_decoded_full.as_deref().map_or(0, str::len))
        .saturating_add(512)
}

/// Dual-bounded (entry count + estimated byte budget) LRU cache for cold clip previews.
/// Oversized single payloads (`> MAX_SINGLE_CACHED_ITEM_BYTES`) are intentionally not cached.
pub(crate) struct BoundedPreviewCache {
    entries: HashMap<ClipItemId, (ClipItem, PreparedPreview, usize)>,
    order: VecDeque<ClipItemId>,
    total_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
    max_single_bytes: usize,
}

impl BoundedPreviewCache {
    pub(super) fn new() -> Self {
        Self::with_limits(
            MAX_ITEM_CACHE_ENTRIES,
            MAX_ITEM_CACHE_BYTES,
            MAX_SINGLE_CACHED_ITEM_BYTES,
        )
    }

    pub(crate) fn with_limits(
        max_entries: usize,
        max_bytes: usize,
        max_single_bytes: usize,
    ) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1),
            max_single_bytes,
        }
    }

    pub(super) fn get(&mut self, id: &ClipItemId) -> Option<(&ClipItem, &PreparedPreview)> {
        if !self.entries.contains_key(id) {
            return None;
        }
        if self.order.back() != Some(id) {
            self.order.retain(|x| x != id);
            self.order.push_back(*id);
        }
        self.entries.get(id).map(|(it, prep, _)| (it, prep))
    }

    pub(super) fn insert(&mut self, id: ClipItemId, value: (ClipItem, PreparedPreview)) {
        let est = estimate_cached_preview_bytes(&value.0, &value.1);
        if est > self.max_single_bytes || est > self.max_bytes {
            self.remove(&id);
            return;
        }
        self.remove(&id);
        while !self.entries.is_empty()
            && (self.entries.len() >= self.max_entries
                || self.total_bytes.saturating_add(est) > self.max_bytes)
        {
            if let Some(old_id) = self.order.pop_front() {
                if let Some((_, _, old_bytes)) = self.entries.remove(&old_id) {
                    self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
                }
            } else {
                break;
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(est);
        self.entries.insert(id, (value.0, value.1, est));
        self.order.push_back(id);
    }

    pub(super) fn remove(&mut self, id: &ClipItemId) {
        if let Some((_, _, old_bytes)) = self.entries.remove(id) {
            self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
            self.order.retain(|x| x != id);
        }
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total_bytes = 0;
    }

    pub(super) fn shrink_to_fit(&mut self) {
        self.entries.shrink_to_fit();
        self.order.shrink_to_fit();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

/// Resolves the active row index after a list refresh while locking onto `anchored_clip_id`
/// whenever present (so `move_to_top_on_use` or background reorders never silently shift focus
/// onto an unrelated entry).
pub(crate) fn resolve_anchored_active_index(
    rows: &[RowEntry],
    prev_index: Option<usize>,
    anchored_clip_id: Option<ClipItemId>,
) -> Option<usize> {
    if rows.is_empty() {
        return None;
    }
    if let Some(target_id) = anchored_clip_id
        && let Some(pos) = rows
            .iter()
            .position(|row| matches!(row, RowEntry::Clip(summary) if summary.id == target_id))
    {
        return Some(pos);
    }
    match prev_index {
        None => Some(0),
        Some(idx) if idx >= rows.len() => Some(rows.len() - 1),
        Some(idx) => Some(idx),
    }
}

fn vault_row_matches_tokens(row: &VaultRowMeta, tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return true;
    }
    let title = row.title.to_lowercase();
    let user = row.username.to_lowercase();
    let url = row.login_url.to_lowercase();
    let note = row.note.to_lowercase();
    let py = row.pinyin_index.to_lowercase();
    tokens.iter().all(|tok| {
        title.contains(tok)
            || user.contains(tok)
            || url.contains(tok)
            || note.contains(tok)
            || py.contains(tok)
    })
}

/// Filters password-free [`VaultRowMeta`] entries inside the `Accounts` tab by category tab
/// (`All / Common / Work / Server`) and optional search query tokens.
pub(crate) fn filter_vault_rows_for_accounts_tab(
    vault_rows: &[VaultRowMeta],
    category_tab: VaultFilterTab,
    raw_query: &str,
    limit: usize,
) -> Vec<VaultRowMeta> {
    if limit == 0 || vault_rows.is_empty() {
        return Vec::new();
    }
    let trimmed = raw_query.trim();
    let tokens: Vec<String> = if trimmed.is_empty() {
        Vec::new()
    } else {
        let parsed = parse_query(trimmed);
        let src = if parsed.type_filter == Some(FilterTab::Accounts) {
            parsed.free_text.trim()
        } else {
            trimmed
        };
        src.split_whitespace().map(str::to_lowercase).collect()
    };

    vault_rows
        .iter()
        .filter(|row| category_tab.matches(row.category) && vault_row_matches_tokens(row, &tokens))
        .take(limit)
        .cloned()
        .collect()
}

/// Filters password-free [`VaultRowMeta`] entries against the `All`-tab search query
/// (case-insensitive across `title`, `username`, `login_url`, `note`, and `pinyin_index`),
/// returning up to `limit` hits.
pub(crate) fn filter_vault_rows_for_all_tab(
    vault_rows: &[VaultRowMeta],
    raw_query: &str,
    limit: usize,
) -> Vec<VaultRowMeta> {
    let trimmed = raw_query.trim();
    if trimmed.is_empty() || limit == 0 || vault_rows.is_empty() {
        return Vec::new();
    }
    let parsed = parse_query(trimmed);
    if let Some(tf) = parsed.type_filter
        && tf != FilterTab::Accounts
    {
        return Vec::new();
    }
    let needle_src = if parsed.type_filter == Some(FilterTab::Accounts) {
        parsed.free_text.trim()
    } else {
        trimmed
    };
    if needle_src.is_empty() {
        return vault_rows.iter().take(limit).cloned().collect();
    }
    let tokens: Vec<String> = needle_src
        .split_whitespace()
        .map(str::to_lowercase)
        .collect();
    vault_rows
        .iter()
        .filter(|row| vault_row_matches_tokens(row, &tokens))
        .take(limit)
        .cloned()
        .collect()
}

pub(crate) fn load_data_uri_image(raw: &str, max_edge: u32) -> Option<Arc<Image>> {
    if raw.len() > MAX_DATA_URI_IMAGE_CHARS {
        return None;
    }
    let (mime_sub, b64) = parse_data_image_uri(raw)?;
    let bytes = decode_base64_bytes(b64)?;
    let fmt = match mime_sub {
        "png" => ImageFormat::Png,
        "jpeg" | "jpg" => ImageFormat::Jpeg,
        "webp" => ImageFormat::Webp,
        "gif" => ImageFormat::Gif,
        _ => return None,
    };
    if fmt == ImageFormat::Gif {
        if let Some(bounded) = downscale_image_for_gpu_budget(&bytes, max_edge) {
            if !bounded.was_resized {
                return Some(Arc::new(Image::from_bytes(ImageFormat::Gif, bytes)));
            }
            return Some(Arc::new(Image::from_bytes(ImageFormat::Png, bounded.bytes)));
        }
        return None;
    }
    let bounded = downscale_image_for_gpu_budget(&bytes, max_edge)?;
    Some(Arc::new(Image::from_bytes(ImageFormat::Png, bounded.bytes)))
}

/// Returns the localized top search input placeholder string matching `tab`.
pub(super) fn search_placeholder_for_tab(tab: FilterTab) -> String {
    search_placeholder_in_locale(tab, crate::i18n::current_locale())
}

fn search_placeholder_in_locale(tab: FilterTab, locale: &str) -> String {
    let key = if matches!(tab, FilterTab::Accounts) {
        "vault.search_placeholder"
    } else {
        "search.placeholder_slim"
    };
    crate::i18n::translate_in_locale(locale, key).into_owned()
}

impl HistoryPanel {
    /// Shows a standard transient toast message (`2.8s`).
    pub(super) fn show_toast(&mut self, msg: String, cx: &mut Context<'_, Self>) {
        let now = Instant::now();
        self.toast_banner = Some(ToastBanner {
            message: msg,
            shown_at: now,
            undoable: false,
        });
        self.toast_clear_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(2850))
                .await;
            let _ = weak.update(cx, |panel, cx| {
                if panel.toast_banner.as_ref().is_some_and(|b| {
                    !b.undoable && b.shown_at.elapsed() >= Duration::from_millis(2750)
                }) {
                    panel.toast_banner = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    /// Shows a compact deletion Undo capsule (`4.0s` visual display while `Ctrl+Z` remains valid for `UNDO_TTL = 30s`).
    pub(super) fn show_undo_toast(&mut self, msg: String, cx: &mut Context<'_, Self>) {
        let now = Instant::now();
        self.toast_banner = Some(ToastBanner {
            message: msg,
            shown_at: now,
            undoable: true,
        });
        self.toast_clear_task = Some(cx.spawn(async move |weak, cx| {
            let visual_ttl = Duration::from_millis(4000);
            cx.background_executor().timer(visual_ttl).await;
            let _ = weak.update(cx, |panel, cx| {
                if panel.toast_banner.as_ref().is_some_and(|b| {
                    b.undoable && b.shown_at.elapsed() >= Duration::from_millis(3900)
                }) {
                    panel.toast_banner = None;
                    cx.notify();
                }
            });
            cx.background_executor()
                .timer(UNDO_TTL.saturating_sub(visual_ttl))
                .await;
            let _ = weak.update(cx, |panel, _| {
                panel.undo_stack.prune_expired_at(Instant::now());
            });
        }));
        cx.notify();
    }

    /// Pulls any queued transient Toast notification from `AppRuntime` and schedules auto-dismissal.
    pub fn sync_pending_toast(&mut self, cx: &mut Context<'_, Self>) {
        let Some(msg) = self.runtime.take_pending_toast() else {
            return;
        };
        self.show_toast(msg, cx);
    }

    /// Reloads visible rows from `CoreEngineActor` snapshots without moving the scroll viewport.
    pub fn refresh_items(&mut self, cx: &mut Context<'_, Self>) {
        self.refresh_items_with_scroll(cx, false);
    }

    pub(super) fn refresh_items_with_scroll(
        &mut self,
        cx: &mut Context<'_, Self>,
        reset_scroll: bool,
    ) {
        let prev_scroll = self.list_state.logical_scroll_top();
        let anchored_clip_id = if reset_scroll {
            None
        } else {
            self.active_index
                .and_then(|idx| self.rows.get(idx))
                .and_then(|row| match row {
                    RowEntry::Clip(summary) => Some(summary.id),
                    RowEntry::Vault(_) => None,
                })
        };
        let cfg = self.runtime.snapshot_config();
        let tab = self.active_tab;
        let query = self.search_query.clone();
        let group = self.active_group;

        self.pointer_hovered_index = None;

        let pre_snap = self.runtime.render_snapshot();
        if tab == FilterTab::Accounts
            && supports_trusted_vault_keyring()
            && !pre_snap.vault_unlocked
            && self
                .runtime
                .engine
                .try_unlock_vault_trusted()
                .unwrap_or(false)
        {
            self.runtime.sync_daemon_vault_dek_after_unlock();
        }

        if !query.trim().is_empty() || self.fetch_limit > 200 {
            self.runtime.expand_hot_index_if_needed();
        }

        let _ = self.runtime.engine.set_filter(ViewFilterState {
            active_tab: tab,
            active_group_id: group,
            search_query: query.clone(),
            active_app: self.runtime.last_foreground_app_name(),
            limit: self.fetch_limit,
        });
        // Zero-I/O FIFO barrier ensuring the snapshot read below deterministically reflects any
        // preceding `SetFilter` or `LockVault` command without scanning CAS thumbnails on disk.
        let _ = self.runtime.engine.sync_barrier();

        let snap = self.runtime.render_snapshot();
        self.groups = snap.groups.to_vec();
        let vault_unlocked = snap.vault_unlocked;
        self.vault_initialized = snap.vault_exists;
        self.vault_has_passphrase = snap.vault_has_passphrase;
        if !vault_unlocked {
            self.revealed_vault_secret = None;
            self.vault_ui.reveal_password = false;
        }

        let mut combined = Vec::new();
        if tab == FilterTab::Accounts {
            if vault_unlocked {
                let filtered = filter_vault_rows_for_accounts_tab(
                    &snap.vault_rows,
                    self.vault_ui.active_category_tab,
                    &query,
                    200,
                );
                self.total_count = filtered.len() as u64;
                for entry in filtered {
                    combined.push(RowEntry::Vault(entry));
                }
            } else {
                self.total_count = 0;
            }
        } else {
            if tab == FilterTab::All && vault_unlocked && !query.trim().is_empty() {
                for entry in filter_vault_rows_for_all_tab(&snap.vault_rows, &query, 5) {
                    combined.push(RowEntry::Vault(entry));
                }
            }
            for clip in snap.clips.iter() {
                combined.push(RowEntry::Clip(Box::new(clip.clone())));
            }
            self.total_count = snap.total_clip_count;
        }

        self.rows = Rc::from(combined);
        self.multi_selection.retain_in_rows(&self.rows);
        self.selected_item = None;
        self.prepared_preview = None;
        let row_stride = self.current_list_row_stride(&cfg);
        self.list_state
            .reset_with_uniform_height(self.rows.len(), px(row_stride));
        if !reset_scroll
            && !self.rows.is_empty()
            && (prev_scroll.item_ix > 0 || f32::from(prev_scroll.offset_in_item) > 0.5)
        {
            let mut clamped_scroll = prev_scroll;
            clamped_scroll.item_ix = clamped_scroll.item_ix.min(self.rows.len() - 1);
            self.list_state.scroll_to(clamped_scroll);
        }
        self.warm_visible_thumbnails();

        if self.rows.is_empty() {
            self.active_index = None;
            self.pointer_hovered_index = None;
            self.context_menu = None;
            self.selected_item = None;
            self.prepared_preview = None;
            self.selected_vault = None;
            self.revealed_vault_secret = None;
            self.vault_ui.reveal_password = false;
            self.replace_cached_image(None, false);
            if self.is_slim {
                (self.on_request)(PanelRequest::HoverPreview(None));
            }
        } else {
            if let Some(menu) = &self.context_menu
                && menu.row_index >= self.rows.len()
            {
                self.context_menu = None;
            }
            self.active_index =
                resolve_anchored_active_index(&self.rows, self.active_index, anchored_clip_id);
            self.load_preview_entry();
        }
        cx.notify();
    }

    pub(super) fn maybe_load_more(&mut self, cx: &mut Context<'_, Self>) -> bool {
        if self.active_tab != FilterTab::Accounts
            && self.rows.len() >= self.fetch_limit
            && (self.rows.len() as u64) < self.total_count
            && self.fetch_limit < MAX_FETCH_LIMIT
        {
            self.fetch_limit = (self.fetch_limit + INITIAL_FETCH_LIMIT).min(MAX_FETCH_LIMIT);
            self.refresh_items_with_scroll(cx, false);
            true
        } else {
            false
        }
    }

    pub(super) fn switch_filter_tab(&mut self, tab: FilterTab, cx: &mut Context<'_, Self>) {
        if self.active_tab == tab {
            self.scroll_list_to_top(cx);
            return;
        }
        self.search_debounce_task = None;
        let live_text = self.search_input.read(cx).value().to_string();
        self.search_query = self.pending_search_query.take().unwrap_or(live_text);
        self.active_tab = tab;
        self.retarget_tab_spring(tab);
        self.fetch_limit = INITIAL_FETCH_LIMIT;
        self.vault_ui.editor_open = false;
        self.vault_ui.reveal_password = false;
        self.vault_ui.confirm_delete_id = None;
        self.revealed_vault_secret = None;
        self.alias_editing_id = None;
        self.group_editing_id = None;
        self.confirm_clear_open = false;
        self.scoped_clear_ids = None;
        self.batch_group_modal_open = false;
        if tab == FilterTab::Accounts {
            self.batch_manage_mode = false;
        }
        self.color_picker = None;
        let _ = self.stop_lan_drop_server();
        self.context_menu = None;
        self.active_index = None;
        self.pointer_hovered_index = None;
        self.multi_selection.clear();
        (self.on_request)(PanelRequest::HoverPreview(None));
        self.refresh_items_with_scroll(cx, true);
    }

    /// Loads encrypted image thumbnails into the shared runtime cache and precomputes the first
    /// visible `PreparedPreview` entries so rapid pointer sweeps across list rows hit in-memory cache.
    fn warm_visible_thumbnails(&mut self) {
        let mut loaded_thumbs = 0usize;
        let mut loaded_previews = 0usize;
        for row in self.rows.iter() {
            if loaded_thumbs >= WARM_THUMB_BATCH && loaded_previews >= 2 {
                break;
            }
            let RowEntry::Clip(summary) = row else {
                continue;
            };
            if summary.kind == ClipKind::Image && loaded_thumbs < WARM_THUMB_BATCH {
                loaded_thumbs += 1;
                let _ = self.runtime.warm_image_thumb_from_row(summary);
            }
            if loaded_previews < 2 && summary.byte_size <= MAX_SINGLE_CACHED_ITEM_BYTES as u64 {
                loaded_previews += 1;
                let valid_cached = self.item_cache.get(&summary.id).is_some_and(|(it, _)| {
                    it.summary.updated_at_ms == summary.updated_at_ms
                        && it.summary.is_pinned == summary.is_pinned
                        && it.summary.pin_order == summary.pin_order
                        && it.summary.group_id == summary.group_id
                        && it.summary.alias == summary.alias
                        && it.summary.ocr_text == summary.ocr_text
                        && it.summary.tags == summary.tags
                });
                if !valid_cached && let Ok(item) = self.runtime.engine.load_cold_clip(summary.id) {
                    let prep = PreparedPreview::from_item(&item);
                    self.item_cache.insert(summary.id, (item, prep));
                }
            }
        }
    }

    /// Replaces the currently bound preview image handle, enqueueing any replaced GPU image for
    /// immediate atlas eviction on the next UI render pass.
    fn replace_cached_image(&mut self, next: Option<(ClipItemId, Arc<Image>)>, full_res: bool) {
        let same_ptr = match (&self.cached_image, &next) {
            (Some((_, old_img)), Some((_, new_img))) => Arc::ptr_eq(old_img, new_img),
            _ => false,
        };
        if let Some((_, old_img)) = self.cached_image.take()
            && !same_ptr
        {
            self.runtime.enqueue_evicted_gpu_image(old_img);
        }
        self.cached_image = next;
        self.cached_image_full_res = full_res && self.cached_image.is_some();
    }

    fn replace_selected_item(&mut self, next: Option<ClipItem>) {
        let dropped_large = self
            .selected_item
            .as_ref()
            .is_some_and(|it| it.full_text.len() >= MAX_SINGLE_CACHED_ITEM_BYTES)
            && self.selected_item.as_ref().map(|it| it.summary.id)
                != next.as_ref().map(|it| it.summary.id);
        self.selected_item = next;
        if dropped_large {
            self.runtime.platform.system.trim_allocator_caches();
        }
    }

    /// Releases the currently displayed full-resolution preview image handle, clears multi-selection,
    /// and zeroizes any revealed vault password when hiding the panel or collapsing to the mini-capsule.
    pub fn release_full_preview_image(&mut self) -> Option<Arc<Image>> {
        let _ = self.stop_lan_drop_server();
        self.batch_manage_mode = false;
        self.batch_group_modal_open = false;
        self.scoped_clear_ids = None;
        self.multi_selection.clear();
        self.revealed_vault_secret = None;
        self.vault_ui.reveal_password = false;
        self.cached_image_full_res = false;
        self.cached_image.take().map(|(_, img)| img)
    }

    /// Light standby (`10s`) reclamation: drops `item_cache` parsed previews, active preview
    /// state, full-resolution preview image, revealed secrets, and text buffers while preserving
    /// lightweight list thumbnails for instant re-open within the `10s..60s` window.
    pub fn reclaim_light_idle_caches(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<Arc<Image>> {
        self.item_cache.clear();
        self.item_cache.shrink_to_fit();
        self.fetch_limit = INITIAL_FETCH_LIMIT;
        self.prepared_preview = None;
        self.replace_selected_item(None);
        self.selected_vault = None;
        self.revealed_vault_secret = None;
        self.vault_ui.reveal_password = false;
        self.row_icon_drag = None;
        self.revealed_sensitive_id = None;
        self.color_picker = None;
        let _ = self.stop_lan_drop_server();
        self.batch_manage_mode = false;
        self.batch_group_modal_open = false;
        self.scoped_clear_ids = None;
        self.multi_selection.clear();
        self.undo_stack.prune_expired_at(Instant::now());
        sync_readonly_textarea(&self.preview_textarea, "", window, cx);
        if self.content_editing_id.is_none() {
            sync_readonly_textarea(&self.content_input, "", window, cx);
        }
        self.cached_image_full_res = false;
        self.cached_image.take().map(|(_, img)| img)
    }

    /// Deep standby (`60s`) reclamation: runs light cleanup and also releases any retained
    /// `Arc<Image>` preview handle so the shell can drop its GPU sprite atlas texture explicitly.
    pub fn reclaim_deep_idle_caches(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<Arc<Image>> {
        let light_img = self.reclaim_light_idle_caches(window, cx);
        self.cached_image.take().map(|(_, img)| img).or(light_img)
    }

    fn active_preview_index(&self) -> Option<usize> {
        self.active_index
    }

    /// Computes the logical vertical top coordinate of list row `ix` inside the visual shell.
    pub(crate) fn row_visual_top_y(&self, ix: usize) -> f32 {
        let cfg = self.runtime.snapshot_config();
        let ui_scale = cfg.ui_scale_factor();
        let top_y = (SLIM_LIST_TOP_LOGICAL_Y * ui_scale).round();
        let stride = self.current_list_row_stride(&cfg);
        let top = self.list_state.logical_scroll_top();
        let delta_rows = (ix as isize - top.item_ix as isize) as f32;
        let rel_y = delta_rows * stride - f32::from(top.offset_in_item);
        (top_y + rel_y).clamp(top_y, (cfg.effective_window_height() - 48.0).max(top_y))
    }

    /// Computes the logical vertical center coordinate of list row `ix` inside the visual shell.
    pub(crate) fn row_visual_center_y(&self, ix: usize) -> f32 {
        let cfg = self.runtime.snapshot_config();
        let ui_scale = cfg.ui_scale_factor();
        let row_top = self.row_visual_top_y(ix);
        let half = self.current_list_row_stride(&cfg) * 0.5;
        (row_top + half).clamp(
            (SLIM_LIST_TOP_LOGICAL_Y * ui_scale).round() + half * 0.5,
            cfg.effective_window_height() - 33.0,
        )
    }

    pub(crate) fn hover_preview_request_for_index(
        &self,
        ix: usize,
        immediate: bool,
    ) -> Option<HoverPreviewRequest> {
        let target = match self.rows.get(ix)? {
            RowEntry::Clip(summary) => HoverPreviewTarget::Clip(summary.id),
            RowEntry::Vault(entry) => HoverPreviewTarget::Vault(entry.id),
        };
        Some(HoverPreviewRequest {
            row_index: ix,
            target,
            row_visual_center_y: self.row_visual_center_y(ix),
            immediate,
        })
    }

    /// Resolves full preview data for the external slim-mode hover popup, reusing `item_cache`
    /// and warmed GPU thumbnail handles while keeping vault rows strictly password-free.
    pub fn resolve_hover_preview_content(
        &mut self,
        target: HoverPreviewTarget,
    ) -> Option<HoverPreviewContent> {
        match target {
            HoverPreviewTarget::Clip(id) => {
                let summary_hint = self.rows.iter().find_map(|r| match r {
                    RowEntry::Clip(s) if s.id == id => Some(s),
                    _ => None,
                });
                let (item, prepared) = if let Some((it, prep)) =
                    self.item_cache.get(&id).filter(|(it, _)| {
                        summary_hint.is_none_or(|s| {
                            it.summary.updated_at_ms == s.updated_at_ms
                                && it.summary.is_pinned == s.is_pinned
                                && it.summary.pin_order == s.pin_order
                                && it.summary.group_id == s.group_id
                                && it.summary.alias == s.alias
                                && it.summary.ocr_text == s.ocr_text
                                && it.summary.derived_text == s.derived_text
                                && it.summary.tags == s.tags
                        })
                    }) {
                    (it.clone(), prep.clone())
                } else {
                    let fetched = self.runtime.engine.load_cold_clip(id).ok()?;
                    let prep = PreparedPreview::from_item(&fetched);
                    self.item_cache.insert(id, (fetched.clone(), prep.clone()));
                    (fetched, prep)
                };

                let (image, image_orig_dims) = if item.summary.kind == ClipKind::Image {
                    if let Some(cached) = self.runtime.get_or_load_image_thumb(id) {
                        (Some(cached.image), (cached.orig_w, cached.orig_h))
                    } else {
                        (
                            None,
                            (prepared.image_dims.0 as u32, prepared.image_dims.1 as u32),
                        )
                    }
                } else if item.summary.subtype == SmartSubtype::Base64 {
                    (
                        load_data_uri_image(item.full_text.trim(), THUMB_GPU_MAX_EDGE),
                        (0, 0),
                    )
                } else {
                    (None, (0, 0))
                };

                Some(HoverPreviewContent::Clip {
                    item: Rc::new(item),
                    prepared: Rc::new(prepared),
                    image,
                    image_orig_dims,
                })
            }
            HoverPreviewTarget::Vault(vid) => self.rows.iter().find_map(|r| match r {
                RowEntry::Vault(entry) if entry.id == vid => {
                    Some(HoverPreviewContent::Vault(Rc::new(entry.clone())))
                }
                _ => None,
            }),
        }
    }

    pub(super) fn load_preview_entry(&mut self) {
        let target = self
            .active_preview_index()
            .and_then(|idx| self.rows.get(idx));
        match target {
            Some(RowEntry::Clip(summary)) => {
                self.selected_vault = None;
                self.revealed_vault_secret = None;
                self.vault_ui.reveal_password = false;
                self.vault_ui.confirm_delete_id = None;
                let id = summary.id;
                let switching_clip =
                    self.selected_item.as_ref().map(|it| it.summary.id) != Some(id);
                if switching_clip {
                    self.image_actual_size = false;
                    self.image_zoom_factor = 1.0;
                    self.image_pan = (0.0, 0.0);
                    self.image_pan_drag = None;
                }
                if self.revealed_sensitive_id != Some(id) {
                    self.revealed_sensitive_id = None;
                }
                let want_full_res = self.image_actual_size;
                let image_ready = summary.kind != ClipKind::Image
                    || (self
                        .cached_image
                        .as_ref()
                        .is_some_and(|(cached_id, _)| *cached_id == id)
                        && (!want_full_res || self.cached_image_full_res));
                if self.selected_item.as_ref().is_some_and(|it| {
                    it.summary.id == id
                        && it.summary.updated_at_ms == summary.updated_at_ms
                        && it.summary.derived_text == summary.derived_text
                        && it.summary.tags == summary.tags
                }) && self
                    .prepared_preview
                    .as_ref()
                    .is_some_and(|p| p.item_id == id)
                    && image_ready
                {
                    return;
                }
                let resolved = if let Some((it, prep)) =
                    self.item_cache.get(&id).filter(|(it, _)| {
                        it.summary.updated_at_ms == summary.updated_at_ms
                            && it.summary.is_pinned == summary.is_pinned
                            && it.summary.pin_order == summary.pin_order
                            && it.summary.group_id == summary.group_id
                            && it.summary.alias == summary.alias
                            && it.summary.ocr_text == summary.ocr_text
                            && it.summary.derived_text == summary.derived_text
                            && it.summary.tags == summary.tags
                    }) {
                    Some((it.clone(), prep.clone()))
                } else {
                    self.runtime.engine.load_cold_clip(id).ok().map(|item| {
                        let prep = PreparedPreview::from_item(&item);
                        self.item_cache.insert(id, (item.clone(), prep.clone()));
                        (item, prep)
                    })
                };
                match resolved {
                    Some((item, mut prep)) => {
                        let same_cached = self
                            .cached_image
                            .as_ref()
                            .is_some_and(|(cached_id, _)| *cached_id == id)
                            && (item.summary.kind != ClipKind::Image
                                || !want_full_res
                                || self.cached_image_full_res);
                        if !same_cached {
                            let (next_img, next_full) = if item.summary.kind == ClipKind::Image {
                                let loaded = if want_full_res {
                                    self.runtime.get_or_load_image_full(id)
                                } else {
                                    self.runtime.get_or_load_image_preview(id)
                                };
                                match loaded {
                                    Some(entry) => {
                                        if (prep.image_dims.0 == 0 || prep.image_dims.1 == 0)
                                            && entry.orig_w > 0
                                            && entry.orig_h > 0
                                        {
                                            prep.image_dims =
                                                (u64::from(entry.orig_w), u64::from(entry.orig_h));
                                        }
                                        (Some((id, entry.image)), entry.is_full_res)
                                    }
                                    None => (None, false),
                                }
                            } else if item.summary.subtype == SmartSubtype::Base64 {
                                (
                                    load_data_uri_image(
                                        item.full_text.trim(),
                                        PREVIEW_GPU_MAX_EDGE,
                                    )
                                    .map(|decoded| (id, decoded)),
                                    false,
                                )
                            } else {
                                (None, false)
                            };
                            self.replace_cached_image(next_img, next_full);
                        }
                        self.replace_selected_item(Some(item));
                        self.prepared_preview = Some(prep);
                    }
                    None => {
                        self.replace_selected_item(None);
                        self.prepared_preview = None;
                        self.replace_cached_image(None, false);
                    }
                }
            }
            Some(RowEntry::Vault(entry)) => {
                let entry = entry.clone();
                self.replace_selected_item(None);
                self.prepared_preview = None;
                self.replace_cached_image(None, false);
                self.image_actual_size = false;
                self.image_zoom_factor = 1.0;
                self.image_pan = (0.0, 0.0);
                self.image_pan_drag = None;
                if self.selected_vault.as_ref().map(|e| e.id) != Some(entry.id) {
                    self.revealed_vault_secret = None;
                    self.vault_ui.reveal_password = false;
                    self.vault_ui.confirm_delete_id = None;
                }
                self.selected_vault = Some(entry);
            }
            None => {
                self.replace_selected_item(None);
                self.prepared_preview = None;
                self.selected_vault = None;
                self.revealed_vault_secret = None;
                self.vault_ui.reveal_password = false;
                self.vault_ui.confirm_delete_id = None;
                self.replace_cached_image(None, false);
                self.image_actual_size = false;
                self.image_zoom_factor = 1.0;
                self.image_pan = (0.0, 0.0);
                self.image_pan_drag = None;
            }
        }
        self.sync_lan_drop_shared_clip();
    }

    /// Upgrades the active preview image to [`crate::image_registry::FULL_GPU_MAX_EDGE`] when
    /// entering `1:1` / zoomed inspection and drops back to the compact preview texture when
    /// returning to fit-to-pane mode.
    pub(super) fn sync_active_image_resolution(&mut self) {
        let Some(item) = self.selected_item.as_ref() else {
            return;
        };
        if item.summary.kind != ClipKind::Image {
            return;
        }
        let id = item.summary.id;
        if self.image_actual_size {
            if !self.cached_image_full_res
                && let Some(entry) = self.runtime.get_or_load_image_full(id)
            {
                self.replace_cached_image(Some((id, entry.image)), entry.is_full_res);
            }
        } else if self.cached_image_full_res {
            let drained = self.runtime.drain_full_image_cache();
            for img in drained {
                self.runtime.enqueue_evicted_gpu_image(img);
            }
            if let Some(entry) = self.runtime.get_or_load_image_preview(id) {
                self.replace_cached_image(Some((id, entry.image)), entry.is_full_res);
            }
        }
    }

    pub(super) fn select_index(&mut self, index: usize, cx: &mut Context<'_, Self>) {
        if self.rows.is_empty() {
            return;
        }
        self.clear_hover_selection_guard();
        let clamped = index.min(self.rows.len() - 1);
        if self.active_index != Some(clamped)
            || (self.selected_item.is_none() && self.selected_vault.is_none())
        {
            self.active_index = Some(clamped);
            self.alias_editing_id = None;
            self.context_menu = None;
            self.list_state.scroll_to_reveal_item(clamped);
            if self.is_slim {
                self.revealed_vault_secret = None;
                self.vault_ui.reveal_password = false;
                let req = self.hover_preview_request_for_index(clamped, true);
                (self.on_request)(PanelRequest::HoverPreview(req));
                self.sync_lan_drop_shared_clip();
            } else {
                self.load_preview_entry();
            }
            cx.notify();
        }
    }

    pub(super) fn select_clip_by_id(&mut self, id: ClipItemId, cx: &mut Context<'_, Self>) {
        if let Some(new_idx) = self
            .rows
            .iter()
            .position(|row| matches!(row, RowEntry::Clip(s) if s.id == id))
        {
            self.select_index(new_idx, cx);
        }
    }

    /// Returns whether jumping a clip with `clip_is_favorited` to its unfiltered timeline should
    /// be offered under the current tab, group, and search filter state.
    pub(super) fn can_jump_clip_to_timeline(&self, clip_is_favorited: bool) -> bool {
        let hide_fav = self.runtime.snapshot_config().hide_favorites_in_all;
        resolve_timeline_jump_target(
            self.active_tab,
            self.active_group,
            &self.search_query,
            self.pending_search_query.as_deref(),
            clip_is_favorited,
            hide_fav,
        )
        .is_some()
    }

    /// Returns whether `row` supports jumping to the unfiltered timeline from the current view.
    pub(super) fn can_jump_row_to_timeline(&self, row: &RowEntry) -> bool {
        match row {
            RowEntry::Clip(summary) => self.can_jump_clip_to_timeline(summary.is_pinned),
            RowEntry::Vault(_) => false,
        }
    }

    /// Clears active search/group/tab filters, expands the list fetch window if the target clip
    /// lives deeper than `INITIAL_FETCH_LIMIT`, and centers + selects `id` inside its unfiltered
    /// timeline so neighboring historical items can be browsed immediately.
    pub(super) fn jump_to_clip_in_timeline(
        &mut self,
        id: ClipItemId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let hide_fav = self.runtime.snapshot_config().hide_favorites_in_all;
        let is_favorited = self
            .rows
            .iter()
            .find_map(|row| match row {
                RowEntry::Clip(s) if s.id == id => Some(s.is_pinned),
                _ => None,
            })
            .or_else(|| {
                self.selected_item
                    .as_ref()
                    .filter(|it| it.summary.id == id)
                    .map(|it| it.summary.is_pinned)
            })
            .unwrap_or(false);

        let target_tab = resolve_timeline_jump_target(
            self.active_tab,
            self.active_group,
            &self.search_query,
            self.pending_search_query.as_deref(),
            is_favorited,
            hide_fav,
        )
        .unwrap_or(if is_favorited && hide_fav {
            FilterTab::Favorites
        } else {
            FilterTab::All
        });

        let target_pos = self
            .runtime
            .engine
            .locate_clip_timeline_index(id, target_tab)
            .ok()
            .flatten();
        if target_pos.is_none() {
            return false;
        }

        // Clear search fields BEFORE syncing `search_input` so the `InputEvent::Change` listener
        // sees `"" == self.search_query` and becomes a zero-side-effect no-op.
        self.search_debounce_task = None;
        self.pending_search_query = None;
        self.search_query.clear();
        self.search_input
            .update(cx, |state, cx| state.set_value("", window, cx));

        self.active_group = None;
        self.group_popover_open = false;
        self.context_menu = None;
        self.external_context_anchor_row = None;
        self.alias_editing_id = None;
        self.group_editing_id = None;
        self.content_editing_id = None;
        self.confirm_clear_open = false;
        self.scoped_clear_ids = None;
        self.batch_manage_mode = false;
        self.batch_group_modal_open = false;
        self.color_picker = None;
        self.multi_selection.clear();
        let _ = self.stop_lan_drop_server();
        if self.is_slim {
            (self.on_request)(PanelRequest::HoverPreview(None));
        }

        if self.active_tab != target_tab {
            self.active_tab = target_tab;
            self.retarget_tab_spring(target_tab);
        }
        self.fetch_limit = compute_timeline_jump_fetch_limit(target_pos, self.fetch_limit);
        self.active_index = None;
        self.pointer_hovered_index = None;

        self.refresh_items_with_scroll(cx, true);

        let Some(new_idx) = self
            .rows
            .iter()
            .position(|row| matches!(row, RowEntry::Clip(s) if s.id == id))
        else {
            return false;
        };

        let cfg = self.runtime.snapshot_config();
        let stride = self.current_list_row_stride(&cfg).max(1.0);
        let vp_h = f32::from(self.list_state.viewport_bounds().size.height);
        let effective_h = if vp_h >= stride {
            vp_h
        } else {
            (cfg.effective_window_height() - 120.0).max(stride)
        };
        let visible_rows = ((effective_h / stride).floor() as usize).max(1);
        let top_ix = compute_centered_scroll_top_index(new_idx, self.rows.len(), visible_rows);
        self.list_state.scroll_to(ListOffset {
            item_ix: top_ix,
            offset_in_item: px(0.0),
        });
        if self.active_index == Some(new_idx) {
            self.list_state.scroll_to_reveal_item(new_idx);
            cx.notify();
        } else {
            self.select_index(new_idx, cx);
        }
        self.arm_timeline_jump_hover_guard(Instant::now());
        self.focus_panel_host(window, cx);
        true
    }

    #[cfg(test)]
    pub(crate) fn test_set_active_group(
        &mut self,
        group_id: Option<GroupId>,
        cx: &mut Context<'_, Self>,
    ) {
        self.active_group = group_id;
        self.refresh_items_with_scroll(cx, true);
    }

    #[cfg(test)]
    pub(crate) fn test_active_group(&self) -> Option<GroupId> {
        self.active_group
    }

    #[cfg(test)]
    pub(crate) fn test_search_query(&self) -> &str {
        &self.search_query
    }

    #[cfg(test)]
    pub(crate) fn test_selected_clip_id(&self) -> Option<ClipItemId> {
        self.active_index
            .and_then(|idx| self.rows.get(idx))
            .and_then(|row| match row {
                RowEntry::Clip(s) => Some(s.id),
                RowEntry::Vault(_) => None,
            })
    }

    #[cfg(test)]
    pub(crate) fn test_logical_scroll_top_item(&self) -> usize {
        self.list_state.logical_scroll_top().item_ix
    }

    #[cfg(test)]
    pub(crate) fn test_set_live_search_input_focused(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.focus_for_trigger(
            cbx_shell_fsm::SearchFocusTrigger::ExplicitShortcut,
            window,
            cx,
        );
        self.search_input
            .update(cx, |s, cx| s.set_value(text.to_owned(), window, cx));
        let _ = self.flush_pending_search(cx);
    }

    #[cfg(test)]
    pub(crate) fn test_search_input_value(&self, cx: &gpui_kit::App) -> String {
        self.search_input.read(cx).value().to_string()
    }

    pub(super) fn current_copied_label(&mut self) -> Option<String> {
        if let Some((label, at)) = &self.copied_feedback {
            if at.elapsed() < Duration::from_millis(1500) {
                return Some(label.clone());
            }
            self.copied_feedback = None;
        }
        None
    }

    pub(super) fn record_copied_feedback(&mut self, key: String, cx: &mut Context<'_, Self>) {
        self.copied_feedback = Some((key, Instant::now()));
        cx.notify();
        self.copied_clear_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1550))
                .await;
            let _ = this.update(cx, |panel, cx| {
                if panel
                    .copied_feedback
                    .as_ref()
                    .is_some_and(|(_, at)| at.elapsed() >= Duration::from_millis(1500))
                {
                    panel.copied_feedback = None;
                    cx.notify();
                }
            });
        }));
    }
}

#[cfg(test)]
mod tests {
    use cbx_model::{ClipRowMeta, VaultCategory, VaultEntryId};

    use super::*;

    #[test]
    fn anchored_active_index_tracks_clip_id_across_move_to_top_reorder() {
        let make_row = |id: i64| {
            RowEntry::Clip(Box::new(ClipRowMeta {
                id: ClipItemId(id),
                content_hash: format!("h-{id}"),
                kind: ClipKind::Text,
                subtype: SmartSubtype::Plain,
                detected_lang: None,
                preview_text: format!("clip-{id}"),
                alias: String::new(),
                ocr_text: String::new(),
                thumb_ref: None,
                source_app_name: None,
                is_pinned: false,
                pin_order: None,
                group_id: None,
                use_count: 1,
                byte_size: 6,
                meta_json: String::new(),
                created_at_ms: 0,
                updated_at_ms: 0,
                sync_uuid: String::new(),
                derived_text: None,
                has_native_formats: false,
                tags: Vec::new(),
                match_snippet: None,
            }))
        };
        let reordered = vec![make_row(42), make_row(10), make_row(11)];
        assert_eq!(
            resolve_anchored_active_index(&reordered, Some(2), Some(ClipItemId(42))),
            Some(0)
        );
        assert_eq!(
            resolve_anchored_active_index(&reordered, Some(5), Some(ClipItemId(999))),
            Some(2)
        );
        assert_eq!(resolve_anchored_active_index(&[], Some(0), None), None);
    }

    #[test]
    fn filter_vault_rows_matches_categories_and_search_tokens() {
        let rows: Vec<VaultRowMeta> = (1..=8)
            .map(|i| VaultRowMeta {
                id: VaultEntryId(i),
                title: format!("GitHub Org {i}"),
                username: format!("dev{i}@example.com"),
                login_url: "https://github.com/login".to_owned(),
                category: if i % 2 == 0 {
                    VaultCategory::Work
                } else {
                    VaultCategory::Server
                },
                has_totp: i == 1,
                note: "production token".to_owned(),
                auto_submit: false,
                pinyin_index: "github".to_owned(),
                updated_at_ms: i * 100,
            })
            .collect();
        assert_eq!(
            filter_vault_rows_for_all_tab(&rows, "GITHUB prod", 5).len(),
            5
        );
        assert_eq!(
            filter_vault_rows_for_all_tab(&rows, "dev3@EXAMPLE", 5).len(),
            1
        );
        assert!(filter_vault_rows_for_all_tab(&rows, "type:code github", 5).is_empty());
        assert_eq!(
            filter_vault_rows_for_all_tab(&rows, "type:accounts dev4", 5).len(),
            1
        );
        assert_eq!(
            filter_vault_rows_for_accounts_tab(&rows, VaultFilterTab::Work, "", 200).len(),
            4
        );
        assert_eq!(
            filter_vault_rows_for_accounts_tab(&rows, VaultFilterTab::Server, "dev1", 200).len(),
            1
        );
    }

    #[test]
    fn counterexample_search_placeholder_syncs_across_accounts_and_history_tabs() {
        // Switching away from Accounts back to All/Text must restore the clipboard history
        // placeholder rather than leaving the vault search placeholder stuck in the search bar.
        for &locale in crate::i18n::available_locales() {
            let vault = crate::i18n::translate_in_locale(locale, "vault.search_placeholder");
            let history = crate::i18n::translate_in_locale(locale, "search.placeholder_slim");
            assert_ne!(vault, history);
            for &tab in FilterTab::ALL_FULL {
                let expected = if tab == FilterTab::Accounts {
                    &vault
                } else {
                    &history
                };
                assert_eq!(search_placeholder_in_locale(tab, locale), expected.as_ref());
            }
        }
    }

    fn dummy_clip_item(id: i64, text_len: usize) -> ClipItem {
        let text = "x".repeat(text_len);
        ClipItem {
            summary: cbx_model::ClipSummary {
                id: ClipItemId(id),
                content_hash: format!("h_{id}"),
                kind: ClipKind::Text,
                subtype: SmartSubtype::Plain,
                detected_lang: None,
                preview_text: "preview".to_owned(),
                alias: String::new(),
                ocr_text: String::new(),
                meta_json: "{}".to_owned(),
                thumb_ref: None,
                source_app_name: None,
                use_count: 0,
                byte_size: text_len as u64,
                is_pinned: false,
                pin_order: None,
                group_id: None,
                created_at_ms: id,
                updated_at_ms: id,
                sync_uuid: String::new(),
                derived_text: None,
                has_native_formats: false,
                tags: Vec::new(),
                match_snippet: None,
            },
            full_text: text,
            payload_inline: None,
            blob_ref: None,
            formats: Vec::new(),
        }
    }

    #[test]
    fn counterexample_bounded_preview_cache_rejects_oversized_item_and_evicts_by_byte_budget() {
        let mut cache = BoundedPreviewCache::with_limits(
            MAX_ITEM_CACHE_ENTRIES,
            MAX_ITEM_CACHE_BYTES,
            MAX_SINGLE_CACHED_ITEM_BYTES,
        );

        let huge = dummy_clip_item(1, 600 * 1024);
        let huge_prep = PreparedPreview::from_item(&huge);
        cache.insert(ClipItemId(1), (huge, huge_prep));
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.total_bytes(), 0);

        for id in 2..=10 {
            let item = dummy_clip_item(id, 350 * 1024);
            let prep = PreparedPreview::from_item(&item);
            cache.insert(ClipItemId(id), (item, prep));
            assert!(cache.len() <= MAX_ITEM_CACHE_ENTRIES);
            assert!(cache.total_bytes() <= MAX_ITEM_CACHE_BYTES);
        }
        assert!(cache.get(&ClipItemId(2)).is_none());
        assert!(cache.get(&ClipItemId(10)).is_some());
    }

    #[test]
    fn property_bounded_preview_cache_never_exceeds_count_or_byte_budget() {
        let mut cache = BoundedPreviewCache::with_limits(4, 160 * 1024, 64 * 1024);
        for step in 1..=30_i64 {
            let payload_len = match step % 5 {
                0 => 80 * 1024,
                1 => 40 * 1024,
                2 => 20 * 1024,
                3 => 10 * 1024,
                _ => 50 * 1024,
            };
            let item = dummy_clip_item(step, payload_len);
            let prep = PreparedPreview::from_item(&item);
            cache.insert(ClipItemId(step), (item, prep));
            assert!(cache.len() <= 4);
            assert!(cache.total_bytes() <= 160 * 1024);
            if step % 3 == 0 {
                cache.remove(&ClipItemId(step - 1));
            }
        }
        cache.clear();
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.total_bytes(), 0);
    }
}
