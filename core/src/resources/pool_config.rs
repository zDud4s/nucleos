//! The pool limits the daemon writes for `scripts/heavy.py` to enforce.

use std::path::Path;

use crate::resources::config::ResourceConfig;

pub fn write_heavy_config(cfg: &ResourceConfig, dev_home: &Path) -> std::io::Result<()> {
    let _ = (cfg, dev_home);
    Ok(())
}
