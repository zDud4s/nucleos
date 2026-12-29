//! The gate autonomous removal of a worktree goes through: the work is proven to be in the promoted
//! branch, or the tree and its branch stay and are reported.

use super::tree_state::git_text;
use super::*;
use crate::execution::git_exec::OPERATION_TIMEOUT;
use crate::execution::git_exec::proven::{promoted_branch, proven_in_promoted};
use std::time::Instant;

/// The feed kind of a worktree that is left in place.
const KEPT_KIND: &str = "worktree_kept";

/// A directory with no `.git` of its own: what a removal leaves behind, not a checkout. Git run
/// inside it would answer for whatever repository encloses it.
pub(super) fn is_leftover(path: &Path) -> bool {
    path.is_dir() && std::fs::symlink_metadata(path.join(".git")).is_err()
}

/// Whether anything but empty directories is under `dir`. A link counts, and so does anything that
/// cannot be read.
pub(super) fn holds_files(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return true;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return true;
        };
        match entry.file_type() {
            Ok(kind) if kind.is_dir() && !kind.is_symlink() => {
                if holds_files(&entry.path()) {
                    return true;
                }
            }
            _ => return true,
        }
    }
    false
}

/// Whether the commit checked out at `path` and the tip of `branch` are both proven to be in the
/// promoted branch; `Err` says why not. A checkout or branch that does not exist holds no work.
pub(super) async fn proven_work(
    project_id: &str,
    project_root: &Path,
    path: &Path,
    branch: &str,
) -> Result<(), String> {
    let deadline = Instant::now() + OPERATION_TIMEOUT;
    let promoted = promoted_branch(project_id, project_root, deadline).await?;

    let mut tips = Vec::new();
    if path.is_dir() && !is_leftover(path) {
        let head = head_sha(path)
            .await
            .map_err(|error| format!("its HEAD cannot be read: {error}"))?;
        tips.push(head);
    }
    let reference = format!("refs/heads/{branch}");
    let exists = git_text(
        project_root,
        &["rev-parse", "--verify", "--quiet", &reference],
        None,
    )
    .await
    .is_ok();
    if exists {
        tips.push(reference);
    }

    for tip in tips {
        if !proven_in_promoted(project_root, &tip, &promoted, None, deadline).await? {
            return Err(format!("its work is not proven to be in «{promoted}»"));
        }
    }
    Ok(())
}

/// Why autonomous cleanup must leave this worktree, or `None` when it may be removed. A leftover
/// directory is kept exactly when it holds files, and a path that is not there has nothing to keep
/// (its branch is judged where it is deleted).
pub(super) async fn kept_reason(
    project_id: &str,
    project_root: &Path,
    path: &Path,
    branch: &str,
) -> Option<String> {
    if !path.exists() {
        return None;
    }
    if is_leftover(path) {
        return holds_files(path)
            .then(|| "it is no longer a git checkout and still holds files".to_owned());
    }
    if path.is_dir() {
        match operation_in_progress(path).await {
            Ok(None) => {}
            Ok(Some(operation)) => return Some(format!("a {operation} is in progress in it")),
            Err(error) => return Some(format!("its state cannot be read: {error}")),
        }
        match git_text(
            path,
            &["status", "--porcelain", "--untracked-files=all"],
            None,
        )
        .await
        {
            Ok(status) if status.is_empty() => {}
            Ok(_) => return Some("it has uncommitted changes".to_owned()),
            Err(error) => return Some(format!("its state cannot be read: {error}")),
        }
    }
    proven_work(project_id, project_root, path, branch)
        .await
        .err()
}

/// Says in the feed that a worktree was left in place: once, and again only when the reason changes.
pub(super) async fn report_kept(
    pool: &SqlitePool,
    project_id: &str,
    name: &str,
    reason: &str,
    run_id: Option<i64>,
    subject: Option<&feed::Subject>,
) {
    let prefix = format!("kept the worktree «{name}»:");
    let summary = format!("{prefix} {reason}");
    let repeated = feed::latest_summary(pool, KEPT_KIND, run_id, &prefix)
        .await
        .ok()
        .flatten()
        .is_some_and(|last| last == summary);
    if repeated {
        tracing::debug!(name, reason, "worktree still kept for the same reason");
        return;
    }
    let _ = feed::append(pool, Some(project_id), KEPT_KIND, &summary, run_id, subject).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::git_exec::{self, testkit};

    const PROJECT: &str = "project-a";

    struct Fixture {
        pool: SqlitePool,
        _container: tempfile::TempDir,
        repo: PathBuf,
        tree: PathBuf,
        branch: String,
        run_id: i64,
    }

    fn git(repo: &Path, args: &[&str]) -> std::process::Output {
        std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .expect("git should start")
    }

    fn ok(repo: &Path, args: &[&str]) -> String {
        let output = git(repo, args);
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn commit(tree: &Path, file: &str, content: &str) {
        std::fs::write(tree.join(file), content).expect("write the file");
        ok(tree, &["add", "-A"]);
        ok(tree, &["commit", "-q", "-m", content]);
    }

    /// A completed run's worktree beside a repository on `master`, recorded long enough ago to be
    /// collectable.
    async fn fixture() -> Fixture {
        let pool = crate::testdb::fresh_pool().await;
        let (container, repo) = testkit::init_contained_repo("nucleos-proof-");
        ok(&repo, &["branch", "-M", "master"]);
        commit(&repo, "seed.txt", "a");
        let run_id = sqlx::query(
            "INSERT INTO runs (project_id, cwd, prompt, status, created_at, completed_at)
             VALUES (?, '/project/a', 'p', 'completed', '2026-07-09T00:00:00+00:00',
                     '2026-07-09T00:00:00+00:00')",
        )
        .bind(PROJECT)
        .execute(&pool)
        .await
        .expect("insert the run")
        .last_insert_rowid();
        let branch = format!("nucleos/run-{run_id}");
        let tree = container.path().join(format!("run-{run_id}"));
        ok(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &branch,
                tree.to_str().expect("utf8 path"),
            ],
        );
        record(
            &pool,
            Owner::Run(run_id),
            PROJECT,
            repo.to_str().expect("utf8 path"),
            tree.to_str().expect("utf8 path"),
            &branch,
            None,
        )
        .await
        .expect("record the worktree");
        Fixture {
            pool,
            _container: container,
            repo,
            tree,
            branch,
            run_id,
        }
    }

    async fn collect(fixture: &Fixture) {
        let now = chrono::DateTime::parse_from_rfc3339("2026-07-19T00:00:00+00:00")
            .expect("timestamp")
            .with_timezone(&chrono::Utc);
        gc_pass(&fixture.pool, now, chrono::Duration::hours(72), &[]).await;
    }

    fn has_branch(fixture: &Fixture) -> bool {
        git(
            &fixture.repo,
            &["rev-parse", "--verify", "--quiet", &fixture.branch],
        )
        .status
        .success()
    }

    fn squash_land(fixture: &Fixture) {
        let tip = ok(&fixture.repo, &["rev-parse", &fixture.branch]);
        let message = git_exec::landing_message("land", &[], &fixture.branch, &tip);
        ok(&fixture.repo, &["merge", "-q", "--squash", &fixture.branch]);
        ok(&fixture.repo, &["commit", "-q", "-m", &message]);
    }

    async fn retired(fixture: &Fixture) -> bool {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT removed_at FROM worktrees WHERE owner_kind = 'run' AND owner_id = ?",
        )
        .bind(fixture.run_id)
        .fetch_one(&fixture.pool)
        .await
        .expect("read the row")
        .is_some()
    }

    async fn kept_lines(fixture: &Fixture) -> Vec<String> {
        sqlx::query_scalar("SELECT summary FROM feed WHERE kind = ? ORDER BY id")
            .bind(KEPT_KIND)
            .fetch_all(&fixture.pool)
            .await
            .expect("read the feed")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_squash_landed_and_promoted_run_loses_its_worktree_and_branch() {
        let fixture = fixture().await;
        commit(&fixture.tree, "work.txt", "work");
        squash_land(&fixture);

        collect(&fixture).await;

        assert!(!fixture.tree.exists());
        assert!(!has_branch(&fixture));
        assert!(!ok(&fixture.repo, &["for-each-ref", "refs/nucleos/discarded"]).is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn work_landed_only_in_integration_is_kept_until_promotion() {
        let fixture = fixture().await;
        commit(&fixture.tree, "work.txt", "work");
        ok(&fixture.repo, &["checkout", "-q", "-b", "integration"]);
        squash_land(&fixture);
        ok(&fixture.repo, &["checkout", "-q", "master"]);

        collect(&fixture).await;
        assert!(fixture.tree.exists());
        assert!(has_branch(&fixture));

        ok(&fixture.repo, &["merge", "-q", "--ff-only", "integration"]);
        collect(&fixture).await;
        assert!(!fixture.tree.exists());
        assert!(!has_branch(&fixture));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_dirty_worktree_is_kept_and_reported_once() {
        let fixture = fixture().await;
        std::fs::write(fixture.tree.join("draft.txt"), "draft").expect("write the draft");

        collect(&fixture).await;
        collect(&fixture).await;

        assert!(fixture.tree.join("draft.txt").exists());
        assert!(has_branch(&fixture));
        let lines = kept_lines(&fixture).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("uncommitted"), "{lines:?}");
    }

    /// Leaves a revert of an older commit stopped on its conflict.
    fn stop_a_revert(tree: &Path) {
        let output = git(tree, &["revert", "--no-edit", "HEAD~1"]);
        assert!(!output.status.success(), "the revert must conflict");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_stopped_revert_of_promoted_work_is_aborted_and_collected() {
        let fixture = fixture().await;
        commit(&fixture.tree, "seed.txt", "b");
        commit(&fixture.tree, "seed.txt", "c");
        ok(
            &fixture.repo,
            &["merge", "-q", "--ff-only", &fixture.branch],
        );
        stop_a_revert(&fixture.tree);

        collect(&fixture).await;

        assert!(!fixture.tree.exists());
        assert!(!has_branch(&fixture));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_stopped_revert_of_unproven_work_is_kept() {
        let fixture = fixture().await;
        commit(&fixture.tree, "seed.txt", "b");
        commit(&fixture.tree, "seed.txt", "c");
        stop_a_revert(&fixture.tree);

        collect(&fixture).await;

        assert_eq!(
            operation_in_progress(&fixture.tree)
                .await
                .expect("read the state"),
            Some("revert")
        );
        let lines = kept_lines(&fixture).await;
        assert!(lines[0].contains("revert"), "{lines:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_leftover_with_files_is_kept_reported_once_and_not_retried() {
        let fixture = fixture().await;
        std::fs::remove_file(fixture.tree.join(".git")).expect("drop the .git file");

        collect(&fixture).await;
        collect(&fixture).await;

        assert!(fixture.tree.join("seed.txt").exists());
        assert!(retired(&fixture).await);
        assert_eq!(kept_lines(&fixture).await.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_empty_leftover_is_removed() {
        let fixture = fixture().await;
        std::fs::remove_file(fixture.tree.join(".git")).expect("drop the .git file");
        std::fs::remove_file(fixture.tree.join("seed.txt")).expect("empty the directory");

        collect(&fixture).await;

        assert!(!fixture.tree.exists());
        assert!(retired(&fixture).await);
    }
}
