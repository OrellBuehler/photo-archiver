//! Prints that lie against each other on the scanner bed, one bigger than the next.
//!
//! Their pixels join into one lump of the mask, and the mask alone does not say
//! where one print ends. When the prints differ in size or lie offset, the lump's
//! outline steps where one ends and the next begins; a lump that is not shaped
//! like a print is cut there, if both pieces are then much more like prints. The
//! pieces are looked at again. That finds a pair, and a few more when every cut
//! leaves two proper rectangles; a row of three heights is often not cut at all.
//!
//! A lump that is a clean rectangle is never cut. Nothing inside a rectangle
//! tells two prints of one height from one photo: a seam, a horizon, a wall corner,
//! a fence, the logs of a cabin all look the same, and a photo cut in two without
//! being asked is worse than prints left together. What is found here is only
//! ever offered, never trusted (see `regions::detect`).

use image::{GrayImage, Luma};
use imageproc::distance_transform::Norm;
use imageproc::geometry::min_area_rect;
use imageproc::point::Point;

use crate::imaging::{rect_tilt, Tilt};

/// A step in an edge smaller than this many pixels is the jaggedness of the edge.
const MIN_STEP: f32 = 3.5;
/// How far apart the levels on one side of a step may lie and still be one edge.
const FLAT: f32 = 2.5;
/// Prints are cut apart at most this many times in one lump.
const MAX_PIECES: usize = 16;
/// A piece smaller than this share of the lump it came from is not a print.
const MIN_SHARE: f32 = 0.05;
/// A piece fills this much of its rectangle before it counts as a print.
const PIECE_FILL: f32 = 0.9;
/// A piece longer and thinner than this is a strip, not a print.
const PIECE_ASPECT: f32 = 3.0;
/// Cuts that leave this share of the lump's rectangle more or less empty than
/// each other come to the same.
const SAME: f32 = 0.03;
/// A lump that fills this much of its rectangle is a print, or looks like one,
/// and is left alone.
const SOLID: f32 = 0.9;

type Pixels = Vec<(i32, i32)>;

/// A lump of the mask: its pixels, and the rectangle around them.
pub(crate) struct Lump {
    pub(crate) pixels: Pixels,
    pub(crate) tilt: Tilt,
}

impl Lump {
    /// The lump of a cut-off part of another: what is only a pixel or two thick
    /// is dropped first, such as the blurred last column of the print next to it.
    fn trimmed(pixels: Vec<(i32, i32)>) -> Option<Lump> {
        let x0 = pixels.iter().map(|p| p.0).min()? - 2;
        let y0 = pixels.iter().map(|p| p.1).min()? - 2;
        let x1 = pixels.iter().map(|p| p.0).max()? + 2;
        let y1 = pixels.iter().map(|p| p.1).max()? + 2;
        let mut mask = GrayImage::new((x1 - x0 + 1) as u32, (y1 - y0 + 1) as u32);
        for &(x, y) in &pixels {
            mask.put_pixel((x - x0) as u32, (y - y0) as u32, Luma([255]));
        }
        let mask = imageproc::morphology::open(&mask, Norm::LInf, 1);
        let kept = pixels
            .into_iter()
            .filter(|&(x, y)| mask.get_pixel((x - x0) as u32, (y - y0) as u32)[0] != 0)
            .collect();
        Lump::new(kept)
    }

    pub(crate) fn new(pixels: Vec<(i32, i32)>) -> Option<Lump> {
        let top = pixels.iter().map(|p| p.1).min()?;
        let bottom = pixels.iter().map(|p| p.1).max()?;
        let mut spans = vec![(i32::MAX, i32::MIN); (bottom - top + 1) as usize];
        for &(x, y) in &pixels {
            let s = &mut spans[(y - top) as usize];
            *s = (s.0.min(x), s.1.max(x));
        }
        let outline: Vec<Point<i32>> = spans
            .iter()
            .enumerate()
            .filter(|(_, s)| s.0 <= s.1)
            .flat_map(|(i, s)| {
                let y = top + i as i32;
                [Point::new(s.0, y), Point::new(s.1, y)]
            })
            .collect();
        let tilt = rect_tilt(min_area_rect(&outline));
        Some(Lump { pixels, tilt })
    }

    /// The share of the rectangle around it that the lump fills.
    pub(crate) fn fill(&self) -> f32 {
        self.pixels.len() as f32 / self.rect_area()
    }

    /// The pixels are centres, so the print is a pixel wider and taller.
    fn rect_area(&self) -> f32 {
        (self.tilt.width + 1.0) * (self.tilt.height + 1.0)
    }

    fn short_side(&self) -> f32 {
        self.tilt.width.min(self.tilt.height) + 1.0
    }

    fn aspect(&self) -> f32 {
        let (w, h) = (self.tilt.width + 1.0, self.tilt.height + 1.0);
        w.max(h) / w.min(h)
    }
}

/// How small a photo may be on the working copy of the scan.
pub(crate) struct Sheet {
    /// The shortest side of a photo.
    pub(crate) min_side: f32,
    /// The fewest pixels of a photo.
    pub(crate) min_area: usize,
}

/// The lump cut into the prints it shows. One piece back means nothing was found.
pub(crate) fn split(lump: Lump, sheet: &Sheet) -> Vec<Lump> {
    let mut out = Vec::new();
    cut_up(lump, sheet, &mut out, 0);
    out
}

fn cut_up(lump: Lump, sheet: &Sheet, out: &mut Vec<Lump>, depth: usize) {
    if depth < 6 && out.len() + 1 < MAX_PIECES {
        if let Some((a, b)) = best_cut(&lump, sheet) {
            cut_up(a, sheet, out, depth + 1);
            cut_up(b, sheet, out, depth + 1);
            return;
        }
    }
    out.push(lump);
}

#[derive(Clone, Copy, PartialEq)]
enum Axis {
    /// Along the print's top edge, so the cut runs from top to bottom.
    U,
    /// Down the print's side, so the cut runs from left to right.
    V,
}

/// Where to cut: everything before `at` on `axis` against everything after it.
struct Cut {
    axis: Axis,
    at: f32,
}

/// The lump's frame: the middle of its rectangle, turned the way the print lies.
struct Frame {
    cx: f32,
    cy: f32,
    sin: f32,
    cos: f32,
}

impl Frame {
    fn of(t: &Tilt) -> Frame {
        let (sin, cos) = t.degrees.to_radians().sin_cos();
        Frame {
            cx: t.center.0,
            cy: t.center.1,
            sin,
            cos,
        }
    }

    fn uv(&self, x: f32, y: f32) -> (f32, f32) {
        let (dx, dy) = (x - self.cx, y - self.cy);
        (
            self.cos * dx + self.sin * dy,
            -self.sin * dx + self.cos * dy,
        )
    }
}

fn best_cut(lump: &Lump, sheet: &Sheet) -> Option<(Lump, Lump)> {
    let t = &lump.tilt;
    let long = t.width.max(t.height) + 1.0;
    if lump.fill() >= SOLID || lump.pixels.len() < 2 * sheet.min_area || long < 2.0 * sheet.min_side
    {
        return None;
    }
    let frame = Frame::of(t);
    let before = lump.rect_area() - lump.pixels.len() as f32;
    // `(what is left over of the rectangles, the longer proportion, the pieces)`
    let mut cuts: Vec<(f32, f32, Lump, Lump)> = Vec::new();
    for cut in outline_steps(lump, &frame) {
        let (a, b) = apart(lump, &frame, &cut);
        let (Some(a), Some(b)) = (Lump::trimmed(a), Lump::trimmed(b)) else {
            continue;
        };
        if ![&a, &b].iter().all(|p| plausible(p, lump, sheet)) {
            continue;
        }
        // Not a rectangle: the cut has to make it much more of one.
        let after =
            (a.rect_area() - a.pixels.len() as f32) + (b.rect_area() - b.pixels.len() as f32);
        if after > 0.5 * before || a.fill() < PIECE_FILL || b.fill() < PIECE_FILL {
            continue;
        }
        let aspect = a.aspect().max(b.aspect());
        cuts.push((after / lump.rect_area(), aspect, a, b));
    }
    // An L comes apart two ways into rectangles. Of the cuts that leave about
    // the same, the one with the prints of the more usual proportions is it.
    let least = cuts.iter().map(|c| c.0).fold(f32::MAX, f32::min);
    cuts.into_iter()
        .filter(|c| c.0 <= least + SAME)
        .min_by(|x, y| x.1.total_cmp(&y.1))
        .map(|(_, _, a, b)| (a, b))
}

/// Big enough to be a photo, and shaped like one, next to the lump it came from.
fn plausible(piece: &Lump, whole: &Lump, sheet: &Sheet) -> bool {
    piece.pixels.len() >= sheet.min_area
        && piece.pixels.len() as f32 >= MIN_SHARE * whole.pixels.len() as f32
        && piece.short_side() >= sheet.min_side
        && piece.aspect() <= PIECE_ASPECT
}

/// The lump's pixels either side of a cut.
fn apart(lump: &Lump, frame: &Frame, cut: &Cut) -> (Pixels, Pixels) {
    lump.pixels.iter().partition(|&&(x, y)| {
        let (u, v) = frame.uv(x as f32, y as f32);
        (if cut.axis == Axis::U { u } else { v }) < cut.at
    })
}

// ─── A step in the outline ────────────────────────────────────────────────────

/// Where an edge of the lump (seen in its own frame) steps from one level to
/// another: cuts to try, the biggest steps first.
fn outline_steps(lump: &Lump, frame: &Frame) -> Vec<Cut> {
    let t = &lump.tilt;
    let (hw, hh) = (t.width / 2.0, t.height / 2.0);
    let (nu, nv) = (t.width.ceil() as usize + 2, t.height.ceil() as usize + 2);
    // Per column of the frame, the lowest and highest `v` of the lump there, and
    // per row the same for `u`.
    let mut cols = vec![(f32::MAX, f32::MIN); nu];
    let mut rows = vec![(f32::MAX, f32::MIN); nv];
    for &(x, y) in &lump.pixels {
        let (u, v) = frame.uv(x as f32, y as f32);
        let i = ((u + hw + 0.5).floor().max(0.0) as usize).min(nu - 1);
        let j = ((v + hh + 0.5).floor().max(0.0) as usize).min(nv - 1);
        cols[i] = (cols[i].0.min(v), cols[i].1.max(v));
        rows[j] = (rows[j].0.min(u), rows[j].1.max(u));
    }
    let mut cuts: Vec<(f32, Cut)> = Vec::new();
    for (axis, bins, half) in [(Axis::U, &cols, hw), (Axis::V, &rows, hh)] {
        let mut found: Vec<(f32, f32)> = Vec::new();
        for edge in [0, 1] {
            let level: Vec<f32> = bins
                .iter()
                .map(|b| if edge == 0 { b.0 } else { b.1 })
                .collect();
            found.extend(steps(&level));
        }
        found.sort_by(|a, b| b.1.total_cmp(&a.1));
        let mut kept: Vec<(f32, f32)> = Vec::new();
        for (at, size) in found {
            if kept.iter().all(|(k, _)| (k - at).abs() > 4.0) {
                kept.push((at, size));
            }
        }
        for (at, size) in kept {
            cuts.push((
                size,
                Cut {
                    axis,
                    at: at - half - 0.5,
                },
            ));
        }
    }
    cuts.sort_by(|a, b| b.0.total_cmp(&a.0));
    cuts.into_iter().take(8).map(|(_, c)| c).collect()
}

/// The places where a level steps by at least `MIN_STEP` between two stretches
/// that are each flat: `(position, size)`. A bin with nothing in it is skipped.
fn steps(level: &[f32]) -> Vec<(f32, f32)> {
    let level: Vec<f32> = {
        let mut last = None;
        let mut filled: Vec<f32> = level
            .iter()
            .map(|&l| {
                if l.abs() < f32::MAX / 2.0 {
                    last = Some(l);
                }
                last.unwrap_or(f32::NAN)
            })
            .collect();
        // The ones before the first bin with something in it.
        if let Some(first) = filled.iter().copied().find(|l| !l.is_nan()) {
            filled
                .iter_mut()
                .take_while(|l| l.is_nan())
                .for_each(|l| *l = first);
        }
        filled
    };
    let n = level.len();
    let w = (n / 10).clamp(6, 40);
    let g = 2;
    if n < 2 * (w + g) + 2 || level.iter().any(|l| l.is_nan()) {
        return Vec::new();
    }
    let flat = |win: &[f32]| {
        let mut s = win.to_vec();
        s.sort_by(|a, b| a.total_cmp(b));
        let at = |q: f32| s[((s.len() - 1) as f32 * q).round() as usize];
        (at(0.5), at(0.9) - at(0.1))
    };
    let mut out: Vec<(f32, f32)> = Vec::new();
    let mut run: Vec<(usize, f32)> = Vec::new();
    for i in (w + g)..=(n - w - g) {
        let (l, ls) = flat(&level[i - g - w..i - g]);
        let (r, rs) = flat(&level[i + g..i + g + w]);
        let size = (r - l).abs();
        if size >= MIN_STEP && ls <= FLAT && rs <= FLAT {
            run.push((i, size));
        } else if !run.is_empty() {
            out.push(summary(&run));
            run.clear();
        }
    }
    if !run.is_empty() {
        out.push(summary(&run));
    }
    out
}

fn summary(run: &[(usize, f32)]) -> (f32, f32) {
    let at = run.iter().map(|r| r.0 as f32).sum::<f32>() / run.len() as f32;
    (at, run.iter().map(|r| r.1).fold(0.0, f32::max))
}
