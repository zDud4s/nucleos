//! `POST /trees/{id}/pending-rebase`: the owner re-points the base of a start that has not opened
//! yet. Without it a start waiting for a base can only lose that base by the base being dropped,
//! which drops the waiter too; a base that cannot land until its waiter does would hold both for
//! ever. The record and the manifest's `branch.base` change together, so the next sweep replays the
//! start with the new base.

use std::collections::BTreeSet;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use super::driver::persist;
use super::http::{Refusal, job_lock, refuse};
use super::model::{JOB_TERMINAL_STATE, Manifest};
use super::pending_start::base_still_unmerged;
use super::store;
use crate::state::AppState;

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/trees/{id}/pending-rebase", post(post_pending_rebase))
}

#[derive(Debug, Deserialize)]
struct RebaseBody {
    branch: Option<String>,
    /// Absent is refused; `null` is the tree's feature branch.
    #[serde(default, deserialize_with = "present")]
    base: Option<Option<String>>,
    reason: Option<String>,
}

fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(deserializer).map(Some)
}

fn required(name: &str, value: Option<String>) -> Result<String, Refusal> {
    value
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("`{name}` is required"),
            )
        })
}

async fn post_pending_rebase(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Result<Json<RebaseBody>, JsonRejection>,
) -> Result<Json<Value>, Refusal> {
    let Json(body) = body.map_err(|error| refuse(error.status(), error.body_text()))?;
    let branch = required("branch", body.branch)?;
    let reason = required("reason", body.reason)?;
    let Some(base) = body.base else {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "`base` is required: a branch name, or null for the feature branch".to_owned(),
        ));
    };
    crate::door::uncancellable(async move { rebase(&state, &id, &branch, base, &reason).await })
        .await
        .map_err(|status| refuse(status, "the rebase did not finish".to_owned()))?
        .map(Json)
}

/// PURE: whether the base chain from `from` reaches `target`, over the manifest's `branch.base` and
/// the pending records' `base` and `waits_for_base`.
fn base_chain_reaches(manifest: &Manifest, from: &str, target: &str) -> bool {
    let pending = manifest.extra.get("pending_starts");
    let mut seen = BTreeSet::new();
    let mut stack = vec![from.to_owned()];
    while let Some(name) = stack.pop() {
        if name == target {
            return true;
        }
        if !seen.insert(name.clone()) {
            continue;
        }
        if let Some(base) = manifest
            .branches
            .get(&name)
            .and_then(|branch| branch.base.clone())
        {
            stack.push(base);
        }
        if let Some(record) = pending.and_then(|pending| pending.get(&name)) {
            for key in ["base", "waits_for_base"] {
                if let Some(base) = record[key].as_str() {
                    stack.push(base.to_owned());
                }
            }
        }
    }
    false
}

/// PURE: why `branch` cannot be re-pointed to `base`, as the status and the message.
fn refusal_of(
    manifest: &Manifest,
    branch: &str,
    base: Option<&str>,
) -> Option<(StatusCode, String)> {
    let conflict = |message: String| Some((StatusCode::CONFLICT, message));
    let pending = |name: &str| {
        manifest
            .extra
            .get("pending_starts")
            .and_then(|held| held.get(name))
    };
    let held = manifest.branches.get(branch);
    if let Some(held) = held {
        if held.state == "dropped" {
            return conflict(format!("branch {branch} is dropped"));
        }
        if held.state != "queued" || held.node_id.is_some() || held.worktree.is_some() {
            return conflict(format!(
                "branch {branch} has already opened (state {}): its base cannot change",
                held.state
            ));
        }
    }
    if pending(branch).is_none() {
        return if held.is_some() {
            conflict(format!("branch {branch} has no pending start"))
        } else {
            Some((
                StatusCode::NOT_FOUND,
                format!("no pending start of branch {branch}"),
            ))
        };
    }
    let base = base?;
    if base == branch {
        return conflict(format!("branch {branch} cannot be its own base"));
    }
    match manifest.branches.get(base) {
        Some(found) if found.state == "dropped" => {
            return conflict(format!("base {base} is dropped"));
        }
        Some(_) => {}
        None if pending(base).is_none() => {
            return conflict(format!("base {base} is not a branch of this tree"));
        }
        // A branch already in the manifest opens by the manifest alone, which would not hold it
        // for a base that has no branch yet.
        None if held.is_some() => {
            return conflict(format!(
                "base {base} has no branch yet and {branch} already has one; wait for {base} to be \
                 added"
            ));
        }
        None => {}
    }
    if base_chain_reaches(manifest, base, branch) {
        return conflict(format!(
            "base {base} already builds on {branch}: that is a dependency cycle"
        ));
    }
    None
}

async fn rebase(
    state: &AppState,
    id: &str,
    branch: &str,
    base: Option<String>,
    reason: &str,
) -> Result<Value, Refusal> {
    let internal = |error: String| refuse(StatusCode::INTERNAL_SERVER_ERROR, error);
    let lock = job_lock(id);
    let _guard = lock.lock().await;
    let Some(mut job) = store::load(&state.pool, id)
        .await
        .map_err(|error| internal(error.to_string()))?
    else {
        return Err(refuse(StatusCode::NOT_FOUND, format!("no tree job {id}")));
    };
    if job.state == JOB_TERMINAL_STATE {
        return Err(refuse(
            StatusCode::CONFLICT,
            format!("tree job {id} is already finished"),
        ));
    }
    let base = base.as_deref();
    if let Some((status, message)) = refusal_of(&job.manifest, branch, base) {
        return Err(refuse(status, message));
    }

    let waits_for = base.filter(|base| base_still_unmerged(&job.manifest, base));
    let Some(record) = job
        .manifest
        .extra
        .get_mut("pending_starts")
        .and_then(Value::as_object_mut)
        .and_then(|pending| pending.get_mut(branch))
        .and_then(Value::as_object_mut)
    else {
        return Err(internal(format!(
            "the pending start of {branch} is not an object"
        )));
    };
    let previous = record
        .get("base")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let previous_wait = record.get("waits_for_base").and_then(Value::as_str);
    let in_step = job
        .manifest
        .branches
        .get(branch)
        .is_none_or(|held| held.base.as_deref() == base);
    if previous.as_deref() == base && previous_wait == waits_for && in_step {
        return Ok(json!({
            "id": id, "branch": branch, "base": base, "waits_for_base": waits_for,
            "replayed": true,
        }));
    }
    record.insert("base".to_owned(), json!(base));
    record.insert("waits_for_base".to_owned(), json!(waits_for));
    // What the old base made of the record: the next sweep tries it fresh.
    for key in [
        "reason",
        "yielding_since",
        "attempts",
        "next_attempt_at",
        "last_error",
    ] {
        record.remove(key);
    }
    let paths: Vec<String> = record
        .get("paths")
        .and_then(Value::as_array)
        .map(|paths| {
            paths
                .iter()
                .filter_map(|path| path.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let parent = record
        .get("parent")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(held) = job.manifest.branches.get_mut(branch) {
        held.base = base.map(str::to_owned);
    }
    super::start_log::push_rebase(
        &mut job.manifest.extra,
        branch,
        previous.as_deref(),
        base,
        reason,
    );
    persist(&state.pool, &mut job).await.map_err(internal)?;

    let mut answer = json!({
        "id": id, "branch": branch, "base": base, "waits_for_base": waits_for,
        "previous_base": previous,
    });
    // A start with no branch yet is checked for owned-path overlap when it is added, and the old
    // base may have been what exempted it: say so now rather than let the sweep fail in silence.
    if !job.manifest.branches.contains_key(branch) {
        let overlap = super::slots::overlap_outside_base_chain(
            &job.manifest,
            &paths,
            base,
            parent.as_deref(),
        )
        .map(|other| format!("its paths overlap branch {other}"))
        .or_else(|| super::slots::pending_overlap(&job.manifest, branch, &paths, base));
        if let Some(overlap) = overlap {
            answer["warning"] = json!(format!(
                "with this base the start will be refused while the overlap lasts: {overlap}"
            ));
        }
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::execution::git_exec::testkit::{initialize_repo, space_free_tempdir};
    use crate::tree_job::model::Branch;
    use crate::tree_job::pending_start::retry_pending_starts;

    const TREE: &str = "pending-rebase-tree";

    async fn send(router: Router<AppState>, state: &AppState, uri: &str, body: Value) -> Value {
        let request = Request::builder()
            .method("POST")
            .uri(uri)
            .header("Authorization", "Bearer test-token")
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = router
            .with_state(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        json!({ "status": status, "body": body })
    }

    /// A tree job over a temp repository with a zero disk floor, its root node, and these branches
    /// and pending records.
    async fn tree(
        branches: &[(&str, &str, Option<&str>)],
        pending: &[(&str, &str, Option<&str>)],
    ) -> (AppState, tempfile::TempDir) {
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(5)),
            Duration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        let container = space_free_tempdir("pending-rebase-");
        let path = container.path().join("repo");
        initialize_repo(&path);
        let dir = path.join(".nucleos/workflow");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("speed.yaml"), "tree:\n  floor_gb: 0\n").unwrap();
        // The records are docs starts, which the sweep refuses in a root without the classifier hook.
        crate::governance::autopilot::wire_classifier_hook(&path).unwrap();
        let created = send(
            super::super::http::routes(),
            &state,
            "/trees",
            json!({
                "id": TREE,
                "goal": "Ship it",
                "title": "Ship it",
                "purpose": "Gets the feature shipped so people can use it.",
                "feature_branch": "feat/pending-rebase",
                "project_root": path.to_string_lossy().replace('\\', "/"),
                "project_id": "project-0",
            }),
        )
        .await;
        let root = created["body"]["root_node_id"].as_str().unwrap().to_owned();

        let mut job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        for (name, branch_state, base) in branches {
            let mut branch = Branch::new(name, &[format!("{name}/**")], "docs", *base);
            branch.state = (*branch_state).to_owned();
            job.manifest.branches.insert((*name).to_owned(), branch);
        }
        let records: serde_json::Map<String, Value> = pending
            .iter()
            .map(|(name, paths, base)| {
                let record = json!({
                    "generation": 1,
                    "caller": root,
                    "goal": format!("Build {name}"),
                    "prompt": "Do not run.",
                    "paths": [paths],
                    "layer": "docs",
                    "base": base,
                    "waits_for_base": base,
                    "kind": "leaf",
                });
                ((*name).to_owned(), record)
            })
            .collect();
        job.manifest
            .extra
            .insert("pending_starts".to_owned(), Value::Object(records));
        store::update(&state.pool, &job).await.unwrap();
        (state, container)
    }

    async fn call(state: &AppState, body: Value) -> Value {
        let uri = format!("/trees/{TREE}/pending-rebase");
        send(routes(), state, &uri, body).await
    }

    async fn loaded(state: &AppState) -> store::TreeJob {
        store::load(&state.pool, TREE).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn a_waiting_start_is_re_pointed_to_another_branch() {
        let (state, _repo) = tree(
            &[
                ("api", "queued", None),
                ("core", "queued", None),
                ("ui", "queued", Some("api")),
            ],
            &[("ui", "ui/**", Some("api"))],
        )
        .await;

        let answer = call(
            &state,
            json!({ "branch": "ui", "base": "core", "reason": "api needs ui first" }),
        )
        .await;

        assert_eq!(answer["status"], 200, "{answer}");
        assert_eq!(answer["body"]["previous_base"], "api");
        assert_eq!(answer["body"]["waits_for_base"], "core");
        let job = loaded(&state).await;
        let record = &job.manifest.extra["pending_starts"]["ui"];
        assert_eq!(record["base"], "core");
        assert_eq!(record["waits_for_base"], "core");
        assert_eq!(job.manifest.branches["ui"].base.as_deref(), Some("core"));
        let log = &job.manifest.extra[super::super::start_log::REBASES_KEY];
        assert_eq!(log[0]["from"], "api");
        assert_eq!(log[0]["to"], "core");
        assert_eq!(log[0]["reason"], "api needs ui first");

        let again = call(
            &state,
            json!({ "branch": "ui", "base": "core", "reason": "twice" }),
        )
        .await;
        assert_eq!(again["body"]["replayed"], true, "{again}");
        let log = &loaded(&state).await.manifest.extra[super::super::start_log::REBASES_KEY];
        assert_eq!(log.as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_start_re_pointed_to_null_is_admitted_by_the_next_sweep() {
        let (state, _repo) = tree(
            &[("api", "queued", None)],
            // The sweep replays this record for real, so its path is one a docs branch may write.
            &[("ui", "<state_dir>/notes/ui/**", Some("api"))],
        )
        .await;

        retry_pending_starts(&state, TREE).await.unwrap();
        assert!(!loaded(&state).await.manifest.branches.contains_key("ui"));

        let answer = call(
            &state,
            json!({ "branch": "ui", "base": null, "reason": "api waits for ui" }),
        )
        .await;
        assert_eq!(answer["status"], 200, "{answer}");
        assert_eq!(answer["body"]["base"], Value::Null);
        assert_eq!(answer["body"]["warning"], Value::Null);

        retry_pending_starts(&state, TREE).await.unwrap();

        let job = loaded(&state).await;
        assert!(!job.manifest.extra.contains_key("pending_starts"));
        let ui = &job.manifest.branches["ui"];
        assert_eq!(ui.base, None);
        assert!(ui.node_id.is_some(), "the start has its node: {ui:?}");
    }

    #[tokio::test]
    async fn every_rebase_that_cannot_hold_is_refused_and_changes_nothing() {
        let (state, _repo) = tree(
            &[
                ("api", "queued", None),
                ("busy", "building", None),
                ("gone", "dropped", None),
                ("bare", "queued", None),
                ("held", "queued", Some("api")),
                ("after-ui", "queued", Some("ui")),
            ],
            &[
                ("ui", "ui/**", Some("api")),
                ("held", "held/**", Some("api")),
                ("later", "later/**", Some("after-ui")),
                ("busy", "busy/**", None),
            ],
        )
        .await;
        let before = loaded(&state).await.manifest.extra;

        for (branch, base, status, words) in [
            ("busy", Some("api"), 409, "already opened"),
            ("ui", Some("ui"), 409, "its own base"),
            ("ui", Some("nowhere"), 409, "not a branch"),
            ("ui", Some("gone"), 409, "is dropped"),
            ("ui", Some("after-ui"), 409, "cycle"),
            ("ui", Some("later"), 409, "cycle"),
            ("held", Some("later"), 409, "has no branch yet"),
            ("gone", None, 409, "is dropped"),
            ("bare", None, 409, "no pending start"),
            ("nowhere", None, 404, "no pending start"),
        ] {
            let answer = call(
                &state,
                json!({ "branch": branch, "base": base, "reason": "try" }),
            )
            .await;
            assert_eq!(answer["status"], status, "{branch} {base:?}: {answer}");
            assert!(
                answer["body"].to_string().contains(words),
                "{branch} {base:?}: {answer}"
            );
        }
        for body in [
            json!({ "branch": "ui", "reason": "no base" }),
            json!({ "branch": "ui", "base": null }),
            json!({ "base": null, "reason": "no branch" }),
        ] {
            let answer = call(&state, body).await;
            assert_eq!(answer["status"], 422, "{answer}");
        }
        assert_eq!(loaded(&state).await.manifest.extra, before);

        let mut job = loaded(&state).await;
        job.state = JOB_TERMINAL_STATE.to_owned();
        store::update(&state.pool, &job).await.unwrap();
        let answer = call(
            &state,
            json!({ "branch": "ui", "base": null, "reason": "too late" }),
        )
        .await;
        assert_eq!(answer["status"], 409, "{answer}");
    }
}
