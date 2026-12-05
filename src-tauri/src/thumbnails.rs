use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use image::codecs::jpeg::JpegEncoder;
use image::{ExtendedColorType, ImageEncoder, ImageReader};

fn generate(src: &Path, dest: &Path, size: u32) -> Result<Vec<u8>> {
    let img = ImageReader::open(src)?.with_guessed_format()?.decode()?;
    // Preserves aspect ratio, fitting within `size` x `size`.
    let thumb = img.thumbnail(size, size).to_rgb8();
    let (w, h) = thumb.dimensions();

    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut buf = Vec::new();
    let encoder = JpegEncoder::new_with_quality(&mut buf, 85);
    encoder.write_image(thumb.as_raw(), w, h, ExtendedColorType::Rgb8)?;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let tmp = dest.with_extension(format!("{}.tmp", NEXT.fetch_add(1, Ordering::Relaxed)));
    std::fs::write(&tmp, &buf)?;
    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(buf)
}

/// Generate the thumbnail if it is missing, then return its JPEG bytes.
pub fn ensure_thumbnail(src: &Path, dest: &Path, size: u32) -> Result<Vec<u8>> {
    if let Ok(bytes) = std::fs::read(dest) {
        return Ok(bytes);
    }
    generate(src, dest, size)
}
