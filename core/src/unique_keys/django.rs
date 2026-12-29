//! Minimal Django reader: the `dependencies` and `replaces` lists of one migration file, and the
//! heads of each app.

use std::collections::{BTreeMap, BTreeSet};

use super::alembic::assignment;

/// `(app label, migration name)`, as written in a migration file.
type Node = (String, String);

/// What one file declares.
#[derive(Debug, Default)]
struct Migration {
    dependencies: Vec<Node>,
    /// The migrations a squash stands in for.
    replaces: Vec<Node>,
}

/// PURE: a file with no `class Migration` is not a migration.
fn parse(text: &str) -> Option<Migration> {
    let mut found = Migration::default();
    let mut is_migration = false;
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let end = start + line.len();
        let code = line.trim_start();
        is_migration |= code.starts_with("class Migration");
        // The list may span lines, so it is read from here to its closing bracket.
        if let Some(rhs) = assignment(code, "dependencies") {
            found.dependencies = pairs(&text[end - rhs.len()..]);
        } else if let Some(rhs) = assignment(code, "replaces") {
            found.replaces = pairs(&text[end - rhs.len()..]);
        }
        start = end;
    }
    is_migration.then_some(found)
}

/// The `("app", "name")` tuples of the bracketed literal `text` starts with. Other entries, such as
/// `swappable_dependency(...)`, name no migration of the app and are skipped.
fn pairs(text: &str) -> Vec<Node> {
    let mut out = Vec::new();
    let mut open: Vec<Vec<String>> = Vec::new();
    let mut chars = text.trim_start().chars();
    while let Some(c) = chars.next() {
        match c {
            '[' | '(' | '{' => open.push(Vec::new()),
            ']' | ')' | '}' => {
                if let Some(strings) = open.pop()
                    && c == ')'
                    && let Ok([app, name]) = <[String; 2]>::try_from(strings)
                {
                    out.push((app, name));
                }
            }
            '#' => {
                chars.by_ref().find(|&d| d == '\n');
            }
            '\'' | '"' => {
                let value = chars.by_ref().take_while(|&d| d != c).collect();
                if let Some(strings) = open.last_mut() {
                    strings.push(value);
                }
            }
            _ => {}
        }
        // Past the closing bracket, or the value was no literal at all.
        if open.is_empty() {
            break;
        }
    }
    out
}

/// PURE: for every app with more than one head, the `(app.name, path)` of each head. `files` are
/// `(path, content)`; an app is one directory of migrations, named after that directory's parent.
pub(super) fn split_apps<'a>(
    files: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<Vec<(String, &'a str)>> {
    let mut apps: BTreeMap<&str, BTreeMap<&str, (&str, Migration)>> = BTreeMap::new();
    for (path, content) in files {
        let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
        if let Some(migration) = parse(content) {
            let name = file.strip_suffix(".py").unwrap_or(file);
            apps.entry(dir).or_default().insert(name, (path, migration));
        }
    }
    apps.into_iter()
        .filter_map(|(dir, migrations)| {
            let owner = dir.rsplit_once('/').map_or("", |(owner, _)| owner);
            let app = owner.rsplit('/').next().unwrap_or(owner);
            let heads = heads(app, &migrations);
            (heads.len() > 1).then(|| {
                heads
                    .into_iter()
                    .map(|(name, path)| (format!("{app}.{name}"), path))
                    .collect()
            })
        })
        .collect()
}

/// The `(name, path)` of the migrations of one app that no other one of it depends on. Only
/// dependencies inside the app count, as in Django's own conflict check.
fn heads<'a>(
    app: &str,
    migrations: &BTreeMap<&'a str, (&'a str, Migration)>,
) -> Vec<(&'a str, &'a str)> {
    let known = |name: &str| migrations.contains_key(name);
    // An `AppConfig.label` may differ from the directory: then no dependency carries the
    // directory's name, and a name found in the directory is taken as the app's own.
    let by_dir = migrations
        .values()
        .flat_map(|(_, m)| &m.dependencies)
        .any(|(label, name)| label == app && known(name));
    let own = |label: &str| !by_dir || label == app;

    let mut replaced_by: BTreeMap<&str, &str> = BTreeMap::new();
    for (&squash, (_, m)) in migrations {
        for (label, name) in &m.replaces {
            if own(label) && name != squash {
                replaced_by.insert(name, squash);
            }
        }
    }
    let mut parents = BTreeSet::new();
    for (&child, (_, m)) in migrations {
        if replaced_by.contains_key(child) {
            continue;
        }
        for (label, name) in &m.dependencies {
            if !own(label) {
                continue;
            }
            // A dependency on a squashed migration is one on its squash; bounded against a cycle.
            let mut parent = name.as_str();
            for _ in 0..replaced_by.len() {
                match replaced_by.get(parent) {
                    Some(&next) => parent = next,
                    None => break,
                }
            }
            if parent != child {
                parents.insert(parent);
            }
        }
    }
    migrations
        .iter()
        .filter(|(name, _)| !replaced_by.contains_key(*name) && !parents.contains(*name))
        .map(|(&name, &(path, _))| (name, path))
        .collect()
}
