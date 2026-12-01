//! A short-lived, per-run cache of what PreToolUse reads about the run it decides for.
//!
//! One joined read of the run row, its tree node and the job's `requested` flag serves the mode
//! lookup, the node verdict, the output filter's project and the unrecognized-tool policy. A warm
//! `Read` then costs the hook two statements: the ticket-notice look (`take_run_notices`) and the
//! shadow-decision INSERT; the heartbeat is throttled on its own.
//!
//! **What is cached, and for how long.** Only what a run's own row fixes: `cwd`, `mode`, `project_id`,
//! the judge snapshots, `job_id`, the node binding and whether the job was asked for. Two columns do
//! move during a run and are covered by the TTL instead of being fresh: `permission_mode` (a CLI
//! turn rewrites it) and `context_fill` (the runner writes it as usage arrives). The TTL is
//! [`TTL`], 3 s: a wrap limit is enforced at most 3 s late, and a selector moved by the owner
//! reaches the next call after that.
//!
//! **What is NOT cached, on purpose.** Anything the owner or another process can change and expect to
//! bite at once: the project's shell and GitHub rules, declared git operations, grants, declined
//! actions, queued requests, the role of the caller, the loadout and the ticket notices. Those are
//! read fresh on the paths that need them, and a `Read` reaches none of them.
//!
//! **A busy database.** A read that fails with `storage::is_busy` is retried a few times within
//! [`BUSY_BUDGET`]; if it still fails, an entry up to [`STALE_MAX`] old answers in its place (the
//! columns that never change during a run are what decide the rules), and with no entry the error
//! goes to the caller, which fails closed.
//!
//! **Only an in-flight run is cached.** The key also carries the pool, so two databases in one
//! process (the tests) never share a run id; the entry holds a clone of that pool, so its address
//! cannot be reused while the entry exists. A call for a run that is no longer in flight evicts its
//! entry and reads fresh, and every insert sweeps the entries that are expired or whose run has left
//! `run_handles`, so a finished run's entry never outlives the next insert by more than [`TTL`].

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use sqlx::{Row, SqlitePool};

use crate::state::AppState;

/// How long an entry answers without a read. Tests run with their own (zero unless a test asks).
#[cfg_attr(test, allow(dead_code))]
pub(super) const TTL: Duration = Duration::from_secs(3);
/// Busy-read retry: at most this many reads, none started after the budget, pausing between them.
const BUSY_ATTEMPTS: u32 = 4;
const BUSY_PAUSE: Duration = Duration::from_millis(50);
const BUSY_BUDGET: Duration = Duration::from_secs(2);
/// How old an expired entry may be and still answer when the database stays busy.
const STALE_MAX: Duration = Duration::from_secs(60);
/// A hard bound; the sweep on insert keeps the map far below it in practice.
const MAX_ENTRIES: usize = 256;

/// The node a run works for.
pub(super) struct NodeFacts {
    pub id: String,
    pub root_id: String,
    pub kind: String,
    pub project_id: Option<String>,
}

/// What the hook reads about a run, in one piece.
pub(super) struct RunFacts {
    pub cwd: Option<String>,
    pub mode: String,
    pub project_id: Option<String>,
    pub permission_mode: Option<String>,
    pub judge: String,
    pub lineage_root: i64,
    pub job_id: Option<i64>,
    pub judge_resolve: String,
    pub context_fill: Option<i64>,
    pub node: Option<NodeFacts>,
    /// The run's job was asked for by the owner (`jobs.rule_name IS NULL`).
    pub job_requested: bool,
    /// The run is the conflict resolver of an escalated merge (`vcs_requests.resolution_run_id`).
    pub resolution: bool,
}

struct Entry {
    at: Instant,
    facts: Arc<RunFacts>,
    /// Keeps the pool alive, so the address its key is made of cannot be handed to another pool.
    _pool: SqlitePool,
}

type Key = (usize, i64);

static CACHE: LazyLock<Mutex<HashMap<Key, Entry>>> = LazyLock::new(Mutex::default);

#[cfg(test)]
thread_local! {
    /// Zero outside the cache's own tests, so every other test reads fresh.
    static TEST_TTL: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
    /// How many joined reads this thread's calls have made.
    static LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn ttl() -> Duration {
    #[cfg(test)]
    {
        TEST_TTL.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        TTL
    }
}

fn pool_id(pool: &SqlitePool) -> usize {
    // `options()` lives inside the pool's shared allocation, so every clone of a pool names it alike.
    std::ptr::from_ref(pool.options()) as usize
}

fn lock() -> std::sync::MutexGuard<'static, HashMap<Key, Entry>> {
    CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether the daemon still holds a task for `run_id`.
pub(super) fn in_flight(state: &AppState, run_id: i64) -> bool {
    state
        .run_handles
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_key(&run_id)
}

/// The run's facts: from the cache while it is warm and the run is in flight, otherwise one joined
/// read. `Ok(None)` is a run with no row; it is never cached.
pub(super) async fn run_facts(
    state: &AppState,
    run_id: i64,
    in_flight: bool,
) -> Result<Option<Arc<RunFacts>>, sqlx::Error> {
    facts_via(state, run_id, in_flight, || load(&state.pool, run_id)).await
}

/// [`run_facts`] over an injectable read. A busy read ([`crate::storage::is_busy`]) is retried
/// within [`BUSY_BUDGET`]; if it still fails and the run has an entry no older than [`STALE_MAX`],
/// that entry answers instead of an error. What an entry holds that can move (`permission_mode`,
/// `context_fill`) is then at most that much older; `mode`, the project and the judge snapshots are
/// fixed by the run's row, so the rule set the run is held to cannot change under a stale answer.
/// Without an entry the error is returned and the caller fails closed.
async fn facts_via<F, Fut>(
    state: &AppState,
    run_id: i64,
    in_flight: bool,
    mut read: F,
) -> Result<Option<Arc<RunFacts>>, sqlx::Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<RunFacts>, sqlx::Error>>,
{
    let key = (pool_id(&state.pool), run_id);
    let window = ttl();
    let mut stale = None;
    if !in_flight {
        lock().remove(&key);
    } else if !window.is_zero() {
        let mut map = lock();
        match map.get(&key) {
            Some(entry) if entry.at.elapsed() < window => return Ok(Some(entry.facts.clone())),
            Some(entry) if entry.at.elapsed() < STALE_MAX => stale = Some(entry.facts.clone()),
            Some(_) => {
                map.remove(&key);
            }
            None => {}
        }
    }
    let read = match read_bounded(&mut read).await {
        Ok(read) => read,
        Err(error) if crate::storage::is_busy(&error) && stale.is_some() => {
            tracing::warn!(run_id, %error, "run_cache: database busy, answering from the last facts");
            return Ok(stale);
        }
        Err(error) => return Err(error),
    };
    let Some(facts) = read.map(Arc::new) else {
        return Ok(None);
    };
    if in_flight && !window.is_zero() {
        store(state, key, window, facts.clone());
    }
    Ok(Some(facts))
}

/// Runs `read`, retrying while the database is busy, until [`BUSY_ATTEMPTS`] or [`BUSY_BUDGET`] is
/// spent. Any other error, and the last busy one, comes back as it was.
async fn read_bounded<F, Fut>(read: &mut F) -> Result<Option<RunFacts>, sqlx::Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<RunFacts>, sqlx::Error>>,
{
    let started = Instant::now();
    let mut attempt = 1;
    loop {
        match read().await {
            Err(error)
                if crate::storage::is_busy(&error)
                    && attempt < BUSY_ATTEMPTS
                    && started.elapsed() < BUSY_BUDGET =>
            {
                attempt += 1;
                tokio::time::sleep(BUSY_PAUSE).await;
            }
            done => return done,
        }
    }
}

fn store(state: &AppState, key: Key, window: Duration, facts: Arc<RunFacts>) {
    let live: Vec<i64> = state
        .run_handles
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .keys()
        .copied()
        .collect();
    let mut map = lock();
    map.retain(|(pool, run), entry| {
        entry.at.elapsed() < STALE_MAX.max(window) && (*pool != key.0 || live.contains(run))
    });
    if map.len() >= MAX_ENTRIES {
        map.clear();
    }
    map.insert(
        key,
        Entry {
            at: Instant::now(),
            facts,
            _pool: state.pool.clone(),
        },
    );
}

async fn load(pool: &SqlitePool, run_id: i64) -> Result<Option<RunFacts>, sqlx::Error> {
    #[cfg(test)]
    LOADS.with(|loads| loads.set(loads.get() + 1));
    // Several nodes bound to one run are not expected; `fetch_optional` keeps the first, as the
    // node verdict's own join did.
    let Some(row) = sqlx::query(
        "SELECT r.cwd, r.mode, r.project_id, r.permission_mode, r.judge,
                COALESCE(r.lineage_root_id, r.id) AS lineage, r.job_id, r.judge_resolve,
                r.context_fill,
                n.id AS node_id, n.root_id AS node_root, n.kind AS node_kind,
                n.project_id AS node_project,
                (SELECT 1 FROM jobs j WHERE j.id = r.job_id AND j.rule_name IS NULL) AS requested,
                (SELECT 1 FROM vcs_requests v WHERE v.resolution_run_id = r.id LIMIT 1) AS resolving
         FROM runs r LEFT JOIN work_nodes n ON n.run_id = CAST(r.id AS TEXT)
         WHERE r.id = ?",
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    let node = row
        .try_get::<Option<String>, _>("node_id")?
        .map(|id| -> Result<NodeFacts, sqlx::Error> {
            Ok(NodeFacts {
                id,
                root_id: row.try_get("node_root")?,
                kind: row.try_get("node_kind")?,
                project_id: row.try_get("node_project")?,
            })
        })
        .transpose()?;
    Ok(Some(RunFacts {
        cwd: row.try_get("cwd")?,
        mode: row.try_get("mode")?,
        project_id: row.try_get("project_id")?,
        permission_mode: row.try_get("permission_mode")?,
        judge: row.try_get("judge")?,
        lineage_root: row.try_get("lineage")?,
        job_id: row.try_get("job_id")?,
        judge_resolve: row.try_get("judge_resolve")?,
        context_fill: row.try_get("context_fill")?,
        node,
        job_requested: row.try_get::<Option<i64>, _>("requested")?.is_some(),
        resolution: row.try_get::<Option<i64>, _>("resolving")?.is_some(),
    }))
}

/// `posttool::unrecognized_policy_for` over facts already read: the same two conditions, an
/// unattended mode and a job the owner asked for, and `AsksAPerson` for everything else. A conflict
/// resolver run counts as requested work too: the daemon started it for a merge the owner asked for.
pub(super) fn unrecognized(
    facts: Option<&RunFacts>,
    mode: &str,
) -> crate::governance::classifier::Unrecognized {
    use crate::governance::classifier::Unrecognized;
    // A tree node runs unattended and cannot wait for a person, so it gets the node allowances.
    if crate::execution::runs::runs_unattended(mode) && facts.is_some_and(|f| f.node.is_some()) {
        return Unrecognized::TreeNode;
    }
    if crate::execution::runs::runs_unattended(mode)
        && facts.is_some_and(|f| f.job_requested || f.resolution)
    {
        Unrecognized::MayBeConfined
    } else {
        Unrecognized::AsksAPerson
    }
}

#[cfg(test)]
pub(super) fn set_test_ttl(window: Duration) {
    TEST_TTL.with(|ttl| ttl.set(window));
}

#[cfg(test)]
pub(super) fn loads() -> usize {
    LOADS.with(std::cell::Cell::get)
}

/// How many entries the cache holds for `pool`.
#[cfg(test)]
pub(super) fn entries_for(pool: &SqlitePool) -> usize {
    let id = pool_id(pool);
    lock().keys().filter(|(pool, _)| *pool == id).count()
}

#[cfg(test)]
mod busy_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn state() -> (AppState, i64) {
        let state = nucleos_core::channels::testkit::state().await;
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, created_at) VALUES ('p', 'running', 'shadow', 0)",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        let id = sqlx::query_scalar("SELECT MAX(id) FROM runs")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        (state, id)
    }

    fn facts(mode: &str) -> RunFacts {
        RunFacts {
            cwd: None,
            mode: mode.to_owned(),
            project_id: None,
            permission_mode: None,
            judge: "off".to_owned(),
            lineage_root: 1,
            job_id: None,
            judge_resolve: "off".to_owned(),
            context_fill: None,
            node: None,
            job_requested: false,
            resolution: false,
        }
    }

    #[tokio::test]
    async fn a_transient_busy_read_is_retried_and_succeeds() {
        let (state, id) = state().await;
        let calls = AtomicUsize::new(0);
        let got = facts_via(&state, id, false, || async {
            if calls.fetch_add(1, Ordering::SeqCst) < 2 {
                Err(sqlx::Error::PoolTimedOut)
            } else {
                Ok(Some(facts("shadow")))
            }
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(got.mode, "shadow");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_persistent_busy_read_is_an_error_after_bounded_tries() {
        let (state, id) = state().await;
        let calls = AtomicUsize::new(0);
        let got = facts_via(&state, id, false, || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(sqlx::Error::PoolTimedOut)
        })
        .await;
        assert!(got.is_err(), "the caller must fail closed on this");
        assert_eq!(calls.load(Ordering::SeqCst), BUSY_ATTEMPTS as usize);
    }

    #[tokio::test]
    async fn a_non_busy_error_is_not_retried() {
        let (state, id) = state().await;
        let calls = AtomicUsize::new(0);
        let got = facts_via(&state, id, false, || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(sqlx::Error::RowNotFound)
        })
        .await;
        assert!(got.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_expired_entry_answers_while_the_database_stays_busy() {
        set_test_ttl(Duration::from_millis(20));
        let (state, id) = state().await;
        state
            .run_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                id,
                tokio::spawn(async { tokio::time::sleep(Duration::from_secs(60)).await })
                    .abort_handle(),
            );
        facts_via(&state, id, true, || async { Ok(Some(facts("shadow"))) })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        let got = facts_via(&state, id, true, || async {
            Err(sqlx::Error::PoolTimedOut)
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(got.mode, "shadow");
        set_test_ttl(Duration::ZERO);
    }
}
