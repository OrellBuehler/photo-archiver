//! The commands behind the faces: finding them, and what is known about them.

use tauri::ipc::{Channel, Response};
use tauri::State;

use crate::faces::{self, Overview, PhotoFaces, Todo};
use crate::grouping::{self, FaceGroup};
use crate::matching::{self, Suggestion};
use crate::models::{ImageRecord, ProgressEvent, TaskOut};
use crate::state::AppState;
use crate::{commands, db, people};

type CmdResult<T> = Result<T, String>;

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// What the faces come to: photos looked at, faces found, faces with a name.
#[tauri::command]
pub async fn face_overview(state: State<'_, AppState>) -> CmdResult<Overview> {
    faces::overview(&state.db).await.map_err(err)
}

/// The photos to look at for faces: new ones, and ones edited since. `ids` limits
/// it to those photos.
#[tauri::command]
pub async fn faces_todo(state: State<'_, AppState>, ids: Option<Vec<i64>>) -> CmdResult<Todo> {
    faces::todo(&state.db, ids.as_deref()).await.map_err(err)
}

/// Delete every face and every embedding, and take the face regions out of the
/// archive copies they were written into. The names on photos stay.
#[tauri::command]
pub async fn forget_faces(state: State<'_, AppState>) -> CmdResult<u64> {
    let named = faces::named_photos(&state.db).await.map_err(err)?;
    let n = faces::forget_all(&state.db).await.map_err(err)?;
    commands::retag_ids(state.inner(), &named).await?;
    Ok(n)
}

/// The names the faces of a photo suggest, the surest first.
#[tauri::command]
pub async fn suggest_names(state: State<'_, AppState>, id: i64) -> CmdResult<Vec<Suggestion>> {
    matching::suggest(&state.db, id).await.map_err(err)
}

/// Say that this face of a photo is `name`: the person is put on the photo, if
/// they are not on it yet, and linked to the face. The photo's archive copy says
/// so, with the face as a region.
#[tauri::command]
pub async fn name_face(
    state: State<'_, AppState>,
    id: i64,
    face_id: i64,
    name: String,
) -> CmdResult<ImageRecord> {
    people::add(&state.db, &[id], std::slice::from_ref(&name))
        .await
        .map_err(err)?;
    faces::link(&state.db, id, face_id, &name)
        .await
        .map_err(err)?;
    commands::retag_ids(state.inner(), &[id]).await?;
    db::get_image(&state.db, id)
        .await
        .map_err(err)?
        .ok_or_else(|| "Image not found".into())
}

/// Take the name off a face. The person stays on the photo.
#[tauri::command]
pub async fn unname_face(state: State<'_, AppState>, id: i64, face_id: i64) -> CmdResult<()> {
    faces::unlink(&state.db, id, face_id).await.map_err(err)?;
    commands::retag_ids(state.inner(), &[id]).await
}

/// The faces nobody has named, in groups that look like one person each, the
/// largest first; with `ignored`, the faces set aside as not being a person.
#[tauri::command]
pub async fn face_groups(state: State<'_, AppState>, ignored: bool) -> CmdResult<Vec<FaceGroup>> {
    grouping::build(&state.db, ignored).await.map_err(err)
}

/// A small picture of a face, JPEG.
#[tauri::command]
pub async fn get_face_crop(state: State<'_, AppState>, id: i64) -> CmdResult<Response> {
    Ok(Response::new(
        faces::crop_of(&state, id).await.map_err(err)?,
    ))
}

/// Set these faces aside as not being a person, or take them back.
#[tauri::command]
pub async fn ignore_faces(
    state: State<'_, AppState>,
    faces: Vec<i64>,
    ignored: bool,
) -> CmdResult<()> {
    faces::set_ignored(&state.db, &faces, ignored)
        .await
        .map_err(err)
}

/// Say that these faces are `name`: the person is put on each of their photos and
/// linked to the face, as a task that can be stopped.
#[tauri::command]
pub async fn name_faces(
    state: State<'_, AppState>,
    name: String,
    faces: Vec<i64>,
    on_event: Channel<ProgressEvent>,
) -> CmdResult<TaskOut> {
    let name = people::normalise(&[name])
        .pop()
        .ok_or("Type a name for them")?;
    let work = grouping::naming_work(&state.db, &faces)
        .await
        .map_err(err)?;
    if work.is_empty() {
        return Err("None of these faces can be named any more".into());
    }
    if state.running.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("A restore is already running".into());
    }
    let steps = serde_json::to_string(&[grouping::NAME_FACES]).map_err(err)?;
    let task_id = db::create_task(&state.db, &steps, work.len() as i64)
        .await
        .map_err(err)?;
    let images: Vec<i64> = work.iter().map(|w| w.0).collect();
    db::add_task_items(&state.db, task_id, &images)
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
    let result = grouping::name_faces(state.inner(), task_id, &name, &work, &on_event).await;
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

/// The faces of one photo, to draw on its archive copy: none when the photo was
/// edited since they were found.
#[tauri::command]
pub async fn photo_faces(state: State<'_, AppState>, id: i64) -> CmdResult<PhotoFaces> {
    faces::of_photo(&state.db, id).await.map_err(err)
}
