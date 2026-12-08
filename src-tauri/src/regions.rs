//! Several photos on one scan: finding the prints on the scanner bed and cutting
//! each one out as a photo of its own.
//!
//! Regions are measured in units of the scan's width (see `models::Region`), so
//! the editor, the detection on a small copy and the cut at full size all speak
//! about the same rectangles.

use anyhow::{bail, Result};
use image::{imageops, GrayImage, ImageBuffer, Luma, Rgb, RgbImage};
use imageproc::distance_transform::Norm;
use imageproc::geometric_transformations::{self as warp, Border, Interpolation, Projection};
use imageproc::region_labelling::{connected_components, Connectivity};

use crate::models::{Found, PartCut, Region};
use crate::touching::{self, Lump, Sheet};

/// The longer side of the copy that detection works on: small enough to be quick
/// and to melt dust and film grain away, big enough to keep a gap between prints.
const WORK_SIDE: u32 = 900;
/// How far a pixel's colour may stray from the bed's before it counts as photo.
const TOLERANCE: i32 = 28;
/// Anything smaller than this share of the scan is dust, not a photo.
const MIN_AREA: f64 = 0.012;
/// A photo is only confidently one when it is at least this big, …
const SURE_AREA: f64 = 0.03;
/// … fills this much of the rectangle around it, …
const SURE_FILL: f64 = 0.9;
/// … and is no longer than this many times its width.
const SURE_ASPECT: f64 = 4.0;
/// Longer and thinner than this is a strip of something, not a photo.
const MAX_ASPECT: f64 = 6.0;
/// A lump that is not a rectangle is opened this share of its short side to find a neck, …
const NECK: f64 = 0.06;
/// … and what comes out of it has to fill this much of its rectangle.
const NECK_FILL: f64 = 0.85;
/// The most photos taken from one scan.
pub const MAX_PARTS: usize = 24;
/// How much of the scanner bed is kept around a photo, as a share of its short side.
const MARGIN: f64 = 0.03;
/// Below this, in units of the scan's width, a margin is not worth cutting.
const MIN_MARGIN: f64 = 0.0008;

/// The most the editor and the cut accept, checked against the scan's `height`
/// in units of its width.
pub fn check(region: &Region, height: f64) -> Result<()> {
    let finite = [region.x, region.y, region.w, region.h, region.angle]
        .iter()
        .all(|v| v.is_finite());
    if !finite || region.w <= 0.0 || region.h <= 0.0 || region.angle.abs() > 45.0 {
        bail!("That area of the scan is not valid");
    }
    if !(0.0..=1.0).contains(&region.x) || !(0.0..=height).contains(&region.y) {
        bail!("A photo lies outside the scan");
    }
    Ok(())
}

// ─── Finding the prints ───────────────────────────────────────────────────────

/// The prints lying on the scanner bed, in reading order. Nothing is found when
/// the scan has no bed to tell them from: a white or a black one, seen along the
/// edges of the scan.
pub fn detect(img: &RgbImage) -> Vec<Found> {
    let (w, h) = img.dimensions();
    if w < 32 || h < 32 {
        return Vec::new();
    }
    let scale = (WORK_SIDE as f64 / w.max(h) as f64).min(1.0);
    let (nw, nh) = (
        ((w as f64 * scale).round() as u32).max(1),
        ((h as f64 * scale).round() as u32).max(1),
    );
    let small = if scale < 1.0 {
        imageops::thumbnail(img, nw, nh)
    } else {
        img.clone()
    };
    let Some(bed) = bed_colour(&small) else {
        return Vec::new();
    };

    let mut mask = GrayImage::new(nw, nh);
    for (x, y, p) in small.enumerate_pixels() {
        let far = (0..3).any(|c| (p[c] as i32 - bed[c]).abs() > TOLERANCE);
        if far {
            mask.put_pixel(x, y, Luma([255]));
        }
    }
    // Open drops what is only dust; then holes in a photo (a bright sky) are
    // filled, so it is one solid shape.
    let mask = imageproc::morphology::open(&mask, Norm::LInf, 1);
    let mask = fill_enclosed(&mask);

    let total = (nw * nh) as f64;
    let reach = (nw.min(nh) / 150).max(2);
    let blobs = separate(&mask, reach, (MIN_AREA * total) as u32);
    let sheet = Sheet {
        min_side: 0.04 * nw.min(nh) as f32,
        min_area: (MIN_AREA * total) as usize,
    };
    let back = (w as f64 / nw as f64, h as f64 / nh as f64);
    let mut found: Vec<Found> = Vec::new();
    for (labels, label, _) in blobs {
        let Some(lump) = Lump::new(pixels_of(&labels, label)) else {
            continue;
        };
        for lump in necks(lump, total) {
            // Prints found by a step in the outline are only offered: a photo
            // with a part as light as the bed can show that too, and the batch
            // acts unasked.
            let pieces = touching::split(lump, &sheet);
            let sure = pieces.len() == 1;
            found.extend(
                pieces
                    .iter()
                    .filter_map(|p| found_of(p, sure, (nw, nh), w, back)),
            );
        }
    }
    found.sort_by(|a, b| {
        b.region
            .w
            .max(b.region.h)
            .total_cmp(&a.region.w.max(a.region.h))
    });
    found.truncate(MAX_PARTS);
    reading_order(&mut found);
    found
}

/// The colour of the scanner bed, read from a frame along the edges of the scan:
/// the colour most of that frame has, if it is white or black enough to be a bed
/// and most of the frame is that colour. A print lying against an edge does not
/// change that, a photo covering the whole edge does.
fn bed_colour(img: &RgbImage) -> Option<[i32; 3]> {
    let (w, h) = img.dimensions();
    let band = (w.min(h) / 40).max(3);
    let luma = |p: &Rgb<u8>| (299 * p[0] as u32 + 587 * p[1] as u32 + 114 * p[2] as u32) / 1000;
    let mut hist = [0u32; 256];
    let mut frame: Vec<(u32, [u8; 3])> = Vec::new();
    for (x, y, p) in img.enumerate_pixels() {
        if x < band || y < band || x >= w - band || y >= h - band {
            let l = luma(p);
            hist[l as usize] += 1;
            frame.push((l, p.0));
        }
    }
    // The 25 grey levels that hold most of the frame.
    const REACH: usize = 12;
    let at = |i: usize| {
        hist[i.saturating_sub(REACH)..=(i + REACH).min(255)]
            .iter()
            .sum::<u32>()
    };
    let peak = (0..256).max_by_key(|&i| at(i))?;
    if (at(peak) as f64) < 0.45 * frame.len() as f64 || (85..170).contains(&peak) {
        return None;
    }
    let near: Vec<&[u8; 3]> = frame
        .iter()
        .filter(|(l, _)| l.abs_diff(peak as u32) as usize <= REACH)
        .map(|(_, c)| c)
        .collect();
    let mean = |c: usize| near.iter().map(|p| p[c] as i64).sum::<i64>() / near.len() as i64;
    Some([mean(0) as i32, mean(1) as i32, mean(2) as i32])
}

/// Fill the holes inside a shape: bed-coloured patches that are walled in by a
/// single piece of photo. A gap between several prints is walled in by several.
fn fill_enclosed(mask: &GrayImage) -> GrayImage {
    let (w, h) = mask.dimensions();
    let photo = connected_components(mask, Connectivity::Eight, Luma([0u8]));
    let mut inverse = mask.clone();
    inverse.pixels_mut().for_each(|p| p[0] = 255 - p[0]);
    let bed = connected_components(&inverse, Connectivity::Four, Luma([0u8]));
    let count = bed.pixels().map(|p| p[0]).max().unwrap_or(0) as usize + 1;

    const MANY: u32 = u32::MAX;
    let mut open_edge = vec![false; count];
    let mut walled_by = vec![0u32; count];
    for (x, y, p) in bed.enumerate_pixels() {
        let l = p[0] as usize;
        if l == 0 {
            continue;
        }
        if x == 0 || y == 0 || x == w - 1 || y == h - 1 {
            open_edge[l] = true;
        }
        for (dx, dy) in [(-1i32, 0i32), (1, 0), (0, -1), (0, 1)] {
            let (nx, ny) = (x as i32 + dx, y as i32 + dy);
            if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                continue;
            }
            let wall = photo.get_pixel(nx as u32, ny as u32)[0];
            if wall != 0 {
                walled_by[l] = match walled_by[l] {
                    0 => wall,
                    seen if seen == wall => seen,
                    _ => MANY,
                };
            }
        }
    }
    let mut out = mask.clone();
    for (x, y, p) in bed.enumerate_pixels() {
        let l = p[0] as usize;
        if l != 0 && !open_edge[l] && walled_by[l] != 0 && walled_by[l] != MANY {
            out.put_pixel(x, y, Luma([255]));
        }
    }
    out
}

type Labels = ImageBuffer<Luma<u32>, Vec<u32>>;

/// The shapes of a mask as separately labelled pieces: `(labels, label, area)`
/// for each piece of at least `least` pixels. Prints joined by something thin (a
/// hair, a bit of tape) are told apart: what is thinner than `2 * reach` is opened
/// away, and what remains grows back into the mask, each piece only up to where
/// the next begins.
fn separate(mask: &GrayImage, reach: u32, least: u32) -> Vec<(Labels, u32, u32)> {
    let (w, h) = mask.dimensions();
    let seeds = connected_components(
        &imageproc::morphology::open(mask, Norm::LInf, reach as u8),
        Connectivity::Eight,
        Luma([0u8]),
    );
    let mut grown: Labels = seeds;
    let (wu, hu) = (w as usize, h as usize);
    for _ in 0..=reach {
        let before = grown.clone();
        for y in 0..hu {
            for x in 0..wu {
                if mask.get_pixel(x as u32, y as u32)[0] == 0
                    || before.get_pixel(x as u32, y as u32)[0] != 0
                {
                    continue;
                }
                'near: for dy in -1i32..=1 {
                    for dx in -1i32..=1 {
                        let (nx, ny) = (x as i32 + dx, y as i32 + dy);
                        if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                            continue;
                        }
                        let label = before.get_pixel(nx as u32, ny as u32)[0];
                        if label != 0 {
                            grown.put_pixel(x as u32, y as u32, Luma([label]));
                            break 'near;
                        }
                    }
                }
            }
        }
    }
    let top = grown.pixels().map(|p| p[0]).max().unwrap_or(0) as usize;
    let mut areas = vec![0u32; top + 1];
    grown.pixels().for_each(|p| areas[p[0] as usize] += 1);
    (1..=top as u32)
        .filter(|&l| areas[l as usize] >= least)
        .map(|l| (grown.clone(), l, areas[l as usize]))
        .collect()
}

/// The pixels of one label of a labelled mask.
fn pixels_of(labels: &Labels, label: u32) -> Vec<(i32, i32)> {
    labels
        .enumerate_pixels()
        .filter(|(_, _, p)| p[0] == label)
        .map(|(x, y, _)| (x as i32, y as i32))
        .collect()
}

/// A lump that is not shaped like a print, taken apart where it is narrow:
/// prints that meet along a short stretch only, such as two turned a little that
/// touch at a corner. `separate` opens away what is thinner than a few pixels;
/// this opens further, in proportion to the lump. Rectangles are left alone.
fn necks(lump: Lump, total: f64) -> Vec<Lump> {
    if lump.fill() as f64 >= SURE_FILL {
        return vec![lump];
    }
    let short = lump.tilt.width.min(lump.tilt.height) + 1.0;
    let reach = ((short * NECK as f32).round() as u32).clamp(3, 30);
    let pad = reach as i32 + 2;
    let (x0, y0) = (
        lump.pixels.iter().map(|p| p.0).min().unwrap_or(0) - pad,
        lump.pixels.iter().map(|p| p.1).min().unwrap_or(0) - pad,
    );
    let (x1, y1) = (
        lump.pixels.iter().map(|p| p.0).max().unwrap_or(0) + pad,
        lump.pixels.iter().map(|p| p.1).max().unwrap_or(0) + pad,
    );
    let mut mask = GrayImage::new((x1 - x0 + 1) as u32, (y1 - y0 + 1) as u32);
    for &(x, y) in &lump.pixels {
        mask.put_pixel((x - x0) as u32, (y - y0) as u32, Luma([255]));
    }
    let parts = separate(&mask, reach, (MIN_AREA * total) as u32);
    if parts.len() < 2 {
        return vec![lump];
    }
    let pieces: Vec<Lump> = parts
        .iter()
        .filter_map(|(labels, label, _)| {
            let pixels = pixels_of(labels, *label)
                .into_iter()
                .map(|(x, y)| (x + x0, y + y0))
                .collect();
            Lump::new(pixels)
        })
        .collect();
    // What comes out has to be more like prints than what went in.
    if pieces.len() < 2 || pieces.iter().any(|p| (p.fill() as f64) < NECK_FILL) {
        return vec![lump];
    }
    pieces
}

/// A print from a lump, in the scan's units: `back` is how many pixels of the
/// scan one pixel of the working copy stands for, `w` the scan's width. `sure`
/// is whether nothing but the lump's own shape speaks for it.
fn found_of(lump: &Lump, sure: bool, work: (u32, u32), w: u32, back: (f64, f64)) -> Option<Found> {
    let (nw, nh) = work;
    let t = &lump.tilt;
    // The corners are pixel centres, so the print is a pixel wider and taller.
    let (rw, rh) = (t.width as f64 + 1.0, t.height as f64 + 1.0);
    let (long, short) = (rw.max(rh), rw.min(rh));
    let area = lump.pixels.len() as f64;
    let share = area / (nw * nh) as f64;
    if share < MIN_AREA || long / short > MAX_ASPECT || short < 0.04 * nw.min(nh) as f64 {
        return None;
    }
    let fill = area / (rw * rh);
    Some(Found {
        region: Region {
            x: (t.center.0 as f64 + 0.5) * back.0 / w as f64,
            y: (t.center.1 as f64 + 0.5) * back.1 / w as f64,
            w: rw * back.0 / w as f64,
            h: rh * back.0 / w as f64,
            angle: t.degrees as f64,
        },
        confident: sure && share >= SURE_AREA && fill >= SURE_FILL && long / short <= SURE_ASPECT,
    })
}

/// Left to right along rows, rows from top to bottom: the order people read a
/// sheet of photos in. Photos whose middles are less than a third of the shorter
/// one's height apart share a row.
fn reading_order(found: &mut [Found]) {
    found.sort_by(|a, b| a.region.y.total_cmp(&b.region.y));
    let mut rows: Vec<Vec<Found>> = Vec::new();
    for f in found.iter() {
        let same_row = |row: &Vec<Found>| {
            let first = &row[0].region;
            (f.region.y - first.y).abs()
                < first.h.min(f.region.h).min(first.w.min(f.region.w)) / 3.0
        };
        match rows.last_mut().filter(|row| same_row(row)) {
            Some(row) => row.push(*f),
            None => rows.push(vec![*f]),
        }
    }
    let ordered = rows.into_iter().flat_map(|mut row| {
        row.sort_by(|a, b| a.region.x.total_cmp(&b.region.x));
        row
    });
    for (slot, f) in found.iter_mut().zip(ordered) {
        *slot = f;
    }
}

// ─── Cutting them out ─────────────────────────────────────────────────────────

/// `region` shrunk about its middle until its corners are on the scan, which is
/// 1 wide and `height` tall. `None` when its middle is not on the scan.
pub fn fit_to_scan(region: Region, height: f64) -> Option<Region> {
    let (sin, cos) = region.angle.to_radians().sin_cos();
    let (hw, hh) = (region.w / 2.0, region.h / 2.0);
    let (reach_x, reach_y) = (
        cos.abs() * hw + sin.abs() * hh,
        sin.abs() * hw + cos.abs() * hh,
    );
    let room_x = region.x.min(1.0 - region.x);
    let room_y = region.y.min(height - region.y);
    if room_x < 0.0 || room_y < 0.0 {
        return None;
    }
    let scale = (room_x / reach_x).min(room_y / reach_y).min(1.0);
    (scale > 0.0).then_some(Region {
        w: region.w * scale,
        h: region.h * scale,
        ..region
    })
}

/// What to cut for each photo: the regions fitted to the scan, each with a little
/// of the bed around it, so that Crop borders still has an edge to find. The
/// margin is a share of the photo's short side, and never more than half the
/// way to the nearest other photo, so no neighbour comes into the picture.
pub fn plan(regions: &[Region], height: f64) -> Result<Vec<PartCut>> {
    let mut fitted = Vec::with_capacity(regions.len());
    for r in regions {
        check(r, height)?;
        match fit_to_scan(*r, height) {
            Some(f) => fitted.push(f),
            None => bail!("A photo lies outside the scan"),
        }
    }
    Ok(fitted
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let gap = fitted
                .iter()
                .enumerate()
                .filter(|&(j, _)| j != i)
                .map(|(_, o)| distance(r, o))
                .fold(f64::INFINITY, f64::min);
            let margin = (MARGIN * r.w.min(r.h)).min(gap / 2.0);
            PartCut {
                region: *r,
                margin: if margin < MIN_MARGIN { 0.0 } else { margin },
            }
        })
        .collect())
}

fn corners(r: &Region) -> [(f64, f64); 4] {
    let (sin, cos) = r.angle.to_radians().sin_cos();
    let (ex, ey) = ((cos, sin), (-sin, cos));
    let at = |a: f64, b: f64| {
        (
            r.x + a * r.w / 2.0 * ex.0 + b * r.h / 2.0 * ey.0,
            r.y + a * r.w / 2.0 * ex.1 + b * r.h / 2.0 * ey.1,
        )
    };
    [at(-1.0, -1.0), at(1.0, -1.0), at(1.0, 1.0), at(-1.0, 1.0)]
}

/// How far apart two rectangles are; 0 when they touch or overlap.
fn distance(a: &Region, b: &Region) -> f64 {
    let (pa, pb) = (corners(a), corners(b));
    // Two convex shapes overlap unless some edge direction of either tells them apart.
    let apart = [a, b].iter().any(|r| {
        let (sin, cos) = r.angle.to_radians().sin_cos();
        [(cos, sin), (-sin, cos)].iter().any(|&(nx, ny)| {
            let span = |p: &[(f64, f64); 4]| {
                p.iter()
                    .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), q| {
                        let d = q.0 * nx + q.1 * ny;
                        (lo.min(d), hi.max(d))
                    })
            };
            let (sa, sb) = (span(&pa), span(&pb));
            sa.1 < sb.0 || sb.1 < sa.0
        })
    });
    if !apart {
        return 0.0;
    }
    let to_segment = |p: (f64, f64), s: (f64, f64), e: (f64, f64)| {
        let (dx, dy) = (e.0 - s.0, e.1 - s.1);
        let t = (((p.0 - s.0) * dx + (p.1 - s.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        (p.0 - s.0 - t * dx).hypot(p.1 - s.1 - t * dy)
    };
    let mut best = f64::INFINITY;
    for (from, to) in [(&pa, &pb), (&pb, &pa)] {
        for &p in from {
            for i in 0..4 {
                best = best.min(to_segment(p, to[i], to[(i + 1) % 4]));
            }
        }
    }
    best
}

/// Cut one photo, with its margin, out of the scan, upright: a straight cut when
/// it lies square on the scan, otherwise turned about its middle and resampled
/// once, straight from the scan's pixels. Where the margin reaches past the edge
/// of the scan the edge pixels continue.
pub fn cut(img: &RgbImage, part: &PartCut) -> Result<RgbImage> {
    let (w, h) = (img.width() as f64, img.height() as f64);
    check(&part.region, h / w)?;
    if !part.margin.is_finite() || part.margin < 0.0 {
        bail!("That area of the scan is not valid");
    }
    let r = part.region;
    let (cx, cy) = (r.x * w, r.y * w);
    let (pw, ph) = ((r.w + 2.0 * part.margin) * w, (r.h + 2.0 * part.margin) * w);
    let (ow, oh) = (pw.round(), ph.round());
    if ow < 4.0 || oh < 4.0 {
        bail!("That photo is too small");
    }
    if r.angle.abs() < 0.02 {
        let x0 = (cx - pw / 2.0).round().clamp(0.0, w - 1.0);
        let y0 = (cy - ph / 2.0).round().clamp(0.0, h - 1.0);
        let x1 = (x0 + ow).min(w);
        let y1 = (y0 + oh).min(h);
        return Ok(imageops::crop_imm(
            img,
            x0 as u32,
            y0 as u32,
            (x1 - x0) as u32,
            (y1 - y0) as u32,
        )
        .to_image());
    }
    // Pixel `i` sits at coordinate `i` here, so the middle of a cut-out `n` wide
    // is `(n - 1) / 2`, and the scan's point `c` (in edges) is pixel `c - 0.5`.
    let turn = Projection::translate((ow as f32 - 1.0) / 2.0, (oh as f32 - 1.0) / 2.0)
        * Projection::rotate(-(r.angle.to_radians() as f32))
        * Projection::translate(-(cx as f32 - 0.5), -(cy as f32 - 0.5));
    let mut out = RgbImage::new(ow as u32, oh as u32);
    warp::warp_into(
        img,
        turn,
        Interpolation::Bicubic,
        Border::Replicate,
        &mut out,
    );
    Ok(out)
}

#[cfg(test)]
pub(crate) mod fixtures {
    use image::{Rgb, RgbImage};
    use std::path::Path;
    use std::sync::OnceLock;

    /// A bit of deterministic noise in −1.0..1.0.
    fn noise(x: i64, y: i64, seed: i64) -> f64 {
        let mut n = (x.wrapping_mul(73856093)
            ^ y.wrapping_mul(19349663)
            ^ seed.wrapping_mul(83492791)) as u64;
        n ^= n >> 13;
        n = n.wrapping_mul(0x5bd1e995);
        n ^= n >> 15;
        (n % 2000) as f64 / 1000.0 - 1.0
    }

    /// A print as `(middle x, middle y, width, height, degrees clockwise)`, in pixels.
    pub(crate) type Print = (f64, f64, f64, f64, f64);

    fn texture(u: f64, v: f64, i: usize, dark_bed: bool) -> [f64; 3] {
        let base = if dark_bed { 150.0 } else { 105.0 };
        let wave = (u / 29.0 + i as f64).sin() * 38.0 + (v / 41.0).cos() * 30.0;
        [
            base + wave + 25.0 * (i as f64 * 1.7).sin(),
            base + 0.8 * wave,
            base - 0.6 * wave + 20.0 * (i as f64).cos(),
        ]
    }

    /// A scan of `prints` on a bed of `bed`, with the grain, shading and JPEG
    /// that a real one has.
    pub(crate) fn sheet(w: u32, h: u32, bed: u8, prints: &[Print]) -> RgbImage {
        let dark_bed = bed < 128;
        let img = RgbImage::from_fn(w, h, |x, y| {
            let (xf, yf) = (x as f64, y as f64);
            let hit = prints
                .iter()
                .enumerate()
                .find_map(|(i, &(cx, cy, pw, ph, deg))| {
                    let (sin, cos) = deg.to_radians().sin_cos();
                    let (dx, dy) = (xf - cx, yf - cy);
                    let (u, v) = (cos * dx + sin * dy, -sin * dx + cos * dy);
                    (u.abs() <= pw / 2.0 && v.abs() <= ph / 2.0).then_some((u, v, i))
                });
            let grain = noise(x as i64, y as i64, 7) * 5.0;
            let rgb = match hit {
                Some((u, v, i)) => texture(u, v, i, dark_bed),
                None => {
                    // The lid is a little darker towards the corners.
                    let shade =
                        ((xf / w as f64 - 0.5).powi(2) + (yf / h as f64 - 0.5).powi(2)) * 14.0;
                    let b = if dark_bed {
                        bed as f64 + shade * 0.5
                    } else {
                        bed as f64 - shade
                    };
                    [b, b, b - 2.0]
                }
            };
            Rgb(rgb.map(|c| (c + grain).clamp(0.0, 255.0) as u8))
        });
        let bytes = crate::imaging::encode_jpeg(&img).unwrap();
        image::load_from_memory(&bytes).unwrap().to_rgb8()
    }

    /// What is in a print.
    #[derive(Clone, Copy)]
    pub(crate) enum Look {
        /// Soft colour waves, a different set for every print.
        Waves,
        /// Sky over land, the horizon this share of the way down.
        Horizon(f64),
        /// A pale wall with a darker door in the right 45%.
        Door,
        /// Two wall tones that meet in a vertical line, a third of the way in.
        Corner,
        /// A pale sky with a thin dark pole across it, this share of the way in.
        Pole(f64),
        /// Venetian blinds: thin dark lines down the picture, evenly spaced.
        Blinds,
        /// A real photograph, from `docs/assets`, stretched over the print.
        Sample(&'static str),
        /// The same, with its black and white points stretched as a conversion
        /// of a negative would leave it (see `negative::testing::photo`).
        Levelled(&'static str),
    }

    /// One print on a sheet: where it lies, what it shows, and how its paper looks.
    #[derive(Clone, Copy)]
    pub(crate) struct Spec {
        pub(crate) at: Print,
        pub(crate) look: Look,
        /// A white paper border this many pixels wide around the picture.
        pub(crate) border: f64,
        /// The edge of the paper is a little darker than the picture, this many pixels wide.
        pub(crate) rim: f64,
    }

    pub(crate) fn spec(at: Print) -> Spec {
        Spec {
            at,
            look: Look::Waves,
            border: 0.0,
            rim: 0.0,
        }
    }

    fn picture(u: f64, v: f64, pw: f64, ph: f64, look: Look, i: usize, dark_bed: bool) -> [f64; 3] {
        let (fu, fv) = (u / pw + 0.5, v / ph + 0.5);
        match look {
            Look::Waves => texture(u, v, i, dark_bed),
            Look::Horizon(at) => {
                let t = ((fv - at) * ph / 2.5).clamp(-1.0, 1.0) * 0.5 + 0.5;
                let sky = [205.0 + 30.0 * (1.0 - fv), 220.0 + 15.0 * (1.0 - fv), 245.0];
                let land = [
                    70.0 + 20.0 * (u / 23.0).sin(),
                    85.0 + 18.0 * (v / 17.0).cos(),
                    55.0,
                ];
                [0, 1, 2].map(|c| sky[c] * (1.0 - t) + land[c] * t)
            }
            Look::Door => {
                let t = ((fu - 0.55) * pw / 2.5).clamp(-1.0, 1.0) * 0.5 + 0.5;
                let wall = [196.0 + 8.0 * (v / 31.0).sin(), 188.0, 170.0];
                let door = [58.0, 44.0 + 6.0 * (v / 19.0).cos(), 36.0];
                [0, 1, 2].map(|c| wall[c] * (1.0 - t) + door[c] * t)
            }
            Look::Pole(at) => {
                let near = (u - (at - 0.5) * pw).abs();
                let sky = [196.0 + 20.0 * (1.0 - fv), 214.0 + 12.0 * (1.0 - fv), 238.0];
                let k = if near < 1.6 { 0.35 } else { 1.0 };
                sky.map(|c| c * k)
            }
            Look::Blinds => {
                let near = (u.rem_euclid(18.0) - 9.0).abs();
                let base = [150.0 + 10.0 * (v / 37.0).sin(), 140.0, 120.0];
                base.map(|c| if near < 1.5 { c * 0.4 } else { c })
            }
            Look::Corner => {
                let t = ((fu - 0.33) * pw / 2.5).clamp(-1.0, 1.0) * 0.5 + 0.5;
                let lit = [176.0 + 6.0 * (v / 27.0).sin(), 160.0, 138.0];
                let shade = [118.0, 108.0 + 5.0 * (v / 21.0).cos(), 96.0];
                [0, 1, 2].map(|c| lit[c] * (1.0 - t) + shade[c] * t)
            }
            Look::Sample(name) => lookup(asset(name), fu, fv),
            Look::Levelled(name) => lookup(levelled(name), fu, fv),
        }
    }

    fn lookup(img: &RgbImage, fu: f64, fv: f64) -> [f64; 3] {
        let (w, h) = (img.width() as usize, img.height() as usize);
        let (x, y) = (
            (fu * w as f64 - 0.5).clamp(0.0, (w - 1) as f64),
            (fv * h as f64 - 0.5).clamp(0.0, (h - 1) as f64),
        );
        let (x0, y0) = (x as usize, y as usize);
        let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
        let (tx, ty) = (x - x0 as f64, y - y0 as f64);
        let at = |x: usize, y: usize| img.get_pixel(x as u32, y as u32).0;
        let (a, b, c, d) = (at(x0, y0), at(x1, y0), at(x0, y1), at(x1, y1));
        [0, 1, 2].map(|k| {
            let top = a[k] as f64 * (1.0 - tx) + b[k] as f64 * tx;
            let bottom = c[k] as f64 * (1.0 - tx) + d[k] as f64 * tx;
            top * (1.0 - ty) + bottom * ty
        })
    }

    /// The photographs of `docs/assets` that scenes are made of, read once.
    const ASSETS: [&str; 6] = [
        "after-1.webp",
        "after-2.webp",
        "after-3.webp",
        "before-1.webp",
        "before-2.webp",
        "before-3.webp",
    ];

    pub(crate) fn asset(name: &str) -> &'static RgbImage {
        static READ: OnceLock<Vec<RgbImage>> = OnceLock::new();
        let read = READ.get_or_init(|| {
            ASSETS
                .iter()
                .map(|name| {
                    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("../docs/assets")
                        .join(name);
                    crate::imaging::open_rgb(&path).unwrap()
                })
                .collect()
        });
        &read[ASSETS.iter().position(|a| *a == name).unwrap()]
    }

    fn levelled(name: &str) -> &'static RgbImage {
        static READ: OnceLock<Vec<RgbImage>> = OnceLock::new();
        let read = READ.get_or_init(|| {
            ASSETS[..3]
                .iter()
                .map(|name| crate::negative::testing::photo(name))
                .collect()
        });
        &read[ASSETS.iter().position(|a| *a == name).unwrap()]
    }

    /// Like `sheet`, with prints that can show other things, have a white
    /// border and a darker rim.
    pub(crate) fn sheet_of(w: u32, h: u32, bed: u8, prints: &[Spec]) -> RgbImage {
        let dark_bed = bed < 128;
        let img = RgbImage::from_fn(w, h, |x, y| {
            let (xf, yf) = (x as f64, y as f64);
            let hit = prints.iter().enumerate().find_map(|(i, s)| {
                let (cx, cy, pw, ph, deg) = s.at;
                let (sin, cos) = deg.to_radians().sin_cos();
                let (dx, dy) = (xf - cx, yf - cy);
                let (u, v) = (cos * dx + sin * dy, -sin * dx + cos * dy);
                (u.abs() <= pw / 2.0 && v.abs() <= ph / 2.0).then_some((u, v, i))
            });
            let grain = noise(x as i64, y as i64, 7) * 5.0;
            let rgb = match hit {
                Some((u, v, i)) => {
                    let s = &prints[i];
                    let (pw, ph) = (s.at.2, s.at.3);
                    let edge = (pw / 2.0 - u.abs()).min(ph / 2.0 - v.abs());
                    if edge < s.border {
                        [244.0, 243.0, 238.0]
                    } else {
                        let (iw, ih) = (pw - 2.0 * s.border, ph - 2.0 * s.border);
                        let mut c = picture(u, v, iw, ih, s.look, i, dark_bed);
                        let inside = edge - s.border;
                        if s.rim > 0.0 && edge < s.rim + s.border {
                            let k = 0.55 + 0.45 * (inside / s.rim).clamp(0.0, 1.0);
                            c = c.map(|v| v * k);
                        }
                        c
                    }
                }
                None => {
                    let shade =
                        ((xf / w as f64 - 0.5).powi(2) + (yf / h as f64 - 0.5).powi(2)) * 14.0;
                    let b = if dark_bed {
                        bed as f64 + shade * 0.5
                    } else {
                        bed as f64 - shade
                    };
                    [b, b, b - 2.0]
                }
            };
            Rgb(rgb.map(|c| (c + grain).clamp(0.0, 255.0) as u8))
        });
        let bytes = crate::imaging::encode_jpeg(&img).unwrap();
        image::load_from_memory(&bytes).unwrap().to_rgb8()
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    fn found(img: &RgbImage) -> Vec<Found> {
        detect(img)
    }

    /// The region of a print in the scan's units.
    fn expect(w: u32, p: Print) -> Region {
        let w = w as f64;
        Region {
            x: p.0 / w,
            y: p.1 / w,
            w: p.2 / w,
            h: p.3 / w,
            angle: p.4,
        }
    }

    /// `want` against what was found, in any order: middles within 1% of the
    /// scan's width, sides within 2%, turns within 1.5°.
    fn assert_found(got: &[Found], width: u32, want: &[Print]) {
        assert_regions(got, width, want, true);
    }

    /// The same, with every one of them sure or none.
    fn assert_regions(got: &[Found], width: u32, want: &[Print], sure: bool) {
        assert_eq!(got.len(), want.len(), "{got:#?}");
        for p in want {
            let r = expect(width, *p);
            let best = got
                .iter()
                .min_by(|a, b| {
                    let d = |f: &Found| (f.region.x - r.x).hypot(f.region.y - r.y);
                    d(a).total_cmp(&d(b))
                })
                .unwrap();
            let g = best.region;
            assert!(
                (g.x - r.x).abs() < 0.01 && (g.y - r.y).abs() < 0.01,
                "middle of {p:?}: {g:?}"
            );
            assert!(
                (g.w - r.w).abs() < 0.02 && (g.h - r.h).abs() < 0.02,
                "size of {p:?}: {g:?}"
            );
            assert!((g.angle - r.angle).abs() < 1.5, "turn of {p:?}: {g:?}");
            assert_eq!(best.confident, sure, "{p:?}: {g:?}");
        }
    }

    const THREE: [Print; 3] = [
        (420.0, 380.0, 520.0, 360.0, 4.0),
        (1130.0, 420.0, 380.0, 540.0, -6.5),
        (700.0, 1010.0, 600.0, 400.0, 1.5),
    ];

    #[test]
    fn three_tilted_prints_on_a_white_bed() {
        let img = sheet(1500, 1400, 250, &THREE);
        assert_found(&found(&img), 1500, &THREE);
    }

    #[test]
    fn three_tilted_prints_on_a_black_bed() {
        let img = sheet(1500, 1400, 6, &THREE);
        assert_found(&found(&img), 1500, &THREE);
    }

    #[test]
    fn photos_come_in_reading_order() {
        let img = sheet(1500, 1400, 250, &THREE);
        let got = found(&img);
        let middles: Vec<(i32, i32)> = got
            .iter()
            .map(|f| {
                (
                    (f.region.x * 1500.0) as i32 / 100,
                    (f.region.y * 1500.0) as i32 / 100,
                )
            })
            .collect();
        // The two photos up top, left then right, then the one below.
        assert_eq!(middles, [(4, 3), (11, 4), (7, 10)]);
    }

    #[test]
    fn one_print_is_one_region() {
        let one = [(750.0, 560.0, 900.0, 640.0, 3.0)];
        for bed in [250, 8] {
            let img = sheet(1500, 1200, bed, &one);
            assert_found(&found(&img), 1500, &one);
        }
    }

    #[test]
    fn prints_against_the_edge_of_the_scan_are_found() {
        // One flush with the top and left edges, one cut off by the right edge.
        let prints = [
            (330.0, 250.0, 660.0, 500.0, 0.0),
            (1260.0, 800.0, 520.0, 380.0, 0.0),
            (500.0, 1000.0, 500.0, 360.0, -3.0),
        ];
        let img = sheet(1500, 1300, 250, &prints);
        let got = found(&img);
        assert_eq!(got.len(), 3, "{got:#?}");
        assert!(got.iter().all(|f| f.confident), "{got:#?}");
        let first = got[0].region;
        assert!(first.x - first.w / 2.0 < 0.01, "{first:?}");
        assert!(first.y - first.h / 2.0 < 0.01, "{first:?}");
        // The one at the right edge is cut off by it, and still ends there.
        let cut_off = got.iter().find(|f| f.region.x > 0.7).unwrap().region;
        assert!(cut_off.x + cut_off.w / 2.0 > 0.99, "{cut_off:?}");
    }

    #[test]
    fn a_small_gap_keeps_two_prints_two() {
        // 18 px of bed between them on a 1500 px scan: about 1% of its width.
        let prints = [
            (420.0, 400.0, 600.0, 440.0, 0.0),
            (1038.0, 400.0, 600.0, 440.0, 0.0),
        ];
        let img = sheet(1500, 900, 250, &prints);
        assert_found(&found(&img), 1500, &prints);
    }

    #[test]
    fn dust_and_specks_are_not_photos() {
        let mut img = sheet(1500, 1100, 250, &[(700.0, 500.0, 760.0, 540.0, 2.0)]);
        // Specks, a hair and a bit of fluff on the bed, as dark as a print.
        for &(sx, sy, r) in &[
            (60u32, 70u32, 5u32),
            (1400, 90, 8),
            (1450, 1000, 12),
            (200, 1020, 3),
        ] {
            for y in sy.saturating_sub(r)..(sy + r).min(1100) {
                for x in sx.saturating_sub(r)..(sx + r).min(1500) {
                    img.put_pixel(x, y, Rgb([30, 30, 28]));
                }
            }
        }
        for x in 1000..1300 {
            img.put_pixel(x, 1040, Rgb([40, 40, 40]));
        }
        let got = found(&img);
        assert_eq!(got.len(), 1, "{got:#?}");
        assert_found(&got, 1500, &[(700.0, 500.0, 760.0, 540.0, 2.0)]);
    }

    #[test]
    fn a_bare_bed_has_no_photos() {
        for bed in [250, 8] {
            assert!(found(&sheet(1200, 900, bed, &[])).is_empty());
        }
        // Just specks.
        let mut img = sheet(1200, 900, 250, &[]);
        for y in 400..420 {
            for x in 600..620 {
                img.put_pixel(x, y, Rgb([20, 20, 20]));
            }
        }
        assert!(found(&img).is_empty());
    }

    #[test]
    fn a_photo_over_the_whole_scan_has_no_bed_to_find() {
        let img = sheet(1200, 900, 250, &[(600.0, 450.0, 1300.0, 1000.0, 0.0)]);
        assert!(found(&img).is_empty());
    }

    #[test]
    fn a_hair_between_two_prints_does_not_join_them() {
        let prints = [
            (420.0, 400.0, 560.0, 440.0, 0.0),
            (1080.0, 400.0, 560.0, 440.0, 0.0),
        ];
        let mut img = sheet(1500, 900, 250, &prints);
        // A dark hair across the gap, three pixels thick.
        for x in 690..810 {
            for y in 420..423 {
                img.put_pixel(x, y, Rgb([35, 35, 35]));
            }
        }
        assert_found(&found(&img), 1500, &prints);
    }

    #[test]
    fn a_bright_sky_does_not_make_a_hole_in_a_photo() {
        let print = (750.0, 450.0, 900.0, 600.0, 2.0);
        let mut img = sheet(1500, 900, 250, &[print]);
        // Most of the top of the photo is as light as the bed.
        for y in 170..330 {
            for x in 400..1100 {
                img.put_pixel(x, y, Rgb([246, 247, 245]));
            }
        }
        assert_found(&found(&img), 1500, &[print]);
    }

    #[test]
    fn an_odd_shape_is_found_but_not_trusted() {
        // Two prints that touch at a corner look like one L-shaped lump.
        let prints = [
            (420.0, 330.0, 600.0, 440.0, 0.0),
            (900.0, 700.0, 560.0, 440.0, 0.0),
        ];
        let mut img = sheet(1500, 1000, 250, &prints);
        for y in 540..560 {
            for x in 700..720 {
                img.put_pixel(x, y, Rgb([90, 90, 90]));
            }
        }
        let got = found(&img);
        assert!(!got.is_empty());
        assert!(got.iter().any(|f| !f.confident), "{got:#?}");
    }

    #[test]
    fn small_scans_work_too() {
        let prints = [
            (110.0, 100.0, 150.0, 110.0, 5.0),
            (300.0, 260.0, 160.0, 120.0, -4.0),
        ];
        let img = sheet(450, 380, 250, &prints);
        let got = found(&img);
        assert_eq!(got.len(), 2, "{got:#?}");
    }

    #[test]
    fn fitting_keeps_a_photo_on_the_scan() {
        let r = |x, y, w, h, angle| Region { x, y, w, h, angle };
        let height = 0.75;
        // On the scan already: left alone.
        let fine = r(0.5, 0.35, 0.4, 0.3, 10.0);
        assert_eq!(fit_to_scan(fine, height), Some(fine));
        // Reaching out past an edge: shrunk, about the same middle and shape.
        let out = r(0.12, 0.35, 0.4, 0.3, 0.0);
        let f = fit_to_scan(out, height).unwrap();
        assert!(
            (f.x - 0.12).abs() < 1e-9 && (f.w - 0.24).abs() < 1e-9 && (f.h - 0.18).abs() < 1e-9
        );
        // Every corner ends up on the scan, whatever the turn.
        for angle in [-45.0, -17.0, 0.0, 6.0, 33.0, 45.0] {
            let f = fit_to_scan(r(0.93, 0.02, 0.3, 0.2, angle), height).unwrap();
            for (x, y) in corners(&f) {
                assert!(
                    (-1e-9..=1.0 + 1e-9).contains(&x) && (-1e-9..=height + 1e-9).contains(&y),
                    "{angle}°: {x},{y}"
                );
            }
        }
        assert!(fit_to_scan(r(1.2, 0.3, 0.1, 0.1, 0.0), height).is_none());
    }

    #[test]
    fn a_margin_never_reaches_the_next_photo() {
        let r = |x, w| Region {
            x,
            y: 0.3,
            w,
            h: 0.4,
            angle: 0.0,
        };
        // Far apart: the margin is 3% of the short side.
        let apart = plan(&[r(0.2, 0.3), r(0.75, 0.3)], 0.8).unwrap();
        assert!((apart[0].margin - 0.03 * 0.3).abs() < 1e-9, "{apart:?}");
        // 0.01 of bed between them: no more than half of it each.
        let near = plan(&[r(0.2, 0.3), r(0.51, 0.3)], 0.8).unwrap();
        assert!(
            (near[0].margin - 0.005).abs() < 1e-9 && (near[1].margin - 0.005).abs() < 1e-9,
            "{near:?}"
        );
        // Touching or overlapping: cut as they are.
        let touching = plan(&[r(0.2, 0.3), r(0.5, 0.3)], 0.8).unwrap();
        assert_eq!((touching[0].margin, touching[1].margin), (0.0, 0.0));
        let overlapping = plan(&[r(0.2, 0.3), r(0.45, 0.3)], 0.8).unwrap();
        assert_eq!((overlapping[0].margin, overlapping[1].margin), (0.0, 0.0));
        // Turned rectangles are measured edge to edge, not by their middles.
        let a = Region {
            x: 0.25,
            y: 0.4,
            w: 0.3,
            h: 0.4,
            angle: 20.0,
        };
        let b = Region {
            x: 0.75,
            y: 0.4,
            w: 0.3,
            h: 0.4,
            angle: -20.0,
        };
        let gap = distance(&a, &b);
        assert!(gap > 0.07 && gap < 0.09, "{gap}");
        assert!((distance(&a, &b) - distance(&b, &a)).abs() < 1e-12);
    }

    #[test]
    fn regions_that_make_no_sense_are_refused() {
        let ok = Region {
            x: 0.5,
            y: 0.3,
            w: 0.4,
            h: 0.3,
            angle: 0.0,
        };
        assert!(plan(&[ok], 0.7).is_ok());
        for bad in [
            Region { w: 0.0, ..ok },
            Region { h: -0.1, ..ok },
            Region { x: f64::NAN, ..ok },
            Region { angle: 60.0, ..ok },
            Region { y: 0.9, ..ok },
            Region { x: -0.1, ..ok },
        ] {
            assert!(plan(&[bad], 0.7).is_err(), "{bad:?}");
        }
    }

    /// Four colour blocks, so a cut says which way up it came out.
    #[test]
    fn a_tilted_photo_is_cut_out_upright_and_whole() {
        let (w, h) = (1200u32, 900u32);
        let print: Print = (610.0, 440.0, 500.0, 340.0, 8.0);
        let blocks = RgbImage::from_fn(w, h, |x, y| {
            let (sin, cos) = print.4.to_radians().sin_cos();
            let (dx, dy) = (x as f64 - print.0, y as f64 - print.1);
            let (u, v) = (cos * dx + sin * dy, -sin * dx + cos * dy);
            if u.abs() <= print.2 / 2.0 && v.abs() <= print.3 / 2.0 {
                match (u < 0.0, v < 0.0) {
                    (true, true) => Rgb([200, 40, 40]),
                    (false, true) => Rgb([40, 200, 40]),
                    (true, false) => Rgb([40, 40, 200]),
                    (false, false) => Rgb([200, 200, 40]),
                }
            } else {
                Rgb([250, 250, 250])
            }
        });
        let region = expect(w, print);
        let cutout = |margin: f64| cut(&blocks, &PartCut { region, margin }).unwrap();

        let tight = cutout(0.0);
        assert_eq!(tight.dimensions(), (500, 340));
        let at = |img: &RgbImage, x: u32, y: u32| img.get_pixel(x, y).0;
        // Upright: red top left, green top right, blue bottom left, yellow bottom right.
        assert_eq!(at(&tight, 30, 30), [200, 40, 40]);
        assert_eq!(at(&tight, 470, 30), [40, 200, 40]);
        assert_eq!(at(&tight, 30, 310), [40, 40, 200]);
        assert_eq!(at(&tight, 470, 310), [200, 200, 40]);
        // Edge to edge: not a pixel of bed in a corner.
        for (x, y) in [(2, 2), (497, 2), (2, 337), (497, 337)] {
            assert!(
                at(&tight, x, y)[0] < 240 || at(&tight, x, y)[2] < 240,
                "bed at {x},{y}"
            );
        }

        // With a margin the bed is all around it, and the print sits in the middle.
        let wide = cutout(0.02);
        assert_eq!(wide.dimensions(), (548, 388));
        assert_eq!(at(&wide, 5, 5), [250, 250, 250]);
        assert_eq!(at(&wide, 542, 382), [250, 250, 250]);
        assert_eq!(at(&wide, 60, 60), [200, 40, 40]);
        assert_eq!(at(&wide, 500, 340), [200, 200, 40]);
    }

    #[test]
    fn a_square_photo_is_cut_pixel_for_pixel() {
        let img = RgbImage::from_fn(300, 200, |x, y| Rgb([(x % 251) as u8, (y % 241) as u8, 9]));
        let region = Region {
            x: 0.5,
            y: 0.35,
            w: 0.4,
            h: 0.3,
            angle: 0.0,
        };
        let out = cut(
            &img,
            &PartCut {
                region,
                margin: 0.0,
            },
        )
        .unwrap();
        assert_eq!(out.dimensions(), (120, 90));
        // Left edge at 150 − 60 = 90, top at 105 − 45 = 60.
        assert_eq!(out.get_pixel(0, 0), img.get_pixel(90, 60));
        assert_eq!(out.get_pixel(119, 89), img.get_pixel(209, 149));
        // A margin that runs off the scan stops at its edge.
        let at_edge = Region {
            x: 0.2,
            y: 0.2,
            w: 0.4,
            h: 0.4,
            angle: 0.0,
        };
        let out = cut(
            &img,
            &PartCut {
                region: at_edge,
                margin: 0.05,
            },
        )
        .unwrap();
        assert_eq!(out.dimensions(), (150, 150));
        assert_eq!(out.get_pixel(0, 0), img.get_pixel(0, 0));
    }

    #[test]
    fn a_cut_near_the_edge_of_a_tilted_scan_keeps_all_of_it() {
        // A print in the corner of a big scan, turned: nothing may be shaved off.
        let (w, h) = (2000u32, 3000u32);
        let print: Print = (330.0, 280.0, 560.0, 420.0, 6.0);
        let img = sheet(w, h, 250, &[print]);
        let found = detect(&img);
        assert_found(&found, w, &[print]);
        let height = h as f64 / w as f64;
        let plan = plan(&[found[0].region], height).unwrap();
        let out = cut(&img, &plan[0]).unwrap();
        let (cw, ch) = out.dimensions();
        let margin = (plan[0].margin * w as f64 * 2.0) as u32;
        assert!(
            cw.abs_diff(560 + margin) < 25 && ch.abs_diff(420 + margin) < 25,
            "{cw}x{ch}"
        );
    }

    /// A print whose paper edge is a little darker than its picture, as the
    /// edge of a print is where it lies against the next one.
    fn edged(at: Print) -> Spec {
        Spec {
            rim: 1.5,
            ..spec(at)
        }
    }

    const BEDS: [u8; 2] = [250, 8];

    /// A print of `pw` x `ph` turned `deg` clockwise, its lower left corner at `corner`.
    fn turned_at(corner: (f64, f64), pw: f64, ph: f64, deg: f64) -> Print {
        let (sin, cos) = deg.to_radians().sin_cos();
        (
            corner.0 + pw / 2.0 * cos + ph / 2.0 * sin,
            corner.1 - (-pw / 2.0 * sin + ph / 2.0 * cos),
            pw,
            ph,
            deg,
        )
    }

    fn bordered(at: Print) -> Spec {
        Spec {
            border: 13.0,
            ..spec(at)
        }
    }

    #[test]
    fn prints_of_one_height_stay_one_however_the_seam_looks() {
        // A rectangle is one print. Nothing inside it tells two prints from one
        // photo with a horizon, a door or a dark line in it, and a photo cut in
        // two without being asked is worse than two prints left together: that
        // is for the user to mark by hand.
        let flush = [
            (252.0, 240.0, 360.0, 264.0, 0.0),
            (612.0, 240.0, 360.0, 264.0, 0.0),
        ];
        let (sin, cos) = 3f64.to_radians().sin_cos();
        let a = (300.0, 252.0, 360.0, 264.0, 3.0);
        let turned = [a, (a.0 + 360.0 * cos, a.1 + 360.0 * sin, 360.0, 264.0, 3.0)];
        for bed in BEDS {
            for prints in [flush, turned] {
                for make in [spec, edged] {
                    let specs: Vec<Spec> = prints.iter().map(|&p| make(p)).collect();
                    let got = found(&sheet_of(900, 540, bed, &specs));
                    assert_eq!(got.len(), 1, "{got:#?}");
                    assert!(got[0].confident);
                }
            }
        }
        // Against a black bed the white borders side by side are a bright band.
        let specs: Vec<Spec> = flush.iter().map(|&p| bordered(p)).collect();
        let got = found(&sheet_of(900, 480, 8, &specs));
        assert_eq!(got.len(), 1, "{got:#?}");
        assert!(got[0].confident);
    }

    #[test]
    fn white_borders_against_a_white_bed_keep_the_pictures_apart() {
        let prints = [
            (252.0, 240.0, 360.0, 264.0, 0.0),
            (612.0, 240.0, 360.0, 264.0, 0.0),
        ];
        let specs: Vec<Spec> = prints.iter().map(|&p| bordered(p)).collect();
        let got = found(&sheet_of(900, 480, 250, &specs));
        assert_eq!(got.len(), 2, "{got:#?}");
        assert!(got.iter().all(|f| f.confident));
    }

    #[test]
    fn a_shorter_print_against_another_is_cut_where_the_outline_steps() {
        // The second is shorter, top to top: an L. No line is needed to see it.
        let l = [
            (252.0, 240.0, 360.0, 264.0, 0.0),
            (600.0, 198.0, 336.0, 180.0, 0.0),
        ];
        for bed in BEDS {
            let specs: Vec<Spec> = l.iter().map(|&p| spec(p)).collect();
            let img = sheet_of(900, 480, bed, &specs);
            assert_regions(&found(&img), 900, &l, false);
        }
    }

    #[test]
    fn a_print_lying_lower_against_another_is_cut_where_the_outline_steps() {
        let stair = [
            (252.0, 240.0, 360.0, 264.0, 0.0),
            (600.0, 336.0, 336.0, 336.0, 0.0),
        ];
        for bed in BEDS {
            let specs: Vec<Spec> = stair.iter().map(|&p| spec(p)).collect();
            let img = sheet_of(900, 540, bed, &specs);
            assert_regions(&found(&img), 900, &stair, false);
        }
    }

    #[test]
    fn a_print_turned_a_little_against_the_side_of_another_is_found_whole() {
        // Four degrees, its lower left corner on the other's right edge: they
        // meet in a point, and the pieces are plain prints.
        let prints = [
            (252.0, 240.0, 360.0, 264.0, 0.0),
            turned_at((432.0, 300.0), 336.0, 264.0, 4.0),
        ];
        for bed in BEDS {
            let specs: Vec<Spec> = prints.iter().map(|&p| edged(p)).collect();
            let img = sheet_of(900, 540, bed, &specs);
            assert_found(&found(&img), 900, &prints);
        }
    }

    /// A print of 540 x 384 with a dark edge and `look` in it, on a 900 x 600 scan.
    fn one_with(look: Look, bed: u8) -> Vec<Found> {
        let at: Print = (450.0, 300.0, 540.0, 384.0, 0.0);
        found(&sheet_of(
            900,
            600,
            bed,
            &[Spec {
                look,
                rim: 1.5,
                ..spec(at)
            }],
        ))
    }

    #[test]
    fn a_strong_edge_inside_one_photo_is_not_a_seam() {
        // On a black bed all of the print is found, and whole.
        for look in [
            Look::Horizon(0.5),
            Look::Horizon(0.3),
            Look::Door,
            Look::Corner,
            Look::Pole(0.5),
            Look::Pole(0.33),
            Look::Blinds,
        ] {
            assert_found(
                &one_with(look, 8),
                900,
                &[(450.0, 300.0, 540.0, 384.0, 0.0)],
            );
        }
    }

    #[test]
    fn a_strong_edge_inside_one_photo_on_a_white_bed_is_not_a_seam_either() {
        // Where the picture is as light as the bed, part of it is lost to the
        // bed. What is left is still one photo.
        for look in [
            Look::Horizon(0.3),
            Look::Door,
            Look::Corner,
            Look::Pole(0.33),
            Look::Blinds,
        ] {
            let got = one_with(look, 250);
            assert_eq!(got.len(), 1, "{got:#?}");
            assert!(got[0].confident, "{got:#?}");
        }
    }

    #[test]
    fn photos_with_strong_edges_among_others_are_all_still_sure() {
        let at: [Print; 3] = [
            (252.0, 228.0, 312.0, 216.0, 4.0),
            (678.0, 252.0, 228.0, 324.0, -6.5),
            (420.0, 606.0, 360.0, 240.0, 1.5),
        ];
        let looks = [Look::Horizon(0.5), Look::Door, Look::Corner];
        for bed in BEDS {
            let specs: Vec<Spec> = at
                .iter()
                .zip(looks)
                .map(|(&at, look)| Spec {
                    look,
                    rim: 1.5,
                    ..spec(at)
                })
                .collect();
            let img = sheet_of(900, 840, bed, &specs);
            let got = found(&img);
            if bed < 128 {
                assert_found(&got, 900, &at);
            } else {
                // The sky of the first is as light as the bed.
                assert_eq!(got.len(), 3, "{got:#?}");
                assert!(got.iter().all(|f| f.confident), "{got:#?}");
            }
        }
    }

    #[test]
    fn a_light_corner_does_not_cut_a_photo_in_two() {
        // A corner of the picture as pale as the bed, notched out of the lump.
        let at: Print = (450.0, 300.0, 540.0, 384.0, 0.0);
        let mut img = sheet_of(900, 600, 250, &[spec(at)]);
        for y in 108..151 {
            for x in 180..312 {
                img.put_pixel(x, y, Rgb([249, 249, 247]));
            }
        }
        assert_found(&found(&img), 900, &[at]);
    }

    // ─── Real photographs ─────────────────────────────────────────────────────
    //
    // Scenes made of synthetic pictures misled the detection once: a line or an
    // edge that looks like a seam is all over real photographs.

    const PHOTOS: [&str; 3] = ["after-1.webp", "after-2.webp", "after-3.webp"];

    fn shot(name: &'static str, at: Print) -> Spec {
        Spec {
            look: Look::Sample(name),
            ..spec(at)
        }
    }

    /// The height of a print of the photo's own shape, `pw` wide.
    fn height_for(name: &str, pw: f64) -> f64 {
        let img = asset(name);
        (pw * img.height() as f64 / img.width() as f64).round()
    }

    #[test]
    fn a_real_photo_alone_is_one_region() {
        // On scans of two sizes, as wide as 55% of the scan; the small ones are
        // also tried askew, with the picture stretched to 3 : 2 and with its
        // levels stretched, as the photos of a negative are.
        for name in PHOTOS {
            for bed in BEDS {
                let native = |pw: f64| (pw, height_for(name, pw));
                let wide = |pw: f64| (pw, (pw / 1.5).round());
                let cases: [(u32, (f64, f64), f64, bool); 6] = [
                    (360, native(198.0), 0.0, false),
                    (360, native(198.0), 5.0, false),
                    (360, wide(198.0), 0.0, false),
                    (360, native(198.0), 0.0, true),
                    (360, wide(198.0), 0.0, true),
                    (640, native(352.0), 0.0, false),
                ];
                for (width, (pw, ph), deg, levels) in cases {
                    let h = ph as u32 + width / 5;
                    let at = (width as f64 / 2.0, h as f64 / 2.0, pw, ph, deg);
                    let look = if levels {
                        Look::Levelled(name)
                    } else {
                        Look::Sample(name)
                    };
                    let spec = Spec { look, ..spec(at) };
                    let got = found(&sheet_of(width, h, bed, &[spec]));
                    // The sky of the first, with its levels stretched, is as white
                    // as a white bed: found whole, but not trusted.
                    let sure = !(levels && bed > 128 && name == PHOTOS[0]);
                    assert_regions(&got, width, &[at], sure);
                }
            }
        }
    }

    #[test]
    fn real_scans_of_a_tilted_print_are_one_region() {
        for name in ["before-1.webp", "before-2.webp", "before-3.webp"] {
            let scan = asset(name);
            for w in [450, 900] {
                let h = (w as f64 * scan.height() as f64 / scan.width() as f64).round() as u32;
                let img = imageops::resize(scan, w, h, imageops::FilterType::Triangle);
                let got = found(&img);
                assert_eq!(got.len(), 1, "{name} at {w}: {got:#?}");
                assert!(got[0].confident, "{name} at {w}: {got:#?}");
                assert!(got[0].region.w > 0.7, "{name} at {w}: {got:#?}");
            }
        }
    }

    #[test]
    fn real_photos_with_gaps_are_one_region_each() {
        for bed in BEDS {
            // A row of three, 40 apart.
            for row in [PHOTOS, [PHOTOS[2], PHOTOS[0], PHOTOS[1]]] {
                let prints: Vec<(&str, Print)> = row
                    .iter()
                    .enumerate()
                    .map(|(i, &name)| {
                        let at = (
                            170.0 + 300.0 * i as f64,
                            180.0,
                            260.0,
                            height_for(name, 260.0),
                            0.0,
                        );
                        (name, at)
                    })
                    .collect();
                let specs: Vec<Spec> = prints.iter().map(|&(n, at)| shot(n, at)).collect();
                let at: Vec<Print> = prints.iter().map(|p| p.1).collect();
                assert_found(&found(&sheet_of(940, 360, bed, &specs)), 940, &at);
            }
            // Two by two.
            let names = [PHOTOS[0], PHOTOS[1], PHOTOS[2], PHOTOS[0]];
            let at: Vec<Print> = names
                .iter()
                .enumerate()
                .map(|(i, &name)| {
                    let (col, row) = ((i % 2) as f64, (i / 2) as f64);
                    (
                        170.0 + 300.0 * col,
                        170.0 + 300.0 * row,
                        260.0,
                        height_for(name, 260.0),
                        0.0,
                    )
                })
                .collect();
            let specs: Vec<Spec> = names.iter().zip(&at).map(|(&n, &at)| shot(n, at)).collect();
            assert_found(&found(&sheet_of(640, 640, bed, &specs)), 640, &at);
        }
        // A row of three stretched to 3 : 2, their levels stretched, on a black
        // bed: the photos of a roll of slides.
        let at: Vec<Print> = (0..3)
            .map(|i| (170.0 + 300.0 * i as f64, 180.0, 260.0, 173.0, 0.0))
            .collect();
        let specs: Vec<Spec> = PHOTOS
            .iter()
            .zip(&at)
            .map(|(&name, &at)| Spec {
                look: Look::Levelled(name),
                ..spec(at)
            })
            .collect();
        assert_found(&found(&sheet_of(940, 360, 8, &specs)), 940, &at);
    }

    #[test]
    fn real_prints_of_about_one_height_that_touch_stay_one() {
        // The same height, and a seventh shorter: still a rectangle, so one print.
        for bed in BEDS {
            for h2 in [264.0, 224.0] {
                let specs = [
                    shot(PHOTOS[0], (252.0, 240.0, 360.0, 264.0, 0.0)),
                    shot(PHOTOS[2], (582.0, 108.0 + h2 / 2.0, 300.0, h2, 0.0)),
                ];
                let got = found(&sheet_of(900, 480, bed, &specs));
                assert_eq!(got.len(), 1, "{h2}: {got:#?}");
                assert!(got[0].confident);
            }
        }
    }

    #[test]
    fn real_prints_much_shorter_than_the_next_are_cut_where_the_outline_steps() {
        for bed in BEDS {
            for top in [true, false] {
                let at = [
                    (252.0, 240.0, 360.0, 264.0, 0.0),
                    (582.0, if top { 192.0 } else { 288.0 }, 300.0, 168.0, 0.0),
                ];
                let specs = [shot(PHOTOS[0], at[0]), shot(PHOTOS[2], at[1])];
                let got = found(&sheet_of(900, 480, bed, &specs));
                assert_regions(&got, 900, &at, false);
            }
        }
    }

    #[test]
    fn a_real_print_turned_against_another_is_found_whole() {
        for bed in BEDS {
            for deg in [12.0, 25.0] {
                let at = [
                    (252.0, 240.0, 360.0, 264.0, 0.0),
                    turned_at((432.0, 300.0), 264.0, 264.0, deg),
                ];
                let specs = [shot(PHOTOS[0], at[0]), shot(PHOTOS[2], at[1])];
                let got = found(&sheet_of(900, 540, bed, &specs));
                assert_found(&got, 900, &at);
            }
        }
    }
}
