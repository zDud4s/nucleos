//! Read models of the area routes: one summary per area and the full detail of one. The SQL lives
//! here, not in the HTTP handlers, so it is testable without a router.

use serde::Serialize;
use sqlx::SqlitePool;

use super::GAIN_SQL;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct AreaSummary {
    pub slug: String,
    pub display_name: String,
    pub permanent: i64,
    pub trial: i64,
    pub agents: i64,
    pub study_in_flight: bool,
    pub last_study_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExamView {
    pub rounds: i64,
    pub gain: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AreaRowView {
    pub id: i64,
    pub title: String,
    pub body: String,
    pub trial: bool,
    pub source: String,
    pub evidence: Option<String>,
    pub trial_started_at: Option<String>,
    pub shown_count: i64,
    pub outcome_count: i64,
    pub green_count: i64,
    pub exam: Option<ExamView>,
    /// `pending_exam_revalidation` while the promotion rests on an exam that never varied the prompt.
    pub revalidation: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AreaDetail {
    pub slug: String,
    pub display_name: String,
    pub study_in_flight: bool,
    pub last_study_at: Option<String>,
    pub rows: Vec<AreaRowView>,
}

/// Every area with its principle and agent counts, ordered by slug.
pub async fn summaries(pool: &SqlitePool) -> sqlx::Result<Vec<AreaSummary>> {
    sqlx::query_as(
        "SELECT a.slug, a.display_name,
                (SELECT COUNT(*) FROM knowledge k WHERE k.scope_kind = 'area' AND k.scope_id = a.slug
                   AND k.status = 'active' AND k.trial = 0) AS permanent,
                (SELECT COUNT(*) FROM knowledge k WHERE k.scope_kind = 'area' AND k.scope_id = a.slug
                   AND k.status = 'active' AND k.trial = 1) AS trial,
                (SELECT COUNT(*) FROM agents g WHERE g.area = a.slug) AS agents,
                a.study_in_flight != 0 AS study_in_flight,
                a.last_study_at
         FROM areas a ORDER BY a.slug",
    )
    .fetch_all(pool)
    .await
}

type RowTuple = (
    i64,
    String,
    String,
    i64,
    String,
    Option<String>,
    Option<String>,
    i64,
    i64,
    i64,
    i64,
    Option<f64>,
    Option<String>,
);

/// One area with its active rows, permanent first then trial, `id` ascending; `None` for an
/// unknown slug.
pub async fn detail(pool: &SqlitePool, slug: &str) -> sqlx::Result<Option<AreaDetail>> {
    let Some(area) = super::get_area(pool, slug).await? else {
        return Ok(None);
    };
    let valid_e = super::exam::valid_result_sql!("e");
    let sql = format!(
        "SELECT k.id, k.title, k.body, k.trial, k.source, k.evidence, k.trial_started_at,
                k.shown_count, k.outcome_count, k.green_count,
                COALESCE((SELECT MAX(e.round) FROM area_exam_results e
                          WHERE e.knowledge_id = k.id AND {valid_e}), 0),
                {GAIN_SQL}, k.revalidation
         FROM knowledge k
         WHERE k.scope_kind = 'area' AND k.scope_id = ? AND k.status = 'active'
         ORDER BY k.trial, k.id"
    );
    let rows: Vec<RowTuple> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(slug)
        .fetch_all(pool)
        .await?;
    let rows = rows
        .into_iter()
        .map(|t| {
            let trial = t.3 != 0;
            AreaRowView {
                id: t.0,
                title: t.1,
                body: t.2,
                trial,
                source: t.4,
                evidence: t.5,
                trial_started_at: t.6,
                shown_count: t.7,
                outcome_count: t.8,
                green_count: t.9,
                exam: trial.then_some(ExamView {
                    rounds: t.10,
                    gain: t.11,
                }),
                revalidation: t.12,
            }
        })
        .collect();
    Ok(Some(AreaDetail {
        slug: area.slug,
        display_name: area.display_name,
        study_in_flight: area.study_in_flight,
        last_study_at: area.last_study_at,
        rows,
    }))
}
