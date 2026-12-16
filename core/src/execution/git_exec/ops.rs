//! The other queued operations: rebase, fetch, branch delete, tag and push.

use super::*;

/// Whether two paths name the same directory, in the filesystem's own spelling when both resolve
/// (`worktree list` and a hook's `toplevel` spell one checkout differently on Windows).
async fn same_directory(left: &Path, right: &Path) -> bool {
    match (
        tokio::fs::canonicalize(left).await,
        tokio::fs::canonicalize(right).await,
    ) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

/// `git rebase --abort` in `worktree`, then whether HEAD is back at `old` with no rebase directory
/// left. The deadline may be spent by the rebase itself and the abort is the one command that must
/// still run, so it gets a fresh short budget of its own.
pub(super) async fn abort_restores(
    worktree: &Path,
    git_dir: &Path,
    old: &str,
    deadline: std::time::Instant,
) -> bool {
    let abort_deadline = std::cmp::max(
        deadline,
        std::time::Instant::now() + std::time::Duration::from_secs(60),
    );
    let _ = git(worktree, &["rebase", "--abort"], abort_deadline).await;
    let restored = revision(worktree, "HEAD", abort_deadline).await.ok();
    let in_progress = ["rebase-merge", "rebase-apply"]
        .iter()
        .any(|marker| git_dir.join(marker).exists());
    restored.as_deref() == Some(old) && !in_progress
}

/// Rebases `branch` onto `onto` INSIDE `worktree`, the requester's own checkout that holds it.
///
/// Never leaves that directory worse than found: a dirty tree or a rebase/merge in progress is
/// `Blocked` before anything writes; a failed rebase is aborted and HEAD verified back at the
/// original sha.
async fn rebase_in_own_worktree(
    worktree: &Path,
    branch: &str,
    onto: &str,
    deadline: std::time::Instant,
) -> Outcome {
    let blocked = |reason: String| Outcome::Blocked {
        reason,
        output_tail: String::new(),
    };

    // Tracked changes only: an untracked file that collides with the replay makes git refuse on
    // its own, which the failure path below handles without losing anything.
    let status = match git(
        worktree,
        &["status", "--porcelain", "--untracked-files=no"],
        deadline,
    )
    .await
    {
        Ok(status) => status,
        Err(outcome) => return outcome,
    };
    if !status.succeeded() {
        return failed(
            format!("could not read the status of {}", worktree.display()),
            &status,
        );
    }
    if !status.stdout.trim().is_empty() {
        return blocked(format!(
            "{} has uncommitted changes, and a rebase would rewrite the tree under them. Commit or \
             stash them and resubmit. Nothing was changed.",
            worktree.display()
        ));
    }

    let git_dir = match git(worktree, &["rev-parse", "--absolute-git-dir"], deadline).await {
        Ok(result) if result.succeeded() => std::path::PathBuf::from(result.stdout.trim()),
        Ok(result) => {
            return failed(
                format!(
                    "could not locate the git directory of {}",
                    worktree.display()
                ),
                &result,
            );
        }
        Err(outcome) => return outcome,
    };
    for marker in [
        "rebase-merge",
        "rebase-apply",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
    ] {
        if git_dir.join(marker).exists() {
            return blocked(format!(
                "{} already has an operation in progress ({marker}). Finish or abort it and \
                 resubmit. Nothing was changed.",
                worktree.display()
            ));
        }
    }

    let old = match revision(worktree, "HEAD", deadline).await {
        Ok(old) => old,
        Err(outcome) => return outcome,
    };
    let rebased = match git(worktree, &["rebase", "--end-of-options", onto], deadline).await {
        Ok(rebased) => rebased,
        // The call itself failed (deadline kill, spawn failure) and may have left a rebase half
        // done in the requester's directory: abort it the same way the non-zero path does.
        Err(outcome) => {
            if abort_restores(worktree, &git_dir, &old, deadline).await {
                return outcome;
            }
            return Outcome::Failed {
                reason: format!(
                    "the rebase of {branch} onto {onto} in {} did not finish and THE ABORT DID NOT \
                     RESTORE {branch} to {old}: check it by hand.",
                    worktree.display()
                ),
                exit_code: None,
                output_tail: String::new(),
            };
        }
    };
    if !rebased.succeeded() {
        // Named BEFORE the abort, which discards the index entries that say which files conflicted.
        let conflicts = match git(
            worktree,
            &["diff", "--name-only", "--diff-filter=U"],
            deadline,
        )
        .await
        {
            Ok(result) => result
                .stdout
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join(", "),
            Err(_) => String::new(),
        };
        let restored = abort_restores(worktree, &git_dir, &old, deadline).await;
        let named = if conflicts.is_empty() {
            "no conflicting file could be read".to_owned()
        } else {
            format!("conflicting files: {conflicts}")
        };
        let state = if restored {
            format!("It was aborted and {branch} is back at {old}.")
        } else {
            format!(
                "THE ABORT DID NOT RESTORE {branch} to {old}: check {} by hand.",
                worktree.display()
            )
        };
        return failed(
            format!(
                "rebasing {branch} onto {onto} in {} failed ({named}). {state}",
                worktree.display()
            ),
            &rebased,
        );
    }

    let new = match revision(worktree, "HEAD", deadline).await {
        Ok(new) => new,
        Err(outcome) => return outcome,
    };
    Outcome::Succeeded {
        sha: Some(new),
        output_tail: rebased.output_tail,
    }
}

/// Replays `branch` onto `onto`, on a detached HEAD in the integration worktree.
///
/// The holder check comes first, before anything is computed: a branch held by another worktree
/// cannot be published to, so it is `Blocked` (only a person can check it out elsewhere). With the
/// `rebase-own-worktree` grant and `own_worktree` holding the branch, the rebase runs there.
pub(super) async fn rebase(
    project_root: &Path,
    branch: &str,
    onto: &str,
    own_worktree: Option<&Path>,
    deadline: std::time::Instant,
) -> Outcome {
    match worktree_holding(project_root, branch, deadline).await {
        Ok(Some(holder)) => {
            if let Some(own) = own_worktree
                && same_directory(own, &holder).await
            {
                return rebase_in_own_worktree(&holder, branch, onto, deadline).await;
            }
            // Only the ungranted mode names the grant: with it given, the holder is somebody else's
            // checkout and granting it again would change nothing.
            let hint = if own_worktree.is_none() {
                " To have a session's own rebase performed in its worktree, grant \
                 `rebase-own-worktree` in the project's git permissions; or bring the base in \
                 with `git merge --no-ff <onto>`."
            } else {
                ""
            };
            return Outcome::Blocked {
                reason: format!(
                    "{branch} is checked out in {}, and a rebase rewrites it — this queue will not \
                     reset a worktree it does not own. Check that branch out somewhere else and \
                     resubmit.{hint}",
                    holder.display()
                ),
                output_tail: String::new(),
            };
        }
        Ok(None) => {}
        Err(outcome) => return outcome,
    }

    let integration = match prepare_integration_worktree(project_root, deadline).await {
        Ok(integration) => integration,
        Err(outcome) => return outcome,
    };

    // Detached, like `compute_merge` — and here it is not merely permitted but required: `git rebase`
    // moves whatever HEAD names, so a rebase on an attached HEAD would move the integration
    // worktree's own branch instead of computing a value to publish.
    let checkout = match git(&integration, &["checkout", "--detach", branch], deadline).await {
        Ok(checkout) => checkout,
        Err(outcome) => return outcome,
    };
    if !checkout.succeeded() {
        return failed(format!("could not check out {branch} to rebase"), &checkout);
    }

    let old = match revision(&integration, "HEAD", deadline).await {
        Ok(old) => old,
        Err(outcome) => return outcome,
    };

    let rebased = match git(
        &integration,
        &["rebase", "--end-of-options", onto],
        deadline,
    )
    .await
    {
        Ok(rebased) => rebased,
        Err(outcome) => return outcome,
    };
    if !rebased.succeeded() {
        // Best effort, and for `compute_merge`'s reason: the next operation resets this worktree
        // anyway, and a failure to abort must not replace the conflict the caller needs to read.
        let _ = git(&integration, &["rebase", "--abort"], deadline).await;
        return failed(format!("rebasing {branch} onto {onto} failed"), &rebased);
    }

    let new = match revision(&integration, "HEAD", deadline).await {
        Ok(new) => new,
        Err(outcome) => return outcome,
    };

    // Already on top of `onto`: git rebased nothing and HEAD did not move. Publishing would be a
    // no-op compare-and-swap, so say so instead.
    if new == old {
        return Outcome::Succeeded {
            sha: Some(new),
            output_tail: rebased.output_tail,
        };
    }

    // Asked again, because the rebase took time and somebody may have checked the branch out in the
    // meantime: moving the ref under that checkout would leave its files describing the old commit.
    // This narrows the window but cannot close it: git has no ref update conditional on no holder.
    match worktree_holding(project_root, branch, deadline).await {
        Ok(Some(holder)) => {
            return Outcome::Blocked {
                reason: format!(
                    "{branch} was checked out in {} while it was being rebased, so the rebase \
                     was not published — this queue will not move a branch under a worktree it \
                     does not own. Check that branch out somewhere else and resubmit.",
                    holder.display()
                ),
                output_tail: String::new(),
            };
        }
        Ok(None) => {}
        Err(outcome) => return outcome,
    }

    // The same compare-and-swap `publish_by_update_ref` performs for a merge, and reached the same
    // way: nobody holds this branch — checked above, before and after the work — so there is no
    // worktree whose files have to move with the ref.
    publish_by_update_ref(
        project_root,
        branch,
        Computed {
            old,
            new,
            output_tail: rebased.output_tail,
        },
        deadline,
    )
    .await
}

/// Fetches from `remote`, using whatever refspec that remote is configured with.
///
/// `Succeeded` carries no sha, since a fetch moves any number of tracking refs.
pub(super) async fn fetch(
    project_root: &Path,
    remote: &str,
    deadline: std::time::Instant,
) -> Outcome {
    let fetched = match git(
        project_root,
        &["fetch", "--end-of-options", remote],
        deadline,
    )
    .await
    {
        Ok(fetched) => fetched,
        Err(outcome) => return outcome,
    };
    if !fetched.succeeded() {
        return failed(
            format!("fetching from {remote} failed; git's output says why"),
            &fetched,
        );
    }
    Outcome::Succeeded {
        sha: None,
        output_tail: fetched.output_tail,
    }
}

/// Deletes `branch`, in the spelling that refuses to lose unmerged work.
///
/// The sha is read before the delete and recorded, so the row holds what undoes it. It uses
/// `--delete`: git itself refuses unmerged or worktree-held branches. A branch with no upstream is
/// judged against `judged_against` (the integration branch), not the main checkout's HEAD. The one
/// `-D` is a tip the trailers there say was squash-landed, which ancestry cannot see.
pub(super) async fn branch_delete(
    project_root: &Path,
    branch: &str,
    judged_against: Option<&str>,
    deadline: std::time::Instant,
) -> Outcome {
    let reference = format!("refs/heads/{branch}");
    let sha = match revision(project_root, &reference, deadline).await {
        Ok(sha) => sha,
        Err(outcome) => return outcome,
    };

    // Unanswerable reads as "not landed": `--delete` then judges it by ancestry.
    let squash_landed = judged_against != Some(branch)
        && landing_of(
            project_root,
            &sha,
            judged_against.unwrap_or("HEAD"),
            deadline,
        )
        .await
        .is_ok_and(|landing| landing.is_some());

    let borrowed_upstream = match judged_against {
        Some(target) if target != branch && !squash_landed => {
            let tracked = match git(
                project_root,
                &["for-each-ref", "--format=%(upstream)", &reference],
                deadline,
            )
            .await
            {
                Ok(tracked) if tracked.succeeded() => tracked,
                Ok(tracked) => {
                    return failed(format!("could not read what {branch} tracks"), &tracked);
                }
                Err(outcome) => return outcome,
            };
            if tracked.stdout.trim().is_empty() {
                let upstream = format!("--set-upstream-to={target}");
                let set = match git(
                    project_root,
                    &["branch", &upstream, "--end-of-options", branch],
                    deadline,
                )
                .await
                {
                    Ok(set) => set,
                    Err(outcome) => return outcome,
                };
                if !set.succeeded() {
                    // `output_tail` is already git's bounded tail (`transport::tail`); its last lines
                    // carry the real cause (e.g. `could not lock config file`).
                    let lines: Vec<&str> = set
                        .output_tail
                        .lines()
                        .map(str::trim)
                        .filter(|line| !line.is_empty())
                        .collect();
                    let last = &lines[lines.len().saturating_sub(3)..];
                    let detail: String = last.join(" | ").chars().take(400).collect();
                    let reason = if detail.is_empty() {
                        format!("could not judge {branch} against {target}")
                    } else {
                        format!("could not judge {branch} against {target}: {detail}")
                    };
                    return failed(reason, &set);
                }
                true
            } else {
                false
            }
        }
        _ => false,
    };

    // `-D` still refuses a branch a worktree holds.
    let spelling = if squash_landed { "-D" } else { "--delete" };
    let deleted = match git(
        project_root,
        &["branch", spelling, "--end-of-options", branch],
        deadline,
    )
    .await
    {
        Ok(deleted) => deleted,
        Err(outcome) => return outcome,
    };
    if !deleted.succeeded() {
        // A refused delete leaves the branch exactly as it found it, and it found no upstream.
        if borrowed_upstream {
            let _ = git(
                project_root,
                &["branch", "--unset-upstream", "--end-of-options", branch],
                deadline,
            )
            .await;
        }
        return failed(
            format!("deleting {branch} failed; git's output says why"),
            &deleted,
        );
    }

    Outcome::Succeeded {
        sha: Some(sha),
        output_tail: deleted.output_tail,
    }
}

/// Creates a lightweight tag at the tip of `at`.
///
/// The tag is written at the resolved sha and never forced: an existing tag is `Failed` with git's
/// own message. `--end-of-options` keeps a flag-like name from being read as `-f`.
pub(super) async fn tag(
    project_root: &Path,
    name: &str,
    at: &str,
    deadline: std::time::Instant,
) -> Outcome {
    // `refs/heads/<at>` rather than `<at>` bare, which is what makes `at` a BRANCH rather than a
    // commit-ish the type merely calls one. A sha, a tag or `HEAD~1` fails here, naming the ref it
    // could not resolve, rather than a tag quietly written somewhere else.
    let sha = match revision(project_root, &format!("refs/heads/{at}"), deadline).await {
        Ok(sha) => sha,
        Err(outcome) => return outcome,
    };

    let tagged = match git(
        project_root,
        &["tag", "--end-of-options", name, &sha],
        deadline,
    )
    .await
    {
        Ok(tagged) => tagged,
        Err(outcome) => return outcome,
    };
    if !tagged.succeeded() {
        return failed(
            format!("tagging {at} as {name} failed; git's output says why"),
            &tagged,
        );
    }

    Outcome::Succeeded {
        sha: Some(sha),
        output_tail: tagged.output_tail,
    }
}

/// Publishes `branch` to `remote`, by object id rather than by name.
///
/// The sha is resolved first and pushed as `<sha>:refs/heads/<branch>`, so the row records what was
/// pushed rather than a ref that may have moved. A rejected push is `Failed`, never `Blocked`.
pub(super) async fn push(
    project_root: &Path,
    remote: &str,
    branch: &str,
    deadline: std::time::Instant,
) -> Outcome {
    let reference = format!("refs/heads/{branch}");
    let sha = match revision(project_root, &reference, deadline).await {
        Ok(sha) => sha,
        Err(outcome) => return outcome,
    };
    push_sha(project_root, remote, branch, sha, deadline).await
}

/// Pushes `sha` as `refs/heads/<branch>`. Split from [`push`] so the executor can resolve the tip
/// first, decide on that sha (the post-land gate's green check) and then push exactly the sha it
/// decided on, instead of resolving a second time and risking a different one.
pub(super) async fn push_sha(
    project_root: &Path,
    remote: &str,
    branch: &str,
    sha: String,
    deadline: std::time::Instant,
) -> Outcome {
    let reference = format!("refs/heads/{branch}");
    let refspec = format!("{sha}:{reference}");
    let pushed = match git(
        project_root,
        &["push", "--end-of-options", remote, &refspec],
        deadline,
    )
    .await
    {
        Ok(pushed) => pushed,
        Err(outcome) => return outcome,
    };
    if !pushed.succeeded() {
        return failed(
            format!("pushing {branch} to {remote} failed; git's output says why"),
            &pushed,
        );
    }

    Outcome::Succeeded {
        sha: Some(sha),
        output_tail: pushed.output_tail,
    }
}

/// How an automation's push of one sha ended, for the firing log and the incident.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PushVerdict {
    /// The remote branch now points at the sha.
    Pushed,
    /// Git refused a non-fast-forward, and one side contains the other: the remote moved on (or
    /// already holds the sha). Nothing for a person to settle; the next green pushes again.
    Rejected,
    /// Neither the remote tip nor the sha contains the other: two lines of history. The owner decides.
    Diverged { remote_sha: String },
    /// Anything else: the network, credentials, a remote that does not exist, the deadline.
    Other,
}

/// Pushes `sha` to `<remote>/<branch>` as a fast-forward and classifies a refusal.
///
/// Never forced (no `--force`, no `+` refspec). The classification only reads git after a refusal
/// and never writes the remote.
pub(super) async fn push_sha_ff(
    project_root: &Path,
    remote: &str,
    branch: &str,
    sha: String,
    deadline: std::time::Instant,
) -> (Outcome, PushVerdict) {
    let outcome = push_sha(project_root, remote, branch, sha.clone(), deadline).await;
    let output = match &outcome {
        Outcome::Succeeded { .. } => return (outcome, PushVerdict::Pushed),
        Outcome::Failed { output_tail, .. } => output_tail.to_ascii_lowercase(),
        _ => return (outcome, PushVerdict::Other),
    };
    let refused = ["rejected", "non-fast-forward", "fetch first"]
        .iter()
        .any(|marker| output.contains(marker));
    if !refused {
        return (outcome, PushVerdict::Other);
    }
    if !matches!(
        fetch(project_root, remote, deadline).await,
        Outcome::Succeeded { .. }
    ) {
        return (outcome, PushVerdict::Other);
    }
    let tracking = format!("refs/remotes/{remote}/{branch}");
    let Ok(remote_sha) = revision(project_root, &tracking, deadline).await else {
        return (outcome, PushVerdict::Other);
    };
    let remote_ahead = is_ancestor(project_root, &sha, &remote_sha, deadline).await;
    let local_ahead = is_ancestor(project_root, &remote_sha, &sha, deadline).await;
    let verdict = match (remote_ahead, local_ahead) {
        (Ok(true), _) | (_, Ok(true)) => PushVerdict::Rejected,
        (Ok(false), Ok(false)) => PushVerdict::Diverged { remote_sha },
        _ => PushVerdict::Other,
    };
    (outcome, verdict)
}
