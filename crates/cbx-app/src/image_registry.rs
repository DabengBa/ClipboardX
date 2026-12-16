//! Dual-bounded (entry count + decoded RGBA byte budget) UI-thread LRU image caches
//! separating list thumbnails (`thumb_ref`) from full-resolution main preview and sticker
//! bitmaps (`blob_ref`), with explicit GPU sprite atlas eviction.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use cbx_model::{ClipItemId, ClipKind, ClipRowMeta, ClipSummary};
use cbx_storage::{decode_image_to_bgra_for_gpu, downscale_image_for_gpu_budget};
use gpui_kit::{Image, ImageFormat, ImageSource, RenderImage};
use image::{Frame, RgbaImage};

use crate::runtime::AppRuntime;

/// Maximum longest-edge pixel bound for list and hover thumbnail textures (`<= 64 KiB` RGBA;
/// list icons render at `36pt` = `72px@2x`, so `128px` retains `1.78x` supersampling sharpness).
pub const THUMB_GPU_MAX_EDGE: u32 = 128;
/// Maximum longest-edge pixel bound for standard fit-to-pane right preview textures on 2x HiDPI
/// displays (`768px` matches the ~384pt preview column 1:1 on Retina displays).
pub const PREVIEW_GPU_MAX_EDGE: u32 = 768;
/// Longest-edge bound for standard fit-to-pane right preview textures on 1x displays (`<= 1.25x`).
pub const PREVIEW_GPU_MAX_EDGE_1X: u32 = 480;
/// Longest-edge bound for standard fit-to-pane right preview textures on 1.5x displays (`<= 1.75x`).
pub const PREVIEW_GPU_MAX_EDGE_1_5X: u32 = 640;

/// Discrete container-driven GPU longest-edge buckets preventing blurry upscaling on wide/HiDPI
/// preview viewports while keeping texture allocations quantized to predictable memory steps.
pub const PREVIEW_GPU_EDGE_BUCKETS: [u32; 5] = [512, 768, 1024, 1536, 2048];

/// Quantizes a preview container's logical `(logical_w, logical_h)` extent and display
/// `scale_factor` into the smallest bucket in [`PREVIEW_GPU_EDGE_BUCKETS`] that covers the
/// physical pixel span 1:1 (clamped at [`FULL_GPU_MAX_EDGE`]).
pub fn preview_gpu_bucket_for_physical_extent(
    logical_w: f32,
    logical_h: f32,
    scale_factor: f32,
) -> u32 {
    let w = if logical_w.is_finite() {
        logical_w.max(1.0)
    } else {
        384.0
    };
    let h = if logical_h.is_finite() {
        logical_h.max(1.0)
    } else {
        256.0
    };
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor.clamp(0.5, 4.0)
    } else {
        1.0
    };
    let physical_max = (w.max(h) * scale).ceil().max(1.0) as u32;
    for &bucket in &PREVIEW_GPU_EDGE_BUCKETS {
        if physical_max <= bucket {
            return bucket;
        }
    }
    FULL_GPU_MAX_EDGE
}

/// Selects a DPR-matched fit-to-pane preview longest edge so 1x displays avoid 3.5x pixel
/// oversampling while HiDPI/Retina displays remain crisp 1:1 physical pixels.
pub fn preview_gpu_max_edge_for_scale(scale_factor: f32) -> u32 {
    if !scale_factor.is_finite() || scale_factor <= 0.0 {
        return PREVIEW_GPU_MAX_EDGE;
    }
    if scale_factor <= 1.25 {
        PREVIEW_GPU_MAX_EDGE_1X
    } else if scale_factor <= 1.75 {
        PREVIEW_GPU_MAX_EDGE_1_5X
    } else {
        PREVIEW_GPU_MAX_EDGE
    }
}
/// Maximum longest-edge pixel bound for zoomed `1:1` inspection and floating desktop stickers.
pub const FULL_GPU_MAX_EDGE: u32 = 2048;
/// Decoded source RGBA byte threshold above which downscaling trims allocator caches immediately.
const LARGE_IMAGE_DECODED_TRIM_THRESHOLD_BYTES: usize = 512 * 1024;
/// Encoded payload threshold above which downscaling trims allocator caches even when dimensions
/// are unavailable from header metadata.
const LARGE_IMAGE_RAW_TRIM_THRESHOLD_BYTES: usize = 256 * 1024;
/// Decoded cache-entry threshold above which a coalesced post-render allocator trim is scheduled
/// to reclaim transient heap pages left by GPUI's background `ImageDecoder`.
const DEFERRED_RENDER_TRIM_THRESHOLD_BYTES: usize = 64 * 1024;

pub(crate) const MAX_SHARED_IMAGE_CACHE: usize = 10;
/// Upper bound on decoded RGBA texture + encoded byte budget retained by the shared thumbnail LRU (`2 MiB`).
pub const MAX_SHARED_IMAGE_BYTES: usize = 2 * 1024 * 1024;
/// Strict entry cap for the dedicated main preview image cache (only one active preview is visible).
pub const MAX_FULL_IMAGE_CACHE: usize = 1;
/// Upper bound on decoded RGBA texture + encoded byte budget for the active main preview image (`4 MiB`).
pub const MAX_FULL_IMAGE_BYTES: usize = 4 * 1024 * 1024;

/// Returns whether downscaling an image allocated a large enough transient RGBA decode buffer
/// (or encoded payload) to justify returning reusable heap pages to the OS allocator immediately.
pub fn should_trim_allocator_after_image_decode(
    raw_len: usize,
    orig_w: u32,
    orig_h: u32,
    was_resized: bool,
) -> bool {
    if !was_resized {
        return false;
    }
    let decoded_rgba = (orig_w as usize)
        .saturating_mul(orig_h as usize)
        .saturating_mul(4);
    decoded_rgba >= LARGE_IMAGE_DECODED_TRIM_THRESHOLD_BYTES
        || raw_len >= LARGE_IMAGE_RAW_TRIM_THRESHOLD_BYTES
}

/// Reads width and height directly from a PNG IHDR chunk header with zero external dependencies.
pub fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 24 || &bytes[0..8] != PNG_SIG || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (w > 0 && h > 0).then_some((w, h))
}

/// Estimates total RAM + decoded RGBA GPU texture footprint in bytes for an image cache entry.
pub fn estimate_image_memory_bytes(bytes: &[u8], fallback_w: u32, fallback_h: u32) -> usize {
    let (w, h) = png_dimensions(bytes).unwrap_or((fallback_w, fallback_h));
    let decoded_rgba = (w as usize).saturating_mul(h as usize).saturating_mul(4);
    decoded_rgba.saturating_add(bytes.len()).max(bytes.len())
}

/// Cached GPU/software-atlas image handle.
///
/// Static images use [`Self::Render`] (`Arc<RenderImage>` built directly from BGRA8888 pixels) to
/// avoid intermediate fast-PNG re-encoding, duplicate encoded buffers, and background GPUI PNG
/// re-decoding; animated GIFs fall back to [`Self::Encoded`] (`Arc<Image>`) to preserve frames.
#[derive(Clone)]
pub enum CachedGpuImage {
    Render(Arc<RenderImage>),
    Encoded(Arc<Image>),
}

impl CachedGpuImage {
    /// Builds a direct [`Self::Render`] handle from tightly-sized BGRA8888 pixel bytes.
    pub fn from_bgra_image(width: u32, height: u32, bgra: Vec<u8>) -> Option<Self> {
        let rgba = RgbaImage::from_raw(width, height, bgra)?;
        Some(Self::Render(Arc::new(RenderImage::new([Frame::new(rgba)]))))
    }

    /// Returns `true` when both handles point to the exact same underlying image allocation.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Render(a), Self::Render(b)) => Arc::ptr_eq(a, b),
            (Self::Encoded(a), Self::Encoded(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    /// Converts this cached handle into a GPUI [`ImageSource`] ready for `img(...)`.
    pub fn into_image_source(self) -> ImageSource {
        match self {
            Self::Render(render_img) => ImageSource::Render(render_img),
            Self::Encoded(encoded_img) => ImageSource::Image(encoded_img),
        }
    }
}

/// Releases a [`CachedGpuImage`] from every window's active GPU/software sprite atlas
/// (`cx.drop_image`) and, for encoded handles, GPUI's `ImageDecoder` asset cache.
pub fn release_gpu_image(
    image: CachedGpuImage,
    window: Option<&mut gpui_kit::Window>,
    cx: &mut gpui_kit::App,
) {
    match image {
        CachedGpuImage::Render(render_img) => {
            // `App::drop_image` evicts `render_img` from every open window's sprite atlas
            // even when `window` is `None`.
            cx.drop_image(render_img, window);
        }
        CachedGpuImage::Encoded(encoded_img) => {
            if let Some(win) = window {
                if let Some(render_img) = Arc::clone(&encoded_img).get_render_image(win, cx) {
                    cx.drop_image(render_img, Some(win));
                }
            } else {
                let open_windows = cx.windows();
                for handle in open_windows {
                    let encoded_ref = Arc::clone(&encoded_img);
                    let _ = handle.update(cx, |_, win, cx| {
                        if let Some(render_img) = encoded_ref.get_render_image(win, cx) {
                            cx.drop_image(render_img, Some(win));
                        }
                    });
                }
            }
            encoded_img.remove_asset(cx);
        }
    }
}

/// Cached GPUI image handle plus original pixel dimensions and estimated decoded byte footprint
/// shared across list thumbnails, right preview pane, and hover preview popups.
#[derive(Clone)]
pub struct CachedImageThumb {
    pub image: CachedGpuImage,
    pub orig_w: u32,
    pub orig_h: u32,
    pub decoded_max_edge: u32,
    pub estimated_bytes: usize,
    pub is_full_res: bool,
}

impl CachedImageThumb {
    /// Returns `true` when this cached texture already satisfies a container requiring at least
    /// `target_edge` physical pixels on its longest side without blurry upscaling.
    pub const fn satisfies_edge(&self, target_edge: u32) -> bool {
        let orig_max = if self.orig_w > self.orig_h {
            self.orig_w
        } else {
            self.orig_h
        };
        let effective_need = if orig_max > 0 && orig_max < target_edge {
            orig_max
        } else {
            target_edge
        };
        self.decoded_max_edge >= effective_need
    }
}

/// Dual-bounded (entry count + decoded byte budget) LRU cache returning evicted [`CachedGpuImage`]
/// handles so the UI thread can explicitly release their GPU textures via `cx.drop_image`.
pub struct BoundedImageLruCache {
    entries: HashMap<ClipItemId, CachedImageThumb>,
    order: VecDeque<ClipItemId>,
    total_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl BoundedImageLruCache {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1),
        }
    }

    pub fn get(&mut self, id: ClipItemId) -> Option<CachedImageThumb> {
        let hit = self.entries.get(&id).cloned()?;
        if self.order.back().copied() != Some(id) {
            self.order.retain(|&x| x != id);
            self.order.push_back(id);
        }
        Some(hit)
    }

    /// Inserts `entry` and evicts least-recently-used entries until both count and byte budget
    /// constraints are satisfied (always retaining the newly inserted entry), returning every
    /// evicted [`CachedGpuImage`] for explicit GPU atlas release.
    pub fn insert(&mut self, id: ClipItemId, entry: CachedImageThumb) -> Vec<CachedGpuImage> {
        let mut evicted = Vec::new();
        if let Some(prev) = self.entries.remove(&id) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.estimated_bytes);
            self.order.retain(|&x| x != id);
            if !prev.image.ptr_eq(&entry.image) {
                evicted.push(prev.image);
            }
        }

        let incoming_bytes = entry.estimated_bytes;
        while !self.entries.is_empty()
            && (self.entries.len() >= self.max_entries
                || self.total_bytes.saturating_add(incoming_bytes) > self.max_bytes)
        {
            if let Some(old_id) = self.order.pop_front() {
                if let Some(old_entry) = self.entries.remove(&old_id) {
                    self.total_bytes = self.total_bytes.saturating_sub(old_entry.estimated_bytes);
                    evicted.push(old_entry.image);
                }
            } else {
                break;
            }
        }

        self.total_bytes = self.total_bytes.saturating_add(incoming_bytes);
        self.entries.insert(id, entry);
        self.order.push_back(id);
        evicted
    }

    pub fn drain(&mut self) -> Vec<CachedGpuImage> {
        self.order.clear();
        self.order.shrink_to_fit();
        self.total_bytes = 0;
        let drained = self.entries.drain().map(|(_, entry)| entry.image).collect();
        self.entries.shrink_to_fit();
        drained
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

/// Resolves full-resolution image bytes for the main preview canvas, prioritizing `blob_ref`
/// and falling back to `thumb_ref` only when the full blob is absent or unreadable.
fn resolve_full_image_bytes(
    blob_ref: Option<&str>,
    thumb_ref: Option<&str>,
    mut load_blob: impl FnMut(&str) -> Option<Vec<u8>>,
) -> Option<Vec<u8>> {
    blob_ref
        .and_then(&mut load_blob)
        .or_else(|| thumb_ref.and_then(load_blob))
}

impl AppRuntime {
    /// Returns an already warmed image thumbnail from the shared UI-thread LRU cache.
    pub fn cached_image_thumb(&self, id: ClipItemId) -> Option<CachedImageThumb> {
        self.image_cache.borrow_mut().get(id)
    }

    /// Returns an already loaded full-resolution preview image from the dedicated preview LRU.
    pub fn cached_image_full(&self, id: ClipItemId) -> Option<CachedImageThumb> {
        self.full_image_cache.borrow_mut().get(id)
    }

    fn insert_image_cache(&self, id: ClipItemId, entry: CachedImageThumb) {
        let evicted = self.image_cache.borrow_mut().insert(id, entry);
        if !evicted.is_empty() {
            self.evicted_gpu_images.borrow_mut().extend(evicted);
        }
    }

    fn insert_full_image_cache(&self, id: ClipItemId, entry: CachedImageThumb) {
        let evicted = self.full_image_cache.borrow_mut().insert(id, entry);
        if !evicted.is_empty() {
            self.evicted_gpu_images.borrow_mut().extend(evicted);
        }
    }

    /// Takes any [`CachedGpuImage`] handles evicted by the byte-bounded LRU so the UI thread can
    /// drop their GPU textures explicitly via `cx.drop_image`.
    pub fn take_evicted_gpu_images(&self) -> Vec<CachedGpuImage> {
        let mut pending = self.evicted_gpu_images.borrow_mut();
        std::mem::take(&mut *pending)
    }

    /// Enqueues a detached [`CachedGpuImage`] (such as a replaced Data URI or switched preview
    /// bitmap) for explicit GPU sprite atlas eviction on the next UI render frame.
    pub fn enqueue_evicted_gpu_image(&self, image: CachedGpuImage) {
        self.evicted_gpu_images.borrow_mut().push(image);
    }

    /// Requests a coalesced post-render allocator trim once GPUI finishes background PNG decoding.
    pub(crate) fn mark_deferred_allocator_trim(&self) {
        self.deferred_allocator_trim_needed
            .store(true, Ordering::Release);
    }

    /// Consumes a pending post-render allocator trim request.
    pub(crate) fn take_deferred_allocator_trim(&self) -> bool {
        self.deferred_allocator_trim_needed
            .swap(false, Ordering::AcqRel)
    }

    /// Records the active main window display scale factor (in milli-units) for DPR-matched image
    /// preview decoding.
    pub(crate) fn update_display_scale_factor(&self, scale_factor: f32) {
        if scale_factor.is_finite() && scale_factor > 0.0 {
            let milli = (scale_factor.clamp(0.5, 4.0) * 1000.0).round() as u32;
            self.display_scale_milli.store(milli, Ordering::Relaxed);
        }
    }

    /// Returns the last observed active monitor scale factor (`>= 0.5`).
    pub fn display_scale_factor(&self) -> f32 {
        (self.display_scale_milli.load(Ordering::Relaxed) as f32 / 1000.0).clamp(0.5, 4.0)
    }

    /// Returns the DPR-matched longest-edge pixel bound for right-pane fit-to-pane image previews.
    pub fn preview_gpu_max_edge(&self) -> u32 {
        preview_gpu_max_edge_for_scale(self.display_scale_factor())
    }

    /// Computes the quantized GPU longest-edge bucket matching a logical preview container
    /// `(logical_w, logical_h)` on the current display scale factor.
    pub fn preview_gpu_bucket_for_container(&self, logical_w: f32, logical_h: f32) -> u32 {
        preview_gpu_bucket_for_physical_extent(logical_w, logical_h, self.display_scale_factor())
    }

    fn prepare_gpu_bounded_png(
        &self,
        raw_bytes: Vec<u8>,
        fallback_w: u32,
        fallback_h: u32,
        max_edge: u32,
        is_full_res: bool,
    ) -> CachedImageThumb {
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
                    self.platform.system.trim_allocator_caches();
                }
                if estimated_bytes >= DEFERRED_RENDER_TRIM_THRESHOLD_BYTES {
                    self.mark_deferred_allocator_trim();
                }
                return CachedImageThumb {
                    image,
                    orig_w,
                    orig_h,
                    decoded_max_edge: out_w.max(out_h).max(1),
                    estimated_bytes,
                    is_full_res,
                };
            }
            return CachedImageThumb {
                image: CachedGpuImage::Encoded(Arc::new(Image::from_bytes(
                    ImageFormat::Png,
                    Vec::new(),
                ))),
                orig_w,
                orig_h,
                decoded_max_edge: 0,
                estimated_bytes: 0,
                is_full_res,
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
            self.platform.system.trim_allocator_caches();
        }
        let estimated_bytes = estimate_image_memory_bytes(&final_bytes, out_w, out_h);
        if estimated_bytes >= DEFERRED_RENDER_TRIM_THRESHOLD_BYTES {
            self.mark_deferred_allocator_trim();
        }
        CachedImageThumb {
            image: CachedGpuImage::Encoded(Arc::new(Image::from_bytes(
                ImageFormat::Png,
                final_bytes,
            ))),
            orig_w,
            orig_h,
            decoded_max_edge: out_w.max(out_h).max(if was_resized {
                1
            } else {
                orig_w.max(orig_h)
            }),
            estimated_bytes,
            is_full_res,
        }
    }

    /// Releases every LRU-evicted image from GPUI's GPU sprite atlas and asset cache, immediately
    /// returning freed large tile pages back to the OS allocator.
    pub fn flush_evicted_gpu_images(
        &self,
        mut window: Option<&mut gpui_kit::Window>,
        cx: &mut gpui_kit::App,
    ) {
        let evicted = self.take_evicted_gpu_images();
        if evicted.is_empty() {
            return;
        }
        for image in evicted {
            release_gpu_image(image, window.as_deref_mut(), cx);
        }
        self.platform.system.trim_allocator_caches();
    }

    /// Evicts all cached full-resolution preview handles (e.g. when hiding the panel or entering
    /// standby) so large decoded bitmaps never stay resident in RAM/VRAM.
    pub fn drain_full_image_cache(&self) -> Vec<CachedGpuImage> {
        self.full_image_cache.borrow_mut().drain()
    }

    /// Evicts all cached thumbnail and full-preview handles (plus any pending evicted handles)
    /// during idle standby and shrinks backing storage.
    pub fn drain_image_cache(&self) -> Vec<CachedGpuImage> {
        let mut drained = self.image_cache.borrow_mut().drain();
        drained.extend(self.full_image_cache.borrow_mut().drain());
        let mut pending = self.evicted_gpu_images.borrow_mut();
        drained.append(&mut pending);
        pending.shrink_to_fit();
        drained
    }

    /// Loads and caches an image clip's thumbnail handle from a hot [`ClipRowMeta`] projection.
    pub fn warm_image_thumb_from_row(&self, row: &ClipRowMeta) -> Option<CachedImageThumb> {
        self.warm_image_thumb_from_summary(row)
    }

    /// Loads and caches an image clip's thumbnail/blob handle from a summary row so list icons,
    /// right preview pane, and hover popups reuse the exact same decoded GPUI `Arc<Image>`.
    pub fn warm_image_thumb_from_summary(&self, summary: &ClipSummary) -> Option<CachedImageThumb> {
        if summary.kind != ClipKind::Image {
            return None;
        }
        if let Some(hit) = self.cached_image_thumb(summary.id) {
            return Some(hit);
        }
        let meta: serde_json::Value = serde_json::from_str(&summary.meta_json).unwrap_or_default();
        let orig_w = meta["width"].as_u64().unwrap_or(0) as u32;
        let orig_h = meta["height"].as_u64().unwrap_or(0) as u32;

        let bytes = summary
            .thumb_ref
            .as_deref()
            .and_then(|r| self.engine.load_blob_png(r).ok())
            .or_else(|| {
                self.engine
                    .load_cold_clip(summary.id)
                    .ok()
                    .and_then(|it| it.blob_ref)
                    .and_then(|r| self.engine.load_blob_png(r).ok())
            })?;
        let entry = self.prepare_gpu_bounded_png(bytes, orig_w, orig_h, THUMB_GPU_MAX_EDGE, false);
        self.insert_image_cache(summary.id, entry.clone());
        Some(entry)
    }

    /// Resolves a cached or freshly decrypted `CachedImageThumb` by `ClipItemId`.
    pub fn get_or_load_image_thumb(&self, id: ClipItemId) -> Option<CachedImageThumb> {
        if let Some(hit) = self.cached_image_thumb(id) {
            return Some(hit);
        }
        let item = self.engine.load_cold_clip(id).ok()?;
        if item.summary.kind != ClipKind::Image {
            return None;
        }
        let meta: serde_json::Value =
            serde_json::from_str(&item.summary.meta_json).unwrap_or_default();
        let orig_w = meta["width"].as_u64().unwrap_or(0) as u32;
        let orig_h = meta["height"].as_u64().unwrap_or(0) as u32;

        let bytes = item
            .summary
            .thumb_ref
            .as_deref()
            .and_then(|r| self.engine.load_blob_png(r).ok())
            .or_else(|| {
                item.blob_ref
                    .as_deref()
                    .and_then(|r| self.engine.load_blob_png(r).ok())
            })?;
        let entry = self.prepare_gpu_bounded_png(bytes, orig_w, orig_h, THUMB_GPU_MAX_EDGE, false);
        self.insert_image_cache(id, entry.clone());
        Some(entry)
    }

    /// Resolves a preview texture whose decoded longest edge covers `target_edge` physical pixels
    /// (clamped into `[THUMB_GPU_MAX_EDGE, FULL_GPU_MAX_EDGE]`), reusing the active cache entry
    /// whenever it already meets or exceeds `target_edge` (or matches native source dimensions).
    pub fn get_or_load_image_for_bucket(
        &self,
        id: ClipItemId,
        target_edge: u32,
    ) -> Option<CachedImageThumb> {
        let clamped_edge = target_edge.clamp(THUMB_GPU_MAX_EDGE, FULL_GPU_MAX_EDGE);
        if let Some(hit) = self.cached_image_full(id)
            && hit.satisfies_edge(clamped_edge)
        {
            return Some(hit);
        }
        let is_full = clamped_edge >= FULL_GPU_MAX_EDGE;
        self.load_main_image_with_edge_cap(id, clamped_edge, is_full)
    }

    /// Resolves a fit-to-pane main preview texture bounded to the active monitor's physical pixel
    /// density ([`Self::preview_gpu_max_edge`]) so default previews stay 1:1 crisp without
    /// oversampling memory on 1x displays or wasting unified VRAM on Retina displays.
    pub fn get_or_load_image_preview(&self, id: ClipItemId) -> Option<CachedImageThumb> {
        self.get_or_load_image_for_bucket(id, self.preview_gpu_max_edge())
    }

    /// Resolves a high-resolution `CachedImageThumb` bounded by [`FULL_GPU_MAX_EDGE`] (`2048px`)
    /// for `1:1` zoomed inspection and floating desktop stickers. Paste, drag, and save-to-disk
    /// always read the untouched lossless `blob_ref` directly from storage.
    pub fn get_or_load_image_full(&self, id: ClipItemId) -> Option<CachedImageThumb> {
        self.get_or_load_image_for_bucket(id, FULL_GPU_MAX_EDGE)
    }

    fn load_main_image_with_edge_cap(
        &self,
        id: ClipItemId,
        max_edge: u32,
        is_full_res: bool,
    ) -> Option<CachedImageThumb> {
        let item = self.engine.load_cold_clip(id).ok()?;
        if item.summary.kind != ClipKind::Image {
            return None;
        }
        let meta: serde_json::Value =
            serde_json::from_str(&item.summary.meta_json).unwrap_or_default();
        let orig_w = meta["width"].as_u64().unwrap_or(0) as u32;
        let orig_h = meta["height"].as_u64().unwrap_or(0) as u32;

        let bytes = resolve_full_image_bytes(
            item.blob_ref.as_deref(),
            item.summary.thumb_ref.as_deref(),
            |hash| self.engine.load_blob_png(hash).ok(),
        )?;
        let entry = self.prepare_gpu_bounded_png(bytes, orig_w, orig_h, max_edge, is_full_res);
        self.insert_full_image_cache(id, entry.clone());
        Some(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_thumb(estimated_bytes: usize) -> CachedImageThumb {
        CachedImageThumb {
            image: CachedGpuImage::Encoded(Arc::new(Image::from_bytes(
                ImageFormat::Png,
                vec![0_u8; 8],
            ))),
            orig_w: 100,
            orig_h: 100,
            decoded_max_edge: 100,
            estimated_bytes,
            is_full_res: false,
        }
    }

    #[test]
    fn property_preview_gpu_bucket_is_monotone_and_bounded() {
        for &scale in &[1.0_f32, 1.25, 1.5, 2.0, 3.0] {
            let mut prev = 0_u32;
            for &extent in &[120.0_f32, 260.0, 380.0, 520.0, 740.0, 1200.0, 2400.0] {
                let bucket = preview_gpu_bucket_for_physical_extent(extent, extent * 0.6, scale);
                assert!(PREVIEW_GPU_EDGE_BUCKETS.contains(&bucket));
                assert!(bucket >= prev);
                assert!(bucket <= FULL_GPU_MAX_EDGE);
                let phys = (extent * scale).ceil() as u32;
                if phys <= FULL_GPU_MAX_EDGE {
                    assert!(bucket >= phys);
                }
                prev = bucket;
            }
        }
    }

    #[test]
    fn counterexample_cached_thumb_satisfies_edge_triggers_upgrade_only_when_needed() {
        let mut entry = dummy_thumb(1024);
        entry.orig_w = 2400;
        entry.orig_h = 1600;
        entry.decoded_max_edge = 512;
        assert!(entry.satisfies_edge(512));
        assert!(!entry.satisfies_edge(768));
        assert!(!entry.satisfies_edge(1024));

        // Small native images (320x240) never request redundant re-decoding for larger buckets.
        let mut small = dummy_thumb(1024);
        small.orig_w = 320;
        small.orig_h = 240;
        small.decoded_max_edge = 320;
        assert!(small.satisfies_edge(512));
        assert!(small.satisfies_edge(2048));
    }

    #[test]
    fn bounded_image_lru_enforces_byte_budget_and_returns_evicted_handles() {
        let mut cache = BoundedImageLruCache::new(24, 16 * 1024 * 1024);
        let t1 = dummy_thumb(6 * 1024 * 1024);
        let t2 = dummy_thumb(6 * 1024 * 1024);
        let t3 = dummy_thumb(6 * 1024 * 1024);

        let img1 = t1.image.clone();
        let img2 = t2.image.clone();

        assert!(cache.insert(ClipItemId(1), t1).is_empty());
        assert!(cache.insert(ClipItemId(2), t2).is_empty());
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 12 * 1024 * 1024);

        assert!(cache.get(ClipItemId(1)).is_some());

        let evicted = cache.insert(ClipItemId(3), t3);
        assert_eq!(evicted.len(), 1);
        assert!(evicted[0].ptr_eq(&img2));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 12 * 1024 * 1024);

        let huge = dummy_thumb(20 * 1024 * 1024);
        let evicted_all = cache.insert(ClipItemId(4), huge);
        assert_eq!(evicted_all.len(), 2);
        assert!(evicted_all.iter().any(|img| img.ptr_eq(&img1)));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_bytes(), 20 * 1024 * 1024);

        let drained = cache.drain();
        assert_eq!(drained.len(), 1);
        assert!(cache.is_empty());
        assert_eq!(cache.total_bytes(), 0);
    }

    #[test]
    fn bounded_image_lru_enforces_entry_count_cap() {
        let mut cache = BoundedImageLruCache::new(3, MAX_SHARED_IMAGE_BYTES);
        for i in 1..=5 {
            let evicted = cache.insert(ClipItemId(i), dummy_thumb(1024));
            if i <= 3 {
                assert!(evicted.is_empty());
            } else {
                assert_eq!(evicted.len(), 1);
            }
        }
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.total_bytes(), 3072);
    }

    #[test]
    fn png_header_dimension_parser_computes_decoded_rgba_budget() {
        let mut header = Vec::from(&b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR"[..]);
        header.extend_from_slice(&400_u32.to_be_bytes());
        header.extend_from_slice(&300_u32.to_be_bytes());
        assert_eq!(png_dimensions(&header), Some((400, 300)));
        assert_eq!(
            estimate_image_memory_bytes(&header, 1920, 1080),
            400 * 300 * 4 + header.len()
        );
        assert_eq!(estimate_image_memory_bytes(b"raw", 10, 20), 10 * 20 * 4 + 3);
    }

    #[test]
    fn resolve_full_image_bytes_prefers_blob_ref_and_falls_back_to_thumb_ref() {
        let mut requested = Vec::new();
        let bytes = resolve_full_image_bytes(Some("full_hash"), Some("thumb_hash"), |hash| {
            requested.push(hash.to_owned());
            match hash {
                "full_hash" => Some(b"FULL-PNG".to_vec()),
                "thumb_hash" => Some(b"THUMB-PNG".to_vec()),
                _ => None,
            }
        });
        assert_eq!(bytes.as_deref(), Some(b"FULL-PNG".as_slice()));
        assert_eq!(requested, vec!["full_hash".to_owned()]);

        let mut fallback_requested = Vec::new();
        let fallback = resolve_full_image_bytes(Some("missing_full"), Some("thumb_hash"), |hash| {
            fallback_requested.push(hash.to_owned());
            (hash == "thumb_hash").then(|| b"THUMB-PNG".to_vec())
        });
        assert_eq!(fallback.as_deref(), Some(b"THUMB-PNG".as_slice()));
        assert_eq!(
            fallback_requested,
            vec!["missing_full".to_owned(), "thumb_hash".to_owned()]
        );

        let thumb_only = resolve_full_image_bytes(None, Some("thumb_hash"), |hash| {
            (hash == "thumb_hash").then(|| b"THUMB-ONLY".to_vec())
        });
        assert_eq!(thumb_only.as_deref(), Some(b"THUMB-ONLY".as_slice()));
    }

    #[test]
    fn full_image_cache_enforces_strict_entry_and_byte_budget() {
        let mut cache = BoundedImageLruCache::new(MAX_FULL_IMAGE_CACHE, MAX_FULL_IMAGE_BYTES);
        assert!(
            cache
                .insert(ClipItemId(1), dummy_thumb(3 * 1024 * 1024))
                .is_empty()
        );
        assert_eq!(cache.len(), MAX_FULL_IMAGE_CACHE);

        let evicted = cache.insert(ClipItemId(2), dummy_thumb(3 * 1024 * 1024));
        assert_eq!(evicted.len(), 1);
        assert_eq!(cache.len(), MAX_FULL_IMAGE_CACHE);

        let evicted_for_4k = cache.insert(ClipItemId(3), dummy_thumb(16 * 1024 * 1024));
        assert_eq!(evicted_for_4k.len(), 1);
        assert_eq!(cache.len(), 1);

        assert_eq!(cache.drain().len(), 1);
        assert!(cache.is_empty());
        assert_eq!(cache.total_bytes(), 0);
    }

    #[test]
    fn counterexample_gpu_texture_tiers_are_strictly_ordered_and_bounded() {
        const {
            assert!(THUMB_GPU_MAX_EDGE < PREVIEW_GPU_MAX_EDGE);
            assert!(PREVIEW_GPU_MAX_EDGE < FULL_GPU_MAX_EDGE);
            assert!(MAX_FULL_IMAGE_CACHE == 1);
            assert!(THUMB_GPU_MAX_EDGE * THUMB_GPU_MAX_EDGE * 4 <= 64 * 1024);
        }
        // A 16:9 800x450 fit preview stays well under 1.5 MiB decoded RGBA (vs 8.3 MiB at 1080p
        // and 33.2 MiB at 4K).
        let preview_rgba = (PREVIEW_GPU_MAX_EDGE as usize) * 450 * 4;
        assert!(preview_rgba < 1_500_000);
    }

    #[test]
    fn counterexample_compressed_large_png_downscale_still_triggers_allocator_trim() {
        // A highly compressible 1600x1000 screenshot PNG can be only ~120 KiB on disk yet
        // expands to a 6.4 MiB RGBA buffer during downscaling; allocator trim must fire so
        // macOS MALLOC_LARGE_REUSABLE pages are returned promptly.
        assert!(should_trim_allocator_after_image_decode(
            120 * 1024,
            1600,
            1000,
            true
        ));
        // Unresized icons or tiny thumbnails must never pay allocator-trim overhead.
        assert!(!should_trim_allocator_after_image_decode(
            120 * 1024,
            1600,
            1000,
            false
        ));
        assert!(!should_trim_allocator_after_image_decode(
            8 * 1024,
            128,
            128,
            true
        ));
    }

    #[test]
    fn property_allocator_trim_predicate_is_monotone_and_overflow_safe() {
        let raw_samples = [0usize, 16 * 1024, 256 * 1024, 1024 * 1024];
        let dim_samples = [0u32, 64, 256, 362, 512, 1600, u32::MAX];
        for &raw_len in &raw_samples {
            for &w in &dim_samples {
                for &h in &dim_samples {
                    assert!(!should_trim_allocator_after_image_decode(
                        raw_len, w, h, false
                    ));
                    let base = should_trim_allocator_after_image_decode(raw_len, w, h, true);
                    if base {
                        assert!(should_trim_allocator_after_image_decode(
                            raw_len.saturating_add(1024),
                            w,
                            h,
                            true
                        ));
                        assert!(should_trim_allocator_after_image_decode(
                            raw_len,
                            w.saturating_add(1),
                            h,
                            true
                        ));
                        assert!(should_trim_allocator_after_image_decode(
                            raw_len,
                            w,
                            h.saturating_add(1),
                            true
                        ));
                    }
                }
            }
        }
    }

    #[test]
    fn counterexample_preview_edge_matches_display_scale_and_stays_monotone() {
        assert_eq!(preview_gpu_max_edge_for_scale(1.0), PREVIEW_GPU_MAX_EDGE_1X);
        assert_eq!(
            preview_gpu_max_edge_for_scale(1.25),
            PREVIEW_GPU_MAX_EDGE_1X
        );
        assert_eq!(
            preview_gpu_max_edge_for_scale(1.5),
            PREVIEW_GPU_MAX_EDGE_1_5X
        );
        assert_eq!(preview_gpu_max_edge_for_scale(2.0), PREVIEW_GPU_MAX_EDGE);
        assert_eq!(preview_gpu_max_edge_for_scale(0.0), PREVIEW_GPU_MAX_EDGE);
        assert_eq!(
            preview_gpu_max_edge_for_scale(f32::NAN),
            PREVIEW_GPU_MAX_EDGE
        );

        let scales = [0.5_f32, 1.0, 1.25, 1.5, 1.75, 2.0, 3.0];
        for pair in scales.windows(2) {
            assert!(
                preview_gpu_max_edge_for_scale(pair[0]) <= preview_gpu_max_edge_for_scale(pair[1])
            );
        }
    }
}
