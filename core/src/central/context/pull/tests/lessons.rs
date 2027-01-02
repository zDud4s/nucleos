//! Shared lessons end to end: machines that publish, a central that logs, brains that receive.

use super::*;
use crate::central::context::lessons;
use crate::central::role::{self, Role};
use crate::knowledge;

/// A lesson of project `app`, in force; `trial` as given.
async fn learn(pool: &SqlitePool, title: &str, body: &str, trial: bool) -> i64 {
    sqlx::query(
        "INSERT INTO knowledge (layer, scope_kind, scope_id, source, kind, title, body, \
         fingerprint, status, trial, created_at, folder_id) \
         VALUES ('semantic', 'project', 'app', 'distiller', 'memory', ?, ?, ?, 'active', ?, ?, \
         (SELECT id FROM brain_folders WHERE kind = 'inbox'))",
    )
    .bind(title)
    .bind(body)
    .bind(format!("title:{}", title.to_lowercase()))
    .bind(trial)
    .bind(STAMP)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid()
}

/// One round of a node: publish, push, pull.
async fn sync(pool: &SqlitePool, central: &SqlitePool, machine: &str, uid: &str) {
    lessons::publish(pool).await.unwrap();
    push_outbox(pool, central, machine).await;
    let rows = outbox::next_batch(pool, 200).await.unwrap();
    outbox::ack(pool, &rows).await.unwrap();
    pull_project(pool, &Loopback::new(central, machine), uid)
        .await
        .unwrap();
}

/// `(title, status, source)` of every lesson of the project.
async fn brain(pool: &SqlitePool) -> Vec<(String, String, String)> {
    sqlx::query_as(
        "SELECT title, status, source FROM knowledge WHERE scope_kind = 'project' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

fn is(title: &str, status: &str, source: &str) -> (String, String, String) {
    (title.into(), status.into(), source.into())
}

#[tokio::test]
async fn what_one_machine_confirms_reaches_the_brief_of_another_and_a_trial_does_not() {
    let (central, uid) = central_with(&["node-a", "node-b"]).await;
    let a = node("node-a", &central, None).await;
    let b = node("node-b", &central, None).await;
    let id = learn(
        &a,
        "Leases expire",
        "A stolen lease is not a failure.",
        true,
    )
    .await;
    sync(&a, &central, "node-a", &uid).await;
    sync(&b, &central, "node-b", &uid).await;
    assert!(brain(&b).await.is_empty(), "a trial stays home");

    assert!(knowledge::confirm_trial(&a, id).await.unwrap());
    sync(&a, &central, "node-a", &uid).await;
    sync(&b, &central, "node-b", &uid).await;
    assert_eq!(brain(&b).await, [is("Leases expire", "active", "shared")]);

    // What a briefing of the project on B is entitled to read.
    let context = knowledge::Context::for_project(Some("app"));
    let known = knowledge::for_context(&b, &context).await.unwrap();
    assert_eq!(known.len(), 1);
    assert!(knowledge::approved(&known[0]));

    // Nothing echoes, and another round changes nothing.
    sync(&b, &central, "node-b", &uid).await;
    sync(&a, &central, "node-a", &uid).await;
    assert_eq!(count(&central, "SELECT COUNT(*) FROM context_log").await, 1);
    assert_eq!(brain(&a).await.len(), 1);
}

#[tokio::test]
async fn private_and_unsafe_lessons_never_leave() {
    let (central, uid) = central_with(&["node-a"]).await;
    let a = node("node-a", &central, None).await;
    let person = learn(&a, "Prefers short answers", "The owner does.", false).await;
    sqlx::query("UPDATE knowledge SET about = 'owner' WHERE id = ?")
        .bind(person)
        .execute(&a)
        .await
        .unwrap();
    let house = learn(&a, "House rule", "x", false).await;
    sqlx::query("UPDATE knowledge SET scope_kind = 'machine', scope_id = NULL WHERE id = ?")
        .bind(house)
        .execute(&a)
        .await
        .unwrap();
    let episode = learn(&a, "It failed once", "x", false).await;
    sqlx::query("UPDATE knowledge SET layer = 'episodic' WHERE id = ?")
        .bind(episode)
        .execute(&a)
        .await
        .unwrap();
    learn(&a, "Key", "sk-ant-api03-abcdefghijklmnopqrstuvwxyz", false).await;
    learn(&a, "Path", r"Run C:\Users\ana\tool.exe", false).await;
    sync(&a, &central, "node-a", &uid).await;
    assert_eq!(count(&central, "SELECT COUNT(*) FROM context_log").await, 0);
    let reasons: Vec<String> =
        sqlx::query_scalar("SELECT reason FROM context_quarantine ORDER BY item_id")
            .fetch_all(&a)
            .await
            .unwrap();
    assert_eq!(reasons.len(), 2, "{reasons:?}");
    assert!(
        !reasons
            .iter()
            .any(|r| r.contains("sk-ant") || r.contains("ana"))
    );
}

#[tokio::test]
async fn a_withdrawn_lesson_leaves_every_brain_unless_someone_else_stands_behind_it() {
    let (central, uid) = central_with(&["node-a", "node-b", "node-c"]).await;
    let a = node("node-a", &central, None).await;
    let b = node("node-b", &central, None).await;
    let c = node("node-c", &central, None).await;
    let only_a = learn(&a, "Only A", "x", false).await;
    let both = learn(&a, "Both", "x", false).await;
    learn(&b, "Both", "x", false).await;
    sync(&a, &central, "node-a", &uid).await;
    sync(&b, &central, "node-b", &uid).await;
    sync(&c, &central, "node-c", &uid).await;
    assert_eq!(
        brain(&c).await,
        [
            is("Only A", "active", "shared"),
            is("Both", "active", "shared")
        ]
    );
    for id in [only_a, both] {
        assert!(knowledge::revert(&a, id, "wrong").await.unwrap());
    }
    sync(&a, &central, "node-a", &uid).await;
    sync(&b, &central, "node-b", &uid).await;
    sync(&c, &central, "node-c", &uid).await;
    assert_eq!(
        brain(&c).await,
        [
            is("Only A", "expired", "shared"),
            is("Both", "active", "shared")
        ]
    );
    assert!(brain(&b).await.contains(&is("Both", "active", "distiller")));
    // The refusal of A's owner holds against B's copy of the same lesson.
    assert!(!brain(&a).await.contains(&is("Both", "active", "shared")));
}

#[tokio::test]
async fn a_lesson_its_owner_restores_comes_back_to_the_others() {
    let (central, uid) = central_with(&["node-a", "node-b"]).await;
    let a = node("node-a", &central, None).await;
    let b = node("node-b", &central, None).await;
    let id = learn(&a, "T", "x", false).await;
    sync(&a, &central, "node-a", &uid).await;
    sync(&b, &central, "node-b", &uid).await;
    assert!(knowledge::revert(&a, id, "wrong").await.unwrap());
    sync(&a, &central, "node-a", &uid).await;
    sync(&b, &central, "node-b", &uid).await;
    assert_eq!(brain(&b).await, [is("T", "expired", "shared")]);

    assert_eq!(knowledge::restore(&a, id).await.unwrap(), "active");
    sync(&a, &central, "node-a", &uid).await;
    sync(&b, &central, "node-b", &uid).await;
    assert_eq!(
        brain(&b).await,
        [is("T", "expired", "shared"), is("T", "active", "shared")]
    );
}

#[tokio::test]
async fn a_copy_refused_here_stays_refused_and_is_not_withdrawn_for_the_others() {
    let (central, uid) = central_with(&["node-a", "node-b"]).await;
    let a = node("node-a", &central, None).await;
    let b = node("node-b", &central, None).await;
    learn(&a, "T", "x", false).await;
    sync(&a, &central, "node-a", &uid).await;
    sync(&b, &central, "node-b", &uid).await;
    let copy: i64 = sqlx::query_scalar("SELECT id FROM knowledge WHERE source = 'shared'")
        .fetch_one(&b)
        .await
        .unwrap();
    assert!(knowledge::revert(&b, copy, "not for me").await.unwrap());
    sync(&b, &central, "node-b", &uid).await;
    sqlx::query("DELETE FROM context_cursor")
        .execute(&b)
        .await
        .unwrap();
    sync(&b, &central, "node-b", &uid).await;
    sync(&a, &central, "node-a", &uid).await;
    assert_eq!(brain(&b).await, [is("T", "reverted", "shared")]);
    assert_eq!(brain(&a).await, [is("T", "active", "distiller")]);
}

#[tokio::test]
async fn a_confirmed_lesson_replaces_the_local_twin_still_on_trial() {
    let (central, uid) = central_with(&["node-a", "node-b"]).await;
    let a = node("node-a", &central, None).await;
    let b = node("node-b", &central, None).await;
    learn(&a, "T", "x", false).await;
    learn(&b, "T", "y", true).await;
    sync(&a, &central, "node-a", &uid).await;
    sync(&b, &central, "node-b", &uid).await;
    assert_eq!(
        brain(&b).await,
        [
            is("T", "archived", "distiller"),
            is("T", "active", "shared")
        ]
    );
}

#[tokio::test]
async fn a_node_cannot_change_the_share_of_another() {
    let (central, uid) = central_with(&["node-a", "node-b"]).await;
    let a = node("node-a", &central, None).await;
    learn(&a, "T", "x", false).await;
    sync(&a, &central, "node-a", &uid).await;
    let share: String = sqlx::query_scalar("SELECT share_id FROM shared_lessons")
        .fetch_one(&a)
        .await
        .unwrap();
    let mut forged = lessons::payload(&a, &share).await.unwrap().unwrap();
    forged["rev"] = 9.into();
    forged["state"] = "withdrawn".into();
    let item = Item {
        kind: lessons::LESSON_KIND.into(),
        source_id: share,
        seq: 1,
        payload: forged,
    };
    let acks = ingest::apply(&central, &rules(), "node-b", PROTOCOL_VERSION, &[item])
        .await
        .unwrap();
    assert_eq!(acks.len(), 1);
    assert_eq!(count(&central, "SELECT COUNT(*) FROM context_log").await, 1);
}

#[tokio::test]
async fn the_central_shares_its_files_and_lessons_and_receives_the_nodes() {
    let (central, _) = central_with(&[]).await;
    role::set(&central, Role::Central).await.unwrap();
    let own = crate::machine_id::get_or_create(&central).await.unwrap();
    let uid = registry::assign(&central, "app", Some(REMOTE), &own, STAMP)
        .await
        .unwrap();
    registry::assign(&central, "app", Some(REMOTE), "node-a", STAMP)
        .await
        .unwrap();
    let (root, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let project = project_root(root.path(), state.path());
    sqlx::query(
        "INSERT INTO autopilot_state (project_id, mode, project_root) VALUES ('app', 'off', ?)",
    )
    .bind(project.to_string_lossy().into_owned())
    .execute(&central)
    .await
    .unwrap();
    std::fs::create_dir_all(state.path().join("plans")).unwrap();
    std::fs::write(state.path().join("plans/a.md"), "from the central").unwrap();
    learn(&central, "From the central", "x", false).await;
    central_step(&central).await;

    let a = node("node-a", &central, None).await;
    learn(&a, "From a node", "y", false).await;
    sync(&a, &central, "node-a", &uid).await;
    let content: String =
        sqlx::query_scalar("SELECT content FROM context_files WHERE rel_path = 'plans/a.md'")
            .fetch_one(&a)
            .await
            .unwrap();
    assert_eq!(content, "from the central");
    assert!(
        brain(&a)
            .await
            .contains(&is("From the central", "active", "shared"))
    );

    let theirs = version("v9", "plans/b.md", "from a node", "node-a", None);
    central_file(&central, &uid, &theirs).await;
    central_step(&central).await;
    assert_eq!(
        std::fs::read_to_string(state.path().join("plans/b.md")).unwrap(),
        "from a node"
    );
    let expected = [
        is("From the central", "active", "distiller"),
        is("From a node", "active", "shared"),
    ];
    assert_eq!(brain(&central).await, expected);
    central_step(&central).await;
    assert_eq!(brain(&central).await, expected, "a second step is a no-op");
}

#[tokio::test]
async fn a_node_from_an_older_build_reads_the_log_again_once() {
    let (central, uid) = central_with(&["node-a", "node-b"]).await;
    let b = node("node-b", &central, None).await;
    sqlx::query("INSERT INTO context_cursor (project_uid, after_seq) VALUES (?, 7)")
        .bind(&uid)
        .execute(&b)
        .await
        .unwrap();
    lessons::rewind_once(&b).await.unwrap();
    assert_eq!(cursor(&b, &uid).await, None);
    sqlx::query("INSERT INTO context_cursor (project_uid, after_seq) VALUES (?, 7)")
        .bind(&uid)
        .execute(&b)
        .await
        .unwrap();
    lessons::rewind_once(&b).await.unwrap();
    assert_eq!(cursor(&b, &uid).await, Some(7));
}

#[tokio::test]
async fn forgetting_the_project_on_one_machine_takes_nothing_from_the_others() {
    let (central, uid) = central_with(&["node-a", "node-b"]).await;
    let a = node("node-a", &central, None).await;
    let b = node("node-b", &central, None).await;
    learn(&a, "Leases expire", "x", false).await;
    sync(&a, &central, "node-a", &uid).await;
    sync(&b, &central, "node-b", &uid).await;

    sqlx::query(
        "INSERT OR IGNORE INTO autopilot_state (project_id, mode) VALUES ('app', 'shadow')",
    )
    .execute(&a)
    .await
    .unwrap();
    let removed = crate::project_exit::remove(&a, "app", true).await.unwrap();
    assert!(
        matches!(removed, crate::project_exit::Removed::Done { .. }),
        "{removed:?}"
    );
    assert_eq!(count(&a, "SELECT COUNT(*) FROM shared_lessons").await, 0);
    assert!(brain(&a).await.is_empty());

    assert_eq!(lessons::publish(&a).await.unwrap(), 0, "nothing withdrawn");
    sync(&b, &central, "node-b", &uid).await;
    assert_eq!(brain(&b).await, [is("Leases expire", "active", "shared")]);
}
