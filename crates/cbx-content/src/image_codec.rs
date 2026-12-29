//! Bounded image decoding, downscaling and fast PNG encoding shared by blob storage thumbnails
//! and UI previews. Decode limits cap width, height and allocation for untrusted payloads.
use std::io::Cursor;
mod fit;
pub use fit::decode_preview_image;

use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use image::imageops::FilterType;
use image::{ImageDecoder, ImageEncoder, ImageReader};

pub const MAX_DECODE_IMAGE_EDGE: u32 = 16_384;
pub const MAX_DECODE_IMAGE_ALLOC_BYTES: u64 = 256 * 1024 * 1024;
pub fn bounded_decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODE_IMAGE_EDGE);
    limits.max_image_height = Some(MAX_DECODE_IMAGE_EDGE);
    limits.max_alloc = Some(MAX_DECODE_IMAGE_ALLOC_BYTES);
    limits
}
pub fn decode_image_bounded(bytes: &[u8]) -> Option<image::DynamicImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    reader.limits(bounded_decode_limits());
    reader.decode().ok()
}
/// Result of preparing an image payload for bounded GPU texture upload.
#[derive(Debug, Clone)]
pub struct BoundedPreviewImage {
    pub bytes: Vec<u8>,
    pub orig_w: u32,
    pub orig_h: u32,
    pub out_w: u32,
    pub out_h: u32,
    pub was_resized: bool,
}
/// Decoded and downscaled BGRA8888 pixel buffer ready for direct GPUI `RenderImage` construction,
/// eliminating redundant fast-PNG re-encoding and background PNG re-decoding.
#[derive(Debug, Clone)]
pub struct BoundedBgraImage {
    pub bgra: Vec<u8>,
    pub orig_w: u32,
    pub orig_h: u32,
    pub out_w: u32,
    pub out_h: u32,
    pub was_resized: bool,
}
/// Computes aspect-preserving target dimensions bounded by `max_edge` without ever upscaling.
pub fn compute_downscaled_dimensions(orig_w: u32, orig_h: u32, max_edge: u32) -> (u32, u32) {
    if orig_w == 0 || orig_h == 0 || max_edge == 0 {
        return (orig_w, orig_h);
    }
    let longest = orig_w.max(orig_h);
    if longest <= max_edge {
        return (orig_w, orig_h);
    }
    let scaled_w = ((u64::from(orig_w) * u64::from(max_edge) + u64::from(longest) / 2)
        / u64::from(longest))
    .clamp(1, u64::from(max_edge)) as u32;
    let scaled_h = ((u64::from(orig_h) * u64::from(max_edge) + u64::from(longest) / 2)
        / u64::from(longest))
    .clamp(1, u64::from(max_edge)) as u32;
    (scaled_w, scaled_h)
}
pub fn encode_fast_png(img: &image::DynamicImage) -> Result<Vec<u8>, image::ImageError> {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut out, CompressionType::Fast, PngFilterType::NoFilter);
    encoder.write_image(rgba.as_raw(), w, h, image::ExtendedColorType::Rgba8)?;
    out.shrink_to_fit();
    Ok(out)
}
/// Decodes an encoded static image payload once, applies EXIF orientation, downscales its longest
/// side to at most `max_edge`, and converts pixels in place to tightly-sized BGRA8888 bytes for
/// direct `RenderImage` presentation with zero intermediate PNG re-encoding.
pub fn decode_image_to_bgra_for_gpu(bytes: &[u8], max_edge: u32) -> Option<BoundedBgraImage> {
    if bytes.is_empty() || max_edge == 0 {
        return None;
    }
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    reader.limits(bounded_decode_limits());
    let mut decoder = reader.into_decoder().ok()?;
    let orientation = decoder.orientation().ok();
    let mut decoded = image::DynamicImage::from_decoder(decoder).ok()?;
    if let Some(orient) = orientation {
        decoded.apply_orientation(orient);
    }
    let orig_w = decoded.width();
    let orig_h = decoded.height();
    if orig_w == 0 || orig_h == 0 {
        return None;
    }
    let (target_w, target_h) = compute_downscaled_dimensions(orig_w, orig_h, max_edge);
    let was_resized = target_w < orig_w || target_h < orig_h;
    let resized = if was_resized {
        decoded.resize_exact(target_w, target_h, FilterType::Triangle)
    } else {
        decoded
    };
    let out_w = resized.width();
    let out_h = resized.height();
    let mut bgra = resized.into_rgba8().into_raw();
    for pixel in bgra.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    bgra.shrink_to_fit();
    Some(BoundedBgraImage {
        bgra,
        orig_w,
        orig_h,
        out_w,
        out_h,
        was_resized,
    })
}
/// Downscales an encoded image payload (PNG/JPEG/WebP/GIF/BMP) into a fast PNG bounded by
/// `max_edge` on its longest side so GPU texture atlases never allocate unbounded 4K/8K surfaces.
///
/// PNG inputs that already fit within `max_edge` pass through with zero pixel decoding.
pub fn downscale_image_for_gpu_budget(bytes: &[u8], max_edge: u32) -> Option<BoundedPreviewImage> {
    if bytes.is_empty() || max_edge == 0 {
        return None;
    }
    let is_png = bytes.starts_with(b"\x89PNG\r\n\x1A\n");
    if let Ok(mut reader) = ImageReader::new(Cursor::new(bytes)).with_guessed_format()
        && {
            reader.limits(bounded_decode_limits());
            true
        }
        && let Ok((orig_w, orig_h)) = reader.into_dimensions()
        && orig_w > 0
        && orig_h > 0
    {
        if is_png && orig_w <= max_edge && orig_h <= max_edge {
            return Some(BoundedPreviewImage {
                bytes: bytes.to_vec(),
                orig_w,
                orig_h,
                out_w: orig_w,
                out_h: orig_h,
                was_resized: false,
            });
        }
        let (target_w, target_h) = compute_downscaled_dimensions(orig_w, orig_h, max_edge);
        let decoded = decode_image_bounded(bytes)?;
        let resized = if target_w < orig_w || target_h < orig_h {
            decoded.resize_exact(target_w, target_h, FilterType::Triangle)
        } else {
            decoded
        };
        let out_w = resized.width();
        let out_h = resized.height();
        let encoded = encode_fast_png(&resized).ok()?;
        return Some(BoundedPreviewImage {
            bytes: encoded,
            orig_w,
            orig_h,
            out_w,
            out_h,
            was_resized: out_w < orig_w || out_h < orig_h,
        });
    }

    let decoded = decode_image_bounded(bytes)?;
    let orig_w = decoded.width();
    let orig_h = decoded.height();
    let (target_w, target_h) = compute_downscaled_dimensions(orig_w, orig_h, max_edge);
    let resized = if target_w < orig_w || target_h < orig_h {
        decoded.resize_exact(target_w, target_h, FilterType::Triangle)
    } else {
        decoded
    };
    let out_w = resized.width();
    let out_h = resized.height();
    let encoded = encode_fast_png(&resized).ok()?;
    Some(BoundedPreviewImage {
        bytes: encoded,
        orig_w,
        orig_h,
        out_w,
        out_h,
        was_resized: out_w < orig_w || out_h < orig_h,
    })
}
