//! The project's shared memory and decisions: append an entry, list the live ones. See
//! `central/context/api.rs` for the other half. `memory.md` and `decisions.md` are generated from
//! these entries, so an agent writes them only through these tools.

use super::*;

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct MemoryAppendParams {
    /// The topic from the memory file's closed vocabulary: one word, no brackets or spaces.
    pub(super) topic: String,
    /// The fact, on one line (no line break).
    pub(super) body: String,
    /// Ids (from `context_list`) of the entries this one replaces. A correction is an append that
    /// supersedes the line it fixes.
    pub(super) supersedes: Option<Vec<String>>,
    /// The worktree the task runs in, as an absolute path. Required outside a job node.
    pub(super) worktree: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct DecisionAppendParams {
    /// What was decided, on one line.
    pub(super) decision: String,
    /// Why, on one line.
    pub(super) why: String,
    /// What follows from it, on one line.
    pub(super) consequence: String,
    /// The conditions under which to revisit it, on one line.
    pub(super) revisit: String,
    /// Ids (from `context_list`) of the decisions this one replaces.
    pub(super) supersedes: Option<Vec<String>>,
    /// The worktree the task runs in, as an absolute path. Required outside a job node.
    pub(super) worktree: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct ContextListParams {
    /// "memory" or "decision".
    pub(super) kind: String,
    /// Only the entries of this topic.
    pub(super) topic: Option<String>,
    /// The worktree the task runs in, as an absolute path. Required outside a job node.
    pub(super) worktree: Option<String>,
}

#[tool_router(router = context_tools, vis = "pub(super)")]
impl NucleosTools {
    #[tool(
        description = "Add one fact to the project's memory (memory.md is generated from these \
                       entries; never edit the file). topic is one word from the closed \
                       vocabulary; body is one line. To correct or merge facts, pass the ids you \
                       replace in supersedes (find them with context_list). Returns {entry_id}."
    )]
    pub(super) async fn memory_append(
        &self,
        Parameters(MemoryAppendParams {
            topic,
            body,
            supersedes,
            worktree,
        }): Parameters<MemoryAppendParams>,
    ) -> String {
        self.context_call(
            worktree,
            serde_json::json!({
                "op": "memory_append", "topic": topic, "body": body, "supersedes": supersedes
            }),
        )
        .await
    }

    #[tool(
        description = "Record one architecture decision (decisions.md is generated from these \
                       entries; never edit the file). Each of decision, why, consequence and \
                       revisit is one line; the tool writes the dated block. To replace a decision, \
                       pass its id in supersedes (find it with context_list). Returns {entry_id}."
    )]
    pub(super) async fn decision_append(
        &self,
        Parameters(DecisionAppendParams {
            decision,
            why,
            consequence,
            revisit,
            supersedes,
            worktree,
        }): Parameters<DecisionAppendParams>,
    ) -> String {
        self.context_call(
            worktree,
            serde_json::json!({
                "op": "decision_append", "decision": decision, "why": why,
                "consequence": consequence, "revisit": revisit, "supersedes": supersedes
            }),
        )
        .await
    }

    #[tool(
        description = "List the live (not superseded) memory or decision entries of the project: \
                       [{entry_id, topic, body, created_at}], oldest first. Use it to find the ids \
                       a correction or a consolidation supersedes."
    )]
    pub(super) async fn context_list(
        &self,
        Parameters(ContextListParams {
            kind,
            topic,
            worktree,
        }): Parameters<ContextListParams>,
    ) -> String {
        self.context_call(
            worktree,
            serde_json::json!({ "op": "list", "kind": kind, "topic": topic }),
        )
        .await
    }
}

impl NucleosTools {
    /// One call to the daemon, fenced like `record`: the worktree box acts only on its own.
    async fn context_call(&self, worktree: Option<String>, mut body: serde_json::Value) -> String {
        let worktree = match worktree_for_call(&self.served, worktree.as_deref()) {
            Ok(worktree) => worktree,
            Err(error) => return json_result::<serde_json::Value>(Err(error)),
        };
        body["worktree"] = serde_json::json!(worktree);
        json_result(self.client.context_call(&body).await)
    }
}
