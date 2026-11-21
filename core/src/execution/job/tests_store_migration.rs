//! Migration 0229: `job_items` becomes `job_nodes`.
//!
//! Built the way a real database looked before it: migrated through 0228, filled with old-shaped
//! `job_items` rows, then migrated through 0229 only.

use crate::testdb::{apply_migrations_after, pool_migrated_through};

/// 0229, verbatim, so the test applies exactly what ships.
const MIGRATION_0229: &str = include_str!("../../../migrations/0229_job_nodes.sql");

async fn old_pool() -> sqlx::SqlitePool {
    let pool = pool_migrated_through(228).await;
    for (id, project) in [(1_i64, "p1"), (2, "p2")] {
        sqlx::query(
            "INSERT INTO jobs (id, project_id, project_root, status, max_items, created_at)
             VALUES (?, ?, '/tmp/x', 'completed', 3, '2026-11-01T00:00:00Z')",
        )
        .bind(id)
        .bind(project)
        .execute(&pool)
        .await
        .unwrap();
    }
    for (job, ordinal) in [(1_i64, 0_i64), (1, 1), (2, 0)] {
        sqlx::query(
            "INSERT INTO job_items (job_id, ordinal, description, status)
             VALUES (?, ?, 'item', 'passed')",
        )
        .bind(job)
        .bind(ordinal)
        .execute(&pool)
        .await
        .unwrap();
    }
    pool
}

#[tokio::test]
async fn existing_rows_become_implement_nodes_keeping_their_ordinal_and_id() {
    let pool = old_pool().await;
    let before: Vec<(i64, i64, i64)> =
        sqlx::query_as("SELECT id, job_id, ordinal FROM job_items ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();

    sqlx::raw_sql(MIGRATION_0229).execute(&pool).await.unwrap();

    let after: Vec<(i64, i64, String, Option<i64>)> =
        sqlx::query_as("SELECT id, job_id, node_id, ordinal FROM job_nodes ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(after.len(), before.len());
    for ((id, job, ordinal), (nid, njob, node, nord)) in before.iter().zip(&after) {
        assert_eq!(
            (id, job),
            (nid, njob),
            "the row id must survive: other tables hold it"
        );
        assert_eq!(node, "implement");
        assert_eq!(*nord, Some(*ordinal));
    }
    let old: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name = 'job_items'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(old, 0, "job_items must be gone");
}

#[tokio::test]
async fn ordinal_is_nullable_and_a_fan_may_restart_at_zero_per_node() {
    let pool = old_pool().await;
    sqlx::raw_sql(MIGRATION_0229).execute(&pool).await.unwrap();

    for node in ["plan", "review"] {
        sqlx::query(
            "INSERT INTO job_nodes (job_id, node_id, ordinal, description, status)
             VALUES (1, ?, NULL, 'n', 'passed')",
        )
        .bind(node)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO job_nodes (job_id, node_id, ordinal, description, status)
         VALUES (1, 'fix', 0, 'n', 'passed')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let dup = sqlx::query(
        "INSERT INTO job_nodes (job_id, node_id, ordinal, description, status)
         VALUES (1, 'implement', 0, 'n', 'passed')",
    )
    .execute(&pool)
    .await;
    assert!(dup.is_err(), "one item per ordinal per node per job");
}

#[tokio::test]
async fn references_to_the_old_table_follow_the_rename() {
    let pool = old_pool().await;
    sqlx::raw_sql(MIGRATION_0229).execute(&pool).await.unwrap();

    let sql: String = sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = 'runs'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        sql.contains("job_nodes") && !sql.contains("job_items"),
        "{sql}"
    );
}

#[tokio::test]
async fn the_rest_of_the_chain_applies_on_top() {
    let pool = old_pool().await;
    sqlx::raw_sql(MIGRATION_0229).execute(&pool).await.unwrap();
    apply_migrations_after(&pool, 229).await;
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM job_nodes WHERE node_id = 'implement'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 3);
}
