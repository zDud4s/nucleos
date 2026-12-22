//! The triage rule `branch_dropped`: closes the open tree decisions whose branch was already dropped
//! from its job, whatever state that job is in.

use serde_json::Value;
use sqlx::SqlitePool;

use super::model::{Branch, Manifest};
use super::store;
use crate::spec_backlog::store::StoreError;
use crate::spec_backlog::triage_rules::{Reason, close_decision_by_rule};

const DROPPED: &str = "dropped";
const PARKED: &str = "parked";

/// Closes every open, never reopened `d-*` and `stale-park-*` decision whose branches are dropped.
/// A job that cannot be read leaves its decisions open. Returns how many rows it closed.
pub(crate) async fn close_dropped(pool: &SqlitePool, run_id: &str) -> Result<usize, StoreError> {
    type Row = (String, Option<String>, Option<String>, String);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, tree_id, node_id, question FROM decisions \
         WHERE status = 'open' AND reopened_at IS NULL \
         AND (id LIKE 'd-%' OR id LIKE 'stale-park-%') ORDER BY at, id",
    )
    .fetch_all(pool)
    .await?;
    let mut closed = 0;
    for (id, tree_id, node_id, question) in rows {
        let stale_tree = id.strip_prefix("stale-park-");
        let Some(job_id) = stale_tree.or(tree_id.as_deref()) else {
            continue;
        };
        let job = match store::load(pool, job_id).await {
            Ok(Some(job)) => job,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(job = job_id, %error, "could not read the job of a decision");
                continue;
            }
        };
        let dropped = if stale_tree.is_some() {
            stale_park_dropped(&job.manifest, &question)
        } else if node_id.as_deref() == Some(job.root_node_id.as_str()) {
            // A question on the root node is the job's own (its landing, its start): the root
            // branch is dropped once the root changed nothing, and the job still waits on it.
            false
        } else {
            decision_dropped(&job.manifest, &id, node_id.as_deref())
        };
        if dropped && close_decision_by_rule(pool, run_id, &id, Reason::BranchDropped).await? {
            closed += 1;
        }
    }
    Ok(closed)
}

/// Whether the decision has at least one branch, by its node or by the park naming it, and every
/// such branch is dropped.
fn decision_dropped(manifest: &Manifest, id: &str, node_id: Option<&str>) -> bool {
    let mine: Vec<&Branch> = manifest
        .branches
        .values()
        .filter(|branch| {
            (node_id.is_some() && branch.node_id.as_deref() == node_id)
                || branch
                    .park
                    .as_ref()
                    .and_then(|park| park.get("decision_id"))
                    .and_then(Value::as_str)
                    == Some(id)
        })
        .collect();
    !mine.is_empty() && mine.iter().all(|branch| branch.state == DROPPED)
}

/// A stale park has no node: its branches are the ones `park_heal` listed in the question. All of
/// them must be dropped and no branch of the job may be parked. Any other wording stays open.
fn stale_park_dropped(manifest: &Manifest, question: &str) -> bool {
    let Some(names) = question
        .split_once("has had only parked branches (")
        .and_then(|(_, rest)| rest.rsplit_once(") for over"))
        .map(|(names, _)| names)
    else {
        return false;
    };
    let all_dropped = names.split(", ").all(|name| {
        manifest
            .branches
            .values()
            .any(|branch| branch.name == name && branch.state == DROPPED)
    });
    all_dropped
        && manifest
            .branches
            .values()
            .all(|branch| branch.state != PARKED)
}

#[cfg(test)]
mod tests {
    use super::super::driver::tests::{Fixture, code_branch};
    use crate::spec_backlog::triage_rules::{reopen, run_rules};
    use crate::tree_job::model::JOB_TERMINAL_STATE;
    use crate::tree_job::store;
    use sqlx::SqlitePool;

    async fn raw_decision(pool: &SqlitePool, id: &str, tree: &str, node: Option<&str>, text: &str) {
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, origin, at, status) \
             VALUES (?, ?, ?, ?, 'agent', '2026-01-01T00:00:00Z', 'open')",
        )
        .bind(id)
        .bind(tree)
        .bind(node)
        .bind(text)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn row(pool: &SqlitePool, id: &str) -> (String, Option<String>, Option<String>) {
        sqlx::query_as("SELECT status, closed_reason, closed_by FROM decisions WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    fn stale(job: &str, names: &str) -> String {
        format!(
            "Tree {job} (goal) has had only parked branches ({names}) for over 24 hours; answer \
             their decisions, or drop the tree."
        )
    }

    #[tokio::test]
    async fn dropped_branch_closes_its_decisions_and_a_reopen_sticks() {
        let fx = Fixture::new().await;
        let job = "job-dropped";
        let branch = code_branch("a", "dropped", Some("node-a"));
        fx.seed_job(job, vec![branch], None).await;
        let pool = &fx.state.pool;
        // A terminal job is covered too.
        sqlx::query("UPDATE tree_jobs SET state = ? WHERE id = ?")
            .bind(JOB_TERMINAL_STATE)
            .bind(job)
            .execute(pool)
            .await
            .unwrap();
        let park = format!("stale-park-{job}");
        raw_decision(pool, "d-00000001", job, Some("node-a"), "Go on?").await;
        raw_decision(pool, &park, job, None, &stale(job, "a")).await;

        let report = run_rules(pool, false).await.unwrap();

        assert_eq!(report.closed.get("branch_dropped"), Some(&2));
        for id in ["d-00000001", park.as_str()] {
            assert_eq!(
                row(pool, id).await,
                (
                    "closed".to_owned(),
                    Some("branch_dropped".to_owned()),
                    Some("rule:branch_dropped".to_owned())
                )
            );
        }
        reopen(pool, "d-00000001", "owner").await.unwrap();
        run_rules(pool, false).await.unwrap();
        assert_eq!(row(pool, "d-00000001").await.0, "open");
    }

    #[tokio::test]
    async fn parked_branch_keeps_its_decisions_open() {
        let fx = Fixture::new().await;
        let job = "job-parked";
        let parked = code_branch("a", "parked", Some("node-a"));
        let dropped = code_branch("b", "dropped", None);
        fx.seed_job(job, vec![parked, dropped], None).await;
        let pool = &fx.state.pool;
        let park = format!("stale-park-{job}");
        raw_decision(pool, "d-00000002", job, Some("node-a"), "Go on?").await;
        raw_decision(pool, &park, job, None, &stale(job, "b")).await;

        run_rules(pool, false).await.unwrap();

        assert_eq!(row(pool, "d-00000002").await.0, "open");
        assert_eq!(row(pool, &park).await.0, "open");
    }

    #[tokio::test]
    async fn a_dropped_root_branch_keeps_the_root_question_open() {
        let fx = Fixture::new().await;
        let job = "job-root-land";
        fx.seed_job(job, vec![], None).await;
        let pool = &fx.state.pool;
        let root = store::load(pool, job).await.unwrap().unwrap().root_node_id;
        let mut root_branch = code_branch("root", "dropped", Some(&root));
        root_branch.paths.clear();
        let mut loaded = store::load(pool, job).await.unwrap().unwrap();
        loaded.manifest.branches.insert("root".into(), root_branch);
        store::update(pool, &loaded).await.unwrap();
        raw_decision(
            pool,
            "d-00000003",
            job,
            Some(&root),
            "The landing did not go through",
        )
        .await;

        run_rules(pool, false).await.unwrap();

        assert_eq!(
            row(pool, "d-00000003").await,
            ("open".to_owned(), None, None)
        );
    }
}
