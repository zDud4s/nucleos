//! §spec fila-vcs
//!
//! The claim check of a merge into the integration branch: the tree it would publish must not
//! hold a tracked file its own `nucleos.tests.yaml` says nothing about.

use super::*;
use crate::tests_map::MAP_FILE;

/// How many unclaimed files a refusal names before it only counts the rest.
const NAMED_FILES: usize = 20;

/// Refuses `computed` when it adds, copies or renames a file and the resulting tree holds a file
/// the map **in that tree** does not claim. A tree without a map passes, and so does one whose map
/// does not parse, which is not this check's business. Reads git objects only; runs no tests.
pub(super) async fn refuse_unclaimed_files(
    project_root: &Path,
    computed: &Computed,
    deadline: std::time::Instant,
) -> Result<(), Outcome> {
    let added = read_git(
        project_root,
        &[
            "diff",
            "--name-only",
            "-z",
            "--find-renames",
            "--diff-filter=ACR",
            &computed.old,
            &computed.new,
        ],
        deadline,
    )
    .await?;
    if added.stdout.is_empty() {
        return Ok(());
    }

    let listing = read_git(
        project_root,
        &["ls-tree", "-r", "-z", "--name-only", &computed.new],
        deadline,
    )
    .await?;
    // `-z` ends every name with a NUL, so output cut short by the transport does not.
    if !listing.stdout.is_empty() && !listing.stdout.ends_with('\0') {
        return Err(refused(
            format!(
                "could not read the whole file list of the merge result, so what {MAP_FILE} \
                 claims could not be checked"
            ),
            listing.output_tail,
        ));
    }
    let tracked = || listing.stdout.split('\0').filter(|path| !path.is_empty());
    if !tracked().any(|path| path == MAP_FILE) {
        return Ok(());
    }

    let spec = format!("{}:{MAP_FILE}", computed.new);
    let text = read_git(project_root, &["show", &spec], deadline).await?;
    let map = match crate::tests_map::parse(&text.stdout) {
        Ok(map) => map,
        Err(errors) => {
            tracing::warn!(
                commit = %computed.new,
                ?errors,
                "the merge result's test map does not parse; unclaimed files are not checked"
            );
            return Ok(());
        }
    };

    let unclaimed = map.unclaimed(tracked());
    if unclaimed.is_empty() {
        return Ok(());
    }
    let mut named = unclaimed[..unclaimed.len().min(NAMED_FILES)].join(", ");
    if unclaimed.len() > NAMED_FILES {
        named.push_str(&format!(" and {} more", unclaimed.len() - NAMED_FILES));
    }
    Err(refused(
        format!(
            "{MAP_FILE} does not claim these files of the merge result: {named}; add them to a \
             group or to no_test in {MAP_FILE}"
        ),
        unclaimed.join("\n"),
    ))
}

/// One git read the check depends on: a command that fails refuses the merge.
async fn read_git(
    project_root: &Path,
    args: &[&str],
    deadline: std::time::Instant,
) -> Result<CommandResult, Outcome> {
    let result = git(project_root, args, deadline).await?;
    if !result.succeeded() {
        return Err(refused(
            format!(
                "could not check what {MAP_FILE} claims: `git {}` failed",
                args.join(" ")
            ),
            result.output_tail,
        ));
    }
    Ok(result)
}

fn refused(reason: String, output_tail: String) -> Outcome {
    Outcome::Failed {
        reason,
        exit_code: None,
        output_tail,
    }
}
