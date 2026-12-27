//! The look a checkpoint takes at its own index between `add -A` and `commit`.
//!
//! `add -A` only records what git believes the tree is; when that belief is wrong (a restart left
//! every tracked file out of the index although it is still on disk), the commit deletes the repo.
//! So the staged deletions are measured before the commit, and a path staged as deleted yet still a
//! regular file on disk, or a deletion of at least half of `HEAD` past [`MASS_DELETION_FLOOR`]
//! files, is refused: everything is unstaged with `reset -q` and an error returned.

use super::git;
use std::io;
use std::path::Path;

/// Below this many staged deletions the half-of-the-tree rule does not apply: a small repository
/// whose item really does replace most of its few files must still be able to commit.
const MASS_DELETION_FLOOR: usize = 50;

/// `Ok(())` when the staged deletions look like work, or an error naming the counts after the index
/// was reset. A failure to measure is refused too: the guard exists for a moment git cannot be
/// trusted, and a commit nobody measured is the one it would let through.
pub(super) async fn refuse_implausible_deletions(worktree_path: &Path) -> io::Result<()> {
    let measured = async {
        let tracked = git_paths(
            worktree_path,
            &["ls-tree", "-r", "-z", "--name-only", "HEAD"],
        )
        .await?
        .len();
        let deleted = git_paths(
            worktree_path,
            &["diff", "--cached", "--name-only", "-z", "--diff-filter=D"],
        )
        .await?;
        let diff = git()
            .arg("-C")
            .arg(worktree_path)
            .args([
                "diff",
                "--cached",
                "--no-ext-diff",
                "--no-color",
                "--no-renames",
                "-U0",
            ])
            .output()
            .await?;
        if !diff.status.success() {
            return Err(io::Error::other("git diff --cached failed"));
        }
        let marked = crate::execution::git_exec::conflict_block_files(&String::from_utf8_lossy(
            &diff.stdout,
        ));
        Ok::<_, io::Error>((tracked, deleted, marked))
    }
    .await;
    let refusal = match measured {
        Ok((tracked, deleted, marked)) => {
            refusal(worktree_path, tracked, &deleted).or_else(|| markers_refusal(&marked))
        }
        Err(error) => Some(format!(
            "refusing to checkpoint: the staged deletions could not be measured: {error}"
        )),
    };
    let Some(reason) = refusal else {
        return Ok(());
    };
    unstage_and_refuse(worktree_path, reason).await
}

/// `Ok(())` when no unmerged path still holds a conflict marker in the working tree, or an error
/// naming those that do, with the index untouched. A conflict resolved in the files but never
/// `git add`ed passes: the checkpoint's `add -A` is what concludes such a merge. A failure to list
/// the unmerged paths or to read one of them is refused too.
pub(super) async fn refuse_unresolved_merge(worktree_path: &Path) -> io::Result<()> {
    // One record per stage, `<mode> <sha> <stage>\t<path>`, a path's stages adjacent.
    let mut files: Vec<String> = git_paths(worktree_path, &["ls-files", "--unmerged", "-z"])
        .await?
        .iter()
        .filter_map(|record| record.split_once('\t').map(|(_, path)| path.to_owned()))
        .collect();
    files.dedup();
    let mut marked = Vec::new();
    for path in files {
        let on_disk = worktree_path.join(&path);
        // A path deleted by the resolution, a link or a submodule has no lines to look at.
        if is_fixture(&path) || !on_disk.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
            continue;
        }
        let content = std::fs::read(&on_disk).map_err(|error| {
            io::Error::other(format!(
                "refusing to checkpoint: unmerged path {path} could not be read: {error}"
            ))
        })?;
        if String::from_utf8_lossy(&content)
            .lines()
            .any(is_conflict_marker)
        {
            marked.push(path);
        }
    }
    if marked.is_empty() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "refusing to checkpoint: conflict markers remain in unmerged {}; resolve the conflict in \
         those files",
        marked.join(", ")
    )))
}

/// Whether `line` of a file opens or closes a conflict block.
fn is_conflict_marker(line: &str) -> bool {
    line.starts_with("<<<<<<< ") || line.starts_with(">>>>>>> ")
}

/// Files under a `fixtures` directory hold marker text on purpose.
fn is_fixture(path: &str) -> bool {
    path.split('/').any(|part| part == "fixtures")
}

/// `Ok(())` when no line this checkpoint stages is a conflict marker (`<<<<<<< ` or `>>>>>>> ` at
/// column 0), or an error naming the files after the index was reset. A conflict left unresolved
/// would otherwise be committed with its markers and gated as if it were work. Files under a
/// `fixtures` directory are exempt: they hold marker text on purpose. A failure to read the staged
/// diff is refused too.
pub(super) async fn refuse_conflict_markers(worktree_path: &Path) -> io::Result<()> {
    let diff = git()
        .arg("-c")
        .arg("core.quotepath=false")
        .arg("-C")
        .arg(worktree_path)
        .args(["diff", "--cached", "-U0", "--no-color", "--no-ext-diff"])
        .output()
        .await;
    let reason = match diff {
        Ok(output) if output.status.success() => {
            let files = files_with_conflict_markers(&String::from_utf8_lossy(&output.stdout));
            if files.is_empty() {
                return Ok(());
            }
            let reason = format!(
                "refusing to checkpoint: conflict markers are staged in {}; resolve the conflict \
                 in those files",
                files.join(", ")
            );
            // Only those files are unstaged: a whole-index reset would also drop MERGE_HEAD and
            // turn the open merge the node must finish into a plain edit.
            return unstage_paths_and_refuse(worktree_path, &files, reason).await;
        }
        Ok(output) => format!(
            "refusing to checkpoint: the staged diff could not be read for conflict markers: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        Err(error) => format!(
            "refusing to checkpoint: the staged diff could not be read for conflict markers: {error}"
        ),
    };
    unstage_and_refuse(worktree_path, reason).await
}

/// Paths (in diff order, without repeats) with an added conflict-marker line in a `git diff -U0`.
fn files_with_conflict_markers(diff: &str) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    let mut current: Option<&str> = None;
    for line in diff.lines() {
        if let Some(header) = line.strip_prefix("diff --git ") {
            current = header.rsplit_once(" b/").map(|(_, path)| path);
        } else if line.strip_prefix('+').is_some_and(is_conflict_marker) {
            let Some(path) = current else { continue };
            if is_fixture(path) {
                continue;
            }
            if !files.iter().any(|seen| seen == path) {
                files.push(path.to_owned());
            }
        }
    }
    files
}

/// Unstages everything with `reset -q` and answers `reason` as the error.
async fn unstage_and_refuse(worktree_path: &Path, reason: String) -> io::Result<()> {
    unstage_paths_and_refuse(worktree_path, &[], reason).await
}

/// Unstages `paths` (everything when empty) with `reset -q` and answers `reason` as the error.
async fn unstage_paths_and_refuse(
    worktree_path: &Path,
    paths: &[String],
    reason: String,
) -> io::Result<()> {
    let mut command = git();
    command.arg("-C").arg(worktree_path).arg("reset").arg("-q");
    if !paths.is_empty() {
        command.arg("--").args(paths);
    }
    let reset = command.output().await;
    match reset {
        Ok(output) if output.status.success() => Err(io::Error::other(reason)),
        Ok(output) => Err(io::Error::other(format!(
            "{reason}; and git reset failed, so the index may still stage it: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
        Err(error) => Err(io::Error::other(format!(
            "{reason}; and git reset could not start, so the index may still stage it: {error}"
        ))),
    }
}

/// Why this set of staged deletions must not be committed, or `None` when it may.
fn refusal(worktree_path: &Path, tracked: usize, deleted: &[String]) -> Option<String> {
    let on_disk: Vec<&String> = deleted
        .iter()
        .filter(|path| {
            worktree_path
                .join(path)
                .symlink_metadata()
                .is_ok_and(|meta| meta.is_file())
        })
        .collect();
    if let Some(first) = on_disk.first() {
        return Some(format!(
            "refusing to checkpoint: {} of the {} staged deletions are still regular files on disk \
             (the first is {first}), so git's view of the tree is wrong, not the tree",
            on_disk.len(),
            deleted.len()
        ));
    }
    if deleted.len() > MASS_DELETION_FLOOR && deleted.len() * 2 >= tracked {
        return Some(format!(
            "refusing to checkpoint: it would delete {} of the {tracked} files tracked at HEAD",
            deleted.len()
        ));
    }
    None
}

/// Why a checkpoint carrying column-0 conflict blocks must not be committed (ticket #1102).
fn markers_refusal(marked: &[String]) -> Option<String> {
    (!marked.is_empty()).then(|| {
        format!(
            "refusing to checkpoint: conflict markers are staged in {}",
            marked.join(", ")
        )
    })
}

/// The NUL-separated paths a git command prints, relative to the worktree root.
async fn git_paths(worktree_path: &Path, args: &[&str]) -> io::Result<Vec<String>> {
    let output = git()
        .arg("-C")
        .arg(worktree_path)
        .args(args)
        .output()
        .await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "git {} failed: {}",
            args.join(" "),
            stderr.trim()
        )));
    }
    Ok(output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect())
}

#[cfg(test)]
mod tests {
    use crate::execution::worktree::{checkpoint, head_sha};
    use std::path::Path;
    use std::process::Command;

    fn git_out(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git should start");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .expect("git output should be UTF-8")
            .trim()
            .to_owned()
    }

    /// A repository whose one commit tracks `files` files under `src/`.
    fn repo_tracking(files: usize) -> tempfile::TempDir {
        let repo =
            crate::execution::git_exec::testkit::space_free_tempdir("nucleos-checkpoint-guard-");
        let dir = repo.path();
        git_out(dir, &["init", "-q"]);
        git_out(dir, &["config", "user.email", "test@x"]);
        git_out(dir, &["config", "user.name", "test"]);
        std::fs::create_dir(dir.join("src")).expect("create src");
        for at in 0..files {
            std::fs::write(dir.join(format!("src/f{at}.txt")), format!("file {at}\n"))
                .expect("write a tracked file");
        }
        git_out(dir, &["add", "-A"]);
        git_out(dir, &["commit", "-q", "-m", "seed"]);
        repo
    }

    fn tracked_in_index(dir: &Path) -> usize {
        git_out(dir, &["ls-files"]).lines().count()
    }

    /// The incident's shape: the index ends up staging the deletion of most of the tree. Nothing
    /// may be committed, HEAD stays where it was, and the index is back on HEAD with every entry.
    #[tokio::test(flavor = "current_thread")]
    async fn a_checkpoint_that_would_delete_most_tracked_files_is_refused_and_the_index_restored() {
        let repo = repo_tracking(120);
        let dir = repo.path();
        let before = head_sha(dir).await.expect("read HEAD before");
        for at in 0..100 {
            std::fs::remove_file(dir.join(format!("src/f{at}.txt"))).expect("drop a file");
        }

        let error = checkpoint(dir)
            .await
            .expect_err("a checkpoint deleting most of the tree must be refused");

        assert!(
            error.to_string().contains("100 of the 120"),
            "the refusal has to name the counts: {error}"
        );
        assert_eq!(
            head_sha(dir).await.expect("read HEAD after"),
            before,
            "no commit may be made"
        );
        assert_eq!(
            git_out(dir, &["diff", "--cached", "--name-only"]),
            "",
            "nothing may be left staged"
        );
        assert_eq!(
            tracked_in_index(dir),
            120,
            "the index must hold every file HEAD tracks again"
        );
    }

    /// Ticket #1102: a column-0 conflict block is refused; an indented one (a string literal in a
    /// test) is not.
    #[tokio::test(flavor = "current_thread")]
    async fn a_checkpoint_refuses_column_zero_conflict_markers_but_not_indented_ones() {
        let repo = repo_tracking(3);
        let dir = repo.path();
        let before = head_sha(dir).await.expect("read HEAD before");
        let block = "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> master\n";
        std::fs::write(dir.join("src/f0.txt"), block).expect("write markers");

        let error = checkpoint(dir).await.expect_err("markers must be refused");
        assert!(error.to_string().contains("conflict markers"), "{error}");
        assert_eq!(head_sha(dir).await.expect("read HEAD after"), before);
        assert_eq!(git_out(dir, &["diff", "--cached", "--name-only"]), "");

        let indented: String = block.lines().map(|l| format!("    {l}\n")).collect();
        std::fs::write(dir.join("src/f0.txt"), indented).expect("write literal");
        let sha = checkpoint(dir)
            .await
            .expect("an indented literal is allowed");
        assert_ne!(sha, before);
    }

    /// The everyday case the guard must not get in the way of.
    #[tokio::test(flavor = "current_thread")]
    async fn a_checkpoint_with_an_ordinary_deletion_still_commits() {
        let repo = repo_tracking(120);
        let dir = repo.path();
        let before = head_sha(dir).await.expect("read HEAD before");
        std::fs::remove_file(dir.join("src/f0.txt")).expect("drop a file");
        std::fs::remove_file(dir.join("src/f1.txt")).expect("drop another");

        let sha = checkpoint(dir)
            .await
            .expect("deleting two files is ordinary work");

        assert_ne!(sha, before, "the deletion must be committed");
        assert_eq!(
            git_out(
                dir,
                &["diff", "--name-only", "--diff-filter=D", &before, &sha]
            )
            .lines()
            .count(),
            2
        );
        assert_eq!(git_out(dir, &["status", "--porcelain"]), "");
    }

    /// A merge stopped on a conflict, with markers in `src/f0.txt` and `MERGE_HEAD` set.
    fn repo_with_open_conflicted_merge() -> tempfile::TempDir {
        let repo = repo_tracking(3);
        let dir = repo.path();
        git_out(dir, &["checkout", "-q", "-b", "side"]);
        std::fs::write(dir.join("src/f0.txt"), "side\n").expect("write side");
        git_out(dir, &["commit", "-q", "-am", "side"]);
        git_out(dir, &["checkout", "-q", "-"]);
        std::fs::write(dir.join("src/f0.txt"), "main\n").expect("write main");
        git_out(dir, &["commit", "-q", "-am", "main"]);
        let merge = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["merge", "--no-edit", "side"])
            .output()
            .expect("git should start");
        assert!(!merge.status.success(), "the merge must conflict");
        repo
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_checkpoint_of_an_unresolved_merge_is_refused_and_commits_nothing() {
        let repo = repo_with_open_conflicted_merge();
        let dir = repo.path();
        let before = head_sha(dir).await.expect("read HEAD before");

        let error = checkpoint(dir)
            .await
            .expect_err("an unresolved merge must not be checkpointed");

        assert!(error.to_string().contains("src/f0.txt"), "{error}");
        assert_eq!(head_sha(dir).await.expect("read HEAD after"), before);
        assert!(
            dir.join(".git/MERGE_HEAD").exists(),
            "the merge must stay open for whoever resolves it"
        );
        assert!(
            std::fs::read_to_string(dir.join("src/f0.txt"))
                .expect("read the conflicted file")
                .contains("<<<<<<< "),
            "the markers stay in the file"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_refused_checkpoint_of_a_conflicting_merge_leaves_the_unmerged_entries() {
        let repo = repo_with_open_conflicted_merge();
        let dir = repo.path();
        let unmerged = git_out(dir, &["ls-files", "-u"]);
        assert!(
            !unmerged.is_empty(),
            "the fixture must have unmerged entries"
        );

        let error = checkpoint(dir)
            .await
            .expect_err("markers in an unmerged path must not be checkpointed");

        assert!(error.to_string().contains("conflict markers"), "{error}");
        assert_eq!(git_out(dir, &["ls-files", "-u"]), unmerged);
    }

    /// Whoever resolves a conflict need not `git add` it: the checkpoint concludes the merge.
    #[tokio::test(flavor = "current_thread")]
    async fn a_checkpoint_of_a_merge_resolved_but_not_added_commits_both_parents() {
        let repo = repo_with_open_conflicted_merge();
        let dir = repo.path();
        std::fs::write(dir.join("src/f0.txt"), "both\n").expect("write the resolution");
        assert!(!git_out(dir, &["ls-files", "-u"]).is_empty());

        checkpoint(dir)
            .await
            .expect("a merge resolved in the files is checkpointed");

        assert!(!dir.join(".git/MERGE_HEAD").exists());
        git_out(dir, &["rev-parse", "--verify", "HEAD^2"]);
        assert_eq!(git_out(dir, &["show", "HEAD:src/f0.txt"]), "both");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_checkpoint_of_a_resolved_merge_commits_both_parents() {
        let repo = repo_with_open_conflicted_merge();
        let dir = repo.path();
        std::fs::write(dir.join("src/f0.txt"), "both\n").expect("write the resolution");
        git_out(dir, &["add", "src/f0.txt"]);

        checkpoint(dir)
            .await
            .expect("a resolved merge is checkpointed");

        assert!(!dir.join(".git/MERGE_HEAD").exists());
        git_out(dir, &["rev-parse", "--verify", "HEAD^2"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_checkpoint_staging_conflict_markers_is_refused_and_the_index_reset() {
        let repo = repo_tracking(3);
        let dir = repo.path();
        let before = head_sha(dir).await.expect("read HEAD before");
        std::fs::write(
            dir.join("src/f1.txt"),
            "a\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> side\n",
        )
        .expect("write markers");

        let error = checkpoint(dir)
            .await
            .expect_err("staged markers must be refused");

        assert!(error.to_string().contains("src/f1.txt"), "{error}");
        assert_eq!(head_sha(dir).await.expect("read HEAD after"), before);
        assert_eq!(git_out(dir, &["diff", "--cached", "--name-only"]), "");
    }

    #[test]
    fn marker_lines_under_a_fixtures_directory_are_not_reported() {
        let diff = "diff --git a/x/fixtures/a.txt b/x/fixtures/a.txt\n+<<<<<<< HEAD\n\
                    diff --git a/src/b.txt b/src/b.txt\n+>>>>>>> side\n+======= \n";
        assert_eq!(super::files_with_conflict_markers(diff), ["src/b.txt"]);
    }

    /// A path staged as deleted that is still a regular file on disk is git being wrong about the
    /// tree, refused however few files it is. Here the files leave the index (`rm --cached`) and an
    /// exclude keeps `add -A` from noticing they are still there.
    #[tokio::test(flavor = "current_thread")]
    async fn a_checkpoint_staging_the_deletion_of_a_file_still_on_disk_is_refused() {
        let repo = repo_tracking(10);
        let dir = repo.path();
        let before = head_sha(dir).await.expect("read HEAD before");
        git_out(dir, &["rm", "-q", "--cached", "src/f0.txt", "src/f1.txt"]);
        std::fs::create_dir_all(dir.join(".git/info")).expect("create .git/info");
        std::fs::write(dir.join(".git/info/exclude"), "src/f0.txt\nsrc/f1.txt\n")
            .expect("write the exclude");

        let error = checkpoint(dir)
            .await
            .expect_err("a deletion of a file still on disk must be refused");

        assert!(
            error.to_string().contains("2 of the 2 staged deletions"),
            "the refusal has to name the counts: {error}"
        );
        assert_eq!(head_sha(dir).await.expect("read HEAD after"), before);
        assert_eq!(git_out(dir, &["diff", "--cached", "--name-only"]), "");
        assert_eq!(tracked_in_index(dir), 10);
    }
}
