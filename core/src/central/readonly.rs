//! A machine that does not hold a project is read-only for it: it starts no run and writes no
//! context entry, until the owner makes it the holder again with `take`. The answer comes from the
//! holder this machine already stores (`project_holders` on the central, `holder_copy` on a node),
//! never the network, so a node that is offline keeps working until it next reads the registry.
//!
//! There is no owner override in this phase. Chats, reads (`context_list`) and the generated views
//! are never refused.

use sqlx::{SqliteConnection, SqlitePool};

use super::role::Role;
use super::{LINK_KEY, ROLE_KEY};

/// Why this machine may not work on `project_id`, or `None` when it may: it holds the project, the
/// project is unknown here, or no registry was ever read (a node that never reached a central).
pub async fn refusal(pool: &SqlitePool, project_id: &str) -> sqlx::Result<Option<String>> {
    refusal_on(&mut *pool.acquire().await?, project_id).await
}

/// [`refusal`] on a connection, for `concurrency::room_for_on`, which may run inside a transaction.
pub(crate) async fn refusal_on(
    conn: &mut SqliteConnection,
    project_id: &str,
) -> sqlx::Result<Option<String>> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM schema_meta WHERE key IN (?, ?, ?)")
            .bind(ROLE_KEY)
            .bind(LINK_KEY)
            .bind(crate::machine_id::KEY)
            .fetch_all(&mut *conn)
            .await?;
    let get = |key: &str| rows.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    // Without a machine id nothing was ever registered or synced from here.
    let Some(own) = get(crate::machine_id::KEY) else {
        return Ok(None);
    };
    let holder: Option<String> = match get(ROLE_KEY).and_then(Role::from_str) {
        Some(Role::Central) => {
            sqlx::query_scalar(
                "SELECT h.machine_id FROM central_projects p
                 JOIN central_project_nodes n ON n.project_uid = p.project_uid
                 JOIN project_holders h ON h.project_uid = p.project_uid
                 WHERE p.slug = ? AND n.machine_id = ?
                 ORDER BY n.last_seen DESC, p.project_uid LIMIT 1",
            )
            .bind(project_id)
            .bind(own)
            .fetch_optional(&mut *conn)
            .await?
        }
        Some(Role::Node) if get(LINK_KEY).is_some() => {
            match super::registry::copy_uid_for_slug(&mut *conn, project_id, own).await? {
                Some(uid) => {
                    sqlx::query_scalar("SELECT machine_id FROM holder_copy WHERE project_uid = ?")
                        .bind(uid)
                        .fetch_optional(&mut *conn)
                        .await?
                }
                None => None,
            }
        }
        _ => None,
    };
    Ok(holder
        .filter(|holder| holder != own)
        .map(|holder| reason(project_id, &holder)))
}

fn reason(project_id: &str, holder: &str) -> String {
    format!(
        "`{project_id}` is held by machine {holder}; take it on this machine to work on it here"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::central::context::api::{self, Op};
    use crate::central::context::{entries, view};
    use crate::central::holder::HolderView;
    use crate::central::registry;
    use crate::central::{meta_set, role};
    use crate::execution::concurrency::{self, NoRoom};
    use axum::http::StatusCode;

    const T: &str = "2026-11-22T10:00:00.000Z";
    const REMOTE: &str = "https://h/x/app.git";

    fn held(machine_id: &str, epoch: i64) -> HolderView {
        HolderView {
            machine_id: machine_id.into(),
            epoch,
        }
    }

    /// A linked node whose registry copy says `holder` holds `app` (`None`: no copy at all).
    async fn node(holder: Option<&str>) -> (SqlitePool, String) {
        let pool = crate::testdb::fresh_pool().await;
        role::set(&pool, Role::Node).await.unwrap();
        meta_set(&pool, LINK_KEY, "https://central.example")
            .await
            .unwrap();
        let own = crate::machine_id::get_or_create(&pool).await.unwrap();
        if let Some(holder) = holder {
            copy_names(&pool, holder, 1).await;
        }
        (pool, own)
    }

    /// Stores a registry copy in which `holder` holds `app` at `epoch`.
    async fn copy_names(pool: &SqlitePool, holder: &str, epoch: i64) {
        let central = crate::testdb::fresh_pool().await;
        role::set(&central, Role::Central).await.unwrap();
        registry::assign(&central, "app", Some(REMOTE), "someone", T)
            .await
            .unwrap();
        let own = crate::machine_id::get_or_create(pool).await.unwrap();
        registry::assign(&central, "app", Some(REMOTE), &own, T)
            .await
            .unwrap();
        let mut view = registry::snapshot(&central).await.unwrap();
        view.projects[0].holder = Some(held(holder, epoch));
        registry::store_copy(pool, &view, T).await.unwrap();
    }

    #[tokio::test]
    async fn a_node_resolves_its_own_slug_not_another_nodes_same_slug() {
        let (pool, own) = node(None).await;
        // Two remoteless `app` projects with distinct uids: the other node's is held by it, ours by us.
        let label = |id: &str| crate::central::registry::MachineLabel {
            machine_id: id.into(),
            name: id.into(),
        };
        let project = |uid: &str, machine: &str| crate::central::registry::RegistryProject {
            project_uid: uid.into(),
            slug: "app".into(),
            remote: None,
            machines: vec![label(machine)],
            holder: Some(held(machine, 1)),
        };
        let view = registry::RegistryView {
            // The other node's uid sorts first, so a slug-only lookup would pick it.
            projects: vec![project("uid-a", "node-other"), project("uid-b", &own)],
            synced_at: None,
        };
        registry::store_copy(&pool, &view, T).await.unwrap();
        assert_eq!(refusal(&pool, "app").await.unwrap(), None);
        assert_eq!(
            crate::central::holder::of(&pool, "app").await.unwrap(),
            Some(held(&own, 1))
        );
    }

    /// A central where `first` registered `app` (so it holds it) and then the central itself did.
    async fn central(first: &str) -> (SqlitePool, String) {
        let pool = crate::testdb::fresh_pool().await;
        role::set(&pool, Role::Central).await.unwrap();
        let own = crate::machine_id::get_or_create(&pool).await.unwrap();
        let first = if first == "own" { own.as_str() } else { first };
        registry::assign(&pool, "app", Some(REMOTE), first, T)
            .await
            .unwrap();
        registry::assign(&pool, "app", Some(REMOTE), &own, T)
            .await
            .unwrap();
        (pool, own)
    }

    fn memory_op() -> Op {
        Op::MemoryAppend {
            topic: "core".into(),
            body: "a fact".into(),
            supersedes: None,
        }
    }

    async fn append(pool: &SqlitePool, dir: &std::path::Path) -> Result<(), StatusCode> {
        api::apply(pool, "app", dir, &memory_op())
            .await
            .map(|_| ())
            .map_err(|(status, _)| status)
    }

    #[tokio::test]
    async fn the_previous_node_refuses_project_runs_and_context_writes_once_its_copy_names_another_holder()
     {
        let (pool, _) = node(Some("node-b")).await;
        let reason = refusal(&pool, "app").await.unwrap().unwrap();
        assert!(reason.contains("node-b"), "{reason}");
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(append(&pool, dir.path()).await, Err(StatusCode::CONFLICT));
        let decision = Op::DecisionAppend {
            decision: "d".into(),
            why: "w".into(),
            consequence: "c".into(),
            revisit: "r".into(),
            supersedes: None,
        };
        let refused = api::apply(&pool, "app", dir.path(), &decision).await;
        assert_eq!(refused.unwrap_err().0, StatusCode::CONFLICT);
        assert!(
            entries::live(&pool, "app", entries::EntryKind::Memory)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            concurrency::room_for(&pool, "app").await.unwrap(),
            Some(NoRoom::ReadOnlyNode)
        );
        // Another project is untouched.
        assert_eq!(refusal(&pool, "other").await.unwrap(), None);
    }

    #[tokio::test]
    async fn the_central_refuses_project_runs_and_context_writes_when_another_node_holds_the_project()
     {
        let (pool, _) = central("node-a").await;
        let reason = refusal(&pool, "app").await.unwrap().unwrap();
        assert!(reason.contains("node-a"), "{reason}");
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(append(&pool, dir.path()).await, Err(StatusCode::CONFLICT));
        assert_eq!(
            concurrency::room_for(&pool, "app").await.unwrap(),
            Some(NoRoom::ReadOnlyNode)
        );
    }

    #[tokio::test]
    async fn the_central_works_on_a_project_it_holds() {
        let (pool, _) = central("own").await;
        assert_eq!(refusal(&pool, "app").await.unwrap(), None);
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(append(&pool, dir.path()).await, Ok(()));
        assert_eq!(concurrency::room_for(&pool, "app").await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_node_that_never_synced_the_registry_is_not_read_only() {
        let (pool, _) = node(None).await;
        assert_eq!(refusal(&pool, "app").await.unwrap(), None);
        // Nor is a daemon with no role at all.
        let plain = crate::testdb::fresh_pool().await;
        assert_eq!(refusal(&plain, "app").await.unwrap(), None);
        // A stale copy on a node that left its central names nobody.
        let (unlinked, _) = node(Some("node-b")).await;
        sqlx::query("DELETE FROM schema_meta WHERE key = ?")
            .bind(LINK_KEY)
            .execute(&unlinked)
            .await
            .unwrap();
        assert_eq!(refusal(&unlinked, "app").await.unwrap(), None);
    }

    #[tokio::test]
    async fn the_holder_itself_is_never_read_only() {
        let pool = crate::testdb::fresh_pool().await;
        role::set(&pool, Role::Node).await.unwrap();
        meta_set(&pool, LINK_KEY, "https://central.example")
            .await
            .unwrap();
        let own = crate::machine_id::get_or_create(&pool).await.unwrap();
        copy_names(&pool, &own, 3).await;
        assert_eq!(refusal(&pool, "app").await.unwrap(), None);
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(append(&pool, dir.path()).await, Ok(()));
    }

    #[tokio::test]
    async fn there_is_no_owner_override_the_owner_must_take_first() {
        let (pool, own) = node(Some("node-b")).await;
        // Whatever the caller's authority, only the stored holder decides: still refused.
        assert!(refusal(&pool, "app").await.unwrap().is_some());
        // Taking moves the holder on the central; once the node reads the new registry it works.
        copy_names(&pool, &own, 2).await;
        assert_eq!(refusal(&pool, "app").await.unwrap(), None);
    }

    #[tokio::test]
    async fn reads_chats_and_the_generated_views_stay_available_on_a_read_only_machine() {
        let (pool, _) = node(Some("node-b")).await;
        let dir = tempfile::tempdir().unwrap();
        let listed = api::apply(
            &pool,
            "app",
            dir.path(),
            &Op::List {
                kind: "memory".into(),
                topic: None,
            },
        )
        .await;
        assert!(listed.is_ok());
        view::ensure(&pool, "app", dir.path()).await.unwrap();
        // Chats are not a gated route.
        assert!(!crate::central::gate::gated(
            &axum::http::Method::POST,
            "/assistant/message"
        ));
    }

    #[tokio::test]
    async fn an_offline_previous_node_keeps_working_until_it_syncs_and_its_late_entries_still_reach_the_new_holder()
     {
        let (pool, own) = node(None).await;
        copy_names(&pool, &own, 1).await;
        let dir = tempfile::tempdir().unwrap();
        // The central moved the project to B, but this node has not read the registry yet.
        assert_eq!(append(&pool, dir.path()).await, Ok(()));
        let queued: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM outbox WHERE kind = 'context_entry'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(queued, 1, "the late entry waits in the outbox for its push");
        // It reconnects: the registry copy now names B. The queued entry is untouched, new ones
        // are refused.
        copy_names(&pool, "node-b", 2).await;
        assert_eq!(append(&pool, dir.path()).await, Err(StatusCode::CONFLICT));
        let still: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM outbox WHERE kind = 'context_entry'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(still, 1);
    }

    #[tokio::test]
    async fn room_for_reports_read_only_node_to_the_scheduler() {
        let (pool, _) = node(Some("node-b")).await;
        assert_eq!(
            concurrency::room_for(&pool, "app").await.unwrap(),
            Some(NoRoom::ReadOnlyNode)
        );
        let claim = concurrency::claim(&pool, "app", crate::execution::worktree::Owner::Job(1))
            .await
            .unwrap();
        assert_eq!(claim, concurrency::ClaimOutcome::Full(NoRoom::ReadOnlyNode));
        assert!(NoRoom::ReadOnlyNode.reason().contains("read-only"));
    }

    #[tokio::test]
    async fn a_hand_edit_on_a_read_only_machine_is_quarantined_not_imported() {
        let (pool, own) = node(None).await;
        copy_names(&pool, &own, 1).await;
        let dir = tempfile::tempdir().unwrap();
        append(&pool, dir.path()).await.unwrap();
        let path = dir.path().join(view::MEMORY_FILE);
        copy_names(&pool, "node-b", 2).await;
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("- 2026-11-22 [core] a hand edit\n");
        std::fs::write(&path, text).unwrap();
        let report = view::ensure(&pool, "app", dir.path()).await.unwrap();
        assert_eq!(report.imported.quarantined, 1);
        assert_eq!(report.imported.imported, 0);
        let live = entries::live(&pool, "app", entries::EntryKind::Memory)
            .await
            .unwrap();
        assert_eq!(live.len(), 1);
        let reason: String = sqlx::query_scalar("SELECT reason FROM context_quarantine")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(reason, "read_only");
        // What was refused is kept beside the file, once.
        view::ensure(&pool, "app", dir.path()).await.unwrap();
        let kept = std::fs::read_to_string(dir.path().join("memory.unmerged.md")).unwrap();
        assert!(kept.contains("a hand edit"));
        assert!(!dir.path().join("memory.unmerged.1.md").exists());
        // The render restored the file from the entries.
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("hand edit")
        );
    }
}
