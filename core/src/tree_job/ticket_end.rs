//! The end of a ticket's tree (spec 2026-11-21-tickets-despacho-design, section 5).
//!
//! The launcher (`task_claims::launch`) starts a tree `ticket-<id>-<attempt>` on `fix/ticket-<id>`
//! for a ticket nobody took. Three ends reach back to that ticket:
//!
//! - the tree LANDS on the project's integration branch: the ticket is fixed, so it closes with
//!   `fixed by <tree id>`;
//! - the tree is ABANDONED, or its landing is `held`: the ticket goes back to `open`, so the
//!   launcher can try again (or park it once its cap is spent).
//!
//! A reopen never touches `launch_attempts`: the launch already counted the attempt, and counting
//! it again here would burn the cap twice for one try. Every hook is fail-open: a ticket that does
//! not close is a ticket the sweeps close later, never a reason to fail the landing or the abandon.

use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::SqlitePool;

use super::store::TreeJob;
use crate::task_claims::{Closer, Status, store};

/// How long resolving the integration branch may take before the ticket is left for a later sweep.
const INTEGRATION_LOOKUP: Duration = Duration::from_secs(20);

/// The ticket a tree was launched for: `ticket-<id>-<attempt>` is the launcher's id, anything else
/// (a feature tree, `ticket-<id>` the decision id) is not a ticket's tree.
fn ticket_id_of(tree_id: &str) -> Option<i64> {
    let rest = tree_id.strip_prefix("ticket-")?;
    let (id, attempt) = rest.split_once('-')?;
    let numeric = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    if !numeric(id) || !numeric(attempt) {
        return None;
    }
    id.parse().ok()
}

/// Closes ticket `ticket_id` as fixed when the tree landed on `integration`. A landing on any other
/// target fixes nothing the ticket is about. `true` when the ticket closed.
async fn close_on_landing(
    pool: &SqlitePool,
    ticket_id: i64,
    tree_id: &str,
    landed_target: &str,
    integration: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    if landed_target != integration {
        return Ok(false);
    }
    // `Closer::Resolved` stores the note as `resolved: fixed by <tree id>`.
    store::done(
        pool,
        ticket_id,
        Closer::Resolved,
        &format!("fixed by {tree_id}"),
        now,
    )
    .await
}

/// Gives a `claimed` ticket back (`open`) after its tree ended without landing. An `open` ticket
/// stays as it is, and a closed one is not in `list_live`, so it is never reopened. `launch_attempts`
/// is not touched. `true` when a claim was released.
async fn reopen_after_end(
    pool: &SqlitePool,
    project_id: &str,
    ticket_id: i64,
    why: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let live = store::list_live(pool, project_id, now).await?;
    let Some(row) = live.into_iter().find(|row| row.id == ticket_id) else {
        return Ok(false);
    };
    if row.status != Status::Claimed {
        return Ok(false);
    }
    let Some(holder) = row.holder() else {
        return Ok(false);
    };
    store::release(pool, ticket_id, &holder, why, now).await
}

/// The target of the merge queued as `land_id`, read off the request. `None` when the row is
/// missing or is not a merge: the ticket then stays as it is.
pub(super) async fn landed_target(pool: &SqlitePool, land_id: i64) -> Option<String> {
    let stored: sqlx::Result<(String, String)> =
        sqlx::query_as("SELECT op, args FROM vcs_requests WHERE id = ?")
            .bind(land_id)
            .fetch_one(pool)
            .await;
    match stored {
        Ok((op, args)) => match crate::execution::vcs::Op::from_stored(&op, &args) {
            Ok(crate::execution::vcs::Op::Merge { target, .. }) => Some(target.as_str().to_owned()),
            _ => None,
        },
        Err(error) => {
            tracing::warn!(land_id, %error, "could not read the landing a ticket tree queued");
            None
        }
    }
}

/// `settle_land` hook: the tree landed. Closes its ticket when the landing went into the project's
/// integration branch. Fail-open.
pub async fn on_tree_landed(pool: &SqlitePool, job: &TreeJob) {
    let Some(ticket_id) = ticket_id_of(&job.id) else {
        return;
    };
    let (Some(project_id), Some(land_id)) = (
        job.project_id.as_deref(),
        job.manifest.extra.get("land_id").and_then(Value::as_i64),
    ) else {
        return;
    };
    let Some(target) = landed_target(pool, land_id).await else {
        return;
    };
    let integration = match crate::execution::land::integration_branch(
        pool,
        project_id,
        Path::new(&job.manifest.project_root),
        Instant::now() + INTEGRATION_LOOKUP,
    )
    .await
    {
        Ok(branch) => branch,
        Err(error) => {
            tracing::warn!(tree = %job.id, ticket_id, %error, "could not tell the integration branch; ticket left open");
            return;
        }
    };
    if let Err(error) = close_on_landing(
        pool,
        ticket_id,
        &job.id,
        &target,
        integration.as_str(),
        Utc::now(),
    )
    .await
    {
        tracing::warn!(tree = %job.id, ticket_id, %error, "could not close the ticket a tree fixed");
    }
}

/// `finish_if_already_landed` hook: the tree's work was already on the integration branch, so its
/// ticket is fixed and the claim closes. Fail-open.
pub async fn on_tree_landed_elsewhere(pool: &SqlitePool, job: &TreeJob) {
    let Some(ticket_id) = ticket_id_of(&job.id) else {
        return;
    };
    if let Err(error) = close_on_landing(pool, ticket_id, &job.id, "", "", Utc::now()).await {
        tracing::warn!(tree = %job.id, ticket_id, %error, "could not close the ticket a tree fixed");
    }
}

/// `post_abandon` hook: the tree was abandoned. Fail-open.
pub async fn on_tree_abandoned(pool: &SqlitePool, job: &TreeJob) {
    reopen_logged(pool, job, "its tree was abandoned").await;
}

/// `finish_held` hook: the tree's landing is held. Fail-open.
pub async fn on_tree_held(pool: &SqlitePool, job: &TreeJob) {
    reopen_logged(pool, job, "its tree's landing is held").await;
}

async fn reopen_logged(pool: &SqlitePool, job: &TreeJob, why: &str) {
    let (Some(ticket_id), Some(project_id)) = (ticket_id_of(&job.id), job.project_id.as_deref())
    else {
        return;
    };
    let note = format!("{}: {why}", job.id);
    if let Err(error) = reopen_after_end(pool, project_id, ticket_id, &note, Utc::now()).await {
        tracing::warn!(tree = %job.id, ticket_id, %error, "could not reopen the ticket of an ended tree");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_claims::{Holder, HolderKind, TaskKind, testing};

    fn node() -> Holder {
        Holder {
            kind: HolderKind::Job,
            id: "ticket-1-1".to_owned(),
            worktree: "/wt".to_owned(),
        }
    }

    async fn open_ticket(pool: &SqlitePool, key: &str) -> i64 {
        store::create_or_adopt_open(
            pool,
            "alpha",
            testing::new_task(key, TaskKind::Declared),
            Utc::now(),
        )
        .await
        .unwrap()
        .id
    }

    async fn row(pool: &SqlitePool, id: i64) -> (String, Option<String>, i64) {
        sqlx::query_as("SELECT status, close_note, launch_attempts FROM task_claims WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn launched_once(pool: &SqlitePool, id: i64) {
        sqlx::query("UPDATE task_claims SET launch_attempts = 1 WHERE id = ?")
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    #[test]
    fn only_the_launchers_tree_ids_name_a_ticket() {
        assert_eq!(ticket_id_of("ticket-7-1"), Some(7));
        assert_eq!(ticket_id_of("ticket-12-3"), Some(12));
        assert_eq!(ticket_id_of("ticket-7"), None);
        assert_eq!(ticket_id_of("ticket-x-1"), None);
        assert_eq!(ticket_id_of("ticket-7-"), None);
        assert_eq!(ticket_id_of("feat-x"), None);
    }

    #[tokio::test]
    async fn a_landing_on_the_integration_branch_closes_the_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        let id = open_ticket(&pool, "file:core/a.rs").await;
        let closed = close_on_landing(&pool, id, "ticket-1-1", "master", "master", Utc::now())
            .await
            .unwrap();
        assert!(closed);
        let (status, note, _) = row(&pool, id).await;
        assert_eq!(status, "done");
        assert!(note.unwrap().contains("fixed by ticket-1-1"));
    }

    #[tokio::test]
    async fn a_landing_on_another_target_leaves_the_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        let id = open_ticket(&pool, "file:core/a.rs").await;
        let closed = close_on_landing(&pool, id, "ticket-1-1", "release", "master", Utc::now())
            .await
            .unwrap();
        assert!(!closed);
        assert_eq!(row(&pool, id).await.0, "open");
    }

    #[tokio::test]
    async fn an_ended_tree_reopens_a_claimed_ticket_without_counting_a_launch() {
        let pool = crate::testdb::fresh_pool().await;
        let id = testing::claimed_by(&pool, &node(), "file:core/a.rs").await;
        launched_once(&pool, id).await;
        let released = reopen_after_end(&pool, "alpha", id, "ticket-1-1: abandoned", Utc::now())
            .await
            .unwrap();
        assert!(released);
        let (status, _, attempts) = row(&pool, id).await;
        assert_eq!((status.as_str(), attempts), ("open", 1));
    }

    #[tokio::test]
    async fn an_ended_tree_leaves_an_open_or_a_done_ticket_alone() {
        let pool = crate::testdb::fresh_pool().await;
        let open = open_ticket(&pool, "file:core/a.rs").await;
        let done = open_ticket(&pool, "file:core/b.rs").await;
        store::done(&pool, done, Closer::Resolved, "x", Utc::now())
            .await
            .unwrap();
        for id in [open, done] {
            assert!(
                !reopen_after_end(&pool, "alpha", id, "n", Utc::now())
                    .await
                    .unwrap()
            );
        }
        assert_eq!(row(&pool, open).await.0, "open");
        assert_eq!(row(&pool, done).await.0, "done");
    }
}
