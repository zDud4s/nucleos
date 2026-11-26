//! The offer sweep (spec 2026-11-21-tickets-despacho-design, section 4.4-4.5): what `launch::tick`
//! does to the offers of the `open`, unparked tickets before it decides any launch.
//!
//! For every such ticket without a live tree reservation:
//!
//! 1. an offer that is no longer live (`assignment::offer_is_live`: past `OFFER_TTL_SECONDS` or the
//!    offeree gone) is withdrawn as an implicit decline: an `offer_expired` event whose holder is the
//!    offeree, which `competence::declined_set` counts, and the ticket is routed again;
//! 2. a ticket with no offer is passed through `offers::route` on every sweep, so a candidate that
//!    appeared after the ticket was opened is found. `route` only notifies a new offer, so a ticket that
//!    stays unrouted (or already offered) produces no repeated notice;
//! 3. a key the daemon never launches (`launch::auto_launchable`, less `master-red`, which every session
//!    may claim) with no live offer left, and nobody to offer it to (`AllDeclined`/`NoCandidates`, or an
//!    offer that expired after `LAUNCH_AFTER_SECONDS`), is parked with `launch::park_with`: `parked_at`,
//!    a `parked` event and the ownerless decision `ticket-<id>`. It is never launched.
//!
//! `master-red` is neither routed nor parked: an offer is binding, and that row belongs to everybody.

use chrono::{DateTime, Duration, Utc};
use sqlx::SqlitePool;

use super::launch::{LAUNCH_AFTER_SECONDS, auto_launchable, park_with};
use super::offers::{self, Routed};
use super::store::assignment::offer_is_live;
use super::store::{self, begin, encode_holder, record_event_on};
use super::{Holder, MASTER_RED_KEY, Status, TaskRow};

/// One sweep over the `open`, unparked tickets. A ticket whose step fails is logged and the others
/// still run.
pub async fn sweep(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<()> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM task_claims
         WHERE status = 'open' AND parked_at IS NULL AND task_key != ? ORDER BY id",
    )
    .bind(MASTER_RED_KEY)
    .fetch_all(pool)
    .await?;
    for id in ids {
        if let Err(error) = step(pool, id, now).await {
            tracing::warn!(%error, task_id = id, "offer sweep step failed");
        }
    }
    Ok(())
}

async fn load(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<TaskRow>> {
    let mut conn = pool.acquire().await?;
    store::row_by_id(&mut conn, id).await
}

/// Whether a tree job reserved for the ticket (`ticket-<id>-<k>`) is still running: its nodes claim it,
/// nobody is offered it.
async fn reserved_for_tree(pool: &SqlitePool, id: i64) -> sqlx::Result<bool> {
    let found: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM tree_jobs WHERE id LIKE ? AND state != 'finished')",
    )
    .bind(format!("ticket-{id}-%"))
    .fetch_one(pool)
    .await?;
    Ok(found != 0)
}

/// Whether the ticket is older than the global ceiling, [`LAUNCH_AFTER_SECONDS`].
fn past_ceiling(task: &TaskRow, now: DateTime<Utc>) -> bool {
    DateTime::parse_from_rfc3339(&task.created_at)
        .is_ok_and(|at| now - at.with_timezone(&Utc) >= Duration::seconds(LAUNCH_AFTER_SECONDS))
}

/// Pure: park a key the daemon does not launch, given what routing answered (`None`: not routed, the
/// offer had just expired) and the ticket's age.
fn should_park(launchable: bool, routed: Option<&Routed>, past_ceiling: bool) -> bool {
    if launchable {
        return false;
    }
    match routed {
        Some(Routed::NoCandidates | Routed::AllDeclined) => true,
        Some(Routed::Offered(_)) => false,
        None => past_ceiling,
    }
}

async fn step(pool: &SqlitePool, id: i64, now: DateTime<Utc>) -> sqlx::Result<()> {
    let Some(task) = load(pool, id).await? else {
        return Ok(());
    };
    if task.status != Status::Open
        || task.parked_at.is_some()
        || reserved_for_tree(pool, id).await?
    {
        return Ok(());
    }
    let launchable = auto_launchable(task.key.as_str());
    if let Some(to) = task.offered_to.as_ref() {
        let live = {
            let mut conn = pool.acquire().await?;
            offer_is_live(&mut conn, &task, to, now).await?
        };
        if live || !expire(pool, &task, to, now).await? {
            return Ok(());
        }
        if should_park(launchable, None, past_ceiling(&task, now)) {
            return park(pool, &task, now).await;
        }
    }
    let routed = offers::route(pool, id, now).await?;
    if should_park(launchable, Some(&routed), false) {
        return park(pool, &task, now).await;
    }
    Ok(())
}

/// Withdraws the offer as an implicit decline (single flight on the offeree): `true` when this sweep did.
async fn expire(
    pool: &SqlitePool,
    task: &TaskRow,
    to: &Holder,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let mut tx = begin(pool).await?;
    let won = sqlx::query(
        "UPDATE task_claims SET offered_to = NULL, offered_at = NULL
         WHERE id = ? AND status = 'open' AND offered_to = ?",
    )
    .bind(task.id)
    .bind(encode_holder(to))
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if won == 0 {
        return Ok(false);
    }
    let note = format!(
        "offer to {}:{} expired (offered at {})",
        to.kind.as_str(),
        to.id,
        task.offered_at.as_deref().unwrap_or("?")
    );
    record_event_on(&mut tx, task.id, "offer_expired", Some(to), &note, now).await?;
    tx.commit().await?;
    Ok(true)
}

async fn park(pool: &SqlitePool, task: &TaskRow, now: DateTime<Utc>) -> sqlx::Result<()> {
    let question = format!(
        "Ticket #{} {} {} needs an owner: nobody can take it and the daemon does not launch it. \
         Pick an owner or close it.",
        task.id,
        task.key.as_str(),
        task.title
    );
    park_with(
        pool,
        task,
        now,
        "no owner available and the key is never launched",
        &question,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::wave::stamp;
    use crate::task_claims::launch::{LaunchKind, TicketLauncher, tick};
    use crate::task_claims::{HolderKind, TaskKind, testing};
    use async_trait::async_trait;
    use chrono::TimeZone;

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 7, 10, 0, 0).unwrap()
    }

    fn mins(n: i64) -> Duration {
        Duration::minutes(n)
    }

    /// A launcher that fails the test when asked to launch.
    struct NoLaunch;

    #[async_trait]
    impl TicketLauncher for NoLaunch {
        async fn launch(&self, task: &TaskRow, _: LaunchKind, _: i64) -> Result<String, String> {
            panic!("ticket {} must not be launched", task.id)
        }
    }

    async fn ticket(pool: &SqlitePool, key: &str) -> i64 {
        let mut new = testing::new_task(key, TaskKind::Declared);
        new.guard_paths = vec!["core/a.rs".to_owned()];
        store::create_or_adopt_open(pool, "alpha", new, t0())
            .await
            .unwrap()
            .id
    }

    /// A session seen at `seen`, owning `core/a.rs` through a running work node updated at `updated`.
    async fn competent_session(pool: &SqlitePool, id: &str, seen: DateTime<Utc>, updated: &str) {
        sqlx::query(
            "INSERT INTO task_sessions (session_id, project_id, worktree, last_seen)
             VALUES (?, 'alpha', ?, ?)",
        )
        .bind(id)
        .bind(format!("/wt/{id}"))
        .bind(stamp(seen))
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO work_nodes (id, project_id, root_id, depth, kind, title, goal, status,
                                     owned_paths, run_id, session_id, created_at, updated_at)
             VALUES (?, 'alpha', ?, 0, 'leaf', ?, 'goal', 'running', '[\"core/a.rs\"]', NULL, ?, 't', ?)",
        )
        .bind(format!("n-{id}"))
        .bind(format!("n-{id}"))
        .bind(format!("node {id}"))
        .bind(id)
        .bind(updated)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn row(pool: &SqlitePool, id: i64) -> TaskRow {
        load(pool, id).await.unwrap().unwrap()
    }

    fn offeree(row: &TaskRow) -> Option<String> {
        row.offered_to.as_ref().map(|to| to.id.clone())
    }

    /// `(event, holder_id)` of the ticket's events after `created`.
    async fn events(pool: &SqlitePool, id: i64) -> Vec<(String, Option<String>)> {
        sqlx::query_as(
            "SELECT event, holder_id FROM task_claim_events
             WHERE task_id = ? AND event != 'created' ORDER BY id",
        )
        .bind(id)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    fn ev(name: &str, who: &str) -> (String, Option<String>) {
        (name.to_owned(), Some(who.to_owned()))
    }

    #[test]
    fn should_park_only_unlaunchable_keys_with_nobody_to_offer_to() {
        assert!(!should_park(true, Some(&Routed::NoCandidates), true));
        assert!(should_park(false, Some(&Routed::NoCandidates), false));
        assert!(should_park(false, Some(&Routed::AllDeclined), false));
        let to = Holder {
            kind: HolderKind::Session,
            id: "s1".to_owned(),
            worktree: String::new(),
        };
        assert!(!should_park(false, Some(&Routed::Offered(to)), true));
        assert!(should_park(false, None, true));
        assert!(!should_park(false, None, false));
    }

    #[tokio::test]
    async fn an_expired_offer_is_an_implicit_decline_and_the_ticket_is_routed_again() {
        let pool = crate::testdb::fresh_pool().await;
        let id = ticket(&pool, "file:core/a.rs").await;
        competent_session(&pool, "s1", t0(), "2026-11-07T09:30:00Z").await;
        competent_session(&pool, "s2", t0() + mins(10), "2026-11-07T09:00:00Z").await;
        sweep(&pool, t0()).await.unwrap();
        assert_eq!(offeree(&row(&pool, id).await).as_deref(), Some("s1"));

        // Inside the TTL nothing moves.
        sweep(&pool, t0() + mins(5)).await.unwrap();
        assert_eq!(events(&pool, id).await, [ev("offered", "s1")]);

        // Past it the offer lapses, s1 counts as declined and s2 is next.
        sweep(&pool, t0() + mins(11)).await.unwrap();
        assert_eq!(offeree(&row(&pool, id).await).as_deref(), Some("s2"));
        assert_eq!(
            events(&pool, id).await,
            [
                ev("offered", "s1"),
                ev("offer_expired", "s1"),
                ev("offered", "s2")
            ]
        );
    }

    #[tokio::test]
    async fn an_offer_whose_session_died_expires_before_its_ttl() {
        let pool = crate::testdb::fresh_pool().await;
        let id = ticket(&pool, "file:core/a.rs").await;
        competent_session(&pool, "s1", t0(), "2026-11-07T09:30:00Z").await;
        sweep(&pool, t0()).await.unwrap();
        // s1 was last seen at t0; its 30-minute lease lapsed, the 10-minute TTL has not.
        sweep(&pool, t0() + mins(31)).await.unwrap();
        let log = events(&pool, id).await;
        assert!(log.contains(&ev("offer_expired", "s1")), "{log:?}");
        assert_eq!(offeree(&row(&pool, id).await), None);
    }

    #[tokio::test]
    async fn a_candidate_that_appears_after_creation_gets_the_ticket_without_repeats() {
        let pool = crate::testdb::fresh_pool().await;
        let id = ticket(&pool, "file:core/a.rs").await;
        sweep(&pool, t0()).await.unwrap();
        sweep(&pool, t0() + mins(1)).await.unwrap();
        assert!(events(&pool, id).await.is_empty(), "no candidate, no event");

        competent_session(&pool, "s1", t0() + mins(1), "2026-11-07T09:30:00Z").await;
        sweep(&pool, t0() + mins(2)).await.unwrap();
        sweep(&pool, t0() + mins(3)).await.unwrap();
        sweep(&pool, t0() + mins(4)).await.unwrap();
        assert_eq!(offeree(&row(&pool, id).await).as_deref(), Some("s1"));
        assert_eq!(
            events(&pool, id).await,
            [ev("offered", "s1")],
            "one notice, however many sweeps"
        );
    }

    #[tokio::test]
    async fn an_unlaunchable_key_without_candidates_is_parked_with_a_decision_and_never_launched() {
        let pool = crate::testdb::fresh_pool().await;
        let mut ids = Vec::new();
        for key in [
            "migration:master:0286",
            "direct-write:core/a.rs",
            "release-diverged",
            "remote-diverged:master",
        ] {
            ids.push(ticket(&pool, key).await);
        }
        for at in [0, 1, 20, 40] {
            tick(&pool, &NoLaunch, t0() + mins(at)).await.unwrap();
        }
        for id in &ids {
            let task = row(&pool, *id).await;
            assert_eq!(task.parked_at, Some(stamp(t0())), "{}", task.key);
            assert_eq!(task.launch_attempts, 0);
            let names: Vec<String> = events(&pool, *id).await.into_iter().map(|e| e.0).collect();
            assert_eq!(names, ["parked"], "{}", task.key);
        }
        let decisions: Vec<(String, Option<String>, String)> =
            sqlx::query_as("SELECT id, tree_id, question FROM decisions ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(decisions.len(), ids.len());
        for id in ids {
            let (_, tree, question) = decisions
                .iter()
                .find(|d| d.0 == format!("ticket-{id}"))
                .expect("one decision per parked ticket");
            assert_eq!(tree, &None);
            assert!(!question.contains("launched twice"), "{question}");
        }
    }

    #[tokio::test]
    async fn an_unlaunchable_key_with_a_live_offer_is_not_parked() {
        let pool = crate::testdb::fresh_pool().await;
        let id = ticket(&pool, "direct-write:core/a.rs").await;
        competent_session(&pool, "s1", t0(), "2026-11-07T09:30:00Z").await;
        sweep(&pool, t0()).await.unwrap();
        sweep(&pool, t0() + mins(5)).await.unwrap();
        let task = row(&pool, id).await;
        assert_eq!(task.parked_at, None);
        assert_eq!(offeree(&task).as_deref(), Some("s1"));
    }

    #[tokio::test]
    async fn an_unlaunchable_key_whose_only_candidate_let_the_offer_expire_is_parked() {
        let pool = crate::testdb::fresh_pool().await;
        let id = ticket(&pool, "direct-write:core/a.rs").await;
        competent_session(&pool, "s1", t0(), "2026-11-07T09:30:00Z").await;
        sweep(&pool, t0()).await.unwrap();
        sweep(&pool, t0() + mins(11)).await.unwrap();
        let task = row(&pool, id).await;
        assert_eq!(task.parked_at, Some(stamp(t0() + mins(11))));
        let names: Vec<String> = events(&pool, id).await.into_iter().map(|e| e.0).collect();
        assert_eq!(names, ["offered", "offer_expired", "parked"]);
    }

    #[tokio::test]
    async fn master_red_and_launchable_keys_are_never_parked_by_the_sweep() {
        let pool = crate::testdb::fresh_pool().await;
        let red = ticket(&pool, MASTER_RED_KEY).await;
        let file = ticket(&pool, "file:core/a.rs").await;
        for at in [0, 20, 40] {
            sweep(&pool, t0() + mins(at)).await.unwrap();
        }
        assert_eq!(row(&pool, red).await.parked_at, None);
        assert_eq!(row(&pool, file).await.parked_at, None);
        assert!(events(&pool, red).await.is_empty());
    }
}
