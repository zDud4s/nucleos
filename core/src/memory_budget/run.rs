//! The I/O half: [`tick`] compacts a state dir's `memory.md` and `decisions.md` to the budget,
//! appending what leaves to `memory-archive.md` BEFORE the live file shrinks (a crash between the
//! two writes leaves an entry in both files, never in neither). [`restore`] moves archived entries
//! back to the file they came from.

use super::plan::{compact, key_of};
use super::usage::UsageTable;
use crate::project::state::write_atomically;
use std::io;
use std::path::Path;

/// The budget when no declared value exists: about 2k tokens per file.
pub const DEFAULT_BUDGET_TOKENS: usize = 2_000;
pub const LIVE_FILES: [&str; 2] = ["memory.md", "decisions.md"];
pub const ARCHIVE_FILE: &str = "memory-archive.md";
pub const USAGE_FILE: &str = "memory-usage.json";
const MARK: &str = "<!-- archived v";

/// The budget from a declared parameter value (the caller reads it from the project's declared
/// parameters; this module knows no key). Absent or not positive: the default.
pub fn resolve_budget(declared: Option<i64>) -> usize {
    match declared {
        Some(n) if n > 0 => n as usize,
        _ => DEFAULT_BUDGET_TOKENS,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileReport {
    pub file: String,
    pub tokens_before: usize,
    pub tokens_after: usize,
    pub archived: usize,
}

/// One archived entry. `version` numbers the compaction that moved it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Archived {
    pub version: u32,
    pub at: String,
    pub from: String,
    pub text: String,
}

fn render_archive(items: &[Archived]) -> String {
    let mut out = String::new();
    for a in items {
        out.push_str(&format!(
            "{MARK}{} at {} from {} -->\n",
            a.version, a.at, a.from
        ));
        out.push_str(&a.text);
        if !a.text.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

fn parse_archive(text: &str) -> Vec<Archived> {
    let mut items: Vec<Archived> = Vec::new();
    for line in text.split_inclusive('\n') {
        if let Some(rest) = line.strip_prefix(MARK) {
            let mut it = rest.trim_end().trim_end_matches("-->").trim().split(' ');
            let version = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
            let at = it.nth(1).unwrap_or("").to_string();
            let from = it.nth(1).unwrap_or("").to_string();
            items.push(Archived {
                version,
                at,
                from,
                text: String::new(),
            });
        } else if let Some(cur) = items.last_mut() {
            cur.text.push_str(line);
        }
    }
    items
}

fn read_or_empty(path: &Path) -> io::Result<String> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(t),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e),
    }
}

/// Files inside a git work tree are tracked content, not daemon state: never touched.
fn guard_untracked(state_dir: &Path) -> io::Result<()> {
    let dir = state_dir
        .canonicalize()
        .unwrap_or_else(|_| state_dir.to_path_buf());
    if dir.ancestors().any(|a| a.join(".git").exists()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "state dir is inside a git work tree; memory_budget never touches tracked files",
        ));
    }
    Ok(())
}

fn stamp(now_secs: i64) -> String {
    chrono::DateTime::from_timestamp(now_secs, 0)
        .map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default()
}

/// The daemon-tick entry point. Compacts each live file that exists to `budget` tokens, using the
/// usage table in `state_dir`. Files within budget are not written.
pub fn tick(state_dir: &Path, budget: usize, now_secs: i64) -> io::Result<Vec<FileReport>> {
    guard_untracked(state_dir)?;
    let usage = UsageTable::load(&state_dir.join(USAGE_FILE));
    let archive_path = state_dir.join(ARCHIVE_FILE);
    let mut archive = parse_archive(&read_or_empty(&archive_path)?);
    let version = archive.iter().map(|a| a.version).max().unwrap_or(0) + 1;
    let at = stamp(now_secs);
    let mut reports = Vec::new();
    for file in LIVE_FILES {
        let path = state_dir.join(file);
        if !path.exists() {
            continue;
        }
        let text = std::fs::read_to_string(&path)?;
        let plan = compact(&text, &usage, budget, now_secs);
        if !plan.removed.is_empty() {
            for e in &plan.removed {
                archive.push(Archived {
                    version,
                    at: at.clone(),
                    from: file.to_string(),
                    text: e.text.clone(),
                });
            }
            write_atomically(&archive_path, &render_archive(&archive))?;
            write_atomically(&path, &plan.kept)?;
        }
        reports.push(FileReport {
            file: file.to_string(),
            tokens_before: plan.tokens_before,
            tokens_after: plan.tokens_after,
            archived: plan.removed.len(),
        });
    }
    Ok(reports)
}

/// Which archived entries come back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Restore {
    All,
    /// Everything one compaction archived.
    Version(u32),
    /// The entry whose first line is this one.
    Entry(String),
}

/// Moves matching archived entries back to the end of the file they came from; returns how many.
/// The live file is written first, so a crash duplicates an entry rather than losing it.
pub fn restore(state_dir: &Path, which: &Restore) -> io::Result<usize> {
    guard_untracked(state_dir)?;
    let archive_path = state_dir.join(ARCHIVE_FILE);
    let items = parse_archive(&read_or_empty(&archive_path)?);
    let hit = |a: &Archived| match which {
        Restore::All => true,
        Restore::Version(v) => a.version == *v,
        Restore::Entry(first) => key_of(a.text.lines().next().unwrap_or("")) == key_of(first),
    };
    let (back, stay): (Vec<_>, Vec<_>) = items.into_iter().partition(hit);
    for file in LIVE_FILES {
        let add: String = back
            .iter()
            .filter(|a| a.from == file)
            .map(|a| a.text.as_str())
            .collect();
        if add.is_empty() {
            continue;
        }
        let path = state_dir.join(file);
        let mut text = read_or_empty(&path)?;
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&add);
        write_atomically(&path, &text)?;
    }
    if !back.is_empty() {
        write_atomically(&archive_path, &render_archive(&stay))?;
    }
    Ok(back.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MEM: &str = "# Memory\n\n## alpha\nbody alpha body alpha body alpha\n\n## beta\nbody beta body beta body beta\n\n## gamma\nbody gamma\n";

    fn setup() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("memory.md"), MEM).unwrap();
        dir
    }

    fn all_entries(dir: &Path) -> String {
        let a = std::fs::read_to_string(dir.join(ARCHIVE_FILE)).unwrap_or_default();
        format!(
            "{}{}",
            std::fs::read_to_string(dir.join("memory.md")).unwrap(),
            a
        )
    }

    #[test]
    fn under_budget_writes_nothing() {
        let dir = setup();
        let r = tick(dir.path(), 10_000, 0).unwrap();
        assert_eq!(r[0].archived, 0);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("memory.md")).unwrap(),
            MEM
        );
        assert!(!dir.path().join(ARCHIVE_FILE).exists());
    }

    #[test]
    fn over_budget_archives_and_never_deletes() {
        let dir = setup();
        let mut usage = UsageTable::default();
        usage.record(&key_of("## gamma"), 5);
        usage.save(&dir.path().join(USAGE_FILE)).unwrap();
        let r = tick(dir.path(), 14, 10).unwrap();
        assert!(r[0].archived >= 1);
        assert!(r[0].tokens_after < r[0].tokens_before);
        let live = std::fs::read_to_string(dir.path().join("memory.md")).unwrap();
        assert!(live.contains("## gamma"), "the used entry stays");
        let both = all_entries(dir.path());
        for needle in [
            "## alpha",
            "body alpha",
            "## beta",
            "body beta",
            "## gamma",
            "body gamma",
        ] {
            assert!(both.contains(needle), "{needle} lost");
        }
    }

    #[test]
    fn restore_brings_entries_back() {
        let dir = setup();
        tick(dir.path(), 0, 10).unwrap();
        let n = restore(dir.path(), &Restore::All).unwrap();
        assert_eq!(n, 3);
        let live = std::fs::read_to_string(dir.path().join("memory.md")).unwrap();
        for needle in ["## alpha", "## beta", "## gamma"] {
            assert!(live.contains(needle));
        }
        assert!(
            std::fs::read_to_string(dir.path().join(ARCHIVE_FILE))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn restore_by_version_and_entry() {
        let dir = setup();
        tick(dir.path(), 0, 10).unwrap();
        assert_eq!(restore(dir.path(), &Restore::Version(9)).unwrap(), 0);
        assert_eq!(
            restore(dir.path(), &Restore::Entry("## beta".into())).unwrap(),
            1
        );
        assert!(
            std::fs::read_to_string(dir.path().join("memory.md"))
                .unwrap()
                .contains("## beta")
        );
    }

    #[test]
    fn versions_increase_per_tick() {
        let dir = setup();
        tick(dir.path(), 0, 10).unwrap();
        restore(dir.path(), &Restore::Entry("## alpha".into())).unwrap();
        tick(dir.path(), 0, 20).unwrap();
        let items = parse_archive(&std::fs::read_to_string(dir.path().join(ARCHIVE_FILE)).unwrap());
        assert!(items.iter().any(|a| a.version == 2));
    }

    #[test]
    fn refuses_a_git_work_tree() {
        let dir = setup();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let e = tick(dir.path(), 0, 0).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("memory.md")).unwrap(),
            MEM
        );
    }

    #[test]
    fn budget_comes_from_the_declared_value() {
        assert_eq!(resolve_budget(Some(500)), 500);
        assert_eq!(resolve_budget(None), DEFAULT_BUDGET_TOKENS);
        assert_eq!(resolve_budget(Some(0)), DEFAULT_BUDGET_TOKENS);
    }
}
