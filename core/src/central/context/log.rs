//! The central's `context_log` (migration 0330): the one writer of the append-only log a node pulls
//! from. Entries and file versions both go through `log_insert`, so there is a single insert.

use sqlx::SqliteConnection;

/// Appends one item to the log, in the caller's transaction. `item_id` is unique: a replay of an
/// item already logged is a no-op and returns `false`. `origin_machine_id` is the authenticated
/// machine (or the central's own), never a payload claim.
pub(crate) async fn log_insert(
    conn: &mut SqliteConnection,
    project_uid: &str,
    kind: &str,
    item_id: &str,
    origin_machine_id: &str,
    payload: &str,
    fork: i64,
) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "INSERT INTO context_log \
         (project_uid, kind, item_id, origin_machine_id, payload, fork, received_at) \
         VALUES (?, ?, ?, ?, ?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')) \
         ON CONFLICT (item_id) DO NOTHING",
    )
    .bind(project_uid)
    .bind(kind)
    .bind(item_id)
    .bind(origin_machine_id)
    .bind(payload)
    .bind(fork)
    .execute(conn)
    .await?;
    Ok(done.rows_affected() > 0)
}
