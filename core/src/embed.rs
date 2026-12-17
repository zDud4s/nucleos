//! Local (Ollama) embeddings of knowledge rows.
//!
//! Embeddings are always local: no text of a project goes to a hosted service for this. Nothing in
//! this module logs a title, a body, a query or a vector.

pub mod cluster;
pub mod model;

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};
use std::time::Duration;

use sqlx::{Row, SqliteConnection, SqlitePool};

/// The deadline a briefing gives an embedding: past it the briefing goes without similarity.
pub const EMBED_TIMEOUT: Duration = Duration::from_secs(2);

/// Texts per batched embed request in a backfill. Measured on qwen3-embedding:0.6b with ~350-char
/// texts: 20 per request was the fastest; 50 gave no further gain and a 0.7 MB response.
pub const EMBED_BATCH: usize = 20;

/// The client's own timeout, long enough for a cold model load on a write or a backfill.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(30);

#[async_trait::async_trait]
pub trait Embedder: Send + Sync {
    fn model(&self) -> &str;
    /// Embeds a document (a knowledge row, a note): the text goes to the model as it is.
    async fn embed(&self, text: &str) -> std::io::Result<Vec<f32>>;

    /// Embeds several documents at once, one vector per text in the same order. The default asks
    /// for each text in turn; a backend with a batch call overrides it. An error fails the whole
    /// call: the caller falls back to [`Embedder::embed`] to find the bad text.
    async fn embed_many(&self, texts: &[String]) -> std::io::Result<Vec<Vec<f32>>> {
        let mut vectors = Vec::with_capacity(texts.len());
        for text in texts {
            vectors.push(self.embed(text).await?);
        }
        Ok(vectors)
    }

    /// Embeds a free-text search query. Models trained with an instruction prefix get it here
    /// (see [`query_input`]); for every other model this is exactly [`Embedder::embed`].
    async fn embed_query(&self, text: &str) -> std::io::Result<Vec<f32>> {
        self.embed(&query_input(self.model(), text)).await
    }
}

/// The instruction `qwen3-embedding` expects in front of a query (documents stay raw).
const QWEN3_QUERY_INSTRUCTION: &str = "Instruct: Given a search query, retrieve relevant notes, decisions and emails that answer the query\nQuery: ";

fn is_qwen3(model: &str) -> bool {
    model.starts_with("qwen3-embedding")
}

/// The text sent to `model` for a query: prefixed for `qwen3-embedding*`, unchanged otherwise.
pub fn query_input(model: &str, query: &str) -> String {
    if is_qwen3(model) {
        format!("{QWEN3_QUERY_INSTRUCTION}{query}")
    } else {
        query.to_string()
    }
}

/// The similarity thresholds of one embedding model: cosines are not comparable across models, so
/// each use site takes the profile of the model its vectors were made with.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Thresholds {
    /// A new learning is the same as a stored one.
    pub sim_same: f32,
    /// A new learning resembles a stored one.
    pub sim_near: f32,
    /// Lessons cluster into a generalisation group (also the note floor).
    pub generalise_cluster: f32,
    /// Rows cluster into a theme.
    pub themes_cluster: f32,
    /// A note-to-note cosine counts as a relation.
    pub related_floor: f64,
}

impl Thresholds {
    /// The profile of `model`: the nomic-tuned values unless it is `qwen3-embedding*`, whose values
    /// come from a synthetic PT/EN calibration.
    pub fn for_model(model: &str) -> Self {
        if is_qwen3(model) {
            Self {
                sim_same: 0.86,
                sim_near: 0.80,
                generalise_cluster: 0.80,
                themes_cluster: 0.60,
                related_floor: 0.35,
            }
        } else {
            Self {
                sim_same: 0.92,
                sim_near: 0.80,
                generalise_cluster: 0.80,
                themes_cluster: 0.70,
                related_floor: 0.5,
            }
        }
    }
}

pub struct OllamaEmbedder {
    client: reqwest::Client,
    base_url: String,
    model: String,
}

impl OllamaEmbedder {
    pub fn new(base_url: String, model: String) -> Self {
        let client = reqwest::Client::builder()
            .timeout(CLIENT_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            base_url,
            model,
        }
    }
}

fn classify(error: reqwest::Error) -> std::io::Error {
    if error.is_timeout() {
        std::io::Error::new(std::io::ErrorKind::TimedOut, error)
    } else {
        std::io::Error::other(error)
    }
}

#[async_trait::async_trait]
impl Embedder for OllamaEmbedder {
    fn model(&self) -> &str {
        &self.model
    }

    async fn embed(&self, text: &str) -> std::io::Result<Vec<f32>> {
        let body = self.request(serde_json::json!(text)).await?;
        let first = body
            .get("embeddings")
            .and_then(|embeddings| embeddings.get(0))
            .ok_or_else(|| std::io::Error::other("Ollama response did not contain an embedding"))?;
        parse_vector(first)
    }

    async fn embed_many(&self, texts: &[String]) -> std::io::Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let body = self.request(serde_json::json!(texts)).await?;
        let embeddings = body
            .get("embeddings")
            .and_then(|embeddings| embeddings.as_array())
            .ok_or_else(|| std::io::Error::other("Ollama response did not contain embeddings"))?;
        if embeddings.len() != texts.len() {
            return Err(std::io::Error::other(format!(
                "Ollama returned {} embeddings for {} texts",
                embeddings.len(),
                texts.len()
            )));
        }
        embeddings.iter().map(parse_vector).collect()
    }
}

impl OllamaEmbedder {
    /// The one HTTP call to `/api/embed`: `input` is a string or an array of strings. Returns the
    /// parsed response body.
    async fn request(&self, input: serde_json::Value) -> std::io::Result<serde_json::Value> {
        crate::models::local_gate::run(async {
            let response = self
                .client
                .post(format!("{}/api/embed", self.base_url))
                .json(&serde_json::json!({"model": self.model, "input": input}))
                .send()
                .await
                .map_err(classify)?;
            let status = response.status();
            if !status.is_success() {
                let detail = response.text().await.unwrap_or_default();
                return Err(std::io::Error::other(format!(
                    "Ollama returned {status}: {}",
                    detail.trim()
                )));
            }
            response.json::<serde_json::Value>().await.map_err(classify)
        })
        .await
    }
}

fn parse_vector(value: &serde_json::Value) -> std::io::Result<Vec<f32>> {
    let numbers = value
        .as_array()
        .ok_or_else(|| std::io::Error::other("Ollama response did not contain an embedding"))?;
    numbers
        .iter()
        .map(|number| {
            number
                .as_f64()
                .map(|value| value as f32)
                .ok_or_else(|| std::io::Error::other("Ollama embedding held a non-number"))
        })
        .collect()
}

/// The text a knowledge row is embedded from.
pub fn text_of(title: &str, body: &str) -> String {
    format!("{title}\n{body}")
}

/// f32 little-endian, `vector.len() * 4` bytes.
pub fn encode(vector: &[f32]) -> Vec<u8> {
    vector
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

/// The inverse of [`encode`]; `None` unless the blob is exactly `dim * 4` bytes and `dim > 0`.
pub fn decode(blob: &[u8], dim: i64) -> Option<Vec<f32>> {
    if dim <= 0 || blob.len() as i64 != dim.checked_mul(4)? {
        return None;
    }
    Some(
        blob.chunks_exact(4)
            .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
            .collect(),
    )
}

/// Cosine similarity; `None` on empty input, a length mismatch, a zero norm or a non-finite value.
pub fn cosine(a: &[f32], b: &[f32]) -> Option<f32> {
    if a.is_empty() || a.len() != b.len() {
        return None;
    }
    let (mut dot, mut norm_a, mut norm_b) = (0.0_f64, 0.0_f64, 0.0_f64);
    for (x, y) in a.iter().zip(b) {
        let (x, y) = (f64::from(*x), f64::from(*y));
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    if norm_a == 0.0 || norm_b == 0.0 {
        return None;
    }
    let result = dot / (norm_a.sqrt() * norm_b.sqrt());
    result.is_finite().then_some(result as f32)
}

pub async fn store_in(
    conn: &mut SqliteConnection,
    knowledge_id: i64,
    model: &str,
    vector: &[f32],
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO knowledge_embeddings (knowledge_id, model, dim, vector, created_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(knowledge_id) DO UPDATE SET
           model = excluded.model,
           dim = excluded.dim,
           vector = excluded.vector,
           created_at = excluded.created_at",
    )
    .bind(knowledge_id)
    .bind(model)
    .bind(vector.len() as i64)
    .bind(encode(vector))
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(conn)
    .await?;
    Ok(())
}

/// The stored vectors of `ids` embedded by `model`; undecodable blobs are skipped.
pub async fn vectors_for(
    pool: &SqlitePool,
    ids: &[i64],
    model: &str,
) -> sqlx::Result<HashMap<i64, Vec<f32>>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = vec!["?"; ids.len()].join(", ");
    // SAFETY: only literal `?` placeholders are interpolated, as in `brief::fts_ranks`.
    let sql = sqlx::AssertSqlSafe(format!(
        "SELECT knowledge_id, dim, vector FROM knowledge_embeddings
          WHERE model = ? AND knowledge_id IN ({placeholders})"
    ));
    let mut query = sqlx::query(sql).bind(model);
    for id in ids {
        query = query.bind(id);
    }
    let rows = query.fetch_all(pool).await?;
    let mut out = HashMap::new();
    for row in rows {
        let id: i64 = row.get("knowledge_id");
        let dim: i64 = row.get("dim");
        let blob: Vec<u8> = row.get("vector");
        if let Some(vector) = decode(&blob, dim) {
            out.insert(id, vector);
        }
    }
    Ok(out)
}

/// The live row of `project_id` closest to `vector` among those embedded by `model`, with its
/// cosine. A tie goes to the lowest id.
pub async fn nearest_in(
    conn: &mut SqliteConnection,
    project_id: &str,
    model: &str,
    vector: &[f32],
) -> sqlx::Result<Option<(i64, f32)>> {
    let rows = sqlx::query(
        "SELECT e.knowledge_id, e.dim, e.vector
           FROM knowledge_embeddings e
           JOIN knowledge k ON k.id = e.knowledge_id
          WHERE k.scope_kind = 'project' AND k.scope_id = ?
            AND k.status IN ('active', 'proposed')
            AND e.model = ?
          ORDER BY e.knowledge_id",
    )
    .bind(project_id)
    .bind(model)
    .fetch_all(conn)
    .await?;
    let mut best: Option<(i64, f32)> = None;
    for row in rows {
        let id: i64 = row.get("knowledge_id");
        let dim: i64 = row.get("dim");
        let blob: Vec<u8> = row.get("vector");
        let Some(stored) = decode(&blob, dim) else {
            continue;
        };
        let Some(similarity) = cosine(vector, &stored) else {
            continue;
        };
        if best.is_none_or(|(_, top)| similarity > top) {
            best = Some((id, similarity));
        }
    }
    Ok(best)
}

/// The row of one scope closest to `vector` among those embedded by `model`, whose status is one
/// of `statuses`, skipping `exclude_ids` (a group's own members are evidence, not duplicates).
/// A tie goes to the lowest id. An empty `statuses` matches nothing.
pub async fn nearest_in_scope(
    conn: &mut SqliteConnection,
    scope_kind: &str,
    scope_id: Option<&str>,
    statuses: &[&str],
    model: &str,
    vector: &[f32],
    exclude_ids: &[i64],
) -> sqlx::Result<Option<(i64, f32)>> {
    if statuses.is_empty() {
        return Ok(None);
    }
    // The placeholders are the only text built here; every value is bound.
    let marks = vec!["?"; statuses.len()].join(", ");
    let sql = format!(
        "SELECT e.knowledge_id, e.dim, e.vector
           FROM knowledge_embeddings e
           JOIN knowledge k ON k.id = e.knowledge_id
          WHERE k.scope_kind = ? AND k.scope_id IS ?
            AND k.status IN ({marks})
            AND e.model = ?
          ORDER BY e.knowledge_id"
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(scope_kind)
        .bind(scope_id);
    for status in statuses {
        query = query.bind(*status);
    }
    let rows = query.bind(model).fetch_all(conn).await?;
    let mut best: Option<(i64, f32)> = None;
    for row in rows {
        let id: i64 = row.get("knowledge_id");
        if exclude_ids.contains(&id) {
            continue;
        }
        let dim: i64 = row.get("dim");
        let blob: Vec<u8> = row.get("vector");
        let Some(stored) = decode(&blob, dim) else {
            continue;
        };
        let Some(similarity) = cosine(vector, &stored) else {
            continue;
        };
        if best.is_none_or(|(_, top)| similarity > top) {
            best = Some((id, similarity));
        }
    }
    Ok(best)
}

/// Consecutive embed errors after which a backfill pass takes the embedder for down and stops.
const DOWN_AFTER: usize = 3;

/// Embeds up to `limit` live (active, proposed or observed) rows that lack a vector from this embedder's model, oldest first,
/// and returns how many it embedded.
///
/// One error does not end the pass: the row is passed over and the next one tried. An error is
/// the ROW's fault once another row embeds after it, and that row is then marked in
/// `knowledge_embed_failures` and skipped until its text or the model changes — oldest first, a row
/// that always fails would otherwise keep every row behind it from being reached. `DOWN_AFTER`
/// errors in a row end the pass instead, without blaming any of those rows: that is Ollama down.
pub async fn backfill(
    pool: &SqlitePool,
    embedder: &dyn Embedder,
    limit: i64,
) -> sqlx::Result<usize> {
    let rows = sqlx::query(
        "SELECT k.id, k.title, k.body
           FROM knowledge k
           LEFT JOIN knowledge_embeddings e ON e.knowledge_id = k.id
           LEFT JOIN knowledge_embed_failures f ON f.knowledge_id = k.id AND f.model = ?
          WHERE k.status IN ('active', 'proposed', 'observed')
            AND (e.knowledge_id IS NULL OR e.model <> ?)
            AND f.knowledge_id IS NULL
          ORDER BY k.id
          LIMIT ?",
    )
    .bind(embedder.model())
    .bind(embedder.model())
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let mut done = 0;
    let mut failing: Vec<i64> = Vec::new();
    let items: Vec<(i64, String)> = rows
        .iter()
        .map(|row| {
            let title: String = row.get("title");
            let body: String = row.get("body");
            (row.get("id"), text_of(&title, &body))
        })
        .collect();
    'pass: for chunk in items.chunks(EMBED_BATCH) {
        // One batched request per chunk; if it fails, the rows go one by one so the bad one is
        // found and the rest still embed.
        let texts: Vec<String> = chunk.iter().map(|(_, text)| text.clone()).collect();
        let mut batched = match embedder.embed_many(&texts).await {
            Ok(vectors) => Some(vectors.into_iter()),
            // An interactive call took the model: end the pass, no fallback and no blame.
            Err(error) if crate::models::local_gate::is_preempted(&error) => break 'pass,
            Err(_) => None,
        };
        for (id, text) in chunk {
            let id = *id;
            let vector = match batched.as_mut().and_then(Iterator::next) {
                Some(vector) => Ok(vector),
                None => embedder.embed(text).await,
            };
            let vector = match vector {
                Ok(vector) => vector,
                Err(error) if crate::models::local_gate::is_preempted(&error) => break 'pass,
                Err(_) => {
                    failing.push(id);
                    if failing.len() >= DOWN_AFTER {
                        break 'pass;
                    }
                    continue;
                }
            };
            let mut conn = pool.acquire().await?;
            for failed in failing.drain(..) {
                sqlx::query(
                    "INSERT INTO knowledge_embed_failures (knowledge_id, model, failed_at)
                     VALUES (?, ?, ?)
                     ON CONFLICT(knowledge_id) DO UPDATE SET
                       model = excluded.model,
                       failed_at = excluded.failed_at",
                )
                .bind(failed)
                .bind(embedder.model())
                .bind(chrono::Utc::now().to_rfc3339())
                .execute(&mut *conn)
                .await?;
            }
            store_in(&mut conn, id, embedder.model(), &vector).await?;
            done += 1;
        }
    }
    Ok(done)
}

static EMBEDDER: RwLock<Option<Arc<dyn Embedder>>> = RwLock::new(None);

/// Installs the process-wide embedder, replacing an earlier one: the daemon at start, and the
/// settings door when the owner picks another model. Never from a test that shares the process.
///
/// Swapping the model needs nothing else. Every reader asks `installed()` per use and filters
/// vectors by `model()` (`vectors_for`, `nearest_in`), so rows embedded by the old model are simply
/// not compared; `backfill` selects rows whose vector is missing or from another model, so the
/// worker re-embeds them under the new one once it is nudged.
pub fn install(embedder: Arc<dyn Embedder>) {
    *EMBEDDER.write().unwrap_or_else(|e| e.into_inner()) = Some(embedder);
}

pub fn installed() -> Option<Arc<dyn Embedder>> {
    EMBEDDER.read().unwrap_or_else(|e| e.into_inner()).clone()
}

static WAKE: LazyLock<tokio::sync::Notify> = LazyLock::new(tokio::sync::Notify::new);

/// Wakes the backfill worker.
pub fn nudge() {
    WAKE.notify_one();
}

pub async fn nudged() {
    WAKE.notified().await;
}

#[cfg(test)]
pub use fake::FakeEmbedder;

#[cfg(test)]
pub mod fake {
    use std::sync::Mutex;
    use std::time::Duration;

    use super::Embedder;

    /// A scripted embedder for tests: the first `vectors` entry whose key the text STARTS WITH
    /// wins, else `default`, else an error.
    pub struct FakeEmbedder {
        pub model: String,
        pub vectors: Vec<(String, Vec<f32>)>,
        pub default: Option<Vec<f32>>,
        pub fail: bool,
        pub delay: Option<Duration>,
        pub calls: Mutex<Vec<String>>,
    }

    impl FakeEmbedder {
        pub fn new(
            model: &str,
            vectors: Vec<(String, Vec<f32>)>,
            default: Option<Vec<f32>>,
        ) -> Self {
            Self {
                model: model.to_string(),
                vectors,
                default,
                fail: false,
                delay: None,
                calls: Mutex::default(),
            }
        }

        pub fn failing() -> Self {
            Self {
                fail: true,
                ..Self::new("fake", Vec::new(), None)
            }
        }

        pub fn slow(delay: Duration) -> Self {
            Self {
                delay: Some(delay),
                ..Self::new("fake", Vec::new(), Some(vec![1.0, 0.0]))
            }
        }
    }

    #[async_trait::async_trait]
    impl Embedder for FakeEmbedder {
        fn model(&self) -> &str {
            &self.model
        }

        async fn embed(&self, text: &str) -> std::io::Result<Vec<f32>> {
            self.calls.lock().unwrap().push(text.to_string());
            if let Some(delay) = self.delay {
                tokio::time::sleep(delay).await;
            }
            if self.fail {
                return Err(std::io::Error::other("fake embedder failure"));
            }
            self.vectors
                .iter()
                .find(|(key, _)| text.starts_with(key.as_str()))
                .map(|(_, vector)| vector.clone())
                .or_else(|| self.default.clone())
                .ok_or_else(|| std::io::Error::other("fake embedder has no vector"))
        }

        /// Like a real batch call: one text it cannot answer fails the whole batch, and a failed
        /// batch is a single request, so it records no per-text call.
        async fn embed_many(&self, texts: &[String]) -> std::io::Result<Vec<Vec<f32>>> {
            let answers = |text: &str| {
                self.vectors
                    .iter()
                    .any(|(key, _)| text.starts_with(key.as_str()))
                    || self.default.is_some()
            };
            if self.fail || !texts.iter().all(|text| answers(text)) {
                return Err(std::io::Error::other("fake embedder batch failure"));
            }
            let mut vectors = Vec::with_capacity(texts.len());
            for text in texts {
                vectors.push(self.embed(text).await?);
            }
            Ok(vectors)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use sqlx::SqlitePool;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    use super::{
        Embedder, OllamaEmbedder, Thresholds, backfill, cosine, decode, encode, nearest_in,
        nearest_in_scope, store_in,
    };

    async fn test_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(":memory:")
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();
        pool
    }

    async fn seed(pool: &SqlitePool, scope_id: &str, status: &str, title: &str) -> i64 {
        sqlx::query(
            "INSERT INTO knowledge
               (layer, scope_kind, scope_id, source, kind, title, body, status, created_at, folder_id)
             VALUES ('semantic', 'project', ?, 'owner', 'memory', ?, 'body', ?,
                     '2026-08-19T00:00:00+00:00',
                     (SELECT id FROM brain_folders WHERE kind = 'inbox'))",
        )
        .bind(scope_id)
        .bind(title)
        .bind(status)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn store(pool: &SqlitePool, id: i64, model: &str, vector: &[f32]) {
        let mut conn = pool.acquire().await.unwrap();
        store_in(&mut conn, id, model, vector).await.unwrap();
    }

    async fn stored_model(pool: &SqlitePool, id: i64) -> Option<String> {
        sqlx::query_scalar("SELECT model FROM knowledge_embeddings WHERE knowledge_id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await
            .unwrap()
    }

    async fn seed_in(
        pool: &SqlitePool,
        scope_kind: &str,
        scope_id: Option<&str>,
        status: &str,
        title: &str,
    ) -> i64 {
        sqlx::query(
            "INSERT INTO knowledge
               (layer, scope_kind, scope_id, source, kind, title, body, status, created_at, folder_id)
             VALUES ('semantic', ?, ?, 'owner', 'memory', ?, 'body', ?,
                     '2026-08-19T00:00:00+00:00',
                     (SELECT id FROM brain_folders WHERE kind = 'inbox'))",
        )
        .bind(scope_kind)
        .bind(scope_id)
        .bind(title)
        .bind(status)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    #[tokio::test]
    async fn nearest_in_scope_skips_excluded_ids_and_other_scopes_and_statuses() {
        let pool = test_pool().await;
        let query = [1.0_f32, 0.0];
        let member = seed_in(&pool, "machine", None, "active", "member").await;
        let other = seed_in(&pool, "machine", None, "active", "second best").await;
        let rejected = seed_in(&pool, "machine", None, "rejected", "rejected").await;
        let elsewhere = seed_in(&pool, "project", Some("alpha"), "active", "other scope").await;
        for (id, v) in [
            (member, [1.0, 0.0]),
            (other, [2.0, 1.0]),
            (rejected, [1.0, 0.0]),
            (elsewhere, [1.0, 0.0]),
        ] {
            store(&pool, id, "m", &v).await;
        }
        let mut conn = pool.acquire().await.unwrap();
        let live = ["active", "proposed"];
        let top = nearest_in_scope(&mut conn, "machine", None, &live, "m", &query, &[])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(top.0, member);
        let next = nearest_in_scope(&mut conn, "machine", None, &live, "m", &query, &[member])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            next.0, other,
            "the group's own member is evidence, not a duplicate"
        );
        let dead = nearest_in_scope(&mut conn, "machine", None, &["rejected"], "m", &query, &[])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(dead.0, rejected);
        assert_eq!(
            nearest_in_scope(&mut conn, "machine", None, &[], "m", &query, &[])
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            nearest_in_scope(
                &mut conn,
                "project",
                Some("alpha"),
                &live,
                "m",
                &query,
                &[elsewhere]
            )
            .await
            .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn backfill_embeds_observed_rows_but_not_archived_ones() {
        let pool = test_pool().await;
        let observed = seed(&pool, "alpha", "observed", "an observation").await;
        let archived = seed(&pool, "alpha", "archived", "archived").await;
        let embedder = Constant {
            model: "m".to_string(),
            calls: Mutex::default(),
        };
        assert_eq!(backfill(&pool, &embedder, 10).await.unwrap(), 1);
        assert_eq!(stored_model(&pool, observed).await.as_deref(), Some("m"));
        assert_eq!(stored_model(&pool, archived).await, None);
    }

    /// An embedder that answers the same vector for every text and records what it was asked.
    struct Constant {
        model: String,
        calls: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl Embedder for Constant {
        fn model(&self) -> &str {
            &self.model
        }

        async fn embed(&self, text: &str) -> std::io::Result<Vec<f32>> {
            self.calls.lock().unwrap().push(text.to_string());
            Ok(vec![1.0, 0.0])
        }
    }

    #[test]
    fn a_vector_survives_the_blob_round_trip() {
        let vector = vec![0.25_f32, -1.5, 0.0, 3.125];

        let blob = encode(&vector);

        assert_eq!(blob.len(), vector.len() * 4);
        assert_eq!(&blob[..4], &0.25_f32.to_le_bytes());
        assert_eq!(decode(&blob, vector.len() as i64), Some(vector));
    }

    #[test]
    fn a_blob_whose_length_disagrees_with_dim_is_refused() {
        let blob = encode(&[1.0, 2.0, 3.0]);

        assert_eq!(decode(&blob, 2), None);
        assert_eq!(decode(&blob, 4), None);
        assert_eq!(decode(&blob[..11], 3), None);
        assert_eq!(decode(&[], 0), None);
        assert_eq!(decode(&blob, 0), None);
        assert_eq!(decode(&blob, -3), None);
    }

    #[test]
    fn cosine_answers_the_table() {
        let close = |got: Option<f32>, want: f32| {
            let got = got.expect("a defined cosine");
            assert!((got - want).abs() < 1e-6, "got {got}, want {want}");
        };

        close(cosine(&[1.0, 2.0], &[2.0, 4.0]), 1.0);
        close(cosine(&[1.0, 0.0], &[0.0, 1.0]), 0.0);
        close(cosine(&[1.0, 2.0], &[-1.0, -2.0]), -1.0);

        assert_eq!(cosine(&[1.0, 2.0], &[1.0, 2.0, 3.0]), None);
        assert_eq!(cosine(&[0.0, 0.0], &[1.0, 2.0]), None);
        assert_eq!(cosine(&[1.0, 2.0], &[0.0, 0.0]), None);
        assert_eq!(cosine(&[], &[]), None);
        assert_eq!(cosine(&[f32::NAN, 1.0], &[1.0, 1.0]), None);
        assert_eq!(cosine(&[f32::INFINITY, 1.0], &[1.0, 1.0]), None);
    }

    #[tokio::test]
    async fn the_ollama_embedder_posts_model_and_input_to_api_embed() {
        let seen: Arc<Mutex<Vec<(String, serde_json::Value)>>> = Arc::default();
        let recorder = seen.clone();
        let app = axum::Router::new().fallback(axum::routing::post(
            move |uri: axum::http::Uri, axum::Json(body): axum::Json<serde_json::Value>| {
                let recorder = recorder.clone();
                async move {
                    recorder
                        .lock()
                        .unwrap()
                        .push((uri.path().to_string(), body));
                    axum::Json(serde_json::json!({"embeddings": [[0.1, 0.2]]}))
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let embedder = OllamaEmbedder::new(format!("http://{address}"), "tiny-embed".to_string());
        let vector = embedder.embed("a title\na body").await.unwrap();

        assert_eq!(embedder.model(), "tiny-embed");
        assert_eq!(vector, vec![0.1_f32, 0.2_f32]);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "/api/embed");
        assert_eq!(
            seen[0].1,
            serde_json::json!({"model": "tiny-embed", "input": "a title\na body"})
        );
    }

    /// A server that records every body and answers `answer(input)` embeddings.
    async fn recording_server(
        answer: fn(&serde_json::Value) -> serde_json::Value,
    ) -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
        let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
        let recorder = seen.clone();
        let app = axum::Router::new().fallback(axum::routing::post(
            move |axum::Json(body): axum::Json<serde_json::Value>| {
                let recorder = recorder.clone();
                async move {
                    let reply = answer(&body["input"]);
                    recorder.lock().unwrap().push(body);
                    axum::Json(reply)
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}"), seen)
    }

    #[tokio::test]
    async fn a_batch_posts_the_inputs_as_an_array_in_order() {
        // Answers one vector per input, [index, 0], so the order of the reply is checkable.
        let (url, seen) = recording_server(|input| {
            let count = input.as_array().map_or(1, Vec::len);
            serde_json::json!({"embeddings": (0..count).map(|i| vec![i as f64, 0.0]).collect::<Vec<_>>()})
        })
        .await;
        let embedder = OllamaEmbedder::new(url, "tiny-embed".to_string());
        let texts = vec!["one".to_string(), "two".to_string(), "three".to_string()];

        let vectors = embedder.embed_many(&texts).await.unwrap();

        assert_eq!(
            vectors,
            vec![vec![0.0, 0.0], vec![1.0, 0.0], vec![2.0, 0.0]]
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0],
            serde_json::json!({"model": "tiny-embed", "input": ["one", "two", "three"]})
        );
    }

    #[tokio::test]
    async fn a_batch_answer_with_the_wrong_count_is_an_error() {
        let (url, _seen) =
            recording_server(|_| serde_json::json!({"embeddings": [[0.1, 0.2]]})).await;
        let embedder = OllamaEmbedder::new(url, "tiny-embed".to_string());
        let texts = vec!["one".to_string(), "two".to_string()];

        assert!(embedder.embed_many(&texts).await.is_err());
    }

    #[tokio::test]
    async fn the_default_embed_many_embeds_each_text_in_order() {
        let embedder = Constant {
            model: "m".to_string(),
            calls: Mutex::default(),
        };
        let texts = vec!["a".to_string(), "b".to_string()];

        let vectors = embedder.embed_many(&texts).await.unwrap();

        assert_eq!(vectors, vec![vec![1.0, 0.0], vec![1.0, 0.0]]);
        assert_eq!(*embedder.calls.lock().unwrap(), vec!["a", "b"]);
    }

    /// What `embed_query` and `embed` send to `/api/embed` for `model`, as the `input` strings.
    async fn posted_inputs(model: &str) -> (String, String) {
        let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
        let recorder = seen.clone();
        let app = axum::Router::new().fallback(axum::routing::post(
            move |axum::Json(body): axum::Json<serde_json::Value>| {
                let recorder = recorder.clone();
                async move {
                    recorder.lock().unwrap().push(body);
                    axum::Json(serde_json::json!({"embeddings": [[0.1, 0.2]]}))
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let embedder = OllamaEmbedder::new(format!("http://{address}"), model.to_string());
        embedder.embed_query("find the plan").await.unwrap();
        embedder.embed("find the plan").await.unwrap();
        let seen = seen.lock().unwrap();
        let input = |i: usize| seen[i]["input"].as_str().unwrap().to_string();
        (input(0), input(1))
    }

    #[tokio::test]
    async fn a_qwen3_query_carries_the_instruction_and_a_document_does_not() {
        let (query, document) = posted_inputs("qwen3-embedding:0.6b").await;

        assert_eq!(
            query,
            "Instruct: Given a search query, retrieve relevant notes, decisions and emails that answer the query\nQuery: find the plan"
        );
        assert_eq!(document, "find the plan");
    }

    #[tokio::test]
    async fn a_query_to_any_other_model_is_byte_identical_to_a_document() {
        for model in ["nomic-embed-text", "bge-m3"] {
            let (query, document) = posted_inputs(model).await;
            assert_eq!(query, "find the plan");
            assert_eq!(document, "find the plan");
        }
    }

    #[test]
    fn thresholds_follow_the_model_family() {
        let nomic = Thresholds::for_model("nomic-embed-text");
        assert_eq!(nomic, Thresholds::for_model("bge-m3"));
        assert_eq!(
            (
                nomic.sim_same,
                nomic.sim_near,
                nomic.generalise_cluster,
                nomic.themes_cluster,
                nomic.related_floor
            ),
            (0.92, 0.80, 0.80, 0.70, 0.5)
        );
        let qwen = Thresholds::for_model("qwen3-embedding:0.6b");
        assert_eq!(qwen, Thresholds::for_model("qwen3-embedding"));
        assert_eq!(
            (
                qwen.sim_same,
                qwen.sim_near,
                qwen.generalise_cluster,
                qwen.themes_cluster,
                qwen.related_floor
            ),
            (0.86, 0.80, 0.80, 0.60, 0.35)
        );
    }

    #[tokio::test]
    async fn backfill_embeds_only_live_rows_lacking_this_models_vector_up_to_the_limit() {
        let pool = test_pool().await;
        let rejected = seed(&pool, "alpha", "rejected", "rejected").await;
        let current = seed(&pool, "alpha", "active", "already embedded").await;
        let stale = seed(&pool, "alpha", "proposed", "embedded by another model").await;
        let first_missing = seed(&pool, "alpha", "active", "missing one").await;
        let second_missing = seed(&pool, "beta", "proposed", "missing two").await;
        let third_missing = seed(&pool, "alpha", "active", "missing three").await;
        store(&pool, current, "m", &[0.0, 1.0]).await;
        store(&pool, stale, "old-model", &[0.0, 1.0]).await;
        let embedder = Constant {
            model: "m".to_string(),
            calls: Mutex::default(),
        };

        let done = backfill(&pool, &embedder, 3).await.unwrap();

        // Oldest id first: the stale row, then two missing ones; the third waits for the next pass.
        assert_eq!(done, 3);
        assert_eq!(stored_model(&pool, stale).await.as_deref(), Some("m"));
        assert_eq!(
            stored_model(&pool, first_missing).await.as_deref(),
            Some("m")
        );
        assert_eq!(
            stored_model(&pool, second_missing).await.as_deref(),
            Some("m")
        );
        assert_eq!(stored_model(&pool, third_missing).await, None);
        assert_eq!(stored_model(&pool, rejected).await, None);
        assert_eq!(embedder.calls.lock().unwrap().len(), 3);

        let rest = backfill(&pool, &embedder, 10).await.unwrap();

        assert_eq!(rest, 1);
        assert_eq!(
            stored_model(&pool, third_missing).await.as_deref(),
            Some("m")
        );
        assert_eq!(stored_model(&pool, rejected).await, None);
        assert_eq!(backfill(&pool, &embedder, 10).await.unwrap(), 0);
    }

    /// Fails every text containing "poison", or every text at all once `down` is set.
    struct Picky {
        down: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl Embedder for Picky {
        fn model(&self) -> &str {
            "m"
        }

        async fn embed(&self, text: &str) -> std::io::Result<Vec<f32>> {
            if self.down.load(std::sync::atomic::Ordering::SeqCst) || text.contains("poison") {
                return Err(std::io::Error::other("no"));
            }
            Ok(vec![1.0, 0.0])
        }
    }

    #[tokio::test]
    async fn a_row_that_always_fails_stops_holding_the_head_of_the_queue() {
        let pool = test_pool().await;
        let poison = seed(&pool, "alpha", "active", "poison").await;
        let behind = seed(&pool, "alpha", "active", "fine").await;
        let embedder = Picky { down: false.into() };

        assert_eq!(backfill(&pool, &embedder, 1).await.unwrap(), 0);
        assert_eq!(backfill(&pool, &embedder, 2).await.unwrap(), 1);
        assert_eq!(stored_model(&pool, behind).await.as_deref(), Some("m"));

        // Marked now, so a pass of one reaches past it rather than trying it again.
        let next = seed(&pool, "alpha", "active", "also fine").await;
        assert_eq!(backfill(&pool, &embedder, 1).await.unwrap(), 1);
        assert_eq!(stored_model(&pool, next).await.as_deref(), Some("m"));

        // New text is tried again.
        sqlx::query("UPDATE knowledge SET title = 'cured' WHERE id = ?")
            .bind(poison)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(backfill(&pool, &embedder, 5).await.unwrap(), 1);
        assert_eq!(stored_model(&pool, poison).await.as_deref(), Some("m"));
    }

    /// Fails a batch holding "poison" and a single "poison" text; records the batches it saw.
    struct Batchy {
        batches: Mutex<Vec<Vec<String>>>,
        singles: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl Embedder for Batchy {
        fn model(&self) -> &str {
            "m"
        }

        async fn embed(&self, text: &str) -> std::io::Result<Vec<f32>> {
            self.singles.lock().unwrap().push(text.to_string());
            if text.contains("poison") {
                return Err(std::io::Error::other("no"));
            }
            Ok(vec![1.0, 0.0])
        }

        async fn embed_many(&self, texts: &[String]) -> std::io::Result<Vec<Vec<f32>>> {
            self.batches.lock().unwrap().push(texts.to_vec());
            if texts.iter().any(|text| text.contains("poison")) {
                return Err(std::io::Error::other("no"));
            }
            Ok(texts.iter().map(|_| vec![1.0, 0.0]).collect())
        }
    }

    /// An embedder whose every call is preempted by an interactive call.
    struct Preempted {
        singles: Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl Embedder for Preempted {
        fn model(&self) -> &str {
            "m"
        }

        async fn embed(&self, _text: &str) -> std::io::Result<Vec<f32>> {
            *self.singles.lock().unwrap() += 1;
            Err(crate::models::local_gate::preempted_error())
        }

        async fn embed_many(&self, _texts: &[String]) -> std::io::Result<Vec<Vec<f32>>> {
            Err(crate::models::local_gate::preempted_error())
        }
    }

    #[tokio::test]
    async fn a_preempted_batch_ends_the_pass_without_singles_or_failure_records() {
        let pool = test_pool().await;
        seed(&pool, "alpha", "active", "one").await;
        seed(&pool, "alpha", "active", "two").await;
        let embedder = Preempted {
            singles: Mutex::default(),
        };

        assert_eq!(backfill(&pool, &embedder, 10).await.unwrap(), 0);

        assert_eq!(*embedder.singles.lock().unwrap(), 0);
        let failures: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM knowledge_embed_failures")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(failures, 0);
    }

    #[tokio::test]
    async fn a_good_batch_is_one_request_and_a_bad_one_falls_back_to_singles() {
        let pool = test_pool().await;
        let first = seed(&pool, "alpha", "active", "fine one").await;
        let poison = seed(&pool, "alpha", "active", "poison").await;
        let last = seed(&pool, "alpha", "active", "fine two").await;
        let embedder = Batchy {
            batches: Mutex::default(),
            singles: Mutex::default(),
        };

        assert_eq!(backfill(&pool, &embedder, 10).await.unwrap(), 2);

        // One batch request with all three rows in id order, then one single per row.
        let batches = embedder.batches.lock().unwrap().clone();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 3);
        assert_eq!(embedder.singles.lock().unwrap().len(), 3);
        assert_eq!(stored_model(&pool, first).await.as_deref(), Some("m"));
        assert_eq!(stored_model(&pool, last).await.as_deref(), Some("m"));
        assert_eq!(stored_model(&pool, poison).await, None);
        let marked: Vec<i64> =
            sqlx::query_scalar("SELECT knowledge_id FROM knowledge_embed_failures")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(marked, vec![poison]);
    }

    #[tokio::test]
    async fn a_clean_batch_makes_no_single_requests() {
        let pool = test_pool().await;
        for title in ["a", "b", "c"] {
            seed(&pool, "alpha", "active", title).await;
        }
        let embedder = Batchy {
            batches: Mutex::default(),
            singles: Mutex::default(),
        };

        assert_eq!(backfill(&pool, &embedder, 10).await.unwrap(), 3);

        assert_eq!(embedder.batches.lock().unwrap().len(), 1);
        assert!(embedder.singles.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_embedder_that_is_down_blames_no_row() {
        let pool = test_pool().await;
        for title in ["a", "b", "c", "d"] {
            seed(&pool, "alpha", "active", title).await;
        }
        let embedder = Picky { down: true.into() };

        assert_eq!(backfill(&pool, &embedder, 10).await.unwrap(), 0);

        let marked: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM knowledge_embed_failures")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(marked, 0);
        embedder
            .down
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(backfill(&pool, &embedder, 10).await.unwrap(), 4);
    }

    #[tokio::test]
    async fn rewriting_a_rows_text_drops_its_vector_and_keeps_others() {
        let pool = test_pool().await;
        let rewritten = seed(&pool, "alpha", "active", "old title").await;
        let touched = seed(&pool, "alpha", "active", "same title").await;
        store(&pool, rewritten, "m", &[1.0, 0.0]).await;
        store(&pool, touched, "m", &[1.0, 0.0]).await;

        sqlx::query("UPDATE knowledge SET title = 'new title' WHERE id = ?")
            .bind(rewritten)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE knowledge SET title = title, last_confirmed_at = 'x' WHERE id = ?")
            .bind(touched)
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(stored_model(&pool, rewritten).await, None);
        assert_eq!(stored_model(&pool, touched).await.as_deref(), Some("m"));
    }

    #[tokio::test]
    async fn nearest_looks_only_at_live_rows_of_the_same_project_and_model() {
        let pool = test_pool().await;
        let query = [1.0_f32, 0.0];
        // Perfect matches that must NOT count: another project, another model, a dead status.
        let other_project = seed(&pool, "beta", "active", "other project").await;
        let other_model = seed(&pool, "alpha", "active", "other model").await;
        let dead = seed(&pool, "alpha", "rejected", "rejected").await;
        store(&pool, other_project, "m", &[1.0, 0.0]).await;
        store(&pool, other_model, "old-model", &[1.0, 0.0]).await;
        store(&pool, dead, "m", &[1.0, 0.0]).await;
        let far = seed(&pool, "alpha", "active", "far").await;
        let near = seed(&pool, "alpha", "proposed", "near").await;
        let tied = seed(&pool, "alpha", "active", "tied with near").await;
        store(&pool, far, "m", &[0.0, 1.0]).await;
        store(&pool, near, "m", &[2.0, 1.0]).await;
        store(&pool, tied, "m", &[2.0, 1.0]).await;

        let mut conn = pool.acquire().await.unwrap();
        let (id, similarity) = nearest_in(&mut conn, "alpha", "m", &query)
            .await
            .unwrap()
            .expect("a live neighbour");

        // The lowest id wins a tie, and only the same project, model and live status are looked at.
        assert_eq!(id, near);
        assert!((similarity - 2.0 / 5.0_f32.sqrt()).abs() < 1e-5);
        assert_eq!(
            nearest_in(&mut conn, "gamma", "m", &query).await.unwrap(),
            None
        );
        assert_eq!(
            nearest_in(&mut conn, "alpha", "unknown-model", &query)
                .await
                .unwrap(),
            None
        );
    }
}
