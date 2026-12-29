//! One poller per executor for the units `settle` waits on. Each tick reads every waited-on unit
//! in one batched query, instead of one query per unit per tick, which drained the pool when many
//! units were queued. The poller task lives only while somebody is waiting.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use sqlx::SqlitePool;
use tokio::sync::{Notify, oneshot};

use super::{SETTLE_POLL, poll_delay};
use crate::verify::runs::{self as verify_runs, State};

/// How one wait ended.
pub(super) enum Outcome {
    /// The unit is neither queued nor running.
    Finished(Arc<State>),
    /// The row is gone.
    Missing,
    /// Still unfinished after the waiter's limit.
    GaveUp,
}

struct Waiter {
    run_id: i64,
    since: Instant,
    limit: Duration,
    done: oneshot::Sender<Outcome>,
}

#[derive(Default)]
struct Waiting {
    waiters: HashMap<u64, Waiter>,
    next_key: u64,
    /// A poller task is running and will see new waiters.
    polling: bool,
}

#[derive(Default)]
pub(super) struct SettlePoller {
    waiting: Mutex<Waiting>,
    /// Wakes a sleeping poller when the set of waiters changed what its next tick should be.
    changed: Notify,
    /// Ticks that read the database.
    #[cfg(test)]
    reads: std::sync::atomic::AtomicU64,
}

/// Takes a waiter out when its future ends or is dropped, so none is left behind.
struct Registration<'a> {
    poller: &'a SettlePoller,
    key: u64,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        let mut waiting = self.poller.lock();
        if waiting.waiters.remove(&self.key).is_some() && waiting.waiters.is_empty() {
            self.poller.changed.notify_one();
        }
    }
}

impl SettlePoller {
    /// Short critical sections only; never held across an `.await`.
    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.waiting
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Waits until unit `run_id` is finished or gone, for at most about `limit`.
    pub(super) async fn wait(
        self: &Arc<Self>,
        pool: &SqlitePool,
        run_id: i64,
        limit: Duration,
    ) -> Outcome {
        let (done, outcome) = oneshot::channel();
        let (key, start) = {
            let mut waiting = self.lock();
            let key = waiting.next_key;
            waiting.next_key += 1;
            waiting.waiters.insert(
                key,
                Waiter {
                    run_id,
                    since: Instant::now(),
                    limit,
                    done,
                },
            );
            (key, !std::mem::replace(&mut waiting.polling, true))
        };
        let _registration = Registration { poller: self, key };
        if start {
            tokio::spawn(self.clone().run(pool.clone()));
        } else {
            self.changed.notify_one();
        }
        // The sender only drops unanswered if the poller's runtime is going away.
        outcome.await.unwrap_or(Outcome::Missing)
    }

    /// Ticks until nobody is waiting. The pace is that of the youngest waiter (`poll_delay`), and
    /// every tick reads all of them, so an older one is never read later than its own back-off.
    async fn run(self: Arc<Self>, pool: SqlitePool) {
        let mut last: Option<Instant> = None;
        loop {
            let delay = {
                let mut waiting = self.lock();
                let delay = waiting
                    .waiters
                    .values()
                    .map(|waiter| poll_delay(SETTLE_POLL, waiter.since.elapsed()))
                    .min();
                let Some(delay) = delay else {
                    waiting.polling = false;
                    return;
                };
                delay
            };
            let pause = last.map_or(Duration::ZERO, |last| delay.saturating_sub(last.elapsed()));
            if !pause.is_zero() {
                tokio::select! {
                    () = tokio::time::sleep(pause) => {}
                    // A younger waiter shortens the pause, the last one leaving ends the task.
                    () = self.changed.notified() => continue,
                }
            }
            self.tick(&pool).await;
            last = Some(Instant::now());
        }
    }

    /// One read for everyone waiting, then an answer to each waiter it settles. A waiter that
    /// registers during the read is left for the next tick.
    async fn tick(&self, pool: &SqlitePool) {
        let asked: Vec<(u64, i64)> = self
            .lock()
            .waiters
            .iter()
            .map(|(key, waiter)| (*key, waiter.run_id))
            .collect();
        let ids: Vec<i64> = asked
            .iter()
            .map(|(_, run_id)| *run_id)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        #[cfg(test)]
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Shared, because two requests may wait on the same joined unit.
        let read: Option<HashMap<i64, Arc<State>>> = match verify_runs::get_many(pool, &ids).await {
            Ok(states) => Some(
                states
                    .into_iter()
                    .map(|(id, state)| (id, Arc::new(state)))
                    .collect(),
            ),
            Err(error) => {
                // Transient (a busy database): keep waiting rather than drop a green.
                tracing::warn!(%error, units = ids.len(), "verify: cannot read the waited units");
                None
            }
        };
        let mut waiting = self.lock();
        for (key, run_id) in asked {
            let Some(waiter) = waiting.waiters.get(&key) else {
                continue;
            };
            let finished = match &read {
                Some(states) => match states.get(&run_id) {
                    None => Some(Outcome::Missing),
                    Some(state)
                        if state.status != verify_runs::STATUS_QUEUED
                            && state.status != verify_runs::STATUS_RUNNING =>
                    {
                        Some(Outcome::Finished(state.clone()))
                    }
                    Some(_) => None,
                },
                None => None,
            };
            let outcome = finished
                .or_else(|| (waiter.since.elapsed() >= waiter.limit).then_some(Outcome::GaveUp));
            if let Some(outcome) = outcome
                && let Some(waiter) = waiting.waiters.remove(&key)
            {
                // A waiter dropped meanwhile has nothing to be told.
                let _ = waiter.done.send(outcome);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    use super::*;
    use crate::config::VerifyConfig;
    use crate::verify::exec::Executor;
    use crate::verify::runs::Request;

    const LIMIT: Duration = Duration::from_secs(3600);

    async fn test_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(":memory:")
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    /// Queues `count` distinct units; no worker loop runs, so they stay queued.
    async fn queued_units(executor: &Executor, count: usize) -> Vec<i64> {
        let mut ids = Vec::new();
        for n in 0..count {
            let request = Request {
                project_id: Some("proj".to_owned()),
                worktree: "worktree".to_owned(),
                scope: verify_runs::SCOPE_FULL.to_owned(),
                origin: verify_runs::ORIGIN_RUN.to_owned(),
                origin_id: Some(1),
                requested_by: "agent".to_owned(),
                group_name: Some("core".to_owned()),
                kind: Some("test".to_owned()),
                argv: vec!["git".to_owned(), n.to_string()],
                fingerprint: None,
                priority: verify_runs::PRIORITY_INTERACTIVE,
                weight: 1,
                timeout_ms: 0,
            };
            ids.push(executor.submit(request).await.unwrap().id);
        }
        ids
    }

    fn waiting_on(poller: &SettlePoller) -> usize {
        poller.lock().waiters.len()
    }

    async fn outcome_of(task: tokio::task::JoinHandle<Outcome>) -> Outcome {
        tokio::time::timeout(Duration::from_secs(60), task)
            .await
            .expect("the wait did not end")
            .unwrap()
    }

    fn spawn_wait(
        poller: &Arc<SettlePoller>,
        pool: &SqlitePool,
        run_id: i64,
        limit: Duration,
    ) -> tokio::task::JoinHandle<Outcome> {
        let (poller, pool) = (poller.clone(), pool.clone());
        tokio::spawn(async move { poller.wait(&pool, run_id, limit).await })
    }

    #[tokio::test]
    async fn many_waiting_units_cost_one_read_per_tick() {
        let pool = test_pool().await;
        let executor = Executor::new(pool.clone(), VerifyConfig::default(), None);
        let ids = queued_units(&executor, 40).await;
        let poller = Arc::new(SettlePoller::default());
        let started = Instant::now();
        let waits: Vec<_> = ids
            .iter()
            .map(|id| spawn_wait(&poller, &pool, *id, LIMIT))
            .collect();

        tokio::time::sleep(SETTLE_POLL * 3).await;
        let reads = poller.reads.load(Ordering::Relaxed);
        let ticks = started.elapsed().as_millis() / SETTLE_POLL.as_millis();
        assert!(reads >= 1, "nothing was read");
        assert!(
            u128::from(reads) <= ticks + 2,
            "{reads} reads in {ticks} ticks for 40 units"
        );
        assert_eq!(waiting_on(&poller), 40);

        sqlx::query("UPDATE verify_runs SET status = ?")
            .bind(verify_runs::STATUS_PASSED)
            .execute(&pool)
            .await
            .unwrap();
        for (id, wait) in ids.into_iter().zip(waits) {
            match outcome_of(wait).await {
                Outcome::Finished(state) => {
                    assert_eq!(state.id, id);
                    assert_eq!(state.status, verify_runs::STATUS_PASSED);
                }
                _ => panic!("unit {id} did not end finished"),
            }
        }
        assert_eq!(waiting_on(&poller), 0);
    }

    #[tokio::test]
    async fn a_missing_row_and_a_spent_limit_end_the_wait() {
        let pool = test_pool().await;
        let executor = Executor::new(pool.clone(), VerifyConfig::default(), None);
        let id = queued_units(&executor, 1).await[0];
        let poller = Arc::new(SettlePoller::default());

        let missing = spawn_wait(&poller, &pool, id + 1000, LIMIT);
        let spent = spawn_wait(&poller, &pool, id, Duration::ZERO);

        assert!(matches!(outcome_of(missing).await, Outcome::Missing));
        assert!(matches!(outcome_of(spent).await, Outcome::GaveUp));
        assert_eq!(waiting_on(&poller), 0);
    }

    #[tokio::test]
    async fn a_dropped_waiter_leaves_no_entry() {
        let pool = test_pool().await;
        let executor = Executor::new(pool.clone(), VerifyConfig::default(), None);
        let id = queued_units(&executor, 1).await[0];
        let poller = Arc::new(SettlePoller::default());

        let wait = spawn_wait(&poller, &pool, id, LIMIT);
        while waiting_on(&poller) == 0 {
            tokio::task::yield_now().await;
        }
        wait.abort();
        let _ = wait.await;

        assert_eq!(waiting_on(&poller), 0);
    }
}
