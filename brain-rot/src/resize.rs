//! Downscale camera JPEG/PNG before Gemini upload (smaller payloads, less lag).

use std::io::Cursor;

use anyhow::{Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;

/// Same shape as `main::CameraFrame`.
pub type CameraFrame = (String, Vec<u8>, String);

/// Scale so height ≤ `max_height` (default 64 in brain-rot). `max_height == 0` disables resize.
pub fn downscale_frame(frame: CameraFrame, max_height: u32, jpeg_quality: u8) -> CameraFrame {
    let (topic, bytes, mime) = frame;
    if max_height == 0 {
        return (topic, bytes, mime);
    }
    match try_downscale(&bytes, max_height, jpeg_quality) {
        Ok(Some(out)) => {
            tracing::debug!(
                topic = %topic,
                before = bytes.len(),
                after = out.len(),
                "downscaled for Gemini upload"
            );
            (topic, out, "image/jpeg".to_string())
        }
        Ok(None) => (topic, bytes, mime),
        Err(e) => {
            tracing::warn!(topic = %topic, "resize failed, using original frame: {e:#}");
            (topic, bytes, mime)
        }
    }
}

fn try_downscale(bytes: &[u8], max_height: u32, quality: u8) -> Result<Option<Vec<u8>>> {
    let img = image::load_from_memory(bytes).context("decode image")?;
    let (w, h) = (img.width(), img.height());
    if h <= max_height {
        return Ok(None);
    }
    let new_w = ((w as u64) * (max_height as u64) / (h as u64)).max(1) as u32;
    let resized = img.resize(
        new_w,
        max_height,
        image::imageops::FilterType::Triangle,
    );
    let rgb = resized.to_rgb8();
    let mut out = Vec::new();
    let mut cursor = Cursor::new(&mut out);
    let mut enc = JpegEncoder::new_with_quality(&mut cursor, quality);
    enc.encode(
        rgb.as_raw(),
        rgb.width(),
        rgb.height(),
        ExtendedColorType::Rgb8,
    )
    .context("jpeg encode")?;
    Ok(Some(out))
}
