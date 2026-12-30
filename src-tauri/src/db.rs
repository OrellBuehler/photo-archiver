use std::path::Path;

use anyhow::Result;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{QueryBuilder, Sqlite, SqlitePool};

use crate::dates::{PhotoDate, Precision};
use crate::models::{
    FilterCountItem, FilterCounts, ImageFilters, ImageRecord, Review, TaskRecord, TimelineStep,
};
use crate::people;
use crate::places::{self, Place};

pub(crate) const SCHEMA: &str = r#"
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
         AND s.label NOT IN ('base', 'rotate_left', 'rotate_right', 'mirror', 'orient', 'auto_orient', 'colorize_skipped'))",
    "CREATE INDEX IF NOT EXISTS idx_images_status ON images(status)",
    "CREATE INDEX IF NOT EXISTS idx_images_date ON images(year, month)",
    "CREATE INDEX IF NOT EXISTS idx_images_folder ON images(folder)",
    "CREATE INDEX IF NOT EXISTS idx_history_image ON image_history(image_id, step)",
    "CREATE INDEX IF NOT EXISTS idx_task_items ON task_items(task_id, image_id)",
    // A scan with several photos is split into photos of its own. Each keeps the
    // scan it came from, its place on it and a cut-out that stands in for a scan
    // file; the scan is split for as long as photos point at it.
    "ALTER TABLE images ADD COLUMN parent_id INTEGER REFERENCES images(id)",
    "ALTER TABLE images ADD COLUMN split_index INTEGER",
    "ALTER TABLE images ADD COLUMN split_region TEXT",
    "ALTER TABLE images ADD COLUMN base_path TEXT",
    "CREATE INDEX IF NOT EXISTS idx_images_parent ON images(parent_id)",
    // What the photo shows, in a few sentences; it travels in the archive copy's metadata.
    "ALTER TABLE images ADD COLUMN caption TEXT",
    // The people on photos. A person is one row, found again by the folded form of
    // the name (see `people::key`); `name` is the spelling shown.
    "CREATE TABLE IF NOT EXISTS people (
       id INTEGER PRIMARY KEY AUTOINCREMENT,
       key TEXT NOT NULL UNIQUE,
       name TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS image_people (
       image_id INTEGER NOT NULL REFERENCES images(id) ON DELETE CASCADE,
       person_id INTEGER NOT NULL REFERENCES people(id) ON DELETE CASCADE,
       PRIMARY KEY (image_id, person_id))",
    "CREATE INDEX IF NOT EXISTS idx_image_people_person ON image_people(person_id)",
    // The back of a print is a scan of its own that points at its front, turned
    // by `turn` quarter turns clockwise. A photo has at most one back.
    "ALTER TABLE images ADD COLUMN back_of INTEGER REFERENCES images(id) ON DELETE SET NULL",
    "ALTER TABLE images ADD COLUMN turn INTEGER NOT NULL DEFAULT 0",
    "CREATE UNIQUE INDEX IF NOT EXISTS idx_images_back_of ON images(back_of) WHERE back_of IS NOT NULL",
    // A task still marked as running was cut off when the app closed.
    "UPDATE tasks SET status = 'failed', error_message = 'Interrupted: the app was closed',
       completed_at = datetime('now') WHERE status IN ('running', 'pending')",
    // Where photos were taken. A place is one row, found again by the folded form of
    // its name (see `places::key`); `name` is the spelling shown and `search` what
    // the search box looks in. Its position and the town it was picked from are
    // optional, and belong to the place, so every photo there has them.
    "CREATE TABLE IF NOT EXISTS places (
       id INTEGER PRIMARY KEY AUTOINCREMENT,
       key TEXT NOT NULL UNIQUE,
       name TEXT NOT NULL,
       search TEXT NOT NULL,
       lat REAL,
       lon REAL,
       city TEXT,
       state TEXT,
       country TEXT)",
    "ALTER TABLE images ADD COLUMN place_id INTEGER REFERENCES places(id) ON DELETE SET NULL",
    "CREATE INDEX IF NOT EXISTS idx_images_place ON images(place_id)",
    // The faces on photos (see `faces`). A box is in fractions of the archive copy, upright.
    // `embedding` is what the recognition network says about the face: 512 f32, little-endian.
    // `person_id` is the name the user, or a naming of a whole group, linked to the face.
    "CREATE TABLE IF NOT EXISTS faces (
       id INTEGER PRIMARY KEY AUTOINCREMENT,
       image_id INTEGER NOT NULL REFERENCES images(id) ON DELETE CASCADE,
       x REAL NOT NULL, y REAL NOT NULL, w REAL NOT NULL, h REAL NOT NULL,
       score REAL NOT NULL,
       usable INTEGER NOT NULL DEFAULT 1,
       embedding BLOB NOT NULL,
       person_id INTEGER REFERENCES people(id) ON DELETE SET NULL,
       ignored INTEGER NOT NULL DEFAULT 0)",
    "CREATE INDEX IF NOT EXISTS idx_faces_image ON faces(image_id)",
    "CREATE INDEX IF NOT EXISTS idx_faces_person ON faces(person_id)",
    // That a photo was looked at for faces, and on which geometry of its archive copy.
    "CREATE TABLE IF NOT EXISTS face_scans (
       image_id INTEGER PRIMARY KEY REFERENCES images(id) ON DELETE CASCADE,
       token TEXT NOT NULL,
       width INTEGER NOT NULL,
       height INTEGER NOT NULL)",
    // A small picture of each face, to show it in lists.
    "CREATE TABLE IF NOT EXISTS face_crops (
       face_id INTEGER PRIMARY KEY REFERENCES faces(id) ON DELETE CASCADE,
       jpeg BLOB NOT NULL)",
    // What the check of a photo as it is now came to: good or redo, or not checked yet.
    "ALTER TABLE images ADD COLUMN review TEXT",
];

/// True for a scan that was split: the photos cut from it stand in for it.
/// (A macro, not a constant, so it can be joined into a static query.)
macro_rules! is_split {
    () => {
        "EXISTS (SELECT 1 FROM images c WHERE c.parent_id = images.id)"
    };
}

/// True for a photo that is left out of every list and count: a scan that was
/// split, and the back of a print, which is reached from its front.
macro_rules! hidden {
    () => {
        concat!("(", is_split!(), " OR images.back_of IS NOT NULL)")
    };
}

/// True for a filed photo nobody has checked. One that failed is not a result yet.
macro_rules! unchecked {
    () => {
        "(images.review IS NULL AND images.organized_path IS NOT NULL AND images.status <> 'failed')"
    };
}

/// Every photo with the number of photos cut from it, the scan that is its back,
/// its people, joined into one text (see `people::People`), and its place.
macro_rules! select_image {
    () => {
        "SELECT images.*,
           (SELECT COUNT(*) FROM images c WHERE c.parent_id = images.id) AS parts,
           (SELECT b.id FROM images b WHERE b.back_of = images.id) AS back_id,
           (SELECT group_concat(p.name, char(31) ORDER BY ip.rowid)
              FROM image_people ip JOIN people p ON p.id = ip.person_id
              WHERE ip.image_id = images.id) AS people,
           (SELECT name FROM places WHERE id = images.place_id) AS place,
           (SELECT lat FROM places WHERE id = images.place_id) AS place_lat,
           (SELECT lon FROM places WHERE id = images.place_id) AS place_lon,
           (SELECT city FROM places WHERE id = images.place_id) AS place_city,
           (SELECT state FROM places WHERE id = images.place_id) AS place_state,
           (SELECT country FROM places WHERE id = images.place_id) AS place_country
         FROM images"
    };
}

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
    // One connection for all of it: another one that had looked at the tables
    // before they changed would prepare queries against the old columns.
    let mut conn = pool.acquire().await?;
    sqlx::query(SCHEMA).execute(&mut *conn).await?;
    for stmt in MIGRATIONS {
        // Ignore "duplicate column" on databases that already have the column.
        let _ = sqlx::query(*stmt).execute(&mut *conn).await;
    }
    drop(conn);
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
    // A split scan is only listed on its own: its photos are what is left to do.
    // A back is only reached from its front.
    if f.split {
        qb.push(" AND ").push(is_split!());
    } else {
        qb.push(" AND NOT ").push(hidden!());
    }
    if let Some(p) = f.parent {
        qb.push(" AND parent_id = ").push_bind(p);
    }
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
    match f.review.as_deref() {
        Some("todo") => {
            qb.push(" AND ").push(unchecked!());
        }
        Some(mark) => {
            qb.push(" AND review = ").push_bind(mark.to_string());
        }
        None => {}
    }
    if let Some(ids) = &f.ids {
        // One value however many photos: a query takes a limited number of them.
        qb.push(" AND images.id IN (SELECT value FROM json_each(")
            .push_bind(serde_json::json!(ids).to_string())
            .push("))");
    }
    if let Some(folder) = &f.folder {
        qb.push(" AND folder = ").push_bind(folder.clone());
    }
    if let Some(person) = f.person.as_deref().map(people::key) {
        qb.push(concat!(
            " AND EXISTS (SELECT 1 FROM image_people ip JOIN people p ON p.id = ip.person_id",
            " WHERE ip.image_id = images.id AND p.key = "
        ))
        .push_bind(person)
        .push(")");
    }
    if let Some(place) = f.place.as_deref().map(places::key) {
        qb.push(" AND images.place_id IN (SELECT id FROM places WHERE key = ")
            .push_bind(place)
            .push(")");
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
        let escape = |s: &str| s.replace('%', "\\%").replace('_', "\\_");
        let like = format!("%{}%", escape(q));
        let people_like = format!("%{}%", escape(&people::key(q)));
        let place_likes: Vec<String> = places::search_keys(q)
            .iter()
            .map(|k| format!("%{}%", escape(k)))
            .collect();
        qb.push(" AND (filename LIKE ")
            .push_bind(like.clone())
            .push(" ESCAPE '\\'")
            .push(" OR title LIKE ")
            .push_bind(like.clone())
            .push(" ESCAPE '\\'")
            .push(" OR caption LIKE ")
            .push_bind(like.clone())
            .push(" ESCAPE '\\'")
            .push(" OR scan_id LIKE ")
            .push_bind(like.clone())
            .push(" ESCAPE '\\'")
            .push(" OR source_path LIKE ")
            .push_bind(like)
            .push(" ESCAPE '\\'")
            .push(concat!(
                " OR EXISTS (SELECT 1 FROM image_people ip JOIN people p ON p.id = ip.person_id",
                " WHERE ip.image_id = images.id AND p.key LIKE "
            ))
            .push_bind(people_like)
            .push(" ESCAPE '\\')");
        for like in place_likes {
            qb.push(" OR images.place_id IN (SELECT id FROM places WHERE search LIKE ")
                .push_bind(like)
                .push(" ESCAPE '\\')");
        }
        qb.push(")");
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
    let mut qb = QueryBuilder::new(select_image!());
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
    let rec = sqlx::query_as::<_, ImageRecord>(concat!(select_image!(), " WHERE id = ?"))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(rec)
}

pub async fn image_stats(pool: &SqlitePool, f: &ImageFilters) -> Result<FilterCounts> {
    // Years: every distinct year across the library (a circa date counts for
    // its year, a decade is its own `1970s` entry), plus an "unknown" bucket.
    let mut years: Vec<FilterCountItem> = sqlx::query_as::<_, (i64, i64, i64)>(concat!(
        "SELECT year, date_precision = 'decade' AS decade, COUNT(*) FROM images
         WHERE year IS NOT NULL AND NOT ",
        hidden!(),
        " GROUP BY year, decade ORDER BY year DESC, decade"
    ))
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
    let unknown: i64 = sqlx::query_scalar(concat!(
        "SELECT COUNT(*) FROM images WHERE year IS NULL AND NOT ",
        hidden!()
    ))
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
        sqlx::query_as::<_, (i64, i64)>(concat!(
            "SELECT month, COUNT(*) FROM images WHERE year = ? AND month IS NOT NULL
             AND NOT ",
            hidden!(),
            " GROUP BY month ORDER BY month"
        ))
        .bind(y)
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|(m, c)| FilterCountItem {
            value: m.to_string(),
            count: c,
        })
        .collect()
    } else {
        Vec::new()
    };

    let statuses: Vec<FilterCountItem> = sqlx::query_as::<_, (String, i64)>(concat!(
        "SELECT status, COUNT(*) FROM images WHERE NOT ",
        hidden!(),
        " GROUP BY status"
    ))
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(s, c)| FilterCountItem { value: s, count: c })
    .collect();

    let reviews: Vec<FilterCountItem> = sqlx::query_as::<_, (String, i64)>(concat!(
        "SELECT COALESCE(review, 'todo') AS mark, COUNT(*) FROM images
         WHERE (review IS NOT NULL OR ",
        unchecked!(),
        ") AND NOT ",
        hidden!(),
        " GROUP BY mark"
    ))
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(s, c)| FilterCountItem { value: s, count: c })
    .collect();

    let steps: Vec<FilterCountItem> = sqlx::query_as::<_, (String, i64)>(concat!(
        "SELECT step, COUNT(DISTINCT image_id) FROM image_history
         JOIN images ON images.id = image_history.image_id
         WHERE NOT ",
        hidden!(),
        " GROUP BY step ORDER BY step"
    ))
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(s, c)| FilterCountItem { value: s, count: c })
    .collect();

    let folders: Vec<FilterCountItem> = sqlx::query_as::<_, (String, i64)>(concat!(
        "SELECT folder, COUNT(*) FROM images WHERE folder IS NOT NULL AND folder <> ''
         AND NOT ",
        hidden!(),
        " GROUP BY folder ORDER BY folder"
    ))
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(s, c)| FilterCountItem { value: s, count: c })
    .collect();

    let people: Vec<FilterCountItem> = sqlx::query_as::<_, (String, i64)>(concat!(
        "SELECT p.name, COUNT(*) AS n FROM image_people ip
         JOIN people p ON p.id = ip.person_id JOIN images ON images.id = ip.image_id
         WHERE NOT ",
        hidden!(),
        " GROUP BY p.id ORDER BY n DESC, p.name"
    ))
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(s, c)| FilterCountItem { value: s, count: c })
    .collect();

    let places: Vec<FilterCountItem> = used_places(pool)
        .await?
        .into_iter()
        .map(|(place, count)| FilterCountItem {
            value: place.name,
            count,
        })
        .collect();

    let mut total_qb = QueryBuilder::new("SELECT COUNT(*) FROM images");
    apply_filters(&mut total_qb, f);
    let total: i64 = total_qb.build_query_scalar().fetch_one(pool).await?;
    let split_scans: i64 =
        sqlx::query_scalar(concat!("SELECT COUNT(*) FROM images WHERE ", is_split!()))
            .fetch_one(pool)
            .await?;

    Ok(FilterCounts {
        years,
        months,
        statuses,
        reviews,
        steps,
        folders,
        people,
        places,
        total,
        split_scans,
    })
}

/// Every place a photo was taken at, with how many photos are there, the most
/// first.
pub async fn used_places(pool: &SqlitePool) -> Result<Vec<(Place, i64)>> {
    type Row = (
        String,
        Option<f64>,
        Option<f64>,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
    );
    let rows: Vec<Row> = sqlx::query_as(concat!(
        "SELECT p.name, p.lat, p.lon, p.city, p.state, p.country, COUNT(*) AS n
         FROM images JOIN places p ON p.id = images.place_id
         WHERE NOT ",
        hidden!(),
        " GROUP BY p.id ORDER BY n DESC, p.name"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(name, lat, lon, city, state, country, count)| {
            let place = Place {
                name,
                lat,
                lon,
                city,
                state,
                country,
            };
            (place, count)
        })
        .collect())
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

/// The photos a task failed on and why, at most `most` of them.
pub async fn failed_items(
    pool: &SqlitePool,
    task_id: i64,
    most: i64,
) -> Result<Vec<(i64, String)>> {
    Ok(sqlx::query_as(
        "SELECT image_id, COALESCE(error_message, '') FROM task_items
         WHERE task_id = ? AND status = 'failed' ORDER BY image_id LIMIT ?",
    )
    .bind(task_id)
    .bind(most)
    .fetch_all(pool)
    .await?)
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
    // Rotation-only snapshot labels don't count as restoration, nor does a
    // colourize that left a photo in colour alone.
    sqlx::query(
        "UPDATE images SET error = NULL, updated_at = datetime('now'), status = CASE
           WHEN organized_path IS NULL THEN 'new'
           WHEN enhanced_path IS NOT NULL OR EXISTS (
             SELECT 1 FROM image_snapshots s WHERE s.image_id = images.id AND s.seq > 0
               AND s.seq <= images.history_pos
               AND s.label NOT IN ('base', 'rotate_left', 'rotate_right', 'mirror', 'orient', 'auto_orient', 'colorize_skipped'))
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
           status = 'new', error = NULL, review = NULL, updated_at = datetime('now') WHERE id = ?",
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

/// Every photo that has a filed copy, with its path. A scan that was split has
/// none: its photos do.
pub async fn filed_photos(pool: &SqlitePool) -> Result<Vec<(i64, String)>> {
    Ok(sqlx::query_as(
        "SELECT id, organized_path FROM images WHERE organized_path IS NOT NULL ORDER BY id",
    )
    .fetch_all(pool)
    .await?)
}

/// A photo with a copy in the archive, as the archive check sees it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Filed {
    pub id: i64,
    pub name: String,
    pub organized_path: String,
    pub enhanced_path: Option<String>,
    pub has_back: bool,
}

pub async fn filed(pool: &SqlitePool) -> Result<Vec<Filed>> {
    Ok(sqlx::query_as(
        "SELECT id, COALESCE(title, filename) AS name, organized_path, enhanced_path,
           EXISTS (SELECT 1 FROM images b WHERE b.back_of = images.id) AS has_back
         FROM images WHERE organized_path IS NOT NULL ORDER BY organized_path",
    )
    .fetch_all(pool)
    .await?)
}

/// A photo without a copy in the archive. `cut` says it was cut from a scan with
/// several.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Unfiled {
    pub id: i64,
    pub name: String,
    pub source_path: String,
    pub cut: bool,
    pub error: Option<String>,
}

/// A split scan and the back of a print are not among them: the photos cut from
/// the one and the front of the other are.
pub async fn unfiled(pool: &SqlitePool) -> Result<Vec<Unfiled>> {
    Ok(sqlx::query_as(concat!(
        "SELECT id, COALESCE(title, filename) AS name, source_path,
           parent_id IS NOT NULL AS cut, error
         FROM images WHERE organized_path IS NULL AND NOT ",
        hidden!(),
        " ORDER BY source_path"
    ))
    .fetch_all(pool)
    .await?)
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
    sqlx::query(
        "UPDATE images SET enhanced_path = ?, review = NULL, updated_at = datetime('now')
         WHERE id = ?",
    )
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

/// Say how these photos came out, or that they are not checked. Only a photo that
/// is filed has a result to check. Returns how many were marked.
pub async fn set_review(pool: &SqlitePool, ids: &[i64], review: Option<Review>) -> Result<u64> {
    let marked = sqlx::query(concat!(
        "UPDATE images SET review = ? WHERE id IN (SELECT value FROM json_each(?))
           AND organized_path IS NOT NULL AND NOT ",
        hidden!()
    ))
    .bind(review.map(Review::as_str))
    .bind(serde_json::json!(ids).to_string())
    .execute(pool)
    .await?;
    Ok(marked.rows_affected())
}

/// The picture is not the one that was checked any more.
pub async fn forget_review(pool: &SqlitePool, id: i64) -> Result<()> {
    sqlx::query("UPDATE images SET review = NULL WHERE id = ?")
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

/// The longest caption kept, in characters. Metadata segments hold 64 KB.
pub const MAX_CAPTION: usize = 2000;

/// A caption as it is kept: line breaks as `\n`, no control characters, no blank
/// ends, at most `MAX_CAPTION` characters, and nothing at all when nothing is left.
pub fn clean_caption(caption: Option<String>) -> Option<String> {
    let text: String = caption?
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .take(MAX_CAPTION)
        .collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

pub async fn update_image_meta(
    pool: &SqlitePool,
    id: i64,
    date: PhotoDate,
    title: Option<String>,
    caption: Option<String>,
) -> Result<()> {
    sqlx::query(
        "UPDATE images SET year = ?, month = ?, date_precision = ?, title = ?, caption = ?,
           updated_at = datetime('now') WHERE id = ?",
    )
    .bind(date.year)
    .bind(date.month)
    .bind(date.precision.as_str())
    .bind(title)
    .bind(clean_caption(caption))
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Change only what is given. A `year` brings its `precision` along, and a
/// circa or decade date has no month, so any month is cleared. A month on its
/// own leaves the rough dates alone. A caption given empty clears the captions.
pub async fn bulk_update_meta(
    pool: &SqlitePool,
    ids: &[i64],
    year: Option<i64>,
    month: Option<i64>,
    precision: Precision,
    title: Option<String>,
    caption: Option<String>,
) -> Result<u64> {
    if ids.is_empty() || (year.is_none() && month.is_none() && title.is_none() && caption.is_none())
    {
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
    if caption.is_some() {
        qb.push(", caption = ").push_bind(clean_caption(caption));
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
    let mut qb = QueryBuilder::new(select_image!());
    qb.push(" WHERE id IN (");
    let mut sep = qb.separated(", ");
    for id in ids {
        sep.push_bind(*id);
    }
    qb.push(")");
    Ok(qb.build_query_as::<ImageRecord>().fetch_all(pool).await?)
}

/// Delete rows. A scan can only go with the photos cut from it. A back whose
/// front goes is no longer a back.
pub async fn delete_images(pool: &SqlitePool, ids: &[i64]) -> Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    let mut qb = QueryBuilder::new("UPDATE images SET back_of = NULL, turn = 0 WHERE back_of IN (");
    let mut sep = qb.separated(", ");
    for id in ids {
        sep.push_bind(*id);
    }
    qb.push(")");
    qb.build().execute(pool).await?;
    let mut qb = QueryBuilder::new("DELETE FROM images WHERE id IN (");
    let mut sep = qb.separated(", ");
    for id in ids {
        sep.push_bind(*id);
    }
    qb.push(")");
    let res = qb.build().execute(pool).await?;
    people::prune(&mut *pool.acquire().await?).await?;
    places::prune(&mut *pool.acquire().await?).await?;
    Ok(res.rows_affected())
}

// ─── Photos cut from a scan ───────────────────────────────────────────────────

/// A photo about to be cut from a scan.
pub struct NewPart {
    pub index: i64,
    pub filename: String,
    pub region: String,
    pub base_path: String,
    pub width: i64,
    pub height: i64,
    pub file_size: i64,
}

/// Add the photos cut from `parent`, which they take its date, title, caption,
/// people, place and folder from, and return their ids. All of them, or none.
pub async fn insert_parts(
    pool: &SqlitePool,
    parent: &ImageRecord,
    parts: &[NewPart],
) -> Result<Vec<i64>> {
    let mut tx = pool.begin().await?;
    let mut ids = Vec::with_capacity(parts.len());
    for part in parts {
        let id = sqlx::query(
            "INSERT INTO images
               (source_path, filename, file_size, width, height, year, month, date_precision,
                title, caption, folder, status, parent_id, split_index, split_region, base_path,
                place_id)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'new', ?, ?, ?, ?,
                (SELECT place_id FROM images WHERE id = ?))",
        )
        .bind(format!("{}#{}", parent.source_path, part.index))
        .bind(&part.filename)
        .bind(part.file_size)
        .bind(part.width)
        .bind(part.height)
        .bind(parent.year)
        .bind(parent.month)
        .bind(&parent.date_precision)
        .bind(&parent.title)
        .bind(&parent.caption)
        .bind(&parent.folder)
        .bind(parent.id)
        .bind(part.index)
        .bind(&part.region)
        .bind(&part.base_path)
        .bind(parent.id)
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
        people::copy(&mut tx, parent.id, id).await?;
        ids.push(id);
    }
    tx.commit().await?;
    Ok(ids)
}

/// The photos cut from a scan, in the order they were numbered.
pub async fn list_parts(pool: &SqlitePool, parent_id: i64) -> Result<Vec<ImageRecord>> {
    Ok(sqlx::query_as::<_, ImageRecord>(concat!(
        select_image!(),
        " WHERE parent_id = ? ORDER BY split_index, id"
    ))
    .bind(parent_id)
    .fetch_all(pool)
    .await?)
}

/// Every photo cut from these scans, from the photos cut from those, and so on.
pub async fn descendants(pool: &SqlitePool, ids: &[i64]) -> Result<Vec<i64>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut qb = QueryBuilder::new(
        "WITH RECURSIVE below(id) AS (
           SELECT id FROM images WHERE parent_id IN (",
    );
    let mut sep = qb.separated(", ");
    for id in ids {
        sep.push_bind(*id);
    }
    qb.push(
        ") UNION SELECT images.id FROM images JOIN below ON images.parent_id = below.id
         ) SELECT id FROM below ORDER BY id",
    );
    Ok(qb.build_query_scalar().fetch_all(pool).await?)
}

/// How many of the photos cut from a scan were worked on since: filed, split
/// further, given a back, or given a date, title, caption, people, place or
/// folder of their own.
pub async fn edited_parts(pool: &SqlitePool, parent_id: i64) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT COUNT(*) FROM images c JOIN images p ON p.id = c.parent_id
         WHERE c.parent_id = ?1 AND (c.organized_path IS NOT NULL
           OR EXISTS (SELECT 1 FROM images g WHERE g.parent_id = c.id)
           OR EXISTS (SELECT 1 FROM images b WHERE b.back_of = c.id)
           OR c.year IS NOT p.year OR c.month IS NOT p.month
           OR c.date_precision IS NOT p.date_precision
           OR c.title IS NOT p.title OR c.caption IS NOT p.caption
           OR c.folder IS NOT p.folder
           OR c.place_id IS NOT p.place_id
           OR (SELECT group_concat(person_id) FROM
                 (SELECT person_id FROM image_people WHERE image_id = c.id ORDER BY person_id))
              IS NOT (SELECT group_concat(person_id) FROM
                 (SELECT person_id FROM image_people WHERE image_id = p.id ORDER BY person_id)))",
    )
    .bind(parent_id)
    .fetch_one(pool)
    .await?)
}

/// Photos still to hash, with their scan file's name and, for a photo cut from
/// a scan, the cut-out that stands in for it. A split scan is not hashed: its
/// photos are.
pub async fn images_without_phash(pool: &SqlitePool) -> Result<Vec<(i64, String, Option<String>)>> {
    Ok(sqlx::query_as::<_, (i64, String, Option<String>)>(concat!(
        "SELECT id, source_path, base_path FROM images WHERE phash IS NULL AND NOT ",
        hidden!()
    ))
    .fetch_all(pool)
    .await?)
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
    Ok(sqlx::query_as::<_, (i64, String)>(concat!(
        "SELECT id, phash FROM images WHERE phash IS NOT NULL AND NOT ",
        hidden!(),
        "
         ORDER BY COALESCE(width * height, 0) DESC, COALESCE(file_size, 0) DESC, id"
    ))
    .fetch_all(pool)
    .await?)
}

// ─── Backs of prints ──────────────────────────────────────────────────────────

/// The scans that are the backs of these photos.
pub async fn backs_of(pool: &SqlitePool, fronts: &[i64]) -> Result<Vec<ImageRecord>> {
    if fronts.is_empty() {
        return Ok(Vec::new());
    }
    let mut qb = QueryBuilder::new(select_image!());
    qb.push(" WHERE back_of IN (");
    let mut sep = qb.separated(", ");
    for id in fronts {
        sep.push_bind(*id);
    }
    qb.push(")");
    Ok(qb.build_query_as::<ImageRecord>().fetch_all(pool).await?)
}

/// Make each `(front, back)` pair a print and its back: all of them, or none.
/// A photo that has a back, or is one, cannot be a front or a back again.
pub async fn link_backs(pool: &SqlitePool, pairs: &[(i64, i64)]) -> Result<()> {
    let mut tx = pool.begin().await?;
    for &(front, back) in pairs {
        let linked = sqlx::query(
            "UPDATE images SET back_of = ?1, turn = 0, updated_at = datetime('now')
             WHERE id = ?2 AND back_of IS NULL
               AND NOT EXISTS (SELECT 1 FROM images b WHERE b.back_of = images.id)
               AND EXISTS (SELECT 1 FROM images f WHERE f.id = ?1 AND f.back_of IS NULL)",
        )
        .bind(front)
        .bind(back)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if linked != 1 {
            anyhow::bail!("These photos cannot be linked as a print and its back");
        }
        sqlx::query("UPDATE images SET updated_at = datetime('now') WHERE id = ?")
            .bind(front)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// A back is a photo of its own again, unturned.
pub async fn unlink_back(pool: &SqlitePool, back: i64) -> Result<()> {
    sqlx::query(
        "UPDATE images SET back_of = NULL, turn = 0, updated_at = datetime('now') WHERE id = ?",
    )
    .bind(back)
    .execute(pool)
    .await?;
    Ok(())
}

/// Turn a back to `turn` quarter turns clockwise.
pub async fn set_turn(pool: &SqlitePool, back: i64, turn: i64) -> Result<()> {
    sqlx::query("UPDATE images SET turn = ?, updated_at = datetime('now') WHERE id = ?")
        .bind(turn)
        .bind(back)
        .execute(pool)
        .await?;
    Ok(())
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

/// Photos marked good that still have stored states, with their archive copies.
pub async fn good_with_snapshots(pool: &SqlitePool) -> Result<Vec<(i64, String)>> {
    Ok(sqlx::query_as(
        "SELECT id, organized_path FROM images
         WHERE review = 'good' AND organized_path IS NOT NULL AND EXISTS (
           SELECT 1 FROM image_snapshots s WHERE s.image_id = images.id AND s.path != '')
         ORDER BY id",
    )
    .fetch_all(pool)
    .await?)
}

pub async fn is_good(pool: &SqlitePool, id: i64) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT 1 FROM images WHERE id = ? AND review = 'good'")
            .bind(id)
            .fetch_optional(pool)
            .await?
            .is_some_and(|n: i64| n == 1),
    )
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
            bulk_update_meta(&pool, &all, None, Some(9), Precision::Exact, None, None)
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
            let n = bulk_update_meta(
                &pool,
                &all,
                Some(1960),
                Some(2),
                Precision::Decade,
                None,
                None,
            )
            .await
            .unwrap();
            assert_eq!(n, 3);
            assert_eq!(
                dates_of(&pool, &all).await,
                vec![row(1960, None, "decade"); 3]
            );

            bulk_update_meta(
                &pool,
                &[x],
                Some(1990),
                Some(3),
                Precision::Exact,
                None,
                None,
            )
            .await
            .unwrap();
            bulk_update_meta(
                &pool,
                &[y],
                Some(1991),
                None,
                Precision::Exact,
                Some("Opa".into()),
                None,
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
            bulk_update_meta(&pool, &[x], Some(1992), None, Precision::Exact, None, None)
                .await
                .unwrap();
            assert_eq!(dates_of(&pool, &[x]).await, [row(1992, Some(3), "exact")]);

            // Nothing to change, nothing touched.
            assert_eq!(
                bulk_update_meta(&pool, &all, None, None, Precision::Exact, None, None)
                    .await
                    .unwrap(),
                0
            );

            // One photo at a time: everything is set, the precision included.
            let rough = PhotoDate::new(Some(1975), Some(6), Precision::Circa);
            update_image_meta(&pool, x, rough, Some("Strand".into()), None)
                .await
                .unwrap();
            assert_eq!(dates_of(&pool, &[x]).await, [row(1975, None, "circa")]);
            update_image_meta(
                &pool,
                x,
                PhotoDate::new(None, None, Precision::Exact),
                None,
                None,
            )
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

    #[test]
    fn an_older_database_gains_the_split_columns() {
        let dir = scratch_dir("db_split_migrate");
        tauri::async_runtime::block_on(async {
            let opts = SqliteConnectOptions::new()
                .filename(dir.join("photo-archiver.db"))
                .create_if_missing(true);
            let old = SqlitePool::connect_with(opts).await.unwrap();
            sqlx::query(SCHEMA).execute(&old).await.unwrap();
            sqlx::query("INSERT INTO images (source_path, filename) VALUES ('a.jpg', 'a.jpg')")
                .execute(&old)
                .await
                .unwrap();
            assert!(sqlx::query("SELECT parent_id FROM images")
                .fetch_all(&old)
                .await
                .is_err());
            old.close().await;

            // Opening it again and again changes nothing more.
            for _ in 0..3 {
                let pool = init_pool(&dir).await.unwrap();
                let a = get_image(&pool, 1).await.unwrap().unwrap();
                assert_eq!(
                    (
                        a.parent_id,
                        a.split_index,
                        a.split_region,
                        a.base_path,
                        a.parts
                    ),
                    (None, None, None, None, 0)
                );
                assert_eq!(
                    image_stats(&pool, &ImageFilters::default())
                        .await
                        .unwrap()
                        .total,
                    1
                );
                pool.close().await;
            }
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn part(scan: i64, n: i64) -> NewPart {
        NewPart {
            index: n,
            filename: format!("a-{n}.jpg"),
            region: format!("{{\"n\":{n}}}"),
            base_path: format!(".splits/{scan}/{n}.jpg"),
            width: 100 + n,
            height: 80,
            file_size: 1000,
        }
    }

    #[test]
    fn photos_cut_from_a_scan_stand_in_for_it() {
        let dir = scratch_dir("db_split");
        tauri::async_runtime::block_on(async {
            let pool = init_pool(&dir).await.unwrap();
            let exact = Precision::Exact;
            let scan = add(&pool, "1978/a.jpg", Some(1978), Some(6), exact).await;
            let other = add(&pool, "b.jpg", None, None, exact).await;
            sqlx::query(
                "UPDATE images SET title = 'Oma', folder = 'Fest', caption = 'Am See' WHERE id = ?",
            )
            .bind(scan)
            .execute(&pool)
            .await
            .unwrap();
            let all = ImageFilters::default();
            let ids = |f: ImageFilters| {
                let pool = &pool;
                async move { list_image_ids(pool, &f).await.unwrap() }
            };
            assert_eq!(ids(all.clone()).await.len(), 2);

            let parent = get_image(&pool, scan).await.unwrap().unwrap();
            let kids = insert_parts(
                &pool,
                &parent,
                &[part(scan, 1), part(scan, 2), part(scan, 3)],
            )
            .await
            .unwrap();
            assert_eq!(kids.len(), 3);

            // Each photo is a row of its own that takes the scan's date, title and folder.
            let parts = list_parts(&pool, scan).await.unwrap();
            assert_eq!(parts.iter().map(|p| p.id).collect::<Vec<_>>(), kids);
            for (i, p) in parts.iter().enumerate() {
                let n = i as i64 + 1;
                assert_eq!(p.parent_id, Some(scan));
                assert_eq!(
                    (p.split_index, p.parts, p.status.as_str()),
                    (Some(n), 0, "new")
                );
                assert_eq!(p.source_path, format!("1978/a.jpg#{n}"));
                assert_eq!(
                    p.base_path.as_deref(),
                    Some(format!(".splits/{scan}/{n}.jpg").as_str())
                );
                assert_eq!(
                    (p.year, p.month, p.date_precision.as_str()),
                    (Some(1978), Some(6), "exact")
                );
                assert_eq!(
                    (p.title.as_deref(), p.folder.as_deref()),
                    (Some("Oma"), Some("Fest"))
                );
                assert_eq!(p.caption.as_deref(), Some("Am See"));
                assert_eq!(
                    (p.width, p.height, p.organized_path.clone()),
                    (Some(100 + n), Some(80), None)
                );
            }
            assert_eq!(get_image(&pool, scan).await.unwrap().unwrap().parts, 3);

            // The scan leaves every list and count; its photos and the others stay.
            assert_eq!(ids(all.clone()).await.len(), 4);
            assert!(!ids(all.clone()).await.contains(&scan));
            assert_eq!(
                ids(ImageFilters {
                    split: true,
                    ..Default::default()
                })
                .await,
                [scan]
            );
            assert_eq!(
                ids(ImageFilters {
                    parent: Some(scan),
                    ..Default::default()
                })
                .await
                .len(),
                3
            );
            let in_1978 = ImageFilters {
                year: Some(1978),
                ..Default::default()
            };
            assert_eq!(ids(in_1978.clone()).await.len(), 3);
            let search = ImageFilters {
                search: Some("a-2".into()),
                ..Default::default()
            };
            assert_eq!(ids(search).await, [kids[1]]);

            let counts = image_stats(&pool, &in_1978).await.unwrap();
            let pairs = |v: &[FilterCountItem]| {
                v.iter()
                    .map(|i| (i.value.clone(), i.count))
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                pairs(&counts.years),
                [("1978".to_string(), 3), ("unknown".to_string(), 1)]
            );
            assert_eq!(pairs(&counts.months), [("6".to_string(), 3)]);
            assert_eq!(pairs(&counts.statuses), [("new".to_string(), 4)]);
            assert_eq!(pairs(&counts.folders), [("Fest".to_string(), 3)]);
            assert_eq!((counts.total, counts.split_scans), (3, 1));

            // Looking for look-alikes hashes the photos and not the scan.
            let todo = images_without_phash(&pool).await.unwrap();
            let todo_ids: Vec<i64> = todo.iter().map(|t| t.0).collect();
            assert_eq!(todo_ids, [other, kids[0], kids[1], kids[2]]);
            assert_eq!(todo[0].2, None);
            assert_eq!(
                todo[1].2.as_deref(),
                Some(format!(".splits/{scan}/1.jpg").as_str())
            );
            set_phashes(&pool, &[(scan, "00".into()), (kids[0], "11".into())])
                .await
                .unwrap();
            let hashed: Vec<i64> = images_with_phash(&pool)
                .await
                .unwrap()
                .iter()
                .map(|h| h.0)
                .collect();
            assert_eq!(hashed, [kids[0]]);

            // A scan cannot go while photos point at it.
            assert!(delete_images(&pool, &[scan]).await.is_err());
            assert_eq!(descendants(&pool, &[scan]).await.unwrap(), kids);
            assert_eq!(edited_parts(&pool, scan).await.unwrap(), 0);

            // Giving a photo a date of its own, or filing it, counts as working on it.
            update_image_meta(
                &pool,
                kids[0],
                PhotoDate::new(Some(1979), None, exact),
                Some("Oma".into()),
                None,
            )
            .await
            .unwrap();
            assert_eq!(edited_parts(&pool, scan).await.unwrap(), 1);
            update_image_meta(
                &pool,
                kids[0],
                PhotoDate::new(Some(1978), Some(6), exact),
                Some("Oma".into()),
                Some("Am See".into()),
            )
            .await
            .unwrap();
            assert_eq!(edited_parts(&pool, scan).await.unwrap(), 0);
            // A caption of its own is work as well.
            update_image_meta(
                &pool,
                kids[0],
                PhotoDate::new(Some(1978), Some(6), exact),
                Some("Oma".into()),
                Some("Am See, mit Hund".into()),
            )
            .await
            .unwrap();
            assert_eq!(edited_parts(&pool, scan).await.unwrap(), 1);
            update_image_meta(
                &pool,
                kids[0],
                PhotoDate::new(Some(1978), Some(6), exact),
                Some("Oma".into()),
                Some("Am See".into()),
            )
            .await
            .unwrap();
            assert_eq!(edited_parts(&pool, scan).await.unwrap(), 0);
            set_image_organized(&pool, kids[1], "organized/1978/x.jpg")
                .await
                .unwrap();
            assert_eq!(edited_parts(&pool, scan).await.unwrap(), 1);

            // A photo cut from a photo is below the scan too, and counts as work.
            let second = get_image(&pool, kids[2]).await.unwrap().unwrap();
            let deeper = insert_parts(&pool, &second, &[part(kids[2], 1), part(kids[2], 2)])
                .await
                .unwrap();
            assert_eq!(
                descendants(&pool, &[scan]).await.unwrap(),
                [kids[0], kids[1], kids[2], deeper[0], deeper[1]]
            );
            assert_eq!(descendants(&pool, &[kids[2]]).await.unwrap(), deeper);
            assert_eq!(edited_parts(&pool, scan).await.unwrap(), 2);
            assert_eq!(image_stats(&pool, &all).await.unwrap().split_scans, 2);
            assert_eq!(ids(all.clone()).await.len(), 5);

            // Taking the photos away one by one brings the scan back with the last.
            assert_eq!(delete_images(&pool, &deeper).await.unwrap(), 2);
            assert_eq!(delete_images(&pool, &kids[..2]).await.unwrap(), 2);
            assert_eq!(ids(all.clone()).await.len(), 2);
            assert!(!ids(all.clone()).await.contains(&scan));
            assert_eq!(delete_images(&pool, &kids[2..]).await.unwrap(), 1);
            let back = get_image(&pool, scan).await.unwrap().unwrap();
            assert_eq!(back.parts, 0);
            assert!(ids(all.clone()).await.contains(&scan));
            assert_eq!(image_stats(&pool, &all).await.unwrap().split_scans, 0);
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_older_database_gains_the_caption_column() {
        let dir = scratch_dir("db_caption_migrate");
        tauri::async_runtime::block_on(async {
            let opts = SqliteConnectOptions::new()
                .filename(dir.join("photo-archiver.db"))
                .create_if_missing(true);
            let old = SqlitePool::connect_with(opts).await.unwrap();
            sqlx::query(SCHEMA).execute(&old).await.unwrap();
            sqlx::query(
                "INSERT INTO images (source_path, filename, title) VALUES ('a.jpg', 'a.jpg', 'Oma')",
            )
            .execute(&old)
            .await
            .unwrap();
            assert!(sqlx::query("SELECT caption FROM images")
                .fetch_all(&old)
                .await
                .is_err());
            old.close().await;

            // Opening it again and again keeps what it has and adds nothing more.
            for round in 0..3 {
                let pool = init_pool(&dir).await.unwrap();
                let a = get_image(&pool, 1).await.unwrap().unwrap();
                assert_eq!(a.title.as_deref(), Some("Oma"));
                let expected = (round > 0).then(|| "Am See".to_string());
                assert_eq!(a.caption, expected);
                sqlx::query("UPDATE images SET caption = 'Am See' WHERE id = 1")
                    .execute(&pool)
                    .await
                    .unwrap();
                pool.close().await;
            }
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn captions_are_kept_cleaned_and_cleared() {
        assert_eq!(clean_caption(None), None);
        assert_eq!(clean_caption(Some(String::new())), None);
        assert_eq!(clean_caption(Some(" \r\n\t \u{0}".into())), None);
        assert_eq!(
            clean_caption(Some("  Oma\r\nund\rOpa\u{7} \n".into())).as_deref(),
            Some("Oma\nund\nOpa")
        );
        assert_eq!(
            clean_caption(Some("Zürich: ä ö ü é\n\nZweiter Absatz".into())).as_deref(),
            Some("Zürich: ä ö ü é\n\nZweiter Absatz")
        );
        let long = clean_caption(Some("ä".repeat(MAX_CAPTION + 50))).unwrap();
        assert_eq!(long.chars().count(), MAX_CAPTION);

        let dir = scratch_dir("db_caption");
        tauri::async_runtime::block_on(async {
            let pool = init_pool(&dir).await.unwrap();
            let exact = Precision::Exact;
            let a = add(&pool, "a.jpg", Some(1978), None, exact).await;
            let b = add(&pool, "b.jpg", None, None, exact).await;
            let c = add(&pool, "c.jpg", None, None, exact).await;
            let caption = |id| {
                let pool = &pool;
                async move { get_image(pool, id).await.unwrap().unwrap().caption }
            };
            let date = PhotoDate::new(Some(1978), None, exact);

            update_image_meta(&pool, a, date, None, Some("  Oma am See \n".into()))
                .await
                .unwrap();
            assert_eq!(caption(a).await.as_deref(), Some("Oma am See"));
            // Saving the photo without a caption takes it away.
            update_image_meta(&pool, a, date, None, Some("   ".into()))
                .await
                .unwrap();
            assert_eq!(caption(a).await, None);

            // A caption for several: given, it is set for all; not given, it is left alone.
            update_image_meta(&pool, b, date, None, Some("Bei Opa".into()))
                .await
                .unwrap();
            let n = bulk_update_meta(
                &pool,
                &[a, b, c],
                None,
                None,
                exact,
                None,
                Some("Hochzeit\nin Thun".into()),
            )
            .await
            .unwrap();
            assert_eq!(n, 3);
            for id in [a, b, c] {
                assert_eq!(caption(id).await.as_deref(), Some("Hochzeit\nin Thun"));
            }
            bulk_update_meta(
                &pool,
                &[a, b],
                Some(1980),
                None,
                exact,
                Some("Titel".into()),
                None,
            )
            .await
            .unwrap();
            for id in [a, b, c] {
                assert_eq!(caption(id).await.as_deref(), Some("Hochzeit\nin Thun"));
            }
            assert_eq!(
                bulk_update_meta(&pool, &[a, b, c], None, None, exact, None, None)
                    .await
                    .unwrap(),
                0
            );
            // Given empty, it clears them.
            bulk_update_meta(&pool, &[a, c], None, None, exact, None, Some(" ".into()))
                .await
                .unwrap();
            assert_eq!(caption(a).await, None);
            assert_eq!(caption(c).await, None);
            assert_eq!(caption(b).await.as_deref(), Some("Hochzeit\nin Thun"));
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn search_finds_captions() {
        let dir = scratch_dir("db_caption_search");
        tauri::async_runtime::block_on(async {
            let pool = init_pool(&dir).await.unwrap();
            let exact = Precision::Exact;
            let a = add(&pool, "a.jpg", None, None, exact).await;
            let b = add(&pool, "b.jpg", None, None, exact).await;
            let c = add(&pool, "c.jpg", None, None, exact).await;
            let date = PhotoDate::new(None, None, exact);
            update_image_meta(&pool, a, date, None, Some("Konfirmation in Thun".into()))
                .await
                .unwrap();
            update_image_meta(&pool, b, date, Some("Thun im Winter".into()), None)
                .await
                .unwrap();
            update_image_meta(
                &pool,
                c,
                date,
                None,
                Some("Zürich\n100% Sonne_Strand".into()),
            )
            .await
            .unwrap();
            let find = |q: &str| {
                let pool = &pool;
                let f = ImageFilters {
                    search: Some(q.into()),
                    ..Default::default()
                };
                async move { list_image_ids(pool, &f).await.unwrap() }
            };
            assert_eq!(find("thun").await, [a, b]);
            assert_eq!(find("Konfirmation").await, [a]);
            assert_eq!(find("Zürich").await, [c]);
            // The second line is searched too, and % and _ are taken as typed.
            assert_eq!(find("100% Sonne").await, [c]);
            assert_eq!(find("Sonne_Strand").await, [c]);
            assert_eq!(find("Sonne%Strand").await, Vec::<i64>::new());
            assert_eq!(find("Hochzeit").await, Vec::<i64>::new());
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn photos_cut_from_a_scan_are_all_or_none() {
        let dir = scratch_dir("db_split_atomic");
        tauri::async_runtime::block_on(async {
            let pool = init_pool(&dir).await.unwrap();
            let scan = add(&pool, "a.jpg", None, None, Precision::Exact).await;
            let parent = get_image(&pool, scan).await.unwrap().unwrap();
            // The second photo clashes with the first one's name, so neither is kept.
            let mut clash = part(scan, 2);
            clash.index = 1;
            assert!(insert_parts(&pool, &parent, &[part(scan, 1), clash])
                .await
                .is_err());
            assert!(list_parts(&pool, scan).await.unwrap().is_empty());
            assert_eq!(get_image(&pool, scan).await.unwrap().unwrap().parts, 0);
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
