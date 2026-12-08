//! The commands behind the faces: finding them, and what is known about them.

use tauri::State;

use crate::faces::{self, Overview, Todo};
use crate::state::AppState;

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
