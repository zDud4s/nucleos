//! The daemon task that runs the resource manager's periodic passes.

use std::path::PathBuf;

use sqlx::SqlitePool;

use crate::resources::config::ResourceConfig;

pub async fn run(pool: SqlitePool, data_dir: PathBuf, dev_home: PathBuf, cfg: ResourceConfig) {
    let _ = (pool, data_dir, dev_home, cfg);
}
