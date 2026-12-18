//! The daemon side of the real push environment: fix runs, the VCS land request and the owner
//! decision. The CLI process is synchronous here (the engine runs on a blocking thread), so each
//! call blocks on the captured tokio handle.

use crate::daemon_client::{self, DaemonClient};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::runtime::Handle;

/// A fix run that has not finished in this long is given up on.
const FIX_RUN_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const POLL_EVERY: Duration = Duration::from_secs(10);
const LIVE: [&str; 5] = [
    "queued",
    "pending",
    "running",
    "awaiting_approval",
    "starting",
];

pub struct Daemon {
    handle: Handle,
    client: DaemonClient,
    token: String,
    project_root: String,
}

impl Daemon {
    pub fn new(handle: Handle, token: String, project_root: String) -> Self {
        let client = DaemonClient::new(daemon_client::daemon_url(), token.clone());
        Self {
            handle,
            client,
            token,
            project_root,
        }
    }

    /// The daemon's project id for this repository: the one whose root is the main checkout.
    fn project_id(&self) -> Result<String, String> {
        if let Ok(id) = std::env::var("NUCLEOS_PROJECT_ID")
            && !id.trim().is_empty()
        {
            return Ok(id);
        }
        let wanted = norm(&self.project_root);
        let projects = self.handle.block_on(self.client.list_projects())?;
        projects
            .into_iter()
            .find(|p| {
                p.project_root
                    .as_deref()
                    .is_some_and(|root| norm(root) == wanted)
            })
            .map(|p| p.project_id)
            .ok_or_else(|| format!("no daemon project has root {}", self.project_root))
    }

    /// Starts the fix agent and waits for it to end. Ok when the run finished; the caller reads
    /// the worktree to see what it did.
    pub fn run_fix(&self, prompt: &str) -> Result<(), String> {
        let project = self.project_id()?;
        let id = self
            .handle
            .block_on(self.client.create_run(&project, prompt))?;
        let started = Instant::now();
        loop {
            let run = self.handle.block_on(self.client.get_run(id))?;
            let status = run.get("status").and_then(|s| s.as_str()).unwrap_or("");
            if !LIVE.contains(&status) {
                return if status == "completed" || status == "succeeded" || status == "done" {
                    Ok(())
                } else {
                    Err(format!("fix run {id} ended as {status}"))
                };
            }
            if started.elapsed() > FIX_RUN_TIMEOUT {
                return Err(format!("fix run {id} did not finish in time"));
            }
            std::thread::sleep(POLL_EVERY);
        }
    }

    /// `POST /vcs/land` from the push worktree: the normal queue lands its branch into master.
    pub fn land(&self, worktree: &Path) -> Result<String, String> {
        let body = serde_json::json!({ "cwd": worktree.to_string_lossy() });
        let url = format!("{}/vcs/land", daemon_client::daemon_url());
        self.handle.block_on(async {
            let response = reqwest::Client::new()
                .post(url)
                .bearer_auth(&self.token)
                .json(&body)
                .send()
                .await
                .map_err(|error| error.to_string())?;
            let ok = response.status().is_success();
            let text = response.text().await.unwrap_or_default();
            if ok {
                Ok(text)
            } else {
                Err(format!("the queue refused: {text}"))
            }
        })
    }

    /// One owner decision (`decision_append`), single-line fields, filed against the worktree.
    pub fn decision(&self, worktree: &Path, title: &str, evidence: &str) -> Result<(), String> {
        let body = serde_json::json!({
            "op": "decision_append",
            "decision": title,
            "why": evidence,
            "consequence": "Nothing was pushed to origin/master.",
            "revisit": "Fix the cause, then run `nucleos-core --push` again.",
            "worktree": worktree.to_string_lossy(),
        });
        self.handle
            .block_on(self.client.context_call(&body))
            .map(|_| ())
    }
}

fn norm(path: &str) -> String {
    path.replace('\\', "/").trim_end_matches('/').to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::norm;

    #[test]
    fn roots_compare_across_slash_style_and_case() {
        assert_eq!(norm("C:\\Projects\\nucleos\\"), norm("c:/projects/nucleos"));
    }
}
