//! Team runs as a source of learning: a run that ends (or whose refusal lands late) leaves one
//! `team_run_ended` row in the distiller's queue, keyed by `team_run_id`. Team rows carry
//! `project_id = ''` because a department works on no repository.

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use super::generalise::{Lesson, lesson_format, parse_lessons};
use super::{Cause, QueueRow};
use crate::area::admission::{
    Candidate, Verdict, is_retryable, log_rejection_signed, log_skip_marker, looks_project_specific,
};
use crate::map::intent::Extractor;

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
    /// The first FAILURE fingerprint of the group when it has one (only a fingerprint can be matched by a
    /// real-use recurrence), otherwise the first occurrence's `refused:<kind>`.
    pub target_signature: String,
    pub occurrences: Vec<Occurrence>,
}

/// The text a refused action is signed over: the same for the same action kind, so refusals of one kind
/// match across runs.
pub fn refusal_text(kind: &str) -> String {
    format!("error: owner rejected a team action of kind {kind}")
}

/// The text a failed team item is signed from: its stderr tail, then the tail of the extracted reply.
/// Shared with the area real-use sweep so both fingerprint a failure the same way.
pub(crate) fn failure_text(stdout: Option<&str>, stderr: Option<&str>) -> String {
    let reply = stdout
        .map(|s| crate::execution::runner::extract_reply(s).unwrap_or_else(|| s.to_string()))
        .unwrap_or_default();
    format!(
        "{}\n{}",
        super::clip_tail(stderr.unwrap_or(""), SIGN_CHARS),
        super::clip_tail(&reply, SIGN_CHARS)
    )
}

/// How many of the most recent failed items one scan reads.
pub(crate) const MAX_FAILED_ITEMS: i64 = 50;
/// Characters read from the end of each stream in SQL; equals `SIGN_CHARS`, so signing sees what it
/// always saw.
const TAIL_READ_CHARS: i64 = SIGN_CHARS as i64;

/// Whether a failed item's stream says the failure was the platform's, not the agent's craft: the
/// API rate-limited or hit a usage limit, or a transient API/network error. Such a failure says
/// nothing about how the agent works, so it never counts as a repeat. Reuses the runner's readers.
fn is_infra_failure(stdout: Option<&str>) -> bool {
    let Some(stdout) = stdout else {
        return false;
    };
    crate::execution::runner::failed_on_a_transient_api_error(stdout)
        || crate::accounts::adapters::classify_claude_stream(stdout, chrono::Utc::now()).is_some()
}

/// One failed team item: (team_run_id, agent_id, area, run_id, stdout, stderr).
type FailedItemRow = (String, String, String, i64, Option<String>, Option<String>);

/// Failed specialist items (runs.status = 'failed' only) and refused actions (state 'failed', error
/// 'rejected', ordinal set) of agents with an area, for every team run finished within the window.
pub async fn gather_occurrences(
    pool: &SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> sqlx::Result<Vec<Occurrence>> {
    let cutoff = (now - chrono::Duration::days(TEAM_WINDOW_DAYS)).to_rfc3339();
    let mut out = Vec::new();

    // Only the tails are read (the verdict and the error live at the end), and only the most recent
    // failures: a long-lived install must not pull every big blob of the window into memory.
    let failed_ids: Vec<(String, String, String, i64)> = sqlx::query_as(
        "SELECT i.team_run_id, i.agent_id, a.area, r.id
           FROM team_items i
           JOIN runs r ON r.id = i.run_id
           JOIN agents a ON a.id = i.agent_id
           JOIN team_runs t ON t.id = i.team_run_id
          WHERE i.state = 'failed' AND r.status = 'failed' AND a.area IS NOT NULL
            AND t.finished_at >= ?1
          ORDER BY t.finished_at DESC, i.team_run_id, i.ordinal
          LIMIT ?2",
    )
    .bind(&cutoff)
    .bind(MAX_FAILED_ITEMS)
    .fetch_all(pool)
    .await?;
    // The tails come from the run-output reader, one run at a time.
    let tail_of = |text: Option<String>| {
        text.map(|t| {
            crate::execution::runs::run_output::tail(&t, TAIL_READ_CHARS as usize).to_owned()
        })
    };
    let mut failed: Vec<FailedItemRow> = Vec::with_capacity(failed_ids.len());
    for (team_run_id, agent_id, area, run_id) in failed_ids {
        let output = crate::execution::runs::run_output::get(pool, run_id)
            .await?
            .unwrap_or_default();
        failed.push((
            team_run_id,
            agent_id,
            area,
            run_id,
            tail_of(output.stdout),
            tail_of(output.stderr),
        ));
    }
    for (team_run_id, agent_id, area, run_id, stdout, stderr) in failed {
        if is_infra_failure(stdout.as_deref()) {
            continue;
        }
        let text = failure_text(stdout.as_deref(), stderr.as_deref());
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
            target_signature: occurrences
                .iter()
                .find(|o| !o.target_signature.starts_with(REFUSED_PREFIX))
                .unwrap_or(&occurrences[0])
                .target_signature
                .clone(),
            occurrences,
        })
        .collect()
}

/// The prefix of the target signature of a refusal.
const REFUSED_PREFIX: &str = "refused:";

// ---- From a repeat to an admitted trial principle ----

/// At most this many repeats are generalised per team-run row (one model call each); the rest are
/// picked up by the next run that hits them, since gathering is windowed and consumes nothing.
pub const MAX_REPEATS_PER_ROW: usize = 3;
/// Occurrences shown to the model per repeat.
const MAX_CASES_SHOWN: usize = 6;
/// The prefix of the fingerprint a team-derived row carries.
const TEAM_FP_PREFIX: &str = "team:";

/// Why a team row could not be processed; the worker maps each to `fail` or `release`.
#[derive(Debug)]
pub enum TeamError {
    Db(sqlx::Error),
    Model(std::io::Error),
    /// The admission judge was unavailable or omitted a candidate: try the row again later.
    JudgeUnavailable,
    /// Too little of the day's model-call cap is left for even one generalise plus one judge run: the
    /// row waits (is released) for the next UTC day.
    OverBudget,
}

impl From<sqlx::Error> for TeamError {
    fn from(error: sqlx::Error) -> Self {
        TeamError::Db(error)
    }
}

const TEAM_STANDING: &str = "Several specialists of the same kind made the same mistake in different team runs. \
You get the cases, scrubbed. Answer with a JSON array and nothing else: either ONE lesson or `[]`. State ONE rule \
that would have prevented the mistake in ANY project: a lesson is an object with `layer` (procedural), `title` \
(one line), `body` (one or two imperative sentences) and `files` (always empty). No paths, names, ids or \
versions. `[]` when there is no general rule.";

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Disposition {
    Candidate,
    ProjectFact,
    Nothing,
}

#[derive(Debug, Clone)]
pub struct Proposed {
    pub repeat: Repeat,
    pub candidate: Candidate,
    /// JSON array, capped.
    pub evidence: String,
    /// The failing run's project, when one run of the repeat had one (project facts only).
    pub project: Option<String>,
    pub disposition: Disposition,
}

/// Pure: a lesson is a project fact when it names files, or a path, id, version or project name
/// (the same family as admission's generality check).
pub(crate) fn classify(lesson: &Lesson, project_names: &[String]) -> Disposition {
    if lesson.title.trim().is_empty() || lesson.body.trim().is_empty() {
        return Disposition::Nothing;
    }
    let text = format!("{}\n{}", lesson.title, lesson.body);
    if !lesson.files.is_empty() || looks_project_specific(&text, project_names) {
        Disposition::ProjectFact
    } else {
        Disposition::Candidate
    }
}

fn team_prompt(repeat: &Repeat) -> String {
    let mut out = format!(
        "Area: {}\nThe mistake: {}\nCases ({} in total):\n",
        repeat.area,
        repeat.headline,
        repeat.occurrences.len()
    );
    for (i, o) in repeat.occurrences.iter().take(MAX_CASES_SHOWN).enumerate() {
        out.push_str(&format!("--- case {} ---\n{}\n", i + 1, o.excerpt));
    }
    out
}

/// Model call for ONE repeat: at most one lesson. `Ok(None)` is an answer that is not a lesson array:
/// it spoils that repeat only, not the row (a failed call is still an `Err`).
async fn generalise_repeat(
    asked: Extractor<'_>,
    repeat: &Repeat,
) -> std::io::Result<Option<Vec<Lesson>>> {
    let answer = super::ask(asked, team_prompt(repeat), TEAM_STANDING, lesson_format()).await?;
    Ok(parse_lessons(&answer).ok())
}

/// `[{"t":"team_run",..}.., {"t":"run"|"team_action",..}..]`, capped to the newest items.
fn evidence_of(repeat: &Repeat) -> String {
    let id = |raw: &str| {
        raw.parse::<i64>()
            .map(serde_json::Value::from)
            .unwrap_or_else(|_| serde_json::Value::from(raw))
    };
    let runs: std::collections::BTreeSet<&str> = repeat
        .occurrences
        .iter()
        .map(|o| o.team_run_id.as_str())
        .collect();
    let mut items: Vec<serde_json::Value> = runs
        .into_iter()
        .map(|r| serde_json::json!({"t": "team_run", "id": r}))
        .collect();
    // Failures are gathered newest first and the cap keeps the tail, so append oldest first.
    items.extend(repeat.occurrences.iter().rev().map(|o| {
        let t = match o.kind {
            OccurrenceKind::Failure => "run",
            OccurrenceKind::Refusal => "team_action",
        };
        serde_json::json!({"t": t, "id": id(&o.evidence_id)})
    }));
    crate::knowledge::cap_evidence(&mut items);
    serde_json::Value::Array(items).to_string()
}

async fn already_proposed(pool: &SqlitePool, area: &str, fingerprint: &str) -> sqlx::Result<bool> {
    // Any status. A project fact is stored in project scope, so a row there stops it too. A rejected
    // row (or a skip marker) carries the signature in `gate_signature`, not in `fingerprint`.
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM knowledge
          WHERE (fingerprint = ?
                 AND ((scope_kind = 'area' AND scope_id = ?) OR scope_kind = 'project'))
             OR (gate_signature = ? AND status = 'rejected'
                 AND scope_kind = 'area' AND scope_id = ?)",
    )
    .bind(fingerprint)
    .bind(area)
    .bind(fingerprint)
    .bind(area)
    .fetch_one(pool)
    .await?;
    Ok(n > 0)
}

async fn project_of(pool: &SqlitePool, repeat: &Repeat) -> sqlx::Result<Option<String>> {
    for o in repeat
        .occurrences
        .iter()
        .filter(|o| o.kind == OccurrenceKind::Failure)
    {
        let Ok(run_id) = o.evidence_id.parse::<i64>() else {
            continue;
        };
        let project: Option<Option<String>> =
            sqlx::query_scalar("SELECT project_id FROM runs WHERE id = ?")
                .bind(run_id)
                .fetch_optional(pool)
                .await?;
        if let Some(project) = project.flatten().filter(|p| !p.is_empty()) {
            return Ok(Some(project));
        }
    }
    Ok(None)
}

/// Gather, count repeats that include `team_run_id`, skip the already-proposed, generalise, classify and
/// `precheck`. No judge runs here. A project fact skips `precheck` (it is not an area principle). A
/// repeat that yields nothing (no lesson, an unreadable answer, an empty lesson, or a candidate
/// `precheck` rejects) is recorded as a rejected row carrying its `team:<fp>` signature, so no later
/// run generalises it again.
pub async fn plan_candidates(
    pool: &SqlitePool,
    asked: Extractor<'_>,
    team_run_id: &str,
    now: DateTime<Utc>,
) -> Result<Vec<(String, Proposed)>, TeamError> {
    Ok(plan_within(pool, asked, team_run_id, now, usize::MAX)
        .await?
        .0)
}

/// [`plan_candidates`] that makes at most `max_repeats` generalise calls (the rest of the repeats wait
/// for a later run) and also returns how many calls it made.
async fn plan_within(
    pool: &SqlitePool,
    asked: Extractor<'_>,
    team_run_id: &str,
    now: DateTime<Utc>,
    max_repeats: usize,
) -> Result<(Vec<(String, Proposed)>, usize), TeamError> {
    let occurrences = gather_occurrences(pool, now).await?;
    let mut todo = Vec::new();
    for repeat in repeats(&occurrences) {
        if !repeat
            .occurrences
            .iter()
            .any(|o| o.team_run_id == team_run_id)
        {
            continue;
        }
        let fingerprint = format!("{TEAM_FP_PREFIX}{}", repeat.fingerprint);
        if already_proposed(pool, &repeat.area, &fingerprint).await? {
            continue;
        }
        if todo.len() >= MAX_REPEATS_PER_ROW.min(max_repeats) {
            if todo.is_empty() {
                return Err(TeamError::OverBudget);
            }
            break;
        }
        todo.push(repeat);
    }
    if todo.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let names = crate::area::admission::project_names(pool).await?;
    let mut planned = Vec::new();
    let mut calls = 0;
    for repeat in todo {
        let signature = format!("{TEAM_FP_PREFIX}{}", repeat.fingerprint);
        calls += 1;
        let answer = generalise_repeat(asked, &repeat)
            .await
            .map_err(TeamError::Model)?;
        let Some(lessons) = answer else {
            log_skip_marker(
                pool,
                &repeat.area,
                &signature,
                &repeat.headline,
                "generalise answer unreadable",
            )
            .await?;
            continue;
        };
        let Some(lesson) = lessons.into_iter().next() else {
            log_skip_marker(
                pool,
                &repeat.area,
                &signature,
                &repeat.headline,
                "generalise found no general rule",
            )
            .await?;
            continue;
        };
        let disposition = classify(&lesson, &names);
        if disposition == Disposition::Nothing {
            log_skip_marker(
                pool,
                &repeat.area,
                &signature,
                &repeat.headline,
                "generalise lesson was empty",
            )
            .await?;
            continue;
        }
        let candidate = Candidate {
            title: lesson.title.trim().to_owned(),
            body: lesson.body.trim().to_owned(),
            source_cite: None,
        };
        let project = if disposition == Disposition::ProjectFact {
            project_of(pool, &repeat).await?
        } else {
            let verdict = crate::area::admission::precheck(pool, &repeat.area, &candidate).await?;
            if let Verdict::Reject(why) = &verdict {
                log_rejection_signed(pool, &repeat.area, &candidate, why, Some(&signature)).await?;
                continue;
            }
            None
        };
        planned.push((
            repeat.area.clone(),
            Proposed {
                evidence: evidence_of(&repeat),
                repeat,
                candidate,
                project,
                disposition,
            },
        ));
    }
    Ok((planned, calls))
}

/// Writes the admitted ones in ONE transaction: a candidate as an area trial row (source 'distiller',
/// cause 'team_run_ended', fingerprint `team:<fp>`, `gate_signature` = the repeat's target signature), a
/// project fact as a project trial row when its run had a project (otherwise dropped). Returns the number
/// of AREA rows written.
pub async fn write_admitted(
    pool: &SqlitePool,
    planned: Vec<(String, Proposed, Verdict)>,
) -> sqlx::Result<usize> {
    use crate::knowledge::{
        AreaCandidate, Declaration, Kind, Layer, Provenance, record_area_trial,
        record_distilled_trial,
    };
    let mut tx = pool.begin().await?;
    let mut written = 0;
    for (area, p, verdict) in &planned {
        if *verdict != Verdict::Admit {
            continue;
        }
        let fingerprint = format!("{TEAM_FP_PREFIX}{}", p.repeat.fingerprint);
        match p.disposition {
            Disposition::Candidate => {
                let id = record_area_trial(
                    &mut tx,
                    &AreaCandidate {
                        area,
                        kind: Kind::Memory,
                        title: &p.candidate.title,
                        body: &p.candidate.body,
                        source: "distiller",
                        fingerprint: &fingerprint,
                        evidence: Some(&p.evidence),
                        distill_cause: Some(Cause::TeamRunEnded.as_str()),
                        layer: None,
                    },
                )
                .await?;
                // `AreaCandidate` has no gate signature; without it real use never demotes the row.
                sqlx::query("UPDATE knowledge SET gate_signature = ? WHERE id = ?")
                    .bind(&p.repeat.target_signature)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                written += 1;
            }
            Disposition::ProjectFact => {
                let Some(project) = p.project.as_deref() else {
                    continue;
                };
                record_distilled_trial(
                    &mut tx,
                    &Declaration {
                        project_id: Some(project),
                        origin_run_id: None,
                        kind: Kind::Memory,
                        title: &p.candidate.title,
                        body: &p.candidate.body,
                        reasoning: &p.repeat.headline,
                        supersedes: None,
                    },
                    &Provenance {
                        source: Some("distiller"),
                        distill_cause: Some(Cause::TeamRunEnded.as_str()),
                        evidence: Some(&p.evidence),
                        fingerprint: Some(&fingerprint),
                        layer: Some(Layer::Semantic),
                        ..Default::default()
                    },
                )
                .await?;
            }
            Disposition::Nothing => {}
        }
    }
    tx.commit().await?;
    Ok(written)
}

/// A project fact is not an area principle: record its rejection from the area (an event, and the
/// signature that stops the repeat being generalised again). Call after [`write_admitted`], which
/// is what routes the fact to project memory.
async fn reject_project_facts(
    pool: &SqlitePool,
    planned: &[(String, Proposed)],
) -> sqlx::Result<()> {
    for (area, p) in planned {
        if p.disposition != Disposition::ProjectFact {
            continue;
        }
        let signature = format!("{TEAM_FP_PREFIX}{}", p.repeat.fingerprint);
        log_rejection_signed(
            pool,
            area,
            &p.candidate,
            &crate::area::admission::RejectReason::NotGeneral,
            Some(&signature),
        )
        .await?;
    }
    Ok(())
}

/// [`process_team_end`] with the extractor given (the worker has it already).
pub async fn process_team_end_with(
    state: &crate::state::AppState,
    asked: Extractor<'_>,
    team_run_id: &str,
) -> Result<usize, TeamError> {
    Ok(process_within(state, asked, team_run_id, usize::MAX)
        .await?
        .0)
}

/// [`process_team_end_with`] under a budget of `budget` agent calls (each generalise run and each
/// judge run is one). Every repeat can cost its own generalise plus its own judge run, so at most
/// `budget / 2` repeats are taken; the rest wait for a later run. Returns (written, calls made).
async fn process_within(
    state: &crate::state::AppState,
    asked: Extractor<'_>,
    team_run_id: &str,
    budget: usize,
) -> Result<(usize, usize), TeamError> {
    let (planned, mut calls) =
        plan_within(&state.pool, asked, team_run_id, Utc::now(), budget / 2).await?;
    if planned.is_empty() {
        return Ok((0, calls));
    }
    // One judge run per area; project facts are not area principles and need no judge.
    let mut verdicts: Vec<Verdict> = vec![Verdict::Admit; planned.len()];
    let areas: std::collections::BTreeSet<&str> = planned
        .iter()
        .filter(|(_, p)| p.disposition == Disposition::Candidate)
        .map(|(a, _)| a.as_str())
        .collect();
    let mut retry = false;
    for area in areas {
        let idx: Vec<usize> = (0..planned.len())
            .filter(|&i| planned[i].0 == area && planned[i].1.disposition == Disposition::Candidate)
            .collect();
        let batch: Vec<Candidate> = idx
            .iter()
            .map(|&i| planned[i].1.candidate.clone())
            .collect();
        calls += 1;
        let got = crate::area::admission::admit_batch(state, area, batch).await?;
        for (&i, verdict) in idx.iter().zip(got) {
            if let Verdict::Reject(why) = &verdict {
                retry |= is_retryable(why);
                let signature = format!("{TEAM_FP_PREFIX}{}", planned[i].1.repeat.fingerprint);
                log_rejection_signed(
                    &state.pool,
                    area,
                    &planned[i].1.candidate,
                    why,
                    Some(&signature),
                )
                .await?;
            }
            verdicts[i] = verdict;
        }
    }
    let rows = planned
        .iter()
        .cloned()
        .zip(verdicts)
        .map(|((a, p), v)| (a, p, v))
        .collect();
    let written = write_admitted(&state.pool, rows).await?;
    reject_project_facts(&state.pool, &planned).await?;
    if retry {
        // What was judged is written and now skipped by its fingerprint; the rest waits for the judge.
        return Err(TeamError::JudgeUnavailable);
    }
    Ok((written, calls))
}

/// Contract 3.9: route, extractor, then [`process_team_end_with`]. A refused route is Ok(0).
pub async fn process_team_end(
    state: &crate::state::AppState,
    team_run_id: &str,
) -> Result<usize, TeamError> {
    let Ok(route) = crate::distill::model::route_for(state).await else {
        return Ok(0);
    };
    let asked = route.extractor(state.runner.as_ref(), &state.web.http);
    process_team_end_with(state, asked, team_run_id).await
}

/// Worker half: claims `team_run_ended` rows one by one and closes, fails or releases each.
pub(crate) async fn drain(state: &crate::state::AppState, asked: Extractor<'_>) {
    let pool = &state.pool;
    // Calls this pass made beyond the one the queue count credits to each closed row.
    let mut extra: usize = 0;
    loop {
        let row: QueueRow = match super::claim_team_end(pool, Utc::now()).await {
            Ok(Some(row)) => row,
            Ok(None) => break,
            Err(error) => {
                tracing::warn!("distillation: could not read the team rows: {error}");
                break;
            }
        };
        let now = Utc::now();
        let Some(team_run_id) = row.team_run_id.clone() else {
            super::fail(
                pool,
                &row,
                "vocabulary",
                "a team row without a team run",
                now,
            )
            .await;
            continue;
        };
        // The daily cap counts agent calls, not rows: what is left bounds this row's calls.
        let today = super::model_calls_today(pool, now).await.unwrap_or(0);
        let budget = (super::DISTILL_MODEL_CALLS_PER_DAY - today).max(0) as usize;
        let budget = budget.saturating_sub(extra);
        match process_within(state, asked, &team_run_id, budget).await {
            Ok((_, calls)) => {
                // A row that asked the model closes without an error note, which is how the cap
                // counts it (one call); the calls past the first are tracked in `extra`.
                let note = (calls == 0).then_some("nothing: no repeat");
                extra += calls.saturating_sub(1);
                let closed = async {
                    let mut tx = pool.begin().await?;
                    super::close_row(&mut tx, row.id, now, note).await?;
                    tx.commit().await
                }
                .await;
                if let Err(error) = closed {
                    tracing::warn!(%error, "distillation: could not close team row {}", row.id);
                }
            }
            Err(TeamError::Model(error)) if crate::models::local_gate::is_preempted(&error) => {
                super::release(pool, &row).await;
                break;
            }
            Err(TeamError::OverBudget) => {
                super::release(pool, &row).await;
                break;
            }
            Err(TeamError::Model(error)) => {
                super::fail(
                    pool,
                    &row,
                    "model",
                    &super::model_error_message(&error),
                    now,
                )
                .await
            }
            Err(TeamError::JudgeUnavailable) => {
                super::fail(
                    pool,
                    &row,
                    "judge",
                    "the admission judge was unavailable",
                    now,
                )
                .await
            }
            Err(TeamError::Db(_)) => {
                super::fail(pool, &row, "db", "writing the team lesson failed", now).await
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
