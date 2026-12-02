//! The daemon's triage worker: one loop that moves the open backlog into `triage` now and then and
//! runs the batched per-spec cycle of `triage`, one no-tools model call per spec.

use std::time::Duration;

use super::daemon::{no_tools_run_request, resolve_project, run_no_tools};
use super::model::Spec;
use super::scan::{ScanRoots, resolve_stored_path};
use super::triage::{self, TriageHost};
use crate::state::AppState;

/// How often the worker looks for questions in triage.
const TICK: Duration = Duration::from_secs(60);
/// Every this many ticks the open backlog is also moved into triage (10 minutes).
const BACKLOG_EVERY_TICKS: u64 = 10;

struct DaemonTriageHost<'a> {
    state: &'a AppState,
}

impl DaemonTriageHost<'_> {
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
impl TriageHost for DaemonTriageHost<'_> {
    async fn spec_text(&self, spec: &Spec) -> Option<String> {
        let (roots, _) = self.roots(spec).await?;
        let path = resolve_stored_path(&roots, &spec.path)?;
        let bytes = tokio::fs::read(path).await.ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn project_notes(&self, spec: &Spec) -> String {
        let Some((roots, _)) = self.roots(spec).await else {
            return String::new();
        };
        let Some(dir) = roots.state_dir else {
            return String::new();
        };
        let mut out = String::new();
        for name in ["decisions.md", "memory.md"] {
            if let Ok(text) = tokio::fs::read_to_string(dir.join(name)).await {
                out.push_str(&format!("### {name}\n{text}\n"));
            }
        }
        out
    }

    async fn run(&self, spec: &Spec, prompt: String) -> Result<(String, String), String> {
        let (_, cwd) = self
            .roots(spec)
            .await
            .ok_or_else(|| "the spec's project has no recorded root".to_owned())?;
        let request = no_tools_run_request(&prompt, spec.project_id.as_deref(), Some(&cwd));
        run_no_tools(self.state, request).await
    }
}

/// One pass of the worker; `with_backlog` also moves the open backlog into triage first.
pub async fn tick(state: &AppState, with_backlog: bool) {
    if with_backlog {
        match triage::enqueue_backlog(&state.pool, triage::MAX_SPECS_PER_CYCLE).await {
            Ok(0) => {}
            Ok(moved) => tracing::info!(moved, "open questions moved to triage"),
            Err(error) => tracing::warn!(%error, "triage backlog enqueue failed"),
        }
    }
    let host = DaemonTriageHost { state };
    match triage::run_cycle(
        &state.pool,
        &host,
        chrono::Utc::now(),
        triage::MAX_SPECS_PER_CYCLE,
    )
    .await
    {
        Ok(report) => {
            if report.specs > 0 {
                tracing::info!(
                    specs = report.specs,
                    answered = report.answered,
                    duplicates = report.duplicates,
                    asked = report.asked,
                    failed = report.failed_attempts,
                    "triage cycle ran"
                );
            }
            if !report.reopened_specs.is_empty() {
                super::relaunch_answered(state.clone());
            }
        }
        Err(error) => tracing::warn!(%error, "triage cycle failed"),
    }
}

/// The single triage worker. It never overlaps itself: a cycle ends before the next tick is taken.
pub async fn run_triage_loop(state: AppState) {
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + TICK, TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut count: u64 = 0;
    loop {
        ticker.tick().await;
        tick(&state, count.is_multiple_of(BACKLOG_EVERY_TICKS)).await;
        count += 1;
    }
}
