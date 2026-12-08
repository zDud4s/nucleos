//! Calibration of the per-principle probe tasks by their mean baseline score (design D13, D14).

use super::kit::{
    Call, KitRunner, Reply, seed_aa_pair, seed_probe_set, seed_unadmitted_candidates, seed_v3_pair,
};
use super::*;

const AT: &str = "2026-12-01T00:00:00+00:00";

async fn setup(candidates: usize) -> (sqlx::SqlitePool, i64, Vec<i64>) {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "subject", Some("research"), "package").await;
    let k = trial_row(&pool, "research", "Cite the source").await;
    let ids = seed_unadmitted_candidates(&pool, "research", k, candidates).await;
    sqlx::query("UPDATE area_exam_task_sets SET status = 'calibrating'")
        .execute(&pool)
        .await
        .unwrap();
    (pool, k, ids)
}

/// Candidates below `admitted` score 2/5; the rest score nothing.
fn first_admitted(admitted: usize) -> KitRunner {
    KitRunner::new(move |c| {
        if c.task_index < admitted {
            Reply::Partial(2)
        } else {
            Reply::Wrong
        }
    })
}

async fn calibrate(pool: &sqlx::SqlitePool, runner: &dyn ExamRunner, k: i64) -> CalOutcome {
    run_calibration(pool, runner, &FakeExec::panicking(), "research", k)
        .await
        .unwrap()
}

async fn count(pool: &sqlx::SqlitePool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn rows(pool: &sqlx::SqlitePool) -> i64 {
    count(pool, "SELECT COUNT(*) FROM area_exam_calibration_runs").await
}

async fn status(pool: &sqlx::SqlitePool, k: i64) -> Option<SetStatus> {
    set_status(pool, k).await.unwrap()
}

async fn store_run(pool: &sqlx::SqlitePool, task: i64, score: f64) {
    sqlx::query(
        "INSERT INTO area_exam_calibration_runs (task_id, score, protocol_version, created_at)
         VALUES (?, ?, ?, ?)",
    )
    .bind(task)
    .bind(score)
    .bind(EXAM_PROTOCOL_VERSION)
    .bind(AT)
    .execute(pool)
    .await
    .unwrap();
}

/// Records the delivered prompts and hands every call to the kit.
struct Recording {
    inner: KitRunner,
    prompts: std::sync::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl ExamRunner for Recording {
    async fn run(
        &self,
        subject: &str,
        principle: Option<&Principle>,
        task_prompt: &str,
    ) -> Result<ExamOutput, String> {
        self.prompts.lock().unwrap().push(task_prompt.to_string());
        self.inner.run(subject, principle, task_prompt).await
    }
}

#[test]
fn admit_band_edges() {
    assert!(admit_by_mean(&[0.2, 0.4, 0.6]));
    assert!(admit_by_mean(&[0.0, 0.2, 0.25]));
    assert!(admit_by_mean(&[1.0, 0.8, 0.75]));
    assert!(!admit_by_mean(&[0.0, 0.2, 0.2]));
    assert!(!admit_by_mean(&[1.0, 1.0, 0.6]));
    assert!(!admit_by_mean(&[1.0, 1.0, 1.0]));
    assert!(!admit_by_mean(&[0.0, 0.0, 0.0]));
    assert!(!admit_by_mean(&[0.5, 0.5]));
}

#[test]
fn retire_band_edges() {
    assert!(retire_by_mean(&[0.05; 10]));
    assert!(retire_by_mean(&[0.95; 10]));
    assert!(!retire_by_mean(&[0.1; 10]));
    assert!(!retire_by_mean(&[0.9; 10]));
    assert!(!retire_by_mean(&[1.0; 9]));
}

#[tokio::test]
async fn run_calibration_runs_three_base_runs_per_candidate_through_the_exam_pipeline() {
    // The thirteenth candidate is a coding task that waits for a sandbox, so the call reports its
    // runs and decides nothing yet.
    let (pool, k, ids) = setup(13).await;
    sqlx::query("UPDATE area_exam_tasks SET kind = 'coding' WHERE id = ?")
        .bind(ids[12])
        .execute(&pool)
        .await
        .unwrap();
    let runner = Recording {
        inner: first_admitted(5),
        prompts: Default::default(),
    };

    let outcome = run_calibration(&pool, &runner, &FakeExec::unavailable(), "research", k)
        .await
        .unwrap();

    assert!(
        matches!(outcome, CalOutcome::Ran { runs: 36 }),
        "{outcome:?}"
    );
    let seen: Vec<Call> = runner.inner.seen();
    assert!(seen.iter().all(|c| c.principle.is_none()));
    assert_eq!(rows(&pool).await, 36);
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM area_exam_calibration_runs
             WHERE protocol_version = 3 AND runner = 'kit' AND context_hash != ''
               AND prompt_hash != '' AND checks_total = 5"
        )
        .await,
        36
    );
    assert!(
        runner
            .prompts
            .lock()
            .unwrap()
            .iter()
            .all(|p| p.contains(ANSWER_TOKEN))
    );
    assert_eq!(status(&pool, k).await, Some(SetStatus::Calibrating));
}

#[tokio::test]
async fn tasks_with_a_mean_in_band_are_admitted_and_the_rest_retired() {
    let (pool, k, ids) = setup(12).await;
    let runner = KitRunner::new(|c| match c.task_index {
        0..5 => Reply::Partial(2),
        5..8 => Reply::Right,
        _ => Reply::Wrong,
    });

    let outcome = calibrate(&pool, &runner, k).await;

    assert!(
        matches!(outcome, CalOutcome::Ready { admitted: 5 }),
        "{outcome:?}"
    );
    assert_eq!(rows(&pool).await, 36);
    assert_eq!(admitted_tasks(&pool, k).await.unwrap(), ids[..5].to_vec());
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM area_exam_tasks
             WHERE retired_reason = 'calibration_out_of_band' AND calibrated_at IS NULL"
        )
        .await,
        7
    );
    assert_eq!(status(&pool, k).await, Some(SetStatus::Ready));
}

#[tokio::test]
async fn exactly_four_admitted_is_ready_and_three_is_not() {
    let (pool, k, _) = setup(6).await;
    let outcome = calibrate(&pool, &first_admitted(4), k).await;
    assert!(
        matches!(outcome, CalOutcome::Ready { admitted: 4 }),
        "{outcome:?}"
    );
    assert_eq!(status(&pool, k).await, Some(SetStatus::Ready));

    let (pool, k, _) = setup(6).await;
    let outcome = calibrate(&pool, &first_admitted(3), k).await;
    assert!(
        matches!(outcome, CalOutcome::NoDiscriminating),
        "{outcome:?}"
    );
    assert_eq!(status(&pool, k).await, Some(SetStatus::NoDiscriminating));
}

#[tokio::test]
async fn fewer_than_four_admitted_ends_without_a_verdict() {
    let (pool, k, _) = setup(6).await;
    let notice = "SELECT notice_sent FROM area_exam_task_sets";
    assert_eq!(count(&pool, notice).await, 0);

    let outcome = calibrate(&pool, &first_admitted(3), k).await;

    assert!(
        matches!(outcome, CalOutcome::NoDiscriminating),
        "{outcome:?}"
    );
    assert_eq!(status(&pool, k).await, Some(SetStatus::NoDiscriminating));
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM area_exam_verdicts").await,
        0
    );
    let row: (String, i64) = sqlx::query_as("SELECT status, trial FROM knowledge WHERE id = ?")
        .bind(k)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(row, ("active".to_string(), 1));
    assert_eq!(count(&pool, notice).await, 1);

    let again = first_admitted(3);
    let outcome = calibrate(&pool, &again, k).await;
    assert!(matches!(outcome, CalOutcome::NotNeeded), "{outcome:?}");
    assert_eq!(again.calls(), 0);
    assert_eq!(count(&pool, notice).await, 1);
}

#[tokio::test]
async fn a_no_discriminating_principle_is_not_scheduled_again() {
    let (pool, k, _) = setup(4).await;
    calibrate(&pool, &first_admitted(0), k).await;
    assert_eq!(status(&pool, k).await, Some(SetStatus::NoDiscriminating));
    let runner = first_admitted(4);

    let outcome = calibrate(&pool, &runner, k).await;
    assert!(matches!(outcome, CalOutcome::NotNeeded), "{outcome:?}");
    let filtered = run_filter(&pool, &runner, "research", k).await.unwrap();
    assert!(matches!(filtered, FilterOutcome::NotNeeded), "{filtered:?}");
    let generated = ensure_task_set(&pool, &runner, "research", k)
        .await
        .unwrap();
    assert!(matches!(generated, GenOutcome::NotNeeded), "{generated:?}");
    assert_eq!(runner.calls(), 0);
}

#[tokio::test]
async fn a_mean_just_inside_the_band_is_admitted_with_graded_scores() {
    // The last candidate scores 0, 0, 1/5: a mean of 0.067, below the band.
    let (pool, k, ids) = setup(5).await;
    let runner = KitRunner::new(|c| match (c.task_index, c.nth_for_task) {
        (0..4, _) => Reply::Partial(1),
        (_, 1) => Reply::Partial(1),
        _ => Reply::Wrong,
    });

    let outcome = calibrate(&pool, &runner, k).await;

    assert!(
        matches!(outcome, CalOutcome::Ready { admitted: 4 }),
        "{outcome:?}"
    );
    assert_eq!(admitted_tasks(&pool, k).await.unwrap(), ids[..4].to_vec());
}

#[tokio::test]
async fn run_calibration_resumes_a_partial_candidate() {
    let (pool, k, ids) = setup(4).await;
    for _ in 0..3 {
        store_run(&pool, ids[0], 0.4).await;
    }
    store_run(&pool, ids[1], 0.4).await;
    let runner = first_admitted(4);

    calibrate(&pool, &runner, k).await;

    // Nothing for the first, two for the second, three for each of the others.
    assert_eq!(runner.calls(), 8);
    assert_eq!(rows(&pool).await, 12);
}

#[tokio::test]
async fn coding_tasks_wait_without_an_armed_sandbox() {
    let (pool, k, _) = setup(4).await;
    sqlx::query("UPDATE area_exam_tasks SET kind = 'coding'")
        .execute(&pool)
        .await
        .unwrap();
    let runner = first_admitted(4);

    let outcome = run_calibration(&pool, &runner, &FakeExec::unavailable(), "research", k)
        .await
        .unwrap();

    assert!(matches!(outcome, CalOutcome::NotNeeded), "{outcome:?}");
    assert_eq!(runner.calls(), 0);
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM area_exam_tasks
             WHERE calibrated_at IS NULL AND retired_at IS NULL"
        )
        .await,
        4
    );
    assert_eq!(status(&pool, k).await, Some(SetStatus::Calibrating));
}

#[tokio::test]
async fn an_infra_failure_stops_without_a_row() {
    let (pool, k, _) = setup(4).await;
    let runner = KitRunner::new(|c| {
        if c.n == 3 {
            Reply::Infra("down".to_string())
        } else {
            Reply::Partial(2)
        }
    });

    let outcome = calibrate(&pool, &runner, k).await;

    assert!(matches!(outcome, CalOutcome::Infra(_)), "{outcome:?}");
    assert_eq!(runner.calls(), 3);
    assert_eq!(rows(&pool).await, 2);
    assert_eq!(status(&pool, k).await, Some(SetStatus::Calibrating));
}

#[tokio::test]
async fn calibration_ignores_tasks_of_an_older_principle_text() {
    let (pool, k, _) = setup(4).await;
    sqlx::query("UPDATE knowledge SET body = 'a new text' WHERE id = ?")
        .bind(k)
        .execute(&pool)
        .await
        .unwrap();
    let runner = first_admitted(4);

    let outcome = calibrate(&pool, &runner, k).await;

    assert!(matches!(outcome, CalOutcome::NotNeeded), "{outcome:?}");
    assert_eq!(runner.calls(), 0);
}

#[tokio::test]
async fn admitted_tasks_returns_only_admitted_unretired_current_hash_tasks() {
    let pool = crate::testdb::fresh_pool().await;
    let k = trial_row(&pool, "research", "Cite the source").await;
    let old = seed_probe_set(&pool, "research", k, 2, "research").await;
    sqlx::query("UPDATE knowledge SET body = 'a new text' WHERE id = ?")
        .bind(k)
        .execute(&pool)
        .await
        .unwrap();
    let current = seed_probe_set(&pool, "research", k, 3, "research").await;
    retire_task(&pool, current[1], "calibration_drift")
        .await
        .unwrap();
    sqlx::query("UPDATE area_exam_tasks SET calibrated_at = NULL WHERE id = ?")
        .bind(current[2])
        .execute(&pool)
        .await
        .unwrap();

    let admitted = admitted_tasks(&pool, k).await.unwrap();

    assert_eq!(admitted, vec![current[0]]);
    assert!(!admitted.contains(&old[0]));
}

/// One admitted task with three calibration runs of `score`.
async fn baseline(score: f64) -> (sqlx::SqlitePool, i64, i64) {
    let pool = crate::testdb::fresh_pool().await;
    let k = trial_row(&pool, "research", "Cite the source").await;
    let task = seed_probe_set(&pool, "research", k, 1, "research").await[0];
    for _ in 0..3 {
        store_run(&pool, task, score).await;
    }
    (pool, k, task)
}

/// `n` real pairs on `task`, each with a `without` row of `score`.
async fn real_runs(pool: &sqlx::SqlitePool, k: i64, task: i64, n: i64, score: f64) {
    for seq in 1..=n {
        seed_v3_pair(pool, k, seq, PairOrder::WithFirst, "research", 0.0, score).await;
    }
    sqlx::query("UPDATE area_exam_results SET task_id = ?")
        .bind(task)
        .execute(pool)
        .await
        .unwrap();
}

async fn retired(pool: &sqlx::SqlitePool) -> usize {
    retire_by_calibration(pool, "research").await.unwrap()
}

#[tokio::test]
async fn retire_by_calibration_uses_every_baseline_run() {
    let (pool, k, task) = baseline(1.0).await;
    real_runs(&pool, k, task, 7, 1.0).await;
    assert_eq!(retired(&pool).await, 1);
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM area_exam_tasks WHERE retired_reason = 'calibration_drift'"
        )
        .await,
        1
    );

    let (pool, k, task) = baseline(0.4).await;
    real_runs(&pool, k, task, 7, 0.4).await;
    assert_eq!(retired(&pool).await, 0);

    let (pool, k, task) = baseline(1.0).await;
    real_runs(&pool, k, task, 6, 1.0).await;
    assert_eq!(retired(&pool).await, 0);

    let (pool, k, task) = baseline(0.9).await;
    real_runs(&pool, k, task, 7, 0.9).await;
    assert_eq!(retired(&pool).await, 0);
}

#[tokio::test]
async fn retire_by_calibration_counts_aa_arms() {
    // Three calibration runs, then A/A pairs of two arms each: nine runs, then eleven.
    let (pool, _, task) = baseline(1.0).await;
    for seq in 1..=3 {
        seed_aa_pair(&pool, "research", seq, task, 1.0, 1.0, "kit", "kit-model").await;
    }
    assert_eq!(retired(&pool).await, 0);
    seed_aa_pair(&pool, "research", 4, task, 1.0, 1.0, "kit", "kit-model").await;
    assert_eq!(retired(&pool).await, 1);
}

#[tokio::test]
async fn invalid_baseline_runs_are_not_counted() {
    let (pool, k, task) = baseline(1.0).await;
    real_runs(&pool, k, task, 7, 1.0).await;
    sqlx::query(
        "UPDATE area_exam_results SET invalidated_at = '2026-12-01', invalidated_reason = 'x'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(retired(&pool).await, 0);
}
