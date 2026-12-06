//! HEIC and HEIF photos, the format an iPhone writes. This is the one place that
//! knows how they are decoded: everything else asks `is_heif`, `decode` and
//! `dimensions`, so another decoder only has to change this file.
//!
//! The decoder is `zune-heic`: pure Rust with its own HEVC decoder, so no system
//! library is needed on any platform (libheif and libde265 would be, and are LGPL).
//! On the photos it was tried on, grids, rotation, mirroring and cropping come out
//! the way libheif's do. It decodes 8-bit photos only. HEVC is covered by patents
//! that the licence of the crate does not grant.
//!
//! The decoder applies the rotation, mirroring and cropping the file stores, so
//! the EXIF orientation of a HEIC must not be applied a second time.

use std::io::Read;
use std::path::Path;

use anyhow::{anyhow, bail, Result};
use image::RgbImage;
use moxcms::{ColorProfile, Layout, TransformOptions};
use zune_heic::zune_core::bytestream::ZCursor;
use zune_heic::zune_core::colorspace::ColorSpace;
use zune_heic::zune_core::options::DecoderOptions;
use zune_heic::{HeicErrors, HeifDecoder, NalError};

/// The longest side the decoder accepts; its default is 16536.
const MAX_SIDE: usize = 32_768;
/// A hostile file can claim any size; no photo here comes near this.
const MAX_PIXELS: usize = 150_000_000;
/// The decoder reads the picture data into memory; its default cap is 16 MB.
const MAX_DATA: usize = 512 << 20;

const BRANDS: [&[u8; 4]; 10] = [
    b"heic", b"heix", b"hevc", b"hevx", b"heim", b"heis", b"hevm", b"hevs", b"mif1", b"msf1",
];

/// Whether the file is a HEIF container, by what it holds and not by its name.
pub fn is_heif(path: &Path) -> bool {
    let mut head = [0u8; 64];
    let Ok(read) = std::fs::File::open(path).and_then(|mut f| f.read(&mut head)) else {
        return false;
    };
    let head = &head[..read];
    if head.len() < 16 || &head[4..8] != b"ftyp" {
        return false;
    }
    let size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
    let end = size.clamp(16, head.len());
    // The major brand, then the compatible ones (the minor version sits between).
    let brands = std::iter::once(&head[8..12]).chain(head[16..end].chunks_exact(4));
    brands
        .into_iter()
        .any(|b| BRANDS.iter().any(|k| &k[..] == b))
}

fn options() -> DecoderOptions {
    // The same decoder on every platform: not Apple's, which differs in the last bit.
    DecoderOptions::default()
        .hvec_set_use_videotoolbox(false)
        .set_max_width(MAX_SIDE)
        .set_max_height(MAX_SIDE)
        .set_hevc_max_mdat_size(MAX_DATA)
}

/// Run the decoder, which must never take the app down with it: a damaged file
/// can make it panic instead of returning an error.
fn guarded<T>(work: impl FnOnce() -> Result<T> + std::panic::UnwindSafe) -> Result<T> {
    std::panic::catch_unwind(work)
        .unwrap_or_else(|_| bail!("The HEIC decoder failed on this file; it may be damaged"))
}

fn unreadable(e: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("This HEIC photo cannot be read: {e}")
}

fn undecodable(e: HeicErrors) -> anyhow::Error {
    match e {
        HeicErrors::NalErrors(NalError::ParameterOutOfRange { field, .. })
            if field.contains("bit_depth") =>
        {
            anyhow!("This HEIC photo is not 8-bit, which the HEIC decoder does not support")
        }
        e => unreadable(e),
    }
}

fn read(path: &Path) -> Result<Vec<u8>> {
    let size = std::fs::metadata(path)?.len();
    if size as usize > MAX_DATA {
        bail!("This HEIC photo is too large to open");
    }
    Ok(std::fs::read(path)?)
}

/// The size of the photo as it is shown: rotation, mirroring and cropping applied.
pub fn dimensions(path: &Path) -> Result<(u32, u32)> {
    let bytes = read(path)?;
    guarded(|| {
        let mut d = HeifDecoder::new_with_options(ZCursor::new(&bytes), options());
        d.decode_headers().map_err(undecodable)?;
        match (d.width(), d.height()) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Ok((w as u32, h as u32)),
            _ => Err(unreadable("it has no picture")),
        }
    })
}

/// The photo as it is shown, in sRGB.
pub fn decode(path: &Path) -> Result<RgbImage> {
    let bytes = read(path)?;
    guarded(|| decode_bytes(&bytes))
}

fn decode_bytes(bytes: &[u8]) -> Result<RgbImage> {
    let mut d = HeifDecoder::new_with_options(ZCursor::new(bytes), options());
    d.decode_headers().map_err(undecodable)?;
    let (Some(w), Some(h), Some(space)) = (d.width(), d.height(), d.colorspace()) else {
        return Err(unreadable("it has no picture"));
    };
    if w == 0 || h == 0 || w.saturating_mul(h) > MAX_PIXELS {
        bail!("This HEIC photo is too large to open ({w}×{h} pixels)");
    }
    let pixels = d.decode().map_err(undecodable)?;
    let mut rgb = match space {
        ColorSpace::RGB => pixels,
        ColorSpace::RGBA => pixels
            .chunks_exact(4)
            .flat_map(|p| [p[0], p[1], p[2]])
            .collect(),
        ColorSpace::Luma => pixels.iter().flat_map(|&v| [v, v, v]).collect(),
        ColorSpace::LumaA => pixels
            .chunks_exact(2)
            .flat_map(|p| [p[0], p[0], p[0]])
            .collect(),
        other => bail!("This HEIC photo cannot be read: unsupported colours ({other:?})"),
    };
    if let Some(icc) = d.icc_data() {
        to_srgb(&mut rgb, icc);
    }
    RgbImage::from_raw(w as u32, h as u32, rgb).ok_or_else(|| unreadable("its size is wrong"))
}

/// An iPhone tags its photos Display P3, which shows duller as sRGB. The rest of
/// the app works in sRGB and writes no profile, so convert. A profile that cannot
/// be used leaves the pixels as they are.
fn to_srgb(rgb: &mut Vec<u8>, icc: &[u8]) {
    let converted = (|| {
        let from = ColorProfile::new_from_slice(icc).ok()?;
        let to = ColorProfile::new_srgb();
        let transform = from
            .create_transform_8bit(Layout::Rgb, &to, Layout::Rgb, TransformOptions::default())
            .ok()?;
        let mut out = vec![0u8; rgb.len()];
        transform.transform(rgb, &mut out).ok()?;
        Some(out)
    })();
    if let Some(out) = converted {
        *rgb = out;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    // `plain.heic` is a crop of a public-domain photograph, encoded by libheif.
    // `iphone-like.heic` is made by hand to look like an iPhone photo: a grid of
    // 64 px tiles of four colour blocks (red and green over blue and yellow), cut
    // to a clap and turned by an irot, with a Display P3 profile and an EXIF
    // orientation that must not be applied on top. `ten-bit.heic` is the same
    // blocks in 10 bits. The HEVC in all three comes from x265.
    fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    fn near(p: &Rgb<u8>, want: [i32; 3]) -> bool {
        p.0.iter()
            .zip(want)
            .all(|(&a, b)| (a as i32 - b).abs() <= 30)
    }

    #[test]
    fn a_heic_is_told_by_what_it_holds_and_not_by_its_name() {
        let dir = std::env::temp_dir().join(format!("pa_heic_sniff_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(is_heif(&fixture("plain.heic")));
        assert!(is_heif(&fixture("iphone-like.heic")));

        let renamed = dir.join("IMG_0001.jpg");
        std::fs::copy(fixture("plain.heic"), &renamed).unwrap();
        assert!(is_heif(&renamed));
        assert!(crate::imaging::open_rgb(&renamed).is_ok());

        let jpeg = dir.join("a.heic");
        crate::imaging::save_rgb(&RgbImage::new(8, 8), &jpeg).unwrap();
        assert!(!is_heif(&jpeg));
        assert_eq!(crate::imaging::dimensions(&jpeg).unwrap(), (8, 8));
        std::fs::write(dir.join("tiny"), b"ftyp").unwrap();
        assert!(!is_heif(&dir.join("tiny")));
        assert!(!is_heif(&dir.join("missing")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_plain_heic_decodes() {
        let path = fixture("plain.heic");
        assert_eq!(dimensions(&path).unwrap(), (96, 64));
        let img = decode(&path).unwrap();
        assert_eq!(img.dimensions(), (96, 64));
        let lumas: Vec<u32> = img
            .pixels()
            .map(|p| p.0.iter().map(|&c| c as u32).sum())
            .collect();
        assert!(
            lumas.iter().max().unwrap() - lumas.iter().min().unwrap() > 300,
            "blank"
        );
    }

    #[test]
    fn a_phone_photo_comes_out_cropped_and_turned_and_in_srgb() {
        let path = fixture("iphone-like.heic");
        // The file says 192×128; its clap cuts 120×180 out of the turned 128×192.
        assert_eq!(dimensions(&path).unwrap(), (120, 180));
        let img = decode(&path).unwrap();
        assert_eq!(img.dimensions(), (120, 180));
        // A quarter turn clockwise: blue and red over yellow and green, stronger
        // than the blocks are stored because the P3 profile was converted to sRGB.
        let at = |x, y| *img.get_pixel(x, y);
        assert!(near(&at(20, 20), [45, 68, 215]), "{:?}", at(20, 20));
        assert!(near(&at(100, 20), [227, 20, 38]), "{:?}", at(100, 20));
        assert!(near(&at(20, 160), [218, 196, 0]), "{:?}", at(20, 160));
        assert!(near(&at(100, 160), [0, 175, 46]), "{:?}", at(100, 160));

        // The EXIF says orientation 6, and applying it would turn the photo twice.
        let mut file = std::io::BufReader::new(std::fs::File::open(&path).unwrap());
        let exif = ::exif::Reader::new()
            .read_from_container(&mut file)
            .unwrap();
        let tag = exif
            .get_field(::exif::Tag::Orientation, ::exif::In::PRIMARY)
            .unwrap();
        assert_eq!(tag.value.get_uint(0), Some(6));
        assert_eq!(crate::exif::read_orientation(&path), None);
        let shown = crate::imaging::open_oriented(&path).unwrap();
        assert_eq!(shown.dimensions(), (120, 180));
        assert_eq!(shown.get_pixel(20, 20), img.get_pixel(20, 20));
    }

    #[test]
    fn a_ten_bit_heic_is_refused_in_plain_words() {
        let err = decode(&fixture("ten-bit.heic")).unwrap_err().to_string();
        assert_eq!(
            err,
            "This HEIC photo is not 8-bit, which the HEIC decoder does not support"
        );
        // Its size can still be read, so the photo shows up in the library.
        assert_eq!(dimensions(&fixture("ten-bit.heic")).unwrap(), (192, 128));
    }

    #[test]
    fn a_damaged_heic_is_an_error_and_never_a_crash() {
        let dir = std::env::temp_dir().join(format!("pa_heic_bad_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bad.heic");

        // Cut short, as when a copy was interrupted.
        for name in ["plain.heic", "iphone-like.heic"] {
            let whole = std::fs::read(fixture(name)).unwrap();
            for keep in [16, 100, whole.len() / 2, whole.len() - 1] {
                std::fs::write(&path, &whole[..keep]).unwrap();
                let err = decode(&path).unwrap_err().to_string();
                assert!(
                    err.starts_with("This HEIC") || err.starts_with("The HEIC"),
                    "{err}"
                );
            }
        }

        // Garbage inside: whatever comes out, it comes back.
        let whole = std::fs::read(fixture("iphone-like.heic")).unwrap();
        let mut seed = 0x2545F4914F6CDD1Du64;
        for _ in 0..200 {
            let mut bytes = whole.clone();
            for _ in 0..4 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let at = seed as usize % bytes.len();
                bytes[at] = (seed >> 32) as u8;
            }
            std::fs::write(&path, &bytes).unwrap();
            let _ = decode(&path);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn display_p3_is_converted_and_srgb_is_left_alone() {
        let p3 = ColorProfile::new_display_p3().encode().unwrap();
        let srgb = ColorProfile::new_srgb().encode().unwrap();
        let px = [
            255, 0, 0, 200, 120, 40, 128, 128, 128, 0, 0, 0, 255, 255, 255,
        ];

        let mut same = px.to_vec();
        to_srgb(&mut same, &srgb);
        assert_eq!(same, px);

        let mut wide = px.to_vec();
        to_srgb(&mut wide, &p3);
        // Greys stay grey and the ends of the range stay put…
        assert_eq!(wide[6..9], [128, 128, 128]);
        assert_eq!(wide[9..15], [0, 0, 0, 255, 255, 255]);
        // …a colour keeps its hue but gets stronger: P3 reaches further than sRGB.
        assert_eq!(wide[0..3], [255, 0, 0]);
        assert!(wide[3] > 200 && wide[4] < 120 && wide[5] < 40, "{wide:?}");

        let mut junk = px.to_vec();
        to_srgb(&mut junk, b"not a profile");
        assert_eq!(junk, px);
    }
}
