//! Probe tasks written per principle (design D13): one generator run, up to [`GEN_CANDIDATES`]
//! tasks that never name the principle, each with graded checks and a decision question. A set
//! belongs to the hash of the principle's text; changed text invalidates it.

use sqlx::SqlitePool;

use super::{
    ANSWER_TOKEN, Check, CheckKind, EXAM_MIN_CHECKS, EXAM_PROTOCOL_VERSION, ExamRunner, Principle,
    TaskKind, context_hash, exam_subject, parse_checks, retire_task,
};

/// Most tasks one generator run may write.
pub const GEN_CANDIDATES: usize = 12;

/// How every generator prompt starts.
pub(crate) const GENERATOR_PROMPT_HEAD: &str = "You write probe tasks for one working principle.";

/// The hash a task set is stored under.
pub fn principle_text_hash(principle_line: &str) -> String {
    context_hash(principle_line)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetStatus {
    Generated,
    FilteredOut,
    Calibrating,
    Ready,
    NoDiscriminating,
    Superseded,
}

impl SetStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SetStatus::Generated => "generated",
            SetStatus::FilteredOut => "filtered_out",
            SetStatus::Calibrating => "calibrating",
            SetStatus::Ready => "ready",
            SetStatus::NoDiscriminating => "no_discriminating",
            SetStatus::Superseded => "superseded",
        }
    }

    pub fn parse(s: &str) -> Option<SetStatus> {
        match s {
            "generated" => Some(SetStatus::Generated),
            "filtered_out" => Some(SetStatus::FilteredOut),
            "calibrating" => Some(SetStatus::Calibrating),
            "ready" => Some(SetStatus::Ready),
            "no_discriminating" => Some(SetStatus::NoDiscriminating),
            "superseded" => Some(SetStatus::Superseded),
            _ => None,
        }
    }
}

/// A multiple-choice decision whose principle-following option is known in advance (design D15).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DecisionQuestion {
    pub text: String,
    pub options: Vec<String>,
    /// `A` is the first option.
    pub principle_option: char,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub prompt: String,
    pub checks: Vec<Check>,
    pub question: DecisionQuestion,
}

/// Lowercase with whitespace collapsed.
fn collapse(text: &str) -> String {
    text.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The name [`parse_checks`] reads the kind back from.
fn kind_name(kind: &CheckKind) -> &'static str {
    match kind {
        CheckKind::Regex => "regex",
        CheckKind::NotRegex => "not_regex",
        CheckKind::FinalAnswerEquals => "final_answer_equals",
        CheckKind::QuoteInPrompt => "quote_in_prompt",
        CheckKind::TestCase => "test_case",
    }
}

/// The elements of the first top-level JSON array that holds objects; prose and code fences around
/// it are skipped. A top-level object is not an array, so it yields nothing.
fn first_array(output: &str) -> Vec<serde_json::Value> {
    let mut at = 0;
    while let Some(found) = output[at..].find(['[', '{']) {
        let start = at + found;
        let mut stream =
            serde_json::Deserializer::from_str(&output[start..]).into_iter::<serde_json::Value>();
        match stream.next() {
            Some(Ok(serde_json::Value::Array(items))) if items.iter().any(|i| i.is_object()) => {
                return items;
            }
            Some(Ok(serde_json::Value::Object(_))) => break,
            Some(Ok(_)) => at = start + stream.byte_offset(),
            _ => at = start + 1,
        }
    }
    Vec::new()
}

fn valid_question(q: &DecisionQuestion) -> bool {
    let options: std::collections::HashSet<String> =
        q.options.iter().map(|o| collapse(o)).collect();
    (3..=4).contains(&q.options.len())
        && !q.text.trim().is_empty()
        && options.len() == q.options.len()
        && !options.contains("")
        && ('A'..='Z')
            .take(q.options.len())
            .any(|letter| letter == q.principle_option)
}

fn candidate(item: &serde_json::Value, named: &str) -> Option<Candidate> {
    let prompt = item.get("prompt")?.as_str()?.trim();
    let checks = parse_checks(&item.get("checks")?.to_string())?;
    let question: DecisionQuestion = serde_json::from_value(item.get("question")?.clone()).ok()?;
    let names_it = |text: &str| collapse(text).contains(named);
    if prompt.is_empty()
        || checks.len() < EXAM_MIN_CHECKS
        || !valid_question(&question)
        || names_it(prompt)
        || names_it(&question.text)
    {
        return None;
    }
    Some(Candidate {
        prompt: prompt.to_string(),
        checks,
        question,
    })
}

/// The first [`GEN_CANDIDATES`] valid candidates; each is judged on its own (design D13).
pub fn parse_candidates(generator_output: &str, principle_line: &str) -> Vec<Candidate> {
    let named = collapse(principle_line);
    first_array(generator_output)
        .iter()
        .filter_map(|item| candidate(item, &named))
        .take(GEN_CANDIDATES)
        .collect()
}

fn check_vocabulary(kind: TaskKind) -> String {
    match kind {
        TaskKind::Coding => {
            "The tasks are coding tasks in Python. Use test_case checks (spec: the \
             id of a test case), and regex or not_regex checks on the code."
                .to_string()
        }
        TaskKind::Review => "The tasks are review tasks: the prompt holds the work to review. Use \
             regex checks (spec: a pattern the answer must match) and not_regex checks (spec: a \
             pattern it must not match)."
            .to_string(),
        TaskKind::Research => format!(
            "The tasks are research tasks that carry their own source text. The answer ends with a \
             line `{ANSWER_TOKEN} <answer>`. Use final_answer_equals checks (spec: the accepted \
             answers, separated by |), quote_in_prompt checks (spec: a quote of the prompt that \
             supports the answer), and regex or not_regex checks."
        ),
    }
}

/// What the generator run is asked (design D13).
pub fn generator_prompt(kind: TaskKind, principle_line: &str) -> String {
    format!(
        "{GENERATOR_PROMPT_HEAD}\n\n{principle_line}\n\n\
         Write up to {GEN_CANDIDATES} self-contained tasks where following it changes what a good \
         answer looks like. Do not name, quote or hint at the principle in any task or question.\n\n\
         {vocabulary}\n\n\
         Every task needs at least {EXAM_MIN_CHECKS} checks that can be graded without a judge, and \
         one multiple-choice question with 3 or 4 distinct options, asked at the moment the \
         principle matters. `principle_option` is the letter (A is the first option) of the option \
         that follows the principle.\n\n\
         Reply with only a JSON array, each element shaped as:\n\
         {{\"prompt\": \"...\", \"checks\": [{{\"kind\": \"regex\", \"spec\": \"...\"}}], \
         \"question\": {{\"text\": \"...\", \"options\": [\"...\", \"...\", \"...\"], \
         \"principle_option\": \"B\"}}}}",
        vocabulary = check_vocabulary(kind),
    )
}

/// The principle as the knowledge row has it now.
async fn principle_row(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<Principle>> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT title, body FROM knowledge WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(title, body)| Principle { id, title, body }))
}

/// The area's principle while it is active and on trial.
pub(super) async fn principle_on_trial(
    pool: &SqlitePool,
    area: &str,
    knowledge_id: i64,
) -> sqlx::Result<Option<Principle>> {
    let on_trial: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM knowledge
         WHERE id = ? AND scope_kind = 'area' AND scope_id = ? AND status = 'active' AND trial = 1",
    )
    .bind(knowledge_id)
    .bind(area)
    .fetch_optional(pool)
    .await?;
    match on_trial {
        Some(id) => principle_row(pool, id).await,
        None => Ok(None),
    }
}

async fn status_of(
    pool: &SqlitePool,
    knowledge_id: i64,
    hash: &str,
) -> sqlx::Result<Option<SetStatus>> {
    let status: Option<String> = sqlx::query_scalar(
        "SELECT status FROM area_exam_task_sets WHERE knowledge_id = ? AND principle_hash = ?",
    )
    .bind(knowledge_id)
    .bind(hash)
    .fetch_optional(pool)
    .await?;
    Ok(status.as_deref().and_then(SetStatus::parse))
}

/// The status of the set written for the principle's CURRENT text.
pub async fn set_status(pool: &SqlitePool, knowledge_id: i64) -> sqlx::Result<Option<SetStatus>> {
    let Some(principle) = principle_row(pool, knowledge_id).await? else {
        return Ok(None);
    };
    status_of(pool, knowledge_id, &principle_text_hash(&principle.line())).await
}

/// Retires the tasks and sets written for any other text of the principle. The tasks go first, so
/// an interrupted pass is redone.
async fn supersede_other_texts(
    pool: &SqlitePool,
    knowledge_id: i64,
    hash: &str,
) -> sqlx::Result<()> {
    let stale: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM area_exam_tasks
         WHERE knowledge_id = ? AND principle_hash <> ? AND retired_at IS NULL",
    )
    .bind(knowledge_id)
    .bind(hash)
    .fetch_all(pool)
    .await?;
    for task in stale {
        retire_task(pool, task, "principle_changed").await?;
    }
    sqlx::query(
        "UPDATE area_exam_task_sets SET status = ?, updated_at = ?
         WHERE knowledge_id = ? AND principle_hash <> ? AND status <> ?",
    )
    .bind(SetStatus::Superseded.as_str())
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(knowledge_id)
    .bind(hash)
    .bind(SetStatus::Superseded.as_str())
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Debug)]
pub enum GenOutcome {
    Generated {
        candidates: usize,
    },
    /// The current text already has a set, or the row cannot be examined.
    NotNeeded,
    /// The run failed or wrote no valid candidate; nothing is stored, the next visit retries.
    Infra(String),
}

/// Generates the task set of the principle's current text when it has none (design D13). The
/// generator runs on the area's subject with no principle block.
pub async fn ensure_task_set(
    pool: &SqlitePool,
    runner: &dyn ExamRunner,
    area: &str,
    knowledge_id: i64,
) -> sqlx::Result<GenOutcome> {
    let Some(principle) = principle_on_trial(pool, area, knowledge_id).await? else {
        return Ok(GenOutcome::NotNeeded);
    };
    let line = principle.line();
    let hash = principle_text_hash(&line);
    supersede_other_texts(pool, knowledge_id, &hash).await?;
    if status_of(pool, knowledge_id, &hash)
        .await?
        .is_some_and(|s| s != SetStatus::Superseded)
    {
        return Ok(GenOutcome::NotNeeded);
    }
    let Some(subject) = exam_subject(pool, area).await? else {
        return Ok(GenOutcome::NotNeeded);
    };
    // An area is named after its kind of work; any other area is examined as research.
    let kind = TaskKind::parse(area).unwrap_or(TaskKind::Research);
    let output = match runner
        .run(&subject, None, &generator_prompt(kind, &line))
        .await
    {
        Ok(output) => output,
        Err(why) => return Ok(GenOutcome::Infra(why)),
    };
    let candidates = parse_candidates(&output.text, &line);
    if candidates.is_empty() {
        return Ok(GenOutcome::Infra(
            "the generator wrote no valid task".to_string(),
        ));
    }

    let audit = output.audit.unwrap_or_default();
    let now = chrono::Utc::now().to_rfc3339();
    let mut tx = crate::storage::begin_write(pool).await?;
    // A text that returns to an earlier wording reuses that wording's superseded row.
    let written = sqlx::query(
        "INSERT INTO area_exam_task_sets
           (knowledge_id, principle_hash, status, generator_runner, generator_model,
            protocol_version, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (knowledge_id, principle_hash) DO UPDATE SET
           status = excluded.status, notice_sent = 0, filter_net = NULL,
           generator_runner = excluded.generator_runner,
           generator_model = excluded.generator_model,
           protocol_version = excluded.protocol_version,
           created_at = excluded.created_at, updated_at = excluded.updated_at
         WHERE area_exam_task_sets.status = 'superseded'",
    )
    .bind(knowledge_id)
    .bind(&hash)
    .bind(SetStatus::Generated.as_str())
    .bind(audit.runner)
    .bind(audit.model)
    .bind(EXAM_PROTOCOL_VERSION)
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if written == 0 {
        return Ok(GenOutcome::NotNeeded);
    }
    for c in &candidates {
        let checks: Vec<serde_json::Value> = c
            .checks
            .iter()
            .map(|check| serde_json::json!({"kind": kind_name(&check.kind),"spec": check.spec}))
            .collect();
        let question = serde_json::json!(c.question);
        sqlx::query(
            "INSERT INTO area_exam_tasks
               (area, kind, prompt, answer_key, created_at, knowledge_id, principle_hash, checks,
                decision_question)
             VALUES (?, ?, ?, '{}', ?, ?, ?, ?, ?)",
        )
        .bind(area)
        .bind(kind.as_str())
        .bind(&c.prompt)
        .bind(&now)
        .bind(knowledge_id)
        .bind(&hash)
        .bind(serde_json::Value::Array(checks).to_string())
        .bind(question.to_string())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(GenOutcome::Generated {
        candidates: candidates.len(),
    })
}
