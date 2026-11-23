//! The project registry. The central names a project by a uid it mints, so two machines holding the
//! same repository are one project; every node keeps a copy of the registry for when the central is
//! unreachable. A node also describes its own projects to the central (`ProjectDescriptor`): a slug
//! and a git remote, never a filesystem path.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};

use super::holder::HolderView;
use super::meta_get;

/// `schema_meta` key holding when a node last stored the central's registry.
pub const SYNCED_AT_KEY: &str = "central.synced_at";

/// A machine as the registry shows it: its id and a human name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineLabel {
    pub machine_id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryProject {
    pub project_uid: String,
    pub slug: String,
    pub remote: Option<String>,
    pub machines: Vec<MachineLabel>,
    /// The machine holding the project now; `None` for a registry from before holders existed.
    #[serde(default)]
    pub holder: Option<HolderView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RegistryView {
    pub projects: Vec<RegistryProject>,
    pub synced_at: Option<String>,
}

/// What a node says about one of its projects. There is no field for a path: a local path never
/// leaves the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectDescriptor {
    pub slug: String,
    pub remote: Option<String>,
}

impl ProjectDescriptor {
    /// Changes exactly when the slug or the remote does.
    fn hash(&self) -> String {
        let text = format!(
            "{}\0{}",
            self.slug,
            self.remote.as_deref().unwrap_or("\u{1}none")
        );
        format!("{:x}", Sha256::digest(text.as_bytes()))
    }
}

/// A remote URL as the registry compares it: without credentials, without a trailing `/` or
/// `.git`, with the host in lower case.
pub fn normalize_remote(remote: &str) -> String {
    let stripped = super::origin::strip_credentials(remote.trim());
    let text = stripped.trim_end_matches('/');
    let text = text
        .strip_suffix(".git")
        .unwrap_or(text)
        .trim_end_matches('/')
        .to_owned();
    if let Some((scheme, rest)) = text.split_once("://") {
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        return format!("{scheme}://{}{}", rest[..end].to_lowercase(), &rest[end..]);
    }
    // scp-style `user@host:path`: lower-case the host only.
    if let Some((front, path)) = text.split_once(':') {
        let (user, host) = match front.rsplit_once('@') {
            Some((user, host)) => (format!("{user}@"), host),
            None => (String::new(), front),
        };
        return format!("{user}{}:{path}", host.to_lowercase());
    }
    text
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// The uid of the project `(slug, normalized remote)` on `machine_id`, minting one the first time.
/// The same slug with another remote is another project; a project with no remote is keyed
/// `(slug, NULL)` per machine, so two machines never merge on a bare slug.
pub async fn assign(
    pool: &SqlitePool,
    slug: &str,
    remote: Option<&str>,
    machine_id: &str,
    now: &str,
) -> sqlx::Result<String> {
    let mut tx = pool.begin().await?;
    let uid = assign_in(&mut *tx, slug, remote, machine_id, now).await?;
    tx.commit().await?;
    Ok(uid)
}

pub(crate) async fn assign_in(
    conn: &mut SqliteConnection,
    slug: &str,
    remote: Option<&str>,
    machine_id: &str,
    now: &str,
) -> sqlx::Result<String> {
    let remote = remote.map(normalize_remote).filter(|r| !r.is_empty());
    let existing: Option<String> = match &remote {
        Some(remote) => {
            sqlx::query_scalar(
                "SELECT project_uid FROM central_projects WHERE slug = ? AND remote = ?",
            )
            .bind(slug)
            .bind(remote)
            .fetch_optional(&mut *conn)
            .await?
        }
        None => {
            sqlx::query_scalar(
                "SELECT p.project_uid FROM central_projects p
                 JOIN central_project_nodes n ON n.project_uid = p.project_uid
                 WHERE p.slug = ? AND p.remote IS NULL AND n.machine_id = ?",
            )
            .bind(slug)
            .bind(machine_id)
            .fetch_optional(&mut *conn)
            .await?
        }
    };
    let uid = match existing {
        Some(uid) => uid,
        None => {
            let uid = crate::auth::generate_uuid_v4();
            sqlx::query(
                "INSERT INTO central_projects (project_uid, slug, remote, created_at) VALUES (?, ?, ?, ?)",
            )
            .bind(&uid)
            .bind(slug)
            .bind(&remote)
            .bind(now)
            .execute(&mut *conn)
            .await?;
            uid
        }
    };
    // The machine's earlier answer for this slug (a remote it has since changed) no longer holds.
    sqlx::query(
        "DELETE FROM central_project_nodes WHERE machine_id = ? AND project_uid <> ?
         AND project_uid IN (SELECT project_uid FROM central_projects WHERE slug = ?)",
    )
    .bind(machine_id)
    .bind(&uid)
    .bind(slug)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO central_project_nodes (project_uid, machine_id, last_seen) VALUES (?, ?, ?)
         ON CONFLICT (project_uid, machine_id) DO UPDATE SET last_seen = excluded.last_seen",
    )
    .bind(&uid)
    .bind(machine_id)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    // The first machine to register a uid holds it at epoch 1; a later one never changes it.
    sqlx::query(
        "INSERT INTO project_holders (project_uid, machine_id, epoch) VALUES (?, ?, 1)
         ON CONFLICT (project_uid) DO NOTHING",
    )
    .bind(&uid)
    .bind(machine_id)
    .execute(&mut *conn)
    .await?;
    Ok(uid)
}

/// The slug and normalized remote the central registered under `project_uid`.
pub(crate) async fn slug_and_remote(
    conn: &mut SqliteConnection,
    project_uid: &str,
) -> sqlx::Result<Option<(String, Option<String>)>> {
    sqlx::query_as("SELECT slug, remote FROM central_projects WHERE project_uid = ?")
        .bind(project_uid)
        .fetch_optional(conn)
        .await
}

/// On a node: the uid in the registry copy of the project with slug `slug` that lists machine `own`.
/// Two nodes may each have a remoteless project of one slug under distinct uids; only the one this
/// machine registered is its own. The lowest uid wins when this machine registered several.
pub(crate) async fn copy_uid_for_slug(
    conn: &mut sqlx::SqliteConnection,
    slug: &str,
    own: &str,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT r.project_uid FROM registry_copy r
         WHERE r.slug = ?
           AND EXISTS (SELECT 1 FROM json_each(r.machines)
                       WHERE json_extract(value, '$.machine_id') = ?)
         ORDER BY r.project_uid LIMIT 1",
    )
    .bind(slug)
    .bind(own)
    .fetch_optional(conn)
    .await
}

/// The uid already registered for `project_id` on this machine, or `None`. Never writes, so a read
/// path can use it. Keyed on slug and own machine only: two own-machine projects of one slug
/// (one with a remote, one without) resolve to the one seen last, since telling them apart needs
/// the project's remote, which only a git call on its root yields (the mint path does that).
pub(crate) async fn known_uid_for_local_project(
    pool: &SqlitePool,
    project_id: &str,
) -> sqlx::Result<Option<String>> {
    let own = crate::machine_id::get_or_create(pool).await?;
    sqlx::query_scalar(
        "SELECT p.project_uid FROM central_projects p
         JOIN central_project_nodes n ON n.project_uid = p.project_uid
         WHERE p.slug = ? AND n.machine_id = ?
         ORDER BY n.last_seen DESC, p.project_uid LIMIT 1",
    )
    .bind(project_id)
    .bind(&own)
    .fetch_optional(pool)
    .await
}

/// The uid of a project of this daemon when it is the central: the one registered for its own
/// machine under that slug (a project with a remote shares the uid every node holding the same
/// remote has), else minted now from the project's own remote (none: a `(slug, NULL)` project of
/// this machine only). `None` only for an empty `project_id`.
pub async fn uid_for_local_project(
    pool: &SqlitePool,
    project_id: &str,
) -> sqlx::Result<Option<String>> {
    if project_id.is_empty() {
        return Ok(None);
    }
    let own = crate::machine_id::get_or_create(pool).await?;
    let known = known_uid_for_local_project(pool, project_id).await?;
    if known.is_some() {
        return Ok(known);
    }
    let root: Option<Option<String>> =
        sqlx::query_scalar("SELECT project_root FROM autopilot_state WHERE project_id = ?")
            .bind(project_id)
            .fetch_optional(pool)
            .await?;
    let remote = match root.flatten() {
        Some(root) => super::origin::roster_origin(&root).await,
        None => None,
    };
    assign(pool, project_id, remote.as_deref(), &own, &now())
        .await
        .map(Some)
}

/// This machine's name when it is the central: the configured name, else the host name.
pub(crate) fn host_name() -> String {
    crate::config::MachineConfig::default().name()
}

/// The central's registry, from its tables. `synced_at` is left empty: the caller stamps it.
pub async fn snapshot(pool: &SqlitePool) -> sqlx::Result<RegistryView> {
    let own = crate::machine_id::get_or_create(pool).await?;
    let projects: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT project_uid, slug, remote FROM central_projects ORDER BY slug, project_uid",
    )
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(projects.len());
    for (project_uid, slug, remote) in projects {
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT n.machine_id,
                    (SELECT d.name FROM remote_devices d
                     WHERE d.machine_id = n.machine_id AND d.revoked_at IS NULL
                     ORDER BY d.id LIMIT 1)
             FROM central_project_nodes n WHERE n.project_uid = ? ORDER BY n.machine_id",
        )
        .bind(&project_uid)
        .fetch_all(pool)
        .await?;
        let machines = rows
            .into_iter()
            .map(|(machine_id, name)| MachineLabel {
                name: if machine_id == own {
                    host_name()
                } else {
                    name.unwrap_or_else(|| machine_id.clone())
                },
                machine_id,
            })
            .collect();
        let holder = super::holder::central_holder(pool, &project_uid).await?;
        out.push(RegistryProject {
            project_uid,
            slug,
            remote,
            machines,
            holder,
        });
    }
    Ok(RegistryView {
        projects: out,
        synced_at: None,
    })
}

/// The central's own view with `synced_at = now`: what `GET /central/projects` answers on the central.
pub async fn snapshot_now(pool: &SqlitePool) -> sqlx::Result<RegistryView> {
    let mut view = snapshot(pool).await?;
    view.synced_at = Some(now());
    Ok(view)
}

/// A node keeps what the central told it, replacing the previous copy, and the time it did.
pub async fn store_copy(pool: &SqlitePool, view: &RegistryView, now: &str) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM registry_copy")
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM holder_copy")
        .execute(&mut *tx)
        .await?;
    for project in &view.projects {
        let machines = serde_json::to_string(&project.machines)
            .map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
        sqlx::query(
            "INSERT INTO registry_copy (project_uid, slug, remote, machines) VALUES (?, ?, ?, ?)",
        )
        .bind(&project.project_uid)
        .bind(&project.slug)
        .bind(&project.remote)
        .bind(machines)
        .execute(&mut *tx)
        .await?;
    }
    super::holder::store_copies(&mut *tx, &view.projects, now).await?;
    sqlx::query(
        "INSERT INTO schema_meta (key, value) VALUES (?, ?)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
    )
    .bind(SYNCED_AT_KEY)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// The node's copy, never the network: empty with no time before the first sync.
pub async fn read_copy(pool: &SqlitePool) -> sqlx::Result<RegistryView> {
    let rows: Vec<(String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT project_uid, slug, remote, machines FROM registry_copy ORDER BY slug, project_uid",
    )
    .fetch_all(pool)
    .await?;
    let mut projects = Vec::with_capacity(rows.len());
    for (project_uid, slug, remote, machines) in rows {
        let holder = super::holder::copy_holder(pool, &project_uid).await?;
        projects.push(RegistryProject {
            project_uid,
            slug,
            remote,
            machines: serde_json::from_str(&machines).unwrap_or_default(),
            holder,
        });
    }
    Ok(RegistryView {
        projects,
        synced_at: meta_get(pool, SYNCED_AT_KEY).await?,
    })
}

/// This machine's projects as descriptors: the slug is the `project_id`, the remote is the git
/// `origin` of the project's folder (credentials stripped). The folder itself is not carried.
pub async fn local_descriptors(pool: &SqlitePool) -> sqlx::Result<Vec<ProjectDescriptor>> {
    let rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT project_id, project_root FROM autopilot_state ORDER BY project_id")
            .fetch_all(pool)
            .await?;
    let mut out = Vec::with_capacity(rows.len());
    for (slug, root) in rows {
        let remote = match root {
            Some(root) => super::origin::roster_origin(&root).await,
            None => None,
        };
        out.push(ProjectDescriptor { slug, remote });
    }
    Ok(out)
}

/// Registers this daemon's own projects under its own machine id (the central also runs projects).
pub async fn register_local(pool: &SqlitePool) -> sqlx::Result<()> {
    let own = crate::machine_id::get_or_create(pool).await?;
    let stamp = now();
    for d in local_descriptors(pool).await? {
        assign(pool, &d.slug, d.remote.as_deref(), &own, &stamp).await?;
    }
    Ok(())
}

/// Queues outbox kind `project` for each descriptor whose hash changed since it was last queued
/// (the first time counts), bumping `seq` as the triggers do. An unchanged roster queues nothing.
/// A project that left the roster loses its descriptor. Returns how many rows it queued.
pub async fn enqueue_projects(
    pool: &SqlitePool,
    descriptors: &[ProjectDescriptor],
) -> sqlx::Result<u64> {
    let mut tx = pool.begin().await?;
    let mut queued = 0;
    for d in descriptors {
        let hash = d.hash();
        let known: Option<String> =
            sqlx::query_scalar("SELECT hash FROM project_descriptors WHERE project_id = ?")
                .bind(&d.slug)
                .fetch_optional(&mut *tx)
                .await?;
        if known.as_deref() == Some(hash.as_str()) {
            continue;
        }
        sqlx::query(
            "INSERT INTO project_descriptors (project_id, slug, remote, hash) VALUES (?, ?, ?, ?)
             ON CONFLICT (project_id) DO UPDATE SET
                 slug = excluded.slug, remote = excluded.remote, hash = excluded.hash",
        )
        .bind(&d.slug)
        .bind(&d.slug)
        .bind(&d.remote)
        .bind(&hash)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO outbox (kind, source_id, seq, enqueued_at)
             VALUES ('project', ?, CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER),
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
             ON CONFLICT (kind, source_id) DO UPDATE SET
                 seq = MAX(seq + 1, excluded.seq), attempts = 0",
        )
        .bind(&d.slug)
        .execute(&mut *tx)
        .await?;
        queued += 1;
    }
    let keep: Vec<&str> = descriptors.iter().map(|d| d.slug.as_str()).collect();
    let stored: Vec<String> = sqlx::query_scalar("SELECT project_id FROM project_descriptors")
        .fetch_all(&mut *tx)
        .await?;
    for gone in stored.iter().filter(|id| !keep.contains(&id.as_str())) {
        sqlx::query("DELETE FROM project_descriptors WHERE project_id = ?")
            .bind(gone)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(queued)
}

/// Forgets which descriptors were already queued, so the next `enqueue_projects` queues them all
/// again. Called when the node joins a central: a new or restored one has none of them.
pub async fn reset_descriptors(pool: &SqlitePool) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM project_descriptors")
        .execute(pool)
        .await?;
    Ok(())
}

/// The wire payload of outbox kind `project`: `{slug, remote}`, `None` once the project left the
/// roster.
pub(crate) async fn descriptor_payload(
    pool: &SqlitePool,
    slug: &str,
) -> sqlx::Result<Option<serde_json::Value>> {
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT slug, remote FROM project_descriptors WHERE project_id = ?")
            .bind(slug)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(slug, remote)| serde_json::json!({ "slug": slug, "remote": remote })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::central::outbox;

    const T: &str = "2026-11-21T10:00:00.000Z";

    #[tokio::test]
    async fn the_same_slug_and_remote_from_two_nodes_is_one_project() {
        let pool = crate::testdb::fresh_pool().await;
        let a = assign(&pool, "app", Some("https://h/x/app.git"), "m1", T)
            .await
            .unwrap();
        let b = assign(&pool, "app", Some("https://h/x/app.git"), "m2", T)
            .await
            .unwrap();
        assert_eq!(a, b);
        let nodes: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM central_project_nodes WHERE project_uid = ?")
                .bind(&a)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(nodes, 2);
        let view = snapshot(&pool).await.unwrap();
        assert_eq!(view.projects.len(), 1);
        assert_eq!(view.projects[0].machines.len(), 2);
    }

    #[tokio::test]
    async fn the_same_slug_with_different_remotes_are_two_projects() {
        let pool = crate::testdb::fresh_pool().await;
        let a = assign(&pool, "app", Some("https://h/x/app"), "m1", T)
            .await
            .unwrap();
        let b = assign(&pool, "app", Some("https://h/y/app"), "m2", T)
            .await
            .unwrap();
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn a_credentialed_remote_and_a_plain_one_are_the_same_project() {
        let pool = crate::testdb::fresh_pool().await;
        let a = assign(
            &pool,
            "app",
            Some("https://user:tok@GitHub.com/x/app.git/"),
            "m1",
            T,
        )
        .await
        .unwrap();
        let b = assign(&pool, "app", Some("https://github.com/x/app"), "m2", T)
            .await
            .unwrap();
        assert_eq!(a, b);
        assert_eq!(
            normalize_remote("git@Host.com:x/app.git"),
            "git@host.com:x/app"
        );
    }

    #[tokio::test]
    async fn a_project_without_a_remote_stays_with_its_node() {
        let pool = crate::testdb::fresh_pool().await;
        let a = assign(&pool, "app", None, "m1", T).await.unwrap();
        let again = assign(&pool, "app", None, "m1", T).await.unwrap();
        let b = assign(&pool, "app", None, "m2", T).await.unwrap();
        assert_eq!(a, again);
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn the_descriptor_never_carries_a_project_root() {
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root) \
             VALUES ('app', 'off', 'C:/secret/app')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let descriptors = local_descriptors(&pool).await.unwrap();
        assert_eq!(descriptors.len(), 1);
        assert_eq!(descriptors[0].slug, "app");
        enqueue_projects(&pool, &descriptors).await.unwrap();
        let batch = outbox::next_batch(&pool, 10).await.unwrap();
        let project = batch.iter().find(|p| p.kind == "project").unwrap();
        let json = crate::central::payload::build(&pool, project)
            .await
            .unwrap()
            .unwrap();
        let text = json.to_string();
        assert!(
            !text.contains("secret") && !text.contains("project_root"),
            "{text}"
        );
        let mut keys: Vec<&String> = json.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, ["remote", "slug"]);
    }

    #[tokio::test]
    async fn an_unchanged_roster_enqueues_nothing_and_a_changed_remote_bumps_seq() {
        let pool = crate::testdb::fresh_pool().await;
        let mut d = vec![ProjectDescriptor {
            slug: "app".into(),
            remote: Some("https://h/a".into()),
        }];
        assert_eq!(enqueue_projects(&pool, &d).await.unwrap(), 1);
        assert_eq!(enqueue_projects(&pool, &d).await.unwrap(), 0);
        let seq = |pool: SqlitePool| async move {
            sqlx::query_scalar::<_, i64>("SELECT seq FROM outbox WHERE kind = 'project'")
                .fetch_one(&pool)
                .await
                .unwrap()
        };
        let first = seq(pool.clone()).await;
        d[0].remote = Some("https://h/b".into());
        assert_eq!(enqueue_projects(&pool, &d).await.unwrap(), 1);
        assert!(seq(pool.clone()).await > first);
    }

    #[tokio::test]
    async fn a_join_reset_makes_the_next_tick_announce_every_project_again() {
        let pool = crate::testdb::fresh_pool().await;
        let d = vec![ProjectDescriptor {
            slug: "app".into(),
            remote: Some("https://h/a".into()),
        }];
        assert_eq!(enqueue_projects(&pool, &d).await.unwrap(), 1);
        assert_eq!(enqueue_projects(&pool, &d).await.unwrap(), 0);
        reset_descriptors(&pool).await.unwrap();
        assert_eq!(enqueue_projects(&pool, &d).await.unwrap(), 1);
    }

    fn view(slug: &str) -> RegistryView {
        RegistryView {
            projects: vec![RegistryProject {
                project_uid: "u1".into(),
                slug: slug.into(),
                remote: None,
                machines: vec![MachineLabel {
                    machine_id: "m1".into(),
                    name: "tower".into(),
                }],
                holder: Some(HolderView {
                    machine_id: "m1".into(),
                    epoch: 1,
                }),
            }],
            synced_at: None,
        }
    }

    #[tokio::test]
    async fn the_node_lists_projects_from_its_copy_with_the_last_sync_time_while_offline() {
        let pool = crate::testdb::fresh_pool().await;
        store_copy(&pool, &view("app"), T).await.unwrap();
        // Nothing here touches a network: the copy is all `read_copy` has.
        let read = read_copy(&pool).await.unwrap();
        assert_eq!(read.synced_at.as_deref(), Some(T));
        assert_eq!(read.projects, view("app").projects);
        let again = read_copy(&pool).await.unwrap();
        assert_eq!(again.synced_at.as_deref(), Some(T));
    }

    #[tokio::test]
    async fn a_node_that_never_synced_lists_nothing_and_no_time() {
        let pool = crate::testdb::fresh_pool().await;
        let read = read_copy(&pool).await.unwrap();
        assert!(read.projects.is_empty());
        assert_eq!(read.synced_at, None);
    }

    #[tokio::test]
    async fn uid_for_local_project_resolves_by_remote_or_creates_one_for_the_central_machine() {
        let pool = crate::testdb::fresh_pool().await;
        let own = crate::machine_id::get_or_create(&pool).await.unwrap();
        assert_eq!(uid_for_local_project(&pool, "").await.unwrap(), None);

        // A project with a remote: the uid a node holding the same remote already has.
        let node = assign(&pool, "app", Some("https://h/x/app.git"), "node-a", T)
            .await
            .unwrap();
        let central = assign(&pool, "app", Some("https://h/x/app.git"), &own, T)
            .await
            .unwrap();
        assert_eq!(node, central);
        assert_eq!(
            uid_for_local_project(&pool, "app").await.unwrap(),
            Some(central)
        );

        // A remote-less one: minted for the central's own machine once, apart from a node's.
        let theirs = assign(&pool, "notes", None, "node-a", T).await.unwrap();
        let mine = uid_for_local_project(&pool, "notes")
            .await
            .unwrap()
            .unwrap();
        assert_ne!(mine, theirs);
        assert_eq!(
            uid_for_local_project(&pool, "notes").await.unwrap(),
            Some(mine)
        );
    }
}
