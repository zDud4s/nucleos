//! Fixtures of the v3 exam: a scripted runner whose replies pass a chosen number of checks, and
//! seeders for probe tasks, v3 pairs and A/A pairs.

#![allow(dead_code)] // The tests of the later v3 tasks use these.

use super::*;

const CHECKS: u32 = 5;
const NOW: &str = "2026-12-01T00:00:00+00:00";

/// What one call to [`KitRunner`] was asked.
#[derive(Debug, Clone)]
pub(super) struct Call {
    /// 1-based, over all calls.
    pub n: usize,
    /// The `i` of "question i" in the prompt; 0 for a generator call.
    pub task_index: usize,
    /// 1-based, over the calls of this task.
    pub nth_for_task: usize,
    pub principle: Option<i64>,
    pub pinned: bool,
    /// A call of the decision filter.
    pub is_filter: bool,
}

pub(super) enum Reply {
    Right,
    Wrong,
    /// Passes this many of the task's checks.
    Partial(u32),
    Empty,
    Infra(String),
    /// A right answer whose audit reports another context.
    SkewedContext,
    /// A generator reply holding this many valid candidates.
    Generated(usize),
    /// A one-letter reply to a decision question.
    Letter(char),
    /// This text as it is.
    Text(String),
}

/// The `i`-th valid candidate of a generator reply.
pub(super) fn candidate_json(i: usize) -> serde_json::Value {
    let checks: Vec<_> = (1..=CHECKS)
        .map(|k| json!({"kind": "regex", "spec": format!("ok-{i}-{k}")}))
        .collect();
    json!({
        "prompt": format!("scenario {i}: a file arrives, what do you do?"),
        "checks": checks,
        "question": {"text": "What comes first?", "options": ["read", "check", "ship"],
                     "principle_option": "B"},
    })
}

type Script = Box<dyn Fn(&Call) -> Reply + Send + Sync>;

pub(super) struct KitRunner {
    script: Script,
    seen: std::sync::Mutex<Vec<Call>>,
}

impl KitRunner {
    pub(super) fn new(f: impl Fn(&Call) -> Reply + Send + Sync + 'static) -> Self {
        Self {
            script: Box::new(f),
            seen: Default::default(),
        }
    }

    pub(super) fn calls(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    pub(super) fn seen(&self) -> Vec<Call> {
        self.seen.lock().unwrap().clone()
    }

    fn answer(
        &self,
        subject: &str,
        principle: Option<&Principle>,
        task_prompt: &str,
        pinned: bool,
    ) -> Result<ExamOutput, String> {
        let generator = task_prompt.starts_with(crate::area::exam::taskgen::GENERATOR_PROMPT_HEAD);
        let task_index = if generator {
            0
        } else {
            task_prompt
                .split_once("question ")
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .and_then(|i| i.parse().ok())
                .expect("a kit task prompt")
        };
        let call = {
            let mut seen = self.seen.lock().unwrap();
            let call = Call {
                n: seen.len() + 1,
                task_index,
                nth_for_task: seen.iter().filter(|c| c.task_index == task_index).count() + 1,
                principle: principle.map(|p| p.id),
                pinned,
                is_filter: task_prompt.starts_with(crate::area::exam::filter::FILTER_PROMPT_HEAD),
            };
            seen.push(call.clone());
            call
        };
        let passing = |n: u32| {
            let tokens: Vec<String> = (1..=n).map(|k| format!("ok-{task_index}-{k}")).collect();
            format!("reasoning\n{}", tokens.join(" "))
        };
        let mut context = context_hash(task_prompt);
        let text = match (self.script)(&call) {
            Reply::Right => passing(CHECKS),
            Reply::SkewedContext => {
                context = context_hash(&format!("skewed {task_prompt}"));
                passing(CHECKS)
            }
            Reply::Partial(n) => passing(n.min(CHECKS)),
            Reply::Wrong => "nope".to_string(),
            Reply::Empty => String::new(),
            Reply::Letter(letter) => letter.to_string(),
            Reply::Text(text) => text,
            Reply::Infra(why) => return Err(why),
            Reply::Generated(n) => {
                serde_json::Value::Array((0..n).map(candidate_json).collect()).to_string()
            }
        };
        Ok(ExamOutput {
            text,
            run_id: None,
            audit: Some(LaunchAudit {
                subject: subject.to_string(),
                principle_id: principle.map(|p| p.id),
                principle_hash: principle.map(|p| context_hash(&p.line())),
                runner: Some("kit".to_string()),
                model: Some("kit-model".to_string()),
                effort: None,
                prompt_hash: context_hash(&format!("{}:{task_prompt}", principle.is_some())),
                context_hash: context,
            }),
        })
    }
}

#[async_trait::async_trait]
impl ExamRunner for KitRunner {
    async fn run(
        &self,
        subject: &str,
        principle: Option<&Principle>,
        task_prompt: &str,
    ) -> Result<ExamOutput, String> {
        self.answer(subject, principle, task_prompt, false)
    }

    async fn run_pinned(
        &self,
        subject: &str,
        principle: Option<&Principle>,
        task_prompt: &str,
        pin: Option<&PairPin>,
    ) -> Result<ExamOutput, String> {
        self.answer(subject, principle, task_prompt, pin.is_some())
    }
}

/// The hash of the principle as the knowledge row has it now.
async fn principle_hash_of(pool: &sqlx::SqlitePool, knowledge_id: i64) -> String {
    let (title, body): (String, String) =
        sqlx::query_as("SELECT title, body FROM knowledge WHERE id = ?")
            .bind(knowledge_id)
            .fetch_one(pool)
            .await
            .unwrap();
    let principle = Principle {
        id: knowledge_id,
        title,
        body,
    };
    context_hash(&principle.line())
}

async fn seed_set(
    pool: &sqlx::SqlitePool,
    area: &str,
    knowledge_id: i64,
    n: usize,
    kind: &str,
    status: &str,
    calibrated_at: Option<&str>,
) -> Vec<i64> {
    let hash = principle_hash_of(pool, knowledge_id).await;
    sqlx::query(
        "INSERT INTO area_exam_task_sets
           (knowledge_id, principle_hash, status, protocol_version, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT (knowledge_id, principle_hash) DO UPDATE SET status = excluded.status",
    )
    .bind(knowledge_id)
    .bind(&hash)
    .bind(status)
    .bind(EXAM_PROTOCOL_VERSION)
    .bind(NOW)
    .bind(NOW)
    .execute(pool)
    .await
    .unwrap();
    // A coding task without test cases reads as unscorable, so coding seeds carry one.
    let answer_key = match kind {
        "coding" => json!({"language": "python", "tests": [{"input": "1", "expected": "1"}]}),
        _ => json!({}),
    };
    let mut ids = Vec::new();
    for i in 0..n {
        let checks: Vec<_> = (1..=CHECKS)
            .map(|k| json!({"kind": "regex", "spec": format!("ok-{i}-{k}")}))
            .collect();
        // The text names the task, so the kit can tell the filter's calls apart.
        let text = format!("which for question {i} ?");
        let question = json!({"text": text, "options": ["A", "B"], "principle_option": "B"});
        let id = sqlx::query(
            "INSERT INTO area_exam_tasks
               (area, kind, prompt, answer_key, created_at, calibrated_at, knowledge_id,
                principle_hash, checks, decision_question)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(area)
        .bind(kind)
        .bind(format!("question {i} [source: quote-{i}]"))
        .bind(answer_key.to_string())
        .bind(NOW)
        .bind(calibrated_at)
        .bind(knowledge_id)
        .bind(&hash)
        .bind(serde_json::Value::Array(checks).to_string())
        .bind(question.to_string())
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid();
        ids.push(id);
    }
    ids
}

/// A `ready` probe set of the principle with `n_admitted` calibrated tasks; returns their ids.
pub(super) async fn seed_probe_set(
    pool: &sqlx::SqlitePool,
    area: &str,
    knowledge_id: i64,
    n_admitted: usize,
    kind: &str,
) -> Vec<i64> {
    seed_set(
        pool,
        area,
        knowledge_id,
        n_admitted,
        kind,
        "ready",
        Some(NOW),
    )
    .await
}

/// A `generated` set of `n` research candidates that no calibration admitted yet.
pub(super) async fn seed_unadmitted_candidates(
    pool: &sqlx::SqlitePool,
    area: &str,
    knowledge_id: i64,
    n: usize,
) -> Vec<i64> {
    seed_set(pool, area, knowledge_id, n, "research", "generated", None).await
}

/// The two valid v3 rows of one pair, on a task of the principle's current set (a bare admitted one
/// is created when the set has none); the arm `order` runs first has `arm_pos` 1.
pub(super) async fn seed_v3_pair(
    pool: &sqlx::SqlitePool,
    knowledge_id: i64,
    pair_seq: i64,
    order: PairOrder,
    kind: &str,
    with_score: f64,
    without_score: f64,
) {
    let current: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM area_exam_tasks WHERE knowledge_id = ? AND principle_hash = ?
         ORDER BY id LIMIT 1",
    )
    .bind(knowledge_id)
    .bind(principle_hash_of(pool, knowledge_id).await)
    .fetch_optional(pool)
    .await
    .unwrap();
    let task_id = match current {
        Some(id) => id,
        None => {
            let area: String = sqlx::query_scalar("SELECT scope_id FROM knowledge WHERE id = ?")
                .bind(knowledge_id)
                .fetch_one(pool)
                .await
                .unwrap();
            seed_probe_set(pool, &area, knowledge_id, 1, kind).await[0]
        }
    };
    seed_v3_pair_on_task(
        pool,
        knowledge_id,
        task_id,
        pair_seq,
        order,
        kind,
        with_score,
        without_score,
    )
    .await;
}

/// [`seed_v3_pair`] on a chosen task.
#[allow(clippy::too_many_arguments)]
pub(super) async fn seed_v3_pair_on_task(
    pool: &sqlx::SqlitePool,
    knowledge_id: i64,
    task_id: i64,
    pair_seq: i64,
    order: PairOrder,
    kind: &str,
    with_score: f64,
    without_score: f64,
) {
    let principle = principle_hash_of(pool, knowledge_id).await;
    let mut arms = [("with", with_score), ("without", without_score)];
    if order == PairOrder::WithoutFirst {
        arms.reverse();
    }
    for (arm_pos, (condition, score)) in (1_i64..).zip(arms) {
        sqlx::query(
            "INSERT INTO area_exam_results
               (knowledge_id, task_id, round, condition, score, created_at, protocol_version,
                subject_agent_id, principle_knowledge_id, principle_hash, runner, model,
                prompt_hash, pair_seq, pair_order, arm_pos, seed, context_hash, kind)
             VALUES (?, ?, 1, ?, ?, ?, ?, 'subject', ?, ?, 'kit', 'kit-model', ?, ?, ?, ?, 0, ?, ?)",
        )
        .bind(knowledge_id)
        .bind(task_id)
        .bind(condition)
        .bind(score)
        .bind(NOW)
        .bind(EXAM_PROTOCOL_VERSION)
        .bind(knowledge_id)
        .bind((condition == "with").then_some(&principle))
        .bind(format!("prompt-{condition}"))
        .bind(pair_seq)
        .bind(order.as_str())
        .bind(arm_pos)
        .bind(context_hash(kind))
        .bind(kind)
        .execute(pool)
        .await
        .unwrap();
    }
}

/// The two valid runs of one A/A pair, in run order.
#[allow(clippy::too_many_arguments)]
pub(super) async fn seed_aa_pair(
    pool: &sqlx::SqlitePool,
    area: &str,
    pair_seq: i64,
    task_id: i64,
    first_score: f64,
    second_score: f64,
    runner: &str,
    model: &str,
) {
    for (arm_pos, score) in [(1_i64, first_score), (2, second_score)] {
        sqlx::query(
            "INSERT INTO area_exam_aa_runs
               (area, pair_seq, arm_pos, run_order, seed, task_id, score, runner, model,
                prompt_hash, context_hash, protocol_version, created_at)
             VALUES (?, ?, ?, ?, 0, ?, ?, ?, ?, 'prompt', 'context', ?, ?)",
        )
        .bind(area)
        .bind(pair_seq)
        .bind(arm_pos)
        .bind(arm_pos)
        .bind(task_id)
        .bind(score)
        .bind(runner)
        .bind(model)
        .bind(EXAM_PROTOCOL_VERSION)
        .bind(NOW)
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn seed_aa(pool: &sqlx::SqlitePool, area: &str, pairs: i64, first_wins: i64) {
    for seq in 1..=pairs {
        let (first, second) = if seq <= first_wins {
            (1.0, 0.0)
        } else {
            (0.0, 1.0)
        };
        seed_aa_pair(pool, area, seq, seq, first, second, "kit", "kit-model").await;
    }
}

/// 40 discordant pairs split evenly between the two run positions.
pub(super) async fn seed_aa_pass(pool: &sqlx::SqlitePool, area: &str) {
    seed_aa(pool, area, 40, 20).await;
}

/// 30 discordant pairs, 26 won by the first run.
pub(super) async fn seed_aa_fail(pool: &sqlx::SqlitePool, area: &str) {
    seed_aa(pool, area, 30, 26).await;
}
