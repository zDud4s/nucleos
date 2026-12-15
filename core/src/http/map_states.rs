//! The state machines a project's code draws (`/projects/{id}/map/states`).

use super::*;

// `core/src/map.rs` is not this node's to edit, so the live layer is mounted from here until a
// `pub mod states_live;` line there takes it over (then this becomes `use crate::map::states_live;`).
#[path = "../map/states_live.rs"]
mod states_live;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/projects/{id}/map/states", get(get_project_map_states))
        .route("/projects/{id}/map/states/live", get(get_states_live))
        .route("/projects/{id}/map/states/path", get(get_states_path))
}

#[derive(Deserialize)]
struct LiveQuery {
    hours: Option<i64>,
}

#[derive(Deserialize)]
struct PathQuery {
    kind: String,
    id: String,
}

/// Counts per state, edge weights of the last `hours` and the instances, read from
/// `state_transitions`. The log is machine-wide; the project id only keeps the route family uniform.
async fn get_states_live(
    State(state): State<AppState>,
    Path(_id): Path<String>,
    Query(query): Query<LiveQuery>,
) -> Result<Json<states_live::Live>, StatusCode> {
    let hours = states_live::clamp_hours(query.hours);
    states_live::collect(&state.pool, hours)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "states live failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// The path one instance walked, oldest step first.
async fn get_states_path(
    State(state): State<AppState>,
    Path(_id): Path<String>,
    Query(query): Query<PathQuery>,
) -> Result<Json<Vec<states_live::Step>>, StatusCode> {
    states_live::path(&state.pool, &query.kind, &query.id)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "states path failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// The machines plus the folder they were read from. `root` is the absolute folder so the shell
/// can open VS Code at an anchor; that is the same disclosure `/projects/{id}/worktree` makes.
#[derive(Serialize)]
pub(super) struct StatesAnswer {
    pub(super) root: String,
    #[serde(flatten)]
    pub(super) states: crate::map::states::States,
}

async fn get_project_map_states(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<StatesAnswer>, StatusCode> {
    let root = resolve_read_root(&state, &id, None).await?;
    let root_text = root.to_string_lossy().into_owned();
    let read = tokio::task::spawn_blocking(move || crate::map::states::machines(&root))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let states = read.map_err(|error| {
        // A renamed or deleted folder is something its owner did, not a fault of this daemon.
        if error.kind() == std::io::ErrorKind::NotFound {
            return StatusCode::NOT_FOUND;
        }
        tracing::warn!(%error, project_id = %id, "project map states failed");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    Ok(Json(StatesAnswer {
        root: root_text,
        states,
    }))
}
