//! What happens to a correction run after it was opened: while the gate is still red, a run that is
//! gone and did not land costs one attempt and is followed by another from where it stopped, and the
//! last attempt hands the `master-red` incident back. Everything it reads is durable, so a restart
//! reconciles the same way.

use serde_json::{Value, json};

use super::correction::{
    CORRECTION_ATTEMPTS, CORRECTION_BACKOFF, PendingCorrection, after_failure, backoff_text,
    correction_tries, forget_tries, record_failure,
};
use super::*;
use crate::task_claims::{self, HolderKind, TaskRow};

/// The incident key holding `postgate_state.fix_run_id` of a correction run that landed. Other
/// readers depend on this name and on the integer value.
const LANDED_KEY: &str = "correction_landed";

/// The incident key holding `{fix_branch, branch}`: where the next correction run of that fix branch
/// starts.
const BASE_KEY: &str = "correction_base";

/// The incident key holding the culprit whose correction attempts are used up.
pub(super) const GAVE_UP_KEY: &str = "correction_gave_up_for";

/// A correction run already opened on a `fix/` branch.
#[derive(sqlx::FromRow)]
struct Opened {
    #[sqlx(flatten)]
    row: PendingCorrection,
    fix_run_id: i64,
    culprit_sha: Option<String>,
    last_green_sha: Option<String>,
    last_attempted_sha: Option<String>,
}

/// One pass over the opened correction runs.
pub(super) async fn reconcile_corrections(pool: &sqlx::SqlitePool) {
    let rows = sqlx::query_as::<_, Opened>(
        "SELECT p.project_id, a.project_root, p.target, p.revert_merge_sha, p.revert_sha, \
                p.fix_branch, p.red_groups, p.fix_run_id, p.culprit_sha, p.last_green_sha, \
                p.last_attempted_sha \
         FROM postgate_state p JOIN autopilot_state a ON a.project_id = p.project_id \
         WHERE p.fix_branch IS NOT NULL AND p.fix_run_id > 0 \
         ORDER BY p.project_id",
    )
    .fetch_all(pool)
    .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "postgate: cannot look for correction runs");
            return;
        }
    };
    for opened in rows {
        if let Err(error) = reconcile(pool, &opened).await {
            tracing::warn!(
                project = %opened.row.project_id, run_id = opened.fix_run_id, %error,
                "postgate: cannot reconcile a correction run"
            );
        }
    }
}

/// An error leaves the row as it is: what cannot be read is treated as still being worked on.
async fn reconcile(pool: &sqlx::SqlitePool, opened: &Opened) -> Result<(), String> {
    let row = &opened.row;
    let groups: Vec<String> = serde_json::from_str(&row.red_groups).unwrap_or_default();
    if groups.is_empty() {
        // No failing group is not yet green: an unmeasured result also empties the list.
        let green =
            opened.last_green_sha.is_some() && opened.last_green_sha == opened.last_attempted_sha;
        if green && correction_tries(pool, row).await.is_some() {
            forget_tries(pool, row).await;
        }
        return Ok(());
    }

    let lineage = lineage(pool, opened.fix_run_id)
        .await
        .map_err(|error| error.to_string())?;
    let ids = serde_json::to_string(&lineage).map_err(|error| error.to_string())?;
    let branches = sqlx::query_scalar::<_, String>(
        "SELECT branch FROM worktrees \
         WHERE owner_kind = 'run' AND owner_id IN (SELECT value FROM json_each(?)) \
         ORDER BY owner_id DESC",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;
    let branch_list = serde_json::to_string(&branches).map_err(|error| error.to_string())?;

    if alive(pool, &row.project_id, &ids, &branch_list)
        .await
        .map_err(|error| error.to_string())?
    {
        return Ok(());
    }

    let root = Path::new(&row.project_root);
    let deadline = Instant::now() + git_exec::OPERATION_TIMEOUT;
    let mut landed = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM vcs_requests \
         WHERE project_id = ?1 AND op = 'merge' AND status = 'succeeded' \
           AND json_extract(args, '$.target') = ?2 \
           AND (run_id IN (SELECT value FROM json_each(?3)) \
                OR json_extract(args, '$.source') IN (SELECT value FROM json_each(?4)))",
    )
    .bind(&row.project_id)
    .bind(&row.target)
    .bind(&ids)
    .bind(&branch_list)
    .fetch_one(pool)
    .await
    .map_err(|error| error.to_string())?
        > 0;
    let mut previous = None;
    for branch in &branches {
        if !git_exec::branch_exists(root, branch, deadline).await? {
            continue;
        }
        let tip = format!("refs/heads/{branch}");
        landed = landed || git_exec::is_landed(root, &tip, &row.target, deadline).await?;
        previous.get_or_insert(branch);
    }

    if landed {
        // The gate has not measured the landing yet: note it and wait for green.
        forget_tries(pool, row).await;
        let mut incident = incident_of(pool, &row.project_id, root).await?;
        return note(pool, &mut incident, json!({LANDED_KEY: opened.fix_run_id})).await;
    }

    if let Some(branch) = previous {
        let mut incident = incident_of(pool, &row.project_id, root).await?;
        let base = json!({BASE_KEY: {"fix_branch": row.fix_branch, "branch": branch}});
        note(pool, &mut incident, base).await?;
    }
    let work = previous.map_or(row.fix_branch.as_str(), String::as_str);
    let count = record_failure(pool, row).await;
    let retry = after_failure(count);
    let next = if retry {
        None
    } else {
        let sha = opened
            .culprit_sha
            .as_deref()
            .or(row.revert_merge_sha.as_deref());
        give_up_on_incident(pool, &row.project_id, root, sha).await?;
        Some(0_i64)
    };
    let done = sqlx::query(
        "UPDATE postgate_state SET fix_run_id = ?, updated_at = CURRENT_TIMESTAMP \
         WHERE project_id = ? AND fix_branch = ? AND fix_run_id = ?",
    )
    .bind(next)
    .bind(&row.project_id)
    .bind(&row.fix_branch)
    .bind(opened.fix_run_id)
    .execute(pool)
    .await
    .map_err(|error| error.to_string())?;
    if done.rows_affected() == 1 {
        let outcome = if retry {
            format!("trying again in {}", backoff_text(CORRECTION_BACKOFF))
        } else {
            "gave up".to_owned()
        };
        let _ = crate::feed::append(
            pool,
            Some(&row.project_id),
            crate::verify::postgate::POSTGATE_RED_KIND,
            &format!(
                "correction run {} ended without landing; attempt {count} of \
                 {CORRECTION_ATTEMPTS}, {outcome}; the work is on {work}",
                opened.fix_run_id
            ),
            Some(opened.fix_run_id),
            None,
        )
        .await;
    }
    Ok(())
}

/// `run_id` and every run that continued it, by hand-off or by a verify wake.
async fn lineage(pool: &sqlx::SqlitePool, run_id: i64) -> sqlx::Result<Vec<i64>> {
    sqlx::query_scalar(
        "WITH RECURSIVE lineage(id) AS ( \
           SELECT ?1 \
           UNION SELECT r.successor_run_id FROM runs r JOIN lineage l ON r.id = l.id \
                 WHERE r.successor_run_id IS NOT NULL \
           UNION SELECT w.child_run_id FROM verify_wakes w JOIN lineage l ON w.run_id = l.id \
                 WHERE w.child_run_id IS NOT NULL \
         ) SELECT id FROM lineage",
    )
    .bind(run_id)
    .fetch_all(pool)
    .await
}

/// Whether anything of the lineage can still move: a run that has not ended (running, or parked on an
/// approval), a verdict it waits for, or a merge of its work that is not over.
async fn alive(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    ids: &str,
    branches: &str,
) -> sqlx::Result<bool> {
    let terminal = serde_json::to_string(crate::execution::runs::TERMINAL_RUN_STATUSES)
        .unwrap_or_else(|_| "[]".to_owned());
    let live: i64 = sqlx::query_scalar(
        "SELECT \
           (SELECT COUNT(*) FROM runs \
             WHERE id IN (SELECT value FROM json_each(?1)) \
               AND status NOT IN (SELECT value FROM json_each(?2))) \
         + (SELECT COUNT(*) FROM verify_wakes \
             WHERE state = 'pending' AND run_id IN (SELECT value FROM json_each(?1))) \
         + (SELECT COUNT(*) FROM vcs_requests v \
             WHERE v.project_id = ?3 AND v.op = 'merge' \
               AND (v.run_id IN (SELECT value FROM json_each(?1)) \
                    OR json_extract(v.args, '$.source') IN (SELECT value FROM json_each(?4))) \
               AND (v.status IN ('awaiting_approval', 'queued', 'running', 'awaiting_gate', \
                                 'awaiting_owner') \
                    OR (v.status IN ('blocked', 'escalated') AND EXISTS ( \
                          SELECT 1 FROM runs r WHERE r.id = v.resolution_run_id \
                             AND r.status NOT IN (SELECT value FROM json_each(?2))))))",
    )
    .bind(ids)
    .bind(terminal)
    .bind(project_id)
    .bind(branches)
    .fetch_one(pool)
    .await?;
    Ok(live > 0)
}

/// The live `master-red` incident, opened from the postgate's state when there is none.
async fn incident_of(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    project_root: &Path,
) -> Result<TaskRow, String> {
    if let Some(row) = incident::live_master_red(pool, project_id).await {
        return Ok(row);
    }
    let state = verify_postgate::load(pool, project_id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "the project has no postgate state".to_owned())?;
    incident::ensure_incident(pool, project_id, project_root, &state, None).await
}

/// Merges `patch` into the incident's detail.
async fn note(pool: &sqlx::SqlitePool, row: &mut TaskRow, patch: Value) -> Result<(), String> {
    if patch
        .as_object()
        .is_some_and(|keys| keys.iter().all(|(k, v)| row.detail.get(k) == Some(v)))
    {
        return Ok(());
    }
    task_claims::store::update_detail(pool, row.id, patch, None, None, chrono::Utc::now())
        .await
        .map_err(|error| error.to_string())
}

/// The attempts on `culprit` are used up: mark the incident so the gate does not take it again, and
/// release the gate's claim so that it is `open` to anybody else.
pub(super) async fn give_up_on_incident(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    project_root: &Path,
    culprit: Option<&str>,
) -> Result<(), String> {
    let mut row = incident_of(pool, project_id, project_root).await?;
    if let Some(culprit) = culprit {
        note(pool, &mut row, json!({GAVE_UP_KEY: culprit})).await?;
    }
    if let Some(holder) = incident::holder_of(&row)
        && holder.kind == HolderKind::Postgate
    {
        let why = "the correction attempts are used up";
        task_claims::store::release(pool, row.id, &holder, why, chrono::Utc::now())
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// The branch the next correction run of `row` starts from: the previous run's, when one is recorded
/// and still exists (its commits are kept), the fix branch otherwise.
pub(super) async fn correction_base(pool: &sqlx::SqlitePool, row: &PendingCorrection) -> String {
    let incident = incident::live_master_red(pool, &row.project_id).await;
    let recorded = incident
        .as_ref()
        .and_then(|incident| incident.detail.get(BASE_KEY))
        .filter(|base| {
            base.get("fix_branch").and_then(Value::as_str) == Some(row.fix_branch.as_str())
        })
        .and_then(|base| base.get("branch"))
        .and_then(Value::as_str);
    if let Some(branch) = recorded {
        let deadline = Instant::now() + git_exec::OPERATION_TIMEOUT;
        let root = Path::new(&row.project_root);
        if matches!(
            git_exec::branch_exists(root, branch, deadline).await,
            Ok(true)
        ) {
            return branch.to_owned();
        }
    }
    row.fix_branch.clone()
}
