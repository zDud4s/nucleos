//! The active holder of a project: the one machine the central names as running it now, and an
//! epoch that every move bumps. The central keeps `project_holders` (seeded by `registry::assign`:
//! the first machine to register a uid holds it at epoch 1, a later one never changes it); a node
//! keeps the copy it last read with the registry (`holder_copy`) and answers from that, never the
//! network. A move is a compare-and-swap on the epoch, so two machines taking at once get one winner
//! and one `StaleEpoch`. There is no last-active clock: the holder changes only by an explicit move.

use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};

use super::registry::RegistryProject;
use super::role::{self, Role};

/// Who holds a project, and at which epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HolderView {
    pub machine_id: String,
    pub epoch: i64,
}

#[derive(Debug)]
pub enum MoveError {
    /// The caller's epoch is not the current one; carries the current holder.
    StaleEpoch(HolderView),
    UnknownProject,
    /// The target is neither this machine nor a node device bound to a machine.
    UnknownMachine,
    NotCentral,
    Storage(sqlx::Error),
}

impl From<sqlx::Error> for MoveError {
    fn from(error: sqlx::Error) -> Self {
        MoveError::Storage(error)
    }
}

/// The central's holder row for `project_uid`.
pub async fn central_holder(
    pool: &SqlitePool,
    project_uid: &str,
) -> sqlx::Result<Option<HolderView>> {
    let row: Option<(String, i64)> =
        sqlx::query_as("SELECT machine_id, epoch FROM project_holders WHERE project_uid = ?")
            .bind(project_uid)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(machine_id, epoch)| HolderView { machine_id, epoch }))
}

/// A node's copy of the holder of `project_uid`.
pub(crate) async fn copy_holder(
    pool: &SqlitePool,
    project_uid: &str,
) -> sqlx::Result<Option<HolderView>> {
    let row: Option<(String, i64)> =
        sqlx::query_as("SELECT machine_id, epoch FROM holder_copy WHERE project_uid = ?")
            .bind(project_uid)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(machine_id, epoch)| HolderView { machine_id, epoch }))
}

/// Stores the holders of a registry the node just received, in the transaction that replaces its
/// registry copy (the caller already emptied `holder_copy`).
pub(crate) async fn store_copies(
    conn: &mut SqliteConnection,
    projects: &[RegistryProject],
    now: &str,
) -> sqlx::Result<()> {
    for project in projects {
        let Some(holder) = &project.holder else {
            continue;
        };
        sqlx::query(
            "INSERT INTO holder_copy (project_uid, machine_id, epoch, synced_at) VALUES (?, ?, ?, ?)",
        )
        .bind(&project.project_uid)
        .bind(&holder.machine_id)
        .bind(holder.epoch)
        .bind(now)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// The holder of the project with local slug `project_id`: from `project_holders` on the central
/// (through the uid it registered for this machine's project), from `holder_copy` on a node (through
/// its registry copy). `None` when the project is unknown or no registry was ever read. Two projects
/// of one slug on a node resolve to the lowest uid, as the registry copy has no other key for a slug.
pub async fn of(pool: &SqlitePool, project_id: &str) -> sqlx::Result<Option<HolderView>> {
    if role::get(pool).await? == Role::Central {
        return match super::registry::known_uid_for_local_project(pool, project_id).await? {
            Some(uid) => central_holder(pool, &uid).await,
            None => Ok(None),
        };
    }
    let own = crate::machine_id::get_or_create(pool).await?;
    let mut conn = pool.acquire().await?;
    let Some(uid) = super::registry::copy_uid_for_slug(&mut conn, project_id, &own).await? else {
        return Ok(None);
    };
    drop(conn);
    copy_holder(pool, &uid).await
}

/// Moves the holder of `project_uid` to `to_machine_id` when its epoch is still `expected_epoch`,
/// bumping the epoch. Only on the central. The target must be this machine or a node device bound to
/// that machine.
pub async fn move_to(
    pool: &SqlitePool,
    project_uid: &str,
    to_machine_id: &str,
    expected_epoch: i64,
) -> Result<HolderView, MoveError> {
    if role::get(pool).await? != Role::Central {
        return Err(MoveError::NotCentral);
    }
    let known: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM central_projects WHERE project_uid = ?")
            .bind(project_uid)
            .fetch_one(pool)
            .await?;
    if known == 0 {
        return Err(MoveError::UnknownProject);
    }
    let own = crate::machine_id::get_or_create(pool).await?;
    if to_machine_id != own {
        let bound: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM remote_devices WHERE machine_id = ? AND revoked_at IS NULL",
        )
        .bind(to_machine_id)
        .fetch_one(pool)
        .await?;
        if bound == 0 {
            return Err(MoveError::UnknownMachine);
        }
    }
    // One conditional UPDATE is the compare-and-swap: of two takes at the same epoch, one matches.
    let moved: Option<(String, i64)> = sqlx::query_as(
        "UPDATE project_holders SET machine_id = ?, epoch = epoch + 1
         WHERE project_uid = ? AND epoch = ? RETURNING machine_id, epoch",
    )
    .bind(to_machine_id)
    .bind(project_uid)
    .bind(expected_epoch)
    .fetch_optional(pool)
    .await?;
    if let Some((machine_id, epoch)) = moved {
        return Ok(HolderView { machine_id, epoch });
    }
    match central_holder(pool, project_uid).await? {
        Some(current) => Err(MoveError::StaleEpoch(current)),
        None => Err(MoveError::UnknownProject),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::central::registry::{self, RegistryView};

    const T: &str = "2026-11-22T10:00:00.000Z";
    const REMOTE: &str = "https://h/x/app.git";

    async fn central_pool() -> SqlitePool {
        let pool = crate::testdb::fresh_pool().await;
        role::set(&pool, Role::Central).await.unwrap();
        pool
    }

    /// Pairs a node device named `name` and binds it to `machine_id`, as a `hello` would.
    async fn bind_node(pool: &SqlitePool, name: &str, machine_id: &str) {
        let created = crate::remote::create_pairing_code_of_kind(
            pool,
            crate::auth::ApiTokenLevel::ReadOnly,
            false,
            crate::remote::KIND_NODE,
            name,
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        if crate::remote::exchange(pool, &created.code, chrono::Utc::now())
            .await
            .is_err()
        {
            panic!("a fresh code must exchange");
        }
        sqlx::query("UPDATE remote_devices SET machine_id = ? WHERE name = ?")
            .bind(machine_id)
            .bind(name)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn project_with_two_nodes(pool: &SqlitePool) -> String {
        let uid = registry::assign(pool, "app", Some(REMOTE), "node-a", T)
            .await
            .unwrap();
        registry::assign(pool, "app", Some(REMOTE), "node-b", T)
            .await
            .unwrap();
        bind_node(pool, "tower-a", "node-a").await;
        bind_node(pool, "tower-b", "node-b").await;
        uid
    }

    fn held(machine_id: &str, epoch: i64) -> HolderView {
        HolderView {
            machine_id: machine_id.into(),
            epoch,
        }
    }

    #[tokio::test]
    async fn the_first_registering_node_is_the_holder_at_epoch_1() {
        let pool = central_pool().await;
        let uid = registry::assign(&pool, "app", Some(REMOTE), "node-a", T)
            .await
            .unwrap();
        assert_eq!(
            central_holder(&pool, &uid).await.unwrap(),
            Some(held("node-a", 1))
        );
        let view = registry::snapshot(&pool).await.unwrap();
        assert_eq!(view.projects[0].holder, Some(held("node-a", 1)));
    }

    #[tokio::test]
    async fn a_second_machine_registering_an_existing_uid_never_changes_the_holder() {
        let pool = central_pool().await;
        let first = registry::assign(&pool, "app", Some(REMOTE), "node-a", T)
            .await
            .unwrap();
        let second = registry::assign(&pool, "app", Some(REMOTE), "node-b", T)
            .await
            .unwrap();
        assert_eq!(first, second);
        // Registering again later changes nothing either.
        registry::assign(&pool, "app", Some(REMOTE), "node-a", T)
            .await
            .unwrap();
        assert_eq!(
            central_holder(&pool, &first).await.unwrap(),
            Some(held("node-a", 1))
        );
    }

    #[tokio::test]
    async fn a_move_bumps_the_epoch_and_names_the_new_holder() {
        let pool = central_pool().await;
        let uid = project_with_two_nodes(&pool).await;
        let moved = move_to(&pool, &uid, "node-b", 1).await.unwrap();
        assert_eq!(moved, held("node-b", 2));
        assert_eq!(central_holder(&pool, &uid).await.unwrap(), Some(moved));
        // The old epoch is now stale and says who holds it.
        match move_to(&pool, &uid, "node-a", 1).await {
            Err(MoveError::StaleEpoch(current)) => assert_eq!(current, held("node-b", 2)),
            other => panic!("expected StaleEpoch, got {other:?}"),
        }
        assert!(matches!(
            move_to(&pool, "no-such-uid", "node-a", 1).await,
            Err(MoveError::UnknownProject)
        ));
    }

    #[tokio::test]
    async fn two_nodes_taking_at_once_one_wins_the_other_gets_stale_epoch() {
        let pool = central_pool().await;
        let uid = project_with_two_nodes(&pool).await;
        let (a, b) = tokio::join!(
            move_to(&pool, &uid, "node-a", 1),
            move_to(&pool, &uid, "node-b", 1)
        );
        let (won, lost) = match (a, b) {
            (Ok(won), Err(lost)) | (Err(lost), Ok(won)) => (won, lost),
            other => panic!("exactly one take wins: {other:?}"),
        };
        assert_eq!(won.epoch, 2);
        match lost {
            MoveError::StaleEpoch(current) => assert_eq!(current, won),
            other => panic!("expected StaleEpoch, got {other:?}"),
        }
        assert_eq!(central_holder(&pool, &uid).await.unwrap(), Some(won));
    }

    #[tokio::test]
    async fn moving_to_an_unbound_machine_is_refused() {
        let pool = central_pool().await;
        let uid = project_with_two_nodes(&pool).await;
        assert!(matches!(
            move_to(&pool, &uid, "node-z", 1).await,
            Err(MoveError::UnknownMachine)
        ));
        assert_eq!(
            central_holder(&pool, &uid).await.unwrap(),
            Some(held("node-a", 1))
        );
        // The central's own machine is always a valid target.
        let own = crate::machine_id::get_or_create(&pool).await.unwrap();
        assert_eq!(move_to(&pool, &uid, &own, 1).await.unwrap(), held(&own, 2));
    }

    #[tokio::test]
    async fn the_holder_is_part_of_the_registry_copy_and_survives_the_central_going_away() {
        // The central's side: the registry as it would answer.
        let central = central_pool().await;
        project_with_two_nodes(&central).await;
        let view: RegistryView = registry::snapshot(&central).await.unwrap();

        // A node stores it once; afterwards it only ever reads its own tables.
        let node = crate::testdb::fresh_pool().await;
        role::set(&node, Role::Node).await.unwrap();
        // This node is one of the project's machines (a node only resolves its own projects).
        crate::central::meta_set(&node, crate::machine_id::KEY, "node-b")
            .await
            .unwrap();
        registry::store_copy(&node, &view, T).await.unwrap();
        // No central is reachable from here: nothing in this pool names one.
        assert_eq!(of(&node, "app").await.unwrap(), Some(held("node-a", 1)));
        let copy = registry::read_copy(&node).await.unwrap();
        assert_eq!(copy.projects[0].holder, Some(held("node-a", 1)));
        assert_eq!(of(&node, "other").await.unwrap(), None);

        // A newer registry replaces the holder with the central's current one.
        let uid = view.projects[0].project_uid.clone();
        move_to(&central, &uid, "node-b", 1).await.unwrap();
        let newer = registry::snapshot(&central).await.unwrap();
        registry::store_copy(&node, &newer, T).await.unwrap();
        assert_eq!(of(&node, "app").await.unwrap(), Some(held("node-b", 2)));
    }

    #[tokio::test]
    async fn a_node_cannot_move_the_holder_on_a_node_daemon() {
        let pool = crate::testdb::fresh_pool().await;
        role::set(&pool, Role::Node).await.unwrap();
        assert!(matches!(
            move_to(&pool, "u1", "node-a", 1).await,
            Err(MoveError::NotCentral)
        ));
    }

    #[tokio::test]
    async fn the_central_answers_the_holder_of_one_of_its_own_projects_by_slug() {
        let pool = central_pool().await;
        let own = crate::machine_id::get_or_create(&pool).await.unwrap();
        registry::assign(&pool, "app", Some(REMOTE), "node-a", T)
            .await
            .unwrap();
        registry::assign(&pool, "app", Some(REMOTE), &own, T)
            .await
            .unwrap();
        assert_eq!(of(&pool, "app").await.unwrap(), Some(held("node-a", 1)));
    }
}
