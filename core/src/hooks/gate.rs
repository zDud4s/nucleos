//! The node gate: one engine-neutral entry point for a tool call of a governed run.
//!
//! An engine adapter (the Claude hook today, a Codex wrapper later) only translates its payload
//! into [`NodeGateRequest`] and the answer back into its own dialect. The rules stay in
//! `pretooluse_decision`, and Claude's answer is returned unchanged.
//!
//! Fail closed: an engine the gate does not know is refused, never routed down a permissive path.

use super::*;

/// Engines the gate knows how to govern. Anything else is refused.
pub const SUPPORTED_ENGINES: [&str; 2] = ["claude", "codex"];

/// What an engine adapter sends before a tool call.
#[derive(Deserialize)]
pub struct NodeGateRequest {
    /// A claim only: a run's own key names its run and this is dropped (see `pretooluse_decision`).
    pub run_id: i64,
    pub engine: String,
    pub tool_name: String,
    #[serde(default)]
    pub tool_input: Value,
    /// Informational: the daemon resolves the cwd from the run's own row.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Informational: the daemon resolves the session from the run's own row.
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub agent_type: Option<String>,
    #[serde(default)]
    pub subagent: bool,
    /// The run is limited to the daemon's own MCP tools. A claim from the wrapper's body: trusting
    /// it is sound because it can only ADD a restriction, never lift one.
    #[serde(default)]
    pub mcp_only: bool,
}

/// What an engine adapter sends after a tool call.
#[derive(Deserialize)]
pub struct NodeGatePostRequest {
    /// A claim only, as on [`NodeGateRequest`].
    pub run_id: i64,
    pub engine: String,
    pub tool_name: String,
    #[serde(default)]
    pub tool_input: Value,
    #[serde(default)]
    pub tool_response: Value,
    #[serde(default)]
    pub tool_use_id: Option<String>,
    pub event: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
}

/// Whether the gate governs `engine`.
pub fn engine_is_supported(engine: &str) -> bool {
    SUPPORTED_ENGINES.contains(&engine)
}

fn deny(reason: impl Into<String>) -> Json<PreToolUseAnswer> {
    Json(PreToolUseAnswer {
        decision: Decision {
            decision: "deny".to_owned(),
            reason: reason.into(),
        },
        updated_input: None,
        additional_context: None,
    })
}

/// A Codex wrapper has no way to wait for a person, so a call that would be
/// asked about (`asking`) or parked for approval (`pending_approval`) is refused outright. Any
/// other answer, and every answer for another engine, passes through unchanged.
pub fn engine_answer(engine: &str, answer: PreToolUseAnswer) -> PreToolUseAnswer {
    if !crate::engines::adapters::engine_facts::gate_can_wait_for_owner(engine)
        && matches!(
            answer.decision.decision.as_str(),
            "asking" | "pending_approval"
        )
    {
        let Json(refused) = deny(format!(
            "{} - a codex node cannot wait for approval, so the call is refused",
            answer.decision.reason
        ));
        return refused;
    }
    answer
}

/// `POST /hooks/pretooluse-decision`: the decision of `pretooluse_decision`, after the wall of the
/// workflow phase the run plays (see `role_policy::phase_wall`). Claude's hook arrives here.
pub async fn pretooluse_with_phase_wall(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(payload): Json<PreToolUsePayload>,
) -> Json<PreToolUseAnswer> {
    let run_id = match &scope {
        Scope::Run(id) => *id,
        _ => payload.run_id,
    };
    if let Some(reason) =
        crate::role_policy::phase_wall(&state.pool, run_id, &payload.tool_name, &payload.tool_input)
            .await
    {
        return deny(reason);
    }
    pretooluse_decision(State(state), Extension(scope), Json(payload)).await
}

/// `POST /hooks/node-gate`.
pub async fn node_gate(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(request): Json<NodeGateRequest>,
) -> Json<PreToolUseAnswer> {
    if !engine_is_supported(&request.engine) {
        return deny(format!(
            "engine {:?} is not supported by the node gate - refusing",
            request.engine
        ));
    }
    // The wrappers send run_id 0 when NUCLEOS_RUN_ID is missing. A run key names the run on its own;
    // any other key leaves the body's claim as the only identifier, and 0 names no run: refuse.
    if !matches!(scope, Scope::Run(_)) && request.run_id <= 0 {
        return deny("the call names no run - refusing".to_owned());
    }
    // Codex keeps one hook per launch, so an `McpOnly` run's restriction rides in the gate's own
    // body. The claim can only add restriction, so trusting it is sound.
    if request.mcp_only
        && let Some(reason) =
            crate::engines::adapters::engine_facts::mcp_only_refusal(&request.tool_name)
    {
        return deny(reason);
    }
    // A run that plays a workflow phase is held to that phase's tools on every engine (unlike the
    // tree role table below, which only the engines without cockpit walls need).
    let phase_run = match &scope {
        Scope::Run(id) => *id,
        _ => request.run_id,
    };
    if let Some(reason) = crate::role_policy::phase_wall(
        &state.pool,
        phase_run,
        &request.tool_name,
        &request.tool_input,
    )
    .await
    {
        return deny(reason);
    }
    let engine = request.engine;
    if crate::engines::adapters::engine_facts::gate_enforces_roles(&engine) {
        // Claude keeps its cockpit tool walls; an engine without them gets the role table here.
        let run_id = match &scope {
            Scope::Run(id) => *id,
            _ => request.run_id,
        };
        let caller = crate::role_policy::Caller {
            agent_id: request.agent_id.clone(),
            agent_type: request.agent_type.clone(),
            subagent: request.subagent,
        };
        match crate::role_policy::node_role(&state.pool, &caller, Some(run_id)).await {
            Some(role) => {
                if let Err(reason) = crate::role_policy::role_allows_tool(
                    role,
                    &request.tool_name,
                    &request.tool_input,
                ) {
                    return deny(reason);
                }
            }
            // A subagent marker with no node behind it: the role cannot be placed, so refuse.
            None if caller.is_subagent() => {
                return deny(format!(
                    "the node role of this call could not be resolved - refusing {:?}",
                    request.tool_name
                ));
            }
            // No node row: not a node run, so the role table does not apply.
            None => {}
        }
    }
    // Codex sends every shell call as `Bash`; on a Windows host the line is PowerShell.
    let tool_name = crate::engines::adapters::engine_facts::classified_tool_name(
        &engine,
        &request.tool_name,
        cfg!(windows),
    )
    .to_owned();
    // Codex wraps the line in `pwsh -NoProfile -Command '<code>'`; the classifier judges the code.
    let mut tool_input = request.tool_input.clone();
    if tool_name == "PowerShell" {
        let inner = tool_input
            .get("command")
            .and_then(Value::as_str)
            .and_then(|cmd| {
                crate::engines::adapters::engine_facts::unwrapped_shell_command(
                    &engine,
                    cmd,
                    cfg!(windows),
                )
            });
        if let Some(inner) = inner {
            tool_input["command"] = Value::String(inner);
        }
        // Codex cannot rewrite a command, so it types the run wrapper itself; the gate judges the
        // command behind it. Any missing path leaves the line as it is (and so refused).
        let behind_wrapper = tool_input
            .get("command")
            .and_then(Value::as_str)
            .and_then(|cmd| {
                let exe = std::env::current_exe().ok()?;
                let data = crate::daemon_client::data_dir()?;
                crate::engines::adapters::engine_facts::unwrapped_filter_run(
                    cmd,
                    &exe,
                    &data.join(crate::execution::output_filter::RUN_OUTPUT_DIR),
                )
            });
        if let Some(inner) = behind_wrapper {
            tool_input["command"] = Value::String(inner);
        }
    }
    // Codex's `apply_patch` is a write of the files its headers name: each one is judged as the
    // `Write` or `Edit` it amounts to, so the owned-file guards apply to it as they do to Claude's
    // tools. The first answer that is not `allow` wins.
    let patch = (tool_name == "apply_patch")
        .then(|| crate::role_policy::patch_files(&request.tool_input))
        .filter(|files| !files.is_empty());
    let calls: Vec<(String, Value)> = match patch {
        Some(files) => files
            .into_iter()
            .map(|(path, adds)| {
                let tool = if adds { "Write" } else { "Edit" };
                (tool.to_owned(), serde_json::json!({"file_path": path}))
            })
            .collect(),
        None => vec![(tool_name, tool_input)],
    };
    // The key decides the run inside `pretooluse_decision`; the body's claim is dropped there.
    let mut answer = None;
    for (tool_name, tool_input) in calls {
        let Json(next) = pretooluse_decision(
            State(state.clone()),
            Extension(scope.clone()),
            Json(PreToolUsePayload {
                run_id: request.run_id,
                tool_name,
                tool_input,
                agent_id: request.agent_id.clone(),
                agent_type: request.agent_type.clone(),
                subagent: request.subagent,
            }),
        )
        .await;
        let allowed = next.decision.decision == "allow";
        answer = Some(next);
        if !allowed {
            break;
        }
    }
    let mut answer = answer.expect("a gate call always judges at least one tool call");
    if request.tool_name == "Read"
        && answer.decision.decision == "allow"
        && let Some(reason) = super::bounded_read::unbounded_read_refusal(
            &state,
            phase_run,
            &request.tool_input,
            request.cwd.as_deref(),
        )
        .await
    {
        return deny(reason);
    }
    if answer.decision.decision == "deny" {
        answer.decision.reason =
            crate::engines::adapters::engine_facts::engine_reason(&engine, &answer.decision.reason);
    }
    Json(engine_answer(&engine, answer))
}

/// `POST /hooks/node-gate-post`: taints the run when the call read third-party text, then records
/// the outcome. A taint that cannot be written answers 500.
pub async fn node_gate_post(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(request): Json<NodeGatePostRequest>,
) -> StatusCode {
    if !engine_is_supported(&request.engine) {
        return StatusCode::UNPROCESSABLE_ENTITY;
    }
    let run_id = match &scope {
        Scope::Run(id) => *id,
        _ => request.run_id,
    };
    if let Some(bare) = request.tool_name.strip_prefix("mcp__nucleos__")
        && crate::mcp_tools::effect_of_call(&state.pool, bare, &request.tool_input).await
            == crate::mcp_tools::ToolEffect::ReadsUntrusted
    {
        if let Err(error) =
            crate::execution::runs::mark_untrusted_context(&state.pool, run_id).await
        {
            tracing::warn!(run_id, tool = bare, %error, "node-gate-post: could not record untrusted context");
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
        let stored = crate::governance::shadow::stored_tool_input(&request.tool_input);
        if let Err(error) =
            crate::execution::runs::record_untrusted_read(&state.pool, run_id, bare, Some(&stored))
                .await
        {
            tracing::warn!(run_id, tool = bare, %error, "node-gate-post: marked, but could not record what was read");
        }
    }
    posttooluse_outcome(
        State(state),
        Extension(scope),
        Json(PostToolUsePayload {
            run_id,
            tool_name: request.tool_name,
            tool_input: request.tool_input,
            tool_response: request.tool_response,
            tool_use_id: request.tool_use_id,
            event: request.event,
        }),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn test_state() -> AppState {
        nucleos_core::channels::testkit::state().await
    }

    /// A worktree run in flight, so its decisions leave a `shadow_decisions` row.
    async fn in_flight_run(state: &AppState) -> i64 {
        let run_id = sqlx::query(
            "INSERT INTO runs (prompt, status, mode, project_id, cwd, created_at)
             VALUES ('x', 'running', 'worktree', 'proj-1', NULL, '2026-11-28T00:00:00Z')",
        )
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let task =
            tokio::spawn(async { tokio::time::sleep(std::time::Duration::from_secs(60)).await });
        state
            .run_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(run_id, task.abort_handle());
        run_id
    }

    fn request(run_id: i64, engine: &str, tool: &str) -> NodeGateRequest {
        NodeGateRequest {
            run_id,
            engine: engine.to_owned(),
            tool_name: tool.to_owned(),
            tool_input: json!({}),
            cwd: None,
            session_id: None,
            agent_id: None,
            agent_type: None,
            subagent: false,
            mcp_only: false,
        }
    }

    fn post_request(run_id: i64, engine: &str, tool: &str) -> NodeGatePostRequest {
        NodeGatePostRequest {
            run_id,
            engine: engine.to_owned(),
            tool_name: tool.to_owned(),
            tool_input: json!({}),
            tool_response: json!({"success": true}),
            tool_use_id: None,
            event: "PostToolUse".to_owned(),
            cwd: None,
            session_id: None,
        }
    }

    async fn rows_for(state: &AppState, run_id: i64) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM shadow_decisions WHERE run_id = ?")
            .bind(run_id)
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    async fn outcome_event(state: &AppState, run_id: i64) -> Option<String> {
        // Outcomes go through the batched telemetry writer; drain it before reading.
        crate::telemetry_writer::writer_for(&state.pool)
            .flush()
            .await;
        sqlx::query_scalar("SELECT outcome_event FROM shadow_decisions WHERE run_id = ?")
            .bind(run_id)
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn node_gate_refuses_an_unknown_engine() {
        let state = test_state().await;
        let run_id = in_flight_run(&state).await;
        let Json(answer) = node_gate(
            State(state.clone()),
            Extension(Scope::Run(run_id)),
            Json(request(run_id, "mystery", "Read")),
        )
        .await;
        assert_eq!(answer.decision.decision, "deny");
        assert!(answer.decision.reason.contains("mystery"));
        assert_eq!(rows_for(&state, run_id).await, 0, "the rules never ran");
    }

    #[tokio::test]
    async fn a_call_that_names_no_run_is_denied() {
        let state = test_state().await;
        // No run key and the wrapper's fallback id 0: nothing identifies the run.
        let Json(answer) = node_gate(
            State(state.clone()),
            Extension(Scope::Control),
            Json(request(0, "codex", "Read")),
        )
        .await;
        assert_eq!(answer.decision.decision, "deny");
        assert!(answer.decision.reason.contains("no run"));
    }

    #[tokio::test]
    async fn node_gate_matches_pretooluse_decision_for_claude() {
        let state = test_state().await;
        let via_gate = in_flight_run(&state).await;
        let via_hook = in_flight_run(&state).await;

        let Json(gate) = node_gate(
            State(state.clone()),
            Extension(Scope::Run(via_gate)),
            Json(request(via_gate, "claude", "Read")),
        )
        .await;
        let Json(hook) = pretooluse_decision(
            State(state.clone()),
            Extension(Scope::Run(via_hook)),
            Json(PreToolUsePayload {
                run_id: via_hook,
                tool_name: "Read".to_owned(),
                tool_input: json!({}),
                agent_id: None,
                agent_type: None,
                subagent: false,
            }),
        )
        .await;
        assert_eq!(gate.decision.decision, "allow");
        assert_eq!(
            serde_json::to_value(&gate).unwrap(),
            serde_json::to_value(&hook).unwrap()
        );
    }

    #[tokio::test]
    async fn node_gate_post_refuses_an_unknown_engine_and_records_for_claude() {
        let state = test_state().await;
        let run_id = in_flight_run(&state).await;
        let _ = node_gate(
            State(state.clone()),
            Extension(Scope::Run(run_id)),
            Json(request(run_id, "claude", "Read")),
        )
        .await;

        let refused = node_gate_post(
            State(state.clone()),
            Extension(Scope::Run(run_id)),
            Json(post_request(run_id, "mystery", "Read")),
        )
        .await;
        assert_eq!(refused, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            outcome_event(&state, run_id).await,
            None,
            "a refused engine records nothing"
        );

        let ok = node_gate_post(
            State(state.clone()),
            Extension(Scope::Run(run_id)),
            Json(post_request(run_id, "claude", "Read")),
        )
        .await;
        assert_eq!(ok, StatusCode::OK);
        assert_eq!(
            outcome_event(&state, run_id).await.as_deref(),
            Some("PostToolUse")
        );
    }

    #[tokio::test]
    async fn node_gate_ignores_a_body_run_id_in_favour_of_the_key() {
        let state = test_state().await;
        let mine = in_flight_run(&state).await;
        let other = in_flight_run(&state).await;

        let Json(answer) = node_gate(
            State(state.clone()),
            Extension(Scope::Run(mine)),
            Json(request(other, "claude", "Read")),
        )
        .await;
        assert_eq!(answer.decision.decision, "allow");
        assert_eq!(rows_for(&state, mine).await, 1);
        assert_eq!(rows_for(&state, other).await, 0);
    }

    async fn node_for_run(state: &AppState, run_id: i64, kind: &str, owned: &str) {
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, owned_paths, \
             run_id, created_at, updated_at) \
             VALUES (?, ?, 0, ?, 't', 'g', 'running', ?, ?, '2026-11-28T00:00:00Z', '2026-11-28T00:00:00Z')",
        )
        .bind(format!("n{run_id}"))
        .bind(format!("n{run_id}"))
        .bind(kind)
        .bind(owned)
        .bind(run_id.to_string())
        .execute(&state.pool)
        .await
        .unwrap();
    }

    async fn gate_decision(state: &AppState, run_id: i64, engine: &str, tool: &str) -> String {
        let Json(answer) = node_gate(
            State(state.clone()),
            Extension(Scope::Run(run_id)),
            Json(request(run_id, engine, tool)),
        )
        .await;
        answer.decision.decision
    }

    #[tokio::test]
    async fn the_codex_gate_enforces_roles_and_the_claude_gate_does_not() {
        let state = test_state().await;
        let leaf = in_flight_run(&state).await;
        node_for_run(&state, leaf, "leaf", r#"["a/**"]"#).await;
        let orchestrator = in_flight_run(&state).await;
        node_for_run(&state, orchestrator, "orchestrator", "[]").await;

        assert_eq!(
            gate_decision(&state, orchestrator, "codex", "Bash").await,
            "deny"
        );
        assert_eq!(gate_decision(&state, leaf, "codex", "Agent").await, "deny");
        assert_ne!(gate_decision(&state, leaf, "codex", "Read").await, "deny");
        // Claude keeps its cockpit walls: the role table is not applied to it.
        assert_ne!(
            gate_decision(&state, orchestrator, "claude", "Bash").await,
            "deny"
        );
        // A run with no node row is not a node run, so the role table does not apply: the codex
        // answer is the base decision, except that a question becomes a refusal.
        let plain = in_flight_run(&state).await;
        for tool in ["Bash", "Read"] {
            let base = gate_decision(&state, plain, "claude", tool).await;
            let codex = gate_decision(&state, plain, "codex", tool).await;
            let expected = if matches!(base.as_str(), "asking" | "pending_approval") {
                "deny"
            } else {
                base.as_str()
            };
            assert_eq!(codex, expected, "plain run, tool {tool}: base was {base}");
        }
    }

    async fn gate_answer_with_input(
        state: &AppState,
        run_id: i64,
        tool: &str,
        input: Value,
    ) -> PreToolUseAnswer {
        let mut req = request(run_id, "codex", tool);
        req.tool_input = input;
        let Json(answer) = node_gate(
            State(state.clone()),
            Extension(Scope::Run(run_id)),
            Json(req),
        )
        .await;
        answer
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_codex_powershell_read_is_allowed_on_a_windows_host() {
        let state = test_state().await;
        let leaf = in_flight_run(&state).await;
        node_for_run(&state, leaf, "leaf", r#"["a/**"]"#).await;
        let answer = gate_answer_with_input(
            &state,
            leaf,
            "Bash",
            json!({"command": "Get-Content -Raw '.agents/skills/executor/SKILL.md'"}),
        )
        .await;
        assert_eq!(
            answer.decision.decision, "allow",
            "{}",
            answer.decision.reason
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_codex_pwsh_wrapped_read_is_allowed_on_a_windows_host() {
        let state = test_state().await;
        let leaf = in_flight_run(&state).await;
        node_for_run(&state, leaf, "leaf", r#"["a/**"]"#).await;
        let answer = gate_answer_with_input(
            &state,
            leaf,
            "Bash",
            json!({"command": r#""C:\Program Files\PowerShell\7\pwsh.exe" -NoProfile -Command 'Get-Content -Raw core/src/execution/runs/launch_route.rs'"#}),
        )
        .await;
        assert_eq!(
            answer.decision.decision, "allow",
            "{}",
            answer.decision.reason
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_codex_pwsh_wrapped_destructive_command_is_not_allowed() {
        let state = test_state().await;
        let leaf = in_flight_run(&state).await;
        node_for_run(&state, leaf, "leaf", r#"["a/**"]"#).await;
        let answer = gate_answer_with_input(
            &state,
            leaf,
            "Bash",
            json!({"command": r#"pwsh -NoProfile -Command 'Remove-Item -Recurse C:\'"#}),
        )
        .await;
        assert_ne!(
            answer.decision.decision, "allow",
            "{}",
            answer.decision.reason
        );
    }

    #[tokio::test]
    async fn a_codex_apply_patch_is_judged_as_a_write_not_as_an_unrecognized_tool() {
        let state = test_state().await;
        let leaf = in_flight_run(&state).await;
        node_for_run(&state, leaf, "leaf", r#"["a/**"]"#).await;
        let answer = gate_answer_with_input(
            &state,
            leaf,
            "apply_patch",
            json!({"command": "*** Begin Patch
*** Add File: .nucleos-root-report.md
+done
*** End Patch"}),
        )
        .await;
        assert!(
            !answer.decision.reason.contains("unrecognized"),
            "{}",
            answer.decision.reason
        );
    }

    async fn set_phase(state: &AppState, run_id: i64, phase: &str) {
        sqlx::query("UPDATE runs SET phase = ? WHERE id = ?")
            .bind(phase)
            .bind(run_id)
            .execute(&state.pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_phase_run_is_walled_on_every_engine_and_a_plain_run_is_not() {
        let state = test_state().await;
        let plan = in_flight_run(&state).await;
        set_phase(&state, plan, "plan").await;
        let review = in_flight_run(&state).await;
        set_phase(&state, review, "review").await;
        let execute = in_flight_run(&state).await;
        set_phase(&state, execute, "execute").await;
        let plain = in_flight_run(&state).await;
        for engine in ["claude", "codex"] {
            assert_eq!(gate_decision(&state, plan, engine, "Edit").await, "deny");
            assert_eq!(gate_decision(&state, review, engine, "Edit").await, "deny");
            assert_ne!(gate_decision(&state, review, engine, "Read").await, "deny");
            // A phase that grants the tool adds nothing: the answer is the plain run's base one.
            assert_eq!(
                gate_decision(&state, execute, engine, "Edit").await,
                gate_decision(&state, plain, engine, "Edit").await,
                "{engine}"
            );
        }
        // No phase: the wall does not apply, so no refusal names a phase.
        let Json(answer) = node_gate(
            State(state.clone()),
            Extension(Scope::Run(plain)),
            Json(request(plain, "claude", "Edit")),
        )
        .await;
        assert!(
            !answer.decision.reason.contains("phase"),
            "{}",
            answer.decision.reason
        );

        // The reason names the phase and the tool.
        let Json(answer) = node_gate(
            State(state.clone()),
            Extension(Scope::Run(plan)),
            Json(request(plan, "claude", "Edit")),
        )
        .await;
        assert!(
            answer.decision.reason.contains("plan"),
            "{}",
            answer.decision.reason
        );
        assert!(
            answer.decision.reason.contains("Edit"),
            "{}",
            answer.decision.reason
        );

        // Claude's own hook route walls a phase run too.
        let Json(answer) = pretooluse_with_phase_wall(
            State(state.clone()),
            Extension(Scope::Run(review)),
            Json(PreToolUsePayload {
                run_id: review,
                tool_name: "Write".to_owned(),
                tool_input: json!({}),
                agent_id: None,
                agent_type: None,
                subagent: false,
            }),
        )
        .await;
        assert_eq!(answer.decision.decision, "deny");
    }

    async fn mcp_only_decision(state: &AppState, run_id: i64, tool: &str) -> PreToolUseAnswer {
        let mut claimed = request(run_id, "codex", tool);
        claimed.mcp_only = true;
        let Json(answer) = node_gate(
            State(state.clone()),
            Extension(Scope::Run(run_id)),
            Json(claimed),
        )
        .await;
        answer
    }

    #[tokio::test]
    async fn the_gate_denies_a_non_daemon_tool_for_an_mcp_only_run() {
        let state = test_state().await;
        let run_id = in_flight_run(&state).await;
        for tool in ["Read", "Bash", "mcp__other__x"] {
            let answer = mcp_only_decision(&state, run_id, tool).await;
            assert_eq!(answer.decision.decision, "deny", "{tool}");
            assert!(
                answer.decision.reason.contains("nucleos MCP tools"),
                "{tool}"
            );
        }
        assert_eq!(rows_for(&state, run_id).await, 0, "the rules never ran");
    }

    #[tokio::test]
    async fn the_gate_allows_a_daemon_mcp_tool_for_an_mcp_only_run() {
        let state = test_state().await;
        let run_id = in_flight_run(&state).await;
        let answer = mcp_only_decision(&state, run_id, "mcp__nucleos__tree_status").await;
        assert_ne!(
            answer.decision.decision, "deny",
            "{}",
            answer.decision.reason
        );
    }

    #[tokio::test]
    async fn an_unresolvable_node_role_fails_closed() {
        let state = test_state().await;
        let run_id = in_flight_run(&state).await;
        let mut marked = request(run_id, "codex", "Read");
        marked.subagent = true;
        marked.agent_id = Some("ghost".to_owned());
        let Json(answer) = node_gate(
            State(state.clone()),
            Extension(Scope::Run(run_id)),
            Json(marked),
        )
        .await;
        assert_eq!(answer.decision.decision, "deny");
        assert!(answer.decision.reason.contains("Read"));
        assert_eq!(rows_for(&state, run_id).await, 0, "the rules never ran");
    }

    #[test]
    fn codex_gate_turns_asking_and_pending_approval_into_deny() {
        let answer = |decision: &str| PreToolUseAnswer {
            decision: Decision {
                decision: decision.to_owned(),
                reason: "why".to_owned(),
            },
            updated_input: Some(json!({"command": "x"})),
            additional_context: Some("note".to_owned()),
        };
        for decision in ["asking", "pending_approval"] {
            let mapped = engine_answer("codex", answer(decision));
            assert_eq!(mapped.decision.decision, "deny", "{decision}");
            assert!(mapped.decision.reason.contains("why"));
            assert!(mapped.updated_input.is_none());
            assert!(mapped.additional_context.is_none());
            // Claude keeps its own dialect: the same answer passes through unchanged.
            assert_eq!(
                engine_answer("claude", answer(decision)).decision.decision,
                decision
            );
        }
        for decision in ["allow", "deny"] {
            assert_eq!(
                engine_answer("codex", answer(decision)).decision.decision,
                decision
            );
        }
    }
}
