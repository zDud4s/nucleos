//! A tree run may add claims to `nucleos.tests.yaml` without an owner-approved ticket (owner
//! decision 2026-12-12), when the edit is purely additive: parse the file before and after the tool
//! call and require that the only difference is new file paths in the `paths` list of groups that
//! already exist, each inside the run's own fenced paths and naming a file that exists. Anything
//! else, and every doubt, answers `Err`, and the caller keeps today's behaviour (needs a ticket).

use serde_yaml::Value;
use std::collections::BTreeMap;
use std::path::Path;

/// The file the lift is about, at the worktree root.
pub(super) const TEST_MAP: &str = "nucleos.tests.yaml";

/// The new claims of the edit described by `tool`/`input` applied to `current`, or why it is not
/// purely additive. `root` is the run's worktree; `owned` its declared paths (an empty fence is not
/// a fence, so it never qualifies); `shared` the shared files `node_scope` also lets through.
pub(super) fn new_claims(
    tool: &str,
    input: &serde_json::Value,
    current: &str,
    root: &Path,
    owned: &[String],
    shared: &[String],
) -> Result<Vec<String>, String> {
    if owned.is_empty() {
        return Err("the run declares no paths, so there is no fence to claim inside".to_owned());
    }
    let after = apply(tool, input, current)
        .ok_or_else(|| "the edit cannot be applied to the current file unambiguously".to_owned())?;
    let added = additions(current, &after)?;
    if added.is_empty() {
        return Err("the edit adds no claim".to_owned());
    }
    for path in &added {
        claimable(path, root, owned, shared).map_err(|why| format!("`{path}`: {why}"))?;
    }
    Ok(added)
}

/// The file content after the tool call, or `None` when the input is ambiguous or not an edit.
fn apply(tool: &str, input: &serde_json::Value, current: &str) -> Option<String> {
    match tool {
        "Write" => Some(input.get("content")?.as_str()?.to_owned()),
        "Edit" => replace(current, input),
        "MultiEdit" => input
            .get("edits")?
            .as_array()?
            .iter()
            .try_fold(current.to_owned(), |text, edit| replace(&text, edit)),
        _ => None,
    }
}

fn replace(text: &str, edit: &serde_json::Value) -> Option<String> {
    let old = edit.get("old_string")?.as_str()?;
    let new = edit.get("new_string")?.as_str()?;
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

/// The paths `after` claims that `before` does not, or why the two differ by more than that.
fn additions(before: &str, after: &str) -> Result<Vec<String>, String> {
    let mut before = parse(before)?;
    let mut after = parse(after)?;
    let old = take_claims(&mut before)?;
    let new = take_claims(&mut after)?;
    if before != after {
        return Err("something besides the groups' `paths` lists changed".to_owned());
    }
    if old.keys().ne(new.keys()) {
        return Err("a group was added, removed or renamed".to_owned());
    }
    let mut added = Vec::new();
    for (group, kept) in &old {
        let now = &new[group];
        let mut next = 0;
        for path in now {
            if kept.get(next) == Some(path) {
                next += 1;
            } else {
                added.push(path.clone());
            }
        }
        if next != kept.len() {
            return Err(format!(
                "an existing entry of `{group}` was removed or moved"
            ));
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    if !added.iter().all(|path| seen.insert(path)) {
        return Err("a path is claimed twice".to_owned());
    }
    Ok(added)
}

fn parse(text: &str) -> Result<Value, String> {
    serde_yaml::from_str(text).map_err(|error| format!("not valid YAML: {error}"))
}

/// Removes every `tests.groups.<name>.paths` list from `doc` and returns them by group.
fn take_claims(doc: &mut Value) -> Result<BTreeMap<String, Vec<String>>, String> {
    let odd = || "the file does not have the `tests.groups.<name>.paths` shape".to_owned();
    let groups = doc
        .get_mut("tests")
        .and_then(|tests| tests.get_mut("groups"))
        .and_then(Value::as_mapping_mut)
        .ok_or_else(odd)?;
    let mut claims = BTreeMap::new();
    for (name, group) in groups.iter_mut() {
        let name = name.as_str().ok_or_else(odd)?.to_owned();
        let group = group.as_mapping_mut().ok_or_else(odd)?;
        let paths = group.remove("paths").ok_or_else(odd)?;
        let paths = paths
            .as_sequence()
            .ok_or_else(odd)?
            .iter()
            .map(|path| path.as_str().map(str::to_owned).ok_or_else(odd))
            .collect::<Result<Vec<_>, _>>()?;
        claims.insert(name, paths);
    }
    Ok(claims)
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
