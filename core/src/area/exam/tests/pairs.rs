//! The pair loop over probe tasks and the SPRT verdict `run_due` draws from it.

use super::kit::{Call, KitRunner, Reply, seed_aa_pass, seed_probe_set};
use super::*;

async fn setup_pair_area(n: usize) -> (sqlx::SqlitePool, i64, Vec<i64>) {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "subject", Some("research"), "package").await;
    let k = trial_row(&pool, "research", "Cite the source").await;
    let tasks = seed_probe_set(&pool, "research", k, n, "research").await;
    seed_aa_pass(&pool, "research").await;
    (pool, k, tasks)
}

fn winning() -> KitRunner {
    KitRunner::new(|c: &Call| {
        if c.principle.is_some() {
            Reply::Right
        } else {
            Reply::Wrong
        }
    })
}

fn tying() -> KitRunner {
    KitRunner::new(|_: &Call| Reply::Right)
}

async fn pairs(
    pool: &sqlx::SqlitePool,
    runner: &KitRunner,
    k: i64,
    batch: usize,
) -> PairBatchOutcome {
    run_pairs(pool, runner, &FakeExec::panicking(), "research", k, batch)
        .await
        .unwrap()
}

async fn count(pool: &sqlx::SqlitePool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

const ROWS: &str = "SELECT COUNT(*) FROM area_exam_results";

#[tokio::test]
async fn a_pair_writes_two_rows_sharing_task_seed_and_context() {
    let (pool, k, _) = setup_pair_area(4).await;
    let out = pairs(&pool, &winning(), k, 2).await;
    assert_eq!(out, PairBatchOutcome::Ran { pairs: 2 });
    assert_eq!(count(&pool, ROWS).await, 4);
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM (SELECT round FROM area_exam_results GROUP BY round
              HAVING COUNT(DISTINCT task_id) = 1 AND COUNT(DISTINCT context_hash) = 1
                 AND COUNT(DISTINCT seed) = 1 AND SUM(arm_pos) = 3
                 AND MIN(checks_total) = 5
                 AND SUM(condition = 'with' AND score = 1.0) = 1
                 AND SUM(condition = 'without' AND score = 0.0) = 1)",
        )
        .await,
        2
    );
}

#[tokio::test]
async fn scores_are_the_share_of_checks_passed() {
    let (pool, k, _) = setup_pair_area(4).await;
    let runner =
        KitRunner::new(|c: &Call| Reply::Partial(if c.principle.is_some() { 3 } else { 1 }));
    pairs(&pool, &runner, k, 1).await;
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM area_exam_results
              WHERE (condition = 'with' AND ABS(score - 0.6) < 1e-9)
                 OR (condition = 'without' AND ABS(score - 0.2) < 1e-9)",
        )
        .await,
        2
    );
}

#[tokio::test]
async fn no_task_passes_the_reuse_cap() {
    let (pool, k, _) = setup_pair_area(20).await;
    let out = pairs(&pool, &tying(), k, 70).await;
    assert_eq!(out, PairBatchOutcome::Ran { pairs: 60 });
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM (SELECT task_id FROM area_exam_results GROUP BY task_id
              HAVING COUNT(DISTINCT round) > 3)",
        )
        .await,
        0
    );
}

#[tokio::test]
async fn exhaustion_leaves_the_row_waiting_without_a_verdict() {
    let (pool, k, _) = setup_pair_area(2).await;
    // Ten admitted tasks give a reuse cap of 6, but the eight coding ones cannot run here, so the
    // two usable tasks run out after 12 pairs, well before the SPRT cap.
    seed_probe_set(&pool, "research", k, 8, "coding").await;
    let exec = FakeExec::unavailable();
    let first = run_pairs(&pool, &tying(), &exec, "research", k, 200)
        .await
        .unwrap();
    assert_eq!(first, PairBatchOutcome::Ran { pairs: 12 });
    let next = run_pairs(&pool, &tying(), &exec, "research", k, 1)
        .await
        .unwrap();
    assert_eq!(next, PairBatchOutcome::Exhausted);
    assert_eq!(row_status(&pool, k).await, "active");
}

#[tokio::test]
async fn an_infra_failure_records_no_result_row() {
    let (pool, k, _) = setup_pair_area(4).await;
    let runner = KitRunner::new(|c: &Call| {
        if c.n == 2 {
            Reply::Infra("boom".to_string())
        } else {
            Reply::Right
        }
    });
    let out = pairs(&pool, &runner, k, 1).await;
    assert!(matches!(out, PairBatchOutcome::Infra(_)), "{out:?}");
    assert_eq!(count(&pool, ROWS).await, 0);
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM area_exam_infra_failures").await,
        1
    );
}

#[tokio::test]
async fn the_batch_stops_when_the_sprt_decides() {
    let (pool, k, _) = setup_pair_area(20).await;
    assert_eq!(
        pairs(&pool, &winning(), k, 20).await,
        PairBatchOutcome::Ran { pairs: 7 }
    );
}

#[tokio::test]
async fn run_due_promotes_a_winner_only_with_effects_active() {
    let (pool, k, _) = setup_pair_area(20).await;
    let runner = winning();
    let exec = FakeExec::panicking();
    let now = chrono::Utc::now();
    for _ in 0..4 {
        run_due_with_promotion(
            &pool,
            &runner,
            &exec,
            now,
            &|_| true,
            ExamPromotion::Suspended,
        )
        .await
        .unwrap();
    }
    assert_eq!(row_state(&pool, k).await.1, 1);
    assert_eq!(count(&pool, ROWS).await, 14, "a decided row is not re-run");

    let report = run_due_live(&pool, &runner, &exec, now, &|_| true)
        .await
        .unwrap();
    assert_eq!(report.promoted, 1);
    assert_eq!(row_state(&pool, k).await.1, 0);
    assert_eq!(count(&pool, ROWS).await, 14);
}

async fn execute(pool: &sqlx::SqlitePool, sql: &'static str) {
    sqlx::query(sql).execute(pool).await.unwrap();
}

#[tokio::test]
async fn equal_partial_scores_are_a_tie() {
    let (pool, k, _) = setup_pair_area(20).await;
    pairs(&pool, &KitRunner::new(|_: &Call| Reply::Partial(2)), k, 10).await;
    assert_eq!(
        pair_outcomes(&pool, k).await.unwrap(),
        vec![PairOutcome::Tie; 10]
    );
}

#[tokio::test]
async fn only_the_second_arm_is_pinned() {
    let (pool, k, _) = setup_pair_area(20).await;
    let runner = tying();
    pairs(&pool, &runner, k, 3).await;
    let pinned: Vec<bool> = runner.seen().iter().map(|c| c.pinned).collect();
    assert_eq!(pinned, [false, true, false, true, false, true]);
}

#[tokio::test]
async fn order_follows_the_seed_and_is_mixed() {
    let (pool, k, _) = setup_pair_area(20).await;
    pairs(&pool, &tying(), k, 40).await;
    let rows: Vec<(i64, String)> =
        sqlx::query_as("SELECT seed, pair_order FROM area_exam_results WHERE arm_pos = 1")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(rows.len(), 40);
    for (seed, order) in &rows {
        assert_eq!(order, pair_order(*seed as u64).as_str());
    }
    let with_first = rows
        .iter()
        .filter(|(_, o)| o == PairOrder::WithFirst.as_str())
        .count();
    assert!((8..=32).contains(&with_first), "{with_first}");
}

#[tokio::test]
async fn the_cap_follows_the_admitted_count() {
    let (pool, k, _) = setup_pair_area(5).await;
    assert_eq!(
        pairs(&pool, &tying(), k, 70).await,
        PairBatchOutcome::Ran { pairs: 60 }
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM (SELECT task_id FROM area_exam_results GROUP BY task_id
              HAVING COUNT(DISTINCT round) = 12)",
        )
        .await,
        5
    );
}

#[tokio::test]
async fn unadmitted_and_retired_tasks_are_never_drawn() {
    let (pool, k, tasks) = setup_pair_area(3).await;
    sqlx::query("UPDATE area_exam_tasks SET calibrated_at = NULL WHERE id = ?")
        .bind(tasks[0])
        .execute(&pool)
        .await
        .unwrap();
    retire_task(&pool, tasks[1], "test").await.unwrap();
    pairs(&pool, &tying(), k, 4).await;
    let used: Vec<i64> = sqlx::query_scalar("SELECT DISTINCT task_id FROM area_exam_results")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(used, [tasks[2]]);
}

#[tokio::test]
async fn a_set_that_is_not_ready_means_waiting() {
    let (pool, k, _) = setup_pair_area(4).await;
    let runner = tying();
    for status in [
        "generated",
        "calibrating",
        "no_discriminating",
        "filtered_out",
    ] {
        sqlx::query("UPDATE area_exam_task_sets SET status = ?")
            .bind(status)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(pairs(&pool, &runner, k, 1).await, PairBatchOutcome::Waiting);
    }
    execute(&pool, "DELETE FROM area_exam_task_sets").await;
    assert_eq!(pairs(&pool, &runner, k, 1).await, PairBatchOutcome::Waiting);
    assert_eq!(runner.calls(), 0);
}

#[tokio::test]
async fn pairs_of_an_older_principle_text_do_not_count() {
    let (pool, k, _) = setup_pair_area(4).await;
    pairs(&pool, &winning(), k, 2).await;
    execute(&pool, "UPDATE knowledge SET body = 'another body'").await;
    seed_probe_set(&pool, "research", k, 4, "research").await;
    assert!(pair_outcomes(&pool, k).await.unwrap().is_empty());
    pairs(&pool, &winning(), k, 1).await;
    assert_eq!(pair_outcomes(&pool, k).await.unwrap().len(), 1);
    assert_eq!(
        count(&pool, "SELECT MAX(pair_seq) FROM area_exam_results").await,
        3
    );
}

#[tokio::test]
async fn pair_seq_continues_after_a_resume() {
    let (pool, k, _) = setup_pair_area(4).await;
    pairs(&pool, &tying(), k, 2).await;
    pairs(&pool, &tying(), k, 2).await;
    let seqs: Vec<i64> =
        sqlx::query_scalar("SELECT DISTINCT pair_seq FROM area_exam_results ORDER BY pair_seq")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(seqs, [1, 2, 3, 4]);
}

#[tokio::test]
async fn a_wrong_or_empty_answer_scores_zero_without_an_infra_failure() {
    let (pool, k, _) = setup_pair_area(4).await;
    let runner = KitRunner::new(|c: &Call| {
        if c.principle.is_some() {
            Reply::Wrong
        } else {
            Reply::Empty
        }
    });
    pairs(&pool, &runner, k, 1).await;
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM area_exam_results WHERE score = 0.0 AND checks_passed = 0",
        )
        .await,
        2
    );
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM area_exam_infra_failures").await,
        0
    );
}

#[tokio::test]
async fn a_context_hash_mismatch_discards_the_pair() {
    let (pool, k, _) = setup_pair_area(4).await;
    let runner = KitRunner::new(|c: &Call| {
        if c.n == 2 {
            Reply::SkewedContext
        } else {
            Reply::Right
        }
    });
    let out = pairs(&pool, &runner, k, 1).await;
    assert!(matches!(out, PairBatchOutcome::Infra(_)), "{out:?}");
    assert_eq!(count(&pool, ROWS).await, 0);
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM area_exam_infra_failures
              WHERE condition = 'pair' AND reason LIKE '%context%'",
        )
        .await,
        1
    );
}

#[tokio::test]
async fn a_task_with_unusable_checks_is_retired_as_broken() {
    let (pool, k, _) = setup_pair_area(1).await;
    execute(&pool, "UPDATE area_exam_tasks SET checks = '[]'").await;
    let out = pairs(&pool, &tying(), k, 1).await;
    assert!(matches!(out, PairBatchOutcome::Infra(_)), "{out:?}");
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM area_exam_tasks
              WHERE retired_at IS NOT NULL AND retired_reason = 'broken_checks'",
        )
        .await,
        1
    );
}

#[tokio::test]
async fn an_unavailable_sandbox_skips_only_the_coding_tasks() {
    let (pool, k, research) = setup_pair_area(1).await;
    seed_probe_set(&pool, "research", k, 1, "coding").await;
    run_pairs(&pool, &tying(), &FakeExec::unavailable(), "research", k, 3)
        .await
        .unwrap();
    let used: Vec<i64> = sqlx::query_scalar("SELECT DISTINCT task_id FROM area_exam_results")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(used, research);
}

async fn tick(pool: &sqlx::SqlitePool, runner: &KitRunner, exec: &FakeExec) -> ExamReport {
    run_due_live(pool, runner, exec, chrono::Utc::now(), &|_| true)
        .await
        .unwrap()
}

#[tokio::test]
async fn run_due_expires_a_loser() {
    let (pool, k, _) = setup_pair_area(20).await;
    let runner = KitRunner::new(|c: &Call| {
        if c.principle.is_some() {
            Reply::Wrong
        } else {
            Reply::Right
        }
    });
    let mut expired = 0;
    for _ in 0..8 {
        expired += tick(&pool, &runner, &FakeExec::panicking()).await.expired;
    }
    assert_eq!(expired, 1);
    assert_ne!(row_status(&pool, k).await, "active");
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM area_exam_verdicts WHERE applied = 1"
        )
        .await,
        1
    );
    let note: String = sqlx::query_scalar(
        "SELECT note FROM knowledge_events WHERE knowledge_id = ? AND to_status = 'expired'",
    )
    .bind(k)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(note.starts_with("exam: "), "{note}");
}

#[tokio::test]
async fn the_sixtieth_tied_pair_expires_as_inconclusive_with_one_tie_notice() {
    let (pool, k, _) = setup_pair_area(20).await;
    let runner = tying();
    let (mut inconclusive, mut notices) = (0, 0);
    for _ in 0..70 {
        let report = tick(&pool, &runner, &FakeExec::panicking()).await;
        inconclusive += report.inconclusive;
        notices += report.notices.len();
    }
    assert_eq!((inconclusive, notices), (1, 1));
    assert_eq!(count(&pool, ROWS).await, 120);
    assert_ne!(row_status(&pool, k).await, "active");
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM knowledge_events WHERE note LIKE '%inconclusive%'",
        )
        .await,
        1
    );
}

#[tokio::test]
async fn a_tie_rate_above_half_notifies_without_extending_the_cap() {
    let (pool, k, _) = setup_pair_area(20).await;
    // 35 ties and 25 discordant pairs, mixed win, win, loss so that neither SPRT boundary is
    // crossed (a strict one-to-one alternation drifts down and expires early).
    let runner = KitRunner::new(|c: &Call| {
        let pair = (c.n - 1) / 2;
        // The place of this pair among the discordant ones: the last 5 of every 12.
        let discordant = (pair % 12).checked_sub(7).map(|i| (pair / 12) * 5 + i);
        let right = discordant.is_none_or(|d| c.principle.is_some() == (d % 3 != 2));
        if right { Reply::Right } else { Reply::Wrong }
    });
    assert_eq!(
        pairs(&pool, &runner, k, 70).await,
        PairBatchOutcome::Ran { pairs: 60 }
    );
    let report = tick(&pool, &runner, &FakeExec::panicking()).await;
    assert_eq!((report.inconclusive, report.notices.len()), (1, 1));
    assert_eq!(count(&pool, ROWS).await, 120);
}

#[tokio::test]
async fn a_tick_runs_one_unit() {
    let (pool, _, _) = setup_pair_area(20).await;
    let second = trial_row(&pool, "research", "Name the date").await;
    seed_probe_set(&pool, "research", second, 20, "research").await;
    let runner = tying();
    tick(&pool, &runner, &FakeExec::panicking()).await;
    assert_eq!(runner.calls(), 2 * EXAM_K);
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(DISTINCT knowledge_id) FROM area_exam_results"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn run_due_raises_the_needs_tasks_decision_once() {
    let (pool, k, _) = setup_pair_area(2).await;
    seed_probe_set(&pool, "research", k, 8, "coding").await;
    let runner = tying();
    let mut notices = Vec::new();
    for _ in 0..20 {
        notices.extend(tick(&pool, &runner, &FakeExec::unavailable()).await.notices);
    }
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("needs more exam tasks"));
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM decisions
              WHERE status = 'open' AND question LIKE '%needs more exam tasks%'",
        )
        .await,
        1
    );
    assert_eq!(row_state(&pool, k).await, ("active".to_string(), 1));
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM area_exam_verdicts").await,
        0
    );
}
