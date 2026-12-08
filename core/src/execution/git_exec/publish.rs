//! Publishing a computed result onto the target branch, by update-ref or by fast-forward.

use super::*;

/// Publishes a computed merge onto `target`, by whichever route applies.
///
/// Takes the `Computed` by value so one publish cannot be attempted twice against the same `old`.
pub async fn publish(
    project_root: &Path,
    target: &str,
    computed: Computed,
    deadline: std::time::Instant,
) -> Outcome {
    // Nothing to publish: the merge found the target already contained the source.
    if computed.new == computed.old {
        return Outcome::Succeeded {
            sha: Some(computed.new),
            output_tail: computed.output_tail,
        };
    }

    let holder = match worktree_holding(project_root, target, deadline).await {
        Ok(holder) => holder,
        Err(outcome) => return outcome,
    };

    match holder {
        None => publish_by_update_ref(project_root, target, computed, deadline).await,
        Some(worktree) => {
            publish_by_fast_forward(project_root, &worktree, target, computed, deadline).await
        }
    }
}

pub(super) async fn publish_by_update_ref(
    project_root: &Path,
    target: &str,
    computed: Computed,
    deadline: std::time::Instant,
) -> Outcome {
    let reference = format!("refs/heads/{target}");
    // The third argument is git's own compare-and-swap. It is checked and applied inside git, so no
    // gap exists between reading the ref and moving it — which is the whole reason not to do this as
    // a rev-parse followed by an update.
    let updated = match git(
        project_root,
        &["update-ref", &reference, &computed.new, &computed.old],
        deadline,
    )
    .await
    {
        Ok(updated) => updated,
        Err(outcome) => return outcome,
    };
    if !updated.succeeded() {
        return failed(
            format!(
                "{target} moved while the merge was being computed, so it was not published; resubmit"
            ),
            &updated,
        );
    }
    Outcome::Succeeded {
        sha: Some(computed.new),
        output_tail: computed.output_tail,
    }
}

/// Fast-forwards the worktree that has `target` open, so HEAD, the index and the files move
/// together.
///
/// A fast-forward is always possible, since the merge commit's first parent is `computed.old`. The
/// ref is re-read first, in both directions: if the target moved forward git would refuse anyway, and
/// if it was rewound (a `reset --hard`) the publish would otherwise roll over the rewind and restore
/// discarded work. A refusal is classified by `status --porcelain`, never by git's prose: non-empty
/// means user work is in the way (`Blocked`); empty or unrunnable means `Failed` with git's output.
/// This keeps a clean worktree out of `Blocked`, but a dirty worktree that refuses for another
/// reason (a locked file) still comes back `Blocked`; the output tail says what git actually said.
pub(super) async fn publish_by_fast_forward(
    project_root: &Path,
    worktree: &Path,
    target: &str,
    computed: Computed,
    deadline: std::time::Instant,
) -> Outcome {
    // The mirror of `prepare_integration_worktree`'s guard, run before any git command is pointed
    // at this directory: `git -C <dir>` walks UP, so a worktree whose `.git` is gone would answer
    // for the enclosing repository. Existence only, NOT `is_file()`: the holder is usually the
    // user's main checkout, whose `.git` is a directory.
    if tokio::fs::metadata(worktree.join(".git")).await.is_err() {
        return Outcome::Failed {
            reason: format!(
                "{target} is checked out in {}, which is no longer a git worktree; run `git worktree prune` and resubmit",
                worktree.display()
            ),
            exit_code: None,
            output_tail: String::new(),
        };
    }

    let current = match revision(project_root, &format!("refs/heads/{target}"), deadline).await {
        Ok(current) => current,
        Err(outcome) => return outcome,
    };
    if current != computed.old {
        return Outcome::Failed {
            reason: format!(
                "{target} moved while the merge was being computed, so it was not published; resubmit"
            ),
            exit_code: None,
            output_tail: String::new(),
        };
    }

    let merged = match git(worktree, &["merge", "--ff-only", &computed.new], deadline).await {
        Ok(merged) => merged,
        Err(outcome) => return outcome,
    };
    if merged.succeeded() {
        return Outcome::Succeeded {
            sha: Some(computed.new),
            output_tail: computed.output_tail,
        };
    }

    let status = git(worktree, &["status", "--porcelain"], deadline).await;
    // A status that could not run leaves the question unanswered, and unanswered must fall to
    // `Failed`: claiming the user's files are in the way when that was never established is the one
    // wrong answer here.
    let user_work_in_the_way = matches!(
        &status,
        Ok(status) if status.succeeded() && !status.stdout.trim().is_empty()
    );

    if user_work_in_the_way {
        Outcome::Blocked {
            reason: format!(
                // "or move it": `git stash` without `-u` does not move an UNTRACKED file.
                "{target} is checked out in {} with uncommitted work in the way; commit, stash or move it and resubmit",
                worktree.display()
            ),
            output_tail: merged.output_tail,
        }
    } else {
        Outcome::Failed {
            reason: format!(
                "{target} is checked out in {} and could not be fast-forwarded; git's output says why",
                worktree.display()
            ),
            exit_code: merged.exit_code,
            output_tail: merged.output_tail,
        }
    }
}
