//! Snapshot list synchronization, vault category filtering, thumbnail warming,
//! two-tier standby cache reclamation, hover-preview resolution, active entry loading,
//! and transient feedback for [`HistoryPanel`].

use std::rc::Rc;
use std::time::{Duration, Instant};

#[cfg(any(test, feature = "test-support"))]
use cbx_domain::GroupId;
use cbx_domain::{ClipItem, ClipItemId, ClipKind, FilterTab, SmartSubtype};
use cbx_ui_primitives::sync_readonly_textarea;
use gpui_kit::{Context, ListOffset, Window, px};

use crate::preview::PreparedPreview;
use cbx_ui_core::image_registry::{
    CachedGpuImage, ImagePreviewLoadTier, THUMB_GPU_MAX_EDGE, release_gpu_image,
    resolve_image_preview_load_tier,
};

pub(crate) use super::preview_cache::{
    MAX_SINGLE_CACHED_ITEM_BYTES, compute_centered_scroll_top_index,
    compute_timeline_jump_fetch_limit, is_timeline_jump_within_fetch_ceiling, load_data_uri_image,
    resolve_timeline_jump_target,
};
use super::{
    HistoryPanel, HoverPreviewContent, HoverPreviewRequest, HoverPreviewTarget,
    INITIAL_FETCH_LIMIT, MAX_FETCH_LIMIT, PanelRequest, RowEntry, SLIM_LIST_TOP_LOGICAL_Y,
    ToastBanner,
};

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
        }));
        cx.notify();
    }

    /// Pulls any queued transient Toast notification from `AppRuntime` and schedules auto-dismissal.
    pub fn sync_pending_toast(&mut self, cx: &mut Context<'_, Self>) {
        let Some(msg) = self.ports.shell().take_pending_toast() else {
            return;
        };
        self.show_toast(msg, cx);
    }

    /// Reloads visible rows from `CoreEngineActor` snapshots without moving the scroll viewport.
    pub fn refresh_items(&mut self, cx: &mut Context<'_, Self>) {
        self.refresh_items_with_scroll(cx, false);
    }

    /// Resets the history list back to the top item (`index 0`, `INITIAL_FETCH_LIMIT`) when the
    /// panel is summoned from hidden or mini-capsule standby state.
    ///
    /// Preserves the user's current selection and scroll offset when batch multi-select mode or an
    /// inline editing form is open (refreshing in place only when `snapshot_dirty` is true). Active
    /// search queries stay intact while still resetting scroll and selection to the top match.
    pub fn reset_to_top_on_summon(&mut self, snapshot_dirty: bool, cx: &mut Context<'_, Self>) {
        if !should_reset_history_on_summon(self.is_dual_batch_mode(), self.is_editing_inline_form())
        {
            if snapshot_dirty {
                self.apply_nonblocking_summon_projection(cx, false);
            }
            return;
        }
        self.fetch_limit = INITIAL_FETCH_LIMIT;
        self.active_index = None;
        self.pointer_hovered_index = None;
        self.multi_selection.clear();
        (self.on_request)(PanelRequest::HoverPreview(None));
        self.arm_hover_selection_deadzone(Instant::now());
        self.apply_nonblocking_summon_projection(cx, true);
    }

    pub(super) fn refresh_items_with_scroll(
        &mut self,
        cx: &mut Context<'_, Self>,
        reset_scroll: bool,
    ) {
        self.refresh_rows(cx, reset_scroll, None, false);
    }

    fn refresh_rows(
        &mut self,
        cx: &mut Context<'_, Self>,
        reset_scroll: bool,
        anchor: Option<ClipItemId>,
        center_on_anchor: bool,
    ) {
        self.pointer_hovered_index = None;
        if self.active_tab == FilterTab::Accounts {
            self.schedule_auto_trusted_vault_unlock(cx);
        }
        self.schedule_single_flight_query(cx, reset_scroll, anchor, center_on_anchor);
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
                        self.load_preview_entry(cx);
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
        self.close_inline_editors();
        self.close_all_modals_and_popovers();
        if tab == FilterTab::Accounts {
            self.batch_manage_mode = false;
        } else {
            self.cancel_in_flight_vault_auth();
        }
        self.active_index = None;
        self.pointer_hovered_index = None;
        self.multi_selection.clear();
        (self.on_request)(PanelRequest::HoverPreview(None));
        self.refresh_items_with_scroll(cx, true);
    }

    /// Schedules bounded, cancellable off-thread warming of visible image thumbnails and small
    /// preview entries starting at `start` without ever blocking the UI thread on SQLite.
    pub(super) fn warm_visible_thumbnails(&mut self, start: usize, cx: &mut Context<'_, Self>) {
        self.schedule_warm_visible_thumbnails(start, cx);
    }

    /// Replaces the currently bound preview image handle, enqueueing any replaced GPU image for
    /// immediate atlas eviction on the next UI render pass.
    pub(super) fn replace_cached_image(
        &mut self,
        next: Option<(ClipItemId, CachedGpuImage)>,
        full_res: bool,
    ) {
        let same_ptr = match (&self.cached_image, &next) {
            (Some((_, old_img)), Some((_, new_img))) => old_img.ptr_eq(new_img),
            _ => false,
        };
        if let Some((old_id, old_img)) = self.cached_image.take()
            && !same_ptr
        {
            self.images.retire_preview(old_id, old_img);
        }
        self.cached_image = next;
        self.cached_image_full_res = full_res && self.cached_image.is_some();
    }

    pub(super) fn replace_selected_item(&mut self, next: Option<ClipItem>) {
        let hydrated = next.is_some();
        self.replace_selected_item_with_state(next, hydrated);
    }

    pub(super) fn replace_selected_item_with_state(
        &mut self,
        next: Option<ClipItem>,
        hydrated: bool,
    ) {
        let dropped_large = self
            .selected_item
            .as_ref()
            .is_some_and(|it| it.full_text.len() >= MAX_SINGLE_CACHED_ITEM_BYTES)
            && self.selected_item.as_ref().map(|it| it.summary.id)
                != next.as_ref().map(|it| it.summary.id);
        self.selected_item = next;
        self.selected_item_hydrated = hydrated && self.selected_item.is_some();
        if dropped_large {
            self.ports.desktop().trim_allocator_caches();
        }
    }

    /// Releases the currently displayed full-resolution preview image handle, cancels in-flight
    /// off-thread cold loads, clears multi-selection, and zeroizes any revealed vault password
    /// when hiding the panel or collapsing to the mini-capsule.
    pub fn release_full_preview_image(&mut self) -> Option<CachedGpuImage> {
        self.cancel_all_async_cold_loads();
        self.image_viewport.reset();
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

    pub fn release_window_preview_images(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let visible = self.release_full_preview_image();
        self.release_window_image_tiers(visible, false, window, cx);
    }

    pub fn cached_full_image(&self, item: &ClipItem) -> Option<(CachedGpuImage, (u32, u32))> {
        let current = self.selected_item.as_ref()?;
        if !current.summary.same_persisted_state(&item.summary) {
            return None;
        }
        let id = item.summary.id;
        if let Some(entry) = self.images.cached_image_full(id) {
            return Some((entry.image, (entry.orig_w, entry.orig_h)));
        }
        let (active_id, image) = self.cached_image.as_ref()?;
        if self.cached_image_full_res && *active_id == id {
            let dims = self.prepared_preview.as_ref().map_or((0, 0), |prep| {
                (prep.image_dims.0 as u32, prep.image_dims.1 as u32)
            });
            return Some((image.clone(), dims));
        }
        None
    }

    /// Light standby (`10s`) reclamation: drops `item_cache` parsed previews, active preview
    /// state, full-resolution preview image, revealed secrets, and text buffers while preserving
    /// lightweight list thumbnails for instant re-open within the `10s..60s` window.
    pub fn reclaim_light_idle_caches(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.reclaim_idle_caches(false, window, cx);
    }

    fn reclaim_idle_caches(&mut self, deep: bool, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.cancel_all_async_cold_loads();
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
        let live_epochs = self.ports.query().live_epochs();
        self.undo_stack
            .prune_and_invalidate_at(Instant::now(), live_epochs);
        self.last_synced_preview_sig = None;
        sync_readonly_textarea(&self.preview_textarea, "", window, cx);
        if self.content_editing_id.is_none() {
            sync_readonly_textarea(&self.content_input, "", window, cx);
        }
        self.cached_image_full_res = false;
        let visible = self.cached_image.take().map(|(_, img)| img);
        self.release_window_image_tiers(visible, deep, window, cx);
    }

    /// Releases the history generation's previews, caches, and pending work.
    pub fn reclaim_deep_idle_caches(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.reclaim_idle_caches(true, window, cx);
    }

    fn release_window_image_tiers(
        &self,
        visible: Option<CachedGpuImage>,
        deep: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let mut images = if deep {
            self.images.drain_image_cache()
        } else {
            let mut full = self.images.drain_full_image_cache();
            full.extend(self.images.take_evicted_gpu_images());
            full
        };
        if let Some(visible) = visible
            && !images.iter().any(|image| image.ptr_eq(&visible))
        {
            images.push(visible);
        }
        for image in images {
            release_gpu_image(image, Some(window), cx);
        }
    }

    pub(super) fn active_preview_index(&self) -> Option<usize> {
        self.active_index
    }

    /// Computes the logical vertical top coordinate of list row `ix` inside the visual shell.
    pub(crate) fn row_visual_top_y(&self, ix: usize) -> f32 {
        let cfg = self.ports.config().snapshot_config();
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
        let cfg = self.ports.config().snapshot_config();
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

    /// Resolves preview data for the external slim-mode hover popup using only non-blocking
    /// in-memory caches on the UI thread; on cache miss returns a safe lightweight summary preview
    /// immediately and schedules bounded off-thread hydration.
    pub fn resolve_hover_preview_content(
        &mut self,
        target: HoverPreviewTarget,
        cx: &mut Context<'_, Self>,
    ) -> Option<HoverPreviewContent> {
        let history = self.ports.query();
        let (live_ds, _, live_priv) = history.live_epochs();
        match target {
            HoverPreviewTarget::Clip(id) => {
                if !history.authorize_clip_access(id, live_ds, live_priv) {
                    self.item_cache.remove(&id);
                    return None;
                }
                let summary_hint = self.rows.iter().find_map(|r| match r {
                    RowEntry::Clip(s) if s.id == id => Some((**s).clone()),
                    _ => None,
                });
                let mut need_hydration = false;
                let (item, prepared) = if let Some((it, prep)) =
                    self.item_cache.get(&id).filter(|(it, _)| {
                        summary_hint
                            .as_ref()
                            .is_none_or(|s| it.summary.same_persisted_state(s))
                    }) {
                    (it.clone(), prep.clone())
                } else {
                    let summary = summary_hint.clone()?;
                    need_hydration = true;
                    let lightweight = ClipItem {
                        full_text: summary
                            .derived_text
                            .clone()
                            .unwrap_or_else(|| summary.preview_text.clone()),
                        summary,
                        formats: Vec::new(),
                    };
                    let prep = PreparedPreview::from_item(&lightweight);
                    (lightweight, prep)
                };

                let (image, image_orig_dims) = if item.summary.kind == ClipKind::Image {
                    if let Some(cached) = self.images.cached_image_thumb(id) {
                        (Some(cached.image), (cached.orig_w, cached.orig_h))
                    } else {
                        need_hydration = true;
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

                if need_hydration && let Some(summary) = summary_hint {
                    self.schedule_async_hover_hydration(summary, cx);
                }

                Some(HoverPreviewContent::Clip {
                    item: Rc::new(item),
                    prepared: Rc::new(prepared),
                    image,
                    image_orig_dims,
                })
            }
            HoverPreviewTarget::Vault(vid) => {
                let (applied_ds, applied_vault, _) = self.query_coordinator.applied_epochs();
                if !history.authorize_vault_access(vid, applied_ds, applied_vault) {
                    return None;
                }
                self.rows.iter().find_map(|r| match r {
                    RowEntry::Vault(entry) if entry.id == vid => {
                        Some(HoverPreviewContent::Vault(Rc::new(entry.clone())))
                    }
                    _ => None,
                })
            }
        }
    }

    pub(super) fn load_preview_entry(&mut self, cx: &mut Context<'_, Self>) {
        let (applied_ds, applied_vault, applied_priv) = self.query_coordinator.applied_epochs();
        let target = self
            .active_preview_index()
            .and_then(|idx| self.rows.get(idx))
            .cloned();
        match target {
            Some(RowEntry::Clip(summary)) => {
                self.selected_vault = None;
                self.revealed_vault_secret = None;
                self.vault_ui.reveal_password = false;
                self.vault_ui.confirm_delete_id = None;
                let id = summary.id;
                if !self
                    .ports
                    .query()
                    .authorize_clip_access(id, applied_ds, applied_priv)
                {
                    self.cancel_active_preview_load();
                    self.item_cache.remove(&id);
                    self.replace_selected_item_with_state(None, false);
                    self.prepared_preview = None;
                    self.replace_cached_image(None, false);
                    self.image_viewport.reset();
                    return;
                }
                if self.revealed_sensitive_id != Some(id) {
                    self.revealed_sensitive_id = None;
                }
                if self
                    .preview_load_error
                    .as_ref()
                    .is_some_and(|(err_id, _)| *err_id != id)
                {
                    self.preview_load_error = None;
                }
                let tier =
                    resolve_image_preview_load_tier(self.is_slim, self.image_viewport.actual_size);
                let want_full = tier == ImagePreviewLoadTier::FullResolutionOnDemand;
                let image_ready = !self.clip_shows_image_canvas(id, summary.kind)
                    || (self
                        .cached_image
                        .as_ref()
                        .is_some_and(|(cached_id, _)| *cached_id == id)
                        && self.cached_image_full_res == want_full);
                if self.selected_item_hydrated
                    && self
                        .selected_item
                        .as_ref()
                        .is_some_and(|it| it.summary.same_persisted_state(&summary))
                    && self
                        .prepared_preview
                        .as_ref()
                        .is_some_and(|p| p.item_id == id)
                    && image_ready
                {
                    let viewport_key = self
                        .prepared_preview
                        .as_ref()
                        .and_then(|p| p.file_image.as_ref())
                        .map(cbx_platform_shared::PreviewableImageFile::viewport_key);
                    let _ = self.image_viewport.sync_for_clip(
                        id,
                        viewport_key.as_deref().unwrap_or(&summary.content_hash),
                    );
                    self.sync_lan_drop_shared_clip(cx);
                    return;
                }

                let cached_hit = self
                    .item_cache
                    .get(&id)
                    .filter(|(it, _)| it.summary.same_persisted_state(&summary))
                    .map(|(it, prep)| (it.clone(), prep.clone()));

                if let Some((item, mut prep)) = cached_hit {
                    let viewport_key = prep
                        .file_image
                        .as_ref()
                        .map(cbx_platform_shared::PreviewableImageFile::viewport_key);
                    let _ = self.image_viewport.sync_for_clip(
                        id,
                        viewport_key
                            .as_deref()
                            .unwrap_or(&item.summary.content_hash),
                    );
                    let tier = resolve_image_preview_load_tier(
                        self.is_slim,
                        self.image_viewport.actual_size,
                    );
                    let want_full = tier == ImagePreviewLoadTier::FullResolutionOnDemand;
                    let shows_canvas =
                        item.summary.kind == ClipKind::Image || prep.file_image.is_some();
                    let needs_image_load =
                        shows_canvas || item.summary.subtype == SmartSubtype::Base64;
                    let same_cached = self
                        .cached_image
                        .as_ref()
                        .is_some_and(|(cached_id, _)| *cached_id == id)
                        && (!shows_canvas || self.cached_image_full_res == want_full);

                    let mut schedule_bg_image = false;
                    if !same_cached {
                        if !want_full && self.cached_image_full_res {
                            for img in self.images.drain_full_image_cache() {
                                self.images.enqueue_evicted_gpu_image(img);
                            }
                        }
                        if shows_canvas {
                            if let Some((img, is_full, (orig_w, orig_h))) =
                                self.lookup_cached_image_only(id, tier)
                            {
                                if (prep.image_dims.0 == 0 || prep.image_dims.1 == 0)
                                    && orig_w > 0
                                    && orig_h > 0
                                {
                                    prep.image_dims = (u64::from(orig_w), u64::from(orig_h));
                                }
                                self.replace_cached_image(Some((id, img)), is_full);
                            } else {
                                // Keep thumbnail visible while promoting to full resolution off-thread.
                                if let Some((thumb_img, _, _)) = self.lookup_cached_image_only(
                                    id,
                                    ImagePreviewLoadTier::ThumbnailCacheOnly,
                                ) {
                                    self.replace_cached_image(Some((id, thumb_img)), false);
                                } else {
                                    self.replace_cached_image(None, false);
                                }
                                schedule_bg_image = true;
                            }
                        } else if needs_image_load {
                            schedule_bg_image = true;
                            self.replace_cached_image(None, false);
                        } else {
                            for img in self.images.drain_full_image_cache() {
                                self.images.enqueue_evicted_gpu_image(img);
                            }
                            self.replace_cached_image(None, false);
                        }
                    }

                    self.replace_selected_item_with_state(Some(item), true);
                    self.prepared_preview = Some(prep);
                    self.preview_load_error = None;
                    if schedule_bg_image {
                        self.schedule_async_preview_load((*summary).clone(), tier, cx);
                    } else {
                        self.cancel_active_preview_load();
                    }
                    self.sync_lan_drop_shared_clip(cx);
                    return;
                }

                // Cold cache miss: bind lightweight summary immediately so first row and keyboard
                // input never wait on SQLite, then hydrate full text and image off the UI thread.
                let lightweight = ClipItem {
                    summary: (*summary).clone(),
                    full_text: summary
                        .derived_text
                        .clone()
                        .unwrap_or_else(|| summary.preview_text.clone()),
                    formats: Vec::new(),
                };
                let prep = PreparedPreview::from_item(&lightweight);
                let _ = self.image_viewport.sync_for_clip(id, &summary.content_hash);
                let tier =
                    resolve_image_preview_load_tier(self.is_slim, self.image_viewport.actual_size);
                if summary.kind == ClipKind::Image
                    && let Some((img, is_full, _)) =
                        self.lookup_cached_image_only(id, tier).or_else(|| {
                            self.lookup_cached_image_only(
                                id,
                                ImagePreviewLoadTier::ThumbnailCacheOnly,
                            )
                        })
                {
                    self.replace_cached_image(Some((id, img)), is_full);
                } else {
                    self.replace_cached_image(None, false);
                }
                self.replace_selected_item_with_state(Some(lightweight), false);
                self.prepared_preview = Some(prep);
                self.schedule_async_preview_load((*summary).clone(), tier, cx);
                self.sync_lan_drop_shared_clip(cx);
            }
            Some(RowEntry::Vault(entry)) => {
                self.cancel_active_preview_load();
                let entry = entry.clone();
                for img in self.images.drain_full_image_cache() {
                    self.images.enqueue_evicted_gpu_image(img);
                }
                self.replace_selected_item_with_state(None, false);
                self.prepared_preview = None;
                self.replace_cached_image(None, false);
                self.image_viewport.reset();
                if !self
                    .ports
                    .query()
                    .authorize_vault_access(entry.id, applied_ds, applied_vault)
                {
                    self.selected_vault = None;
                    self.revealed_vault_secret = None;
                    self.vault_ui.reveal_password = false;
                    self.vault_ui.confirm_delete_id = None;
                    return;
                }
                if self.selected_vault.as_ref().map(|e| e.id) != Some(entry.id) {
                    self.revealed_vault_secret = None;
                    self.vault_ui.reveal_password = false;
                    self.vault_ui.confirm_delete_id = None;
                }
                self.selected_vault = Some(entry);
                self.sync_lan_drop_shared_clip(cx);
            }
            None => {
                self.cancel_active_preview_load();
                for img in self.images.drain_full_image_cache() {
                    self.images.enqueue_evicted_gpu_image(img);
                }
                self.replace_selected_item_with_state(None, false);
                self.prepared_preview = None;
                self.selected_vault = None;
                self.revealed_vault_secret = None;
                self.vault_ui.reveal_password = false;
                self.vault_ui.confirm_delete_id = None;
                self.replace_cached_image(None, false);
                self.image_viewport.reset();
                self.sync_lan_drop_shared_clip(cx);
            }
        }
    }

    /// Returns whether clip `id` renders the zoomable image preview canvas: image clips, plus
    /// file clips whose prepared preview resolved a single previewable local image file.
    pub(super) fn clip_shows_image_canvas(&self, id: ClipItemId, kind: ClipKind) -> bool {
        kind == ClipKind::Image
            || self
                .prepared_preview
                .as_ref()
                .is_some_and(|p| p.item_id == id && p.file_image.is_some())
    }

    /// Synchronizes the active right-pane preview texture between the lightweight thumbnail cache
    /// (fit-to-pane browsing) and on-demand full-resolution inspection (`1:1` / zoomed view in
    /// dual-pane mode), binding hot cache hits immediately and scheduling off-thread decoding on
    /// cache miss without blocking the UI thread.
    pub fn sync_active_image_resolution(&mut self, cx: &mut Context<'_, Self>) {
        if self
            .image_load_attempted
            .is_some_and(|(_, tier)| tier == ImagePreviewLoadTier::FullResolutionOnDemand)
            && !self.image_viewport.actual_size
        {
            self.cancel_active_preview_load();
        }
        self.image_load_attempted = None;
        let Some(item) = self.selected_item.clone() else {
            return;
        };
        let id = item.summary.id;
        let is_image_canvas = item.summary.kind == ClipKind::Image
            || self
                .prepared_preview
                .as_ref()
                .is_some_and(|p| p.item_id == id && p.file_image.is_some());
        if !is_image_canvas {
            return;
        }
        let tier = resolve_image_preview_load_tier(self.is_slim, self.image_viewport.actual_size);
        match tier {
            ImagePreviewLoadTier::FullResolutionOnDemand => {
                if !self.cached_image_full_res {
                    if let Some((img, is_full, _)) = self.lookup_cached_image_only(id, tier) {
                        self.replace_cached_image(Some((id, img)), is_full);
                    } else {
                        self.schedule_async_preview_load(item.summary, tier, cx);
                    }
                }
            }
            ImagePreviewLoadTier::ThumbnailCacheOnly | ImagePreviewLoadTier::PreviewFit => {
                if self.cached_image_full_res {
                    for img in self.images.drain_full_image_cache() {
                        self.images.enqueue_evicted_gpu_image(img);
                    }
                    if let Some((img, is_full, _)) = self.lookup_cached_image_only(id, tier) {
                        self.replace_cached_image(Some((id, img)), is_full);
                    } else {
                        self.replace_cached_image(None, false);
                        self.schedule_async_preview_load(item.summary, tier, cx);
                    }
                }
            }
        }
    }

    pub(super) fn select_index(&mut self, index: usize, cx: &mut Context<'_, Self>) {
        self.select_row(index, true, cx);
    }

    pub(super) fn select_row(
        &mut self,
        index: usize,
        show_hover_preview: bool,
        cx: &mut Context<'_, Self>,
    ) {
        self.pending_activation = None;
        if self.rows.is_empty() {
            return;
        }
        self.clear_hover_selection_guard();
        let clamped = index.min(self.rows.len() - 1);
        if self.active_index != Some(clamped)
            || (self.selected_item.is_none() && self.selected_vault.is_none())
        {
            self.image_load_attempted = None;
            self.active_index = Some(clamped);
            self.close_inline_editors();
            self.text_clean_popover_open = false;
            self.text_clean_hovered_kind = None;
            self.list_state.scroll_to_reveal_item(clamped);
            if self.is_slim {
                self.revealed_vault_secret = None;
                self.vault_ui.reveal_password = false;
                if show_hover_preview {
                    let req = self.hover_preview_request_for_index(clamped, true);
                    (self.on_request)(PanelRequest::HoverPreview(req));
                }
                self.sync_lan_drop_shared_clip(cx);
            } else {
                self.load_preview_entry(cx);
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
        let hide_fav = self
            .ports
            .config()
            .snapshot_config()
            .portable
            .hide_favorites_in_all;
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
            RowEntry::Clip(summary) => self.can_jump_clip_to_timeline(summary.is_favorite),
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
        let hide_fav = self
            .ports
            .config()
            .snapshot_config()
            .portable
            .hide_favorites_in_all;
        let is_favorited = self
            .rows
            .iter()
            .find_map(|row| match row {
                RowEntry::Clip(s) if s.id == id => Some(s.is_favorite),
                _ => None,
            })
            .or_else(|| {
                self.selected_item
                    .as_ref()
                    .filter(|it| it.summary.id == id)
                    .map(|it| it.summary.is_favorite)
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
            .ports
            .query()
            .locate_clip_timeline_index(id, target_tab)
            .ok()
            .flatten();
        let Some(pos) = target_pos else {
            return false;
        };
        if !is_timeline_jump_within_fetch_ceiling(pos) {
            self.show_toast(
                cbx_config::t!("toast.timeline_jump_too_deep", limit = MAX_FETCH_LIMIT).to_string(),
                cx,
            );
            return false;
        }

        // Reset the query and editor together. Programmatic `set_value` emits no edit event.
        self.search_debounce_task = None;
        self.pending_search_query = None;
        self.search_query.clear();
        self.search_input
            .update(cx, |state, cx| state.set_value("", window, cx));

        self.active_group = None;
        self.close_group_popover();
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

        self.refresh_rows(cx, true, Some(id), true);
        self.arm_hover_selection_deadzone(Instant::now());
        self.focus_panel_host(window, cx);
        true
    }

    pub(super) fn center_timeline_jump_on_index(
        &mut self,
        new_idx: usize,
        cx: &mut Context<'_, Self>,
    ) {
        let cfg = self.ports.config().snapshot_config();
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
        self.list_state.scroll_to_reveal_item(new_idx);
        if self.is_slim && new_idx != 0 {
            let req = self.hover_preview_request_for_index(new_idx, true);
            (self.on_request)(PanelRequest::HoverPreview(req));
            self.sync_lan_drop_shared_clip(cx);
        }
        self.arm_hover_selection_deadzone(Instant::now());
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_set_active_group(&mut self, group_id: Option<GroupId>, cx: &mut Context<'_, Self>) {
        self.active_group = group_id;
        self.refresh_items_with_scroll(cx, true);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_active_group(&self) -> Option<GroupId> {
        self.active_group
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_search_query(&self) -> &str {
        &self.search_query
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_selected_clip_id(&self) -> Option<ClipItemId> {
        self.active_index
            .and_then(|idx| self.rows.get(idx))
            .and_then(|row| match row {
                RowEntry::Clip(s) => Some(s.id),
                RowEntry::Vault(_) => None,
            })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_logical_scroll_top_item(&self) -> usize {
        self.list_state.logical_scroll_top().item_ix
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_set_live_search_input_focused(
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
        self.search_debounce_task = None;
        self.pending_search_query = None;
        self.search_query = text.to_owned();
        self.fetch_limit = INITIAL_FETCH_LIMIT;
        self.active_index = None;
        self.pointer_hovered_index = None;
        self.multi_selection.clear();
        self.run_single_flight_query_for_test(cx, true, None, false);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_search_input_value(&self, cx: &gpui_kit::App) -> String {
        self.search_input.read(cx).value().to_string()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_image_zoom_pan_state(&self) -> (bool, f32, (f32, f32)) {
        (
            self.image_viewport.actual_size,
            self.image_viewport.zoom_factor,
            self.image_viewport.pan,
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_set_image_zoom_pan_state(
        &mut self,
        actual_size: bool,
        zoom_factor: f32,
        pan: (f32, f32),
    ) {
        self.image_viewport.set_actual_size(actual_size);
        self.image_viewport.zoom_factor = zoom_factor;
        self.image_viewport.pan = pan;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_selected_item_snapshot(&self) -> Option<ClipItem> {
        self.selected_item.clone()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_prepared_preview_item_id(&self) -> Option<ClipItemId> {
        self.prepared_preview.as_ref().map(|p| p.item_id)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_select_clip_by_id(&mut self, id: ClipItemId, cx: &mut Context<'_, Self>) {
        self.select_clip_by_id(id, cx);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_cached_image_full_res(&self) -> bool {
        self.cached_image_full_res
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_active_preview_width(&self) -> Option<i32> {
        match &self.cached_image {
            Some((_, CachedGpuImage::Render(image))) => Some(image.size(0).width.0),
            _ => None,
        }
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

/// Returns whether summoning the floating panel from hidden or mini-capsule standby should reset
/// the history list back to the latest top item (`index 0`).
///
/// Active dual-pane batch multi-select or inline editing sessions are preserved so mid-edit state
/// is never discarded unexpectedly.
pub(crate) const fn should_reset_history_on_summon(
    in_batch_mode: bool,
    editing_inline: bool,
) -> bool {
    !in_batch_mode && !editing_inline
}

#[cfg(test)]
mod summon_reset_tests {
    use super::should_reset_history_on_summon;

    #[test]
    fn summon_reset_truth_table_enforces_edit_and_batch_guards() {
        for in_batch in [false, true] {
            for editing_inline in [false, true] {
                let expected = !in_batch && !editing_inline;
                assert_eq!(
                    should_reset_history_on_summon(in_batch, editing_inline),
                    expected,
                    "summon reset decision mismatch for in_batch={in_batch}, editing_inline={editing_inline}"
                );
            }
        }
    }
}
