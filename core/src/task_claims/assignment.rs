//! Binding assignment (spec 2026-11-21-tickets-despacho, section 4.1-4.3): which claims an
//! interactive claimer is refused.
//!
//! [`check`] is called by `store::claim` and `store::claim_by_id` before the compare-and-swap. It only
//! ever refuses a `Session`, `Run` or `Job` claimer; the postgate and verify claims that share the same
//! CAS are never refused. It refuses, in this order:
//!
//! 1. a ticket reserved for a live tree (`tree_jobs` `ticket-<id>-<k>`, not `finished`) when the claimer
//!    is not a node of that tree;
//! 2. a ticket with a live offer to somebody else (`offered_at + OFFER_TTL_SECONDS > now` and the
//!    offeree still alive);
//! 3. a machine key (`is_machine`, less `master-red` and `fmt:`, which have their own owners) that is
//!    neither offered to the claimer nor reserved for its tree: `not_assigned`, but only while the
//!    postgate can still dispatch it. The daemon never dispatched it (no offer, no launch, older than
//!    `OFFER_TTL_SECONDS`), or it is parked, or it has sat for `UNASSIGNED_TTL_SECONDS` since creation
//!    with no launch inside that window: then it is nobody's any more and an interactive claimer may
//!    take it (tickets #238 and #240: a daemon key stayed `not_assigned` for hours).
//!
//! A node of the reserved tree is assigned by definition and passes 2 and 3.

use chrono::{DateTime, Duration, Utc};
use sqlx::SqliteConnection;

use crate::execution::wave::stamp;
use crate::task_claims::store::{job_is_live, run_is_live};
use crate::task_claims::{
    ClaimOutcome, Holder, HolderKind, SESSION_LEASE_SECONDS, Status, TaskRow,
};

/// How long an offer binds: an offer is live while `offered_at + OFFER_TTL_SECONDS > now` and the
/// offered holder is alive.
pub const OFFER_TTL_SECONDS: i64 = 600;

/// How long an unassigned machine key keeps refusing interactive claimers: the postgate has had this
/// long (since creation, and since its last launch) to dispatch or offer it.
pub const UNASSIGNED_TTL_SECONDS: i64 = 1800;

/// Why a claim was refused. `Display` is the message the `Lost` answer carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// Reserved for the tree job with this id.
    ReservedForTree(String),
    /// Offered to this holder and the offer is live.
    OfferedTo(Holder),
    /// A daemon-opened key nobody assigned to the claimer.
    NotAssigned,
}

impl std::fmt::Display for Reason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReservedForTree(id) => write!(f, "reserved for tree {id}"),
            Self::OfferedTo(to) => write!(f, "offered to {}:{}", to.kind.as_str(), to.id),
            Self::NotAssigned => f.write_str("not_assigned"),
        }
    }
}

/// A refused claim: the reason and the holder the `Lost` answer names (the offeree, a `job` holder
/// carrying the tree id, or a `postgate` holder `not_assigned`, since the store's `Lost` has no free text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub reason: Reason,
    pub holder: Holder,
}

impl Refusal {
    /// The `Lost` answer for the refused `row`; a refused claimer sees no similar tickets.
    pub fn into_outcome(self, row: TaskRow) -> ClaimOutcome {
        ClaimOutcome::Lost {
            task: row,
            holder: self.holder,
            similar: Vec::new(),
        }
    }
}

fn pseudo(kind: HolderKind, id: &str) -> Holder {
    Holder {
        kind,
        id: id.to_owned(),
        worktree: String::new(),
    }
}

/// `master-red` and `fmt:` are machine keys with their own owner (verify, postgate): exempt.
fn needs_assignment(row: &TaskRow) -> bool {
    row.key.is_machine() && !matches!(row.key.prefix(), "master-red" | "fmt")
}

/// A machine key the daemon never dispatched: no offer, no launch, and older than an offer's TTL. The
/// `not_assigned` placeholder must not block such a ticket for ever (ticket #238 stayed open 3h with
/// `launch_attempts` 0): once the dispatcher has had its window, any claimer may take it.
fn dispatch_stalled(row: &TaskRow, now: DateTime<Utc>) -> bool {
    let fresh = stamp(now - Duration::seconds(OFFER_TTL_SECONDS));
    row.offered_to.is_none()
        && row.launch_attempts == 0
        && row.created_at.as_str() <= fresh.as_str()
}

/// Whether `at` is at least [`UNASSIGNED_TTL_SECONDS`] before `now`. An unreadable stamp never is.
fn older_than_ttl(at: &str, now: DateTime<Utc>) -> bool {
    DateTime::parse_from_rfc3339(at)
        .is_ok_and(|at| now - at.with_timezone(&Utc) >= Duration::seconds(UNASSIGNED_TTL_SECONDS))
}

/// Whether the postgate has given up on an unassigned machine key: it is parked, or it is old and
/// has had no launch inside the TTL.
fn abandoned(row: &TaskRow, now: DateTime<Utc>) -> bool {
    row.parked_at.is_some()
        || (older_than_ttl(&row.created_at, now)
            && match row.last_launch_at.as_deref() {
                Some(at) => older_than_ttl(at, now),
                // Launched but never stamped: somebody is on it, unlike a key never launched.
                None => row.launch_attempts == 0,
            })
}

/// The refusal for `holder` claiming `row`, or `None` when the claim may go on to the CAS.
pub(super) async fn check(
    conn: &mut SqliteConnection,
    row: &TaskRow,
    holder: &Holder,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<Refusal>> {
    if !matches!(
        holder.kind,
        HolderKind::Session | HolderKind::Run | HolderKind::Job
    ) {
        return Ok(None);
    }
    if !matches!(row.status, Status::Open | Status::Claimed)
        || row
            .holder()
            .is_some_and(|current| current.same_owner(holder))
    {
        return Ok(None);
    }
    if let Some(tree) = reserved_tree(conn, row.id).await? {
        if is_tree_node(conn, &tree, holder).await? {
            return Ok(None);
        }
        return Ok(Some(Refusal {
            holder: pseudo(HolderKind::Job, &tree),
            reason: Reason::ReservedForTree(tree),
        }));
    }
    let offeree = row.offered_to.as_ref();
    if let Some(to) = offeree
        && !to.same_owner(holder)
        && offer_is_live(conn, row, to, now).await?
    {
        return Ok(Some(Refusal {
            holder: to.clone(),
            reason: Reason::OfferedTo(to.clone()),
        }));
    }
    if needs_assignment(row)
        && !offeree.is_some_and(|to| to.same_owner(holder))
        && !dispatch_stalled(row, now)
        && !abandoned(row, now)
    {
        return Ok(Some(Refusal {
            holder: pseudo(HolderKind::Postgate, "not_assigned"),
            reason: Reason::NotAssigned,
        }));
    }
    Ok(None)
}

/// A live offer: inside its TTL and the offeree still alive (`min(OFFER_TTL, live session)`).
pub async fn offer_is_live(
    conn: &mut SqliteConnection,
    row: &TaskRow,
    to: &Holder,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let fresh = stamp(now - Duration::seconds(OFFER_TTL_SECONDS));
    if !row
        .offered_at
        .as_deref()
        .is_some_and(|at| at > fresh.as_str())
    {
        return Ok(false);
    }
    match to.kind {
        HolderKind::Session => {
            let seen = stamp(now - Duration::seconds(SESSION_LEASE_SECONDS));
            let found: i64 = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM task_sessions WHERE session_id = ? AND last_seen >= ?)",
            )
            .bind(&to.id)
            .bind(seen)
            .fetch_one(conn)
            .await?;
            Ok(found != 0)
        }
        HolderKind::Run => run_is_live(conn, &to.id).await,
        HolderKind::Job => job_is_live(conn, &to.id).await,
        HolderKind::Postgate | HolderKind::Verify => Ok(true),
    }
}

/// The id of a non-finished tree job reserved for ticket `task_id` (`ticket-<id>-<k>`).
pub(in crate::task_claims) async fn reserved_tree(
    conn: &mut SqliteConnection,
    task_id: i64,
) -> sqlx::Result<Option<String>> {
    // A conflict ticket of a branch that a ticket's tree carries (`fix/ticket-N`) is covered by the
    // tree of N: it must not get a tree of its own while that one is live.
    let key: Option<String> = sqlx::query_scalar("SELECT task_key FROM task_claims WHERE id = ?")
        .bind(task_id)
        .fetch_optional(&mut *conn)
        .await?;
    let mut owners = vec![task_id];
    if let Some(parent) = key
        .as_deref()
        .and_then(crate::task_claims::machine::conflict_source)
        .and_then(crate::task_claims::machine::branch_ticket)
    {
        owners.push(parent);
    }
    for owner in owners {
        // GLOB, as `launch::ticket_tree_is_live` does: the attempt must be a number, so a longer or
        // odd id is never taken for this ticket's tree.
        let tree: Option<String> =
            sqlx::query_scalar("SELECT id FROM tree_jobs WHERE id GLOB ? AND state != ? LIMIT 1")
                .bind(format!("ticket-{owner}-[0-9]*"))
                .bind(crate::tree_job::model::JOB_TERMINAL_STATE)
                .fetch_optional(&mut *conn)
                .await?;
        if tree.is_some() {
            return Ok(tree);
        }
    }
    Ok(None)
}

/// Whether the claimer is a node of the tree: its run (or, for a `job` holder, one of the job's runs)
/// is the `run_id` of a `work_nodes` row linked to the tree. A session is never a node.
async fn is_tree_node(
    conn: &mut SqliteConnection,
    tree: &str,
    holder: &Holder,
) -> sqlx::Result<bool> {
    let sql = match holder.kind {
        HolderKind::Run => {
            "SELECT EXISTS(SELECT 1 FROM work_nodes WHERE tree_job_id = ? AND run_id = ?)"
        }
        HolderKind::Job => {
            "SELECT EXISTS(SELECT 1 FROM work_nodes WHERE tree_job_id = ? AND run_id IN
                (SELECT CAST(id AS TEXT) FROM runs WHERE job_id = ?))"
        }
        _ => return Ok(false),
    };
    let found: i64 = sqlx::query_scalar(sql)
        .bind(tree)
        .bind(&holder.id)
        .fetch_one(conn)
        .await?;
    Ok(found != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_claims::store::{self, encode_holder};
    use crate::task_claims::{TaskKind, testing};
    use chrono::TimeZone;
    use sqlx::SqlitePool;

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 21, 10, 0, 0).unwrap()
    }

    fn holder(kind: HolderKind, id: &str) -> Holder {
        Holder {
            kind,
            id: id.to_owned(),
            worktree: format!("/wt/{id}"),
        }
    }

    fn session(id: &str) -> Holder {
        holder(HolderKind::Session, id)
    }

    async fn seen(pool: &SqlitePool, id: &str, at: DateTime<Utc>) {
        sqlx::query(
            "INSERT INTO task_sessions (session_id, project_id, worktree, last_seen)
             VALUES (?, 'alpha', ?, ?)",
        )
        .bind(id)
        .bind(format!("/wt/{id}"))
        .bind(stamp(at))
        .execute(pool)
        .await
        .unwrap();
    }

    /// An `open` ticket of `kind` with `key`, created the way the daemon or an agent would.
    async fn ticket(pool: &SqlitePool, key: &str, kind: TaskKind) -> i64 {
        let mut new = testing::new_task(key, kind);
        new.guard_paths = vec!["core/a.rs".to_owned()];
        store::create_or_adopt_open(pool, "alpha", new, t0())
            .await
            .unwrap()
            .id
    }

    async fn offer(pool: &SqlitePool, id: i64, to: &Holder, at: DateTime<Utc>) {
        sqlx::query("UPDATE task_claims SET offered_to = ?, offered_at = ? WHERE id = ?")
            .bind(encode_holder(to))
            .bind(stamp(at))
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn insert_run(pool: &SqlitePool) -> i64 {
        sqlx::query("INSERT INTO runs (prompt, status, created_at) VALUES ('x', 'running', 't')")
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid()
    }

    async fn tree(pool: &SqlitePool, id: &str, state: &str, node_run: Option<i64>) {
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, created_at, updated_at)
             VALUES (?, ?, 'g', ?, '{}', 't', 't')",
        )
        .bind(id)
        .bind(format!("root-{id}"))
        .bind(state)
        .execute(pool)
        .await
        .unwrap();
        if let Some(run) = node_run {
            sqlx::query(
                "INSERT INTO work_nodes (id, project_id, root_id, depth, kind, title, goal, status,
                                         owned_paths, run_id, tree_job_id, created_at, updated_at)
                 VALUES (?, 'alpha', ?, 0, 'leaf', 't', 'g', 'running', '[]', ?, ?, 't', 't')",
            )
            .bind(format!("node-{id}"))
            .bind(format!("root-{id}"))
            .bind(run.to_string())
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    async fn by_id(pool: &SqlitePool, id: i64, who: &Holder) -> ClaimOutcome {
        store::claim_by_id(pool, id, who, t0()).await.unwrap()
    }

    #[tokio::test]
    async fn a_live_offer_refuses_another_session_and_the_offeree_wins() {
        let pool = crate::testdb::fresh_pool().await;
        let id = ticket(&pool, "file:core/a.rs", TaskKind::Declared).await;
        seen(&pool, "s1", t0()).await;
        offer(&pool, id, &session("s1"), t0()).await;

        let lost = by_id(&pool, id, &session("stranger")).await;
        let ClaimOutcome::Lost { holder, .. } = lost else {
            panic!("a live offer binds")
        };
        assert_eq!(holder, session("s1"), "the Lost names the offeree");

        let ClaimOutcome::Won { task, .. } = by_id(&pool, id, &session("s1")).await else {
            panic!("the offeree claims")
        };
        assert_eq!(task.offered_to, None, "claiming clears the offer");
    }

    #[tokio::test]
    async fn an_expired_offer_or_a_dead_offeree_does_not_bind() {
        let pool = crate::testdb::fresh_pool().await;
        let old = ticket(&pool, "file:core/old.rs", TaskKind::Declared).await;
        seen(&pool, "s1", t0()).await;
        offer(&pool, old, &session("s1"), t0() - Duration::seconds(601)).await;
        assert!(by_id(&pool, old, &session("stranger")).await.is_won());

        let gone = ticket(&pool, "file:core/gone.rs", TaskKind::Declared).await;
        seen(
            &pool,
            "s2",
            t0() - Duration::seconds(SESSION_LEASE_SECONDS + 1),
        )
        .await;
        offer(&pool, gone, &session("s2"), t0()).await;
        assert!(by_id(&pool, gone, &session("stranger")).await.is_won());
    }

    #[tokio::test]
    async fn a_machine_key_without_an_offer_is_not_assigned_by_both_routes() {
        let pool = crate::testdb::fresh_pool().await;
        let by_key = ticket(&pool, "conflict:a->b", TaskKind::Incident).await;
        let stranger = session("stranger");

        // Declared route: `claim` with a declared key of a machine prefix.
        let new = testing::new_task("conflict:a->b", TaskKind::Declared);
        let outcome = store::claim(&pool, "alpha", new, &stranger, t0())
            .await
            .unwrap();
        assert!(!outcome.is_won(), "declared route");
        // Incident route: `claim` by an incident-kind key and `claim_by_id`.
        let new = testing::new_task("conflict:a->b", TaskKind::Incident);
        let outcome = store::claim(&pool, "alpha", new, &stranger, t0())
            .await
            .unwrap();
        assert!(!outcome.is_won(), "incident route through claim");
        assert!(
            !by_id(&pool, by_key, &stranger).await.is_won(),
            "claim_by_id"
        );
        assert_eq!(testing::state_of(&pool, by_key).await.0, "open");

        // The same refusal for a run and a job.
        assert!(
            !by_id(&pool, by_key, &holder(HolderKind::Run, "7"))
                .await
                .is_won()
        );
        assert!(
            !by_id(&pool, by_key, &holder(HolderKind::Job, "7"))
                .await
                .is_won()
        );
    }

    #[tokio::test]
    async fn a_machine_key_the_daemon_never_dispatched_becomes_claimable_after_the_offer_ttl() {
        let pool = crate::testdb::fresh_pool().await;
        let id = ticket(&pool, "migration:master:0329", TaskKind::Incident).await;
        let stranger = session("stranger");
        let later = |secs: i64| t0() + Duration::seconds(secs);

        // Inside the dispatcher's window it is still `not_assigned`.
        let early = store::claim_by_id(&pool, id, &stranger, later(OFFER_TTL_SECONDS - 1))
            .await
            .unwrap();
        assert!(!early.is_won());

        // A launched ticket keeps the rule: somebody is already on it.
        sqlx::query("UPDATE task_claims SET launch_attempts = 1 WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let launched = store::claim_by_id(&pool, id, &stranger, later(3 * 3600))
            .await
            .unwrap();
        assert!(!launched.is_won());

        // Never launched and past the TTL: the placeholder no longer blocks.
        sqlx::query("UPDATE task_claims SET launch_attempts = 0 WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let late = store::claim_by_id(&pool, id, &stranger, later(3 * 3600))
            .await
            .unwrap();
        assert!(late.is_won());
    }

    #[tokio::test]
    async fn a_parked_or_stale_unassigned_machine_key_is_won_by_a_session() {
        let pool = crate::testdb::fresh_pool().await;
        let later = t0() + Duration::seconds(UNASSIGNED_TTL_SECONDS + 1);

        let parked = ticket(&pool, "migration:master:0329", TaskKind::Incident).await;
        sqlx::query("UPDATE task_claims SET parked_at = ? WHERE id = ?")
            .bind(stamp(t0()))
            .bind(parked)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            by_id(&pool, parked, &session("s1")).await.is_won(),
            "parked"
        );

        let stale = ticket(&pool, "conflict:old->b", TaskKind::Incident).await;
        let outcome = store::claim_by_id(&pool, stale, &session("s1"), later)
            .await
            .unwrap();
        assert!(outcome.is_won(), "stale, never launched");

        // A launch inside the TTL keeps the placeholder refused, even on an old key.
        let launching = ticket(&pool, "conflict:new->b", TaskKind::Incident).await;
        sqlx::query("UPDATE task_claims SET launch_attempts = 1, last_launch_at = ? WHERE id = ?")
            .bind(stamp(later - Duration::seconds(60)))
            .bind(launching)
            .execute(&pool)
            .await
            .unwrap();
        let outcome = store::claim_by_id(&pool, launching, &session("s1"), later)
            .await
            .unwrap();
        assert!(!outcome.is_won(), "a recent launch is in flight");

        // A fresh one is still refused.
        let fresh = ticket(&pool, "conflict:fresh->b", TaskKind::Incident).await;
        assert!(!by_id(&pool, fresh, &session("s1")).await.is_won(), "fresh");
    }

    #[tokio::test]
    async fn the_offeree_claims_a_machine_key_and_non_machine_keys_stay_open() {
        let pool = crate::testdb::fresh_pool().await;
        let machine = ticket(&pool, "direct-write:core/x.rs", TaskKind::Incident).await;
        seen(&pool, "s1", t0()).await;
        offer(&pool, machine, &session("s1"), t0()).await;
        assert!(by_id(&pool, machine, &session("s1")).await.is_won());

        for key in [
            "master-red",
            "fmt:core",
            "test:core/a.rs::x",
            "file:core/b.rs",
        ] {
            let kind = if key.starts_with("test") || key.starts_with("file") {
                TaskKind::Declared
            } else {
                TaskKind::Incident
            };
            let id = ticket(&pool, key, kind).await;
            assert!(
                by_id(&pool, id, &session("stranger")).await.is_won(),
                "{key}"
            );
        }
    }

    #[tokio::test]
    async fn postgate_and_verify_are_never_refused() {
        let pool = crate::testdb::fresh_pool().await;
        let id = ticket(&pool, "conflict:a->b", TaskKind::Incident).await;
        seen(&pool, "s1", t0()).await;
        offer(&pool, id, &session("s1"), t0()).await;
        let gate = holder(HolderKind::Postgate, "alpha");
        assert!(by_id(&pool, id, &gate).await.is_won());
    }

    #[tokio::test]
    async fn a_live_tree_reservation_refuses_non_nodes_only() {
        let pool = crate::testdb::fresh_pool().await;
        let id = ticket(&pool, "file:core/a.rs", TaskKind::Declared).await;
        let run = insert_run(&pool).await;
        tree(&pool, &format!("ticket-{id}-1"), "running", Some(run)).await;

        let ClaimOutcome::Lost { holder: named, .. } = by_id(&pool, id, &session("s1")).await
        else {
            panic!("reserved")
        };
        assert_eq!(named.id, format!("ticket-{id}-1"));
        let other_run = insert_run(&pool).await;
        assert!(
            !by_id(&pool, id, &holder(HolderKind::Run, &other_run.to_string()))
                .await
                .is_won()
        );
        assert!(
            by_id(&pool, id, &holder(HolderKind::Run, &run.to_string()))
                .await
                .is_won()
        );
    }

    #[tokio::test]
    async fn a_finished_tree_reserves_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        let id = ticket(&pool, "file:core/a.rs", TaskKind::Declared).await;
        tree(&pool, &format!("ticket-{id}-1"), "finished", None).await;
        assert!(by_id(&pool, id, &session("s1")).await.is_won());
    }

    #[tokio::test]
    async fn a_refused_claimer_does_not_widen_the_paths() {
        let pool = crate::testdb::fresh_pool().await;
        let id = ticket(&pool, "file:core/a.rs", TaskKind::Declared).await;
        seen(&pool, "s1", t0()).await;
        offer(&pool, id, &session("s1"), t0()).await;

        let mut new = testing::new_task("file:core/a.rs", TaskKind::Declared);
        new.guard_paths = vec!["core/elsewhere.rs".to_owned()];
        let outcome = store::claim(&pool, "alpha", new, &session("stranger"), t0())
            .await
            .unwrap();
        assert!(!outcome.is_won());
        let mut conn = pool.acquire().await.unwrap();
        let row = store::row_by_id(&mut conn, id).await.unwrap().unwrap();
        assert_eq!(row.guard_paths, vec!["core/a.rs".to_owned()]);
    }
}
