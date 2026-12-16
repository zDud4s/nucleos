//! Garbage-collects the branches the daemon's own work leaves behind:
//! `tree/*`, `fix/ticket-*` and the `nucleos/run-<n>` of terminal runs.
//!
//! A branch is deleted only when **nothing live holds it** — no tree job that is not `finished`
//! names it, no run that is not terminal owns it, no worktree has it checked out — and it is either
//! already landed on the integration branch (`git_exec::is_landed`, so nothing is lost) or has
//! not moved for [`BRANCH_GRACE_DAYS`]. Anything else is left alone, whatever its name.
//!
//! The first pass of a project never deletes: it writes the list it *would* delete to the feed as a
//! `dry-run` line (nothing is deleted in silence), and the passes after it delete for real. A row in
//! `branch_gc_dry_runs` is the marker, so a restart does not repeat it.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use crate::execution::git_exec;
use crate::execution::land::{self, IntegrationBranch};

/// A branch no job or run holds and whose tip is not in the integration branch is deleted once its
/// tip is this many days old.
pub const BRANCH_GRACE_DAYS: i64 = 7;
/// Feed kind of both the dry-run line and the deletion lines.
pub const FEED_KIND: &str = "branch_gc";

/// The branch families this pass owns; every other branch is never touched.
const OWNED_PREFIXES: [&str; 3] = ["tree/", "fix/ticket-", "nucleos/run-"];
/// Run statuses after which the run's branch is no longer in use.
const TERMINAL_RUN_STATUSES: [&str; 5] = [
    "completed",
    "failed",
    "timed_out",
    "cancelled",
    "interrupted",
];
/// The most branches one pass deletes, so a first real pass over hundreds does not hold the tick.
const MAX_DELETES_PER_PASS: usize = 100;
/// The most names a feed line spells out; the rest is a count.
const MAX_LISTED: usize = 40;
/// Git budget of one project's pass.
const BUDGET: Duration = Duration::from_secs(30);

/// What one pass over one project did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pass {
    /// Nothing could be decided (no integration branch).
    Skipped(&'static str),
    /// The one-off dry-run: these branches would be deleted, none was.
    DryRun(Vec<String>),
    /// These branches were deleted.
    Deleted(Vec<String>),
}

struct Branch {
    name: String,
    tip: String,
    committed: i64,
}

/// Runs [`gc_project`] for every project with a folder. Fail-open: a failed project is logged.
pub async fn gc_all(pool: &SqlitePool) {
    let projects: Vec<(String, String)> = match sqlx::query_as(
        "SELECT project_id, project_root FROM autopilot_state WHERE project_root IS NOT NULL",
    )
    .fetch_all(pool)
    .await
    {
        Ok(projects) => projects,
        Err(error) => {
            tracing::warn!(%error, "branch gc: could not list the projects");
            return;
        }
    };
    for (project_id, root) in projects {
        if let Err(error) = gc_project(pool, &project_id, Path::new(&root), Utc::now()).await {
            tracing::warn!(project = %project_id, %error, "branch gc: pass failed");
        }
    }
}

/// One pass over one project; see the module doc for the rule.
pub async fn gc_project(
    pool: &SqlitePool,
    project_id: &str,
    root: &Path,
    now: DateTime<Utc>,
) -> Result<Pass, String> {
    let deadline = std::time::Instant::now() + BUDGET;
    let target = match land::integration_branch_reading(pool, project_id, deadline).await? {
        IntegrationBranch::Declared { branch } | IntegrationBranch::Derived { branch } => branch,
        IntegrationBranch::Stale { .. } | IntegrationBranch::Unknown { .. } => {
            return Ok(Pass::Skipped("no integration branch"));
        }
    };
    let mut held = held_by_worktrees(root).await?;
    held.extend(held_by_jobs(pool).await.map_err(|e| e.to_string())?);
    held.extend(held_by_runs(pool).await.map_err(|e| e.to_string())?);

    let cutoff = now.timestamp() - BRANCH_GRACE_DAYS * 86_400;
    let mut doomed = Vec::new();
    for branch in owned_branches(root).await? {
        if held.contains(&branch.name) {
            continue;
        }
        // The cheap test first: an old tip needs no git question.
        let collectable = branch.committed < cutoff
            || git_exec::is_landed(root, &branch.tip, &target, deadline)
                .await
                .unwrap_or(false);
        if collectable {
            doomed.push(branch.name);
        }
    }

    if !dry_run_done(pool, project_id)
        .await
        .map_err(|e| e.to_string())?
    {
        feed(
            pool,
            project_id,
            &line("dry-run: would remove", &doomed, doomed.len()),
        )
        .await;
        mark_dry_run_done(pool, project_id, now)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(Pass::DryRun(doomed));
    }
    doomed.truncate(MAX_DELETES_PER_PASS);
    let mut deleted = Vec::new();
    for name in doomed {
        // `-D` refuses a branch checked out in a worktree: a second guard behind `held`.
        let args = [OsStr::new("branch"), OsStr::new("-D"), OsStr::new(&name)];
        match git_exec::run_git(root, &args, Duration::from_secs(10)).await {
            Ok(result) if result.succeeded() => deleted.push(name),
            Ok(result) => {
                tracing::warn!(branch = %name, output = %result.output_tail.trim(), "branch gc: could not delete");
            }
            Err(error) => tracing::warn!(branch = %name, %error, "branch gc: could not delete"),
        }
    }
    if !deleted.is_empty() {
        feed(pool, project_id, &line("removed", &deleted, deleted.len())).await;
    }
    Ok(Pass::Deleted(deleted))
}

fn line(what: &str, names: &[String], total: usize) -> String {
    let shown: Vec<&str> = names.iter().take(MAX_LISTED).map(String::as_str).collect();
    let more = total.saturating_sub(shown.len());
    let tail = if more > 0 {
        format!(" (+{more} more)")
    } else {
        String::new()
    };
    let noun = if total == 1 { "branch" } else { "branches" };
    format!("{what} {total} {noun}: {}{tail}", shown.join(", "))
}

async fn feed(pool: &SqlitePool, project_id: &str, text: &str) {
    if let Err(error) =
        crate::feed::append(pool, Some(project_id), FEED_KIND, text, None, None).await
    {
        tracing::warn!(project = %project_id, %error, "branch gc: could not write the feed line");
    }
}

async fn dry_run_done(pool: &SqlitePool, project_id: &str) -> sqlx::Result<bool> {
    let found: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM branch_gc_dry_runs WHERE project_id = ?")
            .bind(project_id)
            .fetch_optional(pool)
            .await?;
    Ok(found.is_some())
}

async fn mark_dry_run_done(
    pool: &SqlitePool,
    project_id: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query("INSERT OR IGNORE INTO branch_gc_dry_runs (project_id, done_at) VALUES (?, ?)")
        .bind(project_id)
        .bind(now.to_rfc3339())
        .execute(pool)
        .await?;
    Ok(())
}

/// Local branches of the families this pass owns, with the tip and its committer time.
async fn owned_branches(root: &Path) -> Result<Vec<Branch>, String> {
    let args = [
        OsStr::new("for-each-ref"),
        OsStr::new("--format=%(refname:short)%09%(objectname)%09%(committerdate:unix)"),
        OsStr::new("refs/heads"),
    ];
    let out = git_exec::run_git(root, &args, BUDGET).await?;
    if !out.succeeded() {
        return Err(format!(
            "could not list branches: {}",
            out.output_tail.trim()
        ));
    }
    Ok(out
        .stdout
        .lines()
        .filter_map(|row| {
            let mut cols = row.split('\t');
            let name = cols.next()?.trim();
            let tip = cols.next()?.trim();
            let committed = cols.next()?.trim().parse().ok()?;
            OWNED_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
                .then(|| Branch {
                    name: name.to_owned(),
                    tip: tip.to_owned(),
                    committed,
                })
        })
        .collect())
}

/// Branches checked out in any worktree of the repository (the main one included).
async fn held_by_worktrees(root: &Path) -> Result<HashSet<String>, String> {
    let args = [
        OsStr::new("worktree"),
        OsStr::new("list"),
        OsStr::new("--porcelain"),
    ];
    let out = git_exec::run_git(root, &args, BUDGET).await?;
    if !out.succeeded() {
        return Err(format!(
            "could not list worktrees: {}",
            out.output_tail.trim()
        ));
    }
    Ok(out
        .stdout
        .lines()
        .filter_map(|l| l.strip_prefix("branch refs/heads/"))
        .map(|b| b.trim().to_owned())
        .collect())
}

/// Branches a job that is not `finished` names (its feature branch or any branch of its manifest),
/// plus the branch of every live worktree row. Conservative on purpose: a manifest that merely
/// mentions a name keeps it.
async fn held_by_jobs(pool: &SqlitePool) -> sqlx::Result<HashSet<String>> {
    let jobs: Vec<(Option<String>, String)> =
        sqlx::query_as("SELECT feature_branch, manifest FROM tree_jobs WHERE state != 'finished'")
            .fetch_all(pool)
            .await?;
    let mut held = HashSet::new();
    let mut manifests = Vec::new();
    for (feature, manifest) in jobs {
        held.extend(feature);
        manifests.push(manifest);
    }
    // A manifest names its branches as JSON strings; collect every quoted owned-prefix name.
    for manifest in manifests {
        for piece in manifest.split('"') {
            if OWNED_PREFIXES.iter().any(|p| piece.starts_with(p)) {
                held.insert(piece.to_owned());
            }
        }
    }
    let live: Vec<(String,)> =
        sqlx::query_as("SELECT branch FROM worktrees WHERE removed_at IS NULL")
            .fetch_all(pool)
            .await?;
    held.extend(live.into_iter().map(|(b,)| b));
    Ok(held)
}

/// `nucleos/run-<n>` of every run that is not terminal.
async fn held_by_runs(pool: &SqlitePool) -> sqlx::Result<HashSet<String>> {
    let placeholders = vec!["?"; TERMINAL_RUN_STATUSES.len()].join(", ");
    let sql = format!("SELECT id FROM runs WHERE status NOT IN ({placeholders})");
    // Safe by construction: `sql` only interpolates `?` placeholders; statuses are bound.
    let mut query = sqlx::query_as::<_, (i64,)>(sqlx::AssertSqlSafe(sql));
    for status in TERMINAL_RUN_STATUSES {
        query = query.bind(status);
    }
    Ok(query
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|(id,)| format!("nucleos/run-{id}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::git_exec::testkit;
    use std::path::PathBuf;

    const PROJECT: &str = "alpha";

    fn git(repo: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .expect("git should start");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn branches(repo: &Path) -> Vec<String> {
        git(
            repo,
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        )
        .lines()
        .map(str::to_owned)
        .collect()
    }

    /// A branch with its own commit, so its tip is not in master; back on master afterwards.
    fn unmerged(repo: &Path, name: &str) {
        git(repo, &["checkout", "-q", "-b", name]);
        std::fs::write(repo.join(format!("{}.txt", name.replace('/', "_"))), "x\n").unwrap();
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-q", "-m", name]);
        git(repo, &["checkout", "-q", "master"]);
    }

    async fn setup() -> (SqlitePool, tempfile::TempDir, PathBuf) {
        let pool = crate::testdb::fresh_pool().await;
        let (container, repo) = testkit::init_contained_repo("nucleos-branch-gc-");
        git(&repo, &["branch", "-M", "master"]);
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root, integration_branch)
             VALUES (?, 'active', ?, 'master')",
        )
        .bind(PROJECT)
        .bind(repo.to_string_lossy().into_owned())
        .execute(&pool)
        .await
        .expect("register the project");
        (pool, container, repo)
    }

    async fn pass(pool: &SqlitePool, repo: &Path, now: DateTime<Utc>) -> Pass {
        gc_project(pool, PROJECT, repo, now)
            .await
            .expect("the pass runs")
    }

    /// Runs the one-off dry-run so the next pass deletes for real.
    async fn past_the_dry_run(pool: &SqlitePool, repo: &Path) {
        assert!(matches!(
            pass(pool, repo, Utc::now()).await,
            Pass::DryRun(_)
        ));
    }

    async fn feed_lines(pool: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT summary FROM feed WHERE kind = ? ORDER BY id")
            .bind(FEED_KIND)
            .fetch_all(pool)
            .await
            .expect("read the feed")
    }

    #[tokio::test]
    async fn the_first_pass_lists_to_the_feed_and_deletes_nothing() {
        let (pool, _c, repo) = setup().await;
        git(&repo, &["branch", "tree/merged"]);
        let first = pass(&pool, &repo, Utc::now()).await;
        assert_eq!(first, Pass::DryRun(vec!["tree/merged".to_owned()]));
        assert!(branches(&repo).contains(&"tree/merged".to_owned()));
        let lines = feed_lines(&pool).await;
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("dry-run"), "{lines:?}");
        assert!(lines[0].contains("tree/merged"), "{lines:?}");
    }

    #[tokio::test]
    async fn the_dry_run_marker_lives_in_its_own_table_not_the_feed() {
        let (pool, _c, repo) = setup().await;
        assert!(!dry_run_done(&pool, PROJECT).await.unwrap());
        assert!(matches!(
            pass(&pool, &repo, Utc::now()).await,
            Pass::DryRun(_)
        ));
        assert!(dry_run_done(&pool, PROJECT).await.unwrap());
        // A feed line alone is not the marker.
        sqlx::query("DELETE FROM feed WHERE kind = ?")
            .bind(FEED_KIND)
            .execute(&pool)
            .await
            .unwrap();
        assert!(dry_run_done(&pool, PROJECT).await.unwrap());
        assert!(!dry_run_done(&pool, "other").await.unwrap());
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "EXPLAIN QUERY PLAN SELECT 1 FROM branch_gc_dry_runs WHERE project_id = ?",
        )
        .bind(PROJECT)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert!(plan.iter().all(|step| !step.3.contains("SCAN")), "{plan:?}");
    }

    #[tokio::test]
    async fn after_the_dry_run_a_merged_branch_goes_and_a_young_unmerged_one_stays() {
        let (pool, _c, repo) = setup().await;
        git(&repo, &["branch", "tree/merged"]);
        unmerged(&repo, "tree/young");
        past_the_dry_run(&pool, &repo).await;
        let second = pass(&pool, &repo, Utc::now()).await;
        assert_eq!(second, Pass::Deleted(vec!["tree/merged".to_owned()]));
        let left = branches(&repo);
        assert!(!left.contains(&"tree/merged".to_owned()), "{left:?}");
        assert!(left.contains(&"tree/young".to_owned()), "{left:?}");
        assert!(feed_lines(&pool).await[1].starts_with("removed 1 branch: tree/merged"));
    }

    #[tokio::test]
    async fn a_young_branch_is_collectable_only_once_it_is_squash_landed() {
        let (pool, _c, repo) = setup().await;
        unmerged(&repo, "tree/squashed");
        past_the_dry_run(&pool, &repo).await;
        assert_eq!(pass(&pool, &repo, Utc::now()).await, Pass::Deleted(vec![]));

        let tip = git(&repo, &["rev-parse", "tree/squashed"]);
        let message = git_exec::landing_message("land", &[], "tree/squashed", &tip);
        git(&repo, &["merge", "-q", "--squash", "tree/squashed"]);
        git(&repo, &["commit", "-q", "-m", &message]);
        assert_eq!(
            pass(&pool, &repo, Utc::now()).await,
            Pass::Deleted(vec!["tree/squashed".to_owned()])
        );
    }

    #[tokio::test]
    async fn an_unmerged_branch_older_than_the_grace_is_deleted() {
        let (pool, _c, repo) = setup().await;
        unmerged(&repo, "fix/ticket-9");
        past_the_dry_run(&pool, &repo).await;
        let later = Utc::now() + chrono::Duration::days(BRANCH_GRACE_DAYS + 1);
        assert_eq!(
            pass(&pool, &repo, later).await,
            Pass::Deleted(vec!["fix/ticket-9".to_owned()])
        );
    }

    #[tokio::test]
    async fn a_branch_of_a_live_job_is_never_deleted() {
        let (pool, _c, repo) = setup().await;
        git(&repo, &["branch", "tree/held"]);
        git(&repo, &["branch", "fix/ticket-3"]);
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, project_id, feature_branch, goal, state,
                                    manifest, created_at, updated_at)
             VALUES ('j1', 'n1', ?, 'fix/ticket-3', 'g', 'open',
                     '{\"branches\":{\"a\":{\"git_branch\":\"tree/held\"}}}', 't', 't')",
        )
        .bind(PROJECT)
        .execute(&pool)
        .await
        .expect("insert the job");
        past_the_dry_run(&pool, &repo).await;
        let later = Utc::now() + chrono::Duration::days(30);
        assert_eq!(pass(&pool, &repo, later).await, Pass::Deleted(vec![]));
        let left = branches(&repo);
        assert!(left.contains(&"tree/held".to_owned()), "{left:?}");
        assert!(left.contains(&"fix/ticket-3".to_owned()), "{left:?}");
        // Once the job is finished the same branches are fair game.
        sqlx::query("UPDATE tree_jobs SET state = 'finished'")
            .execute(&pool)
            .await
            .unwrap();
        let Pass::Deleted(gone) = pass(&pool, &repo, later).await else {
            panic!("a real pass");
        };
        assert_eq!(gone.len(), 2, "{gone:?}");
    }

    #[tokio::test]
    async fn a_branch_checked_out_in_a_worktree_is_never_deleted() {
        let (pool, container, repo) = setup().await;
        let wt = container.path().join("wt");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "tree/in-use",
                wt.to_str().unwrap(),
            ],
        );
        past_the_dry_run(&pool, &repo).await;
        let later = Utc::now() + chrono::Duration::days(30);
        assert_eq!(pass(&pool, &repo, later).await, Pass::Deleted(vec![]));
        assert!(branches(&repo).contains(&"tree/in-use".to_owned()));
    }

    #[tokio::test]
    async fn a_running_runs_branch_stays_and_a_terminal_ones_goes() {
        let (pool, _c, repo) = setup().await;
        for (id, status) in [(41, "running"), (42, "completed")] {
            sqlx::query(
                "INSERT INTO runs (id, project_id, prompt, status, created_at)
                 VALUES (?, ?, 'p', ?, 't')",
            )
            .bind(id)
            .bind(PROJECT)
            .bind(status)
            .execute(&pool)
            .await
            .expect("insert the run");
            git(&repo, &["branch", &format!("nucleos/run-{id}")]);
        }
        past_the_dry_run(&pool, &repo).await;
        assert_eq!(
            pass(&pool, &repo, Utc::now()).await,
            Pass::Deleted(vec!["nucleos/run-42".to_owned()])
        );
        assert!(branches(&repo).contains(&"nucleos/run-41".to_owned()));
    }

    #[tokio::test]
    async fn branches_outside_the_owned_families_are_never_touched() {
        let (pool, _c, repo) = setup().await;
        git(&repo, &["branch", "feat/x"]);
        past_the_dry_run(&pool, &repo).await;
        let later = Utc::now() + chrono::Duration::days(30);
        assert_eq!(pass(&pool, &repo, later).await, Pass::Deleted(vec![]));
        assert!(branches(&repo).contains(&"feat/x".to_owned()));
    }
}
