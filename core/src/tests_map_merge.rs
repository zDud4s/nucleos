//! Three-way classifier for a merge conflict in the test map (`nucleos.tests.yaml`): **pure**, no
//! git and no state. Given the merge base and both sides it says whether the two sides only
//! *added* (new groups, new list entries, new keys) and, if so, produces the union; otherwise it
//! lists why an owner must look. [`verify_additions`] is the one step that touches the file
//! system, run by the caller over the merged result.
//!
//! The merged text is always rendered by one serializer ([`render`]) with a stable order (base
//! keys in base order, then the new keys of `ours`, then those of `theirs`; lists the same), so
//! `classify(base, m, m)` returns `m` again.

use serde_yaml::{Mapping, Value};
use std::path::Path;

#[cfg(test)]
mod tests;

/// Placeholder for a side of a one-line diff that has no value.
const ABSENT: &str = "<absent>";
/// Longest rendering of a value inside a one-line diff.
const DIFF_VALUE_MAX: usize = 160;

/// Why a merge needs the owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasonKind {
    /// One of the three texts is not valid YAML.
    Unparseable,
    /// A side removed a key, group, path, read or command that the base had.
    Removed,
    /// A value that the base had is different on a side.
    Changed,
    /// Both sides added the same key with different content.
    KeyCollision,
    /// A new group claims a path that does not exist, or has no command.
    UnverifiedAddition,
}

impl ReasonKind {
    /// The kind as written in logs and the feed.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unparseable => "unparseable",
            Self::Removed => "removed",
            Self::Changed => "changed",
            Self::KeyCollision => "key_collision",
            Self::UnverifiedAddition => "unverified_addition",
        }
    }
}

/// One thing that stops the automatic resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reason {
    pub kind: ReasonKind,
    /// Where it is, as `group.key` (the `tests.groups.` prefix is dropped).
    pub path: String,
    /// `before -> after`, one line.
    pub diff: String,
}

impl Reason {
    /// The owner-facing line: `group.key: before -> after`.
    pub fn line(&self) -> String {
        format!("{}: {}", self.path, self.diff)
    }
}

/// Something one side added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The group name for a new group, otherwise `path+item` for a list entry or the key path.
    pub label: String,
    /// Files the addition claims (the `paths` of a new group, or the added list entry).
    pub claims: Vec<String>,
    /// Whether the entry is a whole new group.
    pub new_group: bool,
}

/// What [`classify`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    AdditionOnly {
        merged: String,
        from_ours: Vec<Entry>,
        from_theirs: Vec<Entry>,
        /// The merged text has lost comments that a side had.
        comments_dropped: bool,
    },
    NeedsOwner {
        reasons: Vec<Reason>,
    },
}

#[derive(Clone, Copy)]
enum Side {
    Ours,
    Theirs,
}

#[derive(Default)]
struct Walk {
    reasons: Vec<Reason>,
    ours: Vec<Entry>,
    theirs: Vec<Entry>,
}

/// Classifies the merge of `ours` and `theirs` over `base` (the merge base).
pub fn classify(base: &str, ours: &str, theirs: &str) -> Verdict {
    let mut reasons = Vec::new();
    let mut parsed = Vec::new();
    for (name, text) in [("base", base), ("ours", ours), ("theirs", theirs)] {
        match serde_yaml::from_str::<Value>(text) {
            Ok(value) => parsed.push(value),
            Err(error) => reasons.push(Reason {
                kind: ReasonKind::Unparseable,
                path: name.to_owned(),
                diff: format!(
                    "{ABSENT} -> {}",
                    error.to_string().lines().next().unwrap_or_default()
                ),
            }),
        }
    }
    let [base_value, ours_value, theirs_value] = <[Value; 3]>::try_from(parsed).unwrap_or_default();
    if !reasons.is_empty() {
        return Verdict::NeedsOwner { reasons };
    }
    // An empty or missing base is an empty map: everything on a side is then an addition.
    let base_value = if base_value.is_null() {
        Value::Mapping(Mapping::new())
    } else {
        base_value
    };
    let mut walk = Walk::default();
    let merged = walk.merge(&mut Vec::new(), &base_value, &ours_value, &theirs_value);
    if !walk.reasons.is_empty() {
        return Verdict::NeedsOwner {
            reasons: walk.reasons,
        };
    }
    let (merged, comments_dropped) = if ours_value == theirs_value {
        // Same content: keep the text of `ours`; only comments of `theirs` can be lost.
        let kept = comment_lines(ours);
        let lost = comment_lines(theirs)
            .iter()
            .any(|line| !kept.contains(line));
        (ours.to_owned(), lost)
    } else {
        let any_comment = [base, ours, theirs]
            .iter()
            .any(|text| !comment_lines(text).is_empty());
        (render(&merged), any_comment)
    };
    Verdict::AdditionOnly {
        merged,
        from_ours: walk.ours,
        from_theirs: walk.theirs,
        comments_dropped,
    }
}

/// The single serializer of a merged map.
fn render(value: &Value) -> String {
    serde_yaml::to_string(value).unwrap_or_default()
}

fn comment_lines(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim)
        .filter(|line| line.starts_with('#'))
        .collect()
}

impl Walk {
    fn merge(
        &mut self,
        path: &mut Vec<String>,
        base: &Value,
        ours: &Value,
        theirs: &Value,
    ) -> Value {
        match base {
            Value::Mapping(base_map) => match (ours.as_mapping(), theirs.as_mapping()) {
                (Some(o), Some(t)) => self.merge_maps(path, base_map, o, t),
                _ => {
                    self.expect_same(path, base, ours);
                    self.expect_same(path, base, theirs);
                    base.clone()
                }
            },
            Value::Sequence(base_seq) => match (ours.as_sequence(), theirs.as_sequence()) {
                (Some(o), Some(t)) => self.merge_lists(path, base_seq, o, t),
                _ => {
                    self.expect_same(path, base, ours);
                    self.expect_same(path, base, theirs);
                    base.clone()
                }
            },
            _ => {
                self.expect_same(path, base, ours);
                self.expect_same(path, base, theirs);
                base.clone()
            }
        }
    }

    /// A scalar (or a node whose type changed) must be what the base has.
    fn expect_same(&mut self, path: &[String], base: &Value, side: &Value) {
        if base != side {
            self.reasons.push(Reason {
                kind: ReasonKind::Changed,
                path: display(path),
                diff: format!("{} -> {}", compact(base), compact(side)),
            });
        }
    }

    fn merge_maps(
        &mut self,
        path: &mut Vec<String>,
        base: &Mapping,
        ours: &Mapping,
        theirs: &Mapping,
    ) -> Value {
        let mut out = Mapping::new();
        for (key, base_value) in base {
            path.push(key_name(key));
            match (ours.get(key), theirs.get(key)) {
                (Some(o), Some(t)) => {
                    let merged = self.merge(path, base_value, o, t);
                    out.insert(key.clone(), merged);
                }
                (o, t) => {
                    for side in [o, t] {
                        if side.is_none() {
                            self.removed(path, base_value);
                        }
                    }
                    out.insert(key.clone(), base_value.clone());
                }
            }
            path.pop();
        }
        for (key, value) in ours.iter().filter(|(key, _)| !base.contains_key(*key)) {
            path.push(key_name(key));
            match theirs.get(key) {
                Some(other) if other != value => self.reasons.push(Reason {
                    kind: ReasonKind::KeyCollision,
                    path: display(path),
                    diff: format!("{} -> {}", compact(value), compact(other)),
                }),
                _ => {}
            }
            self.added_key(Side::Ours, path, value);
            out.insert(key.clone(), value.clone());
            path.pop();
        }
        for (key, value) in theirs
            .iter()
            .filter(|(key, _)| !base.contains_key(*key) && !ours.contains_key(*key))
        {
            path.push(key_name(key));
            self.added_key(Side::Theirs, path, value);
            out.insert(key.clone(), value.clone());
            path.pop();
        }
        Value::Mapping(out)
    }

    fn merge_lists(
        &mut self,
        path: &mut [String],
        base: &[Value],
        ours: &[Value],
        theirs: &[Value],
    ) -> Value {
        for side in [ours, theirs] {
            for entry in base.iter().filter(|entry| !side.contains(entry)) {
                self.removed(path, entry);
            }
        }
        let mut out = base.to_vec();
        for (side, entries) in [(Side::Ours, ours), (Side::Theirs, theirs)] {
            for entry in entries {
                if !out.contains(entry) {
                    self.added_item(side, path, entry);
                    out.push(entry.clone());
                }
            }
        }
        Value::Sequence(out)
    }

    fn removed(&mut self, path: &[String], before: &Value) {
        self.reasons.push(Reason {
            kind: ReasonKind::Removed,
            path: display(path),
            diff: format!("{} -> {ABSENT}", compact(before)),
        });
    }

    fn added_key(&mut self, side: Side, path: &[String], value: &Value) {
        let in_groups = path.len() == 3 && path[0] == "tests" && path[1] == "groups";
        let entry = if in_groups {
            Entry {
                label: path[2].clone(),
                claims: claims_of_group(value),
                new_group: true,
            }
        } else {
            Entry {
                label: display(path),
                claims: Vec::new(),
                new_group: false,
            }
        };
        self.push(side, entry);
    }

    fn added_item(&mut self, side: Side, path: &[String], item: &Value) {
        let claiming = path
            .last()
            .is_some_and(|last| last == "paths" || last == "no_test");
        let claims = match item.as_str() {
            Some(file) if claiming => vec![file.to_owned()],
            _ => Vec::new(),
        };
        self.push(
            side,
            Entry {
                label: format!("{}+{}", display(path), compact(item).trim_matches('"')),
                claims,
                new_group: false,
            },
        );
    }

    fn push(&mut self, side: Side, entry: Entry) {
        match side {
            Side::Ours => self.ours.push(entry),
            Side::Theirs => self.theirs.push(entry),
        }
    }
}

fn claims_of_group(group: &Value) -> Vec<String> {
    group
        .get("paths")
        .and_then(Value::as_sequence)
        .map(|paths| {
            paths
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn key_name(key: &Value) -> String {
    key.as_str().map_or_else(|| compact(key), str::to_owned)
}

/// `group.key` for a path under `tests.groups`, `key` for one under `tests`.
fn display(path: &[String]) -> String {
    let path = path.strip_prefix(&["tests".to_owned()]).unwrap_or(path);
    let path = path.strip_prefix(&["groups".to_owned()]).unwrap_or(path);
    if path.is_empty() {
        "<root>".to_owned()
    } else {
        path.join(".")
    }
}

/// A value on one line, cut at [`DIFF_VALUE_MAX`] characters.
fn compact(value: &Value) -> String {
    let text = serde_json::to_string(value).unwrap_or_default();
    if text.chars().count() > DIFF_VALUE_MAX {
        let cut: String = text.chars().take(DIFF_VALUE_MAX).collect();
        format!("{cut}...")
    } else {
        text
    }
}

/// Checks what the sides added against the tree at `root` (the merge result): every path a new
/// group or list entry claims exists (a glob counts when its literal directory does), and a new
/// group has a command. Failing demotes the verdict to `NeedsOwner(unverified_addition)`.
pub fn verify_additions(verdict: &Verdict, root: &Path) -> Result<(), Vec<Reason>> {
    let Verdict::AdditionOnly {
        merged,
        from_ours,
        from_theirs,
        ..
    } = verdict
    else {
        return Ok(());
    };
    let merged: Value = serde_yaml::from_str(merged).unwrap_or_default();
    let mut reasons = Vec::new();
    for entry in from_ours.iter().chain(from_theirs) {
        let target = if entry.new_group {
            format!("{}.paths", entry.label)
        } else {
            entry.label.split('+').next().unwrap_or_default().to_owned()
        };
        for claim in entry
            .claims
            .iter()
            .filter(|claim| !claim_exists(root, claim))
        {
            reasons.push(Reason {
                kind: ReasonKind::UnverifiedAddition,
                path: target.clone(),
                diff: format!("{ABSENT} -> {claim} (no such path)"),
            });
        }
        if entry.new_group {
            let command = merged
                .get("tests")
                .and_then(|tests| tests.get("groups"))
                .and_then(|groups| groups.get(entry.label.as_str()))
                .and_then(|group| group.get("command"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if command.trim().is_empty() {
                reasons.push(Reason {
                    kind: ReasonKind::UnverifiedAddition,
                    path: format!("{}.command", entry.label),
                    diff: format!("{ABSENT} -> {ABSENT} (new group without a command)"),
                });
            }
        }
    }
    if reasons.is_empty() {
        Ok(())
    } else {
        Err(reasons)
    }
}

fn claim_exists(root: &Path, claim: &str) -> bool {
    match claim.find(['*', '?', '[']) {
        None => root.join(claim).exists(),
        Some(at) => {
            let literal = &claim[..at];
            match literal.rfind('/') {
                Some(slash) => root.join(&literal[..slash]).exists(),
                None => true,
            }
        }
    }
}

/// The audit text of an automatic resolution, one `(side name, additions)` pair per side in the
/// order given: `auto-resolved: +a, +b (master); +c (branch)`. Sides with nothing are left out.
pub fn audit_summary(sides: &[(&str, &[Entry])]) -> String {
    let parts: Vec<String> = sides
        .iter()
        .filter(|(_, entries)| !entries.is_empty())
        .map(|(name, entries)| {
            let added: Vec<String> = entries.iter().map(|e| format!("+{}", e.label)).collect();
            format!("{} ({name})", added.join(", "))
        })
        .collect();
    if parts.is_empty() {
        "auto-resolved: no additions".to_owned()
    } else {
        format!("auto-resolved: {}", parts.join("; "))
    }
}

impl Verdict {
    /// The audit text of an `AdditionOnly` verdict, the incoming side (`theirs`) first; `None`
    /// for `NeedsOwner`.
    pub fn audit_summary(&self, ours_name: &str, theirs_name: &str) -> Option<String> {
        match self {
            Self::AdditionOnly {
                from_ours,
                from_theirs,
                ..
            } => Some(audit_summary(&[
                (theirs_name, from_theirs),
                (ours_name, from_ours),
            ])),
            Self::NeedsOwner { .. } => None,
        }
    }
}

/// The owner-facing diff, one `group.key: before -> after` line per reason.
pub fn owner_lines(reasons: &[Reason]) -> Vec<String> {
    reasons.iter().map(Reason::line).collect()
}

/// [`owner_lines`] joined by newlines.
pub fn owner_diff(reasons: &[Reason]) -> String {
    owner_lines(reasons).join("\n")
}
