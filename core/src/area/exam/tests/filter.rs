//! The cheap with/without decision filter (design D15).

use super::kit::{Call, KitRunner, Reply, seed_probe_set, seed_unadmitted_candidates};
use super::*;

async fn setup(tasks: usize) -> (sqlx::SqlitePool, i64) {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "subject", Some("research"), "package").await;
    let k = trial_row(&pool, "research", "Cite the source").await;
    if tasks > 0 {
        seed_unadmitted_candidates(&pool, "research", k, tasks).await;
    }
    (pool, k)
}

/// Picks the principle option `B` with the principle for the tasks `flips` accepts, else `A`.
fn flipping(flips: impl Fn(&Call) -> bool + Send + Sync + 'static) -> KitRunner {
    KitRunner::new(move |c| {
        Reply::Letter(if c.principle.is_some() && flips(c) {
            'B'
        } else {
            'A'
        })
    })
}

async fn filter(pool: &sqlx::SqlitePool, runner: &KitRunner, k: i64) -> FilterOutcome {
    run_filter(pool, runner, "research", k).await.unwrap()
}

async fn count(pool: &sqlx::SqlitePool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn answers(pool: &sqlx::SqlitePool) -> i64 {
    count(pool, "SELECT COUNT(*) FROM area_exam_filter_answers").await
}

async fn stored_net(pool: &sqlx::SqlitePool) -> Option<i64> {
    sqlx::query_scalar("SELECT filter_net FROM area_exam_task_sets")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn knowledge_row(pool: &sqlx::SqlitePool, k: i64) -> (String, i64, String, String) {
    sqlx::query_as("SELECT status, trial, title, body FROM knowledge WHERE id = ?")
        .bind(k)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[test]
fn classify_letter_is_deterministic() {
    let b = [
        "B",
        "b",
        "B.",
        "(B)",
        "**B**",
        "B) because ...",
        "Answer: B",
        "Option B",
        "  \nB\n",
    ];
    for reply in b {
        assert_eq!(classify_letter(reply, 3), Some('B'), "{reply:?}");
        assert_eq!(classify_letter(reply, 3), classify_letter(reply, 3));
    }
    let none = [
        "Because",
        "D",
        "A or B",
        "",
        "I would choose B because A is worse",
    ];
    for reply in none {
        assert_eq!(classify_letter(reply, 3), None, "{reply:?}");
    }
}

#[test]
fn decision_prompt_lists_lettered_options_and_asks_for_one_letter() {
    let question = |principle_option| DecisionQuestion {
        text: "What comes first?".to_string(),
        options: vec!["read".into(), "check".into(), "ship".into()],
        principle_option,
    };
    let prompt = decision_prompt(&question('B'));
    for part in ["What comes first?", "A. read", "B. check", "C. ship"] {
        assert!(prompt.contains(part), "{part}");
    }
    assert!(prompt.ends_with("Answer with a single letter."));
    assert_eq!(prompt, decision_prompt(&question('C')));
}

#[test]
fn filter_net_counts_with_only_minus_without_only() {
    assert_eq!(filter_net(&[(true, false); 2]), 2);
    assert_eq!(filter_net(&[(true, false)]), 1);
    assert_eq!(filter_net(&[(true, true); 5]), 0);
    assert_eq!(filter_net(&[(false, false); 5]), 0);
    let mut mixed = vec![(true, false); 3];
    mixed.extend([(false, true); 2]);
    assert_eq!(filter_net(&mixed), 1);
    assert_eq!(filter_net(&[]), 0);
    assert_eq!(filter_net(&[(false, true)]), -1);
}

#[tokio::test]
async fn a_principle_that_changes_two_decisions_passes() {
    let (pool, k) = setup(12).await;
    let runner = flipping(|c| c.task_index < 2);
    let out = filter(&pool, &runner, k).await;
    assert!(matches!(out, FilterOutcome::Passed { net: 2 }), "{out:?}");
    assert_eq!(
        set_status(&pool, k).await.unwrap(),
        Some(SetStatus::Calibrating)
    );
    assert_eq!(answers(&pool).await, 24);
    assert_eq!(runner.calls(), 24);
}

#[tokio::test]
async fn a_principle_that_changes_one_decision_is_rejected() {
    let (pool, k) = setup(12).await;
    let before = knowledge_row(&pool, k).await;
    let out = filter(&pool, &flipping(|c| c.task_index == 0), k).await;
    assert!(matches!(out, FilterOutcome::Rejected { net: 1 }), "{out:?}");
    assert_eq!(
        set_status(&pool, k).await.unwrap(),
        Some(SetStatus::FilteredOut)
    );
    assert_eq!(stored_net(&pool).await, Some(1));
    let retired = "SELECT COUNT(*) FROM area_exam_tasks WHERE retired_at IS NOT NULL";
    assert_eq!(count(&pool, retired).await, 0);
    assert_eq!(knowledge_row(&pool, k).await, before);
}

#[tokio::test]
async fn a_reply_that_follows_the_principle_both_ways_does_not_count() {
    let (pool, k) = setup(12).await;
    let runner = KitRunner::new(|_| Reply::Letter('B'));
    let out = filter(&pool, &runner, k).await;
    assert!(matches!(out, FilterOutcome::Rejected { net: 0 }), "{out:?}");
}

#[tokio::test]
async fn an_unparseable_reply_counts_as_not_picking() {
    let (pool, k) = setup(12).await;
    let runner = KitRunner::new(|c| {
        if c.principle.is_some() {
            Reply::Empty
        } else {
            Reply::Letter('B')
        }
    });
    let out = filter(&pool, &runner, k).await;
    assert!(
        matches!(out, FilterOutcome::Rejected { net: -12 }),
        "{out:?}"
    );
}

#[tokio::test]
async fn the_second_arm_is_pinned_to_the_first_arms_engine_and_no_judge_is_called() {
    let (pool, k) = setup(3).await;
    let runner = flipping(|_| true);
    filter(&pool, &runner, k).await;
    let seen = runner.seen();
    assert_eq!(seen.len(), 6);
    assert!(seen.iter().all(|c| c.is_filter));
    for pair in seen.chunks(2) {
        assert_eq!(pair[0].task_index, pair[1].task_index);
        assert!(pair[0].principle.is_none() && !pair[0].pinned);
        assert!(pair[1].principle == Some(k) && pair[1].pinned);
    }
}

#[tokio::test]
async fn the_filter_never_returns_a_promotion() {
    let (pool, k) = setup(12).await;
    let out = filter(&pool, &flipping(|_| true), k).await;
    assert!(matches!(out, FilterOutcome::Passed { net: 12 }), "{out:?}");
    assert_eq!(row_state(&pool, k).await, ("active".to_string(), 1));
    let verdicts = "SELECT COUNT(*) FROM area_exam_verdicts";
    assert_eq!(count(&pool, verdicts).await, 0);
}

#[tokio::test]
async fn the_filter_resumes_after_an_infra_failure() {
    let (pool, k) = setup(12).await;
    let broken = KitRunner::new(|c| {
        if c.n == 7 {
            Reply::Infra("down".to_string())
        } else {
            Reply::Letter('A')
        }
    });
    let out = filter(&pool, &broken, k).await;
    assert!(matches!(out, FilterOutcome::Infra(_)), "{out:?}");
    assert_eq!(answers(&pool).await, 6);
    assert_eq!(
        set_status(&pool, k).await.unwrap(),
        Some(SetStatus::Generated)
    );

    let healthy = flipping(|_| true);
    let out = filter(&pool, &healthy, k).await;
    assert!(matches!(out, FilterOutcome::Passed { net: 9 }), "{out:?}");
    assert_eq!(healthy.calls(), 18);
    assert_eq!(answers(&pool).await, 24);
}

#[tokio::test]
async fn a_set_that_is_not_waiting_for_the_filter_is_not_filtered() {
    let runner = flipping(|_| true);
    for status in ["calibrating", "ready", "filtered_out", "no_discriminating"] {
        let (pool, k) = setup(0).await;
        seed_probe_set(&pool, "research", k, 3, "research").await;
        sqlx::query("UPDATE area_exam_task_sets SET status = ?")
            .bind(status)
            .execute(&pool)
            .await
            .unwrap();
        let out = filter(&pool, &runner, k).await;
        assert!(matches!(out, FilterOutcome::NotNeeded), "{status}: {out:?}");
    }
    let (pool, k) = setup(0).await;
    let out = filter(&pool, &runner, k).await;
    assert!(matches!(out, FilterOutcome::NotNeeded), "{out:?}");
    assert_eq!(runner.calls(), 0);
}
