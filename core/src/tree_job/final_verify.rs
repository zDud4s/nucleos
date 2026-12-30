//! The final verify of a tree, at the exact tip being landed.
//!
//! The tree's landing goes through the merge queue, and with the project's `gate_before_publish`
//! the queue measures the computed merge (every group, never narrowed) before it publishes
//! anything. So the verify already runs at the very commit that would land; this module only adds
//! what the driver does with the queue's answer:
//!
//! - a red there is a verdict about an unchanged tip, so retrying the landing would repeat it:
//!   the root node is started again with the failing tests as a "fix the integrated tip" run, and
//!   when it ends the landing runs the final verify again. The runs are counted on the ladder
//!   (`Kind::FinalFix`: its retries, then one rescue run, then the park), and only the park asks
//!   the owner, with the failing tests;
//!   A fix run that cannot be started is no reason to ask: it spends a retry and waits the
//!   ladder's backoff;
//! - an errored gate the machine caused (`is_load_reason`) is waited out with backoff and counts
//!   nothing until the cap of accumulated waiting (`manifest.extra.land_infra`);
//! - any other failure stays a counted attempt with backoff, and a verify that never measured gets
//!   the diagnose run before the park.
//!
//! The state lives in `manifest.extra.final_fix`: `{state, retries, diagnosed, failing}`, with the
//! state `requested` (a red was seen, no run started), `running` (the fix run is on), `settled`
//! (it ended and the landing goes again) or `parked` (the owner was asked). An owner's answer drops
//! the record, which is a fresh allowance.

use std::collections::BTreeSet;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Map, Value, json};
use sqlx::SqlitePool;

use super::driver::{Park, persist};
use super::ladder::{AutonomyLimits, Kind, Spent, Step};
use super::landing::LandSettlement;
use super::open::run_is_live;
use super::relaunch::{
    BUDGET_UNREADABLE, BudgetGate, FINAL_FIX_PREFIX, budget_gate, refusal_question, relaunch_node,
};
use super::rescue::{self, tail};
use super::retry::{
    LoadStep, is_load_reason, land_limit, land_question, load_step_for, set_land_record,
    waited_after,
};
use super::store::TreeJob;
use crate::state::AppState;
use crate::work_nodes;

/// The key of `Manifest.extra` that holds the fix record of the integrated tip.
pub(super) const FINAL_FIX_KEY: &str = "final_fix";
const REQUESTED: &str = "requested";
const RUNNING: &str = "running";
const SETTLED: &str = "settled";
const PARKED: &str = "parked";
/// Longest tail of the failing output that goes into the fix run's prompt.
const PROMPT_FAILING_MAX: usize = 3000;

/// The sentence the queue opens a red merge gate's failure with (`merge_gate_failed`).
const RED_MARKER: &str = "does not pass this project's gate";
/// Longest tail of the failing tests that goes into the question.
const FAILING_MAX: usize = 1500;
/// Most failing test names a reason lists.
const NAMES_MAX: usize = 40;
/// The key of `Manifest.extra` that holds the wait of a landing that was not measured.
pub(super) const LAND_INFRA_KEY: &str = "land_infra";
/// The key of a record stamping (RFC 3339) until when it waits.
const NOT_BEFORE: &str = "not_before";
/// The flag of a fix record asking only for the diagnose run, over a verify that never measured.
const UNMEASURED: &str = "unmeasured";
/// The flag of a fix record whose unmeasured verify already had its diagnose run.
const UNMEASURED_DIAGNOSED: &str = "unmeasured_diagnosed";

/// Whether a landing's failure reason is the merge gate's red, as opposed to an error.
pub(super) fn is_gate_red(reason: &str) -> bool {
    reason.contains(RED_MARKER)
}

/// The queue request's output, which holds the failing tests of a red gate.
async fn failing_tests(pool: &SqlitePool, request: i64) -> Option<String> {
    let output: Option<String> = sqlx::query_scalar::<_, Option<String>>(
        "SELECT output_tail FROM vcs_requests WHERE id = ?",
    )
    .bind(request)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .flatten();
    output.filter(|text| !text.trim().is_empty())
}

/// The names of the tests the landing's gate saw fail: what the units of its scope verify
/// recorded, plus whatever the queue's output names.
async fn failing_names(pool: &SqlitePool, request: i64, output: Option<&str>) -> BTreeSet<String> {
    let recorded: Vec<String> = sqlx::query_scalar(
        "SELECT r.failed_tests FROM verify_runs r JOIN verify_requests q ON r.origin_id = q.id \
         WHERE r.origin = ? AND q.caller = ? AND r.failed_tests IS NOT NULL",
    )
    .bind(crate::verify::runs::ORIGIN_VERIFY)
    .bind(format!("merge:{request}"))
    .fetch_all(pool)
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(request, %error, "could not read the failing tests of the final verify");
        Vec::new()
    });
    let mut names: BTreeSet<String> = recorded
        .iter()
        .filter_map(|json| serde_json::from_str::<crate::verify::failures::Failures>(json).ok())
        .flat_map(|failures| failures.tests)
        .collect();
    if let Some(failures) = output.and_then(crate::verify::failures::extract) {
        names.extend(failures.tests);
    }
    names
}

/// A landing the queue refused on a red gate carries the failing tests in its reason, in the job's
/// `land_failure` too; any other settlement is returned as it was.
pub(super) async fn with_failing_tests(
    pool: &SqlitePool,
    job: &mut TreeJob,
    request: i64,
    settled: LandSettlement,
) -> LandSettlement {
    let LandSettlement::NotLanded { reason } = settled else {
        return settled;
    };
    if !is_gate_red(&reason) {
        return LandSettlement::NotLanded { reason };
    }
    let output = failing_tests(pool, request).await;
    let names = failing_names(pool, request, output.as_deref()).await;
    let mut reason = match output {
        Some(output) => format!(
            "{reason}\nFailing output of the final verify:\n{}",
            tail(output.trim(), FAILING_MAX)
        ),
        None => reason,
    };
    // Last, so that a reason cut to its tail further on still names them.
    if !names.is_empty() {
        let listed: Vec<&str> = names.iter().take(NAMES_MAX).map(String::as_str).collect();
        reason.push_str(&format!(
            "\nFailing tests ({}): {}",
            names.len(),
            listed.join(", ")
        ));
    }
    job.manifest
        .extra
        .insert("land_failure".to_owned(), json!(reason));
    LandSettlement::NotLanded { reason }
}

// ---- the fix of the integrated tip -------------------------------------------------------------

fn record_of(job: &TreeJob) -> Map<String, Value> {
    job.manifest
        .extra
        .get(FINAL_FIX_KEY)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn store_record(job: &mut TreeJob, record: Map<String, Value>) {
    job.manifest
        .extra
        .insert(FINAL_FIX_KEY.to_owned(), Value::Object(record));
}

fn set_state(job: &mut TreeJob, state: &str) {
    let mut record = record_of(job);
    record.insert("state".to_owned(), json!(state));
    store_record(job, record);
}

/// A landing the queue refused on a red final verify asks for a fix run of the integrated tip: the
/// failing output is kept, the counts of the runs already made stay. The caller persists.
pub(super) fn request(job: &mut TreeJob, reason: &str) {
    let mut record = record_of(job);
    record.insert("state".to_owned(), json!(REQUESTED));
    record.insert(
        "failing".to_owned(),
        json!(tail(reason, PROMPT_FAILING_MAX)),
    );
    record.remove(UNMEASURED);
    store_record(job, record);
    // The verify measured: whatever the machine cost before is over.
    job.manifest.extra.remove(LAND_INFRA_KEY);
}

/// A landing that never got measured and used up its attempts gets one diagnose run before the
/// owner is asked. `false` when it already had one, and the caller parks. The caller persists.
pub(super) fn request_diagnosis(job: &mut TreeJob, reason: &str) -> bool {
    let mut record = record_of(job);
    let had_one = [UNMEASURED_DIAGNOSED, "diagnosed"]
        .iter()
        .any(|key| record.get(*key).and_then(Value::as_bool).unwrap_or(false));
    if had_one {
        return false;
    }
    record.insert("state".to_owned(), json!(REQUESTED));
    record.insert(
        "failing".to_owned(),
        json!(tail(reason, PROMPT_FAILING_MAX)),
    );
    record.insert(UNMEASURED.to_owned(), json!(true));
    store_record(job, record);
    // One attempt stays open: the landing that follows the diagnose run is the last one.
    set_land_record(job, land_limit(job) - 1, reason);
    true
}

// ---- waits -------------------------------------------------------------------------------------

fn stamp_after(delay: Duration) -> String {
    let until = Utc::now()
        + chrono::Duration::from_std(delay).unwrap_or_else(|_| chrono::Duration::minutes(30));
    until.to_rfc3339_opts(SecondsFormat::Secs, false)
}

fn still_waiting(record: Option<&Map<String, Value>>) -> bool {
    record
        .and_then(|record| record.get(NOT_BEFORE))
        .and_then(Value::as_str)
        .and_then(|until| DateTime::parse_from_rfc3339(until).ok())
        .is_some_and(|until| until > Utc::now())
}

/// A landing the machine could not measure (a timed out pool, a locked database, a full queue)
/// counts no attempt: it waits with backoff and `true` is returned. `false` for any other reason,
/// and once the accumulated wait reaches the cap, so that the caller counts it on the ladder.
/// The caller persists.
pub(super) fn wait_out_unmeasured(job: &mut TreeJob, reason: &str) -> bool {
    if is_gate_red(reason) || !is_load_reason(reason) {
        return false;
    }
    let record = job
        .manifest
        .extra
        .get(LAND_INFRA_KEY)
        .and_then(Value::as_object);
    let read = |key: &str| {
        record
            .and_then(|record| record.get(key))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    };
    let (waits, waited) = (read("waits"), read("waited_secs"));
    let LoadStep::Wait(delay) = load_step_for(reason, waits, waited) else {
        tracing::warn!(job = %job.id, waited, %reason, "the final verify waited its cap on infrastructure: counting it");
        return false;
    };
    tracing::info!(job = %job.id, wait_secs = delay.as_secs(), %reason, "the final verify was not measured: waiting");
    let waited = waited_after(reason, waited, delay);
    job.manifest.extra.insert(
        LAND_INFRA_KEY.to_owned(),
        json!({"waits": waits + 1, "waited_secs": waited, NOT_BEFORE: stamp_after(delay)}),
    );
    true
}

/// A counted landing that failed without a verdict waits the gate ladder's backoff before the next,
/// capped at ten minutes: it measured nothing about the code.
pub(super) fn delay_next_landing(job: &mut TreeJob, count: i64) {
    let limits = AutonomyLimits::load(&job.manifest.project_root);
    let delay = super::retry::unmeasured_gate_wait(&limits, (count - 1).max(0));
    tracing::info!(job = %job.id, count, wait_secs = delay.as_secs(), "the landing gave no verdict: waiting a capped backoff");
    let mut record = job
        .manifest
        .extra
        .get(LAND_INFRA_KEY)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    record.insert(NOT_BEFORE.to_owned(), json!(stamp_after(delay)));
    job.manifest
        .extra
        .insert(LAND_INFRA_KEY.to_owned(), Value::Object(record));
}

/// Whether the next landing still waits out a backoff.
pub(super) fn land_backing_off(job: &TreeJob) -> bool {
    still_waiting(
        job.manifest
            .extra
            .get(LAND_INFRA_KEY)
            .and_then(Value::as_object),
    )
}

/// The prompt suffix of the diagnose run of a final verify that never gave a verdict.
fn unmeasured_suffix(failing: &str) -> String {
    super::prompt_builder::suffix(
        super::prompt_builder::LaunchKind::FinalFix,
        format!(
            "\n\nThe final verify of the integrated tip of this tree could not be measured, several times in a row, so nothing was published. Last reason:\n{failing}\n\nFind out why the project's gate cannot measure the tip the tree would land (the feature branch with every merged branch on it), fix what is in your reach, commit, and finish the node again. This is the one automatic run before the owner is asked."
        ),
    )
}

/// The prompt suffix of a fix run of the integrated tip.
fn fix_suffix(failing: &str) -> String {
    super::prompt_builder::suffix(
        super::prompt_builder::LaunchKind::FinalFix,
        format!(
            "\n\nThe final verify of the integrated tip of this tree is red: every branch passed its own gate, but the merged whole does not pass the project's gate, so nothing was published. Failing output:\n{failing}\n\nFix the integrated tip: bring your worktree to the tip the tree would land (the feature branch with every merged branch on it), fix what fails there, commit, and finish the node again. The landing then runs the final verify again."
        ),
    )
}

/// Whether the root node's run is on.
pub(super) async fn root_run_live(pool: &SqlitePool, root: &str) -> Result<bool, String> {
    let node = work_nodes::get(pool, root)
        .await
        .map_err(|e| e.to_string())?;
    match node.run_id {
        Some(run) => run_is_live(pool, &run).await.map_err(|e| e.to_string()),
        None => Ok(false),
    }
}

/// Asks the owner. The allowance of the landing is spent too, so `land_allowed` holds the landing
/// until an answer, which also drops this record.
async fn park(
    pool: &SqlitePool,
    job: &mut TreeJob,
    question: String,
    reason: &str,
    parks: &mut Vec<Park>,
) -> Result<(), String> {
    set_land_record(job, land_limit(job), reason);
    set_state(job, PARKED);
    persist(pool, job).await?;
    parks.push((job.root_node_id.clone(), question));
    Ok(())
}

/// Advances the fix of the integrated tip one step. `Ok(true)` means the landing waits this tick
/// (a fix run is on, or the owner was just asked); `Ok(false)` that the landing may go on.
pub(super) async fn step(
    state: &AppState,
    job: &mut TreeJob,
    parks: &mut Vec<Park>,
) -> Result<bool, String> {
    let pool = &state.pool;
    let record = record_of(job);
    let root = job.root_node_id.clone();
    let limits = AutonomyLimits::load(&job.manifest.project_root);
    match record.get("state").and_then(Value::as_str) {
        Some(RUNNING) => {
            if root_run_live(pool, &root).await? {
                return Ok(true);
            }
            set_state(job, SETTLED);
            persist(pool, job).await?;
            Ok(false)
        }
        Some(REQUESTED) => {
            if still_waiting(Some(&record)) {
                return Ok(true);
            }
            let retries = record.get("retries").and_then(Value::as_i64).unwrap_or(0);
            let flag = |key: &str| record.get(key).and_then(Value::as_bool).unwrap_or(false);
            let (diagnosed, unmeasured) = (flag("diagnosed"), flag(UNMEASURED));
            let failing = record
                .get("failing")
                .and_then(Value::as_str)
                .unwrap_or("the final verify failed without output")
                .to_owned();
            match budget_gate(pool, &root).await {
                BudgetGate::Open => {}
                BudgetGate::Refused(reason) => {
                    park(pool, job, refusal_question(&root, &reason), &failing, parks).await?;
                    return Ok(true);
                }
                // An unknown budget starts no fix and asks nothing: the landing waits this tick.
                BudgetGate::Unreadable => return Ok(true),
            }
            let dead_run = work_nodes::get(pool, &root)
                .await
                .map_err(|e| e.to_string())?
                .run_id
                .unwrap_or_default();
            // A verify that never measured has nothing to fix: it goes straight to the diagnosis.
            let rung = if unmeasured {
                Step::Diagnose
            } else {
                limits.next_step(
                    Kind::FinalFix,
                    Spent {
                        retries,
                        diagnosed,
                        ..Spent::default()
                    },
                )
            };
            let started = match rung {
                Step::Retry { .. } => {
                    let key = format!("{FINAL_FIX_PREFIX}{dead_run}");
                    let suffix = fix_suffix(&failing);
                    match relaunch_node(state, &root, &dead_run, &key, Some(&suffix)).await {
                        Ok(_) => {
                            let mut held = record_of(job);
                            held.remove(NOT_BEFORE);
                            held.insert("retries".to_owned(), json!(retries + 1));
                            store_record(job, held);
                            true
                        }
                        // No run was started and none was refused for good: a later tick asks.
                        Err(error) if rescue::is_exec_refusal(&error) => {
                            tracing::info!(job = %job.id, %error, "the fix of the integrated tip waits for room");
                            return Ok(true);
                        }
                        // A start that fails spends a retry and backs off; the ladder ends it.
                        Err(error) => {
                            tracing::warn!(job = %job.id, %error, "could not start the fix of the integrated tip");
                            let mut held = record_of(job);
                            held.insert("retries".to_owned(), json!(retries + 1));
                            held.insert(
                                NOT_BEFORE.to_owned(),
                                json!(stamp_after(limits.backoff(Kind::Gate, retries))),
                            );
                            store_record(job, held);
                            persist(pool, job).await?;
                            return Ok(true);
                        }
                    }
                }
                Step::Diagnose => {
                    let (suffix, spent_flag) = if unmeasured {
                        (unmeasured_suffix(&failing), UNMEASURED_DIAGNOSED)
                    } else {
                        (rescue::red_suffix(&fix_suffix(&failing)), "diagnosed")
                    };
                    match rescue::attempt(state, &root, &dead_run, &suffix).await {
                        Ok(started) => {
                            if started {
                                let mut held = record_of(job);
                                held.remove(UNMEASURED);
                                held.remove(NOT_BEFORE);
                                held.insert(spent_flag.to_owned(), json!(true));
                                store_record(job, held);
                            }
                            started
                        }
                        Err(error)
                            if error == BUDGET_UNREADABLE || rescue::is_exec_refusal(&error) =>
                        {
                            return Ok(true);
                        }
                        // The diagnosis cannot start: the rung is spent and the next one parks.
                        Err(error) => {
                            tracing::warn!(job = %job.id, %error, "could not start the diagnosis of the integrated tip");
                            let mut held = record_of(job);
                            held.remove(UNMEASURED);
                            held.insert("diagnosed".to_owned(), json!(true));
                            held.insert(
                                NOT_BEFORE.to_owned(),
                                json!(stamp_after(limits.backoff(Kind::Gate, 0))),
                            );
                            store_record(job, held);
                            persist(pool, job).await?;
                            return Ok(true);
                        }
                    }
                }
                Step::Park => false,
            };
            if started {
                set_state(job, RUNNING);
                persist(pool, job).await?;
                return Ok(true);
            }
            let made = format!(
                "{retries} automatic fix run(s){} of the integrated tip",
                if diagnosed { " and a rescue run" } else { "" }
            );
            let question = format!(
                "{}\n(The tree already made {made}.)",
                land_question(land_limit(job), &failing)
            );
            park(pool, job, question, &failing, parks).await?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_merge_gates_red_is_a_gate_red() {
        let red = "the merge does not pass this project's gate, so nothing was published.";
        assert!(is_gate_red(red));
        assert!(!is_gate_red(
            "the merge could not be measured, so nothing was published"
        ));
        assert!(!is_gate_red("hook-refused-1"));
    }

    #[test]
    fn a_fix_suffix_carries_the_failing_tests_and_the_way_on() {
        let suffix = fix_suffix("FAIL core: tests::boom");
        assert!(suffix.contains("tests::boom"), "{suffix}");
        assert!(suffix.contains("integrated tip"), "{suffix}");
        assert!(suffix.contains("finish the node again"), "{suffix}");
    }

    use crate::tree_job::driver::tests::{
        FakeGate, Fixture, end_the_landing, land_attempts, landable_job, root_node_of,
    };

    const RED: &str = "the merge does not pass this project's gate, so nothing was published.";

    async fn queued_landing(fx: &Fixture, job: &str) -> i64 {
        fx.job(job).await.manifest.extra["land_id"]
            .as_i64()
            .expect("a landing is queued")
    }

    /// The units of the merge's scope verify recorded `test` as failing.
    async fn record_failed_test(pool: &SqlitePool, request: i64, test: &str) {
        let ticket: i64 = sqlx::query_scalar(
            "INSERT INTO verify_requests (project_id, worktree, kind, scope, priority, caller, created_at)
             VALUES ('p', 'w', 'test', 'scoped', 1, ?, '2026-11-24T10:00:00+00:00') RETURNING id",
        )
        .bind(format!("merge:{request}"))
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO verify_runs (worktree, scope, origin, origin_id, requested_by, argv, status, failed_tests)
             VALUES ('w', 'scoped', ?, ?, 'merge', '[]', 'failed', ?)",
        )
        .bind(crate::verify::runs::ORIGIN_VERIFY)
        .bind(ticket)
        .bind(json!({"tests": [test], "files": []}).to_string())
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_red_final_verify_hands_the_fix_run_the_names_the_gate_recorded() {
        const JOB: &str = "final-names";
        let fx = Fixture::new().await;
        landable_job(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);
        fx.save_launch(&root).await;
        fx.tick(JOB, &gate).await;
        let request = queued_landing(&fx, JOB).await;
        record_failed_test(&fx.state.pool, request, "tree::tests::recorded_by_the_unit").await;
        end_the_landing(&fx, JOB, "failed", RED).await;

        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        assert_eq!(fx.launches(&root, "finalfix-").await, 1);
        let prompt = fx.prompt_of(fx.current_run(&root).await).await;
        assert!(
            prompt.contains("Failing tests (1): tree::tests::recorded_by_the_unit"),
            "{prompt}"
        );
        assert!(fx.open_questions(JOB, &root).await.is_empty());
    }

    #[tokio::test]
    async fn a_fix_run_that_cannot_start_backs_off_instead_of_asking() {
        const JOB: &str = "final-nostart";
        let fx = Fixture::new().await;
        landable_job(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);
        // No stored launch: every relaunch of the root fails.
        fx.tick(JOB, &gate).await;
        end_the_landing(&fx, JOB, "failed", RED).await;

        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        let job = fx.job(JOB).await;
        let record = record_of(&job);
        assert_eq!(record.get("retries").and_then(Value::as_i64), Some(1));
        assert!(
            still_waiting(Some(&record)),
            "the next start waits: {record:?}"
        );
        assert!(fx.open_questions(JOB, &root).await.is_empty());
        assert_eq!(fx.requests().await, 1, "the red tip is not landed again");
    }

    #[tokio::test]
    async fn a_landing_the_machine_could_not_measure_waits_without_an_attempt() {
        const JOB: &str = "final-infra";
        let fx = Fixture::new().await;
        landable_job(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);
        fx.tick(JOB, &gate).await;
        end_the_landing(
            &fx,
            JOB,
            "failed",
            "the merge could not be measured, so nothing was published: pool timed out",
        )
        .await;

        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        assert_eq!(land_attempts(&fx, JOB).await, None);
        assert!(land_backing_off(&fx.job(JOB).await));
        assert_eq!(fx.requests().await, 1, "the next landing waits its backoff");
        assert!(fx.open_questions(JOB, &root_node_of(JOB)).await.is_empty());
    }

    #[tokio::test]
    async fn the_wait_for_infrastructure_is_capped_and_a_red_is_never_waited_out() {
        let fx = Fixture::new().await;
        landable_job(&fx, "final-cap").await;
        let mut job = fx.job("final-cap").await;
        assert!(!wait_out_unmeasured(&mut job, RED));
        assert!(!wait_out_unmeasured(&mut job, "hook-refused-1"));
        assert!(wait_out_unmeasured(&mut job, "database is locked"));

        job.manifest.extra.insert(
            LAND_INFRA_KEY.to_owned(),
            json!({"waits": 50, "waited_secs": crate::tree_job::ladder::LOAD_CAP_SECS}),
        );
        // A fault of the infrastructure keeps the cap; a capacity wait never reaches it.
        assert!(!wait_out_unmeasured(&mut job, "failed to spawn cargo"));
        assert!(wait_out_unmeasured(&mut job, "database is locked"));
        let record = &job.manifest.extra[LAND_INFRA_KEY];
        assert_eq!(record["waits"], 51);
        assert_eq!(
            record["waited_secs"],
            crate::tree_job::ladder::LOAD_CAP_SECS,
            "a capacity wait adds nothing to the total"
        );
    }

    #[tokio::test]
    async fn a_verify_that_never_measures_gets_one_diagnose_run_before_the_owner() {
        const JOB: &str = "final-diagnose";
        const ERRORED: &str = "the merge could not be measured, so nothing was published: boom";
        let fx = Fixture::new().await;
        landable_job(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);
        fx.save_launch(&root).await;
        fx.tick(JOB, &gate).await;
        let mut job = fx.job(JOB).await;

        assert!(request_diagnosis(&mut job, ERRORED));
        persist(&fx.state.pool, &mut job).await.unwrap();
        let mut parks = Vec::new();
        assert!(step(&fx.state, &mut job, &mut parks).await.unwrap());

        assert!(parks.is_empty());
        assert_eq!(fx.launches(&root, "rescue-").await, 1);
        let prompt = fx.prompt_of(fx.current_run(&root).await).await;
        assert!(prompt.contains("could not be measured"), "{prompt}");
        assert!(
            !request_diagnosis(&mut job, ERRORED),
            "only one diagnose run"
        );
    }
}
