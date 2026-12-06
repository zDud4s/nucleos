//! What the conflict resolver did with a landing's vcs request, as the tree driver needs to read it.
//!
//! The resolver loop (`crate::resolver`) and the tree driver (`land_conflict`) both act on an
//! escalated request. These reads keep them from acting twice on the same conflict, keep a moving
//! integration branch from being booked as a failure, and let the park say what actually happened.

use serde_json::Value;
use sqlx::SqlitePool;

use crate::execution::vcs::Op;
use crate::resolver::MAX_RESOLUTION_ATTEMPTS;

type RequestRow = (String, Option<String>, i64, Option<i64>, i64);
type RunRow = (String, Option<String>, Option<i64>);

/// How many conflicts of one tree that came back only because the integration branch moved are
/// re-submitted without counting a land attempt. A hard bound: past it they count as any failure.
pub(super) const MASTER_MOVED_FREE: i64 = 10;
/// The key of `Manifest.extra` counting them.
pub(super) const MASTER_MOVED_KEY: &str = "land_master_moved";
/// The key of `Manifest.extra` naming the request a landing was last seen failing with, so the
/// counter of the failure can compare it with what landed since.
pub(super) const FAILED_REQUEST_KEY: &str = "land_failed_id";

/// `status, settled_at, from_resolution, resolution_run_id, resolution_attempts` of a vcs request.
type RequestRow = (String, Option<String>, i64, Option<i64>, i64);
/// `status, gate_status, successor_run_id` of a run.
type RunRow = (String, Option<String>, Option<i64>);

/// Whether the resolver loop still owns the request: a resolution run is live, or the loop will
/// mint (or release for) another attempt. The tree driver then keeps waiting and neither starts
/// its own resolve run nor spends a land attempt.
///
/// Owned: an unsettled escalated request of the queue (`from_resolution = 0`) with a run in
/// `running`/`awaiting_approval`; or one under `MAX_RESOLUTION_ATTEMPTS` that the loop already
/// worked on (`resolution_attempts > 0`) and whose run ended in a way `release_unfinished` frees
/// (`cancelled`, `interrupted`, a completed run whose gate failed or errored) or that holds no run.
/// Not owned: attempts exhausted, a run that failed or gave up (stays a person's), a settled
/// request, and a request the loop never touched (the resolver is down: the grace is for that).
pub(super) async fn resolver_owns(pool: &SqlitePool, request: i64) -> bool {
    let row: sqlx::Result<Option<RequestRow>> = sqlx::query_as(
        "SELECT status, settled_at, from_resolution, resolution_run_id, resolution_attempts
               FROM vcs_requests WHERE id = ?",
    )
    .bind(request)
    .fetch_optional(pool)
    .await;
    let Ok(Some((status, settled_at, from_resolution, run, attempts))) = row else {
        return false;
    };
    if status != "escalated" || settled_at.is_some() || from_resolution != 0 {
        return false;
    }
    let Some(run) = run else {
        return attempts > 0 && attempts < MAX_RESOLUTION_ATTEMPTS;
    };
    let ended: sqlx::Result<Option<RunRow>> =
        sqlx::query_as("SELECT status, gate_status, successor_run_id FROM runs WHERE id = ?")
            .bind(run)
            .fetch_optional(pool)
            .await;
    let Ok(Some((run_status, gate, successor))) = ended else {
        return false;
    };
    if matches!(run_status.as_str(), "running" | "awaiting_approval") {
        return true;
    }
    let freed = matches!(run_status.as_str(), "cancelled" | "interrupted")
        || (run_status == "completed"
            && successor.is_none()
            && matches!(gate.as_deref(), Some("errored" | "failed")));
    freed && attempts < MAX_RESOLUTION_ATTEMPTS
}

/// Whether a landing that failed with `reason` on request `failed` conflicted only because the
/// integration branch moved: another merge into the same target succeeded after `failed` was
/// queued (or after the conflict its branch resolved was escalated), so the resolution it had was
/// made against an older tip. A failure with no conflict in
/// its reason is never a move.
pub(super) async fn master_moved(pool: &SqlitePool, failed: i64, reason: &str) -> bool {
    if !reason.to_ascii_lowercase().contains("conflict") {
        return false;
    }
    let row: sqlx::Result<Option<(String, String, String)>> =
        sqlx::query_as("SELECT project_id, op, args FROM vcs_requests WHERE id = ?")
            .bind(failed)
            .fetch_optional(pool)
            .await;
    let Ok(Some((project, op, args))) = row else {
        return false;
    };
    let Ok(Op::Merge { source, target }) = Op::from_stored(&op, &args) else {
        return false;
    };
    // A landing of a resolution's own branch was made against the master the resolution started
    // from, so what counts is what landed since the conflict it resolved, not since this request.
    let resolved: Option<Option<i64>> =
        match crate::execution::worktree::run_behind_branch(source.as_str()) {
            Some(run) => {
                sqlx::query_scalar("SELECT MIN(id) FROM vcs_requests WHERE resolution_run_id = ?")
                    .bind(run)
                    .fetch_optional(pool)
                    .await
                    .unwrap_or_default()
            }
            None => None,
        };
    let since = resolved
        .flatten()
        .map_or(failed, |origin| origin.min(failed));
    let later: sqlx::Result<Vec<(String, String)>> = sqlx::query_as(
        "SELECT op, args FROM vcs_requests
          WHERE project_id = ? AND status = 'succeeded' AND op = 'merge' AND id > ? AND args <> ?
          ORDER BY id DESC LIMIT 50",
    )
    .bind(&project)
    .bind(since)
    .bind(&args)
    .fetch_all(pool)
    .await;
    later.unwrap_or_default().iter().any(|(op, args)| {
        matches!(Op::from_stored(op, args), Ok(Op::Merge { target: landed, .. }) if landed == target)
    })
}

/// What the resolver did with `request`, for the question the owner is asked: how many runs, which
/// ones, and why the last one ended. `None` when no resolver run ever started for it.
pub(super) async fn history(pool: &SqlitePool, request: i64) -> Option<String> {
    let mut runs: Vec<i64> = sqlx::query_scalar(
        "SELECT run_id FROM feed
          WHERE kind = 'vcs_resolution_started' AND subject = ? AND run_id IS NOT NULL
          ORDER BY id",
    )
    .bind(format!("vcs:{request}"))
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let current: Option<Option<i64>> =
        sqlx::query_scalar("SELECT resolution_run_id FROM vcs_requests WHERE id = ?")
            .bind(request)
            .fetch_optional(pool)
            .await
            .unwrap_or_default();
    if let Some(Some(current)) = current
        && !runs.contains(&current)
    {
        runs.push(current);
    }
    let last = *runs.last()?;
    let ended: Option<(String, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT status, gate_status, gate_output FROM runs WHERE id = ?")
            .bind(last)
            .fetch_optional(pool)
            .await
            .unwrap_or_default();
    let how = match ended {
        Some((status, Some(gate), output)) if status == "completed" && gate != "passed" => {
            let line = output
                .as_deref()
                .and_then(|text| text.lines().find(|line| !line.trim().is_empty()))
                .unwrap_or("no output");
            format!("gate {gate}: {}", line.trim())
        }
        Some((status, _, _)) => status,
        None => "unknown".to_owned(),
    };
    let ids = runs
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "the conflict resolver ran {} time(s) (run {ids}); the last ended: {how}",
        runs.len()
    ))
}

/// Counts a landing that failed only because the integration branch moved, bounded by
/// [`MASTER_MOVED_FREE`]. `true` when it was free (the caller spends no attempt). Logged each time.
pub(super) fn take_free_move(job: &mut super::store::TreeJob, failed: i64) -> bool {
    let free = job
        .manifest
        .extra
        .get(MASTER_MOVED_KEY)
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if free >= MASTER_MOVED_FREE {
        return false;
    }
    job.manifest
        .extra
        .insert(MASTER_MOVED_KEY.to_owned(), serde_json::json!(free + 1));
    tracing::info!(
        job = %job.id,
        request = failed,
        moves = free + 1,
        cap = MASTER_MOVED_FREE,
        "the landing conflicted again because the integration branch moved: no attempt spent"
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A continued resolution is claimed like any other: its run id lands in `resolution_run_id`
    /// and the attempt is counted, so the tree driver sees a live run and starts no `resolve-<id>`
    /// run beside it.
    #[tokio::test]
    async fn resolver_owns_sees_a_live_continuation() {
        let pool = crate::testdb::fresh_pool().await;
        let repo = crate::execution::vcs::ResolvedRepo::synthetic("proj", "C:/repo", "proj");
        let op = Op::Merge {
            source: "feat/x".into(),
            target: "master".into(),
        };
        let request =
            crate::execution::vcs::submit(&pool, &repo, &op, crate::execution::vcs::Origin::Shell)
                .await
                .expect("admit the merge");
        sqlx::query("UPDATE vcs_requests SET status = 'escalated' WHERE id = ?")
            .bind(request)
            .execute(&pool)
            .await
            .unwrap();
        // The earlier resolution ended; the continuation (run 12) resumed its session.
        for (run, status) in [(11, "completed"), (12, "running")] {
            sqlx::query(
                "INSERT INTO runs (id, project_id, prompt, status, mode, created_at, session_id)
                 VALUES (?, 'proj', 'resolve it', ?, 'worktree', ?, 'sess-1')",
            )
            .bind(run)
            .bind(status)
            .bind(chrono::Utc::now().to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "UPDATE vcs_requests SET resolution_run_id = 12, resolution_attempts = 2 WHERE id = ?",
        )
        .bind(request)
        .execute(&pool)
        .await
        .unwrap();

        assert!(resolver_owns(&pool, request).await);

        sqlx::query("UPDATE runs SET status = 'completed', gate_status = 'passed' WHERE id = 12")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            !resolver_owns(&pool, request).await,
            "a continuation that ended with a verdict is no longer the resolver's to wait on"
        );
    }
}
