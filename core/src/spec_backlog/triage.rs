//! Batched per-spec triage of the owner's questions (D2).
//!
//! A new question waits in the hidden `triage` status. One cycle groups the pending ones by spec and
//! makes ONE no-tools model call per spec, with the whole spec text, the project notes and the
//! questions the spec already has answered. The model's verdict per question is checked in code:
//!
//! - `answer` is accepted only when `citation.quote` occurs literally (whitespace normalized) in the
//!   named section of the spec or in the project decisions, and only then goes through
//!   `store::answer_question`, so it has exactly the effect of an owner answer. Anything else is `ask`.
//! - `duplicate` must name another question of the same spec, else it is `ask`.
//! - `ask` promotes the row to `open`, with the model's proposed answer when it gave one.
//!
//! A failed attempt backs the spec's questions off; the third failure promotes them to `open` with no
//! proposal, so nothing stays hidden. Nothing is deleted: every close keeps its reason and `reopen`
//! (`triage_rules::reopen`) puts a row back.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::model::{Question, Spec, SpecStatus};
use super::store::{self, StoreError, normalize_question};
use super::triage_rules;

/// Questions of one spec are held this long before their first attempt, so the extractor's burst
/// is one batch.
pub const DEBOUNCE: Duration = Duration::seconds(60);
/// At most this many specs are triaged (one model call each) per cycle.
pub const MAX_SPECS_PER_CYCLE: usize = 5;
/// The third failed attempt promotes a question to `open`.
pub const MAX_FAILURES: i64 = 3;
/// Questions sent in one call; the rest wait for the next cycle.
const MAX_QUESTIONS_PER_CALL: usize = 40;
/// Cap on the spec text in one prompt (chars); the rest is cut at a line boundary.
const MAX_SPEC_CHARS: usize = 120_000;
/// Cap on the project notes in one prompt (chars).
const MAX_NOTES_CHARS: usize = 30_000;
/// A quote shorter than this proves nothing.
const MIN_QUOTE_CHARS: usize = 12;
/// Source label of a citation taken from the project decisions rather than the spec.
pub const NOTES_SECTION: &str = "project decisions";

/// What the cycle needs from the daemon: the spec's text, the project notes, one model call.
#[async_trait::async_trait]
pub trait TriageHost: Send + Sync {
    /// The full text of the spec file, `None` when it cannot be read.
    async fn spec_text(&self, spec: &Spec) -> Option<String>;
    /// The project's memory and decisions (local files), empty when there are none.
    async fn project_notes(&self, spec: &Spec) -> String;
    /// One run with no tools; returns `(run_id, reply text)`.
    async fn run(&self, spec: &Spec, prompt: String) -> Result<(String, String), String>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Citation {
    pub spec_path: String,
    pub section: String,
    pub quote: String,
}

#[derive(Debug, Clone, Deserialize)]
struct Verdict {
    id: String,
    verdict: String,
    #[serde(default)]
    answer: Option<String>,
    #[serde(default)]
    citation: Option<Citation>,
    #[serde(default)]
    duplicate_of: Option<String>,
    #[serde(default)]
    proposed_answer: Option<String>,
}

/// What one cycle did, by outcome.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CycleReport {
    pub specs: usize,
    pub answered: usize,
    pub duplicates: usize,
    pub asked: usize,
    pub failed_attempts: usize,
    pub promoted_after_failures: usize,
    /// Specs an auto-answer reopened; the caller wakes a finish sweep for them.
    pub reopened_specs: Vec<String>,
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339()
}

fn parse_time(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// Puts a question to the owner and returns its id. A spec that already has the same question
/// (after `normalize_question`) open or waiting in triage gets that row's id back instead of a
/// second row: asking twice is one question.
pub async fn add_question(
    pool: &SqlitePool,
    spec_id: &str,
    question: &str,
) -> Result<String, StoreError> {
    add_question_with(pool, spec_id, question, &QuestionDetail::default()).await
}

/// What the extractor knows about a question beyond its text; every field optional.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuestionDetail {
    pub context: Option<String>,
    /// The options as a JSON list of `{label, consequence}`.
    pub options: Option<String>,
    /// The `##` header of the section the question came from.
    pub section: Option<String>,
    pub why_owner: Option<String>,
    /// The recommended option; stored as `proposed_answer`.
    pub proposed: Option<String>,
}

/// [`add_question`] with the extractor's context. A twin keeps its own row and its own fields.
pub async fn add_question_with(
    pool: &SqlitePool,
    spec_id: &str,
    question: &str,
    detail: &QuestionDetail,
) -> Result<String, StoreError> {
    let wanted = normalize_question(question);
    let existing: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, question FROM spec_questions \
         WHERE spec_id = ? AND status IN ('open', 'triage') ORDER BY created_at, id",
    )
    .bind(spec_id)
    .fetch_all(pool)
    .await?;
    if let Some((id, _)) = existing
        .into_iter()
        .find(|(_, text)| normalize_question(text) == wanted)
    {
        return Ok(id);
    }
    let id = store::new_question_id();
    sqlx::query(
        "INSERT INTO spec_questions (id, spec_id, question, status, created_at, \
         context, options, section, why_owner, proposed_answer) \
         VALUES (?, ?, ?, 'open', ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(spec_id)
    .bind(question)
    .bind(Utc::now().to_rfc3339())
    .bind(&detail.context)
    .bind(&detail.options)
    .bind(&detail.section)
    .bind(&detail.why_owner)
    .bind(&detail.proposed)
    .execute(pool)
    .await?;
    Ok(id)
}

/// Adds a question in the hidden `triage` status. The same text (normalized) already open or in
/// triage on the spec is that row, as for `store::add_question`.
pub async fn add_question_to_triage(
    pool: &SqlitePool,
    spec_id: &str,
    question: &str,
    now: DateTime<Utc>,
) -> Result<String, StoreError> {
    add_question_to_triage_with(pool, spec_id, question, &QuestionDetail::default(), now).await
}

/// [`add_question_to_triage`] with the extractor's context; a twin keeps its own row and fields.
pub async fn add_question_to_triage_with(
    pool: &SqlitePool,
    spec_id: &str,
    question: &str,
    detail: &QuestionDetail,
    now: DateTime<Utc>,
) -> Result<String, StoreError> {
    let wanted = normalize_question(question);
    let existing: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, question FROM spec_questions \
         WHERE spec_id = ? AND status IN ('open', 'triage') ORDER BY created_at, id",
    )
    .bind(spec_id)
    .fetch_all(pool)
    .await?;
    if let Some((id, _)) = existing
        .into_iter()
        .find(|(_, text)| normalize_question(text) == wanted)
    {
        return Ok(id);
    }
    let id = store::new_question_id();
    sqlx::query(
        "INSERT INTO spec_questions (id, spec_id, question, status, created_at, \
         context, options, section, why_owner, proposed_answer) \
         VALUES (?, ?, ?, 'triage', ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(spec_id)
    .bind(question)
    .bind(stamp(now))
    .bind(&detail.context)
    .bind(&detail.options)
    .bind(&detail.section)
    .bind(&detail.why_owner)
    .bind(&detail.proposed)
    .execute(pool)
    .await?;
    Ok(id)
}

/// Moves the open backlog of live specs into `triage`, at most `max_specs` specs at a time and only
/// while fewer than that many specs are already waiting. A row the owner reopened, one already
/// triaged (it carries a `triage_run_id`) or one that exhausted its attempts is left alone.
/// Returns how many questions moved.
pub async fn enqueue_backlog(pool: &SqlitePool, max_specs: usize) -> Result<usize, StoreError> {
    let waiting: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT spec_id) FROM spec_questions WHERE status = 'triage'",
    )
    .fetch_one(pool)
    .await?;
    let room = max_specs.saturating_sub(usize::try_from(waiting).unwrap_or(max_specs));
    if room == 0 {
        return Ok(0);
    }
    let specs: Vec<String> = sqlx::query_scalar(
        "SELECT q.spec_id FROM spec_questions q JOIN specs s ON s.id = q.spec_id \
         WHERE q.status = 'open' AND q.reopened_at IS NULL AND q.triage_run_id IS NULL \
         AND q.triage_failures = 0 AND s.status NOT IN ('done', 'abandoned') \
         GROUP BY q.spec_id ORDER BY MAX(s.updated_at) DESC LIMIT ?",
    )
    .bind(i64::try_from(room).unwrap_or(i64::MAX))
    .fetch_all(pool)
    .await?;
    let mut moved = 0;
    for spec_id in specs {
        let result = sqlx::query(
            "UPDATE spec_questions SET status = 'triage' WHERE spec_id = ? AND status = 'open' \
             AND reopened_at IS NULL AND triage_run_id IS NULL AND triage_failures = 0",
        )
        .bind(&spec_id)
        .execute(pool)
        .await?;
        moved += usize::try_from(result.rows_affected()).unwrap_or(0);
    }
    Ok(moved)
}

#[derive(sqlx::FromRow)]
struct PendingRow {
    id: String,
    spec_id: String,
    question: String,
    created_at: String,
    triage_next_at: Option<String>,
}

/// The specs with questions ready for an attempt at `now`, oldest question first, with those
/// questions (capped per call).
async fn ready_batches(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    max_specs: usize,
) -> Result<Vec<(String, Vec<PendingRow>)>, StoreError> {
    let rows: Vec<PendingRow> = sqlx::query_as(
        "SELECT id, spec_id, question, created_at, triage_next_at FROM spec_questions \
         WHERE status = 'triage' ORDER BY created_at, id",
    )
    .fetch_all(pool)
    .await?;
    let mut order: Vec<String> = Vec::new();
    let mut by_spec: HashMap<String, Vec<PendingRow>> = HashMap::new();
    for row in rows {
        let held = parse_time(&row.created_at).is_some_and(|at| now - at < DEBOUNCE);
        let backing_off = row
            .triage_next_at
            .as_deref()
            .and_then(parse_time)
            .is_some_and(|at| at > now);
        if held || backing_off {
            continue;
        }
        if !by_spec.contains_key(&row.spec_id) {
            order.push(row.spec_id.clone());
        }
        by_spec.entry(row.spec_id.clone()).or_default().push(row);
    }
    Ok(order
        .into_iter()
        .take(max_specs)
        .filter_map(|spec_id| {
            let mut rows = by_spec.remove(&spec_id)?;
            rows.truncate(MAX_QUESTIONS_PER_CALL);
            Some((spec_id, rows))
        })
        .collect())
}

/// One cycle: at most `max_specs` model calls, one per spec with ready questions.
pub async fn run_cycle(
    pool: &SqlitePool,
    host: &dyn TriageHost,
    now: DateTime<Utc>,
    max_specs: usize,
) -> Result<CycleReport, StoreError> {
    let mut report = CycleReport::default();
    for (spec_id, rows) in ready_batches(pool, now, max_specs).await? {
        report.specs += 1;
        let ids: Vec<String> = rows.iter().map(|row| row.id.clone()).collect();
        match triage_spec(pool, host, &spec_id, &rows, now, &mut report).await {
            Ok(()) => {}
            Err(reason) => {
                tracing::warn!(spec = %spec_id, %reason, "spec triage attempt failed");
                record_failure(pool, &ids, now, &mut report).await?;
            }
        }
    }
    Ok(report)
}

/// Backoff after the n-th failure: 5 minutes, doubling.
fn backoff(failures: i64) -> Duration {
    Duration::minutes(5 * (1 << (failures - 1).clamp(0, 6)))
}

async fn record_failure(
    pool: &SqlitePool,
    ids: &[String],
    now: DateTime<Utc>,
    report: &mut CycleReport,
) -> Result<(), StoreError> {
    for id in ids {
        let failures: Option<i64> = sqlx::query_scalar(
            "UPDATE spec_questions SET triage_failures = triage_failures + 1 \
             WHERE id = ? AND status = 'triage' RETURNING triage_failures",
        )
        .bind(id)
        .fetch_optional(pool)
        .await?;
        let Some(failures) = failures else { continue };
        report.failed_attempts += 1;
        if failures >= MAX_FAILURES {
            sqlx::query(
                "UPDATE spec_questions SET status = 'open', triage_next_at = NULL WHERE id = ?",
            )
            .bind(id)
            .execute(pool)
            .await?;
            report.promoted_after_failures += 1;
        } else {
            sqlx::query("UPDATE spec_questions SET triage_next_at = ? WHERE id = ?")
                .bind(stamp(now + backoff(failures)))
                .bind(id)
                .execute(pool)
                .await?;
        }
    }
    Ok(())
}

async fn triage_spec(
    pool: &SqlitePool,
    host: &dyn TriageHost,
    spec_id: &str,
    rows: &[PendingRow],
    now: DateTime<Utc>,
    report: &mut CycleReport,
) -> Result<(), String> {
    let spec = store::get_spec(pool, spec_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("spec {spec_id} not found"))?;
    if matches!(spec.status, SpecStatus::Done | SpecStatus::Abandoned) {
        // The finished-spec rule owns these: hand them over as open rows and let it close them.
        for row in rows {
            sqlx::query(
                "UPDATE spec_questions SET status = 'open' WHERE id = ? AND status = 'triage'",
            )
            .bind(&row.id)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
        }
        triage_rules::close_questions_of_spec(pool, spec_id, spec.status)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    let text = host
        .spec_text(&spec)
        .await
        .ok_or_else(|| format!("spec {spec_id} text is not readable"))?;
    let notes = host.project_notes(&spec).await;
    let answered: Vec<Question> = store::list_questions(pool, spec_id)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|q| q.status == "answered")
        .collect();
    let prompt = build_prompt(&spec, &text, &notes, &answered, rows);
    let (run_id, reply) = host.run(&spec, prompt).await?;
    let verdicts = parse_verdicts(&reply)?;
    apply(
        pool, &spec, &text, &notes, rows, verdicts, &run_id, now, report,
    )
    .await
    .map_err(|e| e.to_string())
}

fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let head: String = text.chars().take(max).collect();
    match head.rfind('\n') {
        Some(at) => head[..at].to_owned(),
        None => head,
    }
}

fn build_prompt(
    spec: &Spec,
    text: &str,
    notes: &str,
    answered: &[Question],
    rows: &[PendingRow],
) -> String {
    let mut out = String::new();
    out.push_str(
        "You triage questions that were raised about a spec. For each pending question decide:\n\
         - \"answer\": the spec (or the project decisions) states the answer EXPLICITLY. Give \"answer\" \
         and a \"citation\" {spec_path, section, quote}: \"section\" is the exact heading text the quote \
         sits under (or \"project decisions\"), \"quote\" is copied VERBATIM, at least one full phrase. \
         Never answer from inference; if the text does not say it, use \"ask\".\n\
         - \"duplicate\": same question as another pending or answered question of this spec; give \
         \"duplicate_of\" with that id.\n\
         - \"ask\": the owner must decide. Add \"proposed_answer\" when the text suggests one.\n\
         Reply with ONLY a JSON array, one object per pending question: \
         {\"id\", \"verdict\", \"answer\"?, \"citation\"?, \"duplicate_of\"?, \"proposed_answer\"?, \"reason\"}.\n\n",
    );
    out.push_str(&format!(
        "## Spec ({})\n{}\n\n",
        spec.path,
        cut(text, MAX_SPEC_CHARS)
    ));
    if !notes.trim().is_empty() {
        out.push_str(&format!(
            "## Project memory and decisions\n{}\n\n",
            cut(notes, MAX_NOTES_CHARS)
        ));
    }
    out.push_str("## Already answered questions of this spec\n");
    if answered.is_empty() {
        out.push_str("(none)\n");
    }
    for q in answered {
        out.push_str(&format!(
            "- {} | Q: {} | A: {}\n",
            q.id,
            q.question.replace('\n', " "),
            q.answer.as_deref().unwrap_or("").replace('\n', " ")
        ));
    }
    out.push_str("\n## Pending questions\n");
    for row in rows {
        out.push_str(&format!(
            "- {} | {}\n",
            row.id,
            row.question.replace('\n', " ")
        ));
    }
    out
}

/// The JSON array out of a reply, tolerating a fence or prose around it, or `{"results": [...]}`.
fn parse_verdicts(reply: &str) -> Result<Vec<Verdict>, String> {
    #[derive(Deserialize)]
    struct Wrapped {
        results: Vec<Verdict>,
    }
    if let (Some(start), Some(end)) = (reply.find('['), reply.rfind(']'))
        && start < end
        && let Ok(list) = serde_json::from_str::<Vec<Verdict>>(&reply[start..=end])
    {
        return Ok(list);
    }
    if let (Some(start), Some(end)) = (reply.find('{'), reply.rfind('}'))
        && start < end
        && let Ok(wrapped) = serde_json::from_str::<Wrapped>(&reply[start..=end])
    {
        return Ok(wrapped.results);
    }
    Err("the triage reply is not the expected JSON".to_owned())
}

fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The text of the section whose heading matches `section` (case-insensitive, either contains the
/// other), up to the next heading of the same or a higher level. `None` when no heading matches.
fn section_text(spec_text: &str, section: &str) -> Option<String> {
    let wanted = section.trim().trim_start_matches('#').trim().to_lowercase();
    if wanted.is_empty() {
        return None;
    }
    let mut collecting: Option<usize> = None;
    let mut out = String::new();
    for line in spec_text.lines() {
        let level = line.chars().take_while(|c| *c == '#').count();
        let is_heading = level > 0 && line[level..].starts_with(' ');
        if is_heading {
            if let Some(open) = collecting
                && level <= open
            {
                break;
            }
            if collecting.is_none() {
                let title = line[level..].trim().to_lowercase();
                if title.contains(&wanted) || wanted.contains(&title) {
                    collecting = Some(level);
                }
            }
        }
        if collecting.is_some() {
            out.push_str(line);
            out.push('\n');
        }
    }
    collecting.map(|_| out)
}

/// Whether `citation` is literally in the spec section it names, or in the project decisions.
pub fn citation_holds(citation: &Citation, spec_text: &str, notes: &str) -> bool {
    let quote = squash(&citation.quote);
    if quote.chars().count() < MIN_QUOTE_CHARS {
        return false;
    }
    if citation.section.trim().eq_ignore_ascii_case(NOTES_SECTION) {
        return squash(notes).contains(&quote);
    }
    section_text(spec_text, &citation.section)
        .is_some_and(|section| squash(&section).contains(&quote))
}

#[allow(clippy::too_many_arguments)]
async fn apply(
    pool: &SqlitePool,
    spec: &Spec,
    spec_text: &str,
    notes: &str,
    rows: &[PendingRow],
    verdicts: Vec<Verdict>,
    run_id: &str,
    now: DateTime<Utc>,
    report: &mut CycleReport,
) -> Result<(), StoreError> {
    let batch: HashSet<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    let known: HashSet<String> = store::list_questions(pool, &spec.id)
        .await?
        .into_iter()
        .filter(|q| q.status != "closed")
        .map(|q| q.id)
        .collect();
    let mut by_id: HashMap<String, Verdict> = HashMap::new();
    for verdict in verdicts {
        if batch.contains(verdict.id.as_str()) {
            by_id.entry(verdict.id.clone()).or_insert(verdict);
        }
    }
    // Decide each row's effective outcome first, so a duplicate never points at a duplicate.
    enum Outcome {
        Answer(String, Citation),
        Duplicate(String),
        Ask(Option<String>),
    }
    let mut outcomes: Vec<(&PendingRow, Outcome)> = Vec::new();
    for row in rows {
        let outcome = match by_id.get(&row.id) {
            Some(v) if v.verdict == "answer" => {
                let answer = v.answer.as_deref().map(str::trim).unwrap_or("");
                match &v.citation {
                    Some(c) if !answer.is_empty() && citation_holds(c, spec_text, notes) => {
                        let mut c = c.clone();
                        c.spec_path = spec.path.clone();
                        Outcome::Answer(answer.to_owned(), c)
                    }
                    _ => Outcome::Ask(v.proposed_answer.clone().filter(|p| !p.trim().is_empty())),
                }
            }
            Some(v) if v.verdict == "duplicate" => match v.duplicate_of.as_deref() {
                Some(target) if target != row.id && known.contains(target) => {
                    Outcome::Duplicate(target.to_owned())
                }
                _ => Outcome::Ask(None),
            },
            Some(v) => Outcome::Ask(v.proposed_answer.clone().filter(|p| !p.trim().is_empty())),
            None => Outcome::Ask(None),
        };
        outcomes.push((row, outcome));
    }
    // A duplicate whose target is itself a duplicate in this batch becomes an ask.
    let duplicates: HashSet<String> = outcomes
        .iter()
        .filter(|(_, o)| matches!(o, Outcome::Duplicate(_)))
        .map(|(r, _)| r.id.clone())
        .collect();
    for (_, outcome) in &mut outcomes {
        if let Outcome::Duplicate(target) = outcome
            && duplicates.contains(target.as_str())
        {
            *outcome = Outcome::Ask(None);
        }
    }

    // Asks and duplicates first: an answer reopens the spec only once no question is left open.
    for (row, outcome) in &outcomes {
        match outcome {
            Outcome::Ask(proposal) => {
                sqlx::query(
                    "UPDATE spec_questions SET status = 'open', proposed_answer = ?, \
                     triage_run_id = ? WHERE id = ? AND status = 'triage'",
                )
                .bind(proposal)
                .bind(run_id)
                .bind(&row.id)
                .execute(pool)
                .await?;
                report.asked += 1;
            }
            Outcome::Duplicate(target) => {
                sqlx::query(
                    "UPDATE spec_questions SET status = 'closed', closed_reason = 'duplicate', \
                     closed_by = 'triage', closed_at = ?, duplicate_of = ?, triage_run_id = ? \
                     WHERE id = ? AND status = 'triage'",
                )
                .bind(stamp(now))
                .bind(target)
                .bind(run_id)
                .bind(&row.id)
                .execute(pool)
                .await?;
                report.duplicates += 1;
            }
            Outcome::Answer(..) => {}
        }
    }
    for (row, outcome) in &outcomes {
        let Outcome::Answer(answer, citation) = outcome else {
            continue;
        };
        let citation_json = serde_json::to_string(citation).unwrap_or_default();
        // Promote with the citation first (the owner-answer path only takes `open` rows); a failed
        // answer then leaves an open question that still carries the citation as context.
        let promoted = sqlx::query(
            "UPDATE spec_questions SET status = 'open', citation = ?, triage_run_id = ? \
             WHERE id = ? AND status = 'triage'",
        )
        .bind(&citation_json)
        .bind(run_id)
        .bind(&row.id)
        .execute(pool)
        .await?;
        if promoted.rows_affected() == 0 {
            continue;
        }
        match store::answer_question(pool, &row.id, answer).await {
            Ok((question, reopened)) => {
                sqlx::query(
                    "UPDATE spec_questions SET closed_reason = 'triage_answered', \
                     closed_by = 'triage', closed_at = ? WHERE id = ?",
                )
                .bind(stamp(now))
                .bind(&row.id)
                .execute(pool)
                .await?;
                report.answered += 1;
                if reopened {
                    report.reopened_specs.push(question.spec_id);
                }
            }
            Err(error) => {
                tracing::warn!(question = %row.id, %error, "auto-answer was not recorded; left open");
                report.asked += 1;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const SPEC: &str = "# Title\n\n## Storage\nThe database is SQLite, always.\n\n## Ports\nUse port 8080\nfor the daemon.\n";

    struct Fake {
        reply: Mutex<Result<String, String>>,
        calls: Mutex<usize>,
    }

    impl Fake {
        fn replying(reply: Result<String, String>) -> Self {
            Self {
                reply: Mutex::new(reply),
                calls: Mutex::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl TriageHost for Fake {
        async fn spec_text(&self, _: &Spec) -> Option<String> {
            Some(SPEC.to_owned())
        }
        async fn project_notes(&self, _: &Spec) -> String {
            String::new()
        }
        async fn run(&self, _: &Spec, _: String) -> Result<(String, String), String> {
            *self.calls.lock().unwrap() += 1;
            self.reply
                .lock()
                .unwrap()
                .clone()
                .map(|t| ("run-1".to_owned(), t))
        }
    }

    #[test]
    fn a_citation_must_be_literal_in_its_section() {
        let cite = |section: &str, quote: &str| Citation {
            spec_path: "p".into(),
            section: section.into(),
            quote: quote.into(),
        };
        assert!(citation_holds(
            &cite("Ports", "Use port 8080 for the daemon."),
            SPEC,
            ""
        ));
        assert!(!citation_holds(
            &cite("Storage", "Use port 8080 for the daemon."),
            SPEC,
            ""
        ));
        assert!(!citation_holds(
            &cite("Ports", "Use port 9090 for the daemon."),
            SPEC,
            ""
        ));
        assert!(!citation_holds(
            &cite("Nowhere", "The database is SQLite"),
            SPEC,
            ""
        ));
        assert!(!citation_holds(&cite("Storage", "SQLite"), SPEC, ""));
        assert!(citation_holds(
            &cite(NOTES_SECTION, "we always use rustls here"),
            SPEC,
            "x\nwe always use  rustls here\n"
        ));
    }

    async fn fixture() -> (SqlitePool, String) {
        let pool = crate::testdb::fresh_pool().await;
        let spec = store::upsert_by_path(&pool, None, "<state_dir>/specs/t.md", "T", "sha")
            .await
            .unwrap();
        (pool, spec.id)
    }

    fn later() -> DateTime<Utc> {
        Utc::now() + Duration::minutes(2)
    }

    async fn status_of(pool: &SqlitePool, id: &str) -> String {
        sqlx::query_scalar("SELECT status FROM spec_questions WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_new_question_is_hidden_and_a_made_up_quote_never_answers() {
        let (pool, spec) = fixture().await;
        let q = add_question_to_triage(&pool, &spec, "Which port?", Utc::now())
            .await
            .unwrap();
        assert_eq!(status_of(&pool, &q).await, "triage");
        assert!(store::list_owner_decisions(&pool).await.unwrap().is_empty());
        let reply = serde_json::json!([{"id": q, "verdict": "answer", "answer": "9090",
            "citation": {"spec_path": "x", "section": "Ports", "quote": "Use port 9090 for the daemon."},
            "reason": "r"}]);
        let host = Fake::replying(Ok(reply.to_string()));
        let report = run_cycle(&pool, &host, later(), 5).await.unwrap();
        assert_eq!((report.answered, report.asked), (0, 1));
        assert_eq!(status_of(&pool, &q).await, "open");
    }

    #[tokio::test]
    async fn a_literal_quote_answers_through_the_owner_answer_path_and_reopens() {
        let (pool, spec) = fixture().await;
        let q = add_question_to_triage(&pool, &spec, "Which port?", Utc::now())
            .await
            .unwrap();
        let reply = serde_json::json!([{"id": q, "verdict": "answer", "answer": "8080",
            "citation": {"spec_path": "x", "section": "Ports", "quote": "Use port 8080 for the daemon."},
            "reason": "r"}]);
        let host = Fake::replying(Ok(reply.to_string()));
        let report = run_cycle(&pool, &host, later(), 5).await.unwrap();
        assert_eq!(report.answered, 1);
        let row: (String, Option<String>, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT status, answer, closed_by, closed_reason FROM spec_questions WHERE id = ?",
        )
        .bind(&q)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, "answered");
        assert_eq!(row.1.as_deref(), Some("8080"));
        assert_eq!(row.2.as_deref(), Some("triage"));
        assert_eq!(row.3.as_deref(), Some("triage_answered"));
        triage_rules::reopen(&pool, &q, "shell").await.unwrap();
        assert_eq!(status_of(&pool, &q).await, "open");
    }

    #[tokio::test]
    async fn equivalent_questions_leave_one_and_a_duplicate() {
        let (pool, spec) = fixture().await;
        let a = add_question_to_triage(&pool, &spec, "Which port do we use?", Utc::now())
            .await
            .unwrap();
        let b = add_question_to_triage(&pool, &spec, "What port is used?", Utc::now())
            .await
            .unwrap();
        let reply = serde_json::json!([
            {"id": a, "verdict": "ask", "proposed_answer": "8080", "reason": "r"},
            {"id": b, "verdict": "duplicate", "duplicate_of": a, "reason": "r"}]);
        let host = Fake::replying(Ok(reply.to_string()));
        let report = run_cycle(&pool, &host, later(), 5).await.unwrap();
        assert_eq!((report.asked, report.duplicates), (1, 1));
        assert_eq!(status_of(&pool, &a).await, "open");
        assert_eq!(status_of(&pool, &b).await, "closed");
        assert_eq!(*host.calls.lock().unwrap(), 1, "one call for the spec");
    }

    #[tokio::test]
    async fn three_failures_promote_to_open_with_no_proposal() {
        let (pool, spec) = fixture().await;
        let q = add_question_to_triage(&pool, &spec, "Which port?", Utc::now())
            .await
            .unwrap();
        let host = Fake::replying(Err("boom".to_owned()));
        let mut now = later();
        for attempt in 1..=3 {
            let report = run_cycle(&pool, &host, now, 5).await.unwrap();
            assert_eq!(report.failed_attempts, 1, "attempt {attempt}");
            if attempt < 3 {
                assert_eq!(status_of(&pool, &q).await, "triage");
                // Inside the backoff nothing is attempted.
                let idle = run_cycle(&pool, &host, now, 5).await.unwrap();
                assert_eq!(idle.specs, 0);
            }
            now += Duration::hours(2);
        }
        assert_eq!(status_of(&pool, &q).await, "open");
        let proposal: Option<String> =
            sqlx::query_scalar("SELECT proposed_answer FROM spec_questions WHERE id = ?")
                .bind(&q)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(proposal.is_none());
    }

    #[tokio::test]
    async fn the_spec_limit_per_cycle_is_respected() {
        let (pool, first) = fixture().await;
        let second = store::upsert_by_path(&pool, None, "<state_dir>/specs/u.md", "U", "sha2")
            .await
            .unwrap()
            .id;
        add_question_to_triage(&pool, &first, "A?", Utc::now())
            .await
            .unwrap();
        add_question_to_triage(&pool, &second, "B?", Utc::now())
            .await
            .unwrap();
        let host = Fake::replying(Ok("[]".to_owned()));
        let report = run_cycle(&pool, &host, later(), 1).await.unwrap();
        assert_eq!(report.specs, 1);
        assert_eq!(*host.calls.lock().unwrap(), 1);
    }
}
