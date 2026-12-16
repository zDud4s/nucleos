//! The safety checks a site must pass before it may be reclaimed (spec 10.1).
//!
//! `check` answers `Delete` only when every rule holds; any doubt is a `Skip` with a reason the
//! caller records as `skipped:<reason>`. Rule 6 (move before delete) lives in `delete.rs`. The
//! 10.1 rule 2 clause "a process has its cwd inside" is not checked here: no process-table
//! dependency exists in this crate, so the live-owner proof stands in for it.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::resources::kinds::{Retention, SiteKind};
use crate::resources::retention::OwnerState;

/// An owner absent from every table needs this long of absence before its sites may go (10.1 #5).
const MISSING_PROOF_SECS: i64 = 24 * 60 * 60;

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Delete,
    /// The reason, without the `skipped:` prefix.
    Skip(String),
}

pub struct GitProof<'a> {
    pub project_root: &'a Path,
    pub git_branch: &'a str,
    /// Refs whose history counts as integrated (`HEAD`, the feature branch, ...).
    pub integrated_refs: Vec<String>,
}

pub struct SafetyInput<'a> {
    pub kind: SiteKind,
    pub path: &'a Path,
    pub pinned: bool,
    pub owner: OwnerState,
    pub now: i64,
    pub min_age: Duration,
    /// The directory the site must sit directly under.
    pub fence: &'a Path,
    pub git: Option<GitProof<'a>>,
}

fn skip(reason: &str) -> Verdict {
    Verdict::Skip(reason.to_owned())
}

/// A worktree holds a branch's work, so it needs the git proof (rule 1) before it may go.
fn needs_git_proof(kind: SiteKind) -> bool {
    matches!(kind, SiteKind::WorktreeBranch | SiteKind::WorktreeRun)
}

/// `git status --porcelain` shows work of the branch's own. Same rule as the tree worktree sweep
/// (`tree_job::root_orphan::has_work_changes`): the files the daemon writes into a worktree and
/// the project's links do not count. Kept in step with that function by hand because the module
/// holding it is private to `tree_job`.
pub fn has_work_changes_proxy(porcelain: &str, links: &[String]) -> bool {
    porcelain.lines().any(|line| {
        let path = line.get(3..).unwrap_or("").trim().trim_matches('"');
        let path = path.trim_end_matches('/');
        let daemon_file = (path.starts_with(".nucleos-") && path.ends_with("report.md"))
            || path == ".agents"
            || path.starts_with(".agents/")
            || path == "AGENTS.md"
            || path == ".claude/settings.json"
            || path == ".claude/hooks/ask_daemon.py"
            || links.iter().any(|link| link.trim_end_matches('/') == path);
        !daemon_file
    })
}

/// Runs git in `dir`; `Some(stdout)` only on success.
async fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = tokio::process::Command::new("git")
        // A repo-local `core.fsmonitor` would run a command on any call that reads the index.
        .args(["-c", "core.fsmonitor="])
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

async fn is_ancestor(root: &Path, commit: &str, of: &str) -> bool {
    git(root, &["merge-base", "--is-ancestor", commit, of])
        .await
        .is_some()
}

/// Every commit of `commit` is reachable from an integrated ref or a `refs/nucleos/discarded/` ref.
async fn commit_preserved(root: &Path, commit: &str, integrated_refs: &[String]) -> bool {
    for target in integrated_refs {
        if is_ancestor(root, commit, target).await {
            return true;
        }
    }
    let listing = git(
        root,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/nucleos/discarded/",
        ],
    )
    .await
    .unwrap_or_default();
    for target in listing.lines().filter(|line| !line.is_empty()) {
        if is_ancestor(root, commit, target).await {
            return true;
        }
    }
    false
}

/// The branch's tip is contained in an integrated ref or preserved under `refs/nucleos/discarded/`.
/// A branch that does not exist is not integrated.
pub async fn branch_is_integrated(
    root: &Path,
    git_branch: &str,
    integrated_refs: &[String],
) -> bool {
    let reference = format!("refs/heads/{git_branch}");
    if git(root, &["rev-parse", "--verify", "--quiet", &reference])
        .await
        .is_none()
    {
        return false;
    }
    commit_preserved(root, &reference, integrated_refs).await
}

/// Newest write time of the site in Unix seconds: the entry itself and, for a directory, its direct
/// children (a link is never entered).
fn last_write_secs(path: &Path, meta: &std::fs::Metadata) -> Option<i64> {
    let secs = |meta: &std::fs::Metadata| {
        let modified = meta.modified().ok()?;
        let since = modified.duration_since(UNIX_EPOCH).ok()?;
        i64::try_from(since.as_secs()).ok()
    };
    let mut newest = secs(meta)?;
    if meta.is_dir() && !crate::central::context::paths::is_link(meta) {
        for entry in std::fs::read_dir(path).ok()?.flatten() {
            if let Ok(child) = entry.path().symlink_metadata()
                && let Some(value) = secs(&child)
            {
                newest = newest.max(value);
            }
        }
    }
    Some(newest)
}

/// Whether `path` sits directly under `fence` (canonically), without resolving `path` itself.
fn directly_under(path: &Path, fence: &Path) -> bool {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    if name == ".." || name == "." {
        return false;
    }
    match (parent.canonicalize(), fence.canonicalize()) {
        (Ok(parent), Ok(fence)) => parent == fence,
        _ => false,
    }
}

pub async fn check(input: &SafetyInput<'_>) -> Verdict {
    // Observed kinds are recorded, never reclaimed.
    if input.kind.default_retention() == Retention::Never {
        return skip("observed_only");
    }
    // Rule 7: the site is one entry directly under its fence.
    let Ok(meta) = std::fs::symlink_metadata(input.path) else {
        return skip("missing");
    };
    if !directly_under(input.path, input.fence) {
        return skip("outside_fence");
    }
    // Rule 2: pinned and live owners.
    if input.pinned {
        return skip("pinned");
    }
    match input.owner {
        OwnerState::Live => return skip("live_owner"),
        // Rule 5: an owner with no row must have been absent for more than 24 h.
        OwnerState::Missing { since } if input.now < since.saturating_add(MISSING_PROOF_SECS) => {
            return skip("owner_unproven");
        }
        OwnerState::Missing { .. } | OwnerState::Ended { .. } => {}
    }
    // Rule 4: nothing wrote to it recently.
    let Some(last_write) = last_write_secs(input.path, &meta) else {
        return skip("unreadable");
    };
    let min_age = i64::try_from(input.min_age.as_secs()).unwrap_or(i64::MAX);
    if input.now.saturating_sub(last_write) < min_age {
        return skip("too_young");
    }
    // Rule 7: a link is verdicted as the link; what it points at is neither read nor deleted.
    if crate::central::context::paths::is_link(&meta) {
        return Verdict::Delete;
    }
    // Rules 1 and 3: a worktree goes only with proof that none of its work is lost.
    if needs_git_proof(input.kind) {
        let Some(git_proof) = &input.git else {
            return skip("held_unmerged");
        };
        let Some(porcelain) = git(input.path, &["status", "--porcelain"]).await else {
            return skip("status_unreadable");
        };
        if has_work_changes_proxy(&porcelain, &[]) {
            return skip("dirty");
        }
        let refs = &git_proof.integrated_refs;
        let root = git_proof.project_root;
        if !branch_is_integrated(root, git_proof.git_branch, refs).await {
            return skip("held_unmerged");
        }
        // Commits made on a detached HEAD belong to no branch; they need the same proof.
        match git(input.path, &["rev-parse", "HEAD"]).await {
            Some(head) if commit_preserved(root, &head, refs).await => {}
            _ => return skip("held_unmerged"),
        }
    }
    Verdict::Delete
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_sync(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git should start");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        git_sync(dir.path(), &["init"]);
        git_sync(dir.path(), &["config", "user.email", "test@x"]);
        git_sync(dir.path(), &["config", "user.name", "test"]);
        std::fs::write(dir.path().join("seed.txt"), "seed\n").unwrap();
        git_sync(dir.path(), &["add", "-A"]);
        git_sync(dir.path(), &["commit", "-m", "seed"]);
        dir
    }

    fn now_secs() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    /// A project repo with a worktree `<fence>/leaf` on branch `feat/leaf`, one commit ahead of HEAD.
    struct Fixture {
        project: tempfile::TempDir,
        fence: std::path::PathBuf,
        worktree: std::path::PathBuf,
    }

    fn fixture() -> Fixture {
        let project = repo();
        let fence = project.path().join(".claude").join("worktrees");
        std::fs::create_dir_all(&fence).unwrap();
        let worktree = fence.join("leaf");
        git_sync(
            project.path(),
            &[
                "worktree",
                "add",
                "-b",
                "feat/leaf",
                worktree.to_str().unwrap(),
            ],
        );
        git_sync(&worktree, &["config", "user.email", "test@x"]);
        git_sync(&worktree, &["config", "user.name", "test"]);
        std::fs::write(worktree.join("work.txt"), "work\n").unwrap();
        git_sync(&worktree, &["add", "-A"]);
        git_sync(&worktree, &["commit", "-m", "work"]);
        Fixture {
            project,
            fence,
            worktree,
        }
    }

    impl Fixture {
        /// Merges the branch into the project's HEAD, making it integrated.
        fn integrate(&self) {
            git_sync(self.project.path(), &["merge", "--ff-only", "feat/leaf"]);
        }

        fn discard(&self) {
            git_sync(
                self.project.path(),
                &["update-ref", "refs/nucleos/discarded/leaf", "feat/leaf"],
            );
        }

        fn input(&self, now: i64) -> SafetyInput<'_> {
            SafetyInput {
                kind: SiteKind::WorktreeBranch,
                path: &self.worktree,
                pinned: false,
                owner: OwnerState::Ended { at: 0 },
                now,
                min_age: Duration::from_secs(600),
                fence: &self.fence,
                git: Some(GitProof {
                    project_root: self.project.path(),
                    git_branch: "feat/leaf",
                    integrated_refs: vec!["HEAD".to_owned()],
                }),
            }
        }
    }

    fn skipped(reason: &str) -> Verdict {
        Verdict::Skip(reason.to_owned())
    }

    fn later() -> i64 {
        now_secs() + 2 * 86_400
    }

    #[tokio::test]
    async fn never_deletes_dirty_unmerged_pinned_live_or_young() {
        let fx = fixture();
        fx.integrate();
        // The one allowed case: clean, integrated, old, owner ended.
        assert_eq!(check(&fx.input(later())).await, Verdict::Delete);

        let mut pinned = fx.input(later());
        pinned.pinned = true;
        assert_eq!(check(&pinned).await, skipped("pinned"));

        let mut live = fx.input(later());
        live.owner = OwnerState::Live;
        assert_eq!(check(&live).await, skipped("live_owner"));

        // Young: written within `min_age` of `now`.
        assert_eq!(check(&fx.input(now_secs())).await, skipped("too_young"));

        // Missing owner seen absent for less than 24 h.
        let mut missing = fx.input(later());
        missing.owner = OwnerState::Missing {
            since: later() - 60,
        };
        assert_eq!(check(&missing).await, skipped("owner_unproven"));

        // Dirty: an untracked file of the branch's own.
        std::fs::write(fx.worktree.join("wip.txt"), "wip").unwrap();
        assert_eq!(check(&fx.input(later())).await, skipped("dirty"));
    }

    #[tokio::test]
    async fn unmerged_commit_makes_held_unmerged() {
        let fx = fixture();
        assert_eq!(check(&fx.input(later())).await, skipped("held_unmerged"));
        // No proof at all is the same verdict.
        let mut no_git = fx.input(later());
        no_git.git = None;
        assert_eq!(check(&no_git).await, skipped("held_unmerged"));
        assert!(!branch_is_integrated(fx.project.path(), "feat/leaf", &["HEAD".to_owned()]).await);
        assert!(!branch_is_integrated(fx.project.path(), "feat/none", &["HEAD".to_owned()]).await);
    }

    #[tokio::test]
    async fn discarded_ref_counts_as_preserved() {
        let fx = fixture();
        fx.discard();
        assert_eq!(check(&fx.input(later())).await, Verdict::Delete);
        assert!(branch_is_integrated(fx.project.path(), "feat/leaf", &[]).await);
    }

    #[tokio::test]
    async fn path_outside_the_fence_is_skipped() {
        let fx = fixture();
        fx.integrate();
        let other = tempfile::tempdir().unwrap();
        let mut input = fx.input(later());
        input.fence = other.path();
        assert_eq!(check(&input).await, skipped("outside_fence"));
        // Nested one level deeper than the fence is outside too.
        let nested = fx.worktree.join("sub");
        std::fs::create_dir(&nested).unwrap();
        let mut deep = fx.input(later());
        deep.path = &nested;
        assert_eq!(check(&deep).await, skipped("outside_fence"));
    }

    #[tokio::test]
    async fn observed_kinds_are_never_reclaimed() {
        let fx = fixture();
        let mut input = fx.input(later());
        input.kind = SiteKind::TargetPool;
        assert_eq!(check(&input).await, skipped("observed_only"));
    }

    #[tokio::test]
    async fn a_junction_path_is_verdicted_as_the_link() {
        let fx = fixture();
        // A dirty, unmerged repo outside the fence, reached through a link directly under it.
        let outside = repo();
        std::fs::write(outside.path().join("dirty.txt"), "x").unwrap();
        let link = fx.fence.join("linked");
        #[cfg(windows)]
        {
            let made = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(outside.path())
                .output()
                .unwrap();
            assert!(made.status.success());
        }
        #[cfg(not(windows))]
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        let mut input = fx.input(later());
        input.path = &link;
        // The link itself is old enough and owned by an ended owner: only the link is verdicted.
        assert_eq!(check(&input).await, Verdict::Delete);
        // Its content is not read, so a young link is still judged by its own mtime only.
        input.pinned = true;
        assert_eq!(check(&input).await, skipped("pinned"));
    }

    #[tokio::test]
    async fn reclaim_never_returns_held_unmerged() {
        // 2 (clean/dirty) x 3 (integrated/unmerged/discarded) x 2 (age) x 2 (pinned) x 3 (owner
        // state) = 72 generated cases.
        let mut cases = 0;
        for dirty in [false, true] {
            for kind in 0..3 {
                for old in [false, true] {
                    for pinned in [false, true] {
                        for owner in [
                            OwnerState::Ended { at: 0 },
                            OwnerState::Missing { since: 0 },
                            OwnerState::Live,
                        ] {
                            let fx = fixture();
                            match kind {
                                0 => fx.integrate(),
                                2 => fx.discard(),
                                _ => {}
                            }
                            if dirty {
                                std::fs::write(fx.worktree.join("wip.txt"), "wip").unwrap();
                            }
                            let now = if old { later() } else { now_secs() };
                            let mut input = fx.input(now);
                            input.pinned = pinned;
                            input.owner = owner;
                            let verdict = check(&input).await;
                            cases += 1;
                            if verdict == Verdict::Delete {
                                assert!(!dirty, "deleted a dirty worktree");
                                assert!(kind == 0 || kind == 2, "deleted an unmerged branch");
                                assert!(!pinned, "deleted a pinned site");
                                assert!(old, "deleted a young site");
                                assert_ne!(owner, OwnerState::Live, "deleted a live owner's site");
                            }
                            if !dirty && kind != 1 && old && !pinned && owner != OwnerState::Live {
                                assert_eq!(verdict, Verdict::Delete);
                            }
                        }
                    }
                }
            }
        }
        assert!(cases >= 50, "{cases} cases");
    }
}
