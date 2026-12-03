//! The infra-failure log and the owner decisions the exam raises (design D4, D5).

use super::*;

#[tokio::test]
async fn record_infra_failure_writes_a_v3_row_with_the_condition() {
    let pool = crate::testdb::fresh_pool().await;
    record_infra_failure(&pool, "research", 7, 3, "with", "the run broke")
        .await
        .unwrap();
    let rows: Vec<(String, i64, i64, String, String, i64, String)> = sqlx::query_as(
        "SELECT area, knowledge_id, task_id, condition, reason, protocol_version, created_at
         FROM area_exam_infra_failures",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    let (area, knowledge_id, task_id, condition, reason, version, created_at) = rows[0].clone();
    assert_eq!(
        (area.as_str(), knowledge_id, task_id, condition.as_str()),
        ("research", 7, 3, "with")
    );
    assert_eq!(reason, "the run broke");
    assert_eq!(version, EXAM_PROTOCOL_VERSION);
    assert!(!created_at.is_empty());
}

type DecisionRow = (String, String, String, Option<String>, Option<String>);

async fn decisions(pool: &sqlx::SqlitePool) -> Vec<DecisionRow> {
    sqlx::query_as("SELECT question, status, origin, tree_id, node_id FROM decisions")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn raise_owner_decision_inserts_one_open_decision() {
    let pool = crate::testdb::fresh_pool().await;
    assert!(raise_owner_decision(&pool, "Act?").await.unwrap());
    let expected = (
        "Act?".to_string(),
        "open".to_string(),
        "exam".to_string(),
        None,
        None,
    );
    assert_eq!(decisions(&pool).await, vec![expected]);
    assert!(!raise_owner_decision(&pool, "Act?").await.unwrap());
    assert_eq!(decisions(&pool).await.len(), 1);
}

#[tokio::test]
async fn a_closed_decision_can_be_raised_again() {
    let pool = crate::testdb::fresh_pool().await;
    assert!(raise_owner_decision(&pool, "Act?").await.unwrap());
    sqlx::query("UPDATE decisions SET status = 'answered'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(raise_owner_decision(&pool, "Act?").await.unwrap());
    assert_eq!(decisions(&pool).await.len(), 2);
}

// ---- the effects gate ---------------------------------------------------------------------------

use super::kit::{Call, KitRunner, Reply, seed_aa_fail, seed_aa_pass, seed_probe_set};
use super::kit::{seed_unadmitted_candidates, seed_v3_pair};

async fn blocked_reason(pool: &sqlx::SqlitePool) -> String {
    match effects_gate(pool, "research").await.unwrap() {
        EffectsGate::Blocked(reason) => reason,
        EffectsGate::Open => panic!("the gate was expected to be blocked"),
    }
}

async fn failures(pool: &sqlx::SqlitePool, area: &str, condition: &str, n: usize) {
    for _ in 0..n {
        record_infra_failure(pool, area, 1, 1, condition, "broke")
            .await
            .unwrap();
    }
}

/// A passing A/A and 100 successful pairs of one research principle.
async fn seed_successes(pool: &sqlx::SqlitePool) -> i64 {
    seed_aa_pass(pool, "research").await;
    let k = trial_row(pool, "research", "Cite the source").await;
    for seq in 1..=100 {
        seed_v3_pair(pool, k, seq, PairOrder::WithFirst, "research", 1.0, 1.0).await;
    }
    k
}

#[tokio::test]
async fn the_gate_is_blocked_while_aa_is_insufficient() {
    let pool = crate::testdb::fresh_pool().await;
    assert!(blocked_reason(&pool).await.contains("A/A"));
}

#[tokio::test]
async fn the_gate_is_open_after_a_passing_aa() {
    let pool = crate::testdb::fresh_pool().await;
    seed_aa_pass(&pool, "research").await;
    assert_eq!(
        effects_gate(&pool, "research").await.unwrap(),
        EffectsGate::Open
    );
}

#[tokio::test]
async fn a_failing_aa_blocks_and_raises_one_decision() {
    let pool = crate::testdb::fresh_pool().await;
    seed_aa_fail(&pool, "research").await;
    assert!(blocked_reason(&pool).await.contains("A/A"));
    assert!(raise_gate_decision(&pool, "research").await.unwrap());
    assert!(!raise_gate_decision(&pool, "research").await.unwrap());
    let open = decisions(&pool).await;
    assert_eq!(open.len(), 1);
    assert!(open[0].0.contains("research"));
}

#[tokio::test]
async fn an_insufficient_aa_never_raises_a_decision() {
    let pool = crate::testdb::fresh_pool().await;
    assert!(!raise_gate_decision(&pool, "research").await.unwrap());
    assert!(decisions(&pool).await.is_empty());
}

#[tokio::test]
async fn infra_asymmetry_blocks_the_gate() {
    let pool = crate::testdb::fresh_pool().await;
    seed_successes(&pool).await;
    failures(&pool, "research", "with", 20).await;
    assert!(blocked_reason(&pool).await.contains("infra"));

    let pool = crate::testdb::fresh_pool().await;
    seed_successes(&pool).await;
    failures(&pool, "research", "with", 10).await;
    failures(&pool, "research", "without", 10).await;
    assert_eq!(
        effects_gate(&pool, "research").await.unwrap(),
        EffectsGate::Open
    );
}

#[tokio::test]
async fn infra_failures_of_other_areas_and_versions_do_not_count() {
    let pool = crate::testdb::fresh_pool().await;
    seed_successes(&pool).await;
    failures(&pool, "coding", "with", 20).await;
    for _ in 0..20 {
        sqlx::query(
            "INSERT INTO area_exam_infra_failures
               (area, knowledge_id, task_id, condition, reason, protocol_version, created_at)
             VALUES ('research', 1, 1, 'with', 'old', 2, 't')",
        )
        .execute(&pool)
        .await
        .unwrap();
    }
    assert_eq!(
        effects_gate(&pool, "research").await.unwrap(),
        EffectsGate::Open
    );
}

#[tokio::test]
async fn a_new_model_reblocks_the_gate() {
    let pool = crate::testdb::fresh_pool().await;
    let k = seed_successes(&pool).await;
    seed_v3_pair(&pool, k, 101, PairOrder::WithFirst, "research", 1.0, 1.0).await;
    sqlx::query(
        "UPDATE area_exam_results SET model = 'kit-model-2',
                created_at = '2027-01-01T00:00:00+00:00' WHERE pair_seq = 101",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(blocked_reason(&pool).await.contains("A/A"));
}

// ---- scheduling ---------------------------------------------------------------------------------

/// The runner whose answer is right only when the principle is in the prompt.
fn winning() -> KitRunner {
    KitRunner::new(|c: &Call| {
        if c.principle.is_some() {
            Reply::Right
        } else {
            Reply::Wrong
        }
    })
}

fn silent() -> KitRunner {
    KitRunner::new(|_: &Call| -> Reply { panic!("no agent run was expected") })
}

async fn subject_and_principle(pool: &sqlx::SqlitePool) -> i64 {
    seed_agent(pool, "subject", Some("research"), "package").await;
    trial_row(pool, "research", "Cite the source").await
}

async fn tick(
    pool: &sqlx::SqlitePool,
    runner: &dyn ExamRunner,
    promotion: ExamPromotion,
) -> ExamReport {
    let exec = FakeExec::panicking();
    run_due_with_promotion(pool, runner, &exec, Utc::now(), &|_| true, promotion)
        .await
        .unwrap()
}

async fn scalar(pool: &sqlx::SqlitePool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

const APPLIED: &str = "SELECT applied FROM area_exam_verdicts";

/// A principle with a ready set and seven winning pairs already recorded: the SPRT says promote.
async fn decided(pool: &sqlx::SqlitePool) -> i64 {
    let k = subject_and_principle(pool).await;
    seed_probe_set(pool, "research", k, 8, "research").await;
    for seq in 1..=7 {
        seed_v3_pair(pool, k, seq, PairOrder::WithFirst, "research", 1.0, 0.0).await;
    }
    k
}

#[tokio::test]
async fn blocked_gate_applies_no_effect_but_records_the_verdict() {
    let pool = crate::testdb::fresh_pool().await;
    let k = subject_and_principle(&pool).await;
    seed_probe_set(&pool, "research", k, 8, "research").await;
    seed_aa_fail(&pool, "research").await;
    let runner = winning();
    let mut notices = 0;
    for _ in 0..4 {
        let report = tick(&pool, &runner, ExamPromotion::Active).await;
        assert_eq!(report.promoted, 0);
        notices += report.notices.len();
    }
    assert_eq!(
        scalar(&pool, "SELECT COUNT(*) FROM area_exam_results").await,
        14
    );
    assert_eq!(row_state(&pool, k).await, ("active".to_string(), 1));
    assert_eq!(scalar(&pool, APPLIED).await, 0);
    assert_eq!(decisions(&pool).await.len(), 1);
    assert_eq!(notices, 1);
}

#[tokio::test]
async fn suspended_switch_with_an_open_gate_applies_nothing() {
    let pool = crate::testdb::fresh_pool().await;
    let k = decided(&pool).await;
    seed_aa_pass(&pool, "research").await;
    for _ in 0..2 {
        let report = tick(&pool, &silent(), ExamPromotion::Suspended).await;
        assert_eq!(report.promoted, 0);
    }
    assert_eq!(row_state(&pool, k).await, ("active".to_string(), 1));
    assert_eq!(scalar(&pool, APPLIED).await, 0);
}

#[tokio::test]
async fn an_open_gate_applies_the_verdict_that_was_waiting() {
    let pool = crate::testdb::fresh_pool().await;
    let k = decided(&pool).await;
    // The A/A is still short: the verdict is recorded and waits.
    let not_due = run_due_live(
        &pool,
        &silent(),
        &FakeExec::panicking(),
        Utc::now(),
        &|_| false,
    )
    .await
    .unwrap();
    assert_eq!(not_due.promoted, 0);
    assert_eq!(scalar(&pool, APPLIED).await, 0);
    seed_aa_pass(&pool, "research").await;
    let report = tick(&pool, &silent(), ExamPromotion::Active).await;
    assert_eq!(report.promoted, 1);
    assert_eq!(row_state(&pool, k).await, ("active".to_string(), 0));
    assert_eq!(scalar(&pool, APPLIED).await, 1);
}

/// Generates candidates, passes the filter and scores the base runs partially, then ties.
struct FreshRunner;

#[async_trait::async_trait]
impl ExamRunner for FreshRunner {
    async fn run(
        &self,
        subject: &str,
        principle: Option<&Principle>,
        task_prompt: &str,
    ) -> Result<ExamOutput, String> {
        let text = if task_prompt.starts_with(crate::area::exam::taskgen::GENERATOR_PROMPT_HEAD) {
            let candidates: Vec<serde_json::Value> = (1..=GEN_CANDIDATES)
                .map(|i| {
                    let checks: Vec<serde_json::Value> = (1..=EXAM_K)
                        .map(|k| json!({"type": "regex", "value": format!("ok-{i}-{k}")}))
                        .collect();
                    json!({
                        "kind": "research",
                        "prompt": format!("scenario {i}: a file arrives, what do you do?"),
                        "checks": checks,
                        "question": "What comes first?",
                        "options": ["read", "check", "ship"],
                        "principle_option": "B",
                    })
                })
                .collect();
            json!({ "candidates": candidates }).to_string()
        } else if task_prompt.starts_with(crate::area::exam::filter::FILTER_PROMPT_HEAD) {
            if principle.is_some() { "B" } else { "A" }.to_string()
        } else {
            let i: String = task_prompt
                .split("scenario ")
                .nth(1)
                .unwrap_or_default()
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            format!("ok-{i}-1 ok-{i}-2")
        };
        Ok(ExamOutput {
            text,
            run_id: None,
            audit: Some(LaunchAudit {
                subject: subject.to_string(),
                principle_id: principle.map(|p| p.id),
                principle_hash: principle.map(|p| context_hash(&p.line())),
                runner: Some("kit".into()),
                model: Some("kit-model".into()),
                effort: None,
                prompt_hash: context_hash(&format!("{}:{task_prompt}", principle.is_some())),
                context_hash: context_hash(task_prompt),
            }),
        })
    }

    async fn run_pinned(
        &self,
        subject: &str,
        principle: Option<&Principle>,
        task_prompt: &str,
        _pin: Option<&PairPin>,
    ) -> Result<ExamOutput, String> {
        self.run(subject, principle, task_prompt).await
    }
}

#[tokio::test]
async fn a_fresh_principle_is_generated_then_filtered_then_calibrated_then_paired() {
    let pool = crate::testdb::fresh_pool().await;
    let k = subject_and_principle(&pool).await;
    let first = tick(&pool, &FreshRunner, ExamPromotion::Suspended).await;
    assert_eq!(first.tasks_generated, 1);

    let second = tick(&pool, &FreshRunner, ExamPromotion::Suspended).await;
    assert_eq!((second.filtered_out, second.calibration_runs), (0, 0));
    assert_eq!(
        set_status(&pool, k).await.unwrap(),
        Some(SetStatus::Calibrating)
    );

    let third = tick(&pool, &FreshRunner, ExamPromotion::Suspended).await;
    assert!(third.calibration_runs > 0);
    assert!(third.tasks_admitted >= 4);
    assert_eq!(set_status(&pool, k).await.unwrap(), Some(SetStatus::Ready));

    seed_aa_pass(&pool, "research").await;
    let fourth = tick(&pool, &FreshRunner, ExamPromotion::Suspended).await;
    assert!(fourth.pairs_run > 0);
    assert_eq!(fourth.tasks_generated, 0);
}

#[tokio::test]
async fn a_filter_rejection_expires_the_principle_without_pairs_when_effects_are_active() {
    // The principle changes one answer of the twelve: a net of 1.
    let one_change = || {
        KitRunner::new(|c: &Call| {
            if c.principle.is_some() && c.task_index == 1 {
                Reply::Letter('B')
            } else {
                Reply::Letter('A')
            }
        })
    };
    for promotion in [ExamPromotion::Active, ExamPromotion::Suspended] {
        let pool = crate::testdb::fresh_pool().await;
        let k = subject_and_principle(&pool).await;
        seed_unadmitted_candidates(&pool, "research", k, 12).await;
        let report = tick(&pool, &one_change(), promotion).await;
        assert_eq!(report.filtered_out, 1);
        assert_eq!(report.notices.len(), 1);
        assert!(report.notices[0].contains("does not change decisions"));
        let after = tick(&pool, &silent(), promotion).await;
        assert_eq!(after, ExamReport::default());
        if promotion == ExamPromotion::Active {
            assert_eq!(report.expired, 1);
            assert_ne!(row_status(&pool, k).await, "active");
            let noted = scalar(
                &pool,
                "SELECT COUNT(*) FROM knowledge_events
                 WHERE note LIKE '%does not change decisions%'",
            )
            .await;
            assert_eq!(noted, 1);
        } else {
            assert_eq!(report.expired, 0);
            assert_eq!(row_state(&pool, k).await, ("active".to_string(), 1));
        }
        assert_eq!(
            scalar(&pool, "SELECT COUNT(*) FROM area_exam_results").await,
            0
        );
        assert_eq!(
            scalar(&pool, "SELECT COUNT(*) FROM area_exam_calibration_runs").await,
            0
        );
    }
}

#[tokio::test]
async fn no_discriminating_tasks_notifies_once_and_is_left_alone() {
    let pool = crate::testdb::fresh_pool().await;
    let k = subject_and_principle(&pool).await;
    seed_unadmitted_candidates(&pool, "research", k, 12).await;
    sqlx::query("UPDATE area_exam_task_sets SET status = 'calibrating'")
        .execute(&pool)
        .await
        .unwrap();
    let right = KitRunner::new(|_: &Call| Reply::Right);
    let report = tick(&pool, &right, ExamPromotion::Active).await;
    assert_eq!(report.no_discriminating, 1);
    assert_eq!(report.notices.len(), 1);
    let after = tick(&pool, &silent(), ExamPromotion::Active).await;
    assert_eq!(after, ExamReport::default());
    assert_eq!(row_state(&pool, k).await, ("active".to_string(), 1));
}

#[tokio::test]
async fn calibration_and_filter_run_before_aa_and_pairs() {
    let pool = crate::testdb::fresh_pool().await;
    subject_and_principle(&pool).await;
    for _ in 0..3 {
        let report = tick(&pool, &FreshRunner, ExamPromotion::Active).await;
        assert_eq!((report.aa_pairs, report.pairs_run), (0, 0));
    }
    let next = tick(&pool, &FreshRunner, ExamPromotion::Active).await;
    assert_eq!((next.aa_pairs, next.pairs_run), (EXAM_K, 0));
}

#[tokio::test]
async fn aa_top_up_runs_before_principle_pairs_while_insufficient() {
    let pool = crate::testdb::fresh_pool().await;
    let k = subject_and_principle(&pool).await;
    seed_probe_set(&pool, "research", k, 8, "research").await;
    let runner = winning();
    let first = tick(&pool, &runner, ExamPromotion::Suspended).await;
    assert_eq!((first.aa_pairs, first.pairs_run), (EXAM_K, 0));
    assert!(runner.seen().iter().all(|c| c.principle.is_none()));
    assert_eq!(
        scalar(&pool, "SELECT COUNT(*) FROM area_exam_results").await,
        0
    );
    seed_aa_pass(&pool, "research").await;
    let second = tick(&pool, &runner, ExamPromotion::Suspended).await;
    assert!(second.pairs_run > 0);
    assert_eq!(second.aa_pairs, 0);
}
