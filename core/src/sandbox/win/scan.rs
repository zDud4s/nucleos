//! The no-elevation ACL scan of the sandbox (design D8.3, model C): which objects give the sandbox
//! group access, what changed since the recorded baseline, and which targets of this machine need
//! an explicit denial.
//!
//! It detects and does not guarantee. What the owner cannot read is skipped and counted, and a
//! reparse point is neither evaluated nor followed. Nothing here writes an ACE, persists a baseline
//! or arms anything: the caller gets a verdict.
//!
//! The effective access is computed behind a closure, so the verdict logic runs without the OS.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{LUID, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    AUTHZ_ACCESS_REPLY, AUTHZ_ACCESS_REQUEST, AUTHZ_CLIENT_CONTEXT_HANDLE,
    AUTHZ_RESOURCE_MANAGER_HANDLE, AUTHZ_RM_FLAG_NO_AUDIT, AUTHZ_SKIP_TOKEN_GROUPS,
    AuthzAccessCheck, AuthzAddSidsToContext, AuthzFreeContext, AuthzFreeResourceManager,
    AuthzInitializeContextFromSid, AuthzInitializeResourceManager, GetNamedSecurityInfoW,
    SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    ACL, ACL_SIZE_INFORMATION, AclSizeInformation, DACL_SECURITY_INFORMATION,
    GROUP_SECURITY_INFORMATION, GetAce, GetAclInformation, GetSecurityDescriptorControl,
    LookupAccountNameW, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
    SID_AND_ATTRIBUTES, SID_NAME_USE,
};
use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority};

use super::launch::OwnedSid;

/// How often the daemon repeats the scan (D8.3: daily).
pub const SCAN_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

// File and standard rights (winnt.h).
const FILE_READ_DATA: u32 = 0x0000_0001;
const FILE_READ_EA: u32 = 0x0000_0008;
/// Every right that changes an object: write data, append, write EA, delete child, write
/// attributes, delete, write DAC and write owner.
const WRITE_BITS: u32 = 0x0000_0002
    | 0x0000_0004
    | 0x0000_0010
    | 0x0000_0040
    | 0x0000_0100
    | 0x0001_0000
    | 0x0004_0000
    | 0x0008_0000;
/// Reading contents. Never `FILE_READ_ATTRIBUTES`, which is not denied either (D8.3).
const READ_BITS: u32 = FILE_READ_DATA | FILE_READ_EA;

const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
const SE_GROUP_ENABLED: u32 = 0x0000_0004;
const INHERITED_ACE: u8 = 0x10;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
const THREAD_MODE_BACKGROUND_BEGIN: i32 = 0x0001_0000;
const THREAD_MODE_BACKGROUND_END: i32 = 0x0002_0000;

/// The groups a sandbox account's logon token carries besides the sandbox group itself.
const TOKEN_GROUPS: [&str; 8] = [
    "S-1-1-0",      // Everyone
    "S-1-5-32-545", // BUILTIN\Users
    "S-1-5-11",     // Authenticated Users
    "S-1-5-4",      // INTERACTIVE
    "S-1-2-0",      // LOCAL
    "S-1-5-15",     // This Organization
    "S-1-5-113",    // Local account
    "S-1-5-64-10",  // NTLM Authentication
];

// ---------------------------------------------------------------------------------------------
// Findings, baseline and verdict (no OS calls)
// ---------------------------------------------------------------------------------------------

/// One object that gives the group access it should not have, or had when the baseline was taken.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub path: PathBuf,
    /// The relevant rights only: write anywhere, plus content read below a read-denied target.
    pub access: u32,
}

/// What one scan saw.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanReport {
    pub findings: Vec<Finding>,
    /// Objects or directory listings that could not be read.
    pub skipped: u64,
}

/// The findings recorded when the machine was last accepted. The caller persists it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline {
    pub objects: Vec<Finding>,
}

impl Baseline {
    pub fn from_report(report: &ScanReport) -> Baseline {
        Baseline {
            objects: report.findings.clone(),
        }
    }
}

/// What a scan means for the sandbox. The caller persists or prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Keep,
    /// The sandbox must not stay armed: these objects newly give the group access.
    Disarm {
        paths: Vec<PathBuf>,
    },
}

impl std::fmt::Display for Verdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Verdict::Keep => f.write_str("no new access for the sandbox group"),
            Verdict::Disarm { paths } => {
                f.write_str("disarm: new access for the sandbox group at ")?;
                for (index, path) in paths.iter().enumerate() {
                    let separator = if index == 0 { "" } else { ", " };
                    write!(f, "{separator}{}", path.display())?;
                }
                f.write_str("; run `--install-sandbox --rescan`")
            }
        }
    }
}

/// One spelling of a path for comparisons: no `\\?\` prefix, lower case.
fn folded(path: &Path) -> PathBuf {
    let text = path.to_string_lossy().to_lowercase();
    PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text))
}

/// Whether `path` is `base` or below it.
fn within(path: &Path, base: &Path) -> bool {
    folded(path).starts_with(folded(base))
}

/// Disarms for every finding that is not in the baseline, or has more rights than it had there.
pub fn compare(baseline: &Baseline, report: &ScanReport) -> Verdict {
    let known: BTreeMap<PathBuf, u32> = baseline
        .objects
        .iter()
        .map(|f| (folded(&f.path), f.access))
        .collect();
    let paths: Vec<PathBuf> = report
        .findings
        .iter()
        .filter(|f| f.access & !known.get(&folded(&f.path)).copied().unwrap_or(0) != 0)
        .map(|f| f.path.clone())
        .collect();
    if paths.is_empty() {
        Verdict::Keep
    } else {
        Verdict::Disarm { paths }
    }
}

/// The access check of one object: `None` when its DACL is purely inherited (its parent already
/// answers for it), otherwise the group's effective access.
pub type Inspected = io::Result<Option<u32>>;

/// Adds `path` to `report` if `check` says the group has a relevant right on it.
fn evaluate(
    path: &Path,
    read_denied: &[PathBuf],
    check: &mut dyn FnMut(&Path) -> Inspected,
    report: &mut ScanReport,
) {
    match check(path) {
        Err(_) => report.skipped += 1,
        Ok(None) => {}
        Ok(Some(access)) => {
            let mut relevant = WRITE_BITS;
            if read_denied.iter().any(|denied| within(path, denied)) {
                relevant |= READ_BITS;
            }
            if access & relevant != 0 {
                report.findings.push(Finding {
                    path: path.to_path_buf(),
                    access: access & relevant,
                });
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Walk
// ---------------------------------------------------------------------------------------------

/// Visits every object of `roots`, roots included. A reparse point is neither visited nor followed.
/// Returns how many objects or listings could not be read. `noisy` is true below a directory that
/// [`is_noise`] names.
fn walk(roots: &[PathBuf], visit: &mut dyn FnMut(&Path, bool, bool)) -> u64 {
    use std::os::windows::fs::MetadataExt;

    let mut skipped = 0;
    let mut pending: Vec<(PathBuf, bool)> = roots.iter().map(|r| (r.clone(), false)).collect();
    while let Some((path, noisy)) = pending.pop() {
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            continue;
        }
        let is_dir = metadata.is_dir();
        visit(&path, is_dir, noisy);
        if !is_dir {
            continue;
        }
        let noisy = noisy || is_noise(&path);
        match std::fs::read_dir(&path) {
            Err(_) => skipped += 1,
            Ok(entries) => {
                for entry in entries {
                    match entry {
                        Ok(entry) => pending.push((entry.path(), noisy)),
                        Err(_) => skipped += 1,
                    }
                }
            }
        }
    }
    skipped
}

/// Scans `roots` for objects with an explicit or protected DACL that give the group a relevant
/// right. `read_denied` are the secret files and trees where reading is relevant too.
pub fn scan(
    roots: &[PathBuf],
    read_denied: &[PathBuf],
    check: &mut dyn FnMut(&Path) -> Inspected,
) -> ScanReport {
    let mut report = ScanReport::default();
    let unreadable = walk(roots, &mut |path, _, _| {
        evaluate(path, read_denied, &mut *check, &mut report);
    });
    report.skipped += unreadable;
    report.findings.sort_by(|a, b| a.path.cmp(&b.path));
    report.findings.dedup_by(|a, b| a.path == b.path);
    report
}

// ---------------------------------------------------------------------------------------------
// Target discovery
// ---------------------------------------------------------------------------------------------

/// The targets of model C found on this machine.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Targets {
    /// Files outside the profile that hold secrets, by name: they need a read denial.
    pub secret_files: Vec<PathBuf>,
    /// `.ssh` and `.aws` directories outside the profile: they need a read denial.
    pub secret_dirs: Vec<PathBuf>,
    /// Directories whose explicit or protected DACL lets the group write: they need a write
    /// denial.
    pub write_open: Vec<PathBuf>,
    pub skipped: u64,
}

fn lower_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// Directories whose secret-looking names are build output or test data.
fn is_noise(path: &Path) -> bool {
    matches!(
        lower_name(path).as_str(),
        "node_modules" | "target" | "fixtures"
    )
}

/// Matching is by name, never by content (§3.1 i). An engine's credential file counts only inside
/// that engine's own directory.
fn is_secret_file(path: &Path) -> bool {
    let parent = path.parent().map(lower_name).unwrap_or_default();
    match lower_name(path).as_str() {
        ".env" | ".env.local" | "secrets.properties" | ".netrc" | ".git-credentials" => true,
        ".credentials.json" => parent == ".claude",
        "auth.json" => parent == ".codex",
        _ => false,
    }
}

/// A disk root, the profile root or a directory above it is never a target (model C).
fn is_forbidden_target(path: &Path, profile: &Path) -> bool {
    path.parent().is_none() || within(profile, path)
}

/// A write denial on `path` would be inherited by a `protected` directory (the daemon's data and
/// units folders), and a denial beats the write grant a unit gets there.
fn covers_protected(path: &Path, protected: &[PathBuf]) -> bool {
    protected.iter().any(|p| within(p, path))
}

/// Finds the targets of model C. Write-open directories are looked for under `write_roots` only,
/// never on a `protected` directory or above one. Secrets are looked for under `write_roots` and
/// `secret_roots`, outside `profile` (which is protected by default) and noise directories.
pub fn discover_targets(
    write_roots: &[PathBuf],
    secret_roots: &[PathBuf],
    profile: &Path,
    protected: &[PathBuf],
    check: &mut dyn FnMut(&Path) -> Inspected,
) -> Targets {
    let mut targets = Targets::default();
    let secret = |targets: &mut Targets, path: &Path, is_dir: bool, noisy: bool| {
        if noisy || is_forbidden_target(path, profile) || within(path, profile) {
            return;
        }
        if is_dir && matches!(lower_name(path).as_str(), ".ssh" | ".aws") {
            targets.secret_dirs.push(path.to_path_buf());
        } else if !is_dir && is_secret_file(path) {
            targets.secret_files.push(path.to_path_buf());
        }
    };
    let unreadable = walk(write_roots, &mut |path, is_dir, noisy| {
        secret(&mut targets, path, is_dir, noisy);
        if !is_dir || is_forbidden_target(path, profile) || covers_protected(path, protected) {
            return;
        }
        match check(path) {
            Err(_) => targets.skipped += 1,
            Ok(Some(access)) if access & WRITE_BITS != 0 => {
                targets.write_open.push(path.to_path_buf());
            }
            Ok(_) => {}
        }
    });
    targets.skipped += unreadable;
    let unreadable = walk(secret_roots, &mut |path, is_dir, noisy| {
        secret(&mut targets, path, is_dir, noisy);
    });
    targets.skipped += unreadable;
    for list in [
        &mut targets.secret_files,
        &mut targets.secret_dirs,
        &mut targets.write_open,
    ] {
        list.sort();
        list.dedup();
    }
    targets
}

// ---------------------------------------------------------------------------------------------
// Win32: effective access of the group
// ---------------------------------------------------------------------------------------------

/// The effective access of the sandbox account's groups, computed with Authz. It needs no
/// elevation and no logon of the account.
pub struct GroupAccess {
    manager: AUTHZ_RESOURCE_MANAGER_HANDLE,
    context: AUTHZ_CLIENT_CONTEXT_HANDLE,
}

impl Drop for GroupAccess {
    fn drop(&mut self) {
        // SAFETY: each handle is null or was returned by Authz, and is freed once.
        unsafe {
            if !self.context.is_null() {
                AuthzFreeContext(self.context);
            }
            AuthzFreeResourceManager(self.manager);
        }
    }
}

/// The binary SID of the local group `name`, in `u32`s for the alignment a SID needs.
fn lookup_sid(name: &str) -> io::Result<Vec<u32>> {
    let name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    // A SID is at most 68 bytes and a domain name at most 255 characters.
    let mut sid = vec![0u32; 17];
    let mut sid_size = (sid.len() * size_of::<u32>()) as u32;
    let mut domain = [0u16; 256];
    let mut domain_size = domain.len() as u32;
    let mut kind: SID_NAME_USE = 0;
    // SAFETY: `name` is NUL-terminated and each buffer is passed with its own size.
    let ok = unsafe {
        LookupAccountNameW(
            null(),
            name.as_ptr(),
            sid.as_mut_ptr() as PSID,
            &mut sid_size,
            domain.as_mut_ptr(),
            &mut domain_size,
            &mut kind,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(sid)
}

impl GroupAccess {
    /// The checker for the installed sandbox group. Fails when the group does not exist.
    pub fn for_installed_group() -> io::Result<GroupAccess> {
        let mut sid = lookup_sid(super::install::GROUP)?;
        GroupAccess::from_sid(sid.as_mut_ptr() as PSID)
    }

    /// The checker for the group whose SID string is `sid`.
    pub fn for_sid(sid: &str) -> io::Result<GroupAccess> {
        let sid = OwnedSid::parse(sid)?;
        GroupAccess::from_sid(sid.0)
    }

    /// `group` is only read during the call: Authz copies it into the context.
    fn from_sid(group: PSID) -> io::Result<GroupAccess> {
        let mut manager: AUTHZ_RESOURCE_MANAGER_HANDLE = null_mut();
        // SAFETY: no callbacks and no name; the out pointer is valid.
        let ok = unsafe {
            AuthzInitializeResourceManager(
                AUTHZ_RM_FLAG_NO_AUDIT,
                None,
                None,
                None,
                null(),
                &mut manager,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut access = GroupAccess {
            manager,
            context: null_mut(),
        };

        let mut base: AUTHZ_CLIENT_CONTEXT_HANDLE = null_mut();
        // SAFETY: `group` is a valid SID and `manager` is live.
        let ok = unsafe {
            AuthzInitializeContextFromSid(
                AUTHZ_SKIP_TOKEN_GROUPS,
                group,
                manager,
                null(),
                LUID {
                    LowPart: 0,
                    HighPart: 0,
                },
                null(),
                &mut base,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }

        let added = TOKEN_GROUPS
            .iter()
            .map(|text| OwnedSid::parse(text))
            .collect::<io::Result<Vec<_>>>()
            .and_then(|owned| {
                let sids: Vec<SID_AND_ATTRIBUTES> = owned
                    .iter()
                    .map(|sid| SID_AND_ATTRIBUTES {
                        Sid: sid.0,
                        Attributes: SE_GROUP_ENABLED,
                    })
                    .collect();
                // SAFETY: `base` is live, and `sids` points at SIDs that `owned` keeps alive.
                let ok = unsafe {
                    AuthzAddSidsToContext(
                        base,
                        sids.as_ptr(),
                        sids.len() as u32,
                        null(),
                        0,
                        &mut access.context,
                    )
                };
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        // SAFETY: `base` was returned above; the new context does not depend on it.
        unsafe { AuthzFreeContext(base) };
        added.map(|()| access)
    }

    /// Reads the object's descriptor and computes the group's access, `None` when the DACL is
    /// purely inherited. The caller must not pass a reparse point: this call would follow it.
    pub fn inspect(&self, path: &Path) -> Inspected {
        let sd = Descriptor::read(path)?;
        if !sd.is_explicit()? {
            return Ok(None);
        }
        self.effective(&sd).map(Some)
    }

    fn effective(&self, sd: &Descriptor) -> io::Result<u32> {
        let request = AUTHZ_ACCESS_REQUEST {
            DesiredAccess: MAXIMUM_ALLOWED,
            PrincipalSelfSid: null_mut(),
            ObjectTypeList: null_mut(),
            ObjectTypeListLength: 0,
            OptionalArguments: null_mut(),
        };
        let mut granted = 0u32;
        let mut error = 0u32;
        let mut reply = AUTHZ_ACCESS_REPLY {
            ResultListLength: 1,
            GrantedAccessMask: &mut granted,
            SaclEvaluationResults: null_mut(),
            Error: &mut error,
        };
        // SAFETY: the context and the descriptor are live, and `reply` has room for one result.
        let ok = unsafe {
            AuthzAccessCheck(
                0,
                self.context,
                &request,
                null_mut(),
                sd.raw,
                null(),
                0,
                &mut reply,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // A refusal is reported in `error` with nothing granted, which is the answer.
        Ok(granted)
    }
}

/// A security descriptor with owner, group and DACL, which Authz needs all of.
struct Descriptor {
    raw: PSECURITY_DESCRIPTOR,
    dacl: *mut ACL,
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by GetNamedSecurityInfoW, freed once.
        unsafe { LocalFree(self.raw as _) };
    }
}

impl Descriptor {
    fn read(path: &Path) -> io::Result<Descriptor> {
        use std::os::windows::ffi::OsStrExt;
        let name: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut dacl: *mut ACL = null_mut();
        let mut raw: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: `name` is NUL-terminated and the out pointers are valid.
        let rc = unsafe {
            GetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut raw,
            )
        };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        Ok(Descriptor { raw, dacl })
    }

    /// Whether the DACL says something of its own: absent, protected from inheritance, or holding
    /// at least one entry that is not inherited.
    fn is_explicit(&self) -> io::Result<bool> {
        if self.dacl.is_null() {
            return Ok(true);
        }
        let mut control = 0u16;
        let mut revision = 0u32;
        // SAFETY: `raw` is a live descriptor.
        if unsafe { GetSecurityDescriptorControl(self.raw, &mut control, &mut revision) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if control & SE_DACL_PROTECTED != 0 {
            return Ok(true);
        }
        // SAFETY: zeroed is a valid bit pattern for this plain C struct.
        let mut info: ACL_SIZE_INFORMATION = unsafe { zeroed() };
        // SAFETY: `dacl` is valid while `raw` lives and `info` has the stated size.
        let ok = unsafe {
            GetAclInformation(
                self.dacl,
                &mut info as *mut ACL_SIZE_INFORMATION as *mut c_void,
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        for index in 0..info.AceCount {
            let mut ace: *mut c_void = null_mut();
            // SAFETY: `index` is below the ACE count of a valid ACL.
            if unsafe { GetAce(self.dacl, index, &mut ace) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: every ACE starts with a header whose second byte is its flags.
            let flags = unsafe { *(ace as *const u8).add(1) };
            if flags & INHERITED_ACE == 0 {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

// ---------------------------------------------------------------------------------------------
// The periodic scan
// ---------------------------------------------------------------------------------------------

/// Low CPU and I/O priority for the current thread while it lives.
struct BackgroundPriority;

impl BackgroundPriority {
    fn enter() -> BackgroundPriority {
        // SAFETY: the pseudo-handle of the current thread is always valid. A failure only means the
        // scan runs at normal priority.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
        BackgroundPriority
    }
}

impl Drop for BackgroundPriority {
    fn drop(&mut self) {
        // SAFETY: as above.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END) };
    }
}

/// The outcome of one periodic scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rescan {
    pub report: ScanReport,
    pub verdict: Verdict,
}

/// What a daemon loop calls every [`SCAN_INTERVAL`], on a blocking thread: scan at background
/// priority and compare with `baseline`.
pub fn periodic_scan(
    roots: &[PathBuf],
    read_denied: &[PathBuf],
    baseline: &Baseline,
) -> io::Result<Rescan> {
    let access = GroupAccess::for_installed_group()?;
    let _priority = BackgroundPriority::enter();
    let report = scan(roots, read_denied, &mut |path| access.inspect(path));
    let verdict = compare(baseline, &report);
    Ok(Rescan { report, verdict })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::win::acl::{AceSpec, GroupSid, apply};

    const MODIFY: u32 = 0x0013_01BF;
    const READ_EXECUTE: u32 = 0x0012_00A9;

    fn report_of(paths: &[(&str, u32)], read_denied: &[PathBuf]) -> ScanReport {
        let mut report = ScanReport::default();
        for (path, access) in paths {
            evaluate(
                Path::new(path),
                read_denied,
                &mut |_| Ok(Some(*access)),
                &mut report,
            );
        }
        report
    }

    #[test]
    fn a_new_object_giving_the_group_access_disarms_and_names_the_path() {
        let before = report_of(&[(r"C:\ProgramData\known", MODIFY)], &[]);
        let baseline = Baseline::from_report(&before);
        assert_eq!(compare(&baseline, &before), Verdict::Keep);

        let after = report_of(
            &[
                (r"C:\ProgramData\known", MODIFY),
                (r"C:\ProgramData\new", MODIFY),
                (r"C:\ProgramData\readable", READ_EXECUTE),
            ],
            &[],
        );
        let verdict = compare(&baseline, &after);

        assert_eq!(
            verdict,
            Verdict::Disarm {
                paths: vec![PathBuf::from(r"C:\ProgramData\new")]
            }
        );
        assert!(verdict.to_string().contains(r"C:\ProgramData\new"));
    }

    #[test]
    fn reading_counts_only_below_a_read_denied_target_and_gained_rights_disarm() {
        let denied = [PathBuf::from(r"C:\Work\.ssh")];
        let report = report_of(&[(r"c:\work\.SSH\id", READ_EXECUTE)], &denied);
        assert_eq!(report.findings[0].access, READ_BITS);

        let baseline = Baseline::from_report(&report);
        let wider = report_of(&[(r"C:\Work\.ssh\id", MODIFY)], &denied);
        assert!(matches!(compare(&baseline, &wider), Verdict::Disarm { .. }));
    }

    #[test]
    fn an_unreadable_object_is_skipped_and_counted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("locked"), "").unwrap();
        let missing = dir.path().join("missing");

        let report = scan(&[dir.path().to_path_buf(), missing], &[], &mut |path| {
            if lower_name(path) == "locked" {
                Err(io::ErrorKind::PermissionDenied.into())
            } else {
                Ok(None)
            }
        });

        assert_eq!(report.skipped, 2);
        assert!(report.findings.is_empty());
    }

    #[test]
    fn discovery_finds_secrets_by_name_outside_the_profile_and_noise() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let profile = root.join("profile");
        for file in [
            r"app\.env",
            r"app\secrets.rs",
            r"app\auth.json",
            r"app\.codex\auth.json",
            r"app\node_modules\pkg\.env",
            r"app\target\.netrc",
            r"app\fixtures\.env.local",
            r"app\.ssh\id",
            r"profile\.env",
            r"profile\.aws\credentials",
        ] {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }

        let targets =
            discover_targets(&[], &[root.to_path_buf()], &profile, &[], &mut |_| Ok(None));

        assert_eq!(
            targets.secret_files,
            vec![root.join(r"app\.codex\auth.json"), root.join(r"app\.env")]
        );
        assert_eq!(targets.secret_dirs, vec![root.join(r"app\.ssh")]);
        assert!(targets.write_open.is_empty());
    }

    #[test]
    fn the_profile_root_and_what_is_above_it_are_never_targets() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let profile = root.join("users").join("owner");
        std::fs::create_dir_all(profile.join("open")).unwrap();

        let targets = discover_targets(&[root.to_path_buf()], &[], &profile, &[], &mut |_| {
            Ok(Some(MODIFY))
        });

        assert_eq!(targets.write_open, vec![profile.join("open")]);
        assert!(is_forbidden_target(Path::new(r"C:\"), &profile));
    }

    #[test]
    fn the_units_folder_and_what_is_above_it_never_get_a_write_denial() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let units = root.join("app").join("sandbox").join("units");
        std::fs::create_dir_all(&units).unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::write(root.join("other").join("file"), "").unwrap();

        let targets = discover_targets(
            &[root.to_path_buf()],
            &[],
            &root.join("profile"),
            std::slice::from_ref(&units),
            &mut |_| Ok(Some(MODIFY)),
        );

        // Neither the units folder nor an ancestor, and no plain file.
        assert_eq!(targets.write_open, vec![root.join("other")]);
    }

    #[test]
    fn authz_sees_an_explicit_grant_to_the_group() {
        const GROUP_SID: &str = "S-1-5-21-1111111111-2222222222-3333333333-4444";
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tool");
        std::fs::write(&file, "").unwrap();
        let access = GroupAccess::for_sid(GROUP_SID).unwrap();
        assert_eq!(access.inspect(&file).unwrap(), None);

        let group = GroupSid::new(GROUP_SID).unwrap();
        apply(&file, &AceSpec::toolchain_grant(&group)).unwrap();

        // What the temp directory passes down to Everyone or Users counts too and differs between
        // machines, so only what the group's own entries decide is asserted.
        let granted = access.inspect(&file).unwrap().expect("explicit entry");
        assert_eq!(granted & READ_BITS, READ_BITS);

        apply(&file, &AceSpec::read_denial(&group)).unwrap();
        apply(&file, &AceSpec::write_denial(&group)).unwrap();

        let denied = access.inspect(&file).unwrap().expect("explicit entry");
        assert_eq!(denied & (READ_BITS | WRITE_BITS), 0);
    }
}
