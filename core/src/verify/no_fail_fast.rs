//! `NUCLEOS_GATE_NO_FAIL_FAST=1` for the units of a tree branch gate and its fix-loop re-gates, so
//! one red gate names every failing test and one fix round can address them together, and for the
//! post-merge gate and probe units, so their red rows can be compared with an inherited red. The
//! post-merge gate also gets `NUCLEOS_GATE_KEEP_GOING=1`, so the steps after a red one are recorded.
//! Never for a flake check, a bisection, an interactive or a non-tree job verify.

use sqlx::SqlitePool;

use super::runs;

/// Read by `scripts/gates.sh`.
pub const NO_FAIL_FAST_ENV: &str = "NUCLEOS_GATE_NO_FAIL_FAST";

/// Read by `scripts/gates.sh`.
pub const KEEP_GOING_ENV: &str = "NUCLEOS_GATE_KEEP_GOING";

/// The variables for `unit_id`, by who asked for it; empty on any doubt. The post-merge gate and the
/// probe are told apart by the unit's `requested_by`, a tree gate by the caller of its request.
pub async fn env(pool: &SqlitePool, unit_id: i64) -> Vec<(String, String)> {
    let unit: Result<Option<(String, Option<String>)>, sqlx::Error> = sqlx::query_as(
        "SELECT u.requested_by, r.caller FROM verify_runs u
         LEFT JOIN verify_requests r ON r.id = u.origin_id AND u.origin = ?
         WHERE u.id = ?",
    )
    .bind(runs::ORIGIN_VERIFY)
    .bind(unit_id)
    .fetch_optional(pool)
    .await;
    let (requested_by, caller) = match unit {
        Ok(Some(unit)) => unit,
        Ok(None) => return Vec::new(),
        Err(error) => {
            tracing::warn!(%error, unit_id, "verify: cannot tell who asked for a unit");
            return Vec::new();
        }
    };
    let names: &[&str] = match requested_by.as_str() {
        runs::REQUESTED_BY_POSTGATE => &[NO_FAIL_FAST_ENV, KEEP_GOING_ENV],
        runs::REQUESTED_BY_PROBE => &[NO_FAIL_FAST_ENV],
        runs::REQUESTED_BY_FLAKE_CHECK | runs::REQUESTED_BY_BISECT => &[],
        _ => match caller {
            Some(caller) if super::read_access::is_tree_gate(pool, &caller).await => {
                &[NO_FAIL_FAST_ENV]
            }
            _ => &[],
        },
    };
    names
        .iter()
        .map(|name| ((*name).to_owned(), "1".to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::landing::scope_caller_id;
    use crate::verify::caller::Caller;

    const TREE: &str = "tree-no-fail-fast";

    /// A unit of `requested_by` filed by the request of `caller`.
    async fn unit_of(pool: &SqlitePool, caller: &str, requested_by: &str) -> i64 {
        let request = sqlx::query(
            "INSERT INTO verify_requests (project_id, worktree, kind, scope, priority, caller,
                                          created_at, plan)
             VALUES ('p', '/w', 'test', 'scope', 1, ?, '2026-01-01T00:00:00Z', '[]')",
        )
        .bind(caller)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid();
        runs::enqueue(
            pool,
            &runs::Request {
                project_id: Some("p".to_owned()),
                worktree: "/w".to_owned(),
                scope: runs::SCOPE_FULL.to_owned(),
                origin: runs::ORIGIN_VERIFY.to_owned(),
                origin_id: Some(request),
                requested_by: requested_by.to_owned(),
                group_name: Some("core".to_owned()),
                kind: Some("test".to_owned()),
                argv: vec!["x".to_owned()],
                fingerprint: None,
                priority: runs::PRIORITY_INTERACTIVE,
                weight: 1,
                timeout_ms: 0,
            },
            0,
        )
        .await
        .unwrap()
        .id
    }

    async fn tree_pool() -> SqlitePool {
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, created_at, updated_at)
             VALUES (?, 'root', 'g', 'open', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .bind(TREE)
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    fn set(names: &[&str]) -> Vec<(String, String)> {
        names
            .iter()
            .map(|name| ((*name).to_owned(), "1".to_owned()))
            .collect()
    }

    #[tokio::test]
    async fn a_tree_gate_unit_runs_without_fail_fast() {
        let pool = tree_pool().await;
        let gate = Caller::Job(scope_caller_id(TREE)).label();
        let id = unit_of(&pool, &gate, "scope").await;
        assert_eq!(env(&pool, id).await, set(&[NO_FAIL_FAST_ENV]));
    }

    #[tokio::test]
    async fn a_postgate_unit_runs_without_fail_fast_and_keeps_going() {
        let pool = tree_pool().await;
        let caller = Caller::Postgate.label();
        let id = unit_of(&pool, &caller, runs::REQUESTED_BY_POSTGATE).await;
        assert_eq!(
            env(&pool, id).await,
            set(&[NO_FAIL_FAST_ENV, KEEP_GOING_ENV])
        );
    }

    #[tokio::test]
    async fn a_probe_unit_runs_without_fail_fast() {
        let pool = tree_pool().await;
        let caller = Caller::Probe.label();
        let id = unit_of(&pool, &caller, runs::REQUESTED_BY_PROBE).await;
        assert_eq!(env(&pool, id).await, set(&[NO_FAIL_FAST_ENV]));
    }

    #[tokio::test]
    async fn no_other_unit_gets_it() {
        let pool = tree_pool().await;
        let gate = Caller::Job(scope_caller_id(TREE)).label();
        for requested_by in [runs::REQUESTED_BY_FLAKE_CHECK, runs::REQUESTED_BY_BISECT] {
            let id = unit_of(&pool, &gate, requested_by).await;
            assert!(env(&pool, id).await.is_empty(), "{requested_by}");
        }
        let spec_audit = Caller::Job(scope_caller_id("a-spec")).label();
        let plain_job = Caller::Job(7).label();
        for caller in [spec_audit.as_str(), plain_job.as_str(), "agent", "run:1"] {
            let id = unit_of(&pool, caller, "scope").await;
            assert!(env(&pool, id).await.is_empty(), "{caller}");
        }
        assert!(env(&pool, 9999).await.is_empty());
    }
}
