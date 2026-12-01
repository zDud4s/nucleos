//! The verdict of the exam: gain per finished round, the promote / expire / continue decision, and
//! the retirement of tasks that stopped discriminating.

use sqlx::SqlitePool;

use super::{
    EXAM_K, EXAM_MARGIN, EXAM_MAX_ROUNDS, EXAM_MAX_UNINFORMATIVE, EXAM_ROUNDS,
    NON_DISCRIMINATING_MIN_RESULTS, live_tasks, retire_task, valid_result_sql,
};

/// The newest finished round of a row, and how many rounds it has finished.
#[derive(Debug, Clone, PartialEq)]
pub struct Gain {
    pub knowledge_id: i64,
    pub rounds: i64,
    pub last_gain: Option<f64>,
}

/// One finished round: `mean(with) - mean(without)`; not informative when every score is identical.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoundGain {
    pub round: i64,
    pub gain: f64,
    pub informative: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Promote,
    Expire,
    Continue,
}

fn reaches_margin(gain: f64) -> bool {
    // 0.6 - 0.4 is 0.19999999999999996: one task in five must still count.
    gain + 1e-9 >= EXAM_MARGIN
}

/// Pure verdict over the finished rounds, oldest first. Uninformative rounds count toward nothing.
pub fn decide(rounds: &[RoundGain]) -> Decision {
    let informative: Vec<&RoundGain> = rounds.iter().filter(|r| r.informative).collect();
    let need = EXAM_ROUNDS as usize;
    if informative.len() >= need
        && informative[informative.len() - need..]
            .iter()
            .all(|r| reaches_margin(r.gain))
    {
        return Decision::Promote;
    }
    if informative.len() >= need && !informative.iter().any(|r| reaches_margin(r.gain)) {
        return Decision::Expire;
    }
    if informative.len() as i64 >= EXAM_MAX_ROUNDS {
        return Decision::Expire;
    }
    Decision::Continue
}

type RoundTuple = (
    i64,
    i64,
    i64,
    i64,
    i64,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
);

/// The finished rounds of a row, round ascending. A round is finished when it holds exactly `2 x n`
/// rows, `n` distinct tasks, each in both conditions.
pub async fn round_gains(pool: &SqlitePool, knowledge_id: i64) -> sqlx::Result<Vec<RoundGain>> {
    let rows: Vec<RoundTuple> = sqlx::query_as(concat!(
        "SELECT round,
                COUNT(*),
                COUNT(DISTINCT task_id),
                COALESCE(SUM(condition = 'with'), 0),
                COALESCE(SUM(condition = 'without'), 0),
                AVG(CASE WHEN condition = 'with' THEN score END),
                AVG(CASE WHEN condition = 'without' THEN score END),
                MIN(score),
                MAX(score)
         FROM area_exam_results WHERE knowledge_id = ? AND ",
        valid_result_sql!(),
        " GROUP BY round ORDER BY round"
    ))
    .bind(knowledge_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(
            |(round, total, tasks, with, without, with_mean, without_mean, lo, hi)| {
                let finished = tasks == EXAM_K as i64
                    && total == 2 * tasks
                    && with == tasks
                    && without == tasks;
                let (Some(with_mean), Some(without_mean)) = (with_mean, without_mean) else {
                    return None;
                };
                finished.then(|| RoundGain {
                    round,
                    gain: with_mean - without_mean,
                    informative: lo != hi,
                })
            },
        )
        .collect())
}

/// The gain of the newest finished round; `None` when the row has no finished round.
pub async fn gain_of(pool: &SqlitePool, knowledge_id: i64) -> sqlx::Result<Option<Gain>> {
    let rounds = round_gains(pool, knowledge_id).await?;
    Ok(rounds.last().map(|last| Gain {
        knowledge_id,
        rounds: rounds.len() as i64,
        last_gain: Some(last.gain),
    }))
}

/// False when the row already had `EXAM_MAX_UNINFORMATIVE` uninformative rounds and no live task it has
/// not seen: it waits for a new task instead of being expired by a broken exam.
pub(super) async fn has_something_to_examine(
    pool: &SqlitePool,
    area: &str,
    knowledge_id: i64,
) -> sqlx::Result<bool> {
    let flat = round_gains(pool, knowledge_id)
        .await?
        .iter()
        .filter(|r| !r.informative)
        .count();
    if (flat as i64) < EXAM_MAX_UNINFORMATIVE {
        return Ok(true);
    }
    let seen: Vec<i64> = sqlx::query_scalar(concat!(
        "SELECT DISTINCT task_id FROM area_exam_results WHERE knowledge_id = ? AND ",
        valid_result_sql!()
    ))
    .bind(knowledge_id)
    .fetch_all(pool)
    .await?;
    Ok(live_tasks(pool, area)
        .await?
        .iter()
        .any(|id| !seen.contains(id)))
}

/// Retires the tasks of the area that no longer discriminate (D4): every score of the task is
/// identical over at least `NON_DISCRIMINATING_MIN_RESULTS` results. All zero means nobody ever
/// passes it (`broken_key`); anything else is `non_discriminating`. Returns how many it retired.
pub async fn retire_flat_tasks(pool: &SqlitePool, area: &str) -> sqlx::Result<usize> {
    // Only valid results are evidence: an invalid row never retires a task.
    let flat: Vec<(i64, f64)> = sqlx::query_as(concat!(
        "SELECT t.id, MAX(r.score)
         FROM area_exam_tasks t JOIN area_exam_results r ON r.task_id = t.id AND ",
        valid_result_sql!("r"),
        " WHERE t.area = ? AND t.retired_at IS NULL
         GROUP BY t.id
         HAVING COUNT(*) >= ? AND MIN(r.score) = MAX(r.score)"
    ))
    .bind(area)
    .bind(NON_DISCRIMINATING_MIN_RESULTS)
    .fetch_all(pool)
    .await?;
    for (id, score) in &flat {
        let reason = if *score == 0.0 {
            "broken_key"
        } else {
            "non_discriminating"
        };
        retire_task(pool, *id, reason).await?;
    }
    Ok(flat.len())
}
