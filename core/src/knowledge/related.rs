//! Which lessons resemble which, computed from the stored `knowledge_embeddings` at request time.
//!
//! A reading, never a link: nothing here is written, and the typed links an owner writes are a
//! different thing. No model is called; a lesson with no stored vector resembles nothing.
//! Vectors are compared only with vectors of the same model, against that model's
//! `related_floor`. Conversation observations are never read, and only live lessons
//! ([`LIVE_STATUS_SQL`](super::LIVE_STATUS_SQL)) are ever offered.

use std::collections::{BTreeMap, HashMap};

use serde::Serialize;
use sqlx::SqlitePool;

use super::store::select_with_gain;
use super::{Known, LIVE_STATUS_SQL};

/// What every answer says it is, so a reader never takes it for a link somebody wrote.
pub const BASIS: &str = "computed_similarity";
/// Neighbours each lesson keeps in the bulk answer when the caller does not say.
pub const DEFAULT_PER_ITEM: i64 = 3;
/// The most neighbours each lesson keeps, whatever the caller asks.
pub const MAX_PER_ITEM: i64 = 5;
/// The most pairs the bulk answer carries, strongest first.
pub const MAX_PAIRS: usize = 2000;
/// The most vectors one request compares, newest lessons first. The bulk work grows with its
/// square.
pub const MAX_ITEMS: usize = 2000;

/// One lesson that resembles the one asked about.
#[derive(Debug, Serialize)]
pub struct RelatedLesson {
    pub lesson: Known,
    /// Cosine of the two embeddings, at most 1.0.
    pub similarity: f32,
}

/// The answer about one lesson.
#[derive(Debug, Serialize)]
pub struct Related {
    pub basis: &'static str,
    /// The model of the lesson's vector; `None` when it has none.
    pub model: Option<String>,
    /// The least similarity listed; `None` when the lesson has no vector.
    pub threshold: Option<f64>,
    /// Best first; a tie goes to the lower id.
    pub related: Vec<RelatedLesson>,
}

/// Two lessons that resemble each other, `a < b`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Pair {
    pub a: i64,
    pub b: i64,
    pub similarity: f32,
}

/// The answer about all live lessons.
#[derive(Debug, Serialize)]
pub struct Pairs {
    pub basis: &'static str,
    pub per_item: usize,
    /// The least similarity listed, for each model that has vectors here.
    pub thresholds: BTreeMap<String, f64>,
    /// How many live lessons had a vector and were compared.
    pub compared: usize,
    /// Older lessons were left out: there were more than [`MAX_ITEMS`].
    pub items_truncated: bool,
    /// Weaker pairs were left out: there were more than [`MAX_PAIRS`].
    pub pairs_truncated: bool,
    /// Strongest first.
    pub pairs: Vec<Pair>,
}

/// One stored vector as read: `(knowledge_id, model, dim, blob)`.
type Stored = (i64, String, i64, Vec<u8>);

/// The vectors of the live lessons, of one model or of all, newest first, in one query. Reads one
/// past [`MAX_ITEMS`] so the caller can tell that it cut.
async fn live_vectors(pool: &SqlitePool, model: Option<&str>) -> sqlx::Result<Vec<Stored>> {
    // `AssertSqlSafe`, audited: the only interpolation is a literal; values are bound.
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT e.knowledge_id, e.model, e.dim, e.vector
           FROM knowledge_embeddings e
           JOIN knowledge k ON k.id = e.knowledge_id
          WHERE k.scope_kind <> 'observation' AND k.{LIVE_STATUS_SQL}
            AND (? IS NULL OR e.model = ?)
          ORDER BY e.knowledge_id DESC
          LIMIT ?"
    )))
    .bind(model)
    .bind(model)
    .bind(MAX_ITEMS as i64 + 1)
    .fetch_all(pool)
    .await
}

/// The vector scaled to length 1, so a cosine is one dot product. `None` when the blob does not
/// decode or has no direction.
fn unit(blob: &[u8], dim: i64) -> Option<Vec<f32>> {
    let mut vector = crate::embed::decode(blob, dim)?;
    let norm = vector
        .iter()
        .map(|x| f64::from(*x) * f64::from(*x))
        .sum::<f64>()
        .sqrt();
    if !norm.is_finite() || norm == 0.0 {
        return None;
    }
    for x in &mut vector {
        *x = (f64::from(*x) / norm) as f32;
    }
    Some(vector)
}

/// The cosine of two unit vectors; `None` when their lengths differ.
fn dot(a: &[f32], b: &[f32]) -> Option<f32> {
    if a.len() != b.len() {
        return None;
    }
    let sum: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    sum.is_finite().then(|| sum.min(1.0))
}

/// Runs `work` off the async threads.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> sqlx::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| sqlx::Error::Io(std::io::Error::other(error)))
}

/// The live lessons most like lesson `id`, at most `limit`. `None` when there is no such lesson or
/// it is a conversation observation. The lesson asked about may itself be over.
pub async fn related(pool: &SqlitePool, id: i64, limit: usize) -> sqlx::Result<Option<Related>> {
    let exists: Option<i64> =
        sqlx::query_scalar("SELECT id FROM knowledge WHERE id = ? AND scope_kind <> 'observation'")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    if exists.is_none() {
        return Ok(None);
    }
    let mut answer = Related {
        basis: BASIS,
        model: None,
        threshold: None,
        related: Vec::new(),
    };
    let source: Option<(String, i64, Vec<u8>)> = sqlx::query_as(
        "SELECT model, dim, vector FROM knowledge_embeddings WHERE knowledge_id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let Some((model, dim, blob)) = source else {
        return Ok(Some(answer));
    };
    let Some(source) = unit(&blob, dim) else {
        return Ok(Some(answer));
    };
    let floor = crate::embed::Thresholds::for_model(&model).related_floor;
    let others = live_vectors(pool, Some(&model)).await?;
    answer.model = Some(model);
    answer.threshold = Some(floor);

    let ranked = blocking(move || {
        let mut ranked: Vec<(i64, f32)> = others
            .into_iter()
            .take(MAX_ITEMS)
            .filter(|(other, ..)| *other != id)
            .filter_map(|(other, _, dim, blob)| {
                let similarity = dot(&source, &unit(&blob, dim)?)?;
                (f64::from(similarity) >= floor).then_some((other, similarity))
            })
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        ranked.truncate(limit);
        ranked
    })
    .await?;
    if ranked.is_empty() {
        return Ok(Some(answer));
    }

    let marks = vec!["?"; ranked.len()].join(", ");
    // `AssertSqlSafe`, audited: constants and literal `?` placeholders; every id is bound.
    let mut query = sqlx::query_as::<_, Known>(sqlx::AssertSqlSafe(format!(
        "{} WHERE k.id IN ({marks})",
        select_with_gain()
    )));
    for (other, _) in &ranked {
        query = query.bind(*other);
    }
    let mut lessons: HashMap<i64, Known> = query
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|lesson| (lesson.id, lesson))
        .collect();
    answer.related = ranked
        .into_iter()
        .filter_map(|(other, similarity)| {
            lessons
                .remove(&other)
                .map(|lesson| RelatedLesson { lesson, similarity })
        })
        .collect();
    Ok(Some(answer))
}

/// The strongest related pairs among the live lessons: a pair is listed when either side counts
/// the other among its `per_item` closest above the threshold.
pub async fn pairs(pool: &SqlitePool, per_item: usize) -> sqlx::Result<Pairs> {
    let rows = live_vectors(pool, None).await?;
    blocking(move || rank_pairs(rows, per_item)).await
}

/// The computing half of [`pairs`]: normalise once, then compare within each model.
fn rank_pairs(mut rows: Vec<Stored>, per_item: usize) -> Pairs {
    let items_truncated = rows.len() > MAX_ITEMS;
    rows.truncate(MAX_ITEMS);

    let mut models: BTreeMap<String, Vec<(i64, Vec<f32>)>> = BTreeMap::new();
    for (id, model, dim, blob) in rows {
        if let Some(vector) = unit(&blob, dim) {
            models.entry(model).or_default().push((id, vector));
        }
    }

    let mut thresholds = BTreeMap::new();
    let mut compared = 0;
    let mut kept: HashMap<(i64, i64), f32> = HashMap::new();
    for (model, items) in models {
        let floor = crate::embed::Thresholds::for_model(&model).related_floor;
        thresholds.insert(model, floor);
        compared += items.len();

        // Each lesson's closest so far, best first.
        let mut top: Vec<Vec<(f32, i64)>> = vec![Vec::new(); items.len()];
        for (i, (id, vector)) in items.iter().enumerate() {
            for (j, (other, other_vector)) in items.iter().enumerate().skip(i + 1) {
                let Some(similarity) = dot(vector, other_vector) else {
                    continue;
                };
                if f64::from(similarity) < floor {
                    continue;
                }
                keep(&mut top[i], similarity, *other, per_item);
                keep(&mut top[j], similarity, *id, per_item);
            }
        }
        for ((id, _), closest) in items.iter().zip(top) {
            for (similarity, other) in closest {
                kept.insert(((*id).min(other), (*id).max(other)), similarity);
            }
        }
    }

    let mut pairs: Vec<Pair> = kept
        .into_iter()
        .map(|((a, b), similarity)| Pair { a, b, similarity })
        .collect();
    pairs.sort_by(|x, y| {
        y.similarity
            .total_cmp(&x.similarity)
            .then(x.a.cmp(&y.a))
            .then(x.b.cmp(&y.b))
    });
    let pairs_truncated = pairs.len() > MAX_PAIRS;
    pairs.truncate(MAX_PAIRS);

    Pairs {
        basis: BASIS,
        per_item,
        thresholds,
        compared,
        items_truncated,
        pairs_truncated,
        pairs,
    }
}

/// Puts `(similarity, other)` into `top`, best first and lower id on a tie, holding `limit`.
fn keep(top: &mut Vec<(f32, i64)>, similarity: f32, other: i64, limit: usize) {
    let at =
        top.partition_point(|(held, id)| held.total_cmp(&similarity).then(other.cmp(id)).is_gt());
    if at < limit {
        top.insert(at, (similarity, other));
        top.truncate(limit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn lesson(pool: &SqlitePool, scope_kind: &str, status: &str) -> i64 {
        sqlx::query(
            "INSERT INTO knowledge
               (layer, scope_kind, scope_id, source, kind, title, body, status, created_at, folder_id)
             VALUES ('semantic', ?, 'alpha', 'owner', 'memory', 'title', 'body', ?,
                     '2026-08-19T00:00:00+00:00',
                     (SELECT id FROM brain_folders WHERE kind = 'inbox'))",
        )
        .bind(scope_kind)
        .bind(status)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn embedded(pool: &SqlitePool, model: &str, status: &str, vector: &[f32]) -> i64 {
        let id = lesson(pool, "project", status).await;
        store(pool, id, model, vector).await;
        id
    }

    async fn store(pool: &SqlitePool, id: i64, model: &str, vector: &[f32]) {
        let mut conn = pool.acquire().await.unwrap();
        crate::embed::store_in(&mut conn, id, model, vector)
            .await
            .unwrap();
    }

    fn ids(answer: &Related) -> Vec<i64> {
        answer.related.iter().map(|entry| entry.lesson.id).collect()
    }

    fn ends(answer: &Pairs) -> Vec<(i64, i64)> {
        answer.pairs.iter().map(|pair| (pair.a, pair.b)).collect()
    }

    #[tokio::test]
    async fn only_live_lessons_of_the_same_model_above_the_floor_are_related() {
        let pool = crate::testdb::fresh_pool().await;
        let source = embedded(&pool, "m", "active", &[1.0, 0.0]).await;
        let close = embedded(&pool, "m", "proposed", &[3.0, 1.0]).await;
        let closer = embedded(&pool, "m", "active", &[10.0, 1.0]).await;
        let _far = embedded(&pool, "m", "active", &[0.0, 1.0]).await;
        let _ended = embedded(&pool, "m", "archived", &[1.0, 0.0]).await;
        let _other_model = embedded(&pool, "n", "active", &[1.0, 0.0]).await;
        let observation = lesson(&pool, "observation", "observed").await;
        store(&pool, observation, "m", &[1.0, 0.0]).await;

        let found = related(&pool, source, 8).await.unwrap().unwrap();
        assert_eq!(found.basis, BASIS);
        assert_eq!(found.model.as_deref(), Some("m"));
        assert_eq!(found.threshold, Some(0.5));
        assert_eq!(ids(&found), vec![closer, close]);

        let first = related(&pool, source, 1).await.unwrap().unwrap();
        assert_eq!(ids(&first), vec![closer]);

        let all = pairs(&pool, 5).await.unwrap();
        assert_eq!(all.compared, 5);
        assert_eq!(all.thresholds.len(), 2);
        let mut found = ends(&all);
        found.sort_unstable();
        assert_eq!(
            found,
            vec![(source, close), (source, closer), (close, closer)]
        );
        assert!(!all.items_truncated && !all.pairs_truncated);

        assert!(related(&pool, observation, 8).await.unwrap().is_none());
        assert!(related(&pool, 9999, 8).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_lesson_without_a_vector_resembles_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        let bare = lesson(&pool, "project", "active").await;
        embedded(&pool, "m", "active", &[1.0, 0.0]).await;

        let found = related(&pool, bare, 8).await.unwrap().unwrap();
        assert_eq!((found.model, found.threshold), (None, None));
        assert!(found.related.is_empty());
    }

    #[test]
    fn each_lesson_keeps_only_its_closest_and_a_pair_is_listed_once() {
        let row = |id: i64, vector: &[f32]| {
            (
                id,
                "m".to_owned(),
                vector.len() as i64,
                crate::embed::encode(vector),
            )
        };
        // 1 and 2 are each other's closest, as are 3 and 4; every cross cosine is weaker.
        let rows = vec![
            row(4, &[0.6, 0.8]),
            row(3, &[0.65, 0.76]),
            row(2, &[0.99, 0.14]),
            row(1, &[1.0, 0.0]),
        ];

        let answer = rank_pairs(rows, 1);

        let mut found = ends(&answer);
        found.sort_unstable();
        assert_eq!(found, vec![(1, 2), (3, 4)]);
        assert!(answer.pairs[0].similarity >= answer.pairs[1].similarity);
    }

    #[test]
    fn keep_holds_the_best_and_breaks_a_tie_on_the_lower_id() {
        let mut top = Vec::new();
        for (similarity, other) in [(0.6, 9), (0.8, 7), (0.8, 3), (0.5, 1), (0.9, 5)] {
            keep(&mut top, similarity, other, 3);
        }
        assert_eq!(top, vec![(0.9, 5), (0.8, 3), (0.8, 7)]);
    }
}
