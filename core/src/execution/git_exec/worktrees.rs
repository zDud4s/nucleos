//! Preparing the worktrees the queue works in: integration, postgate and fix branches, reset or create, and the outcomes a failure becomes.

use super::*;

/// The outcome for a git command that ran and refused: what was being attempted, plus git's own
/// answer, which is the only diagnostic the row will carry.
pub(super) fn failed(reason: String, result: &CommandResult) -> Outcome {
    Outcome::Failed {
        reason,
        exit_code: result.exit_code,
        output_tail: result.output_tail.clone(),
    }
}

/// `failed`'s sibling for the outcomes a person has to look at. Same columns, different status —
/// see `Outcome::Escalated` for why that distinction is the whole point rather than a label.
pub(super) fn escalated(reason: String, result: &CommandResult) -> Outcome {
    Outcome::Escalated {
        reason,
        exit_code: result.exit_code,
        output_tail: result.output_tail.clone(),
    }
}

/// A conflicted merge INTO a branch a run's own worktree has checked out is staged in that worktree.
///
/// `compute_merge` conflicts in the integration worktree and aborts, so the asker would be left with
/// nothing to resolve (and a resolver would be started beside it). When `worktree` is a linked
/// worktree standing on `target` — never the project's main checkout — the same merge is repeated
/// there and left STAGED, and the row ends `Blocked` rather than `Escalated`: the asker resolves and
/// commits, and no resolution agent is started for it. Anything else, or a merge that cannot be
/// staged there (a dirty tree, a refusal), returns `outcome` untouched.
pub(super) async fn stage_conflict_in_own_worktree(
    project_root: &Path,
    worktree: &Path,
    source: &str,
    target: &str,
    outcome: Outcome,
    deadline: std::time::Instant,
) -> Outcome {
    let Outcome::Escalated {
        exit_code,
        output_tail,
        ..
    } = &outcome
    else {
        return outcome;
    };
    let (Ok(own), Ok(main)) = (
        toplevel(worktree, deadline).await,
        toplevel(project_root, deadline).await,
    ) else {
        return outcome;
    };
    if own == main || current_branch(&own, deadline).await.ok().as_deref() != Some(target) {
        return outcome;
    }
    match crate::execution::worktree::catch_up(&own, source).await {
        Ok(crate::execution::worktree::CatchUp::Conflicted) => Outcome::Blocked {
            reason: format!(
                "merging {source} into {target} conflicts, and the merge has been left STAGED in                  your worktree: the conflict markers are in the files and MERGE_HEAD is set.                  Resolve the conflicted files and commit; do not run `git merge`, `git merge                  --abort` or `git rebase`."
            ),
            output_tail: format!(
                "{output_tail}
(exit code {})",
                exit_code.map_or_else(|| "unknown".to_owned(), |code| code.to_string())
            ),
        },
        // Merged cleanly here after all, or could not be staged: the queue's own verdict stands.
        _ => outcome,
    }
}

/// Ensures the integration worktree exists and is clean, and returns its path.
///
/// Resetting is safe here because the directory is the daemon's own: always detached, never edited.
pub(super) async fn prepare_integration_worktree(
    project_root: &Path,
    deadline: std::time::Instant,
) -> Result<std::path::PathBuf, Outcome> {
    let integration = integration_worktree(project_root);
    // Retire this repository's tree at the unsuffixed `integration-<leaf>` location, if any, so an
    // upgraded machine does not keep an orphaned registered checkout.
    if let Some(parent) = integration.parent() {
        let legacy = parent.join(format!(
            "{INTEGRATION_PREFIX}{}",
            project_root
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "unnamed".to_owned())
        ));
        crate::execution::worktree::retire_legacy_worktree(project_root, &legacy, &integration)
            .await;
    }
    reset_or_create_worktree(project_root, &integration, "integration", deadline).await
}

/// Ensures the post-merge gate's worktree exists, is clean, and is checked out detached at `sha`.
///
/// Same guard and reset as the integration tree; never goes through the vcs queue (no ref is touched).
pub async fn prepare_postgate_worktree(
    project_root: &Path,
    sha: &str,
    deadline: std::time::Instant,
) -> Result<std::path::PathBuf, String> {
    let path = crate::verify::postgate::postgate_worktree(project_root);
    prepare_daemon_tree_at(project_root, path, "postgate", sha, deadline).await
}

/// The proof tree of `verify::probe`: its own directory, never the post-merge gate's.
pub async fn prepare_probe_worktree(
    project_root: &Path,
    sha: &str,
    deadline: std::time::Instant,
) -> Result<std::path::PathBuf, String> {
    let path = crate::verify::probe::probe_worktree(project_root);
    prepare_daemon_tree_at(project_root, path, "probe", sha, deadline).await
}

/// The shared body of the daemon's detached trees: reset or create `path`, then move it to `sha`.
async fn prepare_daemon_tree_at(
    project_root: &Path,
    path: std::path::PathBuf,
    what: &str,
    sha: &str,
    deadline: std::time::Instant,
) -> Result<std::path::PathBuf, String> {
    let path = reset_or_create_worktree(project_root, &path, what, deadline)
        .await
        .map_err(|outcome| match outcome {
            Outcome::Failed {
                reason,
                output_tail,
                ..
            } => format!("{reason}: {output_tail}"),
            other => format!("{other:?}"),
        })?;
    let moved = git(&path, &["checkout", "--detach", "--force", sha], deadline)
        .await
        .map_err(|outcome| format!("{outcome:?}"))?;
    if !moved.succeeded() {
        return Err(format!(
            "could not check out {sha} in {}: {}",
            path.display(),
            moved.output_tail
        ));
    }
    Ok(path)
}

/// A failed queue-style git step as the one-line reason `prepare_fix_branch` returns.
pub(super) fn outcome_reason(outcome: Outcome) -> String {
    match outcome {
        Outcome::Failed {
            reason,
            output_tail,
            ..
        } => format!("{reason}: {output_tail}"),
        other => format!("{other:?}"),
    }
}

/// Creates the correction branch `branch` (`fix/...`) for a published revert: its tip is a revert
/// of `revert_sha`, so its first commit puts the reverted work back on top of the target and the
/// run that follows starts from the culprit's own tree.
///
/// Only ever created, never through the queue, and never moved: `update-ref` gets the zero id as the
/// old value, so a taken name is refused. A second call adopts a branch it made itself (tip's first
/// parent is `revert_sha`); any other branch under that name is an error and is left untouched. The
/// work runs in the daemon's `postgate-` worktree, not the queue's integration worktree.
pub async fn prepare_fix_branch(
    project_root: &Path,
    revert_sha: &str,
    branch: &str,
    deadline: std::time::Instant,
) -> Result<String, String> {
    let full = format!("refs/heads/{branch}");
    let spec = format!("{full}^{{commit}}");
    let existing = git(
        project_root,
        &["rev-parse", "--verify", "--quiet", &spec],
        deadline,
    )
    .await
    .map_err(outcome_reason)?;
    if existing.succeeded() {
        let tip = existing.stdout.trim().to_owned();
        let parent_spec = format!("{tip}^1");
        let parent = git(
            project_root,
            &["rev-parse", "--verify", "--quiet", &parent_spec],
            deadline,
        )
        .await
        .map_err(outcome_reason)?;
        if parent.succeeded() && parent.stdout.trim() == revert_sha {
            return Ok(tip);
        }
        return Err(format!(
            "{branch} already exists and is not the correction branch of {revert_sha}; \
             it was left untouched"
        ));
    }

    let tree = prepare_postgate_worktree(project_root, revert_sha, deadline).await?;
    let reverted = git(
        &tree,
        &["revert", "--no-edit", "--end-of-options", revert_sha],
        deadline,
    )
    .await
    .map_err(outcome_reason)?;
    if !reverted.succeeded() {
        // Best-effort, like the revert in `compute_revert`: the next use resets this tree anyway.
        let _ = git(&tree, &["revert", "--abort"], deadline).await;
        return Err(format!(
            "could not revert {revert_sha} to build {branch}: {}",
            reverted.output_tail.trim()
        ));
    }
    let tip = revision(&tree, "HEAD", deadline)
        .await
        .map_err(outcome_reason)?;
    let zero = "0".repeat(tip.len());
    let created = git(project_root, &["update-ref", &full, &tip, &zero], deadline)
        .await
        .map_err(outcome_reason)?;
    if !created.succeeded() {
        return Err(format!(
            "could not create {branch}: {}",
            created.output_tail.trim()
        ));
    }
    Ok(tip)
}

/// The shared body of the daemon-owned detached trees: create `path` when it is absent, otherwise
/// guard it, reset it and clean it. `what` names the tree in the creation failure.
pub(super) async fn reset_or_create_worktree(
    project_root: &Path,
    path: &Path,
    what: &str,
    deadline: std::time::Instant,
) -> Result<std::path::PathBuf, Outcome> {
    let integration = path.to_path_buf();

    if tokio::fs::metadata(&integration).await.is_err() {
        return create_integration_worktree(project_root, &integration, what, deadline).await;
    }

    // Load-bearing: this runs before any git command is pointed at the directory. `git -C <dir>` walks
    // UP to an enclosing repository, so on a non-worktree `reset --hard` would succeed against that
    // ancestor and revert its uncommitted changes. `is_file` is deliberate: a `.git` directory is a
    // standalone repository, and a linked worktree always has a `.git` file.
    if !tokio::fs::metadata(integration.join(".git"))
        .await
        .is_ok_and(|entry| entry.is_file())
    {
        // An EMPTY directory is the leftover of an interrupted removal (Windows), and holds nothing to
        // lose. `remove_dir` fails on a non-empty one, so it cannot delete anything by mistake.
        let is_empty =
            std::fs::read_dir(&integration).is_ok_and(|mut entries| entries.next().is_none());
        if is_empty && std::fs::remove_dir(&integration).is_ok() {
            tracing::warn!(
                path = %integration.display(),
                "removed an empty orphan directory where the {what} worktree belongs"
            );
            // Git may still hold a registry row for the removed directory.
            let _ = git(project_root, &["worktree", "prune"], deadline).await;
            return create_integration_worktree(project_root, &integration, what, deadline).await;
        }
        return Err(Outcome::Failed {
            reason: format!(
                "{} exists but is not a git worktree; remove that directory and resubmit",
                integration.display()
            ),
            exit_code: None,
            output_tail: String::new(),
        });
    }

    // A lock a killed git left (`HEAD.lock`, `index.lock`, a ref lock) makes `reset --hard` fail for
    // ever; sweep the old ones before the first command is pointed at the tree.
    super::stale_locks::clear_stale_worktree_locks(project_root, &integration).await;

    // It already existed, so it may be mid-merge, dirty, or both. `merge --abort` fails loudly when
    // there is no merge to abort, which is the ordinary case — its exit code is deliberately unread.
    let _ = git(&integration, &["merge", "--abort"], deadline).await;
    let reset = git(&integration, &["reset", "--hard"], deadline).await?;
    if !reset.succeeded() {
        // A `.git` that no longer resolves (the project was re-cloned). Reported rather than repaired:
        // a runtime `remove_dir_all` that guesses wrong is worse than an actionable failure.
        return Err(failed(
            format!(
                "{} is a worktree but is not usable; remove that directory and resubmit",
                integration.display()
            ),
            &reset,
        ));
    }
    // `-fd`, not `-fdx`: ignored files are build output that costs nothing to keep and minutes to
    // rebuild, and nothing git ignores can affect a merge.
    let _ = git(&integration, &["clean", "-fd"], deadline).await;
    Ok(integration)
}

/// Creates it, retrying once behind a `worktree prune`.
///
/// The retry is the only way out of a directory deleted by hand while git still holds a row for it.
/// Pruning is not done up front: it rewrites the registry for the whole project, including the rows
/// `worktree.rs` owns.
pub(super) async fn create_integration_worktree(
    project_root: &Path,
    integration: &Path,
    what: &str,
    deadline: std::time::Instant,
) -> Result<std::path::PathBuf, Outcome> {
    if let Some(parent) = integration.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| Outcome::Failed {
                reason: format!("could not create the worktree root: {error}"),
                exit_code: None,
                output_tail: String::new(),
            })?;
    }

    // Hidden BEFORE `git worktree add` runs, same as `worktree::create_at` — this is the other
    // creation site, and a tree that cannot be hidden must not exist.
    crate::execution::worktree::hide_root_if_nested(
        project_root,
        &crate::execution::worktree::worktree_root(project_root),
    )
    .await
    .map_err(|error| Outcome::Failed {
        reason: format!("could not hide the worktree root from git: {error}"),
        exit_code: None,
        output_tail: String::new(),
    })?;

    let mut added = add_worktree(project_root, integration, deadline).await?;
    if !added.succeeded() {
        let _ = git(project_root, &["worktree", "prune"], deadline).await;
        added = add_worktree(project_root, integration, deadline).await?;
    }
    if !added.succeeded() {
        return Err(failed(
            format!("could not create the {what} worktree"),
            &added,
        ));
    }
    Ok(integration.to_path_buf())
}

/// The only argv in this module with a path in it, and therefore the only *production* caller of
/// `run_git` that is not `git`. The test module below calls it directly three more times, testing
/// the transport rather than going through this module's budget gate.
pub(super) async fn add_worktree(
    project_root: &Path,
    integration: &Path,
    deadline: std::time::Instant,
) -> Result<CommandResult, Outcome> {
    let budget = remaining(deadline, "worktree add")?;
    run_git(
        project_root,
        &[
            OsStr::new("worktree"),
            OsStr::new("add"),
            OsStr::new("--detach"),
            integration.as_os_str(),
        ],
        budget,
    )
    .await
    .map_err(|reason| Outcome::Failed {
        reason,
        exit_code: None,
        output_tail: String::new(),
    })
}
