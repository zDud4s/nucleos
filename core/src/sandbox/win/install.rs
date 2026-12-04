//! Windows sandbox install and uninstall, driven by the registered install list.
//!
//! Every change is appended to the list AND saved BEFORE it is made; uninstall reverts the list
//! newest first. The machine is reached through [`SandboxOs`] (the real adapter calls the Win32
//! `Net*` APIs; the tests use a fake), passwords go to the credential manager through
//! [`SecretStore`]. Uninstall removes exactly the accounts the list pins by name, never a name it
//! finds by pattern.

use std::path::Path;

use super::accounts::{self, DEFAULT_POOL_SIZE};
use super::acl::{self, AceRecord, AceSpec, Applied};
use super::registry::{self, Change, InstallRegistry};
use super::wfp;
use crate::secrets::SecretStore;

/// The local group every sandbox account belongs to.
pub const GROUP: &str = "NucleOS Sandbox";

/// Credential-manager key of an account's password.
pub fn secret_key(account: &str) -> String {
    format!("nucleos-sandbox-account/{account}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OsError {
    /// The object to create already exists (it is not ours: never adopted).
    AlreadyExists,
    /// The object to remove is already gone.
    NotFound,
    Other(String),
}

/// The machine operations the installer needs. Blocking, one call per change.
pub trait SandboxOs {
    fn create_group(&self, name: &str) -> Result<(), OsError>;
    fn delete_group(&self, name: &str) -> Result<(), OsError>;
    fn create_account(&self, name: &str, password: &str) -> Result<(), OsError>;
    fn delete_account(&self, name: &str) -> Result<(), OsError>;
    fn add_member(&self, group: &str, account: &str) -> Result<(), OsError>;
    fn remove_member(&self, group: &str, account: &str) -> Result<(), OsError>;
    /// The SID of the group `name`, as a string.
    fn group_sid(&self, name: &str) -> Result<String, OsError>;
    /// Whether exactly this entry is already on its object.
    fn has_ace(&self, record: &AceRecord) -> Result<bool, OsError>;
    /// Writes the entry `spec` describes on `path`, and says whether it was already there.
    fn add_ace(&self, path: &Path, spec: &AceSpec) -> Result<Applied, OsError>;
    /// Removes the entry; one that is not there is not an error.
    fn remove_ace(&self, record: &AceRecord) -> Result<(), OsError>;
    /// Creates every persistent WFP object of [`wfp::items`] for `group`, all or none.
    fn add_wfp(&self, group: &str, ports: wfp::Ports) -> Result<(), OsError>;
    /// Removes one WFP object by key.
    fn remove_wfp(&self, item: wfp::Item) -> Result<(), OsError>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum InstallError {
    Os { step: String, error: OsError },
    Secret { step: String, message: String },
    List(String),
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InstallError::Os { step, error } => write!(f, "{step}: {error:?}"),
            InstallError::Secret { step, message } => write!(f, "{step}: {message}"),
            InstallError::List(m) => write!(f, "install list: {m}"),
        }
    }
}

fn list_err(e: std::io::Error) -> InstallError {
    InstallError::List(e.to_string())
}

/// Writes the entry, then makes the change. If the OS says the object already exists, the entry
/// is taken back out (the object is not ours, so uninstall must never touch it).
fn registered(
    list: &mut InstallRegistry,
    data_dir: &Path,
    change: Change,
    step: String,
    make: impl FnOnce() -> Result<(), OsError>,
) -> Result<(), InstallError> {
    list.append_and_save(data_dir, change).map_err(list_err)?;
    match make() {
        Ok(()) => Ok(()),
        Err(error) => {
            if error == OsError::AlreadyExists {
                list.entries.pop();
                list.save(data_dir).map_err(list_err)?;
            }
            Err(InstallError::Os { step, error })
        }
    }
}

/// Registers every WFP object (provider, sublayer, filters) on the list, saved, and only then
/// creates them in one transaction. A crash in between leaves entries for objects that may not
/// exist, which uninstall counts as reverted (`NotFound`).
fn install_filters(
    os: &dyn SandboxOs,
    list: &mut InstallRegistry,
    data_dir: &Path,
) -> Result<(), InstallError> {
    let ports = wfp::Ports::current();
    // The filters bake these ports in; launch compares them with the daemon's ports later.
    list.filter_ports = Some((ports.daemon, ports.proxy));
    for item in wfp::items(ports) {
        list.append(Change::Other {
            what: wfp::entry(item),
        });
    }
    list.save(data_dir).map_err(list_err)?;
    match os.add_wfp(GROUP, ports) {
        Ok(()) => Ok(()),
        Err(error) => {
            // The transaction is all or none: on AlreadyExists the objects are not ours, so the
            // entries come back off and uninstall never touches them.
            if error == OsError::AlreadyExists {
                let keep = list.entries.len() - wfp::items(ports).len();
                list.entries.truncate(keep);
                list.filter_ports = None;
                list.save(data_dir).map_err(list_err)?;
            }
            Err(InstallError::Os {
                step: "create the WFP filters".into(),
                error,
            })
        }
    }
}

/// Why a sandboxed launch must be refused: the WFP filters were installed for other loopback ports
/// than the daemon uses now, so the group would be blocked from the daemon. `None` when the ports
/// agree, or when none are recorded (an older install, or no filters): unknown, so allowed.
pub fn ports_mismatch(data_dir: &Path) -> Option<String> {
    ports_mismatch_for(data_dir, wfp::Ports::current())
}

fn ports_mismatch_for(data_dir: &Path, now: wfp::Ports) -> Option<String> {
    // An unreadable list says nothing about the ports: unknown, so allowed.
    let (daemon, proxy) = InstallRegistry::load(data_dir).ok()?.filter_ports?;
    if (daemon, proxy) == (now.daemon, now.proxy) {
        return None;
    }
    Some(format!(
        "the sandbox network filters were installed for daemon port {daemon} / proxy port {proxy} \
         but the daemon now uses daemon port {} / proxy port {}; re-run `sandbox install` as \
         administrator",
        now.daemon, now.proxy
    ))
}

/// Installs the group, `pool_size` pool accounts and the out-of-pool accounts. `password` makes
/// a fresh password per account. Stops at the first failure; what was done stays on the list, so
/// [`uninstall`] reverts it.
pub fn install(
    os: &dyn SandboxOs,
    secrets: &dyn SecretStore,
    data_dir: &Path,
    pool_size: usize,
    password: &mut dyn FnMut() -> String,
) -> Result<(), InstallError> {
    // Held to the end: no other writer may save the list while this one is in memory.
    let _lock = registry::lock(data_dir).map_err(list_err)?;
    let mut list = InstallRegistry::load(data_dir).map_err(list_err)?;
    registered(
        &mut list,
        data_dir,
        Change::Group { name: GROUP.into() },
        format!("create group {GROUP}"),
        || os.create_group(GROUP),
    )?;
    install_filters(os, &mut list, data_dir)?;
    let mut names = accounts::pool_accounts(pool_size);
    names.extend(accounts::out_of_pool_accounts().map(String::from));
    for name in names {
        let secret = password();
        registered(
            &mut list,
            data_dir,
            Change::Account { name: name.clone() },
            format!("create account {name}"),
            || os.create_account(&name, &secret),
        )?;
        secrets
            .store(&secret_key(&name), &secret)
            .map_err(|message| InstallError::Secret {
                step: format!("store password of {name}"),
                message,
            })?;
        registered(
            &mut list,
            data_dir,
            Change::Membership {
                group: GROUP.into(),
                account: name.clone(),
            },
            format!("add {name} to {GROUP}"),
            || os.add_member(GROUP, &name),
        )?;
    }
    Ok(())
}

/// [`install`] with the default pool size.
pub fn install_default(
    os: &dyn SandboxOs,
    secrets: &dyn SecretStore,
    data_dir: &Path,
    password: &mut dyn FnMut() -> String,
) -> Result<(), InstallError> {
    install(os, secrets, data_dir, DEFAULT_POOL_SIZE, password)
}

/// Reverts the list newest first. An object already gone counts as reverted. A step that fails
/// stays on the list (so a later uninstall retries it) and the rest still run; the failures are
/// returned.
pub fn uninstall(
    os: &dyn SandboxOs,
    secrets: &dyn SecretStore,
    data_dir: &Path,
) -> Result<Vec<InstallError>, InstallError> {
    let _lock = registry::lock(data_dir).map_err(list_err)?;
    let mut list = InstallRegistry::load(data_dir).map_err(list_err)?;
    let mut failed = Vec::new();
    let mut kept = Vec::new();
    for change in list.reversed().cloned().collect::<Vec<_>>() {
        let (step, result) = match &change {
            Change::Membership { group, account } => (
                format!("remove {account} from {group}"),
                os.remove_member(group, account),
            ),
            Change::Account { name } => {
                let gone = os.delete_account(name);
                let forgot = secrets.forget(&secret_key(name));
                let result = match (gone, forgot) {
                    (Ok(()) | Err(OsError::NotFound), Ok(())) => Ok(()),
                    (Err(e), _) => Err(e),
                    (_, Err(m)) => Err(OsError::Other(m)),
                };
                (format!("delete account {name}"), result)
            }
            Change::Group { name } => (format!("delete group {name}"), os.delete_group(name)),
            // No version of the installer wrote one; if a list has it, it stays and is reported.
            Change::Grant { path, principal } => (
                format!("revoke {principal} on {path}"),
                Err(OsError::Other("no automatic revert".into())),
            ),
            Change::Ace { record } => (
                format!("remove the entry on {}", record.path.display()),
                os.remove_ace(record),
            ),
            Change::Other { what } => match wfp::parse_entry(what) {
                Some(item) => (format!("remove `{what}`"), os.remove_wfp(item)),
                // Described in words only: nothing here can undo it, and it must not vanish
                // silently.
                None => (
                    format!("revert `{what}`"),
                    Err(OsError::Other("no automatic revert".into())),
                ),
            },
        };
        match result {
            Ok(()) | Err(OsError::NotFound) => {}
            Err(error) => {
                failed.push(InstallError::Os { step, error });
                kept.push(change);
            }
        }
    }
    kept.reverse();
    list.entries = kept;
    // The recorded ports describe the filters; once none is left they describe nothing.
    let filters_left = list
        .entries
        .iter()
        .any(|c| matches!(c, Change::Other { what } if wfp::parse_entry(what).is_some()));
    if !filters_left {
        list.filter_ports = None;
    }
    list.save(data_dir).map_err(list_err)?;
    Ok(failed)
}

/// The real machine: Win32 `Net*` APIs on the local computer (no PowerShell, no `net.exe`).
/// Needs an elevated process.
pub struct WindowsOs;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The SID of the local account or group `name`, as a string (`S-1-5-21-...`).
fn local_sid_string(name: &str) -> Result<String, OsError> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{LookupAccountNameW, PSID, SID_NAME_USE};

    let name = wide(name);
    // A SID is at most 68 bytes; u32 elements keep it aligned.
    let mut sid = [0u32; 17];
    let mut domain = [0u16; 256];
    let mut sid_len = std::mem::size_of_val(&sid) as u32;
    let mut domain_len = domain.len() as u32;
    let mut kind: SID_NAME_USE = 0;
    // SAFETY: `name` is NUL terminated and both buffers carry their own sizes.
    let found = unsafe {
        LookupAccountNameW(
            std::ptr::null(),
            name.as_ptr(),
            sid.as_mut_ptr() as PSID,
            &mut sid_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut kind,
        )
    };
    if found == 0 {
        return Err(OsError::NotFound);
    }
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: `sid` was just filled in by the lookup.
    if unsafe { ConvertSidToStringSidW(sid.as_mut_ptr() as PSID, &mut text) } == 0 {
        return Err(OsError::Other("cannot format the SID".into()));
    }
    let mut len = 0;
    // SAFETY: the string is NUL terminated and freed once, after it is copied.
    let out = unsafe {
        while *text.add(len) != 0 {
            len += 1;
        }
        let out = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text as _);
        out
    };
    Ok(out)
}

/// Maps a `NET_API_STATUS` to the installer's error class. 2224/2223/1379 are "already exists";
/// 2221/2220/1376/1387/1377 are "no such user/group/member".
fn net_result(status: u32) -> Result<(), OsError> {
    match status {
        0 => Ok(()),
        2224 | 2223 | 1379 | 1378 => Err(OsError::AlreadyExists),
        2221 | 2220 | 1376 | 1387 | 1377 => Err(OsError::NotFound),
        other => Err(OsError::Other(format!("Win32 error {other}"))),
    }
}

impl SandboxOs for WindowsOs {
    fn create_group(&self, name: &str) -> Result<(), OsError> {
        use windows_sys::Win32::NetworkManagement::NetManagement::{
            LOCALGROUP_INFO_1, NetLocalGroupAdd,
        };
        let mut name = wide(name);
        let mut comment = wide("NucleOS sandbox accounts");
        let info = LOCALGROUP_INFO_1 {
            lgrpi1_name: name.as_mut_ptr(),
            lgrpi1_comment: comment.as_mut_ptr(),
        };
        let status = unsafe {
            NetLocalGroupAdd(
                std::ptr::null(),
                1,
                &info as *const _ as *const u8,
                std::ptr::null_mut(),
            )
        };
        net_result(status)
    }

    fn delete_group(&self, name: &str) -> Result<(), OsError> {
        use windows_sys::Win32::NetworkManagement::NetManagement::NetLocalGroupDel;
        let name = wide(name);
        net_result(unsafe { NetLocalGroupDel(std::ptr::null(), name.as_ptr()) })
    }

    fn create_account(&self, name: &str, password: &str) -> Result<(), OsError> {
        use windows_sys::Win32::NetworkManagement::NetManagement::{
            NetUserAdd, UF_DONT_EXPIRE_PASSWD, UF_PASSWD_CANT_CHANGE, UF_SCRIPT, USER_INFO_1,
            USER_PRIV_USER,
        };
        let mut name = wide(name);
        let mut password = wide(password);
        let info = USER_INFO_1 {
            usri1_name: name.as_mut_ptr(),
            usri1_password: password.as_mut_ptr(),
            usri1_password_age: 0,
            usri1_priv: USER_PRIV_USER,
            usri1_home_dir: std::ptr::null_mut(),
            usri1_comment: std::ptr::null_mut(),
            usri1_flags: UF_SCRIPT | UF_DONT_EXPIRE_PASSWD | UF_PASSWD_CANT_CHANGE,
            usri1_script_path: std::ptr::null_mut(),
        };
        let status = unsafe {
            NetUserAdd(
                std::ptr::null(),
                1,
                &info as *const _ as *const u8,
                std::ptr::null_mut(),
            )
        };
        // Do not leave the password in memory longer than the call.
        password.fill(0);
        net_result(status)
    }

    fn delete_account(&self, name: &str) -> Result<(), OsError> {
        use windows_sys::Win32::NetworkManagement::NetManagement::NetUserDel;
        let name = wide(name);
        net_result(unsafe { NetUserDel(std::ptr::null(), name.as_ptr()) })
    }

    fn add_member(&self, group: &str, account: &str) -> Result<(), OsError> {
        use windows_sys::Win32::NetworkManagement::NetManagement::{
            LOCALGROUP_MEMBERS_INFO_3, NetLocalGroupAddMembers,
        };
        let group = wide(group);
        let mut account = wide(account);
        let member = LOCALGROUP_MEMBERS_INFO_3 {
            lgrmi3_domainandname: account.as_mut_ptr(),
        };
        net_result(unsafe {
            NetLocalGroupAddMembers(
                std::ptr::null(),
                group.as_ptr(),
                3,
                &member as *const _ as *const u8,
                1,
            )
        })
    }

    fn remove_member(&self, group: &str, account: &str) -> Result<(), OsError> {
        use windows_sys::Win32::NetworkManagement::NetManagement::{
            LOCALGROUP_MEMBERS_INFO_3, NetLocalGroupDelMembers,
        };
        let group = wide(group);
        let mut account = wide(account);
        let member = LOCALGROUP_MEMBERS_INFO_3 {
            lgrmi3_domainandname: account.as_mut_ptr(),
        };
        net_result(unsafe {
            NetLocalGroupDelMembers(
                std::ptr::null(),
                group.as_ptr(),
                3,
                &member as *const _ as *const u8,
                1,
            )
        })
    }

    fn group_sid(&self, name: &str) -> Result<String, OsError> {
        local_sid_string(name)
    }

    fn has_ace(&self, record: &AceRecord) -> Result<bool, OsError> {
        acl::is_present(record).map_err(|e| OsError::Other(e.to_string()))
    }

    fn add_ace(&self, path: &Path, spec: &AceSpec) -> Result<Applied, OsError> {
        acl::apply(path, spec).map_err(|e| OsError::Other(e.to_string()))
    }

    fn remove_ace(&self, record: &AceRecord) -> Result<(), OsError> {
        match acl::revoke(record) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(OsError::NotFound),
            Err(e) => Err(OsError::Other(e.to_string())),
        }
    }

    fn add_wfp(&self, group: &str, ports: wfp::Ports) -> Result<(), OsError> {
        wfp::install_filters(group, ports)
    }

    fn remove_wfp(&self, item: wfp::Item) -> Result<(), OsError> {
        wfp::remove(item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::InMemorySecrets;
    use std::collections::BTreeSet;
    use std::sync::Mutex;

    struct FakeOs<'a> {
        data_dir: &'a Path,
        ops: Mutex<Vec<String>>,
        groups: Mutex<BTreeSet<String>>,
        accounts: Mutex<BTreeSet<String>>,
        members: Mutex<BTreeSet<(String, String)>>,
        wfp: Mutex<BTreeSet<String>>,
        aces: Mutex<Vec<AceRecord>>,
        /// `has_ace` misses what is there, as when someone writes the entry right after it.
        blind: Mutex<bool>,
        /// Appended to the list by "another writer" during the next `add_ace`.
        foreign: Mutex<Option<Change>>,
    }

    #[test]
    fn an_entry_found_already_present_when_written_is_taken_off_the_list() {
        use super::super::grants::{self, Plan};

        let data = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        let secrets = InMemorySecrets::default();
        let os = FakeOs::new(data.path());
        let mut password = || "password".to_string();
        install(&os, &secrets, data.path(), 1, &mut password).unwrap();

        let sid = super::super::acl::GroupSid::new(&os.group_sid(GROUP).unwrap()).unwrap();
        let before = acl::record_for(tools.path(), &AceSpec::toolchain_grant(&sid)).unwrap();
        os.aces.lock().unwrap().push(before.clone());
        *os.blind.lock().unwrap() = true;
        let plan = Plan {
            toolchain: vec![tools.path().to_path_buf()],
            ..Plan::default()
        };
        assert!(
            grants::add_aces(&os, data.path(), &plan)
                .unwrap()
                .added
                .is_empty()
        );

        assert!(uninstall(&os, &secrets, data.path()).unwrap().is_empty());
        assert_eq!(*os.aces.lock().unwrap(), vec![before]);
    }

    #[test]
    fn the_list_is_reloaded_before_each_append() {
        use super::super::grants::{self, Plan};

        let data = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let secrets = InMemorySecrets::default();
        let os = FakeOs::new(data.path());
        let mut password = || "password".to_string();
        install(&os, &secrets, data.path(), 1, &mut password).unwrap();

        let other = Change::Other {
            what: "written by another process".into(),
        };
        *os.foreign.lock().unwrap() = Some(other.clone());
        let plan = Plan {
            toolchain: vec![first.path().to_path_buf(), second.path().to_path_buf()],
            ..Plan::default()
        };
        assert_eq!(
            grants::add_aces(&os, data.path(), &plan)
                .unwrap()
                .added
                .len(),
            2
        );

        let list = InstallRegistry::load(data.path()).unwrap();
        assert!(list.entries.contains(&other));
    }

    #[test]
    fn every_ace_is_listed_first_and_uninstall_removes_only_what_install_added() {
        use super::super::acl::GroupSid;
        use super::super::grants::{self, Plan};

        let data = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        let kept = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(grants::project_objects(project.path())).unwrap();
        let secrets = InMemorySecrets::default();
        let os = FakeOs::new(data.path());

        // Without an install the project grant does nothing.
        assert!(!grants::grant_project_objects_with(&os, data.path(), project.path()).unwrap());
        assert!(os.aces.lock().unwrap().is_empty());

        let mut password = || "password".to_string();
        install(&os, &secrets, data.path(), 1, &mut password).unwrap();

        // An entry that was there before the install.
        let sid = GroupSid::new(&os.group_sid(GROUP).unwrap()).unwrap();
        let before = acl::record_for(kept.path(), &AceSpec::toolchain_grant(&sid)).unwrap();
        os.aces.lock().unwrap().push(before.clone());

        let plan = Plan {
            toolchain: vec![
                tools.path().to_path_buf(),
                tools.path().join("absent"),
                kept.path().to_path_buf(),
            ],
            ..Plan::default()
        };
        let report = grants::add_aces(&os, data.path(), &plan).unwrap();
        assert_eq!(report.added, vec![tools.path().to_path_buf()]);
        assert!(report.failed.is_empty());
        assert!(
            grants::add_aces(&os, data.path(), &plan)
                .unwrap()
                .added
                .is_empty()
        );
        for _ in 0..2 {
            assert!(grants::grant_project_objects_with(&os, data.path(), project.path()).unwrap());
        }
        let listed = InstallRegistry::load(data.path())
            .unwrap()
            .entries
            .iter()
            .filter(|c| matches!(c, Change::Ace { .. }))
            .count();
        assert_eq!(listed, 2);

        assert!(uninstall(&os, &secrets, data.path()).unwrap().is_empty());
        assert_eq!(*os.aces.lock().unwrap(), vec![before]);
    }

    impl<'a> FakeOs<'a> {
        fn new(data_dir: &'a Path) -> Self {
            Self {
                data_dir,
                ops: Default::default(),
                groups: Default::default(),
                accounts: Default::default(),
                members: Default::default(),
                wfp: Default::default(),
                aces: Default::default(),
                blind: Default::default(),
                foreign: Default::default(),
            }
        }

        /// The rule under test: the change is on disk before the OS is asked to make it.
        fn assert_listed(&self, change: Change) {
            let list = InstallRegistry::load(self.data_dir).unwrap();
            assert!(
                list.entries.contains(&change),
                "{change:?} was made before it was registered"
            );
        }
    }

    impl SandboxOs for FakeOs<'_> {
        fn create_group(&self, name: &str) -> Result<(), OsError> {
            self.assert_listed(Change::Group { name: name.into() });
            self.ops.lock().unwrap().push(format!("+group {name}"));
            self.groups.lock().unwrap().insert(name.into());
            Ok(())
        }
        fn delete_group(&self, name: &str) -> Result<(), OsError> {
            self.ops.lock().unwrap().push(format!("-group {name}"));
            self.groups.lock().unwrap().remove(name);
            Ok(())
        }
        fn create_account(&self, name: &str, password: &str) -> Result<(), OsError> {
            self.assert_listed(Change::Account { name: name.into() });
            assert!(!password.is_empty());
            self.ops.lock().unwrap().push(format!("+account {name}"));
            self.accounts.lock().unwrap().insert(name.into());
            Ok(())
        }
        fn delete_account(&self, name: &str) -> Result<(), OsError> {
            self.ops.lock().unwrap().push(format!("-account {name}"));
            self.accounts.lock().unwrap().remove(name);
            Ok(())
        }
        fn add_member(&self, group: &str, account: &str) -> Result<(), OsError> {
            self.assert_listed(Change::Membership {
                group: group.into(),
                account: account.into(),
            });
            self.ops.lock().unwrap().push(format!("+member {account}"));
            self.members
                .lock()
                .unwrap()
                .insert((group.into(), account.into()));
            Ok(())
        }
        fn remove_member(&self, group: &str, account: &str) -> Result<(), OsError> {
            self.ops.lock().unwrap().push(format!("-member {account}"));
            self.members
                .lock()
                .unwrap()
                .remove(&(group.into(), account.into()));
            Ok(())
        }
        fn group_sid(&self, _: &str) -> Result<String, OsError> {
            Ok("S-1-5-21-1-2-3-1001".into())
        }
        fn has_ace(&self, record: &AceRecord) -> Result<bool, OsError> {
            Ok(!*self.blind.lock().unwrap() && self.aces.lock().unwrap().contains(record))
        }
        fn add_ace(&self, path: &Path, spec: &AceSpec) -> Result<Applied, OsError> {
            let record = acl::record_for(path, spec).unwrap();
            self.assert_listed(Change::Ace {
                record: record.clone(),
            });
            let op = format!("+ace {}", record.path.display());
            self.ops.lock().unwrap().push(op);
            if let Some(change) = self.foreign.lock().unwrap().take() {
                let mut list = InstallRegistry::load(self.data_dir).unwrap();
                list.append_and_save(self.data_dir, change).unwrap();
            }
            let mut aces = self.aces.lock().unwrap();
            if aces.contains(&record) {
                return Ok(Applied::AlreadyPresent(record));
            }
            aces.push(record.clone());
            Ok(Applied::Added(record))
        }
        fn remove_ace(&self, record: &AceRecord) -> Result<(), OsError> {
            let op = format!("-ace {}", record.path.display());
            self.ops.lock().unwrap().push(op);
            self.aces.lock().unwrap().retain(|r| r != record);
            Ok(())
        }
        fn add_wfp(&self, group: &str, ports: wfp::Ports) -> Result<(), OsError> {
            assert_eq!(group, GROUP);
            // Every object is on the list before the first one is made.
            for item in wfp::items(ports) {
                self.assert_listed(Change::Other {
                    what: wfp::entry(item),
                });
                self.ops
                    .lock()
                    .unwrap()
                    .push(format!("+wfp {}", wfp::entry(item)));
                self.wfp.lock().unwrap().insert(wfp::entry(item));
            }
            Ok(())
        }
        fn remove_wfp(&self, item: wfp::Item) -> Result<(), OsError> {
            self.ops
                .lock()
                .unwrap()
                .push(format!("-wfp {}", wfp::entry(item)));
            self.wfp.lock().unwrap().remove(&wfp::entry(item));
            Ok(())
        }
    }

    #[test]
    fn the_install_list_records_every_change_and_uninstall_reverts_it_in_reverse() {
        let dir = tempfile::tempdir().unwrap();
        let os = FakeOs::new(dir.path());
        let secrets = InMemorySecrets::default();
        let mut n = 0;
        let mut password = || {
            n += 1;
            format!("pw-{n}")
        };

        install(&os, &secrets, dir.path(), 2, &mut password).unwrap();

        // 1 group + the WFP objects (registered right after the group) + (2 pool + 3 out of pool)
        // x (account + membership).
        let list = InstallRegistry::load(dir.path()).unwrap();
        let objects = wfp::items(wfp::Ports::current());
        assert_eq!(list.entries.len(), 1 + objects.len() + 5 * 2);
        assert_eq!(list.entries[0], Change::Group { name: GROUP.into() });
        assert_eq!(
            list.entries[1],
            Change::Other {
                what: wfp::entry(objects[0])
            }
        );
        assert_eq!(os.wfp.lock().unwrap().len(), objects.len());
        assert!(os.groups.lock().unwrap().contains(GROUP));
        assert_eq!(os.accounts.lock().unwrap().len(), 5);
        assert!(secrets.present(&secret_key("nucleos-sbx-1")).unwrap());

        let made = os.ops.lock().unwrap().len();
        let failed = uninstall(&os, &secrets, dir.path()).unwrap();
        assert!(failed.is_empty());

        // The undo calls are the registered changes, newest first.
        let ops = os.ops.lock().unwrap().clone();
        let undone: Vec<_> = ops[made..]
            .iter()
            .map(|o| format!("+{}", &o[1..]))
            .collect();
        let mut did: Vec<_> = ops[..made].to_vec();
        did.reverse();
        assert_eq!(undone, did);

        assert!(os.groups.lock().unwrap().is_empty());
        assert!(os.accounts.lock().unwrap().is_empty());
        assert!(os.members.lock().unwrap().is_empty());
        assert!(os.wfp.lock().unwrap().is_empty());
        assert!(!secrets.present(&secret_key("nucleos-sbx-1")).unwrap());
        assert!(
            InstallRegistry::load(dir.path())
                .unwrap()
                .entries
                .is_empty()
        );
    }

    #[test]
    fn install_records_the_filter_ports_and_a_mismatch_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let now = wfp::Ports::current();

        // Nothing recorded yet: unknown, allowed.
        assert_eq!(ports_mismatch_for(dir.path(), now), None);

        let os = FakeOs::new(dir.path());
        let secrets = InMemorySecrets::default();
        let mut password = || "pw".to_string();
        install(&os, &secrets, dir.path(), 1, &mut password).unwrap();
        let list = InstallRegistry::load(dir.path()).unwrap();
        assert_eq!(list.filter_ports, Some((now.daemon, now.proxy)));

        // Equal: nothing to report.
        assert_eq!(ports_mismatch_for(dir.path(), now), None);
        // The daemon moved: refused, and the message names both sets of ports.
        let moved = wfp::Ports {
            daemon: now.daemon.wrapping_add(1),
            proxy: now.proxy,
        };
        let message = ports_mismatch_for(dir.path(), moved).expect("a mismatch");
        assert!(message.contains(&now.daemon.to_string()), "{message}");
        assert!(message.contains(&moved.daemon.to_string()), "{message}");
        assert!(message.contains("sandbox install"), "{message}");

        // Uninstall clears the record.
        assert!(uninstall(&os, &secrets, dir.path()).unwrap().is_empty());
        assert_eq!(
            InstallRegistry::load(dir.path()).unwrap().filter_ports,
            None
        );
        assert_eq!(ports_mismatch_for(dir.path(), moved), None);
    }

    #[test]
    fn a_list_from_an_older_install_has_no_ports_and_never_mismatches() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            InstallRegistry::path(dir.path()),
            br#"{"entries":[{"kind":"group","name":"NucleOS Sandbox"}]}"#,
        )
        .unwrap();
        assert_eq!(
            InstallRegistry::load(dir.path()).unwrap().filter_ports,
            None
        );
        assert_eq!(ports_mismatch(dir.path()), None);
    }

    /// Needs an elevated, real machine: creates and removes the real group and accounts. It never
    /// passes silently: without elevation, or without the real adapter, it says so and fails.
    #[test]
    #[ignore = "elevated manual test: creates real accounts and a real group"]
    fn install_then_uninstall_leaves_no_account_group_or_filter() {
        if !is_elevated() {
            eprintln!("not elevated: run this test from an elevated shell");
            panic!("not elevated: the install test did not run");
        }
        use crate::secrets::OsCredentialStore;
        use std::hash::{BuildHasher, RandomState};

        let os = WindowsOs;
        let secrets = OsCredentialStore;
        let dir = tempfile::tempdir().unwrap();
        // A name that already exists is never adopted: `install` stops on it and takes its entry
        // back off the list, so the revert below removes only what this run made.
        let mut password = || {
            let a = RandomState::new().hash_one(1u8);
            let b = RandomState::new().hash_one(2u8);
            format!("Nx{a:016x}{b:016x}!9")
        };

        let installed = install(&os, &secrets, dir.path(), 2, &mut password);
        // Always revert, even when the install stopped half way.
        let failed = uninstall(&os, &secrets, dir.path());
        installed.expect("install");
        assert_eq!(failed.expect("uninstall"), vec![], "uninstall failures");

        // Nothing is left: every name is gone from the machine and the list is empty.
        let mut names = accounts::pool_accounts(2);
        names.extend(accounts::out_of_pool_accounts().map(String::from));
        for name in &names {
            assert_eq!(os.delete_account(name), Err(OsError::NotFound), "{name}");
            assert!(!secrets.present(&secret_key(name)).unwrap(), "{name}");
        }
        assert_eq!(os.delete_group(GROUP), Err(OsError::NotFound));
        assert!(
            InstallRegistry::load(dir.path())
                .unwrap()
                .entries
                .is_empty()
        );
        eprintln!("installed then uninstalled: no account, group or secret left");
    }

    // ---- WFP containment tests (gate group `sandbox`) ----
    //
    // They need an elevated session and the installed sandbox (its filters and an account, handed
    // over by NUCLEOS_SANDBOX_TEST_USER / _PASSWORD / _SID). A probe child runs this same binary as
    // the sandbox account and reports what the network allowed it to do.

    fn probe_logon() -> super::super::launch::Logon {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        match (
            var("NUCLEOS_SANDBOX_TEST_USER"),
            var("NUCLEOS_SANDBOX_TEST_PASSWORD"),
            var("NUCLEOS_SANDBOX_TEST_SID"),
        ) {
            (Some(user), Some(password), Some(sid)) => super::super::launch::Logon {
                user,
                domain: var("NUCLEOS_SANDBOX_TEST_DOMAIN"),
                password,
                sid,
            },
            _ => panic!(
                "sandbox account not installed: set NUCLEOS_SANDBOX_TEST_USER, \
                 NUCLEOS_SANDBOX_TEST_PASSWORD and NUCLEOS_SANDBOX_TEST_SID \
                 (run --install-sandbox first)"
            ),
        }
    }

    /// Entry the WFP tests re-run inside the sandbox. In a normal run no probe is requested and
    /// it does nothing: it is a helper, not a check. `NUCLEOS_WFP_PROBE` is `connect:<addr>`,
    /// `listen:<addr>`, `own-server` or `http:<addr>`; the child prints `PROBE:result=<word>`.
    #[test]
    fn wfp_probe_child() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::time::Duration;
        let Ok(kind) = std::env::var("NUCLEOS_WFP_PROBE") else {
            return;
        };
        let timeout = Duration::from_secs(5);
        let connect = |addr: &str| {
            TcpStream::connect_timeout(&addr.parse().expect("socket address"), timeout)
        };
        let result = match kind.split_once(':') {
            Some(("connect", addr)) => match connect(addr) {
                Ok(_) => "connected".to_string(),
                Err(e) => format!("denied ({e})"),
            },
            Some(("listen", addr)) => match TcpListener::bind(addr) {
                Ok(_) => "listening".to_string(),
                Err(e) => format!("denied ({e})"),
            },
            Some(("http", addr)) => match connect(addr).and_then(|mut s| {
                s.set_read_timeout(Some(timeout))?;
                s.write_all(b"GET / HTTP/1.0\r\nHost: x\r\n\r\n")?;
                let mut first = [0u8; 16];
                s.read(&mut first)
            }) {
                Ok(n) if n > 0 => "answered".to_string(),
                Ok(_) => "denied (closed)".to_string(),
                Err(e) => format!("denied ({e})"),
            },
            None if kind == "own-server" => {
                let server = TcpListener::bind("127.0.0.1:0").expect("bind");
                let addr = server.local_addr().unwrap().to_string();
                match connect(&addr) {
                    Ok(_) => server
                        .accept()
                        .map_or_else(|e| format!("denied (accept: {e})"), |_| "works".to_string()),
                    Err(e) => format!("denied ({e})"),
                }
            }
            _ => panic!("unknown probe {kind}"),
        };
        println!("PROBE:result={result}");
    }

    /// Runs the probe as the sandbox account and returns what it reported.
    async fn run_probe(kind: &str) -> String {
        use super::super::launch::{LaunchSpec, launch};
        use tokio::io::AsyncReadExt;
        let me = std::env::current_exe().expect("current_exe");
        let test_name = {
            let path = module_path!();
            let rest = path.split_once("::").map_or(path, |(_, r)| r);
            format!("{rest}::wfp_probe_child")
        };
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        let spec = LaunchSpec {
            logon: probe_logon(),
            program: me.to_string_lossy().into_owned(),
            args: vec!["--exact".into(), test_name, "--nocapture".into()],
            cwd: Some(std::path::PathBuf::from(format!("{root}\\System32"))),
            env: [
                ("SystemRoot".to_string(), root.clone()),
                ("PATH".to_string(), format!("{root}\\System32")),
                ("NUCLEOS_WFP_PROBE".to_string(), kind.to_string()),
            ]
            .into(),
            executor: None,
        };
        let mut child = launch(&spec).expect("launch the probe");
        let mut pipe = child.take_stdout().unwrap().unwrap();
        let mut text = Vec::new();
        let read = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            pipe.read_to_end(&mut text),
        )
        .await;
        // A broken pipe at the child's exit is the end of the stream, like EOF.
        let _ = read.expect("timed out reading the probe's output");
        let out = String::from_utf8_lossy(&text).into_owned();
        out.lines()
            .find_map(|l| l.strip_prefix("PROBE:result="))
            .unwrap_or_else(|| panic!("the probe printed no result; output was {out:?}"))
            .trim()
            .to_string()
    }

    #[tokio::test]
    #[ignore = "needs an elevated session and the installed sandbox"]
    async fn a_direct_connection_outside_loopback_is_denied() {
        // A public address: nothing needs to answer, the filter must refuse before any packet.
        let result = run_probe("connect:1.1.1.1:443").await;
        assert!(result.starts_with("denied"), "got {result:?}");
    }

    #[tokio::test]
    #[ignore = "needs an elevated session and the installed sandbox"]
    async fn a_loopback_listener_of_the_owner_is_denied() {
        // The owner's listener, outside the group. If the accept layer cannot see the connecting
        // group on loopback this fails, and the §2.3 channel is per group (see `wfp` module doc).
        let owner = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = owner.local_addr().unwrap();
        let result = run_probe(&format!("connect:{addr}")).await;
        assert!(result.starts_with("denied"), "got {result:?}");
    }

    #[tokio::test]
    #[ignore = "needs an elevated session and the installed sandbox"]
    async fn the_groups_own_loopback_server_is_unreachable_for_itself() {
        // The connect layer has no blanket loopback permit: a group process may listen on
        // loopback but cannot connect to its own listener (accepted cost, see the `wfp` module doc).
        let result = run_probe("own-server").await;
        assert!(result.starts_with("denied"), "got {result:?}");
        // And it may not listen on the daemon port.
        let ports = wfp::Ports::current();
        let result = run_probe(&format!("listen:127.0.0.1:{}", ports.daemon)).await;
        assert!(result.starts_with("denied"), "got {result:?}");
    }

    #[tokio::test]
    #[ignore = "needs an elevated session and the installed sandbox"]
    async fn an_http_client_that_ignores_the_proxy_fails_closed() {
        // No HTTPS_PROXY is set in the probe: the client goes straight out and gets nothing.
        let result = run_probe("http:1.1.1.1:80").await;
        assert!(result.starts_with("denied"), "got {result:?}");
    }

    /// The child starts (no 0xc0000142) and its window station access goes with it. Run it alone:
    /// another live launch of the same account would rightly still hold the entry.
    #[test]
    #[ignore = "needs an elevated session and the installed sandbox"]
    fn a_trivial_child_starts_and_leaves_no_window_station_entry() {
        use super::super::launch::{LaunchSpec, launch};
        use super::super::winsta::tests::station_has_ace_for;
        let logon = probe_logon();
        let sid = logon.sid.clone();
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        let spec = LaunchSpec {
            logon,
            program: format!("{root}\\System32\\cmd.exe"),
            args: vec!["/c".into(), "exit".into(), "0".into()],
            cwd: Some(std::path::PathBuf::from(format!("{root}\\System32"))),
            env: [("SystemRoot".to_string(), root.clone())].into(),
            executor: None,
        };
        let mut child = launch(&spec).expect("launch cmd");
        assert!(station_has_ace_for(&sid).expect("read the station DACL"));
        assert_eq!(child.wait().expect("wait"), 0);
        drop(child);
        assert!(!station_has_ace_for(&sid).expect("read the station DACL"));
    }

    /// Whether this process holds an elevated token.
    fn is_elevated() -> bool {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::Security::{
            GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return false;
            }
            let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
            let mut len = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                &mut elevation as *mut _ as *mut _,
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut len,
            );
            CloseHandle(token);
            ok != 0 && elevation.TokenIsElevated != 0
        }
    }
}
