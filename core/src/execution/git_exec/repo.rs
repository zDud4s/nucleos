//! Read-only questions about a repository: toplevel, origin and HEAD, branches, ancestry, first-parent history, the repository key and the current branch — plus one config write, `set_integration_config`, which touches no ref.

use super::*;

/// One git command, given whatever is left of the operation's budget.
pub(super) async fn git(
    repo: &Path,
    args: &[&str],
    deadline: std::time::Instant,
) -> Result<CommandResult, Outcome> {
    let budget = remaining(deadline, &args.join(" "))?;
    let arguments: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    run_git(repo, &arguments, budget)
        .await
        // An `Outcome::Failed` with an empty tail, which is right whenever no command produced
        // output: git did not run, so there is nothing it printed. Not `Unexecutable` — that one
        // means the *row* could not be executed, and this row was fine; the subprocess was not.
        .map_err(|reason| Outcome::Failed {
            reason,
            exit_code: None,
            output_tail: String::new(),
        })
}

/// What is left of the operation's budget, or the outcome to record if it is already spent.
///
/// Shared by `git` and `add_worktree`, so a spent budget is refused before a child is spawned
/// instead of launching git and killing it mid-flight.
pub(super) fn remaining(deadline: std::time::Instant, what: &str) -> Result<Duration, Outcome> {
    let budget = deadline.saturating_duration_since(std::time::Instant::now());
    if budget.is_zero() {
        return Err(Outcome::Failed {
            reason: format!("the operation ran out of time before `git {what}` could start"),
            exit_code: None,
            output_tail: String::new(),
        });
    }
    Ok(budget)
}

/// The root of the working tree `path` sits in, whether `path` is that root or a directory under it.
///
/// Callers that do not know they stand at the root (an interactive session's `cwd`) use this to earn
/// the path `repo_key` and `current_branch` demand; skipping it and reading their "not the root"
/// refusal as "not a repository" would bypass the gate.
pub async fn toplevel(
    path: &Path,
    deadline: std::time::Instant,
) -> Result<std::path::PathBuf, String> {
    let budget = deadline.saturating_duration_since(std::time::Instant::now());
    if budget.is_zero() {
        return Err(
            "the operation ran out of time before the working tree could be located".to_owned(),
        );
    }

    let result = run_git(
        path,
        &[
            OsStr::new("rev-parse"),
            OsStr::new("--path-format=absolute"),
            OsStr::new("--show-toplevel"),
        ],
        budget,
    )
    .await?;
    if !result.succeeded() {
        return Err(format!(
            "{} is not inside a git repository: {}",
            path.display(),
            result.output_tail.trim()
        ));
    }
    let Some(toplevel) = result.stdout.lines().next() else {
        return Err(format!(
            "git reported no top level for {} — a bare repository has none",
            path.display()
        ));
    };
    Ok(std::path::PathBuf::from(
        canonical(Path::new(toplevel.trim())).await?,
    ))
}

/// The URL of `origin`, or `None` for a folder with no such remote, no git, or a read that failed or
/// ran out of `budget`. One `git` spawn.
pub async fn origin_url(path: &Path, budget: std::time::Duration) -> Option<String> {
    run_git(
        path,
        &[
            OsStr::new("remote"),
            OsStr::new("get-url"),
            OsStr::new("origin"),
        ],
        budget,
    )
    .await
    .ok()
    .filter(|result| result.succeeded())
    .and_then(|result| {
        result
            .stdout
            .lines()
            .next()
            .map(|line| line.trim().to_owned())
    })
    .filter(|line| !line.is_empty())
}

/// Where a repository points and what it last did, for a folder nobody has registered yet.
///
/// Both halves are optional and neither absence is an error (no `origin`, no commits).
pub async fn origin_and_head(
    path: &Path,
    deadline: std::time::Instant,
) -> (Option<String>, Option<String>) {
    let budget = deadline.saturating_duration_since(std::time::Instant::now());
    if budget.is_zero() {
        return (None, None);
    }
    let remote = origin_url(path, budget).await;

    let budget = deadline.saturating_duration_since(std::time::Instant::now());
    if budget.is_zero() {
        return (remote, None);
    }
    let head = run_git(
        path,
        &[
            OsStr::new("log"),
            OsStr::new("-1"),
            OsStr::new("--date=short"),
            OsStr::new("--format=%h %ad %s"),
        ],
        budget,
    )
    .await
    .ok()
    .filter(|result| result.succeeded())
    .and_then(|result| {
        result
            .stdout
            .lines()
            .next()
            .map(|line| line.trim().to_owned())
    })
    .filter(|line| !line.is_empty());

    (remote, head)
}

/// Whether `refs/heads/<branch>` exists in the repository at `path`.
///
/// `show-ref --verify`, not `rev-parse`, so a sha or tag does not count: only a local branch.
pub async fn branch_exists(
    path: &Path,
    branch: &str,
    deadline: std::time::Instant,
) -> Result<bool, String> {
    let budget = deadline.saturating_duration_since(std::time::Instant::now());
    if budget.is_zero() {
        return Err("the operation ran out of time before the branch could be checked".to_owned());
    }
    let reference = format!("refs/heads/{branch}");
    let result = run_git(
        path,
        &[
            OsStr::new("show-ref"),
            OsStr::new("--verify"),
            OsStr::new("--quiet"),
            OsStr::new(&reference),
        ],
        budget,
    )
    .await?;
    Ok(result.succeeded())
}

/// Whether `ancestor` is reachable from `descendant` — `merge-base --is-ancestor`, read as a bool
/// rather than an `Outcome`, because the one caller (`land.rs`) uses this to decide whether to
/// submit at all and has no row yet to write an outcome onto.
///
/// Any non-zero exit reads as "no"; the caller has already resolved both names.
pub async fn is_ancestor(
    path: &Path,
    ancestor: &str,
    descendant: &str,
    deadline: std::time::Instant,
) -> Result<bool, String> {
    let budget = deadline.saturating_duration_since(std::time::Instant::now());
    if budget.is_zero() {
        return Err(
            "the operation ran out of time before the merge base could be checked".to_owned(),
        );
    }
    let result = run_git(
        path,
        &[
            OsStr::new("merge-base"),
            OsStr::new("--is-ancestor"),
            OsStr::new(ancestor),
            OsStr::new(descendant),
        ],
        budget,
    )
    .await?;
    Ok(result.succeeded())
}

/// The first-parent commits of `(base, tip]`, oldest first, each with a flag for whether it
/// changed `tests_map::MAP_FILE` relative to its first parent. On the target branch these are the
/// merges the queue made, which is what the post-merge bisection
/// walks. A merged side branch's own commits are not listed.
///
/// Any git failure, including an unresolvable base, is an `Err`; an empty range is `Ok(vec![])`.
pub async fn first_parent_commits(
    repo: &Path,
    base: &str,
    tip: &str,
    deadline: std::time::Instant,
) -> Result<Vec<(String, bool)>, String> {
    const OUT_OF_TIME: &str = "the operation ran out of time before the range could be listed";
    let budget = deadline.saturating_duration_since(std::time::Instant::now());
    if budget.is_zero() {
        return Err(OUT_OF_TIME.to_owned());
    }
    let range = format!("{base}..{tip}");
    let listed = run_git(
        repo,
        &[
            OsStr::new("rev-list"),
            OsStr::new("--first-parent"),
            OsStr::new("--reverse"),
            OsStr::new(&range),
        ],
        budget,
    )
    .await?;
    if !listed.succeeded() {
        return Err(format!(
            "could not list {range}: {}",
            listed.output_tail.trim()
        ));
    }
    let shas: Vec<String> = listed
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    let mut commits = Vec::with_capacity(shas.len());
    for sha in shas {
        let budget = deadline.saturating_duration_since(std::time::Instant::now());
        if budget.is_zero() {
            return Err(OUT_OF_TIME.to_owned());
        }
        let parent = format!("{sha}^1");
        let changed = run_git(
            repo,
            &[
                OsStr::new("diff"),
                OsStr::new("--name-only"),
                OsStr::new(&parent),
                OsStr::new(&sha),
                OsStr::new("--"),
                OsStr::new(crate::tests_map::MAP_FILE),
            ],
            budget,
        )
        .await?;
        if !changed.succeeded() {
            return Err(format!(
                "could not diff {sha} against its first parent: {}",
                changed.output_tail.trim()
            ));
        }
        let touches_map = !changed.stdout.trim().is_empty();
        commits.push((sha, touches_map));
    }
    Ok(commits)
}

/// Every local branch and remote-tracking ref, as full refnames (`refs/heads/...`,
/// `refs/remotes/...`). `land.rs` uses it to avoid deleting a cargo target directory another live
/// branch also derives.
pub async fn branch_refs(path: &Path, deadline: std::time::Instant) -> Result<Vec<String>, String> {
    let budget = deadline.saturating_duration_since(std::time::Instant::now());
    if budget.is_zero() {
        return Err("the operation ran out of time before the branches could be listed".to_owned());
    }
    let result = run_git(
        path,
        &[
            OsStr::new("for-each-ref"),
            OsStr::new("--format=%(refname)"),
            OsStr::new("refs/heads"),
            OsStr::new("refs/remotes"),
        ],
        budget,
    )
    .await?;
    if !result.succeeded() {
        return Err(format!(
            "could not list the branches: {}",
            result.output_tail.trim()
        ));
    }
    Ok(result
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// The branch `origin`'s `HEAD` points at, or `None` when there is no `origin` or no such symbolic
/// ref — never an error, because "cannot derive this way" is not "something is broken", and
/// `land::integration_branch` has two more ways to answer before it has to refuse.
pub async fn default_remote_branch(
    path: &Path,
    deadline: std::time::Instant,
) -> Result<Option<String>, String> {
    let budget = deadline.saturating_duration_since(std::time::Instant::now());
    if budget.is_zero() {
        return Err(
            "the operation ran out of time before origin's default branch could be read".to_owned(),
        );
    }
    let result = run_git(
        path,
        &[
            OsStr::new("symbolic-ref"),
            OsStr::new("refs/remotes/origin/HEAD"),
        ],
        budget,
    )
    .await?;
    if !result.succeeded() {
        return Ok(None);
    }
    Ok(result
        .stdout
        .lines()
        .next()
        .and_then(|line| line.trim().strip_prefix("refs/remotes/origin/"))
        .filter(|branch| !branch.is_empty())
        .map(str::to_owned))
}

/// Writes `nucleos.integrationBranch = <branch>` into the repository's LOCAL git config, which is
/// where the `reference-transaction` hook reads the branch it closes to anything but the queue.
///
/// Config only, no ref. `--local` so a path outside every repository is refused instead of landing
/// in a global file; the local config is shared by every worktree.
pub async fn set_integration_config(
    repo: &Path,
    branch: &str,
    deadline: std::time::Instant,
) -> Result<(), String> {
    let budget = deadline.saturating_duration_since(std::time::Instant::now());
    if budget.is_zero() {
        return Err(
            "the operation ran out of time before the integration branch could be recorded"
                .to_owned(),
        );
    }
    let result = run_git(
        repo,
        &[
            OsStr::new("config"),
            OsStr::new("--local"),
            OsStr::new("nucleos.integrationBranch"),
            OsStr::new(branch),
        ],
        budget,
    )
    .await?;
    if !result.succeeded() {
        return Err(format!(
            "could not record the integration branch in {}: {}",
            repo.display(),
            result.output_tail.trim()
        ));
    }
    Ok(())
}

/// Writes `nucleos.releaseBranch = <release>` into the LOCAL git config: the second branch the
/// `reference-transaction` hook closes to anything but the queue. Same rules as
/// `set_integration_config` (config only, no ref; `--local` so a non-repo is refused).
pub async fn set_release_config(
    root: &Path,
    release: &str,
    deadline: std::time::Instant,
) -> Result<(), String> {
    let budget = deadline.saturating_duration_since(std::time::Instant::now());
    if budget.is_zero() {
        return Err(
            "the operation ran out of time before the release branch could be recorded".to_owned(),
        );
    }
    let result = run_git(
        root,
        &[
            OsStr::new("config"),
            OsStr::new("--local"),
            OsStr::new("nucleos.releaseBranch"),
            OsStr::new(release),
        ],
        budget,
    )
    .await?;
    if !result.succeeded() {
        return Err(format!(
            "could not record the release branch in {}: {}",
            root.display(),
            result.output_tail.trim()
        ));
    }
    Ok(())
}

/// The canonical identity of the repository at `path`, for the queue to take its lock on.
///
/// Keyed on `--git-common-dir`, which is one value for every linked worktree (`--git-dir` is
/// per-worktree and would let two merges run against the same refs). `--show-toplevel` must equal
/// `path`, because `git -C` walks UP to an enclosing repository; so a project rooted below a
/// repository root, or a bare repository, is refused. Both paths are canonicalised before comparing
/// (git answers with forward slashes, the caller holds a Windows path).
pub async fn repo_key(path: &Path, deadline: std::time::Instant) -> Result<String, String> {
    let budget = deadline.saturating_duration_since(std::time::Instant::now());
    if budget.is_zero() {
        return Err(
            "the operation ran out of time before the repository could be identified".to_owned(),
        );
    }

    let result = run_git(
        path,
        &[
            OsStr::new("rev-parse"),
            OsStr::new("--path-format=absolute"),
            OsStr::new("--show-toplevel"),
            OsStr::new("--git-common-dir"),
        ],
        budget,
    )
    .await?;
    // Two refusals, deliberately worded apart: this one is "git found no repository from here at
    // all", the one below is "git found one, and it is not this directory". A test needs the message
    // to say WHICH guard answered.
    if !result.succeeded() {
        return Err(format!(
            "{} is not inside a git repository: {}",
            path.display(),
            result.output_tail.trim()
        ));
    }

    // Order matters and is fixed by the argv above: `--show-toplevel` first, `--git-common-dir`
    // second. `rev-parse` prints its answers in the order it was asked for them.
    let mut lines = result.stdout.lines();
    let (Some(toplevel), Some(common_dir)) = (lines.next(), lines.next()) else {
        return Err(format!(
            "git did not report both a top level and a common directory for {}",
            path.display()
        ));
    };

    let toplevel = canonical(Path::new(toplevel.trim())).await?;
    if canonical(path).await? != toplevel {
        return Err(format!(
            "{} is not the root of a repository — it sits inside {toplevel}",
            path.display()
        ));
    }

    canonical(Path::new(common_dir.trim())).await
}

/// The branch a worktree has checked out, or why that question has no usable answer.
///
/// `--show-toplevel` must equal `path`: `git -C` walks UP, so a removed worktree would otherwise
/// answer with the enclosing checkout's branch. A detached HEAD is `Ok("HEAD")`; refusing it is
/// `vcs::merge_from_command`'s decision.
pub async fn current_branch(path: &Path, deadline: std::time::Instant) -> Result<String, String> {
    let budget = deadline.saturating_duration_since(std::time::Instant::now());
    if budget.is_zero() {
        return Err("the operation ran out of time before the branch could be read".to_owned());
    }

    let result = run_git(
        path,
        &[
            OsStr::new("rev-parse"),
            OsStr::new("--path-format=absolute"),
            OsStr::new("--show-toplevel"),
            OsStr::new("--abbrev-ref"),
            OsStr::new("HEAD"),
        ],
        budget,
    )
    .await?;
    if !result.succeeded() {
        return Err(format!(
            "{} is not inside a git repository: {}",
            path.display(),
            result.output_tail.trim()
        ));
    }

    // Order is fixed by the argv above: the top level first, then HEAD abbreviated.
    let mut lines = result.stdout.lines();
    let (Some(toplevel), Some(branch)) = (lines.next(), lines.next()) else {
        return Err(format!(
            "git did not report both a top level and a branch for {}",
            path.display()
        ));
    };

    let toplevel = canonical(Path::new(toplevel.trim())).await?;
    if canonical(path).await? != toplevel {
        return Err(format!(
            "{} is not the root of a worktree — it sits inside {toplevel}",
            path.display()
        ));
    }

    Ok(branch.trim().to_owned())
}

/// A path in the one spelling the filesystem itself uses.
///
/// On Windows this is a verbatim path (`\\?\C:\…`): fine as a key, but not comparable with a stored
/// `project_root`.
pub async fn canonical(path: &Path) -> Result<String, String> {
    tokio::fs::canonicalize(path)
        .await
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|error| format!("could not canonicalise {}: {error}", path.display()))
}

/// `path` without the `\\?\` that `canonical` puts in front of a drive path on Windows.
///
/// For a root handed to git (`worktree add` fails under `\\?\`). Only a drive path is stripped;
/// `\\?\UNC\…` and other verbatim forms are returned as they came.
pub fn without_verbatim_prefix(path: &Path) -> std::path::PathBuf {
    match path.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => std::path::PathBuf::from(rest),
        _ => path.to_path_buf(),
    }
}

/// The object id `rev` names, or the outcome to record when git will not resolve it.
///
/// Reads `stdout`, not `output_tail`: the tail may carry a truncation marker.
pub(super) async fn revision(
    repo: &Path,
    rev: &str,
    deadline: std::time::Instant,
) -> Result<String, Outcome> {
    let resolved = git(repo, &["rev-parse", rev], deadline).await?;
    if !resolved.succeeded() {
        return Err(failed(
            format!("could not resolve {rev} in {}", repo.display()),
            &resolved,
        ));
    }
    Ok(resolved.stdout.trim().to_owned())
}
