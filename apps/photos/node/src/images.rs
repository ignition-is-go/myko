//! Real image work: reading dimensions, making thumbnails, and drawing previews.

use std::io::Cursor;

use image::{DynamicImage, ImageReader, codecs::jpeg::JpegEncoder, imageops::FilterType};

/// Longest side of a saved thumbnail.
pub const THUMB_PX: u32 = 160;
const THUMB_QUALITY: u8 = 80;

/// Decodes a JPEG or PNG fully.
///
/// # Errors
///
/// Returns an error if the format is unknown or the bytes do not decode.
pub fn decode(bytes: &[u8]) -> Result<DynamicImage, String> {
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| error.to_string())?
        .decode()
        .map_err(|error| format!("not a JPEG or PNG this build can decode: {error}"))
}

/// Width and height of an image, decoding the whole file so a corrupt one is refused at add time.
///
/// # Errors
///
/// Returns an error if the bytes do not decode.
pub fn dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    let image = decode(bytes)?;
    Ok((image.width(), image.height()))
}

/// A small JPEG that fits in [`THUMB_PX`] on its longest side.
///
/// # Errors
///
/// Returns an error if the original does not decode or the thumbnail does not encode.
pub fn make_thumbnail(original: &[u8]) -> Result<Vec<u8>, String> {
    let thumb = decode(original)?.thumbnail(THUMB_PX, THUMB_PX).to_rgb8();
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, THUMB_QUALITY)
        .encode_image(&thumb)
        .map_err(|error| error.to_string())?;
    Ok(out)
}

/// One terminal cell of a half-block preview: the upper pixel is the foreground of `▀`, the lower the background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HalfBlock {
    pub top: [u8; 3],
    pub bottom: [u8; 3],
}

/// Scales `bytes` to fit `cols` x `rows` cells (two pixels per cell vertically), row-major.
///
/// # Errors
///
/// Returns an error if the thumbnail does not decode.
pub fn half_blocks(bytes: &[u8], cols: u16, rows: u16) -> Result<Vec<Vec<HalfBlock>>, String> {
    let fitted = decode(bytes)?
        .resize(
            u32::from(cols),
            u32::from(rows).saturating_mul(2),
            FilterType::Triangle,
        )
        .to_rgb8();
    let (width, height) = fitted.dimensions();
    let pixel = |x: u32, y: u32| fitted.get_pixel_checked(x, y).map_or([0, 0, 0], |p| p.0);
    Ok((0..height.div_ceil(2))
        .map(|row| {
            let y = row.saturating_mul(2);
            (0..width)
                .map(|x| HalfBlock {
                    top: pixel(x, y),
                    bottom: pixel(x, y.saturating_add(1)),
                })
                .collect()
        })
        .collect())
}
