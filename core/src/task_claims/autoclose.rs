//! Closes the machine tickets whose cause is gone.
//!
//! S8 adds two closers: `direct-write:<target>` closes when the scan of that target comes back
//! clean ([`close_direct_write_if_clean`], called by `direct_write::scan_project`), and every other
//! ticket goes stale on the clocks of `stale_ids`. [`close_stale`], a step of its own on the resolver
//! tick (apart from `direct_write::scan_all`, whose git work can eat the step timeout), runs
//! [`revalidate_parked`], that and the subject-vanished sweep of `vanished`.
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

use super::dedup::{Coverage, fingerprint};
use super::direct_write::Scan;
use super::{Closer, MASTER_RED_KEY, Status, TaskKey, keys, machine, store, vanished};
use crate::execution::vcs::Op;
use crate::execution::wave::stamp;

/// A ticket with no report and no claim for this many days is closed as `stale`.
pub const TICKET_TTL_DAYS: i64 = 14;
/// A ticket this many days old is closed as `stale`, however recently it was reported.
pub const TICKET_MAX_AGE_DAYS: i64 = 30;
/// A parked ticket is closed as `stale` this many days after it was parked.
pub const PARKED_TTL_DAYS: i64 = 30;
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

/// The scan's step: [`close_stale_at`] and the subject-vanished sweep (`vanished`) at the current
/// time, a failure of either logged and left for the next tick. The TTL goes first: it needs no git,
/// so a slow sweep cut off by the tick's step timeout cannot starve it.
pub async fn close_stale(pool: &SqlitePool) {
    let now = Utc::now();
    if let Err(error) = revalidate_parked(pool, now).await {
        tracing::warn!(%error, "tasks: could not revalidate the parked tickets");
    }
    if let Err(error) = close_stale_at(pool, now).await {
        tracing::warn!(%error, "tasks: could not close the stale tickets");
    }
    if let Err(error) = vanished::close_vanished_at(pool, now).await {
        tracing::warn!(%error, "tasks: could not close the tickets whose file, branch or collision is gone");
    }
}

/// The live tickets past their time at `now`, whoever holds them. A parked ticket expires
/// [`PARKED_TTL_DAYS`] after it was parked. Any other expires [`TICKET_TTL_DAYS`] after its last
/// report or claim (its creation when it has neither), and at the latest [`TICKET_MAX_AGE_DAYS`]
/// after it was created. What the launcher records (`launched`, `released`, `parked`, `declined`)
/// does not count. `master-red` and `release-diverged` never expire.
pub(super) async fn stale_ids(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<Vec<i64>> {
    let before = |days| stamp(now - chrono::Duration::days(days));
    sqlx::query_scalar(
        "SELECT t.id FROM task_claims AS t
          WHERE t.status IN ('open', 'claimed')
            AND t.task_key NOT IN (?, 'release-diverged')
            AND CASE
                WHEN t.parked_at IS NOT NULL THEN t.parked_at < ?
                ELSE t.created_at < ? OR MAX(
                    t.created_at,
                    COALESCE(t.claimed_at, ''),
                    COALESCE((SELECT MAX(e.at) FROM task_claim_events AS e
                               WHERE e.task_id = t.id
                                 AND e.event IN ('claimed', 'expired_reclaimed', 'taken_over')), ''),
                    COALESCE((SELECT MAX(r.at) FROM task_claim_reports AS r
                               WHERE r.task_id = t.id), '')
                ) < ?
            END",
    )
    .bind(MASTER_RED_KEY)
    .bind(before(PARKED_TTL_DAYS))
    .bind(before(TICKET_MAX_AGE_DAYS))
    .bind(before(TICKET_TTL_DAYS))
    .fetch_all(pool)
    .await
}

/// Closes, through `store::done` with the note `stale`, the tickets of [`stale_ids`] that are `open`
/// or `claimed` by a holder that is not live. Returns how many were closed.
pub async fn close_stale_at(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<u64> {
    let mut closed = 0;
    for id in stale_ids(pool, now).await? {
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

/// Looks again at every parked ticket (the launcher gave up on it and nobody has touched it since)
/// and closes the ones whose work belongs to someone else: `duplicate of #N` when a newer live
/// ticket of the project has the same title fingerprint, `covered by <owner>` when a spec tree's
/// pending start, live branch or open node contains all of its paths. Machine tickets (`master-red`,
/// `ci-red`, `conflict`, `release-diverged`, ...) are left to their own closers. Tickets without a
/// stored fingerprint get one here. Returns how many were closed.
pub async fn revalidate_parked(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<u64> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM task_claims WHERE status = 'open' AND parked_at IS NOT NULL ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    if ids.is_empty() {
        return Ok(0);
    }
    backfill_fingerprints(pool).await?;
    let mut coverage: std::collections::BTreeMap<String, Coverage> = Default::default();
    let mut closed = 0;
    for id in ids {
        let mut conn = pool.acquire().await?;
        let Some(row) = store::row_by_id(&mut conn, id).await? else {
            continue;
        };
        if row.status != Status::Open || row.parked_at.is_none() || row.key.is_machine() {
            continue;
        }
        let newer: Option<i64> = match fingerprint(&row.title) {
            Some(fp) => {
                sqlx::query_scalar(
                    "SELECT id FROM task_claims
                      WHERE project_id = ? AND title_fp = ? AND id > ?
                        AND status IN ('open', 'claimed') AND task_key NOT IN (?, 'release-diverged')
                      ORDER BY id DESC LIMIT 1",
                )
                .bind(&row.project_id)
                .bind(fp)
                .bind(row.id)
                .bind(MASTER_RED_KEY)
                .fetch_optional(&mut *conn)
                .await?
            }
            None => None,
        };
        drop(conn);
        let note = if let Some(newer) = newer {
            format!("duplicate of #{newer}")
        } else {
            let paths: Vec<String> = row
                .guard_paths
                .iter()
                .chain(&row.hint_paths)
                .cloned()
                .collect();
            if paths.is_empty() {
                continue;
            }
            if !coverage.contains_key(&row.project_id) {
                let loaded = Coverage::load(pool, &row.project_id).await;
                coverage.insert(row.project_id.clone(), loaded);
            }
            match coverage[&row.project_id].covering(&paths, &format!("{} {}", row.title, row.key))
            {
                Some(owner) => format!("covered by {owner}"),
                None => continue,
            }
        };
        if store::done(pool, id, Closer::Resolved, &note, now).await? {
            closed += 1;
        }
    }
    Ok(closed)
}

/// Stores the title fingerprint of every unresolved ticket created before the column existed.
async fn backfill_fingerprints(pool: &SqlitePool) -> sqlx::Result<()> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, title FROM task_claims
          WHERE title_fp IS NULL AND status IN ('open', 'claimed')",
    )
    .fetch_all(pool)
    .await?;
    for (id, title) in rows {
        if let Some(fp) = fingerprint(&title) {
            sqlx::query("UPDATE task_claims SET title_fp = ? WHERE id = ?")
                .bind(fp)
                .bind(id)
                .execute(pool)
                .await?;
        }
    }
    Ok(())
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

    async fn insert_event(pool: &SqlitePool, id: i64, event: &str, at: DateTime<Utc>) {
        sqlx::query("INSERT INTO task_claim_events (task_id, event, at) VALUES (?, ?, ?)")
            .bind(id)
            .bind(event)
            .bind(stamp(at))
            .execute(pool)
            .await
            .unwrap();
    }

    async fn park(pool: &SqlitePool, id: i64, at: DateTime<Utc>) {
        sqlx::query("UPDATE task_claims SET parked_at = ? WHERE id = ?")
            .bind(stamp(at))
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_recent_report_or_claim_keeps_an_old_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        let long_ago = Utc::now() - Duration::days(20);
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
        insert_event(&pool, evented, "claimed", Utc::now() - Duration::days(1)).await;

        assert_eq!(close_stale_at(&pool, Utc::now()).await.unwrap(), 0);
        assert_eq!(status_of(&pool, reported).await, "open");
        assert_eq!(status_of(&pool, evented).await, "open");
    }

    #[tokio::test]
    async fn launcher_events_do_not_refresh_the_ttl() {
        let pool = crate::testdb::fresh_pool().await;
        let long_ago = Utc::now() - Duration::days(TICKET_TTL_DAYS + 1);
        let recent = Utc::now() - Duration::days(1);
        let mut ids = Vec::new();
        for event in ["launched", "released", "parked", "declined"] {
            let id = insert_ticket(&pool, &format!("ci-red:{event}"), long_ago).await;
            insert_event(&pool, id, event, recent).await;
            ids.push(id);
        }

        assert_eq!(close_stale_at(&pool, Utc::now()).await.unwrap(), 4);
        for id in ids {
            assert_eq!(status_of(&pool, id).await, "done");
        }
    }

    #[tokio::test]
    async fn the_absolute_cap_closes_a_ticket_still_being_claimed() {
        let pool = crate::testdb::fresh_pool().await;
        let age = Duration::days(TICKET_MAX_AGE_DAYS + 1);
        let old = insert_ticket(&pool, "ci-red:old", Utc::now() - age).await;
        insert_event(&pool, old, "claimed", Utc::now() - Duration::days(1)).await;

        assert_eq!(close_stale_at(&pool, Utc::now()).await.unwrap(), 1);
        assert_eq!(status_of(&pool, old).await, "done");
    }

    #[tokio::test]
    async fn a_parked_ticket_expires_after_its_own_ttl() {
        let pool = crate::testdb::fresh_pool().await;
        let created = Utc::now() - Duration::days(90);
        let expired = insert_ticket(&pool, "ci-red:expired", created).await;
        let waiting = insert_ticket(&pool, "ci-red:waiting", created).await;
        let long_parked = Utc::now() - Duration::days(PARKED_TTL_DAYS + 1);
        park(&pool, expired, long_parked).await;
        let just_parked = Utc::now() - Duration::days(PARKED_TTL_DAYS - 1);
        park(&pool, waiting, just_parked).await;

        assert_eq!(close_stale_at(&pool, Utc::now()).await.unwrap(), 1);
        assert_eq!(status_of(&pool, expired).await, "done");
        assert_eq!(status_of(&pool, waiting).await, "open");
    }

    #[tokio::test]
    async fn the_stale_step_runs_without_the_direct_write_scan() {
        let pool = crate::testdb::fresh_pool().await;
        let age = Duration::days(TICKET_TTL_DAYS + 1);
        let old = insert_ticket(&pool, "ci-red:old", Utc::now() - age).await;

        close_stale(&pool).await;

        assert_eq!(status_of(&pool, old).await, "done");
    }

    async fn insert_declared(pool: &SqlitePool, key: &str, title: &str, paths: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO task_claims (project_id, task_key, kind, title, hint_paths, status, created_at, title_fp)
             VALUES ('proj', ?, 'declared', ?, ?, 'open', ?, ?) RETURNING id",
        )
        .bind(key)
        .bind(title)
        .bind(paths)
        .bind(stamp(Utc::now()))
        .bind(fingerprint(title))
        .fetch_one(pool)
        .await
        .expect("insert the ticket")
    }

    #[tokio::test]
    async fn a_parked_ticket_with_a_newer_twin_closes_as_a_duplicate() {
        let pool = crate::testdb::fresh_pool().await;
        let old = insert_declared(&pool, "topic:a", "Flaky retry logic in sidecar", "[]").await;
        let twin = insert_declared(&pool, "topic:b", "sidecar retry logic flaky", "[]").await;
        let other = insert_declared(&pool, "topic:c", "Unrelated shell layout glitch", "[]").await;
        park(&pool, old, Utc::now()).await;
        park(&pool, other, Utc::now()).await;

        assert_eq!(revalidate_parked(&pool, Utc::now()).await.unwrap(), 1);

        assert_eq!(status_of(&pool, old).await, "done");
        assert_eq!(status_of(&pool, twin).await, "open");
        assert_eq!(status_of(&pool, other).await, "open");
        let note: String = sqlx::query_scalar("SELECT close_note FROM task_claims WHERE id = ?")
            .bind(old)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            note.contains(&format!("duplicate of #{twin}")),
            "note was {note:?}"
        );
    }

    #[tokio::test]
    async fn a_parked_ticket_inside_an_open_node_closes_as_covered_and_machine_tickets_stay() {
        let pool = crate::testdb::fresh_pool().await;
        let now = stamp(Utc::now());
        for (id, parent, paths) in [("r", None, "[]"), ("n", Some("r"), r#"["core/src/x/**"]"#)] {
            sqlx::query(
                "INSERT INTO work_nodes (id, project_id, root_id, parent_id, depth, kind, title, goal,
                                         status, owned_paths, created_at, updated_at)
                 VALUES (?, 'proj', 'r', ?, ?, ?, ?, 'g', 'running', ?, ?, ?)",
            )
            .bind(id)
            .bind(parent)
            .bind(i64::from(parent.is_some()))
            .bind(if parent.is_some() { "leaf" } else { "root" })
            .bind("Topic work")
            .bind(paths)
            .bind(&now)
            .bind(&now)
            .execute(&pool)
            .await
            .unwrap();
        }
        let inside = insert_declared(&pool, "topic:in", "x", r#"["core/src/x/a.rs"]"#).await;
        let outside = insert_declared(&pool, "topic:out", "y", r#"["core/src/y/a.rs"]"#).await;
        let machine = insert_ticket(&pool, "ci-red:m", Utc::now()).await;
        sqlx::query("UPDATE task_claims SET hint_paths = '[\"core/src/x/a.rs\"]' WHERE id = ?")
            .bind(machine)
            .execute(&pool)
            .await
            .unwrap();
        for id in [inside, outside, machine] {
            park(&pool, id, Utc::now()).await;
        }

        assert_eq!(revalidate_parked(&pool, Utc::now()).await.unwrap(), 1);

        assert_eq!(status_of(&pool, inside).await, "done");
        assert_eq!(status_of(&pool, outside).await, "open");
        assert_eq!(status_of(&pool, machine).await, "open");
    }

    #[tokio::test]
    async fn the_ttl_spares_master_red_release_diverged_and_parked() {
        let pool = crate::testdb::fresh_pool().await;
        let long_ago = Utc::now() - Duration::days(90);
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
