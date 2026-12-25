//! Read-time builders that turn each source row (decision, proposal, vcs, wheel, ...) into a `WaitingItem`.
//!
//! One constructor per source. Nothing here writes: the rows stay where they are and every read
//! rebuilds the items. A decision no template recognises still gets an item, built by the
//! fallback, so nothing that waits on the owner is ever dropped for lack of a template.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDateTime, SecondsFormat, Utc};
use serde_json::Value;
use sqlx::SqlitePool;

use super::item::{
    Category, Choice, CompareRow, Evidence, FactRow, Group, Impact, ItemType, Link, LinkTarget,
    ListRow, NodeRef, Proposal as ProposedChoice, ProposalSource, Queue, RunRef, Tone, WaitingItem,
};
use crate::execution::vcs::{self, RequestSummary};
use crate::integrations::contacts::{MergeSide, MergeSuggestion};
use crate::proposals::Proposal;
use crate::spec_backlog::model::OwnerDecision;
use crate::tree_job::decision_kind;

pub use super::payload::{decision_item, decision_item_with};

/// Shown in `project` for an item that belongs to no project.
const NO_PROJECT: &str = "No project";
/// The longest a one-line question or title runs before it is cut.
pub(super) const LINE_MAX: usize = 160;
/// The longest the "Details" text of a fallback decision runs.
const DETAILS_MAX: usize = 2000;
/// The longest a payload field shown as a fact runs.
pub(super) const FACT_MAX: usize = 400;

const PARKED: &str = "Parked until you answer";
pub(super) const ANSWER_CONSEQUENCE: &str =
    "Sends your reply to the tree, which carries on from it.";

// ---------------------------------------------------------------------------------------------
// Text helpers
// ---------------------------------------------------------------------------------------------

/// Plain text: surrounding blanks trimmed and no angle brackets, so no payload can smuggle markup
/// into a field the contract promises is HTML-free.
fn plain(text: &str) -> String {
    text.trim()
        .replace('<', "\u{2039}")
        .replace('>', "\u{203a}")
}

/// `text` cut to `max` characters, with an ellipsis when something was left out.
pub(super) fn cut(text: &str, max: usize) -> String {
    let text = plain(text);
    if text.chars().count() <= max {
        return text;
    }
    let mut short: String = text.chars().take(max.saturating_sub(1)).collect();
    short.push('\u{2026}');
    short
}

/// The first non-empty line of `text`, cut to `LINE_MAX`.
fn first_line(text: &str) -> String {
    let line = text.lines().find(|line| !line.trim().is_empty());
    cut(line.unwrap_or_default(), LINE_MAX)
}

/// Everything after the first non-empty line of `text`.
fn after_first_line(text: &str) -> String {
    let mut lines = text.lines().skip_while(|line| line.trim().is_empty());
    lines.next();
    lines.collect::<Vec<_>>().join("\n")
}

/// A stored timestamp as RFC 3339 UTC. SQLite's `datetime()` text (`YYYY-MM-DD HH:MM:SS`) is read
/// as UTC; text that is neither becomes the epoch, so the field is always valid and sorts first.
pub(super) fn rfc3339(raw: &str) -> String {
    let raw = raw.trim();
    if let Ok(parsed) = DateTime::parse_from_rfc3339(raw) {
        return parsed
            .with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::Secs, true);
    }
    for format in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(raw, format) {
            return naive.and_utc().to_rfc3339_opts(SecondsFormat::Secs, true);
        }
    }
    "1970-01-01T00:00:00Z".to_owned()
}

/// The payload of a proposal, `Null` when it holds none or is not JSON.
fn payload(proposal: &Proposal) -> Value {
    proposal
        .tool_input
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or(Value::Null)
}

/// A string field of `value`, cut for display; empty when absent.
fn field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(|text| cut(text, FACT_MAX))
        .unwrap_or_default()
}

/// A `facts` block of the rows whose value is not empty, or no block at all when none is left.
pub(super) fn facts(rows: Vec<(&str, String)>) -> Vec<Evidence> {
    let rows: Vec<FactRow> = rows
        .into_iter()
        .filter(|(_, value)| !value.trim().is_empty())
        .map(|(key, value)| FactRow {
            k: key.to_owned(),
            v: value,
        })
        .collect();
    if rows.is_empty() {
        Vec::new()
    } else {
        vec![Evidence::Facts { rows }]
    }
}

pub(super) fn choice(id: &str, label: &str, past: &str, consequence: &str, tone: Tone) -> Choice {
    Choice {
        id: id.to_owned(),
        label: label.to_owned(),
        past: past.to_owned(),
        consequence: consequence.to_owned(),
        tone,
        is_proposal: false,
        answer: None,
    }
}

pub(super) fn link(label: &str, route: &str, search: &[(&str, Value)]) -> Link {
    let search = (!search.is_empty()).then(|| {
        search
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect()
    });
    Link {
        label: label.to_owned(),
        target: LinkTarget {
            route: route.to_owned(),
            search,
        },
    }
}

fn run_link(run_id: i64) -> Link {
    link("Open the run", "/runs", &[("id", Value::from(run_id))])
}

pub(super) fn run_ref(run_id: Option<i64>) -> Option<RunRef> {
    run_id
        .and_then(|id| u64::try_from(id).ok())
        .map(|id| RunRef { id })
}

/// An item with every field empty but the identity; each constructor fills in the rest.
pub(super) fn blank(
    id: String,
    item_type: ItemType,
    type_label: &str,
    category: Category,
    queue: Queue,
) -> WaitingItem {
    WaitingItem {
        id,
        item_type,
        type_label: type_label.to_owned(),
        category,
        queue,
        group: None,
        project: NO_PROJECT.to_owned(),
        source: String::new(),
        node: None,
        run: None,
        created_at: rfc3339(""),
        title: String::new(),
        summary: String::new(),
        question: String::new(),
        cause: String::new(),
        impact: None,
        informational: false,
        evidence: Vec::new(),
        choices: Vec::new(),
        proposal: None,
        answerable: false,
        answer_consequence: None,
        reopenable: false,
        links: Vec::new(),
    }
}

// ---------------------------------------------------------------------------------------------
// Projects (D4)
// ---------------------------------------------------------------------------------------------

/// What resolves a row to a project: a tree to its job's project, a spec to its project, and a
/// project id to the name people know it by. Loaded once per read.
#[derive(Debug, Default, Clone)]
pub struct Projects {
    /// `tree_jobs.id` -> project id.
    pub trees: HashMap<String, String>,
    /// `specs.id` -> project id.
    pub specs: HashMap<String, String>,
    /// project id -> display name.
    pub labels: HashMap<String, String>,
}

impl Projects {
    /// Reads the three lookups. A table that cannot be read leaves its map empty: the items then
    /// carry no group instead of the whole inbox failing.
    pub async fn load(pool: &SqlitePool) -> Self {
        let trees = pairs(
            pool,
            "SELECT id, project_id FROM tree_jobs WHERE project_id IS NOT NULL AND project_id <> ''",
        )
        .await;
        let specs = pairs(
            pool,
            "SELECT id, project_id FROM specs WHERE project_id IS NOT NULL AND project_id <> ''",
        )
        .await;
        let roots: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT project_id, project_root FROM autopilot_state")
                .fetch_all(pool)
                .await
                .unwrap_or_default();
        let labels = roots
            .into_iter()
            .filter_map(|(id, root)| {
                let root = root?;
                let name = root
                    .trim_end_matches(['/', '\\'])
                    .rsplit(['/', '\\'])
                    .next()?
                    .to_owned();
                (!name.is_empty()).then_some((id, name))
            })
            .collect();
        Self {
            trees: trees.into_iter().collect(),
            specs: specs.into_iter().collect(),
            labels,
        }
    }

    /// The project of a decision: its tree's job's project, or for a spec question (`sq-*`) the
    /// spec's project. Anything else belongs to none.
    pub fn of_decision(&self, decision: &OwnerDecision) -> Option<String> {
        if let Some(project) = decision
            .tree_id
            .as_deref()
            .and_then(|tree| self.trees.get(tree))
        {
            return Some(project.clone());
        }
        if decision.origin == "spec_question" || decision.id.starts_with("sq-") {
            return self.specs.get(&decision.subject).cloned();
        }
        None
    }

    fn label(&self, project_id: &str) -> String {
        self.labels
            .get(project_id)
            .cloned()
            .unwrap_or_else(|| project_id.to_owned())
    }

    pub(super) fn place(&self, item: &mut WaitingItem, project_id: Option<&str>) {
        match project_id.map(str::trim).filter(|id| !id.is_empty()) {
            Some(id) => {
                let label = self.label(id);
                item.group = Some(Group {
                    key: id.to_owned(),
                    label: label.clone(),
                });
                item.project = label;
            }
            None => {
                item.group = None;
                item.project = NO_PROJECT.to_owned();
            }
        }
    }
}

async fn pairs(pool: &SqlitePool, sql: &'static str) -> Vec<(String, String)> {
    sqlx::query_as(sql)
        .fetch_all(pool)
        .await
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// Proposals: approvals, team actions, recruits, exclusions
// ---------------------------------------------------------------------------------------------

fn raw_input(proposal: &Proposal) -> String {
    proposal
        .tool_input
        .as_deref()
        .map(|raw| cut(raw, FACT_MAX))
        .unwrap_or_default()
}

fn asked_by(proposal: &Proposal) -> String {
    proposal
        .asked_by
        .as_deref()
        .map(|by| cut(by, 80))
        .unwrap_or_default()
}

/// A held action (`action-approval`): `push` when the tool is a push, `approval` otherwise.
/// Not answerable and not reopenable (D5, D7). The push's commits are read by `build_items`
/// (`rich::attach_commits`), so this builder stays synchronous and the evidence here is facts.
pub fn approval_item(proposal: &Proposal, projects: &Projects) -> WaitingItem {
    let is_push = proposal.tool_name.as_deref().is_some_and(|tool| {
        tool.eq_ignore_ascii_case("push") || tool.eq_ignore_ascii_case("git_push")
    });
    let (item_type, label) = if is_push {
        (ItemType::Push, "Push")
    } else {
        (ItemType::Approval, "Approval")
    };
    let mut item = blank(
        format!("prop:{}", proposal.id),
        item_type,
        label,
        Category::Approvals,
        Queue::Approvals,
    );
    let tool = proposal.tool_name.as_deref().unwrap_or("an action");
    let input = payload(proposal);
    let branch = proposal
        .branch
        .clone()
        .filter(|branch| !branch.trim().is_empty())
        .unwrap_or_else(|| field(&input, "branch"));
    item.title = if is_push {
        cut(&format!("Push {branch}"), LINE_MAX)
    } else {
        cut(&format!("Run {tool}"), LINE_MAX)
    };
    item.question = if is_push {
        "Push this branch?".to_owned()
    } else {
        format!("Let the run use {}?", cut(tool, 60))
    };
    item.cause = cut(&proposal.reasoning, FACT_MAX);
    item.summary = if item.cause.is_empty() {
        item.question.clone()
    } else {
        first_line(&item.cause)
    };
    item.evidence = facts(vec![
        ("Tool", cut(tool, 80)),
        ("Why held", item.cause.clone()),
        ("Branch", cut(&branch, 120)),
        ("Input", raw_input(proposal)),
    ]);
    item.choices = vec![
        choice(
            "approve",
            if is_push { "Push" } else { "Approve" },
            if is_push { "Pushed" } else { "Approved" },
            "The run carries on with this action.",
            Tone::Affirm,
        ),
        choice(
            "decline-action",
            "Decline",
            "Declined",
            "The action is refused and the run goes on without it.",
            Tone::Neutral,
        ),
    ];
    item.created_at = rfc3339(&proposal.created_at);
    item.source = proposal
        .run_title
        .as_deref()
        .map(|title| cut(title, 80))
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "A paused run".to_owned());
    item.run = run_ref(proposal.run_id);
    if let Some(run_id) = proposal.run_id {
        item.links.push(run_link(run_id));
    }
    projects.place(&mut item, proposal.project_id.as_deref());
    item
}

/// A department's request to run an action (`team-action`). An email is its own type with the
/// recipient, subject and first line of the body; any other action is `other`. Neither is
/// answerable.
pub fn team_action_item(proposal: &Proposal, projects: &Projects) -> WaitingItem {
    let tool = proposal.tool_name.as_deref().unwrap_or_default();
    let input = payload(proposal);
    let is_email = tool == "send_email";
    let mut item = if is_email {
        blank(
            format!("team:{}", proposal.id),
            ItemType::Email,
            "Email",
            Category::Approvals,
            Queue::TeamActions,
        )
    } else {
        blank(
            format!("team:{}", proposal.id),
            ItemType::Other,
            "Team request",
            Category::Other,
            Queue::TeamActions,
        )
    };
    let team = proposal.team_name.as_deref().unwrap_or("A team");
    if is_email {
        let body = input
            .get("body")
            .and_then(Value::as_str)
            .map(first_line)
            .unwrap_or_default();
        item.title = cut(&format!("Email to {}", field(&input, "to")), LINE_MAX);
        item.question = "Send this email?".to_owned();
        item.evidence = facts(vec![
            ("To", field(&input, "to")),
            ("Subject", field(&input, "subject")),
            ("Body", body),
        ]);
        item.choices = vec![
            choice(
                "approve",
                "Send",
                "Sent",
                "The email goes out from your account.",
                Tone::Affirm,
            ),
            choice(
                "reject",
                "Don\u{2019}t send",
                "Not sent",
                "Nothing is sent and the team is told.",
                Tone::Neutral,
            ),
        ];
    } else {
        item.title = cut(
            &format!("{team} asks to {}", tool.replace('_', " ")),
            LINE_MAX,
        );
        item.question = "Allow this request?".to_owned();
        item.evidence = facts(vec![
            ("Action", cut(tool, 80)),
            ("Team", cut(team, 80)),
            ("Asked by", asked_by(proposal)),
            ("Details", raw_input(proposal)),
        ]);
        item.choices = vec![
            choice(
                "approve",
                "Approve",
                "Approved",
                "The team carries the request out.",
                Tone::Affirm,
            ),
            choice(
                "reject",
                "Decline",
                "Declined",
                "The request is refused and the team is told.",
                Tone::Neutral,
            ),
        ];
    }
    item.cause = cut(&proposal.reasoning, FACT_MAX);
    item.summary = item.title.clone();
    item.source = cut(team, 80);
    item.created_at = rfc3339(&proposal.created_at);
    item.run = run_ref(proposal.run_id);
    projects.place(&mut item, proposal.project_id.as_deref());
    item
}

/// A department asking for a new hire (`agent-recruit`): type `other`, `[Grant, Decline]`.
pub fn recruit_item(proposal: &Proposal, projects: &Projects) -> WaitingItem {
    let input = payload(proposal);
    let mut item = blank(
        format!("recruit:{}", proposal.id),
        ItemType::Other,
        "Recruit",
        Category::Other,
        Queue::Recruits,
    );
    let team = proposal.team_name.as_deref().unwrap_or("A team");
    let role = proposal
        .tool_name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| field(&input, "role"));
    item.title = cut(&format!("{team} wants to hire {role}"), LINE_MAX);
    item.summary = item.title.clone();
    item.question = "Grant this hire?".to_owned();
    item.cause = cut(&proposal.reasoning, FACT_MAX);
    item.evidence = facts(vec![
        ("Team", cut(team, 80)),
        ("Role", cut(&role, 80)),
        ("Asked by", asked_by(proposal)),
        (
            "Request",
            proposal
                .team_request
                .as_deref()
                .map(|text| cut(text, FACT_MAX))
                .unwrap_or_default(),
        ),
    ]);
    item.choices = vec![
        choice(
            "approve",
            "Grant",
            "Granted",
            "The new agent joins the team.",
            Tone::Affirm,
        ),
        choice(
            "reject",
            "Decline",
            "Declined",
            "No one is hired and the team is told.",
            Tone::Neutral,
        ),
    ];
    item.source = cut(team, 80);
    item.created_at = rfc3339(&proposal.created_at);
    item.run = run_ref(proposal.run_id);
    projects.place(&mut item, proposal.project_id.as_deref());
    item
}

/// Two fleet jobs asked to be kept apart (`fleet-exclusion`): a `list` of both jobs,
/// `[Keep apart, Let them overlap]`.
pub fn exclusion_item(proposal: &Proposal, projects: &Projects) -> WaitingItem {
    let mut item = blank(
        format!("excl:{}", proposal.id),
        ItemType::Exclusion,
        "Exclusion",
        Category::Approvals,
        Queue::Exclusions,
    );
    let row = |task: &Option<String>| ListRow {
        mark: None,
        text: task
            .as_deref()
            .map(|text| cut(text, FACT_MAX))
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| "A job that no longer exists".to_owned()),
        note: None,
        below: None,
        add: None,
        del: None,
    };
    item.title = "Keep two jobs apart".to_owned();
    item.question = "Should these two jobs never run at the same time?".to_owned();
    item.cause = cut(&proposal.reasoning, FACT_MAX);
    item.summary = if item.cause.is_empty() {
        item.question.clone()
    } else {
        first_line(&item.cause)
    };
    item.evidence = vec![Evidence::List {
        summary: Some("The two jobs".to_owned()),
        rows: vec![row(&proposal.job_low_task), row(&proposal.job_high_task)],
    }];
    item.choices = vec![
        choice(
            "approve",
            "Keep apart",
            "Kept apart",
            "The two jobs will never run together.",
            Tone::Affirm,
        ),
        choice(
            "reject",
            "Let them overlap",
            "Allowed to overlap",
            "Both jobs may run at the same time.",
            Tone::Neutral,
        ),
    ];
    item.source = "Fleet".to_owned();
    item.created_at = rfc3339(&proposal.created_at);
    projects.place(&mut item, proposal.project_id.as_deref());
    item
}

// ---------------------------------------------------------------------------------------------
// Wheel
// ---------------------------------------------------------------------------------------------

/// An open browser session an agent asked a person to drive, with the proposal behind it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct WheelRequest {
    pub session_id: i64,
    pub proposal_id: i64,
    pub run_id: Option<i64>,
    pub project_id: Option<String>,
    pub profile_id: String,
    pub requested_url: String,
    pub final_url: String,
    pub opened_at: String,
}

/// The wheel requests that wait, oldest first: the rows `count_wheel_requests` counts.
pub async fn wheel_requests(pool: &SqlitePool) -> sqlx::Result<Vec<WheelRequest>> {
    sqlx::query_as(
        "SELECT id AS session_id, proposal_id, run_id, project_id, profile_id,
                requested_url, final_url, opened_at
           FROM browser_sessions
          WHERE closed_at IS NULL AND mode = 'wheel-requested' AND proposal_id IS NOT NULL
          ORDER BY opened_at, id",
    )
    .fetch_all(pool)
    .await
}

/// The host of a URL: what a person recognises the site by.
fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    host.rsplit('@').next().unwrap_or_default().to_owned()
}

/// An agent asking to be let into a page: `login`, `[Sign in, Block access]`.
pub fn wheel_item(request: &WheelRequest, projects: &Projects) -> WaitingItem {
    let mut item = blank(
        format!("wheel:{}", request.proposal_id),
        ItemType::Login,
        "Login",
        Category::Approvals,
        Queue::Wheel,
    );
    let site = host_of(&request.requested_url);
    let page = if request.final_url.trim().is_empty() {
        &request.requested_url
    } else {
        &request.final_url
    };
    item.title = cut(&format!("Sign in to {site}"), LINE_MAX);
    item.summary = item.title.clone();
    item.question = format!("Sign in to {}?", cut(&site, 80));
    item.evidence = facts(vec![
        ("Site", cut(&site, 120)),
        ("Page", cut(page, FACT_MAX)),
        ("Profile", cut(&request.profile_id, 80)),
    ]);
    item.choices = vec![
        choice(
            "approve",
            "Sign in",
            "Signed in",
            "You take the wheel to sign in, then hand it back to the agent.",
            Tone::Affirm,
        ),
        choice(
            "reject",
            "Block access",
            "Blocked",
            "The agent is told it may not use this site.",
            Tone::Neutral,
        ),
        choice(
            "approve-window",
            "Sign in in a window",
            "Signed in",
            "You take the wheel in a real browser window, then hand it back to the agent.",
            Tone::Neutral,
        ),
    ];
    item.source = "Browser".to_owned();
    item.created_at = rfc3339(&request.opened_at);
    item.run = run_ref(request.run_id);
    if let Some(run_id) = request.run_id {
        item.links.push(run_link(run_id));
    }
    projects.place(&mut item, request.project_id.as_deref());
    item
}

// ---------------------------------------------------------------------------------------------
// Contact merges
// ---------------------------------------------------------------------------------------------

fn side_name(side: &MergeSide) -> String {
    side.display_name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .or_else(|| side.addresses.first().cloned())
        .map(|name| cut(&name, 80))
        .unwrap_or_else(|| format!("Contact {}", side.contact_id))
}

/// A suggestion that two contacts are one person: `contacts`, a `compare` of both sides
/// (Kept / Absorbed), `[Merge, Different people]`. Always the owner's, so it carries no project.
pub fn contact_merge_item(suggestion: &MergeSuggestion) -> WaitingItem {
    let mut item = blank(
        format!("merge:{}", suggestion.proposal_id),
        ItemType::Contacts,
        "Contacts",
        Category::Approvals,
        Queue::Merges,
    );
    let (keep, absorb) = (&suggestion.keep, &suggestion.absorb);
    let addresses = |side: &MergeSide| cut(&side.addresses.join(", "), FACT_MAX);
    let mut rows = vec![
        CompareRow {
            k: "Addresses".to_owned(),
            a: addresses(keep),
            b: addresses(absorb),
        },
        CompareRow {
            k: "Messages".to_owned(),
            a: keep.messages_in.to_string(),
            b: absorb.messages_in.to_string(),
        },
    ];
    if keep.verdict.is_some() || absorb.verdict.is_some() {
        rows.push(CompareRow {
            k: "Standing decision".to_owned(),
            a: keep.verdict.clone().unwrap_or_default(),
            b: absorb.verdict.clone().unwrap_or_default(),
        });
    }
    item.title = cut(
        &format!(
            "Are {} and {} the same person?",
            side_name(keep),
            side_name(absorb)
        ),
        LINE_MAX,
    );
    item.summary = item.title.clone();
    item.question = item.title.clone();
    item.cause = cut(&suggestion.reasoning, FACT_MAX);
    item.evidence = vec![Evidence::Compare {
        names: [side_name(keep), side_name(absorb)],
        tags: ["Kept".to_owned(), "Absorbed".to_owned()],
        rows,
    }];
    item.choices = vec![
        choice(
            "approve",
            "Merge",
            "Merged",
            "The two contacts become one; the first is kept.",
            Tone::Affirm,
        ),
        choice(
            "reject",
            "Different people",
            "Kept apart",
            "The contacts stay separate and are not suggested again.",
            Tone::Neutral,
        ),
    ];
    item.source = "Contacts".to_owned();
    item.created_at = rfc3339(&suggestion.created_at);
    item
}

// ---------------------------------------------------------------------------------------------
// Git (vcs)
// ---------------------------------------------------------------------------------------------

use super::vcs_item::STATUS_AWAITING_OWNER;
pub use super::vcs_item::{VCS_DROP_CHOICE, VCS_RETRY_CHOICE, is_daemon_tree_merge, vcs_item};

// ---------------------------------------------------------------------------------------------
// Decisions
// ---------------------------------------------------------------------------------------------

/// The queue request a `land-owner-<request>-<blob>` decision is about.
pub fn land_owner_request(decision_id: &str) -> Option<i64> {
    decision_id
        .strip_prefix("land-owner-")?
        .split('-')
        .next()?
        .parse()
        .ok()
}

/// `{spec_path, section, quote}` as triage stores it in `citation`.
fn parse_citation(raw: &str) -> Option<(String, Option<String>)> {
    let value: Value = serde_json::from_str(raw).ok()?;
    let quote = value
        .get("quote")
        .and_then(Value::as_str)
        .map(|quote| cut(quote, FACT_MAX))
        .filter(|quote| !quote.is_empty());
    let path = value
        .get("spec_path")
        .and_then(Value::as_str)
        .map(|path| cut(path, FACT_MAX))
        .unwrap_or_default();
    Some((path, quote))
}

/// Ties the triage's `proposed_answer` to the choice it stands for: the choice whose `answer`
/// is that text, else (when `fallback` names one) that choice. Marks the choice and returns the
/// `proposal` block with the quote and source the citation gave.
pub(super) fn link_proposal(
    choices: &mut [Choice],
    proposed: &str,
    citation: Option<&str>,
    fallback: Option<&str>,
) -> Option<ProposedChoice> {
    let same = |answer: &str| answer.trim().eq_ignore_ascii_case(proposed.trim());
    let index = choices
        .iter()
        .position(|choice| choice.answer.as_deref().is_some_and(same))
        .or_else(|| fallback.and_then(|id| choices.iter().position(|choice| choice.id == id)))?;
    choices[index].is_proposal = true;
    let (quote, source) = match citation.and_then(parse_citation) {
        Some((path, quote)) => (
            quote,
            (!path.is_empty()).then(|| ProposalSource {
                label: path.clone(),
                target: LinkTarget {
                    route: "/specs".to_owned(),
                    search: Some(
                        [("path".to_owned(), Value::from(path))]
                            .into_iter()
                            .collect(),
                    ),
                },
            }),
        ),
        None => (None, None),
    };
    Some(ProposedChoice {
        choice_id: choices[index].id.clone(),
        quote,
        source,
    })
}

/// The fields every decision-derived item shares.
fn decision_base(
    decision: &OwnerDecision,
    projects: &Projects,
    item_type: ItemType,
    type_label: &str,
) -> WaitingItem {
    let mut item = blank(
        format!("dec:{}", decision.id),
        item_type,
        type_label,
        Category::Decisions,
        Queue::Decisions,
    );
    item.created_at = rfc3339(&decision.created_at);
    if let (Some(tree), Some(node)) = (&decision.tree_id, &decision.node_id) {
        item.node = Some(NodeRef {
            tree_id: tree.clone(),
            node_id: node.clone(),
        });
    }
    item.source = match (&decision.tree_id, &decision.subject_title) {
        (Some(tree), _) => format!("Tree {}", cut(tree, 24)),
        (None, Some(title)) => cut(title, 80),
        (None, None) => "Spec question".to_owned(),
    };
    projects.place(&mut item, projects.of_decision(decision).as_deref());
    if let Some(tree) = &decision.tree_id {
        item.links.push(link(
            "Open the tree",
            "/trees",
            &[("id", Value::from(tree.clone()))],
        ));
    }
    item
}

pub(super) fn fallback_item(decision: &OwnerDecision, projects: &Projects) -> WaitingItem {
    let is_decision = decision.kind == "decision";
    let body = decision_kind::strip_tag(&decision.question);
    let type_label = match decision_kind::kind_of(&decision.question) {
        "governance_file" => "Governance file",
        "widen_paths" => "Paths",
        "budget_raise" => "Budget",
        "ticket_ownership" => "Ticket",
        _ => "Question",
    };
    let item_type = match (is_decision, decision_kind::kind_of(&decision.question)) {
        (false, _) => ItemType::Other,
        (true, "widen_paths") => ItemType::Paths,
        (true, _) => ItemType::Question,
    };
    let mut item = decision_base(decision, projects, item_type, type_label);
    item.question = first_line(body);
    item.summary = item.question.clone();
    item.title = item.question.clone();
    if decision.tree_id.is_some() {
        item.impact = Some(Impact {
            text: PARKED.to_owned(),
            blocks: true,
        });
    }
    item.evidence = facts(vec![("Details", cut(&after_first_line(body), DETAILS_MAX))]);
    item.informational = !is_decision;
    item.answerable = is_decision;
    // D5: an answered decision can be put back to pending; a notice has no answer to take back.
    item.reopenable = is_decision;
    if is_decision {
        item.answer_consequence = Some(ANSWER_CONSEQUENCE.to_owned());
        if let Some(proposed) = decision
            .triage
            .proposed_answer
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            let mut accept = choice(
                "accept",
                "Accept",
                "Accepted",
                "Answers with the proposed text.",
                Tone::Affirm,
            );
            accept.answer = Some(proposed.to_owned());
            item.choices = vec![accept];
            item.proposal = link_proposal(
                &mut item.choices,
                proposed,
                decision.triage.citation.as_deref(),
                Some("accept"),
            );
        }
    }
    item
}

/// The merged item of a `land-owner-*` decision and the vcs request it waits on: ONE item,
/// `type=merge`, keyed by the decision (whose id carries the request). `approve` / `reject` are
/// the only answers the decision takes, so they are the two choices and the free text is closed.
pub fn land_owner_item(
    decision: &OwnerDecision,
    request: &RequestSummary,
    projects: &Projects,
) -> WaitingItem {
    let mut item = decision_base(decision, projects, ItemType::Merge, "Merge");
    let source = request.source.clone().unwrap_or_default();
    let target = request.target.clone().unwrap_or_default();
    item.title = cut(&format!("Land {source} into {target}"), LINE_MAX);
    item.summary = item.title.clone();
    item.question = "This landing changes the test map. Let it land?".to_owned();
    item.cause = "It changes the test map, so it waits for you.".to_owned();
    item.impact = Some(Impact {
        text: PARKED.to_owned(),
        blocks: true,
    });
    item.evidence = facts(vec![
        ("Queue request", format!("#{}", request.id)),
        ("Source", cut(&source, FACT_MAX)),
        ("Target", cut(&target, FACT_MAX)),
        ("Requested by", cut(&request.origin, 80)),
    ]);
    let mut approve = choice(
        "approve",
        "Merge",
        "Merged",
        "The branch lands and the tree carries on.",
        Tone::Affirm,
    );
    approve.answer = Some("approve".to_owned());
    let mut reject = choice(
        "reject",
        "Put away",
        "Put away",
        "The landing is refused and the branch stays where it is.",
        Tone::Neutral,
    );
    reject.answer = Some("reject".to_owned());
    item.choices = vec![approve, reject];
    if let Some(proposed) = decision.triage.proposed_answer.as_deref() {
        item.proposal = link_proposal(
            &mut item.choices,
            proposed,
            decision.triage.citation.as_deref(),
            None,
        );
    }
    item.links.push(link(
        "Open the git queue",
        "/git",
        &[("request", Value::from(request.id))],
    ));
    item
}

// ---------------------------------------------------------------------------------------------
// The whole inbox
// ---------------------------------------------------------------------------------------------

/// Oldest first; ties break on the id so the order is stable between reads.
pub fn sort_items(items: &mut [WaitingItem]) {
    items.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// Logs a source that failed and carries on without it: one unreadable table must not blank the
/// whole inbox.
fn or_skip<T, E: std::fmt::Display>(source: &str, result: Result<Vec<T>, E>) -> Vec<T> {
    result.unwrap_or_else(|error| {
        tracing::warn!(%error, source, "reading a waiting source failed");
        Vec::new()
    })
}

/// The stored Waiting payloads of the open decisions, by decision id. Unreadable gives none: every
/// decision then falls to the recogniser or the fallback.
pub(super) async fn stored_payloads(pool: &SqlitePool) -> HashMap<String, String> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, payload FROM decisions WHERE payload IS NOT NULL AND payload <> ''",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(%error, "reading stored waiting payloads failed");
        Vec::new()
    });
    rows.into_iter().collect()
}

/// The run a work node is on, when it has one.
async fn run_of_node(pool: &SqlitePool, node: &str) -> Option<u64> {
    let run: Option<Option<i64>> =
        sqlx::query_scalar("SELECT CAST(run_id AS INTEGER) FROM work_nodes WHERE id = ?")
            .bind(node)
            .fetch_optional(pool)
            .await
            .unwrap_or(None);
    run.flatten().and_then(|id| u64::try_from(id).ok())
}

/// Every thing that waits on the owner, built from the live rows and sorted by `created_at`.
pub async fn build_items(pool: &SqlitePool) -> Vec<WaitingItem> {
    let projects = Projects::load(pool).await;
    let approvals = crate::proposals::list_pending(pool).await;
    let team_actions = crate::proposals::list_pending_team_actions(pool).await;
    let recruits = crate::proposals::list_pending_recruits(pool, None).await;
    let exclusions = crate::governance::exclusion::pending_requests(pool).await;
    let wheel = wheel_requests(pool).await;
    let merges = crate::integrations::contacts::pending_merges(pool).await;
    // A merge for a tree that is over is closed here, so it never shows as waiting.
    if let Err(error) = vcs::close_merges_of_dead_trees(pool).await {
        tracing::warn!(%error, "closing the merges of dead trees failed");
    }
    let mut git = or_skip("git", vcs::waiting_on_a_person(pool).await);
    let decisions = or_skip(
        "decisions",
        crate::spec_backlog::store::list_owner_decisions_by_status(pool, Some("open")).await,
    );

    let stored = stored_payloads(pool).await;
    let sq_context = super::sq_item::load(pool).await;
    let mut items: Vec<WaitingItem> = Vec::new();
    for decision in &decisions {
        let paused = land_owner_request(&decision.id).and_then(|request| {
            let at = git
                .iter()
                .position(|row| row.id == request && row.status == STATUS_AWAITING_OWNER)?;
            Some(git.remove(at))
        });
        items.push(match paused {
            Some(request) => land_owner_item(decision, &request, &projects),
            None => {
                let payload = stored.get(&decision.id).map(String::as_str);
                // A fence park needs the run: for the recogniser's links and for the diff figures.
                let run_id = match &decision.node_id {
                    Some(node) if super::templates::is_fence_park(&decision.question) => {
                        run_of_node(pool, node).await
                    }
                    _ => None,
                };
                let mut item = decision_item_with(decision, &projects, payload, run_id);
                if let Some(run) = run_id.filter(|_| item.item_type == ItemType::Paths)
                    && let Ok(Some(diff)) =
                        crate::execution::run_diff::run_diff(pool, run as i64).await
                {
                    super::rich::apply_diff(&mut item, run, &diff);
                }
                if decision.id.starts_with("sq-") {
                    let ctx = sq_context.get(&decision.id).cloned().unwrap_or_default();
                    super::sq_item::apply(&mut item, decision, &ctx);
                }
                item
            }
        });
    }
    for row in or_skip("approvals", approvals).iter() {
        let mut item = approval_item(row, &projects);
        if item.item_type == ItemType::Push
            && let Some(cwd) = row.run_cwd.as_deref()
        {
            let input = payload(row);
            let branch = row
                .branch
                .clone()
                .unwrap_or_else(|| field(&input, "branch"));
            super::rich::attach_commits(&mut item, super::rich::push_commits(cwd, &branch).await);
        }
        items.push(item);
    }
    items.extend(
        or_skip("team actions", team_actions)
            .iter()
            .map(|row| team_action_item(row, &projects)),
    );
    items.extend(
        or_skip("recruits", recruits)
            .iter()
            .map(|row| recruit_item(row, &projects)),
    );
    items.extend(
        or_skip("exclusions", exclusions)
            .iter()
            .map(|row| exclusion_item(row, &projects)),
    );
    items.extend(
        or_skip("wheel", wheel)
            .iter()
            .map(|row| wheel_item(row, &projects)),
    );
    items.extend(or_skip("contacts", merges).iter().map(contact_merge_item));
    items.extend(git.iter().map(|row| vcs_item(row, &projects)));
    sort_items(&mut items);
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec_backlog::model::TriageMeta;

    fn proposal(id: i64, kind: &str, tool: Option<&str>, input: Option<&str>) -> Proposal {
        Proposal {
            id,
            kind: kind.to_owned(),
            status: "pending".to_owned(),
            run_id: Some(7),
            session_id: None,
            project_id: Some("proj-a".to_owned()),
            tool_name: tool.map(str::to_owned),
            reasoning: "Held because it writes outside the worktree.".to_owned(),
            tool_input: input.map(str::to_owned),
            read_from: None,
            created_at: "2026-12-14 09:30:00".to_owned(),
            decided_at: None,
            job_id: None,
            run_stage: None,
            item_ordinal: None,
            item_description: None,
            run_status: None,
            run_cwd: None,
            run_prompt: None,
            run_recent: None,
            team_run_id: None,
            team_name: Some("Ops".to_owned()),
            team_request: Some("Please hire a night shift".to_owned()),
            asked_by: Some("Dana".to_owned()),
            asked_for: None,
            job_low_task: Some("Nightly build".to_owned()),
            job_high_task: Some("Release train".to_owned()),
            action_class: None,
            culprit_segment: None,
            culprit_reason: None,
            segments_json: None,
            segments: None,
            run_mode: None,
            run_title: Some("Fix the login".to_owned()),
            node_id: None,
            branch: None,
            worktree_path: None,
            project_target: None,
        }
    }

    fn projects() -> Projects {
        let mut projects = Projects::default();
        projects
            .trees
            .insert("tree-1".to_owned(), "proj-a".to_owned());
        projects
            .specs
            .insert("spec-9".to_owned(), "proj-b".to_owned());
        projects
            .labels
            .insert("proj-a".to_owned(), "Alpha".to_owned());
        projects
    }

    fn decision(id: &str, question: &str) -> OwnerDecision {
        OwnerDecision {
            origin: "tree_decision".to_owned(),
            id: id.to_owned(),
            subject: "tree-1".to_owned(),
            subject_title: None,
            question: question.to_owned(),
            answer: None,
            status: "open".to_owned(),
            created_at: "2026-12-14T08:00:00Z".to_owned(),
            answered_at: None,
            kind: "decision".to_owned(),
            tree_id: Some("tree-1".to_owned()),
            node_id: Some("node-1".to_owned()),
            at: "2026-12-14T08:00:00Z".to_owned(),
            obsolete_reason: None,
            triage: TriageMeta::default(),
        }
    }

    fn request(status: &str) -> RequestSummary {
        RequestSummary {
            id: 41,
            op: "merge".to_owned(),
            project_id: "proj-a".to_owned(),
            repo_key: "repo".to_owned(),
            origin: "tree".to_owned(),
            status: status.to_owned(),
            created_at: "2026-12-14 08:05:00".to_owned(),
            source: Some("feature/x".to_owned()),
            target: Some("master".to_owned()),
            output_tail: None,
            failure_reason: Some("conflict in a.rs".to_owned()),
            resolution_run_id: None,
            resolution_attempts: 0,
            resolution_status: None,
            resolution_gate_status: None,
            resolution_worktree_gone: false,
            from_resolution: false,
        }
    }

    fn side(id: i64, name: &str) -> MergeSide {
        MergeSide {
            contact_id: id,
            addresses: vec![format!("{name}@example.com")],
            display_name: Some(name.to_owned()),
            messages_in: 3,
            verdict: None,
        }
    }

    fn text_of(item: &WaitingItem) -> Vec<String> {
        let mut texts = vec![
            item.title.clone(),
            item.summary.clone(),
            item.question.clone(),
            item.cause.clone(),
            item.project.clone(),
            item.source.clone(),
        ];
        for choice in &item.choices {
            texts.extend([
                choice.label.clone(),
                choice.past.clone(),
                choice.consequence.clone(),
            ]);
        }
        for block in &item.evidence {
            if let Evidence::Facts { rows } = block {
                for row in rows {
                    texts.extend([row.k.clone(), row.v.clone()]);
                }
            }
        }
        texts
    }

    /// The §S6.2 invariants every item must hold.
    fn assert_invariants(item: &WaitingItem) {
        // Three fixed slots: two choices plus Answer…; an item that is not answerable may put
        // a third choice in the Answer slot (the wheel's "Sign in in a window").
        let max = if item.answerable { 2 } else { 3 };
        assert!(
            item.choices.len() <= max,
            "{}: more choices than slots",
            item.id
        );
        let mut ids: Vec<&str> = item.choices.iter().map(|c| c.id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(
            ids.len(),
            item.choices.len(),
            "{}: duplicate choice id",
            item.id
        );
        if let Some(proposal) = &item.proposal {
            assert!(
                item.choices.iter().any(|c| c.id == proposal.choice_id),
                "{}: proposal names no choice",
                item.id
            );
        }
        if item.answerable {
            assert!(
                item.answer_consequence
                    .as_deref()
                    .is_some_and(|text| !text.trim().is_empty()),
                "{}: answerable without a consequence",
                item.id
            );
        }
        for link in &item.links {
            assert!(link.target.route.starts_with('/'), "{}: bad route", item.id);
        }
        for text in text_of(item) {
            assert!(
                !text.contains('<') && !text.contains('>'),
                "{}: markup",
                item.id
            );
        }
        assert!(
            DateTime::parse_from_rfc3339(&item.created_at).is_ok(),
            "{}: created_at {}",
            item.id,
            item.created_at
        );
        assert!(!item.id.is_empty() && item.id.contains(':'));
        assert!(
            !item.reopenable || (item.id.starts_with("dec:") && item.answerable),
            "{}: only an answerable decision is reopenable",
            item.id
        );
    }

    #[test]
    fn approval_is_a_plain_approval_with_facts_and_no_free_text() {
        let item = approval_item(
            &proposal(
                1,
                "action-approval",
                Some("Bash"),
                Some(r#"{"cmd":"rm a"}"#),
            ),
            &projects(),
        );
        assert_eq!(item.id, "prop:1");
        assert_eq!(item.item_type, ItemType::Approval);
        assert_eq!(item.queue, Queue::Approvals);
        assert!(!item.answerable && !item.reopenable);
        let ids: Vec<&str> = item.choices.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["approve", "decline-action"]);
        assert!(matches!(item.evidence[0], Evidence::Facts { .. }));
        assert_eq!(item.group.as_ref().unwrap().label, "Alpha");
        assert_eq!(item.run, Some(RunRef { id: 7 }));
        assert_invariants(&item);
    }

    #[test]
    fn approval_of_a_push_is_a_push() {
        let mut row = proposal(2, "action-approval", Some("push"), None);
        row.branch = Some("feature/x".to_owned());
        let item = approval_item(&row, &projects());
        assert_eq!(item.item_type, ItemType::Push);
        assert_eq!(item.title, "Push feature/x");
        assert_eq!(item.choices[0].label, "Push");
        assert_invariants(&item);
    }

    #[test]
    fn team_email_shows_recipient_subject_and_first_line() {
        let row = proposal(
            3,
            "team-action",
            Some("send_email"),
            Some(r#"{"to":"a@b.com","subject":"Hi","body":"\nFirst line\nSecond"}"#),
        );
        let item = team_action_item(&row, &projects());
        assert_eq!(item.id, "team:3");
        assert_eq!(item.item_type, ItemType::Email);
        let Evidence::Facts { rows } = &item.evidence[0] else {
            panic!("facts expected");
        };
        let keys: Vec<&str> = rows.iter().map(|r| r.k.as_str()).collect();
        assert_eq!(keys, ["To", "Subject", "Body"]);
        assert_eq!(rows[2].v, "First line");
        assert_eq!(item.choices[0].label, "Send");
        assert_eq!(item.choices[1].id, "reject");
        assert!(!item.answerable);
        assert_invariants(&item);
    }

    #[test]
    fn team_action_that_is_not_an_email_is_other() {
        let row = proposal(
            4,
            "team-action",
            Some("file_document"),
            Some(r#"{"path":"a.md"}"#),
        );
        let item = team_action_item(&row, &projects());
        assert_eq!(item.item_type, ItemType::Other);
        assert_eq!(item.category, Category::Other);
        assert_eq!(item.choices[0].label, "Approve");
        assert!(!item.answerable);
        assert_invariants(&item);
    }

    #[test]
    fn recruit_offers_grant_or_decline() {
        let item = recruit_item(
            &proposal(5, "agent-recruit", Some("Night operator"), None),
            &projects(),
        );
        assert_eq!(item.id, "recruit:5");
        assert_eq!(item.queue, Queue::Recruits);
        assert_eq!(item.choices[0].label, "Grant");
        assert_eq!(item.choices[1].label, "Decline");
        assert!(!item.answerable);
        assert_invariants(&item);
    }

    #[test]
    fn wheel_is_a_login_with_site_page_and_profile() {
        let request = WheelRequest {
            session_id: 9,
            proposal_id: 12,
            run_id: Some(3),
            project_id: None,
            profile_id: "work".to_owned(),
            requested_url: "https://user@bank.example.com/login?x=1".to_owned(),
            final_url: "https://bank.example.com/signin".to_owned(),
            opened_at: "2026-12-14 07:00:00".to_owned(),
        };
        let item = wheel_item(&request, &projects());
        assert_eq!(item.id, "wheel:12");
        assert_eq!(item.item_type, ItemType::Login);
        let Evidence::Facts { rows } = &item.evidence[0] else {
            panic!("facts expected");
        };
        assert_eq!(rows[0].v, "bank.example.com");
        assert_eq!(rows[1].v, "https://bank.example.com/signin");
        assert_eq!(rows[2].v, "work");
        assert_eq!(item.choices[0].label, "Sign in");
        assert_eq!(item.choices[1].label, "Block access");
        assert_eq!(item.choices[2].id, "approve-window");
        assert_eq!(item.choices.len(), 3);
        assert!(item.group.is_none());
        assert_eq!(item.project, "No project");
        assert_invariants(&item);
    }

    #[test]
    fn vcs_awaiting_owner_is_a_merge_and_a_blocked_request_is_other() {
        let merge = vcs_item(&request(STATUS_AWAITING_OWNER), &projects());
        assert_eq!(merge.item_type, ItemType::Merge);
        assert_eq!(merge.id, "vcs:41");
        assert_eq!(merge.choices[0].label, "Merge");
        assert_eq!(merge.choices[1].label, "Put away");
        assert_invariants(&merge);

        let blocked = vcs_item(&request("blocked"), &projects());
        assert_eq!(blocked.item_type, ItemType::Other);
        assert!(!blocked.answerable);
        assert_eq!(blocked.choices.len(), 1);
        assert_eq!(blocked.choices[0].id, "dismiss");
        assert_invariants(&blocked);

        let escalated = vcs_item(&request("escalated"), &projects());
        assert_eq!(escalated.choices[0].id, "dismiss");
        let other = vcs_item(&request("running"), &projects());
        assert!(other.choices.is_empty());
    }

    fn daemon_merge_into_tree(status: &str) -> RequestSummary {
        let mut row = request(status);
        row.origin = "daemon".to_owned();
        row.source = Some("master".to_owned());
        row.target = Some("tree/t".to_owned());
        row.output_tail = Some(
            "CONFLICT (content): Merge conflict in a.rs\nCONFLICT (content): Merge conflict in b.rs"
                .to_owned(),
        );
        row
    }

    #[test]
    fn an_exhausted_merge_escalation_shows_try_again_and_drop_branch() {
        let item = vcs_item(&daemon_merge_into_tree("escalated"), &projects());
        let labels: Vec<&str> = item.choices.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(labels, ["Try again", "Drop branch"]);
        assert_eq!(item.choices[0].id, VCS_RETRY_CHOICE);
        assert_eq!(item.choices[1].id, VCS_DROP_CHOICE);
        assert!(!item.answerable);
        assert_invariants(&item);

        let text = format!(
            "{} {} {} {}",
            item.title, item.summary, item.question, item.cause
        );
        assert!(!text.contains("Resolve this git request"));
        assert!(!text.contains("not yours") && !text.contains("not the owner"));

        // The conflict, both sides and the files, sits behind one disclosure.
        let Some(Evidence::List { summary, rows }) = item
            .evidence
            .iter()
            .find(|e| matches!(e, Evidence::List { .. }))
        else {
            panic!("a conflict list expected");
        };
        assert_eq!(summary.as_deref(), Some("Show conflict"));
        let rows: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(rows, ["master", "tree/t", "a.rs", "b.rs"]);

        // A merge that is not master into a tree keeps the one "Put away".
        let by_hand = vcs_item(&request("escalated"), &projects());
        assert_eq!(by_hand.choices[0].id, "dismiss");
        assert!(!by_hand.question.contains("Resolve this git request"));
    }

    #[tokio::test]
    async fn a_merge_for_a_dead_tree_never_reaches_waiting() {
        let pool = crate::testdb::fresh_pool().await;
        let repo = vcs::ResolvedRepo::synthetic("alpha", "C:/repo", "alpha");
        let op = vcs::Op::Merge {
            source: "master".into(),
            target: "tree/gone".into(),
        };
        let id = vcs::submit(&pool, &repo, &op, vcs::Origin::Daemon)
            .await
            .unwrap();
        sqlx::query("UPDATE vcs_requests SET status = 'escalated', attempts = 3 WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let items = build_items(&pool).await;
        assert!(items.iter().all(|i| i.id != format!("vcs:{id}")));
    }

    #[test]
    fn contact_merge_compares_kept_and_absorbed() {
        let suggestion = MergeSuggestion {
            proposal_id: 20,
            reasoning: "Same signature".to_owned(),
            created_at: "2026-12-14T06:00:00Z".to_owned(),
            keep: side(1, "Ana"),
            absorb: side(2, "Ana B"),
        };
        let item = contact_merge_item(&suggestion);
        assert_eq!(item.id, "merge:20");
        assert_eq!(item.item_type, ItemType::Contacts);
        let Evidence::Compare { tags, rows, .. } = &item.evidence[0] else {
            panic!("compare expected");
        };
        assert_eq!(tags, &["Kept".to_owned(), "Absorbed".to_owned()]);
        assert_eq!(rows[0].k, "Addresses");
        assert_eq!(item.choices[0].label, "Merge");
        assert_eq!(item.choices[1].label, "Different people");
        assert_invariants(&item);
    }

    #[test]
    fn exclusion_lists_both_jobs() {
        let item = exclusion_item(&proposal(6, "fleet-exclusion", None, None), &projects());
        assert_eq!(item.id, "excl:6");
        assert_eq!(item.item_type, ItemType::Exclusion);
        let Evidence::List { rows, .. } = &item.evidence[0] else {
            panic!("list expected");
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].text, "Nightly build");
        assert_eq!(item.choices[0].label, "Keep apart");
        assert_eq!(item.choices[1].label, "Let them overlap");
        assert_invariants(&item);
    }

    #[test]
    fn fallback_decision_without_a_proposal_has_no_choices() {
        let item = decision_item(
            &decision(
                "d-1",
                "Which cache should we use?\n\nRedis or in-memory, see the notes.",
            ),
            &projects(),
        );
        assert_eq!(item.id, "dec:d-1");
        assert_eq!(item.item_type, ItemType::Question);
        assert_eq!(item.question, "Which cache should we use?");
        assert_eq!(item.summary, item.question);
        assert_eq!(item.cause, "");
        assert!(item.choices.is_empty() && item.proposal.is_none());
        assert!(item.answerable);
        let impact = item.impact.as_ref().unwrap();
        assert_eq!(impact.text, PARKED);
        assert!(impact.blocks);
        let Evidence::Facts { rows } = &item.evidence[0] else {
            panic!("facts expected");
        };
        assert_eq!(rows[0].k, "Details");
        assert!(rows[0].v.contains("Redis or in-memory"));
        assert_eq!(item.node.as_ref().unwrap().node_id, "node-1");
        assert_eq!(item.group.as_ref().unwrap().key, "proj-a");
        assert_invariants(&item);
    }

    #[test]
    fn fallback_decision_cuts_a_long_first_line_and_long_details() {
        let long = format!("{}\n{}", "q".repeat(500), "d".repeat(5000));
        let item = decision_item(&decision("d-2", &long), &projects());
        assert!(item.question.chars().count() <= LINE_MAX);
        let Evidence::Facts { rows } = &item.evidence[0] else {
            panic!("facts expected");
        };
        assert!(rows[0].v.chars().count() <= DETAILS_MAX);
        assert_invariants(&item);
    }

    #[test]
    fn fallback_decision_with_a_proposed_answer_gets_one_accept_choice() {
        let mut row = decision("d-3", "Use Redis?");
        row.triage.proposed_answer = Some("Yes, use Redis.".to_owned());
        row.triage.citation = Some(
            r#"{"spec_path":"specs/cache.md","section":"3","quote":"Redis is the default"}"#
                .to_owned(),
        );
        let item = decision_item(&row, &projects());
        assert_eq!(item.choices.len(), 1);
        let accept = &item.choices[0];
        assert_eq!(accept.label, "Accept");
        assert_eq!(accept.answer.as_deref(), Some("Yes, use Redis."));
        assert!(accept.is_proposal);
        assert_eq!(accept.consequence, "Answers with the proposed text.");
        let proposal = item.proposal.as_ref().unwrap();
        assert_eq!(proposal.choice_id, "accept");
        assert_eq!(proposal.quote.as_deref(), Some("Redis is the default"));
        assert_eq!(proposal.source.as_ref().unwrap().label, "specs/cache.md");
        assert_invariants(&item);
    }

    #[test]
    fn an_unparseable_citation_leaves_the_proposal_without_a_quote() {
        let mut row = decision("d-4", "Use Redis?");
        row.triage.proposed_answer = Some("Yes".to_owned());
        row.triage.citation = Some("not json".to_owned());
        let item = decision_item(&row, &projects());
        let proposal = item.proposal.as_ref().unwrap();
        assert!(proposal.quote.is_none() && proposal.source.is_none());
        assert_invariants(&item);
    }

    #[test]
    fn a_notice_is_informational_and_cannot_be_answered() {
        let mut row = decision("pending-1", "The disk is almost full.");
        row.kind = "notice".to_owned();
        row.triage.proposed_answer = Some("ignore".to_owned());
        let item = decision_item(&row, &projects());
        assert_eq!(item.item_type, ItemType::Other);
        assert!(item.informational && !item.answerable);
        assert!(item.choices.is_empty() && item.proposal.is_none());
        assert_invariants(&item);
    }

    #[test]
    fn a_spec_question_takes_its_spec_project_and_has_no_impact() {
        let mut row = decision("sq-1", "Is the cap 10 or 20?");
        row.origin = "spec_question".to_owned();
        row.tree_id = None;
        row.node_id = None;
        row.subject = "spec-9".to_owned();
        let item = decision_item(&row, &projects());
        assert!(item.impact.is_none());
        assert!(item.node.is_none());
        assert_eq!(item.group.as_ref().unwrap().key, "proj-b");
        assert_eq!(item.group.as_ref().unwrap().label, "proj-b");
        assert_invariants(&item);
    }

    #[test]
    fn a_decision_of_no_known_tree_or_spec_has_no_group() {
        let mut row = decision("d-5", "Anything?");
        row.tree_id = Some("tree-unknown".to_owned());
        let item = decision_item(&row, &projects());
        assert!(item.group.is_none());
        assert_eq!(item.project, "No project");
    }

    #[test]
    fn land_owner_decision_and_vcs_row_are_one_merge_item() {
        let row = decision("land-owner-41-abcdef", "The landing waits.");
        assert_eq!(land_owner_request(&row.id), Some(41));
        let item = land_owner_item(&row, &request(STATUS_AWAITING_OWNER), &projects());
        assert_eq!(item.item_type, ItemType::Merge);
        assert_eq!(item.id, "dec:land-owner-41-abcdef");
        assert_eq!(item.choices[0].answer.as_deref(), Some("approve"));
        assert_eq!(item.choices[1].answer.as_deref(), Some("reject"));
        assert!(!item.answerable);
        assert_eq!(item.group.as_ref().unwrap().key, "proj-a");
        assert_invariants(&item);
    }

    #[test]
    fn a_proposed_approve_marks_the_matching_land_owner_choice() {
        let mut row = decision("land-owner-41-abcdef", "The landing waits.");
        row.triage.proposed_answer = Some("Approve".to_owned());
        let item = land_owner_item(&row, &request(STATUS_AWAITING_OWNER), &projects());
        assert_eq!(item.proposal.as_ref().unwrap().choice_id, "approve");
        assert!(item.choices[0].is_proposal && !item.choices[1].is_proposal);
        assert_invariants(&item);
    }

    #[test]
    fn land_owner_request_reads_only_its_own_ids() {
        assert_eq!(land_owner_request("land-owner-7-ab"), Some(7));
        assert_eq!(land_owner_request("d-7"), None);
        assert_eq!(land_owner_request("land-owner-x-ab"), None);
    }

    #[test]
    fn markup_in_a_payload_is_defanged() {
        let row = proposal(
            8,
            "team-action",
            Some("send_email"),
            Some(r#"{"to":"a@b.com","subject":"<b>Hi</b>","body":"<script>x</script>"}"#),
        );
        assert_invariants(&team_action_item(&row, &projects()));
    }

    #[test]
    fn timestamps_become_rfc3339() {
        assert_eq!(rfc3339("2026-12-14 09:30:00"), "2026-12-14T09:30:00Z");
        assert_eq!(rfc3339("2026-12-14T09:30:00+01:00"), "2026-12-14T08:30:00Z");
        assert_eq!(rfc3339("2026-12-14 09:30:00.250"), "2026-12-14T09:30:00Z");
        assert_eq!(rfc3339("garbage"), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn items_sort_by_created_at_then_id() {
        let mut late = decision_item(&decision("d-b", "B?"), &projects());
        late.created_at = "2026-12-14T10:00:00Z".to_owned();
        let mut early = decision_item(&decision("d-c", "C?"), &projects());
        early.created_at = "2026-12-14T08:00:00Z".to_owned();
        let mut tie = decision_item(&decision("d-a", "A?"), &projects());
        tie.created_at = "2026-12-14T08:00:00Z".to_owned();
        let mut items = vec![late, early, tie];
        sort_items(&mut items);
        let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["dec:d-a", "dec:d-c", "dec:d-b"]);
    }

    const FENCE_TEXT: &str = "Branch api cannot merge into feat/tree: it changed files outside its declared paths [core/src/api.rs]: core/src/hooks/pretool.rs, core/src/hooks/other.rs. Move that change to the branch that owns those paths.";

    #[test]
    fn a_stored_gate_red_payload_builds_the_rich_item() {
        use crate::waiting::gate_red::{FirstFailure, GateFailure, payload};
        let failure = GateFailure {
            total: Some(412),
            failed: Some(3),
            tests: vec!["a::one".into(), "b::two".into()],
            first: Some(FirstFailure {
                test: Some("a::one".into()),
                message: Some("boom".into()),
                file: Some("x.rs".into()),
                line: Some(2),
            }),
        };
        let stored = payload(&failure, Some(77)).to_string();
        let row = decision("d-g", "The gate went red.\nDetails.");
        let item = decision_item_with(&row, &projects(), Some(&stored), None);
        assert_eq!(item.id, "dec:d-g");
        assert_eq!(item.item_type, ItemType::GateRed);
        assert_eq!(item.summary, "3 of 412 tests failed");
        assert_eq!(item.choices[0].id, "reopen");
        assert!(item.answerable && item.answer_consequence.is_some());
        assert!(matches!(item.evidence[0], Evidence::List { .. }));
        assert_eq!(item.created_at, "2026-12-14T08:00:00Z");
        assert_eq!(item.group.as_ref().unwrap().key, "proj-a");
        assert!(item.links.iter().any(|l| l.label == "Gate log"));
        assert_invariants(&item);
    }

    #[test]
    fn a_stored_paths_payload_restores_the_choice_answers() {
        use crate::waiting::templates::{REVERT_ANSWER, WIDEN_ANSWER, fence_payload};
        let files = vec!["core/src/hooks/pretool.rs".to_owned()];
        let stored = fence_payload(FENCE_TEXT, &files, None).unwrap().to_string();
        let item = decision_item_with(&decision("d-p", "free"), &projects(), Some(&stored), None);
        assert_eq!(item.item_type, ItemType::Paths);
        assert_eq!(item.choices[0].answer.as_deref(), Some(WIDEN_ANSWER));
        assert_eq!(item.choices[1].answer.as_deref(), Some(REVERT_ANSWER));
        assert_invariants(&item);
    }

    #[test]
    fn a_fence_text_without_a_payload_builds_a_paths_item() {
        let row = decision("d-f", FENCE_TEXT);
        let item = decision_item_with(&row, &projects(), None, Some(9));
        assert_eq!(item.item_type, ItemType::Paths);
        let Evidence::Files { rows, .. } = &item.evidence[0] else {
            panic!("files expected");
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(item.choices.len(), 2);
        assert!(item.choices.iter().all(|c| c.answer.is_some()));
        assert!(item.links.iter().any(|l| l.label == "Run #9"));
        assert_invariants(&item);
    }

    #[test]
    fn a_bad_payload_falls_back() {
        for stored in ["not json", "[1,2]", r#"{"choices":"nope"}"#] {
            let row = decision("d-b", "Which cache?\nDetails here.");
            let item = decision_item_with(&row, &projects(), Some(stored), None);
            assert_eq!(item.item_type, ItemType::Question, "{stored}");
            assert!(item.choices.is_empty());
            assert_eq!(item.question, "Which cache?");
            assert_invariants(&item);
        }
    }

    #[tokio::test]
    async fn an_empty_database_builds_no_items() {
        let pool = crate::testdb::fresh_pool().await;
        assert!(build_items(&pool).await.is_empty());
    }
}
