//! The merge half of the additive-claims lift: while `nucleos.tests.yaml` holds the conflict
//! markers of an open merge, a resolution passes when it is the union of both sides. What comes
//! from a side is already committed there, so neither the fence nor the file check applies.

use super::{TEST_MAP, parse};
use crate::execution::git_exec::{CommandResult, run_git};
use serde_yaml::Value;
use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

const GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// The file as `HEAD` and as `MERGE_HEAD` have it, or `None` when `current` holds no conflict
/// markers or no merge is open. `MERGE_HEAD` is asked of git, since a linked worktree has a `.git`
/// file rather than a folder.
pub(super) async fn sides(root: &Path, current: &str) -> Result<Option<(String, String)>, String> {
    let marked = |marker: &str| current.lines().any(|line| line.starts_with(marker));
    if !(marked("<<<<<<< ") && marked(">>>>>>> ")) {
        return Ok(None);
    }
    let merging = git(root, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).await?;
    match merging.exit_code {
        Some(0) => {}
        Some(1) => return Ok(None),
        _ => return Err(format!("git rev-parse failed: {}", merging.output_tail)),
    }
    let ours = show(root, "HEAD").await?;
    let theirs = show(root, "MERGE_HEAD").await?;
    Ok(Some((ours, theirs)))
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

/// Whether `result` holds everything either side holds and nothing that neither does.
pub(super) fn check(ours: &str, theirs: &str, result: &str) -> Result<(), String> {
    let (ours, theirs) = (parse(ours)?, parse(theirs)?);
    union(&[&ours, &theirs], &parse(result)?, "the file")
}

/// [`check`] for one node: `sides` are the values given by the sides that have it. Mappings are
/// compared by key, lists as sets of entries, and scalars must be equal on every side.
fn union(sides: &[&Value], result: &Value, at: &str) -> Result<(), String> {
    let differs = || format!("`{at}` cannot hold both sides of the merge");
    match result {
        Value::Mapping(result) => {
            let sides = sides
                .iter()
                .map(|side| side.as_mapping().ok_or_else(differs))
                .collect::<Result<Vec<_>, _>>()?;
            if sides
                .iter()
                .any(|side| side.keys().any(|key| !result.contains_key(key)))
            {
                return Err(format!("`{at}` drops a key of one side"));
            }
            for (key, value) in result {
                let held: Vec<&Value> = sides.iter().filter_map(|side| side.get(key)).collect();
                let name = key.as_str().unwrap_or("?");
                if held.is_empty() {
                    return Err(format!(
                        "`{at}` adds the key `{name}` that neither side has"
                    ));
                }
                union(&held, value, name)?;
            }
        }
        Value::Sequence(result) => {
            let sides = sides
                .iter()
                .map(|side| side.as_sequence().ok_or_else(differs))
                .collect::<Result<Vec<_>, _>>()?;
            if sides
                .iter()
                .any(|side| side.iter().any(|entry| !result.contains(entry)))
            {
                return Err(format!("`{at}` drops an entry of one side"));
            }
            if result
                .iter()
                .any(|entry| !sides.iter().any(|side| side.contains(entry)))
            {
                return Err(format!("`{at}` adds an entry that neither side has"));
            }
        }
        scalar => {
            if sides.iter().any(|side| *side != scalar) {
                return Err(differs());
            }
        }
    }
    Ok(())
}
