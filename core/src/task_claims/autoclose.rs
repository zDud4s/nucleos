//! Closes the machine tickets whose cause is gone (S7 and S8 of the tickets-despacho spec).
//!
//! S8 adds two closers: `direct-write:<target>` closes when the scan of that target comes back
//! clean ([`close_direct_write_if_clean`], called by `direct_write::scan_project`), and every other
//! ticket goes stale after [`TICKET_TTL_DAYS`] without a report or an event ([`close_stale`],
//! called once per `direct_write::scan_all`).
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

use super::direct_write::Scan;
use super::{Closer, MASTER_RED_KEY, Status, TaskKey, keys, machine, store};
use crate::execution::vcs::Op;
use crate::execution::wave::stamp;

/// A ticket nobody touched for this many days is closed as `stale`.
pub const TICKET_TTL_DAYS: i64 = 14;
/// The note of a ticket closed by the TTL.
pub const STALE_NOTE: &str = "stale";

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
            AND COALESCE(settled.settled_reason,'') <> 'tree-merge'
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

/// Closes `direct-write:<target>` when this tick's scan of `target` found nothing outside the queue
/// (`Unchanged` or `Queue`; a baseline, a skipped scan or a detection decides nothing). A ticket a
/// live holder is working is left to its `task_done`. Returns whether a ticket was closed.
pub async fn close_direct_write_if_clean(
    pool: &SqlitePool,
    project_id: &str,
    target: &str,
    scan: &Scan,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    if !matches!(scan, Scan::Unchanged | Scan::Queue) {
        return Ok(false);
    }
    let Some(key) = machine::direct_write_key(target) else {
        return Ok(false);
    };
    let Some(row) = store::live_by_key(pool, project_id, &key, now).await? else {
        return Ok(false);
    };
    if row.status == Status::Claimed {
        let mut conn = pool.acquire().await?;
        if store::is_live_on(&mut conn, &row, now).await? {
            return Ok(false);
        }
    }
    store::done(pool, row.id, Closer::Resolved, "clean", now).await
}

/// The scan's step: [`close_stale_at`] at the current time, a failure logged and left for the next tick.
pub async fn close_stale(pool: &SqlitePool) {
    if let Err(error) = close_stale_at(pool, Utc::now()).await {
        tracing::warn!(%error, "tasks: could not close the stale tickets");
    }
}

/// Closes, through `store::done` with the note `stale`, the `open` tickets and the `claimed` ones
/// whose holder is not live that have had no report and no event for [`TICKET_TTL_DAYS`]. Exempt:
/// `master-red`, `release-diverged` and every parked ticket (they wait for the owner). Returns how
/// many were closed.
pub async fn close_stale_at(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<u64> {
    let cutoff = stamp(now - chrono::Duration::days(TICKET_TTL_DAYS));
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT t.id FROM task_claims AS t
          WHERE t.status IN ('open', 'claimed')
            AND t.parked_at IS NULL
            AND t.task_key NOT IN (?, 'release-diverged')
            AND MAX(
                t.created_at,
                COALESCE((SELECT MAX(e.at) FROM task_claim_events AS e WHERE e.task_id = t.id), ''),
                COALESCE((SELECT MAX(r.at) FROM task_claim_reports AS r WHERE r.task_id = t.id), '')
            ) < ?",
    )
    .bind(MASTER_RED_KEY)
    .bind(&cutoff)
    .fetch_all(pool)
    .await?;
    let mut closed = 0;
    for id in ids {
        let mut conn = pool.acquire().await?;
        let Some(row) = store::row_by_id(&mut conn, id).await? else {
            continue;
        };
        if row.status == Status::Claimed && store::is_live_on(&mut conn, &row, now).await? {
            continue;
        }
        drop(conn);
        if store::done(pool, id, Closer::Resolved, STALE_NOTE, now).await? {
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

    /// Ticket #250: a landing's conflict ticket stays open until the merge lands.
    #[tokio::test]
    async fn a_tree_merge_settled_conflict_keeps_its_ticket_while_an_ordinary_one_closes() {
        let pool = crate::testdb::fresh_pool().await;
        let tree_id = escalated_merge(&pool, "master", "nucleos/run-20").await;
        let plain_id = escalated_merge(&pool, "master", "nucleos/run-21").await;
        machine::open_conflict_tickets(&pool, 3, Utc::now())
            .await
            .unwrap();
        let tree_key = conflict_key("master", "nucleos/run-20").unwrap();
        let plain_key = conflict_key("master", "nucleos/run-21").unwrap();

        vcs::settle(&pool, tree_id, "tree-merge").await.unwrap();
        vcs::settle(&pool, plain_id, "target-dead").await.unwrap();
        let closed = close_settled_conflicts_at(&pool, Utc::now()).await.unwrap();

        assert_eq!(closed, 1);
        assert!(live(&pool, &tree_key).await, "tree-merge keeps its ticket");
        assert!(!live(&pool, &plain_key).await, "an ordinary settle closes");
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

    // ---- S8: direct-write and the TTL ----

    use chrono::Duration;

    async fn insert_ticket(pool: &SqlitePool, key: &str, created: DateTime<Utc>) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO task_claims (project_id, task_key, kind, title, status, created_at)
             VALUES ('proj', ?, 'incident', 't', 'open', ?) RETURNING id",
        )
        .bind(key)
        .bind(stamp(created))
        .fetch_one(pool)
        .await
        .expect("insert the ticket")
    }

    async fn status_of(pool: &SqlitePool, id: i64) -> String {
        sqlx::query_scalar("SELECT status FROM task_claims WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("read the status")
    }

    async fn claim_as_session(pool: &SqlitePool, id: i64, lease: DateTime<Utc>) {
        sqlx::query(
            "UPDATE task_claims SET status = 'claimed', holder_kind = 'session', holder_id = 's1',
                    lease_until = ? WHERE id = ?",
        )
        .bind(stamp(lease))
        .bind(id)
        .execute(pool)
        .await
        .expect("claim the ticket");
    }

    #[tokio::test]
    async fn a_clean_scan_closes_the_direct_write_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        let id = insert_ticket(&pool, "direct-write:master", Utc::now()).await;

        for scan in [Scan::Baseline, Scan::Skipped("queue running")] {
            assert!(
                !close_direct_write_if_clean(&pool, "proj", "master", &scan, Utc::now())
                    .await
                    .unwrap(),
                "{scan:?} decides nothing"
            );
        }
        assert_eq!(status_of(&pool, id).await, "open");

        assert!(
            close_direct_write_if_clean(&pool, "proj", "master", &Scan::Unchanged, Utc::now())
                .await
                .unwrap()
        );
        assert_eq!(status_of(&pool, id).await, "done");
    }

    #[tokio::test]
    async fn a_clean_scan_of_another_target_leaves_the_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        let id = insert_ticket(&pool, "direct-write:master", Utc::now()).await;

        assert!(
            !close_direct_write_if_clean(&pool, "proj", "release", &Scan::Queue, Utc::now())
                .await
                .unwrap()
        );
        assert_eq!(status_of(&pool, id).await, "open");
    }

    #[tokio::test]
    async fn a_ticket_a_live_holder_works_is_not_closed_by_a_clean_scan() {
        let pool = crate::testdb::fresh_pool().await;
        let id = insert_ticket(&pool, "direct-write:master", Utc::now()).await;
        claim_as_session(&pool, id, Utc::now() + Duration::minutes(30)).await;

        assert!(
            !close_direct_write_if_clean(&pool, "proj", "master", &Scan::Unchanged, Utc::now())
                .await
                .unwrap()
        );
        assert_eq!(status_of(&pool, id).await, "claimed");
    }

    #[tokio::test]
    async fn the_ttl_closes_an_untouched_open_ticket_with_the_stale_note() {
        let pool = crate::testdb::fresh_pool().await;
        let old = insert_ticket(
            &pool,
            "ci-red:old",
            Utc::now() - Duration::days(TICKET_TTL_DAYS + 1),
        )
        .await;
        let fresh = insert_ticket(
            &pool,
            "ci-red:fresh",
            Utc::now() - Duration::days(TICKET_TTL_DAYS - 1),
        )
        .await;

        assert_eq!(close_stale_at(&pool, Utc::now()).await.unwrap(), 1);

        assert_eq!(status_of(&pool, old).await, "done");
        assert_eq!(status_of(&pool, fresh).await, "open");
        let note: String = sqlx::query_scalar("SELECT close_note FROM task_claims WHERE id = ?")
            .bind(old)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(note.contains(STALE_NOTE), "note was {note:?}");
    }

    #[tokio::test]
    async fn a_recent_report_or_event_keeps_an_old_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        let long_ago = Utc::now() - Duration::days(30);
        let reported = insert_ticket(&pool, "ci-red:reported", long_ago).await;
        let evented = insert_ticket(&pool, "ci-red:evented", long_ago).await;
        let recent = stamp(Utc::now() - Duration::days(1));
        sqlx::query(
            "INSERT INTO task_claim_reports (task_id, reporter_kind, reporter_id, at)
             VALUES (?, 'session', 's', ?)",
        )
        .bind(reported)
        .bind(&recent)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO task_claim_events (task_id, event, at) VALUES (?, 'released', ?)")
            .bind(evented)
            .bind(&recent)
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(close_stale_at(&pool, Utc::now()).await.unwrap(), 0);
        assert_eq!(status_of(&pool, reported).await, "open");
        assert_eq!(status_of(&pool, evented).await, "open");
    }

    #[tokio::test]
    async fn the_ttl_spares_master_red_release_diverged_and_parked() {
        let pool = crate::testdb::fresh_pool().await;
        let long_ago = Utc::now() - Duration::days(30);
        let red = insert_ticket(&pool, "master-red", long_ago).await;
        let diverged = insert_ticket(&pool, "release-diverged", long_ago).await;
        let parked = insert_ticket(&pool, "ci-red:parked", long_ago).await;
        sqlx::query("UPDATE task_claims SET parked_at = ? WHERE id = ?")
            .bind(stamp(Utc::now()))
            .bind(parked)
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(close_stale_at(&pool, Utc::now()).await.unwrap(), 0);
        for id in [red, diverged, parked] {
            assert_eq!(status_of(&pool, id).await, "open");
        }
    }

    #[tokio::test]
    async fn the_ttl_closes_a_claim_only_when_its_holder_is_not_live() {
        let pool = crate::testdb::fresh_pool().await;
        let long_ago = Utc::now() - Duration::days(30);
        let dead = insert_ticket(&pool, "ci-red:dead", long_ago).await;
        let alive = insert_ticket(&pool, "ci-red:alive", long_ago).await;
        claim_as_session(&pool, dead, Utc::now() - Duration::days(20)).await;
        claim_as_session(&pool, alive, Utc::now() + Duration::minutes(30)).await;

        assert_eq!(close_stale_at(&pool, Utc::now()).await.unwrap(), 1);
        assert_eq!(status_of(&pool, dead).await, "done");
        assert_eq!(status_of(&pool, alive).await, "claimed");
    }
}
