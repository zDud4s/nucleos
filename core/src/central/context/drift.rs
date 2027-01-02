//! Hand edits of the generated files. When a file's hash differs from the hash `view::ensure` last
//! wrote, the file is parsed and the lines that are not yet a live entry become entries, so a hand
//! edit survives the next render. A first run with no stored hash is the legacy import of the file.
//!
//! A line edited in place counts as a new line: the edit is added as a new entry beside the old
//! one, which the render restores (there is no auto-supersede; superseding is an explicit append).
//! Superseded decisions live only in the database, since `decisions.md` shows live ones only.
//! A file that exists but cannot be read (or is not UTF-8) is an error, never "nothing to import",
//! so the render does not overwrite what could not be read.

use std::path::Path;

use sqlx::SqlitePool;

use super::entries::EntryKind;
use super::legacy::{self, ImportReport};
use super::view::{self, ViewError};

/// The bytes of each source file as drift read them (`None` when the file did not exist), so
/// `ensure` can tell a hand edit that landed after the read.
pub type Snapshot = Vec<(&'static str, Option<Vec<u8>>)>;

/// Whether hand edits become entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandEdits {
    Accept,
    /// A machine that does not hold the project: the edited lines are quarantined as `read_only`
    /// (without their text) and never appended; the render then restores the file, whose refused
    /// version is kept beside it (`keep_unmerged`).
    ReadOnly,
}

/// Copies a file whose lines were refused to `<name>.unmerged.md` (or the first free
/// `.unmerged.N.md`) beside it, because the render is about to replace it and the quarantine never
/// holds the text. This is what a person's own memory survives in when they join a project somebody
/// else holds. A copy with the same text is not made twice.
fn keep_unmerged(state_dir: &Path, file: &str, text: &str) -> std::io::Result<()> {
    let stem = file.trim_end_matches(".md");
    for n in 0u32.. {
        let name = match n {
            0 => format!("{stem}.unmerged.md"),
            n => format!("{stem}.unmerged.{n}.md"),
        };
        let path = state_dir.join(name);
        match std::fs::read(&path) {
            Ok(bytes) if bytes == text.as_bytes() => return Ok(()),
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return std::fs::write(&path, text);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Imports the drift of `memory.md` and `decisions.md` under `state_dir`, accepting hand edits.
pub async fn import(
    pool: &SqlitePool,
    project_id: &str,
    state_dir: &Path,
) -> Result<(ImportReport, Snapshot), ViewError> {
    import_with(pool, project_id, state_dir, HandEdits::Accept).await
}

/// `import` with the decision on hand edits made by the caller.
pub async fn import_with(
    pool: &SqlitePool,
    project_id: &str,
    state_dir: &Path,
    policy: HandEdits,
) -> Result<(ImportReport, Snapshot), ViewError> {
    let mut total = ImportReport::default();
    let mut snapshot: Snapshot = Vec::new();
    for (kind, file) in [
        (EntryKind::Memory, view::MEMORY_FILE),
        (EntryKind::Decision, view::DECISIONS_FILE),
    ] {
        let bytes = match std::fs::read(state_dir.join(file)) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                snapshot.push((file, None));
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        let text = String::from_utf8(bytes.clone()).map_err(|e| {
            ViewError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{file} is not valid UTF-8: {e}"),
            ))
        })?;
        snapshot.push((file, Some(bytes)));
        let hash = view::hash_text(&text);
        if view::stored_hash(pool, project_id, file).await?.as_deref() == Some(hash.as_str()) {
            continue;
        }
        let machine = crate::machine_id::get_or_create(pool).await?;
        let r = match policy {
            HandEdits::Accept => {
                legacy::import_text(pool, project_id, kind, &text, &machine).await?
            }
            HandEdits::ReadOnly => {
                let r = legacy::quarantine_text(pool, project_id, kind, &text, &machine).await?;
                if r.quarantined > 0 {
                    keep_unmerged(state_dir, file, &text)?;
                }
                r
            }
        };
        total.imported += r.imported;
        total.skipped += r.skipped;
        total.quarantined += r.quarantined;
    }
    Ok((total, snapshot))
}
