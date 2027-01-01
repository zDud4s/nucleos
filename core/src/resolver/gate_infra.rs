//! Gate-only retries of a resolution whose gate hit an infrastructure error.
//!
//! A resolution run whose gate `errored` because the machine was busy (the scope verification did
//! not finish in time, the gate command timed out, a gate script differed from the project root's)
//! says nothing about the merge the agent committed. Releasing the attempt and launching a FRESH
//! resolver agent redoes finished work to re-measure it. Here only the GATE runs again, on the same
//! worktree at the same head:
//!
//! - **No release, no new agent, no attempt spent.** `release_unfinished` leaves such a run alone
//!   (`is_infra_reason`), so `resolution_attempts` (`MAX_RESOLUTION_ATTEMPTS`) never moves.
//! - **Backoff.** After each errored re-run the next one waits `delay(n)`, doubling from
//!   `BACKOFF_BASE` up to `BACKOFF_CAP`, so a saturated heavy queue is given time to drain instead
//!   of being fed another full gate at once.
//! - **Bounded.** `MAX_GATE_INFRA_RETRIES` re-runs per (request, head), counted durably in the
//!   backoff store (kind `resolver`, key `gate-infra/<request>/<head>`), so a restart neither resets
//!   nor extends the bound. A green re-run lands the resolution; a red one is a real verdict and is
//!   refused; exhausted retries are escalated with an announcement that names the infrastructure
//!   reason, once (`announce_once` dedupes it durably).
//!
//! Not done: a higher priority in the heavy broker queue. The broker (`scripts/heavy.py`) takes its
//! priority from the request's weight and arrival, and no option reaches it from the gate command
//! the daemon runs; that is a change in `scripts/` and `sandbox/`, outside this module.

use std::collections::HashMap;

use chrono::{DateTime, Utc};

use super::gate_retry::{GateRequest, GateRunner, excerpt};
use crate::backoff_store::{self, KIND_RESOLVER};
use crate::gate::GateOutcome;

/// Gate-only re-runs one (request, head) is given after its run's own errored gate.
pub(super) const MAX_GATE_INFRA_RETRIES: u32 = 4;

/// Wait before the first re-run; doubled for each one after it.
const BACKOFF_BASE: chrono::Duration = chrono::Duration::seconds(30);

/// The longest wait between two re-runs.
const BACKOFF_CAP: chrono::Duration = chrono::Duration::seconds(600);

/// Words of an errored gate's reason that name infrastructure, not the merge: the scope
/// verification did not finish its units, the gate command hit its timeout, or a gate
/// script in the worktree differs from the project root's, or the database was starved (pool
/// timeout, locked file). Compared in lower case.
const INFRA_MARKERS: [&str; 5] = [
    "did not finish in time",
    "gate command timed out",
    "differs from the project root",
    "pool timed out",
    "database is locked",
];

/// Whether `output` carries a diagnostic from a unit that ran to a real failure: a rustc or clippy
/// error (`error[E0425]`, `error: ...`), a panic, or a failed test. A cargo "could not compile"
/// wrapper line alone is not one.
fn shows_real_failure(output: &str) -> bool {
    output.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with("error[")
            || line.contains("panicked at")
            || line.contains("FAILED")
            || (line.starts_with("error:")
                && !line.contains("could not compile")
                && !line.contains("process didn't exit successfully"))
    })
}

/// Whether an errored gate's stored reason (`runs.gate_output`) is one of the infrastructure errors
/// that a gate-only re-run can cure. Anything else (an unreadable configuration, no gate command)
/// keeps the older handling.
pub(super) fn is_infra_reason(reason: Option<&str>) -> bool {
    let Some(reason) = reason else {
        return false;
    };
    // A unit that finished with a real failure is the merge's verdict, whatever else timed out
    // beside it: the gate must not be treated as infrastructure and retried or landed.
    if shows_real_failure(reason) {
        return false;
    }
    let reason = reason.to_lowercase();
    INFRA_MARKERS.iter().any(|marker| reason.contains(marker))
}

/// Whether a finished run's gate is an infrastructure error: `errored` with such a reason.
pub(super) fn is_infra_gate(gate_status: &str, gate_output: Option<&str>) -> bool {
    gate_status == "errored" && is_infra_reason(gate_output)
}

/// The wait after the `n`-th errored re-run (`n >= 1`): 30s, 60s, 120s, ... capped.
pub(super) fn delay(n: u32) -> chrono::Duration {
    let doublings = n.saturating_sub(1).min(16);
    let wait = BACKOFF_BASE * (1_i32 << doublings);
    wait.min(BACKOFF_CAP)
}

/// Where the gate-only retries of one (request, head) stand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Infra {
    /// A re-run is in flight: look again next tick.
    Pending,
    /// The next re-run is waiting out its backoff.
    Waiting,
    /// The gate is green: the resolution may go to the queue.
    Passed,
    /// The gate ran and is red: a real verdict; carries what failed.
    Failed(String),
    /// No re-run could measure the gate; carries the last infrastructure reason.
    Exhausted(String),
}

enum Slot {
    Running(tokio::task::JoinHandle<GateOutcome>),
    Done(Infra),
}

/// The in-flight and settled gate-only retries, per (request, head). Empty after a restart: the
/// count of re-runs already made is in the backoff store.
#[derive(Default)]
pub(super) struct InfraRetries {
    slots: HashMap<(i64, String), Slot>,
    /// The runs whose gate was passed by excuse, here or in `gate_retry`.
    pub(super) excused: super::excused_land::Excused,
}

impl InfraRetries {
    /// Aborts the gates still running for requests not in `pending`.
    pub(super) fn abort_unwanted(&mut self, pending: &[i64]) {
        self.slots.retain(|key, slot| match slot {
            Slot::Running(running) if !pending.contains(&key.0) => {
                running.abort();
                false
            }
            _ => true,
        });
    }
}

fn store_key(key: &(i64, String)) -> String {
    format!("gate-infra/{}/{}", key.0, key.1)
}

async fn stored(
    pool: &sqlx::SqlitePool,
    key: &(i64, String),
) -> Option<backoff_store::BackoffState> {
    match backoff_store::get(pool, KIND_RESOLVER, &store_key(key)).await {
        Ok(state) => state,
        Err(error) => {
            tracing::warn!(%error, request = key.0, "could not read a gate-infra retry count");
            None
        }
    }
}

async fn note_rerun(
    pool: &sqlx::SqlitePool,
    key: &(i64, String),
    attempts: u32,
    next: DateTime<Utc>,
) {
    if let Err(error) =
        backoff_store::record_failure(pool, KIND_RESOLVER, &store_key(key), attempts, next).await
    {
        tracing::warn!(%error, request = key.0, "could not record a gate-infra retry count");
    }
}

impl InfraRetries {
    /// One tick's look at the gate-only retries of `key`: starts the next re-run when its backoff
    /// has passed, reads a finished one, and never starts more than `MAX_GATE_INFRA_RETRIES`.
    /// `first_reason` is the errored gate's own reason, quoted if the retries are spent.
    pub(super) async fn step(
        &mut self,
        key: (i64, String),
        request: GateRequest,
        runner: &GateRunner,
        first_reason: &str,
        now: DateTime<Utc>,
    ) -> Infra {
        match self.slots.remove(&key) {
            Some(Slot::Done(verdict)) => {
                self.slots.insert(key, Slot::Done(verdict.clone()));
                verdict
            }
            Some(Slot::Running(running)) if !running.is_finished() => {
                self.slots.insert(key, Slot::Running(running));
                Infra::Pending
            }
            Some(Slot::Running(running)) => {
                let outcome = match running.await {
                    Ok(outcome) => outcome,
                    Err(error) => GateOutcome::Errored {
                        reason: format!("the gate re-run task died: {error}"),
                    },
                };
                let made = stored(&request.pool, &key)
                    .await
                    .map_or(0, |state| state.attempts)
                    .saturating_add(1);
                note_rerun(&request.pool, &key, made, now + delay(made)).await;
                let verdict = match outcome {
                    GateOutcome::Passed => Infra::Passed,
                    GateOutcome::Failed { exit_code, output } => {
                        Infra::Failed(format!("exit {exit_code}: {}", excerpt(&output)))
                    }
                    // Still infrastructure and retries left: wait out the backoff, then go again.
                    GateOutcome::Errored { reason }
                        if is_infra_reason(Some(&reason)) && made < MAX_GATE_INFRA_RETRIES =>
                    {
                        return Infra::Waiting;
                    }
                    GateOutcome::Errored { reason } => Infra::Exhausted(excerpt(&reason)),
                };
                self.slots.insert(key, Slot::Done(verdict.clone()));
                verdict
            }
            None => {
                let state = stored(&request.pool, &key).await;
                if state.is_some_and(|state| state.attempts >= MAX_GATE_INFRA_RETRIES) {
                    let verdict = Infra::Exhausted(excerpt(first_reason));
                    self.slots.insert(key, Slot::Done(verdict.clone()));
                    return verdict;
                }
                if state.is_some_and(|state| state.backing_off(now)) {
                    return Infra::Waiting;
                }
                // `judged`: a red that every parent already has is not the resolution's.
                let running = tokio::spawn(super::parent_red::judged_recorded(
                    runner.clone(),
                    request,
                    self.excused.clone(),
                ));
                self.slots.insert(key, Slot::Running(running));
                Infra::Pending
            }
        }
    }
}

/// What `land_finished_with` does with a resolution whose gate errored on infrastructure.
pub(super) enum Next {
    /// Not yet: a re-run is in flight or waiting out its backoff.
    Wait,
    /// The gate is green: go on to the queue.
    Land,
    /// Not handed to the queue; carries the announcement.
    Refuse(String),
}

impl InfraRetries {
    /// `step` read as the resolver's decision. `named` is (project, branch, short head).
    pub(super) async fn next(
        &mut self,
        key: (i64, String),
        request: GateRequest,
        runner: &GateRunner,
        reason: &str,
        named: (&str, &str, &str),
    ) -> Next {
        let (project, branch, head) = named;
        match self.step(key, request, runner, reason, Utc::now()).await {
            Infra::Pending | Infra::Waiting => Next::Wait,
            Infra::Passed => Next::Land,
            Infra::Failed(why) => Next::Refuse(failed_summary(project, branch, head, &why)),
            Infra::Exhausted(why) => Next::Refuse(exhausted_summary(project, branch, head, &why)),
        }
    }
}

/// The announcement for a resolution whose gate-only retries could not measure the gate.
pub(super) fn exhausted_summary(project: &str, branch: &str, head: &str, reason: &str) -> String {
    format!(
        "{project}'s conflict resolution on {branch} at {head} was resolved and committed by the \
         resolver, but its gate could not be measured: infrastructure kept failing ({reason}) \
         through {MAX_GATE_INFRA_RETRIES} gate-only retries, with no new resolver attempt spent; \
         it was not handed to the queue and needs a person"
    )
}

/// The announcement for a resolution whose gate, re-run after an infrastructure error, was red.
pub(super) fn failed_summary(project: &str, branch: &str, head: &str, why: &str) -> String {
    format!(
        "{project}'s conflict resolution on {branch} at {head} was resolved and committed by the \
         resolver; its gate hit an infrastructure error, and the gate-only re-run failed ({why}); \
         it was not handed to the queue and needs a person"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn request(pool: &sqlx::SqlitePool) -> GateRequest {
        GateRequest {
            pool: pool.clone(),
            project_id: "p".to_owned(),
            run_id: 1,
            worktree: std::path::PathBuf::from("."),
        }
    }

    #[derive(Clone, Copy)]
    enum Kind {
        Green,
        Infra,
        Red,
    }

    fn outcome(kind: Kind) -> GateOutcome {
        match kind {
            Kind::Green => GateOutcome::Passed,
            Kind::Infra => GateOutcome::Errored {
                reason: "scope verification did not finish in time (3 of 9 units still queued)"
                    .to_owned(),
            },
            Kind::Red => GateOutcome::Failed {
                exit_code: 101,
                output: "test t ... FAILED".to_owned(),
            },
        }
    }

    /// A runner answering `kinds` in order (the last one repeats) and counting its runs.
    fn runner(kinds: Vec<Kind>) -> (GateRunner, Arc<AtomicUsize>) {
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = runs.clone();
        let runner: GateRunner = Arc::new(move |_| {
            let nth = counted.fetch_add(1, Ordering::SeqCst);
            let result = outcome(kinds[nth.min(kinds.len() - 1)]);
            Box::pin(async move { result })
        });
        (runner, runs)
    }

    /// Steps until the in-flight re-run is read, returning the verdict that is not `Pending`.
    async fn settle(
        retries: &mut InfraRetries,
        pool: &sqlx::SqlitePool,
        key: &(i64, String),
        runner: &GateRunner,
        now: DateTime<Utc>,
    ) -> Infra {
        loop {
            match retries
                .step(key.clone(), request(pool), runner, "first", now)
                .await
            {
                Infra::Pending => tokio::task::yield_now().await,
                done => return done,
            }
        }
    }

    #[test]
    fn the_three_measured_infrastructure_errors_are_recognised() {
        for reason in [
            "scope verification did not finish in time (25 of 40 units still queued)",
            "gate command timed out after 2700s",
            "gate script `scripts/gates.sh` differs from the project root's (compared against x)",
        ] {
            assert!(is_infra_reason(Some(reason)), "{reason}");
            assert!(is_infra_gate("errored", Some(reason)), "{reason}");
            assert!(!is_infra_gate("failed", Some(reason)), "{reason}");
        }
        assert!(!is_infra_reason(None));
        assert!(!is_infra_reason(Some(
            "gate configuration is unreadable: x"
        )));
        assert!(!is_infra_reason(Some(
            "the project has no gate command configured"
        )));
    }

    #[test]
    fn a_timed_out_unit_beside_a_real_compile_failure_is_not_infrastructure() {
        let timeout = "scope verification did not finish in time (1 of 3 units still queued)";
        for failure in [
            "error[E0425]: cannot find value `x` in this scope\n --> src/stalled.rs:59:5",
            "error: this could be rewritten (clippy::needless_return)\n --> src/stalled.rs:59:5",
            "test stalled::t ... FAILED",
            "thread 'x' panicked at src/lib.rs:1",
        ] {
            let output = format!("{timeout}\n== verify-24118 (clippy) ==\n{failure}");
            assert!(!is_infra_reason(Some(&output)), "{output}");
            assert!(!is_infra_gate("errored", Some(&output)), "{output}");
        }
    }

    #[test]
    fn a_pure_timeout_with_only_a_cargo_wrapper_line_is_still_infrastructure() {
        let output = "gate command timed out after 2700s\nerror: could not compile `x` (lib)";
        assert!(is_infra_gate("errored", Some(output)));
        assert!(is_infra_gate(
            "errored",
            Some("scope verification did not finish in time (3 of 9 units still queued)")
        ));
    }

    #[test]
    fn a_pool_timeout_is_infrastructure() {
        let reason = "could not read scope verification ticket 9577: pool timed out while waiting for an open connection";
        assert!(is_infra_reason(Some(reason)));
        assert!(is_infra_gate("errored", Some(reason)));
    }

    #[test]
    fn a_locked_database_is_infrastructure() {
        let reason = "could not read scope verification ticket 9577: database is locked";
        assert!(is_infra_reason(Some(reason)));
        assert!(is_infra_gate("errored", Some(reason)));
    }

    #[test]
    fn the_backoff_doubles_and_is_capped() {
        assert_eq!(delay(1), chrono::Duration::seconds(30));
        assert_eq!(delay(2), chrono::Duration::seconds(60));
        assert_eq!(delay(3), chrono::Duration::seconds(120));
        assert_eq!(delay(30), BACKOFF_CAP);
    }

    #[tokio::test]
    async fn a_green_rerun_passes_and_is_not_run_again() {
        let pool = crate::testdb::fresh_shared_pool().await;
        let key = (1_i64, "abcd".to_owned());
        let (runner, runs) = runner(vec![Kind::Green]);
        let mut retries = InfraRetries::default();
        let now = Utc::now();
        assert_eq!(
            settle(&mut retries, &pool, &key, &runner, now).await,
            Infra::Passed
        );
        assert_eq!(
            settle(&mut retries, &pool, &key, &runner, now).await,
            Infra::Passed
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_errored_rerun_waits_out_its_backoff_before_the_next() {
        let pool = crate::testdb::fresh_shared_pool().await;
        let key = (1_i64, "abcd".to_owned());
        let (runner, runs) = runner(vec![Kind::Infra, Kind::Green]);
        let mut retries = InfraRetries::default();
        let now = Utc::now();
        assert_eq!(
            settle(&mut retries, &pool, &key, &runner, now).await,
            Infra::Waiting
        );
        // Inside the backoff nothing runs.
        let soon = now + chrono::Duration::seconds(5);
        assert_eq!(
            settle(&mut retries, &pool, &key, &runner, soon).await,
            Infra::Waiting
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        // After it, the gate (only the gate) runs again.
        let later = now + delay(1) + chrono::Duration::seconds(1);
        assert_eq!(
            settle(&mut retries, &pool, &key, &runner, later).await,
            Infra::Passed
        );
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_red_rerun_is_a_verdict_and_ends_the_retries() {
        let pool = crate::testdb::fresh_shared_pool().await;
        let key = (1_i64, "abcd".to_owned());
        let (runner, runs) = runner(vec![Kind::Infra, Kind::Red]);
        let mut retries = InfraRetries::default();
        let mut now = Utc::now();
        assert_eq!(
            settle(&mut retries, &pool, &key, &runner, now).await,
            Infra::Waiting
        );
        now += delay(1) + chrono::Duration::seconds(1);
        let verdict = settle(&mut retries, &pool, &key, &runner, now).await;
        assert!(
            matches!(&verdict, Infra::Failed(why) if why.contains("test t")),
            "{verdict:?}"
        );
        now += chrono::Duration::hours(1);
        assert_eq!(
            settle(&mut retries, &pool, &key, &runner, now).await,
            verdict
        );
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn the_retries_are_bounded_and_exhaustion_names_the_infrastructure_reason() {
        let pool = crate::testdb::fresh_shared_pool().await;
        let key = (1_i64, "abcd".to_owned());
        let (runner, runs) = runner(vec![Kind::Infra]);
        let mut retries = InfraRetries::default();
        let mut now = Utc::now();
        let mut last = Infra::Pending;
        for _ in 0..(MAX_GATE_INFRA_RETRIES + 3) {
            last = settle(&mut retries, &pool, &key, &runner, now).await;
            now += chrono::Duration::hours(1);
        }
        assert!(
            matches!(&last, Infra::Exhausted(why) if why.contains("did not finish in time")),
            "{last:?}"
        );
        assert_eq!(runs.load(Ordering::SeqCst), MAX_GATE_INFRA_RETRIES as usize);
    }

    #[tokio::test]
    async fn the_count_survives_a_restart() {
        let pool = crate::testdb::fresh_shared_pool().await;
        let key = (1_i64, "abcd".to_owned());
        let now = Utc::now();
        note_rerun(&pool, &key, MAX_GATE_INFRA_RETRIES, now).await;
        let (runner, runs) = runner(vec![Kind::Green]);
        let mut fresh = InfraRetries::default();
        let verdict = settle(
            &mut fresh,
            &pool,
            &key,
            &runner,
            now + chrono::Duration::hours(1),
        )
        .await;
        assert_eq!(verdict, Infra::Exhausted("first".to_owned()));
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_announcements_say_why_and_that_no_attempt_was_spent() {
        let text = exhausted_summary(
            "p",
            "b",
            "abcd1234",
            "scope verification did not finish in time",
        );
        assert!(text.contains("infrastructure"), "{text}");
        assert!(text.contains("did not finish in time"), "{text}");
        assert!(text.contains("no new resolver attempt"), "{text}");
        assert!(
            failed_summary("p", "b", "abcd1234", "exit 1: x").contains("gate-only re-run failed")
        );
    }
}
