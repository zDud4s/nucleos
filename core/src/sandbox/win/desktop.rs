//! Private desktop inside the interactive window station (`winsta0`).
//!
//! Only `CreateDesktopW`: the sandbox never creates a window station of its own.

use std::io;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::Win32::Foundation::{GENERIC_ALL, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GetSecurityInfo, NO_MULTIPLE_TRUSTEE, SE_WINDOW_OBJECT, SET_ACCESS,
    SetEntriesInAclW, SetSecurityInfo, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN,
};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, NO_INHERITANCE, PSECURITY_DESCRIPTOR, PSID,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, CreateDesktopW, DESKTOP_CREATEMENU, DESKTOP_CREATEWINDOW, DESKTOP_ENUMERATE,
    DESKTOP_HOOKCONTROL, DESKTOP_READOBJECTS, DESKTOP_SWITCHDESKTOP, DESKTOP_WRITEOBJECTS, HDESK,
};

/// Standard access rights (winnt.h), spelled out so no extra feature is needed for two constants.
const READ_CONTROL: u32 = 0x0002_0000;
const WRITE_DAC: u32 = 0x0004_0000;

/// Rights the sandboxed process needs to run windows on the desktop (not switch to it).
const SANDBOX_ACCESS: u32 = DESKTOP_CREATEMENU
    | DESKTOP_CREATEWINDOW
    | DESKTOP_ENUMERATE
    | DESKTOP_HOOKCONTROL
    | DESKTOP_READOBJECTS
    | DESKTOP_WRITEOBJECTS
    | READ_CONTROL;

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// An owned private desktop; the handle is closed on drop.
#[derive(Debug)]
pub struct Desktop {
    handle: HDESK,
    name: String,
}

// SAFETY: a desktop handle is a kernel handle usable from any thread.
unsafe impl Send for Desktop {}
unsafe impl Sync for Desktop {}

impl Desktop {
    /// Creates a uniquely named desktop in `winsta0` with the creator's default DACL.
    pub fn create() -> io::Result<Desktop> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let name = format!(
            "nucleos-sbx-{}-{}-{:x}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
            nanos
        );
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // WRITE_DAC is requested so `grant_access` can edit the DACL afterwards.
        let access = GENERIC_ALL | WRITE_DAC | READ_CONTROL | DESKTOP_SWITCHDESKTOP;
        // SAFETY: `wide` is NUL-terminated; null device/devmode/attributes are valid.
        let handle = unsafe { CreateDesktopW(wide.as_ptr(), null(), null(), 0, access, null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Desktop { handle, name })
    }

    /// The bare desktop name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The `winsta0\<name>` form for `STARTUPINFO.lpDesktop`.
    pub fn startup_name(&self) -> String {
        format!("winsta0\\{}", self.name)
    }

    /// The raw desktop handle; it stays owned by `self`.
    pub fn as_raw(&self) -> HDESK {
        self.handle
    }

    /// Adds an allow ACE for `sid` (the sandbox account) to the desktop's existing DACL.
    ///
    /// # Safety
    /// `sid` must point to a valid SID for the duration of the call.
    pub unsafe fn grant_access(&self, sid: PSID) -> io::Result<()> {
        // SAFETY: the desktop handle is live, `sid` is valid per this function's contract, and the
        // ACL and descriptor allocated by the system are freed exactly once.
        unsafe {
            let mut old_acl = null_mut();
            let mut sd: PSECURITY_DESCRIPTOR = null_mut();
            let rc = GetSecurityInfo(
                self.handle as HANDLE,
                SE_WINDOW_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut old_acl,
                null_mut(),
                &mut sd,
            );
            if rc != 0 {
                return Err(io::Error::from_raw_os_error(rc as i32));
            }
            let mut entry: EXPLICIT_ACCESS_W = std::mem::zeroed();
            entry.grfAccessPermissions = SANDBOX_ACCESS;
            entry.grfAccessMode = SET_ACCESS;
            entry.grfInheritance = NO_INHERITANCE;
            entry.Trustee.MultipleTrusteeOperation = NO_MULTIPLE_TRUSTEE;
            entry.Trustee.TrusteeForm = TRUSTEE_IS_SID;
            entry.Trustee.TrusteeType = TRUSTEE_IS_UNKNOWN;
            entry.Trustee.ptstrName = sid as *mut u16;

            let mut new_acl = null_mut();
            let mut rc = SetEntriesInAclW(1, &entry, old_acl, &mut new_acl);
            if rc == 0 {
                rc = SetSecurityInfo(
                    self.handle as HANDLE,
                    SE_WINDOW_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    null_mut(),
                    null_mut(),
                    new_acl,
                    null_mut(),
                );
            }
            if !new_acl.is_null() {
                LocalFree(new_acl as _);
            }
            if !sd.is_null() {
                LocalFree(sd as _);
            }
            if rc != 0 {
                return Err(io::Error::from_raw_os_error(rc as i32));
            }
            Ok(())
        }
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        // SAFETY: the handle is owned and closed once.
        unsafe { CloseDesktop(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_uniquely_named_desktops_in_winsta0() {
        let a = Desktop::create().expect("desktop a");
        let b = Desktop::create().expect("desktop b");
        assert_ne!(a.name(), b.name());
        assert_eq!(a.startup_name(), format!("winsta0\\{}", a.name()));
    }
}
