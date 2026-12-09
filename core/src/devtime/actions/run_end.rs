//! The app side of the run-end seam (`state::DEVTIME_RUN_END`): once a routed run has ended with
//! nothing else to say to the router, report what its session's attempt marks verified.
//!
//! Marks are written by the periodic rules pass, not by the run: a session not yet ingested has none
//! and nothing is sent.

use std::sync::Arc;

use sqlx::SqlitePool;

use super::router_outcome::report_for_run;
use crate::devtime::store::session_attempt_verified;
use crate::models::route_advice::{Outcome, Router, report_detached};

/// Registers the report. Called once by the daemon at startup; a second call keeps the first.
pub fn install() {
    let _ = crate::state::DEVTIME_RUN_END.set(run_end);
}

/// Detached: the run's handoff never waits for the marks read or for the router.
fn run_end(pool: SqlitePool, router: Arc<Router>, session_id: String, decision_id: String) {
    tokio::spawn(async move {
        match verdict(&pool, &session_id, &decision_id).await {
            Ok(Some((id, outcome))) => report_detached(router, id, outcome),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, session = %session_id, "devtime: could not read the run's marks")
            }
        }
    });
}

/// What the session's marks say about the decision, `None` when nothing was measured.
async fn verdict(
    pool: &SqlitePool,
    session_id: &str,
    decision_id: &str,
) -> sqlx::Result<Option<(String, Outcome)>> {
    let marks = session_attempt_verified(pool, session_id).await?;
    Ok(report_for_run(Some(decision_id), &marks))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn mark(pool: &SqlitePool, attempt: &str, session: &str, verified: &str) {
        sqlx::query(
            "INSERT INTO devtime_attempt_marks (attempt_id, session_id, verified, rules_version) \
             VALUES (?, ?, ?, 'v')",
        )
        .bind(attempt)
        .bind(session)
        .bind(verified)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn only_the_sessions_own_measured_marks_are_reported() {
        let pool = crate::testdb::fresh_pool().await;
        assert_eq!(verdict(&pool, "s1", "rt_1").await.unwrap(), None);

        mark(&pool, "a1", "s1", "not_measured").await;
        mark(&pool, "a2", "other", "failed").await;
        assert_eq!(verdict(&pool, "s1", "rt_1").await.unwrap(), None);

        mark(&pool, "a3", "s1", "passed").await;
        assert_eq!(
            verdict(&pool, "s1", "rt_1").await.unwrap(),
            Some(("rt_1".to_string(), Outcome::Pass))
        );
    }
}
