//! The batched telemetry writer: one background task that commits the daemon's per-tool-call and
//! per-tick telemetry in a single transaction every ~250 ms, instead of one write (and one grab of
//! SQLite's single write lock) per event.
//!
//! What goes through it:
//! - `shadow_decisions` inserts and their outcome updates, applied strictly in the order they were
//!   sent (an outcome matches the oldest unfilled row with its identity, so the insert must land
//!   first); the hook hands the row over and moves on.
//! - `runs.context_fill` / `context_peak`, coalesced per run: the last value wins, and the UPDATE
//!   keeps its `AND status = 'running'` guard so a late batch never writes an old number onto a
//!   finished run.
//!
//! No silent loss. A decision or outcome that finds the channel full waits up to
//! [`SEND_WAIT`]; if it still does not fit it is counted in [`TelemetryWriter::dropped`] and its run
//! is marked `runs.telemetry_incomplete = 1`, which `shadow_readiness` must not count as evidence.
//! A batch that fails to commit is retried on the next tick before anything is given up.
//!
//! `backoff_state` is NOT telemetry (it is the resolver's refusal state) and does not use this.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use sqlx::SqlitePool;
use tokio::sync::{Notify, mpsc, oneshot};

use crate::governance::shadow::{self, DecisionRow, OutcomeRow};

/// How often a non-empty queue is committed.
const FLUSH_INTERVAL: Duration = Duration::from_millis(250);
/// Items one transaction takes at most; a fuller queue commits early.
const MAX_BATCH: usize = 256;
/// Queued items before a sender feels backpressure.
const CHANNEL_CAPACITY: usize = 4096;
/// How long a sender waits for room before the item is counted as dropped.
const SEND_WAIT: Duration = Duration::from_millis(50);
/// How long a caller that needs the new row's id waits for it.
const ID_WAIT: Duration = Duration::from_secs(2);
/// Consecutive commit failures of the same batch before it is given up (and counted dropped).
const MAX_ATTEMPTS: u32 = 3;
/// How long shutdown waits for one writer to drain.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);

/// Timings and sizes of a writer; tests shrink them.
#[derive(Debug, Clone, Copy)]
pub struct WriterConfig {
    pub interval: Duration,
    pub max_batch: usize,
    pub capacity: usize,
    pub send_wait: Duration,
}

impl Default for WriterConfig {
    fn default() -> Self {
        Self {
            interval: FLUSH_INTERVAL,
            max_batch: MAX_BATCH,
            capacity: CHANNEL_CAPACITY,
            send_wait: SEND_WAIT,
        }
    }
}

/// `(context_fill, context_peak)` of a run.
type FillPair = (i64, i64);

enum Msg {
    Decision {
        row: DecisionRow,
        /// Present when the caller needs the id; the batch is then committed without waiting for
        /// the tick, and the id is sent after the commit.
        reply: Option<oneshot::Sender<i64>>,
    },
    Outcome(OutcomeRow),
    /// Commits everything queued now, then acknowledges.
    Flush(oneshot::Sender<()>),
}

struct Inner {
    tx: mpsc::Sender<Msg>,
    /// Last fill per run, taken by the writer at each commit. Not on the channel: a newer value
    /// replaces an older one, so it can neither fill the queue nor be lost to a full one.
    fills: Mutex<HashMap<i64, FillPair>>,
    /// Runs that lost telemetry to backpressure, flagged by the writer at its next commit.
    incomplete: Mutex<HashSet<i64>>,
    /// Wakes the writer ahead of its tick (a run's final fill).
    wake: Notify,
    dropped: AtomicU64,
    config: WriterConfig,
}

/// A handle to a telemetry writer. Cheap to clone.
#[derive(Clone)]
pub struct TelemetryWriter(Handle);

#[derive(Clone)]
enum Handle {
    Queued(Arc<Inner>),
    /// Tests of the hooks read their rows right after the call: the "writer" applies each item at
    /// once on the caller's task, with the same SQL.
    #[cfg(any(test, feature = "testkit"))]
    Direct(SqlitePool),
}

// `Handle::Direct` exists only under `cfg(test)`, so the non-test build sees a one-variant match.
#[allow(clippy::infallible_destructuring_match)]
impl TelemetryWriter {
    /// Starts a writer task on `pool`. Needs a Tokio runtime.
    pub fn spawn(pool: SqlitePool, config: WriterConfig) -> Self {
        let (inner, rx) = Self::build(config);
        tokio::spawn(run(pool, Arc::clone(&inner), rx));
        Self(Handle::Queued(inner))
    }

    fn build(config: WriterConfig) -> (Arc<Inner>, mpsc::Receiver<Msg>) {
        let (tx, rx) = mpsc::channel(config.capacity.max(1));
        let inner = Arc::new(Inner {
            tx,
            fills: Mutex::new(HashMap::new()),
            incomplete: Mutex::new(HashSet::new()),
            wake: Notify::new(),
            dropped: AtomicU64::new(0),
            config,
        });
        (inner, rx)
    }

    /// Queues a decision insert. With `want_id` the call waits (bounded) for the batch that carries
    /// it and returns the row id; without, it returns as soon as the item is queued.
    pub async fn decision(&self, row: DecisionRow, want_id: bool) -> Option<i64> {
<<<<<<< HEAD
=======
        // `Handle::Direct` exists only under cfg(test) or the `testkit` feature, so a production
        // build sees one variant.
        #[allow(clippy::infallible_destructuring_match)]
>>>>>>> master
        let inner = match &self.0 {
            Handle::Queued(inner) => inner,
            #[cfg(any(test, feature = "testkit"))]
            Handle::Direct(pool) => return shadow::insert_decision_row(pool, &row).await.ok(),
        };
        let run_id = row.run_id;
        let (reply, waiting) = if want_id {
            let (reply, waiting) = oneshot::channel();
            (Some(reply), Some(waiting))
        } else {
            (None, None)
        };
        if !inner.send(run_id, Msg::Decision { row, reply }).await {
            return None;
        }
        let waiting = waiting?;
        tokio::time::timeout(ID_WAIT, waiting).await.ok()?.ok()
    }

    /// Queues an outcome update, applied after every insert queued before it.
    pub async fn outcome(&self, row: OutcomeRow) {
<<<<<<< HEAD
=======
        #[allow(clippy::infallible_destructuring_match)]
>>>>>>> master
        let inner = match &self.0 {
            Handle::Queued(inner) => inner,
            #[cfg(any(test, feature = "testkit"))]
            Handle::Direct(pool) => {
                let _ = shadow::apply_outcome_row(pool, &row).await;
                return;
            }
        };
        let run_id = row.run_id;
        inner.send(run_id, Msg::Outcome(row)).await;
    }

    /// Records the run's latest fill/peak; the last call per run before a commit wins. Never
    /// blocks. `final_flush` (the run's end) commits at once instead of at the next tick.
    pub fn fill(&self, run_id: i64, pair: FillPair, final_flush: bool) {
        #[allow(clippy::infallible_destructuring_match)]
        let inner = match &self.0 {
            Handle::Queued(inner) => inner,
            #[cfg(any(test, feature = "testkit"))]
            Handle::Direct(pool) => {
                let pool = pool.clone();
                tokio::spawn(async move {
                    let _ = write_fill(&pool, run_id, pair).await;
                });
                return;
            }
        };
        inner
            .fills
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(run_id, pair);
        if final_flush {
            inner.wake.notify_one();
        }
    }

    /// Commits everything queued so far and waits for it (bounded). Used at shutdown.
    pub async fn flush(&self) {
        #[allow(clippy::infallible_destructuring_match)]
        let inner = match &self.0 {
            Handle::Queued(inner) => inner,
            #[cfg(any(test, feature = "testkit"))]
            Handle::Direct(_) => return,
        };
        let (ack, done) = oneshot::channel();
        if inner.tx.send(Msg::Flush(ack)).await.is_ok() {
            let _ = tokio::time::timeout(SHUTDOWN_WAIT, done).await;
        }
    }

    /// Items given up on: dropped under backpressure, or lost to a batch that kept failing.
    pub fn dropped(&self) -> u64 {
        match &self.0 {
            Handle::Queued(inner) => inner.dropped.load(Ordering::Relaxed),
            #[cfg(any(test, feature = "testkit"))]
            Handle::Direct(_) => 0,
        }
    }
}

impl Inner {
    /// Queues `msg`, waiting up to `send_wait` for room. False (and counted, and the run flagged)
    /// when it did not fit.
    async fn send(&self, run_id: i64, msg: Msg) -> bool {
        match self.tx.try_send(msg) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
            Err(mpsc::error::TrySendError::Full(msg)) => {
                match tokio::time::timeout(self.config.send_wait, self.tx.send(msg)).await {
                    Ok(Ok(())) => true,
                    _ => {
                        self.dropped.fetch_add(1, Ordering::Relaxed);
                        self.incomplete
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(run_id);
                        tracing::warn!(
                            run_id,
                            "telemetry writer queue full: item dropped, run marked incomplete"
                        );
                        false
                    }
                }
            }
        }
    }
}

/// The context fill UPDATE, with the guard that keeps a late value off a finished run.
async fn write_fill<'e, E>(executor: E, run_id: i64, pair: FillPair) -> sqlx::Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query(
        "UPDATE runs SET context_fill = ?, context_peak = ? WHERE id = ? AND status = 'running'",
    )
    .bind(pair.0)
    .bind(pair.1)
    .bind(run_id)
    .execute(executor)
    .await?;
    Ok(())
}

async fn run(pool: SqlitePool, inner: Arc<Inner>, mut rx: mpsc::Receiver<Msg>) {
    let mut batch: Vec<Msg> = Vec::new();
    let mut failures = 0u32;
    let mut tick = tokio::time::interval(inner.config.interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let mut closed = false;
        let mut urgent = false;
        tokio::select! {
            received = rx.recv() => match received {
                Some(msg) => {
                    urgent |= is_urgent(&msg);
                    batch.push(msg);
                }
                None => closed = true,
            },
            _ = tick.tick() => urgent = true,
            () = inner.wake.notified() => urgent = true,
        }
        // Drain what is already waiting, up to one batch.
        while batch.len() < inner.config.max_batch {
            match rx.try_recv() {
                Ok(msg) => {
                    urgent |= is_urgent(&msg);
                    batch.push(msg);
                }
                Err(_) => break,
            }
        }
        // A non-urgent item waits for the tick, which is what turns a burst into one transaction.
        if !(urgent || closed || batch.len() >= inner.config.max_batch) {
            continue;
        }
        if commit(&pool, &inner, &mut batch).await {
            failures = 0;
        } else {
            failures += 1;
            if failures >= MAX_ATTEMPTS {
                let lost = batch.len() as u64;
                inner.dropped.fetch_add(lost, Ordering::Relaxed);
                tracing::error!(
                    lost,
                    "telemetry writer gave up on a batch that kept failing"
                );
                for msg in batch.drain(..) {
                    mark_incomplete(&inner, &msg);
                }
                failures = 0;
            }
        }
        if closed {
            break;
        }
    }
}

fn is_urgent(msg: &Msg) -> bool {
    matches!(msg, Msg::Flush(_) | Msg::Decision { reply: Some(_), .. })
}

fn mark_incomplete(inner: &Inner, msg: &Msg) {
    let run_id = match msg {
        Msg::Decision { row, .. } => row.run_id,
        Msg::Outcome(row) => row.run_id,
        Msg::Flush(_) => return,
    };
    inner
        .incomplete
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(run_id);
}

/// Applies the batch, the pending fills and the incomplete flags in one transaction. On success the
/// batch is emptied, ids are sent and flushes acknowledged; on failure it is left as it was.
async fn commit(pool: &SqlitePool, inner: &Inner, batch: &mut Vec<Msg>) -> bool {
    let fills: HashMap<i64, FillPair> = std::mem::take(
        &mut *inner
            .fills
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    let flagged: HashSet<i64> = std::mem::take(
        &mut *inner
            .incomplete
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    if batch.is_empty() && fills.is_empty() && flagged.is_empty() {
        return true;
    }
    match apply(pool, batch, &fills, &flagged).await {
        Ok(ids) => {
            let mut ids = ids.into_iter();
            for msg in batch.drain(..) {
                match msg {
                    Msg::Decision { reply, .. } => {
                        let id = ids.next();
                        if let (Some(reply), Some(id)) = (reply, id) {
                            let _ = reply.send(id);
                        }
                    }
                    Msg::Flush(ack) => {
                        let _ = ack.send(());
                    }
                    Msg::Outcome(_) => {}
                }
            }
            true
        }
        Err(error) => {
            tracing::warn!(%error, items = batch.len(), "telemetry writer batch failed; will retry");
            // Put back what was taken, without overwriting a newer fill.
            let mut pending = inner
                .fills
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (run_id, pair) in fills {
                pending.entry(run_id).or_insert(pair);
            }
            drop(pending);
            inner
                .incomplete
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend(flagged);
            false
        }
    }
}

/// One transaction. Returns the id of each decision, in the order the decisions appear in `batch`.
async fn apply(
    pool: &SqlitePool,
    batch: &[Msg],
    fills: &HashMap<i64, FillPair>,
    flagged: &HashSet<i64>,
) -> sqlx::Result<Vec<i64>> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let mut ids = Vec::new();
    for msg in batch {
        match msg {
            Msg::Decision { row, .. } => {
                ids.push(shadow::insert_decision_row(&mut *tx, row).await?);
            }
            Msg::Outcome(row) => shadow::apply_outcome_row(&mut *tx, row).await?,
            Msg::Flush(_) => {}
        }
    }
    for (run_id, pair) in fills {
        write_fill(&mut *tx, *run_id, *pair).await?;
    }
    for run_id in flagged {
        sqlx::query("UPDATE runs SET telemetry_incomplete = 1 WHERE id = ?")
            .bind(run_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(ids)
}

fn registry() -> &'static Mutex<HashMap<std::path::PathBuf, TelemetryWriter>> {
    static WRITERS: OnceLock<Mutex<HashMap<std::path::PathBuf, TelemetryWriter>>> = OnceLock::new();
    WRITERS.get_or_init(Default::default)
}

/// The writer of the database `pool` is on: one per database file for the process, started on first
/// use (so it needs a Tokio runtime then). Under `cfg(test)` or the `testkit` feature (the tests of
/// `nucleos-app`) it is the direct, unbatched variant.
pub fn writer_for(pool: &SqlitePool) -> TelemetryWriter {
    #[cfg(any(test, feature = "testkit"))]
    {
        TelemetryWriter(Handle::Direct(pool.clone()))
    }
    #[cfg(not(any(test, feature = "testkit")))]
    {
        let key = pool.connect_options().get_filename().to_path_buf();
        registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(key)
            .or_insert_with(|| TelemetryWriter::spawn(pool.clone(), WriterConfig::default()))
            .clone()
    }
}

/// Items dropped across every writer of the process: the visible counter of lost telemetry.
pub fn dropped_total() -> u64 {
    registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .map(TelemetryWriter::dropped)
        .sum()
}

/// Commits what every writer still holds. Called once the server has stopped accepting requests.
pub async fn flush_all() {
    let writers: Vec<TelemetryWriter> = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .cloned()
        .collect();
    for writer in writers {
        writer.flush().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::governance::classifier::{Classification, Decision};
    use serde_json::json;

    fn classification() -> Classification {
        Classification {
            decision: Decision {
                decision: "allow".to_owned(),
                reason: "r".to_owned(),
            },
            action_class: "read-local",
            reason: "r".to_owned(),
            culprit: None,
            segments: Vec::new(),
        }
    }

    fn decision_row(run_id: i64, command: &str) -> DecisionRow {
        DecisionRow::new(
            run_id,
            "Bash",
            &json!({ "command": command }),
            &classification(),
            "digest",
        )
    }

    fn outcome_row(run_id: i64, command: &str) -> OutcomeRow {
        OutcomeRow::new(
            run_id,
            "Bash",
            &json!({ "command": command }),
            &json!({ "stdout": "ok" }),
            "PostToolUse",
        )
    }

    async fn pool_with_run(status: &str) -> (SqlitePool, i64) {
        let pool = crate::testdb::fresh_pool().await;
        let run_id = sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, created_at)
             VALUES ('p', 'test', ?, '2026-07-18T00:00:00Z')",
        )
        .bind(status)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        (pool, run_id)
    }

    fn quick() -> WriterConfig {
        WriterConfig {
            interval: Duration::from_millis(20),
            ..WriterConfig::default()
        }
    }

    #[tokio::test]
    async fn telemetry_writer_applies_an_insert_before_its_outcome() {
        let (pool, run_id) = pool_with_run("running").await;
        let writer = TelemetryWriter::spawn(pool.clone(), quick());

        // Both land in one batch: the outcome UPDATE only finds its row if the INSERT ran first.
        writer.decision(decision_row(run_id, "ls"), false).await;
        writer.outcome(outcome_row(run_id, "ls")).await;
        writer.flush().await;

        let outcome: Option<String> =
            sqlx::query_scalar("SELECT outcome FROM shadow_decisions WHERE run_id = ?")
                .bind(run_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(outcome.is_some_and(|text| text.contains("ok")));
    }

    #[tokio::test]
    async fn telemetry_writer_returns_the_id_of_a_decision_it_was_asked_for() {
        let (pool, run_id) = pool_with_run("running").await;
        let writer = TelemetryWriter::spawn(pool.clone(), WriterConfig::default());

        let id = writer.decision(decision_row(run_id, "ls"), true).await;

        let stored: i64 = sqlx::query_scalar("SELECT id FROM shadow_decisions WHERE run_id = ?")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(id, Some(stored));
    }

    #[tokio::test]
    async fn telemetry_writer_coalesces_fills_per_run_and_keeps_the_running_guard() {
        let (pool, running) = pool_with_run("running").await;
        let finished = sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, created_at)
             VALUES ('p', 'test', 'completed', '2026-07-18T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let writer = TelemetryWriter::spawn(pool.clone(), WriterConfig::default());

        for fill in 1..=50 {
            writer.fill(running, (fill, fill), false);
        }
        writer.fill(finished, (99, 99), false);
        writer.flush().await;

        let read = |id: i64| {
            let pool = pool.clone();
            async move {
                let fill: Option<i64> =
                    sqlx::query_scalar("SELECT context_fill FROM runs WHERE id = ?")
                        .bind(id)
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                fill
            }
        };
        assert_eq!(
            read(running).await,
            Some(50),
            "the last value of the run wins"
        );
        assert_eq!(
            read(finished).await,
            None,
            "a late batch leaves a finished run alone"
        );
    }

    #[tokio::test]
    async fn telemetry_writer_counts_what_backpressure_drops_and_marks_the_run() {
        let (pool, run_id) = pool_with_run("running").await;
        let config = WriterConfig {
            capacity: 1,
            send_wait: Duration::from_millis(10),
            ..WriterConfig::default()
        };
        // No consumer: the queue stays full once its one slot is taken.
        let (inner, _rx) = TelemetryWriter::build(config);
        let writer = TelemetryWriter(Handle::Queued(Arc::clone(&inner)));

        writer.decision(decision_row(run_id, "a"), false).await;
        writer.decision(decision_row(run_id, "b"), false).await;
        writer.decision(decision_row(run_id, "c"), false).await;

        assert_eq!(writer.dropped(), 2);
        assert!(inner.incomplete.lock().unwrap().contains(&run_id));

        // A writer that does run flags the run once it commits.
        let live = TelemetryWriter::spawn(pool.clone(), quick());
        let Handle::Queued(live_inner) = &live.0 else {
            unreachable!()
        };
        live_inner.incomplete.lock().unwrap().insert(run_id);
        live.flush().await;
        let flagged: i64 = sqlx::query_scalar("SELECT telemetry_incomplete FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(flagged, 1);
    }

    #[tokio::test]
    async fn telemetry_writer_flush_commits_everything_queued() {
        let (pool, run_id) = pool_with_run("running").await;
        // A tick far away: only the flush can commit these.
        let writer = TelemetryWriter::spawn(
            pool.clone(),
            WriterConfig {
                interval: Duration::from_secs(3600),
                ..WriterConfig::default()
            },
        );

        for index in 0..10 {
            writer
                .decision(decision_row(run_id, &format!("cmd {index}")), false)
                .await;
        }
        writer.flush().await;

        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM shadow_decisions WHERE run_id = ?")
                .bind(run_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 10);
        assert_eq!(writer.dropped(), 0);
    }
}
