//! Continuing an earlier resolution when the same conflict comes back.
//!
//! A resolution is gated for a while, master moves on, and landing it conflicts AGAIN. Starting a
//! fresh resolution redoes all the work and, on a busy master, loses the same race. When the
//! earlier run of the same conflict finished with a session that still fits, that session is
//! resumed in its own worktree instead, with only the new target commits merged on top.
//!
//! Anything that makes the session unusable (wrong runner, transcript too full, a successor, a
//! worktree that is gone or dirty, the cap below) falls back to the cold start.

use std::path::Path;

use sqlx::SqlitePool;

use crate::feed::Subject;

/// Continuations one conflict may be given, over all the requests that ask for the same
/// operation. Each one still spends a resolution attempt; this only keeps a master that never
/// stops moving from resuming the same session for ever.
pub(super) const MAX_CONTINUATIONS: i64 = 3;

/// The feed kind that marks a run as a continuation, counted against [`MAX_CONTINUATIONS`].
const CONTINUED_KIND: &str = "vcs_resolution_continued";

/// The earlier resolution to continue.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Continuation {
    pub run_id: i64,
    pub session_id: String,
    /// The branch the earlier resolution committed on, which the new run keeps working on.
    pub branch: String,
}

type RunRow = (
    String,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<String>,
);

/// The resolution to continue for the conflict `args` of `project_id`, or `None` for a cold start.
///
/// The earlier run is found like `tree_job::land_resolver::history` finds them (the
/// `vcs_resolution_started` feed rows), but over every request that asked for the same operation,
/// since the conflict that comes back is often a new row for the same branches.
pub(super) async fn find(pool: &SqlitePool, project_id: &str, args: &str) -> Option<Continuation> {
    let continued: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM feed f JOIN vcs_requests r ON f.subject = 'vcs:' || r.id
          WHERE f.kind = ? AND r.project_id = ? AND r.args = ?",
    )
    .bind(CONTINUED_KIND)
    .bind(project_id)
    .bind(args)
    .fetch_one(pool)
    .await
    .ok()?;
    if continued >= MAX_CONTINUATIONS {
        return None;
    }
    let run_id: i64 = sqlx::query_scalar(
        "SELECT f.run_id FROM feed f JOIN vcs_requests r ON f.subject = 'vcs:' || r.id
          WHERE f.kind = 'vcs_resolution_started' AND f.run_id IS NOT NULL
            AND r.project_id = ? AND r.args = ? AND r.op = 'merge'
          ORDER BY f.id DESC LIMIT 1",
    )
    .bind(project_id)
    .bind(args)
    .fetch_optional(pool)
    .await
    .ok()??;
    let (status, session, fill, successor, runner, cwd): RunRow = sqlx::query_as(
        "SELECT status, session_id, COALESCE(context_fill, context_peak), successor_run_id,
                runner, cwd
           FROM runs WHERE id = ?",
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await
    .ok()??;
    let session_id = session.filter(|session| !session.is_empty())?;
    if !matches!(status.as_str(), "completed" | "interrupted") || successor.is_some() {
        return None;
    }
    if !crate::tree_job::session_resumes_here(runner.as_deref()) {
        return None;
    }
    let limits = crate::node_scope::project_limits(pool, Some(project_id)).await;
    if !crate::tree_job::fits_for_resume(fill?, limits.leaf_budget) {
        return None;
    }
    let cwd = cwd?;
    let branch: String = sqlx::query_scalar(
        "SELECT branch FROM worktrees
          WHERE owner_kind = 'run' AND removed_at IS NULL AND path = ?
          ORDER BY owner_id DESC LIMIT 1",
    )
    .bind(&cwd)
    .fetch_optional(pool)
    .await
    .ok()??;
    tree_is_usable(Path::new(&cwd))
        .await
        .then_some(Continuation {
            run_id,
            session_id,
            branch,
        })
}

/// Whether the earlier worktree can take the new target commits: it exists, no merge is half
/// done in it and nothing tracked is uncommitted. A run interrupted mid-resolution leaves exactly
/// that, and the new merge would refuse to start over it, so it restarts cold.
async fn tree_is_usable(path: &Path) -> bool {
    if !path.join(".git").exists() {
        return false;
    }
    let git = |args: &[&str]| {
        let mut command = tokio::process::Command::new("git");
        command.arg("-C").arg(path).args(args).kill_on_drop(true);
        command
    };
    let clean = git(&["status", "--porcelain", "-uno"]).output().await;
    let merging = git(&["rev-parse", "-q", "--verify", "MERGE_HEAD"])
        .output()
        .await;
    matches!(clean, Ok(out) if out.status.success() && out.stdout.is_empty())
        && matches!(merging, Ok(out) if !out.status.success())
}

/// Marks a started run as a continuation, so the cap counts it.
pub(super) async fn note_continued(pool: &SqlitePool, project_id: &str, request: i64, run: i64) {
    let _ = crate::feed::append(
        pool,
        Some(project_id),
        CONTINUED_KIND,
        &format!("continuing the earlier resolution of vcs request {request} (run {run})"),
        Some(run),
        Some(&Subject::Vcs(request)),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::git_exec::testkit::{initialize_repo, space_free_tempdir};
    use crate::execution::worktree::Owner;

    const ARGS_SOURCE: &str = "feat/x";

    fn git_ok(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .expect("git should start");
        assert!(status.success(), "git {args:?} failed");
    }

    /// An escalated merge of `feat/x` into `master`, admitted through the real INSERT.
    async fn escalated(pool: &SqlitePool) -> (i64, String) {
        let repo = crate::execution::vcs::ResolvedRepo::synthetic("proj", "C:/repo", "proj");
        let op = crate::execution::vcs::Op::Merge {
            source: ARGS_SOURCE.into(),
            target: "master".into(),
        };
        let id =
            crate::execution::vcs::submit(pool, &repo, &op, crate::execution::vcs::Origin::Shell)
                .await
                .expect("admit the merge");
        sqlx::query("UPDATE vcs_requests SET status = 'escalated' WHERE id = ?")
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        let args: String = sqlx::query_scalar("SELECT args FROM vcs_requests WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
        (id, args)
    }

    /// A finished resolution of `request`: its run, its feed row and a worktree row at `path`.
    async fn earlier_run(
        pool: &SqlitePool,
        request: i64,
        run: i64,
        status: &str,
        fill: i64,
        runner: &str,
        path: &Path,
    ) {
        sqlx::query(
            "INSERT INTO runs (id, project_id, prompt, status, mode, created_at, session_id,
                               context_fill, runner, cwd)
             VALUES (?, 'proj', 'resolve it', ?, 'worktree', ?, 'sess-1', ?, ?, ?)",
        )
        .bind(run)
        .bind(status)
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(fill)
        .bind(runner)
        .bind(path.to_string_lossy().into_owned())
        .execute(pool)
        .await
        .expect("insert the earlier run");
        crate::execution::worktree::record(
            pool,
            Owner::Run(run),
            "proj",
            "C:/repo",
            &path.to_string_lossy(),
            "nucleos/run-1",
            None,
        )
        .await
        .expect("record its worktree");
        crate::feed::append(
            pool,
            Some("proj"),
            "vcs_resolution_started",
            "resolving",
            Some(run),
            Some(&Subject::Vcs(request)),
        )
        .await
        .expect("feed row");
    }

    /// A real, clean checkout standing in for the earlier resolution's worktree.
    fn clean_tree() -> tempfile::TempDir {
        let container = space_free_tempdir("nucleos-continue-");
        initialize_repo(&container.path().join("repo"));
        container
    }

    #[tokio::test]
    async fn a_second_conflict_after_a_move_resumes_the_session_instead_of_starting_cold() {
        let pool = crate::testdb::fresh_pool().await;
        let tree = clean_tree();
        let (first, args) = escalated(&pool).await;
        earlier_run(
            &pool,
            first,
            11,
            "completed",
            10_000,
            "claude",
            &tree.path().join("repo"),
        )
        .await;
        // The conflict comes back as a row of its own.
        let (_again, same_args) = escalated(&pool).await;
        assert_eq!(args, same_args);

        let found = find(&pool, "proj", &same_args).await;

        assert_eq!(
            found,
            Some(Continuation {
                run_id: 11,
                session_id: "sess-1".to_owned(),
                branch: "nucleos/run-1".to_owned(),
            })
        );
        // An interrupted run continues too.
        sqlx::query("UPDATE runs SET status = 'interrupted' WHERE id = 11")
            .execute(&pool)
            .await
            .unwrap();
        assert!(find(&pool, "proj", &same_args).await.is_some());
    }

    #[tokio::test]
    async fn a_resume_with_a_full_transcript_restarts_cold() {
        let pool = crate::testdb::fresh_pool().await;
        let tree = clean_tree();
        let (first, args) = escalated(&pool).await;
        // At or past half the default 100k leaf budget.
        earlier_run(
            &pool,
            first,
            11,
            "completed",
            60_000,
            "claude",
            &tree.path().join("repo"),
        )
        .await;

        assert_eq!(find(&pool, "proj", &args).await, None);
    }

    #[tokio::test]
    async fn a_non_claude_runner_restarts_cold() {
        let pool = crate::testdb::fresh_pool().await;
        let tree = clean_tree();
        let (first, args) = escalated(&pool).await;
        earlier_run(
            &pool,
            first,
            11,
            "completed",
            10_000,
            "agy",
            &tree.path().join("repo"),
        )
        .await;

        assert_eq!(find(&pool, "proj", &args).await, None);
    }

    #[tokio::test]
    async fn a_continuation_spends_an_attempt_and_is_capped() {
        let pool = crate::testdb::fresh_pool().await;
        let tree = clean_tree();
        let (first, args) = escalated(&pool).await;
        earlier_run(
            &pool,
            first,
            11,
            "completed",
            10_000,
            "claude",
            &tree.path().join("repo"),
        )
        .await;
        assert!(find(&pool, "proj", &args).await.is_some());

        // Each continuation is a run of its own whose claim counts one attempt like any other.
        for run in 0..MAX_CONTINUATIONS {
            note_continued(&pool, "proj", first, 100 + run).await;
        }
        assert_eq!(
            find(&pool, "proj", &args).await,
            None,
            "past the cap the conflict restarts cold"
        );

        // The attempt itself is the existing claim: one run id and one count, no second path.
        let (fresh, _) = escalated(&pool).await;
        sqlx::query(
            "UPDATE vcs_requests SET resolution_run_id = 11,
                    resolution_attempts = resolution_attempts + 1
              WHERE id = ? AND resolution_run_id IS NULL",
        )
        .bind(fresh)
        .execute(&pool)
        .await
        .unwrap();
        let attempts: i64 =
            sqlx::query_scalar("SELECT resolution_attempts FROM vcs_requests WHERE id = ?")
                .bind(fresh)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(attempts, 1);
        assert!(attempts < super::super::MAX_RESOLUTION_ATTEMPTS);
    }

    #[tokio::test]
    async fn a_continuation_prompt_names_only_the_new_commits() {
        let container = space_free_tempdir("nucleos-continue-prompt-");
        let repo = container.path().join("repo");
        initialize_repo(&repo);
        git_ok(&repo, &["branch", "-M", "master"]);
        // The resolution branch forks here, so this commit is old news to it.
        std::fs::write(repo.join("old.txt"), "old").unwrap();
        git_ok(&repo, &["add", "old.txt"]);
        git_ok(&repo, &["commit", "-qm", "old commit the resolution saw"]);
        git_ok(&repo, &["branch", "nucleos/run-1"]);
        for (file, subject) in [("one.txt", "new commit one"), ("two.txt", "new commit two")] {
            std::fs::write(repo.join(file), subject).unwrap();
            git_ok(&repo, &["add", file]);
            git_ok(&repo, &["commit", "-qm", subject]);
        }

        let work = super::super::prompt::gather_new_work(
            &repo.to_string_lossy(),
            "nucleos/run-1",
            "master",
        )
        .await;
        let text = super::super::prompt::continuation_prompt("master", &work);

        assert!(
            text.contains("new commit one") && text.contains("new commit two"),
            "{text}"
        );
        assert!(
            text.contains("one.txt") && text.contains("two.txt"),
            "{text}"
        );
        assert!(!text.contains("old commit the resolution saw"), "{text}");
        assert!(!text.contains("old.txt"), "{text}");
        assert_eq!(work.commits.len(), 2);
        assert!(work.conflicted.is_empty(), "disjoint files merge cleanly");
    }
}
