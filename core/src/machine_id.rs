//! This install's stable machine id: a UUID generated at first start and kept in `nucleos.db`.
//!
//! Unlike the pairing alias (a local nickname that differs per paired machine), the id is the same
//! for every peer that asks, so a move history entry can name its destination unambiguously.

use sqlx::SqlitePool;

/// `schema_meta` key holding the id.
pub(crate) const KEY: &str = "machine.id";

/// The machine id, generated and stored on first use. Later calls (and restarts on the same db)
/// return the same value; two racing first calls agree because the insert keeps the first row.
///
/// When this call creates the id it also stamps every row of the replicated tables that has no
/// machine id yet (rows written before the id existed), in the same transaction.
pub async fn get_or_create(pool: &SqlitePool) -> sqlx::Result<String> {
    let mut tx = pool.begin().await?;
    let created = sqlx::query("INSERT OR IGNORE INTO schema_meta (key, value) VALUES (?, ?)")
        .bind(KEY)
        .bind(crate::auth::generate_uuid_v4())
        .execute(&mut *tx)
        .await?
        .rows_affected()
        > 0;
    let id: String = sqlx::query_scalar("SELECT value FROM schema_meta WHERE key = ?")
        .bind(KEY)
        .fetch_one(&mut *tx)
        .await?;
    if created {
        sqlx::query("UPDATE runs SET machine_id = ? WHERE machine_id IS NULL")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE devtime_sessions SET machine_id = ? WHERE machine_id IS NULL")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE quota_readings SET machine_id = ? WHERE machine_id IS NULL")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE workflow_records SET machine_id = ? WHERE machine_id IS NULL")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_id_is_generated_once_and_stays_the_same() {
        let pool = crate::testdb::fresh_pool().await;
        let first = get_or_create(&pool).await.unwrap();
        let second = get_or_create(&pool).await.unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), 36);
        assert_eq!(first.as_bytes()[14], b'4', "a version 4 UUID");
    }

    #[tokio::test]
    async fn the_id_survives_a_restart_of_the_same_db() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nucleos.db");
        let open = || async {
            let options = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true);
            let pool = SqlitePool::connect_with(options).await.unwrap();
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS schema_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
            )
            .execute(&pool)
            .await
            .unwrap();
            // Creating the id also stamps these tables, so a hand-built db needs them.
            for sql in [
                "CREATE TABLE IF NOT EXISTS runs (machine_id TEXT)",
                "CREATE TABLE IF NOT EXISTS devtime_sessions (machine_id TEXT)",
                "CREATE TABLE IF NOT EXISTS quota_readings (machine_id TEXT)",
                "CREATE TABLE IF NOT EXISTS workflow_records (machine_id TEXT)",
            ] {
                sqlx::query(sql).execute(&pool).await.unwrap();
            }
            pool
        };
        let first_pool = open().await;
        let first = get_or_create(&first_pool).await.unwrap();
        first_pool.close().await;
        let second_pool = open().await;
        assert_eq!(get_or_create(&second_pool).await.unwrap(), first);
    }

    /// One row in each replicated table, written the way a pre-0321 install wrote them.
    async fn insert_old_rows(pool: &SqlitePool) {
        let pool = pool.clone();
        sqlx::query("INSERT INTO runs (prompt, status, created_at) VALUES ('p', 'completed', 't')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO devtime_sessions (session_id, project_id, parser_version, updated_at) \
             VALUES ('s', 'p', 1, 't')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO quota_readings (provider, window_name, used_fraction, fidelity, read_at) \
             VALUES ('anthropic', '5h', 0.5, 'official', 't')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO workflow_records (project_id, kind, task_id, created_at, payload) \
             VALUES ('p', 'metric', 'T', 't', '{}')",
        )
        .execute(&pool)
        .await
        .unwrap();
    }

    async fn assert_every_table_stamped_with(pool: &SqlitePool, id: &str) {
        for (table, sql) in [
            ("runs", "SELECT machine_id FROM runs"),
            (
                "devtime_sessions",
                "SELECT machine_id FROM devtime_sessions",
            ),
            ("quota_readings", "SELECT machine_id FROM quota_readings"),
            (
                "workflow_records",
                "SELECT machine_id FROM workflow_records",
            ),
        ] {
            let stamped: Vec<Option<String>> =
                sqlx::query_scalar(sql).fetch_all(pool).await.unwrap();
            assert_eq!(stamped, vec![Some(id.to_string())], "{table}");
        }
    }

    #[tokio::test]
    async fn existing_rows_are_stamped_by_the_migration_when_the_id_already_existed() {
        let pool = crate::testdb::pool_migrated_through(319).await;
        insert_old_rows(&pool).await;
        sqlx::query("INSERT INTO schema_meta (key, value) VALUES ('machine.id', 'existing-id')")
            .execute(&pool)
            .await
            .unwrap();
        crate::testdb::apply_migrations_after(&pool, 319).await;

        assert_every_table_stamped_with(&pool, "existing-id").await;
        assert_eq!(get_or_create(&pool).await.unwrap(), "existing-id");
    }

    #[tokio::test]
    async fn existing_rows_are_stamped_when_the_id_is_first_created() {
        let pool = crate::testdb::pool_migrated_through(319).await;
        insert_old_rows(&pool).await;
        crate::testdb::apply_migrations_after(&pool, 319).await;

        let id = get_or_create(&pool).await.unwrap();
        assert_every_table_stamped_with(&pool, &id).await;
    }

    #[tokio::test]
    async fn a_new_row_gets_the_local_machine_id_without_the_writer_knowing() {
        let pool = crate::testdb::fresh_pool().await;
        let id = get_or_create(&pool).await.unwrap();
        sqlx::query("INSERT INTO runs (prompt, status, created_at) VALUES ('p', 'running', 't')")
            .execute(&pool)
            .await
            .unwrap();
        let stamped: Option<String> = sqlx::query_scalar("SELECT machine_id FROM runs")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stamped, Some(id));
    }

    #[tokio::test]
    async fn two_installs_get_different_ids() {
        let a = get_or_create(&crate::testdb::fresh_pool().await)
            .await
            .unwrap();
        let b = get_or_create(&crate::testdb::fresh_pool().await)
            .await
            .unwrap();
        assert_ne!(a, b);
    }
}
