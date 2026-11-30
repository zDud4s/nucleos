//! The resolution gate measures what the merge changed, not the whole project.
//!
//! A conflict resolution is a merge commit. Its gate used to be the project's full `gate_command`
//! (run #24158 `core: test` took 936s, #24184 `shell: test` 785s) even when the merge touched a few
//! files. `scripts/gate-diff.sh` already runs only the targets (and `core` crates) a diff reaches; the
//! diff it reads is the working tree against `git merge-base HEAD $NUCLEOS_GATE_BASE`. Pointing that
//! base at the merge-base of the merge's two parents makes the diff exactly what the two sides
//! brought, so only the units those files reach are verified.
//!
//! Fail toward the full gate: anything that is not a two-parent merge, a gate command that names
//! neither `gate-diff.sh` nor `gates.sh`, or a tree without the diff script, keeps the command as it
//! was. A parent's own checkout (`inherited`) is not a merge, so a red is always compared against
//! the parents' FULL gate, never a scoped one.

use std::path::Path;

/// Environment variable `gate-diff.sh` reads its base from.
const BASE_VAR: &str = "NUCLEOS_GATE_BASE";
const DIFF_SCRIPT: &str = "scripts/gate-diff.sh";
const GATES_SCRIPT: &str = "scripts/gates.sh";

/// `command` scoped to the diff against `base`: an `NUCLEOS_GATE_BASE=<base>` assignment in front,
/// and `scripts/gates.sh` wrapped by `scripts/gate-diff.sh` when the command runs it directly.
/// `None` when the command can not be scoped (no gate script in it, already pinned to a base, or a
/// `base` that is not a plain sha).
pub(super) fn scoped_command(command: &str, base: &str) -> Option<String> {
    if base.is_empty() || !base.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    if command.contains(BASE_VAR) {
        return None;
    }
    let body = if command.contains("gate-diff.sh") {
        command.to_owned()
    } else if command.contains(GATES_SCRIPT) {
        command.replacen(GATES_SCRIPT, &format!("{DIFF_SCRIPT} {GATES_SCRIPT}"), 1)
    } else {
        return None;
    };
    Some(format!("{BASE_VAR}={base} {body}"))
}

/// The merge-base of the two parents of the worktree's HEAD; `None` unless HEAD is a two-parent
/// merge whose parents share an ancestor.
pub(super) async fn merge_base_of_parents(worktree: &Path) -> Option<String> {
    // A third parent (octopus) is not a resolution: `HEAD^3` resolving means the full gate.
    if git_out(worktree, &["rev-parse", "--verify", "-q", "HEAD^3"])
        .await
        .is_some()
    {
        return None;
    }
    // `HEAD^2` does not resolve on a non-merge, so the merge-base call fails and nothing is scoped.
    git_out(worktree, &["merge-base", "HEAD^1", "HEAD^2"]).await
}

/// Trimmed stdout of a git call in `dir`; `None` when it fails or prints nothing.
async fn git_out(dir: &Path, args: &[&str]) -> Option<String> {
    let mut command = crate::execution::worktree::git();
    command
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        command.env_remove(var);
    }
    let output = command.output().await.ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// The gate command for the resolution in `worktree`: scoped to the merge's diff when it can be,
/// `command` otherwise. The diff script must exist in the worktree AND the project root, because the
/// gate refuses a script that differs from the root's.
pub(super) async fn command_for(worktree: &Path, project_root: &Path, command: &str) -> String {
    if !worktree.join(DIFF_SCRIPT).is_file() || !project_root.join(DIFF_SCRIPT).is_file() {
        return command.to_owned();
    }
    let Some(base) = merge_base_of_parents(worktree).await else {
        return command.to_owned();
    };
    scoped_command(command, &base).unwrap_or_else(|| command.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn a_plain_gates_command_is_wrapped_by_the_diff_script_and_pinned_to_the_base() {
        assert_eq!(
            scoped_command("bash scripts/gates.sh", SHA).as_deref(),
            Some(
                format!("NUCLEOS_GATE_BASE={SHA} bash scripts/gate-diff.sh scripts/gates.sh")
                    .as_str()
            )
        );
    }

    #[test]
    fn a_composed_diff_command_only_gets_the_base() {
        let command = "bash scripts/gate-diff.sh --only core,hooks scripts/gates.sh";
        assert_eq!(
            scoped_command(command, SHA).as_deref(),
            Some(format!("NUCLEOS_GATE_BASE={SHA} {command}").as_str())
        );
    }

    #[test]
    fn what_cannot_be_scoped_keeps_the_full_gate() {
        assert_eq!(scoped_command("cargo test", SHA), None);
        assert_eq!(
            scoped_command("bash scripts/gates.sh", "master; rm x"),
            None
        );
        assert_eq!(scoped_command("bash scripts/gates.sh", ""), None);
        assert_eq!(
            scoped_command("NUCLEOS_GATE_BASE=abc bash scripts/gate-diff.sh", SHA),
            None
        );
    }

    async fn git(dir: &Path, args: &[&str]) {
        let mut full = vec![
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ];
        full.extend_from_slice(args);
        let mut command = crate::execution::worktree::git();
        let status = command
            .arg("-C")
            .arg(dir)
            .args(&full)
            .status()
            .await
            .expect("run git");
        assert!(status.success(), "git {args:?}");
    }

    #[tokio::test]
    async fn the_base_is_the_merge_base_of_the_two_parents_and_only_for_a_merge() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path();
        git(path, &["init", "-q", "-b", "main"]).await;
        std::fs::write(path.join("a.txt"), "a").unwrap();
        git(path, &["add", "."]).await;
        git(path, &["commit", "-q", "-m", "base"]).await;
        let root = rev(path, "HEAD").await;
        assert_eq!(merge_base_of_parents(path).await, None, "not a merge");

        git(path, &["checkout", "-q", "-b", "side"]).await;
        std::fs::write(path.join("b.txt"), "b").unwrap();
        git(path, &["add", "."]).await;
        git(path, &["commit", "-q", "-m", "side"]).await;
        git(path, &["checkout", "-q", "main"]).await;
        std::fs::write(path.join("c.txt"), "c").unwrap();
        git(path, &["add", "."]).await;
        git(path, &["commit", "-q", "-m", "main"]).await;
        git(path, &["merge", "-q", "--no-ff", "-m", "merge", "side"]).await;

        assert_eq!(merge_base_of_parents(path).await, Some(root));
    }

    async fn rev(dir: &Path, name: &str) -> String {
        git_out(dir, &["rev-parse", name]).await.expect("rev-parse")
    }
}
