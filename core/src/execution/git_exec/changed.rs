//! Which files a commit or a branch changed. Read-only; used by the task-claims code:
//! the postgate's `hint_paths` and the land gate's changed-file set.

use super::resolution::{git_read, worktree_holding};

/// Splits git's `-z` output into its non-empty entries.
fn nul_paths(stdout: &str) -> Vec<String> {
    stdout
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The files `sha` changed against its first parent. On the target branch a merge commit's first
/// parent is the target before the merge, so this is what the merge brought in.
pub async fn changed_by_commit(
    project_root: &std::path::Path,
    sha: &str,
    deadline: std::time::Instant,
) -> Result<Vec<String>, String> {
    let parent = format!("{sha}^1");
    let listed = git_read(
        project_root,
        &[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            &parent,
            sha,
            "--",
        ],
        deadline,
    )
    .await?;
    if !listed.succeeded() {
        return Err(format!(
            "could not list what {sha} changed: {}",
            listed.output_tail
        ));
    }
    Ok(nul_paths(&listed.stdout))
}

/// The files `source` changed since it parted from `target` (`git diff target...source`: against
/// the merge base, not against `target`'s tip, so work that landed on `target` meanwhile is not
/// counted as the branch's own).
pub async fn changed_since_merge_base(
    project_root: &std::path::Path,
    target: &str,
    source: &str,
    deadline: std::time::Instant,
) -> Result<Vec<String>, String> {
    let range = format!("{target}...{source}");
    let listed = git_read(
        project_root,
        &["diff", "--name-only", "-z", "--no-renames", &range, "--"],
        deadline,
    )
    .await?;
    if !listed.succeeded() {
        return Err(format!(
            "could not list what {source} changed since {target}: {}",
            listed.output_tail
        ));
    }
    Ok(nul_paths(&listed.stdout))
}

/// The files that differ between two commits (`git diff from to`), for a caller that measures what a
/// moved target brought in: the merge queue asks it for the files master changed since a branch
/// was gated against `from`.
pub async fn changed_between(
    project_root: &std::path::Path,
    from: &str,
    to: &str,
    deadline: std::time::Instant,
) -> Result<Vec<String>, String> {
    let listed = git_read(
        project_root,
        &["diff", "--name-only", "-z", "--no-renames", from, to, "--"],
        deadline,
    )
    .await?;
    if !listed.succeeded() {
        return Err(format!(
            "could not list what changed between {from} and {to}: {}",
            listed.output_tail
        ));
    }
    Ok(nul_paths(&listed.stdout))
}

/// The entry names directly under `dir` at `rev` (`git ls-tree --name-only <rev>:<dir>`). An error
/// when `rev` or `dir` does not exist there: the caller decides whether that is fatal.
pub async fn list_dir_names(
    project_root: &std::path::Path,
    rev: &str,
    dir: &str,
    deadline: std::time::Instant,
) -> Result<Vec<String>, String> {
    let spec = format!("{rev}:{dir}");
    let listed = git_read(project_root, &["ls-tree", "--name-only", &spec], deadline).await?;
    if !listed.succeeded() {
        return Err(format!(
            "could not list {dir} at {rev}: {}",
            listed.output_tail
        ));
    }
    Ok(listed
        .stdout
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Whether `path` (a file or a directory, taken literally) is in the tree of `branch`. An error when
/// git cannot read the branch, so "absent" is only ever git's own answer.
pub async fn path_on_branch(
    project_root: &std::path::Path,
    branch: &str,
    path: &str,
    deadline: std::time::Instant,
) -> Result<bool, String> {
    let rev = format!("refs/heads/{branch}");
    let listed = git_read(
        project_root,
        &[
            "--literal-pathspecs",
            "ls-tree",
            "--name-only",
            &rev,
            "--",
            path,
        ],
        deadline,
    )
    .await?;
    if !listed.succeeded() {
        return Err(format!(
            "could not look for {path} on {branch}: {}",
            listed.output_tail
        ));
    }
    Ok(!listed.stdout.trim().is_empty())
}

/// Whether any commit of `branch` ever touched `path` (taken literally): what tells a deleted file
/// from one the branch never had.
pub async fn path_in_branch_history(
    project_root: &std::path::Path,
    branch: &str,
    path: &str,
    deadline: std::time::Instant,
) -> Result<bool, String> {
    let rev = format!("refs/heads/{branch}");
    let log = git_read(
        project_root,
        &[
            "--literal-pathspecs",
            "log",
            "-1",
            "--format=%H",
            &rev,
            "--",
            path,
        ],
        deadline,
    )
    .await?;
    if !log.succeeded() {
        return Err(format!(
            "could not read the history of {path} on {branch}: {}",
            log.output_tail
        ));
    }
    Ok(!log.stdout.trim().is_empty())
}

/// The worktree that has `branch` checked out, if any (the main checkout counts).
pub async fn worktree_of_branch(
    project_root: &std::path::Path,
    branch: &str,
    deadline: std::time::Instant,
) -> Result<Option<std::path::PathBuf>, String> {
    worktree_holding(project_root, branch, deadline)
        .await
        .map_err(|outcome| format!("could not list the worktrees: {outcome:?}"))
}

/// What a commit brought in against its first parent: the `git diff --stat` text and the subjects
/// of the commits in `sha^1..sha`.
pub struct CommitSummary {
    pub stat: String,
    pub subjects: Vec<String>,
}

/// The diff stat and commit subjects of `sha` against its first parent; an error when either git
/// read fails.
pub async fn commit_summary(
    project_root: &std::path::Path,
    sha: &str,
    deadline: std::time::Instant,
) -> Result<CommitSummary, String> {
    // `sha` goes before `--`, so anything but a hex object name could pass for an option.
    if !(7..=64).contains(&sha.len()) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("not a commit sha: {sha:?}"));
    }
    let parent = format!("{sha}^1");
    let stat = git_read(
        project_root,
        &["diff", "--stat", &parent, sha, "--"],
        deadline,
    )
    .await?;
    if !stat.succeeded() {
        return Err(format!(
            "could not summarise what {sha} changed: {}",
            stat.output_tail
        ));
    }
    let range = format!("{parent}..{sha}");
    let log = git_read(
        project_root,
        &["log", "--format=%s", &range, "--"],
        deadline,
    )
    .await?;
    if !log.succeeded() {
        return Err(format!(
            "could not list the commits of {sha}: {}",
            log.output_tail
        ));
    }
    Ok(CommitSummary {
        stat: stat.stdout.trim_end().to_owned(),
        subjects: log
            .stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn deadline() -> std::time::Instant {
        std::time::Instant::now() + crate::execution::git_exec::OPERATION_TIMEOUT
    }

    /// `master` (one commit `m.txt` past the fork) and `feat` (one commit `a.txt` past the fork).
    fn forked() -> (tempfile::TempDir, std::path::PathBuf) {
        let container = crate::execution::git_exec::testkit::space_free_tempdir("nucleos-changed-");
        let repo = container.path().join("repo");
        crate::execution::git_exec::testkit::initialize_repo(&repo);
        git(&repo, &["branch", "-M", "master"]);
        git(&repo, &["checkout", "-q", "-b", "feat"]);
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "a"]);
        git(&repo, &["checkout", "-q", "master"]);
        std::fs::write(repo.join("m.txt"), "m\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "m"]);
        (container, repo)
    }

    #[tokio::test]
    async fn the_merge_base_diff_counts_only_what_the_branch_added() {
        let (_container, repo) = forked();
        let files = changed_since_merge_base(&repo, "master", "feat", deadline())
            .await
            .unwrap();
        assert_eq!(
            files,
            vec!["a.txt".to_owned()],
            "m.txt is master's, not feat's"
        );
    }

    #[tokio::test]
    async fn a_commit_lists_the_files_it_changed_against_its_first_parent() {
        let (_container, repo) = forked();
        let tip = git(&repo, &["rev-parse", "feat"]);
        let files = changed_by_commit(&repo, &tip, deadline()).await.unwrap();
        assert_eq!(files, vec!["a.txt".to_owned()]);
        assert!(
            changed_by_commit(
                &repo,
                "0000000000000000000000000000000000000000",
                deadline()
            )
            .await
            .is_err(),
            "an unknown sha is an error, never an empty list"
        );
    }

    #[tokio::test]
    async fn commit_summary_lists_stat_and_subjects_of_a_merge() {
        let (_container, repo) = forked();
        git(
            &repo,
            &["merge", "--no-ff", "-q", "-m", "merge feat", "feat"],
        );
        let merge = git(&repo, &["rev-parse", "HEAD"]);

        let summary = commit_summary(&repo, &merge, deadline()).await.unwrap();

        assert!(summary.stat.contains("a.txt"), "stat: {}", summary.stat);
        assert!(
            !summary.stat.contains("m.txt"),
            "m.txt was master's before the merge: {}",
            summary.stat
        );
        assert!(
            summary.subjects.contains(&"merge feat".to_owned()),
            "subjects: {:?}",
            summary.subjects
        );
        assert!(
            summary.subjects.contains(&"a".to_owned()),
            "subjects: {:?}",
            summary.subjects
        );
        assert!(
            !summary.subjects.contains(&"m".to_owned()),
            "subjects: {:?}",
            summary.subjects
        );
    }

    #[tokio::test]
    async fn commit_summary_rejects_a_sha_that_is_not_hex() {
        let (_container, repo) = forked();
        let too_long = "a".repeat(65);
        for bad in [
            "--output=x",
            "HEAD",
            "abc123",
            "zzzzzzzz",
            "",
            too_long.as_str(),
        ] {
            let error = commit_summary(&repo, bad, deadline()).await;
            assert!(
                matches!(&error, Err(message) if message.starts_with("not a commit sha")),
                "{bad:?} must be refused before git runs: {:?}",
                error.as_ref().err()
            );
        }
    }

    #[tokio::test]
    async fn commit_summary_of_an_unknown_sha_is_an_error() {
        let (_container, repo) = forked();
        let error = commit_summary(
            &repo,
            "0000000000000000000000000000000000000000",
            deadline(),
        )
        .await;
        assert!(
            matches!(&error, Err(message) if message != "todo"),
            "an unknown sha is an error from git, never an empty summary"
        );
    }

    #[tokio::test]
    async fn the_worktree_of_a_branch_is_the_checkout_that_holds_it() {
        let (_container, repo) = forked();
        let held = worktree_of_branch(&repo, "master", deadline())
            .await
            .unwrap();
        assert!(held.is_some(), "the main checkout holds master");
        assert_eq!(
            worktree_of_branch(&repo, "feat", deadline()).await.unwrap(),
            None
        );
    }
}
