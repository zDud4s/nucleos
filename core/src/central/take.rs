//! Taking a project over on this machine ("continue elsewhere"): the holder moves here, and the
//! project's context comes with it. On a machine that never had the project it is first cloned.
//!
//! The order is the point (Ruling 9): everything that can refuse runs first and changes nothing;
//! the clone and the pull come next and leave the holder alone when they fail; the holder moves
//! LAST, as one compare-and-swap on the epoch the freshly read registry showed; then the node reads
//! its holder copy back and pulls once more. So a failure at any step before the move leaves the
//! project exactly where it was, and a retry reuses whatever already worked (a clone is kept).
//!
//! On the central itself there is no client: the pull is skipped (its tables already hold every
//! entry and file) and the move is `holder::move_to` directly.

use std::path::{Path, PathBuf};

use serde::Serialize;
use sqlx::SqlitePool;

use super::clone::{self, CloneRequest};
use super::context::pull;
use super::holder::{self, HolderView, MoveError};
use super::registry::{self, RegistryProject};
use super::role::{self, Role};
use super::sender::{Central, MoveFailure, PushError};
use super::{LINK_KEY, meta_get};
use crate::config::CentralConfig;
use crate::settings::Scope;

/// The pages one take follows to reach the head before giving up.
const MAX_PULL_ROUNDS: usize = 20;

/// What a take did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TakeReport {
    /// The holder epoch after the take.
    pub epoch: i64,
    /// Items the pulls changed in this node's database.
    pub pulled: u32,
    /// File versions of this project held as forks (concurrent edits kept apart).
    pub conflicts: u32,
    /// The project was cloned by this take.
    pub cloned: bool,
}

#[derive(Debug)]
pub enum TakeError {
    /// This node is not bound to a central (no link, or the central does not know its device).
    NotLinked,
    /// The central could not be reached, or answered something unusable. Nothing changed.
    CentralUnreachable,
    /// Someone moved the holder first; carries the current holder.
    StaleEpoch(HolderView),
    /// The central's registry has no such project.
    UnknownProject,
    /// The project has no remote, so it cannot be cloned here.
    NoRemote,
    /// Another project of the same slug is already on this machine.
    SlugTaken,
    /// No folder to clone into: none chosen, none set, no home folder.
    NoParentDir,
    /// `<parent>/<slug>` exists and is not an empty folder.
    TargetNotEmpty,
    CloneFailed(String),
    Storage(String),
}

fn storage(error: impl std::fmt::Display) -> TakeError {
    TakeError::Storage(error.to_string())
}

/// What a take reads from this machine instead of looking it up, so a test can point it away from
/// the real home folder.
pub struct TakeEnv<'a> {
    /// The machine state root (`~/.nucleos`): where a cloned project's state dir is made.
    pub machine_root: &'a Path,
    /// The home folder, for the default clone folder.
    pub home: Option<&'a Path>,
}

/// [`take_in`] on this machine.
pub async fn take(
    pool: &SqlitePool,
    central: Option<&dyn Central>,
    project_uid: &str,
    clone: Option<CloneRequest>,
) -> Result<TakeReport, TakeError> {
    let Some(machine_root) = crate::machine_config::root() else {
        return Err(TakeError::Storage(
            "this machine has no home folder to keep project state in".into(),
        ));
    };
    let home = crate::commands::home();
    let env = TakeEnv {
        machine_root: &machine_root,
        home: home.as_deref(),
    };
    take_in(pool, central, project_uid, clone, &env).await
}

/// What the pre-flight decided about the local folder.
struct Plan {
    /// The folder the project already has here, if any.
    existing: Option<PathBuf>,
    /// Where to clone when there is none.
    parent: Option<PathBuf>,
}

/// Takes `project_uid` here. `central` is `None` exactly on the central itself.
pub async fn take_in(
    pool: &SqlitePool,
    central: Option<&dyn Central>,
    project_uid: &str,
    request: Option<CloneRequest>,
    env: &TakeEnv<'_>,
) -> Result<TakeReport, TakeError> {
    let on_central = role::get(pool).await.map_err(storage)? == Role::Central;
    // The central has no client: whatever was handed in, it reads its own tables.
    let central = if on_central { None } else { central };
    if !on_central
        && (central.is_none() || meta_get(pool, LINK_KEY).await.map_err(storage)?.is_none())
    {
        return Err(TakeError::NotLinked);
    }
    let own = crate::machine_id::get_or_create(pool)
        .await
        .map_err(storage)?;

    // 1. Pre-flight: nothing below this block changes anything until the plan is made.
    let project = current_project(pool, central, on_central, project_uid).await?;
    let holder = project
        .holder
        .clone()
        .ok_or(TakeError::CentralUnreachable)?;
    let plan = plan(pool, &own, &project, request.as_ref(), env).await?;

    // 2. Clone, when the project has no folder here.
    let mut cloned = false;
    if plan.existing.is_none() {
        let parent = plan.parent.as_deref().ok_or(TakeError::NoParentDir)?;
        let remote = project.remote.as_deref().ok_or(TakeError::NoRemote)?;
        clone::clone_project_in(pool, env.machine_root, remote, &project.slug, parent).await?;
        cloned = true;
    }
    let fallback = crate::project::state::dir(env.machine_root, &project.slug);

    // 3. Pull to the head and settle the local files. The holder has not moved.
    let mut pulled = 0;
    if let Some(central) = central {
        pulled += pull_to_head(pool, central, project_uid).await?;
    }
    settle(pool, &project.slug, fallback.as_deref()).await;

    // 4. Move the holder, last.
    let epoch = if holder.machine_id == own {
        holder.epoch
    } else {
        move_holder(pool, central, project_uid, &own, holder.epoch).await?
    };

    // 5. Read the holder back and pull once more; a failure here no longer undoes the take.
    if let Some(central) = central {
        if let Ok(view) = central.registry().await {
            let now = chrono::Utc::now().to_rfc3339();
            if let Err(error) = registry::store_copy(pool, &view, &now).await {
                tracing::warn!(%error, "storing the registry after a take failed");
            }
        }
        match pull_to_head(pool, central, project_uid).await {
            Ok(count) => pulled += count,
            Err(error) => tracing::warn!(?error, "the final pull of a take failed"),
        }
        settle(pool, &project.slug, fallback.as_deref()).await;
    }
    Ok(TakeReport {
        epoch,
        pulled,
        conflicts: conflicts_of(pool, &project.slug).await,
        cloned,
    })
}

/// The registry entry of `project_uid`, refreshed from the central first when it can be reached (a
/// stale epoch would only make the move fail), else the stored copy.
async fn current_project(
    pool: &SqlitePool,
    central: Option<&dyn Central>,
    on_central: bool,
    project_uid: &str,
) -> Result<RegistryProject, TakeError> {
    let view = match central {
        None if on_central => registry::snapshot(pool).await.map_err(storage)?,
        Some(central) => {
            match central.registry().await {
                Ok(fresh) => {
                    let now = chrono::Utc::now().to_rfc3339();
                    registry::store_copy(pool, &fresh, &now)
                        .await
                        .map_err(storage)?;
                }
                Err(PushError::Refused(400 | 403)) => return Err(TakeError::NotLinked),
                // Unreachable: the stored copy stands, and the pull or the move says so.
                Err(_) => {}
            }
            registry::read_copy(pool).await.map_err(storage)?
        }
        None => return Err(TakeError::NotLinked),
    };
    view.projects
        .into_iter()
        .find(|project| project.project_uid == project_uid)
        .ok_or(TakeError::UnknownProject)
}

/// The refusals that need no side effect: the slug is this project (or free), and a clone has
/// somewhere to go.
async fn plan(
    pool: &SqlitePool,
    own: &str,
    project: &RegistryProject,
    request: Option<&CloneRequest>,
    env: &TakeEnv<'_>,
) -> Result<Plan, TakeError> {
    let row: Option<Option<String>> =
        sqlx::query_scalar("SELECT project_root FROM autopilot_state WHERE project_id = ?")
            .bind(&project.slug)
            .fetch_optional(pool)
            .await
            .map_err(storage)?;
    if let Some(root) = row {
        let root = root.filter(|root| !root.is_empty());
        let local_remote = match &root {
            Some(root) => super::origin::roster_origin(root).await,
            None => None,
        };
        let same = project
            .machines
            .iter()
            .any(|machine| machine.machine_id == own)
            || matches!(
                (&project.remote, &local_remote),
                (Some(a), Some(b)) if clone::same_remote(a, b)
            );
        if !same {
            return Err(TakeError::SlugTaken);
        }
        if let Some(root) = root.map(PathBuf::from).filter(|root| root.is_dir()) {
            return Ok(Plan {
                existing: Some(root),
                parent: None,
            });
        }
    }
    let setting = crate::settings::get::<CentralConfig>(&Scope::Machine);
    let chosen = request.and_then(|request| request.parent_dir.as_deref());
    let parent = clone::resolve_parent(chosen, &setting.clone_parent_dir, env.home)?;
    if project
        .remote
        .as_deref()
        .is_none_or(|r| r.trim().is_empty())
    {
        return Err(TakeError::NoRemote);
    }
    clone::target_dir(&parent, &project.slug)?;
    Ok(Plan {
        existing: None,
        parent: Some(parent),
    })
}

/// Pulls pages until the cursor reaches the head; returns the items applied.
async fn pull_to_head(
    pool: &SqlitePool,
    central: &dyn Central,
    project_uid: &str,
) -> Result<u32, TakeError> {
    let mut applied = 0;
    for _ in 0..MAX_PULL_ROUNDS {
        let report =
            pull::pull_pages(pool, central, project_uid)
                .await
                .map_err(|error| match error {
                    PushError::Refused(403) => TakeError::NotLinked,
                    _ => TakeError::CentralUnreachable,
                })?;
        applied += report.applied;
        if !report.behind {
            return Ok(applied);
        }
    }
    Err(TakeError::CentralUnreachable)
}

/// `view::ensure` and `files::materialize` for the project's folder; failures are logged.
async fn settle(pool: &SqlitePool, slug: &str, fallback: Option<&Path>) {
    if let Err(error) = pull::settle_slug(pool, slug, fallback).await {
        tracing::warn!(%error, slug, "settling the local context failed");
    }
}

/// Names this machine the holder; returns the new epoch.
async fn move_holder(
    pool: &SqlitePool,
    central: Option<&dyn Central>,
    project_uid: &str,
    own: &str,
    expected_epoch: i64,
) -> Result<i64, TakeError> {
    let Some(central) = central else {
        // The central itself: the epoch to compare with is its own row.
        let current = holder::central_holder(pool, project_uid)
            .await
            .map_err(storage)?
            .ok_or(TakeError::UnknownProject)?;
        return match holder::move_to(pool, project_uid, own, current.epoch).await {
            Ok(view) => Ok(view.epoch),
            Err(MoveError::StaleEpoch(view)) => Err(TakeError::StaleEpoch(view)),
            Err(MoveError::UnknownProject) => Err(TakeError::UnknownProject),
            Err(MoveError::Storage(error)) => Err(storage(error)),
            Err(other) => Err(TakeError::Storage(format!("{other:?}"))),
        };
    };
    match central.move_holder(project_uid, own, expected_epoch).await {
        Ok(view) => Ok(view.epoch),
        Err(MoveFailure::Stale(view)) => Err(TakeError::StaleEpoch(view)),
        Err(MoveFailure::Failed(PushError::Refused(400 | 403))) => Err(TakeError::NotLinked),
        Err(MoveFailure::Failed(_)) => Err(TakeError::CentralUnreachable),
    }
}

async fn conflicts_of(pool: &SqlitePool, slug: &str) -> u32 {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM context_files WHERE project_id = ? AND fork = 1")
            .bind(slug)
            .fetch_one(pool)
            .await
            .unwrap_or(0);
    u32::try_from(count).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests;
