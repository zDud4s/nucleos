//! The engine behind decision triage: a plan-only `shadow` run on the daemon's configured runner.
//!
//! Going through `create_run_inner` is what keeps triage inside the existing model routing, plan
//! limit and host capacity: nothing here picks a model or bypasses a cap. An engine that cannot
//! start (limit, capacity) or ends badly returns `Err`, and the worker then fails open. The run
//! only reads: its reply is parsed by [`super::decision_triage::parse_reply`] and stored as a
//! proposal; nothing here answers a decision.

use std::time::Duration;

use super::decision_triage::{EngineReply, Input, TriageEngine, prompt, triage_pending};
use crate::state::AppState;

/// Wall clock one triage run may take before the worker gives up on it (and fails open).
const RUN_LIMIT: Duration = Duration::from_secs(600);
/// Pause between two passes over the open decisions.
const TICK: Duration = Duration::from_secs(15);
/// Pause between two looks at a running triage run.
const POLL: Duration = Duration::from_secs(2);

/// The mode of the run: plan-only, no worktree, no edits.
const MODE: &str = "shadow";

/// Triage through the daemon's own run machinery.
pub struct RunEngine {
    state: AppState,
}

impl RunEngine {
    pub fn new(state: AppState) -> Self {
        Self { state }
    }
}

#[async_trait::async_trait]
impl TriageEngine for RunEngine {
    async fn triage(&self, input: &Input) -> Result<EngineReply, String> {
        let pool = &self.state.pool;
        let run_id = crate::execution::runs::create_run_inner(
            &self.state,
            prompt(input),
            None,
            None,
            MODE,
            false,
        )
        .await
        .map_err(|error| format!("could not start the triage run: {error:?}"))?;
        let id = run_id.to_string();
        loop {
            tokio::time::sleep(POLL).await;
            if super::relaunch::run_is_live(pool, &id)
                .await
                .map_err(|e| e.to_string())?
            {
                continue;
            }
            let run = crate::execution::runs::run_output::get_with_status(pool, run_id)
                .await
                .map_err(|e| e.to_string())?;
            let text = run
                .and_then(|(status, out)| {
                    super::auto_default::answer_of(&status, out.stdout.as_deref())
                })
                .ok_or_else(|| "the triage run said nothing usable".to_owned())?;
            return Ok(EngineReply {
                text,
                run_id: Some(id),
            });
        }
    }
}

/// The loop the daemon spawns: triages the open decisions nobody has triaged, every [`TICK`].
pub fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let pool = state.pool.clone();
        let engine = RunEngine::new(state);
        loop {
            tokio::time::sleep(TICK).await;
            if let Err(error) = triage_pending(&pool, &engine, RUN_LIMIT).await {
                tracing::warn!(%error, "decision triage pass failed");
            }
        }
    })
}
