//! Writes a parsed study into the library: judged principles as area trial rows in ONE
//! transaction, exam tasks before it, rejections after it.

use std::collections::HashSet;

use sqlx::SqlitePool;

use super::parse::StudyOutput;
use crate::area::admission::{
    Candidate, JUDGE_UNAVAILABLE, RejectReason, Verdict, admit_batch_with, is_retryable,
    log_rejection, precheck_with,
};
use crate::area::agent_run::AgentText;
use crate::area::exam::{NewTask, TaskKind, add_task};
use crate::embed::Embedder;
use crate::knowledge::{AreaCandidate, Kind, Layer, record_area_trial, title_fingerprint};

#[derive(Debug, Default, PartialEq)]
pub struct IngestReport {
    /// Principles written as trial rows.
    pub principles: usize,
    /// Principles refused for a real reason (logged); an outage or an omitted item is not counted.
    pub rejected: usize,
    /// Exam tasks newly added.
    pub tasks: usize,
}

pub async fn ingest(
    pool: &SqlitePool,
    driver: &dyn AgentText,
    embedder: Option<&dyn Embedder>,
    area: &str,
    out: StudyOutput,
) -> Result<IngestReport, String> {
    let db = |e: sqlx::Error| e.to_string();

    // (1) Mechanical filter; the first of two principles with one title decides.
    let mut seen = HashSet::new();
    let mut survivors: Vec<(Candidate, String)> = Vec::new();
    let mut refused: Vec<(Candidate, RejectReason)> = Vec::new();
    for p in out.principles {
        if title_fingerprint(&p.title).is_some_and(|f| !seen.insert(f)) {
            continue;
        }
        let candidate = Candidate {
            title: p.title,
            body: p.body,
            source_cite: Some(p.source),
        };
        match precheck_with(pool, embedder, area, &candidate)
            .await
            .map_err(db)?
        {
            Verdict::Admit => survivors.push((candidate, p.claim)),
            Verdict::Reject(why) => refused.push((candidate, why)),
        }
    }

    // (2) One reviewer run for every survivor.
    let batch: Vec<Candidate> = survivors.iter().map(|(c, _)| c.clone()).collect();
    let verdicts = admit_batch_with(driver, area, batch).await;
    let mut admitted: Vec<(Candidate, String)> = Vec::new();
    let mut outage = !survivors.is_empty();
    for ((candidate, claim), verdict) in survivors.into_iter().zip(verdicts) {
        match verdict {
            Verdict::Admit => {
                outage = false;
                admitted.push((candidate, claim));
            }
            Verdict::Reject(why) => {
                outage &= is_retryable(&why);
                refused.push((candidate, why));
            }
        }
    }

    // (3) Tasks first: an orphan task bank is harmless, a half-written library is not.
    let mut tasks = 0;
    for task in out.tasks {
        let Some(kind) = TaskKind::parse(&task.kind) else {
            continue;
        };
        let known: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM area_exam_tasks WHERE area = ? AND prompt = ? LIMIT 1",
        )
        .bind(area)
        .bind(&task.prompt)
        .fetch_optional(pool)
        .await
        .map_err(db)?;
        if known.is_some() {
            continue;
        }
        let new = NewTask {
            kind,
            prompt: task.prompt,
            answer_key: task.answer_key,
            source_ref: task.source_ref,
        };
        // `Ok(None)`: the key failed validation, the task is dropped.
        if add_task(pool, area, &new).await.map_err(db)?.is_some() {
            tasks += 1;
        }
    }

    // (4) All admitted principles in one transaction: a failure rolls every one back.
    if !admitted.is_empty() {
        let mut tx = pool.begin().await.map_err(db)?;
        for (candidate, claim) in &admitted {
            let source = candidate.source_cite.as_deref().unwrap_or_default();
            let evidence = serde_json::json!([
                {"kind": "study_source", "source": source, "claim": claim}
            ])
            .to_string();
            let fingerprint = title_fingerprint(&candidate.title).unwrap_or_default();
            record_area_trial(
                &mut tx,
                &AreaCandidate {
                    area,
                    kind: Kind::Memory,
                    title: &candidate.title,
                    body: &candidate.body,
                    source: "study",
                    fingerprint: &fingerprint,
                    evidence: Some(&evidence),
                    distill_cause: Some("study"),
                    layer: Some(Layer::Procedural),
                },
            )
            .await
            .map_err(db)?;
        }
        tx.commit().await.map_err(db)?;
        crate::embed::nudge();
    }

    // (5) Rejections after the commit; a retryable reason is neither logged nor counted.
    let mut rejected = 0;
    for (candidate, why) in &refused {
        if is_retryable(why) {
            continue;
        }
        rejected += 1;
        if let Err(error) = log_rejection(pool, area, candidate, why).await {
            tracing::warn!(?error, area, "could not log a rejected study principle");
        }
    }

    let report = IngestReport {
        principles: admitted.len(),
        rejected,
        tasks,
    };
    if outage {
        return Err(JUDGE_UNAVAILABLE.to_owned());
    }
    if report == IngestReport::default() {
        return Err("the study produced nothing to record".to_owned());
    }
    Ok(report)
}
