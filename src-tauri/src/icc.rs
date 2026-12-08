//! Colour profiles. A scan can say what its numbers mean: Adobe RGB, ProPhoto,
//! Display P3, a scanner's own profile, a grey profile on a greyscale scan. The
//! rest of the app works in sRGB, so opening a file converts from the profile it
//! declares (`to_srgb`, called from `imaging::open_image`, the one place every
//! decoding goes through), and every file the app encodes carries an sRGB profile
//! (`srgb`), so that other programs know what its numbers mean.
//!
//! **Not twice.** A step opens the archive copy, works, and writes it with the sRGB
//! profile; the next step then finds sRGB and leaves the pixels alone. A JPEG scan
//! filed with no step is copied as it is, so it keeps its own profile until the
//! first step, which converts from it. A file with no profile, or with one that is
//! sRGB, decodes to exactly the pixels it always did: sRGB is told by what the
//! profile does (a transform of a grid of colours that moves none of them by more
//! than one level), not by its name or its bytes, since every vendor writes its
//! own. A profile that is damaged, or is not one for the pixels it came with (a
//! CMYK profile on an RGB photo), is not an error: the photo is taken as sRGB.
//!
//! A PNG with no profile can still say what it means in its `gAMA` and `cHRM`
//! chunks; those are read when there is neither an `iCCP` nor an `sRGB` chunk.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use image::{DynamicImage, ImageBuffer, Pixel};
use moxcms::{
    curve_from_gamma, CmsError, ColorProfile, DataColorSpace, Layout, TransformExecutor,
    TransformOptions, XyY, Xyzd,
};

/// The sRGB profile written into every file the app encodes: moxcms's own, a few
/// hundred bytes, public domain.
pub fn srgb() -> &'static [u8] {
    static SRGB: OnceLock<Vec<u8>> = OnceLock::new();
    SRGB.get_or_init(|| {
        ColorProfile::new_srgb()
            .encode()
            .expect("the sRGB profile can be written")
    })
}

/// A sample of an image: a byte or a 16-bit value.
trait Sample: Copy + Default + Send + Sync + 'static {
    const MAX: u32;
    fn from_level(v: u32) -> Self;
    fn level(self) -> u32;
    fn executor(
        from: &ColorProfile,
        src: Layout,
        to: &ColorProfile,
        dst: Layout,
    ) -> Result<Arc<dyn TransformExecutor<Self> + Send + Sync>, CmsError>;
}

impl Sample for u8 {
    const MAX: u32 = 255;
    fn from_level(v: u32) -> Self {
        v as u8
    }
    fn level(self) -> u32 {
        self as u32
    }
    fn executor(
        from: &ColorProfile,
        src: Layout,
        to: &ColorProfile,
        dst: Layout,
    ) -> Result<Arc<dyn TransformExecutor<Self> + Send + Sync>, CmsError> {
        from.create_transform_8bit(src, to, dst, TransformOptions::default())
    }
}

impl Sample for u16 {
    const MAX: u32 = 65535;
    fn from_level(v: u32) -> Self {
        v as u16
    }
    fn level(self) -> u32 {
        self as u32
    }
    fn executor(
        from: &ColorProfile,
        src: Layout,
        to: &ColorProfile,
        dst: Layout,
    ) -> Result<Arc<dyn TransformExecutor<Self> + Send + Sync>, CmsError> {
        from.create_transform_16bit(src, to, dst, TransformOptions::default())
    }
}

/// How the samples of an image are laid out before and after, and what kind of
/// profile fits them. A grey image comes out as RGB: sRGB has no grey.
#[derive(Clone, Copy)]
struct Shape {
    from: Layout,
    to: Layout,
    space: DataColorSpace,
}

const RGB: Shape = Shape {
    from: Layout::Rgb,
    to: Layout::Rgb,
    space: DataColorSpace::Rgb,
};
const RGBA: Shape = Shape {
    from: Layout::Rgba,
    to: Layout::Rgba,
    space: DataColorSpace::Rgb,
};
const GRAY: Shape = Shape {
    from: Layout::Gray,
    to: Layout::Rgb,
    space: DataColorSpace::Gray,
};
const GRAY_ALPHA: Shape = Shape {
    from: Layout::GrayAlpha,
    to: Layout::Rgba,
    space: DataColorSpace::Gray,
};

/// Whether what the transform does to a grid of colours is nothing: no more than
/// one level of a byte, which is what the vendors' sRGB profiles come to. Any
/// real profile, Adobe RGB or a scanner's, moves some colour far more.
fn is_srgb<T: Sample>(exec: &dyn TransformExecutor<T>, shape: Shape) -> bool {
    let grey = shape.space == DataColorSpace::Gray;
    let (mut src, mut want) = (Vec::new(), Vec::new());
    let mut push = |c: [u32; 3]| {
        let c = c.map(T::from_level);
        if grey {
            src.push(c[0]);
            want.extend([c[0]; 3]);
        } else {
            src.extend(c);
            want.extend(c);
        }
        if shape.from.has_alpha() {
            src.push(T::from_level(T::MAX));
            want.push(T::from_level(T::MAX));
        }
    };
    let level = |i: u32, n: u32| i * T::MAX / n;
    if grey {
        for g in 0..=64 {
            push([level(g, 64); 3]);
        }
    } else {
        for r in 0..=8 {
            for g in 0..=8 {
                for b in 0..=8 {
                    push([level(r, 8), level(g, 8), level(b, 8)]);
                }
            }
        }
    }
    let mut got = vec![T::default(); want.len()];
    if exec.transform(&src, &mut got).is_err() {
        return false;
    }
    got.iter().zip(&want).all(|(g, w)| {
        let diff = (g.level() as i64 - w.level() as i64).unsigned_abs();
        diff * 255 <= T::MAX as u64
    })
}

/// The samples of an image taken from `from` to sRGB, or `None` if there is
/// nothing to do: the profile is sRGB, or is not one that fits.
fn convert<T: Sample>(from: &ColorProfile, src: &[T], shape: Shape) -> Option<Vec<T>> {
    if from.color_space != shape.space {
        return None;
    }
    let exec = T::executor(from, shape.from, &ColorProfile::new_srgb(), shape.to).ok()?;
    if is_srgb(&*exec, shape) {
        return None;
    }
    let pixels = src.len() / shape.from.channels();
    let mut out = vec![T::default(); pixels * shape.to.channels()];
    exec.transform(src, &mut out).ok()?;
    Some(out)
}

fn convert_buffer<T: Sample, P: Pixel<Subpixel = T>, Q: Pixel<Subpixel = T>>(
    img: &ImageBuffer<P, Vec<T>>,
    from: &ColorProfile,
    shape: Shape,
) -> Option<ImageBuffer<Q, Vec<T>>> {
    let out = convert(from, img.as_raw(), shape)?;
    ImageBuffer::from_raw(img.width(), img.height(), out)
}

fn convert_image(img: &DynamicImage, icc: &[u8]) -> Option<DynamicImage> {
    use DynamicImage::*;
    let from = ColorProfile::new_from_slice(icc).ok()?;
    Some(match img {
        ImageRgb8(b) => ImageRgb8(convert_buffer(b, &from, RGB)?),
        ImageRgba8(b) => ImageRgba8(convert_buffer(b, &from, RGBA)?),
        ImageLuma8(b) => ImageRgb8(convert_buffer(b, &from, GRAY)?),
        ImageLumaA8(b) => ImageRgba8(convert_buffer(b, &from, GRAY_ALPHA)?),
        ImageRgb16(b) => ImageRgb16(convert_buffer(b, &from, RGB)?),
        ImageRgba16(b) => ImageRgba16(convert_buffer(b, &from, RGBA)?),
        ImageLuma16(b) => ImageRgb16(convert_buffer(b, &from, GRAY)?),
        ImageLumaA16(b) => ImageRgba16(convert_buffer(b, &from, GRAY_ALPHA)?),
        _ => return None,
    })
}

/// The picture in sRGB, given the profile its file declares. Without one, or with
/// one that is sRGB or cannot be used, it is returned as it is.
pub fn to_srgb(img: DynamicImage, icc: Option<&[u8]>) -> DynamicImage {
    let Some(icc) = icc.filter(|icc| *icc != srgb()) else {
        return img;
    };
    // A damaged profile can send the colour engine astray; the photo is not lost for it.
    let converted =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| convert_image(&img, icc)));
    match converted {
        Ok(Some(converted)) => converted,
        _ => img,
    }
}

/// What a PNG says about its colours in `gAMA` and `cHRM`, as a profile, when it
/// has no `iCCP` and no `sRGB` chunk. `None` when it says nothing, or says sRGB.
pub fn png_chunks_profile(path: &Path) -> Option<Vec<u8>> {
    let mut file = std::io::BufReader::new(std::fs::File::open(path).ok()?);
    let mut signature = [0u8; 8];
    file.read_exact(&mut signature).ok()?;
    if signature != *b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let (mut gamma, mut chroma) = (None, None);
    loop {
        let mut head = [0u8; 8];
        file.read_exact(&mut head).ok()?;
        let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
        match &head[4..8] {
            b"iCCP" | b"sRGB" => return None,
            b"IDAT" | b"IEND" => break,
            b"gAMA" if len == 4 => {
                let mut v = [0u8; 4];
                file.read_exact(&mut v).ok()?;
                gamma = Some(u32::from_be_bytes(v) as f64 / 100_000.0);
                file.seek(SeekFrom::Current(4)).ok()?;
            }
            b"cHRM" if len == 32 => {
                let mut v = [0u8; 32];
                file.read_exact(&mut v).ok()?;
                let at = |i: usize| {
                    let b = [v[4 * i], v[4 * i + 1], v[4 * i + 2], v[4 * i + 3]];
                    u32::from_be_bytes(b) as f64 / 100_000.0
                };
                chroma = Some(std::array::from_fn::<f64, 8, _>(at));
                file.seek(SeekFrom::Current(4)).ok()?;
            }
            _ => {
                file.seek(SeekFrom::Current(len as i64 + 4)).ok()?;
            }
        }
    }
    gamma_profile(gamma, chroma)
}

/// The white point and the red, green and blue primaries of sRGB, as `cHRM` has them.
const SRGB_CHROMA: [f64; 8] = [0.3127, 0.3290, 0.64, 0.33, 0.30, 0.60, 0.15, 0.06];
/// How far the exponent of a file's gamma, or a chromaticity, may be from sRGB's
/// and still pass for it: PNGs of sRGB photos say 0.45455 or 0.45, and round.
const GAMMA_SLACK: f64 = 0.1;
const CHROMA_SLACK: f64 = 0.01;

fn gamma_profile(gamma: Option<f64>, chroma: Option<[f64; 8]>) -> Option<Vec<u8>> {
    // `gAMA` is the exponent the picture was encoded with; light is its inverse.
    let exponent = gamma.filter(|g| *g > 0.0).map_or(2.2, |g| 1.0 / g);
    let chroma = chroma.unwrap_or(SRGB_CHROMA);
    let near_srgb = (exponent - 2.2).abs() <= GAMMA_SLACK
        && chroma
            .iter()
            .zip(SRGB_CHROMA)
            .all(|(a, b)| (a - b).abs() <= CHROMA_SLACK);
    let sane = chroma.iter().all(|c| (0.0..=1.0).contains(c))
        && chroma.iter().skip(1).step_by(2).all(|y| *y > 0.0);
    if near_srgb || !sane {
        return None;
    }
    let primary = |x: f64, y: f64| Xyzd {
        x: x / y,
        y: 1.0,
        z: (1.0 - x - y) / y,
    };
    let mut profile = ColorProfile::new_srgb();
    profile.update_rgb_colorimetry_triplet(
        XyY {
            x: chroma[0],
            y: chroma[1],
            yb: 1.0,
        },
        primary(chroma[2], chroma[3]),
        primary(chroma[4], chroma[5]),
        primary(chroma[6], chroma[7]),
    );
    let curve = curve_from_gamma(exponent as f32);
    profile.red_trc = Some(curve.clone());
    profile.green_trc = Some(curve.clone());
    profile.blue_trc = Some(curve);
    profile.encode().ok()
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use image::codecs::jpeg::JpegEncoder;
    use image::codecs::png::PngEncoder;
    use image::codecs::webp::WebPEncoder;
    use image::{ExtendedColorType, GrayImage, ImageEncoder, ImageReader, Rgb, RgbImage};
    use std::path::PathBuf;
    use tiff::encoder::colortype::{Gray8, RGB8};
    use tiff::encoder::TiffEncoder;
    use tiff::tags::Tag;

    /// Colours of sRGB that every profile can show, inside the gamut of each.
    pub(crate) const COLOURS: [[u8; 3]; 9] = [
        [200, 60, 40],
        [30, 160, 70],
        [60, 90, 200],
        [240, 220, 60],
        [128, 128, 128],
        [250, 250, 250],
        [12, 12, 12],
        [190, 120, 90],
        [90, 190, 200],
    ];
    /// A tile is big enough for a JPEG to keep its middle and for a TIFF to be
    /// worth a profile (the decoder reads none from a file of a few hundred pixels).
    pub(crate) const TILE: u32 = 40;

    /// The colours as tiles of a picture, in sRGB.
    pub(crate) fn tiles() -> RgbImage {
        RgbImage::from_fn(TILE * 3, TILE * 3, |x, y| {
            Rgb(COLOURS[(y / TILE * 3 + x / TILE) as usize])
        })
    }

    /// The middle of every tile.
    pub(crate) fn centres(img: &RgbImage) -> Vec<[u8; 3]> {
        (0..9)
            .map(|i| {
                img.get_pixel(i % 3 * TILE + TILE / 2, i / 3 * TILE + TILE / 2)
                    .0
            })
            .collect()
    }

    /// The most any channel of any tile differs between two pictures of tiles.
    pub(crate) fn tile_error(a: &RgbImage, b: &RgbImage) -> i32 {
        centres(a)
            .iter()
            .zip(centres(b))
            .flat_map(|(p, q)| (0..3).map(move |c| (p[c] as i32 - q[c] as i32).abs()))
            .max()
            .unwrap()
    }

    /// The numbers a picture in sRGB has in `profile`: what a program that works
    /// in that profile writes for the same colours.
    pub(crate) fn in_profile(img: &RgbImage, profile: &ColorProfile) -> RgbImage {
        let to = ColorProfile::new_srgb()
            .create_transform_8bit(
                Layout::Rgb,
                profile,
                Layout::Rgb,
                TransformOptions::default(),
            )
            .unwrap();
        let mut out = vec![0u8; img.as_raw().len()];
        to.transform(img.as_raw(), &mut out).unwrap();
        RgbImage::from_raw(img.width(), img.height(), out).unwrap()
    }

    /// `raw` (one byte per pixel for grey, three for RGB) written as it is, as a
    /// file of the kind `name` says, declaring `icc` as what its numbers mean (no
    /// profile at all if `icc` is `None`).
    pub(crate) fn write_samples(
        dir: &Path,
        name: &str,
        (w, h): (u32, u32),
        raw: &[u8],
        icc: Option<&[u8]>,
    ) -> PathBuf {
        let path = dir.join(name);
        let grey = raw.len() == (w * h) as usize;
        let colour = if grey {
            ExtendedColorType::L8
        } else {
            ExtendedColorType::Rgb8
        };
        let mut buf = Vec::new();
        match name.rsplit('.').next().unwrap() {
            "png" => {
                let mut e = PngEncoder::new(&mut buf);
                if let Some(icc) = icc {
                    e.set_icc_profile(icc.to_vec()).unwrap();
                }
                e.write_image(raw, w, h, colour).unwrap();
            }
            "jpg" => {
                let mut e = JpegEncoder::new_with_quality(&mut buf, 100);
                if let Some(icc) = icc {
                    e.set_icc_profile(icc.to_vec()).unwrap();
                }
                e.write_image(raw, w, h, colour).unwrap();
            }
            "webp" => {
                let mut e = WebPEncoder::new_lossless(&mut buf);
                if let Some(icc) = icc {
                    e.set_icc_profile(icc.to_vec()).unwrap();
                }
                e.write_image(raw, w, h, colour).unwrap();
            }
            "tif" => {
                let mut out = std::io::Cursor::new(Vec::new());
                let mut enc = TiffEncoder::new(&mut out).unwrap();
                if grey {
                    let mut image = enc.new_image::<Gray8>(w, h).unwrap();
                    if let Some(icc) = icc {
                        image.encoder().write_tag(Tag::IccProfile, icc).unwrap();
                    }
                    image.write_data(raw).unwrap();
                } else {
                    let mut image = enc.new_image::<RGB8>(w, h).unwrap();
                    if let Some(icc) = icc {
                        image.encoder().write_tag(Tag::IccProfile, icc).unwrap();
                    }
                    image.write_data(raw).unwrap();
                }
                buf = out.into_inner();
            }
            other => panic!("no writer for .{other}"),
        }
        std::fs::write(&path, buf).unwrap();
        path
    }

    pub(crate) fn write_tagged(
        dir: &Path,
        name: &str,
        img: &RgbImage,
        icc: Option<&[u8]>,
    ) -> PathBuf {
        write_samples(dir, name, img.dimensions(), img.as_raw(), icc)
    }

    pub(crate) fn write_grey(
        dir: &Path,
        name: &str,
        img: &GrayImage,
        icc: Option<&[u8]>,
    ) -> PathBuf {
        write_samples(dir, name, img.dimensions(), img.as_raw(), icc)
    }

    /// How a file decoded before profiles were read: its numbers, whatever they mean.
    pub(crate) fn plain(path: &Path) -> RgbImage {
        ImageReader::open(path)
            .unwrap()
            .with_guessed_format()
            .unwrap()
            .decode()
            .unwrap()
            .into_rgb8()
    }

    /// The profile a JPEG, PNG or TIFF file carries, found without the image crate.
    pub(crate) fn profile_in(path: &Path) -> Option<Vec<u8>> {
        let bytes = std::fs::read(path).unwrap();
        if bytes.starts_with(&[0xff, 0xd8]) {
            let mut parts: Vec<(u8, Vec<u8>)> = Vec::new();
            let mut at = 2;
            while at + 4 <= bytes.len() && bytes[at] == 0xff && bytes[at + 1] != 0xda {
                let end = at + 2 + u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]) as usize;
                let data = &bytes[at + 4..end];
                if bytes[at + 1] == 0xe2 && data.starts_with(b"ICC_PROFILE\0") {
                    parts.push((data[12], data[14..].to_vec()));
                }
                at = end;
            }
            parts.sort_by_key(|p| p.0);
            let whole: Vec<u8> = parts.into_iter().flat_map(|p| p.1).collect();
            return (!whole.is_empty()).then_some(whole);
        }
        if bytes.starts_with(b"\x89PNG") {
            let mut at = 8;
            while at + 12 <= bytes.len() {
                let len = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
                if &bytes[at + 4..at + 8] == b"iCCP" {
                    let data = &bytes[at + 8..at + 8 + len];
                    let name = data.iter().position(|&b| b == 0).unwrap();
                    let mut out = Vec::new();
                    std::io::Read::read_to_end(
                        &mut flate2::read::ZlibDecoder::new(&data[name + 2..]),
                        &mut out,
                    )
                    .unwrap();
                    return Some(out);
                }
                at += 12 + len;
            }
            return None;
        }
        let file = std::fs::File::open(path).unwrap();
        tiff::decoder::Decoder::new(std::io::BufReader::new(file))
            .ok()?
            .get_tag_u8_vec(Tag::IccProfile)
            .ok()
    }

    /// The segments a JPEG has before its image data, by what they hold: `jfif`,
    /// `exif`, `xmp`, `icc` (one entry per segment, so a profile in two segments
    /// is two) or `other`.
    pub(crate) fn jpeg_segments(path: &Path) -> Vec<&'static str> {
        let bytes = std::fs::read(path).unwrap();
        assert!(bytes.starts_with(&[0xff, 0xd8]), "not a JPEG");
        let mut kinds = Vec::new();
        let mut at = 2;
        while at + 4 <= bytes.len() && bytes[at] == 0xff && bytes[at + 1] != 0xda {
            let end = at + 2 + u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]) as usize;
            let data = &bytes[at + 4..end];
            kinds.push(match bytes[at + 1] {
                0xe0 => "jfif",
                0xe1 if data.starts_with(b"Exif\0\0") => "exif",
                0xe1 if data.starts_with(b"http://ns.adobe.com/xap/1.0/\0") => "xmp",
                0xe2 if data.starts_with(b"ICC_PROFILE\0") => "icc",
                _ => "other",
            });
            at = end;
        }
        kinds
    }

    /// The PNG with chunks added right after its header.
    pub(crate) fn add_png_chunks(path: &Path, chunks: &[(&[u8; 4], Vec<u8>)]) {
        let png = std::fs::read(path).unwrap();
        let mut out = png[..33].to_vec();
        for (kind, data) in chunks {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            let mut chunk = kind.to_vec();
            chunk.extend_from_slice(data);
            out.extend_from_slice(&chunk);
            out.extend_from_slice(&crc32fast::hash(&chunk).to_be_bytes());
        }
        out.extend_from_slice(&png[33..]);
        std::fs::write(path, out).unwrap();
    }

    pub(crate) fn temp_dir(name: &str) -> crate::faces::Scratch {
        crate::faces::Scratch::new(&format!("icc_{name}"))
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::imaging::open_rgb;
    use image::{GrayImage, Luma, Rgb, RgbImage};
    use moxcms::ToneReprCurve;

    const FORMATS: [&str; 4] = ["a.png", "a.tif", "a.jpg", "a.webp"];

    /// A scan in another profile is read as the colours it was made from, whatever
    /// the file format. The numbers in the files are far from those colours, so a
    /// reader that ignores the profile is told.
    #[test]
    fn a_scan_in_another_profile_is_converted_to_srgb_in_every_format() {
        let dir = temp_dir("convert");
        let truth = tiles();
        for (name, profile, slack) in [
            ("Adobe RGB", ColorProfile::new_adobe_rgb(), 4),
            ("Display P3", ColorProfile::new_display_p3(), 4),
            ("ProPhoto", ColorProfile::new_pro_photo_rgb(), 4),
        ] {
            let icc = profile.encode().unwrap();
            let numbers = in_profile(&truth, &profile);
            assert!(tile_error(&numbers, &truth) > 15, "{name} changes nothing");
            for file in FORMATS {
                let path = write_tagged(&dir, file, &numbers, Some(&icc));
                let off = tile_error(&open_rgb(&path).unwrap(), &truth);
                assert!(off <= slack, "{name} in {file} is {off} levels off");
                // Opening it as a picture, as the thumbnails and the hashes do.
                let shown = crate::imaging::open_image(&path).unwrap().into_rgb8();
                assert!(tile_error(&shown, &truth) <= slack, "{name} in {file}");
            }
        }
    }

    /// Red of sRGB is `0.7149` of the red of Adobe RGB, which has the same red
    /// primary but is brighter: in its 2.2 gamma that is 255 × 0.7149^(1/2.2) = 219.
    #[test]
    fn adobe_rgb_red_is_a_known_value() {
        let dir = temp_dir("anchor");
        let icc = ColorProfile::new_adobe_rgb().encode().unwrap();
        let red = RgbImage::from_pixel(120, 120, Rgb([219, 0, 0]));
        let path = write_tagged(&dir, "red.png", &red, Some(&icc));
        let read = open_rgb(&path).unwrap();
        let p = read.get_pixel(60, 60);
        assert!(p[0] >= 253 && p[1] <= 2 && p[2] <= 2, "{p:?}");
    }

    fn srgb_encode(light: f64) -> f64 {
        if light <= 0.0031308 {
            12.92 * light
        } else {
            1.055 * light.powf(1.0 / 2.4) - 0.055
        }
    }

    /// A scan in grey, with a grey profile (here gamma 1.8, the old Mac default),
    /// comes out as RGB greys of the right lightness.
    #[test]
    fn a_grey_scan_is_converted_with_its_grey_profile() {
        let dir = temp_dir("grey");
        let icc = ColorProfile::new_gray_with_gamma(1.8).encode().unwrap();
        let ramp = GrayImage::from_fn(256, 64, |x, _| Luma([x as u8]));
        for file in ["g.png", "g.tif", "g.jpg"] {
            let path = write_grey(&dir, file, &ramp, Some(&icc));
            let read = open_rgb(&path).unwrap();
            let tolerance = if file == "g.jpg" { 4.0 } else { 2.0 };
            for x in (16..256).step_by(24) {
                let want = 255.0 * srgb_encode((x as f64 / 255.0).powf(1.8));
                let p = read.get_pixel(x, 30);
                assert_eq!(p[0], p[1]);
                assert_eq!(p[1], p[2]);
                assert!(
                    (p[0] as f64 - want).abs() <= tolerance,
                    "{file}: grey {x} is {} and not {want:.1}",
                    p[0]
                );
            }
            // Not what a reader that ignores the profile makes of it.
            assert!(read.get_pixel(40, 30)[0] > plain(&path).get_pixel(40, 30)[0] + 10);
        }
    }

    /// An sRGB profile is told by what it does, so another vendor's, with a table
    /// for its curve, is one too; and an image without a profile is untouched.
    /// Both come out as the very bytes the decoder gave, in every format.
    #[test]
    fn srgb_and_untagged_files_decode_as_they_always_did() {
        let dir = temp_dir("plain");
        // Every value of every channel, and some colours, so a stray level shows.
        let img = RgbImage::from_fn(256, 96, |x, y| {
            Rgb([x as u8, (255 - x) as u8, ((x * 7 + y * 3) % 256) as u8])
        });
        let mut table_profile = ColorProfile::new_srgb();
        table_profile.cicp = None;
        let table: Vec<u16> = (0..1024)
            .map(|i| {
                let v = i as f64 / 1023.0;
                let light = if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                };
                (light * 65535.0).round() as u16
            })
            .collect();
        for trc in [
            &mut table_profile.red_trc,
            &mut table_profile.green_trc,
            &mut table_profile.blue_trc,
        ] {
            *trc = Some(ToneReprCurve::Lut(table.clone()));
        }
        let vendor = table_profile.encode().unwrap();
        for (what, icc) in [
            ("none", None),
            ("ours", Some(srgb().to_vec())),
            ("a vendor's", Some(vendor)),
        ] {
            for file in FORMATS {
                let path = write_tagged(&dir, file, &img, icc.as_deref());
                assert!(
                    open_rgb(&path).unwrap() == plain(&path),
                    "{what} sRGB profile in {file}"
                );
            }
        }
    }

    /// A profile that cannot be used does not fail the photo: it is taken as sRGB.
    #[test]
    fn a_profile_that_cannot_be_used_leaves_the_photo_as_it_is() {
        let dir = temp_dir("broken");
        let img = in_profile(&tiles(), &ColorProfile::new_adobe_rgb());
        let adobe = ColorProfile::new_adobe_rgb().encode().unwrap();
        let mut not_a_profile = adobe.clone();
        not_a_profile[36..40].copy_from_slice(b"nope");
        let grey_on_colour = ColorProfile::new_gray_with_gamma(2.2).encode().unwrap();
        let cases: [(&str, Vec<u8>); 5] = [
            (
                "garbage",
                (0..300u32).map(|i| (i * 31 % 251) as u8).collect(),
            ),
            ("cut short", adobe[..adobe.len() / 2].to_vec()),
            ("just a header", adobe[..128].to_vec()),
            ("no signature", not_a_profile),
            ("a grey profile on a colour photo", grey_on_colour),
        ];
        for (what, icc) in cases {
            for file in FORMATS {
                let path = write_tagged(&dir, file, &img, Some(&icc));
                assert!(open_rgb(&path).unwrap() == plain(&path), "{what} in {file}");
            }
        }
        // A colour profile on a grey photo does not fit either.
        let grey = GrayImage::from_fn(120, 120, |x, _| Luma([x as u8]));
        let path = write_grey(&dir, "grey.png", &grey, Some(&adobe));
        assert!(open_rgb(&path).unwrap() == plain(&path));
    }

    /// What a PNG with no profile says in its `gAMA`, `cHRM` and `sRGB` chunks.
    #[test]
    fn a_png_without_a_profile_is_read_by_its_gamma_and_chromaticities() {
        let dir = temp_dir("chunks");
        let truth = tiles();
        let chunk = |v: &[u32]| v.iter().flat_map(|n| n.to_be_bytes()).collect::<Vec<u8>>();
        let gama = |g: u32| (b"gAMA", chunk(&[g]));
        let srgb_chromaticities = chunk(&[31270, 32900, 64000, 33000, 30000, 60000, 15000, 6000]);
        let adobe_chromaticities = chunk(&[31270, 32900, 64000, 33000, 21000, 71000, 15000, 6000]);
        let load = |name: &str, numbers: &RgbImage, chunks: &[(&[u8; 4], Vec<u8>)], icc| {
            let path = write_tagged(&dir, name, numbers, icc);
            add_png_chunks(&path, chunks);
            open_rgb(&path).unwrap()
        };

        // sRGB written the usual ways, or nothing: nothing changes.
        for (name, chunks) in [
            ("a.png", vec![]),
            ("b.png", vec![gama(45455)]),
            (
                "c.png",
                vec![gama(45455), (b"cHRM", srgb_chromaticities.clone())],
            ),
            ("d.png", vec![gama(100000), (b"sRGB", vec![0])]),
            ("e.png", vec![(b"cHRM", srgb_chromaticities.clone())]),
        ] {
            let path = write_tagged(&dir, name, &truth, None);
            add_png_chunks(&path, &chunks);
            assert!(open_rgb(&path).unwrap() == plain(&path), "{name}");
        }
        // Light written as it is (gamma 1): the colours it makes are lighter.
        let linear = load(
            "f.png",
            &RgbImage::from_pixel(120, 120, Rgb([128; 3])),
            &[gama(100000)],
            None,
        );
        let want = (255.0 * srgb_encode(128.0 / 255.0)).round() as i32;
        assert!((linear.get_pixel(60, 60)[0] as i32 - want).abs() <= 2);
        // The primaries of Adobe RGB, in gamma 2.2.
        let adobe = in_profile(&truth, &ColorProfile::new_adobe_rgb());
        let read = load(
            "g.png",
            &adobe,
            &[gama(45455), (b"cHRM", adobe_chromaticities.clone())],
            None,
        );
        assert!(
            tile_error(&read, &truth) <= 4,
            "{}",
            tile_error(&read, &truth)
        );
        // A profile is what counts when there is one.
        let icc = ColorProfile::new_adobe_rgb().encode().unwrap();
        let read = load("h.png", &adobe, &[gama(100000)], Some(&icc));
        assert!(tile_error(&read, &truth) <= 4);
    }

    /// Pixels with an alpha channel, and 16 bits to the sample, are converted too.
    #[test]
    fn alpha_and_sixteen_bits_survive_the_conversion() {
        let adobe = ColorProfile::new_adobe_rgb();
        let icc = adobe.encode().unwrap();
        let (w, h) = (4, 3);
        let px8 = [219u8, 0, 0, 77];
        let rgba = image::DynamicImage::ImageRgba8(image::RgbaImage::from_fn(w, h, |_, _| {
            image::Rgba(px8)
        }));
        let out = to_srgb(rgba, Some(&icc));
        let image::DynamicImage::ImageRgba8(out) = out else {
            panic!("still RGBA")
        };
        let p = out.get_pixel(1, 1);
        assert!(p[0] >= 253 && p[1] <= 2 && p[2] <= 2 && p[3] == 77, "{p:?}");

        let px16 = [219u16 * 257, 0, 0];
        let wide = image::DynamicImage::ImageRgb16(image::ImageBuffer::from_fn(w, h, |_, _| {
            image::Rgb(px16)
        }));
        let image::DynamicImage::ImageRgb16(out) = to_srgb(wide, Some(&icc)) else {
            panic!("still 16 bits")
        };
        let p = out.get_pixel(2, 2);
        assert!(p[0] >= 65000 && p[1] <= 300 && p[2] <= 300, "{p:?}");

        // Grey with alpha comes out as RGBA.
        let gray = ColorProfile::new_gray_with_gamma(1.8).encode().unwrap();
        let ga = image::DynamicImage::ImageLumaA8(image::GrayAlphaImage::from_fn(w, h, |_, _| {
            image::LumaA([100, 9])
        }));
        let image::DynamicImage::ImageRgba8(out) = to_srgb(ga, Some(&gray)) else {
            panic!("RGBA")
        };
        let p = out.get_pixel(0, 0);
        assert!(
            p[0] == p[1] && p[1] == p[2] && p[3] == 9 && p[0] > 100,
            "{p:?}"
        );
    }

    fn gradient() -> RgbImage {
        RgbImage::from_fn(131, 77, |x, y| {
            Rgb([(x * 2) as u8, (y * 3) as u8, ((x + y) * 5 % 256) as u8])
        })
    }

    /// Every format carries the profile, and keeps it, with the pixels, through
    /// the metadata that is written into the file again after every step.
    #[test]
    fn the_srgb_profile_is_written_and_survives_the_metadata() {
        use crate::dates::{PhotoDate, Precision};
        use crate::imaging::{save_rgb, ArchiveFormat};
        let dir = temp_dir("write");
        let img = gradient();
        let place = crate::places::Place {
            name: "Chalet Meier".to_string(),
            lat: Some(46.6242),
            lon: Some(8.0414),
            city: Some("Interlaken".to_string()),
            state: None,
            country: Some("Switzerland".to_string()),
        };
        for format in [ArchiveFormat::Jpeg, ArchiveFormat::Tiff, ArchiveFormat::Png] {
            let path = dir.join(format!("w.{}", format.ext()));
            save_rgb(&img, &path).unwrap();
            let pixels = open_rgb(&path).unwrap();
            if format != ArchiveFormat::Jpeg {
                assert!(pixels == img, "{format:?} is lossless");
            }
            assert_eq!(profile_in(&path).as_deref(), Some(srgb()), "{format:?}");
            let date = PhotoDate::new(Some(1978), Some(6), Precision::Exact);
            let people = ["Rosa Bühler".to_string()];
            for (caption, people, place) in [
                (None, &[][..], None),
                (Some("Am See"), &people[..], None),
                (Some("Am See"), &people[..], Some(&place)),
                (None, &[][..], None),
            ] {
                crate::exif::write_provenance(&path, "a/b.jpg", date, caption, people, place);
                assert_eq!(profile_in(&path).as_deref(), Some(srgb()), "{format:?}");
                assert!(open_rgb(&path).unwrap() == pixels, "{format:?} pixels");
            }
        }
    }

    /// A JPEG holds a profile of more than 64 KiB in several segments; a scanner's
    /// LUT profile is often that big. It is put together and used.
    #[test]
    fn a_profile_in_several_jpeg_segments_is_read_whole() {
        let dir = temp_dir("segments");
        let truth = tiles();
        let adobe = ColorProfile::new_adobe_rgb();
        let mut icc = adobe.encode().unwrap();
        icc.resize(150_000, 0);
        let path = write_tagged(&dir, "big.jpg", &in_profile(&truth, &adobe), Some(&icc));
        assert_eq!(profile_in(&path), Some(icc));
        assert!(tile_error(&open_rgb(&path).unwrap(), &truth) <= 4);
    }

    /// Whatever carries a picture to the screen or cuts it out of a scan has the
    /// profile too: the bytes of a JPEG made by `encode_jpeg`.
    #[test]
    fn a_jpeg_made_in_memory_carries_the_profile() {
        let dir = temp_dir("memory");
        let path = dir.join("m.jpg");
        std::fs::write(&path, crate::imaging::encode_jpeg(&tiles()).unwrap()).unwrap();
        assert_eq!(profile_in(&path).as_deref(), Some(srgb()));
    }

    #[test]
    fn our_own_profile_is_small_and_is_recognised_for_what_it_is() {
        assert!(srgb().len() < 1000, "{} bytes", srgb().len());
        let parsed = ColorProfile::new_from_slice(srgb()).unwrap();
        assert_eq!(parsed.color_space, DataColorSpace::Rgb);
        let img = image::DynamicImage::ImageRgb8(tiles());
        assert_eq!(to_srgb(img.clone(), Some(srgb())), img);
        assert_eq!(to_srgb(img.clone(), None), img);
    }
}
