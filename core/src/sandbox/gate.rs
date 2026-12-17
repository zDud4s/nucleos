//! Gate processes through the sandbox door.
//!
//! The gate runner lives in `nucleos-base`, below this crate, so it cannot name the door; it takes
//! a launcher instead (`nucleos_base::gate::Launch`). This module is the launcher every caller in
//! the daemon passes: it derives a [`Profile`] from the run's mode and starts the child through
//! the door, held in [`GATE_LITTER`] so a killed daemon takes the gate's whole tree with it.
//!
//! Two modes, two scopes:
//! - [`RunMode::RunGate`] measures a run's own worktree, so that worktree is the unit folder and the
//!   profile may write it.
//! - [`RunMode::QueueGate`] still runs in the owner's integration worktree (the queue gate is not
//!   contained yet). The scope names that folder as the owner's checkout, so `profile_for` grants it
//!   to no one: the profile's `writable` never holds it. Nothing here says the queue gate is
//!   contained, and with no backend nothing is enforced either way.
//!
//! This only builds a scope. It creates no folder and reads no environment.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use tokio::process::Command;

use super::{Profile, RunMode, RunScope, launch_into, profile_for};
use crate::gate::{ArgvOutcome, GateOutcome, Launched};
use crate::process_tree::Litter;

/// Every gate child of this daemon, so the kernel kills them however the daemon dies.
///
/// The gate's own and not the CLI runners' `KEPT_ALIVE`: they adopt after the [`TreeKiller`] has
/// taken the child, which can nest that litter under one child's job and make it refuse the rest.
///
/// [`TreeKiller`]: crate::process_tree::TreeKiller
static GATE_LITTER: LazyLock<Litter> = LazyLock::new(Litter::new);

/// The scope of a gate process that runs in `dir`.
fn gate_scope(mode: RunMode, dir: &Path) -> RunScope {
    RunScope {
        mode,
        unit_dir: dir.to_path_buf(),
        // The queue gate runs in a folder the owner works in; a run gate's folder is its own.
        main_checkout: (mode == RunMode::QueueGate).then(|| dir.to_path_buf()),
        main_repo_objects: None,
        tree_caches: Vec::new(),
        toolchain: Vec::new(),
        api_domains: Vec::new(),
        registry_domains: Vec::new(),
        run_env: BTreeMap::new(),
        inherit: BTreeMap::new(),
        proxy: None,
    }
}

/// What a gate of `mode` running in `dir` is granted.
pub fn gate_profile(mode: RunMode, dir: &Path) -> Profile {
    profile_for(&gate_scope(mode, dir))
}

/// Starts `command` through the door under `profile`, held in `litter`, in the shape the gate
/// runner expects.
fn start(command: Command, profile: &Profile, litter: &Litter) -> io::Result<Launched> {
    let contained = launch_into(command, profile, Some(litter))?;
    let super::Contained { killer, child } = contained;
    #[cfg(windows)]
    let child = match child {
        super::ContainedChild::Plain(child) => child,
        // A sandboxed child's pipes are not tokio's own; the gate runner is wired in the arming step.
        super::ContainedChild::Win(_) => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the gate runner cannot drive a sandboxed Windows child yet",
            ));
        }
    };
    Ok(Launched { killer, child })
}

/// [`run_argv`] with a watcher that sees the output and may kill the tree early.
pub async fn run_argv_watched(
    mode: RunMode,
    argv: &[String],
    cwd: &Path,
    env: &[(String, String)],
    timeout: Duration,
    watch: std::sync::Arc<dyn crate::gate::Watch>,
) -> ArgvOutcome {
    let profile = gate_profile(mode, cwd);
    let launch = move |command: Command| start(command, &profile, &GATE_LITTER);
    crate::gate::run_argv_watched(&launch, argv, cwd, env, timeout, Some(watch)).await
}

/// [`crate::gate::run_argv`] with the process started through the door under the profile of `mode`.
pub async fn run_argv(
    mode: RunMode,
    argv: &[String],
    cwd: &Path,
    env: &[(String, String)],
    timeout: Duration,
) -> ArgvOutcome {
    let profile = gate_profile(mode, cwd);
    let launch = move |command: Command| start(command, &profile, &GATE_LITTER);
    crate::gate::run_argv(&launch, argv, cwd, env, timeout).await
}

/// [`crate::gate::run_gate`] with the process started through the door under the profile of `mode`.
pub async fn run_gate(
    mode: RunMode,
    worktree: &Path,
    project_root: &Path,
    command: &str,
    timeout: Duration,
) -> GateOutcome {
    let profile = gate_profile(mode, worktree);
    let launch = move |command: Command| start(command, &profile, &GATE_LITTER);
    crate::gate::run_gate(&launch, worktree, project_root, command, timeout).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::Egress;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    /// A daemon killed outright runs no destructor, so only the litter's closing handle is left to
    /// end a gate. Two children alive at once, because a litter that took each one after its
    /// `TreeKiller` would hold the first and silently refuse the second.
    #[cfg(windows)]
    #[tokio::test]
    async fn every_gate_child_dies_with_the_litter_that_holds_it() {
        let worktree = tempfile::tempdir().expect("create temporary worktree");
        let profile = gate_profile(RunMode::RunGate, worktree.path());
        let litter = Litter::new();
        let sleeper = || {
            let mut command = Command::new("sleep");
            command
                .arg("30")
                .current_dir(worktree.path())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            start(command, &profile, &litter).expect("`sleep` must be on PATH")
        };
        // The killers stay armed and alive to the end, so only the litter can explain a death.
        let mut first = sleeper();
        let mut second = sleeper();
        for gate in [&mut first, &mut second] {
            assert!(
                gate.child.try_wait().expect("try_wait").is_none(),
                "both children must be alive when the litter is dropped"
            );
        }

        drop(litter);

        for (name, gate) in [("first", &mut first), ("second", &mut second)] {
            tokio::time::timeout(Duration::from_secs(10), gate.child.wait())
                .await
                .unwrap_or_else(|_| panic!("the {name} gate child outlived the litter"))
                .expect("waiting on the child must succeed");
        }
    }

    #[tokio::test]
    async fn a_run_gate_starts_through_the_door_with_the_rungate_profile() {
        let worktree = tempfile::tempdir().expect("create temporary worktree");

        let profile = gate_profile(RunMode::RunGate, worktree.path());
        assert_eq!(profile.writable, vec![worktree.path().to_path_buf()]);
        assert_eq!(
            profile.egress,
            Egress::Closed,
            "no domains were put in the scope"
        );
        assert!(
            !profile.env.contains_key("NUCLEOS_DAEMON_TOKEN"),
            "the control token is never granted"
        );

        let outcome = run_argv(
            RunMode::RunGate,
            &argv(&["git", "--version"]),
            worktree.path(),
            &[],
            Duration::from_secs(30),
        )
        .await;
        assert_eq!(outcome.exit_code, Some(0), "tail was: {}", outcome.tail);
        assert!(outcome.error.is_none());

        let verdict = run_gate(
            RunMode::RunGate,
            worktree.path(),
            worktree.path(),
            r#"sh -c "exit 3""#,
            Duration::from_secs(30),
        )
        .await;
        assert!(
            matches!(verdict, GateOutcome::Failed { exit_code: 3, .. }),
            "got {verdict:?}"
        );
    }

    #[tokio::test]
    async fn the_queue_gate_uses_the_queuegate_profile_and_never_the_integration_worktree_as_writable()
     {
        let integration = tempfile::tempdir().expect("create temporary integration worktree");

        let profile = gate_profile(RunMode::QueueGate, integration.path());
        assert!(
            !profile
                .writable
                .iter()
                .any(|path| path.starts_with(integration.path())),
            "the integration worktree must not be writable: {:?}",
            profile.writable
        );
        assert!(
            !profile
                .readable
                .iter()
                .any(|path| path.starts_with(integration.path())),
            "nor readable through the profile: {:?}",
            profile.readable
        );

        // It still runs there: the queue gate is not contained, only profiled.
        let outcome = run_argv(
            RunMode::QueueGate,
            &argv(&["git", "--version"]),
            integration.path(),
            &[],
            Duration::from_secs(30),
        )
        .await;
        assert_eq!(outcome.exit_code, Some(0), "tail was: {}", outcome.tail);
    }
}
