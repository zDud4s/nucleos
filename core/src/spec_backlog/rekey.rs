//! Temporary compatibility with the legacy `.ai/specs` layout: the re-key that moves a spec row,
//! and everything keyed by its id, to the `<state_dir>/specs/` id once the file is there.
//!
//! The spec id is a hash of the stored path and SQLite has no sha256, so this cannot be an SQL
//! migration. It runs at the start of every scan, in one transaction, and moves nothing twice.

use std::collections::HashSet;

use chrono::Utc;
use serde_json::json;
use sqlx::{Sqlite, SqlitePool, Transaction};

use super::scan::{ScanError, ScanRoots, resolve_stored_path};
use crate::task_claims::{keys, machine, report_gate};

pub(super) const LEGACY_SPECS_PREFIX: &str = ".ai/specs/";
pub(super) const STATE_SPECS_PREFIX: &str = "<state_dir>/specs/";
const LEGACY_CLAIM_PREFIX: &str = "spec-item:.ai/specs/";
const UNRESOLVED_CLAIM_STATUSES: [&str; 3] = ["probing", "open", "claimed"];

/// One spec the re-key could not move without merging blindly.
struct Conflict {
    name: String,
    why: &'static str,
}

/// Moves every legacy `.ai/specs/X` row of the project whose `<state_dir>/specs/X` exists to the
/// new id and path, together with its criteria, deps (both sides), questions, extraction runs,
/// finish cancellation and `spec-item:` claims. An existing new-path row with nothing of its own is
/// replaced; one with children or state stops the re-key of that spec and opens an incident, as
/// does a claim whose new key another unresolved claim already holds. A legacy claim left behind
/// by an earlier pass, whose spec already lives only at the new path, is moved the same way.
pub(super) async fn rekey_legacy_specs(
    pool: &SqlitePool,
    project_id: Option<&str>,
    roots: &ScanRoots,
) -> Result<(), ScanError> {
    if roots.state_dir.is_none() {
        return Ok(());
    }
    // Read through the pool before the transaction opens: the test pool has a single connection,
    // which the transaction then holds.
    let mut candidates = Vec::new();
    for spec in super::store::list_specs_by_project(pool, project_id).await? {
        let Some(name) = spec.path.strip_prefix(LEGACY_SPECS_PREFIX) else {
            continue;
        };
        let new_path = format!("{STATE_SPECS_PREFIX}{name}");
        if resolve_stored_path(roots, &new_path).is_some_and(|path| path.is_file()) {
            candidates.push((spec.id.clone(), name.to_owned()));
        }
    }
    let legacy_claims: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM task_claims \
         WHERE project_id = ? AND task_key LIKE 'spec-item:.ai/specs/%'",
    )
    .bind(project_id)
    .fetch_one(pool)
    .await?;
    if candidates.is_empty() && legacy_claims == 0 {
        return Ok(());
    }

    let mut conflicts = Vec::new();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    // Names moved by this pass; their claims were handled with the row.
    let mut moved = HashSet::new();
    for (old_id, name) in candidates {
        if rekey_spec(&mut tx, project_id, &old_id, &name, &mut conflicts).await? {
            moved.insert(name);
        }
    }
    // Claims carry a NOT NULL project, so a project-less scan has none to move.
    if let Some(project) = project_id {
        rekey_left_behind_claims(&mut tx, project, &moved, &mut conflicts).await?;
    }
    tx.commit().await?;

    for conflict in conflicts {
        record_incident(pool, project_id, &conflict).await?;
    }
    Ok(())
}

/// Moves one spec row and what hangs from it; `false` when it stays where it is.
async fn rekey_spec(
    tx: &mut Transaction<'_, Sqlite>,
    project_id: Option<&str>,
    old_id: &str,
    name: &str,
    conflicts: &mut Vec<Conflict>,
) -> Result<bool, ScanError> {
    let new_path = format!("{STATE_SPECS_PREFIX}{name}");
    // Re-checked under the write lock: an overlapping scan may already have moved this row, and
    // deleting the "taken" new-path row would then delete the moved spec itself.
    let still_legacy: Option<String> =
        sqlx::query_scalar("SELECT id FROM specs WHERE id = ? AND path = ?")
            .bind(old_id)
            .bind(format!("{LEGACY_SPECS_PREFIX}{name}"))
            .fetch_optional(&mut **tx)
            .await?;
    if still_legacy.is_none() {
        return Ok(false);
    }
    let new_id = super::model::spec_id(project_id, &new_path);
    let taken: Option<String> = sqlx::query_scalar("SELECT id FROM specs WHERE id = ?")
        .bind(&new_id)
        .fetch_optional(&mut **tx)
        .await?;
    if taken.is_some() {
        // Children, or a state of its own: moved past discovery, tied to a tree, or landed.
        let in_use: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM spec_criteria WHERE spec_id = ?1) \
             OR EXISTS (SELECT 1 FROM spec_deps WHERE spec_id = ?1 OR depends_on = ?1) \
             OR EXISTS (SELECT 1 FROM spec_questions WHERE spec_id = ?1) \
             OR EXISTS (SELECT 1 FROM spec_extraction_runs WHERE spec_id = ?1) \
             OR EXISTS (SELECT 1 FROM spec_finish_cancels WHERE spec_id = ?1) \
             OR EXISTS (SELECT 1 FROM specs WHERE id = ?1 AND (status != 'discovered' \
                OR status_reason IS NOT NULL OR tree_id IS NOT NULL OR tree_launched != 0 \
                OR landed_at IS NOT NULL))",
        )
        .bind(&new_id)
        .fetch_one(&mut **tx)
        .await?;
        if in_use {
            conflicts.push(Conflict {
                name: name.to_owned(),
                why: "the state_dir row already has children or a state of its own",
            });
            return Ok(false);
        }
        sqlx::query("DELETE FROM specs WHERE id = ?")
            .bind(&new_id)
            .execute(&mut **tx)
            .await?;
    }

    sqlx::query("UPDATE specs SET id = ?, path = ? WHERE id = ?")
        .bind(&new_id)
        .bind(&new_path)
        .bind(old_id)
        .execute(&mut **tx)
        .await?;
    for statement in [
        "UPDATE spec_criteria SET spec_id = ? WHERE spec_id = ?",
        "UPDATE spec_questions SET spec_id = ? WHERE spec_id = ?",
        "UPDATE spec_extraction_runs SET spec_id = ? WHERE spec_id = ?",
        "UPDATE spec_finish_cancels SET spec_id = ? WHERE spec_id = ?",
        "UPDATE spec_deps SET spec_id = ? WHERE spec_id = ?",
        "UPDATE spec_deps SET depends_on = ? WHERE depends_on = ?",
    ] {
        sqlx::query(statement)
            .bind(&new_id)
            .bind(old_id)
            .execute(&mut **tx)
            .await?;
    }
    if let Some(project) = project_id {
        rekey_spec_claims(tx, project, name, conflicts).await?;
    }
    Ok(true)
}

/// Claims an earlier pass left behind: the spec row already lives at the state-dir path and no
/// legacy row remains, yet a `spec-item:.ai/specs/X#…` claim still exists.
async fn rekey_left_behind_claims(
    tx: &mut Transaction<'_, Sqlite>,
    project: &str,
    moved: &HashSet<String>,
    conflicts: &mut Vec<Conflict>,
) -> Result<(), ScanError> {
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT task_key FROM task_claims \
         WHERE project_id = ? AND task_key LIKE 'spec-item:.ai/specs/%'",
    )
    .bind(project)
    .fetch_all(&mut **tx)
    .await?;
    let mut names: Vec<&str> = keys
        .iter()
        .filter_map(|key| key.strip_prefix(LEGACY_CLAIM_PREFIX))
        .filter_map(|rest| rest.rsplit_once('#').map(|(name, _)| name))
        .filter(|name| !moved.contains(*name))
        .collect();
    names.sort_unstable();
    names.dedup();
    for name in names {
        let only_new: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM specs WHERE project_id = ?1 AND path = ?2) \
             AND NOT EXISTS (SELECT 1 FROM specs WHERE project_id = ?1 AND path = ?3)",
        )
        .bind(project)
        .bind(format!("{STATE_SPECS_PREFIX}{name}"))
        .bind(format!("{LEGACY_SPECS_PREFIX}{name}"))
        .fetch_one(&mut **tx)
        .await?;
        if only_new {
            rekey_spec_claims(tx, project, name, conflicts).await?;
        }
    }
    Ok(())
}

/// Moves the project's `spec-item:.ai/specs/<name>#…` claims to the state-dir key. An unresolved
/// claim stays, as a conflict, when another unresolved claim already holds its new key.
async fn rekey_spec_claims(
    tx: &mut Transaction<'_, Sqlite>,
    project: &str,
    name: &str,
    conflicts: &mut Vec<Conflict>,
) -> Result<(), ScanError> {
    let claims: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id, task_key, status FROM task_claims \
         WHERE project_id = ? AND task_key LIKE 'spec-item:.ai/specs/%'",
    )
    .bind(project)
    .fetch_all(&mut **tx)
    .await?;
    let own_prefix = format!("{LEGACY_CLAIM_PREFIX}{name}#");
    for (claim_id, task_key, status) in claims {
        let Some(item) = task_key.strip_prefix(own_prefix.as_str()) else {
            continue;
        };
        let new_key = format!("spec-item:{STATE_SPECS_PREFIX}{name}#{item}");
        if UNRESOLVED_CLAIM_STATUSES.contains(&status.as_str()) {
            let holder: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM task_claims WHERE project_id = ? AND task_key = ? \
                 AND status IN ('probing', 'open', 'claimed') AND id != ?",
            )
            .bind(project)
            .bind(&new_key)
            .bind(claim_id)
            .fetch_optional(&mut **tx)
            .await?;
            if holder.is_some() {
                conflicts.push(Conflict {
                    name: name.to_owned(),
                    why: "an unresolved claim already holds the new spec-item key",
                });
                continue;
            }
        }
        sqlx::query("UPDATE task_claims SET task_key = ? WHERE id = ?")
            .bind(&new_key)
            .bind(claim_id)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// Opens the incident of a spec the re-key left alone. One live ticket per spec: the same `sig`
/// on a later scan adds no report.
async fn record_incident(
    pool: &SqlitePool,
    project_id: Option<&str>,
    conflict: &Conflict,
) -> Result<(), ScanError> {
    let legacy = format!("{LEGACY_SPECS_PREFIX}{}", conflict.name);
    let new = format!("{STATE_SPECS_PREFIX}{}", conflict.name);
    tracing::warn!(%legacy, %new, why = conflict.why, "spec re-key stopped");
    // A ticket needs a project, and a `topic:` key has no path in it, so no root plays a part.
    let key = keys::normalize(
        &format!("topic:spec-rekey-{}", conflict.name),
        std::path::Path::new(""),
    );
    let (Some(project), Ok(key)) = (project_id, key) else {
        return Ok(());
    };
    let sig = report_gate::sig_of(&[&legacy, conflict.why]);
    machine::open_machine_ticket(
        pool,
        project,
        key,
        format!(
            "spec re-key stopped for {legacy}: {}; merge it with {new} by hand",
            conflict.why
        ),
        json!({ "legacy": legacy, "new": new, "why": conflict.why, "sig": sig }),
        Vec::new(),
        Utc::now(),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
#[path = "rekey_tests.rs"]
mod tests;
