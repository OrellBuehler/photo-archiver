//! Per-image undo/redo stack. Each snapshot is a full copy of the organized
//! file at a point in time, in the format it had then, stored under
//! `<output>/.snapshots/<image_id>/<seq>.<ext>`. `images.history_pos` points at
//! the currently-active seq.
//!
//! Snapshotting is best-effort: a failed file copy simply skips that snapshot
//! rather than failing the surrounding pipeline step.

use std::path::Path;

use anyhow::Result;

use crate::db;
use crate::imaging::{keeps_depth, open_oriented_photo, save_photo, verify, ArchiveFormat};
use crate::models::Freed;
use crate::pipeline::COLORIZE_SKIPPED;
use crate::state::AppState;

fn snap_rel(image_id: i64, seq: i64, organized_abs: &Path) -> String {
    let ext = ArchiveFormat::of(organized_abs).ext();
    format!(".snapshots/{image_id}/{seq}.{ext}")
}

fn copy_into(output_dir: &Path, rel: &str, src: &Path) -> bool {
    let abs = output_dir.join(rel);
    if let Some(parent) = abs.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::copy(src, &abs).is_ok()
}

/// Reset the stack to a single base snapshot (`seq 0`) of the current organized
/// file. Called whenever the organized copy is (re)created from source.
pub async fn reset(state: &AppState, image_id: i64, organized_abs: &Path) -> Result<()> {
    let output_dir = state.output_dir();
    for p in db::take_all_snapshots(&state.db, image_id)
        .await
        .unwrap_or_default()
    {
        let _ = std::fs::remove_file(output_dir.join(p));
    }
    let rel = snap_rel(image_id, 0, organized_abs);
    if copy_into(&output_dir, &rel, organized_abs) {
        db::add_snapshot(&state.db, image_id, 0, "base", &rel).await?;
    }
    db::set_history_pos(&state.db, image_id, 0).await?;
    Ok(())
}

/// Ensure a base snapshot exists for an image whose organized copy predates the
/// snapshot feature, seeding `seq 0` from `organized_abs` if the stack is empty.
pub async fn ensure_base(state: &AppState, image_id: i64, organized_abs: &Path) -> Result<()> {
    if db::max_snapshot_seq(&state.db, image_id).await? < 0 {
        reset(state, image_id, organized_abs).await?;
        return Ok(());
    }
    // After "clear history" the current state has no stored copy; store one so
    // the step about to run can be undone.
    let pos = db::get_history_pos(&state.db, image_id).await?;
    if db::snapshot_path_at(&state.db, image_id, pos)
        .await?
        .is_none()
    {
        let rel = snap_rel(image_id, pos, organized_abs);
        if copy_into(&state.output_dir(), &rel, organized_abs) {
            db::set_snapshot_path(&state.db, image_id, pos, &rel).await?;
        }
    }
    Ok(())
}

/// Delete every stored state of an image, keeping only the file as it is now.
/// The step labels stay so the photo keeps its status. Returns the bytes freed.
pub async fn clear(state: &AppState, image_id: i64) -> Result<u64> {
    let output_dir = state.output_dir();
    let pos = db::get_history_pos(&state.db, image_id).await?;
    let mut paths = db::take_snapshots_after(&state.db, image_id, pos).await?;
    paths.extend(db::clear_snapshot_paths(&state.db, image_id).await?);
    let mut freed = 0;
    for p in paths {
        let abs = output_dir.join(p);
        let len = std::fs::metadata(&abs).map_or(0, |m| m.len());
        if std::fs::remove_file(&abs).is_ok() {
            freed += len;
        }
    }
    let _ = std::fs::remove_dir(output_dir.join(format!(".snapshots/{image_id}")));
    Ok(freed)
}

/// `clear` every photo that is marked good. One whose archive copy is gone or
/// damaged keeps its stored states: they may be all that is left of it.
pub async fn clear_good(state: &AppState) -> Result<Freed> {
    let output_dir = state.output_dir();
    let mut total = Freed::default();
    for (id, rel) in db::good_with_snapshots(&state.db).await? {
        if state.is_busy(id) {
            continue;
        }
        let abs = output_dir.join(&rel);
        let checked = tauri::async_runtime::spawn_blocking(move || verify(&abs)).await;
        if let Err(e) = checked.map_err(anyhow::Error::from).and_then(|r| r) {
            log::warn!("the undo copies of image {id} stay, {rel} is missing or damaged: {e}");
            continue;
        }
        // It may have been edited, and so lost the mark, while the copy was read.
        if state.is_busy(id) || !db::is_good(&state.db, id).await? {
            continue;
        }
        total.bytes += clear(state, id).await?;
        total.photos += 1;
    }
    if total.photos > 0 {
        log::info!(
            "deleted the undo copies of {} good photos, {} bytes",
            total.photos,
            total.bytes
        );
    }
    Ok(total)
}

/// Append a snapshot of the current organized file as the new tip, discarding
/// any redo branch above the current position. The file is a new result, so what
/// its check came to before no longer holds.
pub async fn record(
    state: &AppState,
    image_id: i64,
    label: &str,
    organized_abs: &Path,
) -> Result<()> {
    if label != COLORIZE_SKIPPED {
        db::forget_review(&state.db, image_id).await?;
    }
    let output_dir = state.output_dir();
    let pos = db::get_history_pos(&state.db, image_id).await?;
    for p in db::take_snapshots_after(&state.db, image_id, pos)
        .await
        .unwrap_or_default()
    {
        let _ = std::fs::remove_file(output_dir.join(p));
    }
    let next = pos + 1;
    let rel = snap_rel(image_id, next, organized_abs);
    if copy_into(&output_dir, &rel, organized_abs) {
        db::add_snapshot(&state.db, image_id, next, label, &rel).await?;
        db::set_history_pos(&state.db, image_id, next).await?;
    }
    Ok(())
}

/// Restore the organized file to the snapshot at `seq`, returning whether it
/// succeeded. A snapshot in another format than the file now has (the archive
/// was converted since) is written again in the file's format. The caller is
/// responsible for updating `history_pos`.
pub async fn restore_to(
    state: &AppState,
    image_id: i64,
    seq: i64,
    organized_abs: &Path,
) -> Result<bool> {
    let output_dir = state.output_dir();
    let Some(rel) = db::snapshot_path_at(&state.db, image_id, seq).await? else {
        return Ok(false);
    };
    let src = output_dir.join(rel);
    if !src.exists() {
        return Ok(false);
    }
    if ArchiveFormat::of(&src) == ArchiveFormat::of(organized_abs) {
        std::fs::copy(&src, organized_abs)?;
    } else {
        let to = organized_abs.to_path_buf();
        tauri::async_runtime::spawn_blocking(move || {
            let deep = keeps_depth(ArchiveFormat::of(&to));
            save_photo(&open_oriented_photo(&src, deep)?, &to)
        })
        .await??;
    }
    Ok(true)
}
