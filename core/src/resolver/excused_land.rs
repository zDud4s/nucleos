//! A resolution whose last gate was excused is not landed on that excuse alone.
//!
//! `inherited::judged_excused` turns a red gate into a pass when the parents were already red. That
//! is fair for deciding whether the resolution is to blame, but it is not a green gate at the head
//! being landed. So for the runs whose gate was excused (and only those: the queue itself is
//! untouched) the land waits for one more run of the real, unexcused gate at that head: green lands,
//! red is a refusal that says the land was not excused.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use super::gate_retry::{GateRequest, GateRunner, excerpt};
use crate::gate::GateOutcome;

/// The runs whose latest gate verdict was an excused pass. Shared by the retries that produce it.
#[derive(Clone, Default)]
pub(super) struct Excused(Arc<Mutex<HashSet<i64>>>);

impl Excused {
    pub(super) fn mark(&self, run_id: i64) {
        if let Ok(mut set) = self.0.lock() {
            set.insert(run_id);
        }
    }

    pub(super) fn contains(&self, run_id: i64) -> bool {
        self.0.lock().is_ok_and(|set| set.contains(&run_id))
    }
}

/// Where the unexcused gate at one (request, head) stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Confirm {
    Pending,
    /// Green at this head: the land may go on.
    Green,
    /// Not green; carries why.
    Red(String),
}

enum Slot {
    Running(tokio::task::JoinHandle<GateOutcome>),
    Done(Confirm),
}

/// The unexcused gate runs of excused resolutions, one per (request, head).
#[derive(Default)]
pub(super) struct Confirms {
    slots: HashMap<(i64, String), Slot>,
}

impl Confirms {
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

    /// Starts the real gate at the head the first time it is asked and reports on it afterwards.
    pub(super) async fn check(
        &mut self,
        key: (i64, String),
        request: GateRequest,
        runner: &GateRunner,
    ) -> Confirm {
        let verdict = match self.slots.remove(&key) {
            None => {
                let running = tokio::spawn(runner(request));
                self.slots.insert(key, Slot::Running(running));
                return Confirm::Pending;
            }
            Some(Slot::Done(verdict)) => verdict,
            Some(Slot::Running(running)) if !running.is_finished() => {
                self.slots.insert(key, Slot::Running(running));
                return Confirm::Pending;
            }
            Some(Slot::Running(running)) => match running.await {
                Ok(GateOutcome::Passed) => Confirm::Green,
                Ok(GateOutcome::Failed { exit_code, output }) => {
                    Confirm::Red(format!("exit {exit_code}: {}", excerpt(&output)))
                }
                Ok(GateOutcome::Errored { reason }) => Confirm::Red(excerpt(&reason)),
                Err(error) => Confirm::Red(format!("the gate task died: {error}")),
            },
        };
        self.slots.insert(key, Slot::Done(verdict.clone()));
        verdict
    }
}

/// The announcement for an excused resolution whose real gate at the head is not green.
pub(super) fn refusal(project: &str, branch: &str, head: &str, why: &str) -> String {
    format!(
        "{project}'s conflict resolution on {branch} at {head} passed its gate only by excuse (red \
         on its merge parents); the gate at this head is not green ({why}), so the land was not \
         excused: it was not handed to the queue and needs a person"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> GateRequest {
        GateRequest {
            pool: sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap(),
            project_id: "p".to_owned(),
            run_id: 1,
            worktree: std::path::PathBuf::from("."),
        }
    }

    fn runner(outcome: fn() -> GateOutcome) -> GateRunner {
        Arc::new(move |_| Box::pin(async move { outcome() }))
    }

    async fn settled(confirms: &mut Confirms, runner: &GateRunner) -> Confirm {
        let key = (1_i64, "abcd".to_owned());
        for _ in 0..200 {
            match confirms.check(key.clone(), request(), runner).await {
                Confirm::Pending => tokio::task::yield_now().await,
                done => return done,
            }
        }
        Confirm::Pending
    }

    #[tokio::test]
    async fn an_excused_run_whose_gate_at_head_is_red_is_not_landed() {
        let red = runner(|| GateOutcome::Failed {
            exit_code: 1,
            output: "test t ... FAILED".to_owned(),
        });
        let verdict = settled(&mut Confirms::default(), &red).await;
        assert!(matches!(verdict, Confirm::Red(_)), "{verdict:?}");
    }

    #[tokio::test]
    async fn an_excused_run_with_a_green_gate_at_head_is_landed() {
        let green = runner(|| GateOutcome::Passed);
        assert_eq!(
            settled(&mut Confirms::default(), &green).await,
            Confirm::Green
        );
    }

    #[tokio::test]
    async fn an_unmeasured_gate_is_not_green() {
        let errored = runner(|| GateOutcome::Errored {
            reason: "no gate".to_owned(),
        });
        let verdict = settled(&mut Confirms::default(), &errored).await;
        assert!(matches!(verdict, Confirm::Red(_)), "{verdict:?}");
    }

    #[test]
    fn only_marked_runs_are_excused() {
        let excused = Excused::default();
        excused.mark(4);
        assert!(excused.contains(4));
        assert!(!excused.contains(5));
    }
}
