//! Off-thread image byte loading and CPU decoding helpers separating storage/file I/O and
//! pixel decoding from UI-thread GPUI cache binding inside [`crate::image_registry::ImageRegistry`].

use cbx_content::{decode_image_to_bgra_for_gpu, downscale_image_for_gpu_budget};
use cbx_domain::{ClipItem, ClipKind, ClipSummary};
use cbx_ipc::host::{DesktopPort, HistoryQueryPort};
use cbx_platform_shared::{PreviewableImageFile, read_bounded_image_file_bytes};
use gpui_kit::ImageFormat;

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
    if let Some(bounded) = decode_image_to_bgra_for_gpu(&raw_bytes, max_edge) {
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
        .and_then(|r| history.load_blob_png(r.to_owned()).ok())
        .or_else(|| {
            history
                .load_cold_clip(summary.id)
                .ok()
                .and_then(|it| it.primary_blob_ref().map(str::to_owned))
                .and_then(|r| history.load_blob_png(r).ok())
        })?;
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
        ImagePreviewLoadTier::ThumbnailCacheOnly => {
            let bytes = item
                .summary
                .thumb_ref
                .as_deref()
                .and_then(|r| history.load_blob_png(r.to_owned()).ok())
                .or_else(|| {
                    item.primary_blob_ref()
                        .and_then(|r| history.load_blob_png(r.to_owned()).ok())
                })?;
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
        ImagePreviewLoadTier::ThumbnailCacheOnly => (THUMB_GPU_MAX_EDGE, false),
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
