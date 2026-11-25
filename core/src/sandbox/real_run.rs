//! The end of a real-mode run (sandbox plan D11, Phase 2d).
//!
//! A real run works in a repository of its own (see `repo::create_unit_repo`), never in the
//! owner's checkout. When it ends its commits are imported at once into `nucleos/run-N` of the
//! owner repo (`bundle::import_run`). That creates a branch ref and nothing else: the owner's
//! checkout, index and `HEAD` are not written. Only the explicit switch, an act of the owner,
//! checks the branch out, and git itself refuses if that would overwrite local changes.

use std::io;
use std::path::Path;

use super::bundle::{BundleError, Import, import_run};

/// What a finished real run left in the owner repo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealRunOutcome {
    /// The branch the work was imported to (`nucleos/run-N`).
    pub branch: String,
    /// The imported tip.
    pub tip: String,
    /// Whether the checkout was switched to the branch.
    pub switched: bool,
}

/// The branch a run's work is imported to.
pub fn branch_name(run_n: u64) -> String {
    format!("nucleos/run-{run_n}")
}

/// Imports the run's commits to its branch and, only when `switch` is set, checks that branch out
/// in the owner's checkout. Without the switch the checkout is not written.
pub async fn finish_real_run(
    req: &Import<'_>,
    switch: bool,
) -> Result<RealRunOutcome, BundleError> {
    let tip = import_run(req).await?;
    let branch = branch_name(req.run_n);
    if switch {
        switch_checkout(req.owner_repo, &branch).await?;
    }
    Ok(RealRunOutcome {
        branch,
        tip,
        switched: switch,
    })
}

async fn switch_checkout(owner: &Path, branch: &str) -> io::Result<()> {
    let mut command = crate::execution::worktree::git();
    command.arg("-C").arg(owner);
    for setting in [
        "core.hooksPath=",
        "filter.lfs.smudge=",
        "filter.lfs.clean=",
        "filter.lfs.process=",
        "filter.lfs.required=false",
    ] {
        command.arg("-c").arg(setting);
    }
    // No `--force`: a checkout that would overwrite the owner's edits stops here.
    let output = command
        .args(["checkout", "--quiet", branch])
        .output()
        .await?;
    if output.status.success() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "git checkout {branch} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}
