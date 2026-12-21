//! A tip whose gate measured nothing is retried on a time ladder, never left idle.
//!
//! `unmeasured_runs` counts the gates of `last_attempted_sha` that ended without a verdict (a
//! timeout, an infra error, a launch that could not even submit). The first one earns an immediate
//! re-gate; every later one waits the next rung of the tree driver's schedule
//! (`tree_job::postgate_backoff`: 1, 5, 15, 30, then 60 minutes, the last repeating), measured from
//! the moment the row was last written, which is when that gate ended. No column holds the due
//! time: `State::idle_secs` is the age of the row. Once the schedule has run out the owner is told
//! once (`tell_owner_once`) and the tip keeps being retried at the top rung, because a push waits
//! for a green head and a silent Idle would block it until some unrelated commit landed.

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use sqlx::SqlitePool;

use super::{POSTGATE_RED_KIND, State};

/// Runs after which the next gate follows at once: one unmeasured run is worth an immediate second
/// try (a timeout on a loaded machine); the ladder starts after it.
const IMMEDIATE_RUNS: i64 = 1;

/// The wait before the gate that follows `runs` unmeasured ones.
pub(super) fn delay_for(runs: i64) -> Duration {
    if runs <= IMMEDIATE_RUNS {
        Duration::ZERO
    } else {
        crate::tree_job::postgate_backoff(runs - IMMEDIATE_RUNS - 1)
    }
}

/// The count of unmeasured runs at which every rung of the schedule has been waited out once.
pub(super) fn exhausted_runs() -> i64 {
    IMMEDIATE_RUNS + 1 + crate::tree_job::POSTGATE_RUNGS
}

impl State {
    /// `tip` was attempted, every gate of it ended without a verdict, and the wait its ladder rung
    /// asks for has passed: the worker gates it again instead of calling it up to date.
    pub fn unmeasured_retry_due(&self, tip: &str) -> bool {
        let waited = u64::try_from(self.idle_secs).unwrap_or(0);
        self.last_attempted_sha.as_deref() == Some(tip)
            && !self.is_green(tip)
            && self.unmeasured_runs >= 1
            && waited >= delay_for(self.unmeasured_runs).as_secs()
    }

    /// `tip` has measured nothing for every rung of the ladder: the owner has to know.
    pub fn unmeasured_exhausted(&self, tip: &str) -> bool {
        self.last_attempted_sha.as_deref() == Some(tip)
            && !self.is_green(tip)
            && self.unmeasured_runs >= exhausted_runs()
    }
}

/// Releases the slot of a gate that could not be launched (the worktree, the submit, a locked
/// database). Nothing was measured, so the tip is on the ladder like an unmeasured run, but it
/// skips the immediate retry: whatever stopped the launch is not likely gone this second.
pub async fn abandon_launch_failed(
    pool: &SqlitePool,
    project_id: &str,
    sha: &str,
) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "UPDATE postgate_state SET \
             running_sha = NULL, running_request_id = NULL, running_started_at = NULL, \
             unmeasured_runs = MAX(unmeasured_runs, ?) + 1, updated_at = CURRENT_TIMESTAMP \
         WHERE project_id = ? AND running_sha = ?",
    )
    .bind(IMMEDIATE_RUNS)
    .bind(project_id)
    .bind(sha)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Whether the stored tip `tip` is due another gate (`State::unmeasured_retry_due`), telling the
/// owner first, once, when its ladder is spent. `None`: no state, nothing to retry.
pub async fn retry_or_tell(pool: &SqlitePool, stored: Option<&State>, tip: &str) -> bool {
    let Some(stored) = stored else {
        return false;
    };
    if stored.unmeasured_exhausted(tip) {
        tell_owner_once(pool, stored, tip).await;
    }
    stored.unmeasured_retry_due(tip)
}

/// The tips the owner was already told about in this process. A restart may tell once more.
static TOLD: LazyLock<Mutex<HashSet<(String, String)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Tells the owner, once per tip, that `state`'s tip has measured nothing for the whole ladder, on
/// the feed line a red uses. Returns whether a line was written. Fail-open: a feed error is logged
/// and the tip is told again on a later tick.
async fn tell_owner_once(pool: &SqlitePool, state: &State, tip: &str) -> bool {
    let key = (state.project_id.clone(), tip.to_owned());
    if TOLD
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(&key)
    {
        return false;
    }
    let short = tip.get(..10).unwrap_or(tip);
    let top = delay_for(state.unmeasured_runs).as_secs() / 60;
    let summary = format!(
        "post-merge gate on {}: {short} has ended {} times without a verdict, so it is not \
         known to be green and a push waits for it. It is not red. The gate keeps retrying it \
         every {top} minutes.",
        state.target, state.unmeasured_runs
    );
    match crate::feed::append(
        pool,
        Some(state.project_id.as_str()),
        POSTGATE_RED_KIND,
        &summary,
        None,
        None,
    )
    .await
    {
        Ok(_) => {
            TOLD.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key);
            true
        }
        Err(error) => {
            tracing::warn!(%error, "postgate: cannot tell the owner a tip measures nothing");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;

    /// Ages the row of `p` by `secs`, as if its last gate had ended that long ago.
    async fn age(pool: &SqlitePool, secs: i64) {
        sqlx::query(
            "UPDATE postgate_state SET updated_at = datetime('now', '-' || ? || ' seconds') \
             WHERE project_id = 'p'",
        )
        .bind(secs)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn run_unmeasured(pool: &SqlitePool, sha: &str) {
        assert!(start(pool, "p", "master", sha, Some(1)).await.unwrap());
        assert!(abandon_unmeasured(pool, "p", sha).await.unwrap());
    }

    #[tokio::test]
    async fn after_two_unmeasured_runs_the_tip_is_gated_again_once_the_rung_has_passed() {
        let pool = crate::testdb::fresh_pool().await;
        run_unmeasured(&pool, "a1").await;
        run_unmeasured(&pool, "a1").await;
        let s = load(&pool, "p").await.unwrap().unwrap();
        assert_eq!(s.unmeasured_runs, 2);
        assert!(!s.unmeasured_retry_due("a1"), "the first rung is a minute");

        age(&pool, 61).await;
        let s = load(&pool, "p").await.unwrap().unwrap();
        assert!(s.unmeasured_retry_due("a1"));
        assert!(!s.unmeasured_retry_due("b2"), "only the attempted tip");

        // The third run waits the second rung: five minutes.
        run_unmeasured(&pool, "a1").await;
        age(&pool, 61).await;
        let s = load(&pool, "p").await.unwrap().unwrap();
        assert!(!s.unmeasured_retry_due("a1"));
        age(&pool, 301).await;
        assert!(
            load(&pool, "p")
                .await
                .unwrap()
                .unwrap()
                .unmeasured_retry_due("a1")
        );
    }

    #[tokio::test]
    async fn a_launch_failure_is_retried_after_the_first_rung() {
        let pool = crate::testdb::fresh_pool().await;
        assert!(start(&pool, "p", "master", "a1", None).await.unwrap());
        assert!(abandon_launch_failed(&pool, "p", "a1").await.unwrap());
        let s = load(&pool, "p").await.unwrap().unwrap();
        assert_eq!(s.running_sha, None);
        assert!(!s.unmeasured_retry_due("a1"), "not at once");
        age(&pool, 61).await;
        assert!(
            load(&pool, "p")
                .await
                .unwrap()
                .unwrap()
                .unmeasured_retry_due("a1")
        );
    }

    #[tokio::test]
    async fn the_owner_is_told_once_when_the_ladder_is_spent_and_the_top_rung_keeps_retrying() {
        let pool = crate::testdb::fresh_pool().await;
        for _ in 0..exhausted_runs() - 1 {
            run_unmeasured(&pool, "ladder-tip").await;
        }
        let s = load(&pool, "p").await.unwrap().unwrap();
        assert!(!s.unmeasured_exhausted("ladder-tip"), "one rung left");
        run_unmeasured(&pool, "ladder-tip").await;
        let s = load(&pool, "p").await.unwrap().unwrap();
        assert!(s.unmeasured_exhausted("ladder-tip"));

        assert!(tell_owner_once(&pool, &s, "ladder-tip").await);
        assert!(!tell_owner_once(&pool, &s, "ladder-tip").await, "once");
        let lines: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM feed WHERE kind = ?")
            .bind(POSTGATE_RED_KIND)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(lines, 1);

        // Past the ladder the wait stays at the top rung and the tip is still retried.
        age(&pool, 3601).await;
        let s = load(&pool, "p").await.unwrap().unwrap();
        assert!(s.unmeasured_retry_due("ladder-tip"));
    }

    #[tokio::test]
    async fn a_new_tip_supersedes_a_tip_on_the_ladder() {
        let pool = crate::testdb::fresh_pool().await;
        run_unmeasured(&pool, "a1").await;
        run_unmeasured(&pool, "a1").await;
        assert!(start(&pool, "p", "master", "b2", Some(3)).await.unwrap());
        let s = load(&pool, "p").await.unwrap().unwrap();
        assert_eq!(s.unmeasured_runs, 0);
        assert!(!s.unmeasured_retry_due("a1"));
        assert!(!s.unmeasured_exhausted("a1"));
    }
}
