//! Red gate steps a conflict resolution inherits from its parents.
//!
//! A resolution is a merge of two branches. When a step is already red on one of them (a clippy lint
//! in code the resolution never touched, a repo invariant that only trips on the sum of both parents)
//! the resolution's gate is red through no fault of the agent, and three such refusals used to hand
//! every conflict to the owner. So a failed gate on a resolution is excused when the steps it failed
//! are a subset of the steps its parents fail. A step red on neither parent still refuses.
//!
//! Each parent's failing steps come from a stored `verify_runs` row for that sha when there is one,
//! otherwise from running the gate on a throwaway checkout of it (which records its own row, so the
//! next look reuses it). Anything this cannot measure keeps the original verdict: fail toward refusing.
//!
//! Limit: `scripts/gates.sh` stops at the first red step unless `NUCLEOS_GATE_KEEP_GOING=1`, so a
//! step it never reached is invisible on both sides; only the steps that actually ran are compared.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::gate_retry::{GateRequest, GateRunner};
use crate::gate::GateOutcome;

/// Steps that say a tool is missing from the worktree, not that the code is broken: never counted.
const SKIPPED_STEPS: &[&str] = &["shell: deps not installed"];

/// The labels of the steps a `gates.sh` output reports under `gates FAILED:` (two-space indent;
/// the evidence lines under each label are indented deeper), without the skipped ones.
/// `None` when the output has no such block, so the steps cannot be known.
pub(super) fn failing_steps(output: &str) -> Option<BTreeSet<String>> {
    let (_, block) = output.rsplit_once("gates FAILED:")?;
    Some(
        block
            .lines()
            .filter(|line| line.starts_with("  ") && !line.starts_with("   "))
            .map(str::trim)
            .filter(|label| !label.is_empty() && !SKIPPED_STEPS.contains(label))
            .map(str::to_owned)
            .collect(),
    )
}

/// `runner(request)`, with a red verdict turned green when every step it failed is red on a parent.
pub(super) async fn judged(runner: GateRunner, request: GateRequest) -> GateOutcome {
    let outcome = runner(request.clone()).await;
    let GateOutcome::Failed { output, .. } = &outcome else {
        return outcome;
    };
    let Some(own) = failing_steps(output) else {
        return outcome;
    };
    if own.is_empty() {
        // Only skipped steps were red.
        return GateOutcome::Passed;
    }
    let Some(inherited) = parents_failing_steps(&runner, &request).await else {
        return outcome;
    };
    if own.is_subset(&inherited) {
        tracing::info!(run_id = request.run_id, steps = ?own,
            "resolver: the resolution's red gate steps are all inherited from its parents");
        GateOutcome::Passed
    } else {
        outcome
    }
}

/// The union of the failing steps of the resolution's parents; `None` when any could not be measured.
async fn parents_failing_steps(
    runner: &GateRunner,
    request: &GateRequest,
) -> Option<BTreeSet<String>> {
    let parents = parent_shas(&request.worktree).await?;
    if parents.is_empty() {
        return None;
    }
    let mut union = BTreeSet::new();
    for sha in parents {
        union.extend(parent_steps(runner, request, &sha).await?);
    }
    Some(union)
}

async fn parent_steps(
    runner: &GateRunner,
    request: &GateRequest,
    sha: &str,
) -> Option<BTreeSet<String>> {
    if let Some(stored) = stored_steps(request, sha).await {
        return Some(stored);
    }
    let checkout = checkout_detached(&request.worktree, sha).await?;
    let outcome = runner(GateRequest {
        worktree: checkout.clone(),
        ..request.clone()
    })
    .await;
    remove_checkout(&request.worktree, &checkout).await;
    match outcome {
        GateOutcome::Passed => Some(BTreeSet::new()),
        GateOutcome::Failed { output, .. } => failing_steps(&output),
        GateOutcome::Errored { .. } => None,
    }
}

/// What a recorded full gate said about `sha`: `Some` for a green or red row, `None` for none or an
/// unreadable one.
async fn stored_steps(request: &GateRequest, sha: &str) -> Option<BTreeSet<String>> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT status, output_tail FROM verify_runs
          WHERE project_id = ? AND sha = ? AND scope = ? AND requested_by = ?
            AND status IN (?, ?)
          ORDER BY id DESC LIMIT 1",
    )
    .bind(&request.project_id)
    .bind(sha)
    .bind(crate::verify::runs::SCOPE_FULL)
    .bind(crate::verify::runs::REQUESTED_BY_GATE)
    .bind(crate::verify::runs::STATUS_PASSED)
    .bind(crate::verify::runs::STATUS_FAILED)
    .fetch_optional(&request.pool)
    .await
    .ok()?;
    let (status, tail) = row?;
    if status == crate::verify::runs::STATUS_PASSED {
        return Some(BTreeSet::new());
    }
    failing_steps(&tail?)
}

fn git_in(dir: &Path) -> tokio::process::Command {
    let mut command = crate::execution::worktree::git();
    command
        .arg("-C")
        .arg(dir)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        command.env_remove(var);
    }
    command
}

/// The parents of the worktree's HEAD.
async fn parent_shas(worktree: &Path) -> Option<Vec<String>> {
    let output = git_in(worktree)
        .args(["rev-parse", "HEAD^@"])
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty())
            .collect(),
    )
}

async fn checkout_detached(worktree: &Path, sha: &str) -> Option<PathBuf> {
    let dir = std::env::temp_dir().join(format!(
        "nucleos-parent-gate-{}-{}",
        std::process::id(),
        &sha[..sha.len().min(12)]
    ));
    let _ = git_in(worktree)
        .args(["worktree", "remove", "--force"])
        .arg(&dir)
        .output()
        .await;
    let output = git_in(worktree)
        .args(["worktree", "add", "--detach", "-q"])
        .arg(&dir)
        .arg(sha)
        .output()
        .await
        .ok()?;
    output.status.success().then_some(dir)
}

async fn remove_checkout(worktree: &Path, checkout: &Path) {
    let _ = git_in(worktree)
        .args(["worktree", "remove", "--force"])
        .arg(checkout)
        .output()
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failing_steps_reads_the_labels_and_drops_skipped_ones() {
        let output = "noise\ngates FAILED:\n  core: clippy\n      error: lint\n  shell: deps not installed\n  invariants\n      worktree.rs too long\n";
        let steps = failing_steps(output).unwrap();
        assert_eq!(
            steps.into_iter().collect::<Vec<_>>(),
            vec!["core: clippy".to_owned(), "invariants".to_owned()]
        );
        assert!(failing_steps("test x ... FAILED").is_none());
    }
}
