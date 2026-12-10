//! Reclaim by retention: which sites are due, in what order, and their deletion.

use sqlx::SqlitePool;

use crate::resources::config::ResourceConfig;

pub mod delete;
pub mod order;
pub mod rules;

pub async fn run_loop(pool: SqlitePool, cfg: ResourceConfig) {
    let _ = (pool, cfg);
}
