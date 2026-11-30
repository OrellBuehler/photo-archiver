use std::path::Path;

use anyhow::Result;
use image::ImageReader;
use image_hasher::{HasherConfig, ImageHash};

/// Perceptual hash of an image, base64-encoded for storage.
pub fn phash(path: &Path) -> Result<String> {
    let img = ImageReader::open(path)?.with_guessed_format()?.decode()?;
    let hasher = HasherConfig::new().to_hasher();
    Ok(hasher.hash_image(&img).to_base64())
}

pub type Hash = ImageHash<Box<[u8]>>;

/// Decode a stored hash; compare two with `Hash::dist` (Hamming distance).
pub fn decode(s: &str) -> Option<Hash> {
    ImageHash::from_base64(s).ok()
}
