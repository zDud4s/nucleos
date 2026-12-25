//! §spec reserva-capacidade-e-paralelismo
//!
//! The executor's side of `autopilot_state.reserved_gates`: what is configured, how many units each
//! project has in flight, and the wait reason of a unit the reserve alone holds. The rule itself is
//! `verify_sched::reserve_filter`.
//!
//! The executor bounds units in two separate pools, so the reserve applies to each on its own: local
//! units under `max_concurrent_units`, brokered ones under `broker_ceiling`.

use std::collections::HashMap;

use sqlx::SqlitePool;

use crate::execution::capacity_reserve;

/// Units in flight per project.
pub(super) type ByProject = HashMap<Option<String>, usize>;

/// Each project's reserved gate units, only those that reserve any. A failed read reserves nothing.
pub(super) async fn configured(pool: &SqlitePool) -> Vec<(String, i64)> {
    capacity_reserve::reservations(pool)
        .await
        .into_iter()
        .filter(|row| row.reserved_gates > 0)
        .map(|row| (row.project_id, row.reserved_gates))
        .collect()
}

pub(super) fn add(counts: &mut ByProject, project: &Option<String>) {
    *counts.entry(project.clone()).or_insert(0) += 1;
}

pub(super) fn remove(counts: &mut ByProject, project: &Option<String>) {
    if let Some(count) = counts.get_mut(project) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            counts.remove(project);
        }
    }
}

/// Says why a queued unit is not starting although the pool has room.
pub(super) fn log_held(held: &[(String, usize)]) {
    for (project, units) in held {
        tracing::debug!(
            units,
            %project,
            "verify capacity: {units} unit(s) reserved for project {project}"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use super::super::Executor;
    use crate::config::VerifyConfig;
    use crate::verify::runs::{self as verify_runs, Request};

    async fn executor(max_concurrent_units: u32, root: &Path) -> Arc<Executor> {
        let config = VerifyConfig {
            max_concurrent_units,
            ..VerifyConfig::default()
        };
        let pool = crate::testdb::fresh_pool().await;
        Executor::new(pool, config, Some(root.to_path_buf()))
    }

    async fn reserve_gates(ex: &Executor, project: &str, gates: i64) {
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, reserved_gates) VALUES (?, 'off', ?)",
        )
        .bind(project)
        .bind(gates)
        .execute(&ex.pool)
        .await
        .unwrap();
    }

    /// Submits a unit of `project` that runs `argv` at the priority of a new branch gate.
    async fn submit(ex: &Arc<Executor>, project: &str, worktree: &Path, argv: &[&str]) -> i64 {
        ex.submit(Request {
            project_id: Some(project.to_owned()),
            worktree: worktree.to_string_lossy().into_owned(),
            scope: verify_runs::SCOPE_FULL.to_owned(),
            origin: verify_runs::ORIGIN_RUN.to_owned(),
            origin_id: Some(1),
            requested_by: "agent".to_owned(),
            group_name: Some("core".to_owned()),
            kind: Some("test".to_owned()),
            argv: argv.iter().map(|word| (*word).to_owned()).collect(),
            fingerprint: None,
            priority: verify_runs::PRIORITY_AUTONOMOUS,
            weight: 0,
            timeout_ms: 0,
        })
        .await
        .unwrap()
        .id
    }

    async fn all_terminal(ex: &Arc<Executor>, ids: &[i64]) {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                ex.start_ready().await;
                let mut open = false;
                for id in ids {
                    let status = ex.get(*id).await.unwrap().unwrap().status;
                    open |= status == verify_runs::STATUS_QUEUED
                        || status == verify_runs::STATUS_RUNNING;
                }
                let idle = {
                    let state = ex.lock();
                    state.units == 0 && state.brokered_units == 0
                };
                if !open && idle {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the units did not finish in time");
    }

    /// A worktree whose stand-in `scripts/gates.sh` sleeps a second: run as `sh scripts/gates.sh`
    /// it is brokered, run as `sh local.sh` it is not.
    fn sleeping_worktree() -> tempfile::TempDir {
        let wt = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(wt.path().join("scripts")).unwrap();
        std::fs::write(wt.path().join("scripts").join("gates.sh"), "sleep 1\n").unwrap();
        std::fs::write(wt.path().join("local.sh"), "sleep 1\n").unwrap();
        wt
    }

    #[tokio::test]
    async fn gate_reserve_counts_units_by_project_from_the_executor_state() {
        let root = tempfile::tempdir().unwrap();
        let wt = sleeping_worktree();
        let ex = executor(3, root.path()).await;
        reserve_gates(&ex, "zeta", 2).await;
        let mut ids = Vec::new();
        for _ in 0..3 {
            ids.push(submit(&ex, "alpha", wt.path(), &["sh", "local.sh"]).await);
        }
        ids.push(submit(&ex, "zeta", wt.path(), &["sh", "local.sh"]).await);

        assert_eq!(
            ex.start_ready().await,
            2,
            "the third unit stays kept for zeta, which runs 1 of its 2"
        );
        {
            let state = ex.lock();
            assert_eq!(state.units, 2);
            assert_eq!(state.units_by_project[&Some("alpha".to_owned())], 1);
            assert_eq!(state.units_by_project[&Some("zeta".to_owned())], 1);
        }
        all_terminal(&ex, &ids).await;
        assert!(ex.lock().units_by_project.is_empty());
    }

    /// Tree gates run behind a broker, so the reserve has to hold at the broker ceiling too.
    #[tokio::test]
    async fn gate_reserve_holds_a_brokered_unit_at_the_broker_ceiling() {
        let root = tempfile::tempdir().unwrap();
        let wt = sleeping_worktree();
        let mut ex = executor(1, root.path()).await;
        Arc::get_mut(&mut ex).expect("sole owner").broker_ceiling = 3;
        reserve_gates(&ex, "zeta", 2).await;
        let gates = ["sh", "scripts/gates.sh", "core"];
        let mut ids = Vec::new();
        for _ in 0..3 {
            ids.push(submit(&ex, "alpha", wt.path(), &gates).await);
        }
        ids.push(submit(&ex, "zeta", wt.path(), &gates).await);

        assert_eq!(ex.start_ready().await, 2);
        {
            let state = ex.lock();
            assert_eq!(state.brokered_units, 2);
            assert_eq!(state.brokered_by_project[&Some("alpha".to_owned())], 1);
            assert_eq!(state.brokered_by_project[&Some("zeta".to_owned())], 1);
        }
        all_terminal(&ex, &ids).await;
        assert!(ex.lock().brokered_by_project.is_empty());
    }
}
