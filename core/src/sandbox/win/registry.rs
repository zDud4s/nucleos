//! The registered install list: every change the installer makes to the machine is appended here
//! BEFORE it is made, so an uninstall can undo exactly what may have happened, newest first.
//!
//! Pure and OS independent: a serde structure persisted as a JSON file under the data dir. Nothing
//! here touches an account, a group or the registry.

use serde::{Deserialize, Serialize};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// File name of the list inside the data dir.
pub const FILE: &str = "sandbox-install.json";

/// File name of the lock every writer of the list holds around load, change and save.
pub const LOCK_FILE: &str = "sandbox-install.lock";

/// The exclusive, cross-process hold on the list. Released on drop.
#[derive(Debug)]
pub struct ListLock {
    _file: std::fs::File,
}

/// Takes the lock under `data_dir`, waiting for whoever holds it. Not reentrant: a second call
/// while this process already holds it blocks.
pub fn lock(data_dir: &Path) -> io::Result<ListLock> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(data_dir.join(LOCK_FILE))?;
    file.lock()?;
    Ok(ListLock { _file: file })
}

/// One change the installer makes (or is about to make).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Change {
    /// A local group was created.
    Group { name: String },
    /// A local account was created.
    Account { name: String },
    /// An account was added to a group.
    Membership { group: String, account: String },
    /// An access entry was granted on a path to an account or group.
    Grant { path: String, principal: String },
    /// One file access entry, exactly as written.
    Ace { record: super::acl::AceRecord },
    /// Anything else, described in words.
    Other { what: String },
}

/// The list: entries in the order they were registered.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallRegistry {
    pub entries: Vec<Change>,
    /// The `(daemon, proxy)` loopback ports the WFP filters were built for. `None` when no filters
    /// are installed, or the install predates this field (the ports are then unknown).
    #[serde(default)]
    pub filter_ports: Option<(u16, u16)>,
}

impl InstallRegistry {
    /// Appends a change; call it before making the change.
    pub fn append(&mut self, change: Change) {
        self.entries.push(change);
    }

    /// The entries newest first: the order an uninstall undoes them.
    pub fn reversed(&self) -> impl Iterator<Item = &Change> {
        self.entries.iter().rev()
    }

    /// Path of the list under `data_dir`.
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join(FILE)
    }

    /// Loads the list; a missing file is an empty list.
    pub fn load(data_dir: &Path) -> io::Result<Self> {
        match std::fs::read(Self::path(data_dir)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    /// Persists the list (written to a temp file, then renamed over the old one).
    pub fn save(&self, data_dir: &Path) -> io::Result<()> {
        let path = Self::path(data_dir);
        let tmp = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&bytes)?;
        // On disk before the rename, so a crash cannot leave an empty list under the real name.
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, &path)
    }

    /// Appends and persists in one step, so the entry is on disk before the change is made.
    pub fn append_and_save(&mut self, data_dir: &Path, change: Change) -> io::Result<()> {
        self.append(change);
        self.save(data_dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_install_list_round_trips_and_reads_in_reverse() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            InstallRegistry::load(dir.path())
                .unwrap()
                .entries
                .is_empty()
        );

        let mut list = InstallRegistry::default();
        let group = Change::Group {
            name: "nucleos-sbx".into(),
        };
        let account = Change::Account {
            name: "nucleos-sbx-1".into(),
        };
        let member = Change::Membership {
            group: "nucleos-sbx".into(),
            account: "nucleos-sbx-1".into(),
        };
        list.append_and_save(dir.path(), group.clone()).unwrap();
        list.append_and_save(dir.path(), account).unwrap();
        list.append_and_save(dir.path(), member.clone()).unwrap();

        let loaded = InstallRegistry::load(dir.path()).unwrap();
        assert_eq!(loaded, list);
        let order: Vec<_> = loaded.reversed().collect();
        assert_eq!(order[0], &member);
        assert_eq!(order[2], &group);
    }
}
