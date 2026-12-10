//! Relocation of tool caches into managed directories through the child environment.

use std::path::Path;

use crate::resources::config::ResourceConfig;

/// The environment keys relocation owns.
pub const RELOCATED_KEYS: [&str; 8] = [
    "SCCACHE_DIR",
    "SCCACHE_CACHE_SIZE",
    "GOMODCACHE",
    "GOCACHE",
    "GOFLAGS",
    "npm_config_cache",
    "PLAYWRIGHT_BROWSERS_PATH",
    "NUCLEOS_CACHES_RELOCATE",
];

/// The variables every launched process inherits. Skeleton: none.
pub fn relocation_env(
    cfg: &ResourceConfig,
    dev_home: &Path,
    data_dir: &Path,
) -> Vec<(String, String)> {
    let _ = (cfg, dev_home, data_dir);
    Vec::new()
}

/// Whether the project turned relocation off. Skeleton: never.
pub fn project_opt_out(project_root: &Path) -> bool {
    let _ = project_root;
    false
}

/// Removes the relocation variables for a project that opted out. Skeleton: changes nothing.
#[allow(clippy::ptr_arg)]
pub fn apply_project_opt_out(env: &mut Vec<(String, String)>, project_root: &Path) {
    let _ = (env, project_root);
}
