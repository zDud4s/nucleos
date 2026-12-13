//! The pool limits the daemon writes for `scripts/heavy.py` to enforce.
//!
//! The file is `<dev home>/resources/heavy_config.json`, shaped
//! `{"version":1,"pool":{"target_disk_gb":..,"slot_cap_gb":..},"caches":{"relocate":..,"env":{..}}}`.
//! The keys are a contract with `heavy.py` (`scripts/heavy_pool_cap.py`): `caches.env` is the
//! relocation block as a map, so the broker needs no knowledge of the paths. Written at service
//! start; the `resources` directory is created by the resource service (`sites::ensure_dir`), not
//! here, so a missing directory surfaces as the write's `NotFound`.

use std::path::Path;

use crate::resources::config::ResourceConfig;

/// Where the config lives, relative to the dev home.
pub const FILE: &str = "resources/heavy_config.json";

/// The schema version `heavy.py` checks before trusting the file.
const VERSION: u64 = 1;

/// Writes the broker's config atomically: a reader sees the previous file or this one, never a
/// prefix.
pub fn write_heavy_config(cfg: &ResourceConfig, dev_home: &Path) -> std::io::Result<()> {
    let data_dir = crate::data_dir::data_dir().ok();
    write_heavy_config_with(cfg, dev_home, data_dir.as_deref())
}

/// [`write_heavy_config`] with the data dir passed in, so tests never resolve the real one.
fn write_heavy_config_with(
    cfg: &ResourceConfig,
    dev_home: &Path,
    data_dir: Option<&Path>,
) -> std::io::Result<()> {
    let env = crate::resources::caches::relocation_env_maybe_browsers(cfg, dev_home, data_dir);
    let json = heavy_config_json(cfg, env);
    let bytes = serde_json::to_vec_pretty(&json).map_err(std::io::Error::other)?;
    crate::storage::write_atomic(&dev_home.join(FILE), &bytes)
}

/// PURE: the document, from the config and its relocation block.
fn heavy_config_json(cfg: &ResourceConfig, env: Vec<(String, String)>) -> serde_json::Value {
    let env: serde_json::Map<String, serde_json::Value> = env
        .into_iter()
        .map(|(key, value)| (key, serde_json::Value::String(value)))
        .collect();
    serde_json::json!({
        "version": VERSION,
        "pool": {
            "target_disk_gb": cfg.pool_target_disk_gb,
            "slot_cap_gb": cfg.pool_slot_cap_gb,
        },
        "caches": {
            "relocate": cfg.relocate_on(),
            "env": env,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The dev home with its `resources` directory, which production gets from `sites::ensure_dir`.
    fn dev_home() -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        // Test fixture only.
        std::fs::create_dir_all(home.path().join("resources")).unwrap();
        home
    }

    fn read(home: &Path) -> serde_json::Value {
        let bytes = std::fs::read(home.join(FILE)).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn writes_the_documented_shape() {
        let home = dev_home();
        let data = tempfile::tempdir().unwrap();
        let cfg = ResourceConfig::defaults();
        write_heavy_config_with(&cfg, home.path(), Some(data.path())).unwrap();

        let json = read(home.path());
        assert_eq!(json["version"], 1);
        assert_eq!(json["pool"]["target_disk_gb"], 60);
        assert_eq!(json["pool"]["slot_cap_gb"], 30);
        assert_eq!(json["caches"]["relocate"], true);
        let env = json["caches"]["env"].as_object().expect("env is a map");
        let sccache = home.path().join("caches").join("sccache");
        assert_eq!(env["SCCACHE_DIR"], sccache.to_string_lossy().as_ref());
        assert_eq!(env["SCCACHE_CACHE_SIZE"], "20G");
        let browsers = data.path().join("browsers");
        assert_eq!(
            env["PLAYWRIGHT_BROWSERS_PATH"],
            browsers.to_string_lossy().as_ref()
        );
        assert_eq!(env["NUCLEOS_CACHES_RELOCATE"], "1");
        for key in crate::resources::caches::RELOCATED_KEYS {
            assert!(env.contains_key(key), "{key} missing from caches.env");
        }
        let top: Vec<&str> = json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(top.len(), 3, "only version, pool and caches: {top:?}");
    }

    #[test]
    fn rewrite_is_atomic_and_idempotent() {
        let home = dev_home();
        let cfg = ResourceConfig::defaults();
        write_heavy_config_with(&cfg, home.path(), None).unwrap();
        let first = std::fs::read(home.path().join(FILE)).unwrap();
        write_heavy_config_with(&cfg, home.path(), None).unwrap();
        let second = std::fs::read(home.path().join(FILE)).unwrap();
        assert_eq!(first, second);

        // Nothing staged is left behind beside the file.
        let names: Vec<String> = std::fs::read_dir(home.path().join("resources"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["heavy_config.json".to_owned()]);

        // A changed config replaces the file whole.
        let smaller = ResourceConfig {
            pool_target_disk_gb: 40,
            ..ResourceConfig::defaults()
        };
        write_heavy_config_with(&smaller, home.path(), None).unwrap();
        assert_eq!(read(home.path())["pool"]["target_disk_gb"], 40);
    }

    #[test]
    fn caches_env_empty_when_relocation_is_off() {
        let home = dev_home();
        let cfg = ResourceConfig {
            caches_relocate: false,
            ..ResourceConfig::defaults()
        };
        write_heavy_config_with(&cfg, home.path(), None).unwrap();
        let json = read(home.path());
        assert_eq!(json["caches"]["relocate"], false);
        assert_eq!(json["caches"]["env"], serde_json::json!({}));
    }
}
