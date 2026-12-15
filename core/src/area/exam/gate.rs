//! What the exam records when a run fails for infrastructure reasons, and the decisions it raises
//! for the owner (design D4, D5); and the effects gate over the A/A check and the infra asymmetry
//! (D5).

use sqlx::SqlitePool;

use super::{AaVerdict, EXAM_PROTOCOL_VERSION, aa_status_current, infra_asymmetry_blocks};

/// Logs one exam run that produced no result because the infrastructure failed.
pub async fn record_infra_failure(
    pool: &SqlitePool,
    area: &str,
    knowledge_id: i64,
    task_id: i64,
    condition: &str,
    reason: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO area_exam_infra_failures
           (area, knowledge_id, task_id, condition, reason, protocol_version, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(area)
    .bind(knowledge_id)
    .bind(task_id)
    .bind(condition)
    .bind(reason)
    .bind(EXAM_PROTOCOL_VERSION)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

/// Opens a decision for the owner, unless the same question is already open. True when it opened one.
pub async fn raise_owner_decision(pool: &SqlitePool, question: &str) -> sqlx::Result<bool> {
    // The write lock is taken first, so two callers cannot both see no open decision.
    let mut tx = crate::storage::begin_write(pool).await?;
    let open: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM decisions WHERE question = ? AND status = 'open'")
            .bind(question)
            .fetch_optional(&mut *tx)
            .await?;
    if open.is_some() {
        return Ok(false);
    }
    let now = chrono::Utc::now();
    let nanos = now.timestamp_nanos_opt().unwrap_or_default();
    sqlx::query(
        "INSERT INTO decisions (id, question, origin, at, status)
         VALUES (?, ?, 'exam', ?, 'open')",
    )
    .bind(format!("exam-{nanos}"))
    .bind(question)
    .bind(now.to_rfc3339())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    crate::decision_events::kick::notify();
    Ok(true)
}

/// Whether a verdict of the area may act on knowledge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffectsGate {
    Open,
    Blocked(String),
}

/// The gate with its two ways of being closed told apart.
pub(super) enum GateState {
    Open,
    /// Not enough evidence yet; carries the reason. Opens by itself as the exam runs.
    Pending(String),
    /// Needs the owner; carries the question to ask.
    Failed(String),
}

pub(super) async fn gate_state(pool: &SqlitePool, area: &str) -> sqlx::Result<GateState> {
    let aa = aa_status_current(pool, area).await?;
    if aa == AaVerdict::Fail {
        return Ok(GateState::Failed(format!(
            "Area {area}: the exam's A/A check failed, so verdicts are not applied. Clear it by \
             moving the area to a different engine, or by invalidating its A/A rows."
        )));
    }
    let mut counts = [(0u64, 0u64); 2];
    for (slot, condition) in counts.iter_mut().zip(["with", "without"]) {
        let failed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM area_exam_infra_failures
             WHERE area = ? AND condition = ? AND protocol_version = ?",
        )
        .bind(area)
        .bind(condition)
        .bind(EXAM_PROTOCOL_VERSION)
        .fetch_one(pool)
        .await?;
        let ok: i64 = sqlx::query_scalar(concat!(
            "SELECT COUNT(*) FROM area_exam_results r JOIN knowledge k ON k.id = r.knowledge_id
             WHERE k.scope_kind = 'area' AND k.scope_id = ? AND r.condition = ? AND ",
            super::valid_result_sql!("r")
        ))
        .bind(area)
        .bind(condition)
        .fetch_one(pool)
        .await?;
        *slot = (failed.max(0) as u64, ok.max(0) as u64);
    }
    let [(with_fail, with_ok), (without_fail, without_ok)] = counts;
    if infra_asymmetry_blocks(with_fail, with_ok, without_fail, without_ok) {
        return Ok(GateState::Failed(format!(
            "Area {area}: infra failures differ between the exam's two conditions, so verdicts \
             are not applied. Find why the runs fail, then invalidate the affected rows."
        )));
    }
    if aa == AaVerdict::Insufficient {
        return Ok(GateState::Pending(format!(
            "the A/A check of area {area} has too few pairs"
        )));
    }
    Ok(GateState::Open)
}

/// Whether the area's verdicts may be applied now, and why not.
pub async fn effects_gate(pool: &SqlitePool, area: &str) -> sqlx::Result<EffectsGate> {
    Ok(match gate_state(pool, area).await? {
        GateState::Open => EffectsGate::Open,
        GateState::Pending(why) | GateState::Failed(why) => EffectsGate::Blocked(why),
    })
}

/// The question of a failed gate, when this call opened its decision.
pub(super) async fn raise_gate(pool: &SqlitePool, area: &str) -> sqlx::Result<Option<String>> {
    if let GateState::Failed(question) = gate_state(pool, area).await?
        && raise_owner_decision(pool, &question).await?
    {
        return Ok(Some(question));
    }
    Ok(None)
}

/// Asks the owner about a failed gate; a gate that is only waiting for evidence asks nothing. True
/// when it opened a decision. An A/A failure is cleared by a different engine (a new status) or by
/// the owner invalidating the A/A rows, and the question says so.
pub async fn raise_gate_decision(pool: &SqlitePool, area: &str) -> sqlx::Result<bool> {
    Ok(raise_gate(pool, area).await?.is_some())
}
