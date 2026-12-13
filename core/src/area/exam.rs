//! The exam task bank: key validation and the exam constants.

use sqlx::SqlitePool;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskKind {
    Coding,
    Review,
    Research,
}

impl TaskKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskKind::Coding => "coding",
            TaskKind::Review => "review",
            TaskKind::Research => "research",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "coding" => Some(TaskKind::Coding),
            "review" => Some(TaskKind::Review),
            "research" => Some(TaskKind::Research),
            _ => None,
        }
    }
}

pub struct NewTask {
    pub kind: TaskKind,
    pub prompt: String,
    pub answer_key: serde_json::Value,
    pub source_ref: Option<String>,
}

/// Pairs per visit of one principle.
pub const EXAM_K: usize = 5;
/// Days a waiting trial row may wait for the exam.
pub const EXAM_WAIT_MAX_DAYS: i64 = 180;
/// Real-use recurrences that demote a promoted principle.
pub const REAL_USE_RECUR: i64 = 2;

/// The protocol version stamped on every result row the current binary writes. A row below it, or
/// without one (an older binary), is not evidence. The literal 3 in migration 0378 is this value;
/// a test keeps them equal. Migrations 0360/0361 keep the literal 2 of their time.
pub const EXAM_PROTOCOL_VERSION: i64 = 3;

/// The protocol version as a string literal, so it can be spliced into `concat!`.
macro_rules! exam_protocol_version {
    () => {
        "3"
    };
}
pub(crate) use exam_protocol_version;

/// The predicate body, every column prefixed by `$p` ("" or "alias."). Private to the two macros
/// below. It is also the text of the partial unique index in migration 0378 and the logic of the
/// `trg_area_exam_results_v3_*` triggers there; `the_v3_triggers_use_the_macro_predicate` pins it.
/// Mandatory in a v3 row: subject, principle row, runner, model and prompt hash always;
/// the pair columns (`pair_seq`, `pair_order`, `arm_pos` 1 or 2, `seed`, `context_hash`);
/// `principle_hash` exactly for the "with" condition. `effort` stays optional (a router may leave
/// the engine's default effort unset).
macro_rules! valid_result_body {
    ($p:expr) => {
        concat!(
            $p,
            "invalidated_at IS NULL AND ",
            $p,
            "protocol_version >= ",
            $crate::area::exam::exam_protocol_version!(),
            " AND ",
            $p,
            "subject_agent_id IS NOT NULL",
            " AND ",
            $p,
            "principle_knowledge_id IS NOT NULL",
            " AND ",
            $p,
            "runner IS NOT NULL",
            " AND ",
            $p,
            "model IS NOT NULL",
            " AND ",
            $p,
            "prompt_hash IS NOT NULL",
            " AND ",
            $p,
            "pair_seq IS NOT NULL",
            " AND ",
            $p,
            "pair_order IS NOT NULL",
            " AND ",
            $p,
            "arm_pos IN (1, 2)",
            " AND ",
            $p,
            "seed IS NOT NULL",
            " AND ",
            $p,
            "context_hash IS NOT NULL",
            " AND ((",
            $p,
            "condition = 'with' AND ",
            $p,
            "principle_hash IS NOT NULL)",
            " OR (",
            $p,
            "condition = 'without' AND ",
            $p,
            "principle_hash IS NULL))"
        )
    };
}

/// THE validity predicate of an exam result: not invalidated, written by a trusted protocol, and
/// carrying the mandatory launch audit. `valid_result_sql!()` is for a query over one table,
/// `valid_result_sql!("r")` qualifies the columns with an alias. A NULL version is not `>= 3`, so
/// old-binary rows are invalid; test the negation as `(<predicate>) IS NOT 1`, never
/// `NOT (<predicate>)` (NULL-unsafe).
macro_rules! valid_result_sql {
    () => {
        $crate::area::exam::valid_result_body!("")
    };
    ($alias:literal) => {
        $crate::area::exam::valid_result_body!(concat!($alias, "."))
    };
}
pub(crate) use valid_result_body;
pub(crate) use valid_result_sql;

/// [`valid_result_sql!`] without alias, for code that needs a `&str` value.
pub const VALID_RESULT_SQL: &str = valid_result_sql!();

/// Whether exam verdicts and the side effects hanging off them may act.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExamPromotion {
    /// Pairs still run and record, and the verdict is only logged and persisted: no promotion, no
    /// expiry of a trial row by exam verdict or by age, no task retirement. The daemon never runs
    /// the exam in this state (see [`run_due`]); only the explicit-switch entry points do.
    Suspended,
    /// Verdicts promote or expire the trial row, and tasks are retired by calibration.
    Active,
}

/// The ONE switch, read by production (`run_due`, the consolidate sweep): `Active` exactly when the
/// owner's effective exam setting is on (`area.exam` with `area.study`, see `area::settings`), read
/// at each call so a change applies without a restart. It gates nothing outside the exam subsystem.
pub fn exam_promotion() -> ExamPromotion {
    if crate::area::settings::exam_enabled() {
        ExamPromotion::Active
    } else {
        ExamPromotion::Suspended
    }
}

fn non_blank(v: Option<&serde_json::Value>) -> bool {
    v.and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty())
}

/// Whether the answer key can be scored without a judge.
pub fn key_is_mechanical(kind: TaskKind, key: &serde_json::Value) -> bool {
    let Some(obj) = key.as_object() else {
        return false;
    };
    match kind {
        TaskKind::Coding => {
            obj.get("language").and_then(|v| v.as_str()) == Some("python")
                && obj
                    .get("tests")
                    .and_then(|v| v.as_array())
                    .is_some_and(|tests| {
                        !tests.is_empty()
                            && tests.iter().all(|t| {
                                t.get("input").is_some_and(|v| v.is_string())
                                    && t.get("expected").is_some_and(|v| v.is_string())
                            })
                    })
        }
        TaskKind::Review => {
            obj.get("seeded")
                .and_then(|v| v.as_array())
                .is_some_and(|seeded| {
                    !seeded.is_empty()
                        && seeded.iter().all(|s| {
                            non_blank(s.get("id"))
                                && s.get("match").and_then(|v| v.as_str()).is_some_and(|m| {
                                    // A pattern matching "" would score every output as found.
                                    regex::Regex::new(m).is_ok_and(|re| !re.is_match(""))
                                })
                        })
                })
        }
        TaskKind::Research => {
            obj.get("answers")
                .and_then(|v| v.as_array())
                .is_some_and(|answers| {
                    // Under 3 normalised characters would match almost any output.
                    !answers.is_empty()
                        && answers.iter().all(|a| {
                            non_blank(Some(a))
                                && a.as_str()
                                    .is_some_and(|s| normalize_answer(s).chars().count() >= 3)
                        })
                })
                && non_blank(obj.get("quote"))
        }
    }
}

/// Retires a task so it is no longer sampled.
pub async fn retire_task(pool: &SqlitePool, task_id: i64, reason: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE area_exam_tasks SET retired_at = ?, retired_reason = ?
         WHERE id = ? AND retired_at IS NULL",
    )
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(reason)
    .bind(task_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Adds a task to the area's bank; `Ok(None)` (logged) when its key is not mechanical.
pub async fn add_task(pool: &SqlitePool, area: &str, t: &NewTask) -> sqlx::Result<Option<i64>> {
    if !key_is_mechanical(t.kind, &t.answer_key) {
        tracing::warn!(
            area,
            kind = t.kind.as_str(),
            "rejected an exam task with a malformed answer key"
        );
        return Ok(None);
    }
    let id = sqlx::query(
        "INSERT INTO area_exam_tasks (area, kind, prompt, answer_key, source_ref, created_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(area)
    .bind(t.kind.as_str())
    .bind(&t.prompt)
    .bind(t.answer_key.to_string())
    .bind(t.source_ref.as_deref())
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await?
    .last_insert_rowid();
    Ok(Some(id))
}

mod coding;
pub use coding::*;

mod round;
pub use round::*;

mod real_use;
pub use real_use::*;

mod verdict;
pub use verdict::*;

mod restore;
pub use restore::*;

mod sprt;
pub use sprt::*;
mod stats;
pub use stats::*;
mod design;
pub use design::*;
mod scoring;
pub use scoring::*;
mod taskgen;
pub use taskgen::*;
mod filter;
pub use filter::*;
mod calibration;
pub use calibration::*;
mod gate;
pub use gate::*;
mod aa;
pub use aa::*;

/// What one call of the exam did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ExamReport {
    pub pairs_run: usize,
    pub aa_pairs: usize,
    pub tasks_generated: usize,
    pub filtered_out: usize,
    pub calibration_runs: usize,
    pub tasks_admitted: usize,
    pub tasks_retired: usize,
    pub no_discriminating: usize,
    pub promoted: usize,
    pub expired: usize,
    pub inconclusive: usize,
    pub notices: Vec<String>,
}

/// One process-wide pass at a time: a second caller waits, then finds the work already done.
static EXAM_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The least time between two exam attempts on one row. The study loop ticks every few minutes; an
/// attempt that ends in an infrastructure failure writes no rows and would otherwise re-run the
/// agent runs on every tick, and a finished batch would be followed by the next at once.
pub const EXAM_RETRY_MIN_HOURS: i64 = 24;

/// When each row was last attempted; a row may be attempted again only after the minimum gap.
#[derive(Default)]
pub struct AttemptClock {
    last: std::sync::Mutex<std::collections::HashMap<i64, std::time::Instant>>,
}

impl AttemptClock {
    /// True, and records `now` as the attempt, when `id` was never attempted or its last attempt
    /// is at least [`EXAM_RETRY_MIN_HOURS`] old. False leaves the record untouched.
    pub fn try_take(&self, id: i64, now: std::time::Instant) -> bool {
        let gap = std::time::Duration::from_secs(EXAM_RETRY_MIN_HOURS as u64 * 3600);
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if last
            .get(&id)
            .is_some_and(|at| now.saturating_duration_since(*at) < gap)
        {
            return false;
        }
        last.insert(id, now);
        true
    }
}

/// The daemon's attempt record, shared by every `run_due` call of the process.
static ATTEMPTS: std::sync::LazyLock<AttemptClock> =
    std::sync::LazyLock::new(AttemptClock::default);

/// Runs the due exam work of the daemon with the real agent runner and the sandboxed interpreter,
/// under the process-wide switch ([`exam_promotion`]), and sends the owner each notice of the call.
///
/// With the effective exam setting off it does nothing at all: no calibration, no pairs, no A/A runs
/// and no model call.
pub async fn run_due(state: &crate::state::AppState) -> sqlx::Result<ExamReport> {
    let promotion = exam_promotion();
    if promotion == ExamPromotion::Suspended {
        return Ok(ExamReport::default());
    }
    let due = |id: i64| ATTEMPTS.try_take(id, std::time::Instant::now());
    let report = run_due_with_promotion(
        &state.pool,
        &RunExamRunner { state },
        &SandboxPython,
        chrono::Utc::now(),
        &due,
        promotion,
    )
    .await?;
    send_notices(state, &report.notices).await;
    Ok(report)
}

/// What a notice that changes no decision says; the channel never gets it.
const NO_DECISION_CHANGE: &str = "does not change decisions";

/// Sends the owner each notice that changes a decision; the others stay in the app and the report.
async fn send_notices(state: &crate::state::AppState, notices: &[String]) {
    for notice in notices {
        if notice.contains(NO_DECISION_CHANGE) {
            continue;
        }
        if let Err(error) = notify_owner(state, notice.clone()).await {
            tracing::warn!(%error, "exam: owner notice failed");
        }
    }
}

/// Enqueues `text`, collapsed to one line, to the primary channel's Other topic, or its home
/// conversation with no such topic; with no destination the owner sees the work in the app only.
/// `channels::owner_notice` does the same, but it compiles in the app crate, above this one.
async fn notify_owner(state: &crate::state::AppState, text: String) -> sqlx::Result<()> {
    use crate::channels::topics::TopicMap;
    use crate::channels::{access, contract, outbox, registry};

    let Some(primary) = access::primary(&state.pool).await? else {
        return Ok(());
    };
    let Some(home) = access::home_conversation(&state.pool, primary).await? else {
        return Ok(());
    };
    let topics = if registry::capabilities(state, primary).await.threads {
        let configured = state
            .channels
            .config(primary)
            .map(|config| config.topics)
            .unwrap_or_default();
        // Fail open, as the feed routing does: without topics the notice still reaches home.
        TopicMap::load(&state.pool, primary, &configured)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, primary, "topics unreadable, using home");
                TopicMap::default()
            })
    } else {
        TopicMap::default()
    };
    let conversation = topics.fallback(&home).to_owned();
    // The channel shows a notice as one line; the full text stays in the app and the report.
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut tx = crate::storage::begin_write(&state.pool).await?;
    outbox::enqueue(
        &mut tx,
        &contract::ConversationKey::new(primary, conversation),
        outbox::NewAction::Send {
            reply_to: None,
            parts: vec![contract::OutPart::Text { text }],
            buttons: None,
            silent: false,
        },
        outbox::Class::Notification,
        None,
        chrono::Utc::now(),
    )
    .await?;
    tx.commit().await?;
    outbox::wake(state, primary);
    Ok(())
}

/// What preparing a principle's task set left to do in this visit.
enum Prepared {
    /// The set is ready: A/A, pairs and verdict may follow.
    Ready,
    /// Nothing to do for this principle; look at the next.
    Skip,
    /// This call's unit of work was spent.
    Spent,
}

/// Moves a principle's task set one step towards ready: generate, filter, calibrate.
#[allow(clippy::too_many_arguments)]
async fn prepare_set(
    pool: &SqlitePool,
    runner: &dyn ExamRunner,
    exec: &dyn CodeExec,
    area: &str,
    id: i64,
    due: &(dyn Fn(i64) -> bool + Sync),
    promotion: ExamPromotion,
    now: chrono::DateTime<chrono::Utc>,
    report: &mut ExamReport,
) -> sqlx::Result<Prepared> {
    let status = set_status(pool, id).await?;
    match status {
        Some(SetStatus::Ready) => return Ok(Prepared::Ready),
        Some(SetStatus::FilteredOut | SetStatus::NoDiscriminating) => return Ok(Prepared::Skip),
        _ => {}
    }
    if !due(id) {
        return Ok(Prepared::Skip);
    }
    match status {
        None | Some(SetStatus::Superseded) => {
            match ensure_task_set(pool, runner, area, id).await? {
                GenOutcome::Generated { .. } => report.tasks_generated += 1,
                GenOutcome::NotNeeded => return Ok(Prepared::Skip),
                GenOutcome::Infra(why) => {
                    tracing::warn!(%area, principle = id, %why, "exam: task generation failed");
                }
            }
        }
        Some(SetStatus::Generated) => match run_filter(pool, runner, area, id).await? {
            FilterOutcome::Passed { .. } => {}
            FilterOutcome::Rejected { net } => {
                report.filtered_out += 1;
                let questions: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM area_exam_tasks t
                     JOIN area_exam_task_sets s
                       ON s.knowledge_id = t.knowledge_id AND s.principle_hash = t.principle_hash
                     WHERE s.knowledge_id = ? AND s.status = 'filtered_out'",
                )
                .bind(id)
                .fetch_one(pool)
                .await?;
                let why = format!("{NO_DECISION_CHANGE}, net {net} of {questions} questions");
                if promotion == ExamPromotion::Active {
                    let at = now.to_rfc3339();
                    let note = format!("exam: {why}");
                    let applied = crate::knowledge::expire_trial(pool, id, &at, &note).await?;
                    report.expired += usize::from(applied);
                } else {
                    tracing::info!(principle = id, "exam: suspended, rejection not applied");
                }
                let marked = sqlx::query(
                    "UPDATE area_exam_task_sets SET notice_sent = 1
                     WHERE knowledge_id = ? AND status = 'filtered_out' AND notice_sent = 0",
                )
                .bind(id)
                .execute(pool)
                .await?;
                if marked.rows_affected() > 0 {
                    report.notices.push(format!("principle {id}: {why}"));
                }
            }
            FilterOutcome::NotNeeded => return Ok(Prepared::Skip),
            FilterOutcome::Infra(why) => {
                tracing::warn!(%area, principle = id, %why, "exam: filter failed");
            }
        },
        Some(SetStatus::Calibrating) => {
            const RUNS: &str = "SELECT COUNT(*) FROM area_exam_calibration_runs";
            let before: i64 = sqlx::query_scalar(RUNS).fetch_one(pool).await?;
            let outcome = run_calibration(pool, runner, exec, area, id).await?;
            let after: i64 = sqlx::query_scalar(RUNS).fetch_one(pool).await?;
            report.calibration_runs += usize::try_from(after - before).unwrap_or_default();
            match outcome {
                CalOutcome::Ready { admitted } => report.tasks_admitted += admitted,
                CalOutcome::Ran { .. } => {}
                CalOutcome::NoDiscriminating => {
                    report.no_discriminating += 1;
                    report.notices.push(format!(
                        "principle {id}: no discriminating tasks, left in trial"
                    ));
                }
                CalOutcome::NotNeeded => return Ok(Prepared::Skip),
                CalOutcome::Infra(why) => {
                    tracing::warn!(%area, principle = id, %why, "exam: calibration failed");
                }
            }
        }
        Some(SetStatus::Ready | SetStatus::FilteredOut | SetStatus::NoDiscriminating) => {}
    }
    Ok(Prepared::Spent)
}

/// Advances the exam by one unit, visiting the in-flight principles oldest first: generate its task
/// set, filter it, calibrate it, top up the area's A/A check while it has too few pairs, run a batch
/// of pairs or, once the SPRT has decided, persist and apply the verdict.
/// `due(knowledge_id)` says whether the row may be attempted now; it is asked just before agent runs,
/// so the attempt is recorded whatever the outcome. A verdict (and a filter rejection) acts on
/// knowledge only when `promotion` is `Active`, and a verdict only with the area's gate open;
/// otherwise it is recorded as not applied. A failed gate and an exhausted task set raise an owner
/// decision.
pub async fn run_due_with_promotion(
    pool: &SqlitePool,
    runner: &dyn ExamRunner,
    exec: &dyn CodeExec,
    now: chrono::DateTime<chrono::Utc>,
    due: &(dyn Fn(i64) -> bool + Sync),
    promotion: ExamPromotion,
) -> sqlx::Result<ExamReport> {
    let _guard = EXAM_LOCK.lock().await;
    let mut report = ExamReport::default();
    for area in crate::area::list_areas(pool).await? {
        let slug = area.slug;
        for id in in_flight(pool, &slug).await? {
            let prepared = prepare_set(
                pool,
                runner,
                exec,
                &slug,
                id,
                due,
                promotion,
                now,
                &mut report,
            )
            .await?;
            match prepared {
                Prepared::Ready => {}
                Prepared::Skip => continue,
                Prepared::Spent => return Ok(report),
            }
            let mut decision = pair_verdict(pool, id).await?;
            let continuing = decision == SprtDecision::Continue;
            let recorded = !continuing && {
                let rows: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM area_exam_verdicts
                     WHERE knowledge_id = ? AND protocol_version = ?",
                )
                .bind(id)
                .bind(EXAM_PROTOCOL_VERSION)
                .fetch_one(pool)
                .await?;
                rows > 0
            };
            // Already decided and recorded: nothing left to do while effects are off.
            if recorded && promotion == ExamPromotion::Suspended {
                continue;
            }
            let mut asked = false;
            if (continuing || recorded)
                && aa_status_current(pool, &slug).await? == AaVerdict::Insufficient
            {
                if !due(id) {
                    continue;
                }
                asked = true;
                let ran = run_aa_pairs(pool, runner, exec, &slug, EXAM_K).await?;
                if ran > 0 {
                    report.aa_pairs += ran;
                    record_aa_check(pool, &slug).await?;
                    return Ok(report);
                }
            }
            if continuing {
                if !asked && !due(id) {
                    continue;
                }
                match run_pairs(pool, runner, exec, &slug, id, EXAM_K).await? {
                    PairBatchOutcome::Ran { pairs } => report.pairs_run += pairs,
                    PairBatchOutcome::Waiting => continue,
                    PairBatchOutcome::Exhausted => {
                        let question = format!(
                            "Area {slug} needs more exam tasks: principle {id} has no eligible task left"
                        );
                        if raise_owner_decision(pool, &question).await? {
                            report.notices.push(question);
                        }
                        continue;
                    }
                    PairBatchOutcome::Infra(why) => {
                        tracing::warn!(area = %slug, principle = id, %why, "exam: pair discarded");
                        // Agent runs were spent: this tick's budget is gone.
                        return Ok(report);
                    }
                }
                decision = pair_verdict(pool, id).await?;
                if decision == SprtDecision::Continue {
                    return Ok(report);
                }
            }
            if recorded {
                match gate_state(pool, &slug).await? {
                    GateState::Open => {}
                    GateState::Pending(_) => continue,
                    GateState::Failed(_) => {
                        if let Some(question) = raise_gate(pool, &slug).await? {
                            report.notices.push(question);
                        }
                        continue;
                    }
                }
            } else {
                persist_verdict(pool, id, decision, false).await?;
                let tally = pair_tally(pool, id).await?;
                let (wins, losses, ties) = (tally.wins, tally.losses, tally.ties);
                tracing::info!(area = %slug, principle = id, ?decision, wins, losses, ties, "exam: verdict");
                if let Some(notice) = take_tie_notice(pool, id).await? {
                    report.notices.push(notice);
                }
                let gate = gate_state(pool, &slug).await?;
                if matches!(gate, GateState::Failed(_))
                    && let Some(question) = raise_gate(pool, &slug).await?
                {
                    report.notices.push(question);
                }
                if promotion == ExamPromotion::Suspended || !matches!(gate, GateState::Open) {
                    tracing::info!(
                        principle = id,
                        "exam: effects suspended or gate closed, verdict not applied"
                    );
                    return Ok(report);
                }
            }
            let tally = pair_tally(pool, id).await?;
            let (wins, losses, ties) = (tally.wins, tally.losses, tally.ties);
            let pairs = wins + losses + ties;
            let applied = match decision {
                SprtDecision::Promote => {
                    let note = format!(
                        "exam: SPRT promote, {wins} wins, {losses} losses, {ties} ties over {pairs} pairs"
                    );
                    let applied = crate::knowledge::confirm_trial_noted(pool, id, &note).await?;
                    report.promoted += usize::from(applied);
                    applied
                }
                SprtDecision::Expire => {
                    let note = format!(
                        "exam: SPRT expire, {wins} wins, {losses} losses, {ties} ties over {pairs} pairs"
                    );
                    let at = now.to_rfc3339();
                    let applied = crate::knowledge::expire_trial(pool, id, &at, &note).await?;
                    report.expired += usize::from(applied);
                    applied
                }
                SprtDecision::Inconclusive => {
                    let at = now.to_rfc3339();
                    let note = "exam: inconclusive after 60 pairs";
                    let applied = crate::knowledge::expire_trial(pool, id, &at, note).await?;
                    report.inconclusive += usize::from(applied);
                    applied
                }
                SprtDecision::Continue => false,
            };
            if applied {
                persist_verdict(pool, id, decision, true).await?;
            }
            report.tasks_retired += retire_by_calibration(pool, &slug).await?;
            // One unit of work per call keeps each study-loop tick bounded.
            return Ok(report);
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests;
