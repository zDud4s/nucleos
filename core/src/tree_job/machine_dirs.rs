//! This machine's directories outside any project: the dev home, heavy.py's state dir and cargo
//! target pools, and the extra writable directories a tree leaf's self-check is granted. Nothing
//! here creates a directory. Reached through `tree_job::open`, which re-exports it.

use std::path::{Path, PathBuf};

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

/// Where `scripts/heavy.py` keeps its state: `NUCLEOS_HEAVY_DIR`, else `<home>/.nucleos/heavy`.
/// Mirrors heavy.py's `state_dir` (Python's `Path.home()`: `USERPROFILE` on Windows, `HOME`
/// elsewhere); it only names the directory. `None` when neither is known.
pub fn heavy_state_dir() -> Option<PathBuf> {
    let home_var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let home = std::env::var_os(home_var).map(PathBuf::from);
    heavy_state_dir_from(std::env::var_os("NUCLEOS_HEAVY_DIR"), home)
}

/// `heavy_state_dir` with its two inputs injected, so tests need not touch the environment.
pub fn heavy_state_dir_from(
    override_dir: Option<std::ffi::OsString>,
    home: Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(dir) = override_dir.filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    home.filter(|home| !home.as_os_str().is_empty())
        .map(|home| home.join(".nucleos").join("heavy"))
}

/// Where heavy.py keeps its cargo target pools (`.cargo-target-pool-<k>`): `NUCLEOS_HEAVY_TD_ROOT`,
/// else the dev home. Mirrors heavy.py's `_td_root`.
pub fn heavy_td_root() -> PathBuf {
    std::env::var_os("NUCLEOS_HEAVY_TD_ROOT")
        .filter(|root| !root.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(dev_home)
}

/// The extra writable directories a tree leaf run needs to run its self-check through
/// `scripts/heavy.py`, and nothing else:
/// - heavy's state dir,
/// - the run's `--filter-run` full-log dir,
/// - each `.cargo-target-pool-*` directory that already exists under `td_root` (each is the
///   `CARGO_TARGET_DIR` heavy hands to cargo), and
/// - `<dev>/scratch`, when `dev` exists (heavy's stall dumps and one-off logs).
///
/// Deliberately NOT the dev home: it also holds `run\` (the staged daemon `nucleos-core.exe`, which
/// a leaf could otherwise replace), `archive\` and `cargo-target\`. Missing inputs are skipped.
pub fn leaf_self_check_dirs(
    heavy: Option<PathBuf>,
    data_dir: Option<&Path>,
    run_id: i64,
    dev: &Path,
    td_root: &Path,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    dirs.extend(heavy);
    if let Some(data_dir) = data_dir {
        dirs.push(crate::execution::output_filter::run_log_dir(
            data_dir, run_id,
        ));
    }
    let mut pools: Vec<PathBuf> = std::fs::read_dir(td_root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".cargo-target-pool-")
                && entry.path().is_dir()
        })
        .map(|entry| entry.path())
        .collect();
    pools.sort();
    dirs.extend(pools);
    if dev.is_dir() {
        dirs.push(dev.join("scratch"));
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heavy_state_dir_prefers_the_env_override() {
        let dir = heavy_state_dir_from(Some("/x/heavy".into()), Some(PathBuf::from("/home/u")));
        assert_eq!(dir, Some(PathBuf::from("/x/heavy")));
    }

    #[test]
    fn heavy_state_dir_defaults_under_home_and_ignores_an_empty_override() {
        let expected = PathBuf::from("/home/u").join(".nucleos").join("heavy");
        assert_eq!(
            heavy_state_dir_from(None, Some(PathBuf::from("/home/u"))),
            Some(expected.clone())
        );
        assert_eq!(
            heavy_state_dir_from(Some("".into()), Some(PathBuf::from("/home/u"))),
            Some(expected)
        );
        assert_eq!(heavy_state_dir_from(None, None), None);
    }

    #[test]
    fn a_tree_leaf_gets_exactly_heavy_log_pool_and_scratch_dirs() {
        let dev = tempfile::tempdir().unwrap();
        for sub in [
            "run",
            "archive",
            ".cargo-target-pool-0",
            ".cargo-target-pool-1",
        ] {
            std::fs::create_dir(dev.path().join(sub)).unwrap();
        }
        // A file that merely looks like a pool, and an unrelated dir, are not granted.
        std::fs::write(dev.path().join(".cargo-target-pool-2"), b"x").unwrap();
        std::fs::create_dir(dev.path().join("cargo-target")).unwrap();
        let dirs = leaf_self_check_dirs(
            Some(PathBuf::from("/h")),
            Some(Path::new("/data")),
            7,
            dev.path(),
            dev.path(),
        );
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/h"),
                Path::new("/data").join("run-output").join("7"),
                dev.path().join(".cargo-target-pool-0"),
                dev.path().join(".cargo-target-pool-1"),
                dev.path().join("scratch"),
            ]
        );
        assert!(!dirs.iter().any(|dir| dir == dev.path()
            || dir.ends_with("run")
            || dir.ends_with("archive")
            || dir.ends_with("cargo-target")));
    }

    #[test]
    fn pools_come_from_a_separate_td_root_and_scratch_needs_an_existing_dev_home() {
        let td = tempfile::tempdir().unwrap();
        std::fs::create_dir(td.path().join(".cargo-target-pool-3")).unwrap();
        let missing_dev = td.path().join("no-dev-home");
        let dirs = leaf_self_check_dirs(None, None, 7, &missing_dev, td.path());
        assert_eq!(dirs, vec![td.path().join(".cargo-target-pool-3")]);
        assert!(!missing_dev.exists(), "nothing here creates the dev home");
    }

    #[test]
    fn unknown_heavy_or_data_dirs_and_a_missing_dev_home_yield_nothing() {
        let gone = Path::new("/nonexistent-dev-home-for-test");
        assert!(leaf_self_check_dirs(None, None, 7, gone, gone).is_empty());
    }
}
