//! This machine's dev home, outside any project. Nothing here creates a directory. Reached through
//! `tree_job::open`, which re-exports it.

use std::path::PathBuf;

/// Where this machine's dev-only state lives: `NUCLEOS_DEV_HOME`, else `<system drive>\nucleos-dev`
/// on Windows, else `$XDG_DATA_HOME/nucleos-dev` or `~/.local/share/nucleos-dev`. It only names the
/// directory: nothing here creates it, the cargo target dirs under it are made by cargo.
pub fn dev_home() -> PathBuf {
    if let Some(home) = std::env::var_os("NUCLEOS_DEV_HOME").filter(|home| !home.is_empty()) {
        return PathBuf::from(home);
    }
    if cfg!(windows) {
        let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_owned());
        return PathBuf::from(format!("{drive}\\")).join("nucleos-dev");
    }
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|base| !base.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local").join("share"))
        })
        .unwrap_or_else(|| PathBuf::from(".local/share"));
    base.join("nucleos-dev")
}
