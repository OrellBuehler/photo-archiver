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

/// A batch with this step looks for the faces on the photos instead of
/// restoring them; nothing about the photos changes.
pub const FIND_FACES: &str = "find_faces";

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
    db::forget_review(&state.db, img.id).await?;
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
            let regions = crate::faces::regions_of(&state.db, img.id)
                .await
                .ok()
                .flatten();
            let (path, source, date, caption, people, place) = (
                output_dir.join(&old),
                img.source_path.clone(),
                img.date(),
                img.caption.clone(),
                img.people.clone(),
                img.place(),
            );
            tauri::async_runtime::spawn_blocking(move || {
                crate::exif::write_provenance_with(
                    &path,
                    &source,
                    date,
                    caption.as_deref(),
                    &people,
                    place.as_ref(),
                    regions.as_ref(),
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
    let regions = crate::faces::regions_of(&state.db, img.id)
        .await
        .ok()
        .flatten();
    crate::exif::write_provenance_with(
        &output_dir.join(&new),
        &img.source_path,
        img.date(),
        img.caption.as_deref(),
        &img.people,
        img.place().as_ref(),
        regions.as_ref(),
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
    // The faces were found on the copy that is gone.
    crate::faces::forget_photo(&mut *state.db.acquire().await?, img.id).await?;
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
    let regions = crate::faces::regions_of(&state.db, img_id)
        .await
        .ok()
        .flatten();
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
            // A step that moves the picture takes the faces from where they were.
            let regions = if crate::faces::keeps_faces(step) {
                crate::faces::regions_of(&state.db, img_id)
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            let did = tauri::async_runtime::spawn_blocking(move || {
                let did = run_step_blocking(&step_owned, &abs, &md, !ask.alone)?;
                // Writing the pixels again drops what was in the file's EXIF.
                if did {
                    crate::exif::write_provenance_with(
                        &abs,
                        &source,
                        date,
                        caption.as_deref(),
                        &people,
                        place.as_ref(),
                        regions.as_ref(),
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
    let mut retag =
        current.caption != caption || current.people != people || current.place() != place;
    // A face named meanwhile is not in the file either.
    if !retag && regions.is_some() {
        retag = crate::faces::regions_of(&state.db, img_id)
            .await
            .ok()
            .flatten()
            != regions;
    }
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
    let regions = crate::faces::regions_of(&state.db, img.id)
        .await
        .ok()
        .flatten();
    let (w, h) = tauri::async_runtime::spawn_blocking(move || {
        let pixels = imaging::open_oriented_photo(&read, imaging::keeps_depth(format))?;
        if let Err(e) = imaging::save_photo(&pixels, &written) {
            let _ = std::fs::remove_file(&written);
            return Err(e);
        }
        crate::exif::write_provenance_with(
            &written,
            &source,
            date,
            caption.as_deref(),
            &people,
            place.as_ref(),
            regions.as_ref(),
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

/// One photo of a face search. A photo that cannot be read is reported as a
/// failure of the task only: nothing about the photo itself has gone wrong.
async fn find_faces_in(
    state: &AppState,
    task_id: i64,
    img_id: i64,
    channel: &Channel<ProgressEvent>,
) -> Result<()> {
    let _ = channel.send(ProgressEvent::StepStarted {
        task_id,
        image_id: img_id,
        step: FIND_FACES.to_string(),
    });
    crate::faces::scan_photo(state, img_id).await?;
    let _ = channel.send(ProgressEvent::StepCompleted {
        task_id,
        image_id: img_id,
        step: FIND_FACES.to_string(),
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
pub(crate) fn worker_count(steps: &[String]) -> usize {
    // Splitting holds whole scans in memory, a few at a time.
    if steps
        .iter()
        .any(|s| ML_STEPS.contains(&s.as_str()) || s == SPLIT || s == FIND_FACES)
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
    let finding = steps.iter().any(|s| s == FIND_FACES);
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
                } else if finding {
                    find_faces_in(state, task_id, img_id, channel).await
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
                        if !finding {
                            db::set_image_failed(&state.db, img_id, &msg).await?;
                            let _ = std::fs::remove_file(
                                state.thumbnails_dir().join(format!("{img_id}.jpg")),
                            );
                        }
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

    #[test]
    fn good_photos_lose_their_undo_copies() {
        use crate::models::Review;

        let root: PathBuf = std::env::temp_dir().join(format!("pa_good_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup_n(&root, 6).await;
            let out = state.output_dir();
            let ids: Vec<i64> = (1..=6).collect();
            let steps = ["organize", "crop", "restore_color"].map(String::from);
            let task = db::create_task(&state.db, "[]", 6).await.unwrap();
            db::add_task_items(&state.db, task, &ids).await.unwrap();
            let channel = Channel::new(|_| Ok(()));
            run(&state, task, ids, steps.to_vec(), false, &channel)
                .await
                .unwrap();
            state.finish();

            let filed = |id: i64| {
                let (db, out) = (state.db.clone(), out.clone());
                async move {
                    let img = db::get_image(&db, id).await.unwrap().unwrap();
                    out.join(img.organized_path.unwrap())
                }
            };
            let stored = |id: i64| {
                std::fs::read_dir(out.join(format!(".snapshots/{id}"))).map_or(0, |d| d.count())
            };
            // 1 is good, 2 is to be done again, 3 is not checked yet, 4 to 6 are
            // good, but the copy of 4 is cut short, that of 5 is gone and 6 is
            // being worked on.
            db::set_review(&state.db, &[1, 4, 5, 6], Some(Review::Good))
                .await
                .unwrap();
            db::set_review(&state.db, &[2], Some(Review::Redo))
                .await
                .unwrap();
            let half = std::fs::read(filed(4).await).unwrap();
            std::fs::write(filed(4).await, &half[..half.len() / 2]).unwrap();
            std::fs::remove_file(filed(5).await).unwrap();
            state.set_busy(&[6]);
            let before = std::fs::read(filed(1).await).unwrap();
            let size: u64 = (0..3)
                .map(|n| {
                    let snap = out.join(format!(".snapshots/1/{n}.jpg"));
                    std::fs::metadata(snap).unwrap().len()
                })
                .sum();

            let freed = snapshots::clear_good(&state).await.unwrap();
            assert_eq!((freed.photos, freed.bytes), (1, size));
            assert_eq!([1, 2, 3, 4, 5, 6].map(stored), [0, 3, 3, 3, 3, 3]);
            assert!(!out.join(".snapshots/1").exists());

            // The photo is as it was, with its steps, and is not cleaned up twice.
            assert_eq!(std::fs::read(filed(1).await).unwrap(), before);
            let img = db::get_image(&state.db, 1).await.unwrap().unwrap();
            assert_eq!(img.status, "restored");
            assert_eq!(
                db::applied_steps(&state.db, 1).await.unwrap(),
                ["crop", "restore_color"]
            );
            assert_eq!(
                snapshots::clear_good(&state).await.unwrap(),
                Default::default()
            );

            // Once its batch is done, 6 is cleaned up too.
            state.finish();
            assert_eq!(snapshots::clear_good(&state).await.unwrap().photos, 1);
            assert_eq!(stored(6), 0);

            // A later step takes the mark off, and can be undone.
            restore(&state, &["remove_dust"], false).await;
            assert_ne!(stored(1), 0);
            assert_eq!(snapshots::clear_good(&state).await.unwrap().photos, 0);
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
    fn a_review_mark_holds_until_the_picture_changes() {
        use crate::models::Review;
        let root: PathBuf = std::env::temp_dir().join(format!("pa_review_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup_n(&root, 2).await;
            let get = || async { db::get_image(&state.db, 1).await.unwrap().unwrap() };
            let review = || async { get().await.review };
            let mark = |r| db::set_review(&state.db, &[1], r);
            let listed = |what: &str| {
                let f = ImageFilters {
                    review: Some(what.into()),
                    ..Default::default()
                };
                let db = &state.db;
                async move { db::list_image_ids(db, &f).await.unwrap() }
            };
            let counts = || async {
                let stats = db::image_stats(&state.db, &ImageFilters::default())
                    .await
                    .unwrap();
                let of = |v: &str| {
                    let found = stats.reviews.iter().find(|r| r.value == v);
                    found.map_or(0, |r| r.count)
                };
                (of("todo"), of("good"), of("redo"))
            };

            // An untouched scan is no result yet.
            assert_eq!(mark(Some(Review::Good)).await.unwrap(), 0);
            assert_eq!((review().await, counts().await), (None, (0, 0, 0)));

            restore(&state, &["organize", "crop"], false).await;
            assert_eq!(listed("todo").await, [1]);
            assert_eq!(counts().await, (1, 0, 0));
            assert_eq!(mark(Some(Review::Good)).await.unwrap(), 1);
            assert_eq!(review().await.as_deref(), Some("good"));
            assert_eq!(listed("good").await, [1]);
            assert!(listed("todo").await.is_empty());
            assert_eq!(counts().await, (0, 1, 0));

            // Nothing about the picture changes: a recipe it has already, a photo
            // passed over as being in colour, its details, its format, its history.
            restore(&state, &["organize", "crop"], false).await;
            let filed = state.output_dir().join(get().await.organized_path.unwrap());
            snapshots::record(&state, 1, COLORIZE_SKIPPED, &filed)
                .await
                .unwrap();
            let caption = Some("Am See".to_string());
            crate::commands::describe(
                &state,
                &[1],
                Some(1978),
                None,
                Precision::Exact,
                None,
                caption,
            )
            .await
            .unwrap();
            crate::commands::file_in(&state, &[1], Some("Ferien".into()))
                .await
                .unwrap();
            convert(&state, &get().await, ArchiveFormat::Png)
                .await
                .unwrap();
            snapshots::clear(&state, 1).await.unwrap();
            assert_eq!(review().await.as_deref(), Some("good"));

            // Every change of the picture is a new result to check.
            crate::commands::rotate_one(&state, 1, true).await.unwrap();
            assert_eq!(review().await, None, "turned");
            assert_eq!(counts().await, (1, 0, 0));
            mark(Some(Review::Redo)).await.unwrap();
            assert_eq!(counts().await, (0, 0, 1));
            crate::commands::go_to_snapshot(&state, 1, |pos| pos - 1)
                .await
                .unwrap();
            assert_eq!(review().await, None, "undone");
            mark(Some(Review::Good)).await.unwrap();
            crate::commands::go_to_snapshot(&state, 1, |pos| pos + 1)
                .await
                .unwrap();
            assert_eq!(review().await, None, "redone");
            mark(Some(Review::Redo)).await.unwrap();
            restore(&state, &["organize", "restore_color"], false).await;
            assert_eq!(review().await, None, "restored further");
            mark(Some(Review::Good)).await.unwrap();
            db::set_image_enhanced(&state.db, 1, "enhanced/a.jpg")
                .await
                .unwrap();
            assert_eq!(review().await, None, "upscaled");

            // A mark can be taken off, and a photo that failed is not one to check.
            mark(Some(Review::Good)).await.unwrap();
            mark(None).await.unwrap();
            assert_eq!(counts().await, (1, 0, 0));
            db::set_image_failed(&state.db, 1, "boom").await.unwrap();
            assert_eq!(counts().await, (0, 0, 0));

            db::refresh_status(&state.db, 1).await.unwrap();
            mark(Some(Review::Good)).await.unwrap();
            reset_image(&state, &get().await).await.unwrap();
            assert_eq!((review().await, counts().await), (None, (0, 0, 0)));

            // Only the photos asked for, and none for an empty list.
            let only = |ids: &[i64]| ImageFilters {
                ids: Some(ids.to_vec()),
                ..Default::default()
            };
            for (ask, found) in [(&[2, 99][..], &[2][..]), (&[], &[])] {
                assert_eq!(
                    db::list_image_ids(&state.db, &only(ask)).await.unwrap(),
                    found
                );
            }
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
    fn mirroring_is_one_step_that_can_be_undone_and_restores_nothing() {
        let root: PathBuf = std::env::temp_dir().join(format!("pa_mirror_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup(&root).await;
            set_format(&state, ArchiveFormat::Png);
            let get = || async { db::get_image(&state.db, 1).await.unwrap().unwrap() };
            restore(&state, &["organize"], false).await;
            let rel = get().await.organized_path.unwrap();
            let before = pixels(&state, &rel);

            crate::commands::mirror_one(&state, 1).await.unwrap();
            let flipped = image::imageops::flip_horizontal(&before);
            assert_eq!(pixels(&state, &rel), flipped);
            assert_ne!(flipped, before);
            assert_eq!(db::applied_steps(&state.db, 1).await.unwrap(), ["mirror"]);
            assert_eq!(get().await.status, "organized");

            // The queries that run at every start agree.
            state.db.close().await;
            let state = AppState {
                db: db::init_pool(&state.data_dir).await.unwrap(),
                ..state
            };
            let img = db::get_image(&state.db, 1).await.unwrap().unwrap();
            assert_eq!(img.status, "organized");

            crate::commands::go_to_snapshot(&state, 1, |pos| pos - 1)
                .await
                .unwrap();
            assert_eq!(pixels(&state, &rel), before);
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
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
    fn a_face_search_that_fails_leaves_the_photo_as_it_was() {
        let root: PathBuf = std::env::temp_dir().join(format!("pa_faces_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup(&root).await;
            restore(&state, &["organize"], false).await;
            // A model file that is not one: loading it fails, with no download.
            std::fs::create_dir_all(state.models_dir()).unwrap();
            std::fs::write(state.models_dir().join("scrfd.onnx"), b"not a model").unwrap();
            let task = db::create_task(&state.db, "[]", 1).await.unwrap();
            let channel = Channel::new(|_| Ok(()));
            run(
                &state,
                task,
                vec![1],
                vec![FIND_FACES.into()],
                false,
                &channel,
            )
            .await
            .unwrap();
            state.finish();
            let t = db::get_task(&state.db, task).await.unwrap().unwrap();
            assert_eq!((t.completed_images, t.failed_images), (0, 1));
            // The task failed for the photo; the photo itself is as good as before.
            let photo = db::get_image(&state.db, 1).await.unwrap().unwrap();
            assert_eq!(photo.status, "organized");
            assert!(photo.error.is_none());
            assert_eq!(
                crate::faces::todo(&state.db, None).await.unwrap().new,
                vec![1]
            );
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    async fn find_faces_of_photo(state: &AppState) -> crate::models::TaskRecord {
        let task = db::create_task(&state.db, "[]", 1).await.unwrap();
        let channel = Channel::new(|_| Ok(()));
        run(
            state,
            task,
            vec![1],
            vec![FIND_FACES.into()],
            false,
            &channel,
        )
        .await
        .unwrap();
        state.finish();
        db::get_task(&state.db, task).await.unwrap().unwrap()
    }

    /// Three filed photos whose faces were looked at: the same person on each of
    /// them, and a face that nobody is like on the third.
    async fn three_photos_with_faces(state: &AppState) {
        let task = db::create_task(&state.db, "[]", 3).await.unwrap();
        let channel = Channel::new(|_| Ok(()));
        run(
            state,
            task,
            vec![1, 2, 3],
            vec!["organize".into()],
            false,
            &channel,
        )
        .await
        .unwrap();
        state.finish();
        let face = |x: f32, embedding: [f32; 4]| crate::faces::NewFace {
            x,
            y: 0.2,
            w: 0.2,
            h: 0.3,
            score: 0.9,
            usable: true,
            embedding: embedding.to_vec(),
            crop: None,
        };
        for (id, faces) in [
            (1, vec![face(0.1, [1.0, 0.0, 0.0, 0.0])]),
            (2, vec![face(0.1, [0.97, 0.24, 0.0, 0.0])]),
            (
                3,
                vec![
                    face(0.1, [0.97, 0.0, 0.24, 0.0]),
                    face(0.6, [0.0, 0.0, 0.0, 1.0]),
                ],
            ),
        ] {
            let token = crate::faces::token_of(&state.db, id).await.unwrap();
            crate::faces::store(&state.db, id, &token, (240, 180), &faces)
                .await
                .unwrap();
        }
    }

    async fn name_the_first_group(
        state: &AppState,
        name: &str,
    ) -> (crate::models::TaskRecord, Vec<(i64, i64)>) {
        let groups = crate::grouping::build(&state.db, false).await.unwrap();
        let work = crate::grouping::naming_work(&state.db, &groups[0].faces)
            .await
            .unwrap();
        let task = db::create_task(&state.db, "[\"name_faces\"]", work.len() as i64)
            .await
            .unwrap();
        let channel = Channel::new(|_| Ok(()));
        crate::grouping::name_faces(state, task, name, &work, &channel)
            .await
            .unwrap();
        state.finish();
        (db::get_task(&state.db, task).await.unwrap().unwrap(), work)
    }

    #[test]
    fn face_regions_follow_the_faces_into_the_filed_copy_in_every_format() {
        use crate::exif::read_face_regions;
        for format in [ArchiveFormat::Jpeg, ArchiveFormat::Tiff, ArchiveFormat::Png] {
            let ext = format.ext();
            let root: PathBuf =
                std::env::temp_dir().join(format!("pa_regions_{ext}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            tauri::async_runtime::block_on(async {
                let state = setup(&root).await;
                set_format(&state, format);
                let out = state.output_dir();
                let get = || async { db::get_image(&state.db, 1).await.unwrap().unwrap() };
                let june = PhotoDate::new(Some(1978), Some(6), Precision::Exact);
                db::update_image_meta(&state.db, 1, june, None, None)
                    .await
                    .unwrap();
                restore(&state, &["organize"], false).await;
                let mut rel = get().await.organized_path.unwrap();
                // Which names and where, left to right, as the file says.
                let said = |rel: &str| {
                    read_face_regions(&out.join(rel)).map(|r| {
                        assert_eq!((r.width, r.height), (240, 180));
                        r.faces
                            .iter()
                            .map(|f| (f.name.clone(), (f.x * 100.0).round() as i32))
                            .collect::<Vec<_>>()
                    })
                };
                let tagged = |rel: &str| keywords(&out.join(rel));
                let mark = |p: &str, x: i32| (p.to_string(), x);

                let face = |x: f32, e: [f32; 4]| crate::faces::NewFace {
                    x,
                    y: 0.2,
                    w: 0.2,
                    h: 0.3,
                    score: 0.9,
                    usable: true,
                    embedding: e.to_vec(),
                    crop: None,
                };
                let token = crate::faces::token_of(&state.db, 1).await.unwrap();
                crate::faces::store(
                    &state.db,
                    1,
                    &token,
                    (240, 180),
                    &[
                        face(0.1, [1.0, 0.0, 0.0, 0.0]),
                        face(0.6, [0.0, 1.0, 0.0, 0.0]),
                    ],
                )
                .await
                .unwrap();
                let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM faces ORDER BY x")
                    .fetch_all(&state.db)
                    .await
                    .unwrap();
                assert_eq!(said(&rel), None);

                // Naming a face puts its region into the file.
                crate::people::set(&state.db, 1, &["Anna".to_string(), "Hans".to_string()])
                    .await
                    .unwrap();
                crate::faces::link(&state.db, 1, ids[0], "anna")
                    .await
                    .unwrap();
                crate::commands::retag_ids(&state, &[1]).await.unwrap();
                assert_eq!(said(&rel), Some(vec![mark("Anna", 10)]));
                assert_eq!(tagged(&rel).as_deref(), Some("Anna;Hans"));
                crate::faces::link(&state.db, 1, ids[1], "hans")
                    .await
                    .unwrap();
                crate::commands::retag_ids(&state, &[1]).await.unwrap();
                assert_eq!(said(&rel), Some(vec![mark("Anna", 10), mark("Hans", 60)]));

                // Taking a name off a face takes the region out, not the person.
                crate::faces::unlink(&state.db, 1, ids[0]).await.unwrap();
                crate::commands::retag_ids(&state, &[1]).await.unwrap();
                assert_eq!(said(&rel), Some(vec![mark("Hans", 60)]));
                assert_eq!(tagged(&rel).as_deref(), Some("Anna;Hans"));
                crate::faces::link(&state.db, 1, ids[0], "anna")
                    .await
                    .unwrap();
                crate::commands::retag_ids(&state, &[1]).await.unwrap();

                // A step that moves nothing keeps the regions; one that moves the
                // picture takes them out, and the faces are no longer given.
                restore(&state, &["restore_color"], false).await;
                assert_eq!(said(&rel), Some(vec![mark("Anna", 10), mark("Hans", 60)]));
                assert!(crate::faces::regions_of(&state.db, 1)
                    .await
                    .unwrap()
                    .is_some());
                let hand = CropRect {
                    x: 0.0,
                    y: 0.0,
                    w: 0.5,
                    h: 1.0,
                };
                crate::commands::crop_one(&state, 1, 0.0, hand)
                    .await
                    .unwrap();
                assert_eq!(said(&rel), None);
                assert!(crate::faces::regions_of(&state.db, 1)
                    .await
                    .unwrap()
                    .is_none());
                assert_eq!(tagged(&rel).as_deref(), Some("Anna;Hans"));
                // Names changed on the cropped photo bring no region back.
                crate::commands::retag_ids(&state, &[1]).await.unwrap();
                assert_eq!(said(&rel), None);
                // Undone, the picture and its faces are where they were, redone not.
                crate::commands::go_to_snapshot(&state, 1, |pos| pos - 1)
                    .await
                    .unwrap();
                assert_eq!(said(&rel), Some(vec![mark("Anna", 10), mark("Hans", 60)]));
                crate::commands::go_to_snapshot(&state, 1, |pos| pos + 1)
                    .await
                    .unwrap();
                assert_eq!(said(&rel), None);
                crate::commands::go_to_snapshot(&state, 1, |_| 0)
                    .await
                    .unwrap();
                assert_eq!(said(&rel), Some(vec![mark("Anna", 10), mark("Hans", 60)]));

                // Turned, they are not where they were either, and undone they are.
                crate::commands::rotate_one(&state, 1, true).await.unwrap();
                assert_eq!(said(&rel), None);
                assert!(crate::faces::regions_of(&state.db, 1)
                    .await
                    .unwrap()
                    .is_none());
                crate::commands::go_to_snapshot(&state, 1, |_| 0)
                    .await
                    .unwrap();
                assert_eq!(said(&rel), Some(vec![mark("Anna", 10), mark("Hans", 60)]));

                // A new date moves the file, and the regions go along.
                db::update_image_meta(
                    &state.db,
                    1,
                    PhotoDate::new(Some(1980), None, Precision::Circa),
                    None,
                    None,
                )
                .await
                .unwrap();
                rel = refile(&state, &get().await, false).await.unwrap().unwrap();
                assert!(rel.contains("1980"));
                assert_eq!(said(&rel), Some(vec![mark("Anna", 10), mark("Hans", 60)]));

                // Renaming a person is the new spelling in the region.
                crate::people::rename(&state.db, "anna", "Anni", false)
                    .await
                    .unwrap();
                refile(&state, &get().await, true).await.unwrap();
                assert_eq!(said(&rel), Some(vec![mark("Anni", 10), mark("Hans", 60)]));

                // Another archive format keeps them.
                let other = if format == ArchiveFormat::Png {
                    ArchiveFormat::Tiff
                } else {
                    ArchiveFormat::Png
                };
                assert!(convert(&state, &get().await, other).await.unwrap());
                rel = get().await.organized_path.unwrap();
                assert!(rel.ends_with(other.ext()));
                assert_eq!(said(&rel), Some(vec![mark("Anni", 10), mark("Hans", 60)]));

                // Taking a person off the photo takes their region with them.
                crate::people::set(&state.db, 1, &["Hans".to_string()])
                    .await
                    .unwrap();
                refile(&state, &get().await, true).await.unwrap();
                assert_eq!(said(&rel), Some(vec![mark("Hans", 60)]));
                assert_eq!(tagged(&rel).as_deref(), Some("Hans"));

                // Starting over from the scan files it again, with no faces and so no
                // regions, and the names it had.
                restore(&state, &["organize"], true).await;
                rel = get().await.organized_path.unwrap();
                assert_eq!(said(&rel), None);
                assert_eq!(tagged(&rel).as_deref(), Some("Hans"));
                let faces_left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM faces")
                    .fetch_one(&state.db)
                    .await
                    .unwrap();
                assert_eq!(faces_left, 0);

                // Forgetting every face takes the regions out of the files, and leaves
                // the names.
                let token = crate::faces::token_of(&state.db, 1).await.unwrap();
                crate::faces::store(
                    &state.db,
                    1,
                    &token,
                    (240, 180),
                    &[face(0.6, [0.0, 1.0, 0.0, 0.0])],
                )
                .await
                .unwrap();
                let id: i64 = sqlx::query_scalar("SELECT id FROM faces")
                    .fetch_one(&state.db)
                    .await
                    .unwrap();
                crate::faces::link(&state.db, 1, id, "hans").await.unwrap();
                crate::commands::retag_ids(&state, &[1]).await.unwrap();
                assert_eq!(said(&rel), Some(vec![mark("Hans", 60)]));
                let named = crate::faces::named_photos(&state.db).await.unwrap();
                assert_eq!(named, [1]);
                crate::faces::forget_all(&state.db).await.unwrap();
                crate::commands::retag_ids(&state, &named).await.unwrap();
                assert_eq!(said(&rel), None);
                assert_eq!(tagged(&rel).as_deref(), Some("Hans"));
                state.db.close().await;
            });
            std::fs::remove_dir_all(&root).unwrap();
        }
    }

    #[test]
    fn a_place_and_named_faces_are_in_one_file_and_each_survives_the_other_changing() {
        use crate::exif::read_face_regions;
        use crate::places::Place;
        for format in [ArchiveFormat::Jpeg, ArchiveFormat::Tiff, ArchiveFormat::Png] {
            let ext = format.ext();
            let root: PathBuf =
                std::env::temp_dir().join(format!("pa_placefaces_{ext}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            tauri::async_runtime::block_on(async {
                use crate::negative::testing::*;
                let positive = photo("after-1.webp");
                let negative = scan(&positive, &C41, Around::Holder, true);
                let state = setup_with(&root, 1, &negative.img).await;
                set_format(&state, format);
                let out = state.output_dir();
                let get = || async { db::get_image(&state.db, 1).await.unwrap().unwrap() };
                let june = PhotoDate::new(Some(1978), Some(6), Precision::Exact);
                db::update_image_meta(&state.db, 1, june, None, None)
                    .await
                    .unwrap();
                restore(&state, &["organize"], false).await;
                let rel = get().await.organized_path.unwrap();
                let file = out.join(&rel);
                let size = pixels(&state, &rel).dimensions();
                let faces_in = || read_face_regions(&file).map(|r| r.faces.len());
                let here = |lat: f64, lon: f64| near_gps(&file, lat, lon);

                let face = |x: f32, e: [f32; 4]| crate::faces::NewFace {
                    x,
                    y: 0.2,
                    w: 0.2,
                    h: 0.3,
                    score: 0.9,
                    usable: true,
                    embedding: e.to_vec(),
                    crop: None,
                };
                let token = crate::faces::token_of(&state.db, 1).await.unwrap();
                crate::faces::store(
                    &state.db,
                    1,
                    &token,
                    size,
                    &[
                        face(0.1, [1.0, 0.0, 0.0, 0.0]),
                        face(0.6, [0.0, 1.0, 0.0, 0.0]),
                    ],
                )
                .await
                .unwrap();
                let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM faces ORDER BY x")
                    .fetch_all(&state.db)
                    .await
                    .unwrap();
                crate::people::set(&state.db, 1, &["Anna".to_string(), "Hans".to_string()])
                    .await
                    .unwrap();
                for (id, who) in ids.iter().zip(["anna", "hans"]) {
                    crate::faces::link(&state.db, 1, *id, who).await.unwrap();
                }

                // The place goes in next to the faces, in the same file.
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
                assert_eq!(faces_in(), Some(2));
                here(46.948, 7.4474);
                assert_eq!(location_of(&file).as_deref(), Some("Bern"));
                assert_eq!(keywords(&file).as_deref(), Some("Anna;Hans"));

                // No place any more: the faces stay, nothing of the place does.
                crate::commands::put_at(&state, &[1], None).await.unwrap();
                assert_eq!(faces_in(), Some(2));
                assert_eq!((gps_of(&file), location_of(&file)), (None, None));
                crate::commands::put_at(&state, &[1], Some(&bern))
                    .await
                    .unwrap();
                assert_eq!(faces_in(), Some(2));
                here(46.948, 7.4474);

                // A crop moves the faces away from their boxes; the place stays.
                let hand = CropRect {
                    x: 0.0,
                    y: 0.0,
                    w: 0.5,
                    h: 1.0,
                };
                crate::commands::crop_one(&state, 1, 0.0, hand)
                    .await
                    .unwrap();
                assert_eq!(faces_in(), None);
                here(46.948, 7.4474);
                assert_eq!(location_of(&file).as_deref(), Some("Bern"));
                // Moving the place on the cropped photo does not bring the boxes back.
                let moved = Place {
                    lat: Some(47.0),
                    lon: Some(8.0),
                    ..bern.clone()
                };
                crate::commands::put_at(&state, &[1], Some(&moved))
                    .await
                    .unwrap();
                assert_eq!(faces_in(), None);
                here(47.0, 8.0);
                // Undone, both are there.
                crate::commands::go_to_snapshot(&state, 1, |pos| pos - 1)
                    .await
                    .unwrap();
                assert_eq!(faces_in(), Some(2));
                here(47.0, 8.0);

                // Turning a film negative into a positive counts as moving the faces:
                // they are looked for again, and the place is not affected.
                restore(&state, &["organize", INVERT_NEGATIVE], false).await;
                assert_eq!(faces_in(), None);
                assert!(crate::faces::regions_of(&state.db, 1)
                    .await
                    .unwrap()
                    .is_none());
                here(47.0, 8.0);
                assert_eq!(keywords(&file).as_deref(), Some("Anna;Hans"));
                crate::commands::go_to_snapshot(&state, 1, |_| 0)
                    .await
                    .unwrap();
                assert_eq!(faces_in(), Some(2));
                here(47.0, 8.0);

                // A new date moves the file and a renamed place is spelt anew in it,
                // faces and all.
                db::update_image_meta(
                    &state.db,
                    1,
                    PhotoDate::new(Some(1980), None, Precision::Circa),
                    None,
                    None,
                )
                .await
                .unwrap();
                let moved_rel = refile(&state, &get().await, false).await.unwrap().unwrap();
                assert!(moved_rel.contains("1980"));
                let file = out.join(&moved_rel);
                let r = crate::places::rename(&state.db, "bern", "Bern, Schweiz", false)
                    .await
                    .unwrap();
                assert!(!r.collides);
                refile(&state, &get().await, true).await.unwrap();
                assert_eq!(location_of(&file).as_deref(), Some("Bern, Schweiz"));
                assert_eq!(read_face_regions(&file).map(|r| r.faces.len()), Some(2));

                // Forgetting the faces takes the regions out and leaves the place.
                let all = crate::faces::named_photos(&state.db).await.unwrap();
                crate::faces::forget_all(&state.db).await.unwrap();
                crate::commands::retag_ids(&state, &all).await.unwrap();
                assert_eq!(read_face_regions(&file), None);
                near_gps(&file, 47.0, 8.0);
                assert_eq!(location_of(&file).as_deref(), Some("Bern, Schweiz"));
                state.db.close().await;
            });
            std::fs::remove_dir_all(&root).unwrap();
        }
    }

    fn near_gps(path: &Path, lat: f64, lon: f64) {
        let (a, b) = gps_of(path).expect("a position");
        assert!((a - lat).abs() < 1e-6 && (b - lon).abs() < 1e-6, "{a}, {b}");
    }

    #[test]
    fn naming_a_group_puts_the_person_on_every_photo_and_into_its_file() {
        let root: PathBuf = std::env::temp_dir().join(format!("pa_naming_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup_n(&root, 3).await;
            three_photos_with_faces(&state).await;
            let groups = crate::grouping::build(&state.db, false).await.unwrap();
            assert_eq!(
                groups.iter().map(|g| g.faces.len()).collect::<Vec<_>>(),
                [3, 1]
            );

            let (task, work) = name_the_first_group(&state, "Anna  Müller").await;
            assert_eq!((task.completed_images, task.failed_images), (3, 0));
            assert_eq!(work.len(), 3);
            assert_eq!(task.status, "completed");
            for id in 1..=3 {
                let img = db::get_image(&state.db, id).await.unwrap().unwrap();
                assert_eq!(img.people.0, ["Anna Müller"]);
                let rel = img.organized_path.unwrap();
                let file = state.output_dir().join(rel);
                assert_eq!(keywords(&file).as_deref(), Some("Anna Müller"));
                // The face is a region of the file, the stranger on photo 3 is none.
                let regions = crate::exif::read_face_regions(&file).unwrap();
                assert_eq!(
                    regions
                        .faces
                        .iter()
                        .map(|f| f.name.as_str())
                        .collect::<Vec<_>>(),
                    ["Anna Müller"]
                );
            }
            // Each of the three faces is linked, the stranger on photo 3 is not.
            let linked: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM faces WHERE person_id IS NOT NULL")
                    .fetch_one(&state.db)
                    .await
                    .unwrap();
            assert_eq!(linked, 3);
            // What is left to name is that one face.
            let left = crate::grouping::build(&state.db, false).await.unwrap();
            assert_eq!(left.iter().map(|g| g.faces.len()).collect::<Vec<_>>(), [1]);

            // Naming it with the same name, differently spelled, is the same person.
            let rest = crate::grouping::naming_work(&state.db, &left[0].faces)
                .await
                .unwrap();
            let task = db::create_task(&state.db, "[]", 1).await.unwrap();
            let channel = Channel::new(|_| Ok(()));
            crate::grouping::name_faces(&state, task, "anna müller", &rest, &channel)
                .await
                .unwrap();
            state.finish();
            let people: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM people")
                .fetch_one(&state.db)
                .await
                .unwrap();
            assert_eq!(people, 1);
            let img = db::get_image(&state.db, 3).await.unwrap().unwrap();
            assert_eq!(img.people.0, ["Anna Müller"]);
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_photo_edited_since_its_faces_were_found_is_not_named_and_the_others_are() {
        let root: PathBuf =
            std::env::temp_dir().join(format!("pa_naming_stale_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup_n(&root, 3).await;
            three_photos_with_faces(&state).await;
            let groups = crate::grouping::build(&state.db, false).await.unwrap();
            let work = crate::grouping::naming_work(&state.db, &groups[0].faces)
                .await
                .unwrap();
            // Photo 2 is cropped after the group was shown.
            let hand = CropRect {
                x: 0.1,
                y: 0.1,
                w: 0.5,
                h: 0.5,
            };
            crate::commands::crop_one(&state, 2, 0.0, hand)
                .await
                .unwrap();
            let task = db::create_task(&state.db, "[]", 3).await.unwrap();
            let channel = Channel::new(|_| Ok(()));
            crate::grouping::name_faces(&state, task, "Anna", &work, &channel)
                .await
                .unwrap();
            state.finish();
            let t = db::get_task(&state.db, task).await.unwrap().unwrap();
            assert_eq!((t.completed_images, t.failed_images), (2, 1));
            let people = |id| {
                let state = &state;
                async move {
                    db::get_image(&state.db, id)
                        .await
                        .unwrap()
                        .unwrap()
                        .people
                        .0
                }
            };
            assert_eq!(people(1).await, ["Anna"]);
            assert!(people(2).await.is_empty());
            assert_eq!(people(3).await, ["Anna"]);
            // Looking at it again later puts it in the groups again.
            assert_eq!(
                crate::faces::todo(&state.db, None).await.unwrap().stale,
                vec![2]
            );
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_face_without_its_small_picture_has_it_cut_from_the_photo() {
        let root: PathBuf =
            std::env::temp_dir().join(format!("pa_facecrop_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup_n(&root, 3).await;
            three_photos_with_faces(&state).await;
            let face: i64 = sqlx::query_scalar("SELECT id FROM faces WHERE image_id = 1")
                .fetch_one(&state.db)
                .await
                .unwrap();
            let kept = |state: &AppState| {
                let pool = state.db.clone();
                async move {
                    sqlx::query_scalar::<_, i64>(
                        "SELECT COUNT(*) FROM face_crops WHERE face_id = ?",
                    )
                    .bind(face)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
                }
            };
            assert_eq!(kept(&state).await, 0);
            let jpeg = crate::faces::crop_of(&state, face).await.unwrap();
            let small = image::load_from_memory(&jpeg).unwrap();
            assert_eq!((small.width(), small.height()), (112, 112));
            assert_eq!(kept(&state).await, 1);
            // The next time it is read back, not cut again.
            assert_eq!(crate::faces::crop_of(&state, face).await.unwrap(), jpeg);
            // The pictures go with the faces.
            crate::faces::forget_all(&state.db).await.unwrap();
            assert_eq!(kept(&state).await, 0);
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn naming_can_be_stopped_and_names_nobody_after_that() {
        let root: PathBuf =
            std::env::temp_dir().join(format!("pa_naming_stop_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup_n(&root, 3).await;
            three_photos_with_faces(&state).await;
            state.cancel.store(true, Ordering::SeqCst);
            let (task, _) = name_the_first_group(&state, "Anna").await;
            assert_eq!(task.status, "cancelled");
            assert_eq!((task.completed_images, task.failed_images), (0, 0));
            let named: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM image_people")
                .fetch_one(&state.db)
                .await
                .unwrap();
            assert_eq!(named, 0);
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn face_at(x: f32, embedding: [f32; 4]) -> crate::faces::NewFace {
        crate::faces::NewFace {
            x,
            y: 0.2,
            w: 0.2,
            h: 0.3,
            score: 0.9,
            usable: true,
            embedding: embedding.to_vec(),
            crop: None,
        }
    }

    /// The photo's faces as found on its archive copy now, two of them, named.
    async fn two_named_faces(state: &AppState, path: &Path) {
        let size = image::image_dimensions(path).unwrap();
        let token = crate::faces::token_of(&state.db, 1).await.unwrap();
        crate::faces::store(
            &state.db,
            1,
            &token,
            size,
            &[
                face_at(0.1, [1.0, 0.0, 0.0, 0.0]),
                face_at(0.6, [0.0, 1.0, 0.0, 0.0]),
            ],
        )
        .await
        .unwrap();
        let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM faces ORDER BY x")
            .fetch_all(&state.db)
            .await
            .unwrap();
        crate::people::set(&state.db, 1, &["Anna".to_string(), "Hans".to_string()])
            .await
            .unwrap();
        crate::faces::link(&state.db, 1, ids[0], "anna")
            .await
            .unwrap();
        crate::faces::link(&state.db, 1, ids[1], "hans")
            .await
            .unwrap();
        crate::commands::retag_ids(state, &[1]).await.unwrap();
    }

    /// The names of the regions a file says it has, with where each is, in percent.
    fn regions_said(path: &Path) -> Option<Vec<(String, i32)>> {
        crate::exif::read_face_regions(path).map(|r| {
            assert_eq!((r.width, r.height), image::image_dimensions(path).unwrap());
            r.faces
                .iter()
                .map(|f| (f.name.clone(), (f.x * 100.0).round() as i32))
                .collect()
        })
    }

    /// Face regions are an XMP segment and the colour profile an APP2 one: whatever
    /// writes the one leaves the other, and the pixels, where they were, whether
    /// the photo is filed, restored, undone, redone, cropped or its faces forgotten.
    #[test]
    fn face_regions_and_the_colour_profile_share_the_file_in_every_format() {
        use crate::icc::testing::*;
        use moxcms::ColorProfile;
        for format in [ArchiveFormat::Jpeg, ArchiveFormat::Tiff, ArchiveFormat::Png] {
            let root = crate::faces::Scratch::new(&format!("regions_icc_{}", format.ext()));
            tauri::async_runtime::block_on(async {
                let adobe = ColorProfile::new_adobe_rgb();
                let icc = adobe.encode().unwrap();
                let mut bed = RgbImage::from_pixel(240, 180, Rgb([255, 255, 255]));
                for (x, y, p) in bed.enumerate_pixels_mut() {
                    if (30..210).contains(&x) && (30..150).contains(&y) {
                        *p = Rgb([(x % 200) as u8, (y % 200) as u8, 90]);
                    }
                }
                let state = setup_from(&root, |source| {
                    write_tagged(
                        source,
                        "SCAN_0001.jpg",
                        &in_profile(&bed, &adobe),
                        Some(&icc),
                    );
                })
                .await;
                set_format(&state, format);
                let get = || async { db::get_image(&state.db, 1).await.unwrap().unwrap() };
                let path =
                    || async { state.output_dir().join(get().await.organized_path.unwrap()) };
                let srgb = Some(crate::icc::srgb().to_vec());
                let jpeg = format == ArchiveFormat::Jpeg;
                // The segments of a JPEG, in the order they are in: it must not change.
                let kinds = |p: &Path| jpeg.then(|| jpeg_segments(p));
                let both = vec![("Anna".to_string(), 10), ("Hans".to_string(), 60)];

                // A JPEG scan is copied as it is, and keeps its own profile.
                restore(&state, &["organize"], false).await;
                let filed = path().await;
                let filed_profile = if jpeg {
                    Some(icc.clone())
                } else {
                    srgb.clone()
                };
                assert_eq!(profile_in(&filed), filed_profile, "{format:?} filed");
                two_named_faces(&state, &filed).await;
                assert_eq!(regions_said(&filed), Some(both.clone()), "{format:?}");
                assert_eq!(profile_in(&filed), filed_profile, "{format:?} named");
                let order = kinds(&filed);
                if let Some(order) = &order {
                    let count = |k| order.iter().filter(|&&s| s == k).count();
                    assert_eq!((count("exif"), count("xmp"), count("icc")), (1, 1, 1));
                    let at = |k| order.iter().position(|&s| s == k).unwrap();
                    assert!(at("exif") < at("xmp"), "{order:?}");
                }
                // Writing the file again, with nothing to change, changes no pixel.
                let seen = pixels(&state, &get().await.organized_path.unwrap());
                crate::commands::retag_ids(&state, &[1]).await.unwrap();
                assert!(pixels(&state, &get().await.organized_path.unwrap()) == seen);
                assert_eq!(kinds(&filed), order);

                // A step that moves nothing: the regions stay, the profile is sRGB now.
                restore(&state, &["restore_color"], false).await;
                assert_eq!(regions_said(&filed), Some(both.clone()), "{format:?}");
                assert_eq!(profile_in(&filed), srgb, "{format:?} restored");
                assert_eq!(kinds(&filed), order);

                // Undone, it is the filed copy again, in the profile it had, with its faces.
                crate::commands::go_to_snapshot(&state, 1, |pos| pos - 1)
                    .await
                    .unwrap();
                assert_eq!(regions_said(&filed), Some(both.clone()), "{format:?}");
                assert_eq!(profile_in(&filed), filed_profile, "{format:?} undone");
                assert_eq!(kinds(&filed), order);
                crate::commands::go_to_snapshot(&state, 1, |pos| pos + 1)
                    .await
                    .unwrap();
                assert_eq!(regions_said(&filed), Some(both.clone()), "{format:?}");
                assert_eq!(profile_in(&filed), srgb, "{format:?} redone");
                assert_eq!(kinds(&filed), order);

                // A crop takes the regions out and leaves the profile and the names.
                let hand = CropRect {
                    x: 0.0,
                    y: 0.0,
                    w: 0.5,
                    h: 1.0,
                };
                crate::commands::crop_one(&state, 1, 0.0, hand)
                    .await
                    .unwrap();
                assert_eq!(regions_said(&filed), None, "{format:?}");
                assert_eq!(profile_in(&filed), srgb, "{format:?} cropped");
                assert_eq!(keywords(&filed).as_deref(), Some("Anna;Hans"));
                if let Some(order) = kinds(&filed) {
                    assert_eq!(order.iter().filter(|&&s| s == "xmp").count(), 1);
                    assert_eq!(order.iter().filter(|&&s| s == "icc").count(), 1);
                }
                crate::commands::go_to_snapshot(&state, 1, |pos| pos - 1)
                    .await
                    .unwrap();
                assert_eq!(regions_said(&filed), Some(both.clone()), "{format:?}");
                assert_eq!(profile_in(&filed), srgb, "{format:?} crop undone");

                // Forgetting the faces takes the regions out of the file and no more.
                let seen = pixels(&state, &get().await.organized_path.unwrap());
                let named = crate::faces::named_photos(&state.db).await.unwrap();
                crate::faces::forget_all(&state.db).await.unwrap();
                crate::commands::retag_ids(&state, &named).await.unwrap();
                assert_eq!(regions_said(&filed), None, "{format:?}");
                assert_eq!(profile_in(&filed), srgb, "{format:?} forgotten");
                assert_eq!(keywords(&filed).as_deref(), Some("Anna;Hans"));
                assert!(pixels(&state, &get().await.organized_path.unwrap()) == seen);
                state.db.close().await;
            });
        }
    }

    /// A photo whose archive copy has 16 bits: its faces are looked for on an 8-bit
    /// view of it and the boxes are fractions of the picture, which the file has
    /// the size of; naming one writes a region into the file without touching its
    /// pixels, its depth or its profile, whatever happens to the photo after.
    #[test]
    fn faces_on_a_16_bit_copy_are_read_from_an_8_bit_view_and_written_without_touching_it() {
        use crate::icc::testing::profile_in;
        use crate::imaging::{open_oriented, save_photo, Photo};
        let reduce = |img: &crate::imaging::Rgb16Image| Photo::Sixteen(img.clone()).into_eight();
        for (format, other) in [
            (ArchiveFormat::Tiff, ArchiveFormat::Png),
            (ArchiveFormat::Png, ArchiveFormat::Tiff),
        ] {
            let root = crate::faces::Scratch::new(&format!("regions_deep_{}", format.ext()));
            tauri::async_runtime::block_on(async {
                let scan = deep_scan();
                let state = setup_from(&root, |source| {
                    save_photo(&Photo::Sixteen(scan.clone()), &source.join("SCAN_0001.tif"))
                        .unwrap();
                })
                .await;
                set_format(&state, format);
                let get = || async { db::get_image(&state.db, 1).await.unwrap().unwrap() };
                let path =
                    || async { state.output_dir().join(get().await.organized_path.unwrap()) };
                let srgb = Some(crate::icc::srgb().to_vec());
                let both = vec![("Anna".to_string(), 10), ("Hans".to_string(), 60)];

                restore(&state, &["organize"], false).await;
                let mut filed = path().await;
                assert_eq!(depth(&filed), 16);
                let kept = std::fs::read(&filed).unwrap();

                // What the face search reads, on its way: the size is the file's, the
                // pixels are the 8-bit reduction, and the file is not written to.
                let view = open_oriented(&filed).unwrap();
                assert_eq!(view.dimensions(), image::image_dimensions(&filed).unwrap());
                assert!(view == reduce(&deep(&filed)));
                assert_eq!(std::fs::read(&filed).unwrap(), kept);
                two_named_faces(&state, &filed).await;
                let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM faces ORDER BY x")
                    .fetch_all(&state.db)
                    .await
                    .unwrap();

                // The small picture of a face is cut from that view, and the file is left alone.
                let crop = crate::faces::crop_of(&state, ids[1]).await.unwrap();
                assert_eq!(
                    crop,
                    crate::faces::cut_out(&view, (0.6, 0.2, 0.2, 0.3)).unwrap()
                );
                assert_eq!(depth(&filed), 16);

                // Named, the regions are in the file; every pixel and the profile are as before.
                assert_eq!(regions_said(&filed), Some(both.clone()), "{format:?}");
                assert_eq!(depth(&filed), 16);
                assert_eq!(profile_in(&filed), srgb);
                let before = deep(&filed);
                crate::commands::retag_ids(&state, &[1]).await.unwrap();
                assert!(deep(&filed) == before, "{format:?}: retagging");
                assert_eq!(depth(&filed), 16);

                // A step that moves nothing keeps the regions, in 16 bits.
                restore(&state, &["restore_color"], false).await;
                assert_eq!(depth(&filed), 16);
                assert!(deep(&filed) != before, "restored");
                assert_eq!(regions_said(&filed), Some(both.clone()), "{format:?}");
                assert_eq!(profile_in(&filed), srgb);
                let restored = deep(&filed);

                // The same through undo and redo, and a refile under another date.
                crate::commands::go_to_snapshot(&state, 1, |pos| pos - 1)
                    .await
                    .unwrap();
                assert!(deep(&filed) == before, "{format:?}: undone");
                assert_eq!(regions_said(&filed), Some(both.clone()), "{format:?}");
                crate::commands::go_to_snapshot(&state, 1, |pos| pos + 1)
                    .await
                    .unwrap();
                assert!(deep(&filed) == restored, "{format:?}: redone");
                assert_eq!((depth(&filed), profile_in(&filed)), (16, srgb.clone()));
                db::update_image_meta(
                    &state.db,
                    1,
                    PhotoDate::new(Some(1980), None, Precision::Circa),
                    None,
                    None,
                )
                .await
                .unwrap();
                refile(&state, &get().await, false).await.unwrap();
                filed = path().await;
                assert!(filed.to_string_lossy().contains("1980"));
                assert!(deep(&filed) == restored, "{format:?}: refiled");
                assert_eq!(regions_said(&filed), Some(both.clone()), "{format:?}");
                assert_eq!((depth(&filed), profile_in(&filed)), (16, srgb.clone()));

                // Written in the other format with 16 bits: the same pixels, the regions go along.
                assert!(convert(&state, &get().await, other).await.unwrap());
                filed = path().await;
                assert!(filed.extension().unwrap() == other.ext());
                assert!(deep(&filed) == restored, "{format:?}: converted");
                assert_eq!(regions_said(&filed), Some(both.clone()), "{format:?}");
                assert_eq!((depth(&filed), profile_in(&filed)), (16, srgb.clone()));

                // A model-run step leaves the geometry and takes the bits (here: its
                // 8-bit result, recorded as the step is): the faces are still given,
                // and written into the 8-bit file.
                let flat = reduce(&restored);
                crate::imaging::save_rgb(&flat, &filed).unwrap();
                snapshots::record(&state, 1, "remove_lines", &filed)
                    .await
                    .unwrap();
                assert!(crate::faces::regions_of(&state.db, 1)
                    .await
                    .unwrap()
                    .is_some());
                refile(&state, &get().await, true).await.unwrap();
                assert_eq!(depth(&filed), 8);
                assert_eq!(regions_said(&filed), Some(both.clone()), "{format:?}");
                assert_eq!(profile_in(&filed), srgb);
                assert!(crate::imaging::open_rgb(&filed).unwrap() == flat);

                // Back to 16 bits by undo, then the faces are forgotten: no regions, the same pixels.
                crate::commands::go_to_snapshot(&state, 1, |pos| pos - 1)
                    .await
                    .unwrap();
                assert!(deep(&filed) == restored, "{format:?}: undone to 16 bits");
                let named = crate::faces::named_photos(&state.db).await.unwrap();
                crate::faces::forget_all(&state.db).await.unwrap();
                crate::commands::retag_ids(&state, &named).await.unwrap();
                assert_eq!(regions_said(&filed), None, "{format:?}");
                assert!(deep(&filed) == restored, "{format:?}: forgotten");
                assert_eq!((depth(&filed), profile_in(&filed)), (16, srgb));
                state.db.close().await;
            });
        }
    }

    /// The face search on a 16-bit archive copy finds what it finds on the 8-bit
    /// picture the copy reduces to, leaves the file as it is, and the name given to
    /// the face lands in the file as a region of the right size.
    #[test]
    #[ignore = "runs the real models: set PHOTO_ARCHIVER_MODEL_DIR (may be empty) and PHOTO_ARCHIVER_FACE_PHOTOS (with twain_1871.jpg)"]
    fn the_real_models_find_the_faces_of_a_16_bit_copy_without_touching_it() {
        use crate::icc::testing::profile_in;
        use crate::imaging::{open_rgb, save_photo, Photo, Rgb16Image};
        let root = crate::faces::Scratch::new("realfaces_deep");
        tauri::async_runtime::block_on(async {
            let photos = PathBuf::from(std::env::var_os("PHOTO_ARCHIVER_FACE_PHOTOS").unwrap());
            let eight = open_rgb(&photos.join("twain_1871.jpg")).unwrap();
            // A scan with 16 bits that reduces to that photograph, with grain in the low bits.
            let grained = Rgb16Image::from_fn(eight.width(), eight.height(), |x, y| {
                let p = eight.get_pixel(x, y);
                Rgb([0, 1, 2].map(|c| {
                    (p[c] as u32 * 257 + (x * 7 + y * 13 + c as u32) % 60).min(65_535) as u16
                }))
            });
            let state = setup_from(&root, |source| {
                save_photo(
                    &Photo::Sixteen(grained.clone()),
                    &source.join("SCAN_0001.tif"),
                )
                .unwrap();
            })
            .await;
            set_format(&state, ArchiveFormat::Tiff);
            let models = PathBuf::from(std::env::var_os("PHOTO_ARCHIVER_MODEL_DIR").unwrap());
            std::fs::create_dir_all(state.models_dir()).unwrap();
            for f in ["scrfd.onnx", "arcface.onnx"] {
                if models.join(f).exists() {
                    std::fs::copy(models.join(f), state.models_dir().join(f)).unwrap();
                }
            }
            restore(&state, &["organize"], false).await;
            let rel = db::get_image(&state.db, 1)
                .await
                .unwrap()
                .unwrap()
                .organized_path
                .unwrap();
            let filed = state.output_dir().join(rel);
            assert_eq!(depth(&filed), 16);
            let kept = std::fs::read(&filed).unwrap();
            let before = deep(&filed);

            let t = find_faces_of_photo(&state).await;
            assert_eq!((t.completed_images, t.failed_images), (1, 0));
            assert_eq!(
                std::fs::read(&filed).unwrap(),
                kept,
                "the search left the file"
            );

            // The same faces as on the 8-bit picture, and the file's size.
            let mut twin = crate::faces::read_faces(&eight, &state.models_dir()).unwrap();
            twin.sort_by(|a, b| a.x.total_cmp(&b.x));
            let found: Vec<(f32, f32, f32, f32, u32, u32)> = sqlx::query_as(
                "SELECT f.x, f.y, f.w, f.h, s.width, s.height FROM faces f
                 JOIN face_scans s ON s.image_id = f.image_id ORDER BY f.x",
            )
            .fetch_all(&state.db)
            .await
            .unwrap();
            assert_eq!(found.len(), twin.len());
            assert!(!found.is_empty());
            for (f, t) in found.iter().zip(&twin) {
                assert_eq!((f.4, f.5), image::image_dimensions(&filed).unwrap());
                for (a, b) in [(f.0, t.x), (f.1, t.y), (f.2, t.w), (f.3, t.h)] {
                    assert!((a - b).abs() < 1e-5, "{a} {b}");
                }
            }

            // Named, the face is a region of the file, which keeps what it had.
            crate::people::add(&state.db, &[1], &["Mark".to_string()])
                .await
                .unwrap();
            sqlx::query("UPDATE faces SET person_id = (SELECT id FROM people)")
                .execute(&state.db)
                .await
                .unwrap();
            crate::commands::retag_ids(&state, &[1]).await.unwrap();
            let regions = crate::exif::read_face_regions(&filed).unwrap();
            assert_eq!(
                (regions.width, regions.height),
                image::image_dimensions(&filed).unwrap()
            );
            assert_eq!(regions.faces.len(), found.len());
            assert_eq!(regions.faces[0].name, "Mark");
            assert!((regions.faces[0].x - found[0].0).abs() < 1e-4);
            assert!((regions.faces[0].w - found[0].2).abs() < 1e-4);
            assert_eq!(depth(&filed), 16);
            assert!(deep(&filed) == before);
            assert_eq!(profile_in(&filed), Some(crate::icc::srgb().to_vec()));
            assert_eq!(
                crate::faces::todo(&state.db, None).await.unwrap(),
                Default::default()
            );
            state.db.close().await;
        });
    }

    #[test]
    #[ignore = "runs the real models: set PHOTO_ARCHIVER_MODEL_DIR (may be empty) and PHOTO_ARCHIVER_FACE_PHOTOS (with twain_1871.jpg)"]
    fn the_real_models_find_the_faces_of_a_filed_photo_and_notice_that_it_was_edited() {
        let root: PathBuf =
            std::env::temp_dir().join(format!("pa_realfaces_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup(&root).await;
            let photos = PathBuf::from(std::env::var_os("PHOTO_ARCHIVER_FACE_PHOTOS").unwrap());
            std::fs::copy(
                photos.join("twain_1871.jpg"),
                state.source_dir().unwrap().join("SCAN_0001.jpg"),
            )
            .unwrap();
            // The models are shared with the other tests: copy what is there in.
            let models = PathBuf::from(std::env::var_os("PHOTO_ARCHIVER_MODEL_DIR").unwrap());
            std::fs::create_dir_all(state.models_dir()).unwrap();
            for f in ["scrfd.onnx", "arcface.onnx"] {
                if models.join(f).exists() {
                    std::fs::copy(models.join(f), state.models_dir().join(f)).unwrap();
                }
            }
            restore(&state, &["organize"], false).await;
            let t = find_faces_of_photo(&state).await;
            assert_eq!((t.completed_images, t.failed_images), (1, 0));
            let o = crate::faces::overview(&state.db).await.unwrap();
            assert_eq!((o.photos, o.scanned, o.stale, o.faces), (1, 1, 0, 1));
            // Nothing left to do: a second search finds nothing new to look at.
            assert_eq!(
                crate::faces::todo(&state.db, None).await.unwrap(),
                Default::default()
            );

            // The face is named, then the photo is cropped: its box is stale, the
            // name is not forgotten, and looking again hands it on to the same face.
            crate::people::add(&state.db, &[1], &["Mark".to_string()])
                .await
                .unwrap();
            sqlx::query("UPDATE faces SET person_id = (SELECT id FROM people)")
                .execute(&state.db)
                .await
                .unwrap();
            let first: i64 = sqlx::query_scalar("SELECT id FROM faces")
                .fetch_one(&state.db)
                .await
                .unwrap();
            restore(&state, &["crop"], false).await;
            let todo = crate::faces::todo(&state.db, None).await.unwrap();
            assert_eq!((todo.new.len(), todo.stale), (0, vec![1]));
            find_faces_of_photo(&state).await;
            let (id, person): (i64, Option<i64>) =
                sqlx::query_as("SELECT id, person_id FROM faces")
                    .fetch_one(&state.db)
                    .await
                    .unwrap();
            assert_eq!(id, first);
            assert!(person.is_some());
            assert_eq!(
                crate::faces::todo(&state.db, None).await.unwrap(),
                Default::default()
            );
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
    #[ignore = "runs the real models: set PHOTO_ARCHIVER_MODEL_DIR, PHOTO_ARCHIVER_FACE_PHOTOS (with lincoln_tad.jpg) and PHOTO_ARCHIVER_REGIONS_OUT (an empty folder for the files)"]
    fn the_real_models_find_faces_that_are_written_as_regions_and_found_again_after_a_crop() {
        use crate::exif::read_face_regions;
        let root: PathBuf =
            std::env::temp_dir().join(format!("pa_realregions_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup(&root).await;
            let photos = PathBuf::from(std::env::var_os("PHOTO_ARCHIVER_FACE_PHOTOS").unwrap());
            let out = PathBuf::from(std::env::var_os("PHOTO_ARCHIVER_REGIONS_OUT").unwrap());
            std::fs::copy(
                photos.join("lincoln_tad.jpg"),
                state.source_dir().unwrap().join("SCAN_0001.jpg"),
            )
            .unwrap();
            let models = PathBuf::from(std::env::var_os("PHOTO_ARCHIVER_MODEL_DIR").unwrap());
            std::fs::create_dir_all(state.models_dir()).unwrap();
            for f in ["scrfd.onnx", "arcface.onnx"] {
                std::fs::copy(models.join(f), state.models_dir().join(f)).unwrap();
            }
            crate::scan::scan_source(&state.db, state.source_dir().unwrap())
                .await
                .unwrap();
            restore(&state, &["organize"], false).await;
            let rel = db::get_image(&state.db, 1)
                .await
                .unwrap()
                .unwrap()
                .organized_path
                .unwrap();
            let file = state.output_dir().join(&rel);
            let export = |label: &str| {
                std::fs::copy(&file, out.join(format!("{label}.jpg"))).unwrap();
            };
            let find = || async {
                let task = db::create_task(&state.db, "[]", 1).await.unwrap();
                let channel = Channel::new(|_| Ok(()));
                run(
                    &state,
                    task,
                    vec![1],
                    vec![FIND_FACES.into()],
                    false,
                    &channel,
                )
                .await
                .unwrap();
                state.finish();
            };
            find().await;
            let faces: Vec<(i64, f32, f32, f32, f32)> =
                sqlx::query_as("SELECT id, x, y, w, h FROM faces ORDER BY x")
                    .fetch_all(&state.db)
                    .await
                    .unwrap();
            println!("faces found: {faces:?}");
            assert_eq!(faces.len(), 2);
            assert_eq!(read_face_regions(&file), None);
            // The compressed picture, which the regions must leave as it is.
            let scan_data = |file: &Path| {
                let bytes = std::fs::read(file).unwrap();
                let sos = bytes.windows(2).position(|w| w == [0xff, 0xda]).unwrap();
                bytes[sos..].to_vec()
            };
            let before = scan_data(&file);

            // Naming the faces writes them into the file.
            for (face, name) in faces.iter().zip(["Abraham Lincoln", "Tad Lincoln"]) {
                crate::people::add(&state.db, &[1], &[name.to_string()])
                    .await
                    .unwrap();
                crate::faces::link(&state.db, 1, face.0, name)
                    .await
                    .unwrap();
            }
            crate::commands::retag_ids(&state, &[1]).await.unwrap();
            let named = read_face_regions(&file).unwrap();
            println!("regions: {named:?}");
            assert_eq!(named.faces.len(), 2);
            assert!(scan_data(&file) == before, "the picture was changed");
            export("named");

            // Cropped by hand, the faces are not where they were: no regions.
            let hand = CropRect {
                x: 0.15,
                y: 0.2,
                w: 0.8,
                h: 0.6,
            };
            crate::commands::crop_one(&state, 1, 0.0, hand)
                .await
                .unwrap();
            assert_eq!(read_face_regions(&file), None);
            export("cropped");

            // Looked for again, the same faces keep their names and are written as
            // regions of the cropped picture.
            find().await;
            let after = read_face_regions(&file).unwrap();
            println!("regions after the crop: {after:?}");
            assert_eq!(after.faces.len(), 2);
            assert_eq!(
                after
                    .faces
                    .iter()
                    .map(|f| f.name.as_str())
                    .collect::<Vec<_>>(),
                ["Abraham Lincoln", "Tad Lincoln"]
            );
            assert_ne!((after.width, after.height), (named.width, named.height));
            export("found_again");
            state.db.close().await;
        });
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    #[ignore = "runs the real models: set PHOTO_ARCHIVER_MODEL_DIR and PHOTO_ARCHIVER_FACE_PHOTOS (with the portraits of twain and douglass)"]
    fn the_real_models_group_portraits_of_two_people_and_each_is_named_at_once() {
        let root: PathBuf =
            std::env::temp_dir().join(format!("pa_realgroups_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        tauri::async_runtime::block_on(async {
            let state = setup_n(&root, 6).await;
            let photos = PathBuf::from(std::env::var_os("PHOTO_ARCHIVER_FACE_PHOTOS").unwrap());
            let files = [
                "twain_1871.jpg",
                "douglass_1856.jpg",
                "twain_1883.jpg",
                "douglass_1879.jpg",
                "twain_1890.jpg",
                "douglass_met.jpg",
            ];
            for (i, f) in files.iter().enumerate() {
                std::fs::copy(
                    photos.join(f),
                    state
                        .source_dir()
                        .unwrap()
                        .join(format!("SCAN_{:04}.jpg", i + 1)),
                )
                .unwrap();
            }
            let models = PathBuf::from(std::env::var_os("PHOTO_ARCHIVER_MODEL_DIR").unwrap());
            std::fs::create_dir_all(state.models_dir()).unwrap();
            for f in ["scrfd.onnx", "arcface.onnx"] {
                if models.join(f).exists() {
                    std::fs::copy(models.join(f), state.models_dir().join(f)).unwrap();
                }
            }
            // The scans were replaced after the library was made: scan again.
            crate::scan::scan_source(&state.db, state.source_dir().unwrap())
                .await
                .unwrap();
            let ids: Vec<i64> = (1..=6).collect();
            let task = db::create_task(&state.db, "[]", 6).await.unwrap();
            let channel = Channel::new(|_| Ok(()));
            run(
                &state,
                task,
                ids.clone(),
                vec!["organize".into()],
                false,
                &channel,
            )
            .await
            .unwrap();
            state.finish();
            let task = db::create_task(&state.db, "[]", 6).await.unwrap();
            run(&state, task, ids, vec![FIND_FACES.into()], false, &channel)
                .await
                .unwrap();
            state.finish();
            let o = crate::faces::overview(&state.db).await.unwrap();
            println!("{o:?}");
            let t = std::time::Instant::now();
            let groups = crate::grouping::build(&state.db, false).await.unwrap();
            println!("{} groups in {:?}", groups.len(), t.elapsed());
            for g in &groups {
                let names: Vec<String> = sqlx::query_scalar(
                    "SELECT i.filename FROM faces f JOIN images i ON i.id = f.image_id WHERE f.id IN (SELECT value FROM json_each(?))",
                )
                .bind(serde_json::to_string(&g.faces).unwrap())
                .fetch_all(&state.db)
                .await
                .unwrap();
                println!("group of {}: {names:?}", g.faces.len());
            }
            assert_eq!(
                groups.iter().map(|g| g.faces.len()).collect::<Vec<_>>(),
                [3, 3]
            );
            // Each group is one of the two people, and naming it names all three photos.
            for g in &groups {
                let work = crate::grouping::naming_work(&state.db, &g.faces)
                    .await
                    .unwrap();
                let mut odd = Vec::new();
                for w in &work {
                    let file: String =
                        sqlx::query_scalar("SELECT filename FROM images WHERE id = ?")
                            .bind(w.0)
                            .fetch_one(&state.db)
                            .await
                            .unwrap();
                    let n: u32 = file[5..9].parse().unwrap();
                    odd.push(n % 2 == 1);
                }
                assert!(odd.iter().all(|o| *o == odd[0]), "{work:?}");
                let odd = odd[0];
                let name = if odd {
                    "Mark Twain"
                } else {
                    "Frederick Douglass"
                };
                let task = db::create_task(&state.db, "[]", 3).await.unwrap();
                crate::grouping::name_faces(&state, task, name, &work, &channel)
                    .await
                    .unwrap();
                state.finish();
            }
            assert!(crate::grouping::build(&state.db, false)
                .await
                .unwrap()
                .is_empty());
            let twain: Vec<i64> = sqlx::query_scalar(
                "SELECT ip.image_id FROM image_people ip JOIN people p ON p.id = ip.person_id
                 WHERE p.name = 'Mark Twain'",
            )
            .fetch_all(&state.db)
            .await
            .unwrap();
            assert_eq!(twain.len(), 3);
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
