//! "Proven in the promoted branch": the only ground on which a branch is removed automatically.
//!
//! The owner rule: a worktree or a branch goes on its own only when its work is PROVEN to be in the
//! promoted branch (`master`, or the configured release branch). Landed in the integration branch and
//! not yet promoted is not enough, and anything unproven is never removed. The proofs are ancestry or
//! a `Landed-Tip` ([`is_landed`]), exact patch equivalence, and the daemon's own land record when the
//! land commit is in the promoted branch and provably holds this very tip. Every doubt answers `false`.
//!
//! `promoted` is a local branch name everywhere here, never the main checkout's `HEAD`.

use super::*;
use std::collections::HashSet;
use std::time::Instant;

/// Precedes each commit's patch in the `git log` output read here.
const COMMIT_MARK: &str = "\0nucleos-commit\0";
/// Above this many bytes of paths, promoted commits are read whole: Windows caps a command line.
const PATHSPEC_BYTES: usize = 8000;
/// The diff flags both sides of a patch comparison are made with, whatever the configuration says.
const PATCH_ARGS: [&str; 10] = [
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--no-renames",
    "--binary",
    "--full-index",
    "--unified=3",
    "--inter-hunk-context=0",
    "--diff-algorithm=myers",
    "--submodule=short",
];

/// What [`delete_proven_branch`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Deletion {
    /// The branch is gone; `tip` stays reachable from `saved_ref` under `refs/nucleos/discarded/`.
    Deleted { tip: String, saved_ref: String },
    /// Nothing was removed, and why.
    Kept { reason: String },
}

/// The branch whose content counts as promoted: the project's `release_branch`, else `master`, else
/// `main`. `Err` when that branch is not in the repository.
pub async fn promoted_branch(
    project_id: &str,
    repo: &Path,
    deadline: Instant,
) -> Result<String, String> {
    let release = crate::project::policy::release_branch_of(project_id);
    pick_promoted(release.as_deref(), repo, deadline).await
}

async fn pick_promoted(
    release: Option<&str>,
    repo: &Path,
    deadline: Instant,
) -> Result<String, String> {
    let candidates = match release {
        // A configured branch that is missing has no substitute: another one would prove too much.
        Some(release) => vec![release],
        None => vec!["master", "main"],
    };
    for candidate in &candidates {
        if branch_exists(repo, candidate, deadline).await? {
            return Ok((*candidate).to_owned());
        }
    }
    Err(format!(
        "{} has no local {} branch to prove work against",
        repo.display(),
        candidates.join(" or ")
    ))
}

/// Whether the work of `tip` is proven to be in the local branch `promoted`. `land_record` is the
/// commit the daemon recorded as having landed it; it counts only when it is in `promoted` and holds
/// this tip, so a branch with commits added after its land is not proven by it.
///
/// A `tip` that names no commit is `Ok(false)`; `Err` means the question could not be answered.
pub async fn proven_in_promoted(
    repo: &Path,
    tip: &str,
    promoted: &str,
    land_record: Option<&str>,
    deadline: Instant,
) -> Result<bool, String> {
    let target = format!("refs/heads/{promoted}");
    if commit_of(repo, &target, deadline).await?.is_none() {
        return Err(format!("there is no local branch `{promoted}`"));
    }
    let Some(tip) = commit_of(repo, tip, deadline).await? else {
        return Ok(false);
    };
    if is_landed(repo, &tip, &target, deadline).await? {
        return Ok(true);
    }
    if let Some(record) = land_record
        && record_covers(repo, &tip, &target, record, deadline).await?
    {
        return Ok(true);
    }
    patches_are_in(repo, &tip, &target, deadline).await
}

/// Deletes the local `branch` when its tip is proven to be in `promoted`, after saving the tip under
/// `refs/nucleos/discarded/`. Never `promoted`, `integration`, `master`, `main` or a branch a worktree
/// has checked out.
pub async fn delete_proven_branch(
    repo: &Path,
    branch: &str,
    promoted: &str,
    integration: Option<&str>,
    land_record: Option<&str>,
    deadline: Instant,
) -> Result<Deletion, String> {
    let kept = |reason: String| Ok(Deletion::Kept { reason });
    if branch == promoted || integration == Some(branch) || matches!(branch, "master" | "main") {
        return kept(format!(
            "`{branch}` is a protected branch (default, integration or promoted)"
        ));
    }
    let reference = format!("refs/heads/{branch}");
    let Some(tip) = commit_of(repo, &reference, deadline).await? else {
        return kept(format!("there is no local branch `{branch}`"));
    };
    let listed = stdout(repo, &["worktree", "list", "--porcelain"], deadline).await?;
    let checked_out = format!("branch {reference}");
    if listed.lines().any(|line| line == checked_out) {
        return kept(format!("`{branch}` is checked out in a worktree"));
    }
    if !proven_in_promoted(repo, &tip, promoted, land_record, deadline).await? {
        return kept(format!(
            "the work of `{branch}` is not proven to be in `{promoted}`"
        ));
    }
    let saved_ref = save_tip(repo, branch, &tip, deadline).await?;
    if commit_of(repo, &reference, deadline).await?.as_deref() != Some(tip.as_str()) {
        return kept(format!("`{branch}` moved while it was being checked"));
    }
    stdout(
        repo,
        &["branch", "-D", "--end-of-options", branch],
        deadline,
    )
    .await?;
    Ok(Deletion::Deleted { tip, saved_ref })
}

/// Points a new `refs/nucleos/discarded/<safe branch>-<unix secs>` at `tip`, in the format of the
/// discard path, and returns its name.
async fn save_tip(
    repo: &Path,
    branch: &str,
    tip: &str,
    deadline: Instant,
) -> Result<String, String> {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let safe: String = branch
        .chars()
        .map(|c| match c {
            c if c.is_ascii_alphanumeric() || "-_.".contains(c) => c,
            _ => '-',
        })
        .collect();
    let base_ref = format!("refs/nucleos/discarded/{safe}-{seconds}");
    let mut reference = base_ref.clone();
    for attempt in 2..=1001_u32 {
        // The empty old value refuses to overwrite a ref that is already there.
        let saved = run(repo, &["update-ref", &reference, tip, ""], deadline).await?;
        if saved.succeeded() {
            return Ok(reference);
        }
        reference = format!("{base_ref}-{attempt}");
    }
    Err(format!("no free ref name under {base_ref}"))
}

async fn run(repo: &Path, args: &[&str], deadline: Instant) -> Result<CommandResult, String> {
    git(repo, args, deadline)
        .await
        .map_err(|outcome| match outcome {
            Outcome::Failed { reason, .. } => reason,
            other => format!("{other:?}"),
        })
}

/// The stdout of a git command that must succeed.
async fn stdout(repo: &Path, args: &[&str], deadline: Instant) -> Result<String, String> {
    let result = run(repo, args, deadline).await?;
    if !result.succeeded() {
        return Err(format!(
            "`git {}` failed: {}",
            args.join(" "),
            result.output_tail.trim()
        ));
    }
    Ok(result.stdout)
}

/// The commit `rev` names, or `None`.
async fn commit_of(repo: &Path, rev: &str, deadline: Instant) -> Result<Option<String>, String> {
    let commit = format!("{rev}^{{commit}}");
    let result = run(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &commit,
        ],
        deadline,
    )
    .await?;
    Ok(result.succeeded().then(|| result.stdout.trim().to_owned()))
}

/// Whether the recorded land commit is in `target` and holds `tip`: its `Landed-Tip` reaches `tip`,
/// or merging `tip` onto its first parent gives exactly its tree.
async fn record_covers(
    repo: &Path,
    tip: &str,
    target: &str,
    record: &str,
    deadline: Instant,
) -> Result<bool, String> {
    let Some(record) = commit_of(repo, record, deadline).await? else {
        return Ok(false);
    };
    if !is_ancestor(repo, &record, target, deadline).await? {
        return Ok(false);
    }
    let format = format!("--format=%(trailers:key={LANDED_TIP_TRAILER},valueonly)");
    let trailers = stdout(repo, &["log", "-1", &format, &record], deadline).await?;
    for landed in trailers.split_whitespace() {
        if let Some(landed) = commit_of(repo, landed, deadline).await?
            && is_ancestor(repo, tip, &landed, deadline).await?
        {
            return Ok(true);
        }
    }
    let Some(parent) = commit_of(repo, &format!("{record}^1"), deadline).await? else {
        return Ok(false);
    };
    let landed_tree = stdout(
        repo,
        &["rev-parse", &format!("{record}^{{tree}}")],
        deadline,
    )
    .await?;
    let parent_tree = stdout(
        repo,
        &["rev-parse", &format!("{parent}^{{tree}}")],
        deadline,
    )
    .await?;
    // A commit that changed nothing landed nothing.
    if landed_tree == parent_tree {
        return Ok(false);
    }
    let merged = run(
        repo,
        &["merge-tree", "--write-tree", &parent, tip],
        deadline,
    )
    .await?;
    Ok(merged.succeeded() && merged.stdout.lines().next() == Some(landed_tree.trim()))
}

/// A patch without what differs between two identical changes: blob ids of text files and hunk
/// positions. Whitespace and line endings stay, unlike `git patch-id`. `None` for an empty patch or
/// one whose bytes did not survive decoding.
fn normalised(patch: &str) -> Option<String> {
    let patch = patch.trim_matches('\n');
    if patch.is_empty() || patch.contains(char::REPLACEMENT_CHARACTER) {
        return None;
    }
    let lines: Vec<&str> = patch
        .split('\n')
        .filter(|line| !line.starts_with("index "))
        .map(|line| if line.starts_with("@@") { "@@" } else { line })
        .collect();
    Some(lines.join("\n"))
}

/// The patch of each non-merge commit of `range`, restricted to `paths` unless that is empty.
async fn commit_patches(
    repo: &Path,
    range: &str,
    paths: &[&str],
    deadline: Instant,
) -> Result<Vec<Option<String>>, String> {
    let format = "--format=%x00nucleos-commit%x00";
    let mut args = vec![
        "--literal-pathspecs",
        "log",
        "--no-merges",
        "--full-history",
        "--no-show-signature",
        "-p",
        format,
    ];
    args.extend(PATCH_ARGS);
    args.extend([range, "--"]);
    args.extend(paths);
    let listed = stdout(repo, &args, deadline).await?;
    Ok(listed.split(COMMIT_MARK).skip(1).map(normalised).collect())
}

/// Whether commits of `target` made exactly the changes of `tip`: one commit the whole diff from the
/// merge base (a squash), or, for a history without merges, one commit for each of the branch's.
/// Merging `tip` must also leave `target` as it is, so a change reverted since does not count.
async fn patches_are_in(
    repo: &Path,
    tip: &str,
    target: &str,
    deadline: Instant,
) -> Result<bool, String> {
    let merged = run(repo, &["merge-tree", "--write-tree", target, tip], deadline).await?;
    let tree = stdout(
        repo,
        &["rev-parse", &format!("{target}^{{tree}}")],
        deadline,
    )
    .await?;
    if !merged.succeeded() || merged.stdout.lines().next() != Some(tree.trim()) {
        return Ok(false);
    }
    let bases = run(repo, &["merge-base", "--all", target, tip], deadline).await?;
    let mut bases = bases.stdout.split_whitespace();
    let (Some(base), None) = (bases.next(), bases.next()) else {
        return Ok(false);
    };

    let mut args = vec!["diff"];
    args.extend(PATCH_ARGS);
    args.extend([base, tip, "--"]);
    let Some(whole) = normalised(&stdout(repo, &args, deadline).await?) else {
        return Ok(false);
    };
    let names = stdout(
        repo,
        &["diff", "--name-only", "--no-renames", "-z", base, tip, "--"],
        deadline,
    )
    .await?;
    let mut paths: Vec<&str> = names.split('\0').filter(|path| !path.is_empty()).collect();
    if paths.iter().map(|path| path.len() + 1).sum::<usize>() > PATHSPEC_BYTES {
        paths.clear();
    }

    let upstream = format!("{base}..{target}");
    let promoted: HashSet<String> = commit_patches(repo, &upstream, &paths, deadline)
        .await?
        .into_iter()
        .flatten()
        .collect();
    if promoted.contains(&whole) {
        return Ok(true);
    }

    // A merge's own resolution is in no patch, so a history holding one is only proven whole.
    let own = format!("{target}..{tip}");
    if !stdout(repo, &["rev-list", "--merges", &own, "--"], deadline)
        .await?
        .trim()
        .is_empty()
    {
        return Ok(false);
    }
    let commits = commit_patches(repo, &own, &[], deadline).await?;
    Ok(!commits.is_empty()
        && commits
            .iter()
            .all(|patch| patch.as_ref().is_some_and(|patch| promoted.contains(patch))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::git_exec::testkit;
    use std::path::PathBuf;
    use std::time::Duration;

    fn git_text(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn budget() -> Instant {
        Instant::now() + Duration::from_secs(120)
    }

    fn commit(repo: &Path, file: &str, content: &str) -> String {
        std::fs::write(repo.join(file), content).expect("write");
        git_text(repo, &["add", "-A"]);
        git_text(repo, &["commit", "-m", file]);
        git_text(repo, &["rev-parse", "HEAD"])
    }

    /// `master` with an `integration` branch and a `feat` branch of two commits, back on `master`.
    fn repo() -> (tempfile::TempDir, PathBuf, String) {
        let (container, repo) = testkit::init_contained_repo("proven-");
        git_text(&repo, &["checkout", "-B", "master"]);
        commit(&repo, "shared.txt", "one\ntwo\nthree\n");
        git_text(&repo, &["branch", "integration"]);
        git_text(&repo, &["checkout", "-b", "feat"]);
        commit(&repo, "a.txt", "a\n");
        let tip = commit(&repo, "b.txt", "b\n");
        git_text(&repo, &["checkout", "master"]);
        (container, repo, tip)
    }

    /// Squashes `feat` onto `target` as one commit, with the trailers when `trailers` is set.
    fn squash_onto(repo: &Path, target: &str, tip: &str, trailers: bool) -> String {
        git_text(repo, &["checkout", target]);
        git_text(repo, &["merge", "--squash", "feat"]);
        let message = if trailers {
            landing_message("land feat", &[], "feat", tip)
        } else {
            "land feat".to_owned()
        };
        git_text(repo, &["commit", "-m", &message]);
        let landed = git_text(repo, &["rev-parse", "HEAD"]);
        git_text(repo, &["checkout", "master"]);
        landed
    }

    async fn proven(repo: &Path, tip: &str, record: Option<&str>) -> bool {
        proven_in_promoted(repo, tip, "master", record, budget())
            .await
            .expect("an answer")
    }

    async fn delete(repo: &Path, branch: &str) -> Deletion {
        delete_proven_branch(repo, branch, "master", Some("integration"), None, budget())
            .await
            .expect("an answer")
    }

    #[tokio::test]
    async fn a_squash_land_in_master_is_proven_with_or_without_trailers() {
        for trailers in [true, false] {
            let (_container, repo, tip) = repo();
            commit(&repo, "other.txt", "moved on\n");
            squash_onto(&repo, "master", &tip, trailers);
            commit(&repo, "later.txt", "later\n");
            assert!(proven(&repo, "feat", None).await, "trailers: {trailers}");
        }
    }

    #[tokio::test]
    async fn a_squash_without_trailers_reverted_in_master_is_not_proven() {
        let (_container, repo, tip) = repo();
        squash_onto(&repo, "master", &tip, false);
        git_text(&repo, &["revert", "--no-edit", "HEAD"]);
        assert!(!proven(&repo, &tip, None).await);
    }

    #[tokio::test]
    async fn every_commit_cherry_picked_into_master_is_proven() {
        let (_container, repo, tip) = repo();
        commit(&repo, "other.txt", "moved on\n");
        git_text(&repo, &["cherry-pick", &format!("{tip}~1"), &tip]);
        assert!(proven(&repo, &tip, None).await);
    }

    #[tokio::test]
    async fn a_land_in_integration_is_proven_only_once_master_moves_past_it() {
        let (_container, repo, tip) = repo();
        let landed = squash_onto(&repo, "integration", &tip, true);
        assert!(!proven(&repo, &tip, None).await);
        assert!(!proven(&repo, &tip, Some(&landed)).await);
        git_text(&repo, &["merge", "--ff-only", "integration"]);
        assert!(proven(&repo, &tip, None).await);
    }

    #[tokio::test]
    async fn work_that_is_not_in_master_is_not_proven() {
        let (_container, repo, tip) = repo();
        assert!(!proven(&repo, &tip, None).await);
        // Only the first of its two commits reached master.
        git_text(&repo, &["cherry-pick", &format!("{tip}~1")]);
        assert!(!proven(&repo, &tip, None).await);
        assert!(!proven(&repo, "no-such-branch", None).await);
    }

    #[tokio::test]
    async fn a_change_differing_only_in_whitespace_is_not_proven() {
        let (_container, repo, _) = repo();
        git_text(&repo, &["checkout", "-b", "indented", "master"]);
        commit(&repo, "c.py", "if x:\n    a()\n    b()\n");
        git_text(&repo, &["checkout", "master"]);
        commit(&repo, "c.py", "if x:\n    a()\nb()\n");
        assert!(!proven(&repo, "indented", None).await);
    }

    #[tokio::test]
    async fn a_commit_added_after_the_land_keeps_the_branch() {
        for trailers in [true, false] {
            let (_container, repo, tip) = repo();
            let landed = squash_onto(&repo, "master", &tip, trailers);
            git_text(&repo, &["checkout", "feat"]);
            commit(&repo, "after.txt", "after the land\n");
            git_text(&repo, &["checkout", "master"]);
            assert!(!proven(&repo, "feat", Some(&landed)).await);
            assert!(matches!(delete(&repo, "feat").await, Deletion::Kept { .. }));
            git_text(&repo, &["rev-parse", "--verify", "refs/heads/feat"]);
        }
    }

    #[tokio::test]
    async fn a_land_record_holding_the_tip_proves_it_after_master_rewrote_the_lines() {
        let (_container, repo, _) = repo();
        git_text(&repo, &["checkout", "-b", "edit", "master"]);
        let tip = commit(&repo, "shared.txt", "one\ntwo\nTHREE\n");
        git_text(&repo, &["checkout", "master"]);
        commit(&repo, "shared.txt", "ONE\ntwo\nthree\n");
        git_text(&repo, &["merge", "--squash", "edit"]);
        git_text(&repo, &["commit", "-m", "land edit"]);
        let landed = git_text(&repo, &["rev-parse", "HEAD"]);
        commit(&repo, "shared.txt", "rewritten\n");
        // The context changed, so no patch matches; the record does.
        assert!(!proven(&repo, &tip, None).await);
        assert!(proven(&repo, &tip, Some(&landed)).await);
        // A record of some other commit proves nothing.
        let other = git_text(&repo, &["rev-parse", "HEAD"]);
        assert!(!proven(&repo, &tip, Some(&other)).await);
    }

    #[tokio::test]
    async fn a_proven_branch_is_deleted_after_its_tip_is_saved() {
        let (_container, repo, tip) = repo();
        squash_onto(&repo, "master", &tip, true);
        let Deletion::Deleted {
            tip: deleted,
            saved_ref,
        } = delete(&repo, "feat").await
        else {
            panic!("a proven branch is deleted");
        };
        assert_eq!(deleted, tip);
        assert!(saved_ref.starts_with("refs/nucleos/discarded/feat-"));
        assert_eq!(git_text(&repo, &["rev-parse", &saved_ref]), tip);
        assert_eq!(git_text(&repo, &["branch", "--list", "feat"]), "");
    }

    #[tokio::test]
    async fn protected_and_checked_out_branches_are_kept() {
        let (container, repo, tip) = repo();
        squash_onto(&repo, "master", &tip, true);
        for branch in ["master", "integration", "no-such-branch"] {
            assert!(matches!(delete(&repo, branch).await, Deletion::Kept { .. }));
        }
        let worktree = container.path().join("wt").to_string_lossy().into_owned();
        git_text(&repo, &["worktree", "add", &worktree, "feat"]);
        let Deletion::Kept { reason } = delete(&repo, "feat").await else {
            panic!("a checked out branch is kept");
        };
        assert!(reason.contains("checked out"), "{reason}");
    }

    #[tokio::test]
    async fn the_promoted_branch_is_the_release_branch_else_master_else_main() {
        let (_container, repo, _) = repo();
        git_text(&repo, &["checkout", "-b", "main"]);
        let picked = pick_promoted(None, &repo, budget()).await;
        assert_eq!(picked.as_deref(), Ok("master"));
        let picked = pick_promoted(Some("integration"), &repo, budget()).await;
        assert_eq!(picked.as_deref(), Ok("integration"));
        assert!(pick_promoted(Some("gone"), &repo, budget()).await.is_err());
        git_text(&repo, &["branch", "-D", "master"]);
        let picked = pick_promoted(None, &repo, budget()).await;
        assert_eq!(picked.as_deref(), Ok("main"));
    }
}
