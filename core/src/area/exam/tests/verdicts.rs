//! The verdict over rounds, `run_due`, and the retirement of tasks that do not discriminate.

use super::*;

pub(super) async fn setup_n_trial_rows_with_tasks(
    rows: usize,
    tasks: usize,
) -> (sqlx::SqlitePool, Vec<i64>) {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "subject", Some("research"), "package").await;
    seed_research_tasks(&pool, tasks).await;
    let mut ids = Vec::new();
    for i in 0..rows {
        ids.push(trial_row(&pool, "research", &format!("Principle {i}")).await);
    }
    (pool, ids)
}

async fn setup_two_trial_rows_with_tasks(tasks: usize) -> (sqlx::SqlitePool, i64, i64) {
    let (pool, rows) = setup_n_trial_rows_with_tasks(2, tasks).await;
    (pool, rows[0], rows[1])
}

/// One round of `(with, without)` scores over the area's first live tasks.
async fn seed_results(
    pool: &sqlx::SqlitePool,
    knowledge_id: i64,
    round: i64,
    pairs: &[(f64, f64)],
) {
    let tasks = live_tasks(pool, "research").await.unwrap();
    for (index, (task, (with, without))) in tasks.iter().zip(pairs).enumerate() {
        let pair_seq = (round - 1) * EXAM_K as i64 + index as i64 + 1;
        for (condition, score) in [("with", with), ("without", without)] {
            sqlx::query(
                "INSERT INTO area_exam_results (knowledge_id, task_id, round, condition, score, run_id, created_at, protocol_version, subject_agent_id, principle_knowledge_id, runner, model, prompt_hash, principle_hash, pair_seq, pair_order, arm_pos, seed, context_hash)
                 VALUES (?, ?, ?, ?, ?, NULL, 't', ?, 'subject', 1, 'runner', 'model', 'prompt', ?, ?, 'with_first', ?, 0, 'ctx')",
            )
            .bind(knowledge_id)
            .bind(task)
            .bind(round)
            .bind(condition)
            .bind(score)
            .bind(EXAM_PROTOCOL_VERSION)
            .bind(if condition == "with" { Some("hash") } else { None::<&str> })
            .bind(pair_seq)
            .bind(if condition == "with" { 1_i64 } else { 2 })
            .execute(pool)
            .await
            .unwrap();
        }
    }
}

#[test]
fn decide_promotes_after_two_consecutive_winning_rounds() {
    let r = |round, gain| RoundGain {
        round,
        gain,
        informative: true,
    };
    assert_eq!(decide(&[r(1, 0.2), r(2, 0.4)]), Decision::Promote);
    assert_eq!(decide(&[r(1, 0.4)]), Decision::Continue);
    assert_eq!(
        decide(&[r(1, 0.4), r(2, 0.0), r(3, 0.4)]),
        Decision::Continue
    ); // not consecutive
}

#[test]
fn decide_margin_is_exactly_one_task_in_five_despite_float_error() {
    let g = 0.6_f64 - 0.4_f64; // 0.19999999999999996
    assert!(g < EXAM_MARGIN);
    let r = |round| RoundGain {
        round,
        gain: g,
        informative: true,
    };
    assert_eq!(decide(&[r(1), r(2)]), Decision::Promote);
}

#[test]
fn decide_expires_when_two_informative_rounds_never_gained_and_at_the_round_ceiling() {
    let r = |round, gain| RoundGain {
        round,
        gain,
        informative: true,
    };
    assert_eq!(decide(&[r(1, 0.0), r(2, -0.2)]), Decision::Expire);
    assert_eq!(
        decide(&[r(1, 0.2), r(2, 0.0), r(3, 0.0), r(4, 0.0)]),
        Decision::Expire
    ); // EXAM_MAX_ROUNDS
    assert_eq!(decide(&[r(1, 0.2), r(2, 0.0)]), Decision::Continue); // had a gain once
}

#[test]
fn uninformative_rounds_never_promote_or_expire() {
    let u = |round| RoundGain {
        round,
        gain: 0.0,
        informative: false,
    };
    assert_eq!(decide(&[u(1), u(2), u(3)]), Decision::Continue);
}

#[tokio::test]
async fn gain_of_is_mean_with_minus_mean_without_of_the_newest_finished_round() {
    let (pool, k) = setup_area_with_tasks(5).await;
    seed_results(&pool, k, 1, &[(1.0, 0.0); 5]).await; // (with, without) per task -> gain 1.0
    seed_results(
        &pool,
        k,
        2,
        &[(1.0, 1.0), (1.0, 1.0), (1.0, 0.0), (0.0, 0.0), (1.0, 0.0)],
    )
    .await;
    let g = gain_of(&pool, k).await.unwrap().unwrap();
    assert_eq!((g.rounds, g.knowledge_id), (2, k));
    assert!((g.last_gain.unwrap() - 0.4).abs() < 1e-9);
    assert!(gain_of(&pool, 99_999).await.unwrap().is_none());
}

#[tokio::test]
async fn gain_of_agrees_with_the_display_sql_on_finished_rounds() {
    let (pool, k) = setup_area_with_tasks(5).await;
    seed_results(&pool, k, 1, &[(1.0, 0.0); 5]).await;
    seed_results(
        &pool,
        k,
        2,
        &[(1.0, 1.0), (1.0, 1.0), (1.0, 0.0), (0.0, 0.0), (1.0, 0.0)],
    )
    .await;
    let sql = format!(
        "SELECT {} FROM knowledge k WHERE k.id = ?",
        crate::area::GAIN_SQL
    );
    let shown: Option<f64> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(k)
        .fetch_one(&pool)
        .await
        .unwrap();
    let g = gain_of(&pool, k).await.unwrap().unwrap();
    assert!((g.last_gain.unwrap() - shown.unwrap()).abs() < 1e-9);
}

#[tokio::test]
async fn an_unfinished_round_is_not_a_gain() {
    let (pool, k) = setup_area_with_tasks(5).await;
    seed_results(&pool, k, 1, &[(1.0, 0.0); 3]).await; // 6 of 10 rows
    assert!(gain_of(&pool, k).await.unwrap().is_none());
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
async fn run_due_promotes_a_row_that_wins_two_rounds_and_expires_one_that_never_gains() {
    let (pool, winner, loser) = setup_two_trial_rows_with_tasks(10).await;
    let runner = ScriptedRunner::correct_only_with_principle_of(&[winner]); // the loser's principle changes nothing
    let now = Utc.with_ymd_and_hms(2026, 11, 30, 0, 0, 0).unwrap();
    for _ in 0..4 {
        // one round per call: two rows x two rounds
        run_due_live(&pool, &runner, &FakeExec::panicking(), now, &|_| true)
            .await
            .unwrap();
    }
    assert_eq!(row_state(&pool, winner).await, ("active".to_string(), 0)); // (status, trial)
    assert_eq!(row_status(&pool, loser).await, "expired");
    let note: String = sqlx::query_scalar(
        "SELECT note FROM knowledge_events WHERE knowledge_id = ? AND to_status = 'expired'",
    )
    .bind(loser)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(note.starts_with("exam:"));
}

#[tokio::test]
async fn run_due_runs_only_for_the_in_flight_rows() {
    let (pool, rows) = setup_n_trial_rows_with_tasks(4, 10).await; // 4 rows: 4th waits
    let runner = ScriptedRunner::recording();
    let clock = AttemptClock::default();
    let at = std::time::Instant::now();
    let mut rounds = 0;
    for _ in 0..4 {
        // The attempt clock hands each row one attempt, so the ticks walk the in-flight rows.
        let report = run_due_live(&pool, &runner, &FakeExec::panicking(), Utc::now(), &|id| {
            clock.try_take(id, at)
        })
        .await
        .unwrap();
        rounds += report.rounds_run;
    }
    assert_eq!(rounds, 3);
    assert!(
        runner
            .seen()
            .iter()
            .all(|(p, _)| p.is_none_or(|id| id != rows[3]))
    );
}

#[tokio::test]
async fn run_due_with_no_exam_possible_changes_nothing() {
    let (pool, k) = setup_area_with_tasks(2).await; // < EXAM_K tasks
    let report = run_due_live(
        &pool,
        &ScriptedRunner::panicking(),
        &FakeExec::panicking(),
        Utc::now(),
        &|_| true,
    )
    .await
    .unwrap();
    assert_eq!(
        (report.rounds_run, report.promoted, report.expired),
        (0, 0, 0)
    );
    assert_eq!(row_state(&pool, k).await, ("active".to_string(), 1));
}

#[tokio::test]
async fn run_due_is_idempotent_per_round() {
    let (pool, k) = setup_area_with_tasks(10).await;
    let r = ScriptedRunner::answering_correctly_only_with_principle();
    run_due_live(&pool, &r, &FakeExec::panicking(), Utc::now(), &|_| true)
        .await
        .unwrap();
    let before = r.calls();
    // a second concurrent call must not duplicate the round
    let exec = FakeExec::panicking();
    let (a, b) = tokio::join!(
        run_due_live(&pool, &r, &exec, Utc::now(), &|_| true),
        run_due_live(&pool, &r, &exec, Utc::now(), &|_| true)
    );
    a.unwrap();
    b.unwrap();
    let rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM area_exam_results WHERE knowledge_id = ? AND round = 2",
    )
    .bind(k)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rows, 10, "round 2 exists exactly once");
    assert!(r.calls() >= before);
}

/// Results of `scores` for one row on one task: alternating with / without, two per round.
async fn seed_task_scores(pool: &sqlx::SqlitePool, knowledge_id: i64, task: i64, scores: &[f64]) {
    for (i, score) in scores.iter().enumerate() {
        sqlx::query(
            "INSERT INTO area_exam_results (knowledge_id, task_id, round, condition, score, run_id, created_at, protocol_version, subject_agent_id, principle_knowledge_id, runner, model, prompt_hash, principle_hash, pair_seq, pair_order, arm_pos, seed, context_hash)
             VALUES (?, ?, ?, ?, ?, NULL, 't', ?, 'subject', 1, 'runner', 'model', 'prompt', ?, ?, 'with_first', ?, 0, 'ctx')",
        )
        .bind(knowledge_id)
        .bind(task)
        .bind((i / 2 + 1) as i64)
        .bind(if i % 2 == 0 { "with" } else { "without" })
        .bind(score)
        .bind(EXAM_PROTOCOL_VERSION)
        .bind(if i % 2 == 0 { Some("hash") } else { None::<&str> })
        .bind(task * 100 + (i / 2) as i64)
        .bind((i % 2 + 1) as i64)
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn retired_reason(pool: &sqlx::SqlitePool, task: i64) -> Option<String> {
    sqlx::query_scalar("SELECT retired_reason FROM area_exam_tasks WHERE id = ?")
        .bind(task)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A `coding` area with a subject, a trial row and five coding tasks whose key is malformed,
/// inserted raw so `add_task` never sees them.
async fn setup_area_with_raw_coding_task(key: &str) -> (sqlx::SqlitePool, i64) {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "coder", Some("coding"), "package").await;
    for i in 0..5 {
        sqlx::query(
            "INSERT INTO area_exam_tasks (area, kind, prompt, answer_key, created_at)
             VALUES ('coding', 'coding', ?, ?, 't')",
        )
        .bind(format!("write f{i}"))
        .bind(key)
        .execute(&pool)
        .await
        .unwrap();
    }
    let k = trial_row(&pool, "coding", "Test first").await;
    (pool, k)
}

#[tokio::test]
async fn a_task_whose_scores_are_all_equal_over_four_results_is_retired_as_non_discriminating() {
    let (pool, k) = setup_area_with_tasks(5).await;
    let t = live_tasks(&pool, "research").await.unwrap()[0];
    seed_task_scores(&pool, k, t, &[1.0, 1.0, 1.0, 1.0]).await;
    assert_eq!(retire_flat_tasks(&pool, "research").await.unwrap(), 1);
    assert_eq!(
        retired_reason(&pool, t).await.as_deref(),
        Some("non_discriminating")
    );
}

#[tokio::test]
async fn a_task_nobody_ever_passes_is_retired_as_a_broken_key() {
    let (pool, k) = setup_area_with_tasks(5).await;
    let t = live_tasks(&pool, "research").await.unwrap()[0];
    seed_task_scores(&pool, k, t, &[0.0, 0.0, 0.0, 0.0]).await;
    retire_flat_tasks(&pool, "research").await.unwrap();
    assert_eq!(
        retired_reason(&pool, t).await.as_deref(),
        Some("broken_key")
    );
}

#[tokio::test]
async fn a_discriminating_task_and_a_task_with_too_few_results_are_kept() {
    let (pool, k) = setup_area_with_tasks(5).await;
    let ids = live_tasks(&pool, "research").await.unwrap();
    seed_task_scores(&pool, k, ids[0], &[1.0, 0.0, 1.0, 0.0]).await;
    seed_task_scores(&pool, k, ids[1], &[1.0, 1.0]).await;
    assert_eq!(retire_flat_tasks(&pool, "research").await.unwrap(), 0);
}

#[tokio::test]
async fn a_round_of_identical_scores_does_not_promote_or_expire_and_retires_nothing_yet() {
    // every task scores 0.0 in both conditions: a wrong key set. One round is uninformative.
    let (pool, k) = setup_area_with_tasks(5).await;
    let r = ScriptedRunner::always("wrong answer");
    run_due_live(&pool, &r, &FakeExec::panicking(), Utc::now(), &|_| true)
        .await
        .unwrap();
    assert_eq!(row_state(&pool, k).await, ("active".to_string(), 1));
    assert_eq!(
        live_tasks(&pool, "research").await.unwrap().len(),
        5,
        "two results per task is too few"
    );
}

#[tokio::test]
async fn broken_keys_across_rounds_retire_all_tasks_and_the_row_still_waits_alive() {
    let (pool, k) = setup_area_with_tasks(5).await;
    let r = ScriptedRunner::always("wrong answer");
    for _ in 0..3 {
        run_due_live(&pool, &r, &FakeExec::panicking(), Utc::now(), &|_| true)
            .await
            .unwrap();
    }
    assert!(
        live_tasks(&pool, "research").await.unwrap().is_empty(),
        "all five 0/0 tasks retired once flat"
    );
    assert_eq!(
        row_state(&pool, k).await,
        ("active".to_string(), 1),
        "no exam -> the trial waits, neither promoted nor expired"
    );
    let again = run_due_live(
        &pool,
        &ScriptedRunner::panicking(),
        &FakeExec::panicking(),
        Utc::now(),
        &|_| true,
    )
    .await
    .unwrap();
    assert_eq!(again.rounds_run, 0);
}

#[tokio::test]
async fn a_malformed_coding_key_that_slipped_in_scores_infra_and_never_writes_a_result() {
    let (pool, k) = setup_area_with_raw_coding_task(r#"{"tests":"nope"}"#).await;
    let out = run_round(
        &pool,
        &ScriptedRunner::always("```python\nprint(1)\n```"),
        &FakeExec::panicking(),
        "coding",
        k,
    )
    .await
    .unwrap();
    assert!(matches!(out, RoundOutcome::Infra(_)));
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM area_exam_results")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn an_unavailable_exec_with_coding_tasks_waits_before_any_agent_run() {
    let (pool, k) = setup_area_with_raw_coding_task(
        r#"{"tests":[{"input":"1","expected":"1"}],"language":"python"}"#,
    )
    .await;
    let runner = ScriptedRunner::always("```python\nprint(1)\n```");
    let out = run_round(&pool, &runner, &FakeExec::unavailable(), "coding", k)
        .await
        .unwrap();
    assert!(matches!(out, RoundOutcome::Waiting));
    assert_eq!(runner.calls(), 0);
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM area_exam_results")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn a_row_that_is_not_due_is_skipped_and_a_due_row_runs() {
    let (pool, rows) = setup_n_trial_rows_with_tasks(2, 10).await;
    let runner = ScriptedRunner::recording();
    let not_due = rows[0];
    let report = run_due_live(&pool, &runner, &FakeExec::panicking(), Utc::now(), &|id| {
        id != not_due
    })
    .await
    .unwrap();
    assert_eq!(report.rounds_run, 1);
    assert!(
        runner
            .seen()
            .iter()
            .all(|(p, _)| p.is_none_or(|id| id != not_due))
    );
    assert_eq!(
        runner.calls(),
        2 * EXAM_K,
        "only the due row spent agent runs"
    );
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
