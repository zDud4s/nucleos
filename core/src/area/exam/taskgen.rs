//! Probe tasks written per principle (design D13): one generator run, up to [`GEN_CANDIDATES`]
//! tasks that never name the principle, each with graded checks and a decision question. A set
//! belongs to the hash of the principle's text; changed text invalidates it.

use sqlx::SqlitePool;

use super::{
    ANSWER_TOKEN, Check, CheckKind, EXAM_MIN_CHECKS, EXAM_PROTOCOL_VERSION, ExamRunner, Principle,
    TaskKind, context_hash, exam_subject, key_is_mechanical, parse_checks, retire_task,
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
    /// What the task is stored with: the test cases of a coding task, else an empty object.
    pub answer_key: serde_json::Value,
}

/// The key of a coding candidate. `None` when `coding.rs` could not score it: malformed test
/// cases, or fewer gradable items than [`EXAM_MIN_CHECKS`].
fn coding_key(item: &serde_json::Value, checks: &[Check]) -> Option<serde_json::Value> {
    let tests = item.get("tests")?.as_array()?;
    let others = checks
        .iter()
        .filter(|c| c.kind != CheckKind::TestCase)
        .count();
    let key = serde_json::json!({"language": "python", "tests": tests});
    (key_is_mechanical(TaskKind::Coding, &key) && tests.len() + others >= EXAM_MIN_CHECKS)
        .then_some(key)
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

fn candidate(item: &serde_json::Value, named: &str, kind: TaskKind) -> Option<Candidate> {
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
    let answer_key = match kind {
        TaskKind::Coding => coding_key(item, &checks)?,
        TaskKind::Review | TaskKind::Research => serde_json::json!({}),
    };
    Some(Candidate {
        prompt: prompt.to_string(),
        checks,
        question,
        answer_key,
    })
}

/// The first [`GEN_CANDIDATES`] valid candidates; each is judged on its own (design D13).
pub fn parse_candidates(
    generator_output: &str,
    principle_line: &str,
    kind: TaskKind,
) -> Vec<Candidate> {
    let named = collapse(principle_line);
    first_array(generator_output)
        .iter()
        .filter_map(|item| candidate(item, &named, kind))
        .take(GEN_CANDIDATES)
        .collect()
}

fn check_vocabulary(kind: TaskKind) -> String {
    match kind {
        TaskKind::Coding => format!(
            "The tasks are coding tasks in Python. Use test_case checks (spec: the \
             id of a test case), and regex or not_regex checks on the code. Every task prompt asks \
             for one complete Python program that reads stdin and prints to stdout, given in a \
             single fenced code block. Every task has `tests`: each one is the text given on stdin \
             (input) and the exact text the program must print (expected). The number of tests plus \
             the number of checks other than test_case must be at least {EXAM_MIN_CHECKS}."
        ),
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
    let tests = match kind {
        TaskKind::Coding => ", \"tests\": [{\"input\": \"...\", \"expected\": \"...\"}]",
        TaskKind::Review | TaskKind::Research => "",
    };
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
         \"principle_option\": \"B\"}}{tests}}}",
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

/// The status of the set written for the principle's CURRENT text. A set holding a task that can
/// never be scored reads as superseded, whatever is stored, so the exam writes it again.
pub async fn set_status(pool: &SqlitePool, knowledge_id: i64) -> sqlx::Result<Option<SetStatus>> {
    let Some(principle) = principle_row(pool, knowledge_id).await? else {
        return Ok(None);
    };
    let hash = principle_text_hash(&principle.line());
    let status = status_of(pool, knowledge_id, &hash).await?;
    if status.is_none() {
        return Ok(None);
    }
    let area: Option<String> = sqlx::query_scalar(
        "SELECT scope_id FROM knowledge
         WHERE id = ? AND scope_kind = 'area' AND status = 'active' AND trial = 1",
    )
    .bind(knowledge_id)
    .fetch_optional(pool)
    .await?;
    if let Some(area) = area
        && !unscorable_tasks(pool, &area, knowledge_id, &hash)
            .await?
            .is_empty()
    {
        return Ok(Some(SetStatus::Superseded));
    }
    Ok(status)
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

/// An area is named after its kind of work; any other area is examined as research.
fn area_kind(area: &str) -> TaskKind {
    TaskKind::parse(area).unwrap_or(TaskKind::Research)
}

/// The unretired coding tasks of a coding area's set that no test run can score (sets stored
/// without their test cases).
async fn unscorable_tasks(
    pool: &SqlitePool,
    area: &str,
    knowledge_id: i64,
    hash: &str,
) -> sqlx::Result<Vec<i64>> {
    if area_kind(area) != TaskKind::Coding {
        return Ok(Vec::new());
    }
    let live: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, answer_key FROM area_exam_tasks
         WHERE knowledge_id = ? AND principle_hash = ? AND kind = 'coding' AND retired_at IS NULL",
    )
    .bind(knowledge_id)
    .bind(hash)
    .fetch_all(pool)
    .await?;
    Ok(live
        .into_iter()
        .filter(|(_, key)| {
            !serde_json::from_str(key).is_ok_and(|key| key_is_mechanical(TaskKind::Coding, &key))
        })
        .map(|(id, _)| id)
        .collect())
}

/// Retires the unscorable tasks and supersedes their set. The set goes first: an interrupted pass
/// still finds the tasks.
async fn retire_unscorable(
    pool: &SqlitePool,
    area: &str,
    knowledge_id: i64,
    hash: &str,
) -> sqlx::Result<()> {
    let broken = unscorable_tasks(pool, area, knowledge_id, hash).await?;
    if broken.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE area_exam_task_sets SET status = ?, updated_at = ?
         WHERE knowledge_id = ? AND principle_hash = ?",
    )
    .bind(SetStatus::Superseded.as_str())
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(knowledge_id)
    .bind(hash)
    .execute(pool)
    .await?;
    for task in broken {
        retire_task(pool, task, "unscorable").await?;
    }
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
    retire_unscorable(pool, area, knowledge_id, &hash).await?;
    if status_of(pool, knowledge_id, &hash)
        .await?
        .is_some_and(|s| s != SetStatus::Superseded)
    {
        return Ok(GenOutcome::NotNeeded);
    }
    let Some(subject) = exam_subject(pool, area).await? else {
        return Ok(GenOutcome::NotNeeded);
    };
    let kind = area_kind(area);
    let output = match runner
        .run(&subject, None, &generator_prompt(kind, &line))
        .await
    {
        Ok(output) => output,
        Err(why) => return Ok(GenOutcome::Infra(why)),
    };
    let candidates = parse_candidates(&output.text, &line, kind);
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
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(area)
        .bind(kind.as_str())
        .bind(&c.prompt)
        .bind(c.answer_key.to_string())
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
