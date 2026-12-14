//! The mechanical filter a candidate area principle passes before the judge sees it: length,
//! generality, actionability, tombstones, duplicates and contradictions. No agent runs here.

use std::sync::OnceLock;

use chrono::Utc;
use regex::Regex;
use sqlx::SqlitePool;

use super::{AREA_PRINCIPLE_CHARS, dedup_threshold};
use crate::embed::{self, Embedder, Thresholds};
use crate::knowledge::{Scope, title_fingerprint};

#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Admit,
    Reject(RejectReason),
}

#[derive(Debug, Clone, PartialEq)]
pub enum RejectReason {
    NotActionable,
    NotGeneral,
    Duplicate(i64),
    Contradiction(i64),
    TooLong,
    JudgeRejected(String),
    Tombstoned(i64),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub title: String,
    pub body: String,
    pub source_cite: Option<String>,
}

/// Words that mark a sentence as an instruction.
const DIRECTIVES: &[&str] = &[
    "use", "avoid", "never", "always", "prefer", "check", "run", "write", "add", "keep", "name",
    "return", "validate", "reject", "assert", "test", "fail", "log", "limit", "split", "ensure",
    "make", "pin", "cite", "verify", "must", "should", "do", "don't", "stop", "start", "treat",
    "state", "document", "separate", "isolate", "mock", "inject", "handle", "report", "record",
    "compare", "read", "prove", "show", "set", "put", "wrap", "cap", "bound", "fix", "review",
];

/// Phrases that say nothing a reader could act on.
const BANAL: &[&str] = &[
    "clean code",
    "best practice",
    "high quality",
    "be careful",
    "write good",
];

/// Fewer words than this cannot hold a concrete instruction.
const MIN_WORDS: usize = 8;
/// A banal phrase is forgiven in a text with at least this many words.
const BANAL_FORGIVEN_WORDS: usize = 14;

pub async fn precheck(pool: &SqlitePool, area: &str, c: &Candidate) -> sqlx::Result<Verdict> {
    let embedder = embed::installed();
    precheck_with(pool, embedder.as_deref(), area, c).await
}

/// `precheck` with the embedder supplied. Decision order, first hit wins: `TooLong`, `NotGeneral`,
/// `NotActionable`, `Tombstoned`, `Duplicate`, `Contradiction`. Without an embedder only the
/// fingerprint halves run.
pub async fn precheck_with(
    pool: &SqlitePool,
    embedder: Option<&dyn Embedder>,
    area: &str,
    c: &Candidate,
) -> sqlx::Result<Verdict> {
    if c.body.chars().count() > AREA_PRINCIPLE_CHARS {
        return Ok(Verdict::Reject(RejectReason::TooLong));
    }
    let text = format!("{} {}", c.title, c.body);
    let names = project_names(pool).await?;
    if looks_project_specific(&text, &names) {
        return Ok(Verdict::Reject(RejectReason::NotGeneral));
    }
    if not_actionable(&text) {
        return Ok(Verdict::Reject(RejectReason::NotActionable));
    }
    let scope = Scope::Area(area.to_owned());
    if let Some(id) = crate::distill::tombstoned_in_scope_with(
        pool,
        &scope,
        &c.title,
        &c.body,
        embedder,
        Utc::now(),
    )
    .await?
    {
        return Ok(Verdict::Reject(RejectReason::Tombstoned(id)));
    }
    if let Some(fingerprint) = title_fingerprint(&c.title) {
        let same: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM knowledge
              WHERE scope_kind = 'area' AND scope_id = ? AND status = 'active' AND fingerprint = ?
              ORDER BY id LIMIT 1",
        )
        .bind(area)
        .bind(&fingerprint)
        .fetch_optional(pool)
        .await?;
        if let Some(id) = same {
            return Ok(Verdict::Reject(RejectReason::Duplicate(id)));
        }
    }
    let Some(embedder) = embedder else {
        return Ok(Verdict::Admit);
    };
    let Ok(vector) = embedder.embed(&embed::text_of(&c.title, &c.body)).await else {
        return Ok(Verdict::Admit);
    };
    let model = embedder.model();
    let mut conn = pool.acquire().await?;
    let Some((id, similarity)) = embed::nearest_in_scope(
        &mut conn,
        "area",
        Some(area),
        &["active"],
        model,
        &vector,
        &[],
    )
    .await?
    else {
        return Ok(Verdict::Admit);
    };
    if similarity >= dedup_threshold(model) {
        return Ok(Verdict::Reject(RejectReason::Duplicate(id)));
    }
    if similarity >= Thresholds::for_model(model).sim_near {
        let existing: Option<(String, String)> =
            sqlx::query_as("SELECT title, body FROM knowledge WHERE id = ?")
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?;
        if let Some((title, body)) = existing
            && is_negative(&format!("{title} {body}")) != is_negative(&text)
        {
            return Ok(Verdict::Reject(RejectReason::Contradiction(id)));
        }
    }
    Ok(Verdict::Admit)
}

/// Ids and names of the projects the daemon knows (there is no `projects` table: they come from
/// `autopilot_state`), lowercased, names under three characters dropped.
pub(crate) async fn project_names(pool: &SqlitePool) -> sqlx::Result<Vec<String>> {
    let rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT project_id, project_root FROM autopilot_state")
            .fetch_all(pool)
            .await?;
    let mut names: Vec<String> = Vec::new();
    for raw in rows
        .into_iter()
        .flat_map(|(id, root)| [Some(id), root])
        .flatten()
    {
        let raw = raw.trim().to_lowercase();
        let last = raw
            .trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default()
            .to_owned();
        for name in [raw, last] {
            if name.chars().count() >= 3 && !names.contains(&name) {
                names.push(name);
            }
        }
    }
    Ok(names)
}

fn shape_regexes() -> &'static [Regex] {
    static SHAPES: OnceLock<Vec<Regex>> = OnceLock::new();
    SHAPES.get_or_init(|| {
        [
            // A drive path.
            r"[A-Za-z]:\\",
            // A directory path with at least two separators.
            r"(?:^|\s)/?[\w.-]+/[\w.-]+/",
            // A source file name.
            r"\b[\w-]+\.(?:rs|ts|tsx|go|py|md|toml|json|yaml|sql)\b",
            // An issue or PR number.
            r"#\d{2,}",
            // A UUID.
            r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b",
            // A version.
            r"\bv?\d+\.\d+(?:\.\d+)?\b",
        ]
        .into_iter()
        .map(|pattern| Regex::new(pattern).expect("a fixed pattern"))
        .collect()
    })
}

/// A commit hash: 7-40 hex characters with at least one digit (a plain word such as "defaced"
/// is not one).
fn has_hash(text: &str) -> bool {
    static HASH: OnceLock<Regex> = OnceLock::new();
    HASH.get_or_init(|| Regex::new(r"\b[0-9a-f]{7,40}\b").expect("a fixed pattern"))
        .find_iter(text)
        .any(|m| m.as_str().chars().any(|c| c.is_ascii_digit()))
}

/// Whether `lowered` holds `name` as a whole word (a neighbour that is a letter, digit, `-` or
/// `_` makes it part of a longer word).
fn has_name(lowered: &str, name: &str) -> bool {
    let joins = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
    lowered.match_indices(name).any(|(start, found)| {
        let before = lowered[..start].chars().next_back();
        let after = lowered[start + found.len()..].chars().next();
        !before.is_some_and(joins) && !after.is_some_and(joins)
    })
}

/// The NotGeneral heuristic: a path, an id, a version or the name of a project. Public because the
/// team cause reuses it to route project facts to project memory. `project_names` are matched
/// case-insensitively as whole words.
pub fn looks_project_specific(text: &str, project_names: &[String]) -> bool {
    if shape_regexes().iter().any(|re| re.is_match(text)) || has_hash(text) {
        return true;
    }
    let lowered = text.to_lowercase();
    project_names
        .iter()
        .map(|name| name.trim().to_lowercase())
        .any(|name| name.chars().count() >= 3 && has_name(&lowered, &name))
}

/// Lowercased word tokens; an apostrophe stays inside a word ("don't").
fn tokens(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace('\u{2019}', "'")
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

fn not_actionable(text: &str) -> bool {
    let words = text.split_whitespace().count();
    if words < MIN_WORDS {
        return true;
    }
    let lowered = text.to_lowercase();
    if words < BANAL_FORGIVEN_WORDS && BANAL.iter().any(|phrase| lowered.contains(phrase)) {
        return true;
    }
    !tokens(text)
        .iter()
        .any(|word| DIRECTIVES.contains(&word.as_str()))
}

/// Whether the text forbids rather than urges: never, avoid, don't, do not, must not, forbid.
fn is_negative(text: &str) -> bool {
    let lowered = text.to_lowercase().replace('\u{2019}', "'");
    ["do not", "must not"]
        .iter()
        .any(|phrase| lowered.contains(phrase))
        || tokens(text)
            .iter()
            .any(|word| matches!(word.as_str(), "never" | "avoid" | "don't" | "forbid"))
}

/// The reason of a verdict that is an outage, not a judgement: the caller must not log it as a
/// rejection (a `rejected` row is a permanent tombstone) so the item can be judged again later.
pub const JUDGE_UNAVAILABLE: &str = "judge unavailable";

/// Prefix of the reason for an item the judge's reply skipped.
const JUDGE_OMITTED: &str = "judge omitted item";

/// Whether a rejection is an outage or an omission rather than a judgment: it must not be logged
/// (a `rejected` row is a permanent tombstone), so the item can be judged again later.
pub fn is_retryable(why: &RejectReason) -> bool {
    matches!(why, RejectReason::JudgeRejected(r)
        if r == JUDGE_UNAVAILABLE || r.starts_with(JUDGE_OMITTED))
}

/// The package the judge runs as. Never the researcher: the author is not consulted.
const JUDGE_PACKAGE: &str = "reviewer";

pub const JUDGE_CONTRACT: &str = "End your reply with exactly ONE fenced block of this shape, \
and nothing after it:\n\
```json\n\
{\"verdicts\":[{\"i\":0,\"accept\":true,\"reason\":\"one short sentence\"}]}\n\
```\n\
`i` is the 0-based number of the candidate in the list; give one verdict per candidate; \
`accept` is true or false.";

/// The task for the judge: the criteria and the numbered candidates.
pub fn judge_task(area: &str, batch: &[Candidate]) -> String {
    let mut task = format!(
        "You are the independent judge of candidate principles for the `{area}` area. The author \
         of the candidates is not consulted and you must not assume good faith. Accept a candidate \
         only if ALL hold: it is actionable and checkable (a reader can tell whether a piece of \
         work follows it); it is general (true across projects of this area, not tied to one \
         project, file or incident); it does not duplicate or contradict a principle the area \
         already holds; and its source, when cited, is plausible. Reject anything vague, \
         unverifiable or merely decorative, with a short reason.\n\nCandidates:\n"
    );
    for (i, c) in batch.iter().enumerate() {
        task.push_str(&format!("\n{i}. Title: {}\n   Body: {}\n", c.title, c.body));
        match c.source_cite.as_deref() {
            Some(cite) if !cite.trim().is_empty() => {
                task.push_str(&format!("   Source: {cite}\n"));
            }
            _ => task.push_str("   Source: (none cited)\n"),
        }
    }
    task
}

fn unavailable(n: usize) -> Vec<Verdict> {
    (0..n)
        .map(|_| Verdict::Reject(RejectReason::JudgeRejected(JUDGE_UNAVAILABLE.to_owned())))
        .collect()
}

/// The JSON object of a reply: the LAST fenced json block, else (only when the reply has no
/// "```json" fence at all) the first `{` to the last `}`.
fn verdict_object(reply: &str) -> Option<serde_json::Value> {
    let fenced = reply.rfind("```json").and_then(|at| {
        let rest = &reply[at + "```json".len()..];
        let end = rest.find("```")?;
        Some(rest[..end].trim().to_owned())
    });
    // The span fallback is for a reply with no fence at all: an invalid or unterminated last fence
    // fails closed rather than falling back to a contract example quoted inline.
    let spanned = if reply.contains("```json") {
        None
    } else {
        reply
            .find('{')
            .zip(reply.rfind('}'))
            .filter(|(a, b)| a < b)
            .map(|(a, b)| reply[a..=b].to_owned())
    };
    [fenced, spanned]
        .into_iter()
        .flatten()
        .filter_map(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .find(|value| value.get("verdicts").is_some_and(|v| v.is_array()))
}

/// Reads the judge's reply into one verdict per candidate. Pure and fail closed: an unparseable
/// reply rejects every item as unavailable; a missing, malformed or out-of-range verdict rejects
/// only its own item.
pub fn parse_verdicts(reply: &str, n: usize) -> Vec<Verdict> {
    let Some(object) = verdict_object(reply) else {
        return unavailable(n);
    };
    let mut slots: Vec<Option<Verdict>> = vec![None; n];
    for entry in object["verdicts"].as_array().into_iter().flatten() {
        let Some(i) = entry.get("i").and_then(|v| v.as_u64()) else {
            continue;
        };
        let Some(accept) = entry.get("accept").and_then(|v| v.as_bool()) else {
            continue;
        };
        let Some(slot) = usize::try_from(i).ok().and_then(|i| slots.get_mut(i)) else {
            continue;
        };
        if slot.is_some() {
            continue;
        }
        *slot = Some(if accept {
            Verdict::Admit
        } else {
            let reason = entry
                .get("reason")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .unwrap_or("judge rejected");
            Verdict::Reject(RejectReason::JudgeRejected(reason.to_owned()))
        });
    }
    slots
        .into_iter()
        .enumerate()
        .map(|(i, slot)| {
            slot.unwrap_or_else(|| {
                Verdict::Reject(RejectReason::JudgeRejected(format!("{JUDGE_OMITTED} {i}")))
            })
        })
        .collect()
}

/// One independent `reviewer` run judges the whole batch. Fails closed: any driver error or an
/// unparseable reply leaves every item `JudgeRejected(JUDGE_UNAVAILABLE)`, which callers must not
/// log as a rejection. An empty batch runs nothing.
pub async fn admit_batch_with(
    driver: &dyn super::agent_run::AgentText,
    area: &str,
    batch: Vec<Candidate>,
) -> Vec<Verdict> {
    if batch.is_empty() {
        return vec![];
    }
    let task = judge_task(area, &batch);
    match driver.run(JUDGE_PACKAGE, &task, JUDGE_CONTRACT).await {
        Ok(reply) => parse_verdicts(&reply, batch.len()),
        Err(error) => {
            tracing::warn!(
                ?error,
                "the area judge run failed; treating it as an outage"
            );
            unavailable(batch.len())
        }
    }
}

pub async fn admit_batch(
    state: &crate::state::AppState,
    area: &str,
    batch: Vec<Candidate>,
) -> sqlx::Result<Vec<Verdict>> {
    let driver = super::agent_run::RunsAgentText::new(state.clone());
    Ok(admit_batch_with(&driver, area, batch).await)
}

/// A short human text for a reason, used in the rejection's event note.
fn reason_text(why: &RejectReason) -> String {
    match why {
        RejectReason::NotActionable => "not actionable".to_owned(),
        RejectReason::NotGeneral => "not general".to_owned(),
        RejectReason::Duplicate(id) => format!("duplicate of #{id}"),
        RejectReason::Contradiction(id) => format!("contradicts #{id}"),
        RejectReason::TooLong => "too long".to_owned(),
        RejectReason::JudgeRejected(why) => format!("judge: {why}"),
        RejectReason::Tombstoned(id) => format!("tombstoned by #{id}"),
    }
}

/// Records a rejected candidate: a `rejected` row that doubles as a tombstone, so a re-proposal of
/// the same text is `Tombstoned`, and a `knowledge_events` row saying why. A retryable reason (an
/// outage or an omitted item, see `is_retryable`) writes nothing.
pub async fn log_rejection(
    pool: &SqlitePool,
    area: &str,
    c: &Candidate,
    why: &RejectReason,
) -> sqlx::Result<()> {
    log_rejection_signed(pool, area, c, why, None).await
}

/// [`log_rejection`] that also records `gate_signature` on the rejected row (the same transaction),
/// so a caller that dedups by a signature (the team loop's `team:<fp>`) sees the rejection and does
/// not generalise and judge the same repeat again.
pub async fn log_rejection_signed(
    pool: &SqlitePool,
    area: &str,
    c: &Candidate,
    why: &RejectReason,
    gate_signature: Option<&str>,
) -> sqlx::Result<()> {
    if is_retryable(why) {
        return Ok(());
    }
    insert_rejected(
        pool,
        area,
        &c.title,
        &c.body,
        title_fingerprint(&c.title),
        gate_signature,
        &format!("admission: {}", reason_text(why)),
    )
    .await
}

/// Logs a candidate refused for duplicating another one of its own batch that was admitted as
/// `kept_id`. Only an event on the kept row: a `rejected` row would tombstone the kept principle's
/// own text for good.
pub async fn log_batch_duplicate(
    pool: &SqlitePool,
    kept_id: i64,
    c: &Candidate,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO knowledge_events (knowledge_id, from_status, to_status, note, at)
         VALUES (?, 'active', 'active', ?, ?)",
    )
    .bind(kept_id)
    .bind(format!(
        "admission: rejected a duplicate of this one from the same batch: {}",
        c.title
    ))
    .bind(Utc::now().to_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

/// A rejected row that stands for "this signature was looked at and there is nothing to learn from
/// it" (generalise returned no lesson, or its answer was unreadable). It has no title fingerprint, so
/// it never tombstones a real candidate; only the `gate_signature` lookup finds it.
pub async fn log_skip_marker(
    pool: &SqlitePool,
    area: &str,
    gate_signature: &str,
    headline: &str,
    note: &str,
) -> sqlx::Result<()> {
    insert_rejected(
        pool,
        area,
        "No general rule for a repeated failure",
        headline,
        None,
        Some(gate_signature),
        &format!("admission: {note}"),
    )
    .await
}

async fn insert_rejected(
    pool: &SqlitePool,
    area: &str,
    title: &str,
    body: &str,
    fingerprint: Option<String>,
    gate_signature: Option<&str>,
    note: &str,
) -> sqlx::Result<()> {
    let now = Utc::now().to_rfc3339();
    let mut tx = pool.begin().await?;
    let folder_id = crate::brain_folders::default_for(&mut tx, "area", Some(area)).await?;
    let id = sqlx::query(
        "INSERT INTO knowledge
           (layer, scope_kind, scope_id, source, kind, title, body, fingerprint, status,
            created_at, ended_at, gate_signature, folder_id)
         VALUES ('procedural', 'area', ?, 'admission', 'memory', ?, ?, ?, 'rejected', ?, ?, ?, ?)",
    )
    .bind(area)
    .bind(title)
    .bind(body)
    .bind(fingerprint)
    .bind(&now)
    .bind(&now)
    .bind(gate_signature)
    .bind(folder_id)
    .execute(&mut *tx)
    .await?
    .last_insert_rowid();
    sqlx::query(
        "INSERT INTO knowledge_events (knowledge_id, from_status, to_status, note, at)
         VALUES (?, NULL, 'rejected', ?, ?)",
    )
    .bind(id)
    .bind(note)
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

#[cfg(test)]
mod tests;
