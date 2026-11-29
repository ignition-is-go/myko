#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::as_conversions,
    clippy::arithmetic_side_effects
)]

use std::io::Cursor;

use image::{ImageFormat, Rgb, RgbImage};

/// A small gradient PNG, made in code so no image files are committed and tests stay offline.
pub fn gradient_png(width: u32, height: u32) -> Vec<u8> {
    let image = RgbImage::from_fn(width, height, |x, y| {
        let shade =
            |at: u32, of: u32| u8::try_from(at.saturating_mul(255) / of.max(1)).unwrap_or(u8::MAX);
        Rgb([shade(x, width), shade(y, height), 128])
    });
    let mut out = Cursor::new(Vec::new());
    image
        .write_to(&mut out, ImageFormat::Png)
        .expect("encode png");
    out.into_inner()
}
