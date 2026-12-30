//! The archive check: which scans were never filed, and which files of the archive
//! are missing or damaged. It only looks: nothing is repaired, moved or deleted.
//!
//! A photo's files are its filed copy, its upscaled copy and the copy of its back.
//! The undo states are not among them, since they may be deleted at any time to
//! free space.
//!
//! What counts as damaged is up to `imaging::verify`.

use std::collections::HashSet;
use std::path::PathBuf;

use anyhow::{ensure, Result};
use futures_util::stream::{self, StreamExt};
use serde::Serialize;
use tauri::ipc::Channel;

use crate::db::{self, Filed};
use crate::models::ProgressEvent;
use crate::state::AppState;
use crate::{commands, imaging, organize, pipeline, scan};

/// The step the task of a check is recorded with.
pub const CHECK: &str = "check_archive";

#[derive(Debug, Serialize)]
pub struct Report {
    /// Photos that are filed, and how many of them were looked at: fewer when the
    /// check was stopped. Missing files are known for all of them.
    pub filed: i64,
    pub checked: i64,
    /// Whether the scans folder was there. If not, new scans were not looked for.
    pub scans_found: bool,
    pub unfiled: Vec<Unfiled>,
    pub problems: Vec<Problem>,
}

/// A photo with no copy in the archive.
#[derive(Debug, Serialize)]
pub struct Unfiled {
    pub id: i64,
    pub name: String,
    pub path: String,
    /// Why the last attempt to file it failed.
    pub error: Option<String>,
    pub scan_missing: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Part {
    Photo,
    Upscale,
    Back,
}

/// A file of the archive that is missing or damaged.
#[derive(Debug, Serialize)]
pub struct Problem {
    pub id: i64,
    pub name: String,
    pub part: Part,
    pub path: String,
    /// What is wrong with the file; `None` when it is missing.
    pub damage: Option<String>,
}

fn files_of(photo: &Filed) -> Vec<(Part, String)> {
    let mut files = vec![(Part::Photo, photo.organized_path.clone())];
    files.extend(photo.enhanced_path.clone().map(|p| (Part::Upscale, p)));
    if photo.has_back {
        files.push((Part::Back, organize::back_rel(&photo.organized_path)));
    }
    files
}

/// Look for new scans, then read every file of the archive.
pub async fn run(state: &AppState, channel: &Channel<ProgressEvent>) -> Result<Report> {
    let source = state.source_dir().filter(|s| s.is_dir());
    if let Some(source) = source.clone() {
        scan::scan_source(&state.db, source).await?;
    }
    let photos = db::filed(&state.db).await?;
    let (mut checked, mut suspects) = (0, HashSet::new());
    if !photos.is_empty() {
        ensure_archive(state)?;
        let ids: Vec<i64> = photos.iter().map(|p| p.id).collect();
        let task_id = commands::claim_batch(state, &ids, &[CHECK.to_string()])
            .await
            .map_err(anyhow::Error::msg)?;
        let read = read_all(state, task_id, photos, channel).await;
        state.finish();
        if let Err(e) = &read {
            db::set_task_status(&state.db, task_id, "failed", Some(&e.to_string()))
                .await
                .ok();
        }
        (checked, suspects) = read?;
        ensure_archive(state)?;
    }

    // Photos can be edited while the check reads them: one that looked damaged may
    // have been caught while it was written, and any may have moved.
    let photos = db::filed(&state.db).await?;
    let output_dir = state.output_dir();
    let mut problems = Vec::new();
    for photo in &photos {
        for (part, path) in files_of(photo) {
            let abs = output_dir.join(&path);
            let damage = if !abs.exists() {
                None
            } else if suspects.contains(&photo.id) {
                match damage(abs).await {
                    Some(damage) => Some(damage),
                    None => continue,
                }
            } else {
                continue;
            };
            problems.push(Problem {
                id: photo.id,
                name: photo.name.clone(),
                part,
                path,
                damage,
            });
        }
    }

    let unfiled = db::unfiled(&state.db)
        .await?
        .into_iter()
        .map(|photo| Unfiled {
            scan_missing: !photo.cut
                && source
                    .as_ref()
                    .is_some_and(|s| !s.join(&photo.source_path).exists()),
            id: photo.id,
            name: photo.name,
            path: photo.source_path,
            error: photo.error,
        })
        .collect();
    Ok(Report {
        filed: photos.len() as i64,
        checked,
        scans_found: source.is_some(),
        unfiled,
        problems,
    })
}

/// Without this, a drive that is not connected would look like an empty archive.
fn ensure_archive(state: &AppState) -> Result<()> {
    let dir = state.output_dir();
    ensure!(
        dir.is_dir(),
        "The archive folder {} is not there. Is its drive connected?",
        dir.display()
    );
    Ok(())
}

/// Read every file of `photos`, several at a time, until done or stopped. Returns
/// how many photos were looked at and which of them something is wrong with.
async fn read_all(
    state: &AppState,
    task_id: i64,
    photos: Vec<Filed>,
    channel: &Channel<ProgressEvent>,
) -> Result<(i64, HashSet<i64>)> {
    let total = photos.len() as i64;
    let output_dir = &state.output_dir();
    db::set_task_status(&state.db, task_id, "running", None).await?;
    let _ = channel.send(ProgressEvent::TaskStarted { task_id, total });

    // Asked for one by one as the reading goes on, so a stop takes effect.
    let photos = photos.into_iter().take_while(|_| !state.is_cancelled());
    let mut read = stream::iter(photos)
        .map(|photo| async move {
            let _ = channel.send(ProgressEvent::StepStarted {
                task_id,
                image_id: photo.id,
                step: CHECK.to_string(),
            });
            let mut wrong = None;
            for (_, path) in files_of(&photo) {
                wrong = wrong.or(damage(output_dir.join(path)).await);
            }
            (photo.id, wrong)
        })
        .buffer_unordered(pipeline::worker_count(&[]));
    let (mut sound, mut suspects) = (0, HashSet::new());
    while let Some((image_id, wrong)) = read.next().await {
        let status = if wrong.is_none() {
            sound += 1;
            "completed"
        } else {
            suspects.insert(image_id);
            "failed"
        };
        let failed = suspects.len() as i64;
        db::set_task_item(&state.db, task_id, image_id, status, None, wrong.as_deref()).await?;
        db::update_task_counts(&state.db, task_id, sound, failed).await?;
        let _ = channel.send(ProgressEvent::Progress {
            task_id,
            image_id,
            completed: sound,
            failed,
            total,
        });
    }

    let checked = sound + suspects.len() as i64;
    let status = if checked < total {
        "cancelled"
    } else {
        "completed"
    };
    db::set_task_status(&state.db, task_id, status, None).await?;
    let _ = channel.send(ProgressEvent::TaskCompleted {
        task_id,
        status: status.to_string(),
    });
    log::info!(
        "archive check {status}: {checked} of {total} photos, {} with a problem",
        suspects.len()
    );
    Ok((checked, suspects))
}

/// What is wrong with a file, in words, or `None` if it is sound. A decoder that
/// panics on it says something is wrong too.
async fn damage(path: PathBuf) -> Option<String> {
    match tauri::async_runtime::spawn_blocking(move || imaging::verify(&path)).await {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(format!("{e:#}")),
        Err(e) => Some(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    use image::{Rgb, RgbImage};

    use super::*;
    use crate::backs;
    use crate::imaging::{save_rgb, ArchiveFormat};
    use crate::models::Region;
    use crate::state::Settings;

    /// Something with grain, so that every part of the file says something.
    fn picture() -> RgbImage {
        let mut seed = 7u32;
        RgbImage::from_fn(320, 240, |x, y| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let grain = (seed >> 16) as u8 % 40;
            Rgb([(x / 2) as u8 + grain, (y / 2) as u8 + grain, 60 + grain])
        })
    }

    fn folder(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("pa_check_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    async fn setup(root: &Path, scans: usize) -> AppState {
        let (source, data) = (root.join("scans"), root.join("data"));
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(data.join("thumbnails")).unwrap();
        for n in 1..=scans {
            save_rgb(&picture(), &source.join(format!("SCAN_{n:04}.jpg"))).unwrap();
        }
        let db = db::init_pool(&data).await.unwrap();
        scan::scan_source(&db, source.clone()).await.unwrap();
        AppState {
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
        }
    }

    async fn id_of(state: &AppState, n: usize) -> i64 {
        sqlx::query_scalar("SELECT id FROM images WHERE filename = ?")
            .bind(format!("SCAN_{n:04}.jpg"))
            .fetch_one(&state.db)
            .await
            .unwrap()
    }

    async fn file(state: &AppState, n: usize) -> PathBuf {
        let img = db::get_image(&state.db, id_of(state, n).await)
            .await
            .unwrap()
            .unwrap();
        let rel = pipeline::do_organize(state, &img, &state.output_dir())
            .await
            .unwrap();
        db::refresh_status(&state.db, img.id).await.unwrap();
        state.output_dir().join(rel)
    }

    fn silent() -> Channel<ProgressEvent> {
        Channel::new(|_| Ok(()))
    }

    fn found(report: &Report) -> Vec<(i64, Part, bool)> {
        let mut found: Vec<_> = report
            .problems
            .iter()
            .map(|p| (p.id, p.part, p.damage.is_some()))
            .collect();
        found.sort_by_key(|f| f.0);
        found
    }

    #[test]
    fn it_lists_what_is_not_filed_missing_or_damaged() {
        let root = folder("report");
        tauri::async_runtime::block_on(async {
            let state = setup(&root, 9).await;
            let source = state.source_dir().unwrap();
            let ids: Vec<i64> = {
                let mut ids = vec![0];
                for n in 1..=9 {
                    ids.push(id_of(&state, n).await);
                }
                ids
            };

            // Nothing is filed and there is no archive folder yet: that is no error.
            let report = run(&state, &silent()).await.unwrap();
            assert_eq!((report.filed, report.checked), (0, 0));
            assert_eq!(report.unfiled.len(), 9);
            assert!(report.problems.is_empty());

            // 8 is the back of 7, and 9 is split: neither is a photo to file.
            backs::link(&state, &[(ids[7], ids[8])]).await.unwrap();
            let half = |x: f64| Region {
                x,
                y: 0.375,
                w: 0.4,
                h: 0.6,
                angle: 0.0,
            };
            crate::split::split(&state, ids[9], vec![half(0.25), half(0.75)])
                .await
                .unwrap();
            let mut files = vec![PathBuf::new()];
            for n in 1..=3 {
                files.push(file(&state, n).await);
            }
            let front = file(&state, 7).await;
            let upscale = "enhanced/unsorted/3.jpg";
            db::set_image_enhanced(&state.db, ids[3], upscale)
                .await
                .unwrap();

            let sound = state.output_dir().join(upscale);
            std::fs::create_dir_all(sound.parent().unwrap()).unwrap();
            std::fs::copy(&files[3], &sound).unwrap();
            // The undo copies of a photo that is done with were cleared or deleted.
            crate::snapshots::clear(&state, ids[1]).await.unwrap();
            std::fs::remove_dir_all(state.output_dir().join(".snapshots")).unwrap();
            let report = run(&state, &silent()).await.unwrap();
            assert_eq!(found(&report), []);
            assert_eq!((report.filed, report.checked), (4, 4));

            std::fs::remove_file(&files[1]).unwrap();
            let bytes = std::fs::read(&files[2]).unwrap();
            std::fs::write(&files[2], &bytes[..bytes.len() / 2]).unwrap();
            std::fs::remove_file(&sound).unwrap();
            let back = organize::back_rel(front.to_str().unwrap());
            std::fs::write(&back, b"").unwrap();
            // One scan is new, one that was never filed is gone, one could not be filed.
            save_rgb(&picture(), &source.join("SCAN_0010.jpg")).unwrap();
            std::fs::remove_file(source.join("SCAN_0005.jpg")).unwrap();
            db::set_image_failed(&state.db, ids[6], "boom")
                .await
                .unwrap();

            let report = run(&state, &silent()).await.unwrap();
            let mut expected = [
                (ids[1], Part::Photo, false),
                (ids[2], Part::Photo, true),
                (ids[3], Part::Upscale, false),
                (ids[7], Part::Back, true),
            ];
            expected.sort_by_key(|f| f.0);
            assert_eq!(found(&report), expected);
            let unfiled: Vec<_> = report
                .unfiled
                .iter()
                .map(|u| (u.path.as_str(), u.scan_missing, u.error.as_deref()))
                .collect();
            assert_eq!(
                unfiled,
                [
                    ("SCAN_0004.jpg", false, None),
                    ("SCAN_0005.jpg", true, None),
                    ("SCAN_0006.jpg", false, Some("boom")),
                    ("SCAN_0009.jpg#1", false, None),
                    ("SCAN_0009.jpg#2", false, None),
                    ("SCAN_0010.jpg", false, None),
                ]
            );
            // It only looks: a photo with a damaged file is not one that failed.
            let img = db::get_image(&state.db, ids[2]).await.unwrap().unwrap();
            assert_eq!((img.status.as_str(), img.error), ("organized", None));
            assert!(!state.running.load(std::sync::atomic::Ordering::SeqCst));
            let task = db::list_tasks(&state.db).await.unwrap().remove(0);
            assert_eq!(
                (
                    task.status.as_str(),
                    task.completed_images,
                    task.failed_images
                ),
                ("completed", 0, 4)
            );

            // Without the scans the archive can still be checked.
            std::fs::rename(&source, root.join("elsewhere")).unwrap();
            let report = run(&state, &silent()).await.unwrap();
            assert!(!report.scans_found);
            assert!(report.unfiled.iter().all(|u| !u.scan_missing));
            assert_eq!(report.problems.len(), 4);

            // Without the archive there is nothing to say about it.
            std::fs::rename(state.output_dir(), root.join("unplugged")).unwrap();
            let error = run(&state, &silent()).await.unwrap_err().to_string();
            assert!(error.contains("is not there"), "{error}");
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn stopped_half_way_it_still_knows_what_is_missing() {
        let root = folder("stop");
        tauri::async_runtime::block_on(async {
            let state = Arc::new(setup(&root, 30).await);
            let mut files = Vec::new();
            for n in 1..=30 {
                files.push(file(&state, n).await);
            }
            std::fs::remove_file(&files[29]).unwrap();
            let stopper = state.clone();
            let channel = Channel::new(move |body| {
                if let tauri::ipc::InvokeResponseBody::Json(json) = body {
                    if json.contains("\"type\":\"progress\"") {
                        let task = *stopper.current_task.lock().unwrap();
                        stopper.request_cancel(task.unwrap());
                    }
                }
                Ok(())
            });
            let report = run(&state, &channel).await.unwrap();
            assert_eq!(report.filed, 30);
            assert!((1..30).contains(&report.checked), "{}", report.checked);
            assert_eq!(
                found(&report),
                [(id_of(&state, 30).await, Part::Photo, false)]
            );
            let task = db::list_tasks(&state.db).await.unwrap().remove(0);
            assert_eq!(task.status, "cancelled");
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Photos can be edited while the check runs, and move with a new date.
    #[test]
    fn a_photo_that_moved_meanwhile_is_not_missing() {
        let root = folder("moved");
        tauri::async_runtime::block_on(async {
            let state = Arc::new(setup(&root, 6).await);
            state.settings.lock().unwrap().archive_format = ArchiveFormat::Png;
            for n in 1..=6 {
                file(&state, n).await;
            }
            let id = id_of(&state, 6).await;
            let editor = state.clone();
            let moved = AtomicBool::new(false);
            let channel = Channel::new(move |_| {
                if !moved.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    let state = editor.clone();
                    std::thread::spawn(move || {
                        tauri::async_runtime::block_on(async {
                            let date = crate::dates::PhotoDate::new(
                                Some(1978),
                                None,
                                crate::dates::Precision::Exact,
                            );
                            db::update_image_meta(&state.db, id, date, None, None)
                                .await
                                .unwrap();
                            let img = db::get_image(&state.db, id).await.unwrap().unwrap();
                            pipeline::refile(&state, &img, false).await.unwrap();
                        })
                    })
                    .join()
                    .unwrap();
                }
                Ok(())
            });
            let report = run(&state, &channel).await.unwrap();
            assert_eq!(found(&report), []);
            assert_eq!(report.checked, 6);
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }
}
