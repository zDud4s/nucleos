//! Age-based retention for tables that have no other expiry (spec `bd-forma-da-carga`, R1).
//!
//! Every pass works in small batches: one `DELETE ... WHERE rowid IN (SELECT rowid ... LIMIT ?)`
//! (or `UPDATE` for a column that is only emptied) per statement, each through
//! [`crate::storage::retry_write`], with a pause between two batches so the single writer is never
//! held for long and never by one long transaction.
//!
//! Already covered elsewhere and not repeated here: `feed` (`feed::prune`), `quota_history`
//! (`quota::prune_history`), `run_knowledge` (`brief::prune`), `vcs_requests.output_tail`
//! (`vcs::prune_output_tails`) and `devtime_*` by session (`devtime::prune_old_sessions`).
//!
//! The windows below follow what the UI and the metrics read, and the owner approved them.

use chrono::{DateTime, Duration, Utc};
use sqlx::SqlitePool;

/// Rows one statement touches.
pub const PRUNE_BATCH: i64 = 500;
/// A settled `vcs_requests` row (terminal status) is kept this long. `prune_output_tails` already
/// empties the output at 30 days; the row goes with it.
pub const VCS_REQUEST_RETENTION_DAYS: i64 = 30;
/// `devtime_findings` and `devtime_feedback`, by their own timestamps rather than by session.
pub const DEVTIME_RETENTION_DAYS: i64 = 90;
/// `task_claim_events`: who held what, read only by a session catching up on its cursor.
pub const TASK_CLAIM_EVENT_RETENTION_DAYS: i64 = 90;
/// `tree_transitions` whose launch or step has a recorded result.
pub const TREE_TRANSITION_RETENTION_DAYS: i64 = 90;
/// `verify_runs.output_tail` of a finished run is emptied after this long; the row stays.
pub const VERIFY_OUTPUT_RETENTION_DAYS: i64 = 14;

/// The pause between two batches, so other writers get the lock.
const BATCH_PAUSE: std::time::Duration = std::time::Duration::from_millis(50);

/// What one sweep did, per table, for the log line.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Swept {
    pub vcs_requests: u64,
    pub devtime_findings: u64,
    pub devtime_feedback: u64,
    pub task_claim_events: u64,
    pub tree_transitions: u64,
    pub verify_output_tails: u64,
}

impl Swept {
    fn total(&self) -> u64 {
        self.vcs_requests
            + self.devtime_findings
            + self.devtime_feedback
            + self.task_claim_events
            + self.tree_transitions
            + self.verify_output_tails
    }
}

/// Runs `sql` (cutoff as `?1`, batch size as `?2`) until a batch comes back short. Answers the rows
/// touched and the statements run, which lets a test prove the work was split.
async fn in_batches(
    pool: &SqlitePool,
    sql: String,
    cutoff: &str,
    batch: i64,
    pause: std::time::Duration,
) -> sqlx::Result<(u64, u64)> {
    let batch = batch.max(1);
    let (mut total, mut statements) = (0u64, 0u64);
    // Wait for the write lock on the write pool, not on a connection readers need.
    let write = crate::storage::write_db(pool);
    loop {
        let sql = sql.clone();
        let done = crate::storage::retry_write(|| {
            sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
                .bind(cutoff)
                .bind(batch)
                .execute(write.pool())
        })
        .await?;
        statements += 1;
        total += done.rows_affected();
        if done.rows_affected() < batch as u64 {
            return Ok((total, statements));
        }
        tokio::time::sleep(pause).await;
    }
}

fn rfc3339_cutoff(now: DateTime<Utc>, days: i64) -> String {
    (now - Duration::days(days)).to_rfc3339()
}

/// The shape `devtime` writes its timestamps in.
fn devtime_cutoff(now: DateTime<Utc>, days: i64) -> String {
    (now - Duration::days(days))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// The statements of one sweep: `(field of Swept, sql, cutoff)`. Built from constants only; every
/// interpolation is a compile-time status list, and the cutoff and batch are bound.
fn plan(now: DateTime<Utc>) -> Vec<(&'static str, String, String)> {
    let terminal = crate::execution::vcs::TERMINAL_STATUSES
        .iter()
        .map(|status| format!("'{status}'"))
        .collect::<Vec<_>>()
        .join(", ");
    vec![
        (
            "vcs_requests",
            format!(
                "DELETE FROM vcs_requests WHERE rowid IN (
                     SELECT rowid FROM vcs_requests
                      WHERE status IN ({terminal})
                        AND COALESCE(settled_at, finished_at, created_at) < ?1
                      LIMIT ?2)"
            ),
            rfc3339_cutoff(now, VCS_REQUEST_RETENTION_DAYS),
        ),
        (
            "devtime_findings",
            "DELETE FROM devtime_findings WHERE rowid IN (
                 SELECT rowid FROM devtime_findings WHERE ended_at < ?1 LIMIT ?2)"
                .to_string(),
            devtime_cutoff(now, DEVTIME_RETENTION_DAYS),
        ),
        (
            "devtime_feedback",
            "DELETE FROM devtime_feedback WHERE rowid IN (
                 SELECT rowid FROM devtime_feedback WHERE marked_at < ?1 LIMIT ?2)"
                .to_string(),
            devtime_cutoff(now, DEVTIME_RETENTION_DAYS),
        ),
        (
            "task_claim_events",
            "DELETE FROM task_claim_events WHERE rowid IN (
                 SELECT rowid FROM task_claim_events WHERE at < ?1 LIMIT ?2)"
                .to_string(),
            rfc3339_cutoff(now, TASK_CLAIM_EVENT_RETENTION_DAYS),
        ),
        (
            // A reservation without a result may still belong to a launch in flight; only the
            // ones that recorded one are history.
            "tree_transitions",
            "DELETE FROM tree_transitions WHERE rowid IN (
                 SELECT rowid FROM tree_transitions
                  WHERE created_at < ?1 AND result IS NOT NULL AND result <> ''
                  LIMIT ?2)"
                .to_string(),
            rfc3339_cutoff(now, TREE_TRANSITION_RETENTION_DAYS),
        ),
        (
            "verify_output_tails",
            "UPDATE verify_runs SET output_tail = NULL WHERE rowid IN (
                 SELECT rowid FROM verify_runs
                  WHERE output_tail IS NOT NULL AND finished_at IS NOT NULL AND finished_at < ?1
                  LIMIT ?2)"
                .to_string(),
            rfc3339_cutoff(now, VERIFY_OUTPUT_RETENTION_DAYS),
        ),
    ]
}

/// One retention pass over every table above, `batch` rows per statement. A table that fails is
/// logged and the next still runs. Answers what went, and how many write statements ran.
pub async fn sweep_in_batches(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    batch: i64,
    pause: std::time::Duration,
) -> (Swept, u64) {
    let mut swept = Swept::default();
    let mut statements = 0;
    for (table, sql, cutoff) in plan(now) {
        match in_batches(pool, sql, &cutoff, batch, pause).await {
            Ok((rows, ran)) => {
                statements += ran;
                match table {
                    "vcs_requests" => swept.vcs_requests = rows,
                    "devtime_findings" => swept.devtime_findings = rows,
                    "devtime_feedback" => swept.devtime_feedback = rows,
                    "task_claim_events" => swept.task_claim_events = rows,
                    "tree_transitions" => swept.tree_transitions = rows,
                    _ => swept.verify_output_tails = rows,
                }
            }
            Err(error) => tracing::warn!(%error, table, "retention: sweep failed"),
        }
    }
    (swept, statements)
}

/// The hourly sweep, called from the runs retention loop.
pub async fn sweep(pool: &SqlitePool, now: DateTime<Utc>) {
    let (swept, _) = sweep_in_batches(pool, now, PRUNE_BATCH, BATCH_PAUSE).await;
    if swept.total() > 0 {
        tracing::info!(
            ?swept,
            "retention: rows past their window removed or emptied"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::TempDb;

    const NOW: &str = "2026-12-12T12:00:00+00:00";
    const OLD: &str = "2026-01-01T00:00:00+00:00";
    const NEW: &str = "2026-12-11T00:00:00+00:00";

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(NOW)
            .unwrap()
            .with_timezone(&Utc)
    }

    async fn count(pool: &SqlitePool, table: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn vcs_row(pool: &SqlitePool, status: &str, created: &str) {
        sqlx::query(
            "INSERT INTO vcs_requests (op, args, project_id, project_root, repo_key, origin, status, created_at)
             VALUES ('merge', '{}', 'p', 'C:/repo', 'k', 'human', ?, ?)",
        )
        .bind(status)
        .bind(created)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn settled_vcs_requests_past_the_window_go_and_the_rest_stay() {
        let db = TempDb::new().await;
        vcs_row(&db.pool, "succeeded", OLD).await;
        vcs_row(&db.pool, "failed", OLD).await;
        vcs_row(&db.pool, "queued", OLD).await; // not settled: kept however old
        vcs_row(&db.pool, "succeeded", NEW).await;
        let (swept, _) =
            sweep_in_batches(&db.pool, now(), PRUNE_BATCH, std::time::Duration::ZERO).await;
        assert_eq!(swept.vcs_requests, 2);
        assert_eq!(count(&db.pool, "vcs_requests").await, 2);
        db.close().await;
    }

    #[tokio::test]
    async fn work_is_split_into_batches_of_the_given_size() {
        let db = TempDb::new().await;
        for _ in 0..7 {
            vcs_row(&db.pool, "succeeded", OLD).await;
        }
        let (swept, statements) =
            sweep_in_batches(&db.pool, now(), 3, std::time::Duration::ZERO).await;
        assert_eq!(swept.vcs_requests, 7);
        // 3 + 3 + 1 for vcs_requests, and one empty statement for each of the other five tables.
        assert_eq!(statements, 3 + 5);
        assert_eq!(count(&db.pool, "vcs_requests").await, 0);
        db.close().await;
    }

    #[tokio::test]
    async fn one_statement_never_exceeds_the_batch() {
        let db = TempDb::new().await;
        for _ in 0..5 {
            vcs_row(&db.pool, "succeeded", OLD).await;
        }
        let (rows, statements) = in_batches(
            &db.pool,
            plan(now()).remove(0).1,
            &rfc3339_cutoff(now(), VCS_REQUEST_RETENTION_DAYS),
            2,
            std::time::Duration::ZERO,
        )
        .await
        .unwrap();
        assert_eq!((rows, statements), (5, 3));
        db.close().await;
    }

    #[tokio::test]
    async fn events_transitions_and_devtime_rows_go_by_age() {
        let db = TempDb::new().await;
        let pool = &db.pool;
        sqlx::query(
            "INSERT INTO task_claims (id, project_id, task_key, kind, title, status, created_at)
             VALUES (1, 'p', 'k', 'declared', 't', 'open', ?)",
        )
        .bind(OLD)
        .execute(pool)
        .await
        .unwrap();
        for at in [OLD, OLD, NEW] {
            sqlx::query(
                "INSERT INTO task_claim_events (task_id, event, at) VALUES (1, 'created', ?)",
            )
            .bind(at)
            .execute(pool)
            .await
            .unwrap();
        }
        for (key, result, at) in [
            ("a", Some("done"), OLD),
            ("b", None, OLD), // no result yet: may be in flight, kept
            ("c", Some("done"), NEW),
        ] {
            sqlx::query(
                "INSERT INTO tree_transitions (node_id, transition, key, result, created_at)
                 VALUES ('n', 'launch', ?, ?, ?)",
            )
            .bind(key)
            .bind(result)
            .bind(at)
            .execute(pool)
            .await
            .unwrap();
        }
        for (key, marked) in [
            ("f-old", "2026-01-01T00:00:00.000Z"),
            ("f-new", "2026-12-11T00:00:00.000Z"),
        ] {
            sqlx::query(
                "INSERT INTO devtime_feedback (finding_key, rule_id, verdict, marked_at)
                 VALUES (?, 'r', 'ok', ?)",
            )
            .bind(key)
            .bind(marked)
            .execute(pool)
            .await
            .unwrap();
        }
        let (swept, _) =
            sweep_in_batches(pool, now(), PRUNE_BATCH, std::time::Duration::ZERO).await;
        assert_eq!(
            (
                swept.task_claim_events,
                swept.tree_transitions,
                swept.devtime_feedback
            ),
            (2, 1, 1)
        );
        assert_eq!(count(pool, "task_claim_events").await, 1);
        assert_eq!(count(pool, "tree_transitions").await, 2);
        assert_eq!(count(pool, "devtime_feedback").await, 1);
        db.close().await;
    }

    /// Ticket 1232: with every shared connection taken, the sweep still writes, so it never waits
    /// for the write lock while holding one of them.
    #[tokio::test]
    async fn the_sweep_writes_without_a_shared_connection() {
        let db = TempDb::new().await;
        let pool = crate::storage::open_split_for_test(
            &db.path().join("nucleos.db"),
            std::time::Duration::from_secs(5),
        )
        .await
        .unwrap();
        vcs_row(&pool, "succeeded", OLD).await;
        let mut held = Vec::new();
        for _ in 0..pool.options().get_max_connections() {
            held.push(pool.acquire().await.unwrap());
        }
        let swept = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            sweep_in_batches(&pool, now(), PRUNE_BATCH, std::time::Duration::ZERO),
        )
        .await
        .expect("the sweep asked the shared pool for a connection")
        .0;
        assert_eq!(swept.vcs_requests, 1);
        drop(held);
        crate::storage::close_pools(&pool).await;
        db.close().await;
    }

    #[tokio::test]
    async fn old_verify_output_is_emptied_and_the_row_stays() {
        let db = TempDb::new().await;
        for (finished, tail) in [(Some(OLD), "old"), (Some(NEW), "new"), (None, "running")] {
            sqlx::query(
                "INSERT INTO verify_runs (project_id, worktree, scope, origin, requested_by, argv,
                                          status, finished_at, output_tail)
                 VALUES ('p', 'w', 'full', 'job', 'gate', '[]', 'passed', ?, ?)",
            )
            .bind(finished)
            .bind(tail)
            .execute(&db.pool)
            .await
            .unwrap();
        }
        let (swept, _) =
            sweep_in_batches(&db.pool, now(), PRUNE_BATCH, std::time::Duration::ZERO).await;
        assert_eq!(swept.verify_output_tails, 1);
        assert_eq!(count(&db.pool, "verify_runs").await, 3);
        let kept: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM verify_runs WHERE output_tail IS NOT NULL")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(kept, 2);
        db.close().await;
    }
}
