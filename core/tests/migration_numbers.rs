//! Guard: the legacy 4-digit migration numbering is frozen.
//!
//! New migrations carry a 14-digit UTC timestamp id (`20261221103005`, from
//! `scripts/new-migration.py`). A version used by two files is not checked here: that is the
//! `unique_keys` set the project declares, run before anything expensive. It reads only file names,
//! so it needs no database.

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
fn no_new_migration_uses_the_legacy_numbering() {
    let found = above_legacy(&real_names());
    assert!(found.is_empty(), "{}", found.join("\n"));
}
