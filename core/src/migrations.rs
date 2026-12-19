//! Tests about what migrations leave behind in a database that already had rows. No production code.

#[cfg(test)]
mod tests {
    /// The last migration before the silver schema.
    const BEFORE_SILVER: i64 = 426;
    const SILVER: i64 = 427;

    async fn seed_old_row(pool: &sqlx::SqlitePool) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO knowledge
               (layer, scope_kind, scope_id, source, kind, title, body, status, created_at, trial,
                cause_key, folder_id)
             VALUES ('semantic', 'project', 'p', 'owner', 'memory', 'old', 'body', 'active',
                     '2026-08-19T00:00:00+00:00', 1, 'cause-1',
                     (SELECT id FROM brain_folders WHERE kind = 'inbox'))
             RETURNING id",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn enforced_by_and_approval_default_to_null_for_existing_rows() {
        let pool = crate::testdb::pool_migrated_through(BEFORE_SILVER).await;
        let id = seed_old_row(&pool).await;
        crate::testdb::apply_migration(&pool, SILVER).await;

        let (enforced_by, approval): (Option<String>, Option<String>) =
            sqlx::query_as("SELECT enforced_by, approval FROM knowledge WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((enforced_by, approval), (None, None));
    }

    #[tokio::test]
    async fn later_columns_survive_the_silver_migration() {
        let pool = crate::testdb::pool_migrated_through(BEFORE_SILVER).await;
        let id = seed_old_row(&pool).await;
        crate::testdb::apply_migration(&pool, SILVER).await;

        let (trial, cause_key, folder): (i64, Option<String>, Option<i64>) =
            sqlx::query_as("SELECT trial, cause_key, folder_id FROM knowledge WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(trial, 1);
        assert_eq!(cause_key.as_deref(), Some("cause-1"));
        assert!(folder.is_some());
    }
}
