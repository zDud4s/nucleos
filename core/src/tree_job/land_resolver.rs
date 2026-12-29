//! What the conflict resolver did with a landing's vcs request, as the tree driver needs to read it.
//!
//! The resolver loop (`crate::resolver`) and the tree driver (`land_conflict`) both act on an
//! escalated request. These reads keep them from acting twice on the same conflict, keep a moving
//! integration branch from being booked as a failure, and let the park say what actually happened.

use serde_json::Value;
use sqlx::SqlitePool;

use crate::execution::vcs::Op;
use crate::resolver::MAX_RESOLUTION_ATTEMPTS;

/// How many conflicts of one tree that came back only because the integration branch moved are
/// re-submitted without counting a land attempt. A hard bound: past it they count as any failure.
pub(super) const MASTER_MOVED_FREE: i64 = 10;
/// The key of `Manifest.extra` counting them.
pub(super) const MASTER_MOVED_KEY: &str = "land_master_moved";
/// The key of `Manifest.extra` naming the request a landing was last seen failing with, so the
/// counter of the failure can compare it with what landed since.
pub(super) const FAILED_REQUEST_KEY: &str = "land_failed_id";

/// A `vcs_requests` row as `resolver_owns` reads it: status, settled_at, from_resolution,
/// resolution_run_id, resolution_attempts.
type RequestRow = (String, Option<String>, i64, Option<i64>, i64);
/// A `runs` row as `resolver_owns` reads it: status, gate_status, successor_run_id.
type RunEndRow = (String, Option<String>, Option<i64>);

/// Whether the resolver loop still owns the request: a resolution run is live, or the loop will
/// mint (or release for) another attempt. The tree driver then keeps waiting and neither starts
/// its own resolve run nor spends a land attempt.
///
/// Owned: an unsettled escalated request of the queue (`from_resolution = 0`) with a run in
/// `running`/`awaiting_approval`; or one under `MAX_RESOLUTION_ATTEMPTS` that the loop already
/// worked on (`resolution_attempts > 0`) and whose run ended in a way `release_unfinished` frees
/// (`cancelled`, `interrupted`, a completed run whose gate failed or errored) or that holds no run.
/// Not owned: attempts exhausted, a run that failed or gave up (stays a person's), a completed run
/// with an errored gate the loop has refused (`resolver::gave_up`: its gate-only retries are spent,
/// whatever the attempts say), a settled request, and a request the loop never touched (the
/// resolver is down: the grace is for that).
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
    let ended: sqlx::Result<Option<RunEndRow>> =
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
    if !freed || attempts >= MAX_RESOLUTION_ATTEMPTS {
        return false;
    }
    // Only an errored gate can stay attached after a refusal; a failed one is always released.
    let errored = run_status == "completed" && gate.as_deref() == Some("errored");
    !(errored && crate::resolver::gave_up(pool, request, run).await)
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

    /// A completed resolution with an errored gate stays the resolver's while its gate-only re-runs
    /// are pending, and stops being so once the loop refused its (request, head): waiting on it then
    /// would never end, since nothing releases or re-runs it again.
    #[tokio::test]
    async fn resolver_owns_lets_go_of_a_refused_errored_resolution() {
        use crate::backoff_store::{self, KIND_RESOLVER};
        use crate::execution::git_exec::testkit::{initialize_repo, space_free_tempdir};

        let pool = crate::testdb::fresh_pool().await;
        let dir = space_free_tempdir("resolver-owns-");
        let checkout = dir.path().join("resolution");
        std::fs::create_dir(&checkout).unwrap();
        initialize_repo(&checkout);
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&checkout)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .expect("run git");
            assert!(output.status.success(), "git {args:?}: {output:?}");
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        let base = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-q", "-b", "side"]);
        git(&["commit", "-q", "--allow-empty", "-m", "side"]);
        git(&["checkout", "-q", "-"]);
        git(&["merge", "-q", "--no-ff", "-m", "merge side", "side"]);
        let head = git(&["rev-parse", "HEAD"]);

        let repo = crate::execution::vcs::ResolvedRepo::synthetic("proj", "C:/repo", "proj");
        let op = Op::Merge {
            source: "feat/x".into(),
            target: "master".into(),
        };
        let request =
            crate::execution::vcs::submit(&pool, &repo, &op, crate::execution::vcs::Origin::Shell)
                .await
                .expect("admit the merge");
        let path = checkout.to_string_lossy().into_owned();
        sqlx::query(
            "INSERT INTO runs (id, project_id, prompt, status, mode, created_at, cwd,
                               gate_status, gate_output)
             VALUES (21, 'proj', 'resolve it', 'completed', 'worktree', ?, ?,
                     'errored', 'the gate command timed out')",
        )
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(&path)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO worktrees (owner_kind, owner_id, project_id, project_root, path, branch,
                                    created_at, base_sha)
             VALUES ('run', 21, 'proj', 'C:/repo', ?, 'nucleos/run-21', ?, ?)",
        )
        .bind(&path)
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(&base)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE vcs_requests
                SET status = 'escalated', resolution_run_id = 21, resolution_attempts = 1
              WHERE id = ?",
        )
        .bind(request)
        .execute(&pool)
        .await
        .unwrap();

        assert!(
            resolver_owns(&pool, request).await,
            "no refusal yet: the gate-only re-run is the resolver's"
        );

        let refuse = async |key: String| {
            let until = chrono::Utc::now() + chrono::Duration::days(1);
            backoff_store::record_failure(&pool, KIND_RESOLVER, &key, 1, until)
                .await
                .unwrap();
        };
        refuse(format!("{request}/{base}")).await;
        assert!(
            resolver_owns(&pool, request).await,
            "a refusal of another head says nothing about this one"
        );
        refuse(format!("{request}/{head}")).await;
        assert!(!resolver_owns(&pool, request).await);
    }
}
