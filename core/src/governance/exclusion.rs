//! Two jobs somebody asked not to run at the same time.
//!
//! Separate from `concurrency.rs`: a slot is arithmetic held by a primary key, while an exclusion is
//! a decision with an author, an approval and a revocation.
//!
//! **Asking writes no rule.** Drawing an exclusion mints a proposal and nothing else; the row in
//! `fleet_exclusions` appears only when that proposal is approved, so no edge takes effect without
//! passing through governance.
//!
//! The pair is ordered on the way in and never at read time. The order is also the tie-break, so
//! both jobs parked on each other is a state this feature cannot reach.

use sqlx::SqlitePool;

/// The two jobs, ordered, or `None` when they are the same job.
///
/// `None` for the same job: a job excluded from itself would block forever, and the unique index
/// would store it. The refusal lives here, at the one door every write goes through.
pub fn pair(a: i64, b: i64) -> Option<(i64, i64)> {
    if a == b {
        return None;
    }
    Some(if a < b { (a, b) } else { (b, a) })
}

/// Why an exclusion could not be asked for.
#[derive(Debug)]
pub enum ProposeError {
    /// Both ids name the same job.
    SameJob,
    /// One of the two ids names no job.
    UnknownJob(i64),
    /// The two jobs belong to different projects.
    DifferentProjects,
    /// This pair already has a request waiting for a decision.
    AlreadyAsked,
    /// This pair already has a rule in force.
    AlreadyExcluded,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for ProposeError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

/// The key a request carries so a second request for the same pair can be recognised.
///
/// A field of its own, because matching `job_low`/`job_high` in the stored JSON would depend on
/// `serde_json`'s key order. It gives the LIKE on `tool_input` something stable to find.
fn pair_key(low: i64, high: i64) -> String {
    format!("{low}:{high}")
}

/// Asks that two jobs not run at the same time. Writes a proposal, and no rule.
///
/// The project is read from the jobs, never supplied; both jobs must be in the same project because
/// what is serialised is a project's slots.
pub async fn propose(
    pool: &SqlitePool,
    job_a: i64,
    job_b: i64,
    paths: &[String],
) -> Result<i64, ProposeError> {
    let (low, high) = pair(job_a, job_b).ok_or(ProposeError::SameJob)?;

    let project_low = project_of(pool, low)
        .await?
        .ok_or(ProposeError::UnknownJob(low))?;
    let project_high = project_of(pool, high)
        .await?
        .ok_or(ProposeError::UnknownJob(high))?;
    if project_low != project_high {
        return Err(ProposeError::DifferentProjects);
    }

    if live_rule_for(pool, low, high).await?.is_some() {
        return Err(ProposeError::AlreadyExcluded);
    }

    let tool_input = serde_json::json!({
        "pair": pair_key(low, high),
        "job_low": low,
        "job_high": high,
        "paths": paths,
    })
    .to_string();
    let reasoning = match paths {
        [] => format!("jobs {low} and {high} are not to run at the same time"),
        [only] => format!("jobs {low} and {high} both touch {only}"),
        _ => format!(
            "jobs {low} and {high} both touch {} files, including {}",
            paths.len(),
            paths[0]
        ),
    };

    let now = chrono::Utc::now().to_rfc3339();
    let mut transaction = pool.begin().await?;
    // The "already asked" check is part of the INSERT, not a prior read: a separate read lets two
    // concurrent requests both see "nothing pending" and mint two proposals. One statement takes
    // SQLite's write lock before evaluating `NOT EXISTS`. No unique index can do this because
    // `proposals` is shared by every kind and the pair lives inside `tool_input`.
    let proposal_id: Option<i64> = sqlx::query_scalar(
        "INSERT INTO proposals
         (kind, status, run_id, session_id, project_id, tool_name, reasoning, tool_input, created_at, decided_at)
         SELECT 'fleet-exclusion', 'pending', NULL, NULL, ?, NULL, ?, ?, ?, NULL
          WHERE NOT EXISTS (SELECT 1 FROM proposals
                             WHERE kind = 'fleet-exclusion' AND status = 'pending'
                               AND tool_input LIKE ?)
         RETURNING id",
    )
    .bind(&project_low)
    .bind(reasoning)
    .bind(tool_input)
    .bind(&now)
    .bind(format!("%\"pair\":\"{}\"%", pair_key(low, high)))
    .fetch_optional(&mut *transaction)
    .await?;
    let Some(proposal_id) = proposal_id else {
        return Err(ProposeError::AlreadyAsked);
    };

    sqlx::query(
        "INSERT INTO proposal_events (proposal_id, from_status, to_status, note, at)
         VALUES (?, NULL, 'pending', 'created', ?)",
    )
    .bind(proposal_id)
    .bind(&now)
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;
    // After the commit, so a woken reader finds the row.
    nucleos_base::wake::bump(nucleos_base::wake::Topic::Proposals);
    Ok(proposal_id)
}

async fn project_of(pool: &SqlitePool, job_id: i64) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT project_id FROM jobs WHERE id = ?")
        .bind(job_id)
        .fetch_optional(pool)
        .await
}

/// The rule in force for this pair, if there is one.
pub async fn live_rule_for(pool: &SqlitePool, low: i64, high: i64) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar(
        "SELECT id FROM fleet_exclusions
          WHERE job_low = ? AND job_high = ? AND revoked_at IS NULL
          LIMIT 1",
    )
    .bind(low)
    .bind(high)
    .fetch_optional(pool)
    .await
}

/// The partner keeping this job waiting, if there is one.
///
/// **The two sides wait on different things; that is the whole deadlock argument.**
///
/// - The HIGH side waits while the low one holds a slot, i.e. for as long as it is live.
/// - The LOW side waits only while the high one has a node in flight (`running` or
///   `awaiting_approval`), never for its slot.
///
/// The low side must look at the high one's nodes, or the rule would hold in one start order only.
/// It must not wait on the slot: a live job holds its slot for its whole life, so two slot-waits
/// would park both forever. A node in flight ends by itself and the high side cannot start another
/// while the low side is live, so at least one of any two excluded jobs is always free to run. A
/// tie-break decided at read time could park both if two reads disagreed.
pub async fn blocking_partner(pool: &SqlitePool, job_id: i64) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar(
        "SELECT fleet_exclusions.job_low
           FROM fleet_exclusions
           JOIN project_slots
             ON project_slots.owner_kind = 'job'
            AND project_slots.owner_id = fleet_exclusions.job_low
          WHERE fleet_exclusions.job_high = ? AND fleet_exclusions.revoked_at IS NULL
         UNION ALL
         SELECT fleet_exclusions.job_high
           FROM fleet_exclusions
          WHERE fleet_exclusions.job_low = ? AND fleet_exclusions.revoked_at IS NULL
            AND EXISTS (SELECT 1 FROM runs
                         WHERE runs.job_id = fleet_exclusions.job_high
                           AND runs.status IN ('running','awaiting_approval'))
          LIMIT 1",
    )
    .bind(job_id)
    .bind(job_id)
    .fetch_optional(pool)
    .await
}

/// One rule in force, as the canvas draws it.
#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize)]
pub struct Exclusion {
    pub id: i64,
    pub project_id: String,
    pub job_low: i64,
    pub job_high: i64,
    /// The request that authorised it, so the screen can show who agreed and when.
    pub proposal_id: i64,
    pub paths: Option<String>,
    pub created_at: String,
}

/// The rules in force, newest first.
///
/// Two whole statements because sqlx only trusts `&'static str`. The columns are written twice; the
/// test below reads both back, so a column added to only one fails.
pub async fn live(pool: &SqlitePool, project_id: Option<&str>) -> sqlx::Result<Vec<Exclusion>> {
    match project_id {
        Some(project_id) => {
            sqlx::query_as::<_, Exclusion>(
                "SELECT id, project_id, job_low, job_high, proposal_id, paths, created_at
                 FROM fleet_exclusions
                 WHERE revoked_at IS NULL AND project_id = ?
                 ORDER BY id DESC",
            )
            .bind(project_id)
            .fetch_all(pool)
            .await
        }
        None => {
            sqlx::query_as::<_, Exclusion>(
                "SELECT id, project_id, job_low, job_high, proposal_id, paths, created_at
                 FROM fleet_exclusions
                 WHERE revoked_at IS NULL
                 ORDER BY id DESC",
            )
            .fetch_all(pool)
            .await
        }
    }
}

/// The requests still waiting on a person, oldest first.
///
/// Separate from `/proposals`: `list_pending` serves `action-approval` alone, whose approvals resume
/// a paused run, and this decision resumes nothing. Oldest first, as a queue worked front to back.
pub async fn pending_requests(pool: &SqlitePool) -> sqlx::Result<Vec<crate::proposals::Proposal>> {
    sqlx::query_as::<_, crate::proposals::Proposal>(sqlx::AssertSqlSafe(format!(
        // Each job's task rides along (prompt opening or rule name) so a person can decide.
        "SELECT p.id, p.kind, p.status, p.run_id, p.session_id, p.project_id, p.tool_name,
                p.reasoning, p.tool_input, p.read_from, p.created_at, p.decided_at,
                NULL AS job_id, NULL AS run_stage, NULL AS item_ordinal, NULL AS item_description,
                COALESCE(substr(lo.prompt, 1, 300), lo.rule_name) AS job_low_task,
                COALESCE(substr(hi.prompt, 1, 300), hi.rule_name) AS job_high_task
         FROM proposals p
         LEFT JOIN jobs lo ON lo.id = json_extract(p.tool_input, '$.job_low')
         LEFT JOIN jobs hi ON hi.id = json_extract(p.tool_input, '$.job_high')
         WHERE {PENDING_REQUEST_WHERE}
         ORDER BY p.id ASC"
    )))
    .fetch_all(pool)
    .await
}

/// What makes a proposal an exclusion request still waiting; shared with `count_pending_requests`.
const PENDING_REQUEST_WHERE: &str = "p.status = 'pending' AND p.kind = 'fleet-exclusion'";

/// How many exclusion requests are waiting — the badge's number. The list's joins are LEFT onto
/// `jobs` by primary key, so they neither filter nor multiply rows and are left out here.
pub async fn count_pending_requests(pool: &SqlitePool) -> sqlx::Result<usize> {
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM proposals p WHERE {PENDING_REQUEST_WHERE}"
    )))
    .fetch_one(pool)
    .await?;
    Ok(count as usize)
}

/// Lifts a rule, keeping it readable.
///
/// Revoked, not deleted: the decision stays legible, and the partial unique index lets the same
/// pair be asked about again.
pub async fn revoke(pool: &SqlitePool, id: i64) -> sqlx::Result<bool> {
    let now = chrono::Utc::now().to_rfc3339();
    let lifted = sqlx::query(
        "UPDATE fleet_exclusions SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL",
    )
    .bind(&now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(lifted.rows_affected() == 1)
}

/// Why a decision on an exclusion request could not be taken.
#[derive(Debug)]
pub enum DecisionError {
    NotFound,
    NotPending,
    /// The request carries no usable pair — nothing this daemon writes looks like that.
    Malformed,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for DecisionError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

/// What approving a request turned out to mean.
#[derive(Debug, PartialEq, Eq)]
pub enum Approved {
    /// The rule is in force, under this id.
    Written(i64),
    /// One of the two jobs had already ended, so the request was closed with a note instead.
    ///
    /// Not an error: a rule about two jobs that will never run again would only sit in the table.
    Stale,
}

/// Approving writes the rule.
///
/// The pair comes from the proposal's own `tool_input`, so what is written is what the approver saw.
pub async fn approve(pool: &SqlitePool, proposal_id: i64) -> Result<Approved, DecisionError> {
    let proposal = crate::proposals::get(pool, proposal_id)
        .await?
        .ok_or(DecisionError::NotFound)?;
    if proposal.kind != "fleet-exclusion" || proposal.status != "pending" {
        return Err(DecisionError::NotPending);
    }
    let (low, high, paths) = requested_pair(&proposal).ok_or(DecisionError::Malformed)?;
    let project_id = proposal
        .project_id
        .clone()
        .ok_or(DecisionError::Malformed)?;

    let now = chrono::Utc::now().to_rfc3339();

    // An ended job never holds a slot again, so a rule naming one could park nothing; dismiss instead.
    if !is_live(pool, low).await? || !is_live(pool, high).await? {
        if !crate::proposals::transition(
            pool,
            proposal_id,
            "dismissed",
            "the jobs it named have ended",
        )
        .await?
        {
            return Err(DecisionError::NotPending);
        }
        return Ok(Approved::Stale);
    }

    // Already in force is not a collision: `propose` refuses a second pending request, so the rule
    // arrived by another path; approving changes nothing and says so.
    if let Some(existing) = live_rule_for(pool, low, high).await? {
        if !crate::proposals::transition(
            pool,
            proposal_id,
            "approved",
            "this pair was already excluded",
        )
        .await?
        {
            return Err(DecisionError::NotPending);
        }
        return Ok(Approved::Written(existing));
    }

    let mut transaction = pool.begin().await?;
    let exclusion_id: i64 = sqlx::query_scalar(
        "INSERT INTO fleet_exclusions
             (project_id, job_low, job_high, proposal_id, paths, created_at)
         VALUES (?, ?, ?, ?, ?, ?)
         RETURNING id",
    )
    .bind(&project_id)
    .bind(low)
    .bind(high)
    .bind(proposal_id)
    .bind(paths)
    .bind(&now)
    .fetch_one(&mut *transaction)
    .await?;

    // One transaction: the rule and its authorising decision must land together.
    if !crate::proposals::transition_in_transaction(
        &mut transaction,
        proposal_id,
        "approved",
        "approved by user",
        &now,
    )
    .await?
    {
        return Err(DecisionError::NotPending);
    }
    transaction.commit().await?;
    Ok(Approved::Written(exclusion_id))
}

/// Refusing writes nothing at all.
///
/// Unlike `reject_proposal`, no run is discarded: an exclusion pauses no run and holds no worktree.
pub async fn reject(pool: &SqlitePool, proposal_id: i64) -> Result<(), DecisionError> {
    let proposal = crate::proposals::get(pool, proposal_id)
        .await?
        .ok_or(DecisionError::NotFound)?;
    if proposal.kind != "fleet-exclusion" || proposal.status != "pending" {
        return Err(DecisionError::NotPending);
    }
    // Compare-and-set, so a refusal that lost the race to an approval is reported.
    if !crate::proposals::transition(pool, proposal_id, "rejected", "rejected by user").await? {
        return Err(DecisionError::NotPending);
    }
    Ok(())
}

/// The pair a request names, as `(low, high, paths)`.
fn requested_pair(proposal: &crate::proposals::Proposal) -> Option<(i64, i64, Option<String>)> {
    let input: serde_json::Value = proposal
        .tool_input
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())?;
    let low = input.get("job_low")?.as_i64()?;
    let high = input.get("job_high")?.as_i64()?;
    // Normalised again, not trusted: the row's index depends on the order.
    let (low, high) = pair(low, high)?;
    let paths = input
        .get("paths")
        .filter(|paths| paths.as_array().is_some_and(|list| !list.is_empty()))
        .map(std::string::ToString::to_string);
    Some((low, high, paths))
}

/// Whether a job is still one that could hold a slot.
async fn is_live(pool: &SqlitePool, job_id: i64) -> sqlx::Result<bool> {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM jobs WHERE id = ?")
        .bind(job_id)
        .fetch_optional(pool)
        .await?;
    Ok(
        status
            .is_some_and(|status| crate::execution::job::LIVE_STATUSES.contains(&status.as_str())),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_pool() -> SqlitePool {
        crate::testdb::fresh_pool().await
    }

    async fn add_job(pool: &SqlitePool, project_id: &str) -> i64 {
        sqlx::query(
            "INSERT INTO jobs (project_id, project_root, status, max_items, created_at)
             VALUES (?, ?, 'running', 5, '2026-08-15T00:00:00Z')",
        )
        .bind(project_id)
        .bind(format!("C:/projects/{project_id}"))
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    /// Drawn either way round, it is one rule: the relation is symmetric, the storage is not.
    #[test]
    fn the_pair_is_the_same_pair_drawn_either_way() {
        assert_eq!(pair(41, 42), Some((41, 42)));
        assert_eq!(pair(42, 41), Some((41, 42)));
        assert_eq!(pair(41, 42), pair(42, 41));
    }

    /// A job does not exclude itself; the table would accept `job_low = job_high` and park it forever.
    #[test]
    fn a_job_is_not_excluded_from_itself() {
        assert_eq!(pair(7, 7), None);
    }

    /// Asking for an exclusion wakes the proposals topic.
    ///
    /// The wake bus is process-global, so the assertion is `>= 1`, never an exact delta.
    #[tokio::test]
    async fn wake_signal_exclusion_propose_bumps_proposals() {
        let pool = test_pool().await;
        let low = add_job(&pool, "alpha").await;
        let high = add_job(&pool, "alpha").await;
        let rx = nucleos_base::wake::subscribe(nucleos_base::wake::Topic::Proposals);
        let before = *rx.borrow();

        propose(&pool, low, high, &[]).await.unwrap();

        assert!(rx.borrow().wrapping_sub(before) >= 1);
    }

    /// Asking writes a request and NOT a rule; the table stays empty until somebody answers.
    #[tokio::test]
    async fn asking_mints_a_proposal_and_writes_no_rule() {
        let pool = test_pool().await;
        let low = add_job(&pool, "alpha").await;
        let high = add_job(&pool, "alpha").await;

        let proposal_id = propose(&pool, high, low, &[]).await.unwrap();

        let (kind, status, project_id, run_id): (String, String, Option<String>, Option<i64>) =
            sqlx::query_as("SELECT kind, status, project_id, run_id FROM proposals WHERE id = ?")
                .bind(proposal_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(kind, "fleet-exclusion");
        assert_eq!(status, "pending");
        assert_eq!(project_id.as_deref(), Some("alpha"));
        assert_eq!(run_id, None, "an exclusion is about jobs, not about a run");

        let rules: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fleet_exclusions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rules, 0, "asking must write no rule");
    }

    /// The same edge drawn twice is one question; two would hit `one_live_exclusion_per_pair` on approval.
    #[tokio::test]
    async fn a_pair_already_asked_about_is_refused() {
        let pool = test_pool().await;
        let low = add_job(&pool, "alpha").await;
        let high = add_job(&pool, "alpha").await;

        propose(&pool, low, high, &[]).await.unwrap();
        // Backwards, to prove the check is on the pair and not on the argument order.
        let second = propose(&pool, high, low, &[]).await;

        assert!(
            matches!(second, Err(ProposeError::AlreadyAsked)),
            "{second:?}"
        );
    }

    /// The same edge drawn twice AT ONCE is still one request: the check is part of the write.
    #[tokio::test]
    async fn the_same_pair_asked_for_twice_at_once_is_one_request() {
        let pool = crate::testdb::fresh_shared_pool().await;
        let low = add_job(&pool, "alpha").await;
        let high = add_job(&pool, "alpha").await;

        let handles: Vec<_> = (0..8)
            .map(|n| {
                let pool = pool.clone();
                tokio::spawn(async move {
                    if n % 2 == 0 {
                        propose(&pool, low, high, &[]).await
                    } else {
                        propose(&pool, high, low, &[]).await
                    }
                })
            })
            .collect();
        let mut results = Vec::new();
        for handle in handles {
            results.push(handle.await.unwrap());
        }

        let minted = results.iter().filter(|result| result.is_ok()).count();
        assert_eq!(minted, 1, "{results:?}");
        assert!(
            results
                .iter()
                .all(|result| matches!(result, Ok(_) | Err(ProposeError::AlreadyAsked))),
            "{results:?}"
        );
        let pending: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM proposals WHERE kind = 'fleet-exclusion' AND status = 'pending'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(pending, 1);
    }

    /// Two jobs of different projects share no slots, so there is nothing to serialise.
    #[tokio::test]
    async fn two_jobs_of_different_projects_cannot_be_excluded() {
        let pool = test_pool().await;
        let alpha = add_job(&pool, "alpha").await;
        let beta = add_job(&pool, "beta").await;

        let asked = propose(&pool, alpha, beta, &[]).await;

        assert!(
            matches!(asked, Err(ProposeError::DifferentProjects)),
            "{asked:?}"
        );
    }

    #[tokio::test]
    async fn a_job_that_does_not_exist_is_named_in_the_refusal() {
        let pool = test_pool().await;
        let job = add_job(&pool, "alpha").await;

        let asked = propose(&pool, job, 404, &[]).await;

        assert!(
            matches!(asked, Err(ProposeError::UnknownJob(404))),
            "{asked:?}"
        );
    }

    #[tokio::test]
    async fn asking_about_the_same_job_twice_is_refused() {
        let pool = test_pool().await;
        let job = add_job(&pool, "alpha").await;

        let asked = propose(&pool, job, job, &[]).await;

        assert!(matches!(asked, Err(ProposeError::SameJob)), "{asked:?}");
    }

    /// Approving is what writes the rule, and it writes the pair the PROPOSAL named.
    #[tokio::test]
    async fn approving_writes_the_rule_and_the_decision_together() {
        let pool = test_pool().await;
        let low = add_job(&pool, "alpha").await;
        let high = add_job(&pool, "alpha").await;
        let proposal_id = propose(&pool, high, low, &["src/shared.rs".to_owned()])
            .await
            .unwrap();

        let approved = approve(&pool, proposal_id).await.unwrap();

        let Approved::Written(exclusion_id) = approved else {
            panic!("two live jobs must yield a rule, got {approved:?}");
        };
        let (project_id, stored_low, stored_high, stored_proposal, paths, revoked): (
            String,
            i64,
            i64,
            i64,
            Option<String>,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT project_id, job_low, job_high, proposal_id, paths, revoked_at
             FROM fleet_exclusions WHERE id = ?",
        )
        .bind(exclusion_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(project_id, "alpha");
        assert_eq!((stored_low, stored_high), (low, high));
        assert_eq!(stored_proposal, proposal_id);
        assert!(paths.unwrap().contains("src/shared.rs"));
        assert_eq!(revoked, None);

        let status: String = sqlx::query_scalar("SELECT status FROM proposals WHERE id = ?")
            .bind(proposal_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "approved");
    }

    /// Refusing leaves the table exactly as it found it.
    #[tokio::test]
    async fn rejecting_writes_nothing() {
        let pool = test_pool().await;
        let low = add_job(&pool, "alpha").await;
        let high = add_job(&pool, "alpha").await;
        let proposal_id = propose(&pool, low, high, &[]).await.unwrap();

        reject(&pool, proposal_id).await.unwrap();

        let rules: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fleet_exclusions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rules, 0);
        let status: String = sqlx::query_scalar("SELECT status FROM proposals WHERE id = ?")
            .bind(proposal_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "rejected");

        // And a second decision on it is reported, not silently accepted.
        assert!(matches!(
            reject(&pool, proposal_id).await,
            Err(DecisionError::NotPending)
        ));
    }

    /// A request outlives the jobs it was about; approving it then writes no rule and closes it with a note.
    #[tokio::test]
    async fn approving_a_request_whose_job_has_ended_closes_it_with_a_note() {
        let pool = test_pool().await;
        let low = add_job(&pool, "alpha").await;
        let high = add_job(&pool, "alpha").await;
        let proposal_id = propose(&pool, low, high, &[]).await.unwrap();
        sqlx::query("UPDATE jobs SET status = 'completed' WHERE id = ?")
            .bind(high)
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(approve(&pool, proposal_id).await.unwrap(), Approved::Stale);

        let rules: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fleet_exclusions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rules, 0);
        let (status, note): (String, Option<String>) = sqlx::query_as(
            "SELECT proposals.status, proposal_events.note
               FROM proposals
               JOIN proposal_events ON proposal_events.proposal_id = proposals.id
              WHERE proposals.id = ? AND proposal_events.to_status = 'dismissed'",
        )
        .bind(proposal_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "dismissed");
        assert_eq!(note.as_deref(), Some("the jobs it named have ended"));
    }

    /// The listing carries every column the canvas draws, and a revoked rule leaves it.
    ///
    /// Both query spellings are read back, since the column list is written out twice.
    #[tokio::test]
    async fn the_listing_shows_live_rules_and_forgets_revoked_ones() {
        let pool = test_pool().await;
        let low = add_job(&pool, "alpha").await;
        let high = add_job(&pool, "alpha").await;
        let proposal_id = propose(&pool, low, high, &["src/shared.rs".to_owned()])
            .await
            .unwrap();
        let Approved::Written(exclusion_id) = approve(&pool, proposal_id).await.unwrap() else {
            panic!("two live jobs must yield a rule");
        };

        for listed in [
            live(&pool, None).await.unwrap(),
            live(&pool, Some("alpha")).await.unwrap(),
        ] {
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].id, exclusion_id);
            assert_eq!(listed[0].project_id, "alpha");
            assert_eq!((listed[0].job_low, listed[0].job_high), (low, high));
            assert_eq!(listed[0].proposal_id, proposal_id);
            assert!(listed[0].paths.as_deref().unwrap().contains("shared.rs"));
        }
        assert!(live(&pool, Some("beta")).await.unwrap().is_empty());

        assert!(revoke(&pool, exclusion_id).await.unwrap());
        assert!(live(&pool, None).await.unwrap().is_empty());
        // Lifting an already-lifted rule is reported, not silently accepted.
        assert!(!revoke(&pool, exclusion_id).await.unwrap());

        // The pair can be asked about again, which is what the partial index is for.
        propose(&pool, low, high, &[]).await.unwrap();
    }

    /// The queue holds a request until it is decided, and only ever holds this kind.
    ///
    /// The kind filter matters: these proposals share a table with the ones a paused run waits on.
    #[tokio::test]
    async fn the_queue_holds_undecided_requests_and_nothing_else() {
        let pool = test_pool().await;
        let low = add_job(&pool, "alpha").await;
        let high = add_job(&pool, "alpha").await;
        crate::proposals::create_contact_merge(&pool, 1, 2, "not this one")
            .await
            .unwrap();
        let proposal_id = propose(&pool, low, high, &[]).await.unwrap();

        let waiting = pending_requests(&pool).await.unwrap();
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].id, proposal_id);
        assert_eq!(waiting[0].kind, "fleet-exclusion");

        reject(&pool, proposal_id).await.unwrap();
        assert!(pending_requests(&pool).await.unwrap().is_empty());
    }

    /// A request names each job by what it is doing, so "jobs 4 and 9" can be decided on.
    #[tokio::test]
    async fn a_request_says_what_each_job_is_doing() {
        let pool = test_pool().await;
        let low = add_job(&pool, "alpha").await;
        let high = add_job(&pool, "alpha").await;
        sqlx::query("UPDATE jobs SET prompt = 'Rewrite the docs' WHERE id = ?")
            .bind(low)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE jobs SET rule_name = 'nightly-deps' WHERE id = ?")
            .bind(high)
            .execute(&pool)
            .await
            .unwrap();
        propose(&pool, low, high, &[]).await.unwrap();

        let waiting = pending_requests(&pool).await.unwrap();
        assert_eq!(waiting[0].job_low_task.as_deref(), Some("Rewrite the docs"));
        assert_eq!(waiting[0].job_high_task.as_deref(), Some("nightly-deps"));
    }

    /// The two decisions refuse anything that is not a pending exclusion, by kind and by status.
    #[tokio::test]
    async fn a_proposal_of_another_kind_is_not_decided_here() {
        let pool = test_pool().await;
        let proposal_id = crate::proposals::create_contact_merge(&pool, 1, 2, "test")
            .await
            .unwrap();

        assert!(matches!(
            approve(&pool, proposal_id).await,
            Err(DecisionError::NotPending)
        ));
        assert!(matches!(
            reject(&pool, proposal_id).await,
            Err(DecisionError::NotPending)
        ));
        assert!(matches!(
            approve(&pool, 404).await,
            Err(DecisionError::NotFound)
        ));
    }

    #[tokio::test]
    async fn the_exclusion_count_matches_the_pending_list() {
        let pool = test_pool().await;
        for (kind, status) in [
            ("fleet-exclusion", "pending"),
            ("fleet-exclusion", "pending"),
            ("fleet-exclusion", "approved"),
            ("action-approval", "pending"),
        ] {
            sqlx::query(
                "INSERT INTO proposals (kind, status, tool_name, reasoning, tool_input, created_at)
                 VALUES (?, ?, 't', 'r', '{\"job_low\":1,\"job_high\":2}', ?)",
            )
            .bind(kind)
            .bind(status)
            .bind("2026-08-15T00:00:00Z")
            .execute(&pool)
            .await
            .unwrap();
        }
        let listed = pending_requests(&pool).await.unwrap().len();
        assert_eq!(listed, 2);
        assert_eq!(count_pending_requests(&pool).await.unwrap(), listed);
    }
}
