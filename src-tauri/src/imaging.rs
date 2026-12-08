use std::path::Path;

use anyhow::{bail, Result};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{
    DynamicImage, ExtendedColorType, GrayImage, ImageDecoder, ImageEncoder, ImageFormat,
    ImageReader, Limits, Luma, Pixel, Rgb, RgbImage,
};
use imageproc::distance_transform::Norm;
use imageproc::geometric_transformations::{
    self as warp, rotate_about_center, Border, Interpolation, Projection,
};
use imageproc::geometry::min_area_rect;
use imageproc::point::Point;
use imageproc::region_labelling::{connected_components, Connectivity};
use rayon::prelude::*;
use tiff::encoder::colortype::RGB8;
use tiff::encoder::{Compression, DeflateLevel, Predictor, TiffEncoder};
use tiff::tags::Tag;

use crate::models::CropRect;

mod deep;
mod tone16;
pub(crate) use deep::{
    bits_per_channel, keeps_depth, on_photo, open_photo, open_photo_as, save_photo, Buf, Channel,
    Photo, Rgb16Image,
};

const JPEG_QUALITY: u8 = 97;

/// What the archive's copies are written as. Every file says which it is by its
/// extension, so photos filed under one setting stay what they are under another.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ArchiveFormat {
    #[default]
    Jpeg,
    Tiff,
    Png,
}

impl ArchiveFormat {
    pub fn parse(s: &str) -> Self {
        match s {
            "tiff" => Self::Tiff,
            "png" => Self::Png,
            _ => Self::Jpeg,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Jpeg => "jpeg",
            Self::Tiff => "tiff",
            Self::Png => "png",
        }
    }

    pub fn ext(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Tiff => "tif",
            Self::Png => "png",
        }
    }

    /// The format a file at `path` is written as, by its extension.
    pub fn of(path: &Path) -> Self {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ext.eq_ignore_ascii_case("tif") || ext.eq_ignore_ascii_case("tiff") {
            Self::Tiff
        } else if ext.eq_ignore_ascii_case("png") {
            Self::Png
        } else {
            Self::Jpeg
        }
    }
}

/// Decode any photo we take in, in sRGB: a colour profile the file declares is
/// converted from (see `icc`). A HEIC is told by its content, since an iPhone
/// photo is sometimes renamed, and is converted by its own decoder.
pub(crate) fn open_image(path: &Path) -> Result<DynamicImage> {
    if crate::heic::is_heif(path) {
        return Ok(DynamicImage::ImageRgb8(crate::heic::decode(path)?));
    }
    let reader = ImageReader::open(path)?.with_guessed_format()?;
    let png = reader.format() == Some(ImageFormat::Png);
    // What `ImageReader::decode` does, with the profile read on the way.
    let mut decoder = reader.into_decoder()?;
    let mut limits = Limits::default();
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;
    let mut profile = decoder.icc_profile().ok().flatten();
    if profile.is_none() && png {
        profile = crate::icc::png_chunks_profile(path);
    }
    let img = DynamicImage::from_decoder(decoder)?;
    Ok(crate::icc::to_srgb(img, profile.as_deref()))
}

pub(crate) fn open_rgb(path: &Path) -> Result<RgbImage> {
    Ok(open_image(path)?.into_rgb8())
}

/// The file as it is if a webview can show it; otherwise (TIFF, HEIC) a JPEG of it.
pub(crate) fn displayable(path: &Path) -> Result<Vec<u8>> {
    let shown = path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        ["jpg", "jpeg", "png", "webp", "gif", "bmp"]
            .iter()
            .any(|k| e.eq_ignore_ascii_case(k))
    });
    if shown && !crate::heic::is_heif(path) {
        Ok(std::fs::read(path)?)
    } else {
        encode_jpeg(&open_rgb(path)?)
    }
}

/// The size of a photo as it is shown, without decoding its pixels.
pub(crate) fn dimensions(path: &Path) -> Result<(u32, u32)> {
    if crate::heic::is_heif(path) {
        return crate::heic::dimensions(path);
    }
    Ok(ImageReader::open(path)?
        .with_guessed_format()?
        .into_dimensions()?)
}

/// The photo as a JPEG, with the sRGB profile its numbers are in.
pub(crate) fn encode_jpeg(img: &RgbImage) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut buf, JPEG_QUALITY);
    encoder.set_icc_profile(crate::icc::srgb().to_vec())?;
    encoder.write_image(
        img.as_raw(),
        img.width(),
        img.height(),
        ExtendedColorType::Rgb8,
    )?;
    Ok(buf)
}

/// Deflate with a predictor: the predictor is what lets it shrink a photograph.
fn encode_tiff(img: &RgbImage) -> Result<Vec<u8>> {
    let mut buf = std::io::Cursor::new(Vec::new());
    let mut tiff = TiffEncoder::new(&mut buf)?
        .with_compression(Compression::Deflate(DeflateLevel::Balanced))
        .with_predictor(Predictor::Horizontal);
    let mut image = tiff.new_image::<RGB8>(img.width(), img.height())?;
    image
        .encoder()
        .write_tag(Tag::IccProfile, crate::icc::srgb())?;
    image.write_data(img.as_raw())?;
    Ok(buf.into_inner())
}

fn encode_png(img: &RgbImage) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut encoder =
        PngEncoder::new_with_quality(&mut buf, CompressionType::Default, FilterType::Adaptive);
    encoder.set_icc_profile(crate::icc::srgb().to_vec())?;
    encoder.write_image(
        img.as_raw(),
        img.width(),
        img.height(),
        ExtendedColorType::Rgb8,
    )?;
    Ok(buf)
}

/// Write the photo in the format its file name says: JPEG unless it ends in
/// `.tif` or `.png`. All of it is 8-bit RGB, with an sRGB profile.
pub(crate) fn save_rgb(img: &RgbImage, path: &Path) -> Result<()> {
    let bytes = match ArchiveFormat::of(path) {
        ArchiveFormat::Jpeg => encode_jpeg(img)?,
        ArchiveFormat::Tiff => encode_tiff(img)?,
        ArchiveFormat::Png => encode_png(img)?,
    };
    std::fs::write(path, bytes)?;
    Ok(())
}

// ─── Manual rotation (90° steps) ──────────────────────────────────────────────

pub fn rotate(path: &Path, clockwise: bool) -> Result<()> {
    let out = on_photo!(open_photo(path)?, |img| if clockwise {
        image::imageops::rotate90(img)
    } else {
        image::imageops::rotate270(img)
    });
    save_photo(&out, path)
}

/// Turn the photo `quarters` quarter turns clockwise, in place, keeping its depth.
pub(crate) fn turn(path: &Path, quarters: usize) -> Result<()> {
    let photo = open_photo(path)?;
    let out = match quarters % 4 {
        1 => on_photo!(photo, |img| image::imageops::rotate90(img)),
        2 => on_photo!(photo, |img| image::imageops::rotate180(img)),
        3 => on_photo!(photo, |img| image::imageops::rotate270(img)),
        _ => return Ok(()),
    };
    save_photo(&out, path)
}

// ─── EXIF auto-orientation (bake rotation into pixels, drop the tag) ──────────

pub fn orient(path: &Path) -> Result<()> {
    let Some(o) = crate::exif::read_orientation(path) else {
        return Ok(());
    };
    if o <= 1 {
        return Ok(());
    }
    let out = on_photo!(open_photo(path)?, |img| oriented(img, o)
        .unwrap_or_else(|| img.clone()));
    save_photo(&out, path)
}

/// The photo as it is shown: its pixels with the scanner's EXIF orientation
/// applied. 8 bits per channel; `open_oriented_photo` keeps a deeper photo's.
pub(crate) fn open_oriented(path: &Path) -> Result<RgbImage> {
    Ok(open_oriented_photo(path, false)?.into_eight())
}

/// `open_oriented`, keeping the depth of a photo with more than 8 bits if `deep`.
pub(crate) fn open_oriented_photo(path: &Path, deep: bool) -> Result<Photo> {
    let photo = open_photo_as(path, deep)?;
    Ok(match crate::exif::read_orientation(path) {
        Some(o) if o > 1 => on_photo!(photo, |img| oriented(img, o).unwrap_or_else(|| img.clone())),
        _ => photo,
    })
}

/// The photo as it is shown, turned `turn` quarter turns clockwise.
pub(crate) fn open_turned(path: &Path, turn: i64) -> Result<RgbImage> {
    Ok(open_turned_photo(path, turn, false)?.into_eight())
}

/// `open_turned`, keeping the depth of a photo with more than 8 bits if `deep`.
pub(crate) fn open_turned_photo(path: &Path, turn: i64, deep: bool) -> Result<Photo> {
    let photo = open_oriented_photo(path, deep)?;
    Ok(match turn.rem_euclid(4) {
        1 => on_photo!(photo, |img| image::imageops::rotate90(img)),
        2 => on_photo!(photo, |img| image::imageops::rotate180(img)),
        3 => on_photo!(photo, |img| image::imageops::rotate270(img)),
        _ => photo,
    })
}

/// `displayable`, turned `turn` quarter turns clockwise.
pub(crate) fn displayable_turned(path: &Path, turn: i64) -> Result<Vec<u8>> {
    if turn.rem_euclid(4) == 0 {
        displayable(path)
    } else {
        encode_jpeg(&open_turned(path, turn)?)
    }
}

/// The pixels as they look with EXIF orientation `o` applied; `None` for an
/// orientation that moves nothing.
fn oriented<T: Channel>(img: &Buf<T>, o: u16) -> Option<Buf<T>>
where
    Rgb<T>: Pixel<Subpixel = T>,
{
    use image::imageops::{flip_horizontal, flip_vertical, rotate180, rotate270, rotate90};
    Some(match o {
        2 => flip_horizontal(img),
        3 => rotate180(img),
        4 => flip_vertical(img),
        5 => rotate90(&flip_horizontal(img)),
        6 => rotate90(img),
        7 => rotate270(&flip_horizontal(img)),
        8 => rotate270(img),
        _ => return None,
    })
}

#[cfg(test)]
fn apply_orientation(img: RgbImage, o: u16) -> RgbImage {
    oriented(&img, o).unwrap_or(img)
}

// ─── Auto-crop blank scan margins (white or dark) ─────────────────────────────

pub fn crop(path: &Path) -> Result<()> {
    let photo = open_photo(path)?;
    let Some(cut) = plan_crop(&photo.gray8(), photo.dimensions()) else {
        return Ok(());
    };
    let out = on_photo!(photo, |img| cut_out(img, &cut));
    save_photo(&out, path)
}

/// Where `crop` cuts.
enum Cut {
    /// Turn the print upright about its own centre, then cut `x, y, width, height`
    /// out of the result. The bed around it is white or black.
    Upright {
        tilt: Tilt,
        white_bg: bool,
        rect: (u32, u32, u32, u32),
    },
    /// Cut `x, y, width, height` out of the scan.
    Box { rect: (u32, u32, u32, u32) },
}

fn cut_out<T: Channel>(img: &Buf<T>, cut: &Cut) -> Buf<T>
where
    Rgb<T>: Pixel<Subpixel = T>,
{
    match cut {
        Cut::Upright {
            tilt: t,
            white_bg,
            rect: (x, y, w, h),
        } => {
            let fill = if *white_bg { T::MAX } else { T::narrow(0) };
            let upright = warp::rotate(
                img,
                t.center,
                -t.degrees.to_radians(),
                Interpolation::Bilinear,
                Border::Constant(Rgb([fill, fill, fill])),
            );
            image::imageops::crop_imm(&upright, *x, *y, *w, *h).to_image()
        }
        Cut::Box { rect: (x, y, w, h) } => {
            image::imageops::crop_imm(img, *x, *y, *w, *h).to_image()
        }
    }
}

/// What to cut from a scan whose grey is `gray`, or `None` to leave it as it is.
fn plan_crop(gray: &GrayImage, (w, h): (u32, u32)) -> Option<Cut> {
    if w < 16 || h < 16 {
        return None;
    }
    let blurred = imageproc::filter::gaussian_blur_f32(gray, 1.5);

    // A flatbed margin is either bright (blank paper) or dark (scanner lid).
    // Read the background from a thin border frame; anything in between is not a
    // confident margin, so leave the image untouched.
    let bg = border_median_luma(&blurred);
    if bg < 190 && bg > 65 {
        return None;
    }
    const TOL: u8 = 28;
    let white_bg = bg >= 190;
    let is_content = |v: u8| {
        if white_bg {
            v < bg.saturating_sub(TOL)
        } else {
            v > bg.saturating_add(TOL)
        }
    };

    let mut mask = GrayImage::new(w, h);
    for (x, y, p) in blurred.enumerate_pixels() {
        if is_content(p[0]) {
            mask.put_pixel(x, y, Luma([255]));
        }
    }
    // Open drops isolated dust specks in the margin; close (~15x15) bridges gaps
    // so the photo becomes one solid blob.
    let mask = imageproc::morphology::open(&mask, Norm::LInf, 2);
    let mask = imageproc::morphology::close(&mask, Norm::LInf, 7);

    // Work with the single largest content region (the print), ignoring stray blobs.
    let blob = largest_component(&mask)?;
    let (minx, miny, maxx, maxy) = blob.bbox;

    // A little bed is kept around a print, so no edge of it is cut. A picture in a
    // dark surround is trimmed from within instead (see `trim_surround`): what is
    // left of the surround there would show as a black frame.
    let (x0, y0, x1, y1) = if white_bg {
        let m = 5i64;
        (
            (minx as i64 - m).max(0) as u32,
            (miny as i64 - m).max(0) as u32,
            ((maxx as i64 + m).min(w as i64 - 1)) as u32,
            ((maxy as i64 + m).min(h as i64 - 1)) as u32,
        )
    } else {
        trim_surround(gray, bg, blob.bbox)
    };
    let cw = x1 - x0 + 1;
    let ch = y1 - y0 + 1;

    let area_ratio = (cw as f64 * ch as f64) / (w as f64 * h as f64);
    if !(0.03..=0.985).contains(&area_ratio) {
        return None;
    }

    // A print that lay crooked on the glass: turn it upright around its own
    // centre and cut along its edges, instead of keeping a box with bed wedges.
    if let Some(t) = print_tilt(&blob) {
        // A hair inside the outline, so no sliver of the bed is left.
        const INSET: f32 = 3.0;
        let (hw, hh) = (t.width / 2.0 - INSET, t.height / 2.0 - INSET);
        let rx0 = (t.center.0 - hw).ceil().max(0.0) as u32;
        let ry0 = (t.center.1 - hh).ceil().max(0.0) as u32;
        let rx1 = ((t.center.0 + hw).floor() as u32).min(w - 1);
        let ry1 = ((t.center.1 + hh).floor() as u32).min(h - 1);
        if rx1 > rx0 + 8 && ry1 > ry0 + 8 {
            return Some(Cut::Upright {
                tilt: t,
                white_bg,
                rect: (rx0, ry0, rx1 - rx0 + 1, ry1 - ry0 + 1),
            });
        }
    }

    Some(Cut::Box {
        rect: (x0, y0, cw, ch),
    })
}

/// Median luma of a thin frame around the image edges. The median stays correct
/// even when the subject touches one or two edges (the corner-scan case).
fn border_median_luma(gray: &GrayImage) -> u8 {
    let (w, h) = gray.dimensions();
    let band = (w.min(h) / 100).max(4);
    let mut vals: Vec<u8> = Vec::new();
    for (x, y, p) in gray.enumerate_pixels() {
        if x < band || y < band || x >= w - band || y >= h - band {
            vals.push(p[0]);
        }
    }
    if vals.is_empty() {
        return 255;
    }
    vals.sort_unstable();
    vals[vals.len() / 2]
}

/// How far in from the box of a picture in a dark surround its edges are looked
/// for, as a share of the picture's short side.
const SURROUND_REACH: f64 = 0.06;
/// How much lighter than the pixel two further out the edge of a picture is at
/// least. A picture that merely gets lighter inwards does not come near it.
const SURROUND_RISE: f32 = 12.0;

/// The box of a picture in a dark surround (the mount of a slide, the rebate of a
/// film frame, the lid of a scanner), given the box `bbox` of what is lighter than
/// the surround. That box lies on the first light that is clearly more than the
/// surround, which leaves a rim where the edge is soft, and the wedges of the
/// surround that the rounded corners of a slide's opening leave. So each side is
/// moved in to where the picture has its light, and then the four sides together
/// until each corner is picture. A side without such an edge, or corners that the
/// reach does not clear, are left as the plain box with a little margin.
fn trim_surround(gray: &GrayImage, bg: u8, bbox: (u32, u32, u32, u32)) -> (u32, u32, u32, u32) {
    let (minx, miny, maxx, maxy) = bbox;
    let (w, h) = (maxx - minx + 1, maxy - miny + 1);
    let (iw, ih) = gray.dimensions();
    let m = 5i64;
    let plain = (
        (minx as i64 - m).max(0) as u32,
        (miny as i64 - m).max(0) as u32,
        ((maxx as i64 + m).min(iw as i64 - 1)) as u32,
        ((maxy as i64 + m).min(ih as i64 - 1)) as u32,
    );
    let reach = ((w.min(h) as f64 * SURROUND_REACH) as u32).max(4);
    if w < 8 * reach || h < 8 * reach {
        return plain;
    }
    let at = |x: u32, y: u32| gray.get_pixel(x, y)[0] as f32;
    // The mean light of a line, over the middle half of its picture side.
    let (xs, ys) = ((minx + w / 4, maxx - w / 4), (miny + h / 4, maxy - h / 4));
    let column = |x: u32| (ys.0..=ys.1).map(|y| at(x, y)).sum::<f32>() / (ys.1 - ys.0 + 1) as f32;
    let row = |y: u32| (xs.0..=xs.1).map(|x| at(x, y)).sum::<f32>() / (xs.1 - xs.0 + 1) as f32;
    // The box can lie inside the soft edge or exactly on a hard one, so the lines
    // are read from a little outside of it.
    const OUTSIDE: u32 = 4;
    let span = 2 * reach + OUTSIDE;
    let starts = [
        minx.saturating_sub(OUTSIDE),
        (maxx + OUTSIDE).min(iw - 1),
        miny.saturating_sub(OUTSIDE),
        (maxy + OUTSIDE).min(ih - 1),
    ];
    let profiles = [
        (0..span).map(|i| column(starts[0] + i)).collect::<Vec<_>>(),
        (0..span).map(|i| column(starts[1] - i)).collect(),
        (0..span).map(|i| row(starts[2] + i)).collect(),
        (0..span).map(|i| row(starts[3] - i)).collect(),
    ];
    let mut depth = [0u32; 4];
    for (d, p) in depth.iter_mut().zip(&profiles) {
        // The edge is where the light first rises; the picture has its light where
        // the rise has died down. What the picture does further in is not looked at.
        let rise: Vec<f32> = p.windows(3).map(|v| v[2] - v[0]).collect();
        // The lines begin in the surround; a picture that touches the scan's edge
        // has none to cut off.
        let Some(first) = rise.iter().position(|&r| r >= SURROUND_RISE) else {
            return plain;
        };
        if p[0] >= bg as f32 + 2.0 * SURROUND_RISE {
            return plain;
        }
        let mut top = 0.0f32;
        let ended = rise[first..].iter().position(|&r| {
            top = top.max(r);
            r < top * 0.5
        });
        match ended {
            Some(n) if ((first + n) as u32) < reach + OUTSIDE => *d = (first + n) as u32 + 1,
            _ => return plain,
        }
    }
    let (l, r) = (starts[0] + depth[0], starts[1] - depth[1]);
    let (t, b) = (starts[2] + depth[2], starts[3] - depth[3]);

    // A corner is picture when it is about as light as the picture inside it. One
    // that is as dark as the surround there is the picture's own dark corner.
    let block = |cx: u32, cy: u32| {
        let mut sum = 0.0;
        for dy in 0..3 {
            for dx in 0..3 {
                sum += at(
                    (cx + dx).saturating_sub(1).min(iw - 1),
                    (cy + dy).saturating_sub(1).min(ih - 1),
                );
            }
        }
        sum / 9.0
    };
    let inset = 2 * reach;
    let bg = bg as f32;
    let corners = [
        ((l, t), (l + inset, t + inset)),
        ((r, t), (r - inset, t + inset)),
        ((l, b), (l + inset, b - inset)),
        ((r, b), (r - inset, b - inset)),
    ];
    let wedge_free = |s: u32| {
        corners.iter().all(|&((cx, cy), (rx, ry))| {
            let inside = block(rx, ry) - bg;
            let step = |c: u32, to: u32| if to > c { c + s } else { c - s };
            inside < 2.0 * SURROUND_RISE || block(step(cx, rx), step(cy, ry)) - bg >= 0.6 * inside
        })
    };
    match (0..=reach).find(|&s| wedge_free(s)) {
        Some(s) => (l + s, t + s, r - s, b - s),
        None => plain,
    }
}

/// A connected foreground region of a mask.
pub(crate) struct Blob {
    /// `(minx, miny, maxx, maxy)`
    pub(crate) bbox: (u32, u32, u32, u32),
    pub(crate) area: u32,
    /// Leftmost and rightmost pixel of every row: enough to trace its outline.
    pub(crate) outline: Vec<Point<i32>>,
}

fn largest_component(mask: &GrayImage) -> Option<Blob> {
    let labels = connected_components(mask, Connectivity::Eight, Luma([0u8]));
    let max_label = labels.pixels().map(|p| p[0]).max().unwrap_or(0);
    if max_label == 0 {
        return None;
    }
    let mut sizes = vec![0u32; (max_label + 1) as usize];
    for p in labels.pixels() {
        sizes[p[0] as usize] += 1;
    }
    let best = (1..=max_label).max_by_key(|&l| sizes[l as usize])?;
    blob_of(&labels, best, sizes[best as usize])
}

/// The pixels of one label of a labelled mask, `area` of them.
pub(crate) fn blob_of(
    labels: &image::ImageBuffer<Luma<u32>, Vec<u32>>,
    label: u32,
    area: u32,
) -> Option<Blob> {
    let (w, h) = labels.dimensions();
    let (mut minx, mut miny, mut maxx, mut maxy) = (w, h, 0u32, 0u32);
    let mut outline = Vec::new();
    for (y, row) in labels.rows().enumerate() {
        let mut span: Option<(u32, u32)> = None;
        for (x, p) in row.enumerate() {
            if p[0] == label {
                let x = x as u32;
                span = Some(span.map_or((x, x), |(lo, _)| (lo, x)));
            }
        }
        if let Some((lo, hi)) = span {
            let y = y as u32;
            minx = minx.min(lo);
            maxx = maxx.max(hi);
            miny = miny.min(y);
            maxy = maxy.max(y);
            outline.push(Point::new(lo as i32, y as i32));
            outline.push(Point::new(hi as i32, y as i32));
        }
    }
    (!outline.is_empty()).then_some(Blob {
        bbox: (minx, miny, maxx, maxy),
        area,
        outline,
    })
}

/// How a rectangular print lies on the scanner bed.
pub(crate) struct Tilt {
    pub(crate) center: (f32, f32),
    /// Clockwise, in (−45°, 45°].
    pub(crate) degrees: f32,
    pub(crate) width: f32,
    pub(crate) height: f32,
}

/// How the rectangle with these corners (as `min_area_rect` returns them) lies.
pub(crate) fn rect_tilt([tl, tr, br, bl]: [Point<i32>; 4]) -> Tilt {
    let v = |a: Point<i32>, b: Point<i32>| ((b.x - a.x) as f32, (b.y - a.y) as f32);
    let (top, side) = (v(tl, tr), v(tl, bl));
    let (top_len, side_len) = (top.0.hypot(top.1), side.0.hypot(side.1));
    // Fold the direction of one edge into (−45°, 45°]; a quarter turn swaps
    // which edge is the width.
    let angle = top.1.atan2(top.0).to_degrees();
    let quarter = (angle / 90.0).round();
    let degrees = angle - quarter * 90.0;
    let (width, height) = if quarter as i32 % 2 == 0 {
        (top_len, side_len)
    } else {
        (side_len, top_len)
    };
    Tilt {
        center: (
            (tl.x + tr.x + br.x + bl.x) as f32 / 4.0,
            (tl.y + tr.y + br.y + bl.y) as f32 / 4.0,
        ),
        degrees,
        width,
        height,
    }
}

/// The tilt of the print, if its outline really is a crooked rectangle between
/// −20° and 20°. Anything else (straight prints, torn or irregular shapes) is
/// left to the plain crop.
fn print_tilt(blob: &Blob) -> Option<Tilt> {
    let t = rect_tilt(min_area_rect(&blob.outline));
    if t.width < 16.0 || t.height < 16.0 {
        return None;
    }
    let rectangular = blob.area as f32 / (t.width * t.height) >= 0.94;
    if !rectangular || !(0.3..=20.0).contains(&t.degrees.abs()) {
        return None;
    }
    Some(t)
}

// ─── Deskew via Hough lines ───────────────────────────────────────────────────

const MIN_TILT_LINES: usize = 8;
const TILT_AGREEMENT: f64 = 0.6;

pub fn deskew(path: &Path) -> Result<()> {
    let photo = open_photo(path)?;
    let Some(median) = lean_of(&photo.gray8()) else {
        return Ok(());
    };
    let out = on_photo!(photo, |img| levelled(img, median));
    save_photo(&out, path)
}

/// How many degrees the lines of a photo whose grey is `gray` lean, if they agree
/// on a lean that is worth turning by.
fn lean_of(gray: &GrayImage) -> Option<f64> {
    let edges = imageproc::edges::canny(gray, 50.0, 150.0);
    let lines = imageproc::hough::detect_lines(
        &edges,
        imageproc::hough::LineDetectionOptions {
            vote_threshold: 100,
            suppression_radius: 8,
        },
    );
    if lines.is_empty() {
        return None;
    }

    let mut devs: Vec<f64> = Vec::new();
    for l in &lines {
        let line_angle = l.angle_in_degrees as f64 - 90.0;
        let mut d = line_angle % 90.0;
        if d > 45.0 {
            d -= 90.0;
        } else if d < -45.0 {
            d += 90.0;
        }
        if d.abs() <= 15.0 {
            devs.push(d);
        }
    }
    // A tilt shows as many lines leaning the same way. A few lines, or lines
    // pointing every which way, are just the picture — turning by their median
    // would rotate (and crop) a photo that was straight all along.
    if devs.len() < MIN_TILT_LINES {
        return None;
    }
    devs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = devs[devs.len() / 2];
    let agreeing = devs.iter().filter(|d| (**d - median).abs() <= 1.0).count();
    if (agreeing as f64) < TILT_AGREEMENT * devs.len() as f64
        || !(0.5..=10.0).contains(&median.abs())
    {
        return None;
    }
    Some(median)
}

/// The photo turned back by `median` degrees, cut to the largest upright
/// rectangle that has no corner of the turn in it.
fn levelled<T: Channel>(img: &Buf<T>, median: f64) -> Buf<T>
where
    Rgb<T>: Pixel<Subpixel = T>,
{
    let (w, h) = img.dimensions();
    let theta = (median * std::f64::consts::PI / 180.0) as f32;
    let rotated = rotate_about_center(
        img,
        -theta,
        Interpolation::Bilinear,
        Border::Constant(Rgb([T::narrow(0); 3])),
    );

    let (rw, rh) = largest_rotated_rect(w as f64, h as f64, median.to_radians().abs());
    let rw = (rw.floor() as u32).min(w);
    let rh = (rh.floor() as u32).min(h);
    if rw == 0 || rh == 0 {
        return rotated;
    }
    let x0 = (w - rw) / 2;
    let y0 = (h - rh) / 2;
    image::imageops::crop_imm(&rotated, x0, y0, rw, rh).to_image()
}

/// Largest axis-aligned rectangle that fits inside a w×h image rotated by `angle` (rad).
fn largest_rotated_rect(w: f64, h: f64, angle: f64) -> (f64, f64) {
    if w <= 0.0 || h <= 0.0 {
        return (0.0, 0.0);
    }
    let width_is_longer = w >= h;
    let (side_long, side_short) = if width_is_longer { (w, h) } else { (h, w) };
    let sin_a = angle.sin().abs();
    let cos_a = angle.cos().abs();

    if side_short <= 2.0 * sin_a * cos_a * side_long || (sin_a - cos_a).abs() < 1e-10 {
        let x = 0.5 * side_short;
        let (wr, hr) = if width_is_longer {
            (x / sin_a.max(1e-9), x / cos_a.max(1e-9))
        } else {
            (x / cos_a.max(1e-9), x / sin_a.max(1e-9))
        };
        (wr, hr)
    } else {
        let cos_2a = cos_a * cos_a - sin_a * sin_a;
        let wr = (w * cos_a - h * sin_a) / cos_2a;
        let hr = (h * cos_a - w * sin_a) / cos_2a;
        (wr, hr)
    }
}

// ─── Crop and straighten by hand ──────────────────────────────────────────────

/// How far the editor may turn a photo, in degrees either way.
const MAX_HAND_TURN: f64 = 45.0;
/// Slack for float noise when rounding a crop edge to a whole pixel.
const EDGE_SLACK: f64 = 1e-6;

/// Turn the photo clockwise by `degrees` about its centre, then cut `rect` out of
/// the result at full resolution.
///
/// `rect` is in fractions of the *turned frame*: a canvas as large as the photo as
/// it is shown (EXIF orientation applied), with the photo turned about its middle,
/// origin top left. The corners of a turned photo reach out of that canvas and
/// leave empty corners in it, so the rectangle is first shrunk, if need be, until
/// it lies wholly inside both: the result never has empty corners.
pub fn crop_by_hand(path: &Path, degrees: f64, rect: CropRect) -> Result<()> {
    let out = on_photo!(open_oriented_photo(path, true)?, |img| hand_crop(
        img, degrees, rect
    )?);
    save_photo(&out, path)
}

fn hand_crop<T: Channel>(img: &Buf<T>, degrees: f64, rect: CropRect) -> Result<Buf<T>>
where
    Rgb<T>: Pixel<Subpixel = T>,
{
    let valid = [degrees, rect.x, rect.y, rect.w, rect.h]
        .iter()
        .all(|v| v.is_finite())
        && degrees.abs() <= MAX_HAND_TURN
        && rect.w > 0.0
        && rect.h > 0.0;
    if !valid {
        bail!("That crop is not valid");
    }
    let (w, h) = img.dimensions();
    let Some((x0, y0, x1, y1)) = fit_in_turned(rect, w as f64, h as f64, degrees) else {
        bail!("The crop is too small");
    };
    // Whole pixels, rounded inwards so the corners stay inside the photo.
    let left = (x0 - EDGE_SLACK).ceil().max(0.0);
    let top = (y0 - EDGE_SLACK).ceil().max(0.0);
    let right = (x1 + EDGE_SLACK).floor().min(w as f64);
    let bottom = (y1 + EDGE_SLACK).floor().min(h as f64);
    if right - left < 1.0 || bottom - top < 1.0 {
        bail!("The crop is too small");
    }
    let (x, y) = (left as u32, top as u32);
    let (cw, ch) = ((right - left) as u32, (bottom - top) as u32);
    if degrees.abs() < 1e-6 {
        return Ok(image::imageops::crop_imm(img, x, y, cw, ch).to_image());
    }

    // Resample only the cut-out, once, straight from the original pixels. Pixel
    // `i` is centred on `i + 0.5`, so the photo turns about ((w - 1) / 2, (h - 1) / 2).
    let (cx, cy) = ((w - 1) as f32 / 2.0, (h - 1) as f32 / 2.0);
    let turn = Projection::translate(-(x as f32), -(y as f32))
        * Projection::translate(cx, cy)
        * Projection::rotate(degrees.to_radians() as f32)
        * Projection::translate(-cx, -cy);
    let mut out = Buf::<T>::new(cw, ch);
    warp::warp_into(
        img,
        turn,
        Interpolation::Bicubic,
        Border::Replicate,
        &mut out,
    );
    Ok(out)
}

/// `rect` in pixels of a `w`×`h` turned frame as `(left, top, right, bottom)`,
/// clamped to the frame and shrunk about its own centre until all four corners lie
/// inside the photo turned clockwise by `degrees`. A rectangle whose centre is
/// already outside the photo is moved to the middle first. `None` if nothing is
/// left of it inside the frame.
fn fit_in_turned(rect: CropRect, w: f64, h: f64, degrees: f64) -> Option<(f64, f64, f64, f64)> {
    let edge = |v: f64, max: f64| (v * max).clamp(0.0, max);
    let (x0, y0) = (edge(rect.x, w), edge(rect.y, h));
    let (x1, y1) = (edge(rect.x + rect.w, w), edge(rect.y + rect.h, h));
    let (sin, cos) = degrees.to_radians().sin_cos();
    let (half_w, half_h) = ((x1 - x0) / 2.0, (y1 - y0) / 2.0);
    if half_w <= 0.0 || half_h <= 0.0 {
        return None;
    }
    // The centre of the rectangle relative to the middle of the frame, and that
    // offset seen from the photo's own axes.
    let (mid_x, mid_y) = ((x0 + x1) / 2.0 - w / 2.0, (y0 + y1) / 2.0 - h / 2.0);
    let (along, across) = (cos * mid_x + sin * mid_y, -sin * mid_x + cos * mid_y);
    // How far a corner of the rectangle sits from its centre along the photo's axes.
    let (reach_along, reach_across) = (
        cos * half_w + sin.abs() * half_h,
        sin.abs() * half_w + cos * half_h,
    );
    let room = |half: f64, offset: f64, reach: f64| (half - offset.abs()) / reach;
    let mut scale = room(w / 2.0, along, reach_along).min(room(h / 2.0, across, reach_across));
    let (mid_x, mid_y) = if scale < 0.0 {
        scale = room(w / 2.0, 0.0, reach_along).min(room(h / 2.0, 0.0, reach_across));
        (0.0, 0.0)
    } else {
        (mid_x, mid_y)
    };
    let scale = scale.min(1.0);
    let (cx, cy) = (w / 2.0 + mid_x, h / 2.0 + mid_y);
    Some((
        cx - scale * half_w,
        cy - scale * half_h,
        cx + scale * half_w,
        cy + scale * half_h,
    ))
}

// ─── Dust / speck removal ─────────────────────────────────────────────────────

pub fn remove_dust(path: &Path) -> Result<()> {
    let photo = open_photo(path)?;
    let Some(dust) = dust_in(&photo.gray8()) else {
        return Ok(());
    };
    let out = on_photo!(photo, |img| inpaint(img, &dust));
    save_photo(&out, path)
}

/// The specks of dust in a photo whose grey is `gray`: small spots that are
/// lighter or darker than their surroundings. `None` if there are none.
fn dust_in(gray: &GrayImage) -> Option<GrayImage> {
    let (w, h) = gray.dimensions();
    let mean = imageproc::filter::box_filter(gray, 5, 5);

    let mut mask = GrayImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let g = gray.get_pixel(x, y)[0] as i32;
            let m = mean.get_pixel(x, y)[0] as i32;
            if g > m + 10 || g < m - 10 {
                mask.put_pixel(x, y, Luma([255]));
            }
        }
    }

    let labels = connected_components(&mask, Connectivity::Eight, Luma([0u8]));
    let max_label = labels.pixels().map(|p| p[0]).max().unwrap_or(0);
    if max_label == 0 {
        return None;
    }
    let mut sizes = vec![0u32; (max_label + 1) as usize];
    for p in labels.pixels() {
        sizes[p[0] as usize] += 1;
    }

    let mut dust = GrayImage::new(w, h);
    let mut any = false;
    for (x, y, p) in labels.enumerate_pixels() {
        let l = p[0];
        if l != 0 && sizes[l as usize] < 50 {
            dust.put_pixel(x, y, Luma([255]));
            any = true;
        }
    }
    any.then_some(dust)
}

/// Fill masked pixels by iteratively averaging known neighbours (boundary inward).
fn inpaint<T: Channel>(img: &Buf<T>, mask: &GrayImage) -> Buf<T>
where
    Rgb<T>: Pixel<Subpixel = T>,
{
    let (w, h) = img.dimensions();
    let mut out = img.clone();
    let mut todo: Vec<(u32, u32)> = mask
        .enumerate_pixels()
        .filter(|(_, _, p)| p[0] > 0)
        .map(|(x, y, _)| (x, y))
        .collect();
    if todo.is_empty() {
        return out;
    }
    let mut filled = vec![false; (w * h) as usize];
    let idx = |x: u32, y: u32| (y * w + x) as usize;
    let is_unknown =
        |x: u32, y: u32, filled: &[bool]| mask.get_pixel(x, y)[0] > 0 && !filled[idx(x, y)];

    for _ in 0..40 {
        if todo.is_empty() {
            break;
        }
        let mut next = Vec::new();
        for &(x, y) in &todo {
            let mut sum = [0u32; 3];
            let mut cnt = 0u32;
            for dy in -1..=1i32 {
                for dx in -1..=1i32 {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let nx = x as i32 + dx;
                    let ny = y as i32 + dy;
                    if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                        continue;
                    }
                    let (nx, ny) = (nx as u32, ny as u32);
                    if is_unknown(nx, ny, &filled) {
                        continue;
                    }
                    let p = out.get_pixel(nx, ny);
                    sum[0] += p[0].widen();
                    sum[1] += p[1].widen();
                    sum[2] += p[2].widen();
                    cnt += 1;
                }
            }
            if cnt == 0 {
                next.push((x, y));
                continue;
            }
            out.put_pixel(
                x,
                y,
                Rgb([
                    T::narrow(sum[0] / cnt),
                    T::narrow(sum[1] / cnt),
                    T::narrow(sum[2] / cnt),
                ]),
            );
            filled[idx(x, y)] = true;
        }
        todo = next;
    }
    out
}

// ─── Colour restoration (CLAHE on L, neutralise a/b, boost saturation) ────────

pub fn restore_color(path: &Path) -> Result<()> {
    let out = match open_photo(path)? {
        Photo::Eight(img) => restored(&img).map(Photo::Eight),
        Photo::Sixteen(img) => tone16::restored(&img).map(Photo::Sixteen),
    };
    match out {
        Some(out) => save_photo(&out, path),
        None => Ok(()),
    }
}

/// `restore_color` of a photo with 8 bits per channel.
fn restored(img: &RgbImage) -> Option<RgbImage> {
    let (w, h) = img.dimensions();
    let (wu, hu) = (w as usize, h as usize);
    let n = wu * hu;
    if n == 0 {
        return None;
    }
    let lin = srgb_lut();
    let lab: Vec<(u8, f32, f32)> = img
        .as_raw()
        .par_chunks_exact(3)
        .map(|p| {
            let (l, a, b) = rgb_to_lab(lin, p[0], p[1], p[2]);
            ((l * 2.55).round().clamp(0.0, 255.0) as u8, a, b)
        })
        .collect();
    let l_ch: Vec<u8> = lab.iter().map(|t| t.0).collect();
    let new_l = clahe(&l_ch, wu, hu, 8, 8, 2.0);

    let (sum_a, sum_b) = lab
        .par_iter()
        .map(|t| (t.1 as f64, t.2 as f64))
        .reduce(|| (0.0, 0.0), |x, y| (x.0 + y.0, x.1 + y.1));
    let (a_mean, b_mean) = ((sum_a / n as f64) as f32, (sum_b / n as f64) as f32);
    let shift_a = if a_mean.abs() >= 3.0 { a_mean } else { 0.0 };
    let shift_b = if b_mean.abs() >= 3.0 { b_mean } else { 0.0 };

    let mut out = vec![0u8; n * 3];
    out.par_chunks_exact_mut(3).enumerate().for_each(|(i, px)| {
        let l = new_l[i] as f32 / 2.55;
        let (r, g, bl) = lab_to_rgb(l, lab[i].1 - shift_a, lab[i].2 - shift_b);
        let (hh, ss, vv) = rgb_to_hsv(r, g, bl);
        let (r2, g2, b2) = hsv_to_rgb(hh, (ss * 1.15).min(1.0), vv);
        px.copy_from_slice(&[to_u8(r2), to_u8(g2), to_u8(b2)]);
    });
    Some(RgbImage::from_raw(w, h, out).expect("buffer matches the dimensions"))
}

fn clahe(l: &[u8], w: usize, h: usize, tiles_x: usize, tiles_y: usize, clip_limit: f32) -> Vec<u8> {
    let tw = w.div_ceil(tiles_x).max(1);
    let th = h.div_ceil(tiles_y).max(1);
    let mut maps = vec![[0u8; 256]; tiles_x * tiles_y];

    for ty in 0..tiles_y {
        for tx in 0..tiles_x {
            let x0 = tx * tw;
            let y0 = ty * th;
            let x1 = ((tx + 1) * tw).min(w);
            let y1 = ((ty + 1) * th).min(h);
            let map = &mut maps[ty * tiles_x + tx];

            if x0 >= x1 || y0 >= y1 {
                for (i, m) in map.iter_mut().enumerate() {
                    *m = i as u8;
                }
                continue;
            }

            let mut hist = [0u32; 256];
            let mut count = 0u32;
            for yy in y0..y1 {
                for xx in x0..x1 {
                    hist[l[yy * w + xx] as usize] += 1;
                    count += 1;
                }
            }

            let clip = (clip_limit * count as f32 / 256.0).max(1.0) as u32;
            let mut excess = 0u32;
            for bin in hist.iter_mut() {
                if *bin > clip {
                    excess += *bin - clip;
                    *bin = clip;
                }
            }
            let inc = excess / 256;
            let rem = (excess % 256) as usize;
            for (i, bin) in hist.iter_mut().enumerate() {
                *bin += inc;
                if i < rem {
                    *bin += 1;
                }
            }

            let mut cdf = 0u32;
            let scale = 255.0 / count as f32;
            for (i, bin) in hist.iter().enumerate() {
                cdf += *bin;
                map[i] = (cdf as f32 * scale).round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    let mut out = vec![0u8; w * h];
    let clamp_x = |t: i32| t.clamp(0, tiles_x as i32 - 1) as usize;
    let clamp_y = |t: i32| t.clamp(0, tiles_y as i32 - 1) as usize;
    out.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (x, px) in row.iter_mut().enumerate() {
            let v = l[y * w + x] as usize;
            let fx = x as f32 / tw as f32 - 0.5;
            let fy = y as f32 / th as f32 - 0.5;
            let tx0 = fx.floor();
            let ty0 = fy.floor();
            let dx = fx - tx0;
            let dy = fy - ty0;
            let xa = clamp_x(tx0 as i32);
            let xb = clamp_x(tx0 as i32 + 1);
            let ya = clamp_y(ty0 as i32);
            let yb = clamp_y(ty0 as i32 + 1);
            let m00 = maps[ya * tiles_x + xa][v] as f32;
            let m01 = maps[ya * tiles_x + xb][v] as f32;
            let m10 = maps[yb * tiles_x + xa][v] as f32;
            let m11 = maps[yb * tiles_x + xb][v] as f32;
            let top = m00 * (1.0 - dx) + m01 * dx;
            let bot = m10 * (1.0 - dx) + m11 * dx;
            *px = (top * (1.0 - dy) + bot * dy).round().clamp(0.0, 255.0) as u8;
        }
    });
    out
}

// ─── Colour-space helpers ─────────────────────────────────────────────────────

fn to_u8(v: f32) -> u8 {
    (v * 255.0).round().clamp(0.0, 255.0) as u8
}

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

pub(crate) fn linear_to_srgb(c: f32) -> f32 {
    if c <= 0.0031308 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

/// sRGB byte → linear light, tabulated: it is needed three times per pixel.
pub(crate) fn srgb_lut() -> &'static [f32; 256] {
    static LUT: std::sync::OnceLock<[f32; 256]> = std::sync::OnceLock::new();
    LUT.get_or_init(|| std::array::from_fn(|i| srgb_to_linear(i as f32 / 255.0)))
}

/// sRGB level of a photo with 16 bits per channel → linear light, tabulated.
pub(crate) fn srgb_lut16() -> &'static [f32] {
    static LUT: std::sync::OnceLock<Box<[f32]>> = std::sync::OnceLock::new();
    LUT.get_or_init(|| {
        (0..=u16::MAX)
            .map(|i| srgb_to_linear(i as f32 / 65535.0))
            .collect()
    })
}

pub(crate) fn rgb_to_lab(lin: &[f32; 256], r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    lab_of_light(lin[r as usize], lin[g as usize], lin[b as usize])
}

/// Lab of the colour with this linear light in sRGB (D65).
#[inline]
fn lab_of_light(rl: f32, gl: f32, bl: f32) -> (f32, f32, f32) {
    // sRGB -> XYZ (D65)
    let x = (rl * 0.4124 + gl * 0.3576 + bl * 0.1805) / 0.95047;
    let y = rl * 0.2126 + gl * 0.7152 + bl * 0.0722;
    let z = (rl * 0.0193 + gl * 0.1192 + bl * 0.9505) / 1.08883;
    let f = |t: f32| {
        if t > 0.008856 {
            t.cbrt()
        } else {
            7.787 * t + 16.0 / 116.0
        }
    };
    let (fx, fy, fz) = (f(x), f(y), f(z));
    (116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz))
}

/// Lightness L* alone, which is all the colourizer keeps of a photo.
pub(crate) fn lightness(lin: &[f32; 256], r: u8, g: u8, b: u8) -> f32 {
    let y = lin[r as usize] * 0.2126 + lin[g as usize] * 0.7152 + lin[b as usize] * 0.0722;
    let f = if y > 0.008856 {
        y.cbrt()
    } else {
        7.787 * y + 16.0 / 116.0
    };
    116.0 * f - 16.0
}

/// Linear light for a Lab colour, not clamped: a channel outside 0..1 says the
/// colour cannot be shown in sRGB.
pub(crate) fn lab_to_linear(l: f32, a: f32, b: f32) -> [f32; 3] {
    let fy = (l + 16.0) / 116.0;
    let fx = fy + a / 500.0;
    let fz = fy - b / 200.0;
    let inv = |t: f32| {
        let t3 = t * t * t;
        if t3 > 0.008856 {
            t3
        } else {
            (t - 16.0 / 116.0) / 7.787
        }
    };
    let x = inv(fx) * 0.95047;
    let y = inv(fy);
    let z = inv(fz) * 1.08883;
    [
        x * 3.2406 + y * -1.5372 + z * -0.4986,
        x * -0.9689 + y * 1.8758 + z * 0.0415,
        x * 0.0557 + y * -0.2040 + z * 1.0570,
    ]
}

fn lab_to_rgb(l: f32, a: f32, b: f32) -> (f32, f32, f32) {
    let [rl, gl, bl] = lab_to_linear(l, a, b);
    (
        linear_to_srgb(rl).clamp(0.0, 1.0),
        linear_to_srgb(gl).clamp(0.0, 1.0),
        linear_to_srgb(bl).clamp(0.0, 1.0),
    )
}

fn rgb_to_hsv(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let h = if d == 0.0 {
        0.0
    } else if max == r {
        60.0 * (((g - b) / d) % 6.0)
    } else if max == g {
        60.0 * (((b - r) / d) + 2.0)
    } else {
        60.0 * (((r - g) / d) + 4.0)
    };
    let h = if h < 0.0 { h + 360.0 } else { h };
    let s = if max == 0.0 { 0.0 } else { d / max };
    (h, s, max)
}

fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (f32, f32, f32) {
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match (h / 60.0) as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (r + m, g + m, b + m)
}

#[cfg(test)]
mod deep_steps;
#[cfg(test)]
mod perf;
#[cfg(test)]
mod pins;

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_jpeg(path: &Path) {
        let mut img = RgbImage::new(200, 150);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = if x < 20 || y < 20 || x >= 180 || y >= 130 {
                Rgb([255, 255, 255]) // white border
            } else {
                Rgb([(x % 256) as u8, (y % 256) as u8, 128]) // gradient content
            };
        }
        img.put_pixel(100, 75, Rgb([0, 0, 0])); // a dust speck
        save_rgb(&img, path).unwrap();
    }

    fn assert_valid(path: &Path) {
        let img = open_rgb(path).unwrap();
        assert!(img.width() > 0 && img.height() > 0);
    }

    #[test]
    fn classical_steps_run_on_real_pixels() {
        let dir = std::env::temp_dir().join("pa_imaging_test");
        std::fs::create_dir_all(&dir).unwrap();
        for step in [
            "crop",
            "deskew",
            "restore_color",
            "remove_dust",
            "rotate",
            "orient",
        ] {
            let p = dir.join(format!("{step}.jpg"));
            make_test_jpeg(&p);
            match step {
                "crop" => crop(&p).unwrap(),
                "deskew" => deskew(&p).unwrap(),
                "restore_color" => restore_color(&p).unwrap(),
                "remove_dust" => remove_dust(&p).unwrap(),
                "rotate" => rotate(&p, true).unwrap(),
                "orient" => orient(&p).unwrap(),
                _ => {}
            }
            assert_valid(&p);
        }
    }

    #[test]
    fn lab_is_d65_srgb_and_goes_round_trip() {
        let lin = srgb_lut();
        // The textbook values of the primaries in sRGB under D65.
        for ((r, g, b), (l, a, bb)) in [
            ((255, 255, 255), (100.0, 0.0, 0.0)),
            ((0, 0, 0), (0.0, 0.0, 0.0)),
            ((255, 0, 0), (53.24, 80.09, 67.20)),
            ((0, 255, 0), (87.73, -86.18, 83.18)),
            ((0, 0, 255), (32.30, 79.19, -107.86)),
            ((119, 119, 119), (50.0, 0.0, 0.0)),
        ] {
            let got = rgb_to_lab(lin, r, g, b);
            assert!(
                (got.0 - l).abs() < 0.3 && (got.1 - a).abs() < 0.3 && (got.2 - bb).abs() < 0.3,
                "{:?} is {got:?}, not {:?}",
                (r, g, b),
                (l, a, bb)
            );
        }

        let mut colours: Vec<[u8; 3]> = (0..=255).map(|v| [v; 3]).collect();
        for r in (0..=255).step_by(15) {
            for g in (0..=255).step_by(15) {
                for b in (0..=255).step_by(15) {
                    colours.push([r, g, b]);
                }
            }
        }
        for [r, g, b] in colours {
            let (l, a, bb) = rgb_to_lab(lin, r, g, b);
            assert!((lightness(lin, r, g, b) - l).abs() < 1e-3, "{r} {g} {b}");
            let back = lab_to_rgb(l, a, bb);
            for (v, w) in [r, g, b].into_iter().zip([back.0, back.1, back.2]) {
                assert!(
                    (v as f32 - w * 255.0).abs() < 0.5,
                    "{r} {g} {b} came back as {back:?}"
                );
            }
            // In sRGB, and so in gamut, a photo's own colour needs no chroma taken away.
            assert!(lab_to_linear(l, a, bb)
                .iter()
                .all(|v| (-1e-3..=1.001).contains(v)));
        }
        // A grey has no chroma.
        for v in 0..=255u8 {
            let (_, a, b) = rgb_to_lab(lin, v, v, v);
            assert!(a.abs() < 0.05 && b.abs() < 0.05, "grey {v}: {a} {b}");
        }
        // A colour that cannot be shown is outside 0..1 in linear light.
        assert!(lab_to_linear(50.0, 100.0, -100.0)
            .iter()
            .any(|v| !(0.0..=1.0).contains(v)));
    }

    #[test]
    fn crop_removes_white_border() {
        let dir = std::env::temp_dir().join("pa_imaging_test");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("crop_border.jpg");
        make_test_jpeg(&p);
        crop(&p).unwrap();
        let out = open_rgb(&p).unwrap();
        // Content was 160x110 inside a 200x150 frame; crop should shrink it.
        assert!(out.width() < 200 && out.height() < 150);
    }

    /// A photo in one corner of a mostly-blank page, with stray dust specks
    /// scattered across the margin. The old global-bbox crop ballooned to include
    /// the specks; the largest-component crop must isolate the corner photo.
    #[test]
    fn crop_isolates_corner_photo() {
        let dir = std::env::temp_dir().join("pa_imaging_test");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("crop_corner.jpg");

        let (w, h) = (400u32, 300u32);
        let mut img = RgbImage::from_pixel(w, h, Rgb([255, 255, 255]));
        // 150x120 photo in the top-left corner.
        for y in 20..140 {
            for x in 20..170 {
                img.put_pixel(x, y, Rgb([90, 110, 140]));
            }
        }
        // Stray 6x6 specks far out in the white margin.
        for &(sx, sy) in &[(388u32, 10u32), (10, 288), (360, 270)] {
            for y in sy..sy + 6 {
                for x in sx..sx + 6 {
                    img.put_pixel(x, y, Rgb([20, 20, 20]));
                }
            }
        }
        save_rgb(&img, &p).unwrap();

        crop(&p).unwrap();
        let out = open_rgb(&p).unwrap();
        // Tight around the ~150x120 photo (+margins), not stretched to the specks.
        assert!(
            out.width() > 130 && out.width() < 230,
            "width {}",
            out.width()
        );
        assert!(
            out.height() > 100 && out.height() < 200,
            "height {}",
            out.height()
        );
    }

    /// A print lying crooked on the bed comes out upright and edge to edge,
    /// whichever way it was turned.
    #[test]
    fn crop_straightens_a_tilted_print() {
        let dir = std::env::temp_dir().join("pa_imaging_test");
        std::fs::create_dir_all(&dir).unwrap();
        for (i, degrees) in [4.0f32, -7.0, 1.2].into_iter().enumerate() {
            let p = dir.join(format!("crop_tilted_{i}.jpg"));
            let mut bed = RgbImage::from_pixel(600, 480, Rgb([252, 252, 250]));
            // A 360x240 print: red left half, blue right half.
            for y in 120..360 {
                for x in 120..480 {
                    bed.put_pixel(
                        x,
                        y,
                        if x < 300 {
                            Rgb([170, 60, 50])
                        } else {
                            Rgb([50, 80, 160])
                        },
                    );
                }
            }
            let bed = rotate_about_center(
                &bed,
                degrees.to_radians(),
                Interpolation::Bilinear,
                Border::Constant(Rgb([252, 252, 250])),
            );
            save_rgb(&bed, &p).unwrap();

            crop(&p).unwrap();
            let out = open_rgb(&p).unwrap();
            let (w, h) = out.dimensions();
            assert!(
                (340..=362).contains(&w) && (220..=242).contains(&h),
                "{degrees}°: {w}x{h}"
            );
            // No bed left in any corner, and the halves are still side by side.
            for (x, y) in [(1, 1), (w - 2, 1), (1, h - 2), (w - 2, h - 2)] {
                let px = out.get_pixel(x, y);
                assert!(px[1] < 140, "{degrees}°: bed showing at {x},{y}: {px:?}");
                assert_eq!(
                    px[0] > px[2],
                    x < w / 2,
                    "{degrees}°: halves swapped at {x},{y}"
                );
            }
        }
    }

    fn draw_lines(img: &mut RgbImage, angles: &[f32]) {
        let (w, h) = (img.width() as f32, img.height() as f32);
        for (i, a) in angles.iter().enumerate() {
            let y = h * (i as f32 + 1.0) / (angles.len() as f32 + 1.0);
            let dy = a.to_radians().tan() * w / 2.0;
            for t in -1..=1 {
                imageproc::drawing::draw_line_segment_mut(
                    img,
                    (20.0, y - dy + t as f32),
                    (w - 20.0, y + dy + t as f32),
                    Rgb([30, 30, 30]),
                );
            }
        }
    }

    /// Straighten turns a photo only when its lines agree on a tilt.
    #[test]
    fn deskew_needs_lines_that_agree() {
        let dir = std::env::temp_dir().join("pa_imaging_test");
        std::fs::create_dir_all(&dir).unwrap();
        let blank = || RgbImage::from_pixel(640, 480, Rgb([225, 220, 210]));

        let tilted = dir.join("deskew_tilted.jpg");
        let mut img = blank();
        draw_lines(&mut img, &[3.0; 12]);
        save_rgb(&img, &tilted).unwrap();
        deskew(&tilted).unwrap();
        let (w, h) = image::image_dimensions(&tilted).unwrap();
        assert!(w < 640 && h < 480, "a clear 3° tilt is levelled: {w}x{h}");

        let busy = dir.join("deskew_busy.jpg");
        let mut img = blank();
        draw_lines(
            &mut img,
            &[
                -11.0, 7.0, -4.0, 12.0, 2.0, -8.0, 9.0, -13.0, 5.0, -2.0, 13.0, -6.0,
            ],
        );
        save_rgb(&img, &busy).unwrap();
        deskew(&busy).unwrap();
        assert_eq!(
            image::image_dimensions(&busy).unwrap(),
            (640, 480),
            "mixed directions are left alone"
        );
    }

    /// Same idea on a dark scanner background: the black margin must be trimmed.
    #[test]
    fn crop_trims_black_border() {
        let dir = std::env::temp_dir().join("pa_imaging_test");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("crop_black.jpg");

        let (w, h) = (400u32, 300u32);
        let mut img = RgbImage::from_pixel(w, h, Rgb([0, 0, 0]));
        for y in 90..210 {
            for x in 120..280 {
                img.put_pixel(x, y, Rgb([185, 180, 175]));
            }
        }
        save_rgb(&img, &p).unwrap();

        crop(&p).unwrap();
        let out = open_rgb(&p).unwrap();
        assert!(out.width() < 400 && out.height() < 300);
        assert!(out.width() > 140 && out.height() > 100);
    }

    fn rect(x: f64, y: f64, w: f64, h: f64) -> CropRect {
        CropRect { x, y, w, h }
    }

    #[test]
    fn a_hand_crop_without_a_turn_cuts_exact_pixels() {
        let img = RgbImage::from_fn(200, 100, |x, y| {
            Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8])
        });
        let out = hand_crop(&img, 0.0, rect(0.25, 0.1, 0.5, 0.5)).unwrap();
        assert_eq!(out.dimensions(), (100, 50));
        for (x, y) in [(0, 0), (99, 49), (40, 7)] {
            assert_eq!(out.get_pixel(x, y), img.get_pixel(50 + x, 10 + y));
        }
        // The whole frame comes back untouched.
        assert_eq!(hand_crop(&img, 0.0, rect(0.0, 0.0, 1.0, 1.0)).unwrap(), img);
    }

    #[test]
    fn crop_edges_round_inwards_and_stay_in_the_frame() {
        let img = RgbImage::new(200, 100);
        let size = |r: CropRect| hand_crop(&img, 0.0, r).unwrap().dimensions();
        // 24.68 → 25 and 124.68 → 124: never a sliver more than was asked for.
        assert_eq!(size(rect(0.1234, 0.2, 0.5, 0.5)), (99, 50));
        // A rectangle reaching out of the frame is cut at its edge.
        assert_eq!(size(rect(-0.5, -0.5, 3.0, 3.0)), (200, 100));
        assert_eq!(size(rect(0.5, 0.5, 2.0, 2.0)), (100, 50));
        // Nothing sensible to cut: a clear error, never a surprise image.
        for (degrees, r) in [
            (0.0, rect(0.1, 0.1, 0.0, 0.5)),
            (0.0, rect(0.1, 0.1, -0.2, 0.5)),
            (0.0, rect(f64::NAN, 0.1, 0.5, 0.5)),
            (f64::INFINITY, rect(0.0, 0.0, 1.0, 1.0)),
            (46.0, rect(0.0, 0.0, 1.0, 1.0)),
            (0.0, rect(1.5, 0.0, 0.2, 1.0)),
            (0.0, rect(0.0, 0.0, 0.001, 0.001)),
        ] {
            assert!(hand_crop(&img, degrees, r).is_err(), "{degrees}° {r:?}");
        }
    }

    /// R grows by 3 and G by 4 per pixel, so a pixel says where it came from, and
    /// bicubic resampling reproduces such a plane exactly. A turn shows up as the
    /// source position every output pixel was taken from.
    #[test]
    fn a_turn_is_clockwise_about_the_middle_and_cuts_where_asked() {
        let (w, h) = (80u32, 60u32);
        let img = RgbImage::from_fn(w, h, |x, y| Rgb([(3 * x) as u8, (4 * y) as u8, 0]));
        let (cx, cy) = ((w - 1) as f64 / 2.0, (h - 1) as f64 / 2.0);
        for (degrees, r, left, top) in [
            (10.0, rect(0.3, 0.3, 0.4, 0.4), 24u32, 18u32),
            (-6.5, rect(0.5, 0.35, 0.3, 0.3), 40, 21),
            (15.0, rect(0.1, 0.1, 0.3, 0.3), 8, 6),
        ] {
            let out = hand_crop(&img, degrees, r).unwrap();
            assert_eq!(
                out.dimensions(),
                ((r.w * w as f64) as u32, (r.h * h as f64) as u32)
            );
            let (sin, cos) = degrees.to_radians().sin_cos();
            for (i, j) in [
                (0, 0),
                (out.width() - 1, 0),
                (5, 7),
                (out.width() - 1, out.height() - 1),
            ] {
                // Where output pixel (i, j) sits in the frame, and what it shows.
                let (dx, dy) = ((left + i) as f64 - cx, (top + j) as f64 - cy);
                let (sx, sy) = (cx + cos * dx + sin * dy, cy - sin * dx + cos * dy);
                let px = out.get_pixel(i, j);
                let (want_r, want_g) = (3.0 * sx, 4.0 * sy);
                assert!(
                    (px[0] as f64 - want_r).abs() <= 1.5 && (px[1] as f64 - want_g).abs() <= 1.5,
                    "{degrees}° at {i},{j}: got {px:?}, want {want_r:.1},{want_g:.1}"
                );
            }
        }
    }

    /// The crop is inside the turned photo whatever was asked for: no empty corners.
    #[test]
    fn a_crop_is_shrunk_to_stay_inside_the_turned_photo() {
        let inside = |x: f64, y: f64, w: f64, h: f64, degrees: f64| {
            let (sin, cos) = degrees.to_radians().sin_cos();
            let (dx, dy) = (x - w / 2.0, y - h / 2.0);
            let (u, v) = (cos * dx + sin * dy, -sin * dx + cos * dy);
            u.abs() <= w / 2.0 + 1e-6 && v.abs() <= h / 2.0 + 1e-6
        };
        let wanted = [
            rect(0.0, 0.0, 1.0, 1.0),
            rect(0.0, 0.0, 0.5, 0.5),
            rect(0.4, 0.0, 0.2, 1.0),
            rect(0.0, 0.45, 1.0, 0.1),
            rect(-0.2, -0.2, 1.4, 1.4),
            rect(0.9, 0.9, 0.1, 0.1),
            rect(0.0, 0.0, 0.05, 0.05),
        ];
        for (w, h) in [(300.0, 200.0), (200.0, 300.0), (250.0, 250.0)] {
            for degrees in [
                -45.0, -15.0, -7.5, -0.1, 0.0, 0.1, 3.0, 10.0, 15.0, 30.0, 45.0,
            ] {
                for r in wanted {
                    let (x0, y0, x1, y1) = fit_in_turned(r, w, h, degrees).unwrap();
                    for (x, y) in [(x0, y0), (x1, y0), (x1, y1), (x0, y1)] {
                        assert!(
                            inside(x, y, w, h, degrees)
                                && (0.0..=w).contains(&x)
                                && (0.0..=h).contains(&y),
                            "{w}x{h} at {degrees}°: {r:?} left {x},{y} outside"
                        );
                    }
                    // Only ever smaller, and the same shape.
                    let asked = (r.w.min(1.0) * w, r.h.min(1.0) * h);
                    let (got_w, got_h) = (x1 - x0, y1 - y0);
                    assert!(got_w <= asked.0 + 1e-6 && got_h <= asked.1 + 1e-6);
                    assert!((got_w / got_h - asked.0 / asked.1).abs() < 1e-6 * asked.0 / asked.1);
                    // Fitting a fitted crop changes nothing.
                    let again =
                        fit_in_turned(rect(x0 / w, y0 / h, got_w / w, got_h / h), w, h, degrees)
                            .unwrap();
                    for (a, b) in [(x0, again.0), (y0, again.1), (x1, again.2), (y1, again.3)] {
                        assert!((a - b).abs() < 1e-6, "{r:?} at {degrees}°: {a} vs {b}");
                    }
                }
            }
        }
        // A crop that already fits is left alone.
        let (x0, y0, x1, y1) = fit_in_turned(rect(0.3, 0.3, 0.4, 0.4), 300.0, 200.0, 10.0).unwrap();
        assert_eq!((x0, y0, x1, y1), (90.0, 60.0, 210.0, 140.0));
        // The whole of a square photo turned by 10°: the biggest square that fits.
        let (x0, _, x1, _) = fit_in_turned(rect(0.0, 0.0, 1.0, 1.0), 400.0, 400.0, 10.0).unwrap();
        let (best, _) = largest_rotated_rect(400.0, 400.0, 10f64.to_radians());
        assert!((x1 - x0 - best).abs() < 1e-6, "{} vs {best}", x1 - x0);
    }

    fn line_height_gap(img: &RgbImage) -> f64 {
        // How much higher the dark line sits at the left end than at the right end.
        let mean_row = |x: u32| {
            let rows: Vec<f64> = (0..img.height())
                .filter(|&y| img.get_pixel(x, y)[0] < 100)
                .map(|y| y as f64)
                .collect();
            rows.iter().sum::<f64>() / rows.len() as f64
        };
        let w = img.width();
        mean_row(w * 5 / 6) - mean_row(w / 6)
    }

    /// A positive angle turns clockwise, so it flattens a line that rises to the left,
    /// and the wrong sign makes it worse.
    #[test]
    fn turning_by_the_lean_levels_a_line() {
        let (w, h) = (600u32, 400u32);
        let mut img = RgbImage::from_pixel(w, h, Rgb([235, 230, 220]));
        // Leans 4° clockwise: it runs down towards the right.
        let drop = 4f32.to_radians().tan() * w as f32 / 2.0;
        for t in -2..=2 {
            imageproc::drawing::draw_line_segment_mut(
                &mut img,
                (0.0, 200.0 - drop + t as f32),
                (w as f32, 200.0 + drop + t as f32),
                Rgb([20, 20, 20]),
            );
        }
        let full = rect(0.0, 0.0, 1.0, 1.0);
        let gap = |degrees| line_height_gap(&hand_crop(&img, degrees, full).unwrap());
        assert!(gap(0.0) > 25.0, "{}", gap(0.0));
        assert!(gap(-4.0).abs() < 1.5, "{}", gap(-4.0));
        assert!(gap(4.0) > 50.0, "{}", gap(4.0));
    }

    #[test]
    fn a_hand_crop_keeps_what_the_photo_looks_like() {
        use little_exif::exif_tag::ExifTag;
        use little_exif::metadata::Metadata;

        let dir = std::env::temp_dir().join("pa_imaging_test");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("hand_orient.jpg");
        // 80x40 pixels that the scanner says to show turned right: 40x80.
        let img = RgbImage::from_fn(80, 40, |x, _| Rgb([if x < 40 { 200 } else { 30 }, 90, 90]));
        save_rgb(&img, &p).unwrap();
        let mut md = Metadata::new();
        md.set_tag(ExifTag::Orientation(vec![6]));
        md.write_to_file(&p).unwrap();
        assert_eq!(crate::exif::read_orientation(&p), Some(6));

        // The top half of what is shown is the left half of the pixels.
        crop_by_hand(&p, 0.0, rect(0.0, 0.0, 1.0, 0.5)).unwrap();
        assert_eq!(image::image_dimensions(&p).unwrap(), (40, 40));
        assert!(crate::exif::read_orientation(&p).is_none_or(|o| o <= 1));
        let out = open_rgb(&p).unwrap();
        assert!(
            out.get_pixel(20, 20)[0] > 150,
            "{:?}",
            out.get_pixel(20, 20)
        );
        std::fs::remove_file(&p).unwrap();
    }

    /// A picture of a landscape: a sky that is light at the horizon, hills, and
    /// a dark foreground in the lower left.
    fn landscape(w: u32, h: u32) -> RgbImage {
        RgbImage::from_fn(w, h, |x, y| {
            let (u, v) = (x as f32 / w as f32, y as f32 / h as f32);
            if v < 0.6 {
                let t = v / 0.6;
                Rgb([
                    (110.0 + 110.0 * t) as u8,
                    (150.0 + 70.0 * t) as u8,
                    (215.0 + 10.0 * t) as u8,
                ])
            } else if u < 0.3 && v > 0.8 {
                Rgb([22, 30, 20])
            } else {
                let t = (v - 0.6) / 0.4;
                Rgb([
                    (90.0 - 40.0 * t + 30.0 * u) as u8,
                    (130.0 - 50.0 * t) as u8,
                    (70.0 - 30.0 * t) as u8,
                ])
            }
        })
    }

    /// A slide or film frame: `picture` in a dark surround of `w` × `h`, in an
    /// opening with rounded corners of radius `radius` and an edge that is soft
    /// by `soft` pixels.
    fn mounted(
        picture: &RgbImage,
        w: u32,
        h: u32,
        radius: f32,
        soft: f32,
        surround: u8,
    ) -> (RgbImage, (u32, u32)) {
        let (pw, ph) = picture.dimensions();
        let (ox, oy) = ((w - pw) / 2, (h - ph) / 2);
        let out = RgbImage::from_fn(w, h, |x, y| {
            // Distance inside the rounded rectangle of the opening: > 0 inside.
            let (dx, dy) = (
                (x as f32 + 0.5 - ox as f32).min((ox + pw) as f32 - x as f32 - 0.5),
                (y as f32 + 0.5 - oy as f32).min((oy + ph) as f32 - y as f32 - 0.5),
            );
            let inside = if dx < radius && dy < radius {
                radius - ((radius - dx).hypot(radius - dy))
            } else {
                dx.min(dy)
            };
            let k = (0.5 + inside / soft.max(0.01)).clamp(0.0, 1.0);
            let px = if (ox..ox + pw).contains(&x) && (oy..oy + ph).contains(&y) {
                *picture.get_pixel(x - ox, y - oy)
            } else {
                Rgb([surround; 3])
            };
            Rgb([0, 1, 2].map(|c| (surround as f32 * (1.0 - k) + px[c] as f32 * k) as u8))
        });
        (out, (ox, oy))
    }

    /// How far the four edge lines of `out` are from the same lines of `picture`,
    /// whose pixel `(dx, dy)` is the top left of `out`, for the nearest `(dx, dy)`.
    fn edge_error(out: &RgbImage, picture: &RgbImage) -> f32 {
        let (w, h) = out.dimensions();
        let (pw, ph) = picture.dimensions();
        let (sx, sy) = (pw - w, ph - h);
        let line = |dx: u32, dy: u32, points: &mut dyn Iterator<Item = (u32, u32)>| {
            let (mut sum, mut n) = (0.0, 0.0);
            for (x, y) in points {
                for c in 0..3 {
                    let d =
                        out.get_pixel(x, y)[c] as f32 - picture.get_pixel(x + dx, y + dy)[c] as f32;
                    sum += d.abs();
                    n += 1.0;
                }
            }
            sum / n
        };
        let mut best = f32::MAX;
        for dx in [sx / 2, sx.div_ceil(2)] {
            for dy in [sy / 2, sy.div_ceil(2)] {
                let worst = [
                    line(dx, dy, &mut (0..w).map(|x| (x, 0))),
                    line(dx, dy, &mut (0..w).map(|x| (x, h - 1))),
                    line(dx, dy, &mut (0..h).map(|y| (0, y))),
                    line(dx, dy, &mut (0..h).map(|y| (w - 1, y))),
                ]
                .into_iter()
                .fold(0.0, f32::max);
                best = best.min(worst);
            }
        }
        best
    }

    #[test]
    fn crop_leaves_only_the_picture_of_a_slide_in_its_mount() {
        let dir = std::env::temp_dir().join("pa_imaging_test");
        std::fs::create_dir_all(&dir).unwrap();
        let picture = landscape(440, 300);
        for (name, radius, soft, surround) in [
            ("square", 0.0, 0.01, 6u8),
            ("round", 28.0, 0.01, 6),
            ("soft", 0.0, 5.0, 6),
            ("round and soft", 28.0, 5.0, 6),
            ("round and soft in a grey mount", 28.0, 5.0, 40),
        ] {
            let (scan, _) = mounted(&picture, 640, 480, radius, soft, surround);
            let p = dir.join("slide.png");
            save_rgb(&scan, &p).unwrap();
            crop(&p).unwrap();
            let out = open_rgb(&p).unwrap();
            let (w, h) = out.dimensions();
            // A rounded opening costs a few pixels all round; nothing more.
            assert!(
                (416..=440).contains(&w) && (276..=300).contains(&h),
                "{name}: {w}x{h}"
            );
            let error = edge_error(&out, &picture);
            assert!(
                error < 12.0,
                "{name}: {w}x{h}, edges are {error} off the picture"
            );
            std::fs::remove_file(&p).unwrap();
        }
    }

    #[test]
    fn crop_does_not_cut_into_a_picture_lying_against_the_scan_edge() {
        let dir = std::env::temp_dir().join("pa_imaging_test");
        std::fs::create_dir_all(&dir).unwrap();
        // Only its free sides are cut.
        let picture = landscape(440, 300);
        let mut scan = RgbImage::from_pixel(640, 480, Rgb([4, 4, 4]));
        image::imageops::replace(&mut scan, &picture, 0, 0);
        let p = dir.join("corner.png");
        save_rgb(&scan, &p).unwrap();
        crop(&p).unwrap();
        let (w, h) = image::image_dimensions(&p).unwrap();
        assert!(
            (440..=448).contains(&w) && (300..=308).contains(&h),
            "{w}x{h}"
        );
        std::fs::remove_file(&p).unwrap();
    }
}
