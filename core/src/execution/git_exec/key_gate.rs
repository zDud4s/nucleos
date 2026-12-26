//! Where the generic unique-key detector ([`crate::unique_keys`]) is run against git: every queued
//! merge, and the first step of a tree gate.
//!
//! The sets come from the project's `project.json`. A project that declares none is not looked at.
//! Fail-open: a config or git error lets the merge or the gate go on, with a warning.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Instant;

use super::{OPERATION_TIMEOUT, git_read};
use crate::execution::vcs::Outcome;
use crate::unique_keys::{self, Collision, FileEntry, Kind, UniqueKeySet};

/// The sets `config_root` declares; none when its config cannot be read.
fn sets(config_root: &Path) -> Vec<UniqueKeySet> {
    unique_keys::load(config_root).unwrap_or_else(|error| {
        tracing::warn!(%error, "unique_keys cannot be read; key collisions are not checked");
        Vec::new()
    })
}

/// The stdout of one git read; a failed one is an error.
async fn read(repo: &Path, args: &[&str], deadline: Instant) -> Result<String, String> {
    let result = git_read(repo, args, deadline).await?;
    if !result.succeeded() {
        return Err(format!(
            "`git {}` failed: {}",
            args.join(" "),
            result.output_tail
        ));
    }
    Ok(result.stdout)
}

/// The paths of a `-z` listing that some set covers, each with its content where a graph set needs it.
async fn entries(
    repo: &Path,
    rev: &str,
    listing: &str,
    sets: &[UniqueKeySet],
    deadline: Instant,
) -> Result<Vec<FileEntry>, String> {
    // `-z` ends every name with a NUL, so output cut short by the transport does not.
    if !listing.is_empty() && !listing.ends_with('\0') {
        return Err("the file listing was cut short".to_owned());
    }
    let mut out = Vec::new();
    // Owned, so no borrowing iterator is alive across the awaits below: the future must be `Send`.
    for (path, needs_content) in covered(listing, sets) {
        if needs_content {
            let spec = format!("{rev}:{path}");
            let content = read(repo, &["show", &spec], deadline).await?;
            out.push(FileEntry::with_content(path, content));
        } else {
            out.push(FileEntry::new(path));
        }
    }
    Ok(out)
}

/// The paths of a `-z` listing that some set covers, each flagged when a graph set reads it.
fn covered(listing: &str, sets: &[UniqueKeySet]) -> Vec<(String, bool)> {
    listing
        .split('\0')
        .filter(|path| !path.is_empty())
        .filter_map(|path| {
            let mut covering = sets.iter().filter(|set| set.covers(path)).peekable();
            covering.peek()?;
            let needs_content = covering.any(|set| set.kind == Kind::Graph);
            Some((path.to_owned(), needs_content))
        })
        .collect()
}

async fn tree(
    repo: &Path,
    rev: &str,
    sets: &[UniqueKeySet],
    deadline: Instant,
) -> Result<Vec<FileEntry>, String> {
    let listing = read(repo, &["ls-tree", "-r", "-z", "--name-only", rev], deadline).await?;
    entries(repo, rev, &listing, sets, deadline).await
}

fn detect_all(sets: &[UniqueKeySet], base: &[FileEntry], head: &[FileEntry]) -> Vec<Collision> {
    sets.iter()
        .flat_map(|set| unique_keys::detect(set, base, head))
        .collect()
}

/// One line per collision: set, key, files and recipe.
fn message(collisions: &[Collision]) -> String {
    let lines: BTreeSet<String> = collisions.iter().map(Collision::message).collect();
    lines.into_iter().collect::<Vec<_>>().join("\n")
}

/// The collisions the tree of `new` has and the tree of `old` does not. One `old` already had does
/// not block unrelated work.
async fn introduced(
    repo: &Path,
    old: &str,
    new: &str,
    deadline: Instant,
) -> Result<Vec<Collision>, String> {
    let sets = sets(repo);
    if sets.is_empty() {
        return Ok(Vec::new());
    }
    let after = detect_all(&sets, &[], &tree(repo, new, &sets, deadline).await?);
    if after.is_empty() {
        return Ok(after);
    }
    let before = detect_all(&sets, &[], &tree(repo, old, &sets, deadline).await?);
    Ok(after.into_iter().filter(|c| !before.contains(c)).collect())
}

/// Refuses a computed merge, `old` being the target's tip and `new` the merged commit, when the
/// result holds a key collision the target did not.
pub(super) async fn refuse_merge(
    project_root: &Path,
    old: &str,
    new: &str,
    deadline: Instant,
) -> Result<(), Outcome> {
    match introduced(project_root, old, new, deadline).await {
        Ok(found) if !found.is_empty() => {
            let listed = message(&found);
            Err(Outcome::Failed {
                reason: format!("the merge would bring in a key collision: {listed}"),
                exit_code: None,
                output_tail: listed,
            })
        }
        Ok(_) => Ok(()),
        Err(error) => {
            tracing::warn!(%error, "could not check the merge for key collisions");
            Ok(())
        }
    }
}

/// The message to answer instead of gating `worktree`'s HEAD: its tree plus the files `base` added
/// since the two forked. Files the branch removed or renamed are therefore not counted against it.
pub(crate) async fn refusal_against(
    config_root: &Path,
    worktree: &Path,
    base: &str,
) -> Option<String> {
    // The name reaches git's argv: never let it read as an option.
    if base.starts_with('-') {
        return None;
    }
    let sets = sets(config_root);
    if sets.is_empty() {
        return None;
    }
    let deadline = Instant::now() + OPERATION_TIMEOUT;
    let listed = async {
        let ours = tree(worktree, "HEAD", &sets, deadline).await?;
        let range = format!("HEAD...{base}");
        let args = [
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--diff-filter=A",
            &range,
        ];
        let added = read(worktree, &args, deadline).await?;
        let theirs = entries(worktree, base, &added, &sets, deadline).await?;
        Ok::<_, String>((theirs, ours))
    };
    let (theirs, ours) = listed
        .await
        .inspect_err(|error| tracing::warn!(%error, "could not check the gate for key collisions"))
        .ok()?;
    let found = detect_all(&sets, &theirs, &ours);
    (!found.is_empty()).then(|| message(&found))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::git_exec::testkit::{initialize_repo, space_free_tempdir};

    const CONFIG: &str = r#"{"unique_keys":[{"name":"migrations","paths":["core/migrations/*.sql"],
        "key":"^(\\d+)_","compare":"numeric","kind":"timestamp","tool":"sqlx"}]}"#;

    fn git(repo: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn commit(repo: &Path, path: &str, body: &str) {
        let file = repo.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, body).unwrap();
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-m", path]);
    }

    /// The 0427/0428 case: two branches took number 0428 and git merges them without a conflict.
    fn repo_with_two_0428(repo: &Path) {
        initialize_repo(repo);
        git(repo, &["branch", "-M", "master"]);
        commit(repo, ".nucleos/workflow/project.json", CONFIG);
        commit(repo, "core/migrations/0427_a.sql", "-- a\n");
        git(repo, &["checkout", "-b", "feat/a"]);
        commit(repo, "core/migrations/0428_answer_check.sql", "-- b\n");
        git(repo, &["checkout", "master"]);
        commit(
            repo,
            "core/migrations/0428_capacity_estimates.sql",
            "-- c\n",
        );
        git(repo, &["checkout", "feat/a"]);
    }

    fn assert_names_the_collision(text: &str) {
        for part in [
            "`migrations`",
            "`428`",
            "core/migrations/0428_answer_check.sql",
            "core/migrations/0428_capacity_estimates.sql",
            "Recipe: ",
        ] {
            assert!(text.contains(part), "{part} missing from {text}");
        }
    }

    #[tokio::test]
    async fn the_gate_precheck_names_the_set_key_files_and_recipe_of_a_branch_behind_its_base() {
        let container = space_free_tempdir("key-gate-");
        let repo = container.path().join("repo");
        repo_with_two_0428(&repo);
        let text = refusal_against(&repo, &repo, "master")
            .await
            .expect("collision");
        assert_names_the_collision(&text);
        // A base git cannot read lets the gate start.
        assert_eq!(refusal_against(&repo, &repo, "gone").await, None);
        // A branch that renamed its file is not in the way.
        git(
            &repo,
            &[
                "mv",
                "core/migrations/0428_answer_check.sql",
                "core/migrations/0429_answer_check.sql",
            ],
        );
        git(&repo, &["commit", "-m", "rename"]);
        assert_eq!(refusal_against(&repo, &repo, "master").await, None);
    }

    #[tokio::test]
    async fn a_merge_that_brings_in_a_collision_is_refused_and_an_old_one_is_not() {
        let container = space_free_tempdir("key-gate-");
        let repo = container.path().join("repo");
        repo_with_two_0428(&repo);
        let old = git(&repo, &["rev-parse", "master"]);
        git(&repo, &["checkout", "master"]);
        git(&repo, &["merge", "--no-edit", "feat/a"]);
        let new = git(&repo, &["rev-parse", "HEAD"]);
        let deadline = Instant::now() + OPERATION_TIMEOUT;
        let Err(Outcome::Failed { reason, .. }) = refuse_merge(&repo, &old, &new, deadline).await
        else {
            panic!("the merge must be refused");
        };
        assert_names_the_collision(&reason);
        // The target already has it: unrelated work still merges.
        commit(&repo, "other.txt", "x\n");
        let later = git(&repo, &["rev-parse", "HEAD"]);
        assert!(refuse_merge(&repo, &new, &later, deadline).await.is_ok());
    }
}
