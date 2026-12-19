//! The owner's one write on the machine view that had no endpoint: reordering the verify queue.
//! The other actions reuse existing routes (`POST /verify/cancel`, `POST /vcs/requests/{id}/cancel`
//! and `/dismiss`).

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::Deserialize;

use crate::state::AppState;
use crate::verify::runs::{PRIORITY_AUTONOMOUS, PRIORITY_INTERACTIVE};

/// Body of `POST /ops/queue/prioritize`.
#[derive(Debug, Deserialize)]
pub struct PrioritizeArgs {
    /// The `verify_runs` id (`unit` of `POST /verify/queue`).
    pub unit: i64,
    /// `"front"` (served first) or `"back"` (served after interactive work).
    pub to: String,
}

/// `POST /ops/queue/prioritize`: sets the priority of one still-`queued` verify unit, so the
/// executor claims it earlier (`front`) or later (`back`). Admin only (the `ops` scope). 204 when
/// the unit is queued afterwards, 400 for an unknown `to`, 404 when it is not queued (gone,
/// running or finished). A real move is recorded as a `queued` -> `queued` transition with cause
/// `owner_reprioritized`.
pub async fn post_prioritize(
    State(state): State<AppState>,
    Json(args): Json<PrioritizeArgs>,
) -> StatusCode {
    let priority = match args.to.as_str() {
        "front" => PRIORITY_INTERACTIVE,
        "back" => PRIORITY_AUTONOMOUS,
        _ => return StatusCode::BAD_REQUEST,
    };
    match prioritize(&state.pool, args.unit, priority).await {
        Ok(true) => StatusCode::NO_CONTENT,
        Ok(false) => StatusCode::NOT_FOUND,
        Err(error) => {
            tracing::warn!(unit = args.unit, %error, "ops: reprioritizing a verify unit failed");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

async fn prioritize(pool: &sqlx::SqlitePool, unit: i64, priority: i64) -> sqlx::Result<bool> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let written = sqlx::query(
        "UPDATE verify_runs SET priority = ? WHERE id = ? AND status = 'queued' AND priority != ?",
    )
    .bind(priority)
    .bind(unit)
    .bind(priority)
    .execute(&mut *tx)
    .await?;
    crate::transition::record_on(
        &mut *tx,
        &written,
        "verify_run",
        unit,
        "queued",
        "queued",
        "owner_reprioritized",
        None,
    )
    .await?;
    let queued = written.rows_affected() == 1 || {
        let row: Option<(i64,)> =
            sqlx::query_as("SELECT id FROM verify_runs WHERE id = ? AND status = 'queued'")
                .bind(unit)
                .fetch_optional(&mut *tx)
                .await?;
        row.is_some()
    };
    tx.commit().await?;
    Ok(queued)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_unknown_unit_is_not_queued() {
        let pool = crate::testdb::fresh_pool().await;
        assert!(!prioritize(&pool, 999, 0).await.unwrap());
    }
}
