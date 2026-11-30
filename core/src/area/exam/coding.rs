//! Hidden coding tests of the area exam, run in a throw-away directory through the sandbox door.
//!
//! Infrastructure failure is never a score: it surfaces as [`Scored::Infra`] so the round stays
//! unfinished and is retried, instead of expiring a principle on a missing interpreter.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::{TaskKind, key_is_mechanical, score};
use crate::governance::autopilot::HOOK_INTERPRETER;

/// The hard timeout of one whole harness run (all tests of one task).
pub const CODING_TASK_TIMEOUT_SECS: u64 = 60;
/// Time budget the harness keeps for itself, strictly below the outer timeout. Past it the harness
/// stops running tests, counts the rest as failed and still prints its result line, so a looping
/// solution scores low instead of timing out the whole run into a permanent Infra.
pub const HARNESS_BUDGET_SECS: u64 = 50;
/// Timeout of one test inside the harness.
const PER_TEST_TIMEOUT_SECS: u64 = 5;

/// The outcome of scoring one task: a score, or an infrastructure failure that is not a score.
#[derive(Debug, Clone, PartialEq)]
pub enum Scored {
    Score(f64),
    Infra(String),
}

#[async_trait::async_trait]
pub trait CodeExec: Send + Sync {
    /// Runs `harness.py` in `dir` (files already written); returns the raw tail text or an infra error.
    async fn run(&self, dir: &Path, timeout: Duration) -> Result<String, String>;

    /// Whether a run can succeed at all here. When false a round holding a coding task waits
    /// before any agent run, instead of spending the agent runs and then scoring `Infra`.
    fn available(&self) -> bool;
}

/// Runs the harness through the sandbox door, one process per task result.
pub struct SandboxPython;

/// Whether a run under `status` is actually contained: armed, and not on Windows, where the
/// contained spawn path is not wired yet.
fn contained(status: &crate::sandbox::SandboxStatus, windows: bool) -> bool {
    *status == crate::sandbox::SandboxStatus::Armed && !windows
}

pub(crate) fn harness_argv() -> Vec<String> {
    vec![
        HOOK_INTERPRETER.to_string(),
        "-I".to_string(),
        "harness.py".to_string(),
    ]
}

#[async_trait::async_trait]
impl CodeExec for SandboxPython {
    /// Fails safe: true only when the sandbox is armed and the platform can drive a contained
    /// child. With `NoBackend` or `Off` the gate spawns a plain child with no containment, so
    /// model-written code would run as the owner with the daemon's environment; on Windows an
    /// armed sandbox still cannot (`gate::start` answers `Unsupported`). Reads one small config
    /// file at most; spawns nothing.
    fn available(&self) -> bool {
        let status = crate::sandbox::status_with(crate::sandbox::switch_dir().as_deref());
        contained(&status, cfg!(windows))
    }

    async fn run(&self, dir: &Path, timeout: Duration) -> Result<String, String> {
        let outcome = crate::sandbox::gate::run_argv(
            crate::sandbox::RunMode::RunGate,
            &harness_argv(),
            dir,
            &[],
            timeout,
        )
        .await;
        if let Some(error) = outcome.error {
            return Err(error);
        }
        if outcome.exit_code.is_none() {
            return Err(if outcome.timed_out {
                "the exam harness timed out".to_string()
            } else {
                "the exam harness was signalled before it exited".to_string()
            });
        }
        // A non-zero exit with a result line is still a result; the parser decides.
        Ok(outcome.tail)
    }
}

/// Runs each test as `python -I solution.py` with the input on stdin (the door has no stdin).
/// It reads the tests into memory and deletes `tests.json` and itself before the first candidate run,
/// so the candidate cannot read the expected answers from its working directory. A deadline keeps the
/// whole run under the outer timeout: tests not reached count as failed.
const HARNESS: &str = r#"import json, os, subprocess, sys, time

with open("tests.json", "r", encoding="utf-8") as f:
    tests = json.load(f)
for name in ("tests.json", "harness.py"):
    try:
        os.remove(name)
    except OSError:
        pass
deadline = time.monotonic() + __BUDGET__
passed = 0
for t in tests:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        break
    try:
        r = subprocess.run(
            [sys.executable, "-I", "solution.py"],
            input=t["input"],
            capture_output=True,
            text=True,
            errors="replace",
            timeout=min(__PER_TEST__, remaining),
        )
        if r.stdout.strip() == t["expected"].strip():
            passed += 1
    except Exception:
        pass
sys.stdout.write("\n" + json.dumps({"passed": passed, "total": len(tests)}) + "\n")
sys.stdout.flush()
"#;

/// The harness source with its time budget filled in.
pub(crate) fn harness_source() -> String {
    HARNESS
        .replace("__BUDGET__", &HARNESS_BUDGET_SECS.to_string())
        .replace("__PER_TEST__", &PER_TEST_TIMEOUT_SECS.to_string())
}

/// The first fenced code block of `output`, language tag optional; the body keeps its final newline.
pub fn extract_code(output: &str) -> Option<String> {
    let open = output.find("```")?;
    let after = &output[open + 3..];
    // The rest of the opening line is the language tag.
    let body_start = after.find('\n')? + 1;
    let body = &after[body_start..];
    let close = body.find("```")?;
    let code = &body[..close];
    if code.trim().is_empty() {
        None
    } else {
        Some(code.to_string())
    }
}

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

/// A fresh work dir that is removed when dropped, whatever the outcome.
struct WorkDir(PathBuf);

impl WorkDir {
    fn create() -> std::io::Result<Self> {
        let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join("nucleos-exam")
            .join(format!("exam-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The last line of the harness tail that is a `{"passed":n,"total":m}` result with `total > 0`.
fn parse_result(tail: &str) -> Option<f64> {
    tail.lines().rev().find_map(|line| {
        let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
        let passed = v.get("passed")?.as_u64()?;
        let total = v.get("total")?.as_u64()?;
        (total > 0).then(|| passed.min(total) as f64 / total as f64)
    })
}

pub async fn score_coding(key: &serde_json::Value, output: &str, exec: &dyn CodeExec) -> Scored {
    if !key_is_mechanical(TaskKind::Coding, key) {
        return Scored::Infra("broken key".to_string());
    }
    let Some(code) = extract_code(output) else {
        return Scored::Score(0.0);
    };
    let tests = key.get("tests").cloned().unwrap_or_default();
    let dir = match WorkDir::create() {
        Ok(dir) => dir,
        Err(e) => return Scored::Infra(format!("cannot create the exam work dir: {e}")),
    };
    let written = std::fs::write(dir.0.join("solution.py"), code)
        .and_then(|()| std::fs::write(dir.0.join("tests.json"), tests.to_string()))
        .and_then(|()| std::fs::write(dir.0.join("harness.py"), harness_source()));
    if let Err(e) = written {
        return Scored::Infra(format!("cannot write the exam files: {e}"));
    }
    match exec
        .run(&dir.0, Duration::from_secs(CODING_TASK_TIMEOUT_SECS))
        .await
    {
        Err(e) => Scored::Infra(e),
        Ok(tail) => match parse_result(&tail) {
            Some(s) => Scored::Score(s),
            None => Scored::Infra("the exam harness printed no result line".to_string()),
        },
    }
}

pub async fn score_task(
    kind: TaskKind,
    key: &serde_json::Value,
    output: &str,
    exec: &dyn CodeExec,
) -> Scored {
    match kind {
        TaskKind::Coding => score_coding(key, output, exec).await,
        _ => Scored::Score(score(kind, key, output)),
    }
}

#[cfg(test)]
mod harness_tests {
    use super::{contained, harness_source};
    use crate::sandbox::SandboxStatus;

    /// Without an armed backend the gate runs the child uncontained, so no coding exam may run.
    #[test]
    fn coding_exams_need_an_armed_sandbox() {
        for windows in [false, true] {
            assert!(!contained(&SandboxStatus::NoBackend, windows));
            assert!(!contained(&SandboxStatus::Off, windows));
            assert!(!contained(
                &SandboxStatus::Refused { reason: "x".into() },
                windows
            ));
        }
        assert!(!contained(&SandboxStatus::Armed, true));
        assert!(contained(&SandboxStatus::Armed, false));
    }

    /// A line break inside a Python string literal is a SyntaxError that turns every coding task into Infra.
    #[test]
    fn the_harness_source_is_valid_python() {
        let src = harness_source();
        assert!(src.contains(r#"sys.stdout.write("\n" + json.dumps("#));
        for line in src.lines() {
            assert_eq!(line.matches('"').count() % 2, 0, "unbalanced quote: {line}");
        }
        for python in ["python", "python3"] {
            let Ok(out) = std::process::Command::new(python)
                .args(["-c", "import ast, sys; ast.parse(sys.argv[1])", &src])
                .output()
            else {
                continue;
            };
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
    }
}
