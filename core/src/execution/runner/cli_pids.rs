//! What the liveness sweep may ask the OS about a run: which process its CLI is, and when the
//! current attempt began.
//!
//! A missing `run_handles` entry does not mean the process is gone: the handle is the daemon's
//! bookkeeping for the driver TASK, the CLI is a child process. Silence is measured from the
//! current attempt, since a retry is a fresh CLI with a fresh, empty transcript.
//!
//! Process-global because the runner is spawned without `AppState`: it learns its run only from
//! the `NUCLEOS_RUN_ID` in the request's env.

use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

#[derive(Clone, Copy)]
struct Entry {
    attempt_started: DateTime<Utc>,
    pid: Option<u32>,
    /// The post-run gate, while the run's task is driving it. The CLI is dead by then and the
    /// transcript tail is silent, so this is the only sign of life the run gives.
    gate: Option<Gate>,
}

/// A post-run gate in flight. It carries no clock: a gate may wait in the broker queue for hours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gate {
    /// The `verify_requests` ticket a scoped gate waits on; `None` while the gate is the task's own
    /// child process, or is still being submitted.
    pub ticket: Option<i64>,
}

static ATTEMPTS: LazyLock<Mutex<HashMap<i64, Entry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn attempts() -> std::sync::MutexGuard<'static, HashMap<i64, Entry>> {
    ATTEMPTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// A new attempt of `run_id` starts now, with no CLI yet. Called where the attempt's transcript
/// buffer is published.
pub fn begin_attempt(run_id: i64) {
    attempts().insert(
        run_id,
        Entry {
            attempt_started: Utc::now(),
            pid: None,
            gate: None,
        },
    );
}

/// The run is over (or its task is gone): nothing is left to ask about.
pub fn forget(run_id: i64) {
    attempts().remove(&run_id);
}

/// When the current attempt of `run_id` began, if it is known.
pub fn attempt_started(run_id: i64) -> Option<DateTime<Utc>> {
    attempts().get(&run_id).map(|entry| entry.attempt_started)
}

/// The pid of `run_id`'s CLI, while it is running.
pub fn pid_of(run_id: i64) -> Option<u32> {
    attempts().get(&run_id).and_then(|entry| entry.pid)
}

/// The post-run gate of `run_id`, if its task is still driving one. Whether a ticket it names still
/// exists is the caller's to check.
pub fn gate_of(run_id: i64) -> Option<Gate> {
    attempts().get(&run_id).and_then(|entry| entry.gate)
}

/// Marks the post-run gate of `run_id` as running, until the guard drops (on every exit path,
/// including the task being aborted).
pub fn begin_gate(run_id: i64) -> GateInFlight {
    if let Some(entry) = attempts().get_mut(&run_id) {
        entry.gate = Some(Gate { ticket: None });
    }
    GateInFlight { run_id }
}

/// Names the ticket the gate of `run_id` now waits on, `None` once it waits on none. Does nothing
/// for a run with no gate marked.
pub fn set_gate_ticket(run_id: i64, ticket: Option<i64>) {
    if let Some(gate) = attempts()
        .get_mut(&run_id)
        .and_then(|entry| entry.gate.as_mut())
    {
        gate.ticket = ticket;
    }
}

pub struct GateInFlight {
    run_id: i64,
}

impl Drop for GateInFlight {
    fn drop(&mut self) {
        if let Some(entry) = attempts().get_mut(&self.run_id) {
            entry.gate = None;
        }
    }
}

/// Clears the pid when the CLI's attempt ends, and only if it is still this one's.
pub struct CliPid {
    run_id: i64,
    pid: u32,
}

impl Drop for CliPid {
    fn drop(&mut self) {
        if let Some(entry) = attempts().get_mut(&self.run_id)
            && entry.pid == Some(self.pid)
        {
            entry.pid = None;
        }
    }
}

/// Records `pid` as the CLI of the run `env` names. `None` for a request that names no run (a
/// conversation or a one-off call) or a spawn that gave no pid. Declare the guard AFTER the child so
/// it drops first, while the pid is still ours.
pub fn register(env: &[(String, String)], pid: Option<u32>) -> Option<CliPid> {
    let pid = pid?;
    let run_id = env
        .iter()
        .find(|(name, _)| name == "NUCLEOS_RUN_ID")?
        .1
        .parse::<i64>()
        .ok()?;
    // Only a run whose attempt was announced: an entry created here would have nobody to `forget`
    // it, and a conversation turn (which has a run id but no retry loop) would leak one.
    attempts().get_mut(&run_id)?.pid = Some(pid);
    Some(CliPid { run_id, pid })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(id: i64) -> Vec<(String, String)> {
        vec![("NUCLEOS_RUN_ID".to_string(), id.to_string())]
    }

    #[test]
    fn a_pid_lasts_exactly_as_long_as_its_guard() {
        begin_attempt(9100001);
        let guard = register(&env(9100001), Some(4242));
        assert_eq!(pid_of(9100001), Some(4242));
        drop(guard);
        assert_eq!(pid_of(9100001), None);
        assert!(attempt_started(9100001).is_some());
        forget(9100001);
        assert!(attempt_started(9100001).is_none());
    }

    #[test]
    fn a_gate_marker_lasts_exactly_as_long_as_its_guard() {
        begin_attempt(9100004);
        assert_eq!(gate_of(9100004), None);
        set_gate_ticket(9100004, Some(1));
        assert_eq!(gate_of(9100004), None);
        let guard = begin_gate(9100004);
        assert_eq!(gate_of(9100004), Some(Gate { ticket: None }));
        set_gate_ticket(9100004, Some(7));
        assert_eq!(gate_of(9100004), Some(Gate { ticket: Some(7) }));
        drop(guard);
        assert_eq!(gate_of(9100004), None);
        forget(9100004);
    }

    #[test]
    fn a_stale_guard_does_not_clear_its_successors_pid() {
        begin_attempt(9100002);
        let first = register(&env(9100002), Some(1));
        let second = register(&env(9100002), Some(2));
        drop(first);
        assert_eq!(pid_of(9100002), Some(2));
        drop(second);
        assert_eq!(pid_of(9100002), None);
        forget(9100002);
    }

    #[test]
    fn a_request_naming_no_run_registers_nothing() {
        assert!(register(&[], Some(7)).is_none());
        assert!(register(&env(9100003), Some(7)).is_none());
    }
}
