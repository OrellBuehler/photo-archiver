//! The people on photos. Names are free text; what makes two entries the same
//! person is their `key`, so `rosa bühler`, `Rosa  Bühler ` and `ROSA BÜHLER` are
//! one person, shown in the spelling first typed. `Buehler` is not `Bühler`.
//! A person nobody is on any more is dropped.

use std::collections::HashSet;

use anyhow::{bail, ensure, Result};
use serde::Serialize;
use sqlx::{QueryBuilder, Sqlite, SqliteConnection, SqlitePool};
use unicode_normalization::UnicodeNormalization;

use crate::models::FilterCountItem;

pub const MAX_NAME: usize = 80;
pub const MAX_PER_PHOTO: usize = 30;

/// The names on a photo, in the order they were added.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
#[serde(transparent)]
pub struct People(pub Vec<String>);

impl std::ops::Deref for People {
    type Target = [String];
    fn deref(&self) -> &[String] {
        &self.0
    }
}

/// How the database hands them over: the names joined by a unit separator. (sqlx
/// can only convert a column with `TryFrom`.)
#[allow(clippy::infallible_try_from)]
impl TryFrom<Option<String>> for People {
    type Error = std::convert::Infallible;

    fn try_from(joined: Option<String>) -> Result<Self, Self::Error> {
        Ok(People(
            joined
                .iter()
                .flat_map(|j| j.split('\u{1f}'))
                .map(String::from)
                .collect(),
        ))
    }
}

/// A name as it is kept: Unicode NFC, any run of white space one space, no
/// control or invisible characters, no commas or semicolons (they separate
/// names), no blank ends, at most `MAX_NAME` characters.
pub fn clean(raw: &str) -> String {
    let nfc: String = raw.nfc().collect();
    let words: Vec<&str> = nfc
        .split(|c: char| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, ',' | ';' | '\u{200b}' | '\u{2060}' | '\u{feff}')
        })
        .filter(|w| !w.is_empty())
        .collect();
    let name: String = words.join(" ").chars().take(MAX_NAME).collect();
    name.trim_end().to_string()
}

/// What decides that two names are the same person: the clean name with its
/// case folded, which is upper case and back to lower case, so `ß` is `ss` as
/// in `Strauß` and `STRAUSS`. Accents are kept: `ü` is not `u`, nor `ue`.
pub fn key(name: &str) -> String {
    clean(name)
        .to_uppercase()
        .to_lowercase()
        .nfc()
        .collect::<String>()
}

/// Clean names without blanks or repeats; the first spelling of a person stays.
pub fn normalise<S: AsRef<str>>(names: &[S]) -> Vec<String> {
    let mut seen = HashSet::new();
    names
        .iter()
        .map(|n| clean(n.as_ref()))
        .filter(|n| !n.is_empty() && seen.insert(key(n)))
        .collect()
}

fn too_many() -> anyhow::Error {
    anyhow::anyhow!("A photo can have at most {MAX_PER_PHOTO} people")
}

async fn resolve(conn: &mut SqliteConnection, name: &str) -> Result<i64> {
    let key = key(name);
    if let Some(id) = sqlx::query_scalar("SELECT id FROM people WHERE key = ?")
        .bind(&key)
        .fetch_optional(&mut *conn)
        .await?
    {
        return Ok(id);
    }
    Ok(sqlx::query("INSERT INTO people (key, name) VALUES (?, ?)")
        .bind(&key)
        .bind(name)
        .execute(conn)
        .await?
        .last_insert_rowid())
}

async fn on_photo(conn: &mut SqliteConnection, id: i64) -> Result<Vec<i64>> {
    Ok(
        sqlx::query_scalar("SELECT person_id FROM image_people WHERE image_id = ? ORDER BY rowid")
            .bind(id)
            .fetch_all(conn)
            .await?,
    )
}

async fn touch(conn: &mut SqliteConnection, id: i64) -> Result<()> {
    sqlx::query("UPDATE images SET updated_at = datetime('now') WHERE id = ?")
        .bind(id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Drop the people nobody is on any more, and the links from faces to a name that
/// is no longer on the photo.
pub async fn prune(conn: &mut SqliteConnection) -> Result<()> {
    crate::faces::tidy(conn).await?;
    sqlx::query(
        "DELETE FROM people WHERE NOT EXISTS
           (SELECT 1 FROM image_people ip WHERE ip.person_id = people.id)",
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Make these the people on the photo, in this order.
pub async fn set(pool: &SqlitePool, id: i64, names: &[String]) -> Result<()> {
    let names = normalise(names);
    ensure!(names.len() <= MAX_PER_PHOTO, too_many());
    let mut tx = pool.begin().await?;
    let mut wanted = Vec::with_capacity(names.len());
    for name in &names {
        wanted.push(resolve(&mut tx, name).await?);
    }
    if on_photo(&mut tx, id).await? != wanted {
        sqlx::query("DELETE FROM image_people WHERE image_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        for person in wanted {
            sqlx::query("INSERT INTO image_people (image_id, person_id) VALUES (?, ?)")
                .bind(id)
                .bind(person)
                .execute(&mut *tx)
                .await?;
        }
        touch(&mut tx, id).await?;
    }
    prune(&mut tx).await?;
    tx.commit().await?;
    Ok(())
}

/// Put these people on each of the photos, after the ones already there.
pub async fn add(pool: &SqlitePool, ids: &[i64], names: &[String]) -> Result<()> {
    let names = normalise(names);
    if names.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    let mut wanted = Vec::with_capacity(names.len());
    for name in &names {
        wanted.push(resolve(&mut tx, name).await?);
    }
    for &id in ids {
        let have = on_photo(&mut tx, id).await?;
        let missing: Vec<i64> = wanted
            .iter()
            .copied()
            .filter(|p| !have.contains(p))
            .collect();
        if missing.is_empty() {
            continue;
        }
        ensure!(have.len() + missing.len() <= MAX_PER_PHOTO, too_many());
        for person in missing {
            sqlx::query("INSERT INTO image_people (image_id, person_id) VALUES (?, ?)")
                .bind(id)
                .bind(person)
                .execute(&mut *tx)
                .await?;
        }
        touch(&mut tx, id).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Take these people off each of the photos.
pub async fn remove(pool: &SqlitePool, ids: &[i64], names: &[String]) -> Result<()> {
    let names = normalise(names);
    if names.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    let mut gone = Vec::new();
    for name in &names {
        let found: Option<i64> = sqlx::query_scalar("SELECT id FROM people WHERE key = ?")
            .bind(key(name))
            .fetch_optional(&mut *tx)
            .await?;
        gone.extend(found);
    }
    for &id in ids {
        let have = on_photo(&mut tx, id).await?;
        if !have.iter().any(|p| gone.contains(p)) {
            continue;
        }
        for person in &gone {
            sqlx::query("DELETE FROM image_people WHERE image_id = ? AND person_id = ?")
                .bind(id)
                .bind(person)
                .execute(&mut *tx)
                .await?;
        }
        touch(&mut tx, id).await?;
    }
    prune(&mut tx).await?;
    tx.commit().await?;
    Ok(())
}

/// Give the photo `to` the people of the photo `from`.
pub async fn copy(conn: &mut SqliteConnection, from: i64, to: i64) -> Result<()> {
    sqlx::query(
        "INSERT INTO image_people (image_id, person_id)
         SELECT ?, person_id FROM image_people WHERE image_id = ? ORDER BY rowid",
    )
    .bind(to)
    .bind(from)
    .execute(conn)
    .await?;
    Ok(())
}

/// Every photo any of these people is on.
pub async fn photos_of(pool: &SqlitePool, names: &[String]) -> Result<Vec<i64>> {
    let keys: Vec<String> = names.iter().map(|n| key(n)).collect();
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new(
        "SELECT DISTINCT ip.image_id FROM image_people ip JOIN people p ON p.id = ip.person_id
         WHERE p.key IN (",
    );
    let mut sep = qb.separated(", ");
    for k in keys {
        sep.push_bind(k);
    }
    qb.push(") ORDER BY ip.image_id");
    Ok(qb.build_query_scalar().fetch_all(pool).await?)
}

/// The people on any of these photos, and on how many of them each is, the
/// most first.
pub async fn on_photos(pool: &SqlitePool, ids: &[i64]) -> Result<Vec<FilterCountItem>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new(
        "SELECT p.name, COUNT(*) AS n FROM image_people ip JOIN people p ON p.id = ip.person_id
         WHERE ip.image_id IN (",
    );
    let mut sep = qb.separated(", ");
    for id in ids {
        sep.push_bind(*id);
    }
    qb.push(") GROUP BY p.id ORDER BY n DESC, p.name");
    let rows: Vec<(String, i64)> = qb.build_query_as().fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|(value, count)| FilterCountItem { value, count })
        .collect())
}

/// What renaming a person came to.
#[derive(Debug, Serialize)]
pub struct Renamed {
    /// The name the person has now. When the new name is another person's
    /// and it was not asked to merge, the name of that person.
    pub name: String,
    /// Someone else already has that name: nothing was changed, and asked
    /// again with `force` the two become one person, in the new spelling.
    pub collides: bool,
    pub merged: bool,
    /// How many photos the person being renamed is on.
    pub photos: i64,
}

/// Change how a person is spelled, everywhere at once. A new name that is
/// another person's merges the two, once `force` says so.
pub async fn rename(pool: &SqlitePool, from: &str, to: &str, force: bool) -> Result<Renamed> {
    let to = clean(to);
    ensure!(!to.is_empty(), "A name cannot be empty");
    let mut tx = pool.begin().await?;
    let Some((id, old)): Option<(i64, String)> =
        sqlx::query_as("SELECT id, name FROM people WHERE key = ?")
            .bind(key(from))
            .fetch_optional(&mut *tx)
            .await?
    else {
        bail!("Nobody is called {}", clean(from));
    };
    let photos: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM image_people WHERE person_id = ?")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let other: Option<(i64, String)> =
        sqlx::query_as("SELECT id, name FROM people WHERE key = ? AND id <> ?")
            .bind(key(&to))
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let merged = match other {
        None => {
            sqlx::query("UPDATE people SET key = ?, name = ? WHERE id = ?")
                .bind(key(&to))
                .bind(&to)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            false
        }
        Some((_, name)) if !force => {
            return Ok(Renamed {
                name,
                collides: true,
                merged: false,
                photos,
            });
        }
        Some((other, _)) => {
            sqlx::query("UPDATE OR IGNORE image_people SET person_id = ? WHERE person_id = ?")
                .bind(other)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE faces SET person_id = ? WHERE person_id = ?")
                .bind(other)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM people WHERE id = ?")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE people SET name = ? WHERE id = ?")
                .bind(&to)
                .bind(other)
                .execute(&mut *tx)
                .await?;
            true
        }
    };
    if merged || to != old {
        sqlx::query(
            "UPDATE images SET updated_at = datetime('now') WHERE id IN
               (SELECT image_id FROM image_people WHERE person_id IN
                 (SELECT id FROM people WHERE key = ?))",
        )
        .bind(key(&to))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Renamed {
        name: to,
        collides: false,
        merged,
        photos,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_person_however_the_name_is_typed() {
        let same = [
            "Rosa Bühler",
            "rosa bühler",
            "ROSA BÜHLER",
            "  Rosa   Bühler ",
            "Rosa\tBühler",
            "Rosa\u{a0}Bühler",
            "Rosa Bu\u{308}hler",
            "Rosa\u{200b} Bühler",
        ];
        for n in same {
            assert_eq!(key(n), key("Rosa Bühler"), "{n:?}");
        }
        for n in &same[3..] {
            assert_eq!(clean(n), "Rosa Bühler", "{n:?}");
        }
        assert_eq!(clean("rosa bühler"), "rosa bühler");
        assert_eq!(key("Strauß"), key("STRAUSS"));
    }

    #[test]
    fn different_spellings_stay_different_people() {
        assert_ne!(key("Rosa Buehler"), key("Rosa Bühler"));
        assert_ne!(key("Rosa Buhler"), key("Rosa Bühler"));
        assert_ne!(key("Rosa Bühler"), key("Rosa Bühler-Meier"));
        assert_ne!(key("Anna Maria"), key("Annamaria"));
    }

    #[test]
    fn a_name_has_no_separators_or_control_characters() {
        assert_eq!(clean("Müller, Hans"), "Müller Hans");
        assert_eq!(clean("a;b\nc\u{0}d"), "a b c d");
        assert_eq!(clean(" \t "), "");
        assert_eq!(clean(&"x".repeat(200)).chars().count(), MAX_NAME);
        assert_eq!(
            clean(&format!("{} y", "x".repeat(MAX_NAME - 1))).len(),
            MAX_NAME - 1
        );
    }

    #[test]
    fn a_list_of_names_loses_blanks_and_repeats() {
        assert_eq!(
            normalise(&[" Rosa Bühler", "", "hans", "ROSA  BÜHLER", " , ", "Anna"]),
            ["Rosa Bühler", "hans", "Anna"]
        );
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pa_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn photo(pool: &SqlitePool, name: &str) -> i64 {
        sqlx::query("INSERT INTO images (source_path, filename) VALUES (?, ?)")
            .bind(name)
            .bind(name)
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid()
    }

    async fn on(pool: &SqlitePool, id: i64) -> Vec<String> {
        crate::db::get_image(pool, id)
            .await
            .unwrap()
            .unwrap()
            .people
            .0
    }

    async fn rows(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM people")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|n| n.to_string()).collect()
    }

    fn filter(person: Option<&str>, search: Option<&str>) -> crate::models::ImageFilters {
        crate::models::ImageFilters {
            person: person.map(String::from),
            search: search.map(String::from),
            ..Default::default()
        }
    }

    #[test]
    fn typing_a_name_again_attaches_the_person_in_the_spelling_first_typed() {
        let dir = scratch("people_same");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let (a, b, c) = (
                photo(&pool, "a.jpg").await,
                photo(&pool, "b.jpg").await,
                photo(&pool, "c.jpg").await,
            );
            set(&pool, a, &strings(&["rosa bühler", "Hans"]))
                .await
                .unwrap();
            set(&pool, b, &strings(&["ROSA  BÜHLER ", "Rosa Buehler"]))
                .await
                .unwrap();
            set(&pool, c, &strings(&["Hans", "hans", " "]))
                .await
                .unwrap();
            assert_eq!(on(&pool, a).await, ["rosa bühler", "Hans"]);
            assert_eq!(on(&pool, b).await, ["rosa bühler", "Rosa Buehler"]);
            assert_eq!(on(&pool, c).await, ["Hans"]);
            assert_eq!(rows(&pool).await, 3);

            let counts = crate::db::image_stats(&pool, &filter(None, None))
                .await
                .unwrap()
                .people;
            let counts: Vec<(&str, i64)> =
                counts.iter().map(|p| (p.value.as_str(), p.count)).collect();
            assert_eq!(
                counts,
                [("Hans", 2), ("rosa bühler", 2), ("Rosa Buehler", 1)]
            );

            let ids = |f| {
                let pool = &pool;
                async move { crate::db::list_image_ids(pool, &f).await.unwrap() }
            };
            assert_eq!(ids(filter(Some("Rosa Bühler"), None)).await, [a, b]);
            assert_eq!(ids(filter(Some("ROSA BÜHLER"), None)).await, [a, b]);
            assert_eq!(ids(filter(Some("Rosa Buehler"), None)).await, [b]);
            assert!(ids(filter(Some("Rosa"), None)).await.is_empty());
            // Search finds names by a part of one, whatever the case, umlauts included.
            assert_eq!(ids(filter(None, Some("bühler"))).await, [a, b]);
            assert_eq!(ids(filter(None, Some("BÜH"))).await, [a, b]);
            assert_eq!(ids(filter(None, Some("buehler"))).await, [b]);
            assert_eq!(ids(filter(None, Some("han"))).await, [a, c]);
            assert!(ids(filter(None, Some("Rosa_"))).await.is_empty());
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn names_are_added_removed_and_ordered_for_a_selection() {
        let dir = scratch("people_batch");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let (a, b, c) = (
                photo(&pool, "a.jpg").await,
                photo(&pool, "b.jpg").await,
                photo(&pool, "c.jpg").await,
            );
            set(&pool, a, &strings(&["Zoë", "Anna"])).await.unwrap();
            assert_eq!(on(&pool, a).await, ["Zoë", "Anna"]);
            set(&pool, b, &strings(&["Hans"])).await.unwrap();

            add(&pool, &[a, b, c], &strings(&["ANNA", "Rosa"]))
                .await
                .unwrap();
            assert_eq!(on(&pool, a).await, ["Zoë", "Anna", "Rosa"]);
            assert_eq!(on(&pool, b).await, ["Hans", "Anna", "Rosa"]);
            assert_eq!(on(&pool, c).await, ["Anna", "Rosa"]);

            remove(&pool, &[a, c], &strings(&["anna", "Nobody"]))
                .await
                .unwrap();
            assert_eq!(on(&pool, a).await, ["Zoë", "Rosa"]);
            assert_eq!(on(&pool, b).await, ["Hans", "Anna", "Rosa"]);
            assert_eq!(on(&pool, c).await, ["Rosa"]);
            assert_eq!(rows(&pool).await, 4);

            let on_two = on_photos(&pool, &[a, c]).await.unwrap();
            let on_two: Vec<(&str, i64)> =
                on_two.iter().map(|p| (p.value.as_str(), p.count)).collect();
            assert_eq!(on_two, [("Rosa", 2), ("Zoë", 1)]);
            assert!(on_photos(&pool, &[]).await.unwrap().is_empty());

            // Nobody on a photo any more: the name goes, and is not offered again.
            remove(&pool, &[b], &strings(&["Hans"])).await.unwrap();
            assert_eq!(rows(&pool).await, 4 - 1);
            set(&pool, a, &[]).await.unwrap();
            remove(&pool, &[b, c], &strings(&["Anna", "Rosa"]))
                .await
                .unwrap();
            assert_eq!(rows(&pool).await, 0);
            let counts = crate::db::image_stats(&pool, &filter(None, None))
                .await
                .unwrap();
            assert!(counts.people.is_empty());
            assert!(on(&pool, a).await.is_empty());
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_photo_holds_a_limited_number_of_people() {
        let dir = scratch("people_cap");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let (a, b) = (photo(&pool, "a.jpg").await, photo(&pool, "b.jpg").await);
            let many =
                |n: usize| -> Vec<String> { (0..n).map(|i| format!("Person {i}")).collect() };
            assert!(set(&pool, a, &many(MAX_PER_PHOTO + 1)).await.is_err());
            assert!(on(&pool, a).await.is_empty());
            set(&pool, a, &many(MAX_PER_PHOTO)).await.unwrap();
            assert_eq!(on(&pool, a).await.len(), MAX_PER_PHOTO);
            // Over the limit for one of the photos: none of them changes.
            set(&pool, b, &strings(&["Hans"])).await.unwrap();
            assert!(add(&pool, &[b, a], &strings(&["Extra"])).await.is_err());
            assert_eq!(on(&pool, b).await, ["Hans"]);
            assert_eq!(on(&pool, a).await.len(), MAX_PER_PHOTO);
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn renaming_respells_a_person_and_merges_on_a_collision() {
        let dir = scratch("people_rename");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let (a, b, c) = (
                photo(&pool, "a.jpg").await,
                photo(&pool, "b.jpg").await,
                photo(&pool, "c.jpg").await,
            );
            set(&pool, a, &strings(&["rosa buhler", "Hans"]))
                .await
                .unwrap();
            set(&pool, b, &strings(&["Rosa Bühler", "rosa buhler"]))
                .await
                .unwrap();
            set(&pool, c, &strings(&["Rosa Bühler"])).await.unwrap();

            // Only the spelling changes: same person, found by the new one too.
            let r = rename(&pool, "ROSA BUHLER", "Rosa  Buhler", false)
                .await
                .unwrap();
            assert_eq!(
                (r.name.as_str(), r.collides, r.merged, r.photos),
                ("Rosa Buhler", false, false, 2)
            );
            assert_eq!(on(&pool, a).await, ["Rosa Buhler", "Hans"]);
            assert_eq!(on(&pool, b).await, ["Rosa Bühler", "Rosa Buhler"]);

            // Taken by someone else: nothing happens until it is confirmed.
            let r = rename(&pool, "Rosa Buhler", "ROSA BÜHLER", false)
                .await
                .unwrap();
            assert_eq!(
                (r.name.as_str(), r.collides, r.merged, r.photos),
                ("Rosa Bühler", true, false, 2)
            );
            assert_eq!(on(&pool, a).await, ["Rosa Buhler", "Hans"]);
            assert_eq!(rows(&pool).await, 3);

            // Confirmed: one person in the spelling typed; a photo with both has it once.
            let r = rename(&pool, "Rosa Buhler", "Rosa Bühler-Meier", true)
                .await
                .unwrap();
            assert!(!r.collides && !r.merged);
            let r = rename(&pool, "Rosa Bühler-Meier", "rosa BÜHLER", true)
                .await
                .unwrap();
            assert_eq!(
                (r.name.as_str(), r.collides, r.merged, r.photos),
                ("rosa BÜHLER", false, true, 2)
            );
            assert_eq!(on(&pool, a).await, ["rosa BÜHLER", "Hans"]);
            assert_eq!(on(&pool, b).await, ["rosa BÜHLER"]);
            assert_eq!(on(&pool, c).await, ["rosa BÜHLER"]);
            assert_eq!(rows(&pool).await, 2);
            let counts = crate::db::image_stats(&pool, &filter(None, None))
                .await
                .unwrap()
                .people;
            let counts: Vec<(&str, i64)> =
                counts.iter().map(|p| (p.value.as_str(), p.count)).collect();
            assert_eq!(counts, [("rosa BÜHLER", 3), ("Hans", 1)]);

            assert!(rename(&pool, "Nobody", "Somebody", false).await.is_err());
            assert!(rename(&pool, "Hans", " , ", false).await.is_err());
            assert_eq!(
                photos_of(&pool, &strings(&["hans", "ROSA bühler"]))
                    .await
                    .unwrap(),
                [a, b, c]
            );
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn photos_cut_from_a_scan_start_with_its_people() {
        let dir = scratch("people_split");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let scan = photo(&pool, "scan.jpg").await;
            set(&pool, scan, &strings(&["Rosa", "Hans"])).await.unwrap();
            let parent = crate::db::get_image(&pool, scan).await.unwrap().unwrap();
            let part = |n: i64| crate::db::NewPart {
                index: n,
                filename: format!("scan-{n}.jpg"),
                region: "{}".into(),
                base_path: format!(".splits/{scan}/{n}.jpg"),
                width: 10,
                height: 10,
                file_size: 1,
            };
            let kids = crate::db::insert_parts(&pool, &parent, &[part(1), part(2)])
                .await
                .unwrap();
            for &k in &kids {
                assert_eq!(on(&pool, k).await, ["Rosa", "Hans"]);
            }
            // The scan is behind its photos: only they count.
            let counts = crate::db::image_stats(&pool, &filter(None, None))
                .await
                .unwrap()
                .people;
            assert_eq!(counts.iter().map(|p| p.count).collect::<Vec<_>>(), [2, 2]);
            assert_eq!(crate::db::edited_parts(&pool, scan).await.unwrap(), 0);

            // Giving one of them somebody else counts as working on it.
            add(&pool, &kids[..1], &strings(&["Anna"])).await.unwrap();
            assert_eq!(crate::db::edited_parts(&pool, scan).await.unwrap(), 1);
            remove(&pool, &kids[..1], &strings(&["Anna"]))
                .await
                .unwrap();
            assert_eq!(crate::db::edited_parts(&pool, scan).await.unwrap(), 0);

            // Rejoining takes the photos and their people with them; the scan keeps its own.
            crate::db::delete_images(&pool, &kids).await.unwrap();
            assert_eq!(on(&pool, scan).await, ["Rosa", "Hans"]);
            crate::db::delete_images(&pool, &[scan]).await.unwrap();
            assert_eq!(rows(&pool).await, 0);
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_older_database_gains_the_people_tables() {
        let dir = scratch("people_migrate");
        tauri::async_runtime::block_on(async {
            let opts = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(dir.join("photo-archiver.db"))
                .create_if_missing(true);
            let old = SqlitePool::connect_with(opts).await.unwrap();
            sqlx::query(crate::db::SCHEMA).execute(&old).await.unwrap();
            sqlx::query("INSERT INTO images (source_path, filename) VALUES ('a.jpg', 'a.jpg')")
                .execute(&old)
                .await
                .unwrap();
            assert!(sqlx::query("SELECT 1 FROM people")
                .fetch_all(&old)
                .await
                .is_err());
            old.close().await;
            for round in 0..3 {
                let pool = crate::db::init_pool(&dir).await.unwrap();
                assert_eq!(on(&pool, 1).await.len(), round);
                add(&pool, &[1], &[format!("Person {round}")])
                    .await
                    .unwrap();
                pool.close().await;
            }
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
