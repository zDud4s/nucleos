//! The tree journal: an append-only, timestamped log per tree and branch (spec 2026-11-28 diario
//! das arvores, sections 4.1, 4.3, 4.5 and 5(e)(f); migration 0353).
//!
//! This module owns the SQL of `tree_journal`, `journal_last_visit` and `journal_briefings` and
//! nothing else: callers decide what to record and when. Rows are only inserted, never updated, and
//! die with their `tree_jobs` row (`ON DELETE CASCADE`).
//!
//! API (kept small and stable):
//! - [`append`]: insert one entry, assigning the next `seq` of the tree.
//! - [`list_tree`] / [`list_branch`]: entries in `seq` order.
//! - [`count_node_kind`] / [`count_node_agent_entries`]: entries one node wrote (the per-node cap).
//! - [`last_visit`] / [`set_last_visit`]: the single global last-visit mark.
//! - [`save_snapshot`] / [`load_snapshot`] / [`list_snapshots`]: stored briefings.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::SqlitePool;

/// Longest text of an agent-written entry, and of each owner-summary field, in characters.
pub const TEXT_MAX: usize = 300;
/// Suggested cap of agent-written entries (`tentei`, `falhou`, `decidi`, `nota`) per node.
pub const NODE_LOG_CAP: i64 = 50;

/// The closed vocabulary of entry kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    // Written by agents through `node_update`'s `log`.
    Tentei,
    Falhou,
    Decidi,
    Nota,
    // Written by the daemon.
    Launch,
    BranchStart,
    RunOpen,
    RunClose,
    Gate,
    Park,
    DecisionAsked,
    DecisionAnswered,
    WidenPaths,
    Brake,
    Merge,
    Abandon,
    Fecho,
}

impl Kind {
    pub const ALL: [Kind; 17] = [
        Kind::Tentei,
        Kind::Falhou,
        Kind::Decidi,
        Kind::Nota,
        Kind::Launch,
        Kind::BranchStart,
        Kind::RunOpen,
        Kind::RunClose,
        Kind::Gate,
        Kind::Park,
        Kind::DecisionAsked,
        Kind::DecisionAnswered,
        Kind::WidenPaths,
        Kind::Brake,
        Kind::Merge,
        Kind::Abandon,
        Kind::Fecho,
    ];

    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Tentei => "tentei",
            Kind::Falhou => "falhou",
            Kind::Decidi => "decidi",
            Kind::Nota => "nota",
            Kind::Launch => "launch",
            Kind::BranchStart => "branch_start",
            Kind::RunOpen => "run_open",
            Kind::RunClose => "run_close",
            Kind::Gate => "gate",
            Kind::Park => "park",
            Kind::DecisionAsked => "decision_asked",
            Kind::DecisionAnswered => "decision_answered",
            Kind::WidenPaths => "widen_paths",
            Kind::Brake => "brake",
            Kind::Merge => "merge",
            Kind::Abandon => "abandon",
            Kind::Fecho => "fecho",
        }
    }

    /// Parses a stored or submitted name; `None` for anything outside the vocabulary.
    pub fn parse(s: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.as_str() == s)
    }

    /// True for the four kinds an agent may write (`tentei`, `falhou`, `decidi`, `nota`).
    pub fn is_agent(self) -> bool {
        matches!(
            self,
            Kind::Tentei | Kind::Falhou | Kind::Decidi | Kind::Nota
        )
    }
}

/// One stored journal entry.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub id: i64,
    pub tree_job_id: String,
    pub branch: String,
    pub node_id: Option<String>,
    pub seq: i64,
    pub at: DateTime<Utc>,
    pub kind: Kind,
    pub author: String,
    pub text: String,
    pub payload: Option<Value>,
}

type Row = (
    i64,
    String,
    String,
    Option<String>,
    i64,
    String,
    String,
    String,
    String,
    Option<String>,
);

const COLUMNS: &str = "id, tree_job_id, branch, node_id, seq, at, kind, author, text, payload";

fn decode(e: impl std::error::Error + Send + Sync + 'static) -> sqlx::Error {
    sqlx::Error::Decode(Box::new(e))
}

fn parse_time(s: &str) -> sqlx::Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(s)
        .map_err(decode)?
        .with_timezone(&Utc))
}

fn entry_from(r: Row) -> sqlx::Result<Entry> {
    let kind = Kind::parse(&r.6)
        .ok_or_else(|| sqlx::Error::Decode(format!("unknown journal kind {:?}", r.6).into()))?;
    Ok(Entry {
        id: r.0,
        tree_job_id: r.1,
        branch: r.2,
        node_id: r.3,
        seq: r.4,
        at: parse_time(&r.5)?,
        kind,
        author: r.7,
        text: r.8,
        payload: r
            .9
            .map(|p| serde_json::from_str(&p).map_err(decode))
            .transpose()?,
    })
}

/// Appends one entry stamped now and returns it. `seq` is the next number of the tree, taken in the
/// same statement as the insert; a lost race on it trips the `(tree_job_id, seq)` unique index
/// rather than duplicating. The text is stored as given: length rules belong to the caller.
#[allow(clippy::too_many_arguments)]
pub async fn append(
    pool: &SqlitePool,
    tree_job_id: &str,
    branch: &str,
    node_id: Option<&str>,
    kind: Kind,
    author: &str,
    text: &str,
    payload: Option<&Value>,
) -> sqlx::Result<Entry> {
    let payload = payload.map(Value::to_string);
    let row: Row = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO tree_journal (tree_job_id, branch, node_id, seq, at, kind, author, text, payload) \
         VALUES (?1, ?2, ?3, \
           (SELECT COALESCE(MAX(seq), 0) + 1 FROM tree_journal WHERE tree_job_id = ?1), \
           ?4, ?5, ?6, ?7, ?8) \
         RETURNING {COLUMNS}"
    )))
    .bind(tree_job_id)
    .bind(branch)
    .bind(node_id)
    .bind(Utc::now().to_rfc3339())
    .bind(kind.as_str())
    .bind(author)
    .bind(text)
    .bind(payload)
    .fetch_one(pool)
    .await?;
    entry_from(row)
}

/// Every entry of a tree, in `seq` order.
pub async fn list_tree(pool: &SqlitePool, tree_job_id: &str) -> sqlx::Result<Vec<Entry>> {
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM tree_journal WHERE tree_job_id = ?1 ORDER BY seq"
    )))
    .bind(tree_job_id)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(entry_from).collect()
}

/// Every entry of one branch of a tree, in `seq` order.
pub async fn list_branch(
    pool: &SqlitePool,
    tree_job_id: &str,
    branch: &str,
) -> sqlx::Result<Vec<Entry>> {
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM tree_journal WHERE tree_job_id = ?1 AND branch = ?2 ORDER BY seq"
    )))
    .bind(tree_job_id)
    .bind(branch)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(entry_from).collect()
}

/// Entries of `kind` that `node_id` wrote.
pub async fn count_node_kind(pool: &SqlitePool, node_id: &str, kind: Kind) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM tree_journal WHERE node_id = ?1 AND kind = ?2")
        .bind(node_id)
        .bind(kind.as_str())
        .fetch_one(pool)
        .await
}

/// Entries `node_id` wrote of any agent kind; the figure the per-node log cap compares to.
pub async fn count_node_agent_entries(pool: &SqlitePool, node_id: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM tree_journal WHERE node_id = ?1 \
         AND kind IN ('tentei', 'falhou', 'decidi', 'nota')",
    )
    .bind(node_id)
    .fetch_one(pool)
    .await
}

/// The global last-visit mark, if the owner ever dismissed a briefing.
pub async fn last_visit(pool: &SqlitePool) -> sqlx::Result<Option<DateTime<Utc>>> {
    let at: Option<String> =
        sqlx::query_scalar("SELECT visited_at FROM journal_last_visit WHERE id = 1")
            .fetch_optional(pool)
            .await?;
    at.as_deref().map(parse_time).transpose()
}

/// Sets the global last-visit mark (upsert of the single row).
pub async fn set_last_visit(pool: &SqlitePool, at: DateTime<Utc>) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO journal_last_visit (id, visited_at) VALUES (1, ?1) \
         ON CONFLICT (id) DO UPDATE SET visited_at = excluded.visited_at",
    )
    .bind(at.to_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

/// A stored briefing: the window it covers and its JSON.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub id: i64,
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub json: Value,
    pub created_at: DateTime<Utc>,
}

type SnapRow = (i64, String, String, String, String);

fn snapshot_from(r: SnapRow) -> sqlx::Result<Snapshot> {
    Ok(Snapshot {
        id: r.0,
        from: parse_time(&r.1)?,
        to: parse_time(&r.2)?,
        json: serde_json::from_str(&r.3).map_err(decode)?,
        created_at: parse_time(&r.4)?,
    })
}

const SNAP_COLUMNS: &str = "id, window_from, window_to, json, created_at";

/// Stores a briefing for the window `[from, to]` and returns its id.
pub async fn save_snapshot(
    pool: &SqlitePool,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    json: &Value,
) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "INSERT INTO journal_briefings (window_from, window_to, json, created_at) \
         VALUES (?1, ?2, ?3, ?4) RETURNING id",
    )
    .bind(from.to_rfc3339())
    .bind(to.to_rfc3339())
    .bind(json.to_string())
    .bind(Utc::now().to_rfc3339())
    .fetch_one(pool)
    .await
}

/// One stored briefing by id.
pub async fn load_snapshot(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<Snapshot>> {
    let row: Option<SnapRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {SNAP_COLUMNS} FROM journal_briefings WHERE id = ?1"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    row.map(snapshot_from).transpose()
}

/// The newest `limit` briefings, newest first.
pub async fn list_snapshots(pool: &SqlitePool, limit: i64) -> sqlx::Result<Vec<Snapshot>> {
    let rows: Vec<SnapRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {SNAP_COLUMNS} FROM journal_briefings ORDER BY window_to DESC, id DESC LIMIT ?1"
    )))
    .bind(limit)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(snapshot_from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use serde_json::json;

    async fn job(pool: &SqlitePool, id: &str) {
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, created_at, updated_at) \
             VALUES (?1, ?1, 'g', 'running', '{}', 'now', 'now')",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    #[test]
    fn kinds_round_trip_and_unknown_is_refused() {
        for k in Kind::ALL {
            assert_eq!(Kind::parse(k.as_str()), Some(k));
        }
        assert_eq!(Kind::parse("bogus"), None);
        assert!(Kind::Decidi.is_agent());
        assert!(!Kind::Gate.is_agent());
    }

    #[tokio::test]
    async fn append_assigns_seq_per_tree_and_lists_by_tree_and_branch() {
        let pool = crate::testdb::fresh_pool().await;
        job(&pool, "t1").await;
        job(&pool, "t2").await;
        let p = json!({"k": 1});
        let a = append(
            &pool,
            "t1",
            "b1",
            None,
            Kind::BranchStart,
            "daemon",
            "s",
            None,
        )
        .await
        .unwrap();
        let b = append(
            &pool,
            "t1",
            "b2",
            Some("n1"),
            Kind::Nota,
            "n1",
            "hi",
            Some(&p),
        )
        .await
        .unwrap();
        let c = append(&pool, "t2", "b1", None, Kind::Launch, "daemon", "go", None)
            .await
            .unwrap();
        assert_eq!((a.seq, b.seq, c.seq), (1, 2, 1));
        assert_eq!(b.payload, Some(p));
        assert_eq!(list_tree(&pool, "t1").await.unwrap().len(), 2);
        let only = list_branch(&pool, "t1", "b2").await.unwrap();
        assert_eq!(only.len(), 1);
        assert_eq!(only[0].node_id.as_deref(), Some("n1"));
    }

    #[tokio::test]
    async fn counts_per_node_and_kind() {
        let pool = crate::testdb::fresh_pool().await;
        job(&pool, "t1").await;
        for (k, n) in [
            (Kind::Nota, "n1"),
            (Kind::Nota, "n1"),
            (Kind::Falhou, "n1"),
            (Kind::Nota, "n2"),
        ] {
            append(&pool, "t1", "b", Some(n), k, n, "x", None)
                .await
                .unwrap();
        }
        append(
            &pool,
            "t1",
            "b",
            Some("n1"),
            Kind::Fecho,
            "daemon",
            "x",
            None,
        )
        .await
        .unwrap();
        assert_eq!(count_node_kind(&pool, "n1", Kind::Nota).await.unwrap(), 2);
        assert_eq!(count_node_kind(&pool, "n1", Kind::Decidi).await.unwrap(), 0);
        assert_eq!(count_node_agent_entries(&pool, "n1").await.unwrap(), 3);
    }

    #[tokio::test]
    async fn entries_die_with_their_tree_job() {
        let pool = crate::testdb::fresh_pool().await;
        job(&pool, "t1").await;
        append(&pool, "t1", "b", None, Kind::Launch, "daemon", "x", None)
            .await
            .unwrap();
        sqlx::query("DELETE FROM tree_jobs WHERE id = 't1'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(list_tree(&pool, "t1").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn rows_are_append_only() {
        let pool = crate::testdb::fresh_pool().await;
        job(&pool, "t1").await;
        append(&pool, "t1", "b", None, Kind::Launch, "daemon", "x", None)
            .await
            .unwrap();
        let upd = sqlx::query("UPDATE tree_journal SET text = 'changed'")
            .execute(&pool)
            .await;
        assert!(upd.is_err());
        assert_eq!(list_tree(&pool, "t1").await.unwrap()[0].text, "x");
    }

    #[tokio::test]
    async fn last_visit_is_one_global_row() {
        let pool = crate::testdb::fresh_pool().await;
        assert_eq!(last_visit(&pool).await.unwrap(), None);
        let t1 = Utc::now() - Duration::hours(2);
        let t2 = Utc::now();
        set_last_visit(&pool, t1).await.unwrap();
        set_last_visit(&pool, t2).await.unwrap();
        assert_eq!(last_visit(&pool).await.unwrap(), Some(t2));
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM journal_last_visit")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn snapshots_save_load_and_list_newest_first() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc::now();
        let j1 = json!({"trees": 1});
        let j2 = json!({"trees": 2});
        let id1 = save_snapshot(
            &pool,
            now - Duration::hours(48),
            now - Duration::hours(24),
            &j1,
        )
        .await
        .unwrap();
        let id2 = save_snapshot(&pool, now - Duration::hours(24), now, &j2)
            .await
            .unwrap();
        let s = load_snapshot(&pool, id1).await.unwrap().unwrap();
        assert_eq!(s.json, j1);
        assert!(load_snapshot(&pool, 9999).await.unwrap().is_none());
        let all = list_snapshots(&pool, 10).await.unwrap();
        assert_eq!(all.iter().map(|s| s.id).collect::<Vec<_>>(), vec![id2, id1]);
        assert_eq!(list_snapshots(&pool, 1).await.unwrap().len(), 1);
    }
}
