//! The promotion switch: a suspended exam keeps its evidence but never changes a row's status.

use super::kit::{Call, KitRunner, Reply, seed_aa_pass, seed_probe_set};
use super::*;

/// One research row with a ready probe set and a passed A/A check.
async fn setup_winnable_row() -> (sqlx::SqlitePool, i64) {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "subject", Some("research"), "package").await;
    let id = trial_row(&pool, "research", "Cite the source").await;
    seed_probe_set(&pool, "research", id, 20, "research").await;
    seed_aa_pass(&pool, "research").await;
    (pool, id)
}

fn runner(principle_wins: bool) -> KitRunner {
    KitRunner::new(move |c: &Call| {
        if principle_wins && c.principle.is_none() {
            Reply::Wrong
        } else {
            Reply::Right
        }
    })
}

/// Enough ticks for a winning row to reach its SPRT verdict, through the explicit switch.
async fn run_to_a_win(pool: &sqlx::SqlitePool, promotion: ExamPromotion) -> ExamReport {
    let runner = runner(true);
    let now = Utc.with_ymd_and_hms(2026, 11, 30, 0, 0, 0).unwrap();
    let mut total = ExamReport::default();
    for _ in 0..4 {
        let report = run_due_with_promotion(
            pool,
            &runner,
            &FakeExec::panicking(),
            now,
            &|_| true,
            promotion,
        )
        .await
        .unwrap();
        total.promoted += report.promoted;
        total.expired += report.expired;
    }
    total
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
    // No stored `area` document: both switches default to off.
    assert_eq!(exam_promotion(), ExamPromotion::Suspended);
}

#[test]
fn the_exam_is_active_only_with_study_and_exam_both_on() {
    use crate::area::settings::testing::scoped;
    for (study, exam, want) in [
        (false, false, ExamPromotion::Suspended),
        (true, false, ExamPromotion::Suspended),
        (false, true, ExamPromotion::Suspended),
        (true, true, ExamPromotion::Active),
    ] {
        let _guard = scoped(study, exam);
        assert_eq!(exam_promotion(), want, "study={study} exam={exam}");
    }
}

#[tokio::test]
async fn suspended_keeps_a_winning_row_on_trial_and_keeps_its_results() {
    let (pool, id) = setup_winnable_row().await;
    let report = run_to_a_win(&pool, ExamPromotion::Suspended).await;
    assert_eq!(report.promoted, 0);
    assert_eq!(report.expired, 0);
    assert_eq!(row_state(&pool, id).await, ("active".to_string(), 1));
    // Seven winning pairs decide it, and the evidence is kept.
    assert_eq!(result_count(&pool, id).await, 14);
    assert_eq!(exam_events(&pool, id).await, 0);
}

#[tokio::test]
async fn suspended_does_not_expire_a_row_that_never_gains() {
    let (pool, id) = setup_winnable_row().await;
    let runner = runner(false);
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
    let (pool, id) = setup_winnable_row().await;
    let report = run_to_a_win(&pool, ExamPromotion::Active).await;
    assert_eq!(report.promoted, 1);
    assert_eq!(row_state(&pool, id).await, ("active".to_string(), 0));
    assert_eq!(exam_events(&pool, id).await, 1);
}

#[tokio::test]
async fn an_effective_exam_applies_its_verdict_behind_a_passed_aa_gate() {
    let (pool, id) = setup_winnable_row().await;
    let _guard = crate::area::settings::testing::scoped(true, true);
    let report = run_to_a_win(&pool, exam_promotion()).await;
    assert_eq!(report.promoted, 1);
    assert_eq!(row_state(&pool, id).await, ("active".to_string(), 0));
    assert_eq!(exam_events(&pool, id).await, 1);
}

#[tokio::test]
async fn an_exam_that_is_not_effective_applies_no_verdict() {
    for (study, exam) in [(false, false), (true, false), (false, true)] {
        let (pool, id) = setup_winnable_row().await;
        let _guard = crate::area::settings::testing::scoped(study, exam);
        let report = run_to_a_win(&pool, exam_promotion()).await;
        assert_eq!(report.promoted, 0, "study={study} exam={exam}");
        assert_eq!(row_state(&pool, id).await, ("active".to_string(), 1));
    }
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
    let (pool, id) = setup_winnable_row().await;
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
