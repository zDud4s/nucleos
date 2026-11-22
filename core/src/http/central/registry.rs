//! `GET /central/registry` (the central's project registry, for a bound node device or the control
//! token) and `GET /central/projects` (control token: the project list a screen shows). On a node
//! the list comes from its own copy, never the network; on the central it is the live registry.
//! Thin over `crate::central::registry`.

use super::*;

use crate::auth::RemoteDevice;
use crate::central::registry::{self as domain, RegistryView};
use crate::central::rules::{self, Verdict};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/central/registry", get(get_registry))
        .route("/central/projects", get(get_projects))
}

/// `GET /central/registry`: the registry as this central holds it, stamped now. A bound node device
/// or the control token; only meaningful while this daemon is the central.
async fn get_registry(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    device: Option<Extension<RemoteDevice>>,
) -> impl IntoResponse {
    let bound_node = device.is_some_and(|Extension(d)| d.node && d.machine_id.is_some());
    if !bound_node && let Err(denied) = require_control(&scope) {
        return denied.into_response();
    }
    match role::get(&state.pool).await {
        Ok(Role::Central) => {}
        Ok(_) => return refusal(StatusCode::CONFLICT, "not_central").into_response(),
        Err(error) => return storage_failure(error).into_response(),
    }
    // The central's own projects are part of the registry its nodes copy.
    if let Err(error) = domain::register_local(&state.pool).await {
        return storage_failure(error).into_response();
    }
    match domain::snapshot_now(&state.pool).await {
        Ok(view) => Json(view).into_response(),
        Err(error) => storage_failure(error).into_response(),
    }
}

#[derive(Serialize)]
struct ProjectsView {
    #[serde(flatten)]
    registry: RegistryView,
    /// Rows still waiting in this node's outbox.
    pending: i64,
    /// Whether the central has called this node's protocol outdated.
    outdated: bool,
    outdated_reason: Option<String>,
}

/// `GET /central/projects`: control token only. The central answers from its live registry (with
/// its own projects registered first); a node, or an unset daemon, from the copy it last stored,
/// with the time of that sync, the rows still waiting to be pushed, and its own verdict (the one
/// the central's refusal stored, `central.verdict`).
async fn get_projects(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
) -> impl IntoResponse {
    if let Err(denied) = require_control(&scope) {
        return denied.into_response();
    }
    let result: sqlx::Result<ProjectsView> = async {
        if role::get(&state.pool).await? == Role::Central {
            domain::register_local(&state.pool).await?;
            return Ok(ProjectsView {
                registry: domain::snapshot_now(&state.pool).await?,
                pending: 0,
                outdated: false,
                outdated_reason: None,
            });
        }
        let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbox")
            .fetch_one(&state.pool)
            .await?;
        let outdated = rules::stored_verdict(&state.pool).await? == Some(Verdict::Outdated);
        let outdated_reason = if outdated {
            Some(match rules::stored_copy(&state.pool).await {
                Some(copy) => format!(
                    "protocol {} is outside the central's window {}..={}",
                    crate::central::PROTOCOL_VERSION,
                    copy.min_protocol,
                    copy.max_protocol
                ),
                None => "protocol outdated".to_owned(),
            })
        } else {
            None
        };
        Ok(ProjectsView {
            registry: domain::read_copy(&state.pool).await?,
            pending,
            outdated,
            outdated_reason,
        })
    }
    .await;
    match result {
        Ok(view) => Json(view).into_response(),
        Err(error) => storage_failure(error).into_response(),
    }
}
