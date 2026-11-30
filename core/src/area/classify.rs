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
            .map_or(true, |c| !c.is_alphanumeric())
    })
}

/// Fills `agents.area` for `source = 'user'` rows that have none; returns how many were set. Only
/// an existing `areas` row is written, and an area the owner already set is never touched, so a
/// second run sets nothing.
pub async fn classify_user_agents(pool: &SqlitePool) -> sqlx::Result<usize> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT id, speciality FROM agents WHERE source = 'user' AND area IS NULL")
            .fetch_all(pool)
            .await?;
    let mut set = 0;
    for (id, speciality) in rows {
        let Some(area) = classify_speciality(&speciality) else {
            continue;
        };
        let done = sqlx::query(
            "UPDATE agents SET area = ?1
             WHERE id = ?2 AND area IS NULL AND EXISTS (SELECT 1 FROM areas WHERE slug = ?1)",
        )
        .bind(area)
        .bind(&id)
        .execute(pool)
        .await?;
        set += done.rows_affected() as usize;
    }
    Ok(set)
}
