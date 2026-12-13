//! Checking a conflict resolution: what it discarded from either side, and which worktree holds a branch.

use super::*;

/// Whether a conflict resolver's branch may be merged at all, checked before it is.
///
/// Two structural checks, neither about content: the tip must be a two-parent merge (a flattened
/// branch, reset or cherry-pick is refused), and no conflict markers may remain (`git diff --check`).
/// A refusal is `Escalated`, like a conflict: somebody has to look.
pub(super) async fn verify_resolution(
    project_root: &Path,
    source: &str,
    deadline: std::time::Instant,
) -> Result<(), Outcome> {
    let parents = git(
        project_root,
        &["rev-list", "--parents", "-1", source],
        deadline,
    )
    .await?;
    if !parents.succeeded() {
        return Err(escalated(
            format!("could not read {source}'s tip to verify the resolution"),
            &parents,
        ));
    }
    // `rev-list --parents -1` prints "<commit> <parent>..." — so the parent count is the field count
    // minus the commit itself.
    if parents.stdout.split_whitespace().count() - 1 < 2 {
        return Err(Outcome::Escalated {
            reason: format!(
                "{source} was supposed to be a resolved merge and its tip has fewer than two \
                 parents, so the merge it was asked to resolve is not in it. Nothing was merged. A \
                 flattened resolution can look entirely correct and still be one side of the work \
                 thrown away, which is why this is refused without reading the content."
            ),
            exit_code: parents.exit_code,
            output_tail: parents.output_tail,
        });
    }

    let markers = git(
        project_root,
        &["diff", "--check", &format!("{source}^1"), source],
        deadline,
    )
    .await?;
    // Non-zero here is `--check` reporting, not git failing: it exits 2 when it finds markers or
    // whitespace errors. Read from the FULL stdout, never `output_tail`: the tail is clipped to the
    // last few KiB, so a flood of whitespace warnings after the marker lines would push them out of
    // the window and the marker would land (ticket #908).
    if !markers.succeeded() && !conflict_marker_lines(&markers.stdout).is_empty() {
        return Err(Outcome::Escalated {
            reason: format!(
                "{source} still has conflict markers committed in it, so the resolution was left \
                 half-done. Nothing was merged."
            ),
            exit_code: markers.exit_code,
            output_tail: marker_report(&markers.stdout),
        });
    }
    Ok(())
}

/// Refuses a merge of `source` into `target` when the lines `source` adds (since it parted from
/// `target`) include a committed `<<<<<<<` or `>>>>>>>` conflict marker.
///
/// Runs for EVERY merge, not just a resolver's, because a marker can arrive through any branch (ticket
/// #908). Only the two bracketing markers count here: a bare `=======` is also a setext heading in
/// Markdown, and a false refusal of an ordinary landing costs more than the one-sided miss, since a
/// real conflict leaves the other two lines with it. Reads the full `stdout` of `git diff --check`
/// (the tail is clipped). A git failure answers `Ok`: `compute_merge` reports a missing branch itself.
pub(super) async fn verify_no_markers(
    project_root: &Path,
    source: &str,
    target: &str,
    deadline: std::time::Instant,
) -> Result<(), Outcome> {
    let checked = git(
        project_root,
        &["diff", "--check", &format!("{target}...{source}")],
        deadline,
    )
    .await?;
    if checked.succeeded() {
        return Ok(());
    }
    let bracketing = bracketing_marker_report(&checked.stdout);
    if bracketing.is_empty() {
        return Ok(());
    }
    Err(Outcome::Escalated {
        reason: format!(
            "{source} adds conflict markers (`<<<<<<<` / `>>>>>>>`) that would land in {target}. \
             Nothing was merged."
        ),
        exit_code: checked.exit_code,
        output_tail: bracketing,
    })
}

/// The `--check` entries of `check_output` whose offending line opens or closes a conflict, each as
/// `file:line: leftover conflict marker` plus the line itself, so the row names them whatever else
/// `--check` said.
fn bracketing_marker_report(check_output: &str) -> String {
    let mut lines = check_output.lines();
    let mut report = String::new();
    while let Some(line) = lines.next() {
        if !line.contains(": leftover conflict marker") {
            continue;
        }
        let Some(content) = lines.next() else { break };
        if content.starts_with("+<<<<<<<") || content.starts_with("+>>>>>>>") {
            report.push_str(line);
            report.push('\n');
            report.push_str(content);
            report.push('\n');
        }
    }
    report
}

/// Only the marker entries of `check_output`, so a row's `output_tail` shows them even when
/// whitespace warnings around them are many.
fn marker_report(check_output: &str) -> String {
    let mut lines = check_output.lines();
    let mut report = String::new();
    while let Some(line) = lines.next() {
        if line.contains(": leftover conflict marker") {
            report.push_str(line);
            report.push('\n');
            if let Some(content) = lines.next() {
                report.push_str(content);
                report.push('\n');
            }
        }
    }
    report
}

/// The `file:line` of every leftover conflict marker that `git diff --check` reported, in order.
///
/// `--check` prints `<file>:<line>: leftover conflict marker` and then the offending line; the
/// whitespace errors it also reports are not markers and are left out. Shared by
/// `verify_resolution` (at publication) and the resolver's pre-gate check (`resolver::premark`).
pub fn conflict_marker_lines(check_output: &str) -> Vec<String> {
    check_output
        .lines()
        .filter_map(|line| line.split_once(": leftover conflict marker"))
        .map(|(location, _)| location.trim().to_owned())
        .filter(|location| !location.is_empty())
        .collect()
}

/// How many of the incoming branch's files are examined for lost work before the record says it
/// stopped looking. A resolution of a long-lived branch can touch hundreds, and each one costs a
/// `git show` inside the same budget the merge itself came out of.
pub(super) const DISCARD_FILE_CEILING: usize = 200;

/// How many of the missing lines are quoted back. The COUNTS are always complete; this bounds only
/// the excerpt, because the column is read by a person and not by a diff tool.
pub(super) const DISCARD_SAMPLE_LINES: usize = 8;

/// `git`, for a reader that is not executing a queued request and so has no `Outcome` to return.
///
/// Goes through `remaining`, so a spent budget is refused before a child is spawned.
pub(super) async fn git_read(
    repo: &Path,
    args: &[&str],
    deadline: std::time::Instant,
) -> Result<CommandResult, String> {
    let budget = match remaining(deadline, &args.join(" ")) {
        Ok(budget) => budget,
        // `remaining` builds this variant and no other; the second arm is the compiler's price for
        // that being a fact about the function rather than about the type.
        Err(Outcome::Failed { reason, .. }) => return Err(reason),
        Err(other) => return Err(format!("the budget could not be read: {other:?}")),
    };
    let arguments: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    run_git(repo, &arguments, budget).await
}

/// What the incoming branch added and the published resolution does not have, worked out from the
/// commits.
///
/// Computed from the published merge commit alone (`published^2` is the resolution, `published^2^2`
/// the incoming branch), never from what the agent reports. "Missing" means a line the incoming
/// branch added that appears nowhere verbatim in the published file, so a rewritten line is a
/// deliberate false positive.
pub async fn discarded_by_resolution(
    project_root: &Path,
    published: &str,
    deadline: std::time::Instant,
) -> Result<String, String> {
    let resolution = second_parent(project_root, published, deadline).await?;
    let incoming = second_parent(project_root, &resolution, deadline).await?;
    let first = format!("{resolution}^1");

    let base = git_read(project_root, &["merge-base", &first, &incoming], deadline).await?;
    if !base.succeeded() {
        return Err(format!(
            "could not find where {incoming} and the target parted: {}",
            base.output_tail
        ));
    }
    let base = base.stdout.trim().to_owned();

    let listed = git_read(
        project_root,
        &["diff", "--name-only", &base, &incoming],
        deadline,
    )
    .await?;
    if !listed.succeeded() {
        return Err(format!(
            "could not list what {incoming} changed: {}",
            listed.output_tail
        ));
    }
    let files: Vec<&str> = listed
        .stdout
        .lines()
        .filter(|line| !line.is_empty())
        .collect();
    let examined = files.len().min(DISCARD_FILE_CEILING);

    let mut per_file: Vec<(String, usize)> = Vec::new();
    let mut samples: Vec<String> = Vec::new();
    let mut total = 0usize;
    for file in &files[..examined] {
        let added = added_lines(project_root, &base, &incoming, file, deadline).await?;
        if added.is_empty() {
            continue;
        }
        // A file the resolution removed outright answers non-zero here, and every line it added is
        // then missing — which is the right reading, and the reason this is not an error.
        let published_file = git_read(
            project_root,
            &["show", &format!("{published}:{file}")],
            deadline,
        )
        .await?;
        let kept: std::collections::HashSet<&str> = if published_file.succeeded() {
            published_file.stdout.lines().map(str::trim).collect()
        } else {
            std::collections::HashSet::new()
        };
        let missing: Vec<&String> = added
            .iter()
            .filter(|line| !kept.contains(line.as_str()))
            .collect();
        if missing.is_empty() {
            continue;
        }
        total += missing.len();
        per_file.push(((*file).to_owned(), missing.len()));
        for line in missing {
            if samples.len() < DISCARD_SAMPLE_LINES {
                samples.push(format!(
                    "{file}: {}",
                    line.chars().take(120).collect::<String>()
                ));
            }
        }
    }

    // Named rather than swallowed: a ceiling nobody is told about reads as "we looked everywhere and
    // found nothing", which is the one thing this record must never imply.
    let truncated = files.len() > examined;
    if total == 0 {
        return Ok(if truncated {
            format!(
                "nothing, in the first {examined} of {} files — the rest were not examined",
                files.len()
            )
        } else {
            "nothing".to_owned()
        });
    }

    // The count AND the files go on the first line: the feed shows only one line of this record.
    let where_ = per_file
        .iter()
        .map(|(file, count)| format!("{file} ({count})"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut record = format!(
        "{total} line(s) that {incoming} added are not present verbatim in what was published — \
         {where_}"
    );
    if truncated {
        record.push_str(&format!(
            " (the first {examined} of {} files were examined)",
            files.len()
        ));
    }
    record.push_str("\n\nfor example:\n");
    for sample in &samples {
        record.push_str(&format!("  {sample}\n"));
    }
    Ok(record)
}

/// The second parent of `revision`, which for a merge commit is the side that was brought in.
pub(super) async fn second_parent(
    project_root: &Path,
    revision: &str,
    deadline: std::time::Instant,
) -> Result<String, String> {
    let parents = git_read(
        project_root,
        &["rev-list", "--parents", "-1", revision],
        deadline,
    )
    .await?;
    if !parents.succeeded() {
        return Err(format!(
            "could not read {revision}'s parents: {}",
            parents.output_tail
        ));
    }
    parents
        .stdout
        .split_whitespace()
        .nth(2)
        .map(str::to_owned)
        .ok_or_else(|| format!("{revision} is not a merge commit, so it brought nothing in"))
}

/// The lines `incoming` added to `file` since the two sides parted, trimmed and without the blanks.
///
/// `-U0` so only changed lines come back; blanks are noise in a record a person reads.
pub(super) async fn added_lines(
    project_root: &Path,
    base: &str,
    incoming: &str,
    file: &str,
    deadline: std::time::Instant,
) -> Result<Vec<String>, String> {
    let diff = git_read(
        project_root,
        &["diff", "-U0", base, incoming, "--", file],
        deadline,
    )
    .await?;
    if !diff.succeeded() {
        return Err(format!("could not read what changed in {file}"));
    }
    Ok(diff
        .stdout
        .lines()
        .filter_map(|line| line.strip_prefix('+'))
        .filter(|line| !line.starts_with("++"))
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// The worktree that has `target` checked out, if any.
///
/// Read from `git worktree list --porcelain`; the integration worktree is always detached, so it
/// never matches. An error is `Outcome::Failed`, never `Ok(None)`: "could not find out" must not
/// read as "nobody has it", which would send the publish down the compare-and-swap route.
pub(super) async fn worktree_holding(
    project_root: &Path,
    target: &str,
    deadline: std::time::Instant,
) -> Result<Option<std::path::PathBuf>, Outcome> {
    let listed = git(project_root, &["worktree", "list", "--porcelain"], deadline).await?;
    if !listed.succeeded() {
        return Err(failed(
            "could not find out which worktree has the target branch open".to_owned(),
            &listed,
        ));
    }

    let wanted = format!("branch refs/heads/{target}");
    let mut current: Option<std::path::PathBuf> = None;
    for line in listed.stdout.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            current = Some(std::path::PathBuf::from(path));
        } else if line == wanted {
            return Ok(current);
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::await_holding_lock)]

    use super::super::testkit::{
        git_ok, init_contained_repo, repo_with_a_branch_to_merge, space_free_tempdir,
    };
    use super::super::tests::{WorktreeRootEnv, sha_of};
    use super::*;
    use crate::execution::vcs::VcsExecutor;

    async fn land(repo: &Path, from_resolution: bool) -> Outcome {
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

    fn git_args(repo: &Path, args: &[&str]) -> bool {
        let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
        git_ok(repo, &args)
    }

    #[test]
    fn only_bracketing_markers_are_reported_for_an_ordinary_merge() {
        let check = "a.md:3: leftover conflict marker\n+=======\n\
                     b.rs:9: leftover conflict marker\n+<<<<<<< HEAD\n";
        let report = bracketing_marker_report(check);
        assert!(report.contains("b.rs:9"), "{report}");
        assert!(!report.contains("a.md"), "{report}");
        assert!(marker_report(check).contains("a.md:3"));
    }

    /// Ticket #908: the marker lines sit behind far more than the 8 KiB `output_tail` keeps.
    #[tokio::test]
    async fn markers_behind_a_flood_of_whitespace_errors_still_refuse_the_resolution() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = init_contained_repo("nucleos-resolution-flood-");
        let roots = space_free_tempdir("nucleos-resolution-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        assert!(git_args(&repo, &["branch", "-M", "master"]));
        assert!(git_args(&repo, &["checkout", "-b", "feat/x"]));
        std::fs::write(repo.join("seed.txt"), "theirs\n").expect("write");
        assert!(git_args(&repo, &["commit", "-am", "theirs"]));
        assert!(git_args(&repo, &["checkout", "master"]));
        std::fs::write(repo.join("seed.txt"), "ours\n").expect("write");
        assert!(git_args(&repo, &["commit", "-am", "ours"]));
        assert!(git_args(&repo, &["checkout", "feat/x"]));
        assert!(!git_args(&repo, &["merge", "master"]));
        std::fs::write(repo.join("seed.txt"), "ours\ntheirs\n").expect("write");
        std::fs::write(repo.join("a_flood.txt"), "x \n".repeat(1000)).expect("write");
        std::fs::write(
            repo.join("z_marked.txt"),
            "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> master\n",
        )
        .expect("write");
        assert!(git_args(&repo, &["add", "-A"]));
        assert!(git_args(&repo, &["commit", "--no-edit"]));
        assert!(git_args(&repo, &["checkout", "master"]));
        let before = sha_of(&repo, "master");

        match land(&repo, true).await {
            Outcome::Escalated {
                reason,
                output_tail,
                ..
            } => {
                assert!(reason.contains("conflict markers"), "{reason}");
                assert!(output_tail.contains("z_marked.txt"), "{output_tail}");
            }
            other => panic!("markers behind a whitespace flood must not merge, got {other:?}"),
        }
        assert_eq!(sha_of(&repo, "master"), before);
    }

    /// Ticket #908: the check is not only a resolver's.
    #[tokio::test]
    async fn an_ordinary_merge_that_introduces_a_conflict_marker_is_refused() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-resolution-ordinary-");
        let roots = space_free_tempdir("nucleos-resolution-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        assert!(git_args(&repo, &["checkout", "feat/x"]));
        std::fs::write(
            repo.join("feature.txt"),
            "from the branch\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> master\n",
        )
        .expect("write");
        assert!(git_args(&repo, &["commit", "-am", "marked"]));
        assert!(git_args(&repo, &["checkout", "master"]));
        let before = sha_of(&repo, "master");

        match land(&repo, false).await {
            Outcome::Escalated { reason, .. } => {
                assert!(reason.contains("conflict markers"), "{reason}");
            }
            other => panic!("an introduced marker must not merge, got {other:?}"),
        }
        assert_eq!(sha_of(&repo, "master"), before);
    }
}
