//! Autopilot state, kill switches, quota and fleet capacity (`/autopilot/*`, `/quota`, `/fleet/*`, `/concurrency`).

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/autopilot/state",
            get(get_autopilot_state).post(post_autopilot_state),
        )
        .route(
            "/autopilot/judge",
            get(get_autopilot_judge).post(post_autopilot_judge),
        )
        .route(
            "/autopilot/judge-resolve",
            get(get_autopilot_judge_resolve).post(post_autopilot_judge_resolve),
        )
        .route(
            "/autopilot/kill",
            get(get_autopilot_kill).post(post_autopilot_kill),
        )
        .route(
            "/autopilot/kill/scoped",
            get(get_autopilot_kill_scoped).post(post_autopilot_kill_scoped),
        )
        .route(
            "/autopilot/budget",
            get(get_autopilot_budget).post(post_autopilot_budget),
        )
        .route(
            "/autopilot/quota-brake",
            get(get_quota_brake).post(post_quota_brake),
        )
        .route("/autopilot/attention", post(post_attention_heartbeat))
        // How much of each assistant's usage limit is gone. The notch draws this read; the
        // separate quota-brake route owns settings for acting on it.
        //
        // Registered before any shell caller, as the seam test
        // `map::seam::no_screen_in_this_repository_asks_for_a_route_the_daemon_does_not_serve` requires.
        .route("/quota", get(get_quota))
        // The fleet canvas's authority: how much fits, and who is inside it.
        .route("/concurrency", get(get_concurrency))
        // Each concurrency number's mode and live value (`capacity_auto`), and why. Admin by being
        // in no table in `auth.rs`.
        .route("/concurrency/capacity", get(get_capacity))
        // Sets one number's mode, `fixed` or `auto`; the key is a readout key (`slots`, `total`,
        // `wave_workers`, `slots:<project>`). Admin by being in no table in `auth.rs`: it changes
        // how much the fleet runs at once.
        .route("/concurrency/capacity/{key}", put(put_capacity_mode))
        // The slots and gate units a project keeps free from the others (`capacity_reserve`). Admin
        // by being in no table in `auth.rs`: it changes who may start.
        .route("/concurrency/reserve/{project}", put(put_capacity_reserve))
        // The heavy-command budget the runs and verify share: who holds it, who waits. Control/Admin
        // by being in no table in `auth.rs`.
        .route("/admission", get(get_admission))
        // A controller's wave asks here for the slots its workers will hold, keeps them by renewing,
        // and gives them back. Admin by being in no table in `auth.rs`: a read-only key must not
        // take capacity.
        .route("/concurrency/waves", post(post_wave))
        .route("/concurrency/waves/{id}", delete(delete_wave))
        .route("/concurrency/waves/{id}/renew", post(post_wave_renew))
        // Asks that two jobs not run at once. Admin by being in no table in `auth.rs`: it files a
        // request that changes how the fleet schedules.
        .route(
            "/fleet/exclusions",
            get(get_fleet_exclusions).post(post_fleet_exclusion),
        )
        // The literal ahead of `{id}`; matchit prefers it, and they are different methods besides.
        .route(
            "/fleet/exclusions/requests",
            get(get_fleet_exclusion_requests),
        )
        .route("/fleet/exclusions/{id}", delete(delete_fleet_exclusion))
}

#[derive(Deserialize)]
pub(super) struct AutopilotStateRequest {
    pub(super) project_id: String,
    pub(super) mode: String,
    pub(super) project_root: Option<String>,
}

#[derive(serde::Serialize)]
pub(super) struct AutopilotStateResponse {
    pub(super) project_id: String,
    pub(super) mode: Mode,
    /// Present only while some project reserves capacity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) capacity: Option<crate::execution::capacity_reserve::Capacity>,
}

#[derive(Deserialize)]
pub(super) struct AutopilotKillRequest {
    pub(super) engaged: bool,
}

#[derive(Deserialize)]
pub(super) struct ScopedKillRequest {
    pub(super) scope_type: String,
    pub(super) scope_id: String,
    pub(super) engaged: bool,
}

#[derive(serde::Serialize)]
pub(super) struct AutopilotKillResponse {
    pub(super) engaged: bool,
}

#[derive(Deserialize)]
pub(super) struct BudgetRequest {
    pub(super) limit_usd: Option<f64>,
    pub(super) period: String,
    pub(super) hourly_limit_usd: Option<f64>,
    pub(super) per_run_reserve_usd: f64,
    pub(super) time_cost_per_hour_usd: f64,
    /// Absent leaves the relay chain ceiling unchanged.
    #[serde(default)]
    pub(super) relay_chain_limit_usd: Option<f64>,
}

#[derive(serde::Serialize)]
pub(super) struct QuotaBrakeResponse {
    pub(super) enabled: bool,
    pub(super) pause_above_percent_5h: i64,
    pub(super) pause_above_percent_7d: i64,
    pub(super) provider: String,
}

#[derive(Deserialize)]
pub(super) struct QuotaBrakeRequest {
    pub(super) enabled: bool,
    pub(super) pause_above_percent_5h: i64,
    pub(super) pause_above_percent_7d: i64,
}

#[derive(Deserialize)]
pub(super) struct AttentionHeartbeatRequest {
    pub(super) project_id: Option<String>,
}

pub(super) async fn get_autopilot_state(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
) -> Result<Json<AutopilotStateResponse>, StatusCode> {
    let mode = autopilot::project_mode(&state.pool, &query.project_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(AutopilotStateResponse {
        project_id: query.project_id,
        mode,
        capacity: crate::execution::capacity_reserve::capacity(&state.pool).await,
    }))
}

pub(super) async fn post_autopilot_state(
    State(state): State<AppState>,
    Json(body): Json<AutopilotStateRequest>,
) -> Result<Json<AutopilotStateResponse>, axum::response::Response> {
    let mode = Mode::from_db_str(&body.mode).ok_or(StatusCode::BAD_REQUEST.into_response())?;
    let project_root = body.project_root.as_deref().map(std::path::Path::new);
    autopilot::set_project_mode(
        &state.pool,
        state.machine_config_root.as_deref(),
        &body.project_id,
        mode,
        project_root,
    )
    .await
    .map_err(activation_status)?;
    let mode = autopilot::project_mode(&state.pool, &body.project_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;

    Ok(Json(AutopilotStateResponse {
        project_id: body.project_id,
        mode,
        capacity: crate::execution::capacity_reserve::capacity(&state.pool).await,
    }))
}

#[derive(Deserialize)]
pub(super) struct AutopilotJudgeRequest {
    pub(super) project_id: String,
    pub(super) judge: String,
}

#[derive(Serialize)]
pub(super) struct AutopilotJudgeResponse {
    pub(super) project_id: String,
    pub(super) judge: crate::judge::JudgeMode,
    /// `Some` when this project's `autopilot.yaml` cannot be read, which leaves the judge without
    /// effect (every call falls back to the classifier).
    pub(super) rules_error: Option<String>,
    /// How far the project is from being allowed to enforce, with the classes beside it.
    pub(super) readiness: crate::judge::JudgeReadiness,
}

/// One project's judge, as both handlers answer it. A readiness that cannot be read is a 500, like
/// the mode: a panel shown a made-up zero would read "nothing reviewed yet".
pub(super) async fn judge_status(
    state: &AppState,
    project_id: String,
) -> Result<AutopilotJudgeResponse, StatusCode> {
    let judge = autopilot::autopilot_judge_mode(&state.pool, &project_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let readiness = crate::judge::readiness(&state.pool, &project_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let rules_error = crate::judge::rules_problem(&project_id);
    Ok(AutopilotJudgeResponse {
        project_id,
        judge,
        rules_error,
        readiness,
    })
}

/// One project's judge setting, on its own route rather than a roster field.
///
/// Admin-only, by appearing in no table in `auth.rs` (not in `READ_ONLY_ROUTES`): it reveals and
/// changes what a model may decide for a project, and default-deny is the safe side of that.
pub(super) async fn get_autopilot_judge(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
) -> Result<Json<AutopilotJudgeResponse>, StatusCode> {
    judge_status(&state, query.project_id).await.map(Json)
}

pub(super) async fn post_autopilot_judge(
    State(state): State<AppState>,
    Json(body): Json<AutopilotJudgeRequest>,
) -> Result<Json<AutopilotJudgeResponse>, (StatusCode, Json<serde_json::Value>)> {
    let judge = crate::judge::JudgeMode::from_db_str(&body.judge)
        .ok_or_else(|| refusal(StatusCode::BAD_REQUEST, "invalid"))?;
    match autopilot::set_project_judge(&state.pool, &body.project_id, judge).await {
        Ok(_) => judge_status(&state, body.project_id)
            .await
            .map(Json)
            .map_err(|status| refusal(status, "internal")),
        Err(autopilot::JudgeActivationError::UnknownProject) => {
            Err(refusal(StatusCode::NOT_FOUND, "unknown_project"))
        }
        Err(autopilot::JudgeActivationError::NotActive) => {
            Err(refusal(StatusCode::CONFLICT, "not_active"))
        }
        Err(autopilot::JudgeActivationError::NotReady { reviewed, agree }) => {
            tracing::info!(
                reviewed,
                agree,
                "enforce refused: the judge's bar is not met"
            );
            Err(refusal(StatusCode::CONFLICT, "not_ready"))
        }
        Err(autopilot::JudgeActivationError::Database(error)) => {
            tracing::warn!(%error, "setting a project's judge failed");
            Err(refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal"))
        }
    }
}

#[derive(Deserialize)]
pub(super) struct JudgeResolveRequest {
    pub(super) project_id: String,
    pub(super) judge_resolve: String,
}

#[derive(Serialize)]
pub(super) struct JudgeResolveResponse {
    pub(super) project_id: String,
    pub(super) judge_resolve: crate::judge::JudgeMode,
    pub(super) readiness: crate::judge::resolve_review::ResolveReadiness,
}

/// One project's resolver setting. Admin-only like `/autopilot/judge`, by appearing
/// in no table in `auth.rs`.
pub(super) async fn get_autopilot_judge_resolve(
    State(state): State<AppState>,
    Query(query): Query<ProjectQuery>,
) -> Result<Json<JudgeResolveResponse>, StatusCode> {
    let judge_resolve = autopilot::autopilot_judge_resolve_mode(&state.pool, &query.project_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let readiness = crate::judge::resolve_review::readiness(&state.pool, &query.project_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(JudgeResolveResponse {
        project_id: query.project_id,
        judge_resolve,
        readiness,
    }))
}

pub(super) async fn post_autopilot_judge_resolve(
    State(state): State<AppState>,
    Json(body): Json<JudgeResolveRequest>,
) -> Result<Json<JudgeResolveResponse>, (StatusCode, Json<serde_json::Value>)> {
    let mode = crate::judge::JudgeMode::from_db_str(&body.judge_resolve)
        .ok_or_else(|| refusal(StatusCode::BAD_REQUEST, "invalid"))?;
    // The bar for `enforce` is applied by `set_project_judge_resolve`, whatever door asks.
    match autopilot::set_project_judge_resolve(&state.pool, &body.project_id, mode).await {
        Ok(judge_resolve) => {
            let readiness = crate::judge::resolve_review::readiness(&state.pool, &body.project_id)
                .await
                .map_err(|_| refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal"))?;
            Ok(Json(JudgeResolveResponse {
                project_id: body.project_id,
                judge_resolve,
                readiness,
            }))
        }
        Err(autopilot::ResolveActivationError::UnknownProject) => {
            Err(refusal(StatusCode::NOT_FOUND, "unknown_project"))
        }
        Err(autopilot::ResolveActivationError::NotActive) => {
            Err(refusal(StatusCode::CONFLICT, "not_active"))
        }
        Err(autopilot::ResolveActivationError::NotReady(readiness)) => {
            tracing::info!(
                reviewed = readiness.reviewed,
                agree = readiness.agree,
                less_cautious = readiness.less_cautious,
                "enforce refused: the resolver's bar is not met"
            );
            Err(refusal(StatusCode::CONFLICT, "not_ready"))
        }
        Err(autopilot::ResolveActivationError::Database(error)) => {
            tracing::error!(%error, project_id = %body.project_id, "setting judge_resolve failed");
            Err(refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal"))
        }
    }
}

pub(super) async fn get_autopilot_kill(
    State(state): State<AppState>,
) -> Result<Json<AutopilotKillResponse>, StatusCode> {
    let engaged = autopilot::kill_switch_engaged(&state.pool)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(AutopilotKillResponse { engaged }))
}

pub(super) async fn post_autopilot_kill(
    State(state): State<AppState>,
    Json(body): Json<AutopilotKillRequest>,
) -> Result<StatusCode, StatusCode> {
    autopilot::set_kill_switch(&state.pool, body.engaged)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub(super) async fn get_autopilot_kill_scoped(
    State(state): State<AppState>,
) -> Result<Json<Vec<ScopedKill>>, StatusCode> {
    autopilot::list_scoped_kills(&state.pool)
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub(super) async fn post_autopilot_kill_scoped(
    State(state): State<AppState>,
    Json(body): Json<ScopedKillRequest>,
) -> Result<StatusCode, StatusCode> {
    if body.scope_type != "project" && body.scope_type != "trigger" {
        return Err(StatusCode::BAD_REQUEST);
    }
    autopilot::set_scoped_kill(&state.pool, &body.scope_type, &body.scope_id, body.engaged)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// The quota readings, live from the sidecar or — when it cannot be reached — from the table.
///
/// Never an error: a sidecar that is down is reported in the body (`source: "stored"` plus the
/// reason), since a 5xx would make the shell draw nothing.
pub(super) async fn get_quota(State(state): State<AppState>) -> Json<crate::quota::QuotaReport> {
    Json(crate::quota::report(&state.quota, &state.pool, chrono::Utc::now()).await)
}

pub(super) async fn get_autopilot_budget(
    State(state): State<AppState>,
) -> Result<Json<budget::BudgetSnapshot>, StatusCode> {
    budget_response(&state).await.map(Json)
}

pub(super) async fn post_autopilot_budget(
    State(state): State<AppState>,
    Json(body): Json<BudgetRequest>,
) -> Result<Json<budget::BudgetSnapshot>, StatusCode> {
    let period = budget::BudgetPeriod::from_db_str(&body.period).ok_or(StatusCode::BAD_REQUEST)?;
    // Refused before anything is written. Zero is valid (it refuses every relay); a negative or
    // non-finite value is not a ceiling.
    if body
        .relay_chain_limit_usd
        .is_some_and(|limit| !limit.is_finite() || limit < 0.0)
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let config = budget::BudgetConfig {
        limit_usd: body.limit_usd,
        period,
        hourly_limit_usd: body.hourly_limit_usd,
        per_run_reserve_usd: body.per_run_reserve_usd,
        time_cost_per_hour_usd: body.time_cost_per_hour_usd,
    };
    budget::set_budget_config(&state.pool, &config)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if let Some(limit) = body.relay_chain_limit_usd {
        budget::set_relay_chain_limit(&state.pool, limit)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    }
    budget_response(&state).await.map(Json)
}

pub(super) async fn get_quota_brake(
    State(state): State<AppState>,
) -> Result<Json<QuotaBrakeResponse>, StatusCode> {
    quota_brake_response(&state).await.map(Json)
}

pub(super) async fn post_quota_brake(
    State(state): State<AppState>,
    Json(body): Json<QuotaBrakeRequest>,
) -> Result<Json<QuotaBrakeResponse>, StatusCode> {
    if !(1..=100).contains(&body.pause_above_percent_5h)
        || !(1..=100).contains(&body.pause_above_percent_7d)
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    crate::quota::set_brake_policy(
        &state.pool,
        crate::quota::BrakePolicy {
            enabled: body.enabled,
            pause_above_percent_5h: body.pause_above_percent_5h,
            pause_above_percent_7d: body.pause_above_percent_7d,
        },
    )
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    quota_brake_response(&state).await.map(Json)
}

pub(super) async fn quota_brake_response(
    state: &AppState,
) -> Result<QuotaBrakeResponse, StatusCode> {
    let policy = crate::quota::load_brake_policy(&state.pool)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(QuotaBrakeResponse {
        enabled: policy.enabled,
        pause_above_percent_5h: policy.pause_above_percent_5h,
        pause_above_percent_7d: policy.pause_above_percent_7d,
        provider: state.quota.provider.clone(),
    })
}

pub(super) async fn post_attention_heartbeat(
    State(state): State<AppState>,
    Json(body): Json<AttentionHeartbeatRequest>,
) -> Result<StatusCode, StatusCode> {
    let scope = match body.project_id {
        None => AttentionScope::Global,
        Some(project_id) if project_id.trim().is_empty() => return Err(StatusCode::BAD_REQUEST),
        Some(project_id) => AttentionScope::Project(project_id),
    };
    attention::record_heartbeat(&state.pool, &scope, chrono::Utc::now())
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub(super) async fn budget_response(
    state: &AppState,
) -> Result<budget::BudgetSnapshot, StatusCode> {
    budget::snapshot(&state.pool, chrono::Utc::now())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// The mode door's refusals on the wire.
///
/// Three of the four prerequisites are a bare 422. `NotOnboarded` alone carries a name,
/// `not_onboarded`, because the shell can resolve it in place (`POST /projects/{id}/onboard`). The
/// name says what is missing, never where a file would have been.
pub(super) fn activation_status(error: ActivationError) -> axum::response::Response {
    match error {
        ActivationError::NotOnboarded => {
            refusal(StatusCode::UNPROCESSABLE_ENTITY, "not_onboarded").into_response()
        }
        ActivationError::NotAGitRepo
        | ActivationError::ProjectRootRequired
        | ActivationError::HookNotRegistered => StatusCode::UNPROCESSABLE_ENTITY.into_response(),
        ActivationError::Database(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[derive(Deserialize)]
pub(super) struct ExclusionRequest {
    pub(super) job_a: i64,
    pub(super) job_b: i64,
    /// The files that motivated the request, as `collision.rs` reported them. Optional; kept, not acted on.
    #[serde(default)]
    pub(super) paths: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct ExclusionQuery {
    /// Absent means every project.
    pub(super) project_id: Option<String>,
}

/// The rules in force, for the canvas to draw.
///
/// Only the live ones; revoked rules stay in the table for history but are not drawn.
pub(super) async fn get_fleet_exclusions(
    State(state): State<AppState>,
    Query(query): Query<ExclusionQuery>,
) -> Result<Json<Vec<crate::governance::exclusion::Exclusion>>, StatusCode> {
    crate::governance::exclusion::live(&state.pool, query.project_id.as_deref())
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "reading the fleet exclusions failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// The requests waiting on an answer.
///
/// `/proposals` cannot carry these: it serves `action-approval` alone, since approving one of
/// those resumes a paused run and approving one of these resumes nothing.
pub(super) async fn get_fleet_exclusion_requests(
    State(state): State<AppState>,
) -> Result<Json<Vec<crate::proposals::Proposal>>, StatusCode> {
    crate::governance::exclusion::pending_requests(&state.pool)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "reading the pending exclusion requests failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// Lifts a rule.
///
/// 409, not 404, when already revoked: "no such rule" and "lifted before you" differ.
pub(super) async fn delete_fleet_exclusion(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    match crate::governance::exclusion::revoke(&state.pool, id).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(StatusCode::CONFLICT),
        Err(error) => {
            tracing::warn!(exclusion_id = id, %error, "revoking an exclusion failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Asks that two jobs of one project not run at the same time.
///
/// Answers 201 with a PROPOSAL id, not a rule id: the edge changes nothing about scheduling until
/// somebody approves it in the same queue as every other decision.
///
/// Every refusal carries a sentence (as in `post_proposal_approve`), since several 409s mean
/// different things: a pair already asked about, already excluded, or two jobs sharing no project.
pub(super) async fn post_fleet_exclusion(
    State(state): State<AppState>,
    Json(body): Json<ExclusionRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, String)> {
    use crate::governance::exclusion::ProposeError;
    match crate::governance::exclusion::propose(&state.pool, body.job_a, body.job_b, &body.paths)
        .await
    {
        Ok(proposal_id) => Ok((
            StatusCode::CREATED,
            Json(serde_json::json!({ "proposal_id": proposal_id })),
        )),
        Err(ProposeError::SameJob) => Err((
            StatusCode::BAD_REQUEST,
            "a job cannot be excluded from itself".to_owned(),
        )),
        Err(ProposeError::UnknownJob(id)) => {
            Err((StatusCode::NOT_FOUND, format!("there is no job {id}")))
        }
        Err(ProposeError::DifferentProjects) => Err((
            StatusCode::BAD_REQUEST,
            "these jobs belong to different projects, so they share no slots to serialise"
                .to_owned(),
        )),
        Err(ProposeError::AlreadyAsked) => Err((
            StatusCode::CONFLICT,
            "these two jobs already have a request waiting for a decision".to_owned(),
        )),
        Err(ProposeError::AlreadyExcluded) => Err((
            StatusCode::CONFLICT,
            "these two jobs are already excluded from running at the same time".to_owned(),
        )),
        Err(ProposeError::Db(error)) => {
            tracing::warn!(%error, "asking for a fleet exclusion failed");
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "the request could not be recorded".to_owned(),
            ))
        }
    }
}

#[derive(serde::Serialize)]
pub(super) struct CapacityView {
    #[serde(flatten)]
    readout: crate::execution::capacity_auto::Readout,
    /// Each project's `reserved_slots`/`reserved_gates`.
    reserves: Vec<crate::execution::capacity_reserve::Reservation>,
}

/// Each concurrency number's mode and live value (`capacity_auto`), and why.
///
/// The readout is the scheduler's last tick (in memory), with each project's reserved capacity
/// beside it; a failed read of that shows none, so it never fails.
pub(super) async fn get_capacity(State(state): State<AppState>) -> Json<CapacityView> {
    Json(CapacityView {
        readout: crate::execution::capacity_auto::readout(),
        reserves: crate::execution::capacity_reserve::reservations(&state.pool).await,
    })
}

#[derive(Deserialize)]
pub(super) struct ReserveRequest {
    pub(super) slots: i64,
    pub(super) gates: i64,
}

/// `PUT /concurrency/reserve/{project}`: the slots and gate units a project keeps free from the
/// others. 204 once written; 422 for a negative number or when the slot reserves would not leave one
/// slot of the configured house unreserved; 404 for a project with no autopilot state row.
pub(super) async fn put_capacity_reserve(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<ReserveRequest>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    use crate::execution::capacity_reserve::{SetError, set};
    match set(&state.pool, &project, body.slots, body.gates).await {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(SetError::Negative) => Err(refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            "negative_reserve",
        )),
        Err(SetError::OverHouse) => Err(refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            "reserve_over_house",
        )),
        Err(SetError::NoSuchProject) => Err(refusal(StatusCode::NOT_FOUND, "no_such_project")),
        Err(SetError::Database(error)) => {
            tracing::warn!(%project, %error, "saving a capacity reserve failed");
            Err(refusal(StatusCode::INTERNAL_SERVER_ERROR, "database"))
        }
    }
}

#[derive(Deserialize)]
pub(super) struct CapacityModeRequest {
    pub(super) mode: String,
}

/// `PUT /concurrency/capacity/{key}`: one number's mode. 204 once written and the readout
/// refreshed; 422 for an unknown key or a mode other than `fixed`/`auto`; 404 for a project with
/// no autopilot state row.
pub(super) async fn put_capacity_mode(
    State(state): State<AppState>,
    Path(key): Path<String>,
    Json(body): Json<CapacityModeRequest>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    use crate::execution::capacity_auto::{SetModeError, set_mode};
    match set_mode(&state.pool, &key, &body.mode).await {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(SetModeError::UnknownKey) => Err(refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            "unknown_capacity_key",
        )),
        Err(SetModeError::BadMode) => Err(refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            "bad_capacity_mode",
        )),
        Err(SetModeError::NoSuchProject) => Err(refusal(StatusCode::NOT_FOUND, "no_such_project")),
        Err(SetModeError::Database(error)) => {
            tracing::warn!(%key, %error, "setting a capacity mode failed");
            Err(refusal(StatusCode::INTERNAL_SERVER_ERROR, "database"))
        }
    }
}

pub(super) async fn get_concurrency(
    State(state): State<AppState>,
) -> Result<Json<crate::execution::concurrency::Readout>, StatusCode> {
    crate::execution::concurrency::readout(&state.pool)
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// The readout of the heavy-command admission book: `None` (none installed) answers a disabled
/// readout with no capacity, so a caller never has to tell "off" from "absent".
pub(super) fn admission_readout(
    book: Option<&crate::execution::admission::AdmissionBook>,
) -> crate::execution::admission::Snapshot {
    match book {
        Some(book) => book.snapshot(),
        None => crate::execution::admission::Snapshot {
            enabled: false,
            capacity: 0,
            used: 0,
            verify_demand: false,
            holders: Vec::new(),
            waiters: Vec::new(),
        },
    }
}

pub(super) async fn get_admission() -> Json<crate::execution::admission::Snapshot> {
    let book = crate::execution::admission::installed();
    Json(admission_readout(book.as_deref()))
}

#[derive(Deserialize)]
pub(super) struct WaveRequest {
    /// Where the controller stands; the project is resolved from it as the session hook does.
    pub(super) cwd: String,
    pub(super) workers: i64,
}

pub(super) async fn post_wave(
    State(state): State<AppState>,
    Json(body): Json<WaveRequest>,
) -> Result<Json<crate::execution::wave::Grant>, (StatusCode, String)> {
    let max_workers = crate::execution::wave::max_workers(&state.pool).await;
    if !(1..=max_workers).contains(&body.workers) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "a wave asks for 1 to {max_workers} workers, not {}",
                body.workers
            ),
        ));
    }
    let deadline = std::time::Instant::now() + crate::execution::git_exec::OPERATION_TIMEOUT;
    let root = crate::execution::git_exec::toplevel(std::path::Path::new(&body.cwd), deadline)
        .await
        .map_err(|error| {
            (
                StatusCode::BAD_REQUEST,
                format!("{} is not inside a git checkout: {error}", body.cwd),
            )
        })?;
    // 404, not 400: the request is well formed but this daemon cannot vouch for that repository's
    // capacity (not on its roster, or unreadable); the controller reads it as
    // `no_capacity_authority` and runs one worker.
    let project_id = vcs::project_for_worktree(&state.pool, &root, deadline)
        .await
        .map_err(|error| (StatusCode::NOT_FOUND, error))?;
    crate::execution::wave::grant(&state.pool, &project_id, body.workers, chrono::Utc::now())
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%project_id, %error, "granting a wave its slots failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not grant the wave its slots".to_owned(),
            )
        })
}

/// 204 renewed; 410 lapsed or released, and its slots are given back; 404 no such wave.
pub(super) async fn post_wave_renew(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    match crate::execution::wave::renew(&state.pool, id, chrono::Utc::now()).await {
        Ok(crate::execution::wave::Renewal::Renewed) => Ok(StatusCode::NO_CONTENT),
        Ok(crate::execution::wave::Renewal::Lapsed) => Err(StatusCode::GONE),
        Ok(crate::execution::wave::Renewal::Unknown) => Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::warn!(wave_id = id, %error, "renewing a wave's lease failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// 204 released, including a second time; 404 no such wave.
pub(super) async fn delete_wave(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    match crate::execution::wave::release(&state.pool, id, chrono::Utc::now()).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::warn!(wave_id = id, %error, "releasing a wave's slots failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::admission_readout;
    use crate::execution::admission::{AdmissionBook, Poll};
    use std::time::Duration;

    #[tokio::test]
    async fn admission_readout_lists_holders_and_waiters() {
        // A private book: the process-wide one is never installed by a test.
        let book = AdmissionBook::new(1, Duration::from_secs(900), Duration::from_secs(7200));
        assert!(matches!(
            book.request(1, "holder", 1),
            Poll::Granted { weight: 1 }
        ));
        assert!(matches!(book.request(2, "waiter", 1), Poll::Waiting { .. }));

        let readout = admission_readout(Some(&book));
        assert!(readout.enabled);
        assert_eq!(readout.capacity, 1);
        assert_eq!(readout.used, 1);
        assert_eq!(readout.holders.len(), 1);
        assert_eq!(readout.holders[0].run_id, Some(1));
        assert_eq!(readout.waiters.len(), 1);
        assert_eq!(readout.waiters[0].run_id, 2);

        // No book installed: a disabled, empty readout with no capacity.
        let off = admission_readout(None);
        assert!(!off.enabled);
        assert_eq!(off.capacity, 0);
        assert!(off.holders.is_empty() && off.waiters.is_empty());
    }
}
