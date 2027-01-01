//! Shared lessons: the confirmed project lessons of the second brain, carried to every machine of
//! the project over the same outbox, log and cursor as the entries and files.
//!
//! What leaves is decided by `knowledge::shareable` (a person's or an exam's confirmation is the
//! gate, never the distiller's word). `publish` compares it with `shared_lessons` on every step, so
//! no knowledge writer has to know that sharing exists: a newly confirmed lesson is published, one
//! that is no longer in force is withdrawn. Publishing does not need the holder: what somebody
//! learned is worth having whoever runs the project now.
//!
//! Only the machine that published a share changes it. A receiver may end its own copy; that is a
//! local choice, it is not sent, and later states of the share do not undo it.

use std::collections::HashSet;

use serde_json::{Value, json};
use sqlx::{SqliteConnection, SqlitePool};

use super::entries::new_entry_id;
use super::files::now_rfc3339;
use super::{log, quality};
use crate::central::role::{self, Role};
use crate::central::{LINK_KEY, meta_get, outbox, registry};
use crate::governance::redact::redact_secrets;
use crate::knowledge::{self, SharedText};

/// The outbox and log kind of a shared lesson; its outbox source id is the share id.
pub const LESSON_KIND: &str = "context_lesson";

/// Longest title and body that travel, in characters.
const MAX_TITLE: usize = 300;
const MAX_BODY: usize = 8_000;

const ACTIVE: &str = "active";
const WITHDRAWN: &str = "withdrawn";

/// One state of a share, as it travels.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Share {
    share_id: String,
    rev: i64,
    active: bool,
    text: SharedText,
}

impl Share {
    fn state(&self) -> &'static str {
        if self.active { ACTIVE } else { WITHDRAWN }
    }

    /// One log item per state of the share: the log is append-only and its ids are unique.
    fn item_id(&self) -> String {
        format!("{}:{}", self.share_id, self.rev)
    }

    /// The wire form. A withdrawal carries no text.
    fn to_json(&self, slug: &str, remote: Option<&str>) -> Value {
        let text = |s: &str| {
            if self.active {
                s.to_owned()
            } else {
                String::new()
            }
        };
        json!({
            "share_id": self.share_id,
            "rev": self.rev,
            "state": self.state(),
            "slug": slug,
            "remote": remote.map(registry::normalize_remote),
            "layer": self.text.layer,
            "kind": self.text.kind,
            "title": text(&self.text.title),
            "body": text(&self.text.body),
            "fingerprint": self.text.fingerprint.as_deref().filter(|_| self.active),
        })
    }

    /// `None` when a field is missing or unknown, or the text could not be held here.
    fn from_json(p: &Value) -> Option<Share> {
        let field = |name: &str| p[name].as_str().map(str::to_owned);
        let share = Share {
            share_id: field("share_id").filter(|id| !id.is_empty() && !id.contains(':'))?,
            rev: p["rev"].as_i64().filter(|rev| *rev > 0)?,
            active: match p["state"].as_str()? {
                ACTIVE => true,
                WITHDRAWN => false,
                _ => return None,
            },
            text: SharedText {
                layer: field("layer")?,
                kind: field("kind")?,
                title: field("title")?,
                body: field("body")?,
                fingerprint: field("fingerprint"),
            },
        };
        (!share.active || knowledge::is_valid_shared(&share.text)).then_some(share)
    }
}

/// Why a lesson stays on its machine, or `None` when it may travel. Checked on the way out and
/// again on the way in.
fn held_back(text: &SharedText) -> Option<&'static str> {
    let all = format!("{}\n{}", text.title, text.body);
    if redact_secrets(&all) != all {
        Some("secret detected in a lesson")
    } else if quality::names_a_home(&all) {
        Some("the lesson names a home folder")
    } else if text.title.chars().count() > MAX_TITLE || text.body.chars().count() > MAX_BODY {
        Some("the lesson is too long to share")
    } else {
        None
    }
}

/// Records that a lesson was held back and why, never its text.
async fn quarantine(
    conn: &mut SqliteConnection,
    item_id: &str,
    project_id: &str,
    machine: &str,
    reason: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT OR IGNORE INTO context_quarantine \
         (item_id, project_id, kind, source, reason, created_at) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(item_id)
    .bind(project_id)
    .bind(LESSON_KIND)
    .bind(machine)
    .bind(reason)
    .bind(now_rfc3339())
    .execute(conn)
    .await?;
    Ok(())
}

async fn store(
    conn: &mut SqliteConnection,
    project_id: &str,
    origin: &str,
    knowledge_id: Option<i64>,
    share: &Share,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO shared_lessons \
         (share_id, project_id, origin_machine_id, knowledge_id, rev, state, layer, kind, title, \
          body, fingerprint, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT (share_id) DO UPDATE SET knowledge_id = excluded.knowledge_id, \
             rev = excluded.rev, state = excluded.state, layer = excluded.layer, \
             kind = excluded.kind, title = excluded.title, body = excluded.body, \
             fingerprint = excluded.fingerprint, updated_at = excluded.updated_at",
    )
    .bind(&share.share_id)
    .bind(project_id)
    .bind(origin)
    .bind(knowledge_id)
    .bind(share.rev)
    .bind(share.state())
    .bind(&share.text.layer)
    .bind(&share.text.kind)
    .bind(&share.text.title)
    .bind(&share.text.body)
    .bind(&share.text.fingerprint)
    .bind(now_rfc3339())
    .execute(conn)
    .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Row {
    share_id: String,
    project_id: String,
    origin_machine_id: String,
    knowledge_id: Option<i64>,
    rev: i64,
    state: String,
    layer: String,
    kind: String,
    title: String,
    body: String,
    fingerprint: Option<String>,
}

impl Row {
    fn share(&self) -> Share {
        Share {
            share_id: self.share_id.clone(),
            rev: self.rev,
            active: self.state == ACTIVE,
            text: SharedText {
                layer: self.layer.clone(),
                kind: self.kind.clone(),
                title: self.title.clone(),
                body: self.body.clone(),
                fingerprint: self.fingerprint.clone(),
            },
        }
    }
}

const SELECT: &str = "SELECT share_id, project_id, origin_machine_id, knowledge_id, rev, state, \
                      layer, kind, title, body, fingerprint FROM shared_lessons";

async fn row_in(conn: &mut SqliteConnection, share_id: &str) -> sqlx::Result<Option<Row>> {
    // Safe: `SELECT` is a compile-time constant; caller data goes through binds.
    sqlx::query_as(sqlx::AssertSqlSafe(format!("{SELECT} WHERE share_id = ?")))
        .bind(share_id)
        .fetch_optional(conn)
        .await
}

/// The payload of one outbox row: the share's current state, so several changes made while the
/// central was away travel as the last one.
pub async fn payload(pool: &SqlitePool, share_id: &str) -> sqlx::Result<Option<Value>> {
    let mut conn = pool.acquire().await?;
    let Some(row) = row_in(&mut conn, share_id).await? else {
        return Ok(None);
    };
    let described: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT slug, remote FROM project_descriptors WHERE project_id = ?")
            .bind(&row.project_id)
            .fetch_optional(&mut *conn)
            .await?;
    let (slug, remote) = described.unwrap_or_else(|| (row.project_id.clone(), None));
    Ok(Some(row.share().to_json(&slug, remote.as_deref())))
}

/// Stores a state this machine authored and hands it on: the central writes its own log, a node
/// queues it.
async fn emit(
    pool: &SqlitePool,
    own: &str,
    uid: Option<&str>,
    project_id: &str,
    knowledge_id: i64,
    share: &Share,
) -> sqlx::Result<()> {
    let mut tx = crate::storage::begin_write(pool).await?;
    store(&mut tx, project_id, own, Some(knowledge_id), share).await?;
    match uid {
        Some(uid) => log_share(&mut tx, uid, project_id, own, share).await?,
        None => outbox::enqueue_in(&mut tx, LESSON_KIND, &share.share_id).await?,
    }
    tx.commit().await
}

async fn log_share(
    conn: &mut SqliteConnection,
    uid: &str,
    project_id: &str,
    origin: &str,
    share: &Share,
) -> sqlx::Result<()> {
    let (slug, remote) = registry::slug_and_remote(conn, uid)
        .await?
        .unwrap_or_else(|| (project_id.to_owned(), None));
    let wire = share.to_json(&slug, remote.as_deref()).to_string();
    log::log_insert(conn, uid, LESSON_KIND, &share.item_id(), origin, &wire, 0).await?;
    Ok(())
}

/// Publishes the lessons confirmed since the last step and withdraws the ones no longer in force.
/// Does nothing on a machine that belongs to no central. Returns how many states were emitted.
pub async fn publish(pool: &SqlitePool) -> sqlx::Result<u32> {
    let central = role::get(pool).await? == Role::Central;
    if !central && meta_get(pool, LINK_KEY).await?.is_none() {
        return Ok(0);
    }
    let own = crate::machine_id::get_or_create(pool).await?;
    let lessons = knowledge::shareable(pool).await?;
    // Safe: `SELECT` is a compile-time constant; caller data goes through binds.
    let mine: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{SELECT} WHERE origin_machine_id = ?"
    )))
    .bind(&own)
    .fetch_all(pool)
    .await?;
    let mut emitted = 0;
    for lesson in &lessons {
        let earlier = mine.iter().find(|r| r.knowledge_id == Some(lesson.id));
        if earlier.is_some_and(|r| r.state == ACTIVE) {
            continue;
        }
        if let Some(reason) = held_back(&lesson.text) {
            let item = format!("lesson:{}", lesson.id);
            let mut conn = pool.acquire().await?;
            quarantine(&mut conn, &item, &lesson.project_id, &own, reason).await?;
            continue;
        }
        let share = Share {
            share_id: earlier.map_or_else(
                || new_entry_id(&own, chrono::Utc::now().timestamp_millis()),
                |r| r.share_id.clone(),
            ),
            rev: earlier.map_or(1, |r| r.rev + 1),
            active: true,
            text: lesson.text.clone(),
        };
        let uid = uid_when(pool, central, &lesson.project_id).await?;
        let project = &lesson.project_id;
        emit(pool, &own, uid.as_deref(), project, lesson.id, &share).await?;
        emitted += 1;
    }
    let in_force: HashSet<i64> = lessons.iter().map(|l| l.id).collect();
    for row in mine.iter().filter(|r| r.state == ACTIVE) {
        let Some(id) = row.knowledge_id.filter(|id| !in_force.contains(id)) else {
            continue;
        };
        let share = Share {
            rev: row.rev + 1,
            active: false,
            ..row.share()
        };
        let uid = uid_when(pool, central, &row.project_id).await?;
        emit(pool, &own, uid.as_deref(), &row.project_id, id, &share).await?;
        emitted += 1;
    }
    Ok(emitted)
}

async fn uid_when(
    pool: &SqlitePool,
    central: bool,
    project_id: &str,
) -> sqlx::Result<Option<String>> {
    if central {
        registry::uid_for_local_project(pool, project_id).await
    } else {
        Ok(None)
    }
}

/// The central's ingest of a pushed share: into the log, which the nodes pull and the central's own
/// brain reads (`consume`). `false` only for a malformed item, which the node then keeps. A share
/// another machine published, and a text that may not travel, are dropped and acknowledged.
pub async fn ingest(
    conn: &mut SqliteConnection,
    project_uid: &str,
    machine: &str,
    payload: &Value,
) -> sqlx::Result<bool> {
    let Some(share) = Share::from_json(payload) else {
        return Ok(false);
    };
    let foreign: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM context_log WHERE kind = ? AND item_id >= ? || ':' AND item_id < ? || ';' \
         AND (origin_machine_id <> ? OR project_uid <> ?) LIMIT 1",
    )
    .bind(LESSON_KIND)
    .bind(&share.share_id)
    .bind(&share.share_id)
    .bind(machine)
    .bind(project_uid)
    .fetch_optional(&mut *conn)
    .await?;
    if foreign.is_some() {
        tracing::warn!(share = %share.share_id, machine, "a share of another machine was refused");
        return Ok(true);
    }
    let slug = payload["slug"].as_str().unwrap_or_default();
    if share.active
        && let Some(reason) = held_back(&share.text)
    {
        quarantine(conn, &share.item_id(), slug, machine, reason).await?;
        return Ok(true);
    }
    log_share(conn, project_uid, slug, machine, &share).await?;
    Ok(true)
}

/// Applies one logged state to the local project's brain. `true` when it changed something. A state
/// this machine authored, an older one and a malformed one are skipped.
pub async fn apply(
    conn: &mut SqliteConnection,
    own: &str,
    project_id: &str,
    origin: &str,
    payload: &Value,
) -> sqlx::Result<bool> {
    if origin == own {
        return Ok(false);
    }
    let Some(share) = Share::from_json(payload) else {
        tracing::warn!(project_id, "a shared lesson is malformed and was skipped");
        return Ok(false);
    };
    let known = row_in(conn, &share.share_id).await?;
    if known
        .as_ref()
        .is_some_and(|k| k.rev >= share.rev || k.origin_machine_id != origin)
    {
        return Ok(false);
    }
    if !share.active {
        let Some(known) = known else {
            store(conn, project_id, origin, None, &share).await?;
            return Ok(false);
        };
        store(conn, project_id, origin, known.knowledge_id, &share).await?;
        let Some(id) = known.knowledge_id else {
            return Ok(false);
        };
        // Another machine may still stand behind the same lesson.
        let backed: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM shared_lessons WHERE knowledge_id = ? AND state = 'active' LIMIT 1",
        )
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
        if backed.is_some() {
            return Ok(false);
        }
        let note = format!("withdrawn by machine {origin}");
        return knowledge::end_shared_in(conn, id, "expired", &note).await;
    }
    if let Some(reason) = held_back(&share.text) {
        quarantine(conn, &share.item_id(), project_id, origin, reason).await?;
        return Ok(false);
    }
    if let Some(known) = known.filter(|k| k.state == ACTIVE)
        && let Some(id) = known.knowledge_id
    {
        let ended_here = !knowledge::is_active_in(conn, id).await?;
        if ended_here || known.share().text == share.text {
            store(conn, project_id, origin, Some(id), &share).await?;
            return Ok(false);
        }
        knowledge::end_shared_in(conn, id, "superseded", "rewritten by its author").await?;
    }
    let id = knowledge::adopt_shared_in(conn, project_id, &share.text, origin).await?;
    store(conn, project_id, origin, Some(id), &share).await?;
    Ok(true)
}

/// The central's own reading of its log: applies the lessons the nodes pushed since the last step
/// to its local project. Nodes do the same through the pull.
pub async fn consume(pool: &SqlitePool, project_id: &str, uid: &str) -> sqlx::Result<u32> {
    let own = crate::machine_id::get_or_create(pool).await?;
    let mut tx = crate::storage::begin_write(pool).await?;
    // A cursor past the end belongs to another central's log (this machine was its node): start over.
    let after: i64 = sqlx::query_scalar(
        "SELECT after_seq FROM context_cursor WHERE project_uid = ? \
         AND after_seq <= (SELECT COALESCE(MAX(central_seq), 0) FROM context_log)",
    )
    .bind(uid)
    .fetch_optional(&mut *tx)
    .await?
    .unwrap_or(0);
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT central_seq, origin_machine_id, payload FROM context_log \
         WHERE project_uid = ? AND kind = ? AND central_seq > ? ORDER BY central_seq LIMIT 200",
    )
    .bind(uid)
    .bind(LESSON_KIND)
    .bind(after)
    .fetch_all(&mut *tx)
    .await?;
    let Some(last) = rows.last().map(|(seq, ..)| *seq) else {
        return Ok(0);
    };
    let mut applied = 0;
    for (_, origin, payload) in &rows {
        let payload: Value = serde_json::from_str(payload).unwrap_or_default();
        applied += u32::from(apply(&mut tx, &own, project_id, origin, &payload).await?);
    }
    sqlx::query(
        "INSERT INTO context_cursor (project_uid, after_seq, pulled_at) VALUES (?, ?, ?) \
         ON CONFLICT (project_uid) DO UPDATE SET \
             after_seq = excluded.after_seq, pulled_at = excluded.pulled_at",
    )
    .bind(uid)
    .bind(last)
    .bind(now_rfc3339())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    if applied > 0 {
        crate::embed::nudge();
    }
    Ok(applied)
}

/// `schema_meta` key: this machine has read the log from the start since it learned about lessons.
const REWOUND_KEY: &str = "context.lessons_rewound";

/// A node that ran an older build moved its cursor past the lessons it did not know. The first step
/// of this build reads every log again, once; applying is idempotent.
pub async fn rewind_once(pool: &SqlitePool) -> sqlx::Result<()> {
    if meta_get(pool, REWOUND_KEY).await?.is_some() {
        return Ok(());
    }
    let mut tx = crate::storage::begin_write(pool).await?;
    sqlx::query("DELETE FROM context_cursor")
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT OR IGNORE INTO schema_meta (key, value) VALUES (?, '1')")
        .bind(REWOUND_KEY)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}
