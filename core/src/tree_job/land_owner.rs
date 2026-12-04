//! A tree landing the queue paused for the owner (`awaiting_owner`: it changes the test map).
//!
//! The pause gets ONE owner-only decision on the root, whose id names the queue request and the map
//! it paused on, so a driver tick or a restart asks nothing twice. The answer `approve` or `reject`
//! decides the queue request (`execution::vcs::{approve_for_owner, refuse_for_owner}`); any other
//! answer, and any answer by an automatic origin, is refused and leaves the decision open. A
//! request decided another way closes the decision as obsolete.

use serde_json::Value;
use sqlx::SqlitePool;

use super::auto_resolve::DecisionKind;
use super::decision_kind;
use super::decisions::{self, Decision, DecisionError};
use super::driver::persist;
use super::store::TreeJob;
use crate::execution::vcs::{DismissError, approve_for_owner, refuse_for_owner};

/// Leads the id of every decision this module opens. Not `d-` or `pending-`: `obsolete::verdict`
/// leaves these alone (the root node is closed while its landing waits) and this module closes them.
pub(super) const ID_PREFIX: &str = "land-owner-";

const STATUS_AWAITING: &str = "awaiting_owner";

/// The queue request a tree's landing is paused on.
struct Paused {
    request: i64,
    map_blob: String,
}

impl Paused {
    fn decision_id(&self) -> String {
        let blob: String = self.map_blob.chars().take(12).collect();
        format!("{ID_PREFIX}{}-{blob}", self.request)
    }
}

/// The request the job's `land_id` stands on (following `resolved_by` as `vcs::wait_for` does),
/// when it waits for the owner.
async fn paused(pool: &SqlitePool, job: &TreeJob) -> Result<Option<Paused>, sqlx::Error> {
    let Some(mut request) = job.manifest.extra.get("land_id").and_then(Value::as_i64) else {
        return Ok(None);
    };
    loop {
        let row: Option<(String, Option<String>, Option<i64>)> = sqlx::query_as(
            "SELECT status, pending_map_blob, resolved_by FROM vcs_requests WHERE id = ?",
        )
        .bind(request)
        .fetch_optional(pool)
        .await?;
        let Some((status, map_blob, resolved_by)) = row else {
            return Ok(None);
        };
        if status == STATUS_AWAITING {
            return Ok(Some(Paused {
                request,
                map_blob: map_blob.unwrap_or_default(),
            }));
        }
        match resolved_by {
            Some(next) if next > request => request = next,
            _ => return Ok(None),
        }
    }
}

/// Whether the job's landing waits for the owner.
pub(super) async fn waiting(pool: &SqlitePool, job: &TreeJob) -> Result<bool, String> {
    paused(pool, job)
        .await
        .map(|found| found.is_some())
        .map_err(|e| e.to_string())
}

/// One driver pass: asks the owner about a paused landing once, and closes the decisions of a pause
/// that is over.
pub(super) async fn step(pool: &SqlitePool, job: &mut TreeJob) -> Result<(), String> {
    let found = paused(pool, job).await.map_err(|e| e.to_string())?;
    let current = found.as_ref().map(Paused::decision_id);

    let open: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM decisions WHERE tree_id = ? AND status = ? AND id LIKE 'land-owner-%'",
    )
    .bind(&job.id)
    .bind(decisions::STATUS_OPEN)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    for id in open.iter().filter(|id| current.as_ref() != Some(*id)) {
        decisions::mark_obsolete(pool, id, "the landing no longer waits for the owner")
            .await
            .map_err(|e| e.to_string())?;
    }

    let (Some(found), Some(id)) = (found, current) else {
        return Ok(());
    };
    // The failure shown is an earlier request's: this one is live.
    if job.manifest.extra.remove("land_failure").is_some() {
        persist(pool, job).await?;
    }
    match decisions::get(pool, &id).await.map_err(|e| e.to_string())? {
        // Answered but not carried out (the daemon stopped in between).
        Some(decision) if decisions::is_owner_answer(&decision) => {
            let answer = decision.answer.unwrap_or_default();
            if let Some(approve) = verdict_of(&answer) {
                carry_out(pool, found.request, approve).await;
            }
        }
        Some(_) => {}
        None => {
            let question = format!(
                "The landing of {} (queue request {}, test map {}) changes the test map and \
                 waits for the owner. Answer `approve` to let it land or `reject` to refuse it.",
                job.manifest.feature_branch, found.request, found.map_blob
            );
            let tagged = decision_kind::tag(DecisionKind::GovernanceFile, &question);
            decisions::ask_pending_with_id(pool, &job.id, &job.root_node_id, &tagged, &id)
                .await
                .map_err(|e| e.to_string())?;
            super::owner_notice::announce_park(pool, &job.id, &question).await;
        }
    }
    Ok(())
}

/// `Some(true)` for an explicit approval, `Some(false)` for a refusal, `None` for anything else.
fn verdict_of(answer: &str) -> Option<bool> {
    let word = answer.trim().trim_end_matches(['.', '!']).to_lowercase();
    match word.as_str() {
        "approve" | "approved" => Some(true),
        "reject" | "rejected" | "refuse" => Some(false),
        _ => None,
    }
}

fn request_of(decision_id: &str) -> Option<i64> {
    decision_id
        .strip_prefix(ID_PREFIX)?
        .split('-')
        .next()?
        .parse()
        .ok()
}

/// What an answer to `decision` will do to the queue, checked BEFORE the answer is written:
/// `Ok(None)` for any other decision, `Err` (nothing written) for an answer that may not decide it.
pub(super) async fn check_answer(
    pool: &SqlitePool,
    decision: &Decision,
    text: &str,
    origin: &str,
    widen: Option<&[String]>,
) -> Result<Option<(i64, bool)>, DecisionError> {
    let Some(request) = request_of(&decision.id) else {
        return Ok(None);
    };
    let mut as_answered = decision.clone();
    as_answered.status = decisions::STATUS_ANSWERED.to_owned();
    as_answered.origin = Some(origin.to_owned());
    if !decisions::is_owner_answer(&as_answered) {
        return Err(DecisionError::Invalid(
            "only the owner may decide a landing that changes the test map".to_owned(),
        ));
    }
    let Some(approve) = verdict_of(text).filter(|_| widen.is_none()) else {
        return Err(DecisionError::Invalid(
            "answer `approve` or `reject`; nothing was decided".to_owned(),
        ));
    };
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT status, pending_map_blob FROM vcs_requests WHERE id = ?")
            .bind(request)
            .fetch_optional(pool)
            .await?;
    // The map may have changed since the question: that is another pause, with its own decision.
    let same = row.is_some_and(|(status, blob)| {
        status == STATUS_AWAITING
            && Paused {
                request,
                map_blob: blob.unwrap_or_default(),
            }
            .decision_id()
                == decision.id
    });
    if !same {
        return Err(DecisionError::Invalid(format!(
            "queue request {request} no longer waits on this question"
        )));
    }
    Ok(Some((request, approve)))
}

/// Decides the queue request. A failure is logged: the next `step` carries the answer out again.
pub(super) async fn carry_out(pool: &SqlitePool, request: i64, approve: bool) {
    let done = if approve {
        approve_for_owner(pool, request).await
    } else {
        refuse_for_owner(pool, request).await
    };
    match done {
        Ok(()) | Err(DismissError::NotOpen) => {}
        Err(error) => {
            tracing::warn!(request, ?error, "could not carry out the owner's answer");
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, Utc};

    use super::*;
    use crate::tree_job::driver::tests::{FakeGate, Fixture, landable_job};
    use crate::tree_job::{obsolete, stalled};

    /// A job whose queued landing the queue has paused for the owner, after an earlier failure.
    async fn paused_job(fx: &Fixture, job: &str, gate: &FakeGate) -> i64 {
        landable_job(fx, job).await;
        fx.tick(job, gate).await;
        let mut stored = fx.job(job).await;
        let request = stored.manifest.extra["land_id"].as_i64().unwrap();
        stored
            .manifest
            .extra
            .insert("land_failure".to_owned(), "an earlier request".into());
        persist(&fx.state.pool, &mut stored).await.unwrap();
        sqlx::query(
            "UPDATE vcs_requests SET status = 'awaiting_owner', pending_map_blob = 'abc123' \
             WHERE id = ?",
        )
        .bind(request)
        .execute(&fx.state.pool)
        .await
        .unwrap();
        request
    }

    async fn land_decisions(fx: &Fixture, job: &str) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT id, status FROM decisions WHERE tree_id = ? AND id LIKE 'land-owner-%'",
        )
        .bind(job)
        .fetch_all(&fx.state.pool)
        .await
        .unwrap()
    }

    async fn request_status(fx: &Fixture, request: i64) -> (String, Option<String>) {
        sqlx::query_as("SELECT status, approved_map_blob FROM vcs_requests WHERE id = ?")
            .bind(request)
            .fetch_one(&fx.state.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_paused_landing_asks_once_and_drops_the_stale_failure() {
        const JOB: &str = "land-owner-once";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        paused_job(&fx, JOB, &gate).await;

        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
            obsolete::sweep_obsolete(&fx.state.pool).await.unwrap();
        }

        let asked = land_decisions(&fx, JOB).await;
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert_eq!(asked[0].1, decisions::STATUS_OPEN);
        assert!(
            !fx.job(JOB)
                .await
                .manifest
                .extra
                .contains_key("land_failure")
        );
    }

    #[tokio::test]
    async fn a_paused_landing_raises_no_stall() {
        const JOB: &str = "land-owner-stall";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        paused_job(&fx, JOB, &gate).await;

        stalled::check(&fx.state, JOB, Utc::now() + Duration::hours(2))
            .await
            .unwrap();

        let stalls: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM feed WHERE kind = 'work_tree_stalled'")
                .fetch_one(&fx.state.pool)
                .await
                .unwrap();
        assert_eq!(stalls, 0);
    }

    #[tokio::test]
    async fn only_an_explicit_owner_approval_approves() {
        const JOB: &str = "land-owner-approve";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        let request = paused_job(&fx, JOB, &gate).await;
        fx.tick(JOB, &gate).await;
        let id = land_decisions(&fx, JOB).await[0].0.clone();
        let pool = &fx.state.pool;

        for (text, origin) in [("carry on", "shell"), ("approve", "auto")] {
            let refused = decisions::answer(pool, &id, text, origin).await;
            assert!(matches!(refused, Err(DecisionError::Invalid(_))), "{text}");
        }
        assert_eq!(request_status(&fx, request).await.0, STATUS_AWAITING);

        decisions::answer(pool, &id, "approve", "shell")
            .await
            .unwrap();
        let (status, approved) = request_status(&fx, request).await;
        assert_eq!(status, "queued");
        assert_eq!(approved.as_deref(), Some("abc123"));
    }

    #[tokio::test]
    async fn a_rejection_rejects_the_request() {
        const JOB: &str = "land-owner-reject";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        let request = paused_job(&fx, JOB, &gate).await;
        fx.tick(JOB, &gate).await;
        let id = land_decisions(&fx, JOB).await[0].0.clone();

        decisions::answer(&fx.state.pool, &id, "reject", "shell")
            .await
            .unwrap();

        assert_eq!(request_status(&fx, request).await.0, "rejected");
    }

    #[tokio::test]
    async fn a_request_decided_elsewhere_closes_the_decision() {
        const JOB: &str = "land-owner-elsewhere";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        let request = paused_job(&fx, JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        approve_for_owner(&fx.state.pool, request).await.unwrap();
        fx.tick(JOB, &gate).await;

        let asked = land_decisions(&fx, JOB).await;
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].1, "obsolete");
    }
}
