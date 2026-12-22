//! Who may do what while several finish passes of one project overlap (ticket #587).
//!
//! The project claim covers only a pass's decisions: [`holding`] carries it with the pass and
//! [`unclaimed`] gives it back while the pass waits on its trees. What keeps two passes apart on one
//! spec is [`drive_lock`]: held from the launch decision to the closing audit, so a spec never gets
//! a second tree and is never audited twice at once. This module also holds the queue of single-spec
//! requests and the bound on every retry of one spec.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use sqlx::SqlitePool;

use super::finish::{FinishClaim, FinishError, FinishReport, FinishScope, claim_project};
use super::model::SpecStatus;
use super::store;
use crate::backoff_store::{self, KIND_SPEC_RESUME};
use crate::state::AppState;

/// How often a pass that gave its claim back looks for it again.
const RECLAIM_EVERY: Duration = Duration::from_millis(20);
/// Failures of one streak, one per backoff window, after which the owner is asked.
pub(super) const RESUME_ATTEMPTS: u32 = 8;
/// A queued request that keeps failing is dropped after this long.
const QUEUED_CEILING_HOURS: i64 = 24;

tokio::task_local! {
    static CLAIM: RefCell<Option<FinishClaim>>;
}

/// Runs a pass that owns `claim`; the claim is free once the pass ends.
pub(super) async fn holding<F: Future>(claim: FinishClaim, pass: F) -> F::Output {
    CLAIM.scope(RefCell::new(Some(claim)), pass).await
}

/// Awaits `wait` without the project claim, then takes the claim again before returning. Outside
/// [`holding`] it only awaits.
pub(super) async fn unclaimed<F: Future>(wait: F) -> F::Output {
    let held = CLAIM
        .try_with(|slot| slot.borrow_mut().take())
        .ok()
        .flatten();
    let Some(claim) = held else {
        return wait.await;
    };
    let project_id = claim.project_id().to_owned();
    drop(claim);
    let output = wait.await;
    let claim = loop {
        if let Some(claim) = claim_project(&project_id) {
            break claim;
        }
        tokio::time::sleep(RECLAIM_EVERY).await;
    };
    // The slot exists: the claim was just taken from it.
    let _ = CLAIM.try_with(|slot| *slot.borrow_mut() = Some(claim));
    output
}

/// A database (by the identity of its pool's options) and a spec or project in it.
type Key = (usize, String);

fn key(pool: &SqlitePool, id: &str) -> Key {
    (Arc::as_ptr(&pool.connect_options()) as usize, id.to_owned())
}

static DRIVES: Mutex<BTreeMap<Key, Arc<tokio::sync::Mutex<()>>>> = Mutex::new(BTreeMap::new());

fn drive_of(pool: &SqlitePool, spec_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    DRIVES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(key(pool, spec_id))
        .or_default()
        .clone()
}

/// The right to drive one spec. The flag says another pass held it and this one had to wait.
pub(super) async fn drive_lock(
    pool: &SqlitePool,
    spec_id: &str,
) -> (tokio::sync::OwnedMutexGuard<()>, bool) {
    let drive = drive_of(pool, spec_id);
    match drive.clone().try_lock_owned() {
        Ok(guard) => (guard, false),
        Err(_) => (drive.lock_owned().await, true),
    }
}

/// Whether a pass is driving the spec right now.
pub(super) fn driven(pool: &SqlitePool, spec_id: &str) -> bool {
    drive_of(pool, spec_id).try_lock().is_err()
}

static IN_FLIGHT: Mutex<BTreeSet<Key>> = Mutex::new(BTreeSet::new());

/// Marks a pass the sweeper must not start again while it lives, claimed or waiting.
pub(super) struct InFlight(Key);

impl Drop for InFlight {
    fn drop(&mut self) {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
    }
}

fn mark(key: Key) -> Option<InFlight> {
    let fresh = IN_FLIGHT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key.clone());
    // `then`, not `then_some`: an unused `InFlight` would unmark the pass that holds the key.
    fresh.then(|| InFlight(key))
}

/// `None` while a whole-project pass started for this intent is under way. A renewed intent has a
/// new `created_at` and starts a pass of its own.
pub(super) fn whole_pass(
    pool: &SqlitePool,
    project_id: &str,
    created_at: &str,
) -> Option<InFlight> {
    mark(key(pool, &format!("project:{project_id}:{created_at}")))
}

/// `None` while a single-spec pass of the spec is under way.
pub(super) fn spec_pass(pool: &SqlitePool, spec_id: &str) -> Option<InFlight> {
    mark(key(pool, &format!("spec:{spec_id}")))
}

/// Counts one transient failure to resume the spec's tree and says whether it is now persistent.
/// A failure inside the current backoff window is not counted again, so a burst of requests cannot
/// spend the attempts at once.
pub(super) async fn resume_failed(pool: &SqlitePool, spec_id: &str) -> bool {
    let now = chrono::Utc::now();
    let previous = match backoff_store::get(pool, KIND_SPEC_RESUME, spec_id).await {
        Ok(previous) => previous,
        Err(error) => {
            tracing::warn!(%error, %spec_id, "could not read the resume backoff");
            return false;
        }
    };
    if previous.is_some_and(|state| state.backing_off(now)) {
        return false;
    }
    let attempts = previous.map_or(0, |state| state.attempts) + 1;
    if attempts >= RESUME_ATTEMPTS {
        resume_ok(pool, spec_id).await;
        return true;
    }
    let minutes = (1_i64 << (attempts - 1).min(6)).min(60);
    let next = now + chrono::Duration::minutes(minutes);
    if let Err(error) =
        backoff_store::record_failure(pool, KIND_SPEC_RESUME, spec_id, attempts, next).await
    {
        tracing::warn!(%error, %spec_id, "could not record the resume backoff");
    }
    false
}

/// The backoff key of the failures [`give_up`] counts, apart from the resume streak.
pub(super) fn error_key(spec_id: &str) -> String {
    format!("error:{spec_id}")
}

/// Counts one failure that holds the spec for a later pass: an error while preparing or driving it,
/// a refused launch. Counted like [`resume_failed`]; once the attempts are spent the spec goes to
/// the owner with `reason` and this answers true.
pub(super) async fn give_up(pool: &SqlitePool, spec_id: &str, reason: &str) -> bool {
    give_up_on(pool, &error_key(spec_id), spec_id, reason).await
}

/// The backoff key of the post-tree audits that could not read the database. Apart from
/// [`error_key`] because a tree launch ends that streak ([`recovered`]), and a tree may be launched
/// before each of these.
pub(super) fn busy_audit_key(spec_id: &str) -> String {
    format!("audit-busy:{spec_id}")
}

/// [`give_up`] for an audit that hit a busy database, on a streak only [`audited`] ends.
pub(super) async fn give_up_busy_audit(pool: &SqlitePool, spec_id: &str, reason: &str) -> bool {
    give_up_on(pool, &busy_audit_key(spec_id), spec_id, reason).await
}

/// Ends the streak [`give_up_busy_audit`] counts: an audit completed.
pub(super) async fn audited(pool: &SqlitePool, spec_id: &str) {
    resume_ok(pool, &busy_audit_key(spec_id)).await;
}

async fn give_up_on(pool: &SqlitePool, streak: &str, spec_id: &str, reason: &str) -> bool {
    if !resume_failed(pool, streak).await {
        return false;
    }
    let reason = format!("still failing after {RESUME_ATTEMPTS} tries: {reason}");
    match store::set_status(pool, spec_id, SpecStatus::NeedsOwner, Some(&reason)).await {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%error, %spec_id, "could not hand a failing spec to the owner");
            false
        }
    }
}

/// The backoff key of the post-tree audits that could not measure verify. Apart from [`error_key`]
/// because a tree launch ends that streak ([`recovered`]), and each hold launches another tree.
pub(super) fn unmeasured_key(spec_id: &str) -> String {
    format!("audit-unmeasured:{spec_id}")
}

/// Counts one post-tree audit that could not measure; once [`RESUME_ATTEMPTS`] trees ended that way
/// the spec goes to the owner and this answers true.
pub(super) async fn give_up_unmeasured(pool: &SqlitePool, spec_id: &str) -> bool {
    if !resume_failed(pool, &unmeasured_key(spec_id)).await {
        return false;
    }
    let reason = format!("audit could not measure verify after {RESUME_ATTEMPTS} trees");
    match store::set_status(pool, spec_id, SpecStatus::NeedsOwner, Some(&reason)).await {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%error, %spec_id, "could not hand an unmeasurable spec to the owner");
            false
        }
    }
}

/// Ends the streak [`give_up_unmeasured`] counts: an audit recorded a verdict.
pub(super) async fn measured(pool: &SqlitePool, spec_id: &str) {
    resume_ok(pool, &unmeasured_key(spec_id)).await;
}

/// The backoff key of the boots that found the spec `audited` with a tree behind it and no next
/// round under way ([`super::auto_resume::resume_stranded`]).
pub(super) fn stranded_key(spec_id: &str) -> String {
    format!("stranded:{spec_id}")
}

/// Ends the streaks [`give_up`] and the stranded-boot count keep.
pub(super) async fn recovered(pool: &SqlitePool, spec_id: &str) {
    resume_ok(pool, &error_key(spec_id)).await;
    resume_ok(pool, &stranded_key(spec_id)).await;
}

/// Ends the streak of resume failures.
pub(super) async fn resume_ok(pool: &SqlitePool, spec_id: &str) {
    if let Err(error) = backoff_store::clear(pool, KIND_SPEC_RESUME, spec_id).await {
        tracing::warn!(%error, %spec_id, "could not clear the resume backoff");
    }
}

/// Persists a single-spec request; asking again renews its `created_at`.
pub(super) async fn queue_spec(
    pool: &SqlitePool,
    spec_id: &str,
    project_id: &str,
    created_at: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO spec_finish_spec_intents (spec_id, project_id, created_at) VALUES (?, ?, ?) \
         ON CONFLICT (spec_id) DO UPDATE SET \
         project_id = excluded.project_id, created_at = excluded.created_at",
    )
    .bind(spec_id)
    .bind(project_id)
    .bind(created_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// Every queued request as `(spec_id, project_id, created_at)`, oldest first.
pub(super) async fn queued_specs(pool: &SqlitePool) -> sqlx::Result<Vec<(String, String, String)>> {
    sqlx::query_as(
        "SELECT spec_id, project_id, created_at FROM spec_finish_spec_intents \
         ORDER BY created_at, spec_id",
    )
    .fetch_all(pool)
    .await
}

/// Drops the queued request a pass served. One renewed since stays, and so does one whose pass held
/// the spec back or failed; a failing one is dropped once it is [`QUEUED_CEILING_HOURS`] old.
pub(super) async fn settle_spec(
    pool: &SqlitePool,
    spec_id: &str,
    created_at: &str,
    result: &Result<FinishReport, FinishError>,
) {
    let served = result.as_ref().is_ok_and(|report| {
        report.deferred.is_empty() && report.retry.is_empty() && report.waiting.is_empty()
    });
    let expired = result.is_err()
        && chrono::DateTime::parse_from_rfc3339(created_at).is_ok_and(|at| {
            chrono::Utc::now() - at.with_timezone(&chrono::Utc)
                > chrono::Duration::hours(QUEUED_CEILING_HOURS)
        });
    if !served && !expired {
        return;
    }
    if let Err(error) =
        sqlx::query("DELETE FROM spec_finish_spec_intents WHERE spec_id = ? AND created_at = ?")
            .bind(spec_id)
            .bind(created_at)
            .execute(pool)
            .await
    {
        tracing::warn!(%error, %spec_id, "could not drop a queued spec finish");
    }
}

/// Starts a single-spec pass for each queued request whose project is free. Returns when every pass
/// it started has ended.
pub(super) async fn sweep_queued<P, Fut>(state: &AppState, pass: P)
where
    P: Fn(AppState, String) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = Result<FinishReport, FinishError>> + Send + 'static,
{
    let queued = match queued_specs(&state.pool).await {
        Ok(queued) => queued,
        Err(error) => {
            tracing::warn!(%error, "could not read the queued spec finishes");
            return;
        }
    };
    let mut passes = tokio::task::JoinSet::new();
    for (spec_id, project_id, created_at) in queued {
        if super::backoff::backing_off(&state.pool, &project_id).await {
            continue;
        }
        if crate::governance::project_pause::project_paused(&state.pool, &project_id)
            .await
            .unwrap_or(true)
        {
            continue;
        }
        let Some(in_flight) = spec_pass(&state.pool, &spec_id) else {
            continue;
        };
        let Some(claim) = claim_project(&project_id) else {
            continue;
        };
        passes.spawn(run_spec(
            state.clone(),
            claim,
            in_flight,
            (spec_id, project_id, created_at),
            pass.clone(),
        ));
    }
    while let Some(ended) = passes.join_next().await {
        if let Err(error) = ended {
            tracing::warn!(%error, "a queued spec finish panicked");
        }
    }
}

/// One single-spec pass under its claim, settling both the project's and the spec's intents.
pub(super) async fn run_spec<P, Fut>(
    state: AppState,
    claim: FinishClaim,
    in_flight: InFlight,
    (spec_id, project_id, created_at): (String, String, String),
    pass: P,
) where
    P: Fn(AppState, String) -> Fut,
    Fut: Future<Output = Result<FinishReport, FinishError>>,
{
    let _in_flight = in_flight;
    holding(claim, async move {
        // A spec removed since it was queued has nothing left to run.
        if matches!(store::get_spec(&state.pool, &spec_id).await, Ok(None)) {
            let nothing = Ok(FinishReport::default());
            settle_spec(&state.pool, &spec_id, &created_at, &nothing).await;
            return;
        }
        let result = pass(state.clone(), spec_id.clone()).await;
        let scope = FinishScope::One {
            spec_id: spec_id.clone(),
        };
        super::finish::settle_intent(&state.pool, &project_id, &created_at, &scope, &result).await;
        settle_spec(&state.pool, &spec_id, &created_at, &result).await;
    })
    .await;
}

#[cfg(test)]
#[path = "gate_tests.rs"]
mod tests;
