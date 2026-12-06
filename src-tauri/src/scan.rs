use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::Result;
use rayon::prelude::*;
use regex::Regex;
use sqlx::SqlitePool;
use walkdir::WalkDir;

struct ScannedFile {
    source_path: String,
    filename: String,
    scan_id: Option<String>,
    file_size: Option<i64>,
    width: Option<i64>,
    height: Option<i64>,
    year: Option<i64>,
    month: Option<i64>,
    title: Option<String>,
}

/// Image extensions we ingest. The `image` crate decodes all of these by
/// default. HEIC/HEIF need a system libheif and are intentionally excluded.
pub const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "tif", "tiff", "webp", "bmp", "gif"];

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
            let comps: Vec<&str> = source_path.split('/').collect();
            let mut year = None;
            let mut month = None;
            if comps.len() >= 2 {
                if let Ok(y) = comps[0].parse::<i64>() {
                    year = Some(y);
                    if comps.len() >= 3 {
                        month = parse_month(comps[1]);
                    }
                }
            }

            let scan_id = scan_id_re().find(&filename).map(|m| m.as_str().to_string());
            let title = title_re()
                .captures(&filename)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().to_string());
            let (width, height) = match image::image_dimensions(&path) {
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
                year,
                month,
                title,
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
              (source_path, filename, scan_id, file_size, width, height, year, month, title, status)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'new')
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
        .bind(f.year)
        .bind(f.month)
        .bind(&f.title)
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
}
