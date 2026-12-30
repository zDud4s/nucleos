//! What a new run is (`NewRun`) and the entry points, one per kind of run, that describe it before
//! `create` provisions it.

use super::create::create_run_with_policy;
use super::*;

pub async fn create_run_inner(
    state: &AppState,
    prompt: String,
    project_id: Option<String>,
    cwd: Option<String>,
    mode: &str,
    steerable: bool,
) -> Result<i64, CreateRunError> {
    create_run_inner_with_mcp_box(state, prompt, project_id, cwd, mode, steerable, false, None)
        .await
}

/// Starts a run with a transient worktree MCP box rooted at the directory the CLI will enter. This
/// is deliberately separate from [`create_run_inner`]: ordinary runs retain their exact MCP shape,
/// while tree-node launches opt into the node protocol's box.
pub async fn create_run_with_worktree_box(
    state: &AppState,
    prompt: String,
    project_id: Option<String>,
    cwd: Option<String>,
    mode: &str,
    steerable: bool,
    harness: HarnessRecord,
) -> Result<i64, CreateRunError> {
    create_run_inner_with_mcp_box(
        state,
        prompt,
        project_id,
        cwd,
        mode,
        steerable,
        true,
        Some(harness),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn create_run_inner_with_mcp_box(
    state: &AppState,
    prompt: String,
    project_id: Option<String>,
    cwd: Option<String>,
    mode: &str,
    steerable: bool,
    worktree_mcp_box: bool,
    harness: Option<HarnessRecord>,
) -> Result<i64, CreateRunError> {
    create_run_with_policy(
        state,
        NewRun {
            prompt,
            project_id,
            cwd,
            mode,
            steerable,
            provisioning: None,
            permission_mode: None,
            account_choice: None,
            resume_session_id: None,
            schema_diet: Vec::new(),
            tree_root_id: None,
            tree_leaf: false,
            launch: None,
            phase: None,
            briefing: true,
            builtin_tools: Vec::new(),
            harness,
        },
        None,
        worktree_mcp_box,
    )
    .await
}

/// Starts the one run that is given its work already staged: a merge conflict, put there by the
/// daemon, in a worktree born on the branch the merge was going into. Shape and shared reasoning in
/// [`NewRun::provisioned`].
pub async fn create_resolution_run(
    state: &AppState,
    prompt: String,
    project_id: String,
    project_root: String,
    resolution: Resolution,
) -> Result<i64, CreateRunError> {
    create_run_with(
        state,
        NewRun::provisioned(
            prompt,
            project_id,
            project_root,
            Provisioning::Resolution(resolution),
        ),
    )
    .await
}

/// [`create_resolution_run`] that continues `resume_session_id` (`-p --resume`) in the worktree
/// that session worked in, instead of a fresh tree and a fresh session.
///
/// The caller (`resolver::continuation`) has already decided the session fits and its tree is
/// usable. Only the target's new commits are merged into that tree, so the agent sees nothing but
/// what moved since its own resolution. The claim and its attempt count are the ordinary ones.
pub async fn create_resolution_run_resuming(
    state: &AppState,
    prompt: String,
    project_id: String,
    project_root: String,
    resolution: Resolution,
    resume_session_id: String,
) -> Result<i64, CreateRunError> {
    let mut run = NewRun::provisioned(
        prompt,
        project_id,
        project_root,
        Provisioning::Resolution(resolution),
    );
    run.resume_session_id = Some(resume_session_id);
    create_run_with(state, run).await
}

/// Starts the correction run the post-merge gate opens over a reverted merge, in a worktree born on
/// the `fix/` branch prepared for it. Shape and shared reasoning in [`NewRun::provisioned`].
pub async fn create_correction_run(
    state: &AppState,
    prompt: String,
    project_id: String,
    project_root: String,
    correction: Correction,
) -> Result<i64, CreateRunError> {
    create_run_with(
        state,
        NewRun::provisioned(
            prompt,
            project_id,
            project_root,
            Provisioning::Correction(correction),
        ),
    )
    .await
}

/// Starts one node of a job inside that job's existing worktree. Shape and shared reasoning in
/// [`NewRun::provisioned`].
pub async fn create_job_node_run(
    state: &AppState,
    prompt: String,
    project_id: String,
    project_root: String,
    node: JobNode,
) -> Result<i64, CreateRunError> {
    create_run_with(
        state,
        NewRun::provisioned(
            prompt,
            project_id,
            project_root,
            Provisioning::Node(Box::new(node)),
        ),
    )
    .await
}

/// Starts one item of a job in a worktree of its own. The sibling of [`create_job_node_run`], and
/// everything said there about `mode` and about steering holds here word for word.
pub async fn create_job_item_run(
    state: &AppState,
    prompt: String,
    project_id: String,
    project_root: String,
    item: JobItem,
) -> Result<i64, CreateRunError> {
    create_run_with(
        state,
        NewRun::provisioned(prompt, project_id, project_root, Provisioning::Item(item)),
    )
    .await
}

/// Starts one run of a tree job, inside the worktree `tree_job::open` already made for its branch.
/// A `mode = "worktree"` run like every other autonomous code run, so it is not launched in plan
/// mode and is governed by the classifier where the project wires one. Unlike
/// [`create_job_node_run`] it writes no `runs.job_id`, so the job chain never sees the run.
pub async fn create_tree_node_run(
    state: &AppState,
    prompt: String,
    project_id: String,
    project_root: String,
    tree: TreeWorktree,
) -> Result<i64, CreateRunError> {
    create_run_with_policy(
        state,
        NewRun::provisioned(prompt, project_id, project_root, Provisioning::Tree(tree)),
        None,
        true,
    )
    .await
}

/// [`create_tree_node_run`] that continues `resume_session_id` headless (`-p --resume`) instead of
/// starting a session of its own. The caller has already decided the session fits.
#[allow(clippy::too_many_arguments)]
pub async fn create_tree_node_run_resuming(
    state: &AppState,
    prompt: String,
    project_id: String,
    project_root: String,
    tree: TreeWorktree,
    resume_session_id: Option<String>,
    schema_diet: Vec<String>,
    root_id: Option<String>,
    leaf: bool,
    harness: HarnessRecord,
) -> Result<i64, CreateRunError> {
    let mut run = NewRun::provisioned(prompt, project_id, project_root, Provisioning::Tree(tree));
    run.resume_session_id = resume_session_id;
    run.schema_diet = schema_diet;
    run.tree_root_id = root_id;
    run.tree_leaf = leaf;
    run.harness = Some(harness);
    create_run_with_policy(state, run, None, true).await
}

/// The harness a run is launched with, as its row keeps it (`runs.harness_profile` and
/// `runs.harness_version`). Derived from the built prompt, never written by hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessRecord {
    /// JSON: `{"version": n, "blocks": [...]}`, the blocks in the order the prompt carries them.
    pub profile: String,
    pub version: i64,
}

/// Everything a new run IS, apart from the daemon it is created in.
pub(super) struct NewRun<'a> {
    pub(super) prompt: String,
    pub(super) project_id: Option<String>,
    pub(super) cwd: Option<String>,
    pub(super) mode: &'a str,
    pub(super) steerable: bool,
    pub(super) provisioning: Option<Provisioning>,
    pub(super) permission_mode: Option<crate::chats::PermissionMode>,
    /// What the caller asked for in the account pool; NULL = the settings default.
    pub(super) account_choice: Option<crate::accounts::AccountChoice>,
    /// The CLI session this run continues headless (`-p --resume <id>`), or `None` for a fresh one.
    pub(super) resume_session_id: Option<String>,
    /// Built-in tools whose schemas this run's CLI may be started without: a daemon hint, not a
    /// permission (`RunRequest::schema_diet`).
    pub(super) schema_diet: Vec<String>,
    /// The tree root a tree node run belongs to. Carried here because the node's `run_id` column is
    /// written only after the spawn; `None` falls back to looking the node up.
    pub(super) tree_root_id: Option<String>,
    /// The run is a tree LEAF (not an orchestrator or root): only a leaf self-checks, so only it is
    /// granted the self-check directories.
    pub(super) tree_leaf: bool,
    /// The engine route a standalone run was asked for (`POST /runs` with a `phase` or `engine`); a
    /// provisioned run's own launch wins over it, and `None` routes as before.
    pub(super) launch: Option<NodeLaunchRoute>,
    /// The phase the run is born with (already validated by the caller), written in the INSERT so
    /// the hook gate never sees the row without it.
    pub(super) phase: Option<String>,
    /// Whether a standalone run is given the machine briefing (`brief::for_prompt`). Off for a
    /// measured run, whose prompt must be exactly what its caller composed.
    pub(super) briefing: bool,
    /// Built-in tools granted to the run beyond its box's base set, recorded as its loadout when no
    /// node or item loadout exists.
    pub(super) builtin_tools: Vec<String>,
    /// The harness a tree node run is launched with; `None` for every other run.
    pub(super) harness: Option<HarnessRecord>,
}

impl NewRun<'static> {
    /// The shape the daemon starts its OWN work in: a job's node, a job's item, and the queue's
    /// conflict resolution. All three agree on every field but the provisioning, and the agreement
    /// is not a coincidence -- each one is the daemon acting on a plan it already holds.
    ///
    /// `mode = "worktree"` and nothing else: the tool policy, the gate and migration 0009's
    /// exclusivity branch on `mode`, and a new mode would have to be excluded from each. Never
    /// steerable: text typed into a step of an agreed plan would change it with nothing recording
    /// the substitution. No rung asked for: the park is the right answer for daemon-started runs.
    pub(super) fn provisioned(
        prompt: String,
        project_id: String,
        project_root: String,
        provisioning: Provisioning,
    ) -> Self {
        Self {
            prompt,
            project_id: Some(project_id),
            cwd: Some(project_root),
            mode: "worktree",
            steerable: false,
            provisioning: Some(provisioning),
            permission_mode: None,
            account_choice: None,
            resume_session_id: None,
            schema_diet: Vec::new(),
            tree_root_id: None,
            tree_leaf: false,
            launch: None,
            phase: None,
            briefing: true,
            builtin_tools: Vec::new(),
            harness: None,
        }
    }
}

pub(super) async fn create_run_with(
    state: &AppState,
    run: NewRun<'_>,
) -> Result<i64, CreateRunError> {
    create_run_with_policy(state, run, None, false).await
}

/// Starts a standalone run that launches with no tools at all (`ToolPolicy::None`), whatever its
/// mode would otherwise grant, and never steerable. A new function beside `create_run_inner` rather
/// than a parameter on it: every existing caller goes on getting the policy its mode implies. The
/// policy lands in `tool_policy`, which `spawn_run` turns into the CLI's own deny list, and a
/// handoff successor inherits it. `briefing` says whether the machine briefing is added to the
/// prompt; the independent spec reviewer runs without it.
pub async fn create_no_tools_run(
    state: &AppState,
    prompt: String,
    project_id: Option<String>,
    cwd: Option<String>,
    briefing: bool,
) -> Result<i64, CreateRunError> {
    create_run_with_policy(
        state,
        NewRun {
            prompt,
            project_id,
            cwd,
            mode: "real",
            steerable: false,
            provisioning: None,
            permission_mode: None,
            account_choice: None,
            resume_session_id: None,
            schema_diet: Vec::new(),
            tree_root_id: None,
            tree_leaf: false,
            launch: None,
            phase: None,
            briefing,
            builtin_tools: Vec::new(),
            harness: None,
        },
        Some(crate::execution::runner::ToolPolicy::None),
        false,
    )
    .await
}

/// Starts a standalone `real` run on an engine route chosen by the caller, with the tool policy and
/// built-in tool grants of the agent it runs, and WITHOUT the machine briefing. For callers that
/// measure a prompt (the area exam) or run a catalog agent whose launch was already resolved: the
/// route is carried as given (`NodeLaunchRoute`), so no router choice or account substitution
/// replaces it, and the prompt is delivered exactly as composed.
#[allow(clippy::too_many_arguments)]
pub async fn create_run_routed(
    state: &AppState,
    prompt: String,
    project_id: Option<String>,
    cwd: Option<String>,
    mode: &str,
    steerable: bool,
    route: NodeLaunchRoute,
    tool_policy: crate::execution::runner::ToolPolicy,
    builtin_tools: Vec<String>,
) -> Result<i64, CreateRunError> {
    create_run_with_policy(
        state,
        NewRun {
            prompt,
            project_id,
            cwd,
            mode,
            steerable,
            provisioning: None,
            permission_mode: None,
            account_choice: None,
            resume_session_id: None,
            schema_diet: Vec::new(),
            tree_root_id: None,
            tree_leaf: false,
            launch: Some(route),
            phase: None,
            briefing: false,
            builtin_tools,
            harness: None,
        },
        Some(tool_policy),
        false,
    )
    .await
}
