//! Groups of faces that look like one person, so that a person can be named once
//! for all of their photos. Only faces nobody has named are grouped.
//!
//! The grouping is agglomerative with average linkage: every face starts alone,
//! and the two groups whose faces are, on average, the most alike are joined, as
//! long as that average is at least `MERGE`. Averaging over all pairs is what
//! keeps it careful: one face that happens to look like two people does not
//! join them, and a chain of look-alikes does not run together. Two faces of one
//! photo are two people, so groups that share a photo are never joined. When in
//! doubt it leaves groups apart: naming two groups with the same name joins them
//! again, while a mixed group has to be taken apart by hand.
//!
//! It is deterministic: the same faces give the same groups, whatever the number
//! of threads, since every tie is broken by the order of the faces (their ids).

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};

use anyhow::{anyhow, ensure, Result};
use rayon::prelude::*;
use serde::Serialize;
use sqlx::SqlitePool;
use tauri::ipc::Channel;

use crate::faces::{cosine, from_blob, tokens};
use crate::matching::{best_person, known_faces};
use crate::models::ProgressEvent;
use crate::state::AppState;
use crate::{commands, db, faces, people};

/// How alike two groups must be, on average over all their pairs of faces, to be
/// joined. 22 portraits of 6 people, up to 56 years apart, came out in 7 groups
/// here, no group holding two people; lower values gave the same groups, and from
/// 0.45 on people split in more and more groups (0.55: 21 groups). See
/// `real_models_group_portraits`.
pub const MERGE: f32 = 0.40;

/// How many of the most alike faces are looked at for each face. Groups can only
/// be joined where such a pair links them, which keeps the work and the memory in
/// proportion to the number of faces; a group of thousands is still joined through
/// the faces that are alike.
const NEIGHBOURS: usize = 24;

/// Faces compared with all the others in one go, while they are in the cache.
const ROWS: usize = 32;

/// A face to group: the photo it is on, and its embedding (length 1).
pub struct Item {
    pub image: i64,
    pub embedding: Vec<f32>,
}

/// For each face, the faces most alike it (and how alike), the most alike first,
/// at least `merge` alike and not on the same photo.
fn neighbours(items: &[Item], merge: f32) -> Vec<Vec<(f32, usize)>> {
    let starts: Vec<usize> = (0..items.len()).step_by(ROWS).collect();
    let blocks: Vec<Vec<Vec<(f32, usize)>>> = starts
        .into_par_iter()
        .map(|start| {
            let rows = &items[start..(start + ROWS).min(items.len())];
            let mut lists: Vec<Vec<(f32, usize)>> = vec![Vec::new(); rows.len()];
            for (j, other) in items.iter().enumerate() {
                for (r, (row, list)) in rows.iter().zip(&mut lists).enumerate() {
                    if start + r == j || row.image == other.image {
                        continue;
                    }
                    let c = cosine(&row.embedding, &other.embedding);
                    if c < merge || (list.len() == NEIGHBOURS && c <= list[NEIGHBOURS - 1].0) {
                        continue;
                    }
                    // After the faces just as alike that came first.
                    list.insert(list.partition_point(|&(x, _)| x >= c), (c, j));
                    list.truncate(NEIGHBOURS);
                }
            }
            lists
        })
        .collect();
    blocks.into_iter().flatten().collect()
}

#[derive(Default)]
struct Cluster {
    /// The sum of the embeddings of its faces.
    sum: Vec<f32>,
    /// Indices of its faces.
    members: Vec<usize>,
    /// The photos its faces are on, sorted.
    images: Vec<i64>,
    /// The groups that have a face among the neighbours of one of its faces.
    near: Vec<usize>,
}

/// Two groups that could be joined, and how alike they were when this was noted.
struct Pair {
    linkage: f32,
    a: usize,
    b: usize,
    seen: (u32, u32),
}

impl PartialEq for Pair {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Pair {}
impl PartialOrd for Pair {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Pair {
    /// The most alike first, then the lowest numbers.
    fn cmp(&self, other: &Self) -> Ordering {
        self.linkage
            .total_cmp(&other.linkage)
            .then(other.a.cmp(&self.a))
            .then(other.b.cmp(&self.b))
    }
}

/// How alike two groups are: the mean of the cosines of all their pairs of faces,
/// which is the dot product of their sums over the number of pairs.
fn linkage(a: &Cluster, b: &Cluster) -> f32 {
    cosine(&a.sum, &b.sum) / (a.members.len() * b.members.len()) as f32
}

fn share(a: &[i64], b: &[i64]) -> bool {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            Ordering::Equal => return true,
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
        }
    }
    false
}

/// The sorted union of two sorted lists, without `skip`.
fn union<T: Ord + Copy>(a: &[T], b: &[T], skip: &[T]) -> Vec<T> {
    let mut out: Vec<T> = a.iter().chain(b).copied().collect();
    out.sort_unstable();
    out.dedup();
    out.retain(|x| !skip.contains(x));
    out
}

/// Sort the faces into groups. Returns, for each group, the indices of its faces,
/// the most typical face of the group first (the one most like the group's mean).
/// The groups come largest first, and the groups of one size by their first face.
pub fn group(items: &[Item]) -> Vec<Vec<usize>> {
    group_at(items, MERGE)
}

fn group_at(items: &[Item], merge: f32) -> Vec<Vec<usize>> {
    let near = neighbours(items, merge);
    let mut clusters: Vec<Cluster> = items
        .iter()
        .enumerate()
        .map(|(i, item)| Cluster {
            sum: item.embedding.clone(),
            members: vec![i],
            images: vec![item.image],
            near: Vec::new(),
        })
        .collect();
    let mut seen = vec![0u32; items.len()];
    let mut alive = vec![true; items.len()];
    let mut heap = BinaryHeap::new();
    for (i, list) in near.iter().enumerate() {
        for &(_, j) in list {
            let (a, b) = (i.min(j), i.max(j));
            clusters[a].near.push(b);
            clusters[b].near.push(a);
        }
    }
    for cluster in &mut clusters {
        cluster.near.sort_unstable();
        cluster.near.dedup();
    }
    for a in 0..clusters.len() {
        for &b in clusters[a].near.iter().filter(|&&b| b > a) {
            heap.push(Pair {
                linkage: linkage(&clusters[a], &clusters[b]),
                a,
                b,
                seen: (0, 0),
            });
        }
    }
    while let Some(pair) = heap.pop() {
        let (a, b) = (pair.a, pair.b);
        if !alive[a] || !alive[b] || seen[a] != pair.seen.0 || seen[b] != pair.seen.1 {
            continue;
        }
        if share(&clusters[a].images, &clusters[b].images) {
            continue;
        }
        // `b` joins `a`.
        let gone = std::mem::take(&mut clusters[b]);
        alive[b] = false;
        seen[b] += 1;
        seen[a] += 1;
        let joined = &mut clusters[a];
        for (s, t) in joined.sum.iter_mut().zip(&gone.sum) {
            *s += t;
        }
        joined.members.extend(gone.members);
        joined.images = union(&joined.images, &gone.images, &[]);
        joined.near = union(&joined.near, &gone.near, &[a, b]);
        let near = joined.near.clone();
        for &c in &near {
            let list = &mut clusters[c].near;
            list.retain(|&x| x != b);
            if let Err(at) = list.binary_search(&a) {
                list.insert(at, a);
            }
            let l = linkage(&clusters[a], &clusters[c]);
            if l >= merge {
                let (x, y) = (a.min(c), a.max(c));
                heap.push(Pair {
                    linkage: l,
                    a: x,
                    b: y,
                    seen: (seen[x], seen[y]),
                });
            }
        }
    }
    let mut groups: Vec<Vec<usize>> = clusters
        .into_iter()
        .zip(alive)
        .filter(|(_, alive)| *alive)
        .map(|(cluster, _)| {
            let mut members = cluster.members;
            members.sort_unstable();
            let mut typical: Vec<(f32, usize)> = members
                .iter()
                .map(|&m| (cosine(&items[m].embedding, &cluster.sum), m))
                .collect();
            typical.sort_by(|x, y| y.0.total_cmp(&x.0).then(x.1.cmp(&y.1)));
            typical.into_iter().map(|(_, m)| m).collect()
        })
        .collect();
    groups.sort_by_key(|g| (std::cmp::Reverse(g.len()), g.iter().copied().min()));
    groups
}

/// The step of a task that names the faces of a group.
pub const NAME_FACES: &str = "name_faces";

/// A group of faces, as the people view shows it.
#[derive(Debug, Serialize, PartialEq)]
pub struct FaceGroup {
    /// The lowest id among its faces.
    pub id: i64,
    /// Its faces, the most typical first. Each is on a photo of its own.
    pub faces: Vec<i64>,
    /// Who it looks like, when a person with a name is clearly more alike than
    /// anybody else.
    pub guess: Option<Guess>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Guess {
    pub name: String,
    pub score: f32,
}

/// The groups of faces nobody has named, largest first; or, with `ignored`, of
/// the faces that were set aside as not being a person. Only faces that are big
/// and clear enough count, and of the photos that were not edited since their
/// faces were found, since a face on one of those may be cropped away. A face that
/// is the only one on a photo with only one person is that person's, and is left out.
pub async fn build(pool: &SqlitePool, ignored: bool) -> Result<Vec<FaceGroup>> {
    let rows: Vec<(i64, i64, Vec<u8>, String)> = sqlx::query_as(
        "SELECT f.id, f.image_id, f.embedding, s.token FROM faces f
         JOIN face_scans s ON s.image_id = f.image_id
         WHERE f.person_id IS NULL AND f.usable = 1 AND f.ignored = ?
           AND (f.ignored = 1 OR NOT (
             (SELECT COUNT(*) FROM faces g
              WHERE g.image_id = f.image_id AND g.usable = 1 AND g.ignored = 0) = 1
             AND (SELECT COUNT(*) FROM image_people p WHERE p.image_id = f.image_id) = 1))
         ORDER BY f.id",
    )
    .bind(ignored)
    .fetch_all(pool)
    .await?;
    let now = tokens(pool).await?;
    let none = faces::fold_token(&[]);
    let (ids, items): (Vec<i64>, Vec<Item>) = rows
        .into_iter()
        .filter(|(_, image, _, token)| ignored || token == now.get(image).unwrap_or(&none))
        .map(|(id, image, blob, _)| {
            (
                id,
                Item {
                    image,
                    embedding: from_blob(&blob),
                },
            )
        })
        .unzip();
    let known = if ignored {
        Vec::new()
    } else {
        known_faces(pool).await?
    };
    let names: HashMap<i64, String> = sqlx::query_as("SELECT id, name FROM people")
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
    tauri::async_runtime::spawn_blocking(move || {
        let groups = group(&items);
        groups
            .par_iter()
            .map(|members| {
                // A guess for a single face is the business of the photo's own
                // suggestions; a group has its mean to go by.
                let guess = (members.len() > 1 && !known.is_empty())
                    .then(|| {
                        let mean = unit_mean(members.iter().map(|&m| &items[m].embedding[..]));
                        best_person(&mean, &known, -1)
                    })
                    .flatten()
                    .and_then(|(person, score)| {
                        Some(Guess {
                            name: names.get(&person)?.clone(),
                            score,
                        })
                    });
                FaceGroup {
                    id: members.iter().map(|&m| ids[m]).min().unwrap_or(0),
                    faces: members.iter().map(|&m| ids[m]).collect(),
                    guess,
                }
            })
            .collect()
    })
    .await
    .map_err(|e| anyhow!(e))
}

/// The mean of some embeddings, scaled to length 1.
fn unit_mean<'a>(of: impl Iterator<Item = &'a [f32]>) -> Vec<f32> {
    let mut sum: Vec<f32> = Vec::new();
    for e in of {
        if sum.is_empty() {
            sum = e.to_vec();
        } else {
            sum.iter_mut().zip(e).for_each(|(s, x)| *s += x);
        }
    }
    let n = cosine(&sum, &sum).sqrt();
    if n > 0.0 {
        sum.iter_mut().for_each(|s| *s /= n);
    }
    sum
}

/// For each of these faces that is still unnamed, usable and on a photo that was
/// not edited since: the photo and the face, one face for each photo, in the order
/// of `ids`.
pub async fn naming_work(pool: &SqlitePool, ids: &[i64]) -> Result<Vec<(i64, i64)>> {
    let mut found: HashMap<i64, i64> = HashMap::new();
    for chunk in ids.chunks(500) {
        let mut qb = sqlx::QueryBuilder::new(
            "SELECT id, image_id FROM faces WHERE person_id IS NULL AND usable = 1 AND id IN (",
        );
        let mut list = qb.separated(", ");
        for id in chunk {
            list.push_bind(id);
        }
        list.push_unseparated(")");
        let rows: Vec<(i64, i64)> = qb.build_query_as().fetch_all(pool).await?;
        found.extend(rows);
    }
    let mut photos = std::collections::HashSet::new();
    Ok(ids
        .iter()
        .filter_map(|id| found.get(id).map(|image| (*image, *id)))
        .filter(|(image, _)| photos.insert(*image))
        .collect())
}

/// Say that `face` of the photo `image` is `name`: the person is put on the photo
/// and linked to the face, and the archive copy is written again when that changed
/// what it says. Nothing happens to a photo that was edited since its faces were
/// found, or whose face has a name already.
async fn name_one(state: &AppState, name: &str, image: i64, face: i64) -> Result<()> {
    let fresh = faces::token_of(&state.db, image).await?;
    let seen: Option<String> = sqlx::query_scalar(
        "SELECT s.token FROM face_scans s JOIN faces f ON f.image_id = s.image_id
         WHERE f.id = ? AND f.image_id = ? AND f.person_id IS NULL AND f.usable = 1",
    )
    .bind(face)
    .bind(image)
    .fetch_optional(&state.db)
    .await?;
    ensure!(seen.is_some(), "The face has a name already, or is gone");
    ensure!(
        seen == Some(fresh),
        "The photo was edited since its faces were found"
    );
    let before = commands::tagged(state, &[image])
        .await
        .map_err(|e| anyhow!(e))?;
    people::add(&state.db, &[image], &[name.to_string()]).await?;
    faces::link(&state.db, image, face, name).await?;
    // The photo is the task's no more, so that its archive copy can be written.
    state.release(image);
    commands::refile_ids(state, &[image], &before)
        .await
        .map_err(|e| anyhow!(e))
}

/// Name every face of `work` (see `naming_work`): the person is put on each photo
/// and linked to its face. Stops between two photos when asked to. A photo that
/// cannot be named counts as failed and the others go on.
pub async fn name_faces(
    state: &AppState,
    task_id: i64,
    name: &str,
    work: &[(i64, i64)],
    channel: &Channel<ProgressEvent>,
) -> Result<String> {
    let total = work.len() as i64;
    let photos: Vec<i64> = work.iter().map(|w| w.0).collect();
    state.set_busy(&photos);
    db::set_task_status(&state.db, task_id, "running", None).await?;
    let _ = channel.send(ProgressEvent::TaskStarted { task_id, total });
    let (mut completed, mut failed) = (0, 0);
    let mut stopped = false;
    for &(image, face) in work {
        if state.is_cancelled() {
            stopped = true;
            break;
        }
        let _ = channel.send(ProgressEvent::ImageStarted {
            task_id,
            image_id: image,
        });
        let _ = channel.send(ProgressEvent::StepStarted {
            task_id,
            image_id: image,
            step: NAME_FACES.to_string(),
        });
        db::set_task_item(&state.db, task_id, image, "running", None, None).await?;
        match name_one(state, name, image, face).await {
            Ok(()) => {
                completed += 1;
                let _ = channel.send(ProgressEvent::StepCompleted {
                    task_id,
                    image_id: image,
                    step: NAME_FACES.to_string(),
                });
                db::set_task_item(&state.db, task_id, image, "completed", None, None).await?;
            }
            Err(e) => {
                failed += 1;
                let msg = e.to_string();
                log::warn!("task {task_id}: naming a face on image {image} failed: {msg}");
                db::set_task_item(&state.db, task_id, image, "failed", None, Some(&msg)).await?;
                let _ = channel.send(ProgressEvent::ImageFailed {
                    task_id,
                    image_id: image,
                    error: msg,
                });
            }
        }
        state.release(image);
        db::update_task_counts(&state.db, task_id, completed, failed).await?;
        let _ = channel.send(ProgressEvent::Progress {
            task_id,
            image_id: image,
            completed,
            failed,
            total,
        });
    }
    let status = if stopped { "cancelled" } else { "completed" };
    db::set_task_status(&state.db, task_id, status, None).await?;
    let _ = channel.send(ProgressEvent::TaskCompleted {
        task_id,
        status: status.to_string(),
    });
    Ok(status.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fixed stream of numbers, so that a test sees the same faces every time.
    struct Dice(u64);

    impl Dice {
        fn next(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 40) as f32 / (1u64 << 24) as f32
        }

        /// Roughly normally distributed, mean 0.
        fn gauss(&mut self) -> f32 {
            (0..6).map(|_| self.next()).sum::<f32>() - 3.0
        }

        fn direction(&mut self, dim: usize) -> Vec<f32> {
            unit((0..dim).map(|_| self.gauss()).collect())
        }
    }

    fn unit(mut v: Vec<f32>) -> Vec<f32> {
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        v.iter_mut().for_each(|x| *x /= n);
        v
    }

    /// A face of a person: their direction with noise, `noise` times as long.
    fn face(who: &[f32], noise: f32, dice: &mut Dice) -> Vec<f32> {
        let n = dice.direction(who.len());
        unit(who.iter().zip(n).map(|(w, n)| w + noise * n).collect())
    }

    const DIM: usize = 128;
    /// Two faces of a person this far from them are about 0.6 alike.
    const NOISE: f32 = 0.8;

    /// `sizes[p]` faces of person `p`, each on a photo of its own: the people they
    /// are, and the faces.
    fn crowd(sizes: &[usize], seed: u64) -> (Vec<usize>, Vec<Item>) {
        let mut dice = Dice(seed);
        let people: Vec<Vec<f32>> = sizes.iter().map(|_| dice.direction(DIM)).collect();
        let mut who = Vec::new();
        let mut items = Vec::new();
        for (p, &n) in sizes.iter().enumerate() {
            for _ in 0..n {
                items.push(Item {
                    image: items.len() as i64,
                    embedding: face(&people[p], NOISE, &mut dice),
                });
                who.push(p);
            }
        }
        (who, items)
    }

    #[test]
    fn people_come_out_in_one_group_each() {
        let (who, items) = crowd(&[20, 14, 9, 5, 3], 7);
        let groups = group(&items);
        let sizes: Vec<usize> = groups.iter().map(Vec::len).collect();
        assert_eq!(sizes, [20, 14, 9, 5, 3]);
        for g in &groups {
            assert!(g.iter().all(|&i| who[i] == who[g[0]]), "mixed: {g:?}");
        }
    }

    #[test]
    fn a_thousand_faces_are_sorted_without_mixing_two_people() {
        let (who, items) = crowd(&[25; 40], 11);
        let groups = group(&items);
        for g in &groups {
            assert!(g.iter().all(|&i| who[i] == who[g[0]]), "mixed: {g:?}");
        }
        let alone = groups.iter().filter(|g| g.len() == 1).count();
        assert!(alone <= 20, "{alone} faces left alone");
        assert!(groups.len() <= 70, "{} groups for 40 people", groups.len());
    }

    #[test]
    fn two_faces_of_one_photo_are_never_in_a_group_together() {
        // The same person twice on each of 15 photos.
        let mut dice = Dice(3);
        let person = dice.direction(DIM);
        let items: Vec<Item> = (0..30)
            .map(|i| Item {
                image: i / 2,
                embedding: face(&person, 0.3, &mut dice),
            })
            .collect();
        let groups = group(&items);
        assert!(groups.len() >= 2);
        for g in &groups {
            let mut images: Vec<i64> = g.iter().map(|&i| items[i].image).collect();
            images.sort_unstable();
            images.dedup();
            assert_eq!(images.len(), g.len(), "a photo twice in {g:?}");
        }
    }

    #[test]
    fn a_chain_of_look_alikes_does_not_run_together() {
        // A is 0.55 like B, B is 0.55 like C, and A is 0.1 like C: chained, all
        // three would be one person; on average C is too far from A and B.
        let a = vec![1.0, 0.0, 0.0];
        let b = vec![0.55, 0.835, 0.0];
        let c = vec![0.1, 0.5945, 0.797];
        let mut dice = Dice(5);
        let mut items = Vec::new();
        for base in [&a, &b, &c] {
            for _ in 0..4 {
                let near: Vec<f32> = base.iter().map(|x| x + 0.02 * dice.gauss()).collect();
                items.push(Item {
                    image: items.len() as i64,
                    embedding: unit(near),
                });
            }
        }
        let sizes: Vec<usize> = group(&items).iter().map(Vec::len).collect();
        assert_eq!(sizes, [8, 4]);
    }

    #[test]
    fn a_face_between_two_people_does_not_join_them() {
        let mut dice = Dice(9);
        let (p, q) = (dice.direction(DIM), dice.direction(DIM));
        let between: Vec<f32> = unit(p.iter().zip(&q).map(|(a, b)| a + b).collect());
        let mut items: Vec<Item> = Vec::new();
        for who in [&p, &q] {
            for _ in 0..15 {
                items.push(Item {
                    image: items.len() as i64,
                    embedding: face(who, NOISE, &mut dice),
                });
            }
        }
        items.push(Item {
            image: 99,
            embedding: between,
        });
        let groups = group(&items);
        assert_eq!(groups.len(), 2, "{:?}", groups);
        for g in &groups {
            let firsts = g.iter().filter(|&&i| i < 15).count();
            assert!(firsts == 0 || firsts == g.iter().filter(|&&i| i < 30).count());
        }
    }

    #[test]
    fn the_groups_are_the_same_whatever_the_number_of_threads() {
        let (_, items) = crowd(&[30, 22, 17, 9, 4, 2, 1], 21);
        let run = |threads| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap()
                .install(|| group(&items))
        };
        assert_eq!(run(1), run(4));
        assert_eq!(run(1), group(&items));
    }

    #[test]
    fn largest_group_first_and_its_most_typical_face_first() {
        let mut dice = Dice(13);
        let who = dice.direction(DIM);
        let other = dice.direction(DIM);
        let mut items = vec![Item {
            image: 0,
            embedding: face(&other, NOISE, &mut dice),
        }];
        // The first of the larger group is the person themselves, no noise.
        for i in 0..10 {
            let noise = if i == 4 { 0.0 } else { NOISE };
            items.push(Item {
                image: 1 + i,
                embedding: face(&who, noise, &mut dice),
            });
        }
        for i in 0..4 {
            items.push(Item {
                image: 20 + i,
                embedding: face(&other, NOISE, &mut dice),
            });
        }
        let groups = group(&items);
        assert_eq!(groups[0].len(), 10);
        assert_eq!(groups[0][0], 5);
        assert!(groups.windows(2).all(|w| w[0].len() >= w[1].len()));
    }

    #[test]
    fn nothing_and_one_face() {
        assert!(group(&[]).is_empty());
        let one = [Item {
            image: 1,
            embedding: vec![1.0, 0.0],
        }];
        assert_eq!(group(&one), [[0]]);
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pa_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A filed photo whose faces were looked at: one face for each embedding.
    async fn seen(pool: &SqlitePool, name: &str, faces: &[Vec<f32>]) -> i64 {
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
        db::add_snapshot(pool, id, 0, "base", "x").await.unwrap();
        let list: Vec<faces::NewFace> = faces
            .iter()
            .enumerate()
            .map(|(i, embedding)| faces::NewFace {
                x: 0.1 + 0.4 * i as f32,
                y: 0.1,
                w: 0.2,
                h: 0.3,
                score: 0.9,
                usable: true,
                embedding: embedding.clone(),
                crop: None,
            })
            .collect();
        let token = faces::token_of(pool, id).await.unwrap();
        faces::store(pool, id, &token, (100, 100), &list)
            .await
            .unwrap();
        id
    }

    async fn faces_of(pool: &SqlitePool, image: i64) -> Vec<i64> {
        sqlx::query_scalar("SELECT id FROM faces WHERE image_id = ? ORDER BY id")
            .bind(image)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    async fn sizes(pool: &SqlitePool, ignored: bool) -> Vec<usize> {
        build(pool, ignored)
            .await
            .unwrap()
            .iter()
            .map(|g| g.faces.len())
            .collect()
    }

    /// `n` photos with one face of the person `who`, a face each.
    async fn photos_of(pool: &SqlitePool, who: &[f32], n: usize, dice: &mut Dice) -> Vec<i64> {
        let mut out = Vec::new();
        for i in 0..n {
            let e = face(who, 0.5, dice);
            out.push(seen(pool, &format!("p{}_{i}.jpg", dice.next()), &[e]).await);
        }
        out
    }

    #[test]
    fn faces_nobody_named_come_in_groups_largest_first() {
        let dir = scratch("group_build");
        tauri::async_runtime::block_on(async {
            let pool = db::init_pool(&dir).await.unwrap();
            let mut dice = Dice(17);
            let (a, b, c) = (
                dice.direction(DIM),
                dice.direction(DIM),
                dice.direction(DIM),
            );
            photos_of(&pool, &a, 6, &mut dice).await;
            photos_of(&pool, &b, 4, &mut dice).await;
            photos_of(&pool, &c, 1, &mut dice).await;
            // A photo with two people on it belongs to both of their groups.
            seen(
                &pool,
                "two.jpg",
                &[face(&a, 0.5, &mut dice), face(&b, 0.5, &mut dice)],
            )
            .await;
            let groups = build(&pool, false).await.unwrap();
            assert_eq!(
                groups.iter().map(|g| g.faces.len()).collect::<Vec<_>>(),
                [7, 5, 1]
            );
            assert!(groups.iter().all(|g| g.guess.is_none()));
            // The id of a group is its lowest face, and it comes first only by fit.
            assert!(groups
                .iter()
                .all(|g| g.id == *g.faces.iter().min().unwrap()));
            // The same again, as often as asked.
            assert_eq!(build(&pool, false).await.unwrap(), groups);
        });
    }

    #[test]
    fn what_cannot_be_named_is_not_in_a_group() {
        let dir = scratch("group_left_out");
        tauri::async_runtime::block_on(async {
            let pool = db::init_pool(&dir).await.unwrap();
            let mut dice = Dice(19);
            let a = dice.direction(DIM);
            let photos = photos_of(&pool, &a, 8, &mut dice).await;
            assert_eq!(sizes(&pool, false).await, [8]);

            // A small face is not to go by.
            sqlx::query("UPDATE faces SET usable = 0 WHERE image_id = ?")
                .bind(photos[0])
                .execute(&pool)
                .await
                .unwrap();
            // A photo cropped since its faces were found may have lost the face.
            db::add_snapshot(&pool, photos[1], 1, "crop", "y")
                .await
                .unwrap();
            db::set_history_pos(&pool, photos[1], 1).await.unwrap();
            // A face with a name is no business of a group, and neither is a face
            // that was set aside.
            crate::people::add(
                &pool,
                &[photos[2], photos[3]],
                &["Rosa".into(), "Hans".into()],
            )
            .await
            .unwrap();
            let f2 = faces_of(&pool, photos[2]).await[0];
            faces::link(&pool, photos[2], f2, "Rosa").await.unwrap();
            let f3 = faces_of(&pool, photos[3]).await[0];
            faces::set_ignored(&pool, &[f3], true).await.unwrap();
            // The only face of a photo with only one name is that person's.
            crate::people::add(&pool, &[photos[4]], &["Rosa".into()])
                .await
                .unwrap();
            assert_eq!(sizes(&pool, false).await, [3]);
            assert_eq!(sizes(&pool, true).await, [1]);
            // The faces of a photo with the name and another one are another matter.
            crate::people::add(&pool, &[photos[5]], &["Rosa".into(), "Hans".into()])
                .await
                .unwrap();
            assert_eq!(sizes(&pool, false).await, [3]);
        });
    }

    #[test]
    fn faces_set_aside_can_be_taken_back_and_a_name_takes_them_back_too() {
        let dir = scratch("group_ignore");
        tauri::async_runtime::block_on(async {
            let pool = db::init_pool(&dir).await.unwrap();
            let mut dice = Dice(23);
            let a = dice.direction(DIM);
            let photos = photos_of(&pool, &a, 5, &mut dice).await;
            let mut ids = Vec::new();
            for p in &photos {
                ids.extend(faces_of(&pool, *p).await);
            }
            faces::set_ignored(&pool, &ids, true).await.unwrap();
            assert!(sizes(&pool, false).await.is_empty());
            assert_eq!(sizes(&pool, true).await, [5]);
            // Photos edited since are no reason to lose track of the ones set aside.
            db::add_snapshot(&pool, photos[0], 1, "crop", "y")
                .await
                .unwrap();
            db::set_history_pos(&pool, photos[0], 1).await.unwrap();
            assert_eq!(sizes(&pool, true).await, [5]);
            faces::set_ignored(&pool, &ids, false).await.unwrap();
            assert_eq!(sizes(&pool, false).await, [4]);
            assert!(sizes(&pool, true).await.is_empty());

            // A name given to a face that was set aside takes it back.
            faces::set_ignored(&pool, &ids[1..2], true).await.unwrap();
            crate::people::add(&pool, &[photos[1]], &["Rosa".into(), "Hans".into()])
                .await
                .unwrap();
            faces::link(&pool, photos[1], ids[1], "Rosa").await.unwrap();
            assert!(sizes(&pool, true).await.is_empty());
            // A face with a name is not set aside by setting a group aside.
            faces::set_ignored(&pool, &ids, true).await.unwrap();
            let linked: Option<i64> =
                sqlx::query_scalar("SELECT person_id FROM faces WHERE id = ?")
                    .bind(ids[1])
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert!(linked.is_some());
            assert_eq!(sizes(&pool, true).await, [4]);
        });
    }

    #[test]
    fn a_group_is_guessed_when_somebody_named_is_clearly_alike() {
        let dir = scratch("group_guess");
        tauri::async_runtime::block_on(async {
            let pool = db::init_pool(&dir).await.unwrap();
            let mut dice = Dice(29);
            let (anna, other) = (dice.direction(DIM), dice.direction(DIM));
            // Anna on a photo with two faces, linked by hand.
            let both = seen(
                &pool,
                "both.jpg",
                &[face(&anna, 0.5, &mut dice), face(&other, 0.5, &mut dice)],
            )
            .await;
            crate::people::add(&pool, &[both], &["Anna".into(), "Hans".into()])
                .await
                .unwrap();
            let linked = faces_of(&pool, both).await[0];
            faces::link(&pool, both, linked, "Anna").await.unwrap();
            // Two groups of unnamed faces: hers, and somebody else's.
            photos_of(&pool, &anna, 4, &mut dice).await;
            let stranger = dice.direction(DIM);
            photos_of(&pool, &stranger, 3, &mut dice).await;
            let groups = build(&pool, false).await.unwrap();
            let guess = |g: &FaceGroup| g.guess.as_ref().map(|g| g.name.clone());
            // The face of "other" on the photo is in a group of its own with nobody
            // to be like, and a group of one is not guessed.
            let big = groups.iter().find(|g| g.faces.len() == 4).unwrap();
            assert_eq!(guess(big).as_deref(), Some("Anna"));
            assert!(big.guess.as_ref().unwrap().score > crate::matching::SUGGEST_MIN);
            let small = groups.iter().find(|g| g.faces.len() == 3).unwrap();
            assert_eq!(guess(small), None);
        });
    }

    #[test]
    fn naming_work_is_one_face_for_each_photo_that_can_still_be_named() {
        let dir = scratch("group_work");
        tauri::async_runtime::block_on(async {
            let pool = db::init_pool(&dir).await.unwrap();
            let mut dice = Dice(31);
            let a = dice.direction(DIM);
            let two = seen(
                &pool,
                "two.jpg",
                &[face(&a, 0.5, &mut dice), face(&a, 0.5, &mut dice)],
            )
            .await;
            let one = seen(&pool, "one.jpg", &[face(&a, 0.5, &mut dice)]).await;
            let named = seen(&pool, "named.jpg", &[face(&a, 0.5, &mut dice)]).await;
            crate::people::add(&pool, &[named], &["Rosa".into()])
                .await
                .unwrap();
            let f = faces_of(&pool, named).await[0];
            faces::link(&pool, named, f, "Rosa").await.unwrap();
            let small = seen(&pool, "small.jpg", &[face(&a, 0.5, &mut dice)]).await;
            sqlx::query("UPDATE faces SET usable = 0 WHERE image_id = ?")
                .bind(small)
                .execute(&pool)
                .await
                .unwrap();
            let mut ids = Vec::new();
            for p in [one, two, named, small] {
                ids.extend(faces_of(&pool, p).await);
            }
            let work = naming_work(&pool, &ids).await.unwrap();
            let two_faces = faces_of(&pool, two).await;
            assert_eq!(
                work,
                [(one, faces_of(&pool, one).await[0]), (two, two_faces[0])]
            );
            assert!(naming_work(&pool, &[]).await.unwrap().is_empty());
        });
    }

    /// Groups the real faces of photographs at several values of the threshold and
    /// prints how well that went: `PHOTO_ARCHIVER_MODEL_DIR` holds the models,
    /// `PHOTO_ARCHIVER_FACE_PHOTOS` portraits named `<person>_<anything>` and,
    /// beside them, group photos named `<anything>_group...` or in a `groups`
    /// folder next to it, whose faces are only there to be grouped.
    /// `cargo test --lib grouping::tests::real_models -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs the models and photographs"]
    fn real_models_group_portraits() {
        let var = |k| std::path::PathBuf::from(std::env::var_os(k).expect(k));
        let (models, photos) = (
            var("PHOTO_ARCHIVER_MODEL_DIR"),
            var("PHOTO_ARCHIVER_FACE_PHOTOS"),
        );
        let mut paths: Vec<_> = std::fs::read_dir(&photos)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "jpg" || e == "png"))
            .collect();
        paths.sort();
        let mut items: Vec<Item> = Vec::new();
        let mut who: Vec<String> = Vec::new();
        for path in &paths {
            let img = crate::imaging::open_oriented(path).unwrap();
            let stem = path.file_stem().unwrap().to_string_lossy().to_string();
            let found = crate::faces::read_faces(&img, &models).unwrap();
            // The best face of a portrait is the person.
            for f in found.into_iter().take(1) {
                who.push(stem.split('_').next().unwrap().to_string());
                items.push(Item {
                    image: items.len() as i64,
                    embedding: f.embedding,
                });
            }
        }
        let portraits = items.len();
        if let Some(dir) = photos
            .parent()
            .map(|p| p.join("groups"))
            .filter(|d| d.exists())
        {
            let mut paths: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            paths.sort();
            for path in paths {
                let img = crate::imaging::open_oriented(&path).unwrap();
                let image = 1000 + items.len() as i64;
                for f in crate::faces::read_faces(&img, &models).unwrap() {
                    if f.usable {
                        who.push("?".into());
                        items.push(Item {
                            image,
                            embedding: f.embedding,
                        });
                    }
                }
            }
        }
        println!(
            "{} portraits of {} people, {} faces from group photos",
            portraits,
            who[..portraits]
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            items.len() - portraits
        );
        for merge in [0.30, 0.35, 0.40, 0.45, 0.50, 0.55] {
            let groups = group_at(&items, merge);
            // Of the portraits only: groups holding two people, and how many groups a person is in.
            let mixed = groups
                .iter()
                .filter(|g| {
                    let known: std::collections::BTreeSet<&String> = g
                        .iter()
                        .filter(|&&i| i < portraits)
                        .map(|&i| &who[i])
                        .collect();
                    known.len() > 1
                })
                .count();
            let mut parts = std::collections::BTreeMap::new();
            for g in &groups {
                for p in g
                    .iter()
                    .filter(|&&i| i < portraits)
                    .map(|&i| &who[i])
                    .collect::<std::collections::BTreeSet<_>>()
                {
                    *parts.entry(p.clone()).or_insert(0) += 1;
                }
            }
            println!(
                "merge at {merge:.2}: {} groups, {mixed} with two people mixed, groups per person: {parts:?}",
                groups.len()
            );
        }
    }

    /// How long it takes for tens of thousands of faces: `cargo test --release
    /// --lib grouping::tests::tens_of_thousands -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement, slow without --release"]
    fn tens_of_thousands_of_faces_are_grouped_in_seconds() {
        for n in [5_000usize, 20_000, 50_000] {
            // 512 numbers per face, as the recognition model makes them: 40 faces
            // per person, and a few people with many, as a family has.
            let mut dice = Dice(n as u64);
            let mut items: Vec<Item> = Vec::with_capacity(n);
            let mut who: Vec<usize> = Vec::with_capacity(n);
            let mut person = 0;
            while items.len() < n {
                let size = if person % 25 == 0 { 800 } else { 40 };
                let direction = dice.direction(512);
                for _ in 0..size.min(n - items.len()) {
                    let embedding = face(&direction, NOISE, &mut dice);
                    items.push(Item {
                        image: items.len() as i64,
                        embedding,
                    });
                    who.push(person);
                }
                person += 1;
            }
            let t = std::time::Instant::now();
            let groups = group(&items);
            let took = t.elapsed();
            let mixed = groups
                .iter()
                .filter(|g| g.iter().any(|&i| who[i] != who[g[0]]))
                .count();
            let single = groups.iter().filter(|g| g.len() == 1).count();
            println!(
                "{n} faces of {person} people: {} groups ({single} single, {mixed} mixed) in {took:?}",
                groups.len()
            );
            assert_eq!(mixed, 0);
        }
    }
}
