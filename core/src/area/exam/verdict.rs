//! The verdict of the exam: gain per finished round, the promote / expire / continue decision, and
//! the retirement of tasks that stopped discriminating.

use std::collections::BTreeMap;

use sqlx::SqlitePool;

use super::{
    EXAM_K, EXAM_MARGIN, EXAM_MAX_ROUNDS, EXAM_MAX_UNINFORMATIVE, EXAM_PROTOCOL_VERSION,
    EXAM_ROUNDS, NON_DISCRIMINATING_MIN_RESULTS, PairOrder, PairOutcome, Principle, SprtDecision,
    live_tasks, principle_text_hash, retire_task, sprt_decision, sprt_statistic,
};

/// A tie rate strictly above this raises one notice for the owner (D14).
pub const TIE_NOTICE_RATE: f64 = 0.5;

/// One complete pair: its order, the kind of its task and its outcome.
struct Pair {
    order: Option<PairOrder>,
    kind: String,
    outcome: PairOutcome,
}

type PairTuple = (i64, String, String, f64, f64);

/// The complete pairs of the principle's CURRENT text, by `pair_seq`: exactly one valid row per
/// condition. Rows of an older text never count, because the exam restarted with the new one.
async fn complete_pairs(pool: &SqlitePool, knowledge_id: i64) -> sqlx::Result<Vec<Pair>> {
    let text: Option<(String, String)> =
        sqlx::query_as("SELECT title, body FROM knowledge WHERE id = ?")
            .bind(knowledge_id)
            .fetch_optional(pool)
            .await?;
    let Some((title, body)) = text else {
        return Ok(Vec::new());
    };
    let principle = Principle {
        id: knowledge_id,
        title,
        body,
    };
    // The graded score is recomputed from the checks, so equal fractions are always a tie.
    let rows: Vec<PairTuple> = sqlx::query_as(concat!(
        "SELECT r.pair_seq,
                MAX(r.pair_order),
                MAX(COALESCE(r.kind, t.kind)),
                MAX(CASE WHEN r.condition = 'with' THEN
                      COALESCE(CAST(r.checks_passed AS REAL) / r.checks_total, r.score) END),
                MAX(CASE WHEN r.condition = 'without' THEN
                      COALESCE(CAST(r.checks_passed AS REAL) / r.checks_total, r.score) END)
         FROM area_exam_results r
         JOIN area_exam_tasks t
           ON t.id = r.task_id AND t.knowledge_id = r.knowledge_id AND t.principle_hash = ?
         WHERE r.knowledge_id = ? AND ",
        valid_result_sql!("r"),
        " GROUP BY r.pair_seq
          HAVING COUNT(*) = 2 AND SUM(r.condition = 'with') = 1
                 AND SUM(r.condition = 'without') = 1
          ORDER BY r.pair_seq"
    ))
    .bind(principle_text_hash(&principle.line()))
    .bind(knowledge_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(_, order, kind, with, without)| Pair {
            order: PairOrder::parse(&order),
            kind,
            outcome: PairOutcome::from_scores(with, without),
        })
        .collect())
}

/// The outcomes of the principle's complete pairs, in `pair_seq` order.
pub async fn pair_outcomes(pool: &SqlitePool, knowledge_id: i64) -> sqlx::Result<Vec<PairOutcome>> {
    Ok(complete_pairs(pool, knowledge_id)
        .await?
        .iter()
        .map(|p| p.outcome)
        .collect())
}

/// The SPRT decision over the pairs so far (D1, D2).
pub async fn pair_verdict(pool: &SqlitePool, knowledge_id: i64) -> sqlx::Result<SprtDecision> {
    Ok(sprt_decision(&pair_outcomes(pool, knowledge_id).await?))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KindTally {
    pub wins: usize,
    pub losses: usize,
    pub ties: usize,
}

/// The counts of the complete pairs. `discordant` and `first_arm_wins` are the order-effect report
/// of D5 for real pairs: how many discordant pairs the arm that ran first won.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PairTally {
    pub wins: usize,
    pub losses: usize,
    pub ties: usize,
    pub by_kind: BTreeMap<String, KindTally>,
    pub discordant: usize,
    pub first_arm_wins: usize,
}

impl PairTally {
    /// Ties over pairs; 0 with no pairs.
    pub fn tie_rate(&self) -> f64 {
        let pairs = self.wins + self.losses + self.ties;
        if pairs == 0 {
            0.0
        } else {
            self.ties as f64 / pairs as f64
        }
    }
}

pub async fn pair_tally(pool: &SqlitePool, knowledge_id: i64) -> sqlx::Result<PairTally> {
    let mut tally = PairTally::default();
    for pair in complete_pairs(pool, knowledge_id).await? {
        let kind = tally.by_kind.entry(pair.kind).or_default();
        match pair.outcome {
            PairOutcome::Win => {
                tally.wins += 1;
                kind.wins += 1;
            }
            PairOutcome::Loss => {
                tally.losses += 1;
                kind.losses += 1;
            }
            PairOutcome::Tie => {
                tally.ties += 1;
                kind.ties += 1;
                continue;
            }
        }
        tally.discordant += 1;
        if matches!(
            (pair.order, pair.outcome),
            (Some(PairOrder::WithFirst), PairOutcome::Win)
                | (Some(PairOrder::WithoutFirst), PairOutcome::Loss)
        ) {
            tally.first_arm_wins += 1;
        }
    }
    Ok(tally)
}

/// Records the verdict of the exam once per principle and protocol version; a later call only
/// raises `applied`.
pub async fn persist_verdict(
    pool: &SqlitePool,
    knowledge_id: i64,
    decision: SprtDecision,
    applied: bool,
) -> sqlx::Result<()> {
    let tally = pair_tally(pool, knowledge_id).await?;
    let by_kind: serde_json::Map<String, serde_json::Value> = tally
        .by_kind
        .iter()
        .map(|(kind, t)| {
            let counts = serde_json::json!({"wins": t.wins, "losses": t.losses, "ties": t.ties});
            (kind.clone(), counts)
        })
        .collect();
    let decision = match decision {
        SprtDecision::Promote => "promote",
        SprtDecision::Expire => "expire",
        SprtDecision::Inconclusive => "inconclusive",
        SprtDecision::Continue => "continue",
    };
    sqlx::query(
        "INSERT INTO area_exam_verdicts
           (knowledge_id, decision, wins, losses, ties, by_kind, statistic, first_arm_wins,
            discordant, tie_rate, applied, protocol_version, created_at)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13
         WHERE NOT EXISTS (SELECT 1 FROM area_exam_verdicts
                           WHERE knowledge_id = ?1 AND protocol_version = ?12)",
    )
    .bind(knowledge_id)
    .bind(decision)
    .bind(tally.wins as i64)
    .bind(tally.losses as i64)
    .bind(tally.ties as i64)
    .bind(serde_json::Value::Object(by_kind).to_string())
    .bind(sprt_statistic(tally.wins, tally.losses))
    .bind(tally.first_arm_wins as i64)
    .bind(tally.discordant as i64)
    .bind(tally.tie_rate())
    .bind(applied)
    .bind(EXAM_PROTOCOL_VERSION)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await?;
    if applied {
        sqlx::query(
            "UPDATE area_exam_verdicts SET applied = 1
             WHERE knowledge_id = ? AND protocol_version = ?",
        )
        .bind(knowledge_id)
        .bind(EXAM_PROTOCOL_VERSION)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// The owner notice of a persisted verdict whose tie rate is above [`TIE_NOTICE_RATE`], returned
/// only to the call that flips `tie_notice_sent`. It changes neither the verdict nor the pair cap.
pub async fn take_tie_notice(pool: &SqlitePool, knowledge_id: i64) -> sqlx::Result<Option<String>> {
    let rate: Option<f64> = sqlx::query_scalar(
        "UPDATE area_exam_verdicts SET tie_notice_sent = 1
         WHERE knowledge_id = ? AND protocol_version = ? AND tie_notice_sent = 0 AND tie_rate > ?
         RETURNING tie_rate",
    )
    .bind(knowledge_id)
    .bind(EXAM_PROTOCOL_VERSION)
    .bind(TIE_NOTICE_RATE)
    .fetch_optional(pool)
    .await?;
    Ok(rate.map(|rate| {
        format!(
            "The exam of principle {knowledge_id} tied in {:.0}% of its pairs: its probe tasks \
             may not tell the two conditions apart.",
            rate * 100.0
        )
    }))
}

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
