//! Lane admission against a temporary state directory: no test here reaches the real one or spawns
//! the probe. With no broker file the fallback of two lanes applies.

use super::*;
use crate::tree_job::driver::tests::{Fixture, code_branch};

async fn seeded(ids: &[&str]) -> (Fixture, tempfile::TempDir) {
    let fixture = Fixture::new().await;
    let dir = tempfile::tempdir().unwrap();
    files::set_test_dir(Some(dir.path().to_path_buf()));
    for id in ids {
        fixture.seed_job(id, Vec::new(), None).await;
    }
    (fixture, dir)
}

async fn load(pool: &SqlitePool, id: &str) -> TreeJob {
    store::load(pool, id).await.unwrap().unwrap()
}

async fn finish(pool: &SqlitePool, id: &str) {
    let mut job = load(pool, id).await;
    job.state = JOB_TERMINAL_STATE.to_owned();
    job.manifest.state = JOB_TERMINAL_STATE.to_owned();
    store::update(pool, &job).await.unwrap();
}

fn write(dir: &tempfile::TempDir, name: &str, value: Value) {
    std::fs::write(dir.path().join(name), value.to_string()).unwrap();
}

fn published(dir: &tempfile::TempDir) -> Value {
    let text = std::fs::read_to_string(dir.path().join("lanes_active.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

#[tokio::test]
async fn a_tree_without_a_free_lane_waits_and_is_promoted_on_release() {
    let (fixture, dir) = seeded(&["t1", "t2", "t3"]).await;
    let pool = &fixture.state.pool;

    assert_eq!(admit_root(pool, "t1").await, Ok(()));
    assert_eq!(admit_root(pool, "t2").await, Ok(()));
    assert_eq!(admit_root(pool, "t3").await, Err(WAIT_REASON.to_owned()));
    assert_eq!(admit_root(pool, "t3").await, Err(WAIT_REASON.to_owned()));

    let waiting = load(pool, "t3").await;
    let start = &waiting.manifest.extra[ROOT_START_KEY];
    assert_eq!(start["reason"], "lane_wait");
    assert_eq!(start["attempts"], 0);
    assert!(!waiting.manifest.branches.contains_key(ROOT_BRANCH));

    tick(pool).await;
    let file = published(&dir);
    assert_eq!(file["trees"].as_array().unwrap().len(), 2);
    assert_eq!(file["waiting"], 1);

    finish(pool, "t1").await;
    assert_eq!(admit_root(pool, "t3").await, Ok(()));
    let admitted = load(pool, "t3").await;
    assert_eq!(admitted.manifest.extra["lane_count_used"], 2);
    assert_eq!(admitted.manifest.extra["lane_count_broker"], Value::Null);
    assert!(admitted.manifest.extra["lane_wait_s"].as_f64().unwrap() >= 0.0);
    files::set_test_dir(None);
}

#[tokio::test]
async fn a_resumed_tree_takes_a_freed_lane_before_an_unstarted_one() {
    let (fixture, _dir) = seeded(&["t1", "t2", "t3"]).await;
    let pool = &fixture.state.pool;
    admit_root(pool, "t1").await.unwrap();
    admit_root(pool, "t2").await.unwrap();
    admit_root(pool, "t3").await.unwrap_err();

    let mut branch = code_branch("b", "parked", None);
    branch.park = Some(json!({"queued_resume": {}}));
    fixture.seed_job("t4", vec![branch], None).await;
    let mut resumed = load(pool, "t4").await;
    drop_lane(&mut resumed.manifest.extra, true, files::epoch_now());
    store::update(pool, &resumed).await.unwrap();

    finish(pool, "t1").await;
    assert_eq!(admit_root(pool, "t3").await, Err(WAIT_REASON.to_owned()));
    let mut next = resumed.manifest.clone();
    let _admission = ADMISSION.lock().await;
    assert!(resume(pool, &resumed, &mut next).await);
    assert_eq!(next.extra["lane_count_used"], 2);
    files::set_test_dir(None);
}

#[tokio::test]
async fn an_idle_tree_gives_up_its_lane_and_takes_it_back_when_it_returns() {
    let (fixture, dir) = seeded(&["t1"]).await;
    let pool = &fixture.state.pool;
    let now = files::epoch_now();
    write(
        &dir,
        "lanes.json",
        json!({"v": 1, "ts": now, "mode": "", "capacity": 20, "lane_weight": 2,
               "vip_weight": 0, "lane_count": 7}),
    );
    admit_root(pool, "t1").await.unwrap();
    assert_eq!(
        load(pool, "t1").await.manifest.extra["lane_count_broker"],
        7
    );

    // A negative limit makes any quiet tree idle without waiting.
    write(
        &dir,
        "lane_trees.json",
        json!({"v": 1, "ts": now, "lane_idle_s": -1.0, "trees": {}}),
    );
    tick(pool).await;
    assert!(published(&dir)["trees"].as_array().unwrap().is_empty());

    let later = files::epoch_now() + 1.0;
    write(
        &dir,
        "lane_trees.json",
        json!({"v": 1, "ts": now, "lane_idle_s": 1800.0,
               "trees": {"t1": {"last_request": later, "busy": true}}}),
    );
    tick(pool).await;
    assert_eq!(published(&dir)["trees"][0]["id"], "t1");
    files::set_test_dir(None);
}

/// Sets `key` in the manifest of an older and a newer tree, leaves both waiting for a lane and
/// frees one.
async fn two_waiters(key: &str, older: Value, newer: Value) -> (Fixture, tempfile::TempDir) {
    let (fixture, dir) = seeded(&["t1", "t2", "older", "newer"]).await;
    let pool = &fixture.state.pool;
    for (id, at, value) in [
        ("older", "2026-01-01T00:00:00Z", older),
        ("newer", "2026-01-02T00:00:00Z", newer),
    ] {
        sqlx::query("UPDATE tree_jobs SET created_at = ? WHERE id = ?")
            .bind(at)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        let mut job = load(pool, id).await;
        job.manifest.extra.insert(key.to_owned(), value);
        store::update(pool, &job).await.unwrap();
    }
    admit_root(pool, "t1").await.unwrap();
    admit_root(pool, "t2").await.unwrap();
    admit_root(pool, "older").await.unwrap_err();
    admit_root(pool, "newer").await.unwrap_err();
    finish(pool, "t1").await;
    (fixture, dir)
}

#[tokio::test]
async fn a_vip_waiter_is_admitted_before_an_older_normal_one() {
    let key = crate::tree_job::slots::PRIORITY_KEY;
    let (fixture, _dir) = two_waiters(key, json!(false), json!(true)).await;
    let pool = &fixture.state.pool;

    assert_eq!(admit_root(pool, "older").await, Err(WAIT_REASON.to_owned()));
    assert_eq!(admit_root(pool, "newer").await, Ok(()));
    files::set_test_dir(None);
}

#[tokio::test]
async fn a_lower_owner_rank_is_admitted_before_an_older_waiter() {
    let key = crate::tree_job::queue_order::RANK_KEY;
    let (fixture, _dir) = two_waiters(key, json!(5), json!(1)).await;
    let pool = &fixture.state.pool;

    assert_eq!(admit_root(pool, "older").await, Err(WAIT_REASON.to_owned()));
    assert_eq!(admit_root(pool, "newer").await, Ok(()));
    files::set_test_dir(None);
}
