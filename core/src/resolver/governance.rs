//! Conflicts in governance files, which a resolver run may finish only with the owner's approval.
//!
//! A PreToolUse hook refuses an edit to a governance file (`nucleos.tests.yaml`, a `.claude/skills/`
//! file, ...) unless an owner-approved ticket is bound to the run. So the launcher asks first. A
//! conflict that touches such a file spends no attempt on an agent: the conflict's ticket gets an
//! approval request naming exactly those paths (`approve-paths`), and the row's attempts are marked
//! spent. Once every path is approved the attempts are reset ([`release`]), the ordinary resolver
//! takes the row and the ticket counts as bound to its run ([`tickets_of_run`]).
//!
//! This module owns `vcs_governed_asks`.

use sqlx::SqlitePool;

use crate::governance::classifier::{approvable_relative_path, same_approved_path};

/// PURE: the conflicted paths a resolution run may not edit without an approval.
pub(super) fn governed(conflicted: &[String]) -> Vec<String> {
    conflicted
        .iter()
        .filter(|path| approvable_relative_path(path).is_some())
        .cloned()
        .collect()
}

/// PURE: whether `file` is one of the `approved` paths.
pub(super) fn is_approved(file: &str, approved: &[String]) -> bool {
    approvable_relative_path(file)
        .is_some_and(|file| approved.iter().any(|path| same_approved_path(path, &file)))
}

/// PURE: what the owner is told: the files and the call that grants them.
fn how_to_grant(project_id: &str, ticket: i64, paths: &[String]) -> String {
    format!(
        "governed files {} need owner approval: POST /projects/{project_id}/tasks/{ticket}/approve-paths {{\"paths\":{}}}",
        paths.join(", "),
        serde_json::json!(paths)
    )
}

#[derive(sqlx::FromRow)]
struct Ask {
    request_id: i64,
    project_id: String,
    ticket_id: i64,
    /// JSON array of the governed paths asked for.
    paths: String,
    released_at: Option<String>,
    resolution_attempts: i64,
}

impl Ask {
    /// The asked paths; empty when the column does not parse.
    fn paths(&self) -> Vec<String> {
        serde_json::from_str(&self.paths).unwrap_or_default()
    }

    async fn all_approved(&self, pool: &SqlitePool) -> sqlx::Result<bool> {
        let approved = approved_on(pool, &self.project_id, self.ticket_id).await?;
        let paths = self.paths();
        Ok(!paths.is_empty() && paths.iter().all(|path| is_approved(path, &approved)))
    }
}

/// The asks whose row still waits for a resolver: escalated, unsettled and with no run.
const WAITING_ASKS: &str = "SELECT a.request_id, r.project_id, a.ticket_id, a.paths, a.released_at,
        r.resolution_attempts
   FROM vcs_governed_asks a JOIN vcs_requests r ON r.id = a.request_id
  WHERE r.status = 'escalated' AND r.settled_at IS NULL AND r.resolution_run_id IS NULL";

/// The paths the owner approved on `ticket`, while it is live.
async fn approved_on(
    pool: &SqlitePool,
    project_id: &str,
    ticket: i64,
) -> sqlx::Result<Vec<String>> {
    let live = crate::task_claims::store::list_live(pool, project_id, chrono::Utc::now()).await?;
    if !live.iter().any(|row| row.id == ticket) {
        return Ok(Vec::new());
    }
    Ok(
        crate::task_claims::approved_paths::of_project(pool, project_id)
            .await?
            .into_iter()
            .filter(|(id, _)| *id == ticket)
            .map(|(_, path)| path)
            .collect(),
    )
}

/// The paths approved for the conflict of queue row `request`. Empty when it has no approval
/// request or the lookup fails: no approval is never read as one.
pub(super) async fn approved_for(pool: &SqlitePool, request: i64) -> Vec<String> {
    let found: sqlx::Result<Vec<String>> = async {
        let ask: Option<(String, i64)> = sqlx::query_as(
            "SELECT r.project_id, a.ticket_id FROM vcs_governed_asks a
               JOIN vcs_requests r ON r.id = a.request_id WHERE a.request_id = ?",
        )
        .bind(request)
        .fetch_optional(pool)
        .await?;
        match ask {
            Some((project_id, ticket)) => approved_on(pool, &project_id, ticket).await,
            None => Ok(Vec::new()),
        }
    }
    .await;
    found.unwrap_or_else(|error| {
        tracing::warn!(vcs_request_id = request, %error, "resolver: could not read the approved paths");
        Vec::new()
    })
}

/// The approval tickets of the conflicts `run_id` resolves: they count as bound to that run.
pub async fn tickets_of_run(
    pool: &SqlitePool,
    run_id: i64,
    project_id: &str,
) -> sqlx::Result<Vec<i64>> {
    sqlx::query_scalar(
        "SELECT a.ticket_id FROM vcs_governed_asks a
           JOIN vcs_requests r ON r.id = a.request_id
          WHERE r.resolution_run_id = ? AND r.project_id = ?",
    )
    .bind(run_id)
    .bind(project_id)
    .fetch_all(pool)
    .await
}

/// Where the governed conflict of a queue row stands.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Standing {
    /// No approval request is in the way.
    Unasked,
    /// Waits for the owner; carries the files and how to approve them.
    NeedsApproval(String),
    /// Approved: the resolver is about to take it.
    Resumable,
}

/// The [`Standing`] of queue row `request`; `Unasked` when the lookup fails.
pub(crate) async fn standing(pool: &SqlitePool, request: i64) -> Standing {
    let found: sqlx::Result<Standing> = async {
        // Audited: both parts are literals; every value is bound.
        let sql = format!("{WAITING_ASKS} AND a.request_id = ?");
        let ask: Option<Ask> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(request)
            .fetch_optional(pool)
            .await?;
        let Some(ask) = ask else {
            return Ok(Standing::Unasked);
        };
        if ask.released_at.is_some() {
            return Ok(if ask.resolution_attempts == 0 {
                Standing::Resumable
            } else {
                Standing::Unasked
            });
        }
        if ask.resolution_attempts < super::MAX_RESOLUTION_ATTEMPTS {
            return Ok(Standing::Unasked);
        }
        Ok(if ask.all_approved(pool).await? {
            Standing::Resumable
        } else {
            Standing::NeedsApproval(how_to_grant(&ask.project_id, ask.ticket_id, &ask.paths()))
        })
    }
    .await;
    found.unwrap_or_else(|error| {
        tracing::warn!(vcs_request_id = request, %error, "resolver: could not read the approval request");
        Standing::Unasked
    })
}

/// Makes every fully approved conflict resolvable again: its attempts are reset and it leaves the
/// skip list. Once per approval request, so a resolver that then fails its attempts stays failed.
/// Fail-soft: a failure is the next pass's problem.
pub(super) async fn release(pool: &SqlitePool) {
    if let Err(error) = release_approved(pool).await {
        tracing::warn!(%error, "resolver: could not release the approved governance conflicts");
    }
}

async fn release_approved(pool: &SqlitePool) -> sqlx::Result<()> {
    // Audited: both parts are literals; every value is bound.
    let sql = format!("{WAITING_ASKS} AND a.released_at IS NULL AND r.resolution_attempts >= ?");
    let asks: Vec<Ask> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(super::MAX_RESOLUTION_ATTEMPTS)
        .fetch_all(pool)
        .await?;
    for ask in asks {
        if !ask.all_approved(pool).await? {
            continue;
        }
        let mut tx = crate::storage::begin_write(pool).await?;
        sqlx::query("UPDATE vcs_governed_asks SET released_at = ? WHERE request_id = ?")
            .bind(chrono::Utc::now().to_rfc3339())
            .bind(ask.request_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE vcs_requests SET resolution_attempts = 0
              WHERE id = ? AND status = 'escalated' AND resolution_run_id IS NULL",
        )
        .bind(ask.request_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        super::skips::clear(ask.request_id);
    }
    Ok(())
}

/// Opens or reuses the conflict's ticket and records the approval request. `None` when the
/// branches make no ticket key.
async fn record_ask(
    pool: &SqlitePool,
    candidate: &super::Candidate,
    source: &str,
    target: &str,
    paths: &[String],
) -> sqlx::Result<Option<i64>> {
    let now = chrono::Utc::now();
    let project_id = candidate.project_id.as_str();
    let ticket = crate::task_claims::machine::open_governed_ask(
        pool,
        project_id,
        source,
        target,
        candidate.id,
        paths,
        |ticket| how_to_grant(project_id, ticket, paths),
        now,
    )
    .await?;
    if let Some(ticket) = ticket {
        sqlx::query(
            "INSERT INTO vcs_governed_asks (request_id, ticket_id, paths, created_at)
             VALUES (?, ?, ?, ?)
             ON CONFLICT (request_id) DO UPDATE SET
                 ticket_id = excluded.ticket_id, paths = excluded.paths, released_at = NULL",
        )
        .bind(candidate.id)
        .bind(ticket)
        .bind(serde_json::json!(paths).to_string())
        .bind(now.to_rfc3339())
        .execute(pool)
        .await?;
    }
    Ok(ticket)
}

/// Gives the conflict to the owner without an agent attempt: asks for the approval on its ticket,
/// marks its attempts spent so the launcher and the retry release leave it alone, and says which
/// files are the reason. Returns `None`, like `skips::refuse_row`, so `launch_once` can return it.
pub(super) async fn escalate(
    pool: &SqlitePool,
    candidate: &super::Candidate,
    source: &str,
    target: &str,
    files: &[String],
) -> Option<i64> {
    let paths: Vec<String> = files
        .iter()
        .filter_map(|file| approvable_relative_path(file))
        .collect();
    let why = match record_ask(pool, candidate, source, target, &paths).await {
        Ok(Some(ticket)) => format!(
            "it conflicts in {}",
            how_to_grant(&candidate.project_id, ticket, &paths)
        ),
        Ok(None) => format!(
            "it conflicts in governance files ({}) and no approval ticket can be keyed for its branches; resolve by hand",
            paths.join(", ")
        ),
        Err(error) => {
            // The attempts are not spent: a later pass asks again.
            let why = format!(
                "it conflicts in governance files ({}) and the approval ticket could not be opened: {error}",
                paths.join(", ")
            );
            return super::skips::refuse_row(pool, candidate, &why).await;
        }
    };
    let spent = sqlx::query(
        "UPDATE vcs_requests SET resolution_attempts = ?
          WHERE id = ? AND status = 'escalated' AND resolution_attempts < ?",
    )
    .bind(super::MAX_RESOLUTION_ATTEMPTS)
    .bind(candidate.id)
    .bind(super::MAX_RESOLUTION_ATTEMPTS)
    .execute(pool)
    .await;
    if let Err(error) = spent {
        tracing::warn!(vcs_request_id = candidate.id, %error, "resolver: could not mark a governance conflict as given up");
    }
    super::skips::refuse_row(pool, candidate, &why).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATH: &str = "nucleos.tests.yaml";

    #[test]
    fn only_governance_files_are_picked_out() {
        let conflicted = [
            "core/src/main.rs".to_owned(),
            "nucleos.tests.yaml".to_owned(),
            ".claude/skills/x/SKILL.md".to_owned(),
        ];
        assert_eq!(
            governed(&conflicted),
            vec!["nucleos.tests.yaml", ".claude/skills/x/SKILL.md"]
        );
        assert!(governed(&["src/a.rs".to_owned()]).is_empty());
        assert!(governed(&[]).is_empty());
    }

    #[test]
    fn the_prompt_names_the_files_it_cannot_edit() {
        let facts = super::super::prompt::Facts {
            conflicted: vec!["src/a.rs".to_owned(), PATH.to_owned()],
            ..Default::default()
        };
        let text = super::super::prompt::resolution_prompt("feat/x", "master", &facts, None);
        assert!(text.contains("CANNOT edit"), "{text}");
        assert!(text.contains(PATH), "{text}");
        let approved = super::super::prompt::Facts {
            approved: vec![PATH.to_owned()],
            ..facts
        };
        let text = super::super::prompt::resolution_prompt("feat/x", "master", &approved, None);
        assert!(!text.contains("CANNOT edit"), "{text}");
        assert!(text.contains("the owner approved"), "{text}");
        let plain = super::super::prompt::Facts {
            conflicted: vec!["src/a.rs".to_owned()],
            ..Default::default()
        };
        let text = super::super::prompt::resolution_prompt("feat/x", "master", &plain, None);
        assert!(!text.contains("CANNOT edit"), "{text}");
    }

    /// An escalated merge of `feat/gov` that the launcher has just found governed.
    async fn escalated_gov_merge(pool: &SqlitePool) -> i64 {
        let repo = crate::execution::vcs::ResolvedRepo::synthetic("proj", "C:/repo", "proj");
        let op = crate::execution::vcs::Op::Merge {
            source: "feat/gov".into(),
            target: "master".into(),
        };
        let id =
            crate::execution::vcs::submit(pool, &repo, &op, crate::execution::vcs::Origin::Shell)
                .await
                .expect("admit the merge");
        sqlx::query("UPDATE vcs_requests SET status = 'escalated' WHERE id = ?")
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        let candidate = super::super::Candidate {
            id,
            op: "merge".to_owned(),
            args: String::new(),
            project_id: "proj".to_owned(),
            project_root: "C:/repo".to_owned(),
            output_tail: None,
            resolution_attempts: 0,
        };
        let started = escalate(pool, &candidate, "feat/gov", "master", &[PATH.to_owned()]).await;
        assert_eq!(started, None);
        id
    }

    async fn attempts(pool: &SqlitePool, id: i64) -> i64 {
        sqlx::query_scalar("SELECT resolution_attempts FROM vcs_requests WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn ticket_of(pool: &SqlitePool, id: i64) -> i64 {
        sqlx::query_scalar("SELECT ticket_id FROM vcs_governed_asks WHERE request_id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_governance_conflict_opens_a_ticket_asking_for_approval() {
        let pool = crate::testdb::fresh_pool().await;
        let id = escalated_gov_merge(&pool).await;

        assert_eq!(
            attempts(&pool, id).await,
            super::super::MAX_RESOLUTION_ATTEMPTS
        );
        assert!(super::super::skips::active().contains(&id));
        let ticket = ticket_of(&pool, id).await;
        let live = crate::task_claims::store::list_live(&pool, "proj", chrono::Utc::now())
            .await
            .unwrap();
        assert!(live.iter().any(|row| row.id == ticket));
        let asked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM task_claim_reports WHERE task_id = ?
                AND detail LIKE '%nucleos.tests.yaml%/approve-paths%'",
        )
        .bind(ticket)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(asked, 1);
        let told: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM feed WHERE kind = 'vcs_resolution_skipped' AND summary LIKE '%approve-paths%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(told, 1);
    }

    #[tokio::test]
    async fn an_approval_makes_the_row_resolvable_once() {
        let pool = crate::testdb::fresh_pool().await;
        let id = escalated_gov_merge(&pool).await;
        let ticket = ticket_of(&pool, id).await;

        release(&pool).await;
        assert_eq!(
            attempts(&pool, id).await,
            super::super::MAX_RESOLUTION_ATTEMPTS
        );
        assert!(matches!(
            standing(&pool, id).await,
            Standing::NeedsApproval(_)
        ));

        assert!(
            crate::task_claims::approved_paths::replace(
                &pool,
                "proj",
                ticket,
                &[PATH.to_owned()],
                chrono::Utc::now(),
            )
            .await
            .unwrap()
        );
        release(&pool).await;

        assert_eq!(attempts(&pool, id).await, 0);
        assert_eq!(standing(&pool, id).await, Standing::Resumable);
        let next = super::super::next_conflict_except(&pool, &super::super::skips::active())
            .await
            .unwrap()
            .expect("the approved row is picked again");
        assert_eq!(next.id, id);
        assert!(is_approved(PATH, &approved_for(&pool, id).await));

        // A resolver that then spends its attempts is not handed the row again.
        sqlx::query("UPDATE vcs_requests SET resolution_attempts = ? WHERE id = ?")
            .bind(super::super::MAX_RESOLUTION_ATTEMPTS)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        release(&pool).await;
        assert_eq!(
            attempts(&pool, id).await,
            super::super::MAX_RESOLUTION_ATTEMPTS
        );
    }
}
