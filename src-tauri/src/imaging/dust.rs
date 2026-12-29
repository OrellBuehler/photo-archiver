use std::f32::consts::TAU;

use image::{GrayImage, Luma, Pixel, Rgb, RgbImage};
use imageproc::filter::{box_filter, gaussian_blur_f32, median_filter};
use imageproc::map::map_pixels;
use imageproc::region_labelling::{connected_components, Connectivity};
use rayon::prelude::*;

use super::{Buf, Channel};

const PER_REACH: f32 = 160.0;
const REACH: (f32, f32) = (6.0, 40.0);
const SEED: f32 = 5.0;
const GRAINY: (f32, f32) = (1.5, 2.0);
const SPREAD: f32 = 0.5;
const FLOOR: f32 = 5.0;
const CALM: f32 = 2.2;
const CALM_LIMIT: (f32, f32) = (2.0, 3.5);
const SMOOTH: (f32, f32) = (0.5, 0.6);
const SMOOTH_LIMIT: (f32, f32) = (0.8, 15.0);
const FINE: f32 = 1.0;
const GRAIN_SLACK: f32 = 1.15;
const GRAIN_SPREAD: f32 = 1.1;
const USUAL_GRAIN: (f32, f32) = (1.2, 3.7);
const COARSEST: f32 = 1.6;
const GRAINLESS: f32 = 0.2;
const DETAIL_CAP: u8 = 12;
const DETAIL_SCALE: u8 = 16;
const DETAIL_BLOCK: u32 = 4;
const CONTRAST: f32 = 3.0;
const STRAY: f32 = 0.12;
const LEAN: f32 = 0.45;
const TINT: f32 = 0.9;
const SKIN_TINT: f32 = 0.4;
const LIGHT_TINT: f32 = 0.75;
const LONGEST: f32 = 9.0;
const SHORT: f32 = 0.5;
const SLIM: f32 = 3.5;
const FAINT: f32 = 0.25;
const GOES_ON: f32 = 0.65;
const RING_GAP: f32 = 2.0;
const LIGHT_BED: f32 = 70.0;
const LIGHT_CONTRAST: f32 = 1.6;
const BORDER: f32 = 4.0;

type Spot = (u32, u32);

pub(super) struct Patch {
    hole: Vec<Spot>,
    border: Vec<Spot>,
    from: Option<(i32, i32)>,
}

#[derive(Clone)]
struct Mark {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    area: u32,
    seeded: bool,
}

struct Small {
    img: GrayImage,
    w: u32,
    h: u32,
}

impl Small {
    fn at(&self, x: u32, y: u32) -> f32 {
        let (sw, sh) = self.img.dimensions();
        let place = |v: u32, full: u32, small: u32| {
            let p = ((v as f32 + 0.5) * small as f32 / full as f32 - 0.5)
                .clamp(0.0, (small - 1) as f32);
            (p as u32, (p as u32 + 1).min(small - 1), p.fract())
        };
        let (x0, x1, fx) = place(x, self.w, sw);
        let (y0, y1, fy) = place(y, self.h, sh);
        let v = |x, y| self.img.get_pixel(x, y)[0] as f32;
        let top = v(x0, y0) * (1.0 - fx) + v(x1, y0) * fx;
        let bottom = v(x0, y1) * (1.0 - fx) + v(x1, y1) * fx;
        top * (1.0 - fy) + bottom * fy
    }
}

struct Scene<'a> {
    photo: &'a RgbImage,
    gray: GrayImage,
    detail: Small,
    fine: Small,
    coarse: f32,
    limit: f32,
    reach: f32,
}

fn shrink(img: &GrayImage, by: u32) -> GrayImage {
    let (w, h) = img.dimensions();
    let (sw, sh) = ((w / by).max(1), (h / by).max(1));
    let mut out = GrayImage::new(sw, sh);
    out.par_chunks_mut(sw as usize)
        .enumerate()
        .for_each(|(sy, row)| {
            let (y0, y1) = (sy as u32 * h / sh, (sy as u32 + 1) * h / sh);
            for (sx, v) in row.iter_mut().enumerate() {
                let (x0, x1) = (sx as u32 * w / sw, (sx as u32 + 1) * w / sw);
                let sum: u32 = (y0..y1)
                    .flat_map(|y| (x0..x1).map(move |x| (x, y)))
                    .map(|(x, y)| img.get_pixel(x, y)[0] as u32)
                    .sum();
                let n = (x1 - x0) * (y1 - y0);
                *v = ((sum + n / 2) / n) as u8;
            }
        });
    out
}

fn backdrop(gray: &GrayImage, reach: f32) -> Small {
    let (w, h) = gray.dimensions();
    let by = ((reach / 5.0) as u32).max(1);
    let radius = (reach / by as f32).round().max(2.0) as u32;
    let small = median_filter(&shrink(gray, by), radius, radius);
    Small {
        img: box_filter(&small, 1, 1),
        w,
        h,
    }
}

fn detail(gray: &GrayImage, bed: impl Fn(u32, u32) -> f32 + Sync, reach: f32) -> Small {
    let (w, h) = gray.dimensions();
    let mut off = GrayImage::new(w, h);
    off.par_chunks_mut(w as usize)
        .enumerate()
        .for_each(|(y, row)| {
            for (x, v) in row.iter_mut().enumerate() {
                let (x, y) = (x as u32, y as u32);
                let d = (bed(x, y) - gray.get_pixel(x, y)[0] as f32).abs();
                *v = (d.min(DETAIL_CAP as f32) * DETAIL_SCALE as f32) as u8;
            }
        });
    let radius = (reach * 2.0 / DETAIL_BLOCK as f32).max(1.0) as u32;
    Small {
        img: box_filter(&shrink(&off, DETAIL_BLOCK), radius, radius),
        w,
        h,
    }
}

fn fine(gray: &GrayImage, reach: f32) -> Small {
    let exact = map_pixels(gray, |p| Luma([p[0] as f32]));
    let soft = gaussian_blur_f32(&exact, FINE);
    detail(gray, |x, y| soft.get_pixel(x, y)[0], reach)
}

fn levels(small: &Small) -> Vec<f32> {
    let level = |&v: &u8| v as f32 / DETAIL_SCALE as f32;
    small.img.iter().map(level).collect()
}

fn low(values: &mut [f32], q: f32) -> f32 {
    let at = (values.len() as f32 * q) as usize;
    *values.select_nth_unstable_by(at, f32::total_cmp).1
}

fn coarseness(detail: &Small, fine: &Small, rough: f32, smooth: f32) -> f32 {
    let mut ratios: Vec<f32> = levels(detail)
        .into_iter()
        .zip(levels(fine))
        .filter(|&(_, f)| f >= rough.max(GRAINLESS))
        .map(|(d, f)| d / f)
        .collect();
    if ratios.is_empty() {
        return 0.0;
    }
    let least = low(&mut ratios, 0.02);
    let sure = low(&mut ratios, 0.1) < GRAIN_SPREAD * least;
    let usual = USUAL_GRAIN.1 / smooth.hypot(USUAL_GRAIN.0);
    (GRAIN_SLACK * least).min(if sure { COARSEST * usual } else { usual })
}

fn marks(labels: &image::ImageBuffer<Luma<u32>, Vec<u32>>, seeds: &GrayImage) -> Vec<Mark> {
    let count = labels.pixels().map(|p| p[0]).max().unwrap_or(0) as usize + 1;
    let mut marks = vec![
        Mark {
            x0: u32::MAX,
            y0: u32::MAX,
            x1: 0,
            y1: 0,
            area: 0,
            seeded: false,
        };
        count
    ];
    for ((x, y, l), s) in labels.enumerate_pixels().zip(seeds.pixels()) {
        if l[0] == 0 {
            continue;
        }
        let m = &mut marks[l[0] as usize];
        m.x0 = m.x0.min(x);
        m.y0 = m.y0.min(y);
        m.x1 = m.x1.max(x);
        m.y1 = m.y1.max(y);
        m.area += 1;
        m.seeded |= s[0] == 255;
    }
    marks
}

struct Window {
    x0: u32,
    y0: u32,
    w: usize,
    away: Vec<f32>,
}

impl Window {
    fn around(m: &Mark, margin: u32, size: (u32, u32), inside: impl Fn(u32, u32) -> bool) -> Self {
        let (x0, y0) = (m.x0.saturating_sub(margin), m.y0.saturating_sub(margin));
        let (x1, y1) = (
            (m.x1 + margin).min(size.0 - 1),
            (m.y1 + margin).min(size.1 - 1),
        );
        let (w, h) = ((x1 - x0 + 1) as usize, (y1 - y0 + 1) as usize);
        let mut away = vec![f32::MAX; w * h];
        for y in 0..h {
            for x in 0..w {
                if inside(x0 + x as u32, y0 + y as u32) {
                    away[y * w + x] = 0.0;
                }
            }
        }
        const DIAGONAL: f32 = 1.4;
        for y in 0..h {
            for x in 0..w {
                let i = y * w + x;
                let mut d = away[i];
                if x > 0 {
                    d = d.min(away[i - 1] + 1.0);
                }
                if y > 0 {
                    d = d.min(away[i - w] + 1.0);
                    if x > 0 {
                        d = d.min(away[i - w - 1] + DIAGONAL);
                    }
                    if x + 1 < w {
                        d = d.min(away[i - w + 1] + DIAGONAL);
                    }
                }
                away[i] = d;
            }
        }
        for y in (0..h).rev() {
            for x in (0..w).rev() {
                let i = y * w + x;
                let mut d = away[i];
                if x + 1 < w {
                    d = d.min(away[i + 1] + 1.0);
                }
                if y + 1 < h {
                    d = d.min(away[i + w] + 1.0);
                    if x > 0 {
                        d = d.min(away[i + w - 1] + DIAGONAL);
                    }
                    if x + 1 < w {
                        d = d.min(away[i + w + 1] + DIAGONAL);
                    }
                }
                away[i] = d;
            }
        }
        Window { x0, y0, w, away }
    }

    fn spots(&self) -> impl Iterator<Item = (u32, u32, f32)> + '_ {
        self.away.iter().enumerate().map(|(i, &d)| {
            (
                self.x0 + (i % self.w) as u32,
                self.y0 + (i / self.w) as u32,
                d,
            )
        })
    }
}

impl Scene<'_> {
    fn goes_on(&self, spots: &[(f32, f32)], thick: f32, contrast: f32) -> bool {
        let n = spots.len() as f32;
        let mid = |s: &[(f32, f32)]| {
            let (x, y) = s.iter().fold((0.0, 0.0), |a, p| (a.0 + p.0, a.1 + p.1));
            (x / s.len() as f32, y / s.len() as f32)
        };
        let (cx, cy) = mid(spots);
        let (mut xx, mut xy, mut yy) = (0f32, 0f32, 0f32);
        for (x, y) in spots {
            let (dx, dy) = (x - cx, y - cy);
            xx += dx * dx / n;
            xy += dx * dy / n;
            yy += dy * dy / n;
        }
        let (sin, cos) = (0.5 * (2.0 * xy).atan2(xx - yy)).sin_cos();
        let level = |x: f32, y: f32| {
            let (w, h) = self.gray.dimensions();
            let inside = x >= 0.0 && y >= 0.0 && x < w as f32 && y < h as f32;
            inside.then(|| self.gray.get_pixel(x as u32, y as u32)[0] as f32)
        };
        [1.0, -1.0].into_iter().any(|way| {
            let along = |p: &(f32, f32)| ((p.0 - cx) * cos + (p.1 - cy) * sin) * way;
            let end = spots.iter().map(along).fold(f32::MIN, f32::max);
            let part = |from: f32, to: f32| {
                let near = |p: &&(f32, f32)| (from..=to).contains(&(end - along(p)));
                mid(&spots.iter().filter(near).copied().collect::<Vec<_>>())
            };
            let (tip, back) = (part(0.0, 0.1 * self.reach), part(0.0, 0.8 * self.reach));
            let heading = (tip.1 - back.1).atan2(tip.0 - back.0);
            (-3..=3).any(|turn| {
                let (sin, cos) = (heading + turn as f32 * 0.08).sin_cos();
                let aside = thick + 0.2 * self.reach;
                let (mut dark, mut count) = (0f32, 0f32);
                for step in (0.3 * self.reach) as u32..(1.3 * self.reach) as u32 {
                    let (x, y) = (tip.0 + step as f32 * cos, tip.1 + step as f32 * sin);
                    let beside = |by: f32| level(x - by * sin, y + by * cos);
                    if let (Some(on), Some(a), Some(b)) =
                        (level(x, y), beside(aside), beside(-aside))
                    {
                        count += 1.0;
                        if ((a + b) / 2.0 - on) / contrast > FAINT {
                            dark += 1.0;
                        }
                    }
                }
                dark > GOES_ON * count.max(1.0)
            })
        })
    }

    fn is_dust(
        &self,
        id: u32,
        m: &Mark,
        labels: &image::ImageBuffer<Luma<u32>, Vec<u32>>,
        dark: bool,
    ) -> bool {
        if m.area < 4 {
            return false;
        }
        let (bw, bh) = (m.x1 - m.x0 + 1, m.y1 - m.y0 + 1);
        let length = (bw as f32).hypot(bh as f32);
        let thick = m.area as f32 / length;
        if thick > self.reach
            || length > LONGEST * self.reach
            || (length > 2.2 * self.reach && thick > 0.5 * self.reach)
        {
            return false;
        }
        let (x, y) = (m.x0 + bw / 2, m.y0 + bh / 2);
        let grain = self.coarse * self.fine.at(x, y);
        let texture = (self.detail.at(x, y).powi(2) - grain.powi(2))
            .max(0.0)
            .sqrt();
        if texture / DETAIL_SCALE as f32 > self.limit {
            return false;
        }

        let ring = (1.5 * thick + 3.0).min(0.8 * self.reach).max(4.0).floor();
        let outer = RING_GAP + ring;
        let size = self.gray.dimensions();
        let window = Window::around(m, outer as u32, size, |x, y| {
            labels.get_pixel(x, y)[0] == id
        });
        let level = |x, y| self.gray.get_pixel(x, y)[0] as f32;

        let (mut inner, mut cx, mut cy, mut speck, mut n) = (0.0, 0.0, 0.0, [0f32; 3], 0.0);
        for (x, y, _) in window.spots().filter(|s| s.2 == 0.0) {
            inner += level(x, y);
            cx += x as f32;
            cy += y as f32;
            let p = self.photo.get_pixel(x, y).0;
            (0..3).for_each(|c| speck[c] += p[c] as f32);
            n += 1.0;
        }
        let (inner, cx, cy) = (inner / n, cx / n, cy / n);

        let mut around = Vec::new();
        let mut hidden = 0;
        let (mut bed, mut sides) = ([0f32; 3], [(0f32, 0f32); 8]);
        let mut slope = 0f32;
        for (x, y, d) in window.spots() {
            if d <= 3.0 && x > 0 && y > 0 && x + 1 < size.0 && y + 1 < size.1 {
                let gx = level(x + 1, y) - level(x - 1, y);
                let gy = level(x, y + 1) - level(x, y - 1);
                slope = slope.max(gx.hypot(gy) / 2.0);
            }
            if d <= RING_GAP || d > outer {
                continue;
            }
            if labels.get_pixel(x, y)[0] != 0 {
                hidden += 1;
                continue;
            }
            let v = level(x, y);
            around.push(v);
            let p = self.photo.get_pixel(x, y).0;
            (0..3).for_each(|c| bed[c] += p[c] as f32);
            let turn = (y as f32 - cy).atan2(x as f32 - cx) / TAU + 0.5;
            let side = &mut sides[(turn * 8.0) as usize % 8];
            side.0 += v;
            side.1 += 1.0;
        }
        if around.len() < 12 || hidden > around.len() {
            return false;
        }
        around.sort_unstable_by(f32::total_cmp);
        let count = around.len();
        let at = |q: f32| around[(count as f32 * q) as usize];
        let median = around[count / 2];
        let rough = (at(0.84) - at(0.16)) / 2.0;
        let sign = if dark { 1.0 } else { -1.0 };
        let contrast = (median - inner) * sign;
        let need = if dark { 1.0 } else { LIGHT_CONTRAST };
        if contrast < need * FLOOR || contrast < need * CONTRAST * rough {
            return false;
        }

        if length > SHORT * self.reach && length > SLIM * thick {
            let spots: Vec<_> = window
                .spots()
                .filter(|s| s.2 == 0.0)
                .map(|(x, y, _)| (x as f32, y as f32))
                .collect();
            if self.goes_on(&spots, thick, contrast * sign) {
                return false;
            }
        }

        let stray = around
            .iter()
            .filter(|&&v| {
                let d = (median - v) * sign;
                d > 0.5 * contrast || d < -contrast
            })
            .count();
        if stray as f32 > STRAY * count as f32 {
            return false;
        }

        let ratio = [0, 1, 2].map(|c| (speck[c] / n + 1.0) / (bed[c] / count as f32 + 1.0));
        let most = ratio.into_iter().fold(f32::MIN, f32::max);
        let least = ratio.into_iter().fold(f32::MAX, f32::min);
        let mean = ratio.iter().sum::<f32>() / 3.0;
        let tint = (most - least) / (1.0 - mean).abs().max(1e-3);
        // Moles and freckles are browner than dust.
        let skin = bed[0] > 1.08 * bed[1] && bed[1] > 1.05 * bed[2];
        if dark && tint > if skin { SKIN_TINT } else { TINT } {
            return false;
        }
        if !dark
            && (median < LIGHT_BED
                || tint > LIGHT_TINT
                || contrast > 0.25 * self.reach * slope.max(1e-3))
        {
            return false;
        }

        let enough = (count as f32 / 40.0).max(3.0);
        let (low, high) = sides
            .iter()
            .filter(|s| s.1 >= enough)
            .map(|s| s.0 / s.1)
            .fold((f32::MAX, f32::MIN), |(l, h), v| (l.min(v), h.max(v)));
        high - low <= LEAN * contrast
    }
}

fn offsets(m: &Mark, reach: f32) -> Vec<(i32, i32)> {
    let size = (m.x1 - m.x0 + 1).max(m.y1 - m.y0 + 1) as f32;
    let near = 4.0 + m.area as f32 / size;
    let mut out = Vec::new();
    for step in 1..=6 {
        let far = near + (size.min(2.0 * reach) + reach) * step as f32 / 5.0;
        for turn in 0..16 {
            let a = (turn as f32 + 0.5 * (step % 2) as f32) * TAU / 16.0;
            out.push((
                (far * a.cos()).round() as i32,
                (far * a.sin()).round() as i32,
            ));
        }
    }
    out
}

fn moved((x, y): Spot, (dx, dy): (i32, i32), (w, h): (u32, u32)) -> Option<Spot> {
    let (x, y) = (x.checked_add_signed(dx)?, y.checked_add_signed(dy)?);
    (x < w && y < h).then_some((x, y))
}

fn source(
    photo: &RgbImage,
    mask: &GrayImage,
    m: &Mark,
    hole: &[Spot],
    border: &[Spot],
    reach: f32,
) -> Option<(i32, i32)> {
    let size = photo.dimensions();
    let clear = |s: Spot, by| moved(s, by, size).filter(|&(x, y)| mask.get_pixel(x, y)[0] == 0);
    offsets(m, reach)
        .into_iter()
        .filter_map(|by| {
            if !hole.iter().all(|&s| clear(s, by).is_some()) {
                return None;
            }
            let (mut sum, mut squares, mut n) = ([0f32; 3], 0f32, 0f32);
            for &s in border {
                let (fx, fy) = clear(s, by)?;
                let (a, b) = (photo.get_pixel(s.0, s.1).0, photo.get_pixel(fx, fy).0);
                for c in 0..3 {
                    let d = a[c] as f32 - b[c] as f32;
                    sum[c] += d;
                    squares += d * d;
                }
                n += 1.0;
            }
            let flat = sum.iter().map(|s| s * s).sum::<f32>() / n;
            Some((by, squares - 0.75 * flat))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(by, _)| by)
}

pub(super) fn find(photo: &RgbImage) -> Vec<Patch> {
    let size = photo.dimensions();
    let (w, h) = size;
    if w.min(h) < 32 {
        return Vec::new();
    }
    let reach = (w.max(h) as f32 / PER_REACH).clamp(REACH.0, REACH.1);
    let plain = image::imageops::grayscale(photo);
    let backdrop = backdrop(&plain, reach);
    let fine = fine(&plain, reach);
    let rough = low(&mut levels(&fine), 0.2);
    let most = (reach / SMOOTH_LIMIT.1).max(SMOOTH_LIMIT.0);
    let smooth = (SMOOTH.0 + SMOOTH.1 * rough).clamp(SMOOTH_LIMIT.0, most);
    let gray = gaussian_blur_f32(&plain, smooth);
    let detail = detail(&gray, |x, y| backdrop.at(x, y), reach);
    let quiet = low(&mut levels(&detail), 0.2);
    let coarse = coarseness(&detail, &fine, rough, smooth);
    let scene = Scene {
        photo,
        gray,
        detail,
        fine,
        coarse,
        limit: (CALM * quiet).clamp(CALM_LIMIT.0, CALM_LIMIT.1),
        reach,
    };

    let grow = (reach / 15.0).round().max(1.0);
    let mut found = Vec::new();
    for dark in [true, false] {
        let sign = if dark { 1.0 } else { -1.0 };
        let mut seeds = GrayImage::new(w, h);
        seeds
            .par_chunks_mut(w as usize)
            .enumerate()
            .for_each(|(y, row)| {
                for (x, v) in row.iter_mut().enumerate() {
                    let (x, y) = (x as u32, y as u32);
                    let d = (backdrop.at(x, y) - scene.gray.get_pixel(x, y)[0] as f32) * sign;
                    if d <= SPREAD * FLOOR {
                        continue;
                    }
                    let noise = scene.detail.at(x, y) / DETAIL_SCALE as f32;
                    let grainy = (noise - GRAINY.0).max(0.0) * GRAINY.1;
                    let need = (SEED * noise + grainy).max(FLOOR);
                    *v = match d {
                        d if d > need => 255,
                        d if d > SPREAD * need => 128,
                        _ => 0,
                    };
                }
            });
        let mut spread = seeds.clone();
        spread
            .par_iter_mut()
            .for_each(|v| *v = v.min(&mut 1).to_owned());
        let labels = connected_components(&spread, Connectivity::Eight, Luma([0u8]));
        let dust: Vec<(Mark, Vec<Spot>, Vec<Spot>)> = marks(&labels, &seeds)
            .into_par_iter()
            .enumerate()
            .filter(|(id, m)| m.seeded && scene.is_dust(*id as u32, m, &labels, dark))
            .map(|(id, m)| {
                let margin = (grow + BORDER) as u32 + 1;
                let window = Window::around(&m, margin, size, |x, y| {
                    labels.get_pixel(x, y)[0] == id as u32
                });
                let within = |from: f32, to: f32| {
                    window
                        .spots()
                        .filter(|s| s.2 >= from && s.2 <= to)
                        .map(|(x, y, _)| (x, y))
                        .collect::<Vec<_>>()
                };
                let hole = within(0.0, grow + 0.5);
                (m, hole, within(grow + 0.6, grow + BORDER))
            })
            .collect();
        found.extend(dust);
    }

    let mut mask = GrayImage::new(w, h);
    for (x, y) in found.iter().flat_map(|(_, hole, _)| hole) {
        mask.put_pixel(*x, *y, Luma([255]));
    }
    found
        .into_par_iter()
        .map(|(m, hole, mut border)| {
            border.retain(|&(x, y)| mask.get_pixel(x, y)[0] == 0);
            let from = source(photo, &mask, &m, &hole, &border, reach);
            Patch { hole, border, from }
        })
        .filter(|p| !p.border.is_empty())
        .collect()
}

pub(super) fn fill<T: Channel>(img: &Buf<T>, patches: &[Patch]) -> Buf<T>
where
    Rgb<T>: Pixel<Subpixel = T>,
{
    let size = img.dimensions();
    let max: f32 = T::MAX.into();
    let read = |s: Spot, by: Option<(i32, i32)>| -> [f32; 3] {
        match by.map(|by| moved(s, by, size)) {
            Some(Some((x, y))) => img.get_pixel(x, y).0.map(Into::into),
            _ => [0.0; 3],
        }
    };
    let filled: Vec<Vec<Rgb<T>>> = patches
        .par_iter()
        .map(|p| {
            let edge: Vec<(Spot, [f32; 3])> = p
                .border
                .iter()
                .map(|&s| {
                    let (here, there) = (read(s, Some((0, 0))), read(s, p.from));
                    (s, [0, 1, 2].map(|c| here[c] - there[c]))
                })
                .collect();
            p.hole
                .iter()
                .map(|&(x, y)| {
                    let (mut sum, mut weight) = ([0f32; 3], 0f32);
                    for ((ex, ey), d) in &edge {
                        let (dx, dy) = (x as f32 - *ex as f32, y as f32 - *ey as f32);
                        let near = (dx * dx + dy * dy + 9.0).recip();
                        let near = near * near;
                        (0..3).for_each(|c| sum[c] += d[c] * near);
                        weight += near;
                    }
                    let there = read((x, y), p.from);
                    Rgb([0, 1, 2].map(|c| {
                        T::narrow((there[c] + sum[c] / weight).round().clamp(0.0, max) as u32)
                    }))
                })
                .collect()
        })
        .collect();
    let mut out = img.clone();
    for (p, pixels) in patches.iter().zip(filled) {
        for (&(x, y), v) in p.hole.iter().zip(pixels) {
            out.put_pixel(x, y, v);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: (u32, u32) = (1600, 1000);

    fn grain(x: u32, y: u32) -> f32 {
        let n = (x.wrapping_mul(73856093) ^ y.wrapping_mul(19349663)).wrapping_mul(2654435761);
        (n >> 28) as f32 - 7.5
    }

    const STRONG: f32 = 6.0;

    fn film(base: impl Fn(u32, u32) -> [f32; 3]) -> RgbImage {
        film_with(1.5, base)
    }

    fn film_with(strength: f32, base: impl Fn(u32, u32) -> [f32; 3]) -> RgbImage {
        let raw = RgbImage::from_fn(SIZE.0, SIZE.1, |x, y| {
            Rgb(base(x, y).map(|v| (v + strength * grain(x, y)).clamp(0.0, 255.0) as u8))
        });
        image::imageops::fast_blur(&raw, 0.8)
    }

    fn sky(_: u32, y: u32) -> [f32; 3] {
        let v = y as f32 / 20.0;
        [70.0 + v, 110.0 + v, 170.0 + v]
    }

    fn stain(img: &mut RgbImage, keep: [f32; 3], near: impl Fn(f32, f32) -> f32) -> GrayImage {
        let mut mask = GrayImage::new(SIZE.0, SIZE.1);
        for (x, y, p) in img.enumerate_pixels_mut() {
            let on = (1.5 - near(x as f32, y as f32)).clamp(0.0, 1.0);
            if on > 0.0 {
                (0..3).for_each(|c| p[c] = (p[c] as f32 * (1.0 - on * (1.0 - keep[c]))) as u8);
                mask.put_pixel(x, y, Luma([255]));
            }
        }
        mask
    }

    fn disc(cx: f32, cy: f32, r: f32) -> impl Fn(f32, f32) -> f32 {
        move |x, y| ((x - cx).hypot(y - cy) - r + 1.0).max(0.0)
    }

    fn apart(a: &RgbImage, b: &RgbImage, on: &GrayImage) -> f32 {
        let (mut sum, mut n) = (0.0, 0.0);
        for ((a, b), m) in a.pixels().zip(b.pixels()).zip(on.pixels()) {
            if m[0] > 0 {
                sum += (0..3).map(|c| a[c].abs_diff(b[c]) as f32).sum::<f32>() / 3.0;
                n += 1.0;
            }
        }
        sum / n
    }

    #[test]
    fn specks_of_every_size_and_hairs_go_and_the_grain_stays() {
        let clean = film(sky);
        let mut dirty = clean.clone();
        let mut marks = Vec::new();
        for (i, r) in [1.5, 3.0, 5.0].into_iter().enumerate() {
            let at = disc(300.0 + 250.0 * i as f32, 300.0, r);
            marks.push(stain(&mut dirty, [0.3; 3], at));
        }
        marks.push(stain(&mut dirty, [0.4; 3], |x, y| {
            let along = x.clamp(400.0, 470.0);
            let curve = 700.0 + ((along - 435.0) / 12.0).powi(2);
            (x - along).hypot(y - curve)
        }));
        let out = fill(&dirty, &find(&dirty));
        for (i, mark) in marks.iter().enumerate() {
            let (before, after) = (apart(&dirty, &clean, mark), apart(&out, &clean, mark));
            assert!(before > 25.0 && after < 8.0, "{i}: {before} -> {after}");
        }
        let touched = out.pixels().zip(dirty.pixels()).filter(|(a, b)| a != b);
        assert!(touched.count() < 2500);

        let spread = |img: &RgbImage| {
            let v: Vec<f32> = img
                .enumerate_pixels()
                .filter(|(x, y, _)| disc(800.0, 300.0, 5.0)(*x as f32, *y as f32) < 1.0)
                .map(|(_, _, p)| p[1] as f32)
                .collect();
            let mean = v.iter().sum::<f32>() / v.len() as f32;
            (v.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / v.len() as f32).sqrt()
        };
        assert!(
            spread(&out) > 0.5 * spread(&clean),
            "the patch is not smooth"
        );
    }

    fn poles(x: u32, y: u32) -> [f32; 3] {
        match (x % 200, y) {
            (0..=5, 400..) => [40.0, 35.0, 30.0],
            _ => sky(x, y),
        }
    }

    fn leaves(x: u32, y: u32) -> [f32; 3] {
        let v = ((x as f32 / 7.0).sin() * (y as f32 / 9.0).cos()) * 60.0;
        [80.0 + v, 100.0 + v, 60.0 + v]
    }

    fn thicket(x: u32, y: u32) -> [f32; 3] {
        let (x, y) = (x as f32, y as f32);
        let v =
            (x / 9.0 + 3.0 * (y / 41.0).sin()).sin() * (y / 11.0 + 3.0 * (x / 37.0).sin()).cos();
        let v = 70.0 * (v.abs() - 0.3).max(0.0) * v.signum();
        [70.0 + v, 90.0 + v, 60.0 + v]
    }

    fn wire(x: u32, y: u32) -> [f32; 3] {
        let hangs = 400.0 + (x as f32 / 1600.0 - 0.5).powi(2) * 300.0;
        let on = (2.0 - (y as f32 - hangs).abs()).clamp(0.0, 1.0);
        sky(x, y).map(|v| v * (1.0 - 0.3 * on))
    }

    #[test]
    fn the_picture_itself_is_left_alone() {
        for strength in [1.5, STRONG] {
            for (name, scene) in [
                ("poles against the sky", poles as fn(u32, u32) -> [f32; 3]),
                ("foliage", leaves),
                ("a thicket", thicket),
                ("a wire", wire),
            ] {
                let found = find(&film_with(strength, scene)).len();
                assert_eq!(found, 0, "{name}, grain {strength}");
            }
        }
    }

    #[test]
    fn strong_grain_does_not_hide_the_dust() {
        let clean = film_with(STRONG, sky);
        assert!(find(&clean).len() < 3, "grain is not dust");
        let mut dirty = clean.clone();
        let marks: Vec<GrayImage> = (0..12)
            .map(|i| {
                let at = disc(150.0 + 110.0 * i as f32, 500.0, 2.5 + 0.25 * i as f32);
                stain(&mut dirty, [0.3; 3], at)
            })
            .collect();
        let out = fill(&dirty, &find(&dirty));
        for (i, mark) in marks.iter().enumerate() {
            let (before, after) = (apart(&dirty, &clean, mark), apart(&out, &clean, mark));
            assert!(after < 0.5 * before, "{i}: {before} -> {after}");
        }
    }

    #[test]
    fn a_mole_stays_and_a_speck_on_the_same_skin_goes() {
        let mut skin = film(|_, _| [205.0, 160.0, 130.0]);
        stain(&mut skin, [0.65, 0.5, 0.42], disc(500.0, 500.0, 4.0));
        assert!(find(&skin).is_empty());
        stain(&mut skin, [0.4, 0.38, 0.36], disc(1000.0, 500.0, 4.0));
        assert_eq!(find(&skin).len(), 1);
    }
}
