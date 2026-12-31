//! One fresh resolution for a conflict whose attempts are spent, once its target has moved on.
//!
//! `MAX_RESOLUTION_ATTEMPTS` bounds retries against one state of the target. When the target branch
//! advances past what the last resolution was made against, the conflict is a different one, so the
//! row is given its last attempt back. The cap itself is not raised, and each new tip re-arms a
//! request at most once (a marker in `backoff_store`).

use std::path::Path;
use std::time::Instant;

use sqlx::SqlitePool;

use super::MAX_RESOLUTION_ATTEMPTS;
use crate::backoff_store::{self, KIND_RESOLVER};
use crate::execution::git_exec;

#[derive(sqlx::FromRow)]
struct Spent {
    id: i64,
    args: String,
    project_root: String,
    run_id: i64,
    /// The target tip the last resolution's worktree was opened on.
    base_sha: String,
    /// The branch that resolution worked on. A continued one has merged later target tips into it.
    branch: String,
    /// The run finished and nothing was queued: only a refusal of its own head ends it.
    unqueued: bool,
}

/// Re-arms every spent escalation whose target advanced since its last resolution. Returns how many.
///
/// Only a resolution that is over and will not land counts: its run failed or was stopped, it was
/// refused (`refusal_store`), or the merge it queued (`resolved_by`) ended without succeeding. A
/// request that never had a run (a governed file, a worktree that could not be made) stays as it is.
pub(super) async fn rearm_advanced(pool: &SqlitePool) -> u64 {
    let spent: Vec<Spent> = match sqlx::query_as(
        "SELECT c.id, c.args, c.project_root, r.id AS run_id, w.base_sha, w.branch,
                (c.resolved_by IS NULL AND w.removed_at IS NULL
                 AND r.status NOT IN ('failed', 'cancelled', 'interrupted')) AS unqueued
           FROM vcs_requests AS c
           JOIN runs AS r ON r.id = c.resolution_run_id
           JOIN worktrees AS w
             ON w.owner_kind = 'run' AND w.path = r.cwd AND w.base_sha IS NOT NULL
            AND w.owner_id = (SELECT MAX(w2.owner_id) FROM worktrees w2
                               WHERE w2.owner_kind = 'run' AND w2.path = r.cwd)
          WHERE c.status = 'escalated'
            AND c.op = 'merge'
            AND c.from_resolution = 0
            AND c.settled_at IS NULL
            AND c.resolution_attempts >= ?
            AND r.successor_run_id IS NULL
            AND r.status NOT IN ('running', 'awaiting_approval')
            AND (
                (c.resolved_by IS NULL AND (
                    r.status IN ('failed', 'cancelled', 'interrupted')
                    OR EXISTS (SELECT 1 FROM backoff_state AS b
                                WHERE b.kind = ? AND b.key LIKE c.id || '/%')))
                OR EXISTS (SELECT 1 FROM vcs_requests AS landing
                            WHERE landing.id = c.resolved_by
                              AND landing.status IN ('escalated', 'failed', 'blocked',
                                                     'rejected', 'cancelled', 'interrupted'))
            )
            AND NOT EXISTS (
                SELECT 1 FROM vcs_requests AS attempted
                  JOIN runs AS live ON live.id = attempted.resolution_run_id
                 WHERE attempted.project_id = c.project_id
                   AND attempted.args = c.args
                   AND live.status IN ('running', 'awaiting_approval')
            )
            AND NOT EXISTS (
                SELECT 1 FROM vcs_requests AS settled
                 WHERE settled.project_id = c.project_id
                   AND settled.args = c.args
                   AND settled.status = 'succeeded'
                   AND settled.id > c.id
            )
          ORDER BY c.id",
    )
    .bind(MAX_RESOLUTION_ATTEMPTS)
    .bind(KIND_RESOLVER)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "resolver: could not look for spent conflicts to re-arm");
            return 0;
        }
    };
    let mut rearmed = 0;
    for row in spent {
        // An older head's refusal says nothing about a resolution `land_finished` has yet to see.
        if row.unqueued && !super::gave_up(pool, row.id, row.run_id).await {
            continue;
        }
        let Some(tip) = advanced_tip(&row).await else {
            continue;
        };
        match rearm(pool, &row, &tip).await {
            Ok(true) => {
                rearmed += 1;
                tracing::info!(
                    request_id = row.id,
                    %tip,
                    "resolver: the target advanced, re-arming one resolution of a spent conflict"
                );
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(request_id = row.id, %error, "resolver: could not re-arm a conflict");
            }
        }
    }
    rearmed
}

/// The target's tip when it moved forward past what the last resolution saw. `None` when it did not,
/// or when git cannot say.
async fn advanced_tip(row: &Spent) -> Option<String> {
    let Ok(crate::execution::vcs::Op::Merge { target, .. }) =
        crate::execution::vcs::Op::from_stored("merge", &row.args)
    else {
        return None;
    };
    let root = Path::new(&row.project_root);
    let deadline = Instant::now() + git_exec::OPERATION_TIMEOUT;
    let spec = format!("refs/heads/{}", target.as_str());
    let out = git_exec::run_git(
        root,
        &[
            std::ffi::OsStr::new("rev-parse"),
            std::ffi::OsStr::new("--verify"),
            std::ffi::OsStr::new(&spec),
        ],
        deadline.saturating_duration_since(Instant::now()),
    )
    .await
    .ok()?;
    let tip = out.stdout.trim().to_owned();
    if !out.succeeded() || tip.is_empty() || tip == row.base_sha {
        return None;
    }
    // A rewound or rewritten target did not move past the base.
    if !matches!(
        git_exec::is_ancestor(root, &row.base_sha, &tip, deadline).await,
        Ok(true)
    ) {
        return None;
    }
    // A branch that already holds the tip was resolved against it. An unreadable one (deleted with
    // its worktree) says nothing.
    if matches!(
        git_exec::is_ancestor(root, &tip, &row.branch, deadline).await,
        Ok(true)
    ) {
        return None;
    }
    Some(tip)
}

/// Gives the row its last attempt back, unless this tip already did. The marker is written first, so
/// a failure in between skips one advance rather than repeating it.
async fn rearm(pool: &SqlitePool, row: &Spent, tip: &str) -> sqlx::Result<bool> {
    let key = format!("rearm/{}/{tip}", row.id);
    if backoff_store::get(pool, KIND_RESOLVER, &key)
        .await?
        .is_some()
    {
        return Ok(false);
    }
    backoff_store::record_failure(pool, KIND_RESOLVER, &key, 1, chrono::Utc::now()).await?;
    // `resolved_by` is cleared so `land_finished` hands over what the new run resolves.
    let done = sqlx::query(
        "UPDATE vcs_requests
            SET resolution_attempts = ?, resolution_run_id = NULL, resolved_by = NULL
          WHERE id = ? AND status = 'escalated' AND settled_at IS NULL AND resolution_run_id = ?",
    )
    .bind(MAX_RESOLUTION_ATTEMPTS - 1)
    .bind(row.id)
    .bind(row.run_id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::git_exec::testkit::{initialize_repo, space_free_tempdir};
    use crate::execution::git_exec::tests::sha_of;

    fn git_at(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .expect("git should start");
        assert!(status.success(), "git {args:?}");
    }

    fn advance_master(repo: &Path, contents: &str) {
        std::fs::write(repo.join("seed.txt"), contents).expect("write");
        git_at(repo, &["commit", "-q", "-am", contents]);
    }

    /// The attempt count and the run link of the request.
    async fn state_of(pool: &SqlitePool, id: i64) -> (i64, Option<i64>) {
        sqlx::query_as(
            "SELECT resolution_attempts, resolution_run_id FROM vcs_requests WHERE id = ?",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read the request")
    }

    /// Leaves the request as a resolution that used the last attempt and failed leaves it.
    async fn spend(pool: &SqlitePool, id: i64) {
        sqlx::query(
            "UPDATE vcs_requests SET resolution_attempts = ?, resolution_run_id = 7 WHERE id = ?",
        )
        .bind(MAX_RESOLUTION_ATTEMPTS)
        .bind(id)
        .execute(pool)
        .await
        .expect("spend the attempts");
    }

    #[tokio::test]
    async fn an_escalated_request_is_rearmed_once_when_the_target_advances() {
        let pool = crate::testdb::fresh_pool().await;
        let container = space_free_tempdir("nucleos-rearm-");
        let repo = container.path().join("repo");
        initialize_repo(&repo);
        git_at(&repo, &["branch", "-M", "master"]);
        let base = sha_of(&repo, "master");
        let root = repo.to_string_lossy().into_owned();

        let id = crate::execution::vcs::submit(
            &pool,
            &crate::execution::vcs::ResolvedRepo::synthetic("proj", &root, "proj"),
            &crate::execution::vcs::Op::Merge {
                source: "feat/x".into(),
                target: "master".into(),
            },
            crate::execution::vcs::Origin::Shell,
        )
        .await
        .expect("admit the merge");
        sqlx::query("UPDATE vcs_requests SET status = 'escalated', project_root = ? WHERE id = ?")
            .bind(&root)
            .bind(id)
            .execute(&pool)
            .await
            .expect("escalate it");
        let tree = container
            .path()
            .join("run-7")
            .to_string_lossy()
            .into_owned();
        sqlx::query(
            "INSERT INTO runs (id, project_id, prompt, status, mode, created_at, cwd)
             VALUES (7, 'proj', 'resolve it', 'failed', 'worktree', ?, ?)",
        )
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(&tree)
        .execute(&pool)
        .await
        .expect("insert the resolution's run");
        crate::execution::worktree::record(
            &pool,
            crate::execution::worktree::Owner::Run(7),
            "proj",
            &root,
            &tree,
            "nucleos/run-7",
            Some(&base),
        )
        .await
        .expect("record the worktree");
        spend(&pool, id).await;

        assert_eq!(rearm_advanced(&pool).await, 0, "the target has not moved");

        advance_master(&repo, "one");
        assert_eq!(rearm_advanced(&pool).await, 1);
        assert_eq!(
            state_of(&pool, id).await,
            (MAX_RESOLUTION_ATTEMPTS - 1, None),
            "one attempt, under the same cap"
        );

        spend(&pool, id).await;
        assert_eq!(rearm_advanced(&pool).await, 0, "once per advance");
        assert_eq!(
            state_of(&pool, id).await,
            (MAX_RESOLUTION_ATTEMPTS, Some(7))
        );

        advance_master(&repo, "two");
        assert_eq!(rearm_advanced(&pool).await, 1, "a further advance re-arms");
    }
}
