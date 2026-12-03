//! Windows sandbox primitives: the kill-on-close job object, the private desktop and the launch.
//!
//! Declared from `sandbox.rs` behind `#[cfg(windows)]`.
#![allow(dead_code)]

pub mod accounts;
pub mod acl;
#[cfg(test)]
mod contain;
pub mod desktop;
pub mod install;
pub mod job;
pub mod launch;
pub mod registry;
pub mod scan;
pub mod wfp;
pub mod winsta;

/// Which file access entries the installed sandbox needs, and how they are added: the group's
/// toolchain read grants, the read denials on discovered secrets, the write denials on
/// group-writable objects, and the grant on a project's `.git\objects`. Every entry is on the
/// install list BEFORE it is written, so an uninstall can remove it.
pub mod grants {
    use std::io;
    use std::path::{Path, PathBuf};

    use super::acl::{self, AceSpec, Applied, GroupSid};
    use super::install::{GROUP, InstallError, OsError, SandboxOs, WindowsOs};
    use super::registry::{self, Change, InstallRegistry};
    use super::scan::{self, GroupAccess, Targets};

    /// Everything one install or rescan wants protected or granted.
    #[derive(Default)]
    pub struct Plan {
        /// Paths the group may read and execute.
        pub toolchain: Vec<PathBuf>,
        /// `.git\objects` of registered projects, also readable by the group.
        pub projects: Vec<PathBuf>,
        /// What scan discovery found.
        pub targets: Targets,
    }

    /// What [`add_aces`] did.
    #[derive(Debug, Default)]
    pub struct Report {
        /// Paths that got a new entry.
        pub added: Vec<PathBuf>,
        /// Paths whose entry could not be written, with the reason.
        pub failed: Vec<(PathBuf, String)>,
    }

    /// The objects directory of the project at `root`.
    pub fn project_objects(root: &Path) -> PathBuf {
        root.join(".git").join("objects")
    }

    /// The toolchain the sandbox accounts run, and the daemon executable. Missing ones are skipped
    /// when the entries are added.
    pub fn toolchain_paths() -> Vec<PathBuf> {
        let mut paths = vec![
            PathBuf::from(r"C:\Projects\cargo\bin"),
            PathBuf::from(r"C:\Tools\npm"),
        ];
        if let Some(home) = std::env::var_os("RUSTUP_HOME") {
            paths.push(PathBuf::from(home));
        }
        // Documented exception: this one lies inside the owner's profile. It stays a single
        // isolated read and execute entry on the Python directory, with no entry on any ancestor,
        // because the test selector needs yaml and the hooks need the standard library of Python
        // 3.11 or later.
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            paths.push(PathBuf::from(local).join(r"Programs\Python\Python311"));
        }
        if let Ok(daemon) = std::env::current_exe() {
            paths.push(daemon);
        }
        paths
    }

    /// The most file entries one install or rescan may plan. Model C needs a handful: about nine
    /// group-writable ProgramData folders, about ten secret files and the toolchain. A plan above
    /// this means the scope is wrong, so nothing is written.
    pub const MAX_ENTRIES: usize = 64;

    /// Stands in for the group's SID in a dry run before the group exists. It names no account,
    /// so what it can write is what `Everyone`, `Users` and the like can.
    pub const UNINSTALLED_SID: &str = "S-1-5-21-0-0-0-1000";

    /// Finds what must be denied to the group with `sid`. Write denials are looked for under
    /// `write_roots` only (`%ProgramData%`), never on a `protected` path or above one; secrets
    /// are looked for under `write_roots` and `secret_roots`. Never the whole system drive.
    pub fn discover(
        sid: &str,
        write_roots: &[PathBuf],
        secret_roots: &[PathBuf],
        protected: &[PathBuf],
    ) -> io::Result<Targets> {
        let profile = std::env::var_os("USERPROFILE")
            .ok_or_else(|| io::Error::other("USERPROFILE is not set"))?;
        let access = GroupAccess::for_sid(sid)?;
        Ok(scan::discover_targets(
            write_roots,
            secret_roots,
            Path::new(&profile),
            protected,
            &mut |path: &Path| access.inspect(path),
        ))
    }

    /// `%ProgramData%`, the only place write denials are looked for.
    pub fn program_data() -> io::Result<PathBuf> {
        std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::other("ProgramData is not set"))
    }

    #[derive(Debug, Clone, Copy)]
    enum Entry {
        Grant,
        DenyRead,
        DenyWrite,
    }

    /// Every entry `plan` asks for: read grants, then read denials, then write denials.
    fn wanted(plan: &Plan) -> impl Iterator<Item = (&PathBuf, Entry)> {
        let targets = &plan.targets;
        plan.toolchain
            .iter()
            .chain(&plan.projects)
            .map(|p| (p, Entry::Grant))
            .chain(
                targets
                    .secret_files
                    .iter()
                    .chain(&targets.secret_dirs)
                    .map(|p| (p, Entry::DenyRead)),
            )
            .chain(targets.write_open.iter().map(|p| (p, Entry::DenyWrite)))
    }

    /// One line per planned entry. Missing paths are left out, as when adding.
    pub fn planned(plan: &Plan) -> Vec<String> {
        wanted(plan)
            .filter(|(path, _)| path.exists())
            .map(|(path, entry)| {
                let kind = match entry {
                    Entry::Grant => "allow read",
                    Entry::DenyRead => "deny read",
                    Entry::DenyWrite => "deny write",
                };
                format!("{kind}  {}", path.display())
            })
            .collect()
    }

    /// Refuses a plan of `count` entries above [`MAX_ENTRIES`].
    pub fn check_ceiling(count: usize) -> Result<(), String> {
        if count > MAX_ENTRIES {
            return Err(format!(
                "sandbox: {count} access entries planned, above the ceiling of {MAX_ENTRIES}; \
                 no entry was written"
            ));
        }
        Ok(())
    }

    fn installed(list: &InstallRegistry) -> bool {
        list.entries
            .iter()
            .any(|c| matches!(c, Change::Group { name } if name == GROUP))
    }

    fn os_err(step: impl Into<String>) -> impl FnOnce(OsError) -> InstallError {
        let step = step.into();
        move |error| InstallError::Os { step, error }
    }

    fn other(step: &str, error: io::Error) -> InstallError {
        InstallError::Os {
            step: step.into(),
            error: OsError::Other(error.to_string()),
        }
    }

    fn group_sid(os: &dyn SandboxOs) -> Result<GroupSid, InstallError> {
        let sid = os.group_sid(GROUP).map_err(os_err("read the group SID"))?;
        GroupSid::new(&sid).map_err(|e| other("read the group SID", e))
    }

    /// A disk root, the owner's profile or anything above it is never touched, grants included.
    fn forbidden(path: &Path) -> bool {
        if path.parent().is_none() {
            return true;
        }
        // Both sides in the same canonical form: a record's path may have lost the `\\?\` prefix.
        let Ok(full) = std::fs::canonicalize(path) else {
            return true;
        };
        std::env::var_os("USERPROFILE")
            .and_then(|p| std::fs::canonicalize(p).ok())
            .is_some_and(|profile| profile.starts_with(&full))
    }

    /// What [`add_one`] did with one path.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Outcome {
        /// A new entry was written.
        Added,
        /// The entry was already there.
        AlreadyThere,
        /// A missing or forbidden path: there is no entry.
        Skipped,
    }

    fn list_err(e: io::Error) -> InstallError {
        InstallError::List(e.to_string())
    }

    /// Adds one entry, listing it first, all under the list lock and on a freshly loaded list so
    /// that another writer's entries survive. An entry that was already there stays unlisted:
    /// uninstall must not remove what install did not create.
    fn add_one(
        os: &dyn SandboxOs,
        data_dir: &Path,
        path: &Path,
        spec: &AceSpec,
    ) -> Result<Outcome, InstallError> {
        let step = format!("add an entry on {}", path.display());
        let record = match acl::record_for(path, spec) {
            Ok(record) => record,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Outcome::Skipped),
            Err(e) => return Err(other(&step, e)),
        };
        if forbidden(&record.path) {
            return Ok(Outcome::Skipped);
        }
        let _lock = registry::lock(data_dir).map_err(list_err)?;
        let mut list = InstallRegistry::load(data_dir).map_err(list_err)?;
        // An uninstall may have run since the caller looked.
        if !installed(&list) {
            return Err(InstallError::List("the sandbox is not installed".into()));
        }
        if os.has_ace(&record).map_err(os_err(step.clone()))? {
            return Ok(Outcome::AlreadyThere);
        }
        let change = Change::Ace { record };
        let appended = !list.entries.contains(&change);
        if appended {
            list.append_and_save(data_dir, change.clone())
                .map_err(list_err)?;
        }
        // A failed write keeps its list entry: removing an entry that is not there is not an error.
        match os.add_ace(path, spec).map_err(os_err(step))? {
            Applied::Added(_) => Ok(Outcome::Added),
            Applied::AlreadyPresent(_) => {
                if appended {
                    list.entries.retain(|c| c != &change);
                    list.save(data_dir).map_err(list_err)?;
                }
                Ok(Outcome::AlreadyThere)
            }
        }
    }

    /// Adds every entry of `plan` that is not there yet. One path that fails does not stop the
    /// others; a list that cannot be written does.
    pub fn add_aces(
        os: &dyn SandboxOs,
        data_dir: &Path,
        plan: &Plan,
    ) -> Result<Report, InstallError> {
        let list = InstallRegistry::load(data_dir).map_err(list_err)?;
        if !installed(&list) {
            return Err(InstallError::List("the sandbox is not installed".into()));
        }
        check_ceiling(planned(plan).len()).map_err(InstallError::List)?;
        let sid = group_sid(os)?;
        let grant = AceSpec::toolchain_grant(&sid);
        let read = AceSpec::read_denial(&sid);
        let write = AceSpec::write_denial(&sid);

        let mut report = Report::default();
        for (path, entry) in wanted(plan) {
            let spec = match entry {
                Entry::Grant => &grant,
                Entry::DenyRead => &read,
                Entry::DenyWrite => &write,
            };
            match add_one(os, data_dir, path, spec) {
                Ok(Outcome::Added) => report.added.push(path.clone()),
                Ok(Outcome::AlreadyThere | Outcome::Skipped) => {}
                Err(e @ InstallError::List(_)) => return Err(e),
                Err(e) => report.failed.push((path.clone(), e.to_string())),
            }
        }
        Ok(report)
    }

    /// Grants the sandbox group read and execute on a project's `.git\objects` and records it.
    ///
    /// Signature: `pub fn grant_project_objects(data_dir: &Path, project_root: &Path) ->
    /// Result<bool, InstallError>`, at `sandbox::win::grants`.
    ///
    /// `Ok(true)` means the entry is in place, whether or not this call wrote it. `Ok(false)` means
    /// there is no entry: the install list under `data_dir` does not record the group (the sandbox
    /// is not installed), the project has no `.git\objects` directory, or that directory is one
    /// never touched (a disk root, the profile or above it). Idempotent, needs no elevation for a
    /// directory the caller owns, and blocks: call it from `spawn_blocking` in async code. Safe
    /// beside an install or rescan, which share the install list lock.
    pub fn grant_project_objects(
        data_dir: &Path,
        project_root: &Path,
    ) -> Result<bool, InstallError> {
        grant_project_objects_with(&WindowsOs, data_dir, project_root)
    }

    pub(super) fn grant_project_objects_with(
        os: &dyn SandboxOs,
        data_dir: &Path,
        project_root: &Path,
    ) -> Result<bool, InstallError> {
        let list = InstallRegistry::load(data_dir).map_err(list_err)?;
        let objects = project_objects(project_root);
        if !installed(&list) || !objects.is_dir() {
            return Ok(false);
        }
        let spec = AceSpec::toolchain_grant(&group_sid(os)?);
        Ok(add_one(os, data_dir, &objects, &spec)? != Outcome::Skipped)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_ceiling_refuses_and_names_the_count() {
            assert!(check_ceiling(MAX_ENTRIES).is_ok());
            let refused = check_ceiling(MAX_ENTRIES + 1).unwrap_err();
            assert!(refused.contains(&(MAX_ENTRIES + 1).to_string()));
        }
    }
}
