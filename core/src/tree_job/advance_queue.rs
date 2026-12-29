//! Advancing one tree job as soon as something it waits for happens, instead of at the next sweep.
//!
//! A run of a tree node ending ([`run_ended`]), a gate verdict ([`enqueue`]) and a VCS request of a
//! branch settling ([`vcs_ended`]) each hand the job's id to the consumer ([`spawn_consumer`]),
//! which runs one driver pass over that job alone. The sweep stays as the backstop: the channel is
//! bounded, and an event that does not fit, or that nobody hears, is only late by one tick.
//!
//! The sweep and the consumer can reach the same job at once, so the whole of a pass, including the
//! steps after the job's own lock is released, runs under [`advance_lock`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use sqlx::SqlitePool;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::task::{JoinHandle, JoinSet};

use crate::state::AppState;
use crate::tree_job::model::JOB_TERMINAL_STATE;
use crate::tree_job::{pause, stalled, store};

/// Events the consumer has not read yet; past this the oldest are dropped.
const CAPACITY: usize = 1024;

/// A job's pass longer than this is logged with the time each phase took.
const SLOW_PASS: Duration = Duration::from_secs(5);

fn events() -> &'static broadcast::Sender<String> {
    static EVENTS: OnceLock<broadcast::Sender<String>> = OnceLock::new();
    EVENTS.get_or_init(|| broadcast::channel(CAPACITY).0)
}

/// The lock one whole driver pass over `job_id` holds. It is not the job's lock (`job_lock`), which
/// steps inside the pass take themselves: take this one first, never while holding that one.
pub(crate) fn advance_lock(job_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    type Locks = HashMap<String, Arc<tokio::sync::Mutex<()>>>;
    static LOCKS: OnceLock<StdMutex<Locks>> = OnceLock::new();
    LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(job_id.to_owned())
        .or_default()
        .clone()
}

/// Asks the consumer for one more pass over the job. Never blocks.
pub(crate) fn enqueue(job_id: &str) {
    // No consumer (a test, or boot not finished): the sweep advances the job.
    let _ = events().send(job_id.to_owned());
}

/// Enqueues the tree job of the node this run was working, if it was working one. The lookup runs
/// in its own task: the callers finish a run, and must not gain a point where they can be dropped.
pub(crate) fn run_ended(pool: &SqlitePool, run_id: i64) {
    let pool = pool.clone();
    tokio::spawn(async move { enqueue_run(&pool, run_id).await });
}

async fn enqueue_run(pool: &SqlitePool, run_id: i64) {
    let jobs: Result<Vec<String>, sqlx::Error> = sqlx::query_scalar(
        "SELECT tree_job_id FROM work_nodes WHERE run_id = ? AND tree_job_id IS NOT NULL \
         UNION \
         SELECT n.tree_job_id FROM work_node_runs r JOIN work_nodes n ON n.id = r.node_id \
         WHERE r.run_id = ? AND n.tree_job_id IS NOT NULL",
    )
    .bind(run_id.to_string())
    .bind(run_id)
    .fetch_all(pool)
    .await;
    match jobs {
        Ok(jobs) => jobs.iter().for_each(|job| enqueue(job)),
        Err(error) => tracing::warn!(run_id, %error, "could not find the tree job of an ended run"),
    }
}

/// Enqueues the tree job of a node, if it belongs to one.
pub(crate) async fn node_settled(pool: &SqlitePool, node_id: &str) {
    let job: Result<Option<Option<String>>, sqlx::Error> =
        sqlx::query_scalar("SELECT tree_job_id FROM work_nodes WHERE id = ?")
            .bind(node_id)
            .fetch_optional(pool)
            .await;
    match job {
        Ok(job) => job.flatten().iter().for_each(|job| enqueue(job)),
        Err(error) => tracing::warn!(node_id, %error, "could not find the tree job of a node"),
    }
}

/// Enqueues the tree jobs waiting for this VCS request: a branch's merge or the tree's land. A
/// request that resolves another's conflict counts for the one it resolves. In its own task, as
/// [`run_ended`] is.
pub(crate) fn vcs_ended(pool: &SqlitePool, request_id: i64) {
    let pool = pool.clone();
    tokio::spawn(async move {
        if let Err(error) = enqueue_vcs(&pool, request_id).await {
            tracing::warn!(request_id, %error, "could not find the tree job of a settled request");
        }
    });
}

async fn enqueue_vcs(pool: &SqlitePool, request_id: i64) -> Result<(), String> {
    let resolved: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM vcs_requests WHERE resolved_by = ?")
            .bind(request_id)
            .fetch_all(pool)
            .await
            .map_err(|error| error.to_string())?;
    let mut ids: HashSet<i64> = resolved.into_iter().collect();
    ids.insert(request_id);
    let jobs = store::list_non_terminal(pool)
        .await
        .map_err(|error| error.to_string())?;
    let waited = |value: Option<&serde_json::Value>| {
        value
            .and_then(serde_json::Value::as_i64)
            .is_some_and(|id| ids.contains(&id))
    };
    for job in jobs {
        let manifest = &job.manifest;
        if waited(manifest.extra.get("land_id"))
            || manifest
                .branches
                .values()
                .any(|branch| waited(branch.extra.get("merge_request_id")))
        {
            enqueue(&job.id);
        }
    }
    Ok(())
}

/// The ids waiting for a pass and the ids being advanced. An id waits at most once; one that
/// arrives while its job is being advanced waits for one more pass.
#[derive(Default)]
struct Pending {
    order: VecDeque<String>,
    waiting: HashSet<String>,
    busy: HashSet<String>,
}

impl Pending {
    fn push(&mut self, id: String) {
        if self.waiting.insert(id.clone()) {
            self.order.push_back(id);
        }
    }

    /// The oldest waiting id whose job is not being advanced, now marked as being advanced.
    fn next(&mut self) -> Option<String> {
        let at = self.order.iter().position(|id| !self.busy.contains(id))?;
        let id = self.order.remove(at)?;
        self.waiting.remove(&id);
        self.busy.insert(id.clone());
        Some(id)
    }

    fn done(&mut self, id: &str) {
        self.busy.remove(id);
    }
}

type Pass = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Starts the task that advances the jobs events name. It is subscribed before this returns, so an
/// event sent right after is not missed.
pub fn spawn_consumer(state: AppState) -> JoinHandle<()> {
    spawn_with(state, |state, id| {
        Box::pin(async move { crate::tree_job::driver::advance_job(&state, &id).await })
    })
}

/// [`spawn_consumer`] with the driver's pass injected, so tests can script the gate.
fn spawn_with(
    state: AppState,
    pass: impl Fn(AppState, String) -> Pass + Send + Sync + 'static,
) -> JoinHandle<()> {
    let mut received = events().subscribe();
    let pass = Arc::new(pass);
    tokio::spawn(async move {
        let mut pending = Pending::default();
        let mut passes: JoinSet<()> = JoinSet::new();
        let mut running: HashMap<tokio::task::Id, String> = HashMap::new();
        loop {
            while passes.len() < crate::conductor::sweep::MAX_PARALLEL_JOBS {
                let Some(id) = pending.next() else { break };
                let task = advance_one(state.clone(), id.clone(), pass.clone());
                running.insert(passes.spawn(task).id(), id);
            }
            tokio::select! {
                event = received.recv() => match event {
                    Ok(id) => pending.push(id),
                    Err(RecvError::Lagged(dropped)) => {
                        tracing::warn!(dropped, "tree events dropped; the sweep advances those jobs");
                    }
                    Err(RecvError::Closed) => break,
                },
                Some(ended) = passes.join_next_with_id(), if !passes.is_empty() => {
                    // A pass that panicked frees its job too.
                    let task = match ended {
                        Ok((task, ())) => task,
                        Err(error) => error.id(),
                    };
                    if let Some(id) = running.remove(&task) {
                        pending.done(&id);
                    }
                }
            }
        }
    })
}

/// One event pass, under the same filters as the sweep's: a terminal job or one of a paused project
/// is left alone.
async fn advance_one<F>(state: AppState, job_id: String, pass: Arc<F>)
where
    F: Fn(AppState, String) -> Pass + Send + Sync + 'static,
{
    let job = match store::load(&state.pool, &job_id).await {
        Ok(Some(job)) if job.state != JOB_TERMINAL_STATE => job,
        Ok(_) => return,
        Err(error) => {
            tracing::warn!(job = %job_id, %error, "could not load the job an event named");
            return;
        }
    };
    if pause::unpaused(&state.pool, vec![job]).await.is_empty() {
        return;
    }
    pass(state.clone(), job_id.clone()).await;
    stalled::check_job(&state, &job_id).await;
}

/// The time each phase of one driver pass took.
pub(crate) struct PassClock {
    started: Instant,
    pass: Duration,
    parks: Duration,
}

impl PassClock {
    pub(crate) fn start() -> PassClock {
        PassClock {
            started: Instant::now(),
            pass: Duration::ZERO,
            parks: Duration::ZERO,
        }
    }

    pub(crate) fn pass_done(&mut self) {
        self.pass = self.started.elapsed();
    }

    pub(crate) fn parks_done(&mut self) {
        self.parks = self.started.elapsed().saturating_sub(self.pass);
    }

    /// Warns when the whole pass over the job was slow.
    pub(crate) fn report(self, job_id: &str) {
        let total = self.started.elapsed();
        if total <= SLOW_PASS {
            return;
        }
        let post = total.saturating_sub(self.pass + self.parks);
        tracing::warn!(
            job = job_id,
            total_ms = total.as_millis() as u64,
            pass_ms = self.pass.as_millis() as u64,
            parks_ms = self.parks.as_millis() as u64,
            post_ms = post.as_millis() as u64,
            "tree driver pass was slow"
        );
    }
}

#[cfg(test)]
#[path = "advance_queue_tests.rs"]
mod tests;
