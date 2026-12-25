//! The merge half of the additive-claims lift: while `nucleos.tests.yaml` holds the conflict
//! markers of an open merge, a resolution passes when the merge classifier finds that both sides
//! only added over the merge base and the proposed file holds exactly that union. What comes from a
//! side is already committed there, so the run's fence does not apply.

use super::{TEST_MAP, parse};
use crate::execution::git_exec::{CommandResult, run_git};
use crate::tests_map_merge::{self, Entry, Reason, ReasonKind, Verdict};
use serde_yaml::Value;
use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

const GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// The file as the merge base, `HEAD` and `MERGE_HEAD` have it, with the three commits.
pub(super) struct Sides {
    base: String,
    ours: String,
    theirs: String,
    /// `None` when the two sides share no history.
    base_sha: Option<String>,
    ours_sha: String,
    theirs_sha: String,
}

/// What an accepted resolution is made of, for the audit.
pub(in crate::hooks::pretool) struct Merged {
    pub base_sha: Option<String>,
    pub ours_sha: String,
    pub theirs_sha: String,
    pub from_ours: Vec<Entry>,
    pub from_theirs: Vec<Entry>,
}

/// Why a resolution of an open merge does not pass.
pub(in crate::hooks::pretool) enum Refusal {
    /// The merge itself is not addition-only: an owner has to look.
    NeedsOwner(Vec<Reason>),
    /// The proposed file is not the merged result, or it could not be compared with it.
    Other(String),
}

impl From<String> for Refusal {
    fn from(why: String) -> Self {
        Self::Other(why)
    }
}

/// The three sides of the open merge, or `None` when `current` holds no conflict markers or no
/// merge is open. `MERGE_HEAD` is asked of git, since a linked worktree has a `.git` file rather
/// than a folder.
pub(super) async fn sides(root: &Path, current: &str) -> Result<Option<Sides>, String> {
    let marked = |marker: &str| current.lines().any(|line| line.starts_with(marker));
    if !(marked("<<<<<<< ") && marked(">>>>>>> ")) {
        return Ok(None);
    }
    let Some(theirs_sha) = sha(root, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).await? else {
        return Ok(None);
    };
    let ours_sha = sha(root, &["rev-parse", "-q", "--verify", "HEAD"])
        .await?
        .ok_or("there is no `HEAD`")?;
    let base_sha = sha(root, &["merge-base", "HEAD", "MERGE_HEAD"]).await?;
    let base = match &base_sha {
        Some(base) if has_map(root, base).await? => show(root, base).await?,
        _ => String::new(),
    };
    Ok(Some(Sides {
        base,
        ours: show(root, &ours_sha).await?,
        theirs: show(root, &theirs_sha).await?,
        base_sha,
        ours_sha,
        theirs_sha,
    }))
}

/// The commit `args` names; `None` when git answers that there is none (exit 1).
async fn sha(root: &Path, args: &[&str]) -> Result<Option<String>, String> {
    let answer = git(root, args).await?;
    match answer.exit_code {
        Some(0) => Ok(Some(answer.stdout.trim().to_owned())),
        Some(1) => Ok(None),
        _ => Err(format!("git {} failed: {}", args[0], answer.output_tail)),
    }
}

async fn has_map(root: &Path, revision: &str) -> Result<bool, String> {
    let listed = git(root, &["ls-tree", revision, "--", TEST_MAP]).await?;
    if listed.succeeded() {
        Ok(!listed.stdout.trim().is_empty())
    } else {
        Err(format!("git ls-tree failed: {}", listed.output_tail))
    }
}

async fn show(root: &Path, revision: &str) -> Result<String, String> {
    let spec = format!("{revision}:{TEST_MAP}");
    let shown = git(root, &["show", &spec]).await?;
    if shown.succeeded() {
        Ok(shown.stdout)
    } else {
        Err(format!("git show {spec} failed: {}", shown.output_tail))
    }
}

async fn git(root: &Path, args: &[&str]) -> Result<CommandResult, String> {
    let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    run_git(root, &args, GIT_TIMEOUT).await
}

/// Whether `result` is, after parsing, the merge of `sides`; list order is not compared.
pub(super) fn check(sides: Sides, root: &Path, result: &str) -> Result<Merged, Refusal> {
    let verdict = tests_map_merge::classify(&sides.base, &sides.ours, &sides.theirs);
    tests_map_merge::verify_additions(&verdict, root).map_err(Refusal::NeedsOwner)?;
    match verdict {
        Verdict::NeedsOwner { reasons } => Err(Refusal::NeedsOwner(reasons)),
        Verdict::AdditionOnly {
            merged,
            from_ours,
            from_theirs,
            ..
        } => {
            if unordered(parse(&merged)?) != unordered(parse(result)?) {
                return Err(Refusal::Other(
                    "the file is not the union of both sides of the merge".to_owned(),
                ));
            }
            Ok(Merged {
                base_sha: sides.base_sha,
                ours_sha: sides.ours_sha,
                theirs_sha: sides.theirs_sha,
                from_ours,
                from_theirs,
            })
        }
    }
}

/// `value` with every list sorted, repeats kept.
fn unordered(value: Value) -> Value {
    match value {
        Value::Mapping(map) => Value::Mapping(
            map.into_iter()
                .map(|(key, value)| (key, unordered(value)))
                .collect(),
        ),
        Value::Sequence(entries) => {
            let mut entries: Vec<Value> = entries.into_iter().map(unordered).collect();
            entries.sort_by_cached_key(|entry| serde_yaml::to_string(entry).unwrap_or_default());
            Value::Sequence(entries)
        }
        scalar => scalar,
    }
}

/// The reasons as `kind path: before -> after`, one string.
pub(in crate::hooks::pretool) fn reasons_text(reasons: &[Reason]) -> String {
    let kind = ReasonKind::as_str;
    reasons
        .iter()
        .map(|reason| format!("{} {}", kind(reason.kind), reason.line()))
        .collect::<Vec<_>>()
        .join("; ")
}
