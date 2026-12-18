//! The git side of the real push environment: small wrappers around the `git` binary.
//! Nothing here forces anything: the only publishing call is a plain `push origin <sha>:master`.

use super::env::PushResult;
use std::path::Path;
use std::process::Command;

/// Env marker the push-permission hook expects on the push command (documented name).
pub const PUSH_CMD_ENV: &str = "NUCLEOS_PUSH_CMD";

/// Runs `git -C <dir> <args>` and returns trimmed stdout, or the trimmed stderr as the error.
pub fn run(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|error| format!("git {}: {error}", args.join(" ")))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        Err(format!(
            "git {}: {}{}",
            args.join(" "),
            stderr.trim(),
            stdout.trim()
        ))
    }
}

/// The main checkout's root (shared by every worktree), from the common git dir.
pub fn repo_root(dir: &Path) -> Result<std::path::PathBuf, String> {
    let common = run(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let common = std::path::PathBuf::from(common);
    common
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "cannot find the repository root".to_owned())
}

pub fn rev_parse(dir: &Path, reference: &str) -> Result<String, String> {
    run(
        dir,
        &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
    )
}

pub fn is_ancestor(dir: &Path, ancestor: &str, descendant: &str) -> Result<bool, String> {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .status()
        .map_err(|error| error.to_string())?;
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        other => Err(format!("git merge-base failed with {other:?}")),
    }
}

/// A worktree on branch `branch` at `sha`. A branch left by an earlier attempt is reused when it
/// already points at `sha`.
pub fn add_worktree(root: &Path, path: &Path, branch: &str, sha: &str) -> Result<(), String> {
    let target = path.to_string_lossy().into_owned();
    if run(root, &["worktree", "add", "-b", branch, &target, sha]).is_ok() {
        return Ok(());
    }
    if rev_parse(root, branch).as_deref() == Ok(sha) {
        return run(root, &["worktree", "add", &target, branch]).map(|_| ());
    }
    Err(format!(
        "cannot create worktree {target} on {branch} at {sha}"
    ))
}

/// `git push origin <sha>:master`, exactly the shape the hook allows: no flags, no `+`.
pub fn push(root: &Path, sha: &str) -> PushResult {
    let refspec = format!("{sha}:master");
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["push", "origin", &refspec])
        .env(PUSH_CMD_ENV, "1")
        .env("NUCLEOS_PUSH_ALLOW", &refspec)
        .output();
    match output {
        Err(error) => PushResult::Failed(error.to_string()),
        Ok(out) if out.status.success() => PushResult::Pushed,
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            if rejected_as_stale(&stderr) {
                PushResult::NotFastForward
            } else {
                PushResult::Failed(stderr.trim().to_owned())
            }
        }
    }
}

/// Whether git's stderr says origin moved (non-fast-forward) rather than something else broke.
pub fn rejected_as_stale(stderr: &str) -> bool {
    let lower = stderr.to_lowercase();
    lower.contains("non-fast-forward")
        || lower.contains("fetch first")
        || lower.contains("[rejected]")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_push_is_told_apart_from_other_failures() {
        assert!(rejected_as_stale(
            " ! [rejected] abc -> master (fetch first)"
        ));
        assert!(rejected_as_stale("error: failed (non-fast-forward)"));
        assert!(!rejected_as_stale("fatal: could not resolve host"));
    }
}
