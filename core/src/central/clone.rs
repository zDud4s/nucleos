//! First-time clone of a project this machine has never had: where it goes, and the clone itself.
//!
//! The folder is only ever chosen on this machine: a path the owner picked, else the machine setting
//! `central.clone_parent_dir`, else `<home>/NucleOS/Projects`. Nothing the central says names a
//! folder (the registry carries a slug and a remote, never a path), and a slug that could climb out
//! of the parent is refused. The clone runs through the git spawner every other git call uses
//! (deadline-bounded, no prompt), from a credential-free URL, and the project is then registered
//! through the same onboarding the new-project wizard uses.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use sqlx::SqlitePool;

use super::registry::normalize_remote;
use super::take::TakeError;
use crate::config::CentralConfig;
use crate::execution::git_exec::{OPERATION_TIMEOUT, run_git};
use crate::governance::autopilot::{self, Mode};
use crate::settings::Scope;

/// What the owner chose for the clone: a folder picked on this node, never one from the central.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct CloneRequest {
    #[serde(default)]
    pub parent_dir: Option<PathBuf>,
}

/// `<home>/NucleOS/Projects`, or `None` without a home folder.
pub fn default_clone_parent_from(home: Option<&Path>) -> Option<PathBuf> {
    home.map(|home| home.join("NucleOS").join("Projects"))
}

/// [`default_clone_parent_from`] for this machine's home folder.
pub fn default_clone_parent() -> Option<PathBuf> {
    default_clone_parent_from(crate::commands::home().as_deref())
}

/// The folder a first-time clone goes into, from its three sources: `chosen` (the owner's pick),
/// else `setting` (`central.clone_parent_dir`) when it is not empty, else `<home>/NucleOS/Projects`.
/// No source: `NoParentDir`. A relative path is refused (`CloneFailed`): a clone must not land
/// wherever the daemon happens to be running.
pub fn resolve_parent(
    chosen: Option<&Path>,
    setting: &str,
    home: Option<&Path>,
) -> Result<PathBuf, TakeError> {
    let setting = setting.trim();
    let parent = match chosen.filter(|path| !path.as_os_str().is_empty()) {
        Some(path) => path.to_path_buf(),
        None if !setting.is_empty() => PathBuf::from(setting),
        None => default_clone_parent_from(home).ok_or(TakeError::NoParentDir)?,
    };
    if !parent.is_absolute() {
        return Err(TakeError::CloneFailed(format!(
            "the clone folder `{}` is not an absolute path",
            parent.display()
        )));
    }
    Ok(parent)
}

/// [`resolve_parent`] with this machine's setting and home folder.
pub async fn clone_parent_dir(
    _pool: &SqlitePool,
    chosen: Option<&Path>,
) -> Result<PathBuf, TakeError> {
    let setting = crate::settings::get::<CentralConfig>(&Scope::Machine);
    resolve_parent(
        chosen,
        &setting.clone_parent_dir,
        crate::commands::home().as_deref(),
    )
}

/// `<parent>/<slug>` when it is absent or an empty folder. The slug must name one folder.
pub fn target_dir(parent: &Path, slug: &str) -> Result<PathBuf, TakeError> {
    if !crate::project::state::valid_id(slug) {
        return Err(TakeError::CloneFailed(format!(
            "`{slug}` cannot name a project folder"
        )));
    }
    let target = parent.join(slug);
    if target.exists() {
        let empty = target.is_dir()
            && std::fs::read_dir(&target)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false);
        if !empty {
            return Err(TakeError::TargetNotEmpty);
        }
    }
    Ok(target)
}

/// A remote git could read as an option or as a command transport.
fn refuse_remote(remote: &str) -> Result<(), TakeError> {
    if remote.trim().is_empty() || remote.starts_with('-') || remote.contains("::") {
        return Err(TakeError::CloneFailed(
            "the project's remote cannot be cloned".into(),
        ));
    }
    Ok(())
}

/// The last line git said, trimmed, for the refusal text.
fn tail_of(output: &str) -> String {
    let line = output
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("git clone failed");
    line.trim().chars().take(300).collect()
}

/// Clones `remote` into `<parent_dir>/<slug>` and registers it as project `slug` on this machine
/// (the machine's own state root).
pub async fn clone_project(
    pool: &SqlitePool,
    remote: &str,
    slug: &str,
    parent_dir: &Path,
) -> Result<PathBuf, TakeError> {
    let Some(machine_root) = crate::machine_config::root() else {
        return Err(TakeError::CloneFailed(
            "this machine has no home folder to keep project state in".into(),
        ));
    };
    clone_project_in(pool, &machine_root, remote, slug, parent_dir).await
}

/// [`clone_project`] with the machine's state root named (a test passes a temporary one).
///
/// A failure removes the target folder when this call created it, and leaves no roster row.
pub async fn clone_project_in(
    pool: &SqlitePool,
    machine_root: &Path,
    remote: &str,
    slug: &str,
    parent_dir: &Path,
) -> Result<PathBuf, TakeError> {
    if !parent_dir.is_absolute() {
        return Err(TakeError::CloneFailed(format!(
            "the clone folder `{}` is not an absolute path",
            parent_dir.display()
        )));
    }
    refuse_remote(remote)?;
    let target = target_dir(parent_dir, slug)?;
    // Onboarding refuses while the stop is engaged; asked before anything is written.
    if autopilot::kill_switch_engaged(pool).await.unwrap_or(true) {
        return Err(TakeError::CloneFailed("the kill switch is engaged".into()));
    }
    let created = !target.exists();
    std::fs::create_dir_all(parent_dir)
        .map_err(|error| TakeError::CloneFailed(format!("could not create the folder: {error}")))?;
    let url = super::origin::strip_credentials(remote.trim());
    let cloned = clone_into(parent_dir, &url, slug).await;
    let registered = match cloned {
        Ok(()) => register(pool, machine_root, slug, &target).await,
        Err(error) => Err(error),
    };
    if let Err(error) = registered {
        if created {
            let _ = std::fs::remove_dir_all(&target);
        }
        return Err(error);
    }
    Ok(target)
}

async fn clone_into(parent_dir: &Path, url: &str, slug: &str) -> Result<(), TakeError> {
    let raw = [
        "-c",
        "protocol.ext.allow=never",
        "-c",
        "protocol.fd.allow=never",
        "clone",
        "--",
        url,
        slug,
    ];
    let args: Vec<&OsStr> = raw.iter().map(OsStr::new).collect();
    let result = run_git(parent_dir, &args, OPERATION_TIMEOUT)
        .await
        .map_err(TakeError::CloneFailed)?;
    if result.succeeded() {
        Ok(())
    } else {
        Err(TakeError::CloneFailed(tail_of(&result.output_tail)))
    }
}

/// Onboards the folder (state dir, classifier hook, marker) and puts it on the roster in `shadow`,
/// as the new-project wizard does.
async fn register(
    pool: &SqlitePool,
    machine_root: &Path,
    slug: &str,
    target: &Path,
) -> Result<(), TakeError> {
    let now = chrono::Utc::now().to_rfc3339();
    crate::onboarding::onboard(pool, machine_root, slug, target, None, &now)
        .await
        .map_err(|error| TakeError::CloneFailed(format!("onboarding failed: {error}")))?;
    autopilot::set_project_mode(pool, Some(machine_root), slug, Mode::Shadow, Some(target))
        .await
        .map_err(|error| TakeError::CloneFailed(format!("registering failed: {error}")))
}

/// Whether the registry's remote and this folder's own origin name one repository.
pub fn same_remote(a: &str, b: &str) -> bool {
    normalize_remote(a) == normalize_remote(b)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::settings::{Settings, Snapshot, testing};

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// A bare repository with one commit, as a path string usable as a remote.
    pub(crate) fn bare_remote(root: &Path) -> String {
        let work = root.join("seed");
        std::fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q"]);
        std::fs::write(work.join("README.md"), "hello\n").unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-q", "-m", "init"]);
        let bare = root.join("remote");
        git(root, &["clone", "-q", "--bare", "seed", "remote"]);
        bare.to_string_lossy().replace('\\', "/")
    }

    fn with_setting(value: &str) -> testing::Scoped {
        testing::scope(Settings::from_snapshot(Snapshot::default().with_document(
            &Scope::Machine,
            CentralConfig {
                clone_parent_dir: value.into(),
            },
        )))
    }

    #[test]
    fn the_default_clone_parent_is_nucleos_projects_under_the_home() {
        let home = Path::new("/home/me");
        assert_eq!(
            default_clone_parent_from(Some(home)),
            Some(home.join("NucleOS").join("Projects"))
        );
        assert_eq!(default_clone_parent_from(None), None);
    }

    #[tokio::test]
    async fn the_machine_setting_overrides_the_default_and_an_empty_one_does_not() {
        let pool = crate::testdb::fresh_pool().await;
        let absolute = std::env::temp_dir().join("code");
        {
            let _setting = with_setting(&absolute.to_string_lossy());
            assert_eq!(clone_parent_dir(&pool, None).await.unwrap(), absolute);
        }
        let _setting = with_setting("");
        assert_eq!(
            clone_parent_dir(&pool, None).await.ok(),
            default_clone_parent()
        );
    }

    #[tokio::test]
    async fn an_explicit_folder_at_clone_time_beats_the_setting_and_the_default() {
        let pool = crate::testdb::fresh_pool().await;
        let setting = std::env::temp_dir().join("from-setting");
        let chosen = std::env::temp_dir().join("chosen");
        let _setting = with_setting(&setting.to_string_lossy());
        assert_eq!(
            clone_parent_dir(&pool, Some(&chosen)).await.unwrap(),
            chosen
        );
    }

    #[test]
    fn no_home_and_no_folder_fails_with_no_parent_dir_and_clones_nothing() {
        assert!(matches!(
            resolve_parent(None, "", None),
            Err(TakeError::NoParentDir)
        ));
        assert!(matches!(
            resolve_parent(None, "  ", None),
            Err(TakeError::NoParentDir)
        ));
        let home = std::env::temp_dir();
        assert_eq!(
            resolve_parent(None, "", Some(&home)).unwrap(),
            home.join("NucleOS").join("Projects")
        );
    }

    #[tokio::test]
    async fn a_relative_clone_parent_is_refused() {
        let pool = crate::testdb::fresh_pool().await;
        let _setting = with_setting("");
        assert!(matches!(
            clone_parent_dir(&pool, Some(Path::new("code/here"))).await,
            Err(TakeError::CloneFailed(_))
        ));
        let _setting = with_setting("relative/dir");
        assert!(matches!(
            clone_parent_dir(&pool, None).await,
            Err(TakeError::CloneFailed(_))
        ));
    }

    #[tokio::test]
    async fn clone_refuses_a_non_empty_target_and_never_uses_a_path_from_the_central() {
        let pool = crate::testdb::fresh_pool().await;
        let temp = tempfile::tempdir().unwrap();
        let remote = bare_remote(temp.path());
        let parent = temp.path().join("projects");
        std::fs::create_dir_all(parent.join("app")).unwrap();
        std::fs::write(parent.join("app/keep.txt"), "mine").unwrap();
        let machine = temp.path().join("machine");
        let refused = clone_project_in(&pool, &machine, &remote, "app", &parent).await;
        assert!(matches!(refused, Err(TakeError::TargetNotEmpty)));
        assert_eq!(
            std::fs::read_to_string(parent.join("app/keep.txt")).unwrap(),
            "mine"
        );
        // A slug carrying a path cannot leave the parent.
        for slug in ["../escape", "a/b", ".."] {
            assert!(matches!(
                clone_project_in(&pool, &machine, &remote, slug, &parent).await,
                Err(TakeError::CloneFailed(_))
            ));
        }
        assert!(!temp.path().join("escape").exists());
    }

    #[tokio::test]
    async fn a_clone_from_a_local_bare_repo_registers_the_project_and_creates_the_state_dir() {
        let pool = crate::testdb::fresh_pool().await;
        let temp = tempfile::tempdir().unwrap();
        let remote = bare_remote(temp.path());
        let parent = temp.path().join("projects");
        let machine = temp.path().join("machine");
        let target = clone_project_in(&pool, &machine, &remote, "app", &parent)
            .await
            .unwrap();
        assert_eq!(target, parent.join("app"));
        assert!(target.join("README.md").is_file());
        let root: Option<String> =
            sqlx::query_scalar("SELECT project_root FROM autopilot_state WHERE project_id = 'app'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(root.is_some_and(|root| root.replace('\\', "/").ends_with("projects/app")));
        assert!(machine.join("projects").join("app").is_dir());
        assert!(crate::onboarding::is_onboarded(Some(&machine), "app"));
    }

    #[tokio::test]
    async fn a_failed_clone_removes_the_folder_it_made_and_registers_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("projects");
        let missing = temp
            .path()
            .join("no-such.git")
            .to_string_lossy()
            .replace('\\', "/");
        let machine = temp.path().join("machine");
        let failed = clone_project_in(&pool, &machine, &missing, "app", &parent).await;
        assert!(matches!(failed, Err(TakeError::CloneFailed(_))));
        assert!(!parent.join("app").exists());
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM autopilot_state")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[tokio::test]
    async fn a_remote_that_names_a_command_transport_is_refused() {
        let pool = crate::testdb::fresh_pool().await;
        let temp = tempfile::tempdir().unwrap();
        for remote in ["ext::sh -c touch% /tmp/x", "--upload-pack=evil"] {
            assert!(matches!(
                clone_project_in(&pool, temp.path(), remote, "app", temp.path()).await,
                Err(TakeError::CloneFailed(_))
            ));
        }
    }
}
