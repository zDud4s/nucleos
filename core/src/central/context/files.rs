//! The project's state-dir files (plans, specs, loops, notes, spikes, handoffs) as append-only
//! versions (migration 0336). `scan` turns what changed on disk into new local versions;
//! `scan_all` finds the projects and their state dirs. Replication (classify, ingest, materialize)
//! builds on the same tables.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};

use super::entries::new_entry_id;
pub use super::file_sync::{
    AppendOutcome, FileVersion, Head, MaterializeReport, VersionClass, append_on_central,
    classify_version, get_version, ingest_version, materialize,
};
use super::paths::{is_link, safe_rel_path};
use crate::central::role::{self, Role};
use crate::central::{LINK_KEY, outbox, readonly};
use crate::governance::redact::redact_secrets;

/// The first path segments under the state dir that are replicated; everything else (memory,
/// decisions, trees, nodes, prompts, the agent prefix) never is.
pub const SYNCED_DIRS: &[&str] = &["plans", "specs", "loops", "notes", "spikes", "handoffs"];

/// A file larger than this is skipped, never versioned.
pub const MAX_FILE_BYTES: usize = 2 << 20;

/// The outbox kind of a file version (source id `version_id`).
pub const CONTEXT_FILE_KIND: &str = "context_file";

/// What one `scan` did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ScanReport {
    /// New versions written.
    pub versioned: u32,
    /// Files whose content held a secret: quarantined, no version.
    pub quarantined: u32,
    /// Files whose mtime or size changed but whose content did not: only the state was refreshed.
    pub refreshed: u32,
}

/// A scan failed on the database or on the state dir itself.
#[derive(Debug)]
pub enum ScanError {
    Db(sqlx::Error),
    Io(std::io::Error),
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(e) => write!(f, "database: {e}"),
            Self::Io(e) => write!(f, "io: {e}"),
        }
    }
}

impl std::error::Error for ScanError {}

impl From<sqlx::Error> for ScanError {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e)
    }
}

impl From<std::io::Error> for ScanError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// The hex SHA-256 of `content`.
pub fn sha256_hex(content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// A candidate file found under `SYNCED_DIRS`: its safe relative path, absolute path and metadata.
struct Candidate {
    rel: String,
    path: PathBuf,
    size: u64,
    mtime_ns: i64,
}

/// Every regular file under the synced directories of `state_dir`. Symlinks, junctions, conflict
/// copies (`*.from-*`, I7) and paths `safe_rel_path` refuses are not candidates.
fn walk(state_dir: &Path) -> Vec<Candidate> {
    fn visit(dir: &Path, rel_prefix: &str, out: &mut Vec<Candidate>) {
        let Ok(read) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in read.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if is_link(&meta) {
                continue;
            }
            let rel = format!("{rel_prefix}/{name}");
            if meta.is_dir() {
                visit(&path, &rel, out);
            } else if meta.is_file() {
                if name.contains(".from-") {
                    continue;
                }
                let Ok(rel) = safe_rel_path(&rel) else {
                    continue;
                };
                let mtime_ns = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
                out.push(Candidate {
                    rel,
                    path,
                    size: meta.len(),
                    mtime_ns,
                });
            }
        }
    }
    let mut out = Vec::new();
    for dir in SYNCED_DIRS {
        let root = state_dir.join(dir);
        if std::fs::symlink_metadata(&root).is_ok_and(|m| m.is_dir() && !is_link(&m)) {
            visit(&root, dir, &mut out);
        }
    }
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    out
}

async fn is_linked(conn: &mut SqliteConnection) -> sqlx::Result<bool> {
    let row: Option<i64> = sqlx::query_scalar("SELECT 1 FROM schema_meta WHERE key = ?")
        .bind(LINK_KEY)
        .fetch_optional(conn)
        .await?;
    Ok(row.is_some())
}

pub(super) async fn write_state(
    conn: &mut SqliteConnection,
    project_id: &str,
    rel: &str,
    sha: &str,
    mtime_ns: i64,
    size: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO context_file_state \
         (project_id, rel_path, last_sha256, last_mtime_ns, last_size) VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT (project_id, rel_path) DO UPDATE SET \
         last_sha256 = excluded.last_sha256, last_mtime_ns = excluded.last_mtime_ns, \
         last_size = excluded.last_size",
    )
    .bind(project_id)
    .bind(rel)
    .bind(sha)
    .bind(mtime_ns)
    .bind(size)
    .execute(conn)
    .await?;
    Ok(())
}

/// The newest local version of `rel` as `(version_id, sha256)`: a local-pending one first, else the
/// replicated head (a fork never is the head).
pub(crate) async fn newest_local(
    conn: &mut SqliteConnection,
    project_id: &str,
    rel: &str,
) -> sqlx::Result<Option<(String, String)>> {
    sqlx::query_as(
        "SELECT version_id, sha256 FROM context_files \
         WHERE project_id = ? AND rel_path = ? AND fork = 0 \
         ORDER BY (central_seq IS NULL) DESC, central_seq DESC, created_at DESC, rowid DESC \
         LIMIT 1",
    )
    .bind(project_id)
    .bind(rel)
    .fetch_optional(conn)
    .await
}

/// Versions what changed under the synced directories of `state_dir` for `project_id`. A file gets
/// a new version only when its sha differs from the one last recorded; a file whose mtime and size
/// equal the recorded ones is not even read. A no-op on a read-only machine.
///
/// Rows land local-pending (`central_seq` NULL). On a linked node the version is queued in the
/// outbox (kind `context_file`) in the same transaction. On the central nothing is queued: the
/// version goes through `append_on_central` (log row, `central_seq`, `project_uid`) instead.
pub async fn scan(
    pool: &SqlitePool,
    project_id: &str,
    state_dir: &Path,
) -> Result<ScanReport, ScanError> {
    let mut report = ScanReport::default();
    if readonly::refusal(pool, project_id).await?.is_some() {
        return Ok(report);
    }
    let walked = {
        let dir = state_dir.to_path_buf();
        tokio::task::spawn_blocking(move || walk(&dir))
            .await
            .map_err(|e| std::io::Error::other(e.to_string()))?
    };
    let machine = crate::machine_id::get_or_create(pool).await?;
    let central = role::get(pool).await? == Role::Central;
    let uid = if central {
        crate::central::registry::uid_for_local_project(pool, project_id).await?
    } else {
        None
    };
    for c in walked {
        if c.size > MAX_FILE_BYTES as u64 {
            continue;
        }
        let size = i64::try_from(c.size).unwrap_or(i64::MAX);
        let state: Option<(String, i64, i64)> = sqlx::query_as(
            "SELECT last_sha256, last_mtime_ns, last_size FROM context_file_state \
             WHERE project_id = ? AND rel_path = ?",
        )
        .bind(project_id)
        .bind(&c.rel)
        .fetch_optional(pool)
        .await?;
        if state
            .as_ref()
            .is_some_and(|(_, mtime, last_size)| *mtime == c.mtime_ns && *last_size == size)
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(&c.path) else {
            continue;
        };
        if bytes.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(content) = String::from_utf8(bytes) else {
            continue;
        };
        let sha = sha256_hex(&content);
        let mut tx = pool.begin().await?;
        if state.as_ref().is_some_and(|(last, _, _)| *last == sha) {
            write_state(&mut tx, project_id, &c.rel, &sha, c.mtime_ns, size).await?;
            tx.commit().await?;
            report.refreshed += 1;
            continue;
        }
        if redact_secrets(&content) != content {
            sqlx::query(
                "INSERT OR IGNORE INTO context_quarantine \
                 (item_id, project_id, kind, source, reason, created_at) \
                 VALUES (?, ?, 'context_file', ?, ?, ?)",
            )
            .bind(format!("file:{project_id}:{}:{sha}", c.rel))
            .bind(project_id)
            .bind(&machine)
            .bind(format!("secret detected in {}", c.rel))
            .bind(now_rfc3339())
            .execute(&mut *tx)
            .await?;
            // Remembered by sha: the same content is not re-read until it changes.
            write_state(&mut tx, project_id, &c.rel, &sha, c.mtime_ns, size).await?;
            tx.commit().await?;
            report.quarantined += 1;
            continue;
        }
        let newest = match &uid {
            Some(uid) => super::file_sync::head_in(&mut tx, uid, &c.rel)
                .await?
                .map(|h| (h.version_id, h.sha256)),
            None => newest_local(&mut tx, project_id, &c.rel).await?,
        };
        if newest
            .as_ref()
            .is_some_and(|(_, newest_sha)| *newest_sha == sha)
        {
            // Already versioned (a lost or stale state row): nothing new.
            write_state(&mut tx, project_id, &c.rel, &sha, c.mtime_ns, size).await?;
            tx.commit().await?;
            report.refreshed += 1;
            continue;
        }
        let version = FileVersion {
            version_id: new_entry_id(&machine, chrono::Utc::now().timestamp_millis()),
            project_id: project_id.to_owned(),
            rel_path: c.rel.clone(),
            sha256: sha.clone(),
            content,
            origin_machine_id: machine.clone(),
            parent_version_id: newest.map(|(id, _)| id),
            created_at: now_rfc3339(),
        };
        let version_id = version.version_id.clone();
        if let Some(uid) = &uid {
            append_on_central(&mut tx, uid, &version).await?;
        } else {
            super::file_sync::insert_pending(&mut tx, &version).await?;
        }
        write_state(&mut tx, project_id, &c.rel, &sha, c.mtime_ns, size).await?;
        if !central && is_linked(&mut tx).await? {
            outbox::enqueue_in(&mut tx, CONTEXT_FILE_KIND, &version_id).await?;
        }
        tx.commit().await?;
        report.versioned += 1;
    }
    Ok(report)
}

/// Scans every local project: the projects are the `autopilot_state` rows, the state dir of each is
/// read from that row's own project root (never from the central) with `state_dir_for`. Returns how
/// many versions were written. The sender calls it before each tick.
pub async fn scan_all(pool: &SqlitePool) -> Result<u32, ScanError> {
    let rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT project_id, project_root FROM autopilot_state ORDER BY project_id")
            .fetch_all(pool)
            .await?;
    let mut total = 0;
    for (project_id, root) in rows {
        let Some(root) = root.filter(|r| !r.is_empty()) else {
            continue;
        };
        let Some(state_dir) = crate::agents::prefix::state_dir_for(Path::new(&root)) else {
            continue;
        };
        total += scan(pool, &project_id, &state_dir).await?.versioned;
    }
    Ok(total)
}

/// Stores a version pulled from the central: replicated already (`central_seq`, `fork` as the
/// central logged them), no `project_uid` (a node keys by its local project), never queued in the
/// outbox, so it cannot echo back. Idempotent by `version_id`. Returns whether a row was added.
pub(crate) async fn insert_pulled(
    conn: &mut SqliteConnection,
    v: &FileVersion,
    central_seq: i64,
    fork: bool,
) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "INSERT OR IGNORE INTO context_files \
         (version_id, project_id, rel_path, sha256, content, origin_machine_id, \
          parent_version_id, central_seq, fork, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&v.version_id)
    .bind(&v.project_id)
    .bind(&v.rel_path)
    .bind(&v.sha256)
    .bind(&v.content)
    .bind(&v.origin_machine_id)
    .bind(&v.parent_version_id)
    .bind(central_seq)
    .bind(i64::from(fork))
    .bind(&v.created_at)
    .execute(conn)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// An own version came back in the log: its pending row gets the `central_seq` and `fork` the
/// central gave it. An UPDATE, never an enqueue. Returns whether a pending row matched.
pub(crate) async fn stamp_pending(
    conn: &mut SqliteConnection,
    version_id: &str,
    central_seq: i64,
    fork: bool,
) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "UPDATE context_files SET central_seq = ?, fork = ? \
         WHERE version_id = ? AND central_seq IS NULL",
    )
    .bind(central_seq)
    .bind(i64::from(fork))
    .bind(version_id)
    .execute(conn)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// R-N: the central writes no log row for a version whose sha equals its head (a `Duplicate`), so a
/// node's pending version of that content would keep `central_seq` NULL for good, `materialize`
/// would skip its path and a later edit would fork. A pending version whose sha equals the pulled
/// head is settled: its children are re-parented onto the head and it is dropped (its outbox row
/// then has no source and is acknowledged without a push). Only the oldest pending version of a
/// path settles (its parent is not itself pending), so a revert behind an unsent edit is kept.
/// Returns how many it settled.
pub(crate) async fn settle_pending_duplicates(
    conn: &mut SqliteConnection,
    project_id: &str,
) -> sqlx::Result<u32> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT p.version_id, h.version_id FROM context_files p \
         JOIN context_files h ON h.project_id = p.project_id AND h.rel_path = p.rel_path \
          AND h.sha256 = p.sha256 AND h.fork = 0 AND h.central_seq = ( \
              SELECT MAX(x.central_seq) FROM context_files x \
              WHERE x.project_id = p.project_id AND x.rel_path = p.rel_path \
                AND x.fork = 0 AND x.central_seq IS NOT NULL) \
         WHERE p.project_id = ? AND p.central_seq IS NULL AND p.fork = 0 \
           AND NOT EXISTS (SELECT 1 FROM context_files a \
                           WHERE a.version_id = p.parent_version_id AND a.central_seq IS NULL)",
    )
    .bind(project_id)
    .fetch_all(&mut *conn)
    .await?;
    for (pending, head) in &rows {
        sqlx::query("UPDATE context_files SET parent_version_id = ? WHERE parent_version_id = ?")
            .bind(head)
            .bind(pending)
            .execute(&mut *conn)
            .await?;
        sqlx::query("DELETE FROM context_files WHERE version_id = ? AND central_seq IS NULL")
            .bind(pending)
            .execute(&mut *conn)
            .await?;
    }
    Ok(u32::try_from(rows.len()).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::central::context::paths::tests::link_dir;
    use crate::central::{meta_set, registry};

    const SECRET: &str = "key sk-ant-api03-abcdefghijklmnopqrstuvwxyz";

    fn put(state: &Path, rel: &str, body: &str) -> PathBuf {
        let path = state.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        path
    }

    async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    async fn versions(pool: &SqlitePool) -> i64 {
        count(pool, "SELECT COUNT(*) FROM context_files").await
    }

    async fn join(pool: &SqlitePool) {
        meta_set(pool, LINK_KEY, "https://central.example")
            .await
            .unwrap();
    }

    async fn insert_version(pool: &SqlitePool, id: &str, rel: &str, content: &str) {
        sqlx::query(
            "INSERT INTO context_files (version_id, project_id, rel_path, sha256, content, \
             origin_machine_id, created_at) VALUES (?, 'app', ?, 'sha', ?, 'm', '2026-01-01T00:00:00+00:00')",
        )
        .bind(id)
        .bind(rel)
        .bind(content)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn hits(pool: &SqlitePool, query: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM context_files_fts WHERE context_files_fts MATCH ?")
            .bind(crate::search::fts_query(query))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_files_index_follows_insert_update_and_delete() {
        let pool = crate::testdb::fresh_pool().await;
        insert_version(&pool, "v1", "plans/migration.md", "the aardvark plan").await;
        assert_eq!(hits(&pool, "aardvark").await, 1, "insert trigger");
        assert_eq!(hits(&pool, "migration").await, 1, "the path is indexed too");

        // Replication bookkeeping must not disturb the index.
        sqlx::query("UPDATE context_files SET central_seq = 1 WHERE version_id = 'v1'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(hits(&pool, "aardvark").await, 1);

        sqlx::query("UPDATE context_files SET content = 'the zebra plan' WHERE version_id = 'v1'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            hits(&pool, "aardvark").await,
            0,
            "update trigger drops old terms"
        );
        assert_eq!(hits(&pool, "zebra").await, 1);

        sqlx::query("DELETE FROM context_files WHERE version_id = 'v1'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(hits(&pool, "zebra").await, 0, "delete trigger");
    }

    /// The backfill statement of 0388, replayed over rows the triggers never saw.
    #[tokio::test]
    async fn the_files_index_backfills_rows_that_predate_it() {
        let pool = crate::testdb::fresh_pool().await;
        insert_version(&pool, "v1", "notes/a.md", "pelican").await;
        sqlx::query("INSERT INTO context_files_fts(context_files_fts) VALUES('delete-all')")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(hits(&pool, "pelican").await, 0);
        sqlx::query(
            "INSERT INTO context_files_fts (rowid, rel_path, content) \
             SELECT rowid, rel_path, content FROM context_files",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(hits(&pool, "pelican").await, 1);
    }

    #[tokio::test]
    async fn scan_versions_a_changed_file_once_and_an_unchanged_one_never() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let path = put(dir.path(), "plans/a.md", "one");

        let first = scan(&pool, "app", dir.path()).await.unwrap();
        assert_eq!(first.versioned, 1);
        assert_eq!(scan(&pool, "app", dir.path()).await.unwrap().versioned, 0);
        assert_eq!(versions(&pool).await, 1);

        std::fs::write(&path, "two!").unwrap();
        assert_eq!(scan(&pool, "app", dir.path()).await.unwrap().versioned, 1);
        assert_eq!(versions(&pool).await, 2);
        // The second version's parent is the first.
        let parents: i64 = count(
            &pool,
            "SELECT COUNT(*) FROM context_files b JOIN context_files a \
             ON b.parent_version_id = a.version_id WHERE a.sha256 = (SELECT sha256 FROM \
             context_files WHERE content = 'one') AND b.content = 'two!'",
        )
        .await;
        assert_eq!(parents, 1);
    }

    #[tokio::test]
    async fn a_linked_node_queues_the_version_and_the_central_does_not() {
        let pool = crate::testdb::fresh_pool().await;
        join(&pool).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "specs/s.md", "x");
        scan(&pool, "app", dir.path()).await.unwrap();
        let queued = "SELECT COUNT(*) FROM outbox WHERE kind = 'context_file'";
        assert_eq!(count(&pool, queued).await, 1);

        let central = crate::testdb::fresh_pool().await;
        role::set(&central, Role::Central).await.unwrap();
        scan(&central, "app", dir.path()).await.unwrap();
        assert_eq!(count(&central, queued).await, 0);
        assert_eq!(versions(&central).await, 1);
    }

    #[tokio::test]
    async fn an_unchanged_mtime_and_size_is_not_re_read() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let path = put(dir.path(), "plans/a.md", "aaaa");
        scan(&pool, "app", dir.path()).await.unwrap();
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();

        // Different content, same size, same mtime: skipped by design.
        std::fs::write(&path, "bbbb").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(
            scan(&pool, "app", dir.path()).await.unwrap(),
            ScanReport::default()
        );
        assert_eq!(versions(&pool).await, 1);

        // A touched file with the same sha only refreshes the state.
        std::fs::write(&path, "aaaa").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime + std::time::Duration::from_secs(5))
            .unwrap();
        let report = scan(&pool, "app", dir.path()).await.unwrap();
        assert_eq!((report.versioned, report.refreshed), (0, 1));
        assert_eq!(versions(&pool).await, 1);
    }

    #[tokio::test]
    async fn scan_ignores_memory_md_decisions_md_trees_nodes_prompts_and_agent_prefix() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        for rel in [
            "memory.md",
            "decisions.md",
            "trees/t.md",
            "nodes/n.md",
            "prompts/p.md",
            "agent-prefix/a.md",
        ] {
            put(dir.path(), rel, "x");
        }
        put(dir.path(), "plans/keep.md", "x");
        assert_eq!(scan(&pool, "app", dir.path()).await.unwrap().versioned, 1);
        let rel: String = sqlx::query_scalar("SELECT rel_path FROM context_files")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rel, "plans/keep.md");
    }

    #[tokio::test]
    async fn scan_skips_binary_oversize_and_symlinked_files() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("leak.md"), "leak").unwrap();
        std::fs::create_dir_all(state.join("plans")).unwrap();
        std::fs::write(state.join("plans/bin.md"), [0xff, 0xfe, 0x00, 0xc3]).unwrap();
        std::fs::write(state.join("plans/big.md"), vec![b'a'; MAX_FILE_BYTES + 1]).unwrap();
        link_dir(&outside, &state.join("plans/linked"));
        put(&state, "plans/ok.md", "ok");

        assert_eq!(scan(&pool, "app", &state).await.unwrap().versioned, 1);
        let rel: String = sqlx::query_scalar("SELECT rel_path FROM context_files")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rel, "plans/ok.md");
    }

    #[tokio::test]
    async fn a_conflict_copy_is_not_re_versioned() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "plans/plan.md", "mine");
        put(dir.path(), "plans/plan.md.from-1a2b3c4d", "theirs");
        assert_eq!(scan(&pool, "app", dir.path()).await.unwrap().versioned, 1);
        assert_eq!(versions(&pool).await, 1);
    }

    #[tokio::test]
    async fn a_file_with_a_secret_is_quarantined_and_never_enqueued() {
        let pool = crate::testdb::fresh_pool().await;
        join(&pool).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "notes/n.md", SECRET);
        let report = scan(&pool, "app", dir.path()).await.unwrap();
        assert_eq!((report.versioned, report.quarantined), (0, 1));
        assert_eq!(versions(&pool).await, 0);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM outbox").await, 0);
        let reason: String = sqlx::query_scalar("SELECT reason FROM context_quarantine")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(reason.contains("notes/n.md"));
        assert!(!reason.contains("sk-ant"));
        // The same content is not quarantined again.
        assert_eq!(
            scan(&pool, "app", dir.path()).await.unwrap(),
            ScanReport::default()
        );
    }

    #[tokio::test]
    async fn scan_is_a_no_op_on_a_read_only_machine() {
        let pool = crate::testdb::fresh_pool().await;
        role::set(&pool, Role::Node).await.unwrap();
        join(&pool).await;
        // The guard only applies to a machine that has an id (one that was ever registered).
        crate::machine_id::get_or_create(&pool).await.unwrap();
        // A registry copy in which another machine holds `app`.
        let central = crate::testdb::fresh_pool().await;
        role::set(&central, Role::Central).await.unwrap();
        registry::assign(&central, "app", Some("https://h/x/app.git"), "someone", "t")
            .await
            .unwrap();
        let own = crate::machine_id::get_or_create(&pool).await.unwrap();
        registry::assign(&central, "app", Some("https://h/x/app.git"), &own, "t")
            .await
            .unwrap();
        let mut view = registry::snapshot(&central).await.unwrap();
        view.projects[0].holder = Some(crate::central::holder::HolderView {
            machine_id: "someone-else".into(),
            epoch: 1,
        });
        registry::store_copy(&pool, &view, "t").await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "plans/a.md", "x");

        assert_eq!(
            scan(&pool, "app", dir.path()).await.unwrap(),
            ScanReport::default()
        );
        assert_eq!(versions(&pool).await, 0);
    }

    #[tokio::test]
    async fn scan_all_derives_the_state_dir_from_the_local_project_row() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let state = dir.path().join("elsewhere");
        put(
            &root,
            ".nucleos/workflow/project.json",
            &format!(
                "{{\"state_dir\": {}}}",
                serde_json::to_string(state.to_str().unwrap()).unwrap()
            ),
        );
        put(&state, "plans/a.md", "x");
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root) VALUES ('app', 'off', ?)",
        )
        .bind(root.to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
        // A project without a workflow pointer is skipped.
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root) VALUES ('bare', 'off', ?)",
        )
        .bind(dir.path().join("bare").to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();

        assert_eq!(scan_all(&pool).await.unwrap(), 1);
        let project: String = sqlx::query_scalar("SELECT project_id FROM context_files")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(project, "app");
    }
}
