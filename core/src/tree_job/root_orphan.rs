//! The worktree a failed root start left behind, and the sweep of finished tree worktrees.
//!
//! The root branch is `queued` until `open_branch` succeeds, so a worktree already standing at the
//! root's path belongs to an earlier attempt that died half way (a crash between `git worktree add`
//! and the manifest write). `open_branch` refuses such a path, so every retry would fail the same
//! way. `clear` removes it before the retry.
//!
//! The links a worktree carries (`shell/node_modules`, a junction on Windows) are taken off first,
//! without following them: `git worktree remove` and `remove_dir_all` both follow a junction on
//! Windows and would empty the main checkout's `node_modules`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sqlx::SqlitePool;

use super::model::{Branch, JOB_TERMINAL_STATE, Manifest};
use super::open::{self, WORKTREES_DIR};
use super::root::ROOT_BRANCH;
use crate::execution::git_exec::OPERATION_TIMEOUT;
use crate::execution::git_exec::proven;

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

/// Whether the checkout at `path` holds a change of its own, or cannot say. A path with no `.git`
/// is not a checkout: git would walk up and answer for the main repository, so it is not asked.
/// The daemon's links must already be off (`open::no_links_left`): they would read as changes.
pub(super) async fn holds_unsaved_work(path: &Path) -> bool {
    is_worktree_dir(path)
        && !matches!(
            open::git(&open::path_text(path), &["status", "--porcelain"]).await,
            Ok(porcelain) if !has_work_changes(&porcelain, &[])
        )
}

/// Whether deleting `git_branch` loses no commit: another local or remote branch already holds its
/// tip. For the branches that never had a node, whose tip is the one they were opened at.
pub(super) async fn holds_no_own_commits(project_root: &str, git_branch: &str) -> bool {
    let reference = format!("refs/heads/{git_branch}");
    let listed = open::git(
        project_root,
        &[
            "for-each-ref",
            "--contains",
            &reference,
            "--format=%(refname)",
            "refs/heads",
            "refs/remotes",
        ],
    )
    .await;
    matches!(listed, Ok(refs) if refs.lines().any(|other| other != reference))
}

/// Whether the worktree at `path` may go: its HEAD is `git_branch`, the branch's work is proven to
/// be in `promoted`, and its status holds no work of its own.
async fn finished_and_clean(
    root: &str,
    path: &Path,
    git_branch: &str,
    promoted: &str,
    land_record: Option<&str>,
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
    let deadline = Instant::now() + OPERATION_TIMEOUT;
    proven::proven_in_promoted(Path::new(root), &reference, promoted, land_record, deadline).await
        == Ok(true)
}

/// A branch the sweep may remove, with the worktree it was opened in and the node that owns it.
struct Candidate {
    worktree: Option<PathBuf>,
    git_branch: String,
    owner: Option<String>,
}

/// Whether the run of node `node_id` is still going, so its worktree is in use. Doubt says yes.
async fn held_by_a_live_run(pool: &SqlitePool, node_id: &str) -> bool {
    let run: Result<Option<Option<String>>, _> =
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
            .bind(node_id)
            .fetch_optional(pool)
            .await;
    match run {
        Ok(Some(Some(run_id))) => super::relaunch::run_is_live(pool, &run_id)
            .await
            .unwrap_or(true),
        Ok(_) => false,
        Err(_) => true,
    }
}

/// The local branch names of the repository at `root`; empty when git cannot say.
async fn local_branches(root: &str) -> HashSet<String> {
    open::git(root, &["for-each-ref", "--format=%(refname)", "refs/heads"])
        .await
        .map(|listed| {
            listed
                .lines()
                .filter_map(|line| line.strip_prefix("refs/heads/"))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Deletes `git_branch` when its work is proven to be in `promoted`; otherwise it stays.
async fn delete_if_proven(
    root: &Path,
    git_branch: &str,
    promoted: &str,
    integration: Option<&str>,
    land_record: Option<&str>,
) {
    let deadline = Instant::now() + OPERATION_TIMEOUT;
    match proven::delete_proven_branch(
        root,
        git_branch,
        promoted,
        integration,
        land_record,
        deadline,
    )
    .await
    {
        Ok(proven::Deletion::Deleted { tip, saved_ref }) => {
            tracing::info!(%git_branch, %tip, %saved_ref, "removed a proven tree branch");
        }
        Ok(proven::Deletion::Kept { reason }) => {
            tracing::debug!(%git_branch, %reason, "tree branch kept");
        }
        Err(error) => tracing::warn!(%git_branch, %error, "tree branch not removed"),
    }
}

/// Sweeps now, detached: called by the events that can prove work (a land, a promote). The caller
/// neither waits for it nor fails with it, and dropping the caller does not stop it.
pub fn sweep_after_proof(pool: &SqlitePool) {
    let pool = pool.clone();
    tokio::spawn(async move {
        sweep_finished_worktrees(&pool, Duration::ZERO).await;
    });
}

/// Removes what a tree is finished with: the worktree under `<project>/.claude/worktrees` and the
/// git branch of a branch that is `merged`, or `dropped` at least 24 h ago (or of any branch once
/// the tree is `finished`, which also takes the root and, after a land, the feature branch). Only
/// work proven to be in the promoted branch goes (`proven`); landed in the integration branch is
/// not enough. A worktree of a branch that is still moving (`open`, `building`, ...), a dirty one,
/// an unproven one, one younger than `min_age`, one whose node still runs and one with unreadable
/// state all stay. Returns how many worktrees were removed. Fail open: every doubt leaves things
/// as they are, and a failure is logged and goes on to the next.
///
/// `tree_jobs` is the only registry of these worktrees (they have no `worktrees` row), so
/// `gc_pass` never sees them; `run_gc` calls this beside it.
pub async fn sweep_finished_worktrees(pool: &SqlitePool, min_age: Duration) -> usize {
    let removed = sweep_worktrees(pool, min_age).await;
    // After the worktrees: a branch's cargo target dir goes in the pass that removed its worktree.
    super::tree_target::sweep(pool, open::dev_home()).await;
    removed
}

async fn sweep_worktrees(pool: &SqlitePool, min_age: Duration) -> usize {
    type Row = (String, String, String, Option<String>, String);
    let rows: Vec<Row> =
        match sqlx::query_as("SELECT id, state, manifest, project_id, root_node_id FROM tree_jobs")
            .fetch_all(pool)
            .await
        {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "tree worktree sweep: tree jobs unreadable");
                return 0;
            }
        };
    // A feature branch another unfinished tree works on is not swept with a landed one.
    let in_use: HashSet<(String, String)> = rows
        .iter()
        .filter(|row| row.1 != JOB_TERMINAL_STATE)
        .filter_map(|row| serde_json::from_str::<Manifest>(&row.2).ok())
        .map(|manifest| (manifest.project_root, manifest.feature_branch))
        .collect();
    let mut branches_of: HashMap<String, HashSet<String>> = HashMap::new();
    let mut removed = 0;
    for (tree_id, job_state, manifest, project_id, root_node_id) in rows {
        let Ok(manifest) = serde_json::from_str::<Manifest>(&manifest) else {
            continue;
        };
        let finished = job_state == JOB_TERMINAL_STATE;
        let root = PathBuf::from(&manifest.project_root);
        let fence = root.join(WORKTREES_DIR);
        let mut candidates: Vec<Candidate> = manifest
            .branches
            .values()
            .filter(|branch| finished || branch.state == "merged" || dropped_long_ago(branch))
            .filter_map(|branch| {
                Some(Candidate {
                    worktree: branch.worktree.as_ref().map(PathBuf::from),
                    git_branch: branch.git_branch.clone()?,
                    owner: branch.node_id.clone(),
                })
            })
            .collect();
        let land_record = manifest
            .extra
            .get("land_sha")
            .and_then(|value| value.as_str());
        let mut feature = None;
        if finished {
            candidates.push(Candidate {
                worktree: Some(open::worktree_path(&root, &tree_id, ROOT_BRANCH)),
                git_branch: open::git_branch_name(&tree_id, ROOT_BRANCH),
                owner: Some(root_node_id),
            });
            let key = (
                manifest.project_root.clone(),
                manifest.feature_branch.clone(),
            );
            if land_record.is_some() && !in_use.contains(&key) {
                feature = Some(manifest.feature_branch.as_str());
                candidates.push(Candidate {
                    worktree: None,
                    git_branch: manifest.feature_branch.clone(),
                    owner: None,
                });
            }
        }
        if candidates.is_empty() {
            continue;
        }
        let root_text = open::path_text(&root);
        if !branches_of.contains_key(&root_text) {
            let listed = local_branches(&root_text).await;
            branches_of.insert(root_text.clone(), listed);
        }
        let branches = &branches_of[&root_text];
        candidates.retain(|candidate| {
            branches.contains(&candidate.git_branch)
                || candidate
                    .worktree
                    .as_ref()
                    .is_some_and(|path| path.symlink_metadata().is_ok())
        });
        if candidates.is_empty() {
            continue;
        }
        let project_id = project_id.unwrap_or_default();
        let deadline = Instant::now() + OPERATION_TIMEOUT;
        // With no promoted branch nothing can be proven; leftover directories are still cleared.
        let promoted = proven::promoted_branch(&project_id, &root, deadline)
            .await
            .ok();
        let (_, links) = open::project_tree_config(&root_text).await;
        let links: Vec<String> = links
            .into_iter()
            .filter(|name| open::safe_relative(name))
            .collect();
        for candidate in candidates {
            if removed >= SWEEP_LIMIT {
                return removed;
            }
            if let Some(owner) = &candidate.owner
                && held_by_a_live_run(pool, owner).await
            {
                continue;
            }
            let git_branch = candidate.git_branch.as_str();
            if let Some(path) = candidate.worktree.as_ref()
                && path.symlink_metadata().is_ok()
            {
                // Only a directory directly under this project's tree worktrees is ours to remove.
                if path.parent() != Some(fence.as_path()) {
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
                // remove, and no git command may run in it. Clear it as a leftover, unless git
                // still lists the path.
                if !is_worktree_dir(path) {
                    if !matches!(
                        crate::execution::worktree::registration(&root, path).await,
                        Ok(crate::execution::worktree::Registration::Absent)
                    ) {
                        continue;
                    }
                    match crate::execution::worktree::remove_leftover_dir(path) {
                        Ok(files) => {
                            removed += 1;
                            tracing::info!(worktree = %path.display(), files, "removed a finished tree's leftover directory");
                        }
                        Err(error) => {
                            tracing::warn!(worktree = %path.display(), %error, "finished tree's leftover directory not removed");
                            continue;
                        }
                    }
                } else {
                    let Some(promoted) = promoted.as_deref() else {
                        continue;
                    };
                    if !finished_and_clean(
                        &root_text,
                        path,
                        git_branch,
                        promoted,
                        land_record,
                        &links,
                    )
                    .await
                    {
                        continue;
                    }
                    // The branch is deleted below, on its own proof.
                    open::discard_unbound_worktree(&root_text, &open::path_text(path), None).await;
                    if path.symlink_metadata().is_ok() {
                        continue;
                    }
                    removed += 1;
                    tracing::info!(worktree = %path.display(), %git_branch, "removed a finished tree worktree");
                }
            }
            let Some(promoted) = promoted.as_deref() else {
                continue;
            };
            if !branches.contains(git_branch) {
                continue;
            }
            // A feature branch may carry any name, so the integration branch is asked for and
            // protected; unknown means keep.
            let integration = if feature == Some(git_branch) {
                let deadline = Instant::now() + OPERATION_TIMEOUT;
                match crate::execution::land::integration_branch(pool, &project_id, &root, deadline)
                    .await
                {
                    Ok(branch) => Some(branch.as_str().to_owned()),
                    Err(_) => continue,
                }
            } else {
                None
            };
            delete_if_proven(
                &root,
                git_branch,
                promoted,
                integration.as_deref(),
                land_record,
            )
            .await;
        }
    }
    removed
}

/// Removes the leftover root worktree of `tree_id` under `project_root`, then its git branch.
/// Nothing is done when no worktree stands at the path; a checkout with changes of its own stays,
/// and so does a branch with commits no other branch holds. Best effort: a step that fails is
/// logged and the start goes on to report whatever it then meets.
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
    if holds_unsaved_work(&worktree).await {
        tracing::warn!(worktree = %worktree.display(), "orphan root worktree kept: it holds changes");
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
        && holds_no_own_commits(project_root, &branch).await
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

    fn commit(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), name).unwrap();
        git_text(dir, &["add", "-A"]);
        git_text(dir, &["commit", "-q", "-m", name]);
    }

    /// A repository on `master` and a finished job whose `api` branch, one commit ahead, was
    /// squash-landed on `integration` only; the job records that commit as its land.
    struct Landed {
        _container: tempfile::TempDir,
        repo: PathBuf,
        worktree: PathBuf,
        pool: SqlitePool,
    }

    async fn landed_on_integration() -> Landed {
        let container = space_free_tempdir("tree-sweep-proof-");
        let repo = container.path().join("repo");
        initialize_repo(&repo);
        git_text(&repo, &["branch", "-M", "master"]);
        let worktree = open::worktree_path(&repo, "job-1", "api");
        git_text(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "tree/job-1/api",
                &worktree.to_string_lossy(),
            ],
        );
        commit(&worktree, "work.txt");
        git_text(&repo, &["branch", "feat/x", "tree/job-1/api"]);
        git_text(&repo, &["checkout", "-q", "-b", "integration"]);
        git_text(&repo, &["merge", "-q", "--squash", "feat/x"]);
        git_text(&repo, &["commit", "-q", "-m", "land"]);
        let land = git_text(&repo, &["rev-parse", "HEAD"]);
        git_text(&repo, &["checkout", "-q", "master"]);

        let pool = crate::testdb::fresh_pool().await;
        let mut job = finished_job(&repo.to_string_lossy().replace('\\', "/"));
        let mut api = Branch::new("api", &[], "backend", None);
        api.state = "merged".to_owned();
        api.worktree = Some(open::path_text(&worktree));
        api.git_branch = Some("tree/job-1/api".to_owned());
        job.manifest.branches.insert("api".to_owned(), api);
        job.manifest
            .extra
            .insert("land_sha".to_owned(), serde_json::json!(land));
        crate::tree_job::store::save(&pool, &job).await.unwrap();
        Landed {
            _container: container,
            repo,
            worktree,
            pool,
        }
    }

    fn branches_of_the_job(repo: &Path) -> String {
        git_text(repo, &["branch", "--list", "tree/*", "feat/*"])
    }

    #[tokio::test]
    async fn a_squash_land_is_swept_only_once_promoted_to_master() {
        let landed = landed_on_integration().await;

        assert_eq!(
            sweep_finished_worktrees(&landed.pool, Duration::ZERO).await,
            0
        );
        assert!(landed.worktree.join("work.txt").exists());
        let kept = branches_of_the_job(&landed.repo);
        assert!(
            kept.contains("tree/job-1/api") && kept.contains("feat/x"),
            "{kept}"
        );

        git_text(&landed.repo, &["merge", "-q", "--ff-only", "integration"]);

        assert_eq!(
            sweep_finished_worktrees(&landed.pool, Duration::ZERO).await,
            1
        );
        assert!(landed.worktree.symlink_metadata().is_err());
        assert_eq!(branches_of_the_job(&landed.repo), "");
    }

    #[tokio::test]
    async fn dirty_or_later_work_is_kept_after_a_promoted_land() {
        let landed = landed_on_integration().await;
        git_text(&landed.repo, &["merge", "-q", "--ff-only", "integration"]);
        std::fs::write(landed.worktree.join("unsaved.txt"), "x").unwrap();

        assert_eq!(
            sweep_finished_worktrees(&landed.pool, Duration::ZERO).await,
            0
        );
        assert!(landed.worktree.join("unsaved.txt").exists());

        commit(&landed.worktree, "later.txt");

        assert_eq!(
            sweep_finished_worktrees(&landed.pool, Duration::ZERO).await,
            0
        );
        assert!(landed.worktree.join("later.txt").exists());
        assert!(branches_of_the_job(&landed.repo).contains("tree/job-1/api"));
    }

    #[tokio::test]
    async fn an_abandoned_trees_unproven_work_is_not_removed() {
        let landed = landed_on_integration().await;
        let mut job = crate::tree_job::store::load(&landed.pool, "job-1")
            .await
            .unwrap()
            .unwrap();
        job.manifest.extra.remove("land_sha");
        job.manifest.extra.insert(
            "finish".to_owned(),
            serde_json::json!({"status": "abandoned"}),
        );
        crate::tree_job::store::update(&landed.pool, &job)
            .await
            .unwrap();

        assert_eq!(
            sweep_finished_worktrees(&landed.pool, Duration::ZERO).await,
            0
        );
        assert!(landed.worktree.join("work.txt").exists());
        let kept = branches_of_the_job(&landed.repo);
        assert!(
            kept.contains("tree/job-1/api") && kept.contains("feat/x"),
            "{kept}"
        );
    }

    #[tokio::test]
    async fn discarding_and_clearing_keep_dirty_or_own_work() {
        let container = space_free_tempdir("tree-discard-");
        let repo = container.path().join("repo");
        initialize_repo(&repo);
        let (worktree, _modules) = orphan(&repo);
        let root = repo.to_string_lossy().replace('\\', "/");
        let path = open::path_text(&worktree);
        std::fs::write(worktree.join("unsaved.txt"), "x").unwrap();

        clear(&root, "job-1").await;
        open::discard_unbound_worktree(&root, &path, Some("tree/job-1/root")).await;
        assert!(worktree.join("unsaved.txt").exists());

        commit(&worktree, "own.txt");
        open::discard_unbound_worktree(&root, &path, Some("tree/job-1/root")).await;
        assert!(worktree.symlink_metadata().is_err(), "a clean one goes");
        let kept = git_text(&repo, &["branch", "--list", "tree/job-1/root"]);
        assert!(!kept.is_empty(), "its commits are nowhere else");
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
