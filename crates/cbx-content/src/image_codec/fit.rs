//! Row-streamed area resampling for static clipboard screenshots.
use super::{
    BoundedBgraImage, MAX_DECODE_IMAGE_ALLOC_BYTES, MAX_DECODE_IMAGE_EDGE,
    compute_downscaled_dimensions,
};
use std::io::Cursor;

/// Stream static PNGs row-by-row when possible, and fall back to bounded static-image decoding
/// for interlaced/EXIF/non-8-bit PNGs as well as WebP, JPEG, and BMP payloads.
pub fn decode_preview_image(
    bytes: &[u8],
    edge: u32,
    cancelled: impl Fn() -> bool,
) -> Option<BoundedBgraImage> {
    if bytes.len() > 20 << 20 || !(1..=2048).contains(&edge) || cancelled() {
        return None;
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        match decode_fit_png_outcome(bytes, edge, &cancelled) {
            PngStreamOutcome::Decoded(img) => return Some(img),
            PngStreamOutcome::Rejected => return None,
            PngStreamOutcome::Fallback => {}
        }
    }
    if cancelled() {
        return None;
    }
    // Static raster fallback (WebP, JPEG, BMP, or non-streamable PNGs such as interlaced / 16-bit
    // / EXIF-tagged payloads). Bound dimensions before full-frame allocation.
    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let format = reader.format()?;
    if !matches!(
        format,
        image::ImageFormat::Png
            | image::ImageFormat::WebP
            | image::ImageFormat::Jpeg
            | image::ImageFormat::Bmp
    ) {
        return None;
    }
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(super::bounded_decode_limits());
    let (w, h) = reader.into_dimensions().ok()?;
    if w == 0
        || h == 0
        || w.max(h) > MAX_DECODE_IMAGE_EDGE
        || u64::from(w) * u64::from(h) > 16_000_000
        || cancelled()
    {
        return None;
    }
    super::decode_frame(bytes, edge)
}

pub(super) enum PngStreamOutcome {
    Decoded(BoundedBgraImage),
    Fallback,
    Rejected,
}

#[cfg(test)]
fn decode_fit_png(
    bytes: &[u8],
    edge: u32,
    cancelled: impl Fn() -> bool,
) -> Option<BoundedBgraImage> {
    match decode_fit_png_outcome(bytes, edge, &cancelled) {
        PngStreamOutcome::Decoded(img) => Some(img),
        PngStreamOutcome::Fallback | PngStreamOutcome::Rejected => None,
    }
}

fn bgra_pixel(p: &[u8]) -> Option<[u8; 4]> {
    Some(match p {
        [r, g, b, a] => [*b, *g, *r, *a],
        [r, g, b] => [*b, *g, *r, 255],
        [v, a] => [*v, *v, *v, *a],
        [v] => [*v, *v, *v, 255],
        _ => return None,
    })
}

pub(super) fn decode_fit_png_outcome(
    bytes: &[u8],
    edge: u32,
    cancelled: &impl Fn() -> bool,
) -> PngStreamOutcome {
    if !(1..=2048).contains(&edge) || cancelled() {
        return PngStreamOutcome::Rejected;
    }
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_limits(png::Limits { bytes: 4 << 20 });
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_ignore_text_chunk(true);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let Ok(mut reader) = decoder.read_info() else {
        return PngStreamOutcome::Rejected;
    };
    let info = reader.info();
    let (w, h) = (info.width, info.height);
    if info.animation_control.is_some()
        || w == 0
        || h == 0
        || w.max(h) > MAX_DECODE_IMAGE_EDGE
        || u64::from(w) * u64::from(h) * 4 > MAX_DECODE_IMAGE_ALLOC_BYTES
    {
        return PngStreamOutcome::Rejected;
    }
    if info.interlaced || info.exif_metadata.is_some() {
        return PngStreamOutcome::Fallback;
    }
    let (dw, dh) = compute_downscaled_dimensions(w, h, edge);
    let (color, depth) = reader.output_color_type();
    if depth != png::BitDepth::Eight {
        return PngStreamOutcome::Fallback;
    }
    let channels = color.samples();
    let mut bgra = Vec::with_capacity((dw * dh * 4) as usize);
    let mut sums = if (w, h) == (dw, dh) {
        Vec::new()
    } else {
        vec![[0u64; 4]; dw as usize]
    };
    let area = u64::from(w) * u64::from(h);
    // Work in integer subpixels. A source pixel spans at most two cells per axis.
    for y in 0..h {
        if cancelled() {
            return PngStreamOutcome::Rejected;
        }
        let Ok(Some(row)) = reader.next_row() else {
            return PngStreamOutcome::Rejected;
        };
        let data = row.data();
        if data.len() != w as usize * channels {
            return PngStreamOutcome::Rejected;
        }
        if (w, h) == (dw, dh) {
            for pixel in data.chunks_exact(channels) {
                let Some(value) = bgra_pixel(pixel) else {
                    return PngStreamOutcome::Rejected;
                };
                bgra.extend_from_slice(&value);
            }
            continue;
        }
        let bottom = (y + 1) * dh;
        for dy in y * dh / h..=(bottom - 1) / h {
            let boundary = (dy + 1) * h;
            let wy = bottom.min(boundary) - (y * dh).max(dy * h);
            for (x, p) in data.chunks_exact(channels).enumerate() {
                let Some([b, g, r, a]) = bgra_pixel(p) else {
                    return PngStreamOutcome::Rejected;
                };
                let left = x as u32 * dw;
                let right = left + dw;
                for dx in left / w..=(right - 1) / w {
                    let wx = right.min((dx + 1) * w) - left.max(dx * w);
                    let weight = u64::from(wx * wy) * u64::from(a);
                    let acc = &mut sums[dx as usize];
                    acc[0] += weight * u64::from(b);
                    acc[1] += weight * u64::from(g);
                    acc[2] += weight * u64::from(r);
                    acc[3] += weight;
                }
            }
            if bottom >= boundary {
                for acc in &mut sums {
                    let [b, g, r, a] = std::mem::take(acc);
                    let channel = |v: u64| ((v + a / 2) / a.max(1)) as u8;
                    bgra.extend_from_slice(&[
                        channel(b),
                        channel(g),
                        channel(r),
                        ((a + area / 2) / area) as u8,
                    ]);
                }
            }
        }
    }
    if reader.finish().is_err() {
        return PngStreamOutcome::Rejected;
    }
    if reader.info().exif_metadata.is_some() {
        return PngStreamOutcome::Fallback;
    }
    if bgra.len() != (dw * dh * 4) as usize {
        return PngStreamOutcome::Rejected;
    }
    PngStreamOutcome::Decoded(BoundedBgraImage {
        bgra,
        orig_w: w,
        orig_h: h,
        out_w: dw,
        out_h: dh,
        was_resized: (w, h) != (dw, dh),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};

    fn png(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(rgba, w, h, ExtendedColorType::Rgba8)
            .unwrap();
        bytes
    }
    #[test]
    fn stored_webp_preserves_color_and_respects_edge() {
        let mut data = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut data)
            .write_image(&[255, 0, 0, 255].repeat(16), 8, 2, ExtendedColorType::Rgba8)
            .unwrap();
        let fit = decode_preview_image(&data, 4, || false).unwrap();
        assert_eq!((fit.out_w, fit.out_h), (4, 1));
        assert_eq!(fit.bgra, [0, 0, 255, 255].repeat(4));
    }
    #[test]
    fn fractional_coverage_preserves_thin_lines_on_both_axes() {
        for (w, h) in [(3, 1), (1, 3)] {
            let data = png(
                w,
                h,
                &[255, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 255],
            );
            let fit = decode_fit_png(&data, 2, || false).unwrap();
            assert_eq!(fit.bgra, [170, 170, 170, 255].repeat(2));
        }
    }
    #[test]
    fn native_size_preserves_transparent_rgb_without_filtering() {
        let data = png(2, 1, &[255, 0, 0, 255, 0, 0, 255, 0]);
        let pixels = super::super::decode_image_to_bgra_for_gpu(&data, 256).unwrap();
        assert_eq!(pixels.bgra, [0, 0, 255, 255, 255, 0, 0, 0]);
    }
    #[test]
    fn transparent_pixels_do_not_bleed_into_edges() {
        let data = png(2, 1, &[255, 0, 0, 255, 0, 0, 255, 0]);
        assert_eq!(
            decode_fit_png(&data, 1, || false).unwrap().bgra,
            [0, 0, 255, 128]
        );
    }
    #[test]
    fn cancellation_corruption_and_budget_fail_closed() {
        let data = png(4, 8, &[70; 128]);
        let polls = std::cell::Cell::new(0);
        assert!(
            decode_fit_png(&data, 2, || {
                polls.set(polls.get() + 1);
                polls.get() > 3
            })
            .is_none()
        );
        assert_eq!(polls.get(), 4);
        assert!(decode_fit_png(&data, 2049, || false).is_none());
        assert!(decode_fit_png(&data[..data.len() - 5], 2, || false).is_none());
        assert!(decode_preview_image(&data[..data.len() - 5], 2, || false).is_none());
    }

    #[test]
    fn counterexample_jpeg_bmp_and_16bit_png_respect_fit_edge() {
        let mut jpeg_bytes = Vec::new();
        let rgb = image::RgbImage::from_pixel(1200, 600, image::Rgb([40, 120, 220]));
        assert!(
            image::DynamicImage::ImageRgb8(rgb.clone())
                .write_to(&mut Cursor::new(&mut jpeg_bytes), image::ImageFormat::Jpeg)
                .is_ok()
        );
        let jpeg_fit = decode_preview_image(&jpeg_bytes, 768, || false);
        assert!(jpeg_fit.is_some());
        if let Some(fit) = jpeg_fit {
            assert_eq!((fit.orig_w, fit.orig_h), (1200, 600));
            assert_eq!((fit.out_w, fit.out_h), (768, 384));
            assert!(fit.was_resized);
        }

        let mut bmp_bytes = Vec::new();
        assert!(
            image::DynamicImage::ImageRgb8(rgb)
                .write_to(&mut Cursor::new(&mut bmp_bytes), image::ImageFormat::Bmp)
                .is_ok()
        );
        let bmp_fit = decode_preview_image(&bmp_bytes, 768, || false);
        assert!(bmp_fit.is_some());
        if let Some(fit) = bmp_fit {
            assert_eq!((fit.orig_w, fit.orig_h), (1200, 600));
            assert_eq!((fit.out_w, fit.out_h), (768, 384));
            assert!(fit.was_resized);
        }

        // 16-bit PNG normalizes cleanly to 8-bit through the row-streamed path.
        let mut png16_bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut png16_bytes, 32, 16);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Sixteen);
        let header_ok = encoder
            .write_header()
            .and_then(|mut writer| writer.write_image_data(&vec![0x80u8; 32 * 16 * 8]));
        assert!(header_ok.is_ok());
        let png16_fit = decode_preview_image(&png16_bytes, 16, || false);
        assert!(png16_fit.is_some());
        if let Some(fit) = png16_fit {
            assert_eq!((fit.out_w, fit.out_h), (16, 8));
        }
    }
}
