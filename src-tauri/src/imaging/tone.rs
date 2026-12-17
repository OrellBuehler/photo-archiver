use image::{Pixel, Rgb};
use rayon::prelude::*;

use super::{lab_of_light, linear_to_srgb, srgb_to_linear, Buf, Channel};

const SAMPLE_SIDE: u32 = 400;
const EDGE: f32 = 0.05;
const TAIL: f32 = 0.005;
const MAX_BLACK: f32 = 0.32;
const MAX_TINT: f32 = 0.12;
const MIN_WHITE: f32 = 0.55;
const MIN_SPAN: f32 = 0.35;
const BLACK: f32 = 0.02;
const WHITE: f32 = 0.97;
const CAST_CHROMA: f32 = 30.0;
const COLOUR_CHROMA: f32 = 55.0;
const MEDIAN: (f32, f32) = (42.0, 72.0);
const VIVID: f32 = 0.12;

#[derive(Clone, Copy, Debug)]
struct Curve {
    black: f32,
    span: f32,
    gamma: f32,
}

impl Curve {
    fn level(&self, v: f32) -> f32 {
        (BLACK + (v - self.black) / self.span * (WHITE - BLACK)).clamp(0.0, 1.0)
    }

    fn at(&self, v: f32) -> f32 {
        self.level(v).powf(self.gamma)
    }
}

fn lab(p: [f32; 3]) -> (f32, f32, f32) {
    let [r, g, b] = p.map(srgb_to_linear);
    lab_of_light(r, g, b)
}

fn sample<T: Channel>(img: &Buf<T>) -> Vec<[f32; 3]>
where
    Rgb<T>: Pixel<Subpixel = T>,
{
    let (w, h) = img.dimensions();
    let (left, top) = ((w as f32 * EDGE) as u32, (h as f32 * EDGE) as u32);
    let (iw, ih) = (w - 2 * left, h - 2 * top);
    let block = iw.max(ih).div_ceil(SAMPLE_SIDE).max(1);
    let max: f32 = T::MAX.into();
    let (cols, rows) = ((iw / block).max(1), (ih / block).max(1));
    (0..cols * rows)
        .into_par_iter()
        .map(|i| {
            let (x0, y0) = (left + i % cols * block, top + i / cols * block);
            let (x1, y1) = ((x0 + block).min(w), (y0 + block).min(h));
            let mut sum = [0f32; 3];
            for y in y0..y1 {
                for x in x0..x1 {
                    let p = img.get_pixel(x, y).0;
                    for c in 0..3 {
                        let v: f32 = p[c].into();
                        sum[c] += v / max;
                    }
                }
            }
            let n = ((x1 - x0) * (y1 - y0)) as f32;
            sum.map(|s| s / n)
        })
        .collect()
}

fn quantile(mut values: Vec<f32>, q: f32) -> f32 {
    let at = ((values.len() - 1) as f32 * q).round() as usize;
    *values.select_nth_unstable_by(at, f32::total_cmp).1
}

fn curves(sample: &[[f32; 3]]) -> [Curve; 3] {
    let end = |c: usize, q: f32| quantile(sample.iter().map(|p| p[c]).collect(), q);
    let mean = |v: [f32; 3]| v.iter().sum::<f32>() / 3.0;

    let black = [0, 1, 2].map(|c| end(c, TAIL));
    let dark = mean(black);
    let black = black.map(|v| dark.min(MAX_BLACK) + (v - dark).clamp(-MAX_TINT, MAX_TINT));

    let white = [0, 1, 2].map(|c| end(c, 1.0 - TAIL));
    let (_, a, b) = lab(white);
    let cast = ((COLOUR_CHROMA - a.hypot(b)) / (COLOUR_CHROMA - CAST_CHROMA)).clamp(0.0, 1.0);
    let light = mean(white);
    let white = white.map(|v| light.max(MIN_WHITE) + (v - light) * cast);

    let span = [0, 1, 2].map(|c| (white[c] - black[c]).max(0.1));
    let widen = (MIN_SPAN / mean(span)).max(1.0);
    let mut curves = [0, 1, 2].map(|c| Curve {
        black: black[c],
        span: span[c] * widen,
        gamma: 1.0,
    });

    let levelled: Vec<[f32; 3]> = sample
        .iter()
        .map(|p| [0, 1, 2].map(|c| curves[c].level(p[c])))
        .collect();
    let (mut grey, mut weight) = ([0f64; 3], 0f64);
    for p in &levelled {
        let (l, a, b) = lab(*p);
        let k = (-(a * a + b * b) / (18.0 * 18.0) - ((l - 55.0) / 22.0).powi(2)).exp() as f64;
        for c in 0..3 {
            grey[c] += p[c] as f64 * k;
        }
        weight += k;
    }
    if weight > 0.02 * levelled.len() as f64 {
        let grey = grey.map(|g| ((g / weight) as f32).clamp(0.02, 0.98));
        let target = mean(grey);
        for (curve, g) in curves.iter_mut().zip(grey) {
            curve.gamma = 1.0 + ((target.ln() / g.ln()).clamp(0.8, 1.25) - 1.0) * 0.7;
        }
    }

    let light = levelled
        .iter()
        .map(|p| lab([0, 1, 2].map(|c| p[c].powf(curves[c].gamma))).0)
        .collect();
    let median = quantile(light, 0.5);
    let grey_of = |l: f32| linear_to_srgb(((l + 16.0) / 116.0).powi(3)).clamp(0.02, 0.98);
    let target = grey_of(median.clamp(MEDIAN.0, MEDIAN.1));
    let lift = (target.ln() / grey_of(median).ln()).clamp(0.75, 1.25);
    for curve in &mut curves {
        curve.gamma *= lift;
    }
    curves
}

fn vivid(p: [f32; 3]) -> [f32; 3] {
    let spread = p[0].max(p[1]).max(p[2]) - p[0].min(p[1]).min(p[2]);
    let k =
        1.0 + VIVID * (1.0 - (-(spread / 0.08).powi(2)).exp()) * (-(spread / 0.5).powi(2)).exp();
    let y = p[0] * 0.2126 + p[1] * 0.7152 + p[2] * 0.0722;
    p.map(|v| (y + (v - y) * k).clamp(0.0, 1.0))
}

pub(super) fn restored<T: Channel>(img: &Buf<T>) -> Option<Buf<T>>
where
    Rgb<T>: Pixel<Subpixel = T>,
{
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let levels = T::MAX.widen();
    let max = levels as f32;
    let maps = curves(&sample(img)).map(|curve| {
        (0..=levels)
            .map(|v| curve.at(v as f32 / max))
            .collect::<Vec<f32>>()
    });
    let mut out = img.clone();
    out.par_chunks_exact_mut(3).for_each(|px| {
        let p = vivid([0, 1, 2].map(|c| maps[c][px[c].widen() as usize]));
        for c in 0..3 {
            px[c] = T::narrow((p[c] * max).round() as u32);
        }
    });
    Some(out)
}

#[cfg(test)]
mod tests {
    use image::RgbImage;

    use super::*;

    fn mean(img: &RgbImage, rows: std::ops::Range<u32>) -> [f32; 3] {
        let mut sum = [0f32; 3];
        let n = (rows.len() as u32 * img.width()) as f32;
        for y in rows {
            for x in 0..img.width() {
                for (s, v) in sum.iter_mut().zip(img.get_pixel(x, y).0) {
                    *s += v as f32;
                }
            }
        }
        sum.map(|s| s / n)
    }

    fn scene(sky: [u8; 3], ground: [u8; 3]) -> RgbImage {
        RgbImage::from_fn(400, 300, |x, y| {
            if (40..120).contains(&x) && (180..260).contains(&y) {
                return Rgb([245, 245, 245]);
            }
            if (200..280).contains(&x) && (180..260).contains(&y) {
                return Rgb([12, 12, 12]);
            }
            let grain = ((x * 7 + y * 13) % 5) as u8;
            Rgb(if y < 150 { sky } else { ground }.map(|v| v - 2 + grain))
        })
    }

    #[test]
    fn a_blue_sky_stays_blue_and_grain_is_not_blown_up() {
        let img = scene([90, 130, 200], [110, 120, 90]);
        let out = restored(&img).unwrap();
        let (was, is) = (mean(&img, 0..150), mean(&out, 0..150));
        assert!(is[2] - is[0] > 0.8 * (was[2] - was[0]), "{was:?} -> {is:?}");

        let rough = |img: &RgbImage| {
            (1..400)
                .map(|x| {
                    (img.get_pixel(x, 60)[1] as f32 - img.get_pixel(x - 1, 60)[1] as f32).abs()
                })
                .sum::<f32>()
        };
        assert!(
            rough(&out) < 1.3 * rough(&img),
            "grain {} -> {}",
            rough(&img),
            rough(&out)
        );
    }

    #[test]
    fn a_cast_over_the_whole_photo_goes() {
        let img = scene([150, 150, 150], [100, 100, 100]);
        let faded = RgbImage::from_fn(400, 300, |x, y| {
            let p = img.get_pixel(x, y);
            Rgb([60 + p[0] / 2 + p[0] / 5, 40 + p[1] / 2, 30 + p[2] / 2])
        });
        let out = restored(&faded).unwrap();
        for rows in [0..150, 150..300] {
            let [r, g, b] = mean(&out, rows);
            assert!((r - g).abs() < 8.0 && (g - b).abs() < 8.0, "{r} {g} {b}");
        }
    }

    #[test]
    fn a_sunset_stays_warm() {
        let img = RgbImage::from_fn(400, 300, |_, y| {
            if y > 230 {
                Rgb([14, 8, 5])
            } else {
                Rgb([200 + (y / 5) as u8, 70 + (y / 3) as u8, 30])
            }
        });
        let [r, _, b] = mean(&restored(&img).unwrap(), 0..230);
        assert!(r - b > 130.0, "red {r}, blue {b}");
    }

    #[test]
    fn a_photo_of_one_colour_or_one_pixel_does_not_break() {
        for (w, h) in [(1, 1), (3, 200), (60, 40)] {
            let out = restored(&RgbImage::from_pixel(w, h, Rgb([128, 128, 128]))).unwrap();
            let [r, g, b] = out.get_pixel(0, 0).0;
            assert!(r == g && g == b && (80..=190).contains(&r), "{r} {g} {b}");
        }
    }
}
