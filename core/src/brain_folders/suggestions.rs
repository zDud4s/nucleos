//! Folder suggestions (spec section 8): for an item in the Inbox, the folder where most of its
//! accepted theme's other members already are. A suggestion moves nothing; only the owner's accept
//! writes `folder_id`. The theme tables are read through `themes`, note rows through `notes`.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Serialize;
use sqlx::{SqliteConnection, SqlitePool};

use super::{
    EVENT_SUGGESTION_DISMISSED, FolderError, ItemKind, ItemRef, Who, items, move_item_in, now,
    record_event, tree,
};

/// The share of a theme's filed members the suggested folder must hold.
const MIN_SHARE: f64 = 0.5;
/// How many of them must be in it.
const MIN_MEMBERS: usize = 2;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Suggestion {
    pub item_kind: String,
    pub item_id: i64,
    pub folder_id: i64,
    pub theme_id: Option<i64>,
    pub score: f64,
    pub created_at: String,
}

type Row = (String, i64, i64, Option<i64>, f64, String);

fn from_row((item_kind, item_id, folder_id, theme_id, score, created_at): Row) -> Suggestion {
    Suggestion {
        item_kind,
        item_id,
        folder_id,
        theme_id,
        score,
        created_at,
    }
}

/// What a theme proposes: the one folder holding the most filed members, when it holds enough of
/// them. Two folders sharing the lead propose nothing.
fn leading_folder(filed: impl Iterator<Item = i64>) -> Option<(i64, f64)> {
    let mut counts: BTreeMap<i64, usize> = BTreeMap::new();
    for folder in filed {
        *counts.entry(folder).or_default() += 1;
    }
    let total: usize = counts.values().sum();
    let best = counts.values().copied().max()?;
    let mut leaders = counts.iter().filter(|(_, n)| **n == best);
    let (folder, _) = leaders.next()?;
    if leaders.next().is_some() || best < MIN_MEMBERS {
        return None;
    }
    let share = best as f64 / total as f64;
    (share >= MIN_SHARE).then_some((*folder, share))
}

/// The best proposal across themes. `folder` is `None` once two folders share the top score.
#[derive(Clone, Copy)]
struct Best {
    folder: Option<i64>,
    theme_id: i64,
    score: f64,
}

/// Rebuilds the suggestions from the accepted themes. A stale one (folder deleted, item moved,
/// theme refused) is gone afterwards; an unchanged suggestion keeps its `created_at`.
pub async fn recompute(pool: &SqlitePool) -> Result<(), FolderError> {
    let groups = crate::themes::accepted_groups(pool).await?;
    let mut tx = crate::storage::begin_write(pool).await?;
    let conn = &mut *tx;
    let inbox = tree::inbox_id(conn).await?;
    let dismissed: HashSet<(String, i64, i64)> = sqlx::query_as(
        "SELECT item_kind, item_id, folder_id FROM brain_folder_events
          WHERE kind = ? AND item_kind IS NOT NULL AND item_id IS NOT NULL
            AND folder_id IS NOT NULL",
    )
    .bind(EVENT_SUGGESTION_DISMISSED)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let folders: HashSet<i64> = sqlx::query_scalar("SELECT id FROM brain_folders")
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect();

    let mut proposals: HashMap<(&'static str, i64), Best> = HashMap::new();
    for (theme_id, members) in groups {
        let mut filed: Vec<i64> = Vec::with_capacity(members.len());
        let mut unfiled: Vec<ItemRef> = Vec::new();
        for (item, eligible) in members {
            // A missing item neither votes nor gets a suggestion.
            let Some(stored) = items::item_folder(conn, item).await? else {
                continue;
            };
            match stored.filter(|id| *id != inbox && folders.contains(id)) {
                Some(folder) => filed.push(folder),
                None if eligible => unfiled.push(item),
                None => {}
            }
        }
        // An unfiled item casts no vote, so "the other members" are the same for each of them.
        let Some((folder, score)) = leading_folder(filed.into_iter()) else {
            continue;
        };
        for item in unfiled {
            let kind = item.kind.as_str();
            if dismissed.contains(&(kind.to_string(), item.id, folder)) {
                continue;
            }
            let new = Best {
                folder: Some(folder),
                theme_id,
                score,
            };
            proposals
                .entry((kind, item.id))
                .and_modify(|best| {
                    if score > best.score {
                        *best = new;
                    } else if score == best.score && best.folder != Some(folder) {
                        best.folder = None;
                    }
                })
                .or_insert(new);
        }
    }

    let previous: HashMap<(String, i64, i64), String> = sqlx::query_as::<_, Row>(
        "SELECT item_kind, item_id, folder_id, theme_id, score, created_at
           FROM brain_folder_suggestions",
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|row| ((row.0, row.1, row.2), row.5))
    .collect();
    sqlx::query("DELETE FROM brain_folder_suggestions")
        .execute(&mut *conn)
        .await?;
    let at = now();
    for ((kind, id), best) in proposals {
        let Some(folder) = best.folder else {
            continue;
        };
        let created_at = previous.get(&(kind.to_string(), id, folder)).unwrap_or(&at);
        sqlx::query(
            "INSERT INTO brain_folder_suggestions
                    (item_kind, item_id, folder_id, theme_id, score, created_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(kind)
        .bind(id)
        .bind(folder)
        .bind(best.theme_id)
        .bind(best.score)
        .bind(created_at)
        .execute(&mut *conn)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Whether a stored suggestion still applies: the folder exists and the item is still in the Inbox.
async fn is_current(
    conn: &mut SqliteConnection,
    item: ItemRef,
    folder_id: i64,
) -> Result<bool, FolderError> {
    let inbox = tree::inbox_id(conn).await?;
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM brain_folders WHERE id = ?")
        .bind(folder_id)
        .fetch_optional(&mut *conn)
        .await?;
    let stored = items::item_folder(conn, item).await?;
    Ok(exists.is_some() && stored.is_some_and(|folder| folder.is_none_or(|id| id == inbox)))
}

/// The suggestions that still apply, best score first. Stale rows wait for the next
/// [`recompute`] and are left out here.
pub async fn list(pool: &SqlitePool) -> Result<Vec<Suggestion>, FolderError> {
    let mut conn = pool.acquire().await?;
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT item_kind, item_id, folder_id, theme_id, score, created_at
           FROM brain_folder_suggestions ORDER BY score DESC, item_kind, item_id",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for suggestion in rows.into_iter().map(from_row) {
        let Some(kind) = ItemKind::parse(&suggestion.item_kind) else {
            continue;
        };
        let item = ItemRef {
            kind,
            id: suggestion.item_id,
        };
        if is_current(&mut conn, item, suggestion.folder_id).await? {
            out.push(suggestion);
        }
    }
    Ok(out)
}

/// The item's suggested folder, removing the suggestion. `not_found` when it has none.
async fn take(conn: &mut SqliteConnection, item: ItemRef) -> Result<i64, FolderError> {
    let folder: Option<i64> = sqlx::query_scalar(
        "DELETE FROM brain_folder_suggestions WHERE item_kind = ? AND item_id = ?
         RETURNING folder_id",
    )
    .bind(item.kind.as_str())
    .bind(item.id)
    .fetch_optional(conn)
    .await?;
    folder.ok_or_else(|| no_suggestion(item))
}

fn no_suggestion(item: ItemRef) -> FolderError {
    FolderError::not_found(format!("suggestion for {} {}", item.kind.as_str(), item.id))
}

/// The owner takes the suggestion: the item moves (one `item_move` event by the owner) and the
/// suggestion goes. A stale one is `not_found`, so it never undoes a later move.
pub async fn accept(pool: &SqlitePool, item: ItemRef) -> Result<(), FolderError> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let folder = take(&mut tx, item).await?;
    if !is_current(&mut tx, item, folder).await? {
        return Err(no_suggestion(item));
    }
    move_item_in(&mut tx, &Who::Owner, item, folder).await?;
    tx.commit().await?;
    Ok(())
}

/// The owner refuses the suggestion: it goes, and the folder is never suggested for this item
/// again.
pub async fn dismiss(pool: &SqlitePool, item: ItemRef) -> Result<(), FolderError> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let folder = take(&mut tx, item).await?;
    record_event(
        &mut tx,
        &Who::Owner,
        EVENT_SUGGESTION_DISMISSED,
        Some(folder),
        Some(item),
        serde_json::json!({}),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}
