//! What a run's output stream leaves behind in the database: its event rows, and the live context
//! fill, peak and tool list read from it.

/// Stores the runner's complete event stream without making observability part of run correctness.
pub(super) async fn append_run_events(pool: &sqlx::SqlitePool, run_id: i64, stdout: &str) {
    // The write queue's own connection when `main` installed it, else the given pool: a run's
    // events are hundreds of writes at once and must not hold a connection the readers share.
    let writes = crate::write_pool::for_writes(pool);
    append_run_events_in_batches(&writes, run_id, stdout, RUN_EVENT_BATCH).await;
}

/// Rows per transaction: one write-lock hold and one fsync per batch, not per stdout line, while
/// no single hold grows with the length of the run.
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
        // cannot turn successfully completed work into a failed run.
        //
        // A seq the run already has is skipped, not appended again: a cancel that lands while the
        // gate runs finds `stdout` still NULL and records the cut stream, after this body already
        // appended the same events — every row of the trajectory twice, before this guard.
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

/// How often a LIVE run's context fill is copied from the stream mirror into its row.
///
/// Throttled on purpose. The mirror is rewritten on every streamed line — many per second — and the
/// number is only ever read by a human or by the handoff check, neither of which needs line
/// resolution. A period plus a change check bounds this to at most one small UPDATE per run per
/// period, and to zero for a run that is thinking rather than emitting.
const CONTEXT_FILL_PERSIST_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(500);

/// Aborts the task it names when whatever owns it is dropped.
///
/// The run body is left by more paths than it returns from: the wall clock drops its future and
/// `finalize_termination` aborts it, and neither runs a statement placed after the await. A guard is
/// the only cleanup that fires on all of them — the same reason `Registration` is one.
pub struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Mirrors a live run's context fill into `runs.context_fill`, and the fullest it has been into
/// `runs.context_peak`, until the returned guard is dropped.
///
/// The number was measured from the stream all along, but it only ever reached the database in the
/// terminal UPDATE — so `GET /runs/{id}` answered `context_fill: null` for the entire life of every
/// run, which is exactly when someone deciding whether to steer or to hand off wants to read it.
///
/// Written through to the row rather than kept in an `AppState` map beside `run_handles`: a cancel
/// aborts the run task and `finalize_termination` writes only a status, so an in-memory number would
/// be dropped with the task and the killed run — the one most worth inspecting — would report
/// nothing. A column already written outlives every one of those paths.
///
/// Compare-and-set on `status = 'running'` because this task is not the only writer: a tick that
/// lands after the terminal UPDATE must not put a stale number back onto a finished run.
pub fn mirror_context_fill(
    pool: &sqlx::SqlitePool,
    id: i64,
    context_fill: std::sync::Arc<std::sync::Mutex<Option<i64>>>,
) -> AbortOnDrop {
    let pool = pool.clone();
    AbortOnDrop(
        tokio::spawn(async move {
            let mut persisted: Option<i64> = None;
            let mut persisted_peak: Option<i64> = None;
            // The peak lives here and only here — no second `Arc`, and nothing added to
            // `RunOutcome`. The paths that most need it are the ones that never see an outcome.
            let mut peak: Option<i64> = None;
            loop {
                tokio::time::sleep(CONTEXT_FILL_PERSIST_INTERVAL).await;
                let current = context_fill.lock().map(|fill| *fill).unwrap_or(None);
                let Some(now) = current else { continue };
                peak = Some(peak.map_or(now, |seen: i64| seen.max(now)));
                // The short-circuit was `current == persisted`, and that was right with one column.
                // With two, "nothing changed" means both agree: the fill can fall on a compaction
                // while the peak stands still, and the peak can rise on a tick where the fill did
                // not move.
                if current == persisted && peak == persisted_peak {
                    continue;
                }
                let written = sqlx::query(
                    "UPDATE runs SET context_fill = ?, context_peak = ? WHERE id = ? AND status = 'running'",
                )
                .bind(current)
                .bind(peak)
                .bind(id)
                .execute(&pool)
                .await;
                // Only a write that landed counts as persisted, so a transient database error is
                // retried on the next tick instead of being remembered as done.
                if written.is_ok() {
                    persisted = current;
                    persisted_peak = peak;
                }
            }
        })
        .abort_handle(),
    )
}

/// The fullest this stream ever got.
///
/// Named rather than folded at each call site because there are four of them now — two terminal
/// writes here and two in `team.rs` — and four copies of a fold is four places to forget that the
/// peak is not the last line.
pub fn peak_of(stream: &str) -> Option<i64> {
    stream.lines().fold(None, |peak, line| {
        crate::execution::runner::context_peak_from_line(line, peak)
    })
}

/// The tool calls this stream made, as the JSON `runs.tools_used` stores.
///
/// An empty list is stored as `[]`, which says "used no tools". NULL stays reserved for "nobody
/// asked" — the distinction `compacted` lost by being `NOT NULL DEFAULT 0`.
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
