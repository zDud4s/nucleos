//! The triage rule `orphan_decision`: closes an open tree decision (`d-*`) that no branch of its tree
//! is parked on any more, the case `tree_job::decisions::answer_dropping` refuses with "no branch is
//! parked on this decision". Anything it cannot prove (job, node or branch missing) leaves the row open.

use serde_json::Value;
use sqlx::SqlitePool;

use super::store::StoreError;
use super::triage_rules::{Reason, close_decision_by_rule};
use crate::tree_job::model::{JOB_TERMINAL_STATE, Manifest};
use crate::tree_job::store;

/// Closes every open, never reopened `d-*` decision of a tree that is finished or abandoned, or whose
/// branch (found by node, as `answer_dropping` does) is dropped, merged or parked on another decision.
/// A job that cannot be read leaves its decisions open. Returns how many rows it closed.
pub(super) async fn close_orphans(pool: &SqlitePool, run_id: &str) -> Result<usize, StoreError> {
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, tree_id, node_id FROM decisions \
         WHERE status = 'open' AND reopened_at IS NULL AND id LIKE 'd-%' \
         AND tree_id IS NOT NULL ORDER BY at, id",
    )
    .fetch_all(pool)
    .await?;
    let mut closed = 0;
    for (id, tree_id, node_id) in rows {
        let job = match store::load(pool, &tree_id).await {
            Ok(Some(job)) => job,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(job = %tree_id, %error, "could not read the job of a decision");
                continue;
            }
        };
        let orphan = job.state == JOB_TERMINAL_STATE
            || job.manifest.state == JOB_TERMINAL_STATE
            // A question on the root node is the job's own (its landing, its start): the root
            // branch is dropped once the root changed nothing, and the job still waits on it.
            || node_id.as_deref().is_some_and(|node| {
                node != job.root_node_id && branch_left(&job.manifest, node, &id)
            });
        if orphan && close_decision_by_rule(pool, run_id, &id, Reason::OrphanDecision).await? {
            closed += 1;
        }
    }
    Ok(closed)
}

/// Whether the branch of `node_id` exists and does not wait on decision `id`.
fn branch_left(manifest: &Manifest, node_id: &str, id: &str) -> bool {
    let Some(branch) = manifest
        .branches
        .values()
        .find(|branch| branch.node_id.as_deref() == Some(node_id))
    else {
        return false;
    };
    match branch.state.as_str() {
        "dropped" | "merged" => true,
        // A park record that names no decision proves nothing: only another decision's id does.
        "parked" => branch
            .park
            .as_ref()
            .and_then(|park| park.get("decision_id"))
            .and_then(Value::as_str)
            .is_some_and(|parked_on| parked_on != id),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use sqlx::SqlitePool;

    use crate::spec_backlog::triage_rules::{reopen, run_rules};
    use crate::tree_job::driver::tests::{Fixture, code_branch};
    use crate::tree_job::model::JOB_TERMINAL_STATE;

    const ID: &str = "d-0000a001";

    async fn decision(pool: &SqlitePool, job: &str) {
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, origin, at, status) \
             VALUES (?, ?, 'node-a', 'Go on?', 'agent', '2026-01-01T00:00:00Z', 'open')",
        )
        .bind(ID)
        .bind(job)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn row(pool: &SqlitePool) -> (String, Option<String>, Option<String>) {
        sqlx::query_as("SELECT status, closed_reason, closed_by FROM decisions WHERE id = ?")
            .bind(ID)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_merged_branch_closes_its_decision() {
        let fx = Fixture::new().await;
        let pool = &fx.state.pool;
        // A live sibling keeps the job itself running.
        let live = code_branch("b", "building", Some("node-b"));
        fx.seed_job(
            "job-o1",
            vec![code_branch("a", "merged", Some("node-a")), live],
            None,
        )
        .await;
        decision(pool, "job-o1").await;

        let report = run_rules(pool, false).await.unwrap();

        assert_eq!(report.closed.get("orphan_decision"), Some(&1));
        assert_eq!(
            row(pool).await,
            (
                "closed".to_owned(),
                Some("orphan_decision".to_owned()),
                Some("rule:orphan_decision".to_owned())
            )
        );
    }

    #[tokio::test]
    async fn a_branch_parked_on_it_keeps_the_decision_open() {
        let fx = Fixture::new().await;
        let pool = &fx.state.pool;
        let mut parked = code_branch("a", "parked", Some("node-a"));
        parked.park = Some(serde_json::json!({ "decision_id": ID }));
        fx.seed_job("job-o2", vec![parked], None).await;
        decision(pool, "job-o2").await;

        run_rules(pool, false).await.unwrap();

        assert_eq!(row(pool).await.0, "open");
    }

    #[tokio::test]
    async fn a_branch_parked_on_another_decision_closes_it() {
        let fx = Fixture::new().await;
        let pool = &fx.state.pool;
        let mut parked = code_branch("a", "parked", Some("node-a"));
        parked.park = Some(serde_json::json!({ "decision_id": "d-other" }));
        fx.seed_job("job-o3", vec![parked], None).await;
        decision(pool, "job-o3").await;

        run_rules(pool, false).await.unwrap();

        assert_eq!(row(pool).await.0, "closed");
    }

    #[tokio::test]
    async fn a_parked_branch_with_no_recorded_decision_keeps_it_open() {
        let fx = Fixture::new().await;
        let pool = &fx.state.pool;
        fx.seed_job(
            "job-o6",
            vec![code_branch("a", "parked", Some("node-a"))],
            None,
        )
        .await;
        decision(pool, "job-o6").await;

        run_rules(pool, false).await.unwrap();

        assert_eq!(row(pool).await.0, "open");
    }

    #[tokio::test]
    async fn a_finished_tree_closes_its_decision() {
        let fx = Fixture::new().await;
        let pool = &fx.state.pool;
        let mut parked = code_branch("a", "parked", Some("node-a"));
        parked.park = Some(serde_json::json!({ "decision_id": ID }));
        fx.seed_job("job-o4", vec![parked], None).await;
        sqlx::query("UPDATE tree_jobs SET state = ? WHERE id = 'job-o4'")
            .bind(JOB_TERMINAL_STATE)
            .execute(pool)
            .await
            .unwrap();
        decision(pool, "job-o4").await;

        run_rules(pool, false).await.unwrap();

        assert_eq!(row(pool).await.0, "closed");
    }

    #[tokio::test]
    async fn a_reopened_decision_is_not_closed_again() {
        let fx = Fixture::new().await;
        let pool = &fx.state.pool;
        let live = code_branch("b", "building", Some("node-b"));
        fx.seed_job(
            "job-o5",
            vec![code_branch("a", "merged", Some("node-a")), live],
            None,
        )
        .await;
        decision(pool, "job-o5").await;
        run_rules(pool, false).await.unwrap();
        reopen(pool, ID, "owner").await.unwrap();

        let report = run_rules(pool, false).await.unwrap();

        assert_eq!(report.closed.get("orphan_decision"), None);
        assert_eq!(row(pool).await.0, "open");
    }
}
