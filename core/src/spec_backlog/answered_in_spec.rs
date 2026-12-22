//! Wires the answer check into the backlog: rule 2 classifies the open questions of a spec the scan
//! found changed, rule 4 checks a question before it is published. The check itself lives in
//! `answer_check`; this file only decides when it runs and what a verdict does to a row.
//!
//! Phase switches (`Phase`): rule 2 is `shadow` (log verdicts, change nothing) until the owner sets
//! `live`; rule 4 is off until it is switched on, and then acts only in `live` mode.

use std::sync::Mutex;

use chrono::Utc;
use sqlx::SqlitePool;

use super::answer_check::{
    CallBudget, Checked, Classifier, ClassifierRequest, Decision, DecisionText, Mode, Settings,
    check_question,
};
use super::model::Spec;
use super::store::{self, StoreError};
use super::triage_rules::{Reason, RunReport};

/// At most this many answered decisions go to the model on rule 4.
const MAX_DECISIONS: usize = 5;

/// What the wiring needs from the daemon: the model call, the spec text and the daily budget.
#[async_trait::async_trait]
pub trait AnswerHost: Send + Sync {
    async fn classify(&self, spec: &Spec, request: &ClassifierRequest) -> Result<String, String>;
    /// The current text of the spec file, `None` when it cannot be read.
    async fn spec_text(&self, spec: &Spec) -> Option<String>;
    fn budget(&self) -> &Mutex<CallBudget>;
}

struct Bound<'a> {
    host: &'a dyn AnswerHost,
    spec: &'a Spec,
}

#[async_trait::async_trait]
impl Classifier for Bound<'_> {
    async fn classify(&self, request: &ClassifierRequest) -> Result<String, String> {
        self.host.classify(self.spec, request).await
    }
}

/// The phase switches. Default: shadow, rule 4 off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Phase {
    pub settings: Settings,
    pub rule4: bool,
}

const KEY_MODE: &str = "mode";
const KEY_RULE4: &str = "rule4";
const KEY_DAILY_CAP: &str = "daily_call_cap";

pub async fn load_phase(pool: &SqlitePool) -> Result<Phase, StoreError> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM answer_check_settings")
            .fetch_all(pool)
            .await?;
    let mut phase = Phase::default();
    for (key, value) in rows {
        match key.as_str() {
            KEY_MODE => {
                phase.settings.mode = if value == "live" {
                    Mode::Live
                } else {
                    Mode::Shadow
                }
            }
            KEY_RULE4 => phase.rule4 = value == "on",
            KEY_DAILY_CAP => {
                if let Ok(cap) = value.parse() {
                    phase.settings.daily_call_cap = cap;
                }
            }
            _ => {}
        }
    }
    Ok(phase)
}

pub async fn save_phase(pool: &SqlitePool, phase: &Phase) -> Result<(), StoreError> {
    let mode = if phase.settings.is_live() {
        "live"
    } else {
        "shadow"
    };
    let rule4 = if phase.rule4 { "on" } else { "off" };
    let cap = phase.settings.daily_call_cap.to_string();
    for (key, value) in [
        (KEY_MODE, mode),
        (KEY_RULE4, rule4),
        (KEY_DAILY_CAP, cap.as_str()),
    ] {
        sqlx::query(
            "INSERT INTO answer_check_settings (key, value) VALUES (?, ?) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(value)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Marks a spec the scan found changed: rule 2 classifies its open questions on the next pass.
pub async fn mark_pending(pool: &SqlitePool, spec_id: &str) -> Result<(), StoreError> {
    sqlx::query("UPDATE specs SET classify_pending = 1 WHERE id = ?")
        .bind(spec_id)
        .execute(pool)
        .await?;
    Ok(())
}

fn today() -> String {
    Utc::now().format("%Y-%m-%d").to_string()
}

/// Runs `check_question` with the host's budget (copied out so no lock is held across the call).
async fn check(
    host: &dyn AnswerHost,
    spec: &Spec,
    settings: &Settings,
    question_id: &str,
    question: &str,
    text: &str,
    decisions: &[DecisionText],
) -> Checked {
    let mut budget = host.budget().lock().map(|b| b.clone()).unwrap_or_default();
    let checked = check_question(
        &Bound { host, spec },
        &mut budget,
        settings,
        &today(),
        question_id,
        question,
        &spec.path,
        text,
        decisions,
    )
    .await;
    if let Ok(mut shared) = host.budget().lock() {
        *shared = budget;
    }
    checked
}

fn log_verdict(rule: &str, question_id: &str, live: bool, checked: &Checked) {
    tracing::info!(
        rule,
        question_id,
        live,
        called = checked.called,
        verdict = ?checked.verdict.as_ref().map(|v| (v.kind, v.confidence)),
        decision = ?checked.decision,
        quote_not_found = checked.quote_not_found,
        "answer check verdict"
    );
}

fn suggestion_text(quote: &str, section: &str, location: &str) -> String {
    format!("> {quote}\n\n— {location}, section: {section}")
}

fn answer_text(value: &str, quote: &str, section: &str, location: &str) -> String {
    format!("{value}\n\n> {quote}\n\n— {location}, section: {section}")
}

async fn set_suggestion(pool: &SqlitePool, id: &str, suggestion: &str) -> Result<(), StoreError> {
    sqlx::query("UPDATE spec_questions SET suggestion = ? WHERE id = ? AND status = 'open'")
        .bind(suggestion)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Closes an open question as answered by the spec. A reopened question closes again only when the
/// section holding the quote is not the one the owner reopened it over. `false` when it did not.
async fn close_answered(
    pool: &SqlitePool,
    run_id: &str,
    id: &str,
    answer: &str,
    section_hash: &str,
) -> Result<bool, StoreError> {
    let allowed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM spec_questions WHERE id = ? AND status = 'open' \
         AND (reopened_at IS NULL OR (section_hash IS NOT NULL AND section_hash <> ?))",
    )
    .bind(id)
    .bind(section_hash)
    .fetch_one(pool)
    .await?;
    if allowed == 0 {
        return Ok(false);
    }
    // The status write goes through the one recorded closer; this only adds the answer and the hash.
    if !super::triage_rules::close_question(pool, run_id, id, Reason::AnsweredInSpec, None).await? {
        return Ok(false);
    }
    sqlx::query(
        "UPDATE spec_questions SET closed_reason = 'answered', answer = ?, section_hash = ? \
         WHERE id = ?",
    )
    .bind(answer)
    .bind(section_hash)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(true)
}

/// Rule 2. Classifies the open `sq-*` questions of every marked spec (at most `per_spec_cap`, by
/// creation order) and consumes the mark. In shadow mode it only logs. A spec whose text cannot be
/// read, or a pass that spent the daily cap, keeps its mark.
pub async fn classify_marked(
    pool: &SqlitePool,
    host: &dyn AnswerHost,
    report: &mut RunReport,
) -> Result<(), StoreError> {
    let phase = load_phase(pool).await?;
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT id FROM specs WHERE classify_pending = 1 ORDER BY id")
            .fetch_all(pool)
            .await?;
    for spec_id in ids {
        let Some(spec) = store::get_spec(pool, &spec_id).await? else {
            continue;
        };
        let Some(text) = host.spec_text(&spec).await else {
            continue;
        };
        // A reopened question qualifies only if a rule closed it before (it kept a section hash).
        let questions: Vec<(String, String)> = sqlx::query_as(
            "SELECT id, question FROM spec_questions \
             WHERE spec_id = ? AND status = 'open' AND id LIKE 'sq-%' \
             AND (reopened_at IS NULL OR section_hash IS NOT NULL) ORDER BY created_at, id",
        )
        .bind(&spec_id)
        .fetch_all(pool)
        .await?;
        for (id, question) in phase.settings.cap_pass(&questions) {
            let checked = check(host, &spec, &phase.settings, id, question, &text, &[]).await;
            if checked.budget_spent {
                // The mark stays: the next pass, after the cap resets, continues.
                return Ok(());
            }
            log_verdict("answered_in_spec", id, phase.settings.is_live(), &checked);
            if !phase.settings.is_live() {
                continue;
            }
            match &checked.decision {
                Decision::Close {
                    value,
                    quote,
                    section,
                    section_hash,
                    location,
                } => {
                    let answer = answer_text(value, quote, section, location);
                    if close_answered(pool, &report.run_id, id, &answer, section_hash).await? {
                        report.closed(Reason::AnsweredInSpec);
                    }
                }
                Decision::Propose {
                    quote,
                    section,
                    location,
                } => set_suggestion(pool, id, &suggestion_text(quote, section, location)).await?,
                Decision::Leave => {}
            }
        }
        sqlx::query("UPDATE specs SET classify_pending = 0 WHERE id = ?")
            .bind(&spec_id)
            .execute(pool)
            .await?;
    }
    Ok(())
}

/// What `add_question_checked` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Added {
    /// The question is open (new, or the identical open one). `suggestion` is a SUPERSEDED proposal.
    Published {
        id: String,
        suggestion: Option<String>,
    },
    /// The spec already decides it: nothing was published.
    AlreadyAnswered {
        value: String,
        quote: String,
        location: String,
    },
}

/// The spec's answered questions as decisions the model may cite, newest first, at most five.
pub async fn answered_decisions(
    pool: &SqlitePool,
    spec_id: &str,
) -> Result<Vec<DecisionText>, StoreError> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id, question, answer FROM spec_questions \
         WHERE spec_id = ? AND status = 'answered' AND answer IS NOT NULL AND answer <> '' \
         ORDER BY answered_at DESC, id LIMIT ?",
    )
    .bind(spec_id)
    .bind(MAX_DECISIONS as i64)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, question, answer)| DecisionText {
            id,
            text: format!("{question}\n{answer}"),
        })
        .collect())
}

/// Rule 4: `store::add_question` behind the answer check. Off (the default), an unreadable spec, a
/// failed or unsure check, shadow mode and `force` all publish; `force` is logged.
pub async fn add_question_checked(
    pool: &SqlitePool,
    host: &dyn AnswerHost,
    spec_id: &str,
    question: &str,
    force: bool,
) -> Result<Added, StoreError> {
    let phase = load_phase(pool).await?;
    if force {
        tracing::info!(spec_id, question, "answer check skipped: force");
    }
    let spec = if phase.rule4 && !force {
        store::get_spec(pool, spec_id).await?
    } else {
        None
    };
    let Some(spec) = spec else {
        return publish(pool, spec_id, question, None).await;
    };
    let Some(text) = host.spec_text(&spec).await else {
        return publish(pool, spec_id, question, None).await;
    };
    let decisions = answered_decisions(pool, spec_id).await?;
    let checked = check(
        host,
        &spec,
        &phase.settings,
        "new",
        question,
        &text,
        &decisions,
    )
    .await;
    log_verdict("add_question", spec_id, phase.settings.is_live(), &checked);
    if !phase.settings.is_live() {
        return publish(pool, spec_id, question, None).await;
    }
    match checked.decision {
        Decision::Close {
            value,
            quote,
            location,
            ..
        } => Ok(Added::AlreadyAnswered {
            value,
            quote,
            location,
        }),
        Decision::Propose {
            quote,
            section,
            location,
        } => {
            let suggestion = suggestion_text(&quote, &section, &location);
            publish(pool, spec_id, question, Some(suggestion)).await
        }
        Decision::Leave => publish(pool, spec_id, question, None).await,
    }
}

async fn publish(
    pool: &SqlitePool,
    spec_id: &str,
    question: &str,
    suggestion: Option<String>,
) -> Result<Added, StoreError> {
    let id = store::add_question(pool, spec_id, question).await?;
    if let Some(suggestion) = &suggestion {
        set_suggestion(pool, &id, suggestion).await?;
    }
    Ok(Added::Published { id, suggestion })
}
