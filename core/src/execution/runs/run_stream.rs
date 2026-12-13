//! What a run's output stream leaves behind in the database: its event rows, and the live context
//! fill, peak and tool list read from it.

/// Stores the runner's complete event stream without making observability part of run correctness.
pub(super) async fn append_run_events(pool: &sqlx::SqlitePool, run_id: i64, stdout: &str) {
    // The write queue's own connection when `main` installed it, else the given pool: a run's
    // events are hundreds of writes at once and must not hold a connection the readers share.
    let writes = crate::write_pool::for_writes(pool);
    append_run_events_in_batches(&writes, run_id, stdout, RUN_EVENT_BATCH).await;
}

/// Rows per transaction: one write-lock hold and one fsync per batch, not per stdout line, while no
/// single hold grows with the length of the run.
const RUN_EVENT_BATCH: usize = 500;

/// Writes the events `batch` rows per transaction and returns how many transactions it committed.
async fn append_run_events_in_batches(
    pool: &sqlx::SqlitePool,
    run_id: i64,
    stdout: &str,
    batch: usize,
) -> usize {
    let created_at = chrono::Utc::now().to_rfc3339();
    let lines: Vec<(usize, &str)> = stdout.lines().enumerate().collect();
    let mut committed = 0;
    for chunk in lines.chunks(batch.max(1)) {
        // Best-effort like every row below: a batch that cannot start or commit is skipped.
        let Ok(mut tx) = pool.begin().await else {
            continue;
        };
        for &(seq, payload) in chunk {
            insert_run_event(&mut tx, run_id, seq, payload, &created_at).await;
        }
        if tx.commit().await.is_ok() {
            committed += 1;
        }
    }
    committed
}

async fn insert_run_event(
    tx: &mut sqlx::SqliteConnection,
    run_id: i64,
    seq: usize,
    payload: &str,
    created_at: &str,
) {
    {
        let kind = serde_json::from_str::<serde_json::Value>(payload)
            .ok()
            .and_then(|event| {
                event
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "unknown".to_owned());

        // Observability must stay best-effort: a missing or temporarily unavailable history table
        // cannot turn successfully completed work into a failed run. A seq the run already has is
        // skipped, so a cancel racing the gate cannot append the same events twice.
        let _ = sqlx::query(
            "INSERT INTO run_events (run_id, seq, kind, payload, created_at)
             SELECT ?, ?, ?, ?, ?
             WHERE NOT EXISTS (SELECT 1 FROM run_events WHERE run_id = ? AND seq = ?)",
        )
        .bind(run_id)
        .bind(seq as i64)
        .bind(kind)
        .bind(payload)
        .bind(created_at)
        .bind(run_id)
        .bind(seq as i64)
        .execute(tx)
        .await;
    }
}

/// How often a LIVE run's context fill is looked at. The look is a memory read; the database write it
/// may lead to is gated by [`fill_write_due`].
const CONTEXT_FILL_PERSIST_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// The longest a changed fill waits before it is written, however small the change.
const CONTEXT_FILL_MAX_STALENESS: std::time::Duration = std::time::Duration::from_secs(5);

/// A fill that moved by at least this share (percent) of the value last written is written at
/// once, without waiting out [`CONTEXT_FILL_MAX_STALENESS`].
const CONTEXT_FILL_SIGNIFICANT_PERCENT: i64 = 1;

/// What was last written to the row, and the fullest the fill has been, as `(fill, peak)`.
type FillPair = (i64, i64);

/// Whether the fill/peak pair `current` must be written now, given what the row holds (`persisted`)
/// and how long ago the last write landed. Pure, so the policy is testable without a clock or a pool:
/// - nothing changed: never, not even for the final flush;
/// - the final flush (run end): always, when anything changed;
/// - nothing written yet, or the fill moved by >= 1% of the value last written: now;
/// - otherwise, once `since_last_write` reaches [`CONTEXT_FILL_MAX_STALENESS`].
fn fill_write_due(
    persisted: Option<FillPair>,
    current: FillPair,
    since_last_write: std::time::Duration,
    final_flush: bool,
) -> bool {
    let Some((last_fill, _)) = persisted else {
        return true;
    };
    if persisted == Some(current) {
        return false;
    }
    if final_flush {
        return true;
    }
    let moved = (current.0 - last_fill).abs();
    let scale = last_fill.abs();
    if moved * 100 >= scale * CONTEXT_FILL_SIGNIFICANT_PERCENT && moved > 0 {
        return true;
    }
    since_last_write >= CONTEXT_FILL_MAX_STALENESS
}

/// What the mirror task has learned and written so far; shared with the guard's final flush.
#[derive(Default)]
struct FillState {
    persisted: Option<FillPair>,
    peak: Option<i64>,
}

/// Hands the pair to the telemetry writer, which writes it onto the row of a run that is still
/// `running` (`AND status = 'running'`) in its next batch, the last pair per run winning. `final_flush`
/// asks for that batch at once. Never waits for the database.
fn write_fill(pool: &sqlx::SqlitePool, id: i64, pair: FillPair, final_flush: bool) {
    crate::telemetry_writer::writer_for(pool).fill(id, pair, final_flush);
}

/// Aborts the task it names when whatever owns it is dropped, then runs the final flush, if any.
/// The run body is left by more paths than it returns from: the wall clock drops its future and
/// `finalize_termination` aborts it, and neither runs a statement placed after the await.
pub struct AbortOnDrop(
    tokio::task::AbortHandle,
    Option<Box<dyn FnOnce() + Send + Sync>>,
);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
        if let Some(flush) = self.1.take() {
            flush();
        }
    }
}

/// Mirrors a live run's context fill into `runs.context_fill`, and the fullest it has been into
/// `runs.context_peak`, until the returned guard is dropped. Written through to the row (not an
/// in-memory map) so an aborted run keeps its number; compare-and-set on `status = 'running'` so a
/// late tick cannot put a stale number onto a finished run.
///
/// Writes are throttled by [`fill_write_due`]; dropping the guard writes whatever is still unwritten
/// from a detached task, so the run's last number lands even when the run is aborted.
pub fn mirror_context_fill(
    pool: &sqlx::SqlitePool,
    id: i64,
    context_fill: std::sync::Arc<std::sync::Mutex<Option<i64>>>,
) -> AbortOnDrop {
    let state = std::sync::Arc::new(std::sync::Mutex::new(FillState::default()));
    let task_pool = pool.clone();
    let task_fill = std::sync::Arc::clone(&context_fill);
    let task_state = std::sync::Arc::clone(&state);
    let handle = tokio::spawn(async move {
        let pool = task_pool;
        let mut last_write = std::time::Instant::now();
        loop {
            tokio::time::sleep(CONTEXT_FILL_PERSIST_INTERVAL).await;
            let current = task_fill.lock().map(|fill| *fill).unwrap_or(None);
            let Some(now) = current else { continue };
            // The peak lives in `FillState` and only there — nothing added to `RunOutcome`. The
            // paths that most need it are the ones that never see an outcome.
            let (persisted, pair) = {
                let Ok(mut st) = task_state.lock() else {
                    continue;
                };
                let peak = st.peak.map_or(now, |seen| seen.max(now));
                st.peak = Some(peak);
                (st.persisted, (now, peak))
            };
            if !fill_write_due(persisted, pair, last_write.elapsed(), false) {
                continue;
            }
            // Queued, not yet written: the writer keeps the last pair per run and retries a failed
            // batch itself, so the pair counts as handed over.
            write_fill(&pool, id, pair, false);
            last_write = std::time::Instant::now();
            if let Ok(mut st) = task_state.lock() {
                st.persisted = Some(pair);
            }
        }
    })
    .abort_handle();

    let flush_pool = pool.clone();
    let flush = move || {
        let Some(now) = context_fill.lock().map(|fill| *fill).unwrap_or(None) else {
            return;
        };
        let (persisted, pair) = {
            let Ok(mut st) = state.lock() else { return };
            let peak = st.peak.map_or(now, |seen| seen.max(now));
            st.peak = Some(peak);
            (st.persisted, (now, peak))
        };
        if !fill_write_due(persisted, pair, std::time::Duration::ZERO, true) {
            return;
        }
        // The writer lives on its own task, so the hand-over outlives an aborted run body.
        write_fill(&flush_pool, id, pair, true);
    };
    AbortOnDrop(handle, Some(Box::new(flush)))
}

/// The fullest this stream ever got (the peak is not the last line).
pub fn peak_of(stream: &str) -> Option<i64> {
    stream.lines().fold(None, |peak, line| {
        crate::execution::runner::context_peak_from_line(line, peak)
    })
}

/// The tool calls this stream made, as the JSON `runs.tools_used` stores. An empty list is stored
/// as `[]`, which says "used no tools"; NULL means
/// "nobody asked".
pub fn tools_of(stream: &str) -> String {
    serde_json::to_string(&crate::execution::runner::live_from_stream(stream).did)
        .unwrap_or_else(|_| "[]".to_string())
}

/// Reduces the mirrored stream as a fallback for runners that do not publish context separately.
pub fn observed_context_fill(
    mirror: &std::sync::Mutex<Option<i64>>,
    transcript: &str,
) -> Option<i64> {
    let current = mirror.lock().map(|fill| *fill).unwrap_or(None);
    transcript.lines().fold(current, |fill, line| {
        crate::execution::runner::context_fill_from_line(line, fill)
    })
}

#[cfg(test)]
mod run_event_batch_tests {
    use super::{append_run_events, append_run_events_in_batches};

    async fn seed_run(pool: &sqlx::SqlitePool) -> i64 {
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, created_at)
             VALUES ('x', 'running', 'real', '2026-11-13T00:00:00Z')",
        )
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    fn stream(n: usize) -> String {
        (0..n)
            .map(|i| format!("{{\"type\":\"t{i}\",\"n\":{i}}}\n"))
            .collect()
    }

    async fn rows(pool: &sqlx::SqlitePool, id: i64) -> Vec<(i64, String, String)> {
        sqlx::query_as("SELECT seq, kind, payload FROM run_events WHERE run_id = ? ORDER BY seq")
            .bind(id)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn run_events_land_with_the_same_rows_and_order() {
        let state = crate::channels::testkit::state().await;
        let id = seed_run(&state.pool).await;
        append_run_events(&state.pool, id, &stream(7)).await;
        let got = rows(&state.pool, id).await;
        assert_eq!(got.len(), 7);
        for (i, (seq, kind, payload)) in got.iter().enumerate() {
            assert_eq!(*seq, i as i64);
            assert_eq!(kind, &format!("t{i}"));
            assert_eq!(payload, &format!("{{\"type\":\"t{i}\",\"n\":{i}}}"));
        }
    }

    #[tokio::test]
    async fn run_events_reappended_stay_deduped() {
        let state = crate::channels::testkit::state().await;
        let id = seed_run(&state.pool).await;
        append_run_events(&state.pool, id, &stream(5)).await;
        append_run_events(&state.pool, id, &stream(8)).await;
        let got = rows(&state.pool, id).await;
        assert_eq!(got.len(), 8);
        assert_eq!(got[2].1, "t2");
    }

    #[tokio::test]
    async fn run_events_large_batch_is_split_into_several_transactions() {
        let state = crate::channels::testkit::state().await;
        let id = seed_run(&state.pool).await;
        let committed = append_run_events_in_batches(&state.pool, id, &stream(25), 10).await;
        assert_eq!(committed, 3);
        let got = rows(&state.pool, id).await;
        assert_eq!(got.len(), 25);
        assert!(got.iter().enumerate().all(|(i, r)| r.0 == i as i64));
    }
}

#[cfg(test)]
mod fill_write_policy_tests {
    use super::{CONTEXT_FILL_MAX_STALENESS, fill_write_due};
    use std::time::Duration;

    const FRESH: Duration = Duration::from_millis(500);

    #[test]
    fn the_first_reading_is_written_at_once() {
        assert!(fill_write_due(None, (1_000, 1_000), Duration::ZERO, false));
    }

    #[test]
    fn an_unchanged_pair_is_never_written_not_even_at_the_end() {
        let pair = (50_000, 60_000);
        assert!(!fill_write_due(
            Some(pair),
            pair,
            Duration::from_secs(60),
            false
        ));
        assert!(!fill_write_due(
            Some(pair),
            pair,
            Duration::from_secs(60),
            true
        ));
    }

    #[test]
    fn a_move_of_one_percent_is_written_without_waiting() {
        // 100_000 -> 101_000 moves by 1_000, which is exactly 1% of 100_000; 100_500 is below it.
        assert!(fill_write_due(
            Some((100_000, 100_000)),
            (101_000, 101_000),
            FRESH,
            false
        ));
        assert!(!fill_write_due(
            Some((100_000, 100_000)),
            (100_500, 100_500),
            FRESH,
            false
        ));
        // Downwards counts too: a compaction is a big move.
        assert!(fill_write_due(
            Some((190_000, 190_000)),
            (40_000, 190_000),
            FRESH,
            false
        ));
    }

    #[test]
    fn a_small_change_waits_for_the_five_second_timer() {
        let last = Some((100_000, 100_000));
        let tiny = (100_100, 100_100);
        assert!(!fill_write_due(
            last,
            tiny,
            CONTEXT_FILL_MAX_STALENESS - Duration::from_millis(1),
            false
        ));
        assert!(fill_write_due(
            last,
            tiny,
            CONTEXT_FILL_MAX_STALENESS,
            false
        ));
    }

    #[test]
    fn the_final_flush_writes_any_change_however_small_and_fresh() {
        let last = Some((100_000, 100_000));
        assert!(fill_write_due(
            last,
            (100_001, 100_001),
            Duration::ZERO,
            true
        ));
        // A peak-only difference is a change too.
        assert!(fill_write_due(
            last,
            (100_000, 100_001),
            Duration::ZERO,
            true
        ));
    }
}
