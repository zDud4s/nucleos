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

    use super::acl::{self, AceSpec, GroupSid};
    use super::install::{GROUP, InstallError, OsError, SandboxOs, WindowsOs};
    use super::registry::{Change, InstallRegistry};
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

    /// Scans the system drive for what must be denied to the group with `sid`.
    pub fn discover(sid: &str) -> io::Result<Targets> {
        let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let profile = std::env::var_os("USERPROFILE")
            .ok_or_else(|| io::Error::other("USERPROFILE is not set"))?;
        let access = GroupAccess::for_sid(sid)?;
        Ok(scan::discover_targets(
            &[PathBuf::from(format!(r"{drive}\"))],
            Path::new(&profile),
            &mut |path: &Path| access.inspect(path),
        ))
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

    /// Adds one entry, listing it first. `Ok(true)` when a new entry was written. A missing path,
    /// a forbidden one and an entry that is already there are left alone and not listed again.
    fn add_one(
        os: &dyn SandboxOs,
        list: &mut InstallRegistry,
        data_dir: &Path,
        path: &Path,
        spec: &AceSpec,
    ) -> Result<bool, InstallError> {
        let step = format!("add an entry on {}", path.display());
        let record = match acl::record_for(path, spec) {
            Ok(record) => record,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(other(&step, e)),
        };
        if forbidden(&record.path) || os.has_ace(&record).map_err(os_err(step.clone()))? {
            return Ok(false);
        }
        let change = Change::Ace { record };
        if !list.entries.contains(&change) {
            list.append_and_save(data_dir, change.clone())
                .map_err(|e| InstallError::List(e.to_string()))?;
        }
        // A failed write keeps its list entry: removing an entry that is not there is not an error.
        os.add_ace(path, spec).map_err(os_err(step))?;
        Ok(true)
    }

    /// Adds every entry of `plan` that is not there yet. One path that fails does not stop the
    /// others; a list that cannot be written does.
    pub fn add_aces(
        os: &dyn SandboxOs,
        data_dir: &Path,
        plan: &Plan,
    ) -> Result<Report, InstallError> {
        let mut list =
            InstallRegistry::load(data_dir).map_err(|e| InstallError::List(e.to_string()))?;
        if !installed(&list) {
            return Err(InstallError::List("the sandbox is not installed".into()));
        }
        let sid = group_sid(os)?;
        let grant = AceSpec::toolchain_grant(&sid);
        let read = AceSpec::read_denial(&sid);
        let write = AceSpec::write_denial(&sid);
        let targets = &plan.targets;
        let wanted = plan
            .toolchain
            .iter()
            .chain(&plan.projects)
            .map(|p| (p, &grant))
            .chain(
                targets
                    .secret_files
                    .iter()
                    .chain(&targets.secret_dirs)
                    .map(|p| (p, &read)),
            )
            .chain(targets.write_open.iter().map(|p| (p, &write)));

        let mut report = Report::default();
        for (path, spec) in wanted {
            match add_one(os, &mut list, data_dir, path, spec) {
                Ok(true) => report.added.push(path.clone()),
                Ok(false) => {}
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
    /// Does nothing and returns `Ok(false)` when the install list under `data_dir` does not record
    /// the group (the sandbox is not installed) or the project has no `.git\objects` directory.
    /// `Ok(true)` means the entry is in place, whether or not this call wrote it. Idempotent, needs
    /// no elevation for a directory the caller owns, and blocks: call it from `spawn_blocking` in
    /// async code. The install list has no lock, so do not run it concurrently with an install,
    /// rescan or uninstall.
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
        let mut list =
            InstallRegistry::load(data_dir).map_err(|e| InstallError::List(e.to_string()))?;
        let objects = project_objects(project_root);
        if !installed(&list) || !objects.is_dir() {
            return Ok(false);
        }
        let spec = AceSpec::toolchain_grant(&group_sid(os)?);
        add_one(os, &mut list, data_dir, &objects, &spec)?;
        Ok(true)
    }
}
