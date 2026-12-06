use std::path::Path;

use anyhow::Result;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{QueryBuilder, Sqlite, SqlitePool};

use crate::dates::{PhotoDate, Precision};
use crate::models::{
    FilterCountItem, FilterCounts, ImageFilters, ImageRecord, TaskRecord, TimelineStep,
};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS images (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  source_path TEXT NOT NULL UNIQUE,
  filename TEXT NOT NULL,
  scan_id TEXT,
  file_size INTEGER,
  width INTEGER,
  height INTEGER,
  year INTEGER,
  month INTEGER,
  title TEXT,
  status TEXT NOT NULL DEFAULT 'new',
  organized_path TEXT,
  enhanced_path TEXT,
  thumbnail_path TEXT,
  phash TEXT,
  created_at TEXT NOT NULL DEFAULT (datetime('now')),
  updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS tasks (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  status TEXT NOT NULL DEFAULT 'pending',
  steps TEXT NOT NULL,
  total_images INTEGER NOT NULL DEFAULT 0,
  completed_images INTEGER NOT NULL DEFAULT 0,
  failed_images INTEGER NOT NULL DEFAULT 0,
  error_message TEXT,
  created_at TEXT NOT NULL DEFAULT (datetime('now')),
  started_at TEXT,
  completed_at TEXT
);

CREATE TABLE IF NOT EXISTS task_items (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
  image_id INTEGER NOT NULL REFERENCES images(id) ON DELETE CASCADE,
  status TEXT NOT NULL DEFAULT 'pending',
  current_step TEXT,
  error_message TEXT,
  started_at TEXT,
  completed_at TEXT
);

CREATE TABLE IF NOT EXISTS image_history (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  image_id INTEGER NOT NULL REFERENCES images(id) ON DELETE CASCADE,
  step TEXT NOT NULL,
  created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS image_snapshots (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  image_id INTEGER NOT NULL REFERENCES images(id) ON DELETE CASCADE,
  seq INTEGER NOT NULL,
  label TEXT NOT NULL,
  path TEXT NOT NULL,
  created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS idx_snapshots_image ON image_snapshots(image_id, seq);
"#;

/// Idempotent upgrades for databases created by older versions. SQLite errors
/// on a duplicate column, which we deliberately ignore.
const MIGRATIONS: &[&str] = &[
    "ALTER TABLE images ADD COLUMN folder TEXT",
    "ALTER TABLE images ADD COLUMN history_pos INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE images ADD COLUMN error TEXT",
    // How sure the date is: exact, circa (around the year) or decade (year = its first).
    "ALTER TABLE images ADD COLUMN date_precision TEXT NOT NULL DEFAULT 'exact'",
    // Statuses are now new → organized (filed) → restored, plus failed.
    "UPDATE images SET status = 'new' WHERE status = 'source'",
    "UPDATE images SET status = 'restored' WHERE status = 'enhanced'",
    "UPDATE images SET status = 'restored' WHERE status = 'organized' AND EXISTS (
       SELECT 1 FROM image_snapshots s WHERE s.image_id = images.id AND s.seq > 0
         AND s.seq <= images.history_pos
         AND s.label NOT IN ('base', 'rotate_left', 'rotate_right', 'orient', 'auto_orient'))",
    "CREATE INDEX IF NOT EXISTS idx_images_status ON images(status)",
    "CREATE INDEX IF NOT EXISTS idx_images_date ON images(year, month)",
    "CREATE INDEX IF NOT EXISTS idx_images_folder ON images(folder)",
    "CREATE INDEX IF NOT EXISTS idx_history_image ON image_history(image_id, step)",
    "CREATE INDEX IF NOT EXISTS idx_task_items ON task_items(task_id, image_id)",
    // A task still marked as running was cut off when the app closed.
    "UPDATE tasks SET status = 'failed', error_message = 'Interrupted: the app was closed',
       completed_at = datetime('now') WHERE status IN ('running', 'pending')",
];

pub async fn init_pool(data_dir: &Path) -> Result<SqlitePool> {
    let db_path = data_dir.join("photo-archiver.db");
    let opts = SqliteConnectOptions::new()
        .filename(&db_path)
        .create_if_missing(true)
        // WAL lets the grid keep reading while a restore writes.
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(std::time::Duration::from_secs(15));
    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(opts)
        .await?;
    sqlx::query(SCHEMA).execute(&pool).await?;
    for stmt in MIGRATIONS {
        // Ignore "duplicate column" on databases that already have the column.
        let _ = sqlx::query(*stmt).execute(&pool).await;
    }
    Ok(pool)
}

pub async fn get_setting(pool: &SqlitePool, key: &str) -> Result<Option<String>> {
    let row: Option<(String,)> = sqlx::query_as("SELECT value FROM settings WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|r| r.0))
}

pub async fn set_setting(pool: &SqlitePool, key: &str, value: &str) -> Result<()> {
    sqlx::query("INSERT INTO settings (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
        .bind(key)
        .bind(value)
        .execute(pool)
        .await?;
    Ok(())
}

fn apply_filters(qb: &mut QueryBuilder<Sqlite>, f: &ImageFilters) {
    qb.push(" WHERE 1 = 1");
    if f.year_unknown {
        qb.push(" AND year IS NULL");
    } else if let Some(y) = f.year {
        qb.push(" AND year = ")
            .push_bind(y)
            .push(" AND date_precision <> 'decade'");
    } else if let Some(d) = f.decade {
        qb.push(" AND year = ")
            .push_bind(d)
            .push(" AND date_precision = 'decade'");
    }
    if let Some(m) = f.month {
        qb.push(" AND month = ").push_bind(m);
    }
    if let Some(s) = &f.status {
        qb.push(" AND status = ").push_bind(s.clone());
    }
    if let Some(folder) = &f.folder {
        qb.push(" AND folder = ").push_bind(folder.clone());
    }
    if let Some(step) = &f.step {
        qb.push(
            " AND EXISTS (SELECT 1 FROM image_history h WHERE h.image_id = images.id AND h.step = ",
        )
        .push_bind(step.clone())
        .push(")");
    }
    if let Some(q) = f
        .search
        .as_ref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        let like = format!("%{}%", q.replace('%', "\\%").replace('_', "\\_"));
        qb.push(" AND (filename LIKE ")
            .push_bind(like.clone())
            .push(" ESCAPE '\\'")
            .push(" OR title LIKE ")
            .push_bind(like.clone())
            .push(" ESCAPE '\\'")
            .push(" OR scan_id LIKE ")
            .push_bind(like.clone())
            .push(" ESCAPE '\\'")
            .push(" OR source_path LIKE ")
            .push_bind(like)
            .push(" ESCAPE '\\'")
            .push(")");
    }
}

/// Listing order. Undated photos always come last, and a decade comes after
/// the other photos of its first year.
fn order_by(f: &ImageFilters) -> &'static str {
    match f.sort.as_deref() {
        Some("oldest") => {
            " ORDER BY year IS NULL, year ASC, month IS NULL, month ASC, date_precision = 'decade', filename ASC"
        }
        Some("changed") => " ORDER BY updated_at DESC, id DESC",
        Some("name") => " ORDER BY filename ASC, id ASC",
        _ => " ORDER BY year IS NULL, year DESC, month IS NULL, month DESC, date_precision = 'decade', filename ASC",
    }
}

pub async fn list_images(
    pool: &SqlitePool,
    f: &ImageFilters,
    page: i64,
    per_page: i64,
) -> Result<(Vec<ImageRecord>, i64)> {
    let mut count_qb = QueryBuilder::new("SELECT COUNT(*) FROM images");
    apply_filters(&mut count_qb, f);
    let total: i64 = count_qb.build_query_scalar().fetch_one(pool).await?;

    let offset = (page - 1).max(0) * per_page;
    let mut qb = QueryBuilder::new("SELECT * FROM images");
    apply_filters(&mut qb, f);
    qb.push(order_by(f));
    qb.push(" LIMIT ").push_bind(per_page);
    qb.push(" OFFSET ").push_bind(offset);
    let images = qb.build_query_as::<ImageRecord>().fetch_all(pool).await?;

    Ok((images, total))
}

/// Every id matching the filters, in listing order.
pub async fn list_image_ids(pool: &SqlitePool, f: &ImageFilters) -> Result<Vec<i64>> {
    let mut qb = QueryBuilder::new("SELECT id FROM images");
    apply_filters(&mut qb, f);
    qb.push(order_by(f));
    Ok(qb.build_query_scalar().fetch_all(pool).await?)
}

pub async fn get_image(pool: &SqlitePool, id: i64) -> Result<Option<ImageRecord>> {
    let rec = sqlx::query_as::<_, ImageRecord>("SELECT * FROM images WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(rec)
}

pub async fn image_stats(pool: &SqlitePool, f: &ImageFilters) -> Result<FilterCounts> {
    // Years: every distinct year across the library (a circa date counts for
    // its year, a decade is its own `1970s` entry), plus an "unknown" bucket.
    let mut years: Vec<FilterCountItem> = sqlx::query_as::<_, (i64, i64, i64)>(
        "SELECT year, date_precision = 'decade' AS decade, COUNT(*) FROM images
         WHERE year IS NOT NULL GROUP BY year, decade ORDER BY year DESC, decade",
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(y, decade, c)| FilterCountItem {
        value: if decade == 1 {
            format!("{y}s")
        } else {
            y.to_string()
        },
        count: c,
    })
    .collect();
    let unknown: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM images WHERE year IS NULL")
        .fetch_one(pool)
        .await?;
    if unknown > 0 {
        years.push(FilterCountItem {
            value: "unknown".into(),
            count: unknown,
        });
    }

    // Months: only relevant within a selected year.
    let months: Vec<FilterCountItem> = if let Some(y) = f.year {
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT month, COUNT(*) FROM images WHERE year = ? AND month IS NOT NULL GROUP BY month ORDER BY month",
        )
        .bind(y)
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|(m, c)| FilterCountItem { value: m.to_string(), count: c })
        .collect()
    } else {
        Vec::new()
    };

    let statuses: Vec<FilterCountItem> =
        sqlx::query_as::<_, (String, i64)>("SELECT status, COUNT(*) FROM images GROUP BY status")
            .fetch_all(pool)
            .await?
            .into_iter()
            .map(|(s, c)| FilterCountItem { value: s, count: c })
            .collect();

    let steps: Vec<FilterCountItem> = sqlx::query_as::<_, (String, i64)>(
        "SELECT step, COUNT(DISTINCT image_id) FROM image_history GROUP BY step ORDER BY step",
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(s, c)| FilterCountItem { value: s, count: c })
    .collect();

    let folders: Vec<FilterCountItem> = sqlx::query_as::<_, (String, i64)>(
        "SELECT folder, COUNT(*) FROM images WHERE folder IS NOT NULL AND folder <> '' GROUP BY folder ORDER BY folder",
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(s, c)| FilterCountItem { value: s, count: c })
    .collect();

    let mut total_qb = QueryBuilder::new("SELECT COUNT(*) FROM images");
    apply_filters(&mut total_qb, f);
    let total: i64 = total_qb.build_query_scalar().fetch_one(pool).await?;

    Ok(FilterCounts {
        years,
        months,
        statuses,
        steps,
        folders,
        total,
    })
}

// ─── Tasks ────────────────────────────────────────────────────────────────────

pub async fn create_task(pool: &SqlitePool, steps_json: &str, total: i64) -> Result<i64> {
    let id =
        sqlx::query("INSERT INTO tasks (status, steps, total_images) VALUES ('pending', ?, ?)")
            .bind(steps_json)
            .bind(total)
            .execute(pool)
            .await?
            .last_insert_rowid();
    Ok(id)
}

pub async fn add_task_items(pool: &SqlitePool, task_id: i64, image_ids: &[i64]) -> Result<()> {
    let mut tx = pool.begin().await?;
    for id in image_ids {
        sqlx::query("INSERT INTO task_items (task_id, image_id) VALUES (?, ?)")
            .bind(task_id)
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub async fn list_tasks(pool: &SqlitePool) -> Result<Vec<TaskRecord>> {
    Ok(
        sqlx::query_as::<_, TaskRecord>("SELECT * FROM tasks ORDER BY id DESC LIMIT 50")
            .fetch_all(pool)
            .await?,
    )
}

pub async fn get_task(pool: &SqlitePool, id: i64) -> Result<Option<TaskRecord>> {
    Ok(
        sqlx::query_as::<_, TaskRecord>("SELECT * FROM tasks WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?,
    )
}

pub async fn set_task_status(
    pool: &SqlitePool,
    id: i64,
    status: &str,
    error: Option<&str>,
) -> Result<()> {
    match status {
        "running" => {
            sqlx::query("UPDATE tasks SET status = ?, started_at = datetime('now') WHERE id = ?")
                .bind(status)
                .bind(id)
                .execute(pool)
                .await?;
        }
        "completed" | "failed" | "cancelled" => {
            sqlx::query(
                "UPDATE tasks SET status = ?, error_message = ?, completed_at = datetime('now') WHERE id = ?",
            )
            .bind(status)
            .bind(error)
            .bind(id)
            .execute(pool)
            .await?;
        }
        _ => {
            sqlx::query("UPDATE tasks SET status = ? WHERE id = ?")
                .bind(status)
                .bind(id)
                .execute(pool)
                .await?;
        }
    }
    Ok(())
}

pub async fn update_task_counts(
    pool: &SqlitePool,
    id: i64,
    completed: i64,
    failed: i64,
) -> Result<()> {
    sqlx::query("UPDATE tasks SET completed_images = ?, failed_images = ? WHERE id = ?")
        .bind(completed)
        .bind(failed)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn set_task_item(
    pool: &SqlitePool,
    task_id: i64,
    image_id: i64,
    status: &str,
    current_step: Option<&str>,
    error: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "UPDATE task_items SET status = ?, current_step = ?, error_message = ? WHERE task_id = ? AND image_id = ?",
    )
    .bind(status)
    .bind(current_step)
    .bind(error)
    .bind(task_id)
    .bind(image_id)
    .execute(pool)
    .await?;
    Ok(())
}

// ─── History & image mutations ────────────────────────────────────────────────

pub async fn add_history(pool: &SqlitePool, image_id: i64, step: &str) -> Result<()> {
    sqlx::query("INSERT INTO image_history (image_id, step) VALUES (?, ?)")
        .bind(image_id)
        .bind(step)
        .execute(pool)
        .await?;
    Ok(())
}

/// Derive the status from what exists on disk and in the undo stack, and
/// clear any earlier failure: new → organized (filed) → restored.
pub async fn refresh_status(pool: &SqlitePool, id: i64) -> Result<()> {
    // Rotation-only snapshot labels don't count as restoration.
    sqlx::query(
        "UPDATE images SET error = NULL, updated_at = datetime('now'), status = CASE
           WHEN organized_path IS NULL THEN 'new'
           WHEN enhanced_path IS NOT NULL OR EXISTS (
             SELECT 1 FROM image_snapshots s WHERE s.image_id = images.id AND s.seq > 0
               AND s.seq <= images.history_pos
               AND s.label NOT IN ('base', 'rotate_left', 'rotate_right', 'orient', 'auto_orient'))
             THEN 'restored'
           ELSE 'organized' END
         WHERE id = ?",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_image_failed(pool: &SqlitePool, id: i64, error: &str) -> Result<()> {
    sqlx::query(
        "UPDATE images SET status = 'failed', error = ?, updated_at = datetime('now') WHERE id = ?",
    )
    .bind(error)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Forget an image's output files: back to an untouched scan.
pub async fn clear_image_files(pool: &SqlitePool, id: i64) -> Result<()> {
    sqlx::query(
        "UPDATE images SET organized_path = NULL, enhanced_path = NULL, history_pos = 0,
           status = 'new', error = NULL, updated_at = datetime('now') WHERE id = ?",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_image_paths(
    pool: &SqlitePool,
    id: i64,
    organized: &str,
    enhanced: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "UPDATE images SET organized_path = ?, enhanced_path = ?, updated_at = datetime('now') WHERE id = ?",
    )
    .bind(organized)
    .bind(enhanced)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_image_organized(pool: &SqlitePool, id: i64, path: &str) -> Result<()> {
    sqlx::query("UPDATE images SET organized_path = ?, updated_at = datetime('now') WHERE id = ?")
        .bind(path)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn set_image_enhanced(pool: &SqlitePool, id: i64, path: &str) -> Result<()> {
    sqlx::query("UPDATE images SET enhanced_path = ?, updated_at = datetime('now') WHERE id = ?")
        .bind(path)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn clear_image_enhanced(pool: &SqlitePool, id: i64) -> Result<()> {
    sqlx::query(
        "UPDATE images SET enhanced_path = NULL, updated_at = datetime('now') WHERE id = ?",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_image_dimensions(pool: &SqlitePool, id: i64, w: i64, h: i64) -> Result<()> {
    sqlx::query(
        "UPDATE images SET width = ?, height = ?, updated_at = datetime('now') WHERE id = ?",
    )
    .bind(w)
    .bind(h)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn update_image_meta(
    pool: &SqlitePool,
    id: i64,
    date: PhotoDate,
    title: Option<String>,
) -> Result<()> {
    sqlx::query(
        "UPDATE images SET year = ?, month = ?, date_precision = ?, title = ?,
           updated_at = datetime('now') WHERE id = ?",
    )
    .bind(date.year)
    .bind(date.month)
    .bind(date.precision.as_str())
    .bind(title)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Change only what is given. A `year` brings its `precision` along, and a
/// circa or decade date has no month, so any month is cleared. A month on its
/// own leaves the rough dates alone.
pub async fn bulk_update_meta(
    pool: &SqlitePool,
    ids: &[i64],
    year: Option<i64>,
    month: Option<i64>,
    precision: Precision,
    title: Option<String>,
) -> Result<u64> {
    if ids.is_empty() || (year.is_none() && month.is_none() && title.is_none()) {
        return Ok(0);
    }
    let mut qb = QueryBuilder::new("UPDATE images SET updated_at = datetime('now')");
    match (year, month) {
        (Some(y), month) => {
            qb.push(", year = ").push_bind(y);
            qb.push(", date_precision = ").push_bind(precision.as_str());
            if precision != Precision::Exact {
                qb.push(", month = NULL");
            } else if let Some(m) = month {
                qb.push(", month = ").push_bind(m);
            }
        }
        (None, Some(m)) => {
            qb.push(", month = CASE WHEN date_precision = 'exact' THEN ")
                .push_bind(m)
                .push(" ELSE month END");
        }
        (None, None) => {}
    }
    if let Some(t) = title {
        qb.push(", title = ").push_bind(t);
    }
    qb.push(" WHERE id IN (");
    let mut sep = qb.separated(", ");
    for id in ids {
        sep.push_bind(*id);
    }
    qb.push(")");
    let res = qb.build().execute(pool).await?;
    Ok(res.rows_affected())
}

pub async fn fetch_images(pool: &SqlitePool, ids: &[i64]) -> Result<Vec<ImageRecord>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut qb = QueryBuilder::new("SELECT * FROM images WHERE id IN (");
    let mut sep = qb.separated(", ");
    for id in ids {
        sep.push_bind(*id);
    }
    qb.push(")");
    Ok(qb.build_query_as::<ImageRecord>().fetch_all(pool).await?)
}

pub async fn delete_images(pool: &SqlitePool, ids: &[i64]) -> Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    let mut qb = QueryBuilder::new("DELETE FROM images WHERE id IN (");
    let mut sep = qb.separated(", ");
    for id in ids {
        sep.push_bind(*id);
    }
    qb.push(")");
    let res = qb.build().execute(pool).await?;
    Ok(res.rows_affected())
}

pub async fn images_without_phash(pool: &SqlitePool) -> Result<Vec<(i64, String)>> {
    Ok(
        sqlx::query_as::<_, (i64, String)>(
            "SELECT id, source_path FROM images WHERE phash IS NULL",
        )
        .fetch_all(pool)
        .await?,
    )
}

pub async fn set_phashes(pool: &SqlitePool, hashes: &[(i64, String)]) -> Result<()> {
    let mut tx = pool.begin().await?;
    for (id, phash) in hashes {
        sqlx::query("UPDATE images SET phash = ? WHERE id = ?")
            .bind(phash)
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Hashed images, best quality (largest) first.
pub async fn images_with_phash(pool: &SqlitePool) -> Result<Vec<(i64, String)>> {
    Ok(sqlx::query_as::<_, (i64, String)>(
        "SELECT id, phash FROM images WHERE phash IS NOT NULL
         ORDER BY COALESCE(width * height, 0) DESC, COALESCE(file_size, 0) DESC, id",
    )
    .fetch_all(pool)
    .await?)
}

// ─── Folder / album assignment ─────────────────────────────────────────────────

pub async fn set_folder(pool: &SqlitePool, ids: &[i64], folder: Option<&str>) -> Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    let mut qb = QueryBuilder::new("UPDATE images SET updated_at = datetime('now'), folder = ");
    qb.push_bind(folder.map(|s| s.to_string()));
    qb.push(" WHERE id IN (");
    let mut sep = qb.separated(", ");
    for id in ids {
        sep.push_bind(*id);
    }
    qb.push(")");
    Ok(qb.build().execute(pool).await?.rows_affected())
}

// ─── Snapshots (undo / redo) ───────────────────────────────────────────────────

pub async fn get_history_pos(pool: &SqlitePool, image_id: i64) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT history_pos FROM images WHERE id = ?")
            .bind(image_id)
            .fetch_optional(pool)
            .await?
            .unwrap_or(0),
    )
}

pub async fn set_history_pos(pool: &SqlitePool, image_id: i64, pos: i64) -> Result<()> {
    sqlx::query("UPDATE images SET history_pos = ? WHERE id = ?")
        .bind(pos)
        .bind(image_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn add_snapshot(
    pool: &SqlitePool,
    image_id: i64,
    seq: i64,
    label: &str,
    path: &str,
) -> Result<()> {
    sqlx::query("INSERT INTO image_snapshots (image_id, seq, label, path) VALUES (?, ?, ?, ?)")
        .bind(image_id)
        .bind(seq)
        .bind(label)
        .bind(path)
        .execute(pool)
        .await?;
    Ok(())
}

/// The undo stack above the base copy, oldest first.
pub async fn list_snapshots(pool: &SqlitePool, image_id: i64) -> Result<Vec<TimelineStep>> {
    Ok(sqlx::query_as::<_, TimelineStep>(
        "SELECT seq, label, created_at, path != '' AS available FROM image_snapshots WHERE image_id = ? AND seq > 0 ORDER BY seq",
    )
    .bind(image_id)
    .fetch_all(pool)
    .await?)
}

/// Steps currently baked into the organized copy (undone ones excluded).
pub async fn applied_steps(pool: &SqlitePool, image_id: i64) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT s.label FROM image_snapshots s JOIN images i ON i.id = s.image_id
         WHERE s.image_id = ? AND s.seq > 0 AND s.seq <= i.history_pos ORDER BY s.seq",
    )
    .bind(image_id)
    .fetch_all(pool)
    .await?)
}

pub async fn snapshot_path_at(
    pool: &SqlitePool,
    image_id: i64,
    seq: i64,
) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT path FROM image_snapshots WHERE image_id = ? AND seq = ? AND path != ''",
    )
    .bind(image_id)
    .bind(seq)
    .fetch_optional(pool)
    .await?)
}

pub async fn max_snapshot_seq(pool: &SqlitePool, image_id: i64) -> Result<i64> {
    Ok(sqlx::query_scalar::<_, Option<i64>>(
        "SELECT MAX(seq) FROM image_snapshots WHERE image_id = ?",
    )
    .bind(image_id)
    .fetch_one(pool)
    .await?
    .unwrap_or(-1))
}

/// Delete snapshot rows with `seq > pos` (the redo branch) and return their
/// stored paths so the caller can remove the files.
pub async fn take_snapshots_after(
    pool: &SqlitePool,
    image_id: i64,
    pos: i64,
) -> Result<Vec<String>> {
    let paths: Vec<String> = sqlx::query_scalar(
        "SELECT path FROM image_snapshots WHERE image_id = ? AND seq > ? AND path != ''",
    )
    .bind(image_id)
    .bind(pos)
    .fetch_all(pool)
    .await?;
    sqlx::query("DELETE FROM image_snapshots WHERE image_id = ? AND seq > ?")
        .bind(image_id)
        .bind(pos)
        .execute(pool)
        .await?;
    Ok(paths)
}

/// Delete every snapshot row for an image and return their paths.
pub async fn take_all_snapshots(pool: &SqlitePool, image_id: i64) -> Result<Vec<String>> {
    let paths: Vec<String> =
        sqlx::query_scalar("SELECT path FROM image_snapshots WHERE image_id = ? AND path != ''")
            .bind(image_id)
            .fetch_all(pool)
            .await?;
    sqlx::query("DELETE FROM image_snapshots WHERE image_id = ?")
        .bind(image_id)
        .execute(pool)
        .await?;
    Ok(paths)
}

/// Forget where the remaining snapshots are stored (the rows stay, since the
/// status and the skip-if-done logic read their labels) and return the paths
/// so the caller can remove the files.
pub async fn clear_snapshot_paths(pool: &SqlitePool, image_id: i64) -> Result<Vec<String>> {
    let paths: Vec<String> =
        sqlx::query_scalar("SELECT path FROM image_snapshots WHERE image_id = ? AND path != ''")
            .bind(image_id)
            .fetch_all(pool)
            .await?;
    sqlx::query("UPDATE image_snapshots SET path = '' WHERE image_id = ?")
        .bind(image_id)
        .execute(pool)
        .await?;
    Ok(paths)
}

pub async fn set_snapshot_path(
    pool: &SqlitePool,
    image_id: i64,
    seq: i64,
    path: &str,
) -> Result<()> {
    sqlx::query("UPDATE image_snapshots SET path = ? WHERE image_id = ? AND seq = ?")
        .bind(path)
        .bind(image_id)
        .bind(seq)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_follows_files_and_undo_stack() {
        let dir = std::env::temp_dir().join(format!("pa_db_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        tauri::async_runtime::block_on(async {
            let pool = init_pool(&dir).await.unwrap();
            sqlx::query("INSERT INTO images (source_path, filename) VALUES ('a.jpg', 'a.jpg')")
                .execute(&pool)
                .await
                .unwrap();
            let status = || async { get_image(&pool, 1).await.unwrap().unwrap().status };
            assert_eq!(status().await, "new");

            set_image_organized(&pool, 1, "organized/unsorted/a_1.jpg")
                .await
                .unwrap();
            add_snapshot(&pool, 1, 0, "base", ".snapshots/1/0.jpg")
                .await
                .unwrap();
            add_snapshot(&pool, 1, 1, "rotate_left", ".snapshots/1/1.jpg")
                .await
                .unwrap();
            set_history_pos(&pool, 1, 1).await.unwrap();
            refresh_status(&pool, 1).await.unwrap();
            assert_eq!(status().await, "organized");

            add_snapshot(&pool, 1, 2, "crop", ".snapshots/1/2.jpg")
                .await
                .unwrap();
            set_history_pos(&pool, 1, 2).await.unwrap();
            refresh_status(&pool, 1).await.unwrap();
            assert_eq!(status().await, "restored");
            assert_eq!(
                applied_steps(&pool, 1).await.unwrap(),
                ["rotate_left", "crop"]
            );

            // Clearing the history frees the files but keeps status and steps.
            assert_eq!(clear_snapshot_paths(&pool, 1).await.unwrap().len(), 3);
            refresh_status(&pool, 1).await.unwrap();
            assert_eq!(status().await, "restored");
            assert_eq!(
                applied_steps(&pool, 1).await.unwrap(),
                ["rotate_left", "crop"]
            );
            assert!(snapshot_path_at(&pool, 1, 1).await.unwrap().is_none());
            assert!(list_snapshots(&pool, 1)
                .await
                .unwrap()
                .iter()
                .all(|s| !s.available));

            // Undoing the crop leaves it on the stack but no longer applied.
            set_history_pos(&pool, 1, 1).await.unwrap();
            set_image_failed(&pool, 1, "boom").await.unwrap();
            assert_eq!(status().await, "failed");
            refresh_status(&pool, 1).await.unwrap();
            assert_eq!(status().await, "organized");
            assert_eq!(applied_steps(&pool, 1).await.unwrap(), ["rotate_left"]);
            assert_eq!(list_snapshots(&pool, 1).await.unwrap().len(), 2);

            clear_image_files(&pool, 1).await.unwrap();
            assert_eq!(status().await, "new");
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pa_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn add(
        pool: &SqlitePool,
        name: &str,
        year: Option<i64>,
        month: Option<i64>,
        precision: Precision,
    ) -> i64 {
        sqlx::query(
            "INSERT INTO images (source_path, filename, year, month, date_precision)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(name)
        .bind(name)
        .bind(year)
        .bind(month)
        .bind(precision.as_str())
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn dates_of(pool: &SqlitePool, ids: &[i64]) -> Vec<(Option<i64>, Option<i64>, String)> {
        let mut out = Vec::new();
        for &id in ids {
            let img = get_image(pool, id).await.unwrap().unwrap();
            out.push((img.year, img.month, img.date_precision));
        }
        out
    }

    #[test]
    fn an_older_database_gains_the_precision_column() {
        let dir = scratch_dir("db_migrate");
        tauri::async_runtime::block_on(async {
            // A library as an earlier version left it: no `date_precision` yet.
            let opts = SqliteConnectOptions::new()
                .filename(dir.join("photo-archiver.db"))
                .create_if_missing(true);
            let old = SqlitePool::connect_with(opts).await.unwrap();
            sqlx::query(SCHEMA).execute(&old).await.unwrap();
            sqlx::query(
                "INSERT INTO images (source_path, filename, year, month, title) VALUES
                 ('1978/a.jpg', 'a.jpg', 1978, 6, 'Oma'), ('b.jpg', 'b.jpg', NULL, NULL, NULL)",
            )
            .execute(&old)
            .await
            .unwrap();
            assert!(sqlx::query("SELECT date_precision FROM images")
                .fetch_all(&old)
                .await
                .is_err());
            old.close().await;

            for _ in 0..2 {
                let pool = init_pool(&dir).await.unwrap();
                let rows: Vec<(i64, Option<i64>, Option<i64>, String)> = sqlx::query_as(
                    "SELECT id, year, month, date_precision FROM images ORDER BY id",
                )
                .fetch_all(&pool)
                .await
                .unwrap();
                assert_eq!(
                    rows,
                    [
                        (1, Some(1978), Some(6), "exact".to_string()),
                        (2, None, None, "exact".to_string()),
                    ]
                );
                let a = get_image(&pool, 1).await.unwrap().unwrap();
                assert_eq!(
                    (a.title.as_deref(), a.date().precision),
                    (Some("Oma"), Precision::Exact)
                );
                pool.close().await;
            }
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rough_dates_sit_under_their_year_and_decade() {
        let dir = scratch_dir("db_rough");
        tauri::async_runtime::block_on(async {
            let pool = init_pool(&dir).await.unwrap();
            let (exact, circa, decade) = (Precision::Exact, Precision::Circa, Precision::Decade);
            let jun75 = add(&pool, "a.jpg", Some(1975), Some(6), exact).await;
            let y75 = add(&pool, "b.jpg", Some(1975), None, exact).await;
            let c75 = add(&pool, "c.jpg", Some(1975), None, circa).await;
            let d70 = add(&pool, "d.jpg", Some(1970), None, decade).await;
            let d70b = add(&pool, "e.jpg", Some(1970), None, decade).await;
            let y70 = add(&pool, "f.jpg", Some(1970), None, exact).await;
            let y80 = add(&pool, "g.jpg", Some(1980), None, exact).await;
            let none = add(&pool, "h.jpg", None, None, exact).await;

            let ids = |f: ImageFilters| {
                let pool = &pool;
                async move {
                    let mut ids = list_image_ids(pool, &f).await.unwrap();
                    ids.sort();
                    ids
                }
            };
            // A circa date belongs to its year, a decade only to its own entry.
            let in_year = |y| {
                ids(ImageFilters {
                    year: Some(y),
                    ..Default::default()
                })
            };
            assert_eq!(in_year(1975).await, [jun75, y75, c75]);
            assert_eq!(in_year(1970).await, [y70]);
            let in_decade = ids(ImageFilters {
                decade: Some(1970),
                ..Default::default()
            });
            assert_eq!(in_decade.await, [d70, d70b]);
            // "Needs a date" holds only what has no year at all.
            let undated = ids(ImageFilters {
                year_unknown: true,
                ..Default::default()
            });
            assert_eq!(undated.await, [none]);

            let counts = image_stats(&pool, &ImageFilters::default()).await.unwrap();
            let years: Vec<_> = counts
                .years
                .iter()
                .map(|y| (y.value.as_str(), y.count))
                .collect();
            assert_eq!(
                years,
                [
                    ("1980", 1),
                    ("1975", 3),
                    ("1970", 1),
                    ("1970s", 2),
                    ("unknown", 1)
                ]
            );
            let in_1975 = ImageFilters {
                year: Some(1975),
                ..Default::default()
            };
            let months = image_stats(&pool, &in_1975).await.unwrap().months;
            assert_eq!(
                months
                    .iter()
                    .map(|m| (m.value.as_str(), m.count))
                    .collect::<Vec<_>>(),
                [("6", 1)]
            );

            // Newest first: months, then the year as a whole, circa among them, a decade last.
            let all = ImageFilters::default();
            assert_eq!(
                list_image_ids(&pool, &all).await.unwrap(),
                [y80, jun75, y75, c75, y70, d70, d70b, none]
            );
            let oldest = ImageFilters {
                sort: Some("oldest".into()),
                ..Default::default()
            };
            assert_eq!(
                list_image_ids(&pool, &oldest).await.unwrap(),
                [y70, d70, d70b, jun75, y75, c75, y80, none]
            );
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn editing_dates_keeps_rough_ones_consistent() {
        let dir = scratch_dir("db_edit");
        tauri::async_runtime::block_on(async {
            let pool = init_pool(&dir).await.unwrap();
            let x = add(&pool, "x.jpg", Some(1978), Some(6), Precision::Exact).await;
            let y = add(&pool, "y.jpg", Some(1975), None, Precision::Circa).await;
            let z = add(&pool, "z.jpg", Some(1970), None, Precision::Decade).await;
            let all = [x, y, z];
            let row = |y, m, p: &str| (Some(y), m, p.to_string());

            // A month on its own only means something for an exact date.
            bulk_update_meta(&pool, &all, None, Some(9), Precision::Exact, None)
                .await
                .unwrap();
            assert_eq!(
                dates_of(&pool, &all).await,
                [
                    row(1978, Some(9), "exact"),
                    row(1975, None, "circa"),
                    row(1970, None, "decade")
                ]
            );

            // A rough date replaces the month and the precision along with the year.
            let n = bulk_update_meta(&pool, &all, Some(1960), Some(2), Precision::Decade, None)
                .await
                .unwrap();
            assert_eq!(n, 3);
            assert_eq!(
                dates_of(&pool, &all).await,
                vec![row(1960, None, "decade"); 3]
            );

            bulk_update_meta(&pool, &[x], Some(1990), Some(3), Precision::Exact, None)
                .await
                .unwrap();
            bulk_update_meta(
                &pool,
                &[y],
                Some(1991),
                None,
                Precision::Exact,
                Some("Opa".into()),
            )
            .await
            .unwrap();
            assert_eq!(
                dates_of(&pool, &all).await,
                [
                    row(1990, Some(3), "exact"),
                    row(1991, None, "exact"),
                    row(1960, None, "decade")
                ]
            );
            assert_eq!(
                get_image(&pool, y).await.unwrap().unwrap().title.as_deref(),
                Some("Opa")
            );

            // A new year without a month leaves an exact date's month alone, as before.
            bulk_update_meta(&pool, &[x], Some(1992), None, Precision::Exact, None)
                .await
                .unwrap();
            assert_eq!(dates_of(&pool, &[x]).await, [row(1992, Some(3), "exact")]);

            // Nothing to change, nothing touched.
            assert_eq!(
                bulk_update_meta(&pool, &all, None, None, Precision::Exact, None)
                    .await
                    .unwrap(),
                0
            );

            // One photo at a time: everything is set, the precision included.
            let rough = PhotoDate::new(Some(1975), Some(6), Precision::Circa);
            update_image_meta(&pool, x, rough, Some("Strand".into()))
                .await
                .unwrap();
            assert_eq!(dates_of(&pool, &[x]).await, [row(1975, None, "circa")]);
            update_image_meta(&pool, x, PhotoDate::new(None, None, Precision::Exact), None)
                .await
                .unwrap();
            assert_eq!(
                dates_of(&pool, &[x]).await,
                [(None, None, "exact".to_string())]
            );
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
