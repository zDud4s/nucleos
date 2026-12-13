//! Relocation of tool caches into managed directories through the child environment.
//!
//! Every process the daemon launches (agent runs through `runs::run_env`, tree commands through
//! `tree_job::commands::heavy_invocation`) carries this block, so sccache, Go, npm and Playwright
//! write under `<dev home>/caches` and `<data dir>/browsers` instead of scattered user-global
//! folders. `CARGO_HOME`, rustup and pip are deliberately not relocated. The directories themselves
//! are created lazily by the resource service (`sites::ensure_dir`), never here.

use std::path::{Path, PathBuf};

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

/// The marker `heavy.py` reads: `1` while relocation applies, `0` when a project opted out.
const MARKER: &str = "NUCLEOS_CACHES_RELOCATE";
const MODCACHERW: &str = "-modcacherw";

/// The variables every launched process inherits; empty when relocation is off. `GOFLAGS` keeps
/// whatever this process's environment already holds and appends `-modcacherw` to it.
pub fn relocation_env(
    cfg: &ResourceConfig,
    dev_home: &Path,
    data_dir: &Path,
) -> Vec<(String, String)> {
    relocation_env_maybe_browsers(cfg, dev_home, Some(data_dir))
}

/// [`relocation_env`] for a data dir that may not resolve: without one only
/// `PLAYWRIGHT_BROWSERS_PATH` is left out.
pub(crate) fn relocation_env_maybe_browsers(
    cfg: &ResourceConfig,
    dev_home: &Path,
    data_dir: Option<&Path>,
) -> Vec<(String, String)> {
    let goflags = std::env::var("GOFLAGS").ok();
    relocation_env_with(cfg, dev_home, data_dir, goflags.as_deref())
}

/// The block for this process: the config from the environment, the machine's dev home and the
/// data dir.
pub fn process_relocation_env() -> Vec<(String, String)> {
    let data_dir = crate::data_dir::data_dir().ok();
    relocation_env_maybe_browsers(
        &ResourceConfig::from_env(),
        &crate::tree_job::open::dev_home(),
        data_dir.as_deref(),
    )
}

/// PURE: [`relocation_env`] with the existing `GOFLAGS` passed in.
fn relocation_env_with(
    cfg: &ResourceConfig,
    dev_home: &Path,
    data_dir: Option<&Path>,
    existing_goflags: Option<&str>,
) -> Vec<(String, String)> {
    if !cfg.relocate_on() {
        return Vec::new();
    }
    let caches = dev_home.join("caches");
    let text = |path: PathBuf| path.to_string_lossy().into_owned();
    let mut env = vec![
        ("SCCACHE_DIR".to_owned(), text(caches.join("sccache"))),
        (
            "SCCACHE_CACHE_SIZE".to_owned(),
            format!("{}G", cfg.sccache_cap_gb),
        ),
        ("GOMODCACHE".to_owned(), text(caches.join("go").join("mod"))),
        ("GOCACHE".to_owned(), text(caches.join("go").join("build"))),
        ("GOFLAGS".to_owned(), with_modcacherw(existing_goflags)),
        ("npm_config_cache".to_owned(), text(caches.join("npm"))),
    ];
    if let Some(data_dir) = data_dir {
        env.push((
            "PLAYWRIGHT_BROWSERS_PATH".to_owned(),
            text(data_dir.join("browsers")),
        ));
    }
    env.push((MARKER.to_owned(), "1".to_owned()));
    env
}

/// PURE: `existing` with `-modcacherw` appended, never replacing what was there.
fn with_modcacherw(existing: Option<&str>) -> String {
    let existing = existing.unwrap_or("").trim();
    if existing.split_whitespace().any(|flag| flag == MODCACHERW) {
        existing.to_owned()
    } else if existing.is_empty() {
        MODCACHERW.to_owned()
    } else {
        format!("{existing} {MODCACHERW}")
    }
}

/// Whether the project turned relocation off: `.nucleos/workflow/project.json` sets
/// `resources.caches.relocate` to `false`, nested or as one dotted key. A missing or unreadable
/// file is no opt-out.
pub fn project_opt_out(project_root: &Path) -> bool {
    let path = project_root
        .join(".nucleos")
        .join("workflow")
        .join("project.json");
    let Ok(bytes) = std::fs::read(&path) else {
        return false;
    };
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    let nested = json
        .pointer("/resources/caches/relocate")
        .and_then(serde_json::Value::as_bool);
    let dotted = json
        .get("resources.caches.relocate")
        .and_then(serde_json::Value::as_bool);
    nested.or(dotted) == Some(false)
}

/// Removes the relocation variables for a project that opted out, and leaves the marker at `0` so
/// a broker the child starts does not apply the block again from the daemon-written config.
#[allow(clippy::ptr_arg)]
pub fn apply_project_opt_out(env: &mut Vec<(String, String)>, project_root: &Path) {
    if !project_opt_out(project_root) {
        return;
    }
    env.retain(|(key, _)| !RELOCATED_KEYS.contains(&key.as_str()));
    env.push((MARKER.to_owned(), "0".to_owned()));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    fn block(goflags: Option<&str>) -> Vec<(String, String)> {
        relocation_env_with(
            &ResourceConfig::defaults(),
            Path::new("/dev-home"),
            Some(Path::new("/data")),
            goflags,
        )
    }

    fn write_project_json(root: &Path, body: &str) {
        let dir = root.join(".nucleos").join("workflow");
        // Test fixture only: production directories go through `sites::ensure_dir`.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("project.json"), body).unwrap();
    }

    #[test]
    fn relocation_env_names_every_pinned_variable() {
        let env = block(None);
        let keys: Vec<&str> = env.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(keys, RELOCATED_KEYS);
        let caches = Path::new("/dev-home").join("caches");
        let text = |path: PathBuf| path.to_string_lossy().into_owned();
        assert_eq!(
            value(&env, "SCCACHE_DIR"),
            Some(text(caches.join("sccache")).as_str())
        );
        assert_eq!(value(&env, "SCCACHE_CACHE_SIZE"), Some("20G"));
        assert_eq!(
            value(&env, "GOMODCACHE"),
            Some(text(caches.join("go").join("mod")).as_str())
        );
        assert_eq!(
            value(&env, "GOCACHE"),
            Some(text(caches.join("go").join("build")).as_str())
        );
        assert_eq!(value(&env, "GOFLAGS"), Some("-modcacherw"));
        assert_eq!(
            value(&env, "npm_config_cache"),
            Some(text(caches.join("npm")).as_str())
        );
        assert_eq!(
            value(&env, "PLAYWRIGHT_BROWSERS_PATH"),
            Some(text(Path::new("/data").join("browsers")).as_str())
        );
        assert_eq!(value(&env, "NUCLEOS_CACHES_RELOCATE"), Some("1"));
    }

    #[test]
    fn go_flags_append_modcacherw_to_existing_flags() {
        assert_eq!(
            value(&block(Some("-mod=vendor")), "GOFLAGS"),
            Some("-mod=vendor -modcacherw")
        );
        assert_eq!(
            value(&block(Some("-mod=vendor -modcacherw")), "GOFLAGS"),
            Some("-mod=vendor -modcacherw")
        );
        assert_eq!(value(&block(Some("  ")), "GOFLAGS"), Some("-modcacherw"));
    }

    #[test]
    fn cargo_home_and_rustup_are_not_relocated() {
        let env = block(None);
        for key in [
            "CARGO_HOME",
            "RUSTUP_HOME",
            "PIP_CACHE_DIR",
            "CARGO_TARGET_DIR",
        ] {
            assert_eq!(value(&env, key), None, "{key} must not be relocated");
        }
    }

    #[test]
    fn project_opt_out_removes_the_block() {
        let nested = tempfile::tempdir().unwrap();
        write_project_json(
            nested.path(),
            r#"{"state_dir":"x","resources":{"caches":{"relocate":false}}}"#,
        );
        let dotted = tempfile::tempdir().unwrap();
        write_project_json(dotted.path(), r#"{"resources.caches.relocate":false}"#);
        for root in [nested.path(), dotted.path()] {
            assert!(project_opt_out(root));
            let mut env = vec![("NUCLEOS_RUN_ID".to_owned(), "7".to_owned())];
            env.extend(block(None));
            apply_project_opt_out(&mut env, root);
            assert_eq!(
                env,
                vec![
                    ("NUCLEOS_RUN_ID".to_owned(), "7".to_owned()),
                    ("NUCLEOS_CACHES_RELOCATE".to_owned(), "0".to_owned()),
                ]
            );
        }

        // No file, a file that keeps relocation, and a broken file all leave the block alone.
        let kept = tempfile::tempdir().unwrap();
        write_project_json(kept.path(), r#"{"resources":{"caches":{"relocate":true}}}"#);
        let broken = tempfile::tempdir().unwrap();
        write_project_json(broken.path(), "{not json");
        let missing = tempfile::tempdir().unwrap();
        for root in [kept.path(), broken.path(), missing.path()] {
            assert!(!project_opt_out(root));
            let mut env = block(None);
            apply_project_opt_out(&mut env, root);
            assert_eq!(env, block(None));
        }
    }

    #[test]
    fn relocation_env_present_with_enabled_false() {
        let cfg = ResourceConfig {
            enabled: false,
            ..ResourceConfig::defaults()
        };
        let env = relocation_env_with(&cfg, Path::new("/d"), Some(Path::new("/x")), None);
        assert!(value(&env, "SCCACHE_DIR").is_some());

        let off = ResourceConfig {
            caches_relocate: false,
            ..ResourceConfig::defaults()
        };
        assert!(relocation_env_with(&off, Path::new("/d"), Some(Path::new("/x")), None).is_empty());
    }

    #[test]
    fn an_unresolved_data_dir_drops_only_the_browsers_path() {
        let env = relocation_env_with(&ResourceConfig::defaults(), Path::new("/d"), None, None);
        assert_eq!(value(&env, "PLAYWRIGHT_BROWSERS_PATH"), None);
        assert!(value(&env, "SCCACHE_DIR").is_some());
    }
}
