//! The one builder of every prompt a tree run is given (spec "harness por modelo", F0(b)).
//!
//! Every launch path and every suffix goes through [`build_node_prompt`], which returns the text
//! together with the list of harness blocks it carries and the harness version. `model` and `engine`
//! are only carried: no text branches on them, and an unknown model gets the full profile, which is
//! today the only one.

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::node_run::{
    CLAIM_TICKET, CLAIM_TICKET_LEAF, DONE_RULES, FORMAT_RULES, LEAF_READING_RULES, LEAF_TOO_LARGE,
    ORCHESTRATOR_READING_RULES, RED_EXPECTED_RULE, TICKET_RULES, report_format,
};

/// The first line of every node prompt, the root's included, and the marker that makes the node
/// prompt a no-op on a stored prompt.
pub(super) const HEADLESS_PREAMBLE: &str = "You are a headless node of a tree: ignore conductor routing, `manual:`, `/compact` and `wait_advice`; this prompt and your cockpit are your instructions.";

/// The version of the harness text. Bump it when a block's text or the block set changes.
pub(crate) const HARNESS_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Role {
    Root,
    Orchestrator,
    Leaf,
    Decider,
    Unknown,
}

impl Role {
    /// The role of a `work_nodes.kind`: anything that is neither a leaf nor an orchestrator is the
    /// root.
    pub(crate) fn from_kind(kind: &str) -> Self {
        if kind == crate::work_nodes::KIND_LEAF {
            Self::Leaf
        } else if kind == crate::work_nodes::KIND_ORCHESTRATOR {
            Self::Orchestrator
        } else {
            Self::Root
        }
    }

    fn instructions_key(self) -> &'static str {
        match self {
            Self::Leaf => "leaf",
            Self::Orchestrator => "orchestrator",
            Self::Root | Self::Decider | Self::Unknown => "root",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LaunchKind {
    Initial,
    Relaunch,
    Fix,
    Rescue,
    Wrap,
    Escalation,
    Resolver,
    DecisionAnswer,
    VerifyWake,
    FinalFix,
}

/// One harness block, named by the sentence that opens it. The serialized names are stable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BlockId {
    Preamble,
    NodeIdentity,
    DoneRules,
    ReportFormat,
    TicketRules,
    FormatRules,
    RedExpected,
    LeafReading,
    OrchestratorReading,
    RoleInstructions,
    Autonomy,
    RootProtocol,
    RootIds,
    DecisionRun,
    NestedOrchestrator,
    SessionKept,
    SessionInterrupted,
    OwnerSays,
    DecisionAnswer,
    GateFix,
    Rescue,
    LastRescue,
    ResolveConflict,
    WrapHandoff,
    Diagnose,
    DecisionSelf,
    SiblingLanded,
    PrerequisiteMet,
    BaseCaughtUp,
    FinalVerifyRed,
    FinalVerifyUnmeasured,
    VerifyVerdict,
}

/// A built prompt and its harness profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BuiltPrompt {
    pub text: String,
    /// The blocks the text carries, in the order they appear in it.
    pub blocks: Vec<BlockId>,
    pub harness_version: u32,
}

/// What the text is made of.
pub(crate) enum Body<'a> {
    /// A node's launch prompt. A task already opening with the preamble (a stored prompt) is
    /// returned as it is.
    Node {
        node_id: &'a str,
        root_id: &'a str,
        tree_job_id: &'a str,
        task: &'a str,
        report_file: Option<&'a Path>,
        spec_path: Option<&'a str>,
    },
    /// A message that only needs the preamble, unless it already opens with it.
    Headless { message: &'a str },
    /// The root run's prompt.
    Root {
        goal: &'a str,
        root_node_id: &'a str,
        job_id: &'a str,
    },
    /// A decision run's prompt.
    Decision {
        goal: &'a str,
        node_id: &'a str,
        branch_state: &'a str,
        question: &'a str,
        spec_path: Option<&'a str>,
        context: &'a str,
    },
    /// A nested orchestrator's task, told what it is first.
    Nested { preamble: &'a str, prompt: &'a str },
    /// A stored prompt with a suffix appended.
    Appended { stored: &'a str, suffix: &'a str },
    /// A stored prompt with what the owner said.
    OwnerSays { stored: &'a str, text: &'a str },
    /// A stored prompt with a question the node asked and its answer.
    Answered {
        stored: &'a str,
        question: &'a str,
        answer: &'a str,
    },
    /// The continuation of a session that keeps its context, with a suffix.
    SessionKept { suffix: &'a str },
    /// A text whose wording belongs to its domain module (a suffix, a verdict).
    Text(String),
}

pub(crate) struct PromptCtx<'a> {
    pub role: Role,
    pub kind: LaunchKind,
    pub model: Option<&'a str>,
    pub engine: Option<&'a str>,
    pub body: Body<'a>,
}

impl<'a> PromptCtx<'a> {
    pub(crate) fn new(role: Role, kind: LaunchKind, body: Body<'a>) -> Self {
        Self {
            role,
            kind,
            model: None,
            engine: None,
            body,
        }
    }
}

/// A domain module's suffix or message, passed through the builder unchanged. The words stay with
/// the module that knows why they are said.
pub(crate) fn suffix(kind: LaunchKind, text: String) -> String {
    build_node_prompt(PromptCtx::new(Role::Unknown, kind, Body::Text(text))).text
}

/// Whether `prompt` already carries the builder's marker: a stored prompt, launched again.
pub(crate) fn is_built(prompt: &str) -> bool {
    prompt.starts_with(HEADLESS_PREAMBLE)
}

/// Builds the text of one launch. The only way a tree run's prompt or suffix is composed.
pub(crate) fn build_node_prompt(ctx: PromptCtx<'_>) -> BuiltPrompt {
    tracing::trace!(
        role = ?ctx.role,
        kind = ?ctx.kind,
        model = ?ctx.model,
        engine = ?ctx.engine,
        "building a tree prompt"
    );
    let text = match ctx.body {
        Body::Node {
            node_id,
            root_id,
            tree_job_id,
            task,
            report_file,
            spec_path,
        } => node_text(
            ctx.role,
            node_id,
            root_id,
            tree_job_id,
            task,
            report_file,
            spec_path,
        ),
        Body::Headless { message } => {
            if message.starts_with(HEADLESS_PREAMBLE) {
                message.to_owned()
            } else {
                format!("{HEADLESS_PREAMBLE}\n\n{message}")
            }
        }
        Body::Root {
            goal,
            root_node_id,
            job_id,
        } => root_text(goal, root_node_id, job_id),
        Body::Decision {
            goal,
            node_id,
            branch_state,
            question,
            spec_path,
            context,
        } => decision_text(goal, node_id, branch_state, question, spec_path, context),
        Body::Nested { preamble, prompt } => format!("{preamble}\n\n{prompt}"),
        Body::Appended { stored, suffix } => format!("{stored}{suffix}"),
        Body::OwnerSays { stored, text } => format!("{stored}\n\nThe owner says: {text}"),
        Body::Answered {
            stored,
            question,
            answer,
        } => format!("{stored}\n\nYou asked the owner: {question}\nThe owner answered: {answer}"),
        Body::SessionKept { suffix } => format!(
            "{}\n\n{}",
            super::relaunch::SESSION_KEPT_PROMPT,
            suffix.trim()
        ),
        Body::Text(text) => text,
    };
    BuiltPrompt {
        blocks: blocks_of(&text),
        text,
        harness_version: HARNESS_VERSION,
    }
}

fn node_text(
    role: Role,
    node_id: &str,
    root_id: &str,
    tree_job_id: &str,
    task: &str,
    report_file: Option<&Path>,
    spec_path: Option<&str>,
) -> String {
    if task.starts_with(HEADLESS_PREAMBLE) {
        return task.to_owned();
    }
    // A node outside any tree job has no id to name.
    let leaf = role == Role::Leaf;
    let job_line = if tree_job_id.is_empty() || leaf {
        String::new()
    } else {
        format!(
            " Its tree job id is {tree_job_id}: when you call tree_branch_start, pass `id` = {tree_job_id} (the tree job id, not a node id) and `node_id` = {node_id}."
        )
    };
    let report = report_format(node_id, root_id, report_file);
    let size_rule = if leaf {
        LEAF_TOO_LARGE.to_owned()
    } else {
        "If the work is too large for this node, split it with the tree_branch_start tool (a leaf run cannot open children with node_open; an orchestrator opens only its own).".to_owned()
    };
    let ticket_rules = if leaf {
        TICKET_RULES.replace(CLAIM_TICKET, CLAIM_TICKET_LEAF)
    } else {
        TICKET_RULES.to_owned()
    };
    let (reading_rules, red_rule) = if leaf {
        (LEAF_READING_RULES, format!("\n\n{RED_EXPECTED_RULE}"))
    } else {
        (ORCHESTRATOR_READING_RULES, String::new())
    };
    let autonomy = super::autonomy_rules::autonomy_block(spec_path);
    // The engine-neutral role block, in the stable part before the task.
    let role_block = crate::phase_prompt::role_instructions(role.instructions_key())
        .map(|text| format!("\n\n{text}"))
        .unwrap_or_default();
    let report_where = match report_file {
        Some(path) => format!(
            "Write the handoff file at `{}` with the Write tool (the daemon allows exactly that path; it is outside your worktree, so nothing of it is committed) and pass the same absolute path as handoff_path.",
            path.display()
        ),
        None => "Write the handoff file as `.nucleos-report.md` in your worktree (your current directory; the daemon keeps it out of git, so do not commit it) and pass its absolute path as handoff_path.".to_owned(),
    };
    format!(
        "{HEADLESS_PREAMBLE}

You are the agent for NucleOS tree node {node_id}.{job_line} {size_rule} Finish by writing a handoff file and calling `node_close({{id: \"{node_id}\", status, summary, handoff_path: \"<the report file you wrote>\"}})`. {report_where}

{DONE_RULES}

{report}

{ticket_rules}

{FORMAT_RULES}{red_rule}

{reading_rules}{role_block}

{autonomy}

{task}"
    )
}

/// The goal, then the protocol, then the ids the report header needs.
fn root_text(goal: &str, root_node_id: &str, job_id: &str) -> String {
    let root_protocol = super::root::ROOT_PROTOCOL;
    format!(
        "{}\n\n{}\n\n{root_protocol}\n\n{}\n\n{}\n\n{}\n\n{}\n\nYour Node ID and your Root ID are both {}. The tree job id is {}: pass it as `id` to `tree_branch_start` (not your Node ID), with your Node ID as `node_id`.",
        HEADLESS_PREAMBLE,
        goal,
        TICKET_RULES,
        FORMAT_RULES,
        ORCHESTRATOR_READING_RULES,
        super::autonomy_rules::autonomy_block(
            super::autonomy_rules::spec_path_from_goal(goal).as_deref()
        ),
        root_node_id,
        job_id
    )
}

fn decision_text(
    goal: &str,
    node_id: &str,
    branch_state: &str,
    question: &str,
    spec_path: Option<&str>,
    context: &str,
) -> String {
    let spec = super::autonomy_rules::spec_line(spec_path);
    let question = super::decision_kind::strip_tag(question);
    let preamble = HEADLESS_PREAMBLE;
    let mandate = super::auto_default::MANDATE;
    format!(
        "{preamble}\n\nYou are the orchestrator of a NucleOS tree, deciding for the owner. \
         Standing mandate: {mandate}.\n\nTree goal: {goal}\n{spec}\nNode: {node_id}\nBranch state: {branch_state}\n\n\
         {context}Question the tree is stuck on:\n{question}\n\n\
         Answer from the spec and repo state. Do not edit anything. Reply with the answer only: a \
         short, concrete instruction for the node, no preamble. Only reply OWNER (the single word, \
         then one line saying why) if the answer would change the spec's scope, needs an \
         irreversible outward action, or edits a governance file (nucleos.tests.yaml, \
         scripts/gates.sh, core/Cargo.toml, a bundle skill). A prerequisite that lives on a sibling \
         branch that has not landed is not the owner's: tell the node to wait for that branch, not \
         to reimplement it. Tests red outside the node's diff are pre-existing: tell it to \
         continue."
    )
}

/// The sentences that open each block; a block is present when one of its markers is in the text.
fn block_markers() -> Vec<(BlockId, String)> {
    use BlockId as B;
    let opening = |rules: &str| {
        rules
            .split_once(". ")
            .map_or(rules, |(first, _)| first)
            .to_owned()
    };
    let mut markers = vec![
        (B::Preamble, HEADLESS_PREAMBLE.to_owned()),
        (B::DoneRules, DONE_RULES.to_owned()),
        (B::TicketRules, opening(TICKET_RULES)),
        (B::FormatRules, FORMAT_RULES.to_owned()),
        (B::RedExpected, RED_EXPECTED_RULE.to_owned()),
        (B::LeafReading, LEAF_READING_RULES.to_owned()),
        (
            B::OrchestratorReading,
            ORCHESTRATOR_READING_RULES.to_owned(),
        ),
        (
            B::Autonomy,
            super::autonomy_rules::AUTONOMY_RULES.to_owned(),
        ),
        (B::RootProtocol, super::root::ROOT_PROTOCOL.to_owned()),
        (
            B::SessionKept,
            super::relaunch::SESSION_KEPT_PROMPT.to_owned(),
        ),
        (
            B::SessionInterrupted,
            super::relaunch::CONTINUE_PROMPT.to_owned(),
        ),
    ];
    for key in ["leaf", "orchestrator", "root"] {
        if let Some(text) = crate::phase_prompt::role_instructions(key) {
            markers.push((B::RoleInstructions, text));
        }
    }
    for (block, sentence) in [
        (B::NodeIdentity, "You are the agent for NucleOS tree node "),
        (B::ReportFormat, "in this shape. The daemon checks it"),
        (B::RootIds, "Your Node ID and your Root ID are both "),
        (B::DecisionRun, "deciding for the owner. Standing mandate: "),
        (B::NestedOrchestrator, "You are an orchestrator at depth "),
        (B::OwnerSays, "\n\nThe owner says: "),
        (B::DecisionAnswer, "\nThe owner answered: "),
        (
            B::GateFix,
            "The gate failed on your branch with these findings:",
        ),
        (B::Rescue, "Your previous run ended "),
        (B::LastRescue, "This is the last automatic rescue run"),
        (B::ResolveConflict, "This is a resolve-conflict run: "),
        (B::WrapHandoff, "\n\nContinue from the handoff at "),
        (B::Diagnose, "This is a diagnose run: "),
        (B::DecisionSelf, "You are the tree's own decision run: "),
        (B::SiblingLanded, "you waited for has landed. "),
        (B::PrerequisiteMet, "; continue with your open items. "),
        (
            B::BaseCaughtUp,
            "The daemon merged the integration branch into your branch",
        ),
        (
            B::FinalVerifyRed,
            "The final verify of the integrated tip of this tree is red",
        ),
        (
            B::FinalVerifyUnmeasured,
            "The final verify of the integrated tip of this tree could not be measured",
        ),
        (
            B::VerifyVerdict,
            "it is the verdict of the verification you asked for",
        ),
    ] {
        markers.push((block, sentence.to_owned()));
    }
    markers
}

/// The harness blocks `text` carries, ordered by where each first appears. Read off the text so a
/// stored prompt relaunched with suffixes reports the same profile as a fresh one.
pub(crate) fn blocks_of(text: &str) -> Vec<BlockId> {
    let mut found: Vec<(usize, BlockId)> = Vec::new();
    for (block, marker) in block_markers() {
        let Some(at) = text.find(&marker) else {
            continue;
        };
        match found.iter_mut().find(|(_, held)| *held == block) {
            Some(held) => held.0 = held.0.min(at),
            None => found.push((at, block)),
        }
    }
    found.sort_by_key(|(at, _)| *at);
    found.into_iter().map(|(_, block)| block).collect()
}

#[cfg(test)]
mod tests;
