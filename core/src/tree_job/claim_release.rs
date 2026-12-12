//! Path claims of a dead sibling. A branch holds its paths until it merges or is dropped, so one
//! whose node failed or vanished while the branch sat at work would refuse every later branch over
//! those paths with a 409 for ever. `post_branch` calls [`release_dead_holders`] before it refuses:
//! such a holder is dropped, a live one still refuses.

use sqlx::SqlitePool;

use super::model::Manifest;

/// The branch states in which a dead node leaves nothing waiting for it. `parked` waits for the
/// owner, `gating`/`green`/`reviewing` are the driver's own steps, and `merged`/`dropped` hold
/// nothing: none of those are released here.
const RELEASABLE_STATES: [&str; 4] = ["open", "building", "fixing", "red"];

/// The `branch.extra` key set on a branch dropped because its node was dead.
pub(super) const RELEASED_KEY: &str = "claims_released";

/// PURE: whether a branch in `state` whose node has `node_status` (`None`: no such node row) holds
/// its paths for nothing. A closed `done`, `handoff` or `blocked` node is not dead: its branch goes
/// on to the gate or waits on a question.
pub(super) fn holder_is_dead(state: &str, node_status: Option<&str>) -> bool {
    RELEASABLE_STATES.contains(&state) && matches!(node_status, None | Some("failed"))
}

async fn node_status(pool: &SqlitePool, node: &str) -> Option<Option<String>> {
    sqlx::query_scalar::<_, String>("SELECT status FROM work_nodes WHERE id = ?")
        .bind(node)
        .fetch_optional(pool)
        .await
        .ok()
}

/// Drops, one at a time, every branch that overlaps `paths` outside the base chain and parent chain
/// and whose node is dead, until the first live holder (or none) is left. A branch with no node is
/// never dead (a start still in flight looks the same). Answers the names released; the caller
/// saves the manifest.
pub(super) async fn release_dead_holders(
    pool: &SqlitePool,
    manifest: &mut Manifest,
    paths: &[String],
    base: Option<&str>,
    parent: Option<&str>,
) -> Vec<String> {
    let mut released = Vec::new();
    while let Some(other) = super::slots::overlap_outside_base_chain(manifest, paths, base, parent)
    {
        let Some(branch) = manifest.branches.get(&other) else {
            break;
        };
        let Some(node) = branch.node_id.clone() else {
            break;
        };
        let Some(status) = node_status(pool, &node).await else {
            break; // a read error is not proof of death
        };
        if !holder_is_dead(&branch.state, status.as_deref()) {
            break;
        }
        if let Some(branch) = manifest.branches.get_mut(&other) {
            branch.state = "dropped".to_owned();
            branch
                .extra
                .insert(RELEASED_KEY.to_owned(), serde_json::json!(true));
        }
        tracing::warn!(branch = %other, "released the path claims of a branch whose node is dead");
        released.push(other);
    }
    released
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::model::Branch;

    #[test]
    fn a_failed_or_missing_node_is_dead_only_in_a_releasable_state() {
        for state in RELEASABLE_STATES {
            assert!(holder_is_dead(state, Some("failed")), "{state}");
            assert!(holder_is_dead(state, None), "{state}");
            assert!(!holder_is_dead(state, Some("running")), "{state}");
            assert!(!holder_is_dead(state, Some("done")), "{state}");
        }
        for state in ["parked", "gating", "green", "merged", "queued"] {
            assert!(!holder_is_dead(state, Some("failed")), "{state}");
        }
    }

    async fn seed_node(pool: &SqlitePool, id: &str, status: &str) {
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, created_at, \
             updated_at) VALUES (?, ?, 1, 'leaf', 't', 'g', ?, '2026-01-01T00:00:00+00:00', \
             '2026-01-01T00:00:00+00:00')",
        )
        .bind(id)
        .bind(id)
            .bind(status)
            .execute(pool)
            .await
            .unwrap();
    }

    fn holder(name: &str, node: &str, state: &str) -> Branch {
        let mut branch = Branch::new(name, &["scripts/heavy.py".to_owned()], "code", None);
        branch.node_id = Some(node.to_owned());
        branch.state = state.to_owned();
        branch
    }

    fn manifest_of(branches: Vec<Branch>) -> Manifest {
        let mut manifest = Manifest::new("t", "feat/t", "goal", "/p", &[]);
        for branch in branches {
            manifest.branches.insert(branch.name.clone(), branch);
        }
        manifest
    }

    #[tokio::test]
    async fn a_dead_holder_is_dropped_and_a_live_one_is_kept() {
        let pool = crate::testdb::fresh_pool().await;
        seed_node(&pool, "dead-node", "failed").await;
        seed_node(&pool, "live-node", "running").await;
        let paths = vec!["scripts/heavy.py".to_owned()];

        let mut manifest = manifest_of(vec![holder("heavy-pool-cap", "dead-node", "building")]);
        let released = release_dead_holders(&pool, &mut manifest, &paths, None, None).await;
        assert_eq!(released, vec!["heavy-pool-cap".to_owned()]);
        assert_eq!(manifest.branches["heavy-pool-cap"].state, "dropped");
        assert!(
            crate::tree_job::engine::overlapping_branch(&manifest, &paths).is_none(),
            "the claim must be free"
        );

        let mut manifest = manifest_of(vec![holder("alive", "live-node", "building")]);
        let released = release_dead_holders(&pool, &mut manifest, &paths, None, None).await;
        assert!(released.is_empty());
        assert_eq!(manifest.branches["alive"].state, "building");
    }

    #[tokio::test]
    async fn a_dead_holder_behind_a_live_one_is_left_alone_until_the_live_one_ends() {
        let pool = crate::testdb::fresh_pool().await;
        seed_node(&pool, "dead-node", "failed").await;
        seed_node(&pool, "live-node", "running").await;
        let paths = vec!["scripts/heavy.py".to_owned()];
        // "a-live" sorts first and refuses; the dead one behind it stays untouched.
        let mut manifest = manifest_of(vec![
            holder("a-live", "live-node", "building"),
            holder("b-dead", "dead-node", "building"),
        ]);
        let released = release_dead_holders(&pool, &mut manifest, &paths, None, None).await;
        assert!(released.is_empty());
    }

    #[tokio::test]
    async fn a_branch_with_no_node_is_never_released() {
        let pool = crate::testdb::fresh_pool().await;
        let paths = vec!["scripts/heavy.py".to_owned()];
        let mut branch = holder("starting", "x", "open");
        branch.node_id = None;
        let mut manifest = manifest_of(vec![branch]);
        let released = release_dead_holders(&pool, &mut manifest, &paths, None, None).await;
        assert!(released.is_empty());
    }
}
