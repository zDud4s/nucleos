//! The one-off startup cleanup of the tickets-despacho migration (S13, spec §10 item 3).
//!
//! `resolver::legacy_cleanup` settles the moot `vcs_requests` rows (the resolver's own rules c/d/e,
//! which need git) and then calls [`close_legacy_at`]: it closes, with the note `legacy_cleanup`, the
//! live `conflict:` tickets that have no unsettled row left and the live `direct-write:` tickets past
//! their time by the TTL's own rules (`autoclose::stale_ids`). Idempotent: a closed ticket is no
//! longer live. The data half of the migration is `migrations/0330_tickets_despacho.sql`.

use std::collections::BTreeSet;
use std::path::Path;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use super::autoclose::stale_ids;
use super::{Closer, Status, keys, store};
use crate::execution::vcs::Op;

/// The note of a ticket closed by this cleanup.
pub const LEGACY_NOTE: &str = "legacy_cleanup";

/// Closes the legacy `conflict:` tickets with no unsettled escalated merge of their pair and the
/// `direct-write:` tickets that `stale_ids` finds expired. A ticket a live holder works is left.
/// Returns how many were closed.
pub async fn close_legacy_at(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<u64> {
    // The "unsettled" test is `open_conflict_tickets`': escalated, not from a resolution, no `settled_at`.
    let open_rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT project_id, args FROM vcs_requests
          WHERE op = 'merge' AND from_resolution = 0 AND status = 'escalated' AND settled_at IS NULL",
    )
    .fetch_all(pool)
    .await?;
    let mut unsettled = BTreeSet::new();
    for (project_id, args) in open_rows {
        if let Ok(Op::Merge { source, target }) = Op::from_stored("merge", &args)
            && let Ok(key) = keys::normalize(
                &format!("conflict:{}->{}", source.as_str(), target.as_str()),
                Path::new(""),
            )
        {
            unsettled.insert((project_id, key.as_str().to_owned()));
        }
    }
    let stale: BTreeSet<i64> = stale_ids(pool, now).await?.into_iter().collect();
    let candidates: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id, project_id, task_key FROM task_claims
          WHERE status IN ('open', 'claimed')
            AND (task_key LIKE 'conflict:%' OR task_key LIKE 'direct-write:%')",
    )
    .fetch_all(pool)
    .await?;
    let mut closed = 0;
    for (id, project_id, task_key) in candidates {
        let wanted = if task_key.starts_with("conflict:") {
            !unsettled.contains(&(project_id, task_key))
        } else {
            stale.contains(&id)
        };
        if !wanted {
            continue;
        }
        let mut conn = pool.acquire().await?;
        let Some(row) = store::row_by_id(&mut conn, id).await? else {
            continue;
        };
        if row.status == Status::Claimed && store::is_live_on(&mut conn, &row, now).await? {
            continue;
        }
        drop(conn);
        if store::done(pool, id, Closer::Resolved, LEGACY_NOTE, now).await? {
            closed += 1;
        }
    }
    Ok(closed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::vcs;
    use crate::execution::wave::stamp;
    use crate::task_claims::autoclose::TICKET_TTL_DAYS;
    use chrono::Duration;

    async fn escalated_merge(pool: &SqlitePool, source: &str, target: &str) {
        let resolved = vcs::ResolvedRepo::synthetic("proj", "C:/repo", "proj");
        let op = vcs::Op::Merge {
            source: source.into(),
            target: target.into(),
        };
        let id = vcs::submit(pool, &resolved, &op, vcs::Origin::Shell)
            .await
            .expect("admit the merge");
        sqlx::query("UPDATE vcs_requests SET status = 'escalated' WHERE id = ?")
            .bind(id)
            .execute(pool)
            .await
            .expect("escalate it");
    }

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

    async fn note_of(pool: &SqlitePool, id: i64) -> Option<String> {
        sqlx::query_scalar("SELECT close_note FROM task_claims WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("read the note")
    }

    #[tokio::test]
    async fn legacy_cleanup_closes_orphan_conflicts_and_old_direct_writes_only() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc::now();
        let old = now - Duration::days(TICKET_TTL_DAYS + 1);
        let orphan = insert_ticket(&pool, "conflict:feat/x->feat/y", now).await;
        escalated_merge(&pool, "feat/a", "feat/b").await;
        let backed = insert_ticket(&pool, "conflict:feat/a->feat/b", now).await;
        let old_dw = insert_ticket(&pool, "direct-write:master", old).await;
        let new_dw = insert_ticket(&pool, "direct-write:release", now).await;
        let other = insert_ticket(&pool, "ci-red:old", old).await;

        assert_eq!(close_legacy_at(&pool, now).await.unwrap(), 2);

        for id in [orphan, old_dw] {
            assert_eq!(status_of(&pool, id).await, "done");
            assert_eq!(
                note_of(&pool, id).await.as_deref(),
                Some(format!("resolved: {LEGACY_NOTE}").as_str()),
            );
        }
        for id in [backed, new_dw, other] {
            assert_eq!(status_of(&pool, id).await, "open");
        }
        assert_eq!(close_legacy_at(&pool, now).await.unwrap(), 0, "idempotent");
    }

    #[tokio::test]
    async fn legacy_cleanup_leaves_a_ticket_a_live_holder_works() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc::now();
        let id = insert_ticket(
            &pool,
            "direct-write:master",
            now - Duration::days(TICKET_TTL_DAYS + 1),
        )
        .await;
        sqlx::query(
            "UPDATE task_claims SET status = 'claimed', holder_kind = 'session', holder_id = 's1',
                    lease_until = ? WHERE id = ?",
        )
        .bind(stamp(now + Duration::minutes(30)))
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(close_legacy_at(&pool, now).await.unwrap(), 0);
        assert_eq!(status_of(&pool, id).await, "claimed");
    }

    /// The migration is data only and safe to run twice.
    #[tokio::test]
    async fn the_migration_caps_the_counter_and_restarts_pending_offers_idempotently() {
        let pool = crate::testdb::fresh_pool().await;
        let long_ago = stamp(Utc::now() - Duration::days(3));
        let offered = insert_ticket(&pool, "ci-red:offered", Utc::now()).await;
        let plain = insert_ticket(&pool, "ci-red:plain", Utc::now()).await;
        sqlx::query(
            "UPDATE task_claims SET report_count = 500, offered_at = ?,
                    offered_to = '{\"kind\":\"session\",\"id\":\"s1\",\"worktree\":null}'
              WHERE id = ?",
        )
        .bind(&long_ago)
        .bind(offered)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE task_claims SET report_count = 7 WHERE id = ?")
            .bind(plain)
            .execute(&pool)
            .await
            .unwrap();
        let sql = include_str!("../../migrations/0330_tickets_despacho.sql");
        // SQLite stamps milliseconds, so allow a second of slack against the microsecond `stamp`.
        let before = stamp(Utc::now() - Duration::seconds(1));
        for _ in 0..2 {
            sqlx::raw_sql(sql)
                .execute(&pool)
                .await
                .expect("run the migration");
            let counts: Vec<i64> = sqlx::query_scalar(
                "SELECT report_count FROM task_claims WHERE id IN (?, ?) ORDER BY id",
            )
            .bind(offered)
            .bind(plain)
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(counts, vec![100, 7]);
            let at: Option<String> =
                sqlx::query_scalar("SELECT offered_at FROM task_claims WHERE id = ?")
                    .bind(offered)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            let at = at.expect("the offer keeps a timestamp");
            assert!(at.as_str() >= before.as_str(), "{at} before {before}");
            assert_eq!(at.len(), before.len(), "same fixed-width format as stamp()");
            let plain_at: Option<String> =
                sqlx::query_scalar("SELECT offered_at FROM task_claims WHERE id = ?")
                    .bind(plain)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(plain_at, None, "a ticket with no offer gains none");
        }
    }
}
