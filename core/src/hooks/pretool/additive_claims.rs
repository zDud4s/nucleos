//! A tree run may edit `nucleos.tests.yaml` without an owner-approved ticket (owner decisions) when
//! the edit only adds: parsed before and after the tool call, the sole difference is new entries in
//! the `paths` or `reads` list of groups that already exist (a group with no `reads` may gain one) or
//! in `tests.no_test`, each inside the run's own fenced paths and naming a file that exists. While a
//! merge conflict is open in the file, a resolution that is the union of both sides passes instead
//! (see `merge_union`). Anything else, and every doubt, answers `Err`, and the caller keeps today's
//! behaviour (needs a ticket).

use serde_yaml::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

mod merge_union;

pub(super) use merge_union::{Merged, Refusal, reasons_text};

/// The file the lift is about, at the worktree root.
pub(super) const TEST_MAP: &str = "nucleos.tests.yaml";

/// Why an edit passes.
pub(super) enum Lift {
    /// The new entries, each a file inside the run's own paths.
    Claims(Vec<String>),
    /// The union of both sides of the merge in progress.
    MergeUnion(Merged),
}

/// What the edit described by `tool`/`input` applied to `current` adds, or why it is not purely
/// additive. `root` is the run's worktree; `owned` its declared paths (an empty fence is not a
/// fence, so it never qualifies for claims); `shared` the shared files `node_scope` also lets
/// through. A merge resolution needs neither.
pub(super) async fn new_claims(
    tool: &str,
    input: &serde_json::Value,
    current: &str,
    root: &Path,
    owned: &[String],
    shared: &[String],
) -> Result<Lift, Refusal> {
    let after = apply(tool, input, current)
        .ok_or_else(|| "the edit cannot be applied to the current file unambiguously".to_owned())?;
    if let Some(sides) = merge_union::sides(root, current).await? {
        return merge_union::check(sides, root, &after).map(Lift::MergeUnion);
    }
    if owned.is_empty() {
        let why = "the run declares no paths, so there is no fence to claim inside";
        return Err(Refusal::Other(why.to_owned()));
    }
    let added = additions(current, &after)?;
    if added.is_empty() {
        return Err(Refusal::Other("the edit adds no claim".to_owned()));
    }
    for path in &added {
        claimable(path, root, owned, shared).map_err(|why| format!("`{path}`: {why}"))?;
    }
    Ok(Lift::Claims(added))
}

/// The file content after the tool call, or `None` when the input is ambiguous or not an edit.
fn apply(tool: &str, input: &serde_json::Value, current: &str) -> Option<String> {
    match tool {
        "Write" => Some(input.get("content")?.as_str()?.to_owned()),
        "Edit" => replace(current, input),
        _ => None,
    }
}

/// Line endings are compared as LF: a Windows checkout holds the file with CRLF while the tool
/// input is LF, and matched literally no multi-line `old_string` (every conflict resolution) is
/// ever found.
fn replace(text: &str, edit: &serde_json::Value) -> Option<String> {
    let lf = |text: &str| text.replace("\r\n", "\n");
    let text = lf(text);
    let old = &lf(edit.get("old_string")?.as_str()?);
    let new = &lf(edit.get("new_string")?.as_str()?);
    let all = match edit.get("replace_all") {
        None => false,
        Some(flag) => flag.as_bool()?,
    };
    let found = if old.is_empty() {
        0
    } else {
        text.matches(old).count()
    };
    if found == 0 || (found > 1 && !all) {
        return None;
    }
    Some(text.replace(old, new))
}

/// The entries `after` adds to the lists of `before`, or why the two differ by more than that. A
/// path may not be added twice to the `paths` lists taken together, nor twice to any one other list.
fn additions(before: &str, after: &str) -> Result<Vec<String>, String> {
    let mut before = parse(before)?;
    let mut after = parse(after)?;
    let old = take_lists(&mut before)?;
    let new = take_lists(&mut after)?;
    if before != after {
        return Err(
            "something besides the `paths`, `reads` and `no_test` lists changed".to_owned(),
        );
    }
    if let Some(gone) = old.keys().find(|list| !new.contains_key(*list)) {
        return Err(format!("the list `{}` was removed", named(gone)));
    }
    let mut added = Vec::new();
    let mut seen = BTreeSet::new();
    for (list, now) in &new {
        let kept = old.get(list).map(Vec::as_slice).unwrap_or_default();
        if !old.contains_key(list) && now.is_empty() {
            return Err(format!("an empty list `{}` was added", named(list)));
        }
        let mut next = 0;
        for path in now {
            if kept.get(next) == Some(path) {
                next += 1;
                continue;
            }
            let scope = (list.1 != "paths").then_some(list);
            if !seen.insert((scope, path)) {
                return Err("a path is claimed twice".to_owned());
            }
            added.push(path.clone());
        }
        if next != kept.len() {
            return Err(format!(
                "an existing entry of `{}` was removed or moved",
                named(list)
            ));
        }
    }
    let mut listed = BTreeSet::new();
    added.retain(|path| listed.insert(path.clone()));
    Ok(added)
}

fn parse(text: &str) -> Result<Value, String> {
    serde_yaml::from_str(text).map_err(|error| format!("not valid YAML: {error}"))
}

/// A list an edit may add to: its group (empty for `tests.no_test`) and its key.
type ListId = (String, &'static str);

fn named((group, key): &ListId) -> String {
    if group.is_empty() {
        (*key).to_owned()
    } else {
        format!("{group}.{key}")
    }
}

/// Removes every group's `paths` and `reads` list and `tests.no_test` from `doc`, and returns the
/// ones that were there.
fn take_lists(doc: &mut Value) -> Result<BTreeMap<ListId, Vec<String>>, String> {
    let odd = || "the file does not have the `tests.groups.<name>.paths` shape".to_owned();
    let strings = |list: Value| -> Result<Vec<String>, String> {
        list.as_sequence()
            .ok_or_else(odd)?
            .iter()
            .map(|path| path.as_str().map(str::to_owned).ok_or_else(odd))
            .collect::<Result<Vec<_>, _>>()
    };
    let tests = doc
        .get_mut("tests")
        .and_then(Value::as_mapping_mut)
        .ok_or_else(odd)?;
    let mut lists = BTreeMap::new();
    if let Some(list) = tests.remove("no_test") {
        lists.insert((String::new(), "no_test"), strings(list)?);
    }
    let groups = tests
        .get_mut("groups")
        .and_then(Value::as_mapping_mut)
        .ok_or_else(odd)?;
    for (name, group) in groups.iter_mut() {
        let name = name.as_str().ok_or_else(odd)?.to_owned();
        let group = group.as_mapping_mut().ok_or_else(odd)?;
        let paths = group.remove("paths").ok_or_else(odd)?;
        lists.insert((name.clone(), "paths"), strings(paths)?);
        if let Some(reads) = group.remove("reads") {
            lists.insert((name, "reads"), strings(reads)?);
        }
    }
    Ok(lists)
}

/// Whether `path` is a plain file claim: no glob, no directory, no climbing, inside the fence, and
/// a file that exists in the worktree.
fn claimable(path: &str, root: &Path, owned: &[String], shared: &[String]) -> Result<(), String> {
    let plain = !path.is_empty()
        && !path.starts_with('/')
        && !path.ends_with('/')
        && !path.contains(['*', '?', '[', ']', '{', '}', '!', '\\', ':'])
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..");
    if !plain {
        return Err("not a plain file path (glob, directory or climbing path)".to_owned());
    }
    let root_text = root.to_string_lossy();
    if matches!(
        crate::node_scope::check(owned, shared, &root_text, path),
        crate::node_scope::ScopeVerdict::Outside { .. }
    ) {
        return Err("outside the paths this run owns".to_owned());
    }
    let real = root
        .join(path)
        .canonicalize()
        .map_err(|_| "no such file in the worktree")?;
    let top = root
        .canonicalize()
        .map_err(|_| "the worktree cannot be resolved")?;
    if real.starts_with(&top) && real.is_file() {
        Ok(())
    } else {
        Err("not a file inside the worktree".to_owned())
    }
}
