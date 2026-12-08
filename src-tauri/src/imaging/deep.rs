//! Photos with more than 8 bits per channel.
//!
//! A scanner that writes a 16-bit TIFF or PNG records 65 536 levels of each
//! colour where a JPEG holds 256. In a faded print those extra levels are what
//! "Restore colour" stretches to fill the range: from an 8-bit copy the stretch
//! has only a few dozen levels to work with and shows as bands in a sky.
//!
//! **Where the bits are kept.** The archive copy of a 16-bit scan stays 16-bit
//! when the archive format is TIFF or PNG, from the first copy to the last step:
//! filing it, turning it, "Crop borders", "Straighten", "Crop by hand", "Remove
//! dust", "Restore colour" and "Invert negative" all work on 16-bit samples
//! (`Photo::Sixteen`), and so do undo and redo, which only copy files, "Convert
//! photos to ...", between TIFF and PNG, and refiling under another date. What
//! the steps do is decided on an 8-bit view of the photo where a decision is all
//! that is needed (where the print lies, how it is tilted, which pixels are dust),
//! and applied to the 16-bit pixels, so a step finds what it finds on the 8-bit
//! photo and cuts the same rectangle. "Restore colour" and "Invert negative"
//! compute in 16 bits: they are where tonal precision decides the result.
//!
//! **Where they are reduced to 8 bits**, by rounding each sample to the nearest
//! level (what `image` does for `into_rgb8`):
//! - the archive format is JPEG: a JPEG is 8-bit, so a 16-bit scan is reduced
//!   when it is filed, and nothing in the 16-bit code runs;
//! - the models (`ml.rs`), which see 8 bits: removing scan lines, colourizing and
//!   restoring faces write an 8-bit file. "Orient" keeps the depth, since only
//!   the turn it chooses is computed on 8 bits;
//! - the photos cut out of a scan with several (`split.rs`), which are stored as
//!   8-bit JPEGs under the scan's folder;
//! - what only looks at the photo: the thumbnails, the preview, the perceptual
//!   hash for duplicates, the detection of the photos on a scan, the check
//!   whether a photo is in colour or a negative, and the copy `enhance` upscales.
//!
//! **8-bit photos do not take part.** A photo that is 8-bit when it is opened is
//! a `Photo::Eight` and goes through the code it always went through: the same
//! functions, on the same buffers, with the same rounding. The functions that
//! serve both depths are generic over `Channel` and compile to the same code for
//! `u8` as the 8-bit-only versions did; where 16 bits need different arithmetic
//! (`restore_color`, `negative::positive`) a separate function does it and the
//! 8-bit one is not touched. `imaging/pins.rs` holds what each step made of an
//! 8-bit photo before, and the tests of the 16-bit steps check them against the
//! 8-bit ones.
//!
//! **Profile.** A 16-bit file is converted to sRGB when it is opened like any
//! other (`icc::to_srgb` works on 16-bit samples), and written with the sRGB
//! profile (`iCCP` in a PNG, tag 34675 in a TIFF).

use std::path::Path;

use anyhow::Result;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{
    DynamicImage, EncodableLayout, ExtendedColorType, GrayImage, ImageBuffer, ImageDecoder,
    ImageEncoder, ImageReader, Pixel, Primitive, Rgb, RgbImage,
};
use imageproc::definitions::Clamp;
use rayon::prelude::*;
use tiff::encoder::colortype::RGB16;
use tiff::encoder::{Compression, DeflateLevel, Predictor, TiffEncoder};
use tiff::tags::Tag;

use super::{open_image, save_rgb, ArchiveFormat};

/// An RGB image of samples of type `T`.
pub(crate) type Buf<T> = ImageBuffer<Rgb<T>, Vec<T>>;
pub(crate) type Rgb16Image = Buf<u16>;

/// A sample of an image the steps work on: `u8` or `u16`. A function generic over
/// it names the buffers it works on as `Buf<T>`, and has to add
/// `where Rgb<T>: Pixel<Subpixel = T>`, which `image` does not let a trait imply.
pub(crate) trait Channel:
    Primitive + Into<f32> + Clamp<f32> + Send + Sync + 'static
{
    /// The brightest level: white.
    const MAX: Self;
    fn widen(self) -> u32;
    /// The level `v`, which is at most `MAX`.
    fn narrow(v: u32) -> Self;
}

impl Channel for u8 {
    const MAX: u8 = u8::MAX;
    fn widen(self) -> u32 {
        self as u32
    }
    fn narrow(v: u32) -> u8 {
        v as u8
    }
}

impl Channel for u16 {
    const MAX: u16 = u16::MAX;
    fn widen(self) -> u32 {
        self as u32
    }
    fn narrow(v: u32) -> u16 {
        v as u16
    }
}

/// The grey of a 16-bit photo reduced to 8 bits, without making that copy.
fn gray8_of_16(img: &Rgb16Image) -> GrayImage {
    let (w, h) = img.dimensions();
    let mut gray = GrayImage::new(w, h);
    gray.par_chunks_mut(w as usize)
        .zip(img.par_chunks(3 * w as usize))
        .for_each(|(row, src)| {
            for (g, p) in row.iter_mut().zip(src.chunks_exact(3)) {
                *g = Rgb([eight(p[0]), eight(p[1]), eight(p[2])]).to_luma().0[0];
            }
        });
    gray
}

/// A 16-bit level as the nearest 8-bit one: `round(v · 255 / 65535)`, which is
/// what `image` does when it converts.
fn eight(v: u16) -> u8 {
    ((v as u32 + 128) / 257) as u8
}

/// A photo as the steps work on it.
pub(crate) enum Photo {
    Eight(RgbImage),
    Sixteen(Rgb16Image),
}

/// Run `$body` on the pixels of a `Photo` (`$img` is a reference to them) and
/// make a `Photo` of the same depth of what it gives.
macro_rules! on_photo {
    ($photo:expr, |$img:ident| $body:expr) => {
        match &$photo {
            $crate::imaging::deep::Photo::Eight($img) => $crate::imaging::deep::Photo::Eight($body),
            $crate::imaging::deep::Photo::Sixteen($img) => {
                $crate::imaging::deep::Photo::Sixteen($body)
            }
        }
    };
}
pub(crate) use on_photo;

impl Photo {
    /// `deep`: whether a photo with more than 8 bits is kept as it is.
    fn from_dynamic(img: DynamicImage, deep: bool) -> Photo {
        let is_deep = matches!(
            img,
            DynamicImage::ImageRgb16(_)
                | DynamicImage::ImageRgba16(_)
                | DynamicImage::ImageLuma16(_)
                | DynamicImage::ImageLumaA16(_)
        );
        if deep && is_deep {
            Photo::Sixteen(img.into_rgb16())
        } else {
            Photo::Eight(img.into_rgb8())
        }
    }

    pub(crate) fn dimensions(&self) -> (u32, u32) {
        match self {
            Photo::Eight(img) => img.dimensions(),
            Photo::Sixteen(img) => img.dimensions(),
        }
    }

    /// Bits per channel.
    pub(crate) fn bits(&self) -> u8 {
        match self {
            Photo::Eight(_) => 8,
            Photo::Sixteen(_) => 16,
        }
    }

    /// The photo in grey, 8 bits.
    pub(crate) fn gray8(&self) -> GrayImage {
        match self {
            Photo::Eight(img) => image::imageops::grayscale(img),
            Photo::Sixteen(img) => gray8_of_16(img),
        }
    }

    /// The photo with 8 bits per channel.
    pub(crate) fn into_eight(self) -> RgbImage {
        match self {
            Photo::Eight(img) => img,
            Photo::Sixteen(img) => reduce(&img),
        }
    }
}

/// Every sample rounded to the nearest 8-bit level.
pub(crate) fn reduce(img: &Rgb16Image) -> RgbImage {
    let (w, h) = img.dimensions();
    let raw: Vec<u8> = img.as_raw().par_iter().map(|&v| eight(v)).collect();
    RgbImage::from_raw(w, h, raw).expect("the buffer matches the dimensions")
}

/// The file, with the depth it has if `deep` (a 16-bit file stays 16-bit),
/// otherwise reduced to 8 bits, as `open_rgb` does.
pub(crate) fn open_photo_as(path: &Path, deep: bool) -> Result<Photo> {
    Ok(Photo::from_dynamic(open_image(path)?, deep))
}

/// The file with the depth it has.
pub(crate) fn open_photo(path: &Path) -> Result<Photo> {
    open_photo_as(path, true)
}

/// Whether a photo written in `format` can hold more than 8 bits.
pub(crate) fn keeps_depth(format: ArchiveFormat) -> bool {
    format != ArchiveFormat::Jpeg
}

/// How many bits per channel the file at `path` has, read from its header.
pub(crate) fn bits_per_channel(path: &Path) -> Result<u8> {
    if crate::heic::is_heif(path) {
        return Ok(8);
    }
    let color = ImageReader::open(path)?
        .with_guessed_format()?
        .into_decoder()?
        .color_type();
    Ok(8 * (color.bytes_per_pixel() / color.channel_count()))
}

/// Deflate with a predictor, as for 8 bits, and the sRGB profile.
fn encode_tiff16(img: &Rgb16Image) -> Result<Vec<u8>> {
    let mut buf = std::io::Cursor::new(Vec::new());
    let mut tiff = TiffEncoder::new(&mut buf)?
        .with_compression(Compression::Deflate(DeflateLevel::Balanced))
        .with_predictor(Predictor::Horizontal);
    let mut image = tiff.new_image::<RGB16>(img.width(), img.height())?;
    image
        .encoder()
        .write_tag(Tag::IccProfile, crate::icc::srgb())?;
    image.write_data(img.as_raw())?;
    Ok(buf.into_inner())
}

fn encode_png16(img: &Rgb16Image) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut encoder =
        PngEncoder::new_with_quality(&mut buf, CompressionType::Default, FilterType::Adaptive);
    encoder.set_icc_profile(crate::icc::srgb().to_vec())?;
    encoder.write_image(
        img.as_raw().as_bytes(),
        img.width(),
        img.height(),
        ExtendedColorType::Rgb16,
    )?;
    Ok(buf)
}

/// Write the photo in the format its file name says. A 16-bit photo is written
/// with 16 bits to a `.tif` or `.png`, and reduced to 8 for a `.jpg`.
pub(crate) fn save_photo(photo: &Photo, path: &Path) -> Result<()> {
    match photo {
        Photo::Eight(img) => save_rgb(img, path),
        Photo::Sixteen(img) => {
            let bytes = match ArchiveFormat::of(path) {
                ArchiveFormat::Jpeg => return save_rgb(&reduce(img), path),
                ArchiveFormat::Tiff => encode_tiff16(img)?,
                ArchiveFormat::Png => encode_png16(img)?,
            };
            std::fs::write(path, bytes)?;
            Ok(())
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// A 16-bit gradient: `from` to `to` over the width, the three channels a
    /// little apart, so no two levels of a row are the same.
    pub(crate) fn gradient(w: u32, h: u32, from: u16, to: u16) -> Rgb16Image {
        Rgb16Image::from_fn(w, h, |x, y| {
            let t = x as f64 / (w - 1) as f64;
            let v = from as f64 + (to - from) as f64 * t;
            let wobble = (y % 7) as f64;
            Rgb([
                (v + wobble).round().min(65535.0) as u16,
                (v * 0.97 + 300.0).round().min(65535.0) as u16,
                (v * 0.9 + 900.0 - wobble).round().min(65535.0) as u16,
            ])
        })
    }

    pub(crate) fn temp(name: &str) -> std::path::PathBuf {
        crate::icc::testing::temp_dir(name)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::icc::testing::profile_in;

    fn deep_formats() -> [&'static str; 2] {
        ["tif", "png"]
    }

    #[test]
    fn a_16_bit_photo_is_written_and_read_back_as_it_is() {
        let dir = temp("deep_round_trip");
        let img = gradient(150, 120, 3000, 60000);
        for ext in deep_formats() {
            let path = dir.join(format!("photo.{ext}"));
            save_photo(&Photo::Sixteen(img.clone()), &path).unwrap();
            assert_eq!(bits_per_channel(&path).unwrap(), 16, "{ext}");
            let Photo::Sixteen(back) = open_photo(&path).unwrap() else {
                panic!("{ext}: not 16-bit");
            };
            assert!(back == img, "{ext}: pixels differ");
            assert_eq!(
                profile_in(&path).as_deref(),
                Some(crate::icc::srgb()),
                "{ext}: profile"
            );
        }
    }

    #[test]
    fn a_16_bit_photo_is_reduced_for_a_jpeg_and_for_the_8_bit_readers() {
        let dir = temp("deep_reduce");
        let img = gradient(150, 120, 3000, 60000);
        let reference = DynamicImage::ImageRgb16(img.clone()).into_rgb8();
        assert!(reduce(&img) == reference, "reducing is what image does");
        assert!(
            Photo::Sixteen(img.clone()).gray8() == image::imageops::grayscale(&reference),
            "the grey is the grey of the reduced photo"
        );

        let jpg = dir.join("photo.jpg");
        save_photo(&Photo::Sixteen(img.clone()), &jpg).unwrap();
        assert_eq!(bits_per_channel(&jpg).unwrap(), 8);
        for ext in deep_formats() {
            let path = dir.join(format!("photo.{ext}"));
            save_photo(&Photo::Sixteen(img.clone()), &path).unwrap();
            assert!(
                crate::imaging::open_rgb(&path).unwrap() == reference,
                "{ext}: open_rgb"
            );
            let Photo::Eight(eight) = open_photo_as(&path, false).unwrap() else {
                panic!("{ext}: not reduced");
            };
            assert!(eight == reference, "{ext}: open without depth");
        }
    }

    #[test]
    fn an_8_bit_photo_stays_8_bit_in_every_format() {
        let dir = temp("deep_eight");
        let img = RgbImage::from_fn(130, 100, |x, y| Rgb([x as u8, y as u8, (x + y) as u8]));
        for ext in ["jpg", "tif", "png"] {
            let path = dir.join(format!("photo.{ext}"));
            save_photo(&Photo::Eight(img.clone()), &path).unwrap();
            assert_eq!(bits_per_channel(&path).unwrap(), 8, "{ext}");
            assert!(
                matches!(open_photo(&path).unwrap(), Photo::Eight(_)),
                "{ext}"
            );
        }
    }

    #[test]
    fn grey_16_bit_scans_open_as_16_bit_colour() {
        let dir = temp("deep_grey");
        let grey = image::ImageBuffer::<image::Luma<u16>, Vec<u16>>::from_fn(130, 100, |x, y| {
            image::Luma([(x * 400 + y * 3) as u16])
        });
        for ext in deep_formats() {
            let path = dir.join(format!("grey.{ext}"));
            DynamicImage::ImageLuma16(grey.clone()).save(&path).unwrap();
            let Photo::Sixteen(img) = open_photo(&path).unwrap() else {
                panic!("{ext}: not 16-bit");
            };
            for (x, y) in [(0, 0), (60, 40), (129, 99)] {
                let want = grey.get_pixel(x, y)[0];
                assert_eq!(img.get_pixel(x, y).0, [want; 3], "{ext} at {x},{y}");
            }
        }
    }

    /// The metadata a scan is given when it is filed is written into the file in
    /// place, which has to leave 16-bit pixels, and the profile, alone.
    #[test]
    fn writing_the_metadata_keeps_the_16_bit_pixels_and_the_profile() {
        use crate::dates::{PhotoDate, Precision};
        let dir = temp("deep_exif");
        let img = gradient(150, 120, 3000, 60000);
        let date = PhotoDate::new(Some(1974), Some(6), Precision::Exact);
        for ext in deep_formats() {
            let path = dir.join(format!("photo.{ext}"));
            save_photo(&Photo::Sixteen(img.clone()), &path).unwrap();
            for (caption, people) in [
                (Some("Grandma at the lake"), vec!["Anna".to_string()]),
                (None, vec![]),
            ] {
                crate::exif::write_provenance(&path, "a/b.tif", date, caption, &people, None);
                let written = std::fs::read(&path).unwrap();
                assert!(
                    written.windows(14).any(|w| w == b"Photo Archiver"),
                    "{ext}: the metadata is in the file"
                );
                let Photo::Sixteen(back) = open_photo(&path).unwrap() else {
                    panic!("{ext}: not 16-bit any more");
                };
                assert!(back == img, "{ext}: pixels after the metadata");
                assert_eq!(bits_per_channel(&path).unwrap(), 16, "{ext}");
                assert_eq!(
                    profile_in(&path).as_deref(),
                    Some(crate::icc::srgb()),
                    "{ext}: profile after the metadata"
                );
            }
        }
    }
}
