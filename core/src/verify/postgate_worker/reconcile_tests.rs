//! What the correction loop does with a run it opened, while the gate is still red.

use std::path::{Path, PathBuf};

use chrono::Utc;
use serde_json::{Value, json};

use super::correction::{PendingCorrection, correction_key, correction_tries};
use super::tests::{CorrectionFixture, correction_fixture, git_in};
use super::*;
use crate::backoff_store::{self, KIND_FIX};
use crate::task_claims::{self, HolderKind, Status, TaskRow};

/// A project whose correction is waiting and whose gate measured red.
async fn red_fixture() -> CorrectionFixture {
    let f = correction_fixture().await;
    // The fixture records the target as `main`; the repository's first branch is whatever the
    // machine's `init.defaultBranch` says.
    git_in(&project_root(&f).await, &["branch", "-M", "main"]);
    exec(&f, "UPDATE postgate_state SET red_groups = '[\"core\"]'").await;
    f
}

async fn exec(f: &CorrectionFixture, sql: &'static str) {
    sqlx::query(sql).execute(&f.state.pool).await.unwrap();
}

/// Opens the one correction run a pass is expected to open.
async fn open_one(f: &CorrectionFixture) -> i64 {
    let opened = open_corrections(&f.state).await;
    assert_eq!(opened.len(), 1, "one correction run is opened");
    opened[0]
}

async fn set_status(f: &CorrectionFixture, run: i64, status: &str) {
    sqlx::query("UPDATE runs SET status = ? WHERE id = ?")
        .bind(status)
        .bind(run)
        .execute(&f.state.pool)
        .await
        .unwrap();
}

/// The run ends with `status` and gives its slot back, as a finished run does.
async fn end_run(f: &CorrectionFixture, run: i64, status: &str) {
    set_status(f, run, status).await;
    crate::execution::concurrency::release(
        &f.state.pool,
        crate::execution::worktree::Owner::Run(run),
    )
    .await
    .unwrap();
}

async fn run_dir(f: &CorrectionFixture, run: i64) -> (PathBuf, String) {
    let (cwd, prompt): (String, String) =
        sqlx::query_as("SELECT cwd, prompt FROM runs WHERE id = ?")
            .bind(run)
            .fetch_one(&f.state.pool)
            .await
            .unwrap();
    (PathBuf::from(cwd), prompt)
}

async fn run_branch(f: &CorrectionFixture, run: i64) -> String {
    sqlx::query_scalar("SELECT branch FROM worktrees WHERE owner_kind = 'run' AND owner_id = ?")
        .bind(run)
        .fetch_one(&f.state.pool)
        .await
        .unwrap()
}

fn commit_in(cwd: &Path, file: &str) {
    std::fs::write(cwd.join(file), "what the run did\n").unwrap();
    git_in(cwd, &["add", file]);
    git_in(cwd, &["commit", "-q", "-m", "work of the run"]);
}

async fn project_root(f: &CorrectionFixture) -> PathBuf {
    let root: String = sqlx::query_scalar("SELECT project_root FROM autopilot_state")
        .fetch_one(&f.state.pool)
        .await
        .unwrap();
    PathBuf::from(root)
}

fn pending(f: &CorrectionFixture) -> PendingCorrection {
    PendingCorrection {
        project_id: "alpha".to_owned(),
        project_root: String::new(),
        target: "main".to_owned(),
        revert_merge_sha: None,
        revert_sha: None,
        fix_branch: f.fix_branch.clone(),
        red_groups: "[]".to_owned(),
    }
}

async fn tries(f: &CorrectionFixture) -> Option<u32> {
    correction_tries(&f.state.pool, &pending(f))
        .await
        .map(|state| state.attempts)
}

/// Ends the wait of the last failure and keeps its count.
async fn skip_backoff(f: &CorrectionFixture) {
    let count = tries(f).await.expect("a failure was recorded");
    backoff_store::record_failure(
        &f.state.pool,
        KIND_FIX,
        &correction_key(&pending(f)),
        count,
        Utc::now() - chrono::Duration::minutes(1),
    )
    .await
    .unwrap();
}

async fn fix_run(f: &CorrectionFixture) -> Option<i64> {
    verify_postgate::load(&f.state.pool, "alpha")
        .await
        .unwrap()
        .unwrap()
        .fix_run_id
}

async fn incident_row(f: &CorrectionFixture) -> Option<TaskRow> {
    incident::live_master_red(&f.state.pool, "alpha").await
}

async fn noted(f: &CorrectionFixture, key: &str) -> Option<Value> {
    incident_row(f)
        .await
        .and_then(|row| row.detail.get(key).cloned())
}

/// The gate's own claim on the incident, as the revert leaves it.
async fn claim_as_gate(f: &CorrectionFixture) {
    let key = task_claims::keys::normalize(task_claims::MASTER_RED_KEY, Path::new("/")).unwrap();
    let gate = task_claims::Holder {
        kind: HolderKind::Postgate,
        id: "alpha".to_owned(),
        worktree: project_root(f).await.to_string_lossy().into_owned(),
    };
    let new = task_claims::NewTask {
        key,
        kind: task_claims::TaskKind::Incident,
        title: "main is red".to_owned(),
        detail: json!({}),
        guard_paths: vec![],
        hint_paths: vec![],
    };
    task_claims::store::claim(&f.state.pool, "alpha", new, &gate, Utc::now())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_correction_run_that_ends_without_landing_is_reopened_from_its_tip() {
    let f = red_fixture().await;
    let first = open_one(&f).await;
    let branch = run_branch(&f, first).await;
    commit_in(&run_dir(&f, first).await.0, "work.txt");
    end_run(&f, first, "failed").await;

    assert!(
        open_corrections(&f.state).await.is_empty(),
        "the next run waits out the backoff"
    );
    assert_eq!(fix_run(&f).await, None);
    assert_eq!(tries(&f).await, Some(1));
    assert_eq!(noted(&f, "correction_landed").await, None);

    skip_backoff(&f).await;
    let second = open_one(&f).await;
    assert_ne!(second, first);
    let (cwd, prompt) = run_dir(&f, second).await;
    assert!(
        cwd.join("work.txt").exists(),
        "the commits of the previous run are kept"
    );
    assert!(prompt.contains(&branch), "{prompt}");
}

#[tokio::test]
async fn a_parked_or_resumed_lineage_is_not_reopened() {
    let f = red_fixture().await;
    let pool = &f.state.pool;
    let first = open_one(&f).await;

    set_status(&f, first, "awaiting_approval").await;
    assert!(open_corrections(&f.state).await.is_empty());
    assert_eq!(fix_run(&f).await, Some(first), "parked on an approval");

    let successor =
        sqlx::query("INSERT INTO runs (prompt, status, created_at) VALUES ('x', 'running', 't')")
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid();
    sqlx::query("UPDATE runs SET status = 'superseded', successor_run_id = ? WHERE id = ?")
        .bind(successor)
        .bind(first)
        .execute(pool)
        .await
        .unwrap();
    assert!(open_corrections(&f.state).await.is_empty());
    assert_eq!(fix_run(&f).await, Some(first), "a hand-off continues it");

    set_status(&f, successor, "completed").await;
    sqlx::query(
        "INSERT INTO verify_wakes (ticket_id, run_id, root_run_id, state, created_at) \
         VALUES (1, ?, ?, 'pending', 't')",
    )
    .bind(successor)
    .bind(first)
    .execute(pool)
    .await
    .unwrap();
    assert!(open_corrections(&f.state).await.is_empty());
    assert_eq!(fix_run(&f).await, Some(first), "a verdict is still due");
    assert_eq!(tries(&f).await, None, "none of this is a failed attempt");
}

#[tokio::test]
async fn a_landed_correction_is_not_reopened_while_the_gate_is_unmeasured() {
    let f = red_fixture().await;
    let run = open_one(&f).await;
    let branch = run_branch(&f, run).await;
    commit_in(&run_dir(&f, run).await.0, "work.txt");

    // Landed as every landing is: one squashed commit on the target with the landing trailers.
    let root = project_root(&f).await;
    let tip = git_in(&root, &["rev-parse", &branch]);
    let message = git_exec::landing_message("fix the culprit", &[], &branch, &tip);
    git_in(&root, &["merge", "-q", "--squash", &branch]);
    git_in(&root, &["commit", "-q", "-m", &message]);
    end_run(&f, run, "completed").await;

    assert!(open_corrections(&f.state).await.is_empty());
    assert_eq!(fix_run(&f).await, Some(run));
    assert_eq!(tries(&f).await, None);
    assert_eq!(noted(&f, "correction_landed").await, Some(json!(run)));

    // An unmeasured result empties the groups without making anything green.
    exec(
        &f,
        "UPDATE postgate_state SET red_groups = '[]', last_attempted_sha = 'unmeasured'",
    )
    .await;
    assert!(open_corrections(&f.state).await.is_empty());
    assert_eq!(fix_run(&f).await, Some(run));
}

#[tokio::test]
async fn the_third_ended_correction_releases_the_master_red_claim() {
    let f = red_fixture().await;
    claim_as_gate(&f).await;
    let culprit = git_in(&project_root(&f).await, &["rev-parse", "HEAD"]);

    let mut last = open_one(&f).await;
    for attempt in 1..3 {
        end_run(&f, last, "failed").await;
        assert!(open_corrections(&f.state).await.is_empty());
        assert_eq!(tries(&f).await, Some(attempt));
        skip_backoff(&f).await;
        last = open_one(&f).await;
    }
    let branch = run_branch(&f, last).await;
    end_run(&f, last, "failed").await;
    assert!(open_corrections(&f.state).await.is_empty());

    assert_eq!(fix_run(&f).await, Some(0), "the row is not picked again");
    let row = incident_row(&f).await.expect("the incident stays");
    assert_eq!(row.status, Status::Open);
    assert_eq!(row.holder_kind, None);
    assert_eq!(
        row.detail.get("correction_gave_up_for"),
        Some(&json!(culprit))
    );
    let lines: Vec<String> = sqlx::query_scalar("SELECT summary FROM feed ORDER BY id")
        .fetch_all(&f.state.pool)
        .await
        .unwrap();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("gave up") && line.contains(&branch)),
        "the feed names the branch: {lines:?}"
    );

    skip_backoff(&f).await;
    assert!(open_corrections(&f.state).await.is_empty());
    assert_eq!(fix_run(&f).await, Some(0));
}

#[tokio::test]
async fn a_released_incident_is_not_reclaimed_for_the_same_culprit() {
    let f = red_fixture().await;
    let pool = &f.state.pool;
    let root = project_root(&f).await;
    let tip = git_in(&root, &["rev-parse", "HEAD"]);
    // Red, reported and unreverted: what `takeover_step` acts on.
    sqlx::query(
        "UPDATE postgate_state SET revert_merge_sha = NULL, red_phase = NULL, \
                reported_sha = ?, last_attempted_sha = ?, culprit_sha = ?",
    )
    .bind(&tip)
    .bind(&tip)
    .bind(&tip)
    .execute(pool)
    .await
    .unwrap();
    reconcile::give_up_on_incident(pool, "alpha", &root, Some(&tip))
        .await
        .unwrap();

    let executor = Executor::new(pool.clone(), crate::config::VerifyConfig::default(), None);
    let rules = crate::config::AutopilotRules {
        revert_on_red: true,
        ..Default::default()
    };
    let state = verify_postgate::load(pool, "alpha").await.unwrap().unwrap();

    let step = incident::takeover_step(&executor, "alpha", &root, &state, &tip, &rules).await;
    assert!(step.is_none(), "the gate gave this culprit up");
    assert_eq!(incident_row(&f).await.unwrap().status, Status::Open);

    // Only the mark held it back: for another culprit the same incident is taken.
    let id = incident_row(&f).await.unwrap().id;
    task_claims::store::update_detail(
        pool,
        id,
        json!({"correction_gave_up_for": "another"}),
        None,
        None,
        Utc::now(),
    )
    .await
    .unwrap();
    let step = incident::takeover_step(&executor, "alpha", &root, &state, &tip, &rules).await;
    assert!(matches!(step, Some(Step::IncidentTaken { .. })));
}

#[tokio::test]
async fn opening_a_run_keeps_the_attempt_count() {
    let f = red_fixture().await;
    let first = open_one(&f).await;
    end_run(&f, first, "failed").await;
    assert!(open_corrections(&f.state).await.is_empty());
    skip_backoff(&f).await;

    open_one(&f).await;

    assert_eq!(tries(&f).await, Some(1));
}

#[tokio::test]
async fn a_restart_reconciles_an_interrupted_correction_run() {
    let f = red_fixture().await;
    let run = open_one(&f).await;
    // What startup leaves of a run the daemon died under; nothing of it is held in memory.
    end_run(&f, run, "interrupted").await;

    assert!(open_corrections(&f.state).await.is_empty());

    assert_eq!(tries(&f).await, Some(1));
    assert_eq!(fix_run(&f).await, None);
}
