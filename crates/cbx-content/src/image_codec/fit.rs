//! Row-streamed area resampling for static clipboard screenshots.
use super::{
    BoundedBgraImage, MAX_DECODE_IMAGE_ALLOC_BYTES, MAX_DECODE_IMAGE_EDGE,
    compute_downscaled_dimensions,
};
use std::io::Cursor;

/// Stream static PNGs and allow only bounded WebP frames from the lossless blob store.
pub fn decode_preview_image(
    bytes: &[u8],
    edge: u32,
    cancelled: impl Fn() -> bool,
) -> Option<BoundedBgraImage> {
    if bytes.len() > 20 << 20 || !(1..=2048).contains(&edge) || cancelled() {
        return None;
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return decode_fit_png(bytes, edge, cancelled);
    }
    // The WebP decoder needs a complete frame. Bound its input pixels before allocation.
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::WebP);
    reader.limits(super::bounded_decode_limits());
    let (w, h) = reader.into_dimensions().ok()?;
    if u64::from(w) * u64::from(h) > 4_000_000 || cancelled() {
        return None;
    }
    super::decode_image_to_bgra_for_gpu(bytes, edge)
}

fn decode_fit_png(
    bytes: &[u8],
    edge: u32,
    cancelled: impl Fn() -> bool,
) -> Option<BoundedBgraImage> {
    if !(1..=2048).contains(&edge) || cancelled() {
        return None;
    }
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_limits(png::Limits { bytes: 4 << 20 });
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_ignore_text_chunk(true);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    let (w, h) = (info.width, info.height);
    if info.interlaced
        || info.animation_control.is_some()
        || info.exif_metadata.is_some()
        || w.max(h) > MAX_DECODE_IMAGE_EDGE
        || u64::from(w) * u64::from(h) * 4 > MAX_DECODE_IMAGE_ALLOC_BYTES
    {
        return None;
    }
    let (dw, dh) = compute_downscaled_dimensions(w, h, edge);
    let (color, depth) = reader.output_color_type();
    if depth != png::BitDepth::Eight {
        return None;
    }
    let channels = color.samples();
    let mut bgra = Vec::with_capacity((dw * dh * 4) as usize);
    let mut sums = vec![[0u64; 4]; dw as usize];
    let area = u64::from(w) * u64::from(h);
    // Work in integer subpixels. A source pixel spans at most two cells per axis.
    for y in 0..h {
        if cancelled() {
            return None;
        }
        let row = reader.next_row().ok()??;
        let data = row.data();
        if data.len() != w as usize * channels {
            return None;
        }
        let bottom = (y + 1) * dh;
        for dy in y * dh / h..=(bottom - 1) / h {
            let boundary = (dy + 1) * h;
            let wy = bottom.min(boundary) - (y * dh).max(dy * h);
            for (x, p) in data.chunks_exact(channels).enumerate() {
                let [b, g, r, a] = match p {
                    [r, g, b, a] => [*b, *g, *r, *a],
                    [r, g, b] => [*b, *g, *r, 255],
                    [v, a] => [*v, *v, *v, *a],
                    [v] => [*v, *v, *v, 255],
                    _ => return None,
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
    reader.finish().ok()?;
    if reader.info().exif_metadata.is_some() || bgra.len() != (dw * dh * 4) as usize {
        return None;
    }
    Some(BoundedBgraImage {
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
    }
}
