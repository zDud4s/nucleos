//! A ticket claimed as `(Run, R)` by a tree node binds for the node's later runs, and only for
//! runs of the same tree.

use super::*;
use crate::task_claims::{Holder, HolderKind, NewTask, TaskKind, keys};

/// A ticket whose holder is `(kind, id)`, approved for `SKILL`.
async fn ticket_held_by(state: &AppState, kind: HolderKind, id: &str) -> i64 {
    let new = NewTask {
        key: keys::normalize("topic:skill-fix", Path::new("/repo")).unwrap(),
        kind: TaskKind::Declared,
        title: "fix the skill".to_owned(),
        detail: json!({}),
        guard_paths: vec![SKILL.to_owned()],
        hint_paths: vec![SKILL.to_owned()],
    };
    let holder = Holder {
        kind,
        id: id.to_owned(),
        worktree: r"C:\work\repo".to_owned(),
    };
    let outcome =
        crate::task_claims::store::claim(&state.pool, PROJECT, new, &holder, chrono::Utc::now())
            .await
            .unwrap();
    assert!(outcome.is_won());
    let ticket = sqlx::query_scalar("SELECT MAX(id) FROM task_claims")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    approve_skill(state, ticket).await;
    ticket
}

/// A tree run whose work node declares `SKILL`.
async fn skill_run(state: &AppState) -> i64 {
    let run = seed_tree_branch_run(state, "code", &[SKILL]).await;
    sqlx::query("UPDATE work_nodes SET owned_paths = ? WHERE run_id = ?")
        .bind(serde_json::to_string(&[SKILL]).unwrap())
        .bind(run.to_string())
        .execute(&state.pool)
        .await
        .unwrap();
    run
}

/// The node of `earlier`, relaunched as a new run that is returned.
async fn relaunch(state: &AppState, earlier: i64) -> i64 {
    let later = seed_run(state, "worktree", Some(1_000)).await;
    let node = format!("node-{earlier}");
    for run in [earlier, later] {
        sqlx::query("INSERT OR IGNORE INTO work_node_runs (node_id, run_id) VALUES (?, ?)")
            .bind(&node)
            .bind(run)
            .execute(&state.pool)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE work_nodes SET run_id = ? WHERE id = ?")
        .bind(later.to_string())
        .bind(&node)
        .execute(&state.pool)
        .await
        .unwrap();
    later
}

#[tokio::test]
async fn an_approval_held_by_an_earlier_run_of_the_tree_binds_for_a_later_run() {
    let state = test_state().await;
    let earlier = skill_run(&state).await;
    ticket_held_by(&state, HolderKind::Run, &earlier.to_string()).await;
    let later = relaunch(&state, earlier).await;

    let decision = decide(&state, later, "Write", skill_write(SKILL)).await;
    assert_eq!(decision.decision, "allow", "got {:?}", decision.reason);
}

#[tokio::test]
async fn an_approval_held_by_a_run_of_another_tree_does_not_bind() {
    let state = test_state().await;
    let other = skill_run(&state).await;
    ticket_held_by(&state, HolderKind::Run, &other.to_string()).await;
    let mine = skill_run(&state).await;

    let decision = decide(&state, mine, "Write", skill_write(SKILL)).await;
    assert_eq!(decision.decision, "deny", "got {:?}", decision.reason);
    assert!(
        decision
            .reason
            .contains("no approved ticket bound to this tree")
    );
}

#[tokio::test]
async fn an_approval_held_by_a_session_does_not_bind() {
    let state = test_state().await;
    let run = skill_run(&state).await;
    ticket_held_by(&state, HolderKind::Session, &run.to_string()).await;

    let decision = decide(&state, run, "Write", skill_write(SKILL)).await;
    assert_eq!(decision.decision, "deny", "got {:?}", decision.reason);
    assert!(
        decision
            .reason
            .contains("no approved ticket bound to this tree")
    );
}
