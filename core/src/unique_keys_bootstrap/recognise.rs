//! Per-tool recognition: from a repository listing to proposed sets.

use std::collections::BTreeSet;

use regex::Regex;

use super::scan::{Repo, base, join, parent};
use super::{Proposal, ProposedSet, Recommendation};
use crate::unique_keys::{Compare, Kind, UniqueKeySet, alembic};

const NUMBERED: &str = r"^(\d+)_";
/// Alembic ids are not ordered; the key only labels the file.
const ALEMBIC_KEY: &str = r"^([0-9A-Za-z]+)_";
const FLYWAY: &str = r"^V([0-9]+(?:[._][0-9]+)*)__";
/// A key this long is a date or an epoch, not a counter.
const TIMESTAMP_DIGITS: usize = 8;

/// One recognised directory, before it is turned into a set.
struct Found {
    tool: &'static str,
    dir: String,
    paths: Vec<String>,
    key: &'static str,
    compare: Compare,
    kind: Kind,
    warnings: Vec<String>,
}

pub(super) fn recognise(repo: &Repo) -> Proposal {
    let mut found = Vec::new();
    let mut notes = Vec::new();
    let mut prisma_dirs = BTreeSet::new();
    for (dir, names) in &repo.dirs {
        rails(dir, names, &mut found);
        flyway(dir, names, &mut found);
        alembic_dir(repo, dir, names, &mut found);
        django(repo, dir, names, &mut found);
        sql(repo, dir, names, &mut found, &mut notes);
        if let Some(migrations) = prisma_migration(repo, dir, names) {
            prisma_dirs.insert(migrations);
        }
    }
    for dir in prisma_dirs {
        found.push(Found {
            tool: "prisma",
            paths: vec![join(&dir, "*/migration.sql")],
            dir,
            key: NUMBERED,
            compare: Compare::Numeric,
            kind: Kind::Timestamp,
            warnings: vec![
                "the id is in the directory name and the detector reads keys from file names, so \
                 it cannot check this set yet"
                    .to_owned(),
            ],
        });
    }
    let single = found.len() == 1;
    let files: Vec<String> = repo.files().collect();
    let sets = found
        .into_iter()
        .map(|f| propose_set(f, single, &files))
        .collect();
    Proposal { sets, notes }
}

fn propose_set(found: Found, single: bool, files: &[String]) -> ProposedSet {
    let name = if single {
        "migrations".to_owned()
    } else {
        let dir = if found.dir.is_empty() {
            "."
        } else {
            &found.dir
        };
        format!("{}:{dir}", found.tool)
    };
    let set = UniqueKeySet {
        name,
        paths: found.paths,
        key: found.key.to_owned(),
        compare: found.compare,
        kind: found.kind,
        tool: found.tool.to_owned(),
        environments: Vec::new(),
    };
    let re = set.key_regex().ok();
    let matched: Vec<String> = files
        .iter()
        .filter(|f| set.covers(f))
        // Prisma's files are all `migration.sql`; its key is one level up.
        .filter(|f| found.tool == "prisma" || re.as_ref().is_some_and(|r| r.is_match(base(f))))
        .cloned()
        .collect();
    let recommendation = recommendation(&set, &found.dir, matched.len());
    ProposedSet {
        set,
        matched,
        recommendation,
        warnings: found.warnings,
    }
}

fn recommendation(set: &UniqueKeySet, dir: &str, count: usize) -> Option<Recommendation> {
    let dir = if dir.is_empty() { "." } else { dir };
    let how = match set.tool.as_str() {
        "rails" => {
            "`rails generate migration` with `timestamped_migrations` on (the default)".to_owned()
        }
        "prisma" => "`prisma migrate dev`, which already stamps each migration".to_owned(),
        "golang-migrate" => format!(
            "`migrate create -ext sql -dir {dir} <name>` without `-seq`; golang-migrate never runs \
             a version lower than the one already applied, so re-stamp a file that merges late"
        ),
        "sqlx" => "`sqlx migrate add --timestamp <name>`".to_owned(),
        "goose" => "`goose create <name> sql` without `-s`; a migration that merges late needs \
                    `-allow-missing`"
            .to_owned(),
        "flyway" => "`V<yyyyMMddHHmmss>__<name>.sql` for new files; a migration that merges late \
                     needs `outOfOrder=true`"
            .to_owned(),
        _ => return None,
    };
    Some(match set.kind {
        Kind::Sequential => Recommendation {
            suggestion: format!(
                "for NEW migrations only, consider timestamp ids: {how}. Existing files keep \
                 their names; nothing is changed by this proposal."
            ),
            cost_of_staying_sequential: Some(format!(
                "two branches that each take the next number after these {count} file(s) collide \
                 on merge; the gate fails and one has to be renumbered, or, if it was already \
                 applied anywhere, the owner has to decide."
            )),
        },
        Kind::Timestamp => Recommendation {
            suggestion: format!("keep timestamp ids: {how}."),
            cost_of_staying_sequential: None,
        },
        Kind::Graph => return None,
    })
}

fn is_timestamp(key: &str) -> bool {
    key.len() >= TIMESTAMP_DIGITS && key.bytes().all(|b| b.is_ascii_digit())
}

/// Timestamp as soon as one file is stamped: a sequential set would report the jump from the old
/// counters to the first timestamp as a gap.
fn kind_of(keys: &[&str], warnings: &mut Vec<String>) -> Kind {
    let stamped = keys.iter().filter(|k| is_timestamp(k)).count();
    if stamped == 0 {
        return Kind::Sequential;
    }
    if stamped < keys.len() {
        warnings.push(format!(
            "mixed naming: {stamped} timestamp id(s) and {} counter id(s); read as timestamp",
            keys.len() - stamped
        ));
    }
    Kind::Timestamp
}

/// The first capture of `pattern` in each matching name.
fn keys<'a>(names: impl IntoIterator<Item = &'a String>, pattern: &str) -> Vec<&'a str> {
    let Ok(re) = Regex::new(pattern) else {
        return Vec::new();
    };
    names
        .into_iter()
        .filter_map(|n| Some(re.captures(n)?.get(1)?.as_str()))
        .collect()
}

fn numbered<'a>(names: &'a [String], suffix: &str) -> Vec<&'a String> {
    names
        .iter()
        .filter(|n| n.ends_with(suffix) && !keys([*n], NUMBERED).is_empty())
        .collect()
}

fn rails(dir: &str, names: &[String], found: &mut Vec<Found>) {
    if dir != "db/migrate" && !dir.ends_with("/db/migrate") {
        return;
    }
    let files = numbered(names, ".rb");
    if files.is_empty() {
        return;
    }
    let mut warnings = Vec::new();
    let kind = kind_of(&keys(files, NUMBERED), &mut warnings);
    found.push(Found {
        tool: "rails",
        dir: dir.to_owned(),
        paths: vec![join(dir, "*.rb")],
        key: NUMBERED,
        compare: Compare::Numeric,
        kind,
        warnings,
    });
}

fn flyway(dir: &str, names: &[String], found: &mut Vec<Found>) {
    let versions = keys(names.iter().filter(|n| n.ends_with(".sql")), FLYWAY);
    if versions.is_empty() {
        return;
    }
    let plain = versions
        .iter()
        .all(|v| v.bytes().all(|b| b.is_ascii_digit()));
    let mut warnings = Vec::new();
    let kind = kind_of(&versions, &mut warnings);
    found.push(Found {
        tool: "flyway",
        dir: dir.to_owned(),
        paths: vec![join(dir, "V*.sql")],
        key: FLYWAY,
        compare: if plain {
            Compare::Numeric
        } else {
            Compare::String
        },
        kind,
        warnings,
    });
}

fn alembic_dir(repo: &Repo, dir: &str, names: &[String], found: &mut Vec<Found>) {
    if base(dir) != "versions" {
        return;
    }
    let is_revision = names.iter().filter(|n| n.ends_with(".py")).any(|n| {
        let text = repo.text(dir, n);
        alembic::parse(&text).is_some() && text.contains("down_revision")
    });
    if is_revision {
        found.push(Found {
            tool: "alembic",
            dir: dir.to_owned(),
            paths: vec![join(dir, "*.py")],
            key: ALEMBIC_KEY,
            compare: Compare::String,
            kind: Kind::Graph,
            warnings: Vec::new(),
        });
    }
}

/// One set per app: each app has its own graph.
fn django(repo: &Repo, dir: &str, names: &[String], found: &mut Vec<Found>) {
    if base(dir) != "migrations" {
        return;
    }
    let is_django = numbered(names, ".py")
        .iter()
        .any(|n| repo.text(dir, n).contains("migrations.Migration"));
    if is_django {
        found.push(Found {
            tool: "django",
            dir: dir.to_owned(),
            paths: vec![join(dir, "*.py")],
            key: NUMBERED,
            compare: Compare::Numeric,
            kind: Kind::Graph,
            warnings: vec![
                "the detector's graph reader only parses Alembic revisions, so it cannot check \
                 this set yet"
                    .to_owned(),
            ],
        });
    }
}

/// goose, golang-migrate and sqlx all use `<number>_<name>.sql`; content and manifests tell them
/// apart.
fn sql(repo: &Repo, dir: &str, names: &[String], found: &mut Vec<Found>, notes: &mut Vec<String>) {
    let sql = numbered(names, ".sql");
    let go: Vec<&String> = numbered(names, ".go")
        .into_iter()
        .filter(|n| !n.ends_with("_test.go"))
        .filter(|n| repo.text(dir, n).contains("goose.AddMigration"))
        .collect();
    let goose = !go.is_empty() || sql.iter().any(|n| repo.text(dir, n).contains("+goose Up"));
    let mut warnings = Vec::new();
    let (tool, paths, files) = if goose {
        let mut paths = Vec::new();
        if !sql.is_empty() {
            paths.push(join(dir, "*.sql"));
        }
        if !go.is_empty() {
            paths.push(join(dir, "*.go"));
        }
        (
            "goose",
            paths,
            sql.into_iter().chain(go).collect::<Vec<_>>(),
        )
    } else {
        if sql.is_empty() {
            return;
        }
        let up: Vec<&String> = sql
            .iter()
            .copied()
            .filter(|n| n.ends_with(".up.sql"))
            .collect();
        let tool = match manifest(repo, dir) {
            Some(tool) => tool,
            None if !up.is_empty() => {
                warnings.push(
                    "recognised by the `.up.sql` naming alone; no go.mod or sqlx dependency found"
                        .to_owned(),
                );
                "golang-migrate"
            }
            None => "",
        };
        if tool.is_empty() || (tool == "golang-migrate" && up.is_empty()) {
            notes.push(format!(
                "`{}` has numbered .sql files but no recognised tool; nothing proposed for it",
                if dir.is_empty() { "." } else { dir }
            ));
            return;
        }
        // Up and down files share a key, so only the up side is one of the set's files.
        if up.is_empty() {
            (tool, vec![join(dir, "*.sql")], sql)
        } else {
            let left_out = sql
                .iter()
                .filter(|n| !n.ends_with(".up.sql") && !n.ends_with(".down.sql"))
                .count();
            if left_out > 0 {
                warnings.push(format!(
                    "{left_out} file(s) without `.up.sql` are outside this set"
                ));
            }
            (tool, vec![join(dir, "*.up.sql")], up)
        }
    };
    let kind = kind_of(&keys(files, NUMBERED), &mut warnings);
    found.push(Found {
        tool,
        dir: dir.to_owned(),
        paths,
        key: NUMBERED,
        compare: Compare::Numeric,
        kind,
        warnings,
    });
}

/// The tool named by the nearest ancestor manifest: a `Cargo.toml` depending on sqlx, or a `go.mod`.
fn manifest(repo: &Repo, dir: &str) -> Option<&'static str> {
    let mut at = Some(dir);
    while let Some(current) = at {
        if repo.has(current, "Cargo.toml") && repo.text(current, "Cargo.toml").contains("sqlx") {
            return Some("sqlx");
        }
        if repo.has(current, "go.mod") {
            return Some("golang-migrate");
        }
        at = parent(current);
    }
    None
}

/// For `<migrations>/<14 digits>_<name>/migration.sql`, the `<migrations>` directory.
fn prisma_migration(repo: &Repo, dir: &str, names: &[String]) -> Option<String> {
    let id = base(dir).split_once('_')?.0;
    if id.len() != 14 || !is_timestamp(id) || !names.iter().any(|n| n == "migration.sql") {
        return None;
    }
    let migrations = parent(dir)?;
    if base(migrations) != "migrations" {
        return None;
    }
    let owner = parent(migrations)?;
    (base(owner) == "prisma"
        || repo.has(owner, "schema.prisma")
        || repo.has(migrations, "migration_lock.toml"))
    .then(|| migrations.to_owned())
}
