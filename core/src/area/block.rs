//! The area principles block of a specialist's prompt: the area's permanent principles ordered by
//! exam gain, a few trial ones, and a titles-only index of the rest.

use sqlx::SqlitePool;

use super::{
    AREA_PRINCIPLE_CHARS, AREA_TOP_CHARS, AREA_TOP_N, AREA_TRIAL_LINES, GAIN_SQL, area_of, get_area,
};

/// Most titles listed in the titles-only index. Team agents have no tool to recall a full text,
/// so this index is how they learn what else the area holds (spec F2 R2.3); it is bounded so a
/// large area cannot grow the prompt without end.
const AREA_INDEX_TITLES: usize = 50;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AreaBlock {
    /// Empty when the area has no rows.
    pub text: String,
    /// Rows whose body is in `text` (permanent + trial), not the title-only index rows.
    pub shown_ids: Vec<i64>,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: i64,
    title: String,
    body: String,
}

/// `text` cut to at most `max` chars on a char boundary; appends '…' only when it cut (and the
/// ellipsis counts toward `max`).
pub fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn line(prefix: &str, row: &Row) -> String {
    format!(
        "- {prefix}{}: {}",
        row.title,
        truncate_chars(&row.body, AREA_PRINCIPLE_CHARS)
    )
}

/// Builds the block for area `slug`. `task_text` is accepted for the contract; the order does not
/// depend on the task (the principles are always in the prompt). Principles on trial are included
/// only while the owner's study setting is on.
pub async fn build_block(
    pool: &SqlitePool,
    slug: &str,
    task_text: &str,
) -> sqlx::Result<AreaBlock> {
    build_block_with(
        pool,
        slug,
        task_text,
        crate::area::settings::study_enabled(),
    )
    .await
}

/// [`build_block`] with the study switch passed in: permanent principles are always injected, the
/// trial ones (up to `AREA_TRIAL_LINES`) only when `include_trial`.
pub async fn build_block_with(
    pool: &SqlitePool,
    slug: &str,
    _task_text: &str,
    include_trial: bool,
) -> sqlx::Result<AreaBlock> {
    // Exam gain first (0 when the row has no exam), then recency, then id. Green rate is not used.
    let permanent_sql = format!(
        "SELECT k.id, k.title, k.body FROM knowledge k
         WHERE k.scope_kind = 'area' AND k.scope_id = ? AND k.status = 'active' AND k.trial = 0
         ORDER BY COALESCE({GAIN_SQL}, 0) DESC,
                  COALESCE(k.last_confirmed_at, k.activated_at, k.created_at) DESC, k.id"
    );
    let permanent: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(permanent_sql))
        .bind(slug)
        .fetch_all(pool)
        .await?;
    let trial: Vec<Row> = if include_trial {
        sqlx::query_as(
            "SELECT id, title, body FROM knowledge
             WHERE scope_kind = 'area' AND scope_id = ? AND status = 'active' AND trial = 1
             ORDER BY COALESCE(trial_started_at, created_at), id LIMIT ?",
        )
        .bind(slug)
        .bind(AREA_TRIAL_LINES as i64)
        .fetch_all(pool)
        .await?
    } else {
        Vec::new()
    };
    if permanent.is_empty() && trial.is_empty() {
        return Ok(AreaBlock::default());
    }
    let display = get_area(pool, slug)
        .await?
        .map_or_else(|| slug.to_owned(), |area| area.display_name);

    let heading = format!("Craft principles for your area ({display}) — hold to these:");
    let mut text = heading.clone();
    let mut used = heading.chars().count();
    let mut shown_ids = Vec::new();
    let mut taken = 0;
    for row in permanent.iter().take(AREA_TOP_N) {
        let l = line("", row);
        let cost = l.chars().count() + 1;
        if used + cost > AREA_TOP_CHARS {
            break;
        }
        used += cost;
        text.push('\n');
        text.push_str(&l);
        shown_ids.push(row.id);
        taken += 1;
    }
    for row in &trial {
        text.push('\n');
        text.push_str(&line("(on trial) ", row));
        shown_ids.push(row.id);
    }
    let rest = &permanent[taken..];
    if !rest.is_empty() {
        text.push_str("\n\nMore principles (titles only):");
        // Same order as the bodies above (gain, then recency), so the cap keeps the best ones.
        for row in rest.iter().take(AREA_INDEX_TITLES) {
            text.push_str("\n- ");
            text.push_str(&row.title);
        }
    }
    Ok(AreaBlock { text, shown_ids })
}

/// Never errors: any failure is logged and answered as the empty block.
pub async fn block_for_agent(pool: &SqlitePool, agent_id: &str, task_text: &str) -> AreaBlock {
    let read = async {
        match area_of(pool, agent_id).await? {
            Some(slug) => build_block(pool, &slug, task_text).await,
            None => Ok(AreaBlock::default()),
        }
    };
    match read.await {
        Ok(block) => block,
        Err(error) => {
            tracing::warn!(agent_id, %error, "could not read the area principles; continuing without them");
            AreaBlock::default()
        }
    }
}

/// `run_knowledge` rows for exactly `ids`: shown, every score 0.0 (the rows were not ranked
/// against the task).
pub async fn record_shown(pool: &SqlitePool, run_id: i64, ids: &[i64]) -> sqlx::Result<u64> {
    let trace: Vec<crate::knowledge::Scored> = ids
        .iter()
        .map(|&knowledge_id| crate::knowledge::Scored {
            knowledge_id,
            shown: true,
            s_fts: 0.0,
            s_sim: 0.0,
            s_scope: 0.0,
            s_structure: 0.0,
            s_recency: 0.0,
            s_use: 0.0,
            score: 0.0,
        })
        .collect();
    crate::brief::record(pool, run_id, None, &trace).await
}
