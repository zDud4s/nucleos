//! Tests of the owner queue: the sort key, the listing, the mover and the routes.

use std::future::Future;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use tower::ServiceExt;

use super::*;
use crate::execution::git_exec::testkit::{initialize_repo, space_free_tempdir};
use crate::tree_job::model::Branch;
use crate::tree_job::pending_start::retry_pending_starts;

const TIMEOUT: Duration = Duration::from_secs(60);

/// Runs `test` under a timeout, so a hang fails instead of blocking the suite.
async fn bounded<T>(test: impl Future<Output = T>) -> T {
    tokio::time::timeout(TIMEOUT, test)
        .await
        .expect("the queue test did not finish in time")
}

fn job(id: &str, created_at: &str, vip: bool, rank: Option<i64>) -> TreeJob {
    let mut manifest = Manifest::new(id, "feat/x", "Goal", "C:/proj/repo", &[]);
    manifest.extra.insert(
        "pending_starts".to_owned(),
        json!({ "first": { "queued_at": created_at, "queue_seq": 1 } }),
    );
    if vip {
        manifest
            .extra
            .insert(super::super::slots::PRIORITY_KEY.to_owned(), json!(true));
    }
    if let Some(rank) = rank {
        manifest.extra.insert(RANK_KEY.to_owned(), json!(rank));
    }
    TreeJob {
        id: id.to_owned(),
        root_node_id: format!("root-{id}"),
        project_id: Some("project-0".to_owned()),
        feature_branch: Some("feat/x".to_owned()),
        goal: "Goal".to_owned(),
        state: "open".to_owned(),
        manifest,
        contract: None,
        created_at: created_at.to_owned(),
        updated_at: created_at.to_owned(),
    }
}

fn ids(entries: &[QueueEntry]) -> Vec<&str> {
    entries.iter().map(|e| e.id.as_str()).collect()
}

#[test]
fn a_rank_never_lets_a_non_vip_pass_a_vip_in_the_listing() {
    let jobs = vec![
        job(
            "normal-front",
            "2026-01-01T00:00:00+00:00",
            false,
            Some(-100),
        ),
        job("vip-old", "2026-01-02T00:00:00+00:00", true, None),
    ];

    let listed = order(&jobs, None);

    assert_eq!(ids(&listed), ["vip-old", "normal-front"]);
    assert_eq!(listed[0].lane, "vip");
    assert_eq!(listed[1].lane, "normal");
}

#[test]
fn a_ranked_newer_vip_is_listed_before_older_unranked_vips() {
    let jobs = vec![
        job("vip-a", "2026-01-01T00:00:00+00:00", true, None),
        job("vip-b", "2026-01-02T00:00:00+00:00", true, None),
        job("vip-c", "2026-01-03T00:00:00+00:00", true, Some(-1)),
    ];

    assert_eq!(ids(&order(&jobs, None)), ["vip-c", "vip-a", "vip-b"]);
}

#[test]
fn the_listing_carries_the_recorded_reason_or_waiting() {
    let mut held = job("held", "2026-01-01T00:00:00+00:00", false, None);
    held.manifest.extra.get_mut("pending_starts").unwrap()["first"]["reason"] =
        json!("capacity: no slot");
    let plain = job("plain", "2026-01-02T00:00:00+00:00", false, None);

    let listed = order(&[held, plain], None);

    assert_eq!(listed[0].reason, "capacity: no slot");
    assert_eq!(listed[1].reason, "waiting");
}

#[test]
fn a_root_start_that_waits_is_listed_with_its_refusal() {
    let refusal = "the branch is not admitted: no free slot: all 8 admission units are held";
    let mut capped = job("capped", "2026-01-01T00:00:00+00:00", false, None);
    capped.manifest.extra.remove("pending_starts");
    capped.manifest.extra.insert(
        "root_start".to_owned(),
        json!({ "wait": true, "error": refusal }),
    );
    let mut failed = job("failed", "2026-01-02T00:00:00+00:00", false, None);
    failed.manifest.extra.remove("pending_starts");
    failed.manifest.extra.insert(
        "root_start".to_owned(),
        json!({ "wait": false, "error": "git failed" }),
    );

    let listed = order(&[capped, failed], None);

    assert_eq!(ids(&listed), ["capped"]);
    assert_eq!(listed[0].reason, refusal);
}

#[test]
fn a_tree_that_waits_for_nothing_is_not_listed() {
    let mut idle = job("idle", "2026-01-01T00:00:00+00:00", false, None);
    idle.manifest.extra.remove("pending_starts");
    let mut running = job("running", "2026-01-02T00:00:00+00:00", false, None);
    running.manifest.extra.remove("pending_starts");
    let mut branch = Branch::new("b", &["b/**".to_owned()], "core", None);
    branch.state = "running".to_owned();
    running.manifest.branches.insert("b".to_owned(), branch);

    assert!(order(&[idle, running], None).is_empty());
}

#[test]
fn front_goes_below_the_lowest_rank_and_back_past_everything_in_the_lane() {
    let jobs = vec![
        job("a", "2026-01-01T00:00:00+00:00", false, Some(3)),
        job("b", "2026-01-02T00:00:00+00:00", false, None),
        job("c", "2026-01-03T00:00:00+00:00", false, None),
    ];

    assert_eq!(target_rank(&jobs, &jobs[2], Move::Front), 2);
    let back = target_rank(&jobs, &jobs[0], Move::Back);
    assert!(back > UNRANKED, "back must pass the unranked trees: {back}");
    let alone = vec![job("only", "2026-01-01T00:00:00+00:00", false, None)];
    assert_eq!(target_rank(&alone, &alone[0], Move::Front), -1);
    assert_eq!(target_rank(&alone, &alone[0], Move::Rank(7)), 7);
}

#[test]
fn a_move_target_parses_front_back_or_an_integer() {
    assert_eq!(Move::parse(&json!("front")), Ok(Move::Front));
    assert_eq!(Move::parse(&json!("back")), Ok(Move::Back));
    assert_eq!(Move::parse(&json!(-4)), Ok(Move::Rank(-4)));
    assert!(Move::parse(&json!("middle")).is_err());
    assert!(Move::parse(&json!(1.5)).is_err());
}

#[test]
fn a_rank_sorts_ahead_of_an_unranked_tree_and_never_ahead_of_a_vip() {
    let record = json!({"queued_at": "2026-01-01T10:00:00+00:00", "queue_seq": 1});
    let key = |vip: bool, rank: i64, at: &'static str| {
        super::super::pending_order::queue_key(vip, rank, at, "tree", "first", &record)
    };

    assert!(key(false, -1, "2026-02-01") < key(false, UNRANKED, "2026-01-01"));
    assert!(key(true, UNRANKED, "2026-02-01") < key(false, -100, "2026-01-01"));
}

// --- database ---

async fn saved(state: &AppState, jobs: &[TreeJob]) {
    for job in jobs {
        store::save(&state.pool, job).await.unwrap();
    }
}

async fn state() -> AppState {
    let (state, _runner) = crate::execution::runs::testkit::test_state_with_runner(
        Some(Duration::from_secs(5)),
        Duration::from_secs(600),
    )
    .await;
    state
}

#[tokio::test]
async fn moving_to_the_back_puts_the_tree_after_every_other_waiting_tree_of_its_lane() {
    bounded(async {
        let state = state().await;
        let jobs = [
            job("a", "2026-01-01T00:00:00+00:00", false, None),
            job("b", "2026-01-02T00:00:00+00:00", false, None),
            job("c", "2026-01-03T00:00:00+00:00", false, None),
        ];
        saved(&state, &jobs).await;

        move_to(&state.pool, "a", Move::Back).await.unwrap();
        let listed = list(&state.pool, None).await.unwrap();
        assert_eq!(ids(&listed), ["b", "c", "a"]);

        move_to(&state.pool, "b", Move::Back).await.unwrap();
        assert_eq!(
            ids(&list(&state.pool, None).await.unwrap()),
            ["c", "a", "b"]
        );

        move_to(&state.pool, "b", Move::Front).await.unwrap();
        assert_eq!(
            ids(&list(&state.pool, None).await.unwrap()),
            ["b", "c", "a"]
        );
    })
    .await;
}

#[tokio::test]
async fn a_tree_that_is_not_waiting_is_refused_and_a_running_one_is_not_touched() {
    bounded(async {
        let state = state().await;
        let mut running = job("run", "2026-01-01T00:00:00+00:00", false, None);
        running.manifest.extra.remove("pending_starts");
        let mut branch = Branch::new("b", &["b/**".to_owned()], "core", None);
        branch.state = "running".to_owned();
        running.manifest.branches.insert("b".to_owned(), branch);
        let mut mixed = job("mix", "2026-01-02T00:00:00+00:00", false, None);
        let mut live = Branch::new("live", &["live/**".to_owned()], "core", None);
        live.state = "running".to_owned();
        mixed.manifest.branches.insert("live".to_owned(), live);
        saved(&state, &[running.clone(), mixed]).await;

        let refused = move_to(&state.pool, "run", Move::Front).await;
        assert!(matches!(refused, Err(QueueError::NotWaiting(_))));
        assert!(refused.unwrap_err().to_string().contains("not waiting"));
        let missing = move_to(&state.pool, "nope", Move::Front).await;
        assert!(matches!(missing, Err(QueueError::NotFound(_))));
        let after = store::load(&state.pool, "run").await.unwrap().unwrap();
        assert_eq!(after.manifest.extra.get(RANK_KEY), None);
        assert_eq!(after.manifest.branches["b"].state, "running");

        move_to(&state.pool, "mix", Move::Front).await.unwrap();
        let moved = store::load(&state.pool, "mix").await.unwrap().unwrap();
        assert_eq!(moved.manifest.branches["live"].state, "running");
        assert_eq!(rank_of(&moved.manifest), Some(-1));
    })
    .await;
}

fn request(method: &str, uri: &str, body: Body) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("Content-Type", "application/json")
        .body(body)
        .unwrap()
}

async fn call(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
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

#[tokio::test]
async fn the_routes_list_and_move_and_answer_clear_errors() {
    bounded(async {
        let state = state().await;
        saved(
            &state,
            &[
                job("a", "2026-01-01T00:00:00+00:00", false, None),
                job("b", "2026-01-02T00:00:00+00:00", false, None),
            ],
        )
        .await;
        let app = routes().with_state(state.clone());

        let moved = call(
            &app,
            request(
                "POST",
                "/trees/b/queue_move",
                Body::from(json!({"to": "front"}).to_string()),
            ),
        )
        .await;
        assert_eq!(moved.0, StatusCode::OK, "{:?}", moved.1);
        let listed = call(&app, request("GET", "/trees/queue", Body::empty())).await;
        assert_eq!(listed.0, StatusCode::OK);
        let queue = listed.1["queue"].as_array().unwrap();
        assert_eq!(queue[0]["id"], json!("b"));
        assert_eq!(queue[0]["lane"], json!("normal"));
        assert_eq!(queue[0]["rank"], json!(-1));
        assert_eq!(queue[1]["reason"], json!("waiting"));

        let bad = call(
            &app,
            request(
                "POST",
                "/trees/b/queue_move",
                Body::from(json!({"to": "sideways"}).to_string()),
            ),
        )
        .await;
        assert_eq!(bad.0, StatusCode::BAD_REQUEST);
        let missing = call(
            &app,
            request(
                "POST",
                "/trees/zz/queue_move",
                Body::from(json!({"to": 1}).to_string()),
            ),
        )
        .await;
        assert_eq!(missing.0, StatusCode::NOT_FOUND);
    })
    .await;
}

const OLD_TREE: &str = "rank-old-vip";
const YOUNG_TREE: &str = "rank-young-vip";

/// Two VIP trees over one temp repository whose VIP cap is 1, old tree first; each has one pending
/// start named after its position. Answers the state and the repo's container (kept alive).
async fn two_vip_trees() -> (AppState, tempfile::TempDir) {
    let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
        Some(Duration::from_secs(5)),
        Duration::from_secs(600),
    )
    .await;
    runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
    let container = space_free_tempdir("queue-rank-");
    let path = container.path().join("repo");
    initialize_repo(&path);
    let state_dir = path.join(".nucleos");
    let dir = state_dir.join("workflow");
    std::fs::create_dir(&state_dir).ok();
    std::fs::create_dir(&dir).ok();
    std::fs::write(
        dir.join("speed.yaml"),
        "tree:\n  floor_gb: 0\n  max_live_vip: 1\n  max_live_branches_global: 1\n",
    )
    .unwrap();
    crate::governance::autopilot::wire_classifier_hook(&path).unwrap();
    for id in [OLD_TREE, YOUNG_TREE] {
        let body = json!({
            "id": id, "goal": "Ship it", "title": "Ship it",
            "purpose": "Gets the feature shipped so people can use it.",
            "feature_branch": format!("feat/{id}"),
            "project_root": path.to_string_lossy().replace('\\', "/"),
            "project_id": "project-0",
            "priority": true,
        });
        let (status, created) = call(
            &super::super::http::routes().with_state(state.clone()),
            Request::builder()
                .method("POST")
                .uri("/trees")
                .header("Authorization", "Bearer test-token")
                .header("Content-Type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created:?}");
        let root = created["root_node_id"].as_str().unwrap().to_owned();
        let name = if id == OLD_TREE { "first" } else { "second" };
        let mut job = store::load(&state.pool, id).await.unwrap().unwrap();
        job.manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({ name: {
                "generation": 1, "queued_at": "2026-01-01T10:00:00+00:00", "queue_seq": 1,
                "congestion": true, "caller": root, "goal": format!("Build {name}"),
                "prompt": "Do not run.", "paths": [format!("{name}/**")], "layer": "core",
                "base": null, "waits_for_base": null, "kind": "leaf",
            }}),
        );
        store::update(&state.pool, &job).await.unwrap();
    }
    (state, container)
}

async fn started(state: &AppState, tree: &str, name: &str) -> bool {
    let job = store::load(&state.pool, tree).await.unwrap().unwrap();
    job.manifest.branches.contains_key(name)
}

#[tokio::test]
async fn a_ranked_newer_vip_takes_the_next_vip_slot_before_an_older_unranked_vip() {
    bounded(async {
        let (state, _repo) = two_vip_trees().await;
        move_to(&state.pool, YOUNG_TREE, Move::Front).await.unwrap();

        // The older tree is swept first and yields; the ranked one then takes the slot.
        retry_pending_starts(&state, OLD_TREE).await.unwrap();
        assert!(!started(&state, OLD_TREE, "first").await);
        retry_pending_starts(&state, YOUNG_TREE).await.unwrap();
        assert!(started(&state, YOUNG_TREE, "second").await);
    })
    .await;
}

#[tokio::test]
async fn an_unranked_pair_keeps_the_older_vip_first() {
    bounded(async {
        let (state, _repo) = two_vip_trees().await;

        retry_pending_starts(&state, YOUNG_TREE).await.unwrap();
        assert!(!started(&state, YOUNG_TREE, "second").await);
        retry_pending_starts(&state, OLD_TREE).await.unwrap();
        assert!(started(&state, OLD_TREE, "first").await);
    })
    .await;
}

#[tokio::test]
async fn the_launch_front_flag_sets_the_rank_at_creation() {
    bounded(async {
        let state = state().await;
        saved(
            &state,
            &[job("a", "2026-01-01T00:00:00+00:00", false, Some(4))],
        )
        .await;
        let mut fresh = job("fresh", "2026-01-02T00:00:00+00:00", false, None);

        set_launch_rank(&state.pool, &mut fresh, false).await;
        assert_eq!(rank_of(&fresh.manifest), None);
        set_launch_rank(&state.pool, &mut fresh, true).await;
        assert_eq!(rank_of(&fresh.manifest), Some(3));
    })
    .await;
}
