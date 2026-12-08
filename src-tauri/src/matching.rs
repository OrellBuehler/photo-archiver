//! Who a face is. What is known about people comes from faces that are linked to
//! a name: the ones the user (or the naming of a whole group) linked, and the
//! ones that are unambiguous by themselves, a photo with exactly one face that
//! can be used and exactly one name. From those, a new face is matched to the
//! person whose face it is most like, when that is clear enough.

use std::collections::HashMap;

use anyhow::Result;
use serde::Serialize;
use sqlx::SqlitePool;

use crate::faces::{cosine, from_blob, token_of, tokens};

/// How alike a face must be to a known face of a person before the name is
/// suggested. Across 22 public-domain portraits of 6 people, up to 40 years
/// apart, faces of one person were this alike in 26 of 32 pairs and faces of
/// different people never were (the most alike pair of different people: 0.31).
pub const SUGGEST_MIN: f32 = 0.40;
/// How much better than the next person the best one must be.
pub const SUGGEST_MARGIN: f32 = 0.05;

/// A face whose person is known.
#[derive(Debug, Clone)]
pub struct Known {
    pub person: i64,
    pub image: i64,
    pub embedding: Vec<f32>,
}

/// The person among `known` that `face` is most like, with how like: the best
/// match of any of a person's faces counts, since a person looks different at 8
/// and at 60. Faces of the photo `image` itself are left out, as another face
/// of the same photo is someone else. Nothing is returned when the best person is
/// not alike enough, or not clearly more alike than the next one.
pub fn best_person(face: &[f32], known: &[Known], image: i64) -> Option<(i64, f32)> {
    let mut best: HashMap<i64, f32> = HashMap::new();
    for k in known.iter().filter(|k| k.image != image) {
        let c = cosine(face, &k.embedding);
        let e = best.entry(k.person).or_insert(f32::MIN);
        *e = e.max(c);
    }
    let mut ranked: Vec<(i64, f32)> = best.into_iter().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    let (person, score) = *ranked.first()?;
    let next = ranked.get(1).map_or(f32::MIN, |r| r.1);
    (score >= SUGGEST_MIN && score - next >= SUGGEST_MARGIN).then_some((person, score))
}

/// The names to suggest for the faces of a photo: for each face that has no name
/// yet, the person it is most like, unless that person is on the photo already.
/// A person is suggested once, for the face that is most like them. Returns
/// `(face, person, score)`, the surest first.
pub fn suggestions(
    faces: &[(i64, Vec<f32>)],
    known: &[Known],
    image: i64,
    on_photo: &[i64],
) -> Vec<(i64, i64, f32)> {
    let mut out: Vec<(i64, i64, f32)> = Vec::new();
    for (id, embedding) in faces {
        let Some((person, score)) = best_person(embedding, known, image) else {
            continue;
        };
        if on_photo.contains(&person) {
            continue;
        }
        match out.iter_mut().find(|o| o.1 == person) {
            Some(o) if o.2 < score => *o = (*id, person, score),
            Some(_) => {}
            None => out.push((*id, person, score)),
        }
    }
    out.sort_by(|a, b| b.2.total_cmp(&a.2));
    out
}

/// A name for a face of a photo, as the people field offers it.
#[derive(Debug, Serialize, PartialEq)]
pub struct Suggestion {
    pub face_id: i64,
    pub name: String,
    pub score: f32,
}

/// Every face whose person is known: faces linked to a name, and the only face of
/// a photo that has only one name. Faces of photos edited since they were looked at
/// count only when linked, since a crop may have taken the face out of the photo,
/// leaving the name for someone else.
pub async fn known_faces(pool: &SqlitePool) -> Result<Vec<Known>> {
    let rows: Vec<(i64, i64, Vec<u8>)> = sqlx::query_as(
        "SELECT image_id, person_id, embedding FROM faces
         WHERE person_id IS NOT NULL AND usable = 1 AND ignored = 0",
    )
    .fetch_all(pool)
    .await?;
    let mut known: Vec<Known> = rows
        .into_iter()
        .map(|(image, person, blob)| Known {
            person,
            image,
            embedding: from_blob(&blob),
        })
        .collect();
    let alone: Vec<(i64, i64, Vec<u8>, String)> = sqlx::query_as(
        "SELECT f.image_id, ip.person_id, f.embedding, s.token FROM faces f
         JOIN image_people ip ON ip.image_id = f.image_id
         JOIN face_scans s ON s.image_id = f.image_id
         WHERE f.person_id IS NULL AND f.usable = 1 AND f.ignored = 0
           AND (SELECT COUNT(*) FROM faces g
                WHERE g.image_id = f.image_id AND g.usable = 1 AND g.ignored = 0) = 1
           AND (SELECT COUNT(*) FROM image_people p WHERE p.image_id = f.image_id) = 1",
    )
    .fetch_all(pool)
    .await?;
    if !alone.is_empty() {
        let now = tokens(pool).await?;
        let none = crate::faces::fold_token(&[]);
        for (image, person, blob, token) in alone {
            if token == *now.get(&image).unwrap_or(&none) {
                known.push(Known {
                    person,
                    image,
                    embedding: from_blob(&blob),
                });
            }
        }
    }
    Ok(known)
}

/// The names to suggest for a photo: for its faces that nobody is linked to, the
/// person they are most like (see `best_person`). Nothing for a photo edited
/// since its faces were found.
pub async fn suggest(pool: &SqlitePool, image: i64) -> Result<Vec<Suggestion>> {
    let seen: Option<String> =
        sqlx::query_scalar("SELECT token FROM face_scans WHERE image_id = ?")
            .bind(image)
            .fetch_optional(pool)
            .await?;
    if seen != Some(token_of(pool, image).await?) {
        return Ok(Vec::new());
    }
    let faces: Vec<(i64, Vec<u8>, Option<i64>)> = sqlx::query_as(
        "SELECT id, embedding, person_id FROM faces
         WHERE image_id = ? AND usable = 1 AND ignored = 0 ORDER BY id",
    )
    .bind(image)
    .fetch_all(pool)
    .await?;
    let on_photo: Vec<i64> =
        sqlx::query_scalar("SELECT person_id FROM image_people WHERE image_id = ?")
            .bind(image)
            .fetch_all(pool)
            .await?;
    // The only face of a photo with one name is that person's already.
    let alone = faces.len() == 1 && on_photo.len() == 1;
    let open: Vec<(i64, Vec<f32>)> = faces
        .into_iter()
        .filter(|(_, _, person)| person.is_none() && !alone)
        .map(|(id, blob, _)| (id, from_blob(&blob)))
        .collect();
    if open.is_empty() {
        return Ok(Vec::new());
    }
    let known = known_faces(pool).await?;
    let mut out = Vec::new();
    for (face_id, person, score) in suggestions(&open, &known, image, &on_photo) {
        let name: String = sqlx::query_scalar("SELECT name FROM people WHERE id = ?")
            .bind(person)
            .fetch_one(pool)
            .await?;
        out.push(Suggestion {
            face_id,
            name,
            score,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::faces::{store, NewFace};

    /// A unit vector along axis `axis`, tilted `tilt` towards axis `other`: two of
    /// these on one axis are alike, on different axes are not.
    fn unit(axis: usize, other: usize, tilt: f32) -> Vec<f32> {
        let mut v = vec![0.0; 512];
        v[axis] = 1.0;
        v[other] += tilt;
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        v.iter().map(|x| x / n).collect()
    }

    fn known(person: i64, image: i64, embedding: Vec<f32>) -> Known {
        Known {
            person,
            image,
            embedding,
        }
    }

    fn face(embedding: Vec<f32>) -> NewFace {
        NewFace {
            x: 0.1,
            y: 0.1,
            w: 0.2,
            h: 0.3,
            score: 0.9,
            usable: true,
            embedding,
            crop: None,
        }
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pa_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn photo(pool: &SqlitePool, name: &str) -> i64 {
        let id = sqlx::query(
            "INSERT INTO images (source_path, filename, organized_path) VALUES (?, ?, ?)",
        )
        .bind(name)
        .bind(name)
        .bind(format!("organized/{name}"))
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid();
        crate::db::add_snapshot(pool, id, 0, "base", "x")
            .await
            .unwrap();
        id
    }

    /// A filed photo whose faces were looked at, with these names.
    async fn seen(pool: &SqlitePool, name: &str, faces: &[Vec<f32>], names: &[&str]) -> i64 {
        let id = photo(pool, name).await;
        let list: Vec<NewFace> = faces.iter().cloned().map(face).collect();
        let token = token_of(pool, id).await.unwrap();
        store(pool, id, &token, (100, 100), &list).await.unwrap();
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        crate::people::add(pool, &[id], &names).await.unwrap();
        id
    }

    async fn names(pool: &SqlitePool, id: i64) -> Vec<String> {
        suggest(pool, id)
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect()
    }

    #[test]
    fn a_face_is_matched_to_the_person_it_is_most_like_when_that_is_clear() {
        let people = [
            known(1, 10, unit(0, 9, 0.0)),
            known(1, 11, unit(1, 9, 0.0)),
            known(2, 12, unit(2, 9, 0.0)),
        ];
        // Alike to either of person 1's faces: a person looks different over the years.
        let (who, score) = best_person(&unit(1, 9, 0.2), &people, 99).unwrap();
        assert_eq!(who, 1);
        assert!(score > 0.9);
        // Not alike to anyone.
        assert_eq!(best_person(&unit(5, 9, 0.0), &people, 99), None);
        // Alike to two people about the same: no guess.
        let mixed: Vec<f32> = unit(0, 2, 1.0);
        assert_eq!(best_person(&mixed, &people, 99), None);
        // Alike enough, but not by enough: 0.72 against 0.69.
        let close = [known(1, 10, unit(0, 9, 0.0)), known(2, 11, unit(2, 9, 0.0))];
        let q = unit(0, 2, 0.96);
        let (a, b) = (
            cosine(&q, &close[0].embedding),
            cosine(&q, &close[1].embedding),
        );
        assert!(a > SUGGEST_MIN && a - b < SUGGEST_MARGIN, "{a} {b}");
        assert_eq!(best_person(&q, &close, 99), None);
        // The faces of the photo itself are someone else.
        assert_eq!(best_person(&unit(0, 9, 0.0), &people, 10), None);
        assert_eq!(best_person(&unit(0, 9, 0.0), &[], 10), None);
    }

    #[test]
    fn a_person_is_suggested_once_and_not_when_on_the_photo_already() {
        let people = [known(1, 10, unit(0, 9, 0.0)), known(2, 11, unit(1, 9, 0.0))];
        let faces = [
            (101, unit(0, 9, 0.3)),
            (102, unit(0, 9, 0.05)),
            (103, unit(1, 9, 0.0)),
            (104, unit(7, 9, 0.0)),
        ];
        let got = suggestions(&faces, &people, 50, &[]);
        assert_eq!(
            got.iter().map(|g| (g.0, g.1)).collect::<Vec<_>>(),
            vec![(103, 2), (102, 1)]
        );
        assert!(got[0].2 >= got[1].2);
        let got = suggestions(&faces, &people, 50, &[1]);
        assert_eq!(got.iter().map(|g| g.1).collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn a_lone_face_with_a_lone_name_is_what_the_next_photo_is_matched_to() {
        let dir = scratch("match_alone");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let rosa = seen(&pool, "rosa.jpg", &[unit(0, 9, 0.0)], &["Rosa Bühler"]).await;
            let next = seen(&pool, "next.jpg", &[unit(0, 9, 0.2)], &[]).await;
            let got = suggest(&pool, next).await.unwrap();
            assert_eq!(got.len(), 1);
            assert_eq!(got[0].name, "Rosa Bühler");
            assert!(got[0].score > 0.9);

            // Another photo of her, with her name: nothing to suggest, she is there.
            let third = seen(&pool, "third.jpg", &[unit(0, 9, 0.1)], &["rosa bühler"]).await;
            assert!(names(&pool, third).await.is_empty());

            // A second name on the photo makes it ambiguous: whose face is it?
            crate::people::add(&pool, &[rosa], &["Hans".to_string()])
                .await
                .unwrap();
            crate::people::add(&pool, &[third], &["Hans".to_string()])
                .await
                .unwrap();
            assert!(names(&pool, next).await.is_empty());
            // Two faces and one name is just as unclear.
            crate::people::remove(&pool, &[rosa, third], &["Hans".to_string()])
                .await
                .unwrap();
            assert_eq!(names(&pool, next).await, vec!["Rosa Bühler"]);
            store(
                &pool,
                rosa,
                &token_of(&pool, rosa).await.unwrap(),
                (100, 100),
                &[face(unit(0, 9, 0.0)), face(unit(3, 9, 0.0))],
            )
            .await
            .unwrap();
            store(
                &pool,
                third,
                &token_of(&pool, third).await.unwrap(),
                (100, 100),
                &[face(unit(0, 9, 0.1)), face(unit(4, 9, 0.0))],
            )
            .await
            .unwrap();
            assert!(names(&pool, next).await.is_empty());
        });
    }

    #[test]
    fn a_face_linked_by_hand_is_known_whatever_else_is_on_the_photo() {
        let dir = scratch("match_linked");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let group = seen(
                &pool,
                "group.jpg",
                &[unit(0, 9, 0.0), unit(1, 9, 0.0), unit(2, 9, 0.0)],
                &["Rosa", "Hans"],
            )
            .await;
            let next = seen(&pool, "next.jpg", &[unit(1, 9, 0.15)], &[]).await;
            assert!(names(&pool, next).await.is_empty(), "nobody is linked yet");
            let hans: i64 = sqlx::query_scalar(
                "SELECT id FROM faces WHERE image_id = ? ORDER BY id LIMIT 1 OFFSET 1",
            )
            .bind(group)
            .fetch_one(&pool)
            .await
            .unwrap();
            crate::faces::link(&pool, group, hans, "hans")
                .await
                .unwrap();
            assert_eq!(names(&pool, next).await, vec!["Hans"]);

            // Not a name that is not on the photo, nor a face of another photo.
            assert!(crate::faces::link(&pool, group, hans, "Anna")
                .await
                .is_err());
            assert!(crate::faces::link(&pool, next, hans, "Hans").await.is_err());
            assert_eq!(names(&pool, next).await, vec!["Hans"]);

            // Unlinking takes the knowledge away; the name stays on the photo.
            crate::faces::unlink(&pool, group, hans).await.unwrap();
            assert!(names(&pool, next).await.is_empty());
            crate::faces::link(&pool, group, hans, "Hans")
                .await
                .unwrap();
            // Taking Hans off the photo takes the link with it.
            crate::people::remove(&pool, &[group], &["Hans".to_string()])
                .await
                .unwrap();
            assert!(names(&pool, next).await.is_empty());
            let linked: Option<i64> =
                sqlx::query_scalar("SELECT person_id FROM faces WHERE id = ?")
                    .bind(hans)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(linked, None);
        });
    }

    #[test]
    fn a_photo_edited_since_is_neither_trusted_nor_given_names() {
        let dir = scratch("match_stale");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let rosa = seen(&pool, "rosa.jpg", &[unit(0, 9, 0.0)], &["Rosa"]).await;
            let next = seen(&pool, "next.jpg", &[unit(0, 9, 0.2)], &[]).await;
            assert_eq!(names(&pool, next).await, vec!["Rosa"]);
            // The lone face of Rosa's photo is cropped: the box may be elsewhere now.
            crate::db::add_snapshot(&pool, rosa, 1, "crop", "y")
                .await
                .unwrap();
            crate::db::set_history_pos(&pool, rosa, 1).await.unwrap();
            assert!(names(&pool, next).await.is_empty());
            // The photo that wants a name is cropped as well.
            crate::db::set_history_pos(&pool, rosa, 0).await.unwrap();
            assert_eq!(names(&pool, next).await, vec!["Rosa"]);
            crate::db::add_snapshot(&pool, next, 1, "rotate_left", "z")
                .await
                .unwrap();
            crate::db::set_history_pos(&pool, next, 1).await.unwrap();
            assert!(names(&pool, next).await.is_empty());
        });
    }

    #[test]
    fn small_faces_and_faces_set_aside_are_not_used() {
        let dir = scratch("match_small");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let rosa = seen(&pool, "rosa.jpg", &[unit(0, 9, 0.0)], &["Rosa"]).await;
            let next = seen(&pool, "next.jpg", &[unit(0, 9, 0.2)], &[]).await;
            assert_eq!(names(&pool, next).await, vec!["Rosa"]);
            sqlx::query("UPDATE faces SET usable = 0 WHERE image_id = ?")
                .bind(next)
                .execute(&pool)
                .await
                .unwrap();
            assert!(
                names(&pool, next).await.is_empty(),
                "a small face is not given a name"
            );
            sqlx::query("UPDATE faces SET usable = 1 WHERE image_id = ?")
                .bind(next)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("UPDATE faces SET usable = 0 WHERE image_id = ?")
                .bind(rosa)
                .execute(&pool)
                .await
                .unwrap();
            assert!(
                names(&pool, next).await.is_empty(),
                "nor is it a name to go by"
            );
            sqlx::query("UPDATE faces SET usable = 1, ignored = 1 WHERE image_id = ?")
                .bind(rosa)
                .execute(&pool)
                .await
                .unwrap();
            assert!(names(&pool, next).await.is_empty());
        });
    }

    /// With the real models: two people are named on one photo each; the other
    /// portraits of them are suggested the right name, and portraits of people
    /// nobody has named are not given any. Set `PHOTO_ARCHIVER_MODEL_DIR` and
    /// `PHOTO_ARCHIVER_FACE_PHOTOS` as for the tests in `faces`.
    #[test]
    #[ignore = "needs the models and photographs"]
    fn real_models_suggest_the_right_name() {
        let var = |k| std::path::PathBuf::from(std::env::var_os(k).expect(k));
        let (models, photos) = (
            var("PHOTO_ARCHIVER_MODEL_DIR"),
            var("PHOTO_ARCHIVER_FACE_PHOTOS"),
        );
        let dir = scratch("match_real");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let mut ids = std::collections::HashMap::new();
            let mut files: Vec<_> = std::fs::read_dir(&photos)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            files.sort();
            for path in files {
                let name = path.file_stem().unwrap().to_string_lossy().to_string();
                let img = crate::imaging::open_oriented(&path).unwrap();
                let faces = crate::faces::read_faces(&img, &models).unwrap();
                let id = photo(&pool, &name).await;
                let token = token_of(&pool, id).await.unwrap();
                store(&pool, id, &token, img.dimensions(), &faces[..1])
                    .await
                    .unwrap();
                ids.insert(name, id);
            }
            for (file, who) in [
                ("twain_1867", "Mark Twain"),
                ("roosevelt_1904", "Theodore Roosevelt"),
                ("douglass_1856", "Frederick Douglass"),
            ] {
                crate::people::add(&pool, &[ids[file]], &[who.to_string()])
                    .await
                    .unwrap();
            }
            let mut sorted: Vec<_> = ids.iter().collect();
            sorted.sort();
            let (mut right, mut wrong, mut silent) = (0, 0, 0);
            for (file, id) in sorted {
                let given = suggest(&pool, *id).await.unwrap();
                let person = file.split('_').next().unwrap();
                let expect = match person {
                    "twain" => Some("Mark Twain"),
                    "roosevelt" => Some("Theodore Roosevelt"),
                    "douglass" => Some("Frederick Douglass"),
                    _ => None,
                };
                let named =
                    ["twain_1867", "roosevelt_1904", "douglass_1856"].contains(&file.as_str());
                let got = given.first().map(|g| g.name.as_str());
                println!(
                    "{file}: {:?} {}",
                    got,
                    given
                        .first()
                        .map_or(String::new(), |g| format!("{:.2}", g.score))
                );
                if named {
                    continue;
                }
                match (got, expect) {
                    (Some(g), Some(e)) if g == e => right += 1,
                    (Some(_), _) => wrong += 1,
                    (None, _) => silent += 1,
                }
            }
            println!("right {right}, wrong {wrong}, nothing suggested {silent}");
            assert_eq!(wrong, 0);
            assert!(right >= 6);
        });
    }
}
