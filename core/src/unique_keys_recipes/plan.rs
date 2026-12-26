//! PURE: which recipe applies to one set, and for `sequential` which files move where.

use std::collections::{BTreeMap, BTreeSet};

use regex::Regex;

use crate::unique_keys::{
    Applied, Collision, CollisionKind, Compare, FileEntry, Kind, UniqueKeySet, detect,
};

/// What was read about one set. Paths are repo-relative with `/`.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    /// The set's files on the base branch tip.
    pub base: Vec<FileEntry>,
    /// The set's files on the branch.
    pub branch: Vec<FileEntry>,
    /// The paths the branch added since it forked: the only ones that may ever be renamed.
    pub added: Vec<String>,
    /// What is applied somewhere (base, any tag, declared environments).
    pub applied: Applied,
    /// Declared environments that name no ref, so what they applied cannot be known.
    pub unreadable_environments: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rename {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Nothing,
    /// `graph`: run `command` in the branch's worktree, then re-run the gate.
    Merge {
        command: Vec<String>,
    },
    /// `sequential`: rename, show `warning`, and ask `unresolved` when a collision is left over.
    Renumber {
        renames: Vec<Rename>,
        warning: String,
        unresolved: Option<String>,
    },
    /// Ask the owner; no file changes.
    Decide {
        question: String,
    },
}

/// The instruction handed to the leaf that runs a graph merge.
pub fn merge_task(set: &UniqueKeySet, command: &[String]) -> String {
    format!(
        "The unique-key set `{}` has multiple heads. Run `{}` in this worktree and commit the merge \
         revision it creates. Edit no existing revision. The gate runs again afterwards.",
        set.name,
        command.join(" ")
    )
}

fn merge_command(tool: &str) -> Option<Vec<String>> {
    let words: &[&str] = match tool {
        "alembic" => &["alembic", "merge", "heads"],
        "django" => &[
            "python",
            "manage.py",
            "makemigrations",
            "--merge",
            "--noinput",
        ],
        _ => return None,
    };
    Some(words.iter().map(|w| (*w).to_owned()).collect())
}

fn question(set: &UniqueKeySet, collisions: &[Collision], why: &str) -> String {
    let mut lines: Vec<String> = collisions.iter().map(Collision::message).collect();
    lines.sort();
    lines.dedup();
    format!(
        "Key collision in `{}` that cannot be resolved automatically ({why}). No file was changed \
         for it. How should it be resolved?\n{}",
        set.name,
        lines.join("\n")
    )
}

/// The base name's key digits: where they sit in `path` and their value.
fn key_digits(re: &Regex, path: &str) -> Option<(std::ops::Range<usize>, Option<u64>)> {
    let start = path.rfind('/').map_or(0, |at| at + 1);
    let found = re.captures(&path[start..])?.get(1)?;
    let digits = found.as_str();
    let value = digits
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| digits.parse().ok())
        .flatten();
    Some((start + found.start()..start + found.end(), value))
}

/// PURE: the action for `set` given `facts`.
pub fn plan(set: &UniqueKeySet, facts: &Facts) -> Action {
    if set.kind == Kind::Timestamp {
        return Action::Nothing;
    }
    let collisions = detect(set, &facts.base, &facts.branch);
    if set.kind == Kind::Graph {
        if collisions.is_empty() {
            return Action::Nothing;
        }
        return match merge_command(&set.tool) {
            Some(command) => Action::Merge { command },
            None => Action::Decide {
                question: question(set, &collisions, "no known merge command for this tool"),
            },
        };
    }
    sequential(set, facts, ours(facts, collisions))
}

/// Drops the holes the branch has no part in: the base's old gaps are nobody's collision.
fn ours(facts: &Facts, mut collisions: Vec<Collision>) -> Vec<Collision> {
    collisions.retain(|c| {
        c.kind != CollisionKind::Gap || c.files.iter().any(|f| facts.added.contains(f))
    });
    collisions
}

fn sequential(set: &UniqueKeySet, facts: &Facts, collisions: Vec<Collision>) -> Action {
    let decide = |why: &str| Action::Decide {
        question: question(set, &collisions, why),
    };
    let Ok(re) = set.key_regex() else {
        return Action::Nothing;
    };
    let on_base: BTreeSet<&str> = facts.base.iter().map(|f| f.path.as_str()).collect();
    let candidates: BTreeSet<&str> = facts
        .branch
        .iter()
        .map(|f| f.path.as_str())
        .filter(|p| set.covers(p) && facts.added.iter().any(|a| a == p))
        .filter(|p| !on_base.contains(p) && !facts.applied.is_applied(p))
        .filter(|p| key_digits(&re, p).is_some())
        .collect();
    // A key applied somewhere else (a tag, an environment) is taken too, though no tree shows it.
    let reuses_applied: Vec<String> = candidates
        .iter()
        .filter_map(|p| {
            let value = key_digits(&re, p)?.1?;
            facts
                .applied
                .is_key_applied(&value.to_string())
                .then(|| (*p).to_owned())
        })
        .collect();
    if collisions.is_empty() && reuses_applied.is_empty() {
        return Action::Nothing;
    }
    let decide_for = |why: &str| {
        if collisions.is_empty() {
            Action::Decide {
                question: format!(
                    "{} Files reusing a key applied elsewhere: {}",
                    question(set, &collisions, why),
                    reuses_applied.join(", ")
                ),
            }
        } else {
            decide(why)
        }
    };
    if set.tool == "unknown" {
        return decide_for("unknown tool");
    }
    if set.compare != Compare::Numeric {
        return decide_for("only numeric keys can be renumbered");
    }
    // A collision no never-applied file is part of is not solved by moving one.
    let movable = !reuses_applied.is_empty()
        || collisions
            .iter()
            .any(|c| c.files.iter().any(|f| candidates.contains(f.as_str())));
    if !movable {
        return decide_for("only files already applied collide");
    }
    if !facts.unreadable_environments.is_empty() {
        return decide_for(&format!(
            "no ref to read for environment(s) {}",
            facts.unreadable_environments.join(", ")
        ));
    }

    let mut ordered: BTreeMap<(u64, &str), std::ops::Range<usize>> = BTreeMap::new();
    for &path in &candidates {
        match key_digits(&re, path) {
            Some((range, Some(value))) => ordered.insert((value, path), range),
            _ => return decide_for("a key is not a number"),
        };
    }
    let value_of = |path: &str| key_digits(&re, path).and_then(|(_, v)| v);
    // Keys that stay where they are: every other file, plus every key applied anywhere.
    let mut taken: BTreeSet<u64> = facts
        .base
        .iter()
        .chain(&facts.branch)
        .filter(|f| set.covers(&f.path) && !candidates.contains(f.path.as_str()))
        .filter_map(|f| value_of(&f.path))
        .collect();
    taken.extend(
        facts
            .applied
            .keys
            .iter()
            .filter_map(|k| k.parse::<u64>().ok()),
    );
    let mut next = facts
        .base
        .iter()
        .filter(|f| set.covers(&f.path))
        .filter_map(|f| value_of(&f.path))
        .max()
        .unwrap_or(0);
    let mut renames = Vec::new();
    for ((_, path), range) in ordered {
        loop {
            next += 1;
            if !taken.contains(&next) {
                break;
            }
        }
        let width = range.len();
        let key = format!("{next:0width$}");
        // A zero-padded key that outgrows its width would sort out of order.
        if key.len() > width && path[range.clone()].starts_with('0') {
            return decide_for("the next key does not fit the padded width");
        }
        let to = format!("{}{key}{}", &path[..range.start], &path[range.end..]);
        if to != path {
            renames.push(Rename {
                from: path.to_owned(),
                to,
            });
        }
    }
    if renames.is_empty() {
        return decide_for("only files already applied collide");
    }

    let after: Vec<FileEntry> = facts
        .branch
        .iter()
        .map(|file| match renames.iter().find(|r| r.from == file.path) {
            Some(r) => FileEntry::new(r.to.clone()),
            None => file.clone(),
        })
        .collect();
    let renamed = Facts {
        added: renames.iter().map(|r| r.to.clone()).collect(),
        ..Facts::default()
    };
    let left = ours(&renamed, detect(set, &facts.base, &after));
    let unresolved = (!left.is_empty()).then(|| question(set, &left, "left after renumbering"));
    let moved: Vec<String> = renames
        .iter()
        .map(|r| format!("{} -> {}", r.from, r.to))
        .collect();
    let warning = format!(
        "warning: renumbered {} in `{}`. If one of them was applied to a database that no tag or \
         declared environment records, sqlx and Flyway will refuse it (VersionMissing, checksum \
         mismatch). References to the old names are not rewritten.",
        moved.join(", "),
        set.name
    );
    Action::Renumber {
        renames,
        warning,
        unresolved,
    }
}
