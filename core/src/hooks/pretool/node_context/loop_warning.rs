//! The live warning: a tree node's run that loops is told so, in the context line of the
//! PreToolUse answer. It mirrors the devtime rules that need nothing but the calls the hook
//! already sees:
//!
//! - **D1 THRASH**: the same (path, offset) `Read` `READ_REPEATS` times with no edit of the path
//!   in between.
//! - **D3 SEARCH FLAIL**: `SEARCH_STREAK` `Grep`/`Glob` calls in a row with no `Read` or edit
//!   between them.
//! - **D7**: the same shell command run `COMMAND_REPEATS` times with no edit in between.
//! - **D8 WAITING BY HAND**: `SLEEP_REPEATS` `sleep` commands, or a command run `COMMAND_REPEATS`
//!   times with a `sleep` between the runs (a poll chain).
//!
//! The warning never denies and never changes the decision. It is shadow first: the switch is the
//! `devtime_action_state` row `(inject, CTX)`, a pair of `cfg.actions.pairs`: no row or `shadow`
//! records what would have been said in `devtime_shadow` and adds nothing; `live` records it too
//! and adds the advisory; `off` does neither. Everything here fails open.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

use serde_json::Value;

use crate::state::AppState;

/// The `devtime_action_state` pair that switches the warning.
const ACTION: &str = "inject";
const RULE: &str = "CTX";
/// The `devtime_shadow.template_id` of a warning row.
const TEMPLATE_ID: &str = "inject.ctx.v1";
const READ_REPEATS: u32 = 3;
const COMMAND_REPEATS: u32 = 3;
const SEARCH_STREAK: u32 = 4;
const SLEEP_REPEATS: u32 = 3;
const TARGET_CHARS: usize = 120;
/// A hard bound on the runs tracked at once; the map is dropped whole past it.
const MAX_RUNS: usize = 256;

/// One loop the hook noticed.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Loop {
    /// The devtime rule it mirrors: `D1`, `D3`, `D7` or `D8`.
    pub rule: &'static str,
    pub target: String,
    pub count: u32,
}

impl Loop {
    fn advisory(&self) -> String {
        match self.rule {
            "D3" => {
                return format!(
                    "You are going in circles: {} searches in a row with no file read. Read the \
                     files the searches found, or ask for what is missing with \
                     `contract_request`, instead of searching again.",
                    self.count
                );
            }
            "D8" => {
                return format!(
                    "You are waiting by hand: `{}` ({} times). Do not sleep and poll; run the \
                     check once, or ask for what is missing with `contract_request`.",
                    self.target, self.count
                );
            }
            _ => {}
        }
        let what = if self.rule == "D1" {
            "re-reading"
        } else {
            "re-running"
        };
        format!(
            "You are going in circles: {what} `{}` ({} times) with nothing changed in between. \
             Narrow the task to what you can finish with what you already have, or close the node \
             with Outcome `contract_request` naming what is missing, instead of repeating the \
             call.",
            self.target, self.count
        )
    }
}

#[derive(Default)]
struct RunLoop {
    reads: HashMap<(String, i64), u32>,
    commands: HashMap<String, u32>,
    /// Consecutive searches with no read or edit since.
    searches: u32,
    sleeps: u32,
    last_command: Option<String>,
    /// Commands with a `sleep` between two of their runs.
    polled: HashSet<String>,
    /// Targets already reported, so a loop is said once, not on every further call.
    told: HashSet<String>,
}

impl RunLoop {
    /// Counts one call; `Some` the moment a pattern reaches its threshold.
    fn observe(&mut self, tool: &str, input: &Value) -> Option<Loop> {
        if matches!(tool, "Grep" | "Glob") {
            let count = bump(&mut self.searches);
            return self.first_time("D3", "search".to_owned(), count, SEARCH_STREAK);
        }
        if !matches!(tool, "Bash" | "PowerShell") {
            self.searches = 0;
        }
        match tool {
            "Read" => {
                let path = input.get("file_path")?.as_str()?.replace('\\', "/");
                let offset = input.get("offset").and_then(Value::as_i64).unwrap_or(0);
                let count = bump(self.reads.entry((path.clone(), offset)).or_default());
                self.first_time("D1", path, count, READ_REPEATS)
            }
            "Bash" | "PowerShell" => {
                let command = input.get("command")?.as_str()?.trim().to_owned();
                if command.is_empty() {
                    return None;
                }
                if command.starts_with("sleep") {
                    if let Some(last) = &self.last_command {
                        self.polled.insert(last.clone());
                    }
                    let count = bump(&mut self.sleeps);
                    return self.first_time("D8", "sleep".to_owned(), count, SLEEP_REPEATS);
                }
                self.last_command = Some(command.clone());
                let count = bump(self.commands.entry(command.clone()).or_default());
                let rule = if self.polled.contains(&command) {
                    "D8"
                } else {
                    "D7"
                };
                self.first_time(rule, command, count, COMMAND_REPEATS)
            }
            "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
                if let Some(path) = ["file_path", "notebook_path"]
                    .iter()
                    .find_map(|key| input.get(*key)?.as_str())
                {
                    let path = path.replace('\\', "/");
                    self.reads.retain(|(read, _), _| *read != path);
                }
                self.commands.clear();
                self.polled.clear();
                self.last_command = None;
                None
            }
            _ => None,
        }
    }

    fn first_time(
        &mut self,
        rule: &'static str,
        target: String,
        count: u32,
        at: u32,
    ) -> Option<Loop> {
        if count < at || !self.told.insert(format!("{rule}:{target}")) {
            return None;
        }
        Some(Loop {
            rule,
            target: target.chars().take(TARGET_CHARS).collect(),
            count,
        })
    }
}

fn bump(count: &mut u32) -> u32 {
    *count = count.saturating_add(1);
    *count
}

type Key = (usize, i64);

/// The entry keeps a clone of its pool, so the address its key is made of is never handed to
/// another pool while the entry exists.
static RUNS: LazyLock<Mutex<HashMap<Key, (sqlx::SqlitePool, RunLoop)>>> =
    LazyLock::new(Mutex::default);

fn observe_call(state: &AppState, run_id: i64, tool: &str, input: &Value) -> Option<Loop> {
    // `options()` lives inside the pool's shared allocation: every clone names it alike, and two
    // pools (the tests) never share a run id.
    let key = (std::ptr::from_ref(state.pool.options()) as usize, run_id);
    let mut runs = RUNS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if runs.len() >= MAX_RUNS && !runs.contains_key(&key) {
        runs.clear();
    }
    runs.entry(key)
        .or_insert_with(|| (state.pool.clone(), RunLoop::default()))
        .1
        .observe(tool, input)
}

/// What the warning does for this run: the switch of `(inject, CTX)`. A read error is `shadow`,
/// the side that changes nothing the run sees.
async fn mode(state: &AppState) -> Option<String> {
    match crate::devtime::store::get_action_state(&state.pool, ACTION, RULE).await {
        Ok(Some(row)) if row.mode == "off" => None,
        Ok(Some(row)) => Some(row.mode),
        Ok(None) => Some("shadow".to_owned()),
        Err(error) => {
            tracing::warn!(%error, "pretooluse-decision: could not read the context warning's mode");
            Some("shadow".to_owned())
        }
    }
}

/// The advisory for this call, when the run behind a tree node has just looped and the warning is
/// live. It always writes the `devtime_shadow` row; in shadow it returns `None`.
pub(super) async fn loop_advisory(
    state: &AppState,
    run_id: i64,
    tool: &str,
    input: &Value,
) -> Option<String> {
    let in_flight = super::super::run_cache::in_flight(state, run_id);
    let facts = super::super::run_cache::run_facts(state, run_id, in_flight)
        .await
        .ok()??;
    facts.node.as_ref()?;
    let found = observe_call(state, run_id, tool, input)?;
    let mode = mode(state).await?;
    record_warning(state, run_id, facts.project_id.as_deref(), &mode, &found).await;
    // Only a promoted pair says anything to the run.
    (mode == "live").then(|| found.advisory())
}

/// Logs the warning in `devtime_shadow` as the pair `(inject, CTX)`, in the mode it ran under, so
/// it is promoted by the same machinery as every other action. Nothing is observed for it, so the
/// row is written `resolved` and the outcome sweeper leaves it alone. `params` holds the rule, a
/// hash of the target and the count: never the command or path itself. Fail-open: a write error
/// is logged and changes nothing about the answer.
async fn record_warning(
    state: &AppState,
    run_id: i64,
    project_id: Option<&str>,
    mode: &str,
    found: &Loop,
) {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(found.target.as_bytes());
    let target_hash: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    let now = chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    let row = crate::devtime::store::ShadowRow {
        action: ACTION.to_owned(),
        rule_id: RULE.to_owned(),
        project_id: project_id.unwrap_or_default().to_owned(),
        session_id: Some(format!("run-{run_id}")),
        subject_key: format!("{}|{target_hash}", found.rule),
        mode: if mode == "live" { "live" } else { "shadow" }.to_owned(),
        decision: "fire".to_owned(),
        template_id: TEMPLATE_ID.to_owned(),
        params: serde_json::json!({
            "rule": found.rule,
            "count": found.count,
            "target_hash": target_hash,
        })
        .to_string(),
        rule_version: 1,
        action_version: crate::devtime::actions::ACTION_VERSION,
        rules_version: "1".to_owned(),
        decided_at: now.clone(),
        window_end_at: now.clone(),
        outcome_state: "resolved".to_owned(),
        resolved_at: Some(now),
        ..Default::default()
    };
    if let Err(error) = crate::devtime::store::insert_decision(&state.pool, &row).await {
        tracing::warn!(run_id, %error, "pretooluse-decision: failed to record the context warning");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read(path: &str, offset: i64) -> Value {
        json!({"file_path": path, "offset": offset})
    }

    #[test]
    fn the_third_read_of_the_same_page_fires_once() {
        let mut run = RunLoop::default();
        assert!(run.observe("Read", &read("a.rs", 0)).is_none());
        assert!(run.observe("Read", &read("a.rs", 0)).is_none());
        let found = run.observe("Read", &read("a.rs", 0)).expect("third read");
        assert_eq!((found.rule, found.count), ("D1", 3));
        assert!(run.observe("Read", &read("a.rs", 0)).is_none(), "said once");
    }

    #[test]
    fn paging_and_an_edit_between_do_not_count_as_a_loop() {
        let mut run = RunLoop::default();
        for offset in [0, 100, 200, 300] {
            assert!(run.observe("Read", &read("a.rs", offset)).is_none());
        }
        run.observe("Read", &read("b.rs", 0));
        run.observe("Read", &read("b.rs", 0));
        run.observe("Edit", &json!({"file_path": "b.rs"}));
        assert!(run.observe("Read", &read("b.rs", 0)).is_none());
    }

    #[test]
    fn the_same_command_three_times_with_no_edit_fires_and_an_edit_resets_it() {
        let mut run = RunLoop::default();
        let test = json!({"command": "cargo test -p x"});
        run.observe("Bash", &test);
        run.observe("Bash", &test);
        let found = run.observe("Bash", &test).expect("third run");
        assert_eq!((found.rule, found.count), ("D7", 3));

        let mut run = RunLoop::default();
        run.observe("Bash", &test);
        run.observe("Bash", &test);
        run.observe("Write", &json!({"file_path": "a.rs"}));
        assert!(run.observe("Bash", &test).is_none());
    }

    #[test]
    fn four_searches_in_a_row_fire_d3_once_and_a_read_resets_the_streak() {
        let mut run = RunLoop::default();
        let grep = json!({"pattern": "x"});
        for _ in 0..3 {
            assert!(run.observe("Grep", &grep).is_none());
        }
        let found = run.observe("Glob", &grep).expect("fourth search");
        assert_eq!((found.rule, found.count), ("D3", 4));
        assert!(run.observe("Grep", &grep).is_none(), "said once");

        let mut run = RunLoop::default();
        for _ in 0..3 {
            run.observe("Grep", &grep);
        }
        run.observe("Read", &read("a.rs", 0));
        assert!(run.observe("Grep", &grep).is_none());
    }

    #[test]
    fn three_sleeps_fire_d8() {
        let mut run = RunLoop::default();
        let sleep = json!({"command": "sleep 5"});
        assert!(run.observe("Bash", &sleep).is_none());
        assert!(run.observe("Bash", &sleep).is_none());
        let found = run.observe("Bash", &sleep).expect("third sleep");
        assert_eq!((found.rule, found.count), ("D8", 3));
        assert!(run.observe("Bash", &sleep).is_none(), "said once");
    }

    #[test]
    fn a_command_polled_with_sleeps_between_is_d8_not_d7() {
        let mut run = RunLoop::default();
        let poll = json!({"command": "curl localhost/status"});
        let sleep = json!({"command": "sleep 2"});
        run.observe("Bash", &poll);
        run.observe("Bash", &sleep);
        run.observe("Bash", &poll);
        run.observe("Bash", &sleep);
        let found = run.observe("Bash", &poll).expect("third poll");
        assert_eq!((found.rule, found.count), ("D8", 3));
        assert!(found.advisory().contains("waiting by hand"));
    }

    #[test]
    fn each_rule_has_its_own_wording() {
        let say = |rule| {
            Loop {
                rule,
                target: "t".into(),
                count: 3,
            }
            .advisory()
        };
        assert!(say("D1").contains("re-reading"));
        assert!(say("D3").contains("searches in a row"));
        assert!(say("D7").contains("re-running"));
        assert!(say("D8").contains("waiting by hand"));
    }

    #[test]
    fn other_tools_are_not_counted() {
        let mut run = RunLoop::default();
        for _ in 0..5 {
            assert!(run.observe("TodoWrite", &json!({})).is_none());
        }
    }
}
