//! File ACEs of the sandbox (design D8.3, D8.4, model C): what each entry says, and how one is
//! added to or removed from exactly one listed object.
//!
//! The specifications are plain data built by constructors, apart from the Win32 calls. Writes go
//! through `SetNamedSecurityInfoW` on the listed object only, never through `icacls`; Windows
//! propagates an inheritable entry of a directory to what is already under it. Existing entries are
//! kept byte for byte and the canonical order (explicit deny, explicit allow, inherited) is
//! preserved.
//!
//! Callers that keep the install list call [`record_for`], skip the entry if [`is_present`] (it was
//! there before, so an uninstall must not remove it), register the record and then call [`apply`].

use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{
    GetNamedSecurityInfoW, SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows_sys::Win32::Security::{
    ACL, ACL_SIZE_INFORMATION, AclSizeInformation, AddAce, DACL_SECURITY_INFORMATION, GetAce,
    GetAclInformation, GetLengthSid, GetSecurityDescriptorControl, InitializeAcl,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
    UNPROTECTED_DACL_SECURITY_INFORMATION,
};

use super::launch::OwnedSid;

// File and standard rights (winnt.h), spelled out so no extra windows-sys feature is needed.
const FILE_READ_DATA: u32 = 0x0000_0001; // FILE_LIST_DIRECTORY on a directory
const FILE_WRITE_DATA: u32 = 0x0000_0002; // FILE_ADD_FILE on a directory
const FILE_APPEND_DATA: u32 = 0x0000_0004; // FILE_ADD_SUBDIRECTORY on a directory
const FILE_READ_EA: u32 = 0x0000_0008;
const FILE_WRITE_EA: u32 = 0x0000_0010;
const FILE_DELETE_CHILD: u32 = 0x0000_0040;
const FILE_WRITE_ATTRIBUTES: u32 = 0x0000_0100;
const DELETE: u32 = 0x0001_0000;
const WRITE_DAC: u32 = 0x0004_0000;
const WRITE_OWNER: u32 = 0x0008_0000;
/// `FILE_GENERIC_READ | FILE_GENERIC_EXECUTE`, what icacls calls `RX`.
const READ_EXECUTE: u32 = 0x0012_00A9;
/// What icacls calls `M`.
const MODIFY: u32 = 0x0013_01BF;

/// Never `FILE_READ_ATTRIBUTES`: Node `realpath`, Go and git `lstat` need it (D8.3).
const READ_DENIAL: u32 = FILE_READ_DATA | FILE_READ_EA;
/// Write rights only: no read bit, no `SYNCHRONIZE`, no `READ_CONTROL`, so reading still works.
const WRITE_DENIAL: u32 = FILE_WRITE_DATA
    | FILE_APPEND_DATA
    | FILE_WRITE_EA
    | FILE_DELETE_CHILD
    | FILE_WRITE_ATTRIBUTES
    | DELETE
    | WRITE_DAC
    | WRITE_OWNER;

const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;
const OBJECT_INHERIT: u8 = 0x01;
const CONTAINER_INHERIT: u8 = 0x02;
const INHERITED: u8 = 0x10;

// ---------------------------------------------------------------------------------------------
// Specifications (no OS calls)
// ---------------------------------------------------------------------------------------------

/// The SID of the sandbox group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupSid(String);

/// The SID of one unit, the restricting SID of its write-restricted token. Never the group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitSid(String);

/// `S-1-5-21-...` in one spelling, so two writings of a SID compare equal. Any other family
/// (Everyone, Users, the logon SIDs) is refused: no entry here is ever meant for one.
fn canonical_sid(text: &str) -> io::Result<String> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not an S-1-5-21 SID: {text}"),
        )
    };
    let upper = text.to_ascii_uppercase();
    let rest = upper.strip_prefix("S-1-5-21-").ok_or_else(invalid)?;
    let mut sid = String::from("S-1-5-21");
    for part in rest.split('-') {
        let value: u32 = part.parse().map_err(|_| invalid())?;
        sid.push('-');
        sid.push_str(&value.to_string());
    }
    Ok(sid)
}

impl GroupSid {
    pub fn new(sid: &str) -> io::Result<GroupSid> {
        canonical_sid(sid).map(GroupSid)
    }
}

impl UnitSid {
    /// Refuses the group's own SID: a write grant to the group silently grants nothing under a
    /// write-restricted token (§3.1 h), because the group is not a restricting SID.
    pub fn new(sid: &str, group: &GroupSid) -> io::Result<UnitSid> {
        let sid = canonical_sid(sid)?;
        if sid == group.0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the sandbox group is not a unit SID",
            ));
        }
        Ok(UnitSid(sid))
    }
}

/// Allow or deny.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AceKind {
    Allow,
    Deny,
}

/// One entry to add. Only the constructors build one, so a write grant cannot name the group.
/// Every entry is inherited by what is under a directory, and is plain on a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AceSpec {
    kind: AceKind,
    principal: String,
    mask: u32,
}

impl AceSpec {
    /// The group may not read the contents of a secret file or tree (D8.3).
    pub fn read_denial(group: &GroupSid) -> AceSpec {
        AceSpec {
            kind: AceKind::Deny,
            principal: group.0.clone(),
            mask: READ_DENIAL,
        }
    }

    /// The group may read and execute a toolchain location (D8.4).
    pub fn toolchain_grant(group: &GroupSid) -> AceSpec {
        AceSpec {
            kind: AceKind::Allow,
            principal: group.0.clone(),
            mask: READ_EXECUTE,
        }
    }

    /// One unit may write where it works (§3.1 h).
    pub fn write_grant(unit: &UnitSid) -> AceSpec {
        AceSpec {
            kind: AceKind::Allow,
            principal: unit.0.clone(),
            mask: MODIFY,
        }
    }

    /// The group may not write an object that is otherwise writable by it (§3.1 b); reading is
    /// left as it was.
    pub fn write_denial(group: &GroupSid) -> AceSpec {
        AceSpec {
            kind: AceKind::Deny,
            principal: group.0.clone(),
            mask: WRITE_DENIAL,
        }
    }
}

/// One entry on one path, exactly as written: what the install list keeps and [`revoke`] removes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AceRecord {
    pub path: PathBuf,
    pub kind: AceKind,
    pub principal: String,
    pub mask: u32,
    /// The `AceFlags` byte: object and container inherit on a directory, zero on a file.
    pub flags: u8,
}

/// Whether `target` is a disk root, the profile root or a directory above it. Both paths must be
/// canonical. A denial there would reach the whole disk or profile (model C forbids it).
fn denial_is_forbidden(target: &Path, profile: &Path) -> bool {
    let folded = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    target.parent().is_none() || folded(profile).starts_with(folded(target))
}

// ---------------------------------------------------------------------------------------------
// ACE bytes (no OS calls)
// ---------------------------------------------------------------------------------------------

/// Header, mask and SID of an access-allowed or access-denied ACE.
fn ace_bytes(kind: AceKind, flags: u8, mask: u32, sid: &[u8]) -> Vec<u8> {
    let kind = match kind {
        AceKind::Allow => ACCESS_ALLOWED_ACE_TYPE,
        AceKind::Deny => ACCESS_DENIED_ACE_TYPE,
    };
    let size = (8 + sid.len()) as u16;
    let mut ace = vec![kind, flags];
    ace.extend_from_slice(&size.to_le_bytes());
    ace.extend_from_slice(&mask.to_le_bytes());
    ace.extend_from_slice(sid);
    ace
}

/// The explicit entry equal to `wanted` in type, flags, mask and SID. Inherited entries carry the
/// inherited flag and so never match.
fn position_of(aces: &[Vec<u8>], wanted: &[u8]) -> Option<usize> {
    aces.iter().position(|ace| ace == wanted)
}

/// Adds `ace` keeping the canonical order: a deny goes first, an allow after the last explicit
/// entry.
fn insert_canonical(aces: &mut Vec<Vec<u8>>, ace: Vec<u8>) {
    let at = if ace[0] == ACCESS_DENIED_ACE_TYPE {
        0
    } else {
        aces.iter()
            .position(|a| a[1] & INHERITED != 0)
            .unwrap_or(aces.len())
    };
    aces.insert(at, ace);
}

// ---------------------------------------------------------------------------------------------
// Win32
// ---------------------------------------------------------------------------------------------

/// The canonical form of `path` as the security APIs take it: links resolved, and the `\\?\`
/// prefix dropped from a short drive path. A missing path is `NotFound`.
fn canonical(path: &Path) -> io::Result<PathBuf> {
    let full = std::fs::canonicalize(path)?;
    let text = full.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.len() < 248 && rest.as_bytes().get(1) == Some(&b':') => {
            Ok(PathBuf::from(rest))
        }
        _ => Ok(full),
    }
}

fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// The binary form of a SID string.
fn sid_bytes(text: &str) -> io::Result<Vec<u8>> {
    let sid = OwnedSid::parse(text)?;
    // SAFETY: `sid` is a valid SID, and `GetLengthSid` gives the length of its allocation.
    let bytes = unsafe {
        std::slice::from_raw_parts(sid.0 as *const u8, GetLengthSid(sid.0) as usize).to_vec()
    };
    Ok(bytes)
}

/// A copy of one object's DACL.
struct Dacl {
    revision: u8,
    protected: bool,
    aces: Vec<Vec<u8>>,
}

/// Frees a security descriptor returned by `GetNamedSecurityInfoW`.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by GetNamedSecurityInfoW, freed once.
        unsafe { LocalFree(self.0 as _) };
    }
}

fn read_dacl(path: &Path) -> io::Result<Dacl> {
    let name = wide_path(path);
    let mut acl: *mut ACL = null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `name` is NUL-terminated and the out pointers are valid.
    let rc = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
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
    let sd = Descriptor(sd);
    // A null DACL allows everyone everything; writing one entry into it would shut the others out.
    if acl.is_null() {
        return Err(io::Error::other("the object has no DACL; not editing it"));
    }
    let mut control = 0u16;
    let mut revision = 0u32;
    // SAFETY: `sd` is the live descriptor just returned.
    if unsafe { GetSecurityDescriptorControl(sd.0, &mut control, &mut revision) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: zeroed is a valid bit pattern for this plain C struct.
    let mut info: ACL_SIZE_INFORMATION = unsafe { zeroed() };
    // SAFETY: `acl` is valid while `sd` lives and `info` has the stated size.
    let ok = unsafe {
        GetAclInformation(
            acl,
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
        if unsafe { GetAce(acl, index, &mut ace) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let ace = ace as *const u8;
        // SAFETY: every ACE starts with a header whose bytes 2..4 are its whole size.
        let bytes = unsafe {
            let size = u16::from_le_bytes([*ace.add(2), *ace.add(3)]) as usize;
            std::slice::from_raw_parts(ace, size).to_vec()
        };
        aces.push(bytes);
    }
    Ok(Dacl {
        // SAFETY: `acl` is a valid ACL while `sd` lives.
        revision: unsafe { (*acl).AclRevision },
        protected: control & SE_DACL_PROTECTED != 0,
        aces,
    })
}

/// Sets `dacl` on `path`, keeping whether it is protected from inheritance.
fn write_dacl(path: &Path, dacl: &Dacl) -> io::Result<()> {
    let length = size_of::<ACL>() + dacl.aces.iter().map(Vec::len).sum::<usize>();
    if length > u16::MAX as usize {
        return Err(io::Error::other("the DACL would exceed the ACL size limit"));
    }
    // u32 elements give the alignment an ACL needs.
    let mut buffer = vec![0u32; length.div_ceil(4)];
    let acl = buffer.as_mut_ptr() as *mut ACL;
    let revision = u32::from(dacl.revision);
    // SAFETY: the buffer is aligned and at least as long as stated.
    if unsafe { InitializeAcl(acl, (buffer.len() * 4) as u32, revision) } == 0 {
        return Err(io::Error::last_os_error());
    }
    for ace in &dacl.aces {
        // SAFETY: `ace` is one whole ACE and the ACL was sized to hold them all; u32::MAX appends.
        let ok = unsafe {
            AddAce(
                acl,
                revision,
                u32::MAX,
                ace.as_ptr() as *const c_void,
                ace.len() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    let protection = if dacl.protected {
        PROTECTED_DACL_SECURITY_INFORMATION
    } else {
        UNPROTECTED_DACL_SECURITY_INFORMATION
    };
    let name = wide_path(path);
    // SAFETY: `name` is NUL-terminated and `acl` was just built in `buffer`, which is still alive.
    let rc = unsafe {
        SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | protection,
            null_mut(),
            null_mut(),
            acl,
            null(),
        )
    };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    Ok(())
}

/// The record of what [`apply`] would write for `spec` on `path`. Refuses a denial on a disk root,
/// on the user profile root or above it.
pub fn record_for(path: &Path, spec: &AceSpec) -> io::Result<AceRecord> {
    let path = canonical(path)?;
    if spec.kind == AceKind::Deny {
        // Without a known profile the check cannot be made, so no denial is written.
        let profile = std::env::var_os("USERPROFILE")
            .ok_or_else(|| io::Error::other("USERPROFILE is not set"))?;
        if denial_is_forbidden(&path, &canonical(Path::new(&profile))?) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("no denial on a root: {}", path.display()),
            ));
        }
    }
    let flags = if path.is_dir() {
        OBJECT_INHERIT | CONTAINER_INHERIT
    } else {
        0
    };
    Ok(AceRecord {
        path,
        kind: spec.kind,
        principal: spec.principal.clone(),
        mask: spec.mask,
        flags,
    })
}

/// Whether the path already has exactly this explicit entry. A missing path has none.
pub fn is_present(record: &AceRecord) -> io::Result<bool> {
    let wanted = ace_bytes(
        record.kind,
        record.flags,
        record.mask,
        &sid_bytes(&record.principal)?,
    );
    match read_dacl(&record.path) {
        Ok(dacl) => Ok(position_of(&dacl.aces, &wanted).is_some()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// What [`apply`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    /// The entry was written; revoking the record undoes it.
    Added(AceRecord),
    /// The identical entry was already there; nothing was written and it is not ours to remove.
    AlreadyPresent(AceRecord),
}

/// Adds `spec` to the DACL of `path`, and to nothing else that was not inheriting from it.
pub fn apply(path: &Path, spec: &AceSpec) -> io::Result<Applied> {
    let record = record_for(path, spec)?;
    let ace = ace_bytes(
        record.kind,
        record.flags,
        record.mask,
        &sid_bytes(&record.principal)?,
    );
    let mut dacl = read_dacl(&record.path)?;
    if position_of(&dacl.aces, &ace).is_some() {
        return Ok(Applied::AlreadyPresent(record));
    }
    insert_canonical(&mut dacl.aces, ace);
    write_dacl(&record.path, &dacl)?;
    Ok(Applied::Added(record))
}

/// What [`revoke`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Revoked {
    Removed,
    /// The path or the entry is not there.
    NotFound,
}

/// Removes the one explicit entry the record describes: same type, principal, mask and flags.
/// Every other entry, including another of the same principal, stays.
pub fn revoke(record: &AceRecord) -> io::Result<Revoked> {
    let ace = ace_bytes(
        record.kind,
        record.flags,
        record.mask,
        &sid_bytes(&record.principal)?,
    );
    let mut dacl = match read_dacl(&record.path) {
        Ok(dacl) => dacl,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Revoked::NotFound),
        Err(e) => return Err(e),
    };
    let Some(index) = position_of(&dacl.aces, &ace) else {
        return Ok(Revoked::NotFound);
    };
    dacl.aces.remove(index);
    write_dacl(&record.path, &dacl)?;
    Ok(Revoked::Removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    const GROUP_SID: &str = "S-1-5-21-1111111111-2222222222-3333333333-1000";
    const UNIT_SID: &str = "S-1-5-21-1111111111-2222222222-3333333333-1001";

    fn group() -> GroupSid {
        GroupSid::new(GROUP_SID).unwrap()
    }

    fn explicit(path: &Path) -> Vec<Vec<u8>> {
        let mut aces = read_dacl(path).unwrap().aces;
        aces.retain(|ace| ace[1] & INHERITED == 0);
        aces
    }

    #[test]
    fn a_denial_never_includes_read_attributes() {
        for spec in [
            AceSpec::read_denial(&group()),
            AceSpec::write_denial(&group()),
        ] {
            assert_eq!(spec.kind, AceKind::Deny);
            assert_eq!(spec.mask & FILE_READ_ATTRIBUTES, 0);
        }
        assert_eq!(AceSpec::read_denial(&group()).mask, 0x9);
        // The write denial takes nothing a read needs.
        assert_eq!(AceSpec::write_denial(&group()).mask & READ_EXECUTE, 0);
    }

    #[test]
    fn the_write_grant_goes_to_the_unit_sid_never_the_group() {
        assert!(UnitSid::new(GROUP_SID, &group()).is_err());
        let respelled = GROUP_SID.to_ascii_lowercase().replace("-1000", "-01000");
        assert!(UnitSid::new(&respelled, &group()).is_err());
        assert!(UnitSid::new("S-1-1-0", &group()).is_err());

        let unit = UnitSid::new(UNIT_SID, &group()).unwrap();
        let spec = AceSpec::write_grant(&unit);
        assert_eq!(spec.kind, AceKind::Allow);
        assert_eq!(spec.principal, UNIT_SID);
        // The group's only grant gives no write.
        assert_eq!(AceSpec::toolchain_grant(&group()).mask & WRITE_DENIAL, 0);
    }

    #[test]
    fn roots_and_everything_above_the_profile_take_no_denial() {
        let profile = Path::new(r"C:\Users\someone");
        for refused in [r"C:\", r"D:\", r"C:\Users", r"c:\users\SOMEONE"] {
            assert!(
                denial_is_forbidden(Path::new(refused), profile),
                "{refused}"
            );
        }
        for allowed in [r"C:\Users\someone\.ssh", r"C:\ProgramData\x"] {
            assert!(
                !denial_is_forbidden(Path::new(allowed), profile),
                "{allowed}"
            );
        }
        let root = std::env::temp_dir()
            .ancestors()
            .last()
            .unwrap()
            .to_path_buf();
        assert!(record_for(&root, &AceSpec::read_denial(&group())).is_err());
    }

    #[test]
    fn revoke_removes_exactly_what_apply_added() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("secret.env");
        std::fs::write(&file, "x").unwrap();

        // An allow entry of the same principal that was there first.
        let Applied::Added(kept) = apply(&file, &AceSpec::toolchain_grant(&group())).unwrap()
        else {
            panic!("a fresh file had the entry");
        };
        let before = explicit(&file);

        let denial = AceSpec::read_denial(&group());
        let Applied::Added(record) = apply(&file, &denial).unwrap() else {
            panic!("a fresh file had the denial");
        };
        assert_eq!(record.flags, 0);
        assert_eq!(explicit(&file)[0][0], ACCESS_DENIED_ACE_TYPE);
        assert_eq!(
            apply(&file, &denial).unwrap(),
            Applied::AlreadyPresent(record.clone())
        );

        let json = serde_json::to_string(&record).unwrap();
        let loaded: AceRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(revoke(&loaded).unwrap(), Revoked::Removed);
        assert_eq!(revoke(&loaded).unwrap(), Revoked::NotFound);
        assert_eq!(explicit(&file), before);
        assert!(is_present(&kept).unwrap());

        let gone = AceRecord {
            path: dir.path().join("missing"),
            ..record
        };
        assert_eq!(revoke(&gone).unwrap(), Revoked::NotFound);
    }

    #[test]
    fn a_directory_entry_is_inherited_by_what_is_already_there() {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("child");
        std::fs::write(&child, "x").unwrap();

        let spec = AceSpec::write_grant(&UnitSid::new(UNIT_SID, &group()).unwrap());
        let Applied::Added(record) = apply(dir.path(), &spec).unwrap() else {
            panic!("a fresh directory had the entry");
        };
        assert_eq!(record.flags, OBJECT_INHERIT | CONTAINER_INHERIT);
        let sid = sid_bytes(UNIT_SID).unwrap();
        let has = |path: &Path| {
            let aces = read_dacl(path).unwrap().aces;
            aces.iter().any(|ace| ace.get(8..) == Some(&sid[..]))
        };
        assert!(has(&child));

        assert_eq!(revoke(&record).unwrap(), Revoked::Removed);
        assert!(!has(&child));
    }
}
