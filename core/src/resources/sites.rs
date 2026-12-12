//! The one point through which persistent directories are created and registered.

use std::path::PathBuf;

use sqlx::SqlitePool;

use crate::resources::kinds::SiteSpec;

/// Creates the directory and queues its registration. Skeleton: creates the directory, queues nothing.
pub fn ensure_dir(spec: SiteSpec) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(&spec.path)?;
    Ok(spec.path)
}

/// Takes every queued registration. Skeleton: nothing is queued yet.
pub fn drain_pending() -> Vec<SiteSpec> {
    Vec::new()
}

/// Writes the queued registrations to the ledger and returns how many. Skeleton: none.
pub async fn flush(pool: &SqlitePool, now: i64) -> sqlx::Result<usize> {
    let _ = (pool, now);
    Ok(0)
}

/// Queues the registration of a path that already exists. Skeleton: drops it.
pub fn register_path(spec: SiteSpec) {
    drop(spec);
}
