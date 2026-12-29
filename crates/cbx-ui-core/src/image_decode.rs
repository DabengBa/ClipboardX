//! Off-thread image byte loading and CPU decoding helpers separating storage/file I/O and
//! pixel decoding from UI-thread GPUI cache binding inside [`crate::image_registry::ImageRegistry`].

use cbx_content::{decode_image_to_bgra_for_gpu, downscale_image_for_gpu_budget};
use cbx_domain::{ClipItem, ClipKind, ClipSummary};
use cbx_ipc::host::{DesktopPort, HistoryQueryPort};
use cbx_platform_shared::{PreviewableImageFile, read_bounded_image_file_bytes};
use gpui_kit::ImageFormat;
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
        let reference = summary.content_hash.clone();
        let hash = reference.clone();
        let lifetime = Arc::new(());
        let active = Arc::downgrade(&lifetime);
        let id = summary.id;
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
                    let bytes = worker.load_preview_source(id, hash).ok()??;
                    let raw_len = bytes.len();
                    let pixels = cbx_content::image_codec::decode_preview_image(
                        &bytes,
                        crate::image_registry::PREVIEW_FIT_MAX_EDGE,
                        || ticket.strong_count() == 0,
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
                        image: CachedGpuImage::from_bgra_image(
                            pixels.out_w,
                            pixels.out_h,
                            pixels.bgra,
                        )?,
                    })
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
        Some(Self {
            _lifetime: lifetime,
            id,
            reference,
            _task: task,
        })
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
                    let bytes = read_bounded_image_file_bytes(&path)?;
                    let (actual_format, actual_w, actual_h) = probe_encoded_image_header(&bytes)?;
                    if actual_format == cbx_platform_shared::EncodedImageFormat::Gif
                        || !should_refine_for_fit(actual_w, actual_h)
                    {
                        return None;
                    }
                    let raw_len = bytes.len();
                    let pixels = cbx_content::image_codec::decode_preview_image(
                        &bytes,
                        crate::image_registry::PREVIEW_FIT_MAX_EDGE,
                        || ticket.strong_count() == 0,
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
                        image: CachedGpuImage::from_bgra_image(
                            pixels.out_w,
                            pixels.out_h,
                            pixels.bgra,
                        )?,
                    })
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
        Some(Self {
            _lifetime: lifetime,
            id,
            reference,
            _task: task,
        })
    }
}

use crate::image_registry::{
    CachedGpuImage, CachedImageThumb, DEFERRED_RENDER_TRIM_THRESHOLD_BYTES, FULL_GPU_MAX_EDGE,
    ImagePreviewLoadTier, THUMB_GPU_MAX_EDGE, estimate_image_memory_bytes, gpui_image_format,
    png_dimensions, probe_encoded_image_header, resolve_full_image_bytes,
    should_trim_allocator_after_image_decode,
};

/// Result of off-thread image byte reading and GPU-bounded decoding ready for O(1) UI binding.
pub struct DecodedImageReady {
    pub entry: CachedImageThumb,
    pub needs_deferred_trim: bool,
}

/// Decodes raw PNG bytes into a GPU-bounded [`CachedImageThumb`] entirely off the UI thread.
pub fn decode_gpu_bounded_png_off_thread(
    raw_bytes: Vec<u8>,
    fallback_w: u32,
    fallback_h: u32,
    max_edge: u32,
    is_full_res: bool,
    desktop: &dyn DesktopPort,
) -> DecodedImageReady {
    let raw_len = raw_bytes.len();
    let streamed =
        is_full_res && png_dimensions(&raw_bytes).is_some_and(|(w, h)| w.max(h) > max_edge);
    let bounded = streamed
        .then(|| cbx_content::image_codec::decode_preview_image(&raw_bytes, max_edge, || false))
        .flatten()
        .or_else(|| decode_image_to_bgra_for_gpu(&raw_bytes, max_edge));
    if let Some(bounded) = bounded {
        drop(raw_bytes);
        let orig_w = if fallback_w > 0 {
            fallback_w
        } else {
            bounded.orig_w
        };
        let orig_h = if fallback_h > 0 {
            fallback_h
        } else {
            bounded.orig_h
        };
        let out_w = bounded.out_w;
        let out_h = bounded.out_h;
        let was_resized = bounded.was_resized;
        let estimated_bytes = bounded.bgra.len();
        if let Some(image) = CachedGpuImage::from_bgra_image(out_w, out_h, bounded.bgra) {
            if should_trim_allocator_after_image_decode(raw_len, orig_w, orig_h, was_resized) {
                desktop.trim_allocator_caches();
            }
            return DecodedImageReady {
                entry: CachedImageThumb {
                    image,
                    orig_w,
                    orig_h,
                    estimated_bytes,
                    is_full_res,
                },
                needs_deferred_trim: estimated_bytes >= DEFERRED_RENDER_TRIM_THRESHOLD_BYTES,
            };
        }
        return DecodedImageReady {
            entry: CachedImageThumb {
                image: CachedGpuImage::from_encoded_bytes(ImageFormat::Png, Vec::new()),
                orig_w,
                orig_h,
                estimated_bytes: 0,
                is_full_res,
            },
            needs_deferred_trim: false,
        };
    }

    let (final_bytes, orig_w, orig_h, out_w, out_h, was_resized) =
        if let Some(bounded) = downscale_image_for_gpu_budget(&raw_bytes, max_edge) {
            let ow = if fallback_w > 0 {
                fallback_w
            } else {
                bounded.orig_w
            };
            let oh = if fallback_h > 0 {
                fallback_h
            } else {
                bounded.orig_h
            };
            (
                bounded.bytes,
                ow,
                oh,
                bounded.out_w,
                bounded.out_h,
                bounded.was_resized,
            )
        } else {
            let (pw, ph) = png_dimensions(&raw_bytes).unwrap_or((fallback_w, fallback_h));
            let ow = if fallback_w > 0 { fallback_w } else { pw };
            let oh = if fallback_h > 0 { fallback_h } else { ph };
            (raw_bytes, ow, oh, pw, ph, false)
        };
    if should_trim_allocator_after_image_decode(raw_len, orig_w, orig_h, was_resized) {
        desktop.trim_allocator_caches();
    }
    let estimated_bytes = estimate_image_memory_bytes(&final_bytes, out_w, out_h);
    DecodedImageReady {
        entry: CachedImageThumb {
            image: CachedGpuImage::from_encoded_bytes(ImageFormat::Png, final_bytes),
            orig_w,
            orig_h,
            estimated_bytes,
            is_full_res,
        },
        needs_deferred_trim: estimated_bytes >= DEFERRED_RENDER_TRIM_THRESHOLD_BYTES,
    }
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
    Some(decode_gpu_bounded_png_off_thread(
        bytes,
        orig_w,
        orig_h,
        THUMB_GPU_MAX_EDGE,
        false,
        desktop,
    ))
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
            Some(decode_gpu_bounded_png_off_thread(
                bytes,
                orig_w,
                orig_h,
                THUMB_GPU_MAX_EDGE,
                false,
                desktop,
            ))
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
            Some(decode_gpu_bounded_png_off_thread(
                resolved.bytes,
                orig_w,
                orig_h,
                max_edge,
                resolved.is_full_res,
                desktop,
            ))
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
    let raw_len = bytes.len();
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
    if let Some(bounded) = decode_image_to_bgra_for_gpu(&bytes, max_edge) {
        drop(bytes);
        let orig_w = if bounded.orig_w > 0 {
            bounded.orig_w
        } else {
            actual_w
        };
        let orig_h = if bounded.orig_h > 0 {
            bounded.orig_h
        } else {
            actual_h
        };
        let estimated_bytes = bounded.bgra.len();
        let image = CachedGpuImage::from_bgra_image(bounded.out_w, bounded.out_h, bounded.bgra)?;
        if should_trim_allocator_after_image_decode(raw_len, orig_w, orig_h, bounded.was_resized) {
            desktop.trim_allocator_caches();
        }
        return Some(DecodedImageReady {
            entry: CachedImageThumb {
                image,
                orig_w,
                orig_h,
                estimated_bytes,
                is_full_res,
            },
            needs_deferred_trim: estimated_bytes >= DEFERRED_RENDER_TRIM_THRESHOLD_BYTES,
        });
    }
    let bounded = downscale_image_for_gpu_budget(&bytes, max_edge)?;
    if should_trim_allocator_after_image_decode(
        raw_len,
        bounded.orig_w,
        bounded.orig_h,
        bounded.was_resized,
    ) {
        desktop.trim_allocator_caches();
    }
    let estimated_bytes = estimate_image_memory_bytes(&bounded.bytes, bounded.out_w, bounded.out_h);
    Some(DecodedImageReady {
        entry: CachedImageThumb {
            image: CachedGpuImage::from_encoded_bytes(ImageFormat::Png, bounded.bytes),
            orig_w: bounded.orig_w,
            orig_h: bounded.orig_h,
            estimated_bytes,
            is_full_res,
        },
        needs_deferred_trim: estimated_bytes >= DEFERRED_RENDER_TRIM_THRESHOLD_BYTES,
    })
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
