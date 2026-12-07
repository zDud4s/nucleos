//! Where the daemon's own token lives: the one place that decides it.
//!
//! The default is the system credential store (Windows Credential Manager, the macOS login
//! Keychain, the Secret Service on Linux), service `nucleos`, key `daemon-token` — unchanged from
//! before this module existed. Two things can move it:
//!
//! - `NUCLEOS_TOKEN_STORE=file` keeps the token in `<data dir>/daemon-token` instead: a file
//!   created `0600` on unix, written atomically, read back trimmed. Opt-in, for headless, SSH and
//!   CI machines (where no keychain is unlocked) and for test instances.
//! - `NUCLEOS_DATA_DIR` naming a directory other than the platform default scopes the credential
//!   store item to that directory (`daemon-token@<hash>`), so a second instance no longer reads and
//!   overwrites the primary's token. The default data dir keeps the exact key `daemon-token`.
//!
//! Any other value of `NUCLEOS_TOKEN_STORE` is refused with a sentence rather than silently falling
//! back: a typo in a CI job would otherwise reach for a keychain that is not there and fail with a
//! message about the keychain, not about the variable.
//!
//! MIRRORED in `shell/src-tauri/src/token_store.rs` (the shell does not depend on this crate). The
//! two must derive the same key and the same file path; both copies assert the same test vectors.

use std::io::Write;
use std::path::{Path, PathBuf};

/// The credential store service every NucleOS secret lives under.
pub const SERVICE: &str = "nucleos";
/// The daemon token's key in the credential store, for the default data dir.
pub const TOKEN_KEY: &str = "daemon-token";
/// The variable that picks the store.
pub const STORE_VAR: &str = "NUCLEOS_TOKEN_STORE";
/// The variable that moves the data dir (`daemon_client::DATA_DIR_VAR` in `nucleos-core`).
pub const DATA_DIR_VAR: &str = "NUCLEOS_DATA_DIR";
/// The token file's name inside the data dir, in file mode.
pub const TOKEN_FILE: &str = "daemon-token";

/// Which store the daemon token is in, resolved to a concrete key or path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenStore {
    /// The system credential store, under [`SERVICE`] and this key.
    Credential { key: String },
    /// A file, created `0600` on unix.
    File { path: PathBuf },
}

impl TokenStore {
    /// Where the token is, in words for a log line. Never the token itself.
    pub fn describe(&self) -> String {
        match self {
            TokenStore::Credential { key } => {
                format!("the system credential store (service {SERVICE}, key {key})")
            }
            TokenStore::File { path } => format!("the file {}", path.display()),
        }
    }
}

/// The two kinds the variable can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreKind {
    Credential,
    File,
}

/// PURE: the kind `NUCLEOS_TOKEN_STORE` names. Unset, empty and `os` are the default; `file` is the
/// file store; anything else is refused (see the module comment for why it does not fall back).
pub fn store_kind(value: Option<&str>) -> Result<StoreKind, String> {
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

/// PURE: a short, stable hash of `text` — the first 12 hex digits of its 64-bit FNV-1a.
///
/// FNV-1a and not a std hasher: `DefaultHasher` is not guaranteed stable across Rust releases,
/// and this value names a credential store item that must outlive any one build.
pub fn short_hash(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")[..12].to_owned()
}

/// PURE: the credential store key for a data dir. `override_dir` and `default_dir` are already
/// canonical; an override equal to the default (or no override) keeps [`TOKEN_KEY`] exactly.
pub fn credential_key(override_dir: Option<&Path>, default_dir: Option<&Path>) -> String {
    match override_dir {
        Some(dir) if Some(dir) != default_dir => {
            format!("{TOKEN_KEY}@{}", short_hash(&dir.to_string_lossy()))
        }
        _ => TOKEN_KEY.to_owned(),
    }
}

/// PURE: the store, given the two variables, the platform default data dir and how to
/// canonicalize a path (the real one is [`canonical`]).
///
/// An empty `NUCLEOS_DATA_DIR` is not an override, as in `nucleos-core`'s `data_dir::data_dir_from`.
pub fn select(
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
pub fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The platform default data dir: `ProjectDirs::from("dev", "nucleos", "NucleOS")`'s local data
/// dir, as `nucleos-core`'s `data_dir::default_data_dir` resolves it.
pub fn default_data_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("dev", "nucleos", "NucleOS")
        .map(|dirs| dirs.data_local_dir().to_path_buf())
}

/// The store THIS process uses, from its environment.
pub fn current() -> Result<TokenStore, String> {
    select(
        std::env::var(STORE_VAR).ok().as_deref(),
        std::env::var(DATA_DIR_VAR).ok().as_deref(),
        default_data_dir().as_deref(),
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

/// Writes the token to `path` atomically: a sibling temp file (`0600` on unix) that is synced and
/// then renamed over the target, so a reader never sees half a token.
pub fn write_token_file(path: &Path, token: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut temp_name = path.as_os_str().to_owned();
    temp_name.push(format!(".tmp-{}", std::process::id()));
    let temp = PathBuf::from(temp_name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| {
        let mut file = options.open(&temp)?;
        // A stale temp file keeps its old mode through `truncate`: say 0600 again.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(token.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// The daemon token from `store`, `None` when none is stored yet.
pub fn load_from(store: &TokenStore) -> Result<Option<String>, String> {
    match store {
        TokenStore::Credential { key } => {
            crate::secrets::load_secret(key).map_err(|error| error.to_string())
        }
        TokenStore::File { path } => read_token_file(path)
            .map_err(|error| format!("could not read {}: {error}", path.display())),
    }
}

/// The daemon token of THIS process's store, `None` when none is stored yet. Every reader of the
/// daemon token (CLI, health readout) goes through here.
pub fn load_daemon_token() -> Result<Option<String>, String> {
    load_from(&current()?)
}

/// The sentence a daemon in file mode prints before refusing to start.
fn file_unavailable_message(path: &Path, error: &str) -> String {
    format!(
        "nucleos-core cannot start: the token file {} could not be used ({error}). \
         {STORE_VAR}=file keeps the daemon token there; unset it to use the system credential store.",
        path.display()
    )
}

/// The daemon's own token at startup from `store`: the stored one, or a fresh one that was stored,
/// or the sentence to refuse with. The credential branch is exactly `secrets::daemon_token`.
pub fn startup_token(store: &TokenStore, mint: impl FnOnce() -> String) -> Result<String, String> {
    match store {
        TokenStore::Credential { key } => {
            crate::secrets::daemon_token(crate::secrets::load_secret(key), mint, |fresh| {
                crate::secrets::store_secret(key, fresh)
            })
        }
        TokenStore::File { path } => {
            let failed = |error: std::io::Error| file_unavailable_message(path, &error.to_string());
            match read_token_file(path).map_err(failed)? {
                Some(existing) => Ok(existing),
                None => {
                    let fresh = mint();
                    write_token_file(path, &fresh).map_err(failed)?;
                    Ok(fresh)
                }
            }
        }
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
        assert_eq!(store_kind(Some("")), Ok(StoreKind::Credential));
        assert_eq!(store_kind(Some("os")), Ok(StoreKind::Credential));
        assert_eq!(store_kind(Some("file")), Ok(StoreKind::File));
        assert_eq!(store_kind(Some(" FILE ")), Ok(StoreKind::File));
        let refused = store_kind(Some("flie")).unwrap_err();
        assert!(refused.contains("NUCLEOS_TOKEN_STORE=flie"), "{refused}");
    }

    /// The same vectors are asserted by the shell's mirror (`shell/src-tauri/src/token_store.rs`).
    #[test]
    fn the_short_hash_is_stable_fnv1a() {
        assert_eq!(short_hash(""), "cbf29ce48422");
        assert_eq!(short_hash("/srv/nucleos-test"), "7dac12635105");
    }

    #[test]
    fn the_default_data_dir_keeps_the_exact_key() {
        let default = Path::new("/home/me/.local/share/nucleos");
        assert_eq!(credential_key(None, Some(default)), "daemon-token");
        assert_eq!(credential_key(Some(default), Some(default)), "daemon-token");
        assert_eq!(credential_key(None, None), "daemon-token");
    }

    #[test]
    fn another_data_dir_scopes_the_key() {
        let default = Path::new("/home/me/.local/share/nucleos");
        let other = Path::new("/srv/nucleos-test");
        assert_eq!(
            credential_key(Some(other), Some(default)),
            "daemon-token@7dac12635105"
        );
        // A default that could not be resolved cannot be equal to the override.
        assert_eq!(
            credential_key(Some(other), None),
            "daemon-token@7dac12635105"
        );
    }

    #[test]
    fn select_without_variables_is_the_unscoped_credential_store() {
        let default = Path::new("default-dir");
        assert_eq!(
            select(None, None, Some(default), same),
            Ok(TokenStore::Credential {
                key: "daemon-token".to_owned()
            })
        );
        // An empty override is not an override.
        assert_eq!(
            select(None, Some(""), Some(default), same),
            Ok(TokenStore::Credential {
                key: "daemon-token".to_owned()
            })
        );
    }

    #[test]
    fn select_compares_canonical_forms() {
        // The override spells the default differently; canonicalizing makes them equal.
        let canon = |path: &Path| {
            if path == Path::new("alias-of-default") {
                PathBuf::from("default-dir")
            } else {
                path.to_path_buf()
            }
        };
        assert_eq!(
            select(
                None,
                Some("alias-of-default"),
                Some(Path::new("default-dir")),
                canon
            ),
            Ok(TokenStore::Credential {
                key: "daemon-token".to_owned()
            })
        );
        assert_eq!(
            select(
                None,
                Some("/srv/nucleos-test"),
                Some(Path::new("default-dir")),
                canon
            ),
            Ok(TokenStore::Credential {
                key: "daemon-token@7dac12635105".to_owned()
            })
        );
    }

    #[test]
    fn file_mode_puts_the_token_under_the_data_dir() {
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
    fn a_token_file_roundtrips_trimmed_and_a_missing_one_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join(TOKEN_FILE);
        assert_eq!(read_token_file(&path).unwrap(), None);
        write_token_file(&path, "ctl_abc").unwrap();
        assert_eq!(read_token_file(&path).unwrap().as_deref(), Some("ctl_abc"));
        std::fs::write(&path, "  ctl_def\n").unwrap();
        assert_eq!(read_token_file(&path).unwrap().as_deref(), Some("ctl_def"));
        write_token_file(&path, "ctl_ghi").unwrap();
        assert_eq!(read_token_file(&path).unwrap().as_deref(), Some("ctl_ghi"));
        // Only the token file is left: the temp sibling was renamed away.
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from(TOKEN_FILE)]);
    }

    #[cfg(unix)]
    #[test]
    fn a_token_file_is_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(TOKEN_FILE);
        write_token_file(&path, "ctl_abc").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn file_mode_startup_mints_once_then_reuses() {
        let dir = tempfile::tempdir().unwrap();
        let store = TokenStore::File {
            path: dir.path().join(TOKEN_FILE),
        };
        assert_eq!(
            startup_token(&store, || "fresh".to_owned()),
            Ok("fresh".to_owned())
        );
        assert_eq!(
            startup_token(&store, || panic!("minted twice")),
            Ok("fresh".to_owned())
        );
        assert_eq!(load_from(&store), Ok(Some("fresh".to_owned())));
    }
}
