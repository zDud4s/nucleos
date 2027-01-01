//! Jobs, knowledge, owner notes and capture requests (`/jobs/*`, `/knowledge/*`, `/owner-notes/*`, `/capture-requests/*`).

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/jobs",
            get(get_jobs)
                .post(create_job)
                .layer(axum::middleware::from_fn(super::idempotency::guard)),
        )
        .route("/jobs/{id}", get(get_job))
        // Distinct from `/runs/{id}/cancel`, which stops one node: only this one reaches a job
        // with no node in flight (parked for budget, waiting for the slot, or between nodes).
        .route("/jobs/{id}/cancel", post(cancel_job))
        // Scoped like `POST /runs/{id}/message`, deliberately NOT like `POST /jobs` — see `post_job_note`.
        .route("/jobs/{id}/notes", post(post_job_note))
        // Owner-scoped: this layer decides what every later run is told, so a token that could write
        // here could rewrite the agent's memory for every project. A run has one narrower door
        // below: one evidenced row in the working layer of its own job, closed when the job ends.
        .route("/knowledge", get(list_knowledge).post(post_knowledge))
        .route("/knowledge/recall", post(recall_knowledge))
        .route("/knowledge/findings", post(post_finding))
        // Computed similarity, not the typed links an owner writes. Read by the same scopes as
        // `GET /knowledge`: in no `auth.rs` table.
        .route("/knowledge/related", get(get_knowledge_related_pairs))
        .route("/knowledge/{id}", get(get_knowledge))
        .route("/knowledge/{id}/related", get(get_knowledge_related))
        .route("/knowledge/{id}/revert", post(revert_knowledge))
        // Approving a proposed lesson, optionally into another folder. In no `auth.rs` table on
        // purpose: Control and Admin only.
        .route("/knowledge/{id}/approve", post(approve_knowledge))
        // Decisions on a lesson on trial. In no `auth.rs` table on purpose: Control and Admin only.
        .route(
            "/knowledge/{id}/confirm-trial",
            post(confirm_knowledge_trial),
        )
        .route("/knowledge/{id}/retire-trial", post(retire_knowledge_trial))
        // In no `auth.rs` table, like approve: Control and Admin only.
        .route("/knowledge/{id}/restore", post(restore_knowledge))
        // Where each distilled row came from. Control and Admin only (in no `auth.rs` table).
        .route(
            "/distill/causes",
            get(crate::distill::origin::get_distill_causes),
        )
        // Rows the distiller flagged as near-duplicates; same access as `/distill/causes`.
        .route(
            "/distill/duplicates",
            get(crate::distill::origin::get_near_duplicates),
        )
        // The owner's own notes. In no `auth.rs` table on purpose: the table is default-deny, so only
        // Control and Admin reach them; no run, service, team or narrower token does (see
        // `post_job_note`). Nothing in the agent's memory reads them.
        .route("/owner-notes", get(list_owner_notes).post(post_owner_note))
        .route("/owner-notes/search", get(search_owner_notes))
        .route("/owner-notes/graph", get(get_owner_notes_graph))
        .route("/owner-notes/by-target", get(get_owner_notes_by_target))
        .route("/owner-notes/review", get(get_owner_notes_review))
        .route(
            "/owner-notes/{id}",
            get(get_owner_note).patch(patch_owner_note),
        )
        .route("/owner-notes/{id}/related", get(get_owner_note_related))
        .route("/owner-notes/{id}/links", post(post_owner_note_link))
        .route("/owner-notes/{id}/teach", post(post_owner_note_teach))
        .route(
            "/owner-notes/links/{link_id}",
            delete(delete_owner_note_link),
        )
        // Capture requests. In no `auth.rs` table on purpose: Control and Admin only.
        .route("/capture-requests", get(get_capture_requests))
        .route("/capture-digests", get(get_capture_digests))
        .route(
            "/capture-requests/{job_id}/dismiss",
            post(post_capture_dismiss),
        )
        .route(
            "/capture-requests/{job_id}/answer",
            post(post_capture_answer),
        )
}

/// How many jobs one listing returns.
///
/// Finished jobs are included, so this is a window rather than a queue: a job that stopped for the
/// budget or ran out of clock must stay visible.
pub(super) const JOB_LIST_LIMIT: i64 = 20;

#[derive(serde::Deserialize)]
pub(super) struct JobsQuery {
    pub(super) project_id: Option<String>,
    /// Only the work in flight, without the `JOB_LIST_LIMIT` ceiling.
    ///
    /// Absent, the answer is unchanged, so the Autopilot tab (which polls every 3 seconds) is unaffected.
    pub(super) live: Option<bool>,
}

pub(super) async fn get_jobs(
    State(state): State<AppState>,
    Query(query): Query<JobsQuery>,
) -> Result<Json<Vec<crate::execution::job::JobSummary>>, StatusCode> {
    let listed = if query.live == Some(true) {
        crate::execution::job::list_live(
            &state.pool,
            query.project_id.as_deref(),
            crate::execution::concurrency::LIVE_LIST_LIMIT,
        )
        .await
    } else {
        crate::execution::job::list(&state.pool, query.project_id.as_deref(), JOB_LIST_LIMIT).await
    };
    listed
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[derive(serde::Serialize)]
pub(super) struct CreateJobResponse {
    pub(super) job_id: i64,
}

/// `POST /jobs` — asks for a job the way `POST /runs` asks for a run.
///
/// Follows `create_run` step for step; the order matters.
///
/// Only the **global** kill switch is checked first and alone: scoped kills, budget and WIP limit
/// pace proactive autonomy, not a person's request, and an emergency stop with exemptions is not
/// one. It fails closed: an unreadable switch refuses.
///
/// The whole creation is **uncancellable**: the job row is INSERTed `planning` before its worktree
/// exists, and a request dropped in that window would strand a live job with no worktree, holding
/// a concurrency slot that only the sweep gives back.
///
/// A second job for a project that already has one is a 409, from the unique index.
pub(super) async fn create_job(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(request): Json<crate::execution::job::CreateJobRequest>,
) -> Result<(StatusCode, Json<CreateJobResponse>), (StatusCode, String)> {
    match crate::governance::autopilot::kill_switch_engaged(&state.pool).await {
        Ok(false) => {}
        Ok(true) => {
            return Err((
                StatusCode::CONFLICT,
                "the kill switch is engaged; nothing autonomous starts".to_string(),
            ));
        }
        Err(error) => {
            tracing::warn!(%error, "create_job: could not read the kill switch — refusing");
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "the kill switch could not be read".to_string(),
            ));
        }
    }

    let roster = crate::governance::autopilot::project_roster(&state.pool)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "create_job: could not read the project roster");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "the project roster could not be read".to_string(),
            )
        })?;
    let resolved =
        crate::execution::job::resolve_start(&roster, &request.project_id).map_err(|refusal| {
            let status = match refusal {
                crate::execution::job::StartRefusal::UnknownProject => StatusCode::NOT_FOUND,
                _ => StatusCode::UNPROCESSABLE_ENTITY,
            };
            (status, refusal.reason(&request.project_id))
        })?;

    // Read the way the scheduler reads it. `None` when git will not answer, which crash recovery
    // reads as "cannot prove the tree stayed put".
    let head_sha = crate::repo_trigger::current_branch_sha(
        std::path::Path::new(&resolved.project_root),
        "HEAD",
        false,
    )
    .await;

    let voice = stated_voice(&headers);
    let outcome = uncancellable(async move {
        let outcome = crate::execution::job::start(
            &state,
            &crate::execution::job::StartRequest {
                project_id: &request.project_id,
                project_root: &resolved.project_root,
                // Nobody scheduled this one.
                rule_name: None,
                prompt: &request.prompt,
                // The daemon's ceiling, never the caller's: the request has no field for it.
                max_items: crate::config::MAX_ITEMS_CEILING as i64,
                // These two come from the caller, unlike `max_items`: how long and how much are
                // the caller's to choose, under `MAX_ROUNDS_CEILING` and the house budget.
                max_rounds: request.max_rounds,
                budget_usd: request.budget_usd,
                // What a rule that said nothing gets: only the last item is gated.
                gate_each: false,
                review: true,
                // What a rule that said nothing about retries gets. Not the caller's to choose.
                gate_retries: crate::config::DEFAULT_GATE_RETRIES as i64,
                head_sha: head_sha.as_deref(),
                // The caller's. Whether the team exists is `job::start`'s to answer, where the row
                // is made, since the catalogue can change before the request lands.
                team_id: request.team_id.as_deref(),
                // `None` is `autopilot`. Only a workflow the project pins resolves; any other name is
                // `NoGraph`.
                workflow: request.workflow.as_deref(),
            },
        )
        .await;
        // Inside the uncancellable block: a dropped request must not leave a voice job unlabelled.
        // The tick may already have provisioned a node; migration 0396's triggers hand the label to
        // any run linked before or after this write.
        if let (true, crate::execution::job::JobStart::Started(job_id)) = (voice, &outcome) {
            tag_job_voice(&state.pool, *job_id).await;
        }
        outcome
    })
    .await
    .map_err(|status| (status, "the job could not be started".to_string()))?;

    match outcome {
        crate::execution::job::JobStart::Started(job_id) => {
            Ok((StatusCode::CREATED, Json(CreateJobResponse { job_id })))
        }
        // A 409, not a 500. The reason travels because the two ceilings have different remedies:
        // one waits for this project's own work, the other for anybody's.
        crate::execution::job::JobStart::NoRoom(reason) => Err((StatusCode::CONFLICT, reason)),
        // 422, not 404: the URL and project exist; one body field names something that does not.
        crate::execution::job::JobStart::NoTeam(reason) => {
            Err((StatusCode::UNPROCESSABLE_ENTITY, reason))
        }
        // A pinned workflow whose graph cannot be read or parsed: a fixable configuration, never a 500.
        crate::execution::job::JobStart::NoGraph(reason) => {
            Err((StatusCode::UNPROCESSABLE_ENTITY, reason))
        }
        // Past the INSERT: `fail_early` retired the row and said so in the feed. 500, since nothing
        // the caller could change would help.
        crate::execution::job::JobStart::Failed => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "the job was created and could not be provisioned; it has been retired".to_string(),
        )),
    }
}

/// Whether the request said it came from the voice supervisor. Only `voice` counts, as in
/// `runs::tag_origin`: any other value is ignored, never stored.
fn stated_voice(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(crate::execution::runs::ORIGIN_HEADER)
        .and_then(|value| value.to_str().ok())
        == Some(crate::assistant_types::Origin::Voice.as_wire())
}

/// Labels job `job_id` voice; a job that already carries an origin keeps it. A failed write is
/// logged, not returned: the job exists and runs either way, and refusing it would only make the
/// supervisor retry into the one-job-per-project 409.
async fn tag_job_voice(pool: &sqlx::SqlitePool, job_id: i64) {
    let written = sqlx::query("UPDATE jobs SET origin = ? WHERE id = ? AND origin IS NULL")
        .bind(crate::assistant_types::Origin::Voice.as_wire())
        .bind(job_id)
        .execute(pool)
        .await;
    if let Err(error) = written {
        tracing::warn!(job_id, %error, "create_job: could not label the job voice");
    }
}

pub(super) async fn get_job(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<crate::execution::job::JobDetail>, StatusCode> {
    match crate::execution::job::detail(&state.pool, id).await {
        Ok(Some(detail)) => Ok(Json(detail)),
        Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

pub(super) async fn cancel_job(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    // Uncancellable: a request dropped between terminating the node and retiring the job would
    // leave an undriven job with a node still running.
    match uncancellable(async move { crate::execution::job::cancel(&state, id).await }).await? {
        Ok(crate::execution::job::CancelOutcome::Cancelled) => Ok(StatusCode::NO_CONTENT),
        // Already over: not success, since "stopped it" and "already finished" differ.
        Ok(crate::execution::job::CancelOutcome::NotLive) => Err(StatusCode::CONFLICT),
        Ok(crate::execution::job::CancelOutcome::NotFound) => Err(StatusCode::NOT_FOUND),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

#[derive(serde::Deserialize)]
pub(super) struct LeaveNoteRequest {
    pub(super) body: String,
}

#[derive(serde::Serialize)]
pub(super) struct LeaveNoteResponse {
    pub(super) note_id: i64,
}

#[derive(serde::Deserialize)]
pub(super) struct KnowledgeNarrow {
    pub(super) scope_kind: Option<String>,
    pub(super) scope_id: Option<String>,
    /// Page size, held within 1..=500. Unset: 500, or 100 for observations.
    pub(super) limit: Option<i64>,
    pub(super) offset: Option<i64>,
    /// `true` leaves out the lessons that are over.
    pub(super) live: Option<bool>,
}

/// How many rows the whole listing holds, whatever the page carries.
pub(crate) const TOTAL_COUNT_HEADER: &str = "x-total-count";

/// Everything the layer holds, in every status.
///
/// Not filtered to `active`, deliberately: the reviewable history is the feature.
///
/// `?scope_kind=&scope_id=` narrows it to one project, team or agent: both or neither, or 422.
/// The one exception is `?scope_kind=observation`, which lists the conversation observations and
/// nothing else; the plain list never carries them.
///
/// `?live=true&limit=&offset=` narrow and page any of the three, newest first; the
/// [`TOTAL_COUNT_HEADER`] header says how many rows there are in all.
pub(super) async fn list_knowledge(
    State(state): State<AppState>,
    Query(narrow): Query<KnowledgeNarrow>,
) -> Result<
    (
        [(&'static str, String); 1],
        Json<Vec<crate::knowledge::Known>>,
    ),
    StatusCode,
> {
    use crate::knowledge::{LIST_MAX, Listing, Window};

    let mut limit = LIST_MAX;
    let mut observations = false;
    let scope = match (narrow.scope_kind, narrow.scope_id) {
        (Some(kind), None) if kind == "observation" => {
            observations = true;
            limit = 100;
            None
        }
        (None, None) => None,
        (Some(kind), Some(id)) => Some(
            refinement_target(&format!("{kind}:{id}")).ok_or(StatusCode::UNPROCESSABLE_ENTITY)?,
        ),
        _ => return Err(StatusCode::UNPROCESSABLE_ENTITY),
    };
    let listing = match &scope {
        Some(scope) => Listing::Scope(scope),
        None if observations => Listing::Observations,
        None => Listing::Everything,
    };
    let window = Window {
        live: narrow.live.unwrap_or(false),
        limit: narrow.limit.unwrap_or(limit),
        offset: narrow.offset.unwrap_or(0),
    };
    let (rows, total) = crate::knowledge::list(&state.pool, listing, window)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "listing refinements failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    Ok(([(TOTAL_COUNT_HEADER, total.to_string())], Json(rows)))
}

#[derive(serde::Deserialize)]
pub(super) struct KnowledgeRelatedQuery {
    pub(super) limit: Option<i64>,
}

/// `GET /knowledge/{id}/related?limit=` — the live lessons whose embedding is closest to this one.
pub(super) async fn get_knowledge_related(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<KnowledgeRelatedQuery>,
) -> Result<Json<crate::knowledge::related::Related>, StatusCode> {
    crate::knowledge::related::related(&state.pool, id, clamp_related_limit(query.limit))
        .await
        .map_err(|error| {
            tracing::warn!(knowledge_id = id, %error, "relating a lesson failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

#[derive(serde::Deserialize)]
pub(super) struct KnowledgeRelatedPairsQuery {
    pub(super) per_item: Option<i64>,
}

/// `GET /knowledge/related?per_item=` — the closest pairs of live lessons, by embedding.
pub(super) async fn get_knowledge_related_pairs(
    State(state): State<AppState>,
    Query(query): Query<KnowledgeRelatedPairsQuery>,
) -> Result<Json<crate::knowledge::related::Pairs>, StatusCode> {
    use crate::knowledge::related::{DEFAULT_PER_ITEM, MAX_PER_ITEM};

    let per_item = query
        .per_item
        .unwrap_or(DEFAULT_PER_ITEM)
        .clamp(1, MAX_PER_ITEM) as usize;
    crate::knowledge::related::pairs(&state.pool, per_item)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "relating the lessons failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// The owner takes back a refusal or a revert. Answers the status the lesson returned to.
pub(super) async fn restore_knowledge(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    use crate::knowledge::RestoreError;

    let pool = state.pool.clone();
    let failed = || {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({})),
        )
    };
    let restored = uncancellable(async move { crate::knowledge::restore(&pool, id).await })
        .await
        .map_err(|_| failed())?;
    match restored {
        Ok(status) => Ok(Json(serde_json::json!({ "status": status }))),
        Err(RestoreError::NotFound) => Err((StatusCode::NOT_FOUND, Json(serde_json::json!({})))),
        Err(RestoreError::NotRestorable) => Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": "not_restorable" })),
        )),
        Err(RestoreError::Replaced(by)) => Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": "replaced", "replaced_by": by })),
        )),
        Err(RestoreError::Store(error)) => {
            tracing::warn!(knowledge_id = id, %error, "restoring a lesson failed");
            Err(failed())
        }
    }
}

/// One refinement, read the way a person decides about it: the text, every decision it has been
/// through, what it replaced, and what replaced it.
///
/// The chain is what `GET /knowledge` cannot give: what it said before a change.
pub(super) async fn get_knowledge(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<crate::knowledge::History>, StatusCode> {
    match crate::knowledge::history(&state.pool, id).await {
        Ok(Some(history)) => Ok(Json(history)),
        Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::warn!(knowledge_id = id, %error, "reading the history of what is known failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Taking one back, which is what makes approving safe.
pub(super) async fn revert_knowledge(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(request): Json<RevertKnowledgeRequest>,
) -> Result<StatusCode, StatusCode> {
    let note = request
        .note
        .unwrap_or_else(|| "reverted by the owner".to_owned());
    match crate::knowledge::revert(&state.pool, id, &note).await {
        // 409, not 404: the row may exist and simply not be active.
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(StatusCode::CONFLICT),
        Err(error) => {
            tracing::warn!(knowledge_id = id, %error, "reverting what is known failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[derive(serde::Deserialize)]
pub(super) struct ApproveKnowledgeRequest {
    /// The folder the owner chose; absent keeps the proposed one.
    pub(super) folder_id: Option<i64>,
}

/// The owner's yes to a proposed lesson, by the lesson's id. A refused folder approves nothing.
pub(super) async fn approve_knowledge(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(request): Json<ApproveKnowledgeRequest>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    use crate::brain_folders::FolderErrorCode;
    use crate::knowledge::{DecisionError, LessonApprovalError};

    let bare = |status: StatusCode| (status, Json(serde_json::json!({})));
    let failed = || bare(StatusCode::INTERNAL_SERVER_ERROR);
    let pool = state.pool.clone();
    let proposal: Option<Option<i64>> =
        sqlx::query_scalar("SELECT proposal_id FROM knowledge WHERE id = ?")
            .bind(id)
            .fetch_optional(&pool)
            .await
            .map_err(|_| failed())?;
    let proposal = proposal
        .ok_or_else(|| bare(StatusCode::NOT_FOUND))?
        .ok_or_else(|| bare(StatusCode::CONFLICT))?;
    let folder = request.folder_id;
    let approved =
        uncancellable(
            async move { crate::knowledge::approve_lesson(&pool, proposal, folder).await },
        )
        .await
        .map_err(|_| failed())?;
    match approved {
        Ok(_) => Ok(StatusCode::NO_CONTENT),
        Err(LessonApprovalError::Folder(error)) => {
            let status = match error.code() {
                FolderErrorCode::NotFound => StatusCode::NOT_FOUND,
                FolderErrorCode::Forbidden => StatusCode::FORBIDDEN,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            Err((status, Json(serde_json::json!(error))))
        }
        Err(LessonApprovalError::Decision(error)) => Err(bare(match error {
            DecisionError::NotFound => StatusCode::NOT_FOUND,
            DecisionError::NotPending => StatusCode::CONFLICT,
            DecisionError::Malformed => StatusCode::UNPROCESSABLE_ENTITY,
        })),
    }
}

/// Keeping a lesson that is on trial, which makes it permanent.
pub(super) async fn confirm_knowledge_trial(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    match crate::knowledge::confirm_trial(&state.pool, id).await {
        // 409: the row may exist and simply not be an active trial row.
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(StatusCode::CONFLICT),
        Err(error) => {
            tracing::warn!(knowledge_id = id, %error, "confirming a lesson on trial failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Withdrawing a lesson that is on trial.
pub(super) async fn retire_knowledge_trial(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    match crate::knowledge::retire_trial(&state.pool, id).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(StatusCode::CONFLICT),
        Err(error) => {
            tracing::warn!(knowledge_id = id, %error, "retiring a lesson on trial failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[derive(serde::Deserialize)]
pub(super) struct RevertKnowledgeRequest {
    pub(super) note: Option<String>,
}

/// `POST /jobs/{id}/notes` — leaves words for whichever of this job's nodes comes next.
///
/// **Admin, by being in no scope table at all.** `auth::permits` is default-deny, so only Control
/// and Admin reach it. It must NOT be added to `RUN_CREATING_ROUTES` (where `POST /jobs` sits): a
/// note adds a second author to work already running past every check its creation went through,
/// which is also why `POST /runs/{id}/message` is kept out of that table.
///
/// The author is [`notes::OWNER`] and never a body field: a note that could name its author is the
/// first half of a run leaving notes for another run.
///
/// 201, not 204: the note has an id, appears in `GET /jobs/{id}` while it waits, and records the
/// run that read it. It only acknowledges acceptance; nothing has read it yet.
///
/// A note on an already finished job is accepted and never delivered; the job detail shows it undelivered.
pub(super) async fn post_job_note(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(request): Json<LeaveNoteRequest>,
) -> Result<(StatusCode, Json<LeaveNoteResponse>), StatusCode> {
    // A note with no words would be a queue entry that delivers nothing.
    let body = request.body.trim();
    if body.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }

    // Asked before the insert so a missing job is a 404, not a foreign-key 500.
    let job: Option<i64> = sqlx::query_scalar("SELECT id FROM jobs WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .map_err(|error| {
            tracing::warn!(job_id = id, %error, "reading a job to leave a note on it failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    if job.is_none() {
        return Err(StatusCode::NOT_FOUND);
    }

    crate::notes::leave(&state.pool, id, body, crate::notes::OWNER)
        .await
        .map(|note_id| (StatusCode::CREATED, Json(LeaveNoteResponse { note_id })))
        .map_err(|error| {
            tracing::warn!(job_id = id, %error, "leaving a note on a job failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// Body of `POST /owner-notes`. The field is `note_text` in Rust so the redact scan keeps it out of
/// any tracing call, and `text` on the wire. No `author`: a note is the owner's by construction.
#[derive(serde::Deserialize)]
pub(super) struct PostOwnerNoteRequest {
    #[serde(rename = "text")]
    pub(super) note_text: String,
    pub(super) origin: Option<String>,
}

#[derive(serde::Deserialize)]
pub(super) struct PatchOwnerNoteRequest {
    #[serde(rename = "text")]
    pub(super) note_text: Option<String>,
    pub(super) state: Option<String>,
}

#[derive(serde::Deserialize)]
pub(super) struct OwnerNoteListQuery {
    pub(super) state: Option<String>,
}

#[derive(serde::Deserialize)]
pub(super) struct OwnerNoteSearchQuery {
    pub(super) q: Option<String>,
}

#[derive(serde::Deserialize)]
pub(super) struct OwnerNoteGraphQuery {
    pub(super) include_archived: Option<bool>,
}

#[derive(serde::Deserialize)]
pub(super) struct PostOwnerNoteLinkRequest {
    pub(super) link_type: String,
    pub(super) target_kind: String,
    pub(super) target_ref: String,
}

/// Body of `POST /owner-notes/{id}/teach`. Every field is optional: the kind defaults to `memory`
/// and the title to the note's first line.
#[derive(serde::Deserialize)]
pub(super) struct TeachOwnerNoteRequest {
    pub(super) kind: Option<String>,
    pub(super) title: Option<String>,
    pub(super) project_id: Option<String>,
}

/// The status a note failure answers with. Never logs the text: only the id and the database error.
pub(super) fn owner_note_status(
    error: &crate::owner_notes::NoteError,
    note_id: Option<i64>,
) -> StatusCode {
    use crate::owner_notes::NoteError;
    match error {
        NoteError::Empty | NoteError::UnknownOrigin | NoteError::UnknownState => {
            StatusCode::BAD_REQUEST
        }
        NoteError::NotFound => StatusCode::NOT_FOUND,
        NoteError::Db(error) => {
            tracing::warn!(note_id, %error, "an owner note operation failed");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

pub(super) fn owner_note_db_status(error: &sqlx::Error, note_id: Option<i64>) -> StatusCode {
    tracing::warn!(note_id, %error, "reading the owner notes failed");
    StatusCode::INTERNAL_SERVER_ERROR
}

pub(super) async fn post_owner_note(
    State(state): State<AppState>,
    Json(request): Json<PostOwnerNoteRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), StatusCode> {
    let origin = request.origin.as_deref().unwrap_or("shell");
    let id = crate::owner_notes::create(&state.pool, &request.note_text, origin)
        .await
        .map_err(|error| owner_note_status(&error, None))?;
    Ok((StatusCode::CREATED, Json(serde_json::json!({ "id": id }))))
}

pub(super) async fn list_owner_notes(
    State(state): State<AppState>,
    Query(query): Query<OwnerNoteListQuery>,
) -> Result<Json<Vec<crate::owner_notes::OwnerNote>>, StatusCode> {
    use crate::owner_notes::StateFilter;
    let filter = match query.state.as_deref() {
        None | Some("active") => StateFilter::Active,
        Some("archived") => StateFilter::Archived,
        Some("all") => StateFilter::All,
        Some(_) => return Err(StatusCode::BAD_REQUEST),
    };
    crate::owner_notes::list(&state.pool, filter)
        .await
        .map(Json)
        .map_err(|error| owner_note_status(&error, None))
}

pub(super) async fn search_owner_notes(
    State(state): State<AppState>,
    Query(query): Query<OwnerNoteSearchQuery>,
) -> Result<Json<Vec<crate::owner_notes::OwnerNote>>, StatusCode> {
    crate::owner_notes::search(&state.pool, query.q.as_deref().unwrap_or(""))
        .await
        .map(Json)
        .map_err(|error| owner_note_status(&error, None))
}

pub(super) async fn get_owner_note(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let note = crate::owner_notes::get(&state.pool, id)
        .await
        .map_err(|error| owner_note_status(&error, Some(id)))?;
    let links_out = crate::owner_notes::links_out(&state.pool, id)
        .await
        .map_err(|error| owner_note_db_status(&error, Some(id)))?;
    let links_in = crate::owner_notes::links_in(&state.pool, "note", &id.to_string())
        .await
        .map_err(|error| owner_note_db_status(&error, Some(id)))?;
    let events = crate::owner_notes::events(&state.pool, id)
        .await
        .map_err(|error| owner_note_status(&error, Some(id)))?;
    Ok(Json(serde_json::json!({
        "note": note,
        "links_out": links_out,
        "links_in": links_in,
        "events": events,
    })))
}

pub(super) async fn patch_owner_note(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(request): Json<PatchOwnerNoteRequest>,
) -> Result<Json<crate::owner_notes::OwnerNote>, StatusCode> {
    crate::owner_notes::update(
        &state.pool,
        id,
        request.note_text.as_deref(),
        request.state.as_deref(),
    )
    .await
    .map(Json)
    .map_err(|error| owner_note_status(&error, Some(id)))
}

/// Whether a project id is on the roster. Roster failures are a 500, never "absent".
pub(super) async fn owner_note_project_exists(
    state: &AppState,
    project_id: &str,
) -> Result<bool, StatusCode> {
    let roster = crate::governance::autopilot::project_roster(&state.pool)
        .await
        .map_err(|error| owner_note_db_status(&error, None))?;
    Ok(roster
        .iter()
        .any(|project| project.project_id == project_id))
}

/// Whether a path names a file under the files root.
pub(super) fn owner_note_file_exists(state: &AppState, path: &str) -> Result<bool, StatusCode> {
    let root = files_root(state)?;
    Ok(crate::files::resolve_file(root, path).is_ok_and(|target| target.is_file()))
}

pub(super) async fn post_owner_note_link(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(request): Json<PostOwnerNoteLinkRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, String)> {
    use crate::owner_notes::LinkError;
    let target_ref = request.target_ref.trim();
    crate::owner_notes::link_allowed(&request.link_type, &request.target_kind, id, target_ref)
        .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?;

    let exists = match request.target_kind.as_str() {
        "project" => owner_note_project_exists(&state, target_ref)
            .await
            .map_err(|status| (status, String::new()))?,
        "file" => {
            owner_note_file_exists(&state, target_ref).map_err(|status| (status, String::new()))?
        }
        kind => crate::owner_notes::target_exists(&state.pool, kind, target_ref)
            .await
            .map_err(|error| (owner_note_db_status(&error, Some(id)), String::new()))?
            .unwrap_or(false),
    };
    if !exists {
        return Err((StatusCode::NOT_FOUND, "that target does not exist".into()));
    }

    match crate::owner_notes::add_link(
        &state.pool,
        id,
        &request.link_type,
        &request.target_kind,
        target_ref,
    )
    .await
    {
        Ok(link_id) => Ok((
            StatusCode::CREATED,
            Json(serde_json::json!({ "id": link_id })),
        )),
        Err(LinkError::Duplicate) => Err((StatusCode::CONFLICT, LinkError::Duplicate.to_string())),
        Err(LinkError::NotFound) => Err((StatusCode::NOT_FOUND, "note not found".into())),
        Err(LinkError::Db(error)) => Err((owner_note_db_status(&error, Some(id)), String::new())),
        Err(other) => Err((StatusCode::BAD_REQUEST, other.to_string())),
    }
}

/// Teaching a note: it becomes a `proposed` lesson owned by the owner, and reaches no prompt until
/// the proposal is approved through `POST /proposals/{id}/approve`.
pub(super) async fn post_owner_note_teach(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(request): Json<TeachOwnerNoteRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    use crate::owner_notes::TeachError;
    let kind = crate::knowledge::Kind::parse(request.kind.as_deref().unwrap_or("memory"))
        .ok_or_else(|| refusal(StatusCode::BAD_REQUEST, "unknown_kind"))?;
    // A lesson scoped to a project nobody has is one no run's scope chain ever reads.
    if let Some(project_id) = request.project_id.as_deref() {
        let known = owner_note_project_exists(&state, project_id)
            .await
            .map_err(|status| refusal(status, "internal"))?;
        if !known {
            return Err(refusal(StatusCode::BAD_REQUEST, "unknown_project"));
        }
    }
    match crate::owner_notes::teach(
        &state.pool,
        id,
        kind,
        request.title.as_deref(),
        request.project_id.as_deref(),
    )
    .await
    {
        Ok((knowledge_id, proposal_id, link_id)) => Ok((
            StatusCode::CREATED,
            Json(serde_json::json!({
                "knowledge_id": knowledge_id,
                "proposal_id": proposal_id,
                "link_id": link_id,
            })),
        )),
        Err(TeachError::NotFound) => Err(refusal(StatusCode::NOT_FOUND, "not_found")),
        Err(TeachError::Archived) => Err(refusal(StatusCode::CONFLICT, "archived")),
        Err(TeachError::AlreadyTaught) => Err(refusal(StatusCode::CONFLICT, "already_taught")),
        // Only the id and the error: the note's text never reaches a log line.
        Err(error) => {
            tracing::warn!(note_id = id, %error, "teaching an owner note failed");
            Err(refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal"))
        }
    }
}

pub(super) async fn delete_owner_note_link(
    State(state): State<AppState>,
    Path(link_id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    use crate::owner_notes::LinkError;
    match crate::owner_notes::remove_link(&state.pool, link_id).await {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(LinkError::NotFound) => Err(StatusCode::NOT_FOUND),
        Err(LinkError::Db(error)) => Err(owner_note_db_status(&error, None)),
        Err(_) => Err(StatusCode::BAD_REQUEST),
    }
}

#[derive(serde::Deserialize)]
pub(super) struct CaptureListQuery {
    pub(super) state: Option<String>,
}

pub(super) async fn get_capture_requests(
    State(state): State<AppState>,
    Query(query): Query<CaptureListQuery>,
) -> Result<Json<Vec<crate::capture::CaptureRequest>>, (StatusCode, Json<serde_json::Value>)> {
    let listing = match query.state.as_deref() {
        None => crate::capture::Listing::Open,
        Some(s) => crate::capture::Listing::parse(s)
            .ok_or_else(|| refusal(StatusCode::BAD_REQUEST, "unknown_state"))?,
    };
    crate::capture::list(&state.pool, listing, chrono::Utc::now())
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "listing capture requests failed");
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal")
        })
}

/// The digests of the last 14 local days (today included), newest first.
pub(super) async fn get_capture_digests(
    State(state): State<AppState>,
) -> Result<Json<Vec<crate::capture::digest::DigestRow>>, (StatusCode, Json<serde_json::Value>)> {
    let since = (chrono::Local::now() - chrono::Duration::days(13))
        .format("%Y-%m-%d")
        .to_string();
    crate::capture::digest::list(&state.pool, &since)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "listing capture digests failed");
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal")
        })
}

pub(super) async fn post_capture_dismiss(
    State(state): State<AppState>,
    Path(job_id): Path<i64>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    use crate::capture::CaptureError;
    let dismissed = crate::capture::retry_busy(
        crate::capture::BUSY_ATTEMPTS,
        crate::capture::BUSY_PAUSE,
        |error: &CaptureError| matches!(error, CaptureError::Db(db) if crate::capture::is_busy(db)),
        || crate::capture::dismiss(&state.pool, job_id, chrono::Utc::now()),
    )
    .await;
    match dismissed {
        Ok(()) => Ok(StatusCode::OK),
        Err(CaptureError::NotFound) => Err(refusal(StatusCode::NOT_FOUND, "not_found")),
        Err(CaptureError::Closed) => Err(refusal(StatusCode::CONFLICT, "closed")),
        Err(CaptureError::Db(error)) => {
            tracing::warn!(job_id, %error, "dismissing a capture request failed");
            Err(refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal"))
        }
    }
}

#[derive(serde::Deserialize)]
pub(super) struct CaptureAnswerRequest {
    #[serde(rename = "text")]
    pub(super) note_text: String,
    pub(super) origin: Option<String>,
}

/// The owner's answer becomes a note linked to the job; it also closes the request when it is
/// still open and re-enqueues the job for a new reading (`requeued`). A late answer keeps its note
/// and is re-enqueued too, up to the per-job ceiling.
pub(super) async fn post_capture_answer(
    State(state): State<AppState>,
    Path(job_id): Path<i64>,
    Json(body): Json<CaptureAnswerRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    use crate::capture::AnswerError;
    let origin = body.origin.as_deref().unwrap_or("shell");
    let (note_id, requeued) =
        match crate::capture::answer(&state.pool, job_id, &body.note_text, origin).await {
            Ok(done) => done,
            Err(AnswerError::NotFound) => return Err(refusal(StatusCode::NOT_FOUND, "not_found")),
            Err(AnswerError::Empty) => return Err(refusal(StatusCode::BAD_REQUEST, "empty_text")),
            Err(AnswerError::UnknownOrigin) => {
                return Err(refusal(StatusCode::BAD_REQUEST, "unknown_origin"));
            }
            Err(error @ (AnswerError::Db(_) | AnswerError::Internal(_))) => {
                tracing::warn!(job_id, ?error, "answering a capture request failed");
                return Err(refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal"));
            }
        };
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "note_id": note_id, "requeued": requeued })),
    ))
}

/// The graph: notes, the links between them and what they point at. Only entities some link
/// references are returned as targets — the rest of the house is not a node.
pub(super) async fn get_owner_notes_graph(
    State(state): State<AppState>,
    Query(query): Query<OwnerNoteGraphQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    use crate::owner_notes::StateFilter;
    let include_archived = query.include_archived.unwrap_or(false);
    let filter = if include_archived {
        StateFilter::All
    } else {
        StateFilter::Active
    };
    let notes = crate::owner_notes::list(&state.pool, filter)
        .await
        .map_err(|error| owner_note_status(&error, None))?;
    let shown: std::collections::HashSet<i64> = notes.iter().map(|note| note.id).collect();
    let links: Vec<_> = crate::owner_notes::all_links(&state.pool)
        .await
        .map_err(|error| owner_note_db_status(&error, None))?
        .into_iter()
        .filter(|link| shown.contains(&link.note_id))
        .collect();

    let mut wanted: Vec<(&str, &str)> = Vec::new();
    for link in &links {
        let pair = (link.target_kind.as_str(), link.target_ref.as_str());
        if !wanted.contains(&pair) {
            wanted.push(pair);
        }
    }
    let mut targets = crate::owner_notes::resolve_sql_labels(&state.pool, &wanted)
        .await
        .map_err(|error| owner_note_db_status(&error, None))?;

    let roster = if targets.iter().any(|target| target.kind == "project") {
        crate::governance::autopilot::project_roster(&state.pool)
            .await
            .map_err(|error| owner_note_db_status(&error, None))?
    } else {
        Vec::new()
    };
    for target in &mut targets {
        match target.kind.as_str() {
            "project" => {
                target.missing = !roster
                    .iter()
                    .any(|project| project.project_id == target.r#ref);
                target.label = Some(target.r#ref.clone());
            }
            "file" => {
                // No files root, or a path that no longer resolves, is a missing file here and not
                // an error: the graph must still draw.
                target.missing = !owner_note_file_exists(&state, &target.r#ref).unwrap_or(false);
                target.label = Some(target.r#ref.clone());
            }
            "job" => {
                // `prompt` is nullable on old rows, so the outer Option is "row gone" and the
                // inner one "no prompt to quote".
                let row = match target.r#ref.trim().parse::<i64>() {
                    Ok(id) => sqlx::query_scalar::<_, Option<String>>(
                        "SELECT prompt FROM jobs WHERE id = ?",
                    )
                    .bind(id)
                    .fetch_optional(&state.pool)
                    .await
                    .map_err(|error| owner_note_db_status(&error, None))?,
                    Err(_) => None,
                };
                target.missing = row.is_none();
                target.label = row.map(|prompt| {
                    let first: String = prompt
                        .as_deref()
                        .and_then(|text| text.lines().next())
                        .unwrap_or("")
                        .chars()
                        .take(60)
                        .collect();
                    if first.is_empty() {
                        format!("job #{}", target.r#ref)
                    } else {
                        format!("job #{} \u{2014} {first}", target.r#ref)
                    }
                });
            }
            _ => {}
        }
    }
    Ok(Json(serde_json::json!({
        "notes": notes,
        "links": links,
        "targets": targets,
    })))
}

#[derive(serde::Deserialize)]
pub(super) struct OwnerNoteByTargetQuery {
    pub(super) kind: String,
    #[serde(rename = "ref")]
    pub(super) target_ref: String,
}

/// `GET /owner-notes/by-target?kind=&ref=` — the notes pinned to one target, active first. The
/// target is not looked up, so a gone target still lists the notes written about it.
pub(super) async fn get_owner_notes_by_target(
    State(state): State<AppState>,
    Query(query): Query<OwnerNoteByTargetQuery>,
) -> Result<Json<Vec<crate::owner_notes::related::TargetNote>>, (StatusCode, String)> {
    use crate::owner_notes::LinkError;
    crate::owner_notes::related::by_target(&state.pool, &query.kind, &query.target_ref)
        .await
        .map(Json)
        .map_err(|error| match error {
            LinkError::Db(error) => (owner_note_db_status(&error, None), String::new()),
            other => (StatusCode::BAD_REQUEST, other.to_string()),
        })
}

#[derive(serde::Deserialize)]
pub(super) struct OwnerNoteRelatedQuery {
    pub(super) limit: Option<i64>,
}

/// How many related notes `GET /owner-notes/{id}/related` returns when `limit` is absent.
const RELATED_DEFAULT_LIMIT: i64 = 8;
/// The most it ever returns, whatever `limit` asks for.
const RELATED_MAX_LIMIT: i64 = 20;

fn clamp_related_limit(limit: Option<i64>) -> usize {
    limit
        .unwrap_or(RELATED_DEFAULT_LIMIT)
        .clamp(1, RELATED_MAX_LIMIT) as usize
}

/// `GET /owner-notes/{id}/related?limit=` — the active notes most like this one, best first.
pub(super) async fn get_owner_note_related(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<OwnerNoteRelatedQuery>,
) -> Result<Json<Vec<crate::owner_notes::related::Related>>, StatusCode> {
    crate::owner_notes::related::related(&state.pool, id, clamp_related_limit(query.limit))
        .await
        .map(Json)
        .map_err(|error| owner_note_status(&error, Some(id)))
}

/// `GET /owner-notes/review` — the review of the current ISO week, in local time.
pub(super) async fn get_owner_notes_review(
    State(state): State<AppState>,
) -> Result<Json<crate::owner_notes::review::Review>, StatusCode> {
    crate::owner_notes::review::weekly_review(&state.pool, chrono::Local::now())
        .await
        .map(Json)
        .map_err(|error| owner_note_db_status(&error, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    // `channels::testkit` is `#[cfg(test)]` in the lib and does not exist when the bin's tests
    // compile; the `mod http` tests build their state with `http::tests::test_state`.
    async fn state() -> AppState {
        super::super::tests::test_state().await
    }

    async fn note(state: &AppState, text: &str) -> i64 {
        crate::owner_notes::create(&state.pool, text, "shell")
            .await
            .unwrap()
    }

    /// A pending lesson an agent proposed into the Inbox.
    async fn agent_lesson(state: &AppState) -> i64 {
        let who = crate::brain_folders::Who::Agent("run-7".to_owned());
        let written = crate::brain_tree::write(&state.pool, &who, "", "Title", "body", None)
            .await
            .unwrap();
        written.path.rsplit_once("~k").unwrap().1.parse().unwrap()
    }

    async fn approve_into(state: &AppState, id: i64, folder_id: Option<i64>) -> StatusCode {
        approve_knowledge(
            State(state.clone()),
            Path(id),
            Json(ApproveKnowledgeRequest { folder_id }),
        )
        .await
        .unwrap_or_else(|(status, _)| status)
    }

    /// The lesson's status and folder, its proposal's status, and the owner's folder events.
    async fn decided(state: &AppState, id: i64) -> (String, i64, String, i64) {
        sqlx::query_as(
            "SELECT k.status, k.folder_id, p.status,
                    (SELECT COUNT(*) FROM brain_folder_events WHERE who = 'owner')
               FROM knowledge k JOIN proposals p ON p.id = k.proposal_id WHERE k.id = ?",
        )
        .bind(id)
        .fetch_one(&state.pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn approving_with_a_changed_folder_files_the_lesson_there_as_the_owner() {
        let state = state().await;
        let id = agent_lesson(&state).await;
        let owner = crate::brain_folders::Who::Owner;
        // Closed to agents: the owner's own choice does not need it open.
        let folder = crate::brain_folders::create_folder(&state.pool, &owner, None, "Chosen")
            .await
            .unwrap();
        let (_, _, _, events) = decided(&state, id).await;

        assert_eq!(
            approve_into(&state, id, Some(folder)).await,
            StatusCode::NO_CONTENT
        );

        assert_eq!(
            decided(&state, id).await,
            (
                "active".to_owned(),
                folder,
                "approved".to_owned(),
                events + 1
            )
        );
    }

    #[tokio::test]
    async fn approving_into_a_folder_that_takes_no_lesson_approves_nothing() {
        let state = state().await;
        let id = agent_lesson(&state).await;
        let projects: i64 =
            sqlx::query_scalar("SELECT id FROM brain_folders WHERE parent_id IS NULL AND name = ?")
                .bind(crate::brain_folders::PROJECTS_NAME)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        let before = decided(&state, id).await;

        assert_eq!(
            approve_into(&state, id, Some(9999)).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            approve_into(&state, id, Some(projects)).await,
            StatusCode::FORBIDDEN
        );

        assert_eq!(decided(&state, id).await, before);
        assert_eq!(before.2, "pending");
    }

    #[tokio::test]
    async fn approving_without_a_folder_keeps_the_proposed_one() {
        let state = state().await;
        let id = agent_lesson(&state).await;
        let (_, proposed, _, events) = decided(&state, id).await;

        assert_eq!(approve_into(&state, id, None).await, StatusCode::NO_CONTENT);
        assert_eq!(
            decided(&state, id).await,
            ("active".to_owned(), proposed, "approved".to_owned(), events)
        );
        assert_eq!(approve_into(&state, id, None).await, StatusCode::CONFLICT);
    }

    async fn listed(state: &AppState, live: bool, limit: i64) -> (String, Vec<i64>) {
        let narrow = KnowledgeNarrow {
            scope_kind: None,
            scope_id: None,
            limit: Some(limit),
            offset: None,
            live: Some(live),
        };
        let (headers, Json(rows)) = list_knowledge(State(state.clone()), Query(narrow))
            .await
            .unwrap();
        (
            headers[0].1.clone(),
            rows.iter().map(|row| row.id).collect(),
        )
    }

    #[tokio::test]
    async fn the_list_says_how_many_rows_there_are_and_can_leave_out_the_ended_ones() {
        let state = state().await;
        let first = agent_lesson(&state).await;
        let second = agent_lesson(&state).await;
        sqlx::query("UPDATE knowledge SET status = 'archived' WHERE id = ?")
            .bind(second)
            .execute(&state.pool)
            .await
            .unwrap();

        assert_eq!(
            listed(&state, false, 1).await,
            ("2".to_owned(), vec![second])
        );
        assert_eq!(
            listed(&state, true, 500).await,
            ("1".to_owned(), vec![first])
        );
    }

    #[tokio::test]
    async fn restoring_returns_a_refused_or_reverted_lesson_to_where_it_was() {
        let state = state().await;
        let id = agent_lesson(&state).await;
        let proposal = |state: AppState| async move {
            sqlx::query_scalar::<_, i64>("SELECT proposal_id FROM knowledge WHERE id = ?")
                .bind(id)
                .fetch_one(&state.pool)
                .await
                .unwrap()
        };
        let restored = |state: AppState| async move {
            match restore_knowledge(State(state), Path(id)).await {
                Ok(Json(body)) => body["status"].as_str().unwrap().to_owned(),
                Err((status, _)) => status.as_u16().to_string(),
            }
        };
        assert_eq!(restored(state.clone()).await, "409");

        let refused = proposal(state.clone()).await;
        crate::knowledge::reject(&state.pool, refused)
            .await
            .unwrap();
        assert_eq!(restored(state.clone()).await, "proposed");
        assert_ne!(proposal(state.clone()).await, refused);

        assert_eq!(approve_into(&state, id, None).await, StatusCode::NO_CONTENT);
        assert!(
            crate::knowledge::revert(&state.pool, id, "no")
                .await
                .unwrap()
        );
        assert_eq!(restored(state.clone()).await, "active");

        // A successor that took effect keeps the old text out.
        assert!(
            crate::knowledge::revert(&state.pool, id, "no")
                .await
                .unwrap()
        );
        let newer = agent_lesson(&state).await;
        sqlx::query(
            "UPDATE knowledge SET supersedes = ?, status = 'active', activated_at = created_at
              WHERE id = ?",
        )
        .bind(id)
        .bind(newer)
        .execute(&state.pool)
        .await
        .unwrap();
        assert_eq!(restored(state.clone()).await, "409");
    }

    async fn embed_lesson(state: &AppState, id: i64) {
        let mut conn = state.pool.acquire().await.unwrap();
        crate::embed::store_in(&mut conn, id, "m", &[1.0, 0.0])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_lesson_answers_its_neighbours_labelled_as_computed_or_404() {
        let state = state().await;
        let first = agent_lesson(&state).await;
        let second = agent_lesson(&state).await;
        embed_lesson(&state, first).await;
        embed_lesson(&state, second).await;
        let query = || Query(KnowledgeRelatedQuery { limit: None });

        let Json(found) = get_knowledge_related(State(state.clone()), Path(first), query())
            .await
            .unwrap();
        let value = serde_json::to_value(&found).unwrap();
        assert_eq!(value["basis"], "computed_similarity");
        assert_eq!(value["related"].as_array().unwrap().len(), 1);
        assert_eq!(value["related"][0]["lesson"]["id"], second);
        assert_eq!(value["related"][0]["similarity"], 1.0);

        let status = get_knowledge_related(State(state), Path(9999), query())
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_related_pairs_name_both_lessons_and_hold_the_per_item_cap() {
        let state = state().await;
        let first = agent_lesson(&state).await;
        let second = agent_lesson(&state).await;
        embed_lesson(&state, first).await;
        embed_lesson(&state, second).await;

        let Json(found) = get_knowledge_related_pairs(
            State(state),
            Query(KnowledgeRelatedPairsQuery {
                per_item: Some(1000),
            }),
        )
        .await
        .unwrap();
        let value = serde_json::to_value(&found).unwrap();
        assert_eq!(value["basis"], "computed_similarity");
        assert_eq!(value["per_item"], 5);
        assert_eq!(value["compared"], 2);
        assert_eq!(value["pairs"].as_array().unwrap().len(), 1);
        assert_eq!(value["pairs"][0]["a"], first);
        assert_eq!(value["pairs"][0]["b"], second);
    }

    fn by_target_query(kind: &str, target_ref: &str) -> Query<OwnerNoteByTargetQuery> {
        Query(OwnerNoteByTargetQuery {
            kind: kind.to_owned(),
            target_ref: target_ref.to_owned(),
        })
    }

    #[test]
    fn the_related_limit_defaults_to_eight_and_stays_within_one_to_twenty() {
        assert_eq!(clamp_related_limit(None), 8);
        assert_eq!(clamp_related_limit(Some(5)), 5);
        assert_eq!(clamp_related_limit(Some(0)), 1);
        assert_eq!(clamp_related_limit(Some(-3)), 1);
        assert_eq!(clamp_related_limit(Some(20)), 20);
        assert_eq!(clamp_related_limit(Some(21)), 20);
        assert_eq!(clamp_related_limit(Some(i64::MAX)), 20);
    }

    #[tokio::test]
    async fn by_target_refuses_an_unknown_kind_with_a_400_and_its_reason() {
        let state = state().await;
        let (status, body) =
            get_owner_notes_by_target(State(state), by_target_query("planet", "mars"))
                .await
                .unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, "unknown target kind");
    }

    #[tokio::test]
    async fn by_target_lists_the_linked_notes_in_the_contract_shape() {
        let state = state().await;
        let linked = note(&state, "about the project").await;
        note(&state, "about nothing").await;
        let link_id =
            crate::owner_notes::add_link(&state.pool, linked, "relates", "project", "nucleos")
                .await
                .unwrap();

        let Json(listed) =
            get_owner_notes_by_target(State(state.clone()), by_target_query("project", "nucleos"))
                .await
                .unwrap();
        let value = serde_json::to_value(&listed).unwrap();
        assert_eq!(value.as_array().unwrap().len(), 1);
        assert_eq!(value[0]["note"]["id"], linked);
        assert_eq!(value[0]["note"]["text"], "about the project");
        assert_eq!(value[0]["link_id"], link_id);
        assert_eq!(value[0]["link_type"], "relates");

        // A target nobody links to answers an empty list, not an error.
        let Json(none) =
            get_owner_notes_by_target(State(state), by_target_query("project", "gone"))
                .await
                .unwrap();
        assert!(none.is_empty());
    }

    #[tokio::test]
    async fn related_answers_404_for_an_unknown_note() {
        let state = state().await;
        let status = get_owner_note_related(
            State(state),
            Path(9999),
            Query(OwnerNoteRelatedQuery { limit: None }),
        )
        .await
        .unwrap_err();
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn related_finds_a_note_sharing_a_target_and_never_the_note_itself() {
        let state = state().await;
        let first = note(&state, "pinned to the project").await;
        let second = note(&state, "also pinned there").await;
        for id in [first, second] {
            crate::owner_notes::add_link(&state.pool, id, "relates", "project", "nucleos")
                .await
                .unwrap();
        }

        let Json(related) = get_owner_note_related(
            State(state),
            Path(first),
            Query(OwnerNoteRelatedQuery { limit: Some(1000) }),
        )
        .await
        .unwrap();
        let value = serde_json::to_value(&related).unwrap();
        let ids: Vec<i64> = value
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["note"]["id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, vec![second]);
        assert!(value[0]["score"].as_f64().unwrap() > 0.0);
        assert!(
            value[0]["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .any(|reason| reason == "shared_target")
        );
    }

    #[tokio::test]
    async fn review_answers_the_current_week_in_the_contract_shape() {
        let state = state().await;
        let id = note(&state, "written this week").await;

        let Json(review) = get_owner_notes_review(State(state)).await.unwrap();
        let value = serde_json::to_value(&review).unwrap();
        for key in ["week_start", "week_end"] {
            assert!(
                chrono::DateTime::parse_from_rfc3339(value[key].as_str().unwrap()).is_ok(),
                "{key} is rfc3339"
            );
        }
        assert_eq!(value["created"][0]["id"], id);
        assert_eq!(value["created"][0]["text"], "written this week");
        // No link at all, so the same note is also waiting to be connected.
        assert_eq!(value["unlinked"][0]["id"], id);
        assert!(value["resurfaced"].as_array().unwrap().is_empty());
        assert_eq!(value["waiting_proposals"], 0);
    }
}

#[cfg(test)]
mod voice_origin_tests {
    use super::*;

    async fn pool() -> sqlx::SqlitePool {
        crate::testdb::fresh_pool().await
    }

    async fn insert_job(pool: &sqlx::SqlitePool) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO jobs (project_id, project_root, status, max_items, created_at) \
             VALUES ('p', '/r', 'planning', 3, '2026-12-08T00:00:00Z') RETURNING id",
        )
        .fetch_one(pool)
        .await
        .expect("a job row")
    }

    async fn insert_run(pool: &sqlx::SqlitePool, job_id: Option<i64>) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO runs (prompt, status, created_at, job_id) \
             VALUES ('x', 'queued', '2026-12-08T00:00:00Z', ?) RETURNING id",
        )
        .bind(job_id)
        .fetch_one(pool)
        .await
        .expect("a run row")
    }

    async fn run_origin(pool: &sqlx::SqlitePool, id: i64) -> Option<String> {
        sqlx::query_scalar("SELECT origin FROM runs WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("the run")
    }

    async fn job_origin(pool: &sqlx::SqlitePool, id: i64) -> Option<String> {
        sqlx::query_scalar("SELECT origin FROM jobs WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("the job")
    }

    #[test]
    fn only_the_voice_header_counts() {
        let mut headers = axum::http::HeaderMap::new();
        assert!(!stated_voice(&headers));
        headers.insert(
            crate::execution::runs::ORIGIN_HEADER,
            axum::http::HeaderValue::from_static("shell"),
        );
        assert!(!stated_voice(&headers));
        headers.insert(
            crate::execution::runs::ORIGIN_HEADER,
            axum::http::HeaderValue::from_static("voice"),
        );
        assert!(stated_voice(&headers));
    }

    #[tokio::test]
    async fn a_voice_job_labels_runs_linked_before_and_after_the_label() {
        let pool = pool().await;
        let job = insert_job(&pool).await;
        // The tick won the race: a node exists before `POST /jobs` wrote the label.
        let early = insert_run(&pool, None).await;
        sqlx::query("UPDATE runs SET job_id = ? WHERE id = ?")
            .bind(job)
            .bind(early)
            .execute(&pool)
            .await
            .expect("link the early run");
        assert_eq!(run_origin(&pool, early).await, None);

        tag_job_voice(&pool, job).await;
        assert_eq!(job_origin(&pool, job).await.as_deref(), Some("voice"));
        assert_eq!(run_origin(&pool, early).await.as_deref(), Some("voice"));

        // A node provisioned after the label: linked by UPDATE, as `runs/create.rs` does.
        let linked = insert_run(&pool, None).await;
        sqlx::query("UPDATE runs SET job_id = ? WHERE id = ?")
            .bind(job)
            .bind(linked)
            .execute(&pool)
            .await
            .expect("link the later run");
        assert_eq!(run_origin(&pool, linked).await.as_deref(), Some("voice"));

        // And one inserted with its job id already set.
        let inserted = insert_run(&pool, Some(job)).await;
        assert_eq!(run_origin(&pool, inserted).await.as_deref(), Some("voice"));
    }

    #[tokio::test]
    async fn an_unlabelled_job_leaves_its_runs_null_and_a_stated_origin_stands() {
        let pool = pool().await;
        let job = insert_job(&pool).await;
        let run = insert_run(&pool, Some(job)).await;
        assert_eq!(run_origin(&pool, run).await, None);

        sqlx::query("UPDATE jobs SET origin = 'shell' WHERE id = ?")
            .bind(job)
            .execute(&pool)
            .await
            .expect("label the job");
        // `tag_job_voice` only fills a NULL.
        tag_job_voice(&pool, job).await;
        assert_eq!(job_origin(&pool, job).await.as_deref(), Some("shell"));
    }
}
