//! The worktree a failed root start left behind.
//!
//! The root branch is `queued` until `open_branch` succeeds, so a worktree already standing at the
//! root's path belongs to an earlier attempt that died half way (a crash between `git worktree add`
//! and the manifest write). `open_branch` refuses such a path, so every retry would fail the same
//! way. `clear` removes it before the retry.
//!
//! The links a worktree carries (`shell/node_modules`, a junction on Windows) are taken off first,
//! without following them: `git worktree remove` and `remove_dir_all` both follow a junction on
//! Windows and would empty the main checkout's `node_modules`.

use std::path::{Path, PathBuf};
use std::time::Instant;

use sqlx::SqlitePool;

use super::model::{Branch, JOB_TERMINAL_STATE, Manifest};
use super::open::{self, WORKTREES_DIR};
use super::root::ROOT_BRANCH;
use crate::execution::git_exec::{OPERATION_TIMEOUT, is_landed};

/// A dropped branch keeps its worktree this long after the drop, so a wrong drop can be undone.
const DROPPED_HOLD_SECS: i64 = 24 * 60 * 60;

/// True for a branch dropped at least `DROPPED_HOLD_SECS` ago. A drop with no readable stamp is not
/// old enough: every doubt keeps the directory.
fn dropped_long_ago(branch: &Branch) -> bool {
    branch.state == "dropped"
        && branch
            .extra
            .get("dropped_at")
            .and_then(|value| value.as_str())
            .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
            .is_some_and(|at| chrono::Utc::now().timestamp() - at.timestamp() >= DROPPED_HOLD_SECS)
}

/// Most worktrees one sweep removes: a backlog of leaks drains over a few passes instead of
/// holding the GC task for one long one.
const SWEEP_LIMIT: usize = 100;

/// True when `git status --porcelain` shows a change that is the branch's own work. What the daemon
/// itself writes into a worktree (`TREE_EXCLUDES`, which a tracked file keeps showing) and the
/// project's links (`links`) do not count.
pub(crate) fn has_work_changes(porcelain: &str, links: &[String]) -> bool {
    porcelain.lines().any(|line| {
        let path = line.get(3..).unwrap_or("").trim().trim_matches('"');
        let path = path.trim_end_matches('/');
        let daemon_file = crate::node_scope::is_daemon_report_file(path)
            || path == ".agents"
            || path.starts_with(".agents/")
            || path == "AGENTS.md"
            || path == ".claude/settings.json"
            || path == ".claude/hooks/ask_daemon.py"
            || links.iter().any(|link| link.trim_end_matches('/') == path);
        !daemon_file
    })
}

/// True when `path` has a `.git` entry (a file in a linked worktree), i.e. it is a checkout at all.
/// A directory without one is a leftover, whatever name it carries.
fn is_worktree_dir(path: &Path) -> bool {
    path.join(".git").symlink_metadata().is_ok()
}

/// The worktree paths of the tree jobs that are not finished, for the unregistered-directory
/// reconcile in the worktree GC: every branch's recorded worktree and the standard path of each branch and of the root. `None`
/// when a stored manifest cannot be read, because then nothing can be proven unowned.
pub async fn live_tree_worktrees(pool: &SqlitePool) -> Option<Vec<PathBuf>> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT id, manifest FROM tree_jobs WHERE state != ?")
            .bind(JOB_TERMINAL_STATE)
            .fetch_all(pool)
            .await
            .ok()?;
    let mut live = Vec::new();
    for (tree_id, manifest) in rows {
        let manifest = serde_json::from_str::<Manifest>(&manifest).ok()?;
        let root = PathBuf::from(&manifest.project_root);
        live.push(open::worktree_path(&root, &tree_id, ROOT_BRANCH));
        for (name, branch) in &manifest.branches {
            live.push(open::worktree_path(&root, &tree_id, name));
            live.extend(branch.worktree.as_ref().map(PathBuf::from));
        }
    }
    Some(live)
}

/// Whether the worktree at `path` may go: its HEAD is `git_branch`, the branch is contained in the
/// tree's feature branch or the project's current HEAD, and its status holds no work of its own.
async fn finished_and_clean(
    root: &str,
    path: &Path,
    git_branch: &str,
    feature: &str,
    links: &[String],
) -> bool {
    // Never run git in a directory with no `.git` of its own: git would walk up to the main
    // repository and answer for the wrong checkout.
    if !is_worktree_dir(path) {
        return false;
    }
    let text = open::path_text(path);
    match open::git(&text, &["symbolic-ref", "--short", "HEAD"]).await {
        Ok(head) if head == git_branch => {}
        _ => return false,
    }
    match open::git(&text, &["status", "--porcelain"]).await {
        Ok(porcelain) if !has_work_changes(&porcelain, links) => {}
        _ => return false,
    }
    let reference = format!("refs/heads/{git_branch}");
    for target in [format!("refs/heads/{feature}"), "HEAD".to_owned()] {
        let deadline = Instant::now() + OPERATION_TIMEOUT;
        if is_landed(Path::new(root), &reference, &target, deadline).await == Ok(true) {
            return true;
        }
    }
    false
}

/// Removes the worktrees under `<project>/.claude/worktrees` that a tree is finished with: the
/// branch is `merged`, or `dropped` at least 24 h ago (or the tree is `finished`, which also takes
/// its root worktree), git says the branch is contained in the feature branch or the project's
/// HEAD, nothing but daemon files has changed in it, and it is at least `min_age` old. A worktree
/// of a branch that is still moving (`open`, `building`, ...), a dirty one, an unmerged one and one with unreadable state
/// all stay. Returns how many were removed. Fail open: every doubt leaves the directory, and a
/// failure is logged and goes on to the next.
///
/// `tree_jobs` is the only registry of these worktrees (they have no `worktrees` row), so
/// `gc_pass` never sees them; `run_gc` calls this beside it.
pub async fn sweep_finished_worktrees(pool: &SqlitePool, min_age: std::time::Duration) -> usize {
    let rows: Vec<(String, String, String)> =
        match sqlx::query_as("SELECT id, state, manifest FROM tree_jobs")
            .fetch_all(pool)
            .await
        {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "tree worktree sweep: tree jobs unreadable");
                return 0;
            }
        };
    let mut removed = 0;
    for (tree_id, job_state, manifest) in rows {
        let Ok(manifest) = serde_json::from_str::<Manifest>(&manifest) else {
            continue;
        };
        let finished = job_state == JOB_TERMINAL_STATE;
        let root = PathBuf::from(&manifest.project_root);
        let fence = root.join(WORKTREES_DIR);
        // (worktree path, git branch) of each candidate.
        let mut candidates: Vec<(PathBuf, String)> = manifest
            .branches
            .values()
            .filter(|branch| finished || branch.state == "merged" || dropped_long_ago(branch))
            .filter_map(|branch| {
                Some((
                    PathBuf::from(branch.worktree.as_ref()?),
                    branch.git_branch.clone()?,
                ))
            })
            .collect();
        if finished {
            candidates.push((
                open::worktree_path(&root, &tree_id, ROOT_BRANCH),
                open::git_branch_name(&tree_id, ROOT_BRANCH),
            ));
        }
        if candidates.is_empty() {
            continue;
        }
        let root_text = open::path_text(&root);
        let (_, links) = open::project_tree_config(&root_text).await;
        let links: Vec<String> = links
            .into_iter()
            .filter(|name| open::safe_relative(name))
            .collect();
        let feature = manifest.feature_branch.as_str();
        for (path, git_branch) in candidates {
            if removed >= SWEEP_LIMIT {
                return removed;
            }
            // Only a directory directly under this project's tree worktrees is ours to remove.
            if path.parent() != Some(fence.as_path()) || path.symlink_metadata().is_err() {
                continue;
            }
            let old_enough = path
                .metadata()
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= min_age);
            if !old_enough {
                continue;
            }
            // A finished tree's directory with no `.git` is not a worktree: nothing for git to
            // remove, and no git command may run in it. Clear it as a leftover, unless git still
            // lists the path.
            if !is_worktree_dir(&path) {
                if !matches!(
                    crate::execution::worktree::registration(&root, &path).await,
                    Ok(crate::execution::worktree::Registration::Absent)
                ) {
                    continue;
                }
                match crate::execution::worktree::remove_leftover_dir(&path) {
                    Ok(files) => {
                        removed += 1;
                        tracing::info!(worktree = %path.display(), files, "removed a finished tree's leftover directory");
                    }
                    Err(error) => {
                        tracing::warn!(worktree = %path.display(), %error, "finished tree's leftover directory not removed");
                    }
                }
                continue;
            }
            if !finished_and_clean(&root_text, &path, &git_branch, feature, &links).await {
                continue;
            }
            open::discard_unbound_worktree(&root_text, &open::path_text(&path), Some(&git_branch))
                .await;
            if path.symlink_metadata().is_err() {
                removed += 1;
                tracing::info!(worktree = %path.display(), %git_branch, "removed a finished tree worktree");
            }
        }
    }
    removed
}

/// Removes the leftover root worktree of `tree_id` under `project_root`, then its git branch.
/// Nothing is done when no worktree stands at the path. Best effort: a step that fails is logged
/// and the start goes on to report whatever it then meets.
pub(super) async fn clear(project_root: &str, tree_id: &str) {
    let root = PathBuf::from(project_root);
    let worktree = open::worktree_path(&root, tree_id, ROOT_BRANCH);
    if worktree.symlink_metadata().is_err() {
        return;
    }
    tracing::warn!(worktree = %worktree.display(), "removing the worktree an earlier root start left");
    if !open::no_links_left(&worktree) {
        return;
    }
    let path = worktree.to_string_lossy().replace('\\', "/");
    if let Err(error) = open::git(project_root, &["worktree", "remove", "--force", &path]).await {
        tracing::warn!(%error, "orphan root worktree: git could not remove it");
    }
    // Git may leave the directory (untracked files, an unregistered path): the links are gone, so
    // deleting it cannot reach the main checkout.
    if worktree.symlink_metadata().is_ok()
        && let Err(error) = std::fs::remove_dir_all(&worktree)
    {
        tracing::warn!(%error, "orphan root worktree: directory not removed");
    }
    let _ = open::git(project_root, &["worktree", "prune"]).await;
    let branch = open::git_branch_name(tree_id, ROOT_BRANCH);
    let reference = format!("refs/heads/{branch}");
    if open::git(
        project_root,
        &["rev-parse", "--verify", "--quiet", &reference],
    )
    .await
    .is_ok()
        && let Err(error) = open::git(project_root, &["branch", "-D", &branch]).await
    {
        tracing::warn!(%error, "orphan root worktree: branch not removed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::git_exec::testkit::{initialize_repo, space_free_tempdir};

    fn git_text(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git should start");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// An orphan root worktree with a `shell/node_modules` link to a directory of the main checkout.
    fn orphan(repo: &Path) -> (PathBuf, PathBuf) {
        let worktree = open::worktree_path(repo, "job-1", ROOT_BRANCH);
        git_text(
            repo,
            &[
                "worktree",
                "add",
                "-b",
                &open::git_branch_name("job-1", ROOT_BRANCH),
                &worktree.to_string_lossy(),
            ],
        );
        let modules = repo.join("shell/node_modules");
        std::fs::create_dir_all(&modules).unwrap();
        std::fs::write(modules.join("kept.txt"), "x").unwrap();
        open::make_link(&modules, &worktree.join("shell/node_modules")).unwrap();
        (worktree, modules)
    }

    #[tokio::test]
    async fn an_orphan_root_worktree_is_removed_and_its_linked_node_modules_survive() {
        let container = space_free_tempdir("tree-root-orphan-");
        let repo = container.path().join("repo");
        initialize_repo(&repo);
        let (worktree, modules) = orphan(&repo);
        let root = repo.to_string_lossy().replace('\\', "/");

        clear(&root, "job-1").await;

        assert!(worktree.symlink_metadata().is_err(), "the worktree is gone");
        assert!(
            modules.join("kept.txt").exists(),
            "the link target is intact"
        );
        let branches = git_text(&repo, &["branch", "--list", "tree/job-1/root"]);
        assert!(branches.is_empty(), "the root branch is gone: {branches}");
        assert!(
            !git_text(&repo, &["worktree", "list"]).contains("job-1-root"),
            "git no longer lists it"
        );
    }

    #[tokio::test]
    async fn clearing_with_no_worktree_does_nothing() {
        let container = space_free_tempdir("tree-root-orphan-");
        let repo = container.path().join("repo");
        initialize_repo(&repo);
        clear(&repo.to_string_lossy().replace('\\', "/"), "job-1").await;
        assert!(!open::worktree_path(&repo, "job-1", ROOT_BRANCH).exists());
    }

    fn finished_job(root: &str) -> crate::tree_job::store::TreeJob {
        let mut manifest = Manifest::new("job-1", "feat/x", "goal", root, &[]);
        manifest.state = JOB_TERMINAL_STATE.to_owned();
        crate::tree_job::store::TreeJob {
            id: "job-1".to_owned(),
            root_node_id: "job-1-root".to_owned(),
            project_id: None,
            feature_branch: Some("feat/x".to_owned()),
            goal: "goal".to_owned(),
            state: JOB_TERMINAL_STATE.to_owned(),
            manifest,
            contract: None,
            created_at: "2026-01-01T00:00:00+00:00".to_owned(),
            updated_at: "2026-01-01T00:00:00+00:00".to_owned(),
        }
    }

    // Fails on the old sweep: `finished_and_clean` ran `git symbolic-ref` inside a directory with
    // no `.git`, git walked up to the main repository, read its branch (not the tree's) and the
    // directory was kept for ever.
    #[tokio::test]
    async fn a_finished_trees_directory_with_no_git_entry_is_cleared_as_a_leftover() {
        let container = space_free_tempdir("tree-root-leftover-");
        let repo = container.path().join("repo");
        initialize_repo(&repo);
        let pool = crate::testdb::fresh_pool().await;
        let root = repo.to_string_lossy().replace('\\', "/");
        crate::tree_job::store::save(&pool, &finished_job(&root))
            .await
            .unwrap();
        let leftover = open::worktree_path(&repo, "job-1", ROOT_BRANCH);
        std::fs::create_dir_all(leftover.join("shell")).unwrap();
        std::fs::write(leftover.join("shell/x.txt"), "x").unwrap();

        let swept = sweep_finished_worktrees(&pool, std::time::Duration::ZERO).await;

        assert_eq!(swept, 1);
        assert!(leftover.symlink_metadata().is_err(), "the leftover is gone");
    }

    fn dropped(stamp: Option<chrono::DateTime<chrono::Utc>>) -> Branch {
        let mut branch = Branch::new("api", &[], "backend", None);
        branch.state = "dropped".to_owned();
        if let Some(at) = stamp {
            branch
                .extra
                .insert("dropped_at".to_owned(), serde_json::json!(at.to_rfc3339()));
        }
        branch
    }

    #[test]
    fn a_dropped_branch_is_swept_only_after_the_24h_hold() {
        let now = chrono::Utc::now();
        let old = now - chrono::Duration::hours(25);
        let recent = now - chrono::Duration::hours(1);
        assert!(dropped_long_ago(&dropped(Some(old))));
        assert!(!dropped_long_ago(&dropped(Some(recent))));
        assert!(!dropped_long_ago(&dropped(None)), "no stamp keeps it");
        let mut parked = dropped(Some(old));
        parked.state = "parked".to_owned();
        assert!(!dropped_long_ago(&parked), "only a dropped branch counts");
    }
}
