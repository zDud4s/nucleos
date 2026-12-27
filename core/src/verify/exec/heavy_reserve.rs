//! §spec reserva-capacidade-e-paralelismo
//!
//! Tells `scripts/heavy.py` a project's gate reserve. The executor hands many brokered units to the
//! broker at once, so `autopilot_state.reserved_gates` must also order the broker's queue: a unit of
//! a project that reserves gate units carries the project and the reserve in its environment.
//!
//! Fails open: a read that errors, or a value that is not positive, sets nothing.

use sqlx::SqlitePool;

const PROJECT_ENV: &str = "NUCLEOS_HEAVY_PROJECT";
const RESERVE_ENV: &str = "NUCLEOS_HEAVY_RESERVE";

/// The environment a unit of `project` adds for the broker; empty for a unit that does not run
/// behind one (`brokered`), has no project, or whose project reserves no gate units.
pub(super) async fn env(
    pool: &SqlitePool,
    project: Option<&str>,
    brokered: bool,
) -> Vec<(String, String)> {
    let Some(project) = project.filter(|_| brokered) else {
        return Vec::new();
    };
    let reserved = sqlx::query_scalar::<_, i64>(
        "SELECT reserved_gates FROM autopilot_state WHERE project_id = ?1",
    )
    .bind(project)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .unwrap_or(0);
    pairs(project, reserved)
}

fn pairs(project: &str, reserved: i64) -> Vec<(String, String)> {
    if reserved <= 0 {
        return Vec::new();
    }
    vec![
        (PROJECT_ENV.to_owned(), project.to_owned()),
        (RESERVE_ENV.to_owned(), reserved.to_string()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expected(project: &str, reserve: &str) -> Vec<(String, String)> {
        vec![
            ("NUCLEOS_HEAVY_PROJECT".to_owned(), project.to_owned()),
            ("NUCLEOS_HEAVY_RESERVE".to_owned(), reserve.to_owned()),
        ]
    }

    async fn pool_with_reserve(project: &str, gates: i64) -> SqlitePool {
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, reserved_gates) VALUES (?1, 'off', ?2)",
        )
        .bind(project)
        .bind(gates)
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    #[test]
    fn only_a_positive_reserve_sets_the_variables() {
        assert_eq!(pairs("proj", 2), expected("proj", "2"));
        assert!(pairs("proj", 0).is_empty());
        assert!(pairs("proj", -1).is_empty());
    }

    #[tokio::test]
    async fn a_brokered_unit_of_a_reserving_project_carries_its_reserve() {
        let pool = pool_with_reserve("proj", 3).await;
        assert_eq!(env(&pool, Some("proj"), true).await, expected("proj", "3"));
        assert!(env(&pool, Some("proj"), false).await.is_empty());
        assert!(env(&pool, Some("other"), true).await.is_empty());
        assert!(env(&pool, None, true).await.is_empty());
    }

    #[tokio::test]
    async fn a_failed_read_sets_nothing() {
        let pool = pool_with_reserve("proj", 3).await;
        sqlx::query("ALTER TABLE autopilot_state DROP COLUMN reserved_gates")
            .execute(&pool)
            .await
            .unwrap();
        assert!(env(&pool, Some("proj"), true).await.is_empty());
    }
}
