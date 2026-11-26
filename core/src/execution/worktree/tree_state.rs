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

/// How a stale merge was cleared by [`abort_stale_merge`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StaleMerge {
    /// `git merge --abort` worked.
    Aborted,
    /// `git merge --abort` refused (a dead run edited files after the merge began), so the full
    /// state of the tree was saved in this ref and the merge was then discarded with a hard reset.
    Discarded { reference: String },
}

/// Runs `git -C <worktree_path> <args>` (optionally with `GIT_INDEX_FILE`) and returns trimmed
/// stdout, or an error carrying stderr.
pub(crate) async fn git_text(
    worktree_path: &Path,
    args: &[&str],
    index_file: Option<&Path>,
) -> io::Result<String> {
    let mut command = git();
    command.arg("-C").arg(worktree_path);
    if let Some(index_file) = index_file {
        command.env("GIT_INDEX_FILE", index_file);
    }
    let output = command.args(args).output().await?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Saves everything in the working tree (conflict markers, modified and untracked non-ignored
/// files) as a commit under `refs/nucleos/discarded/<name>-<unix secs>` and returns the ref name.
///
/// Parents are HEAD and, only when `MERGE_HEAD` resolves, MERGE_HEAD too. A tree with no changes
/// and no merge in progress needs no new commit: the ref points at the tip. The real index and
/// branch are never touched: the tree is built through a temporary index file in the worktree's
/// git directory, and a stale merge is not aborted. Fails, saving nothing, when the changes exceed
/// the byte ceiling. `message` is the commit message; a merge in progress is noted in it. A name
/// collision gets a `-<n>` suffix, and the ref is verified to resolve before returning.
pub(crate) async fn snapshot_worktree(
    worktree_path: &Path,
    name: &str,
    message: &str,
) -> io::Result<String> {
    let status = git()
        .arg("-C")
        .arg(worktree_path)
        .arg("status")
        .arg("--porcelain=v1")
        .arg("-z")
        .arg("--untracked-files=all")
        .output()
        .await?;
    if !status.status.success() {
        return Err(io::Error::other(format!(
            "git status failed: {}",
            String::from_utf8_lossy(&status.stderr).trim()
        )));
    }
    measure_status_paths(
        worktree_path,
        &status.stdout,
        DEFAULT_PRESERVATION_BYTE_CEILING,
    )
    .await?;

    let head = git_text(worktree_path, &["rev-parse", "HEAD"], None).await?;
    let merge_head = git_text(
        worktree_path,
        &["rev-parse", "--verify", "--quiet", "MERGE_HEAD^{commit}"],
        None,
    )
    .await
    .ok()
    .filter(|merge_head| !merge_head.is_empty());

    let commit = if status.stdout.is_empty() && merge_head.is_none() {
        head
    } else {
        let index_path = git_text(
            worktree_path,
            &["rev-parse", "--git-path", "nucleos-snapshot-index"],
            None,
        )
        .await?;
        let index_path = Path::new(&index_path);
        let index_path = if index_path.is_absolute() {
            index_path.to_path_buf()
        } else {
            worktree_path.join(index_path)
        };
        // A leftover from an earlier failed attempt would seed the snapshot with stale entries.
        let _ = std::fs::remove_file(&index_path);

        let built = async {
            git_text(worktree_path, &["add", "-A"], Some(&index_path)).await?;
            git_text(worktree_path, &["write-tree"], Some(&index_path)).await
        }
        .await;
        let _ = std::fs::remove_file(&index_path);
        let tree = built?;

        let message = if merge_head.is_some() {
            format!("{message} (merge in progress)")
        } else {
            message.to_owned()
        };
        let mut args = vec![
            "-c",
            "user.name=nucleos",
            "-c",
            "user.email=nucleos@localhost",
            "commit-tree",
            &tree,
            "-p",
            &head,
        ];
        if let Some(merge_head) = merge_head.as_deref() {
            args.extend(["-p", merge_head]);
        }
        args.extend(["-m", &message]);
        git_text(worktree_path, &args, None).await?
    };

    let safe_name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let base = format!("refs/nucleos/discarded/{safe_name}-{seconds}");
    let mut reference = base.clone();
    let mut attempt = 1_u32;
    loop {
        let exists = git_text(
            worktree_path,
            &["rev-parse", "--verify", "--quiet", &reference],
            None,
        )
        .await
        .is_ok();
        // The empty old value makes `update-ref` refuse to overwrite a ref that appeared meanwhile.
        if !exists
            && git_text(
                worktree_path,
                &["update-ref", &reference, &commit, ""],
                None,
            )
            .await
            .is_ok()
        {
            break;
        }
        attempt += 1;
        if attempt > 1000 {
            return Err(io::Error::other(format!(
                "could not create a free ref name under {base}"
            )));
        }
        reference = format!("{base}-{attempt}");
    }
    let resolved = git_text(
        worktree_path,
        &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
        None,
    )
    .await?;
    if resolved != commit {
        return Err(io::Error::other(format!(
            "snapshot ref {reference} does not point at {commit}"
        )));
    }
    Ok(reference)
}

/// Saves a stale merge's full state (HEAD and MERGE_HEAD as parents) via [`snapshot_worktree`],
/// named after the worktree directory. Nothing is saved when the changes exceed the byte ceiling.
pub(super) async fn save_stale_merge_state(worktree_path: &Path) -> io::Result<String> {
    let dir_name = worktree_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "worktree".to_owned());
    let message = format!("nucleos gc: state of {dir_name} before a stale merge was discarded");
    snapshot_worktree(worktree_path, &dir_name, &message).await
}

/// Clears a merge left stopped in `worktree_path`; `None` means there was none.
///
/// Meant for the gc, and safe there: the gc only reaches owners that are terminal and past
/// retention (`GC_CANDIDATES_SQL`), so no run is still working in the tree. `git merge` refuses to
/// start on a dirty tree, so the state before the merge is the committed HEAD of the branch, and
/// `merge --abort` restores exactly that. Only an unfinished conflict resolution by a dead run is
/// dropped. Rebase, cherry-pick and revert are deliberately left alone.
///
/// `merge --abort` refuses when the dead run edited a file after the merge began ("Entry ... not
/// uptodate"). Then the full working-tree state is first saved in `refs/nucleos/discarded/<dir>-<secs>`
/// and only after that is the merge forced away with `reset --hard HEAD` (untracked files stay for
/// the ordinary preserve path). Nothing is lost: restore with `git checkout <ref>` or
/// `git branch <name> <ref>`. Any failure before the ref exists (including the byte ceiling)
/// leaves the worktree untouched.
pub(crate) async fn abort_stale_merge(worktree_path: &Path) -> io::Result<Option<StaleMerge>> {
    if operation_in_progress(worktree_path).await? != Some("merge") {
        return Ok(None);
    }
    let output = git()
        .arg("-C")
        .arg(worktree_path)
        .arg("merge")
        .arg("--abort")
        .output()
        .await?;
    if output.status.success() {
        return Ok(Some(StaleMerge::Aborted));
    }
    let abort_error = String::from_utf8_lossy(&output.stderr).trim().to_owned();

    let reference = save_stale_merge_state(worktree_path)
        .await
        .map_err(|error| {
            io::Error::other(format!(
                "git merge --abort failed ({abort_error}) and the state could not be saved: {error}"
            ))
        })?;
    git_text(worktree_path, &["reset", "--hard", "HEAD"], None)
        .await
        .map_err(|error| {
            io::Error::other(format!(
                "git merge --abort failed ({abort_error}); state saved in {reference} but the forced reset failed: {error}"
            ))
        })?;
    Ok(Some(StaleMerge::Discarded { reference }))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        git_ok, git_stdout, insert_run, repo_with_a_conflict, space_free_tempdir, test_pool,
        timestamp,
    };
    use super::*;
    use std::ffi::OsStr;

    /// `merge --abort` refuses ("Entry ... not uptodate") when a file the merge staged also has
    /// worktree edits. The gc must then save the whole state in a ref and force the cleanup.
    #[tokio::test(flavor = "current_thread")]
    async fn gc_pass_saves_and_forces_a_stale_merge_that_cannot_be_aborted() {
        let pool = test_pool().await;
        let repo = repo_with_a_conflict();
        // `feat/x` also brings in a file that merges cleanly: the merge stages it, so editing it in
        // the worktree afterwards makes index and worktree differ from HEAD and `--abort` refuse.
        assert!(git_ok(
            repo.path(),
            &[OsStr::new("checkout"), OsStr::new("feat/x")]
        ));
        std::fs::write(repo.path().join("extra.txt"), "from feat/x\n").expect("write extra");
        assert!(git_ok(
            repo.path(),
            &[OsStr::new("add"), OsStr::new("extra.txt")]
        ));
        assert!(git_ok(
            repo.path(),
            &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new("extra")]
        ));
        assert!(git_ok(
            repo.path(),
            &[OsStr::new("checkout"), OsStr::new("master")]
        ));
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let run_id = insert_run(
            &pool,
            "cancelled",
            Some("2026-07-09T00:00:00+00:00"),
            "2026-07-09T00:00:00+00:00",
        )
        .await;
        let owner = Owner::Run(run_id);
        let info = create(repo.path(), owner).await.expect("create worktree");
        record(
            &pool,
            owner,
            "project-a",
            repo.path()
                .to_str()
                .expect("repository path should be UTF-8"),
            info.path.to_str().expect("worktree path should be UTF-8"),
            &info.branch,
            info.base_sha.as_deref(),
        )
        .await
        .expect("record worktree");
        stage_conflict(&info.path, "feat/x")
            .await
            .expect("a conflicting merge is what this stages");
        std::fs::write(info.path.join("extra.txt"), "edited by a dead run\n")
            .expect("edit the staged file");

        gc_pass(
            &pool,
            timestamp("2026-07-19T00:00:00+00:00"),
            chrono::Duration::hours(72),
            &[],
        )
        .await;

        assert!(!info.path.exists(), "the forced cleanup must free the tree");
        let removed_at: Option<String> = sqlx::query_scalar(
            "SELECT removed_at FROM worktrees WHERE owner_kind = 'run' AND owner_id = ?",
        )
        .bind(run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(removed_at.is_some());
        let refs = git_stdout(
            repo.path(),
            &[
                OsStr::new("for-each-ref"),
                OsStr::new("--format=%(refname)"),
                OsStr::new("refs/nucleos/discarded/"),
            ],
        );
        let reference = refs.trim();
        assert!(
            reference.starts_with("refs/nucleos/discarded/") && !reference.contains('\n'),
            "exactly one saved ref expected, got: {refs:?}"
        );
        let saved = git_stdout(
            repo.path(),
            &[
                OsStr::new("show"),
                OsStr::new(&format!("{reference}:extra.txt")),
            ],
        );
        assert_eq!(saved.trim(), "edited by a dead run");
    }
}
