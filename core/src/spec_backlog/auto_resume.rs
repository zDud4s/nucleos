//! Specs the owner already had finished pick up again on their own, bounded, through the same
//! single-spec requests the owner's finish uses. Only a spec with a finish behind it qualifies:
//! one that never started is not started here, one the owner closed (`done`, `abandoned`) or
//! deliberately handed back (`needs_owner`) is not touched, and a spec that keeps failing to move
//! goes to the owner after [`gate::RESUME_ATTEMPTS`] boots.

use sqlx::SqlitePool;

use super::gate;
use super::model::SpecStatus;
use super::store::{self, StoreError};

/// Persists a single-spec request unless one is already waiting (asking again would renew its age).
async fn queue_once(pool: &SqlitePool, spec_id: &str, project_id: &str, queued: &[String]) {
    if queued.iter().any(|id| id == spec_id) {
        return;
    }
    let now = chrono::Utc::now().to_rfc3339();
    if let Err(error) = gate::queue_spec(pool, spec_id, project_id, &now).await {
        tracing::warn!(%error, %spec_id, "could not queue a spec finish");
    }
}

async fn queued_ids(pool: &SqlitePool) -> Vec<String> {
    gate::queued_specs(pool)
        .await
        .map(|queued| queued.into_iter().map(|(spec_id, ..)| spec_id).collect())
        .unwrap_or_default()
}

/// `(spec id, project id)` of the `audited` specs a tree already ran for. A restart between two
/// rounds leaves them so: the next round sets `in_progress` only when it launches.
async fn stranded_audited(pool: &SqlitePool) -> Result<Vec<(String, String)>, StoreError> {
    Ok(sqlx::query_as(
        "SELECT id, project_id FROM specs WHERE status = 'audited' AND tree_id IS NOT NULL \
         AND tree_launched = 1 AND project_id IS NOT NULL ORDER BY project_id, path",
    )
    .fetch_all(pool)
    .await?)
}

/// Queues a single-spec finish for each `audited` spec a restart stranded between rounds. Each boot
/// counts one attempt per spec; a tree launching again ends the count, and past
/// [`gate::RESUME_ATTEMPTS`] the spec goes to the owner.
pub(super) async fn resume_stranded(pool: &SqlitePool) {
    let stranded = match stranded_audited(pool).await {
        Ok(stranded) => stranded,
        Err(error) => {
            tracing::warn!(%error, "could not look for stranded specs to resume");
            return;
        }
    };
    let queued = queued_ids(pool).await;
    for (spec_id, project_id) in stranded {
        if gate::resume_failed(pool, &gate::stranded_key(&spec_id)).await {
            let reason = format!(
                "its next round did not start after {} restarts",
                gate::RESUME_ATTEMPTS
            );
            if let Err(error) =
                store::set_status(pool, &spec_id, SpecStatus::NeedsOwner, Some(&reason)).await
            {
                tracing::warn!(%error, %spec_id, "could not hand a stranded spec to the owner");
            }
            continue;
        }
        queue_once(pool, &spec_id, &project_id, &queued).await;
    }
}

/// Queues a single-spec finish for each `blocked` spec whose dependencies have all settled (done,
/// or a review or a note, which are never built). A finish pass is what blocks a spec, so a
/// blocked one was already being finished; it waited on a dependency that has since been closed.
pub(super) async fn requeue_unblocked(pool: &SqlitePool) {
    let ready: Vec<(String, String)> = match sqlx::query_as(
        "SELECT s.id, s.project_id FROM specs s WHERE s.status = 'blocked' \
         AND s.project_id IS NOT NULL \
         AND EXISTS (SELECT 1 FROM spec_deps d WHERE d.spec_id = s.id) \
         AND NOT EXISTS (SELECT 1 FROM spec_deps d LEFT JOIN specs t ON t.id = d.depends_on \
              WHERE d.spec_id = s.id \
              AND (t.id IS NULL OR NOT (t.status = 'done' OR t.kind IN ('review', 'note')))) \
         ORDER BY s.project_id, s.path",
    )
    .fetch_all(pool)
    .await
    {
        Ok(ready) => ready,
        Err(error) => {
            tracing::warn!(%error, "could not look for unblocked specs");
            return;
        }
    };
    if ready.is_empty() {
        return;
    }
    let queued = queued_ids(pool).await;
    for (spec_id, project_id) in ready {
        queue_once(pool, &spec_id, &project_id, &queued).await;
    }
}

#[cfg(test)]
mod tests {
    use super::super::model::{DepSource, SpecKind};
    use super::*;

    const PROJECT: &str = "proj-auto-resume";

    async fn spec(pool: &SqlitePool, name: &str, status: SpecStatus) -> String {
        let path = format!("<state_dir>/specs/2026-01-01-{name}.md");
        let spec = store::upsert_by_path(pool, Some(PROJECT), &path, name, "sha-1")
            .await
            .unwrap();
        if status == SpecStatus::Done {
            store::set_audit_result(pool, &spec.id, SpecStatus::Done, None, "sha-1")
                .await
                .unwrap();
        } else {
            store::set_extraction_result(pool, &spec.id, SpecKind::Spec, status, None)
                .await
                .unwrap();
        }
        spec.id
    }

    /// An `audited` spec whose first tree ran: what a restart between two rounds leaves.
    async fn audited_with_tree(pool: &SqlitePool, name: &str) -> String {
        let id = spec(pool, name, SpecStatus::Audited).await;
        store::set_tree_id(pool, &id, "tree-1").await.unwrap();
        store::set_tree_launched(pool, &id).await.unwrap();
        id
    }

    async fn status_of(pool: &SqlitePool, id: &str) -> SpecStatus {
        store::get_spec(pool, id).await.unwrap().unwrap().status
    }

    #[tokio::test]
    async fn an_audited_spec_with_a_tree_is_resumed_after_a_restart() {
        let pool = crate::testdb::fresh_pool().await;
        let id = audited_with_tree(&pool, "stranded").await;

        resume_stranded(&pool).await;

        assert_eq!(queued_ids(&pool).await, vec![id.clone()]);
        assert_eq!(status_of(&pool, &id).await, SpecStatus::Audited);
    }

    #[tokio::test]
    async fn a_spec_that_keeps_stranding_goes_to_the_owner_past_the_bound() {
        let pool = crate::testdb::fresh_pool().await;
        let id = audited_with_tree(&pool, "stuck").await;
        // Every earlier window has passed and only the last attempt is left.
        let past = chrono::Utc::now() - chrono::Duration::minutes(1);
        crate::backoff_store::record_failure(
            &pool,
            crate::backoff_store::KIND_SPEC_RESUME,
            &gate::stranded_key(&id),
            gate::RESUME_ATTEMPTS - 1,
            past,
        )
        .await
        .unwrap();

        resume_stranded(&pool).await;

        assert_eq!(status_of(&pool, &id).await, SpecStatus::NeedsOwner);
        assert!(queued_ids(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn an_audited_spec_that_never_had_a_tree_is_not_started() {
        let pool = crate::testdb::fresh_pool().await;
        let fresh = spec(&pool, "fresh", SpecStatus::Audited).await;
        // A tree id recorded for a launch the daemon never accepted is not a tree that ran.
        let unlaunched = spec(&pool, "unlaunched", SpecStatus::Audited).await;
        store::set_tree_id(&pool, &unlaunched, "tree-x")
            .await
            .unwrap();

        resume_stranded(&pool).await;

        assert!(queued_ids(&pool).await.is_empty());
        assert_eq!(status_of(&pool, &fresh).await, SpecStatus::Audited);
    }

    #[tokio::test]
    async fn a_closed_or_handed_back_spec_is_not_resumed() {
        let pool = crate::testdb::fresh_pool().await;
        for (name, status) in [
            ("owned", SpecStatus::NeedsOwner),
            ("dropped", SpecStatus::Abandoned),
            ("finished", SpecStatus::Done),
        ] {
            let id = spec(&pool, name, status).await;
            store::set_status(&pool, &id, status, None).await.unwrap();
            store::set_tree_id(&pool, &id, "tree-1").await.unwrap();
            store::set_tree_launched(&pool, &id).await.unwrap();
        }

        resume_stranded(&pool).await;

        assert!(queued_ids(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn a_blocked_spec_whose_dependency_is_done_is_requeued() {
        let pool = crate::testdb::fresh_pool().await;
        let dependency = spec(&pool, "dependency", SpecStatus::NeedsOwner).await;
        let waiting = spec(&pool, "waiting", SpecStatus::Blocked).await;
        store::add_dep(&pool, &waiting, &dependency, DepSource::Owner)
            .await
            .unwrap();
        requeue_unblocked(&pool).await;
        assert!(queued_ids(&pool).await.is_empty(), "still not done");

        // The owner closes the dependency.
        store::set_audit_result(&pool, &dependency, SpecStatus::Done, None, "sha-1")
            .await
            .unwrap();
        requeue_unblocked(&pool).await;

        assert_eq!(queued_ids(&pool).await, vec![waiting]);
    }

    #[tokio::test]
    async fn a_blocked_spec_with_a_dependency_still_open_stays_blocked() {
        let pool = crate::testdb::fresh_pool().await;
        let finished = spec(&pool, "finished", SpecStatus::Done).await;
        let open = spec(&pool, "open", SpecStatus::NeedsOwner).await;
        let waiting = spec(&pool, "waiting", SpecStatus::Blocked).await;
        for dep in [&finished, &open] {
            store::add_dep(&pool, &waiting, dep, DepSource::Owner)
                .await
                .unwrap();
        }

        requeue_unblocked(&pool).await;

        assert!(queued_ids(&pool).await.is_empty());
        assert_eq!(status_of(&pool, &waiting).await, SpecStatus::Blocked);
    }

    #[tokio::test]
    async fn an_abandoned_or_owner_held_dependent_is_not_requeued() {
        let pool = crate::testdb::fresh_pool().await;
        let finished = spec(&pool, "finished", SpecStatus::Done).await;
        for (name, status) in [
            ("dropped", SpecStatus::Abandoned),
            ("owned", SpecStatus::NeedsOwner),
        ] {
            let id = spec(&pool, name, status).await;
            store::add_dep(&pool, &id, &finished, DepSource::Owner)
                .await
                .unwrap();
        }

        requeue_unblocked(&pool).await;

        assert!(queued_ids(&pool).await.is_empty());
    }
}
