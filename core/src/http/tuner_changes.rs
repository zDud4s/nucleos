//! `GET /projects/{id}/tuner-changes`: the parameter writes the tuner made in a project.
//!
//! Read-only view over the history of `workflows::param_service`: a tuner change is a history row
//! whose actor is `tuner:<id>`. Like `/workflow-params*`, the route is in no scope table of
//! `auth.rs`, so only the control token and an Admin key reach it.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

use super::common::{project_is_on_the_roster, refusal_with_detail};
use crate::state::AppState;
use crate::workflows::param_service::{self, Ctx};

type Refused = (StatusCode, Json<Value>);

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/projects/{id}/tuner-changes", get(list))
}

/// `GET /projects/{id}/tuner-changes`: every tuner write of every parameter of the pinned bundles,
/// newest first within each parameter. An empty list when the tuner has written nothing.
async fn list(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Refused> {
    project_is_on_the_roster(&state, &id).await?;
    let pins = crate::project::rules::pins(&id).map_err(|error| {
        refusal_with_detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            "unreadable_pins",
            error.to_string(),
        )
    })?;
    let (Some(library), Some(machine)) = (
        state.workflow_library.as_deref(),
        state.machine_config_root.as_deref(),
    ) else {
        return Ok(Json(json!({ "changes": [] })));
    };
    let mut changes = Vec::new();
    for pin in &pins.workflows {
        let Some(ctx) = Ctx::for_pin(library, machine, &id, pin) else {
            continue;
        };
        let Ok(items) = param_service::state(&state.pool, &ctx).await else {
            continue;
        };
        for item in &items {
            let Ok(rows) = param_service::history(&state.pool, &ctx, &item.name).await else {
                continue;
            };
            changes.extend(
                rows.iter()
                    .filter(|row| row.actor.starts_with("tuner:"))
                    .map(|row| {
                        json!({
                            "bundle": pin.name,
                            "name": item.name,
                            "version": row.version,
                            "value": row.value,
                            "kind": row.kind.as_str(),
                            "actor": row.actor,
                            "reason": row.reason,
                            "rolled_back_to": row.rolled_back_to,
                            "written_at": row.written_at,
                        })
                    }),
            );
        }
    }
    Ok(Json(json!({ "changes": changes })))
}
