//! Puts user-made agents into an area by a keyword match on their speciality. No LLM, no network:
//! what the table does not recognise stays unset and the owner picks it in `AgentDetail`.

use sqlx::SqlitePool;

/// Keyword table, in priority order: the first area with a matching keyword wins.
const KEYWORDS: &[(&str, &[&str])] = &[
    (
        "coding",
        &[
            "code",
            "program",
            "develop",
            "software",
            "engineer",
            "rust",
            "python",
            "typescript",
            "refactor",
        ],
    ),
    ("review", &["review", "audit", "critic", "qa", "proofread"]),
    (
        "research",
        &[
            "research",
            "investigat",
            "survey",
            "literature",
            "fact-check",
        ],
    ),
];

/// The area a speciality text points at, if any.
pub fn classify_speciality(speciality: &str) -> Option<&'static str> {
    let text = speciality.to_lowercase();
    KEYWORDS
        .iter()
        .find(|(_, words)| words.iter().any(|w| starts_a_word(&text, w)))
        .map(|(area, _)| *area)
}

/// True when `keyword` occurs in `text` at a word start: the character before it is the start of
/// the string or non-alphanumeric. What follows is free, so "develop" matches "development".
fn starts_a_word(text: &str, keyword: &str) -> bool {
    text.match_indices(keyword).any(|(at, _)| {
        text[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric())
    })
}

/// Fills `agents.area` for `source = 'user'` rows that have none; returns how many were set. Only
/// an existing `areas` row is written, and an area the owner already set is never touched, so a
/// second run sets nothing.
///
/// This is the area module's startup step, so it also writes the seed principles
/// ([`super::seed_craft_principles`], idempotent); a failure there is logged and does not stop the
/// classification.
pub async fn classify_user_agents(pool: &SqlitePool) -> sqlx::Result<usize> {
    if let Err(error) = super::seed_craft_principles(pool).await {
        tracing::warn!(%error, "could not seed the area principles");
    }
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT id, speciality FROM agents WHERE source = 'user' AND area IS NULL")
            .fetch_all(pool)
            .await?;
    let mut set = 0;
    for (id, speciality) in rows {
        if set_area_for(pool, &id, &speciality).await? {
            set += 1;
        }
    }
    Ok(set)
}

/// Classifies one user agent right after it is created or edited, so it has an area without a
/// restart. Same rules as [`classify_user_agents`]: only a `user` agent with no area is written, so
/// an area the owner set is never touched. Returns whether an area was set.
pub async fn classify_user_agent(pool: &SqlitePool, id: &str) -> sqlx::Result<bool> {
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT speciality FROM agents WHERE id = ? AND source = 'user' AND area IS NULL",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    match row {
        Some((speciality,)) => set_area_for(pool, id, &speciality).await,
        None => Ok(false),
    }
}

/// Writes the area `speciality` points at onto an area-less agent, when that area exists.
async fn set_area_for(pool: &SqlitePool, id: &str, speciality: &str) -> sqlx::Result<bool> {
    let Some(area) = classify_speciality(speciality) else {
        return Ok(false);
    };
    let done = sqlx::query(
        "UPDATE agents SET area = ?1
         WHERE id = ?2 AND area IS NULL AND EXISTS (SELECT 1 FROM areas WHERE slug = ?1)",
    )
    .bind(area)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}
