//! What a run is allowed: its environment, job-node MCP token, untrusted-context marks, tool policy
//! and timeouts.

/// Autonomous runs (mode shadow/worktree) retry a launch failure up to this many TOTAL attempts.
/// Only the pre-execution launch-failure path retries (the CLI never ran, so no work is
/// double-applied); a run that executed and failed, and a timeout, are never retried.
pub(super) const MAX_AUTONOMOUS_ATTEMPTS: u32 = 2;

/// The environment every autopilot/assistant CLI run needs: the daemon URL and token so the
/// PreToolUse hook can call back, and `NUCLEOS_RUN_ID` (== `runs.id`) so the core can validate the
/// right run.
///
/// `token` is the caller's decision and not read from `state` on purpose: autonomous runs get their
/// own scoped key (`auth::mint_run_token`), orchestrator turns an `assistant:` key
/// (`sandbox::assistant_routes::mint_assistant_token`), and no caller holds the control token.
/// `artifacts` is `Some` only for a node of a job; `capacity` is the speed/ceiling contract every
/// session is handed, set here so no launcher can forget it. `vip` marks a run of a VIP tree: it
/// sets `NUCLEOS_HEAVY_PRIO=-1` so the heavy broker lets its commands queue-jump.
pub fn run_env(
    token: &str,
    id: i64,
    artifacts: Option<&std::path::Path>,
    capacity: crate::speed::Capacity,
    vip: bool,
) -> Vec<(String, String)> {
    let mut env = vec![
        // Derived, never written out again: a literal lets the daemon bind one port and send its
        // tools to another.
        (
            "NUCLEOS_DAEMON_URL".to_string(),
            crate::daemon_client::daemon_url(),
        ),
        ("NUCLEOS_DAEMON_TOKEN".to_string(), token.to_string()),
        ("NUCLEOS_RUN_ID".to_string(), id.to_string()),
    ];
    if let Some(path) = artifacts {
        env.push((
            "NUCLEOS_JOB_ARTIFACTS".to_string(),
            path.to_string_lossy().into_owned(),
        ));
    }
    env.extend(capacity.env());
    // Every child shares the relocated tool caches; a project that opted out strips them again at
    // its launch site (`caches::apply_project_opt_out`).
    env.extend(crate::resources::caches::process_relocation_env());
    if vip {
        env.push((HEAVY_PRIO_ENV.to_string(), "-1".to_string()));
    }
    env
}

/// Whether run `run_id` is a node of a VIP tree: the tree job of the work node bound to the run
/// carries `priority`. Fails open (`false`): a storage error or a run outside a tree is not VIP.
pub async fn run_is_vip(pool: &sqlx::SqlitePool, run_id: i64) -> bool {
    let job_id: Option<String> = sqlx::query_scalar(
        "SELECT tree_job_id FROM work_nodes WHERE run_id = ? AND tree_job_id IS NOT NULL LIMIT 1",
    )
    .bind(run_id.to_string())
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let Some(job_id) = job_id else {
        return false;
    };
    matches!(
        crate::tree_job::store::load(pool, &job_id).await,
        Ok(Some(job)) if crate::tree_job::http::is_vip(&job.manifest)
    )
}

/// The env var the heavy broker reads for a queue-jumping priority (`heavy.py --prio`).
pub const HEAVY_PRIO_ENV: &str = "NUCLEOS_HEAVY_PRIO";

pub struct JobNodeMcp {
    pub(super) path: std::path::PathBuf,
    /// Zero represents the worktree-box variant, which has no job behind it.
    pub(super) job_id: i64,
    /// The tool names the CLI is allowed to call on the box's server.
    pub(super) allowed: Vec<String>,
    /// The directories the CLI is widened to with `--add-dir`; empty unless a loadout names some.
    pub(super) add_dirs: Vec<std::path::PathBuf>,
    /// Built-in tool schemas the CLI may be started without (a hint, see
    /// `RunRequest::schema_diet`); empty unless the run's creator asked.
    pub(super) schema_diet: Vec<String>,
}

impl JobNodeMcp {
    /// Launches with the tools and directories the node's resolved loadout names, instead of the
    /// fixed list.
    pub fn with_loadout(mut self, run: &crate::loadout::RunTools) -> Self {
        // Only NucleOS tools: the engine built-ins a loadout can list (`WebFetch`, `WebSearch`) are
        // the hook's business, and `--allowedTools` would otherwise read them as
        // `mcp__nucleos__WebFetch`.
        self.allowed = run
            .tools
            .iter()
            .filter(|tool| !crate::loadout::is_engine_builtin(tool))
            .cloned()
            .collect();
        self.add_dirs = run.add_dirs.clone();
        self
    }

    /// None when the run belongs to no job, or the file could not be written (warn; the run then
    /// launches with no MCP server, as a team run does).
    pub fn for_run(run_id: i64, job_id: Option<i64>) -> Option<Self> {
        let job_id = job_id?;
        let path =
            std::env::temp_dir().join(format!("nucleos-job-{}-{run_id}.json", std::process::id()));
        let written = (|| -> std::io::Result<()> {
            let exe = std::env::current_exe()?;
            let config =
                crate::assistant_types::build_job_node_mcp_config(&exe.to_string_lossy(), job_id);
            let bytes = serde_json::to_vec(&config).map_err(std::io::Error::other)?;
            crate::storage::write_atomic(&path, &bytes)
        })();
        if let Err(error) = written {
            tracing::warn!(run_id, job_id, %error, "could not write job-node MCP config");
            return None;
        }
        Some(Self {
            path,
            job_id,
            allowed: crate::mcp_tools::JOB_NODE_TOOLS
                .iter()
                .map(|tool| (*tool).to_owned())
                .collect(),
            add_dirs: Vec::new(),
            schema_diet: Vec::new(),
        })
    }

    /// A transient worktree box for a tree node, kept outside the worktree so it cannot become an
    /// IDE sidecar or modify the checkout.
    pub fn for_worktree_box(run_id: i64, cwd: Option<&std::path::Path>) -> Option<Self> {
        Self::worktree_box(run_id, cwd, &[])
    }

    /// The shared builder: `only` is the `--only` list written into the server's args (empty = the
    /// whole worktree box).
    fn worktree_box(run_id: i64, cwd: Option<&std::path::Path>, only: &[&str]) -> Option<Self> {
        let cwd = cwd?;
        let path = std::env::temp_dir().join(format!(
            "nucleos-worktree-{}-{run_id}-{}.json",
            std::process::id(),
            crate::auth::generate_uuid_v4()
        ));
        let written = (|| -> std::io::Result<()> {
            let exe = std::env::current_exe()?;
            let config = crate::verify::provision::worktree_mcp_config_only(
                &exe.to_string_lossy(),
                &cwd.to_string_lossy(),
                only,
            );
            let bytes = serde_json::to_vec(&config).map_err(std::io::Error::other)?;
            crate::storage::write_atomic(&path, &bytes)
        })();
        if let Err(error) = written {
            tracing::warn!(run_id, cwd = %cwd.display(), %error, "could not write worktree MCP config");
            return None;
        }
        Some(Self {
            path,
            job_id: 0,
            allowed: crate::mcp_tools::WORKTREE_BOX_TOOLS
                .iter()
                .map(|tool| (*tool).to_owned())
                .collect(),
            add_dirs: Vec::new(),
            schema_diet: Vec::new(),
        })
    }

    /// The restricted worktree box of a plain (non-job, non-tree) `worktree` run: the same server
    /// and per-run config file as [`Self::for_worktree_box`], but the CLI is pre-approved for the
    /// verification tools and the ledger only.
    pub fn for_plain_worktree(run_id: i64, cwd: Option<&std::path::Path>) -> Option<Self> {
        // The server itself is narrowed too (`--only`), so the box announces and dispatches just
        // these tools and not only the CLI's allow-list.
        Self::worktree_box(run_id, cwd, &PLAIN_WORKTREE_TOOLS).map(|mut mcp| {
            mcp.allowed = PLAIN_WORKTREE_TOOLS
                .iter()
                .map(|tool| (*tool).to_owned())
                .collect();
            mcp
        })
    }
}

/// Whether a run of this `mode` is launched with the `verify` tool on an MCP box: every `worktree`
/// run is (a tree node and a job node through their box, a plain run through
/// [`JobNodeMcp::for_plain_worktree`]); shadow, real, triage and the other modes keep no MCP
/// server.
pub fn mode_has_verify_tool(mode: &str) -> bool {
    mode == "worktree"
}

/// What a plain `worktree` run is allowed to call on the worktree box. A subset of
/// `WORKTREE_BOX_TOOLS`; nothing that launches or steers work.
pub const PLAIN_WORKTREE_TOOLS: [&str; 3] = ["record", "verify", "verify_status"];

impl Drop for JobNodeMcp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Mints a run's own daemon key and stores its secret, returning what goes in the environment.
/// Called before the CLI is spawned, never after: the hook fires on the run's first tool call, and
/// a secret that lands in the row a moment later would 401 that call for reasons no log explains. A
/// failure to store is not fatal: the key then authenticates nothing, so tool calls are refused
/// rather than ungoverned.
pub async fn mint_run_token(pool: &sqlx::SqlitePool, id: i64) -> String {
    let (token, secret) = crate::auth::mint_run_token(id);
    if let Err(error) = sqlx::query("UPDATE runs SET token = ? WHERE id = ?")
        .bind(&secret)
        .bind(id)
        .execute(pool)
        .await
    {
        tracing::warn!(
            run_id = id,
            %error,
            "could not store the run's token — its tool calls will be refused"
        );
    }
    token
}

/// Records that a run's context now holds text a third party wrote. One direction only: a turn that
/// has read a mail body cannot un-read it, and every tool call that follows in that turn is
/// downstream of it.
pub async fn mark_untrusted_context(pool: &sqlx::SqlitePool, id: i64) -> sqlx::Result<()> {
    let newly: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "UPDATE runs SET read_untrusted = 1 WHERE id = ? AND read_untrusted = 0
         RETURNING chat_id, mode",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    if let Some((Some(chat_id), Some(mode))) = newly
        && mode == "assistant"
    {
        notify_untrusted(pool, id, &chat_id).await;
    }
    Ok(())
}

/// Tells a ROOTED conversation (`chats.cwd` set, the test `hooks.rs::rooted_turn` uses) that its
/// turn is now read-only. Fail-closed stays with the UPDATE: an error here is only logged.
pub(super) async fn notify_untrusted(pool: &sqlx::SqlitePool, run_id: i64, chat_id: &str) {
    match crate::chats::cwd_of(pool, chat_id).await {
        Ok(Some(_)) => {
            if let Err(error) = crate::chats::notices::post_system(
                pool,
                chat_id,
                crate::chats::notices::KIND_UNTRUSTED,
                run_id,
                crate::chats::notices::UNTRUSTED_NOTICE,
            )
            .await
            {
                tracing::warn!(
                    run_id,
                    %error,
                    "could not announce the read-only mark to its conversation"
                );
            }
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(run_id, %error, "could not tell whether the conversation is rooted");
        }
    }
}

/// Writes down WHICH stranger, once [`mark_untrusted_context`] has recorded that there was one.
/// Separate from the marking above on purpose: the mark fails closed (`hooks.rs` refuses the read
/// when it cannot be written), this one must NOT, so it is called after the mark, its error is
/// logged by the caller and the read proceeds. A run can thus carry the mark and no rows here
/// ("not recorded", not "read nothing"). `arguments` is the call's arguments verbatim; `None` is
/// for entries that come from no call, where `tool` names the source in words.
pub async fn record_untrusted_read(
    pool: &sqlx::SqlitePool,
    id: i64,
    tool: &str,
    arguments: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO run_untrusted_reads (run_id, tool, arguments, at) VALUES (?, ?, ?, ?)")
        .bind(id)
        .bind(tool)
        .bind(arguments)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .map(|_| ())
}

/// What this run has read, oldest first, as the JSON a proposal carries away. `None` when nothing
/// was recorded, which a caller must not render as "read nothing" — see [`record_untrusted_read`]
/// for why the two are different and why the empty case is real. Read once, when a refusal is
/// written, and copied onto the proposal, since `runs` rows are pruned on their own schedule.
pub async fn untrusted_reads_json(
    pool: &sqlx::SqlitePool,
    id: i64,
) -> sqlx::Result<Option<String>> {
    let rows = sqlx::query_as::<_, (String, Option<String>, String)>(
        "SELECT tool, arguments, at FROM run_untrusted_reads WHERE run_id = ? ORDER BY rowid",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    // Silence and an empty answer are not the same fact, so they do not share a representation.
    if rows.is_empty() {
        return Ok(None);
    }
    let listed: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|(tool, arguments, at)| {
            serde_json::json!({ "tool": tool, "arguments": arguments, "at": at })
        })
        .collect();
    Ok(Some(serde_json::Value::Array(listed).to_string()))
}

/// Whether this run has read third-party text. A row that is not there answers `true`: callers use
/// this to decide whether to REFUSE, so the absent case fails toward refusing.
pub async fn read_untrusted_context(pool: &sqlx::SqlitePool, id: i64) -> sqlx::Result<bool> {
    sqlx::query_scalar::<_, i64>("SELECT read_untrusted FROM runs WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
        .map(|flag| flag.unwrap_or(1) != 0)
}

/// Whether this run, or any LATER run of the same chat, has read third-party text. A task that
/// outlives its turn runs in a process that later turns also fed, so it is never cleaner than them.
/// A row that is not there answers `true`, as in `read_untrusted_context`.
pub async fn read_untrusted_since(pool: &sqlx::SqlitePool, id: i64) -> sqlx::Result<bool> {
    sqlx::query_scalar::<_, i64>(
        "SELECT COALESCE(MAX(read_untrusted), 1) FROM runs
          WHERE id = ? OR (id > ? AND chat_id = (SELECT chat_id FROM runs WHERE id = ?))",
    )
    .bind(id)
    .bind(id)
    .bind(id)
    .fetch_one(pool)
    .await
    .map(|flag| flag != 0)
}

/// PURE: the tools a run in `mode` launches with. One function for two readers asking opposite
/// questions: `create_run_inner` asks what to launch, and `http::post_run_message` asks whether a
/// live run may be given a second author (refused for `None`). `'team'` answers `None` as the most
/// restrictive value, since `Unrestricted` is what unrecognised modes get and would hand a team run
/// Bash, Edit and Write.
pub fn tool_policy_for_mode(mode: &str) -> crate::execution::runner::ToolPolicy {
    if mode == crate::integrations::email::TRIAGE_MODE || mode == crate::team::TEAM_MODE {
        crate::execution::runner::ToolPolicy::None
    } else {
        crate::execution::runner::ToolPolicy::Unrestricted
    }
}

/// PURE: whether a run in `mode` proceeds with nobody there to answer it. Three policies read this,
/// for the same reason each time — there is no human in the loop: how many attempts a failure gets,
/// how long the wall clock runs, and whether the classifier replaces the CLI's permission surface.
/// `email_triage` is unattended too but deliberately not in this set: one toolless classification
/// has nothing to permit, outlast or retry.
pub fn runs_unattended(mode: &str) -> bool {
    mode == "shadow" || mode == "worktree" || mode == crate::team::TEAM_MODE
}

/// Whether this run's actions are governed by the classifier rather than by the CLI's allow-list.
/// Reads the disk, so not pure: the answer depends on what is wired up in `dir`, which for a
/// worktree run is the worktree the CLI will start in and not the project root. True only for an
/// unattended, `Unrestricted` run with the classifier hook verified present: standing the CLI's
/// barrier down is safe only because the hook takes over.
pub(super) fn classifier_governs_tools(
    mode: &str,
    tool_policy: crate::execution::runner::ToolPolicy,
    dir: Option<&std::path::Path>,
) -> bool {
    if !runs_unattended(mode) || tool_policy != crate::execution::runner::ToolPolicy::Unrestricted {
        return false;
    }
    dir.is_some_and(crate::governance::autopilot::classifier_hook_is_wired)
}

/// Gives a provisioned tree the classifier hook its project root wires. The opt-in stays the root's: a root that does not wire the hook leaves its trees unwired, and a
/// tree that already wires it is not touched. The script already in the tree is kept, because a
/// project may track its own copy. `Err` carries the reason when the root wires the hook and the
/// tree still does not afterwards; a node start turns that into a failed start rather than a silent
/// fall back to the `manual` permission mode.
pub(super) fn inherit_classifier_hook(
    project_root: &std::path::Path,
    worktree: &std::path::Path,
) -> Result<(), String> {
    if !crate::governance::autopilot::classifier_hook_is_wired(project_root)
        || crate::governance::autopilot::classifier_hook_is_wired(worktree)
    {
        return Ok(());
    }
    if let Err(error) = crate::governance::autopilot::wire_classifier_hook_keeping_script(worktree)
    {
        tracing::warn!(
            worktree = %worktree.display(),
            %error,
            "could not give a provisioned worktree the classifier hook its project root wires"
        );
        return Err(format!(
            "the classifier hook is not wired in the provisioned worktree {} and could not be: {error}",
            worktree.display()
        ));
    }
    if crate::governance::autopilot::classifier_hook_is_wired(worktree) {
        Ok(())
    } else {
        Err(format!(
            "the classifier hook is still not wired in the provisioned worktree {} after wiring it",
            worktree.display()
        ))
    }
}

/// PURE: the wall clock a run in `mode` gets, given the interactive default `base`. `email_triage`
/// is autonomous too and deliberately stays on the short clock: it classifies one message against a
/// local model, so a triage run still going after ten minutes is stuck, not busy. Derived from `base`
/// so an operator who tunes the deadline moves both together.
pub fn run_timeout_for_mode(base: std::time::Duration, mode: &str) -> std::time::Duration {
    if runs_unattended(mode) {
        base * crate::state::AUTONOMOUS_RUN_TIMEOUT_MULTIPLIER
    } else {
        base
    }
}

/// PURE: the silence a run in `mode` is allowed, given the interactive default `base`. The same
/// shape as `run_timeout_for_mode` and the same modes, because the two deadlines fail unattended
/// runs for the same reason: both were sized for work somebody is watching.
pub fn progress_timeout_for_mode(base: std::time::Duration, mode: &str) -> std::time::Duration {
    if runs_unattended(mode) {
        base * crate::state::AUTONOMOUS_PROGRESS_TIMEOUT_MULTIPLIER
    } else {
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_env_carries_sccache_dir_for_every_child() {
        let _lock = crate::execution::worktree::test_env_lock();
        let previous = std::env::var_os("NUCLEOS_RESOURCES_CACHES_RELOCATE");
        unsafe { std::env::remove_var("NUCLEOS_RESOURCES_CACHES_RELOCATE") };
        let env = run_env("tok", 1, None, crate::speed::Capacity::solo(), false);
        if let Some(value) = previous {
            unsafe { std::env::set_var("NUCLEOS_RESOURCES_CACHES_RELOCATE", value) };
        }
        let sccache = env.iter().find(|(key, _)| key == "SCCACHE_DIR");
        let expected = crate::tree_job::open::dev_home()
            .join("caches")
            .join("sccache");
        assert_eq!(
            sccache.map(|(_, value)| value.as_str()),
            Some(expected.to_string_lossy().as_ref())
        );
        assert!(
            env.iter()
                .any(|(key, value)| key == "NUCLEOS_CACHES_RELOCATE" && value == "1")
        );
    }

    #[test]
    fn a_root_that_wires_the_hook_hands_it_to_the_tree_and_the_start_goes_on() {
        let root = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        crate::governance::autopilot::wire_classifier_hook(root.path()).unwrap();
        assert_eq!(inherit_classifier_hook(root.path(), tree.path()), Ok(()));
        assert!(crate::governance::autopilot::classifier_hook_is_wired(
            tree.path()
        ));
    }

    #[test]
    fn a_root_without_the_hook_leaves_the_tree_alone_and_is_not_an_error() {
        let root = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        assert_eq!(inherit_classifier_hook(root.path(), tree.path()), Ok(()));
        assert!(!crate::governance::autopilot::classifier_hook_is_wired(
            tree.path()
        ));
    }

    #[test]
    fn a_tree_that_cannot_take_the_hook_fails_with_a_reason() {
        let root = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        crate::governance::autopilot::wire_classifier_hook(root.path()).unwrap();
        // Unparsable settings: the wiring refuses to touch them, so the tree stays unwired.
        let unit = crate::engines::unit_config::unit_config_dir(tree.path());
        std::fs::create_dir_all(&unit).unwrap();
        std::fs::write(
            crate::engines::unit_config::settings_file(&unit),
            "{not json",
        )
        .unwrap();
        let reason = inherit_classifier_hook(root.path(), tree.path()).unwrap_err();
        assert!(reason.contains("classifier hook"), "{reason}");
    }

    #[test]
    fn a_loadout_with_engine_builtins_never_turns_them_into_nucleos_tool_names() {
        let mcp = JobNodeMcp {
            path: std::env::temp_dir().join("nucleos-policy-test-missing.json"),
            job_id: 1,
            allowed: Vec::new(),
            add_dirs: Vec::new(),
            schema_diet: Vec::new(),
        }
        .with_loadout(&crate::loadout::RunTools {
            tools: vec![
                "WebFetch".to_owned(),
                "WebSearch".to_owned(),
                "verify".to_owned(),
            ],
            ..Default::default()
        });
        assert_eq!(mcp.allowed, vec!["verify".to_owned()]);
    }
}
