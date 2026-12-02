//! One round of the exam: which subject, which tasks, what each condition carries.

use super::*;

#[tokio::test]
async fn subject_is_the_most_used_package_agent_of_the_area() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    seed_agent(&pool, "c2", Some("coding"), "package").await;
    seed_agent(&pool, "u1", Some("coding"), "user").await;
    seed_runs_for_agent(&pool, "c2", 3).await;
    seed_runs_for_agent(&pool, "c1", 1).await;
    assert_eq!(
        exam_subject(&pool, "coding").await.unwrap().as_deref(),
        Some("c2")
    );
    assert_eq!(exam_subject(&pool, "review").await.unwrap(), None);
}

#[tokio::test]
async fn in_flight_is_the_oldest_three_and_a_fourth_waits() {
    let pool = crate::testdb::fresh_pool().await;
    let ids = [
        trial_row(&pool, "coding", "a").await,
        trial_row(&pool, "coding", "b").await,
        trial_row(&pool, "coding", "c").await,
        trial_row(&pool, "coding", "d").await,
    ];
    assert_eq!(in_flight(&pool, "coding").await.unwrap(), ids[..3].to_vec());
    // the waiting row is still an active trial row, not discarded
    assert_eq!(crate::area::trial_rows(&pool, "coding").await.unwrap(), 4);
}

#[tokio::test]
async fn a_round_uses_the_same_k_tasks_in_both_conditions_and_writes_2k_rows() {
    let (pool, k) = setup_area_with_tasks(5).await;
    let runner = ScriptedRunner::answering_correctly_only_with_principle();
    let out = run_round(&pool, &runner, &FakeExec::panicking(), "research", k)
        .await
        .unwrap();
    assert!(matches!(out, RoundOutcome::Finished { round: 1 }));
    let rows: Vec<(i64, String, f64)> = sqlx::query_as(
        "SELECT task_id, condition, score FROM area_exam_results WHERE knowledge_id = ? AND round = 1 ORDER BY task_id, condition",
    )
    .bind(k)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 10);
    for pair in rows.chunks(2) {
        assert_eq!(pair[0].0, pair[1].0);
        assert_eq!(
            (pair[0].1.as_str(), pair[1].1.as_str()),
            ("with", "without")
        );
    }
    assert!(rows.iter().filter(|r| r.1 == "with").all(|r| r.2 == 1.0));
    assert!(rows.iter().filter(|r| r.1 == "without").all(|r| r.2 == 0.0));
}

#[tokio::test]
async fn fewer_than_k_live_tasks_or_no_subject_means_waiting_and_nothing_runs() {
    let (pool, k) = setup_area_with_tasks(4).await;
    assert!(matches!(
        run_round(
            &pool,
            &ScriptedRunner::panicking(),
            &FakeExec::panicking(),
            "research",
            k
        )
        .await
        .unwrap(),
        RoundOutcome::Waiting
    ));
    let (pool2, k2) = setup_area_with_tasks_no_subject(5).await;
    assert!(matches!(
        run_round(
            &pool2,
            &ScriptedRunner::panicking(),
            &FakeExec::panicking(),
            "research",
            k2
        )
        .await
        .unwrap(),
        RoundOutcome::Waiting
    ));
}

#[tokio::test]
async fn a_failed_run_leaves_the_round_unfinished_and_a_retry_runs_only_the_missing_pairs() {
    let (pool, k) = setup_area_with_tasks(5).await;
    let runner = ScriptedRunner::failing_on_nth_call(7);
    assert!(matches!(
        run_round(&pool, &runner, &FakeExec::panicking(), "research", k)
            .await
            .unwrap(),
        RoundOutcome::Infra(_)
    ));
    let n: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM area_exam_results WHERE knowledge_id = ?")
            .bind(k)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(n, 6);
    let runner2 = ScriptedRunner::answering_correctly_only_with_principle();
    assert!(matches!(
        run_round(&pool, &runner2, &FakeExec::panicking(), "research", k)
            .await
            .unwrap(),
        RoundOutcome::Finished { round: 1 }
    ));
    assert_eq!(runner2.calls(), 4, "only the 4 missing pairs ran");
}

#[tokio::test]
async fn the_second_round_prefers_tasks_the_row_has_not_seen() {
    let (pool, k) = setup_area_with_tasks(10).await;
    let r = ScriptedRunner::answering_correctly_only_with_principle();
    run_round(&pool, &r, &FakeExec::panicking(), "research", k)
        .await
        .unwrap();
    run_round(&pool, &r, &FakeExec::panicking(), "research", k)
        .await
        .unwrap();
    let distinct: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT task_id) FROM area_exam_results WHERE knowledge_id = ?",
    )
    .bind(k)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(distinct, 10);
}

#[tokio::test]
async fn the_without_condition_never_carries_the_principle_and_with_carries_only_it() {
    let (pool, k) = setup_area_with_tasks(5).await;
    // another row on trial in the same area must never reach a run
    trial_row(&pool, "research", "Another principle").await;
    let r = ScriptedRunner::recording();
    run_round(&pool, &r, &FakeExec::panicking(), "research", k)
        .await
        .unwrap();
    let seen = r.seen();
    assert_eq!(seen.len(), 10);
    assert!(seen.iter().all(|(p, _)| p.is_none_or(|id| id == k)));
    assert_eq!(seen.iter().filter(|(p, _)| p.is_some()).count(), 5);
    assert_eq!(seen.iter().filter(|(p, _)| p.is_none()).count(), 5);
}

#[tokio::test]
async fn one_call_of_run_due_runs_a_single_round_even_with_two_due_rows() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "subject", Some("research"), "package").await;
    seed_research_tasks(&pool, 10).await;
    let first = trial_row(&pool, "research", "Principle 0").await;
    let second = trial_row(&pool, "research", "Principle 1").await;
    let runner = ScriptedRunner::recording();
    let report = run_due_live(&pool, &runner, &FakeExec::panicking(), Utc::now(), &|_| {
        true
    })
    .await
    .unwrap();
    assert_eq!(report.rounds_run, 1, "the tick is bounded to one round");
    assert_eq!(runner.calls(), 2 * EXAM_K, "one row spent the agent runs");
    let touched: Vec<i64> = runner.seen().iter().filter_map(|(p, _)| *p).collect();
    assert!(touched.iter().all(|id| *id == first));
    assert!(!touched.contains(&second));
}
