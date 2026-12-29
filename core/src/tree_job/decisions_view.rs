//! The open decisions of a tree as `GET /trees/{id}` shows them: each parked branch's question put
//! into the manifest, and the tree's open decisions as a list.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::http::{Refusal, refuse};
use super::model::Branch;
use super::store::TreeJob;

/// The words of a park question asked after a node's run ended again and again (`wrap.rs`'s
/// relaunch chains): beside such a question the status shows how the last run ended.
const ENDED_IN_A_ROW: &str = "times in a row";

/// How the last run of node `node_id` ended: `{run_id, status, exit_code, completed_at}` of the
/// run `work_nodes.run_id` names. The runs table keeps no end reason, so the status and the exit
/// code are what there is. Null when the node names no run or the run is not found; best effort.
async fn last_run_of(pool: &sqlx::SqlitePool, node_id: &str) -> Value {
    let run_id: Option<Option<String>> =
        match sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
            .bind(node_id)
            .fetch_optional(pool)
            .await
        {
            Ok(run_id) => run_id,
            Err(error) => {
                tracing::warn!(node = node_id, %error, "could not read the node's last run");
                return Value::Null;
            }
        };
    let Some(run_id) = run_id.flatten().and_then(|id| id.parse::<i64>().ok()) else {
        return Value::Null;
    };
    let run: Option<(String, Option<i64>, Option<String>)> = match sqlx::query_as(
        "SELECT status, exit_code, completed_at FROM runs WHERE id = ?",
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await
    {
        Ok(run) => run,
        Err(error) => {
            tracing::warn!(node = node_id, run_id, %error, "could not read the node's last run");
            return Value::Null;
        }
    };
    match run {
        Some((status, exit_code, completed_at)) => json!({
            "run_id": run_id,
            "status": status,
            "exit_code": exit_code,
            "completed_at": completed_at,
        }),
        None => Value::Null,
    }
}

/// Puts each parked branch's question, read from the decisions table, into `manifest` (the
/// serialized `job.manifest`) as `park.question`, with `park.last_run` beside a question asked after
/// repeated ends, and answers the tree's open decisions as `[{id, branch, node_id, question}]`. The
/// branch of a decision is the one parked on it, else the one its node is bound to, else null. A
/// branch queued for a slot has its answer already and gets no question.
pub(super) async fn decisions_view(
    pool: &sqlx::SqlitePool,
    job: &TreeJob,
    manifest: &mut Value,
) -> Result<Value, Refusal> {
    let decisions = crate::tree_job::decisions::for_tree(pool, &job.id)
        .await
        .map_err(|error| refuse(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    let parked_on = |branch: &Branch| {
        branch
            .park
            .as_ref()
            .and_then(|park| park.get("decision_id"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    for (name, branch) in &job.manifest.branches {
        if super::resume_queue::is_queued(branch) {
            continue;
        }
        let Some(decision_id) = parked_on(branch) else {
            continue;
        };
        let Some(decision) = decisions.iter().find(|decision| decision.id == decision_id) else {
            continue;
        };
        let last_run = match branch.node_id.as_deref() {
            Some(node) if decision.question.contains(ENDED_IN_A_ROW) => {
                Some(last_run_of(pool, node).await)
            }
            _ => None,
        };
        let Some(park) = manifest
            .get_mut("branches")
            .and_then(|branches| branches.get_mut(name.as_str()))
            .and_then(|branch| branch.get_mut("park"))
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        park.insert("question".to_owned(), json!(decision.question));
        if let Some(last_run) = last_run {
            park.insert("last_run".to_owned(), last_run);
        }
    }
    let open = decisions
        .iter()
        .filter(|decision| decision.status == crate::tree_job::decisions::STATUS_OPEN)
        .map(|decision| {
            let parked = job
                .manifest
                .branches
                .iter()
                .find(|(_, branch)| parked_on(branch).as_deref() == Some(decision.id.as_str()));
            let bound = || {
                job.manifest.branches.iter().find(|(_, branch)| {
                    decision.node_id.is_some() && branch.node_id == decision.node_id
                })
            };
            let branch = parked.or_else(bound).map(|(name, _)| name.clone());
            json!({
                "id": decision.id,
                "branch": branch,
                "node_id": decision.node_id,
                "question": decision.question,
            })
        })
        .collect::<Vec<_>>();
    Ok(json!(open))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::driver::tests::{Fixture, code_branch};

    #[tokio::test]
    async fn a_branch_queued_for_a_slot_gets_no_park_question() {
        const JOB: &str = "view-job";
        let fx = Fixture::new().await;
        fx.seed_job(
            JOB,
            vec![code_branch("api", "parked", Some("view-api"))],
            None,
        )
        .await;
        let asked =
            crate::tree_job::decisions::ask_pending(&fx.state.pool, JOB, "view-api", "which way?")
                .await
                .unwrap();
        let mut job = fx.job(JOB).await;
        job.manifest.branches.get_mut("api").unwrap().park = Some(json!({
            "prev_state": "building",
            "decision_id": asked.id,
            "queued_resume": { "text": "go", "origin": "owner", "queued_at": "t1" },
        }));
        let mut manifest = serde_json::to_value(&job.manifest).unwrap();

        let view = decisions_view(&fx.state.pool, &job, &mut manifest).await;

        assert!(view.is_ok());
        let park = &manifest["branches"]["api"]["park"];
        assert!(park.get("question").is_none(), "{park:?}");
    }
}
