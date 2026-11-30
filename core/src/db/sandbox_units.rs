//! The unit <-> pool account binding (D8.1): which sandbox account each unit runs as.
//!
//! A unit keeps its account for its whole life, so `bind` is idempotent and never moves a unit to
//! another account. The row goes with the unit (`release`), and `reconcile` drops the rows of units
//! that no longer exist after a restart. Pure database code: it creates no account.

use chrono::{SecondsFormat, Utc};
use sqlx::SqlitePool;
use std::collections::HashSet;

pub const STATE_BOUND: &str = "bound";
pub const STATE_QUARANTINED: &str = "quarantined";

/// One row of `sandbox_units`.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct UnitBinding {
    pub unit_id: String,
    pub account: String,
    pub state: String,
    pub bound_at: String,
    pub updated_at: String,
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Binds `unit_id` to `account` and returns the account the unit really has. A unit already bound
/// keeps its first account (the argument is ignored); an account held by another unit is an error.
pub async fn bind(pool: &SqlitePool, unit_id: &str, account: &str) -> Result<String, sqlx::Error> {
    let at = now();
    sqlx::query(
        "INSERT INTO sandbox_units (unit_id, account, state, bound_at, updated_at)
         VALUES (?, ?, 'bound', ?, ?) ON CONFLICT(unit_id) DO NOTHING",
    )
    .bind(unit_id)
    .bind(account)
    .bind(&at)
    .bind(&at)
    .execute(pool)
    .await?;
    sqlx::query_scalar("SELECT account FROM sandbox_units WHERE unit_id = ?")
        .bind(unit_id)
        .fetch_one(pool)
        .await
}

/// Removes the binding of a removed unit. Returns whether a row existed.
pub async fn release(pool: &SqlitePool, unit_id: &str) -> Result<bool, sqlx::Error> {
    let done = sqlx::query("DELETE FROM sandbox_units WHERE unit_id = ?")
        .bind(unit_id)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// The binding of one unit, if any.
pub async fn lookup(pool: &SqlitePool, unit_id: &str) -> Result<Option<UnitBinding>, sqlx::Error> {
    sqlx::query_as("SELECT * FROM sandbox_units WHERE unit_id = ?")
        .bind(unit_id)
        .fetch_optional(pool)
        .await
}

/// Every binding, oldest first.
pub async fn list(pool: &SqlitePool) -> Result<Vec<UnitBinding>, sqlx::Error> {
    sqlx::query_as("SELECT * FROM sandbox_units ORDER BY bound_at, unit_id")
        .fetch_all(pool)
        .await
}

/// Marks a unit's account quarantined. Returns whether the unit had a binding.
pub async fn mark_quarantined(pool: &SqlitePool, unit_id: &str) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE sandbox_units SET state = 'quarantined', updated_at = ? WHERE unit_id = ?",
    )
    .bind(now())
    .bind(unit_id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Startup reconciliation: drops the bindings of units that are not in `live_units` and returns
/// their ids. A quarantined binding of a live unit is kept as it is.
pub async fn reconcile(
    pool: &SqlitePool,
    live_units: &HashSet<String>,
) -> Result<Vec<String>, sqlx::Error> {
    let mut gone = Vec::new();
    for row in list(pool).await? {
        if !live_units.contains(&row.unit_id) {
            release(pool, &row.unit_id).await?;
            gone.push(row.unit_id);
        }
    }
    Ok(gone)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sandbox_units_survive_a_restart_and_reconcile() {
        let pool = crate::testdb::fresh_shared_pool().await;
        assert_eq!(bind(&pool, "u1", "acct-a").await.unwrap(), "acct-a");
        assert_eq!(bind(&pool, "u2", "acct-b").await.unwrap(), "acct-b");
        assert_eq!(bind(&pool, "u3", "acct-c").await.unwrap(), "acct-c");
        // Idempotent: a unit keeps its account for its whole life.
        assert_eq!(bind(&pool, "u1", "acct-z").await.unwrap(), "acct-a");
        // An account in use by another unit is refused.
        assert!(bind(&pool, "u4", "acct-b").await.is_err());
        assert!(mark_quarantined(&pool, "u2").await.unwrap());
        assert!(!mark_quarantined(&pool, "nope").await.unwrap());

        // A new handle on the same database file: the daemon after a restart.
        let file: String =
            sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let reopened = SqlitePool::connect(&format!("sqlite://{file}"))
            .await
            .unwrap();

        assert_eq!(list(&reopened).await.unwrap().len(), 3);
        assert_eq!(
            lookup(&reopened, "u1").await.unwrap().unwrap().account,
            "acct-a"
        );
        assert_eq!(
            lookup(&reopened, "u2").await.unwrap().unwrap().state,
            STATE_QUARANTINED
        );

        // Only u1 and u2 survived the restart; u3's binding is dropped, quarantine is kept.
        let live: HashSet<String> = ["u1", "u2"].iter().map(|s| s.to_string()).collect();
        assert_eq!(
            reconcile(&reopened, &live).await.unwrap(),
            vec!["u3".to_string()]
        );
        assert!(lookup(&reopened, "u3").await.unwrap().is_none());
        assert_eq!(
            lookup(&reopened, "u2").await.unwrap().unwrap().state,
            STATE_QUARANTINED
        );
        assert!(reconcile(&reopened, &live).await.unwrap().is_empty());

        // Release on removal frees the account for another unit.
        assert!(release(&reopened, "u1").await.unwrap());
        assert!(!release(&reopened, "u1").await.unwrap());
        assert_eq!(bind(&reopened, "u5", "acct-a").await.unwrap(), "acct-a");
        reopened.close().await;
    }
}
