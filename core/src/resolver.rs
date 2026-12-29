//! The half of the conflict resolver that starts one: it finds an escalated merge, stages the
//! conflict in a worktree of its own, and hands that to an agent.
//!
//! **It lives outside the queue's executor on purpose.** The executor holds a pool, not an
//! `AppState`, so it cannot start runs: a resolution takes as long as an agent takes, and the
//! queue's contract is that a repository is held for the length of a git command. Escalating
//! releases the repository; this loop picks the conflict up afterwards, and every other project's
//! merges carry on in between.
//!
//! The other half is `git_exec::verify_resolution`, which refuses a resolution that threw work away.

mod continuation;
mod discards;
mod excused_land;
mod finished;
mod gate_infra;
mod gate_retry;
mod governance;
mod inherited;
mod merge_scope;
mod moot;
mod parent_red;
mod prefmt;
pub(crate) mod premark;
mod prompt;
mod refusal_store;
mod skips;

use crate::state::AppState;
pub use discards::DISCARDED_UNKNOWN;
use discards::record_discards;
use finished::{
    announce_once, branch_already_queued, finished_merge_head, request_is_moot, short_head,
};
use gate_retry::{GateRequest, GateRunner, MAX_ERRORED_RELEASES, Refusals, Retry};
pub use inherited::sweep_parent_gate_checkouts;
use moot::{MootCursor, settle_moot, settle_moot_batch};
use prompt::resolution_prompt;

/// The built-in tools a conflict-resolution run is denied (everything but the six it needs).
pub(crate) use prompt::denied_tools as resolver_denied_tools;
use std::ops::ControlFlow;

/// The once-per-boot pass of the tickets migration, off the startup path (it makes git calls per
/// row), best-effort and idempotent: it settles the moot `vcs_requests` rows by the resolver's own rules, then closes with the note
/// `legacy_cleanup` the `conflict:` tickets left with no unsettled row and the `direct-write:` ones
/// older than the TTL. A failure is logged and never stops the daemon.
pub async fn legacy_cleanup(pool: &sqlx::SqlitePool) {
    settle_moot(pool).await;
    match crate::task_claims::startup_cleanup::close_legacy_at(pool, chrono::Utc::now()).await {
        Ok(0) => {}
        Ok(closed) => tracing::info!("closed {closed} legacy ticket(s) at startup"),
        Err(error) => tracing::warn!(%error, "could not close the legacy tickets at startup"),
    }
}

/// How often the daemon looks for a conflict nobody has attempted.
///
/// Much slower than the queue's own 500ms: the queue's poll is one cheap indexed query, while a
/// tick here can mint an agent, and the asker has already been told their merge did not happen.
/// A minute's latency costs nothing next to a launch nobody wanted.
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// How often the loop looks for an escalated conflict nobody has picked up yet, between full ticks.
/// A tick of that look is `launch_once` alone, which is one indexed read when there is nothing to
/// do; the minute-long cadence above stays for every other pass, which can touch git. Escalations
/// are written by several paths, so polling this cheaply is what cuts the pickup latency without
/// threading a wake-up through all of them.
const LAUNCH_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Looks for conflicts to resolve, forever. Spawned once by `main.rs`.
///
/// Five passes on one tick, separate because they are about different rows at different moments:
/// one stops a resolution nobody needs any more, one starts a resolution, one hands a finished
/// resolution to the queue (`land_finished`), one says what an already-published one cost, and
/// `settle_moot` marks rows that no longer want a person (which also keeps `next_conflict` from
/// launching on them). Sharing a tick is all they share — the discards pass runs even when the
/// others have been stopped, argued at `record_discards`.
///
/// The tick also carries `scan_direct_writes` (`task_claims::direct_write::scan_all`), which
/// notices an integration branch that moved without the queue and opens its `direct-write:`
/// ticket. It shares the tick for the cadence only, runs last, is bounded, and fails open.
///
/// Stopping comes before starting: a tick that minted before it cancelled could spend on a project
/// already at its ceiling because of work that is about to be cancelled.
pub async fn run_resolution_loop(state: AppState) {
    // Before the first tick: `launch_once` must not pick a row this pass is about to settle.
    let started = std::time::Instant::now();
    legacy_cleanup(&state.pool).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    tracing::info!(elapsed_ms, "legacy cleanup done");
    let mut interval = tokio::time::interval(POLL_INTERVAL);
    let mut launch_interval = tokio::time::interval(LAUNCH_POLL_INTERVAL);
    let mut refused = Refusals::default();
    let moot_cursor = MootCursor::default();
    loop {
        tokio::select! {
            _ = interval.tick() => full_tick(&state, &mut refused, &moot_cursor).await,
            _ = launch_interval.tick() => {
                launch_once(&state).await;
            }
        }
    }
}

/// One full pass of the resolution loop.
async fn full_tick(state: &AppState, refused: &mut Refusals, moot_cursor: &MootCursor) {
    // First, so a conflict tree's delivery that failed is settled before anything resolves it.
    step_with_timeout(
        "deliver_conflicts",
        crate::task_claims::launch::delivery::sweep(&state.pool),
    )
    .await;
    // Steps that only read and then write one self-contained row are bounded, so a wedged one
    // costs its own tick and not the loop. `cancel_settled` (aborts a run, then writes the
    // feed), `launch_once` (mints a run row and spawns an agent) and `land_finished` (enqueues
    // a vcs request across several statements) are NOT wrapped: dropping their future at an
    // await point could leave a half-cancelled run, a run row without its agent, or a
    // half-landed request. They keep their own inner deadlines.
    cancel_settled(state).await;
    step_with_timeout("release_unfinished", release_unfinished(&state.pool)).await;
    step_with_timeout("open_conflict_tickets", open_conflict_tickets(&state.pool)).await;
    launch_once(state).await;
    land_finished(&state.pool, refused).await;
    step_with_timeout("record_discards", record_discards(&state.pool)).await;
    step_with_timeout("settle_moot", settle_moot_batch(&state.pool, moot_cursor)).await;
    step_with_timeout(
        "close_settled_conflicts",
        crate::task_claims::autoclose::close_settled_conflicts(&state.pool),
    )
    .await;
    // Before the scan, and on its own: the scan's git work can use up its whole timeout.
    step_with_timeout(
        "close_stale_tickets",
        crate::task_claims::autoclose::close_stale(&state.pool),
    )
    .await;
    step_with_timeout(
        "scan_direct_writes",
        crate::task_claims::direct_write::scan_all(&state.pool),
    )
    .await;
}

/// Longest one bounded step of a tick may run before it is abandoned until the next tick.
const STEP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);

/// Runs one step under `STEP_TIMEOUT`, saying which step wedged if it does.
async fn step_with_timeout<T>(name: &str, step: impl std::future::Future<Output = T>) -> Option<T> {
    match tokio::time::timeout(STEP_TIMEOUT, step).await {
        Ok(out) => Some(out),
        Err(_) => {
            tracing::warn!(
                step = name,
                "resolver: step timed out and was abandoned until the next tick"
            );
            None
        }
    }
}

/// What the kill-switch read allows the launcher to do.
#[derive(Debug, PartialEq, Eq)]
enum SwitchReading {
    Clear,
    Engaged,
    Unreadable(String),
}

/// Keeps "engaged" and "could not be read" apart: both stop the launch (fail closed), but only
/// the first is a statement about the switch.
fn read_switch(read: sqlx::Result<bool>) -> SwitchReading {
    match read {
        Ok(false) => SwitchReading::Clear,
        Ok(true) => SwitchReading::Engaged,
        Err(error) => SwitchReading::Unreadable(error.to_string()),
    }
}

/// Total resolution runs one conflict may be given, the first included. An attempt that ended
/// without a verdict is retried until this many have been spent; after that the row stays
/// escalated for a person.
pub(crate) const MAX_RESOLUTION_ATTEMPTS: i64 = 3;

/// How much of a failed gate's output (its tail) is carried into the next attempt's prompt.
const GATE_TAIL_CHARS: i64 = 4000;

/// Frees escalated conflicts whose resolution run ended without a verdict, so `next_conflict`
/// mints a fresh attempt.
///
/// **Only `cancelled` and `interrupted`, plus a `completed` run whose gate `errored`.** The first two
/// were stopped — a restart, a cancel — before the agent said anything; an errored gate is
/// infrastructure (a pool timeout) rather than a verdict on the resolution, so the work is redone
/// instead of refused for good by `land_finished`. An errored release gives its attempt back (bounded by `MAX_ERRORED_RELEASES` per request, then `land_finished`
/// re-runs the gate). A `completed` run whose gate `failed` is freed
/// too, under the cap, with the gate's output tail appended to the request's `output_tail` so the
/// next prompt shows the agent what broke. A run that failed or gave up had its attempt, and that
/// stays a person's. A run with a `successor_run_id` is never freed. A row somebody settled (`settled_at`), one a later success already
/// settled, or one no longer `escalated` is left alone, and `MAX_RESOLUTION_ATTEMPTS` bounds the
/// loop. The count is `resolution_attempts`, bumped by the claim in `create_run_with`, and also
/// by a worktree-provisioning failure there, which counts the attempt without claiming the row.
/// Returns how many rows were released.
async fn release_unfinished(pool: &sqlx::SqlitePool) -> u64 {
    // Read first: almost every tick has nothing to release, and an UPDATE that changes no row still
    // takes SQLite's write lock. The same predicate as the release below, as a plain SELECT.
    let ids: Vec<i64> = match sqlx::query_scalar(
        "SELECT id FROM vcs_requests
          WHERE status = 'escalated'
            AND op = 'merge'
            AND from_resolution = 0
            AND settled_at IS NULL
            AND resolution_run_id IS NOT NULL
            AND resolution_attempts < ?
            AND resolution_run_id IN (
                SELECT id FROM runs
                 WHERE status IN ('cancelled', 'interrupted')
                    OR (status = 'completed' AND gate_status IN ('errored', 'failed')
                        AND successor_run_id IS NULL)
            )
            AND NOT EXISTS (
                SELECT 1 FROM vcs_requests AS settled
                 WHERE settled.project_id = vcs_requests.project_id
                   AND settled.args = vcs_requests.args
                   AND settled.status = 'succeeded'
                   AND settled.id > vcs_requests.id
            )",
    )
    .bind(MAX_RESOLUTION_ATTEMPTS)
    .fetch_all(pool)
    .await
    {
        Ok(ids) => ids,
        Err(error) => {
            tracing::warn!(%error, "resolver: could not look for unfinished resolutions");
            return 0;
        }
    };
    // Which of them ended on an errored gate: those give their attempt back (infrastructure is not
    // an attempt), up to `MAX_ERRORED_RELEASES` per request; past that they are left for
    // `land_finished`, which re-runs the gate and then refuses.
    let ids_json = serde_json::to_string(&ids).unwrap_or_else(|_| "[]".to_owned());
    let errored_rows: Vec<(i64, Option<String>)> = sqlx::query_as(
        "SELECT c.id, r.gate_output FROM vcs_requests AS c
           JOIN runs AS r ON r.id = c.resolution_run_id
          WHERE r.status = 'completed' AND r.gate_status = 'errored'
            AND c.id IN (SELECT value FROM json_each(?))",
    )
    .bind(&ids_json)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    // An infrastructure error (the machine was busy, not the merge wrong) is never released: the
    // resolution stays attached and `land_finished` re-runs only its gate (`gate_infra`), so no new
    // agent is launched and no attempt is spent or given back.
    let infra: Vec<i64> = errored_rows
        .iter()
        .filter(|(_, output)| gate_infra::is_infra_reason(output.as_deref()))
        .map(|(id, _)| *id)
        .collect();
    let errored: Vec<i64> = (errored_rows.into_iter().map(|(id, _)| id))
        .filter(|id| !infra.contains(id))
        .collect();
    let mut spent = Vec::new();
    for id in &errored {
        if gate_retry::errored_releases(pool, *id).await >= MAX_ERRORED_RELEASES {
            spent.push(*id);
        }
    }
    let errored: Vec<i64> = errored
        .into_iter()
        .filter(|id| !spent.contains(id))
        .collect();
    // A run a daemon restart interrupted never got a verdict either: it gives its attempt back
    // under the same cap. Past the cap it is still released (no run is left to land), but spends
    // its attempt. A cancelled run always spends it.
    let interrupted: Vec<i64> = sqlx::query_scalar(
        "SELECT c.id FROM vcs_requests AS c
           JOIN runs AS r ON r.id = c.resolution_run_id
          WHERE r.status = 'interrupted'
            AND c.id IN (SELECT value FROM json_each(?))",
    )
    .bind(&ids_json)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut giving_back = errored.clone();
    for id in interrupted {
        if gate_retry::errored_releases(pool, id).await < MAX_ERRORED_RELEASES {
            giving_back.push(id);
        }
    }
    let ids: Vec<i64> = ids
        .into_iter()
        .filter(|id| !spent.contains(id) && !infra.contains(id))
        .collect();
    let errored = giving_back;
    if ids.is_empty() {
        return 0;
    }
    let ids_json = serde_json::to_string(&ids).unwrap_or_else(|_| "[]".to_owned());
    // A red that was conflict markers left in is carried as their `file:line` list.
    premark::relabel_marked(pool, &ids_json).await;
    // A failed gate may be a real regression the agent introduced, so the next attempt is shown the
    // gate's output. The link to the old run is cleared by the release below, so the tail is
    // carried on the request's `output_tail` (which `launch_once` puts in the prompt) first, bounded.
    let carried = sqlx::query(
        "UPDATE vcs_requests
            SET output_tail = COALESCE(output_tail, '')
                || char(10) || char(10) || ?
                || char(10) || (SELECT substr(gate_output, -?) FROM runs
                                 WHERE runs.id = vcs_requests.resolution_run_id)
          WHERE status = 'escalated'
            AND op = 'merge'
            AND from_resolution = 0
            AND settled_at IS NULL
            AND resolution_run_id IS NOT NULL
            AND resolution_attempts < ?
            AND resolution_run_id IN (
                SELECT id FROM runs
                 WHERE status = 'completed' AND gate_status = 'failed'
                   AND successor_run_id IS NULL AND gate_output IS NOT NULL
            )",
    )
    .bind(premark::PREVIOUS_FAILURE)
    .bind(GATE_TAIL_CHARS)
    .bind(MAX_RESOLUTION_ATTEMPTS)
    .execute(pool)
    .await;
    if let Err(error) = carried {
        tracing::warn!(%error, "resolver: could not carry a failed gate's output to the next attempt");
    }
    let released = sqlx::query(
        "UPDATE vcs_requests
            SET resolution_run_id = NULL
          WHERE status = 'escalated'
            AND op = 'merge'
            AND from_resolution = 0
            AND settled_at IS NULL
            AND resolution_run_id IS NOT NULL
            AND resolution_attempts < ?
            AND resolution_run_id IN (
                SELECT id FROM runs
                 WHERE status IN ('cancelled', 'interrupted')
                    OR (status = 'completed' AND gate_status IN ('errored', 'failed')
                        AND successor_run_id IS NULL)
            )
            AND NOT EXISTS (
                SELECT 1 FROM vcs_requests AS settled
                 WHERE settled.project_id = vcs_requests.project_id
                   AND settled.args = vcs_requests.args
                   AND settled.status = 'succeeded'
                   AND settled.id > vcs_requests.id
            )
            AND id IN (SELECT value FROM json_each(?))",
    )
    .bind(MAX_RESOLUTION_ATTEMPTS)
    .bind(&ids_json)
    .execute(pool)
    .await;
    match released {
        Ok(done) => {
            if done.rows_affected() > 0 {
                give_back_errored_attempts(pool, &errored).await;
                tracing::info!(
                    released = done.rows_affected(),
                    "resolver: releasing conflicts whose resolution ended without a verdict for a fresh attempt"
                );
            }
            done.rows_affected()
        }
        Err(error) => {
            tracing::warn!(%error, "resolver: could not release unfinished resolutions");
            0
        }
    }
}

/// Gives back the attempt of each request just released off an errored gate, and counts the release
/// against `MAX_ERRORED_RELEASES`. Only a row that really was released (`resolution_run_id` now
/// NULL) is touched.
async fn give_back_errored_attempts(pool: &sqlx::SqlitePool, errored: &[i64]) {
    for id in errored {
        let given = sqlx::query(
            "UPDATE vcs_requests
                SET resolution_attempts = MAX(resolution_attempts - 1, 0)
              WHERE id = ? AND resolution_run_id IS NULL AND status = 'escalated'",
        )
        .bind(id)
        .execute(pool)
        .await;
        match given {
            Ok(done) if done.rows_affected() > 0 => {
                gate_retry::note_errored_release(pool, *id).await;
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(request_id = id, %error, "resolver: could not give back an errored attempt");
            }
        }
    }
}

/// Opens a `conflict:<source>-><target>` ticket for every conflict the loop has given up on: its
/// `MAX_RESOLUTION_ATTEMPTS` are spent and no resolution of it is live, or the same merge was
/// escalated more than once. Fail-open: a ticket that could not be written is only logged, since
/// the gate owns the red and the escalated row is still there for a person.
async fn open_conflict_tickets(pool: &sqlx::SqlitePool) {
    if let Err(error) = crate::task_claims::machine::open_conflict_tickets(
        pool,
        MAX_RESOLUTION_ATTEMPTS,
        chrono::Utc::now(),
    )
    .await
    {
        tracing::warn!(%error, "resolver: could not open the tickets of spent conflicts");
    }
}

/// One escalated merge, as the launcher reads it.
#[derive(sqlx::FromRow)]
struct Candidate {
    id: i64,
    op: String,
    args: String,
    project_id: String,
    project_root: String,
    /// Git's own account of the conflict, which goes into the prompt. `None` once retention has
    /// cleared it (`vcs::prune`), and the resolution is still worth starting without it — the
    /// conflict is in the branches, not in the text.
    output_tail: Option<String>,
    /// The count as `next_conflict` read it, in the same statement that chose the row: the baseline
    /// `ensure_attempt_spent` compares against. A second read for it could fail under load and leave
    /// the backstop with no baseline, so a lost count went unspent.
    resolution_attempts: i64,
}

/// The oldest conflict nobody has attempted, or `None`.
///
/// **Each condition excludes a different thing.** `resolution_run_id IS NULL` is the one attempt
/// for this row: a value there means an agent has already had it, whether it succeeded, gave up,
/// or crashed. `from_resolution = 0` is the loop brake: a landing that came out of a resolution
/// and conflicted anyway escalates to a person, because resolving it would produce another landing
/// that can conflict, one agent per turn, for ever. `op = 'merge'` is the vocabulary — every other
/// operation escalates for reasons an agent in a worktree cannot touch.
///
/// **The same conflict arriving twice.** The one-attempt rule is per ROW, and a conflict is not a
/// row: two people, or a person and a session's `--land`, can each queue `X into Y`, each
/// escalation carrying its own NULL. So a conflict is skipped while another resolution of the SAME
/// operation is still live — `args` is the stored JSON, so comparing it compares source and target
/// exactly, and `LIVE_RUN_STATUSES` is the same liveness the concurrency sweep derives slots from.
///
/// **Live, and not "ever attempted".** Blacklisting the branch pair for good would refuse an agent
/// for ever to a branch that, after a cancelled attempt, moved on and genuinely conflicted again.
/// Repetition against the SAME escalation is refused by `resolution_run_id IS NULL`; this only
/// ensures two never run at once.
///
/// **A conflict that has stopped being one** is the commonest case in practice. Somebody settles
/// the merge another way — by hand, with the target brought in first, or by the resolution this
/// loop minted landing under its own branch name — and the old escalated row stays behind,
/// terminal, reading as an unattempted conflict. A later `succeeded` naming the same operation is
/// what says so. Later by id, because a merge that succeeded BEFORE this escalation is a different
/// event: the branches moved on and conflicted afterwards, which is how a conflict appears at all.
///
/// The same thing while a resolution is already RUNNING needs a live run cancelled rather than a
/// row skipped: that is `cancel_settled`, which asks the settlement question in exactly these words
/// so that a change to one is visibly a change to both. What the two do not share is which runs
/// count as live (see `settled_resolutions`): skipping is right for a resolution paused at
/// `awaiting_approval`, and stopping one is not.
///
/// **A row `settle_moot` or a person has settled is never launched either.** `settled_at` is set
/// when git says the source is already in its target or is gone, or when somebody put the row away
/// from the Waiting page; on a dismissed row an agent would override a person's "nobody needs to
/// act". The later-success subquery below stays: it covers the tick before `settle_moot` has run,
/// which runs after this on the same tick.
///
/// **`resolution_attempts < MAX_RESOLUTION_ATTEMPTS` caps the retries of an unclaimed row.** A
/// worktree that could not be made counts an attempt but leaves `resolution_run_id` NULL, so
/// without the cap a permanent failure would be retried every tick for ever. For the normal path it
/// is a no-op: `release_unfinished` only frees rows whose attempts are already under the cap.
///
/// Separated from `launch_once` so the filter can be tested against a pool alone.
///
/// **`skipped` is the per-row escape from a head that cannot be started**: ids the loop has set
/// aside for a while (`skips`), so a row whose own stored operation is unusable does not stay
/// `ORDER BY id LIMIT 1` for ever in front of the younger ones.
async fn next_conflict_except(
    pool: &sqlx::SqlitePool,
    skipped: &[i64],
) -> sqlx::Result<Option<Candidate>> {
    sqlx::query_as(
        "SELECT id, op, args, project_id, project_root, output_tail, resolution_attempts
           FROM vcs_requests AS conflict
          WHERE status = 'escalated'
            AND op = 'merge'
            AND resolution_run_id IS NULL
            AND resolution_attempts < ?
            AND from_resolution = 0
            AND settled_at IS NULL
            AND id NOT IN (SELECT value FROM json_each(?))
            AND NOT EXISTS (
                SELECT 1
                  FROM vcs_requests AS attempted
                  JOIN runs ON runs.id = attempted.resolution_run_id
                 WHERE attempted.project_id = conflict.project_id
                   AND attempted.args = conflict.args
                   AND runs.status IN ('running', 'awaiting_approval')
            )
            AND NOT EXISTS (
                SELECT 1 FROM vcs_requests AS settled
                 WHERE settled.project_id = conflict.project_id
                   AND settled.args = conflict.args
                   AND settled.status = 'succeeded'
                   AND settled.id > conflict.id
            )
          ORDER BY id
          LIMIT 1",
    )
    .bind(MAX_RESOLUTION_ATTEMPTS)
    .bind(skips::as_json(skipped))
    .fetch_optional(pool)
    .await
}

#[cfg(test)]
async fn next_conflict(pool: &sqlx::SqlitePool) -> sqlx::Result<Option<Candidate>> {
    next_conflict_except(pool, &[]).await
}

/// A running resolution whose conflict has stopped being one.
#[derive(sqlx::FromRow)]
struct Settled {
    request_id: i64,
    project_id: String,
    run_id: i64,
    /// The later `succeeded` request that settled the same operation — named in the feed, because
    /// "cancelled" without it reads as the daemon changing its mind.
    settled_id: i64,
}

/// Every running resolution whose conflict a later request has already settled.
///
/// **`running`, and not `next_conflict`'s pair of live statuses**, on purpose. That filter asks "is
/// an attempt under way", and a resolution paused at `awaiting_approval` is one, so it must not be
/// handed to a second agent. This one asks "is there something here to stop", and a paused run is
/// not: `finalize_termination`'s status write is a compare-and-set on `running`, so calling it for
/// a paused run would abort the task and leave the row saying `awaiting_approval` with its proposal
/// still pending — stranded, holding its project's slot, because `reconcile_stranded_approvals`
/// heals such a row only at startup and only once its proposal has stopped being pending. A paused
/// agent is also not spending anything, and spending is what this pass exists to stop.
///
/// Ending one properly means rejecting the proposal and closing the run in the same transaction,
/// which `proposals` does not offer.
///
/// Separated from `cancel_settled` so the filter can be tested without a run runner; the caller
/// does the stopping.
async fn settled_resolutions(pool: &sqlx::SqlitePool) -> sqlx::Result<Vec<Settled>> {
    sqlx::query_as(
        "SELECT conflict.id AS request_id,
                conflict.project_id AS project_id,
                conflict.resolution_run_id AS run_id,
                (SELECT MIN(s.id)
                   FROM vcs_requests AS s
                  WHERE s.project_id = conflict.project_id
                    AND s.args = conflict.args
                    AND s.status = 'succeeded'
                    AND s.id > conflict.id) AS settled_id
           FROM vcs_requests AS conflict
           JOIN runs ON runs.id = conflict.resolution_run_id
          WHERE runs.status = 'running'
            AND EXISTS (
                SELECT 1
                  FROM vcs_requests AS s
                 WHERE s.project_id = conflict.project_id
                   AND s.args = conflict.args
                   AND s.status = 'succeeded'
                   AND s.id > conflict.id
            )
          ORDER BY conflict.id",
    )
    .fetch_all(pool)
    .await
}

/// Stops resolutions whose conflict somebody else has already settled.
///
/// **`next_conflict`'s "settled by a later success" condition, for a run instead of a row.** A row
/// skipped costs nothing; a run left alive costs an agent, a concurrency slot, and money, for a
/// conflict that no longer exists.
///
/// **`args` is the comparison, exactly as in `next_conflict`**: it is the stored JSON, so comparing
/// it compares source and target and nothing else. And `settled.id > conflict.id`, because a merge
/// that succeeded BEFORE this conflict is a different event.
///
/// A run whose handle has gone answers `false` and is left alone rather than logged about every
/// minute: its row is stuck `running` with nothing to abort, which `reconcile_orphaned_runs` fixes
/// at the next start.
async fn cancel_settled(state: &AppState) {
    let settled = match settled_resolutions(&state.pool).await {
        Ok(rows) => rows,
        // Best-effort like every other polling loop here: a failed poll is the next tick's problem.
        Err(error) => {
            tracing::warn!(%error, "resolver: could not look for resolutions to stop");
            return;
        }
    };

    for row in settled {
        if !crate::execution::runs::finalize_termination(state, row.run_id, "cancelled").await {
            continue;
        }
        tracing::info!(
            vcs_request_id = row.request_id,
            run_id = row.run_id,
            settled_by = row.settled_id,
            "resolver: cancelled a resolution whose conflict was settled another way"
        );
        // Said where the person who asked for the merge is already looking, and it names the
        // request that settled it: a resolution that simply stops reads as the daemon giving up on
        // something, which is the opposite of what happened.
        let _ = crate::feed::append(
            &state.pool,
            Some(row.project_id.as_str()),
            "vcs_resolution_cancelled",
            &format!(
                "stopped resolving vcs request {}: request {} already settled the same merge",
                row.request_id, row.settled_id
            ),
            Some(row.run_id),
            Some(&crate::feed::Subject::Vcs(row.request_id)),
        )
        .await;
    }
}

/// The `settled_reason` of an escalated merge whose conflict was gone when the resolver staged it:
/// the merge came out clean. The row stops wanting a person and the waiting caller runs the merge
/// again (`tree_job::landing::settle_escalated`).
pub(crate) const CONFLICT_GONE: &str = "conflict-gone";

/// Why the resolver is deliberately not starting resolutions: a state somebody chose or a budget
/// that ran out, as opposed to a project that is merely full.
#[derive(Debug, PartialEq, Eq)]
enum Hold {
    KillSwitch,
    KillSwitchUnreadable(String),
    Budget(String),
}

impl Hold {
    fn reason(&self) -> String {
        match self {
            Hold::KillSwitch => "the kill switch is engaged".to_owned(),
            Hold::KillSwitchUnreadable(error) => {
                format!("the kill switch could not be read ({error})")
            }
            Hold::Budget(reason) => format!("the budget is exhausted ({reason})"),
        }
    }
}

/// The checks `launch_once` makes before it looks for a conflict, shared with
/// [`held_reason`] so the tree's grace never disagrees with the launcher about what holds it.
async fn launch_hold(state: &AppState) -> Option<Hold> {
    // The emergency stop, and it has no exemptions — `runs::create_run` makes the same argument at
    // its own door. Fails closed: a switch that cannot be read stops runs rather than starting them.
    match read_switch(crate::governance::autopilot::kill_switch_engaged(&state.pool).await) {
        SwitchReading::Clear => {}
        SwitchReading::Engaged => return Some(Hold::KillSwitch),
        SwitchReading::Unreadable(error) => return Some(Hold::KillSwitchUnreadable(error)),
    }
    // A resolution costs an agent, so it is spend, and spend is what the budget governs.
    //
    // **The WIP limit and the attention brake are deliberately NOT consulted here**, and the
    // difference is worth stating because they sit next to the budget in every other loop. Both pace
    // work the daemon is proposing to START — a scheduled rule, a repo trigger. A
    // resolution starts nothing: it finishes something already in flight, whose branch is written,
    // whose merge was asked for, and which is stuck until somebody clears the conflict. Deferring it
    // for a busy project would leave that work stranded precisely when the project is busy enough
    // for the conflict to matter.
    if let crate::governance::budget::BudgetDecision::Pause { reason, .. } =
        crate::quota::permits_new_run(state, chrono::Utc::now()).await
    {
        return Some(Hold::Budget(reason));
    }
    None
}

/// The last hold `note_hold` logged, so a hold that lasts hours says so once and not every tick.
static LAST_HOLD: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// When `launch_once` last saw the account limit refuse a resolution run. The limit is decided
/// inside `create_run`, so this is the only record of it a tree can read.
static ACCOUNT_LIMIT_SEEN: std::sync::Mutex<Option<std::time::Instant>> =
    std::sync::Mutex::new(None);

/// How long an account-limit sighting keeps counting as a hold: a few ticks, so a stopped loop
/// does not hold a landing for ever.
const ACCOUNT_LIMIT_FRESH: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Logs the start and the end of a hold, and nothing in between.
fn note_hold(hold: Option<&Hold>) {
    note_hold_reason(hold.map(Hold::reason));
}

fn note_hold_reason(reason: Option<String>) {
    let mut last = LAST_HOLD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if *last == reason {
        return;
    }
    match &reason {
        Some(reason) => tracing::warn!(
            %reason,
            "resolver: no conflict resolution will start while this holds"
        ),
        None => tracing::info!("resolver: no longer held; conflict resolutions can start again"),
    }
    *last = reason;
}

/// Why the resolver is deliberately held right now (kill switch, budget, account limit), or `None`
/// when it is free. A tree waiting on the resolver does not spend its grace while this is `Some`:
/// the resolver did not decline the conflict, it was not allowed to look at it.
pub(crate) async fn held_reason(state: &AppState) -> Option<String> {
    if let Some(hold) = launch_hold(state).await {
        return Some(hold.reason());
    }
    let seen = *ACCOUNT_LIMIT_SEEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if seen.is_some_and(|seen| seen.elapsed() < ACCOUNT_LIMIT_FRESH) {
        return Some("the account limit holds new claude runs".to_owned());
    }
    // The sighting above dies with the process. The brake `create_run` consults keeps its pause in
    // `schema_meta`, so a restart during a limit still finds it. A resolution always launches claude.
    stored_pause(&state.pool, chrono::Utc::now()).await
}

/// The reason the stored claude-run pause (plan limit or failure breaker) still holds at `now`.
/// A database error reads as no pause: the brake itself fails open the same way.
async fn stored_pause(
    pool: &sqlx::SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    let until = crate::execution::runs::limit_brake::paused_until(pool)
        .await
        .ok()
        .flatten()
        .filter(|until| *until > now)?;
    Some(format!(
        "the account limit holds new claude runs until {}",
        until.to_rfc3339()
    ))
}

/// Records whether the last launch attempt was refused by the account limit.
fn note_account_limit(seen: bool) {
    *ACCOUNT_LIMIT_SEEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = seen.then(std::time::Instant::now);
}

/// Settles an escalated merge whose conflict was gone when it was staged, and gives back the
/// attempt the claim counted: nothing was tried, so nothing was spent.
async fn settle_conflict_gone(pool: &sqlx::SqlitePool, request_id: i64) {
    match crate::execution::vcs::settle(pool, request_id, CONFLICT_GONE).await {
        Ok(true) => {
            if let Err(error) = sqlx::query(
                "UPDATE vcs_requests
                    SET resolution_attempts = MAX(resolution_attempts - 1, 0)
                  WHERE id = ?",
            )
            .bind(request_id)
            .execute(pool)
            .await
            {
                tracing::warn!(request_id, %error, "resolver: could not give back the attempt of a gone conflict");
            }
            tracing::info!(
                request_id,
                "resolver: the merge came out clean, so its conflict is gone; settled without an attempt"
            );
        }
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(request_id, %error, "resolver: could not settle a gone conflict");
        }
    }
}

/// Starts at most one resolution, and returns the run it started.
///
/// **One per pass, deliberately.** Each resolution occupies one of its project's concurrency slots,
/// so a backlog is drained in id order, one start at a time, rather than asked for all at once.
///
/// A `Busy` answer starts nothing, so the pass goes on to the oldest conflict of a project it has
/// not asked yet: a full project must not hold back the others. That is remembered
/// only within the pass, because a slot may be free by the next one.
async fn launch_once(state: &AppState) -> Option<i64> {
    if let Some(hold) = launch_hold(state).await {
        note_hold(Some(&hold));
        return None;
    }
    note_hold(None);

    let mut skipped = skips::active();
    loop {
        let candidate = match next_conflict_except(&state.pool, &skipped).await {
            Ok(candidate) => candidate?,
            // Best-effort like every other polling loop here: a failed poll is the next tick's
            // problem.
            Err(error) => {
                tracing::warn!(%error, "resolver: could not look for conflicts to resolve");
                return None;
            }
        };
        match launch_candidate(state, &candidate).await {
            ControlFlow::Break(started) => return started,
            ControlFlow::Continue(()) => {
                skips::pass_over_project(&state.pool, &candidate.project_id, &mut skipped).await?
            }
        }
    }
}

/// Hands one candidate to an agent. `Break` ends the pass, with the run if one started; `Continue`
/// says only this candidate's project cannot take one now.
async fn launch_candidate(state: &AppState, candidate: &Candidate) -> ControlFlow<Option<i64>> {
    // `escalated` is reached by more than a conflict — `verify_resolution` refuses onto it too — and
    // the ones it refuses are already resolutions. Those are excluded by `from_resolution = 0`
    // above; what is left here is a row whose operation will not parse, which the queue itself
    // treats as terminal and unexecutable rather than as work.
    let (source, target) =
        match crate::execution::vcs::Op::from_stored(&candidate.op, &candidate.args) {
            Ok(crate::execution::vcs::Op::Merge { source, target }) => (source, target),
            Ok(other) => {
                let why = format!("a row selected as a merge parsed as {}", other.kind());
                return ControlFlow::Break(skips::refuse_row(&state.pool, candidate, &why).await);
            }
            Err(error) => {
                let why = format!("its stored operation could not be parsed: {error}");
                return ControlFlow::Break(skips::refuse_row(&state.pool, candidate, &why).await);
            }
        };

    // An earlier resolution of this same conflict whose session still fits is continued with only
    // what the target gained since; anything else starts cold, as it always did.
    let prior = continuation::find(&state.pool, &candidate.project_id, &candidate.args).await;
    let prompt = match &prior {
        Some(prior) if prior.state == continuation::TreeState::MidMerge => {
            prompt::unfinished_merge_prompt(source.as_str(), target.as_str())
        }
        Some(prior) => {
            let work =
                prompt::gather_new_work(&candidate.project_root, &prior.branch, target.as_str())
                    .await;
            prompt::continuation_prompt(target.as_str(), &work)
        }
        None => {
            let facts =
                prompt::gather(&candidate.project_root, source.as_str(), target.as_str()).await;
            // A governance file cannot be edited by a resolution tree: no agent is spent on it.
            let governed = governance::governed(&facts.conflicted);
            if !governed.is_empty() {
                return ControlFlow::Break(
                    governance::escalate(&state.pool, candidate, &governed).await,
                );
            }
            resolution_prompt(
                source.as_str(),
                target.as_str(),
                &facts,
                candidate.output_tail.as_deref(),
            )
        }
    };
    // A retry reads what the last attempt got wrong (markers left in, or its gate's tail) first.
    let prompt = premark::lead_with_previous_failure(prompt, candidate.output_tail.as_deref());
    let attempts_before = candidate.resolution_attempts;
    let resolution = crate::execution::runs::Resolution {
        request_id: candidate.id,
        source: source.as_str().to_owned(),
        target: target.as_str().to_owned(),
    };
    let (project_id, project_root) = (candidate.project_id.clone(), candidate.project_root.clone());
    let started = match &prior {
        Some(prior) => {
            crate::execution::runs::create_resolution_run_resuming(
                state,
                prompt,
                project_id,
                project_root,
                resolution,
                prior.session_id.clone(),
            )
            .await
        }
        None => {
            crate::execution::runs::create_resolution_run(
                state,
                prompt,
                project_id,
                project_root,
                resolution,
            )
            .await
        }
    };

    note_account_limit(matches!(
        started,
        Err(crate::execution::runs::CreateRunError::AccountLimit(_))
    ));
    match started {
        Ok(run_id) => {
            tracing::info!(
                vcs_request_id = candidate.id,
                run_id,
                source = source.as_str(),
                target = target.as_str(),
                "resolver: started a conflict resolution"
            );
            // The feed is the only surface this pillar has, and a daemon that mints an agent on its
            // own has to say so where the person who asked for the merge is already looking.
            let _ = crate::feed::append(
                &state.pool,
                Some(candidate.project_id.as_str()),
                "vcs_resolution_started",
                &format!(
                    "resolving the conflict between {} and {} (vcs request {})",
                    source.as_str(),
                    target.as_str(),
                    candidate.id
                ),
                Some(run_id),
                Some(&crate::feed::Subject::Vcs(candidate.id)),
            )
            .await;
            if prior.is_some() {
                continuation::note_continued(
                    &state.pool,
                    &candidate.project_id,
                    candidate.id,
                    run_id,
                )
                .await;
            }
            ControlFlow::Break(Some(run_id))
        }
        // None of `Busy`, `NoRoomOnDisk` and `AccountLimit` is about the row, so none sets it
        // aside in `skips`; only the parse arms above do. `Busy` is about the project taking a run
        // now, so the pass goes on to other projects. The disk and the plan are everybody's, so
        // those two end the pass.
        //
        // No attempt is spent: `Busy` is refused before the resolution is claimed, so the next
        // pass asks again. Not a warning — a busy project deferring its own resolution is the
        // documented consequence of charging a resolution a slot.
        Err(crate::execution::runs::CreateRunError::Busy) => {
            tracing::debug!(
                vcs_request_id = candidate.id,
                project_id = %candidate.project_id,
                "resolver: the project is full; its conflict waits for a slot"
            );
            ControlFlow::Continue(())
        }
        // Not spent either, for the same reason: the refusal comes before any claim is written. Said
        // as the disk rather than as a full project, because the two are cleared by different hands.
        // Only items are asked about the disk today; this is here so the day a resolution is, the
        // log does not send somebody looking for a slot.
        Err(crate::execution::runs::CreateRunError::NoRoomOnDisk(refusal)) => {
            tracing::info!(
                vcs_request_id = candidate.id,
                project_id = %candidate.project_id,
                %refusal,
                "resolver: the disk is too full for a checkout; its conflict waits"
            );
            ControlFlow::Break(None)
        }
        // The plan limit holds new claude runs: refused before any claim is written, so the attempt
        // is not spent and the conflict waits for the brake to lift.
        Err(crate::execution::runs::CreateRunError::AccountLimit(message)) => {
            tracing::info!(
                vcs_request_id = candidate.id,
                project_id = %candidate.project_id,
                %message,
                "resolver: the account limit holds new claude runs; its conflict waits"
            );
            ControlFlow::Break(None)
        }
        // The owner paused the project: refused before any claim is written, so no attempt is
        // spent. Only this project is held, so the pass goes on to the others.
        Err(crate::execution::runs::CreateRunError::Paused) => {
            tracing::debug!(
                vcs_request_id = candidate.id,
                project_id = %candidate.project_id,
                "resolver: the project is paused; its conflict waits"
            );
            ControlFlow::Continue(())
        }
        // The merge came out clean when it was staged: the conflict is gone, which is neither a
        // failed resolution nor a question for a person. The claim counted an attempt and
        // `fail_provisioning` ended the run; the row is settled and the attempt given back, and
        // whoever waits on the merge runs it again.
        Err(crate::execution::runs::CreateRunError::Worktree(error))
            if crate::execution::worktree::is_merged_cleanly(&error) =>
        {
            settle_conflict_gone(&state.pool, candidate.id).await;
            ControlFlow::Break(None)
        }
        // Everything else HAS spent the attempt, because the claim is written before the conflict is
        // staged — see `create_run_with`. `fail_provisioning` has already put the reason in the feed;
        // this is the log line that names the request it was about.
        Err(error) => {
            tracing::warn!(
                vcs_request_id = candidate.id,
                %error,
                "resolver: the conflict could not be handed to an agent"
            );
            // The count is written by `create_run_with` on a best-effort basis (`let _ =`), so a
            // write that was lost (a busy database under load) would leave a permanently failing
            // row at the head of the queue with its attempts unspent. The launcher is the one that
            // promises the cap, so it backstops it: if the row is still open and unclaimed, and
            // nobody counted, it counts here.
            ensure_attempt_spent(&state.pool, candidate.id, attempts_before).await;
            ControlFlow::Break(None)
        }
    }
}

/// Makes sure a failed hand-off cost the request one attempt.
///
/// A row `create_run_with` already counted, claimed or settled is left alone; only a still-open,
/// unclaimed row whose counter has not moved since `attempts_before` is bumped.
async fn ensure_attempt_spent(pool: &sqlx::SqlitePool, id: i64, before: i64) {
    // Retried a few times: the write this backstops was lost to a busy database, and the same
    // pressure can refuse this one too. The UPDATE is guarded on `before`, so a retry after a write
    // that actually landed matches no row and cannot count twice.
    for attempt in 1..=COUNT_WRITE_TRIES {
        match sqlx::query(
            "UPDATE vcs_requests
                SET resolution_attempts = resolution_attempts + 1
              WHERE id = ? AND resolution_run_id IS NULL AND settled_at IS NULL
                AND resolution_attempts = ?",
        )
        .bind(id)
        .bind(before)
        .execute(pool)
        .await
        {
            Ok(_) => return,
            Err(error) if attempt == COUNT_WRITE_TRIES => {
                tracing::warn!(vcs_request_id = id, %error, "resolver: could not count a failed hand-off");
            }
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
        }
    }
}

/// How many times `ensure_attempt_spent` tries its write before giving up.
const COUNT_WRITE_TRIES: u32 = 5;

/// Whether the branch a worktree is asking to land was produced by a conflict resolver.
///
/// **It reads the run out of the BRANCH and then asks the database about that run.** Joining
/// `worktrees` to `vcs_requests` on the tree's current owner is wrong once a resolution run pauses
/// for approval: the resume is a NEW run id and the `worktrees` row is rewritten to it, so the tree
/// no longer names the run the escalation recorded, and the landing would be published unverified.
/// The branch is opened once and never renamed, so it is the durable half; the answer also
/// survives the GC collecting the tree.
///
/// **The run the branch names is not always the run the escalation records.** A resolution that
/// paused for approval resumes as a successor (`runs.rs` moves `resolution_run_id` and the worktree
/// row to it) while the branch keeps the ORIGINAL run's name, so the lookup also matches the run
/// that currently owns the worktree on this branch.
///
/// Scoped to the project, or two projects' branch names would decide each other's.
pub async fn landing_is_a_resolution(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    branch: &str,
) -> bool {
    // A branch this daemon did not open cannot be a resolution's output, and every resolution's is
    // one it opened.
    let Some(run) = crate::execution::worktree::run_behind_branch(branch) else {
        return false;
    };
    let found: sqlx::Result<bool> = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM vcs_requests
              WHERE project_id = ? AND (resolution_run_id = ? OR resolution_run_id IN (
                        SELECT owner_id FROM worktrees WHERE owner_kind = 'run' AND branch = ?))
         )",
    )
    .bind(project_id)
    .bind(run)
    .bind(branch)
    .fetch_one(pool)
    .await;
    match found {
        Ok(found) => found,
        // Fails toward verifying. A landing wrongly treated as a resolution is refused if its tip has
        // one parent, which costs an ordinary session one escalation it can answer; a resolution
        // wrongly treated as ordinary is published without anything having checked that it kept both
        // sides, which is the loss this whole mechanism exists to prevent.
        Err(error) => {
            tracing::warn!(
                project_id,
                branch,
                %error,
                "could not tell whether a landing came out of a conflict resolution; verifying it"
            );
            true
        }
    }
}

/// The escalated request a resolution's landing answers, if `branch` is one.
///
/// The same lookup `landing_is_a_resolution` makes, minus the boolean collapse — `land.rs` needs
/// the ROW, to link `vcs_requests.resolved_by` at the moment the resolution is admitted, so the
/// session still waiting on the original ticket follows the link instead of reading a terminal
/// `escalated` and stopping.
///
/// `None` on anything that keeps `landing_is_a_resolution` from answering `true` for the same
/// branch — a branch this daemon never opened, one whose run never escalated anything, or a
/// database read that failed. Fails toward NOT linking rather than guessing: a resolution admitted
/// without a link still lands and still tells `/wait` the truth eventually, once its own row goes
/// terminal and the caller polls it directly; a wrong link would point a person at the wrong row.
pub async fn escalated_request_id(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    branch: &str,
) -> Option<i64> {
    let run = crate::execution::worktree::run_behind_branch(branch)?;
    let found: sqlx::Result<Option<i64>> = sqlx::query_scalar(
        "SELECT id FROM vcs_requests
          WHERE project_id = ? AND (resolution_run_id = ? OR resolution_run_id IN (
                    SELECT owner_id FROM worktrees WHERE owner_kind = 'run' AND branch = ?))
          ORDER BY id
          LIMIT 1",
    )
    .bind(project_id)
    .bind(run)
    .bind(branch)
    .fetch_optional(pool)
    .await;
    match found {
        Ok(id) => id,
        Err(error) => {
            tracing::warn!(
                project_id,
                branch,
                %error,
                "could not look up the escalation a resolution answers; landing it unlinked"
            );
            None
        }
    }
}

/// The target of the escalated merge a resolution's landing answers, if `branch` is one.
///
/// What `land::resolve_target` admits a resolution's landing onto when the project's landing-target
/// table does not name it. The authority is the escalated row, not the caller: that merge was queued,
/// admitted and run before it conflicted, so its target was chosen then. A caller cannot widen it by
/// asking — a resolution naming any other branch gets the ordinary answer.
///
/// `None` on anything `escalated_request_id` answers `None` for, and on a row that is not a merge.
/// Fails toward refusing the landing, never toward admitting a target nobody recorded.
pub async fn escalated_target(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    branch: &str,
) -> Option<String> {
    let id = escalated_request_id(pool, project_id, branch).await?;
    let stored: sqlx::Result<(String, String)> =
        sqlx::query_as("SELECT op, args FROM vcs_requests WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await;
    let (op, args) = match stored {
        Ok(row) => row,
        Err(error) => {
            tracing::warn!(
                project_id,
                branch,
                %error,
                "could not read the escalation a resolution answers; refusing its target"
            );
            return None;
        }
    };
    match crate::execution::vcs::Op::from_stored(&op, &args) {
        Ok(crate::execution::vcs::Op::Merge { target, .. }) => Some(target.as_str().to_owned()),
        _ => None,
    }
}

/// One finished resolution, as `land_finished` reads it.
#[derive(sqlx::FromRow)]
struct Finished {
    id: i64,
    op: String,
    args: String,
    project_id: String,
    worktree_path: String,
    branch: String,
    base_sha: Option<String>,
    completed_at: Option<String>,
    gate_status: Option<String>,
    run_status: String,
    run_id: i64,
    gate_output: Option<String>,
}

/// How long a completed run is left alone before its worktree is read, so a run that is about to
/// hand off to a successor (which then owns the tree) is not mistaken for a finished one.
const HANDOFF_GRACE: chrono::Duration = chrono::Duration::minutes(2);

/// Hands a finished conflict resolution to the queue, so the agent never has to.
///
/// The agent resolves and commits and stops; `nucleos-core --land` is held by the classifier on every
/// call and is not on its PATH anyway. This pass does what that command would have: `land::submit`
/// with the escalation's own target, which still routes the branch through `verify_resolution`
/// (`landing_is_a_resolution`) and links the escalation to the new row. That target is admitted even
/// when the project's landing-target table does not list it (`escalated_target`), so a conflict on
/// a merge between two feature branches is not refused here.
///
/// A resolution run that `failed`, or `completed` without a committed merge, is announced once per
/// request (`RESOLUTION_FAILED_KIND`) and never handed over.
///
/// A resolution counts as finished when its run `completed` (not cancelled), has no
/// successor and ended more than `HANDOFF_GRACE` ago, and its worktree holds a committed merge: no
/// `MERGE_HEAD`, a second parent, and a HEAD that is not the base it was opened on. Idempotent from
/// existing rows alone: `resolved_by IS NULL` is the brake, and a refusal is remembered in memory
/// per (request, head) so it is not even looked at again every tick. The announcement itself is
/// deduplicated durably (`announce_once`): the in-memory set is empty after every restart, but the
/// feed is not, so a still-escalated request is not re-announced each time the daemon starts. A
/// request that is moot (its source branch is gone, or already part of its target) is not announced
/// at all. Fails closed under the kill switch.
async fn land_finished(pool: &sqlx::SqlitePool, refused: &mut Refusals) {
    land_finished_with(pool, refused, &gate_retry::project_gate()).await;
}

/// Whether the loop has refused, for good, what resolution run `run` left for `request`: the
/// durable refusal `land_finished` records for that (request, head), the empty head standing for a
/// run with no finished merge commit. A refused run that `release_unfinished` does not free (a gate
/// errored on infrastructure, or with its errored releases spent) is never acted on again, so the
/// tree driver must stop counting the request as the resolver's. Fails toward "not refused".
pub(crate) async fn gave_up(pool: &sqlx::SqlitePool, request: i64, run: i64) -> bool {
    let worktree: sqlx::Result<Option<(String, Option<String>)>> = sqlx::query_as(
        "SELECT w.path, w.base_sha
           FROM runs AS r
           JOIN worktrees AS w
             ON w.owner_kind = 'run' AND w.removed_at IS NULL AND w.path = r.cwd
            AND w.owner_id = (SELECT MAX(w2.owner_id) FROM worktrees w2
                         WHERE w2.owner_kind = 'run' AND w2.removed_at IS NULL
                           AND w2.path = r.cwd)
          WHERE r.id = ?",
    )
    .bind(run)
    .fetch_optional(pool)
    .await;
    let Ok(Some((path, base_sha))) = worktree else {
        return false;
    };
    let head = finished_merge_head(std::path::Path::new(&path), base_sha.as_deref())
        .await
        .unwrap_or_default();
    let mut cache = refusal_store::RefusalCache::default();
    refusal_store::is_refused(pool, &mut cache, request, &head).await
}

/// `land_finished` with the gate re-run behind `gate_runner`, which tests replace.
///
/// A resolution whose run's gate `failed` or `errored` gets the gate re-run once at its head (`gate_retry`): the
/// re-run is spawned, so this tick does not wait for it, and the next one reads its outcome. Green
/// on the retry goes on to the queue like a `passed` run; red again, or a retry that could not run,
/// is announced with what failed. An `errored` gate that names infrastructure (`gate_infra`) is
/// re-run on its own with backoff, up to `MAX_GATE_INFRA_RETRIES`, and then escalated by reason.
async fn land_finished_with(
    pool: &sqlx::SqlitePool,
    refused: &mut Refusals,
    gate_runner: &GateRunner,
) {
    if crate::governance::autopilot::kill_switch_engaged(pool)
        .await
        .unwrap_or(true)
    {
        return;
    }
    let finished: Vec<Finished> = match sqlx::query_as(
        "SELECT c.id, c.op, c.args, c.project_id, w.path AS worktree_path, w.branch,
                w.base_sha, r.completed_at, r.gate_status, r.status AS run_status,
                r.id AS run_id, r.gate_output
           FROM vcs_requests AS c
           JOIN runs AS r ON r.id = c.resolution_run_id
           JOIN worktrees AS w
             ON w.owner_kind = 'run' AND w.removed_at IS NULL AND w.path = r.cwd
            -- A resume child takes the worktree over (owner_id moves), so match it by path.
            AND w.owner_id = (SELECT MAX(w2.owner_id) FROM worktrees w2
                         WHERE w2.owner_kind = 'run' AND w2.removed_at IS NULL
                           AND w2.path = r.cwd)
          WHERE c.status = 'escalated'
            AND c.op = 'merge'
            AND c.from_resolution = 0
            AND c.resolved_by IS NULL
            AND r.status IN ('completed', 'failed')
            AND r.successor_run_id IS NULL
            AND c.project_id NOT IN (SELECT project_id FROM project_pauses)
            AND NOT EXISTS (SELECT 1 FROM vcs_requests s
                             WHERE s.project_id = c.project_id AND s.args = c.args
                               AND s.status = 'succeeded' AND s.id > c.id)
          ORDER BY c.id",
    )
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "resolver: could not look for finished resolutions");
            return;
        }
    };

    for row in finished {
        let old_enough = row
            .completed_at
            .as_deref()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .is_some_and(|at| chrono::Utc::now() - at.with_timezone(&chrono::Utc) > HANDOFF_GRACE);
        if !old_enough {
            continue;
        }
        let head = if row.run_status == "completed" {
            finished_merge_head(
                std::path::Path::new(&row.worktree_path),
                row.base_sha.as_deref(),
            )
            .await
        } else {
            None
        };
        let Some(head) = head else {
            // Ended with nothing the queue could land (failed, or stopped short of a committed
            // merge): said once per request, because the escalation would otherwise sit
            // `resolving` with nobody told. The empty head is the dedupe key.
            if refused.insert(pool, (row.id, String::new())).await {
                // Nobody has anything to do for a request whose branch is gone or already landed.
                if request_is_moot(pool, &row).await {
                    tracing::debug!(
                        vcs_request_id = row.id,
                        "resolver: not announcing a failed resolution of a moot request"
                    );
                    continue;
                }
                let why = if row.run_status == "completed" {
                    "its run ended without a finished merge commit"
                } else {
                    "its run failed"
                };
                let summary = format!(
                    "{}'s conflict resolution on {} was not handed to the queue: {why}; \
                     it needs a person",
                    row.project_id, row.branch
                );
                announce_once(pool, &summary).await;
            }
            continue;
        };
        if refused.contains(pool, &(row.id, head.clone())).await {
            continue;
        }
        let target = match crate::execution::vcs::Op::from_stored(&row.op, &row.args) {
            Ok(crate::execution::vcs::Op::Merge { target, .. }) => target,
            _ => continue,
        };
        // The `resolved_by` link is written best-effort by `land::submit`; if it was lost, the
        // queue still holds the row this branch was admitted as. Fail toward not submitting.
        match branch_already_queued(pool, &row.project_id, &row.branch).await {
            Ok(false) => {}
            Ok(true) => continue,
            Err(error) => {
                tracing::warn!(
                    vcs_request_id = row.id,
                    %error,
                    "resolver: could not check whether a finished resolution is already queued"
                );
                continue;
            }
        }
        // Conflict markers left in fail the attempt before any gate is spent on it: recorded as a
        // failed gate with the `file:line` list, which `release_unfinished` frees under the cap.
        if premark::refuse_marked(pool, row.run_id, &row.worktree_path).await {
            refused.insert(pool, (row.id, head)).await;
            continue;
        }
        // A formatting-only red must never fail a resolution (once per head).
        prefmt::before_gate(row.id, &head, &row.worktree_path, &row.gate_status).await;
        // `completed` says the agent stopped, not that the project's gate passed; the queue's land
        // builds nothing, so a resolution that broke the tests would be published unseen.
        match row.gate_status.as_deref() {
            None | Some("passed") => {}
            // An infrastructure error (`gate_infra`) is not the one retry below: only the gate is
            // re-run, with backoff and a bound, and no attempt is spent.
            Some(gate) if gate_infra::is_infra_gate(gate, row.gate_output.as_deref()) => {
                let request = GateRequest {
                    pool: pool.clone(),
                    project_id: row.project_id.clone(),
                    run_id: row.run_id,
                    worktree: std::path::PathBuf::from(&row.worktree_path),
                };
                let key = (row.id, head.clone());
                let reason = row.gate_output.as_deref().unwrap_or_default();
                let named = (&row.project_id[..], &row.branch[..], short_head(&head));
                match refused
                    .infra
                    .next(key, request, gate_runner, reason, named)
                    .await
                {
                    gate_infra::Next::Wait => continue,
                    gate_infra::Next::Land => {}
                    gate_infra::Next::Refuse(summary) => {
                        refused.insert(pool, (row.id, head)).await;
                        announce_once(pool, &summary).await;
                        continue;
                    }
                }
            }
            Some(gate) => {
                // A red gate and an `errored` one are both re-run once at this head. `errored` is
                // infrastructure (a pool timeout under load) and says nothing about the merge;
                // `release_unfinished` redoes the agent's work for it only while its errored
                // releases last (`MAX_ERRORED_RELEASES`), so a run that still has an errored gate
                // by now must get its gate measured again rather than be refused unmeasured.
                let retry = if matches!(gate, "failed" | "errored") {
                    let request = GateRequest {
                        pool: pool.clone(),
                        project_id: row.project_id.clone(),
                        run_id: row.run_id,
                        worktree: std::path::PathBuf::from(&row.worktree_path),
                    };
                    Some(
                        refused
                            .retry_gate((row.id, head.clone()), request, gate_runner)
                            .await,
                    )
                } else {
                    None
                };
                match retry {
                    Some(Retry::Pending) => continue,
                    Some(Retry::Passed) => tracing::info!(
                        vcs_request_id = row.id,
                        "resolver: the gate of a finished resolution passed on its one retry"
                    ),
                    _ => {
                        let summary = gate_retry::refusal(
                            &row.project_id,
                            &row.branch,
                            short_head(&head),
                            gate,
                            row.gate_output.as_deref(),
                            retry.as_ref(),
                        );
                        refused.insert(pool, (row.id, head)).await;
                        announce_once(pool, &summary).await;
                        continue;
                    }
                }
            }
        }
        // A gate passed by excuse (red on the parents) is not a green gate at this head: only such
        // runs wait for the real gate here; every other run goes straight on.
        if refused.infra.excused.contains(row.run_id) {
            let request = GateRequest {
                pool: pool.clone(),
                project_id: row.project_id.clone(),
                run_id: row.run_id,
                worktree: std::path::PathBuf::from(&row.worktree_path),
            };
            match refused
                .confirms
                .check((row.id, head.clone()), request, gate_runner)
                .await
            {
                excused_land::Confirm::Pending => continue,
                excused_land::Confirm::Green => {}
                excused_land::Confirm::Red(why) => {
                    let summary = excused_land::refusal(
                        &row.project_id,
                        &row.branch,
                        short_head(&head),
                        &why,
                    );
                    refused.insert(pool, (row.id, head)).await;
                    announce_once(pool, &summary).await;
                    continue;
                }
            }
        }
        let repo = match crate::execution::vcs::resolve_repo(pool, &row.project_id).await {
            Ok(repo) => repo,
            Err(error) => {
                tracing::warn!(
                    vcs_request_id = row.id,
                    ?error,
                    "resolver: could not resolve the repository of a finished resolution"
                );
                continue;
            }
        };
        let deadline = std::time::Instant::now() + crate::execution::git_exec::OPERATION_TIMEOUT;
        let project_root = std::path::PathBuf::from(repo.root());
        let outcome = crate::execution::land::submit(
            pool,
            &repo,
            &project_root,
            &row.branch,
            Some(target.as_str()),
            deadline,
            // The daemon handing over what its own resolver finished: nobody typed this landing,
            // and metric 2 reads the column to count the conflicts it closed alone.
            crate::execution::vcs::Origin::Daemon,
        )
        .await;
        match outcome {
            Ok(landing) => tracing::info!(
                vcs_request_id = row.id,
                landing,
                "resolver: handed a finished resolution to the queue"
            ),
            Err(refusal) => {
                let head8 = short_head(&head).to_owned();
                refused.insert(pool, (row.id, head)).await;
                // `NotAdmitted` was already announced by `land::submit` itself.
                if !matches!(refusal, crate::execution::land::LandRefusal::NotAdmitted(_)) {
                    let summary = format!(
                        "{}'s conflict resolution on {} at {head8} was not handed to the queue: {}",
                        row.project_id,
                        row.branch,
                        refusal.message()
                    );
                    announce_once(pool, &summary).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_pool() -> sqlx::SqlitePool {
        crate::testdb::fresh_pool().await
    }

    /// With nothing to release, `release_unfinished` returns 0 and leaves every row as it was.
    #[tokio::test]
    async fn release_unfinished_with_no_match_changes_nothing() {
        let pool = test_pool().await;
        // An escalated conflict still being resolved by a running run: not releasable.
        let request = escalated_merge(&pool, false).await;
        insert_run(&pool, 1, "running").await;
        sqlx::query("UPDATE vcs_requests SET resolution_run_id = 1 WHERE id = ?")
            .bind(request)
            .execute(&pool)
            .await
            .unwrap();
        let before: (Option<i64>, i64, Option<String>) = sqlx::query_as(
            "SELECT resolution_run_id, resolution_attempts, output_tail FROM vcs_requests WHERE id = ?",
        )
        .bind(request)
        .fetch_one(&pool)
        .await
        .unwrap();

        assert_eq!(release_unfinished(&pool).await, 0);

        let after: (Option<i64>, i64, Option<String>) = sqlx::query_as(
            "SELECT resolution_run_id, resolution_attempts, output_tail FROM vcs_requests WHERE id = ?",
        )
        .bind(request)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(before, after);
        assert_eq!(after.0, Some(1));
    }

    #[test]
    fn kill_switch_read_error_is_not_reported_as_engaged() {
        assert_eq!(read_switch(Ok(false)), SwitchReading::Clear);
        assert_eq!(read_switch(Ok(true)), SwitchReading::Engaged);
        let unreadable = read_switch(Err(sqlx::Error::PoolTimedOut));
        assert!(
            matches!(unreadable, SwitchReading::Unreadable(_)),
            "a read error must fail closed without claiming the switch is engaged: {unreadable:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_wedged_step_is_abandoned_after_the_step_timeout() {
        let out = step_with_timeout("wedged", std::future::pending::<()>()).await;
        assert!(out.is_none());
        assert_eq!(step_with_timeout("fine", async { 7 }).await, Some(7));
    }

    async fn escalated_merge(pool: &sqlx::SqlitePool, from_resolution: bool) -> i64 {
        escalated_merge_of(pool, "feat/x", from_resolution).await
    }

    /// A run row for the deduplication to read liveness off. Minimal on purpose: what the filter
    /// asks about a resolution's run is its status and nothing else.
    async fn insert_run(pool: &sqlx::SqlitePool, id: i64, status: &str) {
        sqlx::query(
            "INSERT INTO runs (id, project_id, prompt, status, mode, created_at)
             VALUES (?, 'proj', 'resolve it', ?, 'worktree', ?)",
        )
        .bind(id)
        .bind(status)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .expect("insert the resolution's run");
    }

    /// An escalated merge, admitted through the real INSERT so the stored operation is the one the
    /// launcher will actually have to parse back.
    ///
    /// The source is a parameter because the attempt is claimed against the OPERATION: rows that
    /// name the same two branches are the same conflict, so a test about the per-row exclusions has
    /// to give each row a conflict of its own or it is testing deduplication by accident.
    async fn escalated_merge_of(
        pool: &sqlx::SqlitePool,
        source: &str,
        from_resolution: bool,
    ) -> i64 {
        escalated_merge_into(pool, source, "master", from_resolution).await
    }

    /// `escalated_merge_of`, into a target other than `master`.
    async fn escalated_merge_into(
        pool: &sqlx::SqlitePool,
        source: &str,
        target: &str,
        from_resolution: bool,
    ) -> i64 {
        let repo = crate::execution::vcs::ResolvedRepo::synthetic("proj", "C:/repo", "proj");
        let op = crate::execution::vcs::Op::Merge {
            source: source.into(),
            target: target.into(),
        };
        let id = if from_resolution {
            crate::execution::vcs::submit_resolution(
                pool,
                &repo,
                &op,
                crate::execution::vcs::Origin::Shell,
            )
            .await
        } else {
            crate::execution::vcs::submit(pool, &repo, &op, crate::execution::vcs::Origin::Shell)
                .await
        }
        .expect("admit the merge");
        sqlx::query("UPDATE vcs_requests SET status = 'escalated' WHERE id = ?")
            .bind(id)
            .execute(pool)
            .await
            .expect("escalate it");
        id
    }

    /// Links an escalation to the run resolving it, which is what `launch_once` does the moment it
    /// mints one. The column is the only thing that says a resolution is under way at all.
    async fn resolving(pool: &sqlx::SqlitePool, request: i64, run: i64) {
        sqlx::query("UPDATE vcs_requests SET resolution_run_id = ? WHERE id = ?")
            .bind(run)
            .bind(request)
            .execute(pool)
            .await
            .expect("link the conflict to its resolution");
    }

    /// The same merge, published — by whoever got there. Admitted through the real INSERT like every
    /// other row here, then given the ending it is being tested for.
    async fn succeeded_merge_of(
        pool: &sqlx::SqlitePool,
        source: &str,
        from_resolution: bool,
    ) -> i64 {
        let id = escalated_merge_of(pool, source, from_resolution).await;
        sqlx::query(
            "UPDATE vcs_requests SET status = 'succeeded', result_sha = 'abc' WHERE id = ?",
        )
        .bind(id)
        .execute(pool)
        .await
        .expect("publish it");
        id
    }

    /// Once the cap is spent and the last resolution ended, nothing will retry the conflict, so the
    /// loop leaves a `conflict:` ticket for whoever picks the work up.
    #[tokio::test]
    async fn the_loop_opens_a_conflict_ticket_once_the_attempts_are_spent() {
        let pool = test_pool().await;
        let request = escalated_merge(&pool, false).await;
        insert_run(&pool, 1, "cancelled").await;
        resolving(&pool, request, 1).await;
        sqlx::query("UPDATE vcs_requests SET resolution_attempts = ? WHERE id = ?")
            .bind(MAX_RESOLUTION_ATTEMPTS)
            .bind(request)
            .execute(&pool)
            .await
            .expect("spend the attempts");
        open_conflict_tickets(&pool).await;
        let key = crate::task_claims::keys::normalize(
            "conflict:feat/x->master",
            std::path::Path::new(""),
        )
        .expect("a conflict key");
        let ticket =
            crate::task_claims::store::live_by_key(&pool, "proj", &key, chrono::Utc::now())
                .await
                .expect("read the ticket");
        assert!(ticket.is_some(), "the spent conflict has a live ticket");
    }

    /// A resolution run that was cancelled or interrupted gets a fresh attempt, up to the cap; one
    /// that finished, a settled row, and a row at the cap are left alone.
    #[tokio::test]
    async fn an_attempt_without_a_verdict_is_released_for_a_fresh_one() {
        let pool = test_pool().await;
        let cancelled = escalated_merge_of(&pool, "feat/c", false).await;
        let interrupted = escalated_merge_of(&pool, "feat/i", false).await;
        let failed = escalated_merge_of(&pool, "feat/f", false).await;
        let settled = escalated_merge_of(&pool, "feat/s", false).await;
        let capped = escalated_merge_of(&pool, "feat/k", false).await;
        for (req, run, status) in [
            (cancelled, 1, "cancelled"),
            (interrupted, 2, "interrupted"),
            (failed, 3, "failed"),
            (settled, 4, "cancelled"),
            (capped, 5, "cancelled"),
        ] {
            insert_run(&pool, run, status).await;
            resolving(&pool, req, run).await;
            sqlx::query("UPDATE vcs_requests SET resolution_attempts = 1 WHERE id = ?")
                .bind(req)
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query(
            "UPDATE vcs_requests SET settled_at = 'now', settled_reason = 'dismissed' WHERE id = ?",
        )
        .bind(settled)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE vcs_requests SET resolution_attempts = ? WHERE id = ?")
            .bind(MAX_RESOLUTION_ATTEMPTS)
            .bind(capped)
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(release_unfinished(&pool).await, 2);

        let free: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM vcs_requests WHERE resolution_run_id IS NULL ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(free, vec![cancelled, interrupted]);
        let next = next_conflict(&pool)
            .await
            .unwrap()
            .expect("a released conflict");
        assert_eq!(next.id, cancelled);
    }

    /// An interrupted run (a daemon restart) gives its attempt back, bounded by
    /// `MAX_ERRORED_RELEASES`; a cancelled one keeps spending it.
    #[tokio::test]
    async fn an_interrupted_release_gives_the_attempt_back_and_is_bounded() {
        let pool = test_pool().await;
        let interrupted = escalated_merge_of(&pool, "feat/i", false).await;
        let cancelled = escalated_merge_of(&pool, "feat/c", false).await;
        insert_run(&pool, 1, "interrupted").await;
        insert_run(&pool, 2, "cancelled").await;
        for round in 0..MAX_ERRORED_RELEASES {
            for (req, run) in [(interrupted, 1), (cancelled, 2)] {
                sqlx::query(
                    "UPDATE vcs_requests SET resolution_run_id = ?, resolution_attempts = 1 WHERE id = ?",
                )
                .bind(run)
                .bind(req)
                .execute(&pool)
                .await
                .unwrap();
            }
            assert_eq!(release_unfinished(&pool).await, 2, "round {round}");
            assert_eq!(attempts_of(&pool, interrupted).await, 0, "round {round}");
            assert_eq!(attempts_of(&pool, cancelled).await, 1, "round {round}");
        }
        sqlx::query(
            "UPDATE vcs_requests SET resolution_run_id = 1, resolution_attempts = 1 WHERE id = ?",
        )
        .bind(interrupted)
        .execute(&pool)
        .await
        .unwrap();
        // Past the cap it is still released, but spends its attempt.
        assert_eq!(release_unfinished(&pool).await, 1);
        assert_eq!(attempts_of(&pool, interrupted).await, 1);
    }

    /// A completed run whose gate failed is freed only under the attempt cap, and the next attempt
    /// is shown the gate's output; a run that already has a successor is never freed.
    #[tokio::test]
    async fn a_failed_gate_run_is_freed_only_under_the_cap_and_not_with_a_successor() {
        let pool = test_pool().await;
        let under = escalated_merge_of(&pool, "feat/under", false).await;
        let capped = escalated_merge_of(&pool, "feat/capped", false).await;
        let successor = escalated_merge_of(&pool, "feat/succ", false).await;
        for (req, run, attempts) in [
            (under, 11, 1),
            (capped, 12, MAX_RESOLUTION_ATTEMPTS),
            (successor, 13, 1),
        ] {
            insert_run(&pool, run, "completed").await;
            sqlx::query("UPDATE runs SET gate_status = 'failed', gate_output = 'test x ... FAILED' WHERE id = ?")
                .bind(run)
                .execute(&pool)
                .await
                .unwrap();
            resolving(&pool, req, run).await;
            sqlx::query("UPDATE vcs_requests SET resolution_attempts = ? WHERE id = ?")
                .bind(attempts)
                .bind(req)
                .execute(&pool)
                .await
                .unwrap();
        }
        // successor_run_id is a foreign key: the successor has to exist.
        insert_run(&pool, 99, "completed").await;
        sqlx::query("UPDATE runs SET successor_run_id = 99 WHERE id = 13")
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(release_unfinished(&pool).await, 1);

        let free: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM vcs_requests WHERE resolution_run_id IS NULL ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(free, vec![under]);
        let next = next_conflict(&pool)
            .await
            .unwrap()
            .expect("the freed conflict");
        assert_eq!(next.id, under);
        assert!(
            next.output_tail
                .as_deref()
                .unwrap_or_default()
                .contains("test x ... FAILED")
        );
    }

    /// A cancelled attempt whose merge a later request already published is not retried.
    #[tokio::test]
    async fn a_cancelled_attempt_on_a_settled_merge_is_not_retried() {
        let pool = test_pool().await;
        let req = escalated_merge_of(&pool, "feat/done", false).await;
        insert_run(&pool, 1, "cancelled").await;
        resolving(&pool, req, 1).await;
        succeeded_merge_of(&pool, "feat/done", false).await;
        assert_eq!(release_unfinished(&pool).await, 0);
    }

    /// The three exclusions, each of which prevents a different runaway.
    #[tokio::test]
    async fn only_a_conflict_that_nobody_has_attempted_is_picked_up() {
        let pool = test_pool().await;

        // Each row is a DIFFERENT conflict, or this would be testing the deduplication below rather
        // than the three per-row exclusions it is about.
        let attempted = escalated_merge_of(&pool, "feat/attempted", false).await;
        sqlx::query("UPDATE vcs_requests SET resolution_run_id = 9 WHERE id = ?")
            .bind(attempted)
            .execute(&pool)
            .await
            .unwrap();
        // A landing that came OUT of a resolution and conflicted anyway. Resolving it would produce
        // another landing that can conflict, one agent per turn, for ever. It goes to a person.
        let looped = escalated_merge_of(&pool, "feat/looped", true).await;
        // Escalated, but not a merge: nothing an agent in a worktree can do about a push.
        let other = crate::execution::vcs::submit(
            &pool,
            &crate::execution::vcs::ResolvedRepo::synthetic("proj", "C:/repo", "proj"),
            &crate::execution::vcs::Op::Push {
                remote: "origin".into(),
                branch: "master".into(),
            },
            crate::execution::vcs::Origin::Shell,
        )
        .await
        .unwrap();
        sqlx::query("UPDATE vcs_requests SET status = 'escalated' WHERE id = ?")
            .bind(other)
            .execute(&pool)
            .await
            .unwrap();

        let fresh = escalated_merge_of(&pool, "feat/fresh", false).await;

        let picked = next_conflict(&pool)
            .await
            .expect("the query should run")
            .expect("there is one conflict left for somebody to look at");
        assert_eq!(
            picked.id, fresh,
            "picked {} — attempted={attempted}, from a resolution={looped}, not a merge={other}",
            picked.id
        );

        // And once it too has been claimed, there is nothing left to start.
        sqlx::query("UPDATE vcs_requests SET resolution_run_id = 10 WHERE id = ?")
            .bind(fresh)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            next_conflict(&pool).await.unwrap().is_none(),
            "every conflict has been attempted; a fresh agent per tick is the failure this prevents"
        );
    }

    /// A head the loop has set aside does not hide the younger rows behind it, and
    /// once nothing is set aside the oldest row is the head again.
    #[tokio::test]
    async fn a_skipped_head_lets_the_next_conflict_be_chosen() {
        let pool = test_pool().await;
        let head = escalated_merge_of(&pool, "feat/head", false).await;
        let next = escalated_merge_of(&pool, "feat/next", false).await;
        let last = escalated_merge_of(&pool, "feat/last", false).await;

        let id = |c: sqlx::Result<Option<Candidate>>| c.unwrap().map(|c| c.id);
        assert_eq!(id(next_conflict_except(&pool, &[]).await), Some(head));
        assert_eq!(id(next_conflict_except(&pool, &[head]).await), Some(next));
        assert_eq!(
            id(next_conflict_except(&pool, &[head, next]).await),
            Some(last)
        );
        assert_eq!(
            id(next_conflict_except(&pool, &[head, next, last]).await),
            None
        );
    }

    /// An unclaimed row whose attempts are spent is not picked up again. A worktree that cannot be
    /// made counts an attempt but leaves `resolution_run_id` NULL, so the cap is what stops a
    /// permanent failure from minting a run every tick; one attempt short of it still retries.
    #[tokio::test]
    async fn an_unclaimed_conflict_whose_attempts_are_spent_is_not_picked_up() {
        let pool = test_pool().await;

        let spent = escalated_merge_of(&pool, "feat/spent", false).await;
        sqlx::query("UPDATE vcs_requests SET resolution_attempts = ? WHERE id = ?")
            .bind(MAX_RESOLUTION_ATTEMPTS)
            .bind(spent)
            .execute(&pool)
            .await
            .unwrap();
        let retryable = escalated_merge_of(&pool, "feat/retryable", false).await;
        sqlx::query("UPDATE vcs_requests SET resolution_attempts = ? WHERE id = ?")
            .bind(MAX_RESOLUTION_ATTEMPTS - 1)
            .bind(retryable)
            .execute(&pool)
            .await
            .unwrap();

        let picked = next_conflict(&pool)
            .await
            .expect("the query should run")
            .expect("the row one attempt short of the cap is still retried");
        assert_eq!(
            picked.id, retryable,
            "picked {} — spent={spent}, retryable={retryable}",
            picked.id
        );

        // Once that one spends its last attempt too, there is nothing left to start.
        sqlx::query("UPDATE vcs_requests SET resolution_attempts = ? WHERE id = ?")
            .bind(MAX_RESOLUTION_ATTEMPTS)
            .bind(retryable)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            next_conflict(&pool).await.unwrap().is_none(),
            "a conflict with its attempts spent belongs to a person, not to another run"
        );
    }

    /// **The same conflict arriving by two routes.** A person queues `X into Y`, it conflicts; a
    /// session's `--land` queues the same merge minutes later. Two escalations, each with its own
    /// NULL, each eligible — so two agents would resolve the same two branches at once. The attempt
    /// has to be claimed against the conflict, not the row.
    ///
    /// The release at the end pins that the pair is not blacklisted for good: two at once is the
    /// harm; having tried once is not.
    #[tokio::test]
    async fn the_same_conflict_queued_twice_gets_one_agent_and_not_two() {
        let pool = test_pool().await;
        let first = escalated_merge(&pool, false).await;
        let again = escalated_merge(&pool, false).await;

        let picked = next_conflict(&pool)
            .await
            .unwrap()
            .expect("the first of the two is work");
        assert_eq!(picked.id, first);

        // The launcher claims it, exactly as `create_run_with` does, and the run it names is live.
        insert_run(&pool, 11, "running").await;
        sqlx::query("UPDATE vcs_requests SET resolution_run_id = 11 WHERE id = ?")
            .bind(first)
            .execute(&pool)
            .await
            .unwrap();

        assert!(
            next_conflict(&pool).await.unwrap().is_none(),
            "the duplicate names the same merge in the same project — request {again} must not mint \
             a second agent against branches another one is already editing"
        );

        // The attempt ends without resolving anything. The branch pair is not blacklisted by having
        // been tried: a conflict that is still there, or a new one on the same two branches, is work.
        sqlx::query("UPDATE runs SET status = 'cancelled' WHERE id = 11")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            next_conflict(&pool).await.unwrap().map(|it| it.id),
            Some(again),
            "once nothing is live on this pair, the escalation nobody has attempted is work again"
        );
        sqlx::query("UPDATE vcs_requests SET resolution_run_id = 12 WHERE id = ?")
            .bind(again)
            .execute(&pool)
            .await
            .unwrap();

        // A different merge in the same project is untouched by the deduplication: it is a different
        // conflict, and nobody has looked at it.
        let elsewhere = crate::execution::vcs::submit(
            &pool,
            &crate::execution::vcs::ResolvedRepo::synthetic("proj", "C:/repo", "proj"),
            &crate::execution::vcs::Op::Merge {
                source: "feat/other".into(),
                target: "master".into(),
            },
            crate::execution::vcs::Origin::Shell,
        )
        .await
        .unwrap();
        sqlx::query("UPDATE vcs_requests SET status = 'escalated' WHERE id = ?")
            .bind(elsewhere)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            next_conflict(&pool).await.unwrap().map(|it| it.id),
            Some(elsewhere),
            "deduplication is per conflict, not a stop on the whole project"
        );
    }

    /// **The conflict that stopped being one.** Somebody lands the merge another way and the
    /// escalated row stays behind: terminal, so nothing tidies it, and to the loop it still reads as
    /// work nobody has looked at.
    #[tokio::test]
    async fn a_conflict_that_somebody_else_already_settled_is_not_work() {
        let pool = test_pool().await;
        let escalated = escalated_merge(&pool, false).await;
        assert_eq!(
            next_conflict(&pool).await.unwrap().map(|it| it.id),
            Some(escalated),
            "until the merge lands some other way, it is a conflict like any other"
        );

        // Somebody settles it another way — by hand, or with the target brought in first — and asks
        // again. This time it goes through.
        let settled = escalated_merge(&pool, false).await;
        sqlx::query(
            "UPDATE vcs_requests SET status = 'succeeded', result_sha = 'abc' WHERE id = ?",
        )
        .bind(settled)
        .execute(&pool)
        .await
        .unwrap();

        assert!(
            next_conflict(&pool).await.unwrap().is_none(),
            "request {settled} published this merge, so {escalated} is a conflict that no longer \
             exists — an agent started on it resolves what somebody has already decided"
        );
    }

    /// **`next_conflict`'s settled-by-later-success condition, asked about a run instead of a row.**
    /// A row skipped costs nothing; an agent left working on a merge that has already happened costs
    /// a concurrency slot, time and money.
    #[tokio::test]
    async fn a_live_resolution_whose_conflict_was_settled_elsewhere_is_named_for_stopping() {
        let pool = test_pool().await;
        let conflict = escalated_merge_of(&pool, "feat/settled", false).await;
        insert_run(&pool, 41, "running").await;
        resolving(&pool, conflict, 41).await;

        assert!(
            settled_resolutions(&pool)
                .await
                .expect("the query should run")
                .is_empty(),
            "until the merge is published the agent is doing the only thing that will publish it"
        );

        let settled = succeeded_merge_of(&pool, "feat/settled", false).await;

        let named = settled_resolutions(&pool)
            .await
            .expect("the query should run");
        assert_eq!(
            named
                .iter()
                .map(|it| (it.request_id, it.run_id, it.settled_id))
                .collect::<Vec<_>>(),
            vec![(conflict, 41, settled)],
            // The third of the three is not bookkeeping: it is what the feed line says. A
            // resolution that simply stops reads as the daemon giving up on the conflict, which is
            // the opposite of what happened to it.
            "the row, the run to stop, and the request that settled it"
        );
    }

    /// The four ways a live resolution is left alone. Each of them, got wrong, kills an agent that
    /// is doing the work.
    #[tokio::test]
    async fn a_resolution_is_stopped_only_by_a_later_settlement_of_its_own_conflict() {
        let pool = test_pool().await;

        // One: another merge succeeding says nothing about this one. `args` is the stored JSON, so
        // comparing it compares source and target and nothing else.
        let other_pair = escalated_merge_of(&pool, "feat/other-pair", false).await;
        insert_run(&pool, 51, "running").await;
        resolving(&pool, other_pair, 51).await;
        succeeded_merge_of(&pool, "feat/somebody-else", false).await;

        // Two: a merge that succeeded EARLIER is a different event. The branches moved on and
        // conflicted afterwards, which is the ordinary way a conflict comes to exist at all — and
        // an agent stopped by it would be stopped by the very landing that caused its conflict.
        succeeded_merge_of(&pool, "feat/again", false).await;
        let again = escalated_merge_of(&pool, "feat/again", false).await;
        insert_run(&pool, 52, "running").await;
        resolving(&pool, again, 52).await;

        // Three: the run has already ended, so there is nothing to stop and nothing to say about
        // it. Without this the pass would try to cancel every resolution that ever finished, every
        // minute, for as long as the row exists.
        let finished = escalated_merge_of(&pool, "feat/finished", false).await;
        insert_run(&pool, 53, "completed").await;
        resolving(&pool, finished, 53).await;
        succeeded_merge_of(&pool, "feat/finished", false).await;

        // Four: **a resolution's own landing must not stop the resolution.** It publishes the branch
        // it worked in — `nucleos/run-54`, not the source it merged — so the operation it settles is
        // not the one it was minted for, and comparing `args` is what keeps those two apart. Pinned
        // because a comparison loosened to the project would cancel every resolution at the moment
        // it succeeded, which looks like the daemon killing its own work.
        let live = escalated_merge_of(&pool, "feat/live", false).await;
        insert_run(&pool, 54, "running").await;
        resolving(&pool, live, 54).await;
        succeeded_merge_of(&pool, "nucleos/run-54", true).await;

        // Five: a resolution paused for approval is left alone, and this one is a boundary rather
        // than an exclusion. `finalize_termination` writes its status only over `running`, so
        // stopping a paused run here would abort its task and leave the row `awaiting_approval`
        // with a pending proposal — holding a slot, healed by nothing until a startup pass that
        // wants the proposal gone first. Paused, it costs nothing and a person can still answer it.
        let paused = escalated_merge_of(&pool, "feat/paused", false).await;
        insert_run(&pool, 55, "awaiting_approval").await;
        resolving(&pool, paused, 55).await;
        succeeded_merge_of(&pool, "feat/paused", false).await;

        let named: Vec<i64> = settled_resolutions(&pool)
            .await
            .expect("the query should run")
            .iter()
            .map(|it| it.request_id)
            .collect();
        assert!(
            named.is_empty(),
            "nothing here is this pass's to stop — a different pair ({other_pair}), a success \
             that predates the conflict ({again}), a run that has already ended ({finished}), a \
             resolution's own landing ({live}) and a run paused for approval ({paused}) — yet \
             these were named: {named:?}"
        );
    }

    /// The branch a resolution produced is recognised by the run the ESCALATION recorded, read out of
    /// the branch name — never by whoever owns the worktree now.
    ///
    /// **The third assertion pins the resume case.** A resolution run that pauses for approval
    /// resumes under a new run id and the `worktrees` row is handed to the successor, so a join on
    /// the worktree's current owner would match nothing and the landing would go unverified. The
    /// branch is the half that does not move.
    #[tokio::test]
    async fn a_landing_is_recognised_as_a_resolution_by_the_run_the_escalation_recorded() {
        let pool = test_pool().await;
        let request = escalated_merge(&pool, false).await;
        sqlx::query("UPDATE vcs_requests SET resolution_run_id = 7 WHERE id = ?")
            .bind(request)
            .execute(&pool)
            .await
            .unwrap();

        assert!(landing_is_a_resolution(&pool, "proj", "nucleos/run-7").await);
        assert!(
            !landing_is_a_resolution(&pool, "proj", "nucleos/run-8").await,
            "an ordinary run's landing must not be verified as a resolution — its tip has one \
             parent, like every branch, and it would be refused for it"
        );

        // The resume: the worktree is handed to run 9, which is what a resumed approval does. The
        // branch keeps naming 7, and that is what has to carry the answer.
        crate::execution::worktree::record(
            &pool,
            crate::execution::worktree::Owner::Run(9),
            "proj",
            "C:/repo",
            "C:/wt/run-7",
            "nucleos/run-7",
            None,
        )
        .await
        .unwrap();
        assert!(
            landing_is_a_resolution(&pool, "proj", "nucleos/run-7").await,
            "a resolution that paused for approval and resumed under a new id is still a resolution \
             — this is the one that shipped broken"
        );

        assert!(
            !landing_is_a_resolution(&pool, "other", "nucleos/run-7").await,
            "the answer is scoped to the project, or two projects' branch names decide each other's"
        );
        assert!(
            !landing_is_a_resolution(&pool, "proj", "feat/ordinary").await,
            "a branch this daemon never opened cannot be a resolution's output"
        );
    }

    /// The name is written in one place and read back in another, and they have to agree — a branch
    /// this daemon opens must be one it can recognise later.
    #[test]
    fn the_branch_a_worktree_gets_names_the_run_it_was_opened_for() {
        let branch = crate::execution::worktree::Owner::Run(4242).branch_name();
        assert_eq!(
            crate::execution::worktree::run_behind_branch(&branch),
            Some(4242)
        );
        assert_eq!(
            crate::execution::worktree::run_behind_branch(
                &crate::execution::worktree::Owner::Job(4242).branch_name()
            ),
            None,
            "a job's tree is not a run's, and reading one as the other would attribute a resolution \
             to a run id that belongs to a different sequence"
        );
    }

    /// The prompt is where the resolution's safety is spent or kept, so the words that carry it are
    /// pinned. `-X ours` and its family resolve every conflict instantly, produce a green tree, and
    /// throw half the work away — and "resolve it properly" does not stop an agent that has run out
    /// of ideas from reaching for one.
    #[test]
    fn the_prompt_names_the_ways_a_resolution_can_look_right_and_still_be_wrong() {
        let prompt = resolution_prompt(
            "feat/x",
            "master",
            &prompt::Facts::default(),
            Some("CONFLICT (content): seed.txt"),
        );

        for forbidden in ["-X ours", "-X theirs", "--ours", "--theirs"] {
            assert!(
                prompt.contains(forbidden),
                "a strategy that picks a side unread has to be named, not implied: {forbidden}"
            );
        }
        assert!(
            prompt.contains("BOTH parents"),
            "the agent should know why a flattened resolution is refused before it makes one"
        );
        assert!(
            prompt.contains("ALREADY STAGED"),
            "an agent told to merge would go to the queue that refused this merge, and circle"
        );
        // Compound reads (`$(git merge-base ...)`, `cd x && grep ... | head`) stall a run waiting
        // for approval. The classifier is right to hold compound shell; the resolver cannot afford
        // to be held, so it is told to spend the extra calls instead.
        assert!(
            prompt.contains("ONE simple shell command at a time"),
            "the resolver's autonomy is what compound shell costs, and the prompt is where that is \
             cheapest to avoid"
        );
        assert!(
            prompt.contains("CONFLICT (content): seed.txt"),
            "git's own account of the conflict is the one thing here nobody has to guess at"
        );
    }

    /// The classifier holds every compound form of shell, not just `&&`: a `;` between two commands
    /// is as compound as a chain, and a prompt that names only some forms invites the others.
    #[test]
    fn the_prompt_forbids_every_form_of_shell_chaining() {
        let prompt = resolution_prompt("feat/x", "master", &prompt::Facts::default(), None);

        for (form, what) in [
            ("`;`", "a semicolon between commands"),
            ("`&&`", "an && chain"),
            ("pipe", "a pipe"),
            ("$(", "command substitution"),
        ] {
            assert!(
                prompt.contains(form),
                "the prompt must name {what} as forbidden ({form}), or the agent will reach for it"
            );
        }
    }

    /// The agent resolves, commits and stops: handing the commit to the queue is the daemon's job.
    /// `nucleos-core --land` is held by the classifier on every call and the binary is not on the
    /// agent's PATH anyway, so a prompt that asks for it produces improvisation instead of a landing.
    #[test]
    fn the_prompt_never_asks_the_agent_to_land_or_touch_path() {
        for output in [Some("CONFLICT (content): seed.txt"), None] {
            let prompt = resolution_prompt("feat/x", "master", &prompt::Facts::default(), output);
            assert!(
                !prompt.contains("--land"),
                "the agent is not the one who lands: {prompt}"
            );
            assert!(
                !prompt.contains("nucleos-core"),
                "the agent has no such binary to run: {prompt}"
            );
            assert!(
                prompt.contains("queue"),
                "the agent should be told where its commit goes once it stops"
            );
            for variable in ["PATH", "RUSTUP_HOME", "CARGO_HOME"] {
                assert!(
                    prompt.contains(variable),
                    "assigning {variable} is what stalled the earlier resolutions, so it is named"
                );
            }
            assert!(
                prompt.to_lowercase().contains("already on path"),
                "cargo needs no setup, and saying so is what stops the improvising"
            );
        }
    }

    fn git_at(dir: &std::path::Path, args: &[&str]) -> bool {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .expect("git should start")
            .success()
    }

    /// How far the resolver's worktree got before its run ended.
    #[derive(Clone, Copy, PartialEq)]
    enum Progress {
        /// Conflicts resolved and the merge committed: a 2-parent HEAD, no `MERGE_HEAD`.
        Committed,
        /// The merge is still staged and uncommitted: `MERGE_HEAD` exists.
        MidMerge,
        /// Nothing was done: HEAD is still the base the worktree was opened on.
        Untouched,
    }

    struct Scenario {
        _container: tempfile::TempDir,
        request: i64,
        branch: String,
    }

    /// A real repository where `feat/x` and `master` conflict, a worktree on `nucleos/run-7` opened at
    /// `master` and taken to `progress`, and the rows the daemon would hold for it: the escalation
    /// (project root pointed at the real repository), its run recorded as `run_status`, finished long
    /// enough ago to be past any grace, and the worktree row owned by run 7.
    async fn resolution_scenario(
        pool: &sqlx::SqlitePool,
        prefix: &str,
        run_status: &str,
        progress: Progress,
    ) -> Scenario {
        resolution_scenario_into(pool, prefix, run_status, progress, "master").await
    }

    /// `resolution_scenario`, for a conflict whose escalated merge named `target` — a branch cut from
    /// `master`, so it conflicts with `feat/x` exactly as `master` does, and the one the worktree is
    /// opened on.
    async fn resolution_scenario_into(
        pool: &sqlx::SqlitePool,
        prefix: &str,
        run_status: &str,
        progress: Progress,
        target: &str,
    ) -> Scenario {
        let container = crate::execution::git_exec::testkit::space_free_tempdir(prefix);
        let repo = container.path().join("repo");
        crate::execution::git_exec::testkit::initialize_repo(&repo);
        assert!(git_at(&repo, &["branch", "-M", "master"]));
        assert!(git_at(&repo, &["checkout", "-q", "-b", "feat/x"]));
        std::fs::write(repo.join("seed.txt"), "theirs\n").unwrap();
        assert!(git_at(&repo, &["commit", "-am", "theirs"]));
        assert!(git_at(&repo, &["checkout", "-q", "master"]));
        std::fs::write(repo.join("seed.txt"), "ours\n").unwrap();
        assert!(git_at(&repo, &["commit", "-am", "ours"]));
        if target != "master" {
            assert!(git_at(&repo, &["branch", target, "master"]));
        }
        let base = crate::execution::git_exec::tests::sha_of(&repo, target);

        let branch = crate::execution::worktree::Owner::Run(7).branch_name();
        let tree = container.path().join("run-7");
        assert!(git_at(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &branch,
                &tree.to_string_lossy(),
                target
            ]
        ));
        if progress != Progress::Untouched {
            // Conflicts, so this exits non-zero by design; the staged state is what is wanted.
            let _ = git_at(&tree, &["merge", "--no-ff", "--no-commit", "feat/x"]);
            std::fs::write(tree.join("seed.txt"), "both\n").unwrap();
            assert!(git_at(&tree, &["add", "-A"]));
            if progress == Progress::Committed {
                assert!(git_at(&tree, &["commit", "-q", "-m", "resolved"]));
            }
        }

        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root, integration_branch)
             VALUES ('proj', 'active', ?, 'master')",
        )
        .bind(repo.to_string_lossy().into_owned())
        .execute(pool)
        .await
        .expect("seed the project's roster row");

        let request = escalated_merge_into(pool, "feat/x", target, false).await;
        sqlx::query("UPDATE vcs_requests SET project_root = ? WHERE id = ?")
            .bind(repo.to_string_lossy().into_owned())
            .bind(request)
            .execute(pool)
            .await
            .unwrap();
        resolving(pool, request, 7).await;

        insert_run(pool, 7, run_status).await;
        sqlx::query("UPDATE runs SET completed_at = ? WHERE id = 7")
            .bind((chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339())
            .execute(pool)
            .await
            .unwrap();
        crate::execution::worktree::record(
            pool,
            crate::execution::worktree::Owner::Run(7),
            "proj",
            &repo.to_string_lossy(),
            &tree.to_string_lossy(),
            &branch,
            Some(&base),
        )
        .await
        .unwrap();
        // A real run's cwd is its worktree; the lookup by path relies on it.
        sqlx::query("UPDATE runs SET cwd = ? WHERE id = 7")
            .bind(tree.to_string_lossy().into_owned())
            .execute(pool)
            .await
            .unwrap();

        Scenario {
            _container: container,
            request,
            branch,
        }
    }

    /// Rows other than the escalation itself that were admitted as a resolution of `branch`.
    async fn admitted_resolutions(pool: &sqlx::SqlitePool, scenario: &Scenario) -> Vec<i64> {
        sqlx::query_scalar(
            "SELECT id FROM vcs_requests
              WHERE from_resolution = 1 AND id != ? AND args LIKE ?
              ORDER BY id",
        )
        .bind(scenario.request)
        .bind(format!("%{}%", scenario.branch))
        .fetch_all(pool)
        .await
        .unwrap()
    }

    /// The agent stops after committing and the daemon hands the commit over, once, and
    /// linked: the escalation points at the new row, the new row carries the resolution flag so
    /// `verify_resolution` still gates publication, and a later tick admits nothing more.
    #[tokio::test]
    async fn a_finished_resolution_is_handed_to_the_queue_exactly_once() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-land-",
            "completed",
            Progress::Committed,
        )
        .await;

        let mut refused = Default::default();
        land_finished(&pool, &mut refused).await;

        let admitted = admitted_resolutions(&pool, &scenario).await;
        assert_eq!(admitted.len(), 1, "one landing for one finished resolution");
        let linked: Option<i64> =
            sqlx::query_scalar("SELECT resolved_by FROM vcs_requests WHERE id = ?")
                .bind(scenario.request)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            linked,
            Some(admitted[0]),
            "the session still waiting on the escalation follows this link to the landing"
        );

        land_finished(&pool, &mut refused).await;
        assert_eq!(
            admitted_resolutions(&pool, &scenario).await,
            admitted,
            "a second pass over the same finished resolution admits nothing"
        );
    }

    /// Nobody typed this landing: the daemon filed it on the consent the original merge was queued
    /// with, so it says `daemon` — the column metric 2 reads to count the conflicts the daemon
    /// closed alone — and, like a person's `--land`, it needs no approval of its own.
    #[tokio::test]
    async fn a_finished_resolution_is_handed_over_as_daemon_origin() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-origin-",
            "completed",
            Progress::Committed,
        )
        .await;

        let mut refused = Default::default();
        land_finished(&pool, &mut refused).await;

        let admitted = admitted_resolutions(&pool, &scenario).await;
        assert_eq!(admitted.len(), 1, "one landing for one finished resolution");
        let (origin, status): (String, String) =
            sqlx::query_as("SELECT origin, status FROM vcs_requests WHERE id = ?")
                .bind(admitted[0])
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(origin, "daemon");
        assert_eq!(status, "queued", "the handover waits for no approval");
    }

    /// Each of these leaves something a person or the agent still owns, or nothing to land.
    #[tokio::test]
    async fn a_resolution_without_a_finished_merge_is_never_handed_over() {
        for (status, progress, why) in [
            (
                "failed",
                Progress::Committed,
                "a failed run's commit is not a finished resolution",
            ),
            (
                "cancelled",
                Progress::Committed,
                "a cancelled run was stopped, not finished",
            ),
            (
                "completed",
                Progress::MidMerge,
                "MERGE_HEAD is still there, so the merge is unfinished",
            ),
            (
                "completed",
                Progress::Untouched,
                "HEAD is still the base, so nothing was resolved",
            ),
        ] {
            let pool = test_pool().await;
            let scenario =
                resolution_scenario(&pool, "nucleos-resolver-nolanding-", status, progress).await;

            let mut refused = Default::default();
            land_finished(&pool, &mut refused).await;

            assert!(
                admitted_resolutions(&pool, &scenario).await.is_empty(),
                "{why}"
            );
            let linked: Option<i64> =
                sqlx::query_scalar("SELECT resolved_by FROM vcs_requests WHERE id = ?")
                    .bind(scenario.request)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(linked, None, "{why}");
        }
    }

    /// A conflict that a later merge of the same two branches already published is settled, and
    /// handing its resolution over would re-admit a stale one.
    #[tokio::test]
    async fn a_conflict_settled_by_a_later_merge_is_never_handed_over() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-settled-",
            "completed",
            Progress::Committed,
        )
        .await;
        let later = succeeded_merge_of(&pool, "feat/x", false).await;
        assert!(later > scenario.request, "the settling merge came later");

        let mut refused = Default::default();
        land_finished(&pool, &mut refused).await;

        assert!(
            admitted_resolutions(&pool, &scenario).await.is_empty(),
            "a conflict settled by a different merge is not re-admitted"
        );
        let linked: Option<i64> =
            sqlx::query_scalar("SELECT resolved_by FROM vcs_requests WHERE id = ?")
                .bind(scenario.request)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(linked, None);
    }

    /// The `resolved_by` link is best-effort, so the pass cannot lean on it alone: a branch the
    /// queue already holds a merge of is not submitted a second time.
    #[tokio::test]
    async fn a_branch_already_in_the_queue_is_not_submitted_again() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-queued-",
            "completed",
            Progress::Committed,
        )
        .await;
        // The row an earlier tick admitted, whose link back to the escalation was never written.
        escalated_merge_of(&pool, &scenario.branch, false).await;

        let mut refused = Default::default();
        land_finished(&pool, &mut refused).await;

        assert!(
            admitted_resolutions(&pool, &scenario).await.is_empty(),
            "nothing new is admitted for a branch the queue already holds"
        );
        let linked: Option<i64> =
            sqlx::query_scalar("SELECT resolved_by FROM vcs_requests WHERE id = ?")
                .bind(scenario.request)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(linked, None);
    }

    async fn gate(pool: &sqlx::SqlitePool, status: &str) {
        sqlx::query("UPDATE runs SET gate_status = ? WHERE id = 7")
            .bind(status)
            .execute(pool)
            .await
            .unwrap();
    }

    /// A gate that answers `results[n]` (`true` = green) to its n-th run, and the last one after
    /// that, plus how many times it ran.
    fn fake_gate(
        results: Vec<bool>,
    ) -> (GateRunner, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let runs = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = runs.clone();
        let runner: GateRunner = std::sync::Arc::new(move |_request| {
            let nth = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let green = results[nth.min(results.len() - 1)];
            Box::pin(async move {
                if green {
                    crate::gate::GateOutcome::Passed
                } else {
                    crate::gate::GateOutcome::Failed {
                        exit_code: 101,
                        output: "test flaky::one ... FAILED
"
                        .to_owned(),
                    }
                }
            })
        });
        (runner, runs)
    }

    /// One tick, then a chance for the spawned gate retry to finish before the next.
    async fn tick(pool: &sqlx::SqlitePool, refused: &mut Refusals, gate: &GateRunner) {
        land_finished_with(pool, refused, gate).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
    }

    async fn gate_announcements(pool: &sqlx::SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT summary FROM feed WHERE kind = ?")
            .bind(crate::execution::land::RESOLUTION_FAILED_KIND)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    /// Request 2931: a resolution committed with `<<<<<<<` still in seed.txt.
    async fn marked_resolution(pool: &sqlx::SqlitePool, prefix: &str) -> Scenario {
        let scenario = resolution_scenario(pool, prefix, "completed", Progress::Committed).await;
        let tree: String = sqlx::query_scalar("SELECT cwd FROM runs WHERE id = 7")
            .fetch_one(pool)
            .await
            .unwrap();
        let tree = std::path::Path::new(&tree);
        std::fs::write(
            tree.join("seed.txt"),
            "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> feat/x\n",
        )
        .unwrap();
        assert!(git_at(
            tree,
            &["commit", "-q", "-a", "--amend", "--no-edit"]
        ));
        scenario
    }

    /// A completed resolution whose tip still has conflict markers is failed before any gate runs,
    /// with the `file:line` list as its gate output, and never handed to the queue.
    #[tokio::test]
    async fn a_resolution_left_with_conflict_markers_fails_before_the_gate() {
        let pool = test_pool().await;
        let scenario = marked_resolution(&pool, "nucleos-resolver-premark-").await;
        gate(&pool, "passed").await;
        let (runner, runs) = fake_gate(vec![true]);

        let mut refused = Default::default();
        for _ in 0..2 {
            tick(&pool, &mut refused, &runner).await;
        }

        assert_eq!(
            runs.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no gate is spent on a tree with markers in it"
        );
        let (status, output): (Option<String>, Option<String>) =
            sqlx::query_as("SELECT gate_status, gate_output FROM runs WHERE id = 7")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status.as_deref(), Some("failed"));
        let output = output.unwrap_or_default();
        for line in ["seed.txt:1", "seed.txt:3", "seed.txt:5"] {
            assert!(output.contains(line), "{line} missing from: {output}");
        }
        assert!(admitted_resolutions(&pool, &scenario).await.is_empty());
    }

    /// The marker failure is freed under the cap like a red gate, and the next attempt's prompt
    /// opens with it rather than repeating the last attempt blind.
    #[tokio::test]
    async fn the_next_attempt_prompt_leads_with_the_previous_failure() {
        let pool = test_pool().await;
        let scenario = marked_resolution(&pool, "nucleos-resolver-premark-retry-").await;
        // The run's own gate already went red on rustfmt, as in request 2931.
        gate(&pool, "failed").await;
        sqlx::query("UPDATE runs SET gate_output = 'error: encountered diff marker' WHERE id = 7")
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(release_unfinished(&pool).await, 1);
        let next = next_conflict(&pool)
            .await
            .unwrap()
            .expect("the freed conflict");
        assert_eq!(next.id, scenario.request);

        let prompt = premark::lead_with_previous_failure(
            resolution_prompt("feat/x", "master", &prompt::Facts::default(), None),
            next.output_tail.as_deref(),
        );
        assert!(prompt.starts_with("Previous attempt failed."), "{prompt}");
        let (lead, _) = prompt.split_once("---").expect("the lead, then the task");
        assert!(lead.contains("seed.txt:1"), "{lead}");
    }

    /// `completed` says the agent stopped, not that the project's gate passed, and the queue's land
    /// builds nothing: a resolution whose gate failed twice (real red) is announced once, with the
    /// reason, and never handed over.
    #[tokio::test]
    async fn a_resolution_whose_gate_fails_twice_is_refused_with_the_reason() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-gate-",
            "completed",
            Progress::Committed,
        )
        .await;
        gate(&pool, "failed").await;
        sqlx::query("UPDATE runs SET gate_output = 'test first::red ... FAILED' WHERE id = 7")
            .execute(&pool)
            .await
            .unwrap();
        let (runner, runs) = fake_gate(vec![false]);

        let mut refused = Default::default();
        for _ in 0..3 {
            tick(&pool, &mut refused, &runner).await;
        }

        assert!(
            admitted_resolutions(&pool, &scenario).await.is_empty(),
            "a gate that fails twice keeps the resolution from the queue"
        );
        let linked: Option<i64> =
            sqlx::query_scalar("SELECT resolved_by FROM vcs_requests WHERE id = ?")
                .bind(scenario.request)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(linked, None);
        let summaries = gate_announcements(&pool).await;
        assert_eq!(summaries.len(), 1, "announced once, not every tick");
        assert!(
            summaries[0].contains("resolved and committed"),
            "{}",
            summaries[0]
        );
        assert!(summaries[0].contains("failed twice"), "{}", summaries[0]);
        assert!(summaries[0].contains("first::red"), "{}", summaries[0]);
        assert!(summaries[0].contains("flaky::one"), "{}", summaries[0]);
        assert_eq!(
            runs.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the gate is re-run once for a head, however many ticks look at it"
        );
    }

    /// A verify wake resumed the resolution run: the resume child (run 8) took the worktree over
    /// (`UPDATE worktrees SET owner_id`) and ended `interrupted`, while the request still points at
    /// run 7, which is the run that finished the resolution.
    async fn move_worktree_to_a_resume_child(pool: &sqlx::SqlitePool) {
        insert_run(pool, 8, "interrupted").await;
        let moved = sqlx::query(
            "UPDATE worktrees SET owner_id = 8 WHERE owner_kind = 'run' AND owner_id = 7",
        )
        .execute(pool)
        .await
        .unwrap()
        .rows_affected();
        assert_eq!(moved, 1, "the worktree changed hands");
    }

    /// The resume child owning the worktree must not hide a finished resolution from the hand-off.
    #[tokio::test]
    async fn land_finished_sees_a_resolution_whose_worktree_moved_to_a_resume_child() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-moved-",
            "completed",
            Progress::Committed,
        )
        .await;
        move_worktree_to_a_resume_child(&pool).await;

        let mut refused = Default::default();
        land_finished(&pool, &mut refused).await;

        let admitted = admitted_resolutions(&pool, &scenario).await;
        assert_eq!(admitted.len(), 1, "one landing for the finished resolution");
        let linked: Option<i64> =
            sqlx::query_scalar("SELECT resolved_by FROM vcs_requests WHERE id = ?")
                .bind(scenario.request)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(linked, Some(admitted[0]));
    }

    /// Same move, red gate: the refusal is announced instead of the request sitting `escalated`
    /// with nobody told.
    #[tokio::test]
    async fn land_finished_announces_a_failed_resolution_whose_worktree_moved_to_a_resume_child() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-moved-red-",
            "completed",
            Progress::Committed,
        )
        .await;
        gate(&pool, "failed").await;
        sqlx::query("UPDATE runs SET gate_output = 'test first::red ... FAILED' WHERE id = 7")
            .execute(&pool)
            .await
            .unwrap();
        move_worktree_to_a_resume_child(&pool).await;
        let (runner, _runs) = fake_gate(vec![false]);

        let mut refused = Default::default();
        for _ in 0..3 {
            tick(&pool, &mut refused, &runner).await;
        }

        assert!(admitted_resolutions(&pool, &scenario).await.is_empty());
        let summaries = gate_announcements(&pool).await;
        assert_eq!(summaries.len(), 1, "announced once: {summaries:?}");
        assert!(summaries[0].contains("failed twice"), "{}", summaries[0]);
    }

    /// A red that does not repeat (a flaky test, a file elsewhere) is not a verdict on the
    /// resolution: the retry goes green and the branch is handed to the queue like a passed one.
    #[tokio::test]
    async fn a_gate_that_passes_on_its_retry_hands_the_resolution_to_the_queue() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-gate-retry-",
            "completed",
            Progress::Committed,
        )
        .await;
        gate(&pool, "failed").await;
        let (runner, runs) = fake_gate(vec![true]);

        let mut refused = Default::default();
        tick(&pool, &mut refused, &runner).await;
        assert!(
            admitted_resolutions(&pool, &scenario).await.is_empty(),
            "the tick that starts the retry does not wait for it"
        );
        tick(&pool, &mut refused, &runner).await;
        tick(&pool, &mut refused, &runner).await;

        assert_eq!(admitted_resolutions(&pool, &scenario).await.len(), 1);
        assert!(gate_announcements(&pool).await.is_empty());
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A gate that is red with `own` on the resolution's tree (`run-7`) and with `parent` on every
    /// other checkout (the parents', which the resolver opens itself). Only the first look at
    /// `run-7` is red: when `head_green`, the later unexcused run at the landing head passes.
    fn inheriting_gate(own: &'static str, parent: &'static str, head_green: bool) -> GateRunner {
        let report = |steps: &str| crate::gate::GateOutcome::Failed {
            exit_code: 1,
            output: format!("gates FAILED:\n{steps}"),
        };
        let own_looks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        std::sync::Arc::new(move |request| {
            let outcome = if !request.worktree.ends_with("run-7") {
                report(parent)
            } else if head_green && own_looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0
            {
                crate::gate::GateOutcome::Passed
            } else {
                report(own)
            };
            Box::pin(async move { outcome })
        })
    }

    /// Ticks until the spawned gate work (which opens real checkouts) has had its say.
    async fn tick_until_decided(
        pool: &sqlx::SqlitePool,
        scenario: &Scenario,
        refused: &mut Refusals,
        gate: &GateRunner,
    ) {
        for _ in 0..200 {
            tick(pool, refused, gate).await;
            if !admitted_resolutions(pool, scenario).await.is_empty()
                || !gate_announcements(pool).await.is_empty()
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// A step red on a parent too (a lint in code the resolution never touched, a repo invariant
    /// over the sum of both parents) is not the resolution's fault: it goes to the queue.
    #[tokio::test]
    async fn a_resolution_red_only_on_steps_its_parents_fail_is_handed_to_the_queue() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-inherited-",
            "completed",
            Progress::Committed,
        )
        .await;
        gate(&pool, "failed").await;
        let runner = inheriting_gate(
            "  core: clippy\n      lint\n  shell: deps not installed\n",
            "  core: clippy\n      lint\n",
            true,
        );

        let mut refused = Default::default();
        tick_until_decided(&pool, &scenario, &mut refused, &runner).await;

        assert_eq!(admitted_resolutions(&pool, &scenario).await.len(), 1);
        assert!(gate_announcements(&pool).await.is_empty());
    }

    /// The excuse alone does not land: with the real gate still red at the head, the land is held
    /// and announced instead of handed to the queue.
    #[tokio::test]
    async fn an_excused_resolution_is_not_landed_while_the_gate_at_its_head_is_red() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-excused-red-",
            "completed",
            Progress::Committed,
        )
        .await;
        gate(&pool, "failed").await;
        let runner = inheriting_gate(
            "  core: clippy\n      lint\n",
            "  core: clippy\n      lint\n",
            false,
        );

        let mut refused = Default::default();
        tick_until_decided(&pool, &scenario, &mut refused, &runner).await;

        assert!(admitted_resolutions(&pool, &scenario).await.is_empty());
        assert_eq!(gate_announcements(&pool).await.len(), 1);
    }

    /// A step red on neither parent is the resolution's own: still refused.
    #[tokio::test]
    async fn a_resolution_with_a_new_red_step_is_refused_even_when_others_are_inherited() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-new-red-",
            "completed",
            Progress::Committed,
        )
        .await;
        gate(&pool, "failed").await;
        let runner = inheriting_gate(
            "  core: clippy\n      lint\n  core: test\n      boom\n",
            "  core: clippy\n      lint\n",
            false,
        );

        let mut refused = Default::default();
        tick_until_decided(&pool, &scenario, &mut refused, &runner).await;

        assert!(admitted_resolutions(&pool, &scenario).await.is_empty());
        assert_eq!(gate_announcements(&pool).await.len(), 1);
    }

    /// An `errored` gate is infrastructure (a pool timeout, an unreadable config), not a verdict on
    /// the resolution: the run is released for a fresh attempt instead of being refused for good.
    #[tokio::test]
    async fn an_errored_resolution_gate_is_retried_not_refused() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-errored-",
            "completed",
            Progress::Committed,
        )
        .await;
        gate(&pool, "errored").await;
        sqlx::query("UPDATE vcs_requests SET resolution_attempts = 1 WHERE id = ?")
            .bind(scenario.request)
            .execute(&pool)
            .await
            .unwrap();

        // The loop's own order: release, then land.
        assert_eq!(release_unfinished(&pool).await, 1);
        land_finished(&pool, &mut Default::default()).await;

        assert!(admitted_resolutions(&pool, &scenario).await.is_empty());
        assert!(resolution_failed_summaries(&pool).await.is_empty());
        let next = next_conflict(&pool)
            .await
            .unwrap()
            .expect("the released conflict is minted a fresh attempt");
        assert_eq!(next.id, scenario.request);
    }

    /// A gate that always `errored`, and how many times it ran.
    fn errored_gate() -> (GateRunner, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let runs = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = runs.clone();
        let runner: GateRunner = std::sync::Arc::new(move |_request| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async {
                crate::gate::GateOutcome::Errored {
                    reason: "scope verification did not finish in time".to_owned(),
                }
            })
        });
        (runner, runs)
    }

    /// Releasing a run whose gate errored gives its attempt back, so infrastructure never spends
    /// `MAX_RESOLUTION_ATTEMPTS`; the releases are themselves bounded by `MAX_ERRORED_RELEASES`.
    #[tokio::test]
    async fn an_errored_release_keeps_the_attempt_and_is_bounded() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-errored-keep-",
            "completed",
            Progress::Committed,
        )
        .await;
        gate(&pool, "errored").await;
        for round in 0..MAX_ERRORED_RELEASES {
            sqlx::query(
                "UPDATE vcs_requests SET resolution_run_id = 7, resolution_attempts = ? WHERE id = ?",
            )
            .bind(MAX_RESOLUTION_ATTEMPTS - 1)
            .bind(scenario.request)
            .execute(&pool)
            .await
            .unwrap();
            assert_eq!(release_unfinished(&pool).await, 1, "round {round}");
            assert_eq!(
                attempts_of(&pool, scenario.request).await,
                MAX_RESOLUTION_ATTEMPTS - 2,
                "round {round}: the attempt is given back"
            );
        }
        sqlx::query("UPDATE vcs_requests SET resolution_run_id = 7 WHERE id = ?")
            .bind(scenario.request)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            release_unfinished(&pool).await,
            0,
            "past MAX_ERRORED_RELEASES the run is left for land_finished"
        );
    }

    /// An errored gate on a run that is not released (its errored releases are spent) is measured
    /// again, not refused unmeasured: green on the re-run hands the resolution to the queue.
    #[tokio::test]
    async fn an_errored_gate_is_rerun_and_lands_when_green() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-errored-rerun-",
            "completed",
            Progress::Committed,
        )
        .await;
        gate(&pool, "errored").await;
        let (runner, runs) = fake_gate(vec![true]);

        let mut refused = Default::default();
        for _ in 0..3 {
            tick(&pool, &mut refused, &runner).await;
        }

        assert_eq!(admitted_resolutions(&pool, &scenario).await.len(), 1);
        assert!(resolution_failed_summaries(&pool).await.is_empty());
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// The re-run is bounded: a gate that errors again is refused and announced once, and not
    /// re-run on later ticks.
    #[tokio::test]
    async fn an_errored_gate_that_errors_again_reports_failure() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-errored-cap-",
            "completed",
            Progress::Committed,
        )
        .await;
        gate(&pool, "errored").await;
        let (runner, runs) = errored_gate();

        let mut refused = Default::default();
        for _ in 0..5 {
            tick(&pool, &mut refused, &runner).await;
        }

        assert!(admitted_resolutions(&pool, &scenario).await.is_empty());
        let summaries = resolution_failed_summaries(&pool).await;
        assert_eq!(summaries.len(), 1, "{summaries:?}");
        assert!(summaries[0].contains("errored"), "{}", summaries[0]);
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Marks run 7's gate as errored on infrastructure, the way the scope gate words it.
    async fn infra_errored_gate(pool: &sqlx::SqlitePool) {
        sqlx::query("UPDATE runs SET gate_status = 'errored', gate_output = ? WHERE id = 7")
            .bind("scope verification did not finish in time (3 of 9 units still queued)")
            .execute(pool)
            .await
            .unwrap();
    }

    /// Lets every gate-only retry backoff lapse, so the next tick may re-run the gate.
    async fn lapse_infra_backoff(pool: &sqlx::SqlitePool) {
        sqlx::query(
            "UPDATE backoff_state SET next_allowed_at = '2000-01-01T00:00:00+00:00' \
             WHERE key LIKE 'gate-infra/%'",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    /// An infrastructure error on a resolution run never releases it: no new agent, no attempt
    /// spent, and no errored release noted.
    #[tokio::test]
    async fn an_infra_errored_run_is_not_released() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-infra-keep-",
            "completed",
            Progress::Committed,
        )
        .await;
        infra_errored_gate(&pool).await;
        sqlx::query(
            "UPDATE vcs_requests SET resolution_run_id = 7, resolution_attempts = ? WHERE id = ?",
        )
        .bind(MAX_RESOLUTION_ATTEMPTS - 1)
        .bind(scenario.request)
        .execute(&pool)
        .await
        .unwrap();

        assert_eq!(release_unfinished(&pool).await, 0);
        assert_eq!(
            attempts_of(&pool, scenario.request).await,
            MAX_RESOLUTION_ATTEMPTS - 1
        );
        assert_eq!(
            gate_retry::errored_releases(&pool, scenario.request).await,
            0
        );
    }

    /// Only the gate is re-run, and a green re-run hands the resolution to the queue.
    #[tokio::test]
    async fn an_infra_errored_gate_is_rerun_alone_and_lands_when_green() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-infra-green-",
            "completed",
            Progress::Committed,
        )
        .await;
        infra_errored_gate(&pool).await;
        let spent = attempts_of(&pool, scenario.request).await;
        let (runner, runs) = fake_gate(vec![true]);

        let mut refused = Default::default();
        for _ in 0..3 {
            tick(&pool, &mut refused, &runner).await;
        }

        assert_eq!(admitted_resolutions(&pool, &scenario).await.len(), 1);
        assert!(resolution_failed_summaries(&pool).await.is_empty());
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(attempts_of(&pool, scenario.request).await, spent);
    }

    /// Gate-only retries are bounded: past `MAX_GATE_INFRA_RETRIES` the request is escalated once,
    /// with the infrastructure reason, and the gate is not run again.
    #[tokio::test]
    async fn infra_gate_retries_are_bounded_and_escalate_with_the_reason() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-infra-cap-",
            "completed",
            Progress::Committed,
        )
        .await;
        infra_errored_gate(&pool).await;
        let spent = attempts_of(&pool, scenario.request).await;
        let (runner, runs) = errored_gate();

        let mut refused = Default::default();
        for _ in 0..(gate_infra::MAX_GATE_INFRA_RETRIES * 3 + 4) {
            lapse_infra_backoff(&pool).await;
            tick(&pool, &mut refused, &runner).await;
        }

        assert!(admitted_resolutions(&pool, &scenario).await.is_empty());
        assert_eq!(
            runs.load(std::sync::atomic::Ordering::SeqCst),
            gate_infra::MAX_GATE_INFRA_RETRIES as usize
        );
        let summaries = resolution_failed_summaries(&pool).await;
        assert_eq!(summaries.len(), 1, "{summaries:?}");
        assert!(summaries[0].contains("infrastructure"), "{}", summaries[0]);
        assert!(
            summaries[0].contains("did not finish in time"),
            "{}",
            summaries[0]
        );
        assert_eq!(attempts_of(&pool, scenario.request).await, spent);
    }

    /// A resolution run that ended without a merge the queue could land is announced, once, however
    /// many ticks look at it afterwards, so the escalation does not sit `resolving` with nobody told.
    #[tokio::test]
    async fn a_resolution_that_ended_without_a_landable_merge_is_announced_once() {
        for (status, progress) in [
            ("completed", Progress::MidMerge),
            ("completed", Progress::Untouched),
            ("failed", Progress::MidMerge),
            ("failed", Progress::Untouched),
        ] {
            let pool = test_pool().await;
            let scenario =
                resolution_scenario(&pool, "nucleos-resolver-unlandable-", status, progress).await;

            let mut refused = Default::default();
            land_finished(&pool, &mut refused).await;
            land_finished(&pool, &mut refused).await;

            assert!(
                admitted_resolutions(&pool, &scenario).await.is_empty(),
                "a {status} resolution without a finished merge is never handed over"
            );
            let summaries: Vec<String> =
                sqlx::query_scalar("SELECT summary FROM feed WHERE kind = ?")
                    .bind(crate::execution::land::RESOLUTION_FAILED_KIND)
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            assert_eq!(
                summaries.len(),
                1,
                "a {status} resolution that ended without a landable merge is announced exactly \
                 once: {summaries:?}"
            );
        }
    }

    async fn resolution_failed_summaries(pool: &sqlx::SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT summary FROM feed WHERE kind = ?")
            .bind(crate::execution::land::RESOLUTION_FAILED_KIND)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    /// Only mail waits for the calendar: a failed resolution is on the feed during a meeting, and
    /// nothing is parked for later.
    #[tokio::test]
    async fn an_announcement_is_not_held_back_by_a_busy_calendar() {
        let pool = test_pool().await;
        let started = (chrono::Utc::now() - chrono::Duration::minutes(30))
            .with_timezone(&chrono_tz::Europe::Lisbon)
            .naive_local();
        crate::integrations::calendar::insert_event(
            &pool,
            "in a meeting",
            started,
            120,
            chrono_tz::Europe::Lisbon,
            "human",
            None,
            None,
        )
        .await
        .expect("the event to insert");
        assert!(crate::integrations::calendar::busy_at(&pool, chrono::Utc::now()).await);

        announce_once(&pool, "the resolution is stuck").await;

        assert_eq!(
            resolution_failed_summaries(&pool).await,
            vec!["the resolution is stuck".to_owned()]
        );
        let held: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pending_notifications")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(held, 0);
    }

    /// The in-memory set is empty after every restart; the feed and the backoff store are not. A
    /// request announced before the restart is not announced again by the first pass after it.
    #[tokio::test]
    async fn a_resolution_announced_before_a_restart_is_not_announced_again() {
        let pool = test_pool().await;
        let _scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-restart-",
            "completed",
            Progress::MidMerge,
        )
        .await;

        let mut before_restart = Default::default();
        land_finished(&pool, &mut before_restart).await;
        let mut after_restart = Default::default();
        land_finished(&pool, &mut after_restart).await;

        let summaries = resolution_failed_summaries(&pool).await;
        assert_eq!(summaries.len(), 1, "{summaries:?}");
    }

    /// The same, for a resolution whose gate did not pass (announced per head).
    #[tokio::test]
    async fn a_gate_refusal_announced_before_a_restart_is_not_announced_again() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-restart-gate-",
            "completed",
            Progress::Committed,
        )
        .await;
        gate(&pool, "failed").await;
        let (always_red, runs) = fake_gate(vec![false]);

        let mut before_restart = Refusals::default();
        tick_until_decided(&pool, &scenario, &mut before_restart, &always_red).await;
        let runs_before = runs.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(runs_before, 1, "the one retry ran");
        let mut after_restart = Refusals::default();
        tick(&pool, &mut after_restart, &always_red).await;
        tick(&pool, &mut after_restart, &always_red).await;

        let summaries = resolution_failed_summaries(&pool).await;
        assert_eq!(summaries.len(), 1, "{summaries:?}");
        assert_eq!(
            runs.load(std::sync::atomic::Ordering::SeqCst),
            runs_before,
            "the refusal is durable: the restarted resolver does not run the gate again"
        );
    }

    #[tokio::test]
    async fn an_announcement_reads_with_single_spaces() {
        let pool = test_pool().await;
        let _scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-spaces-",
            "completed",
            Progress::MidMerge,
        )
        .await;

        land_finished(&pool, &mut Default::default()).await;

        let summaries = resolution_failed_summaries(&pool).await;
        assert_eq!(summaries.len(), 1, "{summaries:?}");
        assert!(!summaries[0].contains("  "), "{}", summaries[0]);
    }

    /// Nobody has anything to do for an escalation whose source branch no longer exists. The scenario's
    /// source, `feat/x`, is not checked out anywhere (the worktree is on the run branch), so it is
    /// deleted outright.
    #[tokio::test]
    async fn a_resolution_whose_source_is_gone_is_not_announced() {
        let pool = test_pool().await;
        let _scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-moot-",
            "completed",
            Progress::MidMerge,
        )
        .await;
        let root: String = sqlx::query_scalar("SELECT project_root FROM autopilot_state")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(git_at(
            std::path::Path::new(&root),
            &["branch", "-D", "feat/x"]
        ));

        land_finished(&pool, &mut Default::default()).await;

        let summaries = resolution_failed_summaries(&pool).await;
        assert!(summaries.is_empty(), "{summaries:?}");
    }

    #[tokio::test]
    async fn a_resolution_whose_gate_passed_is_handed_over() {
        let pool = test_pool().await;
        let scenario = resolution_scenario(
            &pool,
            "nucleos-resolver-gate-",
            "completed",
            Progress::Committed,
        )
        .await;
        gate(&pool, "passed").await;

        let mut refused = Default::default();
        land_finished(&pool, &mut refused).await;

        let admitted = admitted_resolutions(&pool, &scenario).await;
        assert_eq!(admitted.len(), 1, "a passed gate is handed over");
        let linked: Option<i64> =
            sqlx::query_scalar("SELECT resolved_by FROM vcs_requests WHERE id = ?")
                .bind(scenario.request)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(linked, Some(admitted[0]));
    }

    /// **The escalation's own target is admitted, whatever the landing-target table says.** A conflict
    /// on a merge between two feature branches must not end in "needs a person" because
    /// `project_land_targets` holds only `master`. That table guards where a `--land` may publish;
    /// this target was chosen and admitted when the original merge was queued.
    ///
    /// What the exemption must not become: a resolution branch naming any OTHER unlisted branch is
    /// still refused, because the escalation chose one target and only that one.
    #[tokio::test]
    async fn a_resolution_lands_on_its_escalations_target_even_when_that_is_not_a_landing_target() {
        let pool = test_pool().await;
        let scenario = resolution_scenario_into(
            &pool,
            "nucleos-resolver-feature-target-",
            "completed",
            Progress::Committed,
            "feat/wave",
        )
        .await;
        gate(&pool, "passed").await;

        let repo = crate::execution::vcs::resolve_repo(&pool, "proj")
            .await
            .unwrap();
        let root = std::path::PathBuf::from(repo.root());
        let elsewhere = crate::execution::land::submit(
            &pool,
            &repo,
            &root,
            &scenario.branch,
            Some("feat/x"),
            std::time::Instant::now() + crate::execution::git_exec::OPERATION_TIMEOUT,
            crate::execution::vcs::Origin::Shell,
        )
        .await;
        assert!(
            matches!(
                elsewhere,
                Err(crate::execution::land::LandRefusal::Refused(_))
            ),
            "a resolution may name its escalation's target and no other unlisted branch"
        );

        let mut refused = Default::default();
        land_finished(&pool, &mut refused).await;

        let admitted = admitted_resolutions(&pool, &scenario).await;
        assert_eq!(admitted.len(), 1, "the finished resolution is handed over");
        let args: String = sqlx::query_scalar("SELECT args FROM vcs_requests WHERE id = ?")
            .bind(admitted[0])
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            matches!(
                crate::execution::vcs::Op::from_stored("merge", &args),
                Ok(crate::execution::vcs::Op::Merge { target, .. }) if target.as_str() == "feat/wave"
            ),
            "it lands on the branch the escalated merge named: {args}"
        );
        let linked: Option<i64> =
            sqlx::query_scalar("SELECT resolved_by FROM vcs_requests WHERE id = ?")
                .bind(scenario.request)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(linked, Some(admitted[0]));
    }

    /// A resolution that paused for approval resumes under a new run id: the escalation's
    /// `resolution_run_id` and the worktree row both move to the successor while the branch keeps
    /// naming the original run. Both lookups have to follow the run that owns the tree, or the
    /// landing is published unverified and unlinked.
    #[tokio::test]
    async fn a_resumed_resolution_is_still_recognised_and_linked() {
        let pool = test_pool().await;
        let request = escalated_merge(&pool, false).await;
        resolving(&pool, request, 9).await;
        crate::execution::worktree::record(
            &pool,
            crate::execution::worktree::Owner::Run(9),
            "proj",
            "C:/repo",
            "C:/wt/run-7",
            "nucleos/run-7",
            None,
        )
        .await
        .unwrap();

        assert!(
            landing_is_a_resolution(&pool, "proj", "nucleos/run-7").await,
            "the branch names run 7 but the escalation now records 9, which owns the tree"
        );
        assert_eq!(
            escalated_request_id(&pool, "proj", "nucleos/run-7").await,
            Some(request),
            "the link has to be written for the successor's landing too"
        );
        assert!(
            !landing_is_a_resolution(&pool, "other", "nucleos/run-7").await,
            "still scoped to the project"
        );
        assert!(
            !landing_is_a_resolution(&pool, "proj", "nucleos/run-8").await,
            "a branch whose tree belongs to nobody the escalation names is not a resolution"
        );
        assert_eq!(
            escalated_request_id(&pool, "proj", "nucleos/run-8").await,
            None
        );
    }

    /// **A resolution that cannot be accounted for is still accounted for**, and the column is what
    /// stops the pass from asking again every minute for ever: a repository that has moved away does
    /// not come back by being polled. "Could not be worked out" is a different answer from "nothing
    /// was lost".
    #[tokio::test]
    async fn a_resolution_whose_repository_is_gone_records_that_rather_than_asking_for_ever() {
        let pool = test_pool().await;
        let request = escalated_merge(&pool, true).await;
        sqlx::query(
            "UPDATE vcs_requests
                SET status = 'succeeded', result_sha = 'deadbeef', project_root = 'C:/gone'
              WHERE id = ?",
        )
        .bind(request)
        .execute(&pool)
        .await
        .unwrap();

        record_discards(&pool).await;

        let recorded: Option<String> =
            sqlx::query_scalar("SELECT discarded FROM vcs_requests WHERE id = ?")
                .bind(request)
                .fetch_one(&pool)
                .await
                .unwrap();
        let recorded = recorded.expect("a row that could not be worked out still gets an answer");
        assert!(
            recorded.starts_with("could not be worked out"),
            "and the answer says which of the three states this is: {recorded}"
        );
        assert!(
            !recorded.starts_with("nothing"),
            "a repository nobody could read must never report a clean resolution"
        );

        // The pass moves on rather than finding the same row again.
        record_discards(&pool).await;
        let unchanged: Option<String> =
            sqlx::query_scalar("SELECT discarded FROM vcs_requests WHERE id = ?")
                .bind(request)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(unchanged.as_deref(), Some(recorded.as_str()));
    }

    /// Retention clears `output_tail` on old rows, and a conflict that outlived its text is still
    /// worth resolving — the conflict is in the branches, not in what git said about it.
    #[test]
    fn a_conflict_whose_output_has_aged_out_still_gets_a_prompt() {
        let prompt = resolution_prompt("feat/x", "master", &prompt::Facts::default(), None);
        assert!(prompt.contains("ALREADY STAGED"));
        assert!(!prompt.contains("Git's own account"));
    }

    // ---- settle_moot: the pass that stops counting what no longer wants a person ----

    /// A real repository on `master`, and the directory that keeps it alive.
    fn moot_repo(prefix: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let container = crate::execution::git_exec::testkit::space_free_tempdir(prefix);
        let repo = container.path().join("repo");
        crate::execution::git_exec::testkit::initialize_repo(&repo);
        assert!(git_at(&repo, &["branch", "-M", "master"]));
        (container, repo)
    }

    fn commit_file(repo: &std::path::Path, content: &str, message: &str) {
        std::fs::write(repo.join("seed.txt"), content).unwrap();
        assert!(git_at(repo, &["commit", "-qam", message]));
    }

    /// Points a request at a repository on disk, which is where the git arm reads from.
    async fn rooted_at(pool: &sqlx::SqlitePool, id: i64, root: &std::path::Path) {
        sqlx::query("UPDATE vcs_requests SET project_root = ? WHERE id = ?")
            .bind(root.to_string_lossy().into_owned())
            .bind(id)
            .execute(pool)
            .await
            .expect("point the request at the repository");
    }

    /// An escalated rebase, admitted through the real INSERT like `escalated_merge_of`.
    async fn escalated_rebase_of(pool: &sqlx::SqlitePool, branch: &str, onto: &str) -> i64 {
        let repo = crate::execution::vcs::ResolvedRepo::synthetic("proj", "C:/repo", "proj");
        let op = crate::execution::vcs::Op::Rebase {
            branch: branch.into(),
            onto: onto.into(),
            worktree: None,
        };
        let id =
            crate::execution::vcs::submit(pool, &repo, &op, crate::execution::vcs::Origin::Shell)
                .await
                .expect("admit the rebase");
        sqlx::query("UPDATE vcs_requests SET status = 'escalated' WHERE id = ?")
            .bind(id)
            .execute(pool)
            .await
            .expect("escalate it");
        id
    }

    async fn settlement_of(pool: &sqlx::SqlitePool, id: i64) -> (Option<String>, Option<String>) {
        sqlx::query_as("SELECT settled_at, settled_reason FROM vcs_requests WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("read the settlement")
    }

    async fn status_of(pool: &sqlx::SqlitePool, id: i64) -> String {
        sqlx::query_scalar("SELECT status FROM vcs_requests WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_merge_already_in_its_target_is_settled_as_merged() {
        let (_container, repo) = moot_repo("nucleos-settle-merged-");
        // `feat/x` stays where master was, then master moves on: the source is an ancestor.
        assert!(git_at(&repo, &["branch", "feat/x"]));
        commit_file(&repo, "ahead\n", "master moves on");
        // And a rebase target already underneath its branch.
        assert!(git_at(&repo, &["checkout", "-q", "-b", "feat/r"]));
        commit_file(&repo, "rebased\n", "on top of master");
        assert!(git_at(&repo, &["checkout", "-q", "master"]));

        let pool = test_pool().await;
        let merge = escalated_merge_of(&pool, "feat/x", false).await;
        let rebase = escalated_rebase_of(&pool, "feat/r", "master").await;
        rooted_at(&pool, merge, &repo).await;
        rooted_at(&pool, rebase, &repo).await;

        // A git error or timeout leaves a row alone by design and the next sweep retries it, so a
        // loaded machine may need more than one pass; the bound is only a hang guard.
        let hang_guard = std::time::Instant::now() + std::time::Duration::from_secs(120);
        loop {
            settle_moot(&pool).await;
            let merge_done = settlement_of(&pool, merge).await.0.is_some();
            let rebase_done = settlement_of(&pool, rebase).await.0.is_some();
            if (merge_done && rebase_done) || std::time::Instant::now() >= hang_guard {
                break;
            }
        }

        for id in [merge, rebase] {
            let (at, reason) = settlement_of(&pool, id).await;
            assert!(at.is_some(), "request {id} no longer wants a person");
            assert_eq!(reason.as_deref(), Some("merged"));
            assert_eq!(
                status_of(&pool, id).await,
                "escalated",
                "settling is a note on the row, never a status change"
            );
        }
    }

    #[tokio::test]
    async fn a_merge_whose_source_is_gone_is_settled_as_source_gone() {
        let (_container, repo) = moot_repo("nucleos-settle-gone-");
        let pool = test_pool().await;
        let merge = escalated_merge_of(&pool, "feat/deleted", false).await;
        let rebase = escalated_rebase_of(&pool, "feat/also-deleted", "master").await;
        rooted_at(&pool, merge, &repo).await;
        rooted_at(&pool, rebase, &repo).await;

        settle_moot(&pool).await;

        for id in [merge, rebase] {
            assert_eq!(
                settlement_of(&pool, id).await.1.as_deref(),
                Some("source-gone"),
                "request {id} names a branch that is no longer `refs/heads/<b>`"
            );
        }
    }

    /// A merge into a target that never existed. Unsettled, the resolver would mint a run every tick
    /// that failed at `git worktree add` before its attempt was claimed, so the cap of three never
    /// applied.
    #[tokio::test]
    async fn a_merge_whose_target_is_gone_is_settled_as_target_gone() {
        let (_container, repo) = moot_repo("nucleos-settle-target-gone-");
        let pool = test_pool().await;
        let merge = escalated_merge_into(&pool, "master", "aut/integ", false).await;
        let rebase = escalated_rebase_of(&pool, "master", "feat/deleted-base").await;
        rooted_at(&pool, merge, &repo).await;
        rooted_at(&pool, rebase, &repo).await;

        settle_moot(&pool).await;

        for id in [merge, rebase] {
            assert_eq!(
                settlement_of(&pool, id).await.1.as_deref(),
                Some("target-gone"),
                "request {id} targets a branch that is no longer `refs/heads/<b>`"
            );
        }
    }

    #[tokio::test]
    async fn a_live_conflict_or_unreadable_repo_stays_unsettled() {
        let (_container, repo) = moot_repo("nucleos-settle-live-");
        // The same conflicting pair `resolution_scenario` builds: the branches are still apart.
        assert!(git_at(&repo, &["checkout", "-q", "-b", "feat/x"]));
        commit_file(&repo, "theirs\n", "theirs");
        assert!(git_at(&repo, &["checkout", "-q", "master"]));
        commit_file(&repo, "ours\n", "ours");

        let pool = test_pool().await;
        let live = escalated_merge_of(&pool, "feat/x", false).await;
        rooted_at(&pool, live, &repo).await;

        // A root git cannot read at all: failing toward showing the row is the whole point.
        let missing = repo.parent().unwrap().join("no-such-repository");
        let unreadable = escalated_merge_of(&pool, "feat/y", false).await;
        rooted_at(&pool, unreadable, &missing).await;

        settle_moot(&pool).await;

        for id in [live, unreadable] {
            assert_eq!(
                settlement_of(&pool, id).await,
                (None, None),
                "request {id} still wants a person"
            );
        }
    }

    #[tokio::test]
    async fn a_conflict_the_settle_pass_settled_is_never_launched() {
        let (_container, repo) = moot_repo("nucleos-settle-launch-");
        // Already merged into master, so the git arm settles it, and an agent started on it would
        // spend a run resolving work that is already in.
        assert!(git_at(&repo, &["branch", "feat/x"]));
        commit_file(&repo, "ahead\n", "master moves on");

        let pool = test_pool().await;
        let escalated = escalated_merge_of(&pool, "feat/x", false).await;
        rooted_at(&pool, escalated, &repo).await;

        let before = next_conflict(&pool).await.unwrap().map(|c| c.id);
        assert_eq!(
            before,
            Some(escalated),
            "unsettled, it is launched as before"
        );

        settle_moot(&pool).await;
        assert!(
            settlement_of(&pool, escalated).await.0.is_some(),
            "the pass really did settle it, or this test proves nothing"
        );

        let after = next_conflict(&pool).await.unwrap().map(|c| c.id);
        assert_eq!(after, None, "a settled conflict starts no agent");
    }

    #[tokio::test]
    async fn a_conflict_a_person_put_away_is_never_launched() {
        let pool = test_pool().await;
        let dismissed = escalated_merge_of(&pool, "feat/put-away", false).await;
        let open = escalated_merge_of(&pool, "feat/still-open", false).await;

        crate::execution::vcs::dismiss(&pool, dismissed)
            .await
            .unwrap();

        // "Nobody needs to act" is a person's answer; the loop must not act on it either. The row
        // beside it, never put away, is still the one launched.
        let next = next_conflict(&pool).await.unwrap().map(|c| c.id);
        assert_eq!(next, Some(open));
    }

    async fn attempts_of(pool: &sqlx::SqlitePool, id: i64) -> i64 {
        sqlx::query_scalar("SELECT resolution_attempts FROM vcs_requests WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("read the attempts")
    }

    async fn resolution_run_of(pool: &sqlx::SqlitePool, id: i64) -> Option<i64> {
        sqlx::query_scalar::<_, Option<i64>>(
            "SELECT resolution_run_id FROM vcs_requests WHERE id = ?",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read the resolution run")
    }

    /// A real `AppState` for `launch_once`, with worktrees provisioned under a root of the test's
    /// own. Field order matters on drop: the env override and the lock go last.
    struct LaunchFixture {
        state: AppState,
        _worktrees: tempfile::TempDir,
        _env: crate::execution::runs::tests::WorktreeRootEnv,
        _git_env: ScrubbedGitEnv,
        _env_lock: std::sync::MutexGuard<'static, ()>,
    }

    /// Variables that make git ignore `-C` and act on an outer repository. A git hook or a
    /// worktree-scoped gate exports them; inherited here, `aut/integ` would look absent in the
    /// fixture repo, `settle_missing_target` would settle the request and no attempt would be spent.
    const REPO_LOCATING_GIT_ENV: &[&str] = &[
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_PREFIX",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
    ];

    /// Removes `REPO_LOCATING_GIT_ENV` for the test and restores the previous values on drop. Only
    /// built while the env lock is held.
    struct ScrubbedGitEnv(Vec<(&'static str, std::ffi::OsString)>);

    impl ScrubbedGitEnv {
        fn new() -> Self {
            let saved = REPO_LOCATING_GIT_ENV
                .iter()
                .filter_map(|name| std::env::var_os(name).map(|value| (*name, value)))
                .collect();
            for name in REPO_LOCATING_GIT_ENV {
                // SAFETY: callers hold `test_env_lock`, which serialises every env mutation.
                unsafe { std::env::remove_var(name) };
            }
            Self(saved)
        }
    }

    impl Drop for ScrubbedGitEnv {
        fn drop(&mut self) {
            for (name, value) in self.0.drain(..) {
                // SAFETY: still under `test_env_lock` (the guard drops before it).
                unsafe { std::env::set_var(name, value) };
            }
        }
    }

    /// The env lock first, then the rules gate (taken inside `test_state_with_runner`): the order
    /// `worktree::test_env_lock` insists on.
    // The guard is held across the awaits on purpose: it is returned in the fixture so the env
    // stays locked for the whole test, and these tests run on a current-thread runtime.
    #[allow(clippy::await_holding_lock)]
    async fn launch_fixture(prefix: &str) -> LaunchFixture {
        let env_lock = crate::execution::worktree::test_env_lock();
        let git_env = ScrubbedGitEnv::new();
        let worktrees = crate::execution::git_exec::testkit::space_free_tempdir(prefix);
        let env = crate::execution::runs::tests::WorktreeRootEnv::set(worktrees.path());
        let (state, _runner) = crate::execution::runs::testkit::test_state_with_runner(
            None,
            crate::state::DEFAULT_RUN_TIMEOUT,
        )
        .await;
        LaunchFixture {
            state,
            _worktrees: worktrees,
            _env: env,
            _git_env: git_env,
            _env_lock: env_lock,
        }
    }

    /// A restart forgets the in-memory sighting, but the stored brake pause is still there, so the
    /// hold survives it. Runs against the stored pause directly, with the static cleared.
    #[tokio::test]
    async fn the_account_limit_hold_survives_a_restart_through_the_stored_pause() {
        let (state, _runner) = crate::execution::runs::testkit::test_state_with_runner(
            None,
            crate::state::DEFAULT_RUN_TIMEOUT,
        )
        .await;
        note_account_limit(false);
        let now = chrono::Utc::now();
        assert_eq!(stored_pause(&state.pool, now).await, None, "no pause yet");

        let until = now + chrono::Duration::hours(1);
        crate::execution::runs::limit_brake::record_pause(&state.pool, until)
            .await
            .unwrap();

        let reason = stored_pause(&state.pool, now).await;
        assert!(
            reason
                .as_deref()
                .is_some_and(|r| r.contains("account limit")),
            "the stored pause reads as an account-limit hold: {reason:?}"
        );
        assert_eq!(
            stored_pause(&state.pool, until + chrono::Duration::seconds(1)).await,
            None,
            "a pause that has ended holds nothing"
        );
    }

    /// `create_resolution_run` refuses before its claim when the worktree cannot be made, and the
    /// target branch is NOT the cause: a target that is positively absent settles the request
    /// instead of counting (`settle_missing_target`). So the failure here is transient by
    /// construction — `aut/integ` exists, but the worktree root sits beneath a regular file, so
    /// `create_dir_all` fails on every platform. `settle_moot` is deliberately not run: this is
    /// about the launcher, which must count a failed hand-off as spent so that
    /// `MAX_RESOLUTION_ATTEMPTS` bounds it, rather than retrying the same row every tick for ever.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_launch_that_fails_before_the_claim_still_spends_an_attempt() {
        let fixture = launch_fixture("nucleos-resolver-spend-wt-").await;
        let pool = &fixture.state.pool;
        let (_container, repo) = moot_repo("nucleos-resolver-spend-");
        assert!(git_at(&repo, &["branch", "feat/x"]));
        assert!(git_at(&repo, &["branch", "aut/integ"]));
        let unlaunchable = escalated_merge_into(pool, "feat/x", "aut/integ", false).await;
        rooted_at(pool, unlaunchable, &repo).await;

        // A file where the worktree root's parent should be. Declared after the fixture so it drops
        // first and restores the fixture's own root.
        let blocker = fixture._worktrees.path().join("not-a-directory");
        std::fs::write(&blocker, "x").expect("write the blocker file");
        let _blocked_root =
            crate::execution::runs::tests::WorktreeRootEnv::set(&blocker.join("root"));

        let started = launch_once(&fixture.state).await;
        assert_eq!(
            started, None,
            "a merge whose worktree cannot be made starts no agent"
        );
        assert_eq!(
            attempts_of(pool, unlaunchable).await,
            1,
            "a hand-off that failed is an attempt spent, not an attempt kept"
        );

        for _ in 1..MAX_RESOLUTION_ATTEMPTS {
            let _ = launch_once(&fixture.state).await;
        }
        assert_eq!(
            attempts_of(pool, unlaunchable).await,
            MAX_RESOLUTION_ATTEMPTS
        );
        assert_eq!(
            next_conflict(pool).await.unwrap().map(|c| c.id),
            None,
            "a conflict whose attempts are spent is no longer a candidate"
        );
    }

    /// The head-of-line block itself: `next_conflict` takes the oldest row, so an oldest row that
    /// can never be launched must stop being the oldest candidate, or every escalation behind it
    /// waits for ever.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn one_unlaunchable_conflict_does_not_starve_the_ones_behind_it() {
        let fixture = launch_fixture("nucleos-resolver-starve-wt-").await;
        let pool = &fixture.state.pool;
        let (_container, repo) = moot_repo("nucleos-resolver-starve-");
        // The younger row is a real conflict: `feat/y` and `master` change the same line.
        assert!(git_at(&repo, &["branch", "feat/x"]));
        assert!(git_at(&repo, &["checkout", "-q", "-b", "feat/y"]));
        commit_file(&repo, "theirs\n", "theirs");
        assert!(git_at(&repo, &["checkout", "-q", "master"]));
        commit_file(&repo, "ours\n", "ours");

        let older = escalated_merge_into(pool, "feat/x", "aut/integ", false).await;
        let younger = escalated_merge_into(pool, "feat/y", "master", false).await;
        rooted_at(pool, older, &repo).await;
        rooted_at(pool, younger, &repo).await;
        assert!(
            older < younger,
            "the unlaunchable row has to be first in line"
        );

        // The missing target settles the older row on the first tick (`settle_missing_target`), so
        // it stops being the oldest candidate at once; the loop bound is kept generous anyway.
        for _ in 0..=MAX_RESOLUTION_ATTEMPTS {
            let _ = launch_once(&fixture.state).await;
            if resolution_run_of(pool, younger).await.is_some() {
                break;
            }
        }

        assert!(
            resolution_run_of(pool, younger).await.is_some(),
            "the conflict behind an unlaunchable one is handed to an agent"
        );
        assert_eq!(attempts_of(pool, younger).await, 1);
    }

    /// The conflict was gone by the time the resolver staged it (other work landed in between): the
    /// merge comes out clean. That is not a failed resolution, so the row is settled as
    /// `conflict-gone` with its attempt given back, and the caller waiting on the merge runs it again.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_clean_stage_settles_the_row_without_spending_an_attempt() {
        let fixture = launch_fixture("nucleos-resolver-clean-wt-").await;
        let pool = &fixture.state.pool;
        let (_container, repo) = moot_repo("nucleos-resolver-clean-");
        // `feat/x` adds a file of its own and master changes another line: no overlap.
        assert!(git_at(&repo, &["checkout", "-q", "-b", "feat/x"]));
        std::fs::write(repo.join("other.txt"), "theirs\n").unwrap();
        assert!(git_at(&repo, &["add", "other.txt"]));
        assert!(git_at(&repo, &["commit", "-qm", "theirs"]));
        assert!(git_at(&repo, &["checkout", "-q", "master"]));
        commit_file(&repo, "ours\n", "ours");

        let gone = escalated_merge_into(pool, "feat/x", "master", false).await;
        rooted_at(pool, gone, &repo).await;

        let started = launch_once(&fixture.state).await;

        assert_eq!(started, None, "a clean merge starts no agent");
        assert_eq!(
            attempts_of(pool, gone).await,
            0,
            "nothing was tried, so no attempt is spent"
        );
        let (settled_at, settled_reason): (Option<String>, Option<String>) =
            sqlx::query_as("SELECT settled_at, settled_reason FROM vcs_requests WHERE id = ?")
                .bind(gone)
                .fetch_one(pool)
                .await
                .expect("read the settlement");
        assert!(settled_at.is_some(), "the row no longer wants a person");
        assert_eq!(settled_reason.as_deref(), Some(CONFLICT_GONE));
        assert_eq!(
            next_conflict(pool).await.unwrap().map(|c| c.id),
            None,
            "a settled row is not launched again"
        );
    }

    /// The oldest conflict is in a project with no free slot. It must not stand in
    /// front of a conflict of another project, and waiting costs it nothing.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_full_project_does_not_starve_the_conflicts_of_another() {
        let fixture = launch_fixture("nucleos-resolver-full-wt-").await;
        let pool = &fixture.state.pool;
        let (_container, repo) = moot_repo("nucleos-resolver-full-");
        // Both rows are real conflicts: neither branch is contained in `master`.
        assert!(git_at(&repo, &["checkout", "-q", "-b", "feat/y"]));
        commit_file(&repo, "theirs\n", "theirs");
        assert!(git_at(&repo, &["branch", "feat/x"]));
        assert!(git_at(&repo, &["checkout", "-q", "master"]));
        commit_file(&repo, "ours\n", "ours");

        let older = escalated_merge_into(pool, "feat/x", "master", false).await;
        let newer = escalated_merge_into(pool, "feat/y", "master", false).await;
        rooted_at(pool, older, &repo).await;
        rooted_at(pool, newer, &repo).await;
        sqlx::query("UPDATE vcs_requests SET project_id = 'full' WHERE id = ?")
            .bind(older)
            .execute(pool)
            .await
            .expect("move the older row to the full project");
        // `full` has one slot, held by a running run.
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, max_concurrent_slots)
             VALUES ('full', 'off', 1)",
        )
        .execute(pool)
        .await
        .expect("limit the full project to one slot");
        insert_run(pool, 1000, "running").await;
        crate::execution::concurrency::claim(
            pool,
            "full",
            crate::execution::worktree::Owner::Run(1000),
        )
        .await
        .expect("take the only slot");
        // A resolution is a finisher and may take the reserve above the limit, so the reserve is
        // filled too, and only then is `full` full for it.
        for run in 1001..1001 + crate::execution::concurrency::FINISH_RESERVE {
            sqlx::query(
                "INSERT INTO runs (id, project_id, prompt, status, mode, created_at)
                 VALUES (?, 'full', 'finishing', 'running', 'worktree', ?)",
            )
            .bind(run)
            .bind(chrono::Utc::now().to_rfc3339())
            .execute(pool)
            .await
            .expect("insert a finisher run");
            assert!(matches!(
                crate::execution::concurrency::claim_as(
                    pool,
                    "full",
                    crate::execution::worktree::Owner::Run(run),
                    crate::execution::concurrency::Class::Finish,
                )
                .await
                .expect("fill the finishers' reserve"),
                crate::execution::concurrency::ClaimOutcome::Claimed(_)
            ));
        }

        let started = launch_once(&fixture.state).await;

        assert!(started.is_some(), "the project with room gets its agent");
        assert_eq!(resolution_run_of(pool, newer).await, started);
        assert_eq!(attempts_of(pool, newer).await, 1);
        assert_eq!(resolution_run_of(pool, older).await, None);
        assert_eq!(attempts_of(pool, older).await, 0, "waiting costs nothing");
        assert!(
            !skips::active().contains(&older),
            "a full project is not remembered across passes"
        );
    }
}
