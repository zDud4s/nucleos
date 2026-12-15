//! A job's node that died on an account's usage limit: switch to another account now, or park
//! until the earliest reset. Never a blind retry against the same exhausted account.

use super::*;
use crate::accounts::AccountId;
use crate::accounts::choose::{Decision, SessionView};
use crate::accounts::pool::{Holder, PickRequest, PoolState, Repick, exhaust_and_repick};

/// What the reason column says while every account of the job's engine is at its limit.
///
/// One word, because `park` tells the feed only when the reason changes; the resume time is in the detail.
pub(super) const WAIT_ACCOUNT_LIMIT: &str = "account-limit";

/// Added to the earliest reset before the job starts again, so a node does not launch in the
/// second the window opens and meet a provider that has not caught up.
pub(super) const RESUME_MARGIN: chrono::Duration = chrono::Duration::seconds(60);

/// What the pool says about a failed node.
#[derive(Debug, PartialEq)]
pub(super) enum LimitOutcome {
    /// The run did not die on an account limit (or its account is unknown): not ours to judge.
    NotALimit,
    /// The account was marked exhausted and another one has room: run again now, cold, there.
    Switch(AccountId),
    /// Every account is at its limit: the job's brake parks it until `resets_at` plus the margin.
    AllExhausted { resets_at: Option<DateTime<Utc>> },
}

/// The engine a run ran on: the router's `runs.runner`, else the active one.
fn engine_or_active(runner: Option<String>) -> String {
    runner.unwrap_or_else(|| {
        crate::config::models_config_now()
            .active_runner()
            .to_owned()
    })
}

/// The limit a run's stream ended on: the engine's own classification (window and reset as the
/// provider words them), else the normalised `RateLimited` event, which an engine's parser may
/// raise without the provider adapter knowing the wording. The event carries no window, so it is
/// a plain rate-limit mark, or a usage-sized one when it names a reset.
pub(super) fn limit_hit(engine: &str, stdout: &str) -> Option<crate::accounts::provider::LimitHit> {
    use crate::accounts::adapters::RATE_LIMIT_WINDOW;
    if let Some(hit) = crate::accounts::adapters::adapter_for(engine)
        .and_then(|adapter| adapter.classify_failure(stdout, ""))
    {
        return Some(hit);
    }
    crate::engines::fold::rate_limited(engine, stdout).map(|reset_at| {
        crate::accounts::provider::LimitHit {
            window: reset_at.is_none().then(|| RATE_LIMIT_WINDOW.to_owned()),
            resets_at: reset_at,
        }
    })
}

/// Whether a failed node's stream says the account hit a usage limit (on the active engine). Such a
/// node judged nothing, like one that never reached the API, so a sequential node owes a retry,
/// on another account or after the reset.
pub(super) fn failed_on_account_limit(stdout: &str) -> bool {
    let engine = engine_or_active(None);
    crate::accounts::adapters::adapter_for(&engine).is_some()
        && limit_hit(&engine, stdout).is_some()
}

/// A sequential node (the review) is owed a retry after failing: a transient API error, or an
/// account's usage limit.
pub(super) fn failed_on_a_retryable_error(stdout: &str) -> bool {
    crate::execution::runner::failed_on_a_transient_api_error(stdout)
        || failed_on_account_limit(stdout)
}

/// A review owed a retry whose last run died on an account limit: mark the account exhausted and
/// re-pick. `Some(detail)` means every account is out, so the caller parks the job until then;
/// `None` means go now (another account is free, or the failure was no limit).
pub(super) async fn review_retry_parked_on_limit(
    pool: &SqlitePool,
    job: &JobRow,
    now: DateTime<Utc>,
) -> Option<String> {
    let run_id: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM runs WHERE job_id = ? AND stage = 'review' ORDER BY id DESC LIMIT 1",
    )
    .bind(job.id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    match note_limit_of_run(pool, job, run_id?, now).await {
        Ok(LimitOutcome::AllExhausted { resets_at }) => Some(match resets_at {
            Some(at) => format!(
                "its review hit an account usage limit and every account is out; the job resumes \
                 at {}",
                (at + RESUME_MARGIN).to_rfc3339()
            ),
            None => "its review hit an account usage limit and every account is out, with no \
                     known reset"
                .to_owned(),
        }),
        _ => None,
    }
}

/// Reads a failed run's output for an account limit and, when there is one, marks that account
/// exhausted (memory, store and the once-per-window feed row) and re-picks.
pub(super) async fn note_limit_of_run(
    pool: &SqlitePool,
    job: &JobRow,
    run_id: i64,
    now: DateTime<Utc>,
) -> sqlx::Result<LimitOutcome> {
    let row: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT runner, account_id FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_optional(pool)
            .await?;
    let Some((runner, Some(account))) = row else {
        return Ok(LimitOutcome::NotALimit);
    };
    let Some(stdout) = crate::execution::runs::run_output::stdout(pool, run_id).await? else {
        return Ok(LimitOutcome::NotALimit);
    };
    let engine = engine_or_active(runner);
    if crate::accounts::adapters::adapter_for(&engine).is_none() {
        return Ok(LimitOutcome::NotALimit);
    }
    let Some(hit) = limit_hit(&engine, &stdout) else {
        return Ok(LimitOutcome::NotALimit);
    };
    let outcome = exhaust_and_repick(
        pool,
        &PoolState::global(),
        Some(job.project_id.as_str()),
        &AccountId(account),
        &engine,
        &hit,
        &crate::accounts::settings::current(),
        now,
    )
    .await;
    Ok(match outcome {
        Repick::Switch(next) => LimitOutcome::Switch(next),
        Repick::AllExhausted { resets_at } => LimitOutcome::AllExhausted { resets_at },
    })
}

/// When every account of the job's engine is at its limit: the earliest moment one is usable again
/// (`None` inside when no reset is known). `None` when some account can take the node, or the
/// pool holds none for the engine, which is today's launch.
pub(super) fn all_accounts_exhausted(now: DateTime<Utc>) -> Option<Option<DateTime<Utc>>> {
    let engine = engine_or_active(None);
    let adapter = crate::accounts::adapters::adapter_for(&engine)?;
    let req = PickRequest {
        engine,
        provider: adapter.provider().to_owned(),
        session: SessionView::default(),
        holder: Holder::Chat(String::new()),
        portability: adapter.session_portability(),
        cache_model: adapter.cache_model(),
    };
    // The margin is applied by asking the pool a little in the past: a mark that resets at T still
    // holds at T + margin - 1s, so the job resumes at T + margin.
    match PoolState::global().decide(
        &req,
        &crate::accounts::settings::current(),
        now - RESUME_MARGIN,
    ) {
        Decision::AllExhausted { earliest_resets_at } => {
            Some(earliest_resets_at.map(|at| at + RESUME_MARGIN))
        }
        _ => None,
    }
}

/// The brake's verdict on `all_accounts_exhausted`: park (with the resume time in the detail), or
/// stop when the reset falls beyond the job's own lifetime.
pub(super) fn account_limit_brake(job: &JobRow, now: DateTime<Utc>) -> Option<Brake> {
    let resets_at = all_accounts_exhausted(now)?;
    let beyond_the_job = resets_at.is_some_and(|reset| {
        DateTime::parse_from_rfc3339(&job.created_at)
            .map(|created| reset >= created.with_timezone(&Utc) + lifetime_ceiling(job))
            .unwrap_or(false)
    });
    Some(match resets_at {
        Some(reset) if beyond_the_job => Brake::Stop {
            detail: format!(
                "every account is at its usage limit and the first resets at {}, after this job's \
                 lifetime",
                reset.to_rfc3339()
            ),
        },
        Some(reset) => Brake::Park {
            reason: WAIT_ACCOUNT_LIMIT,
            detail: format!(
                "every account is at its usage limit; the job resumes at {}",
                reset.to_rfc3339()
            ),
        },
        None => Brake::Park {
            reason: WAIT_ACCOUNT_LIMIT,
            detail: "every account is at its usage limit and no reset time is known".to_owned(),
        },
    })
}
