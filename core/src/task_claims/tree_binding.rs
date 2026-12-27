//! The trees a ticket is bound to (`task_claim_trees`). A binding outlives the holder: a node that
//! blocks on the owner's approval ends its run, which gives the ticket back. Only the holder's
//! own explicit release removes a binding.

use super::HolderKind;
use crate::execution::wave::stamp;
use chrono::{DateTime, Utc};
use sqlx::{SqliteConnection, SqlitePool};
use std::collections::BTreeSet;

/// Name of the backfill in `crate::backfill`'s registry.
pub const SEED_BACKFILL: &str = "task_claim_trees_seed";

/// Rows inserted per batch.
const BATCH: i64 = 500;

/// Wraps one source of bindings into a bounded insert of the pairs not yet bound.
macro_rules! seed {
    ($source:literal) => {
        concat!(
            "INSERT OR IGNORE INTO task_claim_trees (task_id, tree_job_id, bound_at)
             SELECT s.task_id, s.tree_job_id, s.bound_at FROM (",
            $source,
            ") AS s
             WHERE NOT EXISTS (SELECT 1 FROM task_claim_trees b
                                WHERE b.task_id = s.task_id AND b.tree_job_id = s.tree_job_id)
             LIMIT ?"
        )
    };
}

/// The sources of the fill, in order: the first one to bind a pair sets its `bound_at`.
const SEEDS: [&str; 5] = [
    // The claims the event log holds: these events name a run or a job that held the ticket. A
    // holder that gave the ticket back on its own (any 'released' note but the daemon's two) is
    // left out.
    seed!(
        "SELECT e.task_id AS task_id, COALESCE(n.tree_job_id, t.id) AS tree_job_id,
                MIN(e.at) AS bound_at
           FROM task_claim_events e
           JOIN work_nodes n
             ON n.run_id = e.holder_id
             OR n.id IN (SELECT node_id FROM work_node_runs
                          WHERE run_id = CAST(e.holder_id AS INTEGER))
           LEFT JOIN tree_jobs t ON t.root_node_id = n.id
          WHERE e.holder_kind = 'run'
            AND e.event IN ('claimed', 'released', 'taken_over', 'expired_reclaimed')
            AND COALESCE(n.tree_job_id, t.id) IS NOT NULL
            AND NOT EXISTS (SELECT 1 FROM task_claim_events x
                             WHERE x.task_id = e.task_id AND x.holder_kind = e.holder_kind
                               AND x.holder_id = e.holder_id AND x.event = 'released'
                               AND x.note NOT IN ('owner finished without task_done',
                                                  'owner finished before the daemon restarted'))
          GROUP BY 1, 2"
    ),
    seed!(
        "SELECT e.task_id AS task_id, t.id AS tree_job_id, MIN(e.at) AS bound_at
           FROM task_claim_events e
           JOIN tree_jobs t ON t.id = e.holder_id
          WHERE e.holder_kind = 'job'
            AND e.event IN ('claimed', 'released', 'taken_over', 'expired_reclaimed')
            AND NOT EXISTS (SELECT 1 FROM task_claim_events x
                             WHERE x.task_id = e.task_id AND x.holder_kind = e.holder_kind
                               AND x.holder_id = e.holder_id AND x.event = 'released'
                               AND x.note NOT IN ('owner finished without task_done',
                                                  'owner finished before the daemon restarted'))
          GROUP BY 1, 2"
    ),
    // The current holders: after a takeover the events name only the previous one.
    seed!(
        "SELECT c.id AS task_id, COALESCE(n.tree_job_id, t.id) AS tree_job_id,
                COALESCE(c.claimed_at, c.created_at) AS bound_at
           FROM task_claims c
           JOIN work_nodes n
             ON n.run_id = c.holder_id
             OR n.id IN (SELECT node_id FROM work_node_runs
                          WHERE run_id = CAST(c.holder_id AS INTEGER))
           LEFT JOIN tree_jobs t ON t.root_node_id = n.id
          WHERE c.status = 'claimed' AND c.holder_kind = 'run'
            AND COALESCE(n.tree_job_id, t.id) IS NOT NULL"
    ),
    seed!(
        "SELECT c.id AS task_id, t.id AS tree_job_id,
                COALESCE(c.claimed_at, c.created_at) AS bound_at
           FROM task_claims c
           JOIN tree_jobs t ON t.id = c.holder_id
          WHERE c.status = 'claimed' AND c.holder_kind = 'job'"
    ),
    // The tree of the run whose report created the ticket (the report stamped as the ticket is);
    // never an approved ticket. Only the newest 50 reports are kept, so a pruned creating report
    // seeds nothing.
    seed!(
        "SELECT r.task_id AS task_id, COALESCE(n.tree_job_id, t.id) AS tree_job_id,
                r.at AS bound_at
           FROM task_claim_reports r
           JOIN task_claims c ON c.id = r.task_id AND c.created_at = r.at
           JOIN work_nodes n
             ON n.run_id = r.reporter_id
             OR n.id IN (SELECT node_id FROM work_node_runs
                          WHERE run_id = CAST(r.reporter_id AS INTEGER))
           LEFT JOIN tree_jobs t ON t.root_node_id = n.id
          WHERE r.reporter_kind = 'run'
            AND COALESCE(n.tree_job_id, t.id) IS NOT NULL
            AND NOT EXISTS (SELECT 1 FROM task_approved_paths a WHERE a.task_id = r.task_id)"
    ),
];

/// Registers the fill of `task_claim_trees` with the background backfill runner.
pub fn register_backfill() {
    crate::backfill::register(
        SEED_BACKFILL,
        |pool| async move { fill_seed_batch(&pool).await },
    );
}

/// One bounded, idempotent batch: binds up to [`BATCH`] missing pairs from the first source of
/// [`SEEDS`] that still has any. Returns how many it bound; 0 means done.
pub async fn fill_seed_batch(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let mut bound = 0;
    for seed in SEEDS {
        bound = sqlx::query(seed)
            .bind(BATCH)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if bound > 0 {
            break;
        }
    }
    tx.commit().await?;
    Ok(bound)
}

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

#[cfg(test)]
mod tests {
    use super::fill_seed_batch;

    /// The version of `20261226120000_task_claim_trees.sql`.
    const MIGRATION: i64 = 20261226120000;

    #[tokio::test]
    async fn the_migration_chain_builds_the_task_claim_trees_schema() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::storage::MIGRATOR.run(&pool).await.unwrap();

        let columns: Vec<(String, String, bool, i64)> = sqlx::query_as(
            "SELECT name, type, \"notnull\", pk FROM pragma_table_info('task_claim_trees')
              ORDER BY cid",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let column = |name: &str, kind: &str, pk: i64| (name.into(), kind.into(), true, pk);
        assert_eq!(
            columns,
            vec![
                column("task_id", "INTEGER", 1),
                column("tree_job_id", "TEXT", 2),
                column("bound_at", "TEXT", 0),
            ]
        );

        let foreign_keys: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT \"table\", \"from\", \"to\", on_delete
               FROM pragma_foreign_key_list('task_claim_trees')",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            foreign_keys,
            vec![(
                "task_claims".into(),
                "task_id".into(),
                "id".into(),
                "CASCADE".into()
            )]
        );

        let triggers: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master
              WHERE type = 'trigger' AND tbl_name = 'task_claim_trees'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(triggers, 0);
    }

    /// A database that had claims when the migration ran was filled by it; the backfill that
    /// runs afterwards finds nothing left to bind.
    #[tokio::test]
    async fn the_seed_backfill_adds_nothing_after_the_migration_filled_the_table() {
        let pool = crate::testdb::pool_migrated_through(MIGRATION - 1).await;
        sqlx::query(
            "INSERT INTO tree_jobs
                    (id, root_node_id, goal, state, manifest, created_at, updated_at)
             VALUES ('tree', 'root', 'g', 'running', '{}', 'then', 'then')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO task_claims
                    (project_id, task_key, kind, title, status, holder_kind, holder_id, created_at)
             VALUES ('p', 'topic:held', 'declared', 't', 'claimed', 'job', 'tree', 'then')",
        )
        .execute(&pool)
        .await
        .unwrap();

        crate::testdb::apply_migrations_after(&pool, MIGRATION - 1).await;

        let bound: Vec<String> = sqlx::query_scalar("SELECT tree_job_id FROM task_claim_trees")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(bound, vec!["tree".to_string()]);
        assert_eq!(fill_seed_batch(&pool).await.unwrap(), 0);
    }
}
