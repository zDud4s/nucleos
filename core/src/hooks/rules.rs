//! The hook payloads and what a decision is read against: the run snapshot, the project's shell and GitHub rules, and the hook's time budget.

use super::*;

#[derive(Deserialize)]
pub struct PreToolUsePayload {
    // The run this decision is for. `run_id == runs.id` — injected into the CLI's environment as
    // NUCLEOS_RUN_ID and echoed back by the hook script; there is no second identifier.
    pub run_id: i64,
    pub tool_name: String,
    #[serde(default)]
    pub tool_input: Value,
    // Who made the call, as the hook read it from the CLI's input: the subagent id and its type.
    // Absent on a top-level call. Carried for the role policy; no decision reads them yet.
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub agent_type: Option<String>,
    /// The hook saw subagent markers on a call that has no usable `agent_id`.
    #[serde(default)]
    pub subagent: bool,
}

/// What arrives with a `PostToolUse`/`PostToolUseFailure` report: the OUTCOME of a call this
/// daemon already decided about, never a second decision.
#[derive(Deserialize)]
pub struct PostToolUsePayload {
    // Same claim-vs-key relationship `posttooluse_outcome` resolves for `PreToolUsePayload::run_id`
    // above: a scoped key names its own run and this claim is dropped; a key naming no run leaves
    // the claim as the only identifier there is.
    pub run_id: i64,
    pub tool_name: String,
    #[serde(default)]
    pub tool_input: Value,
    // The field `PreToolUsePayload` has no reason to carry, and the reason this payload exists:
    // `tool_response` is a `PostToolUse`-only field of the CLI's hook protocol. It turns a barrier
    // that only judges INTENT into a ledger that also knows the RESULT.
    #[serde(default)]
    pub tool_response: Value,
    // Echoed by the hook so admission can return the grant it handed this call.
    #[serde(default)]
    pub tool_use_id: Option<String>,
    // The CLI's `hook_event_name`, echoed back so a success (`PostToolUse`) and a failure
    // (`PostToolUseFailure`) are told apart once they reach `shadow::record_outcome`, which stores
    // it verbatim in `outcome_event`. No `#[serde(default)]`: every real invocation of this hook
    // carries it, and a payload that does not is exactly the malformed input this route should
    // refuse to guess about.
    pub event: String,
}

// Defined beside the classifier, which builds it, so the lib does not depend on `hooks` above it.
pub use crate::governance::classifier::Decision;

/// What `/hooks/pretooluse-decision` answers: a [`Decision`] and, optionally, a replacement tool
/// input. The CLI reads `updatedInput` only on an allow. New answer fields go here, never on
/// `Decision`, which is also what the rule walk and its tests read back.
#[derive(Serialize)]
pub struct PreToolUseAnswer {
    #[serde(flatten)]
    pub decision: Decision,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_input: Option<Value>,
    /// Text the hook forwards as `hookSpecificOutput.additionalContext`, on an allow only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additional_context: Option<String>,
}

/// What the hook already read about the run, as the resolver's request needs it. A struct and not
/// positional arguments: several are `i64`-ish and in a row, and swapped at the call they would
/// compile and record the wrong lineage.
pub(super) struct RunSnapshot<'a> {
    pub(super) run_id: i64,
    pub(super) lineage_root: i64,
    pub(super) shadow_decision_id: Option<i64>,
    pub(super) project_id: Option<&'a str>,
    pub(super) cwd: &'a str,
}

/// The block this call is, as the resolver is asked about it.
pub(super) fn resolve_asked(
    event: crate::judge::resolve::Event,
    run: &RunSnapshot<'_>,
    payload: &PreToolUsePayload,
    classification: &classifier::Classification,
) -> crate::judge::resolve::Asked {
    crate::judge::resolve::Asked {
        run_id: run.run_id,
        lineage_root_id: run.lineage_root,
        event,
        event_ref: run.shadow_decision_id,
        project_id: run.project_id.map(str::to_owned),
        subject: crate::judge::resolve::Subject::Call {
            tool_name: payload.tool_name.clone(),
            tool_input: payload.tool_input.clone(),
            cwd: run.cwd.to_owned(),
            action_class: classification.action_class,
        },
    }
}

/// A refusal that never becomes an approval, however its caller fails.
pub(super) fn deny_with(reason: &str) -> Decision {
    Decision {
        decision: "deny".to_owned(),
        reason: reason.to_owned(),
    }
}

/// A run's project shell rules as they reached the decision — the case where they could not be read
/// included.
///
/// That second case is why this is a type and not a bare `ShellRules`: `classify` has no
/// vocabulary for "I could not read them", and handed an empty pair it answers as for a project
/// that declared nothing, which is wrong for a project that declared a `deny`.
pub(super) enum ProjectRules {
    /// What the project declared — and an empty pair when there was no project to ask, or when the
    /// call is one no rule could reach. Both of those are the whole truth rather than a stand-in.
    Declared(crate::project::policy::ShellRules),
    /// The table would not answer. Carries NO lists: a state holding both "unreadable" and a set of
    /// rules is one nothing can act on.
    Unreadable,
}

/// The empty pair `declared()` hands back when there is nothing to hand back.
///
/// A `static` because that method returns a reference, and a `const` will not do: a `const` is
/// inlined at each use site, so `&NO_SHELL_RULES` borrows a temporary, and rvalue static promotion
/// refuses any type with drop glue (`ShellRules` holds three `Vec`s), so `declared()` would fail
/// with `E0515`.
///
/// It is also why `ShellRules::deny_writes` is a `Vec` of pairs and not a map keyed by tool:
/// `HashMap::new()` is not a `const fn`.
pub(super) static NO_SHELL_RULES: crate::project::policy::ShellRules =
    crate::project::policy::ShellRules {
        allow: Vec::new(),
        deny: Vec::new(),
        deny_writes: Vec::new(),
    };

impl ProjectRules {
    /// Nothing declared and nothing failed: a run with no project, or a tool call whose verdict the
    /// rules could not change anyway. Unlike `Unreadable`, nothing here needs repairing afterwards.
    pub(super) fn none() -> Self {
        Self::Declared(crate::project::policy::ShellRules::default())
    }

    pub(super) fn declared(&self) -> &crate::project::policy::ShellRules {
        match self {
            Self::Declared(rules) => rules,
            // Classified under an empty pair and repaired afterwards by `downgrade_if_unreadable`;
            // neither half is right on its own.
            Self::Unreadable => &NO_SHELL_RULES,
        }
    }

    /// Whether the project's refusals are actually in hand.
    ///
    /// Read by the grant lookup as well as by the downgrade: an authorization taken out earlier is
    /// not a key to a refusal nobody can read.
    pub(super) fn were_read(&self) -> bool {
        matches!(self, Self::Declared(_))
    }

    /// Repairs the one answer an empty stand-in could have got wrong.
    ///
    /// An unreadable list is an unreadable `deny`, and a refusal nobody can read must not be spent
    /// as a free pass — so a command that came back `allow` costs an approval prompt instead.
    ///
    /// **Only the `allow` is touched.** A `deny` downgraded to `pending_approval` would turn a
    /// refusal into something a person can approve. An existing `pending_approval` is already the
    /// answer this gives.
    ///
    /// **The class is left exactly as the classifier named it, which is only safe because the
    /// grant lookup is gated on `were_read`.** A class is a fact about the COMMAND (`read-local`,
    /// `vcs-local`), so one invented here would put a row on the scoreboard naming an error rather
    /// than an action. But this method emits a `pending_approval` carrying an allow-only class,
    /// which puts `read-local` and its siblings within reach of the grant table (the grant check
    /// only runs for a `pending_approval`): without the gate, one prior approval of `read-local`
    /// would let `ls -la` through under a project that denies `ls` while its rules are unreadable.
    pub(super) fn downgrade_if_unreadable(
        &self,
        classification: classifier::Classification,
    ) -> classifier::Classification {
        if self.were_read() || classification.decision.decision != "allow" {
            return classification;
        }
        let reason = "this project's shell rules could not be read, and a refusal nobody can read \
                      is not a permission"
            .to_owned();
        classifier::Classification {
            decision: Decision {
                decision: "pending_approval".to_owned(),
                reason: reason.clone(),
            },
            action_class: classification.action_class,
            culprit: Some(classifier::Culprit {
                segment: String::new(),
                reason: reason.clone(),
            }),
            segments: classification.segments,
            reason,
        }
    }
}

/// The project's two shell lists, read at decision time and never cached: a prefix declared a minute
/// ago has to bind the command attempted now, and a cached refusal is one that goes on being lifted
/// for as long as the cache lives.
///
/// **No project is not a failed read.** A run whose row names no project has no project `deny` that
/// could be lost, so an empty pair is the whole truth there; only the `Err` arm answers
/// `Unreadable`.
///
/// **Asked only about a call whose verdict the rules could reach** (`classifier::reads_shell_rules`,
/// the caller's check). Not for the cost of the read but of its FAILURE: `Unreadable` turns every
/// `allow` into an approval prompt, and a transient `SQLITE_BUSY` would park a run on its next
/// `Read`.
pub(super) async fn shell_rules_of(state: &AppState, project_id: Option<&str>) -> ProjectRules {
    let Some(project_id) = project_id else {
        return ProjectRules::none();
    };
    match crate::project::policy::shell_rules(&state.pool, project_id).await {
        Ok(declared) => ProjectRules::Declared(declared),
        Err(error) => {
            tracing::warn!(
                project_id,
                %error,
                "pretooluse-decision: could not read this project's shell rules — an allow costs an approval instead"
            );
            ProjectRules::Unreadable
        }
    }
}

/// The GitHub policy this decision is taken under: the machine default from `~/.nucleos/github.yaml` with
/// the project's declared operations laid over it, read at decision time and never cached.
///
/// Like `shell_rules_of` for the other table. The run's project comes off the row that already
/// named it, never off `vcs::project_for_worktree`, which spawns a `git rev-parse` in front of a
/// person's keystrokes.
///
/// **A failed read costs autonomy and nothing else, so the SWALLOWING reader is right here and
/// there is no `ProjectRules::Unreadable` shape.** `project_policy::github_ops` turns an unreadable
/// table into an empty `Vec`, and an empty overlay is the machine default because `for_project`
/// adds rather than replaces: the worst a database hiccup does is withhold declared operations. The
/// shell rules run the other way (an unreadable list is an unreadable `deny`, and losing that would
/// be an allow), so that side needs the `Result` reader and the downgrade.
///
/// Borrowed when there is nothing to lay over: a run with no project has no rows, so the machine
/// default is the whole answer.
pub(super) async fn github_policy_of<'a>(
    state: &'a AppState,
    project_id: Option<&str>,
) -> std::borrow::Cow<'a, crate::integrations::github::Policy> {
    match project_id {
        Some(project_id) => std::borrow::Cow::Owned(
            state
                .github
                .policy_for_project(&state.pool, project_id)
                .await,
        ),
        None => std::borrow::Cow::Borrowed(&state.github.policy),
    }
}

/// The time this daemon spends on one decision request, counted from when the request began.
/// `core/hooks/ask_daemon.py` waits longer than this: `GATE_TIMEOUT_SECONDS` (20 s) per attempt on
/// `/hooks/pretooluse-decision`, with `GATE_TIMEOUT_RETRIES` (one) retry as a fresh request. Past
/// the hook's timeout it refuses ("fails closed") and an answer decided afterwards is never
/// delivered. The budget stays inside the hook's wait on purpose, so a slow judge or git probe is
/// cut short here and the decision still arrives; keep it strictly below `GATE_TIMEOUT_SECONDS`
/// (a test in `hooks.rs` reads that literal and pins the order). The hook entry's own timeout is
/// thirty days (`autopilot::HOOK_TIMEOUT_SECONDS`), so the CLI is never the first to give up.
pub(super) const HOOK_BUDGET: Duration = Duration::from_secs(15);

/// What still has to happen after the judge returns: pausing for approval, recording, answering.
pub(super) const AFTER_JUDGE_MARGIN: Duration = Duration::from_secs(1);

/// Under this much remaining budget the judge is not asked to rule at all: it only observes
/// (detached) and the classifier decides. A wait that short buys no answer worth the risk.
pub(super) const JUDGE_FLOOR: Duration = Duration::from_millis(500);

/// How long the judge may be waited for, given when the hook's request began: `JUDGE_DEADLINE` at
/// most, less whatever the git probes before it already spent, and `None` below `JUDGE_FLOOR`.
pub(super) fn judge_wait(started: Instant) -> Option<Duration> {
    let remaining = HOOK_BUDGET
        .saturating_sub(started.elapsed())
        .saturating_sub(AFTER_JUDGE_MARGIN);
    (remaining >= JUDGE_FLOOR).then(|| remaining.min(crate::judge::JUDGE_DEADLINE))
}
