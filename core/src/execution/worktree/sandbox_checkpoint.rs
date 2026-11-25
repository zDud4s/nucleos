//! The checkpoint run inside the sandbox (phase 2d), split out of `worktree.rs`.

use super::head_sha;
use std::io;
use std::path::Path;

/// [`checkpoint_with_message`] run inside the sandbox (D11): every git step goes through
/// `sandbox::spawn`, and the paths `rules` forbids (`ai/`, `.claude/`, `AGENTS.md`) are kept out of
/// `status` and `add` by exclusion pathspecs, so they never reach a commit. They stay on disk,
/// untracked. Not wired into the live run path until the sandbox has a backend (Phase 3b): there
/// `checkpoint_with_message` keeps running as before.
pub async fn checkpoint_in_sandbox(
    worktree_path: &Path,
    message: &str,
    rules: &crate::sandbox::bundle::CommitRules,
    profile: &crate::sandbox::Profile,
) -> io::Result<String> {
    use crate::sandbox::repo::git_output;

    if !super::is_worktree_root(worktree_path).await {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing to checkpoint a path that is not a worktree root: {}",
                worktree_path.display()
            ),
        ));
    }
    let excludes = rules.exclude_pathspecs();
    let with_specs = |head: &[&str]| -> Vec<String> {
        let mut argv: Vec<String> = head.iter().map(|a| (*a).to_owned()).collect();
        argv.push("--".to_owned());
        argv.push(".".to_owned());
        argv.extend(excludes.iter().cloned());
        argv
    };
    let run = |argv: Vec<String>| async move {
        let args: Vec<&str> = argv.iter().map(String::as_str).collect();
        git_output(worktree_path, worktree_path, &args, profile).await
    };

    let status = run(with_specs(&[
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
    ]))
    .await?;
    if !status.is_empty() {
        run(with_specs(&["add", "-A"])).await?;
        super::checkpoint_guard::refuse_implausible_deletions(worktree_path).await?;
        run(vec![
            "-c".to_owned(),
            "user.name=nucleos".to_owned(),
            "-c".to_owned(),
            "user.email=nucleos@localhost".to_owned(),
            "commit".to_owned(),
            "--no-verify".to_owned(),
            "-m".to_owned(),
            message.to_owned(),
        ])
        .await?;
    }
    head_sha(worktree_path).await
}
