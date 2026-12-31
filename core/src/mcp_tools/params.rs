//! The parameter structs each tool deserialises its arguments into.

use super::*;

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct RunParams {
    pub(super) project_id: String,
    pub(super) prompt: String,
    /// The phase this run plays: plan, execute, review, rescue, maintenance, bootstrap, red, green
    /// or refactor. Resolves the engine through the project's engine choice; plan, review and
    /// rescue run read-only where the engine can enforce it.
    #[serde(default)]
    pub(super) phase: Option<String>,
    /// The engine to run on: `"<runner>"`, `"<runner>/<model>"` or `{runner, model, effort}`. A pin
    /// has no fallback: only that engine may run it.
    #[serde(default)]
    pub(super) engine: Option<crate::engines::choice::EngineSpec>,
    /// The run that asked for this one. Defaults to the calling run, so the Fleet shows this run
    /// as its child.
    #[serde(default)]
    pub(super) parent_run_id: Option<i64>,
    /// Filled in by the NucleOS hook. Leave empty.
    pub(super) session_id: Option<String>,
}

/// The body of `POST /trees`, field for field (`TreeBody` in `tree_job/http.rs`).
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct TreeLaunchParams {
    /// Your own id for the job; launching it again replays the stored one.
    pub(super) id: String,
    pub(super) goal: String,
    /// Required. A short name for the tree, in plain language for the owner (max 120 characters).
    pub(super) title: String,
    /// Required. What the tree is for, in plain language for the owner (max 300 characters).
    pub(super) purpose: String,
    pub(super) feature_branch: String,
    pub(super) project_root: String,
    /// Optional: the daemon finds the project registered with `project_root` when it is omitted.
    pub(super) project_id: Option<String>,
    pub(super) contract: Option<String>,
    pub(super) dirty_owner_files: Option<Vec<String>>,
    /// `integration` (the default here) lands the finished work into the project's integration
    /// branch; `hold` leaves it on `feature_branch` for the owner to land.
    pub(super) land: Option<String>,
    /// id of the tree that must land before this one starts
    pub(super) after: Option<String>,
    /// The engine every node runs on. A runner name pins every node of the tree to it; an object
    /// pins per role (`root`, `orchestrator`, `leaf`, or `all`). A pin has no fallback: a node whose
    /// engine cannot take its run fails with the reason.
    #[serde(default)]
    pub(super) engine: Option<crate::engines::choice::EngineArg>,
    /// Owner VIP lane: start now, ahead of every queue.
    #[serde(default)]
    pub(super) priority: Option<bool>,
    /// Start at the front of the pending queue (rank ahead of the waiting trees of its lane).
    #[serde(default)]
    pub(super) front: Option<bool>,
    /// Filled in by the NucleOS hook. Leave empty.
    pub(super) session_id: Option<String>,
}

/// What `tree_launch` sends when the caller names no landing mode: a tree carries the work to the
/// end, so the conductor's tree lands unless asked to hold. Sent explicitly, because the route's own
/// default stays `hold` (a body that does not say so never moves master).
pub(super) const TREE_LAUNCH_DEFAULT_LAND: &str = "integration";

impl TreeLaunchParams {
    /// The `POST /trees` body, with `land` filled in when the caller left it out.
    pub(super) fn into_body(self) -> serde_json::Value {
        let land = self
            .land
            .filter(|land| !land.trim().is_empty())
            .unwrap_or_else(|| TREE_LAUNCH_DEFAULT_LAND.to_owned());
        serde_json::json!({
            "id": self.id,
            "goal": self.goal,
            "title": self.title,
            "purpose": self.purpose,
            "feature_branch": self.feature_branch,
            "project_root": self.project_root,
            "project_id": self.project_id,
            "contract": self.contract,
            "dirty_owner_files": self.dirty_owner_files,
            "land": land,
            "after": self.after,
            "engine": self.engine,
            "priority": self.priority.unwrap_or(false),
            "front": self.front.unwrap_or(false),
            "launching_session_id": self.session_id,
        })
    }
}

/// Keeps an explicit JSON `null` apart from an absent key: `Some(None)` is null.
fn present_or_null<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    <Option<T> as serde::Deserialize>::deserialize(d).map(Some)
}

/// The body of `PATCH /trees/{id}`, with the job id lifted out into the path. Only the fields the
/// caller names are sent.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct TreeUpdateParams {
    /// The tree job to change.
    pub(super) id: String,
    /// Owner VIP lane on or off.
    #[serde(default)]
    pub(super) priority: Option<bool>,
    /// id of the tree that must land before this one starts; null clears it.
    #[serde(default, deserialize_with = "present_or_null")]
    pub(super) after: Option<Option<String>>,
    /// `integration` lands the finished work into the integration branch; `hold` leaves it on the
    /// feature branch.
    #[serde(default)]
    pub(super) land: Option<String>,
    /// The engine every node runs on, same shape as `tree_launch`'s `engine`.
    #[serde(default)]
    pub(super) engine: Option<crate::engines::choice::EngineArg>,
    /// A short name for the tree (max 120 characters).
    #[serde(default)]
    pub(super) title: Option<String>,
    /// What the tree is for (max 300 characters).
    #[serde(default)]
    pub(super) purpose: Option<String>,
}

impl TreeUpdateParams {
    /// The `PATCH /trees/{id}` body: only the fields that were given; `after: null` is kept.
    pub(super) fn into_body(self) -> serde_json::Value {
        let mut body = serde_json::Map::new();
        if let Some(v) = self.priority {
            body.insert("priority".into(), v.into());
        }
        if let Some(v) = self.after {
            body.insert("after".into(), serde_json::json!(v));
        }
        if let Some(v) = self.land {
            body.insert("land".into(), v.into());
        }
        if let Some(v) = self.engine {
            body.insert("engine".into(), serde_json::json!(v));
        }
        if let Some(v) = self.title {
            body.insert("title".into(), v.into());
        }
        if let Some(v) = self.purpose {
            body.insert("purpose".into(), v.into());
        }
        serde_json::Value::Object(body)
    }
}

/// `tree_queue_move`: the waiting tree and where it goes in the pending queue.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct TreeQueueMoveParams {
    /// The waiting tree job to move.
    pub(super) id: String,
    /// `"front"`, `"back"` or a 0-based position in the queue (an integer).
    pub(super) to: serde_json::Value,
}

/// `tree_status`: the tree job, how much to answer, and optionally one node.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct TreeStatusParams {
    /// The tree job id it was launched with.
    pub(super) id: String,
    /// "summary" (default): a bounded answer. "full": the whole job, uncapped.
    #[serde(default)]
    pub(super) detail: Option<String>,
    /// Answer only the branch bound to this node id (or named this), finished or not.
    #[serde(default)]
    pub(super) node_id: Option<String>,
}

/// `get_run`: the run, and how much to answer.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct RunGetParams {
    pub(super) id: i64,
    /// "summary" (default): id, status, timestamps, outcome, long text cut. "full": the whole run.
    #[serde(default)]
    pub(super) detail: Option<String>,
}

/// The body of `POST /trees/{id}/abandon`, with the job id lifted out into the path.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct TreeAbandonParams {
    /// The tree job to abandon.
    pub(super) id: String,
    /// Why the job is abandoned: a short sentence, kept on the job and on every branch it drops.
    pub(super) reason: String,
    /// Abandon even though branches are at work; they are left as they are. Absent is false.
    pub(super) force: Option<bool>,
}

/// The body of `POST /trees/{id}/pending-rebase`, with the job id lifted out into the path.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct TreePendingRebaseParams {
    /// The tree job that holds the pending start.
    pub(super) id: String,
    /// The branch whose start is pending.
    pub(super) branch: String,
    /// The new base: another branch of the tree, or null (or absent) for the tree's feature branch.
    pub(super) base: Option<String>,
    /// Why the base changes: a short sentence, kept in the start log.
    pub(super) reason: String,
}

/// The body of `POST /trees/{id}/merge-base`, with the job id lifted out into the path.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct TreeMergeBaseParams {
    /// The tree job the branch belongs to.
    pub(super) id: String,
    /// The branch (as `tree_status` names it) that should take its current base.
    pub(super) branch: String,
}

/// The body of `POST /tree-decisions/{id}/answer`, with the decision id lifted out into the path.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct DecisionAnswerParams {
    /// The decision to answer (`d-…`, as `decision_list` or `tree_status` shows it).
    pub(super) id: String,
    /// The answer: it is handed to the parked branch's node when it resumes.
    #[serde(default)]
    pub(super) answer: String,
    /// Drop the branch parked on the decision instead of resuming it (the answer is then optional).
    #[serde(default)]
    pub(super) drop: bool,
    /// Paths to add to the `paths` of the branch parked on a path-fence refusal, so the merge is
    /// retried with them allowed. Absent or empty widens nothing: then only an answer whose text
    /// starts with `widen` widens, and any other answer leaves the fence unchanged.
    #[serde(default)]
    pub(super) widen: Option<Vec<String>>,
}

/// The query of `GET /tree-decisions`.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct DecisionListParams {
    /// Only the decisions of this tree job. Absent is every tree.
    pub(super) tree_id: Option<String>,
    /// `open` (the default) or `answered`; `all` lists both.
    pub(super) status: Option<String>,
    /// Page size: the newest `limit` decisions (default 100, at most 500).
    pub(super) limit: Option<i64>,
    /// The id of the oldest decision already seen: the page holds the ones before it.
    pub(super) before: Option<String>,
}

/// The body of `POST /trees/{id}/branch_start`, with the job id lifted out into the path.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct TreeBranchStartParams {
    /// The tree job the branch belongs to.
    pub(super) id: String,
    /// The branch's name: letters, digits, `.`, `_` and `-`. Starting the same name again replays.
    pub(super) name: String,
    pub(super) goal: String,
    /// The paths the branch may write, as globs.
    pub(super) owned_paths: Vec<String>,
    /// What the branch's agent is told to do.
    pub(super) prompt: String,
    /// The branch's layer; absent is `code`. `docs` takes only docs paths and builds nothing.
    pub(super) layer: Option<String>,
    /// A branch of this tree this one is based on; it opens once that one is merged. Only for a
    /// part that imports or calls code the base creates; say which symbol in `base_reason`.
    pub(super) base: Option<String>,
    /// Which symbol of `base` this branch imports or calls.
    pub(super) base_reason: Option<String>,
    /// Your own work node: the new branch's node becomes its child.
    pub(super) node_id: String,
    /// `leaf` (the default) or `orchestrator`. Use `orchestrator` only for a piece whose estimate
    /// exceeds the leaf budget; it will split itself again. The daemon makes a leaf of an
    /// orchestrator that does not need or cannot have children.
    pub(super) kind: Option<String>,
    /// Your estimate of the tokens building this piece takes: a positive number. Pass it on every
    /// piece; it decides leaf or orchestrator and is kept on the branch.
    pub(super) estimate_tokens: Option<i64>,
    /// Files the branch's agent should start from (paths). Default none.
    #[serde(default)]
    pub(super) pointers: Vec<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct SpecFinishParams {
    /// One spec to finish, with whatever it depends on that is not done yet.
    pub(super) spec_id: Option<String>,
    /// Finish every spec of this project.
    pub(super) project_id: Option<String>,
    /// Finish every spec of the project with this root: your session's project root.
    pub(super) project_root: Option<String>,
}

/// What `spec_backlog` answers: a summary by default, one spec in full, or the full list.
#[derive(Default, serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct SpecBacklogParams {
    /// Only the specs in this status (e.g. `blocked`, `in_progress`, `done`).
    pub(super) status: Option<String>,
    /// One spec, by id, in full. Wins over `status` and `full`.
    pub(super) spec_id: Option<String>,
    /// The full list of specs (one per line) instead of the summary; `status` still filters it.
    pub(super) full: Option<bool>,
}

/// The body of `POST /backlog/finish/cancel`: at least one of the two.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct SpecFinishCancelParams {
    /// Cancel the pending finish work of every spec of the project with this root.
    pub(super) project_root: Option<String>,
    /// Cancel the pending finish work of these specs.
    pub(super) spec_ids: Option<Vec<String>>,
}

impl SpecFinishCancelParams {
    /// PURE: the route's body, holding only the fields given; refused when it names nothing.
    pub(super) fn into_body(self) -> Result<serde_json::Value, String> {
        let mut body = serde_json::Map::new();
        if let Some(root) = self.project_root.filter(|root| !root.trim().is_empty()) {
            body.insert("project_root".to_owned(), serde_json::Value::String(root));
        }
        if let Some(ids) = self.spec_ids.filter(|ids| !ids.is_empty()) {
            body.insert("spec_ids".to_owned(), serde_json::json!(ids));
        }
        if body.is_empty() {
            return Err("spec_finish_cancel needs `project_root` or `spec_ids`".to_owned());
        }
        Ok(serde_json::Value::Object(body))
    }
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct JobParams {
    pub(super) project_id: String,
    pub(super) prompt: String,
    /// Optional in the schema and inert in the daemon until Chunk 3. Kept in the schema now so the
    /// tool description can say what it will mean, rather than the schema changing under a model
    /// that has already learned the tool.
    pub(super) budget_usd: Option<f64>,
    pub(super) max_rounds: Option<i64>,
    /// Which team directs this job. Absent is the job every caller has always got: one checkout,
    /// one item at a time. Named, the director splits the work over its members, each in a worktree
    /// of its own — so this is the only field here that changes what actually runs, where the two
    /// above are still inert.
    ///
    /// A team id that names nothing is REFUSED by the daemon rather than quietly dropped, and that
    /// refusal is why there is no fallback to the sequential job: one that ran sequentially anyway
    /// would report `completed`, leaving "the parallelism I asked for never seems to happen" as the
    /// only symptom.
    pub(super) team_id: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct CouncilAskParams {
    pub(super) question: String,
    /// How many critique rounds to run, 1 to 3: after the blind ranking each seat sees the
    /// anonymised peer answers and revises its own. Omit it to use the owner's configured number;
    /// more rounds cost more model invocations.
    #[serde(default)]
    pub(super) rounds: Option<u32>,
    /// A role per seat, keyed by the seat's index as a string, e.g. {"1": "skeptic"}. Roles:
    /// proposer, skeptic, devils_advocate, fact_checker. Omit it and every seat answers plainly.
    #[serde(default)]
    pub(super) roles: Option<std::collections::BTreeMap<String, String>>,
}

/// No roster field, and its absence is the decision.
///
/// `POST /council` takes a per-question override and the shell offers one, but a turn reaching for
/// a council has just met a question it could not answer alone. Letting it also pick who gets asked
/// would let it assemble a panel that agrees with it, which is the one thing a second opinion is
/// for not doing. The roster stays where a person put it.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct CouncilGetParams {
    pub(super) council_id: String,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct IdParams {
    pub(super) id: i64,
}

/// Which jobs to list. Both fields optional, and both narrow: absent means "everything".
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct JobsListParams {
    /// Narrow to one project. Absent lists every project's jobs.
    pub(super) project_id: Option<String>,
    /// Only the jobs still going. Absent or false includes the finished ones.
    pub(super) live: Option<bool>,
}

/// Which runs to list. All three optional; absent narrows nothing.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct RunsListParams {
    /// Narrow to one project. Absent lists every project's runs.
    pub(super) project_id: Option<String>,
    /// Only the runs still going. Absent or false includes the finished ones.
    pub(super) live: Option<bool>,
    /// How many runs, newest first. Default 20, at most 100.
    pub(super) limit: Option<i64>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct KillParams {
    pub(super) engaged: bool,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct PathParams {
    /// Relative to the files folder's root. Absent or empty means the root itself.
    pub(super) path: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct SearchParams {
    /// What to search for, in plain words.
    pub(super) query: String,
    /// How many results. Absent means a sensible handful; the daemon caps it either way.
    pub(super) limit: Option<i64>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct UrlParams {
    /// The page to read. Must be http or https; loopback and private addresses are refused.
    pub(super) url: String,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct BrowserOpenParams {
    /// Which project this is for. Omit it to browse in the project this conversation belongs to,
    /// or in no project.
    #[serde(default)]
    pub(super) project_id: Option<String>,
    /// The page to open. https only.
    pub(super) url: String,
    /// True opens a window the person can see, with a chat panel on the right, on the project's
    /// profile; use it when the person will take part. Default headless.
    #[serde(default)]
    pub(super) visible: Option<bool>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct BrowserSessionParams {
    /// The session id browser_open gave back. Leave it out when you pass `tab`.
    #[serde(default)]
    pub(super) session_id: Option<i64>,
    /// A tab id browser_tabs listed: works the person's own tab instead of a session of yours.
    #[serde(default)]
    pub(super) tab: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct BrowserSnapshotParams {
    /// The session id browser_open gave back. Leave it out when you pass `tab`.
    #[serde(default)]
    pub(super) session_id: Option<i64>,
    /// A tab id browser_tabs listed: reads the person's own tab instead of a session of yours.
    #[serde(default)]
    pub(super) tab: Option<String>,
    /// Ask for what changed since your last snapshot of this session instead of the whole page.
    /// Refs stay the same across snapshots, so what you already know stays true.
    #[serde(default)]
    pub(super) changes_only: Option<bool>,
    /// Read the page's words on from here, when the last snapshot came back `truncated`. Pass
    /// the `text_next` it gave you. Scrolling does not help: the cut is a budget on words, not
    /// a viewport.
    #[serde(default)]
    pub(super) text_from: Option<i64>,
    /// Read the page's controls on from here, when the last snapshot came back `truncated` with
    /// a `controls_next`. Prose and controls are bounded separately, so a page can run out of
    /// one and not the other.
    #[serde(default)]
    pub(super) controls_from: Option<i64>,
    /// Keep only the lines that say this, matched without regard to case against a control's role,
    /// name and value and against a paragraph's or a row's text. Use it instead of reading a long
    /// page you only need one thing from: a directory of two thousand links costs a whole turn to
    /// page through and nothing to search. The answer comes back marked `partial`, because a search
    /// that found two things is not a page with two things on it.
    pub(super) find: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct BrowserActParams {
    /// The session id browser_open gave back. Leave it out when you pass `tab`.
    #[serde(default)]
    pub(super) session_id: Option<i64>,
    /// A tab id browser_tabs listed: acts on the person's own tab instead of a session of yours.
    /// Upload is not available there.
    #[serde(default)]
    pub(super) tab: Option<String>,
    /// One of: click, type, scroll, select, press, back, goto, upload.
    pub(super) kind: String,
    /// A ref from the most recent snapshot, such as "e5". Never a CSS selector, and never a ref
    /// you have not seen in a snapshot of THIS page. Required for click, type, select and upload.
    /// Leave it out to scroll the page itself, to send a key wherever the focus already is, or to
    /// go back or goto.
    #[serde(rename = "ref", default)]
    pub(super) element_ref: String,
    /// Only for "upload": what the file is called when the site receives it. A NAME - no folders,
    /// no "..", no drive letters. Give it something a person reading the record would recognise,
    /// because that name is what gets written down.
    #[serde(default)]
    pub(super) filename: Option<String>,
    /// The verb's argument: the characters for "type" (they REPLACE what the field holds, and empty
    /// text clears it), the option's visible label for "select",
    /// the key's name for "press" (Enter, Tab, Escape, Backspace, Delete, Home, End, PageUp,
    /// PageDown, ArrowUp/Down/Left/Right - no modifiers), the direction for a page "scroll"
    /// (down, up, top, bottom; down if you say nothing), the url for "goto" - absolute, or
    /// relative to the page you are on - and the file's CONTENTS for "upload". You write the file
    /// here: there is no way to attach one that already exists on this machine, and a path is not
    /// something this accepts. For a file you cannot write out - one already on this machine, a
    /// PDF, a picture - ask for the wheel with browser_handoff instead and say that is what you
    /// need it for: the person's own window can attach it.
    pub(super) text: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct BrowserHandoffParams {
    /// The session id browser_open gave back. Leave it out when you pass `tab`.
    #[serde(default)]
    pub(super) session_id: Option<i64>,
    /// A tab id browser_tabs listed: asks a person about the person's own tab.
    #[serde(default)]
    pub(super) tab: Option<String>,
    /// Why a person is needed, in one sentence. They read this before deciding.
    pub(super) reason: String,
}

/// A read of GitHub, flat.
///
/// Flat rather than the tagged union `github::ReadOp` serialises to, for the reason
/// `vcs::Op::from_request` gives: the caller is a model reading a description, and the union is the
/// right wire shape and the wrong prompt.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct GithubReadParams {
    /// One of: run_list, pr_list, workflow_list, run_status, run_logs, pr_view, issue_view,
    /// pr_diff, pr_thread, checks_for_ref.
    pub(super) operation: String,
    /// The repository, as owner/name.
    pub(super) repo: String,
    /// A run id for run_status and run_logs, a pull request number for pr_view, pr_diff and
    /// pr_thread, an issue number for issue_view, a ref for checks_for_ref. The three listings
    /// take none.
    pub(super) id: Option<String>,
}

/// An action on GitHub, flat. Wider than its reading sibling because the operations are.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct GithubActParams {
    /// One of: workflow_run, run_rerun, pr_create, pr_comment, issue_close, api_read.
    pub(super) operation: String,
    /// The repository, as owner/name. Every operation but api_read needs one.
    pub(super) repo: Option<String>,
    /// A run id for run_rerun, a number for pr_comment and issue_close.
    pub(super) id: Option<String>,
    /// pr_create only.
    pub(super) title: Option<String>,
    /// The text of a comment, or a pull request's description.
    pub(super) body: Option<String>,
    /// pr_create: the branch being merged INTO.
    pub(super) base: Option<String>,
    /// pr_create: the branch being merged FROM.
    pub(super) head: Option<String>,
    /// workflow_run: the workflow's display name, file name or id.
    pub(super) workflow: Option<String>,
    /// workflow_run: the branch or tag to run it on.
    #[serde(rename = "ref")]
    pub(super) git_ref: Option<String>,
    /// api_read only: the arguments to `gh api`, already separated. Never a command line — this module
    /// splits nothing.
    pub(super) args: Option<Vec<String>>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct VcsRequestParams {
    /// Which project's repository. Call list_projects if you do not know it.
    pub(super) project_id: String,
    /// What to do. Today the queue executes "merge" and nothing else.
    pub(super) operation: String,
    /// The branch being merged FROM.
    pub(super) source: Option<String>,
    /// The branch being merged INTO.
    pub(super) target: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct VcsDiscardParams {
    /// Which project's repository. Call list_projects if you do not know it.
    pub(super) project_id: String,
    /// The branch to discard (a finished or abandoned `nucleos/*` branch). Give this, the
    /// worktree, or both.
    pub(super) branch: Option<String>,
    /// The worktree directory to discard together with its branch.
    pub(super) worktree: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct DeclareRefinementParams {
    /// `memory` for a fact about the project a later run would otherwise rediscover, `prompt` for a
    /// standing instruction, `skill` for how a recurring job is done here, `subagent` for a
    /// delegation worth repeating.
    pub(super) kind: String,
    /// One line, in the words somebody scanning a list would recognise it by.
    pub(super) title: String,
    /// The lesson itself, written for a run that has none of your context. Roughly the first 600
    /// characters are what reaches a later brief; the whole of it is kept and read in the app.
    pub(super) body: String,
    /// Why a later run is better off knowing. It is the sentence the person deciding reads, beside
    /// the text, and a declaration that does not explain itself is one that gets refused.
    pub(super) reasoning: String,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct RecallParams {
    /// Words to find in what the house or this run's project knows.
    pub(super) query: String,
    /// Optionally narrow the answer to `semantic`, `episodic` or `procedural` knowledge.
    pub(super) layer: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct FindingParams {
    /// One fact the next node of this job can check.
    pub(super) fact: String,
    /// Concrete records that support the fact; the daemon validates their shape and existence.
    pub(super) evidence: Vec<EvidenceRef>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct RequestToolParams {
    /// The name of the one NucleOS tool you would like.
    pub(super) tool: String,
    /// Why the work needs it.
    pub(super) reason: String,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct EvidenceRef {
    /// One of run, job_item, proposal, knowledge, project, command or gate.
    pub(super) t: String,
    /// The referenced record's identifier, whose JSON shape depends on its type.
    pub(super) id: serde_json::Value,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct ProposeActionParams {
    /// What to do: `send_email`, `file_document` or `calendar_event`.
    pub(super) kind: String,
    /// The action's own fields. `send_email` takes `to`, `subject` and `body`; `file_document`
    /// takes `path` and `content`; `calendar_event` takes `title`, `starts_at_local`
    /// (`2026-08-17T09:30:00`, local time, no offset), `duration_minutes` and `tz`
    /// (`Europe/Lisbon`).
    pub(super) payload: serde_json::Value,
    /// One line saying why, for the person who decides. Required.
    pub(super) why: String,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct ReportParams {
    /// What to tell the owner, in your own words. It travels verbatim.
    pub(super) body: String,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct TeamNoteParams {
    /// Which colleague, by the id on the left of their line in your department's roster.
    pub(super) to: String,
    /// What to tell them, in your own words. It travels verbatim.
    pub(super) body: String,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct ProposeTeammateParams {
    /// What to call them, e.g. `Contracts lawyer`.
    pub(super) name: String,
    /// One line: what they are for. This is what a director reads to hand out work.
    pub(super) speciality: String,
    /// Their standing instructions, written as if addressing them.
    pub(super) prompt: String,
    /// `claude`, `codex` or `local`. Absent means yours.
    pub(super) engine: Option<String>,
    /// Absent means yours.
    pub(super) model: Option<String>,
    /// `mcp_only` or `none`. Absent means `mcp_only`.
    pub(super) tool_policy: Option<String>,
    /// Why this department needed somebody it does not have. Required — it is what the owner reads.
    pub(super) why: String,
    /// The craft area, one of the existing slugs (e.g. coding, review, research); a new slug only if none fits. Required.
    pub(super) area: String,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct LatestModelsParams {
    /// `anthropic` or `openai`. Absent means both.
    pub(super) vendor: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct SuggestModelParams {
    /// One line: what the candidate is for.
    pub(super) speciality: String,
    /// Why this department needs them.
    pub(super) why: String,
    /// Their standing instructions, if you have drafted them.
    pub(super) prompt: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct VcsTicketParams {
    /// The id the queue gave back when the operation was submitted.
    pub(super) id: i64,
    /// Block until it finishes, up to about 45 seconds. Absent means answer immediately.
    pub(super) wait: Option<bool>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct VerifyParams {
    /// "check" runs the cheap static checks; "test" runs the tests.
    pub(super) kind: String,
    /// "own" verifies what this worktree changed; "scope" widens to what the changed paths touch;
    /// "full" is the whole suite.
    pub(super) scope: String,
    /// The worktree to verify, as an absolute path. Required outside a job node, where the daemon
    /// knows which worktree you are standing in.
    pub(super) worktree: Option<String>,
    /// Restrict the verification to these paths, relative to the worktree.
    pub(super) files: Option<Vec<String>>,
    /// The commit or branch to diff against. Absent means the project's integration branch.
    pub(super) base: Option<String>,
    /// The workflow task this verification is for, the same id you pass to `record`, so the
    /// task's verifications can be counted. Optional.
    pub(super) task_id: Option<String>,
    /// Re-run units this worktree already ended at the same fingerprint, instead of answering with
    /// that result: for a red caused by the environment, once it is fixed. Absent means false.
    pub(super) force: Option<bool>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct RecordParams {
    /// "metric", "rework", "intent" or "event".
    pub(super) kind: String,
    /// The workflow task this record belongs to. Use the same id for every record and every
    /// verify call of one task.
    pub(super) task_id: String,
    /// The workflow phase that produced the record, e.g. "plan", "execute" or "review".
    pub(super) phase: Option<String>,
    /// For a rework: the step that caught it, e.g. "verify", "review" or "red". Required on a
    /// rework, refused as blank.
    pub(super) caught_by: Option<String>,
    /// The record's own fields, as a JSON object of at most 16 KiB.
    pub(super) payload: serde_json::Map<String, serde_json::Value>,
    /// The worktree the task runs in, as an absolute path. Required outside a job node, where the
    /// daemon knows which worktree you are standing in.
    pub(super) worktree: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct VerifyCancelParams {
    /// The verify unit's id (a `verify_runs` row, as listed in a ticket's units).
    pub(super) id: i64,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct VerifyStatusParams {
    /// The ticket `verify` gave back.
    pub(super) ticket: i64,
    /// Block until it finishes, up to about 45 seconds. Absent means block.
    pub(super) wait: Option<bool>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct VerifyQueueParams {
    /// Only units of this project.
    pub(super) project: Option<String>,
    /// Only units of this worktree (absolute path).
    pub(super) worktree: Option<String>,
    /// Only units in this status: queued, running, passed, failed, errored or skipped.
    pub(super) status: Option<String>,
    /// Also list recently finished units. Absent means only queued and running ones.
    pub(super) include_finished: Option<bool>,
    /// At most this many units (default 50, at most 200).
    pub(super) limit: Option<i64>,
}

/// Shared shape of three of the four project reads: a listing, a file's contents, and a diff all
/// take just the project and a path inside it. `project_grep` is not this — it also needs a query
/// — and has its own struct below rather than this one with an extra optional field bolted on.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct ProjectPathParams {
    /// Which project's repository. Call list_projects if you do not know it.
    pub(super) project_id: String,
    /// Relative to the project's own root. Absent or empty means the root itself.
    pub(super) path: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct ProjectCatParams {
    /// Which project's repository. Call list_projects if you do not know it.
    pub(super) project_id: String,
    /// The file, relative to the project's own root.
    pub(super) path: Option<String>,
    /// The first line to show, counting from 1. Absent means the start of the file.
    pub(super) offset: Option<usize>,
    /// How many lines to show at most. Absent means as many as fit in one answer.
    pub(super) limit: Option<usize>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct ProjectGrepParams {
    /// Which project's repository. Call list_projects if you do not know it.
    pub(super) project_id: String,
    /// Text to search for.
    pub(super) query: String,
    /// Narrow the search to this path. Absent or empty means the whole project.
    pub(super) path: Option<String>,
}

/// Just the project, for the two shadow reads. Neither takes a path or a query: a scoreboard and a
/// review queue are per-project totals, and narrowing either one would only hide the class that is
/// short of the bar.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct ProjectIdParams {
    /// Which project. Call list_projects if you do not know it.
    pub(super) project_id: String,
}

/// What the model chooses, and nothing more — see `send_to_chat`'s own doc for what it does not.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct SendToChatParams {
    /// The OTHER conversation to hand this message to. Never this one — asking for the
    /// conversation you are already in is refused, not a way to talk to yourself.
    pub(super) chat_id: String,
    /// What to say. Arrives at that conversation as its next turn, exactly as written here — it is
    /// not shown to the person on this end first.
    pub(super) text: String,
}

/// What the model chooses for `browser_agent`; the mother conversation is never a parameter.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct BrowserAgentParams {
    /// What the browser agent is to do, written so it can work without asking you anything.
    pub(super) task: String,
    /// The page to start on, an http or https address. Leave out to let the agent choose.
    #[serde(default)]
    pub(super) url: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct NodeOpenParams {
    /// The node to open this one under. Absent opens a new root.
    pub(super) parent_id: Option<String>,
    /// "root" for a node without a parent; "orchestrator" or "leaf" for a child.
    pub(super) kind: String,
    /// A short title.
    pub(super) title: String,
    /// What this node must achieve, in a sentence or two.
    pub(super) goal: String,
    /// Paths this node owns. They may not overlap a running sibling. Default none.
    #[serde(default)]
    pub(super) owned_paths: Vec<String>,
    /// Files this node should start from (paths). Default none.
    #[serde(default)]
    pub(super) pointers: Vec<String>,
    /// The token budget for this node. Absent takes the daemon default.
    pub(super) budget_tokens: Option<i64>,
    /// The workflow task this node belongs to.
    pub(super) task_id: Option<String>,
    /// The session this tree belongs to, so `node_active` can find it again.
    pub(super) session_id: Option<String>,
    /// The chat this tree belongs to, so `node_active` can find it again.
    pub(super) chat_id: Option<String>,
    /// Stamped by the hook with the calling subagent's id; not part of the tool's schema.
    #[serde(default)]
    #[schemars(skip)]
    pub(super) agent_id: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct NodeUpdateParams {
    /// The node to update.
    pub(super) id: String,
    /// The new status of the node.
    pub(super) status: Option<String>,
    /// A decision to record on the node.
    pub(super) decision: Option<String>,
    /// The peak context size, in tokens, this node has reached.
    pub(super) context_peak: Option<i64>,
    /// Globs you need beyond your owned paths; accepted unless a sibling owns them. A glob you
    /// already own, or a shared file, is dropped.
    pub(super) widen_paths: Option<Vec<String>>,
    /// Files this node should start from (paths); replaces the stored list.
    pub(super) pointers: Option<Vec<String>>,
    /// One journal entry for this node: what you tried, what failed, what you decided, or a note.
    /// At most 50 entries per node.
    pub(super) log: Option<NodeLogParams>,
}

/// One journal entry written through `node_update`.
#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct NodeLogParams {
    /// One of `tried`, `failed`, `decided`, `note`.
    pub(super) kind: String,
    /// The entry, at most 300 characters. Longer text is refused, not cut.
    pub(super) text: String,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct NodeCloseParams {
    /// The node to close.
    pub(super) id: String,
    /// The final status, e.g. "done" or "failed".
    pub(super) status: String,
    /// What happened, at most 1500 characters.
    pub(super) summary: String,
    /// A path to the handoff file. It must exist.
    pub(super) handoff_path: String,
    /// What this node is for, in one plain sentence, at most 300 characters. Required in every
    /// status.
    pub(super) purpose: String,
    /// What the node did, at most 300 characters. Required in every status.
    pub(super) what_it_did: String,
    /// What changes for the owner because of it, at most 300 characters. Required in every status.
    pub(super) what_changes_for_you: String,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct NodeTreeParams {
    /// The root of the tree.
    pub(super) root_id: String,
    /// "brief" (default) or "full".
    pub(super) view: Option<String>,
    /// "summary" (default): a bounded answer, done nodes counted not listed. "full": uncapped.
    #[serde(default)]
    pub(super) detail: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct NodeActiveParams {
    /// Find the open tree of this session.
    pub(super) session_id: Option<String>,
    /// Find the open tree of this chat.
    pub(super) chat_id: Option<String>,
}

// The `session_id` of the task tools is filled in by the NucleOS hook of an interactive session
// before the call runs; a run or a job node leaves it out (the daemon knows them by their key).

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct TaskListParams {
    /// A task id: only that task, in full (parked ones too).
    pub(super) id: Option<i64>,
    /// `true`: full rows (detail cut to 2000 chars) instead of one line each.
    pub(super) detail: Option<bool>,
    /// Comma-separated extras: `tasks` adds the declared tasks, `parked` the parked tickets.
    pub(super) include: Option<String>,
    /// At most this many lines or rows (default 50).
    pub(super) limit: Option<u32>,
    /// Filled in by the NucleOS hook. Leave empty.
    pub(super) session_id: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct TaskClaimParams {
    /// What is being claimed: `master-red`, `test:<path>::<name>`, `file:<path>` or `spec-item:<spec>#<n>`. Do not open a new `topic:` ticket (refused once the tickets are migrated); the key of a live one still joins it.
    pub(super) key: String,
    /// One line saying what is wrong. Defaults to the key.
    pub(super) title: Option<String>,
    /// Paths (relative to the repo root) that only the owner may change when landing.
    pub(super) guard_paths: Option<Vec<String>>,
    /// Paths that merely hint where the problem is; they never block anyone.
    pub(super) hint_paths: Option<Vec<String>>,
    /// Filled in by the NucleOS hook. Leave empty.
    pub(super) session_id: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct TaskReportParams {
    /// What is wrong: `master-red`, `test:<path>::<name>`, `file:<path>` or `spec-item:<spec>#<n>`. The same key adds a report to the same ticket. Do not open a new `topic:` ticket (refused once the tickets are migrated).
    pub(super) key: String,
    /// One line saying what is wrong. Defaults to the key.
    pub(super) title: Option<String>,
    /// Paths (relative to the repo root) where the problem shows. They only hint; a report never blocks a land.
    pub(super) paths: Option<Vec<String>>,
    /// Tests that show the problem.
    pub(super) tests: Option<Vec<String>>,
    /// What you saw: it is added to the ticket's reports.
    pub(super) detail: Option<String>,
    /// True when your own work waits for the fix: you are told when the ticket closes.
    pub(super) blocking: Option<bool>,
    /// Id of a related ticket of this project (a pointer only).
    pub(super) linked_to: Option<i64>,
    /// Filled in by the NucleOS hook. Leave empty.
    pub(super) session_id: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct TaskCloseParams {
    /// The task id `task_list` or `task_claim` gave back.
    pub(super) id: i64,
    /// Why: it is the task history.
    pub(super) note: String,
    /// Filled in by the NucleOS hook. Leave empty.
    pub(super) session_id: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct TaskDeclineParams {
    /// The id of the ticket you were offered.
    pub(super) id: i64,
    /// Why you cannot take it: it goes into the ticket history.
    pub(super) message: String,
    /// The session you think fits better, if you know one. A hint only.
    pub(super) suggest_session_id: Option<String>,
    /// Filled in by the NucleOS hook. Leave empty.
    pub(super) session_id: Option<String>,
}

#[cfg(test)]
mod task_key_tests {
    use super::*;

    #[test]
    fn the_key_descriptions_do_not_offer_a_new_topic_key() {
        for schema in [
            serde_json::to_value(rmcp::schemars::schema_for!(TaskClaimParams)).unwrap(),
            serde_json::to_value(rmcp::schemars::schema_for!(TaskReportParams)).unwrap(),
        ] {
            let text = schema["properties"]["key"]["description"]
                .as_str()
                .expect("the key is described");
            assert!(!text.contains("topic:<slug>"), "{text}");
            assert!(text.contains("spec-item:<spec>#<n>"), "{text}");
        }
    }
}

#[cfg(test)]
mod browser_open_tests {
    use super::*;

    #[test]
    fn browser_open_params_accept_a_missing_project_id() {
        let params: BrowserOpenParams =
            serde_json::from_value(serde_json::json!({ "url": "https://example.com" }))
                .expect("project_id is optional");
        assert_eq!(params.url, "https://example.com");
        let schema = serde_json::to_value(rmcp::schemars::schema_for!(BrowserOpenParams)).unwrap();
        let required = schema["required"].as_array().cloned().unwrap_or_default();
        assert!(
            !required.iter().any(|name| name == "project_id"),
            "project_id must not be required in the schema: {required:?}"
        );
    }
}
