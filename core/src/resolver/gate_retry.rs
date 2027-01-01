//! The resolver's one retry of a gate that failed on a finished resolution.
//!
//! A conflict resolution whose run `completed` with a committed merge but a `failed` gate must not be
//! refused for good (`land_finished`) when the red was not about the conflict at
//! all (a flaky test, a badly formatted file elsewhere). So the gate is run
//! ONCE more on the resolution's worktree at the head the first one measured; only a second red is a
//! refusal.
//!
//! **The gate is slow, the tick is not.** The re-run is spawned and the tick moves on (`Retry::Pending`);
//! the next tick reads what it recorded. **The guard is durable once the re-run has finished**, keyed
//! like the resolver's refusal set by (request, head): the finished re-run is marked in the backoff
//! store (kind `resolver`, key `<request>/<head>`), so a head is retried at most once, restarts
//! included; a new head (the agent resumed and committed again) gets its own. A re-run that a restart
//! cut short is not marked and runs again. After a restart the mark answers `Retry::Unrun`, so the
//! refusal says the retry could not run; the announcement itself stays deduplicated durably
//! (`announce_once`), so nobody is told twice.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::backoff_store::{self, KIND_RESOLVER};
use crate::gate::GateOutcome;

/// What the retry needs to measure the resolution again.
#[derive(Clone)]
pub(super) struct GateRequest {
    pub pool: sqlx::SqlitePool,
    pub project_id: String,
    pub run_id: i64,
    pub worktree: std::path::PathBuf,
}

/// Runs the project's gate for a `GateRequest`. A seam so tests do not run a real gate.
pub(super) type GateRunner =
    Arc<dyn Fn(GateRequest) -> Pin<Box<dyn Future<Output = GateOutcome> + Send>> + Send + Sync>;

/// The project's configured gate, scoped to the merge's diff when the worktree is a merge (see
/// `merge_scope`), otherwise in full, run on the resolution's worktree and recorded as a
/// `verify_runs` row of the run, like the gate the run itself ended with.
pub(super) fn project_gate() -> GateRunner {
    Arc::new(|request| Box::pin(run_project_gate(request)))
}

async fn run_project_gate(request: GateRequest) -> GateOutcome {
    let rules = match crate::project::rules::autopilot(&request.project_id) {
        Ok(rules) => rules,
        Err(error) => {
            return GateOutcome::Errored {
                reason: format!("gate configuration is unreadable: {error}"),
            };
        }
    };
    let Some(command) = rules.gate_command else {
        return GateOutcome::Errored {
            reason: "the project has no gate command configured".to_owned(),
        };
    };
    let repo = match crate::execution::vcs::resolve_repo(&request.pool, &request.project_id).await {
        Ok(repo) => repo,
        Err(error) => {
            return GateOutcome::Errored {
                reason: format!("could not resolve the repository: {error:?}"),
            };
        }
    };
    let project_root = std::path::PathBuf::from(repo.root());
    // A merge is gated over what it changed (`merge_scope`); a parent's checkout keeps the full gate.
    let command = super::merge_scope::command_for(&request.worktree, &project_root, &command).await;
    // `resolver.gate_mode` "changed-sources" (the default): a merge that changed no sources is not
    // gated, and the gate of one that did leaves clippy out. Other values gate as always.
    let command = if super::merge_scope::changed_sources_mode(rules.resolver_gate_mode.as_deref()) {
        if super::merge_scope::merge_is_docs_only(&request.worktree).await == Some(true) {
            return GateOutcome::Passed;
        }
        super::merge_scope::without_clippy(&command)
    } else {
        command
    };
    crate::verify::runs::timed_gate(
        Some(&request.pool),
        crate::verify::runs::GateContext {
            project_id: Some(&request.project_id),
            origin: crate::verify::runs::ORIGIN_RUN,
            origin_id: Some(request.run_id),
            ordinal: None,
        },
        &request.worktree,
        &project_root,
        &command,
        crate::state::DEFAULT_GATE_TIMEOUT,
    )
    .await
}

/// Where the retry of one (request, head) stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Retry {
    /// Still running: look again next tick.
    Pending,
    Passed,
    /// Red again; carries what failed.
    Failed(String),
    /// The re-run could not measure anything; carries why.
    Unrun(String),
}

enum Slot {
    Running(tokio::task::JoinHandle<GateOutcome>),
    Done(Retry),
}

/// What the resolver remembers between ticks: the (request, head) pairs it refused (also stored, so
/// they outlive a restart), and the in-flight retry of each failed gate (empty after a restart).
#[derive(Default)]
pub(super) struct Refusals {
    refused: super::refusal_store::RefusalCache,
    retries: HashMap<(i64, String), Slot>,
    /// The gate-only retries of resolutions whose gate hit an infrastructure error.
    pub(super) infra: super::gate_infra::InfraRetries,
    /// The unexcused gate runs that an excused resolution needs before it lands.
    pub(super) confirms: super::excused_land::Confirms,
}

impl Refusals {
    /// Records the pair as refused (durably, see `refusal_store`) and says whether it was new.
    pub(super) async fn insert(&mut self, pool: &sqlx::SqlitePool, key: (i64, String)) -> bool {
        super::refusal_store::mark_refused(pool, &mut self.refused, key.0, &key.1).await
    }

    /// Whether the pair was refused, by this process or one before the last restart.
    pub(super) async fn contains(&mut self, pool: &sqlx::SqlitePool, key: &(i64, String)) -> bool {
        super::refusal_store::is_refused(pool, &mut self.refused, key.0, &key.1).await
    }

    /// Aborts every gate still running for a request that is not pending a land (settled, resolved,
    /// released or superseded): the abort drops the gate, which kills its process tree. Finished
    /// verdicts are kept. A read error aborts nothing.
    pub(super) async fn abort_unwanted(&mut self, pool: &sqlx::SqlitePool) {
        let pending: Vec<i64> = match sqlx::query_scalar(
            "SELECT c.id FROM vcs_requests AS c
              WHERE c.status = 'escalated' AND c.settled_at IS NULL AND c.resolved_by IS NULL
                AND c.resolution_run_id IS NOT NULL
                AND NOT EXISTS (SELECT 1 FROM vcs_requests s
                                 WHERE s.project_id = c.project_id AND s.args = c.args
                                   AND s.status = 'succeeded' AND s.id > c.id)",
        )
        .fetch_all(pool)
        .await
        {
            Ok(pending) => pending,
            Err(error) => {
                tracing::warn!(%error, "could not read which resolutions are pending");
                return;
            }
        };
        self.retries.retain(|key, slot| match slot {
            Slot::Running(running) if !pending.contains(&key.0) => {
                running.abort();
                false
            }
            _ => true,
        });
        self.infra.abort_unwanted(&pending);
        self.confirms.abort_unwanted(&pending);
    }

    /// Starts the one re-run of the gate for `key` the first time it is asked, and reports on it
    /// afterwards. Never starts a second one for the same key, whatever the first said.
    pub(super) async fn retry_gate(
        &mut self,
        key: (i64, String),
        request: GateRequest,
        runner: &GateRunner,
    ) -> Retry {
        let slot = match self.retries.remove(&key) {
            None => {
                // A retry that finished before a restart is remembered in the backoff store: the
                // head is not measured a third time.
                if retried_before(&request.pool, &key).await {
                    return Retry::Unrun(
                        "the gate was already re-run on this head before a restart".to_owned(),
                    );
                }
                // `judged`: a red that every parent already has is not the resolution's.
                let running = tokio::spawn(super::parent_red::judged_recorded(
                    runner.clone(),
                    request,
                    self.infra.excused.clone(),
                ));
                self.retries.insert(key, Slot::Running(running));
                return Retry::Pending;
            }
            Some(slot) => slot,
        };
        let verdict = match slot {
            Slot::Done(verdict) => verdict,
            Slot::Running(running) if !running.is_finished() => {
                self.retries.insert(key, Slot::Running(running));
                return Retry::Pending;
            }
            Slot::Running(running) => {
                let verdict = match running.await {
                    Ok(GateOutcome::Passed) => Retry::Passed,
                    Ok(GateOutcome::Failed { exit_code, output }) => {
                        Retry::Failed(format!("exit {exit_code}: {}", excerpt(&output)))
                    }
                    Ok(GateOutcome::Errored { reason }) => Retry::Unrun(clip(&reason)),
                    Err(error) => Retry::Unrun(format!("the retry task died: {error}")),
                };
                note_retried(&request.pool, &key).await;
                verdict
            }
        };
        self.retries.insert(key, Slot::Done(verdict.clone()));
        verdict
    }
}

/// How many times one conflict's resolution may be redone because its gate `errored`, on top of
/// `MAX_RESOLUTION_ATTEMPTS`. An errored gate is infrastructure, so such a release gives its attempt
/// back; this bounds that, so a gate that errors for ever cannot redo the agent's work for ever.
pub(super) const MAX_ERRORED_RELEASES: u32 = 3;

fn errored_key(request_id: i64) -> String {
    format!("errored-release/{request_id}")
}

/// How many errored-gate releases the request has had. A store error reads as "none yet".
pub(super) async fn errored_releases(pool: &sqlx::SqlitePool, request_id: i64) -> u32 {
    match backoff_store::get(pool, KIND_RESOLVER, &errored_key(request_id)).await {
        Ok(state) => state.map_or(0, |state| state.attempts),
        Err(error) => {
            tracing::warn!(%error, request_id, "could not read an errored-release count");
            0
        }
    }
}

/// Counts one more errored-gate release for the request, durably.
pub(super) async fn note_errored_release(pool: &sqlx::SqlitePool, request_id: i64) {
    let next = errored_releases(pool, request_id).await.saturating_add(1);
    if let Err(error) = backoff_store::record_failure(
        pool,
        KIND_RESOLVER,
        &errored_key(request_id),
        next,
        chrono::Utc::now(),
    )
    .await
    {
        tracing::warn!(%error, request_id, "could not record an errored-release count");
    }
}

/// An errored-gate resolution: request id, gate output, open worktree path and its base commit.
pub(super) type ErroredRow = (i64, Option<String>, Option<String>, Option<String>);

/// Splits the errored-gate resolutions into the request ids that stay attached to their run (kept)
/// and those released with their attempt given back (errored).
pub(super) async fn split_errored(
    pool: &sqlx::SqlitePool,
    errored_rows: Vec<ErroredRow>,
) -> (Vec<i64>, Vec<i64>) {
    let mut kept = Vec::new();
    let mut errored = Vec::new();
    for (id, output, path, base_sha) in errored_rows {
        let gateable = match &path {
            Some(path) => super::finished::finished_merge_head(
                std::path::Path::new(path),
                base_sha.as_deref(),
            )
            .await
            .is_some(),
            None => false,
        };
        // An infrastructure error (the machine was busy, not the merge wrong) is never released
        // either way (`gate_infra`).
        if gateable
            || super::gate_infra::is_infra_reason(output.as_deref())
            || errored_releases(pool, id).await >= MAX_ERRORED_RELEASES
        {
            kept.push(id);
        } else {
            errored.push(id);
        }
    }
    (kept, errored)
}

/// The backoff-store key of one (request, head): `<request_id>/<head>` (kind `resolver`).
fn retry_key(key: &(i64, String)) -> String {
    format!("{}/{}", key.0, key.1)
}

/// Whether the one re-run of this (request, head) already finished, before this process. A store
/// error is logged and reads as "no": a lost mark only costs one more re-run.
async fn retried_before(pool: &sqlx::SqlitePool, key: &(i64, String)) -> bool {
    match backoff_store::get(pool, KIND_RESOLVER, &retry_key(key)).await {
        Ok(state) => state.is_some(),
        Err(error) => {
            tracing::warn!(%error, request = key.0, "could not read a resolver retry mark");
            false
        }
    }
}

/// Marks the re-run of this (request, head) as finished: one attempt, durable. There is no delay to
/// wait out, so the allowed-at instant is the moment of the mark.
async fn note_retried(pool: &sqlx::SqlitePool, key: &(i64, String)) {
    if let Err(error) =
        backoff_store::record_failure(pool, KIND_RESOLVER, &retry_key(key), 1, chrono::Utc::now())
            .await
    {
        tracing::warn!(%error, request = key.0, "could not record a resolver retry mark");
    }
}

/// Longest excerpt of a gate's output put in an announcement.
const EXCERPT_CHARS: usize = 200;

fn clip(text: &str) -> String {
    let text = text.trim();
    if text.chars().count() <= EXCERPT_CHARS {
        return text.to_owned();
    }
    let kept: String = text.chars().take(EXCERPT_CHARS).collect();
    format!("{kept}...")
}

/// What failed in a gate's output, short: up to three lines that name a failure (`test x ... FAILED`,
/// `FAILED x`, `--- FAIL: x`), otherwise the last line there is, which is where a formatter or a
/// linter says which check it was.
pub(super) fn excerpt(output: &str) -> String {
    let lines = || {
        output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
    };
    let failing: Vec<&str> = lines()
        .filter(|line| {
            (line.starts_with("test ") && line.ends_with("FAILED"))
                || line.starts_with("FAILED ")
                || line.starts_with("--- FAIL")
        })
        .take(3)
        .collect();
    if !failing.is_empty() {
        return clip(&failing.join("; "));
    }
    lines()
        .next_back()
        .map_or_else(|| "no output".to_owned(), clip)
}

/// The announcement for a resolution whose gate was not green. `first_output` is the output the
/// run stored for its own gate; `retry` is what the re-run said, `None` when none was made (a gate
/// that was neither red nor errored has no retry).
pub(super) fn refusal(
    project: &str,
    branch: &str,
    head: &str,
    gate: &str,
    first_output: Option<&str>,
    retry: Option<&Retry>,
) -> String {
    let first = first_output.map_or_else(|| "no output stored".to_owned(), excerpt);
    match retry {
        Some(Retry::Failed(again)) => format!(
            "{project}'s conflict resolution on {branch} at {head} was resolved and committed by \
             the resolver, but its gate failed twice (first: {first}; retry: {again}); it was not \
             handed to the queue and needs a person"
        ),
        Some(Retry::Unrun(why)) => format!(
            "{project}'s conflict resolution on {branch} at {head} was resolved and committed by \
             the resolver, but its gate {gate} ({first}) and the retry could not run ({why}); it \
             was not handed to the queue and needs a person"
        ),
        _ => format!(
            "{project}'s conflict resolution on {branch} at {head} is merged but its run's gate \
             {gate} ({first}); it was not handed to the queue and needs a person"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(pool: &sqlx::SqlitePool) -> GateRequest {
        GateRequest {
            pool: pool.clone(),
            project_id: "p".to_owned(),
            run_id: 1,
            worktree: std::path::PathBuf::from("."),
        }
    }

    fn red_runner() -> GateRunner {
        Arc::new(|_| {
            Box::pin(async {
                GateOutcome::Failed {
                    exit_code: 1,
                    output: "test t ... FAILED".to_owned(),
                }
            })
        })
    }

    /// A handle on the same database file, as the daemon has after a restart.
    async fn reopen(pool: &sqlx::SqlitePool) -> sqlx::SqlitePool {
        let file: String =
            sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'")
                .fetch_one(pool)
                .await
                .unwrap();
        sqlx::SqlitePool::connect(&format!("sqlite://{file}"))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_finished_retry_is_not_run_again_after_a_restart() {
        let pool = crate::testdb::fresh_shared_pool().await;
        let key = (7_i64, "abcd1234".to_owned());
        let runner = red_runner();
        let mut first = Refusals::default();
        assert_eq!(
            first.retry_gate(key.clone(), request(&pool), &runner).await,
            Retry::Pending
        );
        let verdict = loop {
            match first.retry_gate(key.clone(), request(&pool), &runner).await {
                Retry::Pending => tokio::task::yield_now().await,
                done => break done,
            }
        };
        assert!(matches!(verdict, Retry::Failed(_)), "{verdict:?}");

        // A new process: empty memory, same database.
        let reopened = reopen(&pool).await;
        let mut second = Refusals::default();
        let after = second.retry_gate(key, request(&reopened), &runner).await;
        assert!(matches!(after, Retry::Unrun(_)), "{after:?}");
    }

    #[tokio::test]
    async fn a_new_head_or_an_unfinished_retry_still_runs_after_a_restart() {
        let pool = crate::testdb::fresh_shared_pool().await;
        let runner = red_runner();
        note_retried(&pool, &(7, "abcd1234".to_owned())).await;
        let reopened = reopen(&pool).await;
        assert!(retried_before(&reopened, &(7, "abcd1234".to_owned())).await);
        let mut refusals = Refusals::default();
        let other = (7_i64, "ffff0000".to_owned());
        assert_eq!(
            refusals
                .retry_gate(other, request(&reopened), &runner)
                .await,
            Retry::Pending
        );
    }

    #[tokio::test]
    async fn a_retry_of_a_request_no_longer_pending_is_aborted() {
        let pool = crate::testdb::fresh_shared_pool().await;
        let (alive, mut dropped) = tokio::sync::mpsc::channel::<()>(1);
        let runner: GateRunner = Arc::new(move |_| {
            let alive = alive.clone();
            Box::pin(async move {
                let _alive = alive;
                std::future::pending::<GateOutcome>().await
            })
        });
        let mut refusals = Refusals::default();
        let key = (7_i64, "abcd1234".to_owned());
        refusals.retry_gate(key, request(&pool), &runner).await;
        drop(runner);
        // No `vcs_requests` row 7 is pending.
        refusals.abort_unwanted(&pool).await;
        let ended = tokio::time::timeout(std::time::Duration::from_secs(30), dropped.recv())
            .await
            .expect("the gate outlived its request");
        assert!(ended.is_none());
    }

    #[test]
    fn the_excerpt_names_the_failing_tests() {
        let output = "running 3 tests\ntest a::ok ... ok\ntest a::flaky ... FAILED\n\
                      test b::bad ... FAILED\n\nfailures:\n";
        assert_eq!(
            excerpt(output),
            "test a::flaky ... FAILED; test b::bad ... FAILED"
        );
    }

    #[test]
    fn the_excerpt_falls_back_to_the_last_line_and_is_bounded() {
        assert_eq!(excerpt("checking\nDiff in src/x.rs\n"), "Diff in src/x.rs");
        assert_eq!(excerpt("  \n"), "no output");
        assert!(excerpt(&"x".repeat(1000)).chars().count() <= EXCERPT_CHARS + 3);
    }

    #[test]
    fn the_refusal_says_the_merge_was_committed_and_how_often_the_gate_failed() {
        let twice = refusal(
            "p",
            "b",
            "abcd1234",
            "failed",
            Some("test t ... FAILED"),
            Some(&Retry::Failed("exit 1: test t ... FAILED".into())),
        );
        assert!(twice.contains("resolved and committed"), "{twice}");
        assert!(twice.contains("failed twice"), "{twice}");
        assert!(twice.contains("test t ... FAILED"), "{twice}");
        let unrun = refusal(
            "p",
            "b",
            "abcd1234",
            "failed",
            None,
            Some(&Retry::Unrun("no gate".into())),
        );
        assert!(unrun.contains("retry could not run (no gate)"), "{unrun}");
    }
}
