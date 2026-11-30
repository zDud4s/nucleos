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
    async fn run(&self, package: &str, task: &str, contract: &str) -> Result<String, AgentRunError>;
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
            assert!(!self.panics, "no agent run was expected, got one for {package}");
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
                .unwrap_or_else(|| Err(AgentRunError::Failed(format!("no reply scripted for {package}"))))
        }
    }
}
