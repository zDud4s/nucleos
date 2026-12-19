//! Ticket summaries, settlement, dismissal, ownership decisions, and waits.

use super::*;

/// What `wait_for` hands back: either the row's outcome, if the wait caught it before the deadline,
/// or its current in-flight status if not. `status` is the raw column string, so any status a row
/// holds round-trips.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ticket {
    pub id: i64,
    pub status: String,
    pub result_sha: Option<String>,
    pub failure_reason: Option<String>,
}
/// A ticket plus the resolver's bookkeeping of the request, as `GET /vcs/requests/{id}` answers.
/// The ticket's own fields stay at the top level, so a reader of `Ticket` reads this unchanged.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TicketDetail {
    #[serde(flatten)]
    pub ticket: Ticket,
    pub resolution_run_id: Option<i64>,
    pub resolution_attempts: i64,
}

/// `ticket` with the resolution run and attempt count of request `id`. A request that vanished
/// reads as no run and no attempts.
pub async fn ticket_detail(
    pool: &sqlx::SqlitePool,
    id: i64,
    ticket: Ticket,
) -> sqlx::Result<TicketDetail> {
    let row: Option<(Option<i64>, i64)> = sqlx::query_as(
        "SELECT resolution_run_id, resolution_attempts FROM vcs_requests WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let (resolution_run_id, resolution_attempts) = row.unwrap_or((None, 0));
    Ok(TicketDetail {
        ticket,
        resolution_run_id,
        resolution_attempts,
    })
}
/// One row as a queue listing shows it: what was asked, for which repository, by whom, and where it
/// got to. `op` is the column verbatim (not a parsed `Op`) so one unparseable row cannot fail the
/// whole listing; `FromRow` rather than a tuple so a column swap cannot compile.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct RequestSummary {
    pub id: i64,
    pub op: String,
    pub project_id: String,
    /// What the queue locked on for this row, and therefore what the listing is grouped by.
    pub repo_key: String,
    pub origin: String,
    pub status: String,
    pub created_at: String,
    /// What a person needs to decide on a row, filled only by `waiting_on_a_person`.
    #[sqlx(default)]
    pub source: Option<String>,
    #[sqlx(default)]
    pub target: Option<String>,
    /// Git's own output, where a conflict names its files.
    #[sqlx(default)]
    pub output_tail: Option<String>,
    #[sqlx(default)]
    pub failure_reason: Option<String>,
    /// The run minted to resolve this conflict, and where that run got to.
    #[sqlx(default)]
    pub resolution_run_id: Option<i64>,
    /// How many resolution runs this conflict has been given (`MAX_RESOLUTION_ATTEMPTS` caps it).
    #[sqlx(default)]
    #[serde(default)]
    pub resolution_attempts: i64,
    #[sqlx(default)]
    pub resolution_status: Option<String>,
    /// The resolution run's gate. `completed` says the agent stopped, not that the gate passed, and
    /// `resolver::land_finished` hands a resolution to the queue only on no gate or `passed`.
    #[sqlx(default)]
    pub resolution_gate_status: Option<String>,
    /// The resolution run's worktree was removed, which `land_finished` never reads again, so a
    /// finished resolution in this state is never landed.
    #[sqlx(default)]
    #[serde(default)]
    pub resolution_worktree_gone: bool,
    /// This merge was itself a resolution's landing, so no agent will be minted for it.
    #[sqlx(default)]
    #[serde(default)]
    pub from_resolution: bool,
}
/// How many rows a listing returns at most (nothing prunes `vcs_requests`; this only bounds one response).
pub(super) const LIST_LIMIT: i64 = 200;
/// Newest first, optionally narrowed to one repository. The narrowing is by the repository key read
/// from the table (not `resolve_repo`, so no git subprocess), because projects sharing a checkout
/// share a queue and must see each other's operations.
pub async fn list(
    pool: &sqlx::SqlitePool,
    project_id: Option<&str>,
) -> sqlx::Result<Vec<RequestSummary>> {
    sqlx::query_as(
        "SELECT id, op, project_id, repo_key, origin, status, created_at,
                resolution_run_id, resolution_attempts
           FROM vcs_requests
          WHERE ?1 IS NULL
             OR repo_key = (
                  SELECT repo_key FROM vcs_requests
                   WHERE project_id = ?1
                   ORDER BY id DESC LIMIT 1
                )
          ORDER BY id DESC
          LIMIT ?2",
    )
    .bind(project_id)
    .bind(LIST_LIMIT)
    .fetch_all(pool)
    .await
}
/// The one predicate for "this request still wants a person": a terminal `escalated` or `blocked`
/// row nobody has settled. The count on the badge and the list on the Waiting page both read it, so
/// they cannot disagree about what is open.
///
/// An escalated daemon merge of master into a tree branch is not asking yet while the queue still
/// retries it (`attempts` below `MOVED_TARGET_RETRY_CEILING`, 3; a test pins the two together): it
/// shows up once its retries are spent.
pub const WANTS_A_PERSON_SQL: &str = "status IN ('escalated','blocked') AND settled_at IS NULL \
     AND NOT (status = 'escalated' AND origin = 'daemon' AND op = 'merge' AND attempts < 3 \
              AND json_extract(args, '$.target') LIKE 'tree/%' \
              AND json_extract(args, '$.source') NOT LIKE 'tree/%')";
/// A merge paused because it changes the test map, until the owner approves or refuses it.
/// Kept apart from `WANTS_A_PERSON_SQL` on purpose: that one also drives `settle_moot` and
/// `dismiss`, which settle terminal rows, and this row is not terminal and is not dismissed but
/// decided.
pub const OWNER_DECISION_SQL: &str = "status = 'awaiting_owner'";
/// Every request that still wants a person, newest first, with no limit: the rows
/// `WANTS_A_PERSON_SQL` names plus the merges waiting for the owner's decision on the test map
/// (`OWNER_DECISION_SQL`).
pub async fn waiting_on_a_person(pool: &sqlx::SqlitePool) -> sqlx::Result<Vec<RequestSummary>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT id, op, project_id, repo_key, origin, status, created_at,
                json_extract(args, '$.source') AS source,
                json_extract(args, '$.target') AS target,
                output_tail, failure_reason, resolution_run_id, resolution_attempts, from_resolution,
                (SELECT r.status FROM runs AS r WHERE r.id = vcs_requests.resolution_run_id)
                    AS resolution_status,
                (SELECT r.gate_status FROM runs AS r WHERE r.id = vcs_requests.resolution_run_id)
                    AS resolution_gate_status,
                (resolution_run_id IS NOT NULL AND NOT EXISTS (
                    SELECT 1 FROM worktrees AS w
                     WHERE w.owner_kind = 'run' AND w.owner_id = vcs_requests.resolution_run_id
                       AND w.removed_at IS NULL)) AS resolution_worktree_gone
           FROM vcs_requests
          WHERE ({WANTS_A_PERSON_SQL}) OR {OWNER_DECISION_SQL}
          ORDER BY id DESC"
    )))
    .fetch_all(pool)
    .await
}
/// How many requests `waiting_on_a_person` lists — the badge's number, read from the same two
/// predicates and without the payload columns (`output_tail` can be large).
pub async fn count_waiting_on_a_person(pool: &sqlx::SqlitePool) -> sqlx::Result<usize> {
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM vcs_requests WHERE ({WANTS_A_PERSON_SQL}) OR {OWNER_DECISION_SQL}"
    )))
    .fetch_one(pool)
    .await?;
    Ok(count as usize)
}
/// Marks an open `escalated`/`blocked` request as no longer wanting a person, and says why. The
/// status is left alone and only the first settlement counts; returns whether this call settled it.
pub async fn settle(pool: &sqlx::SqlitePool, id: i64, reason: &str) -> sqlx::Result<bool> {
    let settled_at = chrono::Utc::now().to_rfc3339();
    let result = sqlx::query(
        "UPDATE vcs_requests SET settled_at = ?, settled_reason = ?
          WHERE id = ? AND status IN ('escalated','blocked') AND settled_at IS NULL",
    )
    .bind(settled_at)
    .bind(reason)
    .bind(id)
    .execute(pool)
    .await?;
    let settled = result.rows_affected() == 1;
    if settled {
        say_settled(pool, id, reason).await;
    }
    Ok(settled)
}
/// The feed line that closes a request's sequence once it stops wanting a person, so the Feed does
/// not show its resolution as still open. Best-effort: the settlement itself is the record.
pub(super) async fn say_settled(pool: &sqlx::SqlitePool, id: i64, reason: &str) {
    let project: Option<(String,)> =
        sqlx::query_as("SELECT project_id FROM vcs_requests WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    let _ = crate::feed::append(
        pool,
        project.as_ref().map(|(project,)| project.as_str()),
        "vcs_request_settled",
        &format!(
            "vcs request {id} no longer needs a person: {}",
            settled_words(reason)
        ),
        None,
        Some(&crate::feed::Subject::Vcs(id)),
    )
    .await;
}
/// PURE: a settlement reason, in the words the feed line says it with.
pub(super) fn settled_words(reason: &str) -> &str {
    match reason {
        "superseded" => "a later request on the same merge succeeded",
        "resolved" => "a conflict resolution landed it under another request",
        "landed" => "its target has since been merged into its source",
        "merged" => "its source is already in its target",
        "source-gone" => "its source branch is gone",
        "target-gone" => "its target branch is gone",
        "dismissed" => "dismissed",
        "conflict-gone" => "its conflict is gone, so the merge is run again",
        other => other,
    }
}
/// Settles what the table itself already proves moot, with no git subprocess: `superseded` (a later
/// identical request succeeded), `resolved` (handed to a resolution that landed, by link or by a
/// later identical hand merge) and `landed` (a later merge of the target into the source succeeded).
/// Returns how many rows were settled.
pub async fn settle_by_record(pool: &sqlx::SqlitePool) -> sqlx::Result<u64> {
    let settled_at = chrono::Utc::now().to_rfc3339();
    let superseded: Vec<(i64,)> = sqlx::query_as(
        "UPDATE vcs_requests AS open SET settled_at = ?, settled_reason = 'superseded'
          WHERE open.status IN ('escalated','blocked') AND open.settled_at IS NULL
            AND EXISTS (
                SELECT 1 FROM vcs_requests AS settled
                 WHERE settled.project_id = open.project_id
                   AND settled.args = open.args
                   AND settled.status = 'succeeded'
                   AND settled.id > open.id
            )
          RETURNING id",
    )
    .bind(&settled_at)
    .fetch_all(pool)
    .await?;
    let resolved: Vec<(i64,)> = sqlx::query_as(
        "UPDATE vcs_requests AS open SET settled_at = ?, settled_reason = 'resolved'
          WHERE open.status IN ('escalated','blocked') AND open.settled_at IS NULL
            AND (
                open.resolved_by IS NOT NULL
                OR EXISTS (
                    SELECT 1 FROM vcs_requests AS landed
                      JOIN worktrees AS w
                        ON w.owner_kind = 'run' AND w.owner_id = open.resolution_run_id
                     WHERE landed.project_id = open.project_id
                       AND landed.op = 'merge'
                       AND landed.status = 'succeeded'
                       AND landed.id > open.id
                       AND json_extract(landed.args, '$.source') = w.branch
                       AND json_extract(landed.args, '$.target')
                           = json_extract(open.args, '$.target')
                )
            )
          RETURNING id",
    )
    .bind(&settled_at)
    .fetch_all(pool)
    .await?;
    let landed: Vec<(i64,)> = sqlx::query_as(
        "UPDATE vcs_requests AS open SET settled_at = ?, settled_reason = 'landed'
          WHERE open.status IN ('escalated','blocked') AND open.settled_at IS NULL
            AND open.op = 'merge'
            AND EXISTS (
                SELECT 1 FROM vcs_requests AS back
                 WHERE back.project_id = open.project_id
                   AND back.op = 'merge'
                   AND back.status = 'succeeded'
                   AND back.id > open.id
                   AND json_extract(back.args, '$.source') = json_extract(open.args, '$.target')
                   AND json_extract(back.args, '$.target') = json_extract(open.args, '$.source')
            )
          RETURNING id",
    )
    .bind(&settled_at)
    .fetch_all(pool)
    .await?;
    for (id,) in &superseded {
        say_settled(pool, *id, "superseded").await;
    }
    for (id,) in &resolved {
        say_settled(pool, *id, "resolved").await;
    }
    for (id,) in &landed {
        say_settled(pool, *id, "landed").await;
    }
    Ok((superseded.len() + resolved.len() + landed.len()) as u64)
}
/// Why `dismiss` did not dismiss.
#[derive(Debug)]
pub enum DismissError {
    /// No request has this id.
    NotFound,
    /// It exists, but is not open for this decision: succeeded, still running, already settled,
    /// or (for an owner decision) not paused for the owner.
    NotOpen,
    Db(sqlx::Error),
}
impl From<sqlx::Error> for DismissError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}
/// A person putting an open request away: settles it as `dismissed`.
pub async fn dismiss(pool: &sqlx::SqlitePool, id: i64) -> Result<(), DismissError> {
    if settle(pool, id, "dismissed").await? {
        return Ok(());
    }
    let exists: Option<(i64,)> = sqlx::query_as("SELECT id FROM vcs_requests WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Err(match exists {
        None => DismissError::NotFound,
        Some(_) => DismissError::NotOpen,
    })
}
/// The owner approves the map change a paused merge carries: back to `queued`, with the blob it
/// paused on recorded as the one approved. 404/409 as for `dismiss`.
pub async fn approve_for_owner(pool: &sqlx::SqlitePool, id: i64) -> Result<(), DismissError> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let approved: Option<Option<i64>> = sqlx::query_scalar(
        "UPDATE vcs_requests
            SET status = 'queued', approved_map_blob = pending_map_blob, started_at = NULL
          WHERE id = ? AND status = 'awaiting_owner'
          RETURNING run_id",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(run_id) = approved {
        crate::transition::record(
            &mut *tx,
            queue::VCS_REQUEST,
            id,
            Some("awaiting_owner"),
            "queued",
            "owner_approve",
            run_id,
        )
        .await?;
    }
    tx.commit().await?;
    wake_worker();
    owner_decided(pool, id, u64::from(approved.is_some())).await
}
/// The `failure_reason` `refuse_for_owner` records; the session hook matches on it to tell the
/// session not to retry.
pub const OWNER_REFUSED_REASON: &str = "the owner refused the change to the test map";
/// The owner refuses it: `rejected`, terminal, and the target never sees the change.
pub async fn refuse_for_owner(pool: &sqlx::SqlitePool, id: i64) -> Result<(), DismissError> {
    let finished_at = chrono::Utc::now().to_rfc3339();
    let mut tx = crate::storage::begin_write(pool).await?;
    let refused: Option<Option<i64>> = sqlx::query_scalar(
        "UPDATE vcs_requests
            SET status = 'rejected', finished_at = ?,
                failure_reason = ?
          WHERE id = ? AND status = 'awaiting_owner'
          RETURNING run_id",
    )
    .bind(finished_at)
    .bind(OWNER_REFUSED_REASON)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(run_id) = refused {
        crate::transition::record(
            &mut *tx,
            queue::VCS_REQUEST,
            id,
            Some("awaiting_owner"),
            "rejected",
            "owner_refuse",
            run_id,
        )
        .await?;
    }
    tx.commit().await?;
    wake_ticket_waiters();
    owner_decided(pool, id, u64::from(refused.is_some())).await
}
/// The `failure_reason` `cancel_request` records.
pub const OWNER_CANCELLED_REASON: &str = "cancelled by the owner";
/// The owner cancels a request: `cancelled`, terminal. Allowed for a `queued` row, and for a
/// `running` row whose executor is gone (no live drain owns it); a row a drain is executing right
/// now is refused with `NotOpen`, since git is mid-operation. 404/409 as for `dismiss`.
pub async fn cancel_request(pool: &sqlx::SqlitePool, id: i64) -> Result<(), DismissError> {
    let row: Option<(String, Option<String>, String)> =
        sqlx::query_as("SELECT status, started_at, project_id FROM vcs_requests WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    let Some((status, started_at, project_id)) = row else {
        return Err(DismissError::NotFound);
    };
    let guard = match status.as_str() {
        "queued" => "status = 'queued'",
        "running" if !started_at.as_deref().is_some_and(|at| is_in_flight(id, at)) => {
            "status = 'running'"
        }
        _ => return Err(DismissError::NotOpen),
    };
    // `guard` is one of the two fixed literals above, never caller input.
    let mut tx = crate::storage::begin_write(pool).await?;
    let cancelled: Option<Option<i64>> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "UPDATE vcs_requests SET status = 'cancelled', finished_at = ?, failure_reason = ?
          WHERE id = ? AND {guard} AND started_at IS ?
          RETURNING run_id"
    )))
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(OWNER_CANCELLED_REASON)
    .bind(id)
    .bind(started_at)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(run_id) = cancelled {
        crate::transition::record(
            &mut *tx,
            queue::VCS_REQUEST,
            id,
            Some(status.as_str()),
            "cancelled",
            "owner_cancel",
            run_id,
        )
        .await?;
    }
    tx.commit().await?;
    let changed = u64::from(cancelled.is_some());
    if changed == 1 {
        let _ = crate::feed::append(
            pool,
            Some(project_id.as_str()),
            "vcs_request_cancelled",
            &format!("vcs request {id} cancelled by the owner"),
            None,
            Some(&crate::feed::Subject::Vcs(id)),
        )
        .await;
        wake_worker();
        wake_ticket_waiters();
    }
    owner_decided(pool, id, changed).await
}
pub(super) async fn owner_decided(
    pool: &sqlx::SqlitePool,
    id: i64,
    changed: u64,
) -> Result<(), DismissError> {
    if changed == 1 {
        return Ok(());
    }
    let exists: Option<(i64,)> = sqlx::query_as("SELECT id FROM vcs_requests WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Err(match exists {
        None => DismissError::NotFound,
        Some(_) => DismissError::NotOpen,
    })
}
/// The longest a vcs ticket wait holds its caller before it gets a ticket instead. Must stay well
/// under `state.rs`'s `DEFAULT_PROGRESS_TIMEOUT` (300s): a blocked CLI streams no events, and that
/// timeout would kill the waiting run first.
pub const DEFAULT_WAIT: std::time::Duration = std::time::Duration::from_secs(45);
/// The safety net of `wait_for`: how long it sleeps when nothing wakes it. Every writer that settles
/// a request calls [`wake_ticket_waiters`]; this interval only catches a write that bypassed it (or
/// one signalled before its transaction committed), so a missed signal costs latency, not a hang.
pub(super) const WAIT_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Process-level wake for [`wait_for`]: a counter every waiter watches. A `watch`, not a `Notify`:
/// a wake fired between a waiter's marking the counter seen and its next `changed()` is remembered,
/// so there is no lost-wakeup window around the database read.
static TICKET_WAKE: std::sync::LazyLock<tokio::sync::watch::Sender<u64>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(0).0);

/// Tells every `wait_for` that some request just changed state (terminal status, `resolved_by`).
/// Cheap and idempotent; call it after the write is committed.
pub(crate) fn wake_ticket_waiters() {
    TICKET_WAKE.send_modify(|count| *count = count.wrapping_add(1));
}
/// The four columns every read of `vcs_requests` in [`wait_for`] selects, named once for the
/// reason the other `*Row` aliases in this crate give: three of the four are `Option` and two of
/// those are `Option<String>`, so a `SELECT` that swapped the resulting sha for the failure
/// reason would still typecheck, and would surface as a ticket reporting a hash where its reason
/// belongs.
pub(super) type TicketRow = (String, Option<String>, Option<String>, Option<i64>);
/// Blocks the caller until request `id` reaches a terminal status or `deadline` passes — whichever
/// comes first — and returns a `Ticket` either way (a request still going is never an error).
/// Terminal means `succeeded`, `failed`, `blocked`, `interrupted` or `cancelled`; the first read
/// happens before any sleep. An unknown `id` is `Err(RowNotFound)` at once, since rows are never
/// deleted (`prune_output_tails` only empties them). A terminal `escalated` row with `resolved_by`
/// is followed to its successor request, however long the chain, under the same deadline; the
/// returned `Ticket` keeps the id the caller asked about.
pub async fn wait_for(
    pool: &sqlx::SqlitePool,
    id: i64,
    deadline: std::time::Duration,
) -> sqlx::Result<Ticket> {
    let started = std::time::Instant::now();
    let mut current = id;
    let mut wake = TICKET_WAKE.subscribe();
    loop {
        // Mark every wake so far as seen BEFORE reading the row: a settle that lands after this
        // line makes `changed()` below return at once, so the read cannot miss it. Dropping the
        // future at any await point is safe: no state outlives the loop.
        wake.borrow_and_update();
        let row: Option<TicketRow> = sqlx::query_as(
            "SELECT status, result_sha, failure_reason, resolved_by FROM vcs_requests WHERE id = ?",
        )
        .bind(current)
        .fetch_optional(pool)
        .await?;

        let Some((status, result_sha, failure_reason, resolved_by)) = row else {
            return Err(sqlx::Error::RowNotFound);
        };

        if TERMINAL_STATUSES.contains(&status.as_str()) {
            if let Some(next) = resolved_by {
                current = next;
                continue;
            }
            return Ok(Ticket {
                id,
                status,
                result_sha,
                failure_reason,
            });
        }
        if started.elapsed() >= deadline {
            return Ok(Ticket {
                id,
                status,
                result_sha,
                failure_reason,
            });
        }

        // Wake on a signal, else on the fallback tick, never past the deadline.
        let nap = WAIT_POLL_INTERVAL.min(deadline.saturating_sub(started.elapsed()));
        tokio::select! {
            _ = wake.changed() => {}
            _ = tokio::time::sleep(nap) => {}
        }
    }
}
