//! This install's stable machine id: a UUID generated at first start and kept in `nucleos.db`.
//!
//! Unlike the pairing alias (a local nickname that differs per paired machine), the id is the same
//! for every peer that asks, so a move history entry can name its destination unambiguously.

use sqlx::SqlitePool;

/// `schema_meta` key holding the id.
const KEY: &str = "machine.id";

/// The machine id, generated and stored on first use. Later calls (and restarts on the same db)
/// return the same value; two racing first calls agree because the insert keeps the first row.
pub async fn get_or_create(pool: &SqlitePool) -> sqlx::Result<String> {
    sqlx::query("INSERT OR IGNORE INTO schema_meta (key, value) VALUES (?, ?)")
        .bind(KEY)
        .bind(crate::auth::generate_uuid_v4())
        .execute(pool)
        .await?;
    sqlx::query_scalar("SELECT value FROM schema_meta WHERE key = ?")
        .bind(KEY)
        .fetch_one(pool)
        .await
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
            pool
        };
        let first_pool = open().await;
        let first = get_or_create(&first_pool).await.unwrap();
        first_pool.close().await;
        let second_pool = open().await;
        assert_eq!(get_or_create(&second_pool).await.unwrap(), first);
    }

    #[tokio::test]
    async fn existing_rows_are_stamped_with_the_local_machine_id() {
        let pool = crate::testdb::pool_migrated_through(319).await;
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
        crate::testdb::apply_migrations_after(&pool, 319).await;

        let id = get_or_create(&pool).await.unwrap();
        for table in ["runs", "devtime_sessions", "quota_readings", "workflow_records"] {
            let stamped: Vec<Option<String>> =
                sqlx::query_scalar(&format!("SELECT machine_id FROM {table}"))
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            assert_eq!(stamped, vec![Some(id.clone())], "{table}");
        }
    }

    #[tokio::test]
    async fn a_new_row_gets_the_local_machine_id_without_the_writer_knowing() {
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query("INSERT INTO runs (prompt, status, created_at) VALUES ('p', 'running', 't')")
            .execute(&pool)
            .await
            .unwrap();
        let stamped: Option<String> = sqlx::query_scalar("SELECT machine_id FROM runs")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stamped, Some(get_or_create(&pool).await.unwrap()));
    }

    #[tokio::test]
    async fn the_seeded_id_is_a_version_4_uuid() {
        let pool = crate::testdb::fresh_pool().await;
        let seeded: String =
            sqlx::query_scalar("SELECT value FROM schema_meta WHERE key = 'machine.id'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(seeded.len(), 36);
        assert_eq!(seeded.as_bytes()[14], b'4');
        assert_eq!(get_or_create(&pool).await.unwrap(), seeded);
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
