//! What an agent writes to the brain tree (spec "brain em árvore", B1, B1b, B2, B7).

use sqlx::SqlitePool;

use super::*;
use crate::brain_folders::{Visibility, Who, create_folder, set_agent_visible};
use crate::knowledge::Scope;

fn agent() -> Who {
    Who::Agent("run-7".to_string())
}

async fn open_folder(pool: &SqlitePool, parent: Option<i64>, name: &str) -> i64 {
    let id = create_folder(pool, &Who::Owner, parent, name)
        .await
        .unwrap();
    set_agent_visible(pool, &Who::Owner, id, Visibility::On)
        .await
        .unwrap();
    id
}

async fn closed_folder(pool: &SqlitePool, name: &str) -> i64 {
    create_folder(pool, &Who::Owner, None, name).await.unwrap()
}

async fn lesson_row(pool: &SqlitePool, path: &str) -> (i64, String, String, Option<i64>) {
    let id: i64 = path.rsplit_once("~k").unwrap().1.parse().unwrap();
    sqlx::query_as("SELECT id, status, source, folder_id FROM knowledge WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn folder_name(pool: &SqlitePool, id: Option<i64>) -> String {
    sqlx::query_scalar("SELECT name FROM brain_folders WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn reached(pool: &SqlitePool, scope: &Scope) -> (Vec<(i64, String)>, Vec<i64>) {
    let known = crate::knowledge::for_scope(pool, scope).await.unwrap();
    let recalled = crate::brief::recall(pool, scope, "zebra", None)
        .await
        .unwrap();
    (
        known.into_iter().map(|row| (row.id, row.status)).collect(),
        recalled.into_iter().map(|row| row.id).collect(),
    )
}

#[tokio::test]
async fn an_agent_write_is_only_a_proposed_lesson_that_no_reader_returns() {
    let pool = crate::testdb::fresh_pool().await;
    open_folder(&pool, None, "Open").await;
    let scope = Scope::Machine;

    let written = write(&pool, &agent(), "Open", "Zebra rule", "zebra body", None)
        .await
        .unwrap();

    assert_eq!(written.status, "proposed");
    assert!(written.folder_kept);
    assert!(written.path.starts_with("Open/"));
    let (id, status, source, folder) = lesson_row(&pool, &written.path).await;
    assert_eq!((status.as_str(), source.as_str()), ("proposed", "agent"));
    assert_eq!(folder_name(&pool, folder).await, "Open");
    let (known, recalled) = reached(&pool, &scope).await;
    assert!(known.iter().all(|(known_id, _)| *known_id != id));
    assert!(!recalled.contains(&id));
    let notes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM owner_notes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(notes, 0, "an agent never makes a note");
}

#[tokio::test]
async fn an_agent_write_is_an_open_proposal_with_the_folder_the_owner_may_change() {
    let pool = crate::testdb::fresh_pool().await;
    open_folder(&pool, None, "Open").await;

    write(&pool, &agent(), "Open", "A", "b", None)
        .await
        .unwrap();

    let (status, folder, source): (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT status, json_extract(tool_input, '$.proposed_folder'),
                json_extract(tool_input, '$.source') FROM proposals",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status, "pending");
    assert_eq!(folder.as_deref(), Some("Open"));
    assert_eq!(source.as_deref(), Some("agent"));
}

#[tokio::test]
async fn a_body_over_the_limit_is_too_large_and_writes_nothing() {
    let pool = crate::testdb::fresh_pool().await;
    let at_limit = "x".repeat(4000);
    let over = "x".repeat(4001);

    let error = write(&pool, &agent(), "", "T", &over, None)
        .await
        .unwrap_err();
    assert_eq!(error.code(), FolderErrorCode::TooLarge);
    assert!(
        write(&pool, &agent(), "", "T", &at_limit, None)
            .await
            .is_ok()
    );
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM knowledge")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
}

#[tokio::test]
async fn a_folder_the_agent_cannot_see_or_that_is_not_a_lesson_folder_sends_it_to_the_inbox() {
    let pool = crate::testdb::fresh_pool().await;
    // This test writes more lessons than the default queue limit holds.
    sqlx::query("UPDATE autopilot_global SET wip_limit = NULL")
        .execute(&pool)
        .await
        .unwrap();
    closed_folder(&pool, "Closed").await;
    let open = open_folder(&pool, None, "Open").await;
    let note_id: i64 = sqlx::query_scalar(
        "INSERT INTO owner_notes (note_text, origin, state, created_at, updated_at, folder_id)
         VALUES ('n', 'shell', 'active', '2026-12-01', '2026-12-01',
                 (SELECT id FROM brain_folders WHERE kind = 'inbox')) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    crate::brain_folders::move_item(
        &pool,
        &Who::Owner,
        crate::brain_folders::ItemRef {
            kind: crate::brain_folders::ItemKind::Note,
            id: note_id,
        },
        open,
    )
    .await
    .unwrap();
    let note_path = format!("Open/n~n{note_id}");

    for asked in ["Closed", "Nowhere", "Projects", note_path.as_str()] {
        let written = write(&pool, &agent(), asked, "T", "b", None).await.unwrap();
        assert!(!written.folder_kept, "{asked} was kept");
        let (_, _, _, folder) = lesson_row(&pool, &written.path).await;
        assert_eq!(folder_name(&pool, folder).await, "Inbox", "{asked}");
    }
    let no_path = write(&pool, &agent(), "", "T", "b", None).await.unwrap();
    assert!(!no_path.folder_kept);
}

#[tokio::test]
async fn an_agent_write_leaves_an_event_row_with_the_agent_and_is_scrubbed() {
    let pool = crate::testdb::fresh_pool().await;
    open_folder(&pool, None, "Open").await;

    let written = write(
        &pool,
        &agent(),
        "Open",
        "  Key sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAA  ",
        "token sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAA",
        None,
    )
    .await
    .unwrap();

    let (id, ..) = lesson_row(&pool, &written.path).await;
    let (title, body): (String, String) =
        sqlx::query_as("SELECT title, body FROM knowledge WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!title.contains("AAAAAAAA") && !body.contains("AAAAAAAA"));
    let who: Vec<String> = sqlx::query_scalar(
        "SELECT who FROM brain_folder_events WHERE item_kind = 'lesson' AND item_id = ?",
    )
    .bind(id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(!who.is_empty());
    assert!(who.iter().all(|who| who == "agent:run-7"), "{who:?}");
}

#[tokio::test]
async fn an_agent_move_is_for_lessons_in_open_folders_only() {
    let pool = crate::testdb::fresh_pool().await;
    let from = open_folder(&pool, None, "From").await;
    open_folder(&pool, None, "To").await;
    closed_folder(&pool, "Closed").await;
    let lesson_id = approved_lesson(&pool, from, "zebra moves").await;
    let note_id: i64 = sqlx::query_scalar(
        "INSERT INTO owner_notes (note_text, origin, state, created_at, updated_at, folder_id)
         VALUES ('n', 'shell', 'active', '2026-12-01', '2026-12-01',
                 (SELECT id FROM brain_folders WHERE kind = 'inbox')) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let lesson_path = format!("From/zebra-moves~k{lesson_id}");
    let forbidden = FolderErrorCode::Forbidden;

    let note = move_lesson(&pool, &agent(), &format!("x~n{note_id}"), "To").await;
    assert_eq!(note.unwrap_err().code(), forbidden);
    let folder = move_lesson(&pool, &agent(), "From", "To").await;
    assert_eq!(folder.unwrap_err().code(), forbidden);
    let hidden = move_lesson(&pool, &agent(), &lesson_path, "Closed").await;
    assert_eq!(hidden.unwrap_err().code(), forbidden);

    let moved = move_lesson(&pool, &agent(), &lesson_path, "To")
        .await
        .unwrap();
    assert_eq!(moved.path, format!("To/zebra-moves~k{lesson_id}"));
    let who: String = sqlx::query_scalar(
        "SELECT who FROM brain_folder_events WHERE item_id = ? AND kind = 'item_move'
         ORDER BY rowid DESC LIMIT 1",
    )
    .bind(lesson_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(who, "agent:run-7");
}

async fn approved_lesson(pool: &SqlitePool, folder: i64, title: &str) -> i64 {
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO knowledge
           (layer, scope_kind, scope_id, source, kind, title, body, status, created_at, folder_id)
         VALUES ('semantic', 'project', 'p1', 'distiller', 'memory', ?, 'zebra body', 'active',
                 '2026-12-01', (SELECT id FROM brain_folders WHERE kind = 'inbox')) RETURNING id",
    )
    .bind(title)
    .fetch_one(pool)
    .await
    .unwrap();
    crate::brain_folders::move_item(
        pool,
        &Who::Owner,
        crate::brain_folders::ItemRef {
            kind: crate::brain_folders::ItemKind::Lesson,
            id,
        },
        folder,
    )
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn an_agent_move_changes_only_the_folder_and_not_what_reaches_a_prompt() {
    let pool = crate::testdb::fresh_pool().await;
    let from = open_folder(&pool, None, "From").await;
    let to = open_folder(&pool, None, "To").await;
    let id = approved_lesson(&pool, from, "zebra moves").await;
    let scope = Scope::Project("p1".to_string());
    type Row = (
        i64,
        String,
        String,
        Option<String>,
        String,
        String,
        String,
        Option<i64>,
    );
    let rows = |pool: SqlitePool| async move {
        sqlx::query_as::<_, Row>(
            "SELECT id, layer, scope_kind, scope_id, status, title, body, folder_id
               FROM knowledge ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap()
    };

    let before_rows = rows(pool.clone()).await;
    let before = reached(&pool, &scope).await;
    assert!(before.0.iter().any(|(known, _)| *known == id));
    assert!(before.1.contains(&id));

    move_lesson(&pool, &agent(), &format!("From/zebra-moves~k{id}"), "To")
        .await
        .unwrap();

    let after_rows = rows(pool.clone()).await;
    assert_eq!(before_rows.len(), after_rows.len());
    assert_eq!(after_rows[0].7, Some(to));
    assert_eq!(
        (&before_rows[0].1, &before_rows[0].2, &before_rows[0].3),
        (&after_rows[0].1, &after_rows[0].2, &after_rows[0].3)
    );
    assert_eq!(
        (&before_rows[0].4, &before_rows[0].5, &before_rows[0].6),
        (&after_rows[0].4, &after_rows[0].5, &after_rows[0].6)
    );
    assert_eq!(before, reached(&pool, &scope).await);
}

/// Fills the queue the way another source does: the distiller's own proposals.
async fn distiller_proposals(pool: &SqlitePool, project: Option<&str>, count: usize) {
    let provenance = crate::knowledge::Provenance {
        source: Some("distiller"),
        ..Default::default()
    };
    let mut tx = crate::storage::begin_write(pool).await.unwrap();
    for index in 0..count {
        crate::knowledge::propose_in_with(
            &mut tx,
            crate::knowledge::Declaration {
                project_id: project,
                origin_run_id: None,
                kind: crate::knowledge::Kind::Memory,
                title: &format!("distilled {index}"),
                body: "body",
                reasoning: "test",
                supersedes: None,
            },
            &provenance,
        )
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
}

async fn stored(pool: &SqlitePool) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM knowledge), (SELECT COUNT(*) FROM proposals),
                (SELECT COUNT(*) FROM brain_folder_events)",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn assert_queue_full(pool: &SqlitePool, project: Option<&str>) {
    let before = stored(pool).await;
    let error = write(pool, &agent(), "", "T", "b", project)
        .await
        .unwrap_err();
    assert_eq!(error.code(), FolderErrorCode::Forbidden);
    let answer = serde_json::to_value(&error).unwrap();
    let detail = answer["detail"].as_str().unwrap();
    assert!(detail.starts_with("queue_full"), "{detail}");
    assert_eq!(stored(pool).await, before, "a refusal writes nothing");
}

#[tokio::test]
async fn a_full_queue_refuses_an_agent_write_for_that_project_only() {
    let pool = crate::testdb::fresh_pool().await;
    distiller_proposals(&pool, Some("p1"), 3).await;

    assert_queue_full(&pool, Some("p1")).await;
    assert!(
        write(&pool, &agent(), "", "T", "b", Some("p2"))
            .await
            .is_ok()
    );
    assert!(write(&pool, &agent(), "", "T", "b", None).await.is_ok());
}

#[tokio::test]
async fn a_full_queue_of_proposals_with_no_project_refuses_a_write_with_none() {
    let pool = crate::testdb::fresh_pool().await;
    distiller_proposals(&pool, None, 2).await;

    // The third place is free; taking it fills the queue.
    write(&pool, &agent(), "", "T", "b", None).await.unwrap();
    assert_queue_full(&pool, None).await;

    sqlx::query("UPDATE autopilot_global SET wip_limit = NULL")
        .execute(&pool)
        .await
        .unwrap();
    assert!(write(&pool, &agent(), "", "T", "b", None).await.is_ok());
}
