//! Every step on photos with 16 bits per channel.
//!
//! A 16-bit photo here is an 8-bit one made by `pins` with every level `v` turned
//! into `257 · v` and a little under 128 added on top, which does not change
//! what it reduces to. So what a step does to it can be held against what the same
//! step does to the 8-bit photo, and what it keeps of the low bits can be seen.

use super::deep::{reduce, testing::temp};
use super::pins::{crooked_print, faded, print_with_dust, scene, tests_draw_lines};
use super::*;
use crate::models::CropRect;

/// `img` with 16 bits per channel, which reduces to `img` again.
pub(super) fn deepen(img: &RgbImage) -> Rgb16Image {
    Rgb16Image::from_fn(img.width(), img.height(), |x, y| {
        let p = img.get_pixel(x, y);
        Rgb([0, 1, 2].map(|c| {
            (p[c as usize] as u16 * 257).saturating_add(((x * 7 + y * 13 + c * 5) % 100) as u16)
        }))
    })
}

fn sixteen(photo: Photo) -> Rgb16Image {
    match photo {
        Photo::Sixteen(img) => img,
        Photo::Eight(_) => panic!("the photo has only 8 bits"),
    }
}

/// Run `step` on `img` filed as `<name>.<ext>`, and read back what it made of it,
/// which must still have 16 bits.
fn through16(
    name: &str,
    ext: &str,
    img: &Rgb16Image,
    step: impl FnOnce(&Path) -> Result<()>,
) -> Rgb16Image {
    let dir = temp(&format!("steps_{name}"));
    let path = dir.join(format!("photo.{ext}"));
    save_photo(&Photo::Sixteen(img.clone()), &path).unwrap();
    step(&path).unwrap();
    assert_eq!(bits_per_channel(&path).unwrap(), 16, "{name}: {ext}");
    sixteen(open_photo(&path).unwrap())
}

/// How far two photos are from each other at most, in levels of the second.
fn most_apart(a: &RgbImage, b: &RgbImage) -> i32 {
    assert_eq!(a.dimensions(), b.dimensions(), "size");
    a.as_raw()
        .iter()
        .zip(b.as_raw())
        .map(|(x, y)| (*x as i32 - *y as i32).abs())
        .max()
        .unwrap_or(0)
}

/// What the 16-bit run of a step made of `img` is, reduced to 8 bits, held
/// against what the 8-bit run made of the 8-bit photo: the same size, and no
/// pixel more than `slack` levels away.
fn like_eight_bit(
    name: &str,
    img: &RgbImage,
    slack: i32,
    step: impl Fn(&Path) -> Result<()> + Copy,
) -> Rgb16Image {
    let eight = super::pins::through(&format!("{name}_8"), img, step);
    let deep = deepen(img);
    let mut out = None;
    for ext in ["tif", "png"] {
        let got = through16(name, ext, &deep, step);
        let apart = most_apart(&reduce(&got), &eight);
        assert!(
            apart <= slack,
            "{name} ({ext}): the 16-bit run is {apart} levels from the 8-bit one"
        );
        out = Some(got);
    }
    out.unwrap()
}

#[test]
fn turning_a_16_bit_photo_moves_every_bit() {
    let img = deepen(&scene(61, 43));
    for (clockwise, want) in [
        (true, image::imageops::rotate90(&img)),
        (false, image::imageops::rotate270(&img)),
    ] {
        for ext in ["tif", "png"] {
            let got = through16("rotate", ext, &img, |p| rotate(p, clockwise));
            assert!(got == want, "{ext}: clockwise {clockwise}");
        }
    }
}

#[test]
fn a_scanner_orientation_is_baked_into_a_16_bit_photo() {
    use little_exif::exif_tag::ExifTag;
    use little_exif::metadata::Metadata;
    let img = deepen(&scene(61, 43));
    // A PNG carries the tag as a text chunk that scanners do not write; only a
    // TIFF is tested.
    let got = through16("orient", "tif", &img, |p| {
        let mut md = Metadata::new_from_path(p).unwrap();
        md.set_tag(ExifTag::Orientation(vec![6]));
        md.write_to_file(p).unwrap();
        assert_eq!(crate::exif::read_orientation(p), Some(6), "tag");
        orient(p)
    });
    assert!(got == image::imageops::rotate90(&img));
}

#[test]
fn the_photo_is_shown_turned_without_losing_depth() {
    use little_exif::exif_tag::ExifTag;
    use little_exif::metadata::Metadata;
    let img = deepen(&scene(61, 43));
    let dir = temp("steps_shown");
    let path = dir.join("photo.tif");
    save_photo(&Photo::Sixteen(img.clone()), &path).unwrap();
    let mut md = Metadata::new_from_path(&path).unwrap();
    md.set_tag(ExifTag::Orientation(vec![6]));
    md.write_to_file(&path).unwrap();

    let shown = sixteen(open_oriented_photo(&path, true).unwrap());
    assert!(shown == image::imageops::rotate90(&img));
    let turned = sixteen(open_turned_photo(&path, 1, true).unwrap());
    assert!(turned == image::imageops::rotate180(&img));
    // Asked not to keep the depth, it is what the 8-bit readers have always had.
    assert!(matches!(
        open_turned_photo(&path, 2, false).unwrap(),
        Photo::Eight(_)
    ));
    assert!(open_turned(&path, 2).unwrap() == reduce(&image::imageops::rotate270(&img)));
    assert!(open_oriented(&path).unwrap() == reduce(&shown));
}

#[test]
fn cropping_borders_cuts_a_16_bit_photo_where_it_cuts_an_8_bit_one() {
    // A print on white paper, cut as a box: every bit of it is kept.
    let mut eight = RgbImage::from_pixel(260, 200, Rgb([250, 250, 248]));
    for y in 25..175 {
        for x in 30..230 {
            eight.put_pixel(x, y, Rgb([90 + (x % 50) as u8, 120, 60 + (y % 40) as u8]));
        }
    }
    let deep = like_eight_bit("crop_box", &eight, 0, crop);
    let whole = deepen(&eight);
    let (w, h) = deep.dimensions();
    assert!(w < 260 && h < 200, "{w}x{h}");
    // It is a window of the scan, to the last bit.
    let found = (0..=whole.width() - w).any(|x0| {
        (0..=whole.height() - h)
            .any(|y0| image::imageops::crop_imm(&whole, x0, y0, w, h).to_image() == deep)
    });
    assert!(found, "a box of the scan");

    // One that lies a little off is turned square, with pixels made from the
    // 16-bit ones.
    like_eight_bit("crop_scene", &print_with_dust(), 2, crop);

    // A print lying crooked is turned upright, and the pixels are made from the
    // 16-bit ones.
    like_eight_bit("crop_crooked", &crooked_print(4.0), 2, crop);

    // On black.
    let mut black = RgbImage::from_pixel(400, 300, Rgb([0, 0, 0]));
    for y in 90..210 {
        for x in 120..280 {
            black.put_pixel(x, y, Rgb([185, 180, 175]));
        }
    }
    like_eight_bit("crop_black", &black, 0, crop);
}

#[test]
fn straightening_a_16_bit_photo_levels_it_like_an_8_bit_one() {
    let mut lines = RgbImage::from_pixel(640, 480, Rgb([225, 220, 210]));
    tests_draw_lines(&mut lines, &[3.0; 12]);
    let got = like_eight_bit("deskew", &lines, 2, deskew);
    assert!(got.width() < 640 && got.height() < 480, "levelled");

    // Lines that do not agree are left alone, as the file it was.
    let mut busy = RgbImage::from_pixel(640, 480, Rgb([225, 220, 210]));
    tests_draw_lines(
        &mut busy,
        &[
            -11.0, 7.0, -4.0, 12.0, 2.0, -8.0, 9.0, -13.0, 5.0, -2.0, 13.0, -6.0,
        ],
    );
    let deep = deepen(&busy);
    let got = through16("deskew_busy", "tif", &deep, deskew);
    assert!(got == deep);
}

#[test]
fn cropping_by_hand_cuts_a_16_bit_photo() {
    let rect = |x, y, w, h| CropRect { x, y, w, h };
    let eight = scene(200, 150);
    let straight = like_eight_bit("hand_straight", &eight, 0, |p| {
        crop_by_hand(p, 0.0, rect(0.1, 0.2, 0.6, 0.5))
    });
    let whole = deepen(&eight);
    assert!(
        straight == image::imageops::crop_imm(&whole, 20, 30, 120, 75).to_image(),
        "a window, to the last bit"
    );
    like_eight_bit("hand_turned", &eight, 2, |p| {
        crop_by_hand(p, 3.5, rect(0.1, 0.1, 0.8, 0.8))
    });
}

#[test]
fn dust_is_taken_out_of_a_16_bit_photo() {
    let eight = print_with_dust();
    let got = like_eight_bit("dust", &eight, 1, remove_dust);
    let before = deepen(&eight);
    assert_ne!(got, before, "something was filled");
    // Where there was no speck, not a bit changed.
    let kept = got
        .pixels()
        .zip(before.pixels())
        .filter(|(a, b)| a == b)
        .count();
    assert!(kept as f64 > 0.99 * (260 * 200) as f64, "{kept} kept");
}

#[test]
fn a_photo_is_reduced_when_the_file_is_a_jpeg() {
    let img = deepen(&faded());
    let dir = temp("steps_jpeg");
    let path = dir.join("photo.jpg");
    save_photo(&Photo::Sixteen(img.clone()), &path).unwrap();
    assert_eq!(bits_per_channel(&path).unwrap(), 8);
    assert!(matches!(open_photo(&path).unwrap(), Photo::Eight(_)));
    // And in place, a step on it is the 8-bit step.
    crop(&path).unwrap();
    assert_eq!(bits_per_channel(&path).unwrap(), 8);
}

/// A 16-bit photo that is a gradient from `from` to `to` that starts again every
/// `period` rows, with the three channels a little apart: every row of a period is
/// a level of its own, and every tile of the photo, if the tiles are one period
/// tall, holds all the tones of it.
fn faded_gradient(w: u32, h: u32, from: u16, to: u16, period: u32) -> Rgb16Image {
    Rgb16Image::from_fn(w, h, |_, y| {
        let v = from as f64 + (to - from) as f64 * (y % period) as f64 / (period - 1) as f64;
        Rgb([
            (v + 400.0).round() as u16,
            (v * 0.98 + 200.0).round() as u16,
            (v * 0.9 + 300.0).round() as u16,
        ])
    })
}

/// The values of one channel down the middle column, for the first `rows` rows, on
/// the scale of 8 bits.
fn down_the_middle(img: &Rgb16Image, channel: usize, rows: u32) -> Vec<f64> {
    let x = img.width() / 2;
    (0..rows)
        .map(|y| img.get_pixel(x, y)[channel] as f64 / 257.0)
        .collect()
}

fn distinct(values: &[f64]) -> usize {
    let mut v: Vec<i64> = values.iter().map(|v| (v * 257.0).round() as i64).collect();
    v.sort_unstable();
    v.dedup();
    v.len()
}

fn biggest_step(values: &[f64]) -> f64 {
    values
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f64::max)
}

#[test]
fn restoring_a_faded_16_bit_photo_has_levels_where_the_8_bit_one_has_bands() {
    // A sky that has faded into a tenth of the range, with the whole of it in
    // every tile.
    let faded = faded_gradient(96, 1920, 24_000, 31_000, 240);
    let deep = through16("restore_gradient", "tif", &faded, restore_color);
    let eight = super::pins::through("restore_gradient_8", &reduce(&faded), restore_color);
    let eight = Rgb16Image::from_fn(eight.width(), eight.height(), |x, y| {
        let p = eight.get_pixel(x, y);
        Rgb(p.0.map(|v| v as u16 * 257))
    });

    for channel in 0..3 {
        let (d, e) = (
            down_the_middle(&deep, channel, 240),
            down_the_middle(&eight, channel, 240),
        );
        println!(
            "channel {channel}: 16-bit {} levels, biggest step {:.2}; 8-bit {} levels, biggest step {:.2}",
            distinct(&d),
            biggest_step(&d),
            distinct(&e),
            biggest_step(&e)
        );
        assert!(
            distinct(&d) > 3 * distinct(&e),
            "channel {channel}: {} levels against {}",
            distinct(&d),
            distinct(&e)
        );
        assert!(
            biggest_step(&d) < 1.5 && biggest_step(&e) > 2.0 * biggest_step(&d),
            "channel {channel}: the 16-bit steps are {:.2} levels at most, the 8-bit {:.2}",
            biggest_step(&d),
            biggest_step(&e)
        );
    }
    // The contrast of a faded photo is brought back, as far as the 8-bit run
    // brings it: the limit on the contrast is the same.
    let spread = |img: &Rgb16Image| {
        let g = down_the_middle(img, 1, 240);
        g.iter().cloned().fold(0.0, f64::max) - g.iter().cloned().fold(255.0, f64::min)
    };
    println!(
        "spread: {:.1} before, {:.1} at 16 bits, {:.1} at 8",
        spread(&faded),
        spread(&deep),
        spread(&eight)
    );
    assert!(spread(&deep) > 2.0 * spread(&faded), "stretched");
    assert!(
        (spread(&deep) - spread(&eight)).abs() < 0.15 * spread(&eight),
        "as far as the 8-bit run"
    );
}

#[test]
fn restoring_colour_of_a_16_bit_photo_is_the_restored_8_bit_photo_in_finer_levels() {
    let eight = faded();
    let deep = through16("restore_photo", "png", &deepen(&eight), restore_color);
    let want = super::pins::through("restore_photo_8", &eight, restore_color);
    let got = reduce(&deep);
    let diffs: Vec<i32> = got
        .as_raw()
        .iter()
        .zip(want.as_raw())
        .map(|(a, b)| (*a as i32 - *b as i32).abs())
        .collect();
    let mean = diffs.iter().sum::<i32>() as f64 / diffs.len() as f64;
    let over = diffs.iter().filter(|&&d| d > 6).count() as f64 / diffs.len() as f64;
    println!(
        "mean {mean:.2}, over 6: {over:.4}, max {}",
        diffs.iter().max().unwrap()
    );
    assert!(mean < 1.5, "mean difference {mean}");
    assert!(
        over < 0.01,
        "{over} of the samples are more than 6 levels away"
    );
}

#[test]
fn restoring_colour_keeps_the_colours_of_a_16_bit_photo() {
    // A photo with no cast comes out without one, and a warm cast is taken off.
    let plain = through16(
        "restore_plain",
        "tif",
        &deepen(&scene(240, 180)),
        restore_color,
    );
    let mean = |img: &Rgb16Image, c: usize| {
        img.pixels().map(|p| p[c] as f64).sum::<f64>() / (img.width() * img.height()) as f64
    };
    let cast = through16("restore_cast", "tif", &deepen(&faded()), restore_color);
    let before = deepen(&faded());
    let warmth = |img: &Rgb16Image| mean(img, 0) - mean(img, 2);
    assert!(
        warmth(&cast).abs() < warmth(&before).abs(),
        "the cast is {:.0} after, {:.0} before",
        warmth(&cast),
        warmth(&before)
    );
    assert!(
        plain.pixels().any(|p| p[0] > 50_000),
        "bright colours stay bright"
    );
}

#[test]
fn inverting_a_faded_16_bit_negative_has_levels_where_the_8_bit_one_has_bands() {
    use crate::negative::testing::{scan16, Around, C41};
    // A scene of a tenth of the range, the whole of it in each tile of the
    // frame, photographed on colour film: the negative has a few dozen bytes
    // for it.
    let positive = faded_gradient(120, 960, 30_000, 38_000, 120);
    let (scan, (fx, fy, fw, fh)) = scan16(&positive, &C41, Around::Holder);

    let deep = through16("negative", "tif", &scan, crate::negative::invert);
    let eight = super::pins::through("negative_8", &reduce(&scan), crate::negative::invert);
    assert_eq!(deep.dimensions(), scan.dimensions());
    let eight = Rgb16Image::from_fn(eight.width(), eight.height(), |x, y| {
        Rgb(eight.get_pixel(x, y).0.map(|v| v as u16 * 257))
    });

    // Down the middle of the frame, over a stretch of 120 rows (a period).
    let column = |img: &Rgb16Image, c: usize| -> Vec<f64> {
        (0..120)
            .map(|i| img.get_pixel(fx + fw / 2, fy + fh / 4 + i)[c] as f64 / 257.0)
            .collect()
    };
    for c in 0..3 {
        let (d, e) = (column(&deep, c), column(&eight, c));
        println!(
            "channel {c}: 16-bit {} levels, biggest step {:.2}; 8-bit {} levels, biggest step {:.2}",
            distinct(&d),
            biggest_step(&d),
            distinct(&e),
            biggest_step(&e)
        );
        assert!(
            distinct(&d) > 3 * distinct(&e),
            "channel {c}: {} levels against {}",
            distinct(&d),
            distinct(&e)
        );
        assert!(
            biggest_step(&d) < 0.5 * biggest_step(&e),
            "channel {c}: steps of {:.2} levels, against {:.2}",
            biggest_step(&d),
            biggest_step(&e)
        );
    }
    // The film around the frame is black in both.
    assert_eq!(deep.get_pixel(2, 2).0, [0, 0, 0]);
}

#[test]
fn inverting_a_16_bit_negative_of_a_photograph_is_the_8_bit_inversion_in_finer_levels() {
    use crate::negative::testing::{photo, scan16, Around, C41};
    let positive = deepen(&photo("after-1.webp"));
    let (scan, (fx, fy, fw, fh)) = scan16(&positive, &C41, Around::Holder);
    let deep = through16("negative_photo", "png", &scan, crate::negative::invert);
    let eight = super::pins::through("negative_photo_8", &reduce(&scan), crate::negative::invert);
    let got = reduce(&deep);
    let mut diffs = Vec::new();
    for y in fy..fy + fh {
        for x in fx..fx + fw {
            for c in 0..3 {
                diffs.push((got.get_pixel(x, y)[c] as i32 - eight.get_pixel(x, y)[c] as i32).abs());
            }
        }
    }
    let mean = diffs.iter().sum::<i32>() as f64 / diffs.len() as f64;
    let over = diffs.iter().filter(|&&d| d > 8).count() as f64 / diffs.len() as f64;
    println!(
        "mean {mean:.2}, over 8: {over:.4}, max {}",
        diffs.iter().max().unwrap()
    );
    assert!(mean < 2.0, "mean difference {mean}");
    assert!(
        over < 0.01,
        "{over} of the samples are more than 8 levels away"
    );
}

#[test]
fn a_scan_with_no_film_picture_is_refused_at_16_bits_too() {
    let grey = Rgb16Image::from_pixel(80, 60, Rgb([30_000; 3]));
    let dir = temp("steps_nofilm");
    let path = dir.join("photo.tif");
    save_photo(&Photo::Sixteen(grey.clone()), &path).unwrap();
    assert!(crate::negative::invert(&path).is_err());
    assert!(
        sixteen(open_photo(&path).unwrap()) == grey,
        "left as it was"
    );
}

#[test]
fn the_photo_is_turned_in_place_by_quarters_keeping_its_depth() {
    let img = deepen(&scene(61, 43));
    for (quarters, want) in [
        (1, image::imageops::rotate90(&img)),
        (2, image::imageops::rotate180(&img)),
        (3, image::imageops::rotate270(&img)),
        (4, img.clone()),
        (0, img.clone()),
    ] {
        let got = through16("turn", "tif", &img, |p| turn(p, quarters));
        assert!(got == want, "{quarters} quarter turns");
    }
}

/// What only looks at a photo sees the 8-bit photo it reduces to: its thumbnail,
/// the preview, the hash that finds duplicates.
#[test]
fn a_16_bit_photo_is_looked_at_as_the_8_bit_photo_it_reduces_to() {
    let deep = deepen(&scene(300, 220));
    let eight = reduce(&deep);
    let dir = temp("steps_looked_at");
    let (tif, png, plain) = (
        dir.join("deep.tif"),
        dir.join("deep.png"),
        dir.join("plain.png"),
    );
    save_photo(&Photo::Sixteen(deep.clone()), &tif).unwrap();
    save_photo(&Photo::Sixteen(deep.clone()), &png).unwrap();
    save_photo(&Photo::Eight(eight.clone()), &plain).unwrap();

    // Duplicates are found: the same scan is the same hash, and a 16-bit scan and
    // its 8-bit copy are a bit or two apart, far inside what counts as a duplicate.
    let hash = |p: &Path| crate::hash::decode(&crate::hash::phash(p).unwrap()).unwrap();
    assert_eq!(hash(&tif).dist(&hash(&png)), 0);
    assert!(hash(&tif).dist(&hash(&plain)) <= 3);
    assert!(hash(&png).dist(&hash(&plain)) <= 3);

    // The thumbnail is a JPEG of the photo, as it would be of the 8-bit one.
    for path in [&tif, &png] {
        let thumb = crate::thumbnails::ensure_thumbnail(path, &dir.join("thumb.jpg"), 100).unwrap();
        let _ = std::fs::remove_file(dir.join("thumb.jpg"));
        let want =
            crate::thumbnails::ensure_thumbnail(&plain, &dir.join("thumb8.jpg"), 100).unwrap();
        let _ = std::fs::remove_file(dir.join("thumb8.jpg"));
        let (got, want) = (
            image::load_from_memory(&thumb).unwrap().into_rgb8(),
            image::load_from_memory(&want).unwrap().into_rgb8(),
        );
        assert!(got.dimensions() == want.dimensions() && got.width() <= 100);
        let mean = got
            .as_raw()
            .iter()
            .zip(want.as_raw())
            .map(|(a, b)| (*a as f64 - *b as f64).abs())
            .sum::<f64>()
            / got.as_raw().len() as f64;
        assert!(mean < 0.6, "the thumbnail is {mean} levels away on average");
    }

    // A TIFF is shown as a JPEG; a PNG, which a webview shows, as the file it is.
    let shown = displayable(&tif).unwrap();
    assert_eq!(&shown[..2], &[0xff, 0xd8]);
    assert_eq!(
        {
            let shown = image::load_from_memory(&shown).unwrap();
            (shown.width(), shown.height())
        },
        (300, 220)
    );
    assert_eq!(displayable(&png).unwrap(), std::fs::read(&png).unwrap());
    assert_eq!(dimensions(&png).unwrap(), (300, 220));
    assert_eq!(dimensions(&tif).unwrap(), (300, 220));
    assert!(open_rgb(&tif).unwrap() == eight);
}
