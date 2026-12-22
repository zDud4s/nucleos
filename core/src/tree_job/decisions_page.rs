//! One bounded, SQL-filtered page of the decision list (re-exported by `decisions`).

use sqlx::SqlitePool;

use super::decisions::{Decision, DecisionError};

/// One bounded page of decisions, filtered in SQL: `status` (`None` is every status), `tree_id`,
/// and `before`, the id of a decision whose older neighbours are wanted (the previous page's first
/// row). It takes the NEWEST `limit` matching rows and returns them oldest first, plus whether
/// older ones were left out.
pub async fn page(
    pool: &SqlitePool,
    status: Option<&str>,
    tree_id: Option<&str>,
    before: Option<&str>,
    limit: i64,
) -> Result<(Vec<Decision>, bool), DecisionError> {
    page_by_class(pool, status, tree_id, before, limit, &[]).await
}

/// [`page`] keeping only the given triage classes (empty = all). A decision with no class
/// (pending, failed or untriaged) always passes, as on the events stream: the filter fails open.
pub async fn page_by_class(
    pool: &SqlitePool,
    status: Option<&str>,
    tree_id: Option<&str>,
    before: Option<&str>,
    limit: i64,
    classes: &[String],
) -> Result<(Vec<Decision>, bool), DecisionError> {
    // Only the conditions asked for are written, so `decisions_status` / `decisions_tree` stay
    // usable (a `? IS NULL OR` guard would defeat them).
    let mut conditions: Vec<&str> = Vec::new();
    if status.is_some() {
        conditions.push("status = ?");
    }
    if tree_id.is_some() {
        conditions.push("tree_id = ?");
    }
    if before.is_some() {
        conditions.push(
            "(at < (SELECT at FROM decisions WHERE id = ?) \
             OR (at = (SELECT at FROM decisions WHERE id = ?) AND id < ?))",
        );
    }
    let class_condition = format!(
        "(triage_class IS NULL OR triage_class NOT IN ('noise', 'technical', 'owner') \
         OR triage_class IN ({}))",
        vec!["?"; classes.len()].join(", ")
    );
    if !classes.is_empty() {
        conditions.push(&class_condition);
    }
    let filter = if conditions.is_empty() {
        String::new()
    } else {
        format!("WHERE {} ", conditions.join(" AND "))
    };
    let sql = format!(
        "SELECT id, tree_id, node_id, question, answer, origin, at, status, triage_class, \
         proposed_answer, created_at, answered_at FROM decisions \
         {filter}ORDER BY at DESC, id DESC LIMIT ?"
    );
    // Audited: `sql` is built only from the literal fragments above; every value is bound.
    let mut query = sqlx::query_as::<_, Decision>(sqlx::AssertSqlSafe(sql));
    if let Some(status) = status {
        query = query.bind(status);
    }
    if let Some(tree_id) = tree_id {
        query = query.bind(tree_id);
    }
    if let Some(before) = before {
        query = query.bind(before).bind(before).bind(before);
    }
    for class in classes {
        query = query.bind(class.as_str());
    }
    let mut rows = query.bind(limit.saturating_add(1)).fetch_all(pool).await?;
    let truncated = rows.len() as i64 > limit;
    rows.truncate(limit.max(0) as usize);
    rows.reverse();
    Ok((rows, truncated))
}
