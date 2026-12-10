//! A tree's own feature branch renumbers a colliding migration at land time, with no owner: the
//! VCS queue's `renumber-sequence` step is added implicitly for it. `is_tree_branch` is the single
//! predicate both `migration_gate` (which then lets the land through) and the executor (which then
//! runs the step) use, so the two cannot disagree.

use sqlx::SqlitePool;

use crate::config::IntegrationStep;
use crate::tree_job::model::JOB_TERMINAL_STATE;

const STEP_ID: &str = "tree-renumber-migrations";
const STEP_KIND: &str = "builtin:renumber-sequence";
const MIGRATIONS_DIR: &str = "core/migrations";

/// Whether `source` is the feature branch of a tree job that has not finished. An error answers
/// `false`: the old behaviour (the gate refuses, a ticket opens) is the safe one.
pub(crate) async fn is_tree_branch(pool: &SqlitePool, project_id: &str, source: &str) -> bool {
    let counted: Result<i64, sqlx::Error> = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tree_jobs WHERE project_id = ? AND feature_branch = ? AND state != ?",
    )
    .bind(project_id)
    .bind(source)
    .bind(JOB_TERMINAL_STATE)
    .fetch_one(pool)
    .await;
    match counted {
        Ok(count) => count > 0,
        Err(error) => {
            tracing::warn!(project = project_id, %error, "land: cannot tell whether the source is a tree branch");
            false
        }
    }
}

/// Why a queued delete of `branch` must be refused: it is the feature branch of a tree that has not
/// finished, whose driver merges into it and prompts agents with it. `None` lets the delete run.
pub(crate) async fn delete_refusal(
    pool: &SqlitePool,
    project_id: &str,
    branch: &str,
) -> Option<String> {
    is_tree_branch(pool, project_id, branch).await.then(|| {
        format!(
            "{branch} is the feature branch of a tree that has not finished; deleting it would strand the tree. Land or abandon the tree first"
        )
    })
}

/// The step a tree branch gets when the project declares none for the migrations directory.
pub(crate) fn implicit_migration_step() -> IntegrationStep {
    IntegrationStep {
        id: STEP_ID.to_owned(),
        kind: STEP_KIND.to_owned(),
        program: None,
        args: vec![],
        config: serde_json::json!({
            "dir": MIGRATIONS_DIR,
            "pattern": "{N:4}_*.sql",
            "references": ["core/src/**/*.rs", "core/MODULE_MAP.md"],
        }),
        config_file: None,
        timeout_secs: None,
        enabled: true,
    }
}

/// Whether a declared step is already a `renumber-sequence` over the migrations directory.
fn covers_migrations(step: &IntegrationStep) -> bool {
    step.kind == STEP_KIND
        && step
            .config
            .get("dir")
            .and_then(|value| value.as_str())
            .is_some_and(|dir| dir.replace('\\', "/").trim_end_matches('/') == MIGRATIONS_DIR)
}

/// `declared` with the implicit step placed first, iff `source` is a live tree's feature branch and
/// no declared step already renumbers the migrations directory.
pub(crate) async fn steps_for(
    pool: &SqlitePool,
    project_id: &str,
    source: &str,
    declared: Vec<IntegrationStep>,
) -> Vec<IntegrationStep> {
    if declared.iter().any(covers_migrations) || !is_tree_branch(pool, project_id, source).await {
        return declared;
    }
    let mut steps = Vec::with_capacity(declared.len() + 1);
    steps.push(implicit_migration_step());
    steps.extend(declared);
    steps
}

/// Inserts a tree job of project `p` whose feature branch is `branch`, in `state` (tests only).
#[cfg(test)]
pub(crate) async fn seed_tree(pool: &SqlitePool, id: &str, branch: &str, state: &str) {
    sqlx::query(
        "INSERT INTO tree_jobs (id, root_node_id, project_id, feature_branch, goal, state, \
         manifest, created_at, updated_at) VALUES (?, ?, 'p', ?, 'g', ?, '{}', 't', 't')",
    )
    .bind(id)
    .bind(format!("root-{id}"))
    .bind(branch)
    .bind(state)
    .execute(pool)
    .await
    .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn declared_step(kind: &str, dir: &str) -> IntegrationStep {
        IntegrationStep {
            id: "declared".to_owned(),
            kind: kind.to_owned(),
            program: None,
            args: vec![],
            config: serde_json::json!({ "dir": dir, "pattern": "{N:4}_*.sql" }),
            config_file: None,
            timeout_secs: None,
            enabled: true,
        }
    }

    #[tokio::test]
    async fn a_live_tree_feature_branch_is_a_tree_branch() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, "t1", "feat/tree", "running").await;
        assert!(is_tree_branch(&pool, "p", "feat/tree").await);
    }

    #[tokio::test]
    async fn a_finished_tree_or_a_plain_branch_is_not() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, "t1", "feat/done", JOB_TERMINAL_STATE).await;
        assert!(!is_tree_branch(&pool, "p", "feat/done").await);
        assert!(!is_tree_branch(&pool, "p", "feat/plain").await);
        // Another project's tree does not count.
        seed_tree(&pool, "t2", "feat/other", "running").await;
        assert!(!is_tree_branch(&pool, "q", "feat/other").await);
    }

    #[tokio::test]
    async fn a_live_trees_feature_branch_is_not_deleted_but_a_finished_ones_is() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, "t1", "feat/live", "running").await;
        seed_tree(&pool, "t2", "feat/done", JOB_TERMINAL_STATE).await;
        let reason = delete_refusal(&pool, "p", "feat/live").await.unwrap();
        assert!(reason.contains("feat/live"), "{reason}");
        assert!(delete_refusal(&pool, "p", "feat/done").await.is_none());
        assert!(delete_refusal(&pool, "p", "feat/plain").await.is_none());
    }

    #[tokio::test]
    async fn steps_for_adds_the_implicit_step_first_for_a_tree_branch() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, "t1", "feat/tree", "running").await;
        let other = declared_step("builtin:renumber-sequence", "db/migrations");
        let steps = steps_for(&pool, "p", "feat/tree", vec![other.clone()]).await;
        assert_eq!(steps, vec![implicit_migration_step(), other]);
    }

    #[tokio::test]
    async fn steps_for_leaves_a_plain_branch_untouched() {
        let pool = crate::testdb::fresh_pool().await;
        let steps = steps_for(&pool, "p", "feat/plain", vec![]).await;
        assert!(steps.is_empty());
    }

    #[tokio::test]
    async fn steps_for_yields_to_a_declared_step_over_the_migrations_dir() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, "t1", "feat/tree", "running").await;
        let declared = declared_step("builtin:renumber-sequence", "core/migrations/");
        let steps = steps_for(&pool, "p", "feat/tree", vec![declared.clone()]).await;
        assert_eq!(steps, vec![declared]);
    }
}
