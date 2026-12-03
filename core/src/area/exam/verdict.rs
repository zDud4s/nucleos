//! The verdict of the exam: pairs, tally, persisted SPRT decision and tie notice.

use std::collections::BTreeMap;

use sqlx::SqlitePool;

use super::{
    EXAM_PROTOCOL_VERSION, PairOrder, PairOutcome, Principle, SprtDecision, principle_text_hash,
    sprt_decision, sprt_statistic,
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
