//! Bounded decoding and scaling for UI previews.
use cbx_domain::image_budget::{
    MAX_DECODE_IMAGE_ALLOC_BYTES, MAX_DECODE_IMAGE_EDGE, compute_downscaled_dimensions,
};
use std::io::Cursor;
mod fit;
pub use fit::decode_preview_image;

#[cfg(test)]
use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use image::imageops::FilterType;
use image::{ImageDecoder, ImageReader};

fn bounded_decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODE_IMAGE_EDGE);
    limits.max_image_height = Some(MAX_DECODE_IMAGE_EDGE);
    limits.max_alloc = Some(MAX_DECODE_IMAGE_ALLOC_BYTES);
    limits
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
#[cfg(test)]
fn encode_fast_png(img: image::DynamicImage) -> Result<Vec<u8>, image::ImageError> {
    use image::ImageEncoder;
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
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") && max_edge <= 2048 {
        match fit::decode_fit_png_outcome(bytes, max_edge, &|| false) {
            fit::PngStreamOutcome::Decoded(image) => return Some(image),
            fit::PngStreamOutcome::Rejected => return None,
            fit::PngStreamOutcome::Fallback => {}
        }
    }
    decode_frame(bytes, max_edge)
}

fn decode_frame(bytes: &[u8], max_edge: u32) -> Option<BoundedBgraImage> {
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
#[cfg(test)]
mod tests {
    use super::*;
    type TestResult = Result<(), Box<dyn std::error::Error>>;
    #[test]
    fn all_display_tiers_reject_truncated_png_and_bound_valid_pixels() -> TestResult {
        let png = encode_fast_png(image::DynamicImage::new_rgba8(2560, 1440))?;
        for edge in [256, 768, 2048] {
            let pixels = decode_image_to_bgra_for_gpu(&png, edge).ok_or("missing pixels")?;
            assert_eq!((pixels.out_w, pixels.out_h), (edge, edge * 9 / 16));
            assert_eq!(pixels.bgra.len(), (edge * edge * 9 / 4) as usize);
            assert!(decode_image_to_bgra_for_gpu(&png[..png.len() - 5], edge).is_none());
        }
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
