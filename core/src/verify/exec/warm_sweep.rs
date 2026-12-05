//! Warm-state sweep: the disk caps it enforces and the single-flight mark of a running sweep.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::{DEFAULT_PROJECT_DISK_CAP_GB, Executor, GIB};
use crate::config::VerifyConfig;
use crate::warm;

/// The caps the sweep enforces: the machine's, and each project's from its stored rules (the
/// settings snapshot). The projects are enumerated under `warm_home`; `_machine_root` is kept in the
/// signature but unused, since the caps are not files.
pub(super) fn sweep_caps(
    warm_home: &Path,
    _machine_root: &Path,
    config: &VerifyConfig,
) -> warm::Caps {
    let mut project_bytes = HashMap::new();
    if let Ok(entries) = std::fs::read_dir(warm_home.join("warm")) {
        for entry in entries.flatten() {
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let Some(project) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let cap = crate::project::rules::autopilot(&project)
                .ok()
                .and_then(|rules| rules.verify_disk_cap_gb)
                .unwrap_or(DEFAULT_PROJECT_DISK_CAP_GB);
            project_bytes.insert(project, cap.saturating_mul(GIB));
        }
    }
    warm::Caps {
        machine_bytes: config.disk_cap_gb.saturating_mul(GIB),
        project_bytes,
        default_project_bytes: DEFAULT_PROJECT_DISK_CAP_GB.saturating_mul(GIB),
    }
}

/// Marks a sweep as running; clears the mark when dropped, a panic included.
pub(super) struct Sweeping(Arc<Executor>);

impl Sweeping {
    /// `None` while another sweep is still running.
    pub(super) fn start(executor: &Arc<Executor>) -> Option<Self> {
        executor
            .sweeping
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(Arc::clone(executor)))
    }
}

impl Drop for Sweeping {
    fn drop(&mut self) {
        self.0.sweeping.store(false, Ordering::Release);
    }
}

/// Every warm home to sweep: the executor's own and the machine root (`~/.nucleos`, what
/// `warm::home` gives with `NUCLEOS_WARM_HOME` unset). A daemon started without the variable, or
/// an older one, leaves dirs there that a sweep of the moved home alone would never see. Each home
/// is its own pool; a path listed twice (compared canonically) is swept once.
pub(super) fn sweep_homes(warm_home: &Path, machine_root: &Path) -> Vec<PathBuf> {
    let mut homes: Vec<PathBuf> = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    for home in [warm_home, machine_root] {
        let key = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
        if !seen.contains(&key) {
            seen.push(key);
            homes.push(home.to_path_buf());
        }
    }
    homes
}

/// Sweeps every home in `homes` with the same caps; in-use protection comes from the executor.
pub(super) fn sweep_all(
    executor: &Executor,
    homes: &[PathBuf],
    machine_root: &Path,
    config: &VerifyConfig,
) -> Vec<PathBuf> {
    sweep_all_counted(executor, homes, machine_root, config).0
}

/// [`sweep_all`], also summing what each home's sweep skipped.
pub(super) fn sweep_all_counted(
    executor: &Executor,
    homes: &[PathBuf],
    machine_root: &Path,
    config: &VerifyConfig,
) -> (Vec<PathBuf>, warm::Skipped) {
    let mut removed = Vec::new();
    let mut skipped = warm::Skipped::default();
    for home in homes {
        let caps = sweep_caps(home, machine_root, config);
        let (gone, skips) = warm::sweep_counted(
            home,
            &caps,
            &|dir| executor.try_reserve_removal(dir),
            &|dir| executor.release_removal(dir),
        );
        removed.extend(gone);
        skipped.in_use += skips.in_use;
        skipped.fresh += skips.fresh;
    }
    (removed, skipped)
}

/// One warm-state sweep, off the async threads. `_running` is released when it ends.
pub(super) async fn sweep_once(executor: Arc<Executor>, _running: Sweeping) {
    let (Some(home), Some(machine_root)) =
        (executor.warm_home.clone(), executor.machine_root.clone())
    else {
        return;
    };
    let config = executor.config.clone();
    let guard = Arc::clone(&executor);
    let result = tokio::task::spawn_blocking(move || {
        let homes = sweep_homes(&home, &machine_root);
        sweep_all_counted(&guard, &homes, &machine_root, &config)
    })
    .await;
    match result {
        Ok((removed, skipped))
            if !removed.is_empty() || skipped.in_use > 0 || skipped.fresh > 0 =>
        {
            tracing::info!(
                count = removed.len(),
                skipped_in_use = skipped.in_use,
                skipped_fresh = skipped.fresh,
                "verify executor: warm sweep removed dirs"
            );
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "verify executor: warm sweep panicked"),
    }
}
