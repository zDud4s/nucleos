//! A tree that sits stuck (an open decision, or a land that failed its allowance) while its spec is
//! already satisfied on the integration branch is closed as superseded instead of parked for ever.
//!
//! This module only detects "stuck" and writes the end state. Whether the spec is really done is
//! decided by the audit in `spec_backlog::stuck_audit`; nothing here touches git.

use serde_json::json;
use sqlx::SqlitePool;

use super::driver::persist;
use super::http::job_lock;
use super::model::JOB_TERMINAL_STATE;
use super::retry::{LAND_ATTEMPTS, land_record};
use super::{decisions, obsolete, store};

/// True when tree `tree_id` is live and waits on somebody: it has an open decision, or its land
/// record reached `LAND_ATTEMPTS`. A missing or finished tree is not stuck.
pub async fn is_stuck(pool: &SqlitePool, tree_id: &str) -> Result<bool, String> {
    let Some(job) = store::load(pool, tree_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(false);
    };
    if job.state == JOB_TERMINAL_STATE {
        return Ok(false);
    }
    let count = land_record(&job)
        .get("count")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    if count >= LAND_ATTEMPTS {
        return Ok(true);
    }
    let open: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM decisions WHERE tree_id = ? AND status = ?")
            .bind(tree_id)
            .bind(decisions::STATUS_OPEN)
            .fetch_one(pool)
            .await
            .map_err(|e| e.to_string())?;
    Ok(open > 0)
}

/// Finishes tree `tree_id` as superseded: `landing = "superseded"`, the reason recorded, its open
/// decisions closed. Never touches the feature branch or the integration branch. A finished or
/// missing tree is left as it is.
pub async fn supersede(pool: &SqlitePool, tree_id: &str, reason: &str) -> Result<(), String> {
    let lock = job_lock(tree_id);
    let _guard = lock.lock().await;
    let Some(mut job) = store::load(pool, tree_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    if job.state == JOB_TERMINAL_STATE {
        return Ok(());
    }
    job.state = JOB_TERMINAL_STATE.to_owned();
    job.manifest.state = JOB_TERMINAL_STATE.to_owned();
    job.manifest
        .extra
        .insert("landing".to_owned(), json!("superseded"));
    job.manifest
        .extra
        .insert("superseded_reason".to_owned(), json!(reason));
    persist(pool, &mut job).await?;
    obsolete::close_tree_logged(pool, tree_id, reason).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::model::Manifest;
    use crate::tree_job::retry::set_land_record;
    use crate::tree_job::store::TreeJob;

    const TREE: &str = "tree-1";
    const STAMP: &str = "2026-11-26T10:00:00+00:00";

    fn job(state: &str) -> TreeJob {
        let mut manifest = Manifest::new(TREE, "feat/tree", "Ship it", "C:/Projects/nucleos", &[]);
        manifest.state = state.to_owned();
        TreeJob {
            id: TREE.to_owned(),
            root_node_id: "root-1".to_owned(),
            project_id: Some("project-1".to_owned()),
            feature_branch: Some("feat/tree".to_owned()),
            goal: "Ship it".to_owned(),
            state: state.to_owned(),
            manifest,
            contract: None,
            created_at: STAMP.to_owned(),
            updated_at: STAMP.to_owned(),
        }
    }

    async fn seeded(state: &str) -> SqlitePool {
        let pool = crate::testdb::fresh_pool().await;
        store::save(&pool, &job(state)).await.unwrap();
        pool
    }

    async fn open_decision(pool: &SqlitePool) {
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status)
             VALUES ('d-1', ?, 'root-1', 'what now?', NULL, 'agent', ?, 'open')",
        )
        .bind(TREE)
        .bind(STAMP)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_tree_with_an_open_decision_is_stuck() {
        let pool = seeded("running").await;
        open_decision(&pool).await;

        assert!(is_stuck(&pool, TREE).await.unwrap());
    }

    #[tokio::test]
    async fn a_tree_at_the_land_cap_is_stuck() {
        let pool = seeded("running").await;
        let mut stored = store::load(&pool, TREE).await.unwrap().unwrap();
        set_land_record(&mut stored, LAND_ATTEMPTS, "hook refused");
        store::update(&pool, &stored).await.unwrap();

        assert!(is_stuck(&pool, TREE).await.unwrap());
    }

    #[tokio::test]
    async fn a_running_tree_is_not_stuck() {
        let pool = seeded("running").await;
        let mut stored = store::load(&pool, TREE).await.unwrap().unwrap();
        set_land_record(&mut stored, LAND_ATTEMPTS - 1, "one more try");
        store::update(&pool, &stored).await.unwrap();

        assert!(!is_stuck(&pool, TREE).await.unwrap());
    }

    #[tokio::test]
    async fn supersede_finishes_the_job_and_closes_its_decisions() {
        let pool = seeded("running").await;
        open_decision(&pool).await;

        supersede(&pool, TREE, "master already meets the spec")
            .await
            .unwrap();

        let stored = store::load(&pool, TREE).await.unwrap().unwrap();
        assert_eq!(stored.state, JOB_TERMINAL_STATE);
        assert_eq!(stored.manifest.state, JOB_TERMINAL_STATE);
        assert_eq!(
            stored.manifest.extra.get("landing"),
            Some(&json!("superseded"))
        );
        let status: String = sqlx::query_scalar("SELECT status FROM decisions WHERE id = 'd-1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, decisions::STATUS_OBSOLETE);
        assert!(!is_stuck(&pool, TREE).await.unwrap());
    }

    #[tokio::test]
    async fn supersede_of_a_finished_tree_is_a_no_op() {
        let pool = seeded(JOB_TERMINAL_STATE).await;

        supersede(&pool, TREE, "late").await.unwrap();

        let stored = store::load(&pool, TREE).await.unwrap().unwrap();
        assert!(!stored.manifest.extra.contains_key("landing"));
    }
}
