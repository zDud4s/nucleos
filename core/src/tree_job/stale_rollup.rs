//! The stale-park rollup is the owner's only when the decisions under it are.
//!
//! `park_heal::surface_stale` opens one ownerless `stale-park-<job>` question when a job has had
//! only parked branches for 24 hours. Every parked branch already has its own decision, and the
//! decision runs (`auto_default::decision_run_tick`) work through them. So before the owner is told
//! about the rollup, each parked branch is looked at:
//!
//! - **Pending**: its open decision is still in the hands of the tree (a decision run is not yet
//!   started, or in flight, and the caps and the flag allow it).
//! - **Owner-bound**: nothing but the owner can move it (an owner-only kind, a failed or `OWNER`
//!   run, the caps spent, a manual park, or a decision that is gone or closed).
//! - **Neutral**: it waits for a sibling (`waits_for`); the sibling carries its own standing.
//!
//! The rollup goes to the owner only when some branch is owner-bound and none is still pending.
//!
//! An ordinary open decision with no decision run recorded is not pending for ever: once it is older
//! than `UNANSWERED_GRACE_SECS` (5 minutes) it becomes owner-bound, so the launching session is
//! woken even when decision runs are off (`past_grace` is the age test). A decision whose run is
//! still live stays pending regardless of its age.

use sqlx::SqlitePool;

use super::auto_default::{RUN_FAILED, RUN_OWNER, run_recorded, runs_spent};
use super::auto_resolve::{self, Verdict};
use super::decision_kind;
use super::decisions;
use super::model::Branch;
use super::store::TreeJob;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Standing {
    Pending,
    OwnerBound,
    Neutral,
}

/// How long an open decision may wait with no decision run recorded before nobody is assumed to be
/// coming for it (runs disabled, or one that never started): then it is the owner's.
pub(super) const UNANSWERED_GRACE_SECS: i64 = 300;

/// PURE: whether a decision opened at `at` (RFC 3339) has gone `UNANSWERED_GRACE_SECS` by `now`.
pub(super) fn past_grace(at: &str, now: chrono::DateTime<chrono::Utc>) -> bool {
    chrono::DateTime::parse_from_rfc3339(at).is_ok_and(|at| {
        now - at.with_timezone(&chrono::Utc) >= chrono::Duration::seconds(UNANSWERED_GRACE_SECS)
    })
}

/// PURE: the standing of a branch whose decision is open. `run` is the recorded decision-run
/// result (`None`: no run yet); `resolvable` whether the flag, the kind and the caps still allow
/// one; `aged` whether the decision is past `UNANSWERED_GRACE_SECS`.
pub(super) fn standing_of_open(run: Option<&str>, resolvable: bool, aged: bool) -> Standing {
    match run {
        // Failed, said OWNER, or reserved and never stored: the owner keeps it.
        Some("") | Some(RUN_FAILED) | Some(RUN_OWNER) => Standing::OwnerBound,
        // A run id: in flight, its answer is about to land.
        Some(_) => Standing::Pending,
        // No run yet: the tree's own only while one may still start and the grace has not run out.
        None if resolvable && !aged => Standing::Pending,
        None => Standing::OwnerBound,
    }
}

/// PURE: the rollup is the owner's when something is owner-bound and nothing is pending.
pub(super) fn rollup_needed(standings: &[Standing]) -> bool {
    !standings.contains(&Standing::Pending) && standings.contains(&Standing::OwnerBound)
}

/// PURE: the standing of a branch parked on a `waits_for`: neutral while it can still end by
/// itself, owner-bound when its sibling is parked or the wait is older than 24 hours.
fn waits_for_standing(
    manifest: &super::model::Manifest,
    branch: &Branch,
    now: chrono::DateTime<chrono::Utc>,
) -> Standing {
    if super::waits_for::wait_is_stuck(manifest, branch, now) {
        Standing::OwnerBound
    } else {
        Standing::Neutral
    }
}

async fn standing_of(
    pool: &SqlitePool,
    job: &TreeJob,
    branch: &Branch,
) -> Result<Standing, String> {
    let park = branch.park.as_ref();
    if park
        .and_then(|park| park.get(super::waits_for::PARK_KEY))
        .is_some()
    {
        // A wait is neutral only while its sibling is live and the wait is young.
        return Ok(waits_for_standing(
            &job.manifest,
            branch,
            chrono::Utc::now(),
        ));
    }
    let Some(decision_id) = park
        .and_then(|park| park.get("decision_id"))
        .and_then(serde_json::Value::as_str)
    else {
        return Ok(Standing::OwnerBound);
    };
    let decision = decisions::get(pool, decision_id)
        .await
        .map_err(|e| e.to_string())?;
    let Some(decision) = decision.filter(|d| d.status == decisions::STATUS_OPEN) else {
        return Ok(Standing::OwnerBound);
    };
    let Some(node_id) = decision.node_id.as_deref() else {
        return Ok(Standing::OwnerBound);
    };
    let run = run_recorded(pool, node_id, &decision.id)
        .await
        .map_err(|e| e.to_string())?;
    let config = auto_resolve::Config::load(&job.manifest.project_root);
    let node_spent = runs_spent(pool, "node_id", node_id)
        .await
        .map_err(|e| e.to_string())?;
    let job_spent = runs_spent(pool, "tree_id", &job.id)
        .await
        .map_err(|e| e.to_string())?;
    let kind = decision_kind::kind_of(&decision.question);
    let resolvable =
        auto_resolve::verdict(&config, kind, node_spent, job_spent) == Verdict::Resolve;
    let aged = past_grace(&decision.at, chrono::Utc::now());
    Ok(standing_of_open(run.as_deref(), resolvable, aged))
}

/// Whether the stale-park rollup of `job` should reach the owner now.
pub(super) async fn owner_needed(pool: &SqlitePool, job: &TreeJob) -> Result<bool, String> {
    let mut standings = Vec::new();
    for branch in job
        .manifest
        .branches
        .values()
        .filter(|b| b.state == "parked")
    {
        standings.push(standing_of(pool, job, branch).await?);
    }
    Ok(rollup_needed(&standings))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::driver::tests::{Fixture, code_branch};
    use super::*;

    #[test]
    fn the_rollup_waits_for_the_pending_and_ignores_the_waiting() {
        use Standing::*;
        assert!(!rollup_needed(&[]));
        assert!(!rollup_needed(&[Neutral, Neutral]));
        assert!(!rollup_needed(&[Pending, OwnerBound]));
        assert!(rollup_needed(&[OwnerBound, Neutral]));
        assert!(rollup_needed(&[OwnerBound, OwnerBound]));
    }

    #[test]
    fn a_run_in_flight_is_pending_and_a_failed_or_owner_one_is_the_owners() {
        assert_eq!(standing_of_open(None, true, false), Standing::Pending);
        assert_eq!(standing_of_open(None, false, false), Standing::OwnerBound);
        assert_eq!(
            standing_of_open(Some("42"), false, false),
            Standing::Pending
        );
        // A live run stays pending however old the decision is.
        assert_eq!(standing_of_open(Some("42"), true, true), Standing::Pending);
        for result in ["", RUN_FAILED, RUN_OWNER] {
            assert_eq!(
                standing_of_open(Some(result), true, false),
                Standing::OwnerBound,
                "{result}"
            );
        }
    }

    #[test]
    fn a_decision_no_run_has_picked_up_is_the_owners_after_the_grace() {
        // Runs disabled (not resolvable) or enabled but never started: owner-bound once aged.
        assert_eq!(standing_of_open(None, true, true), Standing::OwnerBound);
        assert_eq!(standing_of_open(None, false, true), Standing::OwnerBound);
        let at = "2026-11-28T10:00:00+00:00";
        let t0 = chrono::DateTime::parse_from_rfc3339(at)
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert!(!past_grace(at, t0 + chrono::Duration::seconds(120)));
        assert!(past_grace(at, t0 + chrono::Duration::seconds(360)));
        assert!(!past_grace("garbage", t0));
    }

    #[test]
    fn a_wait_is_neutral_while_young_and_owner_bound_when_old_or_stuck() {
        use super::super::model::Manifest;
        let mut m = Manifest::new("job-1", "feat/tree", "Ship it", "C:/p", &[]);
        for name in ["a", "b"] {
            let branch = code_branch(name, "building", Some("n"));
            m.branches.insert(branch.name.clone(), branch);
        }
        assert!(super::super::waits_for::begin(&mut m, "a", "b"));
        let now = chrono::Utc::now();
        assert_eq!(
            waits_for_standing(&m, &m.branches["a"], now),
            Standing::Neutral
        );
        let old = now + chrono::Duration::hours(25);
        assert_eq!(
            waits_for_standing(&m, &m.branches["a"], old),
            Standing::OwnerBound
        );
        m.branches.get_mut("b").unwrap().state = "parked".to_owned();
        assert_eq!(
            waits_for_standing(&m, &m.branches["a"], now),
            Standing::OwnerBound
        );
    }

    const JOB: &str = "rollup-job";
    const NODE: &str = "api-node";

    async fn parked_on(fx: &Fixture, question: &str) -> TreeJob {
        let mut branch = code_branch("api", "parked", Some(NODE));
        branch.park = Some(json!({ "prev_state": "building", "decision_id": "d-1" }));
        fx.seed_job(JOB, vec![branch], None).await;
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status)
             VALUES ('d-1', ?, ?, ?, NULL, 'agent', ?, 'open')",
        )
        .bind(JOB)
        .bind(NODE)
        .bind(question)
        // Fresh, so it is inside the unanswered grace whatever day the test runs.
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&fx.state.pool)
        .await
        .unwrap();
        fx.job(JOB).await
    }

    #[tokio::test]
    async fn an_ordinary_open_decision_defers_the_rollup_until_its_run_ends() {
        let fx = Fixture::new().await;
        let job = parked_on(
            &fx,
            "node api-node of branch api reported blocked; how should it go on?",
        )
        .await;
        assert!(!owner_needed(&fx.state.pool, &job).await.unwrap());

        // Its decision run said OWNER: now the owner keeps it, and the rollup is the owner's.
        sqlx::query(
            "INSERT INTO tree_transitions (node_id, transition, key, result, created_at)
             VALUES (?, 'decision_run', 'd-1', 'owner', '2026-11-24T10:00:00+00:00')",
        )
        .bind(NODE)
        .execute(&fx.state.pool)
        .await
        .unwrap();
        assert!(owner_needed(&fx.state.pool, &job).await.unwrap());
    }

    #[tokio::test]
    async fn an_owner_only_decision_makes_the_rollup_the_owners_at_once() {
        let fx = Fixture::new().await;
        let job = parked_on(&fx, "May I edit nucleos.tests.yaml?").await;
        assert!(owner_needed(&fx.state.pool, &job).await.unwrap());
    }
}
