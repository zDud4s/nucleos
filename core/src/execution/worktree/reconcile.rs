//! Reconciling a project's managed worktrees directory (`<project>/.claude/worktrees`) against git's
//! own registry.
//!
//! A directory there that git does not list, that has no `.git` entry and that nothing live owns
//! is a leftover (a tree whose `git worktree remove` stopped half way keeps `shell`, the report
//! files and so on). No name is consulted: the registry decides, so tree directories are covered
//! as much as `run-`/`job-`/`item-` ones.
//!
//! Links first: a directory may hold a `shell/node_modules` junction into the main checkout.
//! `unlink_links` removes every link without following it before anything is deleted, and
//! `std::fs::remove_dir_all` does not traverse symlinks or junctions either (since Rust 1.58 it
//! removes the link itself; the earlier follow-through was CVE-2022-21658). The explicit unlink
//! stays as the same net `try_remove_once` and `collect_by_hand` already use.

use super::*;

const GRACE_ENV: &str = "NUCLEOS_UNREGISTERED_WORKTREE_GRACE_HOURS";

/// How old an unregistered directory must be before it is collected: generous, because a worktree
/// being made is briefly a directory with no `.git` yet.
const DEFAULT_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// Most directories one pass removes, so a backlog drains over a few passes.
const PASS_LIMIT: usize = 100;

/// The grace period: `NUCLEOS_UNREGISTERED_WORKTREE_GRACE_HOURS` (whole hours, `0` allowed),
/// else 24 h. An unparseable value falls back to the default.
pub(super) fn grace() -> Duration {
    std::env::var(GRACE_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map_or(DEFAULT_GRACE, |hours| {
            Duration::from_secs(hours.saturating_mul(3600))
        })
}

/// Files (not directories) under `dir`, never following a link.
fn count_files(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => count_files(&entry.path()),
            _ => 1,
        })
        .sum()
}

/// Deletes the real directory `dir`: every link inside it is unlinked first, without being
/// followed, then the rest goes. Answers how many files were removed. A symlink or junction at
/// `dir` itself is refused.
pub(crate) fn remove_leftover_dir(dir: &Path) -> io::Result<usize> {
    if !std::fs::symlink_metadata(dir)?.file_type().is_dir() {
        return Err(io::Error::other("not a real directory"));
    }
    unlink_links(dir)?;
    let files = count_files(dir);
    std::fs::remove_dir_all(dir)?;
    Ok(files)
}

/// Every path `git worktree list --porcelain` prints for the repository at `project_root`. An
/// unanswerable git or an unreadable path is an error: absence cannot be proven then.
async fn registered_paths(project_root: &Path) -> io::Result<Vec<PathBuf>> {
    let output = git()
        .arg("-C")
        .arg(project_root)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .await?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git worktree list failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let mut paths = Vec::new();
    for line in output.stdout.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(listed) = line.strip_prefix(b"worktree ") {
            paths.push(path_from_git_bytes(listed)?);
        }
    }
    Ok(paths)
}

/// The paths something live still owns: a `worktrees` row not yet removed, and the worktrees of a
/// tree job that is not finished. `None` when that cannot be read.
async fn live_owned_paths(pool: &SqlitePool) -> Option<Vec<PathBuf>> {
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT path FROM worktrees WHERE removed_at IS NULL")
            .fetch_all(pool)
            .await
            .ok()?;
    let mut live: Vec<PathBuf> = rows.into_iter().map(PathBuf::from).collect();
    live.extend(crate::tree_job::open::live_tree_worktrees(pool).await?);
    Some(live)
}

/// Removes the directories of `<project_root>/.claude/worktrees` that are not worktrees: none is
/// registered with git, has a `.git` entry or an owner, and each is at least `grace` old. Logs each
/// removal with its path and file count; returns how many went. Fail open: any doubt keeps the
/// directory, and a failure is logged and the pass goes on.
pub(crate) async fn reconcile_unregistered(
    pool: &SqlitePool,
    project_root: &Path,
    grace: Duration,
) -> usize {
    let dir = project_root.join(crate::tree_job::open::WORKTREES_DIR);
    let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
        return 0;
    };
    let registered = match registered_paths(project_root).await {
        Ok(paths) => paths,
        Err(error) => {
            tracing::warn!(project = %project_root.display(), %error, "worktree reconcile: git's registry unreadable");
            return 0;
        }
    };
    let Some(live) = live_owned_paths(pool).await else {
        tracing::warn!(project = %project_root.display(), "worktree reconcile: owners unreadable");
        return 0;
    };

    let mut removed = 0;
    while let Ok(Some(entry)) = entries.next_entry().await {
        if removed >= PASS_LIMIT {
            break;
        }
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.file_type().is_dir() || is_dangerous_removal_path(&path, project_root) {
            continue;
        }
        if registered.iter().any(|listed| paths_equal(listed, &path))
            || live.iter().any(|owned| paths_equal(owned, &path))
        {
            continue;
        }
        // Only a proven absence of `.git` makes this not a checkout.
        match std::fs::symlink_metadata(path.join(".git")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            _ => continue,
        }
        let old_enough = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= grace);
        if !old_enough {
            continue;
        }
        let target = path.clone();
        match tokio::task::spawn_blocking(move || remove_leftover_dir(&target)).await {
            Ok(Ok(files)) => {
                removed += 1;
                tracing::info!(path = %path.display(), files, "removed an unregistered worktree directory");
            }
            Ok(Err(error)) => {
                tracing::warn!(path = %path.display(), %error, "could not remove an unregistered worktree directory");
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "unregistered worktree removal task failed");
            }
        }
    }
    removed
}

/// One reconcile pass over every project the daemon knows a root for. Called by `run_gc`.
pub(super) async fn reconcile_all(pool: &SqlitePool) -> usize {
    let roots: Vec<String> = match sqlx::query_scalar(
        "SELECT project_root FROM autopilot_state WHERE project_root IS NOT NULL
         UNION
         SELECT project_root FROM worktrees
         UNION
         SELECT json_extract(manifest, '$.project_root') FROM tree_jobs
         WHERE json_extract(manifest, '$.project_root') IS NOT NULL",
    )
    .fetch_all(pool)
    .await
    {
        Ok(roots) => roots,
        Err(error) => {
            tracing::warn!(%error, "worktree reconcile: project roots unreadable");
            return 0;
        }
    };
    let grace = grace();
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut removed = 0;
    for root in roots {
        let root = PathBuf::from(root);
        if seen.iter().any(|done| paths_equal(done, &root)) {
            continue;
        }
        removed += reconcile_unregistered(pool, &root, grace).await;
        seen.push(root);
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::git_exec::testkit::{initialize_repo, space_free_tempdir};

    fn git_sync(dir: &Path, args: &[&str]) {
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
    }

    fn repo() -> (tempfile::TempDir, PathBuf) {
        let container = space_free_tempdir("wt-reconcile-");
        let repo = container.path().join("repo");
        initialize_repo(&repo);
        (container, repo)
    }

    fn managed(repo: &Path, name: &str) -> PathBuf {
        let dir = repo.join(crate::tree_job::open::WORKTREES_DIR).join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const NOW: Duration = Duration::ZERO;

    // The tests below fail on the old code: nothing reconciled the directory against git's list
    // (`owner_from_dir_name` only knew `run-`, `job-` and `item-`), so no such function existed and
    // a tree directory was never collected.
    #[tokio::test]
    async fn unregistered_empty_and_residue_directories_are_removed() {
        let (_container, repo) = repo();
        let pool = crate::testdb::fresh_pool().await;
        let empty = managed(&repo, "job-9-api");
        let residue = managed(&repo, "job-9-ui");
        std::fs::create_dir_all(residue.join("shell")).unwrap();
        std::fs::write(residue.join("shell/a.txt"), "a").unwrap();
        std::fs::write(residue.join(".nucleos-root-report.md"), "r").unwrap();

        assert_eq!(reconcile_unregistered(&pool, &repo, NOW).await, 2);

        assert!(empty.symlink_metadata().is_err());
        assert!(residue.symlink_metadata().is_err());
    }

    #[tokio::test]
    async fn a_registered_worktree_is_kept() {
        let (_container, repo) = repo();
        let pool = crate::testdb::fresh_pool().await;
        let path = repo
            .join(crate::tree_job::open::WORKTREES_DIR)
            .join("job-9-reg");
        git_sync(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "reg-branch",
                &path.to_string_lossy(),
            ],
        );

        assert_eq!(reconcile_unregistered(&pool, &repo, NOW).await, 0);

        assert!(path.join(".git").exists());
    }

    #[tokio::test]
    async fn a_directory_with_a_git_entry_is_kept() {
        let (_container, repo) = repo();
        let pool = crate::testdb::fresh_pool().await;
        let dir = managed(&repo, "job-9-broken");
        std::fs::write(dir.join(".git"), "gitdir: nowhere").unwrap();

        assert_eq!(reconcile_unregistered(&pool, &repo, NOW).await, 0);

        assert!(dir.exists());
    }

    #[tokio::test]
    async fn a_directory_inside_the_grace_is_kept() {
        let (_container, repo) = repo();
        let pool = crate::testdb::fresh_pool().await;
        let dir = managed(&repo, "job-9-fresh");

        let hour = Duration::from_secs(3600);
        assert_eq!(reconcile_unregistered(&pool, &repo, hour).await, 0);

        assert!(dir.exists());
    }

    #[tokio::test]
    async fn a_directory_with_a_live_worktree_row_is_kept() {
        let (_container, repo) = repo();
        let pool = crate::testdb::fresh_pool().await;
        let dir = managed(&repo, "job-9-owned");
        registry::record(
            &pool,
            Owner::Run(7),
            "p",
            &repo.to_string_lossy(),
            &dir.to_string_lossy(),
            "b",
            None,
        )
        .await
        .unwrap();

        assert_eq!(reconcile_unregistered(&pool, &repo, NOW).await, 0);

        assert!(dir.exists());
    }

    #[tokio::test]
    async fn a_directory_a_running_tree_job_names_is_kept() {
        let (_container, repo) = repo();
        let pool = crate::testdb::fresh_pool().await;
        let root = repo.to_string_lossy().replace('\\', "/");
        let manifest = crate::tree_job::model::Manifest::new("job-9", "feat/x", "goal", &root, &[]);
        let job = crate::tree_job::store::TreeJob {
            id: "job-9".to_owned(),
            root_node_id: "job-9-root".to_owned(),
            project_id: None,
            feature_branch: Some("feat/x".to_owned()),
            goal: "goal".to_owned(),
            state: "open".to_owned(),
            manifest,
            contract: None,
            created_at: "2026-01-01T00:00:00+00:00".to_owned(),
            updated_at: "2026-01-01T00:00:00+00:00".to_owned(),
        };
        crate::tree_job::store::save(&pool, &job).await.unwrap();
        let root_dir = managed(&repo, "job-9-root");
        let other = managed(&repo, "job-8-root");

        assert_eq!(reconcile_unregistered(&pool, &repo, NOW).await, 1);

        assert!(root_dir.exists(), "the running tree's root is kept");
        assert!(other.symlink_metadata().is_err(), "an unowned one goes");
    }

    /// A junction on Windows, a symlink elsewhere.
    fn link(target: &Path, link: &Path) {
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        #[cfg(windows)]
        {
            let output = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link.to_string_lossy().replace('/', "\\"))
                .arg(target.to_string_lossy().replace('/', "\\"))
                .output()
                .expect("cmd should start");
            assert!(output.status.success(), "mklink failed");
        }
        #[cfg(not(windows))]
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    #[tokio::test]
    async fn removal_never_follows_a_node_modules_link_into_the_main_checkout() {
        let (_container, repo) = repo();
        let pool = crate::testdb::fresh_pool().await;
        let modules = repo.join("shell/node_modules");
        std::fs::create_dir_all(&modules).unwrap();
        std::fs::write(modules.join("kept.txt"), "x").unwrap();
        let dir = managed(&repo, "job-9-linked");
        link(&modules, &dir.join("shell/node_modules"));

        assert_eq!(reconcile_unregistered(&pool, &repo, NOW).await, 1);

        assert!(dir.symlink_metadata().is_err(), "the directory is gone");
        assert!(modules.join("kept.txt").exists(), "the target is intact");
    }
}
