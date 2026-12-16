//! `settle_moot`: the resolver pass that marks escalated merges and rebases that no longer want a
//! person, which stops counting them and keeps `next_conflict` and `open_conflict_tickets` from
//! acting on them. The loop in `resolver.rs` only
//! calls it.

use crate::execution::git_exec::{branch_exists, is_ancestor, is_landed};
use crate::execution::land::{self, IntegrationBranch};
use crate::execution::vcs;
use std::path::Path;
use std::time::{Duration, Instant};

/// Settles the escalated or blocked merges and rebases that have stopped wanting a person.
///
/// Two arms, cheapest first. The table's own record (`vcs::settle_by_record`: a later identical
/// success, a hand-off to a resolution) needs no git. The git arm then asks the repository about
/// each open merge or rebase: a source branch that is gone settles as `source-gone`, a target
/// branch that is gone as `target-gone`, a source already landed on its target as `merged`.
///
/// For a **merge** whose source is not in its target, three more rules follow, in this order; none
/// applies to a rebase. The target is `nucleos/run-<n>` of a run that is over (`target-dead`: the
/// branch of a dead run is never deleted and the integration branch never becomes its ancestor, so
/// nothing else would ever settle it — request 784, issue #14). The source has landed on the
/// integration branch (`source-landed`). The target has landed on the integration branch
/// (`target-landed`). The integration branch is never its own evidence: a merge *from* it cannot be
/// `source-landed`, a merge *into* it not `target-landed`.
///
/// **Any git error leaves the row alone.** A repository that moved, a timeout, a missing path: none
/// of those is evidence the work is done, and a row wrongly kept costs a glance where a row wrongly
/// hidden costs the work.
pub(super) async fn settle_moot(pool: &sqlx::SqlitePool) {
    if let Err(error) = vcs::settle_by_record(pool).await {
        tracing::warn!(%error, "resolver: could not settle requests by the record");
    }
    let rows: Vec<(i64, String, String, String)> =
        match sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT id, op, args, project_root FROM vcs_requests
          WHERE {} AND op IN ('merge','rebase')",
            vcs::WANTS_A_PERSON_SQL
        )))
        .fetch_all(pool)
        .await
        {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "resolver: could not look for moot git requests");
                return;
            }
        };
    for (id, op, args, root) in rows {
        let Ok(op) = vcs::Op::from_stored(&op, &args) else {
            continue;
        };
        // `ancestor` must be in `descendant`: landed there for a merge, contained for a rebase.
        let (source, target, ancestor, descendant, is_merge) = match &op {
            vcs::Op::Merge { source, target } => (
                source.as_str(),
                target.as_str(),
                source.as_str(),
                target.as_str(),
                true,
            ),
            vcs::Op::Rebase { branch, onto, .. } => (
                branch.as_str(),
                onto.as_str(),
                onto.as_str(),
                branch.as_str(),
                false,
            ),
            _ => continue,
        };
        let root = Path::new(&root);
        // `branch_exists` answers `false` for a directory git cannot read at all, and "source-gone"
        // must mean the branch is gone, not that the repository moved: no `.git`, no verdict.
        if !root.join(".git").exists() {
            continue;
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let reason = match branch_exists(root, source, deadline).await {
            Ok(false) => "source-gone",
            Ok(true) => {
                // A target that is gone settles too: the resolver would otherwise mint a run every
                // tick whose worktree cannot be based on it, failing before the attempt is claimed.
                match branch_exists(root, target, deadline).await {
                    Ok(true) => match if is_merge {
                        is_landed(root, ancestor, descendant, deadline).await
                    } else {
                        is_ancestor(root, ancestor, descendant, deadline).await
                    } {
                        Ok(true) => "merged",
                        Ok(false) if is_merge => {
                            match merge_verdict(pool, root, source, target, deadline).await {
                                Some(reason) => reason,
                                None => continue,
                            }
                        }
                        _ => continue,
                    },
                    Ok(false) => "target-gone",
                    Err(_) => continue,
                }
            }
            Err(_) => continue,
        };
        if let Err(error) = vcs::settle(pool, id, reason).await {
            tracing::warn!(request_id = id, %error, "resolver: could not settle a moot request");
        }
    }
}

/// The three merge-only rules (`target-dead`, `source-landed`, `target-landed`) for a merge whose
/// source is not already in its target. `None`: it still wants a person, or nothing could say.
async fn merge_verdict(
    pool: &sqlx::SqlitePool,
    root: &Path,
    source: &str,
    target: &str,
    deadline: Instant,
) -> Option<&'static str> {
    if let Some(run) = run_of_branch(target)
        && run_is_over(pool, run).await == Some(true)
    {
        return Some("target-dead");
    }
    let integration = integration_branch_of(pool, root, deadline).await?;
    if source != integration
        && matches!(
            is_landed(root, source, &integration, deadline).await,
            Ok(true)
        )
    {
        return Some("source-landed");
    }
    if target != integration
        && matches!(
            is_landed(root, target, &integration, deadline).await,
            Ok(true)
        )
    {
        return Some("target-landed");
    }
    None
}

/// The branch the work of the repository at `root` lands on, read without writing anything: the
/// project's declared or derived branch when the project can be found by its root, else the first of
/// `master` and `main` the repository itself has. `None` when nothing can say — the landed rules
/// are then skipped and the row stays.
async fn integration_branch_of(
    pool: &sqlx::SqlitePool,
    root: &Path,
    deadline: Instant,
) -> Option<String> {
    let project_id: Option<String> = sqlx::query_scalar(
        "SELECT project_id FROM vcs_requests WHERE project_root = ? ORDER BY id DESC LIMIT 1",
    )
    .bind(root.to_string_lossy().into_owned())
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    if let Some(project_id) = project_id
        && let Ok(IntegrationBranch::Declared { branch } | IntegrationBranch::Derived { branch }) =
            land::integration_branch_reading(pool, &project_id, deadline).await
    {
        return Some(branch);
    }
    for candidate in ["master", "main"] {
        if matches!(branch_exists(root, candidate, deadline).await, Ok(true)) {
            return Some(candidate.to_owned());
        }
    }
    None
}

/// `n` of a `nucleos/run-<n>` branch.
fn run_of_branch(branch: &str) -> Option<i64> {
    branch.strip_prefix("nucleos/run-")?.parse().ok()
}

/// Whether run `id` is over (`runs.status` outside `running|awaiting_approval`). `None` when there
/// is no such run or the read failed: no evidence, no verdict.
async fn run_is_over(pool: &sqlx::SqlitePool, id: i64) -> Option<bool> {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
    status.map(|status| status != "running" && status != "awaiting_approval")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_at(dir: &Path, args: &[&str]) -> bool {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .expect("git should start")
            .success()
    }

    fn moot_repo(prefix: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let container = crate::execution::git_exec::testkit::space_free_tempdir(prefix);
        let repo = container.path().join("repo");
        crate::execution::git_exec::testkit::initialize_repo(&repo);
        assert!(git_at(&repo, &["branch", "-M", "master"]));
        (container, repo)
    }

    /// Commits a new file on the checked-out branch.
    fn commit(repo: &Path, file: &str) {
        std::fs::write(repo.join(file), file).unwrap();
        assert!(git_at(repo, &["add", file]));
        assert!(git_at(repo, &["commit", "-qm", file]));
    }

    /// Creates `branch` from master with one commit of its own, and goes back to master.
    fn branch_with_commit(repo: &Path, branch: &str, file: &str) {
        assert!(git_at(repo, &["checkout", "-q", "-b", branch, "master"]));
        commit(repo, file);
        assert!(git_at(repo, &["checkout", "-q", "master"]));
    }

    async fn escalated_merge(
        pool: &sqlx::SqlitePool,
        repo: &Path,
        source: &str,
        target: &str,
    ) -> i64 {
        let resolved = vcs::ResolvedRepo::synthetic("proj", "C:/repo", "proj");
        let op = vcs::Op::Merge {
            source: source.into(),
            target: target.into(),
        };
        let id = vcs::submit(pool, &resolved, &op, vcs::Origin::Shell)
            .await
            .expect("admit the merge");
        sqlx::query("UPDATE vcs_requests SET status = 'escalated', project_root = ? WHERE id = ?")
            .bind(repo.to_string_lossy().into_owned())
            .bind(id)
            .execute(pool)
            .await
            .expect("escalate it");
        id
    }

    async fn settlement_of(pool: &sqlx::SqlitePool, id: i64) -> (Option<String>, Option<String>) {
        sqlx::query_as("SELECT settled_at, settled_reason FROM vcs_requests WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("read the settlement")
    }

    /// A git error leaves a row alone and the next sweep retries, so a loaded machine may need more
    /// than one pass; the bound is only a hang guard.
    async fn settle_until_done(pool: &sqlx::SqlitePool, id: i64) {
        let guard = Instant::now() + Duration::from_secs(120);
        loop {
            settle_moot(pool).await;
            if settlement_of(pool, id).await.0.is_some() || Instant::now() >= guard {
                break;
            }
        }
    }

    async fn run_in(pool: &sqlx::SqlitePool, id: i64, status: &str) {
        sqlx::query(
            "INSERT INTO runs (id, project_id, prompt, status, mode, created_at)
             VALUES (?, 'proj', 'work', ?, 'worktree', ?)",
        )
        .bind(id)
        .bind(status)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .expect("insert the run");
    }

    #[tokio::test]
    async fn a_source_that_landed_on_master_is_settled_as_source_landed() {
        let (_container, repo) = moot_repo("nucleos-moot-source-landed-");
        branch_with_commit(&repo, "feat/tgt", "t.txt");
        branch_with_commit(&repo, "feat/src", "s.txt");
        assert!(git_at(&repo, &["merge", "-q", "--ff-only", "feat/src"]));

        let pool = crate::testdb::fresh_pool().await;
        let id = escalated_merge(&pool, &repo, "feat/src", "feat/tgt").await;
        settle_until_done(&pool, id).await;
        assert_eq!(
            settlement_of(&pool, id).await.1.as_deref(),
            Some("source-landed")
        );
    }

    #[tokio::test]
    async fn a_target_that_landed_on_master_is_settled_as_target_landed() {
        let (_container, repo) = moot_repo("nucleos-moot-target-landed-");
        branch_with_commit(&repo, "feat/src", "s.txt");
        branch_with_commit(&repo, "feat/tgt", "t.txt");
        assert!(git_at(&repo, &["merge", "-q", "--ff-only", "feat/tgt"]));

        let pool = crate::testdb::fresh_pool().await;
        let id = escalated_merge(&pool, &repo, "feat/src", "feat/tgt").await;
        settle_until_done(&pool, id).await;
        assert_eq!(
            settlement_of(&pool, id).await.1.as_deref(),
            Some("target-landed")
        );
    }

    /// Request 784's shape (#14): `master` into the branch of a dead run, of which `master` never
    /// becomes an ancestor.
    #[tokio::test]
    async fn master_into_the_branch_of_a_finished_run_is_settled_as_target_dead() {
        let (_container, repo) = moot_repo("nucleos-moot-target-dead-");
        branch_with_commit(&repo, "nucleos/run-7", "r.txt");
        commit(&repo, "m.txt");

        let pool = crate::testdb::fresh_pool().await;
        run_in(&pool, 7, "failed").await;
        let id = escalated_merge(&pool, &repo, "master", "nucleos/run-7").await;
        settle_until_done(&pool, id).await;
        assert_eq!(
            settlement_of(&pool, id).await.1.as_deref(),
            Some("target-dead")
        );
    }

    #[tokio::test]
    async fn master_into_the_branch_of_a_live_run_stays_unsettled() {
        let (_container, repo) = moot_repo("nucleos-moot-target-live-");
        branch_with_commit(&repo, "nucleos/run-8", "r.txt");
        commit(&repo, "m.txt");

        let pool = crate::testdb::fresh_pool().await;
        run_in(&pool, 8, "running").await;
        let id = escalated_merge(&pool, &repo, "master", "nucleos/run-8").await;
        settle_moot(&pool).await;
        assert_eq!(settlement_of(&pool, id).await, (None, None));
    }

    #[tokio::test]
    async fn a_live_divergent_pair_is_not_settled_by_the_landed_rules() {
        let (_container, repo) = moot_repo("nucleos-moot-divergent-");
        branch_with_commit(&repo, "feat/src", "s.txt");
        branch_with_commit(&repo, "feat/tgt", "t.txt");

        let pool = crate::testdb::fresh_pool().await;
        let id = escalated_merge(&pool, &repo, "feat/src", "feat/tgt").await;
        settle_moot(&pool).await;
        assert_eq!(settlement_of(&pool, id).await, (None, None));
    }

    #[test]
    fn only_a_nucleos_run_branch_names_a_run() {
        assert_eq!(run_of_branch("nucleos/run-784"), Some(784));
        assert_eq!(run_of_branch("nucleos/run-x"), None);
        assert_eq!(run_of_branch("feat/run-784"), None);
    }
}
