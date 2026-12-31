//! §spec autopilot-job-graph
//!
//! The job state machine: a sequence of runs over one shared worktree.
//!
//! A job runs several nodes in sequence (`plan -> implement x N -> gate -> review`), each with a
//! fresh context window, sharing state through the worktree on disk rather than a transcript.
//! Decisions and I/O sit on opposite sides: `next_step` is pure, so every question about a job is
//! a table test with no database, worktree or subprocess.
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::Deserialize;
use sqlx::SqlitePool;

use crate::state::AppState;

/// [`LIVE_STATUSES`] as a SQL list, for the compare-and-set every job status write makes.
/// A macro because `concat!` keeps each statement a `&'static str`; defined before its first use.
macro_rules! live_statuses_sql {
    () => {
        "('running','awaiting_approval','waiting')"
    };
}

mod account_limit;
mod agent_launcher;
mod brakes;
mod bridge;
mod command_node;
mod decide;
mod dispatch;
mod drive;
mod engine;
mod gate;
mod ingest;
mod landing;
mod plan;
mod prompts;
pub mod recorded;
mod spawn;
mod start;
mod store;
#[cfg(test)]
mod tests_account_limit;
#[cfg(test)]
mod tests_agent_launcher;
#[cfg(test)]
mod tests_agent_nodes;
#[cfg(test)]
mod tests_command_nodes;
#[cfg(test)]
mod tests_graph_walk;
#[cfg(test)]
mod tests_job_support;
#[cfg(test)]
mod tests_plan_landing;
#[cfg(test)]
mod tests_start_snapshot;
#[cfg(test)]
mod tests_ungated_checkpoint;
#[cfg(test)]
mod tests_walk_state_parity;
mod views;

use self::account_limit::*;
pub use self::agent_launcher::CatalogAgentLauncher;
pub(crate) use self::agent_launcher::node_launch;
use self::brakes::*;
pub use self::decide::*;
pub use self::decide::{Halt, batch_over, failed_ending_of, never_lands, queue_halt};
pub use self::dispatch::{
    AgentNodeLauncher, EnginePin, LaunchRefused, NodeCtx, NodeLaunch, OutputCheck, ProtocolAndBody,
    composed_protocol, install_launcher, launcher, read_body, retry_prompt,
};
pub use self::drive::*;
pub use self::gate::*;
pub use self::ingest::*;
pub use self::plan::*;
pub use self::prompts::*;
use self::spawn::*;
pub use self::start::*;
pub use self::store::*;
pub use self::views::*;

#[cfg(test)]
mod tests {
    // The walk tests hold `test_env_lock()` across their awaits on purpose: it serialises mutation
    // of the process-wide `NUCLEOS_WORKTREE_ROOT` override, which is the whole reason it exists. It
    // is a `std::sync::Mutex` because sync `#[test]`s share it, these are `current_thread` tests, and
    // there is no multi-thread runtime here to starve — the same false positive `worktree.rs` and
    // `runs.rs` already carry this allow for.
    #![allow(clippy::await_holding_lock)]

    use super::*;

    pub(super) async fn test_pool() -> sqlx::SqlitePool {
        crate::testdb::fresh_pool().await
    }

    /// cancelling a job is not the owner saying "not this action", so the parked
    /// node's question expires rather than being written down as a rejection.
    #[tokio::test]
    async fn cancelling_a_parked_node_expires_its_question() {
        let pool = test_pool().await;
        let run_id = sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, mode, created_at)
             VALUES ('p', 'x', 'awaiting_approval', 'worktree', '2026-09-27T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let proposal_id = crate::proposals::create_action_approval(
            &pool,
            run_id,
            None,
            Some("p"),
            "Bash",
            "why",
            Some("git push"),
        )
        .await
        .unwrap();

        cancel_parked_node(&pool, run_id).await.unwrap();

        let status: String = sqlx::query_scalar("SELECT status FROM proposals WHERE id = ?")
            .bind(proposal_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "expired");
        let run: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(run, "cancelled");
    }

    pub(super) async fn test_state(pool: sqlx::SqlitePool) -> AppState {
        test_state_with_runner(pool).await.0
    }

    async fn quota_state(pool: sqlx::SqlitePool, resets_at: Option<&str>) -> AppState {
        let now = Utc::now();
        let address = crate::quota::test_support::stub_sidecar(
            crate::quota::test_support::live_answer("claude", "5h", 1.0, resets_at, now),
        )
        .await;
        crate::quota::test_support::arm(&pool, true, 85, 90).await;
        let mut state = test_state(pool).await;
        state.quota = std::sync::Arc::new(crate::quota::QuotaRuntime::new(
            crate::quota::client::QuotaClient::new(&address, "bearer".into()),
            "claude".into(),
        ));
        state
    }

    async fn test_state_with_runner(
        pool: sqlx::SqlitePool,
    ) -> (
        AppState,
        std::sync::Arc<crate::execution::runner::FakeCommandRunner>,
    ) {
        crate::project::rules::testing::hold_shared();
        let runner = std::sync::Arc::new(crate::execution::runner::FakeCommandRunner::default());
        let state = AppState {
            startup_config: Default::default(),
            token: crate::auth::Token("test-token".into()),
            pool,
            channels: Default::default(),
            runner: runner.clone(),
            triage_runner: None,
            local_triage_disabled: None,
            utility_model: None,
            assistants: std::sync::Arc::new(crate::assistants::NoAssistants),
            run_handles: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            run_messages: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            files_root: None,
            files_trash: None,
            workflow_library: None,
            machine_config_root: None,
            secrets: std::sync::Arc::new(crate::secrets::InMemorySecrets::default()),
            email: std::sync::Arc::new(crate::state::EmailRuntime::default()),
            voice: std::sync::Arc::new(crate::integrations::voice::VoiceRuntime::default()),
            browser: std::sync::Arc::new(crate::browser::BrowserRuntime::disabled()),
            github: std::sync::Arc::new(crate::integrations::github::GithubRuntime::default()),
            web: std::sync::Arc::new(crate::integrations::web::WebRuntime::disabled()),
            quota: std::sync::Arc::new(crate::quota::QuotaRuntime::disabled()),
            judge: std::sync::Arc::new(crate::judge::JudgeRuntime::disabled()),
            calendar: std::sync::Arc::new(crate::integrations::calendar::CalendarRuntime::default()),
            council: std::sync::Arc::new(crate::council::CouncilRuntime::default()),
            run_tails: Default::default(),
            fleet: Default::default(),
            turns: Default::default(),
            progress_timeout: crate::state::DEFAULT_PROGRESS_TIMEOUT,
            run_timeout: crate::state::DEFAULT_RUN_TIMEOUT,
        };
        (state, runner)
    }

    /// A job with a directory it can hand work through, and no git anywhere near it.
    pub(super) async fn seed_worktree(
        pool: &sqlx::SqlitePool,
        job_id: i64,
        path: &std::path::Path,
    ) {
        crate::execution::worktree::record(
            pool,
            crate::execution::worktree::Owner::Job(job_id),
            "project-a",
            &path.to_string_lossy(),
            &path.to_string_lossy(),
            "nucleos/job",
            None,
        )
        .await
        .expect("record the job's worktree");
        std::fs::create_dir_all(path.join(crate::execution::worktree::ARTIFACTS_DIR))
            .expect("create the handoff directory");
    }

    pub(super) async fn write_plan(worktree: &std::path::Path, contents: &str) {
        std::fs::write(
            worktree
                .join(crate::execution::worktree::ARTIFACTS_DIR)
                .join(PLAN_FILE),
            contents,
        )
        .expect("write a plan");
    }

    /// Adds a node run for a job, in whatever status the test needs it to have landed in.
    pub(super) async fn seed_node(
        pool: &sqlx::SqlitePool,
        job_id: i64,
        stage: &str,
        status: &str,
    ) -> i64 {
        // The job's own project: these nodes belong to one job's project.
        let project_id: String = sqlx::query_scalar("SELECT project_id FROM jobs WHERE id = ?")
            .bind(job_id)
            .fetch_one(pool)
            .await
            .expect("the job exists");
        sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, mode, created_at, job_id, stage)
             VALUES (?, 'a node', ?, 'worktree', ?, ?, ?)",
        )
        .bind(project_id)
        .bind(status)
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(job_id)
        .bind(stage)
        .execute(pool)
        .await
        .expect("insert a node run")
        .last_insert_rowid()
    }

    pub(super) async fn job_status(pool: &sqlx::SqlitePool, job_id: i64) -> String {
        sqlx::query_scalar("SELECT status FROM jobs WHERE id = ?")
            .bind(job_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn item_statuses(pool: &sqlx::SqlitePool, job_id: i64) -> Vec<String> {
        sqlx::query_scalar("SELECT status FROM job_nodes WHERE job_id = ? AND ordinal IS NOT NULL ORDER BY ordinal")
            .bind(job_id)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    async fn feed_kinds(pool: &sqlx::SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT kind FROM feed ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    /// What the feed actually said, for the cases where the wording carries a fact a reader acts
    /// on — a ceiling's number, say — and not only that something happened.
    async fn feed_texts(pool: &sqlx::SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT summary FROM feed ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    /// The autopilot graph the walker is differentiated against, parsed once.
    fn autopilot_graph() -> &'static crate::workflows::graph::Graph {
        static GRAPH: std::sync::OnceLock<crate::workflows::graph::Graph> =
            std::sync::OnceLock::new();
        GRAPH.get_or_init(|| {
            crate::workflows::graph::parse(include_str!("../../assets/autopilot/1.0.0/graph.yaml"))
                .expect("the seeded autopilot graph parses")
        })
    }

    /// The walker's answer for a view, phrased as `next_step` would, or `None` for `Stuck`.
    fn walker_answer(job: &JobView) -> Option<Next> {
        let graph = autopilot_graph();
        let (state, facts) = bridge::walk_state_of(graph, job);
        bridge::step_as_next(
            &crate::workflows::walk::next_step(graph, &state, &facts),
            graph,
        )
    }

    /// `next_step`, with the walker held to the same answer.
    fn both(job: &JobView) -> Next {
        let old = next_step(job);
        assert_eq!(
            Some(old.clone()),
            walker_answer(job),
            "walker diverges from next_step on {job:?}"
        );
        old
    }

    /// A job of one round, which is what every test written before rounds existed is about.
    fn view(planned: bool, items: &[ItemState], review: ReviewState) -> JobView {
        JobView {
            // Already specced, so the tests ask only about the nodes after it.
            specced: true,
            speccing: false,
            planned,
            planning: false,
            items: items.iter().copied().map(ItemView::plain).collect(),
            review,
            rounds: RoundState::default(),
            has_team: false,
            // One, which is what a job without a team has and what makes the batch below come out
            // as a queue of one.
            max_parallel: 1,
        }
    }

    /// The same, for a job that was asked for more than one round.
    fn view_in_round(items: &[ItemState], review: ReviewState, rounds: RoundState) -> JobView {
        JobView {
            // Already specced, so the tests ask only about the nodes after it.
            specced: true,
            speccing: false,
            planned: true,
            planning: false,
            items: items.iter().copied().map(ItemView::plain).collect(),
            review,
            rounds,
            has_team: false,
            max_parallel: 1,
        }
    }

    /// A job a team directs.
    fn view_with_team(items: &[ItemState], review: ReviewState) -> JobView {
        JobView {
            // Already specced, so the tests ask only about the nodes after it.
            specced: true,
            speccing: false,
            has_team: true,
            ..view(true, items, review)
        }
    }

    /// A team's job that may work on more than one item at once.
    fn view_with_parallel(items: &[ItemView], max_parallel: usize) -> JobView {
        JobView {
            // Already specced, so the tests ask only about the nodes after it.
            specced: true,
            speccing: false,
            planned: true,
            planning: false,
            items: items.to_vec(),
            review: ReviewState::NotWanted,
            rounds: RoundState::default(),
            has_team: true,
            max_parallel,
        }
    }

    /// One item of a team's plan: a state, what it waits for, and what it says it will touch.
    fn item(state: ItemState, depends_on: &[i64], files: &[&str]) -> ItemView {
        ItemView {
            state,
            depends_on: depends_on.to_vec(),
            files: files.iter().map(|file| (*file).to_owned()).collect(),
        }
    }

    /// Two items that declare the same file are never started together.
    #[test]
    fn two_items_declaring_one_file_do_not_come_out_in_the_same_batch() {
        use ItemState::*;
        let shared = view_with_parallel(
            &[
                item(Pending, &[], &["core/src/job.rs", "core/src/runs.rs"]),
                item(Pending, &[], &["core/src/job.rs"]),
                item(Pending, &[], &["shell/src/App.tsx"]),
            ],
            3,
        );

        assert_eq!(
            both(&shared),
            Next::SpawnImplement(vec![0, 2]),
            "item 1 shares job.rs with item 0 and waits; item 2 shares nothing and goes"
        );
    }

    /// And greedy by ordinal, which can lose — said out loud rather than left to be discovered.
    #[test]
    fn the_fold_is_greedy_by_ordinal_and_can_take_the_worse_pair() {
        use ItemState::*;
        let job = view_with_parallel(
            &[
                item(Pending, &[], &["a.rs", "b.rs"]),
                item(Pending, &[], &["a.rs"]),
                item(Pending, &[], &["b.rs"]),
            ],
            3,
        );

        assert_eq!(both(&job), Next::SpawnImplement(vec![0]));
    }

    /// A `Conflicted` item is work, and it does not block itself.
    #[test]
    fn a_conflicted_item_is_startable_and_does_not_block_itself() {
        use ItemState::*;
        let job = view_with_parallel(&[item(Conflicted, &[], &["a.rs"])], 2);

        assert_eq!(both(&job), Next::SpawnImplement(vec![0]));
    }

    /// But it does block a SIBLING that declares the same file, because its tree holds that work.
    #[test]
    fn a_conflicted_item_still_holds_the_paths_it_declared_against_everybody_else() {
        use ItemState::*;
        let job = view_with_parallel(
            &[
                item(Conflicted, &[], &["a.rs"]),
                item(Pending, &[], &["a.rs"]),
                item(Pending, &[], &["b.rs"]),
            ],
            3,
        );

        assert_eq!(both(&job), Next::SpawnImplement(vec![0, 2]));
    }

    /// An item still running holds its paths, and does not stop the queue.
    #[test]
    fn an_item_already_running_holds_its_files_and_does_not_stop_the_queue() {
        use ItemState::*;
        let job = view_with_parallel(
            &[
                item(Running, &[], &["a.rs"]),
                item(Pending, &[], &["a.rs"]),
                item(Pending, &[], &["b.rs"]),
            ],
            3,
        );

        assert_eq!(both(&job), Next::SpawnImplement(vec![2]));

        // And without a team the same queue waits, exactly as it always did.
        let sequential = JobView {
            has_team: false,
            ..job
        };
        assert_eq!(both(&sequential), Next::Wait);
    }

    /// The ceiling counts what is running as well as what is being started.
    #[test]
    fn the_ceiling_counts_the_batch_and_what_is_already_running() {
        use ItemState::*;
        let running_one = view_with_parallel(
            &[
                item(Running, &[], &["a.rs"]),
                item(Pending, &[], &["b.rs"]),
                item(Pending, &[], &["c.rs"]),
            ],
            2,
        );
        assert_eq!(
            both(&running_one),
            Next::SpawnImplement(vec![1]),
            "one running plus one started is the ceiling of two"
        );

        let idle = view_with_parallel(
            &[
                item(Pending, &[], &["a.rs"]),
                item(Pending, &[], &["b.rs"]),
                item(Pending, &[], &["c.rs"]),
            ],
            2,
        );
        assert_eq!(both(&idle), Next::SpawnImplement(vec![0, 1]));
    }

    /// A dependency that has not PASSED holds its dependent back, whatever else it has done.
    #[test]
    fn an_item_waits_until_everything_it_depends_on_has_passed() {
        use ItemState::*;
        for held in [Pending, Running, Merging, Conflicted, GateRetriable] {
            let job = view_with_parallel(
                &[item(held, &[], &["a.rs"]), item(Pending, &[0], &["b.rs"])],
                3,
            );
            assert!(
                !batch_of(&job).contains(&1),
                "an item started while its dependency was {held:?}"
            );
        }

        let landed = view_with_parallel(
            &[item(Passed, &[], &["a.rs"]), item(Pending, &[0], &["b.rs"])],
            3,
        );
        assert_eq!(batch_of(&landed), vec![1]);
    }

    /// An exclusive step takes precedence over the batch: an item's divergence from the job's
    /// branch grows with every minute it waits, and draining what is in flight keeps it small.
    #[test]
    fn a_merge_or_a_gate_outranks_starting_new_work() {
        use ItemState::*;
        let to_merge = view_with_parallel(
            &[
                item(Implemented, &[], &["a.rs"]),
                item(Pending, &[], &["b.rs"]),
            ],
            3,
        );
        assert_eq!(both(&to_merge), Next::MergeItem { ordinal: 0 });

        let to_gate = view_with_parallel(
            &[item(Merging, &[], &["a.rs"]), item(Pending, &[], &["b.rs"])],
            3,
        );
        assert_eq!(both(&to_gate), Next::RunGate { ordinal: 0 });
    }

    /// `Implemented` and `Merging` hold their paths too, and this is asked of the fold directly.
    #[test]
    fn work_waiting_to_merge_holds_its_paths_against_the_batch() {
        use ItemState::*;
        for holder in [Implemented, Merging] {
            let job = view_with_parallel(
                &[
                    item(holder, &[], &["a.rs"]),
                    item(Pending, &[], &["a.rs"]),
                    item(Pending, &[], &["b.rs"]),
                ],
                3,
            );
            assert_eq!(
                batch_of(&job),
                vec![2],
                "an item in {holder:?} did not hold the file it is about to merge"
            );
        }
    }

    /// A queue that owes a run and cannot start one says `stopped`, and never `completed`.
    #[test]
    fn a_queue_that_owes_a_run_and_cannot_start_one_is_stopped_and_not_completed() {
        use ItemState::*;
        let stuck = view_with_parallel(
            &[
                item(Skipped, &[], &["a.rs"]),
                item(Conflicted, &[0], &["b.rs"]),
            ],
            3,
        );

        assert!(batch_of(&stuck).is_empty(), "the fold cannot select it");
        assert_eq!(both(&stuck), Next::Finish(Outcome::Stopped));
    }

    /// And the same shape with something in flight WAITS, because the thing that lands next is what
    /// frees it. Told apart from the case above by one item's state, and they are opposite answers.
    #[test]
    fn a_batch_that_comes_out_empty_with_work_in_flight_waits() {
        use ItemState::*;
        let job = view_with_parallel(
            &[
                item(Running, &[], &["a.rs"]),
                item(Pending, &[0], &["b.rs"]),
            ],
            3,
        );

        assert!(batch_of(&job).is_empty());
        assert_eq!(both(&job), Next::Wait);
    }

    /// Seeds a job in a given status.
    pub(super) async fn seed_job(
        pool: &sqlx::SqlitePool,
        project_id: &str,
        status: &str,
    ) -> sqlx::Result<i64> {
        seed_job_in(pool, project_id, status, "/project/a", None).await
    }

    async fn seed_job_in(
        pool: &sqlx::SqlitePool,
        project_id: &str,
        status: &str,
        project_root: &str,
        head_sha: Option<&str>,
    ) -> sqlx::Result<i64> {
        let job_id = insert_job(
            pool,
            &NewJob {
                project_id,
                project_root,
                rule_name: Some("nightly-backlog"),
                prompt: "pull from the todo list and advance what you can",
                max_items: 5,
                gate_each: true,
                review: true,
                gate_retries: 0,
                head_sha,
                max_rounds: None,
                budget_usd: None,
                team_id: None,
                graph: None,
            },
        )
        .await?;
        if status != STATUS_RUNNING {
            sqlx::query("UPDATE jobs SET status = ? WHERE id = ?")
                .bind(status)
                .bind(job_id)
                .execute(pool)
                .await?;
        }
        Ok(job_id)
    }

    /// Records the plan node as done without adding a queue: the job is past planning, as a job
    /// that ingested a plan of zero items is.
    async fn seed_plan_row(pool: &sqlx::SqlitePool, job_id: i64) {
        sqlx::query(
            "INSERT INTO job_nodes (job_id, node_id, ordinal, description, status, round)
             VALUES (?, 'plan', NULL, 'plan', 'passed', 0)",
        )
        .bind(job_id)
        .execute(pool)
        .await
        .expect("insert the plan row");
    }

    /// A job with nothing done at all: no brief, no queue, no node in flight.
    fn unspecced_view() -> JobView {
        JobView {
            specced: false,
            speccing: false,
            planned: false,
            planning: false,
            items: Vec::new(),
            review: ReviewState::Pending,
            rounds: RoundState::default(),
            has_team: false,
            max_parallel: 1,
        }
    }

    /// The brief comes before the queue, and while it is being written nothing else starts.
    #[test]
    fn a_job_writes_a_brief_before_it_plans() {
        let fresh = unspecced_view();
        assert_eq!(both(&fresh), Next::SpawnSpec);

        let writing = JobView {
            speccing: true,
            ..unspecced_view()
        };
        assert_eq!(
            both(&writing),
            Next::Wait,
            "a second spec node must not start on top of the first"
        );

        let written = JobView {
            specced: true,
            ..unspecced_view()
        };
        assert_eq!(both(&written), Next::SpawnPlan);
    }

    /// The property that makes this node safe to add to a machine with jobs already running.
    #[test]
    fn a_job_midway_does_not_step_back_to_write_a_spec() {
        let midway = JobView {
            specced: true,
            speccing: false,
            ..view(true, &[ItemState::Pending], ReviewState::Pending)
        };
        assert_eq!(
            both(&midway),
            Next::SpawnImplement(vec![0]),
            "a job with a queue is past the moment a brief would have helped"
        );
    }

    /// The node is told what to write and, as firmly, what not to do: a spec node that starts
    /// planning produces a queue nothing reads, and one that starts working leaves unmeasured edits.
    #[test]
    fn the_spec_says_where_to_write_and_what_not_to_do() {
        let prompt = spec_prompt("make the roster useful", "/wt/.nucleos");

        assert!(
            prompt.contains("/wt/.nucleos/spec.md"),
            "the node has to be told the exact file, or it writes somewhere nobody reads: {prompt}"
        );
        assert!(
            prompt.contains("make the roster useful"),
            "the request itself has to reach the node: {prompt}"
        );
        assert!(
            prompt.contains("Not this"),
            "the section that stops the work growing is the one this node is for: {prompt}"
        );
        assert!(
            prompt.contains("do not write a plan"),
            "a spec node that plans produces a queue the plan node then overwrites: {prompt}"
        );
        assert!(
            prompt.contains("Do not begin any of the work"),
            "a spec node that works leaves edits no gate has measured: {prompt}"
        );
    }

    /// The planner is sent to the brief only when there is one to read. A sentence naming a missing
    /// file costs the node a turn to find out, which is worse than not mentioning it.
    #[test]
    fn the_planner_is_only_told_to_read_the_spec_when_it_exists() {
        let with = plan_prompt("t", 5, "/wt/.nucleos", None, true);
        let without = plan_prompt("t", 5, "/wt/.nucleos", None, false);

        assert!(
            with.contains("/wt/.nucleos/spec.md"),
            "the planner was not sent to the brief that exists: {with}"
        );
        assert!(
            !without.contains("spec.md"),
            "the planner was sent to a brief that was never written: {without}"
        );
        assert!(
            with.contains("Decided for you"),
            "the planner has to be told which part of the brief is somebody's decision and which \
             part the spec node took on their behalf: {with}"
        );
    }

    #[test]
    fn a_job_walks_plan_then_each_item_then_review() {
        // One walk rather than five isolated assertions: the sequence is the behaviour, and a
        // transition that is right in isolation can still be reached in the wrong order.
        let mut items = vec![ItemState::Pending, ItemState::Pending];

        assert_eq!(
            both(&view(false, &[], ReviewState::Pending)),
            Next::SpawnPlan
        );
        assert_eq!(
            both(&view(true, &items, ReviewState::Pending)),
            Next::SpawnImplement(vec![0])
        );

        items[0] = ItemState::Implemented;
        assert_eq!(
            both(&view(true, &items, ReviewState::Pending)),
            Next::RunGate { ordinal: 0 }
        );

        items[0] = ItemState::Passed;
        assert_eq!(
            both(&view(true, &items, ReviewState::Pending)),
            Next::SpawnImplement(vec![1])
        );

        items[1] = ItemState::Passed;
        assert_eq!(
            both(&view(true, &items, ReviewState::Pending)),
            Next::SpawnReview
        );
        assert_eq!(
            both(&view(true, &items, ReviewState::Done)),
            Next::Finish(Outcome::Completed)
        );
    }

    #[test]
    fn an_empty_queue_completes_without_implementing_anything() {
        // A planner that found no work had a successful night. Only an absent plan.json is a
        // failure, and that distinction is made before this function ever sees the job.
        assert_eq!(
            both(&view(true, &[], ReviewState::Pending)),
            Next::Finish(Outcome::Completed)
        );
    }

    #[test]
    fn a_failed_item_stops_the_chain_instead_of_moving_on() {
        let items = [ItemState::Failed, ItemState::Pending];
        assert_eq!(
            both(&view(true, &items, ReviewState::Pending)),
            Next::Finish(Outcome::Failed)
        );
    }

    /// The distinction gate.rs guards must survive the trip up to the job: a non-zero exit says
    /// the code is broken, a binary that would not start says the measurement never happened.
    /// A red gate lets the queue carry on; silence stops everything.
    #[test]
    fn a_failed_gate_and_an_errored_gate_end_the_job_differently() {
        assert_eq!(
            both(&view(true, &[ItemState::GateErrored], ReviewState::Pending)),
            Next::Finish(Outcome::GateErrored),
            "a gate that would not run has to stop the chain where it is"
        );
        assert_eq!(
            both(&view(
                true,
                &[ItemState::GateErrored, ItemState::Pending],
                ReviewState::Pending
            )),
            Next::Finish(Outcome::GateErrored),
            "and it stops it even with work still queued behind it"
        );

        assert_eq!(
            both(&view(true, &[ItemState::GateFailed], ReviewState::Pending)),
            Next::SpawnReview,
            "a red gate is no longer where the job stops"
        );
        assert_eq!(
            both(&view(
                true,
                &[ItemState::GateFailed, ItemState::Pending],
                ReviewState::Pending
            )),
            Next::SpawnImplement(vec![1]),
            "the item after a red one is still work worth doing"
        );
    }

    /// What a red gate DOES still decide: the ending.
    #[test]
    fn one_red_gate_makes_the_whole_job_gate_failed_however_it_ends() {
        assert_eq!(
            both(&view(
                true,
                &[ItemState::Passed, ItemState::GateFailed, ItemState::Passed],
                ReviewState::Done
            )),
            Next::Finish(Outcome::GateFailed)
        );
        assert_eq!(
            both(&view(
                true,
                &[ItemState::GateFailed, ItemState::Passed],
                ReviewState::NotWanted
            )),
            Next::Finish(Outcome::GateFailed),
            "a job that wanted no review reaches the same verdict by the other door"
        );
        assert_eq!(
            both(&view(
                true,
                &[ItemState::Passed, ItemState::Passed],
                ReviewState::Done
            )),
            Next::Finish(Outcome::Completed),
            "and a queue nothing rejected still completes"
        );
    }

    /// Where an implemented item goes next, and it is the team that decides.
    #[test]
    fn an_implemented_item_is_merged_first_only_when_a_team_wrote_it_elsewhere() {
        use ItemState::*;
        assert_eq!(
            both(&view(true, &[Implemented], ReviewState::NotWanted)),
            Next::RunGate { ordinal: 0 }
        );
        assert_eq!(
            both(&view_with_team(&[Implemented], ReviewState::NotWanted)),
            Next::MergeItem { ordinal: 0 }
        );
        // And once it has landed, the gate measures the branch it landed on.
        assert_eq!(
            both(&view_with_team(&[Merging], ReviewState::NotWanted)),
            Next::RunGate { ordinal: 0 }
        );
    }

    /// An item waiting on work that will never land is put down, and the job says so.
    #[test]
    fn an_item_whose_dependency_will_not_land_is_put_down_and_counted() {
        use ItemState::*;
        let waiting_on = |state, depends_on: Vec<i64>| ItemView {
            state,
            depends_on,
            files: Vec::new(),
        };

        for blocker in [Failed, GateFailed, GateErrored, Skipped, Orphaned] {
            let job = JobView {
                has_team: true,
                items: vec![ItemView::plain(blocker), waiting_on(Pending, vec![0])],
                ..view_with_team(&[], ReviewState::NotWanted)
            };
            assert_eq!(
                both(&job),
                Next::Orphan { ordinal: 1 },
                "a dependency in {blocker:?} still lets its dependent be started"
            );
        }

        // And once it is down, the job does not report itself complete.
        let done = JobView {
            has_team: true,
            items: vec![ItemView::plain(Skipped), ItemView::plain(Orphaned)],
            ..view_with_team(&[], ReviewState::NotWanted)
        };
        assert_eq!(both(&done), Next::Finish(Outcome::Failed));
    }

    /// A dependency that merely has not finished yet is not a reason to put anything down.
    #[test]
    fn an_item_waiting_on_work_still_in_flight_is_left_alone() {
        use ItemState::*;
        for blocker in [Pending, Implemented, Passed, Merging, GateRetriable] {
            let job = JobView {
                has_team: true,
                items: vec![
                    ItemView::plain(blocker),
                    ItemView {
                        state: Pending,
                        depends_on: vec![0],
                        files: Vec::new(),
                    },
                ],
                ..view_with_team(&[], ReviewState::NotWanted)
            };
            assert_ne!(
                both(&job),
                Next::Orphan { ordinal: 1 },
                "a dependency in {blocker:?} orphaned its dependent"
            );
        }
    }

    /// A skipped item ALONE is still not a failure, which is the reading `ending()` protects.
    #[test]
    fn a_skipped_item_nothing_waited_for_still_completes_the_job() {
        use ItemState::*;
        assert_eq!(
            both(&view(true, &[Passed, Skipped], ReviewState::Done)),
            Next::Finish(Outcome::Completed)
        );
    }

    /// Without a team nothing depends on anything, so no item is ever put down this way.
    #[test]
    fn without_a_team_a_failure_still_stops_the_job_rather_than_orphaning_anything() {
        use ItemState::*;
        assert_eq!(
            both(&view(true, &[Failed, Pending], ReviewState::NotWanted)),
            Next::Finish(Outcome::Failed)
        );
    }

    /// A conflicted item is work, not a verdict.
    #[test]
    fn a_conflicted_item_is_started_again_rather_than_given_up_on() {
        use ItemState::*;
        assert_eq!(
            both(&view_with_team(&[Conflicted], ReviewState::NotWanted)),
            Next::SpawnImplement(vec![0])
        );
        // And it does not jump the queue: the same positional search means an earlier item still
        // goes first.
        assert_eq!(
            both(&view_with_team(
                &[Pending, Conflicted],
                ReviewState::NotWanted
            )),
            Next::SpawnImplement(vec![0])
        );
    }

    /// A merge that has landed is measured before another item is brought in.
    #[test]
    fn a_landed_merge_is_gated_before_another_item_is_brought_in() {
        use ItemState::*;
        assert_eq!(
            both(&view_with_team(
                &[Implemented, Merging],
                ReviewState::NotWanted
            )),
            Next::RunGate { ordinal: 1 },
            "the merge already on the branch is measured first"
        );
    }

    /// The precedence between unhappy endings, as a table — because it is a decision, and not a
    /// side effect of the order somebody happened to write the `if`s in.
    #[test]
    fn the_precedence_between_unhappy_endings() {
        use ItemState::*;
        for (items, expected) in [
            (vec![Passed, Passed], None),
            (vec![Passed, GateFailed], Some(Outcome::GateFailed)),
            (vec![Failed, Passed], Some(Outcome::Failed)),
            (vec![GateErrored, Passed], Some(Outcome::GateErrored)),
            // Silence beats a verdict, both ways round: a gate that would not start measured
            // nothing, so every other reading in this queue is in doubt.
            (vec![GateFailed, GateErrored], Some(Outcome::GateErrored)),
            (vec![Failed, GateErrored], Some(Outcome::GateErrored)),
            (vec![Failed, GateFailed], Some(Outcome::Failed)),
            // An orphan alone is impossible — it comes from a dependency that ended badly, and a
            // chain of orphans has a real failure at its root. The arm exists so the table is
            // total; if it ever decides, that invariant broke.
            (vec![Orphaned], Some(Outcome::Failed)),
            (vec![Orphaned, GateFailed], Some(Outcome::GateFailed)),
        ] {
            assert_eq!(
                failed_ending(&view_with_team(&items, ReviewState::NotWanted)),
                expected,
                "{items:?}"
            );
        }
    }

    /// A job without a team decides exactly as a sequential job does, in every item state.
    #[test]
    fn without_a_team_every_state_decides_exactly_as_it_did() {
        use ItemState::*;
        for (state, expected) in [
            (Pending, Next::SpawnImplement(vec![0])),
            (Running, Next::Wait),
            (Implemented, Next::RunGate { ordinal: 0 }),
            (Passed, Next::SpawnReview),
            (Failed, Next::Finish(Outcome::Failed)),
            (Cancelled, Next::Finish(Outcome::Cancelled)),
            (GateFailed, Next::SpawnReview),
            (GateRetriable, Next::SpawnImplement(vec![0])),
            (GateErrored, Next::Finish(Outcome::GateErrored)),
            (Skipped, Next::SpawnReview),
        ] {
            assert_eq!(
                both(&view(true, &[state], ReviewState::Pending)),
                expected,
                "{state:?} without a team"
            );
        }
    }

    /// With a team, a broken item is an item and not the end of the queue — and a cancelled one
    /// still is the end.
    #[test]
    fn with_a_team_a_broken_item_does_not_stop_the_queue_but_a_cancelled_one_does() {
        use ItemState::*;
        assert_eq!(
            both(&view_with_team(&[Failed, Pending], ReviewState::NotWanted)),
            Next::SpawnImplement(vec![1])
        );
        assert_eq!(
            both(&view_with_team(
                &[GateErrored, Pending],
                ReviewState::NotWanted
            )),
            Next::SpawnImplement(vec![1])
        );
        assert_eq!(
            both(&view_with_team(
                &[Cancelled, Pending],
                ReviewState::NotWanted
            )),
            Next::Finish(Outcome::Cancelled)
        );
    }

    /// And what carrying on must not cost: the job still ends badly.
    #[test]
    fn with_a_team_the_broken_item_still_decides_the_ending() {
        use ItemState::*;
        assert_eq!(
            both(&view_with_team(&[Failed, Passed], ReviewState::NotWanted)),
            Next::Finish(Outcome::Failed),
            "through ending()"
        );

        let with_rounds = JobView {
            has_team: true,
            ..view_in_round(
                &[Failed, Passed],
                ReviewState::NotWanted,
                RoundState {
                    max_rounds: 5,
                    ..RoundState::default()
                },
            )
        };
        assert_eq!(
            both(&with_rounds),
            Next::Finish(Outcome::Failed),
            "and through close_the_round(), which must not open another round over it"
        );
    }

    /// `Reverted` is settled before anything else moves.
    #[test]
    fn a_reverted_item_is_settled_before_anything_else_moves() {
        use ItemState::*;
        assert_eq!(
            both(&view_with_team(
                &[Reverted, Pending],
                ReviewState::NotWanted
            )),
            Next::SettleRevert { ordinal: 0 },
            "Reverted must be settled, not waited for and not walked past"
        );
        assert_eq!(
            both(&view(true, &[Reverted, Cancelled], ReviewState::NotWanted)),
            Next::SettleRevert { ordinal: 0 },
            "the settle comes before the short-circuit on a cancelled item"
        );
    }

    /// An item whose branch could not be put back ends the job, team or not.
    #[test]
    fn a_revert_failed_item_ends_the_job_with_or_without_a_team() {
        use ItemState::*;
        assert_eq!(
            both(&view(
                true,
                &[RevertFailed, Pending],
                ReviewState::NotWanted
            )),
            Next::Finish(Outcome::Stopped),
            "a job with no team keeps going onto a tree that was not put back"
        );
        assert_eq!(
            both(&view_with_team(
                &[RevertFailed, Pending],
                ReviewState::NotWanted
            )),
            Next::Finish(Outcome::Stopped),
            "a team's job keeps going onto a tree that was not put back"
        );
    }

    /// `revert_failed` is a status `item_state_from` knows, and the item it names is over.
    #[test]
    fn revert_failed_is_read_back_and_never_lands() {
        assert_eq!(
            item_state_from("revert_failed", 0, 0),
            ItemState::RevertFailed
        );
        assert_eq!(
            item_state_from("revert_failed", 3, 1),
            ItemState::RevertFailed,
            "the attempt counts decide nothing for this status"
        );
        assert!(never_lands(ItemState::RevertFailed));
        assert_eq!(ItemState::RevertFailed.claimable_as(), None);
        assert!(
            !holds_paths(ItemState::RevertFailed),
            "a finished item holds no paths that could collide"
        );
    }

    /// A red gate that still has a retry left has not finished with its item.
    #[test]
    fn a_first_red_gate_with_a_retry_left_is_retriable() {
        assert_eq!(
            item_state_from("gate_failed", 1, 1),
            ItemState::GateRetriable
        );
    }

    /// The budget is spent, not renewed.
    #[test]
    fn a_second_red_gate_with_one_retry_is_terminal() {
        assert_eq!(item_state_from("gate_failed", 2, 1), ItemState::GateFailed);
    }

    /// Zero retries has to stay reachable, because it is what every existing job IS.
    #[test]
    fn zero_retries_is_todays_behaviour() {
        assert_eq!(item_state_from("gate_failed", 1, 0), ItemState::GateFailed);
    }

    /// `EVERY_ITEM_STATE` covers the enum.
    #[test]
    fn every_item_state_covers_the_enum() {
        // One list builds both the wildcard-free match and the variants to look for, so a new
        // variant does not compile until it is named here, and then fails below unless the array
        // has it too.
        macro_rules! variants {
            ($($variant:ident),+ $(,)?) => {{
                let _: fn(ItemState) = |state| match state {
                    $(ItemState::$variant => ()),+
                };
                [$(ItemState::$variant),+]
            }};
        }
        let variants = variants![
            Pending,
            Running,
            Implemented,
            Passed,
            Failed,
            Cancelled,
            GateFailed,
            GateRetriable,
            GateErrored,
            Skipped,
            Merging,
            Conflicted,
            Reverted,
            RevertFailed,
            Orphaned,
            Superseded,
        ];
        for variant in variants {
            assert!(
                EVERY_ITEM_STATE.contains(&variant),
                "{variant:?} is missing from EVERY_ITEM_STATE"
            );
        }
        assert_eq!(
            EVERY_ITEM_STATE.len(),
            variants.len(),
            "EVERY_ITEM_STATE repeats a variant"
        );
    }

    /// `LIVE_ITEM_STATUSES` is exactly the set of stored statuses that mean an item may still run.
    #[test]
    fn every_unfinished_state_is_a_status_the_sweep_spares() {
        fn may_still_run(state: ItemState) -> bool {
            match state {
                ItemState::Pending
                | ItemState::Running
                | ItemState::Implemented
                | ItemState::GateRetriable
                | ItemState::Merging
                | ItemState::Conflicted
                | ItemState::Reverted => true,
                ItemState::Passed
                | ItemState::Failed
                | ItemState::Cancelled
                | ItemState::GateFailed
                | ItemState::GateErrored
                | ItemState::Skipped
                | ItemState::RevertFailed
                | ItemState::Orphaned
                | ItemState::Superseded => false,
            }
        }

        // Read `(0, 1)` — an unspent retry — so that `gate_failed` shows up as the state that may
        // still run, which is why it is on the list.
        let mut spared: Vec<&str> = LIVE_ITEM_STATUSES
            .into_iter()
            .filter(|status| may_still_run(item_state_from(status, 0, 1)))
            .collect();
        spared.sort_unstable();
        let mut listed: Vec<&str> = LIVE_ITEM_STATUSES.into_iter().collect();
        listed.sort_unstable();
        assert_eq!(
            spared, listed,
            "the sweep spares a status that means the item is over"
        );

        // And nothing that may still run is left off it. Both halves are needed: the check above
        // catches a status that should not be spared, this one catches a state nothing spares.
        for state in EVERY_ITEM_STATE {
            if !may_still_run(state) {
                continue;
            }
            let stored = match state {
                ItemState::Pending => "pending",
                ItemState::Running => "running",
                ItemState::Implemented => "implemented",
                ItemState::GateRetriable => "gate_failed",
                ItemState::Merging => "merging",
                ItemState::Conflicted => "conflicted",
                ItemState::Reverted => "reverted",
                other => unreachable!("{other:?} does not still run"),
            };
            assert!(
                LIVE_ITEM_STATUSES.contains(&stored),
                "{state:?} is stored as `{stored}`, which the sweep would collect"
            );
        }
    }

    /// The round trip between `claimable_as` and `item_state_from`, over every state that names a
    /// status at all.
    #[test]
    fn every_claimable_state_reads_back_as_itself() {
        for state in EVERY_ITEM_STATE {
            let Some(status) = state.claimable_as() else {
                continue;
            };
            assert_eq!(
                item_state_from(status, 0, 1),
                state,
                "{state:?} claims itself as `{status}`, which reads back as something else"
            );
        }
    }

    /// The other half, and the expensive one: a state whose stored status nobody taught
    /// `item_state_from` falls into the `_ =>` and is handed back to the queue as `Pending`.
    #[test]
    fn no_parallel_state_is_read_as_pending() {
        for (status, expected) in [
            ("merging", ItemState::Merging),
            ("conflicted", ItemState::Conflicted),
            ("reverted", ItemState::Reverted),
            ("revert_failed", ItemState::RevertFailed),
            ("orphaned", ItemState::Orphaned),
        ] {
            assert_eq!(
                item_state_from(status, 0, 0),
                expected,
                "`{status}` fell through to the `_ =>` arm"
            );
        }
    }

    /// A retriable item is work to do, and the work is the SAME item.
    #[test]
    fn a_retriable_item_reruns_the_same_ordinal() {
        assert_eq!(
            both(&view(
                true,
                &[ItemState::Passed, ItemState::GateRetriable],
                ReviewState::Pending
            )),
            Next::SpawnImplement(vec![1])
        );
    }

    /// Position decides which item runs next, not how the item got to be work.
    #[test]
    fn a_retriable_item_is_taken_before_a_later_pending_one() {
        assert_eq!(
            both(&view(
                true,
                &[ItemState::GateRetriable, ItemState::Pending],
                ReviewState::Pending
            )),
            Next::SpawnImplement(vec![0])
        );
    }

    /// An item that has spent its retries is walked past, exactly as it is today.
    #[test]
    fn an_item_out_of_retries_lets_the_queue_carry_on() {
        assert_eq!(
            both(&view(
                true,
                &[ItemState::GateFailed, ItemState::Pending],
                ReviewState::Pending
            )),
            Next::SpawnImplement(vec![1])
        );
    }

    /// The retry moves WHEN the verdict is decided, never what it is.
    #[test]
    fn a_job_ending_on_a_red_gate_still_reports_gate_failed() {
        assert_eq!(
            both(&view(
                true,
                &[ItemState::GateFailed, ItemState::Passed],
                ReviewState::Done
            )),
            Next::Finish(Outcome::GateFailed)
        );
    }

    /// Silence is not retriable, whatever the budget says.
    #[test]
    fn a_gate_that_could_not_run_still_ends_the_job() {
        assert_eq!(
            both(&view(
                true,
                &[ItemState::GateErrored, ItemState::Pending],
                ReviewState::Pending
            )),
            Next::Finish(Outcome::GateErrored)
        );
        assert_eq!(
            item_state_from("gate_errored", 1, 1),
            ItemState::GateErrored,
            "a retry left over cannot turn silence into something to retry"
        );
        assert_eq!(
            item_state_from("gate_errored", 1, 3),
            ItemState::GateErrored,
            "and neither can the largest budget the ceiling allows"
        );
    }

    /// A skipped item is walked past exactly like a passed one, and colours nothing.
    #[test]
    fn a_skipped_item_neither_blocks_the_queue_nor_colours_the_ending() {
        assert_eq!(
            both(&view(
                true,
                &[ItemState::Skipped, ItemState::Pending],
                ReviewState::Pending
            )),
            Next::SpawnImplement(vec![1]),
            "the queue has to move past it"
        );
        assert_eq!(
            both(&view(
                true,
                &[ItemState::Skipped, ItemState::Skipped],
                ReviewState::Done
            )),
            Next::Finish(Outcome::Completed),
            "a job whose every item was skipped still did what it was allowed to do"
        );
        assert_eq!(
            both(&view(
                true,
                &[ItemState::Skipped, ItemState::GateFailed],
                ReviewState::Done
            )),
            Next::Finish(Outcome::GateFailed),
            "and it does not hide a red gate beside it"
        );
    }

    #[test]
    fn work_resumes_at_the_first_unfinished_item_not_the_first_item() {
        // What the retired `stage_cursor` column existed for. Resuming at zero would redo work the gate already passed,
        // on a worktree that still holds it.
        let items = [ItemState::Passed, ItemState::Passed, ItemState::Pending];
        assert_eq!(
            both(&view(true, &items, ReviewState::Pending)),
            Next::SpawnImplement(vec![2])
        );
    }

    #[test]
    fn a_running_node_is_waited_for_rather_than_raced() {
        let items = [ItemState::Running, ItemState::Pending];
        assert_eq!(both(&view(true, &items, ReviewState::Pending)), Next::Wait);
    }

    #[test]
    fn a_job_without_review_completes_at_the_last_item() {
        let items = [ItemState::Passed];
        assert_eq!(
            both(&view(true, &items, ReviewState::NotWanted)),
            Next::Finish(Outcome::Completed)
        );
    }

    #[test]
    fn an_absent_plan_is_a_planning_failure_not_an_empty_queue() {
        // The pair that matters most in this module. "The planner produced nothing" is a failure;
        // "the planner found no work" is a success. Collapsing them would make every crashed plan
        // node look like a quiet, successful night, and teach the reader to ignore the feed.
        assert!(matches!(parse_plan(None, 5, None), Err(PlanError::Absent)));
    }

    /// The replan node's other answer, read out of the same file by the same parser.
    #[test]
    fn a_replan_can_say_the_work_is_over() {
        let done = br#"{"done": true, "why": "the task is met and the suite is green"}"#;
        let plan =
            parse_plan(Some(done), 5, None).expect("a done verdict is a result, not an error");
        assert_eq!(
            plan.done.as_deref(),
            Some("the task is met and the suite is green")
        );
        assert!(plan.items.is_empty());

        // Silence about the reason is not a parse failure: the verdict is the load-bearing half, and
        // failing a job over a missing sentence would throw away the answer to keep the explanation.
        let terse = br#"{"done": true}"#;
        assert_eq!(
            parse_plan(Some(terse), 5, None).unwrap().done.as_deref(),
            Some("no reason given")
        );

        // `done` wins over items alongside it. Honouring the items would queue work the node just
        // said was unnecessary; calling the pair malformed would fail a job over redundancy.
        let both = br#"{"done": true, "items": [{"description": "one more thing"}]}"#;
        assert!(parse_plan(Some(both), 5, None).unwrap().done.is_some());
    }

    /// An empty queue is a round that produced nothing and might not be the last; `done` is a
    /// claim the node makes. One ends the job now, the other feeds a counter that ends it after two.
    #[test]
    fn an_empty_queue_is_not_a_claim_that_the_work_is_over() {
        let plan = parse_plan(Some(br#"{"items": []}"#), 5, None).unwrap();
        assert!(plan.items.is_empty());
        assert_eq!(plan.done, None);

        // A plan node's file never carries the key at all, and must not read as a failure.
        let ordinary = br#"{"items": [{"description": "a"}]}"#;
        assert_eq!(parse_plan(Some(ordinary), 5, None).unwrap().done, None);
    }

    /// The replan node cannot do its job without the archives, and the prompt has to say so either
    /// way: without them it reproposes round 1 and no round ever comes back empty.
    #[test]
    fn the_replan_prompt_carries_what_the_earlier_rounds_tried() {
        let with = replan_prompt(
            "add shout and whisper",
            2,
            &["plan-0.json".to_owned(), "plan-1.json".to_owned()],
            "/wt/.nucleos",
            None,
            &[],
        );
        assert!(with.contains("plan-0.json, plan-1.json"));
        // Nothing broke in this round, so the instruction keeps the flat form it always had.
        assert!(with.contains("Do not repropose any of it."));
        assert!(with.contains("/wt/.nucleos/plan.json"));
        assert!(with.contains("add shout and whisper"));
        // Ending #1 is one node; ending #4 costs a whole round to reach the same place, so the node
        // is told which one to prefer.
        assert!(with.contains("\"done\": true"));

        // No archives is a reachable state — the copy can fail — and the honest thing is to say so.
        let without = replan_prompt("t", 1, &[], "/wt/.nucleos", None, &[]);
        assert!(without.contains("could not be recovered"));
        assert!(!without.contains("Do not repropose"));
    }

    /// Every node that could reach for git is told the history is already handled.
    #[test]
    fn every_node_that_could_reach_for_git_is_told_the_job_commits() {
        let plan = plan_prompt("add eight modules", 5, "/wt/.nucleos", None, false);
        let replan = replan_prompt("add eight modules", 1, &[], "/wt/.nucleos", None, &[]);
        // No hint, because what this pins is the paragraph every node gets regardless of one.
        let implement = implement_prompt("write shout.py", 0, 4, "/wt/.nucleos", &[], None, None);

        for prompt in [&plan, &replan] {
            assert!(
                prompt.contains("The job commits the tree itself"),
                "a planning node was not told who owns the history"
            );
        }
        assert!(implement.contains("the job commits for you"));
        // Said as what happens, not only as a prohibition: a node told only "do not commit" invents
        // a way around it.
        assert!(plan.contains("already done for you"));
    }

    /// The nodes that only LOOK are told how to look, because the way they reached for by default
    /// was the one thing that could stop them.
    #[test]
    fn the_nodes_that_only_look_are_told_what_to_look_with() {
        let replan = replan_prompt("t", 1, &[], "/wt/.nucleos", None, &[]);
        let review = review_prompt("t", Some("abc123"), "/wt/.nucleos", false, false);

        for prompt in [&replan, &review] {
            assert!(prompt.contains("Read, Grep and Glob"));
            // The consequence, not just the rule: this node is what the job spends to get an
            // answer, and a node told only "do not use shell" has no reason to care.
            assert!(prompt.contains("running unattended"));
        }
    }

    #[test]
    fn an_unparseable_plan_is_a_planning_failure() {
        let garbage = br#"{"items": [ truncated"#;
        assert!(matches!(
            parse_plan(Some(garbage), 5, None),
            Err(PlanError::Unreadable(_))
        ));
    }

    #[test]
    fn an_empty_item_list_is_a_legitimate_result() {
        let empty = br#"{"items": []}"#;
        let plan =
            parse_plan(Some(empty), 5, None).expect("an empty queue is a result, not an error");
        assert!(plan.items.is_empty());
        assert_eq!(plan.dropped, 0);
    }

    #[test]
    fn a_plan_over_max_items_is_truncated_and_says_how_much() {
        let seven = br#"{"items":[{"description":"a"},{"description":"b"},{"description":"c"},
                                  {"description":"d"},{"description":"e"},{"description":"f"},
                                  {"description":"g"}]}"#;
        let plan =
            parse_plan(Some(seven), 5, None).expect("an oversized plan is truncated, not rejected");

        assert_eq!(plan.items.len(), 5);
        // The queue is items, not strings: a description with no file hint is still a whole item,
        // and truncation cuts items rather than descriptions.
        assert_eq!(
            plan.items[0],
            PlannedItem {
                description: "a".to_owned(),
                files: Vec::new(),
                depends_on: Vec::new(),
                agent_id: None,
            }
        );
        // Reported, never silent: a queue quietly cut from seven to five reads downstream as "the
        // planner found five things", which is a different and wrong statement about the work.
        assert_eq!(plan.dropped, 2);
    }

    /// A team's rules, with a roster of two. Every graph test is held to these.
    fn directed(first_ordinal: usize) -> Graph {
        Graph {
            first_ordinal,
            roster: vec![
                TeamMate {
                    id: "ana".to_owned(),
                    speciality: "migrations".to_owned(),
                },
                TeamMate {
                    id: "bo".to_owned(),
                    speciality: "the shell".to_owned(),
                },
            ],
        }
    }

    /// Every way a team's plan is refused, each named and each a different mistake.
    #[test]
    fn a_teams_plan_is_refused_for_a_graph_that_does_not_hold_up() {
        let graph = directed(0);
        for (why, json) in [
            (
                "no files",
                br#"{"items":[{"description":"x","depends_on":[],"agent_id":"ana"}]}"#.as_slice(),
            ),
            (
                "empty files",
                br#"{"items":[{"description":"x","files":[],"depends_on":[],
                              "agent_id":"ana"}]}"#
                    .as_slice(),
            ),
            (
                "no depends_on",
                br#"{"items":[{"description":"x","files":["a.rs"],"agent_id":"ana"}]}"#.as_slice(),
            ),
            (
                "an ordinal that is not an earlier item",
                br#"{"items":[{"description":"x","files":["a.rs"],"depends_on":[7],
                              "agent_id":"ana"}]}"#
                    .as_slice(),
            ),
            (
                "a dependency on itself",
                br#"{"items":[{"description":"x","files":["a.rs"],"depends_on":[0],
                              "agent_id":"ana"}]}"#
                    .as_slice(),
            ),
            (
                "a cycle, which pointing forwards already is",
                br#"{"items":[{"description":"x","files":["a.rs"],"depends_on":[1],
                              "agent_id":"ana"},
                              {"description":"y","files":["b.rs"],"depends_on":[0],
                              "agent_id":"bo"}]}"#
                    .as_slice(),
            ),
            (
                "no agent_id",
                br#"{"items":[{"description":"x","files":["a.rs"],"depends_on":[]}]}"#.as_slice(),
            ),
            (
                "an agent who is not on this team",
                br#"{"items":[{"description":"x","files":["a.rs"],"depends_on":[],
                              "agent_id":"someone-else"}]}"#
                    .as_slice(),
            ),
        ] {
            assert!(
                matches!(
                    parse_plan(Some(json), 5, Some(&graph)),
                    Err(PlanError::Rejected(_))
                ),
                "a plan with {why} was accepted"
            );
        }

        // And the shape that holds up: a backwards edge, an explicit "nothing", and two members of
        // the roster each given something.
        let good = br#"{"items":[{"description":"x","files":["a.rs"],"depends_on":[],
                                  "agent_id":"ana"},
                                 {"description":"y","files":["b.rs"],"depends_on":[0],
                                  "agent_id":"bo"}]}"#;
        let plan = parse_plan(Some(good), 5, Some(&graph)).expect("a plan that holds up");
        assert_eq!(plan.items[1].depends_on, vec![0]);
        assert_eq!(plan.items[0].depends_on, Vec::<i64>::new());
        assert_eq!(plan.items[0].agent_id.as_deref(), Some("ana"));
        assert_eq!(plan.items[1].agent_id.as_deref(), Some("bo"));
    }

    /// A refusal names who there IS, because "no such member" without the roster costs a whole
    /// round to act on: the director's next answer would be another guess at a name.
    #[test]
    fn a_refusal_over_an_agent_says_who_is_on_the_team() {
        let json = br#"{"items":[{"description":"x","files":["a.rs"],"depends_on":[],
                                  "agent_id":"nobody"}]}"#;
        let Err(PlanError::Rejected(said)) = parse_plan(Some(json), 5, Some(&directed(0))) else {
            panic!("a plan naming a stranger was accepted");
        };
        assert!(said.contains("ana"), "{said}");
        assert!(
            said.contains("migrations"),
            "the speciality is what to choose on: {said}"
        );
        assert!(said.contains("bo"), "{said}");

        let deserted = Graph {
            first_ordinal: 0,
            roster: Vec::new(),
        };
        let Err(PlanError::Rejected(said)) = parse_plan(Some(json), 5, Some(&deserted)) else {
            panic!("a plan under an empty roster was accepted");
        };
        assert!(
            said.contains("no members"),
            "an empty roster is the owner's problem, not the director's: {said}"
        );
    }

    /// Ordinals continue across rounds, so a later round's `depends_on` is checked against where
    /// its own items start — not against zero.
    #[test]
    fn a_later_rounds_dependencies_are_checked_against_that_rounds_own_ordinals() {
        let round_two = directed(4);
        // Item 4 depending on item 3: an item of round 1, which is legitimate and useful.
        let across = br#"{"items":[{"description":"x","files":["a.rs"],"depends_on":[3],
                                    "agent_id":"ana"}]}"#;
        assert!(parse_plan(Some(across), 5, Some(&round_two)).is_ok());

        // The same plan on round 1 would be nonsense, and is refused there.
        assert!(matches!(
            parse_plan(Some(across), 5, Some(&directed(0))),
            Err(PlanError::Rejected(_))
        ));

        // And an item of round 2 cannot depend on its own successor.
        let forwards = br#"{"items":[{"description":"x","files":["a.rs"],"depends_on":[5],
                                      "agent_id":"ana"},
                                     {"description":"y","files":["b.rs"],"depends_on":[],
                                      "agent_id":"bo"}]}"#;
        assert!(matches!(
            parse_plan(Some(forwards), 5, Some(&round_two)),
            Err(PlanError::Rejected(_))
        ));
    }

    /// A job without a team reads exactly what it always read.
    #[test]
    fn without_a_team_a_plan_missing_both_keys_is_still_a_plan() {
        let old = br#"{"items":[{"description":"x"},{"description":"y","files":["b.rs"]}]}"#;
        let plan = parse_plan(Some(old), 5, None).expect("a plan written before the graph existed");
        assert_eq!(plan.items.len(), 2);
        assert_eq!(plan.items[0].files, Vec::<String>::new());
        assert_eq!(plan.items[1].depends_on, Vec::<i64>::new());
        assert_eq!(
            plan.items[0].agent_id, None,
            "there is nobody to name, and inventing one would change every job in the repository"
        );
    }

    /// The plan node is told the number its `depends_on` will be checked against.
    #[test]
    fn a_teams_plan_prompt_names_the_ordinal_this_round_starts_at() {
        let prompt = plan_prompt("t", 5, "/wt/.nucleos", Some(&directed(4)), false);
        assert!(prompt.contains("NUMBERED FROM 4"), "{prompt}");
        assert!(prompt.contains("depends_on"));
        assert!(prompt.contains("EARLIER ordinal"));

        let replan = replan_prompt("t", 2, &[], "/wt/.nucleos", Some(&directed(9)), &[]);
        assert!(replan.contains("numbered from 9"), "{replan}");
        assert!(replan.contains("depends_on"));

        // And a job without a team is told none of it, because none of it applies.
        let plain = plan_prompt("t", 5, "/wt/.nucleos", None, false);
        assert!(!plain.contains("depends_on"));
        assert!(!replan_prompt("t", 2, &[], "/wt/.nucleos", None, &[]).contains("depends_on"));
    }

    /// The hint is the planner's, and it is optional at both ends: a planner that names files is
    /// believed, a planner that names none is not treated as having named an empty set of them.
    #[test]
    fn parse_plan_reads_optional_file_hints_and_tolerates_their_absence() {
        let mixed = br#"{"items":[{"description":"x","files":["a.rs","b.rs"]},
                                  {"description":"y"}]}"#;
        let plan = parse_plan(Some(mixed), 5, None).expect("a plan without hints is still a plan");

        assert_eq!(
            plan.items,
            vec![
                PlannedItem {
                    description: "x".to_owned(),
                    files: vec!["a.rs".to_owned(), "b.rs".to_owned()],
                    depends_on: Vec::new(),
                    agent_id: None,
                },
                PlannedItem {
                    description: "y".to_owned(),
                    files: Vec::new(),
                    depends_on: Vec::new(),
                    agent_id: None,
                },
            ]
        );
        assert_eq!(plan.dropped, 0);
    }

    /// **A directed job says so, everywhere a job is read.**
    #[tokio::test]
    async fn a_directed_job_says_which_team_directs_it_and_how_wide_it_may_go() {
        let pool = test_pool().await;
        seed_agent(&pool, "dir", "directing", "lead").await;
        seed_crew(&pool, "crew", "dir", &[]).await;
        let alone = seed_job(&pool, "project-a", "running").await.unwrap();
        let directed = seed_job(&pool, "project-b", "running").await.unwrap();
        sqlx::query("UPDATE jobs SET team_id = 'crew' WHERE id = ?")
            .bind(directed)
            .execute(&pool)
            .await
            .unwrap();

        let view = detail(&pool, directed).await.unwrap().expect("it exists");
        assert_eq!(view.job.team_id.as_deref(), Some("crew"));
        assert_eq!(view.job.team_name.as_deref(), Some("Team crew"));
        assert_eq!(view.job.team_max_parallel, Some(2));

        // The LEFT of the join, and the case that is nearly every job: an undirected one still
        // comes back. An inner join here would have dropped it from every listing in the product.
        let plain = detail(&pool, alone).await.unwrap().expect("it exists");
        assert_eq!(plain.job.team_id, None);
        assert_eq!(plain.job.team_name, None);
        assert_eq!(plain.job.team_max_parallel, None);

        let listed = list(&pool, Some("project-b"), 20).await.unwrap();
        assert_eq!(listed[0].team_name.as_deref(), Some("Team crew"));
        let live = list_live(&pool, None, 20).await.unwrap();
        assert_eq!(live.len(), 2, "both jobs are live");
        let names: Vec<Option<&str>> = live.iter().map(|job| job.team_name.as_deref()).collect();
        assert!(names.contains(&Some("Team crew")) && names.contains(&None));
    }

    /// **An item of a directed job says who has it, what it waits for, and what it will touch.**
    #[tokio::test]
    async fn an_item_of_a_directed_job_says_who_has_it_and_why_it_may_start() {
        let pool = test_pool().await;
        seed_agent(&pool, "dir", "directing", "lead").await;
        seed_agent(&pool, "ana", "the database layer", "you are careful").await;
        seed_crew(&pool, "crew", "dir", &["ana"]).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        sqlx::query("UPDATE jobs SET team_id = 'crew' WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        seed_items(&pool, job_id, &["passed", "running"]).await;
        sqlx::query(
            "UPDATE job_nodes SET agent_id = 'ana', depends_on = '[]', files = '[\"a.rs\"]'
             WHERE job_id = ? AND ordinal = 0",
        )
        .bind(job_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE job_nodes SET agent_id = 'dir', depends_on = '[0]', files = '[\"b.rs\",\"c.rs\"]'
             WHERE job_id = ? AND ordinal = 1",
        )
        .bind(job_id)
        .execute(&pool)
        .await
        .unwrap();

        let view = detail(&pool, job_id).await.unwrap().expect("it exists");

        assert_eq!(view.items[0].agent_id.as_deref(), Some("ana"));
        assert_eq!(view.items[0].agent_name.as_deref(), Some("Agent ana"));
        // An empty `depends_on` on a DIRECTED job is a real answer — this item waits for nobody —
        // and `team_id` beside it is what separates that from the NULL of a job nobody directs.
        assert_eq!(view.items[0].depends_on, Vec::<i64>::new());
        assert_eq!(view.items[0].files, vec!["a.rs".to_owned()]);
        assert_eq!(view.items[1].agent_name.as_deref(), Some("Agent dir"));
        assert_eq!(view.items[1].depends_on, vec![0]);
        assert_eq!(
            view.items[1].files,
            vec!["b.rs".to_owned(), "c.rs".to_owned()]
        );

        // The LEFT of the other join. Every item of every job without a team has a NULL `agent_id`,
        // and an inner join would have returned an empty queue for all of them.
        let plain_job = seed_job(&pool, "project-b", "running").await.unwrap();
        seed_items(&pool, plain_job, &["pending"]).await;
        let plain = detail(&pool, plain_job).await.unwrap().expect("it exists");
        assert_eq!(plain.items.len(), 1);
        assert_eq!(plain.items[0].agent_id, None);
        assert_eq!(plain.items[0].agent_name, None);
        assert!(plain.items[0].depends_on.is_empty());
        assert!(plain.items[0].files.is_empty());
    }

    async fn seed_items(pool: &sqlx::SqlitePool, job_id: i64, statuses: &[&str]) {
        for (ordinal, status) in statuses.iter().enumerate() {
            sqlx::query(
                "INSERT INTO job_nodes (job_id, node_id, ordinal, description, status)
                 VALUES (?, 'implement', ?, 'an item', ?)",
            )
            .bind(job_id)
            .bind(ordinal as i64)
            .bind(status)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    async fn seed_active_knowledge(pool: &sqlx::SqlitePool, title: &str) -> i64 {
        sqlx::query(
            "INSERT INTO knowledge
               (layer, scope_kind, scope_id, source, kind, title, body, status, created_at, folder_id)
             VALUES ('semantic', 'project', 'project-a', 'owner', 'memory', ?, 'body', 'active', ?,
                     (SELECT id FROM brain_folders WHERE kind = 'inbox'))",
        )
        .bind(title)
        .bind(Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn seed_shown_item_trace(
        pool: &sqlx::SqlitePool,
        job_id: i64,
        ordinal: i64,
        run_id: i64,
    ) -> i64 {
        let knowledge_id = seed_active_knowledge(pool, "the cursor helper lives in ui").await;
        let item_id: i64 =
            sqlx::query_scalar("SELECT id FROM job_nodes WHERE job_id = ? AND ordinal = ?")
                .bind(job_id)
                .bind(ordinal)
                .fetch_one(pool)
                .await
                .unwrap();
        crate::brief::record(
            pool,
            run_id,
            Some(item_id),
            &[crate::knowledge::Scored {
                knowledge_id,
                shown: true,
                s_fts: 0.0,
                s_sim: 0.0,
                s_scope: 0.0,
                s_structure: 0.0,
                s_recency: 0.0,
                s_use: 0.0,
                score: 0.0,
            }],
        )
        .await
        .unwrap();
        knowledge_id
    }

    async fn knowledge_counts(pool: &sqlx::SqlitePool, knowledge_id: i64) -> (i64, i64, i64) {
        sqlx::query_as("SELECT shown_count, outcome_count, green_count FROM knowledge WHERE id = ?")
            .bind(knowledge_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn trace_credited_at(
        pool: &sqlx::SqlitePool,
        run_id: i64,
        knowledge_id: i64,
    ) -> Option<String> {
        sqlx::query_scalar(
            "SELECT credited_at FROM run_knowledge WHERE run_id = ? AND knowledge_id = ?",
        )
        .bind(run_id)
        .bind(knowledge_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// Undoing a skipped node happens in the tree that node wrote in, and nowhere else.
    #[tokio::test]
    async fn a_skipped_node_is_undone_in_the_tree_it_wrote_in() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["running", "running"]).await;
        let items: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM job_nodes WHERE job_id = ? AND ordinal IS NOT NULL ORDER BY ordinal",
        )
        .bind(job_id)
        .fetch_all(&pool)
        .await
        .unwrap();

        // The job's own tree and a checkpoint to fall back to, which is what a node without an item
        // of its own is answered with.
        crate::execution::worktree::record(
            &pool,
            crate::execution::worktree::Owner::Job(job_id),
            "project-a",
            "/repo",
            "/trees/job",
            "nucleos/job",
            None,
        )
        .await
        .unwrap();
        sqlx::query("UPDATE jobs SET head_sha = 'head0' WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();

        // Item 0 has a tree with a base; item 1 has a tree that was never measured.
        crate::execution::worktree::record(
            &pool,
            crate::execution::worktree::Owner::Item(items[0]),
            "project-a",
            "/repo",
            "/trees/item-a",
            "nucleos/item-a",
            Some("base0"),
        )
        .await
        .unwrap();
        crate::execution::worktree::record(
            &pool,
            crate::execution::worktree::Owner::Item(items[1]),
            "project-a",
            "/repo",
            "/trees/item-b",
            "nucleos/item-b",
            None,
        )
        .await
        .unwrap();

        async fn run(pool: &sqlx::SqlitePool, job_id: i64, item: Option<i64>) -> i64 {
            sqlx::query(
                "INSERT INTO runs (project_id, prompt, status, mode, created_at, job_id, item_id)
                 VALUES ('project-a', 'x', 'running', 'worktree', '2026-01-01T00:00:00Z', ?, ?)",
            )
            .bind(job_id)
            .bind(item)
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid()
        }

        let with_base = run(&pool, job_id, Some(items[0])).await;
        assert_eq!(
            revert_target(&pool, job_id, with_base).await,
            Some((PathBuf::from("/trees/item-a"), "base0".to_owned())),
            "an item is put back to where its own tree began"
        );

        // A node's link to its item is `job_nodes.run_id`, which `footing_for_run` walks. The run
        // below carries no `item_id`, as for a node with no item of its own.
        let no_item = run(&pool, job_id, None).await;
        sqlx::query("UPDATE job_nodes SET run_id = ? WHERE id = ?")
            .bind(no_item)
            .bind(items[0])
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            revert_target(&pool, job_id, no_item).await,
            Some((PathBuf::from("/trees/job"), "head0".to_owned())),
            "a node without an item keeps the answer it always had"
        );

        let unmeasured = run(&pool, job_id, Some(items[1])).await;
        assert_eq!(
            revert_target(&pool, job_id, unmeasured).await,
            None,
            "an unmeasured item tree answers nothing — reverting the job's would be worse"
        );
    }

    #[tokio::test]
    async fn a_job_still_planning_has_no_queue_yet() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();

        let view = load_view(&pool, job_id).await.unwrap();

        assert!(!view.planned);
        // The queue is what this test is about, and it still does not exist. What comes FIRST
        // changed: a job with nothing at all writes its brief before it plans, so the queue is now
        // two nodes away rather than one.
        assert_eq!(both(&view), Next::SpawnSpec);
    }

    #[tokio::test]
    async fn a_planner_that_found_nothing_is_not_a_job_still_planning() {
        let pool = test_pool().await;
        // Past the plan node with an empty queue: the honest "there was no work" night. Reading
        // this as still-planning would spawn a second planner every tick, forever.
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_plan_row(&pool, job_id).await;

        let view = load_view(&pool, job_id).await.unwrap();

        assert!(view.planned);
        assert_eq!(both(&view), Next::Finish(Outcome::Completed));
    }

    /// The column reaches `next_step`, or everything decided about teams is a decision no real job
    /// ever takes.
    #[tokio::test]
    async fn a_job_carries_whether_a_team_directs_it() {
        let pool = test_pool().await;
        let now = chrono::Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO agents (id, name, speciality, prompt, engine, capabilities,
                                 created_at, updated_at)
             VALUES ('dir', 'Dir', 'directing', 'lead', 'claude', '[]', ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO teams (id, name, mission, director_agent_id, max_rounds, max_parallel,
                                created_at, updated_at)
             VALUES ('crew', 'Crew', 'ship it', 'dir', 3, 2, ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(&pool)
        .await
        .unwrap();

        let alone = seed_job(&pool, "project-a", "running").await.unwrap();
        let directed = seed_job(&pool, "project-b", "running").await.unwrap();
        sqlx::query("UPDATE jobs SET team_id = 'crew' WHERE id = ?")
            .bind(directed)
            .execute(&pool)
            .await
            .unwrap();

        assert!(!load_view(&pool, alone).await.unwrap().has_team);
        assert!(load_view(&pool, directed).await.unwrap().has_team);
    }

    /// One agent in the catalogue, ready to be put on a team.
    async fn seed_agent(pool: &sqlx::SqlitePool, id: &str, speciality: &str, prompt: &str) {
        let now = "2026-08-20T00:00:00Z";
        sqlx::query(
            "INSERT INTO agents (id, name, speciality, prompt, engine, capabilities,
                                 created_at, updated_at)
             VALUES (?, ?, ?, ?, 'claude', '[]', ?, ?)",
        )
        .bind(id)
        .bind(format!("Agent {id}"))
        .bind(speciality)
        .bind(prompt)
        .bind(now)
        .bind(now)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A team, its director, and however many members. `foreign_keys` is on, so the order is not
    /// optional: agents, then the team that names one of them, then the memberships.
    async fn seed_crew(pool: &sqlx::SqlitePool, team_id: &str, director: &str, members: &[&str]) {
        let now = "2026-08-20T00:00:00Z";
        sqlx::query(
            "INSERT INTO teams (id, name, mission, director_agent_id, max_rounds, max_parallel,
                                created_at, updated_at)
             VALUES (?, ?, 'ship it', ?, 3, 2, ?, ?)",
        )
        .bind(team_id)
        .bind(format!("Team {team_id}"))
        .bind(director)
        .bind(now)
        .bind(now)
        .execute(pool)
        .await
        .unwrap();
        for member in members {
            sqlx::query("INSERT INTO team_members (team_id, agent_id) VALUES (?, ?)")
                .bind(team_id)
                .bind(member)
                .execute(pool)
                .await
                .unwrap();
        }
    }

    /// The roster a director chooses from is its members AND itself.
    #[tokio::test]
    async fn a_director_may_give_work_to_itself_and_to_every_member() {
        let pool = test_pool().await;
        seed_agent(&pool, "dir", "directing", "lead").await;
        seed_agent(&pool, "ana", "migrations", "you are careful with schemas").await;
        seed_crew(&pool, "crew", "dir", &["ana"]).await;
        seed_agent(&pool, "solo", "everything", "you do it all").await;
        seed_crew(&pool, "alone", "solo", &[]).await;

        let named = |roster: Vec<TeamMate>| {
            roster
                .into_iter()
                .map(|mate| mate.id)
                .collect::<Vec<String>>()
        };
        assert_eq!(
            named(roster_of(&pool, "crew").await),
            vec!["ana".to_owned(), "dir".to_owned()],
            "the director is on its own roster, and the order is stable"
        );
        assert_eq!(
            named(roster_of(&pool, "alone").await),
            vec!["solo".to_owned()],
            "a team of one can still be given work, or it can never plan at all"
        );
        assert_eq!(
            roster_of(&pool, "crew").await[0].speciality,
            "migrations",
            "the speciality travels, because it is the whole of what a director chooses on"
        );
    }

    /// The roster reaches the plan node, or the director is asked to name somebody it has never
    /// been told about.
    #[tokio::test]
    async fn a_teams_plan_prompt_introduces_the_people_it_may_name() {
        let pool = test_pool().await;
        seed_agent(&pool, "dir", "directing", "lead").await;
        seed_agent(&pool, "ana", "migrations and schema work", "careful").await;
        seed_crew(&pool, "crew", "dir", &["ana"]).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        sqlx::query("UPDATE jobs SET team_id = 'crew' WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        let job = live_jobs(&pool).await.unwrap().pop().unwrap();

        let rules = graph_rules(&pool, &job).await.expect("a job with a team");
        let prompt = plan_prompt("t", 5, "/wt/.nucleos", Some(&rules), false);

        assert!(prompt.contains("agent_id"), "{prompt}");
        assert!(prompt.contains("ana"), "{prompt}");
        assert!(
            prompt.contains("migrations and schema work"),
            "the director chooses on the speciality, so it has to be in front of it: {prompt}"
        );
        assert!(prompt.contains("dir"), "{prompt}");
    }

    /// The item's agent is read when the node starts, not copied onto the row when the plan lands.
    #[tokio::test]
    async fn an_items_agent_is_read_when_the_node_starts_and_not_frozen_at_plan_time() {
        let pool = test_pool().await;
        seed_agent(&pool, "ana", "migrations", "the brief as it was written").await;

        let first = persona_for(&pool, Some("ana")).await.expect("an agent");
        assert!(first.contains("the brief as it was written"), "{first}");
        assert!(
            first.contains("migrations"),
            "the item is told WHY it was given to this one: {first}"
        );

        sqlx::query("UPDATE agents SET prompt = 'the brief after the correction' WHERE id = 'ana'")
            .execute(&pool)
            .await
            .unwrap();
        let second = persona_for(&pool, Some("ana")).await.expect("an agent");
        assert!(second.contains("after the correction"), "{second}");

        // Two ways there is nobody, and both leave the item running with the brief it would have
        // had before any of this existed rather than refusing to run it.
        assert_eq!(persona_for(&pool, None).await, None);
        assert_eq!(persona_for(&pool, Some("nobody")).await, None);
    }

    /// The persona goes FIRST, and everything after it is untouched.
    #[test]
    fn a_teams_item_is_briefed_as_somebody_before_it_is_briefed_about_the_work() {
        let anybody = implement_prompt("write the thing", 0, 3, "/wt/.nucleos", &[], None, None);
        let ana = implement_prompt(
            "write the thing",
            0,
            3,
            "/wt/.nucleos",
            &[],
            None,
            Some("You are careful with schemas.\n\n"),
        );

        assert!(
            ana.starts_with("You are careful with schemas."),
            "who is reading comes before what they are reading about: {ana}"
        );
        assert!(
            ana.ends_with(&anybody),
            "the brief itself is unchanged, and the persona is in front of it: {ana}"
        );
        assert!(
            !anybody.contains("careful"),
            "a job with no team is told nothing about a team"
        );
    }

    /// And the two halves joined: a directed job with a failed item keeps going, an undirected one
    /// with the same queue stops. Same rows, same loader, one column apart.
    #[tokio::test]
    async fn the_team_column_is_what_decides_whether_a_failure_ends_the_queue() {
        let pool = test_pool().await;
        let now = chrono::Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO agents (id, name, speciality, prompt, engine, capabilities,
                                 created_at, updated_at)
             VALUES ('dir', 'Dir', 'directing', 'lead', 'claude', '[]', ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO teams (id, name, mission, director_agent_id, max_rounds, max_parallel,
                                created_at, updated_at)
             VALUES ('crew', 'Crew', 'ship it', 'dir', 3, 2, ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(&pool)
        .await
        .unwrap();

        let alone = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, alone, &["failed", "pending"]).await;
        let directed = seed_job(&pool, "project-b", "running").await.unwrap();
        seed_items(&pool, directed, &["failed", "pending"]).await;
        sqlx::query("UPDATE jobs SET team_id = 'crew' WHERE id = ?")
            .bind(directed)
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(
            both(&load_view(&pool, alone).await.unwrap()),
            Next::Finish(Outcome::Failed)
        );
        assert_eq!(
            both(&load_view(&pool, directed).await.unwrap()),
            Next::SpawnImplement(vec![1])
        );
    }

    #[tokio::test]
    async fn a_loaded_view_resumes_at_the_first_unfinished_item() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["passed", "passed", "pending"]).await;

        let view = load_view(&pool, job_id).await.unwrap();

        assert_eq!(both(&view), Next::SpawnImplement(vec![2]));
    }

    // ---- rounds ------------------------------------------------------------------------

    /// The whole point of landing the schema and this logic together and inert: a job nobody asked
    /// for rounds takes the pre-rounds path, verdict for verdict.
    #[test]
    fn a_one_round_job_ends_exactly_as_it_did_before_rounds_existed() {
        for (items, expected) in [
            (vec![ItemState::Passed], Outcome::Completed),
            (
                vec![ItemState::Passed, ItemState::GateFailed],
                Outcome::GateFailed,
            ),
            (vec![ItemState::Skipped], Outcome::Completed),
        ] {
            assert_eq!(
                both(&view(true, &items, ReviewState::Done)),
                Next::Finish(expected),
                "{items:?}"
            );
        }
    }

    /// The four endings, one case per row; the order between them is what the table is for. Two
    /// say `completed` and two say `stopped`.
    #[test]
    fn a_round_closes_by_the_first_condition_that_holds() {
        let rounds = |round, dry, replanned| RoundState {
            round,
            max_rounds: 5,
            dry_rounds: dry,
            replanned,
            ..RoundState::default()
        };

        // (1) The replan said so. Ahead of everything: the node that just looked at the work is the
        // one saying the work is over.
        assert_eq!(
            both(&view_in_round(
                &[ItemState::Passed],
                ReviewState::Done,
                rounds(1, 0, Replan::Done)
            )),
            Next::Finish(Outcome::Completed)
        );

        // (3) It dried up. `completed`, because there was nothing left to do.
        assert_eq!(
            both(&view_in_round(
                &[ItemState::Passed],
                ReviewState::Done,
                rounds(1, DRY_ROUNDS_TO_STOP, Replan::NotYet)
            )),
            Next::Finish(Outcome::Completed)
        );

        // (4) Out of rounds. `stopped`, because there may well have been more.
        assert_eq!(
            both(&view_in_round(
                &[ItemState::Passed],
                ReviewState::Done,
                rounds(4, 0, Replan::NotYet)
            )),
            Next::Finish(Outcome::Stopped)
        );

        // None of them: ask again.
        assert_eq!(
            both(&view_in_round(
                &[ItemState::Passed],
                ReviewState::Done,
                rounds(1, 1, Replan::NotYet)
            )),
            Next::SpawnReplan
        );
    }

    /// A red gate ends a job NOBODY ASKED FOR, whatever the rounds say.
    #[test]
    fn a_red_gate_ends_a_job_that_had_rounds_left() {
        assert_eq!(
            both(&view_in_round(
                &[ItemState::Passed, ItemState::GateFailed],
                ReviewState::Done,
                RoundState {
                    round: 0,
                    max_rounds: 5,
                    ..RoundState::default()
                }
            )),
            Next::Finish(Outcome::GateFailed)
        );
    }

    /// A replan is told what broke, and stops being told to leave it alone.
    #[test]
    fn a_replan_is_handed_what_broke_and_told_that_reproposing_it_is_the_point() {
        let archives = ["plan-0.json".to_owned()];
        let gated = Unfinished {
            ordinal: 2,
            description: "wire the handler".to_owned(),
            gate_output: Some("error[E0061]: this function takes 6 arguments".to_owned()),
        };
        let unmeasured = Unfinished {
            ordinal: 4,
            description: "the database-backed tests".to_owned(),
            gate_output: None,
        };

        let prompt = replan_prompt(
            "t",
            1,
            &archives,
            "/wt/.nucleos",
            None,
            &[gated, unmeasured],
        );

        // Ordinals are shown one-based, as every other line a person reads about items is.
        assert!(prompt.contains("item 3: wire the handler"), "{prompt}");
        assert!(prompt.contains("error[E0061]"), "{prompt}");
        assert!(
            prompt.contains("item 5: the database-backed tests"),
            "{prompt}"
        );
        assert!(prompt.contains("nothing measured this one"), "{prompt}");

        // The instruction is qualified rather than dropped: the parts that landed are still not to
        // be reproposed, and a round that lost that half would redo its own finished work.
        assert!(prompt.contains("the parts of it that LANDED"), "{prompt}");
        assert!(!prompt.contains("Do not repropose any of it."), "{prompt}");
    }

    /// The worst case `unfinished_items` can hand a replan, bounded — and the bound spent on the
    /// failures the round is actually answering.
    #[test]
    fn the_replan_prompt_bounds_the_gate_output_it_carries_and_spends_it_on_the_newest_failures() {
        let worst_case =
            crate::config::MAX_ROUNDS_CEILING as usize * crate::config::MAX_ITEMS_CEILING;
        let unfinished: Vec<Unfinished> = (0..worst_case)
            .map(|ordinal| Unfinished {
                ordinal,
                // Each item's own marker, so which ones kept their words is readable from the
                // prompt rather than inferred from its length.
                description: format!("item {ordinal}"),
                // Exactly `GATE_OUTPUT_TAIL` bytes, because that is what `record_gate` stores and
                // therefore what the worst case actually is. Padded rather than repeated to that
                // length: a marker per item, then filler, so the sum is the real 100 x 4 KiB.
                gate_output: Some(format!(
                    "{:x<width$}",
                    format!("gate-{ordinal} "),
                    width = GATE_OUTPUT_TAIL
                )),
            })
            .collect();

        let prompt = replan_prompt("t", 19, &[], "/wt/.nucleos", None, &unfinished);

        let carried: usize = unfinished
            .iter()
            .filter(|item| {
                prompt.contains(&format!(
                    "the gate said:\n{}",
                    item.gate_output.as_ref().unwrap()
                ))
            })
            .map(|item| item.gate_output.as_ref().unwrap().len())
            .sum();
        assert!(
            carried <= REPLAN_GATE_BUDGET,
            "carried {carried} bytes of gate output, over the {REPLAN_GATE_BUDGET}-byte budget"
        );

        // Every item is still LISTED. Spending the budget must never cost an item its identity:
        // a failure nothing takes over decides how the job ends, and a node that cannot see one
        // cannot write the `"replaces"` that would take it over.
        for ordinal in 0..worst_case {
            assert!(
                prompt.contains(&format!("- item {}: item {ordinal}\n", ordinal + 1)),
                "item {ordinal} is not listed"
            );
        }

        // The budget goes to the END of the list, the most recent round.
        assert!(
            prompt.contains(&format!(
                "the gate said:\n{}",
                unfinished[worst_case - 1].gate_output.as_ref().unwrap()
            )),
            "the newest failure lost its gate output"
        );
        assert!(
            !prompt.contains(&format!(
                "the gate said:\n{}",
                unfinished[0].gate_output.as_ref().unwrap()
            )),
            "the oldest failure kept its gate output"
        );

        // A squeezed item says what it is missing rather than reading as a gate that stayed quiet —
        // the same distinction the `None` arm above exists to preserve.
        assert!(
            prompt.contains("not shown: this prompt carries at most"),
            "{prompt}"
        );
        assert!(!prompt.contains("nothing measured this one"), "{prompt}");
    }

    /// A dead node stops ending the queue at the item it died on, and the items after it run.
    #[test]
    fn a_dead_node_no_longer_takes_the_items_after_it_when_the_owner_asked_for_the_work() {
        let queue = [ItemState::Failed, ItemState::Pending];
        let rounds = |commissioned| RoundState {
            round: 0,
            max_rounds: 4,
            a_broken_item_may_go_round_again: commissioned,
            ..RoundState::default()
        };

        assert_eq!(
            both(&view_in_round(&queue, ReviewState::Done, rounds(false))),
            Next::Finish(Outcome::Failed),
            "a job nobody asked for ends exactly where it always did"
        );
        assert_ne!(
            both(&view_in_round(&queue, ReviewState::Done, rounds(true))),
            Next::Finish(Outcome::Failed),
            "and one the owner commissioned reaches the item that was never tried"
        );
    }

    /// A red gate on work the owner asked for goes round again instead of ending the night.
    #[test]
    fn a_red_gate_on_commissioned_work_goes_round_again_but_nothing_else_does() {
        let commissioned = |round, dry, items: &[ItemState]| {
            view_in_round(
                items,
                ReviewState::Done,
                RoundState {
                    round,
                    max_rounds: 4,
                    dry_rounds: dry,
                    a_broken_item_may_go_round_again: true,
                    ..RoundState::default()
                },
            )
        };
        let red = [ItemState::Passed, ItemState::GateFailed];

        // The change itself: rounds left, so the job asks for another plan rather than giving up.
        assert_eq!(both(&commissioned(0, 0, &red)), Next::SpawnReplan);

        // Out of rounds. The ending is NOT softened — the failed item still decides what the job is
        // reported as, and `gate_failed` is what a person reads in the morning.
        assert_eq!(
            both(&commissioned(3, 0, &red)),
            Next::Finish(Outcome::GateFailed)
        );

        // Dried up: two rounds that added nothing stop it, exactly as they stop a happy job. Without
        // this arm a red item the replan cannot fix would spin against `max_rounds` spending money.
        assert_eq!(
            both(&commissioned(0, DRY_ROUNDS_TO_STOP, &red)),
            Next::Finish(Outcome::GateFailed)
        );

        // A dead node goes round again too, and for the same reason rather than by analogy:
        // `reconcile_nodes` puts its tree back to the item's footing before marking it, exactly as
        // `record_gate` does for a red gate, so no unmeasured edits remain.
        assert_eq!(
            both(&commissioned(0, 0, &[ItemState::Passed, ItemState::Failed])),
            Next::SpawnReplan
        );

        // `GateErrored` is the one that does NOT move, and it is why the set is written out rather
        // than as "any unhappy ending". A gate that would not RUN measured nothing and is
        // deliberately never reverted, so the job stops rather than build on it.
        assert_eq!(
            close_the_round(&commissioned(0, 0, &[ItemState::GateErrored])),
            Next::Finish(Outcome::GateErrored)
        );
        // Cancelled is a person having stopped this. No revert makes that stale, and carrying on
        // would be answering them.
        assert_eq!(
            both(&commissioned(0, 0, &[ItemState::Cancelled])),
            Next::Finish(Outcome::Cancelled)
        );

        // A replan already in flight is waited on, not spawned twice — the same trap the happy path
        // has its own guard for.
        assert_eq!(
            both(&view_in_round(
                &red,
                ReviewState::Done,
                RoundState {
                    round: 0,
                    max_rounds: 4,
                    replanning: true,
                    a_broken_item_may_go_round_again: true,
                    ..RoundState::default()
                }
            )),
            Next::Wait
        );
    }

    /// The sibling of `planning`, and it exists for the identical reason: between spawning the node
    /// and its items landing the queue is empty, so without it every tick would spawn another.
    #[test]
    fn a_replan_in_flight_is_waited_on_rather_than_spawned_again() {
        assert_eq!(
            both(&view_in_round(
                &[ItemState::Passed],
                ReviewState::Done,
                RoundState {
                    round: 1,
                    max_rounds: 5,
                    replanning: true,
                    ..RoundState::default()
                }
            )),
            Next::Wait
        );
    }

    /// The one thing an empty queue can mean.
    #[test]
    fn an_empty_queue_is_a_planner_that_looked_and_found_nothing() {
        // Round 0: the planner looked and found nothing. Done, as it always was.
        assert_eq!(
            both(&view_in_round(
                &[],
                ReviewState::Pending,
                RoundState {
                    max_rounds: 5,
                    ..RoundState::default()
                }
            )),
            Next::Finish(Outcome::Completed)
        );

        // Only reachable on the first round, and that is a property of the queue not being filtered
        // by round: once anything has been queued at all, this is never empty again. A round that
        // adds nothing shows up as `dry_rounds`, never as an empty queue.
    }

    /// Why the queue is read UNFILTERED, stated as the two things filtering would have broken.
    #[tokio::test]
    async fn a_new_rounds_item_is_found_past_the_finished_ones_and_keeps_its_real_ordinal() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["passed", "skipped"]).await;
        sqlx::query(
            "INSERT INTO job_nodes (job_id, node_id, ordinal, description, status, round)
             VALUES (?, 'implement', 2, 'what round 1 asked for', 'pending', 1)",
        )
        .bind(job_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE jobs SET round = 1 WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();

        let view = load_view(&pool, job_id).await.unwrap();
        assert_eq!(
            view.items.iter().map(|item| item.state).collect::<Vec<_>>(),
            vec![ItemState::Passed, ItemState::Skipped, ItemState::Pending],
            "the earlier round's items stay in the queue, terminal and walked past"
        );
        assert_eq!(view.rounds.round, 1);
        // 2, not 0. This is the number `advance` binds into
        // `SELECT description FROM job_nodes WHERE job_id = ? AND ordinal = ?`.
        assert_eq!(both(&view), Next::SpawnImplement(vec![2]));
    }

    /// A NULL `max_rounds` is "nobody asked for rounds", not "use the daemon's ceiling". Resolving it
    /// the other way would switch rounds on for every `graph:` rule already scheduled, silently.
    #[tokio::test]
    async fn a_job_with_no_round_ceiling_is_a_job_of_one_round() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["passed"]).await;

        let view = load_view(&pool, job_id).await.unwrap();
        assert_eq!(view.rounds.max_rounds, 1);
        assert_eq!(view.rounds.round, 0);
        assert_eq!(view.rounds.replanned, Replan::NotYet);
    }

    #[tokio::test]
    async fn an_unrecognised_item_status_is_unfinished_rather_than_done() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["passed", "something-new"]).await;

        let view = load_view(&pool, job_id).await.unwrap();

        // Erring toward "not finished" costs a repeated item. Erring the other way skips work the
        // job exists to do and reports it complete, which is the failure nobody sees.
        assert_eq!(both(&view), Next::SpawnImplement(vec![1]));
    }

    #[tokio::test]
    async fn losing_the_slot_parks_the_job_instead_of_failing_it() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();

        wait(&pool, job_id, "slot").await.unwrap();

        let (status, reason): (String, Option<String>) =
            sqlx::query_as("SELECT status, wait_reason FROM jobs WHERE id = ?")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "waiting");
        // The reason is stored because `waiting` now covers a budget window that will reopen and a
        // slot another run holds, and those ask opposite things of whoever reads the feed.
        assert_eq!(reason.as_deref(), Some("slot"));
    }

    /// The note has to leave with the pause it explains.
    #[tokio::test]
    async fn resuming_a_job_takes_the_pause_note_with_it() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();

        wait(&pool, job_id, "budget").await.unwrap();
        resume(&pool, job_id).await.unwrap();

        let (status, reason): (String, Option<String>) =
            sqlx::query_as("SELECT status, wait_reason FROM jobs WHERE id = ?")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "running", "a resumed job is simply running");
        assert_eq!(reason, None, "nothing is waiting, so nothing is the reason");
    }

    #[tokio::test]
    async fn a_finished_job_records_which_kind_of_ending_it_had() {
        let pool = test_pool().await;
        let broken = seed_job(&pool, "project-a", "running").await.unwrap();
        finish(&pool, broken, Outcome::GateFailed).await.unwrap();
        let unmeasured = seed_job(&pool, "project-b", "running").await.unwrap();
        finish(&pool, unmeasured, Outcome::GateErrored)
            .await
            .unwrap();

        let statuses: Vec<String> = sqlx::query_scalar("SELECT status FROM jobs ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        // Distinct in the database, not just in the enum: a reader querying jobs must still be able
        // to tell broken code from a measurement that never happened.
        assert_eq!(statuses, vec!["gate_failed", "gate_errored"]);
    }

    /// A second live job for one project is now a row the database accepts.
    #[tokio::test]
    async fn a_second_live_job_for_a_project_is_no_longer_refused_by_the_row() {
        let pool = test_pool().await;
        seed_job(&pool, "project-a", "running")
            .await
            .expect("the first job starts");

        let second = seed_job(&pool, "project-a", "running").await;

        assert!(
            second.is_ok(),
            "the row no longer holds exclusivity; the slot ceiling does"
        );
    }

    /// The seam between the pure decision and the database: `spawn_node` writes `runs.stage` and
    /// `load_view` reads it back, so a disagreement on the word "spec" would respawn it every tick.
    #[tokio::test]
    async fn an_in_flight_spec_node_is_seen_as_in_flight_and_then_as_done() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running")
            .await
            .expect("a job that has not planned yet");

        let fresh = load_view(&pool, job_id).await.unwrap();
        assert!(
            !fresh.specced && !fresh.speccing,
            "a job with no spec run has no brief and none in flight"
        );
        assert_eq!(both(&fresh), Next::SpawnSpec);

        let run_id = seed_node(&pool, job_id, "spec", "running").await;
        let running = load_view(&pool, job_id).await.unwrap();
        assert!(
            running.speccing && !running.specced,
            "a spec node in flight is speccing and not yet specced"
        );
        assert_eq!(both(&running), Next::Wait);

        sqlx::query("UPDATE runs SET status = 'completed' WHERE id = ?")
            .bind(run_id)
            .execute(&pool)
            .await
            .unwrap();
        let done = load_view(&pool, job_id).await.unwrap();
        assert!(
            done.specced && !done.speccing,
            "a spec node that finished leaves the job specced"
        );
        assert_eq!(
            both(&done),
            Next::SpawnPlan,
            "the queue is what comes after the brief"
        );
    }

    #[tokio::test]
    async fn a_finished_job_does_not_hold_the_project_slot() {
        let pool = test_pool().await;
        seed_job(&pool, "project-a", "completed")
            .await
            .expect("a job that has finished");

        // The partial index covers live statuses only. Without that, a project would be wedged
        // forever by its own first job — a worse failure than the race the index exists to stop,
        // because nothing would ever clear it.
        seed_job(&pool, "project-a", "running")
            .await
            .expect("a new job may start once the last one is done");
    }

    // ---- what a pass sees ----------------------------------------------------------------------

    /// The constant the tick iterates and the SQL a pass loads with have to name the same statuses,
    /// in both directions.
    #[test]
    fn a_live_status_is_a_status_some_pass_would_load() {
        for status in LIVE_STATUSES {
            assert!(
                LIVE_JOBS_SQL.contains(&format!("'{status}'")),
                "`{status}` is live but no pass would ever load it"
            );
        }
        // And the other direction, which is the dangerous one: SQL that loads a status the tick has
        // no arm for would drive a job nothing knows how to move.
        let loaded = LIVE_JOBS_SQL
            .split('\'')
            .skip(1)
            .step_by(2)
            .filter(|token| !token.is_empty())
            .count();
        assert_eq!(
            loaded,
            LIVE_STATUSES.len(),
            "a pass loads a status the tick does not drive: {LIVE_JOBS_SQL}"
        );
    }

    /// The same guard `LIVE_JOBS_SQL` carries: the list is spelled out by hand, so only this test
    /// holds it to `LIVE_STATUSES`; a status missing here would silently vanish from the canvas.
    #[test]
    fn the_live_listing_names_every_live_status() {
        for status in LIVE_STATUSES {
            assert!(
                LIVE_WHERE_SQL.contains(&format!("'{status}'")),
                "the live listing does not know `{status}`"
            );
        }
        let named = LIVE_WHERE_SQL
            .split('\'')
            .skip(1)
            .step_by(2)
            .filter(|token| !token.is_empty())
            .count();
        assert_eq!(
            named,
            LIVE_STATUSES.len(),
            "the listing names a status nothing drives"
        );
    }

    /// A job that ends in a status the GC does not collect keeps its worktree forever, and nothing
    /// reports it: as far as the system is concerned the job is finished and the tree is nobody's.
    #[test]
    fn every_ending_a_job_can_have_is_an_ending_the_gc_collects() {
        for status in TERMINAL_STATUSES {
            assert!(
                crate::execution::worktree::GC_CANDIDATES_SQL.contains(&format!("'{status}'")),
                "a job can end `{status}` and its worktree would never be collected"
            );
            assert!(
                !LIVE_STATUSES.contains(&status),
                "`{status}` both holds the project's slot and is collectable"
            );
        }
    }

    /// The job row has to say it is blocked on a person, not read `implementing` while the chain
    /// waits.
    #[tokio::test]
    async fn a_job_whose_node_stopped_to_ask_says_so_on_the_job() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["running"]).await;
        let run_id = seed_node(&pool, job_id, "implement", "awaiting_approval").await;
        sqlx::query("UPDATE job_nodes SET run_id = ? WHERE job_id = ?")
            .bind(run_id)
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();

        job_tick(&state, Utc::now()).await;
        assert_eq!(job_status(&pool, job_id).await, STATUS_AWAITING_APPROVAL);

        // And it goes back to what it was doing once the node moves on, rather than staying stuck
        // in a status nothing clears.
        sqlx::query("UPDATE runs SET status = 'completed' WHERE id = ?")
            .bind(run_id)
            .execute(&pool)
            .await
            .unwrap();
        job_tick(&state, Utc::now()).await;
        assert_ne!(job_status(&pool, job_id).await, STATUS_AWAITING_APPROVAL);
        // Past `running`, wherever the same pass carried it — this project configures no gate, so
        // the item is waved through to `passed` in the step after the one being tested here.
        assert_ne!(item_statuses(&pool, job_id).await[0], "running");
    }

    /// `planning` is the one status that carries meaning the job cannot rebuild. A plan node that
    /// stops to ask permission must not come back as planned-with-an-empty-queue and report
    /// itself complete.
    #[tokio::test]
    async fn a_plan_node_stopping_to_ask_does_not_cost_the_job_its_queue() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        let run_id = seed_node(&pool, job_id, "plan", "awaiting_approval").await;

        job_tick(&state, Utc::now()).await;
        assert_eq!(job_status(&pool, job_id).await, STATUS_AWAITING_APPROVAL);
        assert!(!load_view(&pool, job_id).await.unwrap().planned);

        sqlx::query("UPDATE runs SET status = 'cancelled' WHERE id = ?")
            .bind(run_id)
            .execute(&pool)
            .await
            .unwrap();
        resume(&pool, job_id).await.unwrap();

        assert_eq!(job_status(&pool, job_id).await, "running");
    }

    /// Both levels of cancellation end the job, because a stopped node leaves the tree holding
    /// edits no gate measured; neither may report the user's own decision as a failure.
    #[tokio::test]
    async fn cancelling_a_node_ends_its_job_cancelled_rather_than_failed() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["running", "pending"]).await;
        let run_id = seed_node(&pool, job_id, "implement", "cancelled").await;
        sqlx::query("UPDATE job_nodes SET run_id = ? WHERE job_id = ? AND ordinal = 0")
            .bind(run_id)
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();

        let job = load_job(&pool, job_id).await.unwrap();
        reconcile_nodes(&state, &job).await.unwrap();

        assert_eq!(
            item_statuses(&pool, job_id).await,
            vec!["cancelled", "pending"]
        );
        assert_eq!(
            both(&load_view(&pool, job_id).await.unwrap()),
            Next::Finish(Outcome::Cancelled)
        );
    }

    /// Cancelling a job is separate from cancelling a run: a job parked for the budget, or waiting
    /// for the slot, has no node to cancel and would otherwise outlast the four-hour ceiling.
    #[tokio::test]
    async fn a_parked_job_can_be_cancelled_even_though_it_has_no_node_running() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["passed", "pending"]).await;
        wait(&pool, job_id, "budget").await.unwrap();

        assert_eq!(
            cancel(&state, job_id).await.unwrap(),
            CancelOutcome::Cancelled
        );
        assert_eq!(job_status(&pool, job_id).await, STATUS_CANCELLED);
        // The item that was never started is left alone. Marking it cancelled would claim the job
        // got to it and turned back, and the gated-green one keeps its verdict.
        assert_eq!(
            item_statuses(&pool, job_id).await,
            vec!["passed", "pending"]
        );
        assert!(
            feed_kinds(&pool)
                .await
                .contains(&"job_cancelled".to_owned())
        );
    }

    /// Cancelling a job also ends the node that was parked asking for permission — and closes the
    /// door that could still have said yes to it.
    #[tokio::test]
    async fn cancelling_a_job_ends_the_node_parked_on_an_approval_and_shuts_its_door() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["passed"]).await;
        let run_id = seed_node(&pool, job_id, "review", "awaiting_approval").await;
        let proposal_id = crate::proposals::create_action_approval(
            &pool,
            run_id,
            None,
            Some("project-a"),
            "Bash",
            "the review node wanted to look around",
            Some(r#"{"command":"git branch -a"}"#),
        )
        .await
        .expect("a parked node has a proposal");

        assert_eq!(
            cancel(&state, job_id).await.unwrap(),
            CancelOutcome::Cancelled
        );

        let run_status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_ne!(
            run_status, "awaiting_approval",
            "the parked node outlived the job that owned it, and holds the project's slot"
        );

        let proposal_status: String =
            sqlx::query_scalar("SELECT status FROM proposals WHERE id = ?")
                .bind(proposal_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_ne!(
            proposal_status, "pending",
            "approving this would resume a node whose job is over"
        );
    }

    /// A live job that holds no slot is put back on one by the tick.
    #[tokio::test]
    async fn the_tick_puts_a_live_job_back_on_a_slot_it_lost() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        let owner = crate::execution::worktree::Owner::Job(job_id);
        assert_eq!(
            crate::execution::concurrency::slot_of(&pool, owner)
                .await
                .unwrap(),
            None
        );

        let job = load_job(&pool, job_id).await.unwrap();
        reclaim_the_slot(&state, &job).await;

        assert_eq!(
            crate::execution::concurrency::slot_of(&pool, owner)
                .await
                .unwrap(),
            Some(0)
        );

        // And again, because `claim` is idempotent per owner: a second pass must not take a second
        // number, or every tick would spend one until the ceiling refused the project's next start.
        reclaim_the_slot(&state, &job).await;
        assert_eq!(
            crate::execution::concurrency::slots_in_flight(&pool)
                .await
                .unwrap(),
            1
        );
    }

    /// Every ending gives the slot back, and `retire` is the one place that does it.
    #[tokio::test]
    async fn retiring_a_job_gives_its_concurrency_slot_back() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        let owner = crate::execution::worktree::Owner::Job(job_id);
        crate::execution::concurrency::claim(&pool, "project-a", owner)
            .await
            .unwrap();

        retire(&pool, job_id, STATUS_CANCELLED).await.unwrap();

        assert_eq!(
            crate::execution::concurrency::slot_of(&pool, owner)
                .await
                .unwrap(),
            None
        );
    }

    /// "I stopped it" and "it had already finished" are different answers to the question the user
    /// just asked, so the second one is not reported as success.
    #[tokio::test]
    async fn cancelling_a_job_that_is_already_over_says_so() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let done = seed_job(&pool, "project-a", "completed").await.unwrap();

        assert_eq!(cancel(&state, done).await.unwrap(), CancelOutcome::NotLive);
        assert_eq!(job_status(&pool, done).await, "completed");
        assert_eq!(
            cancel(&state, 9_999).await.unwrap(),
            CancelOutcome::NotFound
        );
    }

    /// `status` says where an item got to, `gate_status` says whether anything measured it: an
    /// item reading `passed` with no gate status was never measured.
    #[tokio::test]
    async fn a_jobs_detail_carries_its_queue_and_says_which_items_were_measured() {
        let pool = test_pool().await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_worktree(&pool, job_id, worktree.path()).await;
        seed_items(&pool, job_id, &["passed", "passed"]).await;
        sqlx::query("UPDATE job_nodes SET gate_status = 'passed' WHERE job_id = ? AND ordinal = 1")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();

        let detail = detail(&pool, job_id)
            .await
            .unwrap()
            .expect("the job exists");

        assert_eq!(detail.job.status, "running");
        assert_eq!(detail.items.len(), 2);
        assert_eq!(detail.items[0].gate_status, None);
        assert_eq!(detail.items[1].gate_status.as_deref(), Some("passed"));
        assert_eq!(detail.branch.as_deref(), Some("nucleos/job"));
        assert!(detail.items[0].ordinal < detail.items[1].ordinal);
    }

    /// Which round an item came from has to travel, because nothing else in the view carries it.
    #[tokio::test]
    async fn a_jobs_detail_says_which_round_each_item_came_from() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["passed", "passed", "pending"]).await;
        sqlx::query("UPDATE job_nodes SET round = 1 WHERE job_id = ? AND ordinal = 2")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE jobs SET round = 1, max_rounds = 4 WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();

        let detail = detail(&pool, job_id)
            .await
            .unwrap()
            .expect("the job exists");

        assert_eq!((detail.job.round, detail.job.max_rounds), (1, 4));
        let rounds: Vec<i64> = detail.items.iter().map(|item| item.round).collect();
        assert_eq!(rounds, vec![0, 0, 1]);
        // The point of the field, stated as what it is not: the ordinals do not say this.
        let ordinals: Vec<i64> = detail.items.iter().map(|item| item.ordinal).collect();
        assert_eq!(ordinals, vec![0, 1, 2]);
    }

    /// A job of today reads as one round of one, not as round zero of nothing.
    #[tokio::test]
    async fn a_job_without_rounds_lists_as_a_single_round() {
        let pool = test_pool().await;
        seed_job(&pool, "project-a", "running").await.unwrap();

        let listed = list(&pool, Some("project-a"), 20).await.unwrap();

        assert_eq!((listed[0].round, listed[0].max_rounds), (0, 1));
    }

    /// Finished jobs stay in the listing: one stopped for the budget or the clock is the one
    /// worth looking at.
    #[tokio::test]
    async fn the_listing_keeps_the_jobs_that_already_ended() {
        let pool = test_pool().await;
        let old = seed_job(&pool, "project-a", "completed").await.unwrap();
        let live = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_job(&pool, "project-b", "running").await.unwrap();

        let mine = list(&pool, Some("project-a"), 20).await.unwrap();
        assert_eq!(
            mine.iter().map(|job| job.id).collect::<Vec<_>>(),
            vec![live, old],
            "newest first, and the finished one is still there"
        );
        assert_eq!(list(&pool, None, 20).await.unwrap().len(), 3);
    }

    /// The canvas draws a slot, and this ties it to the job holding it. A finished job has already
    /// given its slot back, so it reports `None`.
    #[tokio::test]
    async fn a_jobs_summary_carries_the_slot_it_holds_and_drops_it_when_it_ends() {
        let pool = test_pool().await;
        let live = seed_job(&pool, "project-a", "running").await.unwrap();
        let done = seed_job(&pool, "project-a", "completed").await.unwrap();
        crate::execution::concurrency::claim(
            &pool,
            "project-a",
            crate::execution::worktree::Owner::Job(live),
        )
        .await
        .unwrap();

        let listed = list(&pool, Some("project-a"), 20).await.unwrap();

        let live_row = listed.iter().find(|row| row.id == live).unwrap();
        let done_row = listed.iter().find(|row| row.id == done).unwrap();
        assert_eq!(live_row.slot, Some(0));
        assert_eq!(done_row.slot, None);
    }

    /// Job ids and run ids come from different sequences and collide constantly. A join on the id
    /// alone would hand this job the slot belonging to the run that shares its number.
    #[tokio::test]
    async fn a_job_does_not_borrow_the_slot_of_the_run_with_its_number() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        crate::execution::concurrency::claim(
            &pool,
            "project-a",
            crate::execution::worktree::Owner::Run(job_id),
        )
        .await
        .unwrap();

        let listed = list(&pool, Some("project-a"), 20).await.unwrap();

        assert_eq!(
            listed[0].slot, None,
            "that slot is the run's, not this job's"
        );
    }

    /// The listing's ceiling of 20 is a window onto history. A live job outside it is precisely
    /// what the canvas needs in order to describe a slot, and precisely the case the window hides.
    #[tokio::test]
    async fn the_live_listing_reaches_a_live_job_the_recent_window_would_hide() {
        let pool = test_pool().await;
        let old_live = seed_job(&pool, "project-a", "running").await.unwrap();
        for _ in 0..25 {
            seed_job(&pool, "project-b", "completed").await.unwrap();
        }

        let recent = list(&pool, None, 20).await.unwrap();
        assert!(
            !recent.iter().any(|row| row.id == old_live),
            "the setup did not push the live job out of the window"
        );

        let live = list_live(&pool, None, crate::execution::concurrency::LIVE_LIST_LIMIT)
            .await
            .unwrap();
        assert!(live.iter().any(|row| row.id == old_live));
    }

    /// Only the live ones, and "live" is the same list the slot sweep spares.
    #[tokio::test]
    async fn the_live_listing_carries_nothing_terminal() {
        let pool = test_pool().await;
        seed_job(&pool, "project-a", "completed").await.unwrap();
        seed_job(&pool, "project-a", "cancelled").await.unwrap();
        let alive = seed_job(&pool, "project-a", "waiting").await.unwrap();

        let live = list_live(&pool, None, crate::execution::concurrency::LIVE_LIST_LIMIT)
            .await
            .unwrap();

        assert_eq!(live.len(), 1);
        assert_eq!(live[0].id, alive);
    }

    // ---- resolving a request into a start ------------------------------------------------------

    fn summary(
        project_id: &str,
        mode: crate::governance::autopilot::Mode,
        root: Option<&str>,
    ) -> crate::governance::autopilot::ProjectSummary {
        crate::governance::autopilot::ProjectSummary {
            project_id: project_id.to_string(),
            mode,
            project_root: root.map(str::to_string),
            pending: 0,
            classes_ready: 0,
            classes_total: 0,
            withheld_classes_ready: 0,
            promotable: false,
            open_review_items: 0,
            open_proposals: 0,
            open_shadow_decisions: 0,
            wip_limit: None,
            queue_full: false,
            last_gate: None,
            last_gate_at: None,
            remote: None,
        }
    }

    /// The whole refusal table, with no database in sight.
    #[test]
    fn a_job_request_resolves_or_refuses_with_its_own_reason() {
        use crate::governance::autopilot::Mode;
        let roster = vec![
            summary("off", Mode::Off, Some("/repos/off")),
            summary("shadow", Mode::Shadow, Some("/repos/shadow")),
            summary("rootless", Mode::Active, None),
            summary("live", Mode::Active, Some("/repos/live")),
        ];

        assert_eq!(
            resolve_start(&roster, "nao-existe"),
            Err(StartRefusal::UnknownProject)
        );
        assert_eq!(
            resolve_start(&roster, "off"),
            Err(StartRefusal::NotActive(Mode::Off))
        );
        assert_eq!(
            resolve_start(&roster, "shadow"),
            Err(StartRefusal::NotActive(Mode::Shadow)),
            "shadow is plan-only, so it is a refusal and never a mode a job falls back to"
        );
        assert_eq!(
            resolve_start(&roster, "rootless"),
            Err(StartRefusal::NoRoot)
        );
        assert_eq!(
            resolve_start(&roster, "live"),
            Ok(ResolvedStart {
                project_root: "/repos/live".to_string()
            })
        );

        // The two refusals that share a status code still have to be told apart by the person
        // reading them, or "422" is all the answer they get.
        assert!(
            StartRefusal::NotActive(Mode::Shadow)
                .reason("live")
                .contains("shadow")
        );
        assert!(
            StartRefusal::NotActive(Mode::Off)
                .reason("live")
                .contains("off")
        );
        assert_ne!(
            StartRefusal::NotActive(Mode::Shadow).reason("live"),
            StartRefusal::NotActive(Mode::Off).reason("live")
        );
    }

    // ---- the whole walk ------------------------------------------------------------------------

    /// A repository with a real gate, so a walk measures something rather than waving items
    /// through. The gate commands are `git`, which runs everywhere this daemon does.
    pub(super) fn walkable_repo(
        prefix: &str,
        gate: &str,
    ) -> (tempfile::TempDir, std::path::PathBuf) {
        let container = crate::execution::git_exec::testkit::space_free_tempdir(prefix);
        let repo = container.path().join("repo");
        std::fs::create_dir_all(&repo).expect("create repository directory");
        for args in [
            vec!["init"],
            vec!["config", "user.email", "test@x"],
            vec!["config", "user.name", "test"],
        ] {
            assert!(git_ok(&repo, &args));
        }
        std::fs::write(repo.join("seed.txt"), "seed\n").expect("seed the repository");
        for args in [vec!["add", "-A"], vec!["commit", "-m", "seed"]] {
            assert!(git_ok(&repo, &args));
        }
        // The gate, where a job reads it: the project's state directory under a stand-in home
        // that lives in the same container (see `with_home`). Written for both ids these walks use,
        // since the rules are keyed by the project and not by the folder.
        for project_id in ["nucleos", "project-a"] {
            crate::project::rules::testing::publish_rules(
                project_id,
                &format!("gate_command: {gate}\nschedules: []\n"),
            );
            crate::project::state::write_for_test(
                &container.path().join(WALK_HOME),
                project_id,
                crate::project::state::AUTOPILOT_FILE,
                &format!("gate_command: {gate}\nschedules: []\n"),
            );
        }
        (container, repo)
    }

    /// The stand-in for `~/.nucleos` inside a [`walkable_repo`]'s container.
    pub(super) const WALK_HOME: &str = "nucleos-home";

    /// `state`, reading project state from the stand-in home [`walkable_repo`] wrote the gate into.
    pub(super) fn with_home(mut state: AppState, container: &tempfile::TempDir) -> AppState {
        state.machine_config_root = Some(container.path().join(WALK_HOME));
        state
    }

    fn git_ok(repo: &std::path::Path, args: &[&str]) -> bool {
        std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .expect("run git")
            .status
            .success()
    }

    /// The merge has landed on the job's branch; if the item's `merging` status cannot be written,
    /// the job must stop instead of carrying on over a row that never learned of it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_merge_whose_status_cannot_be_written_stops_the_job() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = walkable_repo("nucleos-job-merge-stop-", "git --version");
        let trees = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(trees.path());
        let pool = test_pool().await;
        let job_id = seed_job_in(&pool, "nucleos", "running", &repo.to_string_lossy(), None)
            .await
            .unwrap();
        let job_tree = crate::execution::worktree::create(
            &repo,
            crate::execution::worktree::Owner::Job(job_id),
        )
        .await
        .expect("the job's checkout");
        crate::execution::worktree::record(
            &pool,
            crate::execution::worktree::Owner::Job(job_id),
            "nucleos",
            &repo.to_string_lossy(),
            &job_tree.path.to_string_lossy(),
            &job_tree.branch,
            job_tree.base_sha.as_deref(),
        )
        .await
        .unwrap();
        seed_items(&pool, job_id, &["implemented"]).await;
        let item_id: i64 = sqlx::query_scalar("SELECT id FROM job_nodes WHERE job_id = ?")
            .bind(job_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        let base = crate::execution::worktree::head_sha(&job_tree.path)
            .await
            .unwrap();
        let tree = crate::execution::worktree::adopt_or_create_at(
            "nucleos",
            &repo,
            crate::execution::worktree::Owner::Item(item_id),
            Some(&base),
        )
        .await
        .expect("the item's checkout");
        crate::execution::worktree::record(
            &pool,
            crate::execution::worktree::Owner::Item(item_id),
            "project-a",
            &repo.to_string_lossy(),
            &tree.path.to_string_lossy(),
            &tree.branch,
            tree.base_sha.as_deref(),
        )
        .await
        .expect("record the item's checkout");
        std::fs::write(tree.path.join("work.txt"), "work\n").expect("write the item's work");

        sqlx::query(
            "CREATE TRIGGER refuse_item_status BEFORE UPDATE OF status ON job_nodes
             BEGIN SELECT RAISE(ABORT, 'status writes refused'); END",
        )
        .execute(&pool)
        .await
        .unwrap();

        let state = test_state(pool.clone()).await;
        let state = with_home(state, &_container);
        assert_eq!(
            merge_item(&state, &load_job(&pool, job_id).await.unwrap(), 0).await,
            Pass::Stopped,
            "a merge whose status was not recorded must not let the job carry on"
        );
        let status: String = sqlx::query_scalar("SELECT status FROM job_nodes WHERE id = ?")
            .bind(item_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "implemented");
    }

    /// A merge that landed but was never marked is entered again on the next pass. The base
    /// recorded BEFORE the merge must survive: a red gate's revert would otherwise reset to the
    /// post-merge HEAD and keep the rejected commits.
    #[tokio::test(flavor = "current_thread")]
    async fn a_second_pass_over_a_landed_merge_keeps_the_base_recorded_before_it() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = walkable_repo("nucleos-job-merge-rebase-", "git --version");
        let trees = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(trees.path());
        let pool = test_pool().await;
        let job_id = seed_job_in(&pool, "nucleos", "running", &repo.to_string_lossy(), None)
            .await
            .unwrap();
        let job_tree = crate::execution::worktree::create(
            &repo,
            crate::execution::worktree::Owner::Job(job_id),
        )
        .await
        .expect("the job's checkout");
        crate::execution::worktree::record(
            &pool,
            crate::execution::worktree::Owner::Job(job_id),
            "nucleos",
            &repo.to_string_lossy(),
            &job_tree.path.to_string_lossy(),
            &job_tree.branch,
            job_tree.base_sha.as_deref(),
        )
        .await
        .unwrap();
        seed_items(&pool, job_id, &["implemented"]).await;
        let item_id: i64 = sqlx::query_scalar("SELECT id FROM job_nodes WHERE job_id = ?")
            .bind(job_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        let before = crate::execution::worktree::head_sha(&job_tree.path)
            .await
            .unwrap();
        let tree = crate::execution::worktree::adopt_or_create_at(
            "nucleos",
            &repo,
            crate::execution::worktree::Owner::Item(item_id),
            Some(&before),
        )
        .await
        .expect("the item's checkout");
        crate::execution::worktree::record(
            &pool,
            crate::execution::worktree::Owner::Item(item_id),
            "project-a",
            &repo.to_string_lossy(),
            &tree.path.to_string_lossy(),
            &tree.branch,
            tree.base_sha.as_deref(),
        )
        .await
        .expect("record the item's checkout");
        std::fs::write(tree.path.join("work.txt"), "work\n").expect("write the item's work");

        sqlx::query(
            "CREATE TRIGGER refuse_item_status BEFORE UPDATE OF status ON job_nodes
             BEGIN SELECT RAISE(ABORT, 'status writes refused'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let state = test_state(pool.clone()).await;
        let state = with_home(state, &_container);
        assert_eq!(
            merge_item(&state, &load_job(&pool, job_id).await.unwrap(), 0).await,
            Pass::Stopped
        );
        sqlx::query("DROP TRIGGER refuse_item_status")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            merge_item(&state, &load_job(&pool, job_id).await.unwrap(), 0).await,
            Pass::Continued
        );
        let base: Option<String> =
            sqlx::query_scalar("SELECT merge_base_sha FROM job_nodes WHERE id = ?")
                .bind(item_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(base.as_deref(), Some(before.as_str()));
    }

    /// Undoing a red merge takes back that merge and nothing else.
    #[tokio::test(flavor = "current_thread")]
    async fn reverting_a_red_merge_leaves_the_other_items_work_on_the_branch() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = walkable_repo("nucleos-job-merge-", "git --version");
        let trees = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(trees.path());
        let pool = test_pool().await;
        let job_id = seed_job_in(&pool, "nucleos", "running", &repo.to_string_lossy(), None)
            .await
            .unwrap();

        // The job's own checkout, on the job's branch. This is what the merges land in.
        let job_tree = crate::execution::worktree::create(
            &repo,
            crate::execution::worktree::Owner::Job(job_id),
        )
        .await
        .expect("the job's checkout");
        crate::execution::worktree::record(
            &pool,
            crate::execution::worktree::Owner::Job(job_id),
            "nucleos",
            &repo.to_string_lossy(),
            &job_tree.path.to_string_lossy(),
            &job_tree.branch,
            job_tree.base_sha.as_deref(),
        )
        .await
        .unwrap();

        // Ordinal 0 is the one that will go red, ordinal 1 the one that must survive it.
        seed_items(&pool, job_id, &["implemented", "implemented"]).await;
        let items: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM job_nodes WHERE job_id = ? AND ordinal IS NOT NULL ORDER BY ordinal",
        )
        .bind(job_id)
        .fetch_all(&pool)
        .await
        .unwrap();

        // Each item works in a checkout of its own, born where the job's branch stands, writes one
        // file there — and LEAVES IT UNCOMMITTED, which is what an implement node is told to do
        // and therefore what production actually produces.
        for (item_id, file) in [(items[0], "red.txt"), (items[1], "green.txt")] {
            let base = crate::execution::worktree::head_sha(&job_tree.path)
                .await
                .unwrap();
            let tree = crate::execution::worktree::adopt_or_create_at(
                "nucleos",
                &repo,
                crate::execution::worktree::Owner::Item(item_id),
                Some(&base),
            )
            .await
            .expect("the item's checkout");
            // Recorded, as `create_run_with` records it in production: the merge finds the checkout
            // to commit through this row, and an item whose tree is not on record has none.
            crate::execution::worktree::record(
                &pool,
                crate::execution::worktree::Owner::Item(item_id),
                "project-a",
                &repo.to_string_lossy(),
                &tree.path.to_string_lossy(),
                &tree.branch,
                tree.base_sha.as_deref(),
            )
            .await
            .expect("record the item's checkout");
            std::fs::write(tree.path.join(file), "work\n").expect("write the item's work");
        }

        // The green one lands first, and is kept.
        let state = test_state(pool.clone()).await;
        let state = with_home(state, &_container);
        assert_eq!(
            merge_item(&state, &load_job(&pool, job_id).await.unwrap(), 1).await,
            Pass::Continued
        );
        assert!(job_tree.path.join("green.txt").exists());

        // Then the red one lands, on top of it.
        assert_eq!(
            merge_item(&state, &load_job(&pool, job_id).await.unwrap(), 0).await,
            Pass::Continued
        );
        assert!(job_tree.path.join("red.txt").exists());

        // And is undone.
        let target = revert_point(&pool, &load_job(&pool, job_id).await.unwrap(), 0)
            .await
            .expect("a red merge knows where it started");
        crate::execution::worktree::revert_to(&job_tree.path, &target)
            .await
            .expect("put the branch back");

        assert!(
            !job_tree.path.join("red.txt").exists(),
            "the rejected merge is still on the branch"
        );
        assert!(
            job_tree.path.join("green.txt").exists(),
            "undoing item 0 took item 1's merge with it — which is what reverting by ordinal does"
        );
    }

    /// A job whose two items are both merged into its branch, item 0 (`red.txt`) after item 1
    /// (`green.txt`), so ordinals are the reverse of merge order. The caller holds
    /// `test_env_lock()` before calling and while it uses the result.
    struct MergedJob {
        _env: WorktreeRootEnv,
        _trees: tempfile::TempDir,
        _container: tempfile::TempDir,
        pool: sqlx::SqlitePool,
        state: AppState,
        job_id: i64,
        tree: std::path::PathBuf,
    }

    async fn a_job_with_two_merged_items() -> MergedJob {
        let (container, repo) = walkable_repo("nucleos-job-red-merge-", "git --version");
        let trees = tempfile::tempdir().expect("worktree root");
        let env = WorktreeRootEnv::set(trees.path());
        let pool = test_pool().await;
        let job_id = seed_job_in(&pool, "nucleos", "running", &repo.to_string_lossy(), None)
            .await
            .unwrap();

        // The job's own checkout, on the job's branch. This is what the merges land in.
        let job_tree = crate::execution::worktree::create(
            &repo,
            crate::execution::worktree::Owner::Job(job_id),
        )
        .await
        .expect("the job's checkout");
        crate::execution::worktree::record(
            &pool,
            crate::execution::worktree::Owner::Job(job_id),
            "nucleos",
            &repo.to_string_lossy(),
            &job_tree.path.to_string_lossy(),
            &job_tree.branch,
            job_tree.base_sha.as_deref(),
        )
        .await
        .unwrap();

        seed_items(&pool, job_id, &["implemented", "implemented"]).await;
        let items: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM job_nodes WHERE job_id = ? AND ordinal IS NOT NULL ORDER BY ordinal",
        )
        .bind(job_id)
        .fetch_all(&pool)
        .await
        .unwrap();

        // Each item's work is left uncommitted in a checkout of its own, as an implement node
        // leaves it.
        for (item_id, file) in [(items[0], "red.txt"), (items[1], "green.txt")] {
            let base = crate::execution::worktree::head_sha(&job_tree.path)
                .await
                .unwrap();
            let tree = crate::execution::worktree::adopt_or_create_at(
                "nucleos",
                &repo,
                crate::execution::worktree::Owner::Item(item_id),
                Some(&base),
            )
            .await
            .expect("the item's checkout");
            crate::execution::worktree::record(
                &pool,
                crate::execution::worktree::Owner::Item(item_id),
                "project-a",
                &repo.to_string_lossy(),
                &tree.path.to_string_lossy(),
                &tree.branch,
                tree.base_sha.as_deref(),
            )
            .await
            .expect("record the item's checkout");
            std::fs::write(tree.path.join(file), "work\n").expect("write the item's work");
        }

        let state = test_state(pool.clone()).await;
        let state = with_home(state, &container);
        // The green one lands first, then the red one on top of it.
        for ordinal in [1, 0] {
            assert_eq!(
                merge_item(&state, &load_job(&pool, job_id).await.unwrap(), ordinal).await,
                Pass::Continued
            );
        }
        assert!(job_tree.path.join("green.txt").exists());
        assert!(job_tree.path.join("red.txt").exists());

        MergedJob {
            _env: env,
            _trees: trees,
            _container: container,
            pool,
            state,
            job_id,
            tree: job_tree.path,
        }
    }

    /// What taking item 0's merge back must have done to the job's branch, and nothing more.
    fn assert_only_the_red_merge_was_taken_back(tree: &std::path::Path) {
        assert!(
            !tree.join("red.txt").exists(),
            "the rejected merge is still on the branch"
        );
        assert!(
            tree.join("green.txt").exists(),
            "undoing item 0 took item 1's merge with it"
        );
    }

    /// A merged item that goes red with a retry left is taken OFF the job branch, and asked for
    /// again.
    #[tokio::test(flavor = "current_thread")]
    async fn a_merged_item_gated_red_with_a_retry_left_is_taken_off_the_job_branch() {
        let _lock = crate::execution::worktree::test_env_lock();
        let job = a_job_with_two_merged_items().await;
        sqlx::query("UPDATE jobs SET gate_retries = 1 WHERE id = ?")
            .bind(job.job_id)
            .execute(&job.pool)
            .await
            .unwrap();
        let row = load_job(&job.pool, job.job_id).await.unwrap();

        let step = record_gate(&job.state, &row, 0, red_gate()).await;

        assert_eq!(step, Pass::Continued);
        assert_only_the_red_merge_was_taken_back(&job.tree);
        let (status, attempts): (String, i64) = sqlx::query_as(
            "SELECT status, gate_attempts FROM job_nodes WHERE job_id = ? AND ordinal = 0",
        )
        .bind(job.job_id)
        .fetch_one(&job.pool)
        .await
        .unwrap();
        assert_eq!((status.as_str(), attempts), ("gate_failed", 1));

        // Item 1 has been gated green in the meantime, as the queue would have done.
        sqlx::query("UPDATE job_nodes SET status = 'passed' WHERE job_id = ? AND ordinal = 1")
            .bind(job.job_id)
            .execute(&job.pool)
            .await
            .unwrap();
        assert_eq!(
            both(&load_view(&job.pool, job.job_id).await.unwrap()),
            Next::SpawnImplement(vec![0]),
            "the queue has to come back to the same item"
        );
    }

    /// Out of retries, the same reset happens and the item is over: `gate_failed`, and a lesson
    /// queued for the distiller.
    #[tokio::test(flavor = "current_thread")]
    async fn a_merged_item_gated_red_out_of_retries_is_reverted_then_gate_failed() {
        let _lock = crate::execution::worktree::test_env_lock();
        let job = a_job_with_two_merged_items().await;
        sqlx::query("UPDATE jobs SET gate_retries = 0 WHERE id = ?")
            .bind(job.job_id)
            .execute(&job.pool)
            .await
            .unwrap();
        let row = load_job(&job.pool, job.job_id).await.unwrap();

        let step = record_gate(&job.state, &row, 0, red_gate()).await;

        assert_eq!(step, Pass::Continued);
        assert_only_the_red_merge_was_taken_back(&job.tree);
        let (status, attempts): (String, i64) = sqlx::query_as(
            "SELECT status, gate_attempts FROM job_nodes WHERE job_id = ? AND ordinal = 0",
        )
        .bind(job.job_id)
        .fetch_one(&job.pool)
        .await
        .unwrap();
        assert_eq!((status.as_str(), attempts), ("gate_failed", 1));
        assert_eq!(
            item_state_from(&status, attempts, 0),
            ItemState::GateFailed,
            "no retry is left, so this is the end of the item"
        );
        let queued: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM distill_queue WHERE job_id = ? AND cause = ?")
                .bind(job.job_id)
                .bind(crate::distill::Cause::RunExhausted.as_str())
                .fetch_one(&job.pool)
                .await
                .unwrap();
        assert_eq!(queued, 1, "an exhausted item is a lesson for the distiller");
    }

    /// A job restarted while an item reads `reverted` finishes the settle and moves on.
    #[tokio::test(flavor = "current_thread")]
    async fn a_job_restarted_with_an_item_reverted_settles_it_and_moves_on() {
        let _lock = crate::execution::worktree::test_env_lock();
        let job = a_job_with_two_merged_items().await;
        sqlx::query(
            "UPDATE job_nodes SET status = 'reverted', gate_status = 'failed', gate_attempts = 1
             WHERE job_id = ? AND ordinal = 0",
        )
        .bind(job.job_id)
        .execute(&job.pool)
        .await
        .unwrap();
        assert!(
            job.tree.join("red.txt").exists(),
            "the premise: the branch was not yet put back when the daemon died"
        );

        let step = advance(
            &job.state,
            &load_job(&job.pool, job.job_id).await.unwrap(),
            Utc::now(),
        )
        .await;

        assert_eq!(
            step,
            Pass::Continued,
            "a restart must not stall on the item"
        );
        assert_only_the_red_merge_was_taken_back(&job.tree);
        assert_eq!(item_statuses(&job.pool, job.job_id).await[0], "gate_failed");
        assert_ne!(
            both(&load_view(&job.pool, job.job_id).await.unwrap()),
            Next::SettleRevert { ordinal: 0 },
            "settled once is settled"
        );
    }

    /// A job nobody scheduled: no rule on the row, and no rule in the line a person reads.
    #[tokio::test(flavor = "current_thread")]
    async fn a_job_with_no_rule_invents_none_in_the_record_nor_in_the_feed() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = walkable_repo("nucleos-job-norule-", "git --version");
        let root = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(root.path());
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let state = with_home(state, &_container);

        let started = start(
            &state,
            &StartRequest {
                project_id: "nucleos",
                project_root: &repo.to_string_lossy(),
                rule_name: None,
                prompt: "build the thing",
                max_items: 3,
                gate_each: true,
                review: true,
                gate_retries: 0,
                head_sha: None,
                max_rounds: None,
                budget_usd: None,
                team_id: None,
                workflow: None,
            },
        )
        .await;

        let JobStart::Started(job_id) = started else {
            panic!("a job with no rule must still start");
        };

        let rule_name: Option<String> =
            sqlx::query_scalar("SELECT rule_name FROM jobs WHERE id = ?")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            rule_name, None,
            "no rule asked for this job, so the column has to say so rather than carry a sentinel"
        );

        let (line, subject): (String, Option<String>) = sqlx::query_as(
            "SELECT summary, subject FROM feed WHERE kind = 'job_started' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(subject, Some(format!("job:{job_id}")));
        assert!(
            !line.contains("rule"),
            "a job with no rule must not name one: {line}"
        );
        // The positive half, without which the assertion above would pass on an empty line.
        assert!(
            line.starts_with(&format!("job {job_id} started on ")),
            "the line still has to say what started and where: {line}"
        );
    }

    /// Points worktree provisioning at a root of the test's own, and switches the disk floor off.
    pub(super) struct WorktreeRootEnv {
        root: Option<std::ffi::OsString>,
        floor: Option<std::ffi::OsString>,
    }
    impl WorktreeRootEnv {
        pub(super) fn set(path: &std::path::Path) -> Self {
            let root = std::env::var_os("NUCLEOS_WORKTREE_ROOT");
            let floor = std::env::var_os("NUCLEOS_MIN_FREE_DISK_GB");
            unsafe {
                std::env::set_var("NUCLEOS_WORKTREE_ROOT", path);
                std::env::set_var("NUCLEOS_MIN_FREE_DISK_GB", "0");
            }
            Self { root, floor }
        }
    }
    impl Drop for WorktreeRootEnv {
        fn drop(&mut self) {
            for (name, previous) in [
                ("NUCLEOS_WORKTREE_ROOT", &self.root),
                ("NUCLEOS_MIN_FREE_DISK_GB", &self.floor),
            ] {
                unsafe {
                    match previous {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    /// Lets the node a pass started finish before the next pass reads its status.
    async fn settle(state: &AppState, job_id: i64) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        loop {
            let running: Vec<(i64, Option<String>, Option<i64>)> = sqlx::query_as(
                "SELECT id, stage, item_id FROM runs
                  WHERE job_id = ? AND status = 'running' ORDER BY id",
            )
            .bind(job_id)
            .fetch_all(&state.pool)
            .await
            .unwrap();
            if running.is_empty() {
                return;
            }
            if std::time::Instant::now() >= deadline {
                let named = running
                    .iter()
                    .map(|(id, stage, item)| {
                        let stage = stage.as_deref().unwrap_or("no stage");
                        match item {
                            Some(item) => format!("run {id} ({stage}, item {item})"),
                            None => format!("run {id} ({stage})"),
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                panic!("a node never finished: {named} still running after two minutes");
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// What one walk cost, in the two units that matter.
    #[derive(Debug)]
    struct Walk {
        ending: String,
        /// Every pass the daemon made, which is the wall-clock term the tick dominates.
        passes: usize,
        /// The passes that started at least one implement node: how many rounds of WRITING the
        /// queue took. This is the number a ceiling of two is supposed to shrink.
        writing: usize,
        /// How many implement nodes each item cost, by ordinal; a two is an item asked again.
        attempts: Vec<i64>,
        /// The passes that ended with the job `waiting`, each with its reason; `walk_measured` refuses a walk with any.
        parked: Vec<String>,
    }

    async fn walk_counting(state: &AppState, job_id: i64) -> Walk {
        let started = |pool: sqlx::SqlitePool| async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM runs WHERE job_id = ? AND stage = 'implement'",
            )
            .bind(job_id)
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        let mut writing = 0;
        let mut parked = Vec::new();
        for pass in 1..=40 {
            let before = started(state.pool.clone()).await;
            job_tick(state, Utc::now()).await;
            settle(state, job_id).await;
            if started(state.pool.clone()).await > before {
                writing += 1;
            }
            let status = job_status(&state.pool, job_id).await;
            if status == "waiting" {
                parked.push(format!(
                    "pass {pass}: {}",
                    why_it_stands(&state.pool, job_id).await
                ));
            }
            if !LIVE_STATUSES.contains(&status.as_str()) {
                let attempts = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM runs
                      WHERE job_id = ? AND stage = 'implement' AND item_id IS NOT NULL
                      GROUP BY item_id ORDER BY item_id",
                )
                .bind(job_id)
                .fetch_all(&state.pool)
                .await
                .unwrap();
                return Walk {
                    ending: status,
                    passes: pass,
                    writing,
                    attempts,
                    parked,
                };
            }
        }
        panic!(
            "the job never reached an ending; last {} ({} of 40 passes ended parked)",
            why_it_stands(&state.pool, job_id).await,
            parked.len()
        );
    }

    /// Why a job is standing still, in words a failing assertion can print.
    async fn why_it_stands(pool: &sqlx::SqlitePool, job_id: i64) -> String {
        let (status, reason): (String, Option<String>) =
            sqlx::query_as("SELECT status, wait_reason FROM jobs WHERE id = ?")
                .bind(job_id)
                .fetch_one(pool)
                .await
                .unwrap();
        let lines: Vec<(String, String)> = sqlx::query_as(
            "SELECT kind, summary FROM feed
              WHERE kind IN ('job_waiting', 'worktree_provision_failed')
              ORDER BY id DESC LIMIT 3",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        let lines = if lines.is_empty() {
            "none".to_owned()
        } else {
            lines
                .iter()
                .map(|(kind, summary)| format!("[{kind}] {summary}"))
                .collect::<Vec<_>>()
                .join("; ")
        };
        format!(
            "status {status}, wait_reason {}, feed: {lines}",
            reason.as_deref().unwrap_or("none")
        )
    }

    /// A team of one, and a job it directs, over a real repository.
    async fn start_directed_job(
        state: &AppState,
        runner: &crate::execution::runner::FakeCommandRunner,
        repo: &std::path::Path,
        plan: &str,
        max_parallel: i64,
        gate_retries: i64,
    ) -> i64 {
        seed_agent(&state.pool, "ana", "everything", "you are careful").await;
        seed_crew(&state.pool, "crew", "ana", &[]).await;
        sqlx::query("UPDATE teams SET max_parallel = ? WHERE id = 'crew'")
            .bind(max_parallel)
            .execute(&state.pool)
            .await
            .unwrap();

        *runner.plan_to_write.lock().unwrap() = Some(plan.to_owned());
        let root = repo.to_string_lossy().into_owned();
        let head_sha = crate::repo_trigger::current_branch_sha(repo, "HEAD", false).await;
        let job_id = crate::execution::job::start(
            state,
            &StartRequest {
                project_id: "project-a",
                project_root: &root,
                rule_name: Some("nightly"),
                prompt: "advance the backlog",
                max_items: 5,
                gate_each: true,
                // Off: a review node is one more pass in both configurations, so it cancels out of
                // the comparison while adding a node to every walk.
                review: false,
                gate_retries,
                head_sha: head_sha.as_deref(),
                max_rounds: None,
                budget_usd: None,
                team_id: Some("crew"),
                workflow: None,
            },
        )
        .await;
        match job_id {
            crate::execution::job::JobStart::Started(job_id) => job_id,
            other => panic!("the directed job did not start: {other:?}"),
        }
    }

    /// The plan three scripted items produce. Items 1 and 2 both declare `a.rs`, so the fold may
    /// never start them together; item 3 declares `b.rs` and may run beside either.
    const THREE_ITEMS: &str = r#"{"items":[
        {"description":"ITEM-ONE: write alpha","files":["a.rs"],"depends_on":[],"agent_id":"ana"},
        {"description":"ITEM-TWO: rewrite alpha","files":["a.rs"],"depends_on":[],"agent_id":"ana"},
        {"description":"ITEM-THREE: write beta","files":["b.rs"],"depends_on":[],"agent_id":"ana"}
    ]}"#;

    fn three_scripted_agents() -> Vec<(String, String, String)> {
        vec![
            (
                "ITEM-ONE".to_owned(),
                "a.rs".to_owned(),
                "alpha\n".to_owned(),
            ),
            (
                "ITEM-TWO".to_owned(),
                "a.rs".to_owned(),
                "alpha, again\n".to_owned(),
            ),
            (
                "ITEM-THREE".to_owned(),
                "b.rs".to_owned(),
                "beta\n".to_owned(),
            ),
        ]
    }

    /// A job with a team runs its queue to the end and the work reaches the job's branch. An
    /// empty merge succeeds, so only checking the files on the branch proves the work landed.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_teams_job_walks_its_whole_queue_and_lands_the_work_on_the_branch() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = walkable_repo("nucleos-accept-whole-", "git --version");
        let root = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(root.path());
        let pool = test_pool().await;
        let (state, runner) = test_state_with_runner(pool.clone()).await;
        let state = with_home(state, &_container);
        *runner.writes.lock().unwrap() = three_scripted_agents();

        let job_id = start_directed_job(&state, &runner, &repo, THREE_ITEMS, 2, 0).await;
        let walk = walk_counting(&state, job_id).await;

        assert_eq!(walk.ending, "completed", "the queue did not run to the end");
        assert_eq!(
            item_statuses(&pool, job_id).await,
            vec!["passed", "passed", "passed"]
        );

        let (job_tree, _) = job_worktree(&pool, job_id)
            .await
            .unwrap()
            .expect("the job's checkout");
        assert!(
            job_tree.join("b.rs").exists(),
            "item 3's work never reached the job's branch"
        );
        // Trimmed, because git rewrites the line ending on checkout under Windows and this
        // assertion is about WHOSE alpha is on the branch, not about newlines.
        assert_eq!(
            std::fs::read_to_string(job_tree.join("a.rs"))
                .expect("item 1 and 2 wrote alpha")
                .trim_end(),
            "alpha, again",
            "the later item's alpha is what should be on the branch"
        );
    }

    /// Ticks a job until it parks, and hands back the reason on its row and its last waiting line.
    async fn tick_until_parked(state: &AppState, job_id: i64) -> (String, String) {
        for _ in 0..10 {
            job_tick(state, Utc::now()).await;
            settle(state, job_id).await;
            if job_status(&state.pool, job_id).await == "waiting" {
                let reason: Option<String> =
                    sqlx::query_scalar("SELECT wait_reason FROM jobs WHERE id = ?")
                        .bind(job_id)
                        .fetch_one(&state.pool)
                        .await
                        .unwrap();
                let line: String = sqlx::query_scalar(
                    "SELECT summary FROM feed WHERE kind = 'job_waiting' ORDER BY id DESC LIMIT 1",
                )
                .fetch_one(&state.pool)
                .await
                .expect("a park says so in the feed");
                return (reason.unwrap_or_default(), line);
            }
        }
        panic!(
            "the job never parked; last {}",
            why_it_stands(&state.pool, job_id).await
        );
    }

    /// A disk-full provisioning failure reads as the disk being the wall, not as a busy worktree slot.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_job_refused_its_item_for_disk_waits_for_the_disk_and_resumes_when_there_is_room() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = walkable_repo("nucleos-disk-park-", "git --version");
        let root = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(root.path());
        let pool = test_pool().await;
        let (state, runner) = test_state_with_runner(pool.clone()).await;
        let state = with_home(state, &_container);
        *runner.writes.lock().unwrap() = three_scripted_agents();

        let job_id = start_directed_job(&state, &runner, &repo, THREE_ITEMS, 2, 0).await;
        // After the guard, which switched the floor off and puts back what stood before it on drop,
        // so this bare `set_var` is undone with it. The plan node works in the job's own checkout
        // and is never asked; the first item is.
        unsafe { std::env::set_var("NUCLEOS_MIN_FREE_DISK_GB", "1000000") };

        let (reason, line) = tick_until_parked(&state, job_id).await;
        assert_eq!(
            reason, "disk",
            "a disk refusal is not slot contention: {line}"
        );
        assert!(
            line.contains("disk") && line.contains(" MiB free "),
            "the job's own line has to name the disk and how much room there was: {line}"
        );
        assert!(
            line.contains("at least 1024000000 MiB"),
            "and the floor it fell below: {line}"
        );
        assert!(
            !line.contains("slot"),
            "a reader told about a slot goes looking for a run that is not there: {line}"
        );

        unsafe { std::env::set_var("NUCLEOS_MIN_FREE_DISK_GB", "0") };
        // One pass first, and read before the walk: a job whose item starts again moves on either
        // way, so the ending alone cannot tell a park that lifted from a note left standing. A row
        // reading `implementing / disk` names a wall that is gone, which is `resume`'s to clear.
        job_tick(&state, Utc::now()).await;
        settle(&state, job_id).await;
        let (status, reason): (String, Option<String>) =
            sqlx::query_as("SELECT status, wait_reason FROM jobs WHERE id = ?")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_ne!(
            status, "waiting",
            "the park did not lift once there was room"
        );
        assert_eq!(
            reason, None,
            "a job that is moving again is not waiting for the disk (status {status})"
        );
        let items_started: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM runs
              WHERE job_id = ? AND stage = 'implement' AND item_id IS NOT NULL
                AND status != 'failed'",
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            items_started > 0,
            "the refused item was never started again"
        );

        let walk = walk_counting(&state, job_id).await;
        assert_eq!(
            walk.ending, "completed",
            "the park did not lift once there was room"
        );
        assert_eq!(
            item_statuses(&pool, job_id).await,
            vec!["passed", "passed", "passed"]
        );
    }

    /// **The control: an item refused for a slot still waits for a slot.**
    ///
    /// The disk got a reason of its own; this is what keeps that change from bleeding into the
    /// contention it was split from. A ceiling of one, held by the job itself, is a project with no
    /// room for its first item.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_job_refused_its_item_for_a_slot_still_waits_for_a_slot() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = walkable_repo("nucleos-slot-park-", "git --version");
        let root = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(root.path());
        let pool = test_pool().await;
        let (state, runner) = test_state_with_runner(pool.clone()).await;
        let state = with_home(state, &_container);
        *runner.writes.lock().unwrap() = three_scripted_agents();

        let job_id = start_directed_job(&state, &runner, &repo, THREE_ITEMS, 2, 0).await;
        sqlx::query("UPDATE autopilot_global SET max_concurrent_slots = 1")
            .execute(&pool)
            .await
            .unwrap();

        let (reason, line) = tick_until_parked(&state, job_id).await;
        assert_eq!(reason, "slot", "{line}");
        assert!(
            line.contains("another run holds the project's worktree slot"),
            "the slot's sentence is unchanged, and the shell reads it by these words: {line}"
        );
    }

    /// One walk of the three items at a given ceiling, and how many passes it took.
    async fn passes_at(max_parallel: i64, tag: &str) -> Walk {
        walk_plan(max_parallel, tag, THREE_ITEMS, three_scripted_agents()).await
    }

    /// The same, for a plan and a cast of scripted agents of the caller's choosing.
    async fn walk_plan(
        max_parallel: i64,
        tag: &str,
        plan: &str,
        agents: Vec<(String, String, String)>,
    ) -> Walk {
        walk_measured(Measured {
            max_parallel,
            tag,
            plan,
            agents,
            gate: "git --version",
            gate_retries: 0,
            seed: &[],
        })
        .await
    }

    /// Everything one walk needs that is not the same for every walk.
    struct Measured<'a> {
        max_parallel: i64,
        tag: &'a str,
        plan: &'a str,
        agents: Vec<(String, String, String)>,
        /// The project's `gate_command`. `git --version` is the gate that always agrees.
        gate: &'a str,
        /// How many EXTRA implement runs a red gate may buy. Zero makes the first red terminal.
        gate_retries: i64,
        /// Files committed into the repository before the job starts, so the gate has something to
        /// measure that the queue did not create.
        seed: &'a [(&'a str, &'a str)],
    }

    async fn walk_measured(measured: Measured<'_>) -> Walk {
        let Measured {
            max_parallel,
            tag,
            plan,
            agents,
            gate,
            gate_retries,
            seed,
        } = measured;
        let (_container, repo) = walkable_repo(tag, gate);
        for (path, contents) in seed {
            std::fs::write(repo.join(path), contents).expect("seed a file the gate measures");
            assert!(git_ok(&repo, &["add", path]));
        }
        if !seed.is_empty() {
            assert!(git_ok(&repo, &["commit", "-m", "what the gate measures"]));
        }
        let root = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(root.path());
        let pool = test_pool().await;
        let (state, runner) = test_state_with_runner(pool.clone()).await;
        let state = with_home(state, &_container);
        *runner.writes.lock().unwrap() = agents;

        let job_id =
            start_directed_job(&state, &runner, &repo, plan, max_parallel, gate_retries).await;
        let walk = walk_counting(&state, job_id).await;

        // First, because every comparison these walks feed is a `<=` on passes. A park costs a
        // pass for a reason that is this machine's and not the schedule's, so one on either side
        // would flip the comparison.
        assert!(
            walk.parked.is_empty(),
            "the walk at {max_parallel} parked, which is the machine refusing and not the \
             schedule: {:?}",
            walk.parked
        );
        assert_eq!(
            walk.ending, "completed",
            "the walk at {max_parallel} did not finish"
        );
        assert_eq!(
            item_statuses(&pool, job_id).await,
            vec!["passed", "passed", "passed"],
            "the walk at {max_parallel} did not do all the work"
        );
        walk
    }

    /// Three items whose declarations are honest and still collide.
    const THREE_ITEMS_ONE_REGISTRY: &str = r#"{"items":[
        {"description":"ITEM-ONE: alpha","files":["a.rs"],"depends_on":[],"agent_id":"ana"},
        {"description":"ITEM-TWO: beta","files":["b.rs"],"depends_on":[],"agent_id":"ana"},
        {"description":"ITEM-THREE: gamma","files":["c.rs"],"depends_on":[],"agent_id":"ana"}
    ]}"#;

    /// The scripted agents for the plan above, including what the conflicted one does second time.
    fn three_agents_over_one_registry() -> Vec<(String, String, String)> {
        vec![
            (
                "ITEM-ONE".to_owned(),
                "a.rs".to_owned(),
                "alpha\n".to_owned(),
            ),
            (
                "ITEM-ONE".to_owned(),
                "registry.txt".to_owned(),
                "one\n".to_owned(),
            ),
            (
                "ITEM-TWO".to_owned(),
                "b.rs".to_owned(),
                "beta\n".to_owned(),
            ),
            (
                "ITEM-TWO".to_owned(),
                "registry.txt".to_owned(),
                "two\n".to_owned(),
            ),
            (
                "ITEM-THREE".to_owned(),
                "c.rs".to_owned(),
                "gamma\n".to_owned(),
            ),
            (
                "left STAGED".to_owned(),
                "registry.txt".to_owned(),
                "one\ntwo\n".to_owned(),
            ),
        ]
    }

    /// The parallel path pays for a conflict the sequential one never meets, and still does not
    /// lose. At a ceiling of one, item 2's checkout is born AFTER item 1's registry line landed,
    /// so only parallelism creates the conflict. Five passes either way; writing goes from three
    /// rounds to two because the retry batches with the item that had not started yet.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn the_parallel_walk_pays_for_its_conflict_and_still_writes_in_fewer_rounds() {
        let _lock = crate::execution::worktree::test_env_lock();

        let sequential = walk_plan(
            1,
            "nucleos-accept-clash-seq-",
            THREE_ITEMS_ONE_REGISTRY,
            three_agents_over_one_registry(),
        )
        .await;
        let parallel = walk_plan(
            2,
            "nucleos-accept-clash-par-",
            THREE_ITEMS_ONE_REGISTRY,
            three_agents_over_one_registry(),
        )
        .await;

        assert!(
            parallel.passes <= sequential.passes,
            "the conflict made the parallel walk slower: {parallel:?} against {sequential:?}"
        );
        assert!(
            parallel.writing < sequential.writing,
            "the saving did not survive the conflict it caused: {parallel:?} against {sequential:?}"
        );
    }

    /// The gate that reads the tree rather than always agreeing.
    const GATE_READS_THE_MARKER: &str = "git grep -q good HEAD";

    /// Both unhappy events in one queue.
    const THREE_ITEMS_TWO_EVENTS: &str = r#"{"items":[
        {"description":"ITEM-ONE: alpha","files":["a.rs"],"depends_on":[],"agent_id":"ana"},
        {"description":"ITEM-TWO: beta","files":["b.rs"],"depends_on":[],"agent_id":"ana"},
        {"description":"ITEM-THREE: gamma","files":["c.rs"],"depends_on":[],"agent_id":"ana"}
    ]}"#;

    /// The cast for the plan above, and the two last entries are the retries.
    fn three_agents_with_two_unhappy_events() -> Vec<(String, String, String)> {
        vec![
            (
                "ITEM-ONE".to_owned(),
                "a.rs".to_owned(),
                "alpha\n".to_owned(),
            ),
            (
                "ITEM-ONE".to_owned(),
                "registry.txt".to_owned(),
                "one\n".to_owned(),
            ),
            (
                "ITEM-TWO".to_owned(),
                "b.rs".to_owned(),
                "beta\n".to_owned(),
            ),
            (
                "ITEM-TWO".to_owned(),
                "registry.txt".to_owned(),
                "two\n".to_owned(),
            ),
            (
                "ITEM-THREE".to_owned(),
                "c.rs".to_owned(),
                "gamma\n".to_owned(),
            ),
            // The work that breaks the build: the marker the gate reads, clobbered.
            (
                "ITEM-THREE".to_owned(),
                "marker.txt".to_owned(),
                "clobbered\n".to_owned(),
            ),
            // Asked again after a conflict: keep both lines.
            (
                "left STAGED".to_owned(),
                "registry.txt".to_owned(),
                "one\ntwo\n".to_owned(),
            ),
            // Asked again after a red gate: put the marker back.
            (
                "attempted before".to_owned(),
                "marker.txt".to_owned(),
                "good\n".to_owned(),
            ),
        ]
    }

    /// Two unhappy events, and the parallel walk still does not lose. The red gate is caused by
    /// item 3's own work, so both ceilings meet it; the conflict exists only in the parallel walk,
    /// and the saving has to survive the cost parallelism causes.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn two_unhappy_events_do_not_make_the_parallel_walk_the_slower_one() {
        let _lock = crate::execution::worktree::test_env_lock();

        let measured = |max_parallel: i64, tag: &'static str| async move {
            walk_measured(Measured {
                max_parallel,
                tag,
                plan: THREE_ITEMS_TWO_EVENTS,
                agents: three_agents_with_two_unhappy_events(),
                gate: GATE_READS_THE_MARKER,
                // One extra implement run per item. `0069` defaults this to zero deliberately, so a
                // job that wants a red gate to be answerable has to say so; this one does.
                gate_retries: 1,
                seed: &[("marker.txt", "good\n")],
            })
            .await
        };

        let sequential = measured(1, "nucleos-accept-two-seq-").await;
        let parallel = measured(2, "nucleos-accept-two-par-").await;

        assert_eq!(sequential.ending, "completed");
        assert_eq!(parallel.ending, "completed");

        // Both events really happened, or this is a comparison of two happy walks. A `2` is an item
        // asked a second time: item 3 by the gate in both walks, and item 2 by the conflict only
        // where there was parallelism to cause one.
        assert_eq!(
            sequential.attempts,
            vec![1, 1, 2],
            "the red gate did not fire in the sequential walk: {sequential:?}"
        );
        assert_eq!(
            parallel.attempts,
            vec![1, 2, 2],
            "the parallel walk did not meet both events: {parallel:?}"
        );
        assert!(
            parallel.passes <= sequential.passes,
            "two unhappy events made the parallel walk slower: {parallel:?} against {sequential:?}"
        );
        assert!(
            parallel.writing < sequential.writing,
            "the saving did not survive two unhappy events: {parallel:?} against {sequential:?}"
        );
    }

    /// A conflict is a step, and the queue walks through it: the merge is refused and the job's
    /// checkout put back clean, the item is put DOWN rather than failed and asked again in its
    /// own checkout with the conflict staged, and what the second node writes is merged and gated.
    /// `one\ntwo` in the registry means both items' work was reconciled; either line alone means
    /// a merge that reported success dropped one.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_conflict_over_a_file_nobody_declared_is_resolved_and_the_queue_finishes() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = walkable_repo("nucleos-accept-clash-", "git --version");
        let root = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(root.path());
        let pool = test_pool().await;
        let (state, runner) = test_state_with_runner(pool.clone()).await;
        let state = with_home(state, &_container);
        *runner.writes.lock().unwrap() = three_agents_over_one_registry();

        let job_id =
            start_directed_job(&state, &runner, &repo, THREE_ITEMS_ONE_REGISTRY, 2, 0).await;
        let walk = walk_counting(&state, job_id).await;

        assert_eq!(walk.ending, "completed", "the conflict stopped the queue");
        assert_eq!(
            item_statuses(&pool, job_id).await,
            vec!["passed", "passed", "passed"]
        );

        // The item that conflicted was asked again, in a checkout it already had. Counted on the
        // runs because a status is transient and this is not: one implement node for the first
        // attempt, one for the resolution.
        assert_eq!(
            walk.attempts,
            vec![1, 2, 1],
            "exactly one item should have been asked twice"
        );

        let (job_tree, _) = job_worktree(&pool, job_id)
            .await
            .unwrap()
            .expect("the job's checkout");
        let registry = std::fs::read_to_string(job_tree.join("registry.txt"))
            .expect("the registry both items touched");
        let lines: Vec<&str> = registry.lines().map(str::trim_end).collect();
        assert_eq!(
            lines,
            vec!["one", "two"],
            "the resolution did not keep both items' work: {registry:?}"
        );
        for file in ["a.rs", "b.rs", "c.rs"] {
            assert!(
                job_tree.join(file).exists(),
                "{file} never reached the job's branch"
            );
        }
    }

    /// The same work at two ceilings, and the parallel one is not slower.
    ///
    /// **Total passes: not more** (`<=`, not `<`): merges and gates queue the same either way, and
    /// a pass stops as soon as it starts a node, so three items cost five passes at both ceilings.
    ///
    /// **Writing rounds: strictly fewer.** Without it a parallelism collapsed to one would satisfy
    /// "not slower" by being the same thing; two independent items written in one round is the claim.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn the_same_queue_at_two_ceilings_and_the_parallel_one_is_not_slower() {
        let _lock = crate::execution::worktree::test_env_lock();

        let sequential = passes_at(1, "nucleos-accept-seq-").await;
        let parallel = passes_at(2, "nucleos-accept-par-").await;

        assert!(
            parallel.passes <= sequential.passes,
            "the parallel walk took {parallel:?} against the sequential {sequential:?}"
        );
        assert!(
            parallel.writing < sequential.writing,
            "two independent items should be written in one round rather than two: {parallel:?} \
             against {sequential:?}"
        );
    }

    /// Drives a job to an ending, one pass per loop, exactly as the daemon's tick would.
    async fn walk(state: &AppState, job_id: i64) -> String {
        for _ in 0..20 {
            job_tick(state, Utc::now()).await;
            settle(state, job_id).await;
            let status = job_status(&state.pool, job_id).await;
            if !LIVE_STATUSES.contains(&status.as_str()) {
                return status;
            }
        }
        panic!(
            "the job never reached an ending; last {}",
            why_it_stands(&state.pool, job_id).await
        );
    }

    async fn start_job_for(
        state: &AppState,
        runner: &crate::execution::runner::FakeCommandRunner,
        repo: &std::path::Path,
        plan: &str,
    ) -> i64 {
        *runner.plan_to_write.lock().unwrap() = Some(plan.to_owned());
        let root = repo.to_string_lossy().into_owned();
        // Through the same function `POST /jobs` and the scheduler both use, and NOT `None`.
        let head_sha = crate::repo_trigger::current_branch_sha(repo, "HEAD", false).await;
        let job_id = insert_job(
            &state.pool,
            &NewJob {
                project_id: "project-a",
                project_root: &root,
                rule_name: Some("nightly"),
                prompt: "advance the backlog",
                max_items: 5,
                gate_each: true,
                review: true,
                gate_retries: 0,
                head_sha: head_sha.as_deref(),
                max_rounds: None,
                budget_usd: None,
                team_id: None,
                graph: None,
            },
        )
        .await
        .expect("start a job");
        let owner = crate::execution::worktree::Owner::Job(job_id);
        let info = crate::execution::worktree::create(repo, owner)
            .await
            .expect("provision the job's worktree");
        crate::execution::worktree::record(
            &state.pool,
            owner,
            "project-a",
            &root,
            &info.path.to_string_lossy(),
            &info.branch,
            info.base_sha.as_deref(),
        )
        .await
        .expect("record the job's worktree");
        job_id
    }

    #[tokio::test(flavor = "current_thread")]
    async fn f5_a_jobs_worktree_gets_the_projects_pinned_workflow() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = walkable_repo("nucleos-job-workflow-", "git --version");
        let root = tempfile::tempdir().unwrap();
        let _env = WorktreeRootEnv::set(root.path());
        let _settings = crate::project::rules::testing::Home::new();
        let pool = test_pool().await;
        let mut state = with_home(test_state(pool.clone()).await, &container);
        let library = container.path().join("workflows");
        let bundle_dir = library.join("dev").join("1.0");
        std::fs::create_dir_all(bundle_dir.join(".ai/workflow")).unwrap();
        std::fs::write(bundle_dir.join("bundle.yaml"), "owns:\n  - .ai/workflow/\n").unwrap();
        std::fs::write(bundle_dir.join(".ai/workflow/rule.md"), "pinned").unwrap();
        let bundle = crate::workflows::read_bundle(&bundle_dir, "dev", "1.0")
            .unwrap()
            .unwrap();
        let mut pins = crate::workflows::Pins::default();
        crate::workflows::apply_install(&mut pins, &bundle).unwrap();
        crate::project::rules::testing::publish_pins(
            "nucleos",
            &crate::workflows::render_pins(&pins),
        );
        state.workflow_library = Some(library);
        let project_root = repo.to_string_lossy().into_owned();

        let job_id = match start(
            &state,
            &StartRequest {
                project_id: "nucleos",
                project_root: &project_root,
                rule_name: None,
                prompt: "do it",
                max_items: 1,
                gate_each: true,
                review: false,
                gate_retries: 0,
                head_sha: None,
                max_rounds: None,
                budget_usd: None,
                team_id: None,
                workflow: None,
            },
        )
        .await
        {
            JobStart::Started(id) => id,
            other => panic!("job did not start: {other:?}"),
        };
        let (worktree, _) = job_worktree(&pool, job_id).await.unwrap().unwrap();
        assert_eq!(
            std::fs::read_to_string(worktree.join(".ai/workflow/rule.md")).unwrap(),
            "pinned"
        );
    }

    /// One trigger produces a sequence of runs over one worktree.
    #[tokio::test(flavor = "current_thread")]
    async fn one_trigger_becomes_a_sequence_of_runs_over_one_worktree() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = walkable_repo("nucleos-job-walk-", "git --version");
        let root = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(root.path());
        let pool = test_pool().await;
        let (state, runner) = test_state_with_runner(pool.clone()).await;
        let state = with_home(state, &_container);

        let job_id = start_job_for(
            &state,
            &runner,
            &repo,
            r#"{"items":[{"description":"guard the cursor"},{"description":"retry on lock"}]}"#,
        )
        .await;

        assert_eq!(walk(&state, job_id).await, "completed");

        // Five runs from one trigger: spec, plan, two items, review.
        let stages: Vec<String> =
            sqlx::query_scalar("SELECT stage FROM runs WHERE job_id = ? ORDER BY id")
                .bind(job_id)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            stages,
            vec!["spec", "plan", "implement", "implement", "review"]
        );

        // One worktree, shared by all four. A second row would give the directory two owners and
        // let the GC collect it out from under a job still working in it.
        let trees: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM worktrees")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(trees, 1);
        let cwds: Vec<String> =
            sqlx::query_scalar("SELECT DISTINCT cwd FROM runs WHERE job_id = ?")
                .bind(job_id)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(cwds.len(), 1, "every node ran in the same tree");

        // The queue came off disk, in order, and every item was actually measured.
        let items: Vec<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT description, status, gate_status FROM job_nodes WHERE job_id = ? AND ordinal IS NOT NULL ORDER BY ordinal",
        )
        .bind(job_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].0, "guard the cursor");
        assert_eq!(items[1].0, "retry on lock");
        assert!(items.iter().all(|item| item.1 == "passed"));
        assert!(items.iter().all(|item| item.2.as_deref() == Some("passed")));

        let _ = crate::execution::worktree::remove(
            &repo,
            &root.path().join(format!("job-{job_id}")),
            &[],
        )
        .await;
    }

    /// Every gate the walk ran left one `verify_runs` row naming the job and the item.
    #[tokio::test(flavor = "current_thread")]
    async fn each_item_gate_is_recorded_in_verify_runs() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) =
            walkable_repo("nucleos-job-verify-", "git rev-parse --verify no-such-ref");
        let root = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(root.path());
        let pool = test_pool().await;
        let (state, runner) = test_state_with_runner(pool.clone()).await;
        let state = with_home(state, &_container);

        let job_id = start_job_for(
            &state,
            &runner,
            &repo,
            r#"{"items":[{"description":"first"},{"description":"second"}]}"#,
        )
        .await;
        walk(&state, job_id).await;

        let gated: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM job_nodes WHERE job_id = ? AND gate_status IS NOT NULL",
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        let rows: Vec<(String, Option<i64>, String, Option<String>)> = sqlx::query_as(
            "SELECT origin, ordinal, status, project_id FROM verify_runs              WHERE origin = 'job_item' AND origin_id = ? ORDER BY ordinal",
        )
        .bind(job_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert!(
            gated > 0,
            "the walk must have gated something for this test to mean anything"
        );
        assert_eq!(rows.len() as i64, gated);
        for (origin, ordinal, status, project_id) in &rows {
            assert_eq!(origin, crate::verify::runs::ORIGIN_JOB_ITEM);
            assert!(ordinal.is_some());
            assert_eq!(status, crate::verify::runs::STATUS_FAILED);
            assert!(project_id.is_some());
        }
    }

    /// Walked rather than asserted against a seeded row.
    #[tokio::test(flavor = "current_thread")]
    async fn a_red_gate_reverts_the_item_and_lets_the_queue_carry_on() {
        let _lock = crate::execution::worktree::test_env_lock();
        // A command that runs everywhere and always fails, so this measures the chain's answer to a
        // red gate rather than to a missing binary, which is a different outcome.
        let (_container, repo) =
            walkable_repo("nucleos-job-red-", "git rev-parse --verify no-such-ref");
        let root = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(root.path());
        let pool = test_pool().await;
        let (state, runner) = test_state_with_runner(pool.clone()).await;
        let state = with_home(state, &_container);

        let job_id = start_job_for(
            &state,
            &runner,
            &repo,
            r#"{"items":[{"description":"first"},{"description":"second"}]}"#,
        )
        .await;

        assert_eq!(
            walk(&state, job_id).await,
            "gate_failed",
            "one red gate still decides what the job is called"
        );

        let items: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT status, gate_status FROM job_nodes WHERE job_id = ? AND ordinal IS NOT NULL ORDER BY ordinal",
        )
        .bind(job_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        // Both, because this gate command fails for every item. The second one is the point: it ran.
        assert_eq!(items[0].0, "gate_failed");
        assert_eq!(items[0].1.as_deref(), Some("failed"));
        assert_eq!(
            items[1].0, "gate_failed",
            "the item after a red one has to have been attempted, not left pending"
        );
        let stages: Vec<String> =
            sqlx::query_scalar("SELECT stage FROM runs WHERE job_id = ? ORDER BY id")
                .bind(job_id)
                .fetch_all(&pool)
                .await
                .unwrap();
        // nothing on the branch, and a review would read a diff of nothing. See `ReviewState::Skipped`.
        assert_eq!(
            stages,
            vec!["spec", "plan", "implement", "implement"],
            "the whole queue runs, and a round in which nothing passed is not reviewed"
        );

        let _ = crate::execution::worktree::remove(
            &repo,
            &root.path().join(format!("job-{job_id}")),
            &[],
        )
        .await;
    }

    /// The plan node is the one node with no item to mark, so nothing else stops a second planner
    /// being started thirty seconds after the first.
    #[tokio::test]
    async fn a_planner_still_running_is_waited_for_rather_than_started_again() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_node(&pool, job_id, "plan", "running").await;

        let view = load_view(&pool, job_id).await.unwrap();

        assert!(view.planning);
        assert_eq!(both(&view), Next::Wait);
    }

    /// A node paused for approval has not finished. Reading it as finished would let the job walk
    /// past work that never happened, or complete while its review sits on an unanswered question.
    #[tokio::test]
    async fn a_node_paused_for_approval_is_still_in_flight() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_node(&pool, job_id, "plan", "awaiting_approval").await;

        assert_eq!(both(&load_view(&pool, job_id).await.unwrap()), Next::Wait);

        let reviewing = seed_job(&pool, "project-b", "running").await.unwrap();
        seed_items(&pool, reviewing, &["passed"]).await;
        seed_node(&pool, reviewing, "review", "awaiting_approval").await;

        assert_eq!(
            both(&load_view(&pool, reviewing).await.unwrap()),
            Next::Wait
        );
    }

    // ---- parking and coming back ---------------------------------------------------------------

    /// `waiting` overwrites the status underneath it, and `planning` is the one status that carries
    /// meaning the job cannot rebuild, so `resume_status` must bring a parked planner back to planning.
    #[tokio::test]
    async fn a_job_parked_while_planning_still_plans_when_it_comes_back() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();

        wait(&pool, job_id, "budget").await.unwrap();
        // Even parked, before anything unparks it, the queue does not exist yet.
        assert!(!load_view(&pool, job_id).await.unwrap().planned);

        resume(&pool, job_id).await.unwrap();

        assert_eq!(job_status(&pool, job_id).await, "running");
        // Still the property this test is named for: it came back knowing it has NOT planned, which
        // is the whole of what `resume_status` protects. This job was parked before it had done
        // anything at all, so what it comes back to is the brief rather than the queue.
        assert_eq!(
            both(&load_view(&pool, job_id).await.unwrap()),
            Next::SpawnSpec
        );
    }

    /// Parking is re-applied every pass a brake is still on, so it has to survive being called on
    /// an already-parked job; recording `waiting` as the stage to return to would leave it no way home.
    #[tokio::test]
    async fn parking_a_parked_job_does_not_lose_where_it_was() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();

        wait(&pool, job_id, "budget").await.unwrap();
        wait(&pool, job_id, "attention").await.unwrap();
        resume(&pool, job_id).await.unwrap();

        assert_eq!(job_status(&pool, job_id).await, "running");
    }

    // ---- folding a finished node back into the job ---------------------------------------------

    #[tokio::test]
    async fn a_node_still_in_flight_is_not_reconciled() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["running"]).await;
        let run_id = seed_node(&pool, job_id, "implement", "awaiting_approval").await;
        sqlx::query("UPDATE job_nodes SET run_id = ? WHERE job_id = ?")
            .bind(run_id)
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();

        let job = load_job(&pool, job_id).await.unwrap();
        reconcile_nodes(&state, &job).await.unwrap();

        assert_eq!(item_statuses(&pool, job_id).await, vec!["running"]);
    }

    /// A crash between the claim and the link leaves an item `running` with no run behind it. The
    /// next pass puts it back to the status it was claimed from instead of waiting on it for ever.
    #[tokio::test]
    async fn a_running_item_with_no_run_is_put_back_by_reconcile() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["running", "running"]).await;
        sqlx::query(
            "UPDATE job_nodes SET gate_attempts = 1 WHERE job_id = ? AND ordinal = (
                 SELECT MAX(ordinal) FROM job_nodes WHERE job_id = ?)",
        )
        .bind(job_id)
        .bind(job_id)
        .execute(&pool)
        .await
        .unwrap();

        let job = load_job(&pool, job_id).await.unwrap();
        reconcile_nodes(&state, &job).await.unwrap();

        assert_eq!(
            item_statuses(&pool, job_id).await,
            vec!["pending", "gate_failed"]
        );
        let mut moves = super::tests_job_support::job_node_moves(&pool).await;
        moves.sort();
        assert_eq!(
            moves,
            [
                "running>gate_failed:unlinked_run",
                "running>pending:unlinked_run"
            ]
        );
    }

    /// The handoff window. A node's body writes `completed` BEFORE it inserts its context-handoff
    /// successor and moves the item onto it, so a pass in that gap saw a finished node and reconciled
    /// the item while the successor kept editing the tree. A still-held registration says the body
    /// has not finished deciding.
    #[tokio::test]
    async fn a_node_whose_task_is_still_registered_is_not_reconciled() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["running"]).await;
        let run_id = seed_node(&pool, job_id, "implement", "completed").await;
        sqlx::query("UPDATE job_nodes SET run_id = ? WHERE job_id = ?")
            .bind(run_id)
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        let task = tokio::spawn(tokio::time::sleep(std::time::Duration::from_secs(60)));
        state
            .run_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(run_id, task.abort_handle());

        let job = load_job(&pool, job_id).await.unwrap();
        reconcile_nodes(&state, &job).await.unwrap();
        assert_eq!(
            item_statuses(&pool, job_id).await,
            vec!["running"],
            "an item was finished while its node's task could still hand it off"
        );

        // And once the task is gone, the same row is the ending it says it is.
        state
            .run_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&run_id);
        task.abort();
        reconcile_nodes(&state, &job).await.unwrap();
        assert_eq!(item_statuses(&pool, job_id).await, vec!["implemented"]);
        assert_eq!(
            super::tests_job_support::job_node_moves(&pool).await,
            ["running>implemented:run_ended"]
        );
    }

    /// A cancel landing between a pass's read and its write must not be overwritten by that write.
    #[tokio::test]
    async fn a_cancelled_job_is_not_revived_by_a_pass_that_read_it_live() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", STATUS_CANCELLED)
            .await
            .unwrap();

        assert!(!set_live_status(&pool, job_id, "running").await.unwrap());
        assert!(!set_live_status(&pool, job_id, "running").await.unwrap());
        assert!(!retire(&pool, job_id, "gate_failed").await.unwrap());
        pause(&pool, job_id, "waiting", "budget").await.unwrap();

        let (status, resume_status): (String, Option<String>) =
            sqlx::query_as("SELECT status, resume_status FROM jobs WHERE id = ?")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            status, STATUS_CANCELLED,
            "the first ending is the one that stands"
        );
        assert_eq!(resume_status, None);

        // The live path is unchanged: a job still running moves, and the first ending wins it.
        let live = seed_job(&pool, "project-a", "running").await.unwrap();
        assert!(set_live_status(&pool, live, "running").await.unwrap());
        assert!(retire(&pool, live, STATUS_CANCELLED).await.unwrap());
        assert!(!retire(&pool, live, "completed").await.unwrap());
    }

    /// The guard every status write carries is held against the constant like `LIVE_WHERE_SQL`: a
    /// live status missing from it would make that stage unwritable, and an extra one would let a
    /// write revive a job that ended.
    #[test]
    fn the_status_guard_names_every_live_status() {
        let guard = live_statuses_sql!();
        for word in ["planning", "implementing", "gating", "reviewing"] {
            assert!(
                !guard.contains(&format!("'{word}'")),
                "a phase word re-entered the status guard: `{word}`"
            );
        }
        for status in LIVE_STATUSES {
            assert!(
                guard.contains(&format!("'{status}'")),
                "the status guard does not know `{status}`"
            );
        }
        let named = guard
            .split('\'')
            .skip(1)
            .step_by(2)
            .filter(|token| !token.is_empty())
            .count();
        assert_eq!(
            named,
            LIVE_STATUSES.len(),
            "the guard names a status nothing drives"
        );
    }

    /// Only `completed` is done. A node that timed out, was cancelled or was interrupted leaves the
    /// tree holding edits no gate has measured, and calling any of those finished would let the
    /// next item build on top of them.
    #[tokio::test]
    async fn a_node_that_did_not_complete_stops_the_chain_at_its_item() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["running", "pending"]).await;
        let run_id = seed_node(&pool, job_id, "implement", "timed_out").await;
        sqlx::query("UPDATE job_nodes SET run_id = ? WHERE job_id = ? AND ordinal = 0")
            .bind(run_id)
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();

        let job = load_job(&pool, job_id).await.unwrap();
        reconcile_nodes(&state, &job).await.unwrap();

        assert_eq!(
            item_statuses(&pool, job_id).await,
            vec!["failed", "pending"]
        );
        assert_eq!(
            both(&load_view(&pool, job_id).await.unwrap()),
            Next::Finish(Outcome::Failed)
        );
        assert!(
            feed_kinds(&pool)
                .await
                .contains(&"job_item_failed".to_owned())
        );
    }

    /// A dead node of a team job works in its OWN checkout. Putting the tree back must act on that
    /// checkout, not rewind the job's branch to a `merge_base_sha` recorded for an earlier merge of
    /// the same item, which would silently drop every item merged since.
    #[tokio::test]
    async fn a_failed_item_run_in_its_own_tree_does_not_rewind_the_job_branch() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let init = |root: &std::path::Path| {
            for args in [
                vec!["init"],
                vec!["config", "user.email", "test@x"],
                vec!["config", "user.name", "test"],
            ] {
                assert!(git_ok(root, &args));
            }
        };
        let head_of = |root: &std::path::Path| {
            String::from_utf8(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(root)
                    .args(["rev-parse", "HEAD"])
                    .output()
                    .unwrap()
                    .stdout,
            )
            .unwrap()
            .trim()
            .to_owned()
        };
        let commit = |root: &std::path::Path, file: &str| {
            std::fs::write(root.join(file), file).unwrap();
            assert!(git_ok(root, &["add", "-A"]));
            assert!(git_ok(root, &["commit", "-q", "-m", file]));
            head_of(root)
        };

        let job_tree = tempfile::tempdir().unwrap();
        init(job_tree.path());
        let h0 = commit(job_tree.path(), "a.txt");
        let h1 = commit(job_tree.path(), "b.txt");
        let item_tree = tempfile::tempdir().unwrap();
        init(item_tree.path());
        let base = commit(item_tree.path(), "c.txt");
        std::fs::write(item_tree.path().join("half.txt"), "half-written").unwrap();

        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        sqlx::query(
            "UPDATE jobs SET rule_name = NULL, budget_usd = 25.0, head_sha = ? WHERE id = ?",
        )
        .bind(&h0)
        .bind(job_id)
        .execute(&pool)
        .await
        .unwrap();
        seed_items(&pool, job_id, &["running"]).await;
        seed_worktree(&pool, job_id, job_tree.path()).await;
        let item_id: i64 = sqlx::query_scalar("SELECT id FROM job_nodes WHERE job_id = ?")
            .bind(job_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        crate::execution::worktree::record(
            &pool,
            crate::execution::worktree::Owner::Item(item_id),
            "project-a",
            &item_tree.path().to_string_lossy(),
            &item_tree.path().to_string_lossy(),
            "nucleos/item",
            Some(&base),
        )
        .await
        .unwrap();
        // The stale marker an earlier merge of this same item left behind.
        sqlx::query("UPDATE job_nodes SET merge_base_sha = ? WHERE id = ?")
            .bind(&h0)
            .bind(item_id)
            .execute(&pool)
            .await
            .unwrap();
        let run_id = seed_node(&pool, job_id, "implement", "timed_out").await;
        sqlx::query("UPDATE runs SET item_id = ? WHERE id = ?")
            .bind(item_id)
            .bind(run_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE job_nodes SET run_id = ? WHERE id = ?")
            .bind(run_id)
            .bind(item_id)
            .execute(&pool)
            .await
            .unwrap();

        let job = load_job(&pool, job_id).await.unwrap();
        reconcile_nodes(&state, &job).await.unwrap();

        assert_eq!(
            head_of(job_tree.path()),
            h1,
            "the job branch keeps the items merged since"
        );
        assert!(
            !item_tree.path().join("half.txt").exists(),
            "the dead node's own tree is the one put back"
        );
    }

    #[tokio::test]
    async fn a_finished_node_hands_its_item_to_the_gate() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["running"]).await;
        let run_id = seed_node(&pool, job_id, "implement", "completed").await;
        sqlx::query("UPDATE job_nodes SET run_id = ? WHERE job_id = ?")
            .bind(run_id)
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();

        let job = load_job(&pool, job_id).await.unwrap();
        reconcile_nodes(&state, &job).await.unwrap();

        assert_eq!(item_statuses(&pool, job_id).await, vec!["implemented"]);
        assert_eq!(
            both(&load_view(&pool, job_id).await.unwrap()),
            Next::RunGate { ordinal: 0 }
        );
    }

    // ---- the queue the planner produced --------------------------------------------------------

    /// A planner that produced nothing failed; one that found nothing had a quiet, successful
    /// night. Collapsing them would make every crashed plan node look like a job well done.
    #[tokio::test]
    async fn a_plan_node_that_wrote_no_file_fails_the_job() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_worktree(&pool, job_id, worktree.path()).await;
        seed_node(&pool, job_id, "plan", "completed").await;

        let job = load_job(&pool, job_id).await.unwrap();
        reconcile_nodes(&state, &job).await.unwrap();

        assert_eq!(job_status(&pool, job_id).await, "failed");
        assert!(item_statuses(&pool, job_id).await.is_empty());
        assert!(
            feed_kinds(&pool)
                .await
                .contains(&"job_plan_failed".to_owned())
        );
    }

    #[tokio::test]
    async fn a_planner_that_found_no_work_completes_the_job() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_worktree(&pool, job_id, worktree.path()).await;
        seed_node(&pool, job_id, "plan", "completed").await;
        write_plan(worktree.path(), r#"{"items": []}"#).await;

        let job = load_job(&pool, job_id).await.unwrap();
        reconcile_nodes(&state, &job).await.unwrap();

        assert_eq!(job_status(&pool, job_id).await, "running");
        assert_eq!(
            both(&load_view(&pool, job_id).await.unwrap()),
            Next::Finish(Outcome::Completed)
        );
    }

    /// A plan is ingested whole or not at all: the queue and the `implementing` status are one
    /// transaction, so a write that dies part-way leaves a `planning` job with no items.
    #[tokio::test]
    async fn a_plan_that_dies_mid_ingest_leaves_no_half_queue() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_worktree(&pool, job_id, worktree.path()).await;
        seed_node(&pool, job_id, "plan", "completed").await;
        write_plan(
            worktree.path(),
            r#"{"items": [{"description": "first"}, {"description": "boom"}]}"#,
        )
        .await;
        // The crash, stood in for by the second insert failing.
        sqlx::query(
            "CREATE TRIGGER die_mid_ingest BEFORE INSERT ON job_nodes
             WHEN NEW.description = 'boom'
             BEGIN SELECT RAISE(ABORT, 'simulated crash'); END",
        )
        .execute(&pool)
        .await
        .unwrap();

        let job = load_job(&pool, job_id).await.unwrap();
        assert!(reconcile_nodes(&state, &job).await.is_err());
        let items: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM job_nodes WHERE job_id = ? AND ordinal IS NOT NULL",
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(items, 0, "half a queue survived the failed ingest");
        assert_eq!(job_status(&pool, job_id).await, "running");

        sqlx::query("DROP TRIGGER die_mid_ingest")
            .execute(&pool)
            .await
            .unwrap();
        let job = load_job(&pool, job_id).await.unwrap();
        reconcile_nodes(&state, &job).await.unwrap();
        let items: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM job_nodes WHERE job_id = ? AND ordinal IS NOT NULL",
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(items, 2);
        assert_eq!(job_status(&pool, job_id).await, "running");
    }

    // ---- the replan node ------------------------------------------------------

    /// Seeds a job at the end of a round, with a landed replan node and the answer it wrote.
    pub(super) async fn seed_closed_round(
        pool: &sqlx::SqlitePool,
        worktree: &std::path::Path,
        run_status: &str,
        answer: Option<&str>,
    ) -> i64 {
        let job_id = seed_job(pool, "project-a", "running").await.unwrap();
        seed_worktree(pool, job_id, worktree).await;
        seed_items(pool, job_id, &["passed", "passed"]).await;
        sqlx::query("UPDATE jobs SET max_rounds = 5 WHERE id = ?")
            .bind(job_id)
            .execute(pool)
            .await
            .unwrap();
        seed_node(pool, job_id, "replan", run_status).await;
        if let Some(answer) = answer {
            write_plan(worktree, answer).await;
        }
        job_id
    }

    async fn round_counters(pool: &sqlx::SqlitePool, job_id: i64) -> (i64, i64, i64) {
        sqlx::query_as("SELECT round, dry_rounds, replan_done FROM jobs WHERE id = ?")
            .bind(job_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Starting a replan node must not make this round's finished review vanish.
    #[tokio::test]
    async fn a_replan_in_flight_does_not_make_this_rounds_review_look_unrun() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["passed", "passed"]).await;
        sqlx::query("UPDATE jobs SET max_rounds = 5 WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        seed_node(&pool, job_id, "review", "completed").await;

        // The round's review has landed, so the round closes into a replan.
        let before = load_view(&pool, job_id).await.unwrap();
        assert_eq!(before.review, ReviewState::Done);
        assert_eq!(both(&before), Next::SpawnReplan);

        // ...and now that node exists and is thinking. Nothing about the round changed.
        seed_node(&pool, job_id, "replan", "running").await;

        let during = load_view(&pool, job_id).await.unwrap();
        assert_eq!(
            during.review,
            ReviewState::Done,
            "the review this round already had was still had"
        );
        assert_eq!(
            both(&during),
            Next::Wait,
            "waiting for the replan, not paying for a second review of the same queue"
        );
    }

    /// A job whose round has run out of items, allowed to go round again after a red gate.
    async fn a_round_run_out(
        pool: &sqlx::SqlitePool,
        worktree: &std::path::Path,
        items: &[&str],
        review: bool,
    ) -> i64 {
        let job_id = seed_job(pool, "project-a", "running").await.unwrap();
        sqlx::query(
            "UPDATE jobs SET project_root = ?, rule_name = NULL, budget_usd = 25.0, max_rounds = 5,
                             review = ?
             WHERE id = ?",
        )
        .bind(worktree.to_string_lossy().into_owned())
        .bind(review)
        .bind(job_id)
        .execute(pool)
        .await
        .unwrap();
        seed_worktree(pool, job_id, worktree).await;
        seed_items(pool, job_id, items).await;
        spend_the_red_items_gates(pool, job_id).await;
        job_id
    }

    /// The red items as `record_gate` leaves them: the attempt counted, so against a budget of no
    /// retries each one reads `GateFailed` and not `GateRetriable` — an item over, not one to redo.
    async fn spend_the_red_items_gates(pool: &sqlx::SqlitePool, job_id: i64) {
        sqlx::query(
            "UPDATE job_nodes SET gate_attempts = 1 WHERE job_id = ? AND status = 'gate_failed'",
        )
        .bind(job_id)
        .execute(pool)
        .await
        .unwrap();
    }

    fn skips_said(told: &[String]) -> usize {
        told.iter()
            .filter(|line| line.contains("nothing on the branch for a review to judge"))
            .count()
    }

    /// A round in which nothing passed goes on to the replan without paying to review nothing.
    #[tokio::test]
    async fn a_round_in_which_nothing_passed_goes_to_the_replan_without_a_review() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = a_round_run_out(&pool, worktree.path(), &["gate_failed"], true).await;

        let view = load_view(&pool, job_id).await.unwrap();
        assert_eq!(view.review, ReviewState::Skipped);
        assert_eq!(both(&view), Next::SpawnReplan);

        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;

        assert_eq!(
            stages_run(&pool, job_id).await,
            vec!["replan"],
            "the round was reviewed although nothing in it passed"
        );
        let told = feed_texts(&pool).await;
        assert_eq!(
            skips_said(&told),
            1,
            "the skip has to be said, once: {told:?}"
        );
        // Derived from the rows, so a second read — a restart — finds the same answer.
        assert_eq!(
            load_view(&pool, job_id).await.unwrap().review,
            ReviewState::Skipped
        );
    }

    /// The same for a job of one round: it ends where it would have ended after the review,
    /// `gate_failed`, without the review.
    #[tokio::test]
    async fn a_one_round_job_in_which_nothing_passed_ends_without_a_review() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_worktree(&pool, job_id, worktree.path()).await;
        seed_items(&pool, job_id, &["gate_failed"]).await;
        spend_the_red_items_gates(&pool, job_id).await;

        let view = load_view(&pool, job_id).await.unwrap();
        assert_eq!(view.review, ReviewState::Skipped);
        assert_eq!(both(&view), Next::Finish(Outcome::GateFailed));

        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;

        assert!(stages_run(&pool, job_id).await.is_empty());
        assert_eq!(job_status(&pool, job_id).await, "gate_failed");
        assert_eq!(
            feed_kinds(&pool).await,
            vec!["job_review_skipped", "job_finished"],
            "the reason there was no review belongs beside the ending it led to"
        );
    }

    /// One item that passed is a round with something to judge, and it is judged — whatever
    /// happened to the rest of it.
    #[tokio::test]
    async fn a_round_with_one_passed_item_still_gets_its_review() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id =
            a_round_run_out(&pool, worktree.path(), &["gate_failed", "passed"], true).await;

        let view = load_view(&pool, job_id).await.unwrap();
        assert_eq!(view.review, ReviewState::Pending);
        assert_eq!(both(&view), Next::SpawnReview);

        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;

        assert_eq!(stages_run(&pool, job_id).await, vec!["review"]);
        assert_eq!(skips_said(&feed_texts(&pool).await), 0);
    }

    /// A job that never wanted a review walks a round in which nothing passed exactly as it did: no
    /// review, and no line saying one was skipped, because none was owed.
    #[tokio::test]
    async fn a_job_with_review_off_walks_a_round_with_nothing_passed_as_it_did() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = a_round_run_out(&pool, worktree.path(), &["gate_failed"], false).await;

        let view = load_view(&pool, job_id).await.unwrap();
        assert_eq!(view.review, ReviewState::NotWanted);
        assert_eq!(both(&view), Next::SpawnReplan);

        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;

        assert_eq!(stages_run(&pool, job_id).await, vec!["replan"]);
        assert_eq!(skips_said(&feed_texts(&pool).await), 0);
    }

    /// The skip is said only once it is what decided the step. While items are still to run the
    /// view reads `Skipped` — nothing has passed yet — and has decided nothing.
    #[test]
    fn a_skipped_review_decides_only_once_the_round_has_nothing_left_to_run() {
        use ItemState::*;
        assert_eq!(
            both(&view(true, &[GateFailed], ReviewState::Skipped)),
            Next::Finish(Outcome::GateFailed)
        );
        assert!(the_skip_decided(&view(
            true,
            &[GateFailed],
            ReviewState::Skipped
        )));
        assert!(
            !the_skip_decided(&view(true, &[GateFailed, Pending], ReviewState::Skipped)),
            "an item still to run: the skip has decided nothing yet"
        );
        assert!(
            !the_skip_decided(&view(true, &[Cancelled], ReviewState::Skipped)),
            "a cancelled job ends at the short-circuit, review or no review"
        );
        assert!(!the_skip_decided(&view(
            true,
            &[GateFailed],
            ReviewState::NotWanted
        )));
    }

    /// A review node that has landed, with the stream it printed.
    async fn seed_review(pool: &sqlx::SqlitePool, job_id: i64, status: &str, stdout: &str) {
        let run_id = seed_node(pool, job_id, "review", status).await;
        sqlx::query("UPDATE runs SET stdout = ? WHERE id = ?")
            .bind(stdout)
            .bind(run_id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// A review that never reached the model has judged nothing, and is run once more.
    #[tokio::test]
    async fn a_review_that_failed_on_a_transient_api_error_is_run_again() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = job_ready_to_review(&pool, worktree.path()).await;
        seed_review(
            &pool,
            job_id,
            "failed",
            crate::execution::runner::REVIEW_THAT_NEVER_REACHED_THE_API,
        )
        .await;

        let view = load_view(&pool, job_id).await.unwrap();
        assert_eq!(view.review, ReviewState::Retry);
        assert_eq!(both(&view), Next::SpawnReview);

        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;

        assert_eq!(stages_run(&pool, job_id).await, vec!["review", "review"]);
        let told = feed_texts(&pool).await;
        assert!(
            told.iter().any(|line| line.contains("run once more")),
            "a second review has to be said out loud, with why: {told:?}"
        );
    }

    /// Once per round, counted from the rows: a network that stays down costs one extra node, and
    /// then the round closes exactly as it did before.
    #[tokio::test]
    async fn a_second_review_that_fails_the_same_way_closes_the_round() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["passed", "passed"]).await;
        for _ in 0..2 {
            seed_review(
                &pool,
                job_id,
                "failed",
                crate::execution::runner::REVIEW_THAT_NEVER_REACHED_THE_API,
            )
            .await;
        }

        let view = load_view(&pool, job_id).await.unwrap();
        assert_eq!(
            view.review,
            ReviewState::Done,
            "the round already had its one retry"
        );
        assert_eq!(both(&view), Next::Finish(Outcome::Completed));
    }

    /// Every other way a review can end is a review that happened: a failure the network had
    /// nothing to do with, or a `timed_out` or `cancelled` review.
    #[tokio::test]
    async fn a_review_that_failed_for_any_other_reason_is_still_done() {
        let refused = r#"{"type":"result","subtype":"success","is_error":true,"terminal_reason":"api_error","api_error_status":400,"result":"API Error: 400"}"#;
        let max_turns = r#"{"type":"result","subtype":"error_max_turns","is_error":true,"terminal_reason":"max_turns","result":""}"#;
        let transient = crate::execution::runner::REVIEW_THAT_NEVER_REACHED_THE_API;
        for (status, stdout) in [
            ("failed", refused),
            ("failed", max_turns),
            ("failed", ""),
            ("timed_out", transient),
            ("cancelled", transient),
        ] {
            let pool = test_pool().await;
            let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
            seed_items(&pool, job_id, &["passed"]).await;
            seed_review(&pool, job_id, status, stdout).await;

            let view = load_view(&pool, job_id).await.unwrap();
            assert_eq!(
                view.review,
                ReviewState::Done,
                "a review that ended {status}: {stdout}"
            );
            assert_eq!(both(&view), Next::Finish(Outcome::Completed));
        }
    }

    /// Ending #1. `completed` and not `stopped`, because the node that just looked at the work is
    /// the one saying the work is over — the best evidence this system can get for that claim.
    #[tokio::test]
    async fn a_replan_that_says_done_ends_the_job_completed() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = seed_closed_round(
            &pool,
            worktree.path(),
            "completed",
            Some(r#"{"done": true, "why": "the task is met"}"#),
        )
        .await;

        let job = load_job(&pool, job_id).await.unwrap();
        reconcile_nodes(&state, &job).await.unwrap();

        assert_eq!(round_counters(&pool, job_id).await.2, 1, "replan_done");
        assert_eq!(
            both(&load_view(&pool, job_id).await.unwrap()),
            Next::Finish(Outcome::Completed)
        );
        assert!(
            feed_kinds(&pool)
                .await
                .contains(&"job_replanned".to_owned())
        );
    }

    /// Ordinals CONTINUE across rounds: they are half `job_nodes`'s primary key and `advance` binds
    /// them into its lookups, so restarting them per round would collide on the first insert.
    #[tokio::test]
    async fn a_replan_with_items_opens_the_next_round_past_the_old_ordinals() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = seed_closed_round(
            &pool,
            worktree.path(),
            "completed",
            Some(r#"{"items": [{"description": "one more thing"}]}"#),
        )
        .await;

        let job = load_job(&pool, job_id).await.unwrap();
        reconcile_nodes(&state, &job).await.unwrap();

        let (round, dry, done) = round_counters(&pool, job_id).await;
        assert_eq!(
            (round, dry, done),
            (1, 0, 0),
            "a round that added work is not dry"
        );
        assert_eq!(job_status(&pool, job_id).await, "running");

        let placed: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT ordinal, round FROM job_nodes WHERE job_id = ? AND ordinal IS NOT NULL ORDER BY ordinal",
        )
        .bind(job_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(placed, vec![(0, 0), (1, 0), (2, 1)]);
        assert_eq!(
            both(&load_view(&pool, job_id).await.unwrap()),
            Next::SpawnImplement(vec![2])
        );
    }

    /// A round opens whole or not at all: its items and the `replan_run_id` marker are one
    /// transaction, so a crash between them cannot open the same round twice.
    #[tokio::test]
    async fn a_round_that_dies_while_opening_is_not_opened_twice() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = seed_closed_round(
            &pool,
            worktree.path(),
            "completed",
            Some(r#"{"items": [{"description": "one more thing"}]}"#),
        )
        .await;
        // The crash, stood in for by the round counter's write failing after the items went in.
        sqlx::query(
            "CREATE TRIGGER die_opening_the_round BEFORE UPDATE OF round ON jobs
             BEGIN SELECT RAISE(ABORT, 'simulated crash'); END",
        )
        .execute(&pool)
        .await
        .unwrap();

        let job = load_job(&pool, job_id).await.unwrap();
        assert!(reconcile_nodes(&state, &job).await.is_err());
        let items: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM job_nodes WHERE job_id = ? AND ordinal IS NOT NULL",
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            items, 2,
            "the new round's items outlived the round that failed to open"
        );

        sqlx::query("DROP TRIGGER die_opening_the_round")
            .execute(&pool)
            .await
            .unwrap();
        let job = load_job(&pool, job_id).await.unwrap();
        reconcile_nodes(&state, &job).await.unwrap();
        let placed: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT ordinal, round FROM job_nodes WHERE job_id = ? AND ordinal IS NOT NULL ORDER BY ordinal",
        )
        .bind(job_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            placed,
            vec![(0, 0), (1, 0), (2, 1)],
            "the round was opened twice"
        );
        assert_eq!(round_counters(&pool, job_id).await.0, 1);
    }

    /// The whole reason `jobs.replan_run_id` exists, stated as the loop it prevents.
    #[tokio::test]
    async fn a_dry_replan_is_counted_once_however_many_ticks_pass() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = seed_closed_round(
            &pool,
            worktree.path(),
            "completed",
            Some(r#"{"items": []}"#),
        )
        .await;

        for _ in 0..3 {
            let job = load_job(&pool, job_id).await.unwrap();
            reconcile_nodes(&state, &job).await.unwrap();
        }

        let (round, dry, _) = round_counters(&pool, job_id).await;
        assert_eq!(
            (round, dry),
            (1, 1),
            "three ticks, one answer: a dry round is still one round"
        );
        // One short of the brake, so the job asks again rather than ending.
        assert_eq!(
            both(&load_view(&pool, job_id).await.unwrap()),
            Next::SpawnReplan
        );
    }

    /// The replan names the unfinished items it takes over, one-based as it was shown them.
    #[test]
    fn a_replan_item_names_the_unfinished_items_it_takes_over() {
        let planned = parse_plan(
            Some(
                br#"{"items": [{"description": "again", "replaces": [3, 1]}, {"description": "new"}]}"#,
            ),
            5,
            None,
        )
        .unwrap();
        assert_eq!(planned.items.len(), 2);
        // One-based as the prompt lists them, zero-based as the rows store them.
        assert_eq!(planned.replaces, vec![0, 2]);

        let nothing = parse_plan(
            Some(br#"{"items": [{"description": "x", "replaces": [0]}, {"description": "y"}]}"#),
            5,
            None,
        )
        .unwrap();
        assert!(nothing.replaces.is_empty(), "a zero names no item");
    }

    /// The fallback in `item_state_from` is `Pending`, so a status it did not know would come back
    /// as work to START, costing a second run of a finished item.
    #[test]
    fn a_superseded_item_is_read_back_as_superseded_and_not_as_work_to_do() {
        assert_eq!(
            item_state_from(STATUS_SUPERSEDED, 0, 0),
            ItemState::Superseded
        );
        assert_eq!(ItemState::Superseded.claimable_as(), None);
    }

    /// A failed round-0 item redone and passed in round 1 must not leave the job `failed`.
    #[test]
    fn a_failure_a_later_round_took_over_no_longer_decides_the_ending() {
        let closing = |items: &[ItemState], replanned: Replan, max_rounds: i64| {
            view_in_round(
                items,
                ReviewState::Done,
                RoundState {
                    round: 1,
                    max_rounds,
                    replanned,
                    a_broken_item_may_go_round_again: true,
                    ..RoundState::default()
                },
            )
        };
        let taken_over = [ItemState::Superseded, ItemState::Passed];
        let not_taken_over = [ItemState::Failed, ItemState::Passed];

        // The replan confirmed the task is met: completed.
        assert_eq!(
            both(&closing(&taken_over, Replan::Done, 3)),
            Next::Finish(Outcome::Completed)
        );
        // Out of rounds with nobody confirming: stopped, not `failed`.
        assert_eq!(
            both(&closing(&taken_over, Replan::NotYet, 2)),
            Next::Finish(Outcome::Stopped)
        );
        // A failure nothing took over still decides, exactly as before.
        assert_eq!(
            both(&closing(&not_taken_over, Replan::NotYet, 2)),
            Next::Finish(Outcome::Failed)
        );
    }

    /// The next round marks what it takes over, and only what may be taken over: an unfinished item
    /// of an earlier round. A number naming finished work is ignored rather than trusted.
    #[tokio::test]
    async fn opening_a_round_supersedes_only_the_unfinished_items_it_names() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_worktree(&pool, job_id, worktree.path()).await;
        seed_items(&pool, job_id, &["failed", "passed", "gate_failed"]).await;
        sqlx::query("UPDATE jobs SET max_rounds = 5 WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        seed_node(&pool, job_id, "replan", "completed").await;
        write_plan(
            worktree.path(),
            r#"{"items": [{"description": "item 1 again", "replaces": [1, 2]}, {"description": "new"}]}"#,
        )
        .await;

        let job = load_job(&pool, job_id).await.unwrap();
        reconcile_nodes(&state, &job).await.unwrap();

        let statuses: Vec<String> =
            sqlx::query_scalar("SELECT status FROM job_nodes WHERE job_id = ? AND ordinal IS NOT NULL ORDER BY ordinal")
                .bind(job_id)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            statuses,
            [
                STATUS_SUPERSEDED,
                "passed",
                "gate_failed",
                "pending",
                "pending"
            ],
            "item 1 taken over, item 2 was finished and stays, item 3 was not named and stays"
        );
    }

    /// Told how to take a failure over when there is one, and not burdened with it when there is not.
    #[test]
    fn a_replan_is_told_how_to_take_over_what_broke_and_only_when_something_did() {
        let broke = Unfinished {
            ordinal: 0,
            description: "the flaky test".to_owned(),
            gate_output: None,
        };
        let with = replan_prompt("t", 0, &[], "/wt/.nucleos", None, &[broke]);
        assert!(with.contains("\"replaces\": [N]"), "{with}");
        assert!(with.contains("\"replaces\": []"), "{with}");
        let without = replan_prompt("t", 0, &[], "/wt/.nucleos", None, &[]);
        assert!(!without.contains("replaces"), "{without}");
    }

    /// A formatting-only retry must not run the whole suite through `| tail`, which looks like a hang.
    #[test]
    fn an_implement_node_is_told_the_gate_runs_the_suite_so_it_need_not() {
        let first = implement_prompt("x", 0, 1, "/wt/.nucleos", &[], None, None);
        assert!(
            first.contains("do not run the whole suite yourself"),
            "{first}"
        );
        assert!(first.contains("taken for a hang"), "{first}");
        let retry = implement_prompt(
            "x",
            0,
            1,
            "/wt/.nucleos",
            &[],
            Some("gates FAILED:\n  core: fmt"),
            None,
        );
        assert!(
            retry.contains("re-run that step, not the whole gate"),
            "{retry}"
        );
    }

    /// A replan that could not answer stops the job; it does not fail it.
    #[tokio::test]
    async fn a_replan_that_could_not_answer_stops_the_job_rather_than_failing_it() {
        for (run_status, answer) in [("failed", None), ("completed", None)] {
            let pool = test_pool().await;
            let state = test_state(pool.clone()).await;
            let worktree = tempfile::tempdir().unwrap();
            let job_id = seed_closed_round(&pool, worktree.path(), run_status, answer).await;

            let job = load_job(&pool, job_id).await.unwrap();
            reconcile_nodes(&state, &job).await.unwrap();

            assert_eq!(
                job_status(&pool, job_id).await,
                STATUS_STOPPED,
                "{run_status}"
            );
            assert!(feed_kinds(&pool).await.contains(&"job_stopped".to_owned()));
        }
    }

    /// Truncation is reported, never silent: a queue quietly cut from seven to five would read
    /// downstream as "the planner found five things".
    #[tokio::test]
    async fn a_plan_above_the_ceiling_is_cut_and_the_feed_says_by_how_much() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_worktree(&pool, job_id, worktree.path()).await;
        seed_node(&pool, job_id, "plan", "completed").await;
        let seven: Vec<String> = (0..7)
            .map(|n| format!(r#"{{"description":"item {n}"}}"#))
            .collect();
        write_plan(
            worktree.path(),
            &format!(r#"{{"items":[{}]}}"#, seven.join(",")),
        )
        .await;

        let job = load_job(&pool, job_id).await.unwrap();
        reconcile_nodes(&state, &job).await.unwrap();

        assert_eq!(item_statuses(&pool, job_id).await.len(), 5);
        let (summary, subject): (String, Option<String>) =
            sqlx::query_as("SELECT summary, subject FROM feed WHERE kind = 'job_planned'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(subject, Some(format!("job:{job_id}")));
        assert!(
            summary.contains('2'),
            "the feed must say what was left out: {summary}"
        );
    }

    /// The hint has to survive the gap between the plan node and the implement node, which is a
    /// database row. An item with no hint stores NULL rather than `[]`, which would read as "no files".
    #[tokio::test]
    async fn planned_file_hints_are_stored_with_the_item() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_worktree(&pool, job_id, worktree.path()).await;
        seed_node(&pool, job_id, "plan", "completed").await;
        write_plan(
            worktree.path(),
            r#"{"items":[{"description":"hinted","files":["core/src/job.rs","core/src/runs.rs"]},
                        {"description":"unhinted"}]}"#,
        )
        .await;

        let job = load_job(&pool, job_id).await.unwrap();
        reconcile_nodes(&state, &job).await.unwrap();

        let stored: Vec<Option<String>> = sqlx::query_scalar(
            "SELECT files FROM job_nodes WHERE job_id = ? AND ordinal IS NOT NULL ORDER BY ordinal",
        )
        .bind(job_id)
        .fetch_all(&pool)
        .await
        .unwrap();

        let hinted: Vec<String> =
            serde_json::from_str(stored[0].as_deref().expect("a hinted item keeps its hint"))
                .expect("the hint is stored as a JSON array");
        assert_eq!(hinted, vec!["core/src/job.rs", "core/src/runs.rs"]);
        assert_eq!(stored[1], None, "no hint is NULL, not an empty array");
    }

    // ---- the brakes between nodes --------------------------------------------------------------

    async fn set_budget(pool: &sqlx::SqlitePool, window: Option<f64>, hourly: Option<f64>) {
        sqlx::query(
            "UPDATE autopilot_global
             SET budget_limit_usd = ?, budget_hourly_limit_usd = ?, budget_per_run_reserve_usd = 1.0",
        )
        .bind(window)
        .bind(hourly)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_job_run(pool: &sqlx::SqlitePool, job_id: i64, cost: f64) {
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, job_id, cost_usd, created_at, completed_at)
             VALUES ('a node', 'completed', 'worktree', ?, ?, ?, ?)",
        )
        .bind(job_id)
        .bind(cost)
        .bind(Utc::now().to_rfc3339())
        .bind(Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .unwrap();
    }

    /// A job's own allowance STOPS it and never parks it: a calendar window reopens, a task's
    /// allowance does not, so a parked job would wait for the four-hour ceiling.
    #[tokio::test]
    async fn a_job_that_spent_its_own_allowance_stops_rather_than_waiting() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        set_budget(&pool, None, None).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_job_run(&pool, job_id, 4.5).await;

        // The house limit is off, so anything that fires here is the job's own.
        sqlx::query("UPDATE jobs SET budget_usd = 5.0 WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        let job = load_job(&pool, job_id).await.unwrap();
        assert!(
            matches!(brakes(&state, &job, Utc::now()).await, Brake::Stop { .. }),
            "spent 4.50 of 5.00 and the next node reserves 1.00"
        );

        // Room for another node: the test is about the NEXT one, never the one in flight.
        sqlx::query("UPDATE jobs SET budget_usd = 20.0 WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        let job = load_job(&pool, job_id).await.unwrap();
        assert!(matches!(brakes(&state, &job, Utc::now()).await, Brake::Go));
    }

    /// A NULL allowance means "only the house limit governs", which is what every `graph:` rule has
    /// always meant. A job that spent plenty is untouched by a brake it never asked for.
    #[tokio::test]
    async fn a_job_with_no_allowance_of_its_own_is_governed_only_by_the_house() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        set_budget(&pool, None, None).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_job_run(&pool, job_id, 500.0).await;

        let job = load_job(&pool, job_id).await.unwrap();
        assert_eq!(job.budget_usd, None);
        assert!(matches!(brakes(&state, &job, Utc::now()).await, Brake::Go));
    }

    /// The house budget against the four shapes of job, and only one of them escapes it.
    #[tokio::test]
    async fn only_a_commissioned_job_with_an_allowance_escapes_the_house_budget() {
        // A house limit already spent past, so anything the house governs stops here.
        async fn bench(rule: Option<&str>, allowance: Option<f64>) -> (AppState, JobRow) {
            let pool = test_pool().await;
            let state = test_state(pool.clone()).await;
            set_budget(&pool, Some(5.0), None).await;
            let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
            seed_job_run(&pool, job_id, 50.0).await;
            sqlx::query("UPDATE jobs SET rule_name = ?, budget_usd = ? WHERE id = ?")
                .bind(rule)
                .bind(allowance)
                .bind(job_id)
                .execute(&pool)
                .await
                .unwrap();
            let job = load_job(&pool, job_id).await.unwrap();
            (state, job)
        }

        // Nobody asked for it: the house governs however it was configured.
        let (state, job) = bench(Some("nightly"), Some(500.0)).await;
        assert!(
            !matches!(brakes(&state, &job, Utc::now()).await, Brake::Go),
            "a scheduled job walked past the house budget"
        );

        // Asked for, but named no number of its own — so the house limit is the ONLY bound there
        // is, and taking it away would leave nothing. This is the arm that keeps the exemption
        // safe rather than merely narrow.
        let (state, job) = bench(None, None).await;
        assert!(
            !matches!(brakes(&state, &job, Utc::now()).await, Brake::Go),
            "a job with no allowance of its own was left unbounded"
        );

        // Asked for AND given a number: the owner's spend decision, and it is the one that governs.
        let (state, job) = bench(None, Some(500.0)).await;
        assert!(
            matches!(brakes(&state, &job, Utc::now()).await, Brake::Go),
            "work the owner commissioned and funded was paced by the house anyway"
        );

        // And the exemption reaches the house budget and nothing else: the job's OWN allowance,
        // spent, still stops it.
        let (state, job) = bench(None, Some(10.0)).await;
        assert!(
            matches!(brakes(&state, &job, Utc::now()).await, Brake::Stop { .. }),
            "the exemption swallowed the job's own ceiling as well"
        );
    }

    async fn exclude(pool: &sqlx::SqlitePool, project_id: &str, low: i64, high: i64) {
        sqlx::query(
            "INSERT INTO fleet_exclusions
                 (project_id, job_low, job_high, proposal_id, created_at)
             VALUES (?, ?, ?, 1, '2026-08-15T00:00:00Z')",
        )
        .bind(project_id)
        .bind(low)
        .bind(high)
        .execute(pool)
        .await
        .unwrap();
    }

    /// The whole journey, with nothing along it faked.
    #[tokio::test]
    async fn asking_approving_and_waiting_is_one_unbroken_chain() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        set_budget(&pool, None, None).await;
        let low = seed_job(&pool, "project-a", "running").await.unwrap();
        let high = seed_job(&pool, "project-a", "running").await.unwrap();

        // 1. Somebody draws the edge. Nothing about scheduling changes yet.
        let proposal = crate::governance::exclusion::propose(&pool, high, low, &[])
            .await
            .unwrap();
        crate::execution::concurrency::claim(
            &pool,
            "project-a",
            crate::execution::worktree::Owner::Job(low),
        )
        .await
        .unwrap();
        let high_row = load_job(&pool, high).await.unwrap();
        assert!(
            matches!(brakes(&state, &high_row, Utc::now()).await, Brake::Go),
            "a request that nobody has approved must not hold anything"
        );

        // 2. Somebody approves it. Only now is there a rule.
        let approved = crate::governance::exclusion::approve(&pool, proposal)
            .await
            .unwrap();
        assert!(
            matches!(approved, crate::governance::exclusion::Approved::Written(_)),
            "got {approved:?}"
        );

        // 3. The higher job waits, and the reason names what to wait for.
        let Brake::Park { reason, detail } = brakes(&state, &high_row, Utc::now()).await else {
            panic!("the higher job must wait while its partner holds a slot");
        };
        assert_eq!(reason, "excluded");
        assert!(detail.contains(&format!("job {low}")), "got: {detail}");
        // And it is written on the job itself, which is what the card reads.
        park(&state, &high_row, reason, &detail).await;
        let parked = load_job(&pool, high).await.unwrap();
        assert_eq!(parked.status, "waiting");
        assert_eq!(parked.wait_reason.as_deref(), Some("excluded"));

        // 4. The partner finishes. Nobody presses anything.
        crate::execution::concurrency::release(&pool, crate::execution::worktree::Owner::Job(low))
            .await
            .unwrap();
        resume(&pool, high).await.unwrap();
        let woken = load_job(&pool, high).await.unwrap();
        assert_eq!(
            woken.wait_reason, None,
            "the note outlives the pause it explains"
        );
        assert!(matches!(
            brakes(&state, &woken, Utc::now()).await,
            Brake::Go
        ));
    }

    /// One of the two waits on the other's SLOT, and it is always the same one.
    #[tokio::test]
    async fn the_higher_job_waits_for_its_partner_and_the_lower_one_never_does() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        set_budget(&pool, None, None).await;
        let low = seed_job(&pool, "project-a", "running").await.unwrap();
        let high = seed_job(&pool, "project-a", "running").await.unwrap();
        exclude(&pool, "project-a", low, high).await;
        crate::execution::concurrency::claim(
            &pool,
            "project-a",
            crate::execution::worktree::Owner::Job(low),
        )
        .await
        .unwrap();

        let high_row = load_job(&pool, high).await.unwrap();
        let Brake::Park { reason, detail } = brakes(&state, &high_row, Utc::now()).await else {
            panic!("the higher job must wait while its partner holds a slot");
        };
        assert_eq!(reason, "excluded");
        assert!(
            detail.contains(&format!("job {low}")),
            "the reason has to name what to wait for, got: {detail}"
        );

        // The other side of the same rule, at the same moment: never parked by a partner that is
        // merely live. Both hold slots for their whole lives, so a slot-wait would park both.
        let low_row = load_job(&pool, low).await.unwrap();
        assert!(matches!(
            brakes(&state, &low_row, Utc::now()).await,
            Brake::Go
        ));
    }

    /// The other start order. The higher job got going first and has a node running when the lower
    /// one comes to start its own.
    #[tokio::test]
    async fn the_lower_job_waits_for_a_node_its_partner_already_has_running() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        set_budget(&pool, None, None).await;
        let low = seed_job(&pool, "project-a", "running").await.unwrap();
        let high = seed_job(&pool, "project-a", "running").await.unwrap();
        exclude(&pool, "project-a", low, high).await;
        for job in [low, high] {
            crate::execution::concurrency::claim(
                &pool,
                "project-a",
                crate::execution::worktree::Owner::Job(job),
            )
            .await
            .unwrap();
        }
        let node = seed_node(&pool, high, "implement", "running").await;

        let low_row = load_job(&pool, low).await.unwrap();
        let Brake::Park { reason, detail } = brakes(&state, &low_row, Utc::now()).await else {
            panic!("the lower job started a node beside its excluded partner's running one");
        };
        assert_eq!(reason, "excluded");
        assert!(detail.contains(&format!("job {high}")), "got: {detail}");

        // A node paused on a person is still a node in the tree.
        sqlx::query("UPDATE runs SET status = 'awaiting_approval' WHERE id = ?")
            .bind(node)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            brakes(&state, &low_row, Utc::now()).await,
            Brake::Park { .. }
        ));

        // The node lands: the lower job goes, and the higher one is the one that now waits.
        sqlx::query("UPDATE runs SET status = 'completed' WHERE id = ?")
            .bind(node)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            brakes(&state, &low_row, Utc::now()).await,
            Brake::Go
        ));
        let high_row = load_job(&pool, high).await.unwrap();
        assert!(matches!(
            brakes(&state, &high_row, Utc::now()).await,
            Brake::Park { .. }
        ));
    }

    /// The brake lifts by itself, which is why it is a `Park` and not a `Stop`.
    #[tokio::test]
    async fn the_wait_ends_when_the_slot_goes_back_or_the_rule_is_revoked() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        set_budget(&pool, None, None).await;
        let low = seed_job(&pool, "project-a", "running").await.unwrap();
        let high = seed_job(&pool, "project-a", "running").await.unwrap();
        exclude(&pool, "project-a", low, high).await;
        crate::execution::concurrency::claim(
            &pool,
            "project-a",
            crate::execution::worktree::Owner::Job(low),
        )
        .await
        .unwrap();
        let high_row = load_job(&pool, high).await.unwrap();
        assert!(matches!(
            brakes(&state, &high_row, Utc::now()).await,
            Brake::Park { .. }
        ));

        crate::execution::concurrency::release(&pool, crate::execution::worktree::Owner::Job(low))
            .await
            .unwrap();
        assert!(matches!(
            brakes(&state, &high_row, Utc::now()).await,
            Brake::Go
        ));

        // And with the slot taken again, revoking the rule releases it just the same.
        crate::execution::concurrency::claim(
            &pool,
            "project-a",
            crate::execution::worktree::Owner::Job(low),
        )
        .await
        .unwrap();
        assert!(matches!(
            brakes(&state, &high_row, Utc::now()).await,
            Brake::Park { .. }
        ));
        sqlx::query("UPDATE fleet_exclusions SET revoked_at = '2026-08-15T01:00:00Z'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            brakes(&state, &high_row, Utc::now()).await,
            Brake::Go
        ));
    }

    /// The hourly brake lifts by itself, so the job comes back; the window ceiling does not lift before the period rolls over.
    #[tokio::test]
    async fn an_hourly_brake_parks_a_job_and_a_spent_window_ends_it() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["pending"]).await;
        set_budget(&pool, None, Some(0.0)).await;

        let job = load_job(&pool, job_id).await.unwrap();
        assert_eq!(advance(&state, &job, Utc::now()).await, Pass::Stopped);
        assert_eq!(job_status(&pool, job_id).await, "waiting");
        let reason: Option<String> =
            sqlx::query_scalar("SELECT wait_reason FROM jobs WHERE id = ?")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(reason.as_deref(), Some("budget"));

        set_budget(&pool, Some(0.0), None).await;
        resume(&pool, job_id).await.unwrap();
        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;

        assert_eq!(job_status(&pool, job_id).await, STATUS_STOPPED);
        assert!(feed_kinds(&pool).await.contains(&"job_stopped".to_owned()));
    }

    #[tokio::test]
    async fn quota_brake_parks_with_wait_reason_quota_when_the_reset_comes_before_end_of_life() {
        let pool = test_pool().await;
        let reset = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        let state = quota_state(pool.clone(), Some(&reset)).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["pending"]).await;

        let job = load_job(&pool, job_id).await.unwrap();
        assert_eq!(advance(&state, &job, Utc::now()).await, Pass::Stopped);
        assert_eq!(job_status(&pool, job_id).await, "waiting");
        let reason: Option<String> =
            sqlx::query_scalar("SELECT wait_reason FROM jobs WHERE id = ?")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(reason.as_deref(), Some("quota"));
    }

    #[tokio::test]
    async fn quota_brake_stops_and_hands_back_the_partial_when_the_reset_is_after_end_of_life() {
        for reset in [
            Some((Utc::now() + chrono::Duration::hours(5)).to_rfc3339()),
            None,
        ] {
            let pool = test_pool().await;
            let state = quota_state(pool.clone(), reset.as_deref()).await;
            let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
            seed_items(&pool, job_id, &["pending"]).await;

            let job = load_job(&pool, job_id).await.unwrap();
            advance(&state, &job, Utc::now()).await;
            assert_eq!(job_status(&pool, job_id).await, STATUS_STOPPED);
            assert!(feed_kinds(&pool).await.contains(&"job_stopped".to_owned()));
        }
    }

    #[tokio::test]
    async fn quota_brake_holds_a_job_with_its_own_allowance() {
        let pool = test_pool().await;
        let reset = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        let state = quota_state(pool.clone(), Some(&reset)).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        sqlx::query("UPDATE jobs SET budget_usd = 10.0 WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        seed_items(&pool, job_id, &["pending"]).await;

        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;
        let reason: Option<String> =
            sqlx::query_scalar("SELECT wait_reason FROM jobs WHERE id = ?")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(reason.as_deref(), Some("quota"));
    }

    /// The number in that line is what the night left behind, and a retriable item is work.
    #[tokio::test]
    async fn a_stopped_job_counts_a_retriable_item_among_the_unfinished() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        sqlx::query("UPDATE jobs SET gate_retries = 1 WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        // The row a red gate with a retry left behind, written the way `record_gate` writes it: the
        // status still says `gate_failed`, and it is the attempt count read beside the job's budget
        // that makes the item retriable rather than finished with.
        seed_items(&pool, job_id, &["gate_failed", "pending"]).await;
        sqlx::query(
            "UPDATE job_nodes SET gate_status = 'failed', gate_attempts = 1
             WHERE job_id = ? AND ordinal = 0",
        )
        .bind(job_id)
        .execute(&pool)
        .await
        .unwrap();
        // The window ceiling, because it is the brake that stops rather than parks.
        set_budget(&pool, Some(0.0), None).await;

        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;

        assert_eq!(job_status(&pool, job_id).await, STATUS_STOPPED);
        let summary: String =
            sqlx::query_scalar("SELECT summary FROM feed WHERE kind = 'job_stopped'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            summary.contains("2 item(s) unfinished"),
            "the retriable item is work the queue still owed a run: {summary}"
        );
    }

    /// The brake is checked on every pass, not only at admission.
    #[tokio::test]
    async fn the_attention_brake_refuses_the_next_node_but_never_the_gate() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        // `project_root` is the tempdir so the gate configuration below is genuinely absent rather
        // than unreadable — this test is about the brake, not about gate configuration.
        sqlx::query("UPDATE jobs SET project_root = ? WHERE id = ?")
            .bind(worktree.path().to_string_lossy().into_owned())
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        seed_worktree(&pool, job_id, worktree.path()).await;
        seed_items(&pool, job_id, &["implemented", "pending"]).await;
        sqlx::query(
            "INSERT INTO attention_heartbeats (scope, project_id, last_seen_at) VALUES ('project', 'project-a', ?)",
        )
        .bind(Utc::now().to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();

        // to measure would leave the tree holding edits nothing verified.
        let job = load_job(&pool, job_id).await.unwrap();
        assert_eq!(advance(&state, &job, Utc::now()).await, Pass::Continued);
        assert_eq!(item_statuses(&pool, job_id).await[0], "passed");

        // The next item, though, does not start.
        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;
        assert_eq!(job_status(&pool, job_id).await, "waiting");
        assert_eq!(item_statuses(&pool, job_id).await[1], "pending");
    }

    /// The same setup as the test above, with the brake switched off in the project's rules.
    #[tokio::test]
    async fn a_project_that_switched_the_brake_off_is_not_parked_by_a_present_owner() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        crate::project::rules::testing::publish_rules("project-a", "attention_brake: false\n");
        let state = AppState {
            machine_config_root: Some(worktree.path().to_path_buf()),
            ..state
        };
        sqlx::query("UPDATE jobs SET project_root = ? WHERE id = ?")
            .bind(worktree.path().to_string_lossy().into_owned())
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        seed_worktree(&pool, job_id, worktree.path()).await;
        seed_items(&pool, job_id, &["implemented", "pending"]).await;
        sqlx::query(
            "INSERT INTO attention_heartbeats (scope, project_id, last_seen_at) VALUES ('project', 'project-a', ?)",
        )
        .bind(Utc::now().to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();

        let job = load_job(&pool, job_id).await.unwrap();
        assert_eq!(advance(&state, &job, Utc::now()).await, Pass::Continued);

        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;

        // What this asserts is the brake and only the brake: the job is not parked, and not parked
        // for this reason. Whether the next node then reaches `running` is the spawn path's
        // business: it provisions a checkout and starts a CLI, which this bench does not set up.
        assert_ne!(
            job_status(&pool, job_id).await,
            "waiting",
            "the brake is off, so the owner being present must not park this job"
        );
        let reason: Option<String> =
            sqlx::query_scalar("SELECT wait_reason FROM jobs WHERE id = ?")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_ne!(reason.as_deref(), Some("attention"));
    }

    /// The owner is at the keyboard for `project-a`: the heartbeat the attention check reads.
    async fn the_owner_is_present(pool: &sqlx::SqlitePool) {
        sqlx::query(
            "INSERT INTO attention_heartbeats (scope, project_id, last_seen_at) VALUES ('project', 'project-a', ?)",
        )
        .bind(Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .unwrap();
    }

    /// Rules nobody can read leave the brake ON: being wrong this way costs a job that waits, and
    /// being wrong the other way starts a node in a worktree somebody is using.
    #[tokio::test]
    async fn rules_that_cannot_be_read_leave_the_attention_brake_on() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        crate::project::rules::testing::publish_unreadable(
            "project-a",
            "autopilot",
            "unknown field `attention_brak`",
        );
        the_owner_is_present(&pool).await;

        let job = load_job(&pool, job_id).await.unwrap();

        assert!(matches!(
            brakes(&state, &job, Utc::now()).await,
            Brake::Park {
                reason: "attention",
                ..
            }
        ));
    }

    /// The brake is read at every check, not once: a switch published between two checks governs the second.
    #[tokio::test]
    async fn the_attention_brake_follows_a_switch_published_between_two_checks() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        the_owner_is_present(&pool).await;
        let job = load_job(&pool, job_id).await.unwrap();

        crate::project::rules::testing::publish_rules("project-a", "attention_brake: false\n");
        assert!(matches!(brakes(&state, &job, Utc::now()).await, Brake::Go));

        crate::project::rules::testing::publish_rules("project-a", "attention_brake: true\n");
        assert!(matches!(
            brakes(&state, &job, Utc::now()).await,
            Brake::Park {
                reason: "attention",
                ..
            }
        ));
    }

    /// A gate configuration nobody can read means the measurement did not happen. It must not be
    /// recorded as a project with no gate, and it must never be a pass.
    #[tokio::test]
    async fn a_gate_configuration_that_cannot_be_read_errors_the_gate() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        crate::project::rules::testing::publish_unreadable(
            "project-a",
            "autopilot",
            "unknown field `gate_comand`",
        );
        sqlx::query("UPDATE jobs SET project_root = ? WHERE id = ?")
            .bind(worktree.path().to_string_lossy().into_owned())
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        seed_worktree(&pool, job_id, worktree.path()).await;
        seed_items(&pool, job_id, &["implemented", "implemented"]).await;

        let job = load_job(&pool, job_id).await.unwrap();
        gate_item(&state, &job, 0, 2).await;

        assert_eq!(item_statuses(&pool, job_id).await[0], "gate_errored");
    }

    /// The gate command is read at every gate: rules repaired after one errored gate are what the
    /// next item is measured by.
    #[tokio::test]
    async fn a_gate_command_published_after_an_unreadable_one_governs_the_next_item() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        sqlx::query("UPDATE jobs SET project_root = ? WHERE id = ?")
            .bind(worktree.path().to_string_lossy().into_owned())
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        seed_worktree(&pool, job_id, worktree.path()).await;
        seed_items(&pool, job_id, &["implemented", "implemented"]).await;
        let job = load_job(&pool, job_id).await.unwrap();

        crate::project::rules::testing::publish_unreadable(
            "project-a",
            "autopilot",
            "unknown field `gate_comand`",
        );
        gate_item(&state, &job, 0, 2).await;
        assert_eq!(item_statuses(&pool, job_id).await[0], "gate_errored");

        crate::project::rules::testing::publish_rules("project-a", "gate_command: git --version\n");
        gate_item(&state, &job, 1, 2).await;
        assert_eq!(item_statuses(&pool, job_id).await[1], "passed");
    }

    /// A pure capacity wait never ends a job: only the time it did not spend waiting for room counts.
    #[tokio::test]
    async fn a_job_parked_on_a_slot_does_not_expire_while_waiting() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["pending"]).await;
        wait(&pool, job_id, "slot").await.unwrap();
        let started = Utc::now() - MAX_JOB_LIFETIME - chrono::Duration::minutes(1);
        // The whole life was spent parked on the slot.
        sqlx::query("UPDATE jobs SET created_at = ?1, capacity_wait_since = ?1 WHERE id = ?2")
            .bind(started.to_rfc3339())
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();

        job_tick(&state, Utc::now()).await;

        assert_ne!(job_status(&pool, job_id).await, STATUS_EXPIRED);
        assert!(!feed_kinds(&pool).await.contains(&"job_expired".to_owned()));
    }

    /// A job that ran past the ceiling still expires, even if it also waited for a slot a little.
    #[tokio::test]
    async fn a_job_that_ran_past_the_ceiling_still_expires() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["pending"]).await;
        wait(&pool, job_id, "slot").await.unwrap();
        let started = Utc::now() - MAX_JOB_LIFETIME - chrono::Duration::minutes(30);
        sqlx::query("UPDATE jobs SET created_at = ?, waited_secs = 600 WHERE id = ?")
            .bind(started.to_rfc3339())
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();

        job_tick(&state, Utc::now()).await;

        assert_eq!(job_status(&pool, job_id).await, STATUS_EXPIRED);
        assert!(feed_kinds(&pool).await.contains(&"job_expired".to_owned()));
    }

    /// The life ceiling stops the node in flight, not only the job.
    #[tokio::test]
    async fn the_life_ceiling_stops_the_node_in_flight() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["running"]).await;
        let run_id = seed_node(&pool, job_id, "implement", "running").await;
        sqlx::query("UPDATE job_nodes SET run_id = ? WHERE job_id = ?")
            .bind(run_id)
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        let task = tokio::spawn(tokio::time::sleep(std::time::Duration::from_secs(60)));
        state
            .run_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(run_id, task.abort_handle());
        let started = Utc::now() - MAX_JOB_LIFETIME - chrono::Duration::minutes(1);
        sqlx::query("UPDATE jobs SET created_at = ? WHERE id = ?")
            .bind(started.to_rfc3339())
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();

        job_tick(&state, Utc::now()).await;

        assert_eq!(job_status(&pool, job_id).await, STATUS_EXPIRED);
        let run_status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            run_status, STATUS_CANCELLED,
            "the node outlived the job the ceiling retired"
        );
        assert!(
            !state
                .run_handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(&run_id),
            "the node's task was never stopped"
        );
        assert_eq!(item_statuses(&pool, job_id).await, vec![STATUS_CANCELLED]);
    }

    /// The life ceiling asks who commissioned the job, and answers with a different number.
    #[tokio::test]
    async fn a_commissioned_job_is_kept_to_its_own_clock_and_not_the_nightly_one() {
        async fn tick_at(age: chrono::Duration) -> (sqlx::SqlitePool, i64) {
            let pool = test_pool().await;
            let state = test_state(pool.clone()).await;
            let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
            seed_items(&pool, job_id, &["pending"]).await;
            seed_job_run(&pool, job_id, 50.0).await;
            sqlx::query(
                "UPDATE jobs SET rule_name = NULL, budget_usd = 25.0, created_at = ? WHERE id = ?",
            )
            .bind((Utc::now() - age).to_rfc3339())
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();

            job_tick(&state, Utc::now()).await;
            (pool, job_id)
        }

        // Past the ceiling that governs work nobody asked for, and this job was asked for.
        let (pool, job_id) = tick_at(MAX_JOB_LIFETIME + chrono::Duration::hours(1)).await;
        assert_ne!(
            job_status(&pool, job_id).await,
            STATUS_EXPIRED,
            "a job the owner commissioned was retired by the nightly ceiling"
        );

        // A whole night in, and still inside its own.
        let (pool, job_id) = tick_at(chrono::Duration::hours(8)).await;
        assert_ne!(
            job_status(&pool, job_id).await,
            STATUS_EXPIRED,
            "eight hours is the span an overnight run is asked for, and it did not survive it"
        );

        // Past its own, where the backstop is the point: the exemption is a longer clock, not none.
        let (pool, job_id) =
            tick_at(COMMISSIONED_JOB_LIFETIME + chrono::Duration::minutes(1)).await;
        assert_eq!(job_status(&pool, job_id).await, STATUS_EXPIRED);
        let told = feed_texts(&pool).await;
        assert!(
            told.iter().any(|line| line.contains("12-hour")),
            "the job was told the wrong ceiling had retired it: {told:?}"
        );
    }

    /// The panic button stops the chain, not just the node. It does not mark anything terminal,
    /// deliberately: the read fails closed, so a database hiccup that retired every job in flight
    /// would be a far worse failure than the one the switch is for.
    #[tokio::test]
    async fn the_kill_switch_stops_the_chain_without_destroying_it() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["pending"]).await;
        sqlx::query("UPDATE autopilot_global SET kill_switch = 1")
            .execute(&pool)
            .await
            .unwrap();

        job_tick(&state, Utc::now()).await;

        assert_eq!(job_status(&pool, job_id).await, "running");
        assert_eq!(item_statuses(&pool, job_id).await, vec!["pending"]);
        assert!(feed_kinds(&pool).await.is_empty());
    }

    // ---- the gate --------------------------------------------------------------------------

    /// Both readings are "did not pass", which makes this the easiest mistake to make: a `cargo`
    /// that would not start must reach the user as "not measured", never as "your tests failed".
    #[tokio::test]
    async fn a_gate_that_could_not_run_ends_a_job_differently_from_one_that_failed() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;

        let broken = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, broken, &["implemented"]).await;
        // A real place to put the red item's work back to: a checkout on record and the job's
        // footing at its HEAD. Without one the red gate ends `revert_failed`/`stopped`, which is a
        // third ending and not the one this test is about.
        let checkout = tempfile::tempdir().expect("a checkout for the red job");
        for args in [
            vec!["init"],
            vec!["config", "user.email", "test@x"],
            vec!["config", "user.name", "test"],
            vec!["commit", "--allow-empty", "-m", "seed"],
        ] {
            assert!(git_ok(checkout.path(), &args));
        }
        let footing = crate::execution::worktree::head_sha(checkout.path())
            .await
            .expect("the checkout's HEAD");
        seed_worktree(&pool, broken, checkout.path()).await;
        sqlx::query("UPDATE jobs SET head_sha = ? WHERE id = ?")
            .bind(&footing)
            .bind(broken)
            .execute(&pool)
            .await
            .unwrap();
        let row = load_job(&pool, broken).await.unwrap();
        assert_eq!(
            record_gate(
                &state,
                &row,
                0,
                crate::gate::GateOutcome::Failed {
                    exit_code: 101,
                    output: "test failed".into(),
                },
            )
            .await,
            Pass::Continued,
            "the premise: the red item was taken off the branch"
        );

        let unmeasured = seed_job(&pool, "project-b", "running").await.unwrap();
        seed_items(&pool, unmeasured, &["implemented"]).await;
        let row = load_job(&pool, unmeasured).await.unwrap();
        record_gate(
            &state,
            &row,
            0,
            crate::gate::GateOutcome::Errored {
                reason: "cargo not found".into(),
            },
        )
        .await;

        // The red job's item was reverted and marked `gate_failed`; the errored one was not
        // reverted at all (a gate that did not run judged nothing). The MARK is what these
        // assertions read.
        assert_eq!(
            both(&load_view(&pool, broken).await.unwrap()),
            Next::Finish(Outcome::GateFailed)
        );
        assert_eq!(
            both(&load_view(&pool, unmeasured).await.unwrap()),
            Next::Finish(Outcome::GateErrored)
        );
    }

    /// The retry budget is copied onto the job when it starts, or the config key is decoration.
    #[tokio::test]
    async fn a_jobs_retry_budget_comes_from_the_rule_that_started_it() {
        let pool = test_pool().await;
        let job_id = insert_job(
            &pool,
            &NewJob {
                project_id: "project-a",
                project_root: "/project/a",
                rule_name: Some("nightly-backlog"),
                prompt: "pull from the todo list and advance what you can",
                max_items: 5,
                gate_each: true,
                review: true,
                gate_retries: 2,
                head_sha: None,
                max_rounds: None,
                budget_usd: None,
                team_id: None,
                graph: None,
            },
        )
        .await
        .expect("start a job");

        let stored: i64 = sqlx::query_scalar("SELECT gate_retries FROM jobs WHERE id = ?")
            .bind(job_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            stored, 2,
            "the budget the rule asked for never reached the row the job actually runs on"
        );
    }

    /// A red gate with a retry left leaves the tree where it stands and asks for the item again.
    #[tokio::test]
    async fn a_red_gate_with_a_retry_left_keeps_the_tree() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        // Set on the row rather than asked for at creation: `NewJob` carries no retry budget yet,
        // and a job is what the column says it is whatever wrote it.
        sqlx::query("UPDATE jobs SET gate_retries = 1 WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        // `implemented` is the status an item is really in when the gate measures it — `next_step`
        // answers `RunGate` for exactly that state and no other.
        seed_items(&pool, job_id, &["implemented"]).await;
        let row = load_job(&pool, job_id).await.unwrap();

        record_gate(
            &state,
            &row,
            0,
            crate::gate::GateOutcome::Failed {
                exit_code: 1,
                output: "boom".into(),
            },
        )
        .await;

        let (attempts, output): (i64, Option<String>) = sqlx::query_as(
            "SELECT gate_attempts, gate_output FROM job_nodes WHERE job_id = ? AND ordinal = 0",
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            attempts, 1,
            "an uncounted red gate is a budget that never runs out"
        );
        assert_eq!(
            output.as_deref(),
            Some("boom"),
            "the retrying node has to be able to read what the gate said"
        );

        assert_eq!(
            both(&load_view(&pool, job_id).await.unwrap()),
            Next::SpawnImplement(vec![0]),
            "the queue has to come back to the same item, not stop and not step over it"
        );
    }

    /// Asking for the item again is not the same as starting it, and only one of those was tested.
    #[tokio::test(flavor = "current_thread")]
    async fn two_items_of_a_team_are_started_in_one_pass_and_a_third_is_not() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = walkable_repo("nucleos-job-parallel-", "git --version");
        let root = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(root.path());
        let pool = test_pool().await;
        let (state, _runner) = test_state_with_runner(pool.clone()).await;
        let state = with_home(state, &_container);

        seed_agent(&pool, "ana", "migrations", "careful").await;
        seed_crew(&pool, "crew", "ana", &[]).await;
        sqlx::query("UPDATE teams SET max_parallel = 2 WHERE id = 'crew'")
            .execute(&pool)
            .await
            .unwrap();

        let job_id = seed_job_in(&pool, "project-a", "running", &repo.to_string_lossy(), None)
            .await
            .unwrap();
        sqlx::query("UPDATE jobs SET team_id = 'crew' WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        let owner = crate::execution::worktree::Owner::Job(job_id);
        let info = crate::execution::worktree::create(&repo, owner)
            .await
            .expect("provision the job's worktree");
        crate::execution::worktree::record(
            &pool,
            owner,
            "project-a",
            &repo.to_string_lossy(),
            &info.path.to_string_lossy(),
            &info.branch,
            info.base_sha.as_deref(),
        )
        .await
        .expect("record the job's worktree");

        // The queue a director's plan produces: three items, and item 1 sharing a file with item 0.
        for (ordinal, files) in [(0, r#"["a.rs"]"#), (1, r#"["a.rs"]"#), (2, r#"["b.rs"]"#)] {
            sqlx::query(
                "INSERT INTO job_nodes (job_id, node_id, ordinal, description, status, files,
                                        depends_on, agent_id)
                 VALUES (?, 'implement', ?, 'an item', 'pending', ?, '[]', 'ana')",
            )
            .bind(job_id)
            .bind(ordinal as i64)
            .bind(files)
            .execute(&pool)
            .await
            .unwrap();
        }

        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;

        // Read before the assertion so it can print it.
        let why = why_it_stands(&pool, job_id).await;
        assert_eq!(
            item_statuses(&pool, job_id).await,
            vec!["running", "pending", "running"],
            "one pass started items 0 and 2 together, and left 1 for the file it shares with 0 \
             (job: {why})"
        );

        // And they are two nodes, in two checkouts, not one node counted twice. `item_id` is what
        // says so: it is the owner of the worktree each of them opened its editor in.
        let items: Vec<i64> = sqlx::query_scalar(
            "SELECT runs.item_id FROM runs
              WHERE runs.job_id = ? AND runs.item_id IS NOT NULL ORDER BY runs.item_id",
        )
        .bind(job_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(items.len(), 2, "two runs, one per started item: {items:?}");
        assert_ne!(items[0], items[1]);

        let trees: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM worktrees WHERE owner_kind = 'item' AND removed_at IS NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(trees, 2, "each item is writing in a checkout of its own");
    }

    /// An item's node reads its agent's memory and its team's, and no other agent's or team's.
    #[tokio::test(flavor = "current_thread")]
    async fn a_team_items_node_is_briefed_with_its_agents_and_its_teams_memory() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = walkable_repo("nucleos-job-loadout-", "git --version");
        let root = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(root.path());
        let pool = test_pool().await;
        let (state, _runner) = test_state_with_runner(pool.clone()).await;
        let state = with_home(state, &_container);

        seed_agent(&pool, "ana", "migrations", "careful").await;
        seed_crew(&pool, "crew", "ana", &[]).await;
        // The foreign owners have rows too, so the isolation below is proven by scope filtering
        // and not by the owner check dropping a link whose row is missing.
        seed_agent(&pool, "bob", "frontend", "bold").await;
        seed_crew(&pool, "other-crew", "bob", &[]).await;

        let job_id = seed_job_in(&pool, "project-a", "running", &repo.to_string_lossy(), None)
            .await
            .unwrap();
        sqlx::query("UPDATE jobs SET team_id = 'crew' WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        let owner = crate::execution::worktree::Owner::Job(job_id);
        let info = crate::execution::worktree::create(&repo, owner)
            .await
            .expect("provision the job's worktree");
        crate::execution::worktree::record(
            &pool,
            owner,
            "project-a",
            &repo.to_string_lossy(),
            &info.path.to_string_lossy(),
            &info.branch,
            info.base_sha.as_deref(),
        )
        .await
        .expect("record the job's worktree");

        sqlx::query(
            "INSERT INTO job_nodes (job_id, node_id, ordinal, description, status, files,
                                    depends_on, agent_id)
             VALUES (?, 'implement', 0, 'zanzibar quokka item', 'pending', '[\"src/a.rs\"]', '[]', 'ana')",
        )
        .bind(job_id)
        .execute(&pool)
        .await
        .unwrap();
        // "zanzibar" is in every row, so FTS gives it no weight: each in-scope note also needs a term of its own that the task text carries ("ana" for the agent, "quokka" for the team).
        let mut knowledge_ids = Vec::new();
        for (scope_kind, scope_id, title) in [
            ("agent", "ana", "zanzibar ana-note"),
            ("team", "crew", "zanzibar quokka crew-note"),
            ("agent", "bob", "zanzibar quokka ana bob-note"),
            ("team", "other-crew", "zanzibar quokka other-crew-note"),
        ] {
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO knowledge
                   (layer, scope_kind, scope_id, source, kind, title, body, status, created_at, folder_id)
                 VALUES ('semantic', ?, ?, 'owner', 'memory', ?, 'body', 'active',
                         '2026-08-19T00:00:00+00:00',
                         (SELECT id FROM brain_folders WHERE kind = 'inbox'))
                 RETURNING id",
            )
            .bind(scope_kind)
            .bind(scope_id)
            .bind(title)
            .fetch_one(&pool)
            .await
            .unwrap();
            knowledge_ids.push(id);
        }
        let (ana_id, crew_id, bob_id, other_id) = (
            knowledge_ids[0],
            knowledge_ids[1],
            knowledge_ids[2],
            knowledge_ids[3],
        );

        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;

        let run_id: Option<i64> =
            sqlx::query_scalar("SELECT run_id FROM job_nodes WHERE job_id = ? AND ordinal = 0")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let run_id = run_id.expect("the item's node started, so it has a run to read");
        let prompt: String = sqlx::query_scalar("SELECT prompt FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        // The foreign rows first: `crew-note` is a substring of `other-crew-note`, so the positive
        // check below only means something once the other team's row is known to be absent.
        assert!(!prompt.contains("bob-note"), "{prompt}");
        assert!(!prompt.contains("other-crew-note"), "{prompt}");
        assert!(prompt.contains("ana-note"), "{prompt}");
        assert!(prompt.contains("crew-note"), "{prompt}");

        // The trace says the same thing as the prompt: nothing of the foreign rows was even a
        // candidate for this run, shown or not.
        let foreign: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM run_knowledge WHERE run_id = ? AND knowledge_id IN (?, ?)",
        )
        .bind(run_id)
        .bind(bob_id)
        .bind(other_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            foreign, 0,
            "another agent's or team's row reached the trace"
        );
        for (mine, name) in [(ana_id, "ana's"), (crew_id, "the team's")] {
            let traced: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM run_knowledge WHERE run_id = ? AND knowledge_id = ?",
            )
            .bind(run_id)
            .bind(mine)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(traced, 1, "{name} row {mine} is missing from the trace");
        }
    }

    /// A team job in `repo` with its worktree recorded: the setup the loadout tests below share.
    async fn loadout_team_job(pool: &sqlx::SqlitePool, repo: &std::path::Path) -> i64 {
        let job_id = seed_job_in(pool, "project-a", "running", &repo.to_string_lossy(), None)
            .await
            .unwrap();
        sqlx::query("UPDATE jobs SET team_id = 'crew' WHERE id = ?")
            .bind(job_id)
            .execute(pool)
            .await
            .unwrap();
        let owner = crate::execution::worktree::Owner::Job(job_id);
        let info = crate::execution::worktree::create(repo, owner)
            .await
            .expect("provision the job's worktree");
        crate::execution::worktree::record(
            pool,
            owner,
            "project-a",
            &repo.to_string_lossy(),
            &info.path.to_string_lossy(),
            &info.branch,
            info.base_sha.as_deref(),
        )
        .await
        .expect("record the job's worktree");
        job_id
    }

    /// One pending item of `job_id`, owned by `agent`, touching `files`.
    async fn loadout_pending_item(
        pool: &sqlx::SqlitePool,
        job_id: i64,
        ordinal: i64,
        agent: &str,
        files: &str,
    ) {
        sqlx::query(
            "INSERT INTO job_nodes (job_id, node_id, ordinal, description, status, files,
                                    depends_on, agent_id)
             VALUES (?, 'implement', ?, 'a loadout item', 'pending', ?, '[]', ?)",
        )
        .bind(job_id)
        .bind(ordinal)
        .bind(files)
        .bind(agent)
        .execute(pool)
        .await
        .unwrap();
    }

    /// The run the item at `ordinal` started, once the pass that claims it has been made.
    async fn loadout_item_run(pool: &sqlx::SqlitePool, job_id: i64, ordinal: i64) -> i64 {
        let run_id: Option<i64> =
            sqlx::query_scalar("SELECT run_id FROM job_nodes WHERE job_id = ? AND ordinal = ?")
                .bind(job_id)
                .bind(ordinal)
                .fetch_one(pool)
                .await
                .unwrap();
        run_id.expect("the item's node started, so it has a run to read")
    }

    /// The tools a run's `run_loadout` row froze, and the owners it names.
    async fn loadout_row_of(
        pool: &sqlx::SqlitePool,
        run_id: i64,
    ) -> (Option<String>, Option<String>, Vec<String>) {
        let (agent, team, tools): (Option<String>, Option<String>, String) =
            sqlx::query_as("SELECT agent_id, team_id, tools FROM run_loadout WHERE run_id = ?")
                .bind(run_id)
                .fetch_one(pool)
                .await
                .expect("the node recorded a run_loadout row before it started");
        let mut tools: Vec<String> = serde_json::from_str(&tools).expect("tools is a JSON array");
        tools.sort();
        (agent, team, tools)
    }

    /// An item's node records the loadout it was launched with, and launches with exactly that.
    #[tokio::test(flavor = "current_thread")]
    async fn loadout_a_team_items_node_records_its_loadout_and_launches_with_it() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = walkable_repo("nucleos-job-loadout-run-", "git --version");
        let root = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(root.path());
        let files = tempfile::tempdir().expect("managed files root");
        let files_root = std::fs::canonicalize(files.path()).unwrap();
        let pool = test_pool().await;
        let (state, runner) = test_state_with_runner(pool.clone()).await;
        let mut state = with_home(state, &_container);
        state.files_root = Some(files_root.clone());

        seed_agent(&pool, "ana", "migrations", "careful").await;
        seed_crew(&pool, "crew", "ana", &[]).await;
        seed_agent(&pool, "bob", "frontend", "bold").await;
        seed_crew(&pool, "other-crew", "bob", &[]).await;

        let ana_dir = files_root.join("ana-docs");
        std::fs::create_dir_all(&ana_dir).unwrap();
        std::fs::write(ana_dir.join("guide.md"), "ana's guide").unwrap();
        let bob_file = files_root.join("bob-secrets.txt");
        std::fs::write(&bob_file, "bob's file").unwrap();
        for (owner, path, kind) in [("ana", &ana_dir, "dir"), ("bob", &bob_file, "file")] {
            sqlx::query(
                "INSERT INTO context_refs (owner_kind, owner_id, path, kind, note, created_at)
                 VALUES ('agent', ?, ?, ?, NULL, '2026-10-09T00:00:00Z')",
            )
            .bind(owner)
            .bind(path.to_string_lossy().into_owned())
            .bind(kind)
            .execute(&pool)
            .await
            .unwrap();
        }

        let job_id = loadout_team_job(&pool, &repo).await;
        loadout_pending_item(&pool, job_id, 0, "ana", r#"["src/a.rs"]"#).await;

        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;
        let run_id = loadout_item_run(&pool, job_id, 0).await;

        // The row: the full effective set (the box's base, nothing approved), and the owners it was
        // resolved for.
        let mut base: Vec<String> = crate::mcp_tools::JOB_NODE_BASE
            .iter()
            .map(|tool| (*tool).to_owned())
            .collect();
        base.sort();
        let (agent, team, tools) = loadout_row_of(&pool, run_id).await;
        assert_eq!(agent.as_deref(), Some("ana"));
        assert_eq!(team.as_deref(), Some("crew"));
        assert_eq!(tools, base, "no approvals: exactly the job-node base");

        // The prompt: ana's ref is in the index, bob's is nowhere.
        let prompt: String = sqlx::query_scalar("SELECT prompt FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            prompt.contains("Context files you were given"),
            "the index heading is missing: {prompt}"
        );
        assert!(
            prompt.contains(&ana_dir.to_string_lossy().into_owned()),
            "{prompt}"
        );
        assert!(!prompt.contains("bob-secrets"), "{prompt}");

        // The launch: the runner is handed the same set the row froze, and ana's folder as a
        // directory to add. The launch happens on a task, so wait for it as `runs.rs` does.
        let mut launch = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            if let Some(seen) = runner.last_job_mcp.lock().unwrap().clone() {
                launch = Some(seen);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let (_config, _job, allowed) = launch.expect("the runner never received an MCP launch");
        let mut allowed = allowed.expect("a job node launches with an allow-list");
        allowed.sort();
        assert_eq!(allowed, base, "the launch must carry the loadout's tools");

        let refs = crate::context_refs::spawn_refs(&pool, &files_root, Some("ana"), Some("crew"))
            .await
            .unwrap();
        let expected_dirs = crate::context_refs::add_dirs(&refs);
        assert_eq!(expected_dirs.len(), 1, "only ana's folder is a dir ref");
        let dirs = runner
            .last_add_dirs
            .lock()
            .unwrap()
            .clone()
            .expect("the launch recorded its add_dirs");
        assert_eq!(dirs, expected_dirs);
    }

    /// An extra an owner approved reaches that agent's node and no other: two agents' items start
    /// in one pass, and only the approved one's row lists `web_read`.
    #[tokio::test(flavor = "current_thread")]
    async fn loadout_an_approved_extra_reaches_only_its_agents_node() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = walkable_repo("nucleos-job-loadout-extra-", "git --version");
        let root = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(root.path());
        let pool = test_pool().await;
        let (state, _runner) = test_state_with_runner(pool.clone()).await;
        let state = with_home(state, &_container);

        seed_agent(&pool, "ana", "migrations", "careful").await;
        seed_agent(&pool, "bob", "frontend", "bold").await;
        seed_crew(&pool, "crew", "ana", &["bob"]).await;
        sqlx::query("UPDATE teams SET max_parallel = 2 WHERE id = 'crew'")
            .execute(&pool)
            .await
            .unwrap();

        // Bob's `web_read` is approved. Ana's is only proposed, which must grant nothing.
        for (agent, status) in [("bob", "active"), ("ana", "proposed")] {
            sqlx::query(
                "INSERT INTO loadout_tools
                     (owner_kind, owner_id, tool, status, source, reason, run_id, created_at)
                 VALUES ('agent', ?, 'web_read', ?, 'request', 'why', NULL,
                         '2026-10-09T00:00:00Z')",
            )
            .bind(agent)
            .bind(status)
            .execute(&pool)
            .await
            .unwrap();
        }

        let job_id = loadout_team_job(&pool, &repo).await;
        // Disjoint files, so one pass starts both items.
        loadout_pending_item(&pool, job_id, 0, "ana", r#"["a.rs"]"#).await;
        loadout_pending_item(&pool, job_id, 1, "bob", r#"["b.rs"]"#).await;

        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;
        let ana_run = loadout_item_run(&pool, job_id, 0).await;
        let bob_run = loadout_item_run(&pool, job_id, 1).await;

        let (_, _, ana_tools) = loadout_row_of(&pool, ana_run).await;
        let (_, _, bob_tools) = loadout_row_of(&pool, bob_run).await;
        assert!(
            !ana_tools.iter().any(|tool| tool == "web_read"),
            "a proposed extra reached ana's node, or bob's approval did: {ana_tools:?}"
        );
        assert!(
            bob_tools.iter().any(|tool| tool == "web_read"),
            "bob's approved extra is missing from his node: {bob_tools:?}"
        );
        // Everything else is the base on both sides, so the extra is the only difference.
        let without_extra: Vec<&String> = bob_tools
            .iter()
            .filter(|tool| *tool != "web_read")
            .collect();
        assert_eq!(without_extra.len(), ana_tools.len());
        let bob_lists = crate::tool_loadout::run_lists_tool(&pool, bob_run, "web_read").await;
        let ana_lists = crate::tool_loadout::run_lists_tool(&pool, ana_run, "web_read").await;
        assert!(bob_lists.unwrap());
        assert!(!ana_lists.unwrap());
    }

    /// A real repository and worktree, because a node that cannot be provisioned would put the
    /// item back for a reason unrelated to the claim and look like the defect this pins.
    #[tokio::test(flavor = "current_thread")]
    async fn a_retriable_item_is_claimed_and_started_not_merely_asked_for() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = walkable_repo("nucleos-job-retryclaim-", "git --version");
        let root = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(root.path());
        let pool = test_pool().await;
        let (state, _runner) = test_state_with_runner(pool.clone()).await;
        let state = with_home(state, &_container);

        let job_id = seed_job_in(&pool, "project-a", "running", &repo.to_string_lossy(), None)
            .await
            .unwrap();
        let owner = crate::execution::worktree::Owner::Job(job_id);
        let info = crate::execution::worktree::create(&repo, owner)
            .await
            .expect("provision the job's worktree");
        crate::execution::worktree::record(
            &pool,
            owner,
            "project-a",
            &repo.to_string_lossy(),
            &info.path.to_string_lossy(),
            &info.branch,
            info.base_sha.as_deref(),
        )
        .await
        .expect("record the job's worktree");
        sqlx::query("UPDATE jobs SET gate_retries = 1 WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        // The row a red gate with a retry left leaves behind, written the way `record_gate` writes
        // it: the status still says `gate_failed`, and it is the count beside the job's budget that
        // makes it retriable. Seeded rather than gated so that what fails here can only be the claim.
        seed_items(&pool, job_id, &["gate_failed"]).await;
        sqlx::query(
            "UPDATE job_nodes SET gate_status = 'failed', gate_attempts = 1, gate_output = ?
             WHERE job_id = ? AND ordinal = 0",
        )
        .bind("FAILED tests/test_cursor.py::test_guard")
        .bind(job_id)
        .execute(&pool)
        .await
        .unwrap();

        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;

        assert_eq!(
            item_statuses(&pool, job_id).await,
            vec!["running"],
            "the retry was asked for and never claimed, so the job stopped on an unreverted tree"
        );
        let run_id: Option<i64> =
            sqlx::query_scalar("SELECT run_id FROM job_nodes WHERE job_id = ? AND ordinal = 0")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let run_id = run_id.expect("the retried item has a node of its own attached to it");

        let prompt: String = sqlx::query_scalar("SELECT prompt FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            prompt.contains("FAILED tests/test_cursor.py::test_guard"),
            "the node that has to answer the gate was not told what it said: {prompt}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_retried_item_that_fails_without_a_gate_is_judged_by_its_run_before_and_after_a_replan()
     {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = walkable_repo("nucleos-job-retryverdict-", "git --version");
        let root = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(root.path());
        let pool = test_pool().await;
        let (state, _runner) = test_state_with_runner(pool.clone()).await;

        let job_id = seed_job_in(&pool, "project-a", "running", &repo.to_string_lossy(), None)
            .await
            .unwrap();
        let owner = crate::execution::worktree::Owner::Job(job_id);
        let info = crate::execution::worktree::create(&repo, owner)
            .await
            .expect("provision the job's worktree");
        crate::execution::worktree::record(
            &pool,
            owner,
            "project-a",
            &repo.to_string_lossy(),
            &info.path.to_string_lossy(),
            &info.branch,
            info.base_sha.as_deref(),
        )
        .await
        .expect("record the job's worktree");
        sqlx::query("UPDATE jobs SET gate_retries = 1 WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        seed_items(&pool, job_id, &["gate_failed"]).await;
        sqlx::query(
            "UPDATE job_nodes SET gate_status = 'failed', gate_attempts = 1
             WHERE job_id = ? AND ordinal = 0",
        )
        .bind(job_id)
        .execute(&pool)
        .await
        .unwrap();

        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;

        let (status, gate_status, run_id): (String, Option<String>, Option<i64>) = sqlx::query_as(
            "SELECT status, gate_status, run_id FROM job_nodes
                 WHERE job_id = ? AND ordinal = 0",
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "running");
        assert_eq!(
            gate_status, None,
            "the old attempt's gate was still attached"
        );
        let run_id = run_id.expect("the retried item has a node of its own attached to it");

        // `interrupted` is what a restart writes, and a restarted daemon holds no task for the
        // run. Drop this one's registration too, or `reconcile_nodes` reads the row as still
        // inside its handoff window and leaves the item running.
        if let Some(task) = state
            .run_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&run_id)
        {
            task.abort();
        }
        sqlx::query("UPDATE runs SET status = 'interrupted', exit_code = NULL WHERE id = ?")
            .bind(run_id)
            .execute(&pool)
            .await
            .unwrap();
        // A first interruption now sends the item back to `pending`; this test pins the verdict
        // of an item that does fail on an interrupted run, i.e. one whose re-run allowance is
        // spent.
        sqlx::query("UPDATE job_nodes SET interruptions = ? WHERE job_id = ? AND ordinal = 0")
            .bind(super::ingest::MAX_ITEM_RERUNS_AFTER_INTERRUPTION)
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        let job = load_job(&pool, job_id).await.unwrap();
        assert!(matches!(
            reconcile_nodes(&state, &job).await.unwrap(),
            Reconciled::KeepGoing
        ));
        assert_eq!(item_statuses(&pool, job_id).await, vec!["failed"]);

        let (status, gate_status, gate_attempts): (String, Option<String>, i64) = sqlx::query_as(
            "SELECT status, gate_status, gate_attempts FROM job_nodes
                 WHERE job_id = ? AND ordinal = 0",
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        let gate_retries: i64 = sqlx::query_scalar("SELECT gate_retries FROM jobs WHERE id = ?")
            .bind(job_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        let (run_status, exit_code): (String, Option<i64>) =
            sqlx::query_as("SELECT status, exit_code FROM runs WHERE id = ?")
                .bind(run_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let run = Some((run_status.as_str(), exit_code));

        assert_eq!(
            crate::brief::item_verdict(
                item_state_from(&status, gate_attempts, gate_retries),
                gate_status.as_deref(),
                false,
                run,
            ),
            Some(crate::brief::Verdict::NoOutcome)
        );
        assert_eq!(
            crate::brief::item_verdict(
                item_state_from(STATUS_SUPERSEDED, gate_attempts, gate_retries),
                gate_status.as_deref(),
                false,
                run,
            ),
            Some(crate::brief::Verdict::NoOutcome)
        );
    }

    #[tokio::test]
    async fn a_released_retry_claim_keeps_its_red_gate() {
        let pool = test_pool().await;
        let retry_job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, retry_job_id, &["running"]).await;
        sqlx::query(
            "UPDATE job_nodes SET gate_status = NULL, gate_attempts = 1
             WHERE job_id = ? AND ordinal = 0",
        )
        .bind(retry_job_id)
        .execute(&pool)
        .await
        .unwrap();
        let retry_job = load_job(&pool, retry_job_id).await.unwrap();

        release_item(
            &pool,
            &retry_job,
            Some(ItemClaim {
                ordinal: 0,
                held: "gate_failed",
            }),
        )
        .await;

        let retry: (String, Option<String>) = sqlx::query_as(
            "SELECT status, gate_status FROM job_nodes WHERE job_id = ? AND ordinal = 0",
        )
        .bind(retry_job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(retry, ("gate_failed".into(), Some("failed".into())));

        let pending_job_id = seed_job(&pool, "project-b", "running").await.unwrap();
        seed_items(&pool, pending_job_id, &["running"]).await;
        let pending_job = load_job(&pool, pending_job_id).await.unwrap();

        release_item(
            &pool,
            &pending_job,
            Some(ItemClaim {
                ordinal: 0,
                held: "pending",
            }),
        )
        .await;

        let pending: (String, Option<String>) = sqlx::query_as(
            "SELECT status, gate_status FROM job_nodes WHERE job_id = ? AND ordinal = 0",
        )
        .bind(pending_job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(pending, ("pending".into(), None));
    }

    /// What a red gate that cannot put its branch back must leave behind, whatever the reason.
    async fn assert_reverts_nothing_and_stops(pool: &sqlx::SqlitePool, job_id: i64, step: Pass) {
        assert_eq!(
            step,
            Pass::Stopped,
            "a tree that could not be put back still ends the pass"
        );
        assert_eq!(
            item_statuses(pool, job_id).await,
            vec!["revert_failed"],
            "an item still on the branch must not read as one taken off it"
        );
        assert_eq!(job_status(pool, job_id).await, "stopped");
        let attempts: i64 = sqlx::query_scalar(
            "SELECT gate_attempts FROM job_nodes WHERE job_id = ? AND ordinal = 0",
        )
        .bind(job_id)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(
            attempts, 1,
            "the red gate happened, and it is counted whether or not it bought anything"
        );
        assert!(
            feed_texts(pool)
                .await
                .iter()
                .any(|text| text.contains("could not be put back")),
            "the feed has to say the branch was not restored"
        );
        assert!(
            feed_kinds(pool)
                .await
                .iter()
                .any(|kind| kind == "job_gate_failed"),
            "the line goes out under the existing gate-failed kind"
        );
    }

    /// A job with a single item the gate is about to call red, and nothing to spend on a retry.
    async fn a_job_with_one_item_about_to_go_red(pool: &sqlx::SqlitePool) -> i64 {
        let job_id = seed_job(pool, "project-a", "running").await.unwrap();
        // Said out loud rather than left to the column default, because it is the premise: this is
        // a job with nothing to spend.
        sqlx::query("UPDATE jobs SET gate_retries = 0 WHERE id = ?")
            .bind(job_id)
            .execute(pool)
            .await
            .unwrap();
        seed_items(pool, job_id, &["implemented"]).await;
        job_id
    }

    fn red_gate() -> crate::gate::GateOutcome {
        crate::gate::GateOutcome::Failed {
            exit_code: 1,
            output: "boom".into(),
        }
    }

    /// Out of retries and no worktree on record: nothing was put back, and the item says so.
    #[tokio::test]
    async fn a_red_gate_that_cannot_be_reverted_marks_the_item_and_stops_the_job() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = a_job_with_one_item_about_to_go_red(&pool).await;
        let row = load_job(&pool, job_id).await.unwrap();

        let step = record_gate(&state, &row, 0, red_gate()).await;

        assert_reverts_nothing_and_stops(&pool, job_id, step).await;
    }

    /// A worktree on record is not a place to go back TO: with no footing there is no revision to
    /// reset to, and the honest response is to leave the tree alone and say so.
    #[tokio::test]
    async fn a_red_gate_with_no_revert_point_is_revert_failed() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = a_job_with_one_item_about_to_go_red(&pool).await;
        let tmp = tempfile::tempdir().expect("a directory for the job");
        seed_worktree(&pool, job_id, tmp.path()).await;
        let row = load_job(&pool, job_id).await.unwrap();
        assert!(
            revert_point(&pool, &row, 0).await.is_none(),
            "the premise: nothing knows where this item started"
        );

        let step = record_gate(&state, &row, 0, red_gate()).await;

        assert_reverts_nothing_and_stops(&pool, job_id, step).await;
    }

    /// A footing and a worktree, and git still cannot do it: the reset itself fails.
    #[tokio::test]
    async fn a_red_gate_whose_reset_fails_is_revert_failed() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = a_job_with_one_item_about_to_go_red(&pool).await;
        let tmp = tempfile::tempdir().expect("a directory that is not a checkout");
        seed_worktree(&pool, job_id, tmp.path()).await;
        // Any 40-hex string: it only has to exist so that a footing does.
        sqlx::query("UPDATE jobs SET head_sha = ? WHERE id = ?")
            .bind("0123456789abcdef0123456789abcdef01234567")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        let row = load_job(&pool, job_id).await.unwrap();
        assert!(
            revert_point(&pool, &row, 0).await.is_some(),
            "the premise: there is a revision to go back to"
        );

        let step = record_gate(&state, &row, 0, red_gate()).await;

        assert_reverts_nothing_and_stops(&pool, job_id, step).await;
    }

    #[tokio::test]
    async fn the_last_red_gate_of_an_item_credits_its_briefing_and_a_retriable_one_does_not() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        sqlx::query("UPDATE jobs SET gate_retries = 1 WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        seed_items(&pool, job_id, &["implemented"]).await;
        let run_id = seed_node(&pool, job_id, "implement", "completed").await;
        sqlx::query("UPDATE job_nodes SET run_id = ? WHERE job_id = ? AND ordinal = 0")
            .bind(run_id)
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        let knowledge_id = seed_shown_item_trace(&pool, job_id, 0, run_id).await;
        let job = load_job(&pool, job_id).await.unwrap();

        record_gate(
            &state,
            &job,
            0,
            crate::gate::GateOutcome::Failed {
                exit_code: 1,
                output: "red".into(),
            },
        )
        .await;

        assert_eq!(knowledge_counts(&pool, knowledge_id).await, (0, 0, 0));
        assert_eq!(trace_credited_at(&pool, run_id, knowledge_id).await, None);

        record_gate(
            &state,
            &job,
            0,
            crate::gate::GateOutcome::Failed {
                exit_code: 1,
                output: "red".into(),
            },
        )
        .await;

        assert_eq!(knowledge_counts(&pool, knowledge_id).await, (1, 1, 0));
        assert!(
            trace_credited_at(&pool, run_id, knowledge_id)
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn a_green_gate_credits_the_items_briefing_green() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["implemented"]).await;
        let run_id = seed_node(&pool, job_id, "implement", "completed").await;
        sqlx::query("UPDATE job_nodes SET run_id = ? WHERE job_id = ? AND ordinal = 0")
            .bind(run_id)
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        let knowledge_id = seed_shown_item_trace(&pool, job_id, 0, run_id).await;
        let job = load_job(&pool, job_id).await.unwrap();

        record_gate(&state, &job, 0, crate::gate::GateOutcome::Passed).await;

        assert_eq!(knowledge_counts(&pool, knowledge_id).await, (1, 1, 1));
    }

    /// Every `distill_queue` row as `(cause, job_id, item_id, project_id)`, oldest first.
    async fn distill_rows(
        pool: &sqlx::SqlitePool,
    ) -> Vec<(String, Option<i64>, Option<i64>, String)> {
        sqlx::query_as("SELECT cause, job_id, item_id, project_id FROM distill_queue ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    /// A job that ends without completing is queued for the distiller, once; a completed one is
    /// not, because it is the land that carries it there.
    #[tokio::test]
    async fn a_job_that_does_not_complete_is_queued_for_distillation_once() {
        let pool = test_pool().await;
        let failed = seed_job(&pool, "project-a", "running").await.unwrap();

        assert!(retire(&pool, failed, "failed").await.unwrap());
        assert!(!retire(&pool, failed, "failed").await.unwrap());

        let completed = seed_job(&pool, "project-b", "running").await.unwrap();
        assert!(retire(&pool, completed, "completed").await.unwrap());

        assert_eq!(
            distill_rows(&pool).await,
            vec![(
                "job_failed".to_string(),
                Some(failed),
                None,
                "project-a".to_string()
            )],
            "one row for the job that did not complete, none for the one that did"
        );
    }

    /// A green gate on an item that had gone red before is a recovery worth learning from.
    #[tokio::test]
    async fn a_gate_that_passes_after_a_red_queues_a_recovery() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_items(&pool, job_id, &["implemented"]).await;
        sqlx::query(
            "UPDATE job_nodes SET gate_attempts = 1, gate_status = 'failed'
             WHERE job_id = ? AND ordinal = 0",
        )
        .bind(job_id)
        .execute(&pool)
        .await
        .unwrap();
        let item_id: i64 =
            sqlx::query_scalar("SELECT id FROM job_nodes WHERE job_id = ? AND ordinal = 0")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let job = load_job(&pool, job_id).await.unwrap();

        record_gate(&state, &job, 0, crate::gate::GateOutcome::Passed).await;

        assert_eq!(
            distill_rows(&pool).await,
            vec![(
                "gate_recovered".to_string(),
                Some(job_id),
                Some(item_id),
                "project-a".to_string()
            )]
        );
    }

    /// A red gate that takes an item past the job's retries is an exhaustion; the first red of a
    /// job with a retry left is not.
    #[tokio::test]
    async fn an_item_out_of_gate_retries_queues_its_exhaustion() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        sqlx::query("UPDATE jobs SET gate_retries = 0 WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        seed_items(&pool, job_id, &["implemented"]).await;
        let item_id: i64 =
            sqlx::query_scalar("SELECT id FROM job_nodes WHERE job_id = ? AND ordinal = 0")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        // A real revert point, so the red item ends `gate_failed` (its work taken off the
        // branch). Without one it ends `revert_failed` and the job is retired `stopped`, which
        // queues the JOB's failure instead and is not what this test is about.
        let checkout = tempfile::tempdir().expect("a checkout for the job");
        for args in [
            vec!["init"],
            vec!["config", "user.email", "test@x"],
            vec!["config", "user.name", "test"],
            vec!["commit", "--allow-empty", "-m", "seed"],
        ] {
            assert!(git_ok(checkout.path(), &args));
        }
        let footing = crate::execution::worktree::head_sha(checkout.path())
            .await
            .expect("the checkout's HEAD");
        seed_worktree(&pool, job_id, checkout.path()).await;
        sqlx::query("UPDATE jobs SET head_sha = ? WHERE id = ?")
            .bind(&footing)
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        let job = load_job(&pool, job_id).await.unwrap();

        let step = record_gate(
            &state,
            &job,
            0,
            crate::gate::GateOutcome::Failed {
                exit_code: 1,
                output: "boom".into(),
            },
        )
        .await;

        // `Continued`, not the `Stopped` this asserted when its fixture had no revert point: the
        // item was reverted and the job carries on to its ending, rather than stopping on a branch
        // it could not put back.
        assert_eq!(step, Pass::Continued);
        assert_eq!(item_statuses(&pool, job_id).await, vec!["gate_failed"]);
        assert_eq!(
            distill_rows(&pool).await,
            vec![(
                "run_exhausted".to_string(),
                Some(job_id),
                Some(item_id),
                "project-a".to_string()
            )]
        );
    }

    /// An exhausted item whose branch cannot be put back is `revert_failed`, and its own
    /// RunExhausted verdict is queued all the same (the job's failure is a separate row).
    #[tokio::test]
    async fn a_revert_failed_item_out_of_retries_still_queues_its_exhaustion() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = a_job_with_one_item_about_to_go_red(&pool).await;
        let item_id: i64 =
            sqlx::query_scalar("SELECT id FROM job_nodes WHERE job_id = ? AND ordinal = 0")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let row = load_job(&pool, job_id).await.unwrap();

        let step = record_gate(&state, &row, 0, red_gate()).await;

        assert_reverts_nothing_and_stops(&pool, job_id, step).await;
        let exhausted: Vec<_> = distill_rows(&pool)
            .await
            .into_iter()
            .filter(|row| row.0 == "run_exhausted" && row.2 == Some(item_id))
            .collect();
        assert_eq!(
            exhausted,
            vec![(
                "run_exhausted".to_string(),
                Some(job_id),
                Some(item_id),
                "project-a".to_string()
            )]
        );
    }

    #[tokio::test]
    async fn an_item_passed_without_a_gate_is_credited_by_its_run() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        sqlx::query("UPDATE jobs SET gate_each = 0 WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        seed_items(&pool, job_id, &["implemented", "implemented"]).await;
        let run_id = seed_node(&pool, job_id, "implement", "completed").await;
        sqlx::query("UPDATE job_nodes SET run_id = ? WHERE job_id = ? AND ordinal = 0")
            .bind(run_id)
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        let knowledge_id = seed_shown_item_trace(&pool, job_id, 0, run_id).await;
        let job = load_job(&pool, job_id).await.unwrap();

        gate_item(&state, &job, 0, 2).await;

        assert_eq!(knowledge_counts(&pool, knowledge_id).await, (1, 1, 1));
    }

    #[tokio::test]
    async fn the_job_tick_credits_what_a_crash_left_uncredited() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "gate_failed").await.unwrap();
        seed_items(&pool, job_id, &["gate_failed"]).await;
        let run_id = seed_node(&pool, job_id, "implement", "completed").await;
        sqlx::query(
            "UPDATE job_nodes
                SET run_id = ?, gate_status = 'failed', gate_attempts = 1
              WHERE job_id = ? AND ordinal = 0",
        )
        .bind(run_id)
        .bind(job_id)
        .execute(&pool)
        .await
        .unwrap();
        let knowledge_id = seed_shown_item_trace(&pool, job_id, 0, run_id).await;

        job_tick(&state, Utc::now()).await;

        assert_eq!(knowledge_counts(&pool, knowledge_id).await, (1, 1, 0));
    }

    /// `gate_after_each_item: false` buys back the intermediate suite runs. The final gate runs
    /// regardless, because a job that measured nothing hands back a partial nobody can trust.
    #[tokio::test]
    async fn the_last_item_is_gated_even_when_per_item_gating_is_off() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        crate::project::rules::testing::publish_rules(
            "project-a",
            "gate_command: definitely-not-a-real-binary\n",
        );
        let state = AppState {
            machine_config_root: Some(worktree.path().to_path_buf()),
            ..state
        };
        sqlx::query("UPDATE jobs SET gate_each = 0, project_root = ? WHERE id = ?")
            .bind(worktree.path().to_string_lossy().into_owned())
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        seed_worktree(&pool, job_id, worktree.path()).await;
        seed_items(&pool, job_id, &["implemented", "implemented"]).await;

        let job = load_job(&pool, job_id).await.unwrap();
        gate_item(&state, &job, 0, 2).await;
        // Not measured, so no verdict is recorded against it — the item passes on the strength of
        // the final gate that is still to come.
        assert_eq!(item_statuses(&pool, job_id).await[0], "passed");
        let verdicts: Vec<Option<String>> = sqlx::query_scalar(
            "SELECT gate_status FROM job_nodes WHERE job_id = ? AND ordinal IS NOT NULL ORDER BY ordinal",
        )
        .bind(job_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(verdicts[0], None);

        gate_item(&state, &job, 1, 2).await;
        // A command that will not start is `errored`, and the distinction is what proves the last
        // item was actually measured rather than waved through like the first.
        assert_eq!(item_statuses(&pool, job_id).await[1], "gate_errored");
    }

    // ---- intermediate gates by scope -----------------------------------------------------------

    /// The last item is the one measurement a partial can be trusted on, so a test map never
    /// narrows it: the decision is `Full` whatever the map and the executor say.
    #[test]
    fn the_last_item_keeps_the_full_gate_even_with_a_test_map() {
        assert_eq!(item_gate(true, true, true, false), ItemGate::Full);
        assert_eq!(item_gate(true, true, false, false), ItemGate::Full);
        assert_eq!(item_gate(true, false, true, false), ItemGate::Full);
        assert_eq!(item_gate(true, false, false, false), ItemGate::Full);
    }

    /// With the scoped-final switch (and the post-merge gate behind it) the last item takes the
    /// same decision as an intermediate one: scope only with a trusted map and an executor.
    #[test]
    fn the_last_item_gates_by_scope_only_with_scoped_final() {
        assert_eq!(item_gate(true, true, true, true), ItemGate::Scope);
        assert_eq!(item_gate(true, false, true, true), ItemGate::Full);
        assert_eq!(item_gate(true, true, false, true), ItemGate::Full);
        assert_eq!(item_gate(true, false, false, true), ItemGate::Full);
        // Off: the same inputs give the full gate.
        assert_eq!(item_gate(true, true, true, false), ItemGate::Full);
    }

    #[test]
    fn an_intermediate_item_with_a_trusted_map_gates_by_scope() {
        assert_eq!(item_gate(false, true, true, false), ItemGate::Scope);
    }

    /// Never measure less than today without a map the work being measured cannot have rewritten,
    /// and a running executor to measure it with.
    #[test]
    fn an_intermediate_item_falls_back_to_the_full_gate_without_map_or_executor() {
        assert_eq!(item_gate(false, false, true, false), ItemGate::Full);
        assert_eq!(item_gate(false, true, false, false), ItemGate::Full);
        assert_eq!(item_gate(false, false, false, false), ItemGate::Full);
    }

    #[test]
    fn a_job_tree_map_that_differs_from_the_project_roots_is_not_trusted() {
        let map = "version: 1
tests:
  groups:
    core:
      paths: [core/]
      check: git --version
      command: git --version
";
        let write = |dir: &std::path::Path, text: &str| {
            std::fs::write(dir.join(crate::tests_map::MAP_FILE), text).unwrap();
        };

        // Byte-identical and valid: trusted.
        let root = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        write(root.path(), map);
        write(tree.path(), map);
        assert!(map_is_trusted(tree.path(), root.path()));

        // Still a valid map, but not the project's: the work may have narrowed it.
        write(tree.path(), &map.replace("core/", "core/only/"));
        assert!(!map_is_trusted(tree.path(), root.path()));

        // Absent from the job tree.
        let bare = tempfile::tempdir().unwrap();
        assert!(!map_is_trusted(bare.path(), root.path()));

        // Invalid, even when both sides agree on it.
        let broken_root = tempfile::tempdir().unwrap();
        let broken_tree = tempfile::tempdir().unwrap();
        write(broken_root.path(), "version: [");
        write(broken_tree.path(), "version: [");
        assert!(!map_is_trusted(broken_tree.path(), broken_root.path()));
    }

    #[test]
    fn a_map_whose_command_script_differs_from_the_project_roots_is_not_trusted() {
        let map = "version: 1
tests:
  groups:
    core:
      paths: [core/]
      check: git --version
      command: sh scripts/gates.sh core
";
        let root = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        for (dir, script) in [
            (
                root.path(),
                "echo a
",
            ),
            (
                tree.path(),
                "echo a
",
            ),
        ] {
            std::fs::create_dir_all(dir.join("scripts")).unwrap();
            std::fs::write(dir.join(crate::tests_map::MAP_FILE), map).unwrap();
            std::fs::write(dir.join("scripts/gates.sh"), script).unwrap();
        }
        // The map and its script agree with the project's: trusted.
        assert!(map_is_trusted(tree.path(), root.path()));

        // Same map, but the script it runs was rewritten.
        std::fs::write(
            tree.path().join("scripts/gates.sh"),
            "echo rewritten
",
        )
        .unwrap();
        assert!(!map_is_trusted(tree.path(), root.path()));
    }

    #[test]
    fn an_implement_node_is_told_to_verify_its_own_files_through_the_daemon() {
        let prompt = implement_prompt("x", 0, 2, "/wt/.nucleos", &[], None, None);
        assert!(prompt.contains("verify_status"), "{prompt}");
        assert!(prompt.contains("scope own"), "{prompt}");
        assert!(
            prompt.contains("files set to the paths you changed"),
            "{prompt}"
        );
        assert!(prompt.contains("tell each one to call verify"), "{prompt}");
        assert!(prompt.contains("kind test"), "{prompt}");
        // What the older prompt tests fix stays true.
        assert!(
            prompt.contains("do not run the whole suite yourself"),
            "{prompt}"
        );
        assert!(prompt.contains("taken for a hang"), "{prompt}");
        assert!(prompt.contains("the job commits for you"), "{prompt}");
        // An intermediate item's prompt does not claim the whole suite runs when the node stops.
        assert!(!prompt.contains("runs the whole test suite"), "{prompt}");
    }

    // ---- surviving a restart -------------------------------------------------------------------

    /// The discriminator cannot be liveness: the startup pass has marked every run `interrupted`.
    #[tokio::test]
    async fn a_crash_keeps_the_job_only_while_its_repository_has_not_moved() {
        let pool = test_pool().await;
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path().to_string_lossy().into_owned();

        // No git repository at that path at all, so HEAD cannot be read: not the same as knowing it
        // stayed put, and the safe direction is to stop. What the job finished is on its branch.
        let unreadable = seed_job_in(&pool, "project-a", "running", &root, Some("abc123"))
            .await
            .unwrap();
        assert_eq!(reconcile_orphaned_jobs(&pool).await.unwrap(), 1);
        assert_eq!(job_status(&pool, unreadable).await, STATUS_INTERRUPTED);
        assert!(
            feed_kinds(&pool)
                .await
                .contains(&"job_interrupted".to_owned())
        );

        // A job that never recorded a HEAD cannot prove anything either.
        let unrecorded = seed_job_in(&pool, "project-b", "running", &root, None)
            .await
            .unwrap();
        reconcile_orphaned_jobs(&pool).await.unwrap();
        assert_eq!(job_status(&pool, unrecorded).await, STATUS_INTERRUPTED);
    }

    #[tokio::test]
    async fn a_finished_job_is_not_reconsidered_after_a_restart() {
        let pool = test_pool().await;
        let done = seed_job(&pool, "project-a", "completed").await.unwrap();

        assert_eq!(reconcile_orphaned_jobs(&pool).await.unwrap(), 0);
        assert_eq!(job_status(&pool, done).await, "completed");
    }

    // ---- a phase is not a status; the job is a graph walk ----------------------

    /// Fan items of one node, for the tests below that care about the queue and not the plan row.
    async fn seed_fan_items(pool: &sqlx::SqlitePool, job_id: i64, node_id: &str, count: i64) {
        for ordinal in 0..count {
            insert_fan_item(
                pool,
                &NewFanItem {
                    job_id,
                    node_id,
                    ordinal,
                    round: 0,
                    description: "an item",
                    files: None,
                    depends_on: None,
                    agent_id: None,
                },
            )
            .await
            .expect("insert a fan item");
        }
    }

    const PHASE_WORDS: [&str; 4] = ["planning", "implementing", "gating", "reviewing"];

    #[test]
    fn a_phase_is_never_a_job_status() {
        assert_eq!(
            LIVE_STATUSES,
            ["running", "awaiting_approval", "waiting"],
            "three live statuses: what the job is doing is the current node, not a status"
        );
        let sql_lists = [
            ("live_statuses_sql!", live_statuses_sql!()),
            ("LIVE_JOBS_SQL", LIVE_JOBS_SQL),
            ("LIVE_WHERE_SQL", LIVE_WHERE_SQL),
            // analytics_pipeline::jobs::LIVE_ITEMS_SQL is checked by its own module's tests: it
            // lives in `nucleos-app`, which this crate's tests cannot see.
        ];
        for (name, sql) in sql_lists {
            for word in PHASE_WORDS {
                assert!(
                    !sql.contains(word),
                    "{name} names the phase word `{word}`: {sql}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_job_starts_running_and_records_its_plan_atomically() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_worktree(&pool, job_id, worktree.path()).await;
        seed_node(&pool, job_id, "plan", "completed").await;
        write_plan(
            worktree.path(),
            r#"{"items": [{"description": "first"}, {"description": "boom"}]}"#,
        )
        .await;
        assert_eq!(job_status(&pool, job_id).await, "running");
        assert!(!plan_is_recorded(&pool, job_id).await.unwrap());

        // A write that dies part-way leaves neither a queue nor a plan row.
        sqlx::query(
            "CREATE TRIGGER die_mid_plan BEFORE INSERT ON job_nodes
             WHEN NEW.description = 'boom'
             BEGIN SELECT RAISE(ABORT, 'simulated crash'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let job = load_job(&pool, job_id).await.unwrap();
        let _ = reconcile_nodes(&state, &job).await;
        assert!(
            nodes_of(&pool, job_id).await.unwrap().is_empty(),
            "nothing partial: the queue and the plan row are one transaction"
        );
        assert!(!plan_is_recorded(&pool, job_id).await.unwrap());

        sqlx::query("DROP TRIGGER die_mid_plan")
            .execute(&pool)
            .await
            .unwrap();
        let job = load_job(&pool, job_id).await.unwrap();
        reconcile_nodes(&state, &job).await.unwrap();

        assert_eq!(job_status(&pool, job_id).await, "running");
        let rows = nodes_of(&pool, job_id).await.unwrap();
        let fan: Vec<_> = rows.iter().filter(|r| r.ordinal.is_some()).collect();
        assert_eq!(fan.len(), 2);
        assert!(fan.iter().all(|r| r.node_id == "implement"));
        assert_eq!(
            singleton_status(&pool, job_id, "plan", 0).await.unwrap(),
            Some("passed".to_owned())
        );
        assert!(plan_is_recorded(&pool, job_id).await.unwrap());
    }

    #[tokio::test]
    async fn a_cancel_landing_during_plan_ingest_leaves_the_queue_and_no_active_job() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_worktree(&pool, job_id, worktree.path()).await;
        seed_node(&pool, job_id, "plan", "completed").await;
        write_plan(worktree.path(), r#"{"items": [{"description": "first"}]}"#).await;

        // The pass read the job live; the cancel lands before it writes.
        let job = load_job(&pool, job_id).await.unwrap();
        retire(&pool, job_id, STATUS_CANCELLED).await.unwrap();
        reconcile_nodes(&state, &job).await.unwrap();

        assert_eq!(job_status(&pool, job_id).await, STATUS_CANCELLED);
        assert_eq!(item_statuses(&pool, job_id).await, vec!["pending"]);
        assert!(
            !feed_kinds(&pool).await.contains(&"job_planned".to_owned()),
            "a cancelled job is not announced as about to do its queue"
        );
        assert!(!job_is_live(&pool, job_id).await.unwrap());
    }

    #[tokio::test]
    async fn pause_and_resume_round_trip_through_running() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();

        pause(&pool, job_id, "waiting", "budget").await.unwrap();
        assert_eq!(job_status(&pool, job_id).await, "waiting");
        let resume_status: Option<String> =
            sqlx::query_scalar("SELECT resume_status FROM jobs WHERE id = ?")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(resume_status.as_deref(), Some("running"));

        resume(&pool, job_id).await.unwrap();
        let (status, resume_status, reason): (String, Option<String>, Option<String>) =
            sqlx::query_as("SELECT status, resume_status, wait_reason FROM jobs WHERE id = ?")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "running");
        assert_eq!(resume_status, None);
        assert_eq!(reason, None);
    }

    /// The replacement for the `effective_status` trick: planned-ness is read off the plan row, so
    /// a park before the plan existed cannot come back as planned-with-an-empty-queue.
    #[tokio::test]
    async fn a_job_parked_while_planning_does_not_come_back_planned() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();

        pause(&pool, job_id, "waiting", "budget").await.unwrap();
        resume(&pool, job_id).await.unwrap();

        assert!(!load_view(&pool, job_id).await.unwrap().planned);
    }

    #[tokio::test]
    async fn a_job_parked_after_planning_with_no_items_stays_planned() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_plan_row(&pool, job_id).await;

        pause(&pool, job_id, "waiting", "budget").await.unwrap();
        resume(&pool, job_id).await.unwrap();

        let view = load_view(&pool, job_id).await.unwrap();
        assert!(view.planned);
        assert!(view.items.is_empty());
    }

    /// A singleton node that is `running` is stopped by a cancel too: the item-only filter that the
    /// queue reads use is deliberately absent from the cancel path.
    #[tokio::test]
    async fn cancel_stops_a_running_singleton_node_too() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        insert_singleton_node(&pool, job_id, "review", 0, "running")
            .await
            .unwrap();

        assert!(matches!(
            cancel(&state, job_id).await.unwrap(),
            CancelOutcome::Cancelled
        ));

        assert_eq!(
            singleton_status(&pool, job_id, "review", 0).await.unwrap(),
            Some("cancelled".to_owned())
        );
    }

    // ---- resume guard and snapshot --------------------------------------------------------------

    #[tokio::test]
    async fn reconcile_orphaned_jobs_ignores_stage_and_snapshot() {
        let pool = test_pool().await;
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        for args in [
            vec!["init"],
            vec!["config", "user.email", "test@x"],
            vec!["config", "user.name", "test"],
        ] {
            assert!(git_ok(root, &args));
        }
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        for args in [vec!["add", "-A"], vec!["commit", "-q", "-m", "one"]] {
            assert!(git_ok(root, &args));
        }
        let head = String::from_utf8(
            std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        let root_str = root.to_string_lossy().into_owned();

        let snapshot = snapshot_of(
            &crate::workflows::graph::Graph::default(),
            Some("autopilot/1.0.0"),
            Some("sha256:aa"),
        )
        .unwrap();
        let with = seed_job_in(&pool, "project-a", "running", &root_str, Some(&head))
            .await
            .unwrap();
        let without = seed_job_in(&pool, "project-b", "running", &root_str, Some(&head))
            .await
            .unwrap();
        sqlx::query(
            "UPDATE jobs SET graph_snapshot = ?, graph_bundle_ref = ?, graph_bundle_hash = ?
             WHERE id = ?",
        )
        .bind(&snapshot.graph_json)
        .bind(&snapshot.bundle_ref)
        .bind(&snapshot.bundle_hash)
        .bind(with)
        .execute(&pool)
        .await
        .unwrap();

        assert_eq!(reconcile_orphaned_jobs(&pool).await.unwrap(), 0);
        assert!(job_is_live(&pool, with).await.unwrap());
        assert!(job_is_live(&pool, without).await.unwrap());

        std::fs::write(root.join("a.txt"), "b\n").unwrap();
        assert!(git_ok(root, &["commit", "-q", "-am", "two"]));

        assert_eq!(reconcile_orphaned_jobs(&pool).await.unwrap(), 2);
        assert_eq!(job_status(&pool, with).await, STATUS_INTERRUPTED);
        assert_eq!(job_status(&pool, without).await, STATUS_INTERRUPTED);
    }

    #[tokio::test]
    async fn a_job_with_a_null_snapshot_still_loads() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();

        assert_eq!(load_graph_snapshot(&pool, job_id).await.unwrap(), None);
        let view = load_view(&pool, job_id).await.unwrap();
        assert!(!view.planned);
        load_job(&pool, job_id).await.unwrap();
    }

    async fn insert_job_with_snapshot(
        pool: &sqlx::SqlitePool,
        project_id: &str,
        snapshot: Option<GraphSnapshot>,
    ) -> i64 {
        insert_job(
            pool,
            &NewJob {
                project_id,
                project_root: "/project/a",
                rule_name: None,
                prompt: "p",
                max_items: 5,
                gate_each: true,
                review: true,
                gate_retries: 0,
                head_sha: None,
                max_rounds: None,
                budget_usd: None,
                team_id: None,
                graph: snapshot,
            },
        )
        .await
        .expect("insert a job")
    }

    #[tokio::test]
    async fn a_graph_snapshot_round_trips_and_is_written_once() {
        let pool = test_pool().await;
        let graph = crate::workflows::graph::Graph::default();
        let snapshot = snapshot_of(&graph, Some("autopilot/1.0.0"), Some("sha256:aa")).unwrap();
        let job_id = insert_job_with_snapshot(&pool, "project-a", Some(snapshot.clone())).await;

        let loaded = load_graph_snapshot(&pool, job_id)
            .await
            .unwrap()
            .expect("the snapshot was written with the job");
        assert_eq!(loaded, snapshot);
        assert_eq!(graph_from_snapshot(&loaded).unwrap(), graph);
        assert_eq!(loaded.bundle_ref.as_deref(), Some("autopilot/1.0.0"));
        assert_eq!(loaded.bundle_hash.as_deref(), Some("sha256:aa"));
    }

    /// A bundle edited mid-job does not change the job. Asking about a different installed hash
    /// stands in for the change: only the stored snapshot could answer, and it does not move.
    #[tokio::test]
    async fn the_snapshot_is_never_reread_from_the_bundle() {
        let pool = test_pool().await;
        let graph = crate::workflows::graph::Graph::default();
        let snapshot = snapshot_of(&graph, Some("autopilot/1.0.0"), Some("sha256:aa")).unwrap();
        let pinned = insert_job_with_snapshot(&pool, "project-a", Some(snapshot.clone())).await;
        let legacy = insert_job_with_snapshot(&pool, "project-a", None).await;

        assert_eq!(
            jobs_on_a_different_bundle(&pool, "project-a", "sha256:bb")
                .await
                .unwrap(),
            vec![pinned],
            "a job with a NULL hash is not compared"
        );
        assert!(
            jobs_on_a_different_bundle(&pool, "project-a", "sha256:aa")
                .await
                .unwrap()
                .is_empty(),
            "an equal hash is not drift"
        );
        assert!(
            jobs_on_a_different_bundle(&pool, "project-b", "sha256:bb")
                .await
                .unwrap()
                .is_empty(),
            "another project's jobs are not this project's"
        );
        assert_eq!(
            load_graph_snapshot(&pool, pinned).await.unwrap(),
            Some(snapshot),
            "asking about drift never rewrites the snapshot"
        );
        assert_eq!(load_graph_snapshot(&pool, legacy).await.unwrap(), None);
    }

    // ---- job_nodes store fns --------------------------------------------------------------------

    #[tokio::test]
    async fn insert_singleton_node_is_idempotent_per_round() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();

        let first = insert_singleton_node(&pool, job_id, "plan", 0, "running")
            .await
            .unwrap();
        let again = insert_singleton_node(&pool, job_id, "plan", 0, "passed")
            .await
            .unwrap();

        assert_eq!(first, again, "a second call returns the existing row");
        assert_eq!(
            singleton_status(&pool, job_id, "plan", 0).await.unwrap(),
            Some("running".to_owned()),
            "and does not rewrite it"
        );
        assert_eq!(
            singleton_status(&pool, job_id, "plan", 1).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn a_node_revisited_in_a_new_round_gets_a_new_row() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();

        let r0 = insert_singleton_node(&pool, job_id, "plan", 0, "passed")
            .await
            .unwrap();
        let r1 = insert_singleton_node(&pool, job_id, "plan", 1, "running")
            .await
            .unwrap();

        assert_ne!(r0, r1);
        assert_eq!(nodes_of(&pool, job_id).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn set_singleton_status_is_a_compare_and_set() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        insert_singleton_node(&pool, job_id, "review", 0, "pending")
            .await
            .unwrap();

        assert!(
            !set_singleton_status(&pool, job_id, "review", 0, &["running"], "passed")
                .await
                .unwrap(),
            "the row is not in the `from` set"
        );
        assert!(
            set_singleton_status(&pool, job_id, "review", 0, &["pending"], "running")
                .await
                .unwrap()
        );
        assert!(
            set_singleton_status(&pool, job_id, "review", 0, &[], "passed")
                .await
                .unwrap(),
            "an empty `from` means any status"
        );
        assert_eq!(
            singleton_status(&pool, job_id, "review", 0).await.unwrap(),
            Some("passed".to_owned())
        );
    }

    #[tokio::test]
    async fn next_ordinal_counts_one_fan_not_the_job() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();

        assert_eq!(next_ordinal(&pool, job_id, "implement").await.unwrap(), 0);
        seed_fan_items(&pool, job_id, "implement", 3).await;
        seed_fan_items(&pool, job_id, "review", 1).await;

        assert_eq!(next_ordinal(&pool, job_id, "implement").await.unwrap(), 3);
        assert_eq!(next_ordinal(&pool, job_id, "review").await.unwrap(), 1);
        assert_eq!(next_ordinal(&pool, job_id, "other").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn plan_is_recorded_reads_the_plan_row_or_a_queue() {
        let pool = test_pool().await;
        let bare = seed_job(&pool, "project-a", "running").await.unwrap();
        let planned = seed_job(&pool, "project-b", "running").await.unwrap();
        let queued = seed_job(&pool, "project-c", "running").await.unwrap();
        let running_plan = seed_job(&pool, "project-d", "running").await.unwrap();
        insert_singleton_node(&pool, planned, "plan", 0, "passed")
            .await
            .unwrap();
        seed_fan_items(&pool, queued, "implement", 1).await;
        insert_singleton_node(&pool, running_plan, "plan", 0, "running")
            .await
            .unwrap();

        assert!(!plan_is_recorded(&pool, bare).await.unwrap());
        assert!(plan_is_recorded(&pool, planned).await.unwrap());
        assert!(plan_is_recorded(&pool, queued).await.unwrap());
        assert!(
            !plan_is_recorded(&pool, running_plan).await.unwrap(),
            "a plan node still running has not finished"
        );
    }

    #[tokio::test]
    async fn current_node_names_the_running_stage_and_item() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_fan_items(&pool, job_id, "implement", 3).await;
        let item_two: i64 =
            sqlx::query_scalar("SELECT id FROM job_nodes WHERE job_id = ? AND ordinal = 1")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let run_id = seed_node(&pool, job_id, "implement", "running").await;
        sqlx::query("UPDATE runs SET item_id = ? WHERE id = ?")
            .bind(item_two)
            .bind(run_id)
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(
            current_node(&pool, job_id).await.unwrap(),
            Some(CurrentNode {
                node_id: "implement".to_owned(),
                ordinal: Some(1),
                of: Some(3),
            })
        );
    }

    #[tokio::test]
    async fn current_node_says_gate_for_an_implemented_item() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_fan_items(&pool, job_id, "implement", 2).await;
        sqlx::query("UPDATE job_nodes SET status = 'implemented' WHERE job_id = ? AND ordinal = 0")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(
            current_node(&pool, job_id).await.unwrap(),
            Some(CurrentNode {
                node_id: "gate".to_owned(),
                ordinal: Some(0),
                of: Some(2),
            })
        );
    }

    #[tokio::test]
    async fn current_node_is_none_for_a_terminal_job() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "completed").await.unwrap();
        seed_fan_items(&pool, job_id, "implement", 1).await;

        assert_eq!(current_node(&pool, job_id).await.unwrap(), None);
    }

    #[tokio::test]
    async fn the_queue_view_ignores_singleton_rows() {
        let pool = test_pool().await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        seed_fan_items(&pool, job_id, "implement", 2).await;
        let before = load_view(&pool, job_id).await.unwrap();

        insert_singleton_node(&pool, job_id, "plan", 0, "passed")
            .await
            .unwrap();
        insert_singleton_node(&pool, job_id, "review", 0, "pending")
            .await
            .unwrap();
        let after = load_view(&pool, job_id).await.unwrap();

        assert_eq!(after.items.len(), 2);
        assert_eq!(after.items.len(), before.items.len());
        assert_eq!(after.rounds, before.rounds);
    }

    // ---- what each node is told ----------------------------------------------------------------

    /// The plan node's whole contract, and the one place an empty queue has to be named as a
    /// legitimate answer — otherwise a model asked to plan will find something to plan.
    #[test]
    fn the_plan_node_is_told_the_file_is_the_only_thing_read() {
        let prompt = plan_prompt("advance the backlog", 5, "/wt/.nucleos", None, false);
        assert!(prompt.contains("advance the backlog"));
        assert!(prompt.contains("/wt/.nucleos/plan.json"));
        assert!(prompt.contains("at most 5"));
        assert!(prompt.contains(r#"{"items": []}"#));
    }

    /// The hint is asked for as optional: a planner not told it may decline invents paths, and a
    /// confident wrong list sends the implement node to the wrong place.
    #[test]
    fn plan_prompt_asks_for_optional_file_hints() {
        let prompt = plan_prompt("advance the backlog", 5, "/wt/.nucleos", None, false);

        assert!(
            prompt.contains(r#""files""#),
            "the shape must name the field: {prompt}"
        );
        let lowered = prompt.to_lowercase();
        assert!(
            lowered.contains("optional") || lowered.contains("if you"),
            "naming files must be offered, not required: {prompt}"
        );
        assert!(
            lowered.contains("best effort")
                || lowered.contains("best-effort")
                || lowered.contains("guess"),
            "the planner must be told a partial answer is acceptable: {prompt}"
        );
    }

    /// With a hint the node is told where to start and that the list is not a boundary; with no
    /// hint the prompt is unchanged, so an older plan gets the same brief.
    #[test]
    fn implement_prompt_names_the_hinted_files_as_a_possibly_incomplete_list() {
        let hints = [
            "core/src/job.rs".to_owned(),
            "core/migrations/0052.sql".to_owned(),
        ];
        let hinted = implement_prompt("write the thing", 0, 3, "/wt/.nucleos", &hints, None, None);

        assert!(hinted.contains("core/src/job.rs"));
        assert!(hinted.contains("core/migrations/0052.sql"));
        assert!(
            hinted.to_lowercase().contains("incomplete"),
            "the list is a hint, not a boundary: {hinted}"
        );

        let bare = implement_prompt("write the thing", 0, 3, "/wt/.nucleos", &[], None, None);
        assert_eq!(
            bare,
            "You are item 1 of 3 in an autonomous job. The working tree already holds the work \
             of the earlier items; this is the only one you do.\n\n\
             write the thing\n\n\
             The full queue is in /wt/.nucleos/plan.json for context. Do not start another item \
             and do not edit that file. Your work is verified by the daemon after you finish, so \
             leave the tree building, and do not run the whole suite yourself. While you work, \
             check your change with the verify tool: kind test (or check for a quick compile), \
             scope own, and files set to the paths you changed. It runs only the tests those \
             files select, and answers within seconds with the result or a ticket. An unfinished \
             ticket is not yours to wait on: the daemon verifies your files after you finish, so \
             never poll verify_status, and do not start the same check again. If the project has no test map, own runs nothing and \
             says so; then run the narrowest test that tells you your change works. If you hand \
             part of this item to subagents, tell each one to call verify with scope own and the \
             files it changed. A command of yours that prints nothing for long is taken for a \
             hang, and it ends this item. Leave it UNCOMMITTED: the job commits for you once the \
             gate agrees, and \
             committing by hand stops this item to ask permission for something already arranged."
        );
        // Said twice on purpose: the equality above is the guarantee, and this says what it is a
        // guarantee *of* — an unhinted node is never told about a hint mechanism it has no hint for,
        // and never invited to wonder which files were meant.
        let lowered = bare.to_lowercase();
        assert!(
            !lowered.contains("hint"),
            "no hint, no hint paragraph: {bare}"
        );
        assert!(
            !lowered.contains("incomplete"),
            "nothing to be incomplete: {bare}"
        );
        assert!(
            !lowered.contains("start with"),
            "no files to start with: {bare}"
        );

        // The paragraph is appended, so everything the node was told before it is still there.
        assert!(hinted.starts_with(&bare));
    }

    /// A retry is only worth a run if the node is told what the gate said.
    #[test]
    fn the_retry_prompt_carries_the_gate_output() {
        let first = implement_prompt("write the thing", 0, 3, "/wt/.nucleos", &[], None, None);
        let retry = implement_prompt(
            "write the thing",
            0,
            3,
            "/wt/.nucleos",
            &[],
            Some("FAILED test_x"),
            None,
        );

        assert!(
            retry.contains("FAILED test_x"),
            "the retrying node was not told what failed: {retry}"
        );
        assert!(
            !first.contains("FAILED test_x"),
            "a first attempt must carry no account of a gate it never faced: {first}"
        );
        assert!(
            retry.starts_with(&first),
            "the gate's output is appended to the brief, not substituted for part of it: {retry}"
        );
    }

    /// The bound that keeps a megabyte of test runner out of the database and out of the next
    /// prompt, and the boundary walk that keeps that bound from being a crash.
    #[test]
    fn the_stored_gate_output_is_a_tail_that_never_cuts_a_character_in_half() {
        let short = "FAILED test_x\ntest result: FAILED. 1 failed";
        assert_eq!(
            gate_output_tail(short),
            short,
            "an output already inside the bound must arrive whole"
        );

        let long = format!("{}test result: FAILED. 3 failed", "noise\n".repeat(20_000));
        let kept = gate_output_tail(&long);
        assert!(
            kept.len() <= GATE_OUTPUT_TAIL,
            "kept {} bytes, over the {GATE_OUTPUT_TAIL}-byte bound",
            kept.len()
        );
        assert!(
            kept.ends_with("test result: FAILED. 3 failed"),
            "the summary line is the part a retry acts on, and it did not survive: {kept}"
        );

        // `€` is three bytes and 4096 is not a multiple of three, so the naive cut lands INSIDE a
        // character here. Chosen rather than stumbled upon: a two-byte character divides 4096
        // evenly, so an implementation with no walk at all would pass a test written with `é`.
        let accented = "€".repeat(2_000);
        let walked = gate_output_tail(&accented);
        assert!(
            accented.ends_with(walked),
            "the walk moved the cut past the end of the output"
        );
        assert!(
            GATE_OUTPUT_TAIL - walked.len() < 4,
            "the walk skipped {} bytes looking for a boundary, which is more than one character",
            GATE_OUTPUT_TAIL - walked.len()
        );
    }

    /// : the review node's independence is structural, not requested. It is never given a
    /// builder's session because no builder session is kept for it to resume.
    #[test]
    fn the_review_node_is_given_a_diff_and_no_reasoning() {
        let with_base = review_prompt("t", Some("deadbeef"), "/wt/.nucleos", false, false);
        assert!(with_base.contains("git diff deadbeef..HEAD"));

        // No recorded base: git would not answer when the job started. Asking for the branch's own
        // commits is worse than naming a sha and better than reviewing a guess.
        let without = review_prompt("t", None, "/wt/.nucleos", false, false);
        assert!(without.contains("git log --oneline"));
    }

    /// The review is given the task as it was asked, and the spec when there is one, and is told to
    /// judge the diff against them and not only against the queue.
    #[test]
    fn the_review_judges_the_diff_against_the_task_and_not_only_the_queue() {
        let task = "a change that merely widens the margin until the test stops failing loses that \
                    property and is not a fix";
        let with = review_prompt(task, Some("deadbeef"), "/wt/.nucleos", true, false);

        assert!(
            with.contains(task),
            "the review has to see what was actually asked, word for word: {with}"
        );
        assert!(
            with.contains("/wt/.nucleos/spec.md"),
            "the review was not sent to the brief that exists: {with}"
        );
        for section in ["Done means", "Not this"] {
            assert!(
                with.contains(section),
                "the review has to be pointed at `{section}`, the part a diff can break while \
                 satisfying every item of the queue: {with}"
            );
        }
        assert!(
            with.contains("judged against the task"),
            "the review has to judge against the task, not only against the queue: {with}"
        );
        assert!(
            with.contains("the fault is the queue's"),
            "a flaw that comes from the plan has to be reportable as the plan's: {with}"
        );

        let without = review_prompt(task, Some("deadbeef"), "/wt/.nucleos", false, false);
        assert!(without.contains(task));
        assert!(without.contains("judged against the task"));
        assert!(
            !without.contains("spec.md"),
            "the review was sent to a brief that was never written: {without}"
        );

        // And the rules the node already had are all still there.
        assert!(with.contains("git diff deadbeef..HEAD"));
        assert!(with.contains("/wt/.nucleos/plan.json"));
        assert!(with.contains("Change no files"));
        assert!(with.contains("Read, Grep and Glob"));
    }

    /// The wiring the prompt test cannot see: the node that is started is handed the job's own
    /// prompt, and is sent to the brief because the spec node left one on disk.
    #[tokio::test]
    async fn the_review_node_is_handed_the_jobs_task_and_the_brief_on_disk() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = job_ready_to_review(&pool, worktree.path()).await;
        std::fs::write(
            worktree
                .path()
                .join(crate::execution::worktree::ARTIFACTS_DIR)
                .join(SPEC_FILE),
            "## Done means\n\n## Not this\n",
        )
        .unwrap();

        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;

        let prompt: String =
            sqlx::query_scalar("SELECT prompt FROM runs WHERE job_id = ? AND stage = 'review'")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            prompt.contains("pull from the todo list and advance what you can"),
            "the review node was not handed the task it is to judge against: {prompt}"
        );
        assert!(
            prompt.contains(&format!("{}/{SPEC_FILE}", artifacts_for(worktree.path()))),
            "the review node was not sent to the brief the spec node wrote: {prompt}"
        );
    }

    // -- The council in front of the review node ---------------------------------------------

    /// A roster that would advise, with the consumers the caller asks for.
    fn advising_roster(job_review: bool) -> crate::config::CouncilConfig {
        crate::config::CouncilConfig {
            timeout_seconds: 1,
            rounds: crate::config::DEFAULT_COUNCIL_ROUNDS,
            consumers: crate::config::CouncilConsumers {
                job_review,
                proposal_advice: false,
            },
            chairman: crate::config::SeatSpec {
                kind: Some(crate::config::SeatKind::Cloud),
                model_ref: Some("the-chairman".to_string()),
                agent: None,
            },
            members: vec![crate::config::SeatSpec {
                kind: Some(crate::config::SeatKind::Cloud),
                model_ref: Some("a-member".to_string()),
                agent: None,
            }],
        }
    }

    /// The same state, with a council runtime swapped in. `token` is what decides whether
    /// `council::start` can get past its second line -- see `a_council_that_will_not_start...`.
    async fn state_with_council(
        pool: sqlx::SqlitePool,
        config: Option<crate::config::CouncilConfig>,
        token: Option<&str>,
    ) -> AppState {
        let state = test_state(pool).await;
        AppState {
            council: std::sync::Arc::new(crate::council::CouncilRuntime::new(
                config,
                token.map(str::to_string),
            )),
            ..state
        }
    }

    /// A council row written by hand, so a job's side of the seam can be walked without spending a
    /// deliberation. A synthesis goes where the real one does: the transcript of the run in
    /// `chairman_run_id`, which is not a column and must not be treated as one.
    async fn seed_council(pool: &sqlx::SqlitePool, id: &str, status: &str) {
        sqlx::query(
            "INSERT INTO council_runs
               (id, created_at, question, status, stage, anon_seed, chairman_kind, chairman_ref)
             VALUES (?, ?, 'what should the reviewer look at', ?, 3, ?, 'cloud', 'the-chairman')",
        )
        .bind(id)
        .bind(Utc::now().to_rfc3339())
        .bind(status)
        .bind(id)
        .execute(pool)
        .await
        .expect("insert a council");
    }

    /// Settles a seeded council with the text its chairman wrote.
    async fn settle_council(pool: &sqlx::SqlitePool, id: &str, synthesis: &str) {
        let run_id: i64 = sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, mode, created_at, stdout)
             VALUES ('project-a', 'synthesize', 'completed', 'assistant', ?, ?)",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(synthesis)
        .execute(pool)
        .await
        .expect("insert the chairman's run")
        .last_insert_rowid();
        sqlx::query("UPDATE council_runs SET status = ?, chairman_run_id = ? WHERE id = ?")
            .bind(crate::council::STATUS_DONE)
            .bind(run_id)
            .bind(id)
            .execute(pool)
            .await
            .expect("settle the council");
    }

    /// A job with everything done but its review, and a directory to hand work through.
    async fn job_ready_to_review(pool: &sqlx::SqlitePool, worktree: &std::path::Path) -> i64 {
        let job_id = seed_job(pool, "project-a", "running").await.unwrap();
        sqlx::query("UPDATE jobs SET project_root = ? WHERE id = ?")
            .bind(worktree.to_string_lossy().into_owned())
            .bind(job_id)
            .execute(pool)
            .await
            .unwrap();
        seed_worktree(pool, job_id, worktree).await;
        seed_items(pool, job_id, &["passed", "passed"]).await;
        job_id
    }

    async fn stages_run(pool: &sqlx::SqlitePool, job_id: i64) -> Vec<String> {
        sqlx::query_scalar("SELECT stage FROM runs WHERE job_id = ? ORDER BY id")
            .bind(job_id)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    async fn review_council_of(pool: &sqlx::SqlitePool, job_id: i64) -> Option<String> {
        sqlx::query_scalar::<_, Option<String>>("SELECT review_council_id FROM jobs WHERE id = ?")
            .bind(job_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn councils_held(pool: &sqlx::SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM council_runs")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    fn council_file_in(worktree: &std::path::Path) -> std::path::PathBuf {
        worktree
            .join(crate::execution::worktree::ARTIFACTS_DIR)
            .join(COUNCIL_FILE)
    }

    /// Both consumers ship off, and off has to mean the unchanged pipeline: the review node starts
    /// on the same pass with a prompt that names no council, and nothing is convened.
    #[tokio::test]
    async fn a_job_with_council_review_off_walks_exactly_as_it_did() {
        let pool = test_pool().await;
        // The shipped state: no roster at all, which is what `CouncilRuntime::default()` is.
        let state = test_state(pool.clone()).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = job_ready_to_review(&pool, worktree.path()).await;

        assert_eq!(
            both(&load_view(&pool, job_id).await.unwrap()),
            Next::SpawnReview
        );
        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;

        assert_eq!(stages_run(&pool, job_id).await, vec!["review"]);
        assert_eq!(councils_held(&pool).await, 0);
        assert_eq!(review_council_of(&pool, job_id).await, None);
        assert_ne!(job_status(&pool, job_id).await, "waiting");

        let prompt: String = sqlx::query_scalar("SELECT prompt FROM runs WHERE job_id = ?")
            .bind(job_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            !prompt.contains(COUNCIL_FILE),
            "a review with no council must not be sent to a file that is not there: {prompt}"
        );
    }

    /// A configured council that refuses to start is a council that never happened, and the job
    /// walks on. Deterministic because the refusal is `Unavailable` -- a runtime holding a roster
    /// and no daemon key, which `council::start` turns down before any row exists.
    #[tokio::test]
    async fn a_council_that_will_not_start_does_not_hold_the_job() {
        let pool = test_pool().await;
        let state = state_with_council(pool.clone(), Some(advising_roster(true)), None).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = job_ready_to_review(&pool, worktree.path()).await;

        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;

        assert_eq!(stages_run(&pool, job_id).await, vec!["review"]);
        assert_eq!(councils_held(&pool).await, 0);
        assert_eq!(review_council_of(&pool, job_id).await, None);
        assert_ne!(
            job_status(&pool, job_id).await,
            "waiting",
            "a council that could not convene must never be able to park a job"
        );
    }

    /// The whole of the parked path: the job waits while the council deliberates, and the tick
    /// after it settles writes the synthesis beside the queue and starts the node.
    #[tokio::test]
    async fn a_council_review_parks_the_job_and_unparks_it_when_the_council_settles() {
        let pool = test_pool().await;
        let state =
            state_with_council(pool.clone(), Some(advising_roster(true)), Some("key")).await;
        let worktree = tempfile::tempdir().unwrap();
        let job_id = job_ready_to_review(&pool, worktree.path()).await;

        // A council already convened for this job and still thinking. Seeded rather than spent:
        // this test is about what the JOB does with a council, not about the council.
        seed_council(&pool, "council-1", crate::council::STATUS_RUNNING).await;
        sqlx::query("UPDATE jobs SET review_council_id = 'council-1' WHERE id = ?")
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();

        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;
        assert_eq!(job_status(&pool, job_id).await, "waiting");
        let reason: Option<String> =
            sqlx::query_scalar("SELECT wait_reason FROM jobs WHERE id = ?")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(reason.as_deref(), Some(WAIT_COUNCIL));
        assert!(
            stages_run(&pool, job_id).await.is_empty(),
            "the review must not start while the council it is going to read is still writing"
        );

        // The council settles. `drive` is what a tick actually calls, and it unparks before it
        // re-reads anything -- so the whole pass is driven rather than `advance` alone.
        settle_council(&pool, "council-1", "watch the cursor").await;
        let job = load_job(&pool, job_id).await.unwrap();
        drive(&state, job, Utc::now()).await;

        let written = std::fs::read_to_string(council_file_in(worktree.path()))
            .expect("the synthesis lands where `review_prompt` sends the node");
        assert_eq!(written, "watch the cursor");
        assert_eq!(stages_run(&pool, job_id).await, vec!["review"]);
        let prompt: String =
            sqlx::query_scalar("SELECT prompt FROM runs WHERE job_id = ? AND stage = 'review'")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(prompt.contains(COUNCIL_FILE));

        // And the latch held: the column is not cleared when the council settles, precisely so a
        // pass that comes back here cannot convene a second deliberation.
        assert_eq!(
            review_council_of(&pool, job_id).await.as_deref(),
            Some("council-1")
        );
        assert_eq!(councils_held(&pool).await, 1);
    }

    /// Four ways a council ends with nothing to say -- errored, cancelled, gone from the record
    /// entirely, and settled with no transcript to read -- and none of them may hold the job. The
    /// review runs unadvised, as for a job with no council configured.
    #[tokio::test]
    async fn a_council_that_failed_does_not_hold_the_job() {
        for (label, status) in [
            ("errored", Some(crate::council::STATUS_ERROR)),
            ("cancelled", Some(crate::council::STATUS_CANCELLED)),
            ("pruned", None),
            ("done with no synthesis", Some(crate::council::STATUS_DONE)),
        ] {
            let pool = test_pool().await;
            let state =
                state_with_council(pool.clone(), Some(advising_roster(true)), Some("key")).await;
            let worktree = tempfile::tempdir().unwrap();
            let job_id = job_ready_to_review(&pool, worktree.path()).await;
            if let Some(status) = status {
                seed_council(&pool, "council-1", status).await;
            }
            sqlx::query("UPDATE jobs SET review_council_id = 'council-1' WHERE id = ?")
                .bind(job_id)
                .execute(&pool)
                .await
                .unwrap();

            let job = load_job(&pool, job_id).await.unwrap();
            advance(&state, &job, Utc::now()).await;

            assert_eq!(
                stages_run(&pool, job_id).await,
                vec!["review"],
                "a council that {label} must not stop the review from happening"
            );
            assert_ne!(job_status(&pool, job_id).await, "waiting", "{label}");
            assert!(
                !council_file_in(worktree.path()).exists(),
                "a council that {label} writes no advice, and the node must not be told there is any"
            );
        }
    }

    /// A prompt naming a file that is not there fails by omission and misleads the node. The
    /// consumer is off by default, so absent is the common case.
    #[test]
    fn the_review_prompt_names_the_council_file_only_when_it_exists() {
        let without = review_prompt("t", Some("deadbeef"), "/wt/.nucleos", false, false);
        assert!(!without.contains(COUNCIL_FILE));

        let with = review_prompt("t", Some("deadbeef"), "/wt/.nucleos", false, true);
        assert!(with.contains(&format!("/wt/.nucleos/{COUNCIL_FILE}")));
        // Named as advice, in the same paragraph. The gate holds ship/no-ship and the panel never
        // saw this branch, so a node told to read a synthesis must not read it as a verdict.
        assert!(with.contains("ADVICE"));
        assert!(
            with.contains("the diff is what is real"),
            "the node is told which of the two to believe when they disagree: {with}"
        );
        // And nothing else about the prompt moved.
        assert!(with.contains("git diff deadbeef..HEAD"));
        assert!(with.contains("/wt/.nucleos/plan.json"));
        assert!(with.contains("Read, Grep and Glob"));
    }

    /// The words an owner would leave on a job in flight, and the item they arrive beside.
    const A_NOTE: &str = "when you get to item 3, update the docs too";
    const AN_ITEM: &str = "rename the cursor helper";

    /// Drives the production briefing seam through run creation and the item-keyed trace write.
    #[tokio::test(flavor = "current_thread")]
    async fn a_node_leaves_the_trace_of_its_briefing_once_its_run_exists() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = walkable_repo("nucleos-job-brief-", "git --version");
        let root = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(root.path());
        let pool = test_pool().await;
        let (state, runner) = test_state_with_runner(pool.clone()).await;

        let job_id = seed_job_in(&pool, "project-a", "running", &repo.to_string_lossy(), None)
            .await
            .unwrap();
        let owner = crate::execution::worktree::Owner::Job(job_id);
        let info = crate::execution::worktree::create(&repo, owner)
            .await
            .expect("provision the job's worktree");
        crate::execution::worktree::record(
            &pool,
            owner,
            "project-a",
            &repo.to_string_lossy(),
            &info.path.to_string_lossy(),
            &info.branch,
            info.base_sha.as_deref(),
        )
        .await
        .expect("record the job's worktree");
        seed_items(&pool, job_id, &["pending"]).await;
        sqlx::query("UPDATE job_nodes SET description = ? WHERE job_id = ? AND ordinal = 0")
            .bind(AN_ITEM)
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        seed_active_knowledge(&pool, "the cursor helper lives in ui").await;

        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;

        let (item_id, run_id): (i64, Option<i64>) =
            sqlx::query_as("SELECT id, run_id FROM job_nodes WHERE job_id = ? AND ordinal = 0")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let run_id = run_id.expect("the item's node started, so its briefing has a run to name");
        let prompt: String = sqlx::query_scalar("SELECT prompt FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(prompt.contains("the cursor helper lives in ui"));

        let trace: Vec<(bool, Option<i64>, f64, Option<String>)> = sqlx::query_as(
            "SELECT shown, item_id, s_fts, credited_at
               FROM run_knowledge
              WHERE run_id = ?",
        )
        .bind(run_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(trace.len(), 1);
        assert!(trace[0].0);
        assert_eq!(trace[0].1, Some(item_id));
        assert!(trace[0].2 > 0.0);
        assert_eq!(trace[0].3, None);

        for _ in 0..250 {
            if runner.last_prompt.lock().unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let launched = runner
            .last_prompt
            .lock()
            .unwrap()
            .clone()
            .expect("the node's CLI launch should receive its prompt");
        assert_eq!(
            launched
                .matches("Earlier work left the notes below")
                .count(),
            1,
            "a job node is briefed by spawn_node and must not be briefed again by create_run_with",
        );
    }

    /// The one seam a job's words have to cross, driven end to end.
    #[tokio::test(flavor = "current_thread")]
    async fn a_note_left_on_a_job_reaches_the_next_nodes_prompt() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = walkable_repo("nucleos-job-note-", "git --version");
        let root = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(root.path());
        let pool = test_pool().await;
        let (state, _runner) = test_state_with_runner(pool.clone()).await;
        let state = with_home(state, &_container);

        let job_id = seed_job_in(&pool, "project-a", "running", &repo.to_string_lossy(), None)
            .await
            .unwrap();
        let owner = crate::execution::worktree::Owner::Job(job_id);
        let info = crate::execution::worktree::create(&repo, owner)
            .await
            .expect("provision the job's worktree");
        crate::execution::worktree::record(
            &pool,
            owner,
            "project-a",
            &repo.to_string_lossy(),
            &info.path.to_string_lossy(),
            &info.branch,
            info.base_sha.as_deref(),
        )
        .await
        .expect("record the job's worktree");
        seed_items(&pool, job_id, &["pending"]).await;
        sqlx::query("UPDATE job_nodes SET description = ? WHERE job_id = ? AND ordinal = 0")
            .bind(AN_ITEM)
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();

        let note_id = crate::notes::leave(&pool, job_id, A_NOTE, "helena")
            .await
            .expect("the owner leaves a note on a job already running");

        let job = load_job(&pool, job_id).await.unwrap();
        advance(&state, &job, Utc::now()).await;

        let run_id: Option<i64> =
            sqlx::query_scalar("SELECT run_id FROM job_nodes WHERE job_id = ? AND ordinal = 0")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let run_id = run_id.expect("the item's node started, so there is a prompt to look at");
        let prompt: String = sqlx::query_scalar("SELECT prompt FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();

        assert!(
            prompt.contains(A_NOTE),
            "the note never reached the node it was left for: {prompt}"
        );
        assert!(
            prompt.contains(AN_ITEM),
            "the note took the place of the item's brief instead of being added to it: {prompt}"
        );
        assert_eq!(
            crate::notes::pending(&pool, job_id)
                .await
                .unwrap()
                .iter()
                .map(|note| note.id)
                .collect::<Vec<_>>(),
            Vec::<i64>::new(),
            "note {note_id} is still queued after being read out, so every later node of this job \
             gets told the same thing again"
        );
    }

    /// A node that never started was told nothing, and the note has to still be waiting.
    #[tokio::test]
    async fn a_note_is_not_consumed_by_a_node_that_failed_to_start() {
        let pool = test_pool().await;
        let (state, _runner) = test_state_with_runner(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        // The race the compare-and-swap exists to lose: another pass claimed this item first, so its
        // row already says `running` and the claim below — which expects `pending`, the status the
        // caller last saw — matches nothing.
        seed_items(&pool, job_id, &["running"]).await;

        let note_id = crate::notes::leave(&pool, job_id, A_NOTE, "helena")
            .await
            .expect("the owner leaves a note on a job already running");

        let job = load_job(&pool, job_id).await.unwrap();
        let step = spawn_node(
            &state,
            &job,
            NodeSpec {
                node_id: "implement",
                claim: Some(ItemClaim {
                    ordinal: 0,
                    held: "pending",
                }),
                launch: dispatch::NodeLaunch::plain(
                    "the brief this node would have been given".to_owned(),
                ),
            },
            (PathBuf::from("/project/a/worktree"), "nucleos/job".into()),
            NoRoom::Park,
        )
        .await;

        assert_eq!(
            step,
            Pass::Stopped,
            "an item that could not be claimed has to end the pass"
        );
        let started: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE job_id = ?")
            .bind(job_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            started, 0,
            "the premise of this test is that no node started, and one did"
        );

        assert_eq!(
            crate::notes::pending(&pool, job_id)
                .await
                .unwrap()
                .iter()
                .map(|note| note.id)
                .collect::<Vec<_>>(),
            vec![note_id],
            "the note was spent on a node that never read it, and nothing will say so"
        );
    }

    /// A plan node created while its job was being cancelled is cancelled too.
    #[tokio::test(flavor = "current_thread")]
    async fn a_plan_node_started_as_its_job_was_cancelled_is_cancelled() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = walkable_repo("nucleos-job-plan-cancel-", "git --version");
        let root = tempfile::tempdir().expect("worktree root");
        let _env = WorktreeRootEnv::set(root.path());
        let pool = test_pool().await;
        let (state, runner) = test_state_with_runner(pool.clone()).await;
        // Slow enough that the node is still in flight when the pass decides about it, so a
        // `completed` cannot stand in for the cancel this test is about.
        *runner.delay.lock().unwrap() = Some(std::time::Duration::from_secs(60));
        let state = with_home(state, &_container);

        let job_id = seed_job_in(&pool, "project-a", "running", &repo.to_string_lossy(), None)
            .await
            .unwrap();
        let owner = crate::execution::worktree::Owner::Job(job_id);
        let info = crate::execution::worktree::create(&repo, owner)
            .await
            .expect("provision the job's worktree");
        crate::execution::worktree::record(
            &pool,
            owner,
            "project-a",
            &repo.to_string_lossy(),
            &info.path.to_string_lossy(),
            &info.branch,
            info.base_sha.as_deref(),
        )
        .await
        .expect("record the job's worktree");

        // Read live; the cancel lands after the read and before the node exists.
        let job = load_job(&pool, job_id).await.unwrap();
        sqlx::query("UPDATE jobs SET status = ? WHERE id = ?")
            .bind(STATUS_CANCELLED)
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();

        spawn_node(
            &state,
            &job,
            NodeSpec {
                node_id: "plan",
                claim: None,
                launch: dispatch::NodeLaunch::plain("plan the job".to_owned()),
            },
            (info.path.clone(), info.branch.clone()),
            NoRoom::Park,
        )
        .await;

        let statuses: Vec<String> =
            sqlx::query_scalar("SELECT status FROM runs WHERE job_id = ? AND stage = 'plan'")
                .bind(job_id)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            statuses,
            vec![STATUS_CANCELLED.to_owned()],
            "a plan node was left running on a cancelled job"
        );
    }

    // ---- which gate an item takes, driven through `gate_item_with` -----------------------------

    /// A job whose project root and worktree are one real repository carrying a test map, cut at
    /// its first commit and standing on its second, with a running verify executor on the same pool.
    struct ScopeJob {
        pool: sqlx::SqlitePool,
        state: AppState,
        job: JobRow,
        executor: std::sync::Arc<crate::verify::exec::Executor>,
        _repo: tempfile::TempDir,
        _machine: tempfile::TempDir,
    }

    /// `rostered` is whether the repository is a known project's root; without it `submit` refuses
    /// the scope request (`project_for_worktree` finds no project) before anything is queued.
    async fn scope_job(rostered: bool) -> ScopeJob {
        scope_job_with(rostered, "gate_command: git --version\n").await
    }

    /// `scope_job` with the machine's `autopilot.yaml` text chosen by the test.
    async fn scope_job_with(rostered: bool, rules: &str) -> ScopeJob {
        scope_job_opts(rostered, rules, true).await
    }

    /// `scope_job_with`; `run` says whether the verify executor's worker loop is started. Without
    /// it a submitted ticket stays fully queued.
    async fn scope_job_opts(rostered: bool, rules: &str, run: bool) -> ScopeJob {
        scope_job_mapped(rostered, rules, run, "").await
    }

    /// `scope_job_opts`; `group_extra` is appended to the map's one group.
    async fn scope_job_mapped(
        rostered: bool,
        rules: &str,
        run: bool,
        group_extra: &str,
    ) -> ScopeJob {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        std::fs::create_dir_all(root.join("core")).unwrap();
        std::fs::write(root.join("core/a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(
            root.join(crate::tests_map::MAP_FILE),
            format!(
                "version: 1
tests:
  groups:
    core:
      paths: [core/]
      check: git --version
      command: git --version
{group_extra}"
            ),
        )
        .unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@x"],
            vec!["config", "user.name", "test"],
            vec!["add", "-A"],
            vec!["commit", "-q", "-m", "one"],
        ] {
            assert!(git_ok(root, &args), "git {args:?}");
        }
        let base = String::from_utf8(
            std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        std::fs::write(root.join("core/a.rs"), "fn a() { let _ = 1; }\n").unwrap();
        assert!(git_ok(root, &["commit", "-q", "-am", "two"]));

        let machine = tempfile::tempdir().unwrap();
        crate::project::rules::testing::publish_rules("project-a", rules);
        let pool = test_pool().await;
        let state = AppState {
            machine_config_root: Some(machine.path().to_path_buf()),
            ..test_state(pool.clone()).await
        };
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        let root_text = root.to_string_lossy().into_owned();
        sqlx::query("UPDATE jobs SET project_root = ? WHERE id = ?")
            .bind(&root_text)
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        crate::execution::worktree::record(
            &pool,
            crate::execution::worktree::Owner::Job(job_id),
            "project-a",
            &root_text,
            &root_text,
            "main",
            Some(&base),
        )
        .await
        .unwrap();
        if rostered {
            sqlx::query(
                "INSERT INTO autopilot_state (project_id, mode, project_root) \
                 VALUES ('project-a', 'active', ?)",
            )
            .bind(&root_text)
            .execute(&pool)
            .await
            .unwrap();
        }
        seed_items(&pool, job_id, &["implemented", "implemented"]).await;

        let executor = crate::verify::exec::Executor::new(
            pool.clone(),
            crate::config::VerifyConfig::default(),
            Some(machine.path().to_path_buf()),
        );
        if run {
            tokio::spawn(crate::verify::exec::run_executor(executor.clone()));
        }
        let job = load_job(&pool, job_id).await.unwrap();
        ScopeJob {
            pool,
            state,
            job,
            executor,
            _repo: repo,
            _machine: machine,
        }
    }

    async fn scope_requests(pool: &sqlx::SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT caller FROM verify_requests ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    async fn full_gate_rows(pool: &sqlx::SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM verify_runs WHERE origin = 'job_item'")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// The last item is the measurement a partial is trusted on: it takes the full gate even when
    /// an executor is installed and the map is trusted, and queues nothing with the executor.
    #[tokio::test]
    async fn gate_item_sends_the_last_item_through_the_full_gate_despite_a_trusted_map() {
        let f = scope_job(true).await;

        gate_item_with(&f.state, &f.job, 1, 2, Some(f.executor.clone())).await;

        assert_eq!(scope_requests(&f.pool).await, Vec::<String>::new());
        assert_eq!(full_gate_rows(&f.pool).await, 1);
    }

    /// An intermediate item with an installed executor and a trusted map is measured by `scope`:
    /// a verify request is made in the job's name, and the full gate does not run.
    #[tokio::test]
    async fn gate_item_sends_an_intermediate_item_with_a_trusted_map_through_scope() {
        let f = scope_job(true).await;

        gate_item_with(&f.state, &f.job, 0, 2, Some(f.executor.clone())).await;

        assert_eq!(
            scope_requests(&f.pool).await,
            vec![format!("job:{}", f.job.id)]
        );
        assert_eq!(full_gate_rows(&f.pool).await, 0);
    }

    /// A scope request that cannot even be submitted measured nothing, so the item takes today's
    /// full gate instead of being recorded as errored.
    #[tokio::test]
    async fn gate_item_falls_back_to_the_full_gate_when_scope_cannot_be_submitted() {
        let f = scope_job(false).await;

        gate_item_with(&f.state, &f.job, 0, 2, Some(f.executor.clone())).await;

        assert_eq!(scope_requests(&f.pool).await, Vec::<String>::new());
        assert_eq!(full_gate_rows(&f.pool).await, 1);
        assert_eq!(item_statuses(&f.pool, f.job.id).await[0], "passed");
    }

    async fn stored_scope_gate(pool: &sqlx::SqlitePool, job_id: i64) -> Option<String> {
        sqlx::query_scalar("SELECT scope_gate FROM jobs WHERE id = ?")
            .bind(job_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// A ticket still fully queued past the gate timeout does not end the job: the pass is
    /// pending, the item is untouched, the ticket id is stored, and later ticks poll the same ticket
    /// instead of submitting another.
    #[tokio::test]
    async fn a_queued_scope_ticket_past_the_timeout_leaves_the_job_waiting() {
        let f = scope_job_opts(true, "gate_command: git --version\n", false).await;
        let zero = std::time::Duration::ZERO;

        for _ in 0..2 {
            let pass =
                gate_item_timed(&f.state, &f.job, 0, 2, Some(f.executor.clone()), zero, zero).await;
            assert_eq!(pass, Pass::Stopped);
        }

        assert_eq!(item_statuses(&f.pool, f.job.id).await[0], "implemented");
        assert_eq!(
            scope_requests(&f.pool).await,
            vec![format!("job:{}", f.job.id)],
            "the stored ticket is polled, not submitted again"
        );
        let stored = stored_scope_gate(&f.pool, f.job.id).await.unwrap();
        assert!(stored.contains("\"ordinal\":0"), "{stored}");
    }

    /// A later tick that finds the stored ticket done records its verdict, clears the stored id, and
    /// does not submit again.
    #[tokio::test]
    async fn a_later_tick_records_the_verdict_of_the_stored_scope_ticket() {
        let f = scope_job_opts(true, "gate_command: git --version\n", false).await;
        let zero = std::time::Duration::ZERO;
        let limit = crate::state::DEFAULT_GATE_TIMEOUT;
        gate_item_timed(
            &f.state,
            &f.job,
            0,
            2,
            Some(f.executor.clone()),
            zero,
            limit,
        )
        .await;
        assert!(stored_scope_gate(&f.pool, f.job.id).await.is_some());

        tokio::spawn(crate::verify::exec::run_executor(f.executor.clone()));
        let pass = gate_item_timed(
            &f.state,
            &f.job,
            0,
            2,
            Some(f.executor.clone()),
            std::time::Duration::from_secs(30),
            limit,
        )
        .await;

        assert_eq!(pass, Pass::Continued);
        assert_eq!(item_statuses(&f.pool, f.job.id).await[0], "passed");
        assert_eq!(scope_requests(&f.pool).await.len(), 1);
        assert_eq!(stored_scope_gate(&f.pool, f.job.id).await, None);
    }

    /// Units that started running and then outlast the old ticket-wide timeout do not error the item:
    /// no elapsed time ends the gate, so it keeps waiting for the units' own outcome.
    #[tokio::test]
    async fn a_scope_ticket_running_past_the_old_ticket_timeout_is_not_errored() {
        let f = scope_job_opts(true, "gate_command: git --version\n", false).await;
        let zero = std::time::Duration::ZERO;
        gate_item_timed(&f.state, &f.job, 0, 2, Some(f.executor.clone()), zero, zero).await;
        sqlx::query("UPDATE verify_runs SET status = 'running' WHERE status = 'queued'")
            .execute(&f.pool)
            .await
            .unwrap();

        gate_item_timed(&f.state, &f.job, 0, 2, Some(f.executor.clone()), zero, zero).await;

        assert_eq!(item_statuses(&f.pool, f.job.id).await[0], "implemented");
        assert!(stored_scope_gate(&f.pool, f.job.id).await.is_some());
    }

    const SCOPED_FINAL_RULES: &str =
        "gate_command: git --version\ngate_after_land: true\nscoped_final_gate: true\n";

    async fn scoped_feed(pool: &sqlx::SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT summary FROM feed WHERE kind = 'job_gate_scoped' ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    /// With `scoped_final_gate` and `gate_after_land` both on, the last item is measured by
    /// `scope` in the job's name, the full gate does not run, and the feed says which gate ran.
    #[tokio::test]
    async fn gate_item_sends_the_last_item_through_scope_with_scoped_final_and_gate_after_land() {
        let f = scope_job_with(true, SCOPED_FINAL_RULES).await;

        gate_item_with(&f.state, &f.job, 1, 2, Some(f.executor.clone())).await;

        assert_eq!(
            scope_requests(&f.pool).await,
            vec![format!("job:{}", f.job.id)]
        );
        assert_eq!(full_gate_rows(&f.pool).await, 0);
        let said = scoped_feed(&f.pool).await;
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("verify scope"), "{}", said[0]);
    }

    /// A `select` and one filter over `core/a.rs`, the path the job's diff changes.
    const FILTERS: &str = "      select: git --version {filter}
      filters:
        - paths: [core/a.rs]
          expr: 'test(/^a::/)'
";

    async fn scope_argvs(pool: &sqlx::SqlitePool) -> Vec<Vec<String>> {
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT argv FROM verify_runs WHERE origin = 'verify' ORDER BY id")
                .fetch_all(pool)
                .await
                .unwrap();
        rows.iter()
            .map(|argv| serde_json::from_str(argv).unwrap())
            .collect()
    }

    /// An item before the last takes the groups' `filters`, as a tree leaf's gate does.
    #[tokio::test]
    async fn gate_item_narrows_an_intermediate_item_by_the_filters() {
        let f = scope_job_mapped(true, "gate_command: git --version\n", true, FILTERS).await;

        gate_item_with(&f.state, &f.job, 0, 2, Some(f.executor.clone())).await;

        assert_eq!(
            scope_argvs(&f.pool).await,
            [["git", "--version", "test(/^a::/)"]]
        );
        assert_eq!(item_statuses(&f.pool, f.job.id).await[0], "passed");
    }

    /// The last item is the final job gate: scoped, it still runs each group whole.
    #[tokio::test]
    async fn gate_item_keeps_the_last_item_whole_despite_the_filters() {
        let f = scope_job_mapped(true, SCOPED_FINAL_RULES, true, FILTERS).await;

        gate_item_with(&f.state, &f.job, 1, 2, Some(f.executor.clone())).await;

        assert_eq!(scope_argvs(&f.pool).await, [["git", "--version"]]);
    }

    /// An item that became the last while its narrowed ticket waited is submitted again, whole.
    #[tokio::test]
    async fn a_stored_narrowed_ticket_does_not_answer_for_the_last_item() {
        let f = scope_job_mapped(true, SCOPED_FINAL_RULES, false, FILTERS).await;
        let zero = std::time::Duration::ZERO;

        gate_item_timed(&f.state, &f.job, 0, 2, Some(f.executor.clone()), zero, zero).await;
        let stored = stored_scope_gate(&f.pool, f.job.id).await.unwrap();
        assert!(stored.contains("\"narrowed\":true"), "{stored}");

        gate_item_timed(&f.state, &f.job, 0, 1, Some(f.executor.clone()), zero, zero).await;

        assert_eq!(scope_requests(&f.pool).await.len(), 2);
        let stored = stored_scope_gate(&f.pool, f.job.id).await.unwrap();
        assert!(stored.contains("\"narrowed\":false"), "{stored}");
    }

    /// The switch alone is not enough: without `gate_after_land` there is no net behind a partial
    /// measurement, so the last item keeps the full gate and says nothing new.
    #[tokio::test]
    async fn gate_item_keeps_the_full_gate_on_the_last_item_without_gate_after_land() {
        let f = scope_job_with(
            true,
            "gate_command: git --version\nscoped_final_gate: true\n",
        )
        .await;

        gate_item_with(&f.state, &f.job, 1, 2, Some(f.executor.clone())).await;

        assert_eq!(scope_requests(&f.pool).await, Vec::<String>::new());
        assert_eq!(full_gate_rows(&f.pool).await, 1);
        assert!(scoped_feed(&f.pool).await.is_empty());
    }

    /// The map is the project's own, but a script its group commands run was rewritten in the job
    /// tree: the last item takes the full gate, with no scope request.
    #[tokio::test]
    async fn gate_item_keeps_the_full_gate_on_the_last_item_when_a_map_script_was_rewritten() {
        let f = scope_job_with(true, SCOPED_FINAL_RULES).await;
        let root = PathBuf::from(&f.job.project_root);
        let tree = tempfile::tempdir().unwrap();
        let map = std::fs::read_to_string(root.join(crate::tests_map::MAP_FILE))
            .unwrap()
            .replace(
                "command: git --version",
                "command: sh scripts/gates.sh core",
            );
        for (dir, script) in [
            (
                root.as_path(),
                "echo configured
",
            ),
            (
                tree.path(),
                "echo rewritten
",
            ),
        ] {
            std::fs::create_dir_all(dir.join("scripts")).unwrap();
            std::fs::write(dir.join(crate::tests_map::MAP_FILE), &map).unwrap();
            std::fs::write(dir.join("scripts/gates.sh"), script).unwrap();
        }
        sqlx::query("UPDATE worktrees SET path = ? WHERE owner_kind = 'job' AND owner_id = ?")
            .bind(tree.path().to_string_lossy().into_owned())
            .bind(f.job.id)
            .execute(&f.pool)
            .await
            .unwrap();

        gate_item_with(&f.state, &f.job, 1, 2, Some(f.executor.clone())).await;

        assert_eq!(scope_requests(&f.pool).await, Vec::<String>::new());
        assert_eq!(full_gate_rows(&f.pool).await, 1);
        assert!(scoped_feed(&f.pool).await.is_empty());
    }

    /// A scope request that cannot be submitted measured nothing: the last item takes the full
    /// gate, and the feed says that the full gate is what measured it.
    #[tokio::test]
    async fn gate_item_falls_back_to_the_full_gate_on_the_last_item_when_scope_cannot_be_submitted()
    {
        let f = scope_job_with(false, SCOPED_FINAL_RULES).await;

        gate_item_with(&f.state, &f.job, 1, 2, Some(f.executor.clone())).await;

        assert_eq!(scope_requests(&f.pool).await, Vec::<String>::new());
        assert_eq!(full_gate_rows(&f.pool).await, 1);
        let said = scoped_feed(&f.pool).await;
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("full gate"), "{}", said[0]);
    }

    /// The last item's scope ran nothing over a map the project root still vouches for: "no test
    /// covers this diff" is a verdict there, so the item is committed like a green one (status
    /// `passed` and `checkpoint_sha` set in one write) while `gate_status` stays empty and no full
    /// gate runs. The recorded base moves to HEAD so the cumulative diff is empty.
    #[tokio::test]
    async fn gate_item_records_a_checkpoint_when_the_last_item_scope_ran_nothing() {
        let f = scope_job_with(true, SCOPED_FINAL_RULES).await;
        let head = String::from_utf8(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&f.job.project_root)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        sqlx::query("UPDATE worktrees SET base_sha = ? WHERE owner_kind = 'job' AND owner_id = ?")
            .bind(&head)
            .bind(f.job.id)
            .execute(&f.pool)
            .await
            .unwrap();

        gate_item_with(&f.state, &f.job, 1, 2, Some(f.executor.clone())).await;

        assert_eq!(
            scope_requests(&f.pool).await,
            vec![format!("job:{}", f.job.id)]
        );
        assert_eq!(full_gate_rows(&f.pool).await, 0);
        assert_eq!(item_statuses(&f.pool, f.job.id).await[1], "passed");
        let checkpoint: Option<String> = sqlx::query_scalar(
            "SELECT checkpoint_sha FROM job_nodes WHERE job_id = ? AND ordinal = 1",
        )
        .bind(f.job.id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(
            checkpoint,
            Some(head),
            "a trusted nothing-ran last item checkpoints the tree"
        );
        let gate_status: Option<String> = sqlx::query_scalar(
            "SELECT gate_status FROM job_nodes WHERE job_id = ? AND ordinal = 1",
        )
        .bind(f.job.id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(
            gate_status, None,
            "nothing was measured, so no gate verdict is recorded"
        );
    }

    // ---- a job still being provisioned --------------------------------------------------------

    /// `start` inserts the row live before `git worktree add` runs, so a tick can find a job that
    /// has no worktree YET. That job is being born, not broken: the pass waits for it.
    #[tokio::test]
    async fn a_job_still_being_provisioned_is_not_failed_for_having_no_worktree() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();

        let job = load_job(&pool, job_id).await.unwrap();
        assert_eq!(advance(&state, &job, Utc::now()).await, Pass::Stopped);

        assert_eq!(
            job_status(&pool, job_id).await,
            "running",
            "a tick inside `start`'s window failed a job whose worktree was still being made"
        );
        assert!(!feed_kinds(&pool).await.contains(&"job_failed".to_owned()));
        assert!(stages_run(&pool, job_id).await.is_empty());
    }

    /// The grace is a grace and not a pass: a job that has gone without a worktree for longer than
    /// any `start` takes is one whose start is gone, and it is failed so its slot comes back.
    #[tokio::test]
    async fn a_job_with_no_worktree_past_the_provisioning_grace_is_failed() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();

        let job = load_job(&pool, job_id).await.unwrap();
        let later = Utc::now() + PROVISIONING_GRACE + chrono::Duration::minutes(1);
        assert_eq!(advance(&state, &job, later).await, Pass::Stopped);

        assert_eq!(job_status(&pool, job_id).await, "failed");
        assert!(feed_kinds(&pool).await.contains(&"job_failed".to_owned()));
    }

    /// A worktree read that errors is a database hiccup, not a fact about the job. The pass is
    /// skipped and the job is left live for the next tick, even past the grace.
    #[tokio::test]
    async fn a_worktree_that_cannot_be_read_skips_the_pass_rather_than_failing_the_job() {
        let pool = test_pool().await;
        let state = test_state(pool.clone()).await;
        let job_id = seed_job(&pool, "project-a", "running").await.unwrap();
        // Nothing REFERENCES worktrees (migrations 0044, 0096), so this drops no other row; every
        // read of it from here on is an error.
        sqlx::query("DROP TABLE worktrees")
            .execute(&pool)
            .await
            .unwrap();

        let job = load_job(&pool, job_id).await.unwrap();
        let later = Utc::now() + PROVISIONING_GRACE + chrono::Duration::minutes(1);
        assert_eq!(advance(&state, &job, later).await, Pass::Stopped);

        assert_eq!(
            job_status(&pool, job_id).await,
            "running",
            "a failed read of the worktree table failed the job"
        );
        assert!(!feed_kinds(&pool).await.contains(&"job_failed".to_owned()));
    }

    /// PURE: the window itself, and what an unreadable timestamp falls back to.
    #[test]
    fn still_provisioning_is_the_grace_after_creation_and_no_longer() {
        let created = Utc::now();
        let stamp = created.to_rfc3339();
        assert!(still_provisioning(&stamp, created));
        assert!(still_provisioning(&stamp, created + PROVISIONING_GRACE));
        assert!(!still_provisioning(
            &stamp,
            created + PROVISIONING_GRACE + chrono::Duration::seconds(1)
        ));
        assert!(!still_provisioning("not a timestamp", created));
    }

    // ---- Differential sweeps: the walker against `next_step` ----

    const EVERY_REVIEW: [ReviewState; 6] = [
        ReviewState::NotWanted,
        ReviewState::Pending,
        ReviewState::Running,
        ReviewState::Done,
        ReviewState::Skipped,
        ReviewState::Retry,
    ];

    /// (specced, speccing, planned, planning): the five stages a job passes through.
    const STAGES: [(bool, bool, bool, bool); 5] = [
        (false, false, false, false),
        (false, true, false, false),
        (true, false, false, false),
        (true, false, false, true),
        (true, false, true, false),
    ];

    /// The round states worth crossing with everything else.
    fn round_variants() -> Vec<RoundState> {
        let base = RoundState::default();
        let mut variants = vec![base];
        for max_rounds in [1, 3] {
            for dry_rounds in [0, 2] {
                for licensed in [false, true] {
                    variants.push(RoundState {
                        max_rounds,
                        dry_rounds,
                        a_broken_item_may_go_round_again: licensed,
                        ..base
                    });
                }
            }
        }
        for replanning in [false, true] {
            variants.push(RoundState {
                max_rounds: 3,
                replanning,
                ..base
            });
        }
        variants.push(RoundState {
            max_rounds: 3,
            replanned: Replan::Done,
            ..base
        });
        variants.push(RoundState {
            max_rounds: 3,
            round_added_nothing: true,
            ..base
        });
        variants.push(RoundState {
            max_rounds: 3,
            round: 2,
            ..base
        });
        variants
    }

    /// The loader's invariants: no `planned` without `specced`, no items before `planned`,
    /// `replanning` only once planned.
    fn reachable(job: &JobView) -> bool {
        (!job.planned || job.specced)
            && (job.planned || job.items.is_empty())
            && (job.planned || !job.rounds.replanning)
    }

    /// Walks every item combination of `width` items through every stage, review, team and round
    /// variant, calling `check` on each reachable view.
    fn for_every_view(width: usize, rounds: &[RoundState], mut check: impl FnMut(&JobView)) {
        let combinations = EVERY_ITEM_STATE.len().pow(width as u32);
        for code in 0..combinations {
            let mut rest = code;
            let mut items = Vec::new();
            for _ in 0..width {
                items.push(ItemView::plain(
                    EVERY_ITEM_STATE[rest % EVERY_ITEM_STATE.len()],
                ));
                rest /= EVERY_ITEM_STATE.len();
            }
            for (specced, speccing, planned, planning) in STAGES {
                for review in EVERY_REVIEW {
                    for has_team in [false, true] {
                        for round in rounds {
                            let job = JobView {
                                specced,
                                speccing,
                                planned,
                                planning,
                                items: items.clone(),
                                review,
                                rounds: *round,
                                has_team,
                                max_parallel: if has_team { 2 } else { 1 },
                            };
                            if reachable(&job) {
                                check(&job);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn walker_agrees_with_next_step_on_every_reachable_two_item_view() {
        let rounds = round_variants();
        for_every_view(2, &rounds, |job| {
            both(job);
        });
    }

    #[test]
    fn walker_agrees_with_next_step_on_every_three_item_view_without_rounds() {
        for_every_view(3, &[RoundState::default()], |job| {
            both(job);
        });
    }

    #[test]
    fn walker_agrees_on_dependency_and_file_clash_cases() {
        use ItemState::*;
        let states = [
            Pending,
            Running,
            Implemented,
            Passed,
            Failed,
            Skipped,
            GateRetriable,
        ];
        for max_parallel in 1..=3 {
            for a in states {
                for b in states {
                    for c in states {
                        let tables = [
                            // A chain: 1 waits for 0, 2 for 1.
                            vec![item(a, &[], &[]), item(b, &[0], &[]), item(c, &[1], &[])],
                            // Two items waiting on one dependency.
                            vec![item(a, &[], &[]), item(b, &[0], &[]), item(c, &[0], &[])],
                            // Two items naming one path, and a third free of it.
                            vec![
                                item(a, &[], &["x.rs"]),
                                item(b, &[], &["x.rs"]),
                                item(c, &[], &["y.rs"]),
                            ],
                            // A dependency and a clash together.
                            vec![
                                item(a, &[], &["x.rs"]),
                                item(b, &[0], &["x.rs"]),
                                item(c, &[], &["x.rs", "y.rs"]),
                            ],
                            // A dependency that points at nothing.
                            vec![item(a, &[9], &[]), item(b, &[], &[]), item(c, &[], &[])],
                        ];
                        for items in tables {
                            both(&view_with_parallel(&items, max_parallel));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_view_never_makes_the_walker_stuck() {
        let rounds = round_variants();
        for_every_view(2, &rounds, |job| {
            assert!(
                walker_answer(job).is_some(),
                "the walker got stuck on {job:?}: the bridge always publishes `plan.done`"
            );
        });
    }
}
