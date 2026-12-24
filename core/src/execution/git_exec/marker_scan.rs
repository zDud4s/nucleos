//! Scanning what a merge brought in for committed conflict markers (ticket #908).

use super::*;

/// The files whose ADDED lines (in `git diff -U0` output) carry a whole conflict block: a line
/// starting `<<<<<<<`, later a `=======` line, later a line starting `>>>>>>>`.
///
/// Only added lines count, so a marker literal that was already there (a test fixture, a doc) does
/// not trip it, and only a complete block does, so a lone `=======` underline in prose does not.
pub(crate) fn conflict_block_files(diff: &str) -> Vec<String> {
    #[derive(Clone, Copy, PartialEq)]
    enum Seen {
        Nothing,
        Open,
        Middle,
    }
    let mut hits: Vec<String> = Vec::new();
    let mut file = String::new();
    let mut in_header = false;
    let mut seen = Seen::Nothing;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            in_header = true;
            file.clear();
            seen = Seen::Nothing;
            continue;
        }
        if in_header {
            if let Some(name) = line.strip_prefix("+++ ") {
                file = name.strip_prefix("b/").unwrap_or(name).to_owned();
            } else if line.starts_with("@@") {
                in_header = false;
            }
            continue;
        }
        let Some(added) = line.strip_prefix('+') else {
            continue;
        };
        let added = added.trim_end_matches('\r');
        seen = match seen {
            Seen::Nothing if added.starts_with("<<<<<<<") => Seen::Open,
            Seen::Open if added == "=======" => Seen::Middle,
            Seen::Middle if added.starts_with(">>>>>>>") => {
                if !file.is_empty() && !hits.contains(&file) {
                    hits.push(file.clone());
                }
                Seen::Nothing
            }
            other => other,
        };
    }
    hits
}

/// The files `to` carries a conflict block in that `from` did not: the diff is read whole (not the
/// 8 KiB tail `git diff --check` leaves in a row, which whitespace errors can fill before a marker
/// is reached), and it covers only what changed between the two, so unrelated files are never read.
pub(super) async fn markers_introduced(
    repo: &Path,
    from: &str,
    to: &str,
    deadline: std::time::Instant,
) -> Result<Vec<String>, Outcome> {
    diff_markers(repo, &[from, to], to, deadline).await
}

/// The files whose STAGED changes carry a conflict block: the guard a daemon-made commit runs
/// between `add` and `commit` (ticket #1102).
pub(super) async fn staged_markers(
    repo: &Path,
    deadline: std::time::Instant,
) -> Result<Vec<String>, Outcome> {
    diff_markers(repo, &["--cached"], "the index", deadline).await
}

async fn diff_markers(
    repo: &Path,
    range: &[&str],
    what: &str,
    deadline: std::time::Instant,
) -> Result<Vec<String>, Outcome> {
    let mut args = vec!["diff", "--no-ext-diff", "--no-color", "--no-renames", "-U0"];
    args.extend_from_slice(range);
    let diff = git(repo, &args, deadline).await?;
    if !diff.succeeded() {
        return Err(escalated(
            format!("could not read what {what} changed to look for conflict markers"),
            &diff,
        ));
    }
    Ok(conflict_block_files(&diff.stdout))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::await_holding_lock)]

    use super::super::testkit::{git_ok, init_contained_repo, space_free_tempdir};
    use super::super::tests::{WorktreeRootEnv, sha_of};
    use super::*;
    use std::ffi::OsStr;
    use std::path::PathBuf;

    fn g(repo: &Path, args: &[&str]) {
        let words: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
        assert!(git_ok(repo, &words), "git {args:?} failed");
    }

    fn commit_file(repo: &Path, name: &str, content: &str) {
        std::fs::write(repo.join(name), content).expect("write");
        g(repo, &["add", "-A"]);
        g(repo, &["commit", "-m", name]);
    }

    /// `master` and `feat/x` each with a file of their own (no conflict), left on `master`.
    fn diverged(prefix: &str) -> (tempfile::TempDir, PathBuf) {
        let (container, repo) = init_contained_repo(prefix);
        g(&repo, &["branch", "-M", "master"]);
        g(&repo, &["checkout", "-b", "feat/x"]);
        commit_file(&repo, "theirs.txt", "theirs\n");
        g(&repo, &["checkout", "master"]);
        commit_file(&repo, "ours.txt", "ours\n");
        (container, repo)
    }

    const BLOCK: &str = "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> feat/x\n";

    fn budget() -> std::time::Instant {
        std::time::Instant::now() + Duration::from_secs(1800)
    }

    async fn queue_merge(repo: &Path, from_resolution: bool) -> Outcome {
        use crate::execution::vcs::VcsExecutor;
        GitExecutor::default()
            .execute(&crate::execution::vcs::ClaimedRequest {
                id: 1,
                op: crate::execution::vcs::Op::Merge {
                    source: "feat/x".into(),
                    target: "master".into(),
                },
                project_id: "alpha".to_owned(),
                project_root: repo.to_string_lossy().into_owned(),
                from_resolution,
                run_id: None,
                approved_map_blob: None,
                integration_branch: None,
            })
            .await
    }

    #[test]
    fn a_whole_block_in_added_lines_is_found_and_other_text_is_not() {
        let diff = format!(
            "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -0,0 +1,5 @@\n{}",
            BLOCK.lines().map(|l| format!("+{l}\n")).collect::<String>()
        );
        assert_eq!(conflict_block_files(&diff), vec!["f.txt".to_owned()]);
        let lone = "diff --git a/g b/g\n--- a/g\n+++ b/g\n@@ -0,0 +1,2 @@\n+Title\n+=======\n";
        assert!(conflict_block_files(lone).is_empty());
        let context = "diff --git a/g b/g\n--- a/g\n+++ b/g\n@@ -1,0 +1,1 @@\n <<<<<<< x\n-=======\n->>>>>>> y\n";
        assert!(conflict_block_files(context).is_empty());
    }

    /// More than 8 KiB of whitespace errors AFTER the marker push it out of `output_tail`.
    #[tokio::test]
    async fn a_resolution_whose_check_output_overflows_the_tail_is_still_refused() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = diverged("nucleos-gitexec-overflow-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        g(&repo, &["checkout", "feat/x"]);
        g(&repo, &["merge", "--no-ff", "--no-commit", "master"]);
        let noise = "x   \n".repeat(600);
        std::fs::write(repo.join("ws.txt"), format!("{BLOCK}{noise}")).expect("write");
        g(&repo, &["add", "-A"]);
        g(&repo, &["commit", "--no-edit"]);
        g(&repo, &["checkout", "master"]);

        // The old check, run by hand, really is blind here: that is what makes this the regression.
        let check = git(&repo, &["diff", "--check", "feat/x^1", "feat/x"], budget())
            .await
            .expect("git runs");
        assert!(
            conflict_marker_lines(&check.output_tail).is_empty(),
            "the fixture must push the marker out of the tail"
        );

        match super::super::resolution::verify_resolution(&repo, "feat/x", budget()).await {
            Err(Outcome::Escalated { reason, .. }) => assert!(reason.contains("conflict markers")),
            other => panic!("a marker behind >8 KiB of whitespace must be refused: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_queued_merge_that_brings_in_a_marker_is_refused_and_publishes_nothing() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = diverged("nucleos-gitexec-ordinary-marker-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        g(&repo, &["checkout", "feat/x"]);
        commit_file(&repo, "oops.txt", BLOCK);
        g(&repo, &["checkout", "master"]);
        let before = sha_of(&repo, "master");

        match queue_merge(&repo, false).await {
            Outcome::Escalated { reason, .. } => {
                assert!(reason.contains("conflict markers"), "{reason}");
                assert!(reason.contains("oops.txt"), "{reason}");
            }
            other => panic!("a merge carrying markers must be escalated, got {other:?}"),
        }
        assert_eq!(sha_of(&repo, "master"), before);
    }

    #[tokio::test]
    async fn staged_column_zero_markers_are_found_and_indented_ones_are_not() {
        let (_container, repo) = diverged("nucleos-gitexec-staged-marker-");
        std::fs::write(repo.join("bad.txt"), BLOCK).expect("write");
        let indented: String = BLOCK.lines().map(|l| format!("    {l}\n")).collect();
        std::fs::write(repo.join("ok.rs"), indented).expect("write");
        g(&repo, &["add", "-A"]);
        let hits = staged_markers(&repo, budget()).await.expect("reads");
        assert_eq!(hits, vec!["bad.txt".to_owned()]);
    }

    #[tokio::test]
    async fn a_clean_queued_merge_still_lands() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = diverged("nucleos-gitexec-clean-marker-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let before = sha_of(&repo, "master");

        let outcome = queue_merge(&repo, false).await;
        assert!(matches!(outcome, Outcome::Succeeded { .. }), "{outcome:?}");
        assert_ne!(sha_of(&repo, "master"), before);
    }
}
