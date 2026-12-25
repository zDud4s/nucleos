//! Guard: no two files in `core/migrations/` share a numeric version.
//!
//! Two branches can each add `0305_*.sql`; git merges them cleanly (different file names) and then
//! sqlx fails every DB test with an opaque error. This test fails first, naming the files. The
//! prefix is the legacy 4-digit number (`0305`) or a 14-digit UTC timestamp id
//! (`20261221103005`, from `scripts/new-migration.py`); versions compare as numbers, so `0427` and
//! `427` collide. It reads only file names, so it needs no database.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

/// The numeric prefix of a migration file name (`0305_x.sql` -> `305`), if it has one.
fn prefix(name: &str) -> Option<u64> {
    let digits: String = name.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() || !name.ends_with(".sql") {
        return None;
    }
    digits.parse().ok()
}

/// Appended to every message that names the script, which an unattended run may not run.
const UNATTENDED_FALLBACK: &str = "An unattended run is refused that script: there, create core/migrations/<id>_<name>.sql \
    with the Write tool, where <id> is the output of `date -u +%Y%m%d%H%M%S` (never guessed, \
    hand-typed or max+1) that no existing migration uses, and <name> is snake_case.";

/// One message per prefix shared by two or more names.
fn collisions(names: &[String]) -> Vec<String> {
    let mut by_prefix: BTreeMap<u64, Vec<&str>> = BTreeMap::new();
    for name in names {
        if let Some(p) = prefix(name) {
            by_prefix.entry(p).or_default().push(name);
        }
    }
    by_prefix
        .into_iter()
        .filter(|(_, files)| files.len() > 1)
        .map(|(p, files)| {
            format!(
                "migration number {p:04} is used by {}; rename one with a fresh id: create it with python scripts/new-migration.py <name>. {UNATTENDED_FALLBACK}",
                files.join(", ")
            )
        })
        .collect()
}

/// The highest legacy 4-digit migration number; the numbering is frozen here.
const LEGACY_MAX: u64 = 430;

/// One message per file with a 4-digit prefix above `LEGACY_MAX`.
fn above_legacy(names: &[String]) -> Vec<String> {
    names
        .iter()
        .filter(|name| {
            let digits = name.chars().take_while(char::is_ascii_digit).count();
            digits == 4 && prefix(name).is_some_and(|p| p > LEGACY_MAX)
        })
        .map(|name| {
            format!(
                "{name} uses the retired 4-digit numbering (frozen at {LEGACY_MAX:04}); create it with python scripts/new-migration.py <name>. {UNATTENDED_FALLBACK}"
            )
        })
        .collect()
}

fn migrations_dir() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    cwd.ancestors()
        .map(|a| a.join("migrations"))
        .find(|d| d.is_dir())
}

#[test]
fn collisions_name_the_files_and_the_generator() {
    let names: Vec<String> = [
        "0304_a.sql",
        "0305_decision_answered_obsolete.sql",
        "0305_proposal_culprit.sql",
    ]
    .map(String::from)
    .to_vec();
    let found = collisions(&names);
    assert_eq!(found.len(), 1);
    assert!(found[0].contains("0305_decision_answered_obsolete.sql"));
    assert!(found[0].contains("0305_proposal_culprit.sql"));
    assert!(found[0].contains("python scripts/new-migration.py <name>"));
}

#[test]
fn timestamp_ids_are_read_and_compared_as_numbers() {
    let distinct = ["0428_a.sql", "20261221103005_b.sql", "20261221103006_c.sql"].map(String::from);
    assert!(collisions(&distinct).is_empty());

    let same = ["20261221103005_b.sql", "20261221103005_c.sql"].map(String::from);
    let found = collisions(&same);
    assert_eq!(found.len(), 1);
    assert!(found[0].contains("20261221103005_b.sql"));

    // The numeric version is what counts: `0427` and `427` are one version.
    let padded = ["0427_a.sql", "427_b.sql"].map(String::from);
    assert_eq!(collisions(&padded).len(), 1);
}

#[test]
fn distinct_numbers_have_no_collision() {
    let names = ["0001_a.sql", "0002_b.sql", "notes.txt"].map(String::from);
    assert!(collisions(&names).is_empty());
}

#[test]
fn legacy_numbering_is_frozen() {
    let names = [
        "0430_a.sql",
        "0431_b.sql",
        "20261221103005_c.sql",
        "0001_d.sql",
        "9999_notes.txt",
    ]
    .map(String::from);
    let found = above_legacy(&names);
    assert_eq!(found.len(), 1);
    assert!(found[0].contains("0431_b.sql"));
    assert!(found[0].contains("python scripts/new-migration.py <name>"));
}

fn real_names() -> Vec<String> {
    let Some(dir) = migrations_dir() else {
        panic!("no migrations/ directory found above the working directory");
    };
    fs::read_dir(&dir)
        .expect("migrations/ should be readable")
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect()
}

#[test]
fn migration_numbers_are_unique() {
    let found = collisions(&real_names());
    assert!(found.is_empty(), "{}", found.join("\n"));
}

#[test]
fn no_new_migration_uses_the_legacy_numbering() {
    let found = above_legacy(&real_names());
    assert!(found.is_empty(), "{}", found.join("\n"));
}
