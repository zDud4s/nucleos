//! The routes behind the `decision_answer` and `decision_list` MCP tools: a conductor session reads
//! and answers tree decisions without the shell.
//!
//! Answering is an owner-level act. Both routes sit on no `Scope::Run` allowlist (`auth::grants`),
//! so the key of a tree-node run is refused here before a handler runs; the MCP handler refuses a
//! worktree on a `tree/` branch as a second fence. An answer goes through `answer_and_relaunch`,
//! the path the shell uses, so a parked branch resumes or relaunches exactly as from the shell.
use std::collections::HashMap;

use axum::Json;
use axum::Router;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};

use super::decisions::{
    self, Decision, DecisionError, ORIGIN_CONDUCTOR, STATUS_ANSWERED, STATUS_OPEN,
};
use super::store::{self, TreeJob};
use crate::state::AppState;

type Refusal = (StatusCode, Json<Value>);

const STATUS_ALL: &str = "all";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/tree-decisions", get(get_tree_decisions))
        .route(
            "/tree-decisions/{id}/answer",
            post(post_tree_decision_answer),
        )
}

fn refuse(status: StatusCode, message: impl Into<String>) -> Refusal {
    (status, Json(json!({ "error": message.into() })))
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    tree_id: Option<String>,
    status: Option<String>,
    /// Page size: the newest `limit` matches (default 100, at most 500).
    limit: Option<i64>,
    /// The id of the oldest decision already seen; the page holds the ones before it.
    before: Option<String>,
    /// Triage classes to keep, comma separated (`technical,owner`). A decision with no class passes.
    class: Option<String>,
}

const DEFAULT_LIMIT: i64 = 100;
const MAX_LIMIT: i64 = 500;

#[derive(Debug, Deserialize)]
struct AnswerBody {
    #[serde(default)]
    answer: String,
    /// Drop the parked branch instead of resuming it (the answer is then optional).
    #[serde(default)]
    drop: bool,
    /// Paths to add to the fenced branch's `paths`, when the decision is a path-fence refusal.
    /// Without it only an answer starting with `widen` widens anything.
    #[serde(default)]
    widen_paths: Option<Vec<String>>,
}

/// What the answer to a fence refusal that widened nothing tells the caller.
const FENCE_UNCHANGED_NOTE: &str = "The branch's path fence is unchanged: the answer neither started with \"widen\" nor carried a widen list, so the next refusal will reopen this decision. To widen it, answer again with `widen` (a list of paths) or text starting with \"widen\".";

/// The branch a decision belongs to: the one parked on it, else the one its node runs behind.
fn branch_of(job: &TreeJob, decision: &Decision) -> Option<String> {
    let parked = job.manifest.branches.values().find(|branch| {
        branch
            .park
            .as_ref()
            .and_then(|record| record.get("decision_id"))
            .and_then(Value::as_str)
            == Some(decision.id.as_str())
    });
    let by_node = || {
        let node = decision.node_id.as_deref()?;
        job.manifest
            .branches
            .values()
            .find(|branch| branch.node_id.as_deref() == Some(node))
    };
    parked.or_else(by_node).map(|branch| branch.name.clone())
}

async fn get_tree_decisions(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, Refusal> {
    let status = query.status.as_deref().unwrap_or(STATUS_OPEN);
    if ![STATUS_OPEN, STATUS_ANSWERED, STATUS_ALL].contains(&status) {
        return Err(refuse(
            StatusCode::BAD_REQUEST,
            format!("status must be open, answered or all, not {status:?}"),
        ));
    }
    let pool = &state.pool;
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let classes: Vec<String> = query
        .class
        .iter()
        .flat_map(|c| c.split(','))
        .map(|c| c.trim().to_ascii_lowercase())
        .filter(|c| !c.is_empty())
        .collect();
    let (rows, truncated) = decisions::page_by_class(
        pool,
        (status != STATUS_ALL).then_some(status),
        query.tree_id.as_deref(),
        query.before.as_deref(),
        limit,
        &classes,
    )
    .await
    .map_err(|e| refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:?}")))?;

    // Each tree's manifest is read at most once, and only for a row that is in the page.
    let mut jobs: HashMap<String, Option<TreeJob>> = HashMap::new();
    let mut out = Vec::new();
    let oldest = rows.first().map(|d| d.id.clone());
    for decision in rows {
        let branch = match decision.tree_id.as_deref() {
            Some(tree_id) => {
                if !jobs.contains_key(tree_id) {
                    let job = store::load(pool, tree_id)
                        .await
                        .map_err(|e| refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:?}")))?;
                    jobs.insert(tree_id.to_owned(), job);
                }
                jobs[tree_id]
                    .as_ref()
                    .and_then(|job| branch_of(job, &decision))
            }
            None => None,
        };
        out.push(json!({
            "id": decision.id,
            "tree": decision.tree_id,
            "node": decision.node_id,
            "branch": branch,
            "question": decision.question,
            "status": decision.status,
            "answer": decision.answer,
            "origin": decision.origin,
            "triage_class": decision.triage_class,
            "proposed_answer": decision.proposed_answer,
        }));
    }
    let mut body = json!({ "decisions": out });
    if truncated {
        body["truncated"] = json!({
            "limit": limit,
            "note": "Older decisions were left out.",
            "how_to_get_more": format!(
                "Call again with before={:?} (the first id above), or narrow with tree_id/status.",
                oldest.unwrap_or_default()
            ),
        });
    }
    Ok(Json(body))
}

async fn post_tree_decision_answer(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Result<Json<AnswerBody>, JsonRejection>,
) -> Result<Json<Value>, Refusal> {
    let Json(body) = body.map_err(|e| refuse(StatusCode::BAD_REQUEST, e.body_text()))?;
    let answer = body.answer.trim();
    if answer.is_empty() && !body.drop {
        return Err(refuse(StatusCode::BAD_REQUEST, "the answer is empty"));
    }
    let result = if body.drop {
        let text = if answer.is_empty() {
            "drop the branch"
        } else {
            answer
        };
        decisions::answer_dropping(&state.pool, &id, text, ORIGIN_CONDUCTOR)
            .await
            .map(|decision| crate::tree_job::open::Answered {
                decision,
                relaunched: None,
                widened: None,
                resumed_branches: Vec::new(),
                queued_branches: Vec::new(),
            })
    } else {
        crate::tree_job::open::answer_and_relaunch_widening(
            &state,
            &id,
            answer,
            ORIGIN_CONDUCTOR,
            body.widen_paths.as_deref(),
        )
        .await
    };
    match result {
        Ok(answered) => {
            let mut out = json!({
                "id": answered.decision.id,
                "question": answered.decision.question,
                "origin": answered.decision.origin,
                "relaunched": answered.relaunched,
                "resumed_branches": answered.resumed_branches,
            });
            // Absent when nothing was deferred, so a client that predates the field sees no change.
            if !answered.queued_branches.is_empty() {
                out["queued_branches"] = json!(answered.queued_branches);
            }
            if let Some(widened) = &answered.widened {
                out["widened"] = json!(widened);
                if widened.is_empty() {
                    out["note"] = json!(FENCE_UNCHANGED_NOTE);
                }
            }
            Ok(Json(out))
        }
        Err(DecisionError::NotFound(_)) => Err(refuse(
            StatusCode::NOT_FOUND,
            format!("decision {id} not found"),
        )),
        Err(DecisionError::AlreadyDecided(_)) => Err(refuse(
            StatusCode::CONFLICT,
            format!("decision {id} is already answered"),
        )),
        Err(DecisionError::Invalid(message)) => Err(refuse(StatusCode::BAD_REQUEST, message)),
        Err(e) => Err(refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::super::model::{Branch, Manifest};
    use super::*;

    const TREE: &str = "job-1";
    const NODE: &str = "node-api";
    const BRANCH: &str = "api";
    const QUESTION: &str = "pick A or B";
    const NOW: &str = "2026-11-13T00:00:00Z";

    async fn test_state() -> AppState {
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(60)),
            Duration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        state
    }

    /// The job `TREE` with one branch `api` behind the node `NODE`, in `state`.
    async fn seed_branch(state: &AppState, branch_state: &str) {
        let pool = &state.pool;
        let mut branch = Branch::new(BRANCH, &["core/src/api/**".to_owned()], "core", None);
        branch.state = branch_state.to_owned();
        branch.node_id = Some(NODE.to_owned());
        let mut manifest = Manifest::new(TREE, "feat/tree", "Ship it", "nowhere", &[]);
        manifest.branches.insert(branch.name.clone(), branch);
        let job = TreeJob {
            id: TREE.to_owned(),
            root_node_id: format!("{TREE}-root"),
            project_id: None,
            feature_branch: Some("feat/tree".to_owned()),
            goal: "Ship it".to_owned(),
            state: "open".to_owned(),
            manifest,
            contract: None,
            created_at: NOW.to_owned(),
            updated_at: NOW.to_owned(),
        };
        store::save(pool, &job).await.unwrap();
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id,
                                     tree_job_id, created_at, updated_at)
             VALUES (?, ?, 1, 'orchestrator', 'title', 'goal', 'running', NULL, ?, ?, ?)",
        )
        .bind(NODE)
        .bind(format!("{TREE}-root"))
        .bind(TREE)
        .bind(NOW)
        .bind(NOW)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn answer(state: &AppState, id: &str, text: &str) -> Result<Json<Value>, Refusal> {
        post_tree_decision_answer(
            State(state.clone()),
            Path(id.to_owned()),
            Ok(Json(AnswerBody {
                answer: text.to_owned(),
                drop: false,
                widen_paths: None,
            })),
        )
        .await
    }

    async fn answer_with_widen(
        state: &AppState,
        id: &str,
        text: &str,
        widen: &[&str],
    ) -> Result<Json<Value>, Refusal> {
        post_tree_decision_answer(
            State(state.clone()),
            Path(id.to_owned()),
            Ok(Json(AnswerBody {
                answer: text.to_owned(),
                drop: false,
                widen_paths: Some(widen.iter().map(|path| (*path).to_owned()).collect()),
            })),
        )
        .await
    }

    const FENCE_REFUSAL: &str = "Branch api cannot merge into feat/tree: it changed files outside its declared paths [core/src/api/**]: core/src/hooks/pretool.rs. Move that change to the branch that owns those paths, or have the parent widen this branch's paths.";

    /// A green branch the path fence refused, parked on a decision.
    async fn seed_fence_park(state: &AppState) -> Decision {
        seed_branch(state, "green").await;
        let mut job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        job.manifest
            .branches
            .get_mut(BRANCH)
            .unwrap()
            .extra
            .insert("fence_refusal".to_owned(), json!(FENCE_REFUSAL));
        store::update(&state.pool, &job).await.unwrap();
        decisions::park(&state.pool, TREE, NODE, FENCE_REFUSAL)
            .await
            .unwrap()
    }

    async fn branch_paths(state: &AppState) -> Vec<String> {
        let job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        job.manifest.branches[BRANCH].paths.clone()
    }

    #[tokio::test]
    async fn a_widen_list_on_the_http_body_widens_the_fenced_branch() {
        let state = test_state().await;
        let parked = seed_fence_park(&state).await;

        let Json(done) = answer_with_widen(
            &state,
            &parked.id,
            "yes, same change",
            &["core/src/hooks/pretool.rs"],
        )
        .await
        .unwrap();

        assert_eq!(done["widened"], json!(["core/src/hooks/pretool.rs"]));
        assert!(done.get("note").is_none(), "{done}");
        let paths = branch_paths(&state).await;
        assert!(
            paths.contains(&"core/src/hooks/pretool.rs".to_owned()),
            "{paths:?}"
        );
    }

    #[tokio::test]
    async fn an_answer_to_a_fence_refusal_that_does_not_widen_says_the_fence_is_unchanged() {
        let state = test_state().await;
        let parked = seed_fence_park(&state).await;

        let Json(done) = answer(&state, &parked.id, "split it up instead")
            .await
            .unwrap();

        assert_eq!(done["widened"], json!([]));
        let note = done["note"].as_str().expect("a note");
        assert!(note.contains("unchanged"), "{note}");
        assert!(note.contains("widen"), "{note}");
        assert_eq!(
            branch_paths(&state).await,
            vec!["core/src/api/**".to_owned()]
        );
    }

    #[tokio::test]
    async fn an_answer_that_is_not_to_a_fence_refusal_carries_no_widen_fields() {
        let state = test_state().await;
        seed_branch(&state, "building").await;
        let parked = decisions::park(&state.pool, TREE, NODE, QUESTION)
            .await
            .unwrap();

        let Json(done) = answer(&state, &parked.id, "Pick A").await.unwrap();

        assert!(done.get("widened").is_none(), "{done}");
        assert!(done.get("note").is_none(), "{done}");
    }

    async fn list_page(
        state: &AppState,
        status: Option<&str>,
        limit: Option<i64>,
        before: Option<&str>,
    ) -> Value {
        let Json(value) = get_tree_decisions(
            State(state.clone()),
            Query(ListQuery {
                tree_id: None,
                status: status.map(str::to_owned),
                limit,
                before: before.map(str::to_owned),
                class: None,
            }),
        )
        .await
        .unwrap();
        value
    }

    async fn list(state: &AppState, tree_id: Option<&str>, status: Option<&str>) -> Vec<Value> {
        let Json(value) = get_tree_decisions(
            State(state.clone()),
            Query(ListQuery {
                tree_id: tree_id.map(str::to_owned),
                status: status.map(str::to_owned),
                limit: None,
                before: None,
                class: None,
            }),
        )
        .await
        .unwrap();
        value["decisions"].as_array().unwrap().clone()
    }

    #[tokio::test]
    async fn the_list_is_bounded_pages_newest_first_and_says_it_is_truncated() {
        let state = test_state().await;
        for n in 1..=5 {
            decisions::ask_ownerless(&state.pool, &format!("d-{n}"), "q")
                .await
                .unwrap();
            sqlx::query("UPDATE decisions SET at = ? WHERE id = ?")
                .bind(format!("2026-11-0{n}T00:00:00Z"))
                .bind(format!("d-{n}"))
                .execute(&state.pool)
                .await
                .unwrap();
        }
        // An obsolete row must not reach an `open` list.
        decisions::ask_ownerless(&state.pool, "d-old", "q")
            .await
            .unwrap();
        assert!(
            decisions::mark_obsolete(&state.pool, "d-old", "gone")
                .await
                .unwrap()
        );

        let page = list_page(&state, None, Some(2), None).await;
        let ids: Vec<&str> = page["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["d-4", "d-5"]);
        assert_eq!(page["truncated"]["limit"], 2);

        let older = list_page(&state, None, Some(2), Some("d-4")).await;
        assert_eq!(older["decisions"][0]["id"], "d-2");
        assert_eq!(older["decisions"][1]["id"], "d-3");
        assert!(older.get("truncated").is_some());

        let last = list_page(&state, None, Some(2), Some("d-2")).await;
        assert_eq!(last["decisions"].as_array().unwrap().len(), 1);
        assert!(last.get("truncated").is_none(), "{last}");
    }

    #[tokio::test]
    async fn prune_obsolete_deletes_only_old_obsolete_rows() {
        let state = test_state().await;
        for id in ["d-old", "d-new", "d-open"] {
            decisions::ask_ownerless(&state.pool, id, "q")
                .await
                .unwrap();
        }
        assert!(
            decisions::mark_obsolete(&state.pool, "d-old", "x")
                .await
                .unwrap()
        );
        assert!(
            decisions::mark_obsolete(&state.pool, "d-new", "x")
                .await
                .unwrap()
        );
        sqlx::query(
            "UPDATE decisions SET at = '2020-01-01T00:00:00Z' WHERE id IN ('d-old', 'd-open')",
        )
        .execute(&state.pool)
        .await
        .unwrap();

        let deleted = decisions::prune_obsolete(&state.pool, chrono::Utc::now())
            .await
            .unwrap();

        assert_eq!(deleted, 1);
        let left: Vec<String> = decisions::list(&state.pool)
            .await
            .unwrap()
            .into_iter()
            .map(|d| d.id)
            .collect();
        assert!(left.contains(&"d-new".to_owned()) && left.contains(&"d-open".to_owned()));
        assert!(!left.contains(&"d-old".to_owned()));
    }

    #[tokio::test]
    async fn an_answer_resumes_the_parked_branch_with_the_conductor_origin() {
        let state = test_state().await;
        seed_branch(&state, "building").await;
        let parked = decisions::park(&state.pool, TREE, NODE, QUESTION)
            .await
            .unwrap();
        let loaded = store::load(&state.pool, TREE).await.unwrap().unwrap();
        assert_eq!(loaded.manifest.branches[BRANCH].state, "parked");

        let Json(done) = answer(&state, &parked.id, "Pick A").await.unwrap();

        assert_eq!(done["origin"], ORIGIN_CONDUCTOR);
        let loaded = store::load(&state.pool, TREE).await.unwrap().unwrap();
        assert_eq!(loaded.manifest.branches[BRANCH].state, "building");
        let stored = decisions::for_tree(&state.pool, TREE).await.unwrap();
        assert_eq!(stored[0].status, STATUS_ANSWERED);
        assert_eq!(stored[0].answer.as_deref(), Some("Pick A"));
        assert_eq!(stored[0].origin.as_deref(), Some(ORIGIN_CONDUCTOR));
    }

    #[tokio::test]
    async fn a_second_answer_is_refused_and_the_first_stays() {
        let state = test_state().await;
        decisions::ask_ownerless(&state.pool, "d-1", QUESTION)
            .await
            .unwrap();
        let _ = answer(&state, "d-1", "first").await.unwrap();

        let (status, Json(body)) = answer(&state, "d-1", "second").await.unwrap_err();

        assert_eq!(status, StatusCode::CONFLICT);
        assert!(body["error"].as_str().unwrap().contains("already answered"));
        let stored = decisions::list(&state.pool).await.unwrap();
        assert_eq!(stored[0].answer.as_deref(), Some("first"));
    }

    #[tokio::test]
    async fn an_unknown_decision_is_not_found() {
        let state = test_state().await;

        let (status, Json(body)) = answer(&state, "nope", "x").await.unwrap_err();

        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body["error"].as_str().unwrap().contains("not found"));
    }

    #[tokio::test]
    async fn a_blank_answer_is_refused() {
        let state = test_state().await;
        decisions::ask_ownerless(&state.pool, "d-1", QUESTION)
            .await
            .unwrap();

        let (status, _) = answer(&state, "d-1", "   ").await.unwrap_err();

        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn the_list_is_open_only_by_default_and_filters_by_status_and_tree() {
        let state = test_state().await;
        seed_branch(&state, "building").await;
        let parked = decisions::park(&state.pool, TREE, NODE, QUESTION)
            .await
            .unwrap();
        decisions::ask_ownerless(&state.pool, "d-free", "free question")
            .await
            .unwrap();
        decisions::ask_ownerless(&state.pool, "d-done", "done question")
            .await
            .unwrap();
        let _ = answer(&state, "d-done", "ok").await.unwrap();

        let open = list(&state, None, None).await;
        let ids: Vec<&str> = open.iter().map(|d| d["id"].as_str().unwrap()).collect();
        assert_eq!(open.len(), 2, "{ids:?}");
        assert!(ids.contains(&parked.id.as_str()) && ids.contains(&"d-free"));
        let mine = open.iter().find(|d| d["id"] == parked.id.as_str()).unwrap();
        assert_eq!(mine["tree"], TREE);
        assert_eq!(mine["node"], NODE);
        assert_eq!(mine["branch"], BRANCH);
        assert_eq!(mine["question"], QUESTION);

        let answered = list(&state, None, Some("answered")).await;
        assert_eq!(answered.len(), 1);
        assert_eq!(answered[0]["id"], "d-done");
        assert_eq!(list(&state, None, Some("all")).await.len(), 3);

        let of_tree = list(&state, Some(TREE), None).await;
        assert_eq!(of_tree.len(), 1);
        assert_eq!(of_tree[0]["id"], parked.id.as_str());
    }

    #[tokio::test]
    async fn an_unknown_status_is_refused() {
        let state = test_state().await;

        let refused = get_tree_decisions(
            State(state),
            Query(ListQuery {
                tree_id: None,
                status: Some("bogus".to_owned()),
                limit: None,
                before: None,
                class: None,
            }),
        )
        .await
        .unwrap_err();

        assert_eq!(refused.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn an_answer_behind_a_full_cap_names_the_queued_branch() {
        let state = test_state().await;
        let pool = &state.pool;
        let root = tempfile::tempdir().unwrap();
        let workflow = root.path().join(".nucleos/workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(
            workflow.join("speed.yaml"),
            "tree:\n  floor_gb: 0\n  max_live_branches: 1\n",
        )
        .unwrap();
        seed_branch(&state, "building").await;
        let mut job = store::load(pool, TREE).await.unwrap().unwrap();
        job.manifest.project_root = root.path().to_string_lossy().replace('\\', "/");
        let mut busy = Branch::new("busy", &["b/**".to_owned()], "core", None);
        busy.state = "building".to_owned();
        job.manifest.branches.insert(busy.name.clone(), busy);
        store::update(pool, &job).await.unwrap();
        super::super::relaunch::save_launch(
            pool,
            &super::super::relaunch::StoredLaunch {
                node_id: NODE.to_owned(),
                key: BRANCH.to_owned(),
                prompt: "do the work".to_owned(),
                project_id: None,
                cwd: None,
                mode: "shadow".to_owned(),
            },
        )
        .await
        .unwrap();
        let parked = decisions::park(pool, TREE, NODE, QUESTION).await.unwrap();

        let Json(out) = answer(&state, &parked.id, "Pick A").await.unwrap();

        assert!(out["relaunched"].is_null(), "{out}");
        assert_eq!(out["queued_branches"], json!([BRANCH]), "{out}");
        assert_eq!(out["resumed_branches"], json!([]), "{out}");
    }
}
