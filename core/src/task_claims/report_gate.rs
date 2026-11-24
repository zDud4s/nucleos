//! The report gate of a machine ticket (tickets-despacho section 6): the daemon re-detects the same
//! problem every tick, and without a gate each tick was one more report row and one more `reported`
//! event (the 11 854 reports of #14). Called only from `machine::open_machine_ticket`, the
//! `Reporter::Daemon` path: an agent's `task_report` goes through `store::report` untouched, except
//! that a SESSION report on a parked ticket is refused ([`session_refusal`]).
//!
//! A daemon report is held (no `task_claim_reports` row, no event; only `detail.last_seen_at`) when
//! the ticket is parked, its stored `report_count` reached [`REPORT_COUNT_CAP`], the incoming
//! `detail.sig` equals the stored one, or the last daemon report is younger than
//! [`MIN_REPORT_GAP_SECONDS`] (even with a new `sig`). A held report does not store its `sig`, so a
//! changed state is reported once the gap has passed.

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::store::{merge_detail, unresolved_by_key};
use super::{TaskKey, TaskRow};
use crate::execution::wave::stamp;

/// The stored `report_count` stops growing here: beyond it only `last_seen_at` moves.
pub const REPORT_COUNT_CAP: i64 = 100;
/// The least time between two daemon reports on one ticket, whatever its `sig`.
pub const MIN_REPORT_GAP_SECONDS: i64 = 600;
/// The `detail` field a caller sets to the signature of what it saw.
pub const SIG_FIELD: &str = "sig";
/// The `detail` field a held report refreshes.
pub const LAST_SEEN_FIELD: &str = "last_seen_at";

/// Why a daemon report was held back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    Parked,
    Saturated,
    SameSig,
    TooSoon,
}

/// What the gate says about one daemon report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Report,
    Hold(Hold),
}

/// A stable signature of `parts` (FNV-1a 64, hex): the same parts give the same text in every
/// process and release, which `DefaultHasher` does not promise and a stored `sig` needs.
pub fn sig_of(parts: &[&str]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for byte in part.bytes().chain(std::iter::once(0x1f)) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    format!("{hash:016x}")
}

/// The gate's decision, pure: `row` is the live ticket (`None` for a new one), `incoming_sig` the
/// `detail.sig` of the report, `last_daemon_report` the time of the ticket's newest daemon report.
pub fn verdict(
    row: Option<&TaskRow>,
    incoming_sig: Option<&str>,
    last_daemon_report: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Verdict {
    let Some(row) = row else {
        return Verdict::Report;
    };
    if row.parked_at.is_some() {
        return Verdict::Hold(Hold::Parked);
    }
    if row.report_count >= REPORT_COUNT_CAP {
        return Verdict::Hold(Hold::Saturated);
    }
    let stored = row.detail.get(SIG_FIELD).and_then(Value::as_str);
    if incoming_sig.is_some() && incoming_sig == stored {
        return Verdict::Hold(Hold::SameSig);
    }
    if last_daemon_report
        .is_some_and(|last| now - last < chrono::Duration::seconds(MIN_REPORT_GAP_SECONDS))
    {
        return Verdict::Hold(Hold::TooSoon);
    }
    Verdict::Report
}

/// The error a SESSION's report on a parked ticket gets: the owner decides, not another session.
pub fn session_refusal() -> sqlx::Error {
    sqlx::Error::Protocol("ticket parked; the owner decides".to_owned())
}

/// Asks the gate about a daemon report of `key` with `detail`. `Ok(None)`: report it. `Ok(Some(row))`:
/// held, `last_seen_at` is refreshed and `row` is the live ticket. Fails open to a report when the
/// ticket cannot be read: a lost report is worse than a repeated one.
pub async fn gate(
    pool: &SqlitePool,
    project_id: &str,
    key: &TaskKey,
    detail: &Value,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<TaskRow>> {
    let mut conn = pool.acquire().await?;
    let Some(row) = unresolved_by_key(&mut conn, project_id, key).await? else {
        return Ok(None);
    };
    let last: Option<String> = sqlx::query_scalar(
        "SELECT MAX(at) FROM task_claim_reports WHERE task_id = ? AND reporter_kind = 'daemon'",
    )
    .bind(row.id)
    .fetch_one(&mut *conn)
    .await?;
    let last = last
        .and_then(|at| DateTime::parse_from_rfc3339(&at).ok())
        .map(|at| at.with_timezone(&Utc));
    let incoming = detail.get(SIG_FIELD).and_then(Value::as_str);
    if verdict(Some(&row), incoming, last, now) == Verdict::Report {
        return Ok(None);
    }
    let seen = merge_detail(&row.detail, &json!({ LAST_SEEN_FIELD: stamp(now) }));
    sqlx::query("UPDATE task_claims SET detail = ? WHERE id = ?")
        .bind(seen.to_string())
        .bind(row.id)
        .execute(&mut *conn)
        .await?;
    Ok(Some(TaskRow {
        detail: seen,
        ..row
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_claims::machine::open_machine_ticket;
    use crate::task_claims::{Holder, HolderKind, NewTask, Reporter, TaskKind, store};
    use chrono::{Duration, TimeZone};

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 22, 10, 0, 0).unwrap()
    }

    fn key() -> TaskKey {
        crate::task_claims::machine::release_diverged_key()
    }

    async fn open(pool: &SqlitePool, sig: Option<&str>, now: DateTime<Utc>) -> TaskRow {
        let detail = match sig {
            Some(sig) => json!({ "sig": sig }),
            None => json!({}),
        };
        open_machine_ticket(
            pool,
            "proj",
            key(),
            "master advanced outside the queue".to_owned(),
            detail,
            Vec::new(),
            now,
        )
        .await
        .expect("open the machine ticket")
    }

    async fn rows(pool: &SqlitePool, task_id: i64) -> (i64, i64) {
        let reports: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM task_claim_reports WHERE task_id = ?")
                .bind(task_id)
                .fetch_one(pool)
                .await
                .unwrap();
        let events: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM task_claim_events WHERE task_id = ? AND event = 'reported'",
        )
        .bind(task_id)
        .fetch_one(pool)
        .await
        .unwrap();
        (reports, events)
    }

    async fn live(pool: &SqlitePool, now: DateTime<Utc>) -> TaskRow {
        store::live_by_key(pool, "proj", &key(), now)
            .await
            .unwrap()
            .expect("a live ticket")
    }

    fn row_with(report_count: i64, parked: bool, sig: Option<&str>) -> TaskRow {
        TaskRow {
            id: 1,
            project_id: "proj".to_owned(),
            key: key(),
            kind: TaskKind::Incident,
            title: "t".to_owned(),
            detail: sig.map_or_else(|| json!({}), |sig| json!({ "sig": sig })),
            guard_paths: Vec::new(),
            hint_paths: Vec::new(),
            status: crate::task_claims::Status::Open,
            holder_kind: None,
            holder_id: None,
            holder_worktree: None,
            lease_until: None,
            checked_sha: None,
            probe_lease_until: None,
            created_at: stamp(t0()),
            claimed_at: None,
            closed_at: None,
            close_note: None,
            linked_to: None,
            report_count,
            offered_to: None,
            offered_at: None,
            launch_attempts: 0,
            last_launch_at: None,
            parked_at: parked.then(|| stamp(t0())),
        }
    }

    #[test]
    fn sig_of_is_stable_and_sensitive_to_every_part() {
        assert_eq!(sig_of(&["a", "b"]), sig_of(&["a", "b"]));
        assert_ne!(sig_of(&["a", "b"]), sig_of(&["a", "c"]));
        assert_ne!(
            sig_of(&["ab", "c"]),
            sig_of(&["a", "bc"]),
            "the part boundary counts"
        );
        assert_eq!(sig_of(&["a"]).len(), 16);
    }

    #[test]
    fn the_verdict_holds_for_parked_saturated_same_sig_and_too_soon() {
        let now = t0() + Duration::hours(1);
        let old = Some(t0());
        assert_eq!(verdict(None, Some("a"), None, now), Verdict::Report);
        assert_eq!(
            verdict(Some(&row_with(1, true, Some("a"))), Some("b"), old, now),
            Verdict::Hold(Hold::Parked)
        );
        assert_eq!(
            verdict(Some(&row_with(100, false, None)), Some("b"), old, now),
            Verdict::Hold(Hold::Saturated)
        );
        assert_eq!(
            verdict(Some(&row_with(99, false, None)), Some("b"), old, now),
            Verdict::Report,
            "99 is still under the cap"
        );
        assert_eq!(
            verdict(Some(&row_with(1, false, Some("a"))), Some("a"), old, now),
            Verdict::Hold(Hold::SameSig)
        );
        assert_eq!(
            verdict(Some(&row_with(1, false, Some("a"))), Some("b"), old, now),
            Verdict::Report
        );
        assert_eq!(
            verdict(
                Some(&row_with(1, false, Some("a"))),
                Some("b"),
                Some(now - Duration::seconds(MIN_REPORT_GAP_SECONDS - 1)),
                now
            ),
            Verdict::Hold(Hold::TooSoon),
            "a new sig still waits for the gap"
        );
        assert_eq!(
            verdict(
                Some(&row_with(1, false, Some("a"))),
                Some("b"),
                Some(now - Duration::seconds(MIN_REPORT_GAP_SECONDS)),
                now
            ),
            Verdict::Report
        );
        assert_eq!(
            verdict(Some(&row_with(1, false, None)), None, old, now),
            Verdict::Report,
            "no sig on either side is never a same-sig hold"
        );
    }

    #[tokio::test]
    async fn the_same_sig_n_times_leaves_one_report_and_one_event() {
        let pool = crate::testdb::fresh_pool().await;
        let first = open(&pool, Some("s1"), t0()).await;
        for minute in [11, 22, 33, 44] {
            open(&pool, Some("s1"), t0() + Duration::minutes(minute)).await;
        }
        let ticket = live(&pool, t0()).await;
        assert_eq!(ticket.id, first.id);
        assert_eq!(ticket.report_count, 1);
        assert_eq!(rows(&pool, ticket.id).await, (1, 1));
        assert_eq!(
            ticket.detail[LAST_SEEN_FIELD],
            json!(stamp(t0() + Duration::minutes(44))),
            "only last_seen_at moves"
        );
        assert_eq!(ticket.detail[SIG_FIELD], json!("s1"));
    }

    #[tokio::test]
    async fn a_new_sig_reports_after_the_gap_and_not_before() {
        let pool = crate::testdb::fresh_pool().await;
        let first = open(&pool, Some("s1"), t0()).await;
        open(&pool, Some("s2"), t0() + Duration::minutes(5)).await;
        assert_eq!(rows(&pool, first.id).await, (1, 1), "5 min is too soon");
        open(&pool, Some("s2"), t0() + Duration::minutes(11)).await;
        let ticket = live(&pool, t0()).await;
        assert_eq!(ticket.report_count, 2);
        assert_eq!(rows(&pool, first.id).await, (2, 2));
        assert_eq!(
            ticket.detail[SIG_FIELD],
            json!("s2"),
            "the held report did not store its sig, so the report that followed did"
        );
        open(&pool, Some("s3"), t0() + Duration::minutes(12)).await;
        assert_eq!(rows(&pool, first.id).await, (2, 2), "the gap restarts");
    }

    #[tokio::test]
    async fn a_report_without_a_sig_still_waits_for_the_gap() {
        let pool = crate::testdb::fresh_pool().await;
        let first = open(&pool, None, t0()).await;
        open(&pool, None, t0() + Duration::minutes(1)).await;
        assert_eq!(rows(&pool, first.id).await, (1, 1));
        open(&pool, None, t0() + Duration::minutes(10)).await;
        assert_eq!(rows(&pool, first.id).await, (2, 2));
    }

    #[tokio::test]
    async fn a_parked_ticket_collects_no_daemon_reports() {
        let pool = crate::testdb::fresh_pool().await;
        let first = open(&pool, Some("s1"), t0()).await;
        sqlx::query("UPDATE task_claims SET parked_at = ? WHERE id = ?")
            .bind(stamp(t0()))
            .bind(first.id)
            .execute(&pool)
            .await
            .unwrap();
        open(&pool, Some("s2"), t0() + Duration::hours(2)).await;
        assert_eq!(live(&pool, t0()).await.report_count, 1);
        assert_eq!(rows(&pool, first.id).await, (1, 1));
    }

    #[tokio::test]
    async fn the_stored_report_count_saturates_at_the_cap() {
        let pool = crate::testdb::fresh_pool().await;
        let first = open(&pool, Some("s1"), t0()).await;
        sqlx::query("UPDATE task_claims SET report_count = 99 WHERE id = ?")
            .bind(first.id)
            .execute(&pool)
            .await
            .unwrap();
        open(&pool, Some("s2"), t0() + Duration::minutes(11)).await;
        assert_eq!(live(&pool, t0()).await.report_count, 100);
        assert_eq!(rows(&pool, first.id).await, (2, 2));
        open(&pool, Some("s3"), t0() + Duration::minutes(22)).await;
        open(&pool, Some("s4"), t0() + Duration::minutes(33)).await;
        assert_eq!(live(&pool, t0()).await.report_count, 100);
        assert_eq!(
            rows(&pool, first.id).await,
            (2, 2),
            "no row and no event past the cap"
        );
        assert_eq!(
            live(&pool, t0()).await.detail[LAST_SEEN_FIELD],
            json!(stamp(t0() + Duration::minutes(33)))
        );
    }

    fn agent_report(key: &str) -> NewTask {
        NewTask {
            key: crate::task_claims::keys::normalize(key, std::path::Path::new(""))
                .expect("a valid test key"),
            kind: TaskKind::Incident,
            title: "a test fails".to_owned(),
            detail: json!({}),
            guard_paths: Vec::new(),
            hint_paths: Vec::new(),
        }
    }

    fn session(id: &str) -> Holder {
        Holder {
            kind: HolderKind::Session,
            id: id.to_owned(),
            worktree: format!("/wt/{id}"),
        }
    }

    #[tokio::test]
    async fn an_agents_reports_are_not_gated() {
        let pool = crate::testdb::fresh_pool().await;
        let who = session("s1");
        for _ in 0..3 {
            store::report(
                &pool,
                "proj",
                agent_report("test:core/a.rs::t"),
                &Reporter::Holder(&who),
                "still failing",
                &[],
                false,
                None,
                t0(),
            )
            .await
            .expect("an agent's report");
        }
        let count: i64 =
            sqlx::query_scalar("SELECT report_count FROM task_claims WHERE task_key = ?")
                .bind("test:core/a.rs::t")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 3, "three immediate agent reports are three reports");
    }

    #[tokio::test]
    async fn a_session_report_on_a_parked_ticket_is_a_protocol_error() {
        let pool = crate::testdb::fresh_pool().await;
        let who = session("s1");
        let first = store::report(
            &pool,
            "proj",
            agent_report("test:core/a.rs::t"),
            &Reporter::Holder(&who),
            "failing",
            &[],
            false,
            None,
            t0(),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE task_claims SET parked_at = ? WHERE id = ?")
            .bind(stamp(t0()))
            .bind(first.task.id)
            .execute(&pool)
            .await
            .unwrap();
        let refused = store::report(
            &pool,
            "proj",
            agent_report("test:core/a.rs::t"),
            &Reporter::Holder(&who),
            "failing again",
            &[],
            false,
            None,
            t0() + Duration::minutes(1),
        )
        .await;
        match refused {
            Err(sqlx::Error::Protocol(message)) => assert!(message.contains("parked")),
            other => panic!("expected a Protocol error, got {other:?}"),
        }
        assert_eq!(
            rows(&pool, first.task.id).await,
            (1, 1),
            "nothing was written"
        );
    }
}
