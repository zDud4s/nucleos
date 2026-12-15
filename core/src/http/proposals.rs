//! Proposals and the waiting queue (`/proposals/*`, `/waiting/*`).

use super::*;
use std::collections::HashMap;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/proposals", get(get_proposals))
        // The sidebar's "waiting on you" number, read in one request instead of seven.
        .route("/waiting/count", get(get_waiting_count))
        .route("/waiting/git", get(get_waiting_git))
        .route("/waiting/blocking", get(get_waiting_blocking))
        .route("/proposals/skipped-items", get(get_skipped_items))
        .route("/proposals/team-actions", get(get_team_action_proposals))
        .route("/proposals/recruits", get(get_recruit_proposals))
        .route("/proposals/refused-actions", get(get_refused_actions))
        .route("/proposals/{id}/approve", post(post_proposal_approve))
        .route("/proposals/{id}/reject", post(post_proposal_reject))
        .route(
            "/proposals/{id}/decline-action",
            post(post_proposal_decline_action),
        )
        .route("/proposals/{id}/dismiss", post(post_proposal_dismiss))
}

/// The things departments have asked for and nobody has answered yet.
///
/// Its own route rather than a slice of `/proposals`, which filters to `action-approval`: approving
/// one of those resumes a paused run, approving one of these authorises a department's request.
pub(super) async fn get_team_action_proposals(
    State(state): State<AppState>,
) -> Result<Json<Vec<crate::proposals::Proposal>>, StatusCode> {
    crate::proposals::list_pending_team_actions(&state.pool)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "reading pending team actions failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// The specialists directors asked for and nobody has answered.
///
/// Separate because its button says "Hire" and, unlike every other proposal, it is EDITABLE at the
/// moment of decision.
pub(super) async fn get_recruit_proposals(
    State(state): State<AppState>,
) -> Result<Json<Vec<crate::proposals::Proposal>>, StatusCode> {
    crate::proposals::list_pending_recruits(&state.pool, None)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "reading pending recruitments failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

pub(super) async fn get_proposals(
    State(state): State<AppState>,
) -> Result<Json<Vec<crate::proposals::Proposal>>, StatusCode> {
    crate::proposals::list_pending(&state.pool)
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// How many of each decision list are waiting on a person — `GET /waiting/count`.
///
/// One field per list the shell's `countWaitingDecisions` sums. A list that fails to read is `null`,
/// not a 500: the shell treats a partial count as more useful than a blank one.
#[derive(Debug, Default, serde::Serialize)]
pub(super) struct WaitingCount {
    pub(super) wheel: Option<usize>,
    pub(super) approvals: Option<usize>,
    pub(super) team_actions: Option<usize>,
    pub(super) recruits: Option<usize>,
    pub(super) merges: Option<usize>,
    pub(super) exclusions: Option<usize>,
    pub(super) git: Option<usize>,
    /// The same waiting, by family, with nothing counted twice: what the live diagrams read.
    pub(super) families: WaitingFamilies,
    /// The sum of `families`; `null` when any family failed to read (a partial sum would lie).
    pub(super) total: Option<usize>,
}

/// The five families of things waiting on a person, each counted once.
///
/// The legacy fields above overlap by design (`git` already holds the owner merges, a run paused
/// for approval has its proposal), so a sum of them is not the number; this is.
#[derive(Debug, Default, serde::Serialize)]
pub(super) struct WaitingFamilies {
    /// Chat tool calls a conversation is waiting to be allowed.
    pub(super) asks: Option<usize>,
    /// Pending proposals of every kind (approvals, team actions, recruitments).
    pub(super) proposals: Option<usize>,
    /// Runs parked in `awaiting_approval` with no pending proposal to stand for them.
    pub(super) runs_awaiting_approval: Option<usize>,
    /// Open tree decisions; a `land-owner-*` one counts only when no merge row stands for it.
    pub(super) tree_decisions: Option<usize>,
    /// Merges in `awaiting_owner`.
    pub(super) vcs_owner_merges: Option<usize>,
}

/// Runs paused for approval whose pause no pending `action-approval` proposal accounts for.
///
/// The ones that have a proposal are already in the proposals family.
const UNPROPOSED_RUNS_SQL: &str = "FROM runs AS r WHERE r.status = 'awaiting_approval'
    AND NOT EXISTS (SELECT 1 FROM proposals AS p
                     WHERE p.run_id = r.id AND p.status = 'pending'
                       AND p.kind = 'action-approval')";

async fn count_runs_awaiting_approval(pool: &sqlx::SqlitePool) -> sqlx::Result<usize> {
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) {UNPROPOSED_RUNS_SQL}"
    )))
    .fetch_one(pool)
    .await?;
    Ok(count as usize)
}

/// Merges waiting for the owner. Their `land-owner-*` decision is the same wait seen from the tree.
async fn count_owner_merges(pool: &sqlx::SqlitePool) -> sqlx::Result<usize> {
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM vcs_requests WHERE {}",
        crate::execution::vcs::OWNER_DECISION_SQL
    )))
    .fetch_one(pool)
    .await?;
    Ok(count as usize)
}

/// An open tree decision: id, tree, node, question, when it was asked.
type OpenDecision = (String, Option<String>, Option<String>, String, String);

/// The open tree decisions, split into those that stand on their own and those that are a waiting
/// merge seen from the tree (`land-owner-{request}-{blob}`, keyed here by request). A land-owner
/// decision whose merge is no longer waiting is a stale wait and stands on its own.
async fn open_tree_decisions(
    pool: &sqlx::SqlitePool,
) -> sqlx::Result<(Vec<OpenDecision>, HashMap<i64, Vec<String>>)> {
    let waiting: Vec<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT id FROM vcs_requests WHERE {}",
        crate::execution::vcs::OWNER_DECISION_SQL
    )))
    .fetch_all(pool)
    .await?;
    let open: Vec<OpenDecision> = sqlx::query_as(
        "SELECT id, tree_id, node_id, question, at FROM decisions
          WHERE status = ? ORDER BY at, id",
    )
    .bind(crate::tree_job::decisions::STATUS_OPEN)
    .fetch_all(pool)
    .await?;
    let mut own = Vec::new();
    let mut merged: HashMap<i64, Vec<String>> = HashMap::new();
    for decision in open {
        let request = decision
            .0
            .strip_prefix("land-owner-")
            .and_then(|rest| rest.split('-').next())
            .and_then(|request| request.parse::<i64>().ok())
            .filter(|request| waiting.contains(request));
        match request {
            Some(request) => merged.entry(request).or_default().push(decision.0),
            None => own.push(decision),
        }
    }
    Ok((own, merged))
}

async fn count_tree_decisions(pool: &sqlx::SqlitePool) -> sqlx::Result<usize> {
    Ok(open_tree_decisions(pool).await?.0.len())
}

/// One thing waiting on a person, as the live diagrams draw it.
#[derive(Debug, Default, serde::Serialize)]
pub(super) struct WaitingItem {
    /// The same names as `families` in `/waiting/count`.
    family: &'static str,
    id: String,
    title: String,
    /// What stands still until it is answered: `chat`, `run`, `branch`, `tree`, `merge` or
    /// `nothing`. The ids below say which one.
    blocks: &'static str,
    since: String,
    project_id: Option<String>,
    chat_id: Option<String>,
    run_id: Option<i64>,
    tree_id: Option<String>,
    node_id: Option<String>,
    /// The `land-owner-*` decisions that are this merge seen from the tree.
    decision_ids: Vec<String>,
}

/// A question a machine answered in a person's place.
#[derive(Debug, serde::Serialize)]
pub(super) struct MachineAnswer {
    family: &'static str,
    id: String,
    /// `judge`, `selector`, `auto_default`, `auto_resolve` or `resolver`.
    answered_by: String,
    answer: Option<String>,
    title: String,
    at: String,
}

#[derive(Debug, serde::Serialize)]
pub(super) struct WaitingBlocking {
    items: Vec<WaitingItem>,
    /// The latest answers no person gave, newest first.
    machine_answers: Vec<MachineAnswer>,
}

const MACHINE_ANSWERS_SHOWN: usize = 50;

/// Every waiting thing of the five families, each once: what `/waiting/count` counts, listed.
async fn list_waiting_items(pool: &sqlx::SqlitePool) -> sqlx::Result<Vec<WaitingItem>> {
    let mut items = Vec::new();

    type AskRow = (
        String,
        String,
        i64,
        String,
        Option<String>,
        String,
        Option<String>,
    );
    let asks: Vec<AskRow> = sqlx::query_as(
        "SELECT a.id, a.chat_id, a.run_id, a.tool, a.detail, a.created_at, r.project_id
           FROM chat_asks AS a LEFT JOIN runs AS r ON r.id = a.run_id
          WHERE a.status = 'pending' ORDER BY a.created_at, a.id",
    )
    .fetch_all(pool)
    .await?;
    for (id, chat_id, run_id, tool, detail, since, project_id) in asks {
        items.push(WaitingItem {
            family: "asks",
            id,
            title: match detail {
                Some(detail) => format!("{tool}: {detail}"),
                None => tool,
            },
            blocks: "chat",
            since,
            project_id,
            chat_id: Some(chat_id),
            run_id: Some(run_id),
            ..Default::default()
        });
    }

    let mut proposals = crate::proposals::list_pending(pool).await?;
    proposals.extend(crate::proposals::list_pending_team_actions(pool).await?);
    proposals.extend(crate::proposals::list_pending_recruits(pool, None).await?);
    for proposal in proposals {
        items.push(WaitingItem {
            family: "proposals",
            id: proposal.id.to_string(),
            title: proposal.tool_name.unwrap_or(proposal.kind),
            blocks: if proposal.run_id.is_some() {
                "run"
            } else {
                "nothing"
            },
            since: proposal.created_at,
            project_id: proposal.project_id,
            run_id: proposal.run_id,
            ..Default::default()
        });
    }

    let runs: Vec<(i64, Option<String>, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT r.id, r.project_id, r.created_at {UNPROPOSED_RUNS_SQL} ORDER BY r.id"
    )))
    .fetch_all(pool)
    .await?;
    for (id, project_id, since) in runs {
        items.push(WaitingItem {
            family: "runs_awaiting_approval",
            id: id.to_string(),
            title: format!("run {id} is paused for approval"),
            blocks: "run",
            since,
            project_id,
            run_id: Some(id),
            ..Default::default()
        });
    }

    let (decisions, mut merged) = open_tree_decisions(pool).await?;
    for (id, tree_id, node_id, question, since) in decisions {
        items.push(WaitingItem {
            family: "tree_decisions",
            id,
            title: question,
            blocks: match (&node_id, &tree_id) {
                (Some(_), _) => "branch",
                (None, Some(_)) => "tree",
                (None, None) => "nothing",
            },
            since,
            tree_id,
            node_id,
            ..Default::default()
        });
    }

    type MergeRow = (i64, String, Option<String>, Option<String>, String);
    let merges: Vec<MergeRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT id, project_id, json_extract(args, '$.source'), json_extract(args, '$.target'),
                created_at
           FROM vcs_requests WHERE {} ORDER BY id",
        crate::execution::vcs::OWNER_DECISION_SQL
    )))
    .fetch_all(pool)
    .await?;
    for (id, project_id, source, target, since) in merges {
        items.push(WaitingItem {
            family: "vcs_owner_merges",
            id: id.to_string(),
            title: format!(
                "merge {} into {}",
                source.unwrap_or_default(),
                target.unwrap_or_default()
            ),
            blocks: "merge",
            since,
            project_id: Some(project_id),
            decision_ids: merged.remove(&id).unwrap_or_default(),
            ..Default::default()
        });
    }
    Ok(items)
}

/// The latest answers a machine gave, to chat asks and to tree decisions.
async fn list_machine_answers(pool: &sqlx::SqlitePool) -> sqlx::Result<Vec<MachineAnswer>> {
    let limit = MACHINE_ANSWERS_SHOWN as i64;
    let asks: Vec<(String, String, Option<bool>, String, String)> = sqlx::query_as(
        "SELECT id, answered_by, allowed, tool, COALESCE(resolved_at, created_at) AS answered_at
           FROM chat_asks
          WHERE status = 'answered' AND answered_by IS NOT NULL
          ORDER BY answered_at DESC LIMIT ?",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    // The origins `decisions::is_owner_answer` refuses, without the `agent` of an unanswered row.
    let decisions: Vec<(String, String, Option<String>, String, String)> = sqlx::query_as(
        "SELECT id, origin, answer, question, at FROM decisions
          WHERE status = ? AND origin IN ('auto_default', 'auto', 'driver', 'resolver', 'judge')
          ORDER BY at DESC LIMIT ?",
    )
    .bind(crate::tree_job::decisions::STATUS_ANSWERED)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let asks = asks
        .into_iter()
        .map(|(id, answered_by, allowed, title, at)| MachineAnswer {
            family: "asks",
            id,
            answered_by,
            answer: allowed.map(|allowed| if allowed { "allow" } else { "deny" }.to_owned()),
            title,
            at,
        });
    let decisions = decisions
        .into_iter()
        .map(|(id, origin, answer, title, at)| MachineAnswer {
            family: "tree_decisions",
            id,
            // `auto` and `driver` are the two ways auto-resolve signs an answer.
            answered_by: match origin.as_str() {
                "auto" | "driver" => "auto_resolve".to_owned(),
                _ => origin,
            },
            answer,
            title,
            at,
        });
    let mut answers: Vec<MachineAnswer> = asks.chain(decisions).collect();
    answers.sort_by(|a, b| b.at.cmp(&a.at));
    answers.truncate(MACHINE_ANSWERS_SHOWN);
    Ok(answers)
}

/// `GET /waiting/blocking`: what is waiting on a person, what each one blocks, and what a machine
/// answered. A family that fails to read fails the whole read, since a short list would look clear.
/// Admin-only by default-deny, like `/waiting/count`.
async fn get_waiting_blocking(
    State(state): State<AppState>,
) -> Result<Json<WaitingBlocking>, StatusCode> {
    let read = async {
        Ok::<_, sqlx::Error>(WaitingBlocking {
            items: list_waiting_items(&state.pool).await?,
            machine_answers: list_machine_answers(&state.pool).await?,
        })
    };
    read.await.map(Json).map_err(|error| {
        tracing::warn!(%error, "listing what is waiting failed");
        StatusCode::INTERNAL_SERVER_ERROR
    })
}

/// Every pending proposal, whatever its kind.
async fn count_all_proposals(pool: &sqlx::SqlitePool) -> sqlx::Result<usize> {
    Ok(crate::proposals::count_pending(pool).await?
        + crate::proposals::count_pending_team_actions(pool).await?
        + crate::proposals::count_pending_recruits(pool).await?)
}

/// The badge every page of the shell draws, as one read.
///
/// Only the number; the lists stay on the pages that draw them.
pub(super) async fn get_waiting_count(State(state): State<AppState>) -> Json<WaitingCount> {
    let pool = &state.pool;
    let (asks, proposals, runs_awaiting_approval, tree_decisions, vcs_owner_merges) = tokio::join!(
        crate::hooks::count_pending_asks(pool),
        count_all_proposals(pool),
        count_runs_awaiting_approval(pool),
        count_tree_decisions(pool),
        count_owner_merges(pool),
    );
    let families = WaitingFamilies {
        asks: asks.ok(),
        proposals: proposals.ok(),
        runs_awaiting_approval: runs_awaiting_approval.ok(),
        tree_decisions: tree_decisions.ok(),
        vcs_owner_merges: vcs_owner_merges.ok(),
    };
    let total = [
        families.asks,
        families.proposals,
        families.runs_awaiting_approval,
        families.tree_decisions,
        families.vcs_owner_merges,
    ]
    .into_iter()
    .sum::<Option<usize>>();
    // Counts, not lists: this is polled every few seconds by every page.
    let (wheel, approvals, team_actions, recruits, merges, exclusions, git) = tokio::join!(
        crate::browser::count_wheel_requests(pool),
        crate::proposals::count_pending(pool),
        crate::proposals::count_pending_team_actions(pool),
        crate::proposals::count_pending_recruits(pool),
        crate::integrations::contacts::count_pending_merges(pool),
        crate::governance::exclusion::count_pending_requests(pool),
        vcs::count_waiting_on_a_person(pool),
    );
    Json(WaitingCount {
        // The shell's `isWheelRequest`: an agent asked for the wheel and a proposal stands behind it.
        wheel: wheel.ok(),
        approvals: approvals.ok(),
        team_actions: team_actions.ok(),
        recruits: recruits.ok(),
        merges: merges.ok(),
        exclusions: exclusions.ok(),
        git: git.ok(),
        families,
        total,
    })
}

/// The git requests that still want a person, uncapped: the same predicate the badge counts, so the
/// Waiting page and its number cannot disagree. Admin-only by default-deny, like `/waiting/count`
/// — no scope table entry.
pub(super) async fn get_waiting_git(
    State(state): State<AppState>,
) -> Result<Json<Vec<vcs::RequestSummary>>, StatusCode> {
    vcs::waiting_on_a_person(&state.pool)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "listing the git requests that want a person failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

pub(super) async fn get_skipped_items(
    State(state): State<AppState>,
) -> Result<Json<Vec<crate::proposals::Proposal>>, StatusCode> {
    crate::proposals::list_skipped_items(&state.pool)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "listing skipped items failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// What the injection barrier refused, and what it was going to do.
///
/// Neither kind can be approved into happening, so neither belongs on `/proposals`, whose buttons
/// answer 409 for anything but an `action-approval`. Separate from `/proposals/skipped-items`
/// because those render inside a job graph and a refused email has none.
pub(super) async fn get_refused_actions(
    State(state): State<AppState>,
) -> Result<Json<Vec<crate::proposals::Proposal>>, StatusCode> {
    crate::proposals::list_refused_actions(&state.pool)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "listing refused actions failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// Puts a read skipped item away. Its own door, not a third arm of `/reject`.
///
/// Nothing is refused or released here (the job let go when it skipped). `reject_proposal` guards
/// on `kind = 'action-approval'`, so sharing `/reject` would answer 409 for these.
pub(super) async fn post_proposal_dismiss(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    match crate::proposals::dismiss_skipped_item(&state.pool, id).await {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(crate::proposals::RejectError::NotFound) => Err(StatusCode::NOT_FOUND),
        // Also the answer for a proposal of any other kind: only skipped items are dismissable.
        Err(crate::proposals::RejectError::NotPending) => Err(StatusCode::CONFLICT),
        Err(crate::proposals::RejectError::Db(error)) => {
            tracing::warn!(proposal_id = id, %error, "dismissing a skipped item failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// The body `approve` accepts, and the only kind that reads one.
///
/// A recruitment is a SUGGESTION: the director knows the name, speciality and prompt well but the
/// engine, model and tool policy badly (they cost money and widen a surface), so the approver may
/// correct them and `agent::validate` runs over the correction.
#[derive(Default, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub(super) struct ApproveBody {
    // `AgentRequest` does not derive `JsonSchema`; the index shows it as free-form JSON.
    #[schemars(with = "Option<serde_json::Value>")]
    pub(super) hire: Option<crate::agent::AgentRequest>,
    /// Only a browser-wheel approval reads it: `"shell"` or `"window"`.
    pub(super) seat: Option<String>,
    /// Only a `refinement` approval reads it: `agent:<id>`, `team:<id>` or `project:<id>`.
    pub(super) scope: Option<String>,
    /// Only a recruitment reads it: an existing area slug that overrides the proposed one.
    pub(super) area: Option<String>,
}

/// Every refusal carries a sentence, which is why this returns a tuple: a 409 can mean the proposal
/// is no longer pending (stop) or the approval cannot resume (the run's worktree is gone: start
/// again), and a status code cannot tell them apart.
pub(super) async fn post_proposal_approve(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    // Last, because axum requires a body extractor to be, and optional because most kinds send none.
    body: Option<Json<ApproveBody>>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let input = match body {
        Some(Json(body)) => crate::proposals::ApproveInput {
            hire: body.hire,
            seat: body.seat,
            scope: body.scope,
            area: body.area,
        },
        None => crate::proposals::ApproveInput::default(),
    };
    // The kind decides which machinery runs (an action approval resumes a paused run); an unknown
    // id answers 404 in `approve`.
    crate::proposals::approve(&state, id, input)
        .await
        .map(Json)
        .map_err(|error| error.into_http(id))
}

/// Refuses only the action and lets the run continue without it. Only for a pending
/// `action-approval` of a run outside a job; uncancellable because it commits a transaction and
/// only then launches the continued run.
pub(super) async fn post_proposal_decline_action(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let proposal = crate::proposals::get(&state.pool, id)
        .await
        .map_err(|error| {
            tracing::warn!(proposal_id = id, %error, "reading a proposal to decline failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "the proposal could not be read".to_owned(),
            )
        })?
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("there is no proposal {id}")))?;
    let pool = state.pool.clone();
    match uncancellable(async move { crate::execution::runs::decline_action(&state, id).await })
        .await
        .map_err(|status| (status, "the decline task did not finish".to_owned()))?
    {
        Ok(run_id) => {
            // Declining only the action is the label `explain` of the park it answered.
            if let Some(proposal_run_id) = proposal.run_id {
                crate::judge::resolve_review::label_from_decision(
                    &pool,
                    proposal_run_id,
                    proposal.tool_input.as_deref(),
                    crate::judge::resolve_review::PersonsDecision::Decline,
                )
                .await;
            }
            Ok(Json(serde_json::json!({ "resume_run_id": run_id })))
        }
        Err(crate::execution::runs::ResumeError::ProposalNotFound) => {
            Err((StatusCode::NOT_FOUND, format!("there is no proposal {id}")))
        }
        Err(crate::execution::runs::ResumeError::ProposalNotPending) => Err((
            StatusCode::CONFLICT,
            "this proposal has already been decided".to_owned(),
        )),
        Err(crate::execution::runs::ResumeError::BelongsToAJob) => Err((
            StatusCode::CONFLICT,
            "this run is a job's node; approve or reject it, and the job's own policy decides the rest"
                .to_owned(),
        )),
        Err(crate::execution::runs::ResumeError::NotResumable(reason)) => Err((
            StatusCode::CONFLICT,
            format!("this run cannot continue: {reason}"),
        )),
        Err(crate::execution::runs::ResumeError::Braked(reason)) => Err((
            StatusCode::CONFLICT,
            format!("this run cannot continue: {reason}"),
        )),
        Err(crate::execution::runs::ResumeError::Db(error)) => {
            tracing::warn!(proposal_id = id, %error, "declining an action failed");
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "the decline could not be recorded".to_owned(),
            ))
        }
    }
}

pub(super) async fn post_proposal_reject(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    // `reject` reads the proposal itself, so an unknown id is its `NotFound`: 404 with no body.
    crate::proposals::reject(&state, id)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(crate::proposals::DecideError::into_status)
}
