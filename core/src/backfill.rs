//! The background data backfills: the one place a data fill of existing rows runs.
//!
//! Rule: migrations carry DDL only. A migration that rewrites a big table (`UPDATE runs ...`) holds
//! the write lock and delays startup, so a fill goes through here instead: it is registered with
//! [`register`], and a background task ([`run_registered`], spawned by `main` after
//! `storage::open`) calls its batch function again and again, each call doing a bounded amount of
//! work, yielding between calls, until a call reports nothing left. Then a done marker row lands in
//! the `backfills` table (migration 0375) and the backfill never runs again.
//!
//! A batch function must be idempotent and resumable by itself: it selects the rows still to do
//! (`WHERE new_col IS NULL LIMIT n`), handles them, and returns how many it handled. A crash between
//! batches loses nothing, the next start asks again. Backfills run one after another, and a batch
//! never overlaps the next one of its own backfill.

use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::Duration;

use sqlx::SqlitePool;

use crate::storage::{is_busy, retry_busy};

/// What a batch function returns: how many rows it handled, or the database error. `Ok(0)` means
/// the backfill is complete.
pub type BatchResult = Result<u64, sqlx::Error>;

type BatchFuture = Pin<Box<dyn Future<Output = BatchResult> + Send>>;
type BatchFn = Box<dyn Fn(SqlitePool) -> BatchFuture + Send + Sync>;

/// How the runner paces itself.
#[derive(Clone, Copy, Debug)]
pub struct Pacing {
    /// Pause between two batches, so a foreground writer gets the lock.
    pub yield_for: Duration,
    /// Tries of one batch while the database is busy.
    pub busy_attempts: u32,
    /// Pause between those tries.
    pub busy_pause: Duration,
}

impl Default for Pacing {
    fn default() -> Self {
        Self {
            yield_for: Duration::from_millis(250),
            busy_attempts: 5,
            busy_pause: Duration::from_secs(1),
        }
    }
}

/// How a backfill ended in one [`Backfills::run_all`] pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// It was already marked done; nothing ran.
    AlreadyDone,
    /// It ran to the end now and its marker was written.
    Completed { batches: u64, rows: u64 },
    /// A batch failed (not busy, or busy past the retries). No marker: the next start resumes it.
    Failed(String),
}

/// A set of backfills. [`register`] and [`run_registered`] use the process-wide one.
#[derive(Default)]
pub struct Backfills {
    items: Vec<(String, BatchFn)>,
}

impl Backfills {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a backfill. A repeated name is ignored (the first registration wins).
    pub fn register<F, Fut>(&mut self, name: &str, batch_fn: F)
    where
        F: Fn(SqlitePool) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = BatchResult> + Send + 'static,
    {
        if self.items.iter().any(|(existing, _)| existing == name) {
            return;
        }
        self.items.push((
            name.to_string(),
            Box::new(move |pool| Box::pin(batch_fn(pool))),
        ));
    }

    /// Runs every backfill not yet marked done, in registration order.
    pub async fn run_all(&self, pool: &SqlitePool, pacing: Pacing) -> Vec<(String, Outcome)> {
        let mut outcomes = Vec::new();
        for (name, batch_fn) in &self.items {
            let outcome = run_one(pool, name, batch_fn, pacing).await;
            outcomes.push((name.clone(), outcome));
        }
        outcomes
    }
}

static REGISTRY: Mutex<Option<Backfills>> = Mutex::new(None);

/// Registers a backfill in the process-wide set the daemon runs after startup. `batch_fn` is called
/// with the pool, does one bounded batch and returns the rows it handled (`Ok(0)` = finished). Call
/// it before `main` spawns [`run_registered`]; a repeated name is ignored.
pub fn register<F, Fut>(name: &str, batch_fn: F)
where
    F: Fn(SqlitePool) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = BatchResult> + Send + 'static,
{
    let mut guard = REGISTRY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .get_or_insert_with(Backfills::new)
        .register(name, batch_fn);
}

/// Runs the process-wide set. `main` spawns this on a task after `storage::open`; it never blocks
/// startup and logs instead of failing.
pub async fn run_registered(pool: SqlitePool) {
    let set = REGISTRY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
        .unwrap_or_default();
    for (name, outcome) in set.run_all(&pool, Pacing::default()).await {
        match outcome {
            Outcome::AlreadyDone => tracing::debug!(%name, "backfill already done"),
            Outcome::Completed { batches, rows } => {
                tracing::info!(%name, batches, rows, "backfill done")
            }
            Outcome::Failed(error) => {
                tracing::warn!(%name, %error, "backfill stopped; it resumes at the next start")
            }
        }
    }
}

/// Whether the done marker of `name` exists.
pub async fn is_done(pool: &SqlitePool, name: &str) -> Result<bool, sqlx::Error> {
    let found: Option<(String,)> = sqlx::query_as("SELECT name FROM backfills WHERE name = ?")
        .bind(name)
        .fetch_optional(pool)
        .await?;
    Ok(found.is_some())
}

async fn run_one(pool: &SqlitePool, name: &str, batch_fn: &BatchFn, pacing: Pacing) -> Outcome {
    match is_done(pool, name).await {
        Ok(true) => return Outcome::AlreadyDone,
        Ok(false) => {}
        Err(error) => return Outcome::Failed(error.to_string()),
    }
    let (mut batches, mut rows) = (0u64, 0u64);
    loop {
        let result = retry_busy(pacing.busy_attempts, pacing.busy_pause, is_busy, || {
            batch_fn(pool.clone())
        })
        .await;
        match result {
            Ok(0) => break,
            Ok(handled) => {
                batches += 1;
                rows += handled;
                tokio::time::sleep(pacing.yield_for).await;
            }
            Err(error) => return Outcome::Failed(error.to_string()),
        }
    }
    let marked = retry_busy(pacing.busy_attempts, pacing.busy_pause, is_busy, || {
        sqlx::query(
            "INSERT INTO backfills (name, done_at, batches, rows_done) VALUES (?, ?, ?, ?) \
             ON CONFLICT(name) DO NOTHING",
        )
        .bind(name)
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(batches as i64)
        .bind(rows as i64)
        .execute(pool)
    })
    .await;
    match marked {
        Ok(_) => Outcome::Completed { batches, rows },
        Err(error) => Outcome::Failed(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    const FAST: Pacing = Pacing {
        yield_for: Duration::from_millis(1),
        busy_attempts: 2,
        busy_pause: Duration::from_millis(1),
    };

    async fn scratch(pool: &SqlitePool, rows: i64) {
        sqlx::query(
            "CREATE TABLE scratch (id INTEGER PRIMARY KEY, done INTEGER NOT NULL DEFAULT 0)",
        )
        .execute(pool)
        .await
        .unwrap();
        for _ in 0..rows {
            sqlx::query("INSERT INTO scratch DEFAULT VALUES")
                .execute(pool)
                .await
                .unwrap();
        }
    }

    /// One batch: sets `done = 1` on at most `limit` rows.
    async fn batch(pool: SqlitePool, limit: i64, calls: Arc<AtomicU64>) -> BatchResult {
        calls.fetch_add(1, Ordering::SeqCst);
        let result = sqlx::query(
            "UPDATE scratch SET done = 1 WHERE id IN (SELECT id FROM scratch WHERE done = 0 LIMIT ?)",
        )
        .bind(limit)
        .execute(&pool)
        .await?;
        Ok(result.rows_affected())
    }

    fn set(calls: &Arc<AtomicU64>, limit: i64) -> Backfills {
        let mut set = Backfills::new();
        let calls = calls.clone();
        set.register("scratch_done", move |pool| {
            batch(pool, limit, calls.clone())
        });
        set
    }

    #[tokio::test]
    async fn runs_in_bounded_batches_and_writes_the_marker() {
        let pool = crate::testdb::fresh_pool().await;
        scratch(&pool, 10).await;
        let calls = Arc::new(AtomicU64::new(0));
        let out = set(&calls, 4).run_all(&pool, FAST).await;
        assert_eq!(
            out[0].1,
            Outcome::Completed {
                batches: 3,
                rows: 10
            }
        );
        // Three batches of work plus the call that found nothing.
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scratch WHERE done = 0")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 0);
        assert!(is_done(&pool, "scratch_done").await.unwrap());
    }

    #[tokio::test]
    async fn a_marked_backfill_does_not_run_again() {
        let pool = crate::testdb::fresh_pool().await;
        scratch(&pool, 3).await;
        let calls = Arc::new(AtomicU64::new(0));
        set(&calls, 10).run_all(&pool, FAST).await;
        let before = calls.load(Ordering::SeqCst);
        let out = set(&calls, 10).run_all(&pool, FAST).await;
        assert_eq!(out[0].1, Outcome::AlreadyDone);
        assert_eq!(calls.load(Ordering::SeqCst), before);
    }

    #[tokio::test]
    async fn a_failed_backfill_has_no_marker_and_resumes() {
        let pool = crate::testdb::fresh_pool().await;
        scratch(&pool, 6).await;
        let calls = Arc::new(AtomicU64::new(0));
        let mut failing = Backfills::new();
        let counter = calls.clone();
        failing.register("scratch_done", move |pool| {
            let counter = counter.clone();
            async move {
                // The first call handles 2 rows, the second fails.
                if counter.load(Ordering::SeqCst) >= 1 {
                    return Err(sqlx::Error::RowNotFound);
                }
                batch(pool, 2, counter).await
            }
        });
        let out = failing.run_all(&pool, FAST).await;
        assert!(matches!(out[0].1, Outcome::Failed(_)));
        assert!(!is_done(&pool, "scratch_done").await.unwrap());
        // Next start: a healthy function picks up what is left.
        let out = set(&calls, 4).run_all(&pool, FAST).await;
        assert_eq!(
            out[0].1,
            Outcome::Completed {
                batches: 1,
                rows: 4
            }
        );
        assert!(is_done(&pool, "scratch_done").await.unwrap());
    }

    #[tokio::test]
    async fn a_repeated_name_registers_once() {
        let mut set = Backfills::new();
        set.register("same", |_pool| async { Ok(0) });
        set.register("same", |_pool| async { Ok(0) });
        assert_eq!(set.items.len(), 1);
    }
}
