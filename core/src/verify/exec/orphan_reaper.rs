//! Orphan reaper: ends the `running` rows no task of the executor owns.

use std::time::Duration;

use super::{Executor, HARD_DEADLINE_GRACE, verify_runs};
use crate::execution::job::recorded::{Watch, record_on};

impl Executor {
    /// Ends every `running` row no task of this executor owns (its task panicked or was lost, or a
    /// restart left it): back to the queue, or `errored` (never `failed`) once it has been
    /// interrupted `MAX_INTERRUPTIONS` times. Returns how many rows it touched.
    pub(super) async fn reap_orphans(&self) -> sqlx::Result<u64> {
        // Rows first, then the live set: a row seen `running` was claimed after its id entered
        // `live`, and leaves it only once terminal, so nothing healthy is reaped.
        let running: Vec<(i64, Option<String>, i64)> = sqlx::query_as(
            "SELECT id, started_at, timeout_ms FROM verify_runs WHERE status = 'running'",
        )
        .fetch_all(&self.pool)
        .await?;
        let orphans: Vec<(i64, Option<String>, i64)> = {
            let state = self.lock();
            running
                .into_iter()
                .filter(|(id, _, _)| !state.live.contains(id))
                .collect()
        };
        let now_at = chrono::Utc::now();
        let now = now_at.to_rfc3339();
        let mut touched = 0;
        for (id, started_at, timeout_ms) in orphans {
            // A unit that is not live and whose own timeout plus the hard deadline (twice the
            // grace, to be sure) is long past already ran to its end; its result was lost, so it
            // cannot be run again as if it were interrupted: it is `errored`, never requeued.
            let timeout_ms = if timeout_ms > 0 {
                u64::try_from(timeout_ms).unwrap_or(u64::MAX)
            } else {
                self.limits.unit_timeout_seconds().saturating_mul(1000)
            };
            let started = started_at
                .as_deref()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|t| t.with_timezone(&chrono::Utc));
            if let Some(started) = started {
                let budget = Duration::from_millis(timeout_ms)
                    .saturating_add(HARD_DEADLINE_GRACE.saturating_mul(2));
                let elapsed = (now_at - started).to_std().unwrap_or_default();
                if elapsed > budget {
                    let query = sqlx::query(
                        "UPDATE verify_runs SET status = 'errored', finished_at = ?, \
                         duration_ms = ?, output_tail = ?, interruptions = interruptions + 1 \
                         WHERE id = ? AND status = 'running'",
                    )
                    .bind(&now)
                    .bind(i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
                    .bind("orphaned: still running long past its timeout; the result was lost")
                    .bind(id);
                    let watch = Watch::verify_run(id);
                    touched += record_on(&self.writes(), watch, "orphaned", query)
                        .await?
                        .rows_affected();
                    continue;
                }
            }
            let give_up = sqlx::query(
                "UPDATE verify_runs SET status = 'errored', finished_at = ?, output_tail = ?, \
                 interruptions = interruptions + 1 \
                 WHERE id = ? AND status = 'running' AND interruptions + 1 >= ?",
            )
            .bind(&now)
            .bind("orphaned: no process or task owned this unit")
            .bind(id)
            .bind(verify_runs::MAX_INTERRUPTIONS);
            let watch = Watch::verify_run(id);
            let given_up = record_on(&self.writes(), watch, "interrupted_too_often", give_up)
                .await?
                .rows_affected();
            // Back to the queue, not to the machine: the unit waits its turn under the global cap.
            let requeue = sqlx::query(
                "UPDATE verify_runs SET status = 'queued', started_at = NULL, \
                 interruptions = interruptions + 1 WHERE id = ? AND status = 'running'",
            )
            .bind(id);
            let watch = Watch::verify_run(id);
            let requeued = record_on(&self.writes(), watch, "interrupted", requeue)
                .await?
                .rows_affected();
            if given_up > 0 {
                tracing::warn!(
                    id,
                    "verify executor: orphaned unit given up (interrupted too often)"
                );
            }
            if requeued > 0 {
                tracing::warn!(
                    id,
                    "verify executor: orphaned unit requeued; it waits its turn under the cap"
                );
            }
            touched += given_up + requeued;
        }
        if touched > 0 {
            self.wake.notify_one();
        }
        Ok(touched)
    }
}
