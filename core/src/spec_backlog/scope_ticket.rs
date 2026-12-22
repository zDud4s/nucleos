//! The scope ticket an audit pass leaves in `spec_scope_tickets` while verify's queue works on it,
//! so the next pass polls that ticket instead of submitting another.

use sqlx::SqlitePool;

use super::verdict::VerifyState;

/// What a stored scope ticket was submitted for: the commit the audit worktree held and the spec
/// text the audit read. The audit worktree is checked out afresh between passes, so a ticket only
/// describes the pass that submitted it while both still match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TicketBasis {
    pub(super) head: String,
    pub(super) content_sha: String,
}

async fn stored_scope_ticket(
    pool: &SqlitePool,
    spec_id: &str,
) -> Result<Option<(crate::verify::PendingScope, TicketBasis)>, sqlx::Error> {
    let row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT pending, audited_head, content_sha FROM spec_scope_tickets WHERE spec_id = ?",
    )
    .bind(spec_id)
    .fetch_optional(pool)
    .await?;
    // An unreadable row is dropped: the next pass submits afresh.
    Ok(row.and_then(|(json, head, content_sha)| {
        let pending = serde_json::from_str(&json).ok()?;
        Some((pending, TicketBasis { head, content_sha }))
    }))
}

/// Whether a scope ticket is stored for the spec: its audit is waiting on verify.
pub(super) async fn has_scope_ticket(
    pool: &SqlitePool,
    spec_id: &str,
) -> Result<bool, sqlx::Error> {
    let row: Option<(i64,)> = sqlx::query_as("SELECT 1 FROM spec_scope_tickets WHERE spec_id = ?")
        .bind(spec_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.is_some())
}

/// The stored ticket when it was submitted for `basis`. One for another commit or spec text does
/// not describe this audit: its queued units are cancelled and the row dropped, so the caller
/// submits afresh.
pub(super) async fn reusable_scope_ticket(
    pool: &SqlitePool,
    spec_id: &str,
    basis: &TicketBasis,
) -> Result<Option<crate::verify::PendingScope>, sqlx::Error> {
    let Some((pending, held)) = stored_scope_ticket(pool, spec_id).await? else {
        return Ok(None);
    };
    if held == *basis {
        return Ok(Some(pending));
    }
    if let Err(error) = crate::verify::cancel_queued_units(
        pool,
        pending.ticket,
        "the audited commit or spec changed; a new scope check replaces this one",
    )
    .await
    {
        tracing::warn!(spec = %spec_id, %error, "cannot cancel the units of a stale scope ticket");
    }
    sqlx::query("DELETE FROM spec_scope_tickets WHERE spec_id = ?")
        .bind(spec_id)
        .execute(pool)
        .await?;
    Ok(None)
}

pub(super) async fn store_scope_ticket(
    pool: &SqlitePool,
    spec_id: &str,
    pending: &crate::verify::PendingScope,
    basis: &TicketBasis,
) -> Result<(), sqlx::Error> {
    let json = serde_json::to_string(pending).unwrap_or_default();
    sqlx::query(
        "INSERT INTO spec_scope_tickets (spec_id, pending, audited_head, content_sha) \
         VALUES (?, ?, ?, ?) \
         ON CONFLICT(spec_id) DO UPDATE SET pending = excluded.pending, \
         audited_head = excluded.audited_head, content_sha = excluded.content_sha",
    )
    .bind(spec_id)
    .bind(json)
    .bind(&basis.head)
    .bind(&basis.content_sha)
    .execute(pool)
    .await?;
    Ok(())
}

/// Keeps a still-pending ticket (with its updated clock) and answers `Queued`; an answered ticket is
/// cleared and mapped to the verify state.
pub(super) async fn settle_scope_poll(
    pool: &SqlitePool,
    spec_id: &str,
    basis: &TicketBasis,
    poll: crate::verify::ScopePoll,
) -> VerifyState {
    use crate::gate::GateOutcome;
    use crate::verify::{ScopePoll, ScopeVerdict};

    match poll {
        ScopePoll::Pending(pending) => {
            if let Err(error) = store_scope_ticket(pool, spec_id, &pending, basis).await {
                tracing::warn!(spec = %spec_id, %error, "cannot store the scope ticket");
            }
            VerifyState::Queued
        }
        ScopePoll::Done(verdict) => {
            if let Err(error) = sqlx::query("DELETE FROM spec_scope_tickets WHERE spec_id = ?")
                .bind(spec_id)
                .execute(pool)
                .await
            {
                tracing::warn!(spec = %spec_id, %error, "cannot clear the scope ticket");
            }
            match verdict {
                ScopeVerdict::Measured(GateOutcome::Passed) => VerifyState::Green,
                ScopeVerdict::Measured(GateOutcome::Failed { .. }) => VerifyState::Red,
                _ => VerifyState::Unknown,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec_backlog::store;

    /// A ticket whose units are all still queued (`started_ms` unset) stays stored and `Queued` on
    /// every poll, however old it is; only an answer clears it.
    #[tokio::test]
    async fn a_queued_scope_ticket_stays_stored_until_it_answers() {
        let pool = crate::testdb::fresh_pool().await;
        let spec = scope_ticket_spec(&pool).await;
        let basis = basis("head-1", "sha-1");
        let pending = pending_scope(7);

        for _ in 0..3 {
            let state = settle_scope_poll(
                &pool,
                &spec,
                &basis,
                crate::verify::ScopePoll::Pending(pending.clone()),
            )
            .await;
            assert_eq!(state, VerifyState::Queued);
            assert_eq!(
                stored_scope_ticket(&pool, &spec).await.unwrap(),
                Some((pending.clone(), basis.clone()))
            );
        }

        let state = settle_scope_poll(
            &pool,
            &spec,
            &basis,
            crate::verify::ScopePoll::Done(crate::verify::ScopeVerdict::Measured(
                crate::gate::GateOutcome::Passed,
            )),
        )
        .await;
        assert_eq!(state, VerifyState::Green);
        assert_eq!(stored_scope_ticket(&pool, &spec).await.unwrap(), None);
    }

    fn pending_scope(ticket: i64) -> crate::verify::PendingScope {
        crate::verify::PendingScope {
            ticket,
            tree: Some("tree".to_owned()),
            trusted: true,
            started_ms: None,
        }
    }

    fn basis(head: &str, content_sha: &str) -> TicketBasis {
        TicketBasis {
            head: head.to_owned(),
            content_sha: content_sha.to_owned(),
        }
    }

    async fn scope_ticket_spec(pool: &SqlitePool) -> String {
        store::upsert_by_path(
            pool,
            Some("scope-ticket"),
            "<state_dir>/specs/2026-01-01-scope-ticket.md",
            "scope-ticket",
            "sha-1",
        )
        .await
        .unwrap()
        .id
    }

    /// A ticket stored for one commit and spec text is reused only by a pass auditing the same; any
    /// other pass drops it, so it submits afresh rather than reading a measurement of something else.
    #[tokio::test]
    async fn a_stored_scope_ticket_is_reused_only_for_what_it_was_submitted_for() {
        let pool = crate::testdb::fresh_pool().await;
        let spec = scope_ticket_spec(&pool).await;
        let stored = basis("head-1", "sha-1");
        let pending = pending_scope(11);
        store_scope_ticket(&pool, &spec, &pending, &stored)
            .await
            .unwrap();

        assert_eq!(
            reusable_scope_ticket(&pool, &spec, &stored).await.unwrap(),
            Some(pending.clone())
        );

        for other in [basis("head-2", "sha-1"), basis("head-1", "sha-2")] {
            assert_eq!(
                reusable_scope_ticket(&pool, &spec, &other).await.unwrap(),
                None,
                "{other:?}"
            );
            assert_eq!(stored_scope_ticket(&pool, &spec).await.unwrap(), None);
            store_scope_ticket(&pool, &spec, &pending, &stored)
                .await
                .unwrap();
        }
    }

    /// Deleting a spec drops its stored ticket with it.
    #[tokio::test]
    async fn a_stored_scope_ticket_goes_with_its_spec() {
        let pool = crate::testdb::fresh_pool().await;
        let spec = scope_ticket_spec(&pool).await;
        store_scope_ticket(&pool, &spec, &pending_scope(12), &basis("head-1", "sha-1"))
            .await
            .unwrap();

        sqlx::query("DELETE FROM specs WHERE id = ?")
            .bind(&spec)
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(stored_scope_ticket(&pool, &spec).await.unwrap(), None);
    }
}
