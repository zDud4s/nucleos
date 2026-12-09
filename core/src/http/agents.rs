//! Agents, loadouts, presets and model routing (`/agents`, `/loadout/*`, `/presets`, `/models`, `/route`).

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/agents", get(list_agents).post(create_agent))
        // Cost per completed task and the shadow -> apply gate for subagent spawns. Only numbers;
        // see `agent_report.rs`.
        .route(
            "/agents/route-report",
            get(crate::models::agent_report::get_agent_report),
        )
        .route(
            "/agents/{id}",
            get(get_agent).put(update_agent).delete(delete_agent),
        )
        .route("/presets", get(list_presets).post(create_preset))
        .route(
            "/presets/{id}",
            get(get_preset).put(update_preset).delete(delete_preset),
        )
        .route("/presets/{id}/run", post(run_preset))
        // What the llm-router advised against what launched, for judging shadow -> apply. A pure
        // read of `runs`; see `route_report.rs`.
        .route(
            "/route/report",
            get(crate::models::route_report::get_route_report),
        )
        // The owner routes below are Control-only and in no `auth.rs` table. The request route is
        // the run's own door and is gated by its frozen loadout in `auth::LOADOUT_ROUTES`.
        .route("/loadout/tool-requests", post(post_tool_request))
        .route("/loadout/tools", get(list_loadout_tools))
        .route("/loadout/tools/{id}/approve", post(approve_loadout_tool))
        .route("/loadout/tools/{id}/reject", post(reject_loadout_tool))
        .route("/loadout/tools/{id}/revoke", post(revoke_loadout_tool))
        // Read-only: resolves what an agent would receive and records nothing. Owner-only too.
        .route("/loadout/preview", post(preview_loadout))
        .route("/models/latest", get(get_latest_models))
}

pub(super) fn agent_status(error: &agent::AgentError) -> StatusCode {
    match error {
        agent::AgentError::DuplicateName => StatusCode::CONFLICT,
        // The agent exists and the request is well formed; what refuses is the team standing on it.
        agent::AgentError::InUse => StatusCode::CONFLICT,
        // A package agent changes by shipping a new package version, not through the catalogue.
        agent::AgentError::PackageReadOnly => StatusCode::CONFLICT,
        agent::AgentError::Invalid(_) => StatusCode::BAD_REQUEST,
        agent::AgentError::NotFound => StatusCode::NOT_FOUND,
        agent::AgentError::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// An agent as the API answers it: the stored fields plus the runner policy derived from its
/// capabilities. Read-only; `tool_policy` is never accepted on a write.
#[derive(Serialize)]
pub(super) struct AgentView {
    #[serde(flatten)]
    agent: agent::Agent,
    tool_policy: &'static str,
    /// The agent's area slug; `From<Agent>` leaves it `None` and `with_area` fills it.
    area: Option<String>,
}

impl From<agent::Agent> for AgentView {
    fn from(agent: agent::Agent) -> Self {
        let tool_policy = agent.tool_policy();
        Self {
            agent,
            tool_policy,
            area: None,
        }
    }
}

impl AgentView {
    fn with_area(mut self, area: Option<String>) -> Self {
        self.area = area;
        self
    }
}

/// The agent as the API answers it, with its area read from the registry.
async fn view_with_area(pool: &sqlx::SqlitePool, agent: agent::Agent) -> AgentView {
    let area = match crate::area::area_of(pool, &agent.id).await {
        Ok(area) => area,
        Err(error) => {
            tracing::warn!(agent_id = %agent.id, %error, "reading the agent's area failed");
            None
        }
    };
    AgentView::from(agent).with_area(area)
}

/// Puts a just-created or just-edited user agent into an area by its speciality, best effort: a
/// failure leaves it area-less, as the startup sweep would have found it.
async fn classify_new(pool: &sqlx::SqlitePool, id: &str) {
    if let Err(error) = crate::area::classify::classify_user_agent(pool, id).await {
        tracing::warn!(agent_id = %id, %error, "classifying the agent's area failed");
    }
}

pub(super) async fn list_agents(
    State(state): State<AppState>,
) -> Result<Json<Vec<AgentView>>, StatusCode> {
    let agents = agent::list(&state.pool).await.map_err(|error| {
        tracing::warn!(%error, "listing agents failed");
        agent_status(&error)
    })?;
    let mut areas = crate::area::areas_of_all(&state.pool)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "reading the agents' areas failed");
            Default::default()
        });
    Ok(Json(
        agents
            .into_iter()
            .map(|agent| {
                let area = areas.remove(&agent.id);
                AgentView::from(agent).with_area(area)
            })
            .collect(),
    ))
}

/// The fields a write may carry. `tool_policy` is derived from `capabilities`; `source` and
/// `package_ref` belong to the package installer: a body naming any of them (or any other key) is
/// a 400, never silently dropped.
const WRITABLE_AGENT_FIELDS: [&str; 6] = [
    "name",
    "speciality",
    "prompt",
    "engine",
    "model",
    "capabilities",
];

fn strict_agent_request(body: serde_json::Value) -> Result<agent::AgentRequest, StatusCode> {
    let known = body.as_object().is_some_and(|map| {
        map.keys()
            .all(|key| WRITABLE_AGENT_FIELDS.contains(&key.as_str()))
    });
    if !known {
        return Err(StatusCode::BAD_REQUEST);
    }
    serde_json::from_value(body).map_err(|_| StatusCode::BAD_REQUEST)
}

pub(super) async fn create_agent(
    State(state): State<AppState>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<AgentView>, StatusCode> {
    let request = strict_agent_request(body)?;
    match agent::create(&state.pool, request).await {
        Ok(created) => {
            classify_new(&state.pool, &created.id).await;
            Ok(Json(view_with_area(&state.pool, created).await))
        }
        Err(error) => {
            tracing::warn!(%error, "creating agent failed");
            Err(agent_status(&error))
        }
    }
}

pub(super) async fn get_agent(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<AgentView>, StatusCode> {
    match agent::get(&state.pool, &id).await {
        Ok(Some(found)) => Ok(Json(view_with_area(&state.pool, found).await)),
        Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::warn!(agent_id = %id, %error, "reading agent failed");
            Err(agent_status(&error))
        }
    }
}

pub(super) async fn update_agent(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<AgentView>, StatusCode> {
    let request = strict_agent_request(body)?;
    match agent::update(&state.pool, &id, request).await {
        Ok(updated) => {
            classify_new(&state.pool, &updated.id).await;
            Ok(Json(view_with_area(&state.pool, updated).await))
        }
        Err(error) => {
            tracing::warn!(agent_id = %id, %error, "updating agent failed");
            Err(agent_status(&error))
        }
    }
}

pub(super) async fn delete_agent(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, StatusCode> {
    agent::delete(&state.pool, &id)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(|error| {
            tracing::warn!(agent_id = %id, %error, "deleting agent failed");
            agent_status(&error)
        })
}

#[derive(Deserialize)]
pub(super) struct ToolRequestBody {
    pub(super) tool: String,
    #[serde(default)]
    pub(super) reason: String,
}

/// `POST /loadout/tool-requests`: a run asks for one more tool. The run is the key's own, or the
/// node named by `RUN_ID_HEADER` for a team key; `auth::loadout_admits` already checked it.
pub(super) async fn post_tool_request(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    headers: axum::http::HeaderMap,
    Json(body): Json<ToolRequestBody>,
) -> axum::response::Response {
    let run_id = match scope {
        Scope::Run(id) => Some(id),
        _ => headers
            .get(crate::daemon_client::RUN_ID_HEADER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<i64>().ok()),
    };
    let Some(run_id) = run_id else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    match crate::tool_loadout::request(&state.pool, run_id, &body.tool, &body.reason).await {
        Ok(requested) => {
            let status = if requested.created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            (
                status,
                Json(serde_json::json!({
                    "id": requested.id,
                    "status": requested.status,
                    "created": requested.created,
                })),
            )
                .into_response()
        }
        Err(crate::tool_loadout::RequestError::Db(error)) => {
            tracing::warn!(run_id, %error, "recording a tool request failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(error) => (StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
pub(super) struct LoadoutToolsQuery {
    pub(super) owner_kind: Option<String>,
    pub(super) owner_id: Option<String>,
    pub(super) status: Option<String>,
}

pub(super) async fn list_loadout_tools(
    State(state): State<AppState>,
    Query(query): Query<LoadoutToolsQuery>,
) -> Result<Json<Vec<crate::tool_loadout::ToolRow>>, StatusCode> {
    crate::tool_loadout::list(
        &state.pool,
        query.owner_kind.as_deref(),
        query.owner_id.as_deref(),
        query.status.as_deref(),
    )
    .await
    .map(Json)
    .map_err(|error| {
        tracing::warn!(%error, "listing loadout tools failed");
        StatusCode::INTERNAL_SERVER_ERROR
    })
}

#[derive(Deserialize, Default)]
pub(super) struct ApproveLoadoutBody {
    pub(super) owner: Option<String>,
    pub(super) team_id: Option<String>,
}

#[derive(Deserialize, Default)]
pub(super) struct LoadoutNoteBody {
    pub(super) note: Option<String>,
}

/// An empty body is the same as `{}`; anything else must parse.
pub(super) fn optional_json_body<T: serde::de::DeserializeOwned + Default>(
    bytes: &axum::body::Bytes,
) -> Result<T, StatusCode> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(bytes).map_err(|_| StatusCode::BAD_REQUEST)
}

pub(super) fn decision_response(
    result: Result<crate::tool_loadout::ToolRow, crate::tool_loadout::DecisionError>,
) -> axum::response::Response {
    use crate::tool_loadout::DecisionError;
    match result {
        Ok(row) => Json(row).into_response(),
        Err(DecisionError::NotFound) => StatusCode::NOT_FOUND.into_response(),
        Err(DecisionError::WrongState) => StatusCode::CONFLICT.into_response(),
        Err(DecisionError::UnknownTeam) => StatusCode::UNPROCESSABLE_ENTITY.into_response(),
        Err(DecisionError::Db(error)) => {
            tracing::warn!(%error, "deciding a loadout tool failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub(super) async fn approve_loadout_tool(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let body: ApproveLoadoutBody = match optional_json_body(&body) {
        Ok(body) => body,
        Err(status) => return status.into_response(),
    };
    let target = match (body.owner.as_deref(), body.team_id) {
        (None | Some("agent"), _) => crate::tool_loadout::Target::Agent,
        (Some("team"), Some(team)) if !team.is_empty() => crate::tool_loadout::Target::Team(team),
        _ => return StatusCode::UNPROCESSABLE_ENTITY.into_response(),
    };
    decision_response(crate::tool_loadout::approve(&state.pool, id, target).await)
}

pub(super) async fn reject_loadout_tool(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let body: LoadoutNoteBody = match optional_json_body(&body) {
        Ok(body) => body,
        Err(status) => return status.into_response(),
    };
    decision_response(crate::tool_loadout::reject(&state.pool, id, body.note.as_deref()).await)
}

pub(super) async fn revoke_loadout_tool(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let body: LoadoutNoteBody = match optional_json_body(&body) {
        Ok(body) => body,
        Err(status) => return status.into_response(),
    };
    decision_response(crate::tool_loadout::revoke(&state.pool, id, body.note.as_deref()).await)
}

/// The box a preview resolves in: the same lists and policy the spawn site of that box hands over.
#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum PreviewBox {
    Team,
    JobNode,
}

#[derive(Deserialize)]
pub(super) struct PreviewLoadoutBody {
    pub(super) agent_id: String,
    #[serde(rename = "box")]
    pub(super) equipment_box: PreviewBox,
    pub(super) team_id: Option<String>,
    pub(super) project_id: Option<String>,
    #[serde(default)]
    pub(super) task: String,
}

#[derive(Serialize)]
pub(super) struct PreviewTool {
    pub(super) name: String,
    /// `base` (the box serves it to every run), `agent` or `team` (an approval of that owner).
    pub(super) origin: &'static str,
}

#[derive(Serialize)]
pub(super) struct PreviewRef {
    pub(super) owner_kind: &'static str,
    pub(super) path: String,
    pub(super) kind: String,
    pub(super) note: Option<String>,
    /// `active`, `missing` (listed, marked "(em falta)") or `refused` (left out of the index).
    pub(super) state: &'static str,
}

#[derive(Serialize)]
pub(super) struct PreviewLoadout {
    pub(super) agent_id: String,
    pub(super) team_id: Option<String>,
    #[serde(rename = "box")]
    pub(super) equipment_box: &'static str,
    /// The memory half only: the brief's block, `None` when nothing was selected or readable.
    pub(super) memory: Option<String>,
    /// Exactly what would be appended to the prompt: memory plus the context index.
    pub(super) block: String,
    pub(super) tools: Vec<PreviewTool>,
    pub(super) refs: Vec<PreviewRef>,
    pub(super) add_dirs: Vec<String>,
}

/// The tools one owner holds an active approval for; no owner holds none.
pub(super) async fn active_tools_of(
    pool: &sqlx::SqlitePool,
    owner_kind: &str,
    owner_id: Option<&str>,
) -> sqlx::Result<Vec<String>> {
    let Some(owner_id) = owner_id else {
        return Ok(Vec::new());
    };
    let rows =
        crate::tool_loadout::list(pool, Some(owner_kind), Some(owner_id), Some("active")).await?;
    Ok(rows.into_iter().map(|row| row.tool).collect())
}

/// `POST /loadout/preview`: what an agent would receive at spawn in the named box, for a sample
/// task. It goes through `loadout::resolve` like every spawn site and never calls `record`, so it
/// writes no `run_loadout` row.
pub(super) async fn preview_loadout(
    State(state): State<AppState>,
    Json(body): Json<PreviewLoadoutBody>,
) -> axum::response::Response {
    let internal = |error: sqlx::Error| {
        tracing::warn!(%error, "previewing a loadout failed");
        StatusCode::INTERNAL_SERVER_ERROR.into_response()
    };
    let tool_policy = match agent::get(&state.pool, &body.agent_id).await {
        Ok(Some(found)) => found.tool_policy(),
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            tracing::warn!(%error, "previewing a loadout failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let team = body.team_id.as_deref().filter(|team| !team.is_empty());
    if let Some(team) = team {
        match sqlx::query_scalar::<_, i64>("SELECT 1 FROM teams WHERE id = ?")
            .bind(team)
            .fetch_optional(&state.pool)
            .await
        {
            Ok(Some(_)) => {}
            Ok(None) => return StatusCode::UNPROCESSABLE_ENTITY.into_response(),
            Err(error) => return internal(error),
        }
    }

    // The same equipment `team.rs` and `job.rs` hand the resolver for these boxes.
    let (equipment, node, label) = match body.equipment_box {
        PreviewBox::Team => (
            crate::loadout::Equipment {
                tool_policy: if tool_policy == "mcp_only" {
                    "mcp_only"
                } else {
                    "none"
                },
                base: crate::mcp_tools::TEAM_BASE,
                extras: crate::mcp_tools::TEAM_EXTRAS,
                managed_root: state.files_root.as_deref(),
                has_cwd: false,
            },
            None,
            "team",
        ),
        PreviewBox::JobNode => (
            crate::loadout::Equipment {
                tool_policy: "mcp_only",
                base: crate::mcp_tools::JOB_NODE_BASE,
                extras: crate::mcp_tools::JOB_NODE_EXTRAS,
                managed_root: state.files_root.as_deref(),
                has_cwd: true,
            },
            // An agent's job item runs as an implement node.
            crate::loadout::node_kind("implement"),
            "job_node",
        ),
    };
    let base = equipment.base;
    let loadout = crate::loadout::resolve(
        &state.pool,
        &crate::loadout::LoadoutInput {
            agent: Some(&body.agent_id),
            team,
            // The area block is rendered by `area::block`, not by the generic brief.
            area: None,
            project: body
                .project_id
                .as_deref()
                .filter(|project| !project.is_empty()),
            job: None,
            task_text: &body.task,
            node,
            files: &[],
            equipment: Some(equipment),
        },
    )
    .await;
    let run = loadout.run.unwrap_or_default();

    // Where each extra came from: an active approval of the agent first, then of the team.
    let by_agent = match active_tools_of(&state.pool, "agent", run.agent.as_deref()).await {
        Ok(tools) => tools,
        Err(error) => return internal(error),
    };
    let by_team = match active_tools_of(&state.pool, "team", run.team.as_deref()).await {
        Ok(tools) => tools,
        Err(error) => return internal(error),
    };
    let tools = run
        .tools
        .iter()
        .map(|name| PreviewTool {
            name: name.clone(),
            origin: if base.contains(&name.as_str()) {
                "base"
            } else if by_team.contains(name) && !by_agent.contains(name) {
                "team"
            } else {
                "agent"
            },
        })
        .collect();

    // The refs as the resolver saw them: it offers them only to a run that holds `read_context`.
    let mut refs = Vec::new();
    if let Some(root) = state.files_root.as_deref()
        && run.tools.iter().any(|tool| tool == "read_context")
    {
        let spawned = match crate::context_refs::spawn_refs(
            &state.pool,
            root,
            run.agent.as_deref(),
            run.team.as_deref(),
        )
        .await
        {
            Ok(spawned) => spawned,
            Err(error) => return internal(error),
        };
        for spawned_ref in spawned {
            refs.push(PreviewRef {
                owner_kind: spawned_ref.owner_kind.as_str(),
                path: spawned_ref.path,
                kind: spawned_ref.kind,
                note: spawned_ref.note,
                state: match spawned_ref.state {
                    crate::context_refs::SpawnState::Active => "active",
                    crate::context_refs::SpawnState::Missing => "missing",
                    crate::context_refs::SpawnState::Refused => "refused",
                },
            });
        }
    }

    Json(PreviewLoadout {
        agent_id: body.agent_id,
        team_id: run.team,
        equipment_box: label,
        memory: loadout.brief.and_then(|brief| brief.block),
        block: loadout.block,
        tools,
        refs,
        add_dirs: run
            .add_dirs
            .iter()
            .map(|dir| dir.display().to_string())
            .collect(),
    })
    .into_response()
}

pub(super) fn preset_status(error: &presets::PresetError) -> StatusCode {
    match error {
        presets::PresetError::DuplicateName => StatusCode::CONFLICT,
        presets::PresetError::Invalid(_) => StatusCode::BAD_REQUEST,
        presets::PresetError::NotFound => StatusCode::NOT_FOUND,
        presets::PresetError::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

pub(super) async fn list_presets(
    State(state): State<AppState>,
) -> Result<Json<Vec<presets::Preset>>, StatusCode> {
    presets::list(&state.pool).await.map(Json).map_err(|error| {
        tracing::warn!(%error, "listing presets failed");
        preset_status(&error)
    })
}

pub(super) async fn create_preset(
    State(state): State<AppState>,
    Json(request): Json<presets::PresetRequest>,
) -> Result<Json<presets::Preset>, StatusCode> {
    presets::create(&state.pool, &request.name, request.run)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "creating preset failed");
            preset_status(&error)
        })
}

pub(super) async fn get_preset(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<presets::Preset>, StatusCode> {
    presets::get(&state.pool, id)
        .await
        .map_err(|error| {
            tracing::warn!(preset_id = id, %error, "reading preset failed");
            preset_status(&error)
        })?
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

pub(super) async fn update_preset(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(request): Json<presets::PresetRequest>,
) -> Result<Json<presets::Preset>, StatusCode> {
    presets::update(&state.pool, id, &request.name, request.run)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(preset_id = id, %error, "updating preset failed");
            preset_status(&error)
        })
}

pub(super) async fn delete_preset(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    presets::delete(&state.pool, id)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(|error| {
            tracing::warn!(preset_id = id, %error, "deleting preset failed");
            preset_status(&error)
        })
}

pub(super) async fn run_preset(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<runs::CreateRunResponse>, (StatusCode, String)> {
    let preset = presets::get(&state.pool, id)
        .await
        .map_err(|error| {
            tracing::warn!(preset_id = id, %error, "reading preset to run failed");
            (
                preset_status(&error),
                "the preset could not be read; the daemon logged why".to_owned(),
            )
        })?
        .ok_or((StatusCode::NOT_FOUND, format!("there is no preset {id}")))?;

    // Delegate to the sole person-initiated run front door. It owns the fail-closed global kill
    // switch, uncancellable launch window, and conversion from run-domain errors to HTTP status.
    //
    // The project's autopilot mode applies to a preset like any other request: one stored with an
    // unattended mode against a project since switched off is refused, not run. The refusal's own
    // sentence travels back out rather than a bare status.
    runs::create_run(
        State(state),
        Json(runs::CreateRunRequest {
            prompt: preset.prompt,
            project_id: preset.project_id,
            cwd: preset.cwd,
            mode: preset.mode,
            // A preset records what to run, not who may speak into it afterwards: it must not become
            // a way to obtain a listening run its author never asked for.
            steerable: false,
            permission_mode: None,
            account_choice: None,
            phase: None,
            engine: None,
            parent_run_id: None,
        }),
    )
    .await
}

/// Query parameters for `GET /models/latest`.
#[derive(serde::Deserialize)]
pub(super) struct LatestModelsQuery {
    pub(super) vendor: Option<String>,
}

/// The newest models per vendor, for the `latest_models` agent tool. The same snapshot the picker
/// serves, so there is one list; `current()` only waits on the process's very first call.
pub(super) async fn get_latest_models(
    Query(query): Query<LatestModelsQuery>,
) -> (StatusCode, Json<serde_json::Value>) {
    let snapshot = crate::models::model_catalog::current().await;
    match crate::models::model_catalog::latest(&snapshot, query.vendor.as_deref()) {
        Ok(body) => (StatusCode::OK, Json(body)),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": error })),
        ),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::{Value, json};

    use super::super::tests::{test_state, workflow_call};
    use crate::agent::{self, PackageAgentRow};

    fn body(name: &str, capabilities: Value) -> Value {
        json!({
            "name": name,
            "speciality": "writes things",
            "prompt": "You write.",
            "engine": null,
            "model": null,
            "capabilities": capabilities,
        })
    }

    #[tokio::test]
    async fn a_write_takes_capabilities_and_answers_the_derived_policy() {
        let state = test_state().await;
        let (status, created) = workflow_call(
            state.clone(),
            "POST",
            "/agents",
            Some(body("scribe", json!(["mcp.nucleos"]))),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(created["capabilities"], json!(["mcp.nucleos"]));
        assert_eq!(created["tool_policy"], "mcp_only");
        assert_eq!(created["source"], "user");
        assert!(created["package_ref"].is_null());

        let id = created["id"].as_str().unwrap().to_owned();
        let (status, read) = workflow_call(state, "GET", &format!("/agents/{id}"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(read["tool_policy"], "mcp_only");
    }

    #[tokio::test]
    async fn tool_policy_source_and_package_ref_are_refused_on_a_write() {
        let state = test_state().await;
        for (field, value) in [
            ("tool_policy", json!("mcp_only")),
            ("source", json!("package")),
            ("package_ref", json!("reviewer@1.0.0")),
        ] {
            let mut asked = body("rogue", json!([]));
            asked[field] = value;
            let (status, _) =
                workflow_call(state.clone(), "POST", "/agents", Some(asked.clone())).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "POST with {field}");
            let (status, _) =
                workflow_call(state.clone(), "PUT", "/agents/rogue", Some(asked)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "PUT with {field}");
        }
        let (_, listed) = workflow_call(state, "GET", "/agents", None).await;
        assert!(
            listed
                .as_array()
                .unwrap()
                .iter()
                .all(|a| a["name"] != "rogue"),
            "a refused write must create nothing"
        );
    }

    #[tokio::test]
    async fn capabilities_that_derive_unrestricted_are_refused_on_a_write() {
        let state = test_state().await;
        let (status, _) = workflow_call(
            state,
            "POST",
            "/agents",
            Some(body("shell-user", json!(["shell"]))),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// Migration 0228: no `tool_policy` column, and the three CHECKs survive the rebuild.
    #[tokio::test]
    async fn the_agents_table_has_no_tool_policy_and_keeps_its_checks() {
        let state = test_state().await;
        let columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('agents')")
                .fetch_all(&state.pool)
                .await
                .unwrap();
        assert!(!columns.iter().any(|c| c == "tool_policy"), "{columns:?}");
        assert!(columns.iter().any(|c| c == "capabilities"), "{columns:?}");

        let attempts = [
            ("bad-json", "not json", "user", None, false),
            ("bad-source", "[]", "other", None, false),
            ("user-with-ref", "[]", "user", Some("x@1.0.0"), false),
            ("package-no-ref", "[]", "package", None, false),
            ("fine", "[]", "package", Some("fine@1.0.0"), true),
        ];
        for (name, capabilities, source, package_ref, accepted) in attempts {
            let result = sqlx::query(
                "INSERT INTO agents (id, name, speciality, prompt, capabilities, source,
                                     package_ref, created_at, updated_at)
                 VALUES (?, ?, 's', 'p', ?, ?, ?, 'now', 'now')",
            )
            .bind(name)
            .bind(name)
            .bind(capabilities)
            .bind(source)
            .bind(package_ref)
            .execute(&state.pool)
            .await;
            assert_eq!(result.is_ok(), accepted, "{name}: {result:?}");
        }
    }

    #[tokio::test]
    async fn a_package_agent_is_read_only_through_the_api() {
        let state = test_state().await;
        let row = PackageAgentRow {
            name: "reviewer".to_owned(),
            speciality: "reviews".to_owned(),
            prompt: "You review.".to_owned(),
            capabilities: vec!["fs.read".to_owned()],
            package_ref: "reviewer@1.0.0".to_owned(),
        };
        let package = agent::upsert_package_agent(&state.pool, &row)
            .await
            .unwrap();
        let uri = format!("/agents/{}", package.id);

        let (status, read) = workflow_call(state.clone(), "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(read["source"], "package");
        assert_eq!(read["package_ref"], "reviewer@1.0.0");
        assert_eq!(read["tool_policy"], "unrestricted");

        let (status, _) = workflow_call(
            state.clone(),
            "PUT",
            &uri,
            Some(body("reviewer", json!([]))),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = workflow_call(state.clone(), "DELETE", &uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT);

        let (status, again) = workflow_call(state, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(again["capabilities"], json!(["fs.read"]));
    }
}
