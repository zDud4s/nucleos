//! Folder suggestions (spec sections 8 and 11, F4).

use sqlx::SqlitePool;

use super::suggestions::{Suggestion, accept, dismiss, list, recompute};
use super::tests::{add_note, events, item_folder_path, lesson, note, top};
use super::{
    EVENT_ITEM_MOVE, EVENT_SUGGESTION_DISMISSED, FolderErrorCode, ItemRef, WHO_OWNER, Who,
    create_folder, delete_folder, move_item,
};
use crate::themes::tests_support::{knowledge_row, theme};

async fn join(pool: &SqlitePool, theme_id: i64, item: ItemRef) {
    let kind = match item.kind {
        super::ItemKind::Note => "note",
        super::ItemKind::Lesson => "knowledge",
    };
    crate::themes::tests_support::join(pool, theme_id, kind, item.id).await;
}

/// An embedded lesson in the Inbox.
async fn embedded(pool: &SqlitePool, title: &str) -> ItemRef {
    lesson(knowledge_row(pool, title, "distiller", "active", [1.0, 0.0, 0.0]).await)
}

async fn folder(pool: &SqlitePool, name: &str) -> i64 {
    let projects = top(pool, "Projects").await;
    create_folder(pool, &Who::Owner, Some(projects), name)
        .await
        .unwrap()
}

/// A theme member already filed in `folder_id`.
async fn filed(pool: &SqlitePool, theme_id: i64, title: &str, folder_id: i64) -> ItemRef {
    let item = embedded(pool, title).await;
    move_item(pool, &Who::Owner, item, folder_id).await.unwrap();
    join(pool, theme_id, item).await;
    item
}

/// An embedded Inbox lesson that is a member of the theme.
async fn unfiled(pool: &SqlitePool, theme_id: i64) -> ItemRef {
    let item = embedded(pool, "new").await;
    join(pool, theme_id, item).await;
    item
}

async fn current(pool: &SqlitePool) -> Vec<Suggestion> {
    recompute(pool).await.unwrap();
    list(pool).await.unwrap()
}

#[tokio::test]
async fn two_of_three_suggests_that_folder_with_its_share() {
    let pool = crate::testdb::fresh_pool().await;
    let (a, b) = (folder(&pool, "a").await, folder(&pool, "b").await);
    let t = theme(&pool, "accepted").await;
    filed(&pool, t, "1", a).await;
    filed(&pool, t, "2", a).await;
    filed(&pool, t, "3", b).await;
    let item = unfiled(&pool, t).await;

    let got = current(&pool).await;

    assert_eq!(got.len(), 1);
    assert_eq!(
        (got[0].item_kind.as_str(), got[0].item_id),
        ("lesson", item.id)
    );
    assert_eq!((got[0].folder_id, got[0].theme_id), (a, Some(t)));
    assert!((got[0].score - 2.0 / 3.0).abs() < 1e-9);
}

#[tokio::test]
async fn a_tie_or_a_thin_majority_suggests_nothing() {
    let pool = crate::testdb::fresh_pool().await;
    let (a, b) = (folder(&pool, "a").await, folder(&pool, "b").await);
    let tie = theme(&pool, "accepted").await;
    for (title, to) in [("1", a), ("2", a), ("3", b), ("4", b)] {
        filed(&pool, tie, title, to).await;
    }
    unfiled(&pool, tie).await;
    // One member only is the whole theme, but not two members.
    let single = theme(&pool, "accepted").await;
    filed(&pool, single, "5", a).await;
    unfiled(&pool, single).await;
    // Two of five is below half.
    let thin = theme(&pool, "accepted").await;
    let (c, d, e) = (
        folder(&pool, "c").await,
        folder(&pool, "d").await,
        folder(&pool, "e").await,
    );
    for (title, to) in [("6", a), ("7", a), ("8", c), ("9", d), ("10", e)] {
        filed(&pool, thin, title, to).await;
    }
    unfiled(&pool, thin).await;

    assert!(current(&pool).await.is_empty());
}

#[tokio::test]
async fn across_themes_the_highest_share_wins_and_an_equal_one_suggests_nothing() {
    let pool = crate::testdb::fresh_pool().await;
    let (a, b, c) = (
        folder(&pool, "a").await,
        folder(&pool, "b").await,
        folder(&pool, "c").await,
    );
    let weak = theme(&pool, "accepted").await;
    for (title, to) in [("1", a), ("2", a), ("3", c)] {
        filed(&pool, weak, title, to).await;
    }
    let strong = theme(&pool, "accepted").await;
    filed(&pool, strong, "4", b).await;
    filed(&pool, strong, "5", b).await;
    let item = unfiled(&pool, weak).await;
    join(&pool, strong, item).await;

    let got = current(&pool).await;
    assert_eq!(got.len(), 1);
    assert_eq!((got[0].folder_id, got[0].theme_id), (b, Some(strong)));

    let rival = theme(&pool, "accepted").await;
    filed(&pool, rival, "6", c).await;
    filed(&pool, rival, "7", c).await;
    join(&pool, rival, item).await;
    assert!(current(&pool).await.is_empty());
}

#[tokio::test]
async fn items_without_an_embedding_and_gate_lessons_get_none() {
    let pool = crate::testdb::fresh_pool().await;
    let a = folder(&pool, "a").await;
    let t = theme(&pool, "accepted").await;
    filed(&pool, t, "1", a).await;
    filed(&pool, t, "2", a).await;
    let bare_note = note(add_note(&pool, "no vector").await);
    join(&pool, t, bare_note).await;
    let gate =
        lesson(knowledge_row(&pool, "gate", "consolidator", "active", [1.0, 0.0, 0.0]).await);
    join(&pool, t, gate).await;

    assert!(current(&pool).await.is_empty());
}

#[tokio::test]
async fn accept_moves_the_item_as_the_owner_and_clears_the_suggestion() {
    let pool = crate::testdb::fresh_pool().await;
    let a = folder(&pool, "a").await;
    let t = theme(&pool, "accepted").await;
    filed(&pool, t, "1", a).await;
    filed(&pool, t, "2", a).await;
    let item = unfiled(&pool, t).await;
    recompute(&pool).await.unwrap();

    accept(&pool, item).await.unwrap();

    assert_eq!(item_folder_path(&pool, item).await, "Projects/a");
    let moves = events(&pool, EVENT_ITEM_MOVE).await;
    let last = moves.last().unwrap();
    assert_eq!((last.0, last.2.as_str()), (Some(a), WHO_OWNER));
    assert!(list(&pool).await.unwrap().is_empty());
    let again = accept(&pool, item).await.unwrap_err();
    assert_eq!(again.code, FolderErrorCode::NotFound);
}

#[tokio::test]
async fn a_dismissed_folder_is_not_suggested_again() {
    let pool = crate::testdb::fresh_pool().await;
    let a = folder(&pool, "a").await;
    let t = theme(&pool, "accepted").await;
    filed(&pool, t, "1", a).await;
    filed(&pool, t, "2", a).await;
    let item = unfiled(&pool, t).await;
    recompute(&pool).await.unwrap();

    dismiss(&pool, item).await.unwrap();

    let dismissals = events(&pool, EVENT_SUGGESTION_DISMISSED).await;
    assert_eq!(dismissals.len(), 1);
    assert_eq!(
        (dismissals[0].0, dismissals[0].2.as_str()),
        (Some(a), WHO_OWNER)
    );
    assert!(current(&pool).await.is_empty());
    let again = dismiss(&pool, item).await.unwrap_err();
    assert_eq!(again.code, FolderErrorCode::NotFound);
}

#[tokio::test]
async fn stale_suggestions_are_cleared() {
    let pool = crate::testdb::fresh_pool().await;
    let (a, b) = (folder(&pool, "a").await, folder(&pool, "b").await);
    let gone = theme(&pool, "accepted").await;
    let first = filed(&pool, gone, "1", a).await;
    let second = filed(&pool, gone, "2", a).await;
    let orphaned = unfiled(&pool, gone).await;
    let kept = theme(&pool, "accepted").await;
    filed(&pool, kept, "3", b).await;
    filed(&pool, kept, "4", b).await;
    let moved = unfiled(&pool, kept).await;
    assert_eq!(current(&pool).await.len(), 2);

    // Only an empty folder can be deleted.
    let inbox = top(&pool, "Inbox").await;
    for item in [first, second] {
        move_item(&pool, &Who::Owner, item, inbox).await.unwrap();
    }
    delete_folder(&pool, &Who::Owner, a).await.unwrap();
    move_item(&pool, &Who::Owner, moved, b).await.unwrap();

    // Neither is offered or accepted before the next run, and the run drops both rows.
    assert!(list(&pool).await.unwrap().is_empty());
    assert!(accept(&pool, orphaned).await.is_err());
    recompute(&pool).await.unwrap();
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM brain_folder_suggestions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn accepting_a_theme_suggests_and_moves_nothing() {
    let pool = crate::testdb::fresh_pool().await;
    let a = folder(&pool, "a").await;
    let t = theme(&pool, "proposed").await;
    filed(&pool, t, "1", a).await;
    filed(&pool, t, "2", a).await;
    let item = unfiled(&pool, t).await;
    assert!(current(&pool).await.is_empty());

    crate::themes::accept(&pool, t, None).await.unwrap();

    assert_eq!(list(&pool).await.unwrap().len(), 1);
    assert_eq!(item_folder_path(&pool, item).await, "Inbox");
}
