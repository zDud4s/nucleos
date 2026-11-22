//! Memory and decisions as an append-only log. An entry is never edited: a correction is a new
//! entry whose `supersedes` lists the ids it replaces. What no entry supersedes is "live".

use std::fmt;

use sqlx::{Row, Sqlite, SqliteConnection, SqlitePool, Transaction, sqlite::SqliteRow};

use super::log;
use crate::central::outbox::{self, CONTEXT_ENTRY_KIND};
use crate::central::role::{self, Role};
use crate::central::{LINK_KEY, payload, registry};
use crate::governance::redact::redact_secrets;

/// What an entry records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Memory,
    Decision,
}

impl EntryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            EntryKind::Memory => "memory",
            EntryKind::Decision => "decision",
        }
    }

    pub fn parse(s: &str) -> Option<EntryKind> {
        match s {
            "memory" => Some(EntryKind::Memory),
            "decision" => Some(EntryKind::Decision),
            _ => None,
        }
    }
}

/// One row of `context_entries`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub entry_id: String,
    pub project_id: String,
    pub kind: EntryKind,
    pub origin_machine_id: String,
    pub topic: String,
    pub body: String,
    pub supersedes: Vec<String>,
    pub created_at: String,
}

/// Why `append` refused.
#[derive(Debug)]
pub enum AppendError {
    EmptyBody,
    /// A memory topic or body spans more than one line.
    Multiline,
    /// A memory topic holds `[`, `]` or whitespace, so its line would not parse back.
    BadTopic,
    /// A memory entry without a topic: its line `[] fact` would not parse back either.
    EmptyTopic,
    /// The text changes under secret redaction.
    Secret,
    /// A superseded id names no entry of the project.
    UnknownSuperseded(String),
    Storage(sqlx::Error),
}

impl fmt::Display for AppendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AppendError::EmptyBody => write!(f, "the entry body is empty"),
            AppendError::Multiline => write!(f, "a memory topic and body are one line each"),
            AppendError::BadTopic => {
                write!(f, "a memory topic has no brackets or whitespace")
            }
            AppendError::EmptyTopic => write!(f, "a memory entry needs a topic"),
            AppendError::Secret => write!(f, "the entry holds something that looks like a secret"),
            AppendError::UnknownSuperseded(id) => write!(f, "no entry {id} to supersede"),
            AppendError::Storage(e) => write!(f, "storage error: {e}"),
        }
    }
}

impl std::error::Error for AppendError {}

impl From<sqlx::Error> for AppendError {
    fn from(e: sqlx::Error) -> Self {
        AppendError::Storage(e)
    }
}

/// What `insert_remote` did with an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertOutcome {
    New,
    Duplicate,
    Quarantined,
}

/// A time-ordered, globally unique id: 12 hex digits of `now_ms` then 12 random bytes in hex. Ids
/// sort by creation time (to the millisecond); `machine_id` is not part of it, the random tail is
/// what keeps two machines apart.
pub fn new_entry_id(_machine_id: &str, now_ms: i64) -> String {
    use rand::RngExt;
    let tail = rand::rng().random::<[u8; 12]>();
    let mut id = format!("{:012x}", now_ms.max(0));
    for b in tail {
        id.push_str(&format!("{b:02x}"));
    }
    id
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn changes_under_redaction(s: &str) -> bool {
    redact_secrets(s) != s
}

fn has_line_break(s: &str) -> bool {
    s.contains('\n') || s.contains('\r')
}

/// Adds one entry authored on this machine. Never edits an existing row.
pub async fn append(
    pool: &SqlitePool,
    project_id: &str,
    kind: EntryKind,
    topic: &str,
    body: &str,
    supersedes: &[String],
) -> Result<Entry, AppendError> {
    if body.trim().is_empty() {
        return Err(AppendError::EmptyBody);
    }
    if kind == EntryKind::Memory && (has_line_break(topic) || has_line_break(body)) {
        return Err(AppendError::Multiline);
    }
    if kind == EntryKind::Memory && topic.is_empty() {
        return Err(AppendError::EmptyTopic);
    }
    if kind == EntryKind::Memory
        && topic
            .chars()
            .any(|c| c == '[' || c == ']' || c.is_whitespace())
    {
        return Err(AppendError::BadTopic);
    }
    if changes_under_redaction(topic) || changes_under_redaction(body) {
        return Err(AppendError::Secret);
    }
    let key = key_for(pool, project_id).await?;
    for id in supersedes {
        let sql = format!(
            "SELECT 1 FROM context_entries WHERE entry_id = ? AND {} = ? AND kind = ?",
            key.column()
        );
        // Safe: `sql` is built only from compile-time constants; caller data goes through binds.
        let known: Option<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(key.value())
            .bind(kind.as_str())
            .fetch_optional(pool)
            .await?;
        if known.is_none() {
            return Err(AppendError::UnknownSuperseded(id.clone()));
        }
    }
    let machine = crate::machine_id::get_or_create(pool).await?;
    let entry = Entry {
        entry_id: new_entry_id(&machine, chrono::Utc::now().timestamp_millis()),
        project_id: project_id.to_owned(),
        kind,
        origin_machine_id: machine,
        topic: topic.to_owned(),
        body: body.to_owned(),
        supersedes: supersedes.to_vec(),
        created_at: now_rfc3339(),
    };
    store_local(pool, &entry).await?;
    Ok(entry)
}

/// How a project's entries are found. A node keys them by its local slug; the central by the
/// project uid, since two unrelated projects of the same slug (remote-less, on two machines) must
/// not merge there. `project_id` on a central row is display only.
enum Key {
    Project(String),
    Uid(String),
}

impl Key {
    fn column(&self) -> &'static str {
        match self {
            Key::Project(_) => "project_id",
            Key::Uid(_) => "project_uid",
        }
    }

    fn value(&self) -> &str {
        match self {
            Key::Project(v) | Key::Uid(v) => v,
        }
    }
}

/// The key a local project's entries live under: its uid on the central, its slug elsewhere.
async fn key_for(pool: &SqlitePool, project_id: &str) -> sqlx::Result<Key> {
    if role::get(pool).await? == Role::Central
        && let Some(uid) = registry::uid_for_local_project(pool, project_id).await?
    {
        let mut tx = pool.begin().await?;
        adopt_unkeyed_in(&mut tx, &uid, project_id).await?;
        tx.commit().await?;
        return Ok(Key::Uid(uid));
    }
    Ok(Key::Project(project_id.to_owned()))
}

/// `key_for` for a read: never mints a uid. A project with none yet holds only `project_id`-keyed
/// rows. One that has a uid first adopts any rows written before this machine became central.
async fn key_for_read(pool: &SqlitePool, project_id: &str) -> sqlx::Result<Key> {
    if role::get(pool).await? == Role::Central
        && let Some(uid) = registry::known_uid_for_local_project(pool, project_id).await?
    {
        let mut tx = pool.begin().await?;
        adopt_unkeyed_in(&mut tx, &uid, project_id).await?;
        tx.commit().await?;
        return Ok(Key::Uid(uid));
    }
    Ok(Key::Project(project_id.to_owned()))
}

/// Entries of `project_id` written while this machine was a node or standalone carry no
/// `project_uid` and are not in the central log, so uid-keyed reads hide them and no node pulls
/// them. Give each the uid and log it. A second call finds no unkeyed row, so it is a no-op, and
/// the log's `item_id` uniqueness covers an entry that was already logged.
async fn adopt_unkeyed_in(
    conn: &mut SqliteConnection,
    project_uid: &str,
    project_id: &str,
) -> sqlx::Result<()> {
    let sql = format!(
        "SELECT {COLUMNS} FROM context_entries e \
         WHERE e.project_id = ? AND e.project_uid IS NULL ORDER BY e.created_at, e.entry_id"
    );
    // Safe: `sql` is built only from compile-time constants; caller data goes through binds.
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(project_id)
        .fetch_all(&mut *conn)
        .await?;
    for row in &rows {
        let e = entry_of(row)?;
        sqlx::query("UPDATE context_entries SET project_uid = ? WHERE entry_id = ?")
            .bind(project_uid)
            .bind(&e.entry_id)
            .execute(&mut *conn)
            .await?;
        log_entry(conn, project_uid, &e).await?;
    }
    Ok(())
}

async fn log_entry(conn: &mut SqliteConnection, project_uid: &str, e: &Entry) -> sqlx::Result<()> {
    let (slug, remote) = registry::slug_and_remote(conn, project_uid)
        .await?
        .unwrap_or_else(|| (e.project_id.clone(), None));
    let payload = payload::entry_json(e, &slug, remote.as_deref()).to_string();
    log::log_insert(
        conn,
        project_uid,
        CONTEXT_ENTRY_KIND,
        &e.entry_id,
        &e.origin_machine_id,
        &payload,
        0,
    )
    .await?;
    Ok(())
}

/// Writes an entry authored or imported on this machine, through the path its role calls for: the
/// central appends to its own log (no outbox); a node inserts and, once linked, queues the entry.
pub(super) async fn store_local(pool: &SqlitePool, e: &Entry) -> sqlx::Result<InsertOutcome> {
    let central = role::get(pool).await? == Role::Central;
    let uid = if central {
        registry::uid_for_local_project(pool, &e.project_id).await?
    } else {
        None
    };
    let machine = crate::machine_id::get_or_create(pool).await?;
    let mut tx = pool.begin().await?;
    let outcome = match uid {
        Some(uid) => {
            adopt_unkeyed_in(&mut tx, &uid, &e.project_id).await?;
            store_on_central_in(&mut tx, &uid, e).await?
        }
        None => insert_local_in(&mut tx, e, &machine).await?,
    };
    tx.commit().await?;
    Ok(outcome)
}

/// A node's write of an entry: insert it and, when it is new, this machine's own and the node has
/// joined a central, queue it in the outbox in the same transaction. The pull path never comes
/// here (`insert_remote` queues nothing), so a pulled entry cannot echo back.
pub(crate) async fn insert_local_in(
    conn: &mut SqliteConnection,
    e: &Entry,
    local_machine: &str,
) -> sqlx::Result<InsertOutcome> {
    let outcome = insert_remote_in(conn, e, None).await?;
    if outcome == InsertOutcome::New
        && e.origin_machine_id == local_machine
        && is_linked(conn).await?
    {
        outbox::enqueue_in(conn, CONTEXT_ENTRY_KIND, &e.entry_id).await?;
    }
    Ok(outcome)
}

async fn is_linked(conn: &mut SqliteConnection) -> sqlx::Result<bool> {
    let row: Option<i64> = sqlx::query_scalar("SELECT 1 FROM schema_meta WHERE key = ?")
        .bind(LINK_KEY)
        .fetch_optional(conn)
        .await?;
    Ok(row.is_some())
}

/// The central's own write (I4): the `context_log` row and the `context_entries` row with
/// `project_uid` set, in the caller's transaction, so a rollback leaves neither. The central has
/// no outbox. The entry's `origin_machine_id` is the machine that authored it.
pub async fn append_on_central(
    tx: &mut Transaction<'_, Sqlite>,
    project_uid: &str,
    e: &Entry,
) -> sqlx::Result<()> {
    store_on_central_in(&mut **tx, project_uid, e).await?;
    Ok(())
}

/// The one writer of an entry into the central's tables, shared by its own writes, its imports and
/// `ingest::apply`. An entry that changes under redaction is quarantined and not logged, so the log
/// never holds a secret a node could pull.
pub(crate) async fn store_on_central_in(
    conn: &mut SqliteConnection,
    project_uid: &str,
    e: &Entry,
) -> sqlx::Result<InsertOutcome> {
    let outcome = insert_remote_in(conn, e, Some(project_uid)).await?;
    if outcome != InsertOutcome::Quarantined {
        log_entry(conn, project_uid, e).await?;
    }
    Ok(outcome)
}

async fn insert_row(
    conn: &mut SqliteConnection,
    e: &Entry,
    project_uid: Option<&str>,
) -> sqlx::Result<u64> {
    let supersedes = serde_json::to_string(&e.supersedes).unwrap_or_else(|_| "[]".to_owned());
    let done = sqlx::query(
        "INSERT OR IGNORE INTO context_entries \
         (entry_id, project_id, kind, origin_machine_id, topic, body, supersedes, created_at, \
          project_uid) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&e.entry_id)
    .bind(&e.project_id)
    .bind(e.kind.as_str())
    .bind(&e.origin_machine_id)
    .bind(&e.topic)
    .bind(&e.body)
    .bind(supersedes)
    .bind(&e.created_at)
    .bind(project_uid)
    .execute(conn)
    .await?;
    Ok(done.rows_affected())
}

/// Stores an entry that came from elsewhere (a pull, the central's ingest, a legacy import).
/// Idempotent by `entry_id`. An entry whose topic or body changes under redaction is not stored:
/// a `context_quarantine` row records that it was refused, without the text.
pub async fn insert_remote(pool: &SqlitePool, e: &Entry) -> sqlx::Result<InsertOutcome> {
    let mut conn = pool.acquire().await?;
    insert_remote_in(&mut conn, e, None).await
}

/// `insert_remote` on the caller's connection, with the `project_uid` the central stores it under.
pub(crate) async fn insert_remote_in(
    conn: &mut SqliteConnection,
    e: &Entry,
    project_uid: Option<&str>,
) -> sqlx::Result<InsertOutcome> {
    if changes_under_redaction(&e.topic) || changes_under_redaction(&e.body) {
        sqlx::query(
            "INSERT OR IGNORE INTO context_quarantine \
             (item_id, project_id, kind, source, reason, created_at) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&e.entry_id)
        .bind(&e.project_id)
        .bind(e.kind.as_str())
        .bind(&e.origin_machine_id)
        .bind("secret detected in topic or body")
        .bind(now_rfc3339())
        .execute(&mut *conn)
        .await?;
        return Ok(InsertOutcome::Quarantined);
    }
    Ok(if insert_row(conn, e, project_uid).await? == 0 {
        InsertOutcome::Duplicate
    } else {
        InsertOutcome::New
    })
}

const COLUMNS: &str = "e.entry_id, e.project_id, e.kind, e.origin_machine_id, e.topic, e.body, \
                       e.supersedes, e.created_at";

/// True when some entry of the same project (by `col`) lists `e.entry_id` in its `supersedes`.
fn is_superseded(col: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM context_entries s, json_each(s.supersedes) j \
         WHERE j.value = e.entry_id AND s.{col} = e.{col})"
    )
}

fn entry_of(row: &SqliteRow) -> sqlx::Result<Entry> {
    let kind: String = row.try_get("kind")?;
    let supersedes: String = row.try_get("supersedes")?;
    Ok(Entry {
        entry_id: row.try_get("entry_id")?,
        project_id: row.try_get("project_id")?,
        kind: EntryKind::parse(&kind)
            .ok_or_else(|| sqlx::Error::Decode(format!("unknown kind {kind}").into()))?,
        origin_machine_id: row.try_get("origin_machine_id")?,
        topic: row.try_get("topic")?,
        body: row.try_get("body")?,
        supersedes: serde_json::from_str(&supersedes).unwrap_or_default(),
        created_at: row.try_get("created_at")?,
    })
}

async fn list(
    pool: &SqlitePool,
    key: &Key,
    kind: EntryKind,
    superseded: bool,
) -> sqlx::Result<Vec<Entry>> {
    let not = if superseded { "" } else { "NOT " };
    let col = key.column();
    let is_superseded = is_superseded(col);
    let sql = format!(
        "SELECT {COLUMNS} FROM context_entries e \
         WHERE e.{col} = ? AND e.kind = ? AND {not}{is_superseded} \
         ORDER BY e.created_at, e.entry_id"
    );
    // Safe: `sql` is built only from compile-time constants; caller data goes through binds.
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(key.value())
        .bind(kind.as_str())
        .fetch_all(pool)
        .await?;
    rows.iter().map(entry_of).collect()
}

/// The entries no other entry supersedes, oldest first by `(created_at, entry_id)`. On the central
/// `project_id` names a local project and is resolved to its uid.
pub async fn live(
    pool: &SqlitePool,
    project_id: &str,
    kind: EntryKind,
) -> sqlx::Result<Vec<Entry>> {
    list(pool, &key_for_read(pool, project_id).await?, kind, false).await
}

/// The archive: entries some other entry supersedes, in the same order.
pub async fn superseded(
    pool: &SqlitePool,
    project_id: &str,
    kind: EntryKind,
) -> sqlx::Result<Vec<Entry>> {
    list(pool, &key_for_read(pool, project_id).await?, kind, true).await
}

/// `live` for a project named by its uid: the central's key, whether or not it has a local row.
pub async fn live_by_uid(
    pool: &SqlitePool,
    project_uid: &str,
    kind: EntryKind,
) -> sqlx::Result<Vec<Entry>> {
    list(pool, &Key::Uid(project_uid.to_owned()), kind, false).await
}

/// One entry by id, or `None`.
pub async fn get(pool: &SqlitePool, entry_id: &str) -> sqlx::Result<Option<Entry>> {
    let sql = format!("SELECT {COLUMNS} FROM context_entries e WHERE e.entry_id = ?");
    // Safe: `sql` is built only from compile-time constants; caller data goes through binds.
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(entry_id)
        .fetch_optional(pool)
        .await?;
    row.as_ref().map(entry_of).transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz";

    fn entry(id: &str, created_at: &str, supersedes: &[&str]) -> Entry {
        Entry {
            entry_id: id.to_owned(),
            project_id: "p".to_owned(),
            kind: EntryKind::Memory,
            origin_machine_id: "m-remote".to_owned(),
            topic: "topic".to_owned(),
            body: format!("body {id}"),
            supersedes: supersedes.iter().map(|s| (*s).to_owned()).collect(),
            created_at: created_at.to_owned(),
        }
    }

    async fn count(pool: &SqlitePool, table: &str) -> i64 {
        // Safe: test helper, `table` is always a literal table name.
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn append_never_edits_it_adds_a_row_with_origin_and_unique_id() {
        let pool = crate::testdb::fresh_pool().await;
        let a = append(&pool, "p", EntryKind::Memory, "t", "first", &[])
            .await
            .unwrap();
        let b = append(&pool, "p", EntryKind::Memory, "t", "second", &[])
            .await
            .unwrap();
        assert_ne!(a.entry_id, b.entry_id);
        let machine = crate::machine_id::get_or_create(&pool).await.unwrap();
        assert_eq!(a.origin_machine_id, machine);
        assert_eq!(b.origin_machine_id, machine);
        assert_eq!(count(&pool, "context_entries").await, 2);
        let rows = live(&pool, "p", EntryKind::Memory).await.unwrap();
        let first = rows.iter().find(|e| e.entry_id == a.entry_id).unwrap();
        assert_eq!(first, &a);
    }

    #[tokio::test]
    async fn a_superseding_entry_hides_the_old_one_from_live_and_lists_it_in_superseded() {
        let pool = crate::testdb::fresh_pool().await;
        let old = append(&pool, "p", EntryKind::Memory, "t", "old", &[])
            .await
            .unwrap();
        let new = append(
            &pool,
            "p",
            EntryKind::Memory,
            "t",
            "new",
            std::slice::from_ref(&old.entry_id),
        )
        .await
        .unwrap();
        let live_ids: Vec<_> = live(&pool, "p", EntryKind::Memory)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.entry_id)
            .collect();
        assert_eq!(live_ids, vec![new.entry_id.clone()]);
        let archived: Vec<_> = superseded(&pool, "p", EntryKind::Memory)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.entry_id)
            .collect();
        assert_eq!(archived, vec![old.entry_id]);
    }

    #[tokio::test]
    async fn superseding_an_unknown_id_is_refused() {
        let pool = crate::testdb::fresh_pool().await;
        let err = append(
            &pool,
            "p",
            EntryKind::Memory,
            "t",
            "b",
            &["nope".to_owned()],
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AppendError::UnknownSuperseded(id) if id == "nope"));
        assert_eq!(count(&pool, "context_entries").await, 0);
    }

    #[tokio::test]
    async fn a_body_with_a_secret_is_refused() {
        let pool = crate::testdb::fresh_pool().await;
        let err = append(
            &pool,
            "p",
            EntryKind::Memory,
            "t",
            &format!("key {TOKEN}"),
            &[],
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AppendError::Secret));
        assert_eq!(count(&pool, "context_entries").await, 0);
    }

    #[tokio::test]
    async fn a_remote_entry_with_a_secret_is_quarantined_not_inserted() {
        let pool = crate::testdb::fresh_pool().await;
        let mut e = entry("e1", "2026-11-22T10:00:00.000Z", &[]);
        e.body = format!("key {TOKEN}");
        assert_eq!(
            insert_remote(&pool, &e).await.unwrap(),
            InsertOutcome::Quarantined
        );
        assert_eq!(count(&pool, "context_entries").await, 0);
        assert_eq!(count(&pool, "context_quarantine").await, 1);
        let reason: String = sqlx::query_scalar("SELECT reason FROM context_quarantine")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(!reason.contains(TOKEN));
    }

    #[tokio::test]
    async fn a_memory_body_or_topic_with_a_newline_is_refused() {
        let pool = crate::testdb::fresh_pool().await;
        let body = append(&pool, "p", EntryKind::Memory, "t", "a\nb", &[]).await;
        assert!(matches!(body, Err(AppendError::Multiline)));
        let topic = append(&pool, "p", EntryKind::Memory, "a\r\nb", "body", &[]).await;
        assert!(matches!(topic, Err(AppendError::Multiline)));
        assert_eq!(count(&pool, "context_entries").await, 0);
    }

    #[tokio::test]
    async fn a_memory_topic_with_brackets_or_whitespace_is_refused() {
        let pool = crate::testdb::fresh_pool().await;
        for topic in ["a b", "a[b", "a]b", "a\tb", " a"] {
            let r = append(&pool, "p", EntryKind::Memory, topic, "body", &[]).await;
            assert!(matches!(r, Err(AppendError::BadTopic)), "{topic:?}");
        }
        assert_eq!(count(&pool, "context_entries").await, 0);
        append(&pool, "p", EntryKind::Memory, "storage", "body", &[])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_empty_memory_topic_is_refused() {
        let pool = crate::testdb::fresh_pool().await;
        let r = append(&pool, "p", EntryKind::Memory, "", "body", &[]).await;
        assert!(matches!(r, Err(AppendError::EmptyTopic)));
        assert_eq!(count(&pool, "context_entries").await, 0);
        // A decision has no topic, and an empty one stays legal.
        append(
            &pool,
            "p",
            EntryKind::Decision,
            "",
            "- Date: 2026-07-17",
            &[],
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn insert_remote_twice_is_idempotent() {
        let pool = crate::testdb::fresh_pool().await;
        let e = entry("e1", "2026-11-22T10:00:00.000Z", &[]);
        assert_eq!(insert_remote(&pool, &e).await.unwrap(), InsertOutcome::New);
        assert_eq!(
            insert_remote(&pool, &e).await.unwrap(),
            InsertOutcome::Duplicate
        );
        assert_eq!(count(&pool, "context_entries").await, 1);
    }

    #[test]
    fn ids_sort_by_creation_time() {
        let early = new_entry_id("m", 1_000);
        let late = new_entry_id("m", 2_000);
        assert!(early < late);
        assert_ne!(new_entry_id("m", 1_000), early);
    }

    #[tokio::test]
    async fn live_orders_by_created_at_then_entry_id() {
        let pool = crate::testdb::fresh_pool().await;
        let t = "2026-11-22T10:00:00.000Z";
        for e in [
            entry("b", t, &[]),
            entry("a", t, &[]),
            entry("c", "2026-11-22T09:00:00.000Z", &[]),
        ] {
            insert_remote(&pool, &e).await.unwrap();
        }
        let ids: Vec<_> = live(&pool, "p", EntryKind::Memory)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.entry_id)
            .collect();
        assert_eq!(ids, vec!["c", "a", "b"]);
    }

    #[tokio::test]
    async fn a_memory_entry_cannot_supersede_a_decision_id() {
        let pool = crate::testdb::fresh_pool().await;
        let decision = append(&pool, "p", EntryKind::Decision, "t", "- Date: x", &[])
            .await
            .unwrap();
        let err = append(
            &pool,
            "p",
            EntryKind::Memory,
            "t",
            "b",
            std::slice::from_ref(&decision.entry_id),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AppendError::UnknownSuperseded(_)));
    }

    #[tokio::test]
    async fn a_secret_in_the_topic_is_refused_by_append() {
        let pool = crate::testdb::fresh_pool().await;
        let err = append(&pool, "p", EntryKind::Memory, TOKEN, "body", &[])
            .await
            .unwrap_err();
        assert!(matches!(err, AppendError::Secret));
        assert_eq!(count(&pool, "context_entries").await, 0);
    }

    #[tokio::test]
    async fn a_secret_in_the_topic_is_quarantined_by_insert_remote() {
        let pool = crate::testdb::fresh_pool().await;
        let mut e = entry("e1", "2026-11-22T10:00:00.000Z", &[]);
        e.topic = TOKEN.to_owned();
        assert_eq!(
            insert_remote(&pool, &e).await.unwrap(),
            InsertOutcome::Quarantined
        );
        assert_eq!(count(&pool, "context_entries").await, 0);
        assert_eq!(count(&pool, "context_quarantine").await, 1);
    }

    #[tokio::test]
    async fn a_blank_body_is_refused_for_both_kinds() {
        let pool = crate::testdb::fresh_pool().await;
        for kind in [EntryKind::Memory, EntryKind::Decision] {
            for body in ["", "   ", "\t"] {
                let r = append(&pool, "p", kind, "t", body, &[]).await;
                assert!(
                    matches!(r, Err(AppendError::EmptyBody)),
                    "{kind:?} {body:?}"
                );
            }
        }
        assert_eq!(count(&pool, "context_entries").await, 0);
    }

    async fn as_central(pool: &SqlitePool) -> (String, String) {
        crate::central::role::set(pool, crate::central::role::Role::Central)
            .await
            .unwrap();
        let own = crate::machine_id::get_or_create(pool).await.unwrap();
        let uid = crate::central::registry::uid_for_local_project(pool, "p")
            .await
            .unwrap()
            .unwrap();
        (own, uid)
    }

    #[tokio::test]
    async fn the_centrals_own_append_lands_in_the_log_without_an_outbox_row() {
        let pool = crate::testdb::fresh_pool().await;
        let (own, uid) = as_central(&pool).await;
        let mut e = entry("e1", "2026-11-22T10:00:00.000Z", &[]);
        e.origin_machine_id = own.clone();

        let mut tx = pool.begin().await.unwrap();
        append_on_central(&mut tx, &uid, &e).await.unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(count(&pool, "context_entries").await, 0);
        assert_eq!(count(&pool, "context_log").await, 0);

        let mut tx = pool.begin().await.unwrap();
        append_on_central(&mut tx, &uid, &e).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(count(&pool, "context_entries").await, 1);
        assert_eq!(count(&pool, "context_log").await, 1);
        assert_eq!(count(&pool, "outbox").await, 0);
        let (log_uid, origin): (String, String) =
            sqlx::query_as("SELECT project_uid, origin_machine_id FROM context_log")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((log_uid, origin), (uid.clone(), own));
        let stored: Option<String> = sqlx::query_scalar("SELECT project_uid FROM context_entries")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, Some(uid));
    }

    #[tokio::test]
    async fn append_on_the_central_writes_the_log_and_never_the_outbox() {
        let pool = crate::testdb::fresh_pool().await;
        let (_, uid) = as_central(&pool).await;
        crate::central::meta_set(&pool, crate::central::LINK_KEY, "{}")
            .await
            .unwrap();
        let first = append(&pool, "p", EntryKind::Memory, "t", "old", &[])
            .await
            .unwrap();
        let second = append(
            &pool,
            "p",
            EntryKind::Memory,
            "t",
            "new",
            std::slice::from_ref(&first.entry_id),
        )
        .await
        .unwrap();
        assert_eq!(count(&pool, "context_log").await, 2);
        assert_eq!(count(&pool, "outbox").await, 0);
        let live_ids: Vec<_> = live(&pool, "p", EntryKind::Memory)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.entry_id)
            .collect();
        assert_eq!(live_ids, vec![second.entry_id]);
        assert_eq!(
            live_by_uid(&pool, &uid, EntryKind::Memory)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn entries_from_before_the_role_became_central_are_adopted_and_logged_once() {
        let pool = crate::testdb::fresh_pool().await;
        let a = append(&pool, "p", EntryKind::Memory, "t", "one", &[])
            .await
            .unwrap();
        let b = append(&pool, "p", EntryKind::Memory, "t", "two", &[])
            .await
            .unwrap();
        assert_eq!(count(&pool, "context_log").await, 0);

        let (_, uid) = as_central(&pool).await;
        let mut ids: Vec<_> = live(&pool, "p", EntryKind::Memory)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.entry_id)
            .collect();
        ids.sort();
        let mut want = vec![a.entry_id.clone(), b.entry_id.clone()];
        want.sort();
        assert_eq!(ids, want);
        assert_eq!(
            live_by_uid(&pool, &uid, EntryKind::Memory)
                .await
                .unwrap()
                .len(),
            2
        );
        assert_eq!(count(&pool, "context_log").await, 2);

        // A second read and a write on the central log nothing again.
        live(&pool, "p", EntryKind::Memory).await.unwrap();
        append(&pool, "p", EntryKind::Memory, "t", "three", &[])
            .await
            .unwrap();
        assert_eq!(count(&pool, "context_log").await, 3);
        let nulls: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM context_entries WHERE project_uid IS NULL")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(nulls, 0);
    }

    #[tokio::test]
    async fn a_read_on_the_central_leaves_the_registry_unchanged() {
        let pool = crate::testdb::fresh_pool().await;
        append(&pool, "p", EntryKind::Memory, "t", "one", &[])
            .await
            .unwrap();
        crate::central::role::set(&pool, crate::central::role::Role::Central)
            .await
            .unwrap();
        let before = count(&pool, "central_projects").await;
        let nodes = count(&pool, "central_project_nodes").await;
        let rows = live(&pool, "p", EntryKind::Memory).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            superseded(&pool, "p", EntryKind::Memory)
                .await
                .unwrap()
                .len(),
            0
        );
        assert_eq!(count(&pool, "central_projects").await, before);
        assert_eq!(count(&pool, "central_project_nodes").await, nodes);
        assert_eq!(count(&pool, "context_log").await, 0);
    }

    #[tokio::test]
    async fn an_import_on_the_central_goes_through_the_central_log() {
        let pool = crate::testdb::fresh_pool().await;
        as_central(&pool).await;
        let text = "# Memory\n\n## Entries\n\n- 2026-07-01 [core] imported fact\n";
        let machine = crate::machine_id::get_or_create(&pool).await.unwrap();
        let report =
            super::super::legacy::import_text(&pool, "p", EntryKind::Memory, text, &machine)
                .await
                .unwrap();
        assert_eq!(report.imported, 1);
        assert_eq!(count(&pool, "context_log").await, 1);
        assert_eq!(count(&pool, "outbox").await, 0);
    }
}
