//! A tree leaf never runs the tests itself. A test line (`cargo test`, bare or wrapped by
//! `python scripts/heavy.py`) from a `Leaf` is refused with the rule that replaces it: the gate
//! proves the tests, and the leaf closes with `red_expected: [<test names>]`.

use super::*;
use crate::governance::command_kind::{Kind, kind_of};

/// What a leaf is told when it tries to run tests.
pub(super) const LEAF_TESTS_REFUSAL: &str = "A leaf does not run tests (spec S4): the gate proves them \
     after your branch lands. Do not retry. If you wrote tests that the gate must see red, close the \
     node with `red_expected: [<test names>]` in your handoff; that counts as success. Before closing \
     you may run only `cargo fmt -p <crate>` and `python scripts/check_invariants.py`, each via \
     `python scripts/heavy.py --agent leaf-<node id> ...`.";

/// PURE: whether any segment of `command` runs tests, read bare and through a `heavy.py` wrapper.
/// Only the built-in kinds are read (no project declaration): this guard only refuses, and an
/// unrecognized test runner still reaches the gate's rule through the classifier.
pub(super) fn runs_tests(command: &str, tool_name: &str) -> bool {
    let shell = classifier::shell_for(tool_name);
    let kinds = crate::config::CommandKinds::default();
    let mut segments = crate::command_reader::segments(command, shell);
    if segments.is_empty() && !command.trim().is_empty() {
        segments.push(command.trim());
    }
    segments.into_iter().any(|segment| {
        kind_of(segment, shell, &kinds) == Kind::Test
            || node_context::heavy_wrapper_inner(segment)
                .is_some_and(|inner| kind_of(inner, shell, &kinds) == Kind::Test)
    })
}

/// The refusal for a `Leaf` run's test line, `None` for any other call. The cheap pure parse goes
/// first; the role is read only once it matched. Not counted toward the denial limit: it is a
/// redirection to the rule, not a probe.
pub(super) async fn leaf_tests_decision(
    state: &AppState,
    payload: &PreToolUsePayload,
    run_id: i64,
) -> Option<Json<Decision>> {
    if !matches!(payload.tool_name.as_str(), "Bash" | "PowerShell") {
        return None;
    }
    let command = payload.tool_input.get("command").and_then(Value::as_str)?;
    if !runs_tests(command, &payload.tool_name) {
        return None;
    }
    let caller = crate::role_policy::Caller {
        agent_id: payload.agent_id.clone(),
        agent_type: payload.agent_type.clone(),
        subagent: payload.subagent,
    };
    let role = crate::role_policy::resolve(&state.pool, &caller, Some(run_id)).await;
    matches!(role, crate::role_policy::Role::Leaf).then(|| {
        Json(Decision {
            decision: "deny".to_owned(),
            reason: LEAF_TESTS_REFUSAL.to_owned(),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lines_are_seen_bare_and_through_the_broker() {
        for line in [
            "cargo test -p nucleos-core --lib foo",
            "cargo t",
            "cargo nextest run -p nucleos-core",
            "cd core && cargo test",
            "python scripts/heavy.py --agent leaf-x -- cargo test -p nucleos-core",
            "python scripts/heavy.py --agent leaf-x cargo test -p nucleos-core",
        ] {
            assert!(runs_tests(line, "Bash"), "{line}");
        }
        for line in [
            "python scripts/heavy.py --agent leaf-x cargo fmt -p nucleos-core",
            "python scripts/heavy.py --agent leaf-x python scripts/check_invariants.py",
            "python scripts/heavy.py --agent leaf-x cargo check -p nucleos-core --tests",
            "git status",
        ] {
            assert!(!runs_tests(line, "Bash"), "{line}");
        }
    }

    /// A running node of `kind` bound to a new in-flight run. It owns a path, because a leaf with no
    /// owned paths resolves as a reviewer.
    async fn seed(state: &AppState, kind: &str) -> i64 {
        let run_id = sqlx::query(
            "INSERT INTO runs (prompt, status, mode, project_id, cwd, created_at)
             VALUES ('x', 'running', 'worktree', 'p', 'C:\\work\\repo', '2026-10-30T00:00:00Z')",
        )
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
        sqlx::query(
            "INSERT INTO work_nodes
               (id, project_id, root_id, depth, kind, title, goal, status, run_id, owned_paths,
                created_at, updated_at)
             VALUES (?, 'p', ?, 1, ?, 't', 'g', 'running', ?, '[\"core/**\"]',
                '2026-10-30T00:00:00Z', '2026-10-30T00:00:00Z')",
        )
        .bind(format!("node-{run_id}"))
        .bind(format!("root-{run_id}"))
        .bind(kind)
        .bind(run_id.to_string())
        .execute(&state.pool)
        .await
        .unwrap();
        run_id
    }

    fn bash(run_id: i64, command: &str) -> PreToolUsePayload {
        PreToolUsePayload {
            run_id,
            tool_name: "Bash".to_owned(),
            tool_input: serde_json::json!({ "command": command }),
            agent_id: None,
            agent_type: None,
            subagent: false,
        }
    }

    #[tokio::test]
    async fn a_leaf_running_tests_is_refused_with_the_s4_rule() {
        let state = crate::channels::testkit::state().await;
        let leaf = seed(&state, "leaf").await;
        for line in [
            "cargo test -p nucleos-core",
            "python scripts/heavy.py --agent leaf-x -- cargo test -p nucleos-core",
        ] {
            let Some(Json(decision)) = leaf_tests_decision(&state, &bash(leaf, line), leaf).await
            else {
                panic!("{line}: a leaf's test line must be refused");
            };
            assert_eq!(decision.decision, "deny", "{line}");
            assert!(decision.reason.contains("red_expected"), "{line}");
            assert!(decision.reason.contains("gate"), "{line}");
        }
        let fmt = "python scripts/heavy.py --agent leaf-x cargo fmt -p nucleos-core";
        assert!(
            leaf_tests_decision(&state, &bash(leaf, fmt), leaf)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn an_orchestrator_running_tests_is_not_touched() {
        let state = crate::channels::testkit::state().await;
        let orchestrator = seed(&state, "orchestrator").await;
        let call = bash(orchestrator, "cargo test -p nucleos-core");
        assert!(
            leaf_tests_decision(&state, &call, orchestrator)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn the_refusal_does_not_count_toward_the_denial_limit() {
        let state = crate::channels::testkit::state().await;
        let leaf = seed(&state, "leaf").await;
        for _ in 0..4 {
            let Json(decision) = pretooluse_decision_from(
                state.clone(),
                Scope::Run(leaf),
                bash(leaf, "cargo test -p nucleos-core"),
                Instant::now(),
            )
            .await;
            assert_eq!(decision.decision, "deny");
            assert!(
                decision.reason.contains("red_expected"),
                "{}",
                decision.reason
            );
        }
        let denials: i64 = sqlx::query_scalar("SELECT denials FROM runs WHERE id = ?")
            .bind(leaf)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(denials, 0);
    }

    /// D8 (AC26): a leaf reads and stops the tasks it started itself, through the whole hook and
    /// not only the classifier: no earlier rule parks or refuses them, and none is counted.
    #[tokio::test]
    async fn a_leaf_reads_and_stops_its_own_tasks() {
        let state = crate::channels::testkit::state().await;
        let leaf = seed(&state, "leaf").await;
        for tool in ["TaskOutput", "BashOutput", "KillShell", "TaskStop"] {
            let payload = PreToolUsePayload {
                run_id: leaf,
                tool_name: tool.to_owned(),
                tool_input: serde_json::json!({ "task_id": "b1", "shell_id": "b1" }),
                agent_id: None,
                agent_type: None,
                subagent: false,
            };
            let Json(decision) =
                pretooluse_decision_from(state.clone(), Scope::Run(leaf), payload, Instant::now())
                    .await;
            assert_eq!(decision.decision, "allow", "{tool}: {}", decision.reason);
        }
        let denials: i64 = sqlx::query_scalar("SELECT denials FROM runs WHERE id = ?")
            .bind(leaf)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(denials, 0);
    }
}
