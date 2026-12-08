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
    let path = temp(&format!("steps_{name}")).join(format!("photo.{ext}"));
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
    // A PNG carries the tag as a text chunk that scanners do not write; only
    // a TIFF is tested.
    for ext in ["tif"] {
        let got = through16("orient", ext, &img, |p| {
            let mut md = Metadata::new_from_path(p).unwrap();
            md.set_tag(ExifTag::Orientation(vec![6]));
            md.write_to_file(p).unwrap();
            assert_eq!(crate::exif::read_orientation(p), Some(6), "{ext}: tag");
            orient(p)
        });
        assert!(got == image::imageops::rotate90(&img), "{ext}");
    }
}

#[test]
fn the_photo_is_shown_turned_without_losing_depth() {
    use little_exif::exif_tag::ExifTag;
    use little_exif::metadata::Metadata;
    let img = deepen(&scene(61, 43));
    let path = temp("steps_shown").join("photo.tif");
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
    let path = temp("steps_jpeg").join("photo.jpg");
    save_photo(&Photo::Sixteen(img.clone()), &path).unwrap();
    assert_eq!(bits_per_channel(&path).unwrap(), 8);
    assert!(matches!(open_photo(&path).unwrap(), Photo::Eight(_)));
    // And in place, a step on it is the 8-bit step.
    crop(&path).unwrap();
    assert_eq!(bits_per_channel(&path).unwrap(), 8);
}
