//! Bounded decoding and scaling for UI previews.
use cbx_domain::image_budget::{
    MAX_DECODE_IMAGE_ALLOC_BYTES, MAX_DECODE_IMAGE_EDGE, compute_downscaled_dimensions,
};
use std::io::Cursor;
mod fit;
pub use fit::decode_preview_image;

use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use image::imageops::FilterType;
use image::{ImageDecoder, ImageEncoder, ImageReader};

fn bounded_decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODE_IMAGE_EDGE);
    limits.max_image_height = Some(MAX_DECODE_IMAGE_EDGE);
    limits.max_alloc = Some(MAX_DECODE_IMAGE_ALLOC_BYTES);
    limits
}
fn decode_image_bounded(bytes: &[u8]) -> Option<image::DynamicImage> {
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
fn encode_fast_png(img: image::DynamicImage) -> Result<Vec<u8>, image::ImageError> {
    let rgba = img.into_rgba8();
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
        let encoded = encode_fast_png(resized).ok()?;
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
    let encoded = encode_fast_png(resized).ok()?;
    Some(BoundedPreviewImage {
        bytes: encoded,
        orig_w,
        orig_h,
        out_w,
        out_h,
        was_resized: out_w < orig_w || out_h < orig_h,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    type TestResult = Result<(), Box<dyn std::error::Error>>;
    #[test]
    fn counterexample_downscale_image_for_gpu_budget_bounds_large_png_and_passthroughs_small()
    -> TestResult {
        // Build a 1600x900 PNG and verify thumb/preview downscaling.
        let large_img =
            image::DynamicImage::ImageRgba8(image::RgbaImage::from_fn(1600, 900, |x, y| {
                image::Rgba([(x % 256) as u8, (y % 256) as u8, ((x ^ y) % 256) as u8, 255])
            }));
        let large_png = encode_fast_png(large_img)?;

        let thumb = downscale_image_for_gpu_budget(&large_png, 256)
            .ok_or("expected thumb downscale result")?;
        assert!(thumb.was_resized);
        assert_eq!((thumb.orig_w, thumb.orig_h), (1600, 900));
        assert!(thumb.out_w <= 256 && thumb.out_h <= 256);
        assert_eq!(thumb.out_w.max(thumb.out_h), 256);

        let preview = downscale_image_for_gpu_budget(&large_png, 1024)
            .ok_or("expected preview downscale result")?;
        assert!(preview.was_resized);
        assert_eq!((preview.orig_w, preview.orig_h), (1600, 900));
        assert!(preview.out_w <= 1024 && preview.out_h <= 1024);

        // Small PNG must pass through untouched without re-encoding.
        let small_img = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            120,
            80,
            image::Rgba([1, 2, 3, 255]),
        ));
        let small_png = encode_fast_png(small_img)?;
        let passthrough =
            downscale_image_for_gpu_budget(&small_png, 256).ok_or("expected passthrough result")?;
        assert!(!passthrough.was_resized);
        assert_eq!(passthrough.bytes, small_png);

        Ok(())
    }

    #[test]
    fn decode_image_to_bgra_for_gpu_downscales_swaps_rb_and_avoids_overcapacity() -> TestResult {
        let img = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            400,
            200,
            image::Rgba([0x12, 0x34, 0x56, 0xFF]),
        ));
        let png = encode_fast_png(img)?;

        let bounded =
            decode_image_to_bgra_for_gpu(&png, 100).ok_or("expected bounded BGRA output")?;
        assert!(bounded.was_resized);
        assert_eq!((bounded.orig_w, bounded.orig_h), (400, 200));
        assert_eq!((bounded.out_w, bounded.out_h), (100, 50));
        assert_eq!(bounded.bgra.len(), 100 * 50 * 4);
        assert_eq!(bounded.bgra.capacity(), bounded.bgra.len());
        // RGBA [0x12, 0x34, 0x56, 0xFF] must become BGRA [0x56, 0x34, 0x12, 0xFF].
        assert_eq!(&bounded.bgra[0..4], &[0x56, 0x34, 0x12, 0xFF]);

        let passthrough =
            decode_image_to_bgra_for_gpu(&png, 800).ok_or("expected unresized BGRA output")?;
        assert!(!passthrough.was_resized);
        assert_eq!((passthrough.out_w, passthrough.out_h), (400, 200));
        assert_eq!(&passthrough.bgra[0..4], &[0x56, 0x34, 0x12, 0xFF]);
        Ok(())
    }
}
