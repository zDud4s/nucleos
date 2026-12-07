//! `run_due`, the attempt clock and the knowledge transitions a verdict makes.

use super::kit::{Call, KitRunner, Reply, seed_aa_pass, seed_probe_set};
use super::*;

/// A research area with a subject and `rows` trial rows, each with a ready probe set.
async fn setup_trial_rows(rows: usize) -> (sqlx::SqlitePool, Vec<i64>) {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "subject", Some("research"), "package").await;
    let mut ids = Vec::new();
    for i in 0..rows {
        let id = trial_row(&pool, "research", &format!("Principle {i}")).await;
        seed_probe_set(&pool, "research", id, 20, "research").await;
        ids.push(id);
    }
    seed_aa_pass(&pool, "research").await;
    (pool, ids)
}

fn tying() -> KitRunner {
    KitRunner::new(|_: &Call| Reply::Right)
}

async fn results_of(pool: &sqlx::SqlitePool, knowledge_id: i64) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM area_exam_results WHERE knowledge_id = ?")
        .bind(knowledge_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn confirm_trial_noted_records_the_exam_note_not_the_owner() {
    let pool = crate::testdb::fresh_pool().await;
    let id = trial_row(&pool, "coding", "x").await;
    assert!(
        crate::knowledge::confirm_trial_noted(&pool, id, "exam: gain 0.4 over 2 rounds")
            .await
            .unwrap()
    );
    assert!(
        !crate::knowledge::confirm_trial_noted(&pool, id, "again")
            .await
            .unwrap()
    ); // second call no-op
    let note: String = sqlx::query_scalar(
        "SELECT note FROM knowledge_events WHERE knowledge_id = ? ORDER BY id DESC LIMIT 1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(note, "exam: gain 0.4 over 2 rounds");
}

#[tokio::test]
async fn run_due_runs_only_for_the_in_flight_rows() {
    let (pool, rows) = setup_trial_rows(4).await; // 4 rows: 4th waits
    let runner = tying();
    let clock = AttemptClock::default();
    let at = std::time::Instant::now();
    let mut pairs = 0;
    for _ in 0..4 {
        // The attempt clock hands each row one attempt, so the ticks walk the in-flight rows.
        let report = run_due_live(&pool, &runner, &FakeExec::panicking(), Utc::now(), &|id| {
            clock.try_take(id, at)
        })
        .await
        .unwrap();
        pairs += report.pairs_run;
    }
    assert_eq!(pairs, 3 * EXAM_K);
    assert_eq!(results_of(&pool, rows[3]).await, 0);
}

#[tokio::test]
async fn a_row_that_is_not_due_is_skipped_and_a_due_row_runs() {
    let (pool, rows) = setup_trial_rows(2).await;
    let not_due = rows[0];
    let report = run_due_live(&pool, &tying(), &FakeExec::panicking(), Utc::now(), &|id| {
        id != not_due
    })
    .await
    .unwrap();
    assert_eq!(report.pairs_run, EXAM_K);
    assert_eq!(results_of(&pool, not_due).await, 0);
    assert_eq!(results_of(&pool, rows[1]).await, 2 * EXAM_K as i64);
}

#[tokio::test]
async fn run_due_with_no_exam_possible_changes_nothing() {
    let pool = crate::testdb::fresh_pool().await;
    let k = trial_row(&pool, "research", "Cite the source").await; // no probe set
    let runner = KitRunner::new(|_: &Call| -> Reply { panic!("no agent run was expected") });
    let report = run_due_live(&pool, &runner, &FakeExec::panicking(), Utc::now(), &|_| {
        true
    })
    .await
    .unwrap();
    assert_eq!(
        (report.pairs_run, report.promoted, report.expired),
        (0, 0, 0)
    );
    assert_eq!(row_state(&pool, k).await, ("active".to_string(), 1));
}

#[tokio::test]
async fn an_unavailable_exec_with_only_coding_tasks_waits_before_any_agent_run() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "coder", Some("coding"), "package").await;
    let k = trial_row(&pool, "coding", "Test first").await;
    seed_probe_set(&pool, "coding", k, 8, "coding").await;
    let runner = KitRunner::new(|_: &Call| -> Reply { panic!("no agent run was expected") });
    let out = run_pairs(
        &pool,
        &runner,
        &FakeExec::unavailable(),
        "coding",
        k,
        EXAM_K,
    )
    .await
    .unwrap();
    assert_eq!(out, PairBatchOutcome::Waiting);
    assert_eq!(results_of(&pool, k).await, 0);
}

#[test]
fn the_attempt_clock_allows_one_attempt_per_row_per_day() {
    let clock = AttemptClock::default();
    let t0 = std::time::Instant::now();
    let hours = |h: i64| std::time::Duration::from_secs(h as u64 * 3600);
    assert!(clock.try_take(7, t0));
    assert!(!clock.try_take(7, t0 + hours(EXAM_RETRY_MIN_HOURS - 1)));
    assert!(clock.try_take(8, t0), "another row is independent");
    assert!(clock.try_take(7, t0 + hours(EXAM_RETRY_MIN_HOURS)));
}

#[tokio::test]
async fn an_exam_expired_area_row_is_tombstoned_for_the_whole_area_through_chunk_02s_function() {
    let pool = crate::testdb::fresh_pool().await;
    let k = trial_row(&pool, "coding", "Name things well").await;
    // A seeded principle is an area row like any other: `source = 'seed'` is stored and tombstoned.
    sqlx::query("UPDATE knowledge SET source = ? WHERE id = ?")
        .bind(crate::area::SEED_SOURCE)
        .bind(k)
        .execute(&pool)
        .await
        .unwrap();
    crate::knowledge::expire_trial(
        &pool,
        k,
        &Utc::now().to_rfc3339(),
        "exam: no gain over 2 rounds",
    )
    .await
    .unwrap();
    let coding = crate::knowledge::Scope::Area("coding".into());
    let review = crate::knowledge::Scope::Area("review".into());
    assert!(
        crate::distill::tombstoned_in_scope(&pool, &coding, "Name things well")
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        crate::distill::tombstoned_in_scope(&pool, &review, "Name things well")
            .await
            .unwrap()
            .is_none()
    );
}
