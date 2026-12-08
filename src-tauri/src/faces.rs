//! Faces in photos: finding them in the archive copy, lining each one up for the
//! recognition model and keeping what it says about them.
//!
//! A face is found on the archive copy as it is now, upright. Its box is kept in
//! fractions of that picture, so it does not care how large the file is (the
//! upscale, a converted format). What the box does care about is the picture's
//! geometry: a turn or a crop moves the face. Each scan therefore remembers a
//! `token` of the geometry it was made on (see `token_of`); when the token no
//! longer fits, the faces are stale. They are never drawn or written into a file
//! then, and the next search of the photo finds them again and hands what was
//! learnt about them (the name linked to a face) on to the faces that are the same.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{anyhow, ensure, Result};
use image::codecs::jpeg::JpegEncoder;
use image::{ExtendedColorType, ImageEncoder, Rgb, RgbImage};
use serde::Serialize;
use sqlx::{SqliteConnection, SqlitePool};

use crate::imaging::open_oriented;
use crate::ml::{FoundFace, FACE_SIZE};
use crate::state::AppState;

/// Bump when what a scan stores changes in a way that needs the photos looked at
/// again: it is part of every token.
const VERSION: u32 = 1;

/// A face narrower than this, in pixels of the picture, is too small to tell apart
/// from others: it is kept, but no name is suggested from it or for it.
const MIN_FACE: f32 = 40.0;
/// Below this the detector was not sure it was a face.
const MIN_SCORE: f32 = 0.6;
/// The eyes are at least this far apart, as a fraction of the face's width: a head
/// turned away much past a half profile, or tilted, is not matched reliably.
const MIN_EYES: f32 = 0.25;
/// How alike two faces of one photo are, before and after the photo was looked at
/// again, for them to be the same face. The same face on a turned or cropped
/// picture scores above 0.8; two people never come near this.
const SAME_FACE: f32 = 0.75;

/// Edits that leave every pixel where it was: a photo that only had these done
/// since its faces were found still has them where they were. Any other step is
/// taken to move the picture, so a new kind of step is safe by default. Turning a
/// film negative into a positive is not one of them: it leaves every pixel where
/// it was, but a face found on the negative is not the face of the positive.
const IN_PLACE: &[&str] = &[
    "restore_color",
    "remove_dust",
    "remove_lines",
    "colorize",
    "colorize_skipped",
    "restore_faces",
];

/// Where ArcFace expects the eyes, nose and mouth corners in its 112×112 crop.
const TEMPLATE: [[f32; 2]; 5] = [
    [38.2946, 51.6963],
    [73.5318, 51.5014],
    [56.0252, 71.7366],
    [41.5493, 92.3655],
    [70.7299, 92.2041],
];

/// The turn, scale and shift (least squares) that carry `from` onto `to`, as
/// `[a, b, tx, ty]`: `x' = a·x − b·y + tx`, `y' = b·x + a·y + ty`.
fn similarity(from: &[[f32; 2]; 5], to: &[[f32; 2]; 5]) -> [f32; 4] {
    let n = from.len() as f32;
    let mean = |p: &[[f32; 2]; 5]| {
        let (x, y) = p.iter().fold((0.0, 0.0), |s, q| (s.0 + q[0], s.1 + q[1]));
        (x / n, y / n)
    };
    let (mf, mt) = (mean(from), mean(to));
    let (mut dot, mut cross, mut spread) = (0.0, 0.0, 0.0);
    for (f, t) in from.iter().zip(to) {
        let (fx, fy) = (f[0] - mf.0, f[1] - mf.1);
        let (tx, ty) = (t[0] - mt.0, t[1] - mt.1);
        dot += fx * tx + fy * ty;
        cross += fx * ty - fy * tx;
        spread += fx * fx + fy * fy;
    }
    let (a, b) = (
        dot / spread.max(f32::EPSILON),
        cross / spread.max(f32::EPSILON),
    );
    [
        a,
        b,
        mt.0 - (a * mf.0 - b * mf.1),
        mt.1 - (b * mf.0 + a * mf.1),
    ]
}

/// The face cut out of `img` and turned upright at the size the model wants:
/// its landmarks land on `TEMPLATE`. Outside the picture it is black.
pub fn align(img: &RgbImage, landmarks: &[[f32; 2]; 5]) -> RgbImage {
    let [a, b, tx, ty] = similarity(landmarks, &TEMPLATE);
    let det = (a * a + b * b).max(f32::EPSILON);
    let (w, h) = (img.width() as i32, img.height() as i32);
    let pixel = |x: i32, y: i32, c: usize| {
        if x < 0 || y < 0 || x >= w || y >= h {
            0.0
        } else {
            img.get_pixel(x as u32, y as u32)[c] as f32
        }
    };
    let mut out = RgbImage::new(FACE_SIZE, FACE_SIZE);
    for (u, v, p) in out.enumerate_pixels_mut() {
        // The source point that lands on this output pixel.
        let (du, dv) = (u as f32 - tx, v as f32 - ty);
        let sx = (a * du + b * dv) / det;
        let sy = (-b * du + a * dv) / det;
        let (x0, y0) = (sx.floor(), sy.floor());
        let (fx, fy) = (sx - x0, sy - y0);
        let (x0, y0) = (x0 as i32, y0 as i32);
        let mut rgb = [0u8; 3];
        for (c, v) in rgb.iter_mut().enumerate() {
            let top = pixel(x0, y0, c) * (1.0 - fx) + pixel(x0 + 1, y0, c) * fx;
            let bottom = pixel(x0, y0 + 1, c) * (1.0 - fx) + pixel(x0 + 1, y0 + 1, c) * fx;
            *v = (top * (1.0 - fy) + bottom * fy).round().clamp(0.0, 255.0) as u8;
        }
        *p = Rgb(rgb);
    }
    out
}

/// A face to store: its box in fractions of the picture, how sure the detector
/// was, whether it is big and clear enough to go by, what the network says, and a
/// small picture of the face to show in lists, when there is one.
#[derive(Debug, Clone, PartialEq)]
pub struct NewFace {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub score: f32,
    pub usable: bool,
    pub embedding: Vec<f32>,
    pub crop: Option<Vec<u8>>,
}

/// What is kept of a face found on a picture of `width` × `height` pixels.
pub fn describe(f: &FoundFace, width: u32, height: u32, embedding: Vec<f32>) -> NewFace {
    let (pw, ph) = (width.max(1) as f32, height.max(1) as f32);
    let (w, h) = (f.x2 - f.x1, f.y2 - f.y1);
    let eyes = (f.landmarks[1][0] - f.landmarks[0][0]).hypot(f.landmarks[1][1] - f.landmarks[0][1]);
    let x1 = (f.x1 / pw).clamp(0.0, 1.0);
    let y1 = (f.y1 / ph).clamp(0.0, 1.0);
    NewFace {
        x: x1,
        y: y1,
        w: (f.x2 / pw).clamp(0.0, 1.0) - x1,
        h: (f.y2 / ph).clamp(0.0, 1.0) - y1,
        score: f.score,
        usable: w.min(h) >= MIN_FACE && f.score >= MIN_SCORE && eyes >= MIN_EYES * w,
        embedding,
        crop: None,
    }
}

/// How many pixels wide and high the small picture of a face is.
const CROP: u32 = 112;
/// How much of the picture around a face the small picture shows, as a multiple
/// of the face's box: the whole head, with a bit of what is around it.
const CROP_AROUND: f32 = 1.5;

/// A small square picture of the face in the box `(x, y, w, h)` (fractions of
/// `img`), as JPEG.
pub fn cut_out(img: &RgbImage, (x, y, w, h): (f32, f32, f32, f32)) -> Result<Vec<u8>> {
    let (pw, ph) = (img.width() as f32, img.height() as f32);
    let side = ((w * pw).max(h * ph) * CROP_AROUND).clamp(1.0, pw.min(ph));
    // The square sits on the middle of the face, moved back inside if it sticks out.
    let left = ((x + w / 2.0) * pw - side / 2.0).clamp(0.0, pw - side);
    let top = ((y + h / 2.0) * ph - side / 2.0).clamp(0.0, ph - side);
    let part = image::imageops::crop_imm(img, left as u32, top as u32, side as u32, side as u32);
    let small = image::imageops::resize(
        &part.to_image(),
        CROP,
        CROP,
        image::imageops::FilterType::Triangle,
    );
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 85).write_image(
        small.as_raw(),
        CROP,
        CROP,
        ExtendedColorType::Rgb8,
    )?;
    Ok(jpeg)
}

/// How alike two faces look to the network, from -1 to 1; 1 is the same face.
/// Embeddings are scaled to length 1, so this is their dot product.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    // Eight sums side by side, which the compiler can run as vector operations;
    // the order of the additions is fixed, so the result is the same everywhere.
    let mut sums = [0.0f32; 8];
    let (a8, b8) = (a.chunks_exact(8), b.chunks_exact(8));
    let rest: f32 = a8
        .remainder()
        .iter()
        .zip(b8.remainder())
        .map(|(x, y)| x * y)
        .sum();
    for (x, y) in a8.zip(b8) {
        for k in 0..8 {
            sums[k] += x[k] * y[k];
        }
    }
    sums.iter().sum::<f32>() + rest
}

/// For each face of `new`, which face of `old` it is, if any: the best matches
/// first, each face used once, nothing below `SAME_FACE`.
pub fn carry_over(old: &[Vec<f32>], new: &[Vec<f32>]) -> Vec<Option<usize>> {
    let mut pairs: Vec<(f32, usize, usize)> = Vec::new();
    for (n, a) in new.iter().enumerate() {
        for (o, b) in old.iter().enumerate() {
            let c = cosine(a, b);
            if c >= SAME_FACE {
                pairs.push((c, n, o));
            }
        }
    }
    pairs.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut found = vec![None; new.len()];
    let mut taken = vec![false; old.len()];
    for (_, n, o) in pairs {
        if found[n].is_none() && !taken[o] {
            found[n] = Some(o);
            taken[o] = true;
        }
    }
    found
}

fn to_blob(embedding: &[f32]) -> Vec<u8> {
    embedding.iter().flat_map(|v| v.to_le_bytes()).collect()
}

pub fn from_blob(blob: &[u8]) -> Vec<f32> {
    blob.chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// What identifies the geometry of a photo's archive copy as it is now: the
/// history states that moved the picture (and the first one, the filed copy),
/// up to where the photo is. Ids are never reused, so undoing a crop, doing a
/// different one or filing the photo again all give another token.
pub(crate) fn fold_token(states: &[(i64, String, i64)]) -> String {
    let ids: Vec<String> = states
        .iter()
        .filter(|(_, label, seq)| *seq == 0 || !IN_PLACE.contains(&label.as_str()))
        .map(|(id, _, _)| id.to_string())
        .collect();
    format!("{VERSION}:{}", ids.join("."))
}

/// The history states of photos up to where each photo is. (A macro, not a
/// constant, so it can be joined into a static query.)
macro_rules! states {
    () => {
        "SELECT s.image_id, s.id, s.label, s.seq FROM image_snapshots s
         JOIN images i ON i.id = s.image_id WHERE s.seq <= i.history_pos"
    };
}

pub async fn token_of(pool: &SqlitePool, id: i64) -> Result<String> {
    let rows: Vec<(i64, i64, String, i64)> =
        sqlx::query_as(concat!(states!(), " AND s.image_id = ? ORDER BY s.seq"))
            .bind(id)
            .fetch_all(pool)
            .await?;
    let states: Vec<_> = rows.into_iter().map(|r| (r.1, r.2, r.3)).collect();
    Ok(fold_token(&states))
}

pub(crate) async fn tokens(pool: &SqlitePool) -> Result<HashMap<i64, String>> {
    let rows: Vec<(i64, i64, String, i64)> =
        sqlx::query_as(concat!(states!(), " ORDER BY s.image_id, s.seq"))
            .fetch_all(pool)
            .await?;
    let mut by_photo: HashMap<i64, Vec<(i64, String, i64)>> = HashMap::new();
    for (image, id, label, seq) in rows {
        by_photo.entry(image).or_default().push((id, label, seq));
    }
    Ok(by_photo
        .into_iter()
        .map(|(image, states)| (image, fold_token(&states)))
        .collect())
}

/// A filed photo that counts: not a scan that was split, not the back of a print.
macro_rules! filed {
    () => {
        "i.organized_path IS NOT NULL AND i.back_of IS NULL
         AND NOT EXISTS (SELECT 1 FROM images c WHERE c.parent_id = i.id)"
    };
}

/// Look at the photos again, or for the first time?
#[derive(Debug, Default, Serialize, PartialEq)]
pub struct Todo {
    /// Photos whose faces were never looked for.
    pub new: Vec<i64>,
    /// Photos edited since: their faces no longer sit where they were found.
    pub stale: Vec<i64>,
}

/// The filed photos with no faces looked for yet, or looked for before the
/// photo's geometry changed. `only` limits it to those photos.
pub async fn todo(pool: &SqlitePool, only: Option<&[i64]>) -> Result<Todo> {
    let rows: Vec<(i64, Option<String>)> = sqlx::query_as(concat!(
        "SELECT i.id, s.token FROM images i LEFT JOIN face_scans s ON s.image_id = i.id
         WHERE ",
        filed!(),
        " ORDER BY i.id"
    ))
    .fetch_all(pool)
    .await?;
    let now = tokens(pool).await?;
    let mut out = Todo::default();
    for (id, seen) in rows {
        if only.is_some_and(|o| !o.contains(&id)) {
            continue;
        }
        match seen {
            None => out.new.push(id),
            Some(t) if t != now.get(&id).cloned().unwrap_or_else(|| fold_token(&[])) => {
                out.stale.push(id)
            }
            Some(_) => {}
        }
    }
    Ok(out)
}

/// What the faces on the filed photos come to, for the settings and the people view.
#[derive(Debug, Default, Serialize, PartialEq)]
pub struct Overview {
    /// Filed photos.
    pub photos: i64,
    /// Photos whose faces were looked for, and were not moved since.
    pub scanned: i64,
    /// Photos looked at before they were edited.
    pub stale: i64,
    pub faces: i64,
    /// Faces big and clear enough for names to go by.
    pub usable: i64,
    /// Faces with a name linked to them.
    pub named: i64,
    /// Faces set aside as not being a person.
    pub ignored: i64,
}

pub async fn overview(pool: &SqlitePool) -> Result<Overview> {
    let photos: i64 = sqlx::query_scalar(concat!("SELECT COUNT(*) FROM images i WHERE ", filed!()))
        .fetch_one(pool)
        .await?;
    let todo = todo(pool, None).await?;
    let (faces, usable, named, ignored): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(usable), 0), COUNT(person_id), COALESCE(SUM(ignored), 0)
         FROM faces",
    )
    .fetch_one(pool)
    .await?;
    Ok(Overview {
        photos,
        scanned: photos - todo.new.len() as i64 - todo.stale.len() as i64,
        stale: todo.stale.len() as i64,
        faces,
        usable,
        named,
        ignored,
    })
}

/// Store the faces found on a photo, replacing the ones it had. A face that is
/// one of the old ones (see `carry_over`) is the same row, so the name linked
/// to it, and its being set aside, stay. Returns how many faces the photo has.
pub async fn store(
    pool: &SqlitePool,
    image_id: i64,
    token: &str,
    (width, height): (u32, u32),
    faces: &[NewFace],
) -> Result<usize> {
    let mut tx = pool.begin().await?;
    let old: Vec<(i64, Vec<u8>)> =
        sqlx::query_as("SELECT id, embedding FROM faces WHERE image_id = ? ORDER BY id")
            .bind(image_id)
            .fetch_all(&mut *tx)
            .await?;
    let before: Vec<Vec<f32>> = old.iter().map(|o| from_blob(&o.1)).collect();
    let now: Vec<Vec<f32>> = faces.iter().map(|f| f.embedding.clone()).collect();
    let same = carry_over(&before, &now);
    for (o, (id, _)) in old.iter().enumerate() {
        if !same.contains(&Some(o)) {
            sqlx::query("DELETE FROM faces WHERE id = ?")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
    }
    for (face, was) in faces.iter().zip(same) {
        let id = match was {
            Some(o) => {
                sqlx::query(
                    "UPDATE faces SET x = ?, y = ?, w = ?, h = ?, score = ?, usable = ?,
                       embedding = ? WHERE id = ?",
                )
                .bind(face.x)
                .bind(face.y)
                .bind(face.w)
                .bind(face.h)
                .bind(face.score)
                .bind(face.usable)
                .bind(to_blob(&face.embedding))
                .bind(old[o].0)
                .execute(&mut *tx)
                .await?;
                old[o].0
            }
            None => sqlx::query(
                "INSERT INTO faces (image_id, x, y, w, h, score, usable, embedding)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(image_id)
            .bind(face.x)
            .bind(face.y)
            .bind(face.w)
            .bind(face.h)
            .bind(face.score)
            .bind(face.usable)
            .bind(to_blob(&face.embedding))
            .execute(&mut *tx)
            .await?
            .last_insert_rowid(),
        };
        if let Some(jpeg) = &face.crop {
            sqlx::query(
                "INSERT INTO face_crops (face_id, jpeg) VALUES (?, ?)
                 ON CONFLICT(face_id) DO UPDATE SET jpeg = excluded.jpeg",
            )
            .bind(id)
            .bind(jpeg)
            .execute(&mut *tx)
            .await?;
        }
    }
    sqlx::query(
        "INSERT INTO face_scans (image_id, token, width, height) VALUES (?, ?, ?, ?)
         ON CONFLICT(image_id) DO UPDATE SET token = excluded.token,
           width = excluded.width, height = excluded.height",
    )
    .bind(image_id)
    .bind(token)
    .bind(width as i64)
    .bind(height as i64)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(faces.len())
}

/// Link a face of the photo `image_id` to a person who is on it: this face is that
/// person. It also undoes setting the face aside as not a person.
pub async fn link(pool: &SqlitePool, image_id: i64, face_id: i64, name: &str) -> Result<()> {
    let linked = sqlx::query(
        "UPDATE faces SET person_id = p.id, ignored = 0 FROM people p
         WHERE faces.id = ? AND faces.image_id = ? AND p.key = ? AND EXISTS
           (SELECT 1 FROM image_people ip WHERE ip.image_id = faces.image_id AND ip.person_id = p.id)",
    )
    .bind(face_id)
    .bind(image_id)
    .bind(crate::people::key(name))
    .execute(pool)
    .await?;
    ensure!(
        linked.rows_affected() == 1,
        "That face is not on this photo, or the person is not"
    );
    Ok(())
}

/// Take the name off a face of the photo `image_id`. The person stays on the photo.
pub async fn unlink(pool: &SqlitePool, image_id: i64, face_id: i64) -> Result<()> {
    sqlx::query("UPDATE faces SET person_id = NULL WHERE id = ? AND image_id = ?")
        .bind(face_id)
        .bind(image_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// A face of a photo, as the large view draws it.
#[derive(Debug, Serialize, PartialEq, sqlx::FromRow)]
pub struct PhotoFace {
    pub id: i64,
    /// The box, in fractions of the archive copy.
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// Big and clear enough for names to go by.
    pub usable: bool,
    /// Set aside as not being a person.
    pub ignored: bool,
    /// The name linked to the face.
    pub person: Option<String>,
}

/// What is known of the faces of one photo.
#[derive(Debug, Serialize, PartialEq)]
pub struct PhotoFaces {
    /// Whether its faces were looked for at all.
    pub looked: bool,
    /// Whether the photo is as it was when they were looked for. Only then are
    /// the faces given: the boxes of an edited photo are in the wrong place.
    pub fresh: bool,
    /// The size in pixels of the picture the boxes are fractions of.
    pub width: u32,
    pub height: u32,
    pub faces: Vec<PhotoFace>,
}

/// The faces of one photo that can be drawn on its archive copy, left to right.
pub async fn of_photo(pool: &SqlitePool, image_id: i64) -> Result<PhotoFaces> {
    let seen: Option<(String, u32, u32)> =
        sqlx::query_as("SELECT token, width, height FROM face_scans WHERE image_id = ?")
            .bind(image_id)
            .fetch_optional(pool)
            .await?;
    let Some((seen, width, height)) = seen else {
        return Ok(PhotoFaces {
            looked: false,
            fresh: false,
            width: 0,
            height: 0,
            faces: Vec::new(),
        });
    };
    if seen != token_of(pool, image_id).await? {
        return Ok(PhotoFaces {
            looked: true,
            fresh: false,
            width: 0,
            height: 0,
            faces: Vec::new(),
        });
    }
    let faces: Vec<PhotoFace> = sqlx::query_as(
        "SELECT f.id, f.x, f.y, f.w, f.h, f.usable, f.ignored, p.name AS person FROM faces f
         LEFT JOIN people p ON p.id = f.person_id WHERE f.image_id = ? ORDER BY f.x, f.id",
    )
    .bind(image_id)
    .fetch_all(pool)
    .await?;
    Ok(PhotoFaces {
        looked: true,
        fresh: true,
        width,
        height,
        faces,
    })
}

/// Where the named faces of a photo are, to be written into its archive copy: only
/// while the photo is as it was when its faces were found, and nothing when no
/// face has a name. Boxes of an edited photo would be in the wrong place.
pub async fn regions_of(
    pool: &SqlitePool,
    image_id: i64,
) -> Result<Option<crate::exif::FaceRegions>> {
    let scan: Option<(String, u32, u32)> =
        sqlx::query_as("SELECT token, width, height FROM face_scans WHERE image_id = ?")
            .bind(image_id)
            .fetch_optional(pool)
            .await?;
    let Some((seen, width, height)) = scan else {
        return Ok(None);
    };
    let rows: Vec<(f32, f32, f32, f32, String)> = sqlx::query_as(
        "SELECT f.x, f.y, f.w, f.h, p.name FROM faces f JOIN people p ON p.id = f.person_id
         WHERE f.image_id = ? ORDER BY f.x, f.id",
    )
    .bind(image_id)
    .fetch_all(pool)
    .await?;
    if rows.is_empty() || seen != token_of(pool, image_id).await? {
        return Ok(None);
    }
    Ok(Some(crate::exif::FaceRegions {
        width,
        height,
        faces: rows
            .into_iter()
            .map(|(x, y, w, h, name)| crate::exif::FaceRegion { name, x, y, w, h })
            .collect(),
    }))
}

/// Whether a restore step leaves every pixel where it was, so that the faces of a
/// photo are still where they were found after it.
pub fn keeps_faces(step: &str) -> bool {
    IN_PLACE.contains(&step)
}

/// Set these faces aside as not being a person, or take them back. Faces with a
/// name are left as they are.
pub async fn set_ignored(pool: &SqlitePool, ids: &[i64], ignored: bool) -> Result<()> {
    let mut tx = pool.begin().await?;
    for chunk in ids.chunks(500) {
        let mut qb = sqlx::QueryBuilder::new("UPDATE faces SET ignored = ");
        qb.push_bind(ignored)
            .push(" WHERE person_id IS NULL AND id IN (");
        let mut list = qb.separated(", ");
        for id in chunk {
            list.push_bind(id);
        }
        list.push_unseparated(")");
        qb.build().execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// A face keeps its name only while the name is still on its photo: take a person
/// off a photo and the link to the face goes with it. The face itself stays.
pub async fn tidy(conn: &mut SqliteConnection) -> Result<()> {
    sqlx::query(
        "UPDATE faces SET person_id = NULL WHERE person_id IS NOT NULL AND NOT EXISTS
           (SELECT 1 FROM image_people ip
            WHERE ip.image_id = faces.image_id AND ip.person_id = faces.person_id)",
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Forget the faces of one photo and that it was looked at: after a start over,
/// or when its file is gone.
pub async fn forget_photo(conn: &mut SqliteConnection, image_id: i64) -> Result<()> {
    sqlx::query("DELETE FROM faces WHERE image_id = ?")
        .bind(image_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM face_scans WHERE image_id = ?")
        .bind(image_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The photos with a named face: their archive copies may hold its region.
pub async fn named_photos(pool: &SqlitePool) -> Result<Vec<i64>> {
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT image_id FROM faces WHERE person_id IS NOT NULL ORDER BY image_id",
    )
    .fetch_all(pool)
    .await?)
}

/// Delete every face and every embedding, and that photos were looked at. The
/// names on photos stay. Returns how many faces there were.
pub async fn forget_all(pool: &SqlitePool) -> Result<u64> {
    let mut tx = pool.begin().await?;
    let n = sqlx::query("DELETE FROM faces").execute(&mut *tx).await?;
    sqlx::query("DELETE FROM face_scans")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(n.rows_affected())
}

/// The small picture of a face, JPEG. One that was not kept when the face was found
/// is cut from the photo's archive copy now, and kept.
pub async fn crop_of(state: &AppState, face_id: i64) -> Result<Vec<u8>> {
    let kept: Option<Vec<u8>> = sqlx::query_scalar("SELECT jpeg FROM face_crops WHERE face_id = ?")
        .bind(face_id)
        .fetch_optional(&state.db)
        .await?;
    if let Some(jpeg) = kept {
        return Ok(jpeg);
    }
    let (image_id, x, y, w, h): (i64, f32, f32, f32, f32) =
        sqlx::query_as("SELECT image_id, x, y, w, h FROM faces WHERE id = ?")
            .bind(face_id)
            .fetch_optional(&state.db)
            .await?
            .ok_or_else(|| anyhow!("face not found"))?;
    let img = crate::db::get_image(&state.db, image_id)
        .await?
        .ok_or_else(|| anyhow!("image not found"))?;
    let path = img
        .organized_path
        .map(|r| state.output_dir().join(r))
        .ok_or_else(|| anyhow!("The photo is not filed"))?;
    let jpeg =
        tauri::async_runtime::spawn_blocking(move || cut_out(&open_oriented(&path)?, (x, y, w, h)))
            .await??;
    sqlx::query(
        "INSERT INTO face_crops (face_id, jpeg) VALUES (?, ?)
         ON CONFLICT(face_id) DO UPDATE SET jpeg = excluded.jpeg",
    )
    .bind(face_id)
    .bind(&jpeg)
    .execute(&state.db)
    .await?;
    Ok(jpeg)
}

/// The faces in a picture, each lined up and run through the recognition model.
/// A face the model fails on is left out rather than failing the whole picture.
pub(crate) fn read_faces(img: &RgbImage, model_dir: &Path) -> Result<Vec<NewFace>> {
    let (w, h) = img.dimensions();
    let mut out = Vec::new();
    for found in crate::ml::find_faces(img, model_dir)? {
        match crate::ml::embed_face(&align(img, &found.landmarks), model_dir) {
            Ok(e) => {
                let mut face = describe(&found, w, h, e);
                face.crop = cut_out(img, (face.x, face.y, face.w, face.h)).ok();
                out.push(face);
            }
            Err(e) => log::warn!("a face could not be read: {e}"),
        }
    }
    Ok(out)
}

/// Look for the faces on a photo's archive copy as it is now, and store them.
/// A photo with no archive copy has none. Returns how many were found.
pub async fn scan_photo(state: &AppState, id: i64) -> Result<usize> {
    let img = crate::db::get_image(&state.db, id)
        .await?
        .ok_or_else(|| anyhow!("image not found"))?;
    let path = img
        .organized_path
        .map(|r| state.output_dir().join(r))
        .filter(|p| p.exists());
    let Some(path) = path else {
        let mut conn = state.db.acquire().await?;
        forget_photo(&mut conn, id).await?;
        return Ok(0);
    };
    // Taken before the file is read: an edit meanwhile leaves the token behind,
    // and the photo shows up as stale instead of the wrong faces being trusted.
    let token = token_of(&state.db, id).await?;
    let models = state.models_dir();
    let (size, faces) = tauri::async_runtime::spawn_blocking(move || {
        let img = open_oriented(&path)?;
        Ok::<_, anyhow::Error>((img.dimensions(), read_faces(&img, &models)?))
    })
    .await??;
    let named = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM faces WHERE image_id = ? AND person_id IS NOT NULL",
        )
        .bind(id)
        .fetch_one(&state.db)
        .await
    };
    let had = named().await?;
    let found = store(&state.db, id, &token, size, &faces).await?;
    // Names that carried over to the faces found now are written as their regions
    // again, and the regions of faces that did not are taken out.
    if had > 0 || named().await? > 0 {
        if let Some(img) = crate::db::get_image(&state.db, id).await? {
            if let Err(e) = crate::pipeline::refile(state, &img, true).await {
                log::warn!("face regions of image {id} not written: {e}");
            }
        }
    }
    Ok(found)
}

/// A folder for a test to work in, which is removed again when the test is done.
#[cfg(test)]
pub(crate) struct Scratch(std::path::PathBuf);

#[cfg(test)]
impl Scratch {
    pub(crate) fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("pa_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

#[cfg(test)]
impl std::ops::Deref for Scratch {
    type Target = std::path::PathBuf;
    fn deref(&self) -> &std::path::PathBuf {
        &self.0
    }
}

#[cfg(test)]
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imaging::open_oriented;
    use std::path::PathBuf;

    fn scratch(name: &str) -> Scratch {
        Scratch::new(name)
    }

    /// A unit vector pointing along axis `axis` of 512, tilted towards `other`.
    fn unit(axis: usize, other: usize, tilt: f32) -> Vec<f32> {
        let mut v = vec![0.0; 512];
        v[axis] = 1.0;
        v[other] += tilt;
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        v.iter().map(|x| x / n).collect()
    }

    fn face(x: f32, embedding: Vec<f32>) -> NewFace {
        NewFace {
            x,
            y: 0.2,
            w: 0.2,
            h: 0.3,
            score: 0.8,
            usable: true,
            embedding,
            crop: None,
        }
    }

    fn found(box_w: f32, score: f32, eyes: f32) -> FoundFace {
        let cx = 300.0;
        FoundFace {
            x1: cx - box_w / 2.0,
            y1: 100.0,
            x2: cx + box_w / 2.0,
            y2: 100.0 + box_w * 1.2,
            score,
            landmarks: [
                [cx - eyes / 2.0, 150.0],
                [cx + eyes / 2.0, 150.0],
                [cx, 180.0],
                [cx - eyes / 3.0, 210.0],
                [cx + eyes / 3.0, 210.0],
            ],
        }
    }

    async fn photo(pool: &SqlitePool, name: &str, filed: bool) -> i64 {
        let id = sqlx::query("INSERT INTO images (source_path, filename) VALUES (?, ?)")
            .bind(name)
            .bind(name)
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid();
        if filed {
            sqlx::query("UPDATE images SET organized_path = ? WHERE id = ?")
                .bind(format!("organized/{name}"))
                .bind(id)
                .execute(pool)
                .await
                .unwrap();
        }
        id
    }

    #[test]
    fn the_five_points_are_carried_onto_the_template() {
        // Twice as big, turned a quarter and moved: a similarity finds it exactly.
        let from = TEMPLATE.map(|[x, y]| [300.0 - 2.0 * y, 100.0 + 2.0 * x]);
        let [a, b, tx, ty] = similarity(&from, &TEMPLATE);
        for (f, t) in from.iter().zip(&TEMPLATE) {
            let x = a * f[0] - b * f[1] + tx;
            let y = b * f[0] + a * f[1] + ty;
            assert!((x - t[0]).abs() < 0.01 && (y - t[1]).abs() < 0.01, "{f:?}");
        }
        let [a, b, tx, ty] = similarity(&TEMPLATE, &TEMPLATE);
        assert!((a - 1.0).abs() < 1e-5 && b.abs() < 1e-5 && tx.abs() < 1e-3 && ty.abs() < 1e-3);
    }

    #[test]
    fn a_face_is_cut_out_upright_at_the_size_the_model_wants() {
        // A bright dot on the nose of a face drawn 2.5 times larger, and turned a
        // quarter: after lining up it sits at the nose of the template.
        let nose = TEMPLATE[2];
        let place = |p: [f32; 2]| [500.0 - 2.5 * p[1], 100.0 + 2.5 * p[0]];
        let mut img = RgbImage::from_pixel(600, 500, Rgb([20, 20, 20]));
        let c = place(nose);
        for dy in -6i32..=6 {
            for dx in -6i32..=6 {
                img.put_pixel(
                    (c[0] as i32 + dx) as u32,
                    (c[1] as i32 + dy) as u32,
                    Rgb([250, 250, 250]),
                );
            }
        }
        let crop = align(&img, &TEMPLATE.map(place));
        assert_eq!(crop.dimensions(), (FACE_SIZE, FACE_SIZE));
        let at = |x: f32, y: f32| crop.get_pixel(x.round() as u32, y.round() as u32)[0];
        assert!(at(nose[0], nose[1]) > 200);
        assert!(at(nose[0] + 20.0, nose[1]) < 60);
        assert!(at(nose[0], nose[1] - 20.0) < 60);
    }

    #[test]
    fn a_face_is_cut_out_as_a_small_square_with_its_surroundings() {
        // A grey picture with a white face at the right-hand edge.
        let mut img = RgbImage::from_pixel(400, 300, Rgb([60, 60, 60]));
        for y in 100..180 {
            for x in 320..400 {
                img.put_pixel(x, y, Rgb([255, 255, 255]));
            }
        }
        let jpeg = cut_out(&img, (0.8, 100.0 / 300.0, 0.2, 80.0 / 300.0)).unwrap();
        let small = image::load_from_memory(&jpeg).unwrap().to_rgb8();
        assert_eq!(small.dimensions(), (CROP, CROP));
        // The square sticks out to the right, so it is moved back in: the face is
        // on its right-hand side, and the middle of the face is white.
        assert!(small.get_pixel(CROP - 20, CROP / 2).0[0] > 200);
        assert!(small.get_pixel(5, 5).0[0] < 120);
        // A box that is the whole of a small picture still gives a picture.
        let tiny = RgbImage::from_pixel(30, 20, Rgb([200, 100, 50]));
        let jpeg = cut_out(&tiny, (0.0, 0.0, 1.0, 1.0)).unwrap();
        let small = image::load_from_memory(&jpeg).unwrap();
        assert_eq!((small.width(), small.height()), (CROP, CROP));
    }

    #[test]
    fn what_lies_outside_the_picture_is_black() {
        let img = RgbImage::from_pixel(60, 60, Rgb([200, 200, 200]));
        // A face at the corner, half of it outside.
        let crop = align(&img, &TEMPLATE.map(|[x, y]| [x - 50.0, y - 50.0]));
        assert_eq!(crop.get_pixel(0, 0)[0], 0);
        assert!(crop.get_pixel(80, 80)[0] > 150);
    }

    #[test]
    fn only_a_big_clear_face_seen_from_the_front_is_used() {
        let (w, h) = (1000, 800);
        let good = describe(&found(120.0, 0.8, 55.0), w, h, vec![1.0]);
        assert!(good.usable);
        assert!((good.x - 240.0 / 1000.0).abs() < 1e-6 && (good.w - 0.12).abs() < 1e-6);
        assert!((good.y - 0.125).abs() < 1e-6 && (good.h - 0.18).abs() < 1e-6);
        assert!(
            !describe(&found(38.0, 0.9, 17.0), w, h, vec![1.0]).usable,
            "too small"
        );
        assert!(describe(&found(40.0, 0.9, 17.0), w, h, vec![1.0]).usable);
        assert!(
            !describe(&found(120.0, 0.55, 55.0), w, h, vec![1.0]).usable,
            "not sure"
        );
        assert!(
            !describe(&found(120.0, 0.9, 20.0), w, h, vec![1.0]).usable,
            "turned away"
        );
        // A face cut off by the edge keeps its box inside the picture.
        let mut edge = found(120.0, 0.8, 55.0);
        edge.x1 = -30.0;
        edge.x2 = 90.0;
        let cut = describe(&edge, w, h, vec![1.0]);
        assert_eq!(cut.x, 0.0);
        assert!((cut.w - 0.09).abs() < 1e-6);
    }

    #[test]
    fn the_same_face_is_found_again_after_an_edit() {
        let (a, b, c) = (unit(0, 9, 0.0), unit(1, 9, 0.0), unit(2, 9, 0.0));
        let before = vec![a.clone(), b.clone()];
        // b slightly changed (a crop), a gone, c new, listed in another order.
        let after = vec![c.clone(), unit(1, 9, 0.15)];
        assert_eq!(carry_over(&before, &after), vec![None, Some(1)]);
        // Two new faces never take the same old one: the better match wins.
        assert_eq!(
            carry_over(std::slice::from_ref(&a), &[unit(0, 9, 0.4), a.clone()]),
            vec![None, Some(0)]
        );
        // Two people never count as one face.
        assert_eq!(carry_over(&[a], &[unit(0, 1, 1.5)]), vec![None]);
        assert_eq!(carry_over(&[], &[b]), vec![None]);
    }

    #[test]
    fn embeddings_survive_the_database() {
        let e: Vec<f32> = (0..512).map(|i| (i as f32).sin() / 16.0).collect();
        assert_eq!(from_blob(&to_blob(&e)), e);
    }

    #[test]
    fn edits_that_move_the_picture_change_the_token_and_the_others_do_not() {
        let base = (1, "base".to_string(), 0);
        let crop = (2, "crop".to_string(), 1);
        let colour = (3, "restore_color".to_string(), 2);
        let turn = (4, "rotate_left".to_string(), 3);
        let token = |s: &[(i64, String, i64)]| fold_token(s);
        let filed = token(std::slice::from_ref(&base));
        assert_eq!(filed, "1:1");
        assert_eq!(
            token(&[base.clone(), colour.clone()]),
            filed,
            "colour moves nothing"
        );
        let cropped = token(&[base.clone(), crop.clone()]);
        assert_ne!(cropped, filed);
        assert_eq!(
            token(&[base.clone(), crop.clone(), colour.clone()]),
            cropped
        );
        assert_ne!(token(&[base.clone(), crop, colour, turn]), cropped);
        // A step that nobody listed counts as moving the picture.
        assert_ne!(token(&[base.clone(), (5, "flatten".into(), 1)]), filed);
        let inverted = (6, crate::pipeline::INVERT_NEGATIVE.to_string(), 1);
        assert_ne!(
            token(&[base, inverted]),
            filed,
            "the faces found on a negative are not looked up on the positive"
        );
        assert!(!keeps_faces(crate::pipeline::INVERT_NEGATIVE));
        assert_eq!(token(&[]), "1:");
    }

    #[test]
    fn a_photo_is_looked_at_again_when_it_was_edited_since() {
        let dir = scratch("faces_todo");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let unfiled = photo(&pool, "a.jpg", false).await;
            let one = photo(&pool, "b.jpg", true).await;
            let two = photo(&pool, "c.jpg", true).await;
            for id in [one, two] {
                crate::db::add_snapshot(&pool, id, 0, "base", "x")
                    .await
                    .unwrap();
            }
            let all = todo(&pool, None).await.unwrap();
            assert_eq!(
                all,
                Todo {
                    new: vec![one, two],
                    stale: vec![]
                }
            );
            assert!(!all.new.contains(&unfiled));
            assert_eq!(todo(&pool, Some(&[two])).await.unwrap().new, vec![two]);

            // Both are looked at; only `one` is cropped afterwards.
            for id in [one, two] {
                let t = token_of(&pool, id).await.unwrap();
                store(&pool, id, &t, (100, 80), &[face(0.1, unit(0, 9, 0.0))])
                    .await
                    .unwrap();
            }
            assert_eq!(todo(&pool, None).await.unwrap(), Todo::default());
            crate::db::add_snapshot(&pool, one, 1, "crop", "y")
                .await
                .unwrap();
            crate::db::set_history_pos(&pool, one, 1).await.unwrap();
            assert_eq!(
                todo(&pool, None).await.unwrap(),
                Todo {
                    new: vec![],
                    stale: vec![one]
                }
            );
            // Undoing the crop puts the faces back where they were found.
            crate::db::set_history_pos(&pool, one, 0).await.unwrap();
            assert_eq!(todo(&pool, None).await.unwrap(), Todo::default());
            // A colour step moves nothing.
            crate::db::add_snapshot(&pool, two, 1, "restore_color", "z")
                .await
                .unwrap();
            crate::db::set_history_pos(&pool, two, 1).await.unwrap();
            assert_eq!(todo(&pool, None).await.unwrap(), Todo::default());
        });
    }

    #[test]
    fn the_faces_of_a_photo_are_given_only_while_it_is_as_it_was() {
        let dir = scratch("faces_of_photo");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let id = photo(&pool, "a.jpg", true).await;
            crate::db::add_snapshot(&pool, id, 0, "base", "x")
                .await
                .unwrap();
            let none = of_photo(&pool, id).await.unwrap();
            assert_eq!(
                (none.looked, none.fresh, none.faces.len()),
                (false, false, 0)
            );

            let t = token_of(&pool, id).await.unwrap();
            store(
                &pool,
                id,
                &t,
                (100, 80),
                &[face(0.6, unit(1, 9, 0.0)), face(0.1, unit(0, 9, 0.0))],
            )
            .await
            .unwrap();
            crate::people::add(&pool, &[id], &["Rosa Bühler".to_string()])
                .await
                .unwrap();
            let left: i64 = sqlx::query_scalar("SELECT id FROM faces ORDER BY x LIMIT 1")
                .fetch_one(&pool)
                .await
                .unwrap();
            link(&pool, id, left, "rosa bühler").await.unwrap();
            let got = of_photo(&pool, id).await.unwrap();
            assert_eq!((got.looked, got.fresh), (true, true));
            assert_eq!((got.width, got.height), (100, 80));
            // Left to right, with the name that is linked.
            assert_eq!(got.faces.len(), 2);
            assert_eq!(got.faces[0].id, left);
            assert_eq!(got.faces[0].person.as_deref(), Some("Rosa Bühler"));
            assert!(got.faces[0].x < got.faces[1].x);
            assert_eq!(got.faces[1].person, None);

            // Only the face with a name goes into the file, as the middle of its box.
            let wanted = regions_of(&pool, id).await.unwrap().unwrap();
            assert_eq!((wanted.width, wanted.height), (100, 80));
            assert_eq!(wanted.faces.len(), 1);
            assert_eq!(wanted.faces[0].name, "Rosa Bühler");
            assert_eq!(
                (wanted.faces[0].x, wanted.faces[0].w),
                (got.faces[0].x, got.faces[0].w)
            );
            unlink(&pool, id, left).await.unwrap();
            assert_eq!(regions_of(&pool, id).await.unwrap(), None);
            link(&pool, id, left, "rosa bühler").await.unwrap();

            // Edited since: looked at, but nothing to draw until it is looked at again.
            crate::db::add_snapshot(&pool, id, 1, "rotate_left", "y")
                .await
                .unwrap();
            crate::db::set_history_pos(&pool, id, 1).await.unwrap();
            let stale = of_photo(&pool, id).await.unwrap();
            assert_eq!(
                (stale.looked, stale.fresh, stale.faces.len()),
                (true, false, 0)
            );
            assert_eq!(regions_of(&pool, id).await.unwrap(), None);
            // Undone, the faces are where they were.
            crate::db::set_history_pos(&pool, id, 0).await.unwrap();
            assert!(regions_of(&pool, id).await.unwrap().is_some());
            // A step that moves nothing leaves them there.
            sqlx::query("DELETE FROM image_snapshots WHERE image_id = ? AND seq = 1")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            crate::db::add_snapshot(&pool, id, 1, "restore_color", "z")
                .await
                .unwrap();
            crate::db::set_history_pos(&pool, id, 1).await.unwrap();
            assert!(regions_of(&pool, id).await.unwrap().is_some());
            assert!(keeps_faces("restore_color") && !keeps_faces("rotate_left"));
        });
    }

    #[test]
    fn scans_that_were_split_and_backs_are_left_out() {
        let dir = scratch("faces_hidden");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let scan = photo(&pool, "scan.jpg", true).await;
            let cut = photo(&pool, "cut.jpg", true).await;
            let front = photo(&pool, "front.jpg", true).await;
            let back = photo(&pool, "back.jpg", true).await;
            sqlx::query("UPDATE images SET parent_id = ? WHERE id = ?")
                .bind(scan)
                .bind(cut)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("UPDATE images SET back_of = ? WHERE id = ?")
                .bind(front)
                .bind(back)
                .execute(&pool)
                .await
                .unwrap();
            assert_eq!(todo(&pool, None).await.unwrap().new, vec![cut, front]);
            assert_eq!(overview(&pool).await.unwrap().photos, 2);
        });
    }

    #[test]
    fn looking_again_keeps_what_was_linked_to_a_face() {
        let dir = scratch("faces_again");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let id = photo(&pool, "a.jpg", true).await;
            let (rosa, hans, other) = (unit(0, 9, 0.0), unit(1, 9, 0.0), unit(2, 9, 0.0));
            store(
                &pool,
                id,
                "1:1",
                (100, 80),
                &[face(0.1, rosa.clone()), face(0.5, hans.clone())],
            )
            .await
            .unwrap();
            crate::people::add(&pool, &[id], &["Rosa".to_string()])
                .await
                .unwrap();
            let rosa_id: i64 = sqlx::query_scalar("SELECT id FROM people")
                .fetch_one(&pool)
                .await
                .unwrap();
            sqlx::query("UPDATE faces SET person_id = ? WHERE ABS(x - 0.1) < 0.001")
                .bind(rosa_id)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("UPDATE faces SET ignored = 1 WHERE ABS(x - 0.5) < 0.001")
                .bind(rosa_id)
                .execute(&pool)
                .await
                .unwrap();
            let ids = |pool: SqlitePool| async move {
                sqlx::query_as::<_, (i64, f64, Option<i64>, bool)>(
                    "SELECT id, x, person_id, ignored FROM faces ORDER BY id",
                )
                .fetch_all(&pool)
                .await
                .unwrap()
            };
            let first = ids(pool.clone()).await;
            assert_eq!(first.len(), 2);

            // The photo was cropped: both faces moved, a third appeared.
            let moved = [
                face(0.3, unit(0, 9, 0.1)),
                face(0.6, unit(1, 9, 0.1)),
                face(0.8, other),
            ];
            assert_eq!(
                store(&pool, id, "1:1.2", (80, 80), &moved).await.unwrap(),
                3
            );
            let again = ids(pool.clone()).await;
            assert_eq!(again.len(), 3);
            assert_eq!(
                (again[0].0, again[1].0),
                (first[0].0, first[1].0),
                "same rows"
            );
            assert!((again[0].1 - 0.3).abs() < 1e-6);
            assert_eq!(again[0].2, Some(rosa_id));
            assert!(again[1].3 && !again[0].3 && !again[2].3);
            assert_eq!(again[2].2, None);

            // Rosa leaves the photo: the link goes, the face stays.
            crate::people::remove(&pool, &[id], &["Rosa".to_string()])
                .await
                .unwrap();
            let after = ids(pool.clone()).await;
            assert_eq!(after.len(), 3);
            assert!(after.iter().all(|f| f.2.is_none()));

            // A face that is gone from the picture is gone from the table.
            store(&pool, id, "1:1.2", (80, 80), &[face(0.3, unit(0, 9, 0.1))])
                .await
                .unwrap();
            assert_eq!(ids(pool.clone()).await.len(), 1);
        });
    }

    #[test]
    fn a_link_follows_a_name_that_is_merged_and_goes_with_the_photo() {
        let dir = scratch("faces_merge");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let (a, b) = (
                photo(&pool, "a.jpg", true).await,
                photo(&pool, "b.jpg", true).await,
            );
            store(&pool, a, "1:1", (10, 10), &[face(0.1, unit(0, 9, 0.0))])
                .await
                .unwrap();
            store(&pool, b, "1:1", (10, 10), &[face(0.1, unit(1, 9, 0.0))])
                .await
                .unwrap();
            crate::people::add(&pool, &[a], &["Rosa".to_string()])
                .await
                .unwrap();
            crate::people::add(&pool, &[b], &["Rosa B".to_string()])
                .await
                .unwrap();
            sqlx::query("UPDATE faces SET person_id = (SELECT person_id FROM image_people WHERE image_id = faces.image_id)")
                .execute(&pool)
                .await
                .unwrap();
            crate::people::rename(&pool, "Rosa B", "Rosa", true)
                .await
                .unwrap();
            let linked: Vec<Option<i64>> =
                sqlx::query_scalar("SELECT person_id FROM faces ORDER BY id")
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            assert!(linked[0].is_some() && linked[0] == linked[1], "{linked:?}");
            crate::db::delete_images(&pool, &[a]).await.unwrap();
            let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM faces")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(left, 1);
            let scans: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM face_scans")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(scans, 1);
        });
    }

    #[test]
    fn forgetting_deletes_every_face_and_leaves_the_names() {
        let dir = scratch("faces_forget");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let (a, b) = (
                photo(&pool, "a.jpg", true).await,
                photo(&pool, "b.jpg", true).await,
            );
            for id in [a, b] {
                store(
                    &pool,
                    id,
                    "1:",
                    (10, 10),
                    &[face(0.1, unit(0, 9, 0.0)), face(0.5, unit(1, 9, 0.0))],
                )
                .await
                .unwrap();
            }
            crate::people::add(&pool, &[a, b], &["Rosa".to_string()])
                .await
                .unwrap();
            let o = overview(&pool).await.unwrap();
            assert_eq!((o.photos, o.scanned, o.faces, o.usable), (2, 2, 4, 4));
            assert_eq!(forget_all(&pool).await.unwrap(), 4);
            let o = overview(&pool).await.unwrap();
            assert_eq!((o.photos, o.scanned, o.faces), (2, 0, 0));
            assert_eq!(todo(&pool, None).await.unwrap().new, vec![a, b]);
            let names: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM image_people")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(names, 2);
            // One photo started over forgets only its own.
            store(&pool, a, "1:", (10, 10), &[face(0.1, unit(0, 9, 0.0))])
                .await
                .unwrap();
            store(&pool, b, "1:", (10, 10), &[face(0.1, unit(0, 9, 0.0))])
                .await
                .unwrap();
            forget_photo(&mut pool.acquire().await.unwrap(), a)
                .await
                .unwrap();
            assert_eq!(overview(&pool).await.unwrap().faces, 1);
        });
    }

    #[test]
    fn the_recognition_model_is_checked_against_its_checksum() {
        assert_eq!(crate::ml::ARCFACE_SHA256.len(), 64);
        assert!(crate::ml::MODELS.iter().any(|m| m.key == "arcface"));
    }

    /// The folder with the models and the one with photographs, for the tests that
    /// run the real models; those are ignored, so that CI does not download them.
    /// `PHOTO_ARCHIVER_MODEL_DIR` may be empty, then `scrfd.onnx` and `arcface.onnx`
    /// are downloaded into it (and the download is checked). `PHOTO_ARCHIVER_FACE_PHOTOS`
    /// holds portraits named `<person>_<anything>.jpg`, several per person.
    fn real() -> (PathBuf, PathBuf) {
        let var = |k| PathBuf::from(std::env::var_os(k).expect(k));
        (
            var("PHOTO_ARCHIVER_MODEL_DIR"),
            var("PHOTO_ARCHIVER_FACE_PHOTOS"),
        )
    }

    /// Measures the real models on photographs: how alike photos of one person and
    /// of different people look to the network, and fails when they are not
    /// clearly apart. `cargo test --lib faces::tests::real_models -- --ignored
    /// --nocapture`.
    #[test]
    #[ignore = "needs the models and photographs"]
    fn real_models_tell_people_apart() {
        let (models, photos) = real();
        let mut paths: Vec<_> = std::fs::read_dir(photos)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "jpg" || e == "png"))
            .collect();
        paths.sort();
        let mut faces: Vec<(String, NewFace)> = Vec::new();
        for path in &paths {
            let img = open_oriented(path).unwrap();
            let name = path.file_stem().unwrap().to_string_lossy().to_string();
            let found = read_faces(&img, &models).unwrap();
            println!(
                "{name}: {}x{}, {} face(s)",
                img.width(),
                img.height(),
                found.len()
            );
            // The best face of a portrait is the person.
            faces.extend(found.into_iter().take(1).map(|f| (name.clone(), f)));
        }
        let who = |n: &str| n.split('_').next().unwrap().to_string();
        let (mut same, mut different) = (Vec::new(), Vec::new());
        for (i, (n, a)) in faces.iter().enumerate() {
            for (m, b) in &faces[i + 1..] {
                let c = cosine(&a.embedding, &b.embedding);
                if who(n) == who(m) {
                    same.push(c)
                } else {
                    different.push(c)
                }
            }
        }
        for (label, v) in [
            ("same person", &mut same),
            ("different people", &mut different),
        ] {
            v.sort_by(|a, b| a.total_cmp(b));
            let mean = v.iter().sum::<f32>() / v.len() as f32;
            println!(
                "{label}: {} pairs, min {:.2}, median {:.2}, mean {:.2}, max {:.2}",
                v.len(),
                v[0],
                v[v.len() / 2],
                mean,
                v[v.len() - 1]
            );
        }
        for t in [0.30, 0.35, 0.40, 0.45, 0.50] {
            println!(
                "at {t:.2}: {}/{} pairs of one person pass, {}/{} pairs of different people pass",
                same.iter().filter(|&&c| c >= t).count(),
                same.len(),
                different.iter().filter(|&&c| c >= t).count(),
                different.len()
            );
        }
        assert!(
            different[different.len() - 1] < 0.35,
            "two people come too close"
        );
        assert!(
            same[same.len() / 4] > 0.40,
            "one person comes out too different"
        );
    }

    /// Eight portraits shrunk to faces of 44 pixels and laid out on a 3200 × 2400
    /// canvas, as a family sitting on a big scan. The detector looks at 640 pixels
    /// at a time, which makes each face 9 pixels when it looks at the whole scan
    /// (it finds none that way); the tiles find them all.
    #[test]
    #[ignore = "needs the models and photographs"]
    fn real_models_find_small_faces_on_a_big_scan() {
        let (models, photos) = real();
        let names = [
            "twain_1867",
            "lincoln_1860a",
            "curie_1920",
            "douglass_1879",
            "roosevelt_1904",
            "einstein_1947",
            "twain_1871",
            "douglass_met",
        ];
        let mut canvas = RgbImage::from_pixel(3200, 2400, Rgb([90, 84, 78]));
        let mut at = Vec::new();
        for (i, name) in names.iter().enumerate() {
            let path = photos.join(format!("{name}.jpg"));
            let path = if path.exists() {
                path
            } else {
                path.with_extension("png")
            };
            let img = open_oriented(&path).unwrap();
            let face = crate::ml::find_faces(&img, &models).unwrap().remove(0);
            let k = 44.0 / (face.x2 - face.x1);
            let small = image::imageops::resize(
                &img,
                (img.width() as f32 * k) as u32,
                (img.height() as f32 * k) as u32,
                image::imageops::FilterType::Triangle,
            );
            // Spread over the canvas so that faces sit on tile edges as well.
            let (ox, oy) = (200 + (i as u32 % 4) * 780, 300 + (i as u32 / 4) * 1000);
            image::imageops::overlay(&mut canvas, &small, ox as i64, oy as i64);
            at.push((
                name,
                ox as f32 + (face.x1 + face.x2) / 2.0 * k,
                oy as f32 + (face.y1 + face.y2) / 2.0 * k,
            ));
        }
        let t = std::time::Instant::now();
        let found = crate::ml::find_faces(&canvas, &models).unwrap();
        println!(
            "{} faces on a {}x{} scan in {:?}",
            found.len(),
            canvas.width(),
            canvas.height(),
            t.elapsed()
        );
        for (name, cx, cy) in &at {
            let hit = found
                .iter()
                .any(|f| f.x1 < *cx && *cx < f.x2 && f.y1 < *cy && *cy < f.y2);
            println!("{name}: {}", if hit { "found" } else { "missed" });
        }
        let hits = at
            .iter()
            .filter(|(_, cx, cy)| {
                found
                    .iter()
                    .any(|f| f.x1 < *cx && *cx < f.x2 && f.y1 < *cy && *cy < f.y2)
            })
            .count();
        assert!(hits >= 7, "only {hits} of 8 faces found");
        assert!(found.len() <= 9, "faces found twice: {}", found.len());
    }
}
