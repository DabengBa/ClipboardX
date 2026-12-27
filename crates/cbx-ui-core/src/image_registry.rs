//! Dual-bounded (entry count + decoded RGBA byte budget) UI-thread LRU image caches
//! separating list thumbnails (`thumb_ref`) from full-resolution main preview and sticker
//! bitmaps (`blob_ref`, or the local image file a file clip points at), with explicit GPU sprite
//! atlas eviction.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use cbx_domain::{ClipItem, ClipItemId, ClipKind, ClipSummary};
use cbx_platform_shared::{
    EncodedImageFormat, PreviewableImageFile, dimensions_within_decode_budget,
};
use gpui_kit::{Image, ImageFormat, ImageSource, RenderImage};
use image::{Frame, RgbaImage};

use cbx_ipc::host::{DesktopPort, HistoryQueryPort};

/// Maximum longest-edge pixel bound for shared thumbnail cache textures (`256px` matches the
/// stored `thumb_ref` thumbnail size 1:1 with zero CPU downscaling and `<= 256 KiB` RGBA).
pub const THUMB_GPU_MAX_EDGE: u32 = 256;
/// Maximum longest-edge pixel bound for on-demand full-resolution inspection (`1:1` / zoomed
/// view in dual-pane mode) and floating desktop stickers.
pub const FULL_GPU_MAX_EDGE: u32 = 2048;

/// Determines whether an image preview loads from the lightweight thumbnail cache (`thumb_ref`)
/// or decodes the full-resolution payload (`primary_blob_ref`) on demand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImagePreviewLoadTier {
    /// Reuse the shared thumbnail cache (`thumb_ref`) without decoding the full blob.
    ThumbnailCacheOnly,
    /// Decode the full-resolution image (`primary_blob_ref`) into the single-slot full cache.
    FullResolutionOnDemand,
}

/// Resolves the image loading tier for panel previews.
///
/// Slim mode always stays on [`ImagePreviewLoadTier::ThumbnailCacheOnly`]. Dual-pane mode also
/// uses the thumbnail cache during normal fit-to-pane browsing and only promotes to
/// [`ImagePreviewLoadTier::FullResolutionOnDemand`] when the user explicitly inspects the full
/// image (`1:1` / zoomed view).
pub const fn resolve_image_preview_load_tier(
    is_slim: bool,
    viewing_actual_size: bool,
) -> ImagePreviewLoadTier {
    if !is_slim && viewing_actual_size {
        ImagePreviewLoadTier::FullResolutionOnDemand
    } else {
        ImagePreviewLoadTier::ThumbnailCacheOnly
    }
}

/// Decoded source RGBA byte threshold above which downscaling trims allocator caches immediately.
const LARGE_IMAGE_DECODED_TRIM_THRESHOLD_BYTES: usize = 512 * 1024;
/// Encoded payload threshold above which downscaling trims allocator caches even when dimensions
/// are unavailable from header metadata.
const LARGE_IMAGE_RAW_TRIM_THRESHOLD_BYTES: usize = 256 * 1024;
/// Decoded cache-entry threshold above which a coalesced post-render allocator trim is scheduled
/// to reclaim transient heap pages left by GPUI's background `ImageDecoder`.
pub(crate) const DEFERRED_RENDER_TRIM_THRESHOLD_BYTES: usize = 64 * 1024;

pub const MAX_SHARED_IMAGE_CACHE: usize = 16;
/// Upper bound on decoded RGBA texture + encoded byte budget retained by the shared thumbnail LRU (`4 MiB`).
pub const MAX_SHARED_IMAGE_BYTES: usize = 4 * 1024 * 1024;
/// Strict entry cap for the dedicated full-resolution image cache (only one active inspection).
pub const MAX_FULL_IMAGE_CACHE: usize = 1;
/// Upper bound on decoded RGBA texture + encoded byte budget for the active full-resolution image (`4 MiB`).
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
/// re-decoding; animated GIFs fall back to [`Self::Encoded`] to preserve frames.
#[derive(Clone)]
pub enum CachedGpuImage {
    Render(Arc<RenderImage>),
    Encoded(Arc<EncodedGpuImage>),
}

pub struct EncodedGpuImage {
    image: Arc<Image>,
    // Keep the same pixels available to active consumers after GPUI's asset is evicted.
    rendered: OnceLock<Arc<RenderImage>>,
}

impl CachedGpuImage {
    pub fn from_encoded_bytes(format: ImageFormat, bytes: Vec<u8>) -> Self {
        Self::Encoded(Arc::new(EncodedGpuImage {
            image: Arc::new(Image::from_bytes(format, bytes)),
            rendered: OnceLock::new(),
        }))
    }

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
            Self::Encoded(encoded_img) => ImageSource::Custom(Arc::new(move |window, cx| {
                let rendered = match encoded_img.rendered.get() {
                    Some(rendered) => rendered,
                    None => {
                        let decoded =
                            Arc::clone(&encoded_img.image).use_render_image(window, cx)?;
                        encoded_img.rendered.get_or_init(|| decoded)
                    }
                };
                Some(Ok(Arc::clone(rendered)))
            })),
        }
    }
}

impl EncodedGpuImage {
    fn rendered(&self) -> Option<Arc<RenderImage>> {
        self.rendered.get().cloned()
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
            if let Some(rendered) = encoded_img.rendered() {
                cx.drop_image(rendered, window);
            }
            Arc::clone(&encoded_img.image).remove_asset(cx);
        }
    }
}

/// Cached GPUI image handle plus original pixel dimensions and estimated decoded byte footprint
/// shared across list thumbnails, fit-to-pane previews, hover popups, and full-res inspections.
#[derive(Clone)]
pub struct CachedImageThumb {
    pub image: CachedGpuImage,
    pub orig_w: u32,
    pub orig_h: u32,
    pub estimated_bytes: usize,
    pub is_full_res: bool,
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

    /// Admits entries that fit the cache, returning displaced handles for atlas release.
    /// Oversized entries remain owned by the requesting view.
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
        if incoming_bytes > self.max_bytes {
            return evicted;
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= self.max_entries
                || self.total_bytes > self.max_bytes - incoming_bytes)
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

/// Resolved bytes for a full-resolution preview request together with whether the returned bytes
/// represent the authoritative image (`true`) or a transient thumbnail fallback (`false`) when
/// `blob_ref` existed but could not be read.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ResolvedFullImageBytes {
    pub(crate) bytes: Vec<u8>,
    pub(crate) is_full_res: bool,
}

/// Resolves full-resolution image bytes for the main preview canvas, prioritizing `blob_ref`
/// and falling back to `thumb_ref` only when the full blob is absent or unreadable. When
/// `blob_ref` is present yet temporarily unreadable, the returned fallback carries
/// `is_full_res = false` so callers never poison the full-resolution cache with a thumbnail.
pub(crate) fn resolve_full_image_bytes(
    blob_ref: Option<&str>,
    thumb_ref: Option<&str>,
    mut load_blob: impl FnMut(&str) -> Option<Vec<u8>>,
) -> Option<ResolvedFullImageBytes> {
    if let Some(primary) = blob_ref {
        if let Some(bytes) = load_blob(primary) {
            return Some(ResolvedFullImageBytes {
                bytes,
                is_full_res: true,
            });
        }
        return thumb_ref
            .and_then(load_blob)
            .map(|bytes| ResolvedFullImageBytes {
                bytes,
                is_full_res: false,
            });
    }
    thumb_ref
        .and_then(load_blob)
        .map(|bytes| ResolvedFullImageBytes {
            bytes,
            is_full_res: true,
        })
}

/// Maps a sniffed local image container onto the matching GPUI decoder format.
pub(crate) const fn gpui_image_format(format: EncodedImageFormat) -> ImageFormat {
    match format {
        EncodedImageFormat::Png => ImageFormat::Png,
        EncodedImageFormat::Jpeg => ImageFormat::Jpeg,
        EncodedImageFormat::Webp => ImageFormat::Webp,
        EncodedImageFormat::Gif => ImageFormat::Gif,
        EncodedImageFormat::Bmp => ImageFormat::Bmp,
    }
}

/// Sniffs the container format and pixel dimensions directly from in-memory image bytes and
/// validates them against anti-OOM decode bounds before handing bytes to GPUI or decoding.
pub(crate) fn probe_encoded_image_header(bytes: &[u8]) -> Option<(EncodedImageFormat, u32, u32)> {
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let format = match reader.format()? {
        image::ImageFormat::Png => EncodedImageFormat::Png,
        image::ImageFormat::Jpeg => EncodedImageFormat::Jpeg,
        image::ImageFormat::WebP => EncodedImageFormat::Webp,
        image::ImageFormat::Gif => EncodedImageFormat::Gif,
        image::ImageFormat::Bmp => EncodedImageFormat::Bmp,
        _ => return None,
    };
    let (width, height) = reader.into_dimensions().ok()?;
    dimensions_within_decode_budget(width, height).then_some((format, width, height))
}

/// UI-thread image cache component owned by [`ImageRegistry`]: two byte-bounded LRU tiers plus the
/// pending GPU sprite-atlas eviction queue and the coalesced post-render allocator trim flag.
pub struct ImageCacheState {
    pub image_cache: RefCell<BoundedImageLruCache>,
    pub full_image_cache: RefCell<BoundedImageLruCache>,
    pub evicted_gpu_images: RefCell<Vec<CachedGpuImage>>,
    pub deferred_allocator_trim_needed: AtomicBool,
}

impl ImageCacheState {
    pub fn new() -> Self {
        Self {
            image_cache: RefCell::new(BoundedImageLruCache::new(
                MAX_SHARED_IMAGE_CACHE,
                MAX_SHARED_IMAGE_BYTES,
            )),
            full_image_cache: RefCell::new(BoundedImageLruCache::new(
                MAX_FULL_IMAGE_CACHE,
                MAX_FULL_IMAGE_BYTES,
            )),
            evicted_gpu_images: RefCell::new(Vec::new()),
            deferred_allocator_trim_needed: AtomicBool::new(false),
        }
    }
}

impl Default for ImageCacheState {
    fn default() -> Self {
        Self::new()
    }
}

/// UI-thread image caches for list thumbnails, the main preview and stickers, loading through
/// the history service and returning freed allocator pages through the desktop port.
pub struct ImageRegistry {
    state: ImageCacheState,
    history: Arc<dyn HistoryQueryPort>,
    desktop: Arc<dyn DesktopPort>,
}

impl ImageRegistry {
    /// Creates empty caches backed by history queries and desktop.
    pub fn new(history: Arc<dyn HistoryQueryPort>, desktop: Arc<dyn DesktopPort>) -> Self {
        Self {
            state: ImageCacheState::default(),
            history,
            desktop,
        }
    }

    /// Returns an already warmed image thumbnail from the shared UI-thread LRU cache.
    pub fn cached_image_thumb(&self, id: ClipItemId) -> Option<CachedImageThumb> {
        self.state.image_cache.borrow_mut().get(id)
    }

    /// Returns an already loaded full-resolution preview image from the dedicated preview LRU.
    pub fn cached_image_full(&self, id: ClipItemId) -> Option<CachedImageThumb> {
        self.state.full_image_cache.borrow_mut().get(id)
    }

    /// Binds an already off-thread decoded thumbnail into the bounded UI-thread LRU cache.
    pub fn insert_decoded_image_thumb(
        &self,
        id: ClipItemId,
        ready: crate::image_decode::DecodedImageReady,
    ) -> CachedImageThumb {
        if ready.needs_deferred_trim {
            self.mark_deferred_allocator_trim();
        }
        let entry = ready.entry;
        self.insert_image_cache(id, entry.clone());
        entry
    }

    /// Binds an already off-thread decoded image into the full-resolution tier when `is_full_res`
    /// is true (or returns a transient fallback without poisoning the full cache).
    pub fn insert_decoded_image_full(
        &self,
        id: ClipItemId,
        ready: crate::image_decode::DecodedImageReady,
    ) -> CachedImageThumb {
        if ready.needs_deferred_trim {
            self.mark_deferred_allocator_trim();
        }
        let entry = ready.entry;
        if entry.is_full_res {
            self.insert_full_image_cache(id, entry.clone());
        }
        entry
    }

    fn insert_image_cache(&self, id: ClipItemId, entry: CachedImageThumb) {
        let evicted = self.state.image_cache.borrow_mut().insert(id, entry);
        if !evicted.is_empty() {
            self.state.evicted_gpu_images.borrow_mut().extend(evicted);
        }
    }

    fn insert_full_image_cache(&self, id: ClipItemId, entry: CachedImageThumb) {
        let evicted = self.state.full_image_cache.borrow_mut().insert(id, entry);
        if !evicted.is_empty() {
            self.state.evicted_gpu_images.borrow_mut().extend(evicted);
        }
    }

    /// Takes any [`CachedGpuImage`] handles evicted by the byte-bounded LRU so the UI thread can
    /// drop their GPU textures explicitly via `cx.drop_image`.
    pub fn take_evicted_gpu_images(&self) -> Vec<CachedGpuImage> {
        let mut pending = self.state.evicted_gpu_images.borrow_mut();
        std::mem::take(&mut *pending)
    }

    /// Enqueues a detached [`CachedGpuImage`] (such as a replaced Data URI or switched preview
    /// bitmap) for explicit GPU sprite atlas eviction on the next UI render frame.
    pub fn enqueue_evicted_gpu_image(&self, image: CachedGpuImage) {
        self.state.evicted_gpu_images.borrow_mut().push(image);
    }

    /// Requests a coalesced post-render allocator trim once GPUI finishes background PNG decoding.
    pub fn mark_deferred_allocator_trim(&self) {
        self.state
            .deferred_allocator_trim_needed
            .store(true, Ordering::Release);
    }

    /// Consumes a pending post-render allocator trim request.
    pub fn take_deferred_allocator_trim(&self) -> bool {
        self.state
            .deferred_allocator_trim_needed
            .swap(false, Ordering::AcqRel)
    }

    fn prepare_gpu_bounded_png(
        &self,
        raw_bytes: Vec<u8>,
        fallback_w: u32,
        fallback_h: u32,
        max_edge: u32,
        is_full_res: bool,
    ) -> CachedImageThumb {
        let ready = crate::image_decode::decode_gpu_bounded_png_off_thread(
            raw_bytes,
            fallback_w,
            fallback_h,
            max_edge,
            is_full_res,
            self.desktop.as_ref(),
        );
        if ready.needs_deferred_trim {
            self.mark_deferred_allocator_trim();
        }
        ready.entry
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
        self.desktop.trim_allocator_caches();
    }

    /// Evicts all cached full-resolution preview handles (e.g. when hiding the panel or entering
    /// standby) so large decoded bitmaps never stay resident in RAM/VRAM.
    pub fn drain_full_image_cache(&self) -> Vec<CachedGpuImage> {
        self.state.full_image_cache.borrow_mut().drain()
    }

    /// Evicts all cached thumbnail and full-preview handles (plus any pending evicted handles)
    /// during idle standby and shrinks backing storage.
    pub fn drain_image_cache(&self) -> Vec<CachedGpuImage> {
        let mut drained = self.state.image_cache.borrow_mut().drain();
        drained.extend(self.state.full_image_cache.borrow_mut().drain());
        let mut pending = self.state.evicted_gpu_images.borrow_mut();
        drained.append(&mut pending);
        pending.shrink_to_fit();
        drained
    }

    /// Loads and caches an image clip's thumbnail handle from a hot [`ClipRowMeta`] projection.
    pub fn warm_image_thumb_from_row(&self, row: &ClipSummary) -> Option<CachedImageThumb> {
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
            .and_then(|r| self.history.load_blob_png(r.to_owned()).ok())
            .or_else(|| {
                self.history
                    .load_cold_clip(summary.id)
                    .ok()
                    .and_then(|it| it.primary_blob_ref().map(str::to_owned))
                    .and_then(|r| self.history.load_blob_png(r.to_owned()).ok())
            })?;
        let entry = self.prepare_gpu_bounded_png(bytes, orig_w, orig_h, THUMB_GPU_MAX_EDGE, false);
        self.insert_image_cache(summary.id, entry.clone());
        Some(entry)
    }

    /// Loads and caches an image clip's thumbnail handle from an already-loaded [`ClipItem`]
    /// without re-querying SQLite, strictly reading `thumb_ref` first and falling back to
    /// `primary_blob_ref` only for legacy records without a stored thumbnail.
    pub fn warm_image_thumb_from_item(&self, item: &ClipItem) -> Option<CachedImageThumb> {
        if item.summary.kind != ClipKind::Image {
            return None;
        }
        let id = item.summary.id;
        if let Some(hit) = self.cached_image_thumb(id) {
            return Some(hit);
        }
        let meta: serde_json::Value =
            serde_json::from_str(&item.summary.meta_json).unwrap_or_default();
        let orig_w = meta["width"].as_u64().unwrap_or(0) as u32;
        let orig_h = meta["height"].as_u64().unwrap_or(0) as u32;

        let bytes = item
            .summary
            .thumb_ref
            .as_deref()
            .and_then(|r| self.history.load_blob_png(r.to_owned()).ok())
            .or_else(|| {
                item.primary_blob_ref()
                    .and_then(|r| self.history.load_blob_png(r.to_owned()).ok())
            })?;
        let entry = self.prepare_gpu_bounded_png(bytes, orig_w, orig_h, THUMB_GPU_MAX_EDGE, false);
        self.insert_image_cache(id, entry.clone());
        Some(entry)
    }

    /// Resolves a cached or freshly decrypted thumbnail [`CachedImageThumb`] by `ClipItemId`.
    pub fn get_or_load_image_thumb(&self, id: ClipItemId) -> Option<CachedImageThumb> {
        if let Some(hit) = self.cached_image_thumb(id) {
            return Some(hit);
        }
        let item = self.history.load_cold_clip(id).ok()?;
        self.warm_image_thumb_from_item(&item)
    }

    /// Resolves a high-resolution [`CachedImageThumb`] bounded by [`FULL_GPU_MAX_EDGE`] (`2048px`)
    /// from an already-loaded [`ClipItem`] for explicit dual-pane full-image inspection.
    pub fn get_or_load_image_full_from_item(&self, item: &ClipItem) -> Option<CachedImageThumb> {
        if item.summary.kind != ClipKind::Image {
            return None;
        }
        let id = item.summary.id;
        if let Some(hit) = self.cached_image_full(id)
            && hit.is_full_res
        {
            return Some(hit);
        }
        let meta: serde_json::Value =
            serde_json::from_str(&item.summary.meta_json).unwrap_or_default();
        let orig_w = meta["width"].as_u64().unwrap_or(0) as u32;
        let orig_h = meta["height"].as_u64().unwrap_or(0) as u32;

        let resolved = resolve_full_image_bytes(
            item.primary_blob_ref(),
            item.summary.thumb_ref.as_deref(),
            |hash| self.history.load_blob_png(hash.to_owned()).ok(),
        )?;
        let max_edge = if resolved.is_full_res {
            FULL_GPU_MAX_EDGE
        } else {
            THUMB_GPU_MAX_EDGE
        };
        let entry = self.prepare_gpu_bounded_png(
            resolved.bytes,
            orig_w,
            orig_h,
            max_edge,
            resolved.is_full_res,
        );
        if entry.is_full_res {
            self.insert_full_image_cache(id, entry.clone());
        }
        Some(entry)
    }

    /// Resolves a high-resolution [`CachedImageThumb`] bounded by [`FULL_GPU_MAX_EDGE`] (`2048px`)
    /// for explicit dual-pane `1:1` inspection and floating desktop stickers. Paste, drag, and
    /// save-to-disk always read the untouched lossless `blob_ref` directly from storage.
    pub fn get_or_load_image_full(&self, id: ClipItemId) -> Option<CachedImageThumb> {
        if let Some(hit) = self.cached_image_full(id)
            && hit.is_full_res
        {
            return Some(hit);
        }
        let item = self.history.load_cold_clip(id).ok()?;
        self.get_or_load_image_full_from_item(&item)
    }

    /// Resolves a preview texture for a `Files` clip pointing at a single local image file under
    /// the same [`ImagePreviewLoadTier`] cache hierarchy as `ClipKind::Image`:
    /// - [`ImagePreviewLoadTier::ThumbnailCacheOnly`] populates the shared `image_cache` bounded
    ///   at [`THUMB_GPU_MAX_EDGE`] (`256px`), keeping dual-pane fit browsing lightweight.
    /// - [`ImagePreviewLoadTier::FullResolutionOnDemand`] populates the single-slot
    ///   `full_image_cache` bounded at [`FULL_GPU_MAX_EDGE`] (`2048px`) for `1:1` inspection.
    ///
    /// Files already within the tier's edge bound are handed to GPUI in their original encoding
    /// (preserving animated GIFs with zero re-encoding); oversized files downscale into direct
    /// BGRA (or PNG fallback). Returns `None` if the file can no longer be read or decoded.
    pub fn get_or_load_file_image_for_tier(
        &self,
        id: ClipItemId,
        file: &PreviewableImageFile,
        tier: ImagePreviewLoadTier,
    ) -> Option<CachedImageThumb> {
        match tier {
            ImagePreviewLoadTier::ThumbnailCacheOnly => {
                if let Some(hit) = self.cached_image_thumb(id) {
                    return Some(hit);
                }
            }
            ImagePreviewLoadTier::FullResolutionOnDemand => {
                if let Some(hit) = self.cached_image_full(id)
                    && hit.is_full_res
                {
                    return Some(hit);
                }
            }
        }
        let ready = crate::image_decode::load_file_image_for_tier_off_thread(
            file,
            tier,
            self.desktop.as_ref(),
        )?;
        match tier {
            ImagePreviewLoadTier::ThumbnailCacheOnly => {
                Some(self.insert_decoded_image_thumb(id, ready))
            }
            ImagePreviewLoadTier::FullResolutionOnDemand => {
                Some(self.insert_decoded_image_full(id, ready))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_thumb(estimated_bytes: usize) -> CachedImageThumb {
        CachedImageThumb {
            image: CachedGpuImage::from_encoded_bytes(ImageFormat::Png, vec![0_u8; 8]),
            orig_w: 100,
            orig_h: 100,
            estimated_bytes,
            is_full_res: false,
        }
    }

    #[gpui_kit::test]
    fn encoded_release_cancels_pending_decode_and_preserves_gif_frames(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::prelude::*;
        use gpui_kit::{Render, VisualTestContext, div, img, px, size};
        use image::codecs::gif::GifEncoder;

        struct Surface(Option<CachedGpuImage>);
        impl Render for Surface {
            fn render(
                &mut self,
                _: &mut gpui_kit::Window,
                _: &mut gpui_kit::Context<'_, Self>,
            ) -> impl gpui_kit::IntoElement {
                div().children(self.0.clone().map(|image| img(image.into_image_source())))
            }
        }

        let mut bytes = Vec::new();
        GifEncoder::new(&mut bytes)
            .encode_frames(
                [0, 255].map(|red| {
                    Frame::new(RgbaImage::from_pixel(1, 1, image::Rgba([red, 0, 0, 255])))
                }),
            )
            .expect("encode GIF fixture");
        let image = CachedGpuImage::from_encoded_bytes(ImageFormat::Gif, bytes);
        let CachedGpuImage::Encoded(encoded) = &image else {
            panic!("expected encoded fixture");
        };
        let window = cx.open_window(size(px(100.), px(100.)), |_, _| Surface(None));
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        vcx.update(|window, cx| {
            release_gpu_image(image.clone(), Some(window), cx);
            assert!(!encoded.image.is_asset_cached(cx));
        });
        window
            .update(cx, |surface, _, cx| {
                surface.0 = Some(image.clone());
                cx.notify();
            })
            .expect("window remains open");
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(encoded.image.is_asset_cached(cx));
        });
        window
            .update(cx, |surface, window, cx| {
                surface.0 = None;
                cx.notify();
                release_gpu_image(image.clone(), Some(window), cx);
                assert!(!encoded.image.is_asset_cached(cx));
            })
            .expect("window remains open");
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert!(!encoded.image.is_asset_cached(cx));
            assert!(encoded.rendered().is_none());
        });
        let second = cx.open_window(size(px(100.), px(100.)), |_, _| {
            Surface(Some(image.clone()))
        });
        let mut second_vcx = VisualTestContext::from_window(second.into(), cx);
        second_vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(encoded.image.is_asset_cached(cx));
            assert!(encoded.rendered().is_none());
            release_gpu_image(image.clone(), Some(window), cx);
            assert!(!encoded.image.is_asset_cached(cx));
        });
        second_vcx.run_until_parked();
        assert!(
            encoded.rendered().is_some(),
            "a visible peer redraws after cancellation"
        );
        window
            .update(cx, |surface, _, cx| {
                surface.0 = Some(image.clone());
                cx.notify();
            })
            .expect("window remains open");
        vcx.run_until_parked();
        let rendered = vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let gif = encoded.rendered().expect("decoded GIF");
            assert_eq!(gif.frame_count(), 2);
            release_gpu_image(image.clone(), Some(window), cx);
            assert!(!encoded.image.is_asset_cached(cx));
            Arc::downgrade(&gif)
        });
        second_vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(!encoded.image.is_asset_cached(cx));
            assert!(std::sync::Weak::ptr_eq(
                &rendered,
                &Arc::downgrade(&encoded.rendered().expect("second window shares GIF"),)
            ));
        });
        for handle in [window, second] {
            handle
                .update(cx, |surface, _, cx| {
                    surface.0 = None;
                    cx.notify();
                })
                .expect("window remains open");
        }
        drop(image);
        vcx.run_until_parked();
        assert!(rendered.upgrade().is_none());
    }

    #[test]
    fn property_preview_load_tier_only_loads_full_in_dual_actual_size_mode() {
        for is_slim in [false, true] {
            for viewing_actual_size in [false, true] {
                let tier = resolve_image_preview_load_tier(is_slim, viewing_actual_size);
                if !is_slim && viewing_actual_size {
                    assert_eq!(tier, ImagePreviewLoadTier::FullResolutionOnDemand);
                } else {
                    assert_eq!(tier, ImagePreviewLoadTier::ThumbnailCacheOnly);
                }
            }
        }
    }

    #[test]
    fn counterexample_slim_mode_never_promotes_to_full_resolution() {
        assert_eq!(
            resolve_image_preview_load_tier(true, false),
            ImagePreviewLoadTier::ThumbnailCacheOnly
        );
        assert_eq!(
            resolve_image_preview_load_tier(true, true),
            ImagePreviewLoadTier::ThumbnailCacheOnly
        );
        assert_eq!(
            resolve_image_preview_load_tier(false, false),
            ImagePreviewLoadTier::ThumbnailCacheOnly
        );
        assert_eq!(
            resolve_image_preview_load_tier(false, true),
            ImagePreviewLoadTier::FullResolutionOnDemand
        );
    }

    #[test]
    fn bounded_image_lru_enforces_byte_budget_and_returns_evicted_handles() {
        let mut cache = BoundedImageLruCache::new(24, 16 * 1024 * 1024);
        let t1 = dummy_thumb(6 * 1024 * 1024);
        let t2 = dummy_thumb(6 * 1024 * 1024);
        let t3 = dummy_thumb(6 * 1024 * 1024);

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
        assert!(cache.insert(ClipItemId(4), huge).is_empty());
        assert!(cache.get(ClipItemId(4)).is_none());
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 12 * 1024 * 1024);

        let drained = cache.drain();
        assert_eq!(drained.len(), 2);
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
    fn resolve_full_image_bytes_prefers_blob_ref_and_marks_transient_thumb_fallback() {
        let mut requested = Vec::new();
        let resolved = resolve_full_image_bytes(Some("full_hash"), Some("thumb_hash"), |hash| {
            requested.push(hash.to_owned());
            match hash {
                "full_hash" => Some(b"FULL-PNG".to_vec()),
                "thumb_hash" => Some(b"THUMB-PNG".to_vec()),
                _ => None,
            }
        });
        assert_eq!(
            resolved,
            Some(ResolvedFullImageBytes {
                bytes: b"FULL-PNG".to_vec(),
                is_full_res: true,
            })
        );
        assert_eq!(requested, vec!["full_hash".to_owned()]);

        let mut fallback_requested = Vec::new();
        let fallback = resolve_full_image_bytes(Some("missing_full"), Some("thumb_hash"), |hash| {
            fallback_requested.push(hash.to_owned());
            (hash == "thumb_hash").then(|| b"THUMB-PNG".to_vec())
        });
        assert_eq!(
            fallback,
            Some(ResolvedFullImageBytes {
                bytes: b"THUMB-PNG".to_vec(),
                is_full_res: false,
            })
        );
        assert_eq!(
            fallback_requested,
            vec!["missing_full".to_owned(), "thumb_hash".to_owned()]
        );

        let thumb_only = resolve_full_image_bytes(None, Some("thumb_hash"), |hash| {
            (hash == "thumb_hash").then(|| b"THUMB-ONLY".to_vec())
        });
        assert_eq!(
            thumb_only,
            Some(ResolvedFullImageBytes {
                bytes: b"THUMB-ONLY".to_vec(),
                is_full_res: true,
            })
        );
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
        assert!(evicted_for_4k.is_empty());
        assert!(cache.get(ClipItemId(3)).is_none());
        assert_eq!(cache.len(), 1);

        assert_eq!(cache.drain().len(), 1);
        assert!(cache.is_empty());
        assert_eq!(cache.total_bytes(), 0);
    }

    #[test]
    fn counterexample_gpu_texture_tiers_are_strictly_ordered_and_bounded() {
        const {
            assert!(THUMB_GPU_MAX_EDGE == 256);
            assert!(THUMB_GPU_MAX_EDGE < FULL_GPU_MAX_EDGE);
            assert!(MAX_FULL_IMAGE_CACHE == 1);
            assert!(THUMB_GPU_MAX_EDGE * THUMB_GPU_MAX_EDGE * 4 <= 256 * 1024);
            assert!(
                MAX_SHARED_IMAGE_CACHE
                    * (THUMB_GPU_MAX_EDGE as usize)
                    * (THUMB_GPU_MAX_EDGE as usize)
                    * 4
                    <= MAX_SHARED_IMAGE_BYTES
            );
        }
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
    fn file_image_follows_preview_load_tiers_and_shares_cache_budgets() {
        let dir = cbx_host::test_support::IsolatedTestDir::new("file_image_tier_cache");
        let Some(runtime) = cbx_host::test_support::build_test_runtime(&dir) else {
            return;
        };
        let images = ImageRegistry::new(runtime.history(), runtime.desktop());

        let large_path = dir.path().join("wide-shot.png");
        let large_img = RgbaImage::from_pixel(2400, 1200, image::Rgba([30, 80, 160, 255]));
        assert!(
            large_img
                .save_with_format(&large_path, image::ImageFormat::Png)
                .is_ok()
        );
        let Some(probed) = cbx_platform_shared::probe_previewable_image_file(&large_path) else {
            panic!("expected 2400x1200 local PNG to pass probe");
        };
        assert_eq!((probed.width, probed.height), (2400, 1200));

        let file_clip_id = ClipItemId(7001);
        let Some(thumb_tier) = images.get_or_load_file_image_for_tier(
            file_clip_id,
            &probed,
            ImagePreviewLoadTier::ThumbnailCacheOnly,
        ) else {
            panic!("expected thumbnail-tier file image load to succeed");
        };
        assert_eq!((thumb_tier.orig_w, thumb_tier.orig_h), (2400, 1200));
        assert!(!thumb_tier.is_full_res);
        assert!(
            thumb_tier.estimated_bytes
                <= (THUMB_GPU_MAX_EDGE as usize) * (THUMB_GPU_MAX_EDGE as usize) * 4,
            "thumbnail-tier file image must be downscaled to THUMB_GPU_MAX_EDGE budget"
        );
        assert!(images.cached_image_thumb(file_clip_id).is_some());
        assert!(images.cached_image_full(file_clip_id).is_none());

        // Re-requesting thumbnail tier hits the shared thumbnail LRU without re-decoding.
        let Some(thumb_hit) = images.get_or_load_file_image_for_tier(
            file_clip_id,
            &probed,
            ImagePreviewLoadTier::ThumbnailCacheOnly,
        ) else {
            panic!("expected cached thumbnail-tier hit");
        };
        assert!(thumb_hit.image.ptr_eq(&thumb_tier.image));

        // An oversized inspection retains its pixels through the caller, outside the reusable LRU.
        let Some(full_res) = images.get_or_load_file_image_for_tier(
            file_clip_id,
            &probed,
            ImagePreviewLoadTier::FullResolutionOnDemand,
        ) else {
            panic!("expected full-res file image load to succeed");
        };
        assert!(full_res.is_full_res);
        assert!(
            full_res.estimated_bytes
                <= (FULL_GPU_MAX_EDGE as usize) * (FULL_GPU_MAX_EDGE as usize) * 4
        );
        assert!(full_res.estimated_bytes > MAX_FULL_IMAGE_BYTES);
        assert!(images.cached_image_full(file_clip_id).is_none());

        // A later small inspection can populate the shared full cache.
        let event = cbx_domain::CapturedClipboardEvent {
            payload: cbx_domain::ClipboardPayload::Image {
                png_bytes: include_bytes!("../../../assets/brand/tray_icon_64.png").to_vec(),
                width: 64,
                height: 64,
            },
            native_formats: Vec::new(),
            source_app_name: Some("Test".to_owned()),
            source_app_id: None,
            source_window_title: None,
            captured_at_ms: 1_700_000_700_000,
        };
        let Some(img_id) = runtime.engine.ingest_event(event).ok().flatten() else {
            panic!("expected normal image clip ingest to succeed");
        };
        let Some(normal_img) = images.get_or_load_image_full(img_id) else {
            panic!("expected normal image full load to succeed");
        };
        assert!(images.take_evicted_gpu_images().is_empty());
        assert!(images.cached_image_full(file_clip_id).is_none());
        let drained = images.drain_full_image_cache();
        assert_eq!(drained.len(), 1);
        assert!(drained[0].ptr_eq(&normal_img.image));

        runtime.shutdown_gracefully();
        runtime.engine.shutdown();
    }

    #[test]
    fn counterexample_file_image_revalidates_format_and_dimensions_after_probe_toctou() {
        let dir = cbx_host::test_support::IsolatedTestDir::new("file_image_toctou");
        let Some(runtime) = cbx_host::test_support::build_test_runtime(&dir) else {
            return;
        };
        let images = ImageRegistry::new(runtime.history(), runtime.desktop());

        let target_path = dir.path().join("mutable-shot.png");
        let small_png = RgbaImage::from_pixel(64, 64, image::Rgba([10, 20, 30, 255]));
        assert!(
            small_png
                .save_with_format(&target_path, image::ImageFormat::Png)
                .is_ok()
        );
        let Some(stale_probe) = cbx_platform_shared::probe_previewable_image_file(&target_path)
        else {
            panic!("initial 64x64 PNG probe should succeed");
        };
        assert_eq!((stale_probe.width, stale_probe.height), (64, 64));
        assert_eq!(stale_probe.format, EncodedImageFormat::Png);

        // Counterexample 1: file is overwritten with non-image text after probing -> reject cleanly.
        assert!(std::fs::write(&target_path, b"not an image anymore").is_ok());
        assert!(
            images
                .get_or_load_file_image_for_tier(
                    ClipItemId(7101),
                    &stale_probe,
                    ImagePreviewLoadTier::ThumbnailCacheOnly,
                )
                .is_none()
        );
        assert!(images.cached_image_thumb(ClipItemId(7101)).is_none());

        // Counterexample 2: file is overwritten with a 1024x1024 JPEG (different format and larger
        // than THUMB_GPU_MAX_EDGE) -> must downscale instead of passing raw bytes with stale PNG tag.
        let large_rgb = image::RgbImage::from_pixel(1024, 1024, image::Rgb([180, 90, 40]));
        assert!(
            large_rgb
                .save_with_format(&target_path, image::ImageFormat::Jpeg)
                .is_ok()
        );
        let Some(downscaled) = images.get_or_load_file_image_for_tier(
            ClipItemId(7102),
            &stale_probe,
            ImagePreviewLoadTier::ThumbnailCacheOnly,
        ) else {
            panic!("valid replacement JPEG must still load via downscaled tier path");
        };
        assert_eq!((downscaled.orig_w, downscaled.orig_h), (1024, 1024));
        assert!(
            downscaled.estimated_bytes
                <= (THUMB_GPU_MAX_EDGE as usize) * (THUMB_GPU_MAX_EDGE as usize) * 4,
            "oversized replacement image must be downscaled to thumbnail budget"
        );

        // Counterexample 3: file is overwritten with a small 96x96 JPEG -> passthrough must tag
        // actual JPEG format and updated dimensions rather than stale PNG metadata.
        let small_rgb = image::RgbImage::from_pixel(96, 96, image::Rgb([40, 140, 220]));
        assert!(
            small_rgb
                .save_with_format(&target_path, image::ImageFormat::Jpeg)
                .is_ok()
        );
        let Some(retagged) = images.get_or_load_file_image_for_tier(
            ClipItemId(7103),
            &stale_probe,
            ImagePreviewLoadTier::ThumbnailCacheOnly,
        ) else {
            panic!("small replacement JPEG must load cleanly");
        };
        assert_eq!((retagged.orig_w, retagged.orig_h), (96, 96));
        match &retagged.image {
            CachedGpuImage::Encoded(img) => assert_eq!(img.image.format(), ImageFormat::Jpeg),
            CachedGpuImage::Render(_) => {
                panic!("small replacement JPEG within max_edge should keep encoded passthrough")
            }
        }

        runtime.shutdown_gracefully();
        runtime.engine.shutdown();
    }
}
