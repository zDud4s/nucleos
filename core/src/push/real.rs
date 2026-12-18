//! The real `PushEnv`: git for refs, worktrees and the push, `scripts/push_gates.py` for the
//! verdict, the daemon for fix runs, the land request and the owner decision.

use super::daemon::Daemon;
use super::env::{PushEnv, PushResult, Verdict};
use super::git;
use super::status::Sink;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct RealEnv {
    root: PathBuf,
    state_dir: PathBuf,
    daemon: Daemon,
    sink: Sink,
    /// The push worktree, once frozen: owner decisions are filed against it.
    worktree: Option<PathBuf>,
}

impl RealEnv {
    pub fn new(root: PathBuf, state_dir: PathBuf, daemon: Daemon, sink: Sink) -> Self {
        Self {
            root,
            state_dir,
            daemon,
            sink,
            worktree: None,
        }
    }
}

/// Reads push_gates' verify answer: stdout JSON plus the exit code (0 green, 1 red, 75 not run).
pub fn parse_verdict(code: Option<i32>, stdout: &str, stderr: &str) -> Verdict {
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_default();
    let text = |key: &str| {
        value
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned()
    };
    match code {
        Some(0) => Verdict::Green,
        Some(1) => Verdict::Red {
            job: {
                let job = text("failing_job");
                if job.is_empty() {
                    "unknown".to_owned()
                } else {
                    job
                }
            },
            log_tail: text("log_tail"),
        },
        Some(75) => Verdict::Inconclusive("a gate job never ran (queue timeout)".to_owned()),
        other => Verdict::Inconclusive(format!(
            "push_gates exited {other:?}: {}",
            stderr.lines().last().unwrap_or("").trim()
        )),
    }
}

fn fix_prompt(worktree: &Path, branch: &str, job: &str, log_tail: &str, round: u32) -> String {
    format!(
        "Fix round {round}: the push gate job `{job}` is red. Work ONLY in the worktree {wt} on \
         branch `{branch}` (check it out there, do not touch any other checkout). Find the cause \
         in the log below, fix it with the smallest correct change and commit it on `{branch}`. \
         Do not push and do not merge.\n\nFailing log tail:\n{log_tail}",
        wt = worktree.display()
    )
}

impl PushEnv for RealEnv {
    fn resolve_ref(&mut self, reference: &str) -> Result<String, String> {
        git::rev_parse(&self.root, reference)
    }

    fn create_worktree(&mut self, branch: &str, sha: &str) -> Result<PathBuf, String> {
        let short = branch.rsplit('/').next().unwrap_or(branch);
        let path = self
            .root
            .join(".claude")
            .join("worktrees")
            .join(format!("push-{short}"));
        git::add_worktree(&self.root, &path, branch, sha)?;
        self.worktree = Some(path.clone());
        Ok(path)
    }

    fn fetch_origin(&mut self) -> Result<String, String> {
        git::run(&self.root, &["fetch", "origin", "master"])?;
        git::rev_parse(&self.root, "origin/master")
    }

    fn is_ancestor(&mut self, ancestor: &str, descendant: &str) -> Result<bool, String> {
        git::is_ancestor(&self.root, ancestor, descendant)
    }

    fn verify(&mut self, sha: &str, worktree: &Path) -> Verdict {
        let script = [worktree, self.root.as_path()]
            .iter()
            .map(|dir| dir.join("scripts").join("push_gates.py"))
            .find(|path| path.exists());
        let Some(script) = script else {
            return Verdict::Inconclusive("scripts/push_gates.py not found".to_owned());
        };
        let output = Command::new("python")
            .arg(script)
            .args(["verify", "--sha", sha, "--worktree"])
            .arg(worktree)
            .arg("--state-dir")
            .arg(self.state_dir.join("gates"))
            .env(git::PUSH_CMD_ENV, "1")
            .output();
        match output {
            Err(error) => Verdict::Inconclusive(format!("cannot run push_gates.py: {error}")),
            Ok(out) => parse_verdict(
                out.status.code(),
                &String::from_utf8_lossy(&out.stdout),
                &String::from_utf8_lossy(&out.stderr),
            ),
        }
    }

    fn fix_run(
        &mut self,
        worktree: &Path,
        branch: &str,
        job: &str,
        log_tail: &str,
        round: u32,
    ) -> Result<String, String> {
        let before = git::rev_parse(worktree, "HEAD")?;
        self.daemon
            .run_fix(&fix_prompt(worktree, branch, job, log_tail, round))?;
        let after = git::rev_parse(worktree, "HEAD")?;
        if after == before {
            return Err("the fix run committed nothing".to_owned());
        }
        Ok(after)
    }

    fn merge_origin(&mut self, worktree: &Path, origin_sha: &str) -> Result<String, String> {
        if let Err(error) = git::run(worktree, &["merge", "--no-edit", origin_sha]) {
            let _ = git::run(worktree, &["merge", "--abort"]);
            return Err(error);
        }
        git::rev_parse(worktree, "HEAD")
    }

    fn push(&mut self, sha: &str) -> PushResult {
        git::push(&self.root, sha)
    }

    fn land_branch(&mut self, worktree: &Path, _branch: &str) -> Result<String, String> {
        self.daemon.land(worktree)
    }

    fn notify_owner(&mut self, title: &str, evidence: &str) -> Result<(), String> {
        let worktree = self.worktree.clone().unwrap_or_else(|| self.root.clone());
        self.daemon.decision(&worktree, title, evidence)
    }

    fn emit(&mut self, line: &str) {
        self.sink.event(line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_map_to_verdicts() {
        assert_eq!(parse_verdict(Some(0), "{}", ""), Verdict::Green);
        let red = parse_verdict(Some(1), r#"{"failing_job":"unit","log_tail":"boom"}"#, "");
        assert_eq!(
            red,
            Verdict::Red {
                job: "unit".into(),
                log_tail: "boom".into()
            }
        );
        assert!(matches!(
            parse_verdict(Some(75), "", ""),
            Verdict::Inconclusive(_)
        ));
        assert!(matches!(
            parse_verdict(Some(2), "", "bad"),
            Verdict::Inconclusive(_)
        ));
        assert!(matches!(
            parse_verdict(None, "", ""),
            Verdict::Inconclusive(_)
        ));
    }

    #[test]
    fn fix_prompt_pins_the_worktree_and_branch() {
        let prompt = fix_prompt(Path::new("/w/push-abc"), "push/abc", "unit", "boom", 2);
        assert!(
            prompt.contains("push/abc") && prompt.contains("boom") && prompt.contains("round 2")
        );
    }
}
