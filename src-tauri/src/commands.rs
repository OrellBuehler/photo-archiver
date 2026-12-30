use std::collections::HashMap;
use std::path::{Path, PathBuf};

use tauri::ipc::{Channel, Response};
use tauri::{AppHandle, Manager, State};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

use crate::dates::{PhotoDate, Precision};
use crate::gazetteer;
use crate::imaging::ArchiveFormat;
use crate::models::{
    AppSettings, CropRect, Detection, DuplicateGroup, FilterCountItem, FilterCounts, Freed,
    ImageFilters, ImageListResponse, ImageRecord, ImageTimeline, ModelEvent, ModelStatus,
    ProgressEvent, Region, Rejoin, Review, TaskOut,
};
use crate::people::{self, People, Renamed};
use crate::places::{self, Place, Suggestion};
use crate::state::AppState;
use crate::{
    backs, check, db, exif, hash, imaging, ml, pipeline, scan, snapshots, split, thumbnails,
};

type CmdResult<T> = Result<T, String>;

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

#[tauri::command]
pub async fn get_settings(state: State<'_, AppState>) -> CmdResult<AppSettings> {
    Ok(state.settings_dto())
}

#[tauri::command]
pub async fn pick_source_folder(
    app: AppHandle,
    state: State<'_, AppState>,
) -> CmdResult<Option<AppSettings>> {
    let Some(file) = app.dialog().file().blocking_pick_folder() else {
        log::info!("pick_source_folder: dialog cancelled");
        return Ok(None);
    };
    log::info!("pick_source_folder: selected {file:?}");
    let path = file.into_path().map_err(err)?;

    {
        let mut s = state.settings.lock().unwrap();
        s.source_dir = Some(path.clone());
    }
    db::set_setting(&state.db, "source_dir", &path.to_string_lossy())
        .await
        .map_err(err)?;

    Ok(Some(state.settings_dto()))
}

#[tauri::command]
pub async fn set_source_folder(
    state: State<'_, AppState>,
    path: String,
) -> CmdResult<Option<AppSettings>> {
    let pb = PathBuf::from(&path);
    // A dropped file resolves to its containing folder.
    let dir = if pb.is_dir() {
        pb
    } else {
        pb.parent()
            .map(|p| p.to_path_buf())
            .filter(|p| p.is_dir())
            .ok_or("Not a folder")?
    };
    {
        let mut s = state.settings.lock().unwrap();
        s.source_dir = Some(dir.clone());
    }
    db::set_setting(&state.db, "source_dir", &dir.to_string_lossy())
        .await
        .map_err(err)?;
    Ok(Some(state.settings_dto()))
}

#[tauri::command]
pub async fn scan_source(state: State<'_, AppState>) -> CmdResult<usize> {
    let source = state.source_dir().ok_or("No source folder selected")?;
    scan::scan_source(&state.db, source).await.map_err(err)
}

#[tauri::command]
pub async fn list_images(
    state: State<'_, AppState>,
    filters: ImageFilters,
    page: i64,
    per_page: i64,
) -> CmdResult<ImageListResponse> {
    let (images, total) = db::list_images(&state.db, &filters, page, per_page)
        .await
        .map_err(err)?;
    Ok(ImageListResponse {
        images,
        total,
        page,
        per_page,
    })
}

#[tauri::command]
pub async fn image_stats(
    state: State<'_, AppState>,
    filters: ImageFilters,
) -> CmdResult<FilterCounts> {
    db::image_stats(&state.db, &filters).await.map_err(err)
}

#[tauri::command]
pub async fn list_image_ids(
    state: State<'_, AppState>,
    filters: ImageFilters,
) -> CmdResult<Vec<i64>> {
    db::list_image_ids(&state.db, &filters).await.map_err(err)
}

#[tauri::command]
pub async fn get_image(state: State<'_, AppState>, id: i64) -> CmdResult<Option<ImageRecord>> {
    db::get_image(&state.db, id).await.map_err(err)
}

#[tauri::command]
pub async fn get_thumbnail(state: State<'_, AppState>, id: i64) -> CmdResult<Response> {
    thumbnail_bytes(state.inner(), id).await.map(Response::new)
}

/// The JPEG thumbnail of a photo, made if it is not on disk yet.
pub(crate) async fn thumbnail_bytes(state: &AppState, id: i64) -> CmdResult<Vec<u8>> {
    let dest = state.thumbnails_dir().join(format!("{id}.jpg"));
    // The common case: it is already on disk, no database or decoding needed.
    if let Ok(bytes) = std::fs::read(&dest) {
        return Ok(bytes);
    }

    let img = db::get_image(&state.db, id)
        .await
        .map_err(err)?
        .ok_or("Image not found")?;
    let output_dir = state.output_dir();
    let size = state.thumbnail_size();
    // The back of a print is only ever its scan, turned the way it was turned.
    if img.back_of.is_some() {
        let src = split::scan_path(state, &img).await.map_err(err)?;
        let turn = img.turn;
        let _slot = state.thumb_slots.acquire().await.map_err(err)?;
        return tauri::async_runtime::spawn_blocking(move || {
            thumbnails::ensure_back_thumbnail(&src, &dest, size, turn)
        })
        .await
        .map_err(err)?
        .map_err(err);
    }
    // Prefer the most-processed variant so the grid reflects pipeline results.
    let src = if let Some(p) = &img.enhanced_path {
        output_dir.join(p)
    } else if let Some(p) = &img.organized_path {
        output_dir.join(p)
    } else {
        split::scan_path(state, &img).await.map_err(err)?
    };

    let _slot = state.thumb_slots.acquire().await.map_err(err)?;
    tauri::async_runtime::spawn_blocking(move || thumbnails::ensure_thumbnail(&src, &dest, size))
        .await
        .map_err(err)?
        .map_err(err)
}

/// Whether the photo as it is now looks like a colour negative: for a hint in the
/// restore panel. It reads the thumbnail, so it is quick and sees what the grid
/// shows (a negative that was turned into a positive is not one any more).
#[tauri::command]
pub async fn looks_like_negative(state: State<'_, AppState>, id: i64) -> CmdResult<bool> {
    let bytes = thumbnail_bytes(state.inner(), id).await?;
    tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<bool> {
        let img = image::load_from_memory(&bytes)?.into_rgb8();
        Ok(crate::negative::looks_like_colour_negative(&img))
    })
    .await
    .map_err(err)?
    .map_err(err)
}

/// How many bits per channel the filed copy of a photo has, read from the header of
/// the file, for the inspector. `None` for a photo that is not filed.
#[tauri::command]
pub async fn archive_depth(state: State<'_, AppState>, id: i64) -> CmdResult<Option<u8>> {
    let Some(rel) = db::get_image(&state.db, id)
        .await
        .map_err(err)?
        .and_then(|img| img.organized_path)
    else {
        return Ok(None);
    };
    let abs = state.output_dir().join(rel);
    tauri::async_runtime::spawn_blocking(move || imaging::bits_per_channel(&abs).ok())
        .await
        .map_err(err)
}

// ─── Pipeline ─────────────────────────────────────────────────────────────────

/// Take the one slot for a batch and record it. `work_batch` does the work and
/// gives the slot back.
pub(crate) async fn claim_batch(state: &AppState, ids: &[i64], steps: &[String]) -> CmdResult<i64> {
    if ids.is_empty() {
        return Err("No photos selected".into());
    }
    if steps.is_empty() {
        return Err("No steps selected".into());
    }
    if state.running.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("A restore is already running".into());
    }

    let steps_json = serde_json::to_string(steps).map_err(err)?;
    let task_id = db::create_task(&state.db, &steps_json, ids.len() as i64)
        .await
        .map_err(err)?;
    db::add_task_items(&state.db, task_id, ids)
        .await
        .map_err(err)?;

    if !state.try_start(task_id) {
        db::set_task_status(
            &state.db,
            task_id,
            "failed",
            Some("Another task is already running"),
        )
        .await
        .ok();
        return Err("A restore is already running".into());
    }
    Ok(task_id)
}

pub(crate) async fn work_batch(
    state: &AppState,
    task_id: i64,
    ids: Vec<i64>,
    steps: Vec<String>,
    force: bool,
    on_event: &Channel<ProgressEvent>,
) -> CmdResult<TaskOut> {
    let result = pipeline::run(state, task_id, ids, steps, force, on_event).await;
    state.finish();
    if let Err(e) = &result {
        db::set_task_status(&state.db, task_id, "failed", Some(&e.to_string()))
            .await
            .ok();
    }
    result.map_err(err)?;

    let task = db::get_task(&state.db, task_id)
        .await
        .map_err(err)?
        .ok_or("Task missing")?;
    Ok(task.into())
}

#[tauri::command]
pub async fn start_batch(
    state: State<'_, AppState>,
    image_ids: Vec<i64>,
    steps: Vec<String>,
    force: bool,
    on_event: Channel<ProgressEvent>,
) -> CmdResult<TaskOut> {
    let state = state.inner();
    let task_id = claim_batch(state, &image_ids, &steps).await?;
    work_batch(state, task_id, image_ids, steps, force, &on_event).await
}

#[tauri::command]
pub async fn cancel_task(state: State<'_, AppState>, task_id: i64) -> CmdResult<bool> {
    Ok(state.request_cancel(task_id))
}

#[tauri::command]
pub async fn list_tasks(state: State<'_, AppState>) -> CmdResult<Vec<TaskOut>> {
    let tasks = db::list_tasks(&state.db).await.map_err(err)?;
    Ok(tasks.into_iter().map(Into::into).collect())
}

/// The undo stack of one photo: which steps are baked in, which are undone.
#[tauri::command]
pub async fn image_timeline(state: State<'_, AppState>, id: i64) -> CmdResult<ImageTimeline> {
    let pos = db::get_history_pos(&state.db, id).await.map_err(err)?;
    let steps = db::list_snapshots(&state.db, id).await.map_err(err)?;
    let base_available = db::snapshot_path_at(&state.db, id, 0)
        .await
        .map_err(err)?
        .is_some();
    Ok(ImageTimeline {
        pos,
        steps,
        base_available,
    })
}

// ─── Image mutations ──────────────────────────────────────────────────────────

const BUSY: &str = "This photo is being restored right now";
const SPLIT: &str = "This scan was split into separate photos; work on those instead";
const BACK: &str = "This is the back of a print; it can only be turned";

/// The organized copy was just rewritten by hand: drop the stale upscale,
/// re-derive the status and let the thumbnail regenerate.
async fn after_edit(state: &AppState, img: &ImageRecord) -> CmdResult<()> {
    pipeline::drop_enhanced(state, img).await.map_err(err)?;
    db::refresh_status(&state.db, img.id).await.map_err(err)?;
    let _ = std::fs::remove_file(state.thumbnails_dir().join(format!("{}.jpg", img.id)));
    Ok(())
}

/// The caption, the people and the place of a photo: what its filed copy's
/// metadata says.
type Tagged = (Option<String>, People, Option<Place>);

/// What these photos say now, to tell afterwards which of them changed.
async fn tagged(state: &AppState, ids: &[i64]) -> CmdResult<HashMap<i64, Tagged>> {
    let recs = db::fetch_images(&state.db, ids).await.map_err(err)?;
    Ok(recs
        .into_iter()
        .map(|r| {
            let place = r.place();
            (r.id, (r.caption, r.people, place))
        })
        .collect())
}

/// Move the filed copies of these photos to match their current date/folder, and
/// write the metadata again in place for those whose caption, people or place are
/// no longer what `before` says.
async fn refile_ids(state: &AppState, ids: &[i64], before: &HashMap<i64, Tagged>) -> CmdResult<()> {
    for img in db::fetch_images(&state.db, ids).await.map_err(err)? {
        // The running task refiles its own photos when it is done with them.
        if state.is_busy(img.id) {
            continue;
        }
        let retag = before.get(&img.id).is_some_and(|(caption, people, place)| {
            *caption != img.caption || *people != img.people || *place != img.place()
        });
        if let Err(e) = pipeline::refile(state, &img, retag).await {
            log::warn!("refile: image {} failed: {e}", img.id);
        }
    }
    Ok(())
}

/// Write the metadata of these photos' filed copies again, in place: for a change
/// that is not a caption or a person, such as which face is whom.
pub(crate) async fn retag_ids(state: &AppState, ids: &[i64]) -> CmdResult<()> {
    for img in db::fetch_images(&state.db, ids).await.map_err(err)? {
        if state.is_busy(img.id) {
            continue;
        }
        if let Err(e) = pipeline::refile(state, &img, true).await {
            log::warn!("retag: image {} failed: {e}", img.id);
        }
    }
    Ok(())
}

/// The organized copy an edit works on, filed from the scan first if it is not
/// there yet.
async fn working_copy(state: &AppState, img: &ImageRecord) -> CmdResult<PathBuf> {
    if img.parts > 0 {
        return Err(SPLIT.into());
    }
    if img.back_of.is_some() {
        return Err(BACK.into());
    }
    let output_dir = state.output_dir();
    let rel = match img
        .organized_path
        .clone()
        .filter(|r| output_dir.join(r).exists())
    {
        Some(r) => r,
        None => pipeline::do_organize(state, img, &output_dir)
            .await
            .map_err(err)?,
    };
    Ok(output_dir.join(rel))
}

/// Change the pixels of one image's organized copy as one undoable step called `step`.
async fn edit_one(
    state: &AppState,
    img: &ImageRecord,
    step: &str,
    edit: impl FnOnce(&Path) -> anyhow::Result<()> + Send + 'static,
) -> CmdResult<()> {
    let id = img.id;
    let abs = working_copy(state, img).await?;
    // Seed a base snapshot of the state before the edit if the stack is empty.
    snapshots::ensure_base(state, id, &abs).await.map_err(err)?;

    let target = abs.clone();
    let (source, date, caption, people, place) = (
        img.source_path.clone(),
        img.date(),
        img.caption.clone(),
        img.people.clone(),
        img.place(),
    );
    tauri::async_runtime::spawn_blocking(move || {
        edit(&target)?;
        exif::write_provenance(
            &target,
            &source,
            date,
            caption.as_deref(),
            &people,
            place.as_ref(),
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .map_err(err)?
    .map_err(err)?;

    if let Ok((w, h)) = image::image_dimensions(&abs) {
        db::set_image_dimensions(&state.db, id, w as i64, h as i64)
            .await
            .map_err(err)?;
    }
    snapshots::record(state, id, step, &abs)
        .await
        .map_err(err)?;
    db::add_history(&state.db, id, step).await.map_err(err)?;
    after_edit(state, img).await
}

async fn editable(state: &AppState, id: i64) -> CmdResult<ImageRecord> {
    if state.is_busy(id) {
        return Err(BUSY.into());
    }
    db::get_image(&state.db, id)
        .await
        .map_err(err)?
        .ok_or_else(|| "Image not found".into())
}

/// Rotate one image's organized copy 90°.
pub(crate) async fn rotate_one(state: &AppState, id: i64, clockwise: bool) -> CmdResult<()> {
    let img = editable(state, id).await?;
    if img.back_of.is_some() {
        return backs::rotate(state, &img, clockwise).await.map_err(err);
    }
    let step = if clockwise {
        "rotate_right"
    } else {
        "rotate_left"
    };
    edit_one(state, &img, step, move |p| imaging::rotate(p, clockwise)).await
}

/// Mirror one image's organized copy left to right.
pub(crate) async fn mirror_one(state: &AppState, id: i64) -> CmdResult<()> {
    let img = editable(state, id).await?;
    edit_one(state, &img, "mirror", imaging::mirror).await
}

/// Crop and straighten one image's organized copy by hand, as one undoable step.
/// `angle` is in degrees, clockwise; `rect` is in fractions of the turned frame
/// (see `imaging::crop_by_hand`).
pub(crate) async fn crop_one(
    state: &AppState,
    id: i64,
    angle: f64,
    rect: CropRect,
) -> CmdResult<ImageRecord> {
    let img = editable(state, id).await?;
    edit_one(state, &img, pipeline::MANUAL_CROP, move |p| {
        imaging::crop_by_hand(p, angle, rect)
    })
    .await?;
    db::get_image(&state.db, id)
        .await
        .map_err(err)?
        .ok_or_else(|| "Image not found".into())
}

#[tauri::command]
pub async fn bulk_rotate(
    state: State<'_, AppState>,
    ids: Vec<i64>,
    clockwise: bool,
) -> CmdResult<u64> {
    // Isolate per-image failures so one unreadable file doesn't abort the batch
    // and discard the progress already committed to disk.
    let mut n = 0u64;
    for id in ids {
        match rotate_one(state.inner(), id, clockwise).await {
            Ok(()) => n += 1,
            Err(e) => log::warn!("bulk_rotate: image {id} failed: {e}"),
        }
    }
    Ok(n)
}

#[tauri::command]
pub async fn bulk_mirror(state: State<'_, AppState>, ids: Vec<i64>) -> CmdResult<u64> {
    let mut n = 0u64;
    for id in ids {
        match mirror_one(state.inner(), id).await {
            Ok(()) => n += 1,
            Err(e) => log::warn!("bulk_mirror: image {id} failed: {e}"),
        }
    }
    Ok(n)
}

#[tauri::command]
pub async fn manual_crop(
    state: State<'_, AppState>,
    id: i64,
    angle: f64,
    rect: CropRect,
) -> CmdResult<ImageRecord> {
    crop_one(state.inner(), id, angle, rect).await
}

/// The photos the detection finds on a scan, for the split editor to start from.
#[tauri::command]
pub async fn detect_regions(state: State<'_, AppState>, id: i64) -> CmdResult<Detection> {
    split::detect(&state, id).await.map_err(err)
}

/// Split a scan into the photos at `regions`, and return them.
#[tauri::command]
pub async fn split_scan(
    state: State<'_, AppState>,
    id: i64,
    regions: Vec<Region>,
) -> CmdResult<Vec<ImageRecord>> {
    split::split(&state, id, regions).await.map_err(err)
}

/// Put a split scan back together; its photos go.
#[tauri::command]
pub async fn rejoin_scan(state: State<'_, AppState>, id: i64, force: bool) -> CmdResult<Rejoin> {
    split::rejoin(&state, id, force).await.map_err(err)
}

#[tauri::command]
pub async fn update_image(
    state: State<'_, AppState>,
    id: i64,
    year: Option<i64>,
    month: Option<i64>,
    precision: Option<String>,
    title: Option<String>,
    caption: Option<String>,
) -> CmdResult<ImageRecord> {
    let precision = precision
        .as_deref()
        .map_or(Precision::Exact, Precision::parse);
    let before = tagged(state.inner(), &[id]).await?;
    db::update_image_meta(
        &state.db,
        id,
        PhotoDate::new(year, month, precision),
        title,
        caption,
    )
    .await
    .map_err(err)?;
    refile_ids(state.inner(), &[id], &before).await?;
    db::get_image(&state.db, id)
        .await
        .map_err(err)?
        .ok_or_else(|| "Image not found".into())
}

/// Put this date, title and caption on each of the photos; what is `None` stays.
pub(crate) async fn describe(
    state: &AppState,
    ids: &[i64],
    year: Option<i64>,
    month: Option<i64>,
    precision: Precision,
    title: Option<String>,
    caption: Option<String>,
) -> CmdResult<u64> {
    let date = PhotoDate::new(year, month, precision);
    let before = tagged(state, ids).await?;
    let n = db::bulk_update_meta(
        &state.db,
        ids,
        date.year,
        month,
        date.precision,
        title,
        caption,
    )
    .await
    .map_err(err)?;
    refile_ids(state, ids, &before).await?;
    Ok(n)
}

#[tauri::command]
pub async fn bulk_update(
    state: State<'_, AppState>,
    ids: Vec<i64>,
    year: Option<i64>,
    month: Option<i64>,
    precision: Option<String>,
    title: Option<String>,
    caption: Option<String>,
) -> CmdResult<u64> {
    let precision = precision
        .as_deref()
        .map_or(Precision::Exact, Precision::parse);
    describe(state.inner(), &ids, year, month, precision, title, caption).await
}

/// Make `names` the people on a photo, in that order.
#[tauri::command]
pub async fn set_people(
    state: State<'_, AppState>,
    id: i64,
    names: Vec<String>,
) -> CmdResult<ImageRecord> {
    let before = tagged(state.inner(), &[id]).await?;
    people::set(&state.db, id, &names).await.map_err(err)?;
    refile_ids(state.inner(), &[id], &before).await?;
    db::get_image(&state.db, id)
        .await
        .map_err(err)?
        .ok_or_else(|| "Image not found".into())
}

/// Put `names` on each of the photos, after the people already on them.
pub(crate) async fn name_on(state: &AppState, ids: &[i64], names: &[String]) -> CmdResult<()> {
    let before = tagged(state, ids).await?;
    people::add(&state.db, ids, names).await.map_err(err)?;
    refile_ids(state, ids, &before).await
}

#[tauri::command]
pub async fn add_people(
    state: State<'_, AppState>,
    ids: Vec<i64>,
    names: Vec<String>,
) -> CmdResult<u64> {
    name_on(state.inner(), &ids, &names).await?;
    Ok(ids.len() as u64)
}

/// Take `names` off each of the photos.
#[tauri::command]
pub async fn remove_people(
    state: State<'_, AppState>,
    ids: Vec<i64>,
    names: Vec<String>,
) -> CmdResult<u64> {
    let before = tagged(state.inner(), &ids).await?;
    people::remove(&state.db, &ids, &names).await.map_err(err)?;
    refile_ids(state.inner(), &ids, &before).await?;
    Ok(ids.len() as u64)
}

/// Who is on these photos, and on how many of them.
#[tauri::command]
pub async fn people_on(
    state: State<'_, AppState>,
    ids: Vec<i64>,
) -> CmdResult<Vec<FilterCountItem>> {
    people::on_photos(&state.db, &ids).await.map_err(err)
}

/// Spell a person's name differently on every photo. A name somebody else has
/// already merges the two, but only once asked again with `force`.
#[tauri::command]
pub async fn rename_person(
    state: State<'_, AppState>,
    from: String,
    to: String,
    force: bool,
) -> CmdResult<Renamed> {
    let ids = people::photos_of(&state.db, &[from.clone(), to.clone()])
        .await
        .map_err(err)?;
    let before = tagged(state.inner(), &ids).await?;
    let renamed = people::rename(&state.db, &from, &to, force)
        .await
        .map_err(err)?;
    if !renamed.collides {
        refile_ids(state.inner(), &ids, &before).await?;
    }
    Ok(renamed)
}

/// Put each of the photos at `place`, or at none. Photos whose filed copies say
/// something else now are written again, and so are the other photos at the place
/// when what is known of it changed.
pub(crate) async fn put_at(state: &AppState, ids: &[i64], place: Option<&Place>) -> CmdResult<()> {
    let mut all = ids.to_vec();
    if let Some(place) = place {
        all.extend(
            places::photos_at(&state.db, &place.name)
                .await
                .map_err(err)?,
        );
        all.sort_unstable();
        all.dedup();
    }
    let before = tagged(state, &all).await?;
    let changed = places::set(&state.db, ids, place).await.map_err(err)?;
    refile_ids(state, &changed, &before).await
}

/// Make `place` where a photo was taken, or none.
#[tauri::command]
pub async fn set_place(
    state: State<'_, AppState>,
    id: i64,
    place: Option<Place>,
) -> CmdResult<ImageRecord> {
    put_at(state.inner(), &[id], place.as_ref()).await?;
    db::get_image(&state.db, id)
        .await
        .map_err(err)?
        .ok_or_else(|| "Image not found".into())
}

/// Make `place` where each of the photos was taken, or none.
#[tauri::command]
pub async fn bulk_set_place(
    state: State<'_, AppState>,
    ids: Vec<i64>,
    place: Option<Place>,
) -> CmdResult<u64> {
    put_at(state.inner(), &ids, place.as_ref()).await?;
    Ok(ids.len() as u64)
}

/// Where these photos were taken, and at how many of them.
#[tauri::command]
pub async fn places_on(
    state: State<'_, AppState>,
    ids: Vec<i64>,
) -> CmdResult<Vec<FilterCountItem>> {
    places::on_photos(&state.db, &ids).await.map_err(err)
}

/// What to offer for what is typed in the place field: places used before, then
/// towns. The field asking with nothing typed is the first sign that the list of
/// towns is needed: it is unpacked meanwhile, not at the first letter.
#[tauri::command]
pub async fn suggest_places(
    state: State<'_, AppState>,
    query: String,
) -> CmdResult<Vec<Suggestion>> {
    if query.trim().is_empty() {
        tauri::async_runtime::spawn_blocking(gazetteer::warm_up);
    }
    places::suggest(&state.db, &query, 10).await.map_err(err)
}

/// A position as typed or pasted, as latitude and longitude, or none if it
/// is not one.
#[tauri::command]
pub fn parse_position(text: String) -> Option<(f64, f64)> {
    places::parse_coordinates(&text)
}

/// Give a place another position, or none, on every photo there.
#[tauri::command]
pub async fn move_place(
    state: State<'_, AppState>,
    name: String,
    position: Option<(f64, f64)>,
) -> CmdResult<u64> {
    let ids = places::photos_at(&state.db, &name).await.map_err(err)?;
    let before = tagged(state.inner(), &ids).await?;
    let moved = places::move_to(&state.db, &name, position)
        .await
        .map_err(err)?;
    refile_ids(state.inner(), &moved, &before).await?;
    Ok(moved.len() as u64)
}

/// Spell a place's name differently on every photo. A name another place has
/// already merges the two, but only once asked again with `force`.
#[tauri::command]
pub async fn rename_place(
    state: State<'_, AppState>,
    from: String,
    to: String,
    force: bool,
) -> CmdResult<Renamed> {
    let mut ids = places::photos_at(&state.db, &from).await.map_err(err)?;
    ids.extend(places::photos_at(&state.db, &to).await.map_err(err)?);
    ids.sort_unstable();
    ids.dedup();
    let before = tagged(state.inner(), &ids).await?;
    let renamed = places::rename(&state.db, &from, &to, force)
        .await
        .map_err(err)?;
    if !renamed.collides {
        refile_ids(state.inner(), &ids, &before).await?;
    }
    Ok(renamed)
}

/// Remove photos from the library, with the files made from them. A scan that was
/// split goes with its photos, never on its own. The back of a print that goes
/// is a photo of its own again, or goes with it when `with_backs` says so.
pub(crate) async fn delete_photos(
    state: &AppState,
    ids: &[i64],
    with_backs: bool,
) -> CmdResult<u64> {
    let mut ids = ids.to_vec();
    if with_backs {
        let backs = db::backs_of(&state.db, &ids).await.map_err(err)?;
        ids.extend(backs.into_iter().map(|b| b.id));
    }
    ids.sort_unstable();
    ids.dedup();
    if ids.iter().any(|&id| state.is_busy(id)) {
        return Err(BUSY.into());
    }
    let recs = db::fetch_images(&state.db, &ids).await.map_err(err)?;
    if recs.iter().any(|r| r.parts > 0) {
        return Err("A scan that was split goes with its photos: rejoin it first".into());
    }
    backs::drop_copies(state, &recs).await.map_err(err)?;
    split::discard(state, &recs);
    db::delete_images(&state.db, &ids).await.map_err(err)
}

#[tauri::command]
pub async fn bulk_delete(
    state: State<'_, AppState>,
    ids: Vec<i64>,
    with_backs: Option<bool>,
) -> CmdResult<u64> {
    delete_photos(state.inner(), &ids, with_backs.unwrap_or(false)).await
}

/// Make the second photo the back of the first.
#[tauri::command]
pub async fn link_back(
    state: State<'_, AppState>,
    front: i64,
    back: i64,
) -> CmdResult<ImageRecord> {
    backs::link(&state, &[(front, back)])
        .await
        .map_err(err)?
        .pop()
        .ok_or_else(|| "Image not found".into())
}

/// Make every second photo the back of the one before it.
#[tauri::command]
pub async fn pair_backs(state: State<'_, AppState>, ids: Vec<i64>) -> CmdResult<u64> {
    backs::pair(&state, &ids)
        .await
        .map(|n| n as u64)
        .map_err(err)
}

/// The back of a print is a photo of its own again.
#[tauri::command]
pub async fn unlink_back(state: State<'_, AppState>, front: i64) -> CmdResult<ImageRecord> {
    backs::unlink(&state, front).await.map_err(err)
}

/// Move each of the photos to this folder of the archive, or to none.
pub(crate) async fn file_in(
    state: &AppState,
    ids: &[i64],
    folder: Option<String>,
) -> CmdResult<u64> {
    let f = folder
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let n = db::set_folder(&state.db, ids, f.as_deref())
        .await
        .map_err(err)?;
    refile_ids(state, ids, &HashMap::new()).await?;
    Ok(n)
}

#[tauri::command]
pub async fn set_folder(
    state: State<'_, AppState>,
    ids: Vec<i64>,
    folder: Option<String>,
) -> CmdResult<u64> {
    file_in(state.inner(), &ids, folder).await
}

/// Say how these photos came out, or with no mark that they are not checked.
#[tauri::command]
pub async fn set_review(
    state: State<'_, AppState>,
    ids: Vec<i64>,
    review: Option<Review>,
) -> CmdResult<u64> {
    if ids.iter().any(|&id| state.is_busy(id)) {
        return Err(BUSY.into());
    }
    db::set_review(&state.db, &ids, review).await.map_err(err)
}

/// Discard everything made from these scans so they are untouched again.
#[tauri::command]
pub async fn reset_images(state: State<'_, AppState>, ids: Vec<i64>) -> CmdResult<u64> {
    if ids.iter().any(|&id| state.is_busy(id)) {
        return Err(BUSY.into());
    }
    let mut n = 0;
    for img in db::fetch_images(&state.db, &ids).await.map_err(err)? {
        pipeline::reset_image(state.inner(), &img)
            .await
            .map_err(err)?;
        n += 1;
    }
    Ok(n)
}

/// Delete the stored earlier states of these photos to free space; each keeps
/// its file as it is now.
#[tauri::command]
pub async fn clear_history(state: State<'_, AppState>, ids: Vec<i64>) -> CmdResult<u64> {
    if ids.iter().any(|&id| state.is_busy(id)) {
        return Err(BUSY.into());
    }
    let mut n = 0;
    for id in ids {
        snapshots::clear(state.inner(), id).await.map_err(err)?;
        n += 1;
    }
    Ok(n)
}

/// Delete the stored earlier states of every photo marked good.
#[tauri::command]
pub async fn clean_up_good(state: State<'_, AppState>) -> CmdResult<Freed> {
    snapshots::clear_good(state.inner()).await.map_err(err)
}

// ─── Undo / redo (snapshot stack) ──────────────────────────────────────────────

pub(crate) async fn go_to_snapshot(
    state: &AppState,
    id: i64,
    pick: impl FnOnce(i64) -> i64,
) -> CmdResult<ImageRecord> {
    if state.is_busy(id) {
        return Err(BUSY.into());
    }
    let img = db::get_image(&state.db, id)
        .await
        .map_err(err)?
        .ok_or("Image not found")?;
    let rel = img.organized_path.clone().ok_or("Nothing to undo yet")?;
    let output_dir = state.output_dir();
    let abs = output_dir.join(&rel);

    let pos = db::get_history_pos(&state.db, id).await.map_err(err)?;
    let max = db::max_snapshot_seq(&state.db, id).await.map_err(err)?;
    let target = pick(pos);
    if target == pos || target < 0 || target > max {
        // Nothing to do — return the unchanged record.
        return Ok(img);
    }

    if snapshots::restore_to(state, id, target, &abs)
        .await
        .map_err(err)?
    {
        db::set_history_pos(&state.db, id, target)
            .await
            .map_err(err)?;
        db::forget_review(&state.db, id).await.map_err(err)?;
        // The state came back with the date, source and caption it was saved with,
        // and with the faces it had: they are where they were again, or not.
        let regions = crate::faces::regions_of(&state.db, id).await.ok().flatten();
        exif::write_provenance_with(
            &abs,
            &img.source_path,
            img.date(),
            img.caption.as_deref(),
            &img.people,
            img.place().as_ref(),
            regions.as_ref(),
        );
        if let Ok((w, h)) = image::image_dimensions(&abs) {
            db::set_image_dimensions(&state.db, id, w as i64, h as i64)
                .await
                .map_err(err)?;
        }
        db::add_history(&state.db, id, if target > pos { "redo" } else { "undo" })
            .await
            .map_err(err)?;
        after_edit(state, &img).await?;
    }

    db::get_image(&state.db, id)
        .await
        .map_err(err)?
        .ok_or_else(|| "Image not found".into())
}

#[tauri::command]
pub async fn undo_image(state: State<'_, AppState>, id: i64) -> CmdResult<ImageRecord> {
    go_to_snapshot(state.inner(), id, |pos| pos - 1).await
}

#[tauri::command]
pub async fn redo_image(state: State<'_, AppState>, id: i64) -> CmdResult<ImageRecord> {
    go_to_snapshot(state.inner(), id, |pos| pos + 1).await
}

/// Jump straight to one state of a photo's history (0 is the filed copy).
#[tauri::command]
pub async fn go_to_step(state: State<'_, AppState>, id: i64, seq: i64) -> CmdResult<ImageRecord> {
    go_to_snapshot(state.inner(), id, |_| seq).await
}

#[tauri::command]
pub async fn get_variant(
    state: State<'_, AppState>,
    id: i64,
    variant: String,
) -> CmdResult<Response> {
    let img = db::get_image(&state.db, id)
        .await
        .map_err(err)?
        .ok_or("Image not found")?;
    let output_dir = state.output_dir();
    let path = match variant.as_str() {
        "enhanced" => img.enhanced_path.map(|p| output_dir.join(p)),
        "organized" => img.organized_path.map(|p| output_dir.join(p)),
        _ => Some(split::scan_path(&state, &img).await.map_err(err)?),
    }
    .ok_or("Variant not available")?;

    // A back is shown turned the way it is filed.
    let turn = if img.back_of.is_some() { img.turn } else { 0 };
    let bytes =
        tauri::async_runtime::spawn_blocking(move || imaging::displayable_turned(&path, turn))
            .await
            .map_err(err)?
            .map_err(err)?;
    Ok(Response::new(bytes))
}

// ─── Duplicates ───────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn scan_duplicates(state: State<'_, AppState>) -> CmdResult<usize> {
    use rayon::prelude::*;

    let source = state.source_dir().ok_or("No source folder selected")?;
    let output = state.output_dir();
    let pending = db::images_without_phash(&state.db).await.map_err(err)?;
    let mut done = 0;
    // Hash on every core, a slice at a time so progress survives an interruption.
    for chunk in pending.chunks(256) {
        let (chunk, source, output) = (chunk.to_vec(), source.clone(), output.clone());
        let hashes = tauri::async_runtime::spawn_blocking(move || {
            chunk
                .into_par_iter()
                .filter_map(|(id, rel, base)| {
                    let path = match base {
                        Some(base) => output.join(base),
                        None => source.join(rel),
                    };
                    hash::phash(&path).ok().map(|h| (id, h))
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(err)?;
        db::set_phashes(&state.db, &hashes).await.map_err(err)?;
        done += hashes.len();
    }
    Ok(done)
}

/// Group look-alikes. `rows` come best quality first, and so does each group.
fn group_duplicates(rows: Vec<(i64, String)>, threshold: u32) -> Vec<(Vec<i64>, i64)> {
    let rows: Vec<_> = rows
        .into_iter()
        .filter_map(|(id, h)| hash::decode(&h).map(|h| (id, h)))
        .collect();
    let mut used = vec![false; rows.len()];
    let mut groups = Vec::new();
    for i in 0..rows.len() {
        if used[i] {
            continue;
        }
        let mut ids = vec![rows[i].0];
        let mut max_dist = 0u32;
        for j in (i + 1)..rows.len() {
            if used[j] {
                continue;
            }
            let d = rows[i].1.dist(&rows[j].1);
            if d <= threshold {
                ids.push(rows[j].0);
                used[j] = true;
                max_dist = max_dist.max(d);
            }
        }
        if ids.len() > 1 {
            used[i] = true;
            groups.push((ids, max_dist as i64));
        }
    }
    groups
}

#[tauri::command]
pub async fn find_duplicates(
    state: State<'_, AppState>,
    threshold: i64,
) -> CmdResult<Vec<DuplicateGroup>> {
    let rows = db::images_with_phash(&state.db).await.map_err(err)?;
    let groups = tauri::async_runtime::spawn_blocking(move || {
        group_duplicates(rows, threshold.max(0) as u32)
    })
    .await
    .map_err(err)?;
    let mut out = Vec::with_capacity(groups.len());
    for (ids, distance) in groups {
        let mut images = db::fetch_images(&state.db, &ids).await.map_err(err)?;
        images.sort_by_key(|i| ids.iter().position(|&id| id == i.id));
        out.push(DuplicateGroup { images, distance });
    }
    Ok(out)
}

/// Which scans were never filed, and which archive files are missing or damaged.
#[tauri::command]
pub async fn check_archive(
    state: State<'_, AppState>,
    on_event: Channel<ProgressEvent>,
) -> CmdResult<check::Report> {
    check::run(state.inner(), &on_event).await.map_err(err)
}

// ─── Settings ─────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn pick_output_folder(
    app: AppHandle,
    state: State<'_, AppState>,
) -> CmdResult<Option<AppSettings>> {
    let Some(file) = app.dialog().file().blocking_pick_folder() else {
        log::info!("pick_output_folder: dialog cancelled");
        return Ok(None);
    };
    log::info!("pick_output_folder: selected {file:?}");
    let path = file.into_path().map_err(err)?;
    {
        let mut s = state.settings.lock().unwrap();
        s.output_dir = Some(path.clone());
    }
    db::set_setting(&state.db, "output_dir", &path.to_string_lossy())
        .await
        .map_err(err)?;
    Ok(Some(state.settings_dto()))
}

/// Change the settings that are given. The archive format applies to photos
/// filed from now on; `convertible_photos` lists the ones it leaves behind.
#[tauri::command]
pub async fn update_settings(
    state: State<'_, AppState>,
    thumbnail_size: Option<u32>,
    archive_format: Option<String>,
) -> CmdResult<AppSettings> {
    if let Some(size) = thumbnail_size.map(|s| s.clamp(100, 1000)) {
        let changed = {
            let mut s = state.settings.lock().unwrap();
            let changed = s.thumbnail_size != size;
            s.thumbnail_size = size;
            changed
        };
        if changed {
            // Cached thumbnails were made at the old size; let them regenerate.
            let dir = state.thumbnails_dir();
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::create_dir_all(&dir);
        }
        db::set_setting(&state.db, "thumbnail_size", &size.to_string())
            .await
            .map_err(err)?;
    }
    if let Some(format) = archive_format.as_deref().map(ArchiveFormat::parse) {
        // A batch decides the format of each photo as it gets to it.
        if state.running.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("Wait for the running restore to finish".into());
        }
        state.settings.lock().unwrap().archive_format = format;
        db::set_setting(&state.db, "archive_format", format.as_str())
            .await
            .map_err(err)?;
    }
    Ok(state.settings_dto())
}

/// The filed photos that are not in the archive format of the settings.
#[tauri::command]
pub async fn convertible_photos(state: State<'_, AppState>) -> CmdResult<Vec<i64>> {
    let format = state.archive_format();
    let filed = db::filed_photos(&state.db).await.map_err(err)?;
    Ok(filed
        .into_iter()
        .filter(|(_, path)| ArchiveFormat::of(Path::new(path)) != format)
        .map(|(id, _)| id)
        .collect())
}

// ─── ML models ────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn list_models(state: State<'_, AppState>) -> CmdResult<Vec<ModelStatus>> {
    Ok(ml::statuses(&state.models_dir()))
}

#[tauri::command]
pub async fn models_dir(state: State<'_, AppState>) -> CmdResult<String> {
    Ok(state.models_dir().to_string_lossy().into_owned())
}

// ─── Diagnostics ───────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn log_dir(app: AppHandle) -> CmdResult<String> {
    let dir = app.path().app_log_dir().map_err(err)?;
    Ok(dir.to_string_lossy().into_owned())
}

#[tauri::command]
pub async fn open_log_dir(app: AppHandle) -> CmdResult<()> {
    let dir = app.path().app_log_dir().map_err(err)?;
    let _ = std::fs::create_dir_all(&dir);
    app.opener()
        .open_path(dir.to_string_lossy().into_owned(), None::<&str>)
        .map_err(err)
}

#[tauri::command]
pub async fn open_output_dir(app: AppHandle, state: State<'_, AppState>) -> CmdResult<()> {
    let dir = state.output_dir();
    let organized = dir.join("organized");
    let target = if organized.is_dir() { organized } else { dir };
    let _ = std::fs::create_dir_all(&target);
    app.opener()
        .open_path(target.to_string_lossy().into_owned(), None::<&str>)
        .map_err(err)
}

/// Show a photo's best existing file in the system file manager.
#[tauri::command]
pub async fn reveal_image(app: AppHandle, state: State<'_, AppState>, id: i64) -> CmdResult<()> {
    let img = db::get_image(&state.db, id)
        .await
        .map_err(err)?
        .ok_or("Image not found")?;
    let output_dir = state.output_dir();
    let path = [&img.enhanced_path, &img.organized_path]
        .into_iter()
        .flatten()
        .map(|p| output_dir.join(p))
        .find(|p| p.exists());
    let path = match path {
        Some(p) => p,
        None => split::original(&state, &img).await.map_err(err)?,
    };
    app.opener().reveal_item_in_dir(path).map_err(err)
}

#[tauri::command]
pub async fn download_models(
    state: State<'_, AppState>,
    keys: Option<Vec<String>>,
    on_event: Channel<ModelEvent>,
) -> CmdResult<()> {
    let model_dir = state.models_dir();
    tauri::async_runtime::spawn_blocking(move || {
        ml::download_models(&model_dir, keys.as_deref(), &on_event);
    })
    .await
    .map_err(err)
}
