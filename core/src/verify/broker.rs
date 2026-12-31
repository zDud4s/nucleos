//! The heavy-command broker side of a verification unit: the argv prefix a unit runs behind and how
//! long the broker may keep it queued. The exit codes that are the broker's verdict live in
//! `verify/exit_status.rs`. Split out of `verify/exec.rs`; behaviour is unchanged.

use std::path::Path;

pub(super) use crate::verify::broker_slots::broker_free_slots;
use crate::verify::exec::weight_of;

/// The queue wait assumed for a broker with no explicit `--wait-max`: one day, effectively unbounded.
pub(super) const UNBOUNDED_QUEUE_WAIT_SECS: u64 = 86_400;

/// The argv that actually runs: the machine's broker, then the unit.
pub(super) fn final_argv(prefix: &[String], argv: &[String]) -> Vec<String> {
    prefix.iter().chain(argv.iter()).cloned().collect()
}

/// The broker a cargo unit runs behind when the machine configured no `broker_prefix`: the
/// worktree's own `scripts/heavy.py`. WHY: a test unit reaches the broker through `gates.sh`, but a
/// bare `cargo clippy`/`cargo check` unit has no such script, so with an empty prefix it would run
/// outside the broker's admission (RAM, cores, target slots) and never show in `heavy.py status`.
/// `None` when argv is not cargo or the worktree ships no broker (fail open).
pub(super) fn default_broker_prefix(
    argv: &[String],
    worktree: &Path,
    unit: i64,
) -> Option<Vec<String>> {
    default_broker_prefix_for(argv, worktree, unit, false)
}

/// [`default_broker_prefix`] for a unit of a VIP tree (`vip`): the broker is also given
/// `--prio -1`, so the unit jumps the queue.
pub(super) fn default_broker_prefix_for(
    argv: &[String],
    worktree: &Path,
    unit: i64,
    vip: bool,
) -> Option<Vec<String>> {
    if weight_of(argv, i64::MAX) != 2 || !worktree.join("scripts").join("heavy.py").is_file() {
        return None;
    }
    // WHY no `--wait-max`: a daemon unit has no tool-call limit, so the broker queue wait is not
    // capped here (`UNBOUNDED_QUEUE_WAIT_SECS`). `--agent` stays, it labels the job.
    Some(
        ["python", "scripts/heavy.py", "--agent"]
            .iter()
            .map(|word| (*word).to_owned())
            .chain([format!("verify-unit-{unit}")])
            .chain(
                vip.then(|| ["--prio".to_owned(), "-1".to_owned()])
                    .into_iter()
                    .flatten(),
            )
            .chain(["--".to_owned()])
            .collect(),
    )
}

/// The argv that runs a unit and whether it runs behind a broker: the configured prefix, else the
/// default one for a cargo unit ([`default_broker_prefix`]), so every cargo unit goes through it.
#[cfg(test)]
pub(super) fn unit_argv(
    prefix: &[String],
    argv: &[String],
    worktree: &Path,
    unit: i64,
) -> (Vec<String>, bool) {
    unit_argv_for(prefix, argv, worktree, unit, false)
}

/// [`unit_argv`] for a unit that may belong to a VIP tree: the default broker prefix carries
/// `--prio -1` then. A configured `broker_prefix` is the machine's own and is left untouched.
pub(super) fn unit_argv_for(
    prefix: &[String],
    argv: &[String],
    worktree: &Path,
    unit: i64,
    vip: bool,
) -> (Vec<String>, bool) {
    if prefix.is_empty()
        && let Some(default) = default_broker_prefix_for(argv, worktree, unit, vip)
    {
        return (final_argv(&default, argv), true);
    }
    (final_argv(prefix, argv), !prefix.is_empty())
}

/// How long a broker may keep a unit queued before it admits it, in seconds. The unit timeout is
/// wall clock around the whole broker process and `scripts/heavy.py` prints no reliable line when
/// it admits the child (only a "waited ... for a free cargo target slot" note on one path), so the
/// clock cannot start at admission. Instead the broker's own maximum queue wait is added on top of
/// the timeout, so time spent queued never kills a unit. An explicit positive `--wait-max N` or
/// `--wait-max=N` in the prefix wins; otherwise the wait is [`UNBOUNDED_QUEUE_WAIT_SECS`].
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
    UNBOUNDED_QUEUE_WAIT_SECS
}

/// True when `argv` runs the repository's gate script. `scripts/gates.sh` hands every cargo, go and
/// npm step to `scripts/heavy.py` itself (`heavy_run`, `hold-worktree`), so such a unit is behind the
/// broker without any prefix.
pub(super) fn runs_gates_script(argv: &[String]) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn broker_queue_wait_is_long_by_default() {
        assert_eq!(UNBOUNDED_QUEUE_WAIT_SECS, 86_400);
        // Agent, caller and an empty prefix (the gate script) all get the long allowance.
        let agent = strings(&["python", "heavy.py", "--agent", "x", "--"]);
        assert_eq!(broker_queue_wait_secs(&agent), UNBOUNDED_QUEUE_WAIT_SECS);
        let caller = strings(&["python", "heavy.py", "--"]);
        assert_eq!(broker_queue_wait_secs(&caller), UNBOUNDED_QUEUE_WAIT_SECS);
        assert_eq!(broker_queue_wait_secs(&[]), UNBOUNDED_QUEUE_WAIT_SECS);
        // An explicit positive cap still wins.
        let capped = strings(&["python", "heavy.py", "--wait-max", "1200", "--"]);
        assert_eq!(broker_queue_wait_secs(&capped), 1200);
        // The default broker prefix carries no `--wait-max`, so the broker waits unbounded.
        let wt = tempfile::tempdir().unwrap();
        std::fs::create_dir(wt.path().join("scripts")).unwrap();
        std::fs::write(wt.path().join("scripts/heavy.py"), "").unwrap();
        let unit = strings(&["cargo", "clippy"]);
        let prefix = default_broker_prefix(&unit, wt.path(), 3).unwrap();
        assert!(!prefix.iter().any(|word| word.starts_with("--wait-max")));
        assert_eq!(
            unit_broker_wait(&[], &unit, wt.path(), 3),
            Some(UNBOUNDED_QUEUE_WAIT_SECS)
        );
    }
}
