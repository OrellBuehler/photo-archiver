use std::path::Path;
use std::sync::Mutex;

use anyhow::Result;

use crate::dates::{PhotoDate, Precision};
use crate::exif;
use crate::imaging::{open_rgb, save_rgb};

/// Photos are restored in parallel. Creating a folder for one while pruning the
/// emptied folder of another must not interleave, so both take this lock.
static TREE: Mutex<()> = Mutex::new(());

/// Where a photo belongs in the output tree, relative to `output_dir`.
///
/// `album` is an optional user-assigned top-level folder (e.g. "Wedding").
/// A rough date shows in the name: `1975/1975-ca_<name>.jpg` for circa and
/// `1970s/1970s_<name>.jpg` for a decade. `base_name` ends in the photo's id,
/// which keeps every path unique whatever the date.
pub fn rel_path(album: Option<&str>, date: PhotoDate, base_name: &str) -> String {
    let album = album.map(str::trim).filter(|a| !a.is_empty());
    let top = match album {
        Some(a) => format!("organized/{}", sanitize_folder(a)),
        None => "organized".to_string(),
    };
    match (album, date.year, date.month, date.precision) {
        (_, Some(y), _, Precision::Decade) => format!("{top}/{y}s/{y}s_{base_name}.jpg"),
        (_, Some(y), _, Precision::Circa) => format!("{top}/{y}/{y}-ca_{base_name}.jpg"),
        (_, Some(y), Some(m), Precision::Exact) => {
            format!("{top}/{y}/{y}-{m:02}_{base_name}.jpg")
        }
        (_, Some(y), None, Precision::Exact) => format!("{top}/{y}/{y}_{base_name}.jpg"),
        (Some(_), None, _, _) => format!("{top}/{base_name}.jpg"),
        (None, None, _, _) => format!("organized/unsorted/{base_name}.jpg"),
    }
}

/// Copy a source image into the organized output tree and tag it.
/// Returns the organized path relative to `output_dir`.
///
/// Non-JPEG sources are decoded and re-encoded to JPEG so the `.jpg` output is
/// always a valid JPEG rather than foreign bytes under a misleading extension.
pub fn organize(
    source_abs: &Path,
    source_rel: &str,
    output_dir: &Path,
    album: Option<&str>,
    date: PhotoDate,
    base_name: &str,
) -> Result<String> {
    let rel = rel_path(album, date, base_name);
    let dest = output_dir.join(&rel);

    let is_jpeg = source_abs
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"))
        .unwrap_or(false);
    // Decode a foreign format up front, so only the write happens under the lock.
    let decoded = if is_jpeg {
        None
    } else {
        Some(open_rgb(source_abs)?)
    };
    {
        let _tree = TREE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match &decoded {
            // Write an honest JPEG rather than foreign bytes named `.jpg`.
            Some(img) => save_rgb(img, &dest)?,
            None => {
                std::fs::copy(source_abs, &dest)?;
            }
        }
    }

    exif::write_provenance(&dest, source_rel, date);
    Ok(rel)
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

    fn date(year: Option<i64>, month: Option<i64>, precision: Precision) -> PhotoDate {
        PhotoDate::new(year, month, precision)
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
}
