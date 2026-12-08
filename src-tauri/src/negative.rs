//! Film negatives: turning a scan of one into a positive, and telling a scan that
//! looks like a colour negative.
//!
//! **Where the inversion happens.** A negative is not "255 − x". Light passing
//! through film is attenuated by the density of its dyes: `t = 10^(−D)`, and the
//! film's response is a straight line in density against the logarithm of the
//! exposure: `D = D_base + γ · log₁₀ E`, with a slope γ of about 0.65. So the
//! scene's exposure is `E ∝ (t_base / t)^(1/γ)`: the film base is *divided out*
//! (which is also what removes the orange mask, channel by channel), the ratio is
//! inverted, and a power of 1/γ puts the contrast back. All of that is a straight
//! line once taken in density, which is why it is done there: in the gamma-encoded
//! bytes of the scan, a complement or a subtraction would skew shadows against
//! highlights and leave the mask as a cast that changes with brightness.
//!
//! The scan is read as light (the bytes are sRGB-encoded transmittance, as every
//! scanner and camera writes them), taken to density, and put back as light for
//! the sRGB bytes of the result. The black point of each channel is the film base
//! (nothing is darker in the positive than unexposed film) and its white point the
//! density of the densest highlights, so a scene with no black or no white in it
//! still has the mask taken out, and the result has neutral shadows and highlights
//! whatever the mask was. Both come from the picture itself, from a smaller copy:
//! the base is where the film is thinnest, which is the rebate (the unexposed
//! border of the film) when it is in the scan and the deepest shadows when not.
//!
//! The curve of each channel depends on that channel's value alone, so the
//! maths is written for light as `f32`, and the bytes only enter and leave
//! through a table built from it.
//!
//! **16 bits per channel.** The dense parts of a negative are the bright parts of
//! the scene, and they sit in a few levels of the scan; the power of 1/γ then
//! spreads them over many levels of the positive. From a scan of 8 bits the
//! neighbouring levels end up far apart, as steps and noise (the "noisy and a
//! little cyan" highlights of a thin negative); from 16 bits there are levels
//! between them. A scan that has 16 (and is filed as TIFF or PNG, see
//! `imaging::deep`) takes `positive16` instead of `positive`: the same estimate,
//! made on a small copy that is read at 16 bits, and the same curve, but the
//! table has 65 536 entries per channel, indexed by the sample, and gives the
//! sample of the result at 16 bits. `positive` is not touched, so an 8-bit scan
//! comes out as it always did. Whether a scan looks like a negative is decided
//! on 8 bits either way.
//!
//! The area around the film is made black: the light table and the clear border
//! are brighter than the base and come out black by themselves, and the holder,
//! which let no light through at all, would come out white; it is painted black
//! too, with the soft edge it has, so a scan of a negative ends up as a picture
//! in a dark surround, which is what Crop borders handles for slides as well.

use std::path::Path;

use anyhow::{bail, Result};
use image::{imageops, imageops::FilterType, Pixel, Rgb, RgbImage};
use rayon::prelude::*;

use crate::imaging::{
    linear_to_srgb, open_photo, save_photo, srgb_lut, srgb_lut16, Buf, Channel, Photo, Rgb16Image,
};

/// The side of the copy that the statistics are taken from.
const PROBE_SIDE: u32 = 320;
/// A byte this dark in every channel: nothing came through (the film holder).
const OPAQUE: usize = 16;
/// A byte this bright in every channel: nothing was in the way (the light table).
const CLEAR: usize = 250;
/// The share of the film whose channels are in the order the mask puts them (red
/// over green over blue), at least, for the base to be looked for among those
/// pixels only: a bright light table that is not clipped, or a bit of white, is not
/// film base.
const MASKED_SHARE: f32 = 0.5;
/// Where the thinnest film is: the base is this high a quantile of the light.
const BASE_QUANTILE: f32 = 0.99;
/// And the densest: this low a quantile.
const WHITE_QUANTILE: f32 = 0.01;
/// The slope of the film's response, in density per decade of exposure.
const GAMMA: f32 = 0.65;
/// The range of a scene in decades that is believed: more or less than this is
/// the picture being dull, or a scan with a lot besides film in it.
const SCENE_RANGE: (f32, f32) = (1.6, 3.0);
/// How far the density of one channel may stray from the mean of the three.
const DENSITY_SPREAD: (f32, f32) = (0.8, 1.25);
/// Less density than this between base and highlights is no picture.
const MIN_DENSITY: f32 = 0.15;
/// Light below this is not told apart from none when taking the density.
const MIN_LIGHT: f32 = 1e-4;
/// How many pixels of the copy are taken from the film along the holder and the
/// light table, where their edge is soft.
const HALO: usize = 2;
/// A copy with fewer pixels than this share that are film is not a scan of one.
const MIN_FILM_SHARE: f32 = 0.05;

/// What the base and the white point of the film are, per channel, and how to
/// turn light into the positive's.
struct Curve {
    /// Light through the film base.
    base: [f32; 3],
    /// Density from the base to the densest highlights.
    density: [f32; 3],
    /// How many decades of exposure the picture spans.
    scene: f32,
}

impl Curve {
    /// Linear light of the positive from the light `t` through the negative in
    /// channel `c`.
    fn positive(&self, c: usize, t: f32) -> f32 {
        let n = (self.base[c] / t.max(MIN_LIGHT)).log10() / self.density[c];
        let floor = 10f32.powf(-self.scene);
        (10f32.powf(self.scene * (n.clamp(0.0, 1.0) - 1.0)) - floor) / (1.0 - floor)
    }
}

/// The part of the copy that is film holder, with a rim, and the copy's size.
struct Holder {
    w: usize,
    h: usize,
    mask: Vec<bool>,
}

impl Holder {
    fn at(&self, x: u32, y: u32, w: u32, h: u32) -> bool {
        let px = (x as usize * self.w / w as usize).min(self.w - 1);
        let py = (y as usize * self.h / h as usize).min(self.h - 1);
        self.mask[py * self.w + px]
    }
}

struct Estimate {
    curve: Curve,
    holder: Option<Holder>,
}

/// A copy of the scan no longer than `PROBE_SIDE` on a side.
fn probe<T: Channel>(img: &Buf<T>) -> Buf<T>
where
    Rgb<T>: Pixel<Subpixel = T>,
{
    let (w, h) = img.dimensions();
    if w.max(h) <= PROBE_SIDE {
        return img.clone();
    }
    let scale = PROBE_SIDE as f32 / w.max(h) as f32;
    let size = |v: u32| ((v as f32 * scale).round() as u32).max(1);
    imageops::resize(img, size(w), size(h), FilterType::Triangle)
}

/// A small copy of a scan, as the light each pixel let through: all that the
/// statistics of a scan are taken from.
struct Small {
    w: usize,
    h: usize,
    light: Vec<[f32; 3]>,
}

impl Small {
    /// `lin` takes a level of the scan to its light.
    fn of<T: Channel>(img: &Buf<T>, lin: &[f32]) -> Small
    where
        Rgb<T>: Pixel<Subpixel = T>,
    {
        let small = probe(img);
        let light = small
            .pixels()
            .map(|p| p.0.map(|v| lin[v.widen() as usize]))
            .collect();
        Small {
            w: small.width() as usize,
            h: small.height() as usize,
            light,
        }
    }

    fn of_eight(img: &RgbImage) -> Small {
        Small::of(img, srgb_lut())
    }
}

fn quantile(v: &mut [f32], q: f32) -> f32 {
    v.sort_unstable_by(f32::total_cmp);
    v[((v.len() - 1) as f32 * q).round() as usize]
}

/// Whether a pixel's light is in the order the mask puts it: red, green, blue.
fn masked(p: &[f32; 3]) -> bool {
    p[0] > p[1] && p[1] > p[2]
}

/// The pixels of the copy that are film: neither holder nor light table, nor the
/// blend of one of them with film that a smaller copy makes along its edge.
fn film_light(small: &Small) -> (Vec<[f32; 3]>, usize) {
    let (w, h) = (small.w, small.h);
    let light = &small.light;
    let lin = srgb_lut();
    let (opaque, clear) = (lin[OPAQUE], lin[CLEAR]);
    let nothing: Vec<bool> = light
        .iter()
        .map(|p| p.iter().all(|&v| v <= opaque) || p.iter().all(|&v| v >= clear))
        .collect();
    let film = (0..w * h)
        .filter(|&i| {
            let (x, y) = (i % w, i / w);
            !(y.saturating_sub(HALO)..(y + HALO + 1).min(h)).any(|ny| {
                (x.saturating_sub(HALO)..(x + HALO + 1).min(w)).any(|nx| nothing[ny * w + nx])
            })
        })
        .map(|i| light[i])
        .collect();
    (film, light.len())
}

fn estimate(small: &Small) -> Option<Estimate> {
    let (film, total) = film_light(small);
    if (film.len() as f32) < MIN_FILM_SHARE * total as f32 {
        return None;
    }
    // A colour negative has its mask in every pixel, so the base is looked for among
    // the pixels that show it.
    let masked_px: Vec<[f32; 3]> = film.iter().copied().filter(masked).collect();
    let among: &[[f32; 3]] = if masked_px.len() as f32 >= MASKED_SHARE * film.len() as f32 {
        &masked_px
    } else {
        &film
    };
    let (mut base, mut white) = ([0f32; 3], [0f32; 3]);
    for c in 0..3 {
        let mut v: Vec<f32> = among.iter().map(|p| p[c]).collect();
        base[c] = quantile(&mut v, BASE_QUANTILE).max(MIN_LIGHT);
        let mut v: Vec<f32> = film.iter().map(|p| p[c]).collect();
        white[c] = quantile(&mut v, WHITE_QUANTILE).max(MIN_LIGHT);
    }
    let measured: [f32; 3] = std::array::from_fn(|c| (base[c] / white[c]).log10());
    let mean = measured.iter().sum::<f32>() / 3.0;
    if measured.iter().any(|&d| d < MIN_DENSITY) {
        return None;
    }
    // A scene that is mostly one colour has little of the others to measure.
    let density = measured.map(|d| d.clamp(mean * DENSITY_SPREAD.0, mean * DENSITY_SPREAD.1));
    let scene = (mean / GAMMA).clamp(SCENE_RANGE.0, SCENE_RANGE.1);
    let curve = Curve {
        base,
        density,
        scene,
    };
    Some(Estimate {
        curve,
        holder: holder_of(small),
    })
}

/// The pixels of the copy that no light came through and that reach the edge of
/// the scan through others like them, grown by the width of the soft edge.
fn holder_of(small: &Small) -> Option<Holder> {
    let (w, h) = (small.w, small.h);
    let lin = srgb_lut();
    let opaque = lin[OPAQUE];
    let dark: Vec<bool> = small
        .light
        .iter()
        .map(|p| p.iter().all(|&v| v <= opaque))
        .collect();
    let mut reached = vec![false; w * h];
    let mut todo: Vec<usize> = Vec::new();
    for x in 0..w {
        for y in [0, h - 1] {
            todo.push(y * w + x);
        }
    }
    for y in 0..h {
        for x in [0, w - 1] {
            todo.push(y * w + x);
        }
    }
    while let Some(i) = todo.pop() {
        if !dark[i] || reached[i] {
            continue;
        }
        reached[i] = true;
        let (x, y) = (i % w, i / w);
        if x > 0 {
            todo.push(i - 1);
        }
        if x + 1 < w {
            todo.push(i + 1);
        }
        if y > 0 {
            todo.push(i - w);
        }
        if y + 1 < h {
            todo.push(i + w);
        }
    }
    if !reached.iter().any(|&r| r) {
        return None;
    }
    let mut mask = reached.clone();
    for y in 0..h {
        for x in 0..w {
            if !reached[y * w + x] {
                continue;
            }
            for ny in y.saturating_sub(HALO)..(y + HALO + 1).min(h) {
                for nx in x.saturating_sub(HALO)..(x + HALO + 1).min(w) {
                    mask[ny * w + nx] = true;
                }
            }
        }
    }
    Some(Holder { w, h, mask })
}

fn encode(l: f32) -> u8 {
    (linear_to_srgb(l.clamp(0.0, 1.0)) * 255.0).round() as u8
}

/// The positive of a scanned negative, or `None` if the scan has no film picture
/// to measure.
pub fn positive(img: &RgbImage) -> Option<RgbImage> {
    let est = estimate(&Small::of_eight(img))?;
    let lin = srgb_lut();
    let table: [[u8; 256]; 3] =
        std::array::from_fn(|c| std::array::from_fn(|v| encode(est.curve.positive(c, lin[v]))));
    let (w, h) = img.dimensions();
    let mut out = vec![0u8; img.as_raw().len()];
    out.par_chunks_exact_mut(3 * w as usize)
        .zip(img.as_raw().par_chunks_exact(3 * w as usize))
        .enumerate()
        .for_each(|(y, (row, src))| {
            for (x, (px, p)) in row.chunks_exact_mut(3).zip(src.chunks_exact(3)).enumerate() {
                for c in 0..3 {
                    px[c] = table[c][p[c] as usize];
                }
                if est
                    .holder
                    .as_ref()
                    .is_some_and(|m| m.at(x as u32, y as u32, w, h))
                {
                    px.fill(0);
                }
            }
        });
    RgbImage::from_raw(w, h, out)
}

fn encode16(l: f32) -> u16 {
    (linear_to_srgb(l.clamp(0.0, 1.0)) * 65535.0).round() as u16
}

/// `positive` of a scan with 16 bits per channel: measured on a small copy of it
/// in 16 bits, and put through a table of 65 536 entries per channel, so that no
/// level of the scan is merged with its neighbour before the film's curve has
/// stretched it, which the shadows of a negative (its dense highlights) need.
pub fn positive16(img: &Rgb16Image) -> Option<Rgb16Image> {
    let lin = srgb_lut16();
    let est = estimate(&Small::of(img, lin))?;
    let table: [Vec<u16>; 3] = std::array::from_fn(|c| {
        lin.par_iter()
            .map(|&t| encode16(est.curve.positive(c, t)))
            .collect()
    });
    let (w, h) = img.dimensions();
    let mut out = vec![0u16; img.as_raw().len()];
    out.par_chunks_exact_mut(3 * w as usize)
        .zip(img.as_raw().par_chunks_exact(3 * w as usize))
        .enumerate()
        .for_each(|(y, (row, src))| {
            for (x, (px, p)) in row.chunks_exact_mut(3).zip(src.chunks_exact(3)).enumerate() {
                for c in 0..3 {
                    px[c] = table[c][p[c] as usize];
                }
                if est
                    .holder
                    .as_ref()
                    .is_some_and(|m| m.at(x as u32, y as u32, w, h))
                {
                    px.fill(0);
                }
            }
        });
    Rgb16Image::from_raw(w, h, out)
}

/// The base of a colour negative is at most this much blue and green, relative to
/// red, in light: orange. (An old or weak mask is less so; a yellowed print is
/// not orange enough.)
const BASE_BLUE: f32 = 0.55;
const BASE_GREEN: f32 = 0.75;
/// A colour negative has its mask's order of channels in this share of the film, at
/// least. An ordinary colour photo has far less of it.
const NEGATIVE_SHARE: f32 = 0.6;

/// Whether a scan looks like a colour negative: its brightest part, the film
/// base, is orange, and so is nearly all the rest. Black-and-white and toned
/// scans are never taken for one, which means a colour negative of a plain grey
/// scene is not either; a black-and-white negative is not told from a
/// black-and-white print at all.
pub fn looks_like_colour_negative(img: &RgbImage) -> bool {
    let (film, total) = film_light(&Small::of_eight(img));
    if (film.len() as f32) < MIN_FILM_SHARE * total as f32 {
        return false;
    }
    let ordered: Vec<[f32; 3]> = film.iter().copied().filter(masked).collect();
    if (ordered.len() as f32) < NEGATIVE_SHARE * film.len() as f32 {
        return false;
    }
    let base: [f32; 3] = std::array::from_fn(|c| {
        let mut v: Vec<f32> = ordered.iter().map(|p| p[c]).collect();
        quantile(&mut v, BASE_QUANTILE)
    });
    base[2] <= BASE_BLUE * base[0]
        && base[1] <= BASE_GREEN * base[0]
        && !crate::colorize::is_black_and_white(img)
}

/// Turn the negative at `path` into a positive.
pub fn invert(path: &Path) -> Result<()> {
    let out = match open_photo(path)? {
        Photo::Eight(img) => positive(&img).map(Photo::Eight),
        Photo::Sixteen(img) => positive16(&img).map(Photo::Sixteen),
    };
    match out {
        Some(out) => save_photo(&out, path),
        None => bail!("There is no film picture in this scan to turn into a positive"),
    }
}
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::imaging::{open_rgb, rgb_to_lab};
    use image::Rgb;

    /// A kind of film: the slope of each dye layer, and the light the scanner lets
    /// through the film base (its software exposes for it, so it lands at a byte
    /// it is happy with): orange for a mask, grey for black-and-white film.
    pub(crate) struct Film {
        pub(crate) gamma: [f32; 3],
        pub(crate) scanned_base: [f32; 3],
    }

    /// A typical C-41 film: a strong orange mask, dye layers of different slopes.
    pub(crate) const C41: Film = Film {
        gamma: [0.60, 0.66, 0.74],
        scanned_base: [0.70, 0.40, 0.25],
    };
    /// An older or weaker mask, scanned with less correction.
    pub(crate) const WEAK: Film = Film {
        gamma: [0.70, 0.70, 0.75],
        scanned_base: [0.60, 0.40, 0.30],
    };
    /// Black-and-white film: no mask, one slope.
    pub(crate) const BW: Film = Film {
        gamma: [0.65; 3],
        scanned_base: [0.8; 3],
    };

    /// The light a negative of this kind lets through where the scene has `scene`
    /// (linear, 1 being white): density grows with the logarithm of the exposure,
    /// with a toe where the film hardly responds to little light.
    pub(crate) fn exposed(film: &Film, scene: [f32; 3]) -> [f32; 3] {
        const TOE: f32 = 0.003;
        std::array::from_fn(|c| {
            let density = film.gamma[c] * (1.0 + scene[c] / TOE).log10();
            10f32.powf(-density) * film.scanned_base[c]
        })
    }

    pub(crate) fn byte(light: f32) -> u8 {
        (linear_to_srgb(light.clamp(0.0, 1.0)) * 255.0).round() as u8
    }

    /// Grain: noise of a few per cent, the same for the same pixel.
    pub(crate) fn grain(x: u32, y: u32, c: usize) -> f32 {
        let h =
            x.wrapping_mul(73856093) ^ y.wrapping_mul(19349663) ^ (c as u32).wrapping_mul(83492791);
        let h = h.wrapping_mul(2654435761) >> 16;
        1.0 + (h % 1000) as f32 / 1000.0 * 0.03 - 0.015
    }

    #[derive(Clone, Copy)]
    pub(crate) enum Around {
        /// Black plastic that lets no light through.
        Holder,
        /// A light table, clipped white.
        Table,
        /// The scan ends at the rebate.
        Nothing,
    }

    /// A scan of a negative: where the frame is, and the whole of it.
    pub(crate) struct Scan {
        pub(crate) img: RgbImage,
        pub(crate) frame: (u32, u32, u32, u32),
        /// The rebate and what is around it: x, y, width, height of the film.
        pub(crate) film: (u32, u32, u32, u32),
    }

    /// `positive` photographed on `film` as a frame with a rebate of unexposed film
    /// around it, and `around` around that; `soft` blurs the whole scan a little.
    pub(crate) fn scan(positive: &RgbImage, film: &Film, around: Around, soft: bool) -> Scan {
        let (fw, fh) = positive.dimensions();
        let rebate = fw / 12;
        let outer = match around {
            Around::Nothing => 0,
            _ => fw / 10,
        };
        let (w, h) = (fw + 2 * (rebate + outer), fh + 2 * (rebate + outer));
        let lin = srgb_lut();
        let inside = |lo: u32, v: u32, size: u32| v >= lo && v < lo + size;
        let img = RgbImage::from_fn(w, h, |x, y| {
            let t = if inside(outer + rebate, x, fw) && inside(outer + rebate, y, fh) {
                let p = positive.get_pixel(x - outer - rebate, y - outer - rebate);
                exposed(film, [0, 1, 2].map(|c| lin[p[c] as usize]))
            } else if inside(outer, x, fw + 2 * rebate) && inside(outer, y, fh + 2 * rebate) {
                film.scanned_base
            } else {
                match around {
                    Around::Holder => [0.003; 3],
                    _ => [1.0; 3],
                }
            };
            Rgb([0, 1, 2].map(|c| byte(t[c] * grain(x, y, c))))
        });
        // A soft edge: where the film ends and where the frame does, the scan is
        // blurred, and the picture itself is not.
        let img = if soft {
            let blurred = imageproc::filter::gaussian_blur_f32(&img, 1.2);
            let near = |lo: u32, v: u32, size: u32| {
                (v + 5 >= lo && v <= lo + 5) || (v + 5 >= lo + size && v <= lo + size + 5)
            };
            RgbImage::from_fn(w, h, |x, y| {
                let edge = |lo: u32, size_w: u32, size_h: u32| {
                    (near(lo, x, size_w) && y + 5 >= lo && y <= lo + size_h + 5)
                        || (near(lo, y, size_h) && x + 5 >= lo && x <= lo + size_w + 5)
                };
                let (film_edge, frame_edge) = (
                    edge(outer, fw + 2 * rebate, fh + 2 * rebate),
                    edge(outer + rebate, fw, fh),
                );
                *if film_edge || frame_edge {
                    blurred.get_pixel(x, y)
                } else {
                    img.get_pixel(x, y)
                }
            })
        } else {
            img
        };
        Scan {
            img,
            frame: (outer + rebate, outer + rebate, fw, fh),
            film: (outer, outer, fw + 2 * rebate, fh + 2 * rebate),
        }
    }

    /// `scan` with 16 bits per channel, no grain and no soft edge: the 16-bit
    /// `positive` photographed on `film`, with a rebate around it and `around`
    /// around that. Gives the scan and where the frame is: x, y, width, height.
    pub(crate) fn scan16(
        positive: &Rgb16Image,
        film: &Film,
        around: Around,
    ) -> (Rgb16Image, (u32, u32, u32, u32)) {
        let (fw, fh) = positive.dimensions();
        let rebate = fw / 12;
        let outer = match around {
            Around::Nothing => 0,
            _ => fw / 10,
        };
        let (w, h) = (fw + 2 * (rebate + outer), fh + 2 * (rebate + outer));
        let lin = srgb_lut16();
        let inside = |lo: u32, v: u32, size: u32| v >= lo && v < lo + size;
        let img = Rgb16Image::from_fn(w, h, |x, y| {
            let t = if inside(outer + rebate, x, fw) && inside(outer + rebate, y, fh) {
                let p = positive.get_pixel(x - outer - rebate, y - outer - rebate);
                exposed(film, [0, 1, 2].map(|c| lin[p[c] as usize]))
            } else if inside(outer, x, fw + 2 * rebate) && inside(outer, y, fh + 2 * rebate) {
                film.scanned_base
            } else {
                match around {
                    Around::Holder => [0.003; 3],
                    _ => [1.0; 3],
                }
            };
            Rgb([0, 1, 2].map(|c| (linear_to_srgb(t[c].clamp(0.0, 1.0)) * 65535.0).round() as u16))
        });
        (img, (outer + rebate, outer + rebate, fw, fh))
    }

    /// A strip of negatives: the frames of `positives` side by side with a gap of
    /// film between them, the rebate around them, and `around` around that.
    /// Gives the strip and where each frame lies: x, y, width, height.
    pub(crate) fn strip(
        positives: &[RgbImage],
        film: &Film,
        around: Around,
    ) -> (RgbImage, Vec<(u32, u32, u32, u32)>) {
        let (fw, fh) = positives[0].dimensions();
        let (gap, rebate_x, rebate_y) = (fw / 20, fw / 12, fh / 6);
        let outer = match around {
            Around::Nothing => 0,
            _ => fw / 10,
        };
        let n = positives.len() as u32;
        let film_w = 2 * rebate_x + n * fw + (n - 1) * gap;
        let film_h = 2 * rebate_y + fh;
        let frames: Vec<_> = (0..n)
            .map(|i| (outer + rebate_x + i * (fw + gap), outer + rebate_y, fw, fh))
            .collect();
        let lin = srgb_lut();
        let inside = |(x0, y0, w, h): (u32, u32, u32, u32), x: u32, y: u32| {
            x >= x0 && x < x0 + w && y >= y0 && y < y0 + h
        };
        let img = RgbImage::from_fn(film_w + 2 * outer, film_h + 2 * outer, |x, y| {
            let t = if let Some((i, f)) = frames.iter().enumerate().find(|(_, f)| inside(**f, x, y))
            {
                let p = positives[i].get_pixel(x - f.0, y - f.1);
                exposed(film, [0, 1, 2].map(|c| lin[p[c] as usize]))
            } else if inside((outer, outer, film_w, film_h), x, y) {
                film.scanned_base
            } else {
                match around {
                    Around::Holder => [0.003; 3],
                    _ => [1.0; 3],
                }
            };
            Rgb([0, 1, 2].map(|c| byte(t[c] * grain(x, y, c))))
        });
        (img, frames)
    }

    /// How far two photos are from each other: the mean difference in each
    /// channel in bytes, the mean ΔE, and the mean signed difference in a and b,
    /// which is a cast.
    pub(crate) struct Diff {
        pub(crate) bytes: f32,
        pub(crate) delta_e: f32,
        pub(crate) cast: (f32, f32),
    }

    pub(crate) fn compare(a: &RgbImage, b: &RgbImage) -> Diff {
        assert_eq!(a.dimensions(), b.dimensions());
        let lin = srgb_lut();
        let n = (a.width() * a.height()) as f32;
        let (mut bytes, mut de, mut da, mut db) = (0.0, 0.0, 0.0, 0.0);
        for (p, q) in a.pixels().zip(b.pixels()) {
            bytes += (0..3)
                .map(|c| (p[c] as f32 - q[c] as f32).abs())
                .sum::<f32>();
            let (l1, a1, b1) = rgb_to_lab(lin, p[0], p[1], p[2]);
            let (l2, a2, b2) = rgb_to_lab(lin, q[0], q[1], q[2]);
            de += ((l1 - l2).powi(2) + (a1 - a2).powi(2) + (b1 - b2).powi(2)).sqrt();
            da += a1 - a2;
            db += b1 - b2;
        }
        Diff {
            bytes: bytes / n / 3.0,
            delta_e: de / n,
            cast: (da / n, db / n),
        }
    }

    pub(crate) fn frame_of(out: &RgbImage, s: &Scan) -> RgbImage {
        let (x, y, w, h) = s.frame;
        imageops::crop_imm(out, x, y, w, h).to_image()
    }

    /// 255 − x of the frame: what inverting the bytes would give.
    pub(crate) fn naive(s: &Scan) -> RgbImage {
        let (x, y, w, h) = s.frame;
        RgbImage::from_fn(w, h, |i, j| {
            let p = s.img.get_pixel(x + i, y + j);
            Rgb([255 - p[0], 255 - p[1], 255 - p[2]])
        })
    }

    /// One of the sample photographs of the website (public domain), at half
    /// size, with black and white that are neutral and reach the ends of each
    /// channel: a negative says nothing of how bright the scene was or how dark
    /// its shadows, nor of a tint all of it has, so a photo that lacks black or
    /// white is stretched by any conversion.
    pub(crate) fn photo(name: &str) -> RgbImage {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../docs/assets")
            .join(name);
        let img = open_rgb(&path).unwrap();
        let (w, h) = img.dimensions();
        let img = imageops::resize(&img, w / 2, h / 2, FilterType::Triangle);
        let lin = srgb_lut();
        let ends: [(f32, f32); 3] = std::array::from_fn(|c| {
            let mut v: Vec<f32> = img.pixels().map(|p| lin[p[c] as usize]).collect();
            (quantile(&mut v.clone(), 0.01), quantile(&mut v, 0.99))
        });
        RgbImage::from_fn(w / 2, h / 2, |x, y| {
            let p = img.get_pixel(x, y);
            Rgb([0, 1, 2].map(|c| {
                let (black, white) = ends[c];
                byte((lin[p[c] as usize] - black).max(0.0) * 0.96 / (white - black))
            }))
        })
    }

    pub(crate) fn positive_of(img: &RgbImage) -> RgbImage {
        positive(img).expect("a film picture")
    }

    /// Patches of colour: black, white, six greys and some colours of a scene.
    pub(crate) fn chart() -> (RgbImage, Vec<(u32, u32, [u8; 3])>) {
        let colours: [[u8; 3]; 24] = [
            [6, 6, 6],
            [250, 250, 250],
            [30, 30, 30],
            [60, 60, 60],
            [95, 95, 95],
            [130, 130, 130],
            [170, 170, 170],
            [210, 210, 210],
            [200, 150, 120],
            [110, 150, 200],
            [70, 110, 60],
            [180, 50, 40],
            [40, 60, 150],
            [220, 200, 60],
            [190, 90, 150],
            [60, 160, 160],
            [140, 100, 70],
            [230, 230, 200],
            [100, 120, 140],
            [150, 180, 90],
            [215, 120, 50],
            [90, 60, 120],
            [235, 175, 175],
            [20, 40, 30],
        ];
        let (pw, ph) = (60u32, 50u32);
        let img = RgbImage::from_fn(6 * pw, 4 * ph, |x, y| {
            Rgb(colours[((y / ph) * 6 + x / pw) as usize])
        });
        let centres = (0..24)
            .map(|i| {
                (
                    (i % 6) * pw + pw / 2,
                    (i / 6) * ph + ph / 2,
                    colours[i as usize],
                )
            })
            .collect();
        (img, centres)
    }

    pub(crate) fn off_by(a: [u8; 3], b: [u8; 3]) -> i32 {
        (0..3)
            .map(|c| (a[c] as i32 - b[c] as i32).abs())
            .max()
            .unwrap()
    }
    pub(crate) fn chroma_of(img: &RgbImage) -> f32 {
        let lin = srgb_lut();
        img.pixels()
            .map(|p| {
                let (_, a, b) = rgb_to_lab(lin, p[0], p[1], p[2]);
                a.hypot(b)
            })
            .sum::<f32>()
            / (img.width() * img.height()) as f32
    }

    /// The most any channel of any pixel of `area` of `img` has: x, y, w, h.
    pub(crate) fn brightest(img: &RgbImage, area: (u32, u32, u32, u32)) -> u8 {
        let (x, y, w, h) = area;
        imageops::crop_imm(img, x, y, w, h)
            .to_image()
            .pixels()
            .flat_map(|p| p.0)
            .max()
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::imaging::save_rgb;
    use image::Rgb;

    #[test]
    fn a_colour_negative_comes_out_as_the_photo_it_was_made_from() {
        for name in ["after-1.webp", "after-2.webp"] {
            let positive = photo(name);
            for (kind, film) in [("c41", &C41), ("weak", &WEAK)] {
                for (place, around, soft) in [
                    ("holder", Around::Holder, true),
                    ("table", Around::Table, true),
                    ("none", Around::Nothing, false),
                ] {
                    let s = scan(&positive, film, around, soft);
                    let out = frame_of(&positive_of(&s.img), &s);
                    let d = compare(&out, &positive);
                    let n = compare(&naive(&s), &positive);
                    // Close in tone and in colour, not by luck: inverting the bytes is far off.
                    assert!(
                        d.bytes < 12.0,
                        "{name} {kind} {place}: off by {} bytes",
                        d.bytes
                    );
                    assert!(d.delta_e < 6.5, "{name} {kind} {place}: ΔE {}", d.delta_e);
                    assert!(
                        d.cast.0.abs() < 3.5 && d.cast.1.abs() < 3.5,
                        "{name} {kind} {place}: cast {:?}",
                        d.cast
                    );
                    assert!(n.bytes > 3.0 * d.bytes && n.delta_e > 3.0 * d.delta_e);
                }
            }
        }
    }

    /// With a black and a white in the scene the maths is exact up to what 8 bits
    /// can hold of the dense end, where one byte of a dark channel is several per
    /// cent of the light: colours and greys come back, greys without a cast.
    #[test]
    fn a_chart_comes_back_with_its_greys_neutral_and_its_colours_right() {
        let (positive, centres) = chart();
        for (kind, film, spread) in [("c41", &C41, 14), ("weak", &WEAK, 14), ("bw", &BW, 9)] {
            for (place, around) in [
                ("with a holder", Around::Holder),
                ("on a table", Around::Table),
            ] {
                let s = scan(&positive, film, around, false);
                let out = frame_of(&positive_of(&s.img), &s);
                for &(x, y, want) in &centres {
                    let got = out.get_pixel(x, y).0;
                    assert!(
                        off_by(got, want) <= 12,
                        "{kind} {place}: {want:?} came back as {got:?}"
                    );
                    if want[0] == want[1] && want[1] == want[2] {
                        let (lo, hi) = (*got.iter().min().unwrap(), *got.iter().max().unwrap());
                        assert!(
                            hi - lo <= spread,
                            "{kind} {place}: grey {want:?} came back as {got:?}"
                        );
                    }
                }
            }
            // No rebate to read the base from: the frame alone, whose thinnest
            // film is its black.
            let s = scan(&positive, film, Around::Nothing, false);
            let out = positive_of(&frame_of(&s.img, &s));
            for &(x, y, want) in &centres {
                let got = out.get_pixel(x, y).0;
                assert!(
                    off_by(got, want) <= 12,
                    "{kind} without a rebate: {want:?} came back as {got:?}"
                );
            }
        }
    }

    #[test]
    fn black_and_white_film_stays_neutral() {
        let grey = image::DynamicImage::ImageRgb8(photo("after-3.webp"))
            .grayscale()
            .into_rgb8();
        let s = scan(&grey, &BW, Around::Holder, true);
        let out = frame_of(&positive_of(&s.img), &s);
        let d = compare(&out, &grey);
        assert!(
            d.bytes < 8.0 && d.delta_e < 4.0,
            "{} bytes, ΔE {}",
            d.bytes,
            d.delta_e
        );
        assert!(chroma_of(&out) < 1.5, "chroma {}", chroma_of(&out));

        // A scan that is a little warm, as one in colour mode is: the film has no
        // colour, so the result has none.
        let warm = Film {
            scanned_base: [0.86, 0.80, 0.72],
            ..BW
        };
        let s = scan(&grey, &warm, Around::Holder, true);
        let out = frame_of(&positive_of(&s.img), &s);
        assert!(chroma_of(&out) < 2.5, "chroma {}", chroma_of(&out));
    }

    /// What is not the picture comes out black, so that the scan is a picture in a
    /// dark surround whatever was around it: the rebate, the holder that let no
    /// light through (white if only the bytes were turned), a light table, and the
    /// soft edges between them.
    #[test]
    fn the_film_around_the_picture_comes_out_black() {
        let positive = photo("after-1.webp");
        for (place, around) in [("holder", Around::Holder), ("table", Around::Table)] {
            let s = scan(&positive, &C41, around, true);
            let out = positive_of(&s.img);
            let (w, h) = out.dimensions();
            let (fx, fy, fw, fh) = s.frame;
            let (ox, oy, ow, oh) = s.film;
            // The rebate, apart from a rim beside the picture.
            let rim = 6;
            for area in [
                (ox + rim, oy + rim, ow - 2 * rim, fy - oy - 2 * rim),
                (ox + rim, fy + fh + rim, ow - 2 * rim, fy - oy - 2 * rim),
                (ox + rim, fy, fx - ox - 2 * rim, fh),
                (fx + fw + rim, fy, fx - ox - 2 * rim, fh),
            ] {
                assert!(
                    brightest(&out, area) < 24,
                    "{place}: the rebate is not black at {area:?}"
                );
            }
            // What is around the film, apart from a rim beside it, and the rim.
            for area in [
                (0, 0, w, oy.saturating_sub(rim)),
                (0, oy + oh + rim, w, h - (oy + oh + rim)),
                (0, 0, ox.saturating_sub(rim), h),
                (ox + ow + rim, 0, w - (ox + ow + rim), h),
            ] {
                assert!(
                    brightest(&out, area) < 24,
                    "{place}: the outside is not black at {area:?}"
                );
            }
            for area in [
                (
                    ox.saturating_sub(rim),
                    oy.saturating_sub(rim),
                    ow + 2 * rim,
                    2 * rim,
                ),
                (ox.saturating_sub(rim), oy + oh - rim, ow + 2 * rim, 2 * rim),
                (
                    ox.saturating_sub(rim),
                    oy.saturating_sub(rim),
                    2 * rim,
                    oh + 2 * rim,
                ),
                (ox + ow - rim, oy.saturating_sub(rim), 2 * rim, oh + 2 * rim),
            ] {
                assert!(
                    brightest(&out, area) < 24,
                    "{place}: a bright rim along the film at {area:?}"
                );
            }
            // And the picture is still there.
            assert!(brightest(&out, s.frame) > 200);
        }
    }

    /// A blown highlight inside the picture is film that let (nearly) no light
    /// through as well, but it is not the holder: it does not reach the edge.
    #[test]
    fn a_dense_highlight_in_the_picture_is_not_taken_for_the_holder() {
        let positive = photo("after-1.webp");
        let mut s = scan(&positive, &C41, Around::Holder, false);
        let (fx, fy, fw, fh) = s.frame;
        let (cx, cy) = (fx + fw / 3, fy + fh / 2);
        for y in cy..cy + 14 {
            for x in cx..cx + 14 {
                s.img.put_pixel(x, y, Rgb([3, 2, 1]));
            }
        }
        let out = positive_of(&s.img);
        assert!(out.get_pixel(cx + 7, cy + 7).0.iter().all(|&v| v > 240));
    }

    #[test]
    fn a_scan_with_no_picture_on_film_is_left_alone() {
        for (what, img) in [
            ("black", RgbImage::from_pixel(80, 60, Rgb([0, 0, 0]))),
            ("white", RgbImage::from_pixel(80, 60, Rgb([255, 255, 255]))),
            ("grey", RgbImage::from_pixel(80, 60, Rgb([120, 120, 120]))),
        ] {
            assert!(positive(&img).is_none(), "{what}");
        }
        let dir = std::env::temp_dir().join(format!("pa_negative_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("blank.png");
        save_rgb(&RgbImage::from_pixel(80, 60, Rgb([120, 120, 120])), &path).unwrap();
        let before = std::fs::read(&path).unwrap();
        let err = invert(&path).unwrap_err().to_string();
        assert!(err.contains("no film picture"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The maths is for light as a number, not for bytes: it is smooth and
    /// monotone between the base and far beyond the white point, whatever
    /// resolution the light comes in.
    #[test]
    fn the_curve_is_one_of_light_and_not_of_bytes() {
        let curve = Curve {
            base: [0.7, 0.4, 0.25],
            density: [1.4, 1.6, 1.8],
            scene: 2.5,
        };
        for c in 0..3 {
            assert!(curve.positive(c, curve.base[c]).abs() < 1e-6, "channel {c}");
            let white = curve.base[c] / 10f32.powf(curve.density[c]);
            assert!((curve.positive(c, white) - 1.0).abs() < 1e-5, "channel {c}");
            let mut last = f32::MAX;
            for i in 0..=65535u32 {
                // From the base to a hundredth of the white point's light, in 16-bit steps.
                let t = curve.base[c] * (1.0 - i as f32 / 65536.0) + 1e-6;
                let l = curve.positive(c, t.max(white * 0.01));
                assert!((0.0..=1.0).contains(&l));
                assert!(
                    l >= last || last == f32::MAX,
                    "channel {c} is not monotone at {t}"
                );
                last = l;
            }
            // More light than the base lets through is black, no matter how much.
            assert_eq!(curve.positive(c, 5.0), 0.0);
        }
    }

    /// What a scan is taken for.
    #[test]
    fn a_colour_negative_is_recognised_and_other_scans_are_not() {
        for name in ["after-1.webp", "after-2.webp"] {
            let positive = photo(name);
            for (kind, film) in [("c41", &C41), ("weak", &WEAK)] {
                for around in [Around::Holder, Around::Table, Around::Nothing] {
                    let s = scan(&positive, film, around, false);
                    assert!(looks_like_colour_negative(&s.img), "{name} {kind} negative");
                }
            }
            assert!(!looks_like_colour_negative(&positive), "{name}");
            // A print that has yellowed, or been toned.
            let yellowed = RgbImage::from_fn(positive.width(), positive.height(), |x, y| {
                let p = positive.get_pixel(x, y);
                Rgb([p[0], (p[1] as f32 * 0.92) as u8, (p[2] as f32 * 0.72) as u8])
            });
            assert!(!looks_like_colour_negative(&yellowed), "{name} yellowed");
            let sepia = RgbImage::from_fn(positive.width(), positive.height(), |x, y| {
                let p = positive.get_pixel(x, y);
                let g = (0.3 * p[0] as f32 + 0.59 * p[1] as f32 + 0.11 * p[2] as f32) / 255.0;
                Rgb([
                    (g * 1.07 * 255.0).min(255.0) as u8,
                    (g * 0.88 * 255.0) as u8,
                    (g * 0.66 * 255.0) as u8,
                ])
            });
            assert!(!looks_like_colour_negative(&sepia), "{name} sepia");
        }
        // Black-and-white film has no mask to see, and is never told from a print.
        let grey = image::DynamicImage::ImageRgb8(photo("after-3.webp"))
            .grayscale()
            .into_rgb8();
        assert!(!looks_like_colour_negative(&grey));
        assert!(!looks_like_colour_negative(
            &scan(&grey, &BW, Around::Holder, false).img
        ));
        assert!(!looks_like_colour_negative(&RgbImage::new(10, 10)));
    }

    /// Scans come in all sizes; what is measured is a small copy.
    #[test]
    fn a_big_scan_comes_out_as_a_small_one_does() {
        let positive = photo("after-2.webp");
        let small = scan(&positive, &C41, Around::Holder, false);
        let (w, h) = small.img.dimensions();
        let big = imageops::resize(&small.img, w * 3, h * 3, FilterType::Triangle);
        let from_small = positive_of(&small.img);
        let from_big = imageops::resize(&positive_of(&big), w, h, FilterType::Triangle);
        let d = compare(&from_big, &from_small);
        assert!(
            d.bytes < 5.0 && d.delta_e < 2.5,
            "{} bytes, ΔE {}",
            d.bytes,
            d.delta_e
        );
    }

    /// Four photos, 300 × 200, for frames of a strip.
    fn four_frames() -> Vec<RgbImage> {
        [
            "after-1.webp",
            "after-2.webp",
            "after-3.webp",
            "after-1.webp",
        ]
        .iter()
        .map(|name| imageops::resize(&photo(name), 300, 200, imageops::FilterType::Triangle))
        .collect()
    }

    #[test]
    fn frames_cut_from_a_strip_by_hand_each_come_out_as_their_photo() {
        let photos = four_frames();
        for (name, around) in [("holder", Around::Holder), ("table", Around::Table)] {
            let (img, frames) = strip(&photos, &C41, around);
            let width = img.width() as f64;
            // The regions the editor would give for four rectangles drawn round the frames.
            let wanted: Vec<_> = frames
                .iter()
                .map(|&(x, y, w, h)| crate::models::Region {
                    x: (x as f64 + w as f64 / 2.0) / width,
                    y: (y as f64 + h as f64 / 2.0) / width,
                    w: w as f64 / width,
                    h: h as f64 / width,
                    angle: 0.0,
                })
                .collect();
            let plan = crate::regions::plan(&wanted, img.height() as f64 / width).unwrap();
            for (part, positive) in plan.iter().zip(&photos) {
                let cut = crate::regions::cut(&img, part).unwrap();
                let out = positive_of(&cut);
                // The cut has a little film round the frame: the photo is in the middle.
                let m = ((cut.width() - 300) / 2, (cut.height() - 200) / 2);
                let d = compare(
                    &imageops::crop_imm(&out, m.0, m.1, 300, 200).to_image(),
                    positive,
                );
                assert!(
                    d.bytes < 14.0 && d.delta_e < 7.0,
                    "{name}: {} bytes, {} ΔE",
                    d.bytes,
                    d.delta_e
                );
            }
        }
    }

    #[test]
    fn four_slides_on_a_black_holder_are_found_one_by_one() {
        let photos = four_frames();
        let mut bed = RgbImage::from_pixel(1400, 520, Rgb([3, 3, 3]));
        for (i, p) in photos.iter().enumerate() {
            imageops::replace(&mut bed, p, 60 + i as i64 * 340, 150);
        }
        let found = crate::regions::detect(&bed);
        assert_eq!(found.len(), 4);
        for (i, f) in found.iter().enumerate() {
            assert!(f.confident);
            let middle = (60.0 + i as f64 * 340.0 + 150.0) / 1400.0;
            assert!((f.region.x - middle).abs() < 0.01, "{i}: {:?}", f.region);
        }
    }
}
