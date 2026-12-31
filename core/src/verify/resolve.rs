//! Resolving the repository state and paths to verify.

use super::*;
use crate::execution::vcs;

/// One git read inside a request's budget.
///
/// Calls `run_git` directly, past `git_exec`'s list of sanctioned entries, for the reason
/// `map_stamp::digest` gives: this is not a queue operation and writes nothing. It keeps the
/// property that list protects anyway — what is left of `deadline` is computed here, and an
/// already-spent budget is refused before a child is spawned.
pub(super) async fn git(
    repo: &Path,
    args: &[&str],
    deadline: Instant,
) -> Result<CommandResult, String> {
    let budget = deadline.saturating_duration_since(Instant::now());
    if budget.is_zero() {
        return Err("the request ran out of time before git could answer".to_owned());
    }
    let args: Vec<&OsStr> = args.iter().map(|arg| OsStr::new(*arg)).collect();
    git_exec::run_git(repo, &args, budget).await
}

/// Which worktree is verified, and the project it belongs to.
///
/// A job node verifies the worktree its run works in and nothing else: verification runs the
/// project's own commands, so naming another worktree would run them over code this run does not
/// own. The owner may name any worktree, but it has to be a registered worktree of a known
/// project — a path that merely holds a `.git` is not something the daemon has agreed to run.
pub async fn resolve_worktree(
    pool: &SqlitePool,
    caller: Caller,
    asked: Option<&str>,
    deadline: Instant,
) -> Result<(PathBuf, String), VerifyError> {
    let (root, run_project) = match caller {
        Caller::Run(id) => {
            let row: Option<(Option<String>, Option<String>, Option<String>)> =
                sqlx::query_as("SELECT project_id, cwd, chat_id FROM runs WHERE id = ?")
                    .bind(id)
                    .fetch_optional(pool)
                    .await
                    .map_err(internal)?;
            let (project_id, cwd, chat_id) = row.unwrap_or_default();
            let Some(cwd) = cwd else {
                // A chat turn never stamps `runs.cwd`; its project is the one its chat is rooted in.
                if let Some(chat_id) = chat_id {
                    return chat_turn_worktree(pool, id, &chat_id, asked, deadline).await;
                }
                return Err(VerifyError::Forbidden(format!(
                    "run {id} has no working directory to verify"
                )));
            };
            let own = git_exec::toplevel(Path::new(&cwd), deadline)
                .await
                .map_err(|error| {
                    VerifyError::Unprocessable(format!("{cwd} is not a git worktree: {error}"))
                })?;
            if let Some(asked) = asked {
                let own_key = git_exec::canonical(&own)
                    .await
                    .map_err(VerifyError::Unprocessable)?;
                // A path that cannot be canonicalised cannot be the run's own, which can.
                let asked_key = git_exec::canonical(Path::new(asked)).await.ok();
                if asked_key.as_deref() != Some(own_key.as_str()) {
                    return Err(VerifyError::Forbidden(format!(
                        "a job node verifies its own worktree, {}",
                        own.display()
                    )));
                }
            }
            (own, project_id)
        }
        // The daemon names the job's worktree itself, and it is held to the same registered-
        // worktree-of-a-known-project check as the owner's.
        Caller::Merge(_)
        | Caller::Owner
        | Caller::Job(_)
        | Caller::Postgate
        | Caller::FlakeCheck
        | Caller::Bisect
        | Caller::Probe => {
            let Some(asked) = asked else {
                return Err(VerifyError::BadRequest("worktree is required".to_owned()));
            };
            // A relative path would be resolved against the daemon's own directory, which is
            // never what a caller in another directory meant.
            if !Path::new(asked).is_absolute() {
                return Err(VerifyError::BadRequest(format!(
                    "worktree must be an absolute path, not {asked}"
                )));
            }
            let root = git_exec::toplevel(Path::new(asked), deadline)
                .await
                .map_err(|error| {
                    VerifyError::Unprocessable(format!("{asked} is not a git worktree: {error}"))
                })?;
            (root, None)
        }
    };
    confirm_registered(pool, root, run_project, deadline).await
}

/// A chat turn verifies in the project its chat is rooted in (`chats.cwd`, which `chats` has no
/// project column to replace). With no worktree asked for it is that root's own worktree; an asked
/// one must be the project root or another registered worktree of the same project.
async fn chat_turn_worktree(
    pool: &SqlitePool,
    run_id: i64,
    chat_id: &str,
    asked: Option<&str>,
    deadline: Instant,
) -> Result<(PathBuf, String), VerifyError> {
    let cwd: Option<String> = sqlx::query_scalar("SELECT cwd FROM chats WHERE chat_id = ?")
        .bind(chat_id)
        .fetch_optional(pool)
        .await
        .map_err(internal)?
        .flatten();
    let Some(cwd) = cwd else {
        return Err(VerifyError::Forbidden(format!(
            "run {run_id} is a turn of a chat with no project directory, so there is no worktree to verify"
        )));
    };
    let chat_root = git_exec::toplevel(Path::new(&cwd), deadline)
        .await
        .map_err(|error| {
            VerifyError::Unprocessable(format!("{cwd} is not a git worktree: {error}"))
        })?;
    let chat_project = vcs::project_for_worktree(pool, &chat_root, deadline)
        .await
        .map_err(VerifyError::NotFound)?;
    let root = match asked {
        None => chat_root,
        Some(asked) => {
            if !Path::new(asked).is_absolute() {
                return Err(VerifyError::BadRequest(format!(
                    "worktree must be an absolute path, not {asked}"
                )));
            }
            git_exec::toplevel(Path::new(asked), deadline)
                .await
                .map_err(|error| {
                    VerifyError::Unprocessable(format!("{asked} is not a git worktree: {error}"))
                })?
        }
    };
    // The shared tail refuses a worktree of another project and one git does not list.
    confirm_registered(pool, root, Some(chat_project), deadline).await
}

/// The registered-worktree-of-a-known-project check every caller passes: `root` must belong to a
/// rostered project (the run's own, when it has one) and be listed by that project's git.
async fn confirm_registered(
    pool: &SqlitePool,
    root: PathBuf,
    run_project: Option<String>,
    deadline: Instant,
) -> Result<(PathBuf, String), VerifyError> {
    let project_id = vcs::project_for_worktree(pool, &root, deadline)
        .await
        .map_err(VerifyError::NotFound)?;
    if let Some(run_project) = run_project.as_deref()
        && run_project != project_id
    {
        return Err(VerifyError::Forbidden(format!(
            "this run belongs to {run_project}, but its worktree is in {project_id}"
        )));
    }
    let project_root = inspect::project_root(pool, &project_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| {
            VerifyError::NotFound(format!("project {project_id} has no root recorded"))
        })?;

    let listed = git(
        Path::new(&project_root),
        &["worktree", "list", "--porcelain"],
        deadline,
    )
    .await
    .map_err(VerifyError::Unprocessable)?;
    if !listed.succeeded() {
        return Err(VerifyError::Unprocessable(format!(
            "could not list {project_id}'s worktrees: {}",
            listed.output_tail
        )));
    }
    let root_key = git_exec::canonical(&root)
        .await
        .map_err(VerifyError::Unprocessable)?;
    let mut registered = false;
    for path in listed
        .stdout
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
    {
        // A listed worktree whose directory is gone cannot canonicalise; it is simply not ours.
        if git_exec::canonical(Path::new(path)).await.ok().as_deref() == Some(root_key.as_str()) {
            registered = true;
            break;
        }
    }
    if !registered {
        return Err(VerifyError::NotFound(format!(
            "{} is not a worktree of {project_id}",
            root.display()
        )));
    }
    Ok((root, project_id))
}

/// The full object id `rev` names in `repo`, or why git would not resolve it to a commit.
pub async fn resolve_commit(repo: &Path, rev: &str, deadline: Instant) -> Result<String, String> {
    let spec = format!("{rev}^{{commit}}");
    let resolved = git(repo, &["rev-parse", "--verify", "--quiet", &spec], deadline).await?;
    let sha = resolved.stdout.trim();
    if !resolved.succeeded() || sha.is_empty() {
        return Err(format!("{rev} is not a commit here"));
    }
    Ok(sha.to_owned())
}

/// The tree object `rev` names in `repo`: what a commit's content is, whatever its history.
pub async fn tree_of(repo: &Path, rev: &str, deadline: Instant) -> Result<String, String> {
    let spec = format!("{rev}^{{tree}}");
    let resolved = git(repo, &["rev-parse", "--verify", "--quiet", &spec], deadline).await?;
    let tree = resolved.stdout.trim();
    if !resolved.succeeded() || tree.is_empty() {
        return Err(format!("{rev} has no tree here"));
    }
    Ok(tree.to_owned())
}

/// `HEAD`'s tree when `worktree` has nothing uncommitted, `None` when it has anything: a tracked
/// edit, a staged one or an untracked file (ignored files do not count, git does not list them).
pub(super) async fn clean_tree(
    worktree: &Path,
    deadline: Instant,
) -> Result<Option<String>, String> {
    let status = git(
        worktree,
        &["status", "--porcelain", "-z", "--untracked-files=all"],
        deadline,
    )
    .await?;
    if !status.succeeded() {
        return Err(format!(
            "could not read the worktree's status: {}",
            status.output_tail
        ));
    }
    if !status.stdout.is_empty() {
        return Ok(None);
    }
    tree_of(worktree, "HEAD", deadline).await.map(Some)
}

/// The recorded base, moved forward to the merge base with `target` when the branch has merged it.
///
/// The recorded base stays exact while the integration branch moves on without the branch. Once the
/// branch merges the integration branch, the newer merge base keeps master's own changes out of the
/// branch's diff. Any failure, a merge base that does not descend from `recorded`, or a HEAD that
/// `target` already contains, keeps `recorded`.
pub(super) async fn advance_base(
    worktree_root: &Path,
    recorded: &str,
    target: &str,
    deadline: Instant,
) -> String {
    let Ok(found) = git(worktree_root, &["merge-base", "HEAD", target], deadline).await else {
        return recorded.to_owned();
    };
    let mb = found.stdout.trim();
    if !found.succeeded() || mb.is_empty() || mb == recorded {
        return recorded.to_owned();
    }
    // A merge base equal to HEAD means HEAD is already contained in `target` (the worktree stands
    // on the integration branch itself, or has no work of its own): advancing would empty the diff.
    match git(worktree_root, &["rev-parse", "HEAD"], deadline).await {
        Ok(head) if head.succeeded() && head.stdout.trim() != mb => {}
        _ => return recorded.to_owned(),
    }
    match git(
        worktree_root,
        &["merge-base", "--is-ancestor", recorded, mb],
        deadline,
    )
    .await
    {
        Ok(result) if result.succeeded() => mb.to_owned(),
        _ => recorded.to_owned(),
    }
}

/// The commit `own` and `scope` diff against.
///
/// In order: what the caller named; the base the daemon recorded when it created this worktree
/// (exact, survives the integration branch moving on, but moved up to the merge base with the
/// integration branch once the branch has merged it); else the merge base with the project's
/// integration branch, which is what a hand-made worktree branched from.
pub async fn resolve_base(
    pool: &SqlitePool,
    project_id: &str,
    project_root: &Path,
    worktree_root: &Path,
    explicit: Option<&str>,
    deadline: Instant,
) -> Result<String, VerifyError> {
    if let Some(explicit) = explicit {
        // Hex only: whatever is passed here reaches git's argv, and a ref name could be an option.
        let well_formed =
            (7..=40).contains(&explicit.len()) && explicit.chars().all(|c| c.is_ascii_hexdigit());
        if !well_formed {
            return Err(VerifyError::BadRequest(format!(
                "base must be a commit id (7 to 40 hex digits), not {explicit}"
            )));
        }
        return resolve_commit(worktree_root, explicit, deadline)
            .await
            .map_err(VerifyError::Unprocessable);
    }

    let mut reasons = Vec::new();

    let recorded: Vec<(String, String)> = sqlx::query_as(
        "SELECT path, base_sha FROM worktrees WHERE project_id = ? AND removed_at IS NULL \
         AND base_sha IS NOT NULL ORDER BY created_at DESC",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
    .map_err(internal)?;
    let root_key = git_exec::canonical(worktree_root).await.ok();
    if let Some(root_key) = root_key.as_deref() {
        for (path, base_sha) in recorded {
            if git_exec::canonical(Path::new(&path)).await.ok().as_deref() == Some(root_key) {
                return Ok(
                    match land::integration_branch(pool, project_id, project_root, deadline).await {
                        Ok(branch) => {
                            let target = format!("refs/heads/{}", branch.as_str());
                            advance_base(worktree_root, &base_sha, &target, deadline).await
                        }
                        Err(_) => base_sha,
                    },
                );
            }
        }
    }
    reasons.push("the daemon recorded no base for this worktree".to_owned());

    match land::integration_branch(pool, project_id, project_root, deadline).await {
        Ok(branch) => {
            let target = format!("refs/heads/{}", branch.as_str());
            match git(worktree_root, &["merge-base", "HEAD", &target], deadline).await {
                Ok(result) if result.succeeded() && !result.stdout.trim().is_empty() => {
                    return Ok(result.stdout.trim().to_owned());
                }
                Ok(result) => reasons.push(format!(
                    "no merge base with {}: {}",
                    branch.as_str(),
                    result.output_tail.trim()
                )),
                Err(error) => reasons.push(error),
            }
        }
        Err(error) => reasons.push(error),
    }

    Err(VerifyError::Unprocessable(format!(
        "cannot resolve a base: {}",
        reasons.join("; ")
    )))
}

/// The base a `cover` request diffs from: the post-merge gate's newest proof for the project's land
/// target that the worktree descends from.
///
/// The candidates are `covered_sha` and `last_green_sha`; each must resolve here and be an ancestor
/// of the worktree's `HEAD`. When both qualify the newer one wins. A diff from an older green is a
/// superset of the branch's own diff, so a base that is too old only ever selects more groups.
pub(super) async fn cover_base(
    pool: &SqlitePool,
    project_id: &str,
    project_root: &Path,
    worktree_root: &Path,
    deadline: Instant,
) -> Result<String, VerifyError> {
    let Some(state) = verify_postgate::load(pool, project_id)
        .await
        .map_err(internal)?
    else {
        return Err(VerifyError::Unprocessable(format!(
            "the post-merge gate holds no green for {project_id}"
        )));
    };
    let branch = land::integration_branch(pool, project_id, project_root, deadline)
        .await
        .map_err(VerifyError::Unprocessable)?;
    if state.target != branch.as_str() {
        return Err(VerifyError::Unprocessable(format!(
            "the post-merge gate tracks {}, not {}; there is no green to cover from",
            state.target,
            branch.as_str()
        )));
    }

    newest_proof(&state, worktree_root, deadline)
        .await?
        .ok_or_else(|| {
            VerifyError::Unprocessable(format!(
                "no green or covered commit of {branch} is in this worktree's history; merge {branch} first",
                branch = branch.as_str()
            ))
        })
}

/// The newest of the gate's `covered_sha` / `last_green_sha` that resolves in `worktree_root` and
/// is an ancestor of its `HEAD`, or `None` when neither qualifies.
async fn newest_proof(
    state: &verify_postgate::State,
    worktree_root: &Path,
    deadline: Instant,
) -> Result<Option<String>, VerifyError> {
    let mut kept: Vec<String> = Vec::new();
    for candidate in [&state.covered_sha, &state.last_green_sha]
        .into_iter()
        .flatten()
    {
        let Ok(sha) = resolve_commit(worktree_root, candidate, deadline).await else {
            continue;
        };
        if kept.contains(&sha) {
            continue;
        }
        if is_ancestor(worktree_root, &sha, "HEAD", deadline).await? {
            kept.push(sha);
        }
    }

    match kept.as_slice() {
        [] => Ok(None),
        [only] => Ok(Some(only.clone())),
        [first, second] => {
            // The newer of the two is the one the other is an ancestor of; unrelated proofs are
            // both valid bases, and the first (`covered_sha`) is the more recently measured.
            if is_ancestor(worktree_root, first, second, deadline).await? {
                Ok(Some(second.clone()))
            } else {
                Ok(Some(first.clone()))
            }
        }
        _ => unreachable!("there are two candidates at most"),
    }
}

/// The `NUCLEOS_GATE_BASE` for a unit the post-merge gate runs in `worktree_root`: what the
/// project's `gate_command` (`gate-diff.sh`) diffs `HEAD` from to choose its targets.
///
/// The newest green or covered commit that `HEAD` descends from; with none, the repository's root
/// commit, so the diff spans the whole tree and every target is selected. Never empty on success:
/// the gate worktree sits at the target's tip, where `gate-diff.sh`'s own default base (the merge
/// base with `master`) is `HEAD` itself and selects nothing. `None` only when git cannot answer.
/// Read from the stored state at run time because a unit is started again by crash recovery and by
/// bisect probes, not only by the tick that first queued it.
///
/// With `rules` (the post-land gate, its recheck and bisect probes; never a probe of the master
/// head) a local gate target the last green did not cover skips the proof and takes the root commit, so every target runs once.
pub(super) async fn postgate_gate_base(
    pool: &SqlitePool,
    project_id: &str,
    worktree_root: &Path,
    deadline: Instant,
    rules: Option<&crate::config::AutopilotRules>,
) -> Option<String> {
    let state = verify_postgate::load(pool, project_id).await.ok().flatten();
    let full_run =
        rules.is_some_and(|rules| verify_postgate::needs_full_run(state.as_ref(), rules));
    if !full_run
        && let Some(state) = state
        && let Ok(Some(sha)) = newest_proof(&state, worktree_root, deadline).await
    {
        return Some(sha);
    }
    let roots = git(
        worktree_root,
        &["rev-list", "--max-parents=0", "HEAD"],
        deadline,
    )
    .await
    .ok()?;
    if !roots.succeeded() {
        return None;
    }
    roots
        .stdout
        .lines()
        .next()
        .map(|root| root.trim().to_owned())
}

/// Whether `ancestor` is an ancestor of `descendant` (or the same commit) in `repo`.
pub(super) async fn is_ancestor(
    repo: &Path,
    ancestor: &str,
    descendant: &str,
    deadline: Instant,
) -> Result<bool, VerifyError> {
    git(
        repo,
        &["merge-base", "--is-ancestor", ancestor, descendant],
        deadline,
    )
    .await
    .map(|result| result.succeeded())
    .map_err(VerifyError::Unprocessable)
}

/// Splits git's `-z` output into its non-empty entries.
pub(super) fn nul_separated(stdout: &str) -> impl Iterator<Item = &str> {
    stdout.split('\0').filter(|entry| !entry.is_empty())
}

/// Files the daemon itself writes into a ticket worktree. Untracked, they are not the caller's code
/// and match no test group, so counting them would force a full sweep.
fn is_daemon_footprint(path: &str) -> bool {
    path == ".mcp.json"
        || [".nucleos/", ".claude/", ".agents/", ".ai/", ".codex/"]
            .iter()
            .any(|prefix| path.starts_with(prefix))
}

/// Every path that differs from `base`: committed or not, and untracked files too, because a new
/// file nobody has added yet is still code the caller is about to hand in.
pub async fn changed_paths(
    worktree_root: &Path,
    base: &str,
    deadline: Instant,
) -> Result<Vec<String>, VerifyError> {
    let diff = git(
        worktree_root,
        &["diff", "--name-only", "-z", "--no-renames", base, "--"],
        deadline,
    )
    .await
    .map_err(VerifyError::Unprocessable)?;
    if !diff.succeeded() {
        return Err(VerifyError::Unprocessable(format!(
            "could not diff against {base}: {}",
            diff.output_tail
        )));
    }
    let untracked = git(
        worktree_root,
        &["ls-files", "-z", "--others", "--exclude-standard"],
        deadline,
    )
    .await
    .map_err(VerifyError::Unprocessable)?;
    if !untracked.succeeded() {
        return Err(VerifyError::Unprocessable(format!(
            "could not list untracked files: {}",
            untracked.output_tail
        )));
    }
    let paths: BTreeSet<String> = nul_separated(&diff.stdout)
        .chain(nul_separated(&untracked.stdout).filter(|path| !is_daemon_footprint(path)))
        .map(str::to_owned)
        .collect();
    Ok(paths.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A generous budget for the production `git` calls under test: it is a guard against a hang, not
    /// a measurement. A 30 s one expired on a loaded gate, `advance_base` then (correctly) kept the
    /// recorded base, and the assertion read as a sha mismatch.
    const BUDGET: Duration = Duration::from_secs(600);

    /// Git isolated from the machine it runs on: no system or global config (no `fsmonitor`, hooks,
    /// `gc`, `autocrlf` or template directory of whoever runs the suite), and a fixed identity and
    /// date from the environment, so commit ids do not depend on the clock.
    fn run_git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.autocrlf=false",
                "-c",
                "gc.auto=0",
                "-c",
                "commit.gpgsign=false",
            ])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.join(".no-global-gitconfig"))
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .env("GIT_MERGE_AUTOEDIT", "no")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// Master at C0, branch `work` at C0 (the recorded base), master then
    /// advances to C1 (adds `img.png`), and `work` commits `core.rs`.
    /// Returns (dir, C0, C1).
    fn fixture() -> (tempfile::TempDir, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q", "-b", "master"]);
        std::fs::write(root.join("a.txt"), "a").unwrap();
        run_git(root, &["add", "-A"]);
        run_git(root, &["commit", "-q", "-m", "c0"]);
        let c0 = run_git(root, &["rev-parse", "HEAD"]);
        run_git(root, &["branch", "work"]);
        std::fs::write(root.join("img.png"), "png").unwrap();
        run_git(root, &["add", "-A"]);
        run_git(root, &["commit", "-q", "-m", "c1"]);
        let c1 = run_git(root, &["rev-parse", "HEAD"]);
        run_git(root, &["checkout", "-q", "work"]);
        std::fs::write(root.join("core.rs"), "fn main() {}").unwrap();
        run_git(root, &["add", "-A"]);
        run_git(root, &["commit", "-q", "-m", "work change"]);
        (dir, c0, c1)
    }

    #[test]
    fn a_daemon_footprint_path_is_recognised() {
        for yes in [
            ".mcp.json",
            ".nucleos/workflow/x.md",
            ".claude/settings.json",
            ".agents/a",
            ".ai/b",
            ".codex/c",
        ] {
            assert!(is_daemon_footprint(yes), "{yes}");
        }
        for no in ["core/src/a.rs", "docs/.mcp.json.md", ".nucleosx/a"] {
            assert!(!is_daemon_footprint(no), "{no}");
        }
    }

    #[tokio::test]
    async fn changed_paths_skips_untracked_footprint_but_keeps_tracked_edits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q", "-b", "master"]);
        std::fs::create_dir_all(root.join(".nucleos")).unwrap();
        std::fs::write(root.join(".nucleos/flows.yaml"), "a: 1").unwrap();
        run_git(root, &["add", "-A"]);
        run_git(root, &["commit", "-q", "-m", "c0"]);
        let base = run_git(root, &["rev-parse", "HEAD"]);
        std::fs::write(root.join(".nucleos/flows.yaml"), "a: 2").unwrap();
        std::fs::write(root.join(".mcp.json"), "{}").unwrap();
        std::fs::create_dir_all(root.join(".codex")).unwrap();
        std::fs::write(root.join(".codex/x"), "x").unwrap();
        std::fs::create_dir_all(root.join("core/src")).unwrap();
        std::fs::write(root.join("core/src/new.rs"), "").unwrap();
        let deadline = Instant::now() + BUDGET;
        let paths = changed_paths(root, &base, deadline).await.unwrap();
        assert_eq!(paths, [".nucleos/flows.yaml", "core/src/new.rs"]);
    }

    #[tokio::test]
    async fn a_branch_that_merged_the_integration_branch_diffs_from_the_newer_merge_base() {
        let (dir, c0, c1) = fixture();
        run_git(dir.path(), &["merge", "-q", "--no-edit", "master"]);
        let deadline = Instant::now() + BUDGET;
        let base = advance_base(dir.path(), &c0, "refs/heads/master", deadline).await;
        assert_eq!(base, c1);
    }

    #[tokio::test]
    async fn a_branch_that_never_merged_keeps_its_recorded_base() {
        let (dir, c0, _c1) = fixture();
        let deadline = Instant::now() + BUDGET;
        let base = advance_base(dir.path(), &c0, "refs/heads/master", deadline).await;
        assert_eq!(base, c0);
    }
}
