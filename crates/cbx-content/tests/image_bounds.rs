//! Untrusted preview image bounds.
use cbx_content::{decode_image_to_bgra_for_gpu, downscale_image_for_gpu_budget};
use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};

#[test]
fn counterexample_image_decode_rejects_dimensions_above_limit() {
    let width = 20_000u32;
    let raw = vec![0u8; (width as usize) * 4];
    let mut png = Vec::new();
    let encoder = PngEncoder::new(&mut png);
    assert!(
        encoder
            .write_image(&raw, width, 1, ExtendedColorType::Rgba8)
            .is_ok()
    );
    assert!(decode_image_to_bgra_for_gpu(&png, 256).is_none());
    assert!(downscale_image_for_gpu_budget(&png, 256).is_none());
}
