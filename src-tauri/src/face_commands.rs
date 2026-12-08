//! The commands behind the faces: finding them, and what is known about them.

use tauri::State;

use crate::faces::{self, Overview, Todo};
use crate::matching::{self, Suggestion};
use crate::models::ImageRecord;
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

/// Delete every face and every embedding. The names on photos stay.
#[tauri::command]
pub async fn forget_faces(state: State<'_, AppState>) -> CmdResult<u64> {
    faces::forget_all(&state.db).await.map_err(err)
}

/// The names the faces of a photo suggest, the surest first.
#[tauri::command]
pub async fn suggest_names(state: State<'_, AppState>, id: i64) -> CmdResult<Vec<Suggestion>> {
    matching::suggest(&state.db, id).await.map_err(err)
}

/// Say that this face of a photo is `name`: the person is put on the photo, if
/// they are not on it yet, and linked to the face.
#[tauri::command]
pub async fn name_face(
    state: State<'_, AppState>,
    id: i64,
    face_id: i64,
    name: String,
) -> CmdResult<ImageRecord> {
    let before = commands::tagged(state.inner(), &[id]).await?;
    people::add(&state.db, &[id], std::slice::from_ref(&name))
        .await
        .map_err(err)?;
    faces::link(&state.db, id, face_id, &name)
        .await
        .map_err(err)?;
    commands::refile_ids(state.inner(), &[id], &before).await?;
    db::get_image(&state.db, id)
        .await
        .map_err(err)?
        .ok_or_else(|| "Image not found".into())
}

/// Take the name off a face. The person stays on the photo.
#[tauri::command]
pub async fn unname_face(state: State<'_, AppState>, id: i64, face_id: i64) -> CmdResult<()> {
    faces::unlink(&state.db, id, face_id).await.map_err(err)
}
