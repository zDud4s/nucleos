//! A ticket claimed or reported by a tree's run stays bound to that tree, whoever holds it
//! afterwards, and binds no other tree.

use super::*;
use crate::task_claims::{Closer, Holder, HolderKind, NewTask, Reporter, TaskKind, keys, store};

fn skill_ticket(paths: &[&str]) -> NewTask {
    let paths: Vec<String> = paths.iter().map(|path| (*path).to_owned()).collect();
    NewTask {
        key: keys::normalize("topic:skill-fix", Path::new("/repo")).unwrap(),
        kind: TaskKind::Declared,
        title: "fix the skill".to_owned(),
        detail: json!({}),
        guard_paths: paths.clone(),
        hint_paths: paths,
    }
}

fn holder_of(kind: HolderKind, id: &str) -> Holder {
    Holder {
        kind,
        id: id.to_owned(),
        worktree: r"C:\work\repo".to_owned(),
    }
}

/// A ticket claimed as `(kind, id)`.
async fn claimed_ticket(state: &AppState, kind: HolderKind, id: &str) -> i64 {
    let new = skill_ticket(&[SKILL]);
    let holder = holder_of(kind, id);
    let outcome =
        crate::task_claims::store::claim(&state.pool, PROJECT, new, &holder, chrono::Utc::now())
            .await
            .unwrap();
    assert!(outcome.is_won());
    sqlx::query_scalar("SELECT MAX(id) FROM task_claims")
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

/// A ticket whose holder is `(kind, id)`, approved for `SKILL`.
async fn ticket_held_by(state: &AppState, kind: HolderKind, id: &str) -> i64 {
    let ticket = claimed_ticket(state, kind, id).await;
    approve_skill(state, ticket).await;
    ticket
}

/// A ticket claimed by `run`, given back when it ended, then approved for `SKILL`.
async fn released_then_approved(state: &AppState, run: i64) -> i64 {
    let ticket = claimed_ticket(state, HolderKind::Run, &run.to_string()).await;
    let released = store::release_for_owner(
        &state.pool,
        HolderKind::Run,
        &run.to_string(),
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(released, 1);
    approve_skill(state, ticket).await;
    ticket
}

/// Reports the skill ticket as `run`, without claiming it. No paths: a report that hints none is
/// never closed as covered by a spec tree.
async fn report_as(state: &AppState, run: i64) -> i64 {
    let holder = holder_of(HolderKind::Run, &run.to_string());
    store::report(
        &state.pool,
        PROJECT,
        skill_ticket(&[]),
        &Reporter::Holder(&holder),
        "the skill is wrong",
        &[],
        false,
        None,
        chrono::Utc::now(),
    )
    .await
    .unwrap()
    .task
    .id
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

#[tokio::test]
async fn an_approval_on_a_released_ticket_binds_for_a_later_run_of_the_tree() {
    let state = test_state().await;
    let earlier = skill_run(&state).await;
    released_then_approved(&state, earlier).await;
    let later = relaunch(&state, earlier).await;

    let decision = decide(&state, later, "Write", skill_write(SKILL)).await;
    assert_eq!(decision.decision, "allow", "got {:?}", decision.reason);
}

#[tokio::test]
async fn a_released_ticket_does_not_bind_another_tree() {
    let state = test_state().await;
    let other = skill_run(&state).await;
    released_then_approved(&state, other).await;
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
async fn a_done_ticket_does_not_bind() {
    let state = test_state().await;
    let earlier = skill_run(&state).await;
    let ticket = released_then_approved(&state, earlier).await;
    assert!(
        store::done(
            &state.pool,
            ticket,
            Closer::Reconcile,
            "solved",
            chrono::Utc::now(),
        )
        .await
        .unwrap()
    );
    let later = relaunch(&state, earlier).await;

    let decision = decide(&state, later, "Write", skill_write(SKILL)).await;
    assert_eq!(decision.decision, "deny", "got {:?}", decision.reason);
    assert!(
        decision
            .reason
            .contains("no approved ticket bound to this tree")
    );
}

#[tokio::test]
async fn an_approval_on_a_reported_ticket_binds_for_the_reporting_tree() {
    let state = test_state().await;
    let earlier = skill_run(&state).await;
    let ticket = report_as(&state, earlier).await;
    approve_skill(&state, ticket).await;
    let later = relaunch(&state, earlier).await;

    let decision = decide(&state, later, "Write", skill_write(SKILL)).await;
    assert_eq!(decision.decision, "allow", "got {:?}", decision.reason);
}

#[tokio::test]
async fn reporting_an_approved_ticket_does_not_bind_the_reporting_tree() {
    let state = test_state().await;
    let owner = skill_run(&state).await;
    released_then_approved(&state, owner).await;
    let mine = skill_run(&state).await;
    report_as(&state, mine).await;

    let decision = decide(&state, mine, "Write", skill_write(SKILL)).await;
    assert_eq!(decision.decision, "deny", "got {:?}", decision.reason);
}

/// A ticket of its own: distinct key and title, so no report or claim merges it into another.
fn named_ticket(slug: &str, title: &str) -> NewTask {
    NewTask {
        key: keys::normalize(&format!("topic:{slug}"), Path::new("/repo")).unwrap(),
        title: title.to_owned(),
        ..skill_ticket(&[])
    }
}

async fn report_ticket(state: &AppState, kind: HolderKind, id: &str, new: NewTask) -> i64 {
    let holder = holder_of(kind, id);
    store::report(
        &state.pool,
        PROJECT,
        new,
        &Reporter::Holder(&holder),
        "it is broken",
        &[],
        false,
        None,
        chrono::Utc::now(),
    )
    .await
    .unwrap()
    .task
    .id
}

async fn claim_ticket(state: &AppState, run: i64, new: NewTask) -> i64 {
    let holder = holder_of(HolderKind::Run, &run.to_string());
    let outcome =
        crate::task_claims::store::claim(&state.pool, PROJECT, new, &holder, chrono::Utc::now())
            .await
            .unwrap();
    assert!(outcome.is_won());
    sqlx::query_scalar("SELECT MAX(id) FROM task_claims")
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

async fn assert_unbound(state: &AppState, run: i64) {
    let decision = decide(state, run, "Write", skill_write(SKILL)).await;
    assert_eq!(decision.decision, "deny", "got {:?}", decision.reason);
    assert!(
        decision
            .reason
            .contains("no approved ticket bound to this tree")
    );
}

#[tokio::test]
async fn a_report_does_not_bind_a_ticket_another_tree_is_bound_to() {
    let state = test_state().await;
    let owner = skill_run(&state).await;
    let ticket = claimed_ticket(&state, HolderKind::Run, &owner.to_string()).await;
    store::release_for_owner(
        &state.pool,
        HolderKind::Run,
        &owner.to_string(),
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    let mine = skill_run(&state).await;
    assert_eq!(report_as(&state, mine).await, ticket);
    approve_skill(&state, ticket).await;

    assert_unbound(&state, mine).await;
}

#[tokio::test]
async fn a_report_attaching_to_an_existing_ticket_does_not_bind() {
    let state = test_state().await;
    let ticket = report_ticket(&state, HolderKind::Session, "s1", skill_ticket(&[])).await;
    let mine = skill_run(&state).await;
    assert_eq!(report_as(&state, mine).await, ticket);
    approve_skill(&state, ticket).await;

    assert_unbound(&state, mine).await;
}

#[tokio::test]
async fn an_explicit_release_unbinds_the_tree() {
    let state = test_state().await;
    let earlier = skill_run(&state).await;
    let ticket = claimed_ticket(&state, HolderKind::Run, &earlier.to_string()).await;
    let holder = holder_of(HolderKind::Run, &earlier.to_string());
    assert!(
        store::release_by_holder(&state.pool, ticket, &holder, "not mine", chrono::Utc::now())
            .await
            .unwrap()
    );
    approve_skill(&state, ticket).await;
    let later = relaunch(&state, earlier).await;

    assert_unbound(&state, later).await;
}

#[tokio::test]
async fn the_seed_backfill_binds_creators_and_holders_only() {
    let state = test_state().await;

    let late = skill_run(&state).await;
    let approved = named_ticket("parser-crash", "parser crash on empty input");
    let ticket = report_ticket(&state, HolderKind::Session, "s1", approved.clone()).await;
    approve_skill(&state, ticket).await;
    report_ticket(&state, HolderKind::Run, &late.to_string(), approved).await;

    let holder = skill_run(&state).await;
    let held = claim_ticket(
        &state,
        holder,
        named_ticket("importer-timeout", "importer timeout under load"),
    )
    .await;
    // As after a takeover: no event names the current holder.
    sqlx::query("DELETE FROM task_claim_events WHERE task_id = ?")
        .bind(held)
        .execute(&state.pool)
        .await
        .unwrap();

    let creator = skill_run(&state).await;
    let created = report_ticket(
        &state,
        HolderKind::Run,
        &creator.to_string(),
        named_ticket("exporter-leak", "exporter leaks file handles"),
    )
    .await;

    let quitter = skill_run(&state).await;
    let given_up = claim_ticket(
        &state,
        quitter,
        named_ticket("scheduler-drift", "scheduler drifts after suspend"),
    )
    .await;
    let quitting = holder_of(HolderKind::Run, &quitter.to_string());
    assert!(
        store::release_by_holder(
            &state.pool,
            given_up,
            &quitting,
            "not mine",
            chrono::Utc::now()
        )
        .await
        .unwrap()
    );

    sqlx::query("DELETE FROM task_claim_trees")
        .execute(&state.pool)
        .await
        .unwrap();
    while crate::task_claims::tree_binding::fill_seed_batch(&state.pool)
        .await
        .unwrap()
        > 0
    {}

    let bound: Vec<i64> =
        sqlx::query_scalar("SELECT task_id FROM task_claim_trees ORDER BY task_id")
            .fetch_all(&state.pool)
            .await
            .unwrap();
    assert_eq!(bound, vec![held, created]);
}

#[tokio::test]
async fn a_second_run_of_the_seed_backfill_binds_nothing() {
    let state = test_state().await;
    let holder = skill_run(&state).await;
    claimed_ticket(&state, HolderKind::Run, &holder.to_string()).await;
    sqlx::query("DELETE FROM task_claim_trees")
        .execute(&state.pool)
        .await
        .unwrap();
    let fill = || crate::task_claims::tree_binding::fill_seed_batch(&state.pool);

    assert_eq!(fill().await.unwrap(), 1);
    assert_eq!(fill().await.unwrap(), 0);
}
