//! The stalled-tree detector.
//!
//! `landing_step` and `branch_step` return `Ok(())` when what they wait for never comes, and nothing
//! else watches. A job that is not finished, has no live run, has no open decision and has not
//! changed for [`STALL_SECS`] is stalled. The detector writes a feed line and walks the
//! `ladder::Kind::Stalled` ladder:
//!
//! - the first rungs are a nudge: a stale merge backoff is dropped, and the next driver pass looks
//!   at the job again;
//! - then one rescue run (`rescue::attempt`) on the node the job waits for;
//! - then the owner is asked (`decisions::park_or_ask`). Its answer is a fresh allowance.
//!
//! Each action rewrites the job, which restarts the quiet time, so the rungs are `STALL_SECS` apart.

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::json;

use super::auto_resolve;
use super::decisions;
use super::http::job_lock;
use super::ladder::{self, Kind, Spent, Step};
use super::merge_recovery;
use super::model::{JOB_TERMINAL_STATE, Manifest, TERMINAL_STATES};
use super::relaunch::run_is_live;
use super::rescue;
use super::store::{self, TreeJob};
use crate::state::AppState;

/// A job that does not change for this long, with nothing running and nobody asked, is stalled.
pub(super) const STALL_SECS: i64 = 30 * 60;
/// The record of the rungs spent, on `manifest.extra`: `{"nudges": n, "at": <updated_at it wrote>}`.
const RECORD_KEY: &str = "stalled";
/// Marks the episode announced on the feed: `{"at": <updated_at the check left>}`. While the job
/// carries that `updated_at` only the detector has touched it, so the episode goes on.
const ANNOUNCED_KEY: &str = "stalled_announced";

/// Whether the job has been quiet for [`STALL_SECS`] at `now`.
fn quiet(job: &TreeJob, now: DateTime<Utc>) -> bool {
    DateTime::parse_from_rfc3339(&job.updated_at)
        .is_ok_and(|at| now - at.with_timezone(&Utc) >= chrono::Duration::seconds(STALL_SECS))
}

/// Whether the tree only waits to be admitted: a branch start is queued for room, or the root run
/// has not started yet (`root_pending`). The driver replays both each sweep without rewriting the
/// job, so its quiet time grows; that is waiting, and spends no nudge, diagnose run or question.
fn waits_on_admission(job: &TreeJob) -> bool {
    super::pending_start::has_pending_starts(&job.manifest)
        || job.manifest.extra.contains_key(super::root_pending::MARKER)
}

/// The nudges already spent. A record whose `at` is not the job's `updated_at` was written before
/// the job moved again: that stall is over and the count starts from nothing.
fn nudges_spent(job: &TreeJob) -> i64 {
    let Some(record) = job.manifest.extra.get(RECORD_KEY) else {
        return 0;
    };
    if record["at"].as_str() != Some(job.updated_at.as_str()) {
        return 0;
    }
    record["nudges"].as_i64().unwrap_or(0)
}

/// Whether this stall episode already has its feed line: the job has not changed since the detector
/// last wrote it. Any other change is progress and ends the episode.
fn announced(job: &TreeJob) -> bool {
    job.manifest
        .extra
        .get(ANNOUNCED_KEY)
        .is_some_and(|mark| mark["at"].as_str() == Some(job.updated_at.as_str()))
}

/// Marks the episode announced, at the `updated_at` the job now carries.
fn mark_announced(job: &mut TreeJob) {
    let at = job.updated_at.clone();
    job.manifest
        .extra
        .insert(ANNOUNCED_KEY.to_owned(), json!({ "at": at }));
}

/// The node the job waits for: the first branch still in play, else the root.
fn subject_node(job: &TreeJob) -> String {
    job.manifest
        .branches
        .values()
        .filter(|branch| !TERMINAL_STATES.contains(&branch.state.as_str()))
        .find_map(|branch| branch.node_id.clone())
        .unwrap_or_else(|| job.root_node_id.clone())
}

/// Whether a node of the job is paused on the weekly quota until a reset still to come:
/// that wait lasts days and is not a stall.
async fn paused_on_quota(
    state: &AppState,
    job: &TreeJob,
    now: DateTime<Utc>,
) -> Result<bool, String> {
    let runs: Vec<Option<String>> =
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE tree_job_id = ? OR id = ?")
            .bind(&job.id)
            .bind(&job.root_node_id)
            .fetch_all(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
    for run in runs.into_iter().flatten() {
        if super::wrap::quota_resume_at(&state.pool, &run)
            .await?
            .is_some_and(|resume| now < resume)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether any node of the job has a live run.
async fn has_live_run(state: &AppState, job: &TreeJob) -> Result<bool, String> {
    let runs: Vec<Option<String>> =
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE tree_job_id = ? OR id = ?")
            .bind(&job.id)
            .bind(&job.root_node_id)
            .fetch_all(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
    for run in runs.into_iter().flatten() {
        if run_is_live(&state.pool, &run)
            .await
            .map_err(|e| e.to_string())?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The key on `manifest.extra` that holds the gate-progress signature last seen.
const GATE_SIG_KEY: &str = "gate_progress_sig";
/// The `Branch.extra` key that holds the branch's gate tickets as `tree_status` shows them.
pub(crate) const GATE_VIEW_KEY: &str = "gate_progress";

/// The gate tickets of every branch still in play, as `gate::describe_ticket` shows them, with the
/// branch name. Read-only (`classify: false`): no master proof is started by looking.
pub(super) async fn gate_progress(
    state: &AppState,
    job: &TreeJob,
) -> Result<Vec<(String, serde_json::Value)>, String> {
    let mut out = Vec::new();
    for (name, branch) in &job.manifest.branches {
        if TERMINAL_STATES.contains(&branch.state.as_str()) {
            continue;
        }
        for view in super::gate::branch_progress(&state.pool, branch).await? {
            out.push((name.clone(), view));
        }
    }
    Ok(out)
}

/// Replaces every branch's stored gate view in `shown` (the serialized `manifest`) with its tickets
/// as they are now: the stored view is only as fresh as the last [`check`], which does not run while
/// the driver sits in a gate wait. A finished branch, or one holding no ticket, shows none. Writes
/// nothing and takes no job lock.
pub(super) async fn refresh_gate_views(
    pool: &sqlx::SqlitePool,
    manifest: &Manifest,
    shown: &mut serde_json::Value,
) -> Result<(), String> {
    for (name, branch) in &manifest.branches {
        let views = if TERMINAL_STATES.contains(&branch.state.as_str()) {
            Vec::new()
        } else {
            super::gate::branch_progress(pool, branch).await?
        };
        let Some(entry) = shown
            .get_mut("branches")
            .and_then(|branches| branches.get_mut(name.as_str()))
            .and_then(serde_json::Value::as_object_mut)
        else {
            continue;
        };
        if views.is_empty() {
            entry.remove(GATE_VIEW_KEY);
        } else {
            entry.insert(GATE_VIEW_KEY.to_owned(), json!(views));
        }
    }
    Ok(())
}

/// Drops the gate tickets of branches in play that the verify queue no longer knows, so the branch's
/// next gate submits a fresh one at once instead of waiting on a ticket that can never finish.
async fn forget_orphaned_tickets(state: &AppState, job: &mut TreeJob) -> Result<(), String> {
    let mut changed = false;
    for branch in job.manifest.branches.values_mut() {
        if TERMINAL_STATES.contains(&branch.state.as_str()) {
            continue;
        }
        let keys = super::gate::orphaned_keys(&state.pool, branch).await?;
        changed |= super::gate::forget_tickets(branch, &keys);
    }
    if changed {
        store::update(&state.pool, job)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Whether any of those tickets is still queued or running. That wait is the verify queue's, not a
/// stall: nothing is nudged, parked or diagnosed until the ticket ends.
fn waits_on_verify(progress: &[(String, serde_json::Value)]) -> bool {
    progress
        .iter()
        .any(|(_, view)| view["waiting_on_verify"] == json!(true))
}

/// Stamps `updated_at` when a gate ticket changes state, so a branch progressing in the queue is
/// not read as frozen. Answers whether it wrote.
async fn stamp_gate_progress(
    state: &AppState,
    job: &mut TreeJob,
    progress: &[(String, serde_json::Value)],
    now: DateTime<Utc>,
) -> Result<bool, String> {
    let signature = progress
        .iter()
        .map(|(name, view)| format!("{name}={}", super::gate::progress_signature(view)))
        .collect::<Vec<_>>()
        .join(";");
    let seen = job
        .manifest
        .extra
        .get(GATE_SIG_KEY)
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if seen == signature {
        return Ok(false);
    }
    job.manifest
        .extra
        .insert(GATE_SIG_KEY.to_owned(), json!(signature));
    // What `tree_status` shows per branch (`Branch.extra` is flattened into the branch).
    for (name, branch) in &mut job.manifest.branches {
        let views: Vec<&serde_json::Value> = progress
            .iter()
            .filter(|(owner, _)| owner == name)
            .map(|(_, view)| view)
            .collect();
        if views.is_empty() {
            branch.extra.remove(GATE_VIEW_KEY);
        } else {
            branch.extra.insert(GATE_VIEW_KEY.to_owned(), json!(views));
        }
    }
    if !signature.is_empty() {
        job.updated_at = now.to_rfc3339_opts(SecondsFormat::Secs, false);
    }
    store::update(&state.pool, job)
        .await
        .map_err(|e| e.to_string())?;
    Ok(true)
}

async fn has_open_decision(state: &AppState, job: &TreeJob) -> Result<bool, String> {
    let open: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM decisions WHERE tree_id = ? AND status = ?")
            .bind(&job.id)
            .bind(decisions::STATUS_OPEN)
            .fetch_one(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
    Ok(open > 0)
}

/// Looks at one job and, when it is stalled, acts. A failure is logged and never stops the driver.
pub(super) async fn check_job(state: &AppState, job_id: &str) {
    if let Err(error) = check(state, job_id, Utc::now()).await {
        tracing::warn!(job = job_id, %error, "stalled-tree check failed");
    }
}

pub(super) async fn check(
    state: &AppState,
    job_id: &str,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let pool = &state.pool;
    let park = {
        let lock = job_lock(job_id);
        let _held = lock.lock().await;
        let Some(mut job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
            return Ok(());
        };
        if job.state != JOB_TERMINAL_STATE {
            forget_orphaned_tickets(state, &mut job).await?;
        }
        let progress = if job.state == JOB_TERMINAL_STATE {
            Vec::new()
        } else {
            gate_progress(state, &job).await?
        };
        if job.state != JOB_TERMINAL_STATE {
            stamp_gate_progress(state, &mut job, &progress, now).await?;
        }
        if job.state == JOB_TERMINAL_STATE
            || super::after::is_waiting(&job)
            || waits_on_admission(&job)
            || !quiet(&job, now)
            || has_live_run(state, &job).await?
            || has_open_decision(state, &job).await?
            || paused_on_quota(state, &job, now).await?
            || waits_on_verify(&progress)
            || super::land_owner::waiting(pool, &job).await?
        {
            return Ok(());
        }
        let spent = nudges_spent(&job);
        let node = subject_node(&job);
        let minutes = STALL_SECS / 60;
        // One feed line per stall episode, not one per rung.
        if !announced(&job) {
            let line = format!(
                "{}: the tree has not moved for {minutes} minutes: nothing runs and nobody is asked",
                super::store::short_name(pool, &job).await
            );
            if let Err(error) = crate::feed::append(
                pool,
                job.project_id.as_deref(),
                "work_tree_stalled",
                &line,
                None,
                None,
            )
            .await
            {
                tracing::warn!(job = job_id, %error, "could not announce the stalled tree");
            }
        }
        let decides_itself = auto_resolve::Config::load(&job.manifest.project_root).enabled;
        let step = ladder::next_step(
            Kind::Stalled,
            Spent {
                retries: spent,
                ..Spent::default()
            },
        );
        let mut question = None;
        match step {
            Step::Retry { .. } => {
                let names: Vec<String> = job.manifest.branches.keys().cloned().collect();
                for name in names {
                    merge_recovery::clear(&mut job, &name);
                }
                record(&mut job, spent + 1, now);
            }
            Step::Diagnose
                if rescue_started(state, &job.id, &node, minutes, decides_itself).await? =>
            {
                record(&mut job, spent + 1, now);
            }
            Step::Diagnose | Step::Park => {
                // The owner's answer is a fresh allowance.
                job.manifest.extra.remove(RECORD_KEY);
                question = Some(format!(
                    "The tree has not moved for {minutes} minutes: nothing runs, nobody is asked, and nudging and a diagnose run did not move it. What should it do?"
                ));
                job.updated_at = now.to_rfc3339_opts(SecondsFormat::Secs, false);
            }
        }
        mark_announced(&mut job);
        store::update(pool, &job).await.map_err(|e| e.to_string())?;
        question.map(|question| (node, question))
    };
    if let Some((node, question)) = park {
        decisions::park_or_ask(pool, job_id, &node, &question)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Appended to a stalled tree's diagnose run when the tree decides itself: it settles what the tree
/// waits for from the state and the original mandate, instead of leaving it to the owner.
const DECISION_RUN_SUFFIX: &str = "\n\nYou are the tree's own decision run: whatever the tree is waiting for, decide it yourself from the current state and the original mandate and act on it. Only a governance file, a path widening, a budget raise or a ticket's owner is left to the owner; say so in your handoff if that is what blocks the tree.";

/// Whether the tree may still request a decision run for `node`: the flag is on and the per-node and
/// per-job caps (`decision_runs_per_node`, `decision_runs_per_job`) leave room.
async fn decision_run_allowed(state: &AppState, job_id: &str, node: &str) -> Result<bool, String> {
    let Some(job) = store::load(&state.pool, job_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(false);
    };
    let config = auto_resolve::Config::load(&job.manifest.project_root);
    let mut counts = [0_i64; 2];
    for (slot, column) in counts.iter_mut().zip(["node_id", "tree_id"]) {
        let value = if column == "node_id" { node } else { job_id };
        // `AssertSqlSafe`: `column` is one of two literal names, and the value is bound.
        *slot = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM decisions WHERE origin IN ('auto', 'driver') AND {column} = ?"
        )))
        .bind(value)
        .fetch_one(&state.pool)
        .await
        .map_err(|e| e.to_string())?;
    }
    Ok(
        auto_resolve::verdict(&config, "ordinary", counts[0], counts[1])
            == auto_resolve::Verdict::Resolve,
    )
}

/// Stamps the job with the rungs spent, so the next stall can tell it is the same one.
fn record(job: &mut TreeJob, nudges: i64, now: DateTime<Utc>) {
    let at = now.to_rfc3339_opts(SecondsFormat::Secs, false);
    job.updated_at.clone_from(&at);
    job.manifest
        .extra
        .insert(RECORD_KEY.to_owned(), json!({ "nudges": nudges, "at": at }));
}

/// The rescue run of the node the job waits for. `false` when the node has no run to follow, the
/// allowance is spent, or the run cannot be started: the owner is asked instead.
///
/// With `autonomy.tree_decides_itself` on it is the tree's own decision run
/// ([`DECISION_RUN_SUFFIX`]), only while the caps allow one more. Off, it is a plain diagnose run.
async fn rescue_started(
    state: &AppState,
    job_id: &str,
    node: &str,
    minutes: i64,
    decides_itself: bool,
) -> Result<bool, String> {
    if decides_itself && !decision_run_allowed(state, job_id, node).await? {
        return Ok(false);
    }
    let dead_run: Option<Option<String>> =
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
            .bind(node)
            .fetch_optional(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
    let Some(dead_run) = dead_run.flatten() else {
        return Ok(false);
    };
    let mut suffix = format!(
        "\n\nThe tree this node belongs to has not moved for {minutes} minutes: nothing runs and nobody is asked. This is a diagnose run: find out what the tree is waiting for (a branch, a merge, a gate, a landing), fix it if you can, and finish the node, or say in your handoff what blocks it."
    );
    if decides_itself {
        suffix.push_str(DECISION_RUN_SUFFIX);
    }
    match rescue::attempt(state, node, &dead_run, &suffix).await {
        Ok(started) => Ok(started),
        Err(error) => {
            tracing::warn!(node, %error, "could not start the stalled tree's diagnose run");
            Ok(false)
        }
    }
}

// One `work_tree_stalled` feed line per stall episode, and the decision run before the owner is asked.
#[cfg(test)]
mod episode_tests {
    use chrono::{DateTime, Utc};

    use super::{ANNOUNCED_KEY, STALL_SECS, announced, check, mark_announced, store};
    use crate::tree_job::driver::tests::{Fixture, code_branch};

    const JOB: &str = "episode-job";

    async fn feed_lines(fx: &Fixture) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM feed WHERE kind = 'work_tree_stalled'")
            .fetch_one(&fx.state.pool)
            .await
            .unwrap()
    }

    fn step(at: DateTime<Utc>) -> DateTime<Utc> {
        at + chrono::Duration::minutes(STALL_SECS / 60 + 1)
    }

    #[test]
    fn an_episode_is_announced_only_while_the_job_is_as_the_detector_left_it() {
        let mut job = crate::tree_job::store::TreeJob {
            id: "j".to_owned(),
            root_node_id: "r".to_owned(),
            project_id: None,
            feature_branch: None,
            goal: "g".to_owned(),
            state: "open".to_owned(),
            manifest: crate::tree_job::model::Manifest::new("j", "feat/x", "g", "/repo", &[]),
            contract: None,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            updated_at: "2026-01-01T00:00:00Z".to_owned(),
        };
        assert!(!announced(&job));
        mark_announced(&mut job);
        assert!(announced(&job));
        job.updated_at = "2026-01-01T01:00:00Z".to_owned();
        assert!(!announced(&job), "progress ends the episode");
        assert!(job.manifest.extra.contains_key(ANNOUNCED_KEY));
    }

    #[tokio::test]
    async fn every_rung_of_one_episode_shares_one_feed_line() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;

        let mut at = Utc::now();
        for _ in 0..4 {
            at = step(at);
            check(&fx.state, JOB, at).await.unwrap();
        }

        assert_eq!(feed_lines(&fx).await, 1);
    }

    #[tokio::test]
    async fn progress_between_two_stalls_gives_each_its_own_line() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;

        let mut at = step(Utc::now());
        check(&fx.state, JOB, at).await.unwrap();
        at = step(at);
        check(&fx.state, JOB, at).await.unwrap();
        assert_eq!(feed_lines(&fx).await, 1);

        // The tree moves: somebody else rewrites the job.
        let mut job = fx.job(JOB).await;
        // The detector stamped `updated_at = at` itself, so the mover must write a different value.
        job.updated_at =
            (at + chrono::Duration::seconds(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
        store::update(&fx.state.pool, &job).await.unwrap();

        at = step(at);
        check(&fx.state, JOB, at).await.unwrap();
        assert_eq!(feed_lines(&fx).await, 2);
    }

    #[tokio::test]
    async fn with_the_flag_off_the_ladder_is_the_same_and_still_one_line() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;
        let dir = std::env::temp_dir().join(format!("stalled-episode-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".nucleos/workflow")).unwrap();
        std::fs::write(
            dir.join(".nucleos/workflow/speed.yaml"),
            "autonomy:\n  tree_decides_itself: false\n",
        )
        .unwrap();
        let mut job = fx.job(JOB).await;
        job.manifest.project_root = dir.to_string_lossy().into_owned();
        store::update(&fx.state.pool, &job).await.unwrap();

        let mut at = Utc::now();
        for _ in 0..6 {
            at = step(at);
            check(&fx.state, JOB, at).await.unwrap();
        }

        assert_eq!(feed_lines(&fx).await, 1);
        std::fs::remove_dir_all(dir).ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::driver::tests::{Fixture, code_branch, root_node_of};

    const JOB: &str = "stall-job";

    fn later(minutes: i64) -> DateTime<Utc> {
        Utc::now() + chrono::Duration::minutes(minutes)
    }

    async fn fresh(fx: &Fixture) {
        let mut job = fx.job(JOB).await;
        job.updated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, false);
        store::update(&fx.state.pool, &job).await.unwrap();
    }

    async fn feed_lines(fx: &Fixture) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM feed WHERE kind = 'work_tree_stalled'")
            .fetch_one(&fx.state.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_job_that_moved_recently_is_not_stalled() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;
        fresh(&fx).await;

        check(&fx.state, JOB, Utc::now()).await.unwrap();

        assert_eq!(feed_lines(&fx).await, 0);
        assert!(!fx.job(JOB).await.manifest.extra.contains_key(RECORD_KEY));
    }

    #[tokio::test]
    async fn a_live_run_keeps_a_quiet_job_from_being_stalled() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "fixing", None)], None)
            .await;
        fx.run_live(&root_node_of(JOB)).await;

        check(&fx.state, JOB, Utc::now()).await.unwrap();

        assert_eq!(feed_lines(&fx).await, 0);
    }

    #[tokio::test]
    async fn an_open_decision_keeps_a_quiet_job_from_being_stalled() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;
        decisions::ask_pending(&fx.state.pool, JOB, &root_node_of(JOB), "which one?")
            .await
            .unwrap();

        check(&fx.state, JOB, Utc::now()).await.unwrap();

        assert_eq!(feed_lines(&fx).await, 0);
    }

    /// A tree whose node died on the weekly limit waits for the reset: not stalled, no nudge spent.
    #[tokio::test]
    async fn a_tree_paused_on_the_weekly_quota_is_not_stalled_before_its_reset() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;
        let run = fx.run_ended(&root_node_of(JOB), None).await;
        let now = Utc::now();
        let reset = now + chrono::Duration::hours(3);
        let stdout = json!({
            "type": "result", "subtype": "success", "is_error": true,
            "terminal_reason": "api_error", "api_error_status": 429,
            "result": format!("You've hit your weekly limit · resets {} (UTC)", reset.format("%I:%M%P")),
        })
        .to_string();
        sqlx::query("UPDATE runs SET status = 'failed', stdout = ?, completed_at = ? WHERE id = ?")
            .bind(stdout)
            .bind(now.to_rfc3339())
            .bind(run)
            .execute(&fx.state.pool)
            .await
            .unwrap();

        // Quiet for far longer than the stall time, yet before the reset: paused, not stalled.
        for hours in [1, 2] {
            let at = now + chrono::Duration::hours(hours);
            assert!(quiet(&fx.job(JOB).await, at));
            check(&fx.state, JOB, at).await.unwrap();
        }
        assert_eq!(feed_lines(&fx).await, 0);
        assert_eq!(
            nudges_spent(&fx.job(JOB).await),
            0,
            "the pause spends nothing"
        );

        // Past the reset the pause is over: a tree still not moving is stalled as any other.
        check(&fx.state, JOB, now + chrono::Duration::hours(5))
            .await
            .unwrap();
        assert_eq!(feed_lines(&fx).await, 1);
    }

    #[tokio::test]
    async fn a_stalled_job_gets_a_feed_line_and_a_nudge_that_restarts_the_quiet_time() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;
        let mut job = fx.job(JOB).await;
        job.manifest.branches.get_mut("api").unwrap().extra.insert(
            merge_recovery::MERGE_BACKOFF_UNTIL.to_owned(),
            json!(later(60).to_rfc3339()),
        );
        store::update(&fx.state.pool, &job).await.unwrap();

        check(&fx.state, JOB, Utc::now()).await.unwrap();

        assert_eq!(feed_lines(&fx).await, 1);
        let after = fx.job(JOB).await;
        assert_eq!(nudges_spent(&after), 1);
        assert!(
            !merge_recovery::backing_off(&after.manifest.branches["api"].extra),
            "a stale merge backoff is dropped"
        );
        // It moved just now: a second look finds nothing to do.
        check(&fx.state, JOB, Utc::now()).await.unwrap();
        assert_eq!(feed_lines(&fx).await, 1);
    }

    #[tokio::test]
    async fn after_the_nudges_one_diagnose_run_starts_and_then_the_owner_is_asked() {
        let fx = Fixture::new().await;
        fx.seed_job(
            JOB,
            vec![code_branch("api", "green", Some("stall-api"))],
            None,
        )
        .await;
        fx.add_node(JOB, "stall-api", "leaf").await;
        fx.save_launch("stall-api").await;
        fx.run_ended("stall-api", None).await;

        let mut at = Utc::now();
        // The ladder's retries are nudges.
        for _ in 0..4 {
            at += chrono::Duration::minutes(STALL_SECS / 60 + 1);
            check(&fx.state, JOB, at).await.unwrap();
        }
        assert_eq!(fx.launches("stall-api", "rescue-").await, 0);

        at += chrono::Duration::minutes(STALL_SECS / 60 + 1);
        check(&fx.state, JOB, at).await.unwrap();
        assert_eq!(fx.launches("stall-api", "rescue-").await, 1);
        assert!(fx.open_questions(JOB, "stall-api").await.is_empty());

        // The diagnose run ended without moving anything: the owner is asked, once.
        fx.relaunched_run_reports("stall-api", "failed").await;
        for _ in 0..2 {
            at += chrono::Duration::minutes(STALL_SECS / 60 + 1);
            check(&fx.state, JOB, at).await.unwrap();
        }
        assert_eq!(fx.launches("stall-api", "rescue-").await, 1);
        assert_eq!(fx.open_questions(JOB, "stall-api").await.len(), 1);
        assert_eq!(feed_lines(&fx).await, 1, "one line for the whole episode");
    }

    /// A quiet tree whose dead node could get a diagnose run; `extra` goes on its manifest.
    async fn quiet_tree_with(fx: &Fixture, extra: Option<(&str, serde_json::Value)>) {
        fx.seed_job(
            JOB,
            vec![code_branch("api", "green", Some("stall-api"))],
            None,
        )
        .await;
        fx.add_node(JOB, "stall-api", "leaf").await;
        fx.save_launch("stall-api").await;
        fx.run_ended("stall-api", None).await;
        if let Some((key, value)) = extra {
            let mut job = fx.job(JOB).await;
            job.manifest.extra.insert(key.to_owned(), value);
            store::update(&fx.state.pool, &job).await.unwrap();
        }
    }

    /// Walks the whole ladder (nudges, diagnose, question) and asserts none of it happened.
    async fn assert_never_stalled(fx: &Fixture) {
        let mut at = Utc::now();
        for _ in 0..8 {
            at += chrono::Duration::minutes(STALL_SECS / 60 + 1);
            check(&fx.state, JOB, at).await.unwrap();
        }
        assert_eq!(
            feed_lines(fx).await,
            0,
            "waiting for admission is not a stall"
        );
        assert_eq!(nudges_spent(&fx.job(JOB).await), 0);
        assert_eq!(
            fx.launches("stall-api", "rescue-").await,
            0,
            "no diagnose run"
        );
        assert!(fx.open_questions(JOB, "stall-api").await.is_empty());
    }

    #[tokio::test]
    async fn a_quiet_tree_with_only_pending_starts_is_not_stalled_and_starts_no_diagnose_run() {
        let fx = Fixture::new().await;
        let pending = json!({ "web": { "reason": "no free slot" } });
        quiet_tree_with(&fx, Some(("pending_starts", pending))).await;

        assert_never_stalled(&fx).await;
    }

    #[tokio::test]
    async fn a_quiet_root_pending_tree_is_not_stalled() {
        let fx = Fixture::new().await;
        let marker = json!({ "reason": "disk", "since": "2026-12-07T00:00:00Z" });
        quiet_tree_with(&fx, Some((super::super::root_pending::MARKER, marker))).await;

        assert_never_stalled(&fx).await;
    }

    #[tokio::test]
    async fn a_quiet_tree_with_no_pending_start_and_no_live_run_is_still_stalled() {
        let fx = Fixture::new().await;
        // An emptied queue waits on nothing.
        quiet_tree_with(&fx, Some(("pending_starts", json!({})))).await;

        check(&fx.state, JOB, later(STALL_SECS / 60 + 1))
            .await
            .unwrap();

        assert_eq!(feed_lines(&fx).await, 1);
        assert_eq!(nudges_spent(&fx.job(JOB).await), 1);
    }

    /// A verify ticket with one unit, queued; answers `(ticket id, run id)`.
    async fn queued_ticket(fx: &Fixture) -> (i64, i64) {
        use crate::verify::{runs, store as verify_store};
        let run = runs::enqueue(
            &fx.state.pool,
            &runs::Request {
                project_id: None,
                worktree: "wt".to_owned(),
                scope: "scope".to_owned(),
                origin: "test".to_owned(),
                origin_id: None,
                requested_by: "test".to_owned(),
                group_name: Some("core".to_owned()),
                kind: Some("test".to_owned()),
                argv: vec!["true".to_owned()],
                fingerprint: None,
                priority: 1,
                weight: 1,
                timeout_ms: 1000,
            },
            0,
        )
        .await
        .unwrap();
        let ticket = verify_store::insert_request(
            &fx.state.pool,
            &verify_store::NewRequest {
                project_id: "p",
                worktree: "wt",
                kind: "test",
                scope: "scope",
                base: None,
                priority: 1,
                caller: "test",
                note: None,
                unclaimed: &[],
            },
        )
        .await
        .unwrap();
        verify_store::set_plan(
            &fx.state.pool,
            ticket,
            &[verify_store::PlannedUnit {
                group: Some("core".to_owned()),
                argv: vec!["true".to_owned()],
                why: "test".to_owned(),
                fingerprint: None,
                cacheable: false,
                run_id: Some(run.id),
                cached_from: None,
                skipped: None,
            }],
        )
        .await
        .unwrap();
        (ticket, run.id)
    }

    async fn wait_on(fx: &Fixture, key: &str, ticket: i64) {
        let mut job = fx.job(JOB).await;
        job.manifest
            .branches
            .get_mut("api")
            .unwrap()
            .extra
            .insert(key.to_owned(), json!({ "ticket": ticket, "head": "abc" }));
        store::update(&fx.state.pool, &job).await.unwrap();
    }

    /// A branch that only waits on a queued verify ticket is not a stalled tree: no feed line, no
    /// nudge, no park, no decision run; once the ticket ends, a quiet tree is stalled as any other.
    /// One fixture per test: a second `Fixture::new` in one test breaks the lock order.
    async fn waiting_on_a_queued_ticket_is_not_stalled(key: &str) {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;
        let (ticket, run) = queued_ticket(&fx).await;
        wait_on(&fx, key, ticket).await;

        let mut at = Utc::now();
        for _ in 0..8 {
            at += chrono::Duration::minutes(STALL_SECS / 60 + 1);
            check(&fx.state, JOB, at).await.unwrap();
        }
        assert_eq!(feed_lines(&fx).await, 0, "{key}");
        assert_eq!(nudges_spent(&fx.job(JOB).await), 0, "{key}");
        assert!(fx.open_questions(JOB, &root_node_of(JOB)).await.is_empty());

        sqlx::query("UPDATE verify_runs SET status = 'passed' WHERE id = ?")
            .bind(run)
            .execute(&fx.state.pool)
            .await
            .unwrap();
        // The ticket ending is itself a change: it stamps the job, then the quiet time restarts.
        at += chrono::Duration::minutes(STALL_SECS / 60 + 1);
        check(&fx.state, JOB, at).await.unwrap();
        assert_eq!(
            feed_lines(&fx).await,
            0,
            "{key}: the end of the ticket is progress"
        );
        at += chrono::Duration::minutes(STALL_SECS / 60 + 1);
        check(&fx.state, JOB, at).await.unwrap();
        assert_eq!(feed_lines(&fx).await, 1, "{key}: stalled once it ended");
    }

    #[tokio::test]
    async fn a_branch_waiting_on_a_queued_gate_ticket_is_not_stalled() {
        waiting_on_a_queued_ticket_is_not_stalled("gate_ticket").await;
    }

    #[tokio::test]
    async fn a_branch_waiting_on_a_queued_gate_check_ticket_is_not_stalled() {
        waiting_on_a_queued_ticket_is_not_stalled("gate_check_ticket").await;
    }

    #[tokio::test]
    async fn a_branch_waiting_on_a_queued_gate_recheck_ticket_is_not_stalled() {
        waiting_on_a_queued_ticket_is_not_stalled("gate_recheck_ticket").await;
    }

    #[tokio::test]
    async fn a_gate_ticket_changing_state_stamps_the_job_and_names_the_wait() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;
        let (ticket, run) = queued_ticket(&fx).await;
        wait_on(&fx, "gate_check_ticket", ticket).await;

        let first = Utc::now() + chrono::Duration::minutes(5);
        check(&fx.state, JOB, first).await.unwrap();
        let job = fx.job(JOB).await;
        assert_eq!(
            DateTime::parse_from_rfc3339(&job.updated_at)
                .unwrap()
                .timestamp(),
            first.timestamp()
        );
        let progress = gate_progress(&fx.state, &job).await.unwrap();
        assert!(waits_on_verify(&progress));
        assert_eq!(progress[0].1["units"][0]["status"], "queued");

        // Unchanged ticket: no new stamp.
        check(&fx.state, JOB, first + chrono::Duration::minutes(5))
            .await
            .unwrap();
        assert_eq!(fx.job(JOB).await.updated_at, job.updated_at);

        sqlx::query("UPDATE verify_runs SET status = 'running' WHERE id = ?")
            .bind(run)
            .execute(&fx.state.pool)
            .await
            .unwrap();
        let later = first + chrono::Duration::minutes(10);
        check(&fx.state, JOB, later).await.unwrap();
        assert_eq!(
            DateTime::parse_from_rfc3339(&fx.job(JOB).await.updated_at)
                .unwrap()
                .timestamp(),
            later.timestamp()
        );
    }

    /// The stored view names only the finished check ticket while the branch waits on its gate
    /// ticket: the read shows both as they are now, the live one first, and writes nothing.
    #[tokio::test]
    async fn the_read_view_shows_the_live_gate_ticket_a_stored_view_omits() {
        let fx = Fixture::new().await;
        fx.seed_job(
            JOB,
            vec![
                code_branch("api", "green", None),
                code_branch("web", "green", None),
            ],
            None,
        )
        .await;
        let (check_ticket, check_run) = queued_ticket(&fx).await;
        sqlx::query("UPDATE verify_runs SET status = 'passed' WHERE id = ?")
            .bind(check_run)
            .execute(&fx.state.pool)
            .await
            .unwrap();
        let (gate_ticket, _) = queued_ticket(&fx).await;
        wait_on(&fx, "gate_check_ticket", check_ticket).await;
        wait_on(&fx, "gate_ticket", gate_ticket).await;
        let mut job = fx.job(JOB).await;
        let stale = json!([{ "ticket": check_ticket, "waiting_on_verify": true }]);
        for branch in job.manifest.branches.values_mut() {
            branch.extra.insert(GATE_VIEW_KEY.to_owned(), stale.clone());
        }
        store::update(&fx.state.pool, &job).await.unwrap();
        let stored = serde_json::to_value(&job.manifest).unwrap();

        let mut shown = stored.clone();
        refresh_gate_views(&fx.state.pool, &job.manifest, &mut shown)
            .await
            .unwrap();

        let views = &shown["branches"]["api"][GATE_VIEW_KEY];
        assert_eq!(views[0]["key"], "gate_ticket");
        assert_eq!(views[0]["ticket"], gate_ticket);
        assert_eq!(views[0]["waiting_on_verify"], true);
        assert!(views[0]["last_progress_at"].is_string());
        assert_eq!(views[1]["ticket"], check_ticket);
        assert_eq!(views[1]["done"], true);
        assert!(shown["branches"]["web"].get(GATE_VIEW_KEY).is_none());
        let after = serde_json::to_value(&fx.job(JOB).await.manifest).unwrap();
        assert_eq!(after, stored);
    }

    #[tokio::test]
    async fn a_finished_job_is_never_stalled() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "merged", None)], None)
            .await;
        let mut job = fx.job(JOB).await;
        job.state = JOB_TERMINAL_STATE.to_owned();
        store::update(&fx.state.pool, &job).await.unwrap();

        check(&fx.state, JOB, Utc::now()).await.unwrap();

        assert_eq!(feed_lines(&fx).await, 0);
    }

    #[test]
    fn a_record_from_an_earlier_stall_counts_for_nothing() {
        let mut job = TreeJob {
            id: "j".to_owned(),
            root_node_id: "r".to_owned(),
            project_id: None,
            feature_branch: None,
            goal: "g".to_owned(),
            state: "open".to_owned(),
            manifest: crate::tree_job::model::Manifest::new("j", "feat/x", "g", "/repo", &[]),
            contract: None,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            updated_at: "2026-01-01T00:00:00Z".to_owned(),
        };
        record(
            &mut job,
            2,
            DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                .unwrap()
                .into(),
        );
        assert_eq!(nudges_spent(&job), 2);
        job.updated_at = "2026-01-01T01:00:00Z".to_owned();
        assert_eq!(nudges_spent(&job), 0);
    }
}
