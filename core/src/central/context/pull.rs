//! The pull side of the shared context: a node asks the central for what it logged after the
//! node's cursor (`context_cursor`, migration 0337), applies it, and then makes the local project
//! match (`view::ensure`, `files::materialize`). `page` is the central's side of the same wire.
//!
//! A pulled item never enters the outbox (R-J): entries go through `insert_remote_in` and file
//! versions through `files::insert_pulled`, neither of which queues, so nothing echoes back. An
//! item this machine pushed itself is skipped, except that a file version of its own gets the
//! `central_seq` and `fork` the central gave it (an UPDATE of the pending row).

use std::path::Path;

use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};

use super::entries::{Entry, EntryKind, InsertOutcome, insert_remote_in};
use super::files::{self, CONTEXT_FILE_KIND, FileVersion, MAX_FILE_BYTES, sha256_hex};
use super::paths::safe_rel_path;
use super::{lessons, view};
use crate::central::outbox::CONTEXT_ENTRY_KIND;
use crate::central::registry;
use crate::central::role::{self, Role};
use crate::central::sender::{Central, PushError};

/// The most items one page carries.
pub const MAX_PAGE_ITEMS: u32 = 200;
/// The most payload bytes one page carries (a single larger item still travels alone).
pub const MAX_PAGE_BYTES: usize = 1 << 20;
/// The most pages one pull follows before it reports `behind` and leaves the rest to the next tick.
const MAX_PAGES_PER_PULL: usize = 50;

/// One logged item as a node receives it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextItem {
    pub central_seq: i64,
    pub kind: String,
    pub item_id: String,
    pub origin_machine_id: String,
    pub slug: String,
    pub remote: Option<String>,
    pub fork: bool,
    pub payload: serde_json::Value,
}

/// One page of a project's log, oldest first, and the project's newest `central_seq`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextPage {
    pub items: Vec<ContextItem>,
    pub head: i64,
}

/// What one `pull_project` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PullReport {
    /// Items that changed this node's database.
    pub applied: u32,
    /// The project's newest `central_seq` the central reported.
    pub head: i64,
    /// The cursor is still below `head` (the page budget ran out).
    pub behind: bool,
}

/// The central's side: the items of `project_uid` after `after`, at most `limit` (and at most
/// [`MAX_PAGE_ITEMS`]) and [`MAX_PAGE_BYTES`] of payload (the first item always goes), with the
/// project's head. A caller that has pulled everything gets no items and the same head.
pub async fn page(
    pool: &SqlitePool,
    project_uid: &str,
    after: i64,
    limit: u32,
) -> sqlx::Result<ContextPage> {
    let head: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(central_seq), 0) FROM context_log WHERE project_uid = ?",
    )
    .bind(project_uid)
    .fetch_one(pool)
    .await?;
    let rows: Vec<(i64, String, String, String, String, i64)> = sqlx::query_as(
        "SELECT central_seq, kind, item_id, origin_machine_id, payload, fork FROM context_log \
         WHERE project_uid = ? AND central_seq > ? ORDER BY central_seq LIMIT ?",
    )
    .bind(project_uid)
    .bind(after)
    .bind(i64::from(limit.clamp(1, MAX_PAGE_ITEMS)))
    .fetch_all(pool)
    .await?;
    let mut items = Vec::with_capacity(rows.len());
    let mut bytes = 0usize;
    for (central_seq, kind, item_id, origin_machine_id, payload, fork) in rows {
        if !items.is_empty() && bytes + payload.len() > MAX_PAGE_BYTES {
            break;
        }
        bytes += payload.len();
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap_or_default();
        items.push(ContextItem {
            central_seq,
            kind,
            item_id,
            origin_machine_id,
            slug: payload["slug"].as_str().unwrap_or_default().to_owned(),
            remote: payload["remote"].as_str().map(str::to_owned),
            fork: fork != 0,
            payload,
        });
    }
    Ok(ContextPage { items, head })
}

fn storage(error: sqlx::Error) -> PushError {
    tracing::warn!(%error, "pulling the project context hit a storage error");
    PushError::Refused(500)
}

/// The project uids this node follows: the ones in its registry copy that match a local project,
/// and the ones it holds.
pub async fn followed(pool: &SqlitePool) -> sqlx::Result<Vec<String>> {
    let own = crate::machine_id::get_or_create(pool).await?;
    sqlx::query_scalar(
        "SELECT project_uid FROM registry_copy \
         WHERE slug IN (SELECT project_id FROM autopilot_state) \
         UNION SELECT project_uid FROM holder_copy WHERE machine_id = ? \
         ORDER BY project_uid",
    )
    .bind(own)
    .fetch_all(pool)
    .await
}

async fn cursor_of(pool: &SqlitePool, project_uid: &str) -> sqlx::Result<i64> {
    let after: Option<i64> =
        sqlx::query_scalar("SELECT after_seq FROM context_cursor WHERE project_uid = ?")
            .bind(project_uid)
            .fetch_optional(pool)
            .await?;
    Ok(after.unwrap_or(0))
}

/// Pulls every page of `project_uid` after the node's cursor and applies them, then settles the
/// local project (ensure the generated files, materialize the replicated ones). The local part
/// runs even when the central cannot be reached, so a hand edit is imported on every tick.
pub async fn pull_project(
    pool: &SqlitePool,
    central: &dyn Central,
    project_uid: &str,
) -> Result<PullReport, PushError> {
    let pulled = pull_pages(pool, central, project_uid).await;
    sync_local(pool, project_uid).await;
    pulled
}

/// The pages only: no local settling. `take` uses it to pull before and after moving the holder.
pub(crate) async fn pull_pages(
    pool: &SqlitePool,
    central: &dyn Central,
    project_uid: &str,
) -> Result<PullReport, PushError> {
    let own = crate::machine_id::get_or_create(pool)
        .await
        .map_err(storage)?;
    let mut cursor = cursor_of(pool, project_uid).await.map_err(storage)?;
    let mut applied = 0u32;
    let mut head = cursor;
    for _ in 0..MAX_PAGES_PER_PULL {
        let page = central.context(project_uid, cursor, MAX_PAGE_ITEMS).await?;
        head = page.head;
        if page.head < cursor {
            // A restored or rolled-back central restarts its sequence lower: the stored cursor would
            // skip everything. Start from the beginning; applying is idempotent.
            sqlx::query("DELETE FROM context_cursor WHERE project_uid = ?")
                .bind(project_uid)
                .execute(pool)
                .await
                .map_err(storage)?;
            cursor = 0;
            continue;
        }
        let Some(last) = page.items.last().map(|i| i.central_seq) else {
            break;
        };
        if last <= cursor {
            break;
        }
        let mut tx = pool.begin().await.map_err(storage)?;
        for item in page.items.iter().filter(|i| i.central_seq > cursor) {
            if apply_item(&mut tx, &own, item).await.map_err(storage)? {
                applied += 1;
            }
        }
        sqlx::query(
            "INSERT INTO context_cursor (project_uid, after_seq, pulled_at) VALUES (?, ?, ?) \
             ON CONFLICT (project_uid) DO UPDATE SET \
                 after_seq = MAX(after_seq, excluded.after_seq), pulled_at = excluded.pulled_at",
        )
        .bind(project_uid)
        .bind(last)
        .bind(files::now_rfc3339())
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
        tx.commit().await.map_err(storage)?;
        cursor = last;
    }
    if applied > 0 {
        // A pulled lesson is searchable by meaning as soon as it is embedded.
        crate::embed::nudge();
    }
    Ok(PullReport {
        applied,
        head,
        behind: head > cursor,
    })
}

/// Applies one item in the caller's transaction. `true` when it changed the database.
async fn apply_item(
    conn: &mut SqliteConnection,
    own: &str,
    item: &ContextItem,
) -> sqlx::Result<bool> {
    let own_origin = item.origin_machine_id == own;
    match item.kind.as_str() {
        CONTEXT_ENTRY_KIND => {
            if own_origin {
                return Ok(false);
            }
            let Some(entry) = entry_of(item) else {
                tracing::warn!(item = %item.item_id, "a pulled entry is malformed and was skipped");
                return Ok(false);
            };
            Ok(insert_remote_in(conn, &entry, None).await? == InsertOutcome::New)
        }
        CONTEXT_FILE_KIND => {
            let Some(version) = version_of(item) else {
                tracing::warn!(item = %item.item_id, "a pulled file version was refused");
                return Ok(false);
            };
            if own_origin
                && files::stamp_pending(conn, &item.item_id, item.central_seq, item.fork).await?
            {
                return Ok(true);
            }
            files::insert_pulled(conn, &version, item.central_seq, item.fork).await
        }
        lessons::LESSON_KIND => {
            lessons::apply(
                conn,
                own,
                &item.slug,
                &item.origin_machine_id,
                &item.payload,
            )
            .await
        }
        // A kind a newer central logs: the cursor moves past it.
        _ => Ok(false),
    }
}

fn entry_of(item: &ContextItem) -> Option<Entry> {
    let p = &item.payload;
    let supersedes = p["supersedes"]
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    Some(Entry {
        entry_id: p["entry_id"]
            .as_str()
            .filter(|id| *id == item.item_id)?
            .to_owned(),
        project_id: item.slug.clone(),
        kind: EntryKind::parse(p["kind"].as_str()?)?,
        origin_machine_id: item.origin_machine_id.clone(),
        topic: p["topic"].as_str()?.to_owned(),
        body: p["body"].as_str()?.to_owned(),
        supersedes,
        created_at: p["created_at"].as_str()?.to_owned(),
    })
}

/// The version a `context_file` item carries: the path goes through `safe_rel_path` (a refused or
/// oversize one is dropped), the sha is recomputed from the content.
fn version_of(item: &ContextItem) -> Option<FileVersion> {
    let p = &item.payload;
    let content = p["content"]
        .as_str()
        .filter(|c| c.len() <= MAX_FILE_BYTES)?;
    let rel_path = safe_rel_path(p["rel_path"].as_str()?).ok()?;
    Some(FileVersion {
        version_id: p["version_id"]
            .as_str()
            .filter(|id| *id == item.item_id)?
            .to_owned(),
        project_id: item.slug.clone(),
        rel_path,
        sha256: sha256_hex(content),
        content: content.to_owned(),
        origin_machine_id: item.origin_machine_id.clone(),
        parent_version_id: p["parent_version_id"].as_str().map(str::to_owned),
        created_at: p["created_at"].as_str()?.to_owned(),
    })
}

/// Makes the local project of `project_uid` match what is stored: settles pending duplicates of the
/// head (R-N), then `view::ensure` and `files::materialize`. A project with no local folder (not
/// cloned yet) only has its database filled; failures are logged, never raised.
async fn sync_local(pool: &SqlitePool, project_uid: &str) {
    if let Err(error) = sync_local_inner(pool, project_uid).await {
        tracing::warn!(%error, project_uid, "settling the local context failed");
    }
}

async fn sync_local_inner(pool: &SqlitePool, project_uid: &str) -> Result<(), String> {
    let slug: Option<String> =
        sqlx::query_scalar("SELECT slug FROM registry_copy WHERE project_uid = ?")
            .bind(project_uid)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
    let Some(slug) = slug else {
        return Ok(());
    };
    settle_slug(pool, &slug, None).await
}

/// Settles the local project `slug`: pending duplicates, then `view::ensure` and
/// `files::materialize` into its state dir. The state dir is the workflow pointer's, else
/// `fallback_state_dir` (a project cloned a moment ago has no pointer yet). No folder: nothing.
pub(crate) async fn settle_slug(
    pool: &SqlitePool,
    slug: &str,
    fallback_state_dir: Option<&Path>,
) -> Result<(), String> {
    let mut conn = pool.acquire().await.map_err(|e| e.to_string())?;
    files::settle_pending_duplicates(&mut conn, slug)
        .await
        .map_err(|e| e.to_string())?;
    drop(conn);
    let root: Option<Option<String>> =
        sqlx::query_scalar("SELECT project_root FROM autopilot_state WHERE project_id = ?")
            .bind(slug)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
    let Some(root) = root.flatten().filter(|r| !r.is_empty()) else {
        return Ok(());
    };
    let Some(state_dir) = crate::agents::prefix::state_dir_for(Path::new(&root))
        .or_else(|| fallback_state_dir.map(Path::to_path_buf))
    else {
        return Ok(());
    };
    view::ensure(pool, slug, &state_dir)
        .await
        .map_err(|e| format!("{e:?}"))?;
    files::materialize(pool, slug, &state_dir)
        .await
        .map_err(|e| format!("{e:?}"))?;
    Ok(())
}

/// The same step on the central, which has no client: its own files are versioned into its log, and
/// what the nodes pushed becomes files, memory and lessons here.
pub async fn central_step(pool: &SqlitePool) {
    if let Err(error) = files::scan_all(pool).await {
        tracing::warn!(?error, "scanning the state dirs failed");
    }
    settle_central(pool).await;
}

async fn settle_central(pool: &SqlitePool) {
    let slugs: Vec<String> =
        match sqlx::query_scalar("SELECT project_id FROM autopilot_state ORDER BY project_id")
            .fetch_all(pool)
            .await
        {
            Ok(slugs) => slugs,
            Err(error) => {
                tracing::warn!(%error, "reading the local projects failed");
                return;
            }
        };
    for slug in slugs {
        if let Err(error) = settle_slug(pool, &slug, None).await {
            tracing::warn!(%error, slug, "settling the local context failed");
        }
        let consumed = match registry::uid_for_local_project(pool, &slug).await {
            Ok(Some(uid)) => lessons::consume(pool, &slug, &uid).await.map(|_| ()),
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        if let Err(error) = consumed {
            tracing::warn!(%error, slug, "reading the shared lessons failed");
        }
    }
    if let Err(error) = lessons::publish(pool).await {
        tracing::warn!(%error, "publishing the confirmed lessons failed");
    }
}

/// The sender's whole context step, once per tick: version what changed on disk (`scan_all`, so the
/// outbox holds it before the push), pull every followed project and settle each local project.
/// Nothing here fails the tick. The pull stops at the first unreachable answer so a down central
/// costs one request, not one per project.
pub async fn context_step(pool: &SqlitePool, central: &dyn Central) {
    if let Err(error) = files::scan_all(pool).await {
        tracing::warn!(?error, "scanning the state dirs failed");
    }
    if matches!(role::get(pool).await, Ok(Role::Central)) {
        settle_central(pool).await;
        return;
    }
    if let Err(error) = lessons::rewind_once(pool).await {
        tracing::warn!(%error, "reading the shared lessons from the start failed");
    }
    if let Err(error) = lessons::publish(pool).await {
        tracing::warn!(%error, "publishing the confirmed lessons failed");
    }
    let uids = match followed(pool).await {
        Ok(uids) => uids,
        Err(error) => {
            tracing::warn!(%error, "reading the followed projects failed");
            return;
        }
    };
    let mut reachable = true;
    for uid in uids {
        if reachable {
            if let Err(PushError::Unreachable) = pull_project(pool, central, &uid).await {
                reachable = false;
            }
        } else {
            sync_local(pool, &uid).await;
        }
    }
}

#[cfg(test)]
mod tests;
