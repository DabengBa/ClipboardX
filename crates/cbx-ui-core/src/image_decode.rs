//! Off-thread image byte loading and CPU decoding helpers separating storage/file I/O and
//! pixel decoding from UI-thread GPUI cache binding inside [`crate::image_registry::ImageRegistry`].

use cbx_content::decode_image_to_bgra_for_gpu;
use cbx_domain::{ClipItem, ClipKind, ClipSummary};
use cbx_ipc::host::{DesktopPort, HistoryQueryPort};
use cbx_platform_shared::{PreviewableImageFile, read_bounded_image_file_bytes};
use std::sync::Arc;

/// Returns whether an image with known pixel dimensions `(orig_w, orig_h)` benefits from
/// delayed fit-tier refinement above [`THUMB_GPU_MAX_EDGE`]. Unknown dimensions `(0, 0)` return
/// `true` so the off-thread decoder can inspect the payload.
pub const fn should_refine_for_fit(orig_w: u32, orig_h: u32) -> bool {
    if orig_w == 0 && orig_h == 0 {
        return true;
    }
    orig_w > THUMB_GPU_MAX_EDGE || orig_h > THUMB_GPU_MAX_EDGE
}

/// One deferred refinement per active selection. Dropping the ticket also stops row decoding.
pub struct FitPreview {
    id: cbx_domain::ClipItemId,
    reference: String,
    _lifetime: Arc<()>,
    _task: gpui_kit::Task<()>,
}

impl FitPreview {
    pub fn matches(&self, summary: &ClipSummary) -> bool {
        self.matches_key(summary.id, &summary.content_hash)
    }

    pub fn matches_key(&self, id: cbx_domain::ClipItemId, reference: &str) -> bool {
        self.id == id && self.reference == reference
    }

    pub fn schedule<V: 'static>(
        summary: &ClipSummary,
        orig_dims: (u32, u32),
        query: Arc<dyn HistoryQueryPort>,
        desktop: Option<Arc<dyn DesktopPort>>,
        cx: &mut gpui_kit::Context<'_, V>,
        apply: impl FnOnce(&mut V, CachedImageThumb) + 'static,
    ) -> Option<Self> {
        if summary.kind != ClipKind::Image || !should_refine_for_fit(orig_dims.0, orig_dims.1) {
            return None;
        }
        let id = summary.id;
        let hash = summary.content_hash.clone();
        Some(Self::defer(
            id,
            hash.clone(),
            query,
            cx,
            move |worker, cancelled| {
                let bytes = worker.load_preview_source(id, hash).ok()??;
                Self::decode_fit(bytes, desktop, cancelled)
            },
            apply,
        ))
    }

    /// Schedules delayed fit-tier refinement (`PREVIEW_FIT_MAX_EDGE`) for a single previewable
    /// local image file clip. Skips small images (`<= THUMB_GPU_MAX_EDGE`) and animated GIFs.
    pub fn schedule_file<V: 'static>(
        id: cbx_domain::ClipItemId,
        file: &PreviewableImageFile,
        query: Arc<dyn HistoryQueryPort>,
        desktop: Option<Arc<dyn DesktopPort>>,
        cx: &mut gpui_kit::Context<'_, V>,
        apply: impl FnOnce(&mut V, CachedImageThumb) + 'static,
    ) -> Option<Self> {
        if file.format == cbx_platform_shared::EncodedImageFormat::Gif
            || !should_refine_for_fit(file.width, file.height)
        {
            return None;
        }
        let reference = file.viewport_key();
        let path = file.path.clone();
        Some(Self::defer(
            id,
            reference,
            query,
            cx,
            move |_, cancelled| {
                let bytes = read_bounded_image_file_bytes(&path)?;
                let (format, w, h) = probe_encoded_image_header(&bytes)?;
                if format == cbx_platform_shared::EncodedImageFormat::Gif
                    || !should_refine_for_fit(w, h)
                {
                    return None;
                }
                Self::decode_fit(bytes, desktop, cancelled)
            },
            apply,
        ))
    }

    fn decode_fit(
        bytes: Vec<u8>,
        desktop: Option<Arc<dyn DesktopPort>>,
        cancelled: &dyn Fn() -> bool,
    ) -> Option<CachedImageThumb> {
        let raw_len = bytes.len();
        let pixels = cbx_content::image_codec::decode_preview_image(
            &bytes,
            crate::image_registry::PREVIEW_FIT_MAX_EDGE,
            cancelled,
        )?;
        drop(bytes);
        if let Some(desktop) = desktop.as_deref()
            && should_trim_allocator_after_image_decode(
                raw_len,
                pixels.orig_w,
                pixels.orig_h,
                pixels.was_resized,
            )
        {
            desktop.trim_allocator_caches();
        }
        Some(CachedImageThumb {
            estimated_bytes: pixels.bgra.len(),
            orig_w: pixels.orig_w,
            orig_h: pixels.orig_h,
            is_full_res: false,
            image: CachedGpuImage::from_bgra_image(pixels.out_w, pixels.out_h, pixels.bgra)?,
        })
    }

    /// Hydrate a cold text clip only while its original preview is still visible.
    pub fn schedule_embedded<V: 'static>(
        summary: &ClipSummary,
        query: Arc<dyn HistoryQueryPort>,
        cx: &mut gpui_kit::Context<'_, V>,
        decode: impl FnOnce(&str) -> Option<CachedGpuImage> + Send + 'static,
        apply: impl FnOnce(&mut V, CachedGpuImage) + 'static,
    ) -> Self {
        let expected = summary.clone();
        Self::defer(
            summary.id,
            summary.content_hash.clone(),
            query,
            cx,
            move |worker, cancelled| {
                let item = worker.load_cold_clip(expected.id).ok()?;
                if cancelled() || !item.summary.same_persisted_state(&expected) {
                    return None;
                }
                decode(item.full_text.trim())
            },
            apply,
        )
    }

    fn defer<V: 'static, T: Send + 'static>(
        id: cbx_domain::ClipItemId,
        reference: String,
        query: Arc<dyn HistoryQueryPort>,
        cx: &mut gpui_kit::Context<'_, V>,
        decode: impl FnOnce(&dyn HistoryQueryPort, &dyn Fn() -> bool) -> Option<T> + Send + 'static,
        apply: impl FnOnce(&mut V, T) + 'static,
    ) -> Self {
        let lifetime = Arc::new(());
        let active = Arc::downgrade(&lifetime);
        let (ds, _, privacy) = query.live_epochs();
        let task = cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(90))
                .await;
            let worker = query.clone();
            let ticket = active.clone();
            let ready = cx
                .background_executor()
                .spawn(async move {
                    if ticket.strong_count() == 0 || !worker.authorize_clip_access(id, ds, privacy)
                    {
                        return None;
                    }
                    decode(worker.as_ref(), &|| ticket.strong_count() == 0)
                })
                .await;
            let Some(image) = ready else { return };
            let _ = weak.update(cx, |view, cx| {
                let (live, _, policy) = query.live_epochs();
                if active.strong_count() > 0
                    && (live, policy) == (ds, privacy)
                    && query.authorize_clip_access(id, ds, privacy)
                {
                    apply(view, image);
                    cx.notify();
                }
            });
        });
        Self {
            _lifetime: lifetime,
            id,
            reference,
            _task: task,
        }
    }
}

use crate::image_registry::{
    CachedGpuImage, CachedImageThumb, DEFERRED_RENDER_TRIM_THRESHOLD_BYTES, FULL_GPU_MAX_EDGE,
    ImagePreviewLoadTier, THUMB_GPU_MAX_EDGE, estimate_image_memory_bytes, gpui_image_format,
    probe_encoded_image_header, resolve_full_image_bytes, should_trim_allocator_after_image_decode,
};

/// Result of off-thread image byte reading and GPU-bounded decoding ready for O(1) UI binding.
pub struct DecodedImageReady {
    pub entry: CachedImageThumb,
    pub needs_deferred_trim: bool,
}

/// Only validated pixels may enter the static texture cache.
pub(crate) fn decode_static_texture(
    bytes: Vec<u8>,
    fallback_w: u32,
    fallback_h: u32,
    max_edge: u32,
    is_full_res: bool,
    desktop: &dyn DesktopPort,
) -> Option<DecodedImageReady> {
    let raw_len = bytes.len();
    let pixels = decode_image_to_bgra_for_gpu(&bytes, max_edge)?;
    drop(bytes);
    let orig_w = if fallback_w > 0 {
        fallback_w
    } else {
        pixels.orig_w
    };
    let orig_h = if fallback_h > 0 {
        fallback_h
    } else {
        pixels.orig_h
    };
    let estimated_bytes = pixels.bgra.len();
    let image = CachedGpuImage::from_bgra_image(pixels.out_w, pixels.out_h, pixels.bgra)?;
    if should_trim_allocator_after_image_decode(raw_len, orig_w, orig_h, pixels.was_resized) {
        desktop.trim_allocator_caches();
    }
    Some(DecodedImageReady {
        entry: CachedImageThumb {
            image,
            orig_w,
            orig_h,
            estimated_bytes,
            is_full_res,
        },
        needs_deferred_trim: estimated_bytes >= DEFERRED_RENDER_TRIM_THRESHOLD_BYTES,
    })
}

/// Loads and decodes an image clip's thumbnail off the UI thread from a [`ClipSummary`].
pub fn load_image_thumb_from_summary_off_thread(
    history: &dyn HistoryQueryPort,
    desktop: &dyn DesktopPort,
    summary: &ClipSummary,
) -> Option<DecodedImageReady> {
    if summary.kind != ClipKind::Image {
        return None;
    }
    let meta: serde_json::Value = serde_json::from_str(&summary.meta_json).unwrap_or_default();
    let orig_w = meta["width"].as_u64().unwrap_or(0) as u32;
    let orig_h = meta["height"].as_u64().unwrap_or(0) as u32;

    let bytes = summary
        .thumb_ref
        .as_deref()
        .and_then(|r| history.load_blob_png(r.to_owned()).ok())?;
    decode_static_texture(bytes, orig_w, orig_h, THUMB_GPU_MAX_EDGE, false, desktop)
}

/// Loads and decodes an image clip off the UI thread for the requested [`ImagePreviewLoadTier`].
pub fn load_image_for_tier_from_item_off_thread(
    history: &dyn HistoryQueryPort,
    desktop: &dyn DesktopPort,
    item: &ClipItem,
    tier: ImagePreviewLoadTier,
) -> Option<DecodedImageReady> {
    if item.summary.kind != ClipKind::Image {
        return None;
    }
    let meta: serde_json::Value = serde_json::from_str(&item.summary.meta_json).unwrap_or_default();
    let orig_w = meta["width"].as_u64().unwrap_or(0) as u32;
    let orig_h = meta["height"].as_u64().unwrap_or(0) as u32;

    match tier {
        ImagePreviewLoadTier::ThumbnailCacheOnly | ImagePreviewLoadTier::PreviewFit => {
            let bytes = item
                .summary
                .thumb_ref
                .as_deref()
                .and_then(|r| history.load_blob_png(r.to_owned()).ok())?;
            decode_static_texture(bytes, orig_w, orig_h, THUMB_GPU_MAX_EDGE, false, desktop)
        }
        ImagePreviewLoadTier::FullResolutionOnDemand => {
            let resolved = resolve_full_image_bytes(
                item.primary_blob_ref(),
                item.summary.thumb_ref.as_deref(),
                |hash| history.load_blob_png(hash.to_owned()).ok(),
            )?;
            let max_edge = if resolved.is_full_res {
                FULL_GPU_MAX_EDGE
            } else {
                THUMB_GPU_MAX_EDGE
            };
            decode_static_texture(
                resolved.bytes,
                orig_w,
                orig_h,
                max_edge,
                resolved.is_full_res,
                desktop,
            )
        }
    }
}

/// Reads and decodes a previewable local image file off the UI thread for `tier`.
pub fn load_file_image_for_tier_off_thread(
    file: &PreviewableImageFile,
    tier: ImagePreviewLoadTier,
    desktop: &dyn DesktopPort,
) -> Option<DecodedImageReady> {
    let (max_edge, is_full_res) = match tier {
        ImagePreviewLoadTier::ThumbnailCacheOnly | ImagePreviewLoadTier::PreviewFit => {
            (THUMB_GPU_MAX_EDGE, false)
        }
        ImagePreviewLoadTier::FullResolutionOnDemand => (FULL_GPU_MAX_EDGE, true),
    };
    let bytes = read_bounded_image_file_bytes(&file.path)?;
    let (actual_format, actual_w, actual_h) = probe_encoded_image_header(&bytes)?;
    // Only pass through files that fit the budget using the freshly probed container.
    if actual_w <= max_edge && actual_h <= max_edge {
        let estimated_bytes = estimate_image_memory_bytes(&bytes, actual_w, actual_h);
        return Some(DecodedImageReady {
            entry: CachedImageThumb {
                image: CachedGpuImage::from_encoded_bytes(gpui_image_format(actual_format), bytes),
                orig_w: actual_w,
                orig_h: actual_h,
                estimated_bytes,
                is_full_res,
            },
            needs_deferred_trim: estimated_bytes >= DEFERRED_RENDER_TRIM_THRESHOLD_BYTES,
        });
    }
    decode_static_texture(bytes, 0, 0, max_edge, is_full_res, desktop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counterexample_should_refine_for_fit_skips_small_images_and_allows_unknown_or_large() {
        assert!(should_refine_for_fit(0, 0));
        assert!(!should_refine_for_fit(64, 64));
        assert!(!should_refine_for_fit(
            THUMB_GPU_MAX_EDGE,
            THUMB_GPU_MAX_EDGE
        ));
        assert!(should_refine_for_fit(THUMB_GPU_MAX_EDGE + 1, 128));
        assert!(should_refine_for_fit(128, THUMB_GPU_MAX_EDGE + 1));
        assert!(should_refine_for_fit(1920, 1080));
    }
}
