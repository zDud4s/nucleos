//! The PreToolUse decision: `pretooluse_decision` and the one function that walks every rule in order.

use super::*;

mod additive_claims;
mod approved_ticket;
mod filter_rewrite;
mod generated_context;
mod hook_budget;
mod job_tools;
mod leaf_self_check;
mod leaf_tests;
mod node_checkout;
mod node_context;
mod own_merge;
#[cfg(test)]
mod query_count_tests;
mod queued_git;
mod run_cache;
mod web_builtin;

use filter_rewrite::filter_rewrite;
pub use generated_context::is_generated_context_file;
use job_tools::{job_id_of, job_node_web_builtin};
use leaf_self_check::leaf_self_check_admitted;
use node_checkout::node_checkout_decision;
use queued_git::{Queueable, queued_git_decision};

pub async fn pretooluse_decision(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(payload): Json<PreToolUsePayload>,
) -> Json<PreToolUseAnswer> {
    let run_id = match &scope {
        Scope::Run(id) => *id,
        _ => payload.run_id,
    };
    let tool_name = payload.tool_name.clone();
    let tool_input = payload.tool_input.clone();
    tracing::debug!(run_id, agent_id = ?payload.agent_id, agent_type = ?payload.agent_type, "pretooluse: caller");
    let started = Instant::now();
    // Every tool call is a sign of life of the node that owns the run, throttled inside.
    let pool = state.pool.clone();
    let beat = tokio::spawn(async move {
        crate::tree_job::heartbeat::beat_run(&pool, run_id).await;
    });
    let _ = hook_budget::bounded(hook_budget::HEARTBEAT_LIMIT, run_id, "heartbeat", beat).await;
    let Json(decision) = pretooluse_decision_from(state.clone(), scope, payload, started).await;
    let updated_input = if matches!(decision.decision.as_str(), "allow" | "asking") {
        let rewrite = filter_rewrite(&state, run_id, &tool_name, &tool_input);
        hook_budget::within(started, run_id, "filter rewrite", rewrite)
            .await
            .flatten()
    } else {
        None
    };
    // On an allow only (a refusal already says why): a run offered a ticket is told it is its own,
    // and a node run in its warn band is told to split. Both reach it, neither replaces the other.
    // Fail open: a notice that cannot be read now stays unread, and the next call asks again.
    let additional_context = if decision.decision == "allow" {
        let now = chrono::Utc::now();
        // Taking the notices marks them read, so it is never cut short: with little time left
        // they stay unread for the next call.
        let mut parts = if hook_budget::room_for_uncut_write(started) {
            crate::task_claims::sessions::take_run_notices(&state.pool, run_id, now)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(run_id, %error, "pretooluse-decision: could not read the run's ticket notices");
                    Vec::new()
                })
        } else {
            Vec::new()
        };
        let hints = node_context::hints(&state, run_id, &tool_name, &tool_input);
        parts.extend(
            hook_budget::within(started, run_id, "node hints", hints)
                .await
                .unwrap_or_default(),
        );
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    } else {
        None
    };
    Json(PreToolUseAnswer {
        decision,
        updated_input,
        additional_context,
    })
}

/// Whether any simple command of the line is `git [global options] push ...`. Deliberately wider
/// than the queue's own `push_from_command`, which refuses some push shapes outright: for a grant
/// that must not cover a push, every push shape counts.
fn command_runs_git_push(command: &str) -> bool {
    crate::execution::vcs::directed_segments(command)
        .iter()
        .any(|segment| {
            let mut words = segment.command.split_whitespace();
            if words.next().map(|word| word.rsplit(['/', '\\']).next()) != Some(Some("git")) {
                return false;
            }
            while let Some(word) = words.next() {
                if matches!(
                    word,
                    "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace"
                ) {
                    words.next();
                } else if !word.starts_with('-') {
                    return word == "push";
                }
            }
            false
        })
}

/// `pretooluse_decision` with the moment the request began taken as a parameter, so the budget the
/// judge may spend (`judge_wait`) can be tested without sleeping through the probes that use it up.
pub(super) async fn pretooluse_decision_from(
    state: AppState,
    scope: Scope,
    mut payload: PreToolUsePayload,
    started: Instant,
) -> Json<Decision> {
    // `run_id` arrives in the body, which makes it a claim the caller makes about itself, and every
    // branch below reads `mode` from it. A scoped key names its own run, and the daemon resolved
    // that name from its own state rather than from anything the caller chose — so the key decides
    // and the claim is dropped. A run cannot borrow another run's rules, or spend another run's
    // denial allowance to have it stopped, because it has no way to say which run it is.
    //
    // The claim is dropped, not compared-and-refused: a CLI kept alive across turns is handed its
    // environment once, at spawn, and `ask_daemon.py` echoes `NUCLEOS_RUN_ID` out of it, so from the
    // second turn on a comparison would refuse every tool call the conversation made.
    //
    // A key that names no run — the control token an orchestrator turn carries, which it can hold
    // because `ToolPolicy::McpOnly` leaves it no way to read its own environment — leaves the claim
    // as the only identifier there is. Hence the fallback, and hence no `deny` here: the claim is
    // still the truth for exactly the callers that cannot usefully lie about it.
    let run_id = match scope {
        Scope::Run(id) => id,
        _ => payload.run_id,
    };
    // Corrected IN the payload, and not merely beside it. Every branch below is handed `&payload`
    // and several read the id back out of it — `rooted_decision` checks the read-untrusted barrier
    // with it, `assistant_decision` both checks and SETS it — so leaving the claim in place would
    // leave it stale in the ones that decide with it.
    //
    // This is the hole a kept process opens: from the second turn on `ask_daemon.py` echoes the
    // FIRST turn's id. A turn that read a stranger's text is marked on its own row; a barrier
    // reading the first turn's row finds nothing there, and the ordering rule would hold on turn
    // one and be walked around on every turn after it.
    payload.run_id = run_id;

    // Validate run_id against runs actually in flight before trusting anything derived from it: the
    // hook's environment sits inside the same cooperative trust model as the token, so the core
    // never blindly trusts what the hook sends.
    let is_in_flight = state
        .run_handles
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_key(&run_id);

    // `mode` is resolved for EVERY request, in flight or not, because it decides WHICH set of rules
    // applies — and a run that has left `run_handles` is exactly when defaulting to `real` is most
    // dangerous: the classifier permits `Read` there, so an email triage run would be handed the one
    // tool the pillar exists to keep away from a stranger's text. `cwd` stays behind the in-flight
    // check: it only feeds the classifier's path sensitivity, which is meaningful for a run that is
    // actually executing.
    //
    // `project_id` sits with `mode` and NOT with `cwd`: a project's two shell lists say what may run
    // at all, not where a path may point, and a run that has left `run_handles` is precisely when
    // losing that project's `deny` would cost the most.
    //
    // `permission_mode` is the turn's SNAPSHOT: what governs `plan` (the CLI's own flag, fixed at
    // spawn) and what non-chat callers are held to. A rooted conversation's live rung comes from
    // `rooted_turn` instead, so moving the selector mid-turn takes effect on the next call. NULL
    // means no CLI turn wrote one (every autopilot run, every turn the local brain answered) and
    // reads as `Auto`.
    // `judge` is the SNAPSHOT the run was launched with, so changing a project's judge while a run
    // is working does not change the rules underneath it. `off` when the row is gone.
    // The lineage root rides along for the resolver's mark. NULL means this run is its own root,
    // hence the COALESCE; an absent row is its own root too, with nothing to match.
    // `job_id` and the run's `judge_resolve` snapshot ride along too, for the resolver's
    // eligibility.
    //
    // All of it comes from `run_cache`, one joined read per run per `run_cache::TTL` instead of one
    // per tool call. `permission_mode` is therefore at most that old; see the module for why that
    // is acceptable and what stays fresh.
    let facts = run_cache::run_facts(&state, run_id, is_in_flight).await;
    let (cwd, mode, project_id, permission, judge_snapshot, lineage_root, job_id, resolve_snapshot) =
        match facts.as_ref().map(|found| {
            found.as_deref().map(|f| {
                (
                    f.cwd.clone(),
                    f.mode.clone(),
                    f.project_id.clone(),
                    f.permission_mode.clone(),
                    f.judge.clone(),
                    f.lineage_root,
                    f.job_id,
                    f.judge_resolve.clone(),
                )
            })
        }) {
            Ok(Some((
                cwd,
                mode,
                project_id,
                permission,
                judge,
                lineage_root,
                job_id,
                judge_resolve,
            ))) => (
                is_in_flight.then_some(cwd).flatten(),
                mode,
                project_id,
                permission.as_deref().map_or(
                    crate::chats::PermissionMode::Auto,
                    crate::chats::PermissionMode::from_wire,
                ),
                crate::judge::JudgeMode::from_db_str(&judge)
                    .unwrap_or(crate::judge::JudgeMode::Off),
                lineage_root,
                job_id,
                crate::judge::JudgeMode::from_db_str(&judge_resolve)
                    .unwrap_or(crate::judge::JudgeMode::Off),
            ),
            Ok(None) => (
                None,
                "real".to_owned(),
                None,
                crate::chats::PermissionMode::Auto,
                crate::judge::JudgeMode::Off,
                run_id,
                None,
                crate::judge::JudgeMode::Off,
            ),
            // `mode` decides WHICH set of rules applies, so an unreadable one cannot resolve to the
            // most permissive of them. `Ok(None)` above can safely default to `real` because the row is
            // genuinely absent — there is no run whose rules we are guessing at. An `Err` is different:
            // the run may well be a triage or shadow run whose barrier we would be stepping over, and
            // the pool this reads through is shared with feed appends and run-status writes, so
            // SQLITE_BUSY under contention is an ordinary event rather than a theoretical one.
            Err(error) => {
                tracing::warn!(
                    run_id = run_id,
                    %error,
                    "pretooluse-decision: failed to resolve the run's mode — failing closed"
                );
                return Json(Decision {
                    decision: "deny".to_owned(),
                    reason: "could not resolve the run's mode — failing closed".to_owned(),
                });
            }
        };

    // Second barrier for triage. A triage run is launched with no tools at all (barrier 1), so a tool
    // call arriving here means barrier 1 is not in force — which is the entire reason this branch
    // exists. There is no allowlist and no read-only exception: the run's whole job is to read text
    // a stranger wrote and answer with a verdict, and every tool is a way for that text to act.
    //
    // It returns before the classifier, so it never terminates the run and never mints a proposal.
    if mode == crate::integrations::email::TRIAGE_MODE {
        // Only a run that is actually executing can have reached a tool through barrier 1, and that
        // is the alarming case. The startup verification deliberately probes this branch with a
        // throwaway row that is NOT in flight, so warning on both would fire a false alarm on every
        // single boot — and an alarm that cries wolf at startup is one nobody reads when it matters.
        if is_in_flight {
            tracing::warn!(
                run_id = run_id,
                tool = %payload.tool_name,
                "pretooluse-decision: a triage run attempted a tool — barrier 1 is not in force"
            );
        } else {
            tracing::debug!(
                run_id = run_id,
                tool = %payload.tool_name,
                "pretooluse-decision: denied a tool for a triage run that is not in flight"
            );
        }
        return Json(Decision {
            decision: "deny".to_owned(),
            reason: "email triage runs have no tools".to_owned(),
        });
    }

    // Orchestrator (assistant) turns are constrained to the NucleOS MCP tools by their tool policy
    // (`ToolPolicy::McpOnly`) and delegate all real work to governed runs, so they must NOT go
    // through the autopilot classifier — doing so would terminate the turn and mint action-approval proposals it
    // can never satisfy (a resume expects a worktree run). Allow the sanctioned MCP tools, block
    // everything else, and never create a proposal or terminate the turn.
    if mode == "assistant" {
        // ...unless the turn is ROOTED: one continuing a session had in the IDE, spoken to from the
        // machine, in a directory that registers this hook. That turn was launched
        // `ToolPolicy::Unrestricted` precisely so it can touch the code the conversation is about,
        // and the branch below would deny every one of those calls — leaving it holding tools it can
        // never use, which is worse than not having them.
        if let Some((root, current)) = rooted_turn(&state, run_id).await {
            return rooted_decision(
                &state,
                &payload,
                &root,
                project_id.as_deref(),
                effective_permission(permission, current),
                permission,
            )
            .await;
        }
        return assistant_decision(&state, &payload).await;
    }

    // A council seat reads in order to answer a question, and does nothing else. Same shape as the
    // branch above and a strictly narrower list: `mcp_tools::COUNCIL_TOOLS` carries no `Acts` at
    // all, so there is no ordering rule to apply and nothing a seat can do that the owner would
    // have to undo.
    //
    // Like the orchestrator's, this returns BEFORE the classifier — a council run has no worktree
    // and no proposal to resume into, so a `pending_approval` here would terminate the seat and
    // mint an approval nothing could ever satisfy.
    if mode == crate::council::COUNCIL_MODE {
        return council_decision(&state, &payload).await;
    }

    // A department is in the same position as a seat, and for the question of WHICH tools this
    // branch is the SECOND layer rather than the first. `team.rs` launches with `cwd: None`, so no
    // `.claude/settings.json` of the owner's resolves and this hook may never fire at all — which
    // is why `auth::TEAM_ROUTES` is the barrier that has to hold alone there.
    //
    // For the other question — having read, may it still act — this branch is the ONLY layer on the
    // cloud path. `auth::permits` is a pure function over `(Scope, Method, path)` and cannot know
    // what a turn has read, and `permitted_after_untrusted` has exactly one caller
    // (`local_agent.rs`), the Ollama path. `propose_action` and `propose_teammate` are `Acts`, and
    // `propose_action`'s own grading exists precisely so this door shuts.
    if mode == crate::team::TEAM_MODE {
        return team_decision(&state, &payload).await;
    }

    // The forced split: a node over its wrap limit may only wind itself down.
    if let Some(decision) = node_context::wind_down_decision(&state, &payload, run_id).await {
        return decision;
    }

    // A node's own handoff report lives in the state dir, outside its worktree: allow exactly that
    // path, at any fill, before the classifier (which refuses writes outside the cwd) and the
    // node scope fence.
    if let Some(decision) = node_context::own_report_decision(&state, &payload, run_id).await {
        return decision;
    }

    // A node run stays in its own worktree: no write outside it, no mutating git aimed
    // at the main checkout or run on the integration branch. After the report allowance above.
    if let Some(decision) =
        node_checkout_decision(&state, &payload, run_id, cwd.as_deref().map(Path::new)).await
    {
        return decision;
    }

    // A tree leaf compiles and tests nothing: that is the gate's. Before every rule that could
    // allow the command, and never counted as a denial.
    let node_facts = facts.as_ref().ok().and_then(|found| found.as_deref());
    if let Some(decision) =
        leaf_self_check::leaf_cargo_decision(&payload, node_facts, cwd.as_deref())
    {
        return decision;
    }

    // The retired `.ai/` layout takes no new writes from any run: its material lives under
    // `<state_dir>` now. Before the docs rule, so a docs run is told where to write instead.
    if let Some(decision) =
        node_context::legacy_ai_write_decision(&payload, cwd.as_deref().map(Path::new))
    {
        return decision;
    }

    // The generated context files take no direct edit from any run: entries go through the
    // `memory_append` / `decision_append` tools. Before the docs rule, so a docs run is told the
    // same thing and not just "outside your paths".
    if let Some(decision) =
        generated_context::write_decision(&payload, cwd.as_deref().map(Path::new))
    {
        return decision;
    }

    if let Some(decision) =
        node_context::docs_write_decision(&state, &payload, run_id, cwd.as_deref().map(Path::new))
            .await
    {
        return decision;
    }

    // The node scope fence: a run behind a `running` node writes only what its node owns, plus the
    // shared files. Before the classifier, so a refusal is immediate and parks nothing; counted
    // like the other hard refusals. Fail-open: a run not in flight (no cwd), a run with no node,
    // or any read error falls through to the rules below.
    if let Some(root) = cwd.as_deref()
        && crate::node_scope::edited_path(&payload.tool_name, &payload.tool_input).is_some()
    {
        let shared = crate::node_scope::project_limits(&state.pool, project_id.as_deref())
            .await
            .shared_files;
        if let Some(reason) = crate::node_scope::for_run(
            &state.pool,
            run_id,
            root,
            &shared,
            &payload.tool_name,
            &payload.tool_input,
        )
        .await
        {
            node_context::record_fence_refusal(&state, run_id, &payload).await;
            let _ = count_denial_and_stop_a_prober(&state, run_id, &payload.tool_name).await;
            return Json(Decision {
                decision: "deny".to_owned(),
                reason,
            });
        }
    }

    // A job's node may call its box's base tools, or an extra its loadout lists; see `job_tools`.
    if let Some(decision) =
        job_tools::base_tool_decision(&state, &payload, run_id, is_in_flight, &mode).await
    {
        return decision;
    }
    if let Some(decision) =
        job_tools::extra_tool_decision(&state, &payload, run_id, is_in_flight, &mode).await
    {
        return decision;
    }

    // A job node granted `web` may use Claude's `WebFetch`/`WebSearch`; see `web_builtin`.
    if let Some(decision) =
        web_builtin::web_builtin_decision(&state, &payload, run_id, is_in_flight, &mode).await
    {
        return decision;
    }

    // The run's own project, off the row that already named it — and asked for only when the answer
    // could matter. `classifier::reads_shell_rules` is the same list the classifier's own branch
    // uses, so the filter cannot drift away from what it filters; see `shell_rules_of` for why a
    // read nobody would consult is still worth not taking.
    //
    // The GitHub policy comes from the same place under its OWN gate. `classify` consults `policy`
    // only in `classify_segment`, reached only for the two shell tools — a `Read` or `Edit` cannot
    // be a `gh` line. An `Edit` does read the shell rules, so a shared gate would build a
    // per-project GitHub policy in front of every file edit for nothing.
    let rules = if classifier::reads_shell_rules(&payload.tool_name) {
        let read = shell_rules_of(&state, project_id.as_deref());
        hook_budget::within(started, run_id, "project shell rules", read)
            .await
            .unwrap_or(ProjectRules::Unreadable)
    } else {
        ProjectRules::none()
    };
    let policy = if classifier::reads_github_policy(&payload.tool_name) {
        let read = github_policy_of(&state, project_id.as_deref());
        hook_budget::within(started, run_id, "project GitHub policy", read)
            .await
            .unwrap_or(std::borrow::Cow::Borrowed(&state.github.policy))
    } else {
        std::borrow::Cow::Borrowed(&state.github.policy)
    };
    let mut unrecognized = run_cache::unrecognized(
        facts.as_ref().ok().and_then(|found| found.as_deref()),
        &mode,
    );
    // A docs node's writes are fenced to its declared paths, so it never gets the tree-node
    // "confined to the workspace" allowance; an unrecognized command asks a person, which a tree
    // run turns into a deny.
    // Only a shell line is judged by this policy, so no other tool pays the docs read: a warm
    // `Read` stays within its two-statement budget.
    if unrecognized == classifier::Unrecognized::TreeNode
        && classifier::reads_github_policy(&payload.tool_name)
        && hook_budget::within(
            started,
            run_id,
            "docs node lookup",
            node_context::is_docs_node(&state, run_id),
        )
        .await
        .unwrap_or(true)
    {
        unrecognized = classifier::Unrecognized::AsksAPerson;
    }
    let mut classification = rules.downgrade_if_unreadable(classifier::classify(
        &payload.tool_name,
        &payload.tool_input,
        cwd.as_deref().map(Path::new),
        policy.as_ref(),
        rules.declared(),
        unrecognized,
    ));
    let self_check =
        leaf_self_check_admitted(&state, &payload, run_id, cwd.as_deref(), &classification);
    if hook_budget::within(started, run_id, "leaf self-check", self_check)
        .await
        .unwrap_or(false)
    {
        classification = classifier::Classification {
            decision: Decision {
                decision: "allow".to_owned(),
                reason: "a leaf's self-check through the broker is allowed".to_owned(),
            },
            action_class: "read-local",
            reason: "a leaf's self-check through the broker is allowed".to_owned(),
            culprit: None,
            segments: Vec::new(),
        };
    }
    // A leaf's test line is refused with the rule that replaces it, and never counted as a denial.
    if classification.decision.decision != "deny"
        && let Some(decision) = leaf_tests::leaf_tests_decision(&state, &payload, run_id).await
    {
        return decision;
    }
    tracing::info!(
        tool_name = %payload.tool_name,
        decision = %classification.decision.decision,
        action_class = classification.action_class,
        reason = %classification.reason,
        "pretooluse-decision: classified action"
    );

    if mode == "shadow" {
        // Gated on the run being in flight: a scoreboard is a record of decisions taken over live
        // runs, and a stray call naming a finished run is not one of those.
        //
        // The digest is the EFFECTIVE policy's — the project's, where there is one — because the row
        // records a decision and this is the policy the decision was taken under. Recording the
        // machine's label beside a verdict a project's declaration produced would put the wrong
        // configuration on the evidence, which is the one thing this column exists to prevent.
        // The id is only waited for when the judge will use it; otherwise the row is queued and
        // the hook moves on.
        let judged = judge_snapshot.for_run(&mode) != crate::judge::JudgeMode::Off && cwd.is_some();
        if is_in_flight
            && let Some(decision_id) = hook_budget::record_shadow(
                started,
                &state,
                run_id,
                &payload,
                &classification,
                policy.digest(),
                judged,
            )
            .await
            && judged
            && let Some(cwd) = cwd.as_deref()
        {
            crate::judge::observe_if_asked(
                &state.pool,
                &state.judge,
                judge_asked(
                    run_id,
                    Some(decision_id),
                    project_id.as_deref(),
                    cwd,
                    &payload,
                    &classification,
                ),
            );
        }

        let read_only = matches!(payload.tool_name.as_str(), "Read" | "Grep" | "Glob")
            || (payload.tool_name == "Bash" && classification.action_class == "read-local");
        return if read_only {
            Json(Decision {
                decision: "allow".to_owned(),
                reason: "shadow mode permits this read-only tool".to_owned(),
            })
        } else {
            Json(Decision {
                decision: "deny".to_owned(),
                reason: "shadow mode blocks tools that are not read-only".to_owned(),
            })
        };
    }

    let shadow_decision_id = if mode == "worktree" && is_in_flight {
        hook_budget::record_shadow(
            started,
            &state,
            run_id,
            &payload,
            &classification,
            policy.digest(),
            true,
        )
        .await
    } else {
        None
    };

    // An in-flight worktree run that ran a verification command by itself is recorded, after the
    // decision above is taken. Under an explicit `verify_guard: refuse` the call is refused here,
    // before the decline check / grants / judge / pause, so a verification command never parks a
    // run or fetches a person, and it is not counted against the prober allowance. Detection reads
    // the union of the worktree's map and the project root's, so the run cannot escape by deleting,
    // corrupting or widening its own copy.
    if mode == "worktree"
        && is_in_flight
        && matches!(payload.tool_name.as_str(), "Bash" | "PowerShell")
        && let (Some(project_id), Some(cwd)) = (project_id.as_deref(), cwd.as_deref())
    {
        let guard = observe_verification(
            &state,
            run_id,
            project_id,
            cwd,
            &payload,
            &classification.decision.decision,
            shadow_decision_id,
        );
        match hook_budget::within(started, run_id, "verification guard", guard).await {
            Some(true) => {
                tracing::info!(
                    run_id,
                    "pretooluse-decision: refused a verification command - the project verifies through the daemon"
                );
                return Json(Decision {
                    decision: "deny".to_owned(),
                    reason: verify_guard_refusal(&mode).to_owned(),
                });
            }
            None if hook_budget::unanswered_guard_refuses(
                project_id,
                &classification.decision.decision,
            ) =>
            {
                return hook_budget::unchecked_in_time(
                    "this command against the verification guard",
                );
            }
            _ => {}
        }
    }

    // **A person already declined this exact action in this lineage.**
    //
    // Answered with the same no, without waking anybody: without this the agent could ask again at
    // once and put the same proposal back in front of the owner, so the owner's no would stop
    // meaning anything. Exact equality on the hashed input, never "similar": deciding that two
    // actions are the same by resemblance is a judgement, and nothing here is a judge. A variant
    // parks as usual.
    //
    // HERE, ahead of the judge: a person's decision comes before the judge, and with the judge in
    // `enforce` a check placed any later would let it approve the very action the owner declined.
    // And ahead of the grants below: a grant covers a whole CLASS, a decline names one concrete
    // action, and the specific refusal wins over the general permission.
    //
    // Counted: repeating what the owner refused is what the prober's brake exists for. And it holds
    // whatever `judge_resolve` says, `off` included: it is the owner's decision, not the judge's.
    if classification.decision.decision == "pending_approval" && is_in_flight {
        let input = payload.tool_input.to_string();
        let lookup = crate::proposals::declined_in_lineage(
            &state.pool,
            lineage_root,
            &payload.tool_name,
            &input,
        );
        // Out of time refuses: falling through could let a grant allow what a person declined.
        let Some(declined) =
            hook_budget::within(started, run_id, "declined actions lookup", lookup).await
        else {
            return hook_budget::unchecked_in_time("whether a person declined this action");
        };
        match declined {
            Ok(true) => {
                let _ = count_denial_and_stop_a_prober(&state, run_id, &payload.tool_name).await;
                return Json(Decision {
                    decision: "deny".to_owned(),
                    reason: A_PERSON_DECLINED_THIS.to_owned(),
                });
            }
            Ok(false) => {}
            // Falling through is the direction that asks a person again.
            Err(error) => tracing::warn!(
                run_id,
                %error,
                "pretooluse-decision: could not read the declined actions; asking as usual"
            ),
        }
    }

    // Class-scoped authorization: once a human has approved an action, every
    // later action of that CLASS is allowed for the rest of the resume run, overriding the
    // pending_approval. Only a pending_approval is ever lifted — a `deny` (destructive) never
    // reaches this check, so a grant can never launder a denied action.
    //
    // The class is the key because neither of the alternatives is a boundary a human would
    // recognise: `tool_name` is "Bash" for every shell action, so an approved `git push` authorized
    // whatever this run tried next, while the exact input put the identical question a second time
    // for the next push. The class is what the human actually agreed to.
    if classification.decision.decision == "pending_approval" && is_in_flight {
        // Already taken over by the queue. Answered BEFORE the grant lookup and before the pause
        // below, because both would be wrong here: there is no grant to consume — the approval
        // deliberately minted none — and pausing would fetch a person to approve a merge that is
        // already queued, whose approval would queue it a second time.
        //
        // A `deny` rather than a pause, because the run is being told where its work went, not asked
        // to wait. Counted against the ordinary prober allowance, deliberately: a run told in its
        // resume prompt and again in this reason that the merge is queued, which retries it three
        // times regardless, is not obeying. One that reads either message spends none of it.
        let input = payload.tool_input.to_string();
        let lookup = crate::proposals::matching_queued_request(
            &state.pool,
            run_id,
            &payload.tool_name,
            &input,
        );
        // Out of time refuses: falling through could let a grant allow what the queue holds.
        let Some(queued) =
            hook_budget::within(started, run_id, "queued request lookup", lookup).await
        else {
            return hook_budget::unchecked_in_time("whether this action is already queued");
        };
        match queued {
            Ok(Some(request_id)) => {
                tracing::info!(
                    run_id = run_id,
                    request_id,
                    "pretooluse-decision: the action is already queued — refusing the retry"
                );
                let _ = count_denial_and_stop_a_prober(&state, run_id, &payload.tool_name).await;
                return Json(Decision {
                    decision: "deny".to_owned(),
                    reason: format!(
                        "this action was handed to the daemon's git queue as request {request_id} \
                         when it was approved, and will be carried out there — do not attempt it \
                         again"
                    ),
                });
            }
            Ok(None) => {}
            // Falling through to the grant lookup is the safe direction: the worst that follows is
            // a pause and a question for a person.
            Err(error) => {
                tracing::warn!(
                    run_id = run_id,
                    %error,
                    "pretooluse-decision: could not tell whether this action is already queued"
                );
            }
        }

        // **Not while the project's refusals are unreadable.** A saved grant and a declared git
        // operation are both authorizations derived from a decision about a command; while the list
        // that constrains either one cannot be read, there is no way to know that decision still
        // stands. Without this gate `downgrade_if_unreadable` is defeated for the rest of a resume
        // run by one earlier approval: it hands the grant lookup a `pending_approval` carrying an
        // allow-only class, and `read-local` covers `ls`, `cat`, `git status` and `cargo test`
        // between them (one grant of class `read-local` made `ls -la` come back `allow` under a
        // project that denies `ls`). The declared-operation branch below has the same failure in a
        // sharper form: without this gate it would queue the forbidden push.
        //
        // `matching_queued_request` above is deliberately NOT gated. It answers a run that is
        // retrying something the queue already took over, which is a fact about a request that
        // exists and is true whatever the project's list says — and its answer is a refusal.
        if rules.were_read() {
            // **A declaration admits the operation; it never lets the shell perform it.** The
            // classifier has already said this call needs approval, and readable project rules
            // have had their chance to make that verdict a refusal. What the project declared in
            // advance replaces the pause and the question, not the queue. Every failure inside
            // falls through to the existing approval path.
            if let Some(decision) = queued_git_decision(
                &state,
                run_id,
                project_id.as_deref(),
                cwd.as_deref(),
                &payload,
                Queueable::Any,
                started,
            )
            .await
            {
                tracing::info!(
                    run_id,
                    reason = %decision.reason,
                    "pretooluse-decision: admitted a project-declared git operation"
                );
                return Json(decision);
            }

            // A grant covers a whole class, and `push-merge-deploy` contains `git push`. A run is
            // never the owner's top-level session, so no grant lets it push by hand either: the
            // approval flow already refuses to queue it, and this closes the fallback where the
            // saved grant would have let the run perform the push itself.
            if matches!(payload.tool_name.as_str(), "Bash" | "PowerShell")
                && let Some(command) = payload.tool_input.get("command").and_then(Value::as_str)
                && command_runs_git_push(command)
            {
                let caller = crate::role_policy::Caller {
                    agent_id: payload.agent_id.clone(),
                    agent_type: payload.agent_type.clone(),
                    subagent: payload.subagent,
                };
                let requester =
                    crate::role_policy::resolve_requester(&state.pool, &caller, Some(run_id));
                let who = hook_budget::within(started, run_id, "push requester", requester).await;
                if !who.is_some_and(|who| crate::role_policy::may_push(&who)) {
                    return Json(Decision {
                        decision: "deny".to_owned(),
                        reason: crate::role_policy::PUSH_REFUSAL.to_owned(),
                    });
                }
            }

            match crate::proposals::grant_covers_class(
                &state.pool,
                run_id,
                classification.action_class,
            )
            .await
            {
                Ok(true) => {
                    tracing::info!(
                        run_id = run_id,
                        tool = %payload.tool_name,
                        action_class = classification.action_class,
                        "pretooluse-decision: a grant covers this action class — authorizing the action"
                    );
                    let _ = crate::feed::append(
                        &state.pool,
                        None,
                        "action_authorized",
                        &format!(
                            "authorized approved {} action for run {}",
                            payload.tool_name, run_id
                        ),
                        Some(run_id),
                        Some(&crate::feed::run_subject(&state.pool, run_id).await),
                    )
                    .await;
                    return Json(Decision {
                        decision: "allow".to_owned(),
                        reason: format!(
                            "approved authorization for the {} action class",
                            classification.action_class
                        ),
                    });
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(
                        run_id = run_id,
                        %error,
                        "pretooluse-decision: grant lookup failed; falling back to the classifier decision"
                    );
                }
            }
        }
    }

    // **An allowed merge is still the queue's.** Git's pre-merge-commit hook refuses it in the
    // shell, so a merge the queue would admit is submitted here and the run told where it went.
    // Same gate on readable rules as above; a merge it does not cover keeps its `allow`.
    if classification.decision.decision == "allow"
        && is_in_flight
        && rules.were_read()
        && matches!(payload.tool_name.as_str(), "Bash" | "PowerShell")
        && let Some(decision) = queued_git_decision(
            &state,
            run_id,
            project_id.as_deref(),
            cwd.as_deref(),
            &payload,
            Queueable::MergeOnly,
            started,
        )
        .await
    {
        tracing::info!(
            run_id,
            reason = %decision.reason,
            "pretooluse-decision: queued an allowed merge"
        );
        return Json(decision);
    }

    // **The judge's point, and why it is exactly here.**
    //
    // - After the queued request, the declared git operation and the grants: each is an explicit
    //   human decision or already returned its own verdict, and a judge ahead of them could refuse
    //   what a person approved and spend that person's denial allowance. The judge is NOT free of
    //   the declared-git branch: that branch's git probes run first and can return `None`, and the
    //   judge's wait then follows them. Both sit inside `HOOK_BUDGET` (the probes through
    //   `hook_budget`), so the judge is given only what `judge_wait(started)` says is left, and
    //   below that it merely observes.
    // - OUTSIDE the `pending && in_flight` block above, because a classifier `allow` never enters
    //   it, and writes the classifier allowed go to the judge.
    // - Before the unattended conversions and the pause below, which only ever see what the judge
    //   left alone.
    // - In flight only: without it there is no cwd, no task and no run to charge.
    //
    // Observe changes nothing and waits for nothing. The judge NEVER rewrites `classification`:
    // the generic counter below counts every `deny` of a run in flight, and a judge's refusal must
    // be counted by the judge's own rule and not by that one.
    //
    // With both the judge and the resolver in `enforce`, the resolver's park question is put HERE,
    // beside the judge's and in parallel with it, and its answer is carried to the park point
    // below. The eligibility is built once, for both places that read it. `early_park` records
    // itself as `moot` if the hook returns before the park point; `b_stood_aside` says the resolver
    // already declined to speak here (a resolution lineage, or a lineage read that failed or ran
    // out of time), so the park point does not ask again.
    let eligibility = crate::judge::resolve::Eligibility {
        in_flight: is_in_flight,
        run_mode: &mode,
        job_id,
        resolution_lineage: false,
        resolve: resolve_snapshot,
        dont_ask: permission == crate::chats::PermissionMode::DontAsk,
        action_class: classification.action_class,
    };
    let mut early_park: Option<crate::judge::resolve::PendingPark> = None;
    let mut b_stood_aside = false;
    if mode == "worktree"
        && is_in_flight
        && let Some(cwd) = cwd.as_deref()
    {
        match judge_snapshot.for_run(&mode) {
            crate::judge::JudgeMode::Off => {}
            crate::judge::JudgeMode::Observe => crate::judge::observe_if_asked(
                &state.pool,
                &state.judge,
                judge_asked(
                    run_id,
                    shadow_decision_id,
                    project_id.as_deref(),
                    cwd,
                    &payload,
                    &classification,
                ),
            ),
            // Not while the project's rules are unreadable, the gate the grants and
            // declared git operations above already have: a refusal nobody can read is not a
            // permission, and an approval by the judge would lift a `pending_approval` that
            // `downgrade_if_unreadable` may have produced for exactly that reason. The judge still
            // observes, so the call is measured.
            crate::judge::JudgeMode::Enforce if !rules.were_read() => {
                crate::judge::observe_if_asked(
                    &state.pool,
                    &state.judge,
                    judge_asked(
                        run_id,
                        shadow_decision_id,
                        project_id.as_deref(),
                        cwd,
                        &payload,
                        &classification,
                    ),
                )
            }
            // Out of budget: the hook's caller gives up at `HOOK_BUDGET`, and a ruling that arrives
            // after it is recorded and never delivered. Observe only; the classifier decides.
            crate::judge::JudgeMode::Enforce if judge_wait(started).is_none() => {
                crate::judge::observe_if_asked(
                    &state.pool,
                    &state.judge,
                    judge_asked(
                        run_id,
                        shadow_decision_id,
                        project_id.as_deref(),
                        cwd,
                        &payload,
                        &classification,
                    ),
                )
            }
            crate::judge::JudgeMode::Enforce => {
                let a_asked = judge_asked(
                    run_id,
                    shadow_decision_id,
                    project_id.as_deref(),
                    cwd,
                    &payload,
                    &classification,
                );
                // Read again at the call: the budget only shrinks, and the guard above held a moment ago.
                let wait = judge_wait(started).unwrap_or(JUDGE_FLOOR);
                // The resolver is asked here only where the park point would ask it in `enforce` —
                // a real park, eligible, with the project's rules read.
                let b_parks_here = resolve_snapshot == crate::judge::JudgeMode::Enforce
                    && rules.were_read()
                    && classification.decision.decision == "pending_approval"
                    && crate::judge::resolve::park_eligible(&eligibility);
                // Both questions at once. Each holds itself to the same `wait`, so the pair takes
                // as long as the slower of the two, never the sum. The lineage read is INSIDE the
                // resolver's future and its budget, never before the join: outside it, a slow read
                // would be added to the judge's whole budget.
                let ruling = if b_parks_here {
                    let run = RunSnapshot {
                        run_id,
                        lineage_root,
                        shadow_decision_id,
                        project_id: project_id.as_deref(),
                        cwd,
                    };
                    let b_asked = resolve_asked(
                        crate::judge::resolve::Event::Park,
                        &run,
                        &payload,
                        &classification,
                    );
                    let (ruling, b_row) = tokio::join!(
                        crate::judge::enforce_if_asked(&state.pool, &state.judge, a_asked, wait),
                        crate::judge::resolve::ask_unless_resolution(
                            &state.pool,
                            &state.judge,
                            &b_asked,
                            wait,
                        ),
                    );
                    match (&ruling, b_row) {
                        (crate::judge::Ruling::Classifier, Some(b_row)) => {
                            early_park =
                                Some(crate::judge::resolve::PendingPark::new(&state.pool, b_row));
                        }
                        // The resolver stood aside: the park stands, and the park point must not
                        // ask again.
                        (crate::judge::Ruling::Classifier, None) => b_stood_aside = true,
                        // The judge decided the call; the resolver's answer no longer matters. Its
                        // cost still counts, and it never enters the review queue.
                        (_, Some(b_row)) => crate::judge::resolve::record_later(
                            &state.pool,
                            b_row.settled(crate::judge::resolve::Outcome::Moot, false),
                        ),
                        (_, None) => {}
                    }
                    ruling
                } else {
                    crate::judge::enforce_if_asked(&state.pool, &state.judge, a_asked, wait).await
                };
                match ruling {
                    crate::judge::Ruling::Allow { reason } => {
                        return Json(Decision {
                            decision: "allow".to_owned(),
                            reason,
                        });
                    }
                    // The judge's own `Decision`, and its own count: `classification` stays what
                    // the classifier said, so the generic counter below never sees this refusal.
                    crate::judge::Ruling::Deny { reason, counts } => {
                        if counts {
                            let _ =
                                count_denial_and_stop_a_prober(&state, run_id, &payload.tool_name)
                                    .await;
                        }
                        return Json(Decision {
                            decision: "deny".to_owned(),
                            reason,
                        });
                    }
                    crate::judge::Ruling::Classifier => {}
                }
            }
        }
    }

    // A denied action is answered and then counted: against an unbounded number of attempts a
    // lexical classifier is a puzzle with a solution rather than a boundary, and without the count
    // `deny` (the harsher verdict) would cost a run nothing while `pending_approval` stops it.
    //
    // Not every deny is evidence of probing: a project's own written refusal is information, and the
    // reason names what it denies, so it is answered and not counted (`counts_toward_limit`), and
    // never put to the judge either.
    if classification.decision.decision == "deny"
        && is_in_flight
        && counts_toward_limit(classification.action_class)
    {
        let counted = count_denial_and_stop_a_prober(&state, run_id, &payload.tool_name).await;
        // Only on `Counted`. A spent allowance (`Stopped`) or a count that could not be written
        // (`NotCounted`) is never put to the resolver: the limit exists to stop an agent searching
        // the classifier's grammar, and the judge has no defence against injection. The resolver may
        // stop a run before the limit, never after it. Only the resolver's question is asked here (a
        // hard refusal never reaches the judge). Observe decides nothing: the answer is already
        // `deny` and stays `deny`.
        if matches!(counted, DenialCount::Counted(_))
            && let Some(cwd) = cwd.as_deref()
        {
            // The lineage read is NOT here. In observe, `observe` does it inside its own task, off
            // the response path; in enforce, `ask_unless_resolution` does it inside the question's
            // deadline.
            if crate::judge::resolve::hard_deny_eligible(&eligibility) {
                let run = RunSnapshot {
                    run_id,
                    lineage_root,
                    shadow_decision_id,
                    project_id: project_id.as_deref(),
                    cwd,
                };
                let asked = resolve_asked(
                    crate::judge::resolve::Event::HardDeny,
                    &run,
                    &payload,
                    &classification,
                );
                match resolve_snapshot {
                    crate::judge::JudgeMode::Off => {}
                    crate::judge::JudgeMode::Observe => {
                        crate::judge::resolve::observe(&state.pool, &state.judge, asked)
                    }
                    // Out of the hook's budget, as the judge's point does: a ruling that arrives after
                    // the caller gave up is never delivered. Observe only; the refusal stands.
                    crate::judge::JudgeMode::Enforce if judge_wait(started).is_none() => {
                        crate::judge::resolve::observe(&state.pool, &state.judge, asked)
                    }
                    // No `Enforce if !rules.were_read()` arm here, unlike the park point: that lock
                    // exists so the judge never approves over a refusal nobody can read. Here
                    // the refusal is already given and stays, and stopping the run or telling the
                    // owner never widens what the run may do.
                    crate::judge::JudgeMode::Enforce => {
                        resolve_hard_deny(
                            &state,
                            run_id,
                            project_id.as_deref(),
                            classification.action_class,
                            &asked,
                            judge_wait(started).unwrap_or(JUDGE_FLOOR),
                        )
                        .await
                    }
                }
            }
        }
    }

    // **An unrecognized tool is refused, not parked, and the two are not the same verdict.**
    //
    // Parking exists to put a decision in front of a person: writes outside the workspace, changes
    // to the files that ARE the policy, a git operation with consequences. Those keep parking, and
    // must — the whole design is that nobody but the owner authorises them.
    //
    // `unrecognized-tool` is not that, and the hyphen is load-bearing: the shell path's
    // unrecognized COMMANDS use a different label, so keying on this one refuses only tool names
    // and never `git branch -D`, `cargo fix` or `gh run list`, which are real decisions.
    //
    // A tool nobody has reasoned about is a capability nobody has bounded, which is a gap in
    // `classifier.rs` rather than a question about the work. Parked, it would stop an autonomous
    // run dead and mint a proposal nobody asleep will answer, always with the same answer.
    //
    // Refused, the run is told no and carries on with the tools it has, which is what a person
    // would have replied. **Deliberately not counted by `count_denial_and_stop_a_prober`**: that
    // counter is the guard against searching a grammar for a destructive command that gets through,
    // and reaching for an absent tool is not that search. `runner::DEFAULT_MAX_TURNS` is what bounds
    // a run that will not take no for an answer.
    //
    // Scoped to the unattended modes by the one definition of that word (`runs::runs_unattended`),
    // and not applied more widely, because the premise is literally "nobody is awake". A `real`-mode
    // run has its owner at the window, and for them the pause is exactly right: they can approve it
    // in ten seconds.
    if classification.decision.decision == "pending_approval"
        && classification.action_class == "unrecognized-tool"
        && crate::execution::runs::runs_unattended(&mode)
    {
        return Json(Decision {
            decision: "deny".to_owned(),
            reason: format!(
                "{} is not available to an autonomous run. Nobody is awake to approve it, so this \
                 is a refusal and not a pause: do not retry it, and do the work with the tools you \
                 have.",
                payload.tool_name
            ),
        });
    }

    // A path the owner approved on a ticket (#483): decided before the refusals below can preempt
    // it, for the tree and resolver runs that cannot wait.
    if classification.decision.decision == "pending_approval"
        && classification.action_class == "self-governing-file"
        && is_in_flight
        && let Some(decision) = approved_ticket::gate(
            &state,
            &payload,
            run_id,
            cwd.as_deref(),
            project_id.as_deref(),
            &classification.reason,
        )
        .await
    {
        return Json(decision);
    }

    // **A park that cannot be answered is a refusal that also destroys an item, so it is spelled as
    // a refusal.** See `a_park_here_would_only_destroy` for the whole argument; the short of it is
    // that a job node's park never becomes an `action-approval` — it becomes a `skipped-item` — so
    // the command is refused either way and the only question is whether the item's work survives
    // the asking.
    //
    // Placed AFTER the two `deny` branches above and before the pause below, so it can only ever
    // convert a `pending_approval`, never soften a `deny`.
    if classification.decision.decision == "pending_approval"
        && is_in_flight
        && a_park_here_would_only_destroy(&state.pool, run_id, &mode).await
    {
        tracing::info!(
            run_id,
            tool_name = %payload.tool_name,
            action_class = classification.action_class,
            "pretooluse-decision: refused rather than parked — a park here would only end the item"
        );
        record_refused_action(&state, &payload, &payload.tool_name, &classification.reason).await;
        return Json(Decision {
            decision: "deny".to_owned(),
            reason: format!("{} {A_PARK_HERE_WOULD_END_THE_ITEM}", classification.reason),
        });
    }

    // **The rung that asks nobody.** `dont_ask` permits precisely what `auto` permits and refuses
    // everything `auto` would have stopped to ask about.
    //
    // What it replaces is not an approval. It is a park nobody answers: `finalize_termination`
    // kills the CLI, the row sits in `awaiting_approval`, and `concurrency::LIVE_RUN_STATUSES`
    // holds that project's slot for as long as it sits there — the orphaned-slot sweep spares
    // the status by name, and `reconcile_stranded_approvals` spares a row whose proposal is
    // pending, which this one's is. If the run belongs to a job, `node_awaiting_approval` pauses
    // the whole job behind it. So the choice this rung offers is not "ask or refuse"; it is
    // "refuse one call and finish the work" against "stop everything until somebody looks".
    //
    // The three positions are the rooted rung's, and they are load-bearing:
    //
    // - **After both `deny` returns above**, so this can only ever convert a `pending_approval`.
    //   Moved above them it would restate their refusals with a weaker reason and lose the
    //   sentence each of them exists to say.
    // - **After every allow**, which on this path means after `classify` itself: an allow never
    //   reaches here, so the promise "exactly what `auto` runs" holds without a line of code.
    // - **Before the pause**, which is the whole of the change: nothing is terminated, no
    //   `action-approval` is minted, no slot is held and no job stops.
    //
    // Deliberately NOT scoped to `runs_unattended`. The two refusals above are, because both
    // infer that nobody is watching from the run's shape; this one was TOLD, by whoever created
    // the run, and a `real`-mode run whose author asked for this rung asked for it knowingly.
    // Inferring over an explicit instruction is how a control comes to mean nothing.
    //
    // The refusal is recorded for the same reason `a_park_here_would_only_destroy` records one:
    // a call refused with nobody present leaves no other trace, and an owner reading back has to
    // be able to see what their run was stopped from doing.
    if classification.decision.decision == "pending_approval"
        && permission == crate::chats::PermissionMode::DontAsk
    {
        tracing::info!(
            run_id,
            tool_name = %payload.tool_name,
            action_class = classification.action_class,
            "pretooluse-decision: refused rather than parked — this run asks nobody"
        );
        record_refused_action(&state, &payload, &payload.tool_name, &classification.reason).await;
        return Json(Decision {
            decision: "deny".to_owned(),
            reason: format!("{}{DONT_ASK_CLAUSE}", classification.reason),
        });
    }

    // A tree run's park is never answered (no timeout, and `reconcile_running` reads the parked
    // run as live), so it is spelled as a refusal the agent can act on. Same position and shape
    // as the two conversions above: it only ever converts a `pending_approval`.
    // A conflict resolver run is the same: unattended, and its park sat a median hour while the
    // merge it was resolving went stale.
    if classification.decision.decision == "pending_approval" && is_in_flight {
        let mut verify_wake = false;
        let cannot_wait = if node_context::is_tree_run(&state, run_id).await {
            Some(node_context::TREE_RUN_CANNOT_WAIT_FOR_APPROVAL)
        } else if node_context::is_resolution_run(&state, run_id).await {
            Some(node_context::RESOLVER_RUN_CANNOT_WAIT_FOR_APPROVAL)
        } else if node_context::is_verify_wake_run(&state, run_id).await {
            verify_wake = true;
            Some(node_context::VERIFY_WAKE_RUN_CANNOT_WAIT_FOR_APPROVAL)
        } else {
            None
        };
        if let Some(sentence) = cannot_wait {
            // Kept for the continuation's exit: the refusal text reaches only the agent, and a
            // continuation that says nothing leaves the call undone with nobody told.
            if verify_wake {
                crate::execution::runs::verify_wake::record_refusal(
                    &state.pool,
                    run_id,
                    &payload.tool_name,
                    &payload.tool_input,
                )
                .await;
            }
            tracing::info!(
                run_id,
                tool_name = %payload.tool_name,
                action_class = classification.action_class,
                "pretooluse-decision: refused rather than parked — this run has nobody to ask"
            );
            record_refused_action(&state, &payload, &payload.tool_name, &classification.reason)
                .await;
            return Json(Decision {
                decision: "deny".to_owned(),
                reason: format!("{} {sentence}", classification.reason),
            });
        }
    }

    // The park point: after the branches above that already turn a park into a refusal
    // (`unrecognized-tool`, a job node's park, `dont_ask`), so only a real park is asked about;
    // after the judge, so what reaches here is what it left alone. In observe the question is
    // detached and never delays the hook, and the park below is unchanged. In enforce the
    // resolver may stop the run, or refuse without parking; anything else — a failure, the
    // deadline, no opinion, a redirect — is the park below.
    if classification.decision.decision == "pending_approval"
        && is_in_flight
        && let Some(cwd) = cwd.as_deref()
        && crate::judge::resolve::park_eligible(&eligibility)
    {
        let run = RunSnapshot {
            run_id,
            lineage_root,
            shadow_decision_id,
            project_id: project_id.as_deref(),
            cwd,
        };
        let asked = resolve_asked(
            crate::judge::resolve::Event::Park,
            &run,
            &payload,
            &classification,
        );
        match resolve_snapshot {
            crate::judge::JudgeMode::Off => {}
            crate::judge::JudgeMode::Observe => {
                crate::judge::resolve::observe(&state.pool, &state.judge, asked)
            }
            // As the judge's point does: with the project's rules unread, a refusal nobody can read is
            // not a permission, so the resolver only observes — no redirect over it, and no stop
            // decided on a picture that is missing the project's own refusals.
            crate::judge::JudgeMode::Enforce if !rules.were_read() => {
                crate::judge::resolve::observe(&state.pool, &state.judge, asked)
            }
            crate::judge::JudgeMode::Enforce => {
                // The lineage read runs inside the question's budget here too, alone or
                // carried from the judge's point; `None` is the resolver standing aside, and the park
                // below stands — never an allow.
                let row = match early_park.take() {
                    Some(carried) => carried.take(),
                    None if b_stood_aside => None,
                    None => match judge_wait(started) {
                        Some(wait) => {
                            crate::judge::resolve::ask_unless_resolution(
                                &state.pool,
                                &state.judge,
                                &asked,
                                wait,
                            )
                            .await
                        }
                        // Out of the hook's budget, as the judge's point does: observe only, and park.
                        None => {
                            crate::judge::resolve::observe(&state.pool, &state.judge, asked);
                            None
                        }
                    },
                };
                if let Some(row) = row
                    && let Some(decision) = resolve_park(
                        &state,
                        &payload,
                        &classification,
                        &run,
                        row,
                        judge_wait(started),
                    )
                    .await
                {
                    return Json(decision);
                }
            }
        }
    }
    // Whatever was carried and not taken is recorded `moot` here at the latest.
    drop(early_park);

    if classification.decision.decision == "pending_approval" {
        // Only for a genuinely in-flight run_id — an unknown/stale one must not terminate anything.
        if is_in_flight {
            // In its own task, on purpose. Terminating the run kills the CLI whose hook script owns
            // the connection this handler is answering, and that script gives up after its own
            // `GATE_TIMEOUT_SECONDS` — so the request can disappear mid-handler, and a
            // dropped request drops the handler future exactly the way `abort()` does. Awaiting the
            // JoinHandle keeps the response as synchronous as before; dropping a JoinHandle only
            // detaches its task, so the pause still gets recorded when the request goes away.
            let park = crate::proposals::ParkContext {
                action_class: Some(classification.action_class.to_string()),
                culprit_segment: classification.culprit.as_ref().map(|c| c.segment.clone()),
                culprit_reason: classification.culprit.as_ref().map(|c| c.reason.clone()),
                segments: classification.segments.clone(),
            };
            let _ = tokio::spawn(pause_for_approval(
                state.clone(),
                run_id,
                payload.tool_name.clone(),
                payload.tool_input.to_string(),
                classification.reason.clone(),
                park,
            ))
            .await;
        } else {
            tracing::warn!(
                "pretooluse-decision: pending_approval for unknown/finished run_id {} — not terminating",
                run_id
            );
        }
    }

    Json(classification.decision)
}

#[cfg(test)]
mod tests {
    mod additive_claims;
    mod approved_scope;
    mod tree_binding;

    use super::*;
    use crate::conductor::context::handoff_path;
    use crate::tree_job::{
        model::{Branch, Manifest},
        store::{self, TreeJob},
    };
    use serde_json::json;

    /// `limits("leaf")`: warn 80k, wrap 100k. `limits("orchestrator")`: warn 100k, wrap 125k. Block is 200k.
    const LEAF_IN_WARN: i64 = 100_000;
    const LEAF_OVER_WRAP: i64 = 125_000;
    const ORCHESTRATOR_OVER_WRAP: i64 = 155_000;
    const AT_BLOCK: i64 = 200_000;

    /// A tree node's run is `shadow` unless its launch names `worktree` (`tree_job::http::launch`).
    const NODE_MODES: [&str; 2] = ["shadow", "worktree"];
    const PROJECT: &str = "p";

    #[test]
    fn the_leaf_self_check_flag_is_off_unless_the_yaml_says_true() {
        use super::leaf_self_check::leaf_self_check_from_yaml;

        assert!(leaf_self_check_from_yaml(
            "autonomy:\n  leaf_self_check: true\n"
        ));
        assert!(!leaf_self_check_from_yaml(
            "autonomy:\n  leaf_self_check: false\n"
        ));
        assert!(!leaf_self_check_from_yaml(
            "autonomy:\n  auto_default: true\n"
        ));
        assert!(!leaf_self_check_from_yaml(
            "autonomy:\n  leaf_self_check: yes please\n"
        ));
        assert!(!leaf_self_check_from_yaml("default: normal\n"));
        assert!(!leaf_self_check_from_yaml(": not yaml ["));
    }

    #[test]
    fn the_shipped_speed_file_carries_the_flag_switched_off() {
        // The tracked copy; the repo's own `.nucleos/workflow/speed.yaml` is materialized from it
        // and ignored by git.
        let text = include_str!("../../assets/nucleos-dev/.nucleos/workflow/speed.yaml");
        let doc: serde_yaml::Value = serde_yaml::from_str(text).unwrap();
        assert_eq!(
            doc["autonomy"]["leaf_self_check"],
            serde_yaml::Value::Bool(false)
        );
    }

    async fn test_state() -> AppState {
        nucleos_core::channels::testkit::state().await
    }

    /// A state whose project state directory is real, the guard that keeps it, and its path.
    async fn state_with_state_dir() -> (AppState, tempfile::TempDir, std::path::PathBuf) {
        let mut state = test_state().await;
        let root = tempfile::tempdir().unwrap();
        state.machine_config_root = Some(root.path().to_path_buf());
        let state_dir = crate::project::state::dir(root.path(), PROJECT).unwrap();
        (state, root, state_dir)
    }

    /// A run in flight, with no node.
    async fn seed_run(state: &AppState, mode: &str, fill: Option<i64>) -> i64 {
        let run_id = sqlx::query(
            "INSERT INTO runs (prompt, status, mode, project_id, cwd, created_at, context_fill)
             VALUES ('x', 'running', ?, ?, 'C:\\work\\repo', '2026-10-30T00:00:00Z', ?)",
        )
        .bind(mode)
        .bind(PROJECT)
        .bind(fill)
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let task = tokio::spawn(async { tokio::time::sleep(Duration::from_secs(60)).await });
        state
            .run_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(run_id, task.abort_handle());
        run_id
    }

    /// A run in flight behind a node of `kind`, with the ids of the node and its root.
    async fn seed_node_run(
        state: &AppState,
        mode: &str,
        kind: &str,
        fill: Option<i64>,
    ) -> (i64, String, String) {
        let run_id = seed_run(state, mode, fill).await;
        let node_id = format!("node-{run_id}");
        let root_id = format!("root-{run_id}");
        sqlx::query(
            "INSERT INTO work_nodes
               (id, project_id, root_id, depth, kind, title, goal, status, run_id, created_at,
                updated_at)
             VALUES (?, ?, ?, 1, ?, 't', 'g', 'running', ?, '2026-10-30T00:00:00Z',
                '2026-10-30T00:00:00Z')",
        )
        .bind(&node_id)
        .bind(PROJECT)
        .bind(&root_id)
        .bind(kind)
        .bind(run_id.to_string())
        .execute(&state.pool)
        .await
        .unwrap();
        (run_id, node_id, root_id)
    }

    /// A tree branch whose node is bound to a running `worktree` run. It does not launch an
    /// agent; the run is the test fixture's inert row.
    async fn seed_tree_branch_run(state: &AppState, layer: &str, owned_paths: &[&str]) -> i64 {
        seed_tree_branch_run_in(state, layer, owned_paths, Path::new(r"C:\work\repo")).await
    }

    /// `seed_tree_branch_run` for a manifest whose `project_root` is `project_root`.
    async fn seed_tree_branch_run_in(
        state: &AppState,
        layer: &str,
        owned_paths: &[&str],
        project_root: &Path,
    ) -> i64 {
        let (run_id, node_id, root_id) =
            seed_node_run(state, "worktree", "leaf", Some(1_000)).await;
        let tree_id = format!("tree-{run_id}");
        let paths: Vec<String> = owned_paths.iter().map(|path| (*path).to_owned()).collect();
        let mut manifest = Manifest::new(
            &tree_id,
            "feature/docs",
            "Write docs",
            project_root.to_str().unwrap(),
            &[],
        );
        let mut branch = Branch::new("docs", &paths, layer, None);
        branch.node_id = Some(node_id.clone());
        manifest.branches.insert("docs".to_owned(), branch);
        store::save(
            &state.pool,
            &TreeJob {
                id: tree_id.clone(),
                root_node_id: root_id,
                project_id: Some(PROJECT.to_owned()),
                feature_branch: Some("feature/docs".to_owned()),
                goal: "Write docs".to_owned(),
                state: "open".to_owned(),
                manifest,
                contract: None,
                created_at: "2026-10-30T00:00:00Z".to_owned(),
                updated_at: "2026-10-30T00:00:00Z".to_owned(),
            },
        )
        .await
        .unwrap();
        sqlx::query("UPDATE work_nodes SET tree_job_id = ? WHERE id = ?")
            .bind(tree_id)
            .bind(node_id)
            .execute(&state.pool)
            .await
            .unwrap();
        run_id
    }

    fn payload(run_id: i64, tool: &str, input: Value) -> PreToolUsePayload {
        PreToolUsePayload {
            run_id,
            tool_name: tool.to_owned(),
            tool_input: input,
            agent_id: None,
            agent_type: None,
            subagent: false,
        }
    }

    #[test]
    fn the_subagent_marker_defaults_to_false_and_is_read_from_the_body() {
        let plain: PreToolUsePayload =
            serde_json::from_str(r#"{"run_id":1,"tool_name":"Bash"}"#).unwrap();
        assert!(!plain.subagent);
        // No agent_id, but the hook saw subagent markers: `leaf_self_check_admitted` hands this
        // flag to the role policy, which never resolves such a caller to a leaf.
        let marked: PreToolUsePayload =
            serde_json::from_str(r#"{"run_id":1,"tool_name":"Bash","subagent":true}"#).unwrap();
        assert!(marked.subagent && marked.agent_id.is_none());
    }

    async fn decide(state: &AppState, run_id: i64, tool: &str, input: Value) -> Decision {
        let Json(decision) = pretooluse_decision_from(
            state.clone(),
            Scope::Run(run_id),
            payload(run_id, tool, input),
            Instant::now(),
        )
        .await;
        decision
    }

    async fn answer(state: &AppState, run_id: i64, tool: &str, input: Value) -> PreToolUseAnswer {
        let Json(answer) = pretooluse_decision(
            State(state.clone()),
            Extension(Scope::Run(run_id)),
            Json(payload(run_id, tool, input)),
        )
        .await;
        answer
    }

    fn read_input() -> Value {
        json!({"file_path": "C:\\work\\repo\\src\\lib.rs"})
    }

    fn edit_input() -> Value {
        json!({
            "file_path": "C:\\work\\repo\\src\\lib.rs",
            "old_string": "a",
            "new_string": "b",
        })
    }

    fn write_input(path: &Path) -> Value {
        json!({"file_path": path.to_str().unwrap(), "content": "the handoff"})
    }

    /// A refusal from the forced split and from no other rule: `shadow` refuses an edit too, but
    /// its reason does not name the handoff.
    fn assert_forced_deny(decision: &Decision, what: &str) {
        assert_eq!(decision.decision, "deny", "{what}: {}", decision.reason);
        assert!(
            decision.reason.contains("handoff"),
            "{what}: the reason must name the way out, got {:?}",
            decision.reason
        );
    }

    fn assert_allowed(decision: &Decision, what: &str) {
        assert_eq!(decision.decision, "allow", "{what}: {}", decision.reason);
    }

    /// A main checkout (`main/.git` a directory, HEAD on master) and a linked worktree of it
    /// (`wt/.git` a file) whose HEAD is `wt_head`, under one temp dir.
    fn checkout_pair(wt_head: &str) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        let wt = tmp.path().join("wt");
        let admin = main.join(".git").join("worktrees").join("wt");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(main.join(".git").join("HEAD"), "ref: refs/heads/master\n").unwrap();
        std::fs::write(admin.join("HEAD"), format!("ref: refs/heads/{wt_head}\n")).unwrap();
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", admin.to_string_lossy().replace('\\', "/")),
        )
        .unwrap();
        (tmp, main, wt)
    }

    /// `node_checkout_decision` for a node run whose cwd is `cwd`: `Some(reason)` on a refusal.
    async fn checkout_refusal(cwd: &Path, tool: &str, input: Value) -> Option<String> {
        let state = test_state().await;
        let (run_id, _, _) = seed_node_run(&state, "worktree", "leaf", Some(1_000)).await;
        sqlx::query("UPDATE runs SET cwd = ? WHERE id = ?")
            .bind(cwd.to_str().unwrap())
            .bind(run_id)
            .execute(&state.pool)
            .await
            .unwrap();
        let payload = payload(run_id, tool, input);
        node_checkout_decision(&state, &payload, run_id, Some(cwd))
            .await
            .map(|Json(decision)| {
                assert_eq!(decision.decision, "deny");
                decision.reason
            })
    }

    #[tokio::test]
    async fn a_node_run_may_write_inside_its_worktree_but_not_into_the_main_checkout() {
        let (_tmp, main, wt) = checkout_pair("tree/x");
        let inside = json!({"file_path": wt.join("src").join("lib.rs").to_str().unwrap()});
        assert_eq!(checkout_refusal(&wt, "Write", inside).await, None);
        let relative = json!({"file_path": "src/lib.rs"});
        assert_eq!(checkout_refusal(&wt, "Edit", relative).await, None);
        for (tool, key) in [
            ("Write", "file_path"),
            ("Edit", "file_path"),
            ("NotebookEdit", "notebook_path"),
        ] {
            let outside = json!({ key: main.join("src").join("lib.rs").to_str().unwrap() });
            let reason = checkout_refusal(&wt, tool, outside).await;
            assert!(reason.is_some_and(|r| r.contains("own worktree")), "{tool}");
        }
        let climbing = json!({"file_path": "../main/src/lib.rs"});
        assert!(checkout_refusal(&wt, "Write", climbing).await.is_some());
    }

    #[tokio::test]
    async fn a_node_run_may_not_aim_a_mutating_git_at_the_main_checkout() {
        let (_tmp, main, wt) = checkout_pair("tree/x");
        let main_dir = main.to_str().unwrap().replace('\\', "/");
        for command in [
            format!("git -C {main_dir} commit -m x"),
            format!("cd {main_dir} && git add ."),
            format!("git --git-dir={main_dir}/.git --work-tree={main_dir} commit -m x"),
            "git -C ../main reset --hard".to_owned(),
        ] {
            let refusal = checkout_refusal(&wt, "Bash", json!({ "command": command })).await;
            assert!(refusal.is_some(), "{command}");
        }
    }

    #[tokio::test]
    async fn a_node_run_on_a_tree_branch_may_commit_in_its_worktree() {
        let (_tmp, _main, wt) = checkout_pair("tree/x");
        for command in [
            "git commit -m x",
            "git add -A && git commit -m x",
            "git status",
            "git -C . log -1",
        ] {
            let refusal = checkout_refusal(&wt, "Bash", json!({ "command": command })).await;
            assert_eq!(refusal, None, "{command}");
        }
    }

    #[tokio::test]
    async fn a_node_run_whose_head_is_the_integration_branch_may_not_change_it() {
        let (_tmp, _main, wt) = checkout_pair("master");
        let refusal = checkout_refusal(&wt, "Bash", json!({"command": "git commit -m x"})).await;
        assert!(refusal.is_some_and(|r| r.contains("integration branch")));
        // Leaving the branch is the way out, and reading it is harmless.
        for command in ["git checkout -b tree/y", "git log -1"] {
            let refusal = checkout_refusal(&wt, "Bash", json!({ "command": command })).await;
            assert_eq!(refusal, None, "{command}");
        }
    }

    #[tokio::test]
    async fn a_run_with_no_node_is_not_held_to_a_worktree() {
        let (_tmp, main, wt) = checkout_pair("master");
        let state = test_state().await;
        let run_id = seed_run(&state, "worktree", None).await;
        let input = json!({"file_path": main.join("a.rs").to_str().unwrap()});
        let payload = payload(run_id, "Write", input);
        assert!(
            node_checkout_decision(&state, &payload, run_id, Some(&wt))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn node_run_over_wrap_limit_denies_an_edit() {
        let state = test_state().await;
        for mode in NODE_MODES {
            let (run_id, _, _) = seed_node_run(&state, mode, "leaf", Some(LEAF_OVER_WRAP)).await;
            let decision = decide(&state, run_id, "Edit", edit_input()).await;
            assert_forced_deny(&decision, mode);
        }
    }

    #[tokio::test]
    async fn node_run_over_wrap_limit_allows_node_close() {
        // Neither mode lets this tool through by itself (`shadow` refuses what is not read-only,
        // `worktree` parks an unrecognized tool), so the branch has to answer `allow` on its own.
        let state = test_state().await;
        for mode in NODE_MODES {
            for fill in [LEAF_OVER_WRAP, AT_BLOCK] {
                let (run_id, _, _) = seed_node_run(&state, mode, "leaf", Some(fill)).await;
                let decision = decide(
                    &state,
                    run_id,
                    "mcp__nucleos__node_close",
                    json!({"outcome": "handoff"}),
                )
                .await;
                assert_allowed(&decision, &format!("{mode} at {fill}"));
            }
        }
    }

    /// Well under every context limit, so nothing but the tool's own classification decides: an
    /// autonomous tree run must be able to close its node and delegate, or the tree cannot work.
    #[tokio::test]
    async fn an_autonomous_tree_run_may_close_its_node_and_start_a_branch() {
        let state = test_state().await;
        let (run_id, _, _) = seed_node_run(&state, "worktree", "orchestrator", Some(1_000)).await;
        for tool in [
            "mcp__nucleos__node_close",
            "mcp__nucleos__tree_branch_start",
        ] {
            let decision = decide(&state, run_id, tool, json!({"outcome": "handoff"})).await;
            assert_allowed(&decision, tool);
        }
    }

    #[tokio::test]
    async fn node_run_in_warn_adds_context_and_allows() {
        let state = test_state().await;
        let (run_id, _, _) = seed_node_run(&state, "shadow", "leaf", Some(LEAF_IN_WARN)).await;

        let answer = answer(&state, run_id, "Read", read_input()).await;

        assert_allowed(&answer.decision, "a read in warn");
        let context = answer
            .additional_context
            .expect("a warn must reach the agent");
        assert!(context.contains("handoff"), "got {context:?}");
        assert!(!context.contains("split the rest"), "got {context:?}");
    }

    async fn context_warning_rows(state: &AppState) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM devtime_shadow WHERE action = 'inject' AND rule_id = 'CTX'",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap()
    }

    async fn legacy_context_warning_rows(state: &AppState) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM shadow_decisions WHERE reason = 'context_warning'")
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    async fn set_context_warning_mode(state: &AppState, mode: &str) {
        sqlx::query(
            "INSERT INTO devtime_action_state (action, rule_id, mode, since, changed_by)
             VALUES ('inject', 'CTX', ?, '2026-11-12T00:00:00Z', 'test')",
        )
        .bind(mode)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_looping_node_run_in_shadow_records_the_warning_and_says_nothing() {
        let state = test_state().await;
        let (run_id, _, _) = seed_node_run(&state, "shadow", "leaf", Some(1_000)).await;

        let mut last = None;
        for _ in 0..3 {
            last = Some(answer(&state, run_id, "Read", read_input()).await);
        }
        let last = last.unwrap();

        assert_allowed(&last.decision, "the third identical read");
        assert!(
            last.additional_context.is_none(),
            "{:?}",
            last.additional_context
        );
        assert_eq!(context_warning_rows(&state).await, 1);
        assert_eq!(legacy_context_warning_rows(&state).await, 0);
        let mode: String = sqlx::query_scalar(
            "SELECT mode FROM devtime_shadow WHERE action = 'inject' AND rule_id = 'CTX'",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(mode, "shadow");
        let again = answer(&state, run_id, "Read", read_input()).await;
        assert!(again.additional_context.is_none());
        assert_eq!(context_warning_rows(&state).await, 1, "said once");
    }

    #[tokio::test]
    async fn a_looping_node_run_in_live_mode_gets_the_advisory_and_the_same_decision() {
        let state = test_state().await;
        set_context_warning_mode(&state, "live").await;
        let (run_id, _, _) = seed_node_run(&state, "shadow", "leaf", Some(1_000)).await;

        let first = answer(&state, run_id, "Read", read_input()).await;
        answer(&state, run_id, "Read", read_input()).await;
        let third = answer(&state, run_id, "Read", read_input()).await;

        assert_eq!(third.decision.decision, first.decision.decision);
        assert_eq!(third.decision.reason, first.decision.reason);
        let context = third.additional_context.expect("the advisory");
        assert!(context.contains("contract_request"), "got {context:?}");
        assert!(context.contains("lib.rs"), "got {context:?}");
        assert!(first.additional_context.is_none());
        assert_eq!(
            context_warning_rows(&state).await,
            1,
            "live is recorded too"
        );
        assert_eq!(legacy_context_warning_rows(&state).await, 0);
    }

    /// Criterion 18: each of D1, D3, D7 and D8 on a live node run adds one warning line through
    /// the pretool channel, records one `(inject, CTX)` row of its rule, and leaves the decision of
    /// the call exactly what the same call got before the loop.
    async fn live_warning_for(
        calls: Vec<(&'static str, Value)>,
    ) -> (PreToolUseAnswer, String, i64) {
        let state = test_state().await;
        set_context_warning_mode(&state, "live").await;
        let (run_id, _, _) = seed_node_run(&state, "shadow", "leaf", Some(1_000)).await;
        let mut last = None;
        let mut said = 0;
        let mut first_decision = None;
        for (tool, input) in calls {
            let got = answer(&state, run_id, tool, input).await;
            let first = first_decision.get_or_insert_with(|| got.decision.decision.clone());
            if got.additional_context.is_some() {
                said += 1;
                assert_eq!(
                    &got.decision.decision, first,
                    "the warning must not change the decision"
                );
            }
            last = Some(got);
        }
        let subject: String = sqlx::query_scalar(
            "SELECT subject_key FROM devtime_shadow WHERE action = 'inject' AND rule_id = 'CTX'",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(context_warning_rows(&state).await, 1);
        (last.unwrap(), subject, said)
    }

    #[tokio::test]
    async fn live_d1_warns_about_a_re_read() {
        let calls = vec![("Read", read_input()); 3];
        let (last, subject, said) = live_warning_for(calls).await;
        let context = last.additional_context.expect("the advisory");
        assert!(context.contains("re-reading"), "got {context:?}");
        assert!(subject.starts_with("D1|"), "{subject}");
        assert_eq!(said, 1);
    }

    #[tokio::test]
    async fn live_d3_warns_about_four_searches_with_no_read() {
        let calls = vec![("Grep", json!({"pattern": "needle"})); 4];
        let (last, subject, said) = live_warning_for(calls).await;
        let context = last.additional_context.expect("the advisory");
        assert!(context.contains("searches in a row"), "got {context:?}");
        assert!(subject.starts_with("D3|"), "{subject}");
        assert_eq!(said, 1);
    }

    #[tokio::test]
    async fn live_d7_warns_about_a_command_run_again_with_nothing_changed() {
        let calls = vec![("Bash", json!({"command": "git status"})); 3];
        let (last, subject, said) = live_warning_for(calls).await;
        let context = last.additional_context.expect("the advisory");
        assert!(context.contains("re-running"), "got {context:?}");
        assert!(subject.starts_with("D7|"), "{subject}");
        assert_eq!(said, 1);
    }

    #[tokio::test]
    async fn live_d8_warns_about_waiting_by_hand() {
        let poll = json!({"command": "git status"});
        let sleep = json!({"command": "sleep 2"});
        // A `sleep` is classified as asking, never allowed, so the hook does not read the hints on
        // it; the run still sleeps between polls once approved, so those calls are observed
        // straight through the hints channel and the polls go through the full hook.
        let state = test_state().await;
        set_context_warning_mode(&state, "live").await;
        let (run_id, _, _) = seed_node_run(&state, "shadow", "leaf", Some(1_000)).await;
        let mut said = 0;
        let mut last = None;
        for step in 0..5 {
            if step % 2 == 1 {
                let spoken = node_context::hints(&state, run_id, "Bash", &sleep).await;
                assert!(spoken.is_empty(), "{spoken:?}");
                continue;
            }
            let got = answer(&state, run_id, "Bash", poll.clone()).await;
            if got.additional_context.is_some() {
                said += 1;
            }
            last = Some(got);
        }
        let context = last.unwrap().additional_context.expect("the advisory");
        assert!(context.contains("waiting by hand"), "got {context:?}");
        let subject: String = sqlx::query_scalar(
            "SELECT subject_key FROM devtime_shadow WHERE action = 'inject' AND rule_id = 'CTX'",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert!(subject.starts_with("D8|"), "{subject}");
        assert_eq!(context_warning_rows(&state).await, 1);
        assert_eq!(said, 1);
    }

    #[tokio::test]
    async fn the_context_warning_ignores_a_run_without_a_node_and_a_mode_that_is_off() {
        let state = test_state().await;
        set_context_warning_mode(&state, "live").await;
        let plain = seed_run(&state, "shadow", Some(1_000)).await;
        for _ in 0..4 {
            let answer = answer(&state, plain, "Read", read_input()).await;
            assert!(answer.additional_context.is_none());
        }
        assert_eq!(context_warning_rows(&state).await, 0);

        sqlx::query("UPDATE devtime_action_state SET mode = 'off'")
            .execute(&state.pool)
            .await
            .unwrap();
        let (run_id, _, _) = seed_node_run(&state, "shadow", "leaf", Some(1_000)).await;
        for _ in 0..4 {
            let answer = answer(&state, run_id, "Read", read_input()).await;
            assert!(answer.additional_context.is_none());
        }
        assert_eq!(context_warning_rows(&state).await, 0);
    }

    #[tokio::test]
    async fn two_identical_reads_of_a_node_run_say_nothing() {
        let state = test_state().await;
        let (run_id, _, _) = seed_node_run(&state, "shadow", "leaf", Some(1_000)).await;
        for _ in 0..2 {
            let answer = answer(&state, run_id, "Read", read_input()).await;
            assert!(answer.additional_context.is_none());
        }
        assert_eq!(context_warning_rows(&state).await, 0);
    }

    /// An `open` ticket of the test project guarding `core/a.rs`, routed to the run whose node owns
    /// that path. Returns the ticket id.
    async fn offer_a_ticket_to(state: &AppState, run_id: i64, node_id: &str) -> i64 {
        use crate::task_claims::{HolderKind, TaskKind, offers, store, testing};
        sqlx::query("UPDATE work_nodes SET owned_paths = '[\"core/a.rs\"]' WHERE id = ?")
            .bind(node_id)
            .execute(&state.pool)
            .await
            .unwrap();
        let mut new = testing::new_task("file:core/a.rs", TaskKind::Declared);
        new.guard_paths = vec!["core/a.rs".to_owned()];
        let now = chrono::Utc::now();
        let id = store::create_or_adopt_open(&state.pool, PROJECT, new, now)
            .await
            .unwrap()
            .id;
        let routed = offers::route(&state.pool, id, now).await.unwrap();
        assert!(
            matches!(&routed, offers::Routed::Offered(to)
                if to.kind == HolderKind::Run && to.id == run_id.to_string()),
            "the ticket must be offered to run {run_id}: {routed:?}"
        );
        id
    }

    #[tokio::test]
    async fn a_run_offered_a_ticket_is_told() {
        let state = test_state().await;
        let (run_id, node_id, _) = seed_node_run(&state, "shadow", "leaf", Some(1_000)).await;
        let ticket = offer_a_ticket_to(&state, run_id, &node_id).await;

        let first = answer(&state, run_id, "Read", read_input()).await;

        assert_allowed(&first.decision, "a read of an offered run");
        let context = first
            .additional_context
            .expect("the offer must reach the run");
        assert!(context.contains("is yours"), "got {context:?}");
        assert!(context.contains(&format!("#{ticket}")), "got {context:?}");

        let second = answer(&state, run_id, "Read", read_input()).await;
        assert!(
            second.additional_context.is_none(),
            "an offer is told once: {:?}",
            second.additional_context
        );
    }

    #[tokio::test]
    async fn the_offered_notice_and_the_warn_hint_are_both_delivered() {
        let state = test_state().await;
        let (run_id, node_id, _) =
            seed_node_run(&state, "shadow", "leaf", Some(LEAF_IN_WARN)).await;
        offer_a_ticket_to(&state, run_id, &node_id).await;

        let answer = answer(&state, run_id, "Read", read_input()).await;

        assert_allowed(&answer.decision, "a read in warn of an offered run");
        let context = answer
            .additional_context
            .expect("both must reach the agent");
        let (notice, hint) = context
            .split_once("\n\n")
            .unwrap_or_else(|| panic!("two parts joined by a blank line, got {context:?}"));
        assert!(notice.contains("is yours"), "got {context:?}");
        assert!(hint.contains("handoff"), "got {context:?}");
        assert!(!hint.contains("is yours"), "got {context:?}");
    }

    #[tokio::test]
    async fn run_without_node_is_unaffected() {
        let state = test_state().await;
        for (mode, tool, input) in [
            ("shadow", "Read", read_input()),
            ("shadow", "Edit", edit_input()),
            ("worktree", "Read", read_input()),
        ] {
            let low = seed_run(&state, mode, Some(1_000)).await;
            let high = seed_run(&state, mode, Some(AT_BLOCK * 2)).await;

            let at_low = answer(&state, low, tool, input.clone()).await;
            let at_high = answer(&state, high, tool, input).await;

            assert_eq!(
                at_high.decision.decision, at_low.decision.decision,
                "{mode} {tool}: {}",
                at_high.decision.reason
            );
            assert!(
                !at_high.decision.reason.contains("handoff"),
                "{mode} {tool}: {}",
                at_high.decision.reason
            );
            assert!(at_low.additional_context.is_none(), "{mode} {tool}");
            assert!(at_high.additional_context.is_none(), "{mode} {tool}");
        }
    }

    #[tokio::test]
    async fn unknown_context_fill_does_not_deny() {
        let state = test_state().await;
        let (run_id, _, _) = seed_node_run(&state, "shadow", "leaf", None).await;

        let answer = answer(&state, run_id, "Read", read_input()).await;

        assert_allowed(&answer.decision, "a read with no measure yet");
        assert!(answer.additional_context.is_none());
    }

    #[tokio::test]
    async fn node_run_at_block_denies_a_read() {
        let state = test_state().await;
        let (run_id, _, _) = seed_node_run(&state, "shadow", "leaf", Some(AT_BLOCK)).await;
        let decision = decide(&state, run_id, "Read", read_input()).await;
        assert_forced_deny(&decision, "a read at block");
    }

    #[tokio::test]
    async fn leaf_over_wrap_limit_cannot_open_a_child() {
        let state = test_state().await;
        for mode in NODE_MODES {
            let (run_id, _, _) = seed_node_run(&state, mode, "leaf", Some(LEAF_OVER_WRAP)).await;
            let decision = decide(
                &state,
                run_id,
                "mcp__nucleos__node_open",
                json!({"title": "split"}),
            )
            .await;
            assert_forced_deny(&decision, mode);
        }
    }

    #[tokio::test]
    async fn orchestrator_over_wrap_limit_may_open_a_child() {
        let state = test_state().await;
        for mode in NODE_MODES {
            let (run_id, _, _) =
                seed_node_run(&state, mode, "orchestrator", Some(ORCHESTRATOR_OVER_WRAP)).await;
            let decision = decide(
                &state,
                run_id,
                "mcp__nucleos__node_open",
                json!({"title": "split"}),
            )
            .await;
            assert_allowed(&decision, mode);
        }
    }

    #[tokio::test]
    async fn node_run_over_wrap_limit_may_write_its_own_handoff() {
        let (state, _root, state_dir) = state_with_state_dir().await;
        for mode in NODE_MODES {
            let (run_id, node_id, root_id) =
                seed_node_run(&state, mode, "leaf", Some(LEAF_OVER_WRAP)).await;
            let own = handoff_path(&state_dir, &root_id, &node_id);
            let decision = decide(&state, run_id, "Write", write_input(&own)).await;
            assert_allowed(&decision, mode);
        }
    }

    #[tokio::test]
    async fn node_run_over_wrap_limit_may_not_write_another_nodes_handoff() {
        let (state, _root, state_dir) = state_with_state_dir().await;
        for mode in NODE_MODES {
            let (run_id, node_id, root_id) =
                seed_node_run(&state, mode, "leaf", Some(LEAF_OVER_WRAP)).await;
            for other in [
                handoff_path(&state_dir, &root_id, "another-node"),
                handoff_path(&state_dir, "another-root", &node_id),
            ] {
                let decision = decide(&state, run_id, "Write", write_input(&other)).await;
                assert_forced_deny(&decision, &format!("{mode} writing {}", other.display()));
            }
        }
    }

    #[tokio::test]
    async fn deny_does_not_terminate_or_mint_a_proposal() {
        // `worktree`, and a command that parks there, so a refusal left to the classifier would
        // show up as a proposal. Repeated, because a counted refusal stops a run after a few.
        let state = test_state().await;
        let (run_id, _, _) = seed_node_run(&state, "worktree", "leaf", Some(LEAF_OVER_WRAP)).await;

        for _ in 0..5 {
            let decision = decide(
                &state,
                run_id,
                "Bash",
                json!({"command": "git push origin main"}),
            )
            .await;
            assert_forced_deny(&decision, "a push over the wrap limit");
        }

        let proposals: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM proposals")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(proposals, 0);
        let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(status, "running");
        assert!(
            state
                .run_handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(&run_id)
        );
    }

    /// A command that writes a file by redirection: unrecognized by the classifier, so a
    /// `worktree` run is parked for it (`redirects_a_file`).
    const REDIRECTING_COMMAND: &str = "python -c \"open('.nucleos-report.md','w').write('x')\"";

    async fn run_status_and_action_approvals(state: &AppState, run_id: i64) -> (String, i64) {
        let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        let approvals: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM proposals WHERE kind = 'action-approval'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        (status, approvals)
    }

    /// Nothing ever answers a tree run's park: no timeout, and `reconcile_running` reads it as
    /// live, so the tree would hang holding a slot. It must be a refusal the agent can act on.
    #[tokio::test]
    async fn a_tree_runs_unapproved_action_is_refused_not_parked() {
        let state = test_state().await;
        let (run_id, node_id, _) = seed_node_run(&state, "worktree", "leaf", Some(1_000)).await;
        sqlx::query("UPDATE work_nodes SET tree_job_id = 'tree-job-1' WHERE id = ?")
            .bind(&node_id)
            .execute(&state.pool)
            .await
            .unwrap();

        let decision = decide(
            &state,
            run_id,
            "Bash",
            json!({"command": REDIRECTING_COMMAND}),
        )
        .await;

        assert_eq!(decision.decision, "deny", "got {:?}", decision.reason);
        assert!(
            decision.reason.contains("approval") && decision.reason.contains("Write"),
            "the reason must say the run cannot wait for approval and point at the Write tool, got {:?}",
            decision.reason
        );
        let (status, approvals) = run_status_and_action_approvals(&state, run_id).await;
        assert_ne!(status, "awaiting_approval");
        assert_eq!(status, "running");
        assert_eq!(approvals, 0);
        assert!(
            state
                .run_handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(&run_id)
        );
    }

    /// A project whose `project.json` points at a state directory outside the checkout: the temp
    /// dir guard, the checkout root and the state directory. Both are created.
    fn state_dir_project() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        let state_dir = tmp.path().join("state");
        std::fs::create_dir_all(root.join(".nucleos/workflow")).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(
            root.join(".nucleos/workflow/project.json"),
            json!({"state_dir": state_dir.to_str().unwrap()}).to_string(),
        )
        .unwrap();
        (tmp, root, state_dir)
    }

    /// A docs run behind `owned_paths`, working in the checkout of a `state_dir_project`.
    async fn seed_docs_run_in_state_dir(
        state: &AppState,
        owned_paths: &[&str],
    ) -> (
        i64,
        tempfile::TempDir,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let (tmp, root, state_dir) = state_dir_project();
        let run_id = seed_tree_branch_run_in(state, "docs", owned_paths, &root).await;
        sqlx::query("UPDATE runs SET cwd = ? WHERE id = ?")
            .bind(root.to_str().unwrap())
            .bind(run_id)
            .execute(&state.pool)
            .await
            .unwrap();
        (run_id, tmp, root, state_dir)
    }

    /// A docs branch may write a declared `<state_dir>` file, by its absolute path.
    #[tokio::test]
    async fn docs_run_write_inside_declared_paths_is_allowed() {
        let state = test_state().await;
        let (run_id, _tmp, _root, state_dir) =
            seed_docs_run_in_state_dir(&state, &["<state_dir>/notes/**"]).await;

        let decision = decide(
            &state,
            run_id,
            "Write",
            write_input(&state_dir.join("notes").join("design.md")),
        )
        .await;

        assert_allowed(&decision, "a declared docs write");
    }

    #[tokio::test]
    async fn docs_run_absolute_unix_path_inside_declared_paths_is_allowed() {
        let state = test_state().await;
        let (run_id, _tmp, _root, state_dir) =
            seed_docs_run_in_state_dir(&state, &["<state_dir>/notes/**"]).await;
        // The forward-slash spelling of the same absolute path.
        let slashed = format!(
            "{}/notes/design.md",
            state_dir.to_str().unwrap().replace('\\', "/")
        );

        let decision = decide(&state, run_id, "Write", write_input(Path::new(&slashed))).await;

        assert_allowed(
            &decision,
            "a forward-slash absolute path under the declared docs path",
        );
    }

    #[tokio::test]
    async fn docs_run_path_differing_only_in_case_follows_the_platform() {
        let state = test_state().await;
        let (run_id, _tmp, _root, state_dir) =
            seed_docs_run_in_state_dir(&state, &["<state_dir>/notes/**"]).await;
        let shouted = format!(
            "{}{}notes{}design.md",
            state_dir.to_str().unwrap().to_uppercase(),
            std::path::MAIN_SEPARATOR,
            std::path::MAIN_SEPARATOR
        );

        let decision = decide(&state, run_id, "Write", write_input(Path::new(&shouted))).await;

        assert_eq!(
            decision.decision,
            if cfg!(windows) { "allow" } else { "deny" },
            "Windows paths are case-insensitive, while Unix paths are case-sensitive: {:?}",
            decision.reason
        );
    }

    #[tokio::test]
    async fn docs_run_write_outside_declared_paths_is_denied_not_parked() {
        let state = test_state().await;
        let (run_id, _tmp, root, _state_dir) =
            seed_docs_run_in_state_dir(&state, &["<state_dir>/notes/**"]).await;

        let decision = decide(
            &state,
            run_id,
            "Write",
            write_input(&root.join("src").join("design.md")),
        )
        .await;

        assert_eq!(decision.decision, "deny", "got {:?}", decision.reason);
        let (status, approvals) = run_status_and_action_approvals(&state, run_id).await;
        assert_eq!(status, "running");
        assert_eq!(approvals, 0);
    }

    #[tokio::test]
    async fn docs_run_write_to_an_allowed_dir_but_undeclared_file_is_denied() {
        let state = test_state().await;
        let (run_id, _tmp, _root, state_dir) =
            seed_docs_run_in_state_dir(&state, &["<state_dir>/notes/declared.md"]).await;

        let decision = decide(
            &state,
            run_id,
            "Write",
            write_input(&state_dir.join("notes").join("undeclared.md")),
        )
        .await;

        assert_eq!(decision.decision, "deny", "got {:?}", decision.reason);
    }

    /// The hook answers `allow` itself: falling through would reach the node scope fence and the
    /// classifier, which cannot answer for a path outside the workspace in a tree run.
    #[tokio::test]
    async fn docs_run_write_into_the_state_dir_is_allowed() {
        let state = test_state().await;
        let (run_id, _tmp, _root, state_dir) =
            seed_docs_run_in_state_dir(&state, &["<state_dir>/notes/**"]).await;

        let decision = decide(
            &state,
            run_id,
            "Write",
            write_input(&state_dir.join("notes").join("x.md")),
        )
        .await;

        assert_eq!(decision.decision, "allow", "got {:?}", decision.reason);
        assert!(
            decision.reason.contains("state_dir"),
            "the hook itself must answer, got {:?}",
            decision.reason
        );
        let (status, approvals) = run_status_and_action_approvals(&state, run_id).await;
        assert_eq!(status, "running");
        assert_eq!(approvals, 0);
    }

    #[tokio::test]
    async fn docs_run_write_to_an_undeclared_state_dir_subdirectory_is_denied() {
        let state = test_state().await;
        let (run_id, _tmp, _root, state_dir) =
            seed_docs_run_in_state_dir(&state, &["<state_dir>/notes/**"]).await;

        let decision = decide(
            &state,
            run_id,
            "Write",
            write_input(&state_dir.join("specs").join("x.md")),
        )
        .await;

        assert_eq!(decision.decision, "deny", "got {:?}", decision.reason);
        let (status, approvals) = run_status_and_action_approvals(&state, run_id).await;
        assert_eq!(status, "running");
        assert_eq!(approvals, 0);
    }

    /// Even a branch that declares the whole state directory (injected here, past the manifest
    /// validation) may not write its root files: `memory.md` and `decisions.md` are not docs.
    #[tokio::test]
    async fn docs_run_write_to_state_dir_root_files_is_denied() {
        let state = test_state().await;
        let (run_id, _tmp, _root, state_dir) =
            seed_docs_run_in_state_dir(&state, &["<state_dir>/**"]).await;

        let decision = decide(
            &state,
            run_id,
            "Write",
            write_input(&state_dir.join("memory.md")),
        )
        .await;

        assert_eq!(decision.decision, "deny", "got {:?}", decision.reason);
    }

    /// The generated context files take no direct edit from any run, a docs run or an ordinary
    /// worktree run, and the reason names the tools and the `supersedes` way to correct.
    #[tokio::test]
    async fn a_write_or_edit_of_memory_md_or_decisions_md_is_denied_for_every_run() {
        let state = test_state().await;
        let (docs_run, _tmp, _root, state_dir) =
            seed_docs_run_in_state_dir(&state, &["<state_dir>/**"]).await;
        let (_tmp2, plain_root, plain_state_dir) = state_dir_project();
        let plain_run = seed_run(&state, "worktree", None).await;
        sqlx::query("UPDATE runs SET cwd = ? WHERE id = ?")
            .bind(plain_root.to_str().unwrap())
            .bind(plain_run)
            .execute(&state.pool)
            .await
            .unwrap();

        for (run_id, dir) in [(docs_run, &state_dir), (plain_run, &plain_state_dir)] {
            for file in ["memory.md", "decisions.md", "memory-archive.md"] {
                for tool in ["Write", "Edit"] {
                    let decision = decide(&state, run_id, tool, write_input(&dir.join(file))).await;
                    assert_eq!(
                        decision.decision, "deny",
                        "{tool} {file}: {}",
                        decision.reason
                    );
                    for word in ["memory_append", "decision_append", "supersedes"] {
                        assert!(
                            decision.reason.contains(word),
                            "{tool} {file}: {word} missing from {:?}",
                            decision.reason
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn reading_memory_md_is_still_allowed() {
        let state = test_state().await;
        let (_tmp, root, state_dir) = state_dir_project();
        let run_id = seed_run(&state, "worktree", None).await;
        sqlx::query("UPDATE runs SET cwd = ? WHERE id = ?")
            .bind(root.to_str().unwrap())
            .bind(run_id)
            .execute(&state.pool)
            .await
            .unwrap();
        let decision = decide(
            &state,
            run_id,
            "Read",
            json!({"file_path": state_dir.join("memory.md").to_str().unwrap()}),
        )
        .await;
        assert!(
            !decision.reason.contains("memory_append"),
            "a read is not refused by the generated-file rule: {:?}",
            decision.reason
        );
    }

    #[tokio::test]
    async fn docs_run_write_under_the_retired_ai_dir_is_denied() {
        let state = test_state().await;
        let (run_id, _tmp, root, _state_dir) =
            seed_docs_run_in_state_dir(&state, &["<state_dir>/notes/**"]).await;

        let decision = decide(
            &state,
            run_id,
            "Write",
            write_input(&root.join(".ai").join("notes").join("x.md")),
        )
        .await;

        assert_eq!(decision.decision, "deny", "got {:?}", decision.reason);
    }

    /// The token is never valid input: spelled relatively it would create a directory named
    /// `<state_dir>` in the checkout.
    #[tokio::test]
    async fn docs_run_literal_state_dir_token_as_a_relative_path_is_denied() {
        let state = test_state().await;
        let (run_id, _tmp, _root, _state_dir) =
            seed_docs_run_in_state_dir(&state, &["<state_dir>/notes/**"]).await;

        let decision = decide(
            &state,
            run_id,
            "Write",
            json!({"file_path": "<state_dir>/notes/x.md", "content": "x"}),
        )
        .await;

        assert_eq!(decision.decision, "deny", "got {:?}", decision.reason);
        let (status, approvals) = run_status_and_action_approvals(&state, run_id).await;
        assert_eq!(status, "running");
        assert_eq!(approvals, 0);
    }

    /// A worktree run that writes under the retired `.ai/` is refused at once, pointing at the
    /// state directory, and is never parked for an approval nobody answers.
    #[tokio::test]
    async fn a_run_writing_under_dot_ai_is_denied_not_parked() {
        let state = test_state().await;
        for (tool, input) in [
            (
                "Write",
                json!({"file_path": r"C:\work\repo\.ai\notes\x.md", "content": "x"}),
            ),
            (
                "Edit",
                json!({
                    "file_path": r"C:\work\repo\.ai\specs\x.md",
                    "old_string": "a",
                    "new_string": "b",
                }),
            ),
        ] {
            let (run_id, _, _) = seed_node_run(&state, "worktree", "leaf", Some(1_000)).await;

            let decision = decide(&state, run_id, tool, input).await;

            assert_eq!(decision.decision, "deny", "{tool}: {:?}", decision.reason);
            assert!(
                decision.reason.contains("<state_dir>"),
                "{tool}: the reason must point at the state dir, got {:?}",
                decision.reason
            );
            let (status, approvals) = run_status_and_action_approvals(&state, run_id).await;
            assert_eq!(status, "running", "{tool}");
            assert_eq!(approvals, 0, "{tool}");
        }
    }

    /// Regression guard: the docs-only write restriction must not change code branches.
    #[tokio::test]
    async fn code_branch_run_is_not_affected_by_the_docs_rule() {
        let state = test_state().await;
        let run_id = seed_tree_branch_run(&state, "core", &["core/src/**"]).await;

        let decision = decide(
            &state,
            run_id,
            "Write",
            write_input(Path::new(r"C:\work\repo\core\src\lib.rs")),
        )
        .await;

        assert_allowed(&decision, "a code branch write");
    }

    /// The docs guard's refusal of a shell command from a docs node. It must be a `deny` that names
    /// the docs branch, leave the run running and mint no approval. Without the guard the command
    /// reaches the classifier, and a refusal from there (a tree run's converted park) names no docs
    /// branch, so this helper fails on it.
    async fn assert_docs_run_refuses_shell(state: &AppState, command: &str, what: &str) {
        let run_id = seed_tree_branch_run(state, "docs", &["<state_dir>/notes/**"]).await;
        let decision = decide(state, run_id, "Bash", json!({"command": command})).await;
        assert_eq!(
            decision.decision, "deny",
            "{what}: got {:?}",
            decision.reason
        );
        assert!(
            decision.reason.contains("docs"),
            "{what}: the docs guard must refuse it at once and name the docs branch, got {:?}",
            decision.reason
        );
        let (status, approvals) = run_status_and_action_approvals(state, run_id).await;
        assert_eq!(
            status, "running",
            "{what}: the refusal must not park the run"
        );
        assert_eq!(
            approvals, 0,
            "{what}: the refusal must not mint an approval"
        );
    }

    /// A docs output is local and never committed, so a docs run may not commit. Fails today: the
    /// classifier allows `git commit` (`vcs-local`) and nothing in the docs path intervenes.
    #[tokio::test]
    async fn docs_run_git_commit_is_denied_not_parked() {
        let state = test_state().await;
        assert_docs_run_refuses_shell(&state, "git commit -m x", "git commit").await;
    }

    /// Fails today: `git add` is `vcs-local` and the classifier allows it.
    #[tokio::test]
    async fn docs_run_git_add_is_denied() {
        let state = test_state().await;
        assert_docs_run_refuses_shell(&state, "git add .", "git add .").await;
    }

    #[tokio::test]
    async fn docs_run_other_spellings_of_a_checkout_write_are_refused() {
        let state = test_state().await;

        for command in [
            "git.exe add .",
            "env git add .",
            "command git add .",
            "git --config-env user.name=X add .",
            "git -c alias.a=add a .",
            "git checkout .",
            "git restore .",
            "git rm ./f",
            "cp a ./b",
            "touch ./f",
        ] {
            let run_id = seed_tree_branch_run(&state, "docs", &["<state_dir>/notes/**"]).await;
            let decision = decide(&state, run_id, "Bash", json!({"command": command})).await;

            assert_eq!(
                decision.decision, "deny",
                "{command}: got {:?}",
                decision.reason
            );
        }
    }

    /// Fails today: `cd sub && git commit` is allowed segment by segment, and `git -C sub commit`
    /// is not a recognised form, so it is refused for the wrong reason (no docs branch named).
    #[tokio::test]
    async fn docs_run_wrapped_git_commit_is_denied() {
        let state = test_state().await;
        assert_docs_run_refuses_shell(&state, "cd sub && git commit -m x", "cd sub && git commit")
            .await;
        assert_docs_run_refuses_shell(&state, "git -C sub commit -m x", "git -C sub commit").await;
    }

    /// Fails today: a writing `cargo fmt` is allowed where it lands, and it lands in the checkout.
    /// The `heavy.py` form is not unwrapped here (its script resolves inside the fixture's cwd), so
    /// it is refused as a plain interpreter for the wrong reason (no docs branch named).
    #[tokio::test]
    async fn docs_run_cargo_fmt_is_denied() {
        let state = test_state().await;
        assert_docs_run_refuses_shell(&state, "cargo fmt", "cargo fmt").await;
        assert_docs_run_refuses_shell(
            &state,
            "python scripts/heavy.py -- cargo fmt",
            "heavy.py cargo fmt",
        )
        .await;
    }

    /// Regression guard: a read-only `cargo fmt --check` writes nothing, and the docs guard must
    /// leave it to the classifier, which allows it. Passes today.
    #[tokio::test]
    async fn docs_run_cargo_fmt_check_is_allowed() {
        let state = test_state().await;
        let run_id = seed_tree_branch_run(&state, "docs", &["<state_dir>/notes/**"]).await;

        let decision = decide(
            &state,
            run_id,
            "Bash",
            json!({"command": "cargo fmt --check"}),
        )
        .await;

        assert_allowed(&decision, "a read-only cargo fmt");
    }

    #[tokio::test]
    async fn docs_run_environment_wrapped_git_commit_is_denied() {
        let state = test_state().await;
        assert_docs_run_refuses_shell(&state, "FOO=1 git commit -m x", "environment git commit")
            .await;
    }

    #[tokio::test]
    async fn docs_run_for_loop_git_add_is_denied() {
        let state = test_state().await;
        assert_docs_run_refuses_shell(
            &state,
            "for f in a; do git add $f; done",
            "for-loop git add",
        )
        .await;
    }

    #[tokio::test]
    async fn docs_run_if_git_commit_is_denied() {
        let state = test_state().await;
        assert_docs_run_refuses_shell(
            &state,
            "if true; then git commit -m x; fi",
            "conditional git commit",
        )
        .await;
    }

    #[tokio::test]
    async fn docs_run_command_substitution_git_add_is_denied() {
        let state = test_state().await;
        assert_docs_run_refuses_shell(
            &state,
            "echo \"$(git add .)\"",
            "command substitution git add",
        )
        .await;
    }

    #[tokio::test]
    async fn docs_run_unreadable_shell_command_is_denied() {
        let state = test_state().await;
        assert_docs_run_refuses_shell(&state, "echo \"unterminated", "unreadable shell command")
            .await;
    }

    #[tokio::test]
    async fn docs_run_powershell_quoted_semicolon_is_literal() {
        let state = test_state().await;
        let run_id = seed_tree_branch_run(&state, "docs", &["<state_dir>/notes/**"]).await;

        let decision = decide(
            &state,
            run_id,
            "PowerShell",
            json!({"command": "rg \"a; git add b\""}),
        )
        .await;

        // The PowerShell reader is quote-aware (`blind_walk`): the quoted `;` is literal text in
        // an `rg` pattern, so this is one read-only command and no `git add` is read.
        assert_eq!(decision.decision, "allow");
    }

    #[tokio::test]
    async fn docs_run_cd_then_git_status_is_allowed() {
        let state = test_state().await;
        let run_id = seed_tree_branch_run(&state, "docs", &["<state_dir>/notes/**"]).await;

        let decision = decide(
            &state,
            run_id,
            "Bash",
            json!({"command": "cd sub && git status"}),
        )
        .await;

        assert_allowed(&decision, "a directory change followed by git status");
    }

    #[tokio::test]
    async fn docs_run_mkdir_in_declared_docs_area_is_allowed() {
        let state = test_state().await;
        let run_id = seed_tree_branch_run(&state, "docs", &["<state_dir>/notes/**"]).await;

        let decision = decide(
            &state,
            run_id,
            "Bash",
            json!({"command": "mkdir -p notes/x"}),
        )
        .await;

        assert_allowed(&decision, "a docs directory creation");
    }

    #[tokio::test]
    async fn docs_run_powershell_set_location_is_allowed() {
        let state = test_state().await;
        let run_id = seed_tree_branch_run(&state, "docs", &["<state_dir>/notes/**"]).await;

        let decision = decide(
            &state,
            run_id,
            "PowerShell",
            json!({"command": "Set-Location x"}),
        )
        .await;

        assert_allowed(&decision, "a PowerShell directory change");
    }

    #[tokio::test]
    async fn docs_run_cd_then_git_commit_is_denied_by_docs_guard() {
        let state = test_state().await;
        assert_docs_run_refuses_shell(
            &state,
            "cd sub && git commit -m x",
            "directory change followed by git commit",
        )
        .await;
    }

    #[tokio::test]
    async fn docs_run_cargo_fmt_is_still_denied() {
        let state = test_state().await;
        assert_docs_run_refuses_shell(&state, "cargo fmt", "cargo fmt").await;
    }

    #[tokio::test]
    async fn docs_run_heavy_wrapper_options_cargo_fmt_is_denied() {
        let state = test_state().await;
        assert_docs_run_refuses_shell(
            &state,
            "python scripts/heavy.py --prio 1 -- cargo fmt",
            "heavy.py options cargo fmt",
        )
        .await;
    }

    #[tokio::test]
    async fn docs_run_heavy_wrapper_without_separator_cargo_fmt_is_denied() {
        let state = test_state().await;
        assert_docs_run_refuses_shell(
            &state,
            "python scripts/heavy.py cargo fmt",
            "heavy.py cargo fmt without separator",
        )
        .await;
    }

    #[tokio::test]
    async fn docs_run_heavy_wrapper_options_cargo_fmt_check_passes_the_docs_guard() {
        let state = test_state().await;
        let run_id = seed_tree_branch_run(&state, "docs", &["<state_dir>/notes/**"]).await;

        let decision = decide(
            &state,
            run_id,
            "Bash",
            json!({"command": "python scripts/heavy.py --prio 1 -- cargo fmt --check"}),
        )
        .await;

        // The docs guard lets a read-only check through. The classifier then decides on its own:
        // it does not unwrap a broker that lives inside the checkout.
        assert!(
            !decision.reason.contains("docs branches"),
            "the docs guard must not refuse a read-only check: {}",
            decision.reason
        );
    }

    #[tokio::test]
    async fn docs_run_git_work_tree_option_commit_is_denied() {
        let state = test_state().await;
        assert_docs_run_refuses_shell(
            &state,
            "git --work-tree . commit -m x",
            "git commit with work-tree option",
        )
        .await;
    }

    #[tokio::test]
    async fn docs_run_uppercase_git_commit_is_denied() {
        let state = test_state().await;
        assert_docs_run_refuses_shell(&state, "git COMMIT -m x", "uppercase git commit").await;
    }

    /// Regression guard: a plain read in a docs run is not touched by the docs guard. The
    /// classifier allows `git status` as `read-local`. Passes today.
    #[tokio::test]
    async fn docs_run_plain_read_is_allowed() {
        let state = test_state().await;
        let run_id = seed_tree_branch_run(&state, "docs", &["<state_dir>/notes/**"]).await;

        let decision = decide(&state, run_id, "Bash", json!({"command": "git status"})).await;

        assert_allowed(&decision, "a plain git status in a docs run");
    }

    /// Regression guard: the docs guard applies to docs nodes only, so a code branch run may still
    /// commit. The classifier allows `git commit` as `vcs-local`. Passes today.
    #[tokio::test]
    async fn code_branch_run_may_still_commit() {
        let state = test_state().await;
        let run_id = seed_tree_branch_run(&state, "core", &["core/src/**"]).await;

        let decision = decide(
            &state,
            run_id,
            "Bash",
            json!({"command": "git commit -m x"}),
        )
        .await;

        assert_allowed(&decision, "a code branch commit");
    }

    /// The node scope fence leaves the refused call in `shadow_decisions` (marker `node_scope`,
    /// input capped to 2 KB) and answers exactly what it answered before.
    #[tokio::test]
    async fn a_fence_refusal_is_recorded_with_its_call() {
        let state = test_state().await;
        let run_id = seed_tree_branch_run(&state, "core", &["core/src/**"]).await;
        sqlx::query("UPDATE work_nodes SET owned_paths = '[\"core/src/**\"]' WHERE run_id = ?")
            .bind(run_id.to_string())
            .execute(&state.pool)
            .await
            .unwrap();
        let mut input = write_input(Path::new(r"C:\work\repo\shell\x.ts"));
        input["content"] = json!("x".repeat(10_000));

        let decision = decide(&state, run_id, "Write", input).await;

        assert_eq!(decision.decision, "deny");
        assert!(!decision.reason.is_empty());
        let rows: Vec<(String, Option<String>, String, Option<String>)> = sqlx::query_as(
            "SELECT tool_name, tool_input, decision, reason FROM shadow_decisions WHERE run_id = ?",
        )
        .bind(run_id)
        .fetch_all(&state.pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        let (tool, stored, verdict, reason) = &rows[0];
        assert_eq!(tool, "Write");
        assert_eq!(verdict, "deny");
        assert_eq!(reason.as_deref(), Some("node_scope"));
        let stored = stored.as_deref().unwrap();
        assert!(stored.contains("shell"), "{stored}");
        assert!(
            stored.len() <= 2048,
            "the input must be capped: {}",
            stored.len()
        );
    }

    async fn fenced_run(state: &AppState) -> i64 {
        let run_id = seed_tree_branch_run(state, "core", &["core/src/**"]).await;
        sqlx::query("UPDATE work_nodes SET owned_paths = '[\"core/src/**\"]' WHERE run_id = ?")
            .bind(run_id.to_string())
            .execute(&state.pool)
            .await
            .unwrap();
        run_id
    }

    /// The `tool_input` the fence stores for a `Write` outside the scope carrying `extra`: never
    /// past 2 KB as a whole, still JSON, and still naming the file.
    async fn fence_stored_input(extra: Vec<(String, Value)>) -> Value {
        let state = test_state().await;
        let run_id = fenced_run(&state).await;
        let mut input = write_input(Path::new(r"C:\work\repo\shell\x.ts"));
        for (key, value) in extra {
            input[key.as_str()] = value;
        }

        decide(&state, run_id, "Write", input).await;

        let stored: String =
            sqlx::query_scalar("SELECT tool_input FROM shadow_decisions WHERE run_id = ?")
                .bind(run_id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert!(stored.len() <= 2048, "stored {} bytes", stored.len());
        let stored: Value = serde_json::from_str(&stored).expect("the stored input is JSON");
        assert!(stored["file_path"].as_str().unwrap().contains("shell"));
        stored
    }

    #[tokio::test]
    async fn a_fence_refusal_stores_the_input_capped_to_two_kilobytes() {
        let extra = vec![("content".to_owned(), json!("y".repeat(50_000)))];

        let stored = fence_stored_input(extra).await;

        assert!(stored["content"].as_str().unwrap().starts_with('y'));
        assert_eq!(stored["_truncated"], json!(true));
    }

    #[tokio::test]
    async fn a_fence_refusal_caps_many_large_strings_as_a_whole() {
        let mut extra: Vec<(String, Value)> = (0..20)
            .map(|at| (format!("field{at}"), json!("z".repeat(3_000))))
            .collect();
        extra.push(("edits".to_owned(), json!(vec!["w".repeat(3_000); 20])));

        fence_stored_input(extra).await;
    }

    #[tokio::test]
    async fn a_fence_refusal_caps_a_huge_key_count_and_a_huge_key() {
        let mut extra: Vec<(String, Value)> = (0..5_000)
            .map(|at| (format!("key{at}"), json!(at)))
            .collect();
        extra.push(("k".repeat(5_000), json!(1)));

        fence_stored_input(extra).await;
    }

    #[tokio::test]
    async fn a_fence_refusal_caps_multi_byte_and_escaped_text_by_bytes() {
        let extra = ["é", "€", "🦀", "\u{1}", "\"", "\n"]
            .iter()
            .enumerate()
            .map(|(at, unit)| (format!("field{at}"), json!(unit.repeat(2_000))))
            .collect();

        fence_stored_input(extra).await;
    }

    /// A write error on the record changes nothing the run sees: same deny, same reason.
    #[tokio::test]
    async fn a_failed_fence_record_does_not_change_the_decision() {
        let state = test_state().await;
        let run_id = fenced_run(&state).await;
        let input = write_input(Path::new(r"C:\work\repo\shell\x.ts"));

        let count = "SELECT COUNT(*) FROM shadow_decisions WHERE run_id = ?";

        let recorded = decide(&state, run_id, "Write", input.clone()).await;
        assert_eq!(recorded.decision, "deny");

        // Only the INSERT fails: reads of the table go on working.
        sqlx::query(
            "CREATE TRIGGER fence_write_fails BEFORE INSERT ON shadow_decisions
             BEGIN SELECT RAISE(ABORT, 'write refused'); END",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        let unrecorded = decide(&state, run_id, "Write", input).await;

        let rows: i64 = sqlx::query_scalar(count)
            .bind(run_id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(rows, 1, "the first record lands and the second fails");
        assert_eq!(unrecorded.decision, recorded.decision);
        assert_eq!(unrecorded.reason, recorded.reason);
    }

    /// A warm `Read` of a node run does not read the run again: the joined read behind `run_cache`
    /// (mode, node verdict, output-filter project, job flag) is cached, and a warm call still asks
    /// the database only the ticket-notice look and the shadow-decision INSERT. The pool offers no
    /// statement counter, so the seam is the cache's own read counter, per thread (the tests run on
    /// the current-thread runtime), and the cache's TTL is zero in every other test.
    #[tokio::test]
    async fn a_warm_read_does_not_read_the_run_again() {
        run_cache::set_test_ttl(Duration::from_secs(60));
        let state = test_state().await;
        let (run_id, _, _) = seed_node_run(&state, "worktree", "leaf", Some(1_000)).await;

        let before = run_cache::loads();
        for call in 0..3 {
            let answer = answer(&state, run_id, "Read", read_input()).await;
            assert_allowed(&answer.decision, &format!("read number {call}"));
        }

        assert_eq!(
            run_cache::loads() - before,
            1,
            "three reads of one run must read the run once"
        );
        assert_eq!(run_cache::entries_for(&state.pool), 1);
        run_cache::set_test_ttl(Duration::ZERO);
    }

    /// The fill is the one column of the entry that moves, and the TTL is what bounds its age.
    #[tokio::test]
    async fn a_cached_fill_is_read_again_once_the_entry_expires() {
        run_cache::set_test_ttl(Duration::from_millis(20));
        let state = test_state().await;
        let (run_id, _, _) = seed_node_run(&state, "worktree", "leaf", Some(1_000)).await;
        assert_allowed(
            &answer(&state, run_id, "Read", read_input()).await.decision,
            "a read below the limits",
        );

        sqlx::query("UPDATE runs SET context_fill = ? WHERE id = ?")
            .bind(LEAF_OVER_WRAP)
            .bind(run_id)
            .execute(&state.pool)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;

        let late = answer(&state, run_id, "Read", read_input()).await;
        assert_forced_deny(&late.decision, "a read after the entry expired");
        run_cache::set_test_ttl(Duration::ZERO);
    }

    /// A run that has left `run_handles` does not keep an entry, and is read fresh.
    #[tokio::test]
    async fn a_finished_runs_entry_is_evicted() {
        run_cache::set_test_ttl(Duration::from_secs(60));
        let state = test_state().await;
        let (run_id, _, _) = seed_node_run(&state, "worktree", "leaf", Some(1_000)).await;
        answer(&state, run_id, "Read", read_input()).await;
        assert_eq!(run_cache::entries_for(&state.pool), 1);

        state
            .run_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&run_id);
        answer(&state, run_id, "Read", read_input()).await;

        assert_eq!(run_cache::entries_for(&state.pool), 0);
        run_cache::set_test_ttl(Duration::ZERO);
    }

    /// Pins that ordinary `worktree` runs are unchanged. Passes today.
    #[tokio::test]
    async fn a_run_bound_to_no_tree_node_still_parks() {
        let state = test_state().await;
        let run_id = seed_run(&state, "worktree", Some(1_000)).await;

        let decision = decide(
            &state,
            run_id,
            "Bash",
            json!({"command": REDIRECTING_COMMAND}),
        )
        .await;

        assert_eq!(
            decision.decision, "pending_approval",
            "got {:?}",
            decision.reason
        );
        let (status, approvals) = run_status_and_action_approvals(&state, run_id).await;
        assert_eq!(status, "awaiting_approval");
        assert_eq!(approvals, 1);
    }

    const SKILL: &str = ".claude/skills/x/SKILL.md";

    fn skill_write(relative: &str) -> Value {
        json!({"file_path": format!("C:\\work\\repo\\{relative}"), "content": "text"})
    }

    /// A ticket held by the job `holder_job`, whose agent-written paths name `SKILL`.
    async fn seed_ticket(state: &AppState, holder_job: &str) -> i64 {
        use crate::task_claims::{Holder, HolderKind, NewTask, TaskKind, keys};
        let new = NewTask {
            key: keys::normalize("topic:skill-fix", Path::new("/repo")).unwrap(),
            kind: TaskKind::Declared,
            title: "fix the skill".to_owned(),
            detail: json!({}),
            guard_paths: vec![SKILL.to_owned()],
            hint_paths: vec![SKILL.to_owned()],
        };
        let holder = Holder {
            kind: HolderKind::Job,
            id: holder_job.to_owned(),
            worktree: r"C:\work\repo".to_owned(),
        };
        let outcome = crate::task_claims::store::claim(
            &state.pool,
            PROJECT,
            new,
            &holder,
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        assert!(outcome.is_won());
        sqlx::query_scalar("SELECT MAX(id) FROM task_claims")
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    async fn approve_skill(state: &AppState, ticket: i64) {
        assert!(
            crate::task_claims::approved_paths::replace(
                &state.pool,
                PROJECT,
                ticket,
                &[SKILL.to_owned()],
                chrono::Utc::now(),
            )
            .await
            .unwrap()
        );
    }

    /// Refused at the approval gate itself, not by an earlier fence that would let these tests
    /// pass with the lift broken.
    fn assert_unapproved(decision: &Decision) {
        assert_eq!(decision.decision, "deny", "got {:?}", decision.reason);
        assert!(
            decision
                .reason
                .contains(node_context::TREE_RUN_CANNOT_WAIT_FOR_APPROVAL),
            "got {:?}",
            decision.reason
        );
    }

    #[tokio::test]
    async fn a_tree_run_writes_only_the_paths_its_ticket_was_approved_for() {
        let state = test_state().await;
        // Not a `docs` branch: that one is fenced to its declared paths before the lift.
        let run_id = seed_tree_branch_run(&state, "code", &[".claude/**"]).await;
        let ticket = seed_ticket(&state, &format!("tree-{run_id}")).await;

        // Hint and guard paths alone are agent-written: they approve nothing.
        let decision = decide(&state, run_id, "Write", skill_write(SKILL)).await;
        assert_unapproved(&decision);

        approve_skill(&state, ticket).await;
        let decision = decide(&state, run_id, "Write", skill_write(SKILL)).await;
        assert_eq!(decision.decision, "allow", "got {:?}", decision.reason);

        for other in [".claude/skills/y/SKILL.md", ".claude/settings.json"] {
            let decision = decide(&state, run_id, "Write", skill_write(other)).await;
            assert_unapproved(&decision);
        }
    }

    #[tokio::test]
    async fn an_approval_on_another_holders_ticket_does_not_lift_the_refusal() {
        let state = test_state().await;
        let run_id = seed_tree_branch_run(&state, "code", &[".claude/**"]).await;
        let ticket = seed_ticket(&state, "some-other-job").await;
        approve_skill(&state, ticket).await;

        let decision = decide(&state, run_id, "Write", skill_write(SKILL)).await;
        assert_unapproved(&decision);
    }

    #[tokio::test]
    async fn a_failed_approval_lookup_refuses_the_write() {
        let state = test_state().await;
        let run_id = seed_tree_branch_run(&state, "code", &[".claude/**"]).await;
        let ticket = seed_ticket(&state, &format!("tree-{run_id}")).await;
        approve_skill(&state, ticket).await;
        sqlx::query("DROP TABLE task_approved_paths")
            .execute(&state.pool)
            .await
            .unwrap();

        let decision = decide(&state, run_id, "Write", skill_write(SKILL)).await;
        assert_unapproved(&decision);
    }

    #[tokio::test]
    async fn a_resolver_run_writes_a_path_approved_for_the_tree_it_merges() {
        let state = test_state().await;
        let node_run = seed_tree_branch_run(&state, "code", &[".claude/**"]).await;
        let ticket = seed_ticket(&state, &format!("tree-{node_run}")).await;
        approve_skill(&state, ticket).await;
        let resolver = seed_run(&state, "worktree", Some(1_000)).await;
        make_resolver(&state, resolver).await;
        sqlx::query("UPDATE vcs_requests SET args = ? WHERE resolution_run_id = ?")
            .bind(r#"{"op":"merge","source":"feature/docs","target":"master"}"#)
            .bind(resolver)
            .execute(&state.pool)
            .await
            .unwrap();

        let decision = decide(&state, resolver, "Write", skill_write(SKILL)).await;
        assert_eq!(decision.decision, "allow", "got {:?}", decision.reason);
    }

    /// Hands `run_id` to an escalated merge as its resolver, as `launch_once` does.
    async fn make_resolver(state: &AppState, run_id: i64) {
        sqlx::query(
            "INSERT INTO vcs_requests
               (op, args, project_id, project_root, origin, status, created_at, resolution_run_id)
             VALUES ('merge', '{}', ?, 'C:/repo', 'shell', 'escalated', '2026-11-25T00:00:00Z', ?)",
        )
        .bind(PROJECT)
        .bind(run_id)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_conflict_resolver_run_is_flagged_and_other_runs_are_not() {
        let state = test_state().await;
        let resolver = seed_run(&state, "worktree", None).await;
        let other = seed_run(&state, "worktree", None).await;
        make_resolver(&state, resolver).await;

        assert!(node_context::is_resolution_run(&state, resolver).await);
        assert!(!node_context::is_resolution_run(&state, other).await);
        let facts = run_cache::run_facts(&state, resolver, true)
            .await
            .unwrap()
            .unwrap();
        assert!(facts.resolution);
        assert_eq!(
            run_cache::unrecognized(Some(facts.as_ref()), "worktree"),
            crate::governance::classifier::Unrecognized::MayBeConfined
        );
    }

    #[tokio::test]
    async fn a_gated_command_in_a_resolver_run_is_refused_not_parked() {
        let state = test_state().await;
        let run_id = seed_run(&state, "worktree", Some(1_000)).await;
        make_resolver(&state, run_id).await;

        let decision = decide(
            &state,
            run_id,
            "Bash",
            json!({"command": REDIRECTING_COMMAND}),
        )
        .await;

        assert_eq!(decision.decision, "deny", "got {:?}", decision.reason);
        let (status, approvals) = run_status_and_action_approvals(&state, run_id).await;
        assert_eq!(status, "running");
        assert_eq!(approvals, 0);
    }

    /// A verify wake that started `child` as its continuation of the finished run `origin`.
    async fn make_verify_wake_child(state: &AppState, origin: i64, child: i64) {
        sqlx::query(
            "INSERT INTO verify_wakes (ticket_id, run_id, root_run_id, state, created_at, child_run_id)
             VALUES (?, ?, ?, 'delivered', '2026-11-25T00:00:00Z', ?)",
        )
        .bind(child)
        .bind(origin)
        .bind(origin)
        .bind(child)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_verify_wake_child_is_refused_not_parked() {
        let state = test_state().await;
        let origin = seed_run(&state, "worktree", Some(1_000)).await;
        let child = seed_run(&state, "worktree", Some(1_000)).await;
        make_verify_wake_child(&state, origin, child).await;

        assert!(node_context::is_verify_wake_run(&state, child).await);
        assert!(!node_context::is_verify_wake_run(&state, origin).await);

        let decision = decide(
            &state,
            child,
            "Bash",
            json!({"command": REDIRECTING_COMMAND}),
        )
        .await;

        assert_eq!(decision.decision, "deny", "got {:?}", decision.reason);
        assert!(
            decision
                .reason
                .contains(node_context::VERIFY_WAKE_RUN_CANNOT_WAIT_FOR_APPROVAL),
            "got {:?}",
            decision.reason
        );
        let (status, approvals) = run_status_and_action_approvals(&state, child).await;
        assert_eq!(status, "running");
        assert_eq!(approvals, 0);
        // The refusal is kept for the continuation's exit.
        let recorded: Vec<(String, String)> = sqlx::query_as(
            "SELECT tool_name, tool_input FROM verify_wake_refusals WHERE child_run_id = ?",
        )
        .bind(child)
        .fetch_all(&state.pool)
        .await
        .unwrap();
        assert_eq!(recorded.len(), 1, "got {recorded:?}");
        assert_eq!(recorded[0].0, "Bash");
        assert!(recorded[0].1.contains("command"), "got {:?}", recorded[0].1);
    }

    /// A tree leaf runs no cargo command that compiles; every other run is untouched.
    mod leaf_cargo {
        use super::super::leaf_self_check::runs_compiling_cargo;
        use super::*;
        use crate::command_reader::Shell;

        const RULE: &str = "a leaf does not run cargo test";

        /// A leaf run in a linked worktree whose project turns `leaf_self_check` to `flag`, with the
        /// broker scripts identical in both checkouts. The guard keeps the directories alive.
        async fn leaf_in_worktree(flag: bool) -> (AppState, tempfile::TempDir, i64, String) {
            let (tmp, main, wt) = checkout_pair("tree/x");
            // Git writes this in every linked worktree; the flag is read from the checkout it names.
            let admin = main.join(".git").join("worktrees").join("wt");
            std::fs::write(admin.join("commondir"), "../..\n").unwrap();
            for checkout in [&main, &wt] {
                std::fs::create_dir_all(checkout.join("scripts")).unwrap();
                std::fs::write(checkout.join("scripts").join("heavy.py"), "pass\n").unwrap();
                std::fs::write(
                    checkout.join("scripts").join("check_invariants.py"),
                    "pass\n",
                )
                .unwrap();
            }
            std::fs::create_dir_all(main.join(".nucleos").join("workflow")).unwrap();
            std::fs::write(
                main.join(".nucleos").join("workflow").join("speed.yaml"),
                format!("autonomy:\n  leaf_self_check: {flag}\n"),
            )
            .unwrap();
            let state = test_state().await;
            let (run_id, node_id, _) = seed_node_run(&state, "worktree", "leaf", Some(1_000)).await;
            sqlx::query("UPDATE runs SET cwd = ? WHERE id = ?")
                .bind(wt.to_str().unwrap())
                .bind(run_id)
                .execute(&state.pool)
                .await
                .unwrap();
            (state, tmp, run_id, node_id)
        }

        async fn shell(state: &AppState, run_id: i64, tool: &str, command: &str) -> Decision {
            decide(state, run_id, tool, json!({ "command": command })).await
        }

        fn assert_refused(decision: &Decision, what: &str) {
            assert_eq!(decision.decision, "deny", "{what}: {}", decision.reason);
            assert!(
                decision.reason.contains(RULE),
                "{what}: {}",
                decision.reason
            );
        }

        #[tokio::test]
        async fn a_leaf_may_not_run_cargo_test_with_the_self_check_flag_on_or_off() {
            for flag in [false, true] {
                let (state, _tmp, run_id, node_id) = leaf_in_worktree(flag).await;
                let decision = shell(&state, run_id, "Bash", "cargo test -p x").await;
                assert_refused(&decision, "cargo test");
                for text in [
                    "tests are the gate's".to_owned(),
                    "red_expected: [<names>]".to_owned(),
                    format!("python scripts/heavy.py --agent leaf-{node_id} cargo fmt -p <crate>"),
                    format!(
                        "python scripts/heavy.py --agent leaf-{node_id} python scripts/check_invariants.py"
                    ),
                ] {
                    assert!(
                        decision.reason.contains(&text),
                        "{text}: {}",
                        decision.reason
                    );
                }
                // The check form is named only when it is permitted.
                assert_eq!(
                    decision.reason.contains("cargo check -p <crate> --tests"),
                    flag,
                    "{}",
                    decision.reason
                );
            }
        }

        #[tokio::test]
        async fn a_leaf_may_not_reach_cargo_through_a_wrapper_a_cd_or_an_assignment() {
            let (state, _tmp, run_id, node_id) = leaf_in_worktree(true).await;
            for command in [
                format!("python scripts/heavy.py --agent leaf-{node_id} cargo test -p x"),
                format!("python scripts/heavy.py --agent leaf-{node_id} -- cargo test --workspace"),
                format!("python scripts/heavy.py --agent leaf-{node_id} cargo check --workspace"),
                "cd core && cargo test".to_owned(),
                "RUSTFLAGS=-Dwarnings cargo build".to_owned(),
                "cargo fmt -p core && cargo clippy --all-targets".to_owned(),
            ] {
                assert_refused(&shell(&state, run_id, "Bash", &command).await, &command);
            }
            assert_refused(
                &shell(&state, run_id, "PowerShell", "cd core; cargo test -p x").await,
                "PowerShell",
            );
        }

        #[tokio::test]
        async fn a_leaf_keeps_its_admitted_self_check_forms() {
            for flag in [false, true] {
                let (state, _tmp, run_id, node_id) = leaf_in_worktree(flag).await;
                let heavy = format!("python scripts/heavy.py --agent leaf-{node_id}");
                for command in [
                    format!("{heavy} cargo fmt -p core"),
                    format!("{heavy} python scripts/check_invariants.py"),
                ] {
                    assert_allowed(&shell(&state, run_id, "Bash", &command).await, &command);
                }
                for subcommand in ["check", "clippy"] {
                    let command = format!("{heavy} cargo {subcommand} -p core --tests");
                    let decision = shell(&state, run_id, "Bash", &command).await;
                    if flag {
                        assert_allowed(&decision, &command);
                    } else {
                        assert_refused(&decision, &command);
                    }
                }
            }
        }

        #[tokio::test]
        async fn a_leaf_may_still_mention_cargo_and_run_what_does_not_compile() {
            let (state, _tmp, run_id, _) = leaf_in_worktree(false).await;
            assert_allowed(
                &shell(&state, run_id, "Bash", "grep \"cargo test\" README.md").await,
                "grep",
            );
            for command in [
                "cargo fmt -p core --check",
                "cargo metadata --no-deps",
                "cargo tree",
                "cargo --version",
            ] {
                let decision = shell(&state, run_id, "Bash", command).await;
                assert!(
                    !decision.reason.contains(RULE),
                    "{command}: {}",
                    decision.reason
                );
            }
        }

        #[tokio::test]
        async fn a_run_that_is_not_a_leaf_may_still_run_cargo_test() {
            let state = test_state().await;
            let plain = seed_run(&state, "worktree", Some(1_000)).await;
            assert_allowed(
                &shell(&state, plain, "Bash", "cargo test -p x").await,
                "a run with no node",
            );
            for kind in ["orchestrator", "root"] {
                let (run_id, _, _) = seed_node_run(&state, "worktree", kind, Some(1_000)).await;
                let decision = shell(&state, run_id, "Bash", "cargo test -p x").await;
                assert!(
                    !decision.reason.contains(RULE),
                    "{kind}: {}",
                    decision.reason
                );
            }
        }

        #[tokio::test]
        async fn the_cargo_refusal_never_counts_toward_the_denial_limit() {
            let (state, _tmp, run_id, _) = leaf_in_worktree(false).await;
            for _ in 0..8 {
                assert_refused(
                    &shell(&state, run_id, "Bash", "cargo test -p x").await,
                    "cargo test",
                );
            }
            let denials: i64 = sqlx::query_scalar("SELECT denials FROM runs WHERE id = ?")
                .bind(run_id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
            assert_eq!(denials, 0);
        }

        #[test]
        fn every_compiling_spelling_of_cargo_is_seen() {
            for command in [
                "cargo test",
                "cargo t -p x",
                "cargo b",
                "cargo c",
                "cargo r",
                "cargo d",
                "cargo bench",
                "cargo doc",
                "cargo rustc -p x",
                "cargo nextest run --workspace",
                "cargo build --workspace",
                "cargo +nightly --color never clippy",
                "cargo.exe check",
                "/c/rust/bin/cargo test",
                "env FOO=1 cargo test",
                "timeout 600 cargo test",
                "time cargo build 2>&1 | tail -5",
                "ls; cargo test",
                "(cd core && cargo test)",
                "for p in a b; do cargo test -p $p; done",
                "echo $(cargo test)",
                "python3 scripts/heavy.py --prio 1 -- cargo test",
            ] {
                assert!(runs_compiling_cargo(command, Shell::Posix), "{command}");
            }
            assert!(runs_compiling_cargo(
                "$env:RUST_LOG='x'; cargo test",
                Shell::PowerShell
            ));
        }

        #[test]
        fn a_line_that_compiles_nothing_is_left_alone() {
            for command in [
                "cargo fmt -p core",
                "cargo fmt --all -- --check",
                "cargo metadata",
                "cargo tree -i serde",
                "cargo --version",
                "grep \"cargo test\" x",
                "rg 'cargo build' core",
                "echo cargo test",
                "git commit -m \"cargo test passes\"",
                "python scripts/check_invariants.py",
                "python scripts/heavy.py --agent leaf-a cargo fmt -p core",
            ] {
                assert!(!runs_compiling_cargo(command, Shell::Posix), "{command}");
            }
        }
    }

    /// A warm `Read` costs at most two SQL statements, counted from sqlx's own statement log.
    mod warm_read_statements {
        use super::*;
        use std::fmt::Debug;
        use std::sync::Mutex;
        use tracing::Instrument;
        use tracing::field::{Field, Visit};
        use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
        use tracing_subscriber::registry::LookupSpan;

        /// Only statements issued inside this span are counted, so a test sharing the process adds
        /// none.
        const COUNTED: &str = "counted_statements";

        static STATEMENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

        /// sqlx runs a SQLite statement on the connection's own thread, inside the caller's span. A
        /// thread-local subscriber never sees that thread, so this layer is installed globally.
        struct StatementLog;

        impl<S> Layer<S> for StatementLog
        where
            S: tracing::Subscriber + for<'a> LookupSpan<'a>,
        {
            fn on_event(&self, event: &tracing::Event<'_>, context: Context<'_, S>) {
                if event.metadata().target() != "sqlx::query" {
                    return;
                }
                let counted = context
                    .event_scope(event)
                    .is_some_and(|mut scope| scope.any(|span| span.name() == COUNTED));
                if counted {
                    let mut summary = Summary(String::new());
                    event.record(&mut summary);
                    STATEMENTS.lock().unwrap().push(summary.0);
                }
            }
        }

        struct Summary(String);

        impl Visit for Summary {
            fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
                if field.name() == "summary" {
                    self.0 = format!("{value:?}");
                }
            }
        }

        #[tokio::test]
        async fn a_warm_read_makes_at_most_two_statements() {
            tracing::subscriber::set_global_default(
                tracing_subscriber::registry().with(StatementLog),
            )
            .expect("no other test installs a global subscriber");
            run_cache::set_test_ttl(Duration::from_secs(60));
            let state = test_state().await;
            let (run_id, _, _) = seed_node_run(&state, "worktree", "leaf", Some(1_000)).await;
            let cold = answer(&state, run_id, "Read", read_input()).await;
            assert_allowed(&cold.decision, "the cold read");

            let warm = answer(&state, run_id, "Read", read_input())
                .instrument(tracing::info_span!(COUNTED))
                .await;
            run_cache::set_test_ttl(Duration::ZERO);
            assert_allowed(&warm.decision, "the warm read");

            let statements = STATEMENTS.lock().unwrap().clone();
            // Zero would mean the count sees nothing, not that the read is free: the verdict is
            // recorded.
            assert!(
                (1..=2).contains(&statements.len()),
                "a warm read ran {} statements: {statements:#?}",
                statements.len()
            );
        }
    }
}
