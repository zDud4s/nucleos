//! The one lift a tree or resolver run has over `self-governing-file` (#483): it may write a skill
//! or agent file the owner approved on a ticket bound to the run or its tree. Everything else, and
//! every lookup error, leaves the refusal standing.

use super::*;
use crate::task_claims::{HolderKind, Status, approved_paths, store};

/// The caller has established that the call is a `pending_approval` of class `self-governing-file`
/// in a run that cannot wait. `Some` is the allow; `None` keeps the refusal.
pub(super) async fn allow(
    state: &AppState,
    payload: &PreToolUsePayload,
    run_id: i64,
    cwd: Option<&str>,
    project_id: Option<&str>,
) -> Option<Decision> {
    if !matches!(payload.tool_name.as_str(), "Write" | "Edit" | "MultiEdit") {
        return None;
    }
    let file_path = payload.tool_input.get("file_path")?.as_str()?;
    let target = classifier::approvable_target(file_path, Path::new(cwd?))?;
    let ticket = match approving_ticket(&state.pool, run_id, project_id?, &target).await {
        Ok(ticket) => ticket?,
        Err(error) => {
            tracing::warn!(run_id, %error, "approved-ticket lookup failed: refusing the write");
            return None;
        }
    };
    tracing::info!(
        run_id,
        tool = %payload.tool_name,
        action_class = "self-governing-file",
        ticket,
        path = %target,
        "pretooluse-decision: an owner-approved ticket covers this write"
    );
    let _ = crate::feed::append(
        &state.pool,
        None,
        "action_authorized",
        &format!(
            "authorized {} of {target} for run {run_id}: approved on ticket #{ticket}",
            payload.tool_name
        ),
        Some(run_id),
        Some(&crate::feed::run_subject(&state.pool, run_id).await),
    )
    .await;
    Some(Decision {
        decision: "allow".to_owned(),
        reason: format!("the owner approved {target} on ticket #{ticket}"),
    })
}

/// The live ticket that both lists `target` as approved and is bound to the run or its tree.
async fn approving_ticket(
    pool: &sqlx::SqlitePool,
    run_id: i64,
    project_id: &str,
    target: &str,
) -> Result<Option<i64>, Box<dyn std::error::Error + Send + Sync>> {
    let listed: Vec<i64> = approved_paths::of_project(pool, project_id)
        .await?
        .into_iter()
        .filter(|(_, path)| classifier::same_approved_path(path, target))
        .map(|(ticket, _)| ticket)
        .collect();
    if listed.is_empty() {
        return Ok(None);
    }

    let job: Option<Option<String>> =
        sqlx::query_scalar("SELECT CAST(job_id AS TEXT) FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_optional(pool)
            .await?;
    let mut holders = vec![(HolderKind::Run, run_id.to_string())];
    holders.extend(job.flatten().map(|job| (HolderKind::Job, job)));
    let mut named = std::collections::BTreeSet::new();
    for tree_id in trees_of(pool, run_id, project_id).await? {
        if let Some(tree) = crate::tree_job::store::load(pool, &tree_id).await?
            && tree.project_id.as_deref() == Some(project_id)
        {
            named.extend(crate::tree_job::tickets_named(&tree.goal));
            holders.push((HolderKind::Job, tree_id));
        }
    }

    let live = store::list_live(pool, project_id, chrono::Utc::now()).await?;
    Ok(live
        .into_iter()
        .filter(|row| listed.contains(&row.id) && row.status != Status::Probing)
        .find(|row| {
            named.contains(&row.id)
                || row.holder().is_some_and(|holder| {
                    holders
                        .iter()
                        .any(|(kind, id)| *kind == holder.kind && *id == holder.id)
                })
        })
        .map(|row| row.id))
}

/// The tree the run is a node of, and, for a conflict resolver, the tree of the branch whose merge
/// it resolves (the newest one that has that branch).
async fn trees_of(
    pool: &sqlx::SqlitePool,
    run_id: i64,
    project_id: &str,
) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
    let own: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT COALESCE(n.tree_job_id, t.id) FROM work_nodes n
           LEFT JOIN tree_jobs t ON t.root_node_id = n.id
          WHERE n.run_id = ?",
    )
    .bind(run_id.to_string())
    .fetch_all(pool)
    .await?;
    let mut trees: Vec<String> = own.into_iter().flatten().collect();

    let merges: Vec<(String, String)> = sqlx::query_as(
        "SELECT op, args FROM vcs_requests WHERE resolution_run_id = ? AND project_id = ?",
    )
    .bind(run_id)
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    for (op, args) in merges {
        let crate::execution::vcs::Op::Merge { source, .. } =
            crate::execution::vcs::Op::from_stored(&op, &args)?
        else {
            continue;
        };
        let source = source.as_str();
        let candidates: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM tree_jobs
              WHERE project_id = ? AND (feature_branch = ? OR instr(manifest, ?) > 0)
              ORDER BY created_at DESC, id DESC",
        )
        .bind(project_id)
        .bind(source)
        .bind(source)
        .fetch_all(pool)
        .await?;
        for id in candidates {
            let Some(tree) = crate::tree_job::store::load(pool, &id).await? else {
                continue;
            };
            let has_branch = tree.feature_branch.as_deref() == Some(source)
                || tree
                    .manifest
                    .branches
                    .values()
                    .any(|branch| branch.git_branch.as_deref() == Some(source));
            if has_branch {
                trees.push(id);
                break;
            }
        }
    }
    Ok(trees)
}

/// The live ticket among `listed` that is bound to the run or its tree: held by the run, by its
/// job or by a tree it belongs to, or named in that tree's goal. A ticket still being probed never
/// counts. Used by the leaf's sibling merge (`own_merge`). It repeats the binding rule of the
/// approved-write lookup above on purpose: kept apart, the two do not edit the same lines.
pub(super) async fn bound_ticket(
    pool: &sqlx::SqlitePool,
    run_id: i64,
    project_id: &str,
    listed: &[i64],
) -> Result<Option<i64>, Box<dyn std::error::Error + Send + Sync>> {
    if listed.is_empty() {
        return Ok(None);
    }

    let job: Option<Option<String>> =
        sqlx::query_scalar("SELECT CAST(job_id AS TEXT) FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_optional(pool)
            .await?;
    let mut holders = vec![(HolderKind::Run, run_id.to_string())];
    holders.extend(job.flatten().map(|job| (HolderKind::Job, job)));
    let mut named = std::collections::BTreeSet::new();
    for tree_id in trees_of(pool, run_id, project_id).await? {
        if let Some(tree) = crate::tree_job::store::load(pool, &tree_id).await?
            && tree.project_id.as_deref() == Some(project_id)
        {
            named.extend(crate::tree_job::tickets_named(&tree.goal));
            holders.push((HolderKind::Job, tree_id));
        }
    }

    let live = store::list_live(pool, project_id, chrono::Utc::now()).await?;
    Ok(live
        .into_iter()
        .filter(|row| listed.contains(&row.id) && row.status != Status::Probing)
        .find(|row| {
            named.contains(&row.id)
                || row.holder().is_some_and(|holder| {
                    holders
                        .iter()
                        .any(|(kind, id)| *kind == holder.kind && *id == holder.id)
                })
        })
        .map(|row| row.id))
}
