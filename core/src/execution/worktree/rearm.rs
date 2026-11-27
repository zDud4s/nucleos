//! Arming the sandbox over trees that already exist (phase 2e): replacing a legacy
//! `git worktree add` tree by a per-run unit repo, releasing the base protection refs of dead runs,
//! and recording which account a tree's unit repo runs as.

use super::{Owner, git, remove};
use sqlx::SqlitePool;
use std::io;
use std::path::{Path, PathBuf};

/// What arming the sandbox did to one existing tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rearmed {
    /// A legacy `git worktree add` tree was removed and replaced by a unit repo of its own.
    Recreated,
    /// The tree already is a unit repo (or has no checkout to replace); nothing was touched.
    Kept,
}

/// Whether `path` is a legacy `git worktree add` tree: its `.git` is a FILE pointing into the
/// owner's repository. A unit repo has a `.git` directory of its own.
pub fn is_legacy_tree(path: &Path) -> bool {
    std::fs::symlink_metadata(path.join(".git")).is_ok_and(|meta| meta.is_file())
}

/// Replaces a tree created before the sandbox armed with a per-run unit repo at the same path
/// (D11: recreated on arming, never inherited). The old tree's uncommitted work is preserved onto
/// its branch by [`remove`], and the new repo is checked out at that branch's tip, so nothing of
/// the run is lost; what is not carried over is the worktree link, its config and its index.
pub async fn rearm_tree(
    project_root: &Path,
    path: &Path,
    branch: &str,
    profile: &crate::sandbox::Profile,
) -> io::Result<Rearmed> {
    if !is_legacy_tree(path) {
        return Ok(Rearmed::Kept);
    }
    remove(project_root, path, &[]).await?;

    let rev = format!("{branch}^{{commit}}");
    let tip = git()
        .arg("-C")
        .arg(project_root)
        .args(["rev-parse", "--verify", &rev])
        .output()
        .await?;
    if !tip.status.success() {
        return Err(io::Error::other(format!(
            "cannot find the tip of {branch}: {}",
            String::from_utf8_lossy(&tip.stderr).trim()
        )));
    }
    let tip = String::from_utf8_lossy(&tip.stdout).trim().to_owned();

    let common = git()
        .arg("-C")
        .arg(project_root)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .await?;
    if !common.status.success() {
        return Err(io::Error::other("git rev-parse --git-common-dir failed"));
    }
    let objects = PathBuf::from(String::from_utf8_lossy(&common.stdout).trim()).join("objects");
    crate::sandbox::repo::create_unit_repo(path, &objects, &tip, profile).await?;
    Ok(Rearmed::Recreated)
}

/// Releases every `refs/nucleos/base/run-N` protection ref of `project_root` whose run is neither
/// holding a live tree nor running. Returns how many it released. A ref that outlives its run
/// keeps the base commit (and so its objects) out of the owner's gc forever.
pub async fn release_dead_base_refs(pool: &SqlitePool, project_root: &Path) -> sqlx::Result<usize> {
    let Ok(listing) = git()
        .arg("-C")
        .arg(project_root)
        .args(["for-each-ref", "--format=%(refname)", "refs/nucleos/base/"])
        .output()
        .await
    else {
        return Ok(0);
    };
    if !listing.status.success() {
        return Ok(0);
    }
    let mut released = 0;
    for line in String::from_utf8_lossy(&listing.stdout).lines() {
        let Some(run_n) = line
            .strip_prefix("refs/nucleos/base/run-")
            .and_then(|n| n.parse::<u64>().ok())
        else {
            continue;
        };
        let live: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM worktrees
                            WHERE owner_kind = 'run' AND owner_id = ?1 AND removed_at IS NULL)
                 OR EXISTS (SELECT 1 FROM runs
                            WHERE id = ?1 AND status IN ('running','awaiting_approval'))",
        )
        .bind(run_n as i64)
        .fetch_one(pool)
        .await?;
        if live {
            continue;
        }
        match crate::sandbox::bundle::release_base(project_root, run_n).await {
            Ok(()) => released += 1,
            Err(error) => tracing::warn!(%error, run_n, "could not release a base protection ref"),
        }
    }
    Ok(released)
}

/// Windows: removes the `<tree>\shell\node_modules` junction with `cmd /c rmdir`, which drops the
/// link and not its target. Best effort: `unlink_links` stays as the net for every other link.
#[cfg(windows)]
pub(super) async fn unlink_node_modules_junction(tree: &Path) {
    let junction = tree.join("shell").join("node_modules");
    if std::fs::symlink_metadata(&junction).is_ok() {
        let _ = tokio::process::Command::new("cmd")
            .arg("/c")
            .arg("rmdir")
            .arg(&junction)
            .output()
            .await;
    }
}

/// Records the account a tree's unit repo runs as. Without a row this does nothing.
pub async fn set_pinned_account(
    pool: &SqlitePool,
    owner: Owner,
    account: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE worktrees SET pinned_account = ? WHERE owner_kind = ? AND owner_id = ?")
        .bind(account)
        .bind(owner.kind())
        .bind(owner.id())
        .execute(pool)
        .await?;
    Ok(())
}
