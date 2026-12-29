//! Red gate steps a conflict resolution inherits from its parents.
//!
//! A resolution is a merge of two branches. When a step is already red on one of them (a clippy lint
//! in code the resolution never touched, a repo invariant that only trips on the sum of both parents)
//! the resolution's gate is red through no fault of the agent, and refusing it would hand
//! every such conflict to the owner. So a failed gate on a resolution is excused when the steps it failed
//! are a subset of the steps its parents fail, with the same evidence: the same `error[...]` codes at
//! the same file:line and the same failing test names. A step red on neither parent still refuses, and
//! so does an error located in a file the resolution itself changed.
//!
//! Each parent's failing steps come from a stored `verify_runs` row for that sha when there is one,
//! otherwise from running the gate on a throwaway checkout of it (which records its own row, so the
//! next look reuses it). Anything this cannot measure keeps the original verdict: fail toward refusing.
//!
//! Limit: `scripts/gates.sh` stops at the first red step unless `NUCLEOS_GATE_KEEP_GOING=1`, so a
//! step it never reached is invisible on both sides; only the steps that actually ran are compared.
//! A step whose tail holds no diagnostic or test name is compared by its label alone.

use std::collections::{BTreeMap, BTreeSet};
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

/// What one failing step says went wrong: comparable tokens, and the files it points at.
#[derive(Debug, Default, Clone)]
pub(super) struct Evidence {
    tokens: BTreeSet<String>,
    files: BTreeSet<String>,
}

/// Per failing step (skipped ones dropped), the evidence lines under its label: an `error[CODE]` or
/// `error: message` line followed by `--> file:line:col` becomes the token `CODE file:line`, and each
/// name on an `in <group>: a, b` line of the failed-test list becomes `test group::name`.
/// `None` when the output has no `gates FAILED:` block.
pub(super) fn failing_evidence(output: &str) -> Option<BTreeMap<String, Evidence>> {
    let (_, block) = output.rsplit_once("gates FAILED:")?;
    let mut steps: BTreeMap<String, Evidence> = BTreeMap::new();
    let mut current: Option<String> = None;
    let mut pending: Option<String> = None;
    for line in block.lines() {
        if line.starts_with("  ") && !line.starts_with("   ") {
            let label = line.trim();
            pending = None;
            current =
                (!label.is_empty() && !SKIPPED_STEPS.contains(&label)).then(|| label.to_owned());
            if let Some(label) = &current {
                steps.entry(label.clone()).or_default();
            }
            continue;
        }
        let Some(label) = &current else {
            continue;
        };
        if !line.starts_with("   ") {
            continue;
        }
        let evidence = steps.entry(label.clone()).or_default();
        let text = line.trim();
        if let Some(rest) = text.strip_prefix("--> ") {
            let mut parts = rest.trim().rsplitn(3, ':');
            let (_col, line_no, path) = (parts.next(), parts.next(), parts.next());
            if let (Some(line_no), Some(path)) = (line_no, path) {
                let path = path.replace('\\', "/");
                let code = pending.take().unwrap_or_default();
                evidence.tokens.insert(format!("{code} {path}:{line_no}"));
                evidence.files.insert(path);
            }
        } else if text.starts_with("error") {
            pending = Some(match text.split_once("]:") {
                Some((head, _)) if head.starts_with("error[") => format!("{head}]"),
                _ => text.to_owned(),
            });
        } else if let Some(rest) = text.strip_prefix("in ")
            && let Some((group, names)) = rest.split_once(": ")
        {
            for name in names.split(", ") {
                evidence.tokens.insert(format!("test {group}::{name}"));
            }
            if group.contains('/') {
                evidence.files.insert(group.replace('\\', "/"));
            }
        } else if text.starts_with("... and ") {
            // Names the gate had no room for: they cannot be matched, only their existence.
            evidence.tokens.insert("unnamed failed tests".to_owned());
        }
    }
    Some(steps)
}

/// True when `own` may be excused by `inherited`: every own step is red on a parent with every own
/// token seen there, and no file an own step points at was changed by the resolution itself.
fn excused_by(
    own: &BTreeMap<String, Evidence>,
    inherited: &BTreeMap<String, Evidence>,
    changed: &BTreeSet<String>,
) -> bool {
    own.iter().all(|(label, mine)| {
        inherited
            .get(label)
            .is_some_and(|theirs| mine.tokens.is_subset(&theirs.tokens))
            && !mine.files.iter().any(|file| touches(changed, file))
    })
}

/// Whether `file` (as a gate printed it, possibly relative to a crate) is one of the changed paths.
fn touches(changed: &BTreeSet<String>, file: &str) -> bool {
    let file = file.trim_start_matches("./");
    changed.iter().any(|path| {
        path == file || path.ends_with(&format!("/{file}")) || file.ends_with(&format!("/{path}"))
    })
}

/// `runner(request)`, with a red verdict turned green when every step it failed is red on a parent,
/// plus whether a red verdict was turned green (`true`): by the parents' evidence, or because
/// only skipped steps were red. A refused or originally green outcome comes back `false`.
pub(super) async fn judged_excused(
    runner: GateRunner,
    request: GateRequest,
) -> (GateOutcome, bool) {
    let outcome = runner(request.clone()).await;
    let GateOutcome::Failed { output, .. } = &outcome else {
        return (outcome, false);
    };
    let Some(own) = failing_evidence(output) else {
        return (outcome, false);
    };
    if own.is_empty() {
        // Only skipped steps were red.
        return (GateOutcome::Passed, true);
    }
    let Some(parents) = parent_shas(&request.worktree)
        .await
        .filter(|parents| !parents.is_empty())
    else {
        return (outcome, false);
    };
    let Some(inherited) = parents_evidence(&runner, &request, &parents).await else {
        return (outcome, false);
    };
    let Some(changed) = own_changed_files(&request.worktree, &parents).await else {
        return (outcome, false);
    };
    if excused_by(&own, &inherited, &changed) {
        tracing::info!(run_id = request.run_id, steps = ?own.keys().collect::<Vec<_>>(),
            "resolver: the resolution's red gate steps are all inherited from its parents");
        (GateOutcome::Passed, true)
    } else {
        (outcome, false)
    }
}

/// The union of the evidence of the resolution's parents; `None` when any could not be measured.
async fn parents_evidence(
    runner: &GateRunner,
    request: &GateRequest,
    parents: &[String],
) -> Option<BTreeMap<String, Evidence>> {
    let mut union: BTreeMap<String, Evidence> = BTreeMap::new();
    for sha in parents {
        for (label, evidence) in parent_steps(runner, request, sha).await? {
            let slot = union.entry(label).or_default();
            slot.tokens.extend(evidence.tokens);
            slot.files.extend(evidence.files);
        }
    }
    Some(union)
}

/// The files the run itself changed: those that differ from every parent (its diff against the merge
/// base with each), plus untracked ones. `None` when git cannot say.
async fn own_changed_files(worktree: &Path, parents: &[String]) -> Option<BTreeSet<String>> {
    let mut changed: Option<BTreeSet<String>> = None;
    for sha in parents {
        let listed = git_lines(worktree, &["diff", "--name-only", sha]).await?;
        changed = Some(match changed {
            None => listed,
            Some(so_far) => so_far.intersection(&listed).cloned().collect(),
        });
    }
    let mut changed = changed?;
    changed.extend(git_lines(worktree, &["ls-files", "--others", "--exclude-standard"]).await?);
    Some(changed)
}

async fn git_lines(worktree: &Path, args: &[&str]) -> Option<BTreeSet<String>> {
    let output = git_in(worktree).args(args).output().await.ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| line.trim().replace('\\', "/"))
            .filter(|line| !line.is_empty())
            .collect(),
    )
}

async fn parent_steps(
    runner: &GateRunner,
    request: &GateRequest,
    sha: &str,
) -> Option<BTreeMap<String, Evidence>> {
    if let Some(stored) = stored_steps(request, sha).await {
        return Some(stored);
    }
    let checkout = checkout_detached(&request.worktree, sha).await?;
    let outcome = runner(GateRequest {
        worktree: checkout.dir.clone(),
        ..request.clone()
    })
    .await;
    checkout.remove().await;
    match outcome {
        GateOutcome::Passed => Some(BTreeMap::new()),
        GateOutcome::Failed { output, .. } => failing_evidence(&output),
        GateOutcome::Errored { .. } => None,
    }
}

/// What a recorded full gate said about `sha`: `Some` for a green or red row, `None` for none or an
/// unreadable one.
async fn stored_steps(request: &GateRequest, sha: &str) -> Option<BTreeMap<String, Evidence>> {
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
        return Some(BTreeMap::new());
    }
    failing_evidence(&tail?)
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

/// The name every parent-gate checkout starts with; the owner's pid and the sha follow.
const CHECKOUT_PREFIX: &str = "nucleos-parent-gate-";

/// A throwaway checkout, removed when dropped: a cancelled gate run never reaches the line after
/// its await, so the removal cannot be written there.
struct Checkout {
    repo: PathBuf,
    dir: PathBuf,
    armed: bool,
}

impl Checkout {
    /// Removes the checkout without blocking the runtime. Still armed while it runs, so a
    /// cancellation in the middle of it is finished by the drop.
    async fn remove(mut self) {
        unlink_checkout_links(&self.dir);
        let _ = git_in(&self.repo)
            .args(["worktree", "remove", "--force"])
            .arg(&self.dir)
            .output()
            .await;
        self.armed = self.dir.exists();
    }
}

impl Drop for Checkout {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        unlink_checkout_links(&self.dir);
        // Twice forced: a `worktree add` cut short leaves its checkout locked.
        let removed = git_in(&self.repo)
            .args(["worktree", "remove", "--force", "--force"])
            .arg(&self.dir)
            .as_std_mut()
            .output();
        if !removed.is_ok_and(|output| output.status.success()) && self.dir.exists() {
            tracing::warn!(path = %self.dir.display(),
                "resolver: could not remove a parent-gate checkout; the next startup retries");
        }
    }
}

async fn checkout_detached(worktree: &Path, sha: &str) -> Option<Checkout> {
    let dir = std::env::temp_dir().join(format!(
        "{CHECKOUT_PREFIX}{}-{}",
        std::process::id(),
        &sha[..sha.len().min(12)]
    ));
    let _ = git_in(worktree)
        .args(["worktree", "remove", "--force"])
        .arg(&dir)
        .output()
        .await;
    // Armed before the add, which can itself be cancelled half way.
    let checkout = Checkout {
        repo: worktree.to_path_buf(),
        dir,
        armed: true,
    };
    let output = git_in(worktree)
        .args(["worktree", "add", "--detach", "-q"])
        .arg(&checkout.dir)
        .arg(sha)
        .output()
        .await
        .ok()?;
    output.status.success().then_some(checkout)
}

/// Unlinks the links inside a checkout, so removing it cannot reach through one.
fn unlink_checkout_links(dir: &Path) {
    if dir.is_dir()
        && let Err(error) = crate::execution::worktree::unlink_links(dir)
    {
        tracing::warn!(path = %dir.display(), %error,
            "resolver: could not unlink a checkout's links");
    }
}

/// The pid in a parent-gate checkout's directory name; `None` for any other directory.
fn owner_pid(dir: &Path) -> Option<u32> {
    let name = dir.file_name()?.to_str()?;
    let (pid, sha) = name.strip_prefix(CHECKOUT_PREFIX)?.split_once('-')?;
    if sha.is_empty() || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    pid.parse().ok()
}

/// Removes the parent-gate checkouts a previous daemon left registered in any known project,
/// returning how many went. Meant for startup.
pub async fn sweep_parent_gate_checkouts(pool: &sqlx::SqlitePool) -> sqlx::Result<usize> {
    let roots: Vec<String> = sqlx::query_scalar(
        "SELECT project_root FROM autopilot_state WHERE project_root IS NOT NULL
         UNION
         SELECT project_root FROM worktrees",
    )
    .fetch_all(pool)
    .await?;
    let mut removed = 0;
    for root in roots {
        removed += sweep_repository(Path::new(&root)).await;
    }
    Ok(removed)
}

/// One repository's share of the sweep. A checkout goes only when its owner is another process that
/// is not running (a second daemon keeps its own), its HEAD is detached and it holds no change
/// beyond ignored build output. Any doubt keeps it.
async fn sweep_repository(repo: &Path) -> usize {
    let listed = git_in(repo)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .await;
    let Ok(listed) = listed else {
        return 0;
    };
    if !listed.status.success() {
        tracing::debug!(project = %repo.display(), "resolver: no worktree list to sweep");
        return 0;
    }
    let listed = String::from_utf8_lossy(&listed.stdout).replace("\r\n", "\n");
    let mut removed = 0;
    for entry in listed.split("\n\n") {
        let Some(dir) = entry
            .lines()
            .find_map(|line| line.strip_prefix("worktree "))
            .map(PathBuf::from)
        else {
            continue;
        };
        let Some(pid) = owner_pid(&dir) else {
            continue;
        };
        if pid == std::process::id() || crate::relaunch::pid_alive(pid) {
            continue;
        }
        if !entry.lines().any(|line| line == "detached") {
            tracing::warn!(path = %dir.display(),
                "resolver: keeping a leftover parent-gate checkout whose HEAD is not detached");
            continue;
        }
        // A directory already gone holds nothing: only its registration is left to drop.
        if dir.exists() {
            if !is_clean(&dir).await {
                tracing::warn!(path = %dir.display(),
                    "resolver: keeping a leftover parent-gate checkout with changes, or unreadable");
                continue;
            }
            unlink_checkout_links(&dir);
        }
        let output = git_in(repo)
            .args(["worktree", "remove", "--force"])
            .arg(&dir)
            .output()
            .await;
        if output.is_ok_and(|output| output.status.success()) {
            removed += 1;
        } else {
            tracing::warn!(path = %dir.display(),
                "resolver: could not remove a leftover parent-gate checkout");
        }
    }
    removed
}

/// Whether the checkout has no tracked or untracked change; ignored files do not count.
async fn is_clean(checkout: &Path) -> bool {
    // Without its own `.git`, git would answer for whatever repository surrounds the directory.
    if !checkout.join(".git").exists() {
        return false;
    }
    git_lines(
        checkout,
        &[
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )
    .await
    .is_some_and(|changes| changes.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate(body: &str) -> BTreeMap<String, Evidence> {
        failing_evidence(&format!("gates FAILED:\n{body}")).unwrap()
    }

    const CLIPPY_E0425: &str = "  core: clippy\n      error[E0425]: cannot find value `STALL_SECS`\n       --> core/src/tree_job/stalled.rs:59:20\n";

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

    #[test]
    fn the_same_labels_with_other_errors_are_not_excused() {
        let parent =
            gate("  core: clippy\n      error[E0599]: no method\n       --> core/src/a.rs:3:1\n");
        let own = gate(CLIPPY_E0425);
        assert!(!excused_by(&own, &parent, &BTreeSet::new()));
        assert!(excused_by(&own, &gate(CLIPPY_E0425), &BTreeSet::new()));
    }

    #[test]
    fn an_error_at_another_line_is_not_the_parents_error() {
        let parent = gate(&CLIPPY_E0425.replace(":59:", ":12:"));
        assert!(!excused_by(&gate(CLIPPY_E0425), &parent, &BTreeSet::new()));
    }

    #[test]
    fn other_failing_test_names_are_not_excused() {
        let parent = gate("  core: test\n      failed tests: 1\n      in a::b: one\n");
        let own = gate("  core: test\n      failed tests: 2\n      in a::b: one, two\n");
        assert!(!excused_by(&own, &parent, &BTreeSet::new()));
        assert!(excused_by(&parent, &own, &BTreeSet::new()));
    }

    #[test]
    fn an_error_in_a_file_the_run_changed_is_never_excused() {
        let changed: BTreeSet<String> = ["core/src/tree_job/stalled.rs".to_owned()].into();
        assert!(!excused_by(
            &gate(CLIPPY_E0425),
            &gate(CLIPPY_E0425),
            &changed
        ));
        let relative = gate(&CLIPPY_E0425.replace("core/src/", "src/"));
        assert!(!excused_by(&relative, &relative, &changed));
    }

    #[test]
    fn a_step_without_evidence_lines_is_compared_by_label() {
        let own = gate("  invariants\n      worktree.rs too long\n");
        assert!(excused_by(&own, &own, &BTreeSet::new()));
        assert!(!excused_by(&own, &BTreeMap::new(), &BTreeSet::new()));
    }

    fn git_sync(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// A merge that only combines its parents changes nothing of its own; an edit on top of it
    /// does, and so does an untracked file.
    #[tokio::test]
    async fn own_changed_files_lists_what_differs_from_every_parent() {
        let dir = std::env::temp_dir().join(format!("nucleos-own-changed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git_sync(&dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("base.txt"), "base\n").unwrap();
        git_sync(&dir, &["add", "."]);
        git_sync(&dir, &["commit", "-q", "-m", "base"]);
        git_sync(&dir, &["checkout", "-q", "-b", "other"]);
        std::fs::write(dir.join("other.txt"), "o\n").unwrap();
        git_sync(&dir, &["add", "."]);
        git_sync(&dir, &["commit", "-q", "-m", "other"]);
        git_sync(&dir, &["checkout", "-q", "main"]);
        std::fs::write(dir.join("main.txt"), "m\n").unwrap();
        git_sync(&dir, &["add", "."]);
        git_sync(&dir, &["commit", "-q", "-m", "main"]);
        git_sync(&dir, &["merge", "-q", "--no-ff", "-m", "merge", "other"]);
        let parents = parent_shas(&dir).await.unwrap();
        assert_eq!(parents.len(), 2);
        assert!(own_changed_files(&dir, &parents).await.unwrap().is_empty());

        std::fs::write(dir.join("base.txt"), "edited\n").unwrap();
        std::fs::write(dir.join("new.txt"), "n\n").unwrap();
        let changed = own_changed_files(&dir, &parents).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            changed.into_iter().collect::<Vec<_>>(),
            vec!["base.txt".to_owned(), "new.txt".to_owned()]
        );
    }

    /// A repository with one commit that ignores `target/`, plus that commit's sha.
    fn committed_repo() -> (tempfile::TempDir, PathBuf, String) {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_sync(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
        git_sync(&repo, &["add", "."]);
        git_sync(&repo, &["commit", "-q", "-m", "base"]);
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let sha = String::from_utf8(out.stdout).unwrap().trim().to_owned();
        (root, repo, sha)
    }

    #[tokio::test]
    async fn a_dropped_parent_gate_checkout_is_removed() {
        let (_root, repo, sha) = committed_repo();
        let checkout = checkout_detached(&repo, &sha).await.unwrap();
        let dir = checkout.dir.clone();
        assert!(dir.join(".gitignore").exists());
        drop(checkout);
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn the_sweep_removes_a_dead_owners_clean_checkout_and_keeps_the_rest() {
        let (root, repo, sha) = committed_repo();
        // No process has this pid: pids do not reach it on any platform.
        let dead = u32::MAX - 1;
        let add = |name: String| {
            let dir = root.path().join(name);
            let path = dir.to_str().unwrap().to_owned();
            git_sync(&repo, &["worktree", "add", "--detach", "-q", &path, &sha]);
            dir
        };
        let clean = add(format!("{CHECKOUT_PREFIX}{dead}-aaaa"));
        std::fs::create_dir(clean.join("target")).unwrap();
        std::fs::write(clean.join("target/out"), "o").unwrap();
        let dirty = add(format!("{CHECKOUT_PREFIX}{dead}-bbbb"));
        std::fs::write(dirty.join("work.txt"), "w").unwrap();
        let own = add(format!("{CHECKOUT_PREFIX}{}-cccc", std::process::id()));
        let other = add("unrelated".to_owned());

        assert_eq!(sweep_repository(&repo).await, 1);
        assert!(!clean.exists());
        assert!(dirty.exists() && own.exists() && other.exists());
    }
}
