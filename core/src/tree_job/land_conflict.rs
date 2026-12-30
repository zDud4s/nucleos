//! A tree landing that conflicts with the integration branch.
//!
//! The queue escalates such a landing to a conflict resolver. When none picks it up within
//! [`RESOLVER_GRACE`] the driver does not burn the whole land ladder on it: it counts ONE attempt,
//! opens the `conflict:<feature>-><integration>` machine ticket carrying the request id, and starts
//! the tree's root node again as a resolve-conflict run that merges the integration branch into the
//! feature branch (the `Kind::Conflict` ladder of [`super::merge_recovery`]). The owner is asked
//! only when no resolver can start or the ladder is spent.
//!
//! The wait for the resolver (`LAND_ESCALATED_SINCE`) is stamped with its landing request's id, so
//! a stamp left by an earlier landing is never read as the grace of the next one.

use chrono::Utc;
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::driver::{Park, RESOLVER_GRACE, now, persist, persist_wait};
use super::ladder::{AutonomyLimits, Kind, Spent, Step};
use super::landing::{LandSettlement, claim_land};
use super::merge_recovery::resolve_suffix;
use super::relaunch::{BUDGET_UNREADABLE, BudgetGate, RESOLVE_PREFIX, budget_gate, relaunch_node};
use super::retry::{
    LAND_ATTEMPTS_KEY, LAND_ESCALATED_SINCE, land_cap, land_question, land_record, set_land_record,
};
use super::store::TreeJob;
use super::ticket_end::landed_target;
use crate::execution::concurrency;
use crate::resolver::governance::Standing;
use crate::state::AppState;

/// The key of `Manifest.extra` naming the landing request the grace stamp belongs to.
/// One key for both names the two sides of the merge gave it (`retry::LAND_ESCALATED_REQUEST`).
pub(super) const LAND_ESCALATED_ID: &str = super::retry::LAND_ESCALATED_REQUEST;

/// The key of `Manifest.extra` set while the landing's resolve-conflict run is on: the tree is not
/// queued again behind it (the root node is still closed as `done`, so it would look landable).
const LAND_RESOLVING: &str = "land_resolving";

fn land_id(job: &TreeJob) -> Option<i64> {
    job.manifest.extra.get("land_id").and_then(Value::as_i64)
}

/// Legacy key of `Manifest.extra`: an older build counted held-grace restarts under it. Nothing
/// writes it now; `clear_grace` only removes it from manifests that still carry it.
const LAND_GRACE_RESTARTS_KEY: &str = "land_grace_restarts";

/// The key of `Manifest.extra` set (with the reason) when the queue ended the landing as blocked
/// by uncommitted work in the target checkout; `retry::count_land_attempt` parks on it.
pub(super) const LAND_BLOCKED_KEY: &str = "land_blocked";

/// Why a resolver has no slot to run in for this tree's project, or `None` when it has room. A
/// resolution is a run: with no slot the queue's resolver cannot take the landing's conflict, so
/// the grace must not count that wait against it. A landing completes work already done, so it is
/// judged as a finisher: a waiting finisher does not hold it back.
pub(super) async fn no_room_reason(pool: &SqlitePool, job: &TreeJob) -> Option<String> {
    let project = job.project_id.as_deref()?;
    // As `create_run` does before it counts: a dead owner's slot is not a full project.
    concurrency::reconcile_orphaned_slots(pool).await.ok()?;
    concurrency::room_for_as(pool, project, concurrency::Class::Finish)
        .await
        .ok()
        .flatten()
        .map(|full| full.reason())
}

/// Forgets the wait for a resolver (the stamp, the request it was for and the restart count).
pub(super) fn clear_grace(job: &mut TreeJob) -> bool {
    let had = job.manifest.extra.remove(LAND_ESCALATED_SINCE).is_some();
    let counted = job.manifest.extra.remove(LAND_GRACE_RESTARTS_KEY).is_some();
    job.manifest.extra.remove(LAND_ESCALATED_ID).is_some() || had || counted
}

/// The grace of a landing whose resolver is held restarts, without touching `updated_at` (a wait is
/// not progress). A held resolver is a capacity wait, not a failure: the queue starts the resolver
/// when a slot frees, so nobody is asked and nothing is counted, however long it lasts.
pub(super) async fn on_held(pool: &SqlitePool, job: &mut TreeJob) -> Result<(), String> {
    start_grace(job);
    persist_wait(pool, job).await
}

/// What the owner is asked when the queue blocked the landing on uncommitted work.
pub(super) fn blocked_question(reason: &str) -> String {
    format!(
        "The landing is blocked by uncommitted work in the target checkout: {reason}. Commit, stash or move it, then answer to let the landing try again."
    )
}

/// Parks a landing the queue blocked, without counting an attempt. The record keeps its count and
/// is marked `blocked`, so `land_allowed` holds the landing until the owner answers and asks the
/// blocked question again while the park is lost.
pub(super) async fn park_blocked(
    pool: &SqlitePool,
    job: &mut TreeJob,
    reason: &str,
    parks: &mut Vec<Park>,
) -> Result<(), String> {
    let count = land_record(job)
        .get("count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    set_land_record(job, count, reason);
    if let Some(record) = job
        .manifest
        .extra
        .get_mut(LAND_ATTEMPTS_KEY)
        .and_then(Value::as_object_mut)
    {
        record.insert("blocked".to_owned(), json!(true));
    }
    persist(pool, job).await?;
    parks.push((job.root_node_id.clone(), blocked_question(reason)));
    Ok(())
}

/// When the current landing request was first seen waiting for a resolver. A stamp that belongs to
/// another request (or to none) is not this landing's: it counts as no stamp.
pub(super) fn grace_since(job: &TreeJob) -> Option<String> {
    let stamped = job
        .manifest
        .extra
        .get(LAND_ESCALATED_ID)
        .and_then(Value::as_i64);
    if stamped.is_none() || stamped != land_id(job) {
        return None;
    }
    job.manifest
        .extra
        .get(LAND_ESCALATED_SINCE)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// `true` while the resolve-conflict run of the landing is live: the landing waits for it. Once the
/// run is over the mark drops and the tree lands again.
pub(super) async fn resolver_running(pool: &SqlitePool, job: &mut TreeJob) -> Result<bool, String> {
    if !job.manifest.extra.contains_key(LAND_RESOLVING) {
        return Ok(false);
    }
    if super::final_verify::root_run_live(pool, &job.root_node_id).await? {
        return Ok(true);
    }
    job.manifest.extra.remove(LAND_RESOLVING);
    persist(pool, job).await?;
    Ok(false)
}

/// Starts the grace of the current landing request now.
pub(super) fn start_grace(job: &mut TreeJob) {
    job.manifest
        .extra
        .insert(LAND_ESCALATED_SINCE.to_owned(), json!(now()));
    match land_id(job) {
        Some(id) => job
            .manifest
            .extra
            .insert(LAND_ESCALATED_ID.to_owned(), json!(id)),
        None => job.manifest.extra.remove(LAND_ESCALATED_ID),
    };
}

/// The conflict ticket of this landing, opened before the request is settled. Fail-open.
async fn open_ticket(pool: &SqlitePool, job: &TreeJob, request: i64) {
    let (Some(project), Some(target)) = (
        job.project_id.as_deref(),
        landed_target(pool, request).await,
    ) else {
        return;
    };
    if let Err(error) = crate::task_claims::machine::open_landing_conflict(
        pool,
        project,
        &job.manifest.feature_branch,
        &target,
        request,
        Utc::now(),
    )
    .await
    {
        tracing::warn!(job = %job.id, request, %error, "could not open the landing's conflict ticket");
    }
}

/// `settle_land` hook: the tree landed, so the conflict ticket of its landing (if any) closes.
/// Fail-open.
pub(super) async fn close_ticket(pool: &SqlitePool, job: &TreeJob) {
    let (Some(project), Some(request)) = (job.project_id.as_deref(), land_id(job)) else {
        return;
    };
    let Some(target) = landed_target(pool, request).await else {
        return;
    };
    close_ticket_on(pool, job, project, &target).await;
}

/// [`close_ticket`] for a job whose landing has no request left: the target is named.
pub(super) async fn close_ticket_on(pool: &SqlitePool, job: &TreeJob, project: &str, target: &str) {
    if let Err(error) = crate::task_claims::machine::close_conflict(
        pool,
        project,
        &job.manifest.feature_branch,
        target,
        Utc::now(),
    )
    .await
    {
        tracing::warn!(job = %job.id, %error, "could not close the landing's conflict ticket");
    }
}

/// The escalated landing nobody resolved within the grace: the ticket opens, the request is claimed
/// (so a late resolver never spends on it), ONE attempt is counted and a resolver starts in the
/// tree; the owner is asked when none can start or the attempts are spent.
pub(super) async fn on_overdue(
    state: &AppState,
    job: &mut TreeJob,
    queue_reason: &str,
    parks: &mut Vec<Park>,
) -> Result<(), String> {
    let pool = &state.pool;
    let Some(request) = land_id(job) else {
        return Ok(());
    };
    // One owner per conflict: while the resolver loop has a live run or attempts left on this
    // request the driver neither starts a second resolve run nor spends a land attempt.
    if super::land_resolver::resolver_owns(pool, request).await {
        tracing::debug!(job = %job.id, request, "the conflict resolver still owns the landing's conflict; waiting");
        return Ok(());
    }
    // Governed files wait for the owner's approval: no resolver can start before it, so no land
    // attempt is spent and the question says how to grant it (a repeat park is a no-op).
    match crate::resolver::governance::standing(pool, request).await {
        Standing::NeedsApproval(how) => {
            parks.push((
                job.root_node_id.clone(),
                format!(
                    "The landing conflicts in {how}. The conflict resolver takes it again once every path is approved."
                ),
            ));
            return Ok(());
        }
        Standing::Resumable => return Ok(()),
        Standing::Unasked => {}
    }
    // A budget that could not be read claims nothing and spends no land attempt: the resolve run
    // below could be neither paid for nor refused, so the next tick decides.
    if budget_gate(pool, &job.root_node_id).await == BudgetGate::Unreadable {
        tracing::debug!(job = %job.id, request, "the tree budget could not be read; the landing conflict waits");
        return Ok(());
    }
    open_ticket(pool, job, request).await;
    match claim_land(pool, job).await.map_err(|e| e.to_string())? {
        LandSettlement::NotLanded { .. } => {
            clear_grace(job);
            // Say what happened: resolver runs and how the last one ended, or that none started.
            let reason = match super::land_resolver::history(pool, request).await {
                Some(history) => format!("the landing conflicts and {history}: {queue_reason}"),
                None => format!(
                    "the landing conflicts and no resolver started within {} minutes: {queue_reason}",
                    RESOLVER_GRACE.as_secs() / 60
                ),
            };
            let count = land_record(job)
                .get("count")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                + 1;
            set_land_record(job, count, &reason);
            persist(pool, job).await?;
            let land_cap = land_cap(job);
            if count < land_cap && resolve_landing(state, job, request, count, &reason).await? {
                return Ok(());
            }
            // No resolver can start (or the attempts are spent): the allowance is spent, so the
            // landing is not queued again behind the owner's back.
            set_land_record(job, land_cap, &reason);
            persist(pool, job).await?;
            parks.push((job.root_node_id.clone(), land_question(land_cap, &reason)));
            Ok(())
        }
        // The resolver claimed it first, or it landed meanwhile.
        LandSettlement::Pending | LandSettlement::Finished { .. } => {
            clear_grace(job);
            persist(pool, job).await
        }
    }
}

/// Starts the root node again as a resolve-conflict run that merges the integration branch into the
/// feature branch. `false` when the ladder is spent, the budget refuses or the node cannot start.
async fn resolve_landing(
    state: &AppState,
    job: &mut TreeJob,
    request: i64,
    attempts: i64,
    reason: &str,
) -> Result<bool, String> {
    let pool = &state.pool;
    let step = AutonomyLimits::load(&job.manifest.project_root).next_step(
        Kind::Conflict,
        Spent {
            retries: (attempts - 1).max(0),
            ..Spent::default()
        },
    );
    let root = job.root_node_id.clone();
    if !matches!(step, Step::Retry { .. }) {
        return Ok(false);
    }
    match budget_gate(pool, &root).await {
        BudgetGate::Open => {}
        BudgetGate::Refused(_) => return Ok(false),
        // Neither started nor refused: the caller must not ask the owner; a later tick retries.
        BudgetGate::Unreadable => return Err(BUDGET_UNREADABLE.to_owned()),
    }
    let dead_run: Option<Option<String>> =
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
            .bind(&root)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
    let Some(dead_run) = dead_run.flatten() else {
        return Ok(false);
    };
    let target = landed_target(pool, request)
        .await
        .unwrap_or_else(|| "the integration branch".to_owned());
    let suffix = super::prompt_builder::suffix(
        super::prompt_builder::LaunchKind::Resolver,
        format!(
            "{}\n\n(The branch is the tree's feature branch `{}`: finishing the node lands the tree again.)",
            resolve_suffix(&target, reason),
            job.manifest.feature_branch
        ),
    );
    let key = format!("{RESOLVE_PREFIX}land-{request}");
    if let Err(error) = relaunch_node(state, &root, &dead_run, &key, Some(&suffix)).await {
        tracing::warn!(job = %job.id, %error, "could not start the resolve-conflict run of the landing");
        return Ok(false);
    }
    job.manifest
        .extra
        .insert(LAND_RESOLVING.to_owned(), json!(request));
    persist(pool, job).await?;
    let line = format!(
        "{}: the landing conflicts with {target} and no resolver picked it up; a resolve-conflict run was started in the tree (attempt {attempts})",
        job.goal
    );
    if let Err(error) = crate::feed::append(
        pool,
        job.project_id.as_deref(),
        "work_tree_conflict",
        &line,
        None,
        None,
    )
    .await
    {
        tracing::warn!(job = %job.id, %error, "could not announce the landing's resolve-conflict run");
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::decisions;
    use crate::tree_job::driver::tests::{
        FakeGate, Fixture, end_the_landing, land_attempts, landable_job, root_node_of,
    };
    use crate::tree_job::retry::LAND_ATTEMPTS;
    use crate::tree_job::store;

    /// A landing the queue escalated, seen waiting. Returns its request id.
    async fn escalated(fx: &Fixture, job: &str, gate: &FakeGate) -> i64 {
        landable_job(fx, job).await;
        fx.tick(job, gate).await;
        end_the_landing(fx, job, "escalated", "the landing conflicts").await;
        fx.tick(job, gate).await;
        fx.tick(job, gate).await;
        land_id(&fx.job(job).await).expect("the escalated request stays")
    }

    /// Writes the grace stamp as of 16 minutes ago, for request `id`.
    async fn age_the_grace(fx: &Fixture, job: &str, id: i64) {
        let mut stored = fx.job(job).await;
        let aged = (Utc::now() - chrono::Duration::minutes(16)).to_rfc3339();
        stored
            .manifest
            .extra
            .insert(LAND_ESCALATED_SINCE.to_owned(), json!(aged));
        stored
            .manifest
            .extra
            .insert(LAND_ESCALATED_ID.to_owned(), json!(id));
        store::update(&fx.state.pool, &stored).await.unwrap();
    }

    /// While the project has no slot, the resolver cannot be handed the landing, so
    /// neither the grace nor the land ladder may count against it.
    #[tokio::test]
    async fn a_full_project_does_not_spend_the_escalated_grace() {
        const JOB: &str = "lc-full";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);
        let id = escalated(&fx, JOB, &gate).await;
        let project: String =
            sqlx::query_scalar("SELECT project_id FROM vcs_requests WHERE id = ?")
                .bind(id)
                .fetch_one(&fx.state.pool)
                .await
                .unwrap();
        sqlx::query("UPDATE autopilot_state SET max_concurrent_slots = 1 WHERE project_id = ?")
            .bind(&project)
            .execute(&fx.state.pool)
            .await
            .unwrap();
        // Full past the finishers' reserve too: one start fills the project
        // limit, and finishers fill the reserve above it.
        use crate::execution::concurrency::{Class, FINISH_RESERVE, claim_as};
        for run in 9001..=9001 + FINISH_RESERVE {
            sqlx::query(
                "INSERT INTO runs (id, prompt, status, created_at)
                 VALUES (?, 'other work', 'running', ?)",
            )
            .bind(run)
            .bind(Utc::now().to_rfc3339())
            .execute(&fx.state.pool)
            .await
            .unwrap();
            let class = if run == 9001 {
                Class::Start
            } else {
                Class::Finish
            };
            claim_as(
                &fx.state.pool,
                &project,
                crate::execution::worktree::Owner::Run(run),
                class,
            )
            .await
            .unwrap();
        }
        age_the_grace(&fx, JOB, id).await;

        for _ in 0..2 {
            fx.tick(JOB, &gate).await;
        }

        let settled: Option<String> =
            sqlx::query_scalar("SELECT settled_reason FROM vcs_requests WHERE id = ?")
                .bind(id)
                .fetch_one(&fx.state.pool)
                .await
                .unwrap();
        assert_eq!(settled, None, "the resolver may still claim the request");
        assert_eq!(land_id(&fx.job(JOB).await), Some(id));
        assert_eq!(land_attempts(&fx, JOB).await.unwrap_or(0), 0);
        assert!(fx.open_questions(JOB, &root).await.is_empty());
    }

    #[tokio::test]
    async fn a_new_land_id_restarts_the_escalated_grace() {
        const JOB: &str = "lc-new-id";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);
        let id = escalated(&fx, JOB, &gate).await;
        // An overdue stamp, but left by another landing request.
        let aged = (Utc::now() - chrono::Duration::minutes(16)).to_rfc3339();
        age_the_grace(&fx, JOB, id + 1000).await;

        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
        }

        assert!(fx.open_questions(JOB, &root).await.is_empty());
        let stored = fx.job(JOB).await;
        assert_eq!(
            land_id(&stored),
            Some(id),
            "the request is still the resolver's"
        );
        assert_eq!(
            stored.manifest.extra[LAND_ESCALATED_ID].as_i64(),
            Some(id),
            "the grace now belongs to this request"
        );
        assert_ne!(stored.manifest.extra[LAND_ESCALATED_SINCE], json!(aged));
        let settled: Vec<Option<String>> =
            sqlx::query_scalar("SELECT settled_reason FROM vcs_requests")
                .fetch_all(&fx.state.pool)
                .await
                .unwrap();
        assert_eq!(
            settled,
            [None],
            "the request was not claimed on a stale stamp"
        );
    }

    #[tokio::test]
    async fn an_answered_land_park_gives_the_next_landing_a_fresh_grace() {
        const JOB: &str = "lc-answered";
        let fx = Fixture::new().await;
        landable_job(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);
        for attempt in 1..=LAND_ATTEMPTS {
            fx.tick(JOB, &gate).await;
            end_the_landing(&fx, JOB, "failed", &format!("hook-refused-{attempt}")).await;
            fx.tick(JOB, &gate).await;
        }
        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
        }
        assert_eq!(land_attempts(&fx, JOB).await, Some(LAND_ATTEMPTS));
        // A stamp the capped landings left behind.
        let mut stored = fx.job(JOB).await;
        start_grace(&mut stored);
        stored
            .manifest
            .extra
            .insert(LAND_ESCALATED_ID.to_owned(), json!(1));
        store::update(&fx.state.pool, &stored).await.unwrap();
        let decision: String = sqlx::query_scalar(
            "SELECT id FROM decisions WHERE tree_id = ? AND node_id = ? AND status = ?",
        )
        .bind(JOB)
        .bind(&root)
        .bind(decisions::STATUS_OPEN)
        .fetch_one(&fx.state.pool)
        .await
        .unwrap();
        decisions::answer(&fx.state.pool, &decision, "try once more", "shell")
            .await
            .unwrap();

        fx.tick(JOB, &gate).await;

        let stored = fx.job(JOB).await;
        assert!(!stored.manifest.extra.contains_key(LAND_ESCALATED_SINCE));
        assert!(!stored.manifest.extra.contains_key(LAND_ESCALATED_ID));
    }

    #[tokio::test]
    async fn a_governed_conflict_parks_with_the_approval_it_needs() {
        const JOB: &str = "lc-governed";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);
        let id = escalated(&fx, JOB, &gate).await;
        // What the resolver loop leaves behind for a conflict in a governed file.
        sqlx::query("UPDATE vcs_requests SET resolution_attempts = 3 WHERE id = ?")
            .bind(id)
            .execute(&fx.state.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO vcs_governed_asks (request_id, ticket_id, paths, created_at)
             VALUES (?, 41, '[\"nucleos.tests.yaml\"]', '2026-12-29T00:00:00Z')",
        )
        .bind(id)
        .execute(&fx.state.pool)
        .await
        .unwrap();
        age_the_grace(&fx, JOB, id).await;

        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
        }

        let questions = fx.open_questions(JOB, &root).await;
        assert_eq!(questions.len(), 1, "{questions:?}");
        assert!(
            questions[0].contains("governed files nucleos.tests.yaml need owner approval")
                && questions[0].contains("/tasks/41/approve-paths"),
            "{questions:?}"
        );
        assert!(!questions[0].contains("no resolver started"));
        assert_eq!(land_attempts(&fx, JOB).await.unwrap_or(0), 0);
    }

    #[tokio::test]
    async fn an_overdue_landing_conflict_counts_one_attempt_and_starts_a_tree_resolver() {
        const JOB: &str = "lc-resolver";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);
        // A real node packet opens with the headless preamble; the fixture's stand-in does not.
        crate::tree_job::open::save_launch(
            &fx.state.pool,
            &crate::tree_job::open::StoredLaunch {
                node_id: root.clone(),
                key: "initial".to_owned(),
                prompt: format!(
                    "{}\n\nbuild the api",
                    crate::tree_job::node_run::HEADLESS_PREAMBLE
                ),
                project_id: None,
                cwd: None,
                mode: "shadow".to_owned(),
            },
        )
        .await
        .unwrap();
        let id = escalated(&fx, JOB, &gate).await;
        age_the_grace(&fx, JOB, id).await;

        for _ in 0..2 {
            fx.tick(JOB, &gate).await;
        }

        assert_eq!(
            land_attempts(&fx, JOB).await,
            Some(1),
            "one attempt, not the whole ladder"
        );
        assert_eq!(fx.launches(&root, RESOLVE_PREFIX).await, 1);
        let prompt = fx.prompt_of(fx.current_run(&root).await).await;
        assert!(
            prompt.starts_with(crate::tree_job::node_run::HEADLESS_PREAMBLE),
            "{prompt}"
        );
        assert!(!prompt.to_ascii_lowercase().contains("wait for a ticket"));
        assert!(prompt.contains("resolve-conflict"), "{prompt}");
        assert!(
            prompt.contains("merge `master` into your branch"),
            "{prompt}"
        );
        assert!(fx.open_questions(JOB, &root).await.is_empty());
        let settled: Vec<Option<String>> =
            sqlx::query_scalar("SELECT settled_reason FROM vcs_requests")
                .fetch_all(&fx.state.pool)
                .await
                .unwrap();
        assert_eq!(settled, [Some("tree-merge".to_owned())]);
    }

    #[tokio::test]
    async fn an_overdue_landing_conflict_opens_a_conflict_ticket() {
        const JOB: &str = "lc-ticket";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        let id = escalated(&fx, JOB, &gate).await;
        age_the_grace(&fx, JOB, id).await;

        for _ in 0..2 {
            fx.tick(JOB, &gate).await;
        }

        let tickets: Vec<(String, String)> = sqlx::query_as(
            "SELECT task_key, detail FROM task_claims WHERE task_key LIKE 'conflict:%'",
        )
        .fetch_all(&fx.state.pool)
        .await
        .unwrap();
        assert_eq!(tickets.len(), 1, "{tickets:?}");
        assert_eq!(tickets[0].0, "conflict:feat/tree->master");
        assert!(
            tickets[0].1.contains(&format!("\"request_id\":{id}")),
            "{:?}",
            tickets[0].1
        );
    }

    /// Gives the request the resolver loop's bookkeeping: the run it holds and the attempts spent.
    async fn resolver_worked(fx: &Fixture, id: i64, run: Option<(i64, &str)>, attempts: i64) {
        if let Some((run, status)) = run {
            sqlx::query(
                "INSERT OR IGNORE INTO runs (id, project_id, prompt, status, mode, created_at)
                 VALUES (?, 'proj', 'resolve it', ?, 'worktree', ?)",
            )
            .bind(run)
            .bind(status)
            .bind(Utc::now().to_rfc3339())
            .execute(&fx.state.pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "UPDATE vcs_requests SET resolution_run_id = ?, resolution_attempts = ? WHERE id = ?",
        )
        .bind(run.map(|(run, _)| run))
        .bind(attempts)
        .bind(id)
        .execute(&fx.state.pool)
        .await
        .unwrap();
    }

    /// One owner per conflict: while the resolver loop has attempts left (or a live run) the driver
    /// neither launches its own resolve run nor spends a land attempt; once the loop is spent it acts.
    #[tokio::test]
    async fn the_driver_waits_while_the_resolver_loop_owns_the_conflict() {
        const JOB: &str = "lc-one-owner";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);
        fx.save_launch(&root).await;
        let id = escalated(&fx, JOB, &gate).await;
        // One attempt spent, its run cancelled: the loop will release and mint another.
        resolver_worked(&fx, id, Some((7001, "cancelled")), 1).await;
        age_the_grace(&fx, JOB, id).await;

        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
        }

        assert_eq!(fx.launches(&root, RESOLVE_PREFIX).await, 0);
        assert_eq!(land_attempts(&fx, JOB).await.unwrap_or(0), 0);
        assert_eq!(
            land_id(&fx.job(JOB).await),
            Some(id),
            "still the resolver's"
        );

        // The loop gave up: attempts exhausted.
        resolver_worked(
            &fx,
            id,
            Some((7001, "cancelled")),
            crate::resolver::MAX_RESOLUTION_ATTEMPTS,
        )
        .await;
        for _ in 0..2 {
            fx.tick(JOB, &gate).await;
        }
        assert_eq!(fx.launches(&root, RESOLVE_PREFIX).await, 1);
        assert_eq!(land_attempts(&fx, JOB).await, Some(1));
    }

    /// A live resolution run keeps the driver off the conflict whatever the counter says.
    #[tokio::test]
    async fn a_live_resolver_run_keeps_the_driver_waiting() {
        const JOB: &str = "lc-live-run";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);
        fx.save_launch(&root).await;
        let id = escalated(&fx, JOB, &gate).await;
        resolver_worked(
            &fx,
            id,
            Some((7002, "running")),
            crate::resolver::MAX_RESOLUTION_ATTEMPTS,
        )
        .await;
        age_the_grace(&fx, JOB, id).await;

        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
        }

        assert_eq!(fx.launches(&root, RESOLVE_PREFIX).await, 0);
        assert_eq!(land_attempts(&fx, JOB).await.unwrap_or(0), 0);
    }

    /// The park names the resolver runs and how the last ended, not "nobody picked it up".
    #[tokio::test]
    async fn the_park_says_what_the_resolver_did() {
        const JOB: &str = "lc-honest";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);
        let id = escalated(&fx, JOB, &gate).await;
        resolver_worked(
            &fx,
            id,
            Some((7003, "cancelled")),
            crate::resolver::MAX_RESOLUTION_ATTEMPTS,
        )
        .await;
        sqlx::query(
            "INSERT INTO feed (kind, summary, run_id, subject, created_at)
             VALUES ('vcs_resolution_started', 'x', 7003, ?, ?)",
        )
        .bind(format!("vcs:{id}"))
        .bind(Utc::now().to_rfc3339())
        .execute(&fx.state.pool)
        .await
        .unwrap();
        age_the_grace(&fx, JOB, id).await;

        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
        }

        let questions = fx.open_questions(JOB, &root).await;
        assert_eq!(questions.len(), 1, "{questions:?}");
        assert!(
            questions[0].contains("ran 1 time(s) (run 7003)"),
            "{}",
            questions[0]
        );
        assert!(questions[0].contains("cancelled"), "{}", questions[0]);
        assert!(
            !questions[0].contains("no resolver started"),
            "{}",
            questions[0]
        );
    }

    /// With no resolver run on record the park says so.
    #[tokio::test]
    async fn the_park_says_no_resolver_started_only_when_true() {
        const JOB: &str = "lc-none-started";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);
        let id = escalated(&fx, JOB, &gate).await;
        age_the_grace(&fx, JOB, id).await;

        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
        }

        let questions = fx.open_questions(JOB, &root).await;
        assert_eq!(questions.len(), 1, "{questions:?}");
        assert!(
            questions[0].contains("no resolver started"),
            "{}",
            questions[0]
        );
    }

    /// Queues a successful merge of `source` into master, as another tree landing would.
    async fn land_another(fx: &Fixture, project: &str, source: &str) {
        let repo = crate::execution::vcs::ResolvedRepo::synthetic(project, "C:/repo", project);
        let op = crate::execution::vcs::Op::Merge {
            source: source.into(),
            target: "master".into(),
        };
        let id = crate::execution::vcs::submit(
            &fx.state.pool,
            &repo,
            &op,
            crate::execution::vcs::Origin::Shell,
        )
        .await
        .unwrap();
        sqlx::query("UPDATE vcs_requests SET status = 'succeeded' WHERE id = ?")
            .bind(id)
            .execute(&fx.state.pool)
            .await
            .unwrap();
    }

    async fn fail_the_landing_after_master_moved(fx: &Fixture, job: &str, gate: &FakeGate) {
        landable_job(fx, job).await;
        fail_a_landable_job_after_master_moved(fx, job, gate).await;
    }

    /// Same, for a job that `landable_job` already inserted (and the test may have edited).
    async fn fail_a_landable_job_after_master_moved(fx: &Fixture, job: &str, gate: &FakeGate) {
        fx.tick(job, gate).await;
        let id = land_id(&fx.job(job).await).expect("queued");
        let project: String =
            sqlx::query_scalar("SELECT project_id FROM vcs_requests WHERE id = ?")
                .bind(id)
                .fetch_one(&fx.state.pool)
                .await
                .unwrap();
        land_another(fx, &project, "feat/other").await;
        end_the_landing(fx, job, "failed", "merge conflict in a.rs").await;
        fx.tick(job, gate).await;
    }

    /// A conflict that came back because master moved is free, and logged in the manifest.
    #[tokio::test]
    async fn a_conflict_after_master_moved_spends_no_land_attempt() {
        const JOB: &str = "lc-moved";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);

        fail_the_landing_after_master_moved(&fx, JOB, &gate).await;

        assert_eq!(land_attempts(&fx, JOB).await.unwrap_or(0), 0);
        let stored = fx.job(JOB).await;
        assert_eq!(
            stored.manifest.extra[super::super::land_resolver::MASTER_MOVED_KEY].as_i64(),
            Some(1)
        );
    }

    /// Past the hard bound a moved master counts like any other failure.
    #[tokio::test]
    async fn master_moved_retries_are_bounded() {
        const JOB: &str = "lc-moved-cap";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        landable_job(&fx, JOB).await;
        let mut stored = fx.job(JOB).await;
        stored.manifest.extra.insert(
            super::super::land_resolver::MASTER_MOVED_KEY.to_owned(),
            json!(super::super::land_resolver::MASTER_MOVED_FREE),
        );
        store::update(&fx.state.pool, &stored).await.unwrap();

        fail_a_landable_job_after_master_moved(&fx, JOB, &gate).await;

        assert_eq!(land_attempts(&fx, JOB).await, Some(1));
    }

    /// The same conflict with nothing landed since is a failure of the resolution: it counts.
    #[tokio::test]
    async fn a_conflict_against_the_same_master_still_counts() {
        const JOB: &str = "lc-same-master";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        landable_job(&fx, JOB).await;
        fx.tick(JOB, &gate).await;
        end_the_landing(&fx, JOB, "failed", "merge conflict in a.rs").await;
        fx.tick(JOB, &gate).await;
        assert_eq!(land_attempts(&fx, JOB).await, Some(1));
    }

    /// Restarts the grace of a stored landable job once, `restarts` times in a row.
    async fn restart_grace(fx: &Fixture, job: &str, restarts: usize) -> TreeJob {
        landable_job(fx, job).await;
        let mut stored = fx.job(job).await;
        stored.updated_at = "2026-01-01T00:00:00+00:00".to_owned();
        store::update(&fx.state.pool, &stored).await.unwrap();
        for _ in 0..restarts {
            on_held(&fx.state.pool, &mut stored).await.unwrap();
        }
        fx.job(job).await
    }

    #[tokio::test]
    async fn a_grace_restart_does_not_change_updated_at() {
        let fx = Fixture::new().await;
        let stored = restart_grace(&fx, "lc-wait-stamp", 1).await;
        assert_eq!(stored.updated_at, "2026-01-01T00:00:00+00:00");
        assert!(stored.manifest.extra.contains_key(LAND_ESCALATED_SINCE));
    }

    #[tokio::test]
    async fn a_held_resolver_never_asks_the_owner() {
        const JOB: &str = "lc-held-never-asks";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);
        let id = escalated(&fx, JOB, &gate).await;
        let mut stored = fx.job(JOB).await;

        for _ in 0..5 {
            on_held(&fx.state.pool, &mut stored).await.unwrap();
        }

        let stored = fx.job(JOB).await;
        assert!(stored.manifest.extra.contains_key(LAND_ESCALATED_SINCE));
        assert!(!stored.manifest.extra.contains_key(LAND_GRACE_RESTARTS_KEY));
        assert_eq!(land_attempts(&fx, JOB).await.unwrap_or(0), 0);
        assert!(fx.open_questions(JOB, &root).await.is_empty());
        let settled: Option<String> =
            sqlx::query_scalar("SELECT settled_reason FROM vcs_requests WHERE id = ?")
                .bind(id)
                .fetch_one(&fx.state.pool)
                .await
                .unwrap();
        assert!(
            settled.is_none(),
            "the request is still waiting in the queue"
        );
    }

    #[tokio::test]
    async fn clear_grace_removes_the_legacy_restart_counter() {
        let fx = Fixture::new().await;
        let mut stored = restart_grace(&fx, "lc-clear", 1).await;
        stored
            .manifest
            .extra
            .insert(LAND_GRACE_RESTARTS_KEY.to_owned(), json!(2));
        assert!(clear_grace(&mut stored));
        assert!(!stored.manifest.extra.contains_key(LAND_GRACE_RESTARTS_KEY));
        assert!(!stored.manifest.extra.contains_key(LAND_ESCALATED_SINCE));
    }

    #[tokio::test]
    async fn a_blocked_landing_parks_with_its_question_and_spends_no_attempt() {
        const JOB: &str = "lc-blocked";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);
        landable_job(&fx, JOB).await;
        fx.tick(JOB, &gate).await;
        end_the_landing(&fx, JOB, "blocked", "dirty file a.rs").await;

        fx.tick(JOB, &gate).await;

        assert_eq!(land_attempts(&fx, JOB).await.unwrap_or(0), 0);
        let questions = fx.open_questions(JOB, &root).await;
        assert_eq!(questions, [blocked_question("dirty file a.rs")]);
        let stored = fx.job(JOB).await;
        assert!(!stored.manifest.extra.contains_key(LAND_BLOCKED_KEY));
        // Unanswered, the landing is not queued again.
        fx.tick(JOB, &gate).await;
        assert_eq!(fx.requests().await, 1);
    }

    #[tokio::test]
    async fn a_waiting_finisher_does_not_hold_back_the_landing() {
        let fx = Fixture::new().await;
        sqlx::query(
            "UPDATE autopilot_global SET max_concurrent_slots = 3, max_concurrent_total = 9",
        )
        .execute(&fx.state.pool)
        .await
        .unwrap();
        landable_job(&fx, "lc-finish-class").await;
        let mut stored = fx.job("lc-finish-class").await;
        stored.project_id = Some("lc-finish-class-project".to_owned());
        concurrency::note_finisher_refused("lc-finish-class-project");
        assert_eq!(
            concurrency::room_for(&fx.state.pool, "lc-finish-class-project")
                .await
                .unwrap(),
            Some(concurrency::NoRoom::FinishersWaiting),
            "a start is held by the waiting finisher"
        );

        assert_eq!(no_room_reason(&fx.state.pool, &stored).await, None);
    }
}
