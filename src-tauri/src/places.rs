//! Where photos were taken. A place is a name in free text, with its position
//! and the town it is in when they are known. A photo has one place. What makes
//! two places the same is their `key`, so `oma's haus` and `Oma's  Haus` are one
//! place, shown in the spelling first typed, and every photo there shares its
//! position. A place nobody is at any more is dropped.
//!
//! While typing, the place field offers the places already used and, after
//! them, towns from the bundled list (`gazetteer`).

use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};
use sqlx::{QueryBuilder, Sqlite, SqliteConnection, SqlitePool};
use unicode_normalization::UnicodeNormalization;

use crate::gazetteer;
use crate::models::FilterCountItem;
pub use crate::people::Renamed;

pub const MAX_NAME: usize = 100;
const MAX_PART: usize = 80;

/// Two towns of one name closer than this are one place.
const SAME_PLACE_KM: f64 = 10.0;
const MAX_USED: usize = 6;
const MAX_TOWNS: usize = 6;

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Place {
    pub name: String,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    /// The town, region and country the place is in, when it was picked from
    /// the list of towns.
    #[serde(default)]
    pub city: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub country: Option<String>,
}

impl Place {
    pub fn position(&self) -> Option<(f64, f64)> {
        self.lat.zip(self.lon)
    }

    fn has_data(&self) -> bool {
        self.lat.is_some() || self.city.is_some() || self.state.is_some() || self.country.is_some()
    }

    /// The place as it is kept: clean texts, none of them empty, and a position
    /// that is on the globe.
    pub fn tidy(&self) -> Result<Place> {
        let name = clean(&self.name);
        ensure!(!name.is_empty(), "A place needs a name");
        let part = |text: &Option<String>| {
            text.as_deref()
                .map(|t| clean(t).chars().take(MAX_PART).collect::<String>())
                .filter(|t| !t.is_empty())
        };
        ensure!(
            self.lat.is_some() == self.lon.is_some(),
            "A position needs both latitude and longitude"
        );
        let (lat, lon) = match self.position() {
            Some((lat, lon)) => {
                let (lat, lon) = checked(lat, lon)?;
                (Some(lat), Some(lon))
            }
            None => (None, None),
        };
        Ok(Place {
            name,
            lat,
            lon,
            city: part(&self.city),
            state: part(&self.state),
            country: part(&self.country),
        })
    }
}

/// A position that is on the globe, to a tenth of a metre.
fn checked(lat: f64, lon: f64) -> Result<(f64, f64)> {
    ensure!(
        lat.is_finite() && lon.is_finite() && lat.abs() <= 90.0 && lon.abs() <= 180.0,
        "A position is a latitude from -90 to 90 and a longitude from -180 to 180"
    );
    let round = |x: f64| (x * 1e6).round() / 1e6;
    Ok((round(lat), round(lon)))
}

type Row = (
    String,
    Option<f64>,
    Option<f64>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn place_of(row: Row) -> Place {
    Place {
        name: row.0,
        lat: row.1,
        lon: row.2,
        city: row.3,
        state: row.4,
        country: row.5,
    }
}

/// A name as it is kept: Unicode NFC, any run of white space one space, no
/// control or invisible characters, no blank ends, at most `MAX_NAME`
/// characters. Commas stay: `Bern, Schweiz` is a fine name.
pub fn clean(raw: &str) -> String {
    let nfc: String = raw.nfc().collect();
    let words: Vec<&str> = nfc
        .split(|c: char| {
            c.is_whitespace() || c.is_control() || matches!(c, '\u{200b}' | '\u{2060}' | '\u{feff}')
        })
        .filter(|w| !w.is_empty())
        .collect();
    let name: String = words.join(" ").chars().take(MAX_NAME).collect();
    name.trim_end().to_string()
}

/// What decides that two names are the same place: the clean name with its case
/// folded. Accents are kept: `Zürich` is not `Zurich`.
pub fn key(name: &str) -> String {
    clean(name)
        .to_uppercase()
        .to_lowercase()
        .nfc()
        .collect::<String>()
}

/// What the search box looks in for a place: its name, town, region and
/// country, each as typed with and without accents, and with umlauts spelled
/// out (`Zürich`: `zurich zuerich`).
pub fn search_text(place: &Place) -> String {
    let mut words: Vec<String> = Vec::new();
    for text in [
        Some(place.name.as_str()),
        place.city.as_deref(),
        place.state.as_deref(),
        place.country.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        for v in gazetteer::variants(text) {
            if !v.is_empty() && !words.contains(&v) {
                words.push(v);
            }
        }
    }
    words.join(" ")
}

/// What to look for in `search_text` for something typed in the search box.
pub fn search_keys(query: &str) -> Vec<String> {
    gazetteer::variants(query)
        .into_iter()
        .filter(|k| !k.is_empty())
        .collect()
}

/// How far apart two positions are, over the ground, in kilometres.
pub fn distance_km(a: (f64, f64), b: (f64, f64)) -> f64 {
    let (lat1, lat2) = (a.0.to_radians(), b.0.to_radians());
    let (dlat, dlon) = (lat2 - lat1, (b.1 - a.1).to_radians());
    let h = (dlat / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * (dlon / 2.0).sin().powi(2);
    2.0 * 6371.0 * h.sqrt().asin()
}

// ─── Typed positions ──────────────────────────────────────────────────────────

enum Tok {
    Num {
        value: f64,
        neg: bool,
        unit: Option<char>,
    },
    Dir(char),
}

#[derive(Default)]
struct Half {
    deg: Option<(f64, bool)>,
    min: Option<f64>,
    sec: Option<f64>,
    dir: Option<char>,
}

fn tokens(text: &str) -> Option<Vec<Tok>> {
    let text: String = text
        .chars()
        .map(|c| match c {
            '\u{2212}' | '\u{2013}' | '\u{2014}' => '-',
            '\u{2032}' | '\u{2019}' | '\u{2018}' => '\'',
            '\u{2033}' | '\u{201d}' | '\u{201c}' => '"',
            '\u{ba}' | '\u{2da}' => '\u{b0}',
            c => c,
        })
        .collect();
    let chars: Vec<char> = text.chars().collect();
    // `46,6242 8,0414`: commas that are decimal points, not separators.
    let commas: Vec<usize> = (0..chars.len()).filter(|&i| chars[i] == ',').collect();
    let comma_decimal = !text.contains('.')
        && commas.len() >= 2
        && commas.iter().all(|&i| {
            i > 0
                && chars[i - 1].is_ascii_digit()
                && chars.get(i + 1).is_some_and(|c| c.is_ascii_digit())
        });
    let mut out: Vec<Tok> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let signed = matches!(c, '-' | '+') && chars.get(i + 1).is_some_and(|d| d.is_ascii_digit());
        if c.is_ascii_digit() || signed {
            let start = if signed { i + 1 } else { i };
            let mut end = start;
            while chars.get(end).is_some_and(|d| d.is_ascii_digit()) {
                end += 1;
            }
            let point = |d: char| d == '.' || (comma_decimal && d == ',');
            if chars.get(end).is_some_and(|&d| point(d))
                && chars.get(end + 1).is_some_and(|d| d.is_ascii_digit())
            {
                end += 1;
                while chars.get(end).is_some_and(|d| d.is_ascii_digit()) {
                    end += 1;
                }
            }
            let digits: String = chars[start..end]
                .iter()
                .map(|&d| if d == ',' { '.' } else { d })
                .collect();
            let value: f64 = digits.parse().ok()?;
            let unit = match chars.get(end) {
                Some('\u{b0}') => Some('\u{b0}'),
                Some('\'') if chars.get(end + 1) == Some(&'\'') => {
                    end += 1;
                    Some('"')
                }
                Some('\'') => Some('\''),
                Some('"') => Some('"'),
                _ => None,
            };
            if unit.is_some() {
                end += 1;
            }
            out.push(Tok::Num {
                value,
                neg: c == '-',
                unit,
            });
            i = end;
            continue;
        }
        match c.to_ascii_uppercase() {
            d @ ('N' | 'S' | 'E' | 'W') => out.push(Tok::Dir(d)),
            _ if c.is_whitespace()
                || matches!(c, ',' | ';' | '/' | '.' | '(' | ')' | '[' | ']') => {}
            _ => return None,
        }
        i += 1;
    }
    Some(out)
}

fn halves(toks: &[Tok]) -> Option<Vec<Half>> {
    let mut done: Vec<Half> = Vec::new();
    let mut cur = Half::default();
    for tok in toks {
        match *tok {
            Tok::Dir(d) => {
                if cur.deg.is_some() && cur.dir.is_none() {
                    cur.dir = Some(d);
                    done.push(std::mem::take(&mut cur));
                } else {
                    if cur.deg.is_some() {
                        done.push(std::mem::take(&mut cur));
                    } else if cur.dir.is_some() {
                        return None;
                    }
                    cur.dir = Some(d);
                }
            }
            Tok::Num { value, neg, unit } => match unit {
                None | Some('\u{b0}') => {
                    if cur.deg.is_some() {
                        done.push(std::mem::take(&mut cur));
                    }
                    cur.deg = Some((value, neg));
                }
                Some('\'') if cur.deg.is_some() && cur.min.is_none() && value < 60.0 => {
                    cur.min = Some(value)
                }
                Some('"') if cur.deg.is_some() && cur.min.is_some() && value < 60.0 => {
                    cur.sec = Some(value)
                }
                _ => return None,
            },
        }
    }
    if cur.deg.is_some() || cur.dir.is_some() {
        done.push(cur);
    }
    Some(done)
}

/// A position as people write and paste it: `46.6242, 8.0414`, `46.6242 N 8.0414
/// E`, `S 33.8688 E 151.2093`, `46°37'27.1"N 8°02'29.0"E`, `46,6242 8,0414`, or a
/// Google Maps address with `@46.6242,8.0414`. Latitude first, unless the
/// letters N S E W say otherwise.
pub fn parse_coordinates(text: &str) -> Option<(f64, f64)> {
    let mut text = text.trim();
    // An address as Google Maps has it: `.../maps/@46.6242,8.0414,15z`.
    if let Some((_, view)) = text.split_once('@') {
        text = view
            .match_indices(',')
            .nth(1)
            .map_or(view, |(second, _)| &view[..second]);
    }
    let toks = tokens(text)?;
    let halves = halves(&toks).filter(|h| h.len() == 2)?;
    let mut value = [0.0; 2];
    let mut axis = [None, None];
    for (i, h) in halves.iter().enumerate() {
        let (deg, neg) = h.deg?;
        let mut v = deg + h.min.unwrap_or(0.0) / 60.0 + h.sec.unwrap_or(0.0) / 3600.0;
        if neg || matches!(h.dir, Some('S' | 'W')) {
            v = -v;
        }
        value[i] = v;
        axis[i] = h.dir.map(|d| matches!(d, 'E' | 'W'));
    }
    let lon_first = match (axis[0], axis[1]) {
        (Some(a), Some(b)) if a == b => return None,
        (Some(a), _) => a,
        (None, Some(b)) => !b,
        (None, None) => false,
    };
    let (lat, lon) = if lon_first {
        (value[1], value[0])
    } else {
        (value[0], value[1])
    };
    (lat.abs() <= 90.0 && lon.abs() <= 180.0)
        .then(|| ((lat * 1e6).round() / 1e6, (lon * 1e6).round() / 1e6))
}

// ─── The places of photos ─────────────────────────────────────────────────────

async fn row(conn: &mut SqliteConnection, id: i64) -> Result<Place> {
    let row: Row =
        sqlx::query_as("SELECT name, lat, lon, city, state, country FROM places WHERE id = ?")
            .bind(id)
            .fetch_one(conn)
            .await?;
    Ok(place_of(row))
}

async fn save(conn: &mut SqliteConnection, id: i64, place: &Place) -> Result<()> {
    sqlx::query(
        "UPDATE places SET key = ?, name = ?, search = ?, lat = ?, lon = ?,
           city = ?, state = ?, country = ? WHERE id = ?",
    )
    .bind(key(&place.name))
    .bind(&place.name)
    .bind(search_text(place))
    .bind(place.lat)
    .bind(place.lon)
    .bind(&place.city)
    .bind(&place.state)
    .bind(&place.country)
    .bind(id)
    .execute(conn)
    .await?;
    Ok(())
}

/// The id of the place with this name, made if it is new. A name that is a
/// place's already is that place; what is known of it is replaced by what comes
/// with the name, if anything does, and then it is true that the other photos
/// there changed too.
async fn resolve(conn: &mut SqliteConnection, place: &Place) -> Result<(i64, bool)> {
    let found: Option<i64> = sqlx::query_scalar("SELECT id FROM places WHERE key = ?")
        .bind(key(&place.name))
        .fetch_optional(&mut *conn)
        .await?;
    let Some(id) = found else {
        let id = sqlx::query(
            "INSERT INTO places (key, name, search, lat, lon, city, state, country)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(key(&place.name))
        .bind(&place.name)
        .bind(search_text(place))
        .bind(place.lat)
        .bind(place.lon)
        .bind(&place.city)
        .bind(&place.state)
        .bind(&place.country)
        .execute(conn)
        .await?
        .last_insert_rowid();
        return Ok((id, false));
    };
    let known = row(conn, id).await?;
    let now = Place {
        name: known.name.clone(),
        ..place.clone()
    };
    if !place.has_data() || now == known {
        return Ok((id, false));
    }
    save(conn, id, &now).await?;
    Ok((id, true))
}

async fn touch(conn: &mut SqliteConnection, id: i64) -> Result<()> {
    sqlx::query("UPDATE images SET updated_at = datetime('now') WHERE id = ?")
        .bind(id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Drop the places nobody is at any more.
pub async fn prune(conn: &mut SqliteConnection) -> Result<()> {
    sqlx::query(
        "DELETE FROM places WHERE NOT EXISTS
           (SELECT 1 FROM images WHERE images.place_id = places.id)",
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Every photo at the place with this name.
pub async fn photos_at(pool: &SqlitePool, name: &str) -> Result<Vec<i64>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM images WHERE place_id IN (SELECT id FROM places WHERE key = ?)
         ORDER BY id",
    )
    .bind(key(name))
    .fetch_all(pool)
    .await?)
}

/// Put each of the photos at this place, or at none. A name that is a place's
/// already attaches the photos to it, keeping what is known of the place unless
/// a position or a town comes with the name: then that is what is known now,
/// for every photo there. Returns the photos whose place, or what is known of
/// it, changed, so that their filed copies can follow.
pub async fn set(pool: &SqlitePool, ids: &[i64], place: Option<&Place>) -> Result<Vec<i64>> {
    let place = place.map(Place::tidy).transpose()?;
    let mut tx = pool.begin().await?;
    let (target, moved) = match &place {
        Some(p) => {
            let (id, moved) = resolve(&mut tx, p).await?;
            (Some(id), moved)
        }
        None => (None, false),
    };
    let mut changed = Vec::new();
    for &id in ids {
        let have: Option<Option<i64>> =
            sqlx::query_scalar("SELECT place_id FROM images WHERE id = ?")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        match have {
            Some(have) if have != target => {}
            _ => continue,
        }
        sqlx::query("UPDATE images SET place_id = ?, updated_at = datetime('now') WHERE id = ?")
            .bind(target)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        changed.push(id);
    }
    if let (true, Some(target)) = (moved, target) {
        let there: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM images WHERE place_id = ? ORDER BY id")
                .bind(target)
                .fetch_all(&mut *tx)
                .await?;
        for id in there {
            if !changed.contains(&id) {
                touch(&mut tx, id).await?;
                changed.push(id);
            }
        }
    }
    prune(&mut tx).await?;
    tx.commit().await?;
    changed.sort_unstable();
    Ok(changed)
}

/// Give the place with this name another position, or none, for every photo
/// there. Returns those photos.
pub async fn move_to(
    pool: &SqlitePool,
    name: &str,
    position: Option<(f64, f64)>,
) -> Result<Vec<i64>> {
    let position = position.map(|(lat, lon)| checked(lat, lon)).transpose()?;
    let mut tx = pool.begin().await?;
    let Some(id): Option<i64> = sqlx::query_scalar("SELECT id FROM places WHERE key = ?")
        .bind(key(name))
        .fetch_optional(&mut *tx)
        .await?
    else {
        bail!("There is no place called {}", clean(name));
    };
    sqlx::query("UPDATE places SET lat = ?, lon = ? WHERE id = ?")
        .bind(position.map(|p| p.0))
        .bind(position.map(|p| p.1))
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE images SET updated_at = datetime('now') WHERE place_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let there = sqlx::query_scalar("SELECT id FROM images WHERE place_id = ? ORDER BY id")
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(there)
}

/// The places of any of these photos, and at how many of them each is, the
/// most first.
pub async fn on_photos(pool: &SqlitePool, ids: &[i64]) -> Result<Vec<FilterCountItem>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new(
        "SELECT p.name, COUNT(*) AS n FROM images JOIN places p ON p.id = images.place_id
         WHERE images.id IN (",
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

/// Change how a place is spelled, everywhere at once. A new name that is
/// another place's merges the two, once `force` says so; the one the name
/// belongs to keeps what it knows, and gets what the other knew if it knew
/// nothing.
pub async fn rename(pool: &SqlitePool, from: &str, to: &str, force: bool) -> Result<Renamed> {
    let to = clean(to);
    ensure!(!to.is_empty(), "A place needs a name");
    let mut tx = pool.begin().await?;
    let Some((id, old)): Option<(i64, String)> =
        sqlx::query_as("SELECT id, name FROM places WHERE key = ?")
            .bind(key(from))
            .fetch_optional(&mut *tx)
            .await?
    else {
        bail!("There is no place called {}", clean(from));
    };
    let photos: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM images WHERE place_id = ?")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let other: Option<(i64, String)> =
        sqlx::query_as("SELECT id, name FROM places WHERE key = ? AND id <> ?")
            .bind(key(&to))
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let merged = match other {
        None => {
            let place = Place {
                name: to.clone(),
                ..row(&mut tx, id).await?
            };
            save(&mut tx, id, &place).await?;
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
            let mine = row(&mut tx, id).await?;
            let theirs = row(&mut tx, other).await?;
            let place = if theirs.has_data() { theirs } else { mine };
            sqlx::query("UPDATE images SET place_id = ? WHERE place_id = ?")
                .bind(other)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM places WHERE id = ?")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            save(
                &mut tx,
                other,
                &Place {
                    name: to.clone(),
                    ..place
                },
            )
            .await?;
            true
        }
    };
    if merged || to != old {
        sqlx::query(
            "UPDATE images SET updated_at = datetime('now') WHERE place_id IN
               (SELECT id FROM places WHERE key = ?)",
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

// ─── What the field offers ────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Suggestion {
    pub place: Place,
    /// How many photos are at the place; none for a town not used yet.
    pub photos: Option<i64>,
}

/// How well a used place fits what was typed: its name starts with it (0), a
/// word of its name, town, region or country does (1), or it is somewhere in
/// them (2).
fn fits(place: &Place, query: &[String]) -> Option<u8> {
    if query.is_empty() {
        return Some(0);
    }
    let text = search_text(place);
    let name = gazetteer::variants(&place.name);
    query
        .iter()
        .filter_map(|q| {
            if name.iter().any(|n| n.starts_with(q.as_str())) {
                Some(0)
            } else if text.starts_with(q.as_str()) || text.contains(&format!(" {q}")) {
                Some(1)
            } else {
                text.contains(q.as_str()).then_some(2)
            }
        })
        .min()
}

/// The place a town makes. Its name is the town's; where that is a place of
/// another position already, it says where the town is: `Neustadt, Sachsen`.
/// None for a town that is a place offered already.
fn town_place(town: &gazetteer::Town, taken: &[Place]) -> Option<Place> {
    let mut names = vec![town.name.clone()];
    if let Some(region) = &town.region {
        names.push(format!("{}, {}", town.name, region));
        names.push(format!("{}, {}, {}", town.name, region, town.country));
    } else {
        names.push(format!("{}, {}", town.name, town.country));
    }
    for name in names {
        let same = taken.iter().find(|p| key(&p.name) == key(&name));
        match same.map(Place::position) {
            None | Some(None) => {
                return Some(Place {
                    name,
                    lat: Some(town.lat),
                    lon: Some(town.lon),
                    city: Some(town.name.clone()),
                    state: town.region.clone(),
                    country: Some(town.country.clone()),
                })
            }
            Some(Some(at)) if distance_km(at, (town.lat, town.lon)) <= SAME_PLACE_KM => {
                return None
            }
            Some(Some(_)) => {}
        }
    }
    None
}

/// The place meant by a name that was written out instead of picked from the
/// suggestions: one used before, else the town, else just the name. More after a
/// comma says which town (`Altdorf, Uri`). A name several towns share is an error
/// that lists them, unless one is by far the largest.
pub async fn meant(pool: &SqlitePool, typed: &str) -> Result<Place> {
    const FAR_LARGER: u32 = 10;
    let used: Vec<Place> = crate::db::used_places(pool)
        .await?
        .into_iter()
        .map(|u| u.0)
        .collect();
    if let Some(place) = used.iter().find(|p| key(&p.name) == key(typed)) {
        return Ok(place.clone());
    }
    let (name, rest) = typed.split_once(',').unwrap_or((typed, ""));
    let which: Vec<Vec<String>> = rest
        .split([',', ' '])
        .map(search_keys)
        .filter(|keys| !keys.is_empty())
        .collect();
    let towns: Vec<gazetteer::Town> = gazetteer::search(name, 200)
        .into_iter()
        .filter(|t| {
            search_keys(&t.name)
                .iter()
                .any(|k| search_keys(name).contains(k))
        })
        .filter(|t| {
            let around = [t.region.as_deref().unwrap_or(""), &t.country].join(" ");
            let around = search_keys(&around).join(" ");
            which
                .iter()
                .all(|keys| keys.iter().any(|k| around.contains(k)))
        })
        .collect();
    let Some(town) = towns.first() else {
        return Place {
            name: typed.to_string(),
            ..Default::default()
        }
        .tidy();
    };
    if let Some(next) = towns.get(1) {
        let mut names: Vec<String> = towns.iter().map(full_name).collect();
        let mut seen = std::collections::HashSet::new();
        names.retain(|name| seen.insert(name.clone()));
        names.truncate(8);
        let clear = town.population / FAR_LARGER > next.population;
        ensure!(
            clear,
            "Several towns are called {}: {}. Say which one like this: `{}`",
            town.name,
            names.join("; "),
            full_name(next),
        );
    }
    let near = |p: &&Place| {
        p.position()
            .is_some_and(|at| distance_km(at, (town.lat, town.lon)) <= SAME_PLACE_KM)
    };
    town_place(town, &used)
        .or_else(|| used.iter().find(near).cloned())
        .ok_or_else(|| anyhow::anyhow!("{} could not be told from a place used before", town.name))
}

fn full_name(town: &gazetteer::Town) -> String {
    let parts = [Some(&town.name), town.region.as_ref(), Some(&town.country)];
    parts
        .into_iter()
        .flatten()
        .cloned()
        .collect::<Vec<_>>()
        .join(", ")
}

/// What to offer for what was typed: the places used already that fit it, the
/// most used first, then towns from the list. Typing nothing offers the most
/// used places.
pub async fn suggest(pool: &SqlitePool, typed: &str, limit: usize) -> Result<Vec<Suggestion>> {
    let used = crate::db::used_places(pool).await?;
    let query = search_keys(typed);
    let mut fitting: Vec<(u8, &(Place, i64))> = used
        .iter()
        .filter_map(|u| fits(&u.0, &query).map(|rank| (rank, u)))
        .collect();
    fitting.sort_by_key(|&(rank, _)| rank);
    let mut out: Vec<Suggestion> = fitting
        .into_iter()
        .take(MAX_USED.min(limit))
        .map(|(_, (place, count))| Suggestion {
            place: place.clone(),
            photos: Some(*count),
        })
        .collect();
    if !query.is_empty() && out.len() < limit {
        let mut taken: Vec<Place> = used.into_iter().map(|u| u.0).collect();
        let first = out.len();
        for town in &gazetteer::search(typed, MAX_TOWNS * 3) {
            if out.len() >= limit || out.len() - first >= MAX_TOWNS {
                break;
            }
            if let Some(place) = town_place(town, &taken) {
                taken.push(place.clone());
                out.push(Suggestion {
                    place,
                    photos: None,
                });
            }
        }
    }
    out.truncate(limit);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::models::ImageFilters;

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

    async fn at(pool: &SqlitePool, id: i64) -> Option<Place> {
        crate::db::get_image(pool, id)
            .await
            .unwrap()
            .unwrap()
            .place()
    }

    async fn rows(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM places")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    fn place(name: &str, position: Option<(f64, f64)>) -> Place {
        Place {
            name: name.into(),
            lat: position.map(|p| p.0),
            lon: position.map(|p| p.1),
            ..Default::default()
        }
    }

    fn town(name: &str, position: (f64, f64), region: &str, country: &str) -> Place {
        Place {
            city: Some(name.into()),
            state: Some(region.into()),
            country: Some(country.into()),
            ..place(name, Some(position))
        }
    }

    fn filter(place: Option<&str>, search: Option<&str>) -> ImageFilters {
        ImageFilters {
            place: place.map(String::from),
            search: search.map(String::from),
            ..Default::default()
        }
    }

    async fn ids(pool: &SqlitePool, f: ImageFilters) -> Vec<i64> {
        crate::db::list_image_ids(pool, &f).await.unwrap()
    }

    #[test]
    fn one_place_however_the_name_is_typed() {
        for n in [
            "Oma's Haus",
            "oma's haus",
            "OMA'S  HAUS",
            " Oma's\tHaus ",
            "Oma's\u{a0}Haus",
        ] {
            assert_eq!(key(n), key("Oma's Haus"), "{n:?}");
        }
        assert_eq!(clean("  Oma's \t Haus "), "Oma's Haus");
        assert_eq!(clean("Bern, Schweiz"), "Bern, Schweiz");
        assert_eq!(clean("a\u{0}b\u{200b}c"), "a b c");
        assert_eq!(clean(&"x".repeat(300)).chars().count(), MAX_NAME);
        assert_eq!(key("Zürich"), key("Zu\u{308}rich"));
        assert_eq!(key("Straße"), key("STRASSE"));
        // Another spelling is another place: it is renamed or merged on purpose.
        assert_ne!(key("Zürich"), key("Zurich"));
        assert_ne!(key("Zürich"), key("Zuerich"));
        assert_ne!(key("Bern"), key("Bern, Schweiz"));
    }

    #[test]
    fn a_place_is_tidied_and_its_position_checked() {
        let tidy = |p: Place| p.tidy();
        let p = Place {
            city: Some("  ".into()),
            state: Some(" Bern ".into()),
            ..place("  Oma's   Haus ", Some((46.12345678, -8.0000004)))
        };
        let p = tidy(p).unwrap();
        assert_eq!(p.name, "Oma's Haus");
        assert_eq!(p.position(), Some((46.123457, -8.0)));
        assert_eq!((p.city, p.state.as_deref()), (None, Some("Bern")));
        assert!(tidy(place(" ", None)).is_err());
        assert!(tidy(place("x", Some((90.1, 0.0)))).is_err());
        assert!(tidy(place("x", Some((0.0, -180.5)))).is_err());
        assert!(tidy(place("x", Some((f64::NAN, 0.0)))).is_err());
        assert!(tidy(Place {
            lat: Some(1.0),
            ..place("x", None)
        })
        .is_err());
        assert!(tidy(place("x", Some((90.0, -180.0)))).is_ok());
    }

    #[test]
    fn a_typed_position_is_read_in_the_ways_people_write_it() {
        let ok = [
            ("46.6242, 8.0414", (46.6242, 8.0414)),
            ("46.6242,8.0414", (46.6242, 8.0414)),
            ("  46.6242 8.0414  ", (46.6242, 8.0414)),
            ("46.6242; 8.0414", (46.6242, 8.0414)),
            ("46.6242 / 8.0414", (46.6242, 8.0414)),
            ("(46.6242, 8.0414)", (46.6242, 8.0414)),
            ("46.6242, 8.0414.", (46.6242, 8.0414)),
            ("-33.8688, 151.2093", (-33.8688, 151.2093)),
            ("\u{2212}33.8688, \u{2212}151.2093", (-33.8688, -151.2093)),
            ("+46.5 +8.5", (46.5, 8.5)),
            ("46,6242 8,0414", (46.6242, 8.0414)),
            ("46,6242; 8,0414", (46.6242, 8.0414)),
            ("46, 8", (46.0, 8.0)),
            ("46.6242 N, 8.0414 E", (46.6242, 8.0414)),
            ("46.6242N 8.0414E", (46.6242, 8.0414)),
            ("33.8688 S 151.2093 E", (-33.8688, 151.2093)),
            ("40.7128 N, 74.0060 W", (40.7128, -74.006)),
            ("N 46.6242 E 8.0414", (46.6242, 8.0414)),
            ("S 33.8688, E 151.2093", (-33.8688, 151.2093)),
            ("E 8.0414, N 46.6242", (46.6242, 8.0414)),
            ("8.0414 E 46.6242 N", (46.6242, 8.0414)),
            ("46.6242\u{b0}N 8.0414\u{b0}E", (46.6242, 8.0414)),
            (
                "46\u{b0}37'27.1\"N 8\u{b0}02'29.0\"E",
                (46.624194, 8.041389),
            ),
            (
                "46\u{b0} 37\u{2032} 27.1\u{2033} N, 8\u{b0} 2\u{2032} 29\u{2033} E",
                (46.624194, 8.041389),
            ),
            (
                "33\u{b0}52'7.7''S 151\u{b0}12'33.5''E",
                (-33.868806, 151.209306),
            ),
            ("46\u{b0}37.452'N 8\u{b0}2.4'E", (46.6242, 8.04)),
            ("46\u{ba}37' N 8\u{ba}2' W", (46.616667, -8.033333)),
            (
                "https://www.google.com/maps/@46.6242,8.0414,15z",
                (46.6242, 8.0414),
            ),
            ("0, 0", (0.0, 0.0)),
            ("90, 180", (90.0, 180.0)),
        ];
        for (text, want) in ok {
            let got = parse_coordinates(text).unwrap_or_else(|| panic!("not read: {text:?}"));
            assert!(
                (got.0 - want.0).abs() < 1e-6 && (got.1 - want.1).abs() < 1e-6,
                "{text:?}: {got:?}, not {want:?}"
            );
        }
        let bad = [
            "",
            "  ",
            "46.6242",
            "Interlaken",
            "46.6242, 8.0414, 500",
            "91, 0",
            "0, 181",
            "46.6242 N 8.0414 N",
            "N 46 E",
            "46\u{b0}61'N 8\u{b0}E",
            "46\u{b0}30'61\"N 8\u{b0}E",
            "46 N 8 E 3",
            "lat 46.6 lon 8.0",
            "12:30",
            "'27\" 46 8",
        ];
        for text in bad {
            assert_eq!(parse_coordinates(text), None, "{text:?}");
        }
    }

    #[test]
    fn the_distance_between_places_is_over_the_ground() {
        let zurich = (47.3769, 8.5417);
        let bern = (46.948, 7.4474);
        let d = distance_km(zurich, bern);
        assert!((d - 95.0).abs() < 2.0, "{d}");
        assert_eq!(distance_km(zurich, zurich), 0.0);
        let sydney = (-33.8688, 151.2093);
        let d = distance_km(sydney, (40.7128, -74.006));
        assert!((d - 15990.0).abs() < 60.0, "{d}");
    }

    #[test]
    fn a_name_is_looked_up_with_and_without_accents() {
        let zurich = Place {
            state: Some("Zürich".into()),
            country: Some("Switzerland".into()),
            ..place("Zürich", None)
        };
        let text = search_text(&zurich);
        for q in ["zürich", "ZURICH", "zuerich", "switz", "zurich zuerich"] {
            assert!(
                search_keys(q).iter().any(|k| text.contains(k.as_str())),
                "{q:?} in {text:?}"
            );
        }
        assert!(!search_keys("bern")
            .iter()
            .any(|k| text.contains(k.as_str())));
        assert!(search_keys("...").is_empty());
        assert_eq!(search_keys("Müller"), ["muller", "mueller"]);
    }

    #[test]
    fn typing_a_place_again_attaches_the_photos_and_what_comes_with_it_is_known_to_all() {
        let dir = scratch("places_same");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let (a, b, c, d) = (
                photo(&pool, "a.jpg").await,
                photo(&pool, "b.jpg").await,
                photo(&pool, "c.jpg").await,
                photo(&pool, "d.jpg").await,
            );
            let home = place("Oma's Haus", Some((46.6863, 7.8632)));
            assert_eq!(set(&pool, &[a], Some(&home)).await.unwrap(), [a]);
            assert_eq!(at(&pool, a).await, Some(home.clone()));
            assert_eq!(at(&pool, b).await, None);

            // Only the name: the photo is where the place is, with its position.
            let changed = set(&pool, &[b], Some(&place(" OMA'S  haus", None)))
                .await
                .unwrap();
            assert_eq!(changed, [b]);
            assert_eq!(at(&pool, b).await, Some(home.clone()));
            assert_eq!(rows(&pool).await, 1);

            // The same data again changes nothing, for anybody.
            assert!(set(&pool, &[a, b], Some(&home)).await.unwrap().is_empty());

            // A new position with the name is the place's now, on every photo there.
            let moved = place("oma's haus", Some((46.7, 7.9)));
            assert_eq!(set(&pool, &[c], Some(&moved)).await.unwrap(), [a, b, c]);
            let want = Place {
                name: "Oma's Haus".into(),
                ..moved
            };
            for id in [a, b, c] {
                assert_eq!(at(&pool, id).await, Some(want.clone()));
            }
            assert_eq!(rows(&pool).await, 1);

            // A name without a position is a place of its own, which a town can give one.
            set(&pool, &[d], Some(&place("Interlaken", None)))
                .await
                .unwrap();
            assert_eq!(at(&pool, d).await.unwrap().position(), None);
            let t = town("Interlaken", (46.6863, 7.8632), "Bern", "Switzerland");
            assert_eq!(set(&pool, &[d], Some(&t)).await.unwrap(), [d]);
            assert_eq!(at(&pool, d).await, Some(t));
            assert_eq!(rows(&pool).await, 2);

            // The sidebar and the search.
            let counts = crate::db::image_stats(&pool, &ImageFilters::default())
                .await
                .unwrap()
                .places;
            let counts: Vec<(&str, i64)> =
                counts.iter().map(|p| (p.value.as_str(), p.count)).collect();
            assert_eq!(counts, [("Oma's Haus", 3), ("Interlaken", 1)]);
            assert_eq!(
                ids(&pool, filter(Some("Oma's Haus"), None)).await,
                [a, b, c]
            );
            assert_eq!(
                ids(&pool, filter(Some("OMA'S HAUS"), None)).await,
                [a, b, c]
            );
            assert!(ids(&pool, filter(Some("Oma"), None)).await.is_empty());
            assert_eq!(ids(&pool, filter(None, Some("oma"))).await, [a, b, c]);
            assert_eq!(ids(&pool, filter(None, Some("interla"))).await, [d]);
            // The town, region and country of a place are searched too.
            assert_eq!(ids(&pool, filter(None, Some("switzerland"))).await, [d]);
            assert_eq!(ids(&pool, filter(None, Some("bern"))).await, [d]);
            assert!(ids(&pool, filter(None, Some("nowhere"))).await.is_empty());
            assert!(ids(&pool, filter(None, Some("---"))).await.is_empty());

            // No photo at a place any more: it is gone, and not offered again.
            set(&pool, &[a, b, c], None).await.unwrap();
            assert_eq!(rows(&pool).await, 1);
            assert_eq!(at(&pool, a).await, None);
            set(&pool, &[d], None).await.unwrap();
            assert_eq!(rows(&pool).await, 0);
            let counts = crate::db::image_stats(&pool, &ImageFilters::default())
                .await
                .unwrap();
            assert!(counts.places.is_empty());
            assert!(set(&pool, &[a], Some(&place(" ", None))).await.is_err());
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn search_finds_a_place_whatever_its_umlauts() {
        let dir = scratch("places_umlauts");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let (a, b) = (photo(&pool, "a.jpg").await, photo(&pool, "b.jpg").await);
            set(&pool, &[a], Some(&place("Zürich", None)))
                .await
                .unwrap();
            set(&pool, &[b], Some(&place("Mueller-Haus", None)))
                .await
                .unwrap();
            for q in ["zürich", "ZÜRICH", "zurich", "zuerich", "Zuer"] {
                assert_eq!(ids(&pool, filter(None, Some(q))).await, [a], "{q}");
            }
            for q in ["müller", "mueller", "haus"] {
                assert_eq!(ids(&pool, filter(None, Some(q))).await, [b], "{q}");
            }
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_selection_gets_one_place_or_none() {
        let dir = scratch("places_batch");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let (a, b, c) = (
                photo(&pool, "a.jpg").await,
                photo(&pool, "b.jpg").await,
                photo(&pool, "c.jpg").await,
            );
            let bern = town("Bern", (46.948, 7.4474), "Bern", "Switzerland");
            let thun = place("Thun", Some((46.758, 7.628)));
            set(&pool, &[a], Some(&thun)).await.unwrap();

            // Photos with a place of their own get this one instead.
            assert_eq!(
                set(&pool, &[a, b, c], Some(&bern)).await.unwrap(),
                [a, b, c]
            );
            assert_eq!(at(&pool, a).await, Some(bern.clone()));
            assert_eq!(at(&pool, c).await, Some(bern.clone()));
            assert_eq!(rows(&pool).await, 1);
            assert!(set(&pool, &[a, b, c], Some(&bern))
                .await
                .unwrap()
                .is_empty());

            set(&pool, &[b], Some(&thun)).await.unwrap();
            let on = on_photos(&pool, &[a, b, c]).await.unwrap();
            let on: Vec<(&str, i64)> = on.iter().map(|p| (p.value.as_str(), p.count)).collect();
            assert_eq!(on, [("Bern", 2), ("Thun", 1)]);
            assert!(on_photos(&pool, &[]).await.unwrap().is_empty());

            // Nobody picked: nothing changes. Photos that do not exist are skipped.
            assert!(set(&pool, &[], Some(&bern)).await.unwrap().is_empty());
            assert_eq!(set(&pool, &[c, 999], None).await.unwrap(), [c]);
            assert_eq!(at(&pool, c).await, None);
            assert_eq!(at(&pool, a).await, Some(bern.clone()));
            assert_eq!(set(&pool, &[a, b, c], None).await.unwrap(), [a, b]);
            assert_eq!(rows(&pool).await, 0);
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_position_moves_for_every_photo_at_the_place_and_can_be_taken_away() {
        let dir = scratch("places_move");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let (a, b, c) = (
                photo(&pool, "a.jpg").await,
                photo(&pool, "b.jpg").await,
                photo(&pool, "c.jpg").await,
            );
            let home = town("Interlaken", (46.6863, 7.8632), "Bern", "Switzerland");
            set(&pool, &[a, b], Some(&home)).await.unwrap();
            set(&pool, &[c], Some(&place("Bern", None))).await.unwrap();

            assert_eq!(
                move_to(&pool, "INTERLAKEN", Some((46.7, 7.9)))
                    .await
                    .unwrap(),
                [a, b]
            );
            assert_eq!(at(&pool, b).await.unwrap().position(), Some((46.7, 7.9)));
            assert_eq!(at(&pool, b).await.unwrap().state.as_deref(), Some("Bern"));
            assert_eq!(move_to(&pool, "Interlaken", None).await.unwrap(), [a, b]);
            assert_eq!(at(&pool, a).await.unwrap().position(), None);
            assert_eq!(
                at(&pool, a).await.unwrap().city.as_deref(),
                Some("Interlaken")
            );
            assert_eq!(at(&pool, c).await, Some(place("Bern", None)));

            assert!(move_to(&pool, "Nowhere", None).await.is_err());
            assert!(move_to(&pool, "Bern", Some((100.0, 0.0))).await.is_err());
            assert_eq!(at(&pool, c).await.unwrap().position(), None);
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn renaming_respells_a_place_and_merges_on_a_collision() {
        let dir = scratch("places_rename");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let (a, b, c, d) = (
                photo(&pool, "a.jpg").await,
                photo(&pool, "b.jpg").await,
                photo(&pool, "c.jpg").await,
                photo(&pool, "d.jpg").await,
            );
            let spot = place("Oma's Hous", Some((46.7, 7.9)));
            set(&pool, &[a, b], Some(&spot)).await.unwrap();
            set(&pool, &[c], Some(&place("Oma's Haus", None)))
                .await
                .unwrap();
            set(
                &pool,
                &[d],
                Some(&town("Bern", (46.948, 7.4474), "Bern", "Switzerland")),
            )
            .await
            .unwrap();

            // A better spelling: the same place for both photos, with its position.
            let r = rename(&pool, "oma's hous", "Omas  Hous", false)
                .await
                .unwrap();
            assert_eq!(
                (r.name.as_str(), r.collides, r.merged, r.photos),
                ("Omas Hous", false, false, 2)
            );
            assert_eq!(at(&pool, a).await.unwrap().name, "Omas Hous");
            assert_eq!(at(&pool, b).await.unwrap().position(), Some((46.7, 7.9)));
            assert_eq!(ids(&pool, filter(Some("omas hous"), None)).await, [a, b]);
            assert!(ids(&pool, filter(Some("Oma's Hous"), None))
                .await
                .is_empty());
            assert_eq!(ids(&pool, filter(None, Some("omas"))).await, [a, b]);

            // Taken by another place: nothing happens until it is confirmed.
            let r = rename(&pool, "Omas Hous", "OMA'S HAUS", false)
                .await
                .unwrap();
            assert_eq!(
                (r.name.as_str(), r.collides, r.merged, r.photos),
                ("Oma's Haus", true, false, 2)
            );
            assert_eq!(rows(&pool).await, 3);
            assert_eq!(at(&pool, a).await.unwrap().name, "Omas Hous");

            // Confirmed: one place, in the spelling typed. It knew nothing, so it gets what the other knew.
            let r = rename(&pool, "Omas Hous", "oma's HAUS", true)
                .await
                .unwrap();
            assert_eq!(
                (r.name.as_str(), r.collides, r.merged, r.photos),
                ("oma's HAUS", false, true, 2)
            );
            assert_eq!(rows(&pool).await, 2);
            for id in [a, b, c] {
                let p = at(&pool, id).await.unwrap();
                assert_eq!(
                    (p.name.as_str(), p.position()),
                    ("oma's HAUS", Some((46.7, 7.9)))
                );
            }

            // A place that knows something keeps it, whichever way round they merge.
            let r = rename(&pool, "oma's haus", "Bern", true).await.unwrap();
            assert!(r.merged);
            let p = at(&pool, a).await.unwrap();
            assert_eq!((p.name.as_str(), p.city.as_deref()), ("Bern", Some("Bern")));
            assert_eq!(p.position(), Some((46.948, 7.4474)));
            assert_eq!(rows(&pool).await, 1);
            let counts = crate::db::image_stats(&pool, &ImageFilters::default())
                .await
                .unwrap()
                .places;
            assert_eq!(counts.iter().map(|p| p.count).collect::<Vec<_>>(), [4]);

            assert!(rename(&pool, "Nowhere", "Somewhere", false).await.is_err());
            assert!(rename(&pool, "Bern", " ", false).await.is_err());
            assert_eq!(photos_at(&pool, "BERN").await.unwrap(), [a, b, c, d]);
            assert!(photos_at(&pool, "Thun").await.unwrap().is_empty());
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn photos_cut_from_a_scan_start_with_its_place() {
        let dir = scratch("places_split");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let scan = photo(&pool, "scan.jpg").await;
            let home = town("Interlaken", (46.6863, 7.8632), "Bern", "Switzerland");
            set(&pool, &[scan], Some(&home)).await.unwrap();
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
                assert_eq!(at(&pool, k).await, Some(home.clone()));
            }
            // The scan is behind its photos: only they count.
            let counts = crate::db::image_stats(&pool, &ImageFilters::default())
                .await
                .unwrap()
                .places;
            assert_eq!(counts.iter().map(|p| p.count).collect::<Vec<_>>(), [2]);
            assert_eq!(ids(&pool, filter(Some("Interlaken"), None)).await, kids);
            assert_eq!(crate::db::edited_parts(&pool, scan).await.unwrap(), 0);

            // Another place for one of them counts as working on it.
            set(&pool, &kids[..1], Some(&place("Thun", None)))
                .await
                .unwrap();
            assert_eq!(crate::db::edited_parts(&pool, scan).await.unwrap(), 1);
            set(&pool, &kids[..1], Some(&home)).await.unwrap();
            assert_eq!(crate::db::edited_parts(&pool, scan).await.unwrap(), 0);
            set(&pool, &kids[..1], None).await.unwrap();
            assert_eq!(crate::db::edited_parts(&pool, scan).await.unwrap(), 1);

            // Rejoining takes the photos with it; the scan keeps its place.
            crate::db::delete_images(&pool, &kids).await.unwrap();
            assert_eq!(at(&pool, scan).await, Some(home));
            assert_eq!(rows(&pool).await, 1);
            crate::db::delete_images(&pool, &[scan]).await.unwrap();
            assert_eq!(rows(&pool).await, 0);
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_older_database_gains_the_places_table() {
        let dir = scratch("places_migrate");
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
            assert!(sqlx::query("SELECT 1 FROM places")
                .fetch_all(&old)
                .await
                .is_err());
            old.close().await;
            for round in 0..3 {
                let pool = crate::db::init_pool(&dir).await.unwrap();
                let had = at(&pool, 1).await;
                assert_eq!(had.is_some(), round > 0);
                set(&pool, &[1], Some(&place(&format!("Place {round}"), None)))
                    .await
                    .unwrap();
                pool.close().await;
            }
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn names(found: &[Suggestion]) -> Vec<&str> {
        found.iter().map(|s| s.place.name.as_str()).collect()
    }

    #[test]
    fn the_field_offers_used_places_first_and_then_towns() {
        let dir = scratch("places_suggest");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let mut photos = Vec::new();
            for i in 0..6 {
                photos.push(photo(&pool, &format!("{i}.jpg")).await);
            }
            let home = town("Interlaken", (46.6863, 7.8632), "Bern", "Switzerland");
            set(&pool, &photos[..3], Some(&home)).await.unwrap();
            set(&pool, &photos[3..5], Some(&place("Zürich", None)))
                .await
                .unwrap();
            set(
                &pool,
                &photos[5..],
                Some(&place("Oma's Haus", Some((46.0, 7.0)))),
            )
            .await
            .unwrap();

            // Nothing typed: what is used, the most used first, and no towns.
            let found = suggest(&pool, "", 8).await.unwrap();
            assert_eq!(names(&found), ["Interlaken", "Zürich", "Oma's Haus"]);
            assert_eq!(
                found.iter().map(|s| s.photos).collect::<Vec<_>>(),
                [Some(3), Some(2), Some(1)]
            );
            assert_eq!(found[0].place, home);

            // A used place before the towns, and the town of that name adds a position to it.
            let found = suggest(&pool, "zuerich", 8).await.unwrap();
            assert_eq!(found[0].place.name, "Zürich");
            assert_eq!(found[0].photos, Some(2));
            let t = &found[1];
            assert_eq!((t.place.name.as_str(), t.photos), ("Zürich", None));
            assert_eq!(t.place.country.as_deref(), Some("Switzerland"));
            assert!(distance_km(t.place.position().unwrap(), (47.37, 8.55)) < 10.0);

            // A town that is a used place already is not offered twice; another town of that
            // name is, with where it is.
            let found = suggest(&pool, "Interlaken", 8).await.unwrap();
            assert_eq!(found[0].photos, Some(3));
            assert!(found[1..].iter().all(|s| s.photos.is_none()));
            let others: Vec<&str> = names(&found[1..]);
            assert!(!others.contains(&"Interlaken"), "{others:?}");
            assert!(others.contains(&"Interlaken, California"), "{others:?}");
            assert!(others.contains(&"Interlaken, New Jersey"), "{others:?}");

            // Part of the name of a used place, or of the town or country it is in.
            assert_eq!(
                names(&suggest(&pool, "oma", 3).await.unwrap())[0],
                "Oma's Haus"
            );
            assert_eq!(
                names(&suggest(&pool, "switz", 1).await.unwrap()),
                ["Interlaken"]
            );
            assert_eq!(
                names(&suggest(&pool, "haus", 3).await.unwrap())[0],
                "Oma's Haus"
            );

            // Towns of one name get names of their own.
            set(
                &pool,
                &photos[..1],
                Some(&place("Vienna", Some((38.9, -77.27)))),
            )
            .await
            .unwrap();
            let found = suggest(&pool, "Vienna", 12).await.unwrap();
            let mut seen = HashSet::new();
            for s in &found {
                assert!(seen.insert(key(&s.place.name)), "{:?}", names(&found));
            }
            assert_eq!(found[0].photos, Some(1));
            assert!(found.iter().any(|s| s.place.name == "Vienna, Austria"
                || s.place.name == "Vienna, Wien"
                || s.place.country.as_deref() == Some("Austria")));
            assert!(found.len() <= 12);
            assert!(suggest(&pool, "zz", 8).await.unwrap().is_empty());
            assert_eq!(suggest(&pool, "bern", 2).await.unwrap().len(), 2);
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_town_makes_a_place_with_where_it_is() {
        let t = gazetteer::Town {
            name: "Neustadt".into(),
            region: Some("Saxony".into()),
            country: "Germany".into(),
            lat: 51.0,
            lon: 14.0,
            population: 10,
        };
        let p = town_place(&t, &[]).unwrap();
        assert_eq!(p.name, "Neustadt");
        assert_eq!(p.position(), Some((51.0, 14.0)));
        assert_eq!(
            (p.city.as_deref(), p.state.as_deref(), p.country.as_deref()),
            (Some("Neustadt"), Some("Saxony"), Some("Germany"))
        );
        // Another position under that name: it says where it is, then the country.
        let far = place("Neustadt", Some((50.0, 8.0)));
        assert_eq!(
            town_place(&t, std::slice::from_ref(&far)).unwrap().name,
            "Neustadt, Saxony"
        );
        let both = [far, place("Neustadt, Saxony", Some((48.0, 11.0)))];
        assert_eq!(
            town_place(&t, &both).unwrap().name,
            "Neustadt, Saxony, Germany"
        );
        let all = [
            both[0].clone(),
            both[1].clone(),
            place("Neustadt, Saxony, Germany", Some((47.0, 9.0))),
        ];
        assert_eq!(town_place(&t, &all), None);
        // Close by: that is the place already. A name without position takes this one.
        assert_eq!(
            town_place(&t, &[place("neustadt", Some((51.03, 14.02)))]),
            None
        );
        assert_eq!(
            town_place(&t, &[place("neustadt", None)])
                .unwrap()
                .position(),
            Some((51.0, 14.0))
        );
    }

    #[test]
    fn a_written_name_finds_its_town_or_asks_which() {
        let dir = scratch("meant");
        tauri::async_runtime::block_on(async {
            let pool = crate::db::init_pool(&dir).await.unwrap();
            let uri = meant(&pool, "Altdorf, Uri").await.unwrap();
            assert_eq!(uri.state.as_deref(), Some("Uri"));
            assert_eq!(
                meant(&pool, "altdorf, switzerland, uri").await.unwrap(),
                uri
            );
            let e = meant(&pool, "Altdorf").await.unwrap_err().to_string();
            assert!(e.contains("Altdorf, Uri, Switzerland"), "{e}");
            let zurich = meant(&pool, "Zürich").await.unwrap();
            assert_eq!(zurich.country.as_deref(), Some("Switzerland"));
            assert!(zurich.position().is_some());
            let hut = meant(&pool, "Grandma's garden, back").await.unwrap();
            assert_eq!(hut.name, "Grandma's garden, back");
            assert_eq!(hut.position(), None);

            // A place used before is meant first, whichever town it is.
            let id = photo(&pool, "a.jpg").await;
            set(&pool, &[id], Some(&uri)).await.unwrap();
            assert_eq!(meant(&pool, "ALTDORF").await.unwrap(), uri);
            assert_eq!(meant(&pool, "Altdorf, Uri").await.unwrap(), uri);
            pool.close().await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
