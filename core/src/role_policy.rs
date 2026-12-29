//! The role policy table: one engine, one
//! explicit table, one answer to "what may this caller do" for the root, an orchestrator, a leaf and
//! a reviewer.
//!
//! The table starts as a map of what already exists, not as new restrictions:
//! - `conductor_fence`: the root's rule that it delegates instead of working source by hand. It is
//!   enforced locally by `conductor_verdict` in `core/hooks/ask_daemon.py` (no daemon round trip on
//!   every call), which is why the hook only needs to know "is this call the root's".
//! - `node_fence`: an edit outside the paths of the caller's work node is refused (`POST /nodes/scope`).
//! - `git_queue`: a session's `merge`/`rebase` goes through the queue (`session_git.rs`).
//! - `open_children`: who may open child nodes (`tree_job/branch_start.rs`: "a leaf does not open
//!   branches").
//!
//! A governed run keeps its own rules in `pretool.rs`; its role comes from the node its `run_id` is
//! bound to.
//!
//! **The role comes from the node row, never from what the caller says.** `agent_type` is chosen by
//! whoever calls `Agent`, so it is only a hint when there is no node, and a hint can only select a
//! role no more permissive than a leaf. A call that carries subagent markers but no usable
//! `agent_id` (D12) is not the root: it falls to the most restricted role.

use sqlx::SqlitePool;

use crate::work_nodes::{KIND_LEAF, KIND_ORCHESTRATOR, KIND_ROOT};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Root,
    Orchestrator,
    Leaf,
    /// A leaf that owns no paths: it reads and reports.
    Reviewer,
}

impl Role {
    pub const fn as_str(self) -> &'static str {
        match self {
            Role::Root => "root",
            Role::Orchestrator => "orchestrator",
            Role::Leaf => "leaf",
            Role::Reviewer => "reviewer",
        }
    }

    pub fn parse(text: &str) -> Option<Role> {
        ROLES.into_iter().find(|role| role.as_str() == text)
    }
}

/// Every role, from the most to the least permissive.
pub const ROLES: [Role; 4] = [Role::Root, Role::Orchestrator, Role::Leaf, Role::Reviewer];

/// What a role is held to. `true` on a restriction means it applies; `true` on a permission means it
/// is granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RolePolicy {
    /// Restriction: hand work limited to the conductor's allowlist (local, in the hook).
    pub conductor_fence: bool,
    /// Restriction: edits fenced to the paths of the caller's node.
    pub node_fence: bool,
    /// Restriction: git history operations go through the queue.
    pub git_queue: bool,
    /// Permission: may open child nodes.
    pub open_children: bool,
}

/// The table.
pub const fn policy(role: Role) -> RolePolicy {
    match role {
        Role::Root => RolePolicy {
            conductor_fence: true,
            node_fence: true,
            git_queue: true,
            open_children: true,
        },
        Role::Orchestrator => RolePolicy {
            conductor_fence: false,
            node_fence: true,
            git_queue: true,
            open_children: true,
        },
        Role::Leaf => RolePolicy {
            conductor_fence: false,
            node_fence: true,
            git_queue: true,
            open_children: false,
        },
        Role::Reviewer => RolePolicy {
            conductor_fence: false,
            node_fence: true,
            git_queue: true,
            open_children: false,
        },
    }
}

/// The role to give a caller that cannot be placed: the last of [`ROLES`], whose permissions are a
/// subset of every other role's (checked by a test).
pub const fn most_restricted() -> Role {
    Role::Reviewer
}

/// The role of a node row. A node whose kind is not one the table knows is the most restricted role,
/// not a guess upwards.
pub fn role_of_node(kind: &str, owned_paths: &[String]) -> Role {
    match kind {
        KIND_ROOT => Role::Root,
        KIND_ORCHESTRATOR => Role::Orchestrator,
        KIND_LEAF if owned_paths.is_empty() => Role::Reviewer,
        KIND_LEAF => Role::Leaf,
        _ => most_restricted(),
    }
}

/// What the hook knows about the caller. `subagent` is the hook's own reading of the markers a
/// subagent's call carries when `agent_id` is missing (`subagent_signals` in `ask_daemon.py`).
#[derive(Debug, Default, Clone)]
pub struct Caller {
    pub agent_id: Option<String>,
    pub agent_type: Option<String>,
    pub subagent: bool,
}

impl Caller {
    fn agent_id(&self) -> Option<&str> {
        self.agent_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    fn agent_type(&self) -> Option<&str> {
        self.agent_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Whether anything says this call comes from a subagent.
    pub fn is_subagent(&self) -> bool {
        self.subagent || self.agent_id().is_some() || self.agent_type().is_some()
    }
}

/// The role for a caller with no node: the root only when nothing says it is a subagent (D12);
/// otherwise `agent_type` as a hint that can lower the role but never raise it past a leaf. A type
/// that is not recognisably a leaf gets the most restricted role.
pub fn role_without_node(caller: &Caller) -> Role {
    if !caller.is_subagent() {
        return Role::Root;
    }
    match caller.agent_type() {
        Some(kind) if kind.to_ascii_lowercase().contains("leaf") => Role::Leaf,
        _ => most_restricted(),
    }
}

type NodeRow = (String, String, i64);

/// The role and depth of the newest node bound to `column = value`.
async fn node_from_row(
    pool: &SqlitePool,
    column: &'static str,
    value: &str,
) -> Option<(Role, i64)> {
    // `AssertSqlSafe`: `column` is one of two literal column names, and the value is bound.
    let sql = sqlx::AssertSqlSafe(format!(
        "SELECT kind, owned_paths, depth FROM work_nodes WHERE {column} = ? \
         ORDER BY (status = 'running') DESC, created_at DESC, id DESC LIMIT 1"
    ));
    let found: Result<Option<NodeRow>, _> =
        sqlx::query_as(sql).bind(value).fetch_optional(pool).await;
    match found {
        Ok(Some((kind, owned, depth))) => {
            let owned: Vec<String> = serde_json::from_str(&owned).unwrap_or_default();
            Some((role_of_node(&kind, &owned), depth))
        }
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(%error, "role policy: could not read the caller's node");
            None
        }
    }
}

/// The node bound to the caller: by `agent_id`, then by `run_id`.
async fn find_node(pool: &SqlitePool, caller: &Caller, run_id: Option<i64>) -> Option<(Role, i64)> {
    if let Some(agent_id) = caller.agent_id()
        && let Some(found) = node_from_row(pool, "agent_id", agent_id).await
    {
        return Some(found);
    }
    if let Some(run_id) = run_id
        && let Some(found) = node_from_row(pool, "run_id", &run_id.to_string()).await
    {
        return Some(found);
    }
    None
}

/// Resolves the caller's role: the node bound to its `agent_id`, then the node bound to its
/// `run_id`, then [`role_without_node`]. A subagent with no usable `agent_id` gets
/// [`most_restricted`] without a lookup, so it never inherits the run's node (D12). A storage error
/// is treated as "no node" and so never resolves upwards of what the markers allow.
pub async fn resolve(pool: &SqlitePool, caller: &Caller, run_id: Option<i64>) -> Role {
    if caller.subagent && caller.agent_id().is_none() {
        return most_restricted();
    }
    match find_node(pool, caller, run_id).await {
        Some((role, _)) => role,
        None => role_without_node(caller),
    }
}

/// The role of the node bound to the caller, `None` when no node row is. Unlike [`resolve`] it does
/// not guess from markers, so a gate can tell "not a node run" from "a node run".
pub async fn node_role(pool: &SqlitePool, caller: &Caller, run_id: Option<i64>) -> Option<Role> {
    find_node(pool, caller, run_id).await.map(|(role, _)| role)
}

/// What a tool call needs, engine-neutral.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Need {
    Read,
    Edit,
    Write,
    Shell,
    /// Opening a child: `Agent`, `tree_launch`, `tree_branch_start`, `create_run`.
    Dispatch,
    /// `node_update`, `node_close`: what every node reports through.
    NodeReport,
    /// `node_open`, `node_tree`, `node_active`: managing children.
    NodeManage,
    /// `record`, `verify`, `verify_status`.
    Record,
}

const fn grants(role: Role, need: Need) -> bool {
    match role {
        Role::Leaf => matches!(
            need,
            Need::Read | Need::Edit | Need::Write | Need::Shell | Need::NodeReport
        ),
        // The root is an orchestrator that also starts branches (D5): same set.
        Role::Root | Role::Orchestrator => matches!(
            need,
            Need::Read
                | Need::Write
                | Need::Dispatch
                | Need::NodeReport
                | Need::NodeManage
                | Need::Record
        ),
        Role::Reviewer => matches!(need, Need::Read),
    }
}

/// The text of a patch tool call: the input itself when a string, else every string inside it.
fn collect_text(input: &serde_json::Value, out: &mut String) {
    match input {
        serde_json::Value::String(text) => {
            out.push_str(text);
            out.push('\n');
        }
        serde_json::Value::Array(items) => items.iter().for_each(|item| collect_text(item, out)),
        serde_json::Value::Object(map) => map.values().for_each(|item| collect_text(item, out)),
        _ => {}
    }
}

/// What a Codex `apply_patch` touches, read off its file headers.
fn patch_needs(input: &serde_json::Value) -> Vec<Need> {
    let mut text = String::new();
    collect_text(input, &mut text);
    let mut needs = Vec::new();
    for line in text.lines().map(str::trim_start) {
        let need = if line.starts_with("*** Add File") {
            Need::Write
        } else if line.starts_with("*** Update File") || line.starts_with("*** Delete File") {
            Need::Edit
        } else {
            continue;
        };
        if !needs.contains(&need) {
            needs.push(need);
        }
    }
    needs
}

/// The files a Codex `apply_patch` touches, as `(path, adds_the_file)`, read off its file headers
/// (`*** Add File`, `*** Update File`, `*** Delete File` and `*** Move to`). The node gate judges
/// each one as the `Write` or `Edit` it amounts to.
pub fn patch_files(input: &serde_json::Value) -> Vec<(String, bool)> {
    let mut text = String::new();
    collect_text(input, &mut text);
    let mut files = Vec::new();
    for line in text.lines().map(str::trim_start) {
        let (rest, adds) = if let Some(rest) = line.strip_prefix("*** Add File:") {
            (rest, true)
        } else if let Some(rest) = line.strip_prefix("*** Update File:") {
            (rest, false)
        } else if let Some(rest) = line.strip_prefix("*** Delete File:") {
            (rest, false)
        } else if let Some(rest) = line.strip_prefix("*** Move to:") {
            (rest, true)
        } else {
            continue;
        };
        let path = rest.trim();
        if !path.is_empty() {
            files.push((path.to_owned(), adds));
        }
    }
    files
}

fn needs_of(tool: &str, input: &serde_json::Value) -> Option<Vec<Need>> {
    if let Some(bare) = tool.strip_prefix("mcp__nucleos__") {
        let need = match bare {
            "node_update" | "node_close" => Need::NodeReport,
            "node_open" | "node_tree" | "node_active" => Need::NodeManage,
            "tree_launch" | "tree_branch_start" | "create_run" => Need::Dispatch,
            "record" | "verify" | "verify_status" => Need::Record,
            _ => return None,
        };
        return Some(vec![need]);
    }
    let need = match tool {
        "Read" | "Glob" | "Grep" => Need::Read,
        "Edit" => Need::Edit,
        "Write" => Need::Write,
        // Codex's `shell` is Claude's `Bash`.
        "Bash" | "PowerShell" | "shell" => Need::Shell,
        "Agent" => Need::Dispatch,
        "apply_patch" => {
            let needs = patch_needs(input);
            return (!needs.is_empty()).then_some(needs);
        }
        _ => return None,
    };
    Some(vec![need])
}

/// Whether a `role` node may make this tool call. Enforced only for engines with no cockpit tool
/// wall of their own (D4); anything not on the canonical list is refused, naming the tool.
pub fn role_allows_tool(role: Role, tool: &str, input: &serde_json::Value) -> Result<(), String> {
    let Some(needs) = needs_of(tool, input) else {
        return Err(format!(
            "tool {tool:?} is not one a {} node may use",
            role.as_str()
        ));
    };
    if needs.iter().all(|need| grants(role, *need)) {
        Ok(())
    } else {
        Err(format!(
            "tool {tool:?} is not allowed for a {} node",
            role.as_str()
        ))
    }
}

/// The tools a workflow phase may call, mirroring the `tools:` line of the `wf-*` cockpit that used
/// to enforce it. `None` for a name that is not a phase (a run with no known phase has no wall).
/// `red`, `green` and `refactor` are steps of `execute`. Unlike the tree role table this applies on
/// every engine: a phase run is new, so there is no legacy Claude behaviour to keep.
pub fn phase_tools(phase: &str) -> Option<&'static [&'static str]> {
    const READ: [&str; 3] = ["Read", "Glob", "Grep"];
    const PLAN: [&str; 4] = ["Read", "Glob", "Grep", "Write"];
    const REVIEW: [&str; 4] = ["Read", "Glob", "Grep", "Bash"];
    const WIDE: [&str; 6] = ["Read", "Glob", "Grep", "Edit", "Write", "Bash"];
    match phase {
        "plan" => Some(&PLAN),
        "review" => Some(&REVIEW),
        "rescue" => Some(&READ),
        "execute" | "red" | "green" | "refactor" | "maintenance" | "bootstrap" => Some(&WIDE),
        _ => None,
    }
}

/// The `runs.phase` a daemon-launched run of `stage` is born with. A stage named like a walled
/// phase is prefixed, so recording it never changes what the run may do.
pub fn recorded_phase(stage: &str) -> String {
    match phase_tools(stage) {
        Some(_) => format!("stage:{stage}"),
        None => stage.to_owned(),
    }
}

/// Whether a run playing `phase` may make this tool call. The daemon's own MCP tools pass (each is
/// governed by its own scope), and so does the Codex spelling of a tool the phase allows; a phase
/// that is not in [`phase_tools`] has no wall.
pub fn phase_allows_tool(phase: &str, tool: &str, input: &serde_json::Value) -> Result<(), String> {
    let Some(allowed) = phase_tools(phase) else {
        return Ok(());
    };
    if tool.starts_with("mcp__nucleos__") {
        return Ok(());
    }
    let Some(needs) = needs_of(tool, input) else {
        return Err(format!("tool {tool:?} is not one a {phase} phase may use"));
    };
    let granted = |need: &Need| match need {
        Need::Read => allowed.contains(&"Read"),
        Need::Edit => allowed.contains(&"Edit"),
        Need::Write => allowed.contains(&"Write"),
        Need::Shell => allowed.contains(&"Bash"),
        _ => false,
    };
    if needs.iter().all(granted) {
        Ok(())
    } else {
        Err(format!("tool {tool:?} is not allowed in the {phase} phase"))
    }
}

/// The refusal for a call of run `run_id` when the run plays a phase whose wall forbids it, else
/// `None` (no such run, no phase, or the call is allowed). The phase is born with the run row, so
/// a read that fails is not "no phase": it fails closed and refuses until the phase can be read.
pub async fn phase_wall(
    pool: &SqlitePool,
    run_id: i64,
    tool: &str,
    input: &serde_json::Value,
) -> Option<String> {
    let phase: Option<String> = match sqlx::query_scalar("SELECT phase FROM runs WHERE id = ?")
        .bind(run_id)
        .fetch_optional(pool)
        .await
    {
        Ok(row) => row.flatten(),
        Err(error) => {
            tracing::warn!(%error, run_id, "the run's phase could not be read; refusing the call");
            return Some("the run's phase could not be read; refusing until it can".to_owned());
        }
    };
    phase_allows_tool(phase.as_deref()?, tool, input).err()
}

/// Who is asking: the role plus what the declarable permissions need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requester {
    pub role: Role,
    /// The owner's top-level session: no node row, no run, no subagent marker. A tree's root node
    /// has the root role but is not top-level.
    pub top_level: bool,
    /// Depth in the tree; `Some(0)` for the top-level session, `None` when unknown.
    pub depth: Option<i64>,
}

/// Like [`resolve`], with the top-level flag and the depth. Fails closed: a run id or a subagent
/// marker with no readable node is never top-level. A subagent with no usable `agent_id` gets
/// [`most_restricted`] at unknown depth without a lookup, so it never inherits the run's node.
pub async fn resolve_requester(
    pool: &SqlitePool,
    caller: &Caller,
    run_id: Option<i64>,
) -> Requester {
    if caller.subagent && caller.agent_id().is_none() {
        return Requester {
            role: most_restricted(),
            top_level: false,
            depth: None,
        };
    }
    match find_node(pool, caller, run_id).await {
        Some((role, depth)) => Requester {
            role,
            top_level: false,
            depth: Some(depth),
        },
        None => {
            let top_level = run_id.is_none() && !caller.is_subagent();
            Requester {
                role: role_without_node(caller),
                top_level,
                depth: top_level.then_some(0),
            }
        }
    }
}

/// A permission a project declaration may carry: who may use it. Unset fields do not restrict.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Permission {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roles: Option<Vec<Role>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<i64>,
}

impl Permission {
    /// Whether `who` may use what this permission guards. An unknown depth fails a `max_depth`.
    pub fn admits(&self, who: &Requester) -> bool {
        if let Some(roles) = &self.roles
            && !roles.contains(&who.role)
        {
            return false;
        }
        if let Some(max) = self.max_depth {
            return who.depth.is_some_and(|depth| depth <= max);
        }
        true
    }

    /// The rule in words, for a refusal message.
    pub fn who_may(&self) -> String {
        let roles = self.roles.as_ref().map(|roles| {
            let names: Vec<&str> = roles.iter().map(|role| role.as_str()).collect();
            format!("roles {}", names.join(", "))
        });
        let depth = self.max_depth.map(|max| format!("depth <= {max}"));
        match (roles, depth) {
            (Some(roles), Some(depth)) => format!("{roles} at {depth}"),
            (Some(only), None) | (None, Some(only)) => only,
            (None, None) => "any role at any depth".to_owned(),
        }
    }
}

/// An `allowed_roles` column back into a list. Unreadable JSON fails closed: an empty list admits
/// nobody.
pub fn parse_allowed_roles(raw: Option<String>) -> Option<Vec<Role>> {
    let raw = raw?;
    match serde_json::from_str(&raw) {
        Ok(roles) => Some(roles),
        Err(error) => {
            tracing::warn!(%error, "allowed_roles is not valid JSON; admitting nobody");
            Some(Vec::new())
        }
    }
}

/// The permission stored in an `allowed_roles` / `max_depth` column pair.
pub fn permission_from_columns(
    allowed_roles: Option<String>,
    max_depth: Option<i64>,
) -> Permission {
    Permission {
        roles: parse_allowed_roles(allowed_roles),
        max_depth,
    }
}

/// The `allowed_roles` column value for a permission's roles.
pub fn roles_to_column(roles: &Option<Vec<Role>>) -> Option<String> {
    roles
        .as_ref()
        .map(|roles| serde_json::to_string(roles).unwrap_or_else(|_| "[]".to_owned()))
}

/// Only the owner's top-level session may push.
pub fn may_push(who: &Requester) -> bool {
    who.top_level
}

pub const PUSH_REFUSAL: &str = "push is accepted only from the owner's top-level session (IDE, tunnel or terminal); a tree node, a subagent or a daemon run cannot push \u{2014} hand the branch back and the owner pushes it";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_phase_wall_mirrors_its_cockpit_tools() {
        let input = serde_json::json!({});
        for phase in ["plan", "review", "rescue"] {
            assert!(phase_allows_tool(phase, "Read", &input).is_ok(), "{phase}");
            let denied = phase_allows_tool(phase, "Edit", &input).unwrap_err();
            assert!(
                denied.contains(phase) && denied.contains("Edit"),
                "{denied}"
            );
        }
        assert!(phase_allows_tool("plan", "Write", &input).is_ok());
        assert!(phase_allows_tool("plan", "Bash", &input).is_err());
        assert!(phase_allows_tool("review", "Bash", &input).is_ok());
        assert!(phase_allows_tool("review", "Write", &input).is_err());
        assert!(phase_allows_tool("rescue", "Bash", &input).is_err());
        for phase in [
            "execute",
            "red",
            "green",
            "refactor",
            "maintenance",
            "bootstrap",
        ] {
            for tool in ["Read", "Edit", "Write", "Bash"] {
                assert!(
                    phase_allows_tool(phase, tool, &input).is_ok(),
                    "{phase} {tool}"
                );
            }
            assert!(
                phase_allows_tool(phase, "Agent", &input).is_err(),
                "{phase}"
            );
        }
        // Not a phase: no wall. The daemon's own MCP tools pass in every phase.
        assert!(phase_allows_tool("janitor", "Edit", &input).is_ok());
        assert!(phase_allows_tool("rescue", "mcp__nucleos__memory_append", &input).is_ok());
        // Codex spells them differently.
        assert!(phase_allows_tool("review", "shell", &input).is_ok());
        assert!(phase_allows_tool("rescue", "shell", &input).is_err());
    }

    #[tokio::test]
    async fn the_phase_wall_fails_closed_when_the_phase_cannot_be_read() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        pool.close().await;
        let denied = phase_wall(&pool, 1, "Read", &serde_json::json!({})).await;
        assert!(
            denied.is_some_and(|reason| reason.contains("could not be read")),
            "an unreadable phase must refuse the call"
        );
    }

    fn caller(id: Option<&str>, kind: Option<&str>, subagent: bool) -> Caller {
        Caller {
            agent_id: id.map(str::to_owned),
            agent_type: kind.map(str::to_owned),
            subagent,
        }
    }

    #[test]
    fn a_leaf_never_has_more_permission_than_the_root() {
        let root = policy(Role::Root);
        for role in ROLES {
            let held = policy(role);
            // A restriction the root carries, every other role carries too (the conductor fence is
            // the root's division-of-labour rule, and the node fence bounds everyone else's hand work).
            assert!(held.node_fence >= root.node_fence, "{role:?} node fence");
            assert!(held.git_queue >= root.git_queue, "{role:?} git queue");
            // A permission the role holds, the root holds too.
            assert!(
                root.open_children >= held.open_children,
                "{role:?} open children"
            );
        }
        assert!(!policy(Role::Leaf).conductor_fence);
        assert!(!policy(Role::Leaf).open_children);
        // An empty declared permission admits every role: it only ever narrows.
        for role in ROLES {
            let who = Requester {
                role,
                top_level: false,
                depth: Some(1),
            };
            assert!(Permission::default().admits(&who), "{role:?}");
        }
    }

    #[test]
    fn the_table_starts_as_the_behaviour_that_exists_today() {
        assert!(policy(Role::Root).conductor_fence);
        for role in [Role::Orchestrator, Role::Leaf, Role::Reviewer] {
            assert!(!policy(role).conductor_fence, "{role:?}");
        }
        for role in ROLES {
            assert!(
                policy(role).node_fence && policy(role).git_queue,
                "{role:?}"
            );
        }
        assert!(policy(Role::Orchestrator).open_children);
        assert!(!policy(Role::Leaf).open_children && !policy(Role::Reviewer).open_children);
    }

    #[test]
    fn the_most_restricted_role_holds_a_subset_of_every_other_roles_permissions() {
        let low = policy(most_restricted());
        for role in ROLES {
            let held = policy(role);
            assert!(held.open_children >= low.open_children, "{role:?}");
            assert!(low.node_fence >= held.node_fence && low.git_queue >= held.git_queue);
        }
        assert_eq!(ROLES[ROLES.len() - 1], most_restricted());
    }

    #[test]
    fn a_node_row_gives_the_role_and_an_unknown_kind_the_lowest() {
        let owns = vec!["core/src/a/**".to_owned()];
        assert_eq!(role_of_node("root", &[]), Role::Root);
        assert_eq!(role_of_node("orchestrator", &owns), Role::Orchestrator);
        assert_eq!(role_of_node("leaf", &owns), Role::Leaf);
        assert_eq!(role_of_node("leaf", &[]), Role::Reviewer);
        assert_eq!(role_of_node("planner", &owns), most_restricted());
    }

    #[test]
    fn without_a_node_only_a_call_with_no_subagent_marker_is_the_root() {
        assert_eq!(role_without_node(&caller(None, None, false)), Role::Root);
        // Blank fields are not markers.
        assert_eq!(
            role_without_node(&caller(Some(" "), Some(""), false)),
            Role::Root
        );
        // D12: a marker without a usable agent_id is not the root.
        assert_eq!(
            role_without_node(&caller(None, None, true)),
            most_restricted()
        );
        assert_eq!(
            role_without_node(&caller(None, Some("general-purpose"), false)),
            most_restricted()
        );
        assert_eq!(
            role_without_node(&caller(Some("a1"), None, false)),
            most_restricted()
        );
    }

    #[test]
    fn agent_type_is_a_hint_that_never_raises_a_caller_past_a_leaf() {
        assert_eq!(
            role_without_node(&caller(Some("a1"), Some("wf-leaf"), false)),
            Role::Leaf
        );
        for chosen in ["root", "wf-orchestrator", "orchestrator", "wf-reviewer"] {
            let role = role_without_node(&caller(Some("a1"), Some(chosen), false));
            assert_eq!(role, most_restricted(), "{chosen}");
        }
    }

    async fn pool() -> SqlitePool {
        let (state, _) = crate::execution::runs::testkit::test_state_with_runner(
            None,
            crate::state::DEFAULT_RUN_TIMEOUT,
        )
        .await;
        state.pool.clone()
    }

    async fn node(
        pool: &SqlitePool,
        id: &str,
        kind: &str,
        owned: &str,
        agent: Option<&str>,
        run: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, owned_paths, \
             agent_id, run_id, created_at, updated_at) \
             VALUES (?, ?, 0, ?, 't', 'g', 'running', ?, ?, ?, '2026-11-10T00:00:00Z', '2026-11-10T00:00:00Z')",
        )
        .bind(id)
        .bind(id)
        .bind(kind)
        .bind(owned)
        .bind(agent)
        .bind(run)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn the_role_comes_from_the_node_row_and_not_from_the_type_the_caller_chose() {
        let pool = pool().await;
        node(
            &pool,
            "n-leaf",
            "leaf",
            r#"["core/src/a/**"]"#,
            Some("a-leaf"),
            None,
        )
        .await;
        node(&pool, "n-orch", "orchestrator", "[]", Some("a-orch"), None).await;
        node(&pool, "n-rev", "leaf", "[]", None, Some("42")).await;
        // A leaf that names itself an orchestrator stays a leaf.
        let liar = caller(Some("a-leaf"), Some("wf-orchestrator"), false);
        assert_eq!(resolve(&pool, &liar, None).await, Role::Leaf);
        assert_eq!(
            resolve(&pool, &caller(Some("a-orch"), None, false), None).await,
            Role::Orchestrator
        );
        // The run's node, when there is no agent id.
        assert_eq!(
            resolve(&pool, &Caller::default(), Some(42)).await,
            Role::Reviewer
        );
        // An agent id with no node falls to the hint, never to the root.
        assert_eq!(
            resolve(&pool, &caller(Some("unknown"), None, false), None).await,
            most_restricted()
        );
        // Nothing at all: the root.
        assert_eq!(resolve(&pool, &Caller::default(), None).await, Role::Root);
    }

    #[tokio::test]
    async fn a_subagent_with_no_agent_id_does_not_inherit_the_runs_node() {
        let pool = pool().await;
        node(&pool, "n-root", "root", "[]", None, Some("7")).await;
        let sub = caller(None, None, true);

        assert_eq!(resolve(&pool, &sub, Some(7)).await, most_restricted());
        assert_eq!(
            resolve_requester(&pool, &sub, Some(7)).await,
            Requester {
                role: most_restricted(),
                top_level: false,
                depth: None
            }
        );
        // The run's own call still gets the run's node.
        assert_eq!(
            resolve(&pool, &Caller::default(), Some(7)).await,
            Role::Root
        );
    }

    async fn node_at(pool: &SqlitePool, id: &str, kind: &str, depth: i64, agent: Option<&str>) {
        node(pool, id, kind, r#"["a/**"]"#, agent, None).await;
        sqlx::query("UPDATE work_nodes SET depth = ? WHERE id = ?")
            .bind(depth)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_requester_is_top_level_only_with_no_node_run_or_subagent_marker() {
        let pool = pool().await;
        node_at(&pool, "r1", "root", 0, Some("a-root")).await;
        node_at(&pool, "l2", "leaf", 2, Some("a-leaf2")).await;

        let top = resolve_requester(&pool, &Caller::default(), None).await;
        assert_eq!(
            top,
            Requester {
                role: Role::Root,
                top_level: true,
                depth: Some(0)
            }
        );
        assert!(may_push(&top));

        let root_node = resolve_requester(&pool, &caller(Some("a-root"), None, false), None).await;
        assert_eq!(root_node.role, Role::Root);
        assert!(!root_node.top_level && !may_push(&root_node));

        let run = resolve_requester(&pool, &Caller::default(), Some(99)).await;
        assert!(!run.top_level && run.depth.is_none());
        let sub = resolve_requester(&pool, &caller(None, None, true), None).await;
        assert!(!sub.top_level && sub.depth.is_none());

        let leaf = resolve_requester(&pool, &caller(Some("a-leaf2"), None, false), None).await;
        assert_eq!(
            (leaf.role, leaf.depth, leaf.top_level),
            (Role::Leaf, Some(2), false)
        );
    }

    fn who(role: Role, depth: Option<i64>) -> Requester {
        Requester {
            role,
            top_level: false,
            depth,
        }
    }

    #[test]
    fn a_permission_admits_by_role_and_depth_and_fails_closed_on_unknown_depth() {
        let by_role = Permission {
            roles: Some(vec![Role::Root, Role::Orchestrator]),
            max_depth: None,
        };
        assert!(by_role.admits(&who(Role::Orchestrator, None)));
        assert!(!by_role.admits(&who(Role::Leaf, Some(0))));

        let by_depth = Permission {
            roles: None,
            max_depth: Some(1),
        };
        assert!(by_depth.admits(&who(Role::Leaf, Some(1))));
        assert!(!by_depth.admits(&who(Role::Leaf, Some(2))));
        assert!(!by_depth.admits(&who(Role::Root, None)));

        assert!(Permission::default().admits(&who(Role::Reviewer, None)));
        let both = Permission {
            roles: Some(vec![Role::Root, Role::Orchestrator]),
            max_depth: Some(1),
        };
        assert_eq!(both.who_may(), "roles root, orchestrator at depth <= 1");
    }

    #[test]
    fn roles_round_trip_through_text_and_serde() {
        for role in ROLES {
            assert_eq!(Role::parse(role.as_str()), Some(role));
        }
        assert_eq!(Role::parse("admin"), None);
        let json = serde_json::to_string(&Permission {
            roles: Some(vec![Role::Leaf]),
            max_depth: None,
        })
        .unwrap();
        assert_eq!(json, r#"{"roles":["leaf"]}"#);
    }

    #[test]
    fn leaf_may_shell_and_edit_but_not_open_children() {
        let none = serde_json::json!({});
        for tool in [
            "Read",
            "Glob",
            "Grep",
            "Edit",
            "Write",
            "Bash",
            "PowerShell",
            "shell",
            "mcp__nucleos__node_update",
            "mcp__nucleos__node_close",
        ] {
            assert!(role_allows_tool(Role::Leaf, tool, &none).is_ok(), "{tool}");
        }
        for tool in [
            "Agent",
            "mcp__nucleos__tree_branch_start",
            "mcp__nucleos__create_run",
        ] {
            let err = role_allows_tool(Role::Leaf, tool, &none).unwrap_err();
            assert!(err.contains(tool), "{err}");
        }
        assert!(role_allows_tool(Role::Reviewer, "Read", &none).is_ok());
        assert!(role_allows_tool(Role::Reviewer, "Write", &none).is_err());
    }

    #[test]
    fn orchestrator_may_write_but_not_edit_or_shell() {
        let none = serde_json::json!({});
        for role in [Role::Orchestrator, Role::Root] {
            for tool in [
                "Read",
                "Write",
                "Agent",
                "mcp__nucleos__tree_launch",
                "mcp__nucleos__tree_branch_start",
                "mcp__nucleos__create_run",
                "mcp__nucleos__node_open",
                "mcp__nucleos__node_close",
                "mcp__nucleos__record",
                "mcp__nucleos__verify",
                "mcp__nucleos__verify_status",
            ] {
                assert!(
                    role_allows_tool(role, tool, &none).is_ok(),
                    "{role:?} {tool}"
                );
            }
            for tool in ["Edit", "Bash", "shell", "PowerShell"] {
                assert!(
                    role_allows_tool(role, tool, &none).is_err(),
                    "{role:?} {tool}"
                );
            }
        }
    }

    #[test]
    fn patch_files_reads_every_header() {
        let patch = serde_json::json!({"command": "*** Begin Patch
*** Add File: a.md
+x
*** Update File: b.rs
*** Move to: c.rs
*** Delete File: d
*** End Patch"});
        assert_eq!(
            patch_files(&patch),
            vec![
                ("a.md".to_owned(), true),
                ("b.rs".to_owned(), false),
                ("c.rs".to_owned(), true),
                ("d".to_owned(), false),
            ]
        );
    }

    #[test]
    fn apply_patch_counts_as_edit() {
        let update = serde_json::json!({
            "input": "*** Begin Patch\n*** Update File: a.rs\n@@\n-x\n+y\n*** End Patch"
        });
        let add = serde_json::json!("*** Begin Patch\n*** Add File: b.rs\n+x\n*** End Patch");
        assert!(role_allows_tool(Role::Leaf, "apply_patch", &update).is_ok());
        assert!(role_allows_tool(Role::Orchestrator, "apply_patch", &update).is_err());
        assert!(role_allows_tool(Role::Orchestrator, "apply_patch", &add).is_ok());
        assert!(role_allows_tool(Role::Reviewer, "apply_patch", &add).is_err());
        let mixed = serde_json::json!({"input": "*** Add File: b\n+x\n*** Delete File: c"});
        assert!(role_allows_tool(Role::Orchestrator, "apply_patch", &mixed).is_err());
        assert!(role_allows_tool(Role::Leaf, "apply_patch", &serde_json::json!({})).is_err());
    }

    #[test]
    fn an_unknown_tool_is_refused_with_its_name() {
        for role in ROLES {
            let err = role_allows_tool(role, "WebFetch", &serde_json::json!({})).unwrap_err();
            assert!(err.contains("WebFetch"), "{err}");
        }
    }

    #[test]
    fn a_recorded_stage_walls_nothing() {
        for stage in crate::engines::choice::PHASES.iter().chain(&[
            "implement",
            "replan",
            "resolve",
            "stage:plan",
        ]) {
            let phase = recorded_phase(stage);
            assert!(phase_tools(&phase).is_none(), "{stage} -> {phase}");
        }
        assert_eq!(recorded_phase("implement"), "implement");
        assert_eq!(recorded_phase("review"), "stage:review");
    }
}
