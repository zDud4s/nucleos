//! Closes the machine tickets whose cause the resolver has settled (S7 of the tickets-despacho
//! spec; branch s8 extends this file).
//!
//! `machine::open_conflict_tickets` reopens `conflict:<source>-><target>` on every tick while an
//! escalated merge of that pair is unsettled, so closing such a ticket by hand changes nothing: it
//! comes back (issue #14). The way to make one stay closed is to settle the row — `resolver::moot`
//! does that when the work is already in or the target is dead — and this closes the ticket once no
//! unsettled row of its pair is left, naming the reason the row was settled with.

use std::collections::BTreeSet;
use std::path::Path;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use super::{TaskKey, keys, machine};
use crate::execution::vcs::Op;

/// The most settled merges one pass looks at, newest first: it keeps a pass cheap on a table that
/// only grows, and a ticket older than that has had many passes to be closed.
const SETTLED_WINDOW: i64 = 500;

/// One settled, non-resolution merge as this pass reads it.
#[derive(sqlx::FromRow)]
struct SettledMerge {
    project_id: String,
    op: String,
    args: String,
    settled_reason: Option<String>,
}

/// The key of the conflict between `source` and `target`, through the one normaliser every key goes
/// through (the same text `machine::open_conflict_tickets` opens it under).
fn conflict_key(source: &str, target: &str) -> Option<TaskKey> {
    keys::normalize(&format!("conflict:{source}->{target}"), Path::new("")).ok()
}

/// The resolver loop's step: [`close_settled_conflicts_at`] at the current time, a failure logged
/// and left for the next tick.
pub async fn close_settled_conflicts(pool: &SqlitePool) {
    if let Err(error) = close_settled_conflicts_at(pool, Utc::now()).await {
        tracing::warn!(%error, "tasks: could not close the tickets of settled conflicts");
    }
}

/// Closes `conflict:<source>-><target>` for every `(project, source, target)` that has a settled
/// merge and no unsettled escalated one left, with the note `settled:<reason>` of its newest settled
/// row. A pair with an unsettled row keeps its ticket, and a pair with no live ticket is a no-op.
/// Returns how many tickets were closed.
pub async fn close_settled_conflicts_at(
    pool: &SqlitePool,
    now: DateTime<Utc>,
) -> sqlx::Result<u64> {
    // The "unsettled" test is `open_conflict_tickets`' own: escalated, not from a resolution, no
    // `settled_at`. A pair counts as open while any such row of it exists.
    let rows: Vec<SettledMerge> = sqlx::query_as(
        "SELECT settled.project_id, settled.op, settled.args, settled.settled_reason
           FROM vcs_requests AS settled
          WHERE settled.op = 'merge'
            AND settled.from_resolution = 0
            AND settled.settled_at IS NOT NULL
            AND NOT EXISTS (
                SELECT 1 FROM vcs_requests AS open
                 WHERE open.project_id = settled.project_id
                   AND open.args = settled.args
                   AND open.op = 'merge'
                   AND open.from_resolution = 0
                   AND open.status = 'escalated'
                   AND open.settled_at IS NULL
            )
          ORDER BY settled.id DESC
          LIMIT ?",
    )
    .bind(SETTLED_WINDOW)
    .fetch_all(pool)
    .await?;
    let mut seen = BTreeSet::new();
    let mut closed = 0;
    for row in rows {
        let Ok(Op::Merge { source, target }) = Op::from_stored(&row.op, &row.args) else {
            continue;
        };
        // Newest first, so the first row of a pair is the one whose reason the note carries.
        if !seen.insert((row.project_id.clone(), row.args.clone())) {
            continue;
        }
        let Some(key) = conflict_key(source.as_str(), target.as_str()) else {
            continue;
        };
        let note = format!(
            "settled:{}",
            row.settled_reason.as_deref().unwrap_or("unknown")
        );
        if machine::close_machine_ticket(pool, &row.project_id, &key, &note, now).await? {
            closed += 1;
        }
    }
    Ok(closed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::vcs;

    async fn escalated_merge(pool: &SqlitePool, source: &str, target: &str) -> i64 {
        let resolved = vcs::ResolvedRepo::synthetic("proj", "C:/repo", "proj");
        let op = vcs::Op::Merge {
            source: source.into(),
            target: target.into(),
        };
        let id = vcs::submit(pool, &resolved, &op, vcs::Origin::Shell)
            .await
            .expect("admit the merge");
        sqlx::query(
            "UPDATE vcs_requests SET status = 'escalated', resolution_attempts = 3 WHERE id = ?",
        )
        .bind(id)
        .execute(pool)
        .await
        .expect("escalate it with its attempts spent");
        id
    }

    async fn live(pool: &SqlitePool, key: &TaskKey) -> bool {
        super::super::store::live_by_key(pool, "proj", key, Utc::now())
            .await
            .expect("read the ticket")
            .is_some()
    }

    #[tokio::test]
    async fn a_settled_conflict_closes_its_ticket_with_the_reason_as_the_note() {
        let pool = crate::testdb::fresh_pool().await;
        let id = escalated_merge(&pool, "master", "nucleos/run-7").await;
        machine::open_conflict_tickets(&pool, 3, Utc::now())
            .await
            .unwrap();
        let key = conflict_key("master", "nucleos/run-7").unwrap();
        assert!(live(&pool, &key).await, "the spent conflict has a ticket");

        vcs::settle(&pool, id, "target-dead").await.unwrap();
        let closed = close_settled_conflicts_at(&pool, Utc::now()).await.unwrap();

        assert_eq!(closed, 1);
        assert!(!live(&pool, &key).await, "settled, the ticket is closed");
        let note: String = sqlx::query_scalar(
            "SELECT close_note FROM task_claims WHERE close_note IS NOT NULL ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .expect("the closed ticket's note");
        assert!(note.contains("settled:target-dead"), "note was {note:?}");
    }

    #[tokio::test]
    async fn an_unsettled_conflict_keeps_its_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        escalated_merge(&pool, "feat/a", "feat/b").await;
        machine::open_conflict_tickets(&pool, 3, Utc::now())
            .await
            .unwrap();
        let key = conflict_key("feat/a", "feat/b").unwrap();

        let closed = close_settled_conflicts_at(&pool, Utc::now()).await.unwrap();

        assert_eq!(closed, 0);
        assert!(live(&pool, &key).await);
    }

    /// Issue #14: closing the ticket by hand while the row is unsettled is undone on the next tick;
    /// settling the row is what makes the close stick.
    #[tokio::test]
    async fn a_ticket_closed_by_hand_returns_until_the_row_is_settled() {
        let pool = crate::testdb::fresh_pool().await;
        let id = escalated_merge(&pool, "master", "nucleos/run-9").await;
        let key = conflict_key("master", "nucleos/run-9").unwrap();
        machine::open_conflict_tickets(&pool, 3, Utc::now())
            .await
            .unwrap();

        assert!(
            machine::close_machine_ticket(&pool, "proj", &key, "closed by hand", Utc::now())
                .await
                .unwrap()
        );
        assert!(!live(&pool, &key).await);
        machine::open_conflict_tickets(&pool, 3, Utc::now())
            .await
            .unwrap();
        assert!(
            live(&pool, &key).await,
            "unsettled, the ticket is recreated"
        );

        vcs::settle(&pool, id, "target-dead").await.unwrap();
        close_settled_conflicts_at(&pool, Utc::now()).await.unwrap();
        assert!(!live(&pool, &key).await);
        machine::open_conflict_tickets(&pool, 3, Utc::now())
            .await
            .unwrap();
        assert!(
            !live(&pool, &key).await,
            "settled, the ticket is not recreated"
        );
    }
}
