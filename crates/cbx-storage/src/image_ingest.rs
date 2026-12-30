//! Storage image admission and owned thumbnail encoding.
use cbx_domain::image_budget::{MAX_DECODE_IMAGE_ALLOC_BYTES, MAX_DECODE_IMAGE_EDGE};
use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use image::{ImageEncoder, ImageReader};
use std::io::Cursor;

pub(crate) fn decode_reader(mut reader: ImageReader<Cursor<&[u8]>>) -> Option<image::DynamicImage> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODE_IMAGE_EDGE);
    limits.max_image_height = Some(MAX_DECODE_IMAGE_EDGE);
    limits.max_alloc = Some(MAX_DECODE_IMAGE_ALLOC_BYTES);
    reader.limits(limits);
    reader.decode().ok()
}
pub(crate) fn decode_image_bounded(bytes: &[u8]) -> Option<image::DynamicImage> {
    decode_reader(
        ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .ok()?,
    )
}
pub(crate) fn encode_thumbnail_png(img: image::DynamicImage) -> Result<Vec<u8>, image::ImageError> {
    let rgba = img.into_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut out, CompressionType::Fast, PngFilterType::NoFilter);
    encoder.write_image(rgba.as_raw(), w, h, image::ExtendedColorType::Rgba8)?;
    out.shrink_to_fit();
    Ok(out)
}
