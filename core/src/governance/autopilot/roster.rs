//! The project roster the shell polls: one `ProjectSummary` per autopilot row, with its pending
//! work, shadow-exit readiness, WIP brake and last gate verdict.

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::Mode;
use crate::wip::{open_proposals_term, open_shadow_decisions_term};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSummary {
    pub project_id: String,
    pub mode: Mode,
    pub project_root: Option<String>,
    pub pending: i64,
    /// Shadow-exit progress: action classes clearing the bar, out of those exercised so far.
    pub classes_ready: i64,
    pub classes_total: i64,
    /// How many of those ready classes are ones the classifier WITHHELD (`pending_approval`/`deny`).
    /// Separate because a project can look finished while nothing yet proves restraint.
    pub withheld_classes_ready: i64,
    /// Whether the shell should unlock the promote-to-active control. Computed here so the displayed
    /// gate and the enforced rule are the same arithmetic (`shadow.rs`).
    pub promotable: bool,
    /// WIP brake: pending proposals waiting on the human, the effective ceiling (`None` = brake off),
    /// and whether the project is deferring new work because of it.
    pub open_review_items: i64,
    /// Pending proposals: exactly what `open_review_items` counts.
    pub open_proposals: i64,
    /// Unreviewed shadow decisions: evidence for review, not WIP. Reported for screens, but they
    /// never count towards `open_review_items` or `queue_full`.
    pub open_shadow_decisions: i64,
    pub wip_limit: Option<i64>,
    pub queue_full: bool,
    /// The last thing this project's gate said, and when it said it.
    ///
    /// The LAST verdict, not a tally: the roster asks whether the project is broken right now.
    ///
    /// `None` means no verdict yet (no gate command, or no run reached it): neither pass nor
    /// failure (see `0032_run_gate.sql`).
    pub last_gate: Option<String>,
    pub last_gate_at: Option<String>,
    /// The folder's `origin` URL, so another machine can tell it holds the same repository. Not read
    /// by the roster query: `GET /projects` fills it in (`http/projects.rs`). `None` is a folder with
    /// no `origin`, no git, or a read that failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
}

/// One raw roster row: `(project_id, mode, project_root, pending, open_proposals,
/// open_shadow_decisions, wip_override)`.
type RosterRow = (String, String, Option<String>, i64, i64, i64, Option<i64>);

/// The most recent gate verdict for every ROSTERED project, in one query.
///
/// One read for the whole roster, not one per row: the shell polls the roster every three seconds.
///
/// "Last per project" is an indexed descent, not a `GROUP BY` over every run: for each
/// `autopilot_state` row the subquery takes the newest gated run through the partial index
/// `runs_gate_by_project (project_id, completed_at, gate_status) WHERE gate_status IS NOT NULL`
/// (migration 0198), so the rows read are bounded by the number of projects, not by the history.
/// The `gate_status IS NOT NULL` term must stay spelled out: the planner only picks a partial index
/// whose predicate the query visibly implies. Ties on `completed_at` go to the higher run id.
///
/// Rows with no verdict are excluded: the last run that DID reach the gate is still the answer.
/// A project that is in `runs` but not in `autopilot_state` is not on the roster and is not read.
const LAST_GATE_SQL: &str = "SELECT state.project_id, newest.gate_status, newest.completed_at
     FROM autopilot_state AS state
     JOIN runs AS newest ON newest.id = (
         SELECT g.id FROM runs AS g
         WHERE g.project_id = state.project_id
           AND g.gate_status IS NOT NULL
           AND g.completed_at IS NOT NULL
         ORDER BY g.completed_at DESC, g.id DESC
         LIMIT 1)";

async fn last_gate_verdicts(
    pool: &SqlitePool,
) -> sqlx::Result<std::collections::HashMap<String, (String, String)>> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(LAST_GATE_SQL).fetch_all(pool).await?;

    Ok(rows
        .into_iter()
        .map(|(project_id, status, at)| (project_id, (status, at)))
        .collect())
}

/// How long a cached roster may be served at most, whatever the revision says: a backstop for
/// anything the triggers behind `roster_rev` do not see (the rollup tables behind readiness).
const CACHE_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(15);

/// What one computation hands to everybody waiting on it; `None` while it is still running.
type Outcome = Option<Result<std::sync::Arc<Vec<ProjectSummary>>, std::sync::Arc<sqlx::Error>>>;

/// The single-flight state of one database.
struct Slot {
    /// The pool the roster is read from, by the identity of its connect options (held weakly, so
    /// the address cannot be reused while the slot lives): two databases never share a slot.
    pool: std::sync::Weak<sqlx::sqlite::SqliteConnectOptions>,
    /// The last successful computation. An error is never stored.
    snapshot: Option<Snapshot>,
    /// The computation in flight, at most one.
    flight: Option<Flight>,
    /// Computations started so far; the number of the latest one.
    started: u64,
}

struct Snapshot {
    rev: i64,
    at: std::time::Instant,
    roster: std::sync::Arc<Vec<ProjectSummary>>,
}

struct Flight {
    seq: u64,
    /// The revision read before the computation started: its answer is at least this new.
    rev: i64,
    outcome: tokio::sync::watch::Receiver<Outcome>,
}

static ROSTER_SLOTS: std::sync::LazyLock<std::sync::Mutex<Vec<Slot>>> =
    std::sync::LazyLock::new(std::sync::Mutex::default);

fn lock_slots() -> std::sync::MutexGuard<'static, Vec<Slot>> {
    ROSTER_SLOTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The slot of the database behind `options`, created on first use. Slots of dropped pools go, so
/// the list stays as small as the number of live databases.
fn slot_for<'a>(
    slots: &'a mut Vec<Slot>,
    options: &std::sync::Arc<sqlx::sqlite::SqliteConnectOptions>,
) -> &'a mut Slot {
    slots.retain(|slot| slot.pool.strong_count() > 0);
    let found = slots.iter().position(|slot| {
        slot.pool
            .upgrade()
            .is_some_and(|held| std::sync::Arc::ptr_eq(&held, options))
    });
    let index = found.unwrap_or_else(|| {
        slots.push(Slot {
            pool: std::sync::Arc::downgrade(options),
            snapshot: None,
            flight: None,
            started: 0,
        });
        slots.len() - 1
    });
    &mut slots[index]
}

/// Owned by the computation's task. Dropping it, however the task ends (done, panic, runtime
/// shutdown), takes its flight off the slot, so a dead computation never blocks the next one.
struct Flying {
    options: std::sync::Arc<sqlx::sqlite::SqliteConnectOptions>,
    seq: u64,
    outcome: tokio::sync::watch::Sender<Outcome>,
}

impl Flying {
    /// Stores a successful answer, frees the slot and wakes the waiters.
    fn land(self, rev: i64, result: sqlx::Result<Vec<ProjectSummary>>) {
        let result = result.map(std::sync::Arc::new).map_err(std::sync::Arc::new);
        if let Ok(roster) = &result {
            slot_for(&mut lock_slots(), &self.options).snapshot = Some(Snapshot {
                rev,
                at: std::time::Instant::now(),
                roster: roster.clone(),
            });
        }
        self.free();
        self.outcome.send_replace(Some(result));
    }

    fn free(&self) {
        let mut slots = lock_slots();
        let slot = slot_for(&mut slots, &self.options);
        if slot
            .flight
            .as_ref()
            .is_some_and(|flight| flight.seq == self.seq)
        {
            slot.flight = None;
        }
    }
}

impl Drop for Flying {
    fn drop(&mut self) {
        self.free();
    }
}

/// Puts a new flight on the slot. The caller hands the returned [`Flying`] to [`take_off`].
fn board(
    slot: &mut Slot,
    options: &std::sync::Arc<sqlx::sqlite::SqliteConnectOptions>,
    rev: i64,
) -> (tokio::sync::watch::Receiver<Outcome>, Flying) {
    let (sender, receiver) = tokio::sync::watch::channel(None);
    slot.started += 1;
    slot.flight = Some(Flight {
        seq: slot.started,
        rev,
        outcome: receiver.clone(),
    });
    let flying = Flying {
        options: options.clone(),
        seq: slot.started,
        outcome: sender,
    };
    (receiver, flying)
}

/// Computes on a task of its own, so the computation outlives whoever asked for it. Never called
/// with the slots lock held: a runtime shutting down drops the task, and its [`Flying`], at once.
fn take_off(pool: SqlitePool, rev: i64, flying: Flying) {
    tokio::spawn(async move {
        let result = compute_roster(&pool).await;
        flying.land(rev, result);
    });
}

/// Each waiter needs an error of its own and `sqlx::Error` is not `Clone`: the pool variants keep
/// their kind, anything else keeps its message.
fn shared_error(error: &sqlx::Error) -> sqlx::Error {
    match error {
        sqlx::Error::PoolTimedOut => sqlx::Error::PoolTimedOut,
        sqlx::Error::PoolClosed => sqlx::Error::PoolClosed,
        other => sqlx::Error::Protocol(other.to_string()),
    }
}

/// One roster computation per database at a time; every other caller awaits it.
///
/// A computation in flight is shared when it started at this caller's revision or later, or after
/// this caller arrived. One that may be older than a write the caller made is only waited out, and
/// the next one is shared instead, so a caller waits for two computations at most. Waiting holds
/// no connection.
async fn single_flight(
    pool: &SqlitePool,
    serve_snapshot: bool,
) -> sqlx::Result<Vec<ProjectSummary>> {
    let rev = roster_rev(pool).await?;
    let options = pool.connect_options();
    let mut arrived = None;
    loop {
        let (mut outcome, shared, boarded) = {
            let mut slots = lock_slots();
            let slot = slot_for(&mut slots, &options);
            let hit = slot.snapshot.as_ref().filter(|snapshot| {
                serve_snapshot && snapshot.rev >= rev && snapshot.at.elapsed() < CACHE_MAX_AGE
            });
            if let Some(snapshot) = hit {
                return Ok(snapshot.roster.as_ref().clone());
            }
            let arrived = *arrived.get_or_insert(slot.started);
            match &slot.flight {
                Some(flight) => (
                    flight.outcome.clone(),
                    flight.rev >= rev || flight.seq > arrived,
                    None,
                ),
                None => {
                    let (outcome, flying) = board(slot, &options, rev);
                    (outcome, true, Some(flying))
                }
            }
        };
        if let Some(flying) = boarded {
            take_off(pool.clone(), rev, flying);
        }
        let landed = outcome
            .wait_for(Option::is_some)
            .await
            .map(|value| value.clone());
        if shared {
            return match landed {
                Ok(Some(Ok(roster))) => Ok(roster.as_ref().clone()),
                Ok(Some(Err(error))) => Err(shared_error(&error)),
                // The task ended without an answer.
                _ => Err(sqlx::Error::WorkerCrashed),
            };
        }
    }
}

/// The current `roster_rev` revision: bumped by triggers on every change to what the roster reads
/// (migration 0405), whoever writes it. A missing row is revision 0.
async fn roster_rev(pool: &SqlitePool) -> sqlx::Result<i64> {
    let rev: Option<i64> = sqlx::query_scalar("SELECT rev FROM roster_rev WHERE id = 1")
        .fetch_optional(pool)
        .await?;
    Ok(rev.unwrap_or(0))
}

/// [`project_roster`] behind an in-memory snapshot, for the shell's 3 s poll.
///
/// A hit costs one primary-key read of `roster_rev`. The snapshot is served only while it was
/// computed at that revision AND it is under [`CACHE_MAX_AGE`] old. The revision is read BEFORE
/// the roster, so a write landing mid-computation leaves the snapshot stale and the next call
/// recomputes. A pure read: cancelling a caller leaves the computation running for the others.
pub async fn project_roster_cached(pool: &SqlitePool) -> sqlx::Result<Vec<ProjectSummary>> {
    single_flight(pool, true).await
}

/// The roster, never answered from the snapshot, but shared with a computation already in flight
/// (see [`single_flight`]).
pub async fn project_roster(pool: &SqlitePool) -> sqlx::Result<Vec<ProjectSummary>> {
    single_flight(pool, false).await
}

/// The queries behind the roster. Only [`take_off`] calls it.
async fn compute_roster(pool: &SqlitePool) -> sqlx::Result<Vec<ProjectSummary>> {
    // Every subquery below that also feeds the WIP brake is EXPANDED FROM `wip.rs`, so the roster
    // and the daemon's refusal cannot drift. The macro takes what differs (a bound `?1` there, a
    // correlated `state.project_id` here) as an argument.
    //
    // Selected as two columns and added in Rust, so the total cannot disagree with its parts.
    // The shadow-decisions term is computed ONCE per row in a MATERIALIZED CTE; as a plain
    // subquery SQLite flattens it and evaluates the expensive term twice.
    let projects: Vec<RosterRow> = sqlx::query_as(concat!(
        "WITH s AS MATERIALIZED (
            SELECT state.project_id AS project_id, state.mode AS mode,
                   state.project_root AS project_root,
                   ",
        open_shadow_decisions_term!("state.project_id"),
        " AS open_shadow_decisions,
                   (SELECT COUNT(*)
                    FROM runs
                    WHERE runs.project_id = state.project_id
                      AND runs.status = 'awaiting_approval') AS awaiting,
                   ",
        open_proposals_term!("state.project_id"),
        " AS open_proposals,
                   state.wip_limit AS wip_limit
            FROM autopilot_state AS state)
         SELECT project_id, mode, project_root,
                open_shadow_decisions + awaiting AS pending,
                open_proposals, open_shadow_decisions, wip_limit
         FROM s
         ORDER BY project_id"
    ))
    .fetch_all(pool)
    .await?;

    // One grouped query for every project's readiness (the shell polls every 3s); the WIP ceiling
    // likewise comes from one global read plus the per-row override.
    let readiness = crate::governance::shadow::shadow_readiness(pool).await?;
    let global_wip_limit = crate::wip::global_wip_limit(pool).await?;
    let gates = last_gate_verdicts(pool).await?;

    projects
        .into_iter()
        .map(
            |(
                project_id,
                mode,
                project_root,
                pending,
                open_proposals,
                open_shadow_decisions,
                wip_override,
            )| {
                let mode = Mode::from_db_str(&mode).ok_or_else(|| {
                    sqlx::Error::Protocol(format!("invalid autopilot mode in database: {mode}"))
                })?;
                let (classes_ready, classes_total, withheld_classes_ready) =
                    readiness.get(&project_id).copied().unwrap_or((0, 0, 0));
                let wip_limit = wip_override.or(global_wip_limit);
                let (last_gate, last_gate_at) = match gates.get(&project_id) {
                    Some((status, at)) => (Some(status.clone()), Some(at.clone())),
                    None => (None, None),
                };
                // Proposals only: shadow decisions are reported but do not brake (`wip.rs`).
                let open_review_items = open_proposals;
                Ok(ProjectSummary {
                    project_id,
                    mode,
                    project_root,
                    pending,
                    classes_ready,
                    classes_total,
                    withheld_classes_ready,
                    promotable: crate::governance::shadow::promotable(
                        classes_ready,
                        classes_total,
                        withheld_classes_ready,
                    ),
                    open_review_items,
                    open_proposals,
                    open_shadow_decisions,
                    wip_limit,
                    queue_full: crate::wip::queue_full(open_review_items, wip_limit),
                    last_gate,
                    last_gate_at,
                    remote: None,
                })
            },
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn seed_project(pool: &SqlitePool, id: &str) {
        sqlx::query("INSERT INTO autopilot_state (project_id, mode) VALUES (?, 'shadow')")
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn gated_run(pool: &SqlitePool, project: &str, gate: &str, at: &str) {
        sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, gate_status, completed_at, created_at)
             VALUES (?, 'p', 'completed', ?, ?, ?)",
        )
        .bind(project)
        .bind(gate)
        .bind(at)
        .bind(at)
        .execute(pool)
        .await
        .unwrap();
    }

    /// The query this one replaced, kept to prove the new shape answers the same.
    async fn last_gate_reference(
        pool: &SqlitePool,
    ) -> std::collections::HashMap<String, (String, String)> {
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT project_id, gate_status, MAX(completed_at)
             FROM runs
             WHERE project_id IS NOT NULL AND gate_status IS NOT NULL AND completed_at IS NOT NULL
             GROUP BY project_id",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        rows.into_iter().map(|(p, s, a)| (p, (s, a))).collect()
    }

    #[tokio::test]
    async fn last_gate_verdicts_equal_the_old_group_by_for_rostered_projects() {
        let pool = crate::testdb::fresh_pool().await;
        for project in ["a", "b", "c"] {
            seed_project(&pool, project).await;
        }
        for day in 1..=9 {
            let at = format!("2026-12-{day:02}T10:00:00Z");
            gated_run(
                &pool,
                "a",
                if day % 2 == 0 { "passed" } else { "failed" },
                &at,
            )
            .await;
            gated_run(&pool, "b", "passed", &at).await;
        }
        // A run that never reached the gate, newer than every gated one.
        sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, completed_at, created_at)
             VALUES ('a', 'p', 'completed', '2026-12-30T00:00:00Z', '2026-12-30T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        // Not on the roster: the new query does not read it.
        gated_run(&pool, "stranger", "failed", "2026-12-05T00:00:00Z").await;

        let mut expected = last_gate_reference(&pool).await;
        expected.remove("stranger");
        assert_eq!(last_gate_verdicts(&pool).await.unwrap(), expected);
        assert_eq!(expected.len(), 2, "{expected:?}");
        assert_eq!(expected["a"].1, "2026-12-09T10:00:00Z");
    }

    #[tokio::test]
    async fn last_gate_query_descends_the_partial_index_and_scans_no_runs() {
        let pool = crate::testdb::fresh_pool().await;
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {LAST_GATE_SQL}"
        )))
        .fetch_all(&pool)
        .await
        .unwrap();
        let text = plan
            .iter()
            .map(|row| row.3.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("runs_gate_by_project"), "{text}");
        assert!(
            !text.contains("SCAN g") && !text.contains("SCAN runs"),
            "{text}"
        );
        assert!(!text.contains("SCAN newest"), "{text}");
    }

    #[tokio::test]
    async fn cached_roster_is_served_until_the_revision_moves() {
        let pool = crate::testdb::fresh_pool().await;
        seed_project(&pool, "p").await;
        let first = project_roster_cached(&pool).await.unwrap();
        assert_eq!(first.len(), 1);

        // With the trigger gone a change is invisible: this call is a hit.
        sqlx::query("DROP TRIGGER roster_rev_state_au")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE autopilot_state SET mode = 'active' WHERE project_id = 'p'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(project_roster_cached(&pool).await.unwrap(), first);
        assert_ne!(project_roster(&pool).await.unwrap(), first);

        // Moving the revision, as any covered write does, makes the next call recompute.
        sqlx::query(
            "INSERT INTO roster_rev (id, rev) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET rev = rev + 1",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            project_roster_cached(&pool).await.unwrap(),
            project_roster(&pool).await.unwrap()
        );
    }

    #[tokio::test]
    async fn every_roster_input_bumps_the_revision() {
        let pool = crate::testdb::fresh_pool().await;
        async fn rev(pool: &SqlitePool) -> i64 {
            roster_rev(pool).await.unwrap()
        }
        let mut seen = rev(&pool).await;
        seed_project(&pool, "p").await;
        assert!(rev(&pool).await > seen, "autopilot_state insert");
        seen = rev(&pool).await;

        sqlx::query("UPDATE autopilot_state SET wip_limit = 2 WHERE project_id = 'p'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(rev(&pool).await > seen, "autopilot_state update");
        seen = rev(&pool).await;

        let run_id = sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, mode, created_at)
             VALUES ('p', 'x', 'running', 'shadow', '2026-12-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        assert!(rev(&pool).await > seen, "run insert");
        seen = rev(&pool).await;

        sqlx::query("UPDATE runs SET status = 'completed', gate_status = 'passed', completed_at = '2026-12-01T01:00:00Z' WHERE id = ?")
            .bind(run_id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(rev(&pool).await > seen, "run status/gate update");
        seen = rev(&pool).await;

        // An update of a column the roster does not read leaves the revision alone.
        sqlx::query("UPDATE runs SET stdout = 'noise' WHERE id = ?")
            .bind(run_id)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(rev(&pool).await, seen, "unrelated run column");

        let decision = sqlx::query(
            "INSERT INTO shadow_decisions (run_id, tool_name, decision, action_class,
                                           classifier_version, created_at)
             VALUES (?, 'Bash', 'allow', 'net', 1, '2026-12-01T00:00:00Z')",
        )
        .bind(run_id)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        assert!(rev(&pool).await > seen, "shadow decision insert");
        seen = rev(&pool).await;

        assert!(
            crate::governance::shadow::set_verdict(&pool, decision, "approve")
                .await
                .unwrap()
        );
        assert!(rev(&pool).await > seen, "verdict");
        seen = rev(&pool).await;

        sqlx::query("UPDATE autopilot_global SET wip_limit = 5")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM shadow_decisions WHERE id = ?")
            .bind(decision)
            .execute(&pool)
            .await
            .unwrap();
        assert!(rev(&pool).await > seen, "shadow decision delete");
    }

    fn computations(pool: &SqlitePool) -> u64 {
        slot_for(&mut lock_slots(), &pool.connect_options()).started
    }

    #[tokio::test]
    async fn fifty_concurrent_roster_calls_run_one_computation() {
        let pool = crate::testdb::fresh_pool().await;
        seed_project(&pool, "p").await;
        let mut calls = tokio::task::JoinSet::new();
        for _ in 0..50 {
            let pool = pool.clone();
            calls.spawn(async move { project_roster_cached(&pool).await.unwrap() });
        }
        let answers = calls.join_all().await;
        assert_eq!(answers.len(), 50);
        assert!(answers.iter().all(|a| a.len() == 1 && a == &answers[0]));
        assert_eq!(computations(&pool), 1);
    }

    #[tokio::test]
    async fn a_dropped_first_caller_does_not_stop_the_computation() {
        let pool = crate::testdb::fresh_pool().await;
        seed_project(&pool, "p").await;
        let first = tokio::spawn({
            let pool = pool.clone();
            async move { project_roster_cached(&pool).await }
        });
        while computations(&pool) == 0 {
            tokio::task::yield_now().await;
        }
        first.abort();
        let _ = first.await;

        assert_eq!(project_roster_cached(&pool).await.unwrap().len(), 1);
        assert_eq!(computations(&pool), 1);
    }

    #[tokio::test]
    async fn a_failed_computation_reaches_its_waiters_and_is_not_kept() {
        let pool = crate::testdb::fresh_pool().await;
        seed_project(&pool, "p").await;
        sqlx::query("ALTER TABLE autopilot_global RENAME TO autopilot_global_hidden")
            .execute(&pool)
            .await
            .unwrap();
        let (a, b) = tokio::join!(project_roster_cached(&pool), project_roster_cached(&pool));
        assert!(a.is_err() && b.is_err(), "{a:?} {b:?}");

        sqlx::query("ALTER TABLE autopilot_global_hidden RENAME TO autopilot_global")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(project_roster_cached(&pool).await.unwrap().len(), 1);
    }
}
