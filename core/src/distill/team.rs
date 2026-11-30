//! Team runs as a source of learning: a run that ends (or whose refusal lands late) leaves one
//! `team_run_ended` row in the distiller's queue, keyed by `team_run_id`. Team rows carry
//! `project_id = ''` because a department works on no repository.

use sqlx::SqlitePool;

use super::Cause;

/// Writes one `team_run_ended` row (project_id '', team_run_id set). Ok(true) when inserted; Ok(false) when the run
/// does not exist, already has a row, or no agent of it belongs to an area (nothing could ever come of it).
pub async fn enqueue_team_end(pool: &SqlitePool, team_run_id: &str) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "INSERT OR IGNORE INTO distill_queue (cause, project_id, team_run_id, status, attempts, created_at)
         SELECT ?, '', r.id, 'pending', 0, ?
           FROM team_runs r
          WHERE r.id = ?
            AND EXISTS (SELECT 1 FROM team_items i JOIN agents a ON a.id = i.agent_id
                         WHERE i.team_run_id = r.id AND a.area IS NOT NULL)",
    )
    .bind(Cause::TeamRunEnded.as_str())
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(team_run_id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// A refusal that lands AFTER the run ended: a row keyed by (team_run_id, request_id = proposal_id) so the unique index
/// admits it next to the run's own row. Ok(false) while the run is still live (finish will enqueue it) or unknown.
pub async fn enqueue_team_refusal(pool: &SqlitePool, proposal_id: i64) -> sqlx::Result<bool> {
    let run: Option<(String, String)> = sqlx::query_as(
        "SELECT r.id, r.state FROM team_actions a JOIN team_runs r ON r.id = a.team_run_id
          WHERE a.proposal_id = ? LIMIT 1",
    )
    .bind(proposal_id)
    .fetch_optional(pool)
    .await?;
    let Some((team_run_id, state)) = run else {
        return Ok(false);
    };
    if !crate::team::TERMINAL_STATES.contains(&state.as_str()) {
        return Ok(false);
    }
    let done = sqlx::query(
        "INSERT OR IGNORE INTO distill_queue
             (cause, project_id, team_run_id, request_id, status, attempts, created_at)
         SELECT ?, '', r.id, ?, 'pending', 0, ?
           FROM team_runs r
          WHERE r.id = ?
            AND EXISTS (SELECT 1 FROM team_items i JOIN agents a ON a.id = i.agent_id
                         WHERE i.team_run_id = r.id AND a.area IS NOT NULL)",
    )
    .bind(Cause::TeamRunEnded.as_str())
    .bind(proposal_id)
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(&team_run_id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

// ---- Repeated failures of an area's agents across team runs (the pure core of the learning loop) ----
//
// Caveat: a refusal and a failure only share a fingerprint when their signed text normalises equal.

/// How far back earlier runs still count.
pub const TEAM_WINDOW_DAYS: i64 = 90;
/// A signature must show up in this many distinct team runs to be a repeat.
pub const MIN_DISTINCT_RUNS: usize = 2;
/// Characters of evidence kept per occurrence, tail first.
const EXCERPT_CHARS: usize = 600;
/// Characters of each stream read before signing.
const SIGN_CHARS: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OccurrenceKind {
    Failure,
    Refusal,
}

#[derive(Debug, Clone)]
pub struct Occurrence {
    pub team_run_id: String,
    pub agent_id: String,
    pub area: String,
    pub fingerprint: String,
    pub headline: String,
    pub kind: OccurrenceKind,
    /// Run id (failure) or team_action id (refusal), as text.
    pub evidence_id: String,
    /// Scrubbed, at most 600 chars, tail first; fed to the model.
    pub excerpt: String,
    /// What a gate would match on: the failure fingerprint, or `refused:<kind>` for a refusal.
    pub target_signature: String,
}

#[derive(Debug, Clone)]
pub struct Repeat {
    pub area: String,
    pub fingerprint: String,
    pub headline: String,
    /// Taken from the first occurrence of the group.
    pub target_signature: String,
    pub occurrences: Vec<Occurrence>,
}

/// The text a refused action is signed over: the same for the same action kind, so refusals of one kind
/// match across runs.
pub fn refusal_text(kind: &str) -> String {
    format!("error: owner rejected a team action of kind {kind}")
}

/// Failed specialist items (runs.status = 'failed' only) and refused actions (state 'failed', error
/// 'rejected', ordinal set) of agents with an area, for every team run finished within the window.
pub async fn gather_occurrences(
    pool: &SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> sqlx::Result<Vec<Occurrence>> {
    let cutoff = (now - chrono::Duration::days(TEAM_WINDOW_DAYS)).to_rfc3339();
    let mut out = Vec::new();

    let failed: Vec<(String, String, String, i64, Option<String>, Option<String>)> =
        sqlx::query_as(
            "SELECT i.team_run_id, i.agent_id, a.area, r.id, r.stdout, r.stderr
           FROM team_items i
           JOIN runs r ON r.id = i.run_id
           JOIN agents a ON a.id = i.agent_id
           JOIN team_runs t ON t.id = i.team_run_id
          WHERE i.state = 'failed' AND r.status = 'failed' AND a.area IS NOT NULL
            AND t.finished_at >= ?
          ORDER BY i.team_run_id, i.ordinal",
        )
        .bind(&cutoff)
        .fetch_all(pool)
        .await?;
    for (team_run_id, agent_id, area, run_id, stdout, stderr) in failed {
        let reply = stdout
            .as_deref()
            .map(|s| crate::execution::runner::extract_reply(s).unwrap_or_else(|| s.to_string()))
            .unwrap_or_default();
        let text = format!(
            "{}\n{}",
            super::clip_tail(stderr.as_deref().unwrap_or(""), SIGN_CHARS),
            super::clip_tail(&reply, SIGN_CHARS)
        );
        let Some(sig) = crate::knowledge::failure_signature(&text) else {
            continue;
        };
        out.push(Occurrence {
            team_run_id,
            agent_id,
            area,
            target_signature: sig.fingerprint.clone(),
            fingerprint: sig.fingerprint,
            headline: sig.headline,
            kind: OccurrenceKind::Failure,
            evidence_id: run_id.to_string(),
            excerpt: super::clip_tail(&super::extract::scrub(&text), EXCERPT_CHARS),
        });
    }

    let refused: Vec<(String, String, String, i64, String)> = sqlx::query_as(
        "SELECT x.team_run_id, i.agent_id, a.area, x.id, x.kind
           FROM team_actions x
           JOIN team_items i ON i.team_run_id = x.team_run_id AND i.ordinal = x.ordinal
           JOIN agents a ON a.id = i.agent_id
           JOIN team_runs t ON t.id = x.team_run_id
          WHERE x.state = 'failed' AND x.error = 'rejected' AND x.ordinal IS NOT NULL
            AND a.area IS NOT NULL AND t.finished_at >= ?
          ORDER BY x.id",
    )
    .bind(&cutoff)
    .fetch_all(pool)
    .await?;
    for (team_run_id, agent_id, area, action_id, kind) in refused {
        let text = refusal_text(&kind);
        let Some(sig) = crate::knowledge::failure_signature(&text) else {
            continue;
        };
        out.push(Occurrence {
            team_run_id,
            agent_id,
            area,
            fingerprint: sig.fingerprint,
            headline: sig.headline,
            kind: OccurrenceKind::Refusal,
            evidence_id: action_id.to_string(),
            excerpt: super::clip_tail(&super::extract::scrub(&text), EXCERPT_CHARS),
            target_signature: format!("refused:{kind}"),
        });
    }
    Ok(out)
}

/// Groups by (area, fingerprint) and keeps a group only when it spans at least `MIN_DISTINCT_RUNS`
/// distinct team runs; equal failures inside one run are one run. Sorted by area, then fingerprint.
pub fn repeats(occurrences: &[Occurrence]) -> Vec<Repeat> {
    let mut groups: std::collections::BTreeMap<(String, String), Vec<Occurrence>> =
        std::collections::BTreeMap::new();
    for o in occurrences {
        groups
            .entry((o.area.clone(), o.fingerprint.clone()))
            .or_default()
            .push(o.clone());
    }
    groups
        .into_iter()
        .filter(|(_, group)| {
            let runs: std::collections::BTreeSet<&str> =
                group.iter().map(|o| o.team_run_id.as_str()).collect();
            runs.len() >= MIN_DISTINCT_RUNS
        })
        .map(|((area, fingerprint), occurrences)| Repeat {
            area,
            fingerprint,
            headline: occurrences[0].headline.clone(),
            target_signature: occurrences[0].target_signature.clone(),
            occurrences,
        })
        .collect()
}

#[cfg(test)]
mod tests;
