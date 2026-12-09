//! The A/A check (design D5): its pairs, its verdict per engine and the log of verdict changes.

use super::kit::{Call, KitRunner, Reply, seed_aa_pair, seed_probe_set, seed_v3_pair};
use super::*;

/// A research area with a subject and one principle with `n` admitted research tasks.
async fn setup(n: usize) -> (sqlx::SqlitePool, i64, Vec<i64>) {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "subject", Some("research"), "package").await;
    let k = trial_row(&pool, "research", "Cite the source").await;
    let tasks = seed_probe_set(&pool, "research", k, n, "research").await;
    (pool, k, tasks)
}

fn tying() -> KitRunner {
    KitRunner::new(|_: &Call| Reply::Right)
}

async fn count(pool: &sqlx::SqlitePool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn run(pool: &sqlx::SqlitePool, runner: &KitRunner, pairs: usize) -> usize {
    run_aa_pairs(pool, runner, &FakeExec::panicking(), "research", pairs)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_aa_pair_writes_two_rows_to_the_aa_table_only() {
    let (pool, _, _) = setup(8).await;
    let runner = tying();
    assert_eq!(run(&pool, &runner, 3).await, 3);
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM area_exam_aa_runs").await,
        6
    );
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM area_exam_results").await,
        0
    );
    assert!(runner.seen().iter().all(|c| c.principle.is_none()));
    let pairs: Vec<(i64, i64, i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT COUNT(*), COUNT(DISTINCT task_id), COUNT(DISTINCT seed),
                COUNT(DISTINCT context_hash), MIN(checks_total), MIN(protocol_version)
         FROM area_exam_aa_runs GROUP BY pair_seq ORDER BY pair_seq",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(pairs, vec![(2, 1, 1, 1, 5, EXAM_PROTOCOL_VERSION); 3]);
}

#[tokio::test]
async fn aa_run_order_matches_the_seed() {
    let (pool, _, _) = setup(8).await;
    assert_eq!(run(&pool, &tying(), 6).await, 6);
    let rows: Vec<(i64, i64, i64)> =
        sqlx::query_as("SELECT arm_pos, run_order, seed FROM area_exam_aa_runs")
            .fetch_all(&pool)
            .await
            .unwrap();
    for (arm_pos, run_order, seed) in rows {
        let a_first = pair_order(seed as u64) == PairOrder::WithFirst;
        assert_eq!(run_order == arm_pos, a_first);
    }
}

#[tokio::test]
async fn aa_pairs_respect_the_reuse_cap_and_stop_when_the_bank_is_exhausted() {
    let (pool, _, _) = setup(4).await;
    assert_eq!(run(&pool, &tying(), 100).await, 60);

    let (pool, _, _) = setup(2).await;
    let other = trial_row(&pool, "research", "Test first").await;
    seed_probe_set(&pool, "research", other, 2, "coding").await;
    let ran = run_aa_pairs(&pool, &tying(), &FakeExec::unavailable(), "research", 100)
        .await
        .unwrap();
    assert_eq!(ran, 30);
}

#[tokio::test]
async fn aa_pairs_use_the_probe_tasks_of_ready_sets_only() {
    let (pool, _, tasks) = setup(4).await;
    let other = trial_row(&pool, "research", "Not ready").await;
    seed_probe_set(&pool, "research", other, 4, "research").await;
    sqlx::query("UPDATE area_exam_task_sets SET status = 'calibrating' WHERE knowledge_id = ?")
        .bind(other)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(run(&pool, &tying(), 12).await, 12);
    let used: Vec<i64> = sqlx::query_scalar("SELECT DISTINCT task_id FROM area_exam_aa_runs")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(used.iter().all(|id| tasks.contains(id)));
}

#[tokio::test]
async fn an_aa_infra_failure_discards_the_pair() {
    let (pool, _, _) = setup(4).await;
    let runner = KitRunner::new(|c: &Call| {
        if c.n == 2 {
            Reply::Infra("the run broke".into())
        } else {
            Reply::Right
        }
    });
    assert_eq!(run(&pool, &runner, 3).await, 0);
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM area_exam_aa_runs").await,
        0
    );
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM area_exam_infra_failures").await,
        0
    );
}

#[tokio::test]
async fn aa_pairs_skip_coding_when_the_sandbox_is_unavailable() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "coder", Some("coding"), "package").await;
    let k = trial_row(&pool, "coding", "Test first").await;
    seed_probe_set(&pool, "coding", k, 4, "coding").await;
    let runner = KitRunner::new(|_: &Call| -> Reply { panic!("no agent run was expected") });
    let ran = run_aa_pairs(&pool, &runner, &FakeExec::unavailable(), "coding", 5)
        .await
        .unwrap();
    assert_eq!(ran, 0);
}

/// `pairs` discordant pairs numbered from `from`, `first_wins` of them won by the first run.
async fn seed_discordant(pool: &sqlx::SqlitePool, from: i64, pairs: i64, first_wins: i64) {
    for i in 0..pairs {
        let (a, b) = if i < first_wins {
            (0.6, 0.4)
        } else {
            (0.4, 0.6)
        };
        seed_aa_pair(pool, "research", from + i, 1, a, b, "kit", "kit-model").await;
    }
}

async fn status(pool: &sqlx::SqlitePool) -> AaVerdict {
    aa_status(pool, "research", "kit", "kit-model")
        .await
        .unwrap()
}

#[tokio::test]
async fn aa_status_counts_first_run_wins_among_discordant_pairs() {
    let pool = crate::testdb::fresh_pool().await;
    seed_discordant(&pool, 1, 29, 15).await;
    assert_eq!(status(&pool).await, AaVerdict::Insufficient);
    seed_discordant(&pool, 30, 1, 0).await;
    assert_eq!(status(&pool).await, AaVerdict::Pass);
    for seq in 31..=40 {
        seed_aa_pair(&pool, "research", seq, 1, 0.6, 0.6, "kit", "kit-model").await;
    }
    assert_eq!(status(&pool).await, AaVerdict::Pass);

    let pool = crate::testdb::fresh_pool().await;
    seed_discordant(&pool, 1, 30, 26).await;
    assert_eq!(status(&pool).await, AaVerdict::Fail);
    sqlx::query("UPDATE area_exam_aa_runs SET invalidated_at = 't' WHERE pair_seq = 1")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(status(&pool).await, AaVerdict::Insufficient);
}

#[tokio::test]
async fn aa_status_is_reevaluated_for_a_new_model() {
    let pool = crate::testdb::fresh_pool().await;
    seed_discordant(&pool, 1, 30, 15).await;
    assert_eq!(status(&pool).await, AaVerdict::Pass);
    let other = aa_status(&pool, "research", "kit", "kit-model-2")
        .await
        .unwrap();
    assert_eq!(other, AaVerdict::Insufficient);
}

#[tokio::test]
async fn current_engine_is_the_newest_valid_row_of_the_area() {
    let (pool, k, _) = setup(4).await;
    assert_eq!(current_engine(&pool, "research").await.unwrap(), None);
    seed_aa_pair(&pool, "research", 1, 1, 1.0, 0.0, "kit", "old-model").await;
    seed_v3_pair(&pool, k, 1, PairOrder::WithFirst, "research", 1.0, 0.0).await;
    sqlx::query("UPDATE area_exam_results SET created_at = '2026-12-02T00:00:00+00:00'")
        .execute(&pool)
        .await
        .unwrap();
    let engine = |model: &str| Some(("kit".to_string(), model.to_string()));
    assert_eq!(
        current_engine(&pool, "research").await.unwrap(),
        engine("kit-model")
    );
    assert_eq!(current_engine(&pool, "coding").await.unwrap(), None);
    seed_aa_pair(&pool, "research", 2, 1, 1.0, 0.0, "kit", "new-model").await;
    sqlx::query(
        "UPDATE area_exam_aa_runs SET created_at = '2026-12-03T00:00:00+00:00'
         WHERE pair_seq = 2",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        current_engine(&pool, "research").await.unwrap(),
        engine("new-model")
    );
}

#[tokio::test]
async fn aa_checks_log_each_verdict_change_once() {
    let pool = crate::testdb::fresh_pool().await;
    let record = || record_aa_check(&pool, "research");
    seed_discordant(&pool, 1, 29, 15).await;
    assert!(!record().await.unwrap());
    seed_discordant(&pool, 30, 1, 0).await;
    assert!(record().await.unwrap());
    assert!(!record().await.unwrap());
    seed_discordant(&pool, 31, 40, 40).await;
    assert!(record().await.unwrap());
    let rows: Vec<(String, i64, i64, i64)> = sqlx::query_as(
        "SELECT verdict, discordant, first_wins, ties FROM area_exam_aa_checks ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![("pass".into(), 30, 15, 0), ("fail".into(), 70, 55, 0)]
    );
}
