//! The visual editor's doors (spec `2026-11-25-editor-visual-de-workflows-design`): read a project's
//! own copy of a workflow as filed, check a draft, save it, create a workflow, and take an adopted
//! folder as the project's own.
//!
//! Every one of them touches only the project's copy, never the library, which is still written by
//! publish alone. The disk work is `workflows::editor`; this file maps its answers to statuses.

use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::workflows::Refused;
use crate::workflows::editor::{self, EditError};
use crate::workflows::graph::Graph;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/projects/{id}/workflows/{name}/graph/source",
            get(get_project_workflow_graph_source),
        )
        .route(
            "/projects/{id}/workflows/{name}/graph/validate",
            post(post_project_workflow_graph_validate),
        )
        // `new` is not a workflow name here: it would be read as one beside `{name}` routes.
        .route(
            "/projects/{id}/workflows/new",
            post(post_project_workflow_new),
        )
        .route(
            "/projects/{id}/workflows/{name}/copy-to-edit",
            post(post_project_workflow_copy_to_edit),
        )
}

/// Why a request stopped, from either half: the pin or the files.
enum Stop {
    Pin(Refused),
    Edit(EditError),
}

impl From<Refused> for Stop {
    fn from(refused: Refused) -> Self {
        Stop::Pin(refused)
    }
}

impl From<EditError> for Stop {
    fn from(error: EditError) -> Self {
        Stop::Edit(error)
    }
}

fn stop_refusal(stop: Stop) -> (StatusCode, Json<serde_json::Value>) {
    match stop {
        Stop::Pin(refused) => workflow_refusal(refused),
        Stop::Edit(error) => edit_refusal(error),
    }
}

fn edit_refusal(error: EditError) -> (StatusCode, Json<serde_json::Value>) {
    match error {
        EditError::BadYaml(detail) => {
            refusal_with_detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid_graph", detail)
        }
        EditError::BadGraph => refusal(StatusCode::BAD_REQUEST, "bad_graph"),
        EditError::BadBodyPath(path) => {
            refusal_with_detail(StatusCode::BAD_REQUEST, "bad_body_path", path)
        }
        EditError::BodyTooLarge(path) => {
            refusal_with_detail(StatusCode::PAYLOAD_TOO_LARGE, "body_too_large", path)
        }
        EditError::Conflict { current } => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "refusal": "revision_conflict", "revision": current })),
        ),
        EditError::Invalid(problems) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "refusal": "invalid_graph",
                "detail": problems.first().map(|problem| problem.message.clone()),
                "errors": problems,
            })),
        ),
        EditError::Io(detail) => {
            refusal_with_detail(StatusCode::INTERNAL_SERVER_ERROR, "internal", detail)
        }
        EditError::NotInstalled => refusal(StatusCode::NOT_FOUND, "not_installed"),
        EditError::BadName => refusal(StatusCode::UNPROCESSABLE_ENTITY, "bad_name"),
        EditError::Exists => refusal(StatusCode::CONFLICT, "already_exists"),
        EditError::NotAdopted => refusal(StatusCode::CONFLICT, "not_adopted"),
    }
}

/// The folder an editor request may touch: the pin's own ejected copy, or the refusal that says why
/// there is none.
fn editable(project_id: &str, name: &str, root: &std::path::Path) -> Result<PathBuf, Refused> {
    let pin = crate::project::rules::pins(project_id)
        .map_err(|error| Refused::Io(error.to_string()))?
        .workflows
        .into_iter()
        .find(|pin| pin.name == name)
        .ok_or(Refused::NotInstalled)?;
    editor::editable_dir(root, &pin)
}

fn joined<T>(
    result: Result<Result<T, Stop>, tokio::task::JoinError>,
) -> Result<T, (StatusCode, Json<serde_json::Value>)> {
    result
        .map_err(|_| refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal"))?
        .map_err(stop_refusal)
}

/// The graph as filed, its bodies, the revision a save must send back, and what is wrong with it.
/// A graph that is invalid by the rules still opens, so it can be repaired; only a file that does
/// not deserialize at all is refused.
pub(super) async fn get_project_workflow_graph_source(
    State(state): State<AppState>,
    Path((id, name)): Path<(String, String)>,
) -> Result<Json<editor::Source>, (StatusCode, Json<serde_json::Value>)> {
    let root = resolve_project_root(&state, &id)
        .await
        .map_err(|status| refusal(status, "no_project_root"))?;
    joined(
        tokio::task::spawn_blocking(move || {
            let dir = editable(&id, &name, &root)?;
            Ok::<_, Stop>(editor::read_source(&dir)?)
        })
        .await,
    )
    .map(Json)
}

#[derive(Deserialize)]
pub(super) struct ValidateRequest {
    graph: serde_json::Value,
}

/// Every problem a draft has, per node and per edge. Writes nothing.
pub(super) async fn post_project_workflow_graph_validate(
    State(state): State<AppState>,
    Path((id, name)): Path<(String, String)>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let root = resolve_project_root(&state, &id)
        .await
        .map_err(|status| refusal(status, "no_project_root"))?;
    joined(
        tokio::task::spawn_blocking(move || {
            editable(&id, &name, &root)?;
            let request: ValidateRequest =
                serde_json::from_value(body).map_err(|_| EditError::BadGraph)?;
            let graph: Graph =
                serde_json::from_value(request.graph).map_err(|_| EditError::BadGraph)?;
            let errors = editor::check(&graph);
            Ok::<_, Stop>(serde_json::json!({ "ok": errors.is_empty(), "errors": errors }))
        })
        .await,
    )
    .map(Json)
}

#[derive(Deserialize)]
struct SaveRequest {
    graph: serde_json::Value,
    #[serde(default)]
    bodies: BTreeMap<String, String>,
    revision: String,
    /// Old node id to new one, for a node the editor renamed: its overlay row follows it.
    #[serde(default)]
    renames: BTreeMap<String, String>,
}

/// Save a graph and its bodies, if the files are still at the revision the editor read.
///
/// The kill switch is asked first, like every write to a project's folder. The overlay is kept in
/// step afterwards: a row follows a renamed node and a row for a node that is gone is dropped.
pub(super) async fn put_project_workflow_graph(
    State(state): State<AppState>,
    Path((id, name)): Path<(String, String)>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let (root, _library) = workflow_write_root(&state, &id).await?;
    let (project_id, workflow) = (id.clone(), name.clone());
    let (revision, ids, renames) = joined(
        tokio::task::spawn_blocking(move || {
            let dir = editable(&project_id, &workflow, &root)?;
            let request: SaveRequest =
                serde_json::from_value(body).map_err(|_| EditError::BadGraph)?;
            let graph: Graph =
                serde_json::from_value(request.graph).map_err(|_| EditError::BadGraph)?;
            let revision = editor::save(&dir, &graph, &request.bodies, &request.revision)?;
            let ids: BTreeSet<String> = graph.nodes.iter().map(|node| node.id.clone()).collect();
            Ok::<_, Stop>((revision, ids, request.renames))
        })
        .await,
    )?;
    // The files are saved by now; an overlay that could not follow is left as it was, which is
    // information rather than damage, so it is logged and not turned into a failed save.
    if let Err(error) = editor::graph_saved(&state.pool, &id, &name, &ids, &renames).await {
        tracing::warn!(%error, project_id = %id, workflow = %name, "a saved graph's overlay was not updated");
    }
    workflow_feed(&state, &id, &format!("{name} graph saved from the editor")).await;
    Ok(Json(serde_json::json!({ "revision": revision })))
}

#[derive(Deserialize)]
pub(super) struct NewRequest {
    name: String,
}

/// A workflow of the project's own, empty, already its own copy and so editable at once.
pub(super) async fn post_project_workflow_new(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<NewRequest>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    let (root, _library) = workflow_write_root(&state, &id).await?;
    editor::create_workflow(&state.pool, &root, &id, &body.name, chrono::Utc::now())
        .await
        .map_err(edit_refusal)?;
    workflow_feed(&state, &id, &format!("{} created in the editor", body.name)).await;
    Ok(StatusCode::NO_CONTENT)
}

/// Take an adopted folder as the project's own copy so the editor may write it. The adopted folder
/// itself is left as it was.
pub(super) async fn post_project_workflow_copy_to_edit(
    State(state): State<AppState>,
    Path((id, name)): Path<(String, String)>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    let (root, _library) = workflow_write_root(&state, &id).await?;
    editor::copy_to_edit(&state.pool, &root, &id, &name, chrono::Utc::now())
        .await
        .map_err(edit_refusal)?;
    workflow_feed(&state, &id, &format!("{name} copied to edit")).await;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use crate::http::tests::{
        library_with, project_with_rules, test_state, with_project_home, workflow_call,
    };
    use axum::http::StatusCode;
    use serde_json::{Value, json};

    const URL: &str = "/projects/alpha/workflows";

    struct World {
        state: crate::state::AppState,
        project: tempfile::TempDir,
        _library: tempfile::TempDir,
        _home: tempfile::TempDir,
    }

    async fn world() -> World {
        let mut state = test_state().await;
        let (library_dir, library) = library_with(&[("harness", "1.0", "description: x\n")]);
        state.workflow_library = Some(library);
        let home = with_project_home(&mut state);
        let project = project_with_rules(&state, "alpha", "gate_command: cargo test\n").await;
        World {
            state,
            project,
            _library: library_dir,
            _home: home,
        }
    }

    async fn call(
        world: &World,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        workflow_call(world.state.clone(), method, uri, body).await
    }

    /// An ejected, empty workflow called `mine`, and the revision of its graph.
    async fn mine(world: &World) -> String {
        let (status, body) = call(
            world,
            "POST",
            &format!("{URL}/new"),
            Some(json!({"name": "mine"})),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        source(world).await["revision"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn source(world: &World) -> Value {
        let (status, body) = call(world, "GET", &format!("{URL}/mine/graph/source"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    fn put_body(graph: Value, bodies: Value, revision: &str) -> Value {
        json!({ "graph": graph, "bodies": bodies, "revision": revision })
    }

    fn plan_graph() -> Value {
        json!({
            "nodes": [{"id": "plan", "type": "agent", "body": "nodes/plan.md"}],
            "edges": []
        })
    }

    fn mine_dir(world: &World) -> std::path::PathBuf {
        world.project.path().join(".nucleos/workflows/mine")
    }

    #[tokio::test]
    async fn editor_get_source_returns_graph_bodies_revision_and_problems() {
        let world = world().await;
        mine(&world).await;
        let dir = mine_dir(&world);
        std::fs::create_dir_all(dir.join("nodes")).unwrap();
        std::fs::write(dir.join("nodes/plan.md"), "think").unwrap();
        // A graph that breaks a rule still opens, with the problem named on its node.
        std::fs::write(
            dir.join("graph.yaml"),
            "nodes:\n  - {id: plan, type: agent, body: nodes/plan.md}\n  - {id: gate, type: command}\n",
        )
        .unwrap();
        let body = source(&world).await;
        assert_eq!(body["graph"]["nodes"][0]["id"], "plan");
        assert_eq!(body["bodies"]["nodes/plan.md"], "think");
        assert!(body["revision"].as_str().unwrap().len() > 8);
        assert_eq!(body["problems"][0]["node"], "gate");

        std::fs::write(dir.join("graph.yaml"), "nodes: [").unwrap();
        let (status, body) = call(&world, "GET", &format!("{URL}/mine/graph/source"), None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["refusal"], "invalid_graph");

        let (status, body) = call(&world, "GET", &format!("{URL}/ghost/graph/source"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["refusal"], "not_installed");
    }

    #[tokio::test]
    async fn editor_validate_returns_errors_per_node_and_writes_nothing() {
        let world = world().await;
        let revision = mine(&world).await;
        let draft = json!({"nodes": [{"id": "gate", "type": "command"}], "edges": []});
        let (status, body) = call(
            &world,
            "POST",
            &format!("{URL}/mine/graph/validate"),
            Some(json!({"graph": draft})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], false);
        assert_eq!(body["errors"][0]["node"], "gate");

        let (_, body) = call(
            &world,
            "POST",
            &format!("{URL}/mine/graph/validate"),
            Some(json!({"graph": plan_graph()})),
        )
        .await;
        assert_eq!(body["ok"], true);

        let (status, body) = call(
            &world,
            "POST",
            &format!("{URL}/mine/graph/validate"),
            Some(json!({"graph": {"nodes": 3}})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["refusal"], "bad_graph");

        assert_eq!(source(&world).await["revision"], revision);
        assert_eq!(
            std::fs::read_to_string(mine_dir(&world).join("graph.yaml")).unwrap(),
            "nodes: []\nedges: []\n"
        );
    }

    #[tokio::test]
    async fn editor_put_refuses_an_invalid_graph_with_every_error() {
        let world = world().await;
        let revision = mine(&world).await;
        let draft = json!({"nodes": [{"id": "a", "type": "command"}, {"id": "b", "type": "command"}], "edges": []});
        let (status, body) = call(
            &world,
            "PUT",
            &format!("{URL}/mine/graph"),
            Some(put_body(draft, json!({}), &revision)),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["refusal"], "invalid_graph");
        assert_eq!(body["errors"].as_array().unwrap().len(), 2);
        assert_eq!(source(&world).await["revision"], revision);
    }

    #[tokio::test]
    async fn editor_put_refuses_a_stale_revision_and_writes_nothing() {
        let world = world().await;
        let revision = mine(&world).await;
        let (status, body) = call(
            &world,
            "PUT",
            &format!("{URL}/mine/graph"),
            Some(put_body(
                plan_graph(),
                json!({"nodes/plan.md": "x"}),
                "sha256:stale",
            )),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["refusal"], "revision_conflict");
        assert_eq!(body["revision"], revision);
        assert!(!mine_dir(&world).join("nodes").exists());
    }

    #[tokio::test]
    async fn editor_put_refuses_a_referenced_pin_and_an_adopted_pin() {
        let world = world().await;
        // Pinned from the library and never ejected: no copy of the project's own to write.
        let (status, body) = call(
            &world,
            "POST",
            URL,
            Some(json!({"name": "harness", "version": "1.0"})),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let put = put_body(plan_graph(), json!({}), "r");
        let (status, body) = call(
            &world,
            "PUT",
            &format!("{URL}/harness/graph"),
            Some(put.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["refusal"], "not_ejected");

        std::fs::create_dir_all(world.project.path().join(".ai")).unwrap();
        std::fs::write(
            world.project.path().join(".ai/graph.yaml"),
            "nodes:\n  - {id: plan, type: agent}\n",
        )
        .unwrap();
        let (status, body) = call(
            &world,
            "POST",
            &format!("{URL}/adopt"),
            Some(json!({"name": "old", "path": ".ai"})),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        for (method, uri) in [("PUT", "old/graph"), ("GET", "old/graph/source")] {
            let (status, body) = call(
                &world,
                method,
                &format!("{URL}/{uri}"),
                Some(put.clone()).filter(|_| method == "PUT"),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["refusal"], "adopted");
        }
        assert_eq!(
            std::fs::read_to_string(world.project.path().join(".ai/graph.yaml")).unwrap(),
            "nodes:\n  - {id: plan, type: agent}\n"
        );
    }

    #[tokio::test]
    async fn editor_put_refuses_a_body_path_outside_the_bundle() {
        let world = world().await;
        let revision = mine(&world).await;
        let escaping = json!({"nodes": [{"id": "plan", "type": "agent", "body": "../../escape.md"}], "edges": []});
        let (status, body) = call(
            &world,
            "PUT",
            &format!("{URL}/mine/graph"),
            Some(put_body(escaping, json!({}), &revision)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["refusal"], "bad_body_path");
        let (status, body) = call(
            &world,
            "PUT",
            &format!("{URL}/mine/graph"),
            Some(put_body(plan_graph(), json!({"stray.md": "x"}), &revision)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (status, body) = call(
            &world,
            "PUT",
            &format!("{URL}/mine/graph"),
            Some(put_body(
                plan_graph(),
                json!({"nodes/plan.md": "x".repeat(300 * 1024)}),
                &revision,
            )),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
        assert_eq!(body["refusal"], "body_too_large");
    }

    #[tokio::test]
    async fn editor_put_writes_graph_and_bodies_and_the_revision_round_trips() {
        let world = world().await;
        let revision = mine(&world).await;
        let (status, body) = call(
            &world,
            "PUT",
            &format!("{URL}/mine/graph"),
            Some(put_body(
                plan_graph(),
                json!({"nodes/plan.md": "think"}),
                &revision,
            )),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let saved = body["revision"].as_str().unwrap().to_string();
        assert_ne!(saved, revision);
        let read = source(&world).await;
        assert_eq!(read["revision"], saved);
        assert_eq!(read["bodies"]["nodes/plan.md"], "think");
        assert_eq!(read["graph"]["nodes"][0]["id"], "plan");
        // The revision it answered is the one the next save needs.
        let (status, body) = call(
            &world,
            "PUT",
            &format!("{URL}/mine/graph"),
            Some(put_body(
                plan_graph(),
                json!({"nodes/plan.md": "think more"}),
                &saved,
            )),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn editor_put_drops_an_orphaned_overlay_and_follows_a_rename() {
        let world = world().await;
        let revision = mine(&world).await;
        for node in ["plan", "gone", "old"] {
            let (status, body) = call(
                &world,
                "POST",
                &format!("{URL}/mine/nodes/{node}"),
                Some(json!({"command": "make check"})),
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        }
        let draft = json!({"nodes": [{"id": "plan", "type": "agent"}, {"id": "new", "type": "agent"}], "edges": []});
        let mut put = put_body(draft, json!({}), &revision);
        put["renames"] = json!({"old": "new"});
        let (status, body) = call(&world, "PUT", &format!("{URL}/mine/graph"), Some(put)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let pins = crate::project::rules::pins("alpha").unwrap();
        let kept: Vec<&str> = pins.workflows[0].nodes.keys().map(String::as_str).collect();
        assert_eq!(kept, ["new", "plan"]);
    }

    #[tokio::test]
    async fn editor_new_creates_an_ejected_listed_workflow_that_can_be_edited() {
        let world = world().await;
        let revision = mine(&world).await;
        let (_, listed) = call(&world, "GET", URL, None).await;
        let entry = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == "mine")
            .expect("listed");
        assert_eq!(entry["version"], "0.1.0");
        assert!(entry["ejected_at"].is_string(), "{entry}");
        assert_eq!(
            std::fs::read_to_string(mine_dir(&world).join("bundle.yaml")).unwrap(),
            "name: mine\nversion: 0.1.0\norigin: project:mine\n"
        );
        let (status, body) = call(
            &world,
            "PUT",
            &format!("{URL}/mine/graph"),
            Some(put_body(plan_graph(), json!({}), &revision)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn editor_new_refuses_an_existing_name() {
        let world = world().await;
        mine(&world).await;
        let (status, body) = call(
            &world,
            "POST",
            &format!("{URL}/new"),
            Some(json!({"name": "mine"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["refusal"], "already_exists");
        for bad in ["new", "adopt", "../x", ""] {
            let (status, body) = call(
                &world,
                "POST",
                &format!("{URL}/new"),
                Some(json!({"name": bad})),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
            assert_eq!(body["refusal"], "bad_name");
        }
    }

    #[tokio::test]
    async fn editor_copy_to_edit_makes_an_adopted_workflow_editable() {
        let world = world().await;
        let adopted = world.project.path().join(".ai");
        std::fs::create_dir_all(adopted.join("nodes")).unwrap();
        std::fs::write(
            adopted.join("graph.yaml"),
            "nodes:\n  - {id: plan, type: agent, body: nodes/plan.md}\n",
        )
        .unwrap();
        std::fs::write(adopted.join("nodes/plan.md"), "think").unwrap();
        let (status, body) = call(
            &world,
            "POST",
            &format!("{URL}/adopt"),
            Some(json!({"name": "mine", "path": ".ai"})),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

        let (status, body) = call(&world, "POST", &format!("{URL}/mine/copy-to-edit"), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let read = source(&world).await;
        assert_eq!(read["bodies"]["nodes/plan.md"], "think");
        assert_eq!(
            std::fs::read_to_string(adopted.join("nodes/plan.md")).unwrap(),
            "think"
        );

        // Now its own copy, so there is nothing adopted left to take.
        let (status, body) = call(&world, "POST", &format!("{URL}/mine/copy-to-edit"), None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["refusal"], "not_adopted");
        let (status, body) = call(&world, "POST", &format!("{URL}/ghost/copy-to-edit"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }
}
