//! The daemon's host for the answer check: the no-tools model call, the spec file and the shared
//! daily call budget. The wiring itself is `answered_in_spec`.

use std::sync::{LazyLock, Mutex};

use super::answer_check::{CallBudget, ClassifierRequest};
use super::answered_in_spec::AnswerHost;
use super::daemon::{no_tools_run_request, resolve_project, run_no_tools};
use super::model::Spec;
use super::scan::{ScanRoots, resolve_stored_path};
use crate::state::AppState;

/// One budget for the whole daemon: the daily cap is a cost cap, not a per-pass one.
static BUDGET: LazyLock<Mutex<CallBudget>> = LazyLock::new(|| Mutex::new(CallBudget::default()));

pub struct DaemonAnswerHost<'a> {
    state: &'a AppState,
}

impl<'a> DaemonAnswerHost<'a> {
    pub fn new(state: &'a AppState) -> Self {
        Self { state }
    }

    async fn roots(&self, spec: &Spec) -> Option<(ScanRoots, String)> {
        let project_id = spec.project_id.as_deref()?;
        let paths = resolve_project(self.state, project_id).await.ok()?;
        let roots = ScanRoots {
            project_root: Some(paths.project_root.clone().into()),
            state_dir: paths.state_dir,
        };
        Some((roots, paths.project_root))
    }
}

#[async_trait::async_trait]
impl AnswerHost for DaemonAnswerHost<'_> {
    async fn classify(&self, spec: &Spec, request: &ClassifierRequest) -> Result<String, String> {
        let (_, cwd) = self
            .roots(spec)
            .await
            .ok_or_else(|| "the spec's project has no recorded root".to_owned())?;
        let prompt = format!(
            "{}\n\nReply with one JSON object that satisfies this schema, and nothing else:\n{}",
            request.prompt, request.schema
        );
        let run = no_tools_run_request(&prompt, spec.project_id.as_deref(), Some(&cwd));
        run_no_tools(self.state, run).await.map(|(_, text)| text)
    }

    async fn spec_text(&self, spec: &Spec) -> Option<String> {
        let (roots, _) = self.roots(spec).await?;
        let path = resolve_stored_path(&roots, &spec.path)?;
        let bytes = tokio::fs::read(path).await.ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn budget(&self) -> &Mutex<CallBudget> {
        &BUDGET
    }
}
