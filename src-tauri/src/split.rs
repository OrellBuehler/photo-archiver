//! A scan with several photos on it, split into photos of their own.
//!
//! Each photo cut from a scan is a row of its own that points back at the scan.
//! Its "scan" is the cut-out stored under `<output>/.splits/<scan id>/<n>.jpg`,
//! so dating, restoring, undoing, cropping by hand and filing treat it like any
//! other photo. A scan is split for as long as photos point at it; it then
//! leaves every list and count, and returns when the last of them is gone.
//! The original scan file is never touched.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Result};
use image::RgbImage;

use crate::db::{self, NewPart};
use crate::imaging;
use crate::models::{Detection, ImageRecord, PartCut, Region, Rejoin};
use crate::pipeline;
use crate::regions;
use crate::state::AppState;

const BUSY: &str = "This photo is being restored right now";

fn cut_rel(parent: i64, index: i64) -> String {
    format!(".splits/{parent}/{index}.jpg")
}

async fn get(state: &AppState, id: i64) -> Result<ImageRecord> {
    db::get_image(&state.db, id)
        .await?
        .ok_or_else(|| anyhow!("Image not found"))
}

/// The file a photo starts from: its scan, or for a photo cut from one, the
/// cut-out. A cut-out that went missing is cut again from the scan it came from.
pub async fn scan_path(state: &AppState, img: &ImageRecord) -> Result<PathBuf> {
    let (Some(rel), Some(_)) = (&img.base_path, img.parent_id) else {
        return state
            .source_dir()
            .map(|s| s.join(&img.source_path))
            .ok_or_else(|| anyhow!("No source folder selected"));
    };
    let abs = state.output_dir().join(rel);
    if !abs.exists() {
        recut(state, img, &abs).await?;
    }
    Ok(abs)
}

/// The scan file this photo ultimately comes from, however often it was split.
pub async fn original(state: &AppState, img: &ImageRecord) -> Result<PathBuf> {
    let mut at = img.clone();
    while let Some(parent) = at.parent_id {
        at = get(state, parent).await?;
    }
    state
        .source_dir()
        .map(|s| s.join(&at.source_path))
        .ok_or_else(|| anyhow!("No source folder selected"))
}

async fn recut(state: &AppState, img: &ImageRecord, abs: &Path) -> Result<()> {
    let parent = get(
        state,
        img.parent_id
            .ok_or_else(|| anyhow!("Not cut from a scan"))?,
    )
    .await?;
    let part: PartCut = serde_json::from_str(
        img.split_region
            .as_deref()
            .ok_or_else(|| anyhow!("The place of this photo on its scan is not known"))?,
    )?;
    let from = Box::pin(scan_path(state, &parent)).await?;
    let to = abs.to_path_buf();
    tauri::async_runtime::spawn_blocking(move || -> Result<()> {
        let cut = regions::cut(&imaging::open_oriented(&from)?, &part)?;
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir)?;
        }
        imaging::save_rgb(&cut, &to)
    })
    .await??;
    Ok(())
}

/// The photos the detection sees on a scan, for the editor to start from.
pub async fn detect(state: &AppState, id: i64) -> Result<Detection> {
    let img = get(state, id).await?;
    let path = scan_path(state, &img).await?;
    tauri::async_runtime::spawn_blocking(move || -> Result<Detection> {
        let scan = imaging::open_oriented(&path)?;
        Ok(Detection {
            width: scan.width(),
            height: scan.height(),
            regions: regions::detect(&scan),
        })
    })
    .await?
}

struct Cut {
    part: PartCut,
    jpeg: Vec<u8>,
    size: (u32, u32),
}

fn make_cuts(scan: &RgbImage, wanted: &[Region]) -> Result<Vec<Cut>> {
    let plan = regions::plan(wanted, scan.height() as f64 / scan.width() as f64)?;
    plan.into_iter()
        .map(|part| {
            let out = regions::cut(scan, &part)?;
            Ok(Cut {
                part,
                jpeg: imaging::encode_jpeg(&out)?,
                size: out.dimensions(),
            })
        })
        .collect()
}

/// Split a scan at the regions the user drew. Its photos take the scan's date,
/// title, caption and folder. A scan that was already filed or restored loses that copy:
/// the photos cut from it take its place.
pub async fn split(state: &AppState, id: i64, wanted: Vec<Region>) -> Result<Vec<ImageRecord>> {
    if state.is_busy(id) {
        bail!(BUSY);
    }
    let parent = get(state, id).await?;
    check(&parent, wanted.len())?;
    let path = scan_path(state, &parent).await?;
    let cuts = tauri::async_runtime::spawn_blocking(move || {
        make_cuts(&imaging::open_oriented(&path)?, &wanted)
    })
    .await??;
    store(state, &parent, cuts).await
}

fn check(parent: &ImageRecord, count: usize) -> Result<()> {
    if parent.parts > 0 {
        bail!("This scan is already split into photos");
    }
    if parent.back_of.is_some() || parent.back_id.is_some() {
        bail!("A print with a back, or the back of one, cannot be split: unlink the back first");
    }
    if count < 2 {
        bail!("Mark at least two photos to split a scan");
    }
    if count > regions::MAX_PARTS {
        bail!(
            "A scan can be split into at most {} photos",
            regions::MAX_PARTS
        );
    }
    Ok(())
}

async fn store(state: &AppState, parent: &ImageRecord, cuts: Vec<Cut>) -> Result<Vec<ImageRecord>> {
    let output_dir = state.output_dir();
    let dir = output_dir.join(format!(".splits/{}", parent.id));
    let stem = parent.scan_id.clone().unwrap_or_else(|| {
        std::path::Path::new(&parent.filename)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| parent.filename.clone())
    });

    let mut parts = Vec::with_capacity(cuts.len());
    let written = (|| -> Result<()> {
        std::fs::create_dir_all(&dir)?;
        for (n, cut) in cuts.iter().enumerate() {
            let index = n as i64 + 1;
            let rel = cut_rel(parent.id, index);
            std::fs::write(output_dir.join(&rel), &cut.jpeg)?;
            parts.push(NewPart {
                index,
                filename: format!("{stem}-{index}.jpg"),
                region: serde_json::to_string(&cut.part)?,
                base_path: rel,
                width: cut.size.0 as i64,
                height: cut.size.1 as i64,
                file_size: cut.jpeg.len() as i64,
            });
        }
        Ok(())
    })();
    let ids = match written {
        Ok(()) => db::insert_parts(&state.db, parent, &parts).await,
        Err(e) => Err(e),
    };
    let ids = match ids {
        Ok(ids) => ids,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
    };
    log::info!("split image {} into {} photos", parent.id, ids.len());

    if parent.organized_path.is_some() || parent.enhanced_path.is_some() {
        pipeline::reset_image(state, parent).await?;
    }
    let _ = std::fs::remove_file(state.thumbnails_dir().join(format!("{}.jpg", parent.id)));
    db::list_parts(&state.db, parent.id).await
}

/// Split a scan on the regions the detection is sure about, for a whole batch.
/// Returns how many photos it made; 0 means the scan was left alone, because it
/// is not a plain unworked scan or does not clearly show several prints. A
/// scan that cannot be read is an error.
pub async fn auto(state: &AppState, id: i64) -> Result<usize> {
    let img = get(state, id).await?;
    if img.parent_id.is_some()
        || img.parts > 0
        || img.organized_path.is_some()
        || img.back_of.is_some()
        || img.back_id.is_some()
    {
        return Ok(0);
    }
    let path = scan_path(state, &img).await?;
    let cuts = tauri::async_runtime::spawn_blocking(move || -> Result<Option<Vec<Cut>>> {
        let scan = imaging::open_oriented(&path)?;
        let found = regions::detect(&scan);
        if found.len() < 2 || found.iter().any(|f| !f.confident) {
            return Ok(None);
        }
        let wanted: Vec<Region> = found.iter().map(|f| f.region).collect();
        make_cuts(&scan, &wanted).map(Some)
    })
    .await??;
    match cuts {
        Some(cuts) => Ok(store(state, &img, cuts).await?.len()),
        None => Ok(0),
    }
}

/// Undo a split: the photos cut from the scan go, and the scan is whole again.
/// If any of them was worked on (filed, restored, given its own date, title or
/// folder, or split further) nothing happens until the caller asks again with
/// `force`, since that work goes with them.
pub async fn rejoin(state: &AppState, id: i64, force: bool) -> Result<Rejoin> {
    let parent = get(state, id).await?;
    let photos = parent.parts;
    if photos == 0 {
        bail!("This scan was not split");
    }
    let below = db::descendants(&state.db, &[id]).await?;
    if state.is_busy(id) || below.iter().any(|&i| state.is_busy(i)) {
        bail!(BUSY);
    }
    let edited = db::edited_parts(&state.db, id).await?;
    if edited > 0 && !force {
        return Ok(Rejoin {
            rejoined: false,
            photos,
            edited,
        });
    }
    let recs = db::fetch_images(&state.db, &below).await?;
    crate::backs::drop_copies(state, &recs).await?;
    discard(state, &recs);
    forget_cuts(&state.output_dir(), id);
    db::delete_images(&state.db, &below).await?;
    log::info!("rejoined image {id}: removed {} photos", below.len());
    Ok(Rejoin {
        rejoined: true,
        photos,
        edited,
    })
}

/// Remove everything these photos left on disk: filed and upscaled copies, undo
/// states, cached thumbnail, and the cut-outs of the photos cut from them.
pub fn discard(state: &AppState, recs: &[ImageRecord]) {
    let output_dir = state.output_dir();
    let thumbs = state.thumbnails_dir();
    for r in recs {
        for p in [&r.organized_path, &r.enhanced_path, &r.base_path]
            .into_iter()
            .flatten()
        {
            let _ = std::fs::remove_file(output_dir.join(p));
        }
        let _ = std::fs::remove_file(thumbs.join(format!("{}.jpg", r.id)));
        let _ = std::fs::remove_dir_all(output_dir.join(format!(".snapshots/{}", r.id)));
        forget_cuts(&output_dir, r.id);
        if let Some(parent) = r.parent_id {
            // The last cut-out of a scan takes its folder along.
            let _ = std::fs::remove_dir(output_dir.join(format!(".splits/{parent}")));
            let _ = std::fs::remove_dir(output_dir.join(".splits"));
        }
    }
}

/// Delete the cut-outs of the photos cut from one scan, and the folders they
/// leave empty.
fn forget_cuts(output_dir: &Path, scan: i64) {
    let _ = std::fs::remove_dir_all(output_dir.join(format!(".splits/{scan}")));
    let _ = std::fs::remove_dir(output_dir.join(".splits"));
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    use tauri::ipc::{Channel, InvokeResponseBody};

    use super::*;
    use crate::dates::{PhotoDate, Precision};
    use crate::models::{CropRect, ImageFilters};
    use crate::regions::fixtures::{sheet, sheet_of, spec, Look, Print, Spec};
    use crate::state::Settings;

    const THREE: [Print; 3] = [
        (300.0, 260.0, 360.0, 260.0, 4.0),
        (850.0, 280.0, 300.0, 400.0, -6.0),
        (500.0, 700.0, 440.0, 300.0, 1.5),
    ];
    const ONE: [Print; 1] = [(600.0, 500.0, 800.0, 600.0, 2.0)];
    // Two prints edge to edge: one wide print as far as anyone can tell.
    const TOUCHING: [Print; 2] = [
        (400.0, 300.0, 400.0, 300.0, 0.0),
        (800.0, 300.0, 400.0, 300.0, 0.0),
    ];

    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("pa_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    /// A library of scans named `SCAN_0001.jpg`… in the order given: each a
    /// sheet of the prints on a bed of the given brightness.
    async fn setup(root: &Path, scans: &[(u8, &[Print])]) -> AppState {
        let images: Vec<RgbImage> = scans
            .iter()
            .map(|(bed, prints)| sheet(1200, 1000, *bed, prints))
            .collect();
        library(root, &images).await
    }

    /// The same for scans that are already made.
    async fn library(root: &Path, scans: &[RgbImage]) -> AppState {
        let (source, data) = (root.join("scans"), root.join("data"));
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(data.join("thumbnails")).unwrap();
        let db = db::init_pool(&data).await.unwrap();
        // One at a time, so the ids follow the names.
        for (n, img) in scans.iter().enumerate() {
            imaging::save_rgb(img, &source.join(format!("SCAN_{:04}.jpg", n + 1))).unwrap();
            crate::scan::scan_source(&db, source.clone()).await.unwrap();
        }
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

    /// Run a batch and return what it reported: the events as JSON, and its status.
    async fn run_batch(
        state: &AppState,
        ids: &[i64],
        steps: &[&str],
        force: bool,
    ) -> (Vec<String>, String) {
        let steps: Vec<String> = steps.iter().map(|s| s.to_string()).collect();
        let task = db::create_task(&state.db, "[]", ids.len() as i64)
            .await
            .unwrap();
        db::add_task_items(&state.db, task, ids).await.unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        let channel = Channel::new(move |body| {
            if let InvokeResponseBody::Json(json) = body {
                seen.lock().unwrap().push(json);
            }
            Ok(())
        });
        let status = pipeline::run(state, task, ids.to_vec(), steps, force, &channel)
            .await
            .unwrap();
        state.finish();
        let events = events.lock().unwrap().clone();
        (events, status)
    }

    /// How many photos each scan of a batch was split into, by scan.
    fn splits(events: &[String]) -> Vec<(i64, i64)> {
        let mut out: Vec<(i64, i64)> = events
            .iter()
            .filter(|e| e.contains("\"type\":\"image_split\""))
            .map(|e| {
                let v: serde_json::Value = serde_json::from_str(e).unwrap();
                (
                    v["image_id"].as_i64().unwrap(),
                    v["photos"].as_i64().unwrap(),
                )
            })
            .collect();
        out.sort();
        out
    }

    async fn get(state: &AppState, id: i64) -> ImageRecord {
        db::get_image(&state.db, id).await.unwrap().unwrap()
    }

    async fn listed(state: &AppState) -> Vec<i64> {
        let mut ids = db::list_image_ids(&state.db, &ImageFilters::default())
            .await
            .unwrap();
        ids.sort();
        ids
    }

    fn dims(path: &Path) -> (u32, u32) {
        image::image_dimensions(path).unwrap()
    }

    /// A scan with 16 bits is split on what it looks like in 8, and the photos
    /// cut from it are 8-bit JPEGs, like every cut-out.
    #[test]
    fn a_16_bit_scan_is_split_into_8_bit_photos() {
        let root = scratch("split_deep");
        tauri::async_runtime::block_on(async {
            let state = setup(&root, &[]).await;
            let sheet8 = sheet(1200, 1000, 250, &THREE);
            let deep = imaging::Rgb16Image::from_fn(1200, 1000, |x, y| {
                let p = sheet8.get_pixel(x, y);
                image::Rgb(p.0.map(|v| (v as u16 * 257).saturating_sub(((x + y) % 90) as u16)))
            });
            let source = root.join("scans");
            imaging::save_photo(
                &imaging::Photo::Sixteen(deep),
                &source.join("SCAN_0001.tif"),
            )
            .unwrap();
            crate::scan::scan_source(&state.db, source).await.unwrap();

            let seen = detect(&state, 1).await.unwrap();
            assert_eq!(
                (seen.width, seen.height, seen.regions.len()),
                (1200, 1000, 3)
            );
            let wanted: Vec<Region> = seen.regions.iter().map(|f| f.region).collect();
            let kids = split(&state, 1, wanted).await.unwrap();
            assert_eq!(kids.len(), 3);
            for (i, k) in kids.iter().enumerate() {
                let cut = state.output_dir().join(format!(".splits/1/{}.jpg", i + 1));
                assert_eq!(imaging::bits_per_channel(&cut).unwrap(), 8);
                let (w, h) = dims(&cut);
                assert_eq!((k.width, k.height), (Some(w as i64), Some(h as i64)));
            }
            // And a batch restores them as photos of their own, in the archive's format.
            state.settings.lock().unwrap().archive_format = crate::imaging::ArchiveFormat::Tiff;
            let ids: Vec<i64> = kids.iter().map(|k| k.id).collect();
            run_batch(&state, &ids, &["organize", "restore_color"], false).await;
            for id in ids {
                let rel = get(&state, id).await.organized_path.unwrap();
                assert!(rel.ends_with(".tif"), "{rel}");
                assert_eq!(
                    imaging::bits_per_channel(&state.output_dir().join(rel)).unwrap(),
                    8
                );
            }
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_scan_is_split_into_photos_that_work_like_any_other() {
        let root = scratch("split_flow");
        tauri::async_runtime::block_on(async {
            let state = setup(&root, &[(250, &THREE), (250, &ONE)]).await;
            let out = state.output_dir();
            let scan_file = root.join("scans/SCAN_0001.jpg");
            let original = std::fs::read(&scan_file).unwrap();
            let date = PhotoDate::new(Some(1978), Some(6), Precision::Exact);
            db::update_image_meta(
                &state.db,
                1,
                date,
                Some("Oma".into()),
                Some("Am See".into()),
            )
            .await
            .unwrap();
            db::set_folder(&state.db, &[1], Some("Fest")).await.unwrap();

            // The editor starts from what detection sees.
            let seen = detect(&state, 1).await.unwrap();
            assert_eq!(
                (seen.width, seen.height, seen.regions.len()),
                (1200, 1000, 3)
            );
            assert!(seen.regions.iter().all(|f| f.confident));
            let wanted: Vec<Region> = seen.regions.iter().map(|f| f.region).collect();

            // Nothing is made from a split that makes no sense.
            assert!(split(&state, 1, wanted[..1].to_vec()).await.is_err());
            assert!(split(&state, 1, vec![wanted[0]; regions::MAX_PARTS + 1])
                .await
                .is_err());
            let mut flat = wanted.clone();
            flat[1].w = 0.0;
            assert!(split(&state, 1, flat).await.is_err());
            state.set_busy(&[1]);
            assert!(split(&state, 1, wanted.clone()).await.is_err());
            state.release(1);
            assert_eq!(get(&state, 1).await.parts, 0);
            assert!(!out.join(".splits").exists());

            let kids = split(&state, 1, wanted.clone()).await.unwrap();
            assert_eq!(kids.len(), 3);
            let ids: Vec<i64> = kids.iter().map(|k| k.id).collect();
            assert_eq!(ids, [3, 4, 5]);
            for (i, k) in kids.iter().enumerate() {
                let rel = format!(".splits/1/{}.jpg", i + 1);
                assert_eq!(k.base_path.as_deref(), Some(rel.as_str()));
                assert_eq!(k.filename, format!("SCAN_0001-{}.jpg", i + 1));
                assert_eq!(
                    (k.parent_id, k.split_index, k.parts),
                    (Some(1), Some(i as i64 + 1), 0)
                );
                // Each cut-out holds its print with a little of the bed around it.
                let (w, h) = dims(&out.join(&rel));
                assert_eq!((k.width, k.height), (Some(w as i64), Some(h as i64)));
                let print = THREE[i];
                let (pw, ph) = (print.2 as u32, print.3 as u32);
                assert!(
                    w >= pw - 8 && w <= pw + 40 && h >= ph - 8 && h <= ph + 40,
                    "{i}: {w}x{h}"
                );
                // They take the scan's date, title, caption and folder.
                assert_eq!(
                    (k.year, k.month, k.title.as_deref(), k.caption.as_deref()),
                    (Some(1978), Some(6), Some("Oma"), Some("Am See"))
                );
                assert_eq!(
                    (k.folder.as_deref(), k.status.as_str()),
                    (Some("Fest"), "new")
                );
            }
            // The scan is hidden but kept, and the scan file is untouched.
            assert_eq!(listed(&state).await, [2, 3, 4, 5]);
            assert_eq!(get(&state, 1).await.parts, 3);
            assert_eq!(std::fs::read(&scan_file).unwrap(), original);
            let stats = db::image_stats(&state.db, &ImageFilters::default())
                .await
                .unwrap();
            assert_eq!((stats.total, stats.split_scans), (4, 1));
            assert!(
                split(&state, 1, wanted.clone()).await.is_err(),
                "split twice"
            );
            assert!(crate::commands::delete_photos(&state, &[1], false)
                .await
                .is_err());
            assert!(crate::commands::crop_one(
                &state,
                1,
                0.0,
                CropRect {
                    x: 0.0,
                    y: 0.0,
                    w: 1.0,
                    h: 1.0
                }
            )
            .await
            .is_err());

            // The photo restores from its own cut-out; the margin is cropped off then.
            let kid = ids[0];
            assert!(db::applied_steps(&state.db, kid).await.unwrap().is_empty());
            let cut = dims(&out.join(".splits/1/1.jpg"));
            run_batch(&state, &[kid], &["organize", "crop"], false).await;
            let k = get(&state, kid).await;
            assert_eq!(k.status, "restored");
            assert_eq!(
                k.organized_path.as_deref(),
                Some("organized/Fest/1978/1978-06_SCAN_0001-1_3.jpg")
            );
            let framed = dims(&out.join(k.organized_path.as_ref().unwrap()));
            assert!(
                framed.0 < cut.0 && framed.1 < cut.1,
                "{framed:?} in {cut:?}"
            );
            // What is left is the print and the few pixels of bed the crop keeps.
            assert!(
                framed.0.abs_diff(370) < 10 && framed.1.abs_diff(270) < 10,
                "{framed:?}"
            );
            assert_eq!(db::applied_steps(&state.db, kid).await.unwrap(), ["crop"]);

            // Compare and peek show the photo's own cut-out; starting over goes back to it.
            let k = get(&state, kid).await;
            assert_eq!(
                scan_path(&state, &k).await.unwrap(),
                out.join(".splits/1/1.jpg")
            );
            run_batch(&state, &[kid], &["organize"], true).await;
            let k = get(&state, kid).await;
            assert_eq!(k.status, "organized");
            assert_eq!(dims(&out.join(k.organized_path.as_ref().unwrap())), cut);
            assert!(db::applied_steps(&state.db, kid).await.unwrap().is_empty());
            assert_eq!(get(&state, 1).await.parts, 3);

            // By hand, and dating it, work as they do on any photo.
            let hand = CropRect {
                x: 0.1,
                y: 0.1,
                w: 0.5,
                h: 0.5,
            };
            let k = crate::commands::crop_one(&state, kid, 0.0, hand)
                .await
                .unwrap();
            assert_eq!(
                (k.width, k.height),
                (Some(cut.0 as i64 / 2), Some(cut.1 as i64 / 2))
            );
            db::update_image_meta(
                &state.db,
                kid,
                PhotoDate::new(Some(1979), None, Precision::Circa),
                None,
                None,
            )
            .await
            .unwrap();
            let moved = crate::pipeline::refile(&state, &get(&state, kid).await, false)
                .await
                .unwrap();
            assert_eq!(
                moved.as_deref(),
                Some("organized/Fest/1979/1979-ca_SCAN_0001-1_3.jpg")
            );
            assert!(out.join(moved.unwrap()).exists());

            // A cut-out that went missing is cut again, exactly as before.
            let second = out.join(".splits/1/2.jpg");
            let before = std::fs::read(&second).unwrap();
            std::fs::remove_file(&second).unwrap();
            assert_eq!(
                scan_path(&state, &get(&state, ids[1]).await).await.unwrap(),
                second
            );
            assert_eq!(std::fs::read(&second).unwrap(), before);

            // The photos can be told from each other by their look.
            let hashes: Vec<_> = (1..=3)
                .map(|n| crate::hash::phash(&out.join(format!(".splits/1/{n}.jpg"))).unwrap())
                .collect();
            assert!(hashes[0] != hashes[1] && hashes[1] != hashes[2]);

            // Taking one away leaves the others and the scan split.
            assert_eq!(
                crate::commands::delete_photos(&state, &ids[2..], false)
                    .await
                    .unwrap(),
                1
            );
            assert!(!out.join(".splits/1/3.jpg").exists());
            assert_eq!(
                (get(&state, 1).await.parts, listed(&state).await),
                (2, vec![2, 3, 4])
            );

            // Undoing the split asks first, since one photo was worked on …
            let r = rejoin(&state, 1, false).await.unwrap();
            assert_eq!((r.rejoined, r.photos, r.edited), (false, 2, 1));
            assert_eq!(listed(&state).await, [2, 3, 4]);
            let filed = out.join(get(&state, kid).await.organized_path.unwrap());
            assert!(filed.exists());
            // … and then everything made from it goes, and only that.
            let r = rejoin(&state, 1, true).await.unwrap();
            assert_eq!((r.rejoined, r.photos, r.edited), (true, 2, 1));
            assert_eq!(listed(&state).await, [1, 2]);
            assert!(!filed.exists());
            assert!(
                !out.join(".splits").exists() && !out.join(format!(".snapshots/{kid}")).exists()
            );
            assert!(db::get_image(&state.db, kid).await.unwrap().is_none());
            let scan = get(&state, 1).await;
            assert_eq!((scan.parts, scan.status.as_str()), (0, "new"));
            assert_eq!(std::fs::read(&scan_file).unwrap(), original);
            assert!(
                rejoin(&state, 1, true).await.is_err(),
                "nothing left to rejoin"
            );
            let stats = db::image_stats(&state.db, &ImageFilters::default())
                .await
                .unwrap();
            assert_eq!((stats.total, stats.split_scans), (2, 0));

            // And it can be split again, cleanly; with no work done, rejoining just goes.
            assert_eq!(split(&state, 1, wanted).await.unwrap().len(), 3);
            let r = rejoin(&state, 1, false).await.unwrap();
            assert_eq!((r.rejoined, r.edited), (true, 0));
            assert_eq!(listed(&state).await, [1, 2]);
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_scan_that_was_restored_is_split_from_the_scan_and_loses_its_copy() {
        let root = scratch("split_filed");
        tauri::async_runtime::block_on(async {
            let state = setup(&root, &[(250, &ONE)]).await;
            let out = state.output_dir();
            run_batch(&state, &[1], &["organize", "crop"], false).await;
            let filed = out.join(get(&state, 1).await.organized_path.unwrap());
            assert!(filed.exists());

            // Two photos drawn by hand, a square one and a turned one.
            let drawn = vec![
                Region {
                    x: 0.3,
                    y: 0.4,
                    w: 0.3,
                    h: 0.3,
                    angle: 0.0,
                },
                Region {
                    x: 0.75,
                    y: 0.4,
                    w: 0.3,
                    h: 0.25,
                    angle: 12.0,
                },
            ];
            let kids = split(&state, 1, drawn).await.unwrap();
            assert_eq!(kids.len(), 2);
            let scan = get(&state, 1).await;
            assert_eq!((scan.organized_path, scan.status.as_str()), (None, "new"));
            assert!(!filed.exists());
            assert_eq!(listed(&state).await, [2, 3]);
            // The turned one comes out upright, so it is wider than tall.
            let (w, h) = (kids[1].width.unwrap(), kids[1].height.unwrap());
            assert!(w.abs_diff(378) < 4 && h.abs_diff(318) < 4, "{w}x{h}");
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_photo_cut_from_a_photo_comes_back_to_its_scan() {
        let root = scratch("split_nested");
        tauri::async_runtime::block_on(async {
            let state = setup(&root, &[(250, &THREE)]).await;
            let out = state.output_dir();
            let found = detect(&state, 1).await.unwrap();
            let wanted: Vec<Region> = found.regions.iter().map(|f| f.region).collect();
            let kids = split(&state, 1, wanted).await.unwrap();

            // The first print is cut in two by hand, in its own units.
            let first = detect(&state, kids[0].id).await.unwrap();
            assert_eq!(
                (first.width as i64, first.height as i64),
                (kids[0].width.unwrap(), kids[0].height.unwrap())
            );
            let h = first.height as f64 / first.width as f64;
            let halves = vec![
                Region {
                    x: 0.25,
                    y: h / 2.0,
                    w: 0.4,
                    h: h * 0.9,
                    angle: 0.0,
                },
                Region {
                    x: 0.75,
                    y: h / 2.0,
                    w: 0.4,
                    h: h * 0.9,
                    angle: 0.0,
                },
            ];
            let deeper = split(&state, kids[0].id, halves).await.unwrap();
            assert_eq!(deeper.len(), 2);
            assert_eq!(deeper[0].base_path.as_deref(), Some(".splits/2/1.jpg"));
            assert_eq!(deeper[0].source_path, "SCAN_0001.jpg#1#1");
            assert!(out.join(".splits/2/2.jpg").exists());
            assert_eq!(listed(&state).await, [3, 4, 5, 6]);
            assert_eq!(
                original(&state, &deeper[1]).await.unwrap(),
                root.join("scans/SCAN_0001.jpg")
            );

            // Undoing the outer split asks, because a photo was split further.
            let r = rejoin(&state, 1, false).await.unwrap();
            assert_eq!((r.rejoined, r.photos, r.edited), (false, 3, 1));
            // Undoing the inner one is free, and brings that photo back.
            let r = rejoin(&state, kids[0].id, false).await.unwrap();
            assert_eq!((r.rejoined, r.photos, r.edited), (true, 2, 0));
            assert_eq!(listed(&state).await, [2, 3, 4]);
            assert!(!out.join(".splits/2").exists() && out.join(".splits/1/1.jpg").exists());

            // Split again, and the whole thing goes in one go.
            let again = split(
                &state,
                kids[0].id,
                vec![
                    Region {
                        x: 0.25,
                        y: h / 2.0,
                        w: 0.4,
                        h: h * 0.9,
                        angle: 0.0,
                    },
                    Region {
                        x: 0.75,
                        y: h / 2.0,
                        w: 0.4,
                        h: h * 0.9,
                        angle: 0.0,
                    },
                ],
            )
            .await
            .unwrap();
            assert_eq!(again.len(), 2);
            let r = rejoin(&state, 1, true).await.unwrap();
            assert_eq!((r.rejoined, r.photos), (true, 3));
            assert_eq!(listed(&state).await, [1]);
            assert!(!out.join(".splits").exists());
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_rescan_neither_doubles_a_split_scan_nor_loses_its_photos() {
        let root = scratch("split_rescan");
        tauri::async_runtime::block_on(async {
            let state = setup(&root, &[(250, &THREE), (250, &ONE)]).await;
            let source = state.source_dir().unwrap();
            let found = detect(&state, 1).await.unwrap();
            let wanted: Vec<Region> = found.regions.iter().map(|f| f.region).collect();
            let kids = split(&state, 1, wanted).await.unwrap();
            let rows = || async {
                sqlx::query_as::<_, (i64, String)>("SELECT id, source_path FROM images ORDER BY id")
                    .fetch_all(&state.db)
                    .await
                    .unwrap()
            };
            let before = rows().await;
            assert_eq!(before.len(), 5);

            // Nothing changed: nothing is added, the scan stays split.
            assert_eq!(
                crate::scan::scan_source(&state.db, source.clone())
                    .await
                    .unwrap(),
                0
            );
            assert_eq!(rows().await, before);
            assert_eq!(get(&state, 1).await.parts, 3);

            // The scan file was saved again and differs: the same row is updated, still split.
            imaging::save_rgb(
                &sheet(1200, 1010, 250, &THREE),
                &source.join("SCAN_0001.jpg"),
            )
            .unwrap();
            assert_eq!(
                crate::scan::scan_source(&state.db, source.clone())
                    .await
                    .unwrap(),
                0
            );
            assert_eq!(rows().await, before);
            let scan = get(&state, 1).await;
            assert_eq!((scan.height, scan.parts), (Some(1010), 3));
            let now = db::list_parts(&state.db, 1).await.unwrap();
            assert_eq!(now.iter().map(|k| k.id).collect::<Vec<_>>(), [3, 4, 5]);
            assert_eq!(now[0].split_region, kids[0].split_region);
            assert_eq!(listed(&state).await, [2, 3, 4, 5]);

            // A new scan is picked up as usual.
            imaging::save_rgb(&sheet(1200, 1000, 250, &ONE), &source.join("SCAN_0003.jpg"))
                .unwrap();
            assert_eq!(
                crate::scan::scan_source(&state.db, source).await.unwrap(),
                1
            );
            assert_eq!(listed(&state).await, [2, 3, 4, 5, 7]);
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_batch_splits_only_scans_that_clearly_hold_several_photos() {
        let root = scratch("split_batch");
        tauri::async_runtime::block_on(async {
            let state = setup(
                &root,
                &[
                    (250, &THREE),    // 1: white bed, three prints
                    (250, &ONE),      // 2: one print
                    (250, &[]),       // 3: nothing on it
                    (250, &THREE),    // 4: three prints, but already restored
                    (250, &TOUCHING), // 5: two prints that cannot be told apart
                    (6, &THREE),      // 6: black bed, three prints
                ],
            )
            .await;
            run_batch(&state, &[4], &["organize"], false).await;
            let filed = state
                .output_dir()
                .join(get(&state, 4).await.organized_path.unwrap());

            let all: Vec<i64> = (1..=6).collect();
            let (events, status) = run_batch(&state, &all, &[pipeline::SPLIT], false).await;
            assert_eq!(status, "completed");
            assert_eq!(
                splits(&events),
                [(1, 3), (2, 0), (3, 0), (4, 0), (5, 0), (6, 3)]
            );
            let mut parts = Vec::new();
            for id in [1, 2, 4, 5, 6] {
                parts.push(get(&state, id).await.parts);
            }
            assert_eq!(parts, [3, 0, 0, 0, 3]);
            assert!(filed.exists());
            assert_eq!(get(&state, 4).await.status, "organized");
            assert_eq!(listed(&state).await, [2, 3, 4, 5, 7, 8, 9, 10, 11, 12]);
            let t = db::get_task(&state.db, 2).await.unwrap().unwrap();
            assert_eq!((t.completed_images, t.failed_images), (6, 0));

            // Going over it again, with the photos included, adds nothing.
            let every = listed(&state).await;
            let (events, _) = run_batch(&state, &every, &[pipeline::SPLIT], false).await;
            assert!(splits(&events).iter().all(|&(_, photos)| photos == 0));
            assert_eq!(splits(&events).len(), every.len());
            assert_eq!(listed(&state).await, every);

            // It stops when asked, between scans.
            let root_more = db::create_task(&state.db, "[]", 1).await.unwrap();
            assert!(state.try_start(root_more));
            assert!(state.request_cancel(root_more));
            let again = [1];
            let channel = Channel::new(|_| Ok(()));
            db::add_task_items(&state.db, root_more, &again)
                .await
                .unwrap();
            let status = pipeline::run(
                &state,
                root_more,
                again.to_vec(),
                vec![pipeline::SPLIT.into()],
                false,
                &channel,
            )
            .await
            .unwrap();
            state.finish();
            assert_eq!(status, "cancelled");
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_batch_leaves_touching_prints_alone_and_still_splits_photos_with_strong_edges() {
        let root = scratch("split_touching");
        tauri::async_runtime::block_on(async {
            let looks = [Look::Horizon(0.5), Look::Door, Look::Corner];
            let three: Vec<Spec> = THREE
                .iter()
                .zip(looks)
                .map(|(&at, look)| Spec {
                    look,
                    rim: 2.0,
                    ..spec(at)
                })
                .collect();
            // Two prints against each other, the second a third shorter.
            let pair = [
                (400.0, 300.0, 400.0, 300.0, 0.0),
                (800.0, 250.0, 400.0, 200.0, 0.0),
            ]
            .map(|at| Spec {
                rim: 2.0,
                ..spec(at)
            });
            let state = library(
                &root,
                &[
                    sheet_of(1200, 1000, 8, &three),
                    sheet_of(1200, 1000, 250, &pair),
                ],
            )
            .await;

            let (events, status) = run_batch(&state, &[1, 2], &[pipeline::SPLIT], false).await;
            assert_eq!(status, "completed");
            assert_eq!(splits(&events), [(1, 3), (2, 0)]);
            assert_eq!(get(&state, 2).await.parts, 0);

            // The editor still gets both, dashed, to confirm or move.
            let found = detect(&state, 2).await.unwrap().regions;
            assert_eq!(found.len(), 2, "{found:#?}");
            assert!(found.iter().all(|f| !f.confident), "{found:#?}");
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_batch_leaves_a_scan_it_cannot_read_failed_and_the_rest_alone() {
        let root = scratch("split_unreadable");
        tauri::async_runtime::block_on(async {
            let state = setup(&root, &[(250, &THREE), (250, &THREE)]).await;
            std::fs::write(root.join("scans/SCAN_0001.jpg"), b"not a picture").unwrap();
            let (events, status) = run_batch(&state, &[1, 2], &[pipeline::SPLIT], false).await;
            assert_eq!(status, "completed");
            assert_eq!(splits(&events), [(2, 3)]);
            let broken = get(&state, 1).await;
            assert_eq!((broken.status.as_str(), broken.parts), ("failed", 0));
            assert!(broken.error.is_some());
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }
}
