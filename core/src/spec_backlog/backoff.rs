//! The sweep's per-project backoff after a failed finish pass, kept in the durable backoff store
//! (kind `spec_backlog`, key the project id) so a restart does not forget it. The next try waits
//! 1, 2, 4... minutes, an hour at most.

use std::time::Duration;

use chrono::Utc;
use sqlx::SqlitePool;

use crate::backoff_store::{self, KIND_SPEC_BACKLOG};

const BACKOFF_BASE: Duration = Duration::from_secs(60);
const BACKOFF_MAX: Duration = Duration::from_secs(60 * 60);

/// Records a failed pass and returns the length of the streak. A store error is logged and the
/// streak counts from what could be read: a lost backoff only means an earlier retry.
pub(super) async fn note_failure(pool: &SqlitePool, project_id: &str) -> u32 {
    let previous = match backoff_store::get(pool, KIND_SPEC_BACKLOG, project_id).await {
        Ok(state) => state.map_or(0, |s| s.attempts),
        Err(error) => {
            tracing::warn!(%error, %project_id, "could not read a spec backlog backoff");
            0
        }
    };
    let failures = previous.saturating_add(1);
    let delay = BACKOFF_BASE
        .saturating_mul(1u32 << (failures - 1).min(16))
        .min(BACKOFF_MAX);
    let next = Utc::now() + chrono::Duration::from_std(delay).unwrap_or(chrono::Duration::hours(1));
    if let Err(error) =
        backoff_store::record_failure(pool, KIND_SPEC_BACKLOG, project_id, failures, next).await
    {
        tracing::warn!(%error, %project_id, "could not record a spec backlog backoff");
    }
    failures
}

pub(super) async fn clear_backoff(pool: &SqlitePool, project_id: &str) {
    if let Err(error) = backoff_store::clear(pool, KIND_SPEC_BACKLOG, project_id).await {
        tracing::warn!(%error, %project_id, "could not clear a spec backlog backoff");
    }
}

pub(super) async fn backing_off(pool: &SqlitePool, project_id: &str) -> bool {
    match backoff_store::get(pool, KIND_SPEC_BACKLOG, project_id).await {
        Ok(state) => state.is_some_and(|s| s.backing_off(Utc::now())),
        Err(error) => {
            tracing::warn!(%error, %project_id, "could not read a spec backlog backoff");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_backoff_survives_a_restart_and_clear_removes_it() {
        let pool = crate::testdb::fresh_shared_pool().await;
        assert!(!backing_off(&pool, "p").await);
        assert_eq!(note_failure(&pool, "p").await, 1);
        assert_eq!(note_failure(&pool, "p").await, 2);
        let before = backoff_store::get(&pool, KIND_SPEC_BACKLOG, "p")
            .await
            .unwrap()
            .unwrap();

        let file: String =
            sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let reopened = SqlitePool::connect(&format!("sqlite://{file}"))
            .await
            .unwrap();

        assert!(backing_off(&reopened, "p").await);
        let after = backoff_store::get(&reopened, KIND_SPEC_BACKLOG, "p")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after, before);
        assert_eq!(after.attempts, 2);
        assert_eq!(
            note_failure(&reopened, "p").await,
            3,
            "the streak continues"
        );

        clear_backoff(&reopened, "p").await;
        assert!(!backing_off(&reopened, "p").await);
        reopened.close().await;
    }
}
