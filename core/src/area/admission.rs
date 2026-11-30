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
    let Some((id, similarity)) =
        embed::nearest_in_scope(&mut conn, "area", Some(area), &["active"], model, &vector, &[])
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
async fn project_names(pool: &SqlitePool) -> sqlx::Result<Vec<String>> {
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

#[cfg(test)]
mod tests;
