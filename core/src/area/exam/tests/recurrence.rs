//! Demotion of an area row by real use: the target failure recurring in runs that showed it.

use super::*;

/// Three decisive lines, so the same text repeated twice still fingerprints the same.
const FAIL_OUTPUT: &str =
    "error[E0001]: first thing broke\nassertion failed: second thing\nthread x panicked at a.rs";
const OTHER_OUTPUT: &str =
    "error: a different breakage\ncannot find the other file\nassert the third";
const TRIAL_START: &str = "2026-11-20T00:00:00+00:00";
const AFTER_START: &str = "2026-11-25T00:00:00+00:00";

fn fail_fp() -> String {
    crate::knowledge::failure_signature(FAIL_OUTPUT)
        .unwrap()
        .fingerprint
}

async fn trial_row_with_signature(
    pool: &sqlx::SqlitePool,
    area: &str,
    title: &str,
    signature: impl AsRef<str>,
) -> i64 {
    let id = trial_row_at(pool, area, title, TRIAL_START).await;
    sqlx::query("UPDATE knowledge SET gate_signature = ? WHERE id = ?")
        .bind(signature.as_ref())
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn seed_agent_gate_run_at(
    pool: &sqlx::SqlitePool,
    agent: &str,
    status: &str,
    output: &str,
    at: &str,
) -> i64 {
    let run_id = sqlx::query(
        "INSERT INTO runs (prompt, status, created_at, gate_status, gate_output)
         VALUES ('p', 'completed', ?, ?, ?)",
    )
    .bind(at)
    .bind(status)
    .bind(output)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    sqlx::query(
        "INSERT INTO run_loadout (run_id, agent_id, tools, resolved_at) VALUES (?, ?, '[]', 't')",
    )
    .bind(run_id)
    .bind(agent)
    .execute(pool)
    .await
    .unwrap();
    run_id
}

async fn seed_agent_gate_run(
    pool: &sqlx::SqlitePool,
    agent: &str,
    status: &str,
    output: &str,
) -> i64 {
    seed_agent_gate_run_at(pool, agent, status, output, AFTER_START).await
}

async fn show_at(pool: &sqlx::SqlitePool, run: i64, knowledge: i64, at: &str, shown: bool) {
    sqlx::query(
        "INSERT INTO run_knowledge (run_id, knowledge_id, shown, s_fts, s_scope, s_structure, s_recency, s_use, at)
         VALUES (?, ?, ?, 0, 0, 0, 0, 0, ?)",
    )
    .bind(run)
    .bind(knowledge)
    .bind(shown)
    .bind(at)
    .execute(pool)
    .await
    .unwrap();
}

async fn show(pool: &sqlx::SqlitePool, run: i64, knowledge: i64, shown: bool) {
    show_at(pool, run, knowledge, AFTER_START, shown).await;
}

/// A rejected `kind` action asked by `agent` inside team run `team_run`, whose item run showed `knowledge`.
async fn seed_refused_action(
    pool: &sqlx::SqlitePool,
    agent: &str,
    team_run: &str,
    kind: &str,
    knowledge: i64,
) {
    sqlx::query(
        "INSERT OR IGNORE INTO teams (id, name, mission, director_agent_id, max_rounds, max_parallel, created_at, updated_at)
         VALUES ('team1', 'Team', 'm', ?, 3, 2, 't', 't')",
    )
    .bind(agent)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO team_runs (id, team_id, request, workspace, token, state, created_at, updated_at)
         VALUES (?, 'team1', 'r', 'w', ?, 'done', 't', 't')",
    )
    .bind(team_run)
    .bind(team_run)
    .execute(pool)
    .await
    .unwrap();
    let run_id =
        sqlx::query("INSERT INTO runs (prompt, status, created_at) VALUES ('p', 'completed', ?)")
            .bind(AFTER_START)
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid();
    sqlx::query(
        "INSERT INTO team_items (team_run_id, ordinal, round, agent_id, description, state, run_id)
         VALUES (?, 1, 1, ?, 'd', 'done', ?)",
    )
    .bind(team_run)
    .bind(agent)
    .bind(run_id)
    .execute(pool)
    .await
    .unwrap();
    show(pool, run_id, knowledge, true).await;
    sqlx::query(
        "INSERT INTO team_actions (team_run_id, ordinal, kind, payload, why, state, error, created_at)
         VALUES (?, 1, ?, '{}', 'w', 'failed', 'rejected', 't')",
    )
    .bind(team_run)
    .bind(kind)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_row_whose_target_failure_recurs_in_two_runs_that_showed_it_expires() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row_with_signature(&pool, "coding", "x", fail_fp()).await;
    for _ in 0..2 {
        let r = seed_agent_gate_run(&pool, "c1", "failed", FAIL_OUTPUT).await;
        show(&pool, r, k, true).await;
    }
    assert_eq!(
        demote_by_real_use(&pool, "coding", Utc::now())
            .await
            .unwrap(),
        1
    );
    assert_eq!(row_status(&pool, k).await, "expired");
}

#[tokio::test]
async fn runs_that_did_not_show_the_row_or_failed_differently_do_not_count() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row_with_signature(&pool, "coding", "x", fail_fp()).await;
    let a = seed_agent_gate_run(&pool, "c1", "failed", FAIL_OUTPUT).await;
    show(&pool, a, k, false).await; // retrieved, not shown
    let b = seed_agent_gate_run(&pool, "c1", "failed", OTHER_OUTPUT).await;
    show(&pool, b, k, true).await; // another failure
    let c = seed_agent_gate_run(&pool, "c1", "failed", FAIL_OUTPUT).await;
    show(&pool, c, k, true).await; // only one real hit
    assert_eq!(
        demote_by_real_use(&pool, "coding", Utc::now())
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn two_equal_failures_in_one_run_count_once() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row_with_signature(&pool, "coding", "x", fail_fp()).await;
    let r = seed_agent_gate_run(
        &pool,
        "c1",
        "failed",
        &format!("{FAIL_OUTPUT}\n{FAIL_OUTPUT}"),
    )
    .await;
    show(&pool, r, k, true).await;
    assert_eq!(
        recurrences(&pool, k, "coding", &fail_fp()).await.unwrap(),
        1
    );
}

#[tokio::test]
async fn owner_refused_actions_of_the_area_agent_count_as_recurrence() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row_with_signature(&pool, "coding", "x", "refused:send_email").await;
    for n in 0..2 {
        seed_refused_action(&pool, "c1", &format!("tr{n}"), "send_email", k).await;
    }
    assert_eq!(
        demote_by_real_use(&pool, "coding", Utc::now())
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn a_failure_in_another_area_or_before_the_trial_started_does_not_count() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    seed_agent(&pool, "r1", Some("review"), "package").await;
    let k = trial_row_with_signature(&pool, "coding", "x", fail_fp()).await;
    let other = seed_agent_gate_run(&pool, "r1", "failed", FAIL_OUTPUT).await;
    show(&pool, other, k, true).await;
    let early_at = "2026-11-01T00:00:00+00:00";
    let early = seed_agent_gate_run_at(&pool, "c1", "failed", FAIL_OUTPUT, early_at).await;
    show_at(&pool, early, k, early_at, true).await;
    assert_eq!(
        recurrences(&pool, k, "coding", &fail_fp()).await.unwrap(),
        0
    );
}

#[tokio::test]
async fn real_use_never_promotes_however_green_the_runs_are() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row_with_signature(&pool, "coding", "x", fail_fp()).await;
    set_counts(&pool, k, 50, 50, 50).await;
    for _ in 0..3 {
        let r = seed_agent_gate_run(&pool, "c1", "passed", "").await;
        show(&pool, r, k, true).await;
    }
    demote_by_real_use(&pool, "coding", Utc::now())
        .await
        .unwrap();
    // The consolidate pass lives in nucleos-app; its own tests pin that it leaves area rows alone.
    expire_area_trials(&pool, Utc::now()).await.unwrap();
    assert_eq!(
        row_state(&pool, k).await,
        ("active".to_string(), 1),
        "still on trial"
    );
}

#[tokio::test]
async fn a_row_with_no_target_signature_is_never_demoted_by_real_use() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row(&pool, "coding", "study row").await;
    for _ in 0..3 {
        let r = seed_agent_gate_run(&pool, "c1", "failed", FAIL_OUTPUT).await;
        show(&pool, r, k, true).await;
    }
    assert_eq!(
        demote_by_real_use(&pool, "coding", Utc::now())
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn a_recruited_area_with_only_a_user_agent_is_examined_by_it() {
    let pool = crate::testdb::fresh_pool().await;
    assert_eq!(exam_subject(&pool, "security").await.unwrap(), None);
    seed_agent(&pool, "s2", Some("security"), "user").await;
    seed_agent(&pool, "s1", Some("security"), "user").await;
    seed_runs_for_agent(&pool, "s2", 2).await;
    assert_eq!(
        exam_subject(&pool, "security").await.unwrap().as_deref(),
        Some("s2")
    );
}

/// A failed team item of `agent` in team run `team_run`: its run failed with `stderr`, and showed `knowledge`.
async fn seed_failed_team_item(
    pool: &sqlx::SqlitePool,
    agent: &str,
    team_run: &str,
    stderr: &str,
    knowledge: i64,
) {
    sqlx::query(
        "INSERT OR IGNORE INTO teams (id, name, mission, director_agent_id, max_rounds, max_parallel, created_at, updated_at)
         VALUES ('team1', 'Team', 'm', ?, 3, 2, 't', 't')",
    )
    .bind(agent)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO team_runs (id, team_id, request, workspace, token, state, created_at, updated_at)
         VALUES (?, 'team1', 'r', 'w', ?, 'done', 't', 't')",
    )
    .bind(team_run)
    .bind(team_run)
    .execute(pool)
    .await
    .unwrap();
    let run_id = sqlx::query(
        "INSERT INTO runs (prompt, status, created_at, stderr) VALUES ('p', 'failed', ?, ?)",
    )
    .bind(AFTER_START)
    .bind(stderr)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    sqlx::query(
        "INSERT INTO team_items (team_run_id, ordinal, round, agent_id, description, state, run_id)
         VALUES (?, 1, 1, ?, 'd', 'failed', ?)",
    )
    .bind(team_run)
    .bind(agent)
    .bind(run_id)
    .execute(pool)
    .await
    .unwrap();
    show(pool, run_id, knowledge, true).await;
}

fn team_fail_fp() -> String {
    let text = crate::distill::team::failure_text(None, Some(FAIL_OUTPUT));
    crate::knowledge::failure_signature(&text)
        .unwrap()
        .fingerprint
}

#[tokio::test]
async fn a_failed_team_item_recurrence_demotes_a_failure_derived_trial_row() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row_with_signature(&pool, "coding", "x", team_fail_fp()).await;
    for n in 0..2 {
        seed_failed_team_item(&pool, "c1", &format!("tr{n}"), FAIL_OUTPUT, k).await;
    }
    assert_eq!(
        recurrences(&pool, k, "coding", &team_fail_fp())
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        demote_by_real_use(&pool, "coding", Utc::now())
            .await
            .unwrap(),
        1
    );
    assert_eq!(row_status(&pool, k).await, "expired");
}

#[tokio::test]
async fn a_permanent_row_is_demoted_by_recurrence_too() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row_with_signature(&pool, "coding", "x", fail_fp()).await;
    // Promoted: permanent, no trial start; its age counts from `created_at`.
    sqlx::query(
        "UPDATE knowledge SET trial = 0, trial_started_at = NULL, created_at = ? WHERE id = ?",
    )
    .bind(TRIAL_START)
    .bind(k)
    .execute(&pool)
    .await
    .unwrap();
    for _ in 0..2 {
        let r = seed_agent_gate_run(&pool, "c1", "failed", FAIL_OUTPUT).await;
        show(&pool, r, k, true).await;
    }
    assert_eq!(
        demote_by_real_use(&pool, "coding", Utc::now())
            .await
            .unwrap(),
        1
    );
    assert_eq!(row_status(&pool, k).await, "reverted");
}
