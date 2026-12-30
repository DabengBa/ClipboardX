//! Bounded, cancellable off-thread cold-read and image-decoding pipelines for [`HistoryPanel`].
//!
//! Separates UI-thread metadata/cache lookup and GPU resource binding from off-thread SQLite
//! cold reads, blob I/O, and CPU image decoding so applying query results, switching rows,
//! opening the inline editor, preparing native drags, or updating LAN drop sharing never blocks
//! the GPUI thread on the single-writer engine actor.

use std::sync::Arc;

use cbx_domain::{
    ClipItem, ClipItemId, ClipKind, ClipSummary, DatasetEpoch, PrivacyEpoch, SmartSubtype,
    VaultEpoch,
};
use cbx_ipc::host::{DesktopPort, HistoryQueryPort};
use cbx_platform_shared::PreviewableImageFile;
use cbx_ui_core::image_decode::{
    DecodedImageReady, load_file_image_for_tier_off_thread,
    load_image_for_tier_from_item_off_thread, load_image_thumb_from_summary_off_thread,
};
use cbx_ui_core::image_registry::{
    CachedGpuImage, ImagePreviewLoadTier, resolve_image_preview_load_tier,
};
use gpui_kit::Context;

use crate::preview::PreparedPreview;
use crate::preview_cache::{MAX_SINGLE_CACHED_ITEM_BYTES, load_data_uri_image};
use crate::{HistoryPanel, RowEntry, WARM_THUMB_BATCH};

/// Maximum number of small non-image preview entries hydrated by one viewport warm-up pass.
pub(crate) const WARM_PREVIEW_BATCH: usize = 2;

struct WarmCandidate {
    summary: ClipSummary,
    want_thumb: bool,
    want_preview: bool,
}

struct WarmedEntry {
    summary: ClipSummary,
    thumb: Option<DecodedImageReady>,
    preview: Option<(ClipItem, PreparedPreview)>,
}

enum DecodedPreviewImage {
    None,
    BlobOrFile(DecodedImageReady),
    DataUri {
        image: CachedGpuImage,
        is_full_res: bool,
    },
    FileMissing,
}

struct OffThreadPreviewPayload {
    item: ClipItem,
    prepared: PreparedPreview,
    image: DecodedPreviewImage,
    tier: ImagePreviewLoadTier,
}

fn classify_cold_read_error(err: &cbx_domain::ClipboardXError) -> String {
    let raw = err.to_string();
    if raw.contains("work queue is full") || raw.contains("byte budget exceeded") {
        format!("queue busy: {raw}")
    } else {
        raw
    }
}

fn load_preview_image_off_thread(
    history: &dyn HistoryQueryPort,
    desktop: &dyn DesktopPort,
    item: &ClipItem,
    prep: &PreparedPreview,
    tier: ImagePreviewLoadTier,
) -> DecodedPreviewImage {
    let want_full = tier == ImagePreviewLoadTier::FullResolutionOnDemand;
    if item.summary.kind == ClipKind::Image {
        match load_image_for_tier_from_item_off_thread(history, desktop, item, tier) {
            Some(ready) => DecodedPreviewImage::BlobOrFile(ready),
            None => DecodedPreviewImage::None,
        }
    } else if let Some(file) = prep.file_image.as_ref() {
        match load_file_image_for_tier_off_thread(file, tier, desktop) {
            Some(ready) => DecodedPreviewImage::BlobOrFile(ready),
            None => DecodedPreviewImage::FileMissing,
        }
    } else if item.summary.subtype == SmartSubtype::Base64 {
        let target_edge = tier.max_edge();
        match load_data_uri_image(item.full_text.trim(), target_edge) {
            Some((decoded, _, _)) => DecodedPreviewImage::DataUri {
                image: decoded,
                is_full_res: want_full,
            },
            None => DecodedPreviewImage::None,
        }
    } else {
        DecodedPreviewImage::None
    }
}

impl HistoryPanel {
    /// Cancels all in-flight off-thread cold-read, warm-up, inline-edit, drag-preparation, and
    /// LAN-drop sync tasks and bumps their generations so late callbacks are dropped cleanly.
    pub(crate) fn cancel_all_async_cold_loads(&mut self) {
        self.fit_preview = None;
        self.preview_load_gen = self.preview_load_gen.wrapping_add(1);
        self.preview_load_task = None;
        self.warm_gen = self.warm_gen.wrapping_add(1);
        self.warm_task = None;
        self.content_edit_load_gen = self.content_edit_load_gen.wrapping_add(1);
        self.content_edit_load_task = None;
        self.lan_drop_sync_gen = self.lan_drop_sync_gen.wrapping_add(1);
        self.lan_drop_sync_task = None;
        self.drag_prepare_gen = self.drag_prepare_gen.wrapping_add(1);
        self.drag_prepare_task = None;
        self.preview_load_error = None;
        self.image_load_attempted = None;
        self.cancel_in_flight_vault_auth();
    }

    /// Cancels only the active preview/image resolution task (leaving viewport warm-up intact).
    pub(crate) fn cancel_active_preview_load(&mut self) {
        self.fit_preview = None;
        self.preview_load_gen = self.preview_load_gen.wrapping_add(1);
        self.preview_load_task = None;
    }

    pub(super) fn sync_fit_preview(&mut self, show_right: bool, cx: &mut Context<'_, Self>) {
        if !show_right
            || self.is_slim
            || self.image_viewport.actual_size
            || !self.selected_item_hydrated
            || self.preview_load_task.is_some()
        {
            self.fit_preview = None;
            return;
        }
        let Some(item) = self.selected_item.as_ref() else {
            self.fit_preview = None;
            return;
        };
        let id = item.summary.id;
        if item.summary.kind == ClipKind::Image {
            if self
                .fit_preview
                .as_ref()
                .is_some_and(|detail| detail.matches(&item.summary))
            {
                return;
            }
            let orig_dims = self.prepared_preview.as_ref().map_or((0, 0), |prep| {
                (prep.image_dims.0 as u32, prep.image_dims.1 as u32)
            });
            self.fit_preview = cbx_ui_core::image_decode::FitPreview::schedule(
                &item.summary,
                orig_dims,
                self.ports.query(),
                Some(self.ports.desktop()),
                cx,
                move |panel, image| {
                    if !panel.is_slim
                        && !panel.image_viewport.actual_size
                        && panel.selected_item.as_ref().is_some_and(|item| {
                            item.summary.id == id
                                && panel
                                    .fit_preview
                                    .as_ref()
                                    .is_some_and(|d| d.matches(&item.summary))
                        })
                    {
                        let image = panel.images.bind_fit_preview(id, image);
                        panel.replace_cached_image(Some((id, image)), false);
                    }
                },
            );
            return;
        }

        if let Some(file) = self
            .prepared_preview
            .as_ref()
            .filter(|prep| prep.item_id == id)
            .and_then(|prep| prep.file_image.clone())
        {
            let key = file.viewport_key();
            if self
                .fit_preview
                .as_ref()
                .is_some_and(|detail| detail.matches_key(id, &key))
            {
                return;
            }
            let expected_key = key.clone();
            self.fit_preview = cbx_ui_core::image_decode::FitPreview::schedule_file(
                id,
                &file,
                self.ports.query(),
                Some(self.ports.desktop()),
                cx,
                move |panel, image| {
                    if !panel.is_slim
                        && !panel.image_viewport.actual_size
                        && panel
                            .selected_item
                            .as_ref()
                            .is_some_and(|item| item.summary.id == id)
                        && panel
                            .fit_preview
                            .as_ref()
                            .is_some_and(|d| d.matches_key(id, &expected_key))
                    {
                        let image = panel.images.bind_fit_preview(id, image);
                        panel.replace_cached_image(Some((id, image)), false);
                    }
                },
            );
            return;
        }

        self.fit_preview = None;
    }

    /// Schedules a single bounded, cancellable off-thread warm-up pass for visible thumbnails and
    /// small preview entries starting at `start`. Never performs synchronous cold reads on the UI
    /// thread; already-cached entries are skipped immediately.
    pub(super) fn schedule_warm_visible_thumbnails(
        &mut self,
        start: usize,
        cx: &mut Context<'_, Self>,
    ) {
        let history = self.ports.query();
        let (expected_ds, _expected_vault, expected_priv) = history.live_epochs();
        let (applied_ds, _applied_vault, applied_priv) = self.query_coordinator.applied_epochs();
        if applied_ds != expected_ds || applied_priv != expected_priv {
            self.warm_gen = self.warm_gen.wrapping_add(1);
            self.warm_task = None;
            return;
        }

        let mut loaded_thumbs = 0usize;
        let mut loaded_previews = 0usize;
        let mut candidates = Vec::new();

        for row in self.rows.get(start..).unwrap_or_default() {
            if loaded_thumbs >= WARM_THUMB_BATCH && loaded_previews >= WARM_PREVIEW_BATCH {
                break;
            }
            let RowEntry::Clip(summary) = row else {
                continue;
            };
            if !history.authorize_clip_access(summary.id, expected_ds, expected_priv) {
                self.item_cache.remove(&summary.id);
                continue;
            }
            let want_thumb = if summary.kind == ClipKind::Image && loaded_thumbs < WARM_THUMB_BATCH
            {
                loaded_thumbs += 1;
                self.images.cached_image_thumb(summary.id).is_none()
            } else {
                false
            };
            let want_preview = if loaded_previews < WARM_PREVIEW_BATCH
                && summary.byte_size <= MAX_SINGLE_CACHED_ITEM_BYTES as u64
            {
                loaded_previews += 1;
                !self
                    .item_cache
                    .get(&summary.id)
                    .is_some_and(|(it, _)| it.summary.same_persisted_state(summary))
            } else {
                false
            };
            if want_thumb || want_preview {
                candidates.push(WarmCandidate {
                    summary: (**summary).clone(),
                    want_thumb,
                    want_preview,
                });
            }
        }

        self.warm_gen = self.warm_gen.wrapping_add(1);
        if candidates.is_empty() {
            self.warm_task = None;
            return;
        }
        let warm_gen = self.warm_gen;
        let desktop = self.ports.desktop();
        let expected_epochs = (expected_ds, expected_priv);

        self.warm_task = Some(cx.spawn(async move |weak, cx| {
            let warmed = cx
                .background_executor()
                .spawn(async move {
                    let mut out = Vec::with_capacity(candidates.len());
                    for cand in candidates {
                        let (live_ds, _, live_priv) = history.live_epochs();
                        if (live_ds, live_priv) != expected_epochs
                            || !history.authorize_clip_access(
                                cand.summary.id,
                                expected_epochs.0,
                                expected_epochs.1,
                            )
                        {
                            break;
                        }
                        let preview = if cand.want_preview {
                            history.load_cold_clip(cand.summary.id).ok().and_then(|item| {
                                if !item.summary.same_persisted_state(&cand.summary) {
                                    return None;
                                }
                                let prep = PreparedPreview::from_item(&item);
                                Some((item, prep))
                            })
                        } else {
                            None
                        };
                        let thumb = if cand.want_thumb {
                            if let Some((ref item, _)) = preview {
                                load_image_for_tier_from_item_off_thread(
                                    history.as_ref(),
                                    desktop.as_ref(),
                                    item,
                                    ImagePreviewLoadTier::ThumbnailCacheOnly,
                                )
                            } else {
                                load_image_thumb_from_summary_off_thread(
                                    history.as_ref(),
                                    desktop.as_ref(),
                                    &cand.summary,
                                )
                            }
                        } else {
                            None
                        };
                        if thumb.is_some() || preview.is_some() {
                            out.push(WarmedEntry {
                                summary: cand.summary,
                                thumb,
                                preview,
                            });
                        }
                    }
                    out
                })
                .await;

            let _ = weak.update(cx, |panel, cx| {
                if panel.warm_gen != warm_gen {
                    return;
                }
                panel.warm_task = None;
                let live_history = panel.ports.query();
                let (live_ds, _live_vault, live_priv) = live_history.live_epochs();
                if (live_ds, live_priv) != expected_epochs {
                    return;
                }
                let mut inserted_any = false;
                for entry in warmed {
                    let id = entry.summary.id;
                    if !live_history.authorize_clip_access(id, expected_epochs.0, expected_epochs.1)
                    {
                        panel.item_cache.remove(&id);
                        continue;
                    }
                    let row_matches = panel.rows.iter().any(|row| {
                        matches!(row, RowEntry::Clip(cur) if cur.id == id && cur.same_persisted_state(&entry.summary))
                    });
                    if !row_matches {
                        continue;
                    }
                    if let Some(ready_thumb) = entry.thumb {
                        let _ = panel.images.insert_decoded_image_thumb(id, ready_thumb);
                        inserted_any = true;
                    }
                    if let Some((item, prep)) = entry.preview
                        && item.summary.same_persisted_state(&entry.summary)
                    {
                        panel.item_cache.insert(id, (item, prep));
                        inserted_any = true;
                    }
                }
                if inserted_any {
                    cx.notify();
                }
            });
        }));
    }

    /// Schedules an off-thread cold clip + preview-image load for `expected_summary`, cancelling
    /// any previously queued preview load. Validates generation, live epochs, item authorization,
    /// active row identity, and persisted version before mutating UI state or caches.
    pub(super) fn schedule_async_preview_load(
        &mut self,
        expected_summary: ClipSummary,
        tier: ImagePreviewLoadTier,
        cx: &mut Context<'_, Self>,
    ) {
        let id = expected_summary.id;
        let history = self.ports.query();
        let desktop = self.ports.desktop();
        let (expected_ds, _expected_vault, expected_priv) = history.live_epochs();
        if !history.authorize_clip_access(id, expected_ds, expected_priv) {
            self.item_cache.remove(&id);
            return;
        }

        self.preview_load_gen = self.preview_load_gen.wrapping_add(1);
        let load_gen = self.preview_load_gen;
        self.image_load_attempted = Some((id, tier));
        let expected_epochs = (expected_ds, expected_priv);
        let cached_hydrated = self
            .item_cache
            .get(&id)
            .filter(|(it, _)| it.summary.same_persisted_state(&expected_summary))
            .map(|(it, prep)| (it.clone(), prep.clone()));

        self.preview_load_task = Some(cx.spawn(async move |weak, cx| {
            let outcome: Result<OffThreadPreviewPayload, String> = cx
                .background_executor()
                .spawn(async move {
                    let (item, prepared) = match cached_hydrated {
                        Some(hit) => hit,
                        None => {
                            let item = history
                                .load_cold_clip(id)
                                .map_err(|err| classify_cold_read_error(&err))?;
                            let prep = PreparedPreview::from_item(&item);
                            (item, prep)
                        }
                    };
                    let image = load_preview_image_off_thread(
                        history.as_ref(),
                        desktop.as_ref(),
                        &item,
                        &prepared,
                        tier,
                    );
                    Ok(OffThreadPreviewPayload {
                        item,
                        prepared,
                        image,
                        tier,
                    })
                })
                .await;

            let _ = weak.update(cx, |panel, cx| {
                if panel.preview_load_gen != load_gen {
                    return;
                }
                panel.preview_load_task = None;
                let live_history = panel.ports.query();
                let (live_ds, _live_vault, live_priv) = live_history.live_epochs();
                if (live_ds, live_priv) != expected_epochs
                    || !live_history.authorize_clip_access(id, expected_epochs.0, expected_epochs.1)
                {
                    panel.item_cache.remove(&id);
                    return;
                }
                let current_summary = panel
                    .active_preview_index()
                    .and_then(|idx| panel.rows.get(idx))
                    .and_then(|row| match row {
                        RowEntry::Clip(s) if s.id == id => Some((**s).clone()),
                        _ => None,
                    });
                let Some(current_summary) = current_summary else {
                    return;
                };
                if !current_summary.same_persisted_state(&expected_summary) {
                    return;
                }

                match outcome {
                    Ok(payload) => {
                        if !payload.item.summary.same_persisted_state(&current_summary) {
                            return;
                        }
                        let mut prep = payload.prepared;
                        let live_tier = resolve_image_preview_load_tier(
                            panel.is_slim,
                            panel.image_viewport.actual_size,
                        );
                        let (next_img, next_full) = match payload.image {
                            DecodedPreviewImage::BlobOrFile(ready) => {
                                let entry = match payload.tier {
                                    ImagePreviewLoadTier::ThumbnailCacheOnly
                                    | ImagePreviewLoadTier::PreviewFit => {
                                        panel.images.insert_decoded_image_thumb(id, ready)
                                    }
                                    ImagePreviewLoadTier::FullResolutionOnDemand => {
                                        panel.images.insert_decoded_image_full(id, ready)
                                    }
                                };
                                if (prep.image_dims.0 == 0 || prep.image_dims.1 == 0)
                                    && entry.orig_w > 0
                                    && entry.orig_h > 0
                                {
                                    prep.image_dims =
                                        (u64::from(entry.orig_w), u64::from(entry.orig_h));
                                }
                                if live_tier == payload.tier {
                                    (Some((id, entry.image)), entry.is_full_res)
                                } else {
                                    (None, false)
                                }
                            }
                            DecodedPreviewImage::DataUri { image, is_full_res } => {
                                if live_tier == payload.tier {
                                    (Some((id, image)), is_full_res)
                                } else {
                                    (None, false)
                                }
                            }
                            DecodedPreviewImage::FileMissing => {
                                prep.file_image = None;
                                prep.image_dims = (0, 0);
                                (None, false)
                            }
                            DecodedPreviewImage::None => (None, false),
                        };

                        let viewport_key = prep
                            .file_image
                            .as_ref()
                            .map(PreviewableImageFile::viewport_key);
                        let _ = panel.image_viewport.sync_for_clip(
                            id,
                            viewport_key
                                .as_deref()
                                .unwrap_or(&payload.item.summary.content_hash),
                        );

                        if next_img.is_some()
                            || (!panel.clip_shows_image_canvas(id, payload.item.summary.kind)
                                && payload.item.summary.subtype != SmartSubtype::Base64)
                        {
                            panel.replace_cached_image(next_img, next_full);
                        }
                        panel
                            .item_cache
                            .insert(id, (payload.item.clone(), prep.clone()));
                        panel.replace_selected_item_with_state(Some(payload.item), true);
                        panel.prepared_preview = Some(prep);
                        panel.preview_load_error = None;
                        panel.sync_lan_drop_shared_clip(cx);
                        cx.notify();
                    }
                    Err(reason) => {
                        tracing::warn!(
                            item_id = id.0,
                            error = %reason,
                            "off-thread preview cold read failed"
                        );
                        panel.preview_load_error = Some((id, reason));
                        cx.notify();
                    }
                }
            });
        }));
    }

    /// Schedules an off-thread background hydration for a hovered slim-mode clip whose cold
    /// payload or thumbnail was not yet resident in memory.
    pub(super) fn schedule_async_hover_hydration(
        &mut self,
        expected_summary: ClipSummary,
        cx: &mut Context<'_, Self>,
    ) {
        let id = expected_summary.id;
        let history = self.ports.query();
        let desktop = self.ports.desktop();
        let (expected_ds, _expected_vault, expected_priv) = history.live_epochs();
        if !history.authorize_clip_access(id, expected_ds, expected_priv) {
            return;
        }
        let expected_epochs = (expected_ds, expected_priv);
        self.preview_load_gen = self.preview_load_gen.wrapping_add(1);
        let load_gen = self.preview_load_gen;
        self.preview_load_task = Some(cx.spawn(async move |weak, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    let item = history.load_cold_clip(id).ok()?;
                    let prep = PreparedPreview::from_item(&item);
                    let thumb = if item.summary.kind == ClipKind::Image {
                        load_image_for_tier_from_item_off_thread(
                            history.as_ref(),
                            desktop.as_ref(),
                            &item,
                            ImagePreviewLoadTier::ThumbnailCacheOnly,
                        )
                    } else {
                        None
                    };
                    Some((item, prep, thumb))
                })
                .await;
            let _ = weak.update(cx, |panel, cx| {
                if panel.preview_load_gen != load_gen {
                    return;
                }
                panel.preview_load_task = None;
                let Some((item, prep, thumb)) = loaded else {
                    return;
                };
                let live_history = panel.ports.query();
                let (live_ds, _live_vault, live_priv) = live_history.live_epochs();
                if (live_ds, live_priv) != expected_epochs
                    || !live_history.authorize_clip_access(id, expected_epochs.0, expected_epochs.1)
                {
                    panel.item_cache.remove(&id);
                    return;
                }
                let row_matches = panel.rows.iter().any(|row| {
                    matches!(row, RowEntry::Clip(cur) if cur.id == id && cur.same_persisted_state(&expected_summary))
                });
                if !row_matches || !item.summary.same_persisted_state(&expected_summary) {
                    return;
                }
                if let Some(ready) = thumb {
                    let _ = panel.images.insert_decoded_image_thumb(id, ready);
                }
                panel.item_cache.insert(id, (item, prep));
                cx.notify();
            });
        }));
    }

    /// Resolves already-cached in-memory image handle for `id` and `tier` without blocking.
    pub(super) fn lookup_cached_image_only(
        &self,
        id: ClipItemId,
        tier: ImagePreviewLoadTier,
    ) -> Option<(CachedGpuImage, bool, (u32, u32))> {
        match tier {
            ImagePreviewLoadTier::ThumbnailCacheOnly | ImagePreviewLoadTier::PreviewFit => self
                .images
                .cached_image_thumb(id)
                .map(|entry| (entry.image, entry.is_full_res, (entry.orig_w, entry.orig_h))),
            ImagePreviewLoadTier::FullResolutionOnDemand => self
                .images
                .cached_image_full(id)
                .filter(|entry| entry.is_full_res)
                .map(|entry| (entry.image, entry.is_full_res, (entry.orig_w, entry.orig_h))),
        }
    }

    /// Checks whether the panel has any in-flight off-thread cold-load tasks.
    #[cfg(any(test, feature = "test-support"))]
    pub fn test_active_async_cold_task_count(&self) -> usize {
        usize::from(self.preview_load_task.is_some())
            + usize::from(self.warm_task.is_some())
            + usize::from(self.content_edit_load_task.is_some())
            + usize::from(self.lan_drop_sync_task.is_some())
            + usize::from(self.drag_prepare_task.is_some())
    }

    /// Returns the active preview load error (if any) for testing failure & recovery paths.
    #[cfg(any(test, feature = "test-support"))]
    pub fn test_preview_load_error(&self) -> Option<(ClipItemId, String)> {
        self.preview_load_error.clone()
    }
}

/// Checks live authorization epochs against the snapshot captured when a background task started.
pub(crate) fn epochs_and_clip_still_authorized(
    history: &Arc<dyn HistoryQueryPort>,
    id: ClipItemId,
    expected: (DatasetEpoch, VaultEpoch, PrivacyEpoch),
) -> bool {
    let live = history.live_epochs();
    live.0 == expected.0
        && live.2 == expected.2
        && history.authorize_clip_access(id, expected.0, expected.2)
}
