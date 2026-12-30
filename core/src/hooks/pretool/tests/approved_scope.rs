//! The owner-approval lift (#483): approval AND declared scope, and a refusal that names the
//! condition that failed.

use super::*;

const FILES: [&str; 5] = [
    SKILL,
    "core/assets/nucleos-dev/.claude/skills/conduct/SKILL.md",
    "nucleos.tests.yaml",
    ".claude/hooks/ask_daemon.py",
    "core/hooks/ask_daemon.py",
];

async fn approve(state: &AppState, ticket: i64, paths: &[&str]) {
    let paths: Vec<String> = paths.iter().map(|path| (*path).to_owned()).collect();
    assert!(
        crate::task_claims::approved_paths::replace(
            &state.pool,
            PROJECT,
            ticket,
            &paths,
            chrono::Utc::now(),
        )
        .await
        .unwrap()
    );
}

/// A tree run whose work node declares `owned`, and a ticket its tree holds.
async fn tree_run(state: &AppState, owned: &[&str]) -> (i64, i64) {
    let run_id = seed_tree_branch_run(state, "code", owned).await;
    sqlx::query("UPDATE work_nodes SET owned_paths = ? WHERE run_id = ?")
        .bind(serde_json::to_string(owned).unwrap())
        .bind(run_id.to_string())
        .execute(&state.pool)
        .await
        .unwrap();
    let ticket = seed_ticket(state, &format!("tree-{run_id}")).await;
    (run_id, ticket)
}

fn assert_condition(decision: &Decision, condition: &str) {
    assert_unapproved(decision);
    assert!(
        decision.reason.contains(condition),
        "got {:?}",
        decision.reason
    );
}

#[tokio::test]
async fn an_approved_path_in_scope_is_allowed() {
    let state = test_state().await;
    let (run_id, ticket) = tree_run(&state, &FILES).await;
    approve(&state, ticket, &FILES).await;

    for file in FILES {
        let decision = decide(&state, run_id, "Write", skill_write(file)).await;
        assert_eq!(decision.decision, "allow", "{file}: {:?}", decision.reason);
    }
}

#[tokio::test]
async fn a_resolver_run_edits_what_was_approved_for_its_governed_conflict() {
    let state = test_state().await;
    // The conflict's approval ticket: held by somebody else, bound only through the ask.
    let ticket = seed_ticket(&state, "somebody-else").await;
    let resolver = seed_run(&state, "worktree", None).await;
    make_resolver(&state, resolver).await;
    // The gate reads the merge it resolves, so the stored request must be a parseable one.
    let branch = |name| crate::execution::vcs::Branch::new(name).unwrap();
    let merge = crate::execution::vcs::Op::Merge {
        source: branch("feature/docs"),
        target: branch("master"),
    };
    sqlx::query("UPDATE vcs_requests SET args = ? WHERE resolution_run_id = ?")
        .bind(serde_json::to_string(&merge).unwrap())
        .bind(resolver)
        .execute(&state.pool)
        .await
        .unwrap();
    approve(&state, ticket, &["nucleos.tests.yaml"]).await;
    let write = || skill_write("nucleos.tests.yaml");

    let decision = decide(&state, resolver, "Write", write()).await;
    assert_eq!(decision.decision, "deny", "got {:?}", decision.reason);
    assert!(
        decision
            .reason
            .contains(node_context::RESOLVER_RUN_CANNOT_WAIT_FOR_APPROVAL),
        "got {:?}",
        decision.reason
    );

    sqlx::query(
        "INSERT INTO vcs_governed_asks (request_id, ticket_id, paths, created_at)
         SELECT id, ?, '[\"nucleos.tests.yaml\"]', created_at
           FROM vcs_requests WHERE resolution_run_id = ?",
    )
    .bind(ticket)
    .bind(resolver)
    .execute(&state.pool)
    .await
    .unwrap();

    let decision = decide(&state, resolver, "Write", write()).await;
    assert_eq!(decision.decision, "allow", "got {:?}", decision.reason);
}

#[tokio::test]
async fn a_refusal_names_the_condition_that_failed() {
    let state = test_state().await;
    let (run_id, ticket) = tree_run(&state, &[".claude/**", "nucleos.tests.yaml"]).await;

    let decision = decide(&state, run_id, "Write", skill_write("nucleos.tests.yaml")).await;
    assert_condition(&decision, "no approved ticket bound to this tree");
    assert!(decision.reason.contains("approve-paths"));
    assert!(decision.reason.contains("`nucleos.tests.yaml`"));

    approve(&state, ticket, &[SKILL]).await;
    let decision = decide(&state, run_id, "Write", skill_write("nucleos.tests.yaml")).await;
    assert_condition(&decision, "the ticket does not list this file");

    let settings = skill_write(".claude/settings.json");
    let decision = decide(&state, run_id, "Write", settings).await;
    assert_condition(&decision, "this file can never be approved");

    sqlx::query("DROP TABLE task_approved_paths")
        .execute(&state.pool)
        .await
        .unwrap();
    let decision = decide(&state, run_id, "Write", skill_write(SKILL)).await;
    assert_condition(&decision, "lookup failed");
}

#[tokio::test]
async fn an_approved_path_outside_the_declared_paths_is_refused() {
    let state = test_state().await;
    let (run_id, ticket) = tree_run(&state, &["src/**"]).await;
    approve(&state, ticket, &[SKILL]).await;

    let decision = decide(&state, run_id, "Write", skill_write(SKILL)).await;
    assert_eq!(decision.decision, "deny", "got {:?}", decision.reason);
    for part in ["outside the node's declared paths", SKILL, "approve-paths"] {
        assert!(decision.reason.contains(part), "got {:?}", decision.reason);
    }
}

#[tokio::test]
async fn memory_decisions_plans_and_specs_stay_refused_even_when_approved() {
    let state = test_state().await;
    let (run_id, ticket) = tree_run(&state, &[]).await;
    let never = [
        ".nucleos/projects/p/memory.md",
        ".nucleos/projects/p/decisions.md",
        ".nucleos/projects/p/plans/x.md",
        ".ai/specs/x.md",
    ];
    // Written past the route, which rejects them: the hook must not trust the stored row.
    approve(&state, ticket, &never).await;

    // These are not self-governing files, so the hook never consults an approval for them: whatever
    // it answers, it must not be the approval that answered.
    for file in never {
        let decision = decide(&state, run_id, "Write", skill_write(file)).await;
        assert!(
            !decision.reason.contains("the owner approved"),
            "{file}: {:?}",
            decision.reason
        );
        assert_eq!(
            classifier::approvable_target(
                &format!("C:/work/repo/{file}"),
                Path::new("C:/work/repo")
            ),
            None,
            "{file}"
        );
    }
}
