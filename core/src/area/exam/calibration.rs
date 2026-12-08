//! Calibration of the probe tasks (design D13, D14): each candidate that passed the filter is run
//! without the principle, and only tasks whose mean score leaves room to move either way are used.
//! A set with too few of them ends the exam without a verdict.

use sqlx::SqlitePool;

use super::taskgen::principle_on_trial;
use super::{
    CodeExec, EXAM_PROTOCOL_VERSION, ExamRunner, Principle, Scored, SetStatus, TaskKind,
    exam_prompt, exam_subject, principle_text_hash, retire_task, score_task, set_status,
};

/// Base runs each candidate gets before it is judged.
pub const CAL_RUNS: u32 = 3;
pub const CAL_ADMIT_MIN: f64 = 0.15;
pub const CAL_ADMIT_MAX: f64 = 0.85;
pub const CAL_RETIRE_MIN: f64 = 0.1;
pub const CAL_RETIRE_MAX: f64 = 0.9;
/// Baseline runs an admitted task needs before drift may retire it.
pub const CAL_RETIRE_MIN_RUNS: u32 = 10;
/// Fewest admitted tasks a set can be examined with.
pub const CAL_MIN_ADMITTED: usize = 4;

/// Absorbs the rounding of a mean that sits exactly on a band edge.
const MEAN_SLACK: f64 = 1e-9;

fn mean(scores: &[f64]) -> f64 {
    scores.iter().sum::<f64>() / scores.len() as f64
}

fn within(value: f64, min: f64, max: f64) -> bool {
    value >= min - MEAN_SLACK && value <= max + MEAN_SLACK
}

pub fn admit_by_mean(scores: &[f64]) -> bool {
    scores.len() >= CAL_RUNS as usize && within(mean(scores), CAL_ADMIT_MIN, CAL_ADMIT_MAX)
}

pub fn retire_by_mean(scores: &[f64]) -> bool {
    scores.len() >= CAL_RETIRE_MIN_RUNS as usize
        && !within(mean(scores), CAL_RETIRE_MIN, CAL_RETIRE_MAX)
}

#[derive(Debug)]
pub enum CalOutcome {
    /// Runs were made, but some candidate still waits, so the set is not decided.
    Ran {
        runs: usize,
    },
    Ready {
        admitted: usize,
    },
    /// Too few tasks were admitted: the principle stays in trial with no verdict.
    NoDiscriminating,
    /// No set of the current text is calibrating, or nothing can run for now.
    NotNeeded,
    /// A run failed; the rows so far are kept and the next call makes the rest.
    Infra(String),
}

#[derive(sqlx::FromRow)]
struct CandidateRow {
    id: i64,
    kind: String,
    prompt: String,
    answer_key: String,
    checks: Option<String>,
}

async fn run_scores(pool: &SqlitePool, task: i64) -> sqlx::Result<Vec<f64>> {
    sqlx::query_scalar(
        "SELECT score FROM area_exam_calibration_runs
         WHERE task_id = ? AND protocol_version = ? AND invalidated_at IS NULL",
    )
    .bind(task)
    .bind(EXAM_PROTOCOL_VERSION)
    .fetch_all(pool)
    .await
}

/// One base run of `task`, scored and stored. `Err` inside the result is a failed run, which
/// stores nothing.
async fn base_run(
    pool: &SqlitePool,
    runner: &dyn ExamRunner,
    exec: &dyn CodeExec,
    subject: &str,
    task: &CandidateRow,
) -> sqlx::Result<Result<(), String>> {
    let id = task.id;
    let (Some(kind), Ok(key)) = (
        TaskKind::parse(&task.kind),
        serde_json::from_str::<serde_json::Value>(&task.answer_key),
    ) else {
        return Ok(Err(format!("task {id} has an unreadable kind or key")));
    };
    let prompt = exam_prompt(kind, &task.prompt);
    let output = match runner.run(subject, None, &prompt).await {
        Ok(output) => output,
        Err(why) => return Ok(Err(why)),
    };
    let Some(audit) = output.audit else {
        return Ok(Err(format!("task {id}'s answer carries no launch audit")));
    };
    if audit.runner.is_none() || audit.model.is_none() {
        return Ok(Err(format!("the engine of task {id}'s answer is unknown")));
    }
    let checks = task.checks.as_deref();
    let (score, graded) = match score_task(kind, &key, &output.text, &prompt, checks, exec).await {
        Scored::Score(score) => (score, None),
        Scored::Graded(graded) => (graded.score(), Some(graded)),
        Scored::Infra(why) => return Ok(Err(why)),
    };
    sqlx::query(
        "INSERT INTO area_exam_calibration_runs
           (task_id, score, checks_passed, checks_total, run_id, protocol_version, runner, model,
            prompt_hash, context_hash, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(score)
    .bind(graded.as_ref().map(|g| i64::from(g.passed)))
    .bind(graded.as_ref().map(|g| i64::from(g.total)))
    .bind(output.run_id)
    .bind(EXAM_PROTOCOL_VERSION)
    .bind(audit.runner)
    .bind(audit.model)
    .bind(audit.prompt_hash)
    .bind(audit.context_hash)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await?;
    Ok(Ok(()))
}

/// Admits or retires every candidate and closes the set, in one transaction.
async fn close_set(pool: &SqlitePool, knowledge_id: i64, hash: &str) -> sqlx::Result<CalOutcome> {
    let candidates: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM area_exam_tasks
         WHERE knowledge_id = ? AND principle_hash = ?
           AND calibrated_at IS NULL AND retired_at IS NULL
         ORDER BY id",
    )
    .bind(knowledge_id)
    .bind(hash)
    .fetch_all(pool)
    .await?;
    let mut judged = Vec::with_capacity(candidates.len());
    for task in candidates {
        judged.push((task, admit_by_mean(&run_scores(pool, task).await?)));
    }

    let now = chrono::Utc::now().to_rfc3339();
    let mut tx = crate::storage::begin_write(pool).await?;
    for (task, admit) in judged {
        let query = if admit {
            sqlx::query("UPDATE area_exam_tasks SET calibrated_at = ? WHERE id = ?")
        } else {
            sqlx::query(
                "UPDATE area_exam_tasks
                 SET retired_at = ?, retired_reason = 'calibration_out_of_band' WHERE id = ?",
            )
        };
        query.bind(&now).bind(task).execute(&mut *tx).await?;
    }
    let admitted: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM area_exam_tasks
         WHERE knowledge_id = ? AND principle_hash = ?
           AND calibrated_at IS NOT NULL AND retired_at IS NULL",
    )
    .bind(knowledge_id)
    .bind(hash)
    .fetch_one(&mut *tx)
    .await?;
    let admitted = admitted as usize;
    let ready = admitted >= CAL_MIN_ADMITTED;
    let status = if ready {
        SetStatus::Ready
    } else {
        SetStatus::NoDiscriminating
    };
    // A set without discriminating tasks owes the owner one notice.
    sqlx::query(
        "UPDATE area_exam_task_sets
         SET status = ?, updated_at = ?, notice_sent = CASE WHEN ? THEN 1 ELSE notice_sent END
         WHERE knowledge_id = ? AND principle_hash = ? AND status = ?",
    )
    .bind(status.as_str())
    .bind(&now)
    .bind(!ready)
    .bind(knowledge_id)
    .bind(hash)
    .bind(SetStatus::Calibrating.as_str())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(if ready {
        CalOutcome::Ready { admitted }
    } else {
        CalOutcome::NoDiscriminating
    })
}

/// Gives every candidate of the current `calibrating` set its [`CAL_RUNS`] base runs, then admits
/// or retires them and moves the set to `ready` or `no_discriminating` (design D13). Coding
/// candidates wait while `exec` is unavailable.
pub async fn run_calibration(
    pool: &SqlitePool,
    runner: &dyn ExamRunner,
    exec: &dyn CodeExec,
    area: &str,
    knowledge_id: i64,
) -> sqlx::Result<CalOutcome> {
    let Some(principle) = principle_on_trial(pool, area, knowledge_id).await? else {
        return Ok(CalOutcome::NotNeeded);
    };
    if set_status(pool, knowledge_id).await? != Some(SetStatus::Calibrating) {
        return Ok(CalOutcome::NotNeeded);
    }
    let Some(subject) = exam_subject(pool, area).await? else {
        return Ok(CalOutcome::NotNeeded);
    };
    let hash = principle_text_hash(&principle.line());
    let candidates: Vec<CandidateRow> = sqlx::query_as(
        "SELECT id, kind, prompt, answer_key, checks FROM area_exam_tasks
         WHERE knowledge_id = ? AND principle_hash = ?
           AND calibrated_at IS NULL AND retired_at IS NULL
         ORDER BY id",
    )
    .bind(knowledge_id)
    .bind(&hash)
    .fetch_all(pool)
    .await?;

    let mut runs = 0;
    let mut waiting = false;
    for task in &candidates {
        let done = run_scores(pool, task.id).await?.len();
        let missing = (CAL_RUNS as usize).saturating_sub(done);
        if missing > 0 && task.kind == TaskKind::Coding.as_str() && !exec.available() {
            waiting = true;
            continue;
        }
        for _ in 0..missing {
            if let Err(why) = base_run(pool, runner, exec, &subject, task).await? {
                tracing::warn!(knowledge_id, task = task.id, %why, "exam calibration stopped");
                return Ok(CalOutcome::Infra(why));
            }
            runs += 1;
        }
    }
    if waiting {
        return Ok(if runs == 0 {
            CalOutcome::NotNeeded
        } else {
            CalOutcome::Ran { runs }
        });
    }
    close_set(pool, knowledge_id, &hash).await
}

/// The admitted, unretired tasks of the principle's current text.
pub async fn admitted_tasks(pool: &SqlitePool, knowledge_id: i64) -> sqlx::Result<Vec<i64>> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT title, body FROM knowledge WHERE id = ?")
            .bind(knowledge_id)
            .fetch_optional(pool)
            .await?;
    let Some((title, body)) = row else {
        return Ok(Vec::new());
    };
    let principle = Principle {
        id: knowledge_id,
        title,
        body,
    };
    sqlx::query_scalar(
        "SELECT id FROM area_exam_tasks
         WHERE knowledge_id = ? AND principle_hash = ?
           AND calibrated_at IS NOT NULL AND retired_at IS NULL
         ORDER BY id",
    )
    .bind(knowledge_id)
    .bind(principle_text_hash(&principle.line()))
    .fetch_all(pool)
    .await
}

/// Retires the area's admitted tasks whose pooled baseline drifted out of the band: calibration
/// runs, `without` arms of real pairs and both arms of A/A pairs. Returns how many.
pub async fn retire_by_calibration(pool: &SqlitePool, area: &str) -> sqlx::Result<usize> {
    let tasks: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM area_exam_tasks
         WHERE area = ? AND knowledge_id IS NOT NULL
           AND calibrated_at IS NOT NULL AND retired_at IS NULL
         ORDER BY id",
    )
    .bind(area)
    .fetch_all(pool)
    .await?;
    let mut retired = 0;
    for task in tasks {
        let mut scores = run_scores(pool, task).await?;
        let real: Vec<f64> = sqlx::query_scalar(concat!(
            "SELECT score FROM area_exam_results
             WHERE task_id = ? AND condition = 'without' AND ",
            valid_result_sql!()
        ))
        .bind(task)
        .fetch_all(pool)
        .await?;
        let aa: Vec<f64> = sqlx::query_scalar(
            "SELECT score FROM area_exam_aa_runs
             WHERE task_id = ? AND protocol_version = ? AND invalidated_at IS NULL",
        )
        .bind(task)
        .bind(EXAM_PROTOCOL_VERSION)
        .fetch_all(pool)
        .await?;
        scores.extend(real);
        scores.extend(aa);
        if retire_by_mean(&scores) {
            retire_task(pool, task, "calibration_drift").await?;
            retired += 1;
        }
    }
    Ok(retired)
}
