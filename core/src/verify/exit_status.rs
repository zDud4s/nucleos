//! How a finished verification unit's process maps onto a row: the broker's own exit codes
//! (`scripts/heavy.py`), the Windows process-creation failures, and the status, tail and infra
//! reason recorded for an outcome. Split out of `exec.rs`, which schedules and runs the units.

use crate::gate::ArgvOutcome;
use crate::verify::runs as verify_runs;

/// The exit code `scripts/heavy.py` returns when it could not even start the wrapped program.
/// Keep in step with `EXIT_SPAWN_FAILED` in `scripts/heavy.py`.
pub const BROKER_SPAWN_FAILED_EXIT: i32 = 71;
/// The line prefix `scripts/heavy.py` prints before that exit code. Keep in step with
/// `SPAWN_FAILED_MARKER` in `scripts/heavy.py`.
const BROKER_SPAWN_FAILED_MARKER: &str = "heavy: spawn failed: ";

/// The exit code `scripts/heavy.py` returns when its queue wait ran out before it admitted the
/// command. Keep in step with `EXIT_QUEUE_TIMEOUT` in `scripts/heavy.py`.
pub const BROKER_QUEUE_TIMEOUT_EXIT: i32 = 75;

/// The exit code `scripts/heavy.py` returns when a wrapped command's process tree stopped using CPU
/// for too long and was killed. Keep in step with `EXIT_STALLED` in `scripts/heavy.py`.
pub const BROKER_STALLED_EXIT: i32 = 76;

/// True when `code` is a broker verdict about the machine (queue timeout 75, stall 76), not about the
/// code under test. Only meaningful for a unit that runs behind the broker.
pub(crate) fn is_broker_infra_exit(code: i32) -> bool {
    code == BROKER_QUEUE_TIMEOUT_EXIT || code == BROKER_STALLED_EXIT
}

/// The tail of a unit recorded as [`verify_runs::STATUS_INFRA`]: it opens with the words the tree
/// driver reads as load, then the output.
pub(super) fn infra_tail(code: Option<i64>, output: &str) -> String {
    let shown = code.map_or_else(|| "?".to_owned(), |code| code.to_string());
    let by_broker = code
        .and_then(|code| i32::try_from(code).ok())
        .is_some_and(is_broker_infra_exit);
    let head = if by_broker {
        format!(
            "{}: the heavy broker ended the unit with exit {shown} (queue timeout or stall); nothing was measured",
            verify_runs::INFRA_MARKER
        )
    } else {
        format!(
            "{}: a compiler process died without any diagnostic (exit {shown}); nothing was measured",
            verify_runs::INFRA_MARKER
        )
    };
    if output.is_empty() {
        head
    } else {
        format!("{head}\n{output}")
    }
}

/// True when `outcome` is the broker giving up its queue wait (exit 75). No marker is required:
/// `heavy.py` reaches exit 75 on several paths, each with its own stderr text.
pub(super) fn is_broker_queue_timeout(outcome: &ArgvOutcome) -> bool {
    !outcome.timed_out
        && outcome.error.is_none()
        && outcome.exit_code == Some(BROKER_QUEUE_TIMEOUT_EXIT)
}

/// How a finished process maps onto a row's status and exit code. `via_broker` says the argv
/// ran behind the heavy-command broker prefix.
pub(super) fn status_of(outcome: &ArgvOutcome, via_broker: bool) -> (&'static str, Option<i64>) {
    if outcome.timed_out || outcome.error.is_some() || infra_reason(outcome).is_some() {
        return (
            verify_runs::STATUS_ERRORED,
            outcome.exit_code.map(i64::from),
        );
    }
    match outcome.exit_code {
        Some(0) => (verify_runs::STATUS_PASSED, Some(0)),
        // A broker that could not start the command measured nothing, so the unit is errored.
        // 127 alone stays failed: a wrapped program can exit 127 itself (e.g. a missing tool
        // inside the gate script).
        Some(code)
            if via_broker
                && code == BROKER_SPAWN_FAILED_EXIT
                && outcome.tail.contains(BROKER_SPAWN_FAILED_MARKER) =>
        {
            (verify_runs::STATUS_ERRORED, Some(i64::from(code)))
        }
        // The broker's queue timeout (75) or stall (76), after the requeues ran out: the machine
        // did not measure the unit. Never `failed`: that would be replayed into every later gate.
        // Without a broker, 75 or 76 is the program's own exit code and stays failed; so it does
        // behind a gate script that exits 75 itself, unless the tail carries the broker's own
        // `heavy:` line (the marker `verify/store.rs` `prior_run` also reads).
        Some(code)
            if via_broker && is_broker_infra_exit(code) && outcome.tail.contains("heavy:") =>
        {
            (verify_runs::STATUS_INFRA, Some(i64::from(code)))
        }
        // A compiler or tool process that died with no diagnostic (rustc out of memory, an sccache
        // reset) judged nothing about the code: the same rule the tree driver reads as load.
        Some(code) if is_undiagnosed_compiler_death(&outcome.tail) => {
            (verify_runs::STATUS_INFRA, Some(i64::from(code)))
        }
        Some(code) => (verify_runs::STATUS_FAILED, Some(i64::from(code))),
        None => (verify_runs::STATUS_ERRORED, None),
    }
}

/// Windows exit codes of a process that could not be created or initialised
/// (STATUS_DLL_INIT_FAILED_LOGOFF, STATUS_DLL_INIT_FAILED, DBG_TERMINATE_PROCESS): the machine
/// failed, not the code under test.
const INFRA_EXIT_CODES: [u32; 3] = [0xC000_026B, 0xC000_0142, 0x4001_0004];

/// True when `code` is one of [`INFRA_EXIT_CODES`], in its unsigned or its signed `i32` form.
pub(crate) fn is_infra_exit_code(code: i32) -> bool {
    INFRA_EXIT_CODES.contains(&u32::from_ne_bytes(code.to_ne_bytes()))
}

/// Why an outcome is an infrastructure failure rather than a verdict on the code: the unit timeout,
/// or a process-creation / DLL-init exit code. `None` for everything else.
pub(crate) fn infra_reason(outcome: &ArgvOutcome) -> Option<String> {
    if outcome.timed_out {
        return Some(format!(
            "unit timeout after {}s",
            outcome.duration.as_secs()
        ));
    }
    match outcome.exit_code {
        Some(code) if is_infra_exit_code(code) => Some(format!(
            "process-creation/DLL-init exit code {:#010X}",
            u32::from_ne_bytes(code.to_ne_bytes())
        )),
        _ => None,
    }
}

/// Whether a stop the daemon itself imposed on a unit (the stall watch's `stalled: ...` or the
/// gate-anomaly rule's `gate stopped: ...`) says the machine, not the code, ended it: a stall, or a
/// stop for pace alone (`N% of normal speed`, no test failed). A stop for failures (`... tests
/// failed`, or a `first failure`) is a real red. Also read from stored tails (old rows kept the stop
/// as `failed`).
pub(crate) fn is_unmeasured_stop(line: &str) -> bool {
    line.starts_with("stalled: ")
        || (line.starts_with("gate stopped: ")
            && line.contains("% of normal speed")
            && !line.contains("tests failed")
            && !line.contains("first failure"))
}

/// The status and exit code of a unit the daemon stopped with `reason`: `infra` for an unmeasured
/// stop (see [`is_unmeasured_stop`]; a requeue would only repeat it under the same load), `failed`
/// for a stop on failing tests. Neither has an exit code: the process was killed.
pub(super) fn stop_status(reason: &str) -> (&'static str, Option<i64>) {
    if is_unmeasured_stop(reason) {
        (verify_runs::STATUS_INFRA, None)
    } else {
        (verify_runs::STATUS_FAILED, None)
    }
}

/// The summary header `scripts/gates.sh print_summary` writes before its failed steps. It names the
/// failure, it is not a diagnostic of one.
pub(crate) fn is_gates_header(line: &str) -> bool {
    line.trim() == "gates FAILED:"
}

/// Whether a line is the sccache client saying it lost its server. Only sccache's own lines count:
/// a bare `os error 10054` is a connection reset any test may report.
fn is_sccache_reset(line: &str) -> bool {
    let line = line.trim_start().to_ascii_lowercase();
    line.starts_with("sccache:")
        && [
            "error reading compile response from server",
            "failed to read response header",
            "failed to send data to server",
            "os error 10054",
        ]
        .iter()
        .any(|marker| line.contains(marker))
}

/// Whether `text` shows a compiler that died without judging the code: the build tool's own report
/// of it (`could not compile` with `process didn't exit successfully`, e.g. rustc out of memory), or
/// the sccache reset, which may be all that gates.sh's few kept lines hold of it.
pub(crate) fn shows_compiler_crash(text: &str) -> bool {
    (text.contains("could not compile") && text.contains("process didn't exit successfully"))
        || text.lines().any(is_sccache_reset)
}

/// Whether the output of a non-zero unit is a compiler process dying with no diagnostic: it shows a
/// compiler crash, and neither rustc nor a test runner said anything about the code (no `error[..]`
/// or other `error:` line, no failed or panicked test). The unit measured nothing, so it is
/// infrastructure, not a red. The tree driver (`tree_job::retry::infrastructure_failure`) reads the
/// same rule on a gate's findings.
pub(crate) fn is_undiagnosed_compiler_death(output: &str) -> bool {
    if !shows_compiler_crash(output) {
        return false;
    }
    !output.lines().any(|line| {
        if is_gates_header(line) {
            return false;
        }
        let line = line.trim_start();
        line.starts_with("error[")
            || line.contains("panicked at")
            || line.contains("FAILED")
            || (line.starts_with("error:")
                && !line.contains("could not compile")
                && !line.contains("process didn't exit successfully")
                // nextest wrapping the failed build; gates.sh may cut off its exit code.
                && !(line.starts_with("error: command `") && line.contains("--no-run")))
    })
}

/// The tail recorded for an outcome: why it errored, if it did, then the output.
pub(super) fn tail_of(outcome: &ArgvOutcome) -> String {
    let head = if outcome.timed_out {
        Some(format!("timed out after {}s", outcome.duration.as_secs()))
    } else if let Some(error) = outcome.error.clone() {
        Some(error)
    } else {
        infra_reason(outcome).map(|reason| format!("infra error: {reason}"))
    };
    match head {
        Some(head) if outcome.tail.is_empty() => head,
        // A row keeps only the last characters of its tail, so a timeout is also said at the end:
        // the gate reads it there to tell a time ceiling from a crash (`TIME_CEILING_MARKER`).
        Some(head) if outcome.timed_out => format!("{head}\n{}\n[{head}]", outcome.tail),
        Some(head) => format!("{head}\n{}", outcome.tail),
        None => outcome.tail.clone(),
    }
}
