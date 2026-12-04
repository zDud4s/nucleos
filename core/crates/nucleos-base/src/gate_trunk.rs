//! Whether a gate script is the trunk's own, for the tamper checks of `gate` and the sandbox.

use std::path::Path;

/// Whether `bytes` is the script `rel` as the trunk has it, or had it where this branch forked.
///
/// The project root's working copy alone is the wrong yardstick: it is whatever the main checkout is
/// parked on, so a branch that merely lags behind a changed script (or runs ahead of the checkout)
/// would be refused though it never touched the file. A branch that edited the script matches none
/// of the trunk's tip, the fork point and the root's copy. Any git failure answers `false`, which
/// keeps the strict refusal.
///
/// A merge being measured (HEAD is a merge commit, or a merge is in progress) also accepts the script
/// as any of its parents have it: merging master into a branch with its own script leaves that script
/// untouched, while a merge that rewrote it matches no parent and stays refused.
pub fn script_matches_trunk(project_root: &Path, worktree: &Path, rel: &str, bytes: &[u8]) -> bool {
    matching_reference(project_root, worktree, rel, bytes).is_some()
}

/// The integration targets a worktree may have forked from: `master`, `main`, and the branch the
/// project root is parked on (a tree whose parent is not trunk forks from that branch).
fn targets(project_root: &Path) -> Vec<String> {
    let mut targets: Vec<String> = ["master", "main"].map(String::from).to_vec();
    if let Some(head) = git_stdout(project_root, &["symbolic-ref", "--short", "-q", "HEAD"]) {
        let head = String::from_utf8_lossy(&head).trim().to_owned();
        if !head.is_empty() && !targets.contains(&head) {
            targets.push(head);
        }
    }
    targets
}

/// The merge-base of the worktree's HEAD with `target`, when git can name one.
fn fork_point(worktree: &Path, target: &str) -> Option<String> {
    let base = git_stdout(worktree, &["merge-base", "HEAD", target])?;
    let base = String::from_utf8_lossy(&base).trim().to_owned();
    (!base.is_empty()).then_some(base)
}

/// The reference whose copy of `rel` equals `bytes` (a target's tip, its merge-base with the
/// worktree, or a merge parent), or `None` when no reference the worktree could have started from
/// carries it.
pub fn matching_reference(
    project_root: &Path,
    worktree: &Path,
    rel: &str,
    bytes: &[u8],
) -> Option<String> {
    let spec = |rev: &str| format!("{rev}:{}", rel.replace('\\', "/"));
    for trunk in targets(project_root) {
        if git_stdout(project_root, &["show", &spec(&trunk)]).is_some_and(|tip| tip == bytes) {
            return Some(format!("{trunk} tip"));
        }
        if let Some(base) = fork_point(worktree, &trunk)
            && git_stdout(worktree, &["show", &spec(&base)]).is_some_and(|forked| forked == bytes)
        {
            return Some(format!("{trunk} merge-base {base}"));
        }
    }
    merge_parents(worktree)
        .into_iter()
        .find(|rev| git_stdout(worktree, &["show", &spec(rev)]).is_some_and(|p| p == bytes))
        .map(|rev| format!("merge parent {rev}"))
}

/// What a refusal compared the worktree's script against, for the error text: the project root's
/// copy and each target's merge-base with the worktree, or a note that git named none.
pub fn compared_references(project_root: &Path, worktree: &Path) -> String {
    let parts: Vec<String> = targets(project_root)
        .into_iter()
        .filter_map(|t| fork_point(worktree, &t).map(|base| format!("{t} merge-base {base}")))
        .collect();
    if parts.is_empty() {
        "the project root's copy (no merge-base found)".to_owned()
    } else {
        format!("the project root's copy, {}", parts.join(", "))
    }
}

/// The parents of the merge being measured: HEAD^1 and HEAD^2 of a merge commit, HEAD and MERGE_HEAD
/// of a merge in progress; empty for an ordinary commit, whose parent is the branch's own history.
fn merge_parents(worktree: &Path) -> Vec<String> {
    let exists =
        |rev: &str| git_stdout(worktree, &["rev-parse", "--verify", "--quiet", rev]).is_some();
    let mut parents = Vec::new();
    if exists("HEAD^2") {
        parents.extend(["HEAD^1", "HEAD^2"].map(String::from));
    }
    if exists("MERGE_HEAD") {
        parents.extend(["HEAD", "MERGE_HEAD"].map(String::from));
    }
    parents
}

/// Stdout of a local, read-only `git -C dir args`; `None` when it fails to start or exits non-zero.
fn git_stdout(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::tampered_command_scripts;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            // Without this a Windows autocrlf checkout writes `v1\r\n` beside the `v1\n` blob.
            .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    }

    fn commit_script(dir: &Path, body: &str, message: &str) {
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(dir.join("scripts/g.sh"), body).unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-m", message]);
    }

    /// A root on `master` holding `v2` committed over `v1`, plus a worktree branched at `v1`.
    fn lagging() -> (tempfile::TempDir, tempfile::TempDir) {
        let root = tempfile::tempdir().expect("root");
        git(root.path(), &["init", "-b", "master"]);
        commit_script(root.path(), "v1\n", "v1");
        let wt = tempfile::tempdir().expect("worktree");
        let wt_path = wt.path().join("wt");
        git(
            root.path(),
            &["worktree", "add", "-b", "feat", wt_path.to_str().unwrap()],
        );
        commit_script(root.path(), "v2\n", "v2");
        (root, wt)
    }

    const CMD: &str = "sh scripts/g.sh";

    #[test]
    fn a_branch_lagging_behind_master_is_accepted() {
        let (root, wt) = lagging();
        let wt = wt.path().join("wt");
        // The root's copy is v2, the branch still has the v1 it forked from.
        assert_eq!(tampered_command_scripts(root.path(), &wt, [CMD]), None);
    }

    #[test]
    fn a_script_matching_masters_tip_but_not_the_roots_copy_is_accepted() {
        let (root, wt) = lagging();
        let wt = wt.path().join("wt");
        // Root parked on another branch with a different script; the branch carries master's tip.
        git(root.path(), &["checkout", "-b", "other"]);
        std::fs::write(root.path().join("scripts/g.sh"), "other\n").unwrap();
        std::fs::write(wt.join("scripts/g.sh"), "v2\n").unwrap();
        assert!(script_matches_trunk(
            root.path(),
            &wt,
            "scripts/g.sh",
            b"v2\n"
        ));
        assert_eq!(tampered_command_scripts(root.path(), &wt, [CMD]), None);
    }

    #[test]
    fn a_branch_edited_script_is_refused() {
        let (root, wt) = lagging();
        let wt = wt.path().join("wt");
        commit_script(&wt, "exit 0\n", "rig the gate");
        let reason = tampered_command_scripts(root.path(), &wt, [CMD]).expect("refused");
        assert!(
            reason.contains("differs from the project root's copy")
                && reason.contains("scripts/g.sh")
                && reason.contains("merge-base"),
            "{reason}"
        );
    }

    #[test]
    fn a_branch_forked_from_a_non_trunk_parent_is_accepted() {
        let (root, wt) = lagging();
        let wt = wt.path().join("wt");
        // The root is parked on a parent branch whose script moved after the fork.
        git(root.path(), &["checkout", "-b", "parent"]);
        commit_script(root.path(), "v3\n", "v3");
        assert_eq!(tampered_command_scripts(root.path(), &wt, [CMD]), None);
    }

    /// `lagging()` plus a branch commit carrying its own script `feat`, ready to merge master into.
    fn branch_with_own_script() -> (tempfile::TempDir, tempfile::TempDir) {
        let (root, wt) = lagging();
        commit_script(&wt.path().join("wt"), "feat\n", "own script");
        (root, wt)
    }

    #[test]
    fn a_merge_commit_carrying_a_parents_script_is_accepted() {
        let (root, wt) = branch_with_own_script();
        let wt = wt.path().join("wt");
        git(
            &wt,
            &["merge", "-s", "ours", "master", "-m", "merge master"],
        );
        assert_eq!(tampered_command_scripts(root.path(), &wt, [CMD]), None);
    }

    #[test]
    fn a_merge_commit_that_rewrote_the_script_is_refused() {
        let (root, wt) = branch_with_own_script();
        let wt = wt.path().join("wt");
        git(&wt, &["merge", "-s", "ours", "--no-commit", "master"]);
        std::fs::write(wt.join("scripts/g.sh"), "exit 0\n").unwrap();
        git(&wt, &["add", "."]);
        git(&wt, &["commit", "-m", "merge master"]);
        let reason = tampered_command_scripts(root.path(), &wt, [CMD]).expect("refused");
        assert!(reason.contains("scripts/g.sh"), "{reason}");
    }

    #[test]
    fn a_git_failure_is_not_trusted() {
        let root = tempfile::tempdir().unwrap();
        assert!(!script_matches_trunk(
            root.path(),
            root.path(),
            "x.sh",
            b"x"
        ));
    }
}
