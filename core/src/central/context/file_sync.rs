//! Replication of the state-dir file versions (migration 0334): the one fork rule
//! (`classify_version`), the central's writer (`append_on_central`, `ingest_version`) and the
//! materializer that turns the replicated heads back into files. Re-exported from `files`.

use std::path::Path;
use std::time::UNIX_EPOCH;

use sha2::{Digest, Sha256};
use sqlx::{Sqlite, SqliteConnection, SqlitePool, Transaction};

use super::files::write_state;
use super::files::{CONTEXT_FILE_KIND, MAX_FILE_BYTES, ScanError, now_rfc3339, sha256_hex};
use super::log;
use super::paths::{safe_join, safe_rel_path};
use crate::central::role::{self, Role};
use crate::central::{payload, registry};
use crate::governance::redact::redact_secrets;

/// One version of a state-dir file. `project_id` is the local project on a node and the payload's
/// slug on the central; `sha256` is of `content`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileVersion {
    pub version_id: String,
    pub project_id: String,
    pub rel_path: String,
    pub sha256: String,
    pub content: String,
    pub origin_machine_id: String,
    pub parent_version_id: Option<String>,
    pub created_at: String,
}

/// The current head of a path: the non-fork version with the highest `central_seq`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub version_id: String,
    pub sha256: String,
}

/// How an incoming version relates to the head of its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionClass {
    First,
    FastForward,
    Fork,
    Duplicate,
}

/// The one fork rule, used by ingest and by the central's own scan: no head is `First`; the head's
/// sha is a `Duplicate` (not a fork, a no-op); a parent equal to the head is a `FastForward`;
/// anything else is a `Fork`.
pub fn classify_version(head: Option<&Head>, v: &FileVersion) -> VersionClass {
    let Some(head) = head else {
        return VersionClass::First;
    };
    if v.sha256 == head.sha256 {
        VersionClass::Duplicate
    } else if v.parent_version_id.as_deref() == Some(head.version_id.as_str()) {
        VersionClass::FastForward
    } else {
        VersionClass::Fork
    }
}

/// What `append_on_central` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendOutcome {
    Appended { central_seq: i64, fork: bool },
    Duplicate,
}

/// The head of `rel` for the project `project_uid` on the central.
pub(super) async fn head_in(
    conn: &mut SqliteConnection,
    project_uid: &str,
    rel: &str,
) -> sqlx::Result<Option<Head>> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT version_id, sha256 FROM context_files \
         WHERE project_uid = ? AND rel_path = ? AND fork = 0 AND central_seq IS NOT NULL \
         ORDER BY central_seq DESC LIMIT 1",
    )
    .bind(project_uid)
    .bind(rel)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|(version_id, sha256)| Head { version_id, sha256 }))
}

/// A local-pending version (`central_seq` NULL, no uid), as a node's scan writes it.
pub(super) async fn insert_pending(
    conn: &mut SqliteConnection,
    v: &FileVersion,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO context_files \
         (version_id, project_id, rel_path, sha256, content, origin_machine_id, \
          parent_version_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&v.version_id)
    .bind(&v.project_id)
    .bind(&v.rel_path)
    .bind(&v.sha256)
    .bind(&v.content)
    .bind(&v.origin_machine_id)
    .bind(&v.parent_version_id)
    .bind(&v.created_at)
    .execute(conn)
    .await?;
    Ok(())
}

/// Columns of a `context_files` row: version_id, project_id, rel_path, sha256, content,
/// origin_machine_id, parent_version_id, created_at.
type VersionRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    String,
);

/// One stored version by id (the outbox payload builder reads it).
pub async fn get_version(pool: &SqlitePool, version_id: &str) -> sqlx::Result<Option<FileVersion>> {
    let row: Option<VersionRow> = sqlx::query_as(
        "SELECT version_id, project_id, rel_path, sha256, content, origin_machine_id, \
             parent_version_id, created_at FROM context_files WHERE version_id = ?",
    )
    .bind(version_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(
            version_id,
            project_id,
            rel_path,
            sha256,
            content,
            origin_machine_id,
            parent,
            created,
        )| {
            FileVersion {
                version_id,
                project_id,
                rel_path,
                sha256,
                content,
                origin_machine_id,
                parent_version_id: parent,
                created_at: created,
            }
        },
    ))
}

/// The central's write of a version: classify it against the head, then write the `context_log` row
/// (`fork` from the class) and the `context_files` row (with `project_uid`, the log's `central_seq`
/// and `fork`) in the caller's transaction. A `Duplicate` (same sha as the head, or a replayed
/// `version_id`) writes neither. The central has no outbox.
pub async fn append_on_central(
    tx: &mut Transaction<'_, Sqlite>,
    project_uid: &str,
    v: &FileVersion,
) -> sqlx::Result<AppendOutcome> {
    append_in(tx, project_uid, v).await
}

async fn append_in(
    conn: &mut SqliteConnection,
    project_uid: &str,
    v: &FileVersion,
) -> sqlx::Result<AppendOutcome> {
    let known: Option<i64> = sqlx::query_scalar("SELECT 1 FROM context_files WHERE version_id = ?")
        .bind(&v.version_id)
        .fetch_optional(&mut *conn)
        .await?;
    if known.is_some() {
        return Ok(AppendOutcome::Duplicate);
    }
    let head = head_in(conn, project_uid, &v.rel_path).await?;
    let class = classify_version(head.as_ref(), v);
    if class == VersionClass::Duplicate {
        return Ok(AppendOutcome::Duplicate);
    }
    let fork = class == VersionClass::Fork;
    let (slug, remote) = registry::slug_and_remote(conn, project_uid)
        .await?
        .unwrap_or_else(|| (v.project_id.clone(), None));
    let wire = payload::file_json(v, &slug, remote.as_deref()).to_string();
    log::log_insert(
        conn,
        project_uid,
        CONTEXT_FILE_KIND,
        &v.version_id,
        &v.origin_machine_id,
        &wire,
        i64::from(fork),
    )
    .await?;
    let central_seq: i64 =
        sqlx::query_scalar("SELECT central_seq FROM context_log WHERE item_id = ?")
            .bind(&v.version_id)
            .fetch_one(&mut *conn)
            .await?;
    sqlx::query(
        "INSERT INTO context_files \
         (version_id, project_id, project_uid, rel_path, sha256, content, origin_machine_id, \
          parent_version_id, central_seq, fork, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&v.version_id)
    .bind(&v.project_id)
    .bind(project_uid)
    .bind(&v.rel_path)
    .bind(&v.sha256)
    .bind(&v.content)
    .bind(&v.origin_machine_id)
    .bind(&v.parent_version_id)
    .bind(central_seq)
    .bind(i64::from(fork))
    .bind(&v.created_at)
    .execute(&mut *conn)
    .await?;
    Ok(AppendOutcome::Appended { central_seq, fork })
}

/// The central's ingest of a pushed version: a refused path or an oversize file is dropped (logged),
/// a secret is quarantined, anything else goes through `append_in`. The sha is recomputed from the
/// content, never taken from the payload. Every outcome is final, so the caller acknowledges.
pub async fn ingest_version(
    conn: &mut SqliteConnection,
    project_uid: &str,
    mut v: FileVersion,
) -> sqlx::Result<()> {
    match safe_rel_path(&v.rel_path) {
        Ok(rel) => v.rel_path = rel,
        Err(refusal) => {
            tracing::warn!(?refusal, version = %v.version_id, "a pushed file version was refused");
            return Ok(());
        }
    }
    if v.content.len() > MAX_FILE_BYTES {
        tracing::warn!(version = %v.version_id, "a pushed file version is oversize and was dropped");
        return Ok(());
    }
    v.sha256 = sha256_hex(&v.content);
    if redact_secrets(&v.content) != v.content {
        sqlx::query(
            "INSERT OR IGNORE INTO context_quarantine \
             (item_id, project_id, kind, source, reason, created_at) \
             VALUES (?, ?, 'context_file', ?, ?, ?)",
        )
        .bind(format!("file:{}:{}:{}", v.project_id, v.rel_path, v.sha256))
        .bind(&v.project_id)
        .bind(&v.origin_machine_id)
        .bind(format!("secret detected in {}", v.rel_path))
        .bind(now_rfc3339())
        .execute(&mut *conn)
        .await?;
        return Ok(());
    }
    append_in(conn, project_uid, &v).await?;
    Ok(())
}

/// What one `materialize` did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MaterializeReport {
    /// Heads written to their own path.
    pub written: u32,
    /// Incoming copies written beside a file as `<name>.from-<8 hex of the origin machine>`.
    pub conflicts: u32,
}

struct Stored {
    sha256: String,
    content: String,
    origin_machine_id: String,
    fork: bool,
}

fn bytes_sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn origin_tag(machine: &str) -> String {
    machine
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Writes `content` to `rel` under `state_dir` through `safe_join` (checked again once the parent
/// directories exist). Returns `(mtime_ns, size)` of what was written, `None` when refused.
async fn write_safe(
    state_dir: &Path,
    rel: &str,
    content: &str,
) -> Result<Option<(i64, i64)>, ScanError> {
    let Ok(path) = safe_join(state_dir, rel) else {
        tracing::warn!(rel, "materialize refused a path");
        return Ok(None);
    };
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let Ok(path) = safe_join(state_dir, rel) else {
        tracing::warn!(rel, "materialize refused a path");
        return Ok(None);
    };
    tokio::fs::write(&path, content).await?;
    Ok(Some(stat(&path).await?))
}

async fn stat(path: &Path) -> std::io::Result<(i64, i64)> {
    let meta = tokio::fs::metadata(path).await?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
    Ok((mtime, i64::try_from(meta.len()).unwrap_or(i64::MAX)))
}

/// Writes the incoming copy `rel.from-<tag>` once per content (its state row remembers the sha, so a
/// copy the user deleted is not recreated until a newer one arrives).
async fn write_copy(
    pool: &SqlitePool,
    project_id: &str,
    state_dir: &Path,
    rel: &str,
    v: &Stored,
    report: &mut MaterializeReport,
) -> Result<(), ScanError> {
    let copy = format!("{rel}.from-{}", origin_tag(&v.origin_machine_id));
    let seen: Option<String> = sqlx::query_scalar(
        "SELECT last_sha256 FROM context_file_state WHERE project_id = ? AND rel_path = ?",
    )
    .bind(project_id)
    .bind(&copy)
    .fetch_optional(pool)
    .await?;
    if seen.as_deref() == Some(v.sha256.as_str()) {
        return Ok(());
    }
    if let Some((mtime, size)) = write_safe(state_dir, &copy, &v.content).await? {
        let mut conn = pool.acquire().await?;
        write_state(&mut conn, project_id, &copy, &v.sha256, mtime, size).await?;
        report.conflicts += 1;
    }
    Ok(())
}

/// Turns the replicated versions of `project_id` into files under `state_dir`. Per path the head is
/// the non-fork version with the highest `central_seq`; a path with a local-pending version is left
/// alone (it is never overwritten). The head is written when the disk is absent or holds the
/// versioned content last recorded for it; an incoming sha equal to the disk is a no-op that only
/// refreshes the state; otherwise (unversioned edits, including a quarantined file) the head is
/// written as a `.from-` copy. Each fork is written as a `.from-` copy, the newest per origin.
/// Every write goes through `safe_join`, and refreshes `context_file_state` so the next scan does not
/// re-version it. Not refused on a read-only machine: it only mirrors what the central holds.
pub async fn materialize(
    pool: &SqlitePool,
    project_id: &str,
    state_dir: &Path,
) -> Result<MaterializeReport, ScanError> {
    let mut report = MaterializeReport::default();
    let uid = if role::get(pool).await? == Role::Central {
        registry::known_uid_for_local_project(pool, project_id).await?
    } else {
        None
    };
    let rows: Vec<(String, String, String, String, i64)> = sqlx::query_as(
        "SELECT rel_path, sha256, content, origin_machine_id, fork FROM context_files \
         WHERE central_seq IS NOT NULL \
           AND ((? IS NULL AND project_id = ?) OR (? IS NOT NULL AND project_uid = ?)) \
         ORDER BY rel_path, central_seq",
    )
    .bind(&uid)
    .bind(project_id)
    .bind(&uid)
    .bind(&uid)
    .fetch_all(pool)
    .await?;
    let mut by_path: Vec<(String, Vec<Stored>)> = Vec::new();
    for (rel, sha256, content, origin_machine_id, fork) in rows {
        if by_path.last().is_none_or(|(last, _)| *last != rel) {
            by_path.push((rel, Vec::new()));
        }
        if let Some((_, list)) = by_path.last_mut() {
            list.push(Stored {
                sha256,
                content,
                origin_machine_id,
                fork: fork != 0,
            });
        }
    }
    for (rel, list) in by_path {
        let pending: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM context_files WHERE project_id = ? AND rel_path = ? \
             AND central_seq IS NULL AND fork = 0 LIMIT 1",
        )
        .bind(project_id)
        .bind(&rel)
        .fetch_optional(pool)
        .await?;
        if pending.is_some() {
            continue;
        }
        if let Some(head) = list.iter().rev().find(|s| !s.fork) {
            apply_head(
                pool,
                project_id,
                uid.as_deref(),
                state_dir,
                &rel,
                head,
                &mut report,
            )
            .await?;
        }
        let mut newest: Vec<&Stored> = Vec::new();
        for fork in list.iter().filter(|s| s.fork) {
            let tag = origin_tag(&fork.origin_machine_id);
            newest.retain(|s| origin_tag(&s.origin_machine_id) != tag);
            newest.push(fork);
        }
        for fork in newest {
            write_copy(pool, project_id, state_dir, &rel, fork, &mut report).await?;
        }
    }
    Ok(report)
}

async fn apply_head(
    pool: &SqlitePool,
    project_id: &str,
    uid: Option<&str>,
    state_dir: &Path,
    rel: &str,
    head: &Stored,
    report: &mut MaterializeReport,
) -> Result<(), ScanError> {
    let Ok(path) = safe_join(state_dir, rel) else {
        tracing::warn!(rel, "materialize refused a path");
        return Ok(());
    };
    let disk = match tokio::fs::read(&path).await {
        Ok(bytes) => Some(bytes_sha(&bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            tracing::warn!(rel, error = %e, "materialize could not read a file");
            return Ok(());
        }
    };
    let Some(disk) = disk else {
        return write_head(pool, project_id, state_dir, rel, head, report).await;
    };
    if disk == head.sha256 {
        let (mtime, size) = stat(&path).await?;
        let mut conn = pool.acquire().await?;
        write_state(&mut conn, project_id, rel, &disk, mtime, size).await?;
        return Ok(());
    }
    let last: Option<String> = sqlx::query_scalar(
        "SELECT last_sha256 FROM context_file_state WHERE project_id = ? AND rel_path = ?",
    )
    .bind(project_id)
    .bind(rel)
    .fetch_optional(pool)
    .await?;
    // Unedited means: the disk is what this machine last versioned or materialized, and a version
    // with that content exists. A quarantined file records its sha but has no version, so it is a
    // local edit and is never overwritten.
    let versioned: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM context_files WHERE rel_path = ? AND sha256 = ? \
         AND ((? IS NULL AND project_id = ?) OR (? IS NOT NULL AND project_uid = ?)) LIMIT 1",
    )
    .bind(rel)
    .bind(&disk)
    .bind(uid)
    .bind(project_id)
    .bind(uid)
    .bind(uid)
    .fetch_optional(pool)
    .await?;
    if last.as_deref() == Some(disk.as_str()) && versioned.is_some() {
        write_head(pool, project_id, state_dir, rel, head, report).await
    } else {
        write_copy(pool, project_id, state_dir, rel, head, report).await
    }
}

async fn write_head(
    pool: &SqlitePool,
    project_id: &str,
    state_dir: &Path,
    rel: &str,
    head: &Stored,
    report: &mut MaterializeReport,
) -> Result<(), ScanError> {
    if let Some((mtime, size)) = write_safe(state_dir, rel, &head.content).await? {
        let mut conn = pool.acquire().await?;
        write_state(&mut conn, project_id, rel, &head.sha256, mtime, size).await?;
        report.written += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::central::context::paths::tests::link_dir;
    use crate::central::ingest::{self, Item};
    use crate::central::rules::Rules;
    use serde_json::json;
    use std::path::PathBuf;

    const T: &str = "2026-11-22T10:00:00.000Z";
    const REMOTE: &str = "https://h/x/app.git";

    fn version(id: &str, rel: &str, content: &str, parent: Option<&str>) -> FileVersion {
        FileVersion {
            version_id: id.into(),
            project_id: "app".into(),
            rel_path: rel.into(),
            sha256: sha256_hex(content),
            content: content.into(),
            origin_machine_id: "1a2b3c4d-node".into(),
            parent_version_id: parent.map(str::to_owned),
            created_at: T.into(),
        }
    }

    fn head(id: &str, content: &str) -> Head {
        Head {
            version_id: id.into(),
            sha256: sha256_hex(content),
        }
    }

    /// A replicated version on a node: `central_seq` set, `fork` as given.
    async fn replicated(pool: &SqlitePool, v: &FileVersion, seq: i64, fork: bool) {
        sqlx::query(
            "INSERT INTO context_files (version_id, project_id, rel_path, sha256, content, \
             origin_machine_id, parent_version_id, central_seq, fork, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&v.version_id)
        .bind(&v.project_id)
        .bind(&v.rel_path)
        .bind(&v.sha256)
        .bind(&v.content)
        .bind(&v.origin_machine_id)
        .bind(&v.parent_version_id)
        .bind(seq)
        .bind(i64::from(fork))
        .bind(&v.created_at)
        .execute(pool)
        .await
        .unwrap();
    }

    fn read(dir: &Path, rel: &str) -> String {
        std::fs::read_to_string(dir.join(rel)).unwrap()
    }

    fn put(dir: &Path, rel: &str, body: &str) -> PathBuf {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        path
    }

    async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    async fn central_with_uid() -> (SqlitePool, String) {
        let pool = crate::testdb::fresh_pool().await;
        role::set(&pool, Role::Central).await.unwrap();
        let uid = registry::assign(&pool, "app", Some(REMOTE), "node-a", T)
            .await
            .unwrap();
        (pool, uid)
    }

    #[test]
    fn classify_version_covers_first_fast_forward_fork_and_duplicate() {
        let h = head("v1", "one");
        assert_eq!(
            classify_version(None, &version("v2", "plans/a.md", "two", None)),
            VersionClass::First
        );
        assert_eq!(
            classify_version(Some(&h), &version("v2", "plans/a.md", "two", Some("v1"))),
            VersionClass::FastForward
        );
        assert_eq!(
            classify_version(Some(&h), &version("v2", "plans/a.md", "two", Some("v0"))),
            VersionClass::Fork
        );
        assert_eq!(
            classify_version(Some(&h), &version("v2", "plans/a.md", "one", Some("v0"))),
            VersionClass::Duplicate
        );
    }

    #[tokio::test]
    async fn a_version_whose_parent_is_not_the_head_is_a_fork_and_the_older_ones_stay_stored() {
        let (pool, uid) = central_with_uid().await;
        let mut tx = pool.begin().await.unwrap();
        let first = append_on_central(&mut tx, &uid, &version("v1", "plans/a.md", "base", None))
            .await
            .unwrap();
        let a = append_on_central(
            &mut tx,
            &uid,
            &version("v2", "plans/a.md", "from a", Some("v1")),
        )
        .await
        .unwrap();
        let b = append_on_central(
            &mut tx,
            &uid,
            &version("v3", "plans/a.md", "from b", Some("v1")),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert!(matches!(first, AppendOutcome::Appended { fork: false, .. }));
        assert!(matches!(a, AppendOutcome::Appended { fork: false, .. }));
        assert!(matches!(b, AppendOutcome::Appended { fork: true, .. }));
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM context_files").await, 3);
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM context_log WHERE fork = 1").await,
            1
        );
        let mut conn = pool.acquire().await.unwrap();
        assert_eq!(
            head_in(&mut conn, &uid, "plans/a.md")
                .await
                .unwrap()
                .unwrap()
                .version_id,
            "v2"
        );
    }

    #[tokio::test]
    async fn identical_first_versions_from_two_nodes_are_not_a_fork_and_a_replay_is_a_no_op() {
        let (pool, uid) = central_with_uid().await;
        let mut tx = pool.begin().await.unwrap();
        append_on_central(&mut tx, &uid, &version("v1", "plans/a.md", "same", None))
            .await
            .unwrap();
        let second = append_on_central(&mut tx, &uid, &version("v2", "plans/a.md", "same", None))
            .await
            .unwrap();
        let replay = append_on_central(&mut tx, &uid, &version("v1", "plans/a.md", "same", None))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(second, AppendOutcome::Duplicate);
        assert_eq!(replay, AppendOutcome::Duplicate);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM context_files").await, 1);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM context_log").await, 1);
    }

    #[tokio::test]
    async fn the_central_scan_writes_a_log_row_with_a_central_seq() {
        let pool = crate::testdb::fresh_pool().await;
        role::set(&pool, Role::Central).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "plans/a.md", "one");
        super::super::files::scan(&pool, "app", dir.path())
            .await
            .unwrap();
        let (seq, uid): (Option<i64>, Option<String>) =
            sqlx::query_as("SELECT central_seq, project_uid FROM context_files")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(seq.is_some() && uid.is_some());
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM context_log WHERE kind = 'context_file'"
            )
            .await,
            1
        );
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM outbox").await, 0);
        // A second edit fast-forwards from the head.
        put(dir.path(), "plans/a.md", "two!");
        super::super::files::scan(&pool, "app", dir.path())
            .await
            .unwrap();
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM context_files WHERE fork = 0").await,
            2
        );
    }

    fn rules() -> Rules {
        Rules {
            protocol: crate::central::PROTOCOL_VERSION,
            min_protocol: crate::central::PROTOCOL_VERSION,
            max_protocol: crate::central::PROTOCOL_VERSION,
            workflow_bundle: String::new(),
            central_machine_id: "central-m".into(),
        }
    }

    fn file_item(id: &str, rel: &str, content: &str, parent: Option<&str>) -> Item {
        Item {
            kind: "context_file".into(),
            source_id: id.into(),
            seq: 1,
            payload: json!({
                "version_id": id, "slug": "app", "remote": REMOTE, "rel_path": rel,
                "sha256": "claimed", "content": content, "parent_version_id": parent,
                "created_at": T,
            }),
        }
    }

    async fn push(pool: &SqlitePool, machine: &str, items: &[Item]) -> usize {
        ingest::apply(
            pool,
            &rules(),
            machine,
            crate::central::PROTOCOL_VERSION,
            items,
        )
        .await
        .unwrap()
        .len()
    }

    #[tokio::test]
    async fn a_refused_ingest_item_is_acked_and_never_written() {
        let (pool, _uid) = central_with_uid().await;
        let items = [
            file_item("v1", "plans/../x", "a", None),
            file_item("v2", "memory.md", "a", None),
            file_item("v3", "plans/NUL.md", "a", None),
            file_item("v4", "plans\\a.md:evil", "a", None),
            file_item("v5", "specs/ok.md", "fine", None),
        ];
        assert_eq!(push(&pool, "node-a", &items).await, 5);
        let rels: Vec<String> = sqlx::query_scalar("SELECT rel_path FROM context_files")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(rels, vec!["specs/ok.md".to_owned()]);
        let sha: String = sqlx::query_scalar("SELECT sha256 FROM context_files")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(sha, sha256_hex("fine"));
    }

    #[tokio::test]
    async fn an_ingested_file_with_a_secret_is_quarantined_acked_and_not_logged() {
        let (pool, _uid) = central_with_uid().await;
        let secret = "key sk-ant-api03-abcdefghijklmnopqrstuvwxyz";
        assert_eq!(
            push(
                &pool,
                "node-a",
                &[file_item("v1", "notes/n.md", secret, None)]
            )
            .await,
            1
        );
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM context_files").await, 0);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM context_log").await, 0);
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM context_quarantine").await,
            1
        );
    }

    #[tokio::test]
    async fn a_file_for_an_unknown_project_is_not_acked() {
        let pool = crate::testdb::fresh_pool().await;
        assert_eq!(
            push(&pool, "node-a", &[file_item("v1", "plans/a.md", "x", None)]).await,
            0
        );
    }

    #[tokio::test]
    async fn the_central_as_target_renders_the_union_files() {
        let (pool, _uid) = central_with_uid().await;
        // The central's own machine holds `app` too, so materialize finds the uid.
        let own = crate::machine_id::get_or_create(&pool).await.unwrap();
        registry::assign(&pool, "app", Some(REMOTE), &own, T)
            .await
            .unwrap();
        registry::assign(&pool, "app", Some(REMOTE), "node-b", T)
            .await
            .unwrap();
        push(
            &pool,
            "node-a",
            &[file_item("a1", "plans/a.md", "from a", None)],
        )
        .await;
        push(
            &pool,
            "node-b",
            &[file_item("b1", "specs/b.md", "from b", None)],
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let report = materialize(&pool, "app", dir.path()).await.unwrap();
        assert_eq!(
            report,
            MaterializeReport {
                written: 2,
                conflicts: 0
            }
        );
        assert_eq!(read(dir.path(), "plans/a.md"), "from a");
        assert_eq!(read(dir.path(), "specs/b.md"), "from b");
    }

    #[tokio::test]
    async fn the_file_payload_carries_no_absolute_path_and_the_builder_returns_it() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        crate::central::meta_set(&pool, crate::central::LINK_KEY, "https://c.example")
            .await
            .unwrap();
        put(dir.path(), "plans/a.md", "one");
        super::super::files::scan(&pool, "app", dir.path())
            .await
            .unwrap();
        let queued: (String, String, i64) =
            sqlx::query_as("SELECT kind, source_id, seq FROM outbox")
                .fetch_one(&pool)
                .await
                .unwrap();
        let pending = crate::central::outbox::Pending {
            kind: queued.0,
            source_id: queued.1,
            seq: queued.2,
        };
        let value = payload::build(&pool, &pending)
            .await
            .unwrap()
            .expect("a payload");
        assert_eq!(value["rel_path"], "plans/a.md");
        assert_eq!(value["content"], "one");
        assert_eq!(value["slug"], "app");
        let text = value.to_string();
        assert!(!text.contains(dir.path().to_str().unwrap()));
        assert!(value.get("origin_machine_id").is_none());
    }

    #[tokio::test]
    async fn materialize_writes_a_missing_file_and_overwrites_an_unedited_one() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        replicated(&pool, &version("v1", "plans/a.md", "one", None), 1, false).await;
        let r = materialize(&pool, "app", dir.path()).await.unwrap();
        assert_eq!((r.written, r.conflicts), (1, 0));
        assert_eq!(read(dir.path(), "plans/a.md"), "one");
        // The next scan does not re-version it.
        let scanned = super::super::files::scan(&pool, "app", dir.path())
            .await
            .unwrap();
        assert_eq!(scanned.versioned, 0);
        // An unedited file is overwritten by a newer head.
        replicated(
            &pool,
            &version("v2", "plans/a.md", "two!", Some("v1")),
            2,
            false,
        )
        .await;
        let r = materialize(&pool, "app", dir.path()).await.unwrap();
        assert_eq!((r.written, r.conflicts), (1, 0));
        assert_eq!(read(dir.path(), "plans/a.md"), "two!");
    }

    #[tokio::test]
    async fn materialize_keeps_a_locally_edited_file_and_writes_the_incoming_beside_it() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        replicated(&pool, &version("v1", "plans/a.md", "one", None), 1, false).await;
        materialize(&pool, "app", dir.path()).await.unwrap();
        put(dir.path(), "plans/a.md", "my edit");
        replicated(
            &pool,
            &version("v2", "plans/a.md", "theirs", Some("v1")),
            2,
            false,
        )
        .await;
        let r = materialize(&pool, "app", dir.path()).await.unwrap();
        assert_eq!((r.written, r.conflicts), (0, 1));
        assert_eq!(read(dir.path(), "plans/a.md"), "my edit");
        assert_eq!(read(dir.path(), "plans/a.md.from-1a2b3c4d"), "theirs");
        // Not rewritten on the next tick, and the copy is not versioned by a scan.
        assert_eq!(
            materialize(&pool, "app", dir.path()).await.unwrap(),
            MaterializeReport::default()
        );
        let scanned = super::super::files::scan(&pool, "app", dir.path())
            .await
            .unwrap();
        assert_eq!(scanned.versioned, 1);
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM context_files WHERE content = 'theirs'"
            )
            .await,
            1
        );
    }

    #[tokio::test]
    async fn a_quarantined_local_edit_is_never_overwritten_by_the_incoming_head() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let secret = "key sk-ant-api03-abcdefghijklmnopqrstuvwxyz";
        put(dir.path(), "notes/n.md", secret);
        let r = super::super::files::scan(&pool, "app", dir.path())
            .await
            .unwrap();
        assert_eq!(r.quarantined, 1);
        replicated(&pool, &version("v1", "notes/n.md", "clean", None), 1, false).await;
        let r = materialize(&pool, "app", dir.path()).await.unwrap();
        assert_eq!((r.written, r.conflicts), (0, 1));
        assert_eq!(read(dir.path(), "notes/n.md"), secret);
        assert_eq!(read(dir.path(), "notes/n.md.from-1a2b3c4d"), "clean");
    }

    #[tokio::test]
    async fn materialize_skips_an_identical_file() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "plans/a.md", "same");
        replicated(&pool, &version("v1", "plans/a.md", "same", None), 1, false).await;
        assert_eq!(
            materialize(&pool, "app", dir.path()).await.unwrap(),
            MaterializeReport::default()
        );
        assert!(!dir.path().join("plans/a.md.from-1a2b3c4d").exists());
        // The state was refreshed: a scan has nothing new to version.
        assert_eq!(
            super::super::files::scan(&pool, "app", dir.path())
                .await
                .unwrap()
                .versioned,
            0
        );
    }

    #[tokio::test]
    async fn a_replicated_version_orders_by_central_seq_not_by_created_at() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let mut slow = version("v2", "plans/a.md", "later in seq", Some("v1"));
        slow.created_at = "2020-01-01T00:00:00.000Z".into();
        replicated(
            &pool,
            &version("v1", "plans/a.md", "older seq", None),
            1,
            false,
        )
        .await;
        replicated(&pool, &slow, 2, false).await;
        materialize(&pool, "app", dir.path()).await.unwrap();
        assert_eq!(read(dir.path(), "plans/a.md"), "later in seq");
    }

    #[tokio::test]
    async fn a_local_pending_version_stays_local_until_acked_and_is_not_overwritten() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "plans/a.md", "pending");
        super::super::files::scan(&pool, "app", dir.path())
            .await
            .unwrap();
        replicated(
            &pool,
            &version("v9", "plans/a.md", "remote", None),
            1,
            false,
        )
        .await;
        assert_eq!(
            materialize(&pool, "app", dir.path()).await.unwrap(),
            MaterializeReport::default()
        );
        assert_eq!(read(dir.path(), "plans/a.md"), "pending");
        assert!(!dir.path().join("plans/a.md.from-1a2b3c4d").exists());
    }

    #[tokio::test]
    async fn a_fork_is_materialized_as_a_copy_on_every_node_and_is_not_the_head() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        replicated(&pool, &version("v1", "plans/a.md", "base", None), 1, false).await;
        let mut fork = version("v2", "plans/a.md", "forked", Some("v0"));
        fork.origin_machine_id = "ffeeddcc-node".into();
        replicated(&pool, &fork, 2, true).await;
        let r = materialize(&pool, "app", dir.path()).await.unwrap();
        assert_eq!((r.written, r.conflicts), (1, 1));
        assert_eq!(read(dir.path(), "plans/a.md"), "base");
        assert_eq!(read(dir.path(), "plans/a.md.from-ffeeddcc"), "forked");
    }

    #[tokio::test]
    async fn a_link_component_is_refused_on_write() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        link_dir(&outside, &state.join("plans"));
        replicated(&pool, &version("v1", "plans/a.md", "x", None), 1, false).await;
        let r = materialize(&pool, "app", &state).await.unwrap();
        assert_eq!(r, MaterializeReport::default());
        assert!(!outside.join("a.md").exists());
    }

    #[tokio::test]
    async fn a_refused_stored_path_is_never_written() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        replicated(
            &pool,
            &version("v1", "plans/../escape.md", "x", None),
            1,
            false,
        )
        .await;
        assert_eq!(
            materialize(&pool, "app", dir.path()).await.unwrap(),
            MaterializeReport::default()
        );
        assert!(!dir.path().join("escape.md").exists());
    }
}
