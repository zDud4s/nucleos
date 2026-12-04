//! Window station access for the sandbox account, reference-counted per SID.
//!
//! With a non-default `STARTUPINFO.lpDesktop`, seclogon adds nothing to the window station's DACL,
//! so the account needs its own allow ACE on `winsta0` or `user32` fails to initialise in the child
//! (0xc0000142). The DACL is shared session state and concurrent launches may use one account, so
//! the grant is counted per SID and taken back when the last holder drops. Only the rights this
//! process added are removed: rights an entry already gave the SID stay.
//!
//! The DACL dies with the logon session, but outlives this process: an entry left by a killed daemon
//! is seen as foreign by the next one and stays until logoff.

use std::collections::HashMap;
use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::ptr::null_mut;
use std::sync::{LazyLock, Mutex};

use windows_sys::Win32::Foundation::{HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GRANT_ACCESS, GetSecurityInfo, NO_MULTIPLE_TRUSTEE, SE_WINDOW_OBJECT,
    SetEntriesInAclW, SetSecurityInfo, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, DACL_SECURITY_INFORMATION,
    DeleteAce, EqualSid, GetAce, GetAclInformation, NO_INHERITANCE, PSECURITY_DESCRIPTOR, PSID,
};
use windows_sys::Win32::System::StationsAndDesktops::GetProcessWindowStation;

use super::launch::OwnedSid;

/// Window station and standard rights (winuser.h, winnt.h), spelled out so no extra feature is
/// needed for five constants.
const WINSTA_ENUMDESKTOPS: u32 = 0x0001;
const WINSTA_READATTRIBUTES: u32 = 0x0002;
const WINSTA_ACCESSGLOBALATOMS: u32 = 0x0020;
const WINSTA_EXITWINDOWS: u32 = 0x0040;
const READ_CONTROL: u32 = 0x0002_0000;
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;

/// The least `user32` needs to initialise: reach the station's atom table, read its attributes and
/// DACL, find desktops in it, and `WINSTA_EXITWINDOWS`. The last one is part of the station's
/// GENERIC_EXECUTE, which `user32` asks for at connect: measured on Windows 11 26300, every grant
/// without it fails 0xc0000142 and this exact set starts a child. It allows no logoff here: the job
/// sets JOB_OBJECT_UILIMIT_EXITWINDOWS and the account holds no shutdown privilege. No clipboard,
/// screen, desktop creation or attribute writing rights.
const SANDBOX_ACCESS: u32 = WINSTA_ACCESSGLOBALATOMS
    | WINSTA_READATTRIBUTES
    | WINSTA_ENUMDESKTOPS
    | WINSTA_EXITWINDOWS
    | READ_CONTROL;

// ---------------------------------------------------------------------------------------------
// Reference counting (no OS calls)
// ---------------------------------------------------------------------------------------------

/// One key's holders and the access bits the grant added for it.
struct Entry {
    holders: usize,
    added: u32,
}

/// Grants counted per key. The callers keep it behind one mutex and run the OS work inside these
/// calls, so a revoke cannot race a new grant and no two edits of the DACL interleave.
#[derive(Default)]
struct Grants(HashMap<String, Entry>);

impl Grants {
    /// Adds a holder, running `grant` for the first one. A failed grant leaves no count behind.
    fn acquire(&mut self, key: &str, grant: impl FnOnce() -> io::Result<u32>) -> io::Result<()> {
        match self.0.get_mut(key) {
            Some(entry) if entry.holders > 0 => entry.holders += 1,
            // Left by a failed revoke: grant again, and still owe the bits added the first time.
            Some(entry) => {
                entry.added |= grant()?;
                entry.holders = 1;
            }
            None => {
                let added = grant()?;
                self.0.insert(key.to_string(), Entry { holders: 1, added });
            }
        }
        Ok(())
    }

    /// Drops a holder, running `revoke` with the added bits when it was the last one. A failed
    /// revoke keeps the bits on record so a later release can still remove them.
    fn release(&mut self, key: &str, revoke: impl FnOnce(u32) -> io::Result<()>) -> io::Result<()> {
        let Some(entry) = self.0.get_mut(key) else {
            return Ok(());
        };
        match entry.holders {
            0 => return Ok(()),
            1 => entry.holders = 0,
            _ => {
                entry.holders -= 1;
                return Ok(());
            }
        }
        revoke(entry.added)?;
        self.0.remove(key);
        Ok(())
    }
}

static GRANTS: LazyLock<Mutex<Grants>> = LazyLock::new(Mutex::default);

// ---------------------------------------------------------------------------------------------
// The grant
// ---------------------------------------------------------------------------------------------

/// One holder of the sandbox account's access to the process window station.
#[derive(Debug)]
pub struct StationGrant {
    sid: String,
}

impl StationGrant {
    /// Gives `sid` (string form) access to the process window station until the last holder drops.
    pub fn acquire(sid: &str) -> io::Result<StationGrant> {
        let parsed = OwnedSid::parse(sid)?;
        let key = sid.to_ascii_uppercase();
        GRANTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            // SAFETY: `parsed` is a valid SID for the call.
            .acquire(&key, || unsafe { grant(parsed.0) })?;
        Ok(StationGrant { sid: key })
    }
}

impl Drop for StationGrant {
    fn drop(&mut self) {
        let result = GRANTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .release(&self.sid, |added| {
                let parsed = OwnedSid::parse(&self.sid)?;
                // SAFETY: `parsed` is a valid SID for the call.
                unsafe { revoke(parsed.0, added) }
            });
        if let Err(e) = result {
            tracing::warn!(sid = %self.sid, error = %e, "window station access not revoked");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// DACL editing
// ---------------------------------------------------------------------------------------------

/// A copy of the window station's DACL; `acl` points into `sd`, which is freed on drop.
struct StationDacl {
    /// The process's own station handle: borrowed, never closed.
    station: HANDLE,
    acl: *mut ACL,
    sd: PSECURITY_DESCRIPTOR,
}

impl StationDacl {
    fn read() -> io::Result<StationDacl> {
        // SAFETY: no arguments; the returned handle is owned by the process.
        let station: HANDLE = unsafe { GetProcessWindowStation() };
        if station.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut acl: *mut ACL = null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: the station handle is live and the out pointers are valid.
        let rc = unsafe {
            GetSecurityInfo(
                station,
                SE_WINDOW_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut acl,
                null_mut(),
                &mut sd,
            )
        };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        Ok(StationDacl { station, acl, sd })
    }

    /// Sets `acl` as the station's DACL.
    ///
    /// # Safety
    /// `acl` must point to a valid ACL.
    unsafe fn write(&self, acl: *const ACL) -> io::Result<()> {
        // SAFETY: the station handle is live and `acl` is valid per this function's contract.
        let rc = unsafe {
            SetSecurityInfo(
                self.station,
                SE_WINDOW_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                acl,
                null_mut(),
            )
        };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        Ok(())
    }

    /// Every ACE with its index. A null DACL has none.
    fn aces(&self) -> io::Result<Vec<(u32, *mut ACCESS_ALLOWED_ACE)>> {
        if self.acl.is_null() {
            return Ok(Vec::new());
        }
        // SAFETY: zeroed is a valid bit pattern for this plain C struct.
        let mut info: ACL_SIZE_INFORMATION = unsafe { zeroed() };
        // SAFETY: `acl` is valid while `self` lives and `info` has the stated size.
        let ok = unsafe {
            GetAclInformation(
                self.acl,
                &mut info as *mut ACL_SIZE_INFORMATION as *mut c_void,
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut aces = Vec::with_capacity(info.AceCount as usize);
        for index in 0..info.AceCount {
            let mut ace: *mut c_void = null_mut();
            // SAFETY: `index` is below the ACE count of a valid ACL.
            if unsafe { GetAce(self.acl, index, &mut ace) } == 0 {
                return Err(io::Error::last_os_error());
            }
            aces.push((index, ace as *mut ACCESS_ALLOWED_ACE));
        }
        Ok(aces)
    }

    /// The non-inheritable allow ACEs of `sid`: the only kind a grant here creates or merges into.
    ///
    /// # Safety
    /// `sid` must point to a valid SID for the duration of the call.
    unsafe fn own_kind(&self, sid: PSID) -> io::Result<Vec<(u32, *mut ACCESS_ALLOWED_ACE)>> {
        let mut aces = self.aces()?;
        // SAFETY: each pointer is an ACE of the live ACL; an access-allowed ACE holds its SID
        // starting at `SidStart`, and `sid` is valid per this function's contract.
        aces.retain(|&(_, ace)| unsafe {
            (*ace).Header.AceType == ACCESS_ALLOWED_ACE_TYPE
                && (*ace).Header.AceFlags == 0
                && EqualSid(&raw mut (*ace).SidStart as PSID, sid) != 0
        });
        Ok(aces)
    }
}

impl Drop for StationDacl {
    fn drop(&mut self) {
        // SAFETY: allocated by GetSecurityInfo, freed once.
        unsafe { LocalFree(self.sd as _) };
    }
}

/// Adds `SANDBOX_ACCESS` for `sid` and returns the bits that were not already allowed to it.
///
/// # Safety
/// `sid` must point to a valid SID for the duration of the call.
unsafe fn grant(sid: PSID) -> io::Result<u32> {
    let dacl = StationDacl::read()?;
    // A null DACL already allows everyone; writing one entry into it would shut the others out.
    if dacl.acl.is_null() {
        return Ok(0);
    }
    let mut before = 0u32;
    // SAFETY: `sid` is valid per this function's contract; the ACEs live as long as `dacl`.
    for (_, ace) in unsafe { dacl.own_kind(sid) }? {
        // SAFETY: as above.
        before |= unsafe { (*ace).Mask };
    }

    // SAFETY: zeroed is a valid bit pattern for this plain C struct.
    let mut entry: EXPLICIT_ACCESS_W = unsafe { zeroed() };
    entry.grfAccessPermissions = SANDBOX_ACCESS;
    // GRANT_ACCESS keeps what the SID is already allowed, merging into its entry if there is one.
    entry.grfAccessMode = GRANT_ACCESS;
    entry.grfInheritance = NO_INHERITANCE;
    entry.Trustee.MultipleTrusteeOperation = NO_MULTIPLE_TRUSTEE;
    entry.Trustee.TrusteeForm = TRUSTEE_IS_SID;
    entry.Trustee.TrusteeType = TRUSTEE_IS_UNKNOWN;
    entry.Trustee.ptstrName = sid as *mut u16;

    let mut new_acl: *mut ACL = null_mut();
    // SAFETY: one valid entry and the live old ACL; the new ACL is freed below.
    let rc = unsafe { SetEntriesInAclW(1, &entry, dacl.acl, &mut new_acl) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    // SAFETY: `new_acl` was just built, and is freed once after its last use.
    let written = unsafe { dacl.write(new_acl) };
    // SAFETY: as above.
    unsafe { LocalFree(new_acl as _) };
    written?;
    Ok(SANDBOX_ACCESS & !before)
}

/// Takes the `added` bits back from `sid`'s entry, deleting the entry if nothing is left in it.
/// Every other entry is written back untouched.
///
/// # Safety
/// `sid` must point to a valid SID for the duration of the call.
unsafe fn revoke(sid: PSID, added: u32) -> io::Result<()> {
    if added == 0 {
        return Ok(());
    }
    let dacl = StationDacl::read()?;
    // SAFETY: `sid` is valid per this function's contract.
    let aces = unsafe { dacl.own_kind(sid) }?;
    if aces.is_empty() {
        return Ok(());
    }
    // From the end, so a deletion does not move the entries still to be visited.
    for (index, ace) in aces.into_iter().rev() {
        // SAFETY: the ACE is in the local copy of the DACL, which this function alone edits.
        let left = unsafe {
            (*ace).Mask &= !added;
            (*ace).Mask
        };
        // SAFETY: `index` is a valid ACE index of the live local ACL.
        if left == 0 && unsafe { DeleteAce(dacl.acl, index) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    // SAFETY: the edited copy is still a valid ACL.
    unsafe { dacl.write(dacl.acl) }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Whether the process window station's DACL has any allow or deny entry for `sid`.
    pub(in super::super) fn station_has_ace_for(sid: &str) -> io::Result<bool> {
        let parsed = OwnedSid::parse(sid)?;
        let dacl = StationDacl::read()?;
        Ok(dacl.aces()?.into_iter().any(|(_, ace)| {
            // SAFETY: types 0 and 1 (allow, deny) both hold their SID at `SidStart`.
            unsafe {
                (*ace).Header.AceType <= 1
                    && EqualSid(&raw mut (*ace).SidStart as PSID, parsed.0) != 0
            }
        }))
    }

    #[test]
    fn only_the_first_holder_grants_and_only_the_last_revokes() {
        let mut grants = Grants::default();
        grants.acquire("a", || Ok(3)).unwrap();
        grants
            .acquire("a", || panic!("a second holder must not grant"))
            .unwrap();
        grants.acquire("b", || Ok(5)).unwrap();
        grants
            .release("a", |_| panic!("one holder of `a` is left"))
            .unwrap();
        let mut revoked = Vec::new();
        for key in ["a", "b", "a"] {
            grants
                .release(key, |added| {
                    revoked.push(added);
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(revoked, [3, 5]);
        assert!(grants.0.is_empty());
    }

    #[test]
    fn a_failed_grant_leaves_no_count() {
        let mut grants = Grants::default();
        assert!(grants.acquire("a", || Err(io::Error::other("no"))).is_err());
        assert!(grants.0.is_empty());
        let mut granted = false;
        grants
            .acquire("a", || {
                granted = true;
                Ok(1)
            })
            .unwrap();
        assert!(granted);
    }

    #[test]
    fn a_failed_revoke_keeps_the_added_bits_for_the_next_release() {
        let mut grants = Grants::default();
        grants.acquire("a", || Ok(3)).unwrap();
        assert!(
            grants
                .release("a", |_| Err(io::Error::other("no")))
                .is_err()
        );
        // The entry is still there, so the next grant finds nothing new to add.
        grants.acquire("a", || Ok(0)).unwrap();
        let mut revoked = 0;
        grants
            .release("a", |added| {
                revoked = added;
                Ok(())
            })
            .unwrap();
        assert_eq!(revoked, 3);
        assert!(grants.0.is_empty());
    }
}
