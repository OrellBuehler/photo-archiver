//! "Restore colour" for a photo with 16 bits per channel.
//!
//! The steps are those of the 8-bit `restored` in the parent module: lightness
//! evened out by CLAHE (contrast-limited histogram equalisation on 8 × 8 tiles),
//! the cast taken off, the saturation raised. What differs is where the numbers
//! are rounded to levels:
//!
//! - the lightness L\* is kept to 16 bits (a level of 655.35 per unit of L\*)
//!   where the 8-bit path keeps it to 255 levels;
//! - a tile's histogram is the same 256 bins, clipped the same way, so that the
//!   contrast it allows is what the 8-bit path allows (more bins would need more
//!   pixels per bin to be clipped to anything); but its cumulative sum is read as
//!   the continuous curve it stands for, a straight line across each bin, instead
//!   of a step per bin. A level of 16 bits then has a value of its own in the map
//!   where the 8-bit path gives all the levels of a bin the same;
//! - the maps of the four tiles around a pixel are interpolated as floats, and
//!   the lightness a pixel comes out with is not rounded to a level before it
//!   goes back to colour;
//! - the result is written in 16 bits.
//!
//! A faded print is where this matters: its tones lie in a narrow band, say a
//! tenth of the range. From an 8-bit copy the stretch has twenty-odd levels to
//! spread over the whole range, and a sky shows bands; from 16 bits it has
//! thousands of levels and the sky stays smooth.

use rayon::prelude::*;

use super::{hsv_to_rgb, lab_of_light, lab_to_rgb, rgb_to_hsv, srgb_lut16, Rgb16Image};

/// Bins of a tile's histogram of lightness: those of an 8-bit photo.
const BINS: usize = 256;
/// Levels of 0..=65535 per unit of L\* (0..100).
const L_SCALE: f32 = 655.35;
const TILES: usize = 8;
const CLIP_LIMIT: f32 = 2.0;

fn to_u16(v: f32) -> u16 {
    (v * 65535.0).round().clamp(0.0, 65535.0) as u16
}

/// The maps of the tiles of a photo, from the lightness of a pixel to the one it
/// is given.
struct Tiles {
    tw: usize,
    th: usize,
    /// For each tile, `BINS + 1` edges: the map's value (0..=65535) at the lower
    /// edge of each bin and above the last.
    maps: Vec<f32>,
}

impl Tiles {
    /// The histograms of the lightness `l` of a `w`×`h` photo on 8 × 8 tiles,
    /// clipped and turned into maps.
    fn of(l: &[u16], w: usize, h: usize) -> Tiles {
        let tw = w.div_ceil(TILES).max(1);
        let th = h.div_ceil(TILES).max(1);
        let mut maps = vec![0f32; TILES * TILES * (BINS + 1)];
        maps.par_chunks_mut(BINS + 1)
            .enumerate()
            .for_each(|(t, map)| {
                let (tx, ty) = (t % TILES, t / TILES);
                let (x0, y0) = (tx * tw, ty * th);
                let (x1, y1) = (((tx + 1) * tw).min(w), ((ty + 1) * th).min(h));
                if x0 >= x1 || y0 >= y1 {
                    for (j, m) in map.iter_mut().enumerate() {
                        *m = (j as f32 - 0.5).max(0.0) * 257.0;
                    }
                    return;
                }

                // Bin `i` holds the lightness that rounds to level `i` of 255.
                let mut hist = [0u32; BINS];
                let mut count = 0u32;
                for y in y0..y1 {
                    for &v in &l[y * w + x0..y * w + x1] {
                        hist[((v as u32 + 128) / 257) as usize] += 1;
                    }
                    count += (x1 - x0) as u32;
                }

                let clip = (CLIP_LIMIT * count as f32 / BINS as f32).max(1.0) as u32;
                let mut excess = 0u32;
                for bin in hist.iter_mut() {
                    if *bin > clip {
                        excess += *bin - clip;
                        *bin = clip;
                    }
                }
                let inc = excess / BINS as u32;
                let rem = (excess % BINS as u32) as usize;
                for (i, bin) in hist.iter_mut().enumerate() {
                    *bin += inc;
                    if i < rem {
                        *bin += 1;
                    }
                }

                let mut cdf = 0u32;
                let scale = 65535.0 / count as f32;
                map[0] = 0.0;
                for (i, bin) in hist.iter().enumerate() {
                    cdf += *bin;
                    map[i + 1] = cdf as f32 * scale;
                }
            });
        Tiles { tw, th, maps }
    }

    /// The lightness (0..=65535, not rounded) that the pixel at `x, y` with
    /// lightness `v` is given: the value in the maps of the four tiles whose
    /// centres are around it, weighted by how near it is to each.
    fn at(&self, x: usize, y: usize, v: u16) -> f32 {
        // Bin `i` spans the levels from `i - ½` to `i + ½`: its lower edge is
        // edge `i`, and a level in it is that far between the two edges.
        let p = v as f32 / 257.0 + 0.5;
        let bin = (p as usize).min(BINS - 1);
        let frac = p - bin as f32;
        let fx = x as f32 / self.tw as f32 - 0.5;
        let fy = y as f32 / self.th as f32 - 0.5;
        let (tx0, ty0) = (fx.floor(), fy.floor());
        let (dx, dy) = (fx - tx0, fy - ty0);
        let clamp = |t: i32| t.clamp(0, TILES as i32 - 1) as usize;
        let (xa, xb) = (clamp(tx0 as i32), clamp(tx0 as i32 + 1));
        let (ya, yb) = (clamp(ty0 as i32), clamp(ty0 as i32 + 1));
        let map = |ty: usize, tx: usize| {
            let m = &self.maps[(ty * TILES + tx) * (BINS + 1) + bin..][..2];
            m[0] + (m[1] - m[0]) * frac
        };
        let top = map(ya, xa) * (1.0 - dx) + map(ya, xb) * dx;
        let bottom = map(yb, xa) * (1.0 - dx) + map(yb, xb) * dx;
        top * (1.0 - dy) + bottom * dy
    }
}

/// `restore_color` of a photo with 16 bits per channel; `None` for no pixels.
pub(super) fn restored(img: &Rgb16Image) -> Option<Rgb16Image> {
    let (w, h) = img.dimensions();
    let (wu, hu) = (w as usize, h as usize);
    let n = wu * hu;
    if n == 0 {
        return None;
    }

    let lin = srgb_lut16();
    let lab: Vec<(u16, f32, f32)> = img
        .as_raw()
        .par_chunks_exact(3)
        .map(|p| {
            let (l, a, b) =
                lab_of_light(lin[p[0] as usize], lin[p[1] as usize], lin[p[2] as usize]);
            ((l * L_SCALE).round().clamp(0.0, 65535.0) as u16, a, b)
        })
        .collect();
    let l_ch: Vec<u16> = lab.iter().map(|t| t.0).collect();
    let tiles = Tiles::of(&l_ch, wu, hu);
    drop(l_ch);

    let (sum_a, sum_b) = lab
        .par_iter()
        .map(|t| (t.1 as f64, t.2 as f64))
        .reduce(|| (0.0, 0.0), |x, y| (x.0 + y.0, x.1 + y.1));
    let (a_mean, b_mean) = ((sum_a / n as f64) as f32, (sum_b / n as f64) as f32);
    let shift_a = if a_mean.abs() >= 3.0 { a_mean } else { 0.0 };
    let shift_b = if b_mean.abs() >= 3.0 { b_mean } else { 0.0 };

    let mut out = vec![0u16; n * 3];
    out.par_chunks_exact_mut(3 * wu)
        .enumerate()
        .for_each(|(y, row)| {
            for (x, px) in row.chunks_exact_mut(3).enumerate() {
                let (v, a, b) = lab[y * wu + x];
                let l = tiles.at(x, y, v) / L_SCALE;
                let (r, g, bl) = lab_to_rgb(l, a - shift_a, b - shift_b);
                let (hh, ss, vv) = rgb_to_hsv(r, g, bl);
                let (r2, g2, b2) = hsv_to_rgb(hh, (ss * 1.15).min(1.0), vv);
                px.copy_from_slice(&[to_u16(r2), to_u16(g2), to_u16(b2)]);
            }
        });
    Some(Rgb16Image::from_raw(w, h, out).expect("buffer matches the dimensions"))
}
