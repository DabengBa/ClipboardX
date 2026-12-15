//! Snapshot list synchronization, vault category filtering, thumbnail warming,
//! two-tier standby cache reclamation, hover-preview resolution, active entry loading,
//! and transient feedback for [`HistoryPanel`].

use std::rc::Rc;
use std::time::{Duration, Instant};

use cbx_engine::ViewFilterState;
#[cfg(test)]
use cbx_model::GroupId;
use cbx_model::{ClipItem, ClipItemId, ClipKind, FilterTab, SmartSubtype};
use cbx_ui_primitives::sync_readonly_textarea;
use gpui_kit::{Context, ListOffset, Window, px};

use crate::history::preview::PreparedPreview;
use crate::history::undo::UNDO_TTL;
use crate::image_registry::{CachedGpuImage, FULL_GPU_MAX_EDGE};
use crate::platform_bridge::supports_trusted_vault_keyring;

pub(crate) use super::preview_cache::{
    MAX_SINGLE_CACHED_ITEM_BYTES, compute_centered_scroll_top_index,
    compute_timeline_jump_fetch_limit, filter_vault_rows_for_accounts_tab,
    filter_vault_rows_for_all_tab, is_timeline_jump_within_fetch_ceiling, load_data_uri_image,
    resolve_anchored_active_index, resolve_timeline_jump_target,
};
use super::{
    HistoryPanel, HoverPreviewContent, HoverPreviewRequest, HoverPreviewTarget,
    INITIAL_FETCH_LIMIT, MAX_FETCH_LIMIT, PanelRequest, RowEntry, SLIM_LIST_TOP_LOGICAL_Y,
    ToastBanner, WARM_THUMB_BATCH,
};

/// Logical baseline container span used to pick the initial quantized GPU bucket for slim-mode
/// hover preview images so default image cards never upscale 128px list thumbnails.
const HOVER_PREVIEW_BASE_CONTAINER_LOGICAL: f32 = 260.0;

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
            self.selected_item = None;
            self.prepared_preview = None;
            self.selected_vault = None;
            self.revealed_vault_secret = None;
            self.vault_ui.reveal_password = false;
            self.replace_cached_image(None, 0, false);
            if self.is_slim {
                (self.on_request)(PanelRequest::HoverPreview(None));
            }
        } else {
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
            let needs_shrink = self.fetch_limit > INITIAL_FETCH_LIMIT;
            if needs_shrink {
                self.fetch_limit = INITIAL_FETCH_LIMIT;
                self.active_index = None;
                self.refresh_items_with_scroll(cx, true);
            } else {
                self.scroll_list_to_top(cx);
                let first_idx = (!self.rows.is_empty()).then_some(0);
                if self.active_index != first_idx {
                    self.active_index = first_idx;
                    if !self.is_slim {
                        self.load_preview_entry();
                    }
                    cx.notify();
                }
            }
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

    /// Computes the target quantized GPU longest-edge bucket for the currently rendered right-pane
    /// image viewport (upgrading immediately to [`FULL_GPU_MAX_EDGE`] during `1:1` zoom inspection).
    pub(super) fn desired_preview_image_edge(&self) -> u32 {
        if self.image_actual_size {
            FULL_GPU_MAX_EDGE
        } else {
            let (vp_w, vp_h) = self.last_preview_viewport;
            self.runtime.preview_gpu_bucket_for_container(vp_w, vp_h)
        }
    }

    /// Returns `true` when the currently bound right-pane image texture is coarser than
    /// `desired_edge` while the source bitmap still has unrendered native resolution left.
    pub(super) fn cached_image_needs_bucket_upgrade(&self, desired_edge: u32) -> bool {
        if self.cached_image_edge >= desired_edge {
            return false;
        }
        let orig_max = self
            .prepared_preview
            .as_ref()
            .map_or(0, |p| p.image_dims.0.max(p.image_dims.1) as u32);
        orig_max == 0 || self.cached_image_edge < orig_max
    }

    /// Replaces the currently bound preview image handle, enqueueing any replaced GPU image for
    /// immediate atlas eviction on the next UI render pass.
    fn replace_cached_image(
        &mut self,
        next: Option<(ClipItemId, CachedGpuImage)>,
        decoded_edge: u32,
        full_res: bool,
    ) {
        let same_ptr = match (&self.cached_image, &next) {
            (Some((_, old_img)), Some((_, new_img))) => old_img.ptr_eq(new_img),
            _ => false,
        };
        if let Some((_, old_img)) = self.cached_image.take()
            && !same_ptr
        {
            self.runtime.enqueue_evicted_gpu_image(old_img);
        }
        self.cached_image = next;
        self.cached_image_edge = if self.cached_image.is_some() {
            decoded_edge
        } else {
            0
        };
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
    pub fn release_full_preview_image(&mut self) -> Option<CachedGpuImage> {
        let _ = self.stop_lan_drop_server();
        self.batch_manage_mode = false;
        self.batch_group_modal_open = false;
        self.scoped_clear_ids = None;
        self.multi_selection.clear();
        self.revealed_vault_secret = None;
        self.vault_ui.reveal_password = false;
        self.cached_image_edge = 0;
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
    ) -> Option<CachedGpuImage> {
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
        self.cached_image_edge = 0;
        self.cached_image_full_res = false;
        self.cached_image.take().map(|(_, img)| img)
    }

    /// Deep standby (`60s`) reclamation: runs light cleanup and also releases any retained
    /// preview handle so the shell can drop its GPU sprite atlas texture explicitly.
    pub fn reclaim_deep_idle_caches(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<CachedGpuImage> {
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

                let hover_edge = self.runtime.preview_gpu_bucket_for_container(
                    HOVER_PREVIEW_BASE_CONTAINER_LOGICAL,
                    HOVER_PREVIEW_BASE_CONTAINER_LOGICAL,
                );
                let (image, image_orig_dims) = if item.summary.kind == ClipKind::Image {
                    if let Some(cached) = self.runtime.get_or_load_image_for_bucket(id, hover_edge)
                    {
                        (Some(cached.image), (cached.orig_w, cached.orig_h))
                    } else if let Some(cached) = self.runtime.get_or_load_image_thumb(id) {
                        (Some(cached.image), (cached.orig_w, cached.orig_h))
                    } else {
                        (
                            None,
                            (prepared.image_dims.0 as u32, prepared.image_dims.1 as u32),
                        )
                    }
                } else if item.summary.subtype == SmartSubtype::Base64 {
                    (
                        load_data_uri_image(item.full_text.trim(), hover_edge),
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
                let desired_edge = self.desired_preview_image_edge();
                let image_ready = summary.kind != ClipKind::Image
                    || (self
                        .cached_image
                        .as_ref()
                        .is_some_and(|(cached_id, _)| *cached_id == id)
                        && !self.cached_image_needs_bucket_upgrade(desired_edge));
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
                                || !self.cached_image_needs_bucket_upgrade(desired_edge));
                        if !same_cached {
                            let (next_img, next_edge, next_full) = if item.summary.kind
                                == ClipKind::Image
                            {
                                match self.runtime.get_or_load_image_for_bucket(id, desired_edge) {
                                    Some(entry) => {
                                        if (prep.image_dims.0 == 0 || prep.image_dims.1 == 0)
                                            && entry.orig_w > 0
                                            && entry.orig_h > 0
                                        {
                                            prep.image_dims =
                                                (u64::from(entry.orig_w), u64::from(entry.orig_h));
                                        }
                                        (
                                            Some((id, entry.image)),
                                            entry.decoded_max_edge,
                                            entry.is_full_res,
                                        )
                                    }
                                    None => (None, 0, false),
                                }
                            } else if item.summary.subtype == SmartSubtype::Base64 {
                                (
                                    load_data_uri_image(item.full_text.trim(), desired_edge)
                                        .map(|decoded| (id, decoded)),
                                    desired_edge,
                                    false,
                                )
                            } else {
                                (None, 0, false)
                            };
                            self.replace_cached_image(next_img, next_edge, next_full);
                        }
                        self.replace_selected_item(Some(item));
                        self.prepared_preview = Some(prep);
                    }
                    None => {
                        self.replace_selected_item(None);
                        self.prepared_preview = None;
                        self.replace_cached_image(None, 0, false);
                    }
                }
            }
            Some(RowEntry::Vault(entry)) => {
                let entry = entry.clone();
                self.replace_selected_item(None);
                self.prepared_preview = None;
                self.replace_cached_image(None, 0, false);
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
                self.replace_cached_image(None, 0, false);
                self.image_actual_size = false;
                self.image_zoom_factor = 1.0;
                self.image_pan = (0.0, 0.0);
                self.image_pan_drag = None;
            }
        }
        self.sync_lan_drop_shared_clip();
    }

    /// Synchronizes the active right-pane preview texture to the quantized GPU bucket covering
    /// the current container extent (or [`FULL_GPU_MAX_EDGE`] during `1:1` / zoomed inspection),
    /// releasing oversized full-res textures promptly when returning to fit-to-pane mode.
    pub(super) fn sync_active_image_resolution(&mut self) {
        let Some(item) = self.selected_item.as_ref() else {
            return;
        };
        if item.summary.kind != ClipKind::Image {
            return;
        }
        let id = item.summary.id;
        let desired_edge = self.desired_preview_image_edge();
        if self.image_actual_size {
            if !self.cached_image_full_res
                && let Some(entry) = self.runtime.get_or_load_image_full(id)
            {
                self.replace_cached_image(
                    Some((id, entry.image)),
                    entry.decoded_max_edge,
                    entry.is_full_res,
                );
            }
        } else if self.cached_image_full_res {
            let drained = self.runtime.drain_full_image_cache();
            for img in drained {
                self.runtime.enqueue_evicted_gpu_image(img);
            }
            if let Some(entry) = self.runtime.get_or_load_image_for_bucket(id, desired_edge) {
                self.replace_cached_image(
                    Some((id, entry.image)),
                    entry.decoded_max_edge,
                    entry.is_full_res,
                );
            }
        } else if self.cached_image_needs_bucket_upgrade(desired_edge)
            && let Some(entry) = self.runtime.get_or_load_image_for_bucket(id, desired_edge)
        {
            self.replace_cached_image(
                Some((id, entry.image)),
                entry.decoded_max_edge,
                entry.is_full_res,
            );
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
        let Some(pos) = target_pos else {
            return false;
        };
        if !is_timeline_jump_within_fetch_ceiling(pos) {
            self.show_toast(
                crate::t!("toast.timeline_jump_too_deep", limit = MAX_FETCH_LIMIT).to_string(),
                cx,
            );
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
