//! What waits on a person, read once for `GET /waiting/*` and for the `waiting` stage of
//! `GET /ops/snapshot`: six families, each thing counted once.

use std::collections::HashMap;

/// Runs paused for approval whose pause no pending `action-approval` proposal accounts for.
///
/// The ones that have a proposal are already in the proposals family.
const UNPROPOSED_RUNS_SQL: &str = "FROM runs AS r WHERE r.status = 'awaiting_approval'
    AND NOT EXISTS (SELECT 1 FROM proposals AS p
                     WHERE p.run_id = r.id AND p.status = 'pending'
                       AND p.kind = 'action-approval')";

pub async fn count_runs_awaiting_approval(pool: &sqlx::SqlitePool) -> sqlx::Result<usize> {
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) {UNPROPOSED_RUNS_SQL}"
    )))
    .fetch_one(pool)
    .await?;
    Ok(count as usize)
}

/// Merges waiting for the owner. Their `land-owner-*` decision is the same wait seen from the tree.
pub async fn count_owner_merges(pool: &sqlx::SqlitePool) -> sqlx::Result<usize> {
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM vcs_requests WHERE {}",
        crate::execution::vcs::OWNER_DECISION_SQL
    )))
    .fetch_one(pool)
    .await?;
    Ok(count as usize)
}

/// Git requests an agent could not finish (`escalated`/`blocked`, unsettled). Owner merges are their
/// own family, so a row is never in both: `/waiting/count`'s `git` field is the sum of the two.
pub async fn count_vcs_escalations(pool: &sqlx::SqlitePool) -> sqlx::Result<usize> {
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM vcs_requests WHERE {}",
        crate::execution::vcs::WANTS_A_PERSON_SQL
    )))
    .fetch_one(pool)
    .await?;
    Ok(count as usize)
}

/// An open tree decision: id, tree, node, question, when it was asked.
type OpenDecision = (String, Option<String>, Option<String>, String, String);

/// The open tree decisions, split into those that stand on their own and those that are a waiting
/// merge seen from the tree (`land-owner-{request}-{blob}`, keyed here by request). A land-owner
/// decision whose merge is not waiting is a stale wait and stands on its own.
async fn open_tree_decisions(
    pool: &sqlx::SqlitePool,
) -> sqlx::Result<(Vec<OpenDecision>, HashMap<i64, Vec<String>>)> {
    let waiting: Vec<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT id FROM vcs_requests WHERE {}",
        crate::execution::vcs::OWNER_DECISION_SQL
    )))
    .fetch_all(pool)
    .await?;
    // The owner's one list (`/waiting/items` reads it too): open tree decisions AND open spec
    // questions, so the badge cannot count fewer rows than the page shows.
    let mut open: Vec<OpenDecision> = crate::spec_backlog::store::list_owner_decisions_by_status(
        pool,
        Some(crate::tree_job::decisions::STATUS_OPEN),
    )
    .await
    .map_err(|error| sqlx::Error::Protocol(error.to_string()))?
    .into_iter()
    .map(|row| (row.id, row.tree_id, row.node_id, row.question, row.at))
    .collect();
    open.sort_by(|a, b| (&a.4, &a.0).cmp(&(&b.4, &b.0)));
    let mut own = Vec::new();
    let mut merged: HashMap<i64, Vec<String>> = HashMap::new();
    for decision in open {
        let request = decision
            .0
            .strip_prefix("land-owner-")
            .and_then(|rest| rest.split('-').next())
            .and_then(|request| request.parse::<i64>().ok())
            .filter(|request| waiting.contains(request));
        match request {
            Some(request) => merged.entry(request).or_default().push(decision.0),
            None => own.push(decision),
        }
    }
    Ok((own, merged))
}

pub async fn count_tree_decisions(pool: &sqlx::SqlitePool) -> sqlx::Result<usize> {
    Ok(open_tree_decisions(pool).await?.0.len())
}

/// One thing waiting on a person, as the live diagrams draw it.
#[derive(Debug, Default, serde::Serialize)]
pub struct WaitingItem {
    /// The same names as `families` in `/waiting/count`.
    pub family: &'static str,
    pub id: String,
    pub title: String,
    /// What stands still until it is answered: `chat`, `run`, `branch`, `tree`, `merge` or
    /// `nothing`. The ids below say which one.
    pub blocks: &'static str,
    pub since: String,
    pub project_id: Option<String>,
    pub chat_id: Option<String>,
    pub run_id: Option<i64>,
    pub tree_id: Option<String>,
    pub node_id: Option<String>,
    /// The `land-owner-*` decisions that are this merge seen from the tree.
    pub decision_ids: Vec<String>,
}

/// Every waiting thing of the six families, each once: what `/waiting/count` counts, listed.
pub async fn list_waiting_items(pool: &sqlx::SqlitePool) -> sqlx::Result<Vec<WaitingItem>> {
    let mut items = Vec::new();

    type AskRow = (
        String,
        String,
        i64,
        String,
        Option<String>,
        String,
        Option<String>,
    );
    let asks: Vec<AskRow> = sqlx::query_as(
        "SELECT a.id, a.chat_id, a.run_id, a.tool, a.detail, a.created_at, r.project_id
           FROM chat_asks AS a LEFT JOIN runs AS r ON r.id = a.run_id
          WHERE a.status = 'pending' ORDER BY a.created_at, a.id",
    )
    .fetch_all(pool)
    .await?;
    for (id, chat_id, run_id, tool, detail, since, project_id) in asks {
        items.push(WaitingItem {
            family: "asks",
            id,
            title: match detail {
                Some(detail) => format!("{tool}: {detail}"),
                None => tool,
            },
            blocks: "chat",
            since,
            project_id,
            chat_id: Some(chat_id),
            run_id: Some(run_id),
            ..Default::default()
        });
    }

    let mut proposals = crate::proposals::list_pending(pool).await?;
    proposals.extend(crate::proposals::list_pending_team_actions(pool).await?);
    proposals.extend(crate::proposals::list_pending_recruits(pool, None).await?);
    for proposal in proposals {
        items.push(WaitingItem {
            family: "proposals",
            id: proposal.id.to_string(),
            title: proposal.tool_name.unwrap_or(proposal.kind),
            blocks: if proposal.run_id.is_some() {
                "run"
            } else {
                "nothing"
            },
            since: proposal.created_at,
            project_id: proposal.project_id,
            run_id: proposal.run_id,
            ..Default::default()
        });
    }

    let runs: Vec<(i64, Option<String>, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT r.id, r.project_id, r.created_at {UNPROPOSED_RUNS_SQL} ORDER BY r.id"
    )))
    .fetch_all(pool)
    .await?;
    for (id, project_id, since) in runs {
        items.push(WaitingItem {
            family: "runs_awaiting_approval",
            id: id.to_string(),
            title: format!("run {id} is paused for approval"),
            blocks: "run",
            since,
            project_id,
            run_id: Some(id),
            ..Default::default()
        });
    }

    let (decisions, mut merged) = open_tree_decisions(pool).await?;
    for (id, tree_id, node_id, question, since) in decisions {
        items.push(WaitingItem {
            family: "tree_decisions",
            id,
            title: question,
            blocks: match (&node_id, &tree_id) {
                (Some(_), _) => "branch",
                (None, Some(_)) => "tree",
                (None, None) => "nothing",
            },
            since,
            tree_id,
            node_id,
            ..Default::default()
        });
    }

    type MergeRow = (i64, String, Option<String>, Option<String>, String);
    let merges: Vec<MergeRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT id, project_id, json_extract(args, '$.source'), json_extract(args, '$.target'),
                created_at
           FROM vcs_requests WHERE {} ORDER BY id",
        crate::execution::vcs::OWNER_DECISION_SQL
    )))
    .fetch_all(pool)
    .await?;
    for (id, project_id, source, target, since) in merges {
        items.push(WaitingItem {
            family: "vcs_owner_merges",
            id: id.to_string(),
            title: format!(
                "merge {} into {}",
                source.unwrap_or_default(),
                target.unwrap_or_default()
            ),
            blocks: "merge",
            since,
            project_id: Some(project_id),
            decision_ids: merged.remove(&id).unwrap_or_default(),
            ..Default::default()
        });
    }

    let escalations: Vec<MergeRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT id, project_id, json_extract(args, '$.source'), json_extract(args, '$.target'),
                created_at
           FROM vcs_requests WHERE {} ORDER BY id",
        crate::execution::vcs::WANTS_A_PERSON_SQL
    )))
    .fetch_all(pool)
    .await?;
    for (id, project_id, source, target, since) in escalations {
        items.push(WaitingItem {
            family: "vcs_escalations",
            id: id.to_string(),
            title: format!(
                "git request needs a person: {} into {}",
                source.unwrap_or_default(),
                target.unwrap_or_default()
            ),
            blocks: "nothing",
            since,
            project_id: Some(project_id),
            ..Default::default()
        });
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_paused_run_is_counted_once_and_listed_once() {
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query(
            "INSERT INTO runs (id, project_id, prompt, status, created_at)
             VALUES (7, 'p', 'x', 'awaiting_approval', datetime('now'))",
        )
        .execute(&pool)
        .await
        .unwrap();

        let items = list_waiting_items(&pool).await.unwrap();

        assert_eq!(count_runs_awaiting_approval(&pool).await.unwrap(), 1);
        assert_eq!(count_owner_merges(&pool).await.unwrap(), 0);
        assert_eq!(count_tree_decisions(&pool).await.unwrap(), 0);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].family, "runs_awaiting_approval");
        assert_eq!(items[0].run_id, Some(7));
    }
}
