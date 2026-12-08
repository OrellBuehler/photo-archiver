use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Mutex;

use anyhow::{anyhow, Result};
use futures_util::stream::{self, StreamExt};
use tauri::ipc::Channel;

use crate::imaging::ArchiveFormat;
use crate::models::{ImageRecord, ProgressEvent};
use crate::state::AppState;
use crate::{backs, db, imaging, organize, snapshots};

/// Turns a film negative into a positive. Never part of a recipe: a print is
/// not to be inverted by accident.
pub const INVERT_NEGATIVE: &str = "invert_negative";

/// Canonical execution order; requested steps run in this order regardless of input order.
///
/// `invert_negative` comes first among the steps that look at the picture. The
/// crop assumes a margin that is white or black and a frame that is lighter than
/// what is around it, which a negative is not: its film base is the lightest part
/// of the scan. Turned into a positive first, the film border and the holder are
/// black, and Crop borders trims it like the mount of a slide. The colour and
/// dust steps and the models all expect a positive, and the base of the film,
/// which is what the inversion measures the mask from, is still in the scan.
///
/// `colorize` comes after everything that cleans the grey picture: its colours are
/// guessed from lightness alone, so dust and scan lines would be painted too, and
/// "Restore colour" would take part of the guessed colour away again as a cast. It
/// comes before `restore_faces`, which then works on a photo in colour, and before
/// `enhance`, which upscales what the photo has become.
pub const STEP_ORDER: &[&str] = &[
    "organize",
    "orient",
    INVERT_NEGATIVE,
    "crop",
    "auto_orient",
    "deskew",
    "restore_color",
    "remove_dust",
    "remove_lines",
    "colorize",
    "restore_faces",
    "enhance",
];

/// A crop and straighten made by hand. It is recorded as one step, and stands in
/// for `crop` and `deskew`: a photo framed by hand is never framed again.
pub const MANUAL_CROP: &str = "manual_crop";

/// Paints a black-and-white photo. Only a photo asked for on its own is painted
/// whatever it looks like: in a batch, one that is in colour already is left alone.
pub const COLORIZE: &str = "colorize";

/// What a batch records for a photo that is in colour, so that it is not looked
/// at again. It counts as `COLORIZE` having been dealt with, but is not a restore.
pub const COLORIZE_SKIPPED: &str = "colorize_skipped";

/// A batch with this step splits scans that hold several photos instead of
/// restoring photos.
pub const SPLIT: &str = "split";

/// A batch with this step writes the photos that are already filed again in the
/// archive format the setting asks for.
pub const CONVERT: &str = "convert";

/// Whether `step` is already part of what an image has been through. `applied`
/// holds the labels of the history up to where the image is now.
fn already_done(applied: &[String], step: &str) -> bool {
    applied.iter().any(|s| {
        s == step
            || (s == MANUAL_CROP && matches!(step, "crop" | "deskew"))
            || (s == COLORIZE_SKIPPED && step == COLORIZE)
    })
}

pub fn base_name(img: &ImageRecord) -> String {
    let stem = if let Some(s) = &img.scan_id {
        s.clone()
    } else {
        Path::new(&img.filename)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| img.filename.clone())
    };
    // The id keeps the organized path unique (distinct sources can share a
    // stem/scan-id now that we ingest many formats) and stable across re-runs.
    format!("{stem}_{}", img.id)
}

/// Run a single in-place step. Returns whether it changed the photo; for
/// `colorize` that is false when the photo is in colour and `only_bw` is set.
fn run_step_blocking(step: &str, path: &Path, model_dir: &Path, only_bw: bool) -> Result<bool> {
    match step {
        "orient" => imaging::orient(path).map(|_| true),
        INVERT_NEGATIVE => crate::negative::invert(path).map(|_| true),
        "crop" => imaging::crop(path).map(|_| true),
        "deskew" => imaging::deskew(path).map(|_| true),
        "restore_color" => imaging::restore_color(path).map(|_| true),
        "remove_dust" => imaging::remove_dust(path).map(|_| true),
        "auto_orient" => crate::ml::orient(path, model_dir),
        "remove_lines" => crate::ml::remove_lines(path, model_dir),
        COLORIZE => crate::ml::colorize(path, model_dir, only_bw),
        "restore_faces" => crate::ml::restore_faces(path, model_dir),
        _ => Ok(false),
    }
}

pub async fn do_organize(state: &AppState, img: &ImageRecord, output_dir: &Path) -> Result<String> {
    let source_abs = crate::split::scan_path(state, img).await?;
    let source_rel = img.source_path.clone();
    let out_dir = output_dir.to_path_buf();
    let bn = base_name(img);
    let album = img.folder.clone();
    let (date, caption, people, place) = (
        img.date(),
        img.caption.clone(),
        img.people.clone(),
        img.place(),
    );
    let format = state.archive_format();
    let rel = tauri::async_runtime::spawn_blocking(move || {
        organize::organize(
            &source_abs,
            &source_rel,
            &out_dir,
            album.as_deref(),
            date,
            caption.as_deref(),
            &people,
            place.as_ref(),
            &bn,
            format,
        )
    })
    .await??;
    db::set_image_organized(&state.db, img.id, &rel).await?;
    // Fresh organized copy → reset the undo stack to this as the base state.
    snapshots::reset(state, img.id, &output_dir.join(&rel)).await?;
    backs::sync(state, img, &rel, None).await?;
    Ok(rel)
}

/// `rel` with its extension swapped for `ext`.
fn with_ext(rel: &str, ext: &str) -> String {
    match rel.rfind('.') {
        Some(dot) => format!("{}.{ext}", &rel[..dot]),
        None => format!("{rel}.{ext}"),
    }
}

/// The upscaled copy of a photo is a JPEG whatever the archive format is: it is
/// far larger than the photo, and the pixels it adds are not ones a lossless
/// file would be keeping.
fn enhanced_rel(organized_rel: &str) -> String {
    with_ext(&organized_rel.replacen("organized/", "enhanced/", 1), "jpg")
}

/// Move an already-filed photo (and its upscaled copy) to where its current
/// date and folder say it belongs, keeping every edit. Returns the organized
/// path if the photo has a copy on disk. A file that stays where it is has its
/// metadata written again in place when `retag` says the caption, the people or
/// the place changed; the pixels and the history are not touched.
pub async fn refile(state: &AppState, img: &ImageRecord, retag: bool) -> Result<Option<String>> {
    let output_dir = state.output_dir();
    let Some(old) = img
        .organized_path
        .clone()
        .filter(|r| output_dir.join(r).exists())
    else {
        return Ok(None);
    };
    // The file stays in the format it has, whatever the setting says now.
    let format = ArchiveFormat::of(Path::new(&old));
    let new = organize::rel_path(img.folder.as_deref(), img.date(), &base_name(img), format);
    if new == old {
        if retag {
            let (path, source, date, caption, people, place) = (
                output_dir.join(&old),
                img.source_path.clone(),
                img.date(),
                img.caption.clone(),
                img.people.clone(),
                img.place(),
            );
            tauri::async_runtime::spawn_blocking(move || {
                crate::exif::write_provenance(
                    &path,
                    &source,
                    date,
                    caption.as_deref(),
                    &people,
                    place.as_ref(),
                )
            })
            .await?;
        }
        backs::sync(state, img, &old, None).await?;
        return Ok(Some(old));
    }
    organize::move_file(&output_dir, &old, &new)?;
    let enhanced = match img
        .enhanced_path
        .as_ref()
        .filter(|e| output_dir.join(e).exists())
    {
        Some(e) => {
            let to = enhanced_rel(&new);
            organize::move_file(&output_dir, e, &to)?;
            Some(to)
        }
        None => None,
    };
    db::set_image_paths(&state.db, img.id, &new, enhanced.as_deref()).await?;
    crate::exif::write_provenance(
        &output_dir.join(&new),
        &img.source_path,
        img.date(),
        img.caption.as_deref(),
        &img.people,
        img.place().as_ref(),
    );
    backs::sync(state, img, &new, Some(&old)).await?;
    log::info!("refiled image {}: {old} -> {new}", img.id);
    Ok(Some(new))
}

/// The organized copy changed, so an upscaled copy made from it is stale.
pub async fn drop_enhanced(state: &AppState, img: &ImageRecord) -> Result<()> {
    if let Some(p) = &img.enhanced_path {
        let _ = std::fs::remove_file(state.output_dir().join(p));
        db::clear_image_enhanced(&state.db, img.id).await?;
    }
    Ok(())
}

/// Throw away everything made from a scan — filed copy, upscale, undo stack —
/// so it is an untouched new photo again. The scan itself is never touched.
pub async fn reset_image(state: &AppState, img: &ImageRecord) -> Result<()> {
    let output_dir = state.output_dir();
    for p in [&img.organized_path, &img.enhanced_path]
        .into_iter()
        .flatten()
    {
        let _ = std::fs::remove_file(output_dir.join(p));
    }
    backs::remove_copy(state, img);
    db::take_all_snapshots(&state.db, img.id).await?;
    let _ = std::fs::remove_dir_all(output_dir.join(format!(".snapshots/{}", img.id)));
    let _ = std::fs::remove_file(state.thumbnails_dir().join(format!("{}.jpg", img.id)));
    db::clear_image_files(&state.db, img.id).await?;
    Ok(())
}

/// How a batch treats each of its photos.
#[derive(Clone, Copy)]
struct Ask {
    /// Start over from the scan instead of doing what is missing.
    force: bool,
    /// The photo was asked for by itself, not as one of several: it is colourized
    /// whatever it looks like, also if an earlier batch passed it over as being in
    /// colour.
    alone: bool,
}

/// Bring one image up to date with the requested steps. Steps already baked
/// into its copy are skipped, so re-running a recipe only does what is missing.
async fn process_image(
    state: &AppState,
    task_id: i64,
    img_id: i64,
    steps: &[String],
    ask: Ask,
    output_dir: &Path,
    channel: &Channel<ProgressEvent>,
) -> Result<()> {
    let fetch = || async {
        db::get_image(&state.db, img_id)
            .await?
            .ok_or_else(|| anyhow!("image not found"))
    };
    let mut img = fetch().await?;
    // A split scan stands behind its photos, which are what gets restored, and
    // a back is only ever a copy of its scan, beside its front.
    if img.parts > 0 || img.back_of.is_some() {
        return Ok(());
    }
    if ask.force {
        reset_image(state, &img).await?;
        img = fetch().await?;
    }
    // What the steps write into the file; a caption, a name or a place typed meanwhile is not in it.
    let (caption, people, place) = (img.caption.clone(), img.people.clone(), img.place());
    let mut organized_rel = img
        .organized_path
        .clone()
        .filter(|r| output_dir.join(r).exists());
    let mut applied = match organized_rel {
        Some(_) => db::applied_steps(&state.db, img_id).await?,
        None => Vec::new(),
    };
    if ask.alone {
        applied.retain(|s| s != COLORIZE_SKIPPED);
    }
    let model_dir = state.models_dir();
    let mut changed = false;
    let mut enhanced_now = false;

    for &step in STEP_ORDER {
        if !steps.iter().any(|s| s.as_str() == step) {
            continue;
        }
        let _ = channel.send(ProgressEvent::StepStarted {
            task_id,
            image_id: img_id,
            step: step.to_string(),
        });
        db::set_task_item(&state.db, task_id, img_id, "running", Some(step), None).await?;

        // Every step works on the organized copy; make it if it is missing.
        let fresh = organized_rel.is_none();
        let rel = match organized_rel.clone() {
            Some(r) => r,
            None => {
                let r = do_organize(state, &img, output_dir).await?;
                organized_rel = Some(r.clone());
                r
            }
        };

        let did = if step == "organize" {
            fresh
        } else if step == "enhance" {
            let dest_rel = enhanced_rel(&rel);
            let enhanced_abs = output_dir.join(&dest_rel);
            if !changed && img.enhanced_path.is_some() && enhanced_abs.exists() {
                false
            } else {
                let organized_abs = output_dir.join(&rel);
                let md = model_dir.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    crate::ml::enhance(&organized_abs, &enhanced_abs, &md)
                })
                .await??;
                db::set_image_enhanced(&state.db, img_id, &dest_rel).await?;
                enhanced_now = true;
                true
            }
        } else if already_done(&applied, step) {
            false
        } else {
            let abs = output_dir.join(&rel);
            // Seed a base snapshot of the pre-step state if the stack is
            // empty (an image organized before the snapshot feature), so undo
            // can reach it.
            snapshots::ensure_base(state, img_id, &abs).await?;
            let abs_for_snap = abs.clone();
            let step_owned = step.to_string();
            let md = model_dir.clone();
            let (source, date, caption, people, place) = (
                img.source_path.clone(),
                img.date(),
                img.caption.clone(),
                img.people.clone(),
                img.place(),
            );
            let did = tauri::async_runtime::spawn_blocking(move || {
                let did = run_step_blocking(&step_owned, &abs, &md, !ask.alone)?;
                // Writing the pixels again drops what was in the file's EXIF.
                if did {
                    crate::exif::write_provenance(
                        &abs,
                        &source,
                        date,
                        caption.as_deref(),
                        &people,
                        place.as_ref(),
                    );
                }
                Ok::<_, anyhow::Error>(did)
            })
            .await??;
            // Snapshot the new organized state so the step can be undone.
            if did {
                snapshots::record(state, img_id, step, &abs_for_snap).await?;
                changed = true;
            } else if step == COLORIZE {
                // In colour already: say so in its history, so it is not looked at again.
                log::info!("image {img_id} is in colour, colourize left it alone");
                snapshots::record(state, img_id, COLORIZE_SKIPPED, &abs_for_snap).await?;
                db::add_history(&state.db, img_id, COLORIZE_SKIPPED).await?;
                let _ = channel.send(ProgressEvent::ImageInColour {
                    task_id,
                    image_id: img_id,
                });
            }
            did
        };

        if did {
            db::add_history(&state.db, img_id, step).await?;
        }
        let _ = channel.send(ProgressEvent::StepCompleted {
            task_id,
            image_id: img_id,
            step: step.to_string(),
        });
    }

    // Pick up date/folder edits (also ones made while this was running).
    let img = fetch().await?;
    if changed && !enhanced_now {
        drop_enhanced(state, &img).await?;
    }
    let current = fetch().await?;
    let retag = current.caption != caption || current.people != people || current.place() != place;
    refile(state, &current, retag).await?;
    db::refresh_status(&state.db, img_id).await?;
    // Drop the cached thumbnail so it regenerates from the new best variant.
    let _ = std::fs::remove_file(state.thumbnails_dir().join(format!("{img_id}.jpg")));
    Ok(())
}

/// Split one scan of a batch on the prints that are clearly there. A scan that
/// is left alone is reported with no photos.
async fn split_scan(
    state: &AppState,
    task_id: i64,
    img_id: i64,
    channel: &Channel<ProgressEvent>,
) -> Result<()> {
    let _ = channel.send(ProgressEvent::StepStarted {
        task_id,
        image_id: img_id,
        step: SPLIT.to_string(),
    });
    let photos = crate::split::auto(state, img_id).await? as i64;
    let _ = channel.send(ProgressEvent::ImageSplit {
        task_id,
        image_id: img_id,
        photos,
    });
    let _ = channel.send(ProgressEvent::StepCompleted {
        task_id,
        image_id: img_id,
        step: SPLIT.to_string(),
    });
    Ok(())
}

/// Write a filed photo again in `format`, from the state it is in now, and drop
/// the old file. Its undo history is left as it is: older states stay in the
/// format they were saved in and are converted back when they are returned to.
/// Returns false if there was nothing to do.
pub async fn convert(state: &AppState, img: &ImageRecord, format: ArchiveFormat) -> Result<bool> {
    let output_dir = state.output_dir();
    let Some(old) = img
        .organized_path
        .clone()
        .filter(|r| output_dir.join(r).exists())
    else {
        return Ok(false);
    };
    if ArchiveFormat::of(Path::new(&old)) == format {
        return Ok(false);
    }
    let new = with_ext(&old, format.ext());
    let (from, to) = (output_dir.join(&old), output_dir.join(&new));
    let (source, date, caption, people, place) = (
        img.source_path.clone(),
        img.date(),
        img.caption.clone(),
        img.people.clone(),
        img.place(),
    );
    let (read, written) = (from.clone(), to);
    let (w, h) = tauri::async_runtime::spawn_blocking(move || {
        let pixels = imaging::open_oriented_photo(&read, imaging::keeps_depth(format))?;
        if let Err(e) = imaging::save_photo(&pixels, &written) {
            let _ = std::fs::remove_file(&written);
            return Err(e);
        }
        crate::exif::write_provenance(
            &written,
            &source,
            date,
            caption.as_deref(),
            &people,
            place.as_ref(),
        );
        Ok::<_, anyhow::Error>(pixels.dimensions())
    })
    .await??;
    db::set_image_organized(&state.db, img.id, &new).await?;
    db::set_image_dimensions(&state.db, img.id, w as i64, h as i64).await?;
    backs::sync(state, img, &new, Some(&old)).await?;
    let _ = std::fs::remove_file(from);
    let _ = std::fs::remove_file(state.thumbnails_dir().join(format!("{}.jpg", img.id)));
    Ok(true)
}

/// One photo of a convert batch.
async fn convert_photo(
    state: &AppState,
    task_id: i64,
    img_id: i64,
    channel: &Channel<ProgressEvent>,
) -> Result<()> {
    let _ = channel.send(ProgressEvent::StepStarted {
        task_id,
        image_id: img_id,
        step: CONVERT.to_string(),
    });
    let img = db::get_image(&state.db, img_id)
        .await?
        .ok_or_else(|| anyhow!("image not found"))?;
    convert(state, &img, state.archive_format()).await?;
    let _ = channel.send(ProgressEvent::StepCompleted {
        task_id,
        image_id: img_id,
        step: CONVERT.to_string(),
    });
    Ok(())
}

const ML_STEPS: &[&str] = &[
    "auto_orient",
    "remove_lines",
    COLORIZE,
    "restore_faces",
    "enhance",
];

/// How many photos to work on at once. Inference already uses every core and
/// its tensors are large, so AI recipes stay nearly serial.
fn worker_count(steps: &[String]) -> usize {
    // Splitting holds whole scans in memory, a few at a time.
    if steps
        .iter()
        .any(|s| ML_STEPS.contains(&s.as_str()) || s == SPLIT)
    {
        return 2;
    }
    let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
    (cores / 2).clamp(1, 4)
}

/// Execute a task to completion, streaming progress over `channel`.
pub async fn run(
    state: &AppState,
    task_id: i64,
    image_ids: Vec<i64>,
    steps: Vec<String>,
    force: bool,
    channel: &Channel<ProgressEvent>,
) -> Result<String> {
    if state.source_dir().is_none() {
        return Err(anyhow!("No source folder selected"));
    }
    let output_dir = state.output_dir();
    let _ = std::fs::create_dir_all(&output_dir);

    let total = image_ids.len() as i64;
    let workers = worker_count(&steps);
    log::info!(
        "task {task_id} starting: {total} image(s), steps {steps:?}, force {force}, {workers} at a time"
    );
    state.set_busy(&image_ids);
    db::set_task_status(&state.db, task_id, "running", None).await?;
    let _ = channel.send(ProgressEvent::TaskStarted { task_id, total });

    let completed = AtomicI64::new(0);
    let failed = AtomicI64::new(0);
    let cancelled = AtomicBool::new(false);
    // A bookkeeping (database) error stops the whole task, not just one photo.
    let fatal: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let splitting = steps.iter().any(|s| s == SPLIT);
    let converting = steps.iter().any(|s| s == CONVERT);
    let ask = Ask {
        force,
        alone: total == 1,
    };
    let (steps, output_dir) = (&steps, &output_dir);
    let (completed_ref, failed_ref, cancelled_ref, fatal_ref) =
        (&completed, &failed, &cancelled, &fatal);

    stream::iter(image_ids)
        .for_each_concurrent(workers, |img_id| async move {
            if state.is_cancelled() || fatal_ref.lock().unwrap().is_some() {
                cancelled_ref.store(true, Ordering::SeqCst);
                return;
            }
            let outcome: Result<()> = async {
                let _ = channel.send(ProgressEvent::ImageStarted {
                    task_id,
                    image_id: img_id,
                });
                db::set_task_item(&state.db, task_id, img_id, "running", None, None).await?;
                let worked = if splitting {
                    split_scan(state, task_id, img_id, channel).await
                } else if converting {
                    convert_photo(state, task_id, img_id, channel).await
                } else {
                    process_image(state, task_id, img_id, steps, ask, output_dir, channel).await
                };
                match worked {
                    Ok(()) => {
                        completed_ref.fetch_add(1, Ordering::SeqCst);
                        db::set_task_item(&state.db, task_id, img_id, "completed", None, None)
                            .await?;
                    }
                    Err(e) => {
                        failed_ref.fetch_add(1, Ordering::SeqCst);
                        let msg = e.to_string();
                        log::error!("task {task_id} image {img_id} failed: {msg}");
                        db::set_task_item(&state.db, task_id, img_id, "failed", None, Some(&msg))
                            .await?;
                        db::set_image_failed(&state.db, img_id, &msg).await?;
                        let _ = std::fs::remove_file(
                            state.thumbnails_dir().join(format!("{img_id}.jpg")),
                        );
                        let _ = channel.send(ProgressEvent::ImageFailed {
                            task_id,
                            image_id: img_id,
                            error: msg,
                        });
                    }
                }
                let (c, f) = (
                    completed_ref.load(Ordering::SeqCst),
                    failed_ref.load(Ordering::SeqCst),
                );
                db::update_task_counts(&state.db, task_id, c, f).await?;
                let _ = channel.send(ProgressEvent::Progress {
                    task_id,
                    image_id: img_id,
                    completed: c,
                    failed: f,
                    total,
                });
                Ok(())
            }
            .await;
            state.release(img_id);
            if let Err(e) = outcome {
                fatal_ref.lock().unwrap().get_or_insert(e);
            }
        })
        .await;

    if let Some(e) = fatal.into_inner().unwrap() {
        return Err(e);
    }
    let (completed, failed) = (completed.into_inner(), failed.into_inner());
    let status = if cancelled.into_inner() {
        "cancelled"
    } else {
        "completed"
    };
    log::info!("task {task_id} {status}: {completed} done, {failed} failed");
    // Photos finishing at the same moment can store their counts out of order.
    db::update_task_counts(&state.db, task_id, completed, failed).await?;
    db::set_task_status(&state.db, task_id, status, None).await?;
    let _ = channel.send(ProgressEvent::TaskCompleted {
        task_id,
        status: status.to_string(),
    });
    Ok(status.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::path::PathBuf;

    use image::{Rgb, RgbImage};

    use crate::dates::{PhotoDate, Precision};
    use crate::models::{CropRect, ImageFilters};
    use crate::state::Settings;

    async fn setup(root: &Path) -> AppState {
        setup_n(root, 1).await
    }

    async fn setup_n(root: &Path, scans: usize) -> AppState {
        // A photo on a white scanner bed, so cropping has something to do.
        let mut img = RgbImage::from_pixel(240, 180, Rgb([255, 255, 255]));
        for (x, y, p) in img.enumerate_pixels_mut() {
            if (30..210).contains(&x) && (30..150).contains(&y) {
                *p = Rgb([(x % 200) as u8, (y % 200) as u8, 90]);
            }
        }
        setup_with(root, scans, &img).await
    }

    /// `scans` copies of `img` as the scans in the source folder.
    async fn setup_with(root: &Path, scans: usize, img: &RgbImage) -> AppState {
        setup_from(root, |source| {
            for n in 1..=scans {
                crate::imaging::save_rgb(img, &source.join(format!("SCAN_{n:04}.jpg"))).unwrap();
            }
        })
        .await
    }

    /// The scans in the source folder are what `write` puts there.
    async fn setup_from(root: &Path, write: impl FnOnce(&Path)) -> AppState {
        let (source, data) = (root.join("scans"), root.join("data"));
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(data.join("thumbnails")).unwrap();
        write(&source);
        let db = db::init_pool(&data).await.unwrap();
        crate::scan::scan_source(&db, source.clone()).await.unwrap();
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

    async fn restore(state: &AppState, steps: &[&str], force: bool) {
        let steps: Vec<String> = steps.iter().map(|s| s.to_string()).collect();
        let task = db::create_task(&state.db, "[]", 1).await.unwrap();
        db::add_task_items(&state.db, task, &[1]).await.unwrap();
        let channel = Channel::new(|_| Ok(()));
        run(state, task, vec![1], steps, force, &channel)
            .await
            .unwrap();
        state.finish();
    }

    #[test]
    fn a_batch_is_restored_in_parallel() {
        let root: PathBuf = std::env::temp_dir().join(format!("pa_batch_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup_n(&root, 9).await;
            let ids: Vec<i64> = (1..=9).collect();
            let steps: Vec<String> = ["organize", "crop", "restore_color"]
                .iter()
                .map(|s| s.to_string())
                .collect();
            assert!(worker_count(&steps) >= 1);
            assert_eq!(worker_count(&["enhance".to_string()]), 2);
            let task = db::create_task(&state.db, "[]", 9).await.unwrap();
            db::add_task_items(&state.db, task, &ids).await.unwrap();
            let events = std::sync::Arc::new(Mutex::new(Vec::new()));
            let seen = events.clone();
            let channel = Channel::new(move |body| {
                if let tauri::ipc::InvokeResponseBody::Json(json) = body {
                    seen.lock().unwrap().push(json);
                }
                Ok(())
            });
            assert_eq!(
                run(&state, task, ids.clone(), steps, false, &channel)
                    .await
                    .unwrap(),
                "completed"
            );
            state.finish();

            let out = state.output_dir();
            let mut paths = HashSet::new();
            for img in db::fetch_images(&state.db, &ids).await.unwrap() {
                assert_eq!(img.status, "restored");
                assert_eq!(
                    db::applied_steps(&state.db, img.id).await.unwrap(),
                    ["crop", "restore_color"]
                );
                let rel = img.organized_path.unwrap();
                assert!(out.join(&rel).exists());
                paths.insert(rel);
            }
            assert_eq!(paths.len(), 9);
            let t = db::get_task(&state.db, task).await.unwrap().unwrap();
            assert_eq!((t.completed_images, t.failed_images), (9, 0));
            // Every photo reports back once, and the last report says all nine.
            {
                let events = events.lock().unwrap();
                let progress: Vec<_> = events
                    .iter()
                    .filter(|e| e.contains("\"type\":\"progress\""))
                    .collect();
                assert_eq!(progress.len(), 9);
                assert!(progress.last().unwrap().contains("\"completed\":9"));
            }
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rerun_skips_done_steps_and_edits_refile() {
        let root: PathBuf =
            std::env::temp_dir().join(format!("pa_pipeline_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup(&root).await;
            let out = state.output_dir();
            let get = || async { db::get_image(&state.db, 1).await.unwrap().unwrap() };
            assert_eq!(get().await.status, "new");

            restore(&state, &["organize"], false).await;
            let img = get().await;
            assert_eq!(img.status, "organized");
            assert_eq!(
                img.organized_path.as_deref(),
                Some("organized/unsorted/SCAN_0001_1.jpg")
            );

            restore(&state, &["organize", "crop"], false).await;
            let img = get().await;
            assert_eq!(img.status, "restored");
            assert_eq!(db::applied_steps(&state.db, 1).await.unwrap(), ["crop"]);
            let cropped = image::image_dimensions(out.join(img.organized_path.unwrap())).unwrap();
            assert!(cropped.0 < 240 && cropped.1 < 180);

            // Same recipe again: nothing is re-copied or re-cropped.
            restore(&state, &["organize", "crop"], false).await;
            assert_eq!(db::applied_steps(&state.db, 1).await.unwrap(), ["crop"]);
            assert_eq!(db::list_snapshots(&state.db, 1).await.unwrap().len(), 1);

            // Dating the photo moves the cropped copy; no orphan stays behind.
            let exact = PhotoDate::new(Some(1978), Some(6), Precision::Exact);
            db::update_image_meta(&state.db, 1, exact, None, None)
                .await
                .unwrap();
            refile(&state, &get().await, false).await.unwrap();
            let img = get().await;
            let rel = img.organized_path.clone().unwrap();
            assert_eq!(rel, "organized/1978/1978-06_SCAN_0001_1.jpg");
            assert_eq!(image::image_dimensions(out.join(&rel)).unwrap(), cropped);
            assert!(!out.join("organized/unsorted").exists());

            // A failure is remembered on the photo and cleared by the next good run.
            db::set_image_failed(&state.db, 1, "boom").await.unwrap();
            restore(&state, &["organize", "crop"], false).await;
            let img = get().await;
            assert_eq!((img.status.as_str(), img.error), ("restored", None));

            // Starting over goes back to the full scan.
            restore(&state, &["organize"], true).await;
            let img = get().await;
            assert_eq!(img.status, "organized");
            assert!(db::applied_steps(&state.db, 1).await.unwrap().is_empty());
            assert_eq!(
                image::image_dimensions(out.join(img.organized_path.clone().unwrap())).unwrap(),
                (240, 180)
            );

            reset_image(&state, &img).await.unwrap();
            let img = get().await;
            assert_eq!((img.status.as_str(), img.organized_path), ("new", None));
            assert!(!out.join(&rel).exists());
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A scan in Adobe RGB, filed and turned upright by the first step: the copy
    /// has the sRGB colours it stands for, the undo state before the step still
    /// has the scan's own profile and opens as the same colours, and redoing the
    /// step from it gives the same photo again.
    #[test]
    fn a_scan_in_adobe_rgb_comes_out_in_srgb() {
        use crate::icc::testing::*;
        use little_exif::exif_tag::ExifTag;
        use little_exif::metadata::Metadata;
        use moxcms::ColorProfile;

        let root: PathBuf = std::env::temp_dir().join(format!("pa_profile_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup(&root).await;
            let truth = tiles();
            let adobe = ColorProfile::new_adobe_rgb();
            let icc = adobe.encode().unwrap();
            // The scanner says the photo lies on its side.
            let scan = write_tagged(
                &state.source_dir().unwrap(),
                "SCAN_0001.jpg",
                &in_profile(&image::imageops::rotate270(&truth), &adobe),
                Some(&icc),
            );
            let mut md = Metadata::new();
            md.set_tag(ExifTag::Orientation(vec![6]));
            md.write_to_file(&scan).unwrap();

            restore(&state, &["organize"], false).await;
            let rel = db::get_image(&state.db, 1)
                .await
                .unwrap()
                .unwrap()
                .organized_path;
            let filed = state.output_dir().join(rel.unwrap());
            assert_eq!(profile_in(&filed), Some(icc.clone()), "filed as it is");

            restore(&state, &["organize", "orient"], false).await;
            assert_eq!(profile_in(&filed).as_deref(), Some(crate::icc::srgb()));
            let upright = crate::imaging::open_rgb(&filed).unwrap();
            assert!(
                tile_error(&upright, &truth) <= 6,
                "{}",
                tile_error(&upright, &truth)
            );

            // One step back is the copy as it was filed, in the scan's own profile.
            assert!(snapshots::restore_to(&state, 1, 0, &filed).await.unwrap());
            assert_eq!(profile_in(&filed), Some(icc));
            let before = crate::imaging::open_oriented(&filed).unwrap();
            assert!(tile_error(&before, &truth) <= 6);
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A faded 16-bit scan of a print on white paper: narrow tones with detail
    /// in the low bits, and two specks of dust.
    fn deep_scan() -> crate::imaging::Rgb16Image {
        let mut img = crate::imaging::Rgb16Image::from_fn(240, 180, |x, y| {
            if (30..210).contains(&x) && (30..150).contains(&y) {
                let t = (x - 30) as f64 / 179.0 + (y - 30) as f64 / 400.0;
                let v = 22_000.0 + 9_000.0 * t + ((x * 7 + y * 3) % 40) as f64;
                Rgb([(v + 300.0) as u16, v as u16, (v * 0.9) as u16])
            } else {
                Rgb([65_535; 3])
            }
        });
        for (x, y) in [(90, 70), (150, 110)] {
            for dx in 0..2 {
                img.put_pixel(x + dx, y, Rgb([4_000; 3]));
            }
        }
        img
    }

    fn depth(path: &Path) -> u8 {
        crate::imaging::bits_per_channel(path).unwrap()
    }

    fn deep(path: &Path) -> crate::imaging::Rgb16Image {
        match crate::imaging::open_photo(path).unwrap() {
            crate::imaging::Photo::Sixteen(img) => img,
            crate::imaging::Photo::Eight(_) => panic!("{path:?} has 8 bits"),
        }
    }

    /// A 16-bit scan is filed, restored, undone, redone, started over, converted
    /// between formats and refiled under another date, and never loses its bits
    /// until a format with 8 asks for it.
    #[test]
    fn a_16_bit_scan_keeps_its_bits_through_every_step_and_every_change_of_file() {
        use crate::imaging::{save_photo, Photo};
        for (format, other) in [
            (ArchiveFormat::Tiff, ArchiveFormat::Png),
            (ArchiveFormat::Png, ArchiveFormat::Tiff),
        ] {
            let ext = format.ext();
            let root: PathBuf =
                std::env::temp_dir().join(format!("pa_deep_{ext}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            tauri::async_runtime::block_on(async {
                let scan = deep_scan();
                let state = setup_from(&root, |source| {
                    save_photo(&Photo::Sixteen(scan.clone()), &source.join("SCAN_0001.tif"))
                        .unwrap();
                })
                .await;
                set_format(&state, format);
                let out = state.output_dir();
                let get = || async { db::get_image(&state.db, 1).await.unwrap().unwrap() };

                // Filed as it is, in 16 bits.
                restore(&state, &["organize"], false).await;
                let rel = get().await.organized_path.unwrap();
                assert!(rel.ends_with(ext), "{rel}");
                let filed = out.join(&rel);
                assert_eq!(depth(&filed), 16);
                assert!(deep(&filed) == scan, "filed pixel for pixel");
                let first = deep(&filed);

                // Every classic step of a restore.
                restore(
                    &state,
                    &[
                        "organize",
                        "orient",
                        "crop",
                        "deskew",
                        "restore_color",
                        "remove_dust",
                    ],
                    false,
                )
                .await;
                assert_eq!(depth(&filed), 16, "{ext}: after the steps");
                let done = deep(&filed);
                assert!(done.width() < 240 && done.height() < 180, "cropped");
                let spread = |img: &crate::imaging::Rgb16Image| {
                    let g: Vec<u16> = img.pixels().map(|p| p[1]).collect();
                    g.iter().max().unwrap() - g.iter().min().unwrap()
                };
                assert!(
                    spread(&done) > 2 * 9_000,
                    "colour restored: {}",
                    spread(&done)
                );
                let mut tones: Vec<u16> = done.pixels().map(|p| p[1]).collect();
                tones.sort_unstable();
                tones.dedup();
                assert!(tones.len() > 1_000, "{} tones", tones.len());

                // Every state in the history is a 16-bit file.
                let last = db::max_snapshot_seq(&state.db, 1).await.unwrap();
                assert!(last >= 3, "{last} steps");
                for seq in 0..=last {
                    let snapshot = out.join(snapshot_rel(&state, seq).await);
                    assert_eq!(depth(&snapshot), 16, "state {seq}");
                }
                assert!(deep(&out.join(snapshot_rel(&state, 0).await)) == first);

                // Undo, redo and a jump back keep the bits of the state they return to.
                crate::commands::go_to_snapshot(&state, 1, |pos| pos - 1)
                    .await
                    .unwrap();
                assert_eq!(depth(&filed), 16);
                assert!(deep(&filed) == deep(&out.join(snapshot_rel(&state, last - 1).await)));
                crate::commands::go_to_snapshot(&state, 1, |pos| pos + 1)
                    .await
                    .unwrap();
                assert!(deep(&filed) == done);
                crate::commands::go_to_snapshot(&state, 1, |_| 0)
                    .await
                    .unwrap();
                assert!(deep(&filed) == first, "back to the filed copy");
                crate::commands::go_to_snapshot(&state, 1, |_| last)
                    .await
                    .unwrap();
                assert!(deep(&filed) == done);

                // A crop by hand and a turn on top of it.
                let hand = CropRect {
                    x: 0.1,
                    y: 0.1,
                    w: 0.6,
                    h: 0.6,
                };
                crate::commands::crop_one(&state, 1, 0.0, hand)
                    .await
                    .unwrap();
                assert_eq!(depth(&filed), 16, "after a crop by hand");
                crate::imaging::rotate(&filed, true).unwrap();
                assert_eq!(depth(&filed), 16, "after a turn");
                crate::commands::go_to_snapshot(&state, 1, |_| last)
                    .await
                    .unwrap();
                assert!(deep(&filed) == done, "undone to before the crop by hand");

                // A new date moves the file; the metadata goes with it, the bits stay.
                let june = PhotoDate::new(Some(1978), Some(6), Precision::Exact);
                db::update_image_meta(&state.db, 1, june, None, Some("Am See".into()))
                    .await
                    .unwrap();
                let moved = refile(&state, &get().await, true).await.unwrap().unwrap();
                assert_eq!(moved, format!("organized/1978/1978-06_SCAN_0001_1.{ext}"));
                let filed = out.join(&moved);
                assert_eq!(depth(&filed), 16, "refiled");
                assert!(deep(&filed) == done);
                assert_eq!(
                    text(&filed, ::exif::Tag::ImageDescription).as_deref(),
                    Some("Am See")
                );
                assert_eq!(
                    crate::icc::testing::profile_in(&filed).as_deref(),
                    Some(crate::icc::srgb())
                );

                // The other format with 16 bits keeps them, and the old file goes.
                convert(&state, &get().await, other).await.unwrap();
                let now = out.join(get().await.organized_path.unwrap());
                assert_eq!(ArchiveFormat::of(&now), other);
                assert!(!filed.exists());
                assert_eq!(depth(&now), 16, "converted to {}", other.ext());
                assert!(deep(&now) == done);
                assert_eq!(
                    text(&now, ::exif::Tag::ImageDescription).as_deref(),
                    Some("Am See")
                );
                // An undo from there is a state saved in the first format.
                crate::commands::go_to_snapshot(&state, 1, |_| 0)
                    .await
                    .unwrap();
                assert_eq!(depth(&now), 16, "undone across the formats");
                assert!(deep(&now) == first);

                // A JPEG has 8: the copy is written again reduced, and no further.
                convert(&state, &get().await, ArchiveFormat::Jpeg)
                    .await
                    .unwrap();
                let jpg = out.join(get().await.organized_path.unwrap());
                assert_eq!(depth(&jpg), 8);
                assert!(!now.exists());
                crate::commands::go_to_snapshot(&state, 1, |_| last)
                    .await
                    .unwrap();
                assert_eq!(depth(&jpg), 8, "undone to a state of 16 bits, written as 8");
                assert_eq!(
                    pixels(&state, &get().await.organized_path.unwrap()).dimensions(),
                    done.dimensions()
                );

                // Start over: the scan is filed again, in 16 bits.
                set_format(&state, format);
                let img = get().await;
                reset_image(&state, &img).await.unwrap();
                restore(&state, &["organize"], false).await;
                let again = out.join(get().await.organized_path.unwrap());
                assert_eq!(depth(&again), 16, "started over");
                assert!(deep(&again) == scan);
                state.db.close().await;
            });
            std::fs::remove_dir_all(&root).unwrap();
        }
    }

    /// With a JPEG archive a 16-bit scan is reduced when it is filed.
    #[test]
    fn a_16_bit_scan_is_filed_as_8_bits_in_a_jpeg_archive() {
        use crate::imaging::{save_photo, Photo};
        let root: PathBuf =
            std::env::temp_dir().join(format!("pa_deep_jpg_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let scan = deep_scan();
            let state = setup_from(&root, |source| {
                save_photo(&Photo::Sixteen(scan.clone()), &source.join("SCAN_0001.tif")).unwrap();
            })
            .await;
            restore(&state, &["organize", "crop", "restore_color"], false).await;
            let rel = db::get_image(&state.db, 1)
                .await
                .unwrap()
                .unwrap()
                .organized_path
                .unwrap();
            let filed = state.output_dir().join(&rel);
            assert!(rel.ends_with(".jpg"));
            assert_eq!(depth(&filed), 8);
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_crop_by_hand_counts_as_crop_and_straighten() {
        let done = |applied: &[&str], step| {
            let applied: Vec<String> = applied.iter().map(|s| s.to_string()).collect();
            already_done(&applied, step)
        };
        assert!(done(&["manual_crop"], "crop"));
        assert!(done(&["manual_crop"], "deskew"));
        assert!(done(&["rotate_left", "manual_crop"], "crop"));
        // Only those two: colour, dust and the rest still run.
        for step in [
            "orient",
            "auto_orient",
            "restore_color",
            "remove_dust",
            "enhance",
        ] {
            assert!(!done(&["manual_crop"], step), "{step}");
        }
        // An automatic crop does not stand in for a straighten, nor a turn for a crop.
        assert!(done(&["crop"], "crop"));
        assert!(!done(&["crop"], "deskew"));
        assert!(!done(&["rotate_left", "rotate_right"], "crop"));
        assert!(!done(&[], "crop"));
    }

    #[test]
    fn colourizing_comes_after_the_clean_up_and_before_faces_and_the_upscale() {
        let at = |step: &str| STEP_ORDER.iter().position(|s| *s == step).unwrap();
        for before in [
            "crop",
            "auto_orient",
            "deskew",
            "restore_color",
            "remove_dust",
            "remove_lines",
        ] {
            assert!(at(before) < at(COLORIZE), "{before}");
        }
        for after in ["restore_faces", "enhance"] {
            assert!(at(COLORIZE) < at(after), "{after}");
        }
        // The upscale stays last, and the steps are each there once.
        assert_eq!(STEP_ORDER.last(), Some(&"enhance"));
        let once: HashSet<_> = STEP_ORDER.iter().collect();
        assert_eq!(once.len(), STEP_ORDER.len());
        // It is a model, so a batch of it runs a couple of photos at a time.
        assert_eq!(worker_count(&[COLORIZE.to_string()]), 2);
    }

    #[test]
    fn a_colour_photo_passed_over_counts_as_dealt_with_for_colourize_only() {
        let done = |applied: &[&str], step| {
            let applied: Vec<String> = applied.iter().map(|s| s.to_string()).collect();
            already_done(&applied, step)
        };
        assert!(done(&[COLORIZE_SKIPPED], COLORIZE));
        assert!(done(&["crop", COLORIZE_SKIPPED], COLORIZE));
        assert!(done(&[COLORIZE], COLORIZE));
        assert!(!done(&[], COLORIZE));
        for step in [
            "crop",
            "deskew",
            "restore_color",
            "remove_dust",
            "restore_faces",
        ] {
            assert!(!done(&[COLORIZE_SKIPPED], step), "{step}");
        }
        // Passing over is not the step itself, and not a restore.
        assert!(!done(&[COLORIZE_SKIPPED], "colorizer"));
        assert!(!done(&[COLORIZE], COLORIZE_SKIPPED));
    }

    /// Run `steps` over `ids` and give back the progress events of the batch.
    async fn batch(state: &AppState, ids: &[i64], steps: &[&str]) -> Vec<String> {
        let steps: Vec<String> = steps.iter().map(|s| s.to_string()).collect();
        let task = db::create_task(&state.db, "[]", ids.len() as i64)
            .await
            .unwrap();
        db::add_task_items(&state.db, task, ids).await.unwrap();
        let events = std::sync::Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        let channel = Channel::new(move |body| {
            if let tauri::ipc::InvokeResponseBody::Json(json) = body {
                seen.lock().unwrap().push(json);
            }
            Ok(())
        });
        run(state, task, ids.to_vec(), steps, false, &channel)
            .await
            .unwrap();
        state.finish();
        let t = db::get_task(&state.db, task).await.unwrap().unwrap();
        assert_eq!((t.completed_images, t.failed_images), (ids.len() as i64, 0));
        let events = events.lock().unwrap().clone();
        events
    }

    #[test]
    fn a_batch_leaves_photos_in_colour_alone_once_and_for_all() {
        let root: PathBuf =
            std::env::temp_dir().join(format!("pa_in_colour_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup_n(&root, 3).await;
            let ids = [1, 2, 3];
            let applied = |id: i64| {
                let db = state.db.clone();
                async move { db::applied_steps(&db, id).await.unwrap() }
            };
            let stack = |id: i64| {
                let db = state.db.clone();
                async move { db::list_snapshots(&db, id).await.unwrap().len() }
            };
            let in_colour = |events: &[String]| {
                events
                    .iter()
                    .filter(|e| e.contains("\"type\":\"image_in_colour\""))
                    .count()
            };

            // Photos in colour are not painted, and need no model to be told: none
            // is downloaded. They are not failures, and not "restored" either.
            let events = batch(&state, &ids, &["organize", COLORIZE]).await;
            assert_eq!(in_colour(&events), 3);
            assert!(!state.models_dir().exists());
            for id in ids {
                let img = db::get_image(&state.db, id).await.unwrap().unwrap();
                assert_eq!((img.status.as_str(), img.error), ("organized", None));
                assert_eq!(applied(id).await, [COLORIZE_SKIPPED]);
                assert_eq!(stack(id).await, 1);
                let rel = img.organized_path.unwrap();
                assert_eq!(
                    pixels(&state, &rel),
                    pixels(&state, &snapshot_rel_of(&state, id, 0).await)
                );
            }

            // Run again: it is not looked at again, nothing new is stored.
            let events = batch(&state, &ids, &["organize", COLORIZE]).await;
            assert_eq!(in_colour(&events), 0);
            for id in ids {
                assert_eq!(applied(id).await, [COLORIZE_SKIPPED]);
                assert_eq!(stack(id).await, 1);
            }

            // Other steps still run on it, and colourize is still not tried.
            let events = batch(&state, &ids, &["organize", "crop", COLORIZE]).await;
            assert_eq!(in_colour(&events), 0);
            for id in ids {
                assert_eq!(applied(id).await, [COLORIZE_SKIPPED, "crop"]);
                let img = db::get_image(&state.db, id).await.unwrap().unwrap();
                assert_eq!(img.status, "restored");
            }
            assert!(!state.models_dir().exists());

            // Undoing it back to before makes the photo open to being looked at once more.
            for id in ids {
                crate::commands::go_to_snapshot(&state, id, |_| 0)
                    .await
                    .unwrap();
                assert!(applied(id).await.is_empty());
            }
            let events = batch(&state, &ids, &["organize", COLORIZE]).await;
            assert_eq!(in_colour(&events), 3);
            for id in ids {
                assert_eq!(applied(id).await, [COLORIZE_SKIPPED]);
                let img = db::get_image(&state.db, id).await.unwrap().unwrap();
                assert_eq!(img.status, "organized");
            }
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Lightness moved between two states of a photo, on average, and the chroma
    /// the second has.
    fn drift(before: &RgbImage, after: &RgbImage) -> (f32, f32) {
        let lin = crate::imaging::srgb_lut();
        let lab = |img: &RgbImage| -> Vec<(f32, f32, f32)> {
            img.pixels()
                .map(|p| crate::imaging::rgb_to_lab(lin, p[0], p[1], p[2]))
                .collect()
        };
        let (x, y) = (lab(before), lab(after));
        let n = x.len() as f32;
        (
            x.iter()
                .zip(&y)
                .map(|(p, q)| (p.0 - q.0).abs())
                .sum::<f32>()
                / n,
            y.iter().map(|p| p.1.hypot(p.2)).sum::<f32>() / n,
        )
    }

    #[test]
    #[ignore = "runs the real DeOldify model (255 MB): set PHOTO_ARCHIVER_MODEL_DIR to the folder with deoldify.onnx"]
    fn the_real_model_colours_the_grey_photos_of_a_batch_and_one_picked_by_hand() {
        let root: PathBuf = std::env::temp_dir().join(format!("pa_paint_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup_n(&root, 2).await;
            // Scan 1 is in colour. Scan 2 is a public-domain print, grey.
            let scan = state.source_dir().unwrap().join("SCAN_0002.jpg");
            let print = Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/assets/after-3.webp");
            let grey = image::DynamicImage::ImageRgb8(crate::imaging::open_rgb(&print).unwrap())
                .grayscale()
                .resize(450, 450, image::imageops::FilterType::Lanczos3)
                .into_rgb8();
            crate::imaging::save_rgb(&grey, &scan).unwrap();
            let june = PhotoDate::new(Some(1978), Some(6), Precision::Exact);
            let id_of = |name: &str| {
                let (db, name) = (state.db.clone(), name.to_string());
                async move {
                    sqlx::query_scalar::<_, i64>("SELECT id FROM images WHERE filename = ?")
                        .bind(name)
                        .fetch_one(&db)
                        .await
                        .unwrap()
                }
            };
            let (colour_id, grey_id) = (id_of("SCAN_0001.jpg").await, id_of("SCAN_0002.jpg").await);
            for id in [colour_id, grey_id] {
                db::update_image_meta(&state.db, id, june, None, None)
                    .await
                    .unwrap();
            }
            let models = std::path::PathBuf::from(
                std::env::var_os("PHOTO_ARCHIVER_MODEL_DIR").expect("PHOTO_ARCHIVER_MODEL_DIR"),
            );
            std::fs::create_dir_all(state.models_dir()).unwrap();
            let (from, to) = (
                models.join("deoldify.onnx"),
                state.models_dir().join("deoldify.onnx"),
            );
            std::fs::hard_link(&from, &to)
                .or_else(|_| std::fs::copy(&from, &to).map(|_| ()))
                .unwrap();

            let get = |id: i64| {
                let db = state.db.clone();
                async move { db::get_image(&db, id).await.unwrap().unwrap() }
            };
            let applied = |id: i64| {
                let db = state.db.clone();
                async move { db::applied_steps(&db, id).await.unwrap() }
            };
            let stack = |id: i64| {
                let db = state.db.clone();
                async move { db::list_snapshots(&db, id).await.unwrap().len() }
            };
            let tip = |id: i64| {
                let state = &state;
                async move { pixels(state, &get(id).await.organized_path.unwrap()) }
            };
            let in_colour = |events: &[String]| {
                events
                    .iter()
                    .filter(|e| e.contains("\"type\":\"image_in_colour\""))
                    .count()
            };

            // In a batch the grey photo is painted and the one in colour is not.
            let events = batch(&state, &[colour_id, grey_id], &["organize", COLORIZE]).await;
            assert_eq!(in_colour(&events), 1);
            assert_eq!(applied(colour_id).await, [COLORIZE_SKIPPED]);
            assert_eq!(applied(grey_id).await, [COLORIZE]);
            assert_eq!(get(colour_id).await.status, "organized");
            assert_eq!(get(grey_id).await.status, "restored");
            assert_eq!((stack(colour_id).await, stack(grey_id).await), (1, 1));
            let base = pixels(&state, &snapshot_rel_of(&state, grey_id, 0).await);
            let painted = tip(grey_id).await;
            let (moved, chroma) = drift(&base, &painted);
            println!("batch: lightness moved {moved:.3}, chroma {chroma:.1}");
            assert!(moved < 0.5, "lightness moved {moved}");
            assert!(chroma > 5.0, "chroma {chroma}");
            let abs = state
                .output_dir()
                .join(get(grey_id).await.organized_path.unwrap());
            assert_eq!(
                text(&abs, ::exif::Tag::DateTimeOriginal).as_deref(),
                Some("1978:06:01 00:00:00")
            );
            assert_eq!(
                text(&abs, ::exif::Tag::ImageDescription).as_deref(),
                Some("Source: SCAN_0002.jpg")
            );
            let colour = tip(colour_id).await;

            // Run again: nothing happens.
            let events = batch(&state, &[colour_id, grey_id], &["organize", COLORIZE]).await;
            assert_eq!(in_colour(&events), 0);
            assert_eq!((stack(colour_id).await, stack(grey_id).await), (1, 1));
            assert_eq!(tip(grey_id).await, painted);

            // One photo picked by hand is painted though it is in colour, also
            // after a batch passed it over.
            batch(&state, &[colour_id], &["organize", COLORIZE]).await;
            assert_eq!(applied(colour_id).await, [COLORIZE_SKIPPED, COLORIZE]);
            assert_eq!(stack(colour_id).await, 2);
            let repainted = tip(colour_id).await;
            assert_ne!(repainted, colour);
            let (moved, _) = drift(&colour, &repainted);
            assert!(moved < 0.5, "lightness moved {moved}");

            // And it is one step to undo.
            crate::commands::go_to_snapshot(&state, colour_id, |pos| pos - 1)
                .await
                .unwrap();
            assert_eq!(tip(colour_id).await, colour);
            assert_eq!(applied(colour_id).await, [COLORIZE_SKIPPED]);
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_crop_by_hand_is_one_undoable_step_that_recipes_leave_alone() {
        let root: PathBuf = std::env::temp_dir().join(format!("pa_hand_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup(&root).await;
            let out = state.output_dir();
            let get = || async { db::get_image(&state.db, 1).await.unwrap().unwrap() };
            let size = || async {
                let rel = get().await.organized_path.unwrap();
                image::image_dimensions(out.join(rel)).unwrap()
            };
            let applied = || async { db::applied_steps(&state.db, 1).await.unwrap() };
            let stack = || async { db::list_snapshots(&state.db, 1).await.unwrap().len() };
            let state_ref = &state;
            let hand = |angle: f64| async move {
                let rect = CropRect {
                    x: 0.1,
                    y: 0.1,
                    w: 0.5,
                    h: 0.5,
                };
                crate::commands::crop_one(state_ref, 1, angle, rect).await
            };

            // A photo that was never filed is filed, then cropped, as a step of its own.
            assert_eq!(get().await.status, "new");
            let thumb = state.thumbnails_dir().join("1.jpg");
            std::fs::write(&thumb, b"stale").unwrap();
            let img = hand(0.0).await.unwrap();
            assert_eq!(img.status, "restored");
            assert_eq!((img.width, img.height), (Some(120), Some(90)));
            assert_eq!(size().await, (120, 90));
            assert_eq!(applied().await, ["manual_crop"]);
            assert_eq!(stack().await, 1);
            assert!(
                !thumb.exists(),
                "the thumbnail is made again from the new copy"
            );
            let by_step = ImageFilters {
                step: Some("manual_crop".into()),
                ..Default::default()
            };
            assert_eq!(db::list_image_ids(&state.db, &by_step).await.unwrap(), [1]);

            // A recipe asking for the automatic crop and straighten leaves it be.
            restore(&state, &["organize", "crop", "deskew"], false).await;
            assert_eq!(applied().await, ["manual_crop"]);
            assert_eq!((size().await, stack().await), ((120, 90), 1));
            // …but the other steps still run on top of it.
            restore(&state, &["organize", "crop", "restore_color"], false).await;
            assert_eq!(applied().await, ["manual_crop", "restore_color"]);
            assert_eq!(size().await, (120, 90));

            // Undo brings the full copy back, and now the recipe does crop it.
            crate::commands::go_to_snapshot(&state, 1, |pos| pos - 2)
                .await
                .unwrap();
            assert_eq!((size().await, applied().await.len()), ((240, 180), 0));
            assert_eq!(get().await.status, "organized");
            restore(&state, &["organize", "crop"], false).await;
            assert_eq!(applied().await, ["crop"]);
            let auto = size().await;
            assert!(
                auto.0 < 240 && auto.1 < 180 && auto != (120, 90),
                "{auto:?}"
            );

            // By hand on top of the automatic crop; the recipe does neither again.
            hand(2.5).await.unwrap();
            assert_eq!(applied().await, ["crop", "manual_crop"]);
            let framed = size().await;
            assert!(framed.0 < auto.0 && framed.1 < auto.1, "{framed:?}");
            restore(&state, &["organize", "crop", "deskew"], false).await;
            assert_eq!(applied().await, ["crop", "manual_crop"]);
            assert_eq!((size().await, stack().await), (framed, 2));

            // Undo and redo walk over it like over any step.
            crate::commands::go_to_snapshot(&state, 1, |pos| pos - 1)
                .await
                .unwrap();
            assert_eq!(
                (size().await, applied().await),
                (auto, ["crop"].map(String::from).to_vec())
            );
            crate::commands::go_to_snapshot(&state, 1, |pos| pos + 1)
                .await
                .unwrap();
            assert_eq!((size().await, applied().await.len()), (framed, 2));
            let img = get().await;
            assert_eq!(
                (img.width, img.height),
                (Some(framed.0 as i64), Some(framed.1 as i64))
            );

            // A crop that cannot be made changes nothing; neither does a busy photo.
            let bad = CropRect {
                x: 0.0,
                y: 0.0,
                w: 0.0,
                h: 1.0,
            };
            assert!(crate::commands::crop_one(&state, 1, 0.0, bad)
                .await
                .is_err());
            assert!(hand(60.0).await.is_err());
            state.set_busy(&[1]);
            assert!(hand(0.0).await.is_err());
            state.release(1);
            assert_eq!(
                (size().await, applied().await.len(), stack().await),
                (framed, 2, 2)
            );

            // Starting over goes back to the scan and forgets the crop by hand.
            restore(&state, &["organize"], true).await;
            assert_eq!((size().await, applied().await.len()), ((240, 180), 0));
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn iphone_photos_are_scanned_filed_and_shown_and_a_broken_one_only_fails_itself() {
        let root: PathBuf = std::env::temp_dir().join(format!("pa_heic_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup(&root).await;
            let (source, out) = (state.source_dir().unwrap(), state.output_dir());
            let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
            std::fs::create_dir_all(source.join("1978/06")).unwrap();
            std::fs::copy(
                fixtures.join("iphone-like.heic"),
                source.join("IMG_0001.HEIC"),
            )
            .unwrap();
            std::fs::copy(
                fixtures.join("plain.heic"),
                source.join("1978/06/SCAN_0002_Strand.heif"),
            )
            .unwrap();
            std::fs::write(
                source.join("IMG_0003.heic"),
                b"\0\0\0\x18ftypheic\0\0\0\0heic",
            )
            .unwrap();
            assert_eq!(
                crate::scan::scan_source(&state.db, source.clone())
                    .await
                    .unwrap(),
                3
            );

            let by_name = |name: &str| {
                let name = name.to_string();
                let db = state.db.clone();
                async move {
                    let id: i64 = sqlx::query_scalar("SELECT id FROM images WHERE filename = ?")
                        .bind(name)
                        .fetch_one(&db)
                        .await
                        .unwrap();
                    db::get_image(&db, id).await.unwrap().unwrap()
                }
            };
            let (phone, strand, broken) = (
                by_name("IMG_0001.HEIC").await,
                by_name("SCAN_0002_Strand.heif").await,
                by_name("IMG_0003.heic").await,
            );
            // The size is that of the photo as shown, turned; a broken one has none.
            assert_eq!((phone.width, phone.height), (Some(120), Some(180)));
            assert_eq!((strand.width, strand.height), (Some(96), Some(64)));
            assert_eq!((strand.year, strand.month), (Some(1978), Some(6)));
            assert_eq!((broken.width, broken.height), (None, None));

            // Thumbnails, the large view and duplicate finding all take them.
            let thumb = state.thumbnails_dir().join("phone.jpg");
            let jpeg =
                crate::thumbnails::ensure_thumbnail(&source.join("IMG_0001.HEIC"), &thumb, 64)
                    .unwrap();
            assert_eq!(jpeg[..2], [0xFF, 0xD8]);
            assert_eq!(image::image_dimensions(&thumb).unwrap(), (43, 64));
            let shown = crate::imaging::displayable(&source.join("IMG_0001.HEIC")).unwrap();
            assert_eq!(shown[..2], [0xFF, 0xD8]);
            assert!(crate::hash::phash(&source.join("IMG_0001.HEIC")).is_ok());
            assert!(crate::hash::phash(&source.join("IMG_0003.heic")).is_err());

            // Restoring works for the two and fails the third, and only that one.
            let ids = [phone.id, strand.id, broken.id];
            let task = db::create_task(&state.db, "[]", 3).await.unwrap();
            db::add_task_items(&state.db, task, &ids).await.unwrap();
            let steps = ["organize", "orient", "crop"].map(String::from).to_vec();
            let channel = Channel::new(|_| Ok(()));
            run(&state, task, ids.to_vec(), steps, false, &channel)
                .await
                .unwrap();
            state.finish();
            let t = db::get_task(&state.db, task).await.unwrap().unwrap();
            assert_eq!((t.completed_images, t.failed_images), (2, 1));

            let phone = by_name("IMG_0001.HEIC").await;
            let filed = out.join(phone.organized_path.as_ref().unwrap());
            assert!(phone
                .organized_path
                .unwrap()
                .ends_with(&format!("IMG_0001_{}.jpg", phone.id)));
            assert_eq!(std::fs::read(&filed).unwrap()[..2], [0xFF, 0xD8]);
            let (w, h) = image::image_dimensions(&filed).unwrap();
            assert!(w <= 120 && h <= 180 && h > w, "{w}×{h}");
            let strand = by_name("SCAN_0002_Strand.heif").await;
            assert_eq!(
                strand.organized_path,
                Some(format!(
                    "organized/1978/1978-06_SCAN_0002_{}.jpg",
                    strand.id
                ))
            );
            assert_eq!(strand.status, "restored");
            let broken = by_name("IMG_0003.heic").await;
            assert_eq!(broken.status, "failed");
            assert!(broken.error.unwrap().contains("HEIC"));
            assert!(broken.organized_path.is_none());
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn changing_the_precision_moves_the_filed_copy() {
        let root: PathBuf = std::env::temp_dir().join(format!("pa_rough_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup(&root).await;
            let out = state.output_dir();
            restore(&state, &["organize"], false).await;

            let date = |y, m, p| PhotoDate::new(Some(y), m, p);
            let steps = [
                (
                    date(1975, None, Precision::Circa),
                    "organized/1975/1975-ca_SCAN_0001_1.jpg",
                ),
                (
                    date(1975, Some(6), Precision::Decade),
                    "organized/1970s/1970s_SCAN_0001_1.jpg",
                ),
                (
                    date(1975, None, Precision::Exact),
                    "organized/1975/1975_SCAN_0001_1.jpg",
                ),
                (
                    date(1975, Some(6), Precision::Exact),
                    "organized/1975/1975-06_SCAN_0001_1.jpg",
                ),
                (
                    date(1975, None, Precision::Circa),
                    "organized/1975/1975-ca_SCAN_0001_1.jpg",
                ),
            ];
            let mut previous = "organized/unsorted/SCAN_0001_1.jpg".to_string();
            for (date, want) in steps {
                db::update_image_meta(&state.db, 1, date, None, None)
                    .await
                    .unwrap();
                let img = db::get_image(&state.db, 1).await.unwrap().unwrap();
                assert_eq!(
                    refile(&state, &img, false).await.unwrap().as_deref(),
                    Some(want)
                );
                assert_eq!(img.date(), date);
                let img = db::get_image(&state.db, 1).await.unwrap().unwrap();
                assert_eq!(img.organized_path.as_deref(), Some(want));
                assert!(out.join(want).exists());
                assert!(!out.join(&previous).exists(), "{previous} was left behind");
                previous = want.to_string();
            }

            // The copy says what the date really is, and the old folders are gone.
            let file = std::fs::File::open(out.join(&previous)).unwrap();
            let exif = ::exif::Reader::new()
                .read_from_container(&mut std::io::BufReader::new(file))
                .unwrap();
            let note = exif
                .get_field(::exif::Tag::ImageDescription, ::exif::In::PRIMARY)
                .unwrap();
            assert!(note
                .display_value()
                .to_string()
                .contains("date: circa 1975"));
            assert!(!out.join("organized/1970s").exists());
            assert!(!out.join("organized/unsorted").exists());
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn set_format(state: &AppState, format: ArchiveFormat) {
        state.settings.lock().unwrap().archive_format = format;
    }

    fn pixels(state: &AppState, rel: &str) -> RgbImage {
        crate::imaging::open_rgb(&state.output_dir().join(rel)).unwrap()
    }

    fn text(path: &Path, tag: ::exif::Tag) -> Option<String> {
        let mut reader = std::io::BufReader::new(std::fs::File::open(path).unwrap());
        let exif = ::exif::Reader::new()
            .read_from_container(&mut reader)
            .ok()?;
        match &exif.get_field(tag, ::exif::In::PRIMARY)?.value {
            ::exif::Value::Ascii(v) => Some(String::from_utf8_lossy(&v[0]).into_owned()),
            _ => None,
        }
    }

    async fn snapshot_rel(state: &AppState, seq: i64) -> String {
        snapshot_rel_of(state, 1, seq).await
    }

    async fn snapshot_rel_of(state: &AppState, id: i64, seq: i64) -> String {
        db::snapshot_path_at(&state.db, id, seq)
            .await
            .unwrap()
            .unwrap()
    }

    #[test]
    fn a_caption_goes_into_the_filed_copy_and_changes_in_place() {
        const CAPTION: &str = "Oma Rosa & Tante Heidi in Thun\nZweite Zeile: ä ö ü é";
        for format in [ArchiveFormat::Jpeg, ArchiveFormat::Tiff, ArchiveFormat::Png] {
            let ext = format.ext();
            let root: PathBuf =
                std::env::temp_dir().join(format!("pa_caption_{ext}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            tauri::async_runtime::block_on(async {
                let state = setup(&root).await;
                set_format(&state, format);
                let out = state.output_dir();
                let get = || async { db::get_image(&state.db, 1).await.unwrap().unwrap() };
                let description = |rel: &str| text(&out.join(rel), ::exif::Tag::ImageDescription);
                let june = PhotoDate::new(Some(1978), Some(6), Precision::Exact);
                let set = |date: PhotoDate, caption: Option<&str>| {
                    let state = &state;
                    let caption = caption.map(String::from);
                    async move {
                        db::update_image_meta(&state.db, 1, date, None, caption)
                            .await
                            .unwrap();
                        let img = db::get_image(&state.db, 1).await.unwrap().unwrap();
                        refile(state, &img, true).await.unwrap().unwrap()
                    }
                };
                db::update_image_meta(&state.db, 1, june, None, None)
                    .await
                    .unwrap();

                restore(&state, &["organize", "crop"], false).await;
                let rel = get().await.organized_path.unwrap();
                assert_eq!(rel, format!("organized/1978/1978-06_SCAN_0001_1.{ext}"));
                assert_eq!(description(&rel).as_deref(), Some("Source: SCAN_0001.jpg"));
                let tip = pixels(&state, &rel);
                let before = get().await;
                let snapshots = db::list_snapshots(&state.db, 1).await.unwrap().len();
                let applied = db::applied_steps(&state.db, 1).await.unwrap();

                // A caption is the description, and no step of the history.
                assert_eq!(set(june, Some(CAPTION)).await, rel);
                assert_eq!(description(&rel).as_deref(), Some(CAPTION));
                assert_eq!(
                    text(&out.join(&rel), ::exif::Tag::DateTimeOriginal).as_deref(),
                    Some("1978:06:01 00:00:00")
                );
                assert_eq!(set(june, Some("Anders")).await, rel);
                assert_eq!(description(&rel).as_deref(), Some("Anders"));
                assert_eq!(pixels(&state, &rel), tip);
                let after = get().await;
                assert_eq!(after.caption.as_deref(), Some("Anders"));
                assert_eq!(
                    (
                        after.status.as_str(),
                        after.history_pos,
                        after.organized_path.clone()
                    ),
                    (
                        before.status.as_str(),
                        before.history_pos,
                        before.organized_path.clone()
                    )
                );
                assert_eq!(
                    db::list_snapshots(&state.db, 1).await.unwrap().len(),
                    snapshots
                );
                assert_eq!(db::applied_steps(&state.db, 1).await.unwrap(), applied);

                // The caption stays through another step, an undo, and starting over.
                set(june, Some(CAPTION)).await;
                restore(&state, &["organize", "crop", "restore_color"], false).await;
                assert_eq!(description(&rel).as_deref(), Some(CAPTION));
                crate::commands::go_to_snapshot(&state, 1, |pos| pos - 1)
                    .await
                    .unwrap();
                assert_eq!(description(&rel).as_deref(), Some(CAPTION));
                crate::commands::go_to_snapshot(&state, 1, |pos| pos + 1)
                    .await
                    .unwrap();
                assert_eq!(description(&rel).as_deref(), Some(CAPTION));
                let hand = CropRect {
                    x: 0.1,
                    y: 0.1,
                    w: 0.5,
                    h: 0.5,
                };
                crate::commands::crop_one(&state, 1, 0.0, hand)
                    .await
                    .unwrap();
                assert_eq!(description(&rel).as_deref(), Some(CAPTION));
                restore(&state, &["organize"], true).await;
                assert_eq!(description(&rel).as_deref(), Some(CAPTION));
                assert_eq!(get().await.caption.as_deref(), Some(CAPTION));

                // A new date moves the file, and the caption goes along.
                let moved = set(
                    PhotoDate::new(Some(1980), None, Precision::Circa),
                    Some(CAPTION),
                )
                .await;
                assert_eq!(moved, format!("organized/1980/1980-ca_SCAN_0001_1.{ext}"));
                assert_eq!(description(&moved).as_deref(), Some(CAPTION));
                assert!(!out.join(&rel).exists());

                // Taking it away gives the source note back, in place.
                assert_eq!(
                    set(june, None).await,
                    format!("organized/1978/1978-06_SCAN_0001_1.{ext}")
                );
                let rel = get().await.organized_path.unwrap();
                assert_eq!(description(&rel).as_deref(), Some("Source: SCAN_0001.jpg"));
                state.db.close().await;
            });
            std::fs::remove_dir_all(&root).unwrap();
        }
    }

    /// The Windows tags of a filed copy, as the `;`-separated names in `XPKeywords`.
    fn keywords(path: &Path) -> Option<String> {
        let mut reader = std::io::BufReader::new(std::fs::File::open(path).unwrap());
        let exif = ::exif::Reader::new()
            .read_from_container(&mut reader)
            .ok()?;
        let tag = ::exif::Tag(::exif::Context::Tiff, 0x9c9e);
        match &exif.get_field(tag, ::exif::In::PRIMARY)?.value {
            ::exif::Value::Byte(v) => {
                let units: Vec<u16> = v
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .take_while(|&u| u != 0)
                    .collect();
                Some(String::from_utf16(&units).unwrap())
            }
            _ => None,
        }
    }

    #[test]
    fn people_go_into_the_filed_copy_and_follow_every_change() {
        for format in [ArchiveFormat::Jpeg, ArchiveFormat::Tiff, ArchiveFormat::Png] {
            let ext = format.ext();
            let root: PathBuf =
                std::env::temp_dir().join(format!("pa_people_{ext}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            tauri::async_runtime::block_on(async {
                let state = setup(&root).await;
                set_format(&state, format);
                let out = state.output_dir();
                let get = || async { db::get_image(&state.db, 1).await.unwrap().unwrap() };
                let june = PhotoDate::new(Some(1978), Some(6), Precision::Exact);
                db::update_image_meta(&state.db, 1, june, None, Some("Am See".into()))
                    .await
                    .unwrap();
                restore(&state, &["organize", "crop"], false).await;
                let rel = get().await.organized_path.unwrap();
                assert_eq!(keywords(&out.join(&rel)), None);
                let tip = pixels(&state, &rel);

                let set = |names: &[&str]| {
                    let state = &state;
                    let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
                    async move {
                        crate::people::set(&state.db, 1, &names).await.unwrap();
                        let img = db::get_image(&state.db, 1).await.unwrap().unwrap();
                        let before = img.organized_path.clone();
                        let rel = refile(state, &img, true).await.unwrap().unwrap();
                        assert_eq!(Some(&rel), before.as_ref());
                        rel
                    }
                };
                assert_eq!(set(&["rosa bühler", "Hans"]).await, rel);
                let said = |rel: &str| keywords(&out.join(rel));
                assert_eq!(said(&rel).as_deref(), Some("rosa bühler;Hans"));
                assert_eq!(
                    text(&out.join(&rel), ::exif::Tag::ImageDescription).as_deref(),
                    Some("Am See")
                );
                assert_eq!(pixels(&state, &rel), tip);
                assert_eq!(get().await.people.0, ["rosa bühler", "Hans"]);

                // Through another step, an undo and a redo, a crop by hand.
                restore(&state, &["organize", "crop", "restore_color"], false).await;
                assert_eq!(said(&rel).as_deref(), Some("rosa bühler;Hans"));
                crate::commands::go_to_snapshot(&state, 1, |pos| pos - 1)
                    .await
                    .unwrap();
                assert_eq!(said(&rel).as_deref(), Some("rosa bühler;Hans"));
                crate::commands::go_to_snapshot(&state, 1, |pos| pos + 1)
                    .await
                    .unwrap();
                let hand = CropRect {
                    x: 0.1,
                    y: 0.1,
                    w: 0.5,
                    h: 0.5,
                };
                crate::commands::crop_one(&state, 1, 0.0, hand)
                    .await
                    .unwrap();
                assert_eq!(said(&rel).as_deref(), Some("rosa bühler;Hans"));

                // Starting over from the scan files it again with them.
                restore(&state, &["organize"], true).await;
                assert_eq!(said(&rel).as_deref(), Some("rosa bühler;Hans"));

                // A new date moves the file, and the names go along.
                db::update_image_meta(
                    &state.db,
                    1,
                    PhotoDate::new(Some(1980), None, Precision::Circa),
                    None,
                    Some("Am See".into()),
                )
                .await
                .unwrap();
                let moved = refile(&state, &get().await, false).await.unwrap().unwrap();
                assert_eq!(moved, format!("organized/1980/1980-ca_SCAN_0001_1.{ext}"));
                assert_eq!(said(&moved).as_deref(), Some("rosa bühler;Hans"));

                // Renaming a person writes the new spelling into the file.
                let r = crate::people::rename(&state.db, "HANS", "Hänsli", false)
                    .await
                    .unwrap();
                assert!(!r.collides);
                refile(&state, &get().await, true).await.unwrap();
                assert_eq!(said(&moved).as_deref(), Some("rosa bühler;Hänsli"));

                // Writing the archive in another format keeps them.
                let other = if format == ArchiveFormat::Png {
                    ArchiveFormat::Tiff
                } else {
                    ArchiveFormat::Png
                };
                assert!(convert(&state, &get().await, other).await.unwrap());
                let converted = get().await.organized_path.unwrap();
                assert!(converted.ends_with(other.ext()));
                assert_eq!(said(&converted).as_deref(), Some("rosa bühler;Hänsli"));

                // Nobody left: nothing of them is in the file.
                assert_eq!(set(&[]).await, converted);
                assert_eq!(said(&converted), None);
                let bytes = std::fs::read(out.join(&converted)).unwrap();
                let utf16: Vec<u8> = "Hänsli".encode_utf16().flat_map(u16::to_le_bytes).collect();
                for gone in ["Hänsli".as_bytes(), utf16.as_slice(), "bühler".as_bytes()] {
                    assert!(!bytes.windows(gone.len()).any(|w| w == gone));
                }
                state.db.close().await;
            });
            std::fs::remove_dir_all(&root).unwrap();
        }
    }

    /// Where the GPS entries of a filed copy say it was taken.
    fn gps_of(path: &Path) -> Option<(f64, f64)> {
        let mut reader = std::io::BufReader::new(std::fs::File::open(path).unwrap());
        let exif = ::exif::Reader::new()
            .read_from_container(&mut reader)
            .ok()?;
        let axis = |value: ::exif::Tag, reference: ::exif::Tag, negative: &[u8]| {
            let ::exif::Value::Rational(v) = &exif.get_field(value, ::exif::In::PRIMARY)?.value
            else {
                return None;
            };
            let degrees = v[0].to_f64() + v[1].to_f64() / 60.0 + v[2].to_f64() / 3600.0;
            let ::exif::Value::Ascii(r) = &exif.get_field(reference, ::exif::In::PRIMARY)?.value
            else {
                return None;
            };
            Some(if r[0] == negative { -degrees } else { degrees })
        };
        Some((
            axis(::exif::Tag::GPSLatitude, ::exif::Tag::GPSLatitudeRef, b"S")?,
            axis(
                ::exif::Tag::GPSLongitude,
                ::exif::Tag::GPSLongitudeRef,
                b"W",
            )?,
        ))
    }

    /// The place an XMP packet in a filed copy names.
    fn location_of(path: &Path) -> Option<String> {
        let bytes = std::fs::read(path).unwrap();
        let (open, close) = (b"<Iptc4xmpCore:Location>", b"</Iptc4xmpCore:Location>");
        let from = bytes.windows(open.len()).position(|w| w == open)? + open.len();
        let len = bytes[from..]
            .windows(close.len())
            .position(|w| w == close)?;
        Some(String::from_utf8(bytes[from..from + len].to_vec()).unwrap())
    }

    #[test]
    fn a_place_goes_into_the_filed_copy_and_follows_every_change() {
        use crate::places::Place;
        let near = |got: Option<(f64, f64)>, want: (f64, f64)| {
            let (lat, lon) = got.expect("a position");
            assert!(
                (lat - want.0).abs() < 1e-6 && (lon - want.1).abs() < 1e-6,
                "{lat}, {lon} is not {want:?}"
            );
        };
        for format in [ArchiveFormat::Jpeg, ArchiveFormat::Tiff, ArchiveFormat::Png] {
            let ext = format.ext();
            let root: PathBuf =
                std::env::temp_dir().join(format!("pa_places_{ext}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            tauri::async_runtime::block_on(async {
                let state = setup_n(&root, 2).await;
                set_format(&state, format);
                let out = state.output_dir();
                let get = |id: i64| {
                    let state = &state;
                    async move { db::get_image(&state.db, id).await.unwrap().unwrap() }
                };
                let june = PhotoDate::new(Some(1978), Some(6), Precision::Exact);
                for id in [1, 2] {
                    db::update_image_meta(&state.db, id, june, None, None)
                        .await
                        .unwrap();
                }
                let restore_both = |steps: &[&str], force: bool| {
                    let state = &state;
                    let steps: Vec<String> = steps.iter().map(|s| s.to_string()).collect();
                    async move {
                        let task = db::create_task(&state.db, "[]", 2).await.unwrap();
                        db::add_task_items(&state.db, task, &[1, 2]).await.unwrap();
                        let channel = Channel::new(|_| Ok(()));
                        run(state, task, vec![1, 2], steps, force, &channel)
                            .await
                            .unwrap();
                        state.finish();
                    }
                };
                restore_both(&["organize", "crop"], false).await;
                let (one, two) = (get(1).await, get(2).await);
                let (rel1, rel2) = (one.organized_path.unwrap(), two.organized_path.unwrap());
                let (file1, file2) = (out.join(&rel1), out.join(&rel2));
                assert_eq!((gps_of(&file1), location_of(&file1)), (None, None));
                let tip = pixels(&state, &rel1);

                // One photo gets a place with a position; the filed copy says so.
                let bern = Place {
                    city: Some("Bern".into()),
                    country: Some("Switzerland".into()),
                    lat: Some(46.948),
                    lon: Some(7.4474),
                    ..place_named("Bern")
                };
                crate::commands::put_at(&state, &[1], Some(&bern))
                    .await
                    .unwrap();
                near(gps_of(&file1), (46.948, 7.4474));
                assert_eq!(location_of(&file1).as_deref(), Some("Bern"));
                assert_eq!(pixels(&state, &rel1), tip);
                assert_eq!((gps_of(&file2), location_of(&file2)), (None, None));

                // The other photo typed the name only: it is at that place, with its position.
                crate::commands::put_at(&state, &[2], Some(&place_named("BERN")))
                    .await
                    .unwrap();
                near(gps_of(&file2), (46.948, 7.4474));
                assert_eq!(location_of(&file2).as_deref(), Some("Bern"));

                // A new position for the place is a new position on both filed copies.
                let moved = Place {
                    lat: Some(-33.8688),
                    lon: Some(-151.2093),
                    ..bern.clone()
                };
                crate::commands::put_at(&state, &[1], Some(&moved))
                    .await
                    .unwrap();
                near(gps_of(&file1), (-33.8688, -151.2093));
                near(gps_of(&file2), (-33.8688, -151.2093));

                // Through another step, an undo and a redo, a crop by hand.
                restore_both(&["organize", "crop", "restore_color"], false).await;
                near(gps_of(&file1), (-33.8688, -151.2093));
                near(gps_of(&file2), (-33.8688, -151.2093));
                crate::commands::go_to_snapshot(&state, 1, |pos| pos - 1)
                    .await
                    .unwrap();
                near(gps_of(&file1), (-33.8688, -151.2093));
                assert_eq!(location_of(&file1).as_deref(), Some("Bern"));
                crate::commands::go_to_snapshot(&state, 1, |pos| pos + 1)
                    .await
                    .unwrap();
                let hand = CropRect {
                    x: 0.1,
                    y: 0.1,
                    w: 0.5,
                    h: 0.5,
                };
                crate::commands::crop_one(&state, 1, 0.0, hand)
                    .await
                    .unwrap();
                near(gps_of(&file1), (-33.8688, -151.2093));
                assert_eq!(location_of(&file1).as_deref(), Some("Bern"));

                // Starting over from the scan files it again with its place.
                restore_both(&["organize"], true).await;
                near(gps_of(&file1), (-33.8688, -151.2093));
                near(gps_of(&file2), (-33.8688, -151.2093));

                // A new date moves the file, and the place goes along.
                db::update_image_meta(
                    &state.db,
                    1,
                    PhotoDate::new(Some(1980), None, Precision::Circa),
                    None,
                    None,
                )
                .await
                .unwrap();
                let moved_rel = refile(&state, &get(1).await, false).await.unwrap().unwrap();
                assert!(
                    moved_rel.starts_with("organized/1980/1980-ca_SCAN_")
                        && moved_rel.ends_with(&format!("_1.{ext}")),
                    "{moved_rel}"
                );
                assert!(!out.join(&rel1).exists());
                let file1 = out.join(&moved_rel);
                near(gps_of(&file1), (-33.8688, -151.2093));
                assert_eq!(location_of(&file1).as_deref(), Some("Bern"));

                // Renaming the place writes the new spelling into both files.
                let r = crate::places::rename(&state.db, "bern", "Bern, Schweiz", false)
                    .await
                    .unwrap();
                assert!(!r.collides);
                for id in [1, 2] {
                    refile(&state, &get(id).await, true).await.unwrap();
                }
                assert_eq!(location_of(&file1).as_deref(), Some("Bern, Schweiz"));
                assert_eq!(location_of(&file2).as_deref(), Some("Bern, Schweiz"));
                near(gps_of(&file2), (-33.8688, -151.2093));

                // Writing the archive in another format keeps it.
                let other = if format == ArchiveFormat::Png {
                    ArchiveFormat::Tiff
                } else {
                    ArchiveFormat::Png
                };
                assert!(convert(&state, &get(1).await, other).await.unwrap());
                let converted = out.join(get(1).await.organized_path.unwrap());
                assert!(converted.to_string_lossy().ends_with(other.ext()));
                near(gps_of(&converted), (-33.8688, -151.2093));
                assert_eq!(location_of(&converted).as_deref(), Some("Bern, Schweiz"));

                // No place any more: nothing of it is in the files.
                crate::commands::put_at(&state, &[1, 2], None)
                    .await
                    .unwrap();
                for file in [&converted, &file2] {
                    assert_eq!((gps_of(file), location_of(file)), (None, None));
                    let bytes = std::fs::read(file).unwrap();
                    assert!(!bytes.windows(5).any(|w| w == b"Bern,"));
                }
                state.db.close().await;
            });
            std::fs::remove_dir_all(&root).unwrap();
        }
    }

    fn place_named(name: &str) -> crate::places::Place {
        crate::places::Place {
            name: name.into(),
            ..Default::default()
        }
    }

    #[test]
    fn the_upscaled_copy_is_a_jpeg_whatever_the_archive_is() {
        for (organized, enhanced) in [
            ("organized/unsorted/a_1.jpg", "enhanced/unsorted/a_1.jpg"),
            (
                "organized/Wedding/1978/1978-06_a.b_1.tif",
                "enhanced/Wedding/1978/1978-06_a.b_1.jpg",
            ),
            (
                "organized/1970s/1970s_a_1.png",
                "enhanced/1970s/1970s_a_1.jpg",
            ),
        ] {
            assert_eq!(enhanced_rel(organized), enhanced);
        }
    }

    #[test]
    fn a_jpeg_archive_keeps_its_scan_and_its_date_through_the_steps() {
        let root: PathBuf = std::env::temp_dir().join(format!("pa_jpeg_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup(&root).await;
            let june = PhotoDate::new(Some(1978), Some(6), Precision::Exact);
            db::update_image_meta(&state.db, 1, june, None, None)
                .await
                .unwrap();
            restore(&state, &["organize"], false).await;
            let img = db::get_image(&state.db, 1).await.unwrap().unwrap();
            let rel = img.organized_path.unwrap();
            assert_eq!(rel, "organized/1978/1978-06_SCAN_0001_1.jpg");
            assert_eq!(
                pixels(&state, &rel),
                crate::imaging::open_rgb(&state.source_dir().unwrap().join("SCAN_0001.jpg"))
                    .unwrap()
            );

            restore(&state, &["organize", "crop", "restore_color"], false).await;
            let abs = state.output_dir().join(&rel);
            assert_eq!(
                text(&abs, ::exif::Tag::DateTimeOriginal).as_deref(),
                Some("1978:06:01 00:00:00")
            );
            assert_eq!(
                text(&abs, ::exif::Tag::ImageDescription).as_deref(),
                Some("Source: SCAN_0001.jpg")
            );
            for seq in 0..=2 {
                assert_eq!(
                    snapshot_rel(&state, seq).await,
                    format!(".snapshots/1/{seq}.jpg")
                );
            }
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_photo_in_a_tiff_or_png_archive_works_like_any_other() {
        for format in [ArchiveFormat::Tiff, ArchiveFormat::Png] {
            let ext = format.ext();
            let root: PathBuf =
                std::env::temp_dir().join(format!("pa_lossless_{ext}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            tauri::async_runtime::block_on(async {
                let state = setup(&root).await;
                set_format(&state, format);
                let out = state.output_dir();
                let scan = state.source_dir().unwrap().join("SCAN_0001.jpg");
                let june = PhotoDate::new(Some(1978), Some(6), Precision::Exact);
                db::update_image_meta(&state.db, 1, june, None, None)
                    .await
                    .unwrap();

                restore(&state, &["organize"], false).await;
                let img = db::get_image(&state.db, 1).await.unwrap().unwrap();
                let rel = img.organized_path.unwrap();
                assert_eq!(rel, format!("organized/1978/1978-06_SCAN_0001_1.{ext}"));
                let filed = pixels(&state, &rel);
                assert_eq!(filed, crate::imaging::open_rgb(&scan).unwrap());
                assert_eq!(
                    snapshot_rel(&state, 0).await,
                    format!(".snapshots/1/0.{ext}")
                );

                restore(&state, &["organize", "crop", "restore_color"], false).await;
                let img = db::get_image(&state.db, 1).await.unwrap().unwrap();
                assert_eq!(img.organized_path.as_deref(), Some(rel.as_str()));
                assert_eq!(img.status, "restored");
                let tip = pixels(&state, &rel);
                assert!(tip.width() < 240 && tip.height() < 180);
                assert_eq!(
                    db::applied_steps(&state.db, 1).await.unwrap(),
                    ["crop", "restore_color"]
                );
                for seq in 0..=2 {
                    let snap = snapshot_rel(&state, seq).await;
                    assert_eq!(snap, format!(".snapshots/1/{seq}.{ext}"));
                    assert!(out.join(snap).exists());
                }

                // The date and the source are still in the file after two steps.
                let abs = out.join(&rel);
                assert_eq!(
                    text(&abs, ::exif::Tag::DateTimeOriginal).as_deref(),
                    Some("1978:06:01 00:00:00")
                );
                assert_eq!(
                    text(&abs, ::exif::Tag::ImageDescription).as_deref(),
                    Some("Source: SCAN_0001.jpg")
                );

                // Undo and redo give back exactly the pixels, since nothing was lossy.
                let (id, state_ref) = (1, &state);
                crate::commands::go_to_snapshot(state_ref, id, |_| 0)
                    .await
                    .unwrap();
                assert_eq!(pixels(&state, &rel), filed);
                assert_eq!(
                    text(&abs, ::exif::Tag::DateTimeOriginal).as_deref(),
                    Some("1978:06:01 00:00:00")
                );
                crate::commands::go_to_snapshot(state_ref, id, |_| 2)
                    .await
                    .unwrap();
                assert_eq!(pixels(&state, &rel), tip);

                // A crop by hand is one more state in the same format.
                let rect = CropRect {
                    x: 0.1,
                    y: 0.1,
                    w: 0.5,
                    h: 0.5,
                };
                let framed = crate::commands::crop_one(&state, 1, 0.0, rect)
                    .await
                    .unwrap();
                let by_hand = pixels(&state, &rel);
                assert!(by_hand.width() < tip.width() && by_hand.height() < tip.height());
                assert_eq!(
                    (framed.width, framed.height),
                    (Some(by_hand.width() as i64), Some(by_hand.height() as i64))
                );
                assert_eq!(
                    snapshot_rel(&state, 3).await,
                    format!(".snapshots/1/3.{ext}")
                );
                assert_eq!(
                    text(&abs, ::exif::Tag::ImageDescription).as_deref(),
                    Some("Source: SCAN_0001.jpg")
                );

                // Dating it again moves the file and keeps its format.
                let year = PhotoDate::new(Some(1979), None, Precision::Exact);
                db::update_image_meta(&state.db, 1, year, None, None)
                    .await
                    .unwrap();
                let img = db::get_image(&state.db, 1).await.unwrap().unwrap();
                let moved = refile(&state, &img, false).await.unwrap().unwrap();
                assert_eq!(moved, format!("organized/1979/1979_SCAN_0001_1.{ext}"));
                assert!(!out.join(&rel).exists());
                assert_eq!(pixels(&state, &moved), by_hand);
                assert_eq!(
                    text(&out.join(&moved), ::exif::Tag::DateTimeOriginal).as_deref(),
                    Some("1979:01:01 00:00:00")
                );

                // The grid, the large view and the duplicate finder read it.
                let abs = out.join(&moved);
                let shown = crate::imaging::displayable(&abs).unwrap();
                match format {
                    ArchiveFormat::Png => assert_eq!(shown, std::fs::read(&abs).unwrap()),
                    _ => assert_eq!(shown[..2], [0xFF, 0xD8], "a TIFF is shown as a JPEG"),
                }
                let dest = root.join("thumb.jpg");
                assert!(!crate::thumbnails::ensure_thumbnail(&abs, &dest, 64)
                    .unwrap()
                    .is_empty());
                let (a, b) = (
                    crate::hash::phash(&abs).unwrap(),
                    crate::hash::phash(&out.join(&moved)).unwrap(),
                );
                assert_eq!(a, b);
                state.db.close().await;
            });
            std::fs::remove_dir_all(&root).unwrap();
        }
    }

    #[test]
    fn converting_the_archive_keeps_every_step_to_go_back_to() {
        let root: PathBuf = std::env::temp_dir().join(format!("pa_convert_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup(&root).await;
            let out = state.output_dir();
            let get = || async { db::get_image(&state.db, 1).await.unwrap().unwrap() };
            let june = PhotoDate::new(Some(1978), Some(6), Precision::Exact);
            db::update_image_meta(&state.db, 1, june, None, None)
                .await
                .unwrap();
            restore(&state, &["organize", "crop", "restore_color"], false).await;
            let jpeg = get().await.organized_path.unwrap();
            assert_eq!(jpeg, "organized/1978/1978-06_SCAN_0001_1.jpg");
            let tip = pixels(&state, &jpeg);
            let base = pixels(&state, &snapshot_rel(&state, 0).await);

            // Nothing is converted until it is asked for.
            set_format(&state, ArchiveFormat::Tiff);
            assert_eq!(get().await.organized_path.as_deref(), Some(jpeg.as_str()));
            let filed = db::filed_photos(&state.db).await.unwrap();
            assert_eq!(filed, [(1, jpeg.clone())]);

            restore(&state, &[CONVERT], false).await;
            let img = get().await;
            let tiff = "organized/1978/1978-06_SCAN_0001_1.tif";
            assert_eq!(img.organized_path.as_deref(), Some(tiff));
            assert!(!out.join(&jpeg).exists());
            assert_eq!(pixels(&state, tiff), tip);
            assert_eq!(
                text(&out.join(tiff), ::exif::Tag::DateTimeOriginal).as_deref(),
                Some("1978:06:01 00:00:00")
            );
            assert_eq!(
                (img.status.as_str(), img.width, img.height),
                (
                    "restored",
                    Some(tip.width() as i64),
                    Some(tip.height() as i64)
                )
            );
            assert_eq!(
                db::applied_steps(&state.db, 1).await.unwrap(),
                ["crop", "restore_color"]
            );
            assert_eq!(snapshot_rel(&state, 0).await, ".snapshots/1/0.jpg");
            assert_eq!(snapshot_rel(&state, 2).await, ".snapshots/1/2.jpg");

            // Going back reaches the old states, written in the new format.
            crate::commands::go_to_snapshot(&state, 1, |_| 0)
                .await
                .unwrap();
            assert_eq!(pixels(&state, tiff), base);
            crate::commands::go_to_snapshot(&state, 1, |_| 2)
                .await
                .unwrap();
            assert_eq!(pixels(&state, tiff), tip);

            // Work done afterwards is saved in the new format, next to the old states.
            crate::commands::go_to_snapshot(&state, 1, |_| 1)
                .await
                .unwrap();
            restore(&state, &["organize", "remove_dust"], false).await;
            assert_eq!(snapshot_rel(&state, 2).await, ".snapshots/1/2.tif");
            assert_eq!(snapshot_rel(&state, 1).await, ".snapshots/1/1.jpg");

            // A photo that is in the format already is left alone, and a date
            // change moves it without changing its format.
            let year = PhotoDate::new(Some(1979), None, Precision::Exact);
            db::update_image_meta(&state.db, 1, year, None, None)
                .await
                .unwrap();
            assert_eq!(
                refile(&state, &get().await, false)
                    .await
                    .unwrap()
                    .as_deref(),
                Some("organized/1979/1979_SCAN_0001_1.tif")
            );
            assert!(!convert(&state, &get().await, ArchiveFormat::Tiff)
                .await
                .unwrap());

            // And back again, to a JPEG.
            let before = pixels(&state, &get().await.organized_path.unwrap());
            set_format(&state, ArchiveFormat::Jpeg);
            restore(&state, &[CONVERT], false).await;
            let back = get().await.organized_path.unwrap();
            assert_eq!(back, "organized/1979/1979_SCAN_0001_1.jpg");
            assert!(!out.join("organized/1979/1979_SCAN_0001_1.tif").exists());
            let after = pixels(&state, &back);
            assert_eq!(after.dimensions(), before.dimensions());
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_photo_that_cannot_be_converted_stays_as_it_was() {
        let root: PathBuf =
            std::env::temp_dir().join(format!("pa_convert_bad_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup(&root).await;
            restore(&state, &["organize"], false).await;
            let rel = db::get_image(&state.db, 1)
                .await
                .unwrap()
                .unwrap()
                .organized_path
                .unwrap();
            let abs = state.output_dir().join(&rel);
            std::fs::write(&abs, b"not a picture").unwrap();

            set_format(&state, ArchiveFormat::Png);
            restore(&state, &[CONVERT], false).await;
            let img = db::get_image(&state.db, 1).await.unwrap().unwrap();
            assert_eq!(img.status, "failed");
            assert_eq!(img.organized_path.as_deref(), Some(rel.as_str()));
            assert_eq!(std::fs::read(&abs).unwrap(), b"not a picture");
            assert!(!abs.with_extension("png").exists());
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn inverting_comes_first_among_the_steps_that_look_at_the_picture() {
        let at = |step: &str| STEP_ORDER.iter().position(|s| *s == step).unwrap();
        assert!(at("orient") < at(INVERT_NEGATIVE));
        for after in [
            "crop",
            "auto_orient",
            "deskew",
            "restore_color",
            "remove_dust",
            "remove_lines",
            COLORIZE,
            "restore_faces",
            "enhance",
        ] {
            assert!(at(INVERT_NEGATIVE) < at(after), "{after}");
        }
        // It is not a model: a batch of it runs on every core.
        assert_eq!(
            worker_count(&[INVERT_NEGATIVE.to_string()]),
            worker_count(&["crop".to_string()])
        );
    }

    #[test]
    fn a_negative_is_inverted_once_and_starting_over_brings_the_scan_back() {
        use crate::negative::testing::*;
        let root: PathBuf =
            std::env::temp_dir().join(format!("pa_negative_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let positive = photo("after-1.webp");
            let s = scan(&positive, &C41, Around::Holder, true);
            let state = setup_with(&root, 1, &s.img).await;
            let get = || async { db::get_image(&state.db, 1).await.unwrap().unwrap() };

            restore(&state, &["organize"], false).await;
            let scanned = pixels(&state, &get().await.organized_path.unwrap());

            restore(&state, &["organize", INVERT_NEGATIVE], false).await;
            let img = get().await;
            assert_eq!(img.status, "restored");
            assert_eq!(
                db::applied_steps(&state.db, 1).await.unwrap(),
                [INVERT_NEGATIVE]
            );
            let out = pixels(&state, &img.organized_path.clone().unwrap());
            assert_eq!(out.dimensions(), scanned.dimensions());
            // The frame is the photo again, and the film around it is black.
            let d = compare(&frame_of(&out, &s), &positive);
            assert!(
                d.bytes < 14.0 && d.delta_e < 7.0,
                "{} bytes, {} ΔE",
                d.bytes,
                d.delta_e
            );
            assert!(brightest(&out, (0, 0, s.film.0, s.img.height())) < 16);

            // The same recipe again changes nothing and stores nothing.
            restore(&state, &["organize", INVERT_NEGATIVE], false).await;
            assert_eq!(
                db::applied_steps(&state.db, 1).await.unwrap(),
                [INVERT_NEGATIVE]
            );
            assert_eq!(db::list_snapshots(&state.db, 1).await.unwrap().len(), 1);
            assert_eq!(pixels(&state, &get().await.organized_path.unwrap()), out);

            // Undo gives the scan back, and so does starting over.
            let rel = get().await.organized_path.unwrap();
            crate::commands::go_to_snapshot(&state, 1, |pos| pos - 1)
                .await
                .unwrap();
            assert_eq!(pixels(&state, &rel), scanned);
            restore(&state, &["organize", INVERT_NEGATIVE], false).await;
            restore(&state, &["organize"], true).await;
            assert!(db::applied_steps(&state.db, 1).await.unwrap().is_empty());
            assert_eq!(
                pixels(&state, &get().await.organized_path.unwrap()),
                scanned
            );
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_recipe_with_inverting_cuts_a_negative_down_to_its_frame() {
        use crate::negative::testing::*;
        let root: PathBuf =
            std::env::temp_dir().join(format!("pa_negative_crop_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let positive = photo("after-2.webp");
            let s = scan(&positive, &C41, Around::Holder, true);
            let state = setup_with(&root, 1, &s.img).await;

            // Ticked together with a recipe, as on a batch selection.
            let steps = ["organize", INVERT_NEGATIVE, "crop", "restore_color"];
            restore(&state, &steps, false).await;
            assert_eq!(
                db::applied_steps(&state.db, 1).await.unwrap(),
                [INVERT_NEGATIVE, "crop", "restore_color"]
            );
            let img = db::get_image(&state.db, 1).await.unwrap().unwrap();
            let out = pixels(&state, &img.organized_path.unwrap());
            // The holder and the rebate are gone; the picture is what is left.
            let (fw, fh) = (s.frame.2, s.frame.3);
            let (w, h) = out.dimensions();
            assert!(
                (fw - 24..=fw).contains(&w) && (fh - 24..=fh).contains(&h),
                "{w}x{h} of {fw}x{fh}"
            );
            let dark = |x: u32, y: u32| out.get_pixel(x, y).0.iter().all(|&v| v < 24);
            let rim = (0..w).filter(|&x| dark(x, 0) || dark(x, h - 1)).count()
                + (0..h).filter(|&y| dark(0, y) || dark(w - 1, y)).count();
            assert!(rim < (w + h) as usize / 10, "{rim} dark pixels on the edge");
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }
}
