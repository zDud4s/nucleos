//! The files generated from the entries: `memory.md`, `decisions.md` and `memory-archive.md`.
//!
//! `ensure` first imports what was hand-edited since the last write (`drift`), renders the live
//! entries, and writes a file only when its content differs from what is on disk, through a temp
//! file and a rename so a reader never sees half a file. The hash of what was written is kept in
//! `schema_meta` under `context.view_hash.<project>.<file>`.
//!
//! A hand-deleted line is not an edit the log honours: the entry still exists, so the next render
//! restores the line (Ruling 12). Superseding is what removes a line. `memory-archive.md` is
//! generated only (a hand edit of it is overwritten); a legacy archive that predates generation is
//! kept as `memory-archive.legacy.md` (or the first free `.legacy.N.md`) the first time a generated
//! one replaces it.
//!
//! The round trip (file to entries to file) preserves the content of every line but not the layout:
//! entries come back ordered by `(date, index)` and blank lines between memory lines are dropped.

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use super::drift;
use super::entries::{self, Entry, EntryKind};
use super::legacy::{self, ImportReport};
use super::quality::distinct;

pub const MEMORY_FILE: &str = "memory.md";
pub const DECISIONS_FILE: &str = "decisions.md";
pub const ARCHIVE_FILE: &str = "memory-archive.md";
const LEGACY_ARCHIVE_FILE: &str = "memory-archive.legacy.md";

const SEED_MEMORY: &str = "# Project Memory\n\nOperational facts for future tasks. Format: \
    `- YYYY-MM-DD [topic] fact`, one line, dated, single topic tag.\n\n## Entries";
const SEED_DECISIONS: &str = "# Architecture Decisions\n\nTemplate:\n- Date:\n- Decision:\n- Why:\n\
    - Consequence:\n- Revisit conditions:";
const ARCHIVE_HEADER: &str = "# Project Memory Archive\n\nGenerated from the superseded entries.";

/// The text above the entries of each file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewHeader {
    pub memory: String,
    pub decisions: String,
}

/// The three files as text. `archive` is empty when nothing is superseded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedViews {
    pub memory: String,
    pub decisions: String,
    pub archive: String,
}

/// What one `ensure` did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ViewReport {
    /// File names written this time.
    pub written: Vec<String>,
    pub imported: ImportReport,
}

#[derive(Debug)]
pub enum ViewError {
    Storage(sqlx::Error),
    Io(std::io::Error),
}

impl fmt::Display for ViewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ViewError::Storage(e) => write!(f, "storage error: {e}"),
            ViewError::Io(e) => write!(f, "cannot write the context files: {e}"),
        }
    }
}

impl std::error::Error for ViewError {}

impl From<sqlx::Error> for ViewError {
    fn from(e: sqlx::Error) -> Self {
        ViewError::Storage(e)
    }
}

impl From<std::io::Error> for ViewError {
    fn from(e: std::io::Error) -> Self {
        ViewError::Io(e)
    }
}

pub(super) fn hash_text(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn hash_key(project_id: &str, file: &str) -> String {
    format!("context.view_hash.{project_id}.{file}")
}

pub(super) async fn stored_hash(
    pool: &SqlitePool,
    project_id: &str,
    file: &str,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT value FROM schema_meta WHERE key = ?")
        .bind(hash_key(project_id, file))
        .fetch_optional(pool)
        .await
}

async fn store_hash(
    pool: &SqlitePool,
    project_id: &str,
    file: &str,
    hash: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO schema_meta (key, value) VALUES (?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(hash_key(project_id, file))
    .bind(hash)
    .execute(pool)
    .await?;
    Ok(())
}

fn memory_line(e: &Entry) -> String {
    format!(
        "- {} [{}] {}",
        legacy::entry_date(e),
        e.topic.trim(),
        e.body.trim()
    )
}

fn compose(header: &str, items: &[String], separator: &str) -> String {
    if items.is_empty() {
        format!("{header}\n")
    } else {
        format!("{header}\n\n{}\n", items.join(separator))
    }
}

/// Renders the live entries under `header`, oldest first by `(created_at, entry_id)`. A fact two
/// machines wrote is one line.
pub async fn render(
    pool: &SqlitePool,
    project_id: &str,
    header: &ViewHeader,
) -> sqlx::Result<RenderedViews> {
    let memory: Vec<String> = distinct(entries::live(pool, project_id, EntryKind::Memory).await?)
        .iter()
        .map(memory_line)
        .collect();
    let decisions: Vec<String> =
        distinct(entries::live(pool, project_id, EntryKind::Decision).await?)
            .into_iter()
            .map(|e| e.body.trim_end().to_owned())
            .collect();
    let archived: Vec<String> = entries::superseded(pool, project_id, EntryKind::Memory)
        .await?
        .iter()
        .map(memory_line)
        .collect();
    Ok(RenderedViews {
        memory: compose(&header.memory, &memory, "\n"),
        decisions: compose(&header.decisions, &decisions, "\n\n"),
        archive: if archived.is_empty() {
            String::new()
        } else {
            compose(ARCHIVE_HEADER, &archived, "\n")
        },
    })
}

/// The header an existing file already has, else the seed.
fn header_of(kind: EntryKind, path: &Path, seed: &str) -> String {
    std::fs::read_to_string(path)
        .ok()
        .map(|text| legacy::split_header(kind, &text).0)
        .filter(|h| !h.trim().is_empty())
        .unwrap_or_else(|| seed.to_owned())
}

fn write_atomic(dir: &Path, file: &str, content: &str) -> std::io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    std::fs::create_dir_all(dir)?;
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{file}.{}.{n}.tmp", std::process::id()));
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, dir.join(file)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// The first of `memory-archive.legacy.md`, `memory-archive.legacy.1.md`, ... that does not exist.
fn free_legacy_name(dir: &Path) -> std::path::PathBuf {
    let first = dir.join(LEGACY_ARCHIVE_FILE);
    if !first.exists() {
        return first;
    }
    (1u32..)
        .map(|n| dir.join(format!("memory-archive.legacy.{n}.md")))
        .find(|p| !p.exists())
        .expect("an unused legacy archive name")
}

type Gates = Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>;

/// One async mutex per (project, state dir), so two `ensure` calls on the same files take turns.
fn gate_for(project_id: &str, state_dir: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static GATES: LazyLock<Gates> = LazyLock::new(Default::default);
    let key = format!("{project_id}\0{}", state_dir.display());
    let mut gates = GATES.lock().unwrap_or_else(|p| p.into_inner());
    gates.entry(key).or_default().clone()
}

/// How many times `ensure` re-imports when a hand edit lands between its read and its write.
const MAX_ATTEMPTS: usize = 3;

/// Imports hand edits, renders, and writes the files whose content differs from what is on disk.
/// Calls on the same project and state dir are serialized; if a source file changes after the drift
/// read and before the write, the import and render run again (up to `MAX_ATTEMPTS`).
pub async fn ensure(
    pool: &SqlitePool,
    project_id: &str,
    state_dir: &Path,
) -> Result<ViewReport, ViewError> {
    ensure_with(pool, project_id, state_dir, &mut |_| {})
        .await
        .map(|(report, _)| report)
}

/// `ensure`, also returning how many attempts it took. `between` runs after each drift read and
/// before the write, with the attempt index: a test seam for a foreign change landing there.
async fn ensure_with(
    pool: &SqlitePool,
    project_id: &str,
    state_dir: &Path,
    between: &mut (dyn FnMut(usize) + Send),
) -> Result<(ViewReport, usize), ViewError> {
    let gate = gate_for(project_id, state_dir);
    let _turn = gate.lock().await;
    let mut imported = ImportReport::default();
    let mut written: Vec<String> = Vec::new();
    for attempt in 0..MAX_ATTEMPTS {
        // Asked on every attempt: a take that lands between two attempts changes the answer.
        let policy = if crate::central::readonly::refusal(pool, project_id)
            .await?
            .is_some()
        {
            drift::HandEdits::ReadOnly
        } else {
            drift::HandEdits::Accept
        };
        let (more, mut snapshot) = drift::import_with(pool, project_id, state_dir, policy).await?;
        imported.imported += more.imported;
        imported.skipped += more.skipped;
        imported.quarantined += more.quarantined;
        between(attempt);
        if write_views(pool, project_id, state_dir, &mut snapshot, &mut written).await? {
            return Ok((ViewReport { written, imported }, attempt + 1));
        }
    }
    Err(ViewError::Io(std::io::Error::other(
        "the context files kept changing while they were being written",
    )))
}

/// Whether a source file still holds the bytes drift imported.
fn unchanged_since(state_dir: &Path, snapshot: &drift::Snapshot) -> bool {
    snapshot
        .iter()
        .all(|(file, bytes)| std::fs::read(state_dir.join(file)).ok() == *bytes)
}

/// Renders and writes. `Ok(false)` means a source file changed after the drift read: nothing more
/// was written and the caller imports again.
async fn write_views(
    pool: &SqlitePool,
    project_id: &str,
    state_dir: &Path,
    snapshot: &mut drift::Snapshot,
    written: &mut Vec<String>,
) -> Result<bool, ViewError> {
    let header = ViewHeader {
        memory: header_of(EntryKind::Memory, &state_dir.join(MEMORY_FILE), SEED_MEMORY),
        decisions: header_of(
            EntryKind::Decision,
            &state_dir.join(DECISIONS_FILE),
            SEED_DECISIONS,
        ),
    };
    let views = render(pool, project_id, &header).await?;
    for (file, content) in [
        (MEMORY_FILE, &views.memory),
        (DECISIONS_FILE, &views.decisions),
        (ARCHIVE_FILE, &views.archive),
    ] {
        if content.is_empty() {
            continue;
        }
        let hash = hash_text(content);
        let path = state_dir.join(file);
        let on_disk = std::fs::read_to_string(&path).ok();
        if on_disk.as_deref().map(hash_text).as_deref() != Some(hash.as_str()) {
            if !unchanged_since(state_dir, snapshot) {
                return Ok(false);
            }
            let first_generation = stored_hash(pool, project_id, file).await?.is_none();
            if file == ARCHIVE_FILE && first_generation && on_disk.is_some() {
                std::fs::rename(&path, free_legacy_name(state_dir))?;
            }
            write_atomic(state_dir, file, content)?;
            // Our own write is not a foreign change: record it so later checks only see others'.
            if let Some(entry) = snapshot.iter_mut().find(|(name, _)| *name == file) {
                entry.1 = Some(content.as_bytes().to_vec());
            }
            written.push(file.to_owned());
        }
        if stored_hash(pool, project_id, file).await?.as_deref() != Some(hash.as_str()) {
            store_hash(pool, project_id, file, &hash).await?;
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz";
    const MEMORY_HEADER: &str = "# Project Memory\n\n## Topic vocabulary\n\n**CLOSED list.**\n\n\
        ```\narch  build  core\n```\n\n## Entries";
    const MEMORY_LINES: [&str; 5] = [
        "- 2026-08-25 [core] zeta fact with  a double space",
        "- 2026-08-25 [build] alpha fact",
        "- 2026-09-01 [arch] middle fact",
        "- 2026-09-01 [core] another `fact`",
        "- 2026-09-07 [build] last fact",
    ];

    fn memory_file(lines: &[&str]) -> String {
        format!("{MEMORY_HEADER}\n\n{}\n", lines.join("\n"))
    }

    async fn pool_and_dir() -> (SqlitePool, tempfile::TempDir) {
        (
            crate::testdb::fresh_pool().await,
            tempfile::tempdir().unwrap(),
        )
    }

    fn read(dir: &Path, file: &str) -> String {
        std::fs::read_to_string(dir.join(file)).unwrap()
    }

    async fn live_memory(pool: &SqlitePool) -> Vec<Entry> {
        entries::live(pool, "p", EntryKind::Memory).await.unwrap()
    }

    async fn count(pool: &SqlitePool, table: &str) -> i64 {
        // Safe: test helper, `table` is always a literal table name.
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_legacy_memory_file_round_trips_through_entries_to_the_same_lines() {
        let (pool, dir) = pool_and_dir().await;
        let original = memory_file(&MEMORY_LINES);
        std::fs::write(dir.path().join(MEMORY_FILE), &original).unwrap();
        let report = ensure(&pool, "p", dir.path()).await.unwrap();
        assert_eq!(report.imported.imported, 5);
        let rendered = read(dir.path(), MEMORY_FILE);
        assert!(rendered.starts_with(MEMORY_HEADER));
        assert_eq!(rendered, original);
        let topics: Vec<_> = live_memory(&pool)
            .await
            .into_iter()
            .map(|e| e.topic)
            .collect();
        assert_eq!(topics, ["core", "build", "arch", "core", "build"]);
    }

    #[tokio::test]
    async fn reimporting_the_same_file_adds_no_entries() {
        let (pool, dir) = pool_and_dir().await;
        let text = memory_file(&MEMORY_LINES);
        let machine = crate::machine_id::get_or_create(&pool).await.unwrap();
        legacy::import_text(&pool, "p", EntryKind::Memory, &text, &machine)
            .await
            .unwrap();
        let again = legacy::import_text(&pool, "p", EntryKind::Memory, &text, &machine)
            .await
            .unwrap();
        assert_eq!(again.imported, 0);
        std::fs::write(dir.path().join(MEMORY_FILE), &text).unwrap();
        ensure(&pool, "p", dir.path()).await.unwrap();
        assert_eq!(count(&pool, "context_entries").await, 5);
    }

    #[tokio::test]
    async fn a_hand_edit_is_imported_not_overwritten() {
        let (pool, dir) = pool_and_dir().await;
        let path = dir.path().join(MEMORY_FILE);
        std::fs::write(&path, memory_file(&MEMORY_LINES)).unwrap();
        ensure(&pool, "p", dir.path()).await.unwrap();
        let mut text = read(dir.path(), MEMORY_FILE);
        text.push_str("- 2026-10-01 [core] added by hand\n");
        std::fs::write(&path, text).unwrap();
        ensure(&pool, "p", dir.path()).await.unwrap();
        assert_eq!(live_memory(&pool).await.len(), 6);
        let after = read(dir.path(), MEMORY_FILE);
        assert!(after.ends_with("- 2026-10-01 [core] added by hand\n"));
    }

    #[tokio::test]
    async fn a_hand_edit_after_memory_append_adds_exactly_one_entry() {
        let (pool, dir) = pool_and_dir().await;
        ensure(&pool, "p", dir.path()).await.unwrap();
        entries::append(&pool, "p", EntryKind::Memory, "tests", "tool line", &[])
            .await
            .unwrap();
        ensure(&pool, "p", dir.path()).await.unwrap();
        let before = live_memory(&pool).await.len();
        let path = dir.path().join(MEMORY_FILE);
        let mut text = read(dir.path(), MEMORY_FILE);
        text.push_str("- 2099-01-01 [tests] hand line\n");
        std::fs::write(&path, text).unwrap();
        ensure(&pool, "p", dir.path()).await.unwrap();
        assert_eq!(live_memory(&pool).await.len(), before + 1);
        let after = read(dir.path(), MEMORY_FILE);
        assert_eq!(after.matches("tool line").count(), 1);
        assert_eq!(after.matches("hand line").count(), 1);
    }

    #[tokio::test]
    async fn a_hand_deleted_line_is_restored_by_the_next_render() {
        let (pool, dir) = pool_and_dir().await;
        let original = memory_file(&MEMORY_LINES);
        let path = dir.path().join(MEMORY_FILE);
        std::fs::write(&path, &original).unwrap();
        ensure(&pool, "p", dir.path()).await.unwrap();
        std::fs::write(&path, memory_file(&MEMORY_LINES[..2])).unwrap();
        ensure(&pool, "p", dir.path()).await.unwrap();
        assert_eq!(read(dir.path(), MEMORY_FILE), original);
        assert_eq!(live_memory(&pool).await.len(), 5);
    }

    #[tokio::test]
    async fn a_malformed_line_is_kept_as_a_legacy_topic_entry() {
        let (pool, dir) = pool_and_dir().await;
        let text = memory_file(&["- 2026-08-25 [core] fine", "this is not a memory line"]);
        std::fs::write(dir.path().join(MEMORY_FILE), &text).unwrap();
        ensure(&pool, "p", dir.path()).await.unwrap();
        let rows = live_memory(&pool).await;
        let legacy_row = rows.iter().find(|e| e.topic == "legacy").unwrap();
        assert_eq!(legacy_row.body, "this is not a memory line");
        assert!(read(dir.path(), MEMORY_FILE).contains("this is not a memory line"));
    }

    #[tokio::test]
    async fn a_legacy_line_with_a_secret_is_quarantined_and_the_rest_imports() {
        let (pool, dir) = pool_and_dir().await;
        let secret = format!("- 2026-08-26 [env] key {TOKEN}");
        let text = memory_file(&["- 2026-08-25 [core] fine", &secret]);
        std::fs::write(dir.path().join(MEMORY_FILE), &text).unwrap();
        let report = ensure(&pool, "p", dir.path()).await.unwrap();
        assert_eq!(report.imported.quarantined, 1);
        assert_eq!(count(&pool, "context_entries").await, 1);
        assert_eq!(count(&pool, "context_quarantine").await, 1);
        assert!(!read(dir.path(), MEMORY_FILE).contains(TOKEN));
    }

    #[tokio::test]
    async fn a_decision_block_round_trips_with_its_five_fields() {
        let (pool, dir) = pool_and_dir().await;
        let header = "# Architecture Decisions\n\nTemplate:\n- Date:\n- Decision:\n- Why:\n\
            - Consequence:\n- Revisit conditions:";
        let block = |n: u8| {
            format!(
                "- Date: 2026-07-1{n}\n- Decision: choice {n}\n- Why: reason {n}\n\
                 - Consequence: effect {n}\n- Revisit conditions: never {n}"
            )
        };
        let original = format!("{header}\n\n{}\n\n{}\n", block(7), block(8));
        std::fs::write(dir.path().join(DECISIONS_FILE), &original).unwrap();
        ensure(&pool, "p", dir.path()).await.unwrap();
        let rows = entries::live(&pool, "p", EntryKind::Decision)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        for field in [
            "- Date:",
            "- Decision:",
            "- Why:",
            "- Consequence:",
            "- Revisit",
        ] {
            assert!(rows[0].body.contains(field), "{field}");
        }
        assert_eq!(read(dir.path(), DECISIONS_FILE), original);
    }

    #[tokio::test]
    async fn a_superseded_entry_leaves_memory_md_and_appears_in_memory_archive_md() {
        let (pool, dir) = pool_and_dir().await;
        let old = entries::append(&pool, "p", EntryKind::Memory, "core", "old fact", &[])
            .await
            .unwrap();
        entries::append(
            &pool,
            "p",
            EntryKind::Memory,
            "core",
            "new fact",
            std::slice::from_ref(&old.entry_id),
        )
        .await
        .unwrap();
        ensure(&pool, "p", dir.path()).await.unwrap();
        let memory = read(dir.path(), MEMORY_FILE);
        assert!(memory.contains("new fact") && !memory.contains("old fact"));
        let archive = read(dir.path(), ARCHIVE_FILE);
        assert!(archive.contains("[core] old fact") && !archive.contains("new fact"));
    }

    #[tokio::test]
    async fn an_existing_legacy_archive_name_is_not_overwritten() {
        let (pool, dir) = pool_and_dir().await;
        std::fs::write(dir.path().join(ARCHIVE_FILE), "second archive\n").unwrap();
        std::fs::write(dir.path().join(LEGACY_ARCHIVE_FILE), "first archive\n").unwrap();
        let old = entries::append(&pool, "p", EntryKind::Memory, "core", "old fact", &[])
            .await
            .unwrap();
        entries::append(
            &pool,
            "p",
            EntryKind::Memory,
            "core",
            "new fact",
            std::slice::from_ref(&old.entry_id),
        )
        .await
        .unwrap();
        ensure(&pool, "p", dir.path()).await.unwrap();
        assert_eq!(read(dir.path(), LEGACY_ARCHIVE_FILE), "first archive\n");
        assert_eq!(
            read(dir.path(), "memory-archive.legacy.1.md"),
            "second archive\n"
        );
        assert!(read(dir.path(), ARCHIVE_FILE).contains("old fact"));
    }

    #[tokio::test]
    async fn a_decision_with_another_topic_is_not_reimported_on_drift() {
        let (pool, dir) = pool_and_dir().await;
        let body = "- Date: 2026-07-17\n- Decision: pick sqlite\n- Why: simple\n\
            - Consequence: none\n- Revisit conditions: never";
        entries::append(&pool, "p", EntryKind::Decision, "storage", body, &[])
            .await
            .unwrap();
        ensure(&pool, "p", dir.path()).await.unwrap();
        let path = dir.path().join(MEMORY_FILE);
        let mut text = read(dir.path(), MEMORY_FILE);
        text.push_str("- 2026-10-01 [core] unrelated hand line\n");
        std::fs::write(&path, text).unwrap();
        let decisions = dir.path().join(DECISIONS_FILE);
        let mut text = read(dir.path(), DECISIONS_FILE);
        text.push('\n');
        std::fs::write(&decisions, text).unwrap();
        ensure(&pool, "p", dir.path()).await.unwrap();
        ensure(&pool, "p", dir.path()).await.unwrap();
        let rows = entries::live(&pool, "p", EntryKind::Decision)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
    }

    #[tokio::test]
    async fn two_concurrent_ensures_leave_a_valid_file_and_the_right_entry_count() {
        let (pool, dir) = pool_and_dir().await;
        std::fs::write(dir.path().join(MEMORY_FILE), memory_file(&MEMORY_LINES)).unwrap();
        let (a, b) = tokio::join!(
            ensure(&pool, "p", dir.path()),
            ensure(&pool, "p", dir.path())
        );
        a.unwrap();
        b.unwrap();
        assert_eq!(live_memory(&pool).await.len(), 5);
        assert_eq!(read(dir.path(), MEMORY_FILE), memory_file(&MEMORY_LINES));
        let leftovers = std::fs::read_dir(dir.path())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".tmp")
            })
            .count();
        assert_eq!(leftovers, 0);
    }

    #[tokio::test]
    async fn an_unreadable_source_file_is_an_error_and_is_left_untouched() {
        let (pool, dir) = pool_and_dir().await;
        let bytes: &[u8] = b"- 2026-08-25 [core] \xff\xfe broken\n";
        let path = dir.path().join(MEMORY_FILE);
        std::fs::write(&path, bytes).unwrap();
        assert!(ensure(&pool, "p", dir.path()).await.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[tokio::test]
    async fn ensure_writes_nothing_when_the_hash_is_unchanged() {
        let (pool, dir) = pool_and_dir().await;
        std::fs::write(dir.path().join(MEMORY_FILE), memory_file(&MEMORY_LINES)).unwrap();
        let first = ensure(&pool, "p", dir.path()).await.unwrap();
        assert!(
            !first.written.contains(&MEMORY_FILE.to_owned()),
            "it already matched"
        );
        let path = dir.path().join(MEMORY_FILE);
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        let second = ensure(&pool, "p", dir.path()).await.unwrap();
        assert!(second.written.is_empty());
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), mtime);
        let fresh = tempfile::tempdir().unwrap();
        let a = ensure(&pool, "other", fresh.path()).await.unwrap();
        assert!(!a.written.is_empty());
        assert!(
            ensure(&pool, "other", fresh.path())
                .await
                .unwrap()
                .written
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_fresh_project_ensure_completes_in_one_attempt() {
        let (pool, dir) = pool_and_dir().await;
        let (report, attempts) = ensure_with(&pool, "p", dir.path(), &mut |_| {})
            .await
            .unwrap();
        assert_eq!(attempts, 1);
        assert!(report.written.contains(&MEMORY_FILE.to_owned()));
        assert!(report.written.contains(&DECISIONS_FILE.to_owned()));
    }

    #[tokio::test]
    async fn a_foreign_change_before_the_write_is_retried_and_imported() {
        let (pool, dir) = pool_and_dir().await;
        std::fs::write(dir.path().join(MEMORY_FILE), memory_file(&MEMORY_LINES)).unwrap();
        let hand = "- 2026-09-09 [core] hand line added mid-ensure";
        let path = dir.path().join(MEMORY_FILE);
        let (_, attempts) = ensure_with(&pool, "p", dir.path(), &mut |attempt| {
            if attempt == 0 {
                let mut text = std::fs::read_to_string(&path).unwrap();
                text.push_str(hand);
                text.push('\n');
                std::fs::write(&path, text).unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(live_memory(&pool).await.len(), 6);
        assert!(read(dir.path(), MEMORY_FILE).contains(hand));
    }

    #[tokio::test]
    async fn the_memory_slice_grep_still_matches_the_rendered_lines() {
        let (pool, dir) = pool_and_dir().await;
        std::fs::write(dir.path().join(MEMORY_FILE), memory_file(&MEMORY_LINES)).unwrap();
        ensure(&pool, "p", dir.path()).await.unwrap();
        let re = regex::Regex::new(r"(?m)^- [0-9-]+ \[(core|build)\]").unwrap();
        assert_eq!(re.find_iter(&read(dir.path(), MEMORY_FILE)).count(), 4);
    }

    #[tokio::test]
    async fn context_refs_for_returns_the_generated_files_after_ensure() {
        let (pool, dir) = pool_and_dir().await;
        let root = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(root.path().join(".nucleos/workflow")).unwrap();
        std::fs::write(
            root.path().join(".nucleos/workflow/project.json"),
            serde_json::json!({ "state_dir": state }).to_string(),
        )
        .unwrap();
        let before = crate::agents::prefix::context_refs_for(root.path());
        assert!(before.memory.is_none() && before.decisions.is_none());
        ensure(&pool, "p", &state).await.unwrap();
        let refs = crate::agents::prefix::context_refs_for(root.path());
        assert_eq!(refs.memory, Some(state.join(MEMORY_FILE)));
        assert_eq!(refs.decisions, Some(state.join(DECISIONS_FILE)));
    }
}
