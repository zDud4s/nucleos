//! Continuing an earlier resolution when the same conflict comes back.
//!
//! A resolution is gated for a while, master moves on, and landing it conflicts AGAIN. Starting a
//! fresh resolution redoes all the work and, on a busy master, loses the same race. When the
//! earlier run of the same conflict finished with a session that still fits, that session is
//! resumed in its own worktree instead, with only the new target commits merged on top.
//!
//! Anything that makes the session unusable (wrong runner, transcript too full, a successor, a
//! worktree that is gone or dirty with something other than the open merge) falls back to the cold
//! start, and `find` logs which. There is no cap of its own: the attempts a request may spend and
//! the fill check bound resumption. A run that stopped mid-merge (`MERGE_HEAD` still the branch
//! being resolved, only that merge's files dirty) is continued from where it stopped.

use std::path::Path;

use sqlx::SqlitePool;

use crate::feed::Subject;

/// The feed kind that marks a run as a continuation.
const CONTINUED_KIND: &str = "vcs_resolution_continued";

/// How much of the earlier run's failed gate output (its tail) a resumed session is shown.
const GATE_TAIL_CHARS: i64 = 4000;

/// The earlier resolution to continue.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Continuation {
    pub run_id: i64,
    pub session_id: String,
    /// The branch the earlier resolution committed on, which the new run keeps working on.
    pub branch: String,
    /// Whether the earlier tree is clean or stopped mid-merge.
    pub state: TreeState,
    /// The tail of the earlier run's gate output, when that gate failed.
    pub gate_failure: Option<String>,
}

/// Why there is nothing to continue, and the earlier run it was decided on (once one was found).
#[derive(Debug, PartialEq, Eq)]
struct ColdStart {
    reason: &'static str,
    run: Option<i64>,
}

type RunRow = (
    String,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// The resolution to continue for the conflict `args` of `project_id`, or `None` for a cold start,
/// whose reason is logged.
pub(super) async fn find(pool: &SqlitePool, project_id: &str, args: &str) -> Option<Continuation> {
    match locate(pool, project_id, args).await {
        Ok(found) => Some(found),
        Err(ColdStart { reason, run }) => {
            let run = run.map_or_else(|| "none".to_owned(), |run| run.to_string());
            tracing::info!("resolver: cold start reason={reason} run={run}");
            None
        }
    }
}

/// The earlier run is found like `tree_job::land_resolver::history` finds them (the
/// `vcs_resolution_started` feed rows), but over every request that asked for the same operation,
/// since the conflict that comes back is often a new row for the same branches.
async fn locate(
    pool: &SqlitePool,
    project_id: &str,
    args: &str,
) -> Result<Continuation, ColdStart> {
    let cold = |reason, run| ColdStart { reason, run };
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
    .map_err(|_| cold("feed-read-failed", None))?
    .ok_or_else(|| cold("no-earlier-run", None))?;
    let run = Some(run_id);
    let (status, session, fill, successor, runner, cwd, gate, gate_tail): RunRow = sqlx::query_as(
        "SELECT status, session_id, COALESCE(context_fill, context_peak), successor_run_id,
                runner, cwd, gate_status, substr(gate_output, -?)
           FROM runs WHERE id = ?",
    )
    .bind(GATE_TAIL_CHARS)
    .bind(run_id)
    .fetch_optional(pool)
    .await
    .map_err(|_| cold("run-read-failed", run))?
    .ok_or_else(|| cold("run-row-missing", run))?;
    let session_id = session
        .filter(|session| !session.is_empty())
        .ok_or_else(|| cold("no-session", run))?;
    if !matches!(status.as_str(), "completed" | "interrupted") {
        return Err(cold("run-status", run));
    }
    if successor.is_some() {
        return Err(cold("has-successor", run));
    }
    if !crate::tree_job::session_resumes_here(runner.as_deref()) {
        return Err(cold("other-runner", run));
    }
    let limits = crate::node_scope::project_limits(pool, Some(project_id)).await;
    let fill = fill.ok_or_else(|| cold("fill-unknown", run))?;
    if !crate::tree_job::fits_for_resume(fill, limits.leaf_budget) {
        return Err(cold("context-full", run));
    }
    let cwd = cwd.ok_or_else(|| cold("no-cwd", run))?;
    let branch: String = sqlx::query_scalar(
        "SELECT branch FROM worktrees
          WHERE owner_kind = 'run' AND removed_at IS NULL AND path = ?
          ORDER BY owner_id DESC LIMIT 1",
    )
    .bind(&cwd)
    .fetch_optional(pool)
    .await
    .map_err(|_| cold("worktree-read-failed", run))?
    .ok_or_else(|| cold("worktree-gone", run))?;
    let Ok(crate::execution::vcs::Op::Merge { source, .. }) =
        crate::execution::vcs::Op::from_stored("merge", args)
    else {
        return Err(cold("not-a-merge", run));
    };
    let state = tree_state(Path::new(&cwd), source.as_str())
        .await
        .ok_or_else(|| cold("worktree-unusable", run))?;
    let gate_failure = (gate.as_deref() == Some("failed")).then(|| {
        gate_tail
            .filter(|tail| !tail.trim().is_empty())
            .unwrap_or_else(|| "(the gate recorded no output)".to_owned())
    });
    Ok(Continuation {
        run_id,
        session_id,
        branch,
        state,
        gate_failure,
    })
}

/// What the earlier worktree holds, when it can be continued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TreeState {
    /// No merge is open and nothing tracked is uncommitted: the target's new commits are merged in.
    Clean,
    /// The merge of the branch being resolved is still open and the dirty files are its own: the
    /// last attempt stopped part-way, and the retry carries on from there.
    MidMerge,
}

/// Stdout of `git -C path args` when it succeeded.
async fn git_stdout(path: &Path, args: &[&str]) -> Option<String> {
    let mut command = tokio::process::Command::new("git");
    command
        .arg("-C")
        .arg(path)
        .args(["-c", "core.quotepath=false"])
        .args(args)
        .kill_on_drop(true);
    let out = command.output().await.ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The paths a `git status --porcelain` listing names (both sides of a rename).
fn dirty_paths(porcelain: &str) -> Vec<&str> {
    porcelain
        .lines()
        .filter_map(|line| line.get(3..))
        .flat_map(|rest| rest.split(" -> "))
        .collect()
}

/// How the earlier worktree can be continued, or `None` when it cannot: it is gone, a merge is open
/// that is not the one of `source` (a different `MERGE_HEAD`), or tracked files changed that the
/// open merge does not account for. A merge of `source` counts only while `MERGE_HEAD` is still
/// `source`'s tip and every dirty path is one the merge brings in (a path that differs between
/// `HEAD` and `MERGE_HEAD`): those are partial resolutions of it.
async fn tree_state(path: &Path, source: &str) -> Option<TreeState> {
    if !path.join(".git").exists() {
        return None;
    }
    let status = git_stdout(path, &["status", "--porcelain", "-uno"]).await?;
    let Some(merge_head) = git_stdout(path, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).await
    else {
        return status.is_empty().then_some(TreeState::Clean);
    };
    let tip = git_stdout(
        path,
        &["rev-parse", "--verify", &format!("{source}^{{commit}}")],
    )
    .await?;
    if merge_head.trim() != tip.trim() {
        return None;
    }
    let brought = git_stdout(path, &["diff", "--name-only", "HEAD", "MERGE_HEAD"]).await?;
    let brought: Vec<&str> = brought.lines().collect();
    dirty_paths(&status)
        .iter()
        .all(|dirty| brought.contains(dirty))
        .then_some(TreeState::MidMerge)
}

/// Marks a started run as a continuation in the feed.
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
                state: TreeState::Clean,
                gate_failure: None,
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
    async fn earlier_continuations_do_not_stop_a_resume() {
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

        for run in 0..10 {
            note_continued(&pool, "proj", first, 100 + run).await;
        }

        assert!(find(&pool, "proj", &args).await.is_some());
    }

    #[tokio::test]
    async fn every_cold_start_names_its_reason_and_run() {
        let pool = crate::testdb::fresh_pool().await;
        let tree = clean_tree();
        let (first, args) = escalated(&pool).await;
        assert_eq!(
            locate(&pool, "proj", &args).await,
            Err(ColdStart {
                reason: "no-earlier-run",
                run: None
            })
        );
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

        // Each step breaks one more thing, checked before everything broken by the earlier steps.
        for (broken, reason) in [
            (
                "UPDATE worktrees SET removed_at = '2026-01-01T00:00:00Z'",
                "worktree-gone",
            ),
            ("UPDATE runs SET cwd = NULL", "no-cwd"),
            ("UPDATE runs SET context_fill = 90000", "context-full"),
            ("UPDATE runs SET context_fill = NULL", "fill-unknown"),
            ("UPDATE runs SET runner = 'agy'", "other-runner"),
            ("UPDATE runs SET status = 'failed'", "run-status"),
            ("UPDATE runs SET session_id = NULL", "no-session"),
        ] {
            sqlx::query(broken).execute(&pool).await.unwrap();
            assert_eq!(
                locate(&pool, "proj", &args).await,
                Err(ColdStart {
                    reason,
                    run: Some(11)
                }),
                "{broken}"
            );
        }
    }

    #[tokio::test]
    async fn a_resume_carries_the_failure_of_a_failed_gate_only() {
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

        for (gate, expected) in [
            ("failed", Some("test a::b failed")),
            ("errored", None),
            ("passed", None),
        ] {
            sqlx::query("UPDATE runs SET gate_status = ?, gate_output = 'test a::b failed'")
                .bind(gate)
                .execute(&pool)
                .await
                .unwrap();
            let found = find(&pool, "proj", &args).await.expect("still resumable");
            assert_eq!(found.gate_failure.as_deref(), expected, "{gate}");
        }
    }

    /// A repo on `master` whose merge of `feat/x` stopped on a conflict in `a.txt`, with a tracked
    /// `z.txt` that neither side touches.
    fn stopped_mid_merge() -> (tempfile::TempDir, std::path::PathBuf) {
        let container = space_free_tempdir("nucleos-midmerge-");
        let repo = container.path().join("repo");
        initialize_repo(&repo);
        git_ok(&repo, &["branch", "-M", "master"]);
        for file in ["a.txt", "z.txt"] {
            std::fs::write(repo.join(file), "base\n").unwrap();
            git_ok(&repo, &["add", file]);
        }
        git_ok(&repo, &["commit", "-qm", "base"]);
        git_ok(&repo, &["checkout", "-qb", "feat/x"]);
        std::fs::write(repo.join("a.txt"), "feature\n").unwrap();
        git_ok(&repo, &["commit", "-qam", "feature"]);
        git_ok(&repo, &["checkout", "-q", "master"]);
        std::fs::write(repo.join("a.txt"), "master\n").unwrap();
        git_ok(&repo, &["commit", "-qam", "master"]);
        let merged = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["merge", "--no-edit", "feat/x"])
            .output()
            .unwrap();
        assert!(!merged.status.success(), "the merge must conflict");
        (container, repo)
    }

    #[tokio::test]
    async fn a_tree_left_mid_merge_is_continued_when_it_is_the_same_merge() {
        let (_container, repo) = stopped_mid_merge();
        // Partly resolved: the conflicted file is edited.
        std::fs::write(repo.join("a.txt"), "half resolved\n").unwrap();

        assert_eq!(tree_state(&repo, "feat/x").await, Some(TreeState::MidMerge));
    }

    #[tokio::test]
    async fn a_tree_mid_merge_of_another_tip_or_with_unrelated_changes_restarts_cold() {
        let (_container, repo) = stopped_mid_merge();
        // Another branch is not the merge that is open.
        git_ok(&repo, &["branch", "feat/other", "master"]);
        assert_eq!(tree_state(&repo, "feat/other").await, None);

        // A tracked file the merge does not bring in is somebody else's change.
        std::fs::write(repo.join("z.txt"), "unrelated\n").unwrap();
        assert_eq!(tree_state(&repo, "feat/x").await, None);
    }

    #[test]
    fn dirty_paths_read_both_sides_of_a_rename() {
        assert_eq!(
            dirty_paths("UU a.txt\nR  old.txt -> new.txt\n M dir/b.txt\n"),
            vec!["a.txt", "old.txt", "new.txt", "dir/b.txt"]
        );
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
