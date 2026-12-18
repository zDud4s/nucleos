//! Everything the push pipeline does to the outside world, behind one trait so the engine's tests
//! use a fake: no git, no python, no daemon, no network.

use std::path::{Path, PathBuf};

/// What the gates said about one commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Green,
    /// A job is red (after push_gates' own one flake retry).
    Red {
        job: String,
        log_tail: String,
    },
    /// A job never ran (broker queue timeout) or the gate script errored: says nothing about the code.
    Inconclusive(String),
}

/// What `git push origin <sha>:master` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushResult {
    Pushed,
    /// Origin refused because it is not a fast-forward (it moved).
    NotFastForward,
    Failed(String),
}

pub trait PushEnv {
    /// The commit `reference` names right now.
    fn resolve_ref(&mut self, reference: &str) -> Result<String, String>;
    /// A worktree on new branch `branch` at `sha`.
    fn create_worktree(&mut self, branch: &str, sha: &str) -> Result<PathBuf, String>;
    /// Fetches origin and returns the SHA of origin/master.
    fn fetch_origin(&mut self) -> Result<String, String>;
    /// Whether `ancestor` is reachable from `descendant`.
    fn is_ancestor(&mut self, ancestor: &str, descendant: &str) -> Result<bool, String>;
    /// Plan + verify `sha` checked out in `worktree`.
    fn verify(&mut self, sha: &str, worktree: &Path) -> Verdict;
    /// Runs a fix agent in `worktree` with the failing log; returns the new tip, which must differ.
    fn fix_run(
        &mut self,
        worktree: &Path,
        branch: &str,
        job: &str,
        log_tail: &str,
        round: u32,
    ) -> Result<String, String>;
    /// Merges `origin_sha` into the worktree's branch; returns the new tip. Err on conflict (undone).
    fn merge_origin(&mut self, worktree: &Path, origin_sha: &str) -> Result<String, String>;
    /// Fast-forward-only push of `sha` to origin master. Never forced.
    fn push(&mut self, sha: &str) -> PushResult;
    /// Asks the VCS queue to land `branch` (from `worktree`) into local master; returns its ticket text.
    fn land_branch(&mut self, worktree: &Path, branch: &str) -> Result<String, String>;
    /// Raises ONE owner decision with evidence.
    fn notify_owner(&mut self, title: &str, evidence: &str) -> Result<(), String>;
    /// One progress line.
    fn emit(&mut self, line: &str);
}
