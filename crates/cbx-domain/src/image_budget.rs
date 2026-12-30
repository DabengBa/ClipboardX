//! Shared image limits and aspect-preserving pixel geometry.
pub const MAX_DECODE_IMAGE_EDGE: u32 = 16_384;
pub const MAX_DECODE_IMAGE_ALLOC_BYTES: u64 = 256 * 1024 * 1024;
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn property_compute_downscaled_dimensions_bounds_both_axes_and_never_upscales() {
        for &max_edge in &[64_u32, 256, 1024, 2048] {
            for &(w, h) in &[
                (1, 1),
                (32, 32),
                (256, 256),
                (1920, 1080),
                (3840, 2160),
                (7680, 4320),
                (100, 6000),
                (6000, 100),
                (1280, 720),
            ] {
                let (ow, oh) = compute_downscaled_dimensions(w, h, max_edge);
                assert!(ow >= 1 && oh >= 1);
                assert!(ow <= max_edge && oh <= max_edge);
                assert!(ow <= w && oh <= h);
                if w <= max_edge && h <= max_edge {
                    assert_eq!((ow, oh), (w, h));
                } else {
                    assert_eq!(ow.max(oh), max_edge);
                }
            }
        }
    }
}
