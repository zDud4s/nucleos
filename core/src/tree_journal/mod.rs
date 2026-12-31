//! The tree journal: an append-only, timestamped log per tree and branch, plus the owner's
//! briefing built from it (migration 0356).
//!
//! This module owns the SQL of `tree_journal`, `journal_last_visit` and `briefing_snapshots`.
//! Callers decide what to record and when. Rows are only inserted, never updated, and die with
//! their `tree_jobs` row (`ON DELETE CASCADE`; nothing prunes `tree_jobs` today).
//!
//! API (small and stable):
//! - [`append`]: insert one daemon fact, assigning the next `seq` of the tree.
//! - [`append_agent`]: insert an agent entry after [`validate_agent_entry`] and the per-node cap.
//! - [`list_tree`] / [`list_branch`]: entries in `seq` order.
//! - [`last_visit`] / [`mark_seen`]: the single global last-visit mark; the first Seen wins.
//! - [`save_snapshot`] / [`load_snapshot`] / [`find_snapshot`]: stored briefings.
//! - [`briefing`]: the deterministic briefing builder (no LLM); [`http`]: the routes.
//!
//! All SQL here is literal text: no `format!`-built statements.

pub mod briefing;
pub mod facts_runs;
pub mod http;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::{SqliteConnection, SqlitePool};

/// Longest text of an agent-written entry, and of each owner-summary field, in characters.
pub const TEXT_MAX: usize = 300;
/// Most agent-written entries (`tried`, `failed`, `decided`, `note`) one node may write.
pub const NODE_LOG_CAP: i64 = 50;

/// The closed vocabulary of entry kinds. The stored and wire name is the snake_case of the variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    // Written by agents through `node_update`'s `log`.
    Tried,
    Failed,
    Decided,
    Note,
    /// The closing line of a node.
    Close,
    // Written by the daemon.
    Launched,
    BranchStarted,
    RunOpened,
    RunClosed,
    Gate,
    Park,
    Unpark,
    DecisionAsked,
    DecisionAnswered,
    WidenPaths,
    Brake,
    Merge,
    Abandon,
}

impl Kind {
    pub const ALL: [Kind; 18] = [
        Kind::Tried,
        Kind::Failed,
        Kind::Decided,
        Kind::Note,
        Kind::Close,
        Kind::Launched,
        Kind::BranchStarted,
        Kind::RunOpened,
        Kind::RunClosed,
        Kind::Gate,
        Kind::Park,
        Kind::Unpark,
        Kind::DecisionAsked,
        Kind::DecisionAnswered,
        Kind::WidenPaths,
        Kind::Brake,
        Kind::Merge,
        Kind::Abandon,
    ];

    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Tried => "tried",
            Kind::Failed => "failed",
            Kind::Decided => "decided",
            Kind::Note => "note",
            Kind::Close => "close",
            Kind::Launched => "launched",
            Kind::BranchStarted => "branch_started",
            Kind::RunOpened => "run_opened",
            Kind::RunClosed => "run_closed",
            Kind::Gate => "gate",
            Kind::Park => "park",
            Kind::Unpark => "unpark",
            Kind::DecisionAsked => "decision_asked",
            Kind::DecisionAnswered => "decision_answered",
            Kind::WidenPaths => "widen_paths",
            Kind::Brake => "brake",
            Kind::Merge => "merge",
            Kind::Abandon => "abandon",
        }
    }

    /// Parses a stored or submitted name; `None` for anything outside the vocabulary.
    pub fn parse(s: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.as_str() == s)
    }

    /// True for the four kinds an agent may write: tried, failed, decided, note.
    pub fn is_agent(self) -> bool {
        matches!(
            self,
            Kind::Tried | Kind::Failed | Kind::Decided | Kind::Note
        )
    }
}

/// Why an agent entry or an owner sentence was refused. Nothing is ever truncated to fit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationError {
    /// The kind is not in the vocabulary at all.
    UnknownKind(String),
    /// The kind exists but only the daemon writes it.
    NotAgentKind(Kind),
    Empty {
        field: &'static str,
    },
    /// `len` characters were given; the limit is [`TEXT_MAX`].
    TooLong {
        field: &'static str,
        len: usize,
    },
    /// The node already wrote [`NODE_LOG_CAP`] entries.
    CapReached,
}

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ValidationError::UnknownKind(k) => write!(
                f,
                "unknown journal kind {k:?}; an agent may write tried, failed, decided or note"
            ),
            ValidationError::NotAgentKind(k) => write!(
                f,
                "kind {:?} is written by the daemon; an agent may write tried, failed, decided or note",
                k.as_str()
            ),
            ValidationError::Empty { field } => write!(f, "{field} must not be empty"),
            ValidationError::TooLong { field, len } => write!(
                f,
                "{field} is {len} characters; the limit is {TEXT_MAX} characters. Shorten it and send it again"
            ),
            ValidationError::CapReached => write!(
                f,
                "this node already wrote {NODE_LOG_CAP} journal entries, which is the limit per node"
            ),
        }
    }
}

impl std::error::Error for ValidationError {}

fn check_text(field: &'static str, text: &str) -> Result<(), ValidationError> {
    if text.trim().is_empty() {
        return Err(ValidationError::Empty { field });
    }
    let len = text.chars().count();
    if len > TEXT_MAX {
        return Err(ValidationError::TooLong { field, len });
    }
    Ok(())
}

/// Checks an agent-submitted entry: the kind must be one of tried/failed/decided/note and the text
/// at most [`TEXT_MAX`] characters. Returns the parsed kind; never shortens the text.
pub fn validate_agent_entry(kind: &str, text: &str) -> Result<Kind, ValidationError> {
    let parsed = Kind::parse(kind).ok_or_else(|| ValidationError::UnknownKind(kind.to_owned()))?;
    if !parsed.is_agent() {
        return Err(ValidationError::NotAgentKind(parsed));
    }
    check_text("text", text)?;
    Ok(parsed)
}

/// Checks one owner sentence (`purpose`, `what_it_did`, `what_changes_for_you`): not empty and at
/// most [`TEXT_MAX`] characters.
pub fn validate_owner_field(field: &'static str, text: &str) -> Result<(), ValidationError> {
    check_text(field, text)
}

/// One stored journal entry.
#[derive(Debug, Clone, PartialEq, Serialize)]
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

/// A fact to append. `node_id` is `None` for what belongs to the branch rather than a node.
#[derive(Debug, Clone, Copy)]
pub struct Fact<'a> {
    pub tree_job_id: &'a str,
    pub branch: &'a str,
    pub node_id: Option<&'a str>,
    pub kind: Kind,
    pub author: &'a str,
    pub text: &'a str,
    pub payload: Option<&'a Value>,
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

fn decode(e: impl std::error::Error + Send + Sync + 'static) -> sqlx::Error {
    sqlx::Error::Decode(Box::new(e))
}

fn parse_time(s: &str) -> sqlx::Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(s)
        .map_err(decode)?
        .with_timezone(&Utc))
}

/// The one stored form of a timestamp: RFC 3339, UTC, milliseconds.
pub fn fmt_time(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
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

/// Appends one fact stamped now and returns it. `seq` is the next number of the tree, taken in the
/// same statement as the insert; a lost race trips the `(tree_job_id, seq)` unique index rather
/// than duplicating. The text is stored as given: length rules are [`validate_agent_entry`]'s.
pub async fn append(pool: &SqlitePool, fact: Fact<'_>) -> sqlx::Result<Entry> {
    let mut conn = pool.acquire().await?;
    append_on(&mut conn, fact).await
}

/// [`append`] on a connection the caller holds, so the fact can share its transaction.
async fn append_on(conn: &mut SqliteConnection, fact: Fact<'_>) -> sqlx::Result<Entry> {
    let row: Row = sqlx::query_as(
        "INSERT INTO tree_journal (tree_job_id, branch, node_id, seq, at, kind, author, text, payload) \
         VALUES (?1, ?2, ?3, \
           (SELECT COALESCE(MAX(seq), 0) + 1 FROM tree_journal WHERE tree_job_id = ?1), \
           ?4, ?5, ?6, ?7, ?8) \
         RETURNING id, tree_job_id, branch, node_id, seq, at, kind, author, text, payload",
    )
    .bind(fact.tree_job_id)
    .bind(fact.branch)
    .bind(fact.node_id)
    .bind(fmt_time(Utc::now()))
    .bind(fact.kind.as_str())
    .bind(fact.author)
    .bind(fact.text)
    .bind(fact.payload.map(Value::to_string))
    .fetch_one(conn)
    .await?;
    entry_from(row)
}

/// What [`append_agent`] can fail with.
#[derive(Debug)]
pub enum AppendError {
    Invalid(ValidationError),
    Db(sqlx::Error),
}

impl std::fmt::Display for AppendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AppendError::Invalid(e) => e.fmt(f),
            AppendError::Db(e) => write!(f, "journal write failed: {e}"),
        }
    }
}

impl std::error::Error for AppendError {}

impl From<sqlx::Error> for AppendError {
    fn from(e: sqlx::Error) -> Self {
        AppendError::Db(e)
    }
}

/// Appends an agent entry: validates the kind and text, refuses past [`NODE_LOG_CAP`] entries for
/// the node, then appends. Nothing is shortened.
pub async fn append_agent(
    pool: &SqlitePool,
    tree_job_id: &str,
    branch: &str,
    node_id: &str,
    kind: &str,
    text: &str,
) -> Result<Entry, AppendError> {
    let kind = validate_agent_entry(kind, text).map_err(AppendError::Invalid)?;
    if count_node_agent_entries(pool, node_id).await? >= NODE_LOG_CAP {
        return Err(AppendError::Invalid(ValidationError::CapReached));
    }
    Ok(append(
        pool,
        Fact {
            tree_job_id,
            branch,
            node_id: Some(node_id),
            kind,
            author: node_id,
            text,
            payload: None,
        },
    )
    .await?)
}

/// Every entry of a tree, in `seq` order.
pub async fn list_tree(pool: &SqlitePool, tree_job_id: &str) -> sqlx::Result<Vec<Entry>> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, tree_job_id, branch, node_id, seq, at, kind, author, text, payload \
         FROM tree_journal WHERE tree_job_id = ?1 ORDER BY seq",
    )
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
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, tree_job_id, branch, node_id, seq, at, kind, author, text, payload \
         FROM tree_journal WHERE tree_job_id = ?1 AND branch = ?2 ORDER BY seq",
    )
    .bind(tree_job_id)
    .bind(branch)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(entry_from).collect()
}

/// Entries `node_id` wrote of any agent kind; the figure the per-node cap compares to.
pub async fn count_node_agent_entries(pool: &SqlitePool, node_id: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM tree_journal WHERE node_id = ?1 \
         AND kind IN ('tried', 'failed', 'decided', 'note')",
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

/// Marks the briefing seen at `at`. The first Seen wins: the mark only ever moves forward, so a
/// second Seen of the same or an older briefing (another tab, a retry) changes nothing. Returns
/// whether the mark moved.
pub async fn mark_seen(pool: &SqlitePool, at: DateTime<Utc>) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "INSERT INTO journal_last_visit (id, visited_at) VALUES (1, ?1) \
         ON CONFLICT (id) DO UPDATE SET visited_at = excluded.visited_at \
         WHERE julianday(excluded.visited_at) > julianday(journal_last_visit.visited_at)",
    )
    .bind(fmt_time(at))
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// A stored briefing: the window it covers and its body.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Snapshot {
    pub id: i64,
    pub window_from: DateTime<Utc>,
    pub window_to: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub body: Value,
}

type SnapRow = (i64, String, String, String, String);

fn snapshot_from(r: SnapRow) -> sqlx::Result<Snapshot> {
    Ok(Snapshot {
        id: r.0,
        window_from: parse_time(&r.1)?,
        window_to: parse_time(&r.2)?,
        created_at: parse_time(&r.3)?,
        body: serde_json::from_str(&r.4).map_err(decode)?,
    })
}

/// Stores a briefing for the window `[from, to]` and returns its id.
pub async fn save_snapshot(
    pool: &SqlitePool,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    body: &Value,
) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "INSERT INTO briefing_snapshots (window_from, window_to, created_at, body) \
         VALUES (?1, ?2, ?3, ?4) RETURNING id",
    )
    .bind(fmt_time(from))
    .bind(fmt_time(to))
    .bind(fmt_time(Utc::now()))
    .bind(body.to_string())
    .fetch_one(pool)
    .await
}

/// One stored briefing by id.
pub async fn load_snapshot(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<Snapshot>> {
    let row: Option<SnapRow> = sqlx::query_as(
        "SELECT id, window_from, window_to, created_at, body FROM briefing_snapshots WHERE id = ?1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    row.map(snapshot_from).transpose()
}

/// The newest snapshot of exactly this window, if one was already stored.
pub async fn find_snapshot(
    pool: &SqlitePool,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> sqlx::Result<Option<Snapshot>> {
    let row: Option<SnapRow> = sqlx::query_as(
        "SELECT id, window_from, window_to, created_at, body FROM briefing_snapshots \
         WHERE window_from = ?1 AND window_to = ?2 ORDER BY id DESC LIMIT 1",
    )
    .bind(fmt_time(from))
    .bind(fmt_time(to))
    .fetch_optional(pool)
    .await?;
    row.map(snapshot_from).transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use serde_json::json;

    pub(crate) async fn job(pool: &SqlitePool, id: &str) {
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, created_at, updated_at) \
             VALUES (?1, ?1, 'g', 'running', '{}', 'now', 'now')",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    fn fact<'a>(tree: &'a str, branch: &'a str, node: Option<&'a str>, kind: Kind) -> Fact<'a> {
        Fact {
            tree_job_id: tree,
            branch,
            node_id: node,
            kind,
            author: "daemon",
            text: "x",
            payload: None,
        }
    }

    #[test]
    fn kinds_round_trip_and_unknown_is_refused() {
        for k in Kind::ALL {
            assert_eq!(Kind::parse(k.as_str()), Some(k));
            assert_eq!(serde_json::to_value(k).unwrap(), json!(k.as_str()));
        }
        assert_eq!(Kind::parse("bogus"), None);
        assert!(Kind::Decided.is_agent());
        assert!(!Kind::Gate.is_agent());
        assert!(!Kind::Close.is_agent());
    }

    #[test]
    fn validation_names_the_limit_and_never_truncates() {
        assert_eq!(validate_agent_entry("tried", "ok"), Ok(Kind::Tried));
        let exactly = "a".repeat(TEXT_MAX);
        assert_eq!(validate_agent_entry("note", &exactly), Ok(Kind::Note));
        let too_long = "a".repeat(TEXT_MAX + 1);
        let err = validate_agent_entry("note", &too_long).unwrap_err();
        assert_eq!(
            err,
            ValidationError::TooLong {
                field: "text",
                len: TEXT_MAX + 1
            }
        );
        assert!(err.to_string().contains("300"), "{err}");
        // Counts characters, not bytes.
        let wide = "é".repeat(TEXT_MAX);
        assert_eq!(validate_agent_entry("failed", &wide), Ok(Kind::Failed));
        assert!(matches!(
            validate_agent_entry("gate", "x"),
            Err(ValidationError::NotAgentKind(Kind::Gate))
        ));
        assert!(matches!(
            validate_agent_entry("bogus", "x"),
            Err(ValidationError::UnknownKind(_))
        ));
        assert!(matches!(
            validate_agent_entry("note", "  "),
            Err(ValidationError::Empty { .. })
        ));
        assert!(validate_owner_field("purpose", &too_long).is_err());
        assert!(validate_owner_field("purpose", "fine").is_ok());
    }

    #[tokio::test]
    async fn append_assigns_seq_per_tree_and_lists_by_tree_and_branch() {
        let pool = crate::testdb::fresh_pool().await;
        job(&pool, "t1").await;
        job(&pool, "t2").await;
        let p = json!({"k": 1});
        let a = append(&pool, fact("t1", "b1", None, Kind::BranchStarted))
            .await
            .unwrap();
        let b = append(
            &pool,
            Fact {
                payload: Some(&p),
                ..fact("t1", "b2", Some("n1"), Kind::Note)
            },
        )
        .await
        .unwrap();
        let c = append(&pool, fact("t2", "b1", None, Kind::Launched))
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
    async fn the_journal_is_append_only_and_earlier_rows_never_change() {
        let pool = crate::testdb::fresh_pool().await;
        job(&pool, "t1").await;
        let first = append(&pool, fact("t1", "b", None, Kind::Launched))
            .await
            .unwrap();
        append(&pool, fact("t1", "b", None, Kind::Merge))
            .await
            .unwrap();
        let again = list_tree(&pool, "t1").await.unwrap();
        assert_eq!(again[0], first);
        assert_eq!(
            again.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![1, 2],
            "seq grows by one and is never reused"
        );
        // The API has no update or delete; a duplicate seq is refused by the schema.
        let dup = sqlx::query(
            "INSERT INTO tree_journal (tree_job_id, branch, seq, at, kind, author, text) \
             VALUES ('t1', 'b', 1, 'x', 'note', 'a', 't')",
        )
        .execute(&pool)
        .await;
        assert!(dup.is_err());
    }

    #[tokio::test]
    async fn agent_entries_stop_at_the_node_cap() {
        let pool = crate::testdb::fresh_pool().await;
        job(&pool, "t1").await;
        for _ in 0..NODE_LOG_CAP {
            append_agent(&pool, "t1", "b", "n1", "note", "x")
                .await
                .unwrap();
        }
        // A daemon fact for the node does not count toward the cap.
        append(&pool, fact("t1", "b", Some("n1"), Kind::Close))
            .await
            .unwrap();
        assert_eq!(
            count_node_agent_entries(&pool, "n1").await.unwrap(),
            NODE_LOG_CAP
        );
        let err = append_agent(&pool, "t1", "b", "n1", "tried", "x")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            AppendError::Invalid(ValidationError::CapReached)
        ));
        // Another node is unaffected, and a long text is refused, not cut.
        append_agent(&pool, "t1", "b", "n2", "tried", "x")
            .await
            .unwrap();
        let long = "a".repeat(TEXT_MAX + 1);
        assert!(
            append_agent(&pool, "t1", "b", "n2", "note", &long)
                .await
                .is_err()
        );
        assert_eq!(count_node_agent_entries(&pool, "n2").await.unwrap(), 1);
    }

    #[tokio::test]
    async fn entries_die_with_their_tree_job() {
        let pool = crate::testdb::fresh_pool().await;
        job(&pool, "t1").await;
        append(&pool, fact("t1", "b", None, Kind::Launched))
            .await
            .unwrap();
        sqlx::query("DELETE FROM tree_jobs WHERE id = 't1'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(list_tree(&pool, "t1").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_first_seen_wins_and_the_mark_never_moves_back() {
        let pool = crate::testdb::fresh_pool().await;
        assert_eq!(last_visit(&pool).await.unwrap(), None);
        let early = Utc::now() - Duration::hours(2);
        let late = Utc::now();
        assert!(mark_seen(&pool, late).await.unwrap());
        assert!(!mark_seen(&pool, early).await.unwrap());
        assert!(!mark_seen(&pool, late).await.unwrap());
        let got = last_visit(&pool).await.unwrap().unwrap();
        assert_eq!(fmt_time(got), fmt_time(late));
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM journal_last_visit")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn snapshots_save_load_and_find_by_window() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc::now();
        let (f1, t1) = (now - Duration::hours(48), now - Duration::hours(24));
        let id1 = save_snapshot(&pool, f1, t1, &json!({"trees": 1}))
            .await
            .unwrap();
        let id2 = save_snapshot(&pool, t1, now, &json!({"trees": 2}))
            .await
            .unwrap();
        let s = load_snapshot(&pool, id1).await.unwrap().unwrap();
        assert_eq!(s.body, json!({"trees": 1}));
        assert!(load_snapshot(&pool, 9999).await.unwrap().is_none());
        assert_eq!(
            find_snapshot(&pool, t1, now).await.unwrap().unwrap().id,
            id2
        );
        assert!(find_snapshot(&pool, f1, now).await.unwrap().is_none());
    }
}
