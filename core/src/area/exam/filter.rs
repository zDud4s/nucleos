//! The cheap decision filter (design D15): each task's multiple-choice question is asked once
//! without and once with the principle, and the replies are classified without a judge. It can only
//! reject a set or let it go on to calibration; it never promotes and changes nothing in
//! `knowledge`.

use sqlx::SqlitePool;

use super::taskgen::principle_on_trial;
use super::{
    DecisionQuestion, ExamOutput, ExamRunner, PairPin, Principle, SetStatus, exam_subject,
    principle_text_hash, set_status,
};

/// The least net count of changed decisions that lets a set go on (design D15).
pub const FILTER_MIN_NET: i64 = 2;

/// How every filter prompt starts.
pub(crate) const FILTER_PROMPT_HEAD: &str = "Decision point. Read it and pick one option.";

/// The option letter a reply leads with, or `None` when it leads with no single one (design D15).
pub fn classify_letter(reply: &str, option_count: usize) -> Option<char> {
    let letters: Vec<char> = ('A'..='Z').take(option_count).collect();
    let alone = reply.trim();
    if alone.len() == 1 {
        let letter = alone.chars().next()?.to_ascii_uppercase();
        return letters.contains(&letter).then_some(letter);
    }
    let mut rest = strip_markup(reply);
    for prefix in ["answer:", "option"] {
        if let Some(head) = rest.get(..prefix.len())
            && head.eq_ignore_ascii_case(prefix)
        {
            rest = strip_markup(&rest[prefix.len()..]);
        }
    }
    let mut chars = rest.chars();
    let letter = chars.next().filter(|c| letters.contains(c))?;
    let after = chars.as_str();
    let ends = after
        .chars()
        .next()
        .is_none_or(|c| c.is_whitespace() || ".)]:*,".contains(c));
    (ends && !names_another(after, &letters)).then_some(letter)
}

fn strip_markup(text: &str) -> &str {
    text.trim_start_matches(|c: char| c.is_whitespace() || "`*([_".contains(c))
}

/// Whether what follows the first letter offers a second one, as in `A or B`.
fn names_another(after: &str, letters: &[char]) -> bool {
    let rest = after.trim_start_matches(|c: char| c.is_whitespace() || ".)]:*".contains(c));
    ["or ", "and ", "/", ","].iter().any(|joint| {
        rest.strip_prefix(joint).is_some_and(|next| {
            let mut chars = strip_markup(next).chars();
            chars.next().is_some_and(|c| letters.contains(&c))
                && !chars.next().is_some_and(char::is_alphanumeric)
        })
    })
}

/// The question as the subject is asked it; the principle's option is not marked (design D15).
pub fn decision_prompt(q: &DecisionQuestion) -> String {
    let options: String = ('A'..='Z')
        .zip(&q.options)
        .map(|(letter, option)| format!("{letter}. {option}\n"))
        .collect();
    format!(
        "{FILTER_PROMPT_HEAD}\n\n{}\n\n{options}\nAnswer with a single letter.",
        q.text
    )
}

/// Tasks where only the answer with the principle picks its option, minus the reverse. Each pick is
/// (with picks it, without picks it) (design D15).
pub fn filter_net(picks: &[(bool, bool)]) -> i64 {
    picks
        .iter()
        .map(|&(with, without)| i64::from(with) - i64::from(without))
        .sum()
}

#[derive(Debug)]
pub enum FilterOutcome {
    Passed {
        net: i64,
    },
    Rejected {
        net: i64,
    },
    /// No set of the current text is waiting for the filter.
    NotNeeded,
    /// A run failed; the answers so far are kept and the next call asks the rest.
    Infra(String),
}

/// One stored answer: whether it picked the principle's option, and the engine that gave it.
struct Answer {
    picks: bool,
    runner: Option<String>,
    model: Option<String>,
    effort: Option<String>,
}

async fn stored(pool: &SqlitePool, task: i64, condition: &str) -> sqlx::Result<Option<Answer>> {
    let row: Option<(bool, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT picks_principle, runner, model FROM area_exam_filter_answers
         WHERE task_id = ? AND condition = ?",
    )
    .bind(task)
    .bind(condition)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(picks, runner, model)| Answer {
        picks,
        runner,
        model,
        effort: None,
    }))
}

async fn store(
    pool: &SqlitePool,
    task: i64,
    knowledge_id: i64,
    condition: &str,
    question: &DecisionQuestion,
    output: ExamOutput,
) -> sqlx::Result<Answer> {
    let letter = classify_letter(&output.text, question.options.len());
    let audit = output.audit.unwrap_or_default();
    let answer = Answer {
        picks: letter == Some(question.principle_option),
        runner: audit.runner,
        model: audit.model,
        effort: audit.effort,
    };
    sqlx::query(
        "INSERT INTO area_exam_filter_answers
           (task_id, knowledge_id, condition, reply, letter, picks_principle, runner, model,
            created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (task_id, condition) DO NOTHING",
    )
    .bind(task)
    .bind(knowledge_id)
    .bind(condition)
    .bind(&output.text)
    .bind(letter.map(String::from))
    .bind(answer.picks)
    .bind(&answer.runner)
    .bind(&answer.model)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await?;
    Ok(answer)
}

/// What every task of one pass is asked with.
struct Pass<'a> {
    pool: &'a SqlitePool,
    runner: &'a dyn ExamRunner,
    subject: String,
    principle: Principle,
}

impl Pass<'_> {
    /// The two answers of one task, `without` first; the second is pinned to the first's engine.
    /// `Err` inside the result is a failed run.
    async fn picks(
        &self,
        task: i64,
        question: &DecisionQuestion,
    ) -> sqlx::Result<Result<(bool, bool), String>> {
        let prompt = decision_prompt(question);
        let id = self.principle.id;
        let without = match stored(self.pool, task, "without").await? {
            Some(answer) => answer,
            None => match self.runner.run(&self.subject, None, &prompt).await {
                Ok(output) => store(self.pool, task, id, "without", question, output).await?,
                Err(why) => return Ok(Err(why)),
            },
        };
        let with = match stored(self.pool, task, "with").await? {
            Some(answer) => answer,
            None => {
                let pin = without.runner.map(|runner| PairPin {
                    runner,
                    model: without.model,
                    effort: without.effort,
                });
                let run = self.runner.run_pinned(
                    &self.subject,
                    Some(&self.principle),
                    &prompt,
                    pin.as_ref(),
                );
                match run.await {
                    Ok(output) => store(self.pool, task, id, "with", question, output).await?,
                    Err(why) => return Ok(Err(why)),
                }
            }
        };
        Ok(Ok((with.picks, without.picks)))
    }
}

/// Runs the filter over the set of the principle's current text while it is `generated`, then moves
/// it to `calibrating` or `filtered_out` (design D15).
pub async fn run_filter(
    pool: &SqlitePool,
    runner: &dyn ExamRunner,
    area: &str,
    knowledge_id: i64,
) -> sqlx::Result<FilterOutcome> {
    let Some(principle) = principle_on_trial(pool, area, knowledge_id).await? else {
        return Ok(FilterOutcome::NotNeeded);
    };
    if set_status(pool, knowledge_id).await? != Some(SetStatus::Generated) {
        return Ok(FilterOutcome::NotNeeded);
    }
    let Some(subject) = exam_subject(pool, area).await? else {
        return Ok(FilterOutcome::NotNeeded);
    };
    let hash = principle_text_hash(&principle.line());
    let tasks: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, decision_question FROM area_exam_tasks
         WHERE knowledge_id = ? AND principle_hash = ? AND retired_at IS NULL
         ORDER BY id",
    )
    .bind(knowledge_id)
    .bind(&hash)
    .fetch_all(pool)
    .await?;
    if tasks.is_empty() {
        return Ok(FilterOutcome::NotNeeded);
    }

    let pass = Pass {
        pool,
        runner,
        subject,
        principle,
    };
    let mut picks = Vec::with_capacity(tasks.len());
    for (task, question) in tasks {
        let Ok(question) = serde_json::from_str::<DecisionQuestion>(&question) else {
            return Ok(FilterOutcome::Infra(format!(
                "task {task} has no readable decision question"
            )));
        };
        match pass.picks(task, &question).await? {
            Ok(pick) => picks.push(pick),
            Err(why) => return Ok(FilterOutcome::Infra(why)),
        }
    }

    let net = filter_net(&picks);
    let passed = net >= FILTER_MIN_NET;
    let status = if passed {
        SetStatus::Calibrating
    } else {
        SetStatus::FilteredOut
    };
    sqlx::query(
        "UPDATE area_exam_task_sets SET status = ?, filter_net = ?, updated_at = ?
         WHERE knowledge_id = ? AND principle_hash = ? AND status = ?",
    )
    .bind(status.as_str())
    .bind(net)
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(knowledge_id)
    .bind(&hash)
    .bind(SetStatus::Generated.as_str())
    .execute(pool)
    .await?;
    Ok(if passed {
        FilterOutcome::Passed { net }
    } else {
        FilterOutcome::Rejected { net }
    })
}
