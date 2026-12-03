//! The pair verdict: graded outcomes, SPRT, per-kind tally, tie-rate notice and the persisted record
//! (design D1, D2, D4, D5, D14).

use super::kit::{seed_probe_set, seed_v3_pair, seed_v3_pair_on_task};
use super::*;

async fn setup() -> (sqlx::SqlitePool, i64) {
    let pool = crate::testdb::fresh_pool().await;
    let k = trial_row(&pool, "research", "Cite the source").await;
    (pool, k)
}

async fn pair(pool: &sqlx::SqlitePool, k: i64, seq: i64, with: f64, without: f64) {
    seed_v3_pair(
        pool,
        k,
        seq,
        PairOrder::WithFirst,
        "research",
        with,
        without,
    )
    .await;
}

/// `ties` tied pairs after `others` discordant ones, two wins for each loss: no boundary is crossed.
async fn undecided_pairs(pool: &sqlx::SqlitePool, k: i64, others: i64, ties: i64) {
    for seq in 1..=others {
        let (with, without) = if seq % 3 == 0 { (0.0, 1.0) } else { (1.0, 0.0) };
        pair(pool, k, seq, with, without).await;
    }
    for seq in others + 1..=others + ties {
        pair(pool, k, seq, 0.6, 0.6).await;
    }
}

#[tokio::test]
async fn pair_outcomes_are_ordered_by_pair_seq_and_compare_graded_scores() {
    let (pool, k) = setup().await;
    pair(&pool, k, 2, 0.8, 0.6).await;
    pair(&pool, k, 1, 0.2, 0.4).await;
    pair(&pool, k, 3, 0.6, 0.6).await;
    assert_eq!(
        pair_outcomes(&pool, k).await.unwrap(),
        vec![PairOutcome::Loss, PairOutcome::Win, PairOutcome::Tie]
    );
}

#[tokio::test]
async fn equal_fractions_computed_differently_are_a_tie() {
    let (pool, k) = setup().await;
    pair(&pool, k, 1, 0.600_000_000_000_000_1, 0.6).await;
    // Without the check columns the stored score decides.
    assert_eq!(
        pair_outcomes(&pool, k).await.unwrap(),
        vec![PairOutcome::Win]
    );
    for (condition, passed, total) in [("with", 3, 5), ("without", 6, 10)] {
        sqlx::query(
            "UPDATE area_exam_results SET checks_passed = ?, checks_total = ? WHERE condition = ?",
        )
        .bind(passed)
        .bind(total)
        .bind(condition)
        .execute(&pool)
        .await
        .unwrap();
    }
    assert_eq!(
        pair_outcomes(&pool, k).await.unwrap(),
        vec![PairOutcome::Tie]
    );
}

#[tokio::test]
async fn pair_outcomes_ignore_half_pairs_invalid_rows_old_versions_and_old_principle_text() {
    let (pool, k) = setup().await;
    for seq in 1..=4 {
        pair(&pool, k, seq, 1.0, 0.0).await;
    }
    sqlx::query("DELETE FROM area_exam_results WHERE pair_seq = 2 AND condition = 'without'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE area_exam_results SET invalidated_at = 't', invalidated_reason = 'r'
         WHERE pair_seq = 3 AND condition = 'with'",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE area_exam_results SET protocol_version = 2 WHERE pair_seq = 4")
        .execute(&pool)
        .await
        .unwrap();
    // A second task of the set, moved to an older text of the principle.
    let old = seed_probe_set(&pool, "research", k, 1, "research").await[0];
    sqlx::query("UPDATE area_exam_tasks SET principle_hash = 'old' WHERE id = ?")
        .bind(old)
        .execute(&pool)
        .await
        .unwrap();
    seed_v3_pair_on_task(&pool, k, old, 5, PairOrder::WithFirst, "research", 1.0, 0.0).await;
    assert_eq!(
        pair_outcomes(&pool, k).await.unwrap(),
        vec![PairOutcome::Win]
    );
}

#[tokio::test]
async fn pair_outcomes_do_not_mix_principles() {
    let (pool, k) = setup().await;
    let other = trial_row(&pool, "research", "Read first").await;
    pair(&pool, k, 1, 1.0, 0.0).await;
    pair(&pool, other, 1, 0.0, 1.0).await;
    pair(&pool, other, 2, 0.4, 0.4).await;
    assert_eq!(
        pair_outcomes(&pool, k).await.unwrap(),
        vec![PairOutcome::Win]
    );
    assert_eq!(
        pair_outcomes(&pool, other).await.unwrap(),
        vec![PairOutcome::Loss, PairOutcome::Tie]
    );
}

async fn verdict_after(n: i64, with: f64, without: f64) -> SprtDecision {
    let (pool, k) = setup().await;
    for seq in 1..=n {
        pair(&pool, k, seq, with, without).await;
    }
    pair_verdict(&pool, k).await.unwrap()
}

#[tokio::test]
async fn pair_verdict_promotes_after_seven_wins() {
    assert_eq!(verdict_after(7, 1.0, 0.0).await, SprtDecision::Promote);
    // The size of the margin never enters.
    assert_eq!(verdict_after(7, 0.2, 0.0).await, SprtDecision::Promote);
}

#[tokio::test]
async fn pair_verdict_expires_after_three_losses() {
    assert_eq!(verdict_after(3, 0.0, 1.0).await, SprtDecision::Expire);
}

#[tokio::test]
async fn pair_verdict_continues_with_no_pairs() {
    assert_eq!(verdict_after(0, 0.0, 0.0).await, SprtDecision::Continue);
}

#[tokio::test]
async fn pair_verdict_is_inconclusive_at_sixty_ties() {
    assert_eq!(
        verdict_after(60, 0.6, 0.6).await,
        SprtDecision::Inconclusive
    );
}

#[tokio::test]
async fn pair_tally_counts_by_kind() {
    let (pool, k) = setup().await;
    let pairs = [
        ("research", 1.0, 0.0),
        ("research", 0.8, 0.2),
        ("research", 0.0, 0.4),
        ("review", 0.6, 0.6),
        ("review", 1.0, 0.0),
    ];
    for (seq, (kind, with, without)) in (1_i64..).zip(pairs) {
        seed_v3_pair(&pool, k, seq, PairOrder::WithFirst, kind, with, without).await;
    }
    let tally = pair_tally(&pool, k).await.unwrap();
    assert_eq!((tally.wins, tally.losses, tally.ties), (3, 1, 1));
    assert_eq!(
        tally.by_kind["research"],
        KindTally {
            wins: 2,
            losses: 1,
            ties: 0
        }
    );
    assert_eq!(
        tally.by_kind["review"],
        KindTally {
            wins: 1,
            losses: 0,
            ties: 1
        }
    );
}

#[test]
fn tie_rate_is_ties_over_pairs() {
    let tally = PairTally {
        wins: 4,
        losses: 3,
        ties: 3,
        ..Default::default()
    };
    assert!((tally.tie_rate() - 0.3).abs() < 1e-12);
    assert_eq!(PairTally::default().tie_rate(), 0.0);
}

#[tokio::test]
async fn order_effect_counts_first_run_arm_wins() {
    let (pool, k) = setup().await;
    let pairs = [
        (PairOrder::WithFirst, 1.0, 0.0),
        (PairOrder::WithFirst, 0.0, 1.0),
        (PairOrder::WithoutFirst, 1.0, 0.0),
        (PairOrder::WithoutFirst, 0.0, 1.0),
        (PairOrder::WithFirst, 0.4, 0.4),
    ];
    for (seq, (order, with, without)) in (1_i64..).zip(pairs) {
        seed_v3_pair(&pool, k, seq, order, "research", with, without).await;
    }
    let tally = pair_tally(&pool, k).await.unwrap();
    assert_eq!((tally.discordant, tally.first_arm_wins), (4, 2));
}

type VerdictRow = (i64, String, i64, f64, f64, String);

async fn verdict_rows(pool: &sqlx::SqlitePool) -> Vec<VerdictRow> {
    sqlx::query_as(
        "SELECT knowledge_id, decision, applied, statistic, tie_rate, by_kind
         FROM area_exam_verdicts ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn persist_verdict_writes_once_and_marks_applied() {
    let (pool, k) = setup().await;
    pair(&pool, k, 1, 1.0, 0.0).await;
    pair(&pool, k, 2, 0.4, 0.4).await;
    for _ in 0..2 {
        persist_verdict(&pool, k, SprtDecision::Promote, false)
            .await
            .unwrap();
    }
    let rows = verdict_rows(&pool).await;
    assert_eq!(rows.len(), 1);
    let (knowledge_id, decision, applied, statistic, tie_rate, by_kind) = rows[0].clone();
    assert_eq!(
        (knowledge_id, decision.as_str(), applied),
        (k, "promote", 0)
    );
    assert!((statistic - sprt_statistic(1, 0)).abs() < 1e-9);
    assert!((tie_rate - 0.5).abs() < 1e-12);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&by_kind).unwrap(),
        json!({"research": {"wins": 1, "losses": 0, "ties": 1}})
    );

    persist_verdict(&pool, k, SprtDecision::Promote, true)
        .await
        .unwrap();
    let rows = verdict_rows(&pool).await;
    assert_eq!((rows.len(), rows[0].2), (1, 1));

    let other = trial_row(&pool, "research", "Read first").await;
    persist_verdict(&pool, other, SprtDecision::Expire, false)
        .await
        .unwrap();
    assert_eq!(verdict_rows(&pool).await.len(), 2);
}

#[tokio::test]
async fn a_tie_rate_above_half_raises_one_notice() {
    let (pool, k) = setup().await;
    undecided_pairs(&pool, k, 29, 31).await;
    let decision = pair_verdict(&pool, k).await.unwrap();
    assert_eq!(decision, SprtDecision::Inconclusive);
    persist_verdict(&pool, k, decision, false).await.unwrap();
    let text = take_tie_notice(&pool, k).await.unwrap().unwrap();
    assert!(text.contains(&k.to_string()), "{text}");
    assert!(text.contains("52%"), "{text}");
    assert_eq!(take_tie_notice(&pool, k).await.unwrap(), None);
    assert_eq!(pair_verdict(&pool, k).await.unwrap(), decision);
    assert_eq!(pair_outcomes(&pool, k).await.unwrap().len(), 60);

    // Exactly half is not above half.
    let (pool, k) = setup().await;
    undecided_pairs(&pool, k, 30, 30).await;
    persist_verdict(&pool, k, SprtDecision::Inconclusive, false)
        .await
        .unwrap();
    assert_eq!(take_tie_notice(&pool, k).await.unwrap(), None);
}

#[tokio::test]
async fn no_notice_before_the_verdict_is_persisted() {
    let (pool, k) = setup().await;
    pair(&pool, k, 1, 0.6, 0.6).await;
    assert_eq!(take_tie_notice(&pool, k).await.unwrap(), None);
}
