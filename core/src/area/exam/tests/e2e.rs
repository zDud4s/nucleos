//! Protocol v3 end to end, driven only through `run_due`: generate, filter, calibrate, pair and
//! apply the verdict.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::kit::{
    Call, KitRunner, Reply, candidate_json, seed_aa_fail, seed_aa_pass, seed_probe_set,
};
use super::*;

const P1: &str = "Cite the source";
const P2: &str = "Check the claim";
/// More ticks than any of the flows below needs.
const TICKS: usize = 40;

/// Plays the subject on tasks it generates itself. A principle's pairs are won by the arm that holds
/// it until `phase_two` is set, then by the arm that does not.
struct FlowRunner {
    phase_two: Arc<AtomicBool>,
    /// Whether the principle changes the answer to the decision questions.
    changes_decisions: bool,
    /// Calls without the principle so far, per task prompt: the first `CAL_RUNS` are calibration.
    base: Mutex<HashMap<String, u32>>,
}

impl FlowRunner {
    fn new(changes_decisions: bool) -> Self {
        Self {
            phase_two: Arc::default(),
            changes_decisions,
            base: Mutex::default(),
        }
    }

    fn reply(&self, principle: Option<&Principle>, task_prompt: &str) -> String {
        if task_prompt.starts_with(crate::area::exam::taskgen::GENERATOR_PROMPT_HEAD) {
            // The two principles' tasks must not share a prompt.
            let owner = if task_prompt.contains(P1) { "p1" } else { "p2" };
            let candidates: Vec<serde_json::Value> = (1..=GEN_CANDIDATES)
                .map(|i| {
                    let mut candidate = candidate_json(i);
                    candidate["prompt"] =
                        json!(format!("scenario {i} of {owner}: what do you do?"));
                    candidate
                })
                .collect();
            return serde_json::Value::Array(candidates).to_string();
        }
        if task_prompt.starts_with(crate::area::exam::filter::FILTER_PROMPT_HEAD) {
            let follows = self.changes_decisions && principle.is_some();
            return if follows { "B" } else { "A" }.to_string();
        }
        let i: String = task_prompt
            .split("scenario ")
            .nth(1)
            .expect("a generated task prompt")
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        let passing = |n: usize| {
            let tokens: Vec<String> = (1..=n).map(|k| format!("ok-{i}-{k}")).collect();
            tokens.join(" ")
        };
        if principle.is_none() {
            let mut base = self.base.lock().unwrap();
            let seen = base.entry(task_prompt.to_string()).or_default();
            *seen += 1;
            if *seen <= CAL_RUNS {
                return passing(2);
            }
        }
        if principle.is_some() != self.phase_two.load(Ordering::SeqCst) {
            passing(5)
        } else {
            "nope".to_string()
        }
    }
}

#[async_trait::async_trait]
impl ExamRunner for FlowRunner {
    async fn run(
        &self,
        subject: &str,
        principle: Option<&Principle>,
        task_prompt: &str,
    ) -> Result<ExamOutput, String> {
        Ok(ExamOutput {
            text: self.reply(principle, task_prompt),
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

async fn research() -> sqlx::SqlitePool {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "subject", Some("research"), "package").await;
    pool
}

async fn tick(pool: &sqlx::SqlitePool, runner: &dyn ExamRunner) -> ExamReport {
    run_due_live(pool, runner, &FakeExec::panicking(), Utc::now(), &|_| true)
        .await
        .unwrap()
}

async fn scalar(pool: &sqlx::SqlitePool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn of_row(pool: &sqlx::SqlitePool, sql: &'static str, knowledge_id: i64) -> i64 {
    sqlx::query_scalar(sql)
        .bind(knowledge_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn pairs_of(pool: &sqlx::SqlitePool, knowledge_id: i64) -> i64 {
    of_row(
        pool,
        "SELECT COUNT(DISTINCT pair_seq) FROM area_exam_results WHERE knowledge_id = ?",
        knowledge_id,
    )
    .await
}

/// (decision, wins, losses, applied) of every verdict row, oldest principle first.
async fn verdicts(pool: &sqlx::SqlitePool) -> Vec<(String, i64, i64, i64)> {
    sqlx::query_as(
        "SELECT decision, wins, losses, applied FROM area_exam_verdicts ORDER BY knowledge_id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn v3_drives_one_principle_to_promote_and_one_to_expire() {
    let pool = research().await;
    let p1 = trial_row(&pool, "research", P1).await;
    let p2 = trial_row(&pool, "research", P2).await;
    seed_aa_pass(&pool, "research").await;
    let aa_rows = scalar(&pool, "SELECT COUNT(*) FROM area_exam_aa_runs").await;
    let runner = FlowRunner::new(true);

    let mut promoted = 0;
    for _ in 0..TICKS {
        promoted += tick(&pool, &runner).await.promoted;
        if promoted == 1 {
            break;
        }
    }
    assert_eq!(promoted, 1);
    runner.phase_two.store(true, Ordering::SeqCst);
    let mut expired = 0;
    for _ in 0..TICKS {
        expired += tick(&pool, &runner).await.expired;
        if expired == 1 {
            break;
        }
    }
    assert_eq!(expired, 1);

    assert_eq!(row_state(&pool, p1).await, ("active".to_string(), 0));
    assert_ne!(row_status(&pool, p2).await, "active");
    assert_eq!(
        verdicts(&pool).await,
        vec![("promote".into(), 7, 0, 1), ("expire".into(), 0, 3, 1)]
    );
    assert_eq!(
        (pairs_of(&pool, p1).await, pairs_of(&pool, p2).await),
        (7, 3)
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT COUNT(*) FROM area_exam_results
             WHERE invalidated_at IS NULL
               AND (pair_seq IS NULL OR pair_order IS NULL OR arm_pos IS NULL OR seed IS NULL
                    OR context_hash IS NULL OR kind IS NULL OR checks_total IS NULL)"
        )
        .await,
        0
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT COUNT(*) FROM area_exam_results r
             JOIN area_exam_tasks t ON t.id = r.task_id
             LEFT JOIN area_exam_task_sets s
               ON s.knowledge_id = r.knowledge_id AND s.principle_hash = t.principle_hash
             WHERE t.knowledge_id <> r.knowledge_id OR s.knowledge_id IS NULL"
        )
        .await,
        0
    );
    for sql in [
        "SELECT COUNT(*) FROM area_exam_infra_failures",
        "SELECT COUNT(*) FROM decisions",
    ] {
        assert_eq!(scalar(&pool, sql).await, 0, "{sql}");
    }
    assert_eq!(
        scalar(&pool, "SELECT COUNT(*) FROM area_exam_aa_runs").await,
        aa_rows
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT COUNT(*) FROM area_exam_task_sets WHERE status = 'ready'"
        )
        .await,
        2
    );
    for id in [p1, p2] {
        let candidates = of_row(
            &pool,
            "SELECT COUNT(*) FROM area_exam_tasks WHERE knowledge_id = ?",
            id,
        )
        .await;
        let answers = of_row(
            &pool,
            "SELECT COUNT(*) FROM area_exam_filter_answers WHERE knowledge_id = ?",
            id,
        )
        .await;
        let calibrations = of_row(
            &pool,
            "SELECT COUNT(*) FROM area_exam_calibration_runs c
             JOIN area_exam_tasks t ON t.id = c.task_id WHERE t.knowledge_id = ?",
            id,
        )
        .await;
        assert_eq!((candidates, answers, calibrations), (12, 24, 36));
    }
}

#[tokio::test]
async fn a_principle_that_does_not_change_decisions_expires_without_a_paired_exam() {
    let pool = research().await;
    let k = trial_row(&pool, "research", P1).await;
    seed_aa_pass(&pool, "research").await;
    let runner = FlowRunner::new(false);
    let (mut expired, mut notices) = (0, Vec::new());
    for _ in 0..4 {
        let report = tick(&pool, &runner).await;
        expired += report.expired;
        notices.extend(report.notices);
    }
    assert_eq!(expired, 1);
    assert_eq!(notices.len(), 1);
    assert_ne!(row_status(&pool, k).await, "active");
    assert_eq!(
        scalar(
            &pool,
            "SELECT COUNT(*) FROM knowledge_events WHERE note LIKE '%does not change decisions%'"
        )
        .await,
        1
    );
    for sql in [
        "SELECT COUNT(*) FROM area_exam_calibration_runs",
        "SELECT COUNT(*) FROM area_exam_results",
        "SELECT COUNT(*) FROM area_exam_verdicts",
    ] {
        assert_eq!(scalar(&pool, sql).await, 0, "{sql}");
    }
}

#[tokio::test]
async fn a_blocked_gate_applies_nothing_end_to_end() {
    let pool = research().await;
    let p1 = trial_row(&pool, "research", P1).await;
    let p2 = trial_row(&pool, "research", P2).await;
    seed_aa_fail(&pool, "research").await;
    let runner = FlowRunner::new(true);
    let (mut promoted, mut expired) = (0, 0);
    for _ in 0..TICKS {
        let report = tick(&pool, &runner).await;
        promoted += report.promoted;
        expired += report.expired;
        let rows = verdicts(&pool).await.len();
        if rows == 1 {
            runner.phase_two.store(true, Ordering::SeqCst);
        }
        if rows == 2 {
            break;
        }
    }
    assert_eq!((promoted, expired), (0, 0));
    assert_eq!(
        verdicts(&pool).await,
        vec![("promote".into(), 7, 0, 0), ("expire".into(), 0, 3, 0)]
    );
    for id in [p1, p2] {
        assert_eq!(row_state(&pool, id).await, ("active".to_string(), 1));
    }
    assert_eq!(
        scalar(
            &pool,
            "SELECT COUNT(*) FROM decisions WHERE status = 'open' AND question LIKE '%A/A check%'"
        )
        .await,
        1
    );
    assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM decisions").await, 1);
    assert_eq!(
        (pairs_of(&pool, p1).await, pairs_of(&pool, p2).await),
        (7, 3)
    );
}

#[tokio::test]
async fn the_v2_history_stays_readable_and_uncounted() {
    let pool = research().await;
    let k = trial_row(&pool, "research", P1).await;
    let tasks = seed_probe_set(&pool, "research", k, 20, "research").await;
    seed_aa_pass(&pool, "research").await;
    // A v2 pair that would count against the principle.
    for (condition, score) in [("with", 0.0), ("without", 1.0)] {
        sqlx::query(
            "INSERT INTO area_exam_results
               (knowledge_id, task_id, round, condition, score, created_at, protocol_version)
             VALUES (?, ?, 99, ?, ?, '2026-11-01T00:00:00+00:00', 2)",
        )
        .bind(k)
        .bind(tasks[0])
        .bind(condition)
        .bind(score)
        .execute(&pool)
        .await
        .unwrap();
    }
    assert!(pair_outcomes(&pool, k).await.unwrap().is_empty());
    let runner = KitRunner::new(|c: &Call| {
        if c.principle.is_some() {
            Reply::Right
        } else {
            Reply::Wrong
        }
    });
    let mut promoted = 0;
    for _ in 0..TICKS {
        promoted += tick(&pool, &runner).await.promoted;
        if promoted == 1 {
            break;
        }
    }
    assert_eq!(promoted, 1);
    assert_eq!(pair_outcomes(&pool, k).await.unwrap().len(), 7);
    assert_eq!(verdicts(&pool).await, vec![("promote".into(), 7, 0, 1)]);
    assert_eq!(
        scalar(
            &pool,
            "SELECT COUNT(*) FROM area_exam_results WHERE protocol_version = 2"
        )
        .await,
        2
    );
}

#[tokio::test]
async fn a_tied_exam_ends_inconclusive_with_a_tie_notice_and_the_cap_intact() {
    let pool = research().await;
    let k = trial_row(&pool, "research", P1).await;
    seed_probe_set(&pool, "research", k, 20, "research").await;
    seed_aa_pass(&pool, "research").await;
    let runner = KitRunner::new(|_: &Call| Reply::Right);
    let (mut inconclusive, mut notices) = (0, Vec::new());
    for _ in 0..70 {
        let report = tick(&pool, &runner).await;
        inconclusive += report.inconclusive;
        notices.extend(report.notices);
        if inconclusive == 1 {
            break;
        }
    }
    assert_eq!(inconclusive, 1);
    assert_eq!(pairs_of(&pool, k).await, 60);
    assert_eq!(notices.iter().filter(|n| n.contains("tied in")).count(), 1);
    assert_ne!(row_status(&pool, k).await, "active");
}
