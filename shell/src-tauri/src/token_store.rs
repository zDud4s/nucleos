//! Where the shell reads the daemon's token from: the same place the daemon put it.
//!
//! MIRROR of `core/crates/nucleos-base/src/token_store.rs`, which is the authority. The shell does
//! not depend on `nucleos-base` (nor on `directories`), so the derivation is repeated here and both
//! copies assert the same test vectors. A change to one is a change to both.
//!
//! - Default: the system credential store, service `nucleos`, key `daemon-token`.
//! - `NUCLEOS_DATA_DIR` naming a directory other than the platform default: key
//!   `daemon-token@<first 12 hex digits of the FNV-1a 64 of the canonical dir>`.
//! - `NUCLEOS_TOKEN_STORE=file`: the file `<data dir>/daemon-token`, read back trimmed.
//! - Any other `NUCLEOS_TOKEN_STORE` value is an error, never a silent fallback.

use std::path::{Path, PathBuf};

/// The credential store service every NucleOS secret lives under.
pub const SERVICE: &str = "nucleos";
/// The daemon token's key in the credential store, for the default data dir.
pub const TOKEN_KEY: &str = "daemon-token";
/// The variable that picks the store.
pub const STORE_VAR: &str = "NUCLEOS_TOKEN_STORE";
/// The variable that moves the data dir.
pub const DATA_DIR_VAR: &str = "NUCLEOS_DATA_DIR";
/// The token file's name inside the data dir, in file mode.
pub const TOKEN_FILE: &str = "daemon-token";

/// Which store the daemon token is in, resolved to a concrete key or path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenStore {
    /// The system credential store, under [`SERVICE`] and this key.
    Credential { key: String },
    /// A file the daemon wrote.
    File { path: PathBuf },
}

/// The two kinds the variable can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StoreKind {
    Credential,
    File,
}

/// PURE: the kind `NUCLEOS_TOKEN_STORE` names. Unset, empty and `os` are the default.
fn store_kind(value: Option<&str>) -> Result<StoreKind, String> {
    let value = value
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_default();
    match value.as_str() {
        "" | "os" => Ok(StoreKind::Credential),
        "file" => Ok(StoreKind::File),
        other => Err(format!(
            "{STORE_VAR}={other} is not a token store: set it to `file` to keep the daemon token \
             in a file under the data directory, or leave it unset for the system credential store"
        )),
    }
}

/// PURE: the first 12 hex digits of the 64-bit FNV-1a of `text`.
fn short_hash(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")[..12].to_owned()
}

/// PURE: the credential store key for a data dir (both paths already canonical).
fn credential_key(override_dir: Option<&Path>, default_dir: Option<&Path>) -> String {
    match override_dir {
        Some(dir) if Some(dir) != default_dir => {
            format!("{TOKEN_KEY}@{}", short_hash(&dir.to_string_lossy()))
        }
        _ => TOKEN_KEY.to_owned(),
    }
}

/// PURE: the store, given the two variables, the platform default data dir and how to
/// canonicalize a path. An empty `NUCLEOS_DATA_DIR` is not an override.
fn select(
    store_var: Option<&str>,
    data_dir_var: Option<&str>,
    default_dir: Option<&Path>,
    canonicalize: impl Fn(&Path) -> PathBuf,
) -> Result<TokenStore, String> {
    let override_dir = data_dir_var
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from);
    match store_kind(store_var)? {
        StoreKind::File => {
            let dir = override_dir
                .or_else(|| default_dir.map(Path::to_path_buf))
                .ok_or_else(|| {
                    "could not resolve the data directory for the token file".to_owned()
                })?;
            Ok(TokenStore::File {
                path: dir.join(TOKEN_FILE),
            })
        }
        StoreKind::Credential => {
            let override_dir = override_dir.map(|dir| canonicalize(&dir));
            let default_dir = default_dir.map(&canonicalize);
            Ok(TokenStore::Credential {
                key: credential_key(override_dir.as_deref(), default_dir.as_deref()),
            })
        }
    }
}

/// The canonical form of a data dir, or the path as given when it does not exist (yet).
fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// PURE: the default data dir `directories::ProjectDirs::from("dev", "nucleos", "NucleOS")` gives
/// as its local data dir on `os` (a `std::env::consts::OS` value), from environment variables.
///
/// Every platform is one branch of one function so all of them are tested on any machine.
fn default_data_dir_for(os: &str, var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let set = |name: &str| {
        var(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    match os {
        "windows" => {
            set("LOCALAPPDATA").map(|dir| dir.join("nucleos").join("NucleOS").join("data"))
        }
        "macos" => set("HOME").map(|home| {
            home.join("Library")
                .join("Application Support")
                .join("dev.nucleos.NucleOS")
        }),
        // Absolute in the unix sense, spelled out so the test reads the same on a Windows host.
        _ => set("XDG_DATA_HOME")
            .filter(|dir| dir.to_string_lossy().starts_with('/'))
            .or_else(|| set("HOME").map(|home| home.join(".local").join("share")))
            .map(|dir| dir.join("nucleos")),
    }
}

/// The store THIS process uses, from its environment.
pub fn current() -> Result<TokenStore, String> {
    let var = |name: &str| std::env::var(name).ok();
    let default_dir = default_data_dir_for(std::env::consts::OS, var);
    select(
        var(STORE_VAR).as_deref(),
        var(DATA_DIR_VAR).as_deref(),
        default_dir.as_deref(),
        canonical,
    )
}

/// The token in a file, trimmed; `None` when the file is missing or blank.
pub fn read_token_file(path: &Path) -> std::io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let token = text.trim();
            Ok((!token.is_empty()).then(|| token.to_owned()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same(path: &Path) -> PathBuf {
        path.to_path_buf()
    }

    #[test]
    fn the_store_variable_picks_the_kind_and_refuses_what_it_does_not_know() {
        assert_eq!(store_kind(None), Ok(StoreKind::Credential));
        assert_eq!(store_kind(Some("os")), Ok(StoreKind::Credential));
        assert_eq!(store_kind(Some(" FILE ")), Ok(StoreKind::File));
        let refused = store_kind(Some("flie")).unwrap_err();
        assert!(refused.contains("NUCLEOS_TOKEN_STORE=flie"), "{refused}");
    }

    /// The same vectors as `core/crates/nucleos-base/src/token_store.rs`.
    #[test]
    fn the_short_hash_matches_the_core_copy() {
        assert_eq!(short_hash(""), "cbf29ce48422");
        assert_eq!(short_hash("/srv/nucleos-test"), "7dac12635105");
    }

    #[test]
    fn keys_match_the_core_copy() {
        let default = Path::new("/home/me/.local/share/nucleos");
        let other = Path::new("/srv/nucleos-test");
        assert_eq!(credential_key(None, Some(default)), "daemon-token");
        assert_eq!(credential_key(Some(default), Some(default)), "daemon-token");
        assert_eq!(
            credential_key(Some(other), Some(default)),
            "daemon-token@7dac12635105"
        );
        assert_eq!(
            credential_key(Some(other), None),
            "daemon-token@7dac12635105"
        );
        assert_eq!(
            select(None, Some(""), Some(default), same),
            Ok(TokenStore::Credential {
                key: "daemon-token".to_owned()
            })
        );
    }

    #[test]
    fn file_mode_paths_match_the_core_copy() {
        assert_eq!(
            select(
                Some("file"),
                Some("/srv/x"),
                Some(Path::new("default-dir")),
                same
            ),
            Ok(TokenStore::File {
                path: Path::new("/srv/x").join("daemon-token")
            })
        );
        assert_eq!(
            select(Some("file"), None, Some(Path::new("default-dir")), same),
            Ok(TokenStore::File {
                path: Path::new("default-dir").join("daemon-token")
            })
        );
        assert!(select(Some("file"), None, None, same).is_err());
        assert!(select(Some("vault"), None, Some(Path::new("d")), same).is_err());
    }

    #[test]
    fn the_default_data_dir_matches_directories_on_each_platform() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        assert_eq!(
            default_data_dir_for(
                "windows",
                env(&[("LOCALAPPDATA", "C:/Users/me/AppData/Local")])
            ),
            Some(
                PathBuf::from("C:/Users/me/AppData/Local")
                    .join("nucleos")
                    .join("NucleOS")
                    .join("data")
            )
        );
        assert_eq!(
            default_data_dir_for("macos", env(&[("HOME", "/Users/me")])),
            Some(PathBuf::from(
                "/Users/me/Library/Application Support/dev.nucleos.NucleOS"
            ))
        );
        assert_eq!(
            default_data_dir_for("linux", env(&[("HOME", "/home/me")])),
            Some(PathBuf::from("/home/me/.local/share/nucleos"))
        );
        assert_eq!(
            default_data_dir_for(
                "linux",
                env(&[("HOME", "/home/me"), ("XDG_DATA_HOME", "/data")])
            ),
            Some(PathBuf::from("/data/nucleos"))
        );
        // A relative XDG_DATA_HOME is ignored, as the XDG spec and `directories` say.
        assert_eq!(
            default_data_dir_for(
                "linux",
                env(&[("HOME", "/home/me"), ("XDG_DATA_HOME", "rel")])
            ),
            Some(PathBuf::from("/home/me/.local/share/nucleos"))
        );
        assert_eq!(default_data_dir_for("windows", env(&[])), None);
    }

    #[test]
    fn a_token_file_is_read_trimmed_and_a_missing_one_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(TOKEN_FILE);
        assert_eq!(read_token_file(&path).unwrap(), None);
        std::fs::write(&path, "  ctl_abc\n").unwrap();
        assert_eq!(read_token_file(&path).unwrap().as_deref(), Some("ctl_abc"));
        std::fs::write(&path, "\n").unwrap();
        assert_eq!(read_token_file(&path).unwrap(), None);
    }
}
