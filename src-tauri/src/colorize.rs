//! Colourizing a black-and-white photo. A network guesses the colours of a copy
//! a few hundred pixels wide; only those colours are kept, and they are laid
//! over the photo's own lightness at full size, so the sharpness and the grain
//! of the scan stay as they are.

use image::{imageops, imageops::FilterType, GrayImage, RgbImage};
use rayon::prelude::*;

use crate::imaging::{lab_to_linear, lightness, linear_to_srgb, rgb_to_lab, srgb_lut};

/// The network works on sizes that are a multiple of this.
const MODEL_STEP: u32 = 32;

/// Long side of the copy that is looked at to tell a black-and-white photo.
const PROBE_SIDE: u32 = 192;
const BANDS: usize = 20;
const BAND_WIDTH: f32 = 100.0 / BANDS as f32;
/// How far the most colourful 1% of a photo may be from the colour its
/// lightness band has on the whole.
const MAX_SPREAD: f32 = 9.0;
/// How colourful the top 5% may be. A sunset has just one tone as well, but it is
/// no print, and strong colour is not what a toned print has.
const MAX_CHROMA: f32 = 40.0;

/// Whether a photo is black and white: grey, toned (sepia, blue-black, a print
/// that yellowed) or scanned with a cast. A toned print has one colour for each
/// lightness, so what is measured is the colour that is left once that is taken
/// away: a colour photo has plenty of it, even when it has faded, while a cast or
/// a tone has none. When in doubt it says no, as colourizing a colour photo throws
/// its real colours away.
pub fn is_black_and_white(img: &RgbImage) -> bool {
    match colour_of(img) {
        Some((spread, chroma)) => spread <= MAX_SPREAD && chroma <= MAX_CHROMA,
        None => false,
    }
}

/// How much colour a photo has: how far its most colourful 1% is from the tone, and
/// how strong the colour of its top 5% is.
fn colour_of(img: &RgbImage) -> Option<(f32, f32)> {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let shrunk;
    let probe = if w.max(h) > PROBE_SIDE {
        let (pw, ph) = fit(w, h, PROBE_SIDE, 1);
        shrunk = imageops::resize(img, pw, ph, FilterType::Triangle);
        &shrunk
    } else {
        img
    };

    let lin = srgb_lut();
    let labs: Vec<(f32, f32, f32)> = probe
        .pixels()
        .map(|p| rgb_to_lab(lin, p[0], p[1], p[2]))
        .collect();

    let mut bands = vec![(Vec::new(), Vec::new()); BANDS];
    for &(l, a, b) in &labs {
        let band = &mut bands[((l / BAND_WIDTH) as usize).min(BANDS - 1)];
        band.0.push(a);
        band.1.push(b);
    }
    // A band with next to no pixels has no tone of its own: its colour counts in full.
    let tone: Vec<(f32, f32)> = bands
        .iter_mut()
        .map(|(a, b)| {
            if a.len() < 8 {
                (0.0, 0.0)
            } else {
                (median(a), median(b))
            }
        })
        .collect();

    let mut spread: Vec<f32> = labs
        .iter()
        .map(|&(l, a, b)| {
            let (ta, tb) = tone[((l / BAND_WIDTH) as usize).min(BANDS - 1)];
            (a - ta).hypot(b - tb)
        })
        .collect();
    let mut chroma: Vec<f32> = labs.iter().map(|&(_, a, b)| a.hypot(b)).collect();
    Some((quantile(&mut spread, 0.99), quantile(&mut chroma, 0.95)))
}

fn median(v: &mut [f32]) -> f32 {
    quantile(v, 0.5)
}

fn quantile(v: &mut [f32], q: f32) -> f32 {
    v.sort_unstable_by(f32::total_cmp);
    v[((v.len() - 1) as f32 * q).round() as usize]
}

/// `w` × `h` scaled so that the long side is `side`, each side a multiple of `step`
/// and at least one.
fn fit(w: u32, h: u32, side: u32, step: u32) -> (u32, u32) {
    let scale = side as f32 / w.max(h) as f32;
    let one = |v: u32| ((v as f32 * scale / step as f32).round() as u32).max(1) * step;
    (one(w), one(h))
}

/// The size of the copy the network is given.
pub fn model_size(w: u32, h: u32, side: u32) -> (u32, u32) {
    fit(w, h, side, MODEL_STEP)
}

/// What the network is given: the photo's lightness as a grey picture of
/// `mw` × `mh`, in the three channels it expects, in 0..255. A toned print is
/// seen as the grey it would be without its tone.
pub fn model_input(img: &RgbImage, mw: u32, mh: u32) -> Vec<f32> {
    let lin = srgb_lut();
    let grey: Vec<u8> = img
        .as_raw()
        .par_chunks_exact(3)
        .map(|p| {
            let y = lin[p[0] as usize] * 0.2126
                + lin[p[1] as usize] * 0.7152
                + lin[p[2] as usize] * 0.0722;
            (linear_to_srgb(y.clamp(0.0, 1.0)) * 255.0).round() as u8
        })
        .collect();
    let grey = GrayImage::from_raw(img.width(), img.height(), grey)
        .expect("one grey value for each pixel");
    let small = imageops::resize(&grey, mw, mh, FilterType::Triangle);
    let hw = (mw * mh) as usize;
    let mut data = vec![0f32; 3 * hw];
    for (i, p) in small.pixels().enumerate() {
        let v = p[0] as f32;
        data[i] = v;
        data[hw + i] = v;
        data[2 * hw + i] = v;
    }
    data
}

/// The colours the network painted (RGB, 0..255, one plane after the other) as
/// the a and b of Lab, which is all of them that is used.
pub fn chroma_of(painted: &[f32], mw: u32, mh: u32) -> (Vec<f32>, Vec<f32>) {
    let lin = srgb_lut();
    let hw = (mw * mh) as usize;
    let byte = |v: f32| v.round().clamp(0.0, 255.0) as u8;
    (0..hw)
        .map(|i| {
            let (_, a, b) = rgb_to_lab(
                lin,
                byte(painted[i]),
                byte(painted[hw + i]),
                byte(painted[2 * hw + i]),
            );
            (a, b)
        })
        .unzip()
}

/// Where output pixel `i` of `n` falls among `m` samples: the two neighbours and
/// how far it is towards the second.
fn sample(i: usize, n: usize, m: usize) -> (usize, usize, f32) {
    let at = ((i as f32 + 0.5) * m as f32 / n as f32 - 0.5).clamp(0.0, (m - 1) as f32);
    let first = at.floor() as usize;
    (first, (first + 1).min(m - 1), at - first as f32)
}

/// A colour that fits in sRGB. One that does not, which is a saturated colour at a
/// lightness it has no room for, keeps its lightness and loses chroma instead, so
/// it is not the lightness that changes.
fn shown(l: f32, a: f32, b: f32) -> [u8; 3] {
    const SLACK: f32 = 0.0002;
    let fits = |s: f32| {
        let c = lab_to_linear(l, a * s, b * s);
        c.iter()
            .all(|v| (-SLACK..=1.0 + SLACK).contains(v))
            .then_some(c)
    };
    let c = fits(1.0).unwrap_or_else(|| {
        let (mut ok, mut over) = (0.0, 1.0);
        for _ in 0..8 {
            let mid = (ok + over) / 2.0;
            if fits(mid).is_some() {
                ok = mid;
            } else {
                over = mid;
            }
        }
        fits(ok).unwrap_or_else(|| lab_to_linear(l, 0.0, 0.0))
    });
    c.map(|v| (linear_to_srgb(v.clamp(0.0, 1.0)) * 255.0).round() as u8)
}

/// Put the colours `a` and `b`, found at `mw` × `mh`, on the photo: each pixel keeps
/// the lightness it has and gets the colour spread smoothly from the small size.
pub fn merge(img: &RgbImage, a: &[f32], b: &[f32], mw: u32, mh: u32) -> RgbImage {
    let (w, h) = (img.width() as usize, img.height() as usize);
    let (mw, mh) = (mw as usize, mh as usize);
    let lin = srgb_lut();
    let columns: Vec<_> = (0..w).map(|x| sample(x, w, mw)).collect();
    let mut out = vec![0u8; w * h * 3];
    out.par_chunks_exact_mut(w * 3)
        .zip(img.as_raw().par_chunks_exact(w * 3))
        .enumerate()
        .for_each(|(y, (dst, src))| {
            let (y0, y1, fy) = sample(y, h, mh);
            let blend = |plane: &[f32], (x0, x1, fx): (usize, usize, f32)| {
                let row = |y: usize| plane[y * mw + x0] * (1.0 - fx) + plane[y * mw + x1] * fx;
                row(y0) * (1.0 - fy) + row(y1) * fy
            };
            for (x, (px, from)) in dst.chunks_exact_mut(3).zip(src.chunks_exact(3)).enumerate() {
                let l = lightness(lin, from[0], from[1], from[2]);
                px.copy_from_slice(&shown(l, blend(a, columns[x]), blend(b, columns[x])));
            }
        });
    RgbImage::from_raw(w as u32, h as u32, out).expect("one colour for each pixel")
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    const W: u32 = 240;
    const H: u32 = 160;

    /// Lightness (0..1) of a scene with structure at every scale: a gradient, a
    /// dark disc, a bright bar, fine stripes and a little grain.
    fn scene(x: u32, y: u32) -> f32 {
        let mut v = 0.12 + 0.7 * x as f32 / W as f32;
        let (dx, dy) = (x as f32 - 70.0, y as f32 - 80.0);
        if dx * dx + dy * dy < 30.0 * 30.0 {
            v = 0.08;
        }
        if (150..190).contains(&x) && (30..120).contains(&y) {
            v = 0.95;
        }
        if x % 4 < 2 && (100..140).contains(&y) {
            v -= 0.08;
        }
        let grain = (x.wrapping_mul(73856093) ^ y.wrapping_mul(19349663)) % 7;
        (v + grain as f32 * 0.004).clamp(0.0, 1.0)
    }

    fn photo(paint: impl Fn(f32, u32, u32) -> [f32; 3]) -> RgbImage {
        RgbImage::from_fn(W, H, |x, y| {
            Rgb(paint(scene(x, y), x, y).map(|v| (v * 255.0).round().clamp(0.0, 255.0) as u8))
        })
    }

    /// The scene in one tone: `tone` is the colour of white, `k` how much of it.
    fn toned(tone: [f32; 3], k: f32) -> RgbImage {
        photo(|g, _, _| tone.map(|t| g * (1.0 + k * (t - 1.0))))
    }

    fn rainbow(saturation: f32) -> RgbImage {
        photo(|g, x, _| {
            let hue = x as f32 / W as f32 * 5.0;
            let rgb = [
                (hue - 2.0).abs() - 1.0,
                2.0 - (hue - 2.0).abs(),
                2.0 - (hue - 3.0).abs(),
            ]
            .map(|c| c.clamp(0.0, 1.0));
            rgb.map(|c| g * (1.0 - saturation + saturation * c))
        })
    }

    #[test]
    fn grey_toned_and_cast_photos_are_black_and_white() {
        let sepia = [1.07, 0.74, 0.43];
        for (what, img) in [
            ("grey", photo(|g, _, _| [g, g, g])),
            (
                "grain",
                photo(|g, x, y| {
                    let n = ((x * 31 + y * 17) % 5) as f32 - 2.0;
                    [g + n / 255.0, g - n / 255.0, g + n / 510.0]
                }),
            ),
            ("light sepia", toned(sepia, 0.4)),
            ("sepia", toned(sepia, 0.6)),
            ("blue-black", toned([0.92, 0.98, 1.08], 1.0)),
            (
                "cast",
                photo(|g, _, _| [g + 6.0 / 255.0, g, g - 6.0 / 255.0]),
            ),
            ("green cast", photo(|g, _, _| [g, g + 10.0 / 255.0, g])),
            // A print that yellowed more on one side than on the other.
            (
                "uneven",
                photo(|g, x, _| [g, g, g - 8.0 * x as f32 / W as f32 / 255.0]),
            ),
        ] {
            assert!(is_black_and_white(&img), "{what}");
        }
    }

    #[test]
    fn colour_photos_are_not_even_when_they_are_faded_or_nearly_grey() {
        // A grey street with one red coat on 3% of it.
        let coat = photo(|g, x, y| {
            if (60..110).contains(&x) && (50..72).contains(&y) {
                [0.8, 0.15, 0.15]
            } else {
                [g, g, g]
            }
        });
        for (what, img) in [
            ("colour", rainbow(1.0)),
            ("faded", rainbow(0.25)),
            ("almost grey", rainbow(0.15)),
            ("a coat on a grey street", coat),
            // One tone, but nothing a print has: the whole picture is orange.
            ("sunset", toned([1.0, 0.55, 0.15], 1.0)),
        ] {
            assert!(!is_black_and_white(&img), "{what}");
        }
        assert!(!is_black_and_white(&RgbImage::new(0, 0)));
    }

    #[test]
    fn grey_photos_are_told_at_any_size() {
        for (w, h) in [(1, 1), (7, 3), (64, 400), (2000, 30)] {
            let img = RgbImage::from_fn(w, h, |x, y| Rgb([(x * 5 + y) as u8; 3]));
            assert!(is_black_and_white(&img), "{w}x{h}");
        }
    }

    #[test]
    fn the_network_gets_a_small_copy_in_sizes_it_can_take() {
        for (w, h, side) in [
            (2000, 3000, 512),
            (3000, 2000, 512),
            (900, 687, 512),
            (40, 40, 512),
            (6000, 300, 512),
        ] {
            let (mw, mh) = model_size(w, h, side);
            assert!(
                mw % 32 == 0 && mh % 32 == 0 && mw >= 32 && mh >= 32,
                "{w}x{h}: {mw}x{mh}"
            );
            assert!(mw.max(mh) <= side + 16, "{w}x{h}: {mw}x{mh}");
        }
        assert_eq!(model_size(2000, 3000, 512), (352, 512));
        assert_eq!(model_size(300, 300, 512), (512, 512));
    }

    #[test]
    fn the_network_is_shown_the_grey_the_photo_has_in_three_channels() {
        let grey = photo(|g, _, _| [g, g, g]);
        let input = model_input(&grey, W, H);
        let hw = (W * H) as usize;
        assert_eq!(input.len(), 3 * hw);
        for (i, p) in grey.pixels().enumerate() {
            assert_eq!(input[i], p[0] as f32);
            assert_eq!(input[hw + i], input[i]);
            assert_eq!(input[2 * hw + i], input[i]);
        }
        // A tone is not shown to it: a sepia print is the grey it would be without.
        let sepia = toned([1.07, 0.74, 0.43], 0.7);
        let input = model_input(&sepia, 120, 80);
        assert_eq!(
            input[0..100],
            input[(120 * 80) as usize..(120 * 80) as usize + 100]
        );
        let lin = srgb_lut();
        let seen = &input[5 * 120..6 * 120];
        let want = sepia.get_pixel(0, 10);
        let l = lightness(lin, want[0], want[1], want[2]);
        let g = seen[0].round() as u8;
        assert!(
            (lightness(lin, g, g, g) - l).abs() < 4.0,
            "{} vs {l}",
            lightness(lin, g, g, g)
        );
    }

    #[test]
    fn what_the_network_painted_is_read_as_colour() {
        let (mw, mh) = (4u32, 2u32);
        let hw = (mw * mh) as usize;
        let mut painted = vec![0f32; 3 * hw];
        for i in 0..hw {
            let (r, g, b) = if i < 4 {
                (128.0, 128.0, 128.0)
            } else {
                (220.0, 30.0, 30.0)
            };
            painted[i] = r;
            painted[hw + i] = g;
            painted[2 * hw + i] = b;
        }
        let (a, b) = chroma_of(&painted, mw, mh);
        assert!(
            a[..4].iter().chain(&b[..4]).all(|v| v.abs() < 0.1),
            "grey has no chroma"
        );
        assert!(
            a[4..].iter().all(|&v| v > 50.0) && b[4..].iter().all(|&v| v > 30.0),
            "red is +a +b"
        );
    }

    fn lightness_of(img: &RgbImage) -> Vec<f32> {
        let lin = srgb_lut();
        img.pixels()
            .map(|p| lightness(lin, p[0], p[1], p[2]))
            .collect()
    }

    #[test]
    fn the_colours_go_on_the_full_size_lightness() {
        let grey = photo(|g, _, _| [g, g, g]);
        // Colours found at 6 × 4, some of them beyond anything sRGB can show.
        let (mw, mh) = (6u32, 4u32);
        let a: Vec<f32> = (0..24)
            .map(|i| [-60.0, 5.0, 40.0, 110.0, -20.0, 70.0][i % 6])
            .collect();
        let b: Vec<f32> = (0..24)
            .map(|i| [30.0, -50.0, 90.0, -10.0, 60.0, -90.0][(i * 5) % 6])
            .collect();
        let painted = merge(&grey, &a, &b, mw, mh);
        assert_eq!(painted.dimensions(), grey.dimensions());

        let (before, after) = (lightness_of(&grey), lightness_of(&painted));
        let worst = before
            .iter()
            .zip(&after)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0, f32::max);
        let mean = before
            .iter()
            .zip(&after)
            .map(|(x, y)| (x - y).abs())
            .sum::<f32>()
            / before.len() as f32;
        assert!(worst < 1.0, "lightness moved by {worst}");
        assert!(mean < 0.25, "lightness moved by {mean} on average");

        let lin = srgb_lut();
        let chroma: f32 = painted
            .pixels()
            .map(|p| {
                let (_, a, b) = rgb_to_lab(lin, p[0], p[1], p[2]);
                a.hypot(b)
            })
            .sum::<f32>()
            / before.len() as f32;
        assert!(chroma > 12.0, "mean chroma {chroma}");

        // The detail of the scan is the detail of the result: the stripes, the
        // disc's edge and the grain are all in the lightness it kept.
        let row = |img: &RgbImage| {
            (0..W - 1)
                .map(|x| img.get_pixel(x, 120)[1] as i32 - img.get_pixel(x + 1, 120)[1] as i32)
                .collect::<Vec<_>>()
        };
        let swing = |img: &RgbImage| row(img).iter().filter(|d| d.abs() > 6).count();
        assert!(swing(&grey) > 40);
        assert!(
            swing(&painted) >= swing(&grey) / 2,
            "{} vs {}",
            swing(&painted),
            swing(&grey)
        );
    }

    #[test]
    fn without_colours_the_photo_stays_as_it_is() {
        let grey = photo(|g, _, _| [g, g, g]);
        let none = vec![0f32; 6 * 4];
        let same = merge(&grey, &none, &none, 6, 4);
        for (p, q) in grey.pixels().zip(same.pixels()) {
            for c in 0..3 {
                assert!((p[c] as i32 - q[c] as i32).abs() <= 1, "{p:?} became {q:?}");
            }
        }
    }

    #[test]
    fn a_photo_of_one_pixel_or_a_wide_strip_takes_colours() {
        let one = RgbImage::from_pixel(1, 1, Rgb([90, 90, 90]));
        let out = merge(&one, &[30.0], &[40.0], 1, 1);
        assert_eq!(out.dimensions(), (1, 1));
        let strip = RgbImage::from_fn(500, 2, |x, _| Rgb([(x / 3) as u8; 3]));
        let out = merge(&strip, &[10.0; 8], &[-10.0; 8], 4, 2);
        assert_eq!(out.dimensions(), (500, 2));
    }
}
