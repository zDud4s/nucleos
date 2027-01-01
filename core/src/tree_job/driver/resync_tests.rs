//! Test-only: a branch held on an inherited red takes its base again once the base is green. Real
//! git repository, real VCS queue.

#![allow(clippy::await_holding_lock)]

use serde_json::json;

use super::GateVerdict;
use super::resync::{Resync, resync};
use super::tests::{FakeGate, Fixture, code_branch, commit_file, git_in, wait_calls};
use crate::task_claims::{TaskKey, machine::open_machine_ticket};
use crate::tree_job::inherited_wait::{MARKER, is_held};
use crate::tree_job::model::Branch;

const NODE: &str = "api-node";

fn held_branch() -> Branch {
    let mut branch = code_branch("api", "gating", Some(NODE));
    branch.extra.insert(
        MARKER.to_owned(),
        json!({"note": "incident #4", "base_sha": "abc123", "at": "2026-12-16T10:00:00+00:00"}),
    );
    branch
}

async fn seed(fx: &Fixture, job: &str, branch: Branch) {
    fx.seed_job(job, vec![branch], None).await;
    fx.add_node(job, NODE, "orchestrator").await;
    fx.run_ended(NODE, Some("done")).await;
    fx.save_launch(NODE).await;
}

async fn base_red(fx: &Fixture, job: &str) {
    let project = fx.job(job).await.project_id.expect("the job has a project");
    sqlx::query(
        "INSERT INTO postgate_state (project_id, target, red_groups, red_since_sha) \
         VALUES (?, 'master', '[\"core\"]', 'abc123')",
    )
    .bind(project)
    .execute(&fx.state.pool)
    .await
    .unwrap();
}

async fn base_turns_green(fx: &Fixture) {
    sqlx::query("UPDATE postgate_state SET red_groups = '[]', red_since_sha = NULL")
        .execute(&fx.state.pool)
        .await
        .unwrap();
}

/// A commit on the base that the held branch lacks.
fn move_base(fx: &Fixture, file: &str) {
    commit_file(&fx.repo, file, "fixed on the base\n", "base fix");
}

fn base_is_in_branch(fx: &Fixture) -> bool {
    git_in(
        &fx.repo,
        &["merge-base", "--is-ancestor", "feat/tree", "tree/api"],
    )
}

#[tokio::test]
async fn a_held_branch_resyncs_once_when_the_base_turns_green_then_is_re_gated() {
    const JOB: &str = "drv-resync";
    let fx = Fixture::new().await;
    move_base(&fx, "sibling-fix.txt");
    seed(&fx, JOB, held_branch()).await;
    base_red(&fx, JOB).await;
    let gate = FakeGate::answering(vec![GateVerdict::BaseRed {
        note: "still red".to_owned(),
        base_sha: None,
    }]);

    fx.tick(JOB, &gate).await;
    fx.tick(JOB, &gate).await;
    assert_eq!(fx.requests().await, 0, "nothing while the base is red");

    base_turns_green(&fx).await;
    fx.tick(JOB, &gate).await;
    fx.tick(JOB, &gate).await;
    fx.tick(JOB, &gate).await;
    assert_eq!(fx.requests().await, 1, "exactly one resync is queued");
    assert!(gate.calls().is_empty(), "not gated before the merge");

    fx.drain().await;
    fx.tick(JOB, &gate).await;
    let merged = fx.branch(JOB, "api").await;
    assert!(!is_held(&merged), "the hold is dropped");
    assert_eq!(merged.state, "gating");
    assert!(base_is_in_branch(&fx));

    fx.tick(JOB, &gate).await;
    wait_calls(&gate, 1).await;
    for _ in 0..200 {
        if is_held(&fx.branch(JOB, "api").await) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(is_held(&fx.branch(JOB, "api").await), "still inherited red");

    fx.tick(JOB, &gate).await;
    fx.tick(JOB, &gate).await;
    assert_eq!(fx.requests().await, 1, "no second resync of the same base");
    assert_eq!(gate.calls().len(), 1, "no second gate of the same base");
}

#[tokio::test]
async fn a_held_branch_that_already_has_the_base_is_re_gated_without_a_merge() {
    const JOB: &str = "drv-resync-contained";
    let fx = Fixture::new().await;
    seed(&fx, JOB, held_branch()).await;
    let gate = FakeGate::answering(vec![]);

    fx.tick(JOB, &gate).await;

    assert!(!is_held(&fx.branch(JOB, "api").await));
    assert_eq!(fx.requests().await, 0);
}

#[tokio::test]
async fn an_open_master_red_ticket_keeps_the_branch_held() {
    const JOB: &str = "drv-resync-ticket";
    let fx = Fixture::new().await;
    move_base(&fx, "sibling-fix.txt");
    seed(&fx, JOB, held_branch()).await;
    let project = fx.job(JOB).await.project_id.expect("the job has a project");
    open_machine_ticket(
        &fx.state.pool,
        &project,
        TaskKey::master_red(),
        "master is red".to_owned(),
        json!({}),
        Vec::new(),
        chrono::Utc::now(),
    )
    .await
    .unwrap();

    fx.tick(JOB, &FakeGate::answering(vec![])).await;

    assert!(is_held(&fx.branch(JOB, "api").await));
    assert_eq!(fx.requests().await, 0);
}

#[tokio::test]
async fn a_conflicting_resync_goes_to_the_resolver() {
    const JOB: &str = "drv-resync-conflict";
    let fx = Fixture::new().await;
    move_base(&fx, "api.txt");
    seed(&fx, JOB, held_branch()).await;
    let gate = FakeGate::answering(vec![]);

    fx.tick(JOB, &gate).await;
    fx.drain().await;
    fx.tick(JOB, &gate).await;

    assert_eq!(fx.branch(JOB, "api").await.state, "fixing");
    assert_eq!(fx.launches(NODE, "resolve-").await, 1);
}

#[tokio::test]
async fn the_resync_can_be_asked_for_while_the_base_is_still_red() {
    const JOB: &str = "drv-resync-asked";
    let fx = Fixture::new().await;
    move_base(&fx, "sibling-fix.txt");
    seed(&fx, JOB, held_branch()).await;
    base_red(&fx, JOB).await;

    let first = resync(&fx.state, JOB, "api").await.unwrap();
    assert!(matches!(first, Resync::Queued(_)), "{first:?}");
    assert_eq!(resync(&fx.state, JOB, "api").await.unwrap(), first);
    assert_eq!(fx.requests().await, 1);

    fx.drain().await;
    fx.tick(JOB, &FakeGate::answering(vec![])).await;
    assert!(!is_held(&fx.branch(JOB, "api").await));
    assert_eq!(
        resync(&fx.state, JOB, "api").await.unwrap(),
        Resync::Contained { released: false }
    );
}

#[tokio::test]
async fn a_building_branch_that_is_not_held_records_its_merge() {
    const JOB: &str = "drv-resync-building";
    let fx = Fixture::new().await;
    move_base(&fx, "sibling-fix.txt");
    seed(&fx, JOB, code_branch("api", "building", Some(NODE))).await;

    let first = resync(&fx.state, JOB, "api").await.unwrap();
    assert!(matches!(first, Resync::Queued(_)), "{first:?}");
    assert_eq!(resync(&fx.state, JOB, "api").await.unwrap(), first);
    assert_eq!(fx.requests().await, 1);
}

#[tokio::test]
async fn a_parked_branch_resumes_and_is_re_gated_once_it_has_the_base() {
    const JOB: &str = "drv-resync-parked";
    let fx = Fixture::new().await;
    move_base(&fx, "sibling-fix.txt");
    let mut branch = code_branch("api", "parked", Some(NODE));
    branch.park = Some(json!({"prev_state": "red"}));
    seed(&fx, JOB, branch).await;

    let asked = resync(&fx.state, JOB, "api").await.unwrap();
    assert!(matches!(asked, Resync::Queued(_)), "{asked:?}");
    fx.drain().await;
    fx.tick(JOB, &FakeGate::answering(vec![])).await;

    assert_eq!(fx.branch(JOB, "api").await.state, "gating");
    assert!(base_is_in_branch(&fx));
}

async fn post_merge_base(
    fx: &Fixture,
    job: &str,
    body: serde_json::Value,
) -> (u16, serde_json::Value) {
    use tower::ServiceExt;
    let request = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/trees/{job}/merge-base"))
        .header("Content-Type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let response = crate::tree_job::merge_base::routes()
        .with_state(fx.state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

#[tokio::test]
async fn the_merge_base_route_queues_one_merge_and_a_second_call_replays() {
    const JOB: &str = "drv-resync-route";
    let fx = Fixture::new().await;
    move_base(&fx, "sibling-fix.txt");
    seed(&fx, JOB, held_branch()).await;
    base_red(&fx, JOB).await;

    let (status, first) = post_merge_base(&fx, JOB, json!({ "branch": "api" })).await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["replayed"], false);
    let (status, second) = post_merge_base(&fx, JOB, json!({ "branch": "api" })).await;
    assert_eq!(status, 200, "{second}");
    assert_eq!(second["replayed"], true);
    assert_eq!(second["request_id"], first["request_id"]);
    assert_eq!(fx.requests().await, 1, "no second merge was queued");
}

#[tokio::test]
async fn a_branch_behind_its_base_is_merged_without_being_held() {
    const JOB: &str = "drv-resync-stale";
    let fx = Fixture::new().await;
    move_base(&fx, "sibling-fix.txt");
    seed(&fx, JOB, code_branch("api", "gating", Some(NODE))).await;
    assert!(!base_is_in_branch(&fx));

    let (status, answer) = post_merge_base(&fx, JOB, json!({ "branch": "api" })).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(fx.requests().await, 1);
    fx.drain().await;
    assert!(base_is_in_branch(&fx), "the base was merged in");
}

#[tokio::test]
async fn a_branch_that_already_has_its_base_still_gets_a_409() {
    const JOB: &str = "drv-resync-up-to-date";
    let fx = Fixture::new().await;
    seed(&fx, JOB, code_branch("api", "gating", Some(NODE))).await;
    assert!(base_is_in_branch(&fx));

    let (status, answer) = post_merge_base(&fx, JOB, json!({ "branch": "api" })).await;
    assert_eq!(status, 409, "{answer}");
    assert!(answer.to_string().contains("already contains"), "{answer}");
    assert_eq!(fx.requests().await, 0);
}

#[tokio::test]
async fn the_merge_base_route_refuses_what_it_cannot_merge() {
    const JOB: &str = "drv-resync-route-refused";
    let fx = Fixture::new().await;
    seed(&fx, JOB, code_branch("free", "gating", None)).await;

    let (status, answer) = post_merge_base(&fx, JOB, json!({ "branch": "nowhere" })).await;
    assert_eq!(status, 404, "{answer}");
    let (status, answer) = post_merge_base(&fx, "no-such-job", json!({ "branch": "free" })).await;
    assert_eq!(status, 404, "{answer}");
    let (status, answer) = post_merge_base(&fx, JOB, json!({})).await;
    assert_eq!(status, 422, "{answer}");
    let (status, answer) = post_merge_base(&fx, JOB, json!({ "branch": "free" })).await;
    assert_eq!(status, 409, "{answer}");
    assert!(answer.to_string().contains("already contains"), "{answer}");

    let mut job = fx.job(JOB).await;
    job.state = crate::tree_job::model::JOB_TERMINAL_STATE.to_owned();
    crate::tree_job::store::update(&fx.state.pool, &job)
        .await
        .unwrap();
    let (status, answer) = post_merge_base(&fx, JOB, json!({ "branch": "free" })).await;
    assert_eq!(status, 409, "{answer}");
    assert!(answer.to_string().contains("finished"), "{answer}");
    assert_eq!(fx.requests().await, 0);
}
