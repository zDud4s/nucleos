//! The pool-facing half of the knowledge store.
//!
//! `knowledge.rs` makes the selection decision with zero I/O; this module fetches candidates,
//! gives them SQLite's FTS rank, and hands them to that pure selector. It also persists the
//! selector's trace once a run exists, and `trace_of` reads that decision for one run. A briefing
//! for work that never becomes a run leaves no trace: `run_knowledge.run_id` is deliberately NOT
//! NULL and references `runs` (D15).

use std::collections::HashMap;

use sqlx::SqlitePool;

use crate::knowledge::{self, Brief, Budget, Context, Scope, Scored};

/// Bound the query expression; `knowledge::MAX_READ` separately bounds candidates and rank reads.
const MAX_QUERY_TERMS: usize = 64;

/// The most knowledge rows one explicit recall returns.
pub const RECALL_LIMIT: usize = 10;

/// One approved answer returned by explicit recall.
#[derive(serde::Serialize)]
pub struct Recalled {
    pub id: i64,
    pub layer: String,
    pub kind: String,
    pub scope_kind: String,
    pub scope_id: Option<String>,
    pub source: String,
    pub observations: Option<i64>,
    pub evidence: Option<String>,
    pub title: String,
    pub body: String,
}

/// At the 30-second job tick, 64 units of each kind is 7,680 per hour, well above the rate at
/// which CLI-backed items and runs can finish. Each unit touches at most `knowledge::MAX_READ`
/// trace rows, so one pass also has a fixed counter-write ceiling.
const SWEEP_BATCH: i64 = 64;

/// Item statuses that are final without consulting their job. This mirrors `item_verdict`; the
/// `the_sweep_selects_exactly_the_items_item_verdict_calls_final` agreement test keeps the SQL
/// prefilter and the Rust verdict rule aligned.
const FINAL_ITEM_STATUSES: [&str; 8] = [
    "passed",
    "failed",
    "revert_failed",
    crate::execution::job::STATUS_CANCELLED,
    "gate_errored",
    crate::execution::job::STATUS_SKIPPED,
    crate::execution::job::STATUS_SUPERSEDED,
    "orphaned",
];

/// Briefing traces keep the same 90-day window as `feed::DEFAULT_RETENTION_DAYS` and
/// `council::DEFAULT_COUNCIL_RETENTION_DAYS`, not the transcript's 30 days. The risk in spec
/// section 13.6 is not the volume of one run: the consolidator grows the store by itself, so
/// candidates times runs grows quadratically.
pub const DEFAULT_KNOWLEDGE_TRACE_RETENTION_DAYS: i64 = 90;

const UNTRACED_MODES: [&str; 4] = [
    "assistant",
    crate::council::COUNCIL_MODE,
    crate::team::TEAM_MODE,
    crate::integrations::email::TRIAGE_MODE,
];

/// The trace window, overridable independently from the other hourly retention sweeps.
pub fn retention_days() -> i64 {
    std::env::var("NUCLEOS_KNOWLEDGE_TRACE_RETENTION_DAYS")
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(DEFAULT_KNOWLEDGE_TRACE_RETENTION_DAYS)
}

/// Words that carry no topic, English and Portuguese. A row that shares only these with a task
/// text is noise: FTS5 gives a term present in most rows an idf of about 1e-6, so such a row
/// scores about a millionth of a real match. They are compared lowercased, without quotes and
/// without edge punctuation; anything under [`MIN_TERM_CHARS`] is dropped by length instead.
const STOPWORDS: &[&str] = &[
    // English
    "the", "and", "for", "are", "but", "not", "you", "all", "any", "can", "had", "her", "was",
    "one", "our", "out", "has", "have", "with", "this", "that", "from", "they", "will", "would",
    "there", "their", "what", "about", "which", "when", "were", "been", "into", "than", "then",
    "them", "these", "those", "some", "such", "only", "also", "over", "your", "its", "does", "did",
    "should", "could", "just", "how", "why", "who", "whom", "while", "where", "after", "before",
    "each", "other", "more", "most", "very", "here", "being", "because", "between", "his", "him",
    "she", "too", "may", "might", "must", "shall", "per", "via", // Portuguese
    "que", "para", "com", "uma", "uns", "umas", "por", "como", "mais", "mas", "dos", "das", "nos",
    "nas", "não", "nao", "são", "sao", "foi", "ser", "ter", "tem", "está", "esta", "este", "isso",
    "isto", "esse", "essa", "seu", "sua", "seus", "suas", "pelo", "pela", "pelos", "pelas", "num",
    "numa", "ele", "ela", "eles", "elas", "quando", "onde", "entre", "sobre", "também", "tambem",
    "até", "ate", "muito", "depois", "antes", "cada", "qual", "quais", "sem", "ainda", "aos",
    "nem", "foram", "era", "estão", "estao", "têm", "tinha", "vai", "vão", "fazer",
];

/// A query term shorter than this many characters (after edge punctuation) is dropped.
const MIN_TERM_CHARS: usize = 3;

/// Whether a quoted `fts_query` term is worth searching: not a stopword, not too short.
fn is_topical(quoted: &str) -> bool {
    let word = quoted
        .trim_matches('"')
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase();
    word.chars().count() >= MIN_TERM_CHARS && !STOPWORDS.contains(&word.as_str())
}

/// Build an OR expression because an implicit FTS5 AND over a whole node prompt usually matches
/// no row and would leave the FTS signal at zero for every candidate.
///
/// Stopwords and terms under [`MIN_TERM_CHARS`] characters are dropped: the task text is a whole
/// prompt, and ORing "the" or "to" into the expression lets any row that merely contains them
/// match. When every term is dropped there is no expression (`None`).
fn match_expression(query: &str) -> Option<String> {
    let quoted = crate::search::fts_query(query);
    let mut terms: Vec<&str> = Vec::new();
    for term in quoted.split(' ') {
        if term.is_empty() || !is_topical(term) || terms.contains(&term) {
            continue;
        }
        terms.push(term);
        if terms.len() == MAX_QUERY_TERMS {
            break;
        }
    }
    (!terms.is_empty()).then(|| terms.join(" OR "))
}

/// Turn SQLite's negative bm25 ranks into one signal on the unit scale for this pass.
///
/// This divides by the best of the pass, so a real but weaker match can land far under
/// `knowledge::MIN_RELEVANCE` (one common term against a long strong row). The embedder path
/// keeps that value, because `s_sim` can carry such a row. When no query vector was computed,
/// [`of_with`] lifts the rows above [`LIFT_FLOOR`] through [`lift_fts`] afterwards; this function
/// itself does not change.
fn normalise_fts(bm25: &[Option<f64>]) -> Vec<f64> {
    let raw: Vec<Option<f64>> = bm25
        .iter()
        .map(|rank| rank.filter(|value| value.is_finite()).map(|value| -value))
        .collect();
    if !raw.iter().any(Option::is_some) {
        return vec![0.0; raw.len()];
    }

    // The floor is zero and not the weakest score of the pass: a matched row must never normalise
    // to 0, or the weakest of several matches would be indistinguishable from a non-match and fall
    // under `knowledge::MIN_RELEVANCE`. A sole match is still 1.0 (hi / hi).
    let lo = 0.0_f64;
    let hi = raw
        .iter()
        .map(|value| value.unwrap_or(0.0))
        .fold(f64::NEG_INFINITY, f64::max);
    if hi == lo {
        return raw
            .iter()
            .map(|value| if value.is_some() { 1.0 } else { 0.0 })
            .collect();
    }

    raw.iter()
        .map(|value| value.map_or(0.0, |value| (value - lo) / (hi - lo)))
        .collect()
}

/// The smallest pass-normalised FTS share [`lift_fts`] lifts. A bound on the lift, chosen over a
/// top-K cut because it is independent of how many rows the scope holds.
///
/// A stopword-only or near-noise match has a bm25 about 1e-6 of the best (FTS5 clamps the idf of
/// a term found in most rows to 1e-6), so it must not ride the lift into the briefing and be
/// credited. A real selective term of the task sits far above 1% of the best.
const LIFT_FLOOR: f64 = 0.01;

/// Lift a matched row's pass-normalised FTS signal onto `[MIN_RELEVANCE, 1.0]`, but only when the
/// row is at or above [`LIFT_FLOOR`].
///
/// Used only when no query vector exists, so FTS is the only textual signal and
/// [`normalise_fts`]'s division by the pass best would otherwise drop every real-but-weaker match
/// under the gate. Above the floor the map `MIN_RELEVANCE + (1 - MIN_RELEVANCE) * s` is affine and
/// increasing, so ordering and ties are unchanged and a best match stays `1.0`. A row below the
/// floor keeps its raw value, which is under `MIN_RELEVANCE`, so the gate drops it; the map as a
/// whole stays monotone. A row with no FTS hit (`0.0`, negative or not finite) stays `0.0`.
fn lift_fts(s_fts: f64) -> f64 {
    if !s_fts.is_finite() || s_fts <= 0.0 {
        return 0.0;
    }
    if s_fts < LIFT_FLOOR {
        return s_fts;
    }
    let floor = knowledge::MIN_RELEVANCE;
    (floor + (1.0 - floor) * s_fts.clamp(0.0, 1.0)).clamp(floor, 1.0)
}

async fn fts_ranks(
    pool: &SqlitePool,
    expression: &str,
    candidates: &[i64],
) -> sqlx::Result<HashMap<i64, f64>> {
    if candidates.is_empty() {
        return Ok(HashMap::new());
    }

    let placeholders = vec!["?"; candidates.len()].join(", ");
    // SAFETY: only literal `?` placeholders are interpolated, as in `knowledge::for_scope`.
    let sql = sqlx::AssertSqlSafe(format!(
        "SELECT rowid, bm25(knowledge_fts)
           FROM knowledge_fts
          WHERE knowledge_fts MATCH ?
            AND rowid IN ({placeholders})
          ORDER BY bm25(knowledge_fts)
          LIMIT ?"
    ));
    let mut query = sqlx::query_as(sql).bind(expression);
    for candidate in candidates {
        query = query.bind(candidate);
    }
    let rows: Vec<(i64, f64)> = query
        .bind(knowledge::MAX_READ as i64)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().collect())
}

/// The `active` rows of `scope`'s chain, outside the working layer, that match the FTS
/// `expression`, best match first and at most [`knowledge::MAX_READ`] of them.
///
/// For [`recall`], which used to filter [`knowledge::for_scope`]'s rows: those are the OLDEST
/// `knowledge::MAX_READ` by id, so in a scope holding more, every newer row was never searched at all. Here
/// the match comes first and the ceiling cuts the weakest matches instead.
async fn matching_for_scope(
    pool: &SqlitePool,
    scope: &Scope,
    expression: &str,
) -> sqlx::Result<Vec<knowledge::Known>> {
    let chain = scope.chain();
    let terms: Vec<&str> = chain
        .iter()
        .map(|_| "(scope_kind = ? AND scope_id IS ?)")
        .collect();
    let sql = format!(
        "WITH hits AS (
             SELECT rowid AS id, bm25(knowledge_fts) AS rank
               FROM knowledge_fts
              WHERE knowledge_fts MATCH ?
         )
         SELECT {columns}
           FROM knowledge JOIN hits USING (id)
          WHERE status = 'active' AND layer <> 'working'
            AND ({})
          ORDER BY hits.rank, id
          LIMIT ?",
        terms.join(" OR "),
        columns = knowledge::COLUMNS,
    );
    // SAFETY: as in `for_columns` — the interpolated parts are `COLUMNS` and one literal term per
    // link of the chain; every value is bound.
    let mut query =
        sqlx::query_as::<_, knowledge::Known>(sqlx::AssertSqlSafe(sql)).bind(expression);
    for (kind, id) in &chain {
        query = query.bind(*kind).bind(id.clone());
    }
    query.bind(knowledge::MAX_READ as i64).fetch_all(pool).await
}

/// Recall only D12-approved (`active`) knowledge in the daemon-selected scope.
///
/// `live` rows arrive ONLY through the automatic briefing. Like every other candidate, a `live`
/// row must first clear `knowledge::MIN_RELEVANCE` on its textual signal, and only then can a layer
/// floor apply: a live finding from node 1 reaches node 2 only when it matches node 2's task text,
/// and node 2 may not see the others. That is deliberate. Errors propagate here because the HTTP
/// handler decides how they are reported.
pub async fn recall(
    pool: &SqlitePool,
    scope: &Scope,
    query: &str,
    layer: Option<knowledge::Layer>,
) -> sqlx::Result<Vec<Recalled>> {
    let Some(expression) = match_expression(query) else {
        return Ok(Vec::new());
    };
    let mut known = matching_for_scope(pool, scope, &expression).await?;
    known.retain(|row| {
        row.layer != knowledge::Layer::Working.as_str()
            && layer.is_none_or(|layer| row.layer == layer.as_str())
            && knowledge::approved(row)
    });
    let candidate_ids: Vec<i64> = known.iter().map(|row| row.id).collect();
    let ranks = fts_ranks(pool, &expression, &candidate_ids).await?;
    known.retain(|row| ranks.contains_key(&row.id));
    known.sort_by(|left, right| {
        ranks[&left.id]
            .total_cmp(&ranks[&right.id])
            .then_with(|| left.id.cmp(&right.id))
    });

    Ok(known
        .into_iter()
        .take(RECALL_LIMIT)
        .map(|row| Recalled {
            id: row.id,
            layer: row.layer,
            kind: row.kind,
            scope_kind: row.scope_kind,
            scope_id: row.scope_id,
            source: row.source,
            observations: row.observations,
            evidence: row.evidence,
            title: row.title,
            body: row.body,
        })
        .collect())
}

/// Fetch the context's candidates, add their query-local FTS signal, and select without writing.
pub async fn of(pool: &SqlitePool, context: &Context, query: &str) -> sqlx::Result<Brief> {
    of_with(
        pool,
        context,
        query,
        crate::embed::installed().as_deref(),
        crate::embed::EMBED_TIMEOUT,
    )
    .await
}

/// [`of`] with the embedder and its deadline injected. One query embedding per briefing; a
/// timeout, an error or a missing vector leaves every `s_sim` at zero and the weights as before.
/// With no query vector, `s_fts` of rows at or above [`LIFT_FLOOR`] is lifted onto
/// `[MIN_RELEVANCE, 1.0]` (see [`lift_fts`]); with one, `s_fts` is the plain pass-normalised value.
/// Only the error kind is logged, never the query, a title, a body or a vector.
pub async fn of_with(
    pool: &SqlitePool,
    context: &Context,
    query: &str,
    embedder: Option<&dyn crate::embed::Embedder>,
    deadline: std::time::Duration,
) -> sqlx::Result<Brief> {
    let mut known = knowledge::for_context(pool, context).await?;
    let candidate_ids: Vec<i64> = known.iter().map(|candidate| candidate.id).collect();
    let ranks = match match_expression(query) {
        Some(expression) => match fts_ranks(pool, &expression, &candidate_ids).await {
            Ok(ranks) => ranks,
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "knowledge FTS ranking failed; continuing without matches"
                );
                HashMap::new()
            }
        },
        None => HashMap::new(),
    };
    let bm25: Vec<Option<f64>> = known
        .iter()
        .map(|candidate| ranks.get(&candidate.id).copied())
        .collect();
    for (candidate, s_fts) in known.iter_mut().zip(normalise_fts(&bm25)) {
        candidate.s_fts = s_fts;
    }
    let mut query_embedded = false;
    if let Some(embedder) = embedder {
        let text = format!("{query}\n{}", context.files.join("\n"));
        match tokio::time::timeout(deadline, embedder.embed_query(&text)).await {
            Ok(Ok(query_vector)) => {
                match crate::embed::vectors_for(pool, &candidate_ids, embedder.model()).await {
                    Ok(vectors) => {
                        query_embedded = true;
                        for candidate in known.iter_mut() {
                            candidate.s_sim = vectors
                                .get(&candidate.id)
                                .and_then(|row| crate::embed::cosine(&query_vector, row))
                                .map_or(0.0, |sim| f64::from(sim).clamp(0.0, 1.0));
                        }
                    }
                    Err(error) => {
                        tracing::warn!(
                            kind = ?std::mem::discriminant(&error),
                            "knowledge vectors could not be read; continuing without similarity"
                        );
                    }
                }
            }
            Ok(Err(error)) => {
                tracing::warn!(kind = ?error.kind(), "query embedding failed; continuing without it");
            }
            Err(_) => {
                tracing::warn!("query embedding timed out; continuing without it");
            }
        }
    }
    if query_embedded {
        let context = Context {
            query_embedded: true,
            ..context.clone()
        };
        return Ok(knowledge::select(&known, &context, &Budget::default()));
    }
    // FTS is the only textual signal here: lift every row at or above `LIFT_FLOOR` over the
    // relevance gate, see `lift_fts`. Unmatched rows stay at 0.0 and near-noise rows below the
    // floor keep their raw value; the gate drops both.
    for candidate in known.iter_mut() {
        candidate.s_fts = lift_fts(candidate.s_fts);
    }
    Ok(knowledge::select(&known, context, &Budget::default()))
}

/// A layer that cannot be read is a reason to say so, never a reason to refuse to start the node.
/// Every context outside `spawn_node` reads through this one best-effort helper.
pub async fn for_prompt(
    pool: &SqlitePool,
    context: &Context,
    query: &str,
    site: &'static str,
) -> Option<Brief> {
    match of(pool, context, query).await {
        Ok(briefing) => Some(briefing),
        Err(error) => {
            tracing::warn!(site, %error, "could not read what is known; continuing without it");
            None
        }
    }
}

/// Persist every candidate, shown or not, so the trace answers why a row lost.
///
/// The timestamp is RFC 3339 because `knowledge::recency` parses that format and treats anything
/// else as never shown; the credit pass also copies this value into `last_shown_at`.
pub async fn record(
    pool: &SqlitePool,
    run_id: i64,
    item_id: Option<i64>,
    trace: &[Scored],
) -> sqlx::Result<u64> {
    let mut tx = pool.begin().await?;
    let at = chrono::Utc::now().to_rfc3339();
    let mut inserted = 0;
    for candidate in trace {
        inserted += sqlx::query(
            "INSERT INTO run_knowledge
               (run_id, knowledge_id, item_id, shown, s_fts, s_sim, s_scope, s_structure,
                s_recency, s_use, at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(run_id)
        .bind(candidate.knowledge_id)
        .bind(item_id)
        .bind(candidate.shown)
        .bind(candidate.s_fts)
        .bind(candidate.s_sim)
        .bind(candidate.s_scope)
        .bind(candidate.s_structure)
        .bind(candidate.s_recency)
        .bind(candidate.s_use)
        .bind(&at)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    }
    tx.commit().await?;
    Ok(inserted)
}

/// Delete briefing explanations past their window without touching learned signal.
///
/// Migration 0143 makes `run_knowledge` the trace, not the signal: counters and recency live on
/// the knowledge row. [`record`] writes `at` as RFC 3339, so computing the cutoff in Rust makes
/// the TEXT comparison exact rather than mixing SQLite's space-separated datetime format with
/// RFC 3339's `T` separator.
pub async fn prune(
    pool: &SqlitePool,
    retain_days: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> sqlx::Result<u64> {
    if retain_days <= 0 {
        return Ok(0);
    }

    let cutoff = (now - chrono::Duration::days(retain_days)).to_rfc3339();
    Ok(sqlx::query("DELETE FROM run_knowledge WHERE at < ?")
        .bind(cutoff)
        .execute(pool)
        .await?
        .rows_affected())
}

/// The trace and its context for one run.
#[derive(serde::Serialize)]
pub struct RunTrace {
    pub run_id: i64,
    pub mode: Option<String>,
    pub traced: bool,
    pub reason: Option<&'static str>,
    pub items: Vec<TraceItem>,
}

/// One candidate the briefing considered, with each election signal kept separate.
#[derive(serde::Serialize, sqlx::FromRow)]
pub struct TraceItem {
    pub knowledge_id: i64,
    pub shown: bool,
    pub s_fts: f64,
    pub s_sim: f64,
    pub s_scope: f64,
    pub s_structure: f64,
    pub s_recency: f64,
    pub s_use: f64,
    pub at: String,
    pub layer: String,
    pub kind: String,
    pub scope_kind: String,
    pub scope_id: Option<String>,
    pub source: String,
    pub status: String,
    pub observations: Option<i64>,
    pub title: String,
    pub body: String,
}

/// Read the briefing decision for one run, naming why an existing run has no retained trace.
pub async fn trace_of(pool: &SqlitePool, run_id: i64) -> sqlx::Result<Option<RunTrace>> {
    let Some((mode, created_at)) = sqlx::query_as::<_, (Option<String>, String)>(
        "SELECT mode, created_at FROM runs WHERE id = ?",
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };

    let items = sqlx::query_as::<_, TraceItem>(
        "SELECT rk.knowledge_id, rk.shown, rk.s_fts, rk.s_sim, rk.s_scope, rk.s_structure,
                rk.s_recency, rk.s_use, rk.at, k.layer, k.kind, k.scope_kind, k.scope_id,
                k.source, k.status, k.observations, k.title, k.body
           FROM run_knowledge rk
           JOIN knowledge k ON k.id = rk.knowledge_id
          WHERE rk.run_id = ?
          ORDER BY rk.shown DESC, rk.knowledge_id ASC",
    )
    .bind(run_id)
    .fetch_all(pool)
    .await?;

    let traced = !items.is_empty();
    let reason = if traced {
        None
    } else if mode
        .as_deref()
        .is_some_and(|mode| UNTRACED_MODES.contains(&mode))
    {
        Some("no_trace_context")
    } else if chrono::DateTime::parse_from_rfc3339(&created_at).is_ok_and(|created_at| {
        created_at.with_timezone(&chrono::Utc)
            < chrono::Utc::now() - chrono::Duration::days(retention_days())
    }) {
        Some("past_retention")
    } else {
        Some("nothing_offered")
    };

    Ok(Some(RunTrace {
        run_id,
        mode,
        traced,
        reason,
        items,
    }))
}

/// What the work that received a briefing ultimately proved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Green,
    NotGreen,
    NoOutcome,
}

/// Map a final run to the signal it contributes to the knowledge it was shown.
pub fn run_verdict(
    status: &str,
    exit_code: Option<i64>,
    gate_status: Option<&str>,
) -> Option<Verdict> {
    if !crate::execution::runs::TERMINAL_RUN_STATUSES.contains(&status) {
        return None;
    }
    Some(match gate_status {
        Some("passed") => Verdict::Green,
        Some("failed") => Verdict::NotGreen,
        Some(_) => Verdict::NoOutcome,
        None => match status {
            "completed" => Verdict::Green,
            "failed" | "timed_out" if exit_code.is_some() => Verdict::NotGreen,
            _ => Verdict::NoOutcome,
        },
    })
}

/// Map an item state and its stored gate/run evidence to a final verdict.
pub fn item_verdict(
    state: crate::execution::job::ItemState,
    gate_status: Option<&str>,
    job_ended: bool,
    run: Option<(&str, Option<i64>)>,
) -> Option<Verdict> {
    use crate::execution::job::ItemState;

    let run_without_gate = || {
        run.and_then(|(status, exit_code)| run_verdict(status, exit_code, None))
            .unwrap_or(Verdict::NoOutcome)
    };
    match state {
        ItemState::Passed if gate_status == Some("passed") => Some(Verdict::Green),
        ItemState::Passed | ItemState::Failed => Some(run_without_gate()),
        ItemState::GateFailed | ItemState::RevertFailed => Some(Verdict::NotGreen),
        // Owner decision: credit must not depend on which side of a replan the sweep runs.
        // Replans supersede only gate_failed/failed items, so NULL keeps the prior run verdict.
        ItemState::Superseded => Some(match gate_status {
            Some("passed") => Verdict::Green,
            Some("failed") => Verdict::NotGreen,
            Some(_) => Verdict::NoOutcome,
            None => run_without_gate(),
        }),
        ItemState::GateErrored
        | ItemState::Cancelled
        | ItemState::Skipped
        | ItemState::Orphaned => Some(Verdict::NoOutcome),
        ItemState::Pending
        | ItemState::Running
        | ItemState::Implemented
        | ItemState::Merging
        | ItemState::Conflicted
        | ItemState::Reverted
        | ItemState::GateRetriable => job_ended.then_some(Verdict::NoOutcome),
    }
}

/// The same defensive ceiling used by the knowledge history walk.
const MAX_CHAIN_HOPS: usize = 50;

/// The run a run hands the standalone unit's verdict to, as a SQL expression over the `runs` row
/// aliased `r`: its `successor_run_id`, else for a `superseded` run the newest run resumed on a
/// grant of its proposals, else NULL. [`chain_end`] is the same rule step by step; the sweep needs
/// it as SQL to pick units whose chain has ended without walking each one.
const NEXT_HOP_SQL: &str = "COALESCE(r.successor_run_id,
        CASE WHEN r.status = 'superseded' THEN
            (SELECT g.run_id
               FROM action_grants g
               JOIN proposals p ON p.id = g.proposal_id
              WHERE p.run_id = r.id
              ORDER BY g.run_id DESC
              LIMIT 1)
        END)";

/// Follow handoffs and approval resumes to the run that owns the standalone unit's verdict.
async fn chain_end(pool: &SqlitePool, run_id: i64) -> sqlx::Result<i64> {
    let mut current = run_id;
    for _ in 0..MAX_CHAIN_HOPS {
        let (status, successor): (String, Option<i64>) =
            sqlx::query_as("SELECT status, successor_run_id FROM runs WHERE id = ?")
                .bind(current)
                .fetch_one(pool)
                .await?;
        if let Some(successor) = successor {
            current = successor;
            continue;
        }
        if status == "superseded" {
            let resume: Option<i64> = sqlx::query_scalar(
                "SELECT g.run_id
                   FROM action_grants g
                   JOIN proposals p ON p.id = g.proposal_id
                  WHERE p.run_id = ?
                  ORDER BY g.run_id DESC
                  LIMIT 1",
            )
            .bind(current)
            .fetch_optional(pool)
            .await?;
            if let Some(resume) = resume {
                current = resume;
                continue;
            }
        }
        return Ok(current);
    }
    Ok(current)
}

#[derive(Debug, Clone, Copy)]
enum Unit {
    Item(i64),
    Run(i64),
}

type ItemCreditRow = (String, Option<String>, i64, Option<i64>, i64, String);

/// Claim and credit every uncredited trace row for one unit in a single transaction.
///
/// `credited_at`, rather than the trace primary key, makes repeated passes idempotent. Claiming
/// first inside the transaction makes concurrent passes credit once. The counters remain on the
/// knowledge row so pruning may remove the trace without removing the learned signal.
async fn credit_rows(pool: &SqlitePool, unit: Unit, verdict: Verdict) -> sqlx::Result<u64> {
    let mut tx = pool.begin().await?;
    let credited_at = chrono::Utc::now().to_rfc3339();
    let claimed: Vec<(i64, bool, String)> = match unit {
        Unit::Item(item_id) => {
            sqlx::query_as(
                "UPDATE run_knowledge
                SET credited_at = ?
              WHERE item_id = ? AND credited_at IS NULL
          RETURNING knowledge_id, shown, at",
            )
            .bind(&credited_at)
            .bind(item_id)
            .fetch_all(&mut *tx)
            .await?
        }
        Unit::Run(run_id) => {
            sqlx::query_as(
                "UPDATE run_knowledge
                SET credited_at = ?
              WHERE run_id = ? AND item_id IS NULL AND credited_at IS NULL
          RETURNING knowledge_id, shown, at",
            )
            .bind(&credited_at)
            .bind(run_id)
            .fetch_all(&mut *tx)
            .await?
        }
    };

    let mut shown_at: HashMap<i64, String> = HashMap::new();
    for (knowledge_id, shown, at) in claimed {
        if !shown {
            continue;
        }
        match shown_at.get_mut(&knowledge_id) {
            Some(latest) if *latest < at => *latest = at,
            Some(_) => {}
            None => {
                shown_at.insert(knowledge_id, at);
            }
        }
    }

    let (outcome, green) = match verdict {
        Verdict::Green => (1, 1),
        Verdict::NotGreen => (1, 0),
        Verdict::NoOutcome => (0, 0),
    };
    let mut updated = 0;
    for (knowledge_id, at) in shown_at {
        updated += sqlx::query(
            "UPDATE knowledge
                SET shown_count = shown_count + 1,
                    outcome_count = outcome_count + ?,
                    green_count = green_count + ?,
                    last_shown_at = CASE
                        WHEN last_shown_at IS NULL OR last_shown_at < ? THEN ?
                        ELSE last_shown_at
                    END
              WHERE id = ?",
        )
        .bind(outcome)
        .bind(green)
        .bind(&at)
        .bind(&at)
        .bind(knowledge_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    }
    tx.commit().await?;
    Ok(updated)
}

async fn credit_item_by_id(pool: &SqlitePool, item_id: i64) -> sqlx::Result<u64> {
    let item: Option<ItemCreditRow> = sqlx::query_as(
        "SELECT i.status, i.gate_status, i.gate_attempts, i.run_id,
                j.gate_retries, j.status
           FROM job_nodes i
           JOIN jobs j ON j.id = i.job_id
          WHERE i.id = ?",
    )
    .bind(item_id)
    .fetch_optional(pool)
    .await?;
    let Some((status, gate_status, attempts, run_id, retries, job_status)) = item else {
        return Ok(0);
    };

    let run: Option<(String, Option<i64>)> = match run_id {
        Some(run_id) => {
            sqlx::query_as("SELECT status, exit_code FROM runs WHERE id = ?")
                .bind(run_id)
                .fetch_optional(pool)
                .await?
        }
        None => None,
    };
    let state = crate::execution::job::item_state_from(&status, attempts, retries);
    let job_ended = crate::execution::job::TERMINAL_STATUSES.contains(&job_status.as_str());
    let verdict = item_verdict(
        state,
        gate_status.as_deref(),
        job_ended,
        run.as_ref()
            .map(|(status, exit_code)| (status.as_str(), *exit_code)),
    );
    match verdict {
        Some(verdict) => credit_rows(pool, Unit::Item(item_id), verdict).await,
        None => Ok(0),
    }
}

/// Credit one job item once its item-level verdict is final.
pub async fn credit_item(pool: &SqlitePool, job_id: i64, ordinal: i64) -> sqlx::Result<u64> {
    let item_id: Option<i64> =
        sqlx::query_scalar("SELECT id FROM job_nodes WHERE job_id = ? AND ordinal = ?")
            .bind(job_id)
            .bind(ordinal)
            .fetch_optional(pool)
            .await?;
    match item_id {
        Some(item_id) => credit_item_by_id(pool, item_id).await,
        None => Ok(0),
    }
}

/// Credit one run's uncredited `item_id IS NULL` rows by the final run at the end of its handoff
/// or resume chain.
///
/// A standalone run owns all its rows this way. A job-node run owns only the rows traced with no
/// item (the singleton nodes plan, review, replan and bundle, which have no `job_nodes` row of
/// their own): `credit_rows` claims `item_id IS NULL` rows only, so the rows of an item node stay
/// with `credit_item` and are never counted twice.
pub async fn credit_run(pool: &SqlitePool, run_id: i64) -> sqlx::Result<u64> {
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM runs WHERE id = ?")
        .bind(run_id)
        .fetch_optional(pool)
        .await?;
    if exists.is_none() {
        return Ok(0);
    }

    let end = chain_end(pool, run_id).await?;
    let row: (String, Option<i64>, Option<String>) =
        sqlx::query_as("SELECT status, exit_code, gate_status FROM runs WHERE id = ?")
            .bind(end)
            .fetch_one(pool)
            .await?;
    match run_verdict(&row.0, row.1, row.2.as_deref()) {
        Some(verdict) => credit_rows(pool, Unit::Run(run_id), verdict).await,
        None => Ok(0),
    }
}

/// Retry a bounded batch of durable, uncredited units whose verdict is now final.
///
/// This follows the `job_notes.delivered_at IS NULL` queue precedent: because both the verdict and
/// trace are durable, a crash between the verdict and credit is repaired by the next sweep. Only
/// final units take a batch slot, and final units are visited oldest first by their monotonic ids.
/// The item prefilter exactly mirrors `item_verdict`. The run prefilter follows the unit's handoff
/// or approval-resume chain to its tail, as `chain_end` does, and requires the tail to be terminal,
/// so a terminal run whose chain is still live holds no slot until that tail ends.
async fn sweep_at_most(pool: &SqlitePool, batch: i64) -> sqlx::Result<u64> {
    let final_item_placeholders = vec!["?"; FINAL_ITEM_STATUSES.len()].join(", ");
    let terminal_job_placeholders =
        vec!["?"; crate::execution::job::TERMINAL_STATUSES.len()].join(", ");
    let mut item_query = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT DISTINCT rk.item_id
           FROM run_knowledge rk
           JOIN job_nodes i ON i.id = rk.item_id
           JOIN jobs j ON j.id = i.job_id
          WHERE rk.credited_at IS NULL
            AND rk.item_id IS NOT NULL
            AND (i.status IN ({final_item_placeholders})
                 OR (i.status = 'gate_failed' AND i.gate_attempts > j.gate_retries)
                 OR j.status IN ({terminal_job_placeholders}))
          ORDER BY rk.item_id
          LIMIT ?"
    )));
    for status in FINAL_ITEM_STATUSES {
        item_query = item_query.bind(status);
    }
    for status in crate::execution::job::TERMINAL_STATUSES {
        item_query = item_query.bind(status);
    }
    let item_ids: Vec<i64> = item_query.bind(batch).fetch_all(pool).await?;
    let mut total = 0;
    for item_id in item_ids {
        match credit_item_by_id(pool, item_id).await {
            Ok(credited) => total += credited,
            Err(error) => {
                tracing::warn!(item_id, error = %error, "knowledge item credit failed");
            }
        }
    }

    let terminal_run_placeholders =
        vec!["?"; crate::execution::runs::TERMINAL_RUN_STATUSES.len()].join(", ");
    // A unit's verdict belongs to the run at the end of its chain (`chain_end`), so the slot goes
    // to a unit whose chain TAIL is terminal, not to one whose own run is. The recursion is
    // `chain_end` in SQL: a `successor_run_id` first, else, for a `superseded` run, the newest
    // grant resumed from its proposals; capped at the same `MAX_CHAIN_HOPS`. Each row carries its
    // own next hop (`nxt`), so the tail is the row with none left, or the one at the cap.
    let mut run_query = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "WITH RECURSIVE chain(unit_id, cur, nxt, hops) AS (
             SELECT u.run_id, r.id, {NEXT_HOP_SQL}, 0
               FROM (SELECT DISTINCT rk.run_id
                       FROM run_knowledge rk
                      WHERE rk.credited_at IS NULL
                        AND rk.item_id IS NULL) u
               JOIN runs r ON r.id = u.run_id
             UNION ALL
             SELECT c.unit_id, r.id, {NEXT_HOP_SQL}, c.hops + 1
               FROM chain c
               JOIN runs r ON r.id = c.nxt
              WHERE c.hops < {MAX_CHAIN_HOPS}
         )
         SELECT c.unit_id
           FROM chain c
           JOIN runs tail ON tail.id = c.cur
          WHERE (c.nxt IS NULL OR c.hops >= {MAX_CHAIN_HOPS})
            AND tail.status IN ({terminal_run_placeholders})
          ORDER BY c.unit_id
          LIMIT ?"
    )));
    for status in crate::execution::runs::TERMINAL_RUN_STATUSES {
        run_query = run_query.bind(status);
    }
    let run_ids: Vec<i64> = run_query.bind(batch).fetch_all(pool).await?;
    for run_id in run_ids {
        match credit_run(pool, run_id).await {
            Ok(credited) => total += credited,
            Err(error) => {
                tracing::warn!(run_id, error = %error, "knowledge run credit failed");
            }
        }
    }
    Ok(total)
}

pub async fn sweep(pool: &SqlitePool) -> sqlx::Result<u64> {
    sweep_at_most(pool, SWEEP_BATCH).await
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, fs, path::Path};

    use chrono::DateTime;

    use sqlx::{Row, SqlitePool};

    use super::{
        LIFT_FLOOR, MAX_QUERY_TERMS, SWEEP_BATCH, Verdict, credit_item, credit_run, fts_ranks,
        item_verdict, lift_fts, match_expression, normalise_fts, of, prune, record, run_verdict,
        sweep, sweep_at_most, trace_of,
    };
    use crate::execution::job::ItemState;
    use crate::knowledge::{Context, Scope, Scored};

    const BRIEFED_CONTEXTS: &[&str] = &[
        "assistant/turn.rs",
        "council/seat_run.rs",
        "http/agents.rs",
        "execution/job/spawn.rs",
        "loadout.rs",
        "execution/runs/create.rs",
        "team/launch.rs",
    ];
    const UNBRIEFED_LAUNCHERS: &[(&str, &str)] = &[
        (
            "map/intent.rs",
            "map derivation is deliberately unbriefed because it creates the map that later scopes briefing",
        ),
        (
            "execution/runs/spawn.rs",
            "spawn_run is the launcher; create_run_with in runs/create.rs briefs through brief::for_prompt, as when both were runs.rs",
        ),
    ];

    async fn test_pool() -> SqlitePool {
        crate::testdb::fresh_pool().await
    }

    async fn seed(
        pool: &SqlitePool,
        scope_kind: &str,
        scope_id: Option<&str>,
        title: &str,
    ) -> sqlx::Result<i64> {
        let result = sqlx::query(
            "INSERT INTO knowledge
               (layer, scope_kind, scope_id, source, kind, title, body, status, created_at, folder_id)
             VALUES ('semantic', ?, ?, 'owner', 'memory', ?, 'body', 'active',
                     '2026-08-19T00:00:00+00:00',
                     (SELECT id FROM brain_folders WHERE kind = 'inbox'))",
        )
        .bind(scope_kind)
        .bind(scope_id)
        .bind(title)
        .execute(pool)
        .await?;
        Ok(result.last_insert_rowid())
    }

    fn scored(knowledge_id: i64, shown: bool) -> Scored {
        Scored {
            knowledge_id,
            shown,
            s_fts: 0.0,
            s_sim: 0.0,
            s_scope: 0.0,
            s_structure: 0.0,
            s_recency: 0.0,
            s_use: 0.0,
            score: 0.0,
        }
    }

    async fn seed_run(
        pool: &SqlitePool,
        status: &str,
        exit_code: Option<i64>,
        gate_status: Option<&str>,
        job_id: Option<i64>,
    ) -> sqlx::Result<i64> {
        let result = sqlx::query(
            "INSERT INTO runs
               (prompt, status, mode, exit_code, gate_status, job_id, created_at)
             VALUES ('p', ?, 'worktree', ?, ?, ?, ?)",
        )
        .bind(status)
        .bind(exit_code)
        .bind(gate_status)
        .bind(job_id)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(pool)
        .await?;
        Ok(result.last_insert_rowid())
    }

    async fn seed_job(pool: &SqlitePool, status: &str, retries: i64) -> sqlx::Result<i64> {
        let result = sqlx::query(
            "INSERT INTO jobs (project_id, project_root, status, max_items, gate_retries, created_at)
             VALUES ('p1', 'C:/tmp', ?, 1, ?, ?)",
        )
        .bind(status)
        .bind(retries)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(pool)
        .await?;
        Ok(result.last_insert_rowid())
    }

    async fn seed_item(
        pool: &SqlitePool,
        job_id: i64,
        status: &str,
        gate_status: Option<&str>,
        gate_attempts: i64,
        run_id: Option<i64>,
    ) -> sqlx::Result<i64> {
        let result = sqlx::query(
            "INSERT INTO job_nodes
               (job_id, node_id, ordinal, description, status, gate_status, gate_attempts, run_id)
             VALUES (?, 'implement', 0, 'item', ?, ?, ?, ?)",
        )
        .bind(job_id)
        .bind(status)
        .bind(gate_status)
        .bind(gate_attempts)
        .bind(run_id)
        .execute(pool)
        .await?;
        Ok(result.last_insert_rowid())
    }

    async fn counters(
        pool: &SqlitePool,
        knowledge_id: i64,
    ) -> sqlx::Result<(i64, i64, i64, Option<String>)> {
        sqlx::query_as(
            "SELECT shown_count, outcome_count, green_count, last_shown_at
               FROM knowledge WHERE id = ?",
        )
        .bind(knowledge_id)
        .fetch_one(pool)
        .await
    }

    async fn seed_three(pool: &SqlitePool) -> sqlx::Result<()> {
        seed(pool, "machine", None, "house rule").await?;
        seed(pool, "project", Some("p1"), "zanzibar rollout").await?;
        seed(pool, "project", Some("p1"), "plain note").await?;
        Ok(())
    }

    fn context() -> Context {
        Context {
            chain: vec![Scope::Machine, Scope::Project("p1".into())],
            files: vec![],
            communities: vec![],
            node: None,
            gate: None,
            query_embedded: false,
            agent: None,
            team: None,
            area: None,
        }
    }

    /// The briefing trace has its own 90-day window: the same as the feed and council sweeps in
    /// the hourly loop, not the transcript's 30 days. What expires is the explanation of a
    /// briefing. Pruning touches no signal because the counters and `last_shown_at` live on the
    /// knowledge row. `prune_transcripts` is the precedent for the shape and the counter-example
    /// for the mechanism: it empties columns and deletes no rows. The row itself is NOT deleted,
    /// and that is the whole design.
    #[tokio::test]
    async fn pruning_the_trace_loses_the_explanation_and_no_signal() -> sqlx::Result<()> {
        let pool = test_pool().await;
        let now = chrono::Utc::now();
        let old_at = (now - chrono::Duration::days(91)).to_rfc3339();
        let recent_at = (now - chrono::Duration::days(1)).to_rfc3339();
        let last_shown_at = (now - chrono::Duration::days(2)).to_rfc3339();
        let measured = seed(&pool, "machine", None, "measured").await?;
        let untouched = seed(&pool, "machine", None, "untouched").await?;
        let run_id = seed_run(&pool, "completed", Some(0), Some("passed"), None).await?;

        sqlx::query(
            "UPDATE knowledge
                SET shown_count = 3, outcome_count = 2, green_count = 1, last_shown_at = ?
              WHERE id = ?",
        )
        .bind(&last_shown_at)
        .bind(measured)
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO run_knowledge
               (run_id, knowledge_id, shown, s_fts, s_scope, s_structure, s_recency, s_use, at,
                credited_at)
             VALUES (?, ?, 1, 0.0, 0.0, 0.0, 0.0, 0.0, ?, NULL)",
        )
        .bind(run_id)
        .bind(measured)
        .bind(&old_at)
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO run_knowledge
               (run_id, knowledge_id, shown, s_fts, s_scope, s_structure, s_recency, s_use, at,
                credited_at)
             VALUES (?, ?, 0, 0.0, 0.0, 0.0, 0.0, 0.0, ?, ?)",
        )
        .bind(run_id)
        .bind(untouched)
        .bind(&recent_at)
        .bind(&recent_at)
        .execute(&pool)
        .await?;

        let before = counters(&pool, measured).await?;
        assert_eq!(prune(&pool, 90, now).await?, 1);
        let remaining: Vec<(i64, String)> =
            sqlx::query_as("SELECT knowledge_id, at FROM run_knowledge")
                .fetch_all(&pool)
                .await?;
        assert_eq!(remaining, vec![(untouched, recent_at)]);
        assert_eq!(counters(&pool, measured).await?, before);
        let knowledge_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM knowledge")
            .fetch_one(&pool)
            .await?;
        assert_eq!(knowledge_rows, 2);

        assert_eq!(prune(&pool, 0, now).await?, 0);
        let trace_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM run_knowledge")
            .fetch_one(&pool)
            .await?;
        assert_eq!(trace_rows, 1);
        Ok(())
    }

    #[tokio::test]
    async fn the_trace_prune_reads_by_age_through_an_index() -> sqlx::Result<()> {
        let pool = test_pool().await;
        let plan = sqlx::query("EXPLAIN QUERY PLAN DELETE FROM run_knowledge WHERE at < ?")
            .bind("2026-01-01T00:00:00+00:00")
            .fetch_all(&pool)
            .await?;

        assert!(plan.iter().any(|row| {
            row.try_get::<String, _>("detail")
                .is_ok_and(|detail| detail.contains("idx_run_knowledge_at"))
        }));
        Ok(())
    }

    #[test]
    fn the_fts_signal_is_min_max_within_one_pass() {
        assert_eq!(normalise_fts(&[None, None]), vec![0.0, 0.0]);
        assert_eq!(
            normalise_fts(&[Some(-4.0), Some(-1.0), None]),
            vec![1.0, 0.25, 0.0]
        );
        assert_eq!(normalise_fts(&[Some(-3.0)]), vec![1.0]);
        assert_eq!(normalise_fts(&[Some(-2.0), Some(-2.0)]), vec![1.0, 1.0]);
        // A matched row never normalises to 0: the weakest match keeps its proportion of the best.
        assert_eq!(normalise_fts(&[Some(-4.0), Some(-1.0)]), vec![1.0, 0.25]);
        assert_eq!(normalise_fts(&[Some(f64::NAN), Some(-1.0)]), vec![0.0, 1.0]);

        assert_eq!(match_expression(""), None);
        assert_eq!(match_expression("\"\" \""), None);
        // Every term of this one is a stopword or under three characters: no expression at all.
        assert_eq!(match_expression("a b a"), None);
        assert_eq!(match_expression("the to of and is"), None);
        assert_eq!(match_expression("zan b zan"), Some("\"zan\"".into()));
    }

    #[test]
    fn stopwords_and_short_tokens_never_reach_the_match_expression() {
        assert_eq!(
            match_expression("The zanzibar rollout to the migration, and a db"),
            Some("\"zanzibar\" OR \"rollout\" OR \"migration,\"".into())
        );
        // Portuguese stopwords, matched on the lowercased word.
        assert_eq!(
            match_expression("Para a migração COM o zanzibar"),
            Some("\"migração\" OR \"zanzibar\"".into())
        );
        // The dedupe and the cap still apply to what is left.
        assert_eq!(
            match_expression("zanzibar the zanzibar"),
            Some("\"zanzibar\"".into())
        );
        let many = (0..MAX_QUERY_TERMS + 10)
            .map(|n| format!("term{n}"))
            .collect::<Vec<_>>()
            .join(" the ");
        let expression = match_expression(&many).expect("the terms are topical");
        assert_eq!(expression.split(" OR ").count(), MAX_QUERY_TERMS);
    }

    #[tokio::test]
    async fn the_fts_rank_read_is_bounded_to_the_candidates() -> sqlx::Result<()> {
        let pool = test_pool().await;
        let a = seed(&pool, "project", Some("p1"), "zanzibar rollout").await?;
        let _b = seed(&pool, "project", Some("p2"), "zanzibar elsewhere").await?;

        let ranks = fts_ranks(&pool, "\"zanzibar\"", &[a]).await?;
        assert_eq!(ranks.keys().copied().collect::<Vec<_>>(), vec![a]);
        assert!(fts_ranks(&pool, "\"zanzibar\"", &[]).await?.is_empty());
        Ok(())
    }

    const LIFT_QUERY: &str = "zanzibar rollout migration shared";

    /// One long strong match, five rows sharing only the term `shared`, fourteen rows that match
    /// nothing. Returns `(strong, weak, unmatched)` ids; every row is active and in `p1`.
    ///
    /// `shared` is a real, selective term here: it sits in 6 of 20 rows, so FTS5 gives it a
    /// positive idf (about 0.8; a term in more than half the rows is clamped to 1e-6, which is what
    /// a stopword looks like). A weak row therefore lands well above [`LIFT_FLOOR`] and under
    /// `MIN_RELEVANCE` before the lift, which is the case the lift exists for.
    async fn seed_lift_corpus(pool: &SqlitePool) -> sqlx::Result<(i64, Vec<i64>, Vec<i64>)> {
        async fn row(pool: &SqlitePool, title: &str, body: &str) -> sqlx::Result<i64> {
            let result = sqlx::query(
                "INSERT INTO knowledge
                   (layer, scope_kind, scope_id, source, kind, title, body, status, created_at, folder_id)
                 VALUES ('semantic', 'project', 'p1', 'owner', 'memory', ?, ?, 'active',
                         '2026-08-19T00:00:00+00:00',
                         (SELECT id FROM brain_folders WHERE kind = 'inbox'))",
            )
            .bind(title)
            .bind(body)
            .execute(pool)
            .await?;
            Ok(result.last_insert_rowid())
        }

        let strong = row(
            pool,
            "zanzibar rollout migration",
            "zanzibar rollout migration shared plan: the zanzibar rollout needs the migration              before the shared cache moves; zanzibar migration, rollout order, shared owner.",
        )
        .await?;
        let mut weak = Vec::new();
        for n in 0..5 {
            weak.push(
                row(
                    pool,
                    &format!("weak note {n}"),
                    &format!("a shared remark number {n} about something else entirely"),
                )
                .await?,
            );
        }
        let mut unmatched = Vec::new();
        for n in 0..14 {
            unmatched.push(
                row(
                    pool,
                    &format!("unrelated note {n}"),
                    &format!("lunch menu number {n}"),
                )
                .await?,
            );
        }
        Ok((strong, weak, unmatched))
    }

    /// The pass-normalised FTS value each candidate would carry without the lift.
    async fn plain_fts(pool: &SqlitePool, ids: &[i64]) -> sqlx::Result<Vec<f64>> {
        let expression = match_expression(LIFT_QUERY).expect("the query has terms");
        let ranks = fts_ranks(pool, &expression, ids).await?;
        let bm25: Vec<Option<f64>> = ids.iter().map(|id| ranks.get(id).copied()).collect();
        Ok(normalise_fts(&bm25))
    }

    fn trace_row(brief: &crate::knowledge::Brief, id: i64) -> &Scored {
        brief
            .trace
            .iter()
            .find(|row| row.knowledge_id == id)
            .expect("every admitted candidate is traced")
    }

    #[tokio::test]
    async fn fts_lift_keeps_weak_but_real_matches_in_the_briefing_without_an_embedder()
    -> sqlx::Result<()> {
        let pool = test_pool().await;
        let (strong, weak, _unmatched) = seed_lift_corpus(&pool).await?;

        // The collapse this lift answers: every weak match is real (a selective term, so above
        // the lift floor) yet under the gate.
        let mut ids = vec![strong];
        ids.extend(&weak);
        let plain = plain_fts(&pool, &ids).await?;
        assert_eq!(plain[0], 1.0);
        assert!(
            plain[1..]
                .iter()
                .all(|s| *s >= LIFT_FLOOR && *s < crate::knowledge::MIN_RELEVANCE),
            "{plain:?}"
        );

        let brief = super::of_with(
            &pool,
            &context(),
            LIFT_QUERY,
            None,
            std::time::Duration::from_secs(2),
        )
        .await?;
        let strong_row = trace_row(&brief, strong);
        assert!(strong_row.shown);
        assert_eq!(strong_row.s_fts, 1.0);
        for id in &weak {
            let row = trace_row(&brief, *id);
            assert!(
                row.s_fts >= crate::knowledge::MIN_RELEVANCE,
                "{}",
                row.s_fts
            );
            assert!(row.s_fts < strong_row.s_fts);
            assert!(row.shown, "a weak but real match is briefed");
        }
        let block = brief.block.as_deref().unwrap_or_default();
        assert!(block.contains("weak note 0") && block.contains("zanzibar rollout migration"));
        Ok(())
    }

    #[tokio::test]
    async fn fts_lift_still_drops_a_row_with_no_match() -> sqlx::Result<()> {
        let pool = test_pool().await;
        let (_strong, _weak, unmatched) = seed_lift_corpus(&pool).await?;

        let brief = super::of_with(
            &pool,
            &context(),
            LIFT_QUERY,
            None,
            std::time::Duration::from_secs(2),
        )
        .await?;
        for id in unmatched {
            let row = trace_row(&brief, id);
            assert_eq!(row.s_fts, 0.0);
            assert!(!row.shown);
        }
        let block = brief.block.as_deref().unwrap_or_default();
        assert!(!block.contains("unrelated note"));
        Ok(())
    }

    #[test]
    fn fts_lift_is_an_order_preserving_map_onto_the_gate_and_one() {
        let floor = crate::knowledge::MIN_RELEVANCE;
        assert_eq!(lift_fts(0.0), 0.0);
        assert_eq!(lift_fts(-0.5), 0.0);
        assert_eq!(lift_fts(-0.0), 0.0);
        assert_eq!(lift_fts(f64::NAN), 0.0);
        assert_eq!(lift_fts(f64::INFINITY), 0.0);
        assert_eq!(lift_fts(f64::NEG_INFINITY), 0.0);
        assert_eq!(lift_fts(1.0), 1.0);
        assert_eq!(lift_fts(2.0), 1.0);

        // From the floor up the map is strictly increasing and lands on `[MIN_RELEVANCE, 1.0]`.
        let samples = [LIFT_FLOOR, 0.0915, 0.1, 0.25, 0.5, 0.9, 1.0];
        let lifted: Vec<f64> = samples.iter().map(|s| lift_fts(*s)).collect();
        assert!(
            lifted.windows(2).all(|pair| pair[0] < pair[1]),
            "{lifted:?}"
        );
        assert!(lifted.iter().all(|s| (floor..=1.0).contains(s)));
        assert_eq!(lifted[lifted.len() - 1], 1.0);
    }

    #[test]
    fn fts_lift_leaves_a_row_under_its_floor_at_the_raw_value() {
        let floor = crate::knowledge::MIN_RELEVANCE;
        // Just under the floor: not lifted, so the gate still drops it.
        let under = LIFT_FLOOR * 0.99;
        assert_eq!(lift_fts(under), under);
        assert!(lift_fts(under) < floor);
        for noise in [1e-12, 1e-8, 1e-6, 1e-3] {
            assert_eq!(lift_fts(noise), noise);
            assert!(lift_fts(noise) < floor);
        }
        // At the floor it is lifted onto the gate and above.
        assert!(lift_fts(LIFT_FLOOR) >= floor);
        // Monotone across the floor: nothing under it outranks anything at or above it.
        assert!(lift_fts(under) < lift_fts(LIFT_FLOOR));
    }

    /// A row that shares only stopwords with the task text must not be briefed on the no-embedder
    /// path. Before the stopword filter, `the`/`to` were ORed into the expression and the row
    /// matched, then rode the lift over the relevance gate and was credited.
    #[tokio::test]
    async fn a_row_matching_only_stopwords_is_not_briefed_without_an_embedder() -> sqlx::Result<()>
    {
        let pool = test_pool().await;
        let real = seed(&pool, "project", Some("p1"), "zanzibar rollout migration").await?;
        let noise = seed(
            &pool,
            "project",
            Some("p1"),
            "the plan to move the cache to the new region",
        )
        .await?;
        let query = "the zanzibar rollout to the migration";

        let brief = super::of_with(
            &pool,
            &context(),
            query,
            None,
            std::time::Duration::from_secs(2),
        )
        .await?;
        assert!(trace_row(&brief, real).shown);
        let noise_row = trace_row(&brief, noise);
        assert_eq!(noise_row.s_fts, 0.0, "the stopwords are not searched");
        assert!(!noise_row.shown);
        let block = brief.block.as_deref().unwrap_or_default();
        assert!(block.contains("zanzibar rollout migration") && !block.contains("new region"));

        // A task text made only of stopwords and short tokens briefs nothing through FTS.
        let brief = super::of_with(
            &pool,
            &context(),
            "the to of and a",
            None,
            std::time::Duration::from_secs(2),
        )
        .await?;
        assert!(brief.trace.iter().all(|row| row.s_fts == 0.0 && !row.shown));
        Ok(())
    }

    #[tokio::test]
    async fn fts_lift_leaves_the_embedder_path_untouched() -> sqlx::Result<()> {
        let pool = test_pool().await;
        let (strong, weak, unmatched) = seed_lift_corpus(&pool).await?;
        let mut ids = vec![strong];
        ids.extend(&weak);
        let plain = plain_fts(&pool, &ids).await?;

        // A query vector orthogonal to every stored one: `s_sim` is 0, so only `s_fts` can pass.
        for id in ids.iter().chain(&unmatched) {
            seed_vector(&pool, *id, &[0.0, 1.0]).await?;
        }
        let fake = crate::embed::FakeEmbedder::new("fake", vec![], Some(vec![1.0, 0.0]));
        let brief = super::of_with(
            &pool,
            &context(),
            LIFT_QUERY,
            Some(&fake),
            std::time::Duration::from_secs(2),
        )
        .await?;

        for (id, expected) in ids.iter().zip(&plain) {
            let row = trace_row(&brief, *id);
            assert_eq!(row.s_fts, *expected, "the embedder path is not lifted");
        }
        assert!(trace_row(&brief, strong).shown);
        for id in &weak {
            let row = trace_row(&brief, *id);
            assert!(row.s_fts < crate::knowledge::MIN_RELEVANCE);
            assert_eq!(row.s_sim, 0.0);
            assert!(!row.shown, "under the gate with the old normalisation");
        }
        for id in &unmatched {
            assert_eq!(trace_row(&brief, *id).s_fts, 0.0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_briefing_leaves_one_trace_row_per_candidate_with_the_five_signals()
    -> sqlx::Result<()> {
        let pool = test_pool().await;
        seed_three(&pool).await?;
        let now = chrono::Utc::now().to_rfc3339();
        let run_id = sqlx::query(
            "INSERT INTO runs (prompt, status, mode, created_at)
             VALUES ('p', 'running', 'worktree', ?)",
        )
        .bind(now)
        .execute(&pool)
        .await?
        .last_insert_rowid();

        let brief = of(&pool, &context(), "zanzibar please").await?;
        assert_eq!(record(&pool, run_id, None, &brief.trace).await?, 3);

        let rows = sqlx::query(
            "SELECT k.title, rk.shown, rk.s_fts, rk.s_scope, rk.s_structure,
                    rk.s_recency, rk.s_use, rk.at, rk.credited_at, rk.item_id
               FROM run_knowledge rk
               JOIN knowledge k ON k.id = rk.knowledge_id
              WHERE rk.run_id = ?
              ORDER BY rk.knowledge_id",
        )
        .bind(run_id)
        .fetch_all(&pool)
        .await?;
        assert_eq!(rows.len(), 3);

        let block = brief.block.as_deref().unwrap_or_default();
        let mut machine_scope = None;
        let mut project_scopes = Vec::new();
        for row in rows {
            let title: String = row.try_get("title")?;
            let shown: bool = row.try_get("shown")?;
            let s_fts: f64 = row.try_get("s_fts")?;
            let s_scope: f64 = row.try_get("s_scope")?;
            let s_structure: f64 = row.try_get("s_structure")?;
            let s_recency: f64 = row.try_get("s_recency")?;
            let s_use: f64 = row.try_get("s_use")?;
            let at: String = row.try_get("at")?;
            let credited_at: Option<String> = row.try_get("credited_at")?;
            let item_id: Option<i64> = row.try_get("item_id")?;

            DateTime::parse_from_rfc3339(&at).expect("trace timestamps are RFC 3339");
            assert!(credited_at.is_none());
            assert!(item_id.is_none());
            assert_eq!(shown, block.contains(&title));
            assert!(s_structure.is_finite());
            assert!(s_recency.is_finite());
            assert!(s_use.is_finite());

            if title == "zanzibar rollout" {
                assert_eq!(s_fts, 1.0);
                project_scopes.push(s_scope);
            } else {
                assert_eq!(s_fts, 0.0);
                if title == "house rule" {
                    machine_scope = Some(s_scope);
                } else {
                    project_scopes.push(s_scope);
                }
            }
        }
        let machine_scope = machine_scope.expect("the machine row is traced");
        assert!(project_scopes.iter().all(|scope| machine_scope < *scope));
        Ok(())
    }

    /// `(knowledge_id, s_sim, score)` of every candidate, in a stable order.
    fn sims_and_scores(brief: &crate::knowledge::Brief) -> Vec<(i64, f64, f64)> {
        let mut rows: Vec<_> = brief
            .trace
            .iter()
            .map(|s| (s.knowledge_id, s.s_sim, s.score))
            .collect();
        rows.sort_by_key(|row| row.0);
        rows
    }

    async fn seed_vector(pool: &SqlitePool, id: i64, vector: &[f32]) -> sqlx::Result<()> {
        let mut conn = pool.acquire().await?;
        crate::embed::store_in(&mut conn, id, "fake", vector).await
    }

    #[tokio::test]
    async fn a_briefing_with_a_query_vector_writes_s_sim_to_the_trace() -> sqlx::Result<()> {
        let pool = test_pool().await;
        let id = seed(&pool, "project", Some("p1"), "zanzibar rollout").await?;
        seed_vector(&pool, id, &[1.0, 0.0]).await?;
        let run_id = seed_run(&pool, "running", None, None, None).await?;
        let fake = crate::embed::FakeEmbedder::new("fake", vec![], Some(vec![1.0, 0.0]));

        let brief = super::of_with(
            &pool,
            &context(),
            "zanzibar please",
            Some(&fake),
            std::time::Duration::from_secs(2),
        )
        .await?;
        assert_eq!(record(&pool, run_id, None, &brief.trace).await?, 1);

        let stored: f64 = sqlx::query_scalar(
            "SELECT s_sim FROM run_knowledge WHERE run_id = ? AND knowledge_id = ?",
        )
        .bind(run_id)
        .bind(id)
        .fetch_one(&pool)
        .await?;
        assert!(stored > 0.0);
        let trace = trace_of(&pool, run_id).await?.expect("the run exists");
        assert_eq!(trace.items.len(), 1);
        assert!(trace.items[0].s_sim > 0.0);
        Ok(())
    }

    #[tokio::test]
    async fn an_embedder_past_its_deadline_leaves_todays_weights() -> sqlx::Result<()> {
        let pool = test_pool().await;
        seed_three(&pool).await?;
        for id in 1..=3 {
            seed_vector(&pool, id, &[1.0, 0.0]).await?;
        }
        let slow = crate::embed::FakeEmbedder::slow(std::time::Duration::from_secs(1));

        let late = super::of_with(
            &pool,
            &context(),
            "zanzibar please",
            Some(&slow),
            std::time::Duration::from_millis(20),
        )
        .await?;
        let plain = super::of_with(
            &pool,
            &context(),
            "zanzibar please",
            None,
            std::time::Duration::from_millis(20),
        )
        .await?;
        let late = sims_and_scores(&late);
        assert_eq!(late.len(), 3);
        assert!(late.iter().all(|row| row.1 == 0.0));
        assert_eq!(late, sims_and_scores(&plain));
        Ok(())
    }

    #[tokio::test]
    async fn a_failing_embedder_leaves_todays_weights() -> sqlx::Result<()> {
        let pool = test_pool().await;
        seed_three(&pool).await?;
        for id in 1..=3 {
            seed_vector(&pool, id, &[1.0, 0.0]).await?;
        }
        let failing = crate::embed::FakeEmbedder::failing();
        let deadline = std::time::Duration::from_secs(60);

        let broken = super::of_with(
            &pool,
            &context(),
            "zanzibar please",
            Some(&failing),
            deadline,
        )
        .await?;
        let plain = super::of_with(&pool, &context(), "zanzibar please", None, deadline).await?;
        let broken = sims_and_scores(&broken);
        assert_eq!(broken.len(), 3);
        assert!(broken.iter().all(|row| row.1 == 0.0));
        assert_eq!(broken, sims_and_scores(&plain));
        Ok(())
    }

    #[tokio::test]
    async fn a_candidate_without_a_vector_gets_zero_similarity() -> sqlx::Result<()> {
        let pool = test_pool().await;
        let with = seed(&pool, "project", Some("p1"), "has a vector").await?;
        let without = seed(&pool, "project", Some("p1"), "has none").await?;
        seed_vector(&pool, with, &[1.0, 0.0]).await?;
        let fake = crate::embed::FakeEmbedder::new("fake", vec![], Some(vec![1.0, 0.0]));

        let brief = super::of_with(
            &pool,
            &context(),
            "anything",
            Some(&fake),
            std::time::Duration::from_secs(2),
        )
        .await?;
        let rows = sims_and_scores(&brief);
        let sim_of = |id: i64| rows.iter().find(|row| row.0 == id).map(|row| row.1);
        assert!(sim_of(with).expect("traced") > 0.0);
        assert_eq!(sim_of(without), Some(0.0));
        Ok(())
    }

    #[tokio::test]
    async fn a_run_trace_carries_the_five_signals_apart_and_the_lines_that_lost() -> sqlx::Result<()>
    {
        let pool = test_pool().await;
        let loser = seed(&pool, "machine", None, "the line that lost").await?;
        let shown = seed(&pool, "project", Some("p1"), "the line that was shown").await?;
        let run_id = seed_run(&pool, "completed", Some(0), Some("passed"), None).await?;
        let trace = [
            Scored {
                knowledge_id: loser,
                shown: false,
                s_fts: 0.61,
                s_sim: 0.0,
                s_scope: 0.72,
                s_structure: 0.83,
                s_recency: 0.94,
                s_use: 0.15,
                score: 0.0,
            },
            Scored {
                knowledge_id: shown,
                shown: true,
                s_fts: 0.11,
                s_sim: 0.0,
                s_scope: 0.22,
                s_structure: 0.33,
                s_recency: 0.44,
                s_use: 0.55,
                score: 0.0,
            },
        ];
        record(&pool, run_id, None, &trace).await?;

        let answer = trace_of(&pool, run_id)
            .await?
            .expect("the run exists, so its trace has an answer");
        assert_eq!(answer.run_id, run_id);
        assert_eq!(answer.mode.as_deref(), Some("worktree"));
        assert!(answer.traced);
        assert_eq!(answer.reason, None);
        assert_eq!(answer.items.len(), 2);

        let winner = &answer.items[0];
        assert_eq!(winner.knowledge_id, shown);
        assert!(winner.shown);
        assert_eq!(winner.s_fts, 0.11);
        assert_eq!(winner.s_scope, 0.22);
        assert_eq!(winner.s_structure, 0.33);
        assert_eq!(winner.s_recency, 0.44);
        assert_eq!(winner.s_use, 0.55);
        assert_eq!(winner.title, "the line that was shown");
        assert_eq!(winner.layer, "semantic");
        assert_eq!(winner.source, "owner");

        let lost = &answer.items[1];
        assert_eq!(lost.knowledge_id, loser);
        assert!(!lost.shown);
        assert_eq!(lost.s_fts, 0.61);
        assert_eq!(lost.s_scope, 0.72);
        assert_eq!(lost.s_structure, 0.83);
        assert_eq!(lost.s_recency, 0.94);
        assert_eq!(lost.s_use, 0.15);
        assert_eq!(lost.title, "the line that lost");
        Ok(())
    }

    #[tokio::test]
    async fn a_run_in_a_context_that_leaves_no_trace_says_so_instead_of_answering_empty()
    -> sqlx::Result<()> {
        let pool = test_pool().await;
        let assistant = seed_run(&pool, "completed", Some(0), None, None).await?;
        let council = seed_run(&pool, "completed", Some(0), None, None).await?;

        for (run_id, mode) in [
            (assistant, "assistant"),
            (council, crate::council::COUNCIL_MODE),
        ] {
            sqlx::query("UPDATE runs SET mode = ? WHERE id = ?")
                .bind(mode)
                .bind(run_id)
                .execute(&pool)
                .await?;
            let answer = trace_of(&pool, run_id).await?.expect("the run exists");
            assert!(!answer.traced);
            assert_eq!(answer.reason, Some("no_trace_context"));
            assert!(answer.items.is_empty());
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_run_past_the_retention_window_says_its_trace_is_gone() -> sqlx::Result<()> {
        let pool = test_pool().await;
        let old = seed_run(&pool, "completed", Some(0), None, None).await?;
        let today = seed_run(&pool, "completed", Some(0), None, None).await?;
        let old_at = (chrono::Utc::now() - chrono::Duration::days(200)).to_rfc3339();
        sqlx::query("UPDATE runs SET mode = 'real', created_at = ? WHERE id = ?")
            .bind(old_at)
            .bind(old)
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE runs SET mode = 'real' WHERE id = ?")
            .bind(today)
            .execute(&pool)
            .await?;

        let old_answer = trace_of(&pool, old).await?.expect("the old run exists");
        assert!(!old_answer.traced);
        assert_eq!(old_answer.reason, Some("past_retention"));

        let today_answer = trace_of(&pool, today).await?.expect("today's run exists");
        assert!(!today_answer.traced);
        assert_eq!(today_answer.reason, Some("nothing_offered"));
        Ok(())
    }

    #[tokio::test]
    async fn a_run_nobody_knows_has_no_trace_at_all() -> sqlx::Result<()> {
        let pool = test_pool().await;
        assert!(trace_of(&pool, 999_999).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_chat_turn_is_briefed_and_leaves_no_trace() -> sqlx::Result<()> {
        let pool = test_pool().await;
        seed_three(&pool).await?;

        let brief = of(&pool, &context(), "zanzibar").await?;
        assert!(
            brief
                .block
                .as_deref()
                .is_some_and(|block| block.contains("zanzibar rollout"))
        );
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM run_knowledge")
            .fetch_one(&pool)
            .await?;
        assert_eq!(count, 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_green_run_credits_the_rows_it_was_shown_and_only_those() -> sqlx::Result<()> {
        let pool = test_pool().await;
        let shown = seed(&pool, "machine", None, "shown").await?;
        let hidden = seed(&pool, "machine", None, "hidden").await?;
        let run_id = seed_run(&pool, "completed", Some(0), Some("passed"), None).await?;
        record(
            &pool,
            run_id,
            None,
            &[scored(shown, true), scored(hidden, false)],
        )
        .await?;

        assert_eq!(credit_run(&pool, run_id).await?, 1);
        let shown_counts = counters(&pool, shown).await?;
        assert_eq!((shown_counts.0, shown_counts.1, shown_counts.2), (1, 1, 1));
        DateTime::parse_from_rfc3339(shown_counts.3.as_deref().unwrap())
            .expect("last_shown_at is RFC 3339");
        assert_eq!(counters(&pool, hidden).await?, (0, 0, 0, None));
        let credited: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM run_knowledge WHERE run_id = ? AND credited_at IS NOT NULL",
        )
        .bind(run_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(credited, 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_job_node_credits_by_the_verdict_of_its_item_and_not_of_its_run() -> sqlx::Result<()>
    {
        let pool = test_pool().await;
        let knowledge_id = seed(&pool, "machine", None, "item verdict").await?;
        let job_id = seed_job(&pool, "gate_failed", 0).await?;
        let run_id = seed_run(&pool, "completed", Some(0), Some("passed"), Some(job_id)).await?;
        let item_id = seed_item(
            &pool,
            job_id,
            "gate_failed",
            Some("failed"),
            1,
            Some(run_id),
        )
        .await?;
        record(&pool, run_id, Some(item_id), &[scored(knowledge_id, true)]).await?;

        assert_eq!(credit_run(&pool, run_id).await?, 0);
        assert_eq!(counters(&pool, knowledge_id).await?, (0, 0, 0, None));
        assert_eq!(credit_item(&pool, job_id, 0).await?, 1);
        let credited = counters(&pool, knowledge_id).await?;
        assert_eq!((credited.0, credited.1, credited.2), (1, 1, 0));
        Ok(())
    }

    #[tokio::test]
    async fn a_singleton_job_node_run_is_credited_once_by_its_run_chain_verdict() -> sqlx::Result<()>
    {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "completed", 0).await?;

        // An item node: its rows carry the item id and belong to `credit_item` alone.
        let item_knowledge = seed(&pool, "machine", None, "item row").await?;
        let item_run = seed_run(&pool, "completed", Some(0), Some("passed"), Some(job_id)).await?;
        let item_id = seed_item(&pool, job_id, "passed", Some("passed"), 0, Some(item_run)).await?;
        record(
            &pool,
            item_run,
            Some(item_id),
            &[scored(item_knowledge, true)],
        )
        .await?;

        // A singleton node (plan/review/replan/bundle): job_id set on the run, item_id NULL on
        // its rows. One is credited directly, the other by the sweep.
        let direct_knowledge = seed(&pool, "machine", None, "singleton direct").await?;
        let direct_run =
            seed_run(&pool, "completed", Some(0), Some("passed"), Some(job_id)).await?;
        record(&pool, direct_run, None, &[scored(direct_knowledge, true)]).await?;
        let swept_knowledge = seed(&pool, "machine", None, "singleton swept").await?;
        let swept_run = seed_run(&pool, "failed", Some(1), None, Some(job_id)).await?;
        record(&pool, swept_run, None, &[scored(swept_knowledge, true)]).await?;

        // credit_run on an item node's run claims nothing: its rows have an item id.
        assert_eq!(credit_run(&pool, item_run).await?, 0);
        assert_eq!(counters(&pool, item_knowledge).await?, (0, 0, 0, None));

        // credit_run credits the singleton once, by the verdict of its own run chain.
        assert_eq!(credit_run(&pool, direct_run).await?, 1);
        let direct = counters(&pool, direct_knowledge).await?;
        assert_eq!((direct.0, direct.1, direct.2), (1, 1, 1));
        assert_eq!(credit_run(&pool, direct_run).await?, 0);

        // The sweep credits the other singleton and the item once each, and the already
        // credited singleton never a second time.
        assert_eq!(sweep(&pool).await?, 2);
        let swept = counters(&pool, swept_knowledge).await?;
        assert_eq!((swept.0, swept.1, swept.2), (1, 1, 0));
        let item = counters(&pool, item_knowledge).await?;
        assert_eq!((item.0, item.1, item.2), (1, 1, 1));
        let direct = counters(&pool, direct_knowledge).await?;
        assert_eq!((direct.0, direct.1, direct.2), (1, 1, 1));

        // Nothing is left for either path.
        assert_eq!(sweep(&pool).await?, 0);
        assert_eq!(credit_run(&pool, swept_run).await?, 0);
        assert_eq!(credit_item(&pool, job_id, 0).await?, 0);
        let swept = counters(&pool, swept_knowledge).await?;
        assert_eq!((swept.0, swept.1, swept.2), (1, 1, 0));
        let item = counters(&pool, item_knowledge).await?;
        assert_eq!((item.0, item.1, item.2), (1, 1, 1));
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_run_leaves_the_rows_it_showed_not_measured_rather_than_failed()
    -> sqlx::Result<()> {
        let pool = test_pool().await;
        let knowledge_id = seed(&pool, "machine", None, "cancelled").await?;
        let run_id = seed_run(&pool, "cancelled", None, None, None).await?;
        record(&pool, run_id, None, &[scored(knowledge_id, true)]).await?;

        assert_eq!(credit_run(&pool, run_id).await?, 1);
        let credited = counters(&pool, knowledge_id).await?;
        assert_eq!((credited.0, credited.1, credited.2), (1, 0, 0));
        let stamp: Option<String> = sqlx::query_scalar(
            "SELECT credited_at FROM run_knowledge WHERE run_id = ? AND knowledge_id = ?",
        )
        .bind(run_id)
        .bind(knowledge_id)
        .fetch_one(&pool)
        .await?;
        assert!(stamp.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn a_second_credit_pass_over_the_same_run_changes_nothing() -> sqlx::Result<()> {
        let pool = test_pool().await;
        let knowledge_id = seed(&pool, "machine", None, "once").await?;
        let run_id = seed_run(&pool, "completed", Some(0), Some("passed"), None).await?;
        record(&pool, run_id, None, &[scored(knowledge_id, true)]).await?;

        assert_eq!(credit_run(&pool, run_id).await?, 1);
        let before: (String, String) = sqlx::query_as(
            "SELECT credited_at, last_shown_at
               FROM run_knowledge JOIN knowledge ON knowledge.id = knowledge_id
              WHERE run_id = ? AND knowledge_id = ?",
        )
        .bind(run_id)
        .bind(knowledge_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(credit_run(&pool, run_id).await?, 0);
        assert_eq!(sweep(&pool).await?, 0);
        let credited = counters(&pool, knowledge_id).await?;
        assert_eq!((credited.0, credited.1, credited.2), (1, 1, 1));
        let after: (String, String) = sqlx::query_as(
            "SELECT credited_at, last_shown_at
               FROM run_knowledge JOIN knowledge ON knowledge.id = knowledge_id
              WHERE run_id = ? AND knowledge_id = ?",
        )
        .bind(run_id)
        .bind(knowledge_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(before, after);
        Ok(())
    }

    #[tokio::test]
    async fn a_sweep_pass_credits_at_most_its_batch_and_the_next_finishes_the_rest()
    -> sqlx::Result<()> {
        let pool = test_pool().await;

        let dead_knowledge = seed(&pool, "machine", None, "dead job node").await?;
        let dead_job = seed_job(&pool, "running", 0).await?;
        let dead_run = seed_run(&pool, "running", None, None, Some(dead_job)).await?;
        record(&pool, dead_run, None, &[scored(dead_knowledge, true)]).await?;

        let mut item_ids = Vec::new();
        for title in ["item one", "item two", "item three"] {
            let knowledge_id = seed(&pool, "machine", None, title).await?;
            let job_id = seed_job(&pool, "completed", 0).await?;
            let run_id =
                seed_run(&pool, "completed", Some(0), Some("passed"), Some(job_id)).await?;
            let item_id =
                seed_item(&pool, job_id, "passed", Some("passed"), 0, Some(run_id)).await?;
            record(&pool, run_id, Some(item_id), &[scored(knowledge_id, true)]).await?;
            item_ids.push(item_id);
        }

        let mut standalone_run_ids = Vec::new();
        for title in ["run one", "run two", "run three"] {
            let knowledge_id = seed(&pool, "machine", None, title).await?;
            let run_id = seed_run(&pool, "completed", Some(0), Some("passed"), None).await?;
            record(&pool, run_id, None, &[scored(knowledge_id, true)]).await?;
            standalone_run_ids.push(run_id);
        }

        assert_eq!(sweep_at_most(&pool, 2).await?, 4);
        for item_id in &item_ids[..2] {
            let stamp: Option<String> =
                sqlx::query_scalar("SELECT credited_at FROM run_knowledge WHERE item_id = ?")
                    .bind(item_id)
                    .fetch_one(&pool)
                    .await?;
            assert!(stamp.is_some());
        }
        for run_id in &standalone_run_ids[..2] {
            let stamp: Option<String> =
                sqlx::query_scalar("SELECT credited_at FROM run_knowledge WHERE run_id = ?")
                    .bind(run_id)
                    .fetch_one(&pool)
                    .await?;
            assert!(stamp.is_some());
        }
        let last_item_stamp: Option<String> =
            sqlx::query_scalar("SELECT credited_at FROM run_knowledge WHERE item_id = ?")
                .bind(item_ids[2])
                .fetch_one(&pool)
                .await?;
        assert!(last_item_stamp.is_none());
        let last_run_stamp: Option<String> =
            sqlx::query_scalar("SELECT credited_at FROM run_knowledge WHERE run_id = ?")
                .bind(standalone_run_ids[2])
                .fetch_one(&pool)
                .await?;
        assert!(last_run_stamp.is_none());
        let dead_stamp: Option<String> =
            sqlx::query_scalar("SELECT credited_at FROM run_knowledge WHERE run_id = ?")
                .bind(dead_run)
                .fetch_one(&pool)
                .await?;
        assert!(dead_stamp.is_none());

        assert_eq!(sweep_at_most(&pool, 2).await?, 2);
        assert_eq!(sweep_at_most(&pool, 2).await?, 0);
        assert_eq!(counters(&pool, dead_knowledge).await?, (0, 0, 0, None));
        Ok(())
    }

    #[tokio::test]
    async fn non_final_units_take_no_slot_in_a_sweep_pass() -> sqlx::Result<()> {
        let pool = test_pool().await;
        let stuck = seed(&pool, "machine", None, "stuck").await?;

        for _ in 0..(SWEEP_BATCH + 1) {
            let job_id = seed_job(&pool, "waiting", 1).await?;
            let run_id = seed_run(&pool, "completed", Some(0), None, Some(job_id)).await?;
            let item_id = seed_item(
                &pool,
                job_id,
                "gate_failed",
                Some("failed"),
                1,
                Some(run_id),
            )
            .await?;
            record(&pool, run_id, Some(item_id), &[scored(stuck, true)]).await?;
        }
        for _ in 0..(SWEEP_BATCH + 1) {
            let run_id = seed_run(&pool, "awaiting_approval", None, None, None).await?;
            record(&pool, run_id, None, &[scored(stuck, true)]).await?;
        }

        let final_item_knowledge = seed(&pool, "machine", None, "final item").await?;
        let final_job = seed_job(&pool, "completed", 1).await?;
        let final_item_run =
            seed_run(&pool, "completed", Some(0), Some("passed"), Some(final_job)).await?;
        let final_item = seed_item(
            &pool,
            final_job,
            "passed",
            Some("passed"),
            1,
            Some(final_item_run),
        )
        .await?;
        record(
            &pool,
            final_item_run,
            Some(final_item),
            &[scored(final_item_knowledge, true)],
        )
        .await?;

        let final_run_knowledge = seed(&pool, "machine", None, "final run").await?;
        let final_run = seed_run(&pool, "completed", Some(0), Some("passed"), None).await?;
        record(&pool, final_run, None, &[scored(final_run_knowledge, true)]).await?;

        assert_eq!(sweep(&pool).await?, 2);
        let final_item_counters = counters(&pool, final_item_knowledge).await?;
        assert_eq!(
            (
                final_item_counters.0,
                final_item_counters.1,
                final_item_counters.2
            ),
            (1, 1, 1)
        );
        assert!(final_item_counters.3.is_some());
        let final_run_counters = counters(&pool, final_run_knowledge).await?;
        assert_eq!(
            (
                final_run_counters.0,
                final_run_counters.1,
                final_run_counters.2
            ),
            (1, 1, 1)
        );
        assert!(final_run_counters.3.is_some());
        assert_eq!(counters(&pool, stuck).await?, (0, 0, 0, None));
        let uncredited: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM run_knowledge WHERE credited_at IS NULL")
                .fetch_one(&pool)
                .await?;
        assert_eq!(uncredited, 2 * (SWEEP_BATCH + 1));
        Ok(())
    }

    #[tokio::test]
    async fn the_sweep_selects_exactly_the_items_item_verdict_calls_final() -> sqlx::Result<()> {
        let pool = test_pool().await;
        let knowledge_id = seed(&pool, "machine", None, "agreement").await?;
        let statuses = [
            "pending",
            "running",
            "implemented",
            "merging",
            "conflicted",
            "reverted",
            "gate_failed",
            "revert_failed",
            "passed",
            "failed",
            "cancelled",
            "gate_errored",
            "skipped",
            "superseded",
            "orphaned",
            "bogus",
        ];
        let mut expected = BTreeSet::new();
        let mut all = BTreeSet::new();

        for status in statuses {
            for (gate_attempts, gate_retries) in [(1, 1), (2, 1)] {
                for job_status in ["running", "completed"] {
                    let job_id = seed_job(&pool, job_status, gate_retries).await?;
                    let item_id =
                        seed_item(&pool, job_id, status, None, gate_attempts, None).await?;
                    let run_id = seed_run(&pool, "completed", Some(0), None, Some(job_id)).await?;
                    record(&pool, run_id, Some(item_id), &[scored(knowledge_id, true)]).await?;
                    all.insert(item_id);

                    let state =
                        crate::execution::job::item_state_from(status, gate_attempts, gate_retries);
                    let job_ended = crate::execution::job::TERMINAL_STATUSES.contains(&job_status);
                    if item_verdict(state, None, job_ended, None).is_some() {
                        expected.insert(item_id);
                    }
                }
            }
        }

        sweep_at_most(&pool, 10_000).await?;
        let credited: BTreeSet<i64> = sqlx::query_scalar(
            "SELECT DISTINCT item_id
               FROM run_knowledge
              WHERE item_id IS NOT NULL AND credited_at IS NOT NULL",
        )
        .fetch_all(&pool)
        .await?
        .into_iter()
        .collect();

        assert_eq!(credited, expected);
        assert!(!expected.is_empty());
        assert_ne!(expected, all);
        Ok(())
    }

    #[tokio::test]
    async fn a_row_shown_in_two_attempts_of_one_item_is_credited_once() -> sqlx::Result<()> {
        let pool = test_pool().await;
        let knowledge_id = seed(&pool, "machine", None, "twice").await?;
        let job_id = seed_job(&pool, "completed", 0).await?;
        let first_run = seed_run(&pool, "failed", Some(1), None, Some(job_id)).await?;
        let second_run =
            seed_run(&pool, "completed", Some(0), Some("passed"), Some(job_id)).await?;
        let item_id =
            seed_item(&pool, job_id, "passed", Some("passed"), 1, Some(second_run)).await?;
        record(
            &pool,
            first_run,
            Some(item_id),
            &[scored(knowledge_id, true)],
        )
        .await?;
        record(
            &pool,
            second_run,
            Some(item_id),
            &[scored(knowledge_id, true)],
        )
        .await?;

        assert_eq!(credit_item(&pool, job_id, 0).await?, 1);
        let credited = counters(&pool, knowledge_id).await?;
        assert_eq!((credited.0, credited.1, credited.2), (1, 1, 1));
        let stamps: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM run_knowledge WHERE item_id = ? AND credited_at IS NOT NULL",
        )
        .bind(item_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(stamps, 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_retriable_item_is_not_credited_until_its_verdict_is_final() -> sqlx::Result<()> {
        let pool = test_pool().await;
        let knowledge_id = seed(&pool, "machine", None, "retry").await?;
        let job_id = seed_job(&pool, "running", 1).await?;
        let run_id = seed_run(&pool, "failed", Some(1), None, Some(job_id)).await?;
        let item_id = seed_item(
            &pool,
            job_id,
            "gate_failed",
            Some("failed"),
            1,
            Some(run_id),
        )
        .await?;
        record(&pool, run_id, Some(item_id), &[scored(knowledge_id, true)]).await?;

        assert_eq!(credit_item(&pool, job_id, 0).await?, 0);
        assert_eq!(counters(&pool, knowledge_id).await?, (0, 0, 0, None));
        let stamp: Option<String> =
            sqlx::query_scalar("SELECT credited_at FROM run_knowledge WHERE item_id = ?")
                .bind(item_id)
                .fetch_one(&pool)
                .await?;
        assert!(stamp.is_none());

        sqlx::query("UPDATE job_nodes SET gate_attempts = 2 WHERE id = ?")
            .bind(item_id)
            .execute(&pool)
            .await?;
        assert_eq!(credit_item(&pool, job_id, 0).await?, 1);
        let credited = counters(&pool, knowledge_id).await?;
        assert_eq!((credited.0, credited.1, credited.2), (1, 1, 0));
        Ok(())
    }

    #[tokio::test]
    async fn a_superseded_item_is_credited_as_its_stored_verdict_says_whichever_side_of_the_replan_it_is_swept()
    -> sqlx::Result<()> {
        for (item_status, gate_status, gate_attempts, (run_status, exit_code)) in [
            ("gate_failed", Some("failed"), 1, ("failed", Some(1))),
            ("failed", None, 0, ("failed", Some(1))),
        ] {
            for superseded_first in [false, true] {
                let pool = test_pool().await;
                let job_id = seed_job(&pool, "running", 0).await?;
                let run_id = seed_run(&pool, run_status, exit_code, None, Some(job_id)).await?;
                let item_id = seed_item(
                    &pool,
                    job_id,
                    item_status,
                    gate_status,
                    gate_attempts,
                    Some(run_id),
                )
                .await?;
                let knowledge_id = seed(&pool, "machine", None, item_status).await?;
                record(&pool, run_id, Some(item_id), &[scored(knowledge_id, true)]).await?;

                if superseded_first {
                    sqlx::query("UPDATE job_nodes SET status = 'superseded' WHERE id = ?")
                        .bind(item_id)
                        .execute(&pool)
                        .await?;
                }

                sweep(&pool).await?;
                let credited = counters(&pool, knowledge_id).await?;
                assert_eq!((credited.0, credited.1, credited.2), (1, 1, 0));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_standalone_run_is_credited_by_the_end_of_its_chain() -> sqlx::Result<()> {
        let pool = test_pool().await;
        let handoff_knowledge = seed(&pool, "machine", None, "handoff").await?;
        let predecessor = seed_run(&pool, "completed", Some(0), None, None).await?;
        let successor = seed_run(&pool, "running", None, None, None).await?;
        sqlx::query("UPDATE runs SET successor_run_id = ? WHERE id = ?")
            .bind(successor)
            .bind(predecessor)
            .execute(&pool)
            .await?;
        record(&pool, predecessor, None, &[scored(handoff_knowledge, true)]).await?;
        assert_eq!(credit_run(&pool, predecessor).await?, 0);
        sqlx::query("UPDATE runs SET status = 'completed', exit_code = 0, gate_status = 'passed' WHERE id = ?")
            .bind(successor)
            .execute(&pool)
            .await?;
        assert_eq!(credit_run(&pool, predecessor).await?, 1);
        let handoff = counters(&pool, handoff_knowledge).await?;
        assert_eq!((handoff.0, handoff.1, handoff.2), (1, 1, 1));

        let resume_knowledge = seed(&pool, "machine", None, "resume").await?;
        let superseded = seed_run(&pool, "superseded", None, None, None).await?;
        let resume = seed_run(&pool, "completed", Some(1), Some("failed"), None).await?;
        record(&pool, superseded, None, &[scored(resume_knowledge, true)]).await?;
        let proposal = sqlx::query(
            "INSERT INTO proposals (kind, status, run_id, reasoning, created_at)
             VALUES ('action-approval', 'approved', ?, 'r', ?)",
        )
        .bind(superseded)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&pool)
        .await?
        .last_insert_rowid();
        sqlx::query(
            "INSERT INTO action_grants (run_id, tool_name, proposal_id, created_at)
             VALUES (?, 'Bash', ?, ?)",
        )
        .bind(resume)
        .bind(proposal)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&pool)
        .await?;
        assert_eq!(credit_run(&pool, superseded).await?, 1);
        let resumed = counters(&pool, resume_knowledge).await?;
        assert_eq!((resumed.0, resumed.1, resumed.2), (1, 1, 0));
        Ok(())
    }

    /// Two units in one approval-resume chain share a tail but are different units: the sweep
    /// credits each of them exactly once, and a second pass credits nothing. Pins that the
    /// recursive tail pick in `sweep_at_most` yields one row per unit however long the chain.
    #[tokio::test]
    async fn units_sharing_a_chain_tail_are_each_credited_once_by_the_sweep() -> sqlx::Result<()> {
        let pool = test_pool().await;
        let first = seed_run(&pool, "superseded", None, None, None).await?;
        let second = seed_run(&pool, "superseded", None, None, None).await?;
        let tail = seed_run(&pool, "completed", Some(0), Some("passed"), None).await?;
        for (origin, resume) in [(first, second), (second, tail)] {
            let proposal = sqlx::query(
                "INSERT INTO proposals (kind, status, run_id, reasoning, created_at)
                 VALUES ('action-approval', 'approved', ?, 'r', ?)",
            )
            .bind(origin)
            .bind(chrono::Utc::now().to_rfc3339())
            .execute(&pool)
            .await?
            .last_insert_rowid();
            sqlx::query(
                "INSERT INTO action_grants (run_id, tool_name, proposal_id, created_at)
                 VALUES (?, 'Bash', ?, ?)",
            )
            .bind(resume)
            .bind(proposal)
            .bind(chrono::Utc::now().to_rfc3339())
            .execute(&pool)
            .await?;
        }
        let knowledge = seed(&pool, "machine", None, "shared").await?;
        record(&pool, first, None, &[scored(knowledge, true)]).await?;
        record(&pool, second, None, &[scored(knowledge, true)]).await?;

        assert_eq!(sweep(&pool).await?, 2, "one credit per unit, not per hop");
        assert_eq!(
            sweep(&pool).await?,
            0,
            "a credited unit is never credited again"
        );
        let counts = counters(&pool, knowledge).await?;
        assert_eq!((counts.0, counts.1), (2, 2));
        Ok(())
    }

    /// `credit_run` follows a handoff or an approval resume to the run that owns the verdict and
    /// credits nothing while that run is live. A unit it cannot yet credit is never stamped, so
    /// one that took a slot would take it again on every pass until its chain ended.
    #[tokio::test]
    async fn a_terminal_run_whose_chain_tail_is_live_takes_no_slot_in_a_sweep_pass()
    -> sqlx::Result<()> {
        let pool = test_pool().await;
        let stuck = seed(&pool, "machine", None, "stuck").await?;

        // A handoff predecessor that ended `completed`, its successor still running.
        let predecessor = seed_run(&pool, "completed", Some(0), None, None).await?;
        let successor = seed_run(&pool, "running", None, None, None).await?;
        sqlx::query("UPDATE runs SET successor_run_id = ? WHERE id = ?")
            .bind(successor)
            .bind(predecessor)
            .execute(&pool)
            .await?;
        record(&pool, predecessor, None, &[scored(stuck, true)]).await?;

        // An approval turn left `superseded`, the run resumed on its grant still going.
        let superseded = seed_run(&pool, "superseded", None, None, None).await?;
        let resume = seed_run(&pool, "running", None, None, None).await?;
        let proposal = sqlx::query(
            "INSERT INTO proposals (kind, status, run_id, reasoning, created_at)
             VALUES ('action-approval', 'approved', ?, 'r', ?)",
        )
        .bind(superseded)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&pool)
        .await?
        .last_insert_rowid();
        sqlx::query(
            "INSERT INTO action_grants (run_id, tool_name, proposal_id, created_at)
             VALUES (?, 'Bash', ?, ?)",
        )
        .bind(resume)
        .bind(proposal)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&pool)
        .await?;
        record(&pool, superseded, None, &[scored(stuck, true)]).await?;

        // Both are older than the final run, so a batch of one reaches it only if they hold no slot.
        let final_knowledge = seed(&pool, "machine", None, "final").await?;
        let final_run = seed_run(&pool, "completed", Some(0), Some("passed"), None).await?;
        record(&pool, final_run, None, &[scored(final_knowledge, true)]).await?;

        assert_eq!(sweep_at_most(&pool, 1).await?, 1);
        let credited = counters(&pool, final_knowledge).await?;
        assert_eq!((credited.0, credited.1, credited.2), (1, 1, 1));

        // The moment a tail ends, its unit is final and the next pass credits it.
        sqlx::query(
            "UPDATE runs SET status = 'completed', exit_code = 0, gate_status = 'passed' WHERE id = ?",
        )
        .bind(successor)
        .execute(&pool)
        .await?;
        assert_eq!(sweep_at_most(&pool, 1).await?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_run_the_clock_or_a_failed_launch_ended_is_not_measured() -> sqlx::Result<()> {
        let pool = test_pool().await;
        for (title, status, exit_code, expected) in [
            ("clock", "timed_out", None, (1, 0, 0)),
            ("launch", "failed", None, (1, 0, 0)),
            ("progress", "timed_out", Some(124), (1, 1, 0)),
        ] {
            let knowledge_id = seed(&pool, "machine", None, title).await?;
            let run_id = seed_run(&pool, status, exit_code, None, None).await?;
            record(&pool, run_id, None, &[scored(knowledge_id, true)]).await?;
            assert_eq!(credit_run(&pool, run_id).await?, 1);
            let actual = counters(&pool, knowledge_id).await?;
            assert_eq!((actual.0, actual.1, actual.2), expected);
        }
        Ok(())
    }

    #[test]
    fn the_verdict_of_a_run_follows_the_owners_map() {
        for (status, exit_code, gate_status, expected) in [
            ("completed", Some(0), Some("passed"), Some(Verdict::Green)),
            (
                "completed",
                Some(0),
                Some("failed"),
                Some(Verdict::NotGreen),
            ),
            (
                "completed",
                Some(0),
                Some("errored"),
                Some(Verdict::NoOutcome),
            ),
            ("completed", Some(0), None, Some(Verdict::Green)),
            ("failed", Some(1), None, Some(Verdict::NotGreen)),
            ("timed_out", Some(124), None, Some(Verdict::NotGreen)),
            ("failed", None, None, Some(Verdict::NoOutcome)),
            ("timed_out", None, None, Some(Verdict::NoOutcome)),
            ("cancelled", None, None, Some(Verdict::NoOutcome)),
            ("interrupted", None, None, Some(Verdict::NoOutcome)),
            ("superseded", None, None, Some(Verdict::NoOutcome)),
            ("running", None, None, None),
            ("awaiting_approval", None, Some("passed"), None),
        ] {
            assert_eq!(run_verdict(status, exit_code, gate_status), expected);
        }
    }

    #[test]
    fn the_verdict_of_an_item_is_final_only_when_its_state_is() {
        assert_eq!(
            item_verdict(ItemState::GateRetriable, None, false, None),
            None
        );
        assert_eq!(
            item_verdict(ItemState::GateRetriable, None, true, None),
            Some(Verdict::NoOutcome)
        );
        assert_eq!(
            item_verdict(ItemState::Passed, Some("passed"), false, None),
            Some(Verdict::Green)
        );
        assert_eq!(
            item_verdict(ItemState::Passed, None, false, Some(("completed", Some(0)))),
            Some(Verdict::Green)
        );
        assert_eq!(
            item_verdict(ItemState::GateFailed, Some("failed"), false, None),
            Some(Verdict::NotGreen)
        );
        assert_eq!(
            item_verdict(ItemState::Superseded, Some("passed"), false, None),
            Some(Verdict::Green)
        );
        assert_eq!(
            item_verdict(ItemState::Superseded, Some("failed"), false, None),
            Some(Verdict::NotGreen)
        );
        assert_eq!(
            item_verdict(ItemState::Superseded, Some("errored"), false, None),
            Some(Verdict::NoOutcome)
        );
        assert_eq!(
            item_verdict(
                ItemState::Superseded,
                None,
                false,
                Some(("failed", Some(1)))
            ),
            Some(Verdict::NotGreen)
        );
        for state in [
            ItemState::GateErrored,
            ItemState::Skipped,
            ItemState::Superseded,
            ItemState::Orphaned,
            ItemState::Cancelled,
        ] {
            assert_eq!(
                item_verdict(state, None, false, None),
                Some(Verdict::NoOutcome)
            );
        }
        assert_eq!(item_verdict(ItemState::Conflicted, None, false, None), None);
    }

    /// A branch that could not be put back after a red gate is a gate that failed: it is
    /// credited NotGreen, the same as `gate_failed`.
    #[test]
    fn a_revert_failed_item_is_credited_not_green() {
        assert_eq!(
            item_verdict(ItemState::RevertFailed, Some("failed"), false, None),
            Some(Verdict::NotGreen)
        );
    }

    /// `BRIEFED_CONTEXTS` is a constant: this test fails the day a new context appears outside
    /// it. It is a list rather than discovery because the limits below make discovery incomplete.
    ///
    /// Launches do have a marker, `crate::execution::runner::RunRequest {`, so this scan can find them. The
    /// append channel has no marker at all because it is ordinary `String` concatenation. The
    /// house gives that channel a marker by making `brief` the only module that produces the block:
    /// only `brief.rs` calls `knowledge::select`, and only `knowledge.rs` writes `PREAMBLE`. Without
    /// that decision this test is blind in exactly the direction from which `spawn_node` came.
    ///
    /// Its limits are deliberate and named. (a) Its granularity is the file, so a second launcher
    /// inside an already listed file is invisible. That is true today of `council::run_local_seat`,
    /// team's `local_agent::run_turn` branch, and `assistant::spawn_local_turn`: they
    /// build prompts and are deliberately not briefed. (b) It reads only `core/src/*.rs`, not
    /// subdirectories or other crates such as `shell/src-tauri` and `sidecars/`. (c) A launcher that
    /// does not spell `crate::execution::runner::RunRequest {` (for example, imported `RunRequest {` or a
    /// builder) is invisible. (d) `map/seam.rs` is the nearest relative and a warning, not a
    /// precedent: it enforces the inverse direction. It derives `Seam::uncalled` on every read but
    /// never asserts it, because "Served routes no call here reaches -- and no screen is not
    /// nothing." A static scan does not see who calls over HTTP.
    #[test]
    fn no_context_builds_a_prompt_for_an_agent_without_going_through_the_one_producer() {
        let built_in = Path::new(env!("CARGO_MANIFEST_DIR"));
        let running_in = std::env::current_dir().expect("the working directory must be readable");
        assert_eq!(
            built_in,
            running_in.as_path(),
            "this test binary was compiled in {} and is running in {} -- a shared target directory \
             handed this checkout a binary built somewhere else, so this scan would read the other \
             checkout's sources. Touch this file to force a rebuild.",
            built_in.display(),
            running_in.display(),
        );

        // Every file at any depth, named by its path from its root (`runs.rs`, `council/store.rs`):
        // a context built inside a module folder is as much a context as one at the top.
        let mut sources = crate::source_scan::rust_files()
            .into_iter()
            .map(|path| {
                let name = crate::source_scan::module_path(&path);
                let source = fs::read_to_string(&path).expect("core source file must be readable");
                let source = source.replace("\r\n", "\n");
                let production = source
                    .split_once("\n#[cfg(test)]\nmod ")
                    .map_or(source.as_str(), |(production, _)| production)
                    .to_owned();
                (name, production)
            })
            .collect::<Vec<_>>();
        sources.sort_by(|left, right| left.0.cmp(&right.0));

        let expected = BRIEFED_CONTEXTS
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<BTreeSet<_>>();
        let callers = sources
            .iter()
            .filter(|(name, source)| {
                name != "brief.rs"
                    && (source.contains("brief::of(")
                        || source.contains("brief::for_prompt(")
                        || source.contains("loadout::resolve("))
            })
            .map(|(name, _)| name.clone())
            .collect::<BTreeSet<_>>();
        if let Some(file) = callers.difference(&expected).next() {
            panic!(
                "{file} calls brief::of/brief::for_prompt/loadout::resolve but is absent from BRIEFED_CONTEXTS; add the context to the constant"
            );
        }
        if let Some(file) = expected.difference(&callers).next() {
            panic!(
                "{file} is in BRIEFED_CONTEXTS but no longer calls brief::of/brief::for_prompt/loadout::resolve; remove the stale entry or restore briefing"
            );
        }

        let launchers = sources
            .iter()
            .filter(|(_, source)| source.contains("crate::execution::runner::RunRequest {"))
            .map(|(name, _)| name.clone())
            .collect::<BTreeSet<_>>();
        let unbriefed = UNBRIEFED_LAUNCHERS
            .iter()
            .map(|(name, _)| (*name).to_owned())
            .collect::<BTreeSet<_>>();
        for file in &launchers {
            if !expected.contains(file) && !unbriefed.contains(file) {
                panic!(
                    "{file} builds a RunRequest and is in neither BRIEFED_CONTEXTS nor UNBRIEFED_LAUNCHERS: brief it through brief::for_prompt or loadout::resolve, or list it as unbriefed with the reason"
                );
            }
        }
        for (file, reason) in UNBRIEFED_LAUNCHERS {
            assert!(
                launchers.contains(*file),
                "{file} is stale in UNBRIEFED_LAUNCHERS ({reason}); remove it or restore the RunRequest launcher"
            );
        }

        for (file, source) in &sources {
            if file != "brief.rs"
                && (source.contains("knowledge::select(") || source.contains("knowledge::render("))
            {
                panic!(
                    "{file} produces a knowledge block outside brief.rs; route it through brief::of, brief::for_prompt or loadout::resolve"
                );
            }
            if file != "knowledge.rs" && source.contains("Earlier work left the notes below") {
                panic!(
                    "{file} writes the knowledge preamble outside knowledge.rs; keep PREAMBLE's only definition in knowledge.rs"
                );
            }
        }
    }
}
