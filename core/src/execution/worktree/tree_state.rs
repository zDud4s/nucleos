//! What state a worktree directory is in: whether it is a worktree root at all, and whether a
//! multi-step git operation was left stopped in it.

use super::*;

/// Whether `worktree_path` is the root of a worktree, rather than an ordinary directory that merely
/// happens to sit inside somebody's repository.
///
/// `git status`, `add` and `commit` all discover the *enclosing* repository when handed a plain
/// directory. A stray `run-<id>` under a worktree root that itself lives inside a repo — the
/// ordinary case now that `worktree_root`'s own default sits inside the project, and also true of
/// nested projects or a `NUCLEOS_WORKTREE_ROOT` pointed somewhere inside one — would therefore make
/// preservation stage and commit that repository's unrelated work under the daemon's name.
///
/// Answers `false` only on positive proof: a toplevel that exists and sits strictly above this
/// path. Every uncertainty — git not run, path unreadable, forms that will not compare — answers
/// `true`, because the cost of a wrong `false` is deleting a real worktree without preserving it,
/// while the cost of a wrong `true` is the status quo.
pub(super) async fn is_worktree_root(worktree_path: &Path) -> bool {
    let Ok(output) = git()
        .arg("-C")
        .arg(worktree_path)
        .arg("rev-parse")
        .arg("--show-toplevel")
        .output()
        .await
    else {
        return true;
    };
    // Not inside a repository at all: there is no enclosing work to commit by mistake, and the
    // ordinary `git status` failure below already handles it.
    if !output.status.success() {
        return true;
    }
    let toplevel = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if toplevel.is_empty() {
        return true;
    }

    // Canonicalise both sides before comparing. Windows hands out 8.3 short names (`PC MULTI~1`)
    // where git prints the long form, and a spurious mismatch here would read as "not a worktree".
    let (Ok(toplevel), Ok(here)) = (
        std::fs::canonicalize(&toplevel),
        std::fs::canonicalize(worktree_path),
    ) else {
        return true;
    };

    !(path_contains(&toplevel, &here) && !paths_equal(&toplevel, &here))
}

/// Names the multi-step git operation stopped in `worktree_path`, if any, by the marker files git
/// keeps in the worktree's own git directory (`--git-path` resolves that for linked worktrees).
pub(super) async fn operation_in_progress(
    worktree_path: &Path,
) -> io::Result<Option<&'static str>> {
    const MARKERS: [(&str, &str); 5] = [
        ("MERGE_HEAD", "merge"),
        ("rebase-merge", "rebase"),
        ("rebase-apply", "rebase"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
        ("REVERT_HEAD", "revert"),
    ];
    for (marker, name) in MARKERS {
        let output = git()
            .arg("-C")
            .arg(worktree_path)
            .arg("rev-parse")
            .arg("--git-path")
            .arg(marker)
            .output()
            .await?;
        if !output.status.success() {
            continue;
        }
        let reported = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let path = Path::new(&reported);
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            worktree_path.join(path)
        };
        if path.exists() {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// Aborts a merge left stopped in `worktree_path`; returns whether one was aborted.
///
/// Meant for the gc, and safe there: the gc only reaches owners that are terminal and past
/// retention (`GC_CANDIDATES_SQL`), so no run is still working in the tree. `git merge` refuses to
/// start on a dirty tree, so the state before the merge is the committed HEAD of the branch, and
/// `merge --abort` restores exactly that. Only an unfinished conflict resolution by a dead run is
/// dropped. Rebase, cherry-pick and revert are deliberately left alone.
pub(crate) async fn abort_stale_merge(worktree_path: &Path) -> io::Result<bool> {
    if operation_in_progress(worktree_path).await? != Some("merge") {
        return Ok(false);
    }
    let output = git()
        .arg("-C")
        .arg(worktree_path)
        .arg("merge")
        .arg("--abort")
        .output()
        .await?;
    if output.status.success() {
        Ok(true)
    } else {
        Err(io::Error::other(format!(
            "git merge --abort failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}
