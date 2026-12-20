//! `PATCH /trees/{id}`: edits what a tree's owner may still change after the launch.
//!
//! The body is a JSON object of optional fields, read as a raw map so that a field the route does
//! not edit is named in the refusal. Editable: `priority`, `after`, `land`, `engine`, `title` and
//! `purpose`; everything else is fixed at launch (422). Every field is checked in memory first and
//! the job is written once, so a refusal changes nothing. The answer is `GET /trees/{id}` plus
//! `changed`, the fields that really changed.

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde_json::{Map, Value, json};

use super::http::{
    ENGINE_KEY, LAND_MODES, LAUNCH_PURPOSE_MAX, LAUNCH_TITLE_MAX, Refusal, bad_body, db_refusal,
    engine_of, get_tree, job_lock, load_job, now, refuse, store_refusal,
};
use super::model::JOB_TERMINAL_STATE;
use super::store::{self, TreeJob};
use super::{after, root_pending, slots};
use crate::engines::choice::{EngineArg, RoleMap};
use crate::state::AppState;

/// The fields the route edits, in the order the answer lists them.
const EDITABLE: [&str; 6] = ["priority", "after", "land", "engine", "title", "purpose"];
/// What a change of `engine` does not reach.
const ENGINE_NOTE: &str =
    "engine applies only to nodes started afterwards; running nodes keep theirs";
/// The feed kind of an edit.
const FEED_KIND: &str = "work_tree_updated";

/// The body, checked field by field. `None` is a field the body does not carry.
#[derive(Default)]
struct Edit {
    priority: Option<bool>,
    /// `Some(None)` clears the dependency.
    after: Option<Option<String>>,
    land: Option<String>,
    /// `Some(None)` clears the pin (an empty map).
    engine: Option<Option<RoleMap>>,
    title: Option<String>,
    purpose: Option<String>,
}

fn unprocessable(message: impl Into<String>) -> Refusal {
    refuse(StatusCode::UNPROCESSABLE_ENTITY, message)
}

/// A trimmed, non-blank text of at most `max` characters.
fn text_field(field: &str, value: &Value, max: usize) -> Result<String, Refusal> {
    let Some(text) = value.as_str().map(str::trim) else {
        return Err(unprocessable(format!("{field} must be a string")));
    };
    if text.is_empty() {
        return Err(unprocessable(format!(
            "{field} is required: write it in plain language for the owner"
        )));
    }
    let length = text.chars().count();
    if length > max {
        return Err(unprocessable(format!(
            "{field} is {length} characters; the limit is {max}. Shorten it and send it again"
        )));
    }
    Ok(text.to_owned())
}

impl Edit {
    /// Reads the body. A `null` stands for an absent field, except `after: null`, which clears.
    fn parse(fields: &Map<String, Value>) -> Result<Self, Refusal> {
        let foreign: Vec<&str> = fields
            .keys()
            .map(String::as_str)
            .filter(|key| !EDITABLE.contains(key))
            .collect();
        if !foreign.is_empty() {
            return Err(unprocessable(format!(
                "{} not editable: only {} can change after the launch",
                foreign
                    .iter()
                    .map(|key| format!("{key:?}"))
                    .collect::<Vec<_>>()
                    .join(", "),
                EDITABLE.join(", ")
            )));
        }
        let present = |key: &str| fields.get(key).filter(|value| !value.is_null());
        let mut edit = Self::default();
        if let Some(value) = present("priority") {
            edit.priority = Some(
                value
                    .as_bool()
                    .ok_or_else(|| unprocessable("priority must be true or false"))?,
            );
        }
        match fields.get("after") {
            None => {}
            Some(Value::Null) => edit.after = Some(None),
            Some(Value::String(text)) => {
                let text = text.trim();
                edit.after = Some((!text.is_empty()).then(|| text.to_owned()));
            }
            Some(_) => return Err(unprocessable("after must be a tree id or null")),
        }
        if let Some(value) = present("land") {
            let mode = value.as_str().map(str::trim).unwrap_or_default();
            if !LAND_MODES.contains(&mode) {
                return Err(unprocessable(format!(
                    "land must be one of {LAND_MODES:?}, not {value}"
                )));
            }
            edit.land = Some(mode.to_owned());
        }
        if let Some(value) = present("engine") {
            let arg: EngineArg = serde_json::from_value(value.clone())
                .map_err(|error| unprocessable(format!("engine: {error}")))?;
            edit.engine = Some(engine_of(Some(arg))?);
        }
        if let Some(value) = present("title") {
            edit.title = Some(text_field("title", value, LAUNCH_TITLE_MAX)?);
        }
        if let Some(value) = present("purpose") {
            edit.purpose = Some(text_field("purpose", value, LAUNCH_PURPOSE_MAX)?);
        }
        if edit.is_empty() {
            return Err(unprocessable(format!(
                "name at least one field to change: {}",
                EDITABLE.join(", ")
            )));
        }
        Ok(edit)
    }

    fn is_empty(&self) -> bool {
        self.priority.is_none()
            && self.after.is_none()
            && self.land.is_none()
            && self.engine.is_none()
            && self.title.is_none()
            && self.purpose.is_none()
    }
}

/// What an edit did.
#[derive(Default)]
struct Outcome {
    changed: Vec<&'static str>,
    lines: Vec<String>,
    /// The dependency was dropped: the root run must start, once the job lock is free.
    release: bool,
}

impl Outcome {
    fn record(&mut self, field: &'static str, line: String) {
        self.changed.push(field);
        self.lines.push(line);
    }
}

/// `PATCH /trees/{id}`.
pub(super) async fn patch_tree(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Json<Value>, Refusal> {
    let Json(body) = body.map_err(bad_body)?;
    let Value::Object(fields) = body else {
        return Err(unprocessable("the body must be a JSON object"));
    };
    let edit = Edit::parse(&fields)?;
    let outcome = {
        let lock = job_lock(&id);
        let _guard = lock.lock().await;
        let mut job = load_job(&state, &id).await?;
        if job.state == JOB_TERMINAL_STATE {
            return Err(refuse(
                StatusCode::CONFLICT,
                format!("tree {id} is finished or abandoned and can no longer be edited"),
            ));
        }
        apply(&state, &mut job, &edit).await?
    };
    if outcome.release {
        // Drops the mark and starts the root; a refused start is retried by the sweep.
        after::launch_without(&state, &id).await;
    }
    for line in &outcome.lines {
        let _ = crate::feed::append(&state.pool, None, FEED_KIND, line, None, None).await;
    }
    let Json(mut answer) = get_tree(State(state), Path(id)).await?;
    answer["changed"] = json!(outcome.changed);
    if outcome.changed.contains(&"engine") {
        answer["note"] = json!(ENGINE_NOTE);
    }
    Ok(Json(answer))
}

/// Checks every requested field against `job`, then writes the job once. Holds the job lock.
async fn apply(state: &AppState, job: &mut TreeJob, edit: &Edit) -> Result<Outcome, Refusal> {
    let mut outcome = Outcome::default();
    let mut manifest_changed = false;
    // The project cap check and the write that makes the tree count are one step.
    let mut admission = None;
    if let Some(want) = edit.priority
        && want != slots::is_vip(&job.manifest)
    {
        if want {
            admission = Some(slots::ADMISSION.lock().await);
            let root = job.manifest.project_root.clone();
            let cap = slots::vip_cap(&root);
            let live = slots::project_live_vip_branches(&state.pool, &root).await
                + slots::consuming_leaves(&state.pool, &job.manifest).await;
            if live > cap {
                return Err(refuse(
                    StatusCode::CONFLICT,
                    format!(
                        "{}: tree.max_live_vip is {cap} and the project's VIP trees would run \
                         {live} live leaves with this one; wait for one to end or raise the cap",
                        super::budget::VIP_LIMIT_REASON
                    ),
                ));
            }
            job.manifest
                .extra
                .insert(slots::PRIORITY_KEY.to_owned(), json!(true));
            outcome.record("priority", format!("tree job {} is now a VIP tree", job.id));
        } else {
            job.manifest.extra.remove(slots::PRIORITY_KEY);
            outcome.record(
                "priority",
                format!("tree job {} is no longer a VIP tree", job.id),
            );
        }
        manifest_changed = true;
    }
    if let Some(target) = &edit.after {
        manifest_changed |= apply_after(state, job, target.as_deref(), &mut outcome).await?;
    }
    if let Some(mode) = &edit.land {
        let extra = &job.manifest.extra;
        if ["land_id", "land_sha", "finish"]
            .iter()
            .any(|key| extra.contains_key(*key))
        {
            return Err(refuse(
                StatusCode::CONFLICT,
                format!(
                    "tree {} is already landing or finished: land can no longer change",
                    job.id
                ),
            ));
        }
        let current = extra.get("landing").and_then(Value::as_str);
        let same = current == Some(mode.as_str()) || (current == Some("held") && mode == "hold");
        if !same {
            job.manifest.extra.insert("landing".to_owned(), json!(mode));
            outcome.record("land", format!("tree job {} lands as {mode}", job.id));
            manifest_changed = true;
        }
    }
    if let Some(engine) = &edit.engine {
        let wanted = engine.as_ref().map(|map| json!(map));
        if job.manifest.extra.get(ENGINE_KEY) != wanted.as_ref() {
            match wanted {
                Some(map) => job.manifest.extra.insert(ENGINE_KEY.to_owned(), map),
                None => job.manifest.extra.remove(ENGINE_KEY),
            };
            outcome.record(
                "engine",
                format!(
                    "tree job {}: engine changed for nodes started from now on",
                    job.id
                ),
            );
            manifest_changed = true;
        }
    }
    let (old_title, old_purpose): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT title, purpose FROM tree_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_optional(&state.pool)
            .await
            .map_err(db_refusal)?
            .unwrap_or((None, None));
    let title = edit
        .title
        .clone()
        .filter(|text| old_title.as_ref() != Some(text));
    let purpose = edit
        .purpose
        .clone()
        .filter(|text| old_purpose.as_ref() != Some(text));
    if title.is_some() {
        outcome.record("title", format!("tree job {} has a new title", job.id));
    }
    if purpose.is_some() {
        outcome.record("purpose", format!("tree job {} has a new purpose", job.id));
    }
    if outcome.changed.is_empty() {
        return Ok(outcome);
    }
    job.updated_at = now();
    if manifest_changed {
        store::update(&state.pool, job)
            .await
            .map_err(store_refusal)?;
    }
    // `store::update` writes only state and manifest: the two text columns go in directly.
    sqlx::query(
        "UPDATE tree_jobs SET title = COALESCE(?, title), purpose = COALESCE(?, purpose), \
         updated_at = ? WHERE id = ?",
    )
    .bind(title)
    .bind(purpose)
    .bind(&job.updated_at)
    .bind(&job.id)
    .execute(&state.pool)
    .await
    .map_err(db_refusal)?;
    drop(admission);
    Ok(outcome)
}

/// The edit of `after`: sets, replaces or clears the dependency of a tree whose root has not
/// started. Answers whether the manifest changed. A clear leaves the mark for
/// `after::launch_without`, which drops it and starts the root.
async fn apply_after(
    state: &AppState,
    job: &mut TreeJob,
    target: Option<&str>,
    outcome: &mut Outcome,
) -> Result<bool, Refusal> {
    let waiting = after::is_waiting(job);
    let not_started = job.manifest.extra.contains_key(root_pending::MARKER);
    if !waiting && !not_started {
        return Err(refuse(
            StatusCode::CONFLICT,
            format!(
                "tree {}: the root run has already started, so `after` can no longer change",
                job.id
            ),
        ));
    }
    let Some(pred_id) = target else {
        return clear_after(job, waiting, outcome);
    };
    if pred_id == job.id {
        return Err(unprocessable(format!(
            "tree {} cannot wait for itself",
            job.id
        )));
    }
    let pred = store::load(&state.pool, pred_id)
        .await
        .map_err(store_refusal)?
        .ok_or_else(|| unprocessable(format!("after: tree {pred_id} does not exist")))?;
    if pred.project_id != job.project_id {
        return Err(unprocessable(format!(
            "after: tree {pred_id} belongs to another project than tree {}",
            job.id
        )));
    }
    let mut seen = vec![pred.id.clone()];
    let mut cursor = pred.clone();
    while let Some(next) = after::predecessor_of(&cursor) {
        if next == job.id {
            return Err(refuse(
                StatusCode::CONFLICT,
                format!(
                    "after: tree {pred_id} already waits for tree {}, so this would be a cycle",
                    job.id
                ),
            ));
        }
        if seen.contains(&next) {
            break;
        }
        seen.push(next.clone());
        let Some(following) = store::load(&state.pool, &next)
            .await
            .map_err(store_refusal)?
        else {
            break;
        };
        cursor = following;
    }
    match after::evaluate(&pred, job.feature_branch.as_deref()) {
        after::Verdict::Satisfied => clear_after(job, waiting, outcome),
        after::Verdict::Refused(reason) => Err(refuse(
            StatusCode::CONFLICT,
            format!("after: {reason}, so tree {} would wait for ever", job.id),
        )),
        after::Verdict::Waiting(reason) => {
            let unchanged = waiting
                && after::predecessor_of(job).as_deref() == Some(pred_id)
                && job.manifest.extra[after::MARKER]["reason"].as_str() == Some(reason.as_str());
            if unchanged {
                return Ok(false);
            }
            let since = match after::predecessor_of(job).as_deref() {
                Some(current) if current == pred_id => job.manifest.extra[after::MARKER]["since"]
                    .as_str()
                    .map_or_else(now, str::to_owned),
                _ => now(),
            };
            job.manifest.extra.insert(
                after::MARKER.to_owned(),
                after::mark_value(pred_id, &since, &reason),
            );
            job.manifest.extra.remove(root_pending::MARKER);
            outcome.record(
                "after",
                format!("tree job {} waits for tree {pred_id}: {reason}", job.id),
            );
            Ok(true)
        }
    }
}

/// A cleared dependency: a waiting tree is released (the mark goes with the root start); a tree
/// that does not wait has nothing to clear.
fn clear_after(job: &TreeJob, waiting: bool, outcome: &mut Outcome) -> Result<bool, Refusal> {
    if !waiting {
        return Ok(false);
    }
    outcome.release = true;
    outcome.record(
        "after",
        format!(
            "tree job {}: the owner dropped `after`, so the root run is released",
            job.id
        ),
    );
    Ok(false)
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::{Value, json};
    use sqlx::SqlitePool;
    use tower::ServiceExt;

    use crate::state::AppState;
    use crate::tree_job::http::routes;
    use crate::tree_job::model::{Branch, Manifest};
    use crate::tree_job::store::{self, TreeJob};

    const CREATED: &str = "2026-12-19T10:00:00+00:00";
    const JOB: &str = "job-1";
    const PROJECT: &str = "project-0";

    fn project_root() -> String {
        std::env::temp_dir().to_string_lossy().replace('\\', "/")
    }

    async fn test_state() -> AppState {
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(std::time::Duration::from_secs(5)),
            std::time::Duration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        state
    }

    fn app(state: &AppState) -> Router {
        routes().with_state(state.clone())
    }

    async fn patch(app: &Router, id: &str, body: Value) -> (StatusCode, Value) {
        let request = Request::builder()
            .method("PATCH")
            .uri(format!("/trees/{id}"))
            .header("Authorization", "Bearer test-token")
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// Stores an open tree of `PROJECT` under `root`, with `extra` on its manifest and `branches`.
    async fn seed(
        pool: &SqlitePool,
        id: &str,
        root: &str,
        extra: &[(&str, Value)],
        branches: Vec<Branch>,
    ) {
        let mut manifest = Manifest::new(id, "feat/tree", "Ship it", root, &[]);
        manifest.state = "open".to_owned();
        for branch in branches {
            manifest.branches.insert(branch.name.clone(), branch);
        }
        for (key, value) in extra {
            manifest.extra.insert((*key).to_owned(), value.clone());
        }
        let root_node_id = format!("{id}-root");
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, tree_job_id,
                                     created_at, updated_at)
             VALUES (?, ?, 0, 'root', 'title', 'goal', 'running', ?, ?, ?)",
        )
        .bind(&root_node_id)
        .bind(&root_node_id)
        .bind(id)
        .bind(CREATED)
        .bind(CREATED)
        .execute(pool)
        .await
        .unwrap();
        let job = TreeJob {
            id: id.to_owned(),
            root_node_id,
            project_id: Some(PROJECT.to_owned()),
            feature_branch: Some("feat/tree".to_owned()),
            goal: "Ship it".to_owned(),
            state: "open".to_owned(),
            manifest,
            contract: None,
            created_at: CREATED.to_owned(),
            updated_at: CREATED.to_owned(),
        };
        store::save(pool, &job).await.unwrap();
    }

    /// A tree whose root has started: no mark of any kind.
    async fn seed_started(pool: &SqlitePool, id: &str) {
        seed(pool, id, &project_root(), &[], vec![]).await;
    }

    /// A tree stored waiting for `pred`.
    async fn seed_waiting(pool: &SqlitePool, id: &str, pred: &str) {
        let mark = crate::tree_job::after::mark_value(pred, CREATED, "not landed yet");
        seed(pool, id, &project_root(), &[("after", mark)], vec![]).await;
    }

    async fn loaded(pool: &SqlitePool, id: &str) -> TreeJob {
        store::load(pool, id).await.unwrap().unwrap()
    }

    fn building_leaf(name: &str) -> Branch {
        let mut branch = Branch::new(name, &["core/src/x.rs".to_owned()], "core", None);
        branch.state = "building".to_owned();
        branch
    }

    fn error_of(response: &(StatusCode, Value)) -> String {
        response.1["error"].as_str().unwrap_or_default().to_owned()
    }

    #[tokio::test]
    async fn priority_land_engine_title_and_purpose_round_trip() {
        let state = test_state().await;
        seed_started(&state.pool, JOB).await;
        let app = app(&state);

        let response = patch(
            &app,
            JOB,
            json!({
                "priority": true, "land": "integration", "engine": {"leaf": "codex"},
                "title": "  New title ", "purpose": "Because"
            }),
        )
        .await;

        assert_eq!(response.0, StatusCode::OK, "{:?}", response.1);
        assert_eq!(
            response.1["changed"],
            json!(["priority", "land", "engine", "title", "purpose"])
        );
        assert_eq!(response.1["title"], json!("New title"));
        assert_eq!(response.1["purpose"], json!("Because"));
        assert!(response.1["note"].as_str().unwrap().contains("afterwards"));
        let extra = loaded(&state.pool, JOB).await.manifest.extra;
        assert_eq!(extra["priority"], json!(true));
        assert_eq!(extra["landing"], json!("integration"));
        assert_eq!(extra["engine"]["leaf"], json!("codex"));

        let response = patch(
            &app,
            JOB,
            json!({"priority": false, "land": "hold", "engine": {}}),
        )
        .await;

        assert_eq!(response.0, StatusCode::OK, "{:?}", response.1);
        assert_eq!(response.1["changed"], json!(["priority", "land", "engine"]));
        let extra = loaded(&state.pool, JOB).await.manifest.extra;
        assert!(!extra.contains_key("priority") && !extra.contains_key("engine"));
        assert_eq!(extra["landing"], json!("hold"));
    }

    #[tokio::test]
    async fn an_unchanged_value_answers_200_with_nothing_changed() {
        let state = test_state().await;
        seed_started(&state.pool, JOB).await;

        let response = patch(&app(&state), JOB, json!({"priority": false})).await;

        assert_eq!(response.0, StatusCode::OK, "{:?}", response.1);
        assert_eq!(response.1["changed"], json!([]));
    }

    #[tokio::test]
    async fn after_is_set_replaced_and_cleared_on_a_waiting_tree() {
        let state = test_state().await;
        seed_started(&state.pool, "pred").await;
        seed_started(&state.pool, "pred-2").await;
        seed_waiting(&state.pool, JOB, "pred").await;
        let app = app(&state);

        let response = patch(&app, JOB, json!({"after": "pred-2"})).await;

        assert_eq!(response.0, StatusCode::OK, "{:?}", response.1);
        assert_eq!(response.1["changed"], json!(["after"]));
        assert_eq!(response.1["waiting_after"]["tree"], json!("pred-2"));
    }

    #[tokio::test]
    async fn clearing_after_on_a_waiting_tree_releases_it() {
        let state = test_state().await;
        seed_started(&state.pool, "pred").await;
        seed_waiting(&state.pool, JOB, "pred").await;

        let response = patch(&app(&state), JOB, json!({"after": null})).await;

        assert_eq!(response.0, StatusCode::OK, "{:?}", response.1);
        assert_eq!(response.1["changed"], json!(["after"]));
        assert_eq!(response.1["waiting_after"], Value::Null);
        assert!(!crate::tree_job::after::is_waiting(
            &loaded(&state.pool, JOB).await
        ));
    }

    #[tokio::test]
    async fn after_on_a_tree_whose_root_started_is_409() {
        let state = test_state().await;
        seed_started(&state.pool, "pred").await;
        seed_started(&state.pool, JOB).await;

        let response = patch(&app(&state), JOB, json!({"after": "pred"})).await;

        assert_eq!(response.0, StatusCode::CONFLICT, "{:?}", response.1);
        assert!(error_of(&response).contains("already started"));
        assert!(!crate::tree_job::after::is_waiting(
            &loaded(&state.pool, JOB).await
        ));
    }

    #[tokio::test]
    async fn after_refuses_itself_an_unknown_tree_and_a_cycle() {
        let state = test_state().await;
        seed_waiting(&state.pool, "tree-a", JOB).await;
        seed(
            &state.pool,
            JOB,
            &project_root(),
            &[("root_start", json!({"reason": "busy"}))],
            vec![],
        )
        .await;
        let app = app(&state);

        let itself = patch(&app, JOB, json!({"after": JOB})).await;
        let unknown = patch(&app, JOB, json!({"after": "ghost"})).await;
        let cycle = patch(&app, JOB, json!({"after": "tree-a"})).await;

        assert_eq!(itself.0, StatusCode::UNPROCESSABLE_ENTITY, "{itself:?}");
        assert_eq!(unknown.0, StatusCode::UNPROCESSABLE_ENTITY, "{unknown:?}");
        assert_eq!(cycle.0, StatusCode::CONFLICT, "{cycle:?}");
        assert!(error_of(&cycle).contains("cycle"));
    }

    #[tokio::test]
    async fn priority_over_the_vip_cap_is_409_naming_the_cap() {
        let state = test_state().await;
        let root = std::env::temp_dir()
            .join(format!("patch-vip-{}", std::process::id()))
            .to_string_lossy()
            .replace('\\', "/");
        std::fs::create_dir_all(format!("{root}/.nucleos/workflow")).unwrap();
        std::fs::write(
            format!("{root}/.nucleos/workflow/speed.yaml"),
            "tree:\n  max_live_vip: 1\n",
        )
        .unwrap();
        seed(
            &state.pool,
            "vip-a",
            &root,
            &[("priority", json!(true))],
            vec![building_leaf("one")],
        )
        .await;
        seed(&state.pool, JOB, &root, &[], vec![building_leaf("two")]).await;

        let response = patch(&app(&state), JOB, json!({"priority": true})).await;

        assert_eq!(response.0, StatusCode::CONFLICT, "{:?}", response.1);
        let message = error_of(&response);
        assert!(message.starts_with("max_live_vip"), "{message}");
        assert!(message.contains("is 1"), "{message}");
        let extra = loaded(&state.pool, JOB).await.manifest.extra;
        assert!(!extra.contains_key("priority"));
    }

    #[tokio::test]
    async fn a_field_the_route_does_not_edit_is_422_naming_it() {
        let state = test_state().await;
        seed_started(&state.pool, JOB).await;
        let app = app(&state);

        for field in [
            "goal",
            "feature_branch",
            "project_id",
            "contract",
            "id",
            "whatever",
        ] {
            let response = patch(&app, JOB, json!({"title": "Fine", field: "x"})).await;

            assert_eq!(response.0, StatusCode::UNPROCESSABLE_ENTITY, "{field}");
            assert!(error_of(&response).contains(field), "{field}: {response:?}");
        }
        // The valid field beside a bad one was not applied.
        let title: Option<String> = sqlx::query_scalar("SELECT title FROM tree_jobs WHERE id = ?")
            .bind(JOB)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(title, None);
    }

    #[tokio::test]
    async fn an_empty_body_a_bad_land_and_a_long_title_are_422() {
        let state = test_state().await;
        seed_started(&state.pool, JOB).await;
        let app = app(&state);

        let empty = patch(&app, JOB, json!({})).await;
        let land = patch(&app, JOB, json!({"land": "yolo"})).await;
        let title = patch(&app, JOB, json!({"title": "x".repeat(121)})).await;

        for response in [empty, land, title] {
            assert_eq!(response.0, StatusCode::UNPROCESSABLE_ENTITY, "{response:?}");
        }
    }

    #[tokio::test]
    async fn land_is_409_once_the_tree_is_landing() {
        let state = test_state().await;
        seed(
            &state.pool,
            JOB,
            &project_root(),
            &[("land_id", json!("land-1"))],
            vec![],
        )
        .await;

        let response = patch(&app(&state), JOB, json!({"land": "integration"})).await;

        assert_eq!(response.0, StatusCode::CONFLICT, "{:?}", response.1);
    }

    #[tokio::test]
    async fn a_finished_tree_is_409_and_an_unknown_one_404() {
        let state = test_state().await;
        seed_started(&state.pool, JOB).await;
        let mut job = loaded(&state.pool, JOB).await;
        job.state = "finished".to_owned();
        job.manifest.state = "finished".to_owned();
        store::update(&state.pool, &job).await.unwrap();
        let app = app(&state);

        let finished = patch(&app, JOB, json!({"title": "Late"})).await;
        let unknown = patch(&app, "ghost", json!({"title": "Late"})).await;

        assert_eq!(finished.0, StatusCode::CONFLICT, "{finished:?}");
        assert_eq!(unknown.0, StatusCode::NOT_FOUND, "{unknown:?}");
    }
}
