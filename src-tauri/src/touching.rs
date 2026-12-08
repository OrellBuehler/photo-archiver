//! Prints that lie against each other on the scanner bed.
//!
//! Their pixels join into one lump of the mask, and the mask alone does not say
//! where one print ends. Two things in the lump do: a step in its outline (one
//! print is bigger than the next, or lies a little offset), and a thin line across
//! it where the two papers meet (a shadow, a hairline of bed, the white borders
//! side by side). A lump that shows either is cut there, and its pieces are looked
//! at again, so a block of four comes apart in three cuts.
//!
//! A strong edge in the picture itself is not enough: a horizon, a wall corner
//! or a door looks just the same from the outside, and the batch split acts
//! without asking. What is found here is therefore only ever offered, never
//! trusted (see `regions::detect`).

use image::{GrayImage, Luma, RgbImage};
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
/// Longer and thinner than this is not a photo.
const PIECE_ASPECT: f32 = 4.0;
/// A lump that fills less of its rectangle than this is not shaped like a print
/// and is cut on its shape alone; a rectangle also needs to show a line.
const SOLID: f32 = 0.9;
/// How much darker (or lighter) a line is than both of its sides, on average at
/// least, and in a single row at least.
const LINE_DEPTH: f32 = 12.0;
const ROW_DEPTH: f32 = 8.0;
/// The same for a band of white paper border, which is wider and plainer.
const BAND_DEPTH: f32 = 30.0;
const ROW_BAND: f32 = 24.0;
/// A band of border is at least this light: it is white paper.
const BAND_LUMA: f32 = 215.0;
/// A line is looked for in every this many rows.
const ROW_STEP: usize = 2;
/// The share of rows a line has to show in.
const LINE_ROWS: f32 = 0.75;
/// Widths of a thin line, and of a band of border, in pixels.
const THIN: [usize; 5] = [1, 2, 3, 4, 6];
const BAND: [usize; 5] = [9, 13, 19, 27, 38];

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

/// What a lump is told apart with: the working copy of the scan, and how small
/// a photo may be on it.
pub(crate) struct Sheet<'a> {
    pub(crate) image: &'a RgbImage,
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

/// Where to cut: everything before `at` on `axis` against everything after it,
/// and how sure the reason is.
struct Cut {
    axis: Axis,
    at: f32,
    /// A line across the print: how well it shows, zero for a step in the outline.
    line: f32,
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

    fn xy(&self, u: f32, v: f32) -> (f32, f32) {
        (
            self.cx + self.cos * u - self.sin * v,
            self.cy + self.sin * u + self.cos * v,
        )
    }
}

fn best_cut(lump: &Lump, sheet: &Sheet) -> Option<(Lump, Lump)> {
    let t = &lump.tilt;
    let long = t.width.max(t.height) + 1.0;
    if lump.pixels.len() < 2 * sheet.min_area || long < 2.0 * sheet.min_side {
        return None;
    }
    let frame = Frame::of(t);
    let solid = lump.fill() >= SOLID;
    let mut cuts = outline_steps(lump, &frame);
    if solid {
        cuts.extend(lines(lump, &frame, sheet));
    }

    let before = lump.rect_area() - lump.pixels.len() as f32;
    let mut best: Option<(f32, Lump, Lump)> = None;
    for cut in cuts {
        let (a, b) = apart(lump, &frame, &cut);
        let (Some(a), Some(b)) = (Lump::trimmed(a), Lump::trimmed(b)) else {
            continue;
        };
        if ![&a, &b].iter().all(|p| plausible(p, lump, sheet)) {
            continue;
        }
        let after =
            (a.rect_area() - a.pixels.len() as f32) + (b.rect_area() - b.pixels.len() as f32);
        // Not a rectangle: the cut has to make it much more of one. A rectangle
        // is cut only where a line, or a step with a line across it, says so.
        let wanted = if solid {
            cut.line > 0.0 || seen_across(lump, &frame, &cut, sheet)
        } else {
            after <= 0.5 * before && a.fill() >= 0.8 && b.fill() >= 0.8
        };
        if !wanted || (solid && (a.fill() < PIECE_FILL || b.fill() < PIECE_FILL)) {
            continue;
        }
        let score = -after / lump.rect_area() + 0.02 * cut.line.min(1.0);
        if !matches!(&best, Some((s, _, _)) if *s >= score) {
            best = Some((score, a, b));
        }
    }
    best.map(|(_, a, b)| (a, b))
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
                    line: 0.0,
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

// ─── A line across the print ──────────────────────────────────────────────────

/// A strip of the scan seen in the lump's frame: `x` runs along `u` (or along
/// `v` for the other axis), and `y` along the other one. The colours are read
/// at pixel centres.
struct Patch {
    w: usize,
    h: usize,
    rgb: Vec<[f32; 3]>,
}

impl Patch {
    fn read(
        sheet: &Sheet,
        frame: &Frame,
        axis: Axis,
        from: (f32, f32),
        size: (usize, usize),
    ) -> Patch {
        let (w, h) = size;
        let mut rgb = Vec::with_capacity(w * h);
        for y in 0..h {
            for x in 0..w {
                let (a, b) = (from.0 + x as f32, from.1 + y as f32);
                let (u, v) = if axis == Axis::U { (a, b) } else { (b, a) };
                let (px, py) = frame.xy(u, v);
                rgb.push(sample(sheet.image, px, py));
            }
        }
        Patch { w, h, rgb }
    }

    fn luma(&self) -> Vec<f32> {
        self.rgb
            .iter()
            .map(|c| 0.299 * c[0] + 0.587 * c[1] + 0.114 * c[2])
            .collect()
    }
}

fn sample(img: &RgbImage, x: f32, y: f32) -> [f32; 3] {
    let (w, h) = (img.width() as i32, img.height() as i32);
    let (x, y) = (x.clamp(0.0, (w - 1) as f32), y.clamp(0.0, (h - 1) as f32));
    let (x0, y0) = (x.floor() as i32, y.floor() as i32);
    let (fx, fy) = (x - x0 as f32, y - y0 as f32);
    let at = |dx: i32, dy: i32| {
        img.get_pixel((x0 + dx).min(w - 1) as u32, (y0 + dy).min(h - 1) as u32)
            .0
    };
    let (a, b, c, d) = (at(0, 0), at(1, 0), at(0, 1), at(1, 1));
    [0, 1, 2].map(|k| {
        let top = a[k] as f32 * (1.0 - fx) + b[k] as f32 * fx;
        let bottom = c[k] as f32 * (1.0 - fx) + d[k] as f32 * fx;
        top * (1.0 - fy) + bottom * fy
    })
}

/// How well a line shows at one column of a patch.
#[derive(Clone, Copy, Default)]
struct Shown {
    /// The share of rows it shows in.
    rows: f32,
    /// How far it stands out from its sides, on average.
    depth: f32,
    /// The width of the line, in pixels.
    width: usize,
}

/// For each column `from..to` of a patch (luma, row by row), the line that shows
/// best there: a stretch `width` wide that is darker, or lighter, than both
/// stretches beside it. A line that drifts by a pixel across the rows still
/// counts, since the print's tilt is only known to a fraction of a degree.
fn shown(luma: &[f32], w: usize, h: usize, from: usize, to: usize) -> Vec<Shown> {
    let margin = (h / 25).max(2);
    let ys: Vec<usize> = (margin..h.saturating_sub(margin))
        .step_by(ROW_STEP)
        .collect();
    let mut best = vec![Shown::default(); to.saturating_sub(from)];
    if ys.len() * ROW_STEP < 8 || to <= from {
        return best;
    }
    let widths: Vec<usize> = THIN.iter().chain(BAND.iter()).copied().collect();
    let mut count = vec![0u32; widths.len() * 2 * best.len()];
    let mut sum = vec![0f32; widths.len() * 2 * best.len()];
    let mut prefix = vec![0f32; w + 1];
    let mut strength = vec![0f32; best.len()];
    for &y in &ys {
        let row = &luma[y * w..(y + 1) * w];
        for (x, l) in row.iter().enumerate() {
            prefix[x + 1] = prefix[x] + l;
        }
        // A band of border is white paper: nothing to look for in a row without any.
        let bright = row.iter().any(|&l| l >= BAND_LUMA);
        for (k, &wd) in widths.iter().enumerate() {
            let band = wd > THIN[THIN.len() - 1];
            if band && !bright {
                continue;
            }
            let side = wd.max(4);
            for (sign, light) in [false, true].into_iter().enumerate() {
                if band && !light {
                    continue;
                }
                let need = if band { ROW_BAND } else { ROW_DEPTH };
                for (i, s) in strength.iter_mut().enumerate() {
                    let a = (from + i).saturating_sub(wd / 2);
                    *s = if a < side || a + wd + side > w {
                        0.0
                    } else {
                        let mean = |a: usize, b: usize| (prefix[b] - prefix[a]) / (b - a) as f32;
                        let c = mean(a, a + wd);
                        let (l, r) = (mean(a - side, a), mean(a + wd, a + wd + side));
                        if !light {
                            l.min(r) - c
                        } else if band && c < BAND_LUMA {
                            0.0
                        } else {
                            c - l.max(r)
                        }
                    };
                }
                let slot = (k * 2 + sign) * best.len();
                for i in 0..best.len() {
                    let near = &strength[i.saturating_sub(1)..(i + 2).min(best.len())];
                    let top = near.iter().copied().fold(0.0, f32::max);
                    if top >= need {
                        count[slot + i] += 1;
                    }
                    sum[slot + i] += top;
                }
            }
        }
    }
    for i in 0..best.len() {
        for (k, &wd) in widths.iter().enumerate() {
            for sign in 0..2 {
                let at = (k * 2 + sign) * best.len() + i;
                let found = Shown {
                    rows: count[at] as f32 / ys.len() as f32,
                    depth: sum[at] / ys.len() as f32,
                    width: wd,
                };
                let band = wd > THIN[THIN.len() - 1];
                let enough = found.depth >= if band { BAND_DEPTH } else { LINE_DEPTH };
                if enough && found.rows * found.depth > best[i].rows * best[i].depth {
                    best[i] = found;
                }
            }
        }
    }
    best
}

/// Lines across a rectangular lump, as cuts: the one line that stands out along
/// each axis, if there is one. Several of the same kind side by side are
/// stripes in the picture (blinds, a fence), not seams.
fn lines(lump: &Lump, frame: &Frame, sheet: &Sheet) -> Vec<Cut> {
    let t = &lump.tilt;
    let mut cuts = Vec::new();
    for axis in [Axis::U, Axis::V] {
        let (along, across) = if axis == Axis::U {
            (t.width, t.height)
        } else {
            (t.height, t.width)
        };
        let (w, h) = (along.ceil() as usize + 1, across.ceil() as usize + 1);
        let edge = sheet.min_side.ceil() as usize;
        if w < 2 * edge + 2 || h < 8 {
            continue;
        }
        let from = (-along / 2.0, -across / 2.0);
        let patch = Patch::read(sheet, frame, axis, from, (w, h));
        let luma = patch.luma();
        let found = shown(&luma, w, h, edge, w - edge);
        let Some((i, best)) = found
            .iter()
            .enumerate()
            .filter(|(_, s)| s.rows >= LINE_ROWS)
            .max_by(|a, b| (a.1.rows * a.1.depth).total_cmp(&(b.1.rows * b.1.depth)))
            .map(|(i, s)| (i, *s))
        else {
            continue;
        };
        let x = edge + i;
        let stripes = stripy(&found, best, sheet.min_side as usize);
        let cont = continues(&patch, x, best.width);
        if stripes || cont {
            continue;
        }
        cuts.push(Cut {
            axis,
            at: from.0 + x as f32 - 0.5,
            line: (best.depth / 40.0).clamp(0.1, 1.0),
        });
    }
    cuts
}

/// Whether the lines of a patch are too many, or too close together, to be the
/// places where prints meet: stripes in the picture (blinds, a fence, a frame).
fn stripy(found: &[Shown], best: Shown, min_side: usize) -> bool {
    let mut at: Vec<usize> = Vec::new();
    let strong = |s: &Shown| s.rows >= 0.85 && s.depth >= 0.5 * best.depth;
    for (i, s) in found.iter().enumerate() {
        if !strong(s) {
            continue;
        }
        match at.last_mut() {
            Some(last) if i - *last <= s.width.max(found[*last].width) + 4 => {
                if found[i].rows * found[i].depth > found[*last].rows * found[*last].depth {
                    *last = i;
                }
            }
            _ => at.push(i),
        }
    }
    at.len() >= 4 || at.windows(2).any(|p| p[1] - p[0] < min_side)
}

/// Whether the picture goes on across a line: the same colours either side of it,
/// row after row. Then it is something in the picture (a pole, a wire), not the
/// place where two photos meet.
fn continues(patch: &Patch, x: usize, width: usize) -> bool {
    let (gap, reach) = (width + 4, 12);
    if x < gap + reach || x + gap + reach >= patch.w {
        return false;
    }
    let margin = (patch.h / 25).max(2);
    let mean = |row: usize, a: usize, b: usize| {
        let mut m = [0f32; 3];
        for c in &patch.rgb[row * patch.w + a..row * patch.w + b] {
            (0..3).for_each(|k| m[k] += c[k] / (b - a) as f32);
        }
        m
    };
    let same = (margin..patch.h - margin)
        .filter(|&y| {
            let (l, r) = (
                mean(y, x - gap - reach, x - gap),
                mean(y, x + gap, x + gap + reach),
            );
            (0..3).map(|k| (l[k] - r[k]).abs()).sum::<f32>() / 3.0 < 4.0
        })
        .count();
    same as f32 > 0.6 * (patch.h - 2 * margin) as f32
}

/// For a step in a rectangle's outline: whether the picture changes across the
/// cut, along most of its length. Two prints side by side do; the small notch
/// where a bit of bright sky meets the bed does not.
fn seen_across(lump: &Lump, frame: &Frame, cut: &Cut, sheet: &Sheet) -> bool {
    let (mut lo, mut hi) = (f32::MAX, f32::MIN);
    for &(x, y) in &lump.pixels {
        let (u, v) = frame.uv(x as f32, y as f32);
        let (along, across) = if cut.axis == Axis::U { (u, v) } else { (v, u) };
        if (along - cut.at).abs() < 3.0 {
            lo = lo.min(across);
            hi = hi.max(across);
        }
    }
    let margin = ((hi - lo) / 25.0).max(2.0);
    let (lo, hi) = (lo + margin, hi - margin);
    if hi - lo < 8.0 {
        return false;
    }
    let (w, h) = (48usize, (hi - lo).ceil() as usize);
    let from = (cut.at - 24.0 + 0.5, lo);
    let patch = Patch::read(sheet, frame, cut.axis, from, (w, h));
    let luma = patch.luma();
    let found = shown(&luma, w, h, 20, 28);
    if found.iter().any(|s| s.rows >= 0.8) {
        return true;
    }
    let side = |row: usize, a: usize, b: usize| {
        let mut m = [0f32; 3];
        for x in a..b {
            for (k, c) in patch.rgb[row * patch.w + x].iter().enumerate() {
                m[k] += c / (b - a) as f32;
            }
        }
        m
    };
    let differs = (0..patch.h)
        .filter(|&y| {
            let (l, r) = (side(y, 15, 21), side(y, 27, 33));
            (0..3).map(|k| (l[k] - r[k]).abs()).sum::<f32>() / 3.0 >= 14.0
        })
        .count();
    differs as f32 >= 0.75 * patch.h as f32
}
