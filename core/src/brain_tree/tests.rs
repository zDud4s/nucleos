//! The boundary of what an agent reads of the brain tree (spec "brain em árvore", sections B1 and
//! 11).

use sqlx::SqlitePool;

use super::*;
use crate::brain_folders::{
    ItemRef, Visibility, Who, create_folder, move_item, set_agent_visible, set_folder_text,
};

async fn folder(pool: &SqlitePool, parent: Option<i64>, name: &str) -> i64 {
    create_folder(pool, &Who::Owner, parent, name)
        .await
        .unwrap()
}

async fn show(pool: &SqlitePool, id: i64, visibility: Visibility) {
    set_agent_visible(pool, &Who::Owner, id, visibility)
        .await
        .unwrap();
}

async fn put(pool: &SqlitePool, kind: ItemKind, id: i64, folder: i64) {
    move_item(pool, &Who::Owner, ItemRef { kind, id }, folder)
        .await
        .unwrap();
}

async fn note(pool: &SqlitePool, folder: i64, text: &str) -> i64 {
    let id = sqlx::query_scalar(
        "INSERT INTO owner_notes (note_text, origin, state, created_at, updated_at, folder_id)
         VALUES (?, 'shell', 'active', '2026-12-01', '2026-12-01',
                 (SELECT id FROM brain_folders WHERE kind = 'inbox')) RETURNING id",
    )
    .bind(text)
    .fetch_one(pool)
    .await
    .unwrap();
    put(pool, ItemKind::Note, id, folder).await;
    id
}

async fn lesson(pool: &SqlitePool, folder: i64, status: &str, title: &str, body: &str) -> i64 {
    let id = sqlx::query_scalar(
        "INSERT INTO knowledge
           (layer, scope_kind, scope_id, source, kind, title, body, status, created_at, folder_id)
         VALUES ('semantic', 'machine', NULL, 'distiller', 'memory', ?, ?, ?, '2026-12-01',
                 (SELECT id FROM brain_folders WHERE kind = 'inbox'))
         RETURNING id",
    )
    .bind(title)
    .bind(body)
    .bind(status)
    .fetch_one(pool)
    .await
    .unwrap();
    put(pool, ItemKind::Lesson, id, folder).await;
    id
}

fn names(listing: &Listing) -> Vec<&str> {
    listing
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect()
}

fn hit_kinds(hits: &Hits) -> Vec<&'static str> {
    hits.hits.iter().map(|hit| hit.kind).collect()
}

#[tokio::test]
async fn a_note_in_a_hidden_folder_is_forbidden_on_ls_read_and_search_and_never_a_hit() {
    let pool = crate::testdb::fresh_pool().await;
    let closed = folder(&pool, None, "Closed").await;
    let id = note(&pool, closed, "zebra crossing").await;
    let path = format!("Closed/zebra-crossing~n{id}");
    let forbidden = FolderErrorCode::Forbidden;

    assert_eq!(
        ls(&pool, "Closed", None).await.unwrap_err().code(),
        forbidden
    );
    assert_eq!(ls(&pool, &path, None).await.unwrap_err().code(), forbidden);
    assert_eq!(read(&pool, "Closed").await.unwrap_err().code(), forbidden);
    assert_eq!(read(&pool, &path).await.unwrap_err().code(), forbidden);
    assert_eq!(
        search(&pool, "zebra", Some("Closed"))
            .await
            .unwrap_err()
            .code(),
        forbidden
    );
    assert!(search(&pool, "zebra", None).await.unwrap().hits.is_empty());
}

#[tokio::test]
async fn visibility_is_inherited_and_cut_at_a_subfolder_set_off() {
    let pool = crate::testdb::fresh_pool().await;
    let open = folder(&pool, None, "Open").await;
    let child = folder(&pool, Some(open), "Child").await;
    let cut = folder(&pool, Some(open), "Cut").await;
    show(&pool, open, Visibility::On).await;
    show(&pool, cut, Visibility::Off).await;
    note(&pool, child, "otter inherited").await;
    let hidden_id = note(&pool, cut, "otter cut off").await;

    let listed = ls(&pool, "Open/Child", None).await.unwrap();
    assert_eq!(names(&listed), ["otter inherited"]);
    let error = read(&pool, &format!("Open/Cut/otter-cut-off~n{hidden_id}"))
        .await
        .unwrap_err();
    assert_eq!(error.code(), FolderErrorCode::Forbidden);

    let hits = search(&pool, "otter", Some("Open")).await.unwrap();
    assert_eq!(hits.hits.len(), 1);
    assert!(hits.hits[0].path.starts_with("Open/Child/"));
}

#[tokio::test]
async fn only_active_lessons_are_listed_read_or_found() {
    let pool = crate::testdb::fresh_pool().await;
    let dir = folder(&pool, None, "Lessons").await;
    lesson(&pool, dir, "active", "heron one", "b").await;
    let proposed = lesson(&pool, dir, "proposed", "heron two", "b").await;

    let listed = ls(&pool, "Lessons", None).await.unwrap();
    assert_eq!(names(&listed), ["heron one"]);
    assert_eq!(search(&pool, "heron", None).await.unwrap().hits.len(), 1);
    let error = read(&pool, &format!("Lessons/heron-two~k{proposed}"))
        .await
        .unwrap_err();
    assert_eq!(error.code(), FolderErrorCode::NotFound);
}

#[tokio::test]
async fn a_search_stays_inside_the_subtree_and_answers_at_most_twenty() {
    let pool = crate::testdb::fresh_pool().await;
    let inside = folder(&pool, None, "Inside").await;
    let outside = folder(&pool, None, "Outside").await;
    show(&pool, inside, Visibility::On).await;
    show(&pool, outside, Visibility::On).await;
    note(&pool, inside, "falcon note").await;
    lesson(&pool, inside, "active", "falcon lesson", "b").await;
    note(&pool, outside, "falcon elsewhere").await;
    lesson(&pool, outside, "active", "falcon far", "b").await;

    let hits = search(&pool, "falcon", Some("Inside")).await.unwrap();
    assert_eq!(hits.hits.len(), 2);
    assert!(hits.hits.iter().all(|hit| hit.path.starts_with("Inside/")));
    let mut kinds = hit_kinds(&hits);
    kinds.sort_unstable();
    assert_eq!(kinds, ["lesson", "note"]);

    for n in 0..MAX_HITS {
        note(&pool, outside, &format!("falcon {n}")).await;
    }
    let all = search(&pool, "falcon", None).await.unwrap();
    assert_eq!(all.hits.len(), MAX_HITS);
}

#[tokio::test]
async fn titles_bodies_digests_snippets_and_folder_texts_are_scrubbed() {
    let pool = crate::testdb::fresh_pool().await;
    let dir = folder(&pool, None, "Keys").await;
    show(&pool, dir, Visibility::On).await;
    set_folder_text(&pool, &Who::Owner, dir, Some("api_key=supersecretvalue123"))
        .await
        .unwrap();
    let id = note(&pool, dir, "walrus api_key=supersecretvalue123").await;
    lesson(
        &pool,
        dir,
        "active",
        "walrus lesson",
        "api_key=supersecretvalue123",
    )
    .await;

    let listed = ls(&pool, "Keys", None).await.unwrap();
    let top = ls(&pool, "", None).await.unwrap();
    let note_read = read(&pool, &listed.entries[0].path).await.unwrap();
    let folder_read = read(&pool, "Keys").await.unwrap();
    let hits = search(&pool, "walrus", None).await.unwrap();

    assert!(listed.entries[0].path.ends_with(&format!("~n{id}")));
    for said in [
        serde_json::to_string(&listed).unwrap(),
        serde_json::to_string(&top).unwrap(),
        serde_json::to_string(&note_read).unwrap(),
        serde_json::to_string(&folder_read).unwrap(),
        serde_json::to_string(&hits).unwrap(),
    ] {
        assert!(!said.contains("supersecretvalue123"), "leaked: {said}");
    }
}

#[tokio::test]
async fn a_listing_pages_by_a_hundred_and_digests_the_first_characters() {
    let pool = crate::testdb::fresh_pool().await;
    let dir = folder(&pool, None, "Many").await;
    show(&pool, dir, Visibility::On).await;
    let long = "a".repeat(DIGEST_CHARS + 40);
    for _ in 0..PAGE_SIZE + 1 {
        note(&pool, dir, &long).await;
    }

    let first = ls(&pool, "Many", None).await.unwrap();
    assert_eq!(first.entries.len(), PAGE_SIZE);
    assert_eq!(
        first.entries[0].digest.as_ref().unwrap().chars().count(),
        DIGEST_CHARS
    );
    let second = ls(&pool, "Many", first.cursor.as_deref()).await.unwrap();
    assert_eq!(second.entries.len(), 1);
    assert_eq!(second.cursor, None);
}

#[tokio::test]
async fn an_old_path_resolves_by_its_id_and_answers_the_canonical_one() {
    let pool = crate::testdb::fresh_pool().await;
    let parent = folder(&pool, None, "Birds").await;
    let dir = folder(&pool, Some(parent), "Waders").await;
    show(&pool, parent, Visibility::On).await;
    let note_id = note(&pool, dir, "Grey Heron!").await;
    let lesson_id = lesson(&pool, dir, "active", "Heron Nest", "b").await;
    let note_path = format!("Birds/Waders/grey-heron~n{note_id}");
    let lesson_path = format!("Birds/Waders/heron-nest~k{lesson_id}");

    let listed = ls(&pool, "Birds/Waders", None).await.unwrap();
    let paths: Vec<&str> = listed.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(paths, [note_path.as_str(), lesson_path.as_str()]);

    for (old, canonical) in [
        (format!("Gone/old-name~n{note_id}"), note_path),
        (format!("Gone/old-name~k{lesson_id}"), lesson_path),
    ] {
        let Reading::Item { path, .. } = read(&pool, &old).await.unwrap() else {
            panic!("an item was read as a folder");
        };
        assert_eq!(path, canonical);
    }
}

#[tokio::test]
async fn a_bad_path_is_refused_by_code() {
    let pool = crate::testdb::fresh_pool().await;
    for path in ["/Inbox", "Inbox/", "a//b"] {
        assert_eq!(
            ls(&pool, path, None).await.unwrap_err().code(),
            FolderErrorCode::InvalidPath
        );
    }
    assert_eq!(
        read(&pool, "Nowhere").await.unwrap_err().code(),
        FolderErrorCode::NotFound
    );
}
