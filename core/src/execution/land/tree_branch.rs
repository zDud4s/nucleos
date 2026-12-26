//! Which branches belong to a live tree job: the feature branch of a tree that has not finished is
//! not to be deleted under its driver.

use sqlx::SqlitePool;

use crate::tree_job::model::JOB_TERMINAL_STATE;

/// Whether `source` is the feature branch of a tree job that has not finished. An error answers
/// `false`.
async fn is_tree_branch(pool: &SqlitePool, project_id: &str, source: &str) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Inserts a tree job of project `p` whose feature branch is `branch`, in `state`.
    async fn seed_tree(pool: &SqlitePool, id: &str, branch: &str, state: &str) {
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
}
