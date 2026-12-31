//! What becomes of a unit whose process has ended: a bounded requeue when nothing was measured,
//! else the terminal row.

use crate::gate::ArgvOutcome;
use crate::verify::broker::MAX_QUEUE_TIMEOUT_REQUEUES;
use crate::verify::exit_status::{
    infra_reason, infra_tail, is_broker_queue_timeout, status_of, stop_status, tail_of,
};
use crate::verify::runs as verify_runs;

use super::{Executor, Reservation, stall};

/// Records the end of unit `id` and releases its reservation. `behind_broker` is whether a broker
/// admits the unit, `via_broker` whether it was started through the broker prefix.
pub(super) async fn conclude(
    executor: &Executor,
    id: i64,
    reservation: Reservation,
    outcome: ArgvOutcome,
    watch: &stall::StallWatch,
    behind_broker: bool,
    via_broker: bool,
) {
    // A unit the daemon killed for a stall or for pace alone is `infra` (nothing measured) and never
    // retried here, so a loaded machine cannot loop it; a stop on failing tests stays `failed`
    // (`exit_status::stop_status`). Old rows kept the stop as `failed`: the post-land gate still
    // reads those from their tail (`postgate_worker::stall::was_stalled`).
    let stalled = watch.verdict();
    if outcome.timed_out {
        tracing::warn!(
            id,
            secs = outcome.duration.as_secs(),
            stalled = stalled.as_deref().unwrap_or(""),
            "verify executor: unit timed out"
        );
    }
    let timeouts = {
        let mut state = executor.lock();
        if behind_broker && is_broker_queue_timeout(&outcome) {
            let count = state.queue_timeouts.entry(id).or_insert(0);
            *count += 1;
            *count
        } else {
            state.queue_timeouts.remove(&id);
            0
        }
    };
    if timeouts > MAX_QUEUE_TIMEOUT_REQUEUES {
        executor.lock().queue_timeouts.remove(&id);
        tracing::warn!(
            id,
            "verify executor: broker queue timeouts exhausted; surfacing the exit code"
        );
    } else if timeouts > 0 {
        // The broker's queue wait ran out before it admitted the unit: nothing was measured, and
        // the unit was never at fault. Back to the queue (keeping its place and its retry budget)
        // rather than an errored row, up to `MAX_QUEUE_TIMEOUT_REQUEUES` times in a row.
        match verify_runs::requeue_queue_timeout(&executor.writes(), id).await {
            Ok(true) => {
                tracing::warn!(id, "verify executor: broker queue timeout; unit requeued");
                drop(reservation);
                return;
            }
            Ok(false) => {}
            Err(error) => tracing::warn!(
                %error,
                id,
                "verify executor: cannot requeue a broker queue timeout"
            ),
        }
    }
    if stalled.is_none()
        && let Some(reason) = infra_reason(&outcome)
    {
        // An infrastructure failure measured nothing about the code: not red, no fix round. It goes
        // back to the queue a bounded number of times, then surfaces as an errored unit.
        match verify_runs::requeue_infra(&executor.writes(), id).await {
            Ok(true) => {
                tracing::warn!(
                    id,
                    %reason,
                    "verify executor: infrastructure failure; unit requeued for a retry"
                );
                drop(reservation);
                return;
            }
            Ok(false) => tracing::warn!(
                id,
                %reason,
                "verify executor: infrastructure failure; retries exhausted, surfacing an infra error"
            ),
            Err(error) => tracing::warn!(
                %error,
                id,
                "verify executor: cannot requeue an infrastructure failure"
            ),
        }
    }
    // A gate script (`scripts/gates.sh`) hands its steps to the broker itself, so `behind_broker`
    // says "behind a broker" for it too, where `via_broker` (a prefix) does not.
    let (status, exit_code) = match &stalled {
        Some(reason) => stop_status(reason),
        None => status_of(&outcome, via_broker || behind_broker),
    };
    let tail = match &stalled {
        // At both ends: the row keeps only the last characters.
        Some(reason) => format!("{reason}\n{}\n{reason}", outcome.tail),
        None if status == verify_runs::STATUS_INFRA => infra_tail(exit_code, &tail_of(&outcome)),
        None => tail_of(&outcome),
    };
    watch.finish_log(stalled.as_deref().unwrap_or(status));
    tracing::info!(
        id,
        status,
        exit_code = exit_code.unwrap_or(-1),
        duration_ms = i64::try_from(outcome.duration.as_millis()).unwrap_or(i64::MAX),
        "verify executor: unit finished"
    );
    // The full output is still in `outcome.tail` here; `finish` keeps only 4000 characters of it. The
    // ids are written BEFORE `finish` makes the row terminal: a reader that sees `failed` must already
    // find them, or it would classify the unit as "no ids".
    if status == verify_runs::STATUS_FAILED
        && let Some(failures) = crate::verify::failures::extract(&outcome.tail)
        && let Err(error) = verify_runs::set_failed_tests(&executor.writes(), id, &failures).await
    {
        tracing::warn!(%error, id, "verify executor: cannot record the failed test ids");
    }
    let duration_ms = i64::try_from(outcome.duration.as_millis()).unwrap_or(i64::MAX);
    if let Err(error) = crate::verify::finish_retry::finish(
        &executor.writes(),
        id,
        status,
        exit_code,
        duration_ms,
        (!tail.is_empty()).then_some(tail.as_str()),
    )
    .await
    {
        tracing::warn!(%error, id, "verify executor: cannot record a finished unit");
    }
    drop(reservation);
}
