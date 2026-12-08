//! The back of a print: a scan of its own that is linked to the scan of its front.
//!
//! A back is a row like any other, with `back_of` pointing at its front. It
//! leaves every list and count and is reached from its front, which shows it
//! beside itself. It is never restored or filed on its own: its copy in the
//! archive is made from the scan, turned the way it was turned, and lives next to
//! the front's, under its name with `_back` before the extension, in the format
//! the front is filed in. The front's date and folder decide where it goes, so it
//! follows the front wherever that goes and goes when the front does. The scan
//! itself is never touched.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{anyhow, bail, Result};

use crate::imaging::ArchiveFormat;
use crate::models::ImageRecord;
use crate::state::AppState;
use crate::{db, organize, pipeline, split};

const BUSY: &str = "This photo is being restored right now";

async fn get(state: &AppState, id: i64) -> Result<ImageRecord> {
    db::get_image(&state.db, id)
        .await?
        .ok_or_else(|| anyhow!("Image not found"))
}

fn forget_thumbnail(state: &AppState, id: i64) {
    let _ = std::fs::remove_file(state.thumbnails_dir().join(format!("{id}.jpg")));
}

/// Whether `back` can be the back of `front`.
fn check(front: &ImageRecord, back: &ImageRecord) -> Result<()> {
    if front.id == back.id {
        bail!("A photo cannot be its own back");
    }
    if front.parts > 0 || back.parts > 0 {
        bail!("A scan that was split cannot have a back or be one");
    }
    if front.back_of.is_some() {
        bail!(
            "{} is the back of a print, so it has no back",
            front.filename
        );
    }
    if front.back_id.is_some() {
        bail!("{} already has a back", front.filename);
    }
    if back.back_of.is_some() {
        bail!("{} is already the back of another photo", back.filename);
    }
    if back.back_id.is_some() {
        bail!("{} has a back of its own", back.filename);
    }
    Ok(())
}

/// Link each `(front, back)` pair: the second is the back of the first. All of
/// them, or none. A back that was filed or restored on its own gives that copy up:
/// from now on its copy is made from the scan. Returns the fronts as they are now.
pub async fn link(state: &AppState, pairs: &[(i64, i64)]) -> Result<Vec<ImageRecord>> {
    let ids: Vec<i64> = pairs.iter().flat_map(|&(f, b)| [f, b]).collect();
    if ids.iter().any(|&id| state.is_busy(id)) {
        bail!(BUSY);
    }
    let recs = db::fetch_images(&state.db, &ids).await?;
    let find = |id: i64| {
        recs.iter()
            .find(|r| r.id == id)
            .ok_or_else(|| anyhow!("Image not found"))
    };
    let mut backs = Vec::with_capacity(pairs.len());
    for &(front, back) in pairs {
        let (front, back) = (find(front)?, find(back)?);
        check(front, back)?;
        backs.push(back);
    }
    if ids.iter().collect::<HashSet<_>>().len() != ids.len() {
        bail!("A photo can only be in one pair");
    }
    db::link_backs(&state.db, pairs).await?;

    for back in backs {
        if back.organized_path.is_some() || back.enhanced_path.is_some() {
            pipeline::reset_image(state, back).await?;
        }
        forget_thumbnail(state, back.id);
    }
    let mut fronts = Vec::with_capacity(pairs.len());
    let mut failed = Vec::new();
    for &(front, _) in pairs {
        let front = get(state, front).await?;
        if let Some(rel) = &front.organized_path {
            if let Err(e) = refresh(state, &front, rel).await {
                log::warn!("back of image {}: {e}", front.id);
                failed.push(format!("{}: {e}", front.filename));
            }
        }
        fronts.push(front);
    }
    if !failed.is_empty() {
        bail!(
            "Linked, but the copy of a back could not be filed ({})",
            failed.join("; ")
        );
    }
    Ok(fronts)
}

/// Link every second scan to the one before it, as the back of it.
pub async fn pair(state: &AppState, ids: &[i64]) -> Result<usize> {
    if ids.len() % 2 != 0 {
        bail!("Select an even number of scans: {} is odd", ids.len());
    }
    let pairs: Vec<(i64, i64)> = ids.chunks(2).map(|c| (c[0], c[1])).collect();
    link(state, &pairs).await?;
    Ok(pairs.len())
}

/// The back is a photo of its own again. Returns the front.
pub async fn unlink(state: &AppState, front: i64) -> Result<ImageRecord> {
    let front = get(state, front).await?;
    let back = front
        .back_id
        .ok_or_else(|| anyhow!("{} has no back", front.filename))?;
    if state.is_busy(front.id) || state.is_busy(back) {
        bail!(BUSY);
    }
    remove_copy(state, &front);
    db::unlink_back(&state.db, back).await?;
    forget_thumbnail(state, back);
    get(state, front.id).await
}

/// Turn a back a quarter turn; its copy is made again turned.
pub async fn rotate(state: &AppState, back: &ImageRecord, clockwise: bool) -> Result<()> {
    let front = get(
        state,
        back.back_of
            .ok_or_else(|| anyhow!("{} is not a back", back.filename))?,
    )
    .await?;
    if state.is_busy(front.id) || state.is_busy(back.id) {
        bail!(BUSY);
    }
    let turn = (back.turn + if clockwise { 1 } else { 3 }) % 4;
    db::set_turn(&state.db, back.id, turn).await?;
    forget_thumbnail(state, back.id);
    if let Some(rel) = &front.organized_path {
        refresh(state, &front, rel).await?;
    }
    Ok(())
}

/// Where the copy of the back of `front` is filed, if the front is.
fn copy_of(state: &AppState, front: &ImageRecord) -> Option<std::path::PathBuf> {
    front
        .organized_path
        .as_deref()
        .map(|rel| state.output_dir().join(organize::back_rel(rel)))
}

/// Take the copy of the back of `front` out of the archive.
pub fn remove_copy(state: &AppState, front: &ImageRecord) {
    if front.back_id.is_some() {
        if let Some(path) = copy_of(state, front) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The photos are going: take the copies of their backs out of the archive, and
/// the picture of the backs that stay.
pub async fn drop_copies(state: &AppState, going: &[ImageRecord]) -> Result<()> {
    for rec in going {
        if let Some(back) = rec.back_id {
            remove_copy(state, rec);
            forget_thumbnail(state, back);
        }
        if let Some(front) = rec.back_of {
            if !going.iter().any(|r| r.id == front) {
                if let Some(front) = db::get_image(&state.db, front).await? {
                    remove_copy(state, &front);
                }
            }
        }
    }
    Ok(())
}

async fn back_of(state: &AppState, front: &ImageRecord) -> Result<Option<ImageRecord>> {
    Ok(db::backs_of(&state.db, &[front.id]).await?.pop())
}

/// Write the copy of the back of `front` again, whatever is there. `rel` is where
/// the front is filed.
pub async fn refresh(state: &AppState, front: &ImageRecord, rel: &str) -> Result<()> {
    let Some(back) = back_of(state, front).await? else {
        return Ok(());
    };
    let dest = state.output_dir().join(organize::back_rel(rel));
    let source = split::scan_path(state, &back).await?;
    let (source_rel, date, turn) = (back.source_path.clone(), front.date(), back.turn);
    tauri::async_runtime::spawn_blocking(move || {
        organize::file_back(&source, &source_rel, &dest, date, turn)
    })
    .await?
}

/// Have the copy of the back of `front`, which is filed at `rel` now, next to it:
/// where the front used to be filed (`moved_from`) it is moved along, and made
/// again if it is missing or the front changed format.
pub async fn sync(
    state: &AppState,
    front: &ImageRecord,
    rel: &str,
    moved_from: Option<&str>,
) -> Result<()> {
    let Some(back) = back_of(state, front).await? else {
        return Ok(());
    };
    let output_dir = state.output_dir();
    let now = organize::back_rel(rel);
    let dest = output_dir.join(&now);
    let before = moved_from
        .map(organize::back_rel)
        .filter(|before| *before != now);
    if let Some(before) = &before {
        let same_format = ArchiveFormat::of(Path::new(before)) == ArchiveFormat::of(&dest);
        if same_format && !dest.exists() && output_dir.join(before).exists() {
            organize::move_file(&output_dir, before, &now)?;
            let (source_rel, date) = (back.source_path.clone(), front.date());
            let moved = dest.clone();
            tauri::async_runtime::spawn_blocking(move || {
                crate::exif::write_provenance(&moved, &source_rel, date, None, &[], None)
            })
            .await?;
        }
    }
    if !dest.exists() {
        refresh(state, front, rel).await?;
    }
    if let Some(before) = before {
        let _ = std::fs::remove_file(output_dir.join(before));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;

    use image::{Rgb, RgbImage};
    use tauri::ipc::Channel;

    use super::*;
    use crate::dates::{PhotoDate, Precision};
    use crate::models::ImageFilters;
    use crate::state::Settings;

    const PAPER: Rgb<u8> = Rgb([232, 226, 210]);

    fn front_scan() -> RgbImage {
        let mut img = RgbImage::from_pixel(240, 180, Rgb([255, 255, 255]));
        for (x, y, p) in img.enumerate_pixels_mut() {
            if (30..210).contains(&x) && (30..150).contains(&y) {
                *p = Rgb([(x % 200) as u8, (y % 200) as u8, 90]);
            }
        }
        img
    }

    /// Paper with a dark mark in its top left corner, so a turn can be seen.
    fn back_scan() -> RgbImage {
        let mut img = RgbImage::from_pixel(160, 100, PAPER);
        for (x, y, p) in img.enumerate_pixels_mut() {
            if x < 24 && y < 24 {
                *p = Rgb([10, 10, 10]);
            }
        }
        img
    }

    /// Odd scans are prints, even ones the backs of the print before.
    async fn setup(name: &str, scans: usize) -> (AppState, PathBuf) {
        let root = std::env::temp_dir().join(format!("pa_backs_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (source, data) = (root.join("scans"), root.join("data"));
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(data.join("thumbnails")).unwrap();
        for n in 1..=scans {
            let scan = if n % 2 == 1 {
                front_scan()
            } else {
                back_scan()
            };
            crate::imaging::save_rgb(&scan, &source.join(format!("SCAN_{n:04}.jpg"))).unwrap();
        }
        let db = db::init_pool(&data).await.unwrap();
        crate::scan::scan_source(&db, source.clone()).await.unwrap();
        let state = AppState {
            db,
            settings: Mutex::new(Settings {
                source_dir: Some(source),
                output_dir: Some(root.join("archive")),
                thumbnail_size: 200,
                archive_format: Default::default(),
            }),
            data_dir: data,
            running: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            current_task: Mutex::new(None),
            busy: Mutex::new(HashSet::new()),
            thumb_slots: tokio::sync::Semaphore::new(2),
        };
        (state, root)
    }

    async fn scan(state: &AppState, n: usize) -> i64 {
        sqlx::query_scalar("SELECT id FROM images WHERE filename = ?")
            .bind(format!("SCAN_{n:04}.jpg"))
            .fetch_one(&state.db)
            .await
            .unwrap()
    }

    async fn rec(state: &AppState, id: i64) -> ImageRecord {
        get(state, id).await.unwrap()
    }

    async fn restore(state: &AppState, ids: &[i64], steps: &[&str]) {
        let steps: Vec<String> = steps.iter().map(|s| s.to_string()).collect();
        let task = db::create_task(&state.db, "[]", ids.len() as i64)
            .await
            .unwrap();
        db::add_task_items(&state.db, task, ids).await.unwrap();
        let channel = Channel::new(|_| Ok(()));
        pipeline::run(state, task, ids.to_vec(), steps, false, &channel)
            .await
            .unwrap();
        state.finish();
    }

    async fn date(state: &AppState, id: i64, date: PhotoDate) {
        let title = rec(state, id).await.title;
        db::update_image_meta(&state.db, id, date, title, None)
            .await
            .unwrap();
        pipeline::refile(state, &rec(state, id).await, false)
            .await
            .unwrap();
    }

    fn june_78() -> PhotoDate {
        PhotoDate::new(Some(1978), Some(6), Precision::Exact)
    }

    fn pixels(path: &Path) -> RgbImage {
        crate::imaging::open_oriented(path).unwrap()
    }

    fn tag(path: &Path, tag: ::exif::Tag) -> Option<String> {
        let mut reader = std::io::BufReader::new(std::fs::File::open(path).unwrap());
        let exif = ::exif::Reader::new()
            .read_from_container(&mut reader)
            .ok()?;
        match &exif.get_field(tag, ::exif::In::PRIMARY)?.value {
            ::exif::Value::Ascii(v) => Some(String::from_utf8_lossy(&v[0]).into_owned()),
            _ => None,
        }
    }

    fn files(dir: &Path) -> Vec<String> {
        fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) {
            let Ok(read) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in read.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, base, out);
                } else {
                    let rel = path.strip_prefix(base).unwrap();
                    out.push(
                        rel.components()
                            .map(|c| c.as_os_str().to_string_lossy().into_owned())
                            .collect::<Vec<_>>()
                            .join("/"),
                    );
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, dir, &mut out);
        out.retain(|f| f.starts_with("organized/"));
        out.sort();
        out
    }

    async fn listed(state: &AppState) -> Vec<i64> {
        db::list_image_ids(&state.db, &ImageFilters::default())
            .await
            .unwrap()
    }

    #[test]
    fn a_back_is_named_after_its_front() {
        assert_eq!(
            organize::back_rel("organized/1978/1978-06_a_1.jpg"),
            "organized/1978/1978-06_a_1_back.jpg"
        );
        assert_eq!(
            organize::back_rel("organized/v1.2/a_1.tif"),
            "organized/v1.2/a_1_back.tif"
        );
        assert_eq!(
            organize::back_rel("organized/unsorted/a.b_1.png"),
            "organized/unsorted/a.b_1_back.png"
        );
    }

    #[test]
    fn only_two_loose_scans_can_be_a_print_and_its_back() {
        tauri::async_runtime::block_on(async {
            let (state, root) = setup("rules", 8).await;
            let [a, b, c, d, e, f] = [
                scan(&state, 1).await,
                scan(&state, 2).await,
                scan(&state, 3).await,
                scan(&state, 4).await,
                scan(&state, 5).await,
                scan(&state, 6).await,
            ];
            let fronts = link(&state, &[(a, b)]).await.unwrap();
            assert_eq!(fronts[0].back_id, Some(b));
            assert_eq!(rec(&state, b).await.back_of, Some(a));
            assert_eq!(rec(&state, a).await.back_of, None);

            let refused = |result: Result<Vec<ImageRecord>>, why: &str| {
                let message = result.unwrap_err().to_string();
                assert!(message.contains(why), "{message}");
            };
            refused(link(&state, &[(c, c)]).await, "own back");
            refused(link(&state, &[(a, c)]).await, "already has a back");
            refused(link(&state, &[(c, b)]).await, "already the back");
            refused(link(&state, &[(b, c)]).await, "is the back of a print");
            refused(link(&state, &[(c, a)]).await, "has a back of its own");
            refused(link(&state, &[(c, d), (d, e)]).await, "one pair");
            refused(link(&state, &[(c, d), (c, e)]).await, "one pair");
            // All of them, or none: the first pair is fine, the second is not.
            refused(link(&state, &[(c, d), (a, e)]).await, "already has a back");
            assert_eq!(rec(&state, c).await.back_id, None);
            assert_eq!(rec(&state, d).await.back_of, None);

            state.set_busy(&[c]);
            refused(link(&state, &[(c, d)]).await, "being restored");
            refused(link(&state, &[(d, c)]).await, "being restored");
            state.finish();

            // A scan that was split has no back and is none; one of its photos has.
            let scan_e = rec(&state, e).await;
            let part = |index| db::NewPart {
                index,
                filename: format!("e-{index}.jpg"),
                region: "{}".into(),
                base_path: format!(".splits/{e}/{index}.jpg"),
                width: 10,
                height: 10,
                file_size: 1,
            };
            let parts = db::insert_parts(&state.db, &scan_e, &[part(1), part(2)])
                .await
                .unwrap();
            refused(link(&state, &[(e, c)]).await, "split");
            refused(link(&state, &[(c, e)]).await, "split");
            link(&state, &[(parts[0], c)]).await.unwrap();
            assert_eq!(rec(&state, c).await.back_of, Some(parts[0]));
            // A scan that was split cannot be split again with a print that has a back.
            assert!(split::split(&state, parts[0], Vec::new())
                .await
                .unwrap_err()
                .to_string()
                .contains("back"));

            // Taking the photos apart asks first, since one has a back; then the back is free.
            let asked = split::rejoin(&state, e, false).await.unwrap();
            assert!(!asked.rejoined);
            assert_eq!(asked.edited, 1);
            assert!(split::rejoin(&state, e, true).await.unwrap().rejoined);
            let freed = rec(&state, c).await;
            assert_eq!((freed.back_of, freed.turn), (None, 0));
            assert!(listed(&state).await.contains(&c));

            // Unlinking frees both.
            let front = unlink(&state, a).await.unwrap();
            assert_eq!(front.back_id, None);
            assert_eq!(rec(&state, b).await.back_of, None);
            assert!(unlink(&state, a).await.is_err());
            link(&state, &[(b, a)]).await.unwrap();
            assert_eq!(rec(&state, a).await.back_of, Some(b));
            let _ = f;
            state.db.close().await;
            std::fs::remove_dir_all(&root).unwrap();
        });
    }

    #[test]
    fn a_back_is_only_reached_from_its_front() {
        tauri::async_runtime::block_on(async {
            let (state, root) = setup("hidden", 6).await;
            let all = ImageFilters::default();
            let [a, b, c] = [
                scan(&state, 1).await,
                scan(&state, 2).await,
                scan(&state, 3).await,
            ];
            crate::people::set(&state.db, b, &["Oma".to_string()])
                .await
                .unwrap();
            crate::people::set(&state.db, c, &["Opa".to_string()])
                .await
                .unwrap();
            assert_eq!(listed(&state).await.len(), 6);
            link(&state, &[(a, b)]).await.unwrap();

            let ids = listed(&state).await;
            assert_eq!(ids.len(), 5);
            assert!(!ids.contains(&b));
            let (page, total) = db::list_images(&state.db, &all, 1, 50).await.unwrap();
            assert_eq!((page.len() as i64, total), (5, 5));
            assert_eq!(page.iter().find(|r| r.id == a).unwrap().back_id, Some(b));
            let stats = db::image_stats(&state.db, &all).await.unwrap();
            assert_eq!(stats.total, 5);
            assert_eq!(
                stats.statuses.iter().map(|s| s.count).sum::<i64>(),
                5,
                "the Inbox leaves the back out"
            );
            let unknown = stats.years.iter().find(|y| y.value == "unknown").unwrap();
            assert_eq!(unknown.count, 5, "so does Needs a date");
            let people: Vec<_> = stats.people.iter().map(|p| p.value.as_str()).collect();
            assert_eq!(people, ["Opa"]);
            assert_eq!(stats.split_scans, 0);

            let search = |q: &str| ImageFilters {
                search: Some(q.into()),
                ..Default::default()
            };
            let found = |q: &str| {
                let state = &state;
                let q = search(q);
                async move { db::list_image_ids(&state.db, &q).await.unwrap() }
            };
            assert!(found("SCAN_0002").await.is_empty());
            assert!(found("Oma").await.is_empty());
            assert_eq!(found("SCAN_0001").await, [a]);
            let only = ImageFilters {
                person: Some("oma".into()),
                ..Default::default()
            };
            assert!(db::list_image_ids(&state.db, &only)
                .await
                .unwrap()
                .is_empty());

            // Not a duplicate of anything: it is not even hashed.
            let hashed: Vec<i64> = db::images_without_phash(&state.db)
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.0)
                .collect();
            assert!(!hashed.contains(&b) && hashed.contains(&a));
            db::set_phashes(&state.db, &[(a, "0".into()), (b, "0".into())])
                .await
                .unwrap();
            let with: Vec<i64> = db::images_with_phash(&state.db)
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.0)
                .collect();
            assert_eq!(with, [a]);

            // Rescanning neither adds it again nor brings it back to the Inbox.
            let new = crate::scan::scan_source(&state.db, state.source_dir().unwrap())
                .await
                .unwrap();
            assert_eq!(new, 0);
            let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM images")
                .fetch_one(&state.db)
                .await
                .unwrap();
            assert_eq!(rows, 6);
            assert_eq!(listed(&state).await.len(), 5);
            assert_eq!(rec(&state, b).await.back_of, Some(a));

            unlink(&state, a).await.unwrap();
            assert_eq!(listed(&state).await.len(), 6);
            let stats = db::image_stats(&state.db, &all).await.unwrap();
            assert_eq!(stats.total, 6);
            assert_eq!(stats.people.len(), 2);
            state.db.close().await;
            std::fs::remove_dir_all(&root).unwrap();
        });
    }

    #[test]
    fn the_copy_of_a_back_lives_next_to_its_front_and_follows_it() {
        tauri::async_runtime::block_on(async {
            let (state, root) = setup("copy", 4).await;
            let out = state.output_dir();
            let (a, b) = (scan(&state, 1).await, scan(&state, 2).await);
            date(&state, a, june_78()).await;

            // Not filed yet: there is nothing to put the copy next to.
            link(&state, &[(a, b)]).await.unwrap();
            assert!(files(&out).is_empty());

            restore(&state, &[a], &["organize", "crop"]).await;
            let rel = rec(&state, a).await.organized_path.unwrap();
            assert_eq!(rel, format!("organized/1978/1978-06_SCAN_0001_{a}.jpg"));
            let copy = format!("organized/1978/1978-06_SCAN_0001_{a}_back.jpg");
            assert_eq!(files(&out), [rel.as_str(), copy.as_str()]);
            let tip = pixels(&out.join(&rel));

            // It is the scan of the back, with the print's date and where it came from.
            let filed = pixels(&out.join(&copy));
            assert_eq!(filed.dimensions(), (160, 100));
            assert!(filed.get_pixel(5, 5)[0] < 40 && filed.get_pixel(100, 60)[0] > 200);
            assert_eq!(
                tag(&out.join(&copy), ::exif::Tag::DateTimeOriginal).as_deref(),
                Some("1978:06:01 00:00:00")
            );
            assert!(tag(&out.join(&copy), ::exif::Tag::ImageDescription)
                .unwrap()
                .starts_with("Source: SCAN_0002.jpg"));
            let back = rec(&state, b).await;
            assert_eq!((back.organized_path, back.status.as_str()), (None, "new"));

            // A new date moves both, and the folder it empties goes.
            date(
                &state,
                a,
                PhotoDate::new(Some(1980), None, Precision::Circa),
            )
            .await;
            let rel = rec(&state, a).await.organized_path.unwrap();
            assert_eq!(rel, format!("organized/1980/1980-ca_SCAN_0001_{a}.jpg"));
            let copy = format!("organized/1980/1980-ca_SCAN_0001_{a}_back.jpg");
            assert_eq!(files(&out), [rel.as_str(), copy.as_str()]);
            assert_eq!(
                tag(&out.join(&copy), ::exif::Tag::DateTimeOriginal).as_deref(),
                Some("1980:01:01 00:00:00")
            );
            assert!(!out.join("organized/1978").exists());

            // So does a folder.
            db::set_folder(&state.db, &[a], Some("Wedding"))
                .await
                .unwrap();
            pipeline::refile(&state, &rec(&state, a).await, false)
                .await
                .unwrap();
            let rel = rec(&state, a).await.organized_path.unwrap();
            assert_eq!(
                rel,
                format!("organized/Wedding/1980/1980-ca_SCAN_0001_{a}.jpg")
            );
            let copy = organize::back_rel(&rel);
            assert_eq!(files(&out), [rel.as_str(), copy.as_str()]);

            // A copy that went missing is made again, and the print is never touched.
            std::fs::remove_file(out.join(&copy)).unwrap();
            pipeline::refile(&state, &rec(&state, a).await, false)
                .await
                .unwrap();
            assert!(out.join(&copy).exists());
            assert_eq!(pixels(&out.join(&rel)), tip);

            // Writing the archive in another format writes the copy in it too.
            for format in [ArchiveFormat::Png, ArchiveFormat::Tiff, ArchiveFormat::Jpeg] {
                assert!(pipeline::convert(&state, &rec(&state, a).await, format)
                    .await
                    .unwrap());
                let rel = rec(&state, a).await.organized_path.unwrap();
                let copy = organize::back_rel(&rel);
                assert!(rel.ends_with(format.ext()) && copy.ends_with(format.ext()));
                assert_eq!(files(&out), [rel.as_str(), copy.as_str()]);
                assert_eq!(ArchiveFormat::of(Path::new(&copy)), format);
                assert_eq!(pixels(&out.join(&copy)).dimensions(), (160, 100));
            }
            let rel = rec(&state, a).await.organized_path.unwrap();
            let copy = organize::back_rel(&rel);

            // Starting over from the scan takes it along; filing again brings it back.
            pipeline::reset_image(&state, &rec(&state, a).await)
                .await
                .unwrap();
            assert!(files(&out).is_empty());
            assert_eq!(rec(&state, a).await.back_id, Some(b));
            restore(&state, &[a], &["organize"]).await;
            assert!(out.join(&copy).exists());

            // Unlinking takes it out of the archive and returns the back to the Inbox.
            unlink(&state, a).await.unwrap();
            assert_eq!(files(&out), [rel.as_str()]);
            assert!(listed(&state).await.contains(&b));
            state.db.close().await;
            std::fs::remove_dir_all(&root).unwrap();
        });
    }

    #[test]
    fn linking_a_filed_front_files_the_back_at_once_and_gives_up_the_backs_own_copy() {
        tauri::async_runtime::block_on(async {
            let (state, root) = setup("filed", 2).await;
            let out = state.output_dir();
            let (a, b) = (scan(&state, 1).await, scan(&state, 2).await);
            restore(&state, &[a, b], &["organize", "crop"]).await;
            let own = rec(&state, b).await.organized_path.unwrap();
            assert_eq!(files(&out).len(), 2);

            let thumbs = state.thumbnails_dir().join(format!("{b}.jpg"));
            std::fs::write(&thumbs, b"stale").unwrap();
            link(&state, &[(a, b)]).await.unwrap();
            let back = rec(&state, b).await;
            assert_eq!((back.organized_path, back.status.as_str()), (None, "new"));
            assert!(!out.join(&own).exists());
            assert!(!thumbs.exists());
            let rel = rec(&state, a).await.organized_path.unwrap();
            assert_eq!(files(&out), [rel.clone(), organize::back_rel(&rel)]);
            state.db.close().await;
            std::fs::remove_dir_all(&root).unwrap();
        });
    }

    #[test]
    fn a_back_can_be_turned_without_touching_its_front() {
        tauri::async_runtime::block_on(async {
            let (state, root) = setup("turn", 2).await;
            let out = state.output_dir();
            let (a, b) = (scan(&state, 1).await, scan(&state, 2).await);

            // The print is not filed, and turning its back does not file it.
            link(&state, &[(a, b)]).await.unwrap();
            let turn = |clockwise| {
                let state = &state;
                async move {
                    rotate(state, &rec(state, b).await, clockwise)
                        .await
                        .unwrap()
                }
            };
            turn(true).await;
            assert_eq!(rec(&state, b).await.turn, 1);
            assert!(files(&out).is_empty());
            assert_eq!(rec(&state, a).await.organized_path, None);
            let scan_file = state.source_dir().unwrap().join("SCAN_0002.jpg");
            assert_eq!(pixels(&scan_file).dimensions(), (160, 100));

            let shown = crate::imaging::displayable_turned(&scan_file, 1).unwrap();
            let shown = image::load_from_memory(&shown).unwrap().to_rgb8();
            assert_eq!(shown.dimensions(), (100, 160));
            assert!(shown.get_pixel(95, 5)[0] < 60, "the mark is top right now");
            assert!(shown.get_pixel(5, 5)[0] > 200);
            let thumb = crate::thumbnails::ensure_back_thumbnail(
                &scan_file,
                &state.thumbnails_dir().join("t.jpg"),
                80,
                1,
            )
            .unwrap();
            let thumb = image::load_from_memory(&thumb).unwrap();
            assert!(thumb.height() > thumb.width());

            restore(&state, &[a], &["organize"]).await;
            let rel = rec(&state, a).await.organized_path.unwrap();
            let copy = out.join(organize::back_rel(&rel));
            let tip = pixels(&out.join(&rel));
            assert_eq!(pixels(&copy).dimensions(), (100, 160));

            turn(true).await;
            assert_eq!(rec(&state, b).await.turn, 2);
            let upside_down = pixels(&copy);
            assert_eq!(upside_down.dimensions(), (160, 100));
            assert!(upside_down.get_pixel(155, 95)[0] < 60);
            turn(false).await;
            turn(false).await;
            turn(false).await;
            assert_eq!(rec(&state, b).await.turn, 3);
            let left = pixels(&copy);
            assert_eq!(left.dimensions(), (100, 160));
            assert!(left.get_pixel(5, 155)[0] < 60, "the mark is bottom left");
            turn(true).await;
            assert_eq!(rec(&state, b).await.turn, 0);
            assert_eq!(pixels(&copy).dimensions(), (160, 100));

            assert_eq!(pixels(&out.join(&rel)), tip);
            let steps: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM image_history")
                .fetch_one(&state.db)
                .await
                .unwrap();
            assert_eq!(steps, 1, "only the filing of the print is a step");

            // Unlinked, it is an ordinary scan again, unturned.
            turn(true).await;
            unlink(&state, a).await.unwrap();
            assert_eq!(rec(&state, b).await.turn, 0);

            // A back cannot be worked on like a photo.
            link(&state, &[(a, b)]).await.unwrap();
            let back = rec(&state, b).await;
            assert!(crate::commands::crop_one(
                &state,
                b,
                0.0,
                crate::models::CropRect {
                    x: 0.0,
                    y: 0.0,
                    w: 0.5,
                    h: 0.5
                }
            )
            .await
            .is_err());
            assert_eq!(rec(&state, b).await.organized_path, back.organized_path);
            state.db.close().await;
            std::fs::remove_dir_all(&root).unwrap();
        });
    }

    #[test]
    fn every_second_scan_can_be_paired_as_a_back() {
        tauri::async_runtime::block_on(async {
            let (state, root) = setup("pair", 6).await;
            let id = |n| scan(&state, n);
            let (s1, s2, s3, s4, s5, s6) = (
                id(1).await,
                id(2).await,
                id(3).await,
                id(4).await,
                id(5).await,
                id(6).await,
            );
            let before = listed(&state).await;
            let odd = pair(&state, &[s1, s2, s3]).await.unwrap_err();
            assert!(odd.to_string().contains("even number"), "{odd}");
            assert_eq!(listed(&state).await, before);

            // The order given decides who is the back, whatever the ids are.
            link(&state, &[(s5, s6)]).await.unwrap();
            let clash = pair(&state, &[s3, s4, s6, s1]).await.unwrap_err();
            assert!(clash.to_string().contains("back"), "{clash}");
            assert_eq!(rec(&state, s3).await.back_id, None);
            assert_eq!(rec(&state, s6).await.back_of, Some(s5));

            assert_eq!(pair(&state, &[s4, s3, s2, s1]).await.unwrap(), 2);
            assert_eq!(rec(&state, s4).await.back_id, Some(s3));
            assert_eq!(rec(&state, s2).await.back_id, Some(s1));
            assert_eq!(listed(&state).await.len(), 3);
            assert_eq!(pair(&state, &[]).await.unwrap(), 0);
            state.db.close().await;
            std::fs::remove_dir_all(&root).unwrap();
        });
    }

    #[test]
    fn deleting_a_print_asks_what_becomes_of_its_back() {
        tauri::async_runtime::block_on(async {
            let (state, root) = setup("delete", 6).await;
            let out = state.output_dir();
            let [a, b, c, d, e, f] = [
                scan(&state, 1).await,
                scan(&state, 2).await,
                scan(&state, 3).await,
                scan(&state, 4).await,
                scan(&state, 5).await,
                scan(&state, 6).await,
            ];
            link(&state, &[(a, b), (c, d), (e, f)]).await.unwrap();
            restore(&state, &[a, c, e], &["organize"]).await;
            assert_eq!(files(&out).len(), 6);
            std::fs::write(state.thumbnails_dir().join(format!("{b}.jpg")), b"x").unwrap();
            db::set_turn(&state.db, b, 1).await.unwrap();

            // By default the back goes back to the Inbox, unturned.
            assert_eq!(
                crate::commands::delete_photos(&state, &[a], false)
                    .await
                    .unwrap(),
                1
            );
            let back = rec(&state, b).await;
            assert_eq!((back.back_of, back.turn), (None, 0));
            assert!(listed(&state).await.contains(&b));
            assert_eq!(files(&out).len(), 4);
            assert!(!state.thumbnails_dir().join(format!("{b}.jpg")).exists());

            // Or it goes along with it.
            assert_eq!(
                crate::commands::delete_photos(&state, &[c], true)
                    .await
                    .unwrap(),
                2
            );
            assert!(db::get_image(&state.db, d).await.unwrap().is_none());
            assert_eq!(files(&out).len(), 2);

            // A back deleted by itself leaves its front without one, and without its copy.
            crate::commands::delete_photos(&state, &[f], false)
                .await
                .unwrap();
            assert_eq!(rec(&state, e).await.back_id, None);
            let rel = rec(&state, e).await.organized_path.unwrap();
            assert_eq!(files(&out), [rel]);

            // Both named at once is no trouble.
            link(&state, &[(e, b)]).await.unwrap();
            assert_eq!(
                crate::commands::delete_photos(&state, &[b, e], true)
                    .await
                    .unwrap(),
                2
            );
            assert!(files(&out).is_empty());
            state.db.close().await;
            std::fs::remove_dir_all(&root).unwrap();
        });
    }

    #[test]
    fn a_batch_restores_prints_and_leaves_their_backs_alone() {
        tauri::async_runtime::block_on(async {
            let (state, root) = setup("batch", 4).await;
            let out = state.output_dir();
            let ids: Vec<i64> = vec![
                scan(&state, 1).await,
                scan(&state, 2).await,
                scan(&state, 3).await,
                scan(&state, 4).await,
            ];
            link(&state, &[(ids[0], ids[1])]).await.unwrap();
            restore(&state, &ids, &["organize", "crop", "restore_color"]).await;

            let back = rec(&state, ids[1]).await;
            assert_eq!(
                (back.organized_path.clone(), back.status.as_str()),
                (None, "new")
            );
            assert!(db::list_snapshots(&state.db, ids[1])
                .await
                .unwrap()
                .is_empty());
            let front = rec(&state, ids[0]).await;
            assert_eq!(front.status, "restored");
            assert_eq!(rec(&state, ids[2]).await.status, "restored");
            assert_eq!(files(&out).len(), 4, "three prints and one back");

            // Not split, filed again in another format or counted as filed.
            assert_eq!(crate::split::auto(&state, ids[1]).await.unwrap(), 0);
            assert_eq!(crate::split::auto(&state, ids[0]).await.unwrap(), 0);
            assert!(!pipeline::convert(&state, &back, ArchiveFormat::Png)
                .await
                .unwrap());
            let filed: Vec<i64> = db::filed_photos(&state.db)
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.0)
                .collect();
            let mut prints = vec![ids[0], ids[2], ids[3]];
            prints.sort_unstable();
            assert_eq!(filed, prints);

            // Doing it all again over a restore that was started from scratch.
            let task = db::create_task(&state.db, "[]", 2).await.unwrap();
            db::add_task_items(&state.db, task, &ids[..2])
                .await
                .unwrap();
            pipeline::run(
                &state,
                task,
                ids[..2].to_vec(),
                vec!["organize".into()],
                true,
                &Channel::new(|_| Ok(())),
            )
            .await
            .unwrap();
            state.finish();
            assert_eq!(rec(&state, ids[1]).await.organized_path, None);
            let rel = rec(&state, ids[0]).await.organized_path.unwrap();
            assert!(out.join(organize::back_rel(&rel)).exists());
            assert_eq!(files(&out).len(), 4);
            state.db.close().await;
            std::fs::remove_dir_all(&root).unwrap();
        });
    }

    #[test]
    fn an_older_database_gains_the_backs() {
        let dir = std::env::temp_dir().join(format!("pa_backs_migrate_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        tauri::async_runtime::block_on(async {
            let opts = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(dir.join("photo-archiver.db"))
                .create_if_missing(true);
            let old = sqlx::SqlitePool::connect_with(opts).await.unwrap();
            sqlx::query(crate::db::SCHEMA).execute(&old).await.unwrap();
            for n in 1..=2 {
                sqlx::query("INSERT INTO images (source_path, filename) VALUES (?1, ?1)")
                    .bind(format!("{n}.jpg"))
                    .execute(&old)
                    .await
                    .unwrap();
            }
            assert!(sqlx::query("SELECT back_of FROM images")
                .fetch_all(&old)
                .await
                .is_err());
            old.close().await;
            for _ in 0..3 {
                let pool = db::init_pool(&dir).await.unwrap();
                let all = db::list_image_ids(&pool, &ImageFilters::default())
                    .await
                    .unwrap();
                assert_eq!(all.len(), 2);
                let one = db::get_image(&pool, 1).await.unwrap().unwrap();
                assert_eq!((one.back_of, one.back_id, one.turn), (None, None, 0));
                pool.close().await;
            }
            let pool = db::init_pool(&dir).await.unwrap();
            db::link_backs(&pool, &[(1, 2)]).await.unwrap();
            assert!(db::link_backs(&pool, &[(1, 2)]).await.is_err());
            assert_eq!(
                db::list_image_ids(&pool, &ImageFilters::default())
                    .await
                    .unwrap(),
                [1]
            );
            db::delete_images(&pool, &[1]).await.unwrap();
            let freed = db::get_image(&pool, 2).await.unwrap().unwrap();
            assert_eq!(freed.back_of, None);
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
