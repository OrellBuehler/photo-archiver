use std::path::Path;

use anyhow::{ensure, Result};

use crate::dates::PhotoDate;
use crate::imaging::ArchiveFormat;

/// Read the EXIF orientation tag (1..8) if present. A HEIC has none to apply: its
/// decoder already turns the photo the way the file says.
pub fn read_orientation(path: &Path) -> Option<u16> {
    if crate::heic::is_heif(path) {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::new(file);
    let exif = ::exif::Reader::new()
        .read_from_container(&mut reader)
        .ok()?;
    let field = exif.get_field(::exif::Tag::Orientation, ::exif::In::PRIMARY)?;
    field.value.get_uint(0).map(|v| v as u16)
}

/// Replace the EXIF of a PNG with `exif`, in a standard `eXIf` chunk after the
/// header. little_exif writes PNG EXIF as an ImageMagick-style text chunk, which
/// most readers do not look at.
fn write_png_exif(path: &Path, exif: &[u8]) -> Result<()> {
    let png = std::fs::read(path)?;
    ensure!(png.len() >= 8, "not a PNG");
    let mut out = Vec::with_capacity(png.len() + exif.len() + 12);
    out.extend_from_slice(&png[..8]);
    let mut at = 8;
    while at + 12 <= png.len() {
        let len = u32::from_be_bytes(png[at..at + 4].try_into()?) as usize;
        let end = at + 12 + len;
        ensure!(end <= png.len(), "truncated PNG");
        let kind = &png[at + 4..at + 8];
        let old_exif = kind == b"eXIf"
            || (kind == b"zTXt" && png[at + 8..end].starts_with(b"Raw profile type exif\0"));
        if !old_exif {
            out.extend_from_slice(&png[at..end]);
        }
        if kind == b"IHDR" {
            out.extend_from_slice(&(exif.len() as u32).to_be_bytes());
            let mut chunk = b"eXIf".to_vec();
            chunk.extend_from_slice(exif);
            out.extend_from_slice(&chunk);
            out.extend_from_slice(&crc32fast::hash(&chunk).to_be_bytes());
        }
        at = end;
    }
    std::fs::write(path, out)?;
    Ok(())
}

/// Best-effort: write provenance (source path) and a synthetic capture date
/// while preserving any EXIF already present on the file.
///
/// EXIF cannot say "around 1975", so a circa date is written as January of that
/// year and a decade as January of its first year, which keeps photo libraries
/// sorting it right. The description then says what the date really is.
pub fn write_provenance(path: &Path, source: &str, date: PhotoDate) {
    use little_exif::exif_tag::ExifTag;
    use little_exif::metadata::Metadata;

    // Start from the file's existing metadata so we don't discard tags the
    // scanner or a previous run wrote; fall back to empty if it has none.
    let mut md = Metadata::new_from_path(path).unwrap_or_else(|_| Metadata::new());
    let description = match date.note() {
        Some(note) => format!("Source: {source}; date: {note}"),
        None => format!("Source: {source}"),
    };
    md.set_tag(ExifTag::ImageDescription(description));
    md.set_tag(ExifTag::Software("Photo Archiver".to_string()));
    if let Some(y) = date.year {
        let m = date.month.unwrap_or(1);
        md.set_tag(ExifTag::DateTimeOriginal(format!(
            "{y:04}:{m:02}:01 00:00:00"
        )));
    }
    if ArchiveFormat::of(path) == ArchiveFormat::Png {
        let _ = md
            .encode()
            .map_err(Into::into)
            .and_then(|e| write_png_exif(path, &e));
    } else {
        let _ = md.write_to_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dates::Precision;
    use image::{Rgb, RgbImage};
    use little_exif::exif_tag::ExifTag;
    use little_exif::metadata::Metadata;

    fn text(path: &Path, tag: ::exif::Tag) -> Option<String> {
        let mut reader = std::io::BufReader::new(std::fs::File::open(path).unwrap());
        let exif = ::exif::Reader::new()
            .read_from_container(&mut reader)
            .unwrap();
        match &exif.get_field(tag, ::exif::In::PRIMARY)?.value {
            ::exif::Value::Ascii(v) => Some(String::from_utf8_lossy(&v[0]).into_owned()),
            _ => None,
        }
    }

    #[test]
    fn rough_dates_keep_a_sortable_date_and_say_what_they_are() {
        let dir = std::env::temp_dir().join(format!("pa_exif_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.jpg");
        crate::imaging::save_rgb(&RgbImage::from_pixel(8, 8, Rgb([90, 120, 150])), &path).unwrap();
        let mut md = Metadata::new();
        md.set_tag(ExifTag::Make("Epson".to_string()));
        md.write_to_file(&path).unwrap();

        let date = |y, m, p| PhotoDate::new(y, m, p);
        let read = || {
            (
                text(&path, ::exif::Tag::DateTimeOriginal),
                text(&path, ::exif::Tag::ImageDescription),
            )
        };
        let stamp = |s: &str| Some(s.to_string());

        write_provenance(
            &path,
            "a/1.jpg",
            date(Some(1978), Some(6), Precision::Exact),
        );
        assert_eq!(
            read(),
            (stamp("1978:06:01 00:00:00"), stamp("Source: a/1.jpg"))
        );

        write_provenance(&path, "a/1.jpg", date(Some(1975), None, Precision::Circa));
        assert_eq!(
            read(),
            (
                stamp("1975:01:01 00:00:00"),
                stamp("Source: a/1.jpg; date: circa 1975")
            )
        );

        write_provenance(&path, "a/1.jpg", date(Some(1975), None, Precision::Decade));
        assert_eq!(
            read(),
            (
                stamp("1970:01:01 00:00:00"),
                stamp("Source: a/1.jpg; date: 1970s")
            )
        );

        // Back to an exact year: the note about the rough date goes with it.
        write_provenance(&path, "a/1.jpg", date(Some(1975), None, Precision::Exact));
        assert_eq!(
            read(),
            (stamp("1975:01:01 00:00:00"), stamp("Source: a/1.jpg"))
        );

        // Tags written by the scanner survive every rewrite.
        assert_eq!(text(&path, ::exif::Tag::Make), stamp("Epson"));
        assert_eq!(text(&path, ::exif::Tag::Software), stamp("Photo Archiver"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn provenance_is_written_to_every_archive_format_and_the_pixels_stay() {
        use crate::imaging::{open_rgb, save_rgb, ArchiveFormat};

        let dir = std::env::temp_dir().join(format!("pa_exif_fmt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let img = RgbImage::from_fn(70, 50, |x, y| {
            Rgb([(x * 3 + y) as u8, ((x ^ y) * 4) as u8, (x * y % 251) as u8])
        });
        let stamp = |s: &str| Some(s.to_string());
        for format in [ArchiveFormat::Tiff, ArchiveFormat::Png] {
            let path = dir.join(format!("a.{}", format.ext()));
            save_rgb(&img, &path).unwrap();
            let mut md = Metadata::new_from_path(&path).unwrap_or_else(|_| Metadata::new());
            md.set_tag(ExifTag::Make("Epson".to_string()));
            md.write_to_file(&path).unwrap();

            write_provenance(
                &path,
                "1978/a.jpg",
                PhotoDate::new(Some(1978), Some(6), Precision::Exact),
            );
            assert_eq!(
                text(&path, ::exif::Tag::DateTimeOriginal),
                stamp("1978:06:01 00:00:00"),
                "{format:?}"
            );
            assert_eq!(
                text(&path, ::exif::Tag::ImageDescription),
                stamp("Source: 1978/a.jpg"),
                "{format:?}"
            );
            assert_eq!(text(&path, ::exif::Tag::Make), stamp("Epson"), "{format:?}");
            assert_eq!(open_rgb(&path).unwrap(), img, "{format:?} pixels");

            write_provenance(
                &path,
                "1978/a.jpg",
                PhotoDate::new(Some(1975), None, Precision::Circa),
            );
            assert_eq!(
                text(&path, ::exif::Tag::ImageDescription),
                stamp("Source: 1978/a.jpg; date: circa 1975"),
                "{format:?}"
            );
            assert_eq!(
                open_rgb(&path).unwrap(),
                img,
                "{format:?} pixels after a rewrite"
            );
            assert_eq!(ArchiveFormat::of(&path), format);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
