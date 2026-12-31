//! The daemon's verification executor: a persisted queue of verification units
//! (`verify_runs`), scheduled by [`verify_sched::pick`] under a machine-wide weight capacity,
//! each run with its project's warm state.
//!
//! [`Executor::submit`] queues (or joins) a unit and wakes the worker; [`run_executor`] is the
//! worker loop; [`Executor::start_ready`] is one scheduling pass. Weight and in-use warm dirs are
//! released by a drop guard, so every way a unit ends gives its capacity back.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use sqlx::SqlitePool;
use tokio::sync::Notify;

use crate::config::VerifyConfig;
use crate::execution::admission::{AdmissionBook, VerifyGrant};
use crate::gate::ArgvOutcome;
use crate::tests_map::{self, MapState};
#[cfg(test)]
use crate::verify::broker::MAX_QUEUE_TIMEOUT_REQUEUES;
#[cfg(test)]
use crate::verify::broker::broker_queue_wait_secs;
use crate::verify::broker::{
    broker_free_slots, runs_gates_script, unit_argv_for, unit_broker_wait,
};
use crate::verify::broker_slots;
#[cfg(test)]
use crate::verify::exit_status::{
    BROKER_QUEUE_TIMEOUT_EXIT, BROKER_SPAWN_FAILED_EXIT, BROKER_STALLED_EXIT, infra_reason,
    infra_tail, is_broker_queue_timeout, is_infra_exit_code, status_of, stop_status, tail_of,
};
use crate::verify::runs::{self as verify_runs, Claimed, Request, State, Submitted};
use crate::verify::{live, resolve};
use crate::verify_sched::{self, Candidate};
use crate::warm;

mod conclude;
mod detached;
mod gate_anomaly;
mod gate_reserve;
mod heavy_reserve;
pub(super) mod job;
mod orphan_reaper;
mod stall;
mod warm_sweep;
use warm_sweep::{Sweeping, sweep_once};

/// A project's warm-state ceiling when its stored rules set none.
pub const DEFAULT_PROJECT_DISK_CAP_GB: u64 = 30;
/// Cadence while a unit is in flight (or a warm dir is being removed).
const POLL: Duration = Duration::from_millis(500);
/// Fallback cadence when nothing is in flight. Every enqueue (`submit`) and every unit finish
/// (`Reservation::drop`) wakes the worker, so this only covers a missed wake.
const IDLE_POLL: Duration = Duration::from_secs(30);
/// Cadence while units wait for a broker slot: a command that is not a verification can free one,
/// and nothing wakes the worker for it.
const BROKER_POLL: Duration = Duration::from_secs(2);
/// How often the orphan reaper runs on its own, whatever `start_ready` is doing.
const REAP_EVERY: Duration = Duration::from_secs(60);
const SWEEP_EVERY: Duration = Duration::from_secs(10 * 60);
/// The first sweep after start, so a restart reclaims what piled up without waiting `SWEEP_EVERY`.
const FIRST_SWEEP_AFTER: Duration = Duration::from_secs(2 * 60);
/// How long past its ceiling a unit may hang before the executor gives up on it itself.
const HARD_DEADLINE_GRACE: Duration = Duration::from_secs(120);
/// The wall-clock backstop of a post-merge or probe unit. Its own limit is the stall watch's
/// silence ceiling, which a unit that keeps printing never reaches, so the runner's fixed timeout
/// must not end it first; this only bounds a watch that somehow never fires.
const QUEUE_GATE_WALL_CAP: Duration = Duration::from_secs(24 * 60 * 60);
/// How long past `started_at + timeout` an unowned `running` unit waits before `reap_orphans` ends
/// it as lost: twice `HARD_DEADLINE_GRACE`, in milliseconds. The verify queue view's `overdue`
/// uses the same bound.
pub const STUCK_GRACE_MS: i64 = 2 * 120 * 1000;
const GIB: u64 = 1024 * 1024 * 1024;
/// Budget for the few git reads that find a post-merge gate unit's `NUCLEOS_GATE_BASE`.
const GATE_BASE_TIMEOUT: Duration = Duration::from_secs(30);

/// Weight of a unit: what the heavy-command broker charges for the same program.
/// `cargo` (any case, with or without `.exe`) weighs 2, everything else 1, never above `capacity`.
pub fn weight_of(argv: &[String], capacity: i64) -> i64 {
    let program = argv.first().map(String::as_str).unwrap_or("");
    let base = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let lower = base.to_ascii_lowercase();
    let name = lower.strip_suffix(".exe").unwrap_or(lower.as_str());
    let weight = if name == "cargo" { 2 } else { 1 };
    weight.min(capacity.max(1))
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn seconds_to_ms(seconds: u64) -> i64 {
    i64::try_from(seconds.saturating_mul(1000)).unwrap_or(i64::MAX)
}

/// The floor of a `full`-scope unit's timeout. Under machine load every test takes ~15 s instead
/// of 1-2 s and the core suite can take ~3500 s, well past the 1800 s default.
pub const FULL_SCOPE_MIN_TIMEOUT_SECS: u64 = 7200;

/// The timeout, in seconds, a unit of `scope` gets when its request names none: the configured
/// `unit_timeout_seconds`, raised to [`FULL_SCOPE_MIN_TIMEOUT_SECS`] for a full-scope unit. A
/// timeout is an errored unit (`status_of`), never a failed one.
fn default_timeout_secs(scope: &str, configured: u64) -> u64 {
    if scope == verify_runs::SCOPE_FULL {
        configured.max(FULL_SCOPE_MIN_TIMEOUT_SECS)
    } else {
        configured
    }
}

#[derive(Default)]
struct InFlight {
    /// Weight of every unit reserved or running.
    used: i64,
    /// Per project, the counter value of its last start (higher = more recent).
    last_start: HashMap<Option<String>, u64>,
    counter: u64,
    /// Warm worktree dirs in use, with how many units hold each.
    in_use: HashMap<PathBuf, usize>,
    /// Warm worktree dirs held by brokered units, with those units' start markers. Unlike
    /// `in_use`, such a dir is pinned only once a marker says the unit's job started: a job
    /// still queued in the broker is not using it, and the sweep may take it
    /// ([`Executor::try_reserve_removal`]).
    queued: HashMap<PathBuf, Vec<warm::StartMarker>>,
    /// How many units are reserved or running: held under the global cap
    /// (`VerifyConfig::max_concurrent_units`).
    units: usize,
    /// `units` split by project, for the gate reserve.
    units_by_project: gate_reserve::ByProject,
    /// `brokered_units` split by project, for the gate reserve.
    brokered_by_project: gate_reserve::ByProject,
    /// Warm worktree dirs the sweep is removing right now; no unit may hold one.
    removing: HashSet<PathBuf>,
    /// Ids of the rows this executor claimed and whose unit has not ended: a `running` row outside
    /// this set has no task behind it (a panic, a lost task) and is reaped by `reap_orphans`.
    live: HashSet<i64>,
    /// How many brokered units are reserved or running: held under `broker_ceiling`, not under
    /// `units` (which counts only the units this executor limits itself).
    brokered_units: usize,
    /// Consecutive broker queue-timeout requeues per row, bounded by `MAX_QUEUE_TIMEOUT_REQUEUES`.
    /// Kept in memory: a restart forgets it, and restarts are bounded by `MAX_INTERRUPTIONS`.
    queue_timeouts: HashMap<i64, u32>,
    /// Brokered units on their way to the broker, and whether any waits for it.
    admission: broker_slots::Admission,
}

pub struct Executor {
    pub pool: SqlitePool,
    pub config: VerifyConfig,
    /// Capacity and unit timeout as the settings store has them now.
    limits: live::Limits,
    pub machine_root: Option<PathBuf>,
    /// Where warm state lives (`warm::home`): the machine root unless the daemon moved it.
    warm_home: Option<PathBuf>,
    pub wake: Arc<Notify>,
    in_flight: Mutex<InFlight>,
    /// Signalled whenever a warm dir stops being reserved for removal.
    removal_released: Notify,
    /// Tickets whose probe result could not be written, with the probing task's id. In memory
    /// because the database is what failed; see [`Self::record_lost_probe`].
    lost_probes: Mutex<HashMap<i64, i64>>,
    /// Cancel handles of the units this executor drives (`verify/cancel.rs`).
    pub(super) cancels: crate::verify::cancel::Handles,
    /// The shared poller of the units `settle` waits on.
    pub(super) settles: Arc<super::settle_poll::SettlePoller>,
    /// A warm sweep is running; the next tick skips rather than overlap it.
    sweeping: AtomicBool,
    /// The runs' heavy-command budget, shared once at startup ([`Self::share_budget`]).
    admission: OnceLock<Arc<AdmissionBook>>,
    /// The most brokered units (see [`unit_broker_wait`]) in flight at once, see
    /// [`broker_ceiling_for`]. Units that are not brokered keep the configured cap.
    broker_ceiling: usize,
    /// How the broker's free slots are read, set once at startup
    /// ([`Self::share_broker_status`]); unset gates nothing.
    broker_source: OnceLock<broker_slots::Source>,
}

/// The safety ceiling on units handed to the broker at once: twice the logical cores, so a flood
/// of queued units cannot spawn an unbounded number of processes waiting in the broker's queue.
fn broker_ceiling_for(cores: usize) -> usize {
    cores.saturating_mul(2).max(1)
}

/// Holds a unit's weight and warm dirs; gives them back on drop, whatever path ended the unit.
struct Reservation {
    executor: Arc<Executor>,
    /// The row this reservation runs; leaves `InFlight::live` when it drops.
    id: i64,
    /// Signalled by `POST /verify/cancel`; `run_unit` stops the runner when it fires.
    cancel: Arc<Notify>,
    weight: i64,
    /// The unit runs behind a broker: it holds a `brokered_units` slot and no weight or cap slot.
    brokered: bool,
    /// Whose unit this is, to take it back off the per-project count.
    project: Option<String>,
    dirs: Vec<PathBuf>,
    /// Dirs held through a start marker instead of `dirs` ([`Self::hold_dir_queued`]).
    queued: Vec<(PathBuf, warm::StartMarker)>,
    /// The unit's share of the runs' budget; returned when the reservation drops.
    _admission: Option<VerifyGrant>,
}

impl Reservation {
    /// Holds `dir` for this unit, first waiting out a sweep that is removing it.
    async fn hold_dir(&mut self, dir: PathBuf) {
        loop {
            // Registered before the check, so a release between the two is not missed.
            let released = self.executor.removal_released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            {
                let mut state = self.executor.lock();
                if !state.removing.contains(&dir) {
                    *state.in_use.entry(dir.clone()).or_insert(0) += 1;
                    break;
                }
            }
            released.await;
        }
        self.dirs.push(dir);
    }

    /// [`Self::hold_dir`] for a brokered unit: `dir` stays removable while the broker has the
    /// unit's job queued, and is pinned from the moment `marker` says it started.
    async fn hold_dir_queued(&mut self, dir: PathBuf, marker: warm::StartMarker) {
        loop {
            let released = self.executor.removal_released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            {
                let mut state = self.executor.lock();
                if !state.removing.contains(&dir) {
                    state
                        .queued
                        .entry(dir.clone())
                        .or_default()
                        .push(marker.clone());
                    break;
                }
            }
            released.await;
        }
        self.queued.push((dir, marker));
    }
}

/// A dir granted to the sweep for removal; released on drop, panics included.
struct Removal<'a> {
    executor: &'a Executor,
    dir: PathBuf,
}

impl Drop for Removal<'_> {
    fn drop(&mut self) {
        self.executor.release_removal(&self.dir);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        {
            let mut state = self.executor.lock();
            if self.brokered {
                state.brokered_units = state.brokered_units.saturating_sub(1);
                gate_reserve::remove(&mut state.brokered_by_project, &self.project);
                state.admission.release(self.id);
            } else {
                state.used -= self.weight;
                state.units = state.units.saturating_sub(1);
                gate_reserve::remove(&mut state.units_by_project, &self.project);
            }
            state.live.remove(&self.id);
            self.executor.cancels.remove(self.id);
            for dir in self.dirs.drain(..) {
                if let Some(count) = state.in_use.get_mut(&dir) {
                    *count -= 1;
                    if *count == 0 {
                        state.in_use.remove(&dir);
                        // Last holder: drop `.held`, restart the idle clock. Under the lock, so a
                        // unit taking the dir next cannot have its fresh `.held` removed.
                        warm::release(&dir);
                    }
                }
            }
            for (dir, marker) in &self.queued {
                if let Some(markers) = state.queued.get_mut(dir) {
                    markers.retain(|held| held != marker);
                    if markers.is_empty() {
                        state.queued.remove(dir);
                    }
                }
            }
        }
        for (_, marker) in self.queued.drain(..) {
            marker.clear();
        }
        self.executor.wake.notify_one();
    }
}

impl Executor {
    /// Keeps `config`'s capacity and timeout for good: no live source, so tests do not depend on
    /// the global settings store.
    pub fn new(pool: SqlitePool, config: VerifyConfig, machine_root: Option<PathBuf>) -> Arc<Self> {
        let warm_home = machine_root.clone();
        let source: live::Source = Arc::new(|| None);
        Self::build(pool, config, machine_root, warm_home, source)
    }

    /// `new` with warm state kept under `warm_home` rather than the machine root; `main` passes
    /// `warm::home`, so `NUCLEOS_WARM_HOME` moves it. Tests keep `new`, whatever the env says.
    /// Capacity and the unit timeout follow the settings store live.
    pub fn with_warm_home(
        pool: SqlitePool,
        config: VerifyConfig,
        machine_root: Option<PathBuf>,
        warm_home: Option<PathBuf>,
    ) -> Arc<Self> {
        Self::build(
            pool,
            config,
            machine_root,
            warm_home,
            live::settings_source(),
        )
    }

    /// `new` with capacity and unit timeout read from `source` on every use.
    #[cfg(test)]
    pub(crate) fn with_limits_source(
        pool: SqlitePool,
        config: VerifyConfig,
        machine_root: Option<PathBuf>,
        source: live::Source,
    ) -> Arc<Self> {
        let warm_home = machine_root.clone();
        Self::build(pool, config, machine_root, warm_home, source)
    }

    fn build(
        pool: SqlitePool,
        config: VerifyConfig,
        machine_root: Option<PathBuf>,
        warm_home: Option<PathBuf>,
        source: live::Source,
    ) -> Arc<Self> {
        let limits = live::Limits::new(&config, source);
        Arc::new(Self {
            pool,
            config,
            limits,
            machine_root,
            warm_home,
            wake: Arc::new(Notify::new()),
            in_flight: Mutex::new(InFlight::default()),
            removal_released: Notify::new(),
            lost_probes: Mutex::default(),
            cancels: crate::verify::cancel::Handles::default(),
            settles: Arc::default(),
            sweeping: AtomicBool::new(false),
            admission: OnceLock::new(),
            broker_ceiling: broker_ceiling_for(
                std::thread::available_parallelism().map_or(16, std::num::NonZeroUsize::get),
            ),
            broker_source: OnceLock::new(),
        })
    }

    /// The pool this executor's writes go through: the daemon's write queue, else its own pool.
    pub(super) fn writes(&self) -> SqlitePool {
        crate::write_pool::for_writes(&self.pool)
    }

    /// Weight held by the units in flight.
    #[cfg(test)]
    pub(super) fn used_weight(&self) -> i64 {
        self.lock().used
    }

    /// Draw units from the runs' heavy-command budget too, and get woken when it frees up.
    pub fn share_budget(&self, book: Arc<AdmissionBook>) {
        book.set_verify_wake(self.wake.clone());
        let _ = self.admission.set(book);
    }

    /// How the broker's state (`heavy.py status --json`) is asked for, `None` when it cannot be.
    /// The probe comes from outside: what reads it lives above this library.
    pub fn share_broker_status<F, Fut>(&self, probe: F)
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Option<serde_json::Value>> + Send + 'static,
    {
        let _ = self.broker_source.set(broker_slots::source_of(probe));
    }

    /// Short critical sections only; never held across an `.await`.
    fn lock(&self) -> MutexGuard<'_, InFlight> {
        self.in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn capacity(&self) -> i64 {
        self.limits.capacity()
    }

    /// The probe of `ticket_id` could not be written: the ticket ends as aborted instead of
    /// launching the proof again each time the lease lapses.
    pub(super) fn record_lost_probe(&self, ticket_id: i64, task_id: i64) {
        self.lost_probes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(ticket_id, task_id);
    }

    /// The probing task of `ticket_id`, when its result was lost to a failed write.
    pub(super) fn lost_probe(&self, ticket_id: i64) -> Option<i64> {
        self.lost_probes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&ticket_id)
            .copied()
    }

    /// The configured ceiling of one unit, in seconds, as the settings hold it now.
    pub(crate) fn unit_timeout_seconds(&self) -> u64 {
        self.limits.unit_timeout_seconds()
    }

    /// Reserves `dir` for removal (see [`Self::try_reserve_removal`]) until the returned guard
    /// drops.
    fn reserve_removal(&self, dir: &Path) -> Option<Removal<'_>> {
        // `then`, not `then_some`: a guard built for a refused dir would release on drop.
        self.try_reserve_removal(dir).then(|| Removal {
            executor: self,
            dir: dir.to_path_buf(),
        })
    }

    /// The sweep's guard: grants `dir` for removal unless a unit holds it, and keeps units off it
    /// until [`Self::release_removal`].
    ///
    /// A dir held only by brokered units is granted while every one of them is provably queued
    /// (its marker has `.seen` and no `.started`). The broker admits a job in another process, so
    /// the sweep raises the dir's removal guard and only then looks for `.started` once more, while
    /// `heavy.py` creates `.started` and only then looks for the guard: whichever file is created
    /// second sees the other, so a job is either seen as started here (the dir stays) or waits for
    /// `release_removal` before it spawns anything.
    fn try_reserve_removal(&self, dir: &Path) -> bool {
        let mut state = self.lock();
        if state.in_use.contains_key(dir) {
            return false;
        }
        if let Some(markers) = state.queued.get(dir) {
            if !markers.iter().all(warm::StartMarker::is_queued) {
                return false;
            }
            if warm::raise_guard(dir).is_err() {
                warm::lower_guard(dir);
                return false;
            }
            if markers.iter().any(warm::StartMarker::has_started) {
                warm::lower_guard(dir);
                return false;
            }
        }
        state.removing.insert(dir.to_path_buf());
        true
    }

    fn release_removal(&self, dir: &Path) {
        self.lock().removing.remove(dir);
        warm::lower_guard(dir);
        self.removal_released.notify_waiters();
    }

    /// Queues (or joins) a unit and wakes the worker.
    pub async fn submit(&self, request: Request) -> sqlx::Result<Submitted> {
        self.submit_since(request, None).await
    }

    /// `submit`, queued as of `since_ms` (never later than now) so a follow-up request keeps the
    /// position its predecessor already waited for.
    pub async fn submit_since(
        &self,
        mut request: Request,
        since_ms: Option<i64>,
    ) -> sqlx::Result<Submitted> {
        let capacity = self.capacity();
        request.weight = if request.weight > 0 {
            request.weight.min(capacity)
        } else {
            weight_of(&request.argv, capacity)
        };
        if request.timeout_ms <= 0 {
            request.timeout_ms = seconds_to_ms(default_timeout_secs(
                &request.scope,
                self.limits.unit_timeout_seconds(),
            ));
        }
        let now = now_ms();
        let enqueued = since_ms.map_or(now, |since| since.min(now));
        let submitted = verify_runs::enqueue(&self.writes(), &request, enqueued).await?;
        self.wake.notify_one();
        Ok(submitted)
    }

    pub async fn get(&self, id: i64) -> sqlx::Result<Option<State>> {
        verify_runs::get(&self.pool, id).await
    }

    /// Starts every unit that fits now. Returns how many started. (One scheduling pass.)
    pub async fn start_ready(self: &Arc<Self>) -> usize {
        let aging_ms = seconds_to_ms(self.config.aging_seconds);
        let mut started = 0;
        self.reap_and_log().await;
        // Units whose asking run ended or is gone fail fast, loudly, before they take a slot.
        match verify_runs::cancel_orphaned_queued(&self.writes()).await {
            Ok(orphans) => {
                for (unit, ticket) in orphans {
                    tracing::warn!(
                        unit,
                        ticket,
                        "verify executor: ended an orphaned queued unit"
                    );
                }
            }
            Err(error) => tracing::warn!(%error, "verify executor: cannot sweep orphaned units"),
        }
        // After the reap, so an interrupted unit of an already-red gate is not run again.
        if let Err(error) = super::doomed::sweep(&self.writes()).await {
            tracing::warn!(%error, "verify executor: cannot sweep the units of red gates");
        }
        // Units queued for a worktree that has been removed will never be wanted again.
        match verify_runs::expire_vanished_worktrees(&self.writes()).await {
            Ok(expired) => {
                for unit in expired {
                    tracing::warn!(
                        unit,
                        "verify executor: expired a queued unit whose worktree is gone"
                    );
                }
            }
            Err(error) => {
                tracing::warn!(%error, "verify executor: cannot sweep vanished worktrees")
            }
        }
        'queue: loop {
            let queued = match verify_runs::queued(&self.pool).await {
                Ok(queued) => queued,
                Err(error) => {
                    tracing::warn!(%error, "verify executor: cannot read the queue");
                    break;
                }
            };
            // Which queued units run behind a broker, decided per unit from the facts `unit_argv`
            // uses. The broker, not this executor, admits those: they skip the concurrent-unit
            // cap, the executor's weight capacity and the shared book, and only `broker_ceiling`
            // bounds how many wait inside the broker at once.
            let brokered_ids: HashSet<i64> = queued
                .iter()
                .filter(|q| {
                    unit_broker_wait(
                        &self.config.broker_prefix,
                        &q.argv,
                        Path::new(&q.worktree),
                        q.id,
                    )
                    .is_some()
                })
                .map(|q| q.id)
                .collect();
            let reserved = gate_reserve::configured(&self.pool).await;
            let urgent = if queued.is_empty() {
                HashSet::new()
            } else {
                broker_slots::urgent_units(&self.pool).await
            };
            // Asked before the lock is taken, and only when a brokered unit is waiting.
            let slots = match self.broker_source.get() {
                Some(source) if !brokered_ids.is_empty() => broker_free_slots(source).await,
                _ => None,
            };
            // Pick and reserve under one short lock, so two passes never overcommit.
            let picked = 'pick: {
                let mut state = self.lock();
                // The global cap on concurrent units: the rest stay queued, never failed.
                let max_units = self.limits.max_concurrent_units();
                let normal_open = state.units < max_units;
                let broker_open = state.brokered_units < self.broker_ceiling;
                if let Some(slots) = &slots {
                    state.admission.observe(slots);
                }
                let free_slots = slots.as_ref().map(|slots| state.admission.free(slots));
                state.admission.waiting = free_slots == Some(0) && !brokered_ids.is_empty();
                if broker_open && !brokered_ids.is_empty() {
                    // With room in the broker everything fits: `pick` only decides the order (tier,
                    // priority, aging, per-project fairness). A brokered unit starts before a
                    // local one.
                    let candidates: Vec<Candidate> = queued
                        .iter()
                        .filter(|q| brokered_ids.contains(&q.id))
                        .filter(|q| {
                            free_slots != Some(0)
                                || state
                                    .admission
                                    .may_bypass(runs_gates_script(&q.argv), urgent.contains(&q.id))
                        })
                        .map(|q| Candidate {
                            id: q.id,
                            project: q.project_id.as_deref(),
                            priority: q.priority,
                            weight: 1,
                            enqueued_ms: q.enqueued_ms,
                        })
                        .collect();
                    let filtered = verify_sched::reserve_filter(
                        candidates,
                        &reserved,
                        state.brokered_units,
                        &state.brokered_by_project,
                        self.broker_ceiling,
                        verify_runs::PRIORITY_FIX_REGATE,
                    );
                    gate_reserve::log_held(&filtered.held);
                    if let Some(id) = broker_slots::pick_tiered(
                        &broker_slots::tiers(filtered.eligible, &urgent),
                        i64::MAX,
                        &state.last_start,
                        now_ms(),
                        aging_ms,
                    ) {
                        state.brokered_units += 1;
                        let chosen = queued.iter().find(|q| q.id == id);
                        state.admission.hand_over(
                            id,
                            chosen.is_some_and(|q| runs_gates_script(&q.argv)),
                            urgent.contains(&id),
                        );
                        let project = chosen.and_then(|q| q.project_id.clone());
                        gate_reserve::add(&mut state.brokered_by_project, &project);
                        break 'pick Some((id, 0, project, None, true));
                    }
                }
                if !normal_open {
                    tracing::debug!(
                        running = state.units,
                        max_units,
                        queued = queued.len(),
                        "verify executor: at the concurrent-unit cap; units stay queued"
                    );
                    break 'queue;
                }
                let capacity = self.capacity();
                let book = self.admission.get();
                // The most a unit can ever be granted: with a shared book, the smaller of the
                // two capacities, or a unit heavier than the book would never be picked.
                let ceiling = match book {
                    Some(book) => capacity.min(i64::from(book.capacity())).max(1),
                    None => capacity,
                };
                // A row queued under a larger capacity would never fit: charge it the whole
                // ceiling instead. Picked, reserved and released with this same value.
                let charge = |weight: i64| weight.clamp(1, ceiling);
                let candidates: Vec<Candidate> = queued
                    .iter()
                    .filter(|q| !brokered_ids.contains(&q.id))
                    .map(|q| Candidate {
                        id: q.id,
                        project: q.project_id.as_deref(),
                        priority: q.priority,
                        weight: charge(q.weight),
                        enqueued_ms: q.enqueued_ms,
                    })
                    .collect();
                let filtered = verify_sched::reserve_filter(
                    candidates,
                    &reserved,
                    state.units,
                    &state.units_by_project,
                    max_units,
                    verify_runs::PRIORITY_FIX_REGATE,
                );
                gate_reserve::log_held(&filtered.held);
                let candidates = broker_slots::tiers(filtered.eligible, &urgent);
                let own_free = capacity - state.used;
                // With a shared book a unit also needs the runs' budget to have room.
                let free = match book {
                    Some(book) => own_free.min(i64::from(book.free())),
                    None => own_free,
                };
                let pick = |free: i64, last_start: &HashMap<Option<String>, u64>| {
                    broker_slots::pick_tiered(&candidates, free, last_start, now_ms(), aging_ms)
                        .and_then(|id| queued.iter().find(|q| q.id == id))
                };
                let chosen = pick(free, &state.last_start);
                match (chosen, book) {
                    (Some(chosen), book) => {
                        let weight = charge(chosen.weight);
                        let grant = match book {
                            Some(book) => {
                                let grant =
                                    book.try_take_verify(u32::try_from(weight).unwrap_or(1));
                                if grant.is_none() {
                                    // Lost the room to a run between the read and the take.
                                    book.set_verify_demand(true);
                                    break 'queue;
                                }
                                grant
                            }
                            None => None,
                        };
                        state.used += weight;
                        state.units += 1;
                        gate_reserve::add(&mut state.units_by_project, &chosen.project_id);
                        Some((chosen.id, weight, chosen.project_id.clone(), grant, false))
                    }
                    (None, Some(book)) => {
                        // Held back by the shared budget alone: hold the runs back in turn.
                        let blocked =
                            free < own_free && pick(own_free, &state.last_start).is_some();
                        book.set_verify_demand(blocked);
                        if blocked {
                            break 'queue;
                        }
                        None
                    }
                    (None, None) => None,
                }
            };
            let Some((id, weight, project, grant, brokered)) = picked else {
                break;
            };
            // Live BEFORE the claim makes the row `running`, so the reaper never sees it orphaned.
            self.lock().live.insert(id);
            let cancel = self.cancels.register(id);
            let reservation = Reservation {
                executor: Arc::clone(self),
                cancel,
                id,
                weight,
                brokered,
                project: project.clone(),
                dirs: Vec::new(),
                queued: Vec::new(),
                _admission: grant,
            };
            let claimed = match verify_runs::claim(&self.writes(), id).await {
                Ok(Some(claimed)) => claimed,
                // Taken by another pass: the reservation drops and the loop looks again.
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(%error, id, "verify executor: cannot claim a unit");
                    break;
                }
            };
            {
                let mut state = self.lock();
                state.counter += 1;
                let counter = state.counter;
                state.last_start.insert(project, counter);
            }
            tracing::info!(
                id = claimed.id,
                project = claimed.project_id.as_deref().unwrap_or(""),
                requested_by = %claimed.requested_by,
                weight,
                "verify executor: unit started"
            );
            tokio::spawn(run_unit(Arc::clone(self), claimed, reservation));
            started += 1;
        }
        started
    }

    /// The env a unit's warm state contributes. Empty when there is no machine root, no project,
    /// no valid map or no `warm:`; a `prepare` error is logged and the unit runs without it.
    async fn warm_env(&self, claimed: &Claimed) -> Vec<(String, String)> {
        let (Some(root), Some(project)) = (self.warm_home.clone(), claimed.project_id.clone())
        else {
            return Vec::new();
        };
        let worktree = PathBuf::from(&claimed.worktree);
        let result = tokio::task::spawn_blocking(move || {
            let map = match tests_map::load(&worktree) {
                MapState::Valid(map) if !map.tests.warm.is_empty() => map,
                _ => return Ok(Vec::new()),
            };
            warm::prepare(&root, &project, &worktree, &map.tests.warm)
        })
        .await;
        match result {
            Ok(Ok(env)) => env
                .into_iter()
                .map(|(var, path)| (var, path.to_string_lossy().into_owned()))
                .collect(),
            Ok(Err(error)) => {
                tracing::warn!(
                    %error,
                    id = claimed.id,
                    "verify executor: warm prepare failed; running without it"
                );
                Vec::new()
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    id = claimed.id,
                    "verify executor: warm prepare panicked; running without it"
                );
                Vec::new()
            }
        }
    }

    /// `NUCLEOS_GATE_BASE` for a unit the post-merge gate, the daemon's probe, the flake recheck or
    /// a bisect probe requested; empty for any other unit.
    ///
    /// The gate runs in a worktree at the target's tip, where `gate-diff.sh` defaults its base to
    /// the merge base with `master` — `HEAD` itself — and so gates nothing. A probe runs at the
    /// master head, the very same situation, so a `gate_command` proof would gate nothing too. The
    /// flake recheck re-runs a failed unit at that same tip, so without a base it would gate
    /// nothing and pass vacuously. A bisect probe runs in that same worktree at an older commit;
    /// `postgate_gate_base` only returns a proof that is an ancestor of the worktree's `HEAD`, so
    /// the probe diffs from the last green below it (or the root commit when none is).
    /// Computed here, from the stored state, rather than when the unit is queued: crash recovery
    /// and bisect probes run units the tick that queued them never saw.
    async fn gate_env(&self, claimed: &Claimed) -> Vec<(String, String)> {
        let (
            verify_runs::REQUESTED_BY_POSTGATE
            | verify_runs::REQUESTED_BY_PROBE
            | verify_runs::REQUESTED_BY_FLAKE_CHECK
            | verify_runs::REQUESTED_BY_BISECT,
            Some(project),
        ) = (claimed.requested_by.as_str(), claimed.project_id.as_deref())
        else {
            return Vec::new();
        };
        let deadline = Instant::now() + GATE_BASE_TIMEOUT;
        // The post-land gate, its recheck and its bisect probes run the composed targets command,
        // so all three force the root base on a new local target and select the same targets. A
        // probe runs the whole `gate_command` and does not.
        let rules = if claimed.requested_by != verify_runs::REQUESTED_BY_PROBE {
            crate::project::rules::autopilot(project).ok()
        } else {
            None
        };
        match resolve::postgate_gate_base(
            &self.pool,
            project,
            Path::new(&claimed.worktree),
            deadline,
            rules.as_ref(),
        )
        .await
        {
            Some(base) => vec![("NUCLEOS_GATE_BASE".to_owned(), base)],
            None => {
                tracing::warn!(
                    id = claimed.id,
                    "verify executor: no gate base; the unit runs with gate-diff's own default"
                );
                Vec::new()
            }
        }
    }
}

/// The start marker of a brokered unit and the removal guard of its dir; `None` when either cannot
/// be set up, and the unit then pins its dir at claim.
fn start_marker(
    root: &Path,
    project: &str,
    unit: i64,
    dir: &Path,
) -> Option<(warm::StartMarker, PathBuf)> {
    let guard = warm::removal_guard(dir)?;
    let marker = warm::StartMarker::new(root, project, unit).ok()?;
    marker.reset().ok()?;
    Some((marker, guard))
}

/// The env naming the tree whose branch or root `worktree` is, for the broker; `None` otherwise.
async fn tree_env(pool: &SqlitePool, worktree: &str) -> Option<(String, String)> {
    use crate::tree_job::slots::{TREE_ID_ENV, worktree_tree_id};
    let tree = worktree_tree_id(pool, worktree).await?;
    Some((TREE_ID_ENV.to_owned(), tree))
}

/// Runs one claimed unit to its terminal row. The reservation is released when it drops.
async fn run_unit(executor: Arc<Executor>, claimed: Claimed, mut reservation: Reservation) {
    let broker_wait = unit_broker_wait(
        &executor.config.broker_prefix,
        &claimed.argv,
        Path::new(&claimed.worktree),
        claimed.id,
    );
    let mut env = Vec::new();
    if let (Some(root), Some(project)) = (&executor.warm_home, &claimed.project_id) {
        // Lexical, no filesystem access; an invalid project id has no warm state to hold.
        if let Ok(dir) = warm::worktree_dir(root, project, Path::new(&claimed.worktree)) {
            // A brokered unit may sit in the broker's queue for up to an hour; its dir is pinned
            // only once `heavy.py` reports the job started. Without a marker the dir is pinned at
            // claim, as for any other unit.
            let marker = broker_wait.and_then(|_| start_marker(root, project, claimed.id, &dir));
            match marker {
                Some((marker, guard)) => {
                    env.push((
                        warm::START_MARKER_ENV.to_owned(),
                        marker.base().to_string_lossy().into_owned(),
                    ));
                    env.push((
                        warm::START_GUARD_ENV.to_owned(),
                        guard.to_string_lossy().into_owned(),
                    ));
                    reservation.hold_dir_queued(dir, marker).await;
                }
                None => reservation.hold_dir(dir).await,
            }
        }
    }
    // `gates.sh` calls the broker without `--agent`: this names those calls after the unit, so
    // the broker's status shows the unit has arrived.
    if reservation.brokered {
        env.push((
            "NUCLEOS_HEAVY_AGENT".to_owned(),
            broker_slots::agent_name(claimed.id),
        ));
    }
    env.extend(executor.warm_env(&claimed).await);
    env.extend(executor.gate_env(&claimed).await);
    env.extend(crate::verify::skip_clippy::env(&executor.pool, claimed.id).await);
    env.extend(crate::verify::no_fail_fast::env(&executor.pool, claimed.id).await);
    env.extend(crate::verify::gate_tier::env(&executor.pool, claimed.id).await);
    let project_root = match claimed.project_id.as_deref() {
        Some(project) => crate::inspect::project_root(&executor.pool, project)
            .await
            .ok()
            .flatten(),
        None => None,
    };
    env.extend(crate::verify::gate_crates::env(project_root.as_deref(), &claimed).await);
    // A unit of a VIP tree's branch queue-jumps in the broker: `--prio -1` on the default prefix,
    // and the env var for a unit that reaches `heavy.py` through `gates.sh`.
    // The post-merge gate runs in `postgate-nucleos`, no tree worktree, so it is VIP by caller.
    let vip = verify_runs::is_postgate_family(&claimed.requested_by)
        || crate::tree_job::slots::worktree_is_vip(&executor.pool, &claimed.worktree).await
        || crate::tree_job::slots::merge_unit_is_vip(&executor.pool, claimed.id).await;
    if vip {
        env.push((
            crate::execution::runs::HEAVY_PRIO_ENV.to_owned(),
            "-1".to_owned(),
        ));
    }
    env.extend(tree_env(&executor.pool, &claimed.worktree).await);
    let project = claimed.project_id.as_deref();
    env.extend(heavy_reserve::env(&executor.pool, project, broker_wait.is_some()).await);
    // Pushed last: a direct cargo unit's target dir wins over a warm one.
    let direct_cargo = broker_wait.is_none() && weight_of(&claimed.argv, i64::MAX) == 2;
    env.extend(
        crate::tree_job::tree_target::env(
            &executor.pool,
            &crate::tree_job::open::dev_home(),
            &claimed.worktree,
            &claimed.requested_by,
            direct_cargo,
        )
        .await,
    );
    let (argv, via_broker) = unit_argv_for(
        &executor.config.broker_prefix,
        &claimed.argv,
        Path::new(&claimed.worktree),
        claimed.id,
        vip,
    );
    let plan = detached::plan(&executor, &claimed, &argv, broker_wait).await;
    // A brokered unit runs as a detached job, so a restart of the daemon does not run it again.
    if broker_wait.is_some() {
        let kept = detached::run(
            &executor,
            &claimed,
            reservation,
            &argv,
            &env,
            &plan,
            via_broker,
        );
        let Some(given_back) = kept.await else {
            return;
        };
        reservation = given_back;
    }
    let detached::Plan { watch, mode, wall } = plan;
    let started = Instant::now();
    // This hard deadline (timeout + grace) catches a runner that hangs past its own timeout, so a
    // row never stays `running` for ever.
    let run = tokio::time::timeout(
        wall.saturating_add(HARD_DEADLINE_GRACE),
        crate::sandbox::gate::run_argv_watched(
            mode,
            &argv,
            Path::new(&claimed.worktree),
            &env,
            wall,
            watch.clone(),
        ),
    );
    // A cancel drops the runner future, which kills the process tree like the timeout does. The
    // canceller has already closed the row (`verify/cancel.rs`), so nothing is written here.
    let cancel = Arc::clone(&reservation.cancel);
    let ran = tokio::select! {
        ran = run => Some(ran),
        () = cancel.notified() => None,
    };
    let Some(ran) = ran else {
        drop(reservation);
        return;
    };
    let outcome = match ran {
        Ok(outcome) => outcome,
        Err(_) => ArgvOutcome {
            exit_code: None,
            tail: String::new(),
            duration: started.elapsed(),
            timed_out: true,
            error: None,
        },
    };
    conclude::conclude(
        &executor,
        claimed.id,
        reservation,
        outcome,
        &watch,
        broker_wait.is_some(),
        via_broker,
    )
    .await;
}

impl Executor {
    /// One orphan-reaper pass, logging its outcome.
    async fn reap_and_log(&self) {
        match self.reap_orphans().await {
            Ok(0) => {}
            Ok(count) => tracing::warn!(count, "verify executor: reaped orphaned running units"),
            Err(error) => tracing::warn!(%error, "verify executor: cannot reap orphaned units"),
        }
    }

    /// How long the worker may sleep before looking again: `POLL` while anything is in flight or
    /// being removed, `BROKER_POLL` while units wait for a broker slot, `IDLE_POLL` otherwise.
    fn poll_interval(&self) -> Duration {
        let state = self.lock();
        if state.used > 0 || !state.removing.is_empty() {
            POLL
        } else if state.admission.waiting {
            BROKER_POLL
        } else {
            IDLE_POLL
        }
    }
}

/// [`run_executor`], started again whenever it ends: a queue with no worker never drains.
pub async fn supervise_executor(executor: Arc<Executor>) {
    supervise(move || run_executor(Arc::clone(&executor))).await
}

/// Runs `task` for ever, spawning it anew when it panics or returns. Ends only when the runtime
/// cancels it, which happens at shutdown.
async fn supervise<F, Fut>(mut task: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    loop {
        match tokio::spawn(task()).await {
            Ok(()) => tracing::warn!("verify executor: the worker returned; restarting it"),
            Err(error) if error.is_cancelled() => return,
            Err(error) => {
                tracing::warn!(%error, "verify executor: the worker panicked; restarting it")
            }
        }
    }
}

/// The worker: schedules on every wake and every poll interval, sweeps warm state every
/// `SWEEP_EVERY`.
pub async fn run_executor(executor: Arc<Executor>) {
    let first_sweep = tokio::time::Instant::now() + FIRST_SWEEP_AFTER;
    let mut sweep = tokio::time::interval_at(first_sweep, SWEEP_EVERY);
    sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut reap = tokio::time::interval_at(tokio::time::Instant::now() + REAP_EVERY, REAP_EVERY);
    reap.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Rows queued before this worker existed (e.g. requeued after a restart) start now, not
    // after the first idle poll. Jobs that outlived the last daemon are taken back before it, so
    // they hold their slots and dirs when it counts them.
    detached::reattach(&executor).await;
    executor.start_ready().await;
    loop {
        let interval = executor.poll_interval();
        tokio::select! {
            _ = executor.wake.notified() => {}
            _ = tokio::time::sleep(interval) => {}
            _ = reap.tick() => executor.reap_and_log().await,
            _ = sweep.tick() => {
                // A sweep still walking from the last tick is left to finish.
                if let Some(running) = Sweeping::start(&executor) {
                    tokio::spawn(sweep_once(Arc::clone(&executor), running));
                }
            }
        }
        executor.start_ready().await;
    }
}

#[cfg(test)]
mod tests {
    use super::warm_sweep::sweep_caps;
    use super::*;
    use crate::execution::admission::{AdmissionBook, Poll};
    use crate::verify::broker::{final_argv, unit_argv, unit_argv_for};

    async fn test_pool() -> SqlitePool {
        crate::testdb::fresh_pool().await
    }

    #[test]
    fn a_full_scope_unit_gets_a_larger_default_timeout() {
        assert_eq!(default_timeout_secs("full", 1800), 7200);
        assert_eq!(default_timeout_secs("full", 9000), 9000);
        assert_eq!(default_timeout_secs("diff", 1800), 1800);
        assert_eq!(default_timeout_secs("other", 90), 90);
    }

    /// A project's disk cap comes from its stored rules, not from a file under the machine root; an
    /// unreadable document or none at all falls back to the default cap. The stand-in home holds only
    /// the warm directories: no `autopilot.yaml` is written anywhere.
    #[test]
    fn the_sweep_reads_each_projects_cap_from_its_stored_rules() {
        use crate::project::rules::testing::{Home, publish_rules, publish_unreadable};
        let home = Home::new();
        for project in ["alpha", "beta", "gamma"] {
            std::fs::create_dir_all(home.path().join("warm").join(project)).unwrap();
        }
        publish_rules(
            "alpha",
            "verify_disk_cap_gb: 7
",
        );
        publish_unreadable("beta", "autopilot", "unknown field");

        let caps = sweep_caps(home.path(), home.path(), &VerifyConfig::default());

        assert_eq!(
            caps.project_bytes["alpha"],
            7 * GIB,
            "the stored cap is read"
        );
        assert_eq!(
            caps.project_bytes["beta"],
            DEFAULT_PROJECT_DISK_CAP_GB * GIB
        );
        assert_eq!(
            caps.project_bytes["gamma"],
            DEFAULT_PROJECT_DISK_CAP_GB * GIB
        );
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    fn request(worktree: &Path, argv: &[&str], fingerprint: Option<&str>, weight: i64) -> Request {
        Request {
            project_id: Some("proj".to_owned()),
            worktree: worktree.to_string_lossy().into_owned(),
            scope: verify_runs::SCOPE_FULL.to_owned(),
            origin: verify_runs::ORIGIN_RUN.to_owned(),
            origin_id: Some(1),
            requested_by: "agent".to_owned(),
            group_name: Some("core".to_owned()),
            kind: Some("test".to_owned()),
            argv: strings(argv),
            fingerprint: fingerprint.map(str::to_owned),
            priority: verify_runs::PRIORITY_INTERACTIVE,
            weight,
            timeout_ms: 0,
        }
    }

    async fn executor(capacity: u32, root: &Path) -> Arc<Executor> {
        let config = VerifyConfig {
            capacity,
            ..VerifyConfig::default()
        };
        Executor::new(test_pool().await, config, Some(root.to_path_buf()))
    }

    async fn wait_terminal(executor: &Arc<Executor>, id: i64) -> State {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let state = executor.get(id).await.unwrap().unwrap();
                if state.status != verify_runs::STATUS_QUEUED
                    && state.status != verify_runs::STATUS_RUNNING
                {
                    return state;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the unit did not finish in time")
    }

    fn outcome(exit_code: Option<i32>, timed_out: bool, error: Option<&str>) -> ArgvOutcome {
        ArgvOutcome {
            exit_code,
            tail: "out".to_owned(),
            duration: Duration::from_secs(3),
            timed_out,
            error: error.map(str::to_owned),
        }
    }

    #[test]
    fn infra_exit_codes_are_recognised_signed_and_unsigned() {
        for code in [0xC000_026B_u32, 0xC000_0142, 0x4001_0004] {
            let signed = i32::from_ne_bytes(code.to_ne_bytes());
            assert!(is_infra_exit_code(signed), "{code:#X}");
            let o = outcome(Some(signed), false, None);
            assert!(infra_reason(&o).is_some());
            assert_eq!(status_of(&o, false).0, verify_runs::STATUS_ERRORED);
            assert!(tail_of(&o).starts_with("infra error:"));
        }
        assert!(is_infra_exit_code(-1_073_741_502));
        assert!(!is_infra_exit_code(1));
        assert!(!is_infra_exit_code(0));
        let red = outcome(Some(101), false, None);
        assert!(infra_reason(&red).is_none());
        assert_eq!(status_of(&red, false).0, verify_runs::STATUS_FAILED);
    }

    #[test]
    fn a_unit_timeout_is_an_infra_failure() {
        let o = outcome(None, true, None);
        assert!(infra_reason(&o).unwrap().contains("unit timeout"));
        assert_eq!(status_of(&o, false).0, verify_runs::STATUS_ERRORED);
    }

    #[tokio::test]
    async fn an_infra_failure_is_requeued_a_bounded_number_of_times() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        let id = ex
            .submit(request(wt.path(), &["git", "--version"], None, 0))
            .await
            .unwrap()
            .id;
        for attempt in 0..verify_runs::MAX_INFRA_RETRIES {
            verify_runs::claim(&ex.pool, id).await.unwrap().unwrap();
            assert!(
                verify_runs::requeue_infra(&ex.pool, id).await.unwrap(),
                "attempt {attempt}"
            );
            let state = ex.get(id).await.unwrap().unwrap();
            assert_eq!(state.status, verify_runs::STATUS_QUEUED);
        }
        verify_runs::claim(&ex.pool, id).await.unwrap().unwrap();
        assert!(!verify_runs::requeue_infra(&ex.pool, id).await.unwrap());
        assert_eq!(
            ex.get(id).await.unwrap().unwrap().status,
            verify_runs::STATUS_RUNNING
        );
    }

    #[tokio::test]
    async fn units_beyond_the_global_cap_stay_queued() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let config = VerifyConfig {
            max_concurrent_units: 2,
            ..VerifyConfig::default()
        };
        let ex = Executor::new(test_pool().await, config, Some(root.path().to_path_buf()));
        // Two units already running (as far as the cap is concerned).
        ex.lock().units = 2;
        let id = ex
            .submit(request(wt.path(), &["git", "--version"], None, 0))
            .await
            .unwrap()
            .id;
        assert_eq!(ex.start_ready().await, 0);
        let state = ex.get(id).await.unwrap().unwrap();
        assert_eq!(state.status, verify_runs::STATUS_QUEUED);
        // A slot frees up: the queued unit runs, it was never failed.
        ex.lock().units = 1;
        assert_eq!(ex.start_ready().await, 1);
        assert_eq!(
            wait_terminal(&ex, id).await.status,
            verify_runs::STATUS_PASSED
        );
        assert_eq!(ex.lock().units, 1, "the finished unit gave its slot back");
    }

    #[tokio::test]
    async fn requeued_orphans_wait_their_turn_under_the_cap() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let config = VerifyConfig {
            max_concurrent_units: 1,
            ..VerifyConfig::default()
        };
        let ex = Executor::new(test_pool().await, config, Some(root.path().to_path_buf()));
        let mut ids = Vec::new();
        for n in 0..3 {
            let fingerprint = format!("fp{n}");
            let id = ex
                .submit(request(
                    wt.path(),
                    &["git", "--version"],
                    Some(&fingerprint),
                    0,
                ))
                .await
                .unwrap()
                .id;
            verify_runs::claim(&ex.pool, id).await.unwrap().unwrap();
            ids.push(id);
        }
        assert_eq!(ex.reap_orphans().await.unwrap(), 3);
        // The cap is full, so none of the requeued orphans starts from scratch yet.
        ex.lock().units = 1;
        assert_eq!(ex.start_ready().await, 0);
        for id in ids {
            let state = ex.get(id).await.unwrap().unwrap();
            assert_eq!(state.status, verify_runs::STATUS_QUEUED);
            assert_eq!(state.interruptions, 1);
        }
    }

    /// An executor whose stall window is short enough to test.
    async fn impatient_executor(root: &Path) -> Arc<Executor> {
        let config = VerifyConfig {
            stall_window_seconds: 3,
            ..VerifyConfig::default()
        };
        Executor::new(test_pool().await, config, Some(root.to_path_buf()))
    }

    /// Git's bash on Windows, where a bare `bash` may be WSL's.
    fn bash() -> String {
        if cfg!(windows) {
            crate::git_bash::resolve()
        } else {
            "bash".to_owned()
        }
    }

    #[tokio::test]
    async fn a_unit_that_sleeps_without_cpu_or_output_is_killed_as_infra() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = impatient_executor(root.path()).await;
        let id = ex
            .submit(request(
                wt.path(),
                &[&bash(), "-c", "echo begun; sleep 50"],
                None,
                1,
            ))
            .await
            .unwrap()
            .id;
        assert_eq!(ex.start_ready().await, 1);
        let state = wait_terminal(&ex, id).await;
        assert_eq!(
            state.status,
            verify_runs::STATUS_INFRA,
            "a stall measured nothing about the code"
        );
        assert_eq!(state.exit_code, None);
        assert_eq!(
            state.interruptions, 0,
            "a stalled unit is not requeued under load: one row, one run"
        );
        let tail = state.output_tail.unwrap();
        assert!(tail.contains("stalled: no CPU/output for"), "{tail}");
        assert!(tail.contains("begun"), "{tail}");
        let log = root
            .path()
            .join("verify-logs")
            .join(format!("verify-{id}.log"));
        let log = std::fs::read_to_string(log).unwrap();
        assert!(log.contains("begun") && log.contains("stalled:"), "{log}");
    }

    /// A unit the stall watch kills: the executor, its terminal row, its argv and worktree path;
    /// the dirs keep the log root and the worktree alive.
    async fn stalled_unit() -> (
        Arc<Executor>,
        State,
        Vec<String>,
        String,
        (tempfile::TempDir, tempfile::TempDir),
    ) {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = impatient_executor(root.path()).await;
        let argv = vec![bash(), "-c".to_owned(), "echo begun; sleep 50".to_owned()];
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        let id = ex
            .submit(request(wt.path(), &refs, Some("fp-stall"), 1))
            .await
            .unwrap()
            .id;
        assert_eq!(ex.start_ready().await, 1);
        let state = wait_terminal(&ex, id).await;
        let worktree = wt.path().to_string_lossy().into_owned();
        (ex, state, argv, worktree, (root, wt))
    }

    /// (b) `prior_run` must not answer a later request from a stall kill.
    #[tokio::test]
    async fn a_stalled_unit_is_never_replayed_by_prior_run() {
        let (ex, state, argv, worktree, _dirs) = stalled_unit().await;
        let prior = crate::verify::store::prior_run(
            &ex.pool,
            &worktree,
            Some("core"),
            "test",
            &argv,
            "fp-stall",
        )
        .await
        .unwrap();
        assert_eq!(state.status, verify_runs::STATUS_INFRA);
        assert!(
            prior.is_none(),
            "a daemon stall kill would be replayed as a red: {prior:?}"
        );
    }

    #[tokio::test]
    async fn a_stalled_unit_is_no_flaky_evidence() {
        use crate::verify::flaky::{Run, group_rates};
        let (_ex, state, _argv, _worktree, _dirs) = stalled_unit().await;
        let row = |id: i64, status: &str| Run {
            id,
            group_name: Some("core".to_owned()),
            sha: Some("sha".to_owned()),
            fingerprint: Some("fp-stall".to_owned()),
            status: status.to_owned(),
            requested_by: "agent".to_owned(),
        };
        let rates = group_rates(&[row(1, verify_runs::STATUS_PASSED), row(2, &state.status)]);
        let rate = &rates["core"];
        assert_eq!(rate.flaky, 0, "a stall is not a failure that then passed");
    }

    #[tokio::test]
    async fn a_stalled_unit_leaves_its_ticket_errored_which_both_drivers_read_as_unmeasured() {
        use crate::gate::GateOutcome;
        use crate::verify::ScopeVerdict;
        use crate::verify::store::{PlannedUnit, RequestRow};
        let (_ex, state, argv, worktree, _dirs) = stalled_unit().await;
        let request = RequestRow {
            id: 1,
            project_id: "proj".to_owned(),
            worktree,
            kind: "scope".to_owned(),
            scope: "full".to_owned(),
            base: None,
            priority: 0,
            caller: "owner".to_owned(),
            note: None,
            unclaimed: Vec::new(),
            plan: vec![PlannedUnit {
                group: Some("core".to_owned()),
                argv,
                why: "paths: a".to_owned(),
                fingerprint: Some("fp-stall".to_owned()),
                cacheable: true,
                run_id: Some(state.id),
                cached_from: None,
                skipped: None,
            }],
            created_at: String::new(),
            inherited_task_ids: Vec::new(),
            classification: None,
            probe_outcome: None,
        };
        let live = HashMap::from([(state.id, state)]);
        let ticket = crate::verify::plan::assemble(&request, &live);
        // (a) The post-land gate maps any verdict but `passed` / `failed` to `abandon_unmeasured`,
        // and the old stall-only `failed` is only read by tail: `errored` is unmeasured outright.
        assert_eq!(ticket.verdict.as_deref(), Some("errored"));
        // (e) The tree driver's gate: an `Errored` reason opening with the infrastructure marker is
        // load (`tree_job::retry::is_load_reason`), never the branch's own red.
        match crate::verify::scope_outcome(&ticket) {
            ScopeVerdict::Measured(GateOutcome::Errored { reason }) => {
                assert!(reason.starts_with(verify_runs::INFRA_MARKER), "{reason}");
            }
            other => panic!("a stall kill must be unmeasured, got {other:?}"),
        }
    }

    #[test]
    fn only_a_stall_or_a_pace_only_stop_is_infra() {
        for reason in [
            "stalled: no CPU/output for 10 min",
            "stalled: ran past the hard ceiling of 60 min",
            "gate stopped: 33% of normal speed (239 against 734 tests/min, 589 tests done)",
        ] {
            assert_eq!(
                stop_status(reason),
                (verify_runs::STATUS_INFRA, None),
                "{reason}"
            );
        }
        // Anti-goal: a stop on failing tests is the code's own red.
        for reason in [
            "gate stopped: 74% of 2100 tests failed",
            "gate stopped: 30% of normal speed (1 against 3 tests/min, 600 tests done); first failure: a::b",
        ] {
            assert_eq!(
                stop_status(reason),
                (verify_runs::STATUS_FAILED, None),
                "{reason}"
            );
        }
    }

    #[tokio::test]
    async fn a_busy_silent_unit_is_not_killed() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = impatient_executor(root.path()).await;
        let id = ex
            .submit(request(
                wt.path(),
                &[
                    &bash(),
                    "-c",
                    "end=$((SECONDS+8)); while ((SECONDS<end)); do :; done",
                ],
                None,
                1,
            ))
            .await
            .unwrap()
            .id;
        assert_eq!(ex.start_ready().await, 1);
        let state = wait_terminal(&ex, id).await;
        assert_eq!(state.status, verify_runs::STATUS_PASSED);
    }

    #[tokio::test]
    async fn a_submitted_unit_runs_and_passes() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        let submitted = ex
            .submit(request(wt.path(), &["git", "--version"], None, 0))
            .await
            .unwrap();
        assert!(!submitted.joined);
        assert_eq!(ex.start_ready().await, 1);
        let state = wait_terminal(&ex, submitted.id).await;
        assert_eq!(state.status, verify_runs::STATUS_PASSED);
        assert_eq!(state.exit_code, Some(0));
    }

    #[tokio::test]
    async fn an_orphaned_running_row_is_requeued_then_errored() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        // A `running` row with no task behind it: claimed, then the task was lost.
        let id = ex
            .submit(request(wt.path(), &["git", "--version"], None, 0))
            .await
            .unwrap()
            .id;
        verify_runs::claim(&ex.pool, id).await.unwrap().unwrap();
        assert_eq!(ex.reap_orphans().await.unwrap(), 1);
        let state = ex.get(id).await.unwrap().unwrap();
        assert_eq!(state.status, verify_runs::STATUS_QUEUED);
        assert_eq!(state.interruptions, 1);
        // A row this executor owns is left alone.
        ex.lock().live.insert(id);
        verify_runs::claim(&ex.pool, id).await.unwrap().unwrap();
        assert_eq!(ex.reap_orphans().await.unwrap(), 0);
        ex.lock().live.remove(&id);
        // Past the interruption limit it ends errored, never failed.
        sqlx::query("UPDATE verify_runs SET interruptions = ? WHERE id = ?")
            .bind(verify_runs::MAX_INTERRUPTIONS - 1)
            .bind(id)
            .execute(&ex.pool)
            .await
            .unwrap();
        assert_eq!(ex.reap_orphans().await.unwrap(), 1);
        let state = ex.get(id).await.unwrap().unwrap();
        assert_eq!(state.status, verify_runs::STATUS_ERRORED);
    }

    #[tokio::test]
    async fn a_long_expired_orphan_is_errored_and_a_recent_one_requeued() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        let old = ex
            .submit(request(wt.path(), &["git", "--version"], None, 0))
            .await
            .unwrap()
            .id;
        let recent = ex
            .submit(request(wt.path(), &["git", "--status"], None, 0))
            .await
            .unwrap()
            .id;
        verify_runs::claim(&ex.pool, old).await.unwrap().unwrap();
        verify_runs::claim(&ex.pool, recent).await.unwrap().unwrap();
        let twelve_hours_ago = (chrono::Utc::now() - chrono::Duration::hours(12)).to_rfc3339();
        sqlx::query("UPDATE verify_runs SET started_at = ? WHERE id = ?")
            .bind(twelve_hours_ago)
            .bind(old)
            .execute(&ex.pool)
            .await
            .unwrap();
        assert_eq!(ex.reap_orphans().await.unwrap(), 2);
        let old = ex.get(old).await.unwrap().unwrap();
        assert_eq!(old.status, verify_runs::STATUS_ERRORED);
        assert!(old.duration_ms.unwrap_or(0) > 0);
        assert!(old.output_tail.unwrap_or_default().contains("orphaned"));
        let recent = ex.get(recent).await.unwrap().unwrap();
        assert_eq!(recent.status, verify_runs::STATUS_QUEUED);
    }

    #[tokio::test]
    async fn a_failing_unit_is_recorded_as_failed() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        let argv = ["git", "definitely-not-a-git-subcommand"];
        let submitted = ex.submit(request(wt.path(), &argv, None, 0)).await.unwrap();
        assert_eq!(ex.start_ready().await, 1);
        let state = wait_terminal(&ex, submitted.id).await;
        assert_eq!(state.status, verify_runs::STATUS_FAILED);
        assert!(matches!(state.exit_code, Some(code) if code != 0));
    }

    #[tokio::test]
    async fn a_failed_unit_stores_the_test_ids_the_runner_printed() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = executor(2, root.path()).await;
        // `sh` is the portable shell the neighbouring tests of this module (runs.rs) use.
        let script = "printf 'test a::boom ... FAILED\\n\\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\\n'; exit 1";
        let argv = ["sh", "-c", script];
        let submitted = ex.submit(request(wt.path(), &argv, None, 0)).await.unwrap();
        assert_eq!(ex.start_ready().await, 1);

        let state = wait_terminal(&ex, submitted.id).await;

        assert_eq!(state.status, verify_runs::STATUS_FAILED);
        let failures = state.failed_tests.expect("ids stored");
        assert!(failures.tests.contains("a::boom"), "{failures:?}");
    }

    #[tokio::test]
    async fn a_passed_unit_and_a_failed_one_without_ids_store_none() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = executor(2, root.path()).await;
        for argv in [
            ["git", "--version"],
            ["git", "definitely-not-a-git-subcommand"],
        ] {
            let submitted = ex.submit(request(wt.path(), &argv, None, 0)).await.unwrap();
            assert_eq!(ex.start_ready().await, 1);
            let state = wait_terminal(&ex, submitted.id).await;
            assert_eq!(state.failed_tests, None, "{argv:?}");
        }
    }

    #[test]
    fn status_of_maps_every_outcome() {
        let timed = outcome(None, true, None);
        assert_eq!(status_of(&timed, false).0, verify_runs::STATUS_ERRORED);
        assert!(tail_of(&timed).starts_with("timed out after 3s"));

        let spawn_failed = outcome(None, false, Some("spawn failed"));
        assert_eq!(
            status_of(&spawn_failed, false).0,
            verify_runs::STATUS_ERRORED
        );
        assert!(tail_of(&spawn_failed).starts_with("spawn failed"));

        assert_eq!(
            status_of(&outcome(Some(0), false, None), false),
            (verify_runs::STATUS_PASSED, Some(0))
        );
        assert_eq!(
            status_of(&outcome(Some(2), false, None), false),
            (verify_runs::STATUS_FAILED, Some(2))
        );
        assert_eq!(
            status_of(&outcome(None, false, None), false),
            (verify_runs::STATUS_ERRORED, None)
        );
        // A long output pushes the head out of the recorded tail; the timeout is said at the end too.
        let text = tail_of(&timed);
        assert!(text.starts_with("timed out after 3s\nout"), "{text}");
        assert!(text.ends_with("[timed out after 3s]"), "{text}");
        assert_eq!(tail_of(&outcome(Some(0), false, None)), "out");
    }

    /// An `outcome` whose tail is the broker's spawn-failure line.
    fn spawn_failed_outcome(exit_code: Option<i32>) -> ArgvOutcome {
        ArgvOutcome {
            tail: "heavy: spawn failed: git: boom\n".into(),
            ..outcome(exit_code, false, None)
        }
    }

    #[test]
    fn a_broker_spawn_failure_is_errored_not_failed() {
        let (status, code) = status_of(&spawn_failed_outcome(Some(BROKER_SPAWN_FAILED_EXIT)), true);
        assert_eq!(status, verify_runs::STATUS_ERRORED);
        assert_eq!(code, Some(i64::from(BROKER_SPAWN_FAILED_EXIT)));
    }

    #[test]
    fn exit_71_without_the_marker_or_without_a_broker_stays_failed() {
        // Exit 71 behind the broker, but the tail does not carry the marker: the program itself
        // exited 71.
        assert_eq!(
            status_of(&outcome(Some(BROKER_SPAWN_FAILED_EXIT), false, None), true),
            (verify_runs::STATUS_FAILED, Some(71))
        );
        // The marker and exit 71 without a broker prefix: nothing wrote that marker on purpose.
        assert_eq!(
            status_of(&spawn_failed_outcome(Some(BROKER_SPAWN_FAILED_EXIT)), false),
            (verify_runs::STATUS_FAILED, Some(71))
        );
    }

    #[test]
    fn exit_75_without_a_broker_stays_failed() {
        // Through a broker 75 is `infra` (see the test below); without one it is the program's own.
        assert_eq!(
            status_of(
                &outcome(Some(BROKER_QUEUE_TIMEOUT_EXIT), false, None),
                false
            ),
            (verify_runs::STATUS_FAILED, Some(75))
        );
    }

    #[test]
    fn exit_127_through_the_broker_stays_failed() {
        // A wrapped program that is not found is the unit's own failure, not the broker's.
        assert_eq!(
            status_of(&spawn_failed_outcome(Some(127)), true),
            (verify_runs::STATUS_FAILED, Some(127))
        );
    }

    #[test]
    fn a_broker_queue_timeout_or_stall_is_infra_never_failed() {
        for code in [BROKER_QUEUE_TIMEOUT_EXIT, BROKER_STALLED_EXIT] {
            let broker_said = ArgvOutcome {
                tail: "heavy: QUEUE TIMEOUT\n".into(),
                ..outcome(Some(code), false, None)
            };
            assert_eq!(
                status_of(&broker_said, true),
                (verify_runs::STATUS_INFRA, Some(i64::from(code))),
                "exit {code} behind the broker measured nothing"
            );
        }
    }

    #[test]
    fn a_child_exiting_75_without_the_broker_line_stays_failed() {
        for code in [BROKER_QUEUE_TIMEOUT_EXIT, BROKER_STALLED_EXIT] {
            assert_eq!(
                status_of(&outcome(Some(code), false, None), true),
                (verify_runs::STATUS_FAILED, Some(i64::from(code))),
                "exit {code} from the gate script itself"
            );
        }
    }

    /// A gate's output when rustc ran out of memory: trimmed from a real log (the backtrace frames
    /// between the first line and cargo's report are cut).
    const RUSTC_OOM_TAIL: &str = "heavy: admitted after 1s in the queue\n   Compiling nucleos-core v0.1.0 (C:\\Projects\\core)\nmemory allocation of 1835008 bytes failed\nstack backtrace:\n   0:     0x7ffa7bc87dad - std::backtrace_rs::backtrace::win64::trace\n  92:     0x7ffabc319c6c - <unknown>\nerror: could not compile `nucleos-core` (lib)\n\nCaused by:\n  process didn't exit successfully: `sccache.exe rustc.exe --crate-name nucleos_core --edition=2024 core\\src\\lib.rs` (exit code: 0xc0000409, STATUS_STACK_BUFFER_OVERRUN)\nerror: command `cargo.exe test --no-run --message-format=json-render-diagnostics` exited with code 101\n";

    #[test]
    fn a_compiler_death_without_a_diagnostic_is_infra_not_failed() {
        let died = ArgvOutcome {
            tail: RUSTC_OOM_TAIL.into(),
            ..outcome(Some(101), false, None)
        };
        assert_eq!(
            status_of(&died, true),
            (verify_runs::STATUS_INFRA, Some(101))
        );
        assert_eq!(
            status_of(&died, false),
            (verify_runs::STATUS_INFRA, Some(101))
        );
        let tail = infra_tail(Some(101), &tail_of(&died));
        assert!(tail.starts_with(verify_runs::INFRA_MARKER), "{tail}");
    }

    #[test]
    fn a_compiler_death_beside_a_diagnostic_stays_failed() {
        for diagnostic in [
            "error[E0308]: mismatched types",
            "thread 'a::b' panicked at src/lib.rs:1:1",
            "test a::b ... FAILED",
        ] {
            let tail = format!("{diagnostic}\n{RUSTC_OOM_TAIL}");
            let red = ArgvOutcome {
                tail,
                ..outcome(Some(101), false, None)
            };
            assert_eq!(
                status_of(&red, true),
                (verify_runs::STATUS_FAILED, Some(101)),
                "{diagnostic}"
            );
        }
    }

    #[test]
    fn a_real_test_failure_stays_failed_behind_the_broker() {
        // Anti-goal: only the broker's own exits are "unmeasured"; a red is still a red.
        for code in [1, 2, 101, 127] {
            assert_eq!(
                status_of(&outcome(Some(code), false, None), true),
                (verify_runs::STATUS_FAILED, Some(i64::from(code))),
                "exit {code}"
            );
        }
    }

    #[test]
    fn exit_75_without_a_broker_is_the_programs_own_failure() {
        assert_eq!(
            status_of(&outcome(Some(75), false, None), false),
            (verify_runs::STATUS_FAILED, Some(75))
        );
    }

    #[test]
    fn an_infra_tail_opens_with_the_marker_the_driver_reads_as_load() {
        let tail = infra_tail(Some(75), "heavy: QUEUE TIMEOUT");
        assert!(tail.starts_with(verify_runs::INFRA_MARKER), "{tail}");
        assert!(
            tail.contains("exit 75") && tail.contains("QUEUE TIMEOUT"),
            "{tail}"
        );
    }

    #[tokio::test]
    async fn a_broker_that_cannot_start_the_unit_records_errored() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        // A stand-in broker: prints the spawn-failure line and exits 71, whatever follows it.
        let config = VerifyConfig {
            capacity: 2,
            broker_prefix: strings(&[
                "sh",
                "-c",
                "printf 'heavy: spawn failed: git: boom\n'; exit 71",
                "broker",
            ]),
            ..VerifyConfig::default()
        };
        let ex = Executor::new(test_pool().await, config, Some(root.path().to_path_buf()));
        let submitted = ex
            .submit(request(wt.path(), &["git", "--version"], None, 0))
            .await
            .unwrap();
        assert_eq!(ex.start_ready().await, 1);

        let state = wait_terminal(&ex, submitted.id).await;

        assert_eq!(state.status, verify_runs::STATUS_ERRORED);
        assert_eq!(state.exit_code, Some(i64::from(BROKER_SPAWN_FAILED_EXIT)));
    }

    /// An executor behind a stand-in broker that runs `script` (whatever argv follows is ignored).
    async fn brokered_executor(
        script: &str,
        root: &Path,
        book: Option<&Arc<AdmissionBook>>,
    ) -> Arc<Executor> {
        let config = VerifyConfig {
            capacity: 1,
            max_concurrent_units: 1,
            broker_prefix: strings(&["sh", "-c", script, "broker"]),
            ..VerifyConfig::default()
        };
        let mut ex = Executor::new(test_pool().await, config, Some(root.to_path_buf()));
        if let Some(book) = book {
            ex.share_budget(Arc::clone(book));
        }
        // Sole owner here, so the ceiling can be lowered for the test.
        Arc::get_mut(&mut ex).expect("sole owner").broker_ceiling = 8;
        ex
    }

    #[tokio::test]
    async fn behind_a_broker_units_ignore_the_cap_the_weight_and_the_shared_book() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        // The runs hold the whole shared budget: without a broker no unit could start.
        let book = private_book(1);
        assert!(matches!(book.request(1, "a", 1), Poll::Granted { .. }));
        let ex = brokered_executor("sleep 1", root.path(), Some(&book)).await;
        let mut ids = Vec::new();
        for _ in 0..3 {
            ids.push(
                ex.submit(request(wt.path(), &["git", "--version"], None, 1))
                    .await
                    .unwrap()
                    .id,
            );
        }
        // max_concurrent_units is 1 and capacity is 1, yet all three are handed to the broker.
        assert_eq!(ex.start_ready().await, 3);
        assert_eq!(book.free(), 0, "the shared book was not drawn");
        assert!(!book.snapshot().verify_demand, "no demand is raised either");
        for id in ids {
            assert_eq!(
                wait_terminal(&ex, id).await.status,
                verify_runs::STATUS_PASSED
            );
        }
        assert_eq!(ex.used_weight(), 0, "every reservation balanced");
        assert_eq!(ex.lock().units, 0);
    }

    #[tokio::test]
    async fn behind_a_broker_the_safety_ceiling_holds() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let mut ex = brokered_executor("sleep 1", root.path(), None).await;
        Arc::get_mut(&mut ex).expect("sole owner").broker_ceiling = 2;
        let mut ids = Vec::new();
        for _ in 0..3 {
            ids.push(
                ex.submit(request(wt.path(), &["git", "--version"], None, 0))
                    .await
                    .unwrap()
                    .id,
            );
        }
        assert_eq!(ex.start_ready().await, 2);
        let third = ex.get(ids[2]).await.unwrap().unwrap();
        assert_eq!(third.status, verify_runs::STATUS_QUEUED);
        wait_terminal(&ex, ids[0]).await;
        wait_terminal(&ex, ids[1]).await;
        assert_eq!(ex.start_ready().await, 1, "a freed slot admits the next");
        wait_terminal(&ex, ids[2]).await;
    }

    /// Makes `ex` read a broker that reports one free target slot and lists nothing.
    fn one_free_slot(ex: &Executor) {
        ex.share_broker_status(|| async {
            Some(
                serde_json::json!({"capacity": 8, "held_weight": 0, "queue": 0,
                                    "slots": {"total": 4, "free": 1}}),
            )
        });
    }

    #[tokio::test]
    async fn units_beyond_free_broker_slots_stay_queued() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = brokered_executor("sleep 1", root.path(), None).await;
        one_free_slot(&ex);
        let mut ids = Vec::new();
        for _ in 0..3 {
            ids.push(
                ex.submit(request(wt.path(), &["git", "--version"], None, 1))
                    .await
                    .unwrap()
                    .id,
            );
        }

        assert_eq!(ex.start_ready().await, 1);
        assert_eq!(
            ex.start_ready().await,
            0,
            "the unit on its way to the broker holds the free slot"
        );
        for id in &ids[1..] {
            let state = ex.get(*id).await.unwrap().unwrap();
            assert_eq!(state.status, verify_runs::STATUS_QUEUED);
        }
        wait_terminal(&ex, ids[0]).await;
    }

    #[tokio::test]
    async fn the_postmerge_gate_is_admitted_before_tree_scope_units() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = brokered_executor("sleep 1", root.path(), None).await;
        one_free_slot(&ex);
        let tree = ex
            .submit(request(wt.path(), &["git", "--version"], None, 1))
            .await
            .unwrap()
            .id;
        let mut postgate = request(wt.path(), &["git", "--version"], None, 1);
        postgate.requested_by = "postgate".to_owned();
        postgate.priority = verify_runs::PRIORITY_POSTGATE;
        let postgate = ex.submit(postgate).await.unwrap().id;

        assert_eq!(ex.start_ready().await, 1);
        let state = ex.get(tree).await.unwrap().unwrap();
        assert_eq!(state.status, verify_runs::STATUS_QUEUED);
        wait_terminal(&ex, postgate).await;
    }

    #[tokio::test]
    async fn a_broker_queue_timeout_requeues_the_unit() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = brokered_executor("exit 75", root.path(), None).await;
        let id = ex
            .submit(request(wt.path(), &["git", "--version"], None, 0))
            .await
            .unwrap()
            .id;
        assert_eq!(ex.start_ready().await, 1);
        let state = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let state = ex.get(id).await.unwrap().unwrap();
                if state.status != verify_runs::STATUS_RUNNING {
                    return state;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the unit did not leave running");
        assert_eq!(state.status, verify_runs::STATUS_QUEUED);
        assert_eq!(state.exit_code, None);
        assert_eq!(state.interruptions, 0, "a queue timeout spends no retry");
    }

    /// What a daemon that then dies leaves behind: a `running` row and the detached job it started,
    /// running `script` through the broker prefix. `ex` is the daemon that comes up after it.
    async fn left_running(ex: &Arc<Executor>, root: &Path, wt: &Path) -> (i64, PathBuf) {
        let id = ex
            .submit(request(wt, &["git", "--version"], None, 0))
            .await
            .unwrap()
            .id;
        let claimed = verify_runs::claim(&ex.pool, id).await.unwrap().unwrap();
        let base = job::new_base(root, id).unwrap();
        verify_runs::set_job(&ex.pool, id, &base.to_string_lossy())
            .await
            .unwrap();
        let (argv, _) = unit_argv_for(&ex.config.broker_prefix, &claimed.argv, wt, id, false);
        job::spawn(&base, &argv, wt, &[]).await.unwrap();
        (id, base)
    }

    /// How many times the script of [`left_running`] started.
    fn starts(wt: &Path) -> usize {
        std::fs::read_to_string(wt.join("starts"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    #[tokio::test]
    async fn a_restart_reattaches_to_a_running_broker_job() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let script = "echo x >> starts; while [ ! -f go ]; do sleep 0.1; done; echo finished-late";
        let ex = brokered_executor(script, root.path(), None).await;
        let (id, _) = left_running(&ex, root.path(), wt.path()).await;

        assert_eq!(
            verify_runs::requeue_interrupted(&ex.pool).await.unwrap(),
            (0, 0)
        );
        detached::reattach(&ex).await;
        {
            let state = ex.lock();
            assert!(state.live.contains(&id), "the reaper must see it as live");
            assert_eq!(state.brokered_units, 1, "it holds its broker slot");
        }
        std::fs::write(wt.path().join("go"), "").unwrap();

        let state = wait_terminal(&ex, id).await;
        assert_eq!(state.status, verify_runs::STATUS_PASSED);
        assert!(state.output_tail.unwrap().contains("finished-late"));
        assert_eq!(starts(wt.path()), 1, "the unit was not started again");
    }

    #[tokio::test]
    async fn a_restart_adopts_a_job_that_finished_while_down() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let script = "echo x >> starts; echo finished-while-down; exit 3";
        let ex = brokered_executor(script, root.path(), None).await;
        let (id, base) = left_running(&ex, root.path(), wt.path()).await;
        tokio::time::timeout(Duration::from_secs(60), async {
            while !matches!(job::state(&base), job::State::Finished(_)) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the job did not finish");

        assert_eq!(
            verify_runs::requeue_interrupted(&ex.pool).await.unwrap(),
            (0, 0)
        );
        detached::reattach(&ex).await;

        let state = wait_terminal(&ex, id).await;
        assert_eq!(state.status, verify_runs::STATUS_FAILED);
        assert_eq!(state.exit_code, Some(3));
        assert!(state.output_tail.unwrap().contains("finished-while-down"));
        assert_eq!(starts(wt.path()), 1, "the unit was not started again");
    }

    #[test]
    fn the_broker_ceiling_and_queue_wait() {
        assert_eq!(broker_ceiling_for(8), 16);
        assert_eq!(broker_ceiling_for(0), 1);
        let agent = strings(&["python", "heavy.py", "--agent", "x", "--"]);
        assert_eq!(broker_queue_wait_secs(&agent), 86_400);
        let caller = strings(&["python", "heavy.py", "--"]);
        assert_eq!(broker_queue_wait_secs(&caller), 86_400);
        let with = |tail: &[&str]| {
            let mut words = vec!["python", "heavy.py", "--agent", "x"];
            words.extend_from_slice(tail);
            strings(&words)
        };
        let capped = with(&["--wait-max", "3600", "--"]);
        assert_eq!(broker_queue_wait_secs(&capped), 3600);
        let inline = with(&["--wait-max=1200", "--"]);
        assert_eq!(broker_queue_wait_secs(&inline), 1200);
        let garbage = with(&["--wait-max", "soon", "--"]);
        assert_eq!(broker_queue_wait_secs(&garbage), 86_400);
        let zero = strings(&["python", "heavy.py", "--wait-max=0", "--"]);
        assert_eq!(broker_queue_wait_secs(&zero), 86_400);
        assert!(is_broker_queue_timeout(&outcome(Some(75), false, None)));
        assert!(!is_broker_queue_timeout(&outcome(Some(76), false, None)));
        assert!(!is_broker_queue_timeout(&outcome(Some(75), true, None)));
    }

    /// Waits until the row leaves `running` (it may come back `queued`).
    async fn leave_running(ex: &Arc<Executor>, id: i64) -> State {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let state = ex.get(id).await.unwrap().unwrap();
                if state.status != verify_runs::STATUS_RUNNING {
                    return state;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the unit did not leave running")
    }

    #[test]
    fn a_unit_is_brokered_by_the_prefix_the_default_broker_or_the_gate_script() {
        let wt = tempfile::tempdir().unwrap();
        let cargo = strings(&["cargo", "clippy"]);
        let gates = strings(&["bash", "scripts/gates.sh", "core"]);
        let git = strings(&["git", "--version"]);
        let none: Vec<String> = Vec::new();
        // No broker script in the worktree: only the gate script reaches a broker.
        assert_eq!(unit_broker_wait(&none, &cargo, wt.path(), 1), None);
        assert_eq!(unit_broker_wait(&none, &git, wt.path(), 1), None);
        assert_eq!(unit_broker_wait(&none, &gates, wt.path(), 1), Some(86_400));
        let windows_gates = strings(&["bash", "C:\\work\\scripts\\gates.sh", "core"]);
        assert_eq!(
            unit_broker_wait(&none, &windows_gates, wt.path(), 1),
            Some(86_400)
        );
        // The worktree ships the broker: a cargo unit gets the default prefix (with `--agent`).
        std::fs::create_dir_all(wt.path().join("scripts")).unwrap();
        std::fs::write(wt.path().join("scripts").join("heavy.py"), "").unwrap();
        assert_eq!(unit_broker_wait(&none, &cargo, wt.path(), 1), Some(86_400));
        assert_eq!(
            unit_broker_wait(&none, &git, wt.path(), 1),
            None,
            "not a cargo unit"
        );
        // A configured prefix covers every unit.
        let prefix = strings(&["python", "heavy.py", "--"]);
        assert_eq!(unit_broker_wait(&prefix, &git, wt.path(), 1), Some(86_400));
    }

    #[tokio::test]
    async fn a_brokered_unit_skips_the_cap_while_a_local_one_in_the_same_executor_keeps_it() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(wt.path().join("scripts")).unwrap();
        // A stand-in gate script: `sh scripts/gates.sh <area>` is brokered without any prefix.
        std::fs::write(wt.path().join("scripts").join("gates.sh"), "sleep 1\n").unwrap();
        let config = VerifyConfig {
            capacity: 1,
            max_concurrent_units: 1,
            ..VerifyConfig::default()
        };
        let ex = Executor::new(test_pool().await, config, Some(root.path().to_path_buf()));
        // The executor's own cap is full, so a local unit cannot start.
        ex.lock().units = 1;
        let local = ex
            .submit(request(wt.path(), &["git", "--version"], None, 1))
            .await
            .unwrap()
            .id;
        let mut gated = Vec::new();
        for area in ["core", "shell"] {
            gated.push(
                ex.submit(request(
                    wt.path(),
                    &["sh", "scripts/gates.sh", area],
                    None,
                    1,
                ))
                .await
                .unwrap()
                .id,
            );
        }
        assert_eq!(
            ex.start_ready().await,
            2,
            "both gate units pass the full cap"
        );
        assert_eq!(ex.lock().brokered_units, 2);
        assert_eq!(ex.used_weight(), 0, "a brokered unit holds no weight");
        assert_eq!(status_of_unit(&ex, local).await, verify_runs::STATUS_QUEUED);
        for id in gated {
            wait_terminal(&ex, id).await;
        }
        tokio::time::timeout(Duration::from_secs(60), async {
            while ex.lock().brokered_units != 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the brokered slots were not given back");
        assert_eq!(ex.lock().units, 1, "the local cap slot is untouched");
        // Once the cap frees up, the local unit starts as before.
        ex.lock().units = 0;
        assert_eq!(ex.start_ready().await, 1);
        wait_terminal(&ex, local).await;
    }

    #[tokio::test]
    async fn broker_queue_timeout_requeues_are_bounded() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = brokered_executor(
            "printf 'heavy: QUEUE TIMEOUT (exit 75, infra, retryable)\\n'; exit 75",
            root.path(),
            None,
        )
        .await;
        let id = ex
            .submit(request(wt.path(), &["git", "--version"], None, 0))
            .await
            .unwrap()
            .id;
        for round in 1..=MAX_QUEUE_TIMEOUT_REQUEUES {
            assert_eq!(ex.start_ready().await, 1, "round {round}");
            let state = leave_running(&ex, id).await;
            assert_eq!(state.status, verify_runs::STATUS_QUEUED, "round {round}");
        }
        // The next exit 75 is past the bound: the unit ends instead of looping for ever.
        assert_eq!(ex.start_ready().await, 1);
        let state = leave_running(&ex, id).await;
        assert_ne!(state.status, verify_runs::STATUS_QUEUED);
        assert_ne!(state.status, verify_runs::STATUS_PASSED);
        assert_eq!(state.interruptions, 0);
        // It ends unmeasured (infra), never as a red that a later gate would replay.
        assert_eq!(state.status, verify_runs::STATUS_INFRA);
        assert_eq!(state.exit_code, Some(75));
        assert!(
            state
                .output_tail
                .as_deref()
                .is_some_and(|tail| tail.starts_with(verify_runs::INFRA_MARKER)),
            "{:?}",
            state.output_tail
        );
    }

    #[tokio::test]
    async fn two_equal_submits_run_once() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        let argv = ["git", "--version"];
        let first = ex
            .submit(request(wt.path(), &argv, Some("fp"), 0))
            .await
            .unwrap();
        let second = ex
            .submit(request(wt.path(), &argv, Some("fp"), 0))
            .await
            .unwrap();
        assert_eq!(first.id, second.id);
        assert!(second.joined);
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM verify_runs")
            .fetch_one(&ex.pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);
    }

    /// Parks every unit of `wt` before it runs, its weight held, until `release_removal`: the
    /// unit waits on a warm dir the sweep is "removing".
    fn park(ex: &Arc<Executor>, root: &Path, wt: &Path) -> PathBuf {
        let dir = warm::worktree_dir(root, "proj", wt).unwrap();
        assert!(ex.try_reserve_removal(&dir));
        dir
    }

    #[tokio::test]
    async fn capacity_holds_back_what_does_not_fit() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = executor(2, root.path()).await;
        let parked = park(&ex, root.path(), wt.path());
        let argv = ["git", "--version"];
        let first = ex.submit(request(wt.path(), &argv, None, 2)).await.unwrap();
        let second = ex.submit(request(wt.path(), &argv, None, 2)).await.unwrap();
        // The first cannot finish (and give its weight back) while parked, so this is exact.
        assert_eq!(ex.start_ready().await, 1);
        assert_eq!(ex.lock().used, 2);
        let waiting = ex.get(second.id).await.unwrap().unwrap();
        assert_eq!(waiting.status, verify_runs::STATUS_QUEUED);
        ex.release_removal(&parked);
        wait_terminal(&ex, first.id).await;
    }

    #[tokio::test]
    async fn a_follow_up_submitted_since_the_check_is_picked_ahead_of_later_units() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        let t0 = now_ms() - 10_000;
        let argv = ["git", "--version"];
        // The check unit, enqueued at T0 and already finished.
        let check = verify_runs::enqueue(&ex.pool, &request(wt.path(), &argv, None, 1), t0)
            .await
            .unwrap();
        verify_runs::claim(&ex.pool, check.id)
            .await
            .unwrap()
            .unwrap();
        verify_runs::finish(
            &ex.pool,
            check.id,
            verify_runs::STATUS_PASSED,
            Some(0),
            1,
            None,
        )
        .await
        .unwrap();
        // Another branch's unit, queued 50 ms after the check.
        let other = verify_runs::enqueue(&ex.pool, &request(wt.path(), &argv, None, 1), t0 + 50)
            .await
            .unwrap();
        // The test step of the first branch is submitted later but keeps the check's position.
        let follow_up = ex
            .submit_since(request(wt.path(), &argv, None, 1), Some(t0))
            .await
            .unwrap();

        let queued = verify_runs::queued(&ex.pool).await.unwrap();
        let order: Vec<i64> = queued.iter().map(|q| q.id).collect();
        assert_eq!(order, vec![follow_up.id, other.id]);

        let candidates: Vec<Candidate> = queued
            .iter()
            .map(|q| Candidate {
                id: q.id,
                project: q.project_id.as_deref(),
                priority: q.priority,
                weight: q.weight,
                enqueued_ms: q.enqueued_ms,
            })
            .collect();
        let picked = verify_sched::pick(&candidates, 4, &HashMap::new(), now_ms(), 3_600_000);
        assert_eq!(picked, Some(follow_up.id));
    }

    async fn stored_enqueued_ms(ex: &Arc<Executor>, id: i64) -> i64 {
        sqlx::query_scalar("SELECT enqueued_ms FROM verify_runs WHERE id = ?")
            .bind(id)
            .fetch_one(&ex.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_since_later_than_now_is_clamped_to_now() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        let argv = ["git", "--version"];
        let before = now_ms();
        let future = ex
            .submit_since(request(wt.path(), &argv, None, 1), Some(before + 3_600_000))
            .await
            .unwrap();
        let after_future = now_ms();
        let stored = stored_enqueued_ms(&ex, future.id).await;
        assert!(
            stored >= before && stored <= after_future,
            "clamped to now, got {stored}"
        );

        let plain = ex
            .submit_since(request(wt.path(), &argv, None, 1), None)
            .await
            .unwrap();
        let stored = stored_enqueued_ms(&ex, plain.id).await;
        assert!(
            stored >= after_future && stored <= now_ms(),
            "no since means now, got {stored}"
        );
    }

    #[tokio::test]
    async fn a_row_heavier_than_the_capacity_still_starts() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = executor(2, root.path()).await;
        let parked = park(&ex, root.path(), wt.path());
        // Queued straight to the table, as if under an older, larger capacity.
        let row = request(wt.path(), &["git", "--version"], None, 4);
        let queued = verify_runs::enqueue(&ex.pool, &row, now_ms())
            .await
            .unwrap();
        assert_eq!(ex.start_ready().await, 1);
        assert_eq!(ex.lock().used, 2);
        ex.release_removal(&parked);
        wait_terminal(&ex, queued.id).await;
    }

    type Setting = Arc<Mutex<Option<VerifyConfig>>>;

    fn settings(capacity: u32, unit_timeout_seconds: u64) -> VerifyConfig {
        VerifyConfig {
            capacity,
            unit_timeout_seconds,
            ..VerifyConfig::default()
        }
    }

    /// An executor whose capacity and unit timeout follow `setting` live; `None` there means
    /// "nothing new", so the initial config stays.
    async fn live_executor(initial: VerifyConfig, root: &Path, setting: &Setting) -> Arc<Executor> {
        let reader = Arc::clone(setting);
        let source: crate::verify::live::Source = Arc::new(move || reader.lock().unwrap().clone());
        Executor::with_limits_source(test_pool().await, initial, Some(root.to_path_buf()), source)
    }

    async fn status_of_unit(ex: &Arc<Executor>, id: i64) -> String {
        ex.get(id).await.unwrap().unwrap().status
    }

    /// Waits until every reservation has been given back.
    async fn wait_idle(ex: &Arc<Executor>) {
        tokio::time::timeout(Duration::from_secs(60), async {
            while ex.lock().used != 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the reservations were not released in time");
    }

    #[tokio::test]
    async fn lowering_capacity_admits_nothing_new_and_kills_nothing() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let setting: Setting = Arc::new(Mutex::new(None));
        let ex = live_executor(settings(3, 600), root.path(), &setting).await;
        let parked = park(&ex, root.path(), wt.path());
        let argv = ["git", "--version"];
        let mut running = Vec::new();
        for _ in 0..3 {
            running.push(ex.submit(request(wt.path(), &argv, None, 1)).await.unwrap());
        }
        // Parked on the warm dir, so all three hold their weight and stay running.
        assert_eq!(ex.start_ready().await, 3);
        assert_eq!(ex.lock().used, 3);
        let waiting = ex.submit(request(wt.path(), &argv, None, 1)).await.unwrap();

        *setting.lock().unwrap() = Some(settings(1, 600));
        assert_eq!(
            ex.start_ready().await,
            0,
            "used 3 + 1 does not fit the new capacity of 1"
        );
        assert_eq!(ex.lock().used, 3, "the running units keep their weight");
        for unit in &running {
            assert_eq!(
                status_of_unit(&ex, unit.id).await,
                verify_runs::STATUS_RUNNING,
                "a running unit is not touched by the lower capacity"
            );
        }
        assert_eq!(
            status_of_unit(&ex, waiting.id).await,
            verify_runs::STATUS_QUEUED
        );

        ex.release_removal(&parked);
        for unit in &running {
            let done = wait_terminal(&ex, unit.id).await;
            assert_eq!(done.status, verify_runs::STATUS_PASSED);
        }
        wait_idle(&ex).await;
        assert_eq!(ex.start_ready().await, 1, "it fits once the units are done");
        let done = wait_terminal(&ex, waiting.id).await;
        assert_eq!(done.status, verify_runs::STATUS_PASSED);
    }

    #[tokio::test]
    async fn raising_capacity_admits_the_queued_unit_on_the_next_pass() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let setting: Setting = Arc::new(Mutex::new(None));
        let ex = live_executor(settings(1, 600), root.path(), &setting).await;
        let parked = park(&ex, root.path(), wt.path());
        let argv = ["git", "--version"];
        let first = ex.submit(request(wt.path(), &argv, None, 1)).await.unwrap();
        let second = ex.submit(request(wt.path(), &argv, None, 1)).await.unwrap();
        assert_eq!(ex.start_ready().await, 1);
        assert_eq!(
            status_of_unit(&ex, second.id).await,
            verify_runs::STATUS_QUEUED
        );

        *setting.lock().unwrap() = Some(settings(2, 600));
        assert_eq!(ex.start_ready().await, 1, "the raised capacity has room");
        assert_eq!(ex.lock().used, 2);
        assert_eq!(
            status_of_unit(&ex, second.id).await,
            verify_runs::STATUS_RUNNING
        );
        ex.release_removal(&parked);
        wait_terminal(&ex, first.id).await;
        wait_terminal(&ex, second.id).await;
    }

    #[tokio::test]
    async fn an_invalid_setting_keeps_the_last_good_capacity() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let setting: Setting = Arc::new(Mutex::new(None));
        let ex = live_executor(settings(2, 600), root.path(), &setting).await;
        let parked = park(&ex, root.path(), wt.path());
        let argv = ["git", "--version"];
        let first = ex.submit(request(wt.path(), &argv, None, 1)).await.unwrap();
        assert_eq!(ex.start_ready().await, 1);

        // Capacity 0 is rejected by `VerifyConfig::check`: the capacity of 2 stays.
        *setting.lock().unwrap() = Some(settings(0, 600));
        let second = ex.submit(request(wt.path(), &argv, None, 1)).await.unwrap();
        assert_eq!(
            ex.start_ready().await,
            1,
            "the old capacity of 2 still has room for a second unit"
        );
        assert_eq!(ex.lock().used, 2);
        let third = ex.submit(request(wt.path(), &argv, None, 1)).await.unwrap();
        assert_eq!(ex.start_ready().await, 0, "and not for a third");
        assert_eq!(
            status_of_unit(&ex, third.id).await,
            verify_runs::STATUS_QUEUED
        );
        ex.release_removal(&parked);
        wait_terminal(&ex, first.id).await;
        wait_terminal(&ex, second.id).await;
        wait_idle(&ex).await;
        assert_eq!(ex.start_ready().await, 1);
        wait_terminal(&ex, third.id).await;
    }

    async fn stored_timeout_ms(ex: &Arc<Executor>, id: i64) -> Option<i64> {
        sqlx::query_scalar("SELECT timeout_ms FROM verify_runs WHERE id = ?")
            .bind(id)
            .fetch_one(&ex.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_unit_submitted_after_the_timeout_changed_gets_the_new_one() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let setting: Setting = Arc::new(Mutex::new(None));
        let ex = live_executor(settings(4, 600), root.path(), &setting).await;
        let argv = ["git", "--version"];
        let diff_request = || Request {
            scope: "diff".to_owned(),
            ..request(wt.path(), &argv, None, 0)
        };
        let before = ex.submit(diff_request()).await.unwrap();

        *setting.lock().unwrap() = Some(settings(4, 30));
        let after = ex.submit(diff_request()).await.unwrap();

        assert_eq!(stored_timeout_ms(&ex, before.id).await, Some(600_000));
        assert_eq!(stored_timeout_ms(&ex, after.id).await, Some(30_000));
    }

    #[tokio::test]
    async fn a_unit_waits_while_its_warm_dir_is_being_removed() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        let parked = park(&ex, root.path(), wt.path());
        let submitted = ex
            .submit(request(wt.path(), &["git", "--version"], None, 0))
            .await
            .unwrap();
        assert_eq!(ex.start_ready().await, 1);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let state = ex.get(submitted.id).await.unwrap().unwrap();
        assert_eq!(state.status, verify_runs::STATUS_RUNNING);
        assert!(!ex.lock().in_use.contains_key(&parked));
        ex.release_removal(&parked);
        let state = wait_terminal(&ex, submitted.id).await;
        assert_eq!(state.status, verify_runs::STATUS_PASSED);
    }

    #[tokio::test]
    async fn the_idle_poll_is_slow_and_the_busy_poll_is_fast() {
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        assert_eq!(ex.poll_interval(), IDLE_POLL);
        ex.lock().used = 1;
        assert_eq!(ex.poll_interval(), POLL);
        ex.lock().used = 0;
        ex.lock().removing.insert(root.path().join("d"));
        assert_eq!(ex.poll_interval(), POLL);
    }

    #[tokio::test]
    async fn a_submit_is_started_by_the_wake_not_the_idle_poll() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        assert!(IDLE_POLL >= Duration::from_secs(30));
        let worker = tokio::spawn(run_executor(Arc::clone(&ex)));
        // Let the worker reach its (30 s) idle sleep before anything is queued.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let submitted = ex
            .submit(request(wt.path(), &["git", "--version"], None, 0))
            .await
            .unwrap();
        let state = wait_terminal(&ex, submitted.id).await;
        assert_eq!(state.status, verify_runs::STATUS_PASSED);
        worker.abort();
    }

    /// An executor of `capacity` that shares `book` with the runs' admission.
    async fn sharing(capacity: u32, root: &Path, book: &Arc<AdmissionBook>) -> Arc<Executor> {
        let ex = executor(capacity, root).await;
        ex.share_budget(Arc::clone(book));
        ex
    }

    fn private_book(capacity: u32) -> Arc<AdmissionBook> {
        Arc::new(AdmissionBook::new(
            capacity,
            Duration::from_secs(900),
            Duration::from_secs(7200),
        ))
    }

    #[tokio::test]
    async fn a_unit_waits_while_runs_hold_the_shared_budget() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let book = private_book(1);
        // A heavy command of a run holds the whole shared budget; the executor alone has room.
        assert!(matches!(book.request(1, "a", 1), Poll::Granted { .. }));
        let ex = sharing(4, root.path(), &book).await;
        let submitted = ex
            .submit(request(wt.path(), &["git", "--version"], None, 1))
            .await
            .unwrap();
        assert_eq!(ex.start_ready().await, 0);
        assert_eq!(ex.lock().used, 0, "a refused take leaves no weight behind");
        let waiting = ex.get(submitted.id).await.unwrap().unwrap();
        assert_eq!(waiting.status, verify_runs::STATUS_QUEUED);

        assert!(book.release(1, "a"));
        assert_eq!(ex.start_ready().await, 1);
        let state = wait_terminal(&ex, submitted.id).await;
        assert_eq!(state.status, verify_runs::STATUS_PASSED);
        assert_eq!(book.free(), 1, "the unit gives its grant back when it ends");
    }

    #[tokio::test]
    async fn a_unit_the_shared_budget_cannot_fit_raises_demand() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let book = private_book(2);
        assert!(matches!(book.request(1, "a", 1), Poll::Granted { .. }));
        let ex = sharing(4, root.path(), &book).await;
        // Two units wide: the executor fits it, the shared budget (one free) does not.
        let submitted = ex
            .submit(request(wt.path(), &["git", "--version"], None, 2))
            .await
            .unwrap();
        assert_eq!(ex.start_ready().await, 0);
        assert!(
            book.snapshot().verify_demand,
            "a unit that only the shared budget holds back must hold the runs back in turn"
        );

        assert!(book.release(1, "a"));
        assert_eq!(ex.start_ready().await, 1);
        assert!(
            !book.snapshot().verify_demand,
            "demand drops once the queue is empty"
        );
        wait_terminal(&ex, submitted.id).await;
    }

    #[tokio::test]
    async fn a_unit_heavier_than_the_shared_book_still_starts() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let book = private_book(1);
        let ex = sharing(4, root.path(), &book).await;
        // Two units wide, but the shared book holds one: it is charged the book's whole capacity.
        let submitted = ex
            .submit(request(wt.path(), &["git", "--version"], None, 2))
            .await
            .unwrap();
        assert_eq!(ex.start_ready().await, 1);
        assert!(
            !book.snapshot().verify_demand,
            "a unit that fits once clamped must not hold the runs back"
        );
        let state = wait_terminal(&ex, submitted.id).await;
        assert_eq!(state.status, verify_runs::STATUS_PASSED);
        assert_eq!(book.free(), 1, "the unit gives its grant back when it ends");
    }

    #[tokio::test]
    async fn a_dir_in_use_cannot_be_reserved_for_removal() {
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        let dir = root.path().join("warm/proj/abc");
        ex.lock().in_use.insert(dir.clone(), 1);
        assert!(!ex.try_reserve_removal(&dir));
        assert!(!ex.lock().removing.contains(&dir));
        ex.lock().in_use.clear();
        assert!(ex.try_reserve_removal(&dir));
        ex.release_removal(&dir);
        assert!(ex.lock().removing.is_empty());
    }

    /// A brokered unit's dir with its start marker, held the way `hold_dir_queued` holds it.
    fn hold_queued(ex: &Arc<Executor>, root: &Path, unit: i64) -> (PathBuf, warm::StartMarker) {
        let dir = root.join("warm/proj/abc");
        let marker = warm::StartMarker::new(root, "proj", unit).unwrap();
        marker.reset().unwrap();
        ex.lock()
            .queued
            .entry(dir.clone())
            .or_default()
            .push(marker.clone());
        (dir, marker)
    }

    fn touch(marker: &warm::StartMarker, suffix: &str) {
        let mut name = marker.base().as_os_str().to_os_string();
        name.push(suffix);
        std::fs::write(name, "").unwrap();
    }

    #[tokio::test]
    async fn a_brokered_dir_is_removable_only_while_its_job_is_queued() {
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        let (dir, marker) = hold_queued(&ex, root.path(), 1);
        let guard = warm::removal_guard(&dir).unwrap();

        // A broker that wrote nothing (an older heavy.py, none at all) pins the dir.
        assert!(!ex.try_reserve_removal(&dir));
        assert!(!ex.lock().removing.contains(&dir));
        assert!(!guard.exists());

        // Queued in the broker: the sweep may take it, and the guard is up until it lets go.
        touch(&marker, ".seen");
        assert!(ex.try_reserve_removal(&dir));
        assert!(guard.exists());
        ex.release_removal(&dir);
        assert!(!guard.exists());
        assert!(ex.lock().removing.is_empty());

        // Admitted: pinned for good, and the refused attempt leaves no guard behind.
        touch(&marker, ".started");
        assert!(!ex.try_reserve_removal(&dir));
        assert!(!guard.exists());
        assert!(ex.lock().removing.is_empty());
    }

    #[tokio::test]
    async fn one_started_unit_pins_a_dir_its_queued_neighbour_shares() {
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        let (dir, first) = hold_queued(&ex, root.path(), 1);
        let second = warm::StartMarker::new(root.path(), "proj", 2).unwrap();
        second.reset().unwrap();
        ex.lock().queued.get_mut(&dir).unwrap().push(second.clone());
        touch(&first, ".seen");
        touch(&second, ".seen");
        touch(&second, ".started");
        assert!(!ex.try_reserve_removal(&dir));
    }

    /// The sweep and a broker admitting a job at the same moment: the job is either seen as
    /// started (the sweep keeps the dir) or waits for the guard to drop before it spawns. This
    /// plays `heavy.py`'s side (create `.started`, then wait out the guard) against the sweep's.
    #[tokio::test]
    async fn an_admission_and_a_removal_serialize() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Barrier, mpsc};

        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        let (dir, marker) = hold_queued(&ex, root.path(), 1);
        let guard = warm::removal_guard(&dir).unwrap();
        for _ in 0..200 {
            marker.reset().unwrap();
            touch(&marker, ".seen");
            let spawned = Arc::new(AtomicBool::new(false));
            let barrier = Arc::new(Barrier::new(2));
            let (tx, rx) = mpsc::channel();
            let broker = {
                let (marker, guard) = (marker.clone(), guard.clone());
                let (spawned, barrier) = (Arc::clone(&spawned), Arc::clone(&barrier));
                std::thread::spawn(move || {
                    barrier.wait();
                    let mut name = marker.base().as_os_str().to_os_string();
                    name.push(".started");
                    std::fs::write(name, "").unwrap();
                    let give_up = Instant::now() + Duration::from_secs(10);
                    while guard.exists() && Instant::now() < give_up {
                        std::thread::yield_now();
                    }
                    spawned.store(true, Ordering::SeqCst);
                    tx.send(()).unwrap();
                })
            };
            barrier.wait();
            if ex.try_reserve_removal(&dir) {
                // Removing: the job must not have spawned its command yet.
                std::thread::sleep(Duration::from_millis(1));
                assert!(
                    !spawned.load(Ordering::SeqCst),
                    "a job spawned while its dir was being removed"
                );
                ex.release_removal(&dir);
            }
            rx.recv_timeout(Duration::from_secs(15)).unwrap();
            broker.join().unwrap();
            assert!(!guard.exists());
            assert!(ex.lock().removing.is_empty());
        }
    }

    #[tokio::test]
    async fn a_queued_hold_waits_out_a_removal_and_clears_its_marker_on_drop() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        let dir = warm::worktree_dir(root.path(), "proj", wt.path()).unwrap();
        let marker = warm::StartMarker::new(root.path(), "proj", 9).unwrap();
        marker.reset().unwrap();
        touch(&marker, ".seen");
        let mut reservation = Reservation {
            executor: Arc::clone(&ex),
            id: 9,
            cancel: Arc::new(Notify::new()),
            weight: 0,
            brokered: true,
            project: None,
            dirs: Vec::new(),
            queued: Vec::new(),
            _admission: None,
        };

        assert!(ex.try_reserve_removal(&dir));
        let held = tokio::time::timeout(
            Duration::from_millis(300),
            reservation.hold_dir_queued(dir.clone(), marker.clone()),
        )
        .await;
        assert!(held.is_err(), "the hold must wait while the dir is removed");
        ex.release_removal(&dir);

        reservation
            .hold_dir_queued(dir.clone(), marker.clone())
            .await;
        assert!(!ex.lock().in_use.contains_key(&dir), "queued, not pinned");
        assert_eq!(ex.lock().queued[&dir], vec![marker.clone()]);
        assert!(ex.try_reserve_removal(&dir));
        ex.release_removal(&dir);

        drop(reservation);
        assert!(ex.lock().queued.is_empty());
        assert!(!marker.is_queued(), "the unit's marker files are cleared");
    }

    #[tokio::test]
    async fn an_old_reservation_dropping_leaves_the_reclaimed_units_marker_alone() {
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        let dir = root.path().join("warm/proj/abc");
        let reservation = |marker: &warm::StartMarker| Reservation {
            executor: Arc::clone(&ex),
            id: 9,
            cancel: Arc::new(Notify::new()),
            weight: 0,
            brokered: true,
            project: None,
            dirs: Vec::new(),
            queued: vec![(dir.clone(), marker.clone())],
            _admission: None,
        };
        let old = warm::StartMarker::new(root.path(), "proj", 9).unwrap();
        let new = warm::StartMarker::new(root.path(), "proj", 9).unwrap();
        old.reset().unwrap();
        new.reset().unwrap();
        touch(&new, ".seen");
        touch(&new, ".started");
        ex.lock()
            .queued
            .entry(dir.clone())
            .or_default()
            .extend([old.clone(), new.clone()]);

        drop(reservation(&old));

        assert_eq!(ex.lock().queued[&dir], vec![new.clone()]);
        assert!(new.has_started(), "the new claim's files survive");
        assert!(
            !ex.try_reserve_removal(&dir),
            "the new claim still pins the dir"
        );
    }

    #[tokio::test]
    async fn a_sweep_of_two_homes_removes_an_orphan_from_the_second() {
        use super::warm_sweep::{sweep_all, sweep_homes};
        let moved = tempfile::tempdir().unwrap();
        let machine = tempfile::tempdir().unwrap();
        let ex = executor(4, moved.path()).await;
        let orphan = machine.path().join("warm/proj/abc");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(
            orphan.join(warm::MARKER_WORKTREE),
            machine
                .path()
                .join("no-such-worktree")
                .to_string_lossy()
                .as_ref(),
        )
        .unwrap();
        std::fs::write(orphan.join(warm::MARKER_USED), "0").unwrap();

        let homes = sweep_homes(moved.path(), machine.path());
        assert_eq!(homes.len(), 2);
        // The same home twice is swept once.
        assert_eq!(sweep_homes(moved.path(), moved.path()).len(), 1);

        let removed = sweep_all(&ex, &homes, machine.path(), &ex.config);
        assert_eq!(removed, vec![orphan.clone()]);
        assert!(!orphan.exists());
    }

    #[tokio::test]
    async fn a_sweep_over_the_cap_skips_a_held_dir_and_reports_it() {
        use super::warm_sweep::sweep_all_counted;
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let config = VerifyConfig {
            disk_cap_gb: 0,
            ..VerifyConfig::default()
        };
        let ex = Executor::new(test_pool().await, config, Some(root.path().to_path_buf()));
        let make = |id: &str| {
            let dir = root.path().join("warm/proj").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(warm::MARKER_WORKTREE),
                wt.path().to_string_lossy().as_ref(),
            )
            .unwrap();
            std::fs::write(dir.join(warm::MARKER_USED), "10").unwrap();
            std::fs::write(dir.join("data"), vec![0u8; 100]).unwrap();
            dir
        };
        let held = make("held");
        let free = make("free");
        ex.lock().in_use.insert(held.clone(), 1);

        let homes = vec![root.path().to_path_buf()];
        let (removed, skipped) = sweep_all_counted(&ex, &homes, root.path(), &ex.config);
        assert_eq!(removed, vec![free.clone()]);
        assert_eq!(skipped.in_use, 1);
        assert!(held.exists() && !free.exists());

        // Once the unit lets go, the next sweep reclaims the dir.
        ex.lock().in_use.clear();
        let (removed, _) = sweep_all_counted(&ex, &homes, root.path(), &ex.config);
        assert_eq!(removed, vec![held.clone()]);
    }

    fn bare_reservation(ex: &Arc<Executor>) -> Reservation {
        Reservation {
            executor: Arc::clone(ex),
            id: 0,
            cancel: Arc::new(Notify::new()),
            weight: 0,
            brokered: true,
            project: None,
            dirs: Vec::new(),
            queued: Vec::new(),
            _admission: None,
        }
    }

    #[tokio::test]
    async fn a_panicking_sweep_releases_its_dir_and_wakes_the_hold() {
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        let dir = root.path().join("warm/proj/abc");
        let (reserved, is_reserved) = std::sync::mpsc::channel();
        let (go, may_panic) = std::sync::mpsc::channel::<()>();
        let (sweeper, swept) = (Arc::clone(&ex), dir.clone());
        let sweep = std::thread::spawn(move || {
            let _removal = sweeper.reserve_removal(&swept).expect("free dir");
            reserved.send(()).unwrap();
            may_panic.recv().unwrap();
            panic!("sweep failed between reserve and release");
        });
        is_reserved.recv().unwrap();

        let mut reservation = bare_reservation(&ex);
        let wanted = dir.clone();
        let hold = tokio::spawn(async move {
            reservation.hold_dir(wanted).await;
            reservation
        });
        // One turn of the current-thread runtime parks the hold on the removal.
        tokio::task::yield_now().await;
        assert!(!hold.is_finished(), "the hold must wait out the removal");

        go.send(()).unwrap();
        assert!(sweep.join().is_err(), "the sweep panicked");
        let held = hold.await.unwrap();
        assert!(ex.lock().removing.is_empty());
        assert_eq!(ex.lock().in_use[&dir], 1);
        drop(held);
    }

    #[tokio::test]
    async fn the_supervisor_restarts_an_executor_that_panicked() {
        use std::sync::atomic::Ordering;

        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let restarted = Arc::new(Notify::new());
        let (count, signal) = (Arc::clone(&starts), Arc::clone(&restarted));
        let supervisor = tokio::spawn(supervise(move || {
            let (count, signal) = (Arc::clone(&count), Arc::clone(&signal));
            async move {
                if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("first run fails");
                }
                signal.notify_one();
                std::future::pending::<()>().await;
            }
        }));

        restarted.notified().await;
        assert_eq!(starts.load(Ordering::SeqCst), 2);
        supervisor.abort();
    }

    /// `.held` stays while any unit holds the dir and goes with the last one, which also
    /// refreshes `.last_used`.
    #[tokio::test]
    async fn the_last_holder_removes_held_and_refreshes_last_used() {
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        let dir = root.path().join("warm/proj/abc");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(warm::MARKER_HELD), "1").unwrap();
        std::fs::write(dir.join(warm::MARKER_USED), "5").unwrap();
        let (mut a, mut b) = (bare_reservation(&ex), bare_reservation(&ex));
        a.hold_dir(dir.clone()).await;
        b.hold_dir(dir.clone()).await;
        drop(a);
        assert!(dir.join(warm::MARKER_HELD).exists());
        drop(b);
        assert!(!dir.join(warm::MARKER_HELD).exists());
        let used: u128 = std::fs::read_to_string(dir.join(warm::MARKER_USED))
            .unwrap()
            .parse()
            .unwrap();
        assert!(used > 5);
    }

    /// A dir the evictor already removed stays gone when its last holder lets go.
    #[tokio::test]
    async fn releasing_a_dir_that_is_gone_recreates_nothing() {
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        let dir = root.path().join("warm/proj/abc");
        let mut r = bare_reservation(&ex);
        r.hold_dir(dir.clone()).await;
        drop(r);
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn a_sweep_does_not_overlap_another() {
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        let running = Sweeping::start(&ex).expect("the first sweep starts");
        assert!(Sweeping::start(&ex).is_none());
        drop(running);
        assert!(Sweeping::start(&ex).is_some());
    }

    #[test]
    fn weight_of_charges_cargo_double() {
        assert_eq!(weight_of(&strings(&["cargo", "test"]), 4), 2);
        assert_eq!(weight_of(&strings(&["C:\\x\\cargo.exe", "test"]), 4), 2);
        assert_eq!(weight_of(&strings(&["CARGO.EXE"]), 4), 2);
        assert_eq!(weight_of(&strings(&["git", "status"]), 4), 1);
        assert_eq!(weight_of(&strings(&["cargo"]), 1), 1);
    }

    #[tokio::test]
    async fn a_unit_gets_its_warm_env() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let map = concat!(
            "version: 1\n",
            "tests:\n",
            "  groups:\n",
            "    core:\n",
            "      paths: [core/]\n",
            "      command: cargo test -p nucleos-core\n",
            "  warm:\n",
            "    NUCLEOS_PROBE_DIR:\n",
            "      dir: probe\n",
        );
        std::fs::write(wt.path().join(tests_map::MAP_FILE), map).unwrap();
        let ex = executor(4, root.path()).await;
        let claimed = Claimed {
            id: 0,
            project_id: Some("proj".to_owned()),
            worktree: wt.path().to_string_lossy().into_owned(),
            requested_by: "agent".to_owned(),
            argv: strings(&["git", "--version"]),
            weight: 1,
            timeout_ms: 1000,
        };
        let env = ex.warm_env(&claimed).await;
        let expected = warm::worktree_dir(root.path(), "proj", wt.path())
            .unwrap()
            .join("probe");
        let value = env
            .iter()
            .find(|(var, _)| var == "NUCLEOS_PROBE_DIR")
            .map(|(_, value)| PathBuf::from(value))
            .expect("NUCLEOS_PROBE_DIR is in the env");
        assert_eq!(value, expected);
        assert!(expected.is_dir());
    }

    /// A moved warm home takes the warm dirs; the machine root keeps none of them.
    #[tokio::test]
    async fn warm_env_lives_under_the_warm_home_when_one_is_given() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let map = concat!(
            "version: 1\n",
            "tests:\n",
            "  groups:\n",
            "    core:\n",
            "      paths: [core/]\n",
            "      command: cargo test -p nucleos-core\n",
            "  warm:\n",
            "    NUCLEOS_PROBE_DIR:\n",
            "      dir: probe\n",
        );
        std::fs::write(wt.path().join(tests_map::MAP_FILE), map).unwrap();
        let ex = Executor::with_warm_home(
            test_pool().await,
            VerifyConfig::default(),
            Some(root.path().to_path_buf()),
            Some(home.path().to_path_buf()),
        );
        let claimed = Claimed {
            id: 0,
            project_id: Some("proj".to_owned()),
            worktree: wt.path().to_string_lossy().into_owned(),
            requested_by: "agent".to_owned(),
            argv: strings(&["git", "--version"]),
            weight: 1,
            timeout_ms: 1000,
        };
        let env = ex.warm_env(&claimed).await;
        let expected = warm::worktree_dir(home.path(), "proj", wt.path())
            .unwrap()
            .join("probe");
        let value = env
            .iter()
            .find(|(var, _)| var == "NUCLEOS_PROBE_DIR")
            .map(|(_, value)| PathBuf::from(value))
            .expect("NUCLEOS_PROBE_DIR is in the env");
        assert_eq!(value, expected);
        assert!(expected.is_dir());
        assert!(!root.path().join("warm").exists());
    }

    /// Runs git in `dir`, asserts it succeeded, and returns its trimmed stdout.
    fn git_in(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// A repository with three empty commits; returns its dir and the shas, oldest first.
    fn history() -> (tempfile::TempDir, Vec<String>) {
        let repo = tempfile::tempdir().unwrap();
        git_in(repo.path(), &["init", "-q"]);
        let shas = (0..3)
            .map(|n| {
                git_in(
                    repo.path(),
                    &["commit", "-q", "--allow-empty", "-m", &format!("c{n}")],
                );
                git_in(repo.path(), &["rev-parse", "HEAD"])
            })
            .collect();
        (repo, shas)
    }

    async fn store_postgate(pool: &SqlitePool, last_green: Option<&str>, covered: Option<&str>) {
        sqlx::query(
            "INSERT INTO postgate_state (project_id, target, last_green_sha, covered_sha) \
             VALUES ('proj', 'main', ?, ?)",
        )
        .bind(last_green)
        .bind(covered)
        .execute(pool)
        .await
        .unwrap();
    }

    fn claimed_in(worktree: &Path, requested_by: &str) -> Claimed {
        Claimed {
            id: 0,
            project_id: Some("proj".to_owned()),
            worktree: worktree.to_string_lossy().into_owned(),
            requested_by: requested_by.to_owned(),
            argv: strings(&["git", "--version"]),
            weight: 1,
            timeout_ms: 1000,
        }
    }

    fn gate_base(env: &[(String, String)]) -> Option<&str> {
        env.iter()
            .find(|(var, _)| var == "NUCLEOS_GATE_BASE")
            .map(|(_, value)| value.as_str())
    }

    #[tokio::test]
    async fn a_postgate_unit_diffs_from_the_last_green_ancestor() {
        let (repo, shas) = history();
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        store_postgate(&ex.pool, Some(&shas[1]), None).await;
        let claimed = claimed_in(repo.path(), verify_runs::REQUESTED_BY_POSTGATE);
        let env = ex.gate_env(&claimed).await;
        assert_eq!(gate_base(&env), Some(shas[1].as_str()));
    }

    #[tokio::test]
    async fn a_probe_unit_diffs_from_the_last_green_like_the_postgate() {
        let (repo, shas) = history();
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        store_postgate(&ex.pool, Some(&shas[1]), None).await;
        // A probe of `gate_command` runs at the master head, where gate-diff.sh would default its
        // base to HEAD itself and gate nothing.
        let claimed = claimed_in(repo.path(), verify_runs::REQUESTED_BY_PROBE);
        let env = ex.gate_env(&claimed).await;
        assert_eq!(gate_base(&env), Some(shas[1].as_str()));
    }

    #[tokio::test]
    async fn a_flake_check_unit_diffs_from_the_last_green_like_the_probe() {
        let (repo, shas) = history();
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        store_postgate(&ex.pool, Some(&shas[1]), None).await;
        // The recheck re-runs a unit at the same tip; without a base gate-diff gates nothing.
        let claimed = claimed_in(repo.path(), verify_runs::REQUESTED_BY_FLAKE_CHECK);
        let env = ex.gate_env(&claimed).await;
        assert_eq!(gate_base(&env), Some(shas[1].as_str()));
    }

    #[tokio::test]
    async fn a_bisect_unit_diffs_from_the_last_green_like_the_probe() {
        let (repo, shas) = history();
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        store_postgate(&ex.pool, Some(&shas[0]), None).await;
        // A bisect probe runs in the postgate worktree checked out at an older commit.
        git_in(repo.path(), &["checkout", "-q", "--detach", &shas[1]]);
        let claimed = claimed_in(repo.path(), verify_runs::REQUESTED_BY_BISECT);
        let env = ex.gate_env(&claimed).await;
        assert_eq!(gate_base(&env), Some(shas[0].as_str()));
    }

    #[tokio::test]
    async fn a_postgate_unit_takes_the_newer_of_covered_and_green() {
        let (repo, shas) = history();
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        store_postgate(&ex.pool, Some(&shas[0]), Some(&shas[1])).await;
        let claimed = claimed_in(repo.path(), verify_runs::REQUESTED_BY_POSTGATE);
        let env = ex.gate_env(&claimed).await;
        assert_eq!(gate_base(&env), Some(shas[1].as_str()));
    }

    #[tokio::test]
    async fn a_postgate_unit_with_no_green_ancestor_diffs_from_the_root_commit() {
        let (repo, shas) = history();
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        let claimed = claimed_in(repo.path(), verify_runs::REQUESTED_BY_POSTGATE);

        // No state at all.
        let env = ex.gate_env(&claimed).await;
        assert_eq!(gate_base(&env), Some(shas[0].as_str()));

        // A green that is not in this history (nor even a commit here) is no base either.
        store_postgate(&ex.pool, Some(&"0".repeat(40)), None).await;
        let env = ex.gate_env(&claimed).await;
        assert_eq!(gate_base(&env), Some(shas[0].as_str()));
    }

    #[tokio::test]
    async fn a_postgate_unit_ignores_a_green_that_is_not_an_ancestor() {
        let (repo, shas) = history();
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        // Recorded as green, then the gated commit moved back before it.
        store_postgate(&ex.pool, Some(&shas[2]), None).await;
        git_in(repo.path(), &["reset", "-q", "--hard", &shas[0]]);
        let claimed = claimed_in(repo.path(), verify_runs::REQUESTED_BY_POSTGATE);
        let env = ex.gate_env(&claimed).await;
        assert_eq!(gate_base(&env), Some(shas[0].as_str()));
    }

    /// `proj`'s rules, as `gate_env` reads them from the settings snapshot of this thread.
    fn publish_proj_rules(yaml: &str) -> crate::project::rules::testing::Home {
        let home = crate::project::rules::testing::Home::scoped();
        crate::project::rules::testing::publish_rules("proj", yaml);
        home
    }

    async fn store_green_covering(pool: &SqlitePool, green: &str, targets: &str) {
        store_postgate(pool, Some(green), None).await;
        sqlx::query("UPDATE postgate_state SET green_targets = ? WHERE project_id = 'proj'")
            .bind(targets)
            .execute(pool)
            .await
            .unwrap();
    }

    const NEW_LOCAL: &str = "gate_command: \"git --version\"\ngate_after_land: true\n\
                             gate_targets: {core: local, hooks: local}\n";

    #[tokio::test]
    async fn a_newly_local_target_gets_the_root_as_gate_base() {
        let _home = publish_proj_rules(NEW_LOCAL);
        let (repo, shas) = history();
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        store_green_covering(&ex.pool, &shas[1], "[\"core\"]").await;
        let claimed = claimed_in(repo.path(), verify_runs::REQUESTED_BY_POSTGATE);
        let env = ex.gate_env(&claimed).await;
        assert_eq!(gate_base(&env), Some(shas[0].as_str()));
    }

    #[tokio::test]
    async fn a_covered_gate_keeps_the_proven_base() {
        let _home = publish_proj_rules(NEW_LOCAL);
        let (repo, shas) = history();
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        store_green_covering(&ex.pool, &shas[1], "[\"core\",\"hooks\"]").await;
        let claimed = claimed_in(repo.path(), verify_runs::REQUESTED_BY_POSTGATE);
        let env = ex.gate_env(&claimed).await;
        assert_eq!(gate_base(&env), Some(shas[1].as_str()));
    }

    #[tokio::test]
    async fn a_recheck_and_a_bisect_probe_select_from_the_same_base_as_the_gate() {
        let _home = publish_proj_rules(NEW_LOCAL);
        let (repo, shas) = history();
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        store_green_covering(&ex.pool, &shas[1], "[\"core\"]").await;
        for requested_by in [
            verify_runs::REQUESTED_BY_FLAKE_CHECK,
            verify_runs::REQUESTED_BY_BISECT,
        ] {
            let claimed = claimed_in(repo.path(), requested_by);
            let env = ex.gate_env(&claimed).await;
            assert_eq!(gate_base(&env), Some(shas[0].as_str()), "{requested_by}");
        }
    }

    #[tokio::test]
    async fn a_probe_keeps_the_proven_base_even_when_a_target_is_new() {
        let _home = publish_proj_rules(NEW_LOCAL);
        let (repo, shas) = history();
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        store_green_covering(&ex.pool, &shas[1], "[\"core\"]").await;
        let claimed = claimed_in(repo.path(), verify_runs::REQUESTED_BY_PROBE);
        let env = ex.gate_env(&claimed).await;
        assert_eq!(gate_base(&env), Some(shas[1].as_str()));
    }

    #[tokio::test]
    async fn a_unit_the_gate_did_not_request_gets_no_gate_base() {
        let (repo, shas) = history();
        let root = tempfile::tempdir().unwrap();
        let ex = executor(4, root.path()).await;
        store_postgate(&ex.pool, Some(&shas[1]), None).await;
        let claimed = claimed_in(repo.path(), "agent");
        assert!(ex.gate_env(&claimed).await.is_empty());
    }

    /// The default broker prefix of a cargo unit in a non-tree worktree, for a unit requested by
    /// `requested_by` (the tree-VIP lookup is false there).
    fn prefix_in_plain_worktree(requested_by: &str) -> Vec<String> {
        let wt = tempfile::tempdir().unwrap();
        std::fs::create_dir(wt.path().join("scripts")).unwrap();
        std::fs::write(wt.path().join("scripts/heavy.py"), "").unwrap();
        let unit = strings(&["cargo", "test", "-p", "nucleos-core"]);
        let vip = verify_runs::is_postgate_family(requested_by);
        let (argv, via) = unit_argv_for(&[], &unit, wt.path(), 7, vip);
        assert!(via);
        argv
    }

    #[test]
    fn a_postgate_unit_runs_in_the_priority_lane() {
        for caller in [
            crate::verify::Caller::Postgate,
            crate::verify::Caller::FlakeCheck,
            crate::verify::Caller::Bisect,
        ] {
            assert!(caller.is_postgate_family());
            let argv = prefix_in_plain_worktree(&caller.requested_by("full"));
            assert!(
                argv.windows(2).any(|w| w == ["--prio", "-1"]),
                "{caller:?}: {argv:?}"
            );
        }
    }

    #[test]
    fn an_ordinary_unit_outside_a_vip_tree_keeps_normal_priority() {
        for caller in [
            crate::verify::Caller::Owner,
            crate::verify::Caller::Run(1),
            crate::verify::Caller::Job(1),
            crate::verify::Caller::Probe,
        ] {
            assert!(!caller.is_postgate_family());
            let argv = prefix_in_plain_worktree(&caller.requested_by("full"));
            assert!(!argv.iter().any(|a| a == "--prio"), "{caller:?}: {argv:?}");
        }
    }

    #[tokio::test]
    async fn a_tree_worktree_carries_its_tree_id_into_the_unit_env() {
        use crate::tree_job::model::{Branch, Manifest};
        use crate::tree_job::store::{self, TreeJob};
        let pool = test_pool().await;
        let mut manifest = Manifest::new("job-1", "feature", "goal", "root", &[]);
        for (name, worktree) in [("api", "C:/p/trees/api"), ("root", "C:/p/trees/root")] {
            let mut branch = Branch::new(name, &[], "core", None);
            branch.worktree = Some(worktree.to_owned());
            manifest.branches.insert(name.to_owned(), branch);
        }
        let job = TreeJob {
            id: "job-1".to_owned(),
            root_node_id: "root".to_owned(),
            project_id: None,
            feature_branch: None,
            goal: "goal".to_owned(),
            state: "open".to_owned(),
            manifest,
            contract: None,
            created_at: String::new(),
            updated_at: String::new(),
        };
        store::save(&pool, &job).await.unwrap();

        let named = Some(("NUCLEOS_TREE_ID".to_owned(), "job-1".to_owned()));
        assert_eq!(tree_env(&pool, "C:/p/trees/api").await, named);
        assert_eq!(tree_env(&pool, "C:/p/trees/root/").await, named);
        assert_eq!(tree_env(&pool, "C:/p/trees/other").await, None);
    }

    #[test]
    fn the_broker_prefix_goes_in_front() {
        let prefix = strings(&["python", "heavy.py", "--"]);
        assert_eq!(
            final_argv(&prefix, &strings(&["cargo", "test"])),
            strings(&["python", "heavy.py", "--", "cargo", "test"])
        );
        assert_eq!(final_argv(&[], &strings(&["git"])), strings(&["git"]));
    }

    #[test]
    fn a_clippy_or_check_unit_carries_the_broker_prefix() {
        let wt = tempfile::tempdir().unwrap();
        std::fs::create_dir(wt.path().join("scripts")).unwrap();
        std::fs::write(wt.path().join("scripts/heavy.py"), "").unwrap();
        for sub in ["clippy", "check", "test"] {
            let unit = strings(&["cargo", sub, "-p", "nucleos-core", "--", "-D", "warnings"]);
            // No configured prefix: the default broker still goes in front.
            let (argv, via) = unit_argv(&[], &unit, wt.path(), 7);
            assert!(via);
            assert_eq!(
                argv[..5],
                strings(&[
                    "python",
                    "scripts/heavy.py",
                    "--agent",
                    "verify-unit-7",
                    "--"
                ])[..]
            );
            assert_eq!(argv[5..], unit[..]);
            // A configured prefix wins.
            let prefix = strings(&["python", "heavy.py", "--"]);
            let (argv, via) = unit_argv(&prefix, &unit, wt.path(), 7);
            assert!(via);
            assert_eq!(argv[..3], prefix[..]);
        }
        // A VIP unit's default broker also carries `--prio -1`, ahead of `--`.
        let unit = strings(&["cargo", "test", "-p", "nucleos-core"]);
        let (argv, via) = unit_argv_for(&[], &unit, wt.path(), 7, true);
        assert!(via);
        assert_eq!(
            argv[..7],
            strings(&[
                "python",
                "scripts/heavy.py",
                "--agent",
                "verify-unit-7",
                "--prio",
                "-1",
                "--"
            ])[..]
        );
        assert_eq!(argv[7..], unit[..]);
        // A configured prefix is the machine's own and stays as it is.
        let prefix = strings(&["python", "heavy.py", "--"]);
        let (argv, _) = unit_argv_for(&prefix, &unit, wt.path(), 7, true);
        assert_eq!(argv[..3], prefix[..]);
        // Not cargo, or no broker in the worktree: unchanged.
        let other = strings(&["bash", "scripts/gates.sh", "core"]);
        assert_eq!(unit_argv(&[], &other, wt.path(), 1), (other.clone(), false));
        let bare = tempfile::tempdir().unwrap();
        let cargo = strings(&["cargo", "clippy"]);
        assert_eq!(
            unit_argv(&[], &cargo, bare.path(), 1),
            (cargo.clone(), false)
        );
    }
}
