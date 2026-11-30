//! The heavy-command broker side of a verification unit: the argv prefix a unit runs behind, how long
//! the broker may keep it queued, and which exit codes are the broker's (or the machine's) verdict
//! rather than the code under test's. Split out of `verify/exec.rs`; behaviour is unchanged.

use std::path::Path;

use crate::gate::ArgvOutcome;
use crate::verify::exec::weight_of;
use crate::verify::runs as verify_runs;

/// The argv that actually runs: the machine's broker, then the unit.
pub(super) fn final_argv(prefix: &[String], argv: &[String]) -> Vec<String> {
    prefix.iter().chain(argv.iter()).cloned().collect()
}

/// The broker a cargo unit runs behind when the machine configured no `broker_prefix`: the
/// worktree's own `scripts/heavy.py`. WHY: a test unit reaches the broker through `gates.sh`, but a
/// bare `cargo clippy`/`cargo check` unit has no such script, so with an empty prefix it ran outside
/// the broker's admission (RAM, cores, target slots) and never showed in `heavy.py status`
/// (seen live 2026-11-28). `None` when argv is not cargo or the worktree ships no broker (fail open).
pub(super) fn default_broker_prefix(
    argv: &[String],
    worktree: &Path,
    unit: i64,
) -> Option<Vec<String>> {
    if weight_of(argv, i64::MAX) != 2 || !worktree.join("scripts").join("heavy.py").is_file() {
        return None;
    }
    // WHY `--wait-max`: `--agent` caps the queue wait at 540 s (`AGENT_WAIT_MAX_S`), sized for an
    // agent tool call limited to 600 s. A daemon unit has no such limit; seen 2026-11-29: 15 clippy
    // units timed out in a burst without ever running. `--agent` stays, it labels the job.
    Some(
        ["python", "scripts/heavy.py", "--agent"]
            .iter()
            .map(|word| (*word).to_owned())
            .chain([
                format!("verify-unit-{unit}"),
                "--wait-max".to_owned(),
                "3600".to_owned(),
                "--".to_owned(),
            ])
            .collect(),
    )
}

/// The argv that runs a unit and whether it runs behind a broker: the configured prefix, else the
/// default one for a cargo unit ([`default_broker_prefix`]), so every cargo unit goes through it.
pub(super) fn unit_argv(
    prefix: &[String],
    argv: &[String],
    worktree: &Path,
    unit: i64,
) -> (Vec<String>, bool) {
    if prefix.is_empty()
        && let Some(default) = default_broker_prefix(argv, worktree, unit)
    {
        return (final_argv(&default, argv), true);
    }
    (final_argv(prefix, argv), !prefix.is_empty())
}

/// The exit code `scripts/heavy.py` returns when it could not even start the wrapped program.
/// Keep in step with `EXIT_SPAWN_FAILED` in `scripts/heavy.py`.
pub const BROKER_SPAWN_FAILED_EXIT: i32 = 71;
/// The line prefix `scripts/heavy.py` prints before that exit code. Keep in step with
/// `SPAWN_FAILED_MARKER` in `scripts/heavy.py`.
pub(super) const BROKER_SPAWN_FAILED_MARKER: &str = "heavy: spawn failed: ";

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

/// How long a broker may keep a unit queued before it admits it, in seconds. The unit timeout is
/// wall clock around the whole broker process and `scripts/heavy.py` prints no reliable line when
/// it admits the child (only a "waited ... for a free cargo target slot" note on one path), so the
/// clock cannot start at admission. Instead the broker's own maximum queue wait is added on top of
/// the timeout, so time spent queued never kills a unit. `heavy.py` waits `AGENT_WAIT_MAX_S`
/// (540) with `--agent` and `CALLER_WAIT_MAX_S` (3600) without; an explicit positive `--wait-max N`
/// or `--wait-max=N` in the prefix wins over both. `NUCLEOS_HEAVY_WAIT_MAX` is unknowable here, so a
/// prefix without `--agent` gets the larger one.
pub(super) fn broker_queue_wait_secs(prefix: &[String]) -> u64 {
    let explicit = prefix.iter().enumerate().find_map(|(i, word)| {
        let value = match word.strip_prefix("--wait-max=") {
            Some(value) => value,
            None if word == "--wait-max" => prefix.get(i + 1)?,
            None => return None,
        };
        value
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite() && *n > 0.0)
    });
    if let Some(secs) = explicit {
        return secs.ceil() as u64;
    }
    if prefix.iter().any(|word| word == "--agent") {
        540
    } else {
        3600
    }
}

/// True when `argv` runs the repository's gate script. `scripts/gates.sh` hands every cargo, go and
/// npm step to `scripts/heavy.py` itself (`heavy_run`, `hold-worktree`), so such a unit is behind the
/// broker without any prefix.
fn runs_gates_script(argv: &[String]) -> bool {
    argv.iter()
        .any(|word| word.replace('\\', "/").ends_with("scripts/gates.sh"))
}

/// How long a broker may keep this unit queued, in seconds; `None` when the unit does not run
/// behind a broker. Decided from the same facts [`unit_argv`] uses, per unit: the configured prefix,
/// else the default one for a cargo unit, else the gate script (which calls `heavy.py` without
/// `--agent`, hence the long wait).
pub(super) fn unit_broker_wait(
    prefix: &[String],
    argv: &[String],
    worktree: &Path,
    unit: i64,
) -> Option<u64> {
    if !prefix.is_empty() {
        return Some(broker_queue_wait_secs(prefix));
    }
    if let Some(default) = default_broker_prefix(argv, worktree, unit) {
        return Some(broker_queue_wait_secs(&default));
    }
    runs_gates_script(argv).then(|| broker_queue_wait_secs(&[]))
}

/// How many times in a row a unit whose broker gave up its queue wait (exit 75) goes back to the
/// queue before it is failed as before, so a program that itself exits 75 cannot loop forever.
pub const MAX_QUEUE_TIMEOUT_REQUEUES: u32 = 5;
