//! Parks nobody can answer.
//!
//! 1. **Orphan park.** A branch parked from `green` records its decision (`park.decision_id`); only
//!    an answer to that decision resumes it, and `branch_step` ignores `parked`. If the decision was
//!    closed another way, [`heal_orphans`] puts the branch back to `green` so the driver merges it.
//!    A park with no `decision_id` is manual and left alone; only `green` is healed, since any
//!    other state would need its node launched again.
//! 2. **A tree that only waits.** A job whose unfinished branches are all parked, unchanged for
//!    [`STALE_PARK_SECS`], gets exactly one ownerless decision (`stale-park-<job>`, insert-or-ignore,
//!    so it is never asked twice). Nothing is closed for it.

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use super::decisions;
use super::driver::persist;
use super::engine::apply_transition;
use super::model::{Branch, JOB_TERMINAL_STATE};
use super::relaunch::{ReviveError, revive_orphan};
use super::store::TreeJob;
use crate::state::AppState;

/// A job whose unfinished branches are all parked and that has not changed for this long is asked
/// about.
pub(super) const STALE_PARK_SECS: i64 = 24 * 60 * 60;

/// The decision `branch` is parked on when it was parked from `green`, else `None`.
fn green_park_decision(branch: &Branch) -> Option<String> {
    if branch.state != "parked" {
        return None;
    }
    let park = branch.park.as_ref()?;
    if park.get("prev_state")?.as_str()? != "green" {
        return None;
    }
    Some(park.get("decision_id")?.as_str()?.to_owned())
}

/// Whether every unfinished branch of `job` is parked, at least one is, and the job has not changed
/// for [`STALE_PARK_SECS`] at `now`.
fn only_parked_for_long(job: &TreeJob, now: DateTime<Utc>) -> bool {
    if job.state == JOB_TERMINAL_STATE {
        return false;
    }
    let finished = |branch: &Branch| matches!(branch.state.as_str(), "merged" | "dropped" | "done");
    let branches = job.manifest.branches.values();
    let any_parked = branches.clone().any(|b| b.state == "parked");
    if !any_parked
        || !branches
            .filter(|b| !finished(b))
            .all(|b| b.state == "parked")
    {
        return false;
    }
    DateTime::parse_from_rfc3339(&job.updated_at)
        .is_ok_and(|at| now - at.with_timezone(&Utc) >= chrono::Duration::seconds(STALE_PARK_SECS))
}

/// Both sweeps, fail-open: a failure is logged and the pass goes on.
pub(super) async fn sweep(state: &AppState, job: &mut TreeJob) {
    if let Err(error) = heal_orphans(&state.pool, job).await {
        tracing::warn!(job = %job.id, %error, "tree driver could not heal an orphan park");
    }
    if let Err(error) = heal_workless(state, job).await {
        tracing::warn!(job = %job.id, %error, "tree driver could not heal a branch with no run");
    }
    if let Err(error) = surface_stale(&state.pool, job, Utc::now()).await {
        tracing::warn!(job = %job.id, %error, "tree driver could not surface a stale park");
    }
}

/// Resumes to `green` every branch parked from it whose decision is closed. Returns how many.
pub(super) async fn heal_orphans(pool: &SqlitePool, job: &mut TreeJob) -> Result<usize, String> {
    let candidates: Vec<(String, String)> = job
        .manifest
        .branches
        .iter()
        .filter_map(|(name, branch)| green_park_decision(branch).map(|id| (name.clone(), id)))
        .collect();
    let mut healed = 0;
    for (name, decision_id) in candidates {
        let found = decisions::get(pool, &decision_id)
            .await
            .map_err(|e| e.to_string())?;
        // A row that is not there is left alone: only a decision closed another way is an orphan.
        if found.is_none_or(|d| d.status == decisions::STATUS_OPEN) {
            continue;
        }
        let Some(branch) = job.manifest.branches.get_mut(&name) else {
            continue;
        };
        if apply_transition(branch, "green").is_err() {
            continue;
        }
        branch.park = None;
        healed += 1;
        let line = format!(
            "{}: branch {name} was parked on decision {decision_id}, which is closed: resumed as green",
            job.goal
        );
        if let Err(error) = crate::feed::append(
            pool,
            job.project_id.as_deref(),
            "work_tree_parked",
            &line,
            None,
            None,
        )
        .await
        {
            tracing::warn!(job = %job.id, %error, "could not announce a healed park");
        }
    }
    if healed > 0 {
        persist(pool, job).await?;
    }
    Ok(healed)
}

/// Starts again every `fixing`/`building` branch whose node has no run at all and is not
/// `running` (ticket #397): the watchdog only looks at `running` nodes and `at_work` waits for a run
/// that never comes, so a node closed or failed before its run began stalled the branch for good. The
/// key `heal-<node>` replays, so a tick never launches twice. A start that fails parks the branch
/// with the reason. Returns how many branches were touched.
pub(super) async fn heal_workless(state: &AppState, job: &mut TreeJob) -> Result<usize, String> {
    let pool = &state.pool;
    let candidates: Vec<String> = job
        .manifest
        .branches
        .values()
        .filter(|b| matches!(b.state.as_str(), "fixing" | "building"))
        .filter_map(|b| b.node_id.clone())
        .collect();
    let mut touched = 0;
    for node in candidates {
        let row: Option<(Option<String>, String)> =
            sqlx::query_as("SELECT run_id, status FROM work_nodes WHERE id = ?")
                .bind(&node)
                .fetch_optional(pool)
                .await
                .map_err(|e| e.to_string())?;
        // A `running` node with no run is the watchdog's (it waits out a launch in flight).
        let Some((None, status)) = row else { continue };
        if status == "running" {
            continue;
        }
        let key = format!("heal-{node}");
        match revive_orphan(state, &job.id, &node, &key, None).await {
            Ok(_) => {}
            Err(ReviveError::Refused(_)) => continue,
            Err(error) => {
                let question = format!(
                    "node {node} has no run and could not be started again: {error}; how should it go on?"
                );
                decisions::park_or_ask(pool, &job.id, &node, &question)
                    .await
                    .map_err(|e| e.to_string())?;
                // The park is stored: read it back so the pass does not write the old state over it.
                if let Some(fresh) = super::store::load(pool, &job.id)
                    .await
                    .map_err(|e| e.to_string())?
                {
                    *job = fresh;
                }
            }
        }
        touched += 1;
    }
    Ok(touched)
}

/// Opens the one `stale-park-<job>` decision when the job only waits on parks and the decisions
/// under them are the owner's (`stale_rollup`). `true` when this call is the one that opened it.
pub(super) async fn surface_stale(
    pool: &SqlitePool,
    job: &TreeJob,
    now: DateTime<Utc>,
) -> Result<bool, String> {
    if !only_parked_for_long(job, now) {
        return Ok(false);
    }
    let parked: Vec<&str> = job
        .manifest
        .branches
        .values()
        .filter(|b| b.state == "parked")
        .map(|b| b.name.as_str())
        .collect();
    let id = format!("stale-park-{}", job.id);
    let question = format!(
        "Tree {} ({}) has had only parked branches ({}) for over {} hours; answer their decisions, or drop the tree.",
        job.id,
        job.goal,
        parked.join(", "),
        STALE_PARK_SECS / 3600
    );
    let existed = decisions::get(pool, &id)
        .await
        .map_err(|e| e.to_string())?
        .is_some();
    if existed {
        return Ok(false);
    }
    // The rollup is the owner's only when what is under it is: decisions the tree can still answer
    // itself (a decision run to come or in flight) are given their turn first.
    if !super::stale_rollup::owner_needed(pool, job).await? {
        return Ok(false);
    }
    decisions::ask_ownerless(pool, &id, &question)
        .await
        .map_err(|e| e.to_string())?;
    // Structured cause, so the triage rules never read this question's text and `tree_id` is filled.
    crate::spec_backlog::triage_rules::set_cause(
        pool,
        &id,
        &crate::spec_backlog::triage_rules::Cause::StalePark {
            tree: job.id.clone(),
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::decisions;
    use super::super::driver::tests::{Fixture, code_branch};
    use super::*;

    const JOB: &str = "heal-job";

    fn parked_from(state: &str, decision: Option<&str>) -> Branch {
        let mut branch = code_branch("api", "parked", Some("api-node"));
        branch.park = Some(match decision {
            Some(id) => json!({ "prev_state": state, "decision_id": id }),
            None => json!({ "prev_state": state }),
        });
        branch
    }

    #[test]
    fn only_a_green_park_with_a_decision_is_a_candidate() {
        assert_eq!(
            green_park_decision(&parked_from("green", Some("d-1"))).as_deref(),
            Some("d-1")
        );
        assert_eq!(green_park_decision(&parked_from("green", None)), None);
        assert_eq!(
            green_park_decision(&parked_from("building", Some("d-1"))),
            None
        );
        let mut green = parked_from("green", Some("d-1"));
        green.state = "green".to_owned();
        assert_eq!(green_park_decision(&green), None);
    }

    async fn seeded(fx: &Fixture, branch: Branch) -> TreeJob {
        fx.seed_job(JOB, vec![branch], None).await;
        fx.job(JOB).await
    }

    #[tokio::test]
    async fn a_green_park_whose_decision_is_closed_is_resumed_as_green() {
        let fx = Fixture::new().await;
        let mut job = seeded(&fx, parked_from("green", Some("d-gone"))).await;
        // A decision row that is not there is not an orphan: it is left parked.
        assert_eq!(heal_orphans(&fx.state.pool, &mut job).await.unwrap(), 0);
        decisions::ask_ownerless(&fx.state.pool, "d-gone", "q?")
            .await
            .unwrap();
        decisions::mark_obsolete(&fx.state.pool, "d-gone", "test")
            .await
            .unwrap();
        let healed = heal_orphans(&fx.state.pool, &mut job).await.unwrap();
        assert_eq!(healed, 1);
        let stored = fx.branch(JOB, "api").await;
        assert_eq!(stored.state, "green");
        assert!(stored.park.is_none());
    }

    #[tokio::test]
    async fn a_green_park_with_an_open_decision_or_no_decision_stays_parked() {
        let fx = Fixture::new().await;
        let mut job = seeded(&fx, parked_from("green", None)).await;
        assert_eq!(heal_orphans(&fx.state.pool, &mut job).await.unwrap(), 0);
        assert_eq!(fx.branch(JOB, "api").await.state, "parked");

        let open = decisions::ask_ownerless(&fx.state.pool, "d-open", "q?")
            .await
            .unwrap();
        job.manifest.branches.get_mut("api").unwrap().park =
            Some(json!({ "prev_state": "green", "decision_id": open.id }));
        assert_eq!(heal_orphans(&fx.state.pool, &mut job).await.unwrap(), 0);
        assert_eq!(fx.branch(JOB, "api").await.state, "parked");

        // Once that decision is closed another way, the park is an orphan.
        decisions::mark_obsolete(&fx.state.pool, "d-open", "test")
            .await
            .unwrap();
        assert_eq!(heal_orphans(&fx.state.pool, &mut job).await.unwrap(), 1);
        assert_eq!(fx.branch(JOB, "api").await.state, "green");
    }

    #[tokio::test]
    async fn a_tree_that_only_waits_on_parks_is_asked_about_once() {
        let fx = Fixture::new().await;
        let mut job = seeded(&fx, parked_from("green", Some("d-open"))).await;
        // The fixture's stamp is old: make the job look just changed.
        job.updated_at = Utc::now().to_rfc3339();
        let late = Utc::now() + chrono::Duration::seconds(STALE_PARK_SECS + 60);
        // Not old enough yet.
        assert!(
            !surface_stale(&fx.state.pool, &job, Utc::now())
                .await
                .unwrap()
        );
        assert!(surface_stale(&fx.state.pool, &job, late).await.unwrap());
        assert!(!surface_stale(&fx.state.pool, &job, late).await.unwrap());
        let ask = decisions::get(&fx.state.pool, &format!("stale-park-{JOB}"))
            .await
            .unwrap()
            .expect("the decision is stored");
        assert_eq!(ask.status, decisions::STATUS_OPEN);
        assert!(ask.question.contains("api"), "{}", ask.question);
    }

    #[tokio::test]
    async fn a_fixing_branch_whose_node_has_no_run_is_parked_when_it_cannot_be_started() {
        let fx = Fixture::new().await;
        let mut job = seeded(&fx, code_branch("api", "fixing", Some("api-node"))).await;
        fx.add_node(JOB, "api-node", "leaf").await;
        sqlx::query("UPDATE work_nodes SET status = 'failed' WHERE id = 'api-node'")
            .execute(&fx.state.pool)
            .await
            .unwrap();
        // No launch was stored, so the start fails and the branch is parked with the reason.
        assert_eq!(heal_workless(&fx.state, &mut job).await.unwrap(), 1);
        let stored = fx.branch(JOB, "api").await;
        assert_eq!(stored.state, "parked");
        assert!(stored.park.is_some());
        // A parked branch is not touched again.
        let mut job = fx.job(JOB).await;
        assert_eq!(heal_workless(&fx.state, &mut job).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_running_node_with_no_run_is_left_to_the_watchdog() {
        let fx = Fixture::new().await;
        let mut job = seeded(&fx, code_branch("api", "building", Some("api-node"))).await;
        fx.add_node(JOB, "api-node", "leaf").await;
        assert_eq!(heal_workless(&fx.state, &mut job).await.unwrap(), 0);
        assert_eq!(fx.branch(JOB, "api").await.state, "building");
    }

    #[tokio::test]
    async fn a_tree_with_work_still_running_is_not_asked_about() {
        let fx = Fixture::new().await;
        fx.seed_job(
            JOB,
            vec![
                parked_from("green", Some("d-open")),
                code_branch("web", "building", Some("web-node")),
            ],
            None,
        )
        .await;
        let job = fx.job(JOB).await;
        let late = Utc::now() + chrono::Duration::seconds(STALE_PARK_SECS + 60);
        assert!(!surface_stale(&fx.state.pool, &job, late).await.unwrap());
    }
}
