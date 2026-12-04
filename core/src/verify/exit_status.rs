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
    let head = format!(
        "{}: the heavy broker ended the unit with exit {} (queue timeout or stall); nothing was measured",
        verify_runs::INFRA_MARKER,
        code.map_or_else(|| "?".to_owned(), |code| code.to_string())
    );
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
