//! §spec pilar-de-browser

use serde::Serialize;
use sqlx::{FromRow, Sqlite, SqlitePool, Transaction};

mod decide;
pub use decide::*;
#[cfg(test)]
mod wake_guard;

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Proposal {
    pub id: i64,
    pub kind: String,
    pub status: String,
    pub run_id: Option<i64>,
    pub session_id: Option<String>,
    pub project_id: Option<String>,
    pub tool_name: Option<String>,
    pub reasoning: String,
    pub tool_input: Option<String>,
    /// What the turn had read when it reached for this, as JSON, copied off `run_untrusted_reads`
    /// at the moment the refusal was written.
    ///
    /// Selected by every query. It is a column, and `NULL` in it means "nothing was recorded";
    /// there is nothing to ask with afterwards because the run may have been pruned.
    ///
    /// `None` is a legitimate state and not a defect. A reader must not present its absence as
    /// contamination.
    pub read_from: Option<String>,
    pub created_at: String,
    pub decided_at: Option<String>,
    /// Joined in by `list_skipped_items` and `list_pending`; `None` elsewhere means that query did
    /// not ask. Where it is asked, `None` means the run is not a job's, or the run or item can no longer be resolved because runs are pruned.
    pub job_id: Option<i64>,
    pub run_stage: Option<String>,
    pub item_ordinal: Option<i64>,
    pub item_description: Option<String>,
    /// The run this asked from, as `list_pending` joins it: what it is now, where it works, how
    /// its prompt opens, and the last few things it did. The person deciding needs to know what
    /// the action is FOR, and the classifier's reason only says why it was held. `None` from every
    /// other query, and from a pruned run.
    #[sqlx(default)]
    pub run_status: Option<String>,
    #[sqlx(default)]
    pub run_cwd: Option<String>,
    #[sqlx(default)]
    pub run_prompt: Option<String>,
    /// A JSON array of `{name, detail}`, oldest first, at most three long.
    #[sqlx(default)]
    pub run_recent: Option<String>,
    /// The department behind a team action or a recruitment, as their two listings join it: the
    /// team run that asked, the team's name, what that run was asked to do (cut at 600
    /// characters), who in it asked — the director or a specialist, by agent name — and, for a
    /// specialist, the item it was working on. `None` from every other query.
    #[sqlx(default)]
    pub team_run_id: Option<String>,
    #[sqlx(default)]
    pub team_name: Option<String>,
    #[sqlx(default)]
    pub team_request: Option<String>,
    #[sqlx(default)]
    pub asked_by: Option<String>,
    #[sqlx(default)]
    pub asked_for: Option<String>,
    /// What each of the two jobs in a fleet-exclusion request is doing — its prompt's opening, or
    /// the rule that started it — as `exclusion::pending_requests` joins them. `None` elsewhere.
    #[sqlx(default)]
    pub job_low_task: Option<String>,
    #[sqlx(default)]
    pub job_high_task: Option<String>,
    /// What the classifier said when it parked the line, as `pause_for_approval` stored it. `None`
    /// on a row written before migration 0311, and from every query but `list_pending`.
    #[sqlx(default)]
    pub action_class: Option<String>,
    #[sqlx(default)]
    pub culprit_segment: Option<String>,
    #[sqlx(default)]
    pub culprit_reason: Option<String>,
    /// The stored JSON text; `segments` is the same thing parsed, and is what is served.
    #[sqlx(default)]
    #[serde(skip)]
    pub segments_json: Option<String>,
    #[sqlx(skip)]
    pub segments: Option<Vec<String>>,
    /// Where the asking run works, as `list_pending` joins it. All `None` for a pruned run.
    #[sqlx(default)]
    pub run_mode: Option<String>,
    #[sqlx(default)]
    pub run_title: Option<String>,
    #[sqlx(default)]
    pub node_id: Option<String>,
    #[sqlx(default)]
    pub branch: Option<String>,
    #[sqlx(default)]
    pub worktree_path: Option<String>,
    #[sqlx(default)]
    pub project_target: Option<String>,
}

/// What the classifier concluded about a parked action, to be stored beside the proposal.
#[derive(Debug, Clone, Default)]
pub struct ParkContext {
    pub action_class: Option<String>,
    pub culprit_segment: Option<String>,
    pub culprit_reason: Option<String>,
    pub segments: Vec<String>,
}

#[derive(Debug)]
pub enum RejectError {
    NotFound,
    NotPending,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for RejectError {
    fn from(error: sqlx::Error) -> Self {
        RejectError::Db(error)
    }
}

pub async fn create_action_approval(
    pool: &SqlitePool,
    run_id: i64,
    session_id: Option<&str>,
    project_id: Option<&str>,
    tool_name: &str,
    reasoning: &str,
    tool_input: Option<&str>,
) -> sqlx::Result<i64> {
    create_action_approval_with_context(
        pool,
        run_id,
        session_id,
        project_id,
        tool_name,
        reasoning,
        tool_input,
        &ParkContext::default(),
    )
    .await
}

/// `create_action_approval` that also stores what the classifier said. An empty split is stored as
/// `NULL`, not `[]`, so "no split" and "not recorded" read the same.
#[allow(clippy::too_many_arguments)]
pub async fn create_action_approval_with_context(
    pool: &SqlitePool,
    run_id: i64,
    session_id: Option<&str>,
    project_id: Option<&str>,
    tool_name: &str,
    reasoning: &str,
    tool_input: Option<&str>,
    park: &ParkContext,
) -> sqlx::Result<i64> {
    let now = chrono::Utc::now().to_rfc3339();
    let segments_json = if park.segments.is_empty() {
        None
    } else {
        serde_json::to_string(&park.segments).ok()
    };
    let mut transaction = pool.begin().await?;
    let result = sqlx::query(
        "INSERT INTO proposals
         (kind, status, run_id, session_id, project_id, tool_name, reasoning, tool_input, created_at,
          decided_at, action_class, culprit_segment, culprit_reason, segments_json)
         VALUES ('action-approval', 'pending', ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?, ?, ?)",
    )
    .bind(run_id)
    .bind(session_id)
    .bind(project_id)
    .bind(tool_name)
    .bind(reasoning)
    .bind(tool_input)
    .bind(&now)
    .bind(&park.action_class)
    .bind(&park.culprit_segment)
    .bind(&park.culprit_reason)
    .bind(&segments_json)
    .execute(&mut *transaction)
    .await?;
    let proposal_id = result.last_insert_rowid();

    sqlx::query(
        "INSERT INTO proposal_events (proposal_id, from_status, to_status, note, at)
         VALUES (?, NULL, 'pending', 'created', ?)",
    )
    .bind(proposal_id)
    .bind(&now)
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;
    // Only after the commit: a waker must never see a proposal the database does not hold yet.
    nucleos_base::wake::bump(nucleos_base::wake::Topic::Proposals);
    Ok(proposal_id)
}

/// An action the injection barrier refused, kept where a person can read it.
///
/// The fifth `kind`, and it exists because of what `approve` means: acting tools close once a turn
/// has read a stranger's words, which is every turn that did any research. This row lets the owner
/// learn what the model wanted to do.
///
/// **Not `action-approval`, and the reason is mechanical.** Approving one of those calls
/// `runs::resume_approved_run`, which looks up a live worktree for the paused run and answers
/// `NotResumable` without one. A chat turn has no worktree and was never paused — it was denied and
/// carried on. Filed as an action approval, this would appear under a button that cannot work.
///
/// So nothing resumes here either, exactly as for [`create_skipped_item`]. Somebody does the thing
/// themselves, or asks again, and the new turn starts clean and may act. The door is a person, not
/// a button.
///
/// **`read_from` is what makes that door usable.** Deciding whether to do the thing yourself means
/// deciding whether the idea was the agent's or the page's (an email to accounts asking for the
/// bank details to change reads identically either way). It is a copy and not a join because `runs`
/// rows are pruned, and `None` means nothing was recorded — the normal state for the OTHER refusal
/// this kind carries, where a turn was stopped for whose work it is rather than for anything it
/// read.
///
/// **`project_id` is the run's, read inside the INSERT.** A subquery rather than a ninth argument,
/// because every caller holds the run id and nothing else, and an argument is one more thing a
/// caller can get wrong. A run with no project — a chat, a department — leaves it NULL. Carrying a
/// project is what put this kind in reach of the per-project WIP brake, which is why
/// `wip::open_proposals_term` names it among the kinds it does not count.
pub async fn create_refused_action(
    pool: &SqlitePool,
    run_id: i64,
    session_id: Option<&str>,
    tool_name: &str,
    reasoning: &str,
    tool_input: Option<&str>,
    read_from: Option<&str>,
) -> sqlx::Result<i64> {
    let now = chrono::Utc::now().to_rfc3339();
    let mut transaction = pool.begin().await?;
    let result = sqlx::query(
        "INSERT INTO proposals
         (kind, status, run_id, session_id, project_id, tool_name, reasoning, tool_input, read_from, created_at, decided_at)
         VALUES ('refused-action', 'pending', ?, ?, (SELECT project_id FROM runs WHERE id = ?), ?, ?, ?, ?, ?, NULL)",
    )
    .bind(run_id)
    .bind(session_id)
    .bind(run_id)
    .bind(tool_name)
    .bind(reasoning)
    .bind(tool_input)
    .bind(read_from)
    .bind(&now)
    .execute(&mut *transaction)
    .await?;
    let proposal_id = result.last_insert_rowid();

    sqlx::query(
        "INSERT INTO proposal_events (proposal_id, from_status, to_status, note, at)
         VALUES (?, NULL, 'pending', 'created', ?)",
    )
    .bind(proposal_id)
    .bind(&now)
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;
    // Only after the commit: a waker must never see a proposal the database does not hold yet.
    nucleos_base::wake::bump(nucleos_base::wake::Topic::Proposals);
    Ok(proposal_id)
}

/// What the barrier refused and nobody has read yet.
///
/// Its own door rather than a `kind` filter on `list_pending`, for the reason `list_skipped_items`
/// gives: that list feeds a screen with approve and reject buttons, and both of those answer 409
/// for anything that is not an `action-approval`.
pub async fn list_refused_actions(pool: &SqlitePool) -> sqlx::Result<Vec<Proposal>> {
    sqlx::query_as::<_, Proposal>(
        "SELECT p.id, p.kind, p.status, p.run_id, p.session_id, p.project_id, p.tool_name,
                p.reasoning, p.tool_input, p.read_from, p.created_at, p.decided_at,
                NULL AS job_id, NULL AS run_stage, NULL AS item_ordinal, NULL AS item_description
         FROM proposals p
         WHERE p.status = 'pending' AND p.kind = 'refused-action'
         ORDER BY p.id ASC",
    )
    .fetch_all(pool)
    .await
}

/// A job put an item down because it asked for a decision, and this is the record of it.
///
/// The fourth `kind` this table carries, and the one that means the OPPOSITE of `action-approval`
/// despite arriving through the same door in `hooks.rs`. An action approval is work stopped
/// mid-stride, waiting to be let through; this is work that was never started, in a job that has
/// already moved on. Nothing resumes when it is approved, which is why it is not `action-approval`
/// with a flag: `approve` would have to mean two different things.
///
/// `tool_input` carries what the item was about to do when it asked, so a person reading this in the
/// morning can tell an item worth picking up from one worth dropping. **Resuming from it is
/// deliberately unsupported** — the tree has moved under it by then, the same class of risk as a
/// catch-up run.
pub async fn create_skipped_item(
    pool: &SqlitePool,
    run_id: i64,
    session_id: Option<&str>,
    project_id: Option<&str>,
    tool_name: &str,
    reasoning: &str,
    tool_input: Option<&str>,
) -> sqlx::Result<i64> {
    let now = chrono::Utc::now().to_rfc3339();
    let mut transaction = pool.begin().await?;
    let result = sqlx::query(
        "INSERT INTO proposals
         (kind, status, run_id, session_id, project_id, tool_name, reasoning, tool_input, created_at, decided_at)
         VALUES ('skipped-item', 'pending', ?, ?, ?, ?, ?, ?, ?, NULL)",
    )
    .bind(run_id)
    .bind(session_id)
    .bind(project_id)
    .bind(tool_name)
    .bind(reasoning)
    .bind(tool_input)
    .bind(&now)
    .execute(&mut *transaction)
    .await?;
    let proposal_id = result.last_insert_rowid();

    sqlx::query(
        "INSERT INTO proposal_events (proposal_id, from_status, to_status, note, at)
         VALUES (?, NULL, 'pending', 'created', ?)",
    )
    .bind(proposal_id)
    .bind(&now)
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;
    // Only after the commit: a waker must never see a proposal the database does not hold yet.
    nucleos_base::wake::bump(nucleos_base::wake::Topic::Proposals);
    Ok(proposal_id)
}

pub async fn create_contact_merge(
    pool: &SqlitePool,
    keep_id: i64,
    absorb_id: i64,
    reasoning: &str,
) -> sqlx::Result<i64> {
    let now = chrono::Utc::now().to_rfc3339();
    let tool_input = serde_json::json!({
        "keep_id": keep_id,
        "absorb_id": absorb_id,
    })
    .to_string();
    let mut transaction = pool.begin().await?;
    let result = sqlx::query(
        "INSERT INTO proposals
         (kind, status, run_id, session_id, project_id, tool_name, reasoning, tool_input, created_at, decided_at)
         VALUES ('contact-merge', 'pending', NULL, NULL, NULL, NULL, ?, ?, ?, NULL)",
    )
    .bind(reasoning)
    .bind(tool_input)
    .bind(&now)
    .execute(&mut *transaction)
    .await?;
    let proposal_id = result.last_insert_rowid();

    sqlx::query(
        "INSERT INTO proposal_events (proposal_id, from_status, to_status, note, at)
         VALUES (?, NULL, 'pending', 'created', ?)",
    )
    .bind(proposal_id)
    .bind(&now)
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;
    // Only after the commit: a waker must never see a proposal the database does not hold yet.
    nucleos_base::wake::bump(nucleos_base::wake::Topic::Proposals);
    Ok(proposal_id)
}

/// A proposal to set aside time for a message that needs work.
///
/// The third kind this table carries, and the second that touches no run at all. It is where the
/// `action` triage class — "needs something, but not today" — goes.
///
/// The agent never writes the event itself. This row is the whole mechanism: a human approves, and
/// only then does `calendar_events` gain a row. That keeps the roadmap's "draft yes, send never"
/// rule intact with the calendar as the destination.
pub async fn create_calendar_event(
    pool: &SqlitePool,
    email_id: i64,
    title: &str,
    starts_at_local: &str,
    duration_minutes: i64,
    tz: &str,
    reasoning: &str,
) -> sqlx::Result<i64> {
    let now = chrono::Utc::now().to_rfc3339();
    let tool_input = serde_json::json!({
        "email_id": email_id,
        "title": title,
        "starts_at_local": starts_at_local,
        "duration_minutes": duration_minutes,
        "tz": tz,
    })
    .to_string();
    let mut transaction = pool.begin().await?;
    let result = sqlx::query(
        "INSERT INTO proposals
         (kind, status, run_id, session_id, project_id, tool_name, reasoning, tool_input, created_at, decided_at)
         VALUES ('calendar-event', 'pending', NULL, NULL, NULL, NULL, ?, ?, ?, NULL)",
    )
    .bind(reasoning)
    .bind(tool_input)
    .bind(&now)
    .execute(&mut *transaction)
    .await?;
    let proposal_id = result.last_insert_rowid();

    sqlx::query(
        "INSERT INTO proposal_events (proposal_id, from_status, to_status, note, at)
         VALUES (?, NULL, 'pending', 'created', ?)",
    )
    .bind(proposal_id)
    .bind(&now)
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;
    // Only after the commit: a waker must never see a proposal the database does not hold yet.
    nucleos_base::wake::bump(nucleos_base::wake::Topic::Proposals);
    Ok(proposal_id)
}

/// A run asked GitHub for something the owner's list does not run on its own.
///
/// The seventh `kind` this table carries, and the third that starts no run. The shape is
/// `create_calendar_event`'s and the column convention is `create_team_action_in_transaction`'s:
/// `tool_name` carries the OPERATION's kind -- `pr_comment`, `workflow_run` -- because that is the
/// column the approvals list renders, and a queue saying only "github-action" would make a person
/// open every row to find out what they are agreeing to.
///
/// **Unlike `team-action`, approving this one ACTS.** There is no later tick that picks it up:
/// `github::approve_proposed_operation` runs `gh` on the approval path itself, because a pillar
/// answering synchronously has no pass to be picked up on. Without that, the button would approve
/// nothing.
///
/// `project_id` is NULL like its three siblings, so `wip::open_review_items` does not count
/// these against a project's review ceiling. That is deliberate and it is a real gap: the ceiling
/// that would govern them is the autonomy list itself, and an agent that files a hundred refused
/// operations is an agent filling somebody's approvals queue. Nothing here throttles that yet, and
/// saying so is better than leaving it to be discovered.
pub async fn create_github_action(
    pool: &SqlitePool,
    kind: &str,
    why: &str,
    payload: &str,
) -> sqlx::Result<i64> {
    let now = chrono::Utc::now().to_rfc3339();
    let mut transaction = pool.begin().await?;
    let result = sqlx::query(
        "INSERT INTO proposals
         (kind, status, run_id, session_id, project_id, tool_name, reasoning, tool_input, created_at, decided_at)
         VALUES ('github-action', 'pending', NULL, NULL, NULL, ?, ?, ?, ?, NULL)",
    )
    .bind(kind)
    .bind(why)
    .bind(payload)
    .bind(&now)
    .execute(&mut *transaction)
    .await?;
    let proposal_id = result.last_insert_rowid();

    sqlx::query(
        "INSERT INTO proposal_events (proposal_id, from_status, to_status, note, at)
         VALUES (?, NULL, 'pending', 'created', ?)",
    )
    .bind(proposal_id)
    .bind(&now)
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;
    // Only after the commit: a waker must never see a proposal the database does not hold yet.
    nucleos_base::wake::bump(nucleos_base::wake::Topic::Proposals);
    Ok(proposal_id)
}

/// A department asked to do something, and this is the question a human answers.
///
/// The fifth `kind`, the third that touches no run, and the first that is filed by an agent about
/// an action the AGENT will not perform. Approving it does not resume anything and does not act:
/// it marks the proposal, and `team_tick` picks the action up on its next pass. That separation is
/// the point — see `team::execute_due_actions`.
///
/// **Written inside the caller's transaction, on purpose.** `team.rs` writes the `team_actions` row
/// and this proposal together or writes neither: an action with no proposal is an action nobody
/// will ever decide, and a proposal with no action is a button that approves nothing. That is why
/// this takes a transaction where its four siblings take a pool.
///
/// `project_id` is NULL, like `calendar-event` and `contact-merge` before it, and the consequence is
/// deliberate: `wip::open_review_items` filters by project, so these never reach the per-project
/// ceiling. The ceiling that governs them is `teams.max_open_actions`, which is per team, because a
/// department has no project to be counted against.
pub async fn create_team_action_in_transaction(
    transaction: &mut Transaction<'_, Sqlite>,
    kind: &str,
    why: &str,
    payload: &str,
    now: &str,
) -> sqlx::Result<i64> {
    let result = sqlx::query(
        "INSERT INTO proposals
         (kind, status, run_id, session_id, project_id, tool_name, reasoning, tool_input, created_at, decided_at)
         VALUES ('team-action', 'pending', NULL, NULL, NULL, ?, ?, ?, ?, NULL)",
    )
    // `tool_name` carries the ACTION's kind — `send_email`, `file_document`. It is the one column
    // the approvals list already renders, and a queue that says only "team-action" would make the
    // person open every row to find out what they are agreeing to.
    .bind(kind)
    .bind(why)
    .bind(payload)
    .bind(now)
    .execute(&mut **transaction)
    .await?;
    let proposal_id = result.last_insert_rowid();

    sqlx::query(
        "INSERT INTO proposal_events (proposal_id, from_status, to_status, note, at)
         VALUES (?, NULL, 'pending', 'created', ?)",
    )
    .bind(proposal_id)
    .bind(now)
    .execute(&mut **transaction)
    .await?;

    Ok(proposal_id)
}

/// A director found a gap in its roster and is asking for somebody to fill it.
///
/// The sixth `kind`, and the third application of the shape `create_calendar_event` established:
/// the agent never writes the `agents` row. A catalogue a director could write into directly
/// would hold permanent staff created from a sentence a model wrote mid-round.
///
/// **Not a `GRANTABLE_ACTIONS` entry**, deliberately, for the reason `list_skipped_items` gives
/// about sharing a door: approving an action means *do that*, approving a recruitment means *keep
/// this person*. One executes and is finished; the other executes nothing and lasts forever. And
/// only one of them is editable at the moment of approval, which no shared button could express.
///
/// `team_run_id` is kept in the payload so that months later somebody can read WHAT WORK made this
/// person be hired. `project_id` is NULL, like every other proposal a department files.
pub async fn create_agent_recruit(
    pool: &SqlitePool,
    team_id: &str,
    team_run_id: &str,
    slug: &str,
    request: &serde_json::Value,
    why: &str,
) -> sqlx::Result<i64> {
    let now = chrono::Utc::now().to_rfc3339();
    let mut payload = request.clone();
    if let Some(object) = payload.as_object_mut() {
        object.insert("team_id".into(), team_id.into());
        object.insert("team_run_id".into(), team_run_id.into());
        // The id the name will earn, stored beside it so `recruit_pending_for` can ask about it
        // without re-deriving a slug from a name somebody may have edited since.
        object.insert("slug".into(), slug.into());
    }
    let mut transaction = pool.begin().await?;
    let result = sqlx::query(
        "INSERT INTO proposals
         (kind, status, run_id, session_id, project_id, tool_name, reasoning, tool_input, created_at, decided_at)
         VALUES ('agent-recruit', 'pending', NULL, NULL, NULL, ?, ?, ?, ?, NULL)",
    )
    .bind(slug)
    .bind(why)
    .bind(payload.to_string())
    .bind(&now)
    .execute(&mut *transaction)
    .await?;
    let proposal_id = result.last_insert_rowid();

    sqlx::query(
        "INSERT INTO proposal_events (proposal_id, from_status, to_status, note, at)
         VALUES (?, NULL, 'pending', 'created', ?)",
    )
    .bind(proposal_id)
    .bind(&now)
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;
    // Only after the commit: a waker must never see a proposal the database does not hold yet.
    nucleos_base::wake::bump(nucleos_base::wake::Topic::Proposals);
    Ok(proposal_id)
}

/// A project as a wheel request names it: `&str`, or `Option<&str>` where `None` is no project.
pub trait WheelProject {
    fn project(&self) -> Option<&str>;
}

impl WheelProject for &str {
    fn project(&self) -> Option<&str> {
        Some(self)
    }
}

impl WheelProject for Option<&str> {
    fn project(&self) -> Option<&str> {
        *self
    }
}

/// Everything a wheel request has to say, as one value.
///
/// A struct rather than seven arguments, and the grouping is not only length: three of these are
/// `&str` and one of them is the thing the person will read and decide on. Two same-typed arguments
/// swapped in a call would compile, and the swap that mattered would put the wrong host in the
/// dialogue — exactly the confused-deputy failure the dialogue facts below exist to prevent.
#[derive(Debug, Clone, Copy)]
pub struct WheelAsk<'a, P = &'a str> {
    pub run_id: Option<i64>,
    /// `&str` or `Option<&str>`; `None` is a session with no project and is stored as NULL.
    pub project_id: P,
    /// The row in `browser_sessions` this is about.
    pub session_id: i64,
    pub requested_url: &'a str,
    pub final_url: &'a str,
    /// The complete, literal origin — punycode as stored, never prettified.
    pub origin: &'a str,
    pub reasoning: &'a str,
}

/// An agent hit a wall and is asking for the wheel.
///
/// It lands here and not in `attention.rs`: that module is the owner-presence brake, and what it
/// holds expires in two minutes — the opposite of what this needs. A wheel request has to survive
/// the shell being closed, the run ending, and the person going away for a day. **It never
/// expires**: the wheel does not come back by time; only a person decides.
///
/// # What goes into `tool_input`, and why each field is there
///
/// The measures against the confused deputy are all dialogue content, and this is where the
/// dialogue gets its facts:
///
/// - `origin` is the **complete and literal** origin, in the punycode form the policy stored, never
///   abbreviated. `xn--exemp1o-...` is the information; prettifying it is the attack.
/// - `requested_url` and `final_url` are how the agent got there. A permission asked for from a page
///   the agent followed a link to is not the same request as one from a url a person typed, and the
///   only way for a person to tell is to be shown both.
/// - `session_id` is the row in `browser_sessions`, so accepting can find the session without the
///   caller naming it — and so a proposal cannot be pointed at a different session after the fact.
pub async fn create_wheel_request(
    pool: &SqlitePool,
    ask: WheelAsk<'_, impl WheelProject>,
) -> sqlx::Result<i64> {
    let WheelAsk {
        run_id,
        project_id,
        session_id,
        requested_url,
        final_url,
        origin,
        reasoning,
    } = ask;
    let project_id: Option<&str> = project_id.project();
    let now = chrono::Utc::now().to_rfc3339();
    let tool_input = serde_json::json!({
        "session_id": session_id,
        "requested_url": requested_url,
        "final_url": final_url,
        "origin": origin,
    })
    .to_string();
    let mut transaction = pool.begin().await?;
    let result = sqlx::query(
        "INSERT INTO proposals
         (kind, status, run_id, session_id, project_id, tool_name, reasoning, tool_input, created_at, decided_at)
         VALUES ('browser-wheel', 'pending', ?, NULL, ?, 'browser_handoff', ?, ?, ?, NULL)",
    )
    .bind(run_id)
    .bind(project_id)
    .bind(reasoning)
    .bind(tool_input)
    .bind(&now)
    .execute(&mut *transaction)
    .await?;
    let proposal_id = result.last_insert_rowid();

    sqlx::query(
        "INSERT INTO proposal_events (proposal_id, from_status, to_status, note, at)
         VALUES (?, NULL, 'pending', 'created', ?)",
    )
    .bind(proposal_id)
    .bind(&now)
    .execute(&mut *transaction)
    .await?;

    transaction.commit().await?;
    // Only after the commit: a waker must never see a proposal the database does not hold yet.
    nucleos_base::wake::bump(nucleos_base::wake::Topic::Proposals);
    Ok(proposal_id)
}

/// Whether somebody has already been asked for under this id and nobody has answered.
///
/// `calendar_proposal_pending_for` exists for the identical reason and says it: *"Without this,
/// every triage pass over the same message would file another one."* A director replans every round
/// with the same prompt and the same gap in front of it, so without this it asks for three lawyers
/// in three rounds.
///
/// Keyed on `tool_name`, which carries the slug, rather than on a `LIKE` over the payload: the id is
/// what would collide in the catalogue, and it is the only field here that is not free text.
pub async fn recruit_pending_for(pool: &SqlitePool, slug: &str) -> sqlx::Result<bool> {
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM proposals
          WHERE kind = 'agent-recruit' AND status = 'pending' AND tool_name = ?
          LIMIT 1",
    )
    .bind(slug)
    .fetch_optional(pool)
    .await?;
    Ok(found.is_some())
}

/// What makes a proposal a recruitment still waiting. The list and `count_pending_recruits` both
/// read it, so the badge and the page cannot disagree about what is open.
const PENDING_RECRUIT_WHERE: &str = "p.status = 'pending' AND p.kind = 'agent-recruit'";

/// How many recruitments are waiting — the badge's number, without the joins or the columns.
///
/// The list's joins are all LEFT onto primary keys, so they neither filter nor multiply rows.
pub async fn count_pending_recruits(pool: &SqlitePool) -> sqlx::Result<usize> {
    count_waiting(pool, "", PENDING_RECRUIT_WHERE).await
}

/// The statement behind the waiting counts, apart so the plan tests read the text the readers run.
fn waiting_count_sql(join: &str, waiting: &str) -> String {
    format!("SELECT COUNT(*) FROM proposals p {join} WHERE {waiting}")
}

async fn count_waiting(pool: &SqlitePool, join: &str, waiting: &str) -> sqlx::Result<usize> {
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(waiting_count_sql(join, waiting)))
        .fetch_one(pool)
        .await?;
    Ok(count as usize)
}

/// Every recruitment still waiting, and — for a director's prompt — the ones from one run.
pub async fn list_pending_recruits(
    pool: &SqlitePool,
    team_run_id: Option<&str>,
) -> sqlx::Result<Vec<Proposal>> {
    let rows = sqlx::query_as::<_, Proposal>(sqlx::AssertSqlSafe(format!(
        // The team run is named inside the payload, so the join reads it out of the JSON. The
        // director is who asks for a recruit; a pruned run or team leaves the context NULL.
        "SELECT p.id, p.kind, p.status, p.run_id, p.session_id, p.project_id, p.tool_name,
                p.reasoning, p.tool_input, p.read_from, p.created_at, p.decided_at,
                NULL AS job_id, NULL AS run_stage, NULL AS item_ordinal, NULL AS item_description,
                tr.id AS team_run_id, t.name AS team_name,
                substr(tr.request, 1, 600) AS team_request,
                COALESCE(d.name, t.director_agent_id) AS asked_by, NULL AS asked_for
         FROM proposals p
         LEFT JOIN team_runs tr ON tr.id = json_extract(p.tool_input, '$.team_run_id')
         LEFT JOIN teams t ON t.id = tr.team_id
         LEFT JOIN agents d ON d.id = t.director_agent_id
         WHERE {PENDING_RECRUIT_WHERE}
         ORDER BY p.id ASC"
    )))
    .fetch_all(pool)
    .await?;
    let Some(team_run_id) = team_run_id else {
        return Ok(rows);
    };
    // Filtered here rather than in SQL, because the run id lives inside the JSON payload and a
    // `LIKE` over it would match a name that happened to contain the id. Read back, compared, done —
    // the list is a handful of rows.
    Ok(rows
        .into_iter()
        .filter(|proposal| {
            proposal
                .tool_input
                .as_deref()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                .and_then(|payload| {
                    payload
                        .get("team_run_id")
                        .and_then(|value| value.as_str())
                        .map(str::to_owned)
                })
                .is_some_and(|named| named == team_run_id)
        })
        .collect())
}

/// The queue a person works through for departments.
///
/// A door of its own rather than a `kind` argument on `list_pending`, for the reason
/// `list_skipped_items` gives: those two lists are answered by different actions. `list_pending` is
/// work stopped mid-stride that `approve` lets through; this is work that will START when approved,
/// and the run that asked has usually finished by then.
pub async fn list_pending_team_actions(pool: &SqlitePool) -> sqlx::Result<Vec<Proposal>> {
    sqlx::query_as::<_, Proposal>(sqlx::AssertSqlSafe(format!(
        // Who asked lives on `team_actions`, not on the proposal: a NULL ordinal is the director,
        // anything else is the specialist working that item.
        "SELECT p.id, p.kind, p.status, p.run_id, p.session_id, p.project_id, p.tool_name,
                p.reasoning, p.tool_input, p.read_from, p.created_at, p.decided_at,
                NULL AS job_id, NULL AS run_stage, NULL AS item_ordinal, NULL AS item_description,
                tr.id AS team_run_id, t.name AS team_name,
                substr(tr.request, 1, 600) AS team_request,
                CASE WHEN a.ordinal IS NULL THEN COALESCE(d.name, t.director_agent_id)
                     ELSE COALESCE(g.name, i.agent_id) END AS asked_by,
                i.description AS asked_for
         FROM proposals p
         LEFT JOIN team_actions a ON a.proposal_id = p.id
         LEFT JOIN team_runs tr ON tr.id = a.team_run_id
         LEFT JOIN teams t ON t.id = tr.team_id
         LEFT JOIN agents d ON d.id = t.director_agent_id
         LEFT JOIN team_items i ON i.team_run_id = a.team_run_id AND i.ordinal = a.ordinal
         LEFT JOIN agents g ON g.id = i.agent_id
         WHERE {PENDING_TEAM_ACTION_WHERE}
         ORDER BY p.id ASC"
    )))
    .fetch_all(pool)
    .await
}

/// What makes a proposal a department action still waiting; shared with `count_pending_team_actions`.
const PENDING_TEAM_ACTION_WHERE: &str = "p.status = 'pending' AND p.kind = 'team-action'";

/// How many department actions are waiting — the badge's number.
///
/// `team_actions.proposal_id` is not unique, so the list's LEFT JOIN onto it can repeat a proposal
/// and the list's length counts that repeat; this keeps that one join so the two agree. The other
/// joins land on primary keys and neither filter nor multiply rows.
pub async fn count_pending_team_actions(pool: &SqlitePool) -> sqlx::Result<usize> {
    count_waiting(pool, TEAM_ACTION_JOIN, PENDING_TEAM_ACTION_WHERE).await
}

const TEAM_ACTION_JOIN: &str = "LEFT JOIN team_actions a ON a.proposal_id = p.id";

/// Whether a message already has a calendar proposal waiting on a decision.
///
/// Without this, every triage pass over the same `action` message would file another one, and the
/// per-project WIP brake would trip on a queue this feature generated by itself.
pub async fn calendar_proposal_pending_for(pool: &SqlitePool, email_id: i64) -> sqlx::Result<bool> {
    let needle = format!("\"email_id\":{email_id},");
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM proposals
          WHERE kind = 'calendar-event' AND status = 'pending' AND tool_input LIKE ?
          LIMIT 1",
    )
    .bind(format!("%{needle}%"))
    .fetch_optional(pool)
    .await?;
    Ok(found.is_some())
}

pub async fn get(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<Proposal>> {
    sqlx::query_as::<_, Proposal>(
        "SELECT id, kind, status, run_id, session_id, project_id, tool_name, reasoning,
                tool_input, read_from, created_at, decided_at,
                NULL AS job_id, NULL AS run_stage, NULL AS item_ordinal, NULL AS item_description
         FROM proposals WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

/// What makes a proposal an approval still waiting; shared with `count_pending`.
const PENDING_APPROVAL_WHERE: &str = "p.status = 'pending' AND p.kind = 'action-approval'";

/// How many approvals are waiting — the badge's number. The list's only join is a LEFT onto
/// `runs` by primary key, so it neither filters nor multiplies rows, and the JSON work is skipped.
pub async fn count_pending(pool: &SqlitePool) -> sqlx::Result<usize> {
    count_waiting(pool, "", PENDING_APPROVAL_WHERE).await
}

pub async fn list_pending(pool: &SqlitePool) -> sqlx::Result<Vec<Proposal>> {
    let mut rows = list_pending_rows(pool).await?;
    for row in &mut rows {
        row.segments = row
            .segments_json
            .as_deref()
            .and_then(|json| serde_json::from_str::<Vec<String>>(json).ok());
    }
    Ok(rows)
}

/// The worktree a run works in: its own, else its node's, else its job's, whichever is still live.
const LIVE_WORKTREE: &str = "SELECT {col} FROM worktrees w
         WHERE w.removed_at IS NULL
           AND ((w.owner_kind = 'run' AND w.owner_id = r.id)
             OR (w.owner_kind = 'item' AND w.owner_id = r.item_id)
             OR (w.owner_kind = 'job' AND w.owner_id = r.job_id))
         ORDER BY CASE w.owner_kind WHEN 'run' THEN 0 WHEN 'item' THEN 1 ELSE 2 END LIMIT 1";

async fn list_pending_rows(pool: &SqlitePool) -> sqlx::Result<Vec<Proposal>> {
    let worktree_path = LIVE_WORKTREE.replace("{col}", "w.path");
    let worktree_branch = LIVE_WORKTREE.replace("{col}", "w.branch");
    let worktree_root = LIVE_WORKTREE.replace("{col}", "w.project_root");
    sqlx::query_as::<_, Proposal>(sqlx::AssertSqlSafe(format!(
        // LEFT so a pruned run still lists. The prompt is cut to its opening, which is where a
        // task says what it is; the steps are the last few, each detail cut to a line or two.
        "SELECT p.id, p.kind, p.status, p.run_id, p.session_id, p.project_id, p.tool_name,
                p.reasoning, p.tool_input, p.read_from, p.created_at, p.decided_at,
                r.job_id AS job_id, NULL AS run_stage, NULL AS item_ordinal, NULL AS item_description,
                p.action_class, p.culprit_segment, p.culprit_reason, p.segments_json,
                r.mode AS run_mode,
                COALESCE(n.description, substr(r.prompt, 1, 120)) AS run_title,
                n.node_id AS node_id,
                ({worktree_branch}) AS branch,
                ({worktree_path}) AS worktree_path,
                COALESCE(j.project_root, ({worktree_root})) AS project_target,
                r.status AS run_status, r.cwd AS run_cwd, substr(r.prompt, 1, 600) AS run_prompt,
                CASE WHEN json_valid(r.tools_used) THEN (
                    SELECT json_group_array(json_object(
                               'name', json_extract(t.value, '$.name'),
                               'detail', substr(json_extract(t.value, '$.detail'), 1, 300)))
                    FROM (SELECT key, value FROM (
                              SELECT key, value FROM json_each(r.tools_used)
                              ORDER BY key DESC LIMIT 3)
                          ORDER BY key ASC) AS t
                ) END AS run_recent
         FROM proposals p
         LEFT JOIN runs r ON r.id = p.run_id
         LEFT JOIN job_nodes n ON n.id = r.item_id
         LEFT JOIN jobs j ON j.id = r.job_id
         WHERE {PENDING_APPROVAL_WHERE}
         ORDER BY p.id ASC"
    )))
    .fetch_all(pool)
    .await
}

/// The items a job put down overnight, still unread.
///
/// A separate door from `list_pending` rather than a `kind` parameter on it, because the two lists
/// are answered by different actions and mixing them would put a decision that resumes a run next
/// to one that resumes nothing. `list_pending` is a *queue*: everything in it is work stopped
/// mid-stride, and `approve` lets it through. This is a *record*: the work was never started, the
/// job moved on hours ago, and the only thing left to do with it is read it and put it away. Offered
/// through the same endpoint they would share an approve button, and `reject_proposal` guards on
/// `kind = 'action-approval'`, so half of it would answer 409 to a click that looked identical.
///
/// Newest first, unlike `list_pending`'s ascending order, and for the opposite reason: an approval
/// queue is worked front to back, and this is read the morning after.
pub async fn list_skipped_items(pool: &SqlitePool) -> sqlx::Result<Vec<Proposal>> {
    sqlx::query_as::<_, Proposal>(
        // LEFT so a pruned run still lists; the subquery keeps one run from duplicating a row.
        "SELECT p.id, p.kind, p.status, p.run_id, p.session_id, p.project_id, p.tool_name, p.reasoning, p.tool_input, p.read_from,
                p.created_at, p.decided_at, COALESCE(i.job_id, r.job_id) AS job_id,
                r.stage AS run_stage, i.ordinal AS item_ordinal, i.description AS item_description
         FROM proposals p
         LEFT JOIN runs r ON r.id = p.run_id
         LEFT JOIN job_nodes i ON i.id = (
             SELECT j.id FROM job_nodes j WHERE j.run_id = p.run_id ORDER BY j.id DESC LIMIT 1
         )
         WHERE p.status = 'pending' AND p.kind = 'skipped-item'
         ORDER BY p.id DESC",
    )
    .fetch_all(pool)
    .await
}

/// The kinds that are read and put away rather than decided.
///
/// Both name work that never happened and cannot be made to happen from here: a job item skipped
/// hours ago in a tree that has moved on, and an action the barrier refused in a turn that has
/// ended. Neither has anything to resume, which is what separates them from `action-approval`.
///
/// An allow-list and not "anything that is not an action-approval", so a sixth kind arriving later
/// has to say out loud that dismissing it is the right verb.
const DISMISSABLE_KINDS: [&str; 2] = ["skipped-item", "refused-action"];

/// Puts a skipped item away once it has been read.
///
/// Nothing else moves a `skipped-item` off `pending`, so without this the listing above only ever
/// grows and a list that cannot be cleared stops being read.
///
/// `dismissed`, not `rejected` or `approved`: neither of those is true. Nothing was proposed, so
/// there is nothing to refuse, and nothing runs on the way out — where `reject_proposal` also
/// releases the paused run's worktree, this touches no run at all. The job's own machinery released
/// everything when it skipped the item and carried on.
///
/// Reuses `RejectError` rather than growing a near-identical twin: the three cases a caller has to
/// tell apart — gone, already decided, and the database said no — are the same three.
pub async fn dismiss_skipped_item(pool: &SqlitePool, id: i64) -> Result<(), RejectError> {
    let proposal = get(pool, id).await?.ok_or(RejectError::NotFound)?;
    if !DISMISSABLE_KINDS.contains(&proposal.kind.as_str()) || proposal.status != "pending" {
        return Err(RejectError::NotPending);
    }
    // Compare-and-set, so a second dismissal racing this one is reported rather than answered 204.
    if !transition(pool, id, "dismissed", "dismissed by user").await? {
        return Err(RejectError::NotPending);
    }
    Ok(())
}

/// Add a line to a proposal's history without changing its status.
///
/// For a wheel request that was accepted and whose window then failed to open. The proposal is no
/// longer pending, so `transition` cannot carry the news, and the person needs to be told why the
/// window is not there. The event is written with the same status on both sides, which says
/// "nothing was decided here, something happened".
pub async fn note(pool: &SqlitePool, id: i64, note: &str) -> sqlx::Result<()> {
    let now = chrono::Utc::now().to_rfc3339();
    let Some(proposal) = get(pool, id).await? else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO proposal_events (proposal_id, from_status, to_status, note, at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(&proposal.status)
    .bind(&proposal.status)
    .bind(note)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn transition(
    pool: &SqlitePool,
    id: i64,
    to_status: &str,
    note: &str,
) -> sqlx::Result<bool> {
    let now = chrono::Utc::now().to_rfc3339();
    let mut transaction = pool.begin().await?;
    let transitioned =
        transition_in_transaction(&mut transaction, id, to_status, note, &now).await?;

    if !transitioned {
        return Ok(false);
    }

    transaction.commit().await?;
    Ok(true)
}

pub async fn transition_in_transaction(
    transaction: &mut Transaction<'_, Sqlite>,
    id: i64,
    to_status: &str,
    note: &str,
    at: &str,
) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "UPDATE proposals SET status = ?, decided_at = ? WHERE id = ? AND status = 'pending'",
    )
    .bind(to_status)
    .bind(at)
    .bind(id)
    .execute(&mut **transaction)
    .await?;

    if result.rows_affected() != 1 {
        return Ok(false);
    }

    sqlx::query(
        "INSERT INTO proposal_events (proposal_id, from_status, to_status, note, at)
         VALUES (?, 'pending', ?, ?, ?)",
    )
    .bind(id)
    .bind(to_status)
    .bind(note)
    .bind(at)
    .execute(&mut **transaction)
    .await?;

    crate::transition::record(
        &mut **transaction,
        "proposal",
        id,
        Some("pending"),
        to_status,
        "decided",
        None,
    )
    .await?;

    Ok(true)
}

/// The approval a stopped run was waiting on, closed by nobody's decision.
///
/// `expired` and not `rejected`: rejections are used as labels ("this action, no"), and owners
/// clearing proposals of runs that had already stopped would poison them. A rejection has to mean
/// the action; a run that went away means nothing about it.
///
/// The status column has no CHECK (`0010_proposals.sql`), so this needs no migration. Guarded on
/// `pending` like `transition`, so an answer that landed first keeps the last word.
pub async fn expire_for_run(pool: &SqlitePool, run_id: i64, note: &str) -> sqlx::Result<u64> {
    let now = chrono::Utc::now().to_rfc3339();
    let mut transaction = pool.begin().await?;
    let expired: Vec<i64> = sqlx::query_scalar(
        "UPDATE proposals SET status = 'expired', decided_at = ?
         WHERE run_id = ? AND kind = 'action-approval' AND status = 'pending'
         RETURNING id",
    )
    .bind(&now)
    .bind(run_id)
    .fetch_all(&mut *transaction)
    .await?;
    record_expiries(&mut transaction, &expired, note, &now).await?;
    transaction.commit().await?;
    Ok(expired.len() as u64)
}

/// The same close, at startup, for approvals whose run is no longer waiting on them — rows a
/// release or a job cancel left, or that a crash left between the run's status write and the
/// proposal's.
pub async fn expire_orphaned_approvals(pool: &SqlitePool) -> sqlx::Result<u64> {
    let now = chrono::Utc::now().to_rfc3339();
    let mut transaction = pool.begin().await?;
    let expired: Vec<i64> = sqlx::query_scalar(
        "UPDATE proposals SET status = 'expired', decided_at = ?
         WHERE kind = 'action-approval' AND status = 'pending'
           AND NOT EXISTS (
               SELECT 1 FROM runs
               WHERE runs.id = proposals.run_id AND runs.status = 'awaiting_approval')
         RETURNING id",
    )
    .bind(&now)
    .fetch_all(&mut *transaction)
    .await?;
    record_expiries(
        &mut transaction,
        &expired,
        "its run had stopped before anybody answered",
        &now,
    )
    .await?;
    transaction.commit().await?;
    Ok(expired.len() as u64)
}

pub(crate) async fn record_expiries(
    transaction: &mut Transaction<'_, Sqlite>,
    ids: &[i64],
    note: &str,
    at: &str,
) -> sqlx::Result<()> {
    for id in ids {
        sqlx::query(
            "INSERT INTO proposal_events (proposal_id, from_status, to_status, note, at)
             VALUES (?, 'pending', 'expired', ?, ?)",
        )
        .bind(id)
        .bind(note)
        .bind(at)
        .execute(&mut **transaction)
        .await?;
        crate::transition::record(
            &mut **transaction,
            "proposal",
            id,
            Some("pending"),
            "expired",
            "expired",
            None,
        )
        .await?;
    }
    Ok(())
}

// Reject = discard: reject the pending proposal and discard its paused run.
pub async fn reject_proposal(pool: &SqlitePool, id: i64) -> Result<(), RejectError> {
    let proposal = get(pool, id).await?.ok_or(RejectError::NotFound)?;
    if proposal.kind != "action-approval" || proposal.status != "pending" {
        return Err(RejectError::NotPending);
    }
    // `transition` is a compare-and-set and returns false when the proposal is no longer pending.
    // Ignoring that would answer 204 to a rejection that lost the race to a concurrent approve,
    // telling the user their refusal landed while the resume run executes the action they refused.
    // Report the loss instead of hiding it.
    if !transition(pool, id, "rejected", "rejected by user").await? {
        return Err(RejectError::NotPending);
    }
    if let Some(run_id) = proposal.run_id {
        crate::execution::worktree::release(pool, run_id).await?;
    }
    Ok(())
}

/// Records a class-scoped authorization for a resume run — test fixture only.
///
/// Production does not call this and must not start: `resume_approved_run` inlines the same INSERT
/// inside its transaction, because the grant has to land atomically with the supersede, the resume
/// row, and the proposal's approval. A standalone helper is a second, non-atomic way to do the same
/// thing, so `#[cfg(test)]` keeps it available to the tests that need to mint a grant while making
/// it unavailable to anything else.
#[cfg(any(test, feature = "testkit"))]
pub async fn grant_action(
    pool: &SqlitePool,
    resume_run_id: i64,
    tool_name: &str,
    action_class: Option<&str>,
    proposal_id: i64,
) -> sqlx::Result<()> {
    let now = chrono::Utc::now().to_rfc3339();
    sqlx::query(
        "INSERT INTO action_grants (run_id, tool_name, action_class, proposal_id, created_at, consumed_at)
         VALUES (?, ?, ?, ?, ?, NULL)",
    )
    .bind(resume_run_id)
    .bind(tool_name)
    .bind(action_class)
    .bind(proposal_id)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Whether this run's grant covers `action_class`. `Ok(true)` iff it does.
///
/// The grant is scoped to a class and lasts the run, not a single call. What the human agreed to is
/// a kind of action: keyed on the exact input they read, an approval of `git push origin main`
/// parked the resume again on `git push origin other` — the same decision asked twice. Keyed on the
/// tool alone it would be worse, since `tool_name` is the constant `"Bash"` for every shell action.
/// The class is the only key that is neither.
///
/// `consumed_at` records the FIRST use and is an audit stamp, not a fuse: `COALESCE` keeps the
/// original timestamp, so the row says when the authorization began rather than when it was last
/// exercised. A class the grant does not cover matches no row, so an unauthorized attempt leaves
/// even that stamp alone.
///
/// `=` never matches NULL, so a pre-0055 grant — minted under the tool_input rule, unable to say
/// which class it stood for — authorizes nothing at all.
///
/// Invariant: this never lifts a `deny`, because the caller only reaches it for a
/// `pending_approval`.
///
/// `queued_request_id IS NULL` excludes the rows that record a TAKEOVER (migration 0054) rather than
/// an authorization. Covering a class for the rest of the run, a takeover row would authorize an
/// open-ended number of actions — every merge the run cared to attempt, off the back of a row
/// minted to say the queue had taken merging away from it.
/// The authorization this run was resumed with and never used, if there is one.
///
/// A resume exists to carry out one action a human agreed to. `grant_covers_class` stamps
/// `consumed_at` the first time that action is attempted, so a grant still NULL when the run reaches
/// its end says the run finished without ever doing the thing it was resumed for.
///
/// A resumed run can refuse the instruction it was given, ask a question nobody reads, and still be
/// recorded `completed`, `exit_code: 0`, `gate_status: passed` — green precisely because the tree
/// was untouched. A run that continued consumed its grant; one that did not never touched it.
///
/// A takeover row (`queued_request_id IS NOT NULL`) authorizes nothing and is never consumed by
/// design, so it is excluded — otherwise every queued merge would report itself as work not done.
pub async fn unconsumed_grant(
    pool: &SqlitePool,
    run_id: i64,
) -> sqlx::Result<Option<(String, i64)>> {
    sqlx::query_as::<_, (String, i64)>(
        "SELECT tool_name, proposal_id FROM action_grants
         WHERE run_id = ? AND consumed_at IS NULL AND queued_request_id IS NULL",
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await
}

pub async fn grant_covers_class(
    pool: &SqlitePool,
    run_id: i64,
    action_class: &str,
) -> sqlx::Result<bool> {
    let now = chrono::Utc::now().to_rfc3339();
    // SQLite counts a row the UPDATE matched as affected even when `COALESCE` wrote back the value
    // already there, which is what lets the second and later actions of a covered class read as
    // authorized rather than as a missing grant.
    let result = sqlx::query(
        "UPDATE action_grants SET consumed_at = COALESCE(consumed_at, ?)
         WHERE run_id = ? AND action_class = ? AND queued_request_id IS NULL",
    )
    .bind(&now)
    .bind(run_id)
    .bind(action_class)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// The key a person's "not this action" is stored under — SHA-256 of the tool's name
/// and of what the action DOES, not of every byte the agent sent. The input arrives as the hook
/// serialises it (`payload.tool_input.to_string()`), which is the same text `pause_for_approval`
/// stores on the proposal, so the decline and the hook start from the same bytes.
///
/// For `Bash` and `PowerShell` the action is the `command` string alone. For every other tool it
/// is the input without its `description` key, as canonical JSON (`serde_json` is built without
/// `preserve_order`, so `Value`'s map is a `BTreeMap` and `to_string()` writes sorted keys). The
/// agent rewrites `description` on every attempt ("Push the branch", then "Push again"), so a
/// hash over it would almost never match a real retry (the judge strips it for the same reason). An input that is not JSON is hashed as it came. A unit separator between name
/// and key, so no split of the two can produce another pair's bytes.
pub fn action_hash(tool_name: &str, tool_input: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(tool_name.as_bytes());
    hasher.update([0x1f]);
    hasher.update(action_key(tool_name, tool_input).as_bytes());
    format!("{:x}", hasher.finalize())
}

fn action_key(tool_name: &str, tool_input: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(tool_input) else {
        return tool_input.to_owned();
    };
    if matches!(tool_name, "Bash" | "PowerShell")
        && let Some(command) = value.get("command").and_then(serde_json::Value::as_str)
    {
        return command.to_owned();
    }
    if let Some(map) = value.as_object_mut() {
        map.remove("description");
    }
    value.to_string()
}

/// Records the decline inside the transaction that continues the run. `OR IGNORE`
/// because the only way to meet the UNIQUE is a second decline of the same action in the same
/// lineage, and the mark it would write is the one already there.
pub async fn record_declined_action_on(
    conn: &mut sqlx::SqliteConnection,
    lineage_root_id: i64,
    tool_name: &str,
    tool_input: Option<&str>,
    proposal_id: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT OR IGNORE INTO declined_actions (lineage_root_id, tool_input_hash, proposal_id, created_at)
         VALUES (?, ?, ?, ?)",
    )
    .bind(lineage_root_id)
    .bind(action_hash(tool_name, tool_input.unwrap_or_default()))
    .bind(proposal_id)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(conn)
    .await?;
    Ok(())
}

/// Whether a person already declined this exact action in this lineage. One read by
/// the unique index, on the hook's path. The same `action_hash` as the decline, so a retry whose
/// `description` changed is still the same action.
pub async fn declined_in_lineage(
    pool: &SqlitePool,
    lineage_root_id: i64,
    tool_name: &str,
    tool_input: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM declined_actions
                        WHERE lineage_root_id = ? AND tool_input_hash = ?)",
    )
    .bind(lineage_root_id)
    .bind(action_hash(tool_name, tool_input))
    .fetch_one(pool)
    .await
}

/// The queued request that already has this action, if the approval handed it to the queue instead
/// of back to the run (migration 0054).
///
/// It consumes NOTHING: this is a standing fact about where the work went, and it has to answer
/// identically however many times a run asks. A run that gets a different answer on its second
/// attempt would be one that could wait out the refusal.
///
/// Keyed on the exact `tool_input`, and deliberately NOT on the class key that `action_grants`
/// uses (migration 0055). A class is the right scope for "what did the human agree to", because
/// they agreed to a kind of action. It is the wrong scope for "where did this action go": one
/// merge was queued as one request, and answering for the whole class would tell a run attempting
/// a SECOND merge that it is already queued when nothing of the sort happened.
///
/// **The two must never both match the same row**, which is what the `IS NULL` / `IS NOT NULL` pair
/// buys: the row minted to record the takeover would otherwise be a grant authorising the very
/// action it records having taken away.
pub async fn matching_queued_request(
    pool: &SqlitePool,
    run_id: i64,
    tool_name: &str,
    tool_input: &str,
) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar(
        "SELECT queued_request_id FROM action_grants
          WHERE run_id = ? AND tool_name = ? AND tool_input IS ? AND queued_request_id IS NOT NULL",
    )
    .bind(run_id)
    .bind(tool_name)
    .bind(tool_input)
    .fetch_optional(pool)
    .await
}

/// Refuses only the action and lets the run continue without it, returning the resumed run's id.
/// Only for a pending `action-approval` of a run outside a job; uncancellable because it commits a
/// transaction and only then launches the continued run. Shared by the HTTP route and the
/// Waiting `choose` route.
pub async fn decline_action_and_label(
    state: &crate::state::AppState,
    id: i64,
) -> Result<i64, (axum::http::StatusCode, String)> {
    use axum::http::StatusCode;
    let proposal = crate::proposals::get(&state.pool, id)
        .await
        .map_err(|error| {
            tracing::warn!(proposal_id = id, %error, "reading a proposal to decline failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "the proposal could not be read".to_owned(),
            )
        })?
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("there is no proposal {id}")))?;
    let pool = state.pool.clone();
    let state = state.clone();
    match crate::door::uncancellable(async move { crate::execution::runs::decline_action(&state, id).await })
        .await
        .map_err(|status| (status, "the decline task did not finish".to_owned()))?
    {
        Ok(run_id) => {
            // Declining only the action is the label `explain` of the park it answered.
            if let Some(proposal_run_id) = proposal.run_id {
                crate::judge::resolve_review::label_from_decision(
                    &pool,
                    proposal_run_id,
                    proposal.tool_input.as_deref(),
                    crate::judge::resolve_review::PersonsDecision::Decline,
                )
                .await;
            }
            Ok(run_id)
        }
        Err(crate::execution::runs::ResumeError::ProposalNotFound) => {
            Err((StatusCode::NOT_FOUND, format!("there is no proposal {id}")))
        }
        Err(crate::execution::runs::ResumeError::ProposalNotPending) => Err((
            StatusCode::CONFLICT,
            "this proposal has already been decided".to_owned(),
        )),
        Err(crate::execution::runs::ResumeError::BelongsToAJob) => Err((
            StatusCode::CONFLICT,
            "this run is a job's node; approve or reject it, and the job's own policy decides the rest"
                .to_owned(),
        )),
        Err(crate::execution::runs::ResumeError::NotResumable(reason)) => Err((
            StatusCode::CONFLICT,
            format!("this run cannot continue: {reason}"),
        )),
        Err(crate::execution::runs::ResumeError::Braked(reason)) => Err((
            StatusCode::CONFLICT,
            format!("this run cannot continue: {reason}"),
        )),
        Err(crate::execution::runs::ResumeError::Db(error)) => {
            tracing::warn!(proposal_id = id, %error, "declining an action failed");
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "the decline could not be recorded".to_owned(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_pool() -> sqlx::SqlitePool {
        crate::testdb::fresh_pool().await
    }

    async fn parked_run(pool: &sqlx::SqlitePool, status: &str) -> (i64, i64) {
        let run_id = sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, mode, created_at)
             VALUES ('project-a', 'do the thing', ?, 'worktree', '2026-09-27T00:00:00Z')",
        )
        .bind(status)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let proposal_id = create_action_approval(
            pool,
            run_id,
            None,
            Some("project-a"),
            "Bash",
            "unrecognized command",
            Some("git push origin main"),
        )
        .await
        .unwrap();
        (run_id, proposal_id)
    }

    /// Rejecting still ends the run; only the decline door continues it.
    #[tokio::test]
    async fn rejecting_still_ends_the_run() {
        let pool = test_pool().await;
        let run_id = sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, mode, created_at)
             VALUES ('project-a', 'x', 'awaiting_approval', 'worktree', '2026-09-27T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let proposal_id = create_action_approval(
            &pool,
            run_id,
            None,
            Some("project-a"),
            "Bash",
            "r",
            Some("{}"),
        )
        .await
        .unwrap();
        reject_proposal(&pool, proposal_id).await.unwrap();
        let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "cancelled");
    }

    /// The agent rewrites `description` on every attempt,
    /// so the mark ignores it — for a shell tool only the command counts, for any other tool the
    /// input without `description`, whatever the key order.
    #[test]
    fn a_retry_with_another_description_is_the_same_action() {
        let bash = |command: &str, description: &str| {
            serde_json::json!({ "command": command, "description": description }).to_string()
        };
        assert_eq!(
            action_hash("Bash", &bash("git push origin HEAD", "Push the branch")),
            action_hash(
                "Bash",
                &bash("git push origin HEAD", "Push again, it failed")
            )
        );
        assert_ne!(
            action_hash("Bash", &bash("git push origin HEAD", "d")),
            action_hash("Bash", &bash("git push --force origin HEAD", "d"))
        );
        assert_ne!(
            action_hash("Bash", &bash("x", "d")),
            action_hash("PowerShell", &bash("x", "d")),
            "the tool is part of the action"
        );
        assert_eq!(
            action_hash(
                "Write",
                r#"{"file_path":"a.py","content":"x","description":"one"}"#
            ),
            action_hash(
                "Write",
                r#"{"content":"x","file_path":"a.py","description":"two"}"#
            )
        );
        assert_ne!(
            action_hash("Write", r#"{"file_path":"a.py","content":"x"}"#),
            action_hash("Write", r#"{"file_path":"a.py","content":"y"}"#)
        );
    }

    /// A run released while it waited leaves no pending approval behind, and the
    /// event log says why it closed.
    #[tokio::test]
    async fn a_released_run_expires_its_pending_approval() {
        let pool = test_pool().await;
        let (run_id, proposal_id) = parked_run(&pool, "awaiting_approval").await;

        crate::execution::worktree::release(&pool, run_id)
            .await
            .unwrap();

        let proposal = get(&pool, proposal_id).await.unwrap().unwrap();
        assert_eq!(proposal.status, "expired");
        let events: Vec<(String, String)> = sqlx::query_as(
            "SELECT from_status, to_status FROM proposal_events WHERE proposal_id = ? ORDER BY id",
        )
        .bind(proposal_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            events.last().unwrap(),
            &("pending".to_owned(), "expired".to_owned())
        );
    }

    /// Approving and rejecting are untouched: a rejection stays a rejection, and expiring
    /// afterwards finds nothing left to expire.
    #[tokio::test]
    async fn a_rejection_is_still_a_rejection() {
        let pool = test_pool().await;
        let (_run_id, proposal_id) = parked_run(&pool, "awaiting_approval").await;

        reject_proposal(&pool, proposal_id).await.unwrap();

        assert_eq!(
            get(&pool, proposal_id).await.unwrap().unwrap().status,
            "rejected"
        );
    }

    /// Rows left behind before this existed are healed at startup, and a run still waiting keeps
    /// its question.
    #[tokio::test]
    async fn startup_expires_approvals_whose_run_is_no_longer_waiting() {
        let pool = test_pool().await;
        let (_gone, orphan) = parked_run(&pool, "cancelled").await;
        let (_waiting, live) = parked_run(&pool, "awaiting_approval").await;

        assert_eq!(expire_orphaned_approvals(&pool).await.unwrap(), 1);

        assert_eq!(get(&pool, orphan).await.unwrap().unwrap().status, "expired");
        assert_eq!(get(&pool, live).await.unwrap().unwrap().status, "pending");
    }

    /// The distinction the run record was missing: resumed and acted, against resumed and did not.
    ///
    /// Both runs end `completed` with exit 0, and no field on `runs` separates them. The grant does:
    /// `grant_covers_class` stamps `consumed_at` on the first attempt, so a grant still NULL at the
    /// end is a resume that never carried out its work.
    #[tokio::test]
    async fn a_grant_the_resumed_run_never_used_is_reported_and_one_it_used_is_not() {
        let pool = test_pool().await;
        grant_action(&pool, 900, "Bash", Some("write-local"), 61)
            .await
            .unwrap();
        grant_action(&pool, 901, "Bash", Some("write-local"), 62)
            .await
            .unwrap();

        // 901 attempts the action it was resumed for; 900 finishes without ever trying.
        assert!(grant_covers_class(&pool, 901, "write-local").await.unwrap());

        assert_eq!(
            unconsumed_grant(&pool, 900).await.unwrap(),
            Some(("Bash".to_string(), 61)),
            "a resume that never attempted its action must be reportable"
        );
        assert_eq!(
            unconsumed_grant(&pool, 901).await.unwrap(),
            None,
            "a resume that did the work must not be reported as if it had not"
        );
        assert_eq!(
            unconsumed_grant(&pool, 902).await.unwrap(),
            None,
            "a run that was never resumed has no work to have skipped"
        );
    }

    #[tokio::test]
    async fn create_pending_proposal_records_row_and_initial_event() {
        let pool = test_pool().await;

        let id = create_action_approval(
            &pool,
            1,
            Some("s1"),
            Some("p"),
            "Bash",
            "push needs approval",
            Some(r#"{"command":"git push"}"#),
        )
        .await
        .unwrap();

        let proposal = get(&pool, id).await.unwrap().unwrap();
        assert_eq!(proposal.kind, "action-approval");
        assert_eq!(proposal.status, "pending");
        assert_eq!(proposal.run_id, Some(1));
        assert_eq!(proposal.session_id.as_deref(), Some("s1"));
        assert_eq!(proposal.tool_name.as_deref(), Some("Bash"));
        assert!(!proposal.reasoning.is_empty());
        assert_eq!(proposal.decided_at, None);

        let events = sqlx::query_scalar::<_, String>(
            "SELECT to_status FROM proposal_events WHERE proposal_id = ? ORDER BY id ASC",
        )
        .bind(id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(events, vec!["pending".to_string()]);
    }

    #[tokio::test]
    async fn dedup_rejects_a_second_open_proposal_for_the_same_run() {
        let pool = test_pool().await;

        create_action_approval(
            &pool,
            7,
            Some("s7"),
            Some("p"),
            "Bash",
            "first approval",
            None,
        )
        .await
        .unwrap();

        let duplicate = create_action_approval(
            &pool,
            7,
            Some("s7"),
            Some("p"),
            "Bash",
            "second approval",
            None,
        )
        .await;

        assert!(duplicate.is_err());
    }

    #[tokio::test]
    async fn transition_pending_to_approved_appends_event_and_sets_decided_at() {
        let pool = test_pool().await;
        let id = create_action_approval(
            &pool,
            20,
            Some("s20"),
            Some("p"),
            "Bash",
            "approval required",
            None,
        )
        .await
        .unwrap();

        assert!(
            transition(&pool, id, "approved", "user approved")
                .await
                .unwrap()
        );

        let proposal = get(&pool, id).await.unwrap().unwrap();
        assert_eq!(proposal.status, "approved");
        assert!(proposal.decided_at.is_some());

        let events = sqlx::query_as::<_, (Option<String>, String, String)>(
            "SELECT from_status, to_status, note FROM proposal_events WHERE proposal_id = ? ORDER BY id ASC",
        )
        .bind(id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].0, None);
        assert_eq!(events[0].1, "pending");
        assert_eq!(events[1].0.as_deref(), Some("pending"));
        assert_eq!(events[1].1, "approved");
        assert_eq!(events[1].2, "user approved");
    }

    #[tokio::test]
    async fn transition_of_a_missing_or_non_pending_proposal_is_false() {
        let pool = test_pool().await;

        assert!(
            !transition(&pool, 999_999, "approved", "missing")
                .await
                .unwrap()
        );

        let id = create_action_approval(
            &pool,
            30,
            Some("s30"),
            Some("p"),
            "Bash",
            "approval required",
            None,
        )
        .await
        .unwrap();
        assert!(
            transition(&pool, id, "approved", "user approved")
                .await
                .unwrap()
        );
        assert!(!transition(&pool, id, "rejected", "too late").await.unwrap());
    }

    #[tokio::test]
    async fn list_pending_returns_only_pending_action_approvals_ordered() {
        let pool = test_pool().await;

        let first = create_action_approval(
            &pool,
            10,
            Some("s10"),
            Some("p"),
            "Bash",
            "first pending",
            None,
        )
        .await
        .unwrap();
        let second = create_action_approval(
            &pool,
            11,
            Some("s11"),
            Some("p"),
            "Bash",
            "second pending",
            None,
        )
        .await
        .unwrap();
        let rejected = create_action_approval(
            &pool,
            12,
            Some("s12"),
            Some("p"),
            "Bash",
            "will be rejected",
            None,
        )
        .await
        .unwrap();
        assert!(
            transition(&pool, rejected, "rejected", "user rejected")
                .await
                .unwrap()
        );

        let pending = list_pending(&pool).await.unwrap();
        assert_eq!(
            pending
                .iter()
                .map(|proposal| proposal.id)
                .collect::<Vec<_>>(),
            vec![first, second]
        );
        assert!(
            pending
                .iter()
                .all(|proposal| proposal.kind == "action-approval" && proposal.status == "pending")
        );
    }

    /// An approval is decided on what the action is for, so the queue carries the run behind it:
    /// its state, its directory, how its prompt opens, and its last three steps in order.
    #[tokio::test]
    async fn a_parked_line_stores_its_culprit_and_lists_it_with_the_run_context() {
        let pool = test_pool().await;
        sqlx::query(
            "INSERT INTO jobs (id, project_id, project_root, status, max_items, created_at)
             VALUES (7, 'p', 'C:/repo', 'implementing', 3, '2026-11-12T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO job_nodes (id, job_id, node_id, ordinal, description, status)
             VALUES (5, 7, 'implement', 1, 'wire the store', 'running')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let run_id = sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, mode, created_at, job_id, item_id)
             VALUES ('p', 'do it', 'awaiting_approval', 'worktree', '2026-11-12T00:00:00Z', 7, 5)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        sqlx::query(
            "INSERT INTO worktrees (owner_kind, owner_id, project_id, project_root, path, branch, created_at)
             VALUES ('job', 7, 'p', 'C:/repo', 'C:/repo/.wt/job-7', 'job/7', '2026-11-12T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let park = ParkContext {
            action_class: Some("git-push".into()),
            culprit_segment: Some("git push origin main".into()),
            culprit_reason: Some("pushes to a remote".into()),
            segments: vec!["cargo fmt".into(), "git push origin main".into()],
        };

        create_action_approval_with_context(
            &pool,
            run_id,
            Some("s"),
            Some("p"),
            "Bash",
            "held",
            None,
            &park,
        )
        .await
        .unwrap();

        let listed = list_pending(&pool).await.unwrap();
        let json = serde_json::to_value(&listed[0]).unwrap();
        assert_eq!(json["action_class"], "git-push");
        assert_eq!(json["culprit_segment"], "git push origin main");
        assert_eq!(json["culprit_reason"], "pushes to a remote");
        assert_eq!(
            json["segments"],
            serde_json::json!(["cargo fmt", "git push origin main"])
        );
        assert_eq!(json["run_mode"], "worktree");
        assert_eq!(json["run_title"], "wire the store");
        assert_eq!(json["job_id"], 7);
        assert_eq!(json["node_id"], "implement");
        assert_eq!(json["branch"], "job/7");
        assert_eq!(json["worktree_path"], "C:/repo/.wt/job-7");
        assert_eq!(json["project_target"], "C:/repo");
        assert!(json.get("segments_json").is_none());
    }

    #[tokio::test]
    async fn an_old_row_lists_with_nulls_for_the_new_fields() {
        let pool = test_pool().await;
        let run_id = sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, mode, created_at)
             VALUES ('p', 'old', 'awaiting_approval', 'worktree', '2026-09-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        sqlx::query(
            "INSERT INTO proposals (kind, status, run_id, tool_name, reasoning, created_at)
             VALUES ('action-approval', 'pending', ?, 'Bash', 'old', '2026-09-01T00:00:00Z')",
        )
        .bind(run_id)
        .execute(&pool)
        .await
        .unwrap();

        let listed = list_pending(&pool).await.unwrap();
        let json = serde_json::to_value(&listed[0]).unwrap();

        for field in [
            "action_class",
            "culprit_segment",
            "culprit_reason",
            "segments",
            "job_id",
            "node_id",
            "branch",
            "worktree_path",
            "project_target",
        ] {
            assert!(json[field].is_null(), "{field} should be null: {json}");
        }
    }

    #[tokio::test]
    async fn the_approval_queue_says_what_the_run_was_doing() {
        let pool = test_pool().await;
        let steps = (1..=5)
            .map(|n| format!(r#"{{"name":"Bash","detail":"step {n}","result":"ok"}}"#))
            .collect::<Vec<_>>()
            .join(",");
        let run = sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, mode, cwd, tools_used, created_at)
             VALUES ('p', 'Fix the checkout total', 'awaiting_approval', 'worktree',
                     'C:/w/run-1', ?, '2026-10-10T00:00:00Z')",
        )
        .bind(format!("[{steps}]"))
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        create_action_approval(&pool, run, Some("s"), Some("p"), "Bash", "held", None)
            .await
            .unwrap();
        create_action_approval(&pool, 999_999, None, Some("p"), "Bash", "pruned", None)
            .await
            .unwrap();

        let pending = list_pending(&pool).await.unwrap();
        let asked = &pending[0];
        assert_eq!(asked.run_status.as_deref(), Some("awaiting_approval"));
        assert_eq!(asked.run_cwd.as_deref(), Some("C:/w/run-1"));
        assert_eq!(asked.run_prompt.as_deref(), Some("Fix the checkout total"));
        let recent: serde_json::Value =
            serde_json::from_str(asked.run_recent.as_deref().unwrap()).unwrap();
        let details: Vec<&str> = recent
            .as_array()
            .unwrap()
            .iter()
            .map(|step| step["detail"].as_str().unwrap())
            .collect();
        assert_eq!(details, vec!["step 3", "step 4", "step 5"]);
        assert_eq!(pending[1].run_status, None);
        assert_eq!(pending[1].run_recent, None);
    }

    #[tokio::test]
    async fn deciding_and_expiring_a_proposal_each_leave_one_transition() {
        let pool = test_pool().await;
        let decided = create_action_approval(&pool, 10, None, Some("p"), "Bash", "asked", None)
            .await
            .unwrap();
        let expired = create_action_approval(&pool, 11, None, Some("p"), "Bash", "asked", None)
            .await
            .unwrap();
        for _ in 0..2 {
            let now = chrono::Utc::now().to_rfc3339();
            let mut tx = crate::storage::begin_write(&pool).await.unwrap();
            transition_in_transaction(&mut tx, decided, "rejected", "no", &now)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            expire_for_run(&pool, 11, "gone").await.unwrap();
        }
        let moves: Vec<(String, Option<String>, String)> =
            crate::transition::list_since(&pool, 0, 20)
                .await
                .unwrap()
                .into_iter()
                .filter(|moved| moved.entity_kind == "proposal")
                .map(|moved| (moved.entity_id, moved.from_state, moved.to_state))
                .collect();
        assert_eq!(
            moves,
            vec![
                (
                    decided.to_string(),
                    Some("pending".into()),
                    "rejected".into()
                ),
                (
                    expired.to_string(),
                    Some("pending".into()),
                    "expired".into()
                ),
            ]
        );
    }

    async fn seed_department(pool: &sqlx::SqlitePool) {
        for (id, name) in [("dir", "Ana"), ("spec", "Rui")] {
            sqlx::query(
                "INSERT INTO agents (id, name, speciality, prompt, engine, capabilities,
                                     created_at, updated_at)
                 VALUES (?, ?, 's', 'p', 'claude', '[]', '2026-10-10T00:00:00Z',
                         '2026-10-10T00:00:00Z')",
            )
            .bind(id)
            .bind(name)
            .execute(pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO teams (id, name, mission, director_agent_id, max_rounds, max_parallel,
                                created_at, updated_at)
             VALUES ('fin', 'Finance', 'm', 'dir', 3, 3, '2026-10-10T00:00:00Z',
                     '2026-10-10T00:00:00Z')",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO team_runs (id, team_id, request, workspace, token, state,
                                    created_at, updated_at)
             VALUES ('tr-1', 'fin', 'Reconcile October', 'w', 't', 'running',
                     '2026-10-10T00:00:00Z', '2026-10-10T00:00:00Z')",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO team_items (team_run_id, ordinal, round, agent_id, description, state)
             VALUES ('tr-1', 4, 1, 'spec', 'match the statement', 'running')",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    async fn team_action(pool: &sqlx::SqlitePool, ordinal: Option<i64>) -> i64 {
        let now = "2026-10-10T00:00:00Z";
        let mut transaction = pool.begin().await.unwrap();
        let id =
            create_team_action_in_transaction(&mut transaction, "send_email", "why", "{}", now)
                .await
                .unwrap();
        sqlx::query(
            "INSERT INTO team_actions
               (team_run_id, ordinal, kind, payload, why, proposal_id, state, created_at)
             VALUES ('tr-1', ?, 'send_email', '{}', 'why', ?, 'pending', ?)",
        )
        .bind(ordinal)
        .bind(id)
        .bind(now)
        .execute(&mut *transaction)
        .await
        .unwrap();
        transaction.commit().await.unwrap();
        id
    }

    /// A department's request is decided on who asked and what for, so both listings carry the
    /// team, the run's request and the asker — the director, or the specialist working the item.
    #[tokio::test]
    async fn department_requests_say_which_team_and_who_asked() {
        let pool = test_pool().await;
        seed_department(&pool).await;
        let from_director = team_action(&pool, None).await;
        let from_specialist = team_action(&pool, Some(4)).await;

        let actions = list_pending_team_actions(&pool).await.unwrap();
        assert_eq!(
            actions.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![from_director, from_specialist]
        );
        assert_eq!(actions[0].team_name.as_deref(), Some("Finance"));
        assert_eq!(actions[0].team_run_id.as_deref(), Some("tr-1"));
        assert_eq!(
            actions[0].team_request.as_deref(),
            Some("Reconcile October")
        );
        assert_eq!(actions[0].asked_by.as_deref(), Some("Ana"));
        assert_eq!(actions[0].asked_for, None);
        assert_eq!(actions[1].asked_by.as_deref(), Some("Rui"));
        assert_eq!(actions[1].asked_for.as_deref(), Some("match the statement"));

        sqlx::query(
            "INSERT INTO proposals (kind, status, tool_name, reasoning, tool_input, created_at)
             VALUES ('agent-recruit', 'pending', 'tax', 'need VAT', ?, '2026-10-10T00:00:00Z')",
        )
        .bind(r#"{"team_run_id":"tr-1","name":"tax analyst"}"#)
        .execute(&pool)
        .await
        .unwrap();
        let recruits = list_pending_recruits(&pool, None).await.unwrap();
        assert_eq!(recruits[0].team_name.as_deref(), Some("Finance"));
        assert_eq!(recruits[0].asked_by.as_deref(), Some("Ana"));
        assert_eq!(
            recruits[0].team_request.as_deref(),
            Some("Reconcile October")
        );
    }

    /// The two listings must not leak into each other. `list_pending` is a queue somebody works
    /// through; this is a record somebody reads. A `skipped-item` appearing in the queue would be
    /// offered an approve button that resumes nothing, and an action approval appearing here would
    /// be offered a dismiss that abandons a run still holding a worktree.
    #[tokio::test]
    async fn the_skipped_items_listing_and_the_approval_queue_stay_apart() {
        let pool = test_pool().await;

        let approval =
            create_action_approval(&pool, 10, Some("s10"), Some("p"), "Bash", "asked", None)
                .await
                .unwrap();
        let older =
            create_skipped_item(&pool, 11, Some("s11"), Some("p"), "Bash", "set aside", None)
                .await
                .unwrap();
        let newer = create_skipped_item(
            &pool,
            12,
            Some("s12"),
            Some("p"),
            "Bash",
            "set aside later",
            None,
        )
        .await
        .unwrap();

        let skipped = list_skipped_items(&pool).await.unwrap();
        // Newest first: this is read the morning after, not worked front to back.
        assert_eq!(
            skipped.iter().map(|p| p.id).collect::<Vec<_>>(),
            vec![newer, older]
        );

        let queue = list_pending(&pool).await.unwrap();
        assert_eq!(
            queue.iter().map(|p| p.id).collect::<Vec<_>>(),
            vec![approval]
        );
    }

    #[tokio::test]
    async fn dismissing_a_skipped_item_takes_it_off_the_listing_once() {
        let pool = test_pool().await;
        let id = create_skipped_item(&pool, 11, Some("s11"), Some("p"), "Bash", "set aside", None)
            .await
            .unwrap();

        dismiss_skipped_item(&pool, id).await.unwrap();

        assert!(list_skipped_items(&pool).await.unwrap().is_empty());
        // A second dismissal lost the race and is told so, rather than being answered 204 for a
        // change it did not make.
        assert!(matches!(
            dismiss_skipped_item(&pool, id).await,
            Err(RejectError::NotPending)
        ));
    }

    /// Dismiss is not a third spelling of reject. An action approval holds a paused run and a
    /// worktree, and putting it away without releasing either is how a project loses its
    /// exclusivity slot until somebody restarts the daemon.
    #[tokio::test]
    async fn dismiss_refuses_anything_that_is_not_a_skipped_item() {
        let pool = test_pool().await;
        let approval =
            create_action_approval(&pool, 10, Some("s10"), Some("p"), "Bash", "asked", None)
                .await
                .unwrap();

        assert!(matches!(
            dismiss_skipped_item(&pool, approval).await,
            Err(RejectError::NotPending)
        ));
        assert!(matches!(
            dismiss_skipped_item(&pool, 999_999).await,
            Err(RejectError::NotFound)
        ));
        // Still in the queue, still pending, still holding whatever it was holding.
        assert_eq!(list_pending(&pool).await.unwrap().len(), 1);
    }

    /// A refusal names the project of the run that hit it, and no project when that run had none.
    ///
    /// The second half is the case that must not be invented: a chat's run has no project, and
    /// neither does its refusal.
    #[tokio::test]
    async fn a_refused_action_belongs_to_its_runs_project_and_to_none_without_one() {
        let pool = test_pool().await;
        sqlx::query("INSERT INTO autopilot_state (project_id, mode) VALUES ('nucleos', 'shadow')")
            .execute(&pool)
            .await
            .unwrap();
        let in_a_project = sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, mode, created_at)
             VALUES ('nucleos', 'a job node', 'running', 'worktree', '2026-09-13T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let in_no_project = sqlx::query(
            "INSERT INTO runs (prompt, status, mode, created_at)
             VALUES ('a chat turn', 'running', 'real', '2026-09-13T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let attributed = create_refused_action(
            &pool,
            in_a_project,
            None,
            "Bash",
            "the classifier did not recognise this command",
            Some(r#"{"command":"cargo fmt --all"}"#),
            None,
        )
        .await
        .unwrap();
        let unattributed = create_refused_action(
            &pool,
            in_no_project,
            None,
            "send_email",
            "this turn has read third-party content and can no longer act",
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(
            get(&pool, attributed)
                .await
                .unwrap()
                .unwrap()
                .project_id
                .as_deref(),
            Some("nucleos")
        );
        assert_eq!(
            get(&pool, unattributed).await.unwrap().unwrap().project_id,
            None,
            "a run with no project must not lend its refusal one"
        );
    }

    #[tokio::test]
    async fn a_skipped_item_from_an_implement_node_names_its_job_and_item() {
        let pool = test_pool().await;
        sqlx::query("INSERT INTO autopilot_state (project_id, mode) VALUES ('nucleos', 'shadow')")
            .execute(&pool)
            .await
            .unwrap();
        let job_id = sqlx::query(
            "INSERT INTO jobs (project_id, project_root, status, max_items, created_at)
             VALUES ('nucleos', 'C:/somewhere', 'running', 5, '2026-09-17T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let run_id = sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, mode, created_at, job_id, stage)
             VALUES ('nucleos', 'a node', 'completed', 'worktree', '2026-09-17T00:00:00Z', ?, 'implement')",
        )
        .bind(job_id)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        sqlx::query(
            "INSERT INTO job_nodes (job_id, node_id, ordinal, description, status, run_id)
             VALUES (?, 'implement', 3, 'tidy the imports', 'skipped', ?)",
        )
        .bind(job_id)
        .bind(run_id)
        .execute(&pool)
        .await
        .unwrap();
        create_skipped_item(&pool, run_id, None, Some("nucleos"), "Bash", "asked", None)
            .await
            .unwrap();

        let skipped = list_skipped_items(&pool).await.unwrap();

        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].job_id, Some(job_id));
        assert_eq!(skipped[0].run_stage.as_deref(), Some("implement"));
        assert_eq!(skipped[0].item_ordinal, Some(3));
        assert_eq!(
            skipped[0].item_description.as_deref(),
            Some("tidy the imports")
        );
    }

    #[tokio::test]
    async fn a_skipped_item_from_a_review_node_names_its_job_and_no_item() {
        let pool = test_pool().await;
        sqlx::query("INSERT INTO autopilot_state (project_id, mode) VALUES ('nucleos', 'shadow')")
            .execute(&pool)
            .await
            .unwrap();
        let job_id = sqlx::query(
            "INSERT INTO jobs (project_id, project_root, status, max_items, created_at)
             VALUES ('nucleos', 'C:/somewhere', 'running', 5, '2026-09-17T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let run_id = sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, mode, created_at, job_id, stage)
             VALUES ('nucleos', 'a node', 'completed', 'worktree', '2026-09-17T00:00:00Z', ?, 'review')",
        )
        .bind(job_id)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        create_skipped_item(&pool, run_id, None, Some("nucleos"), "Bash", "asked", None)
            .await
            .unwrap();

        let skipped = list_skipped_items(&pool).await.unwrap();

        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].job_id, Some(job_id));
        assert_eq!(skipped[0].run_stage.as_deref(), Some("review"));
        assert_eq!(skipped[0].item_ordinal, None);
        assert_eq!(skipped[0].item_description, None);
    }

    #[tokio::test]
    async fn a_skipped_item_whose_run_is_gone_still_lists_with_nothing_joined() {
        let pool = test_pool().await;
        let older =
            create_skipped_item(&pool, 999998, None, Some("nucleos"), "Bash", "asked", None)
                .await
                .unwrap();
        let newer =
            create_skipped_item(&pool, 999999, None, Some("nucleos"), "Bash", "asked", None)
                .await
                .unwrap();

        let skipped = list_skipped_items(&pool).await.unwrap();

        assert_eq!(
            skipped
                .iter()
                .map(|proposal| proposal.id)
                .collect::<Vec<_>>(),
            [newer, older]
        );
        for proposal in skipped {
            assert_eq!(proposal.job_id, None);
            assert_eq!(proposal.run_stage, None);
            assert_eq!(proposal.item_ordinal, None);
            assert_eq!(proposal.item_description, None);
        }
    }

    #[tokio::test]
    async fn reject_marks_proposal_rejected_and_cancels_the_run() {
        let pool = test_pool().await;
        let result = sqlx::query(
            "INSERT INTO runs (prompt, status, mode, created_at)
             VALUES ('reject this run', 'awaiting_approval', 'worktree', '2026-07-20T12:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let run_id = result.last_insert_rowid();
        let proposal_id = create_action_approval(
            &pool,
            run_id,
            Some("s"),
            Some("p"),
            "Bash",
            "push needs approval",
            None,
        )
        .await
        .unwrap();

        reject_proposal(&pool, proposal_id).await.unwrap();

        let proposal = get(&pool, proposal_id).await.unwrap().unwrap();
        assert_eq!(proposal.status, "rejected");
        let run_status = sqlx::query_scalar::<_, String>("SELECT status FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(run_status, "cancelled");
    }

    #[tokio::test]
    async fn reject_non_pending_proposal_is_conflict() {
        let pool = test_pool().await;
        let proposal_id = create_action_approval(
            &pool,
            40,
            Some("s"),
            Some("p"),
            "Bash",
            "push needs approval",
            None,
        )
        .await
        .unwrap();
        assert!(
            transition(&pool, proposal_id, "approved", "x")
                .await
                .unwrap()
        );

        let result = reject_proposal(&pool, proposal_id).await;

        assert!(matches!(result, Err(RejectError::NotPending)));
    }

    #[tokio::test]
    async fn reject_unknown_proposal_is_not_found() {
        let pool = test_pool().await;

        let result = reject_proposal(&pool, 999_999).await;

        assert!(matches!(result, Err(RejectError::NotFound)));
    }

    /// The row that RECORDS a takeover must never authorize the thing it records having taken away.
    ///
    /// The class key raised the stakes on this rather than settling them. Under the tool_input rule
    /// the row could at worst have authorized the one action it names; covering a class for the rest
    /// of the run, it would authorize every merge the run went on to attempt — off a row minted to
    /// say that merging had been taken out of its hands.
    #[tokio::test]
    async fn a_row_recording_a_takeover_is_not_a_grant() {
        let pool = test_pool().await;
        let input = r#"{"command":"git merge feature/x"}"#;
        // Written the long way because no helper mints this shape: `grant_action` writes an
        // authorization, and the point of this row is that it is the other thing. It carries BOTH
        // keys — the class the classifier assigned and the exact input the human read — so the test
        // cannot pass merely by failing to match.
        sqlx::query(
            "INSERT INTO action_grants
             (run_id, tool_name, tool_input, action_class, proposal_id, created_at, consumed_at, queued_request_id)
             VALUES (100, 'Bash', ?, 'push-merge-deploy', 5, '2026-01-01T00:00:00Z', NULL, 77)",
        )
        .bind(input)
        .execute(&pool)
        .await
        .unwrap();

        assert!(
            !grant_covers_class(&pool, 100, "push-merge-deploy")
                .await
                .unwrap(),
            "a takeover must not cover the class it records having lost"
        );
        assert_eq!(
            matching_queued_request(&pool, 100, "Bash", input)
                .await
                .unwrap(),
            Some(77)
        );
        // Asked twice, it answers the same: this is a standing fact, not a single-use pass. A run
        // that got a different answer on its second attempt could wait the refusal out.
        assert_eq!(
            matching_queued_request(&pool, 100, "Bash", input)
                .await
                .unwrap(),
            Some(77)
        );
    }

    /// And the other direction: an ordinary grant is invisible to the takeover lookup, so a run that
    /// legitimately holds one is never told its action was queued when it was not.
    #[tokio::test]
    async fn an_ordinary_grant_is_not_mistaken_for_a_takeover() {
        let pool = test_pool().await;
        let input = r#"{"command":"git push origin main"}"#;
        grant_action(&pool, 101, "Bash", Some("push-merge-deploy"), 5)
            .await
            .unwrap();

        assert_eq!(
            matching_queued_request(&pool, 101, "Bash", input)
                .await
                .unwrap(),
            None
        );
        assert!(
            grant_covers_class(&pool, 101, "push-merge-deploy")
                .await
                .unwrap()
        );
    }

    /// The grant covers its class for the REST of the run, and `consumed_at` is an audit stamp of
    /// when it was first used — not a fuse. A second action of the same class is still covered, and
    /// still reads back the FIRST timestamp, so the record says when the authorization began rather
    /// than when it was last touched.
    #[tokio::test]
    async fn a_grant_covers_its_class_for_every_later_action_of_that_class() {
        let pool = test_pool().await;

        grant_action(&pool, 100, "Bash", Some("push-merge-deploy"), 5)
            .await
            .unwrap();

        assert!(
            grant_covers_class(&pool, 100, "push-merge-deploy")
                .await
                .unwrap()
        );

        let first_use = sqlx::query_scalar::<_, Option<String>>(
            "SELECT consumed_at FROM action_grants WHERE run_id = ?",
        )
        .bind(100)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(first_use.is_some());

        assert!(
            grant_covers_class(&pool, 100, "push-merge-deploy")
                .await
                .unwrap(),
            "the grant is not spent by its first use"
        );

        let still_first_use = sqlx::query_scalar::<_, Option<String>>(
            "SELECT consumed_at FROM action_grants WHERE run_id = ?",
        )
        .bind(100)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            still_first_use, first_use,
            "consumed_at records first use, so a later use must not overwrite it"
        );
    }

    /// Covering a class for the rest of a run is only safe because the class is the boundary. A
    /// push approval reaches pushes and nothing else, and the attempt leaves the grant untouched —
    /// including its first-use stamp, which an unauthorized action must not create.
    #[tokio::test]
    async fn a_grant_does_not_cover_a_different_class() {
        let pool = test_pool().await;

        grant_action(&pool, 101, "Bash", Some("push-merge-deploy"), 6)
            .await
            .unwrap();

        assert!(
            !grant_covers_class(&pool, 101, "self-governing-file")
                .await
                .unwrap(),
            "a grant for one class must not authorize another"
        );

        let consumed_at = sqlx::query_scalar::<_, Option<String>>(
            "SELECT consumed_at FROM action_grants WHERE run_id = ?",
        )
        .bind(101)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(consumed_at.is_none());

        assert!(
            grant_covers_class(&pool, 101, "push-merge-deploy")
                .await
                .unwrap(),
            "the approved class itself must still be authorized"
        );
    }

    #[tokio::test]
    async fn a_grant_with_no_class_authorizes_nothing() {
        // Rows predating the action_class column have a NULL class. They cannot prove what kind of
        // action was approved, so they authorize nothing rather than everything — and `=` never
        // matches NULL, which is what makes that true for EVERY class rather than for the ones
        // someone remembered to enumerate.
        let pool = test_pool().await;

        grant_action(&pool, 103, "Bash", None, 8).await.unwrap();

        for class in ["push-merge-deploy", "unrecognized", "and-chain"] {
            assert!(
                !grant_covers_class(&pool, 103, class).await.unwrap(),
                "a classless grant must not cover {class}"
            );
        }
    }

    #[tokio::test]
    async fn a_class_check_for_an_unknown_run_is_false() {
        let pool = test_pool().await;

        assert!(
            !grant_covers_class(&pool, 999_999, "push-merge-deploy")
                .await
                .unwrap()
        );
    }

    async fn raw_proposal(pool: &sqlx::SqlitePool, kind: &str, status: &str) -> i64 {
        sqlx::query(
            "INSERT INTO proposals (kind, status, tool_name, reasoning, tool_input, created_at)
             VALUES (?, ?, 't', 'r', '{}', '2026-10-10T00:00:00Z')",
        )
        .bind(kind)
        .bind(status)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    /// The badge counts must equal the lengths of the lists they stand in for, including with rows
    /// the lists leave out (other kinds, already decided) and a proposal whose run is gone.
    #[tokio::test]
    async fn the_waiting_counts_match_the_pending_lists() {
        let pool = test_pool().await;
        parked_run(&pool, "awaiting_approval").await;
        let (_, decided) = parked_run(&pool, "awaiting_approval").await;
        reject_proposal(&pool, decided).await.unwrap();
        raw_proposal(&pool, "action-approval", "pending").await; // no run behind it
        raw_proposal(&pool, "skipped-item", "pending").await;
        raw_proposal(&pool, "agent-recruit", "pending").await;
        raw_proposal(&pool, "agent-recruit", "pending").await;
        raw_proposal(&pool, "agent-recruit", "rejected").await;
        raw_proposal(&pool, "team-action", "approved").await;
        seed_department(&pool).await;
        team_action(&pool, None).await;
        team_action(&pool, Some(4)).await;
        // The same proposal answered by two action rows: the list repeats it, so the count must too.
        let repeated: i64 =
            sqlx::query_scalar("SELECT proposal_id FROM team_actions ORDER BY id LIMIT 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        sqlx::query(
            "INSERT INTO team_actions
               (team_run_id, ordinal, kind, payload, why, proposal_id, state, created_at)
             VALUES ('tr-1', NULL, 'send_email', '{}', 'why', ?, 'pending', '2026-10-10T00:00:00Z')",
        )
        .bind(repeated)
        .execute(&pool)
        .await
        .unwrap();

        let approvals = list_pending(&pool).await.unwrap().len();
        assert_eq!(approvals, 2);
        assert_eq!(count_pending(&pool).await.unwrap(), approvals);

        let actions = list_pending_team_actions(&pool).await.unwrap().len();
        assert_eq!(actions, 3);
        assert_eq!(count_pending_team_actions(&pool).await.unwrap(), actions);

        let recruits = list_pending_recruits(&pool, None).await.unwrap().len();
        assert_eq!(recruits, 2);
        assert_eq!(count_pending_recruits(&pool).await.unwrap(), recruits);
    }

    /// The badge counts may cost as much as what is waiting, never as much as what was decided.
    #[tokio::test]
    async fn the_waiting_counts_do_not_walk_the_history() {
        let pool = test_pool().await;
        seed_department(&pool).await;
        raw_proposal(&pool, "action-approval", "pending").await;
        raw_proposal(&pool, "agent-recruit", "pending").await;
        team_action(&pool, None).await;

        for sql in [
            waiting_count_sql("", PENDING_APPROVAL_WHERE),
            waiting_count_sql("", PENDING_RECRUIT_WHERE),
            waiting_count_sql(TEAM_ACTION_JOIN, PENDING_TEAM_ACTION_WHERE),
        ] {
            crate::wip::probe::assert_no_history_scan(&pool, &sql).await;
        }

        add_decided_history(&pool, 10).await;
        // The first run also pays for preparing each statement, which sqlx then caches.
        waiting_count_steps(&pool).await;
        let before = waiting_count_steps(&pool).await;
        add_decided_history(&pool, 990).await;
        let after = waiting_count_steps(&pool).await;
        assert!(before.iter().all(|steps| *steps > 0));
        assert_eq!(after, before);
    }

    async fn waiting_count_steps(pool: &sqlx::SqlitePool) -> [u64; 3] {
        use crate::wip::probe::steps;
        [
            steps(pool, async { count_pending(pool).await.unwrap() }).await,
            steps(pool, async { count_pending_recruits(pool).await.unwrap() }).await,
            steps(pool, async {
                count_pending_team_actions(pool).await.unwrap()
            })
            .await,
        ]
    }

    /// Decided proposals of the three counted kinds, and an action row for each decided department one.
    async fn add_decided_history(pool: &sqlx::SqlitePool, count: i64) {
        for kind in ["action-approval", "agent-recruit", "team-action"] {
            sqlx::query(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?)
                 INSERT INTO proposals (kind, status, reasoning, created_at)
                 SELECT ?, 'approved', 'old', '2026-01-01T00:00:00Z' FROM n",
            )
            .bind(count)
            .bind(kind)
            .execute(pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO team_actions
               (team_run_id, ordinal, kind, payload, why, proposal_id, state, created_at)
             SELECT 'tr-1', NULL, 'send_email', '{}', 'why', p.id, 'sent', '2026-01-01T00:00:00Z'
             FROM proposals p WHERE p.kind = 'team-action' AND p.status = 'approved'
               AND NOT EXISTS (SELECT 1 FROM team_actions a WHERE a.proposal_id = p.id)",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn wake_signal_proposal_creators_bump_proposals() {
        let pool = test_pool().await;
        let mut rx = nucleos_base::wake::subscribe(nucleos_base::wake::Topic::Proposals);
        let before = *rx.borrow_and_update();
        create_action_approval(&pool, 999_999, None, Some("p"), "Bash", "asked", None)
            .await
            .unwrap();
        create_refused_action(&pool, 999_999, None, "Bash", "refused", None, None)
            .await
            .unwrap();
        create_skipped_item(&pool, 999_999, None, Some("p"), "Bash", "set aside", None)
            .await
            .unwrap();
        create_contact_merge(&pool, 1, 2, "same person")
            .await
            .unwrap();
        create_calendar_event(&pool, 1, "Lunch", "2026-10-21T12:00", 60, "UTC", "invited")
            .await
            .unwrap();
        create_github_action(&pool, "issue", "needs filing", "{}")
            .await
            .unwrap();
        create_agent_recruit(
            &pool,
            "team",
            "team-run",
            "slug",
            &serde_json::json!({"name": "Ana"}),
            "needed",
        )
        .await
        .unwrap();
        create_wheel_request(
            &pool,
            WheelAsk {
                run_id: None,
                project_id: "p",
                session_id: 1,
                requested_url: "https://example.com/",
                final_url: "https://example.com/",
                origin: "https://example.com",
                reasoning: "login",
            },
        )
        .await
        .unwrap();
        // Other tests of this binary share the global bus: assert a lower bound only.
        assert!(rx.borrow().wrapping_sub(before) >= 8);
    }
}
