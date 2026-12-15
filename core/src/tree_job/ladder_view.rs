//! The fix ladder of a tree's branches as `GET /trees/{id}` shows it, counted the way the driver
//! counts it: what a node has spent since the owner's last answer.

use serde_json::{Map, Value, json};
use sqlx::SqlitePool;

use super::decisions::links_since_owner_answer;
use super::ladder::AutonomyLimits;
use super::model::Manifest;
use super::relaunch::FIX_PREFIX;
use super::rescue;

/// `{branch: {fixes, fix_cap, rescued}}` for every branch whose node has had a gate fix since the
/// owner's last answer. A branch with none is left out, rescued or not.
pub(super) async fn ladder_view(pool: &SqlitePool, manifest: &Manifest) -> Result<Value, String> {
    let fix_cap = AutonomyLimits::load(&manifest.project_root).fix_cap;
    let mut ladder = Map::new();
    for (name, branch) in &manifest.branches {
        let Some(node) = branch.node_id.as_deref() else {
            continue;
        };
        // No link has an empty key, so excluding it counts them all.
        let fixes = links_since_owner_answer(pool, node, FIX_PREFIX, "").await?;
        if fixes == 0 {
            continue;
        }
        let rescued = rescue::spent(pool, node, "").await? > 0;
        ladder.insert(
            name.clone(),
            json!({ "fixes": fixes, "fix_cap": fix_cap, "rescued": rescued }),
        );
    }
    Ok(Value::Object(ladder))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::model::Branch;
    use crate::tree_job::relaunch::RESCUE_PREFIX;

    /// A manifest with the branch `api` on node `n` and the branch `queued` with no node.
    fn manifest(project_root: &str) -> Manifest {
        let mut manifest = Manifest::new("t", "feat/tree", "Ship it", project_root, &[]);
        for (name, node) in [("api", Some("n")), ("queued", None)] {
            let mut branch = Branch::new(name, &[], "core", None);
            branch.node_id = node.map(str::to_owned);
            manifest.branches.insert(name.to_owned(), branch);
        }
        manifest
    }

    async fn launch(pool: &SqlitePool, key: &str) {
        sqlx::query(
            "INSERT INTO tree_launches (node_id, key, prompt, project_id, cwd, mode, created_at)
             VALUES ('n', ?, 'p', NULL, NULL, 'work', '2026-12-15T10:00:00+00:00')",
        )
        .bind(key)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn owner_answer(pool: &SqlitePool, id: &str) {
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status)
             VALUES (?, NULL, 'n', 'q', 'x', 'shell', '2026-12-15T10:00:00+00:00', 'answered')",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
        launch(pool, &format!("decision-{id}")).await;
    }

    #[tokio::test]
    async fn a_node_with_no_fix_is_left_out_even_when_rescued() {
        let pool = crate::testdb::fresh_pool().await;
        let manifest = manifest("Z:/no/such/root");
        assert_eq!(ladder_view(&pool, &manifest).await.unwrap(), json!({}));

        launch(&pool, &format!("{RESCUE_PREFIX}1")).await;
        assert_eq!(ladder_view(&pool, &manifest).await.unwrap(), json!({}));
    }

    #[tokio::test]
    async fn fix_links_give_the_count_and_the_cap_and_a_rescue_link_sets_rescued() {
        let pool = crate::testdb::fresh_pool().await;
        let root = tempfile::tempdir().unwrap();
        let workflow = root.path().join(".nucleos/workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(workflow.join("speed.yaml"), "autonomy:\n  fix_cap: 2\n").unwrap();
        let manifest = manifest(root.path().to_str().unwrap());

        launch(&pool, &format!("{FIX_PREFIX}1")).await;
        launch(&pool, &format!("{FIX_PREFIX}2")).await;
        assert_eq!(
            ladder_view(&pool, &manifest).await.unwrap(),
            json!({ "api": { "fixes": 2, "fix_cap": 2, "rescued": false } })
        );

        launch(&pool, &format!("{RESCUE_PREFIX}3")).await;
        assert_eq!(
            ladder_view(&pool, &manifest).await.unwrap(),
            json!({ "api": { "fixes": 2, "fix_cap": 2, "rescued": true } })
        );
    }

    #[tokio::test]
    async fn links_before_an_owner_answer_do_not_count() {
        let pool = crate::testdb::fresh_pool().await;
        let manifest = manifest("Z:/no/such/root");
        launch(&pool, &format!("{FIX_PREFIX}1")).await;
        launch(&pool, &format!("{RESCUE_PREFIX}2")).await;
        owner_answer(&pool, "d-1").await;
        assert_eq!(ladder_view(&pool, &manifest).await.unwrap(), json!({}));

        launch(&pool, &format!("{FIX_PREFIX}3")).await;
        let cap = AutonomyLimits::default().fix_cap;
        assert_eq!(
            ladder_view(&pool, &manifest).await.unwrap(),
            json!({ "api": { "fixes": 1, "fix_cap": cap, "rescued": false } })
        );
    }
}
