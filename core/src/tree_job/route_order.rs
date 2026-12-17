//! A branch whose work is all under `shell/` and names a route an unmerged branch is going to add
//! starts on that branch, so its calls never reach the spec branch before the route does.

use std::collections::BTreeSet;

use axum::http::StatusCode;
use serde_json::{Map, Value, json};
use sqlx::SqlitePool;

use super::branch_start::{Refusal, store_refusal};
use super::http::{job_lock, refuse};
use super::model::Manifest;
use super::planned_routes::{self, Planned};
use super::route_names;
use super::store;

/// `manifest.extra` key: the base this module gave each start, so a repeated call finds it again.
const ORDERED_KEY: &str = "route_order";

/// The start being ordered, as the caller asked for it.
pub(super) struct Start<'a> {
    pub name: &'a str,
    pub layer: &'a str,
    pub goal: &'a str,
    pub prompt: &'a str,
    pub paths: &'a [String],
}

/// PURE: whether `from`, or a base under it, is `target`.
fn reaches(planned: &dyn Fn(&str) -> Option<String>, from: &str, target: &str) -> bool {
    let mut seen = BTreeSet::new();
    let mut at = Some(from.to_owned());
    while let Some(name) = at {
        if name == target {
            return true;
        }
        if !seen.insert(name.clone()) {
            break;
        }
        at = planned(&name);
    }
    false
}

/// PURE: the base of `name`, from its branch or else its pending record.
fn base_of(manifest: &Manifest, name: &str) -> Option<String> {
    match manifest.branches.get(name) {
        Some(branch) => branch.base.clone(),
        None => manifest.extra.get("pending_starts")?[name]["base"]
            .as_str()
            .map(str::to_owned),
    }
}

/// The base `start` takes: `base` as asked, or the unmerged producer of a route it calls. A base
/// that does not already hold that producer is refused. A start already accepted is not reordered.
pub(super) async fn base_for(
    pool: &SqlitePool,
    job_id: &str,
    start: &Start<'_>,
    base: Option<String>,
) -> Result<Option<String>, Refusal> {
    let shell_only =
        !start.paths.is_empty() && start.paths.iter().all(|path| path.starts_with("shell/"));
    if !shell_only || start.layer == "docs" {
        return Ok(base);
    }
    let Some(job) = store::load(pool, job_id).await.map_err(store_refusal)? else {
        return Ok(base);
    };
    let manifest = &job.manifest;
    let planned: std::collections::BTreeMap<String, Planned> = planned_routes::planned(manifest);
    let accepted = manifest.branches.contains_key(start.name) || planned.contains_key(start.name);
    if accepted {
        let ordered = manifest
            .extra
            .get(ORDERED_KEY)
            .and_then(|held| held[start.name].as_str());
        return Ok(base.or_else(|| {
            base_of(manifest, start.name).filter(|held| ordered == Some(held.as_str()))
        }));
    }
    let mut called = route_names::named(start.goal);
    called.extend(route_names::named(start.prompt));
    if called.is_empty() {
        return Ok(base);
    }
    let held = |name: &str| base_of(manifest, name);
    let producers: Vec<(String, String)> = planned_routes::producers(manifest)
        .await
        .into_iter()
        // A producer that already builds on this name would make a cycle.
        .filter(|(producer, _)| !reaches(&held, producer, start.name))
        .filter_map(|(producer, routes)| {
            let route = routes.intersection(&called).next()?.clone();
            Some((producer, route))
        })
        .collect();
    if let Some(base) = &base {
        if let Some((producer, route)) = producers
            .iter()
            .find(|(producer, _)| !reaches(&held, base, producer))
        {
            return Err(refuse(
                StatusCode::CONFLICT,
                format!(
                    "branch {} calls {route}, which branch {producer} adds and has not merged: its \
                     base {base} does not include {producer}; use base {producer}",
                    start.name
                ),
            ));
        }
        return Ok(Some(base.clone()));
    }
    // One base only: the producer that already holds the most of the others.
    let chosen = producers
        .iter()
        .map(|(producer, _)| producer)
        .min_by_key(|producer| {
            producers
                .iter()
                .filter(|(other, _)| !reaches(&held, producer, other))
                .count()
        })
        .cloned();
    if let Some(producer) = &chosen {
        put(pool, job_id, |manifest| {
            let slot = manifest
                .extra
                .entry(ORDERED_KEY.to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(map) = slot.as_object_mut() {
                map.insert(start.name.to_owned(), json!(producer));
            }
        })
        .await;
    }
    Ok(chosen)
}

/// Keeps on the branch the routes its goal and prompt name: once it is open, nothing else of its
/// start says what it is going to add.
pub(super) async fn record_named(
    pool: &SqlitePool,
    job_id: &str,
    name: &str,
    goal: &str,
    prompt: &str,
) {
    let mut named = route_names::named(goal);
    named.extend(route_names::named(prompt));
    if named.is_empty() {
        return;
    }
    put(pool, job_id, |manifest| {
        if let Some(branch) = manifest.branches.get_mut(name) {
            branch
                .extra
                .insert(planned_routes::NAMED_KEY.to_owned(), json!(named));
        }
    })
    .await;
}

/// Changes the manifest under the job's lock. A failure only leaves a start unordered.
async fn put(pool: &SqlitePool, job_id: &str, change: impl FnOnce(&mut Manifest)) {
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let result = match store::load(pool, job_id).await {
        Ok(Some(mut job)) => {
            change(&mut job.manifest);
            super::driver::persist(pool, &mut job).await
        }
        Ok(None) => Ok(()),
        Err(error) => Err(error.to_string()),
    };
    if let Err(error) = result {
        tracing::warn!(job = job_id, %error, "could not record the order of a start");
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::{Router, body::Body, http::Request};
    use tower::ServiceExt;

    use super::*;
    use crate::execution::git_exec::testkit::{initialize_repo, space_free_tempdir};
    use crate::state::AppState;

    const TREE: &str = "route-order-tree";

    async fn post(app: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
        let request = Request::builder()
            .method("POST")
            .uri(uri)
            .header("Authorization", "Bearer test-token")
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    /// A tree over a repository that serves `/waiting/handled` and not `/runs/{}/diff`, with the
    /// branch `api` started to add the latter.
    async fn tree_with_a_producer() -> (AppState, Router, String, tempfile::TempDir) {
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(5)),
            Duration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        let app = super::super::http::routes().with_state(state.clone());
        let container = space_free_tempdir("route-order-");
        let repo = container.path().join("repo");
        initialize_repo(&repo);
        std::fs::create_dir_all(repo.join(".nucleos/workflow")).unwrap();
        std::fs::write(
            repo.join(".nucleos/workflow/speed.yaml"),
            "tree:\n  floor_gb: 0\n",
        )
        .unwrap();
        std::fs::create_dir_all(repo.join("core/src")).unwrap();
        std::fs::write(
            repo.join("core/src/lib.rs"),
            ".route(\"/waiting/handled\", post(handled))\n",
        )
        .unwrap();
        let root = repo.to_string_lossy().replace('\\', "/");
        for args in [vec!["add", "-A"], vec!["commit", "-m", "routes"]] {
            super::super::open::git(&root, &args).await.unwrap();
        }
        let (_, created) = post(
            &app,
            "/trees",
            json!({
                "id": TREE,
                "goal": "Ship it",
                "title": "Ship it",
                "purpose": "Gets the feature shipped so people can use it.",
                "feature_branch": "feat/route-order",
                "project_root": root,
                "project_id": "project-0",
            }),
        )
        .await;
        let caller = created["root_node_id"].as_str().unwrap().to_owned();
        let (status, started) = start(
            &app,
            &caller,
            "api",
            "core/a/**",
            "Add GET /runs/{id}/diff; keep POST /waiting/handled.",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{started:?}");
        (state, app, caller, container)
    }

    async fn start(
        app: &Router,
        caller: &str,
        name: &str,
        path: &str,
        prompt: &str,
        base: Option<&str>,
    ) -> (StatusCode, Value) {
        let body = json!({
            "name": name,
            "goal": format!("Build {name}"),
            "owned_paths": [path],
            "prompt": prompt,
            "layer": "code",
            "node_id": caller,
            "base": base,
        });
        post(app, &format!("/trees/{TREE}/branch_start"), body).await
    }

    #[tokio::test]
    async fn a_consumer_of_an_unmerged_producer_waits_for_it() {
        let (state, app, caller, _repo) = tree_with_a_producer().await;
        let prompt = "Show `/runs/${id}/diff`.";

        let (status, waiting) = start(&app, &caller, "ui", "shell/src/a/**", prompt, None).await;

        assert_eq!(status, StatusCode::OK, "{waiting:?}");
        assert_eq!(waiting["waiting_for"], "api", "{waiting:?}");
        let job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        assert_eq!(job.manifest.extra["pending_starts"]["ui"]["base"], "api");

        // The same call again finds the same start.
        let (status, again) = start(&app, &caller, "ui", "shell/src/a/**", prompt, None).await;
        assert_eq!(status, StatusCode::OK, "{again:?}");
        assert_eq!(again["waiting_for"], "api", "{again:?}");
    }

    #[tokio::test]
    async fn a_consumer_on_another_base_is_refused_naming_the_producer() {
        let (_state, app, caller, _repo) = tree_with_a_producer().await;

        let (status, refused) = start(
            &app,
            &caller,
            "ui",
            "shell/src/a/**",
            "Show /runs/:id/diff.",
            Some("elsewhere"),
        )
        .await;

        assert_eq!(status, StatusCode::CONFLICT, "{refused:?}");
        assert!(refused.to_string().contains("use base api"), "{refused:?}");
    }

    #[tokio::test]
    async fn unrelated_branches_and_served_routes_order_nothing() {
        let (_state, app, caller, _repo) = tree_with_a_producer().await;
        for (name, path, prompt) in [
            ("served", "shell/src/b/**", "Call /waiting/handled."),
            ("other", "shell/src/c/**", "Call /jobs/{id}/log."),
            ("mixed", "core/m/**", "Call /runs/{id}/diff."),
        ] {
            let (status, started) = start(&app, &caller, name, path, prompt, None).await;
            assert_eq!(status, StatusCode::OK, "{name}: {started:?}");
            assert!(started["waiting_for"].is_null(), "{name}: {started:?}");
        }
    }
}
