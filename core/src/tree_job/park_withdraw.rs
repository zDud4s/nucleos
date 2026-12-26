//! A parked branch gives up its queued verify work.
//!
//! A park stops the branch but not its gate's ticket, whose units would still wait in the executor
//! or broker queue and later run for nobody. `decisions::park` sweeps the job after it commits, over
//! every parked branch. A branch parked another way (a sibling wait, the branch route) is only swept
//! by the job's next such park.
//!
//! A ticket that lost a unit is also forgotten: it can only end `errored`, which the resumed gate
//! would count as a failed measurement. The resumed branch submits afresh instead, and the queue
//! never replays a cancelled unit. A ticket with nothing to withdraw (executing, or finished) is
//! kept, so its result is still read.

use std::future::Future;

use sqlx::SqlitePool;

use super::driver::persist_wait;
use super::gate::{TICKET_KEYS, forget_tickets};
use super::model::Branch;
use super::store;

/// Withdraws the queued work of every parked branch of job `job_id`, fail-open. The caller holds the
/// job lock. `updated_at` stays: this is not progress.
pub(super) async fn sweep(pool: &SqlitePool, job_id: &str) {
    let mut job = match store::load(pool, job_id).await {
        Ok(Some(job)) => job,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(job = %job_id, %error, "could not load the job to withdraw parked verify work");
            return;
        }
    };
    let changed = withdraw_parked(job.manifest.branches.values_mut(), |ticket| {
        crate::verify::broker_wait::withdraw_queued(pool, ticket)
    })
    .await;
    if changed && let Err(error) = persist_wait(pool, &mut job).await {
        tracing::warn!(job = %job_id, %error, "could not forget a withdrawn gate ticket");
    }
}

/// Calls `withdraw` for each ticket a parked branch holds and forgets those it ended a unit of.
/// Answers whether a branch changed.
async fn withdraw_parked<'a, F>(
    branches: impl Iterator<Item = &'a mut Branch>,
    withdraw: impl Fn(i64) -> F,
) -> bool
where
    F: Future<Output = sqlx::Result<Vec<i64>>>,
{
    let mut changed = false;
    for branch in branches.filter(|branch| branch.state == "parked") {
        for key in TICKET_KEYS {
            let Some(ticket) = branch
                .extra
                .get(key)
                .and_then(|held| held.get("ticket"))
                .and_then(serde_json::Value::as_i64)
            else {
                continue;
            };
            match withdraw(ticket).await {
                Ok(ended) if ended.is_empty() => {}
                Ok(_) => changed |= forget_tickets(branch, &[key]),
                Err(error) => {
                    tracing::warn!(branch = %branch.name, ticket, %error, "could not withdraw the parked branch's queued verify work");
                }
            }
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;

    fn branch(state: &str, tickets: &[i64]) -> Branch {
        let mut branch = Branch::new("b", &[], "l", None);
        branch.state = state.to_owned();
        for (key, ticket) in TICKET_KEYS.iter().zip(tickets) {
            branch
                .extra
                .insert((*key).to_owned(), json!({ "ticket": ticket, "head": "h1" }));
        }
        branch
    }

    #[tokio::test]
    async fn a_parked_branch_forgets_only_the_tickets_it_withdrew_work_from() {
        let mut branches = [branch("parked", &[1, 2])];
        let changed = withdraw_parked(branches.iter_mut(), |ticket| async move {
            Ok(if ticket == 1 { vec![10] } else { Vec::new() })
        })
        .await;

        assert!(changed);
        // Forgotten: the resumed gate submits afresh instead of reading the cancelled ticket.
        assert!(!branches[0].extra.contains_key(TICKET_KEYS[0]));
        assert!(branches[0].extra.contains_key(TICKET_KEYS[1]));
    }

    #[tokio::test]
    async fn a_branch_that_is_not_parked_keeps_its_queued_work() {
        let mut branches = [branch("gating", &[1])];
        let asked = Mutex::new(Vec::new());
        let changed = withdraw_parked(branches.iter_mut(), |ticket| {
            asked.lock().unwrap().push(ticket);
            async { Ok(vec![10]) }
        })
        .await;

        assert!(!changed);
        assert!(asked.lock().unwrap().is_empty());
        assert!(branches[0].extra.contains_key(TICKET_KEYS[0]));
    }
}
