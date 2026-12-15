//! Status writes that log themselves in `state_transitions` (diagramas vivos §4.1), for every
//! entity whose `UPDATE` can move many rows or computes the state in SQL: the watched rows are read
//! before and after on the same write transaction, and each one that moved goes to
//! [`crate::transition::record`].

use sqlx::sqlite::{SqliteArguments, SqliteQueryResult};

/// A status `UPDATE` not yet run.
pub type Update<'q> = sqlx::query::Query<'q, sqlx::Sqlite, SqliteArguments>;

/// The rows a status write may move. Each `select` yields `(entity_id, state, run_id)` and takes
/// `key` once.
#[derive(Debug, Clone)]
pub struct Watch {
    kind: &'static str,
    select: &'static str,
    key: String,
}

impl Watch {
    fn new(kind: &'static str, select: &'static str, key: impl std::fmt::Display) -> Self {
        Self {
            kind,
            select,
            key: key.to_string(),
        }
    }

    /// Every node of one job.
    pub fn job_nodes(job_id: i64) -> Self {
        Self::new(
            "job_node",
            "SELECT CAST(id AS TEXT), status, run_id FROM job_nodes WHERE job_id = ?",
            job_id,
        )
    }

    pub(crate) fn verify_run(id: impl std::fmt::Display) -> Self {
        Self::new(
            "verify_run",
            "SELECT CAST(id AS TEXT), status, NULL FROM verify_runs WHERE id = ?",
            id,
        )
    }

    pub(crate) fn spec(id: impl std::fmt::Display) -> Self {
        Self::new(
            "spec",
            "SELECT CAST(id AS TEXT), status, NULL FROM specs WHERE id = ?",
            id,
        )
    }

    pub(crate) fn task_claim(id: impl std::fmt::Display) -> Self {
        Self::new(
            "task_claim",
            "SELECT CAST(id AS TEXT), status, NULL FROM task_claims WHERE id = ?",
            id,
        )
    }

    async fn read(
        &self,
        conn: &mut sqlx::SqliteConnection,
    ) -> sqlx::Result<Vec<(String, String, Option<i64>)>> {
        sqlx::query_as(self.select)
            .bind(self.key.as_str())
            .fetch_all(conn)
            .await
    }
}

/// Runs `query` and records each watched row whose state it moved. `conn` must be in a write
/// transaction, so no other writer lands between the two reads.
pub(crate) async fn record_query(
    conn: &mut sqlx::SqliteConnection,
    watch: &Watch,
    cause: &str,
    query: Update<'_>,
) -> sqlx::Result<SqliteQueryResult> {
    let before: std::collections::HashMap<String, String> = watch
        .read(conn)
        .await?
        .into_iter()
        .map(|(id, state, _)| (id, state))
        .collect();
    let done = query.execute(&mut *conn).await?;
    if done.rows_affected() == 0 {
        return Ok(done);
    }
    for (id, state, run_id) in watch.read(conn).await? {
        match before.get(&id) {
            Some(from) if *from != state => {
                crate::transition::record(
                    &mut *conn,
                    watch.kind,
                    &id,
                    Some(from),
                    &state,
                    cause,
                    run_id,
                )
                .await?;
            }
            _ => {}
        }
    }
    Ok(done)
}

/// [`record_on`] for a write that may move any unfinished verify unit: the ids are taken first, so
/// a row that leaves `queued`/`running` is still read back.
pub(crate) async fn record_unfinished(
    pool: &sqlx::SqlitePool,
    cause: &str,
    query: Update<'_>,
) -> sqlx::Result<SqliteQueryResult> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let ids: String = sqlx::query_scalar(
        "SELECT json_group_array(id) FROM verify_runs WHERE status IN ('queued', 'running')",
    )
    .fetch_one(&mut *tx)
    .await?;
    let watch = Watch::new(
        "verify_run",
        "SELECT CAST(id AS TEXT), status, NULL FROM verify_runs \
         WHERE id IN (SELECT value FROM json_each(?))",
        ids,
    );
    let done = record_query(&mut tx, &watch, cause, query).await?;
    tx.commit().await?;
    Ok(done)
}

/// [`record_query`] in a write transaction of its own, for a site that has only the pool.
pub async fn record_on(
    pool: &sqlx::SqlitePool,
    watch: Watch,
    cause: &str,
    query: Update<'_>,
) -> sqlx::Result<SqliteQueryResult> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let done = record_query(&mut tx, &watch, cause, query).await?;
    tx.commit().await?;
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_moved_row_is_recorded_once_and_an_unmoved_one_not_at_all() {
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query("CREATE TABLE watched (id INTEGER PRIMARY KEY, status TEXT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO watched (id, status) VALUES (1, 'running'), (2, 'passed')")
            .execute(&pool)
            .await
            .unwrap();
        let watch = Watch::new(
            "watched",
            "SELECT CAST(id AS TEXT), status, NULL FROM watched WHERE ? = 'all'",
            "all",
        );
        for _ in 0..2 {
            record_on(
                &pool,
                watch.clone(),
                "test",
                sqlx::query("UPDATE watched SET status = 'passed'"),
            )
            .await
            .unwrap();
        }
        let log = crate::transition::list_since(&pool, 0, 10).await.unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].entity_id, "1");
        assert_eq!(log[0].from_state.as_deref(), Some("running"));
        assert_eq!(log[0].to_state, "passed");
    }
}
