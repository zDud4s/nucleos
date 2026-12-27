//! The proof that a tree was verified, and the red-on-target note on failed units.

use sqlx::SqlitePool;

use super::gate_tier::{self, Tier};
use super::{
    Ticket, read_ticket_with, verify_postgate, verify_postgate_worker, verify_runs, verify_store,
};

/// The proof that a tree was verified: the `verify` ticket that passed, and the base it diffed from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evidence {
    pub ticket: i64,
    pub base: String,
}

/// The newest `verify` request that covers `tree` from one of `bases`, if any.
///
/// Covers means: the daemon recorded `tree` as that request's `measured_tree` (so it was a `test`
/// kind, `scope` scope, clean-worktree, trusted-map request — see `confirm_measured_tree`), its
/// base is one of `bases`, and its ticket is done with the verdict `passed`. `passed` already
/// means at least one unit passed or was reused from the cache and none failed or errored, so
/// `nothing_ran`, `failed`, `errored` and an unfinished ticket cover nothing. A base outside
/// `bases` covers nothing either: the diff it measured is not the one the caller can trust.
/// Only a request that ran the whole gate covers here: a `fast` one never stands in for the
/// post-merge gate.
pub async fn covering_request(
    pool: &SqlitePool,
    project_id: &str,
    tree: &str,
    bases: &[&str],
) -> sqlx::Result<Option<Evidence>> {
    covering_request_at(pool, project_id, tree, bases, Tier::All).await
}

/// `covering_request` for a caller whose own gate would run at tier `needed`.
pub(super) async fn covering_request_at(
    pool: &SqlitePool,
    project_id: &str,
    tree: &str,
    bases: &[&str],
    needed: Tier,
) -> sqlx::Result<Option<Evidence>> {
    for (id, base) in verify_store::requests_measuring(pool, project_id, tree).await? {
        if !bases.contains(&base.as_str()) {
            continue;
        }
        let Some((ticket, _)) = read_ticket_with(pool, None, id, false).await? else {
            continue;
        };
        let runs: Vec<i64> = ticket.units.iter().filter_map(|unit| unit.run_id).collect();
        if ticket.done
            && ticket.verdict.as_deref() == Some("passed")
            && gate_tier::satisfies(pool, &runs, needed).await?
        {
            return Ok(Some(Evidence { ticket: id, base }));
        }
    }
    Ok(None)
}

/// Marks each failed unit whose group (or the gate command) is already red on the project's
/// target branch. Only the unit's note changes: its status and the ticket's verdict stay as
/// they are. A failed read of the post-merge state never fails the ticket.
pub(super) async fn annotate_red_target(pool: &SqlitePool, ticket: &mut Ticket) {
    if !ticket
        .units
        .iter()
        .any(|unit| unit.status == verify_runs::STATUS_FAILED)
    {
        return;
    }
    let state = match verify_postgate::load(pool, &ticket.project_id).await {
        Ok(Some(state)) => state,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%error, "verify: cannot read the post-merge state");
            return;
        }
    };
    for unit in &mut ticket.units {
        if unit.status != verify_runs::STATUS_FAILED {
            continue;
        }
        let key = unit
            .group
            .as_deref()
            .unwrap_or(verify_postgate_worker::GATE_UNIT);
        unit.already_failing = state.already_failing(key);
    }
}
