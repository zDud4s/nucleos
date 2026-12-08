//! Keys and freshness checks for transcripts in `devtime_files`: the stored path key, the mtime
//! text and the unchanged-file test the ingestion cycle uses to skip a transcript. Writes nothing.

use crate::devtime::store as devtime_store;
use std::path::Path;
use std::time::SystemTime;

/// The key a transcript is stored under in `devtime_files`.
pub fn path_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

pub(super) fn mtime_text(time: SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(time)
        .format("%Y-%m-%dT%H:%M:%S%.9fZ")
        .to_string()
}

/// True when the stored state says this transcript was fully ingested at exactly this size and
/// mtime, so nothing in it can have changed since.
pub(super) fn is_unchanged(state: &devtime_store::FileState, size: i64, mtime: &str) -> bool {
    state.status == "ok" && state.size == size && state.mtime.as_deref() == Some(mtime)
}
