//! The trees a ticket is bound to (`task_claim_trees`). A binding outlives the holder: a node that
//! blocks on the owner's approval ends its run, which gives the ticket back. Only the holder's
//! own explicit release removes a binding.

use super::HolderKind;
use crate::execution::wave::stamp;
use chrono::{DateTime, Utc};
use sqlx::{SqliteConnection, SqlitePool};
use std::collections::BTreeSet;

/// The trees behind a run or job holder; none for any other kind of holder.
async fn trees_behind(
    conn: &mut SqliteConnection,
    kind: HolderKind,
    id: &str,
) -> sqlx::Result<Vec<String>> {
    let sql = match kind {
        HolderKind::Run => {
            "SELECT COALESCE(n.tree_job_id, t.id) FROM work_nodes n
               LEFT JOIN tree_jobs t ON t.root_node_id = n.id
              WHERE n.run_id = ?1
                 OR n.id IN (SELECT node_id FROM work_node_runs
                              WHERE run_id = CAST(?1 AS INTEGER))"
        }
        HolderKind::Job => "SELECT id FROM tree_jobs WHERE id = ?1",
        HolderKind::Session | HolderKind::Postgate | HolderKind::Verify => return Ok(Vec::new()),
    };
    let trees: Vec<Option<String>> = sqlx::query_scalar(sql).bind(id).fetch_all(conn).await?;
    Ok(trees.into_iter().flatten().collect())
}

async fn bind(
    conn: &mut SqliteConnection,
    task_id: i64,
    tree: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT OR IGNORE INTO task_claim_trees (task_id, tree_job_id, bound_at) VALUES (?, ?, ?)",
    )
    .bind(task_id)
    .bind(tree)
    .bind(stamp(now))
    .execute(conn)
    .await?;
    Ok(())
}

/// Binds the holder's tree: on a claim, and on the report that creates the ticket. A report that
/// attaches to an existing ticket never binds: reporting a known key must not collect an approval
/// meant for somebody else.
pub(super) async fn hold(
    conn: &mut SqliteConnection,
    task_id: i64,
    kind: HolderKind,
    id: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    for tree in trees_behind(conn, kind, id).await? {
        bind(conn, task_id, &tree, now).await?;
    }
    Ok(())
}

/// A holder that gives the ticket back on its own unbinds its tree.
pub(super) async fn unbind(
    conn: &mut SqliteConnection,
    task_id: i64,
    kind: HolderKind,
    id: &str,
) -> sqlx::Result<()> {
    for tree in trees_behind(conn, kind, id).await? {
        sqlx::query("DELETE FROM task_claim_trees WHERE task_id = ? AND tree_job_id = ?")
            .bind(task_id)
            .bind(tree)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// The tickets bound to any of `trees`.
pub async fn tickets_of(
    pool: &SqlitePool,
    trees: &BTreeSet<String>,
) -> sqlx::Result<BTreeSet<i64>> {
    let mut tickets = BTreeSet::new();
    for tree in trees {
        let bound: Vec<i64> =
            sqlx::query_scalar("SELECT task_id FROM task_claim_trees WHERE tree_job_id = ?")
                .bind(tree)
                .fetch_all(pool)
                .await?;
        tickets.extend(bound);
    }
    Ok(tickets)
}
