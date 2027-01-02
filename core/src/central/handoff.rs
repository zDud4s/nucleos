//! Changing the central machine. The owner exports the registry bundle from the old
//! central, imports it on the new one, demotes the old one, and re-pairs the nodes with the existing
//! join. The bundle carries only what no node can rebuild: the project uids (`central_projects`),
//! the holders with their epochs (`project_holders`) and the authored rules. Runs, devtime, quota,
//! records and context come back through the nodes: a node that joins resets its descriptors and
//! context cursor and re-queues its history. The bundle never carries a local path, a token, a
//! session or a node credential. There is no automatic election.

use std::collections::HashSet;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::role::{self, Role};
use super::{
    LINK_KEY, PROTOCOL_VERSION, ROLE_KEY, RULES_COPY_KEY, RULES_KEY, SESSION_REFUSED_KEY,
    VERDICT_KEY, rules,
};

/// `schema_meta` key stamping when this machine stopped being the central (informational).
pub const HANDED_OFF_AT_KEY: &str = "central.handed_off_at";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bundle {
    pub protocol: u32,
    pub from_machine_id: String,
    pub exported_at: String,
    pub projects: Vec<BundleProject>,
    pub holders: Vec<BundleHolder>,
    pub rules: rules::Authored,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleProject {
    pub project_uid: String,
    pub slug: String,
    pub remote: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleHolder {
    pub project_uid: String,
    pub machine_id: String,
    pub epoch: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportOutcome {
    pub projects: usize,
    pub holders: usize,
}

#[derive(Debug)]
pub enum HandoffError {
    /// Export and demote only make sense on the central.
    NotCentral,
    /// The bundle comes from a build speaking a newer protocol than this one.
    ProtocolTooNew,
    /// The importing machine already has registered projects; it is never overwritten.
    CentralHasProjects,
    /// The bundle contradicts itself.
    Invalid(String),
    Storage(sqlx::Error),
}

impl From<sqlx::Error> for HandoffError {
    fn from(error: sqlx::Error) -> Self {
        HandoffError::Storage(error)
    }
}

impl std::fmt::Display for HandoffError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HandoffError::NotCentral => write!(f, "this machine is not the central"),
            HandoffError::ProtocolTooNew => write!(f, "the bundle is from a newer protocol"),
            HandoffError::CentralHasProjects => write!(f, "this central already has projects"),
            HandoffError::Invalid(why) => write!(f, "invalid bundle: {why}"),
            HandoffError::Storage(error) => write!(f, "storage failed: {error}"),
        }
    }
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// The registry bundle of this central. Only the central has one to hand over.
pub async fn export(pool: &SqlitePool) -> Result<Bundle, HandoffError> {
    if role::get(pool).await? != Role::Central {
        return Err(HandoffError::NotCentral);
    }
    let projects: Vec<(String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT project_uid, slug, remote, created_at FROM central_projects ORDER BY project_uid",
    )
    .fetch_all(pool)
    .await?;
    let holders: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT project_uid, machine_id, epoch FROM project_holders ORDER BY project_uid",
    )
    .fetch_all(pool)
    .await?;
    let current = rules::current(pool).await?;
    Ok(Bundle {
        protocol: PROTOCOL_VERSION,
        from_machine_id: current.central_machine_id,
        exported_at: stamp(Utc::now()),
        projects: projects
            .into_iter()
            .map(|(project_uid, slug, remote, created_at)| BundleProject {
                project_uid,
                slug,
                remote,
                created_at,
            })
            .collect(),
        holders: holders
            .into_iter()
            .map(|(project_uid, machine_id, epoch)| BundleHolder {
                project_uid,
                machine_id,
                epoch,
            })
            .collect(),
        rules: rules::Authored {
            min_protocol: current.min_protocol,
            max_protocol: current.max_protocol,
            workflow_bundle: current.workflow_bundle,
        },
    })
}

/// What must hold before anything is written.
fn validate(bundle: &Bundle) -> Result<(), HandoffError> {
    if bundle.protocol > PROTOCOL_VERSION {
        return Err(HandoffError::ProtocolTooNew);
    }
    let invalid = |why: &str| Err(HandoffError::Invalid(why.to_owned()));
    if bundle.rules.min_protocol > bundle.rules.max_protocol {
        return invalid("the protocol window is inverted");
    }
    let mut uids = HashSet::new();
    let mut keys = HashSet::new();
    for project in &bundle.projects {
        if project.project_uid.is_empty() || project.slug.is_empty() {
            return invalid("a project has no uid or slug");
        }
        if !uids.insert(project.project_uid.as_str()) {
            return invalid("a project uid is repeated");
        }
        if !keys.insert((project.slug.as_str(), project.remote.as_deref())) {
            return invalid("a slug and remote pair is repeated");
        }
    }
    let mut held = HashSet::new();
    for holder in &bundle.holders {
        if !uids.contains(holder.project_uid.as_str()) {
            return invalid("a holder names an unknown project");
        }
        if holder.machine_id.is_empty() || holder.epoch < 1 {
            return invalid("a holder has no machine or a bad epoch");
        }
        if !held.insert(holder.project_uid.as_str()) {
            return invalid("a project has two holders");
        }
    }
    Ok(())
}

/// Makes this machine the central with the bundle's registry. All or nothing: any failure leaves the
/// role, the registry and the node's own copies as they were. The node's credentials are secrets
/// outside the database; the route forgets them.
pub async fn import(pool: &SqlitePool, bundle: &Bundle) -> Result<ImportOutcome, HandoffError> {
    validate(bundle)?;
    let mut tx = pool.begin().await?;
    let existing: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM central_projects")
        .fetch_one(&mut *tx)
        .await?;
    if existing > 0 {
        return Err(HandoffError::CentralHasProjects);
    }
    sqlx::query("DELETE FROM project_holders")
        .execute(&mut *tx)
        .await?;
    for project in &bundle.projects {
        sqlx::query(
            "INSERT INTO central_projects (project_uid, slug, remote, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(&project.project_uid)
        .bind(&project.slug)
        .bind(&project.remote)
        .bind(&project.created_at)
        .execute(&mut *tx)
        .await?;
    }
    for holder in &bundle.holders {
        sqlx::query(
            "INSERT INTO project_holders (project_uid, machine_id, epoch) VALUES (?, ?, ?)",
        )
        .bind(&holder.project_uid)
        .bind(&holder.machine_id)
        .bind(holder.epoch)
        .execute(&mut *tx)
        .await?;
    }
    let authored = serde_json::to_string(&bundle.rules)
        .map_err(|error| HandoffError::Storage(sqlx::Error::Encode(Box::new(error))))?;
    let upsert = "INSERT INTO schema_meta (key, value) VALUES (?, ?) \
                  ON CONFLICT(key) DO UPDATE SET value = excluded.value";
    sqlx::query(upsert)
        .bind(RULES_KEY)
        .bind(&authored)
        .execute(&mut *tx)
        .await?;
    // What it kept as a node is not the registry of a central: forget the copies and the link, and
    // let the next join pull the context again.
    for table in ["registry_copy", "holder_copy", "context_cursor"] {
        // `table` comes from the fixed literal array above, never from input.
        sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("DELETE FROM schema_meta WHERE key IN (?, ?, ?, ?, ?, ?)")
        .bind(LINK_KEY)
        .bind(SESSION_REFUSED_KEY)
        .bind(RULES_COPY_KEY)
        .bind(VERDICT_KEY)
        .bind(super::registry::SYNCED_AT_KEY)
        .bind(HANDED_OFF_AT_KEY)
        .execute(&mut *tx)
        .await?;
    sqlx::query(upsert)
        .bind(ROLE_KEY)
        .bind(Role::Central.as_str())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(ImportOutcome {
        projects: bundle.projects.len(),
        holders: bundle.holders.len(),
    })
}

/// Steps the old central down after the new one took its registry: revokes every node device (they
/// re-pair with the new central), drops the role to `unset` so it can join as a node, and stamps the
/// time. Nothing is deleted: its native rows go to the new central when it joins. Returns how many
/// node devices were revoked.
pub async fn demote(pool: &SqlitePool, now: DateTime<Utc>) -> Result<u64, HandoffError> {
    if role::get(pool).await? != Role::Central {
        return Err(HandoffError::NotCentral);
    }
    let at = stamp(now);
    let mut tx = pool.begin().await?;
    let revoked = sqlx::query(
        "UPDATE remote_devices SET revoked_at = ? WHERE kind = 'node' AND revoked_at IS NULL",
    )
    .bind(&at)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let upsert = "INSERT INTO schema_meta (key, value) VALUES (?, ?) \
                  ON CONFLICT(key) DO UPDATE SET value = excluded.value";
    sqlx::query(upsert)
        .bind(ROLE_KEY)
        .bind(Role::Unset.as_str())
        .execute(&mut *tx)
        .await?;
    sqlx::query(upsert)
        .bind(HANDED_OFF_AT_KEY)
        .bind(&at)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(revoked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::central::{holder, meta_set, registry};

    const T: &str = "2026-11-26T10:00:00.000Z";
    const REMOTE: &str = "git@x:o/p.git";

    async fn central_pool() -> SqlitePool {
        let pool = crate::testdb::fresh_pool().await;
        role::set(&pool, Role::Central).await.unwrap();
        pool
    }

    /// A central with one project held by `m1`, and authored rules.
    async fn populated() -> (SqlitePool, String) {
        let pool = central_pool().await;
        let uid = registry::assign(&pool, "p", Some(REMOTE), "m1", T)
            .await
            .unwrap();
        rules::store_authored(
            &pool,
            &rules::Authored {
                min_protocol: 1,
                max_protocol: 3,
                workflow_bundle: "wb".into(),
            },
        )
        .await
        .unwrap();
        (pool, uid)
    }

    async fn meta(pool: &SqlitePool, key: &str) -> Option<String> {
        crate::central::meta_get(pool, key).await.unwrap()
    }

    async fn count(pool: &SqlitePool, table: &str) -> i64 {
        // Test helper: `table` is always a literal at the call sites.
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn pair_device(pool: &SqlitePool, kind: &str, hash: &str) {
        sqlx::query(
            "INSERT INTO remote_devices (name, access_level, session_hash, created_at, kind) \
             VALUES (?, 'read-only', ?, ?, ?)",
        )
        .bind(hash)
        .bind(hash)
        .bind(T)
        .bind(kind)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn export_refuses_when_not_central() {
        let pool = crate::testdb::fresh_pool().await;
        assert!(matches!(export(&pool).await, Err(HandoffError::NotCentral)));
    }

    #[tokio::test]
    async fn export_carries_projects_holders_and_rules_without_paths() {
        let (pool, uid) = populated().await;
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root) \
             VALUES ('p', 'off', 'C:/secret/p')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let bundle = export(&pool).await.unwrap();
        assert_eq!(bundle.protocol, PROTOCOL_VERSION);
        assert_eq!(
            bundle.from_machine_id,
            crate::machine_id::get_or_create(&pool).await.unwrap()
        );
        assert_eq!(bundle.projects.len(), 1);
        assert_eq!(bundle.projects[0].project_uid, uid);
        assert_eq!(bundle.projects[0].slug, "p");
        assert_eq!(
            bundle.projects[0].remote.as_deref(),
            Some(registry::normalize_remote(REMOTE).as_str())
        );
        assert_eq!(
            bundle.holders,
            [BundleHolder {
                project_uid: uid,
                machine_id: "m1".into(),
                epoch: 1
            }]
        );
        assert_eq!(bundle.rules.min_protocol, 1);
        assert_eq!(bundle.rules.max_protocol, 3);
        assert_eq!(bundle.rules.workflow_bundle, "wb");
        let text = serde_json::to_string(&bundle).unwrap();
        assert!(!text.contains("project_root"), "{text}");
        assert!(!text.contains("secret"), "{text}");
        assert!(!text.contains("central_project_nodes"), "{text}");
    }

    #[tokio::test]
    async fn import_writes_registry_holders_and_rules_and_takes_the_central_role() {
        let (old, uid) = populated().await;
        let bundle = export(&old).await.unwrap();
        let new = crate::testdb::fresh_pool().await;
        let outcome = import(&new, &bundle).await.unwrap();
        assert_eq!(
            outcome,
            ImportOutcome {
                projects: 1,
                holders: 1
            }
        );
        assert_eq!(role::get(&new).await.unwrap(), Role::Central);
        let view = registry::snapshot(&new).await.unwrap();
        assert_eq!(view.projects.len(), 1);
        assert_eq!(view.projects[0].project_uid, uid);
        assert_eq!(
            holder::central_holder(&new, &uid).await.unwrap(),
            Some(holder::HolderView {
                machine_id: "m1".into(),
                epoch: 1
            })
        );
        let current = rules::current(&new).await.unwrap();
        assert_eq!((current.min_protocol, current.max_protocol), (1, 3));
        assert_eq!(current.workflow_bundle, "wb");
        // The central machine id is the new machine's own, not the exporter's.
        assert_ne!(current.central_machine_id, bundle.from_machine_id);
    }

    #[tokio::test]
    async fn import_refuses_a_bundle_from_a_newer_protocol() {
        let (old, _) = populated().await;
        let mut bundle = export(&old).await.unwrap();
        bundle.protocol = PROTOCOL_VERSION + 1;
        let new = crate::testdb::fresh_pool().await;
        assert!(matches!(
            import(&new, &bundle).await,
            Err(HandoffError::ProtocolTooNew)
        ));
        assert_eq!(role::get(&new).await.unwrap(), Role::Unset);
        assert_eq!(count(&new, "central_projects").await, 0);
    }

    #[tokio::test]
    async fn import_refuses_a_central_that_already_has_projects() {
        let (old, _) = populated().await;
        let bundle = export(&old).await.unwrap();
        let (busy, own_uid) = populated().await;
        assert!(matches!(
            import(&busy, &bundle).await,
            Err(HandoffError::CentralHasProjects)
        ));
        let uids: Vec<String> = sqlx::query_scalar("SELECT project_uid FROM central_projects")
            .fetch_all(&busy)
            .await
            .unwrap();
        assert_eq!(uids, [own_uid]);
    }

    #[tokio::test]
    async fn import_clears_the_node_copies_and_link() {
        let (old, _) = populated().await;
        let bundle = export(&old).await.unwrap();
        let node = crate::testdb::fresh_pool().await;
        role::set(&node, Role::Node).await.unwrap();
        let view = registry::RegistryView {
            projects: vec![registry::RegistryProject {
                project_uid: "u9".into(),
                slug: "old".into(),
                remote: None,
                machines: vec![],
                holder: Some(holder::HolderView {
                    machine_id: "m9".into(),
                    epoch: 2,
                }),
            }],
            synced_at: None,
        };
        registry::store_copy(&node, &view, T).await.unwrap();
        for key in [LINK_KEY, RULES_COPY_KEY, VERDICT_KEY, SESSION_REFUSED_KEY] {
            meta_set(&node, key, "x").await.unwrap();
        }
        sqlx::query("INSERT INTO context_cursor (project_uid, after_seq) VALUES ('u9', 4)")
            .execute(&node)
            .await
            .unwrap();
        import(&node, &bundle).await.unwrap();
        for table in ["registry_copy", "holder_copy", "context_cursor"] {
            assert_eq!(count(&node, table).await, 0, "{table}");
        }
        for key in [
            LINK_KEY,
            RULES_COPY_KEY,
            VERDICT_KEY,
            SESSION_REFUSED_KEY,
            registry::SYNCED_AT_KEY,
        ] {
            assert_eq!(meta(&node, key).await, None, "{key}");
        }
        assert_eq!(role::get(&node).await.unwrap(), Role::Central);
    }

    #[tokio::test]
    async fn import_is_all_or_nothing() {
        let (old, _) = populated().await;
        let mut bundle = export(&old).await.unwrap();
        bundle.holders.push(BundleHolder {
            project_uid: "no-such-uid".into(),
            machine_id: "m2".into(),
            epoch: 1,
        });
        let node = crate::testdb::fresh_pool().await;
        role::set(&node, Role::Node).await.unwrap();
        meta_set(&node, LINK_KEY, "x").await.unwrap();
        assert!(matches!(
            import(&node, &bundle).await,
            Err(HandoffError::Invalid(_))
        ));
        assert_eq!(role::get(&node).await.unwrap(), Role::Node);
        assert_eq!(count(&node, "central_projects").await, 0);
        assert_eq!(count(&node, "project_holders").await, 0);
        assert_eq!(meta(&node, LINK_KEY).await.as_deref(), Some("x"));
        assert_eq!(meta(&node, RULES_KEY).await, None);
    }

    #[tokio::test]
    async fn demote_sets_unset_and_revokes_node_devices_only() {
        let (pool, _) = populated().await;
        pair_device(&pool, "node", "n1").await;
        pair_device(&pool, "browser", "b1").await;
        let now = Utc::now();
        assert_eq!(demote(&pool, now).await.unwrap(), 1);
        assert_eq!(role::get(&pool).await.unwrap(), Role::Unset);
        let revoked: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT kind, revoked_at FROM remote_devices ORDER BY kind")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(revoked[0].0, "browser");
        assert_eq!(revoked[0].1, None);
        assert_eq!(revoked[1].0, "node");
        assert!(revoked[1].1.is_some());
        assert_eq!(meta(&pool, HANDED_OFF_AT_KEY).await, Some(stamp(now)));
    }

    #[tokio::test]
    async fn demote_refuses_when_not_central() {
        let pool = crate::testdb::fresh_pool().await;
        pair_device(&pool, "node", "n1").await;
        assert!(matches!(
            demote(&pool, Utc::now()).await,
            Err(HandoffError::NotCentral)
        ));
        let revoked: Option<String> = sqlx::query_scalar("SELECT revoked_at FROM remote_devices")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(revoked, None);
    }

    #[tokio::test]
    async fn demote_keeps_native_rows_and_registry() {
        let (pool, _) = populated().await;
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root) VALUES ('p', 'off', 'x')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let projects = count(&pool, "central_projects").await;
        let holders = count(&pool, "project_holders").await;
        demote(&pool, Utc::now()).await.unwrap();
        assert_eq!(count(&pool, "central_projects").await, projects);
        assert_eq!(count(&pool, "project_holders").await, holders);
        assert_eq!(count(&pool, "autopilot_state").await, 1);
    }

    #[tokio::test]
    async fn a_demoted_machine_can_join_again() {
        let (pool, _) = populated().await;
        demote(&pool, Utc::now()).await.unwrap();
        // `central_cannot_join` refuses only `Role::Central`.
        assert_eq!(role::get(&pool).await.unwrap(), Role::Unset);
        assert_ne!(role::get(&pool).await.unwrap(), Role::Central);
    }

    #[tokio::test]
    async fn a_node_reannouncing_after_import_gets_the_preserved_uid_and_holder() {
        let a = central_pool().await;
        let uid = registry::assign(&a, "app", Some("https://h/x/app.git"), "node-n", T)
            .await
            .unwrap();
        sqlx::query("UPDATE project_holders SET epoch = 3 WHERE project_uid = ?")
            .bind(&uid)
            .execute(&a)
            .await
            .unwrap();
        let bundle = export(&a).await.unwrap();
        let b = crate::testdb::fresh_pool().await;
        import(&b, &bundle).await.unwrap();
        let again = registry::assign(&b, "app", Some("https://h/x/app.git"), "node-n", T)
            .await
            .unwrap();
        assert_eq!(again, uid);
        assert_eq!(
            holder::central_holder(&b, &uid).await.unwrap(),
            Some(holder::HolderView {
                machine_id: "node-n".into(),
                epoch: 3
            })
        );
        let view = registry::snapshot(&b).await.unwrap();
        assert_eq!(view.projects.len(), 1);
        assert!(
            view.projects[0]
                .machines
                .iter()
                .any(|m| m.machine_id == "node-n")
        );
    }
}
