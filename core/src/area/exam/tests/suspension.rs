//! The promotion switch: a suspended exam keeps its evidence but never changes a row's status.

use super::verdicts::setup_n_trial_rows_with_tasks;
use super::*;

/// Two winning rounds for `row`, one round per call, through the explicit switch.
async fn run_two_winning_rounds(
    pool: &sqlx::SqlitePool,
    row: i64,
    promotion: ExamPromotion,
) -> ExamReport {
    let runner = ScriptedRunner::correct_only_with_principle_of(&[row]);
    let now = Utc.with_ymd_and_hms(2026, 11, 30, 0, 0, 0).unwrap();
    let mut last = ExamReport::default();
    for _ in 0..2 {
        last = run_due_with_promotion(
            pool,
            &runner,
            &FakeExec::panicking(),
            now,
            &|_| true,
            promotion,
        )
        .await
        .unwrap();
    }
    last
}

async fn result_count(pool: &sqlx::SqlitePool, id: i64) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM area_exam_results WHERE knowledge_id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn exam_events(pool: &sqlx::SqlitePool, id: i64) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM knowledge_events WHERE knowledge_id = ? AND note LIKE 'exam:%'",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[test]
fn the_exam_is_suspended_by_default() {
    // Production reads the environment; only assert the default when nobody switched it on.
    if std::env::var(EXAM_PROMOTION_ENV).is_err() {
        assert_eq!(exam_promotion(), ExamPromotion::Suspended);
    }
}

#[tokio::test]
async fn suspended_keeps_a_winning_row_on_trial_and_keeps_its_results() {
    let (pool, rows) = setup_n_trial_rows_with_tasks(1, 10).await;
    let id = rows[0];
    let report = run_two_winning_rounds(&pool, id, ExamPromotion::Suspended).await;
    assert_eq!(report.promoted, 0);
    assert_eq!(report.expired, 0);
    assert_eq!(row_state(&pool, id).await, ("active".to_string(), 1));
    assert_eq!(result_count(&pool, id).await, 2 * 2 * EXAM_K as i64);
    assert_eq!(exam_events(&pool, id).await, 0);
    // The verdict is still computable from the kept evidence.
    assert_eq!(
        decide(&round_gains(&pool, id).await.unwrap()),
        Decision::Promote
    );
}

#[tokio::test]
async fn suspended_does_not_expire_a_row_that_never_gains() {
    let (pool, rows) = setup_n_trial_rows_with_tasks(1, 10).await;
    let id = rows[0];
    let runner = ScriptedRunner::correct_only_with_principle_of(&[]);
    for _ in 0..4 {
        run_due_with_promotion(
            &pool,
            &runner,
            &FakeExec::panicking(),
            Utc::now(),
            &|_| true,
            ExamPromotion::Suspended,
        )
        .await
        .unwrap();
    }
    assert_eq!(row_state(&pool, id).await, ("active".to_string(), 1));
}

#[tokio::test]
async fn active_promotes_a_winning_row_as_before() {
    let (pool, rows) = setup_n_trial_rows_with_tasks(1, 10).await;
    let id = rows[0];
    let report = run_two_winning_rounds(&pool, id, ExamPromotion::Active).await;
    assert_eq!(report.promoted, 1);
    assert_eq!(row_state(&pool, id).await, ("active".to_string(), 0));
    assert_eq!(exam_events(&pool, id).await, 1);
}

/// Runs the backfill statement of migration 0362 again over the current rows.
async fn run_backfill(pool: &sqlx::SqlitePool) {
    let sql = include_str!("../../../../migrations/0362_knowledge_revalidation.sql");
    let update = sql
        .split(';')
        .find(|s| s.contains("UPDATE knowledge"))
        .expect("the migration has the backfill");
    sqlx::query(update).execute(pool).await.unwrap();
}

async fn revalidation(pool: &sqlx::SqlitePool, id: i64) -> Option<String> {
    sqlx::query_scalar("SELECT revalidation FROM knowledge WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn backfill_marks_an_exam_promoted_row_and_not_an_owner_confirmed_one() {
    let pool = crate::testdb::fresh_pool().await;
    let exam = trial_row(&pool, "research", "Promoted by the exam").await;
    let owner = trial_row(&pool, "research", "Confirmed by the owner").await;
    let trial = trial_row(&pool, "research", "Still on trial").await;
    assert!(
        crate::knowledge::confirm_trial_noted(&pool, exam, "exam: gain 0.40 over 2 rounds")
            .await
            .unwrap()
    );
    // A representative other path: the owner's confirmation is not gated by the switch.
    assert!(crate::knowledge::confirm_trial(&pool, owner).await.unwrap());

    run_backfill(&pool).await;

    assert_eq!(
        revalidation(&pool, exam).await.as_deref(),
        Some("pending_exam_revalidation")
    );
    assert_eq!(revalidation(&pool, owner).await, None);
    assert_eq!(revalidation(&pool, trial).await, None);
    // Marking changes neither status nor trial.
    assert_eq!(row_state(&pool, exam).await, ("active".to_string(), 0));
    // The marker surfaces as data on the area view.
    let detail = crate::area::views::detail(&pool, "research")
        .await
        .unwrap()
        .unwrap();
    let marked: Vec<_> = detail
        .rows
        .iter()
        .filter(|r| r.revalidation.is_some())
        .map(|r| r.id)
        .collect();
    assert_eq!(marked, vec![exam]);
}

#[tokio::test]
async fn suspended_keeps_an_overdue_in_flight_trial_row_but_active_expires_it() {
    // A row the exam is examining, older than every time limit: while suspended it keeps its slot.
    let (pool, id) = setup_area_with_tasks(10).await;
    sqlx::query("UPDATE knowledge SET trial_started_at = '2025-01-01T00:00:00+00:00' WHERE id = ?")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let now = Utc.with_ymd_and_hms(2026, 12, 2, 0, 0, 0).unwrap();

    let kept = expire_area_trials(&pool, now, ExamPromotion::Suspended)
        .await
        .unwrap();
    assert_eq!(kept, 0);
    assert_eq!(row_state(&pool, id).await, ("active".to_string(), 1));

    let expired = expire_area_trials(&pool, now, ExamPromotion::Active)
        .await
        .unwrap();
    assert_eq!(expired, 1);
    assert_eq!(row_state(&pool, id).await.0, "expired");
}
