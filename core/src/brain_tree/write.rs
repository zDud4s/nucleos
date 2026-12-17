//! What an agent writes to the brain tree (spec "brain em árvore", B1, B1b, B2, B7):
//! [`write`] and [`move_lesson`].
//!
//! - [`write`] only ever proposes: a `proposed` lesson with `source = 'agent'`, through the same
//!   door as the distiller (`knowledge::propose_in_with`), so it is an open proposal and counts
//!   toward the same work-in-progress limit. It is not read by `for_columns` or `recall` until the
//!   owner approves it, and the owner can change its folder at that moment. The folder the agent
//!   names is kept only when it exists, is not the `Projects` container and the owner opened it to
//!   agents; otherwise the lesson is filed in the Inbox. It never makes a note.
//! - [`move_lesson`] moves one live lesson to another folder: only `folder_id` changes (B2).
//!   Notes and folders are `forbidden`.
//!
//! Every write leaves a `brain_folder_events` row with `who = 'agent:<id>'` (B7).

use serde::Serialize;
use sqlx::{SqliteConnection, SqlitePool};

use super::{LIVE, Target, resolve};
use crate::brain_folders::{
    FolderError, FolderErrorCode, ItemKind, ItemRef, MAX_TEXT_CHARS, PROJECTS_NAME, Who,
    effective_agent_visible, file_proposed_in, inbox_id, item_path, move_item_in,
    resolve_folder_path,
};
use crate::distill::scrub;
use crate::knowledge::{Declaration, Kind, Provenance, Scope, propose_in_with};
use crate::wip::{global_wip_limit, open_proposals_term, queue_full, wip_limit};

/// Longest title of a lesson an agent proposes, in characters.
pub const MAX_TITLE_CHARS: usize = 200;
/// `knowledge.source` of what an agent proposes.
pub const SOURCE_AGENT: &str = "agent";

/// What [`write`] answers.
#[derive(Debug, Clone, Serialize)]
pub struct Written {
    /// Where the lesson sits; the owner sees it there once they approve.
    pub path: String,
    /// Always `proposed`: nothing is filed until the owner approves.
    pub status: &'static str,
    /// Whether the folder the agent named was kept (`false`: it went to the Inbox).
    pub folder_kept: bool,
}

/// What [`move_lesson`] answers.
#[derive(Debug, Clone, Serialize)]
pub struct Moved {
    /// The new canonical path.
    pub path: String,
}

/// Whether a lesson may be filed in `folder_id` by an agent.
async fn lesson_folder(conn: &mut SqliteConnection, folder_id: i64) -> Result<bool, FolderError> {
    let row: Option<(String, Option<i64>)> =
        sqlx::query_as("SELECT name, parent_id FROM brain_folders WHERE id = ?")
            .bind(folder_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((name, parent)) = row else {
        return Ok(false);
    };
    if parent.is_none() && name == PROJECTS_NAME {
        return Ok(false);
    }
    effective_agent_visible(conn, folder_id).await
}

/// Refuses when the review queue the new proposal would join is full: the project's own, or, with
/// no project, the pending proposals that have none, against the global limit. Counted inside the
/// write transaction, so two writes cannot both take the last place.
async fn room_in_queue(
    conn: &mut SqliteConnection,
    limit: Option<i64>,
    project: Option<&str>,
) -> Result<(), FolderError> {
    let open: i64 = match project {
        Some(id) => {
            sqlx::query_scalar(concat!("SELECT ", open_proposals_term!("?1")))
                .bind(id)
                .fetch_one(&mut *conn)
                .await?
        }
        // The same kinds are excluded as in `wip`'s term, which cannot match a NULL project.
        None => {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM proposals
                 WHERE project_id IS NULL AND status = 'pending'
                   AND kind <> 'skipped-item' AND kind <> 'fleet-exclusion'
                   AND kind <> 'refused-action'",
            )
            .fetch_one(&mut *conn)
            .await?
        }
    };
    if queue_full(open, limit) {
        return Err(FolderError::forbidden(format!(
            "queue_full: {open} proposals already wait for the owner (limit {})",
            limit.unwrap_or_default()
        )));
    }
    Ok(())
}

/// Proposes one lesson on behalf of `who`. `path` is the folder it should go to; `project` limits
/// its scope to one project (the default is the machine).
///
/// Errors: `too_large` for a body over [`MAX_TEXT_CHARS`], `invalid_name` for an empty title,
/// `too_long` for a title over [`MAX_TITLE_CHARS`], `forbidden` with a detail starting
/// `queue_full` when the pending-proposals limit is reached.
pub async fn write(
    pool: &SqlitePool,
    who: &Who,
    path: &str,
    title: &str,
    body: &str,
    project: Option<&str>,
) -> Result<Written, FolderError> {
    if body.chars().count() > MAX_TEXT_CHARS {
        return Err(FolderError::new(
            FolderErrorCode::TooLarge,
            format!("a lesson body is at most {MAX_TEXT_CHARS} characters"),
        ));
    }
    let title = scrub(title.trim());
    let body = scrub(body.trim());
    if title.is_empty() || body.is_empty() {
        return Err(FolderError::new(
            FolderErrorCode::InvalidName,
            "a lesson needs a title and a body",
        ));
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err(FolderError::new(
            FolderErrorCode::TooLong,
            format!("a title is at most {MAX_TITLE_CHARS} characters"),
        ));
    }
    let project = project.map(str::trim).filter(|id| !id.is_empty());
    let scope = match project {
        Some(id) => Scope::Project(id.to_string()),
        None => Scope::Machine,
    };

    // Read before the write transaction: these go through the pool.
    let limit = match project {
        Some(id) => wip_limit(pool, id).await?,
        None => global_wip_limit(pool).await?,
    };
    let mut tx = crate::storage::begin_write(pool).await?;
    room_in_queue(&mut tx, limit, project).await?;
    let asked = path.trim_matches('/');
    let proposed = if asked.is_empty() {
        None
    } else {
        match resolve_folder_path(&mut tx, asked).await {
            Ok(id) if lesson_folder(&mut tx, id).await? => Some(id),
            _ => None,
        }
    };
    let folder_id = match proposed {
        Some(id) => id,
        None => inbox_id(&mut tx).await?,
    };

    let provenance = Provenance {
        source: Some(SOURCE_AGENT),
        scope: Some(scope),
        ..Provenance::default()
    };
    let (lesson_id, proposal_id) = propose_in_with(
        &mut tx,
        Declaration {
            project_id: project,
            origin_run_id: None,
            kind: Kind::Memory,
            title: &title,
            body: &body,
            reasoning: "Proposed by an agent through brain_write",
            supersedes: None,
        },
        &provenance,
    )
    .await
    .map_err(|e| FolderError::new(FolderErrorCode::Internal, e.to_string()))?;

    file_proposed_in(&mut tx, who, lesson_id, folder_id).await?;
    // The approval request carries the folder the owner will see and may change.
    let folder_path = crate::brain_folders::folder_path(&mut tx, folder_id).await?;
    sqlx::query(
        "UPDATE proposals SET tool_input = json_set(tool_input, '$.proposed_folder', ?,
                                                    '$.source', ?) WHERE id = ?",
    )
    .bind(&folder_path)
    .bind(SOURCE_AGENT)
    .bind(proposal_id)
    .execute(&mut *tx)
    .await?;
    let item = ItemRef {
        kind: ItemKind::Lesson,
        id: lesson_id,
    };
    let path = item_path(&mut tx, item).await?;
    tx.commit().await?;
    crate::embed::nudge();
    nucleos_base::wake::bump(nucleos_base::wake::Topic::Proposals);
    Ok(Written {
        path,
        status: "proposed",
        folder_kept: proposed.is_some(),
    })
}

/// Moves the live lesson at `from` into the folder `to`, on behalf of `who`. Only `folder_id`
/// changes; what a prompt receives does not (B2).
///
/// Errors: `forbidden` for a note, a folder, or a folder the owner has not opened to agents;
/// `not_found` for a lesson that is not live; `invalid_path` for a path that names no item.
pub async fn move_lesson(
    pool: &SqlitePool,
    who: &Who,
    from: &str,
    to: &str,
) -> Result<Moved, FolderError> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let from = from.trim_matches('/');
    let item = match resolve(&mut tx, from).await? {
        Target::Item(item) if item.kind == ItemKind::Lesson => item,
        Target::Item(_) => {
            return Err(FolderError::forbidden(
                "an agent cannot move the owner's notes",
            ));
        }
        Target::Top | Target::Folder(_) => {
            return Err(FolderError::forbidden("an agent cannot move folders"));
        }
    };
    let live: Option<i64> =
        sqlx::query_scalar("SELECT id FROM knowledge WHERE id = ? AND status = ?")
            .bind(item.id)
            .bind(LIVE)
            .fetch_optional(&mut *tx)
            .await?;
    if live.is_none() {
        return Err(FolderError::not_found(format!("lesson {}", item.id)));
    }
    let target = resolve_folder_path(&mut tx, to.trim_matches('/')).await?;
    if !lesson_folder(&mut tx, target).await? {
        return Err(super::hidden());
    }
    move_item_in(
        &mut tx,
        who,
        ItemRef {
            kind: ItemKind::Lesson,
            id: item.id,
        },
        target,
    )
    .await?;
    let path = item_path(
        &mut tx,
        ItemRef {
            kind: ItemKind::Lesson,
            id: item.id,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Moved { path })
}
