//! What an 8-bit photo comes out as, step by step, pinned to what it came out as
//! before 16-bit photos were handled. Each step runs on a small synthetic photo
//! filed as a PNG, and its result is held against a hash of every pixel (where the
//! step is integer arithmetic) or against a grid of sampled pixels (where it is
//! float arithmetic, which a platform's maths library may round differently by a
//! level here and there).

use super::*;
use crate::negative::testing as film;

/// FNV-1a over the pixels.
fn hash(img: &RgbImage) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for b in img.as_raw() {
        h = (h ^ *b as u64).wrapping_mul(0x100000001b3);
    }
    h
}

/// Pixels on a 6×5 grid, spread over the photo.
fn grid(img: &RgbImage) -> Vec<u8> {
    let (w, h) = img.dimensions();
    let mut out = Vec::new();
    for j in 0..5 {
        for i in 0..6 {
            out.extend_from_slice(&img.get_pixel((w - 1) * i / 5, (h - 1) * j / 4).0);
        }
    }
    out
}

#[derive(Clone, Copy)]
enum Kind {
    /// Integer arithmetic: every pixel is as it was.
    Exact,
    /// Float arithmetic: the sampled pixels are as they were, to a level or two.
    Float,
}

/// Hold `img` against what `name` was pinned as. With `PA_DUMP_PINS` set, the
/// rows to put in `EXACT` and `FLOAT` are printed instead.
fn pinned(name: &str, kind: Kind, img: &RgbImage) {
    let size = img.dimensions();
    if std::env::var_os("PA_DUMP_PINS").is_some() {
        match kind {
            Kind::Exact => println!("EXACT    ({name:?}, {size:?}, {:#x}),", hash(img)),
            Kind::Float => println!("FLOAT    ({name:?}, {size:?}, &{:?}),", grid(img)),
        }
        return;
    }
    match kind {
        Kind::Exact => {
            let (_, want_size, want) = EXACT
                .iter()
                .find(|p| p.0 == name)
                .unwrap_or_else(|| panic!("{name} is not pinned"));
            assert_eq!(size, *want_size, "{name}: size");
            assert_eq!(hash(img), *want, "{name}: pixels");
        }
        Kind::Float => {
            let (_, want_size, samples) = FLOAT
                .iter()
                .find(|p| p.0 == name)
                .unwrap_or_else(|| panic!("{name} is not pinned"));
            assert_eq!(size, *want_size, "{name}: size");
            for (i, (got, want)) in grid(img).into_iter().zip(samples.iter()).enumerate() {
                assert!(
                    (got as i32 - *want as i32).abs() <= 2,
                    "{name}: sample {i} is {got}, was {want}"
                );
            }
        }
    }
}

fn noise(x: u32, y: u32, c: u32) -> i32 {
    let h = x.wrapping_mul(73856093) ^ y.wrapping_mul(19349663) ^ c.wrapping_mul(83492791);
    ((h.wrapping_mul(2654435761) >> 20) % 9) as i32 - 4
}

/// A photo-like scene: smooth colour with some grain and a few edges.
pub(super) fn scene(w: u32, h: u32) -> RgbImage {
    RgbImage::from_fn(w, h, |x, y| {
        let (fx, fy) = (x as i32 * 255 / w as i32, y as i32 * 255 / h as i32);
        let mut p = [
            60 + fx / 2 + (fy / 6),
            50 + fy / 2 + (fx / 7),
            70 + (fx + fy) / 5,
        ];
        if (w / 3..w / 2).contains(&x) && (h / 4..h / 2).contains(&y) {
            p = [200, 170, 90];
        }
        if x > w * 2 / 3 && y > h / 2 {
            p = [40, 60, 120];
        }
        Rgb([0, 1, 2].map(|c| (p[c as usize] + noise(x, y, c)).clamp(0, 255) as u8))
    })
}

/// Run `step` on `img` filed as `<name>.png` and read the result back.
pub(super) fn through(
    name: &str,
    img: &RgbImage,
    step: impl FnOnce(&Path) -> Result<()>,
) -> RgbImage {
    let dir = crate::faces::Scratch::new(&format!("pins_{name}"));
    let path = dir.join("photo.png");
    save_rgb(img, &path).unwrap();
    step(&path).unwrap();
    open_rgb(&path).unwrap()
}

/// A print on white paper with a margin, and specks of dust on it.
pub(super) fn print_with_dust() -> RgbImage {
    let mut img = RgbImage::from_pixel(260, 200, Rgb([250, 250, 248]));
    let inner = scene(200, 150);
    image::imageops::replace(&mut img, &inner, 30, 25);
    for (x, y) in [(80, 70), (140, 100), (181, 60), (60, 150), (200, 140)] {
        img.put_pixel(x, y, Rgb([10, 10, 10]));
        img.put_pixel(x + 1, y, Rgb([12, 12, 12]));
    }
    img.put_pixel(100, 120, Rgb([255, 255, 255]));
    img
}

/// A print lying crooked on a bed: red left half, blue right half.
pub(super) fn crooked_print(degrees: f32) -> RgbImage {
    let mut bed = RgbImage::from_pixel(600, 480, Rgb([252, 252, 250]));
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
    rotate_about_center(
        &bed,
        degrees.to_radians(),
        Interpolation::Bilinear,
        Border::Constant(Rgb([252, 252, 250])),
    )
}

/// A faded photo with a yellow cast: narrow tones, and everything warm.
pub(super) fn faded() -> RgbImage {
    let img = scene(240, 180);
    RgbImage::from_fn(240, 180, |x, y| {
        let p = img.get_pixel(x, y);
        Rgb([90 + p[0] / 3 + 18, 85 + p[1] / 3 + 10, 80 + p[2] / 3])
    })
}

#[test]
fn rotating_and_orienting_move_pixels_and_change_none() {
    let img = scene(61, 43);
    pinned(
        "rotate cw",
        Kind::Exact,
        &through("rot_cw", &img, |p| rotate(p, true)),
    );
    pinned(
        "rotate ccw",
        Kind::Exact,
        &through("rot_ccw", &img, |p| rotate(p, false)),
    );
    for o in 2..=8u16 {
        pinned(
            &format!("orientation {o}"),
            Kind::Exact,
            &apply_orientation(img.clone(), o),
        );
    }
    for turn in 1..=3 {
        let dir = crate::faces::Scratch::new("pins_turned");
        let path = dir.join("photo.png");
        save_rgb(&img, &path).unwrap();
        pinned(
            &format!("turned {turn}"),
            Kind::Exact,
            &open_turned(&path, turn).unwrap(),
        );
    }
}

#[test]
fn cropping_and_straightening() {
    pinned(
        "crop margin",
        Kind::Exact,
        &through("crop_margin", &print_with_dust(), crop),
    );
    pinned(
        "crop crooked 4",
        Kind::Float,
        &through("crop_crooked", &crooked_print(4.0), crop),
    );
    let mut black = RgbImage::from_pixel(400, 300, Rgb([0, 0, 0]));
    for y in 90..210 {
        for x in 120..280 {
            black.put_pixel(x, y, Rgb([185, 180, 175]));
        }
    }
    pinned(
        "crop black",
        Kind::Exact,
        &through("crop_black", &black, crop),
    );

    let mut lines = RgbImage::from_pixel(640, 480, Rgb([225, 220, 210]));
    tests_draw_lines(&mut lines, &[3.0; 12]);
    pinned("deskew 3", Kind::Float, &through("deskew", &lines, deskew));
}

/// What the tests of `imaging` use to draw lean lines.
pub(super) fn tests_draw_lines(img: &mut RgbImage, angles: &[f32]) {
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

#[test]
fn cropping_by_hand() {
    let img = scene(200, 150);
    let rect = |x, y, w, h| CropRect { x, y, w, h };
    pinned(
        "hand straight",
        Kind::Exact,
        &through("hand_straight", &img, |p| {
            crop_by_hand(p, 0.0, rect(0.1, 0.2, 0.6, 0.5))
        }),
    );
    pinned(
        "hand turned",
        Kind::Float,
        &through("hand_turned", &img, |p| {
            crop_by_hand(p, 3.5, rect(0.1, 0.1, 0.8, 0.8))
        }),
    );
}

#[test]
fn removing_dust() {
    pinned(
        "dust",
        Kind::Float,
        &through("dust", &print_with_dust(), remove_dust),
    );
}

#[test]
fn restoring_colour() {
    pinned(
        "restore faded",
        Kind::Float,
        &through("restore", &faded(), restore_color),
    );
    pinned(
        "restore plain",
        Kind::Float,
        &through("restore_plain", &scene(240, 180), restore_color),
    );
}

#[test]
fn inverting_a_negative() {
    let positive = scene(240, 180);
    let scan = film::scan(&positive, &film::C41, film::Around::Holder, false);
    pinned(
        "negative c41",
        Kind::Float,
        &through("negative", &scan.img, crate::negative::invert),
    );
}

/// `(name, size, hash of every pixel)`.
const EXACT: &[(&str, (u32, u32), u64)] = &[
    ("crop black", (158, 118), 0x156ca89487ee4d25),
    ("crop margin", (198, 148), 0x1b8780e3ec5b957d),
    ("hand straight", (120, 75), 0xaf156654fb7e4521),
    ("orientation 2", (61, 43), 0xac26f454f125a772),
    ("orientation 3", (61, 43), 0x782ee2c208807b76),
    ("orientation 4", (61, 43), 0xb35ef9c260348c9a),
    ("orientation 5", (43, 61), 0x15f2f817dd8c7cda),
    ("orientation 6", (43, 61), 0x3e46993bf8cc495e),
    ("orientation 7", (43, 61), 0x13f81ecaadc9363a),
    ("orientation 8", (43, 61), 0x7386a861c2e09bee),
    ("rotate ccw", (43, 61), 0x7386a861c2e09bee),
    ("rotate cw", (43, 61), 0x3e46993bf8cc495e),
    ("turned 1", (43, 61), 0x3e46993bf8cc495e),
    ("turned 2", (61, 43), 0x782ee2c208807b76),
    ("turned 3", (43, 61), 0x7386a861c2e09bee),
];

/// `(name, size, samples on a grid)`.
const FLOAT: &[(&str, (u32, u32), &[u8])] = &[
    (
        "dust",
        (260, 200),
        &[
            250, 250, 248, 250, 250, 248, 250, 250, 248, 250, 250, 248, 250, 250, 248, 250, 250,
            248, 250, 250, 248, 76, 69, 81, 115, 84, 94, 149, 94, 110, 181, 101, 124, 250, 250,
            248, 250, 250, 248, 95, 116, 100, 197, 170, 86, 161, 136, 128, 189, 141, 143, 250, 250,
            248, 250, 250, 248, 111, 157, 117, 139, 167, 130, 170, 179, 139, 41, 61, 124, 250, 250,
            248, 250, 250, 248, 250, 250, 248, 250, 250, 248, 250, 250, 248, 250, 250, 248, 250,
            250, 248,
        ],
    ),
    (
        "crop crooked 4",
        (357, 238),
        &[
            170, 60, 50, 170, 60, 50, 170, 60, 50, 50, 80, 160, 50, 80, 160, 50, 80, 160, 170, 60,
            50, 170, 60, 50, 170, 60, 50, 50, 80, 160, 50, 80, 160, 50, 80, 160, 170, 60, 50, 170,
            60, 50, 170, 60, 50, 50, 80, 160, 50, 80, 160, 50, 80, 160, 170, 60, 50, 170, 60, 50,
            170, 60, 50, 50, 80, 160, 50, 80, 160, 50, 80, 160, 170, 60, 50, 170, 60, 50, 170, 60,
            50, 50, 80, 160, 50, 80, 160, 50, 80, 160,
        ],
    ),
    (
        "deskew 3",
        (617, 448),
        &[
            225, 220, 210, 225, 220, 210, 225, 220, 210, 225, 220, 210, 225, 220, 210, 225, 220,
            210, 225, 220, 210, 225, 220, 210, 225, 220, 210, 225, 220, 210, 225, 220, 210, 225,
            220, 210, 225, 220, 210, 225, 220, 210, 225, 220, 210, 225, 220, 210, 225, 220, 210,
            225, 220, 210, 225, 220, 210, 225, 220, 210, 225, 220, 210, 225, 220, 210, 225, 220,
            210, 225, 220, 210, 169, 165, 158, 225, 220, 210, 225, 220, 210, 225, 220, 210, 225,
            220, 210, 225, 220, 210,
        ],
    ),
    (
        "hand turned",
        (160, 120),
        &[
            75, 66, 80, 96, 71, 88, 117, 79, 93, 132, 80, 103, 155, 84, 108, 174, 87, 117, 88, 97,
            91, 105, 97, 95, 199, 169, 93, 142, 102, 109, 159, 107, 120, 180, 111, 122, 94, 122,
            99, 108, 125, 106, 135, 126, 116, 154, 131, 123, 174, 132, 133, 187, 141, 138, 105,
            140, 112, 120, 148, 119, 138, 148, 123, 161, 154, 135, 42, 61, 120, 39, 59, 121, 109,
            170, 120, 130, 176, 130, 152, 180, 140, 175, 180, 142, 38, 58, 119, 41, 59, 122,
        ],
    ),
    (
        "negative c41",
        (328, 268),
        &[
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 99, 95, 142, 150, 106,
            151, 188, 123, 193, 235, 133, 208, 0, 0, 0, 0, 0, 0, 125, 164, 179, 255, 238, 156, 207,
            190, 225, 255, 202, 244, 0, 0, 0, 0, 0, 0, 141, 230, 208, 184, 238, 234, 229, 255, 255,
            55, 91, 200, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ],
    ),
    (
        "restore faded",
        (240, 180),
        &[
            96, 83, 101, 123, 87, 112, 141, 92, 124, 157, 102, 139, 175, 107, 151, 199, 112, 166,
            109, 109, 111, 125, 119, 122, 146, 119, 134, 167, 123, 154, 185, 131, 165, 201, 141,
            177, 115, 135, 125, 133, 145, 141, 205, 188, 125, 169, 160, 176, 188, 159, 184, 206,
            167, 200, 117, 164, 148, 140, 171, 155, 162, 176, 175, 179, 181, 187, 81, 93, 169, 81,
            93, 173, 127, 192, 166, 143, 200, 170, 166, 207, 190, 187, 212, 206, 81, 90, 169, 86,
            88, 165,
        ],
    ),
    (
        "restore plain",
        (240, 180),
        &[
            36, 0, 0, 84, 0, 8, 118, 12, 45, 150, 32, 84, 184, 43, 112, 230, 58, 160, 59, 44, 2,
            88, 65, 38, 130, 68, 76, 170, 79, 123, 204, 93, 158, 237, 113, 185, 67, 101, 48, 103,
            121, 96, 243, 214, 57, 176, 153, 185, 213, 152, 214, 250, 170, 249, 73, 162, 116, 117,
            181, 132, 160, 187, 183, 196, 199, 214, 7, 13, 160, 6, 12, 166, 98, 223, 161, 125, 240,
            174, 171, 255, 223, 210, 255, 255, 4, 10, 156, 16, 4, 153,
        ],
    ),
];
