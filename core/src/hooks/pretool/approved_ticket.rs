//! The one lift a tree or resolver run has over `self-governing-file` (#483): it may write a file
//! the owner approved on a ticket bound to the run or its tree, when that file is also inside the
//! paths its work node declares (a run with no declared paths needs only the approval). Every
//! other case, and every lookup error, is refused with the condition that failed.

use super::*;
use crate::task_claims::{HolderKind, Status, approved_paths, store};

mod merge_audit;

type LookupError = Box<dyn std::error::Error + Send + Sync>;

const ROUTE: &str = "/projects/{id}/tasks/{task}/approve-paths";

/// The condition that kept the lift from applying.
enum Failed {
    NeverApprovable,
    NoApprovedTicket(String),
    NotListed(String),
    OutsideScope(String),
    Lookup(String),
}

impl Failed {
    /// What a refusal ends with: the condition that failed and what the owner must grant.
    fn sentence(&self) -> String {
        let grant = |path: &str| {
            format!(
                "The owner must approve exactly `{path}` through {ROUTE} on a ticket bound to this \
                 run or its tree."
            )
        };
        match self {
            Failed::NeverApprovable => "Condition failed: this file can never be approved (or \
                                        this tool cannot use an approval)."
                .to_owned(),
            Failed::NoApprovedTicket(path) => format!(
                "Condition failed: no approved ticket bound to this tree. {}",
                grant(path)
            ),
            Failed::NotListed(path) => format!(
                "Condition failed: the ticket does not list this file. {}",
                grant(path)
            ),
            Failed::OutsideScope(path) => format!(
                "Condition failed: path outside the node's declared paths. The node needs `{path}` \
                 in its owned paths (node_update widen_paths) besides the approval through {ROUTE}."
            ),
            Failed::Lookup(path) => format!(
                "Condition failed: lookup failed, so no approval could be checked for `{path}` \
                 ({ROUTE})."
            ),
        }
    }
}

/// The answer for a `pending_approval` of class `self-governing-file` in a tree or resolver run,
/// which cannot wait; `None` for any other run. The caller asks before the branches that would
/// turn the park into a refusal of their own, so none of them preempts an approval.
pub(super) async fn gate(
    state: &AppState,
    payload: &PreToolUsePayload,
    run_id: i64,
    cwd: Option<&str>,
    project_id: Option<&str>,
    reason: &str,
) -> Option<Decision> {
    let is_tree = node_context::is_tree_run(state, run_id).await;
    let sentence = if is_tree {
        node_context::TREE_RUN_CANNOT_WAIT_FOR_APPROVAL
    } else if node_context::is_resolution_run(state, run_id).await {
        node_context::RESOLVER_RUN_CANNOT_WAIT_FOR_APPROVAL
    } else {
        return None;
    };
    if is_tree
        && let Some(decision) = additive_claims_allow(state, payload, run_id, cwd, project_id).await
    {
        return Some(decision);
    }
    match judge(state, payload, run_id, cwd, project_id).await {
        Ok((target, ticket)) => Some(allow(state, payload, run_id, &target, ticket).await),
        Err(failed) => {
            tracing::info!(
                run_id,
                tool_name = %payload.tool_name,
                action_class = "self-governing-file",
                "pretooluse-decision: refused rather than parked — this run has nobody to ask"
            );
            record_refused_action(state, payload, &payload.tool_name, reason).await;
            Some(Decision {
                decision: "deny".to_owned(),
                reason: format!("{reason} {sentence} {}", failed.sentence()),
            })
        }
    }
}

/// An `allow` for an edit of `nucleos.tests.yaml` that only adds claims inside the run's own
/// paths, or resolves a merge as the union of both sides (see `additive_claims`); `None` for
/// anything else, which then needs a ticket as before.
async fn additive_claims_allow(
    state: &AppState,
    payload: &PreToolUsePayload,
    run_id: i64,
    cwd: Option<&str>,
    project_id: Option<&str>,
) -> Option<Decision> {
    let file_path = payload.tool_input.get("file_path")?.as_str()?;
    let (cwd, project_id) = (cwd?, project_id?);
    let target = classifier::approvable_target(file_path, Path::new(cwd))?;
    if !target.eq_ignore_ascii_case(additive_claims::TEST_MAP) {
        return None;
    }
    let current = std::fs::read_to_string(Path::new(cwd).join(additive_claims::TEST_MAP)).ok()?;
    let owned = declared_paths(&state.pool, run_id).await.ok()?;
    let shared = crate::node_scope::project_limits(&state.pool, Some(project_id))
        .await
        .shared_files;
    let lift = match additive_claims::new_claims(
        &payload.tool_name,
        &payload.tool_input,
        &current,
        Path::new(cwd),
        &owned,
        &shared,
    )
    .await
    {
        Ok(lift) => lift,
        Err(additive_claims::Refusal::Other(why)) => {
            tracing::info!(run_id, %why, "tests.yaml edit is not purely additive: needs a ticket");
            return None;
        }
        Err(additive_claims::Refusal::NeedsOwner(reasons)) => {
            merge_audit::needs_owner(state, run_id, &reasons).await;
            return None;
        }
    };
    let (summary, reason) = match lift {
        additive_claims::Lift::Claims(claimed) => {
            let list = claimed.join(", ");
            (
                format!("additive claims only ({list})"),
                format!("{target} only gains claims for {list}, inside this run's own paths"),
            )
        }
        additive_claims::Lift::MergeUnion(merged) => (
            merge_audit::resolved(state, run_id, &merged).await,
            format!("{target} only gains claims: it is the union of both sides of the merge"),
        ),
    };
    tracing::info!(
        run_id,
        tool = %payload.tool_name,
        action_class = "self-governing-file",
        %summary,
        "pretooluse-decision: purely additive edit of nucleos.tests.yaml"
    );
    let _ = crate::feed::append(
        &state.pool,
        None,
        "action_authorized",
        &format!(
            "authorized {} of {target} for run {run_id}: {summary}",
            payload.tool_name
        ),
        Some(run_id),
        Some(&crate::feed::run_subject(&state.pool, run_id).await),
    )
    .await;
    Some(Decision {
        decision: "allow".to_owned(),
        reason,
    })
}

/// The approved target and its ticket, or the first condition that does not hold.
async fn judge(
    state: &AppState,
    payload: &PreToolUsePayload,
    run_id: i64,
    cwd: Option<&str>,
    project_id: Option<&str>,
) -> Result<(String, i64), Failed> {
    if !matches!(payload.tool_name.as_str(), "Write" | "Edit" | "MultiEdit") {
        return Err(Failed::NeverApprovable);
    }
    let Some(file_path) = payload.tool_input.get("file_path").and_then(|v| v.as_str()) else {
        return Err(Failed::NeverApprovable);
    };
    let (Some(cwd), Some(project_id)) = (cwd, project_id) else {
        return Err(Failed::Lookup(file_path.to_owned()));
    };
    let Some(target) = classifier::approvable_target(file_path, Path::new(cwd)) else {
        return Err(Failed::NeverApprovable);
    };
    let lookup = |error: LookupError| {
        tracing::warn!(run_id, %error, "approved-ticket lookup failed: refusing the write");
        Failed::Lookup(target.clone())
    };
    let bound = approved_by_bound_tickets(&state.pool, run_id, project_id)
        .await
        .map_err(lookup)?;
    if bound.is_empty() {
        return Err(Failed::NoApprovedTicket(target));
    }
    let Some(ticket) = bound
        .iter()
        .find(|(_, path)| classifier::same_approved_path(path, &target))
        .map(|(ticket, _)| *ticket)
    else {
        return Err(Failed::NotListed(target));
    };
    let owned = declared_paths(&state.pool, run_id).await.map_err(lookup)?;
    let shared = crate::node_scope::project_limits(&state.pool, Some(project_id))
        .await
        .shared_files;
    match crate::node_scope::check(&owned, &shared, cwd, file_path) {
        crate::node_scope::ScopeVerdict::Allowed => Ok((target, ticket)),
        crate::node_scope::ScopeVerdict::Outside { .. } => Err(Failed::OutsideScope(target)),
    }
}

/// The paths the run's work node declares; empty when it has no node or declares none.
async fn declared_paths(pool: &sqlx::SqlitePool, run_id: i64) -> Result<Vec<String>, LookupError> {
    let stored: Option<Option<String>> =
        sqlx::query_scalar("SELECT owned_paths FROM work_nodes WHERE run_id = ? LIMIT 1")
            .bind(run_id.to_string())
            .fetch_optional(pool)
            .await?;
    match stored.flatten() {
        Some(json) => Ok(serde_json::from_str(&json)?),
        None => Ok(Vec::new()),
    }
}

async fn allow(
    state: &AppState,
    payload: &PreToolUsePayload,
    run_id: i64,
    target: &str,
    ticket: i64,
) -> Decision {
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
    Decision {
        decision: "allow".to_owned(),
        reason: format!("the owner approved {target} on ticket #{ticket}"),
    }
}

/// The `(ticket, approved path)` rows of the live tickets bound to the run or its tree.
async fn approved_by_bound_tickets(
    pool: &sqlx::SqlitePool,
    run_id: i64,
    project_id: &str,
) -> Result<Vec<(i64, String)>, LookupError> {
    let approved = approved_paths::of_project(pool, project_id).await?;
    let listed: Vec<i64> = approved.iter().map(|(ticket, _)| *ticket).collect();
    let bound = bound_tickets(pool, run_id, project_id, &listed).await?;
    Ok(approved
        .into_iter()
        .filter(|(ticket, _)| bound.contains(ticket))
        .collect())
}

/// The first live ticket among `listed` that is bound to the run or its tree (see
/// `bound_tickets`). Shared with the leaf's sibling merge (`own_merge`).
pub(super) async fn bound_ticket(
    pool: &sqlx::SqlitePool,
    run_id: i64,
    project_id: &str,
    listed: &[i64],
) -> Result<Option<i64>, LookupError> {
    Ok(bound_tickets(pool, run_id, project_id, listed)
        .await?
        .first()
        .copied())
}

/// The live tickets among `listed` that are bound to the run or its tree: held by the run, by its
/// job or by a tree it belongs to, or named in that tree's goal. A ticket still being probed never
/// counts.
async fn bound_tickets(
    pool: &sqlx::SqlitePool,
    run_id: i64,
    project_id: &str,
    listed: &[i64],
) -> Result<Vec<i64>, LookupError> {
    if listed.is_empty() {
        return Ok(Vec::new());
    }

    let job: Option<Option<String>> =
        sqlx::query_scalar("SELECT CAST(job_id AS TEXT) FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_optional(pool)
            .await?;
    let mut holders = vec![(HolderKind::Run, run_id.to_string())];
    holders.extend(job.flatten().map(|job| (HolderKind::Job, job)));
    let mut named = std::collections::BTreeSet::new();
    let mut own_trees = std::collections::BTreeSet::new();
    for tree_id in trees_of(pool, run_id, project_id).await? {
        if let Some(tree) = crate::tree_job::store::load(pool, &tree_id).await?
            && tree.project_id.as_deref() == Some(project_id)
        {
            named.extend(crate::tree_job::tickets_named(&tree.goal));
            own_trees.insert(tree_id.clone());
            holders.push((HolderKind::Job, tree_id));
        }
    }

    let live = store::list_live(pool, project_id, chrono::Utc::now()).await?;
    let mut bound = Vec::new();
    for row in live {
        if !listed.contains(&row.id) || row.status == Status::Probing {
            continue;
        }
        let direct = named.contains(&row.id)
            || row.holder().is_some_and(|holder| {
                holders
                    .iter()
                    .any(|(kind, id)| *kind == holder.kind && *id == holder.id)
            });
        if direct || held_by_run_of_own_tree(pool, &row, &own_trees).await? {
            bound.push(row.id);
        }
    }
    Ok(bound)
}

/// Whether the ticket is held by an earlier run of a tree this run belongs to. A node's claim is
/// held as `(Run, run id)`; relaunching the node gives it a new run id, so the claim must follow the
/// tree. Only `HolderKind::Run` holders qualify: a session holder never binds.
async fn held_by_run_of_own_tree(
    pool: &sqlx::SqlitePool,
    row: &crate::task_claims::TaskRow,
    own_trees: &std::collections::BTreeSet<String>,
) -> Result<bool, LookupError> {
    if own_trees.is_empty() {
        return Ok(false);
    }
    let Some(holder) = row.holder() else {
        return Ok(false);
    };
    if holder.kind != HolderKind::Run {
        return Ok(false);
    }
    let Ok(holder_run) = holder.id.parse::<i64>() else {
        return Ok(false);
    };
    let trees: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT n.tree_job_id FROM work_nodes n
          WHERE n.run_id = ?1
             OR n.id IN (SELECT node_id FROM work_node_runs WHERE run_id = ?2)",
    )
    .bind(holder_run.to_string())
    .bind(holder_run)
    .fetch_all(pool)
    .await?;
    Ok(trees
        .into_iter()
        .flatten()
        .any(|tree| own_trees.contains(&tree)))
}

/// The tree the run is a node of, and, for a conflict resolver, the tree of the branch whose merge
/// it resolves (the newest one that has that branch).
async fn trees_of(
    pool: &sqlx::SqlitePool,
    run_id: i64,
    project_id: &str,
) -> Result<Vec<String>, LookupError> {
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
