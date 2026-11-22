//! Hand edits of the generated files. When a file's hash differs from the hash `view::ensure` last
//! wrote, the file is parsed and the lines that are not yet a live entry become entries, so a hand
//! edit survives the next render. A first run with no stored hash is the legacy import of the file.
//! A line edited in place counts as a new line (the old one is restored by the render).

use std::path::Path;

use sqlx::SqlitePool;

use super::entries::EntryKind;
use super::legacy::{self, ImportReport};
use super::view;

/// Whether hand edits become entries. Only `Accept` exists; the read-only guard adds its own case
/// here when a node refuses edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandEdits {
    Accept,
}

/// Imports the drift of `memory.md` and `decisions.md` under `state_dir`, accepting hand edits.
pub async fn import(
    pool: &SqlitePool,
    project_id: &str,
    state_dir: &Path,
) -> sqlx::Result<ImportReport> {
    import_with(pool, project_id, state_dir, HandEdits::Accept).await
}

/// `import` with the decision on hand edits made by the caller.
pub async fn import_with(
    pool: &SqlitePool,
    project_id: &str,
    state_dir: &Path,
    policy: HandEdits,
) -> sqlx::Result<ImportReport> {
    let HandEdits::Accept = policy;
    let mut total = ImportReport::default();
    for (kind, file) in [
        (EntryKind::Memory, view::MEMORY_FILE),
        (EntryKind::Decision, view::DECISIONS_FILE),
    ] {
        let Ok(text) = std::fs::read_to_string(state_dir.join(file)) else {
            continue;
        };
        let hash = view::hash_text(&text);
        if view::stored_hash(pool, project_id, file).await?.as_deref() == Some(hash.as_str()) {
            continue;
        }
        let machine = crate::machine_id::get_or_create(pool).await?;
        let r = legacy::import_text(pool, project_id, kind, &text, &machine).await?;
        total.imported += r.imported;
        total.skipped += r.skipped;
        total.quarantined += r.quarantined;
    }
    Ok(total)
}
