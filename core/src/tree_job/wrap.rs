//! Tree-job node wrap-up: ends a node run that already reported, and starts a branch node again
//! when its run ended with a `handoff` report or died without one.
//!
//! The driver owns every other outcome: a node whose run is gone after a `done`, `blocked` or
//! `failed` report is left alone here. So is a branch's top node that died without a report while
//! it waits for its children (`split_wait`), until they settle.
//!
//! A run that died on an API error a later attempt can get past (a 429 rate limit, the service busy
//! or unreachable) is not a death of the node's work: it is started again after a backoff, under a
//! chain and a cap of its own, and spends nothing of the died cap that is there for real deaths.
//!
//! The other chains' caps, the died backoff and the diagnose run after a spent chain come from
//! the shared `ladder`.

use chrono::{DateTime, Utc};

use crate::accounts::pool::PoolState;
use crate::conductor::continuation::with_handoff;
use crate::conductor::sweep::CONTINUATION_STOPPED;
use crate::execution::runs::finalize_termination;
use crate::state::AppState;

use super::decisions;
use super::engine::branch_node_may_close;
use super::ladder::{AutonomyLimits, Kind, Spent, Step};
use super::model::JOB_TERMINAL_STATE;
use super::open::{DIED_PREFIX, WRAP_PREFIX, latest_launch, relaunch_node, run_is_live};
use super::relaunch::{
    BudgetGate, QUOTA_PREFIX, TRANSIENT_PREFIX, WATCHDOG_PREFIX, budget_gate, refusal_question,
    successor_key,
};
use super::rescue;
use super::store;

/// Nodes one tick acts on, oldest first; nodes it leaves alone do not count.
const MAX_NODES_PER_TICK: usize = 20;
const PARKED: &str = "parked";

/// One kind of automatic relaunch: the key prefix of its links, the ladder kind that sets how many
/// may follow one another since the owner's last answer (none: the chain has a cap of its own), and
/// what the owner is asked when that many did.
struct Chain {
    prefix: &'static str,
    kind: Option<Kind>,
    question: fn(&str, i64) -> String,
    /// The cap of a chain with no ladder kind, read from the project's limits.
    own_cap: fn(&AutonomyLimits) -> i64,
}

impl Chain {
    /// The links that may follow one another under the project's `limits` (`speed.yaml`).
    fn cap(&self, limits: &AutonomyLimits) -> i64 {
        self.kind
            .map_or_else(|| (self.own_cap)(limits), |kind| limits.retry_cap(kind))
    }
}

fn ladder_cap(_: &AutonomyLimits) -> i64 {
    0
}

fn transient_cap(limits: &AutonomyLimits) -> i64 {
    limits.transient_cap
}

fn quota_cap(_: &AutonomyLimits) -> i64 {
    QUOTA_CHAIN_CAP
}

fn ended_question(node_id: &str, cap: i64) -> String {
    format!(
        "Node {node_id} ended {cap} times in a row without finishing; how should the branch go on?"
    )
}

fn watchdog_question(node_id: &str, cap: i64) -> String {
    format!(
        "Node {node_id} gave no sign of life and was ended by the watchdog {cap} times in a row;          how should the branch go on?"
    )
}

fn transient_question(node_id: &str, cap: i64) -> String {
    format!(
        "Node {node_id} died on a transient API error (a rate limit, or the service busy or \
         unreachable) {cap} times in a row, with a growing wait between tries; how should it go on?"
    )
}

/// The relaunches that follow a `handoff` report.
const WRAPPED: Chain = Chain {
    prefix: WRAP_PREFIX,
    kind: Some(Kind::Wrapped),
    question: ended_question,
    own_cap: ladder_cap,
};
/// The relaunches of a run that died without a report.
const DIED: Chain = Chain {
    prefix: DIED_PREFIX,
    kind: Some(Kind::Died),
    question: ended_question,
    own_cap: ladder_cap,
};
/// The relaunches of a run the watchdog ended because the node gave no sign of life: a hang, not a
/// death of the node's work, so it spends nothing of the `DIED` cap.
const WATCHDOG: Chain = Chain {
    prefix: WATCHDOG_PREFIX,
    kind: Some(Kind::WatchdogFailure),
    question: watchdog_question,
    own_cap: ladder_cap,
};
/// The relaunches of a run that died on a transient API error, `transient_cap` of them. With the
/// backoff below, the default sixteen links wait about six hours in all, past a subscription's
/// usage window.
const TRANSIENT: Chain = Chain {
    prefix: TRANSIENT_PREFIX,
    kind: None,
    question: transient_question,
    own_cap: transient_cap,
};
/// The relaunches after a weekly quota reset: the wait is the reset itself. The chain is bounded
/// (spend brake): `QUOTA_CHAIN_CAP` links since the owner's last answer, then it parks.
const QUOTA: Chain = Chain {
    prefix: QUOTA_PREFIX,
    kind: None,
    question: transient_question,
    own_cap: quota_cap,
};
/// Quota links allowed since the owner's last answer before the branch parks and asks.
const QUOTA_CHAIN_CAP: i64 = 6;
/// Minimum spacing between two quota relaunches of one node.
const QUOTA_MIN_SPACING_SECS: i64 = 15 * 60;
/// How long a weekly limit whose message names no readable reset is waited, from the run's end.
const QUOTA_UNKNOWN_RESET_WAIT_SECS: i64 = 3600;
/// Added to the named reset, so the relaunch does not land in the second the limit lifts.
const QUOTA_RESET_MARGIN_SECS: i64 = 60;
/// The wait after a transient death before its relaunch: the first, doubled per earlier link of
/// the chain, and never more than the last.
const TRANSIENT_FIRST_BACKOFF_SECS: i64 = 60;
const TRANSIENT_MAX_BACKOFF_SECS: i64 = 30 * 60;

type NodeRow = (String, String, Option<String>, Option<String>);

/// One pass over the running nodes of unfinished jobs, then over the roots whose start failed
/// (`root::retry_failed_starts`). A failure on one node is logged and never stops the others. Safe
/// to call again at any time: every relaunch is keyed by the run it follows.
pub async fn tick(state: &AppState) {
    wrap_running_nodes(state).await;
    super::watchdog::sweep(state).await;
    super::auto_default::sweep(state).await;
    super::idle_watch::sweep(state).await;
    super::root::retry_failed_starts(state).await;
}

async fn wrap_running_nodes(state: &AppState) {
    let rows: Result<Vec<NodeRow>, _> = sqlx::query_as(
        "SELECT n.id, n.tree_job_id, n.run_id, n.handoff_path \
         FROM work_nodes n JOIN tree_jobs j ON j.id = n.tree_job_id \
         WHERE n.status = 'running' AND j.state <> ? \
         AND (j.project_id IS NULL OR j.project_id NOT IN (SELECT project_id FROM project_pauses)) \
         ORDER BY n.created_at, n.id",
    )
    .bind(JOB_TERMINAL_STATE)
    .fetch_all(&state.pool)
    .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "tree wrap-up could not list the running nodes");
            return;
        }
    };
    let mut handled = 0;
    for (node_id, job_id, run_id, handoff) in rows {
        if handled >= MAX_NODES_PER_TICK {
            break;
        }
        // A relaunch that failed waits out its backoff (see `watchdog`).
        if super::watchdog::backing_off(&state.pool, &node_id).await {
            continue;
        }
        match wrap_node(state, &node_id, &job_id, run_id, handoff).await {
            Ok(false) => {}
            Ok(true) => {
                handled += 1;
                super::watchdog::record_success(&state.pool, &node_id).await;
            }
            // A pause that came back while relaunching holds the node: no failure is recorded.
            Err(error) if super::pause::is_hold(&error) => {}
            Err(error) => {
                handled += 1;
                tracing::warn!(node = %node_id, %error, "tree wrap-up failed for the node");
                if let Err(error) =
                    super::watchdog::record_failure(&state.pool, &job_id, &node_id, &error).await
                {
                    tracing::warn!(node = %node_id, %error, "watchdog could not record the failure");
                }
            }
        }
    }
}

/// Wraps one node up. `Ok(true)` when it acted (ended a run, relaunched, or stopped the chain).
async fn wrap_node(
    state: &AppState,
    node_id: &str,
    job_id: &str,
    run_id: Option<String>,
    handoff: Option<String>,
) -> Result<bool, String> {
    let pool = &state.pool;
    let Some(job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
        return Ok(false);
    };
    if job.state == JOB_TERMINAL_STATE {
        return Ok(false);
    }
    let branch = job
        .manifest
        .branches
        .values()
        .find(|branch| branch.node_id.as_deref() == Some(node_id));
    match branch {
        // Only an answer starts a parked branch again; a merged or dropped one is the driver's.
        Some(branch) if branch.state == PARKED || branch_node_may_close(branch) => {
            return Ok(false);
        }
        Some(_) => {}
        // A leaf child fails through `reconcile_running`; only the root is wrapped without a branch.
        None if job.root_node_id != node_id => return Ok(false),
        None => {}
    }
    let has_branch = branch.is_some();

    let waiting: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM decisions WHERE node_id = ? AND status = ?")
            .bind(node_id)
            .bind(decisions::STATUS_OPEN)
            .fetch_one(pool)
            .await
            .map_err(|e| e.to_string())?;
    if waiting > 0 {
        return Ok(false);
    }

    let Some(run_id) = run_id else {
        // A root whose start failed after its launch was stored: start it again under that key.
        // A start that failed earlier, or a root bound to its branch, is the job of
        // `root::retry_failed_starts`, which this tick runs after the nodes.
        if has_branch {
            return Ok(false);
        }
        let stored = latest_launch(pool, node_id)
            .await
            .map_err(|e| e.to_string())?;
        if stored.is_none() {
            return Ok(false);
        }
        relaunch_node(state, node_id, "none", &format!("root-{node_id}"), None).await?;
        return Ok(true);
    };

    // `tick` listed its rows before this pass, and a relaunch that started meanwhile (the boot one,
    // under another key) has moved the node on: the run it was handed is no longer the node's.
    let current: Option<Option<String>> =
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
            .bind(node_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
    if current.flatten().as_deref() != Some(run_id.as_str()) {
        return Ok(false);
    }

    let live = run_is_live(pool, &run_id)
        .await
        .map_err(|e| e.to_string())?;
    let report: Option<String> = sqlx::query_scalar(
        "SELECT result FROM tree_transitions WHERE node_id = ? AND transition = 'report' AND key = ?",
    )
    .bind(node_id)
    .bind(&run_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    // The caps and waits of the chains are the project's (`speed.yaml`, spec "Decidido").
    let limits = &AutonomyLimits::load(&job.manifest.project_root);

    match (live, report.as_deref()) {
        (true, Some("handoff" | "done" | "blocked" | "failed")) => {
            // It reported, so it has nothing left to do; its process may still be running.
            let Ok(number) = run_id.parse::<i64>() else {
                return Ok(false);
            };
            finalize_termination(state, number, "cancelled").await;
            Ok(true)
        }
        (true, _) => Ok(false),
        (false, Some("handoff")) => {
            // A top node whose only open work is its children waits for them (ticket #796): no
            // relaunch, and nothing counted against the chain. It is woken here once they settle.
            if branch.is_some_and(|branch| {
                super::split_wait::waits_for_children(&job.manifest, &branch.name)
            }) {
                return Ok(false);
            }
            let suffix = handoff.as_deref().map(|path| {
                super::prompt_builder::suffix(
                    super::prompt_builder::LaunchKind::Wrap,
                    with_handoff("", path),
                )
            });
            relaunch_or_stop(state, limits, &job.id, node_id, &run_id, &WRAPPED, suffix).await
        }
        (false, Some(_)) => Ok(false),
        // An earlier run of the node already reported `done` (a successor replaced it and died
        // without a report): the node is finished, so it is the driver's to gate, not to relaunch.
        (false, None) if super::driver::has_standing_done_report(pool, node_id).await? => Ok(false),
        // A run an owner's pause cut: continued after the unpause, on no chain and under no cap.
        (false, None) if super::pause::cut_by_pause(pool, node_id, &run_id).await => {
            super::pause::relaunch(state, &job.id, node_id, &run_id).await
        }
        (false, None) if super::watchdog::ended_by_watchdog(pool, node_id, &run_id).await => {
            relaunch_or_stop(state, limits, &job.id, node_id, &run_id, &WATCHDOG, None).await
        }
        (false, None) => {
            // A permanent spawn error parks the branch. `Ok(false)`: `Ok(true)` would clear the
            // failure just recorded.
            if let Some(error) = super::spawn_death::permanent_error(pool, &run_id).await? {
                super::watchdog::record_failure(pool, &job.id, node_id, &error).await?;
                return Ok(false);
            }
            // A death on the ACCOUNT's limit is judged first: the account is marked out and another
            // tried at once; only when none has room does the node wait. Spends no allowance.
            match account_limit::judge(pool, &PoolState::global(), node_id, &run_id).await? {
                account_limit::Verdict::Relaunch => {
                    return relaunch_or_stop(
                        state, limits, &job.id, node_id, &run_id, &QUOTA, None,
                    )
                    .await;
                }
                account_limit::Verdict::Wait { .. } => return Ok(false),
                account_limit::Verdict::NotAccountLimit => {}
            }
            // The weekly quota comes next: it also reads as a 429, but lifts at the reset it names,
            // not after a backoff, and spends no allowance.
            if let Some(resume) = quota_resume_at(pool, &run_id).await? {
                if Utc::now() < resume {
                    return Ok(false);
                }
                return relaunch_or_stop(state, limits, &job.id, node_id, &run_id, &QUOTA, None)
                    .await;
            }
            match transient_death(pool, &run_id).await? {
                Some(ended) => {
                    relaunch_after_backoff(state, limits, &job.id, node_id, &run_id, ended).await
                }
                // A top node that waits for its children has nothing to do until they settle.
                // The interrupted runs above are started again: they may not have opened them all.
                None if branch.is_some_and(|branch| {
                    super::split_wait::waits_for_children(&job.manifest, &branch.name)
                }) =>
                {
                    Ok(false)
                }
                None => {
                    relaunch_or_stop(state, limits, &job.id, node_id, &run_id, &DIED, None).await
                }
            }
        }
    }
}

/// When the node whose run `run_id` ended `failed` on the weekly quota may start again: the reset
/// its message names (read against the run's end) plus a margin, else an hour after the run ended.
/// `None` when the run did not end on the weekly limit. Also read by the stalled-tree detector, so
/// a tree paused for days is not taken for a stalled one.
pub(super) async fn quota_resume_at(
    pool: &sqlx::SqlitePool,
    run_id: &str,
) -> Result<Option<DateTime<Utc>>, String> {
    let Ok(number) = run_id.parse::<i64>() else {
        return Ok(None);
    };
    let failed: Option<i64> =
        sqlx::query_scalar("SELECT id FROM runs WHERE id = ? AND status = 'failed'")
            .bind(number)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
    let stdout = match failed {
        Some(id) => crate::execution::runs::run_output::stdout(pool, id)
            .await
            .map_err(|e| e.to_string())?,
        None => None,
    };
    let Some(stdout) = stdout else {
        return Ok(None);
    };
    let ended = run_ended_at(pool, run_id).await;
    let Some(reset) = crate::execution::runner::usage_limit_reset(&stdout, ended) else {
        return Ok(None);
    };
    Ok(Some(match reset {
        Some(reset) => reset + chrono::Duration::seconds(QUOTA_RESET_MARGIN_SECS),
        None => ended + chrono::Duration::seconds(QUOTA_UNKNOWN_RESET_WAIT_SECS),
    }))
}

/// When `run_id` ended `failed` on an API error a later attempt can get past (a 429 rate limit,
/// the service overloaded or unreachable: `runner::failed_on_a_transient_api_error`), the time it
/// ended. Such a death says nothing about the node's work. An end time that does not parse reads
/// as long ago, so the relaunch is not held back by it.
async fn transient_death(
    pool: &sqlx::SqlitePool,
    run_id: &str,
) -> Result<Option<DateTime<Utc>>, String> {
    let Ok(number) = run_id.parse::<i64>() else {
        return Ok(None);
    };
    let row: Option<(Option<String>, String)> = sqlx::query_as(
        "SELECT completed_at, created_at FROM runs WHERE id = ? AND status = 'failed'",
    )
    .bind(number)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    let Some((completed_at, created_at)) = row else {
        return Ok(None);
    };
    let Some(stdout) = crate::execution::runs::run_output::stdout(pool, number)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    if !crate::execution::runner::failed_on_a_transient_api_error(&stdout) {
        return Ok(None);
    }
    let ended = completed_at.unwrap_or(created_at);
    Ok(Some(
        DateTime::parse_from_rfc3339(&ended)
            .map(|at| at.with_timezone(&Utc))
            .unwrap_or_default(),
    ))
}

/// The wait after a transient death whose chain already has `prior` links.
fn transient_backoff(prior: i64) -> chrono::Duration {
    let doubled = TRANSIENT_FIRST_BACKOFF_SECS.saturating_mul(1_i64 << prior.clamp(0, 20));
    chrono::Duration::seconds(doubled.min(TRANSIENT_MAX_BACKOFF_SECS))
}

/// Starts a node whose run died on a transient API error again, under the `TRANSIENT` chain, once
/// its backoff after `ended` has passed. `Ok(false)` while it waits: the node was left alone.
async fn relaunch_after_backoff(
    state: &AppState,
    limits: &AutonomyLimits,
    job_id: &str,
    node_id: &str,
    dead_run: &str,
    ended: DateTime<Utc>,
) -> Result<bool, String> {
    let key = format!("{}{dead_run}", TRANSIENT.prefix);
    let prior = links_since_answer(&state.pool, node_id, TRANSIENT.prefix, &key).await?;
    if prior < TRANSIENT.cap(limits) && Utc::now() < ended + transient_backoff(prior) {
        return Ok(false);
    }
    relaunch_or_stop(state, limits, job_id, node_id, dead_run, &TRANSIENT, None).await
}

/// When `run_id` ended: its completion time, else its creation, else long ago (nothing holds a
/// relaunch back for a time that cannot be read).
pub(super) async fn run_ended_at(pool: &sqlx::SqlitePool, run_id: &str) -> DateTime<Utc> {
    let Ok(number) = run_id.parse::<i64>() else {
        return DateTime::<Utc>::default();
    };
    let row: Result<Option<(Option<String>, String)>, _> =
        sqlx::query_as("SELECT completed_at, created_at FROM runs WHERE id = ?")
            .bind(number)
            .fetch_optional(pool)
            .await;
    let Ok(Some((completed_at, created_at))) = row else {
        return DateTime::<Utc>::default();
    };
    DateTime::parse_from_rfc3339(&completed_at.unwrap_or(created_at))
        .map(|at| at.with_timezone(&Utc))
        .unwrap_or_default()
}

/// The links of `prefix` the node has had since the owner's last answer (its latest `decision-`
/// launch), the key being replayed aside. An answer is a fresh allowance, as it is for the driver's
/// fix cap: a node the owner answered after a park is not parked again at its next end.
async fn links_since_answer(
    pool: &sqlx::SqlitePool,
    node_id: &str,
    prefix: &str,
    key: &str,
) -> Result<i64, String> {
    let since = super::decisions::last_owner_answer_seq(pool, node_id).await?;
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM tree_launches \
         WHERE node_id = ? AND key LIKE ? AND key <> ? AND seq > ?",
    )
    .bind(node_id)
    .bind(format!("{prefix}%"))
    .bind(key)
    .bind(since)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())
}

/// PURE: whether a node that kept ending finished its work: its branch holds commits over its
/// merge target and a report was left that does not say `blocked` or `failed`.
pub(super) fn finished_despite_ending(commits: u64, results: &[Option<String>]) -> bool {
    let says = |bad: bool| {
        results
            .iter()
            .any(|r| matches!(r.as_deref(), Some("blocked" | "failed")) == bad)
    };
    commits > 0 && !results.is_empty() && !says(true) && says(false)
}

/// Closes the node's branch as done when [`finished_despite_ending`]: the dead run's `report` row
/// gets the result `done`, so the driver's next pass gates the branch like any finished one. One
/// feed line (origin `driver`); nothing happens with `autonomy.tree_decides_itself` off. `Ok(true)`
/// when it closed the node.
async fn closed_as_done(
    pool: &sqlx::SqlitePool,
    job_id: &str,
    node_id: &str,
    dead_run: &str,
) -> Result<bool, String> {
    let Some(job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
        return Ok(false);
    };
    if !super::auto_resolve::Config::load(&job.manifest.project_root).enabled {
        return Ok(false);
    }
    let Some((name, branch)) = job
        .manifest
        .branches
        .iter()
        .find(|(_, b)| b.node_id.as_deref() == Some(node_id))
    else {
        return Ok(false);
    };
    let Some(git_branch) = &branch.git_branch else {
        return Ok(false);
    };
    let Ok(target) = super::nesting::merge_target(&job.manifest, name) else {
        return Ok(false);
    };
    let Ok(counted) = super::driver::git(
        &job.manifest.project_root,
        &["rev-list", "--count", &format!("{target}..{git_branch}")],
    )
    .await
    else {
        return Ok(false);
    };
    let results: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT result FROM tree_transitions WHERE node_id = ? AND transition = 'report'",
    )
    .bind(node_id)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    if !finished_despite_ending(counted.parse().unwrap_or(0), &results) {
        return Ok(false);
    }
    let at = chrono::Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE tree_transitions SET result = 'done' \
         WHERE node_id = ? AND transition = 'report' AND key = ?",
    )
    .bind(node_id)
    .bind(dead_run)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    sqlx::query(
        "INSERT OR IGNORE INTO tree_transitions (node_id, transition, key, result, created_at) \
         VALUES (?, 'report', ?, 'done', ?)",
    )
    .bind(node_id)
    .bind(dead_run)
    .bind(at)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    super::no_change::note_driver_resolution(
        pool,
        &job,
        Some(node_id),
        &format!("node ended without closing but its branch {name} holds {counted} commit(s) and a report: closed as done"),
    )
    .await;
    Ok(true)
}

/// Starts the node again under `<prefix><dead run>`, unless the chain's cap of links already
/// followed the owner's last answer: then it writes the stop line once and asks the owner, parking
/// the branch, or opening the question on a root that tops none (`decisions::park_or_ask`).
async fn relaunch_or_stop(
    state: &AppState,
    limits: &AutonomyLimits,
    job_id: &str,
    node_id: &str,
    dead_run: &str,
    chain: &Chain,
    suffix: Option<String>,
) -> Result<bool, String> {
    let pool = &state.pool;
    let key = format!("{}{dead_run}", chain.prefix);
    let prior = links_since_answer(pool, node_id, chain.prefix, &key).await?;
    let cap = chain.cap(limits);
    let step = match chain.kind {
        Some(kind) => limits.next_step(
            kind,
            Spent {
                retries: prior,
                ..Spent::default()
            },
        ),
        // The transient chain has its own cap and wait (`relaunch_after_backoff`); a rate limit
        // leaves nothing for a diagnose run to read.
        None if prior < cap => Step::Retry {
            after: std::time::Duration::ZERO,
        },
        None => Step::Park,
    };
    if let Step::Retry { after } = step {
        // A relaunch the ladder spaces out waits for the end of the run it follows.
        if !after.is_zero() && Utc::now() < run_ended_at(pool, dead_run).await + after {
            return Ok(false);
        }
        if chain.prefix == QUOTA_PREFIX {
            // While the account-wide limit pause stands, hold: no relaunch and no link.
            if let Ok(Some(until)) = crate::execution::runs::limit_brake::paused_until(pool).await
                && until > Utc::now()
            {
                return Ok(false);
            }
            // A newer quota link than the minimum spacing defers this relaunch.
            let newest: Option<String> = sqlx::query_scalar(
                "SELECT created_at FROM tree_launches \
                 WHERE node_id = ? AND key LIKE ? ORDER BY seq DESC LIMIT 1",
            )
            .bind(node_id)
            .bind(format!("{}%", chain.prefix))
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
            let newest = newest
                .and_then(|at| DateTime::parse_from_rfc3339(&at).ok())
                .map(|at| at.with_timezone(&Utc));
            if newest.is_some_and(|at| {
                Utc::now() < at + chrono::Duration::seconds(QUOTA_MIN_SPACING_SECS)
            }) {
                return Ok(false);
            }
        }
        match budget_gate(pool, node_id).await {
            // An automatic relaunch spends: past the tree's limit the owner is asked once (the
            // parked branch, or the root's open decision, ends every later pass at `wrap_node`).
            BudgetGate::Refused(reason) => {
                let question = refusal_question(node_id, &reason);
                decisions::park_or_ask(pool, job_id, node_id, &question)
                    .await
                    .map_err(|e| e.to_string())?;
                return Ok(true);
            }
            // An unreadable budget is no limit to park on, but nothing is spent either: the node is
            // left alone and the next tick asks again.
            BudgetGate::Unreadable => return Ok(false),
            BudgetGate::Open => {}
        }
        // The boot relaunch may have claimed this dead run first: its key is then ours too.
        let key = successor_key(pool, node_id, dead_run, &key)
            .await
            .map_err(|e| e.to_string())?;
        relaunch_node(state, node_id, dead_run, &key, suffix.as_deref()).await?;
        return Ok(true);
    }

    // A node that kept ending but left commits and a report did its work: the driver settles it as
    // done before any run or question is spent on it.
    if closed_as_done(pool, job_id, node_id, dead_run).await? {
        return Ok(true);
    }

    // The ladder's last rung before the park: a fresh run that reads the chain's last handoff and
    // decides. Spent once per owner answer; when spent or budget-refused, the owner is asked.
    if step == Step::Diagnose {
        let handoff = rescue::handoff_text(pool, node_id).await;
        let outcome = format!("{cap} times in a row without finishing");
        let suffix = rescue::stopped_suffix(&outcome, handoff.as_deref());
        if rescue::attempt_within(state, limits, node_id, dead_run, &suffix).await? {
            super::ladder::record_rescue(state, node_id, dead_run).await;
            return Ok(true);
        }
    }

    let subject = format!("node:{node_id}");
    let seen: Option<i64> =
        sqlx::query_scalar("SELECT id FROM feed WHERE kind = ? AND subject = ? LIMIT 1")
            .bind(CONTINUATION_STOPPED)
            .bind(&subject)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
    if seen.is_none() {
        sqlx::query(
            "INSERT INTO feed (kind, summary, run_id, subject, created_at) VALUES (?, ?, NULL, ?, ?)",
        )
        .bind(CONTINUATION_STOPPED)
        .bind("Node ended too many times in a row: its chain stopped.")
        .bind(&subject)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    }
    // A branch is parked; a root that tops no branch is asked on itself, so the job never waits
    // in silence. `park_or_ask` takes the job's lock itself, so none is held here.
    let question = (chain.question)(node_id, cap);
    // A fresh-context restart with the diagnosis is the safe default if the owner stays silent.
    let evidence = format!("the node ended {cap} times in a row without finishing");
    super::auto_default::park_or_ask_with_default(
        pool,
        job_id,
        node_id,
        &question,
        super::auto_default::DefaultAction::RelaunchFreshWithDiagnosis,
        &evidence,
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(true)
}

#[path = "account_limit.rs"]
mod account_limit;

#[cfg(test)]
#[path = "wrap_auto_tests.rs"]
mod wrap_auto_tests;

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::tree_job::decisions;
    use crate::tree_job::ladder::retry_cap;
    use crate::tree_job::model::{Branch, Manifest};
    use crate::tree_job::node_run;
    use crate::tree_job::open::{self, StoredLaunch};
    use crate::tree_job::store::{self, TreeJob};

    const JOB: &str = "wrap-job";
    const NODE: &str = "wrap-node";
    const CREATED: &str = "2026-10-31T00:00:00+00:00";
    /// The diagnose runs of the defaults (the seeded project has no `speed.yaml`).
    const RESCUES: i64 = 2;

    async fn state() -> AppState {
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(60)),
            Duration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        state
    }

    async fn seed_node(
        state: &AppState,
        branch_state: Option<&str>,
        job_state: &str,
        node_id: &str,
        run_id: Option<i64>,
    ) {
        let mut manifest = Manifest::new(JOB, "feat/wrap", "Wrap the run", "C:/nowhere", &[]);
        manifest.state = job_state.to_owned();
        if let Some(branch_state) = branch_state {
            let mut branch = Branch::new("branch", &["core/src/**".to_owned()], "core", None);
            branch.state = branch_state.to_owned();
            branch.node_id = Some(node_id.to_owned());
            manifest.branches.insert(branch.name.clone(), branch);
        }
        store::save(
            &state.pool,
            &TreeJob {
                id: JOB.to_owned(),
                root_node_id: "wrap-root".to_owned(),
                project_id: None,
                feature_branch: Some("feat/wrap".to_owned()),
                goal: "Wrap the run".to_owned(),
                state: job_state.to_owned(),
                manifest,
                contract: None,
                created_at: CREATED.to_owned(),
                updated_at: CREATED.to_owned(),
            },
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id, \
                                     tree_job_id, handoff_path, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'title', 'goal', 'running', ?, ?, ?, ?, ?)",
        )
        .bind(node_id)
        .bind("wrap-root")
        .bind((branch_state.is_none()) as i64)
        .bind(if branch_state.is_some() {
            "orchestrator"
        } else {
            "root"
        })
        .bind(run_id.map(|id| id.to_string()))
        .bind(JOB)
        .bind("C:/state/nodes/wrap/handoff.md")
        .bind(CREATED)
        .bind(CREATED)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    async fn seed_run(state: &AppState, id: i64, status: &str) {
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, created_at) VALUES (?, 'original prompt', ?, ?)",
        )
        .bind(id)
        .bind(status)
        .bind(CREATED)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    async fn seed_launch(state: &AppState, node_id: &str) {
        open::save_launch(
            &state.pool,
            &StoredLaunch {
                node_id: node_id.to_owned(),
                key: "initial".to_owned(),
                prompt: "original prompt".to_owned(),
                project_id: None,
                cwd: None,
                mode: "shadow".to_owned(),
            },
        )
        .await
        .unwrap();
    }

    async fn report(state: &AppState, node_id: &str, run_id: i64, result: &str) {
        node_run::apply(&state.pool, node_id, "report", &run_id.to_string(), result)
            .await
            .unwrap();
    }

    async fn launches(state: &AppState, node_id: &str, prefix: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM tree_transitions WHERE node_id = ? AND transition = 'launch' AND key LIKE ?")
            .bind(node_id)
            .bind(format!("{prefix}%"))
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_dead_run_with_a_handoff_report_is_relaunched_under_a_wrap_key_with_the_handoff_sentence()
     {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(41)).await;
        seed_run(&state, 41, "interrupted").await;
        seed_launch(&state, NODE).await;
        report(&state, NODE, 41, "handoff").await;

        tick(&state).await;

        assert_eq!(launches(&state, NODE, "wrap-41").await, 1);
        let prompt: String =
            sqlx::query_scalar("SELECT prompt FROM runs WHERE id <> 41 ORDER BY id DESC LIMIT 1")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert!(prompt.contains("handoff.md"), "{prompt:?}");
    }

    /// Replaces the children of `branch`: a start queued under `pending_starts` when `queued`,
    /// and a child branch in `child_state` when one is given.
    async fn set_children(state: &AppState, queued: bool, child_state: Option<&str>) {
        let mut job = store::load(&state.pool, JOB).await.unwrap().unwrap();
        job.manifest.extra.remove("pending_starts");
        if queued {
            job.manifest.extra.insert(
                "pending_starts".to_owned(),
                serde_json::json!({ "kid-queued": { "caller": NODE, "parent": "branch" } }),
            );
        }
        if let Some(child_state) = child_state {
            let mut kid = Branch::new("kid", &[], "core", None);
            kid.parent = Some("branch".to_owned());
            kid.state = child_state.to_owned();
            job.manifest.branches.insert(kid.name.clone(), kid);
        }
        store::update(&state.pool, &job).await.unwrap();
    }

    /// A top node whose run ended without a report while it has children.
    async fn waiting_top_node(run_id: i64, queued: bool, child_state: Option<&str>) -> AppState {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(run_id)).await;
        seed_run(&state, run_id, "completed").await;
        seed_launch(&state, NODE).await;
        set_children(&state, queued, child_state).await;
        state
    }

    async fn assert_left_waiting(state: &AppState) {
        tick(state).await;
        tick(state).await;

        assert_eq!(all_launches(state, NODE).await, 0, "not relaunched");
        let (branch, asked) = parked_and_asked(state).await;
        assert_eq!(branch, "building");
        assert!(asked.is_empty(), "nobody is asked: {asked:?}");
    }

    #[tokio::test]
    async fn a_top_node_with_a_queued_child_is_not_relaunched_as_died() {
        let state = waiting_top_node(61, true, None).await;
        assert_left_waiting(&state).await;
    }

    #[tokio::test]
    async fn a_top_node_with_a_building_child_is_not_relaunched_as_died() {
        let state = waiting_top_node(62, false, Some("building")).await;
        assert_left_waiting(&state).await;
    }

    #[tokio::test]
    async fn a_top_node_still_silent_after_its_children_settled_is_relaunched() {
        for (run_id, settled) in [(63, "merged"), (64, "dropped")] {
            let state = waiting_top_node(run_id, true, Some("building")).await;
            assert_left_waiting(&state).await;

            set_children(&state, false, Some(settled)).await;
            tick(&state).await;

            assert_eq!(launches(&state, NODE, "died-").await, 1, "{settled}");
        }
    }

    // A `handoff` report from a top node with unsettled children waits too (ticket #796, which
    // supersedes the relaunch #798 first asserted here).
    #[tokio::test]
    async fn a_handoff_report_leaves_a_top_node_that_has_children_waiting() {
        let state = waiting_top_node(65, true, Some("building")).await;
        report(&state, NODE, 65, "handoff").await;

        tick(&state).await;

        assert_eq!(launches(&state, NODE, "wrap-65").await, 0);
    }

    #[tokio::test]
    async fn a_second_tick_over_the_same_dead_run_launches_nothing() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(42)).await;
        seed_run(&state, 42, "interrupted").await;
        seed_launch(&state, NODE).await;
        report(&state, NODE, 42, "handoff").await;

        tick(&state).await;
        let first = launches(&state, NODE, "wrap-42").await;
        tick(&state).await;

        assert_eq!(first, 1);
        assert_eq!(launches(&state, NODE, "wrap-42").await, first);
    }

    /// A building branch topped by `NODE` whose dead run 52 reported `handoff`.
    async fn handed_off_top_node() -> AppState {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(52)).await;
        seed_run(&state, 52, "interrupted").await;
        seed_launch(&state, NODE).await;
        report(&state, NODE, 52, "handoff").await;
        state
    }

    async fn edit_manifest(state: &AppState, edit: impl FnOnce(&mut Manifest)) {
        let mut job = store::load(&state.pool, JOB).await.unwrap().unwrap();
        edit(&mut job.manifest);
        store::update(&state.pool, &job).await.unwrap();
    }

    fn add_child(manifest: &mut Manifest, child_state: &str) {
        let mut child = Branch::new("kid", &["core/src/kid/**".to_owned()], "core", None);
        child.parent = Some("branch".to_owned());
        child.state = child_state.to_owned();
        manifest.branches.insert(child.name.clone(), child);
    }

    #[tokio::test]
    async fn a_handoff_report_with_a_pending_child_is_not_relaunched_and_spends_no_relaunch() {
        let state = handed_off_top_node().await;
        edit_manifest(&state, |manifest| {
            manifest.extra.insert(
                "pending_starts".to_owned(),
                serde_json::json!({ "kid": { "caller": NODE, "parent": "branch" } }),
            );
        })
        .await;

        tick(&state).await;
        tick(&state).await;

        assert_eq!(all_launches(&state, NODE).await, 0);
    }

    #[tokio::test]
    async fn a_handoff_report_with_a_building_child_is_not_relaunched_and_spends_no_relaunch() {
        let state = handed_off_top_node().await;
        edit_manifest(&state, |manifest| add_child(manifest, "building")).await;

        tick(&state).await;
        tick(&state).await;

        assert_eq!(all_launches(&state, NODE).await, 0);
    }

    #[tokio::test]
    async fn a_handoff_report_is_relaunched_once_the_child_is_merged_and_nothing_is_pending() {
        let state = handed_off_top_node().await;
        edit_manifest(&state, |manifest| {
            manifest.extra.insert(
                "pending_starts".to_owned(),
                serde_json::json!({ "kid": { "caller": NODE, "parent": "branch" } }),
            );
        })
        .await;
        tick(&state).await;
        assert_eq!(all_launches(&state, NODE).await, 0);

        edit_manifest(&state, |manifest| {
            manifest.extra.remove("pending_starts");
            add_child(manifest, "merged");
        })
        .await;
        tick(&state).await;

        assert_eq!(launches(&state, NODE, "wrap-52").await, 1);
    }

    #[tokio::test]
    async fn a_live_run_with_a_handoff_report_is_ended_not_relaunched() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, None).await;
        let run_id = node_run::launch(
            &state,
            NODE,
            "live",
            "original prompt".to_owned(),
            None,
            None,
            "shadow",
        )
        .await
        .unwrap();
        report(&state, NODE, run_id, "handoff").await;

        tick(&state).await;

        let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(status, "cancelled");
        assert_eq!(launches(&state, NODE, "wrap-").await, 0);
    }

    #[tokio::test]
    async fn a_handoff_chain_past_its_ladder_cap_with_its_diagnose_run_spent_parks_with_one_feed_line()
     {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(43)).await;
        seed_run(&state, 43, "interrupted").await;
        seed_launch(&state, NODE).await;
        report(&state, NODE, 43, "handoff").await;
        chain_links(&state, NODE, "wrap-old", retry_cap(Kind::Wrapped)).await;
        // The diagnose runs were spent too.
        chain_links(&state, NODE, "rescue-old", RESCUES).await;

        tick(&state).await;

        let parked = store::load(&state.pool, JOB)
            .await
            .unwrap()
            .unwrap()
            .manifest
            .branches["branch"]
            .state
            .clone();
        assert_eq!(parked, "parked");
        let feed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM feed WHERE kind = 'node_continuation_stopped' AND subject = ?",
        )
        .bind(format!("node:{NODE}"))
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(feed, 1);
    }

    /// Ends the node's current run as if it died, long enough ago for the died backoff to be over.
    async fn kill_current_run(state: &AppState) {
        sqlx::query(
            "UPDATE runs SET status = 'interrupted', completed_at = ? \
             WHERE id = (SELECT CAST(run_id AS INTEGER) FROM work_nodes WHERE id = ?)",
        )
        .bind((chrono::Utc::now() - chrono::Duration::hours(3)).to_rfc3339())
        .bind(NODE)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_run_that_died_without_a_report_is_relaunched_up_to_the_cap_then_diagnosed_then_parked()
     {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(44)).await;
        seed_run(&state, 44, "interrupted").await;
        seed_launch(&state, NODE).await;

        for spent in 1..=retry_cap(Kind::Died) {
            tick(&state).await;
            assert_eq!(launches(&state, NODE, "died-").await, spent);
            kill_current_run(&state).await;
        }
        // Past the cap: the diagnose runs, not died links.
        for rescued in 1..=RESCUES {
            tick(&state).await;
            assert_eq!(launches(&state, NODE, "died-").await, retry_cap(Kind::Died));
            assert_eq!(launches(&state, NODE, "rescue-").await, rescued);
            assert_eq!(parked_and_asked(&state).await.0, "building");
            kill_current_run(&state).await;
        }
        // The diagnose runs died too: now the owner is asked.
        tick(&state).await;
        assert_eq!(launches(&state, NODE, "rescue-").await, RESCUES);

        let parked = store::load(&state.pool, JOB)
            .await
            .unwrap()
            .unwrap()
            .manifest
            .branches["branch"]
            .state
            .clone();
        assert_eq!(parked, "parked");
    }

    /// A death waits minutes before the relaunch, so a node that dies at once is not hammered.
    #[tokio::test]
    async fn a_run_that_died_waits_the_died_backoff_before_its_relaunch() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(46)).await;
        seed_launch(&state, NODE).await;
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, created_at, completed_at) \
             VALUES (46, 'original prompt', 'interrupted', ?, ?)",
        )
        .bind(CREATED)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&state.pool)
        .await
        .unwrap();

        tick(&state).await;

        assert_eq!(all_launches(&state, NODE).await, 0, "still backing off");
    }

    #[tokio::test]
    async fn a_parked_branch_a_merged_branch_and_a_finished_job_are_never_relaunched() {
        let parked_state = state().await;
        seed_node(&parked_state, Some("parked"), "open", NODE, Some(45)).await;
        seed_run(&parked_state, 45, "interrupted").await;
        seed_launch(&parked_state, NODE).await;
        report(&parked_state, NODE, 45, "handoff").await;

        tick(&parked_state).await;

        assert_eq!(launches(&parked_state, NODE, "wrap-").await, 0);

        let merged_state = state().await;
        seed_node(&merged_state, Some("merged"), "open", NODE, Some(48)).await;
        seed_run(&merged_state, 48, "interrupted").await;
        seed_launch(&merged_state, NODE).await;
        report(&merged_state, NODE, 48, "handoff").await;
        tick(&merged_state).await;
        assert_eq!(launches(&merged_state, NODE, "wrap-").await, 0);

        let finished_state = state().await;
        seed_node(
            &finished_state,
            Some("building"),
            "finished",
            NODE,
            Some(49),
        )
        .await;
        seed_run(&finished_state, 49, "interrupted").await;
        seed_launch(&finished_state, NODE).await;
        report(&finished_state, NODE, 49, "handoff").await;
        tick(&finished_state).await;
        assert_eq!(launches(&finished_state, NODE, "wrap-").await, 0);
    }

    #[tokio::test]
    async fn a_done_report_with_a_dead_run_is_left_to_the_driver() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(46)).await;
        seed_run(&state, 46, "interrupted").await;
        seed_launch(&state, NODE).await;
        report(&state, NODE, 46, "done").await;

        tick(&state).await;

        assert_eq!(launches(&state, NODE, "wrap-").await, 0);
        let run_id: String = sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
            .bind(NODE)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(run_id, "46");
    }

    async fn launch_row(state: &AppState, node_id: &str, key: &str) {
        node_run::apply(&state.pool, node_id, "launch", key, "started")
            .await
            .unwrap();
    }

    async fn successors(state: &AppState, node_id: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM tree_transitions WHERE node_id = ? AND transition = 'successor'",
        )
        .bind(node_id)
        .fetch_one(&state.pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_done_report_of_an_earlier_run_keeps_a_dead_successor_from_being_relaunched() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(2236)).await;
        seed_run(&state, 2207, "completed").await;
        seed_run(&state, 2236, "interrupted").await;
        seed_launch(&state, NODE).await;
        report(&state, NODE, 2207, "done").await;
        launch_row(&state, NODE, "died-2236").await;

        tick(&state).await;

        assert_eq!(successors(&state, NODE).await, 0);
        assert_eq!(
            launches(&state, NODE, "died-").await,
            1,
            "only the seeded one"
        );
        let reported = crate::tree_job::driver::node_report(&state.pool, NODE)
            .await
            .unwrap();
        assert!(!reported.live);
        assert!(
            crate::tree_job::driver::has_standing_done_report(&state.pool, NODE)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn a_done_report_older_than_a_decision_launch_does_not_count() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(2236)).await;
        seed_run(&state, 2207, "completed").await;
        seed_run(&state, 2236, "interrupted").await;
        seed_launch(&state, NODE).await;
        report(&state, NODE, 2207, "done").await;
        launch_row(&state, NODE, "decision-2207").await;

        assert!(
            !crate::tree_job::driver::has_standing_done_report(&state.pool, NODE)
                .await
                .unwrap()
        );
        tick(&state).await;

        assert_eq!(
            launches(&state, NODE, "died-").await,
            1,
            "relaunched as a death"
        );
    }

    #[tokio::test]
    async fn the_root_node_is_relaunched_after_a_handoff_report() {
        let state = state().await;
        seed_node(&state, None, "open", "wrap-root", Some(47)).await;
        seed_run(&state, 47, "interrupted").await;
        seed_launch(&state, "wrap-root").await;
        report(&state, "wrap-root", 47, "handoff").await;

        tick(&state).await;

        assert_eq!(launches(&state, "wrap-root", "wrap-47").await, 1);
    }

    /// A relaunch carries the mode and worktree of the launch its first start stored, so a node first
    /// started in plan mode must not come back in plan mode. Goes through the real root start and
    /// wrap; the driver's fix and answer relaunches take the same road (`open::relaunch_node`).
    #[tokio::test]
    async fn a_wrap_relaunch_is_not_launched_in_plan_mode() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        use crate::execution::git_exec::testkit::{initialize_repo, space_free_tempdir};
        use crate::execution::runner::Permission;

        let container = space_free_tempdir("tree-wrap-plan-");
        let repo = container.path().join("repo");
        initialize_repo(&repo);
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .expect("git should start");
            assert!(output.status.success(), "git {args:?} failed");
        };
        git(&["branch", "-M", "master"]);
        let workflow = repo.join(".nucleos/workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(workflow.join("speed.yaml"), "tree:\n  floor_gb: 0\n").unwrap();
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(60)),
            Duration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        let request = Request::builder()
            .method("POST")
            .uri("/trees")
            .header("Authorization", "Bearer test-token")
            .header("Content-Type", "application/json")
            .body(Body::from(
                serde_json::json!({
                    "id": JOB,
                    "goal": "Wrap the root",
                    "title": "Wrap the root",
                    "purpose": "Checks that a root wraps up cleanly.",
                    "feature_branch": "feat/wrap",
                    "project_root": repo.to_string_lossy().replace('\\', "/"),
                    "project_id": "project-0",
                })
                .to_string(),
            ))
            .unwrap();
        let response = crate::tree_job::http::routes()
            .with_state(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let root = store::load(&state.pool, JOB)
            .await
            .unwrap()
            .unwrap()
            .root_node_id;
        let first: i64 =
            sqlx::query_scalar("SELECT CAST(run_id AS INTEGER) FROM work_nodes WHERE id = ?")
                .bind(&root)
                .fetch_one(&state.pool)
                .await
                .expect("the root run is linked to the root node");
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while runner.last_permission.lock().unwrap().is_none()
            && std::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The first run ended after a handoff report; the wrap has to start the node again.
        sqlx::query("UPDATE runs SET status = 'interrupted' WHERE id = ?")
            .bind(first)
            .execute(&state.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE work_nodes SET status = 'running' WHERE id = ?")
            .bind(&root)
            .execute(&state.pool)
            .await
            .unwrap();
        report(&state, &root, first, "handoff").await;
        *runner.last_permission.lock().unwrap() = None;

        tick(&state).await;

        assert_eq!(
            launches(&state, &root, "wrap-").await,
            1,
            "the wrap relaunched the root"
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let seen = loop {
            let permission = *runner.last_permission.lock().unwrap();
            if permission.is_some() || std::time::Instant::now() >= deadline {
                break permission;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let seen = seen.expect("the relaunched run reached the runner");
        assert_ne!(
            seen,
            Permission::Plan,
            "a relaunch that plans only ends again and burns the chain's cap"
        );
    }

    // ---- the tree budget ---------------------------------------------------------------------------

    /// Gives the tree (root `wrap-root`) a limit of one dollar and charges five to run `run_id`.
    async fn exhaust_budget(state: &AppState, run_id: i64) {
        sqlx::query(
            "INSERT INTO tree_budgets (tree_id, limit_usd, soft_pct, created_at, updated_at) \
             VALUES ('wrap-root', 1.0, 80.0, ?, ?)",
        )
        .bind(CREATED)
        .bind(CREATED)
        .execute(&state.pool)
        .await
        .unwrap();
        sqlx::query("UPDATE runs SET cost_usd = 5.0 WHERE id = ?")
            .bind(run_id)
            .execute(&state.pool)
            .await
            .unwrap();
    }

    /// The branch's state and the questions of its open decisions.
    async fn parked_and_asked(state: &AppState) -> (String, Vec<String>) {
        let branch = store::load(&state.pool, JOB)
            .await
            .unwrap()
            .unwrap()
            .manifest
            .branches["branch"]
            .state
            .clone();
        let asked =
            sqlx::query_scalar("SELECT question FROM decisions WHERE node_id = ? AND status = ?")
                .bind(NODE)
                .bind(decisions::STATUS_OPEN)
                .fetch_all(&state.pool)
                .await
                .unwrap();
        (branch, asked)
    }

    #[tokio::test]
    async fn wrap_does_not_relaunch_a_silent_node_past_the_budget() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(51)).await;
        seed_run(&state, 51, "interrupted").await;
        seed_launch(&state, NODE).await;
        report(&state, NODE, 51, "handoff").await;
        exhaust_budget(&state, 51).await;

        tick(&state).await;
        tick(&state).await;

        assert_eq!(
            launches(&state, NODE, "wrap-").await,
            0,
            "no paid run was started"
        );
        let (branch, asked) = parked_and_asked(&state).await;
        assert_eq!(branch, "parked");
        assert_eq!(asked.len(), 1, "the owner is told once: {asked:?}");
        assert!(asked[0].to_lowercase().contains("budget"), "{:?}", asked[0]);
    }

    #[tokio::test]
    async fn a_dead_node_is_not_relaunched_past_the_budget() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(52)).await;
        seed_run(&state, 52, "interrupted").await;
        seed_launch(&state, NODE).await;
        exhaust_budget(&state, 52).await;

        tick(&state).await;
        tick(&state).await;

        assert_eq!(
            launches(&state, NODE, "died-").await,
            0,
            "no paid run was started"
        );
        let (branch, asked) = parked_and_asked(&state).await;
        assert_eq!(branch, "parked");
        assert_eq!(asked.len(), 1, "the owner is told once: {asked:?}");
        assert!(asked[0].to_lowercase().contains("budget"), "{:?}", asked[0]);
    }

    /// A budget that cannot be read is no limit: no park, no question, nothing spent; the next tick
    /// relaunches once it reads.
    #[tokio::test]
    async fn an_unreadable_budget_is_retried_on_the_next_tick_and_parks_nothing() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(53)).await;
        seed_run(&state, 53, "interrupted").await;
        seed_launch(&state, NODE).await;
        sqlx::query("ALTER TABLE tree_budgets RENAME TO tree_budgets_away")
            .execute(&state.pool)
            .await
            .unwrap();

        tick(&state).await;
        tick(&state).await;

        assert_eq!(all_launches(&state, NODE).await, 0, "nothing was spent");
        let (branch, asked) = parked_and_asked(&state).await;
        assert_eq!(branch, "building", "not parked: {asked:?}");
        assert!(asked.is_empty(), "nobody is asked: {asked:?}");

        sqlx::query("ALTER TABLE tree_budgets_away RENAME TO tree_budgets")
            .execute(&state.pool)
            .await
            .unwrap();
        tick(&state).await;

        assert_eq!(launches(&state, NODE, "orphan-dead-").await, 1, "retried");
        let (branch, asked) = parked_and_asked(&state).await;
        assert_eq!(branch, "building", "{asked:?}");
    }

    /// A real limit parks, and the question carries the spend and the estimate of the rest.
    #[tokio::test]
    async fn a_real_limit_parks_with_the_spend_and_the_estimate_in_the_question() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(54)).await;
        seed_run(&state, 54, "interrupted").await;
        seed_launch(&state, NODE).await;
        exhaust_budget(&state, 54).await;
        // One more open node of the tree, so there is a rest to estimate.
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, created_at, updated_at) \
             VALUES ('wrap-open', 'wrap-root', 1, 'leaf', 't', 'g', 'planned', ?, ?)",
        )
        .bind(CREATED)
        .bind(CREATED)
        .execute(&state.pool)
        .await
        .unwrap();

        tick(&state).await;

        let (branch, asked) = parked_and_asked(&state).await;
        assert_eq!(branch, "parked");
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert!(
            asked[0].contains("spent $5.00 of the $1.00 limit"),
            "{:?}",
            asked[0]
        );
        assert!(asked[0].contains("estimated $"), "{:?}", asked[0]);
        assert!(asked[0].contains("node(s) still open"), "{:?}", asked[0]);
    }

    // ---- the boot race -----------------------------------------------------------------------------

    #[tokio::test]
    async fn a_sweep_racing_a_boot_relaunch_shares_its_key() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(55)).await;
        seed_run(&state, 55, "interrupted").await;
        seed_launch(&state, NODE).await;

        let key = super::super::relaunch::successor_key(&state.pool, NODE, "55", "resume-55")
            .await
            .unwrap();
        node_run::apply(&state.pool, NODE, "launch", &key, "56")
            .await
            .unwrap();
        wrap_node(&state, NODE, JOB, Some("55".to_owned()), None)
            .await
            .unwrap();

        assert_eq!(launches(&state, NODE, "died-55").await, 0);
        assert_eq!(all_launches(&state, NODE).await, 1);
    }

    #[tokio::test]
    async fn a_boot_relaunch_racing_a_sweep_shares_its_key() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(56)).await;
        seed_run(&state, 56, "interrupted").await;
        seed_launch(&state, NODE).await;

        let key = super::super::relaunch::successor_key(&state.pool, NODE, "56", "died-56")
            .await
            .unwrap();
        node_run::apply(&state.pool, NODE, "launch", &key, "57")
            .await
            .unwrap();
        let boot = crate::tree_job::store::Resumed {
            jobs: vec![JOB.to_owned()],
            ..Default::default()
        };
        open::relaunch_resumed(&state, &boot).await;

        assert_eq!(launches(&state, NODE, "resume-56").await, 0);
        assert_eq!(all_launches(&state, NODE).await, 1);
    }

    /// `tick` acts on a snapshot, so a node `relaunch_resumed` started in between (keys `died-<run>`
    /// and `resume-<run>` differ, no shared lock) would be relaunched twice, orphaning a paid run.
    /// Replayed by handing `wrap_node` the run id it listed before.
    #[tokio::test]
    async fn a_dead_node_at_boot_is_relaunched_once() {
        // The boot relaunch wins, then a sweep that listed the node earlier acts on the old run.
        let stale = state().await;
        seed_node(&stale, Some("building"), "open", NODE, Some(53)).await;
        seed_run(&stale, 53, "interrupted").await;
        seed_launch(&stale, NODE).await;
        let boot = crate::tree_job::store::Resumed {
            jobs: vec![JOB.to_owned()],
            ..Default::default()
        };
        open::relaunch_resumed(&stale, &boot).await;
        let listed_before = Some("53".to_owned());
        wrap_node(&stale, NODE, JOB, listed_before, None)
            .await
            .unwrap();
        assert_eq!(
            all_launches(&stale, NODE).await,
            1,
            "boot first, then the stale sweep"
        );

        // The sweep wins, then the boot relaunch looks again: it reads the node afresh.
        let fresh = state().await;
        seed_node(&fresh, Some("building"), "open", NODE, Some(54)).await;
        seed_run(&fresh, 54, "interrupted").await;
        seed_launch(&fresh, NODE).await;
        tick(&fresh).await;
        // The run the sweep started is live, whatever the stub runner does with it next.
        sqlx::query(
            "UPDATE runs SET status = 'running' \
             WHERE id = (SELECT CAST(run_id AS INTEGER) FROM work_nodes WHERE id = ?)",
        )
        .bind(NODE)
        .execute(&fresh.pool)
        .await
        .unwrap();
        open::relaunch_resumed(&fresh, &boot).await;
        assert_eq!(
            all_launches(&fresh, NODE).await,
            1,
            "sweep first, then boot"
        );
    }

    /// Every `launch` transition of the node, whatever its key.
    async fn all_launches(state: &AppState, node_id: &str) -> i64 {
        launches(state, node_id, "").await
    }

    // ---- links that count, and links that do not -------------------------------------------------

    /// An earlier relaunch of the node under `key`, as `store::launch_recovering` leaves one: the
    /// stored launch (whose `seq` orders it) and its `launch` transition.
    async fn prior_link(state: &AppState, node_id: &str, key: &str) {
        open::save_launch(
            &state.pool,
            &StoredLaunch {
                node_id: node_id.to_owned(),
                key: key.to_owned(),
                prompt: "original prompt".to_owned(),
                project_id: None,
                cwd: None,
                mode: "shadow".to_owned(),
            },
        )
        .await
        .unwrap();
        node_run::apply(&state.pool, node_id, "launch", key, "99")
            .await
            .unwrap();
    }

    /// `count` earlier links of one chain, `<prefix>-1` to `<prefix>-<count>`.
    async fn chain_links(state: &AppState, node_id: &str, prefix: &str, count: i64) {
        for n in 1..=count {
            prior_link(state, node_id, &format!("{prefix}-{n}")).await;
        }
    }

    /// The last line of a `claude -p` run the API refused with a 429, as the runner stores it.
    const RATE_LIMITED_STDOUT: &str = r#"{"type":"result","subtype":"success","is_error":true,"terminal_reason":"api_error","api_error_status":429,"result":"API Error: 429"}"#;

    /// A run that ended `failed` on a 429, `ago` before now.
    async fn seed_rate_limited_run(state: &AppState, id: i64, ago: chrono::Duration) {
        let ended = (chrono::Utc::now() - ago).to_rfc3339();
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, stdout, created_at, completed_at) \
             VALUES (?, 'original prompt', 'failed', ?, ?, ?)",
        )
        .bind(id)
        .bind(RATE_LIMITED_STDOUT)
        .bind(CREATED)
        .bind(&ended)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    /// The questions of the node's open decisions.
    async fn open_questions(state: &AppState, node_id: &str) -> Vec<String> {
        sqlx::query_scalar("SELECT question FROM decisions WHERE node_id = ? AND status = ?")
            .bind(node_id)
            .bind(decisions::STATUS_OPEN)
            .fetch_all(&state.pool)
            .await
            .unwrap()
    }

    /// A 429 is not a death of the node's work: its relaunch spends no died cap, so a node whose
    /// died cap is spent is still started again.
    #[tokio::test]
    async fn a_rate_limited_death_is_relaunched_without_spending_the_died_cap() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(61)).await;
        seed_launch(&state, NODE).await;
        chain_links(&state, NODE, "died-old", retry_cap(Kind::Died)).await;
        seed_rate_limited_run(&state, 61, chrono::Duration::hours(2)).await;

        tick(&state).await;

        assert_eq!(
            launches(&state, NODE, "died-").await,
            retry_cap(Kind::Died),
            "no died link spent"
        );
        assert_eq!(
            all_launches(&state, NODE).await,
            retry_cap(Kind::Died) + 1,
            "one new launch"
        );
        let (branch, asked) = parked_and_asked(&state).await;
        assert_eq!(branch, "building", "not parked: {asked:?}");
        assert!(asked.is_empty(), "{asked:?}");
    }

    /// A hang the watchdog ended is not a real death: its relaunch is a `watchdog-` link, so a node
    /// whose died cap is spent is still started again.
    #[tokio::test]
    async fn a_watchdog_death_is_relaunched_without_spending_the_died_cap() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(63)).await;
        seed_launch(&state, NODE).await;
        chain_links(&state, NODE, "died-old", retry_cap(Kind::Died)).await;
        seed_run(&state, 63, "interrupted").await;
        sqlx::query(
            "INSERT INTO tree_transitions (node_id, transition, key, result, created_at) \
             VALUES (?, 'watchdog_end', '63', NULL, ?)",
        )
        .bind(NODE)
        .bind(CREATED)
        .execute(&state.pool)
        .await
        .unwrap();

        tick(&state).await;

        assert_eq!(
            launches(&state, NODE, "died-").await,
            retry_cap(Kind::Died),
            "no died link spent"
        );
        assert_eq!(launches(&state, NODE, "watchdog-").await, 1);
        let (branch, asked) = parked_and_asked(&state).await;
        assert_eq!(branch, "building", "not parked: {asked:?}");
    }

    /// The same death without the watchdog's mark is a real one and spends the died cap.
    #[tokio::test]
    async fn the_same_death_without_the_watchdogs_mark_spends_the_died_cap() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(64)).await;
        seed_launch(&state, NODE).await;
        seed_run(&state, 64, "interrupted").await;

        tick(&state).await;

        assert_eq!(launches(&state, NODE, "died-").await, 1);
        assert_eq!(launches(&state, NODE, "watchdog-").await, 0);
    }

    /// A rate limit lasts a while: the relaunch waits a backoff after the run ended, so the sweep
    /// does not hammer a limit that has not lifted.
    #[tokio::test]
    async fn a_rate_limited_death_waits_for_its_backoff_before_the_relaunch() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(62)).await;
        seed_launch(&state, NODE).await;
        seed_rate_limited_run(&state, 62, chrono::Duration::seconds(1)).await;

        tick(&state).await;
        assert_eq!(
            all_launches(&state, NODE).await,
            0,
            "still inside the backoff"
        );

        sqlx::query("UPDATE runs SET completed_at = ? WHERE id = 62")
            .bind((chrono::Utc::now() - chrono::Duration::minutes(10)).to_rfc3339())
            .execute(&state.pool)
            .await
            .unwrap();
        tick(&state).await;

        assert_eq!(
            all_launches(&state, NODE).await,
            1,
            "relaunched once it passed"
        );
        assert_eq!(launches(&state, NODE, "died-").await, 0);
    }

    /// A run that ended `failed` on the weekly limit at `ended`, whose message says it resets at
    /// `reset` (to the minute, in UTC).
    async fn seed_weekly_limit_run(
        state: &AppState,
        id: i64,
        ended: chrono::DateTime<chrono::Utc>,
        reset: chrono::DateTime<chrono::Utc>,
    ) {
        let message = format!(
            "You've hit your weekly limit · resets {} (UTC)",
            reset.format("%I:%M%P")
        );
        let stdout = serde_json::json!({
            "type": "result", "subtype": "success", "is_error": true,
            "terminal_reason": "api_error", "api_error_status": 429, "result": message,
        })
        .to_string();
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, stdout, created_at, completed_at) \
             VALUES (?, 'original prompt', 'failed', ?, ?, ?)",
        )
        .bind(id)
        .bind(stdout)
        .bind(CREATED)
        .bind(ended.to_rfc3339())
        .execute(&state.pool)
        .await
        .unwrap();
    }

    /// The weekly limit pauses the node until the reset it names: no relaunch before, nothing
    /// spent, nobody asked.
    #[tokio::test]
    async fn a_weekly_limit_death_waits_for_the_reset_and_asks_nobody() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(66)).await;
        seed_launch(&state, NODE).await;
        let now = chrono::Utc::now();
        let (ended, reset) = (
            now - chrono::Duration::hours(1),
            now + chrono::Duration::hours(3),
        );
        seed_weekly_limit_run(&state, 66, ended, reset).await;

        // Many ticks, far past the transient chain's backoffs: still paused.
        for _ in 0..3 {
            tick(&state).await;
        }

        assert_eq!(
            all_launches(&state, NODE).await,
            0,
            "paused until the reset"
        );
        let (branch, asked) = parked_and_asked(&state).await;
        assert_eq!(branch, "building", "{asked:?}");
        assert!(asked.is_empty(), "{asked:?}");
        assert!(quota_resume_at(&state.pool, "66").await.unwrap().is_some());
    }

    /// Once the reset has passed the node starts again by itself, and the relaunch spends none of
    /// the died or transient allowances, however many were spent before.
    #[tokio::test]
    async fn after_the_reset_the_node_resumes_without_spending_attempts() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(67)).await;
        seed_launch(&state, NODE).await;
        chain_links(&state, NODE, "died-old", retry_cap(Kind::Died)).await;
        for n in 0..16 {
            prior_link(&state, NODE, &format!("transient-old-{n}")).await;
        }
        let now = chrono::Utc::now();
        let (ended, reset) = (
            now - chrono::Duration::hours(5),
            now - chrono::Duration::hours(4),
        );
        seed_weekly_limit_run(&state, 67, ended, reset).await;

        tick(&state).await;

        assert_eq!(launches(&state, NODE, "quota-").await, 1, "resumed once");
        assert_eq!(launches(&state, NODE, "died-").await, retry_cap(Kind::Died));
        assert_eq!(launches(&state, NODE, "transient-").await, 16);
        let (branch, asked) = parked_and_asked(&state).await;
        assert_eq!(branch, "building", "{asked:?}");
        assert!(asked.is_empty(), "{asked:?}");
        let resume = quota_resume_at(&state.pool, "67").await.unwrap().unwrap();
        assert!(resume < now);
    }

    /// Backdates every stored launch of the node under `prefix` to `ago` before now.
    async fn age_links(state: &AppState, node_id: &str, prefix: &str, ago: chrono::Duration) {
        sqlx::query("UPDATE tree_launches SET created_at = ? WHERE node_id = ? AND key LIKE ?")
            .bind((chrono::Utc::now() - ago).to_rfc3339())
            .bind(node_id)
            .bind(format!("{prefix}%"))
            .execute(&state.pool)
            .await
            .unwrap();
    }

    /// A node whose weekly-limit reset has passed, so the quota relaunch is due.
    async fn seed_quota_due(state: &AppState, run_id: i64) {
        seed_node(state, Some("building"), "open", NODE, Some(run_id)).await;
        seed_launch(state, NODE).await;
        let now = chrono::Utc::now();
        seed_weekly_limit_run(
            state,
            run_id,
            now - chrono::Duration::hours(5),
            now - chrono::Duration::hours(4),
        )
        .await;
    }

    /// The quota chain is bounded: six links since the owner's last answer; the 7th parks and asks.
    #[tokio::test]
    async fn quota_chain_parks_after_six_links() {
        let state = state().await;
        seed_quota_due(&state, 70).await;
        chain_links(&state, NODE, "quota-old", 6).await;
        age_links(&state, NODE, "quota-old", chrono::Duration::hours(2)).await;

        tick(&state).await;
        tick(&state).await;

        assert_eq!(launches(&state, NODE, "quota-").await, 6, "no 7th link");
        let (branch, asked) = parked_and_asked(&state).await;
        assert_eq!(branch, "parked");
        assert_eq!(asked.len(), 1, "asked once: {asked:?}");
    }

    /// Quota relaunches are spaced at least 15 minutes apart: a link newer than that defers.
    #[tokio::test]
    async fn quota_relaunch_waits_15_minutes() {
        let state = state().await;
        seed_quota_due(&state, 71).await;
        prior_link(&state, NODE, "quota-old-1").await;
        age_links(&state, NODE, "quota-old", chrono::Duration::minutes(5)).await;

        tick(&state).await;

        assert_eq!(launches(&state, NODE, "quota-").await, 1, "deferred");

        age_links(&state, NODE, "quota-old", chrono::Duration::minutes(20)).await;
        tick(&state).await;

        assert_eq!(
            launches(&state, NODE, "quota-").await,
            2,
            "due after 20 min"
        );
    }

    /// While the account-wide limit pause stands, no quota relaunch happens and no link is counted.
    ///
    /// The hold is provided by `limit_brake::gate` in `runs/create.rs`, which refuses the run before
    /// anything is claimed.
    #[tokio::test]
    async fn quota_relaunch_held_while_paused() {
        let state = state().await;
        seed_quota_due(&state, 72).await;
        crate::execution::runs::limit_brake::record_pause(
            &state.pool,
            chrono::Utc::now() + chrono::Duration::minutes(30),
        )
        .await
        .unwrap();

        tick(&state).await;
        tick(&state).await;

        assert_eq!(all_launches(&state, NODE).await, 0, "held, no link");
        assert_eq!(launches(&state, NODE, "quota-").await, 0, "no quota link");
        let (branch, asked) = parked_and_asked(&state).await;
        assert_eq!(branch, "building", "{asked:?}");
        assert!(asked.is_empty(), "{asked:?}");
    }

    /// A weekly limit whose message names no reset is re-checked an hour after the run ended.
    #[tokio::test]
    async fn a_weekly_limit_without_a_reset_time_waits_an_hour() {
        let state = state().await;
        let stdout =
            r#"{"type":"result","is_error":true,"result":"You've hit your weekly limit."}"#;
        let ended = chrono::Utc::now() - chrono::Duration::minutes(10);
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, stdout, created_at, completed_at) \
             VALUES (68, 'p', 'failed', ?, ?, ?)",
        )
        .bind(stdout)
        .bind(CREATED)
        .bind(ended.to_rfc3339())
        .execute(&state.pool)
        .await
        .unwrap();

        let resume = quota_resume_at(&state.pool, "68").await.unwrap().unwrap();
        assert_eq!(resume, ended + chrono::Duration::hours(1));
        assert!(quota_resume_at(&state.pool, "999").await.unwrap().is_none());
    }

    /// Still bounded: a node that keeps dying on the limit is parked with a question at last.
    #[tokio::test]
    async fn rate_limited_deaths_past_their_own_cap_park_the_branch_with_a_question() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(63)).await;
        seed_launch(&state, NODE).await;
        for n in 0..16 {
            prior_link(&state, NODE, &format!("transient-old-{n}")).await;
        }
        seed_rate_limited_run(&state, 63, chrono::Duration::hours(2)).await;

        tick(&state).await;
        tick(&state).await;

        assert_eq!(all_launches(&state, NODE).await, 16, "nothing new started");
        let (branch, asked) = parked_and_asked(&state).await;
        assert_eq!(branch, "parked");
        assert_eq!(asked.len(), 1, "asked once: {asked:?}");
        assert!(
            asked[0].to_lowercase().contains("api error"),
            "{:?}",
            asked[0]
        );
    }

    /// Stores the decision `d-answered` of `NODE` as answered by `origin` (`None`: it is gone, no
    /// row at all) and its `decision-` launch, the one `relaunch_after_answer` leaves.
    async fn answered_launch(state: &AppState, status: &str, origin: Option<&str>) {
        if let Some(origin) = origin {
            sqlx::query(
                "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status)
                 VALUES ('d-answered', NULL, ?, 'q', 'x', ?, '2026-11-24T10:00:00+00:00', ?)",
            )
            .bind(NODE)
            .bind(origin)
            .bind(status)
            .execute(&state.pool)
            .await
            .unwrap();
        }
        prior_link(state, NODE, "decision-d-answered").await;
    }

    /// The owner's answer is a fresh allowance: died links before the `decision-` launch do not
    /// count, so the node is not parked again at its first death.
    #[tokio::test]
    async fn an_answer_after_a_died_cap_park_gives_a_fresh_died_allowance() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(64)).await;
        seed_launch(&state, NODE).await;
        chain_links(&state, NODE, "died-old", retry_cap(Kind::Died)).await;
        answered_launch(&state, "answered", Some("owner")).await;
        seed_run(&state, 64, "interrupted").await;

        tick(&state).await;

        assert_eq!(launches(&state, NODE, "died-64").await, 1);
        let (branch, asked) = parked_and_asked(&state).await;
        assert_eq!(branch, "building", "not parked again: {asked:?}");
    }

    #[tokio::test]
    async fn an_answer_after_a_wrap_cap_park_gives_a_fresh_wrap_allowance() {
        let state = state().await;
        seed_node(&state, Some("building"), "open", NODE, Some(65)).await;
        seed_launch(&state, NODE).await;
        chain_links(&state, NODE, "wrap-old", retry_cap(Kind::Wrapped)).await;
        answered_launch(&state, "answered", Some("shell")).await;
        seed_run(&state, 65, "interrupted").await;
        report(&state, NODE, 65, "handoff").await;

        tick(&state).await;

        assert_eq!(launches(&state, NODE, "wrap-65").await, 1);
        let (branch, asked) = parked_and_asked(&state).await;
        assert_eq!(branch, "building", "not parked again: {asked:?}");
    }

    /// A `decision-` launch of a decision nobody answered by hand (answered automatically, stale
    /// or deleted) is no fresh allowance: the died links before it still count.
    #[tokio::test]
    async fn a_decision_nobody_answered_by_hand_keeps_the_died_links_counting() {
        for (status, origin) in [
            ("answered", Some("auto")),
            ("answered", Some("driver")),
            ("obsolete", Some("owner")),
            ("answered", None),
        ] {
            let state = state().await;
            seed_node(&state, Some("building"), "open", NODE, Some(64)).await;
            seed_launch(&state, NODE).await;
            chain_links(&state, NODE, "died-old", retry_cap(Kind::Died)).await;
            // The diagnose runs were spent too, so the capped chain parks instead of diagnosing.
            // They precede the `decision-` launch: that launch must not give them back either.
            chain_links(&state, NODE, "rescue-old", RESCUES).await;
            answered_launch(&state, status, origin).await;
            seed_run(&state, 64, "interrupted").await;

            tick(&state).await;

            assert_eq!(
                launches(&state, NODE, "died-64").await,
                0,
                "{status} {origin:?}"
            );
            let (branch, _) = parked_and_asked(&state).await;
            assert_eq!(branch, "parked", "{status} {origin:?}");
        }
    }

    #[tokio::test]
    async fn a_decision_nobody_answered_by_hand_keeps_the_wrap_links_counting() {
        for (status, origin) in [("answered", Some("auto")), ("obsolete", Some("owner"))] {
            let state = state().await;
            seed_node(&state, Some("building"), "open", NODE, Some(65)).await;
            seed_launch(&state, NODE).await;
            chain_links(&state, NODE, "wrap-old", retry_cap(Kind::Wrapped)).await;
            // The diagnose runs were spent too, so the capped chain parks instead of diagnosing.
            chain_links(&state, NODE, "rescue-old", RESCUES).await;
            answered_launch(&state, status, origin).await;
            seed_run(&state, 65, "interrupted").await;
            report(&state, NODE, 65, "handoff").await;

            tick(&state).await;

            assert_eq!(
                launches(&state, NODE, "wrap-65").await,
                0,
                "{status} {origin:?}"
            );
            let (branch, _) = parked_and_asked(&state).await;
            assert_eq!(branch, "parked", "{status} {origin:?}");
        }
    }

    /// A root that tops no branch has nothing to park, but its chain stopping must still reach the
    /// owner as a question, not only a feed line.
    #[tokio::test]
    async fn a_root_without_a_branch_past_its_died_cap_asks_the_owner() {
        let state = state().await;
        seed_node(&state, None, "open", "wrap-root", Some(66)).await;
        seed_run(&state, 66, "interrupted").await;
        seed_launch(&state, "wrap-root").await;
        chain_links(&state, "wrap-root", "died-old", retry_cap(Kind::Died)).await;
        chain_links(&state, "wrap-root", "rescue-old", RESCUES).await;

        tick(&state).await;
        tick(&state).await;

        assert_eq!(launches(&state, "wrap-root", "died-66").await, 0);
        let asked = open_questions(&state, "wrap-root").await;
        assert_eq!(asked.len(), 1, "asked once: {asked:?}");
        let job = store::load(&state.pool, JOB).await.unwrap().unwrap();
        assert!(
            job.manifest.extra.contains_key("root_park"),
            "the root waits on the decision"
        );
    }
}
