//! Bounded image decoding and encoding shared by native preview callers.

use std::io::Cursor;

use image::imageops::FilterType;
use image::{ImageDecoder, ImageReader};

pub const MAX_INPUT_BYTES: usize = 64 * 1024 * 1024;
const MAX_PIXELS: u64 = 40_000_000;
pub const MAX_OUTPUT_BYTES: usize = 12 * 1024 * 1024;

pub struct ImageResult {
    pub bytes: Vec<u8>,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
}

pub fn resize(bytes: &[u8], edge: u16) -> Result<ImageResult, String> {
    if bytes.is_empty() || bytes.len() > MAX_INPUT_BYTES || !(1..=4096).contains(&edge) {
        return Err("image input exceeds the preview budget".into());
    }
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| "unsupported image".to_string())?;
    let (width, height) = reader
        .into_dimensions()
        .map_err(|_| "cannot read image dimensions".to_string())?;
    if width == 0 || height == 0 || (width as u64) * (height as u64) > MAX_PIXELS {
        return Err("image dimensions exceed the preview budget".into());
    }
    let orientation = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| "unsupported image".to_string())?
        .into_decoder()
        .and_then(|mut decoder| decoder.orientation())
        .map_err(|_| "cannot read image orientation".to_string())?;
    let mut decode_reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| "unsupported image".to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(32_768);
    limits.max_image_height = Some(32_768);
    limits.max_alloc = Some(256 * 1024 * 1024);
    decode_reader.limits(limits);
    let mut decoded = decode_reader
        .decode()
        .map_err(|_| "cannot decode image".to_string())?;
    decoded.apply_orientation(orientation);
    let scaled = if width.max(height) > u32::from(edge) {
        decoded.resize(u32::from(edge), u32::from(edge), FilterType::Triangle)
    } else {
        decoded
    };
    let has_alpha = scaled.color().has_alpha();
    let media_type = if has_alpha { "image/png" } else { "image/jpeg" };
    let mut output = Cursor::new(Vec::new());
    scaled
        .write_to(
            &mut output,
            if has_alpha {
                image::ImageFormat::Png
            } else {
                image::ImageFormat::Jpeg
            },
        )
        .map_err(|_| "cannot encode preview image".to_string())?;
    let bytes = output.into_inner();
    if bytes.len() > MAX_OUTPUT_BYTES {
        return Err("preview image exceeds the output budget".into());
    }
    Ok(ImageResult {
        bytes,
        media_type: media_type.into(),
        width: scaled.width(),
        height: scaled.height(),
    })
}
