//! The seam between the area pipeline and the agents it asks for text: everything that runs an
//! agent goes through [`AgentText`], so the pipeline is testable without an `AppState`.

/// Why an agent run produced no text.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentRunError {
    /// The account limit: not started, ask again later. Not a failure.
    Deferred(String),
    /// The run failed or its reply was unusable.
    Failed(String),
}

#[async_trait::async_trait]
pub trait AgentText: Send + Sync {
    /// Runs the installed package agent whose `package_ref` starts with `package` (e.g. "researcher"),
    /// with `task` as its task and `contract` as the output shape; returns the agent's reply text.
    async fn run(&self, package: &str, task: &str, contract: &str)
    -> Result<String, AgentRunError>;
}

/// How long a run may take before the driver gives up on it.
const RUN_WAIT_SECS: u64 = 1800;
/// Pause between two looks at a run's status.
const POLL_SECS: u64 = 2;

/// The real driver: launches an installed package agent as a run and waits for its reply.
///
/// Every run uses `mode`, "shadow" by default: plan-only, no worktree and no edits, and its tool
/// policy is unrestricted, so the researcher can read the web and the reviewer needs nothing.
pub struct RunsAgentText {
    pub state: crate::state::AppState,
    pub mode: &'static str,
}

impl RunsAgentText {
    pub fn new(state: crate::state::AppState) -> Self {
        Self {
            state,
            mode: "shadow",
        }
    }
}

#[async_trait::async_trait]
impl AgentText for RunsAgentText {
    async fn run(
        &self,
        package: &str,
        task: &str,
        contract: &str,
    ) -> Result<String, AgentRunError> {
        use crate::agents::launch::{Pins, resolve_agent_launch};
        use crate::execution::job::node_launch;
        use crate::execution::runs::{CreateRunError, create_run_routed};

        let prefix = format!("{package}@");
        let agents = crate::agent::list(&self.state.pool).await.map_err(|e| {
            AgentRunError::Failed(format!("the agent catalogue cannot be read: {e}"))
        })?;
        // Several versions may be installed: the greatest `package_ref` string wins.
        let agent = agents
            .into_iter()
            .filter(|a| {
                a.package_ref
                    .as_deref()
                    .is_some_and(|r| r.starts_with(&prefix))
            })
            .max_by(|a, b| a.package_ref.cmp(&b.package_ref))
            .ok_or_else(|| AgentRunError::Failed(format!("no {package} agent installed")))?;
        let launch = resolve_agent_launch(
            &self.state,
            &agent,
            Pins::default(),
            task,
            "",
            Some(contract),
            None,
        )
        .await
        .map_err(|e| AgentRunError::Failed(e.to_string()))?;
        // The agent's pin, runners, tool policy and tools reach the run, not just its prompt.
        let tool_policy = launch.tool_policy;
        let builtin_tools = launch.builtin_tools.clone();
        let prompt = launch.prompt.clone();
        let route = node_launch(launch, None, "area")
            .map_err(|e| AgentRunError::Failed(e.reason().to_string()))?
            .route();
        let run_id = match create_run_routed(
            &self.state,
            prompt,
            None,
            None,
            self.mode,
            false,
            route,
            tool_policy,
            builtin_tools,
        )
        .await
        {
            Ok(id) => id,
            Err(CreateRunError::AccountLimit(message)) => {
                return Err(AgentRunError::Deferred(message));
            }
            Err(paused @ CreateRunError::Paused) => {
                return Err(AgentRunError::Deferred(paused.to_string()));
            }
            Err(other) => return Err(AgentRunError::Failed(other.to_string())),
        };

        wait_for_reply(&self.state, run_id).await
    }
}

/// Waits for a run to end and returns its reply text; a run that overstays `RUN_WAIT_SECS` is cancelled.
/// Shared by every driver that launches a run and needs its answer (the area pipeline and the exam).
pub(crate) async fn wait_for_reply(
    state: &crate::state::AppState,
    run_id: i64,
) -> Result<String, AgentRunError> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(RUN_WAIT_SECS);
    loop {
        let row = crate::execution::runs::run_output::get_with_status(&state.pool, run_id)
            .await
            .map_err(|e| AgentRunError::Failed(e.to_string()))?;
        let Some((status, output)) = row else {
            return Err(AgentRunError::Failed(format!("run {run_id} vanished")));
        };
        if !crate::execution::concurrency::LIVE_RUN_STATUSES.contains(&status.as_str()) {
            if status != "completed" {
                return Err(AgentRunError::Failed(format!(
                    "run {run_id} ended {status}"
                )));
            }
            return crate::execution::runner::extract_reply(&output.stdout.unwrap_or_default())
                .filter(|reply| !reply.trim().is_empty())
                .ok_or_else(|| AgentRunError::Failed(format!("run {run_id} left no reply")));
        }
        if std::time::Instant::now() >= deadline {
            // Best effort: a run left live would keep its concurrency slot.
            if !crate::execution::runs::finalize_termination(state, run_id, "cancelled").await {
                tracing::warn!(run_id, "could not cancel the timed-out area run");
            }
            return Err(AgentRunError::Failed(format!("run {run_id} timed out")));
        }
        tokio::time::sleep(std::time::Duration::from_secs(POLL_SECS)).await;
    }
}

#[cfg(test)]
#[allow(dead_code)]
pub mod fake {
    use std::collections::{HashMap, VecDeque};
    use std::sync::Mutex;

    use super::{AgentRunError, AgentText};

    /// A scripted driver: replies are queued PER PACKAGE, one is consumed per run, and every run
    /// is logged as (package, task, contract).
    #[derive(Default)]
    pub struct FakeAgentText {
        replies: Mutex<HashMap<String, VecDeque<Result<String, AgentRunError>>>>,
        pub calls: Mutex<Vec<(String, String, String)>>,
        panics: bool,
    }

    impl FakeAgentText {
        pub fn new() -> Self {
            Self::default()
        }

        /// A driver that must never be called: a run panics.
        pub fn panicking() -> Self {
            Self {
                panics: true,
                ..Self::default()
            }
        }

        /// Queues a reply text for `package`.
        pub fn reply(self, package: &str, text: &str) -> Self {
            self.push(package, Ok(text.to_owned()))
        }

        /// Queues an error for `package`.
        pub fn error(self, package: &str, error: AgentRunError) -> Self {
            self.push(package, Err(error))
        }

        fn push(self, package: &str, item: Result<String, AgentRunError>) -> Self {
            self.replies
                .lock()
                .unwrap()
                .entry(package.to_owned())
                .or_default()
                .push_back(item);
            self
        }
    }

    #[async_trait::async_trait]
    impl AgentText for FakeAgentText {
        async fn run(
            &self,
            package: &str,
            task: &str,
            contract: &str,
        ) -> Result<String, AgentRunError> {
            assert!(
                !self.panics,
                "no agent run was expected, got one for {package}"
            );
            self.calls.lock().unwrap().push((
                package.to_owned(),
                task.to_owned(),
                contract.to_owned(),
            ));
            self.replies
                .lock()
                .unwrap()
                .get_mut(package)
                .and_then(VecDeque::pop_front)
                .unwrap_or_else(|| {
                    Err(AgentRunError::Failed(format!(
                        "no reply scripted for {package}"
                    )))
                })
        }
    }
}
