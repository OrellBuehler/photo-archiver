use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::Result;
use rayon::prelude::*;
use regex::Regex;
use sqlx::SqlitePool;
use walkdir::WalkDir;

use crate::dates::{self, PhotoDate, Precision};

struct ScannedFile {
    source_path: String,
    filename: String,
    scan_id: Option<String>,
    file_size: Option<i64>,
    width: Option<i64>,
    height: Option<i64>,
    date: PhotoDate,
    title: Option<String>,
    /// What the scan's own EXIF description says, when it reads like a caption.
    caption: Option<String>,
}

/// Image extensions we ingest. The `image` crate decodes all of these by
/// default except the last two, which `heic` takes care of.
pub const IMAGE_EXTS: &[&str] = &[
    "jpg", "jpeg", "png", "tif", "tiff", "webp", "bmp", "gif", "heic", "heif",
];

fn is_image_ext(ext: &str) -> bool {
    IMAGE_EXTS.contains(&ext)
}

fn scan_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"SCAN_\d+").unwrap())
}

fn title_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // Extension-agnostic: any image extension, not just jpg.
    RE.get_or_init(|| Regex::new(r"(?i)SCAN_\d+_(.+)\.[A-Za-z0-9]+$").unwrap())
}

/// Parse a folder/segment into a month number, accepting a numeric value
/// (`3`, `03`), German names, or English names (full or 3-letter).
fn parse_month(s: &str) -> Option<i64> {
    let t = s.trim().to_lowercase();
    if let Ok(n) = t.parse::<i64>() {
        return (1..=12).contains(&n).then_some(n);
    }
    let m = match t.as_str() {
        "januar" | "january" | "jan" => 1,
        "februar" | "february" | "feb" => 2,
        "märz" | "maerz" | "march" | "mar" | "mär" => 3,
        "april" | "apr" => 4,
        "mai" | "may" => 5,
        "juni" | "june" | "jun" => 6,
        "juli" | "july" | "jul" => 7,
        "august" | "aug" => 8,
        "september" | "sep" | "sept" => 9,
        "oktober" | "october" | "okt" | "oct" => 10,
        "november" | "nov" => 11,
        "dezember" | "december" | "dez" | "dec" => 12,
        _ => return None,
    };
    Some(m)
}

/// The date a scan's folders name: `1978/06/…` or `1978/Juni/…`, and for a
/// rough one `1970s/…`, `ca 1975/…`, `c1975/…` or `~1975/…`. A file outside
/// any folder is undated.
fn path_date(source_path: &str) -> PhotoDate {
    let comps: Vec<&str> = source_path.split('/').collect();
    let (year, month, precision) = if comps.len() < 2 {
        (None, None, Precision::Exact)
    } else if let Ok(y) = comps[0].parse::<i64>() {
        let month = if comps.len() >= 3 {
            parse_month(comps[1])
        } else {
            None
        };
        (Some(y), month, Precision::Exact)
    } else {
        match dates::parse_year(comps[0]) {
            Some((y, p)) if p != Precision::Exact => (Some(y), None, p),
            _ => (None, None, Precision::Exact),
        }
    };
    PhotoDate::new(year, month, precision)
}

/// Walk `source_dir` and describe every image that is new or whose size
/// differs from `known` (source path → file size). Unchanged files are skipped
/// without being opened, which keeps rescans of a big library quick.
fn collect_files(source_dir: &Path, known: &HashMap<String, i64>) -> Vec<ScannedFile> {
    let candidates: Vec<(PathBuf, String, Option<i64>)> = WalkDir::new(source_dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter_map(|entry| {
            let path = entry.path();
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_lowercase());
            if !ext.as_deref().map(is_image_ext).unwrap_or(false) {
                return None;
            }
            let rel = path.strip_prefix(source_dir).ok()?;
            let source_path = rel.to_string_lossy().replace('\\', "/");
            let file_size = entry.metadata().ok().map(|m| m.len() as i64);
            if file_size.is_some() && known.get(&source_path).copied() == file_size {
                return None;
            }
            Some((path.to_path_buf(), source_path, file_size))
        })
        .collect();

    // Reading the dimensions opens each file; do that on every core.
    candidates
        .into_par_iter()
        .map(|(path, source_path, file_size)| {
            let filename = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let date = path_date(&source_path);

            let scan_id = scan_id_re().find(&filename).map(|m| m.as_str().to_string());
            let title = title_re()
                .captures(&filename)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().to_string());
            let caption = crate::exif::read_caption(&path);
            let (width, height) = match crate::imaging::dimensions(&path) {
                Ok((w, h)) => (Some(w as i64), Some(h as i64)),
                Err(_) => (None, None),
            };

            ScannedFile {
                source_path,
                filename,
                scan_id,
                file_size,
                width,
                height,
                date,
                title,
                caption,
            }
        })
        .collect()
}

/// Walk the source directory, extract metadata, and upsert every image.
/// Returns the number of photos that were not in the library before.
pub async fn scan_source(pool: &SqlitePool, source_dir: PathBuf) -> Result<usize> {
    let known: HashMap<String, i64> = sqlx::query_as::<_, (String, i64)>(
        "SELECT source_path, file_size FROM images WHERE file_size IS NOT NULL AND width IS NOT NULL",
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let files =
        tauri::async_runtime::spawn_blocking(move || collect_files(&source_dir, &known)).await?;

    let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM images")
        .fetch_one(pool)
        .await?;
    let mut tx = pool.begin().await?;
    for f in &files {
        sqlx::query(
            r#"
            INSERT INTO images
              (source_path, filename, scan_id, file_size, width, height, year, month, date_precision, title, caption, status)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'new')
            ON CONFLICT(source_path) DO UPDATE SET
              filename = excluded.filename,
              file_size = excluded.file_size,
              width = excluded.width,
              height = excluded.height,
              updated_at = datetime('now')
            "#,
        )
        .bind(&f.source_path)
        .bind(&f.filename)
        .bind(&f.scan_id)
        .bind(f.file_size)
        .bind(f.width)
        .bind(f.height)
        .bind(f.date.year)
        .bind(f.date.month)
        .bind(f.date.precision.as_str())
        .bind(&f.title)
        .bind(&f.caption)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM images")
        .fetch_one(pool)
        .await?;
    Ok((after - before).max(0) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ImageFilters;
    use image::{Rgb, RgbImage};

    #[test]
    fn rescan_only_reads_new_and_changed_files() {
        let root = std::env::temp_dir().join(format!("pa_scan_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let source = root.join("scans");
        std::fs::create_dir_all(source.join("1978/Juni")).unwrap();
        let save = |rel: &str, w: u32| {
            crate::imaging::save_rgb(
                &RgbImage::from_pixel(w, 40, Rgb([90, 120, 150])),
                &source.join(rel),
            )
            .unwrap()
        };
        save("1978/Juni/SCAN_0001_Oma.jpg", 60);
        save("loose.jpg", 60);

        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&root).await.unwrap();
            assert_eq!(scan_source(&pool, source.clone()).await.unwrap(), 2);
            let img = crate::db::get_image(&pool, 1).await.unwrap().unwrap();
            let dated = if img.year.is_some() {
                img
            } else {
                crate::db::get_image(&pool, 2).await.unwrap().unwrap()
            };
            assert_eq!(
                (dated.year, dated.month, dated.title.as_deref()),
                (Some(1978), Some(6), Some("Oma"))
            );
            assert_eq!(dated.width, Some(60));

            // Nothing changed: every file is skipped without being opened.
            let known: HashMap<String, i64> =
                sqlx::query_as("SELECT source_path, file_size FROM images")
                    .fetch_all(&pool)
                    .await
                    .unwrap()
                    .into_iter()
                    .collect();
            assert!(collect_files(&source, &known).is_empty());
            assert_eq!(scan_source(&pool, source.clone()).await.unwrap(), 0);

            // A replaced scan is re-read; a new one is added. Typed-in dates survive.
            sqlx::query("UPDATE images SET year = 1980 WHERE id = ?")
                .bind(dated.id)
                .execute(&pool)
                .await
                .unwrap();
            save("1978/Juni/SCAN_0001_Oma.jpg", 200);
            save("another.png", 30);
            assert_eq!(scan_source(&pool, source.clone()).await.unwrap(), 1);
            let again = crate::db::get_image(&pool, dated.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!((again.width, again.year), (Some(200), Some(1980)));
            pool.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_description_somebody_wrote_in_a_scan_is_offered_as_its_caption() {
        use little_exif::exif_tag::ExifTag;
        use little_exif::metadata::Metadata;

        let root = std::env::temp_dir().join(format!("pa_scan_caption_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let source = root.join("scans");
        std::fs::create_dir_all(&source).unwrap();
        let save = |name: &str, description: Option<&str>| {
            let path = source.join(name);
            crate::imaging::save_rgb(&RgbImage::from_pixel(60, 40, Rgb([90, 120, 150])), &path)
                .unwrap();
            if let Some(text) = description {
                let mut md = Metadata::new();
                md.set_tag(ExifTag::ImageDescription(text.to_string()));
                md.write_to_file(&path).unwrap();
            }
        };
        save("written.jpg", Some("Oma Rosa in Thun"));
        save("scanner.jpg", Some("OLYMPUS DIGITAL CAMERA"));
        save("plain.jpg", None);

        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&root).await.unwrap();
            assert_eq!(scan_source(&pool, source.clone()).await.unwrap(), 3);
            let caption_of = |name: &'static str| {
                let pool = &pool;
                async move {
                    let (caption,): (Option<String>,) =
                        sqlx::query_as("SELECT caption FROM images WHERE source_path = ?")
                            .bind(name)
                            .fetch_one(pool)
                            .await
                            .unwrap();
                    caption
                }
            };
            assert_eq!(
                caption_of("written.jpg").await.as_deref(),
                Some("Oma Rosa in Thun")
            );
            assert_eq!(caption_of("scanner.jpg").await, None);
            assert_eq!(caption_of("plain.jpg").await, None);

            // A caption typed in, or taken away, stays when the scan is read again.
            sqlx::query("UPDATE images SET caption = 'Am See' WHERE source_path = 'written.jpg'")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("UPDATE images SET caption = NULL WHERE source_path = 'plain.jpg'")
                .execute(&pool)
                .await
                .unwrap();
            let size_of = |name: &'static str| {
                let pool = &pool;
                async move {
                    let (size,): (i64,) =
                        sqlx::query_as("SELECT file_size FROM images WHERE source_path = ?")
                            .bind(name)
                            .fetch_one(pool)
                            .await
                            .unwrap();
                    size
                }
            };
            let before = size_of("written.jpg").await;
            save("written.jpg", Some("Ein anderer Text, länger als vorher"));
            save("plain.jpg", Some("Jetzt mit Beschreibung"));
            // Both are read again, and neither is a new photo.
            assert_eq!(scan_source(&pool, source.clone()).await.unwrap(), 0);
            assert_ne!(size_of("written.jpg").await, before);
            assert_eq!(caption_of("written.jpg").await.as_deref(), Some("Am See"));
            assert_eq!(caption_of("plain.jpg").await, None);
            pool.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn folders_name_the_date() {
        use Precision::*;
        let date = |y, m, p| PhotoDate::new(y, m, p);
        for (path, want) in [
            ("1978/06/a.jpg", date(Some(1978), Some(6), Exact)),
            ("1978/Juni/a.jpg", date(Some(1978), Some(6), Exact)),
            ("1978/a.jpg", date(Some(1978), None, Exact)),
            ("1978/Sommer/a.jpg", date(Some(1978), None, Exact)),
            ("1970s/a.jpg", date(Some(1970), None, Decade)),
            ("1970S/Strand/a.jpg", date(Some(1970), None, Decade)),
            ("197x/06/a.jpg", date(Some(1970), None, Decade)),
            ("ca 1975/a.jpg", date(Some(1975), None, Circa)),
            ("ca. 1975/Juni/a.jpg", date(Some(1975), None, Circa)),
            ("c1975/a.jpg", date(Some(1975), None, Circa)),
            ("~1975/a.jpg", date(Some(1975), None, Circa)),
            ("circa 1975/a.jpg", date(Some(1975), None, Circa)),
            ("1975?/a.jpg", date(Some(1975), None, Circa)),
            ("Hochzeit/1978/a.jpg", date(None, None, Exact)),
            ("Ferien 1970s/a.jpg", date(None, None, Exact)),
            ("1975s/a.jpg", date(None, None, Exact)),
            ("ca 1975.jpg", date(None, None, Exact)),
            ("1970s.jpg", date(None, None, Exact)),
            (" 1978 /a.jpg", date(None, None, Exact)),
            ("loose.jpg", date(None, None, Exact)),
        ] {
            assert_eq!(path_date(path), want, "{path}");
        }
    }

    #[test]
    fn rough_folders_are_scanned_as_rough_dates() {
        let root = std::env::temp_dir().join(format!("pa_scan_rough_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let source = root.join("scans");
        for dir in ["1970s", "ca 1975/Juni", "1978/06"] {
            std::fs::create_dir_all(source.join(dir)).unwrap();
        }
        for rel in [
            "1970s/SCAN_0001_Strand.jpg",
            "ca 1975/Juni/SCAN_0002.jpg",
            "1978/06/SCAN_0003.jpg",
            "loose.jpg",
        ] {
            let img = RgbImage::from_pixel(30, 20, Rgb([90, 120, 150]));
            crate::imaging::save_rgb(&img, &source.join(rel)).unwrap();
        }

        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&root).await.unwrap();
            assert_eq!(scan_source(&pool, source.clone()).await.unwrap(), 4);
            let rows: Vec<(String, Option<i64>, Option<i64>, String)> = sqlx::query_as(
                "SELECT source_path, year, month, date_precision FROM images ORDER BY source_path",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            let row = |p: &str, y, m, d: &str| (p.to_string(), y, m, d.to_string());
            assert_eq!(
                rows,
                [
                    row("1970s/SCAN_0001_Strand.jpg", Some(1970), None, "decade"),
                    row("1978/06/SCAN_0003.jpg", Some(1978), Some(6), "exact"),
                    row("ca 1975/Juni/SCAN_0002.jpg", Some(1975), None, "circa"),
                    row("loose.jpg", None, None, "exact"),
                ]
            );

            // Only the loose scan still needs a date.
            let undated = ImageFilters {
                year_unknown: true,
                ..Default::default()
            };
            let (found, total) = crate::db::list_images(&pool, &undated, 1, 50)
                .await
                .unwrap();
            assert_eq!((total, found[0].filename.as_str()), (1, "loose.jpg"));

            // A rescan leaves what was typed in alone, rough dates included.
            sqlx::query("UPDATE images SET year = 1982, date_precision = 'circa' WHERE filename = 'SCAN_0001_Strand.jpg'")
                .execute(&pool)
                .await
                .unwrap();
            crate::imaging::save_rgb(
                &RgbImage::from_pixel(60, 20, Rgb([90, 120, 150])),
                &source.join("1970s/SCAN_0001_Strand.jpg"),
            )
            .unwrap();
            scan_source(&pool, source.clone()).await.unwrap();
            let id: i64 =
                sqlx::query_scalar("SELECT id FROM images WHERE filename = 'SCAN_0001_Strand.jpg'")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            let kept = crate::db::get_image(&pool, id).await.unwrap().unwrap();
            assert_eq!(
                (kept.width, kept.year, kept.date_precision.as_str()),
                (Some(60), Some(1982), "circa")
            );
            pool.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }
}
