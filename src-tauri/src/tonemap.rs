//! Deep colour (10 bits and more) brought down to the 8-bit sRGB the rest of the
//! app works in.
//!
//! Plain deep SDR is only scaled. HDR photos, which is what a camera calls
//! "HLG" or "PQ", are rebuilt as light first: the page is white at 203 cd/m²
//! (ITU-R BT.2408), so that is 1.0 here. Up to three quarters of that nothing is
//! changed, and what is brighter, up to 1000 cd/m², is folded into what is left of
//! the range, by the largest of the three colours so that hues stay. Then the
//! colours of the file (BT.2020, Display P3) are brought into sRGB.

use rayon::prelude::*;

/// The white of a page, and the brightest light kept, in cd/m².
const PAGE_WHITE: f32 = 203.0;
const PEAK: f32 = 1000.0;
/// Light up to this much of the page's white is left as it is.
const KNEE: f32 = 0.75;
/// How finely light is put back into sRGB steps.
const STEPS: usize = 8192;

const PQ: u16 = 16;
const HLG: u16 = 18;

/// Linear BT.2020 and linear P3 (D65) as linear sRGB.
const BT2020_TO_SRGB: [[f32; 3]; 3] = [
    [1.660_491, -0.587_641_1, -0.072_849_86],
    [-0.124_550_47, 1.132_899_9, -0.008_349_42],
    [-0.018_150_76, -0.100_578_9, 1.118_729_7],
];
const P3_TO_SRGB: [[f32; 3]; 3] = [
    [1.224_940_2, -0.224_940_18, 0.0],
    [-0.042_056_955, 1.042_056_9, 0.0],
    [-0.019_637_555, -0.078_636_04, 1.098_273_6],
];

/// Whether the transfer characteristics (H.273) are those of an HDR photo.
pub(crate) fn is_hdr(transfer: u16) -> bool {
    matches!(transfer, PQ | HLG)
}

/// SMPTE ST 2084 for a signal from 0 to 1: light in cd/m².
fn pq_light(signal: f32) -> f32 {
    const M1: f32 = 2610.0 / 16384.0;
    const M2: f32 = 2523.0 / 4096.0 * 128.0;
    const C1: f32 = 3424.0 / 4096.0;
    const C2: f32 = 2413.0 / 4096.0 * 32.0;
    const C3: f32 = 2392.0 / 4096.0 * 32.0;
    let p = signal.powf(1.0 / M2);
    10_000.0 * ((p - C1).max(0.0) / (C2 - C3 * p)).powf(1.0 / M1)
}

/// ARIB STD-B67 for a signal from 0 to 1: the light of the scene, from 0 to 1.
fn hlg_scene(signal: f32) -> f32 {
    const A: f32 = 0.178_832_77;
    const B: f32 = 0.284_668_92;
    const C: f32 = 0.559_910_7;
    if signal <= 0.5 {
        signal * signal / 3.0
    } else {
        (((signal - C) / A).exp() + B) / 12.0
    }
}

fn srgb_light(signal: f32) -> f32 {
    if signal <= 0.04045 {
        signal / 12.92
    } else {
        ((signal + 0.055) / 1.055).powf(2.4)
    }
}

fn srgb_signal(light: f32) -> f32 {
    if light <= 0.003_130_8 {
        light * 12.92
    } else {
        1.055 * light.powf(1.0 / 2.4) - 0.055
    }
}

/// Light, as a share of the page's white, folded into what an SDR screen shows:
/// as it was up to the knee, then slower and slower up to the peak.
fn fold(light: f32) -> f32 {
    if light <= KNEE {
        return light;
    }
    let top = PEAK / PAGE_WHITE;
    let a = (top - 1.0) / (1.0 - KNEE);
    let s = ((light - KNEE) / (top - KNEE)).min(1.0);
    KNEE + (1.0 - KNEE) * s * (1.0 + a) / (1.0 + a * s)
}

/// 16-bit RGB samples (native endian, `width` pixels to a row) as 8-bit sRGB.
/// `primaries` and `transfer` are the codes of the file's colour description.
pub(crate) fn to_srgb8(width: usize, samples: &[u8], primaries: u16, transfer: u16) -> Vec<u8> {
    let sample = |i: usize| u16::from_ne_bytes([samples[2 * i], samples[2 * i + 1]]);
    // The primaries are H.273's: 9 is BT.2020, 11 and 12 are the two P3s. Anything
    // else is taken to be sRGB's own.
    let matrix = match primaries {
        9 => Some(BT2020_TO_SRGB),
        11 | 12 => Some(P3_TO_SRGB),
        _ => None,
    };
    let mut out = vec![0u8; samples.len() / 2];
    if !is_hdr(transfer) && matrix.is_none() {
        out.par_iter_mut()
            .enumerate()
            .for_each(|(i, o)| *o = ((sample(i) as u32 * 255 + 32767) / 65535) as u8);
        return out;
    }

    // What a sample means as light, as a share of the page's white. For HLG that is
    // the light of the scene, which the screen's gamma still has to be put on (below).
    let light: Vec<f32> = (0..=u16::MAX)
        .map(|v| {
            let signal = v as f32 / 65535.0;
            match transfer {
                PQ => pq_light(signal) / PAGE_WHITE,
                HLG => hlg_scene(signal),
                _ => srgb_light(signal),
            }
        })
        .collect();
    let back: Vec<u8> = (0..STEPS)
        .map(|i| (srgb_signal(i as f32 / (STEPS - 1) as f32) * 255.0 + 0.5) as u8)
        .collect();
    let put = |l: f32| back[(l.clamp(0.0, 1.0) * (STEPS - 1) as f32 + 0.5) as usize];

    out.par_chunks_mut(3 * width)
        .enumerate()
        .for_each(|(y, row)| {
            for (x, o) in row.chunks_exact_mut(3).enumerate() {
                let at = 3 * (y * width + x);
                let mut c = [0, 1, 2].map(|k| light[sample(at + k) as usize]);
                if transfer == HLG {
                    // The display's gamma for a 1000 cd/m² screen: 1.2 on the
                    // luminance (BT.2100), which is BT.2020's.
                    let y = 0.2627 * c[0] + 0.678 * c[1] + 0.0593 * c[2];
                    let gain = y.powf(0.2) * PEAK / PAGE_WHITE;
                    c = c.map(|v| v * gain);
                }
                if is_hdr(transfer) {
                    let top = c[0].max(c[1]).max(c[2]);
                    if top > KNEE {
                        let k = fold(top) / top;
                        c = c.map(|v| v * k);
                    }
                }
                if let Some(m) = &matrix {
                    c = [0, 1, 2].map(|r| m[r][0] * c[0] + m[r][1] * c[1] + m[r][2] * c[2]);
                }
                o.copy_from_slice(&c.map(&put));
            }
        });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(rgb: [f32; 3], primaries: u16, transfer: u16) -> [u8; 3] {
        let samples: Vec<u8> = rgb
            .iter()
            .flat_map(|v| ((v * 65535.0).round() as u16).to_ne_bytes())
            .collect();
        let out = to_srgb8(1, &samples, primaries, transfer);
        [out[0], out[1], out[2]]
    }

    #[test]
    fn the_transfer_curves_hit_their_published_anchors() {
        // BT.2408: the white of a page is 58% of a PQ signal and 75% of an HLG one.
        assert!(
            (pq_light(0.5807) - 203.0).abs() < 2.0,
            "{}",
            pq_light(0.5807)
        );
        assert!(pq_light(0.0) < 0.001);
        assert!((pq_light(1.0) - 10_000.0).abs() < 1.0);
        let hlg = hlg_scene(0.75);
        assert!((1000.0 * hlg.powf(0.2) * hlg - 203.0).abs() < 2.0);
        assert!((hlg_scene(1.0) - 1.0).abs() < 0.001);
        assert!((hlg_scene(0.5) - 1.0 / 12.0).abs() < 0.001);
        for v in [0.0, 0.01, 0.2, 0.5, 0.9, 1.0] {
            assert!((srgb_light(srgb_signal(v)) - v).abs() < 1e-4);
        }
    }

    #[test]
    fn what_is_not_bright_is_kept_and_what_is_brighter_is_folded() {
        assert_eq!(fold(0.5), 0.5);
        assert_eq!(fold(KNEE), KNEE);
        // Continuous at the knee, rising, and not past white even far above the peak.
        assert!(fold(KNEE + 0.001) - KNEE < 0.0011);
        let mut last = 0.0;
        for i in 0..400 {
            let f = fold(i as f32 * 0.02);
            assert!(f >= last && f <= 1.0, "{i}: {f}");
            last = f;
        }
        assert_eq!(fold(PEAK / PAGE_WHITE), 1.0);
        assert_eq!(fold(50.0), 1.0);
        // The page's own white stays bright but leaves room above it.
        let page = fold(1.0);
        assert!(page > 0.85 && page < 0.95, "{page}");
    }

    #[test]
    fn plain_deep_colour_is_scaled_and_nothing_else() {
        for transfer in [1, 13, 14] {
            assert_eq!(one([0.0, 0.0, 0.0], 1, transfer), [0, 0, 0]);
            assert_eq!(one([1.0, 1.0, 1.0], 1, transfer), [255, 255, 255]);
            assert_eq!(one([0.5, 0.2, 0.9], 1, transfer), [128, 51, 230]);
        }
        // No primaries given is the same.
        assert_eq!(one([0.5, 0.2, 0.9], 2, 2), [128, 51, 230]);
    }

    #[test]
    fn a_pq_photo_keeps_its_midtones_and_folds_its_highlights() {
        let grey = |nits: f32| {
            let s = (0..=1000)
                .map(|i| i as f32 / 1000.0)
                .min_by(|a, b| {
                    (pq_light(*a) - nits)
                        .abs()
                        .total_cmp(&(pq_light(*b) - nits).abs())
                })
                .unwrap();
            one([s, s, s], 9, PQ)
        };
        // 92 cd/m² is under the knee: 0.45 of the page's white, as sRGB.
        let mid = grey(92.0);
        assert!(mid[0].abs_diff(179) <= 3, "{mid:?}");
        assert!(mid[0] == mid[1] && mid[1] == mid[2], "{mid:?}");
        // The white of a page is bright with room to spare, a 1000 cd/m² sky is white.
        let page = grey(203.0);
        assert!(page[0] > 230 && page[0] < 250, "{page:?}");
        assert_eq!(grey(1000.0), [255, 255, 255]);
        assert_eq!(grey(4000.0), [255, 255, 255]);
        assert_eq!(grey(0.0), [0, 0, 0]);
        // Brighter in, brighter out.
        let lights: Vec<u8> = [5.0, 20.0, 50.0, 92.0, 150.0, 203.0, 400.0, 1000.0]
            .iter()
            .map(|&n| grey(n)[0])
            .collect();
        assert!(lights.windows(2).all(|w| w[0] < w[1]), "{lights:?}");
    }

    #[test]
    fn a_pq_colour_outside_srgb_is_clipped_to_the_edge_of_it() {
        // BT.2020 red at 100 cd/m²: far more red than sRGB has, so green and blue go to 0.
        let red = one([0.508, 0.0, 0.0], 9, PQ);
        assert!(red[0] > 220 && red[1] == 0 && red[2] == 0, "{red:?}");
        // The same signal as BT.709 primaries is not stretched.
        let plain = one([0.508, 0.0, 0.0], 1, PQ);
        assert!(plain[0] > 175 && plain[0] < 195, "{plain:?}");
    }

    #[test]
    fn an_hlg_photo_puts_the_page_white_at_three_quarters() {
        let grey = |s: f32| one([s, s, s], 9, HLG);
        // 0.5 is 51 cd/m² on a 1000 cd/m² screen: 0.25 of the page's white.
        let mid = grey(0.5);
        assert!(mid[0].abs_diff(137) <= 3, "{mid:?}");
        let page = grey(0.75);
        assert!(page[0] > 230 && page[0] < 250, "{page:?}");
        assert_eq!(grey(1.0), [255, 255, 255]);
        assert_eq!(grey(0.0), [0, 0, 0]);
    }

    #[test]
    fn p3_without_a_profile_is_stretched_into_srgb() {
        // P3 red is more red than sRGB can show.
        let red = one([1.0, 0.0, 0.0], 12, 13);
        assert_eq!(red, [255, 0, 0]);
        // A mild colour keeps its hue and gets a little stronger.
        let mild = one([0.8, 0.5, 0.4], 12, 13);
        assert!(mild[0] > 204 && mild[1] < 128 && mild[2] < 102, "{mild:?}");
        // Greys stay grey.
        let grey = one([0.4, 0.4, 0.4], 12, 13);
        assert!(
            grey[0].abs_diff(grey[1]) <= 1 && grey[1].abs_diff(grey[2]) <= 1,
            "{grey:?}"
        );
    }

    #[test]
    fn every_row_is_converted_and_none_is_mixed_up() {
        // Two rows of different greys, three pixels wide.
        let (w, h) = (3, 2);
        let samples: Vec<u8> = (0..w * h * 3)
            .flat_map(|i| ((i / 3) as u16 * 9000).to_ne_bytes())
            .collect();
        let out = to_srgb8(w, &samples, 9, PQ);
        assert_eq!(out.len(), w * h * 3);
        let lumas: Vec<u8> = out.chunks(3).map(|p| p[0]).collect();
        assert!(lumas.windows(2).all(|p| p[0] <= p[1]), "{lumas:?}");
        assert_eq!(lumas[0], 0);
    }
}
