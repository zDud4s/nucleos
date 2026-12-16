//! What the driver does just before a green branch is submitted to the merge queue.
//!
//! 1. **Refresh, only on a conflict.** A branch that is merely behind its target is submitted as it
//!    is: the queue does a real merge and does not need the source to contain the target, so a sync
//!    here would only add a commit. When merging would conflict (`git merge-tree`), the target is
//!    merged into the leaf while its worktree is still there, and the conflict is handed back to the
//!    same node as a resolve-conflict run (`merge_recovery::resolve_in_tree`) with the conflicting
//!    files, instead of surfacing after the node closed and waiting for the conflict resolver. When
//!    the node cannot be started again, the branch is submitted anyway. A gate that went red on a
//!    stale base is `driver::catchup`'s.
//! 2. **Hold.** The same source/target pair that failed again and again in the queue is not submitted
//!    again at once: each consecutive failure doubles the wait, and past the cap the owner is asked
//!    once.

use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::driver::{Park, git, persist};
use super::landing::{MergeDecision, check_may_merge};
use super::merge_recovery;
use super::store::TreeJob;
use crate::execution::git_exec::{OPERATION_TIMEOUT, is_landed};
use crate::execution::vcs::{Branch as VcsBranch, Op};
use crate::state::AppState;

/// Consecutive failed merges of one source/target pair after which the owner is asked.
pub(super) const MAX_CONSECUTIVE_FAILURES: usize = 6;
/// The first wait after a failed (not escalated) merge; each further failure doubles it.
const BACKOFF_BASE: Duration = Duration::from_secs(30);
/// The longest wait between two submits of a failing pair.
const BACKOFF_CAP: Duration = Duration::from_secs(30 * 60);
/// Set on the branch once the owner was asked, so a pass asks only once; `merge_recovery::clear`
/// forgets it on a success.
pub(super) const HOLD_PARKED: &str = "merge_hold_parked";

/// What the queue's history says about submitting a pair again.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Hold {
    Go,
    Wait,
    /// The cap is reached: ask the owner (once).
    Ask {
        failures: usize,
    },
}

/// `history` is the pair's finished requests, newest first, as `(status, when)`. Only the unbroken
/// run of failures at the front counts. A conflict (`escalated`) has its own owner and is not
/// delayed, only capped.
pub(super) fn evaluate(history: &[(String, DateTime<Utc>)], now: DateTime<Utc>) -> Hold {
    let failures = history
        .iter()
        .take_while(|(status, _)| status == "failed" || status == "escalated")
        .count();
    if failures >= MAX_CONSECUTIVE_FAILURES {
        return Hold::Ask { failures };
    }
    if failures == 0 || history[0].0 != "failed" {
        return Hold::Go;
    }
    let factor = 1u32 << (failures - 1).min(16);
    let wait = (BACKOFF_BASE * factor).min(BACKOFF_CAP);
    let until = history[0].1 + chrono::Duration::from_std(wait).unwrap_or_default();
    if until > now { Hold::Wait } else { Hold::Go }
}

async fn history(
    pool: &SqlitePool,
    project_id: &str,
    op: &Op,
) -> Result<Vec<(String, DateTime<Utc>)>, String> {
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT status, COALESCE(finished_at, created_at) FROM vcs_requests
          WHERE project_id = ? AND op = 'merge' AND args = ?
            AND status IN ('succeeded','failed','escalated')
          ORDER BY id DESC LIMIT ?",
    )
    .bind(project_id)
    .bind(op.to_args())
    .bind((MAX_CONSECUTIVE_FAILURES + 1) as i64)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .filter_map(|(status, at)| {
            let at = DateTime::parse_from_rfc3339(&at?).ok()?.with_timezone(&Utc);
            Some((status, at))
        })
        .collect())
}

/// How a refresh of the leaf branch ended.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refresh {
    /// The target's tip is already in the branch.
    UpToDate,
    /// The branch is behind but merges cleanly: nothing was done, the queue's merge is enough.
    NotNeeded,
    /// The probe reported trouble but the merge itself went through.
    Merged,
    /// The merge conflicted in these files and was aborted, leaving the worktree as it was.
    Conflict(Vec<String>),
    /// Nothing was done: a worktree that is not on the branch, is dirty, or a git failure. The
    /// branch is submitted as before.
    Skipped(String),
}

/// Merges `target`'s tip into `source` inside `worktree`, which must have `source` checked out, but
/// only when the two would conflict.
pub(super) async fn refresh_leaf(worktree: &str, source: &str, target: &str) -> Refresh {
    let head = match git(worktree, &["rev-parse", "--abbrev-ref", "HEAD"]).await {
        Ok(head) => head,
        Err(error) => return Refresh::Skipped(error),
    };
    if head != source {
        return Refresh::Skipped(format!("the worktree is on {head}, not {source}"));
    }
    let target_ref = format!("refs/heads/{target}");
    let deadline = Instant::now() + OPERATION_TIMEOUT;
    if is_landed(Path::new(worktree), &target_ref, "HEAD", deadline).await == Ok(true) {
        return Refresh::UpToDate;
    }
    // Exit 0 = a clean merge. Any other end falls through to the real merge below, which tells a
    // conflict from a git that could not run the probe.
    if git(
        worktree,
        &["merge-tree", "--write-tree", "HEAD", &target_ref],
    )
    .await
    .is_ok()
    {
        return Refresh::NotNeeded;
    }
    match git(worktree, &["status", "--porcelain"]).await {
        Ok(status) if status.is_empty() => {}
        Ok(_) => return Refresh::Skipped("the worktree has uncommitted changes".to_owned()),
        Err(error) => return Refresh::Skipped(error),
    }
    // The same identity every other nucleos-made commit uses, so a machine without a global git
    // identity can still merge.
    let Err(error) = git(
        worktree,
        &[
            "-c",
            "user.name=nucleos",
            "-c",
            "user.email=nucleos@localhost",
            "merge",
            "--no-edit",
            &target_ref,
        ],
    )
    .await
    else {
        return Refresh::Merged;
    };
    let files = git(worktree, &["diff", "--name-only", "--diff-filter=U"])
        .await
        .unwrap_or_default();
    let _ = git(worktree, &["merge", "--abort"]).await;
    let files: Vec<String> = files.lines().map(str::to_owned).collect();
    if files.is_empty() {
        Refresh::Skipped(error)
    } else {
        Refresh::Conflict(files)
    }
}

/// The result of [`before_submit`].
pub(super) enum Gate {
    /// Submit the branch now.
    Go,
    /// The tick is spent (waiting, asked the owner, or the node was started again).
    Done,
}

/// Runs the hold and the refresh for a green branch about to be submitted.
pub(super) async fn before_submit(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    node: Option<&str>,
    repo: &crate::execution::vcs::ResolvedRepo,
    parks: &mut Vec<Park>,
) -> Result<Gate, String> {
    let pool = &state.pool;
    let Ok(MergeDecision::Proceed { source, target }) = check_may_merge(&job.manifest, name) else {
        return Ok(Gate::Go);
    };
    let (Ok(from), Ok(into)) = (VcsBranch::new(&source), VcsBranch::new(&target)) else {
        return Ok(Gate::Go);
    };
    let op = Op::Merge {
        source: from,
        target: into,
    };
    match evaluate(&history(pool, repo.project_id(), &op).await?, Utc::now()) {
        Hold::Go => {}
        Hold::Wait => return Ok(Gate::Done),
        Hold::Ask { failures } => {
            let parked = job
                .manifest
                .branches
                .get(name)
                .is_some_and(|branch| branch.extra.contains_key(HOLD_PARKED));
            if !parked {
                if let Some(branch) = job.manifest.branches.get_mut(name) {
                    branch.extra.insert(HOLD_PARKED.to_owned(), json!(true));
                }
                persist(pool, job).await?;
                if let Some(node) = node {
                    parks.push((
                        node.to_owned(),
                        format!(
                            "The merge of {source} into {target} failed {failures} times in a row and is no longer submitted automatically; check the queue's last failure."
                        ),
                    ));
                }
            }
            return Ok(Gate::Done);
        }
    }

    let (Some(node), Some(worktree)) = (
        node,
        job.manifest
            .branches
            .get(name)
            .and_then(|branch| branch.worktree.clone()),
    ) else {
        return Ok(Gate::Go);
    };
    if !Path::new(&worktree).join(".git").exists() {
        return Ok(Gate::Go);
    }
    let ctx = super::checkpoint_ctx::for_branch(job, name, false);
    if crate::execution::worktree::checkpoint_for(Path::new(&worktree), &ctx)
        .await
        .is_err()
    {
        return Ok(Gate::Go);
    }
    match refresh_leaf(&worktree, &source, &target).await {
        Refresh::UpToDate | Refresh::NotNeeded | Refresh::Merged => Ok(Gate::Go),
        Refresh::Skipped(why) => {
            tracing::info!(job = %job.id, branch = name, %why, "leaf refresh skipped");
            Ok(Gate::Go)
        }
        Refresh::Conflict(files) => {
            // Counted like a conflicted merge request, so the ladder's attempts bound the loop.
            if let Some(branch) = job.manifest.branches.get_mut(name) {
                let attempts = branch
                    .extra
                    .get("conflict_attempts")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                branch
                    .extra
                    .insert("conflict_attempts".to_owned(), json!(attempts + 1));
                branch.extra.remove("conflict_request_id");
            }
            let reason = format!(
                "merging {target} into the branch before it is submitted conflicts in: {}",
                files.join(", ")
            );
            if merge_recovery::resolve_in_tree(state, job, name, node, &reason).await? {
                Ok(Gate::Done)
            } else {
                Ok(Gate::Go)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(statuses: &[&str], age: i64) -> Vec<(String, DateTime<Utc>)> {
        let at = Utc::now() - chrono::Duration::seconds(age);
        statuses.iter().map(|s| ((*s).to_owned(), at)).collect()
    }

    #[test]
    fn no_failures_goes() {
        assert_eq!(
            evaluate(&rows(&["succeeded", "failed"], 1), Utc::now()),
            Hold::Go
        );
        assert_eq!(evaluate(&[], Utc::now()), Hold::Go);
    }

    #[test]
    fn a_fresh_failure_waits_and_an_old_one_goes() {
        assert_eq!(evaluate(&rows(&["failed"], 5), Utc::now()), Hold::Wait);
        assert_eq!(evaluate(&rows(&["failed"], 31), Utc::now()), Hold::Go);
    }

    #[test]
    fn each_failure_doubles_the_wait() {
        // Three in a row wait 120 s: 100 s ago is still inside it, 130 s is not.
        let three = ["failed", "failed", "failed"];
        assert_eq!(evaluate(&rows(&three, 100), Utc::now()), Hold::Wait);
        assert_eq!(evaluate(&rows(&three, 130), Utc::now()), Hold::Go);
    }

    #[test]
    fn a_conflict_is_not_delayed() {
        assert_eq!(evaluate(&rows(&["escalated"], 1), Utc::now()), Hold::Go);
    }

    #[test]
    fn the_cap_asks_the_owner_however_old_the_failures_are() {
        let many = vec!["failed"; MAX_CONSECUTIVE_FAILURES];
        assert_eq!(
            evaluate(&rows(&many, 100_000), Utc::now()),
            Hold::Ask {
                failures: MAX_CONSECUTIVE_FAILURES
            }
        );
        let mixed = [
            "escalated",
            "failed",
            "escalated",
            "failed",
            "escalated",
            "failed",
        ];
        assert!(matches!(
            evaluate(&rows(&mixed, 1), Utc::now()),
            Hold::Ask { .. }
        ));
    }

    #[test]
    fn a_success_breaks_the_run() {
        let mut history = rows(&["failed"; 3], 100_000);
        history.extend(rows(&["succeeded"], 100_000));
        history.extend(rows(&["failed"; 3], 100_000));
        assert_eq!(evaluate(&history, Utc::now()), Hold::Go);
    }

    fn run(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn write_commit(dir: &Path, file: &str, text: &str, message: &str) {
        std::fs::write(dir.join(file), text).expect("write");
        run(dir, &["add", "-A"]);
        run(dir, &["commit", "-m", message]);
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        run(dir.path(), &["init", "-b", "feature"]);
        write_commit(dir.path(), "a.txt", "one\n", "base");
        run(dir.path(), &["checkout", "-b", "leaf"]);
        dir
    }

    #[tokio::test]
    async fn a_leaf_behind_its_parent_that_merges_cleanly_is_not_synced() {
        let dir = repo();
        write_commit(dir.path(), "leaf.txt", "x\n", "leaf work");
        run(dir.path(), &["checkout", "feature"]);
        write_commit(dir.path(), "other.txt", "y\n", "parent moved");
        run(dir.path(), &["checkout", "leaf"]);

        let root = dir.path().to_str().expect("utf8");
        let before = git(root, &["rev-parse", "HEAD"]).await.expect("head");
        assert_eq!(
            refresh_leaf(root, "leaf", "feature").await,
            Refresh::NotNeeded
        );
        assert_eq!(git(root, &["rev-parse", "HEAD"]).await, Ok(before.clone()));
        assert!(!dir.path().join("other.txt").exists());

        // The queue's landing of the unsynced leaf still reads as landed.
        run(dir.path(), &["checkout", "feature"]);
        run(dir.path(), &["merge", "--squash", "leaf"]);
        let message =
            crate::execution::git_exec::landing_message("land", &[], "leaf", before.trim());
        run(dir.path(), &["commit", "-m", &message]);
        let deadline = Instant::now() + OPERATION_TIMEOUT;
        assert_eq!(
            is_landed(dir.path(), "leaf", "feature", deadline).await,
            Ok(true)
        );
    }

    #[tokio::test]
    async fn a_leaf_that_took_its_parent_by_a_squash_is_up_to_date() {
        let dir = repo();
        write_commit(dir.path(), "leaf.txt", "x\n", "leaf work");
        run(dir.path(), &["checkout", "feature"]);
        write_commit(dir.path(), "other.txt", "y\n", "parent moved");
        let root = dir.path().to_str().expect("utf8");
        let tip = git(root, &["rev-parse", "HEAD"]).await.expect("tip");
        run(dir.path(), &["checkout", "leaf"]);
        run(dir.path(), &["merge", "--squash", "feature"]);
        let message =
            crate::execution::git_exec::landing_message("sync", &[], "feature", tip.trim());
        run(dir.path(), &["commit", "-m", &message]);

        assert_eq!(
            refresh_leaf(root, "leaf", "feature").await,
            Refresh::UpToDate
        );
    }

    #[tokio::test]
    async fn a_leaf_holding_its_parents_tip_is_up_to_date() {
        let dir = repo();
        write_commit(dir.path(), "leaf.txt", "x\n", "leaf work");
        let root = dir.path().to_str().expect("utf8");
        assert_eq!(
            refresh_leaf(root, "leaf", "feature").await,
            Refresh::UpToDate
        );
    }

    #[tokio::test]
    async fn a_conflicting_parent_is_reported_with_its_files_and_aborted() {
        let dir = repo();
        write_commit(dir.path(), "a.txt", "leaf\n", "leaf edit");
        run(dir.path(), &["checkout", "feature"]);
        write_commit(dir.path(), "a.txt", "parent\n", "parent edit");
        run(dir.path(), &["checkout", "leaf"]);

        let root = dir.path().to_str().expect("utf8");
        assert_eq!(
            refresh_leaf(root, "leaf", "feature").await,
            Refresh::Conflict(vec!["a.txt".to_owned()])
        );
        // The abort checks the file out again, so `core.autocrlf` may give it CRLF on Windows.
        let content = std::fs::read_to_string(dir.path().join("a.txt")).expect("read");
        assert_eq!(content.replace("\r\n", "\n"), "leaf\n");
        assert!(!dir.path().join(".git").join("MERGE_HEAD").exists());
    }

    #[tokio::test]
    async fn a_worktree_on_another_branch_is_left_alone() {
        let dir = repo();
        let root = dir.path().to_str().expect("utf8");
        assert!(matches!(
            refresh_leaf(root, "other", "feature").await,
            Refresh::Skipped(_)
        ));
    }
}
