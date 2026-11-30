//! Windows sandbox install and uninstall, driven by the registered install list.
//!
//! Every change is appended to the list AND saved BEFORE it is made; uninstall reverts the list
//! newest first. The machine is reached through [`SandboxOs`] (the real adapter calls the Win32
//! `Net*` APIs; the tests use a fake), passwords go to the credential manager through
//! [`SecretStore`]. Uninstall removes exactly the accounts the list pins by name, never a name it
//! finds by pattern.

use std::path::Path;

use super::accounts::{self, DEFAULT_POOL_SIZE};
use super::registry::{Change, InstallRegistry};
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
    fn revoke(&self, path: &str, principal: &str) -> Result<(), OsError>;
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
    let mut list = InstallRegistry::load(data_dir).map_err(list_err)?;
    registered(
        &mut list,
        data_dir,
        Change::Group { name: GROUP.into() },
        format!("create group {GROUP}"),
        || os.create_group(GROUP),
    )?;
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
            Change::Grant { path, principal } => (
                format!("revoke {principal} on {path}"),
                os.revoke(path, principal),
            ),
            // Described in words only: nothing here can undo it, and it must not vanish silently.
            Change::Other { what } => (
                format!("revert `{what}`"),
                Err(OsError::Other("no automatic revert".into())),
            ),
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
    list.save(data_dir).map_err(list_err)?;
    Ok(failed)
}

/// The real machine: Win32 `Net*` APIs on the local computer (no PowerShell, no `net.exe`).
/// Needs an elevated process.
pub struct WindowsOs;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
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

    fn revoke(&self, path: &str, principal: &str) -> Result<(), OsError> {
        // Install makes no filesystem grant yet; a Grant entry here would be one this adapter
        // cannot undo, so it is reported, never skipped.
        Err(OsError::Other(format!(
            "no revert for a grant of {principal} on {path}"
        )))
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
    }

    impl<'a> FakeOs<'a> {
        fn new(data_dir: &'a Path) -> Self {
            Self {
                data_dir,
                ops: Default::default(),
                groups: Default::default(),
                accounts: Default::default(),
                members: Default::default(),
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
        fn revoke(&self, _: &str, _: &str) -> Result<(), OsError> {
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

        // 1 group + (2 pool + 3 out of pool) x (account + membership).
        let list = InstallRegistry::load(dir.path()).unwrap();
        assert_eq!(list.entries.len(), 1 + 5 * 2);
        assert_eq!(list.entries[0], Change::Group { name: GROUP.into() });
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
        assert!(!secrets.present(&secret_key("nucleos-sbx-1")).unwrap());
        assert!(
            InstallRegistry::load(dir.path())
                .unwrap()
                .entries
                .is_empty()
        );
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
