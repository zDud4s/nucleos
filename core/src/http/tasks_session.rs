//! What `POST /tasks/session` tells one session about tickets (spec 2026-11-21-tickets-despacho-design,
//! section 3): only the tickets assigned to it, never a broadcast. A session sees a ticket if and only
//! if it holds it (`claimed`, holder = the session) or it is `open` with a live offer to it
//! (`assignment::offer_is_live`), plus the one `master-red` line every session gets. Parked tickets
//! are invisible. Each ticket carries the `ticket_context` block, under a header that says what the
//! session is expected to do. Nothing here looks at another session's tickets, so a change to B's
//! claim, offer or lease cannot change what A is told (D9).

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use crate::task_claims::store::{self, assignment};
use crate::task_claims::{
    Holder, HolderKind, MASTER_RED_KEY, Status, TaskKind, TaskRow, ticket_context,
};

const DO_NOT_MENTION: &str = "Do not mention it to other sessions.";

/// How a ticket reaches the session; it picks the header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
    Held,
    Offered,
    MasterRed,
}

/// The header above a ticket's block.
fn header(task: &TaskRow, reason: Reason) -> String {
    let id = task.id;
    match reason {
        Reason::Held => format!(
            "Ticket #{id} is assigned to you (you hold it). Work it, or call `task_decline` with a reason. {DO_NOT_MENTION}"
        ),
        Reason::Offered => format!(
            "Ticket #{id} is offered to you: claim it or decline it with `task_decline` and a reason. {DO_NOT_MENTION}"
        ),
        Reason::MasterRed => {
            format!("Ticket #{id}: master is red; claim it only if your task hit it.")
        }
    }
}

/// Why `task` is shown to `session`, or `None` when it is not for it. Pure but for `offer_live`,
/// which the caller resolved from the database for an open ticket offered to the session.
fn reason_for(task: &TaskRow, session: &Holder, offer_live: bool) -> Option<Reason> {
    if task.kind != TaskKind::Incident
        || task.parked_at.is_some()
        || !matches!(task.status, Status::Open | Status::Claimed)
    {
        return None;
    }
    if task
        .holder()
        .is_some_and(|holder| holder.same_owner(session))
    {
        return Some(Reason::Held);
    }
    if task.key.as_str() == MASTER_RED_KEY {
        return Some(Reason::MasterRed);
    }
    let offered_here = task.status == Status::Open
        && task
            .offered_to
            .as_ref()
            .is_some_and(|to| to.same_owner(session));
    (offered_here && offer_live).then_some(Reason::Offered)
}

/// One text per ticket assigned to `session_id` (oldest ticket first): header, then the context block.
/// Empty when the session has nothing, which is the common case and costs it no context.
pub(super) async fn assigned_tickets(
    pool: &SqlitePool,
    session_id: &str,
    project_id: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<Vec<String>> {
    let session = Holder {
        kind: HolderKind::Session,
        id: session_id.to_owned(),
        worktree: String::new(),
    };
    let mut rows = store::list_live(pool, project_id, now).await?;
    rows.sort_by_key(|task| task.id);
    let mut out = Vec::new();
    for task in rows {
        let offer_live = match task.offered_to.as_ref() {
            Some(to) if task.status == Status::Open && to.same_owner(&session) => {
                let mut conn = pool.acquire().await?;
                assignment::offer_is_live(&mut conn, &task, to, now).await?
            }
            _ => false,
        };
        let Some(reason) = reason_for(&task, &session, offer_live) else {
            continue;
        };
        let block = ticket_context::block(pool, &task).await?;
        out.push(format!("{}\n{block}", header(&task, reason)));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_claims::{sessions, testing};
    use chrono::Duration;

    async fn incident(pool: &SqlitePool, key: &str, at: DateTime<Utc>) -> TaskRow {
        let new = testing::new_task(key, TaskKind::Incident);
        store::create_or_adopt_open(pool, "alpha", new, at)
            .await
            .unwrap()
    }

    fn session(id: &str) -> Holder {
        Holder {
            kind: HolderKind::Session,
            id: id.to_owned(),
            worktree: format!("/wt/{id}"),
        }
    }

    async fn live(pool: &SqlitePool, id: &str, at: DateTime<Utc>) {
        sessions::touch_session(pool, id, &format!("/wt/{id}"), "alpha", at)
            .await
            .unwrap();
    }

    async fn offer(pool: &SqlitePool, task: i64, to: &Holder, at: DateTime<Utc>) {
        sqlx::query("UPDATE task_claims SET offered_to = ?, offered_at = ? WHERE id = ?")
            .bind(
                serde_json::json!({"kind": to.kind.as_str(), "id": to.id, "worktree": to.worktree})
                    .to_string(),
            )
            .bind(crate::execution::wave::stamp(at))
            .bind(task)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn seen_by(pool: &SqlitePool, id: &str, now: DateTime<Utc>) -> Vec<String> {
        assigned_tickets(pool, id, "alpha", now).await.unwrap()
    }

    #[tokio::test]
    async fn a_session_without_tickets_gets_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc::now();
        incident(&pool, "conflict:a->b", now).await;
        live(&pool, "a", now).await;
        assert!(seen_by(&pool, "a", now).await.is_empty());
    }

    #[tokio::test]
    async fn master_red_alone_is_one_line_for_every_session() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc::now();
        let red = incident(&pool, MASTER_RED_KEY, now).await;
        for id in ["a", "b"] {
            live(&pool, id, now).await;
            let lines = seen_by(&pool, id, now).await;
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(
                lines[0].contains("master is red; claim it only if your task hit it"),
                "{lines:?}"
            );
            assert!(lines[0].contains(&format!("#{} `master-red`", red.id)));
            assert!(lines[0].contains("done when: verify is green"));
        }
    }

    #[tokio::test]
    async fn an_offer_shows_to_the_offered_session_only_with_header_and_block() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc::now();
        let task = incident(&pool, "conflict:a->b", now).await;
        live(&pool, "a", now).await;
        live(&pool, "b", now).await;
        offer(&pool, task.id, &session("b"), now).await;
        assert!(
            seen_by(&pool, "a", now).await.is_empty(),
            "A does not see B's"
        );
        let lines = seen_by(&pool, "b", now).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("is offered to you"), "{lines:?}");
        assert!(lines[0].contains("`task_decline`"));
        assert!(lines[0].contains("conflict:a->b"));
        assert!(lines[0].contains("done when: merge src->dst is clean"));
    }

    #[tokio::test]
    async fn an_expired_or_orphaned_offer_is_not_shown() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc::now();
        let task = incident(&pool, "conflict:a->b", now).await;
        live(&pool, "b", now).await;
        offer(&pool, task.id, &session("b"), now).await;
        let late = now + Duration::seconds(assignment::OFFER_TTL_SECONDS + 1);
        live(&pool, "b", late).await;
        assert!(seen_by(&pool, "b", late).await.is_empty(), "TTL passed");

        // Fresh offer to a session that is no longer alive.
        offer(&pool, task.id, &session("gone"), late).await;
        assert!(seen_by(&pool, "gone", late).await.is_empty());
    }

    #[tokio::test]
    async fn a_held_ticket_shows_to_its_holder_only() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc::now();
        let task = incident(&pool, "direct-write:core/x", now).await;
        live(&pool, "a", now).await;
        live(&pool, "b", now).await;
        // Hand the ticket to `b` as the daemon's offer, then let `b` take it.
        offer(&pool, task.id, &session("b"), now).await;
        let won = store::claim_by_id(&pool, task.id, &session("b"), now)
            .await
            .unwrap();
        assert!(won.is_won(), "{won:?}");
        assert!(seen_by(&pool, "a", now).await.is_empty());
        let lines = seen_by(&pool, "b", now).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("you hold it"), "{lines:?}");
    }

    #[tokio::test]
    async fn a_parked_ticket_never_shows() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc::now();
        let task = incident(&pool, "conflict:a->b", now).await;
        let red = incident(&pool, MASTER_RED_KEY, now).await;
        live(&pool, "b", now).await;
        offer(&pool, task.id, &session("b"), now).await;
        sqlx::query("UPDATE task_claims SET parked_at = ? WHERE id IN (?, ?)")
            .bind(crate::execution::wave::stamp(now))
            .bind(task.id)
            .bind(red.id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(seen_by(&pool, "b", now).await.is_empty());
    }

    #[tokio::test]
    async fn another_sessions_lease_expiry_does_not_change_this_sessions_digest() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc::now();
        let mine = incident(&pool, "conflict:a->b", now).await;
        let theirs = incident(&pool, "direct-write:core/x", now).await;
        live(&pool, "a", now).await;
        live(&pool, "b", now).await;
        offer(&pool, mine.id, &session("a"), now).await;
        offer(&pool, theirs.id, &session("b"), now).await;
        assert!(
            store::claim_by_id(&pool, mine.id, &session("a"), now)
                .await
                .unwrap()
                .is_won()
        );
        assert!(
            store::claim_by_id(&pool, theirs.id, &session("b"), now)
                .await
                .unwrap()
                .is_won()
        );
        let before = seen_by(&pool, "a", now).await;
        assert_eq!(before.len(), 1, "{before:?}");

        // B's lease runs out (claimed -> open); A keeps touching the daemon.
        // A touches mid-way, while its lease is still valid, so it is renewed past `later`.
        let lease = crate::task_claims::SESSION_LEASE_SECONDS;
        live(&pool, "a", now + Duration::seconds(lease / 2)).await;
        let later = now + Duration::seconds(lease + 1);
        live(&pool, "a", later).await;
        let reopened = store::reopen_lapsed(&pool, later).await.unwrap();
        assert!(reopened > 0, "B's claim must have lapsed");
        assert_eq!(seen_by(&pool, "a", later).await, before);
    }
}
