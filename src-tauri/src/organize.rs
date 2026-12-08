use std::path::Path;
use std::sync::Mutex;

use anyhow::Result;

use crate::dates::{PhotoDate, Precision};
use crate::exif;
use crate::imaging::{
    keeps_depth, open_oriented_photo, open_turned_photo, save_photo, ArchiveFormat,
};
use crate::places::Place;

/// Photos are restored in parallel. Creating a folder for one while pruning the
/// emptied folder of another must not interleave, so both take this lock.
static TREE: Mutex<()> = Mutex::new(());

/// Where a photo belongs in the output tree, relative to `output_dir`.
///
/// `album` is an optional user-assigned top-level folder (e.g. "Wedding").
/// A rough date shows in the name: `1975/1975-ca_<name>.jpg` for circa and
/// `1970s/1970s_<name>.jpg` for a decade. `base_name` ends in the photo's id,
/// which keeps every path unique whatever the date; the extension is the
/// format's.
pub fn rel_path(
    album: Option<&str>,
    date: PhotoDate,
    base_name: &str,
    format: ArchiveFormat,
) -> String {
    let ext = format.ext();
    let album = album.map(str::trim).filter(|a| !a.is_empty());
    let top = match album {
        Some(a) => format!("organized/{}", sanitize_folder(a)),
        None => "organized".to_string(),
    };
    match (album, date.year, date.month, date.precision) {
        (_, Some(y), _, Precision::Decade) => format!("{top}/{y}s/{y}s_{base_name}.{ext}"),
        (_, Some(y), _, Precision::Circa) => format!("{top}/{y}/{y}-ca_{base_name}.{ext}"),
        (_, Some(y), Some(m), Precision::Exact) => {
            format!("{top}/{y}/{y}-{m:02}_{base_name}.{ext}")
        }
        (_, Some(y), None, Precision::Exact) => format!("{top}/{y}/{y}_{base_name}.{ext}"),
        (Some(_), None, _, _) => format!("{top}/{base_name}.{ext}"),
        (None, None, _, _) => format!("organized/unsorted/{base_name}.{ext}"),
    }
}

/// Copy a source image into the organized output tree and tag it.
/// Returns the organized path relative to `output_dir`.
///
/// A JPEG scan filed as JPEG is copied as it is. Anything else is decoded, turned
/// the way its EXIF says and written in `format`, so the file is always what its
/// extension says rather than foreign bytes under a misleading name.
#[allow(clippy::too_many_arguments)]
pub fn organize(
    source_abs: &Path,
    source_rel: &str,
    output_dir: &Path,
    album: Option<&str>,
    date: PhotoDate,
    caption: Option<&str>,
    people: &[String],
    place: Option<&Place>,
    base_name: &str,
    format: ArchiveFormat,
) -> Result<String> {
    let rel = rel_path(album, date, base_name, format);
    let dest = output_dir.join(&rel);

    let copy_as_is = format == ArchiveFormat::Jpeg
        && source_abs
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"))
            .unwrap_or(false);
    // Decode a foreign format up front, so only the write happens under the lock.
    let decoded = if copy_as_is {
        None
    } else {
        Some(open_oriented_photo(source_abs, keeps_depth(format))?)
    };
    {
        let _tree = TREE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match &decoded {
            Some(img) => save_photo(img, &dest)?,
            None => {
                std::fs::copy(source_abs, &dest)?;
            }
        }
    }

    exif::write_provenance(&dest, source_rel, date, caption, people, place);
    Ok(rel)
}

/// Where the copy of a print's back goes: next to the print, in its folder, under
/// its name with `_back` before the extension.
pub fn back_rel(front_rel: &str) -> String {
    let name = front_rel.rfind('/').map_or(0, |s| s + 1);
    let dot = front_rel[name..]
        .rfind('.')
        .map_or(front_rel.len(), |d| name + d);
    format!("{}_back{}", &front_rel[..dot], &front_rel[dot..])
}

/// Write the copy of a print's back to `dest`, in the format its name says, turned
/// `turn` quarter turns clockwise. It carries the print's date, so a library puts
/// the two side by side, and where it came from; the caption, the people and the
/// place are the print's. A JPEG scan that needs no turning is copied as it is.
pub fn file_back(
    source_abs: &Path,
    source_rel: &str,
    dest: &Path,
    date: PhotoDate,
    turn: i64,
) -> Result<()> {
    let is_jpeg = source_abs
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"));
    let upright = exif::read_orientation(source_abs).map_or(true, |o| o <= 1);
    let copy_as_is = ArchiveFormat::of(dest) == ArchiveFormat::Jpeg
        && is_jpeg
        && upright
        && turn.rem_euclid(4) == 0;
    let decoded = if copy_as_is {
        None
    } else {
        Some(open_turned_photo(
            source_abs,
            turn,
            keeps_depth(ArchiveFormat::of(dest)),
        )?)
    };
    {
        let _tree = TREE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match &decoded {
            Some(img) => save_photo(img, dest)?,
            None => {
                std::fs::copy(source_abs, dest)?;
            }
        }
    }
    exif::write_provenance(dest, source_rel, date, None, &[], None);
    Ok(())
}

/// Keep an album folder name to a single safe path segment.
fn sanitize_folder(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c => c,
        })
        .collect();
    let cleaned = cleaned
        .trim_matches(|c: char| c == ' ' || c == '.')
        .to_string();
    if cleaned.is_empty() {
        "album".to_string()
    } else {
        cleaned
    }
}

/// Move a file within the output tree, creating the destination folder and
/// pruning the folders it leaves empty.
pub fn move_file(output_dir: &Path, from_rel: &str, to_rel: &str) -> Result<()> {
    let _tree = TREE.lock().unwrap_or_else(|e| e.into_inner());
    let from = output_dir.join(from_rel);
    let to = output_dir.join(to_rel);
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::rename(&from, &to).is_err() {
        std::fs::copy(&from, &to)?;
        std::fs::remove_file(&from)?;
    }
    // `remove_dir` refuses non-empty folders, so this only prunes empties.
    let mut dir = from.parent();
    while let Some(d) = dir {
        if d == output_dir || std::fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imaging::{open_rgb, save_rgb};

    fn date(year: Option<i64>, month: Option<i64>, precision: Precision) -> PhotoDate {
        PhotoDate::new(year, month, precision)
    }

    fn rel_path(album: Option<&str>, date: PhotoDate, base_name: &str) -> String {
        super::rel_path(album, date, base_name, ArchiveFormat::Jpeg)
    }

    #[test]
    fn rel_path_layout() {
        let exact = |y, m| date(y, m, Precision::Exact);
        assert_eq!(
            rel_path(None, exact(Some(1978), Some(6)), "a_1"),
            "organized/1978/1978-06_a_1.jpg"
        );
        assert_eq!(
            rel_path(None, exact(Some(1978), None), "a_1"),
            "organized/1978/1978_a_1.jpg"
        );
        assert_eq!(
            rel_path(None, exact(None, Some(6)), "a_1"),
            "organized/unsorted/a_1.jpg"
        );
        assert_eq!(
            rel_path(Some(" Wedding/78 "), exact(Some(1978), None), "a_1"),
            "organized/Wedding_78/1978/1978_a_1.jpg"
        );
        assert_eq!(
            rel_path(Some("Wedding"), exact(None, None), "a_1"),
            "organized/Wedding/a_1.jpg"
        );
    }

    #[test]
    fn rough_dates_show_in_the_path() {
        let circa = date(Some(1975), None, Precision::Circa);
        let decade = date(Some(1970), None, Precision::Decade);
        assert_eq!(
            rel_path(None, circa, "a_1"),
            "organized/1975/1975-ca_a_1.jpg"
        );
        assert_eq!(
            rel_path(None, decade, "a_1"),
            "organized/1970s/1970s_a_1.jpg"
        );
        assert_eq!(
            rel_path(Some("Wedding"), circa, "a_1"),
            "organized/Wedding/1975/1975-ca_a_1.jpg"
        );
        assert_eq!(
            rel_path(Some("Wedding"), decade, "a_1"),
            "organized/Wedding/1970s/1970s_a_1.jpg"
        );
        // A month typed before the date turned rough never reaches the path.
        let stale = PhotoDate {
            year: Some(1975),
            month: Some(6),
            precision: Precision::Circa,
        };
        assert_eq!(
            rel_path(None, stale, "a_1"),
            "organized/1975/1975-ca_a_1.jpg"
        );
        // No year, nothing rough to show.
        assert_eq!(
            rel_path(None, date(None, None, Precision::Circa), "a_1"),
            "organized/unsorted/a_1.jpg"
        );
    }

    #[test]
    fn every_precision_of_one_photo_has_its_own_path() {
        let paths: std::collections::HashSet<String> = [
            date(Some(1970), None, Precision::Exact),
            date(Some(1970), Some(1), Precision::Exact),
            date(Some(1970), None, Precision::Circa),
            date(Some(1970), None, Precision::Decade),
        ]
        .into_iter()
        .map(|d| rel_path(None, d, "a_1"))
        .collect();
        assert_eq!(paths.len(), 4);
        // The id in the base name keeps a second scan with the same name off all of them.
        for p in [Precision::Exact, Precision::Circa, Precision::Decade] {
            assert!(!paths.contains(&rel_path(None, date(Some(1970), None, p), "a_2")));
        }
    }

    #[test]
    fn move_file_prunes_empty_folders() {
        let out = std::env::temp_dir().join(format!("pa_move_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(out.join("organized/unsorted")).unwrap();
        std::fs::write(out.join("organized/unsorted/a.jpg"), b"x").unwrap();
        move_file(
            &out,
            "organized/unsorted/a.jpg",
            "organized/1978/1978_a.jpg",
        )
        .unwrap();
        assert!(out.join("organized/1978/1978_a.jpg").exists());
        assert!(!out.join("organized/unsorted").exists());
        assert!(out.join("organized").exists());
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn the_format_only_changes_the_extension() {
        let dates = [
            date(Some(1978), Some(6), Precision::Exact),
            date(Some(1975), None, Precision::Circa),
            date(Some(1970), None, Precision::Decade),
            date(None, None, Precision::Exact),
        ];
        for album in [None, Some("Wedding")] {
            for d in dates {
                let jpg = rel_path(album, d, "a_1");
                let stem = jpg.strip_suffix(".jpg").unwrap();
                for (format, ext) in [(ArchiveFormat::Tiff, "tif"), (ArchiveFormat::Png, "png")] {
                    assert_eq!(
                        super::rel_path(album, d, "a_1", format),
                        format!("{stem}.{ext}")
                    );
                }
            }
        }
    }

    /// The back of a print scanned with 16 bits is filed with them, turned, in a
    /// format that has them; a JPEG has 8.
    #[test]
    fn the_back_of_a_16_bit_print_keeps_its_bits_where_the_format_does() {
        use crate::imaging::{bits_per_channel, open_photo, save_photo, Photo, Rgb16Image};
        let dir = std::env::temp_dir().join(format!("pa_org_back16_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let img = Rgb16Image::from_fn(40, 30, |x, y| {
            image::Rgb([
                x as u16 * 1500 + 7,
                y as u16 * 2000 + 3,
                31_000 + (x + y) as u16,
            ])
        });
        let june = date(Some(1978), Some(6), Precision::Exact);
        let scan = dir.join("SCAN_0002.tif");
        save_photo(&Photo::Sixteen(img.clone()), &scan).unwrap();
        for (ext, deep) in [("tif", true), ("png", true), ("jpg", false)] {
            let dest = dir.join(format!("back.{ext}"));
            file_back(&scan, "1978/SCAN_0002.tif", &dest, june, 1).unwrap();
            assert_eq!(bits_per_channel(&dest).unwrap(), if deep { 16 } else { 8 });
            if let (true, Photo::Sixteen(got)) = (deep, open_photo(&dest).unwrap()) {
                assert!(
                    got == image::imageops::rotate90(&img),
                    "{ext}: turned, to the bit"
                );
            }
        }
        // Filed as a photo in each format likewise.
        for (format, bits) in [
            (ArchiveFormat::Tiff, 16),
            (ArchiveFormat::Png, 16),
            (ArchiveFormat::Jpeg, 8),
        ] {
            let rel = organize(
                &scan,
                "SCAN_0002.tif",
                &dir.join("archive"),
                None,
                june,
                None,
                &[],
                None,
                "SCAN_0002_2",
                format,
            )
            .unwrap();
            assert_eq!(
                bits_per_channel(&dir.join("archive").join(rel)).unwrap(),
                bits
            );
        }
    }

    #[test]
    fn the_back_of_a_print_is_filed_as_it_is_shown() {
        use image::{Rgb, RgbImage};
        use little_exif::exif_tag::ExifTag;
        use little_exif::metadata::Metadata;

        let dir = std::env::temp_dir().join(format!("pa_org_back_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut img = RgbImage::from_pixel(40, 30, Rgb([60, 90, 120]));
        img.put_pixel(0, 0, Rgb([250, 10, 10]));
        let june = date(Some(1978), Some(6), Precision::Exact);
        let near = |p: &image::Rgb<u8>| p[0] > 200 && p[1] < 60;

        // A scan that is upright is copied as it is, and turned if asked.
        let upright = dir.join("SCAN_0002.jpg");
        save_rgb(&img, &upright).unwrap();
        let plain = dir.join("plain_back.jpg");
        file_back(&upright, "1978/SCAN_0002.jpg", &plain, june, 0).unwrap();
        assert_eq!(
            open_rgb(&plain).unwrap().into_raw(),
            open_rgb(&upright).unwrap().into_raw()
        );
        let right = dir.join("right_back.jpg");
        file_back(&upright, "1978/SCAN_0002.jpg", &right, june, 1).unwrap();
        let turned = open_rgb(&right).unwrap();
        assert_eq!(turned.dimensions(), (30, 40));
        assert!(near(turned.get_pixel(29, 0)));

        // One the scanner says lies on its side is filed upright, with no tag left to turn it again.
        let sideways = dir.join("SCAN_0004.jpg");
        save_rgb(&img, &sideways).unwrap();
        let mut md = Metadata::new();
        md.set_tag(ExifTag::Orientation(vec![6]));
        md.write_to_file(&sideways).unwrap();
        let filed = dir.join("sideways_back.jpg");
        file_back(&sideways, "1978/SCAN_0004.jpg", &filed, june, 0).unwrap();
        assert_eq!(crate::exif::read_orientation(&filed), None);
        let shown = open_rgb(&filed).unwrap();
        assert_eq!(shown.dimensions(), (30, 40));
        assert!(near(shown.get_pixel(29, 0)));

        // In the format the name says, with the print's date and where it came from.
        for format in [ArchiveFormat::Tiff, ArchiveFormat::Png] {
            let dest = dir.join(format!("other_back.{}", format.ext()));
            file_back(&upright, "1978/SCAN_0002.jpg", &dest, june, 2).unwrap();
            let rotated = open_rgb(&dest).unwrap();
            assert_eq!(rotated.dimensions(), (40, 30));
            assert!(near(rotated.get_pixel(39, 29)));
            assert_eq!(ArchiveFormat::of(&dest), format);
        }
        let mut reader = std::io::BufReader::new(std::fs::File::open(&plain).unwrap());
        let tags = ::exif::Reader::new()
            .read_from_container(&mut reader)
            .unwrap();
        let get = |tag| match &tags.get_field(tag, ::exif::In::PRIMARY).unwrap().value {
            ::exif::Value::Ascii(v) => String::from_utf8_lossy(&v[0]).into_owned(),
            other => panic!("{other:?}"),
        };
        assert_eq!(get(::exif::Tag::DateTimeOriginal), "1978:06:01 00:00:00");
        assert_eq!(
            get(::exif::Tag::ImageDescription),
            "Source: 1978/SCAN_0002.jpg"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_scan_is_filed_in_the_format_asked_for() {
        use image::{Rgb, RgbImage};
        use little_exif::exif_tag::ExifTag;
        use little_exif::metadata::Metadata;

        let dir = std::env::temp_dir().join(format!("pa_org_fmt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut img = RgbImage::from_pixel(40, 30, Rgb([60, 90, 120]));
        img.put_pixel(0, 0, Rgb([250, 10, 10]));
        let scan = dir.join("SCAN_0001.jpg");
        save_rgb(&img, &scan).unwrap();
        // The scanner says the photo lies on its side.
        let mut md = Metadata::new();
        md.set_tag(ExifTag::Orientation(vec![6]));
        md.write_to_file(&scan).unwrap();
        let june = date(Some(1978), Some(6), Precision::Exact);

        let out = dir.join("archive");
        let kept = organize(
            &scan,
            "1978/SCAN_0001.jpg",
            &out,
            None,
            june,
            None,
            &[],
            None,
            "a_1",
            ArchiveFormat::Jpeg,
        )
        .unwrap();
        assert_eq!(kept, "organized/1978/1978-06_a_1.jpg");
        assert_eq!(
            image::image_dimensions(out.join(&kept)).unwrap(),
            (40, 30),
            "a JPEG filed as JPEG is the scan as it is, turned later by the orient step"
        );

        for (format, ext) in [(ArchiveFormat::Tiff, "tif"), (ArchiveFormat::Png, "png")] {
            let rel = organize(
                &scan,
                "1978/SCAN_0001.jpg",
                &out,
                None,
                june,
                None,
                &[],
                None,
                "a_1",
                format,
            )
            .unwrap();
            assert_eq!(rel, format!("organized/1978/1978-06_a_1.{ext}"));
            let filed = out.join(&rel);
            assert_eq!(ArchiveFormat::of(&filed), format);
            let pixels = crate::imaging::open_rgb(&filed).unwrap();
            assert_eq!(
                pixels.dimensions(),
                (30, 40),
                "turned upright, which only a tag could say"
            );
            let corner = pixels.get_pixel(29, 0).0;
            assert!(
                corner[0] > 200 && corner[1] < 60,
                "{format:?} corner {corner:?}"
            );
            assert_eq!(crate::exif::read_orientation(&filed), None);

            let mut reader = std::io::BufReader::new(std::fs::File::open(&filed).unwrap());
            let exif = ::exif::Reader::new()
                .read_from_container(&mut reader)
                .unwrap();
            let text = |tag| match &exif.get_field(tag, ::exif::In::PRIMARY).unwrap().value {
                ::exif::Value::Ascii(v) => String::from_utf8_lossy(&v[0]).into_owned(),
                other => panic!("{other:?}"),
            };
            assert_eq!(text(::exif::Tag::DateTimeOriginal), "1978:06:01 00:00:00");
            assert_eq!(
                text(::exif::Tag::ImageDescription),
                "Source: 1978/SCAN_0001.jpg"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A scan with a profile of its own is copied as it is when it is filed as a
    /// JPEG, so it keeps the profile; the other formats get it converted. The first
    /// step that saves the JPEG again converts from the profile, once.
    #[test]
    fn a_scan_with_its_own_profile_is_converted_once() {
        use crate::icc::testing::*;
        use crate::imaging::crop_by_hand;
        use crate::models::CropRect;
        use moxcms::ColorProfile;

        let dir = temp_dir("organize");
        let adobe = ColorProfile::new_adobe_rgb();
        let icc = adobe.encode().unwrap();
        let truth = tiles();
        let scan = write_tagged(
            &dir,
            "SCAN_0001.jpg",
            &in_profile(&truth, &adobe),
            Some(&icc),
        );
        let out = dir.join("archive");
        let june = date(Some(1978), Some(6), Precision::Exact);
        let file = |format| {
            organize(
                &scan,
                "1978/SCAN_0001.jpg",
                &out,
                None,
                june,
                None,
                &[],
                None,
                "a_1",
                format,
            )
            .unwrap()
        };

        let filed = out.join(file(ArchiveFormat::Jpeg));
        assert_eq!(profile_in(&filed), Some(icc.clone()), "copied as it is");
        let whole = CropRect {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
        };
        crop_by_hand(&filed, 0.0, whole).unwrap();
        assert_eq!(profile_in(&filed).as_deref(), Some(crate::icc::srgb()));
        let first = open_rgb(&filed).unwrap();
        assert!(
            tile_error(&first, &truth) <= 6,
            "{}",
            tile_error(&first, &truth)
        );
        crop_by_hand(&filed, 0.0, whole).unwrap();
        let second = open_rgb(&filed).unwrap();
        assert!(tile_error(&second, &first) <= 3, "converted a second time");

        for format in [ArchiveFormat::Tiff, ArchiveFormat::Png] {
            let filed = out.join(file(format));
            assert_eq!(profile_in(&filed).as_deref(), Some(crate::icc::srgb()));
            let pixels = open_rgb(&filed).unwrap();
            assert!(tile_error(&pixels, &truth) <= 6, "{format:?}");
        }

        // The back of a print is a scan too.
        for name in ["b_back.png", "b_back.jpg"] {
            let back = out.join(name);
            file_back(&scan, "1978/SCAN_0001.jpg", &back, june, 1).unwrap();
            assert_eq!(profile_in(&back).as_deref(), Some(crate::icc::srgb()));
            let turned = image::imageops::rotate270(&open_rgb(&back).unwrap());
            assert!(tile_error(&turned, &truth) <= 6, "{name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
