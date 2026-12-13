//! Areas: the registry of fields of work an agent can belong to, and the principles learnt per
//! area (scope `area:<slug>` in `knowledge`). This module is the registry API; the study, exam and
//! prompt-block parts live in submodules.

use std::collections::HashMap;

use sqlx::SqlitePool;

pub mod admission;
pub mod agent_run;
pub mod block;
pub mod classify;
pub mod exam;
pub mod settings;
pub mod study;
pub mod study_trigger;
pub mod views;

/// Exam gain of the knowledge row aliased `k`: mean(score `with`) - mean(score `without`) of its
/// newest round that has both conditions; NULL when it has none (callers COALESCE to 0). Shared by
/// `block` and the views; interpolated into SQL, so it must stay a constant. Only valid exam
/// results count (see `exam::valid_result_sql!`), in the outer query and in both subqueries.
pub(crate) const GAIN_SQL: &str = concat!(
    "(SELECT AVG(CASE WHEN r.condition = 'with' THEN r.score END)
        - AVG(CASE WHEN r.condition = 'without' THEN r.score END)
   FROM area_exam_results r
   WHERE r.knowledge_id = k.id AND ",
    exam::valid_result_sql!("r"),
    "
     AND r.round = (SELECT MAX(w.round) FROM area_exam_results w
                    WHERE w.knowledge_id = k.id AND w.condition = 'with' AND ",
    exam::valid_result_sql!("w"),
    "
                      AND w.round IN (SELECT x.round FROM area_exam_results x
                                      WHERE x.knowledge_id = k.id AND x.condition = 'without' AND ",
    exam::valid_result_sql!("x"),
    ")))"
);

/// Permanent principles shown in full in an agent's prompt block.
pub const AREA_TOP_N: usize = 8;
/// Character budget of the permanent part of the block.
pub const AREA_TOP_CHARS: usize = 2000;
/// Each principle's body is cut to this many characters in the block.
pub const AREA_PRINCIPLE_CHARS: usize = 280;
/// Trial lines always in the prompt (own cap, outside `AREA_TOP_CHARS`).
pub const AREA_TRIAL_LINES: usize = 3;
/// Max trial rows in flight per area (R7.1).
pub const AREA_TRIAL_CAP: i64 = 3;
/// `AreaCandidate.source` of a row written from the seed material.
pub const SEED_SOURCE: &str = "seed";

#[derive(Debug, Clone, PartialEq)]
pub struct AreaRow {
    pub slug: String,
    pub display_name: String,
    pub last_study_at: Option<String>,
    pub study_in_flight: bool,
    pub created_at: String,
}

type AreaTuple = (String, String, Option<String>, i64, String);

fn area_row(t: AreaTuple) -> AreaRow {
    AreaRow {
        slug: t.0,
        display_name: t.1,
        last_study_at: t.2,
        study_in_flight: t.3 != 0,
        created_at: t.4,
    }
}

/// The agent's area, `None` for an unknown agent, a NULL area, or a slug with no `areas` row.
pub async fn area_of(pool: &SqlitePool, agent_id: &str) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar::<_, String>(
        "SELECT r.slug FROM agents a JOIN areas r ON r.slug = a.area WHERE a.id = ?",
    )
    .bind(agent_id)
    .fetch_optional(pool)
    .await
}

pub async fn list_areas(pool: &SqlitePool) -> sqlx::Result<Vec<AreaRow>> {
    let rows = sqlx::query_as::<_, AreaTuple>(
        "SELECT slug, display_name, last_study_at, study_in_flight, created_at
         FROM areas ORDER BY slug",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(area_row).collect())
}

pub async fn get_area(pool: &SqlitePool, slug: &str) -> sqlx::Result<Option<AreaRow>> {
    Ok(sqlx::query_as::<_, AreaTuple>(
        "SELECT slug, display_name, last_study_at, study_in_flight, created_at
         FROM areas WHERE slug = ?",
    )
    .bind(slug)
    .fetch_optional(pool)
    .await?
    .map(area_row))
}

/// Inserts the area if absent. Returns true when it was created.
pub async fn ensure_area(pool: &SqlitePool, slug: &str, display_name: &str) -> sqlx::Result<bool> {
    let mut connection = pool.acquire().await?;
    ensure_area_in(&mut connection, slug, display_name).await
}

/// `ensure_area` on a caller's connection, so a transaction can create the area and use it atomically.
pub async fn ensure_area_in(
    connection: &mut sqlx::SqliteConnection,
    slug: &str,
    display_name: &str,
) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "INSERT OR IGNORE INTO areas (slug, display_name, created_at) VALUES (?, ?, ?)",
    )
    .bind(slug)
    .bind(display_name)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(connection)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Lowercase `[a-z0-9-]`, 2..=40 characters; `None` when nothing usable is left.
pub fn normalise_slug(raw: &str) -> Option<String> {
    let mut out = String::new();
    for c in raw.trim().to_lowercase().chars() {
        let c = if c == ' ' || c == '_' { '-' } else { c };
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if c == '-' && !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let slug = out.trim_matches('-');
    (2..=40)
        .contains(&slug.chars().count())
        .then(|| slug.to_string())
}

/// The similarity at which two area names count as the same area: the embedding model's
/// "same" threshold, the one the knowledge dedup uses.
pub fn dedup_threshold(model: &str) -> f32 {
    crate::embed::Thresholds::for_model(model).sim_same
}

/// The embedding gate of R1.4 with the installed embedder.
pub async fn nearest_existing_area(
    pool: &SqlitePool,
    candidate: &str,
) -> sqlx::Result<Option<String>> {
    let embedder = crate::embed::installed();
    nearest_existing_area_with(pool, embedder.as_deref(), candidate).await
}

/// `Ok(Some(slug))` when an existing area's `"{display_name} ({slug})"` embeds at or above the
/// dedup threshold of the candidate. No embedder or an embed error fails open to `Ok(None)`.
pub async fn nearest_existing_area_with(
    pool: &SqlitePool,
    embedder: Option<&dyn crate::embed::Embedder>,
    candidate: &str,
) -> sqlx::Result<Option<String>> {
    let Some(embedder) = embedder else {
        return Ok(None);
    };
    let areas = list_areas(pool).await?;
    if areas.is_empty() {
        return Ok(None);
    }
    let mut texts = vec![candidate.to_string()];
    texts.extend(
        areas
            .iter()
            .map(|a| format!("{} ({})", a.display_name, a.slug)),
    );
    let vectors = match embedder.embed_many(&texts).await {
        Ok(v) if v.len() == texts.len() => v,
        Ok(_) => {
            tracing::warn!("area dedup: embedder returned the wrong number of vectors");
            return Ok(None);
        }
        Err(e) => {
            tracing::warn!(error = %e, "area dedup: embedding failed, the slug is taken as new");
            return Ok(None);
        }
    };
    let threshold = dedup_threshold(embedder.model());
    let mut best: Option<(f32, &str)> = None;
    for (area, vector) in areas.iter().zip(&vectors[1..]) {
        let Some(sim) = crate::embed::cosine(&vectors[0], vector) else {
            continue;
        };
        if sim >= threshold && best.is_none_or(|(b, _)| sim > b) {
            best = Some((sim, area.slug.as_str()));
        }
    }
    Ok(best.map(|(_, slug)| slug.to_string()))
}

#[derive(Debug)]
pub enum SetAreaError {
    NoSuchAgent,
    NoSuchArea,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for SetAreaError {
    fn from(e: sqlx::Error) -> Self {
        SetAreaError::Db(e)
    }
}

/// Sets (or, with `None`, clears) an agent's area. `Some` needs an existing area and agent.
pub async fn set_agent_area(
    pool: &SqlitePool,
    agent_id: &str,
    slug: Option<&str>,
) -> Result<(), SetAreaError> {
    if let Some(slug) = slug
        && get_area(pool, slug).await?.is_none()
    {
        return Err(SetAreaError::NoSuchArea);
    }
    let done = sqlx::query("UPDATE agents SET area = ? WHERE id = ?")
        .bind(slug)
        .bind(agent_id)
        .execute(pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(SetAreaError::NoSuchAgent);
    }
    Ok(())
}

/// Agents whose `area` is `slug`, ids only.
pub async fn agents_in_area(pool: &SqlitePool, slug: &str) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar("SELECT id FROM agents WHERE area = ? ORDER BY id")
        .bind(slug)
        .fetch_all(pool)
        .await
}

/// Count of active, trial=0 rows in scope `area:<slug>`.
pub async fn permanent_count(pool: &SqlitePool, slug: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM knowledge
         WHERE scope_kind = 'area' AND scope_id = ? AND status = 'active' AND trial = 0",
    )
    .bind(slug)
    .fetch_one(pool)
    .await
}

/// Active trial=1 rows in scope `area:<slug>`.
pub async fn trial_rows(pool: &SqlitePool, slug: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM knowledge
         WHERE scope_kind = 'area' AND scope_id = ? AND status = 'active' AND trial = 1",
    )
    .bind(slug)
    .fetch_one(pool)
    .await
}

/// Craft principles reviewed out of the shipped package knowledge (spec F2 R2.4): `(area, title,
/// body)`. Only what holds in any project; the package files themselves stay as they are.
const SEED_PRINCIPLES: &[(&str, &str, &str)] = &[
    (
        "coding",
        "Make the smallest correct change",
        "Satisfy the task fully and no more: no unasked refactors, renames, reformatting, \
         speculative features or unrelated fixes. Mention other bugs instead of fixing them.",
    ),
    (
        "coding",
        "Verify names before using them",
        "Confirm every function, signature, import, path, flag and config key by search or read, \
         not memory. If it cannot be found, it does not exist.",
    ),
    (
        "coding",
        "Copy the closest existing pattern",
        "Before writing, find the nearest analogue and reproduce its structure, naming, error \
         handling, comments and test shape.",
    ),
    (
        "coding",
        "Never weaken a test to pass",
        "Do not delete, skip or loosen an assertion to get green. Change an expectation only when \
         the task makes the old one wrong, and say so.",
    ),
    (
        "coding",
        "Re-read the whole diff",
        "Before handing back, check each hunk serves the task, no debug leftovers or stray files \
         remain, and the report matches the diff exactly.",
    ),
    (
        "review",
        "Verify before reporting",
        "Open the real file and line, check callers and existing guards, and try once to disprove \
         the finding. Drop what you cannot confirm or mark it low and say why.",
    ),
    (
        "review",
        "Check correctness before the rest",
        "Read the whole changed function, then callers of changed symbols, boundaries, error \
         paths, concurrency, contracts, security and tests.",
    ),
    (
        "review",
        "Report few findings, each real",
        "One line per root cause. No style or taste. If everything checks out, say there is \
         nothing rather than inventing a finding.",
    ),
    (
        "research",
        "State what would count as an answer",
        "Restate the question in one line and name the decision, version or comparison that \
         would settle it. Stop once it is supported well enough.",
    ),
    (
        "research",
        "Prefer primary sources",
        "Rank source code, specs, official docs and release notes above blogs and answers, and \
         match them to the version actually in use.",
    ),
    (
        "research",
        "Separate fact, inference and unknown",
        "Quote or link facts, label your own reasoning as inference, and say plainly what is not \
         known.",
    ),
    (
        "research",
        "Date claims and corroborate",
        "Give each source's date and your retrieval date. A claim that drives a decision needs two \
         independent sources, or is flagged as single-source.",
    ),
];

/// Writes the seed principles as permanent rows (`trial = 0`, `source = 'seed'`) of their area;
/// returns how many were written. A title already in the area in ANY status is left alone, so a
/// principle the owner removed does not come back and a second run writes nothing.
pub async fn seed_craft_principles(pool: &SqlitePool) -> sqlx::Result<usize> {
    let mut written = 0;
    for &(slug, title, body) in SEED_PRINCIPLES {
        let at = chrono::Utc::now().to_rfc3339();
        let mut tx = crate::storage::begin_write(pool).await?;
        let folder_id = crate::brain_folders::default_for(&mut tx, "area", Some(slug)).await?;
        let done = sqlx::query(
            "INSERT INTO knowledge
                (layer, scope_kind, scope_id, source, kind, title, body, fingerprint,
                 status, trial, created_at, activated_at, observations, folder_id)
             SELECT 'procedural', 'area', ?1, ?2, 'memory', ?3, ?4, ?5, 'active', 0, ?6, ?6, 1, ?7
             WHERE EXISTS (SELECT 1 FROM areas WHERE slug = ?1)
               AND NOT EXISTS (SELECT 1 FROM knowledge
                               WHERE scope_kind = 'area' AND scope_id = ?1
                                 AND (title = ?3 OR fingerprint = ?5))",
        )
        .bind(slug)
        .bind(SEED_SOURCE)
        .bind(title)
        .bind(body)
        .bind(crate::knowledge::title_fingerprint(title))
        .bind(&at)
        .bind(folder_id)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 1 {
            sqlx::query(
                "INSERT INTO knowledge_events (knowledge_id, from_status, to_status, note, at)
                 VALUES (?, NULL, 'active', 'created', ?)",
            )
            .bind(done.last_insert_rowid())
            .bind(&at)
            .execute(&mut *tx)
            .await?;
            written += 1;
        }
        tx.commit().await?;
    }
    Ok(written)
}

/// The area a shipped package's agents start in.
pub fn package_area(package_name: &str) -> Option<&'static str> {
    match package_name {
        "coder" => Some("coding"),
        "reviewer" => Some("review"),
        "researcher" => Some("research"),
        _ => None,
    }
}

/// Gives a freshly installed package agent its area, only while it has none.
pub async fn set_package_area(
    pool: &SqlitePool,
    agent_id: &str,
    package_name: &str,
) -> sqlx::Result<()> {
    let Some(area) = package_area(package_name) else {
        return Ok(());
    };
    sqlx::query("UPDATE agents SET area = ? WHERE id = ? AND area IS NULL")
        .bind(area)
        .bind(agent_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Agent id -> area, for every agent that has one.
pub async fn areas_of_all(pool: &SqlitePool) -> sqlx::Result<HashMap<String, String>> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT id, area FROM agents WHERE area IS NOT NULL")
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().collect())
}

#[cfg(test)]
mod tests;
