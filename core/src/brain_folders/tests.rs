use sqlx::SqlitePool;

use super::*;
use crate::testdb::{apply_migration, fresh_pool, pool_migrated_through};

pub(super) const AT: &str = "2026-12-01T10:00:00+00:00";

pub(super) async fn add_note(pool: &SqlitePool, text: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO owner_notes (note_text, origin, state, created_at, updated_at)
         VALUES (?, 'shell', 'active', ?, ?) RETURNING id",
    )
    .bind(text)
    .bind(AT)
    .bind(AT)
    .fetch_one(pool)
    .await
    .unwrap()
}

pub(super) async fn add_lesson(
    pool: &SqlitePool,
    scope_kind: &str,
    scope_id: Option<&str>,
    title: &str,
) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO knowledge (layer, scope_kind, scope_id, source, kind, title, body, status, created_at)
         VALUES ('semantic', ?, ?, 'distiller', 'memory', ?, 'b', 'active', ?) RETURNING id",
    )
    .bind(scope_kind)
    .bind(scope_id)
    .bind(title)
    .bind(AT)
    .fetch_one(pool)
    .await
    .unwrap()
}

pub(super) fn note(id: i64) -> ItemRef {
    ItemRef {
        kind: ItemKind::Note,
        id,
    }
}

pub(super) fn lesson(id: i64) -> ItemRef {
    ItemRef {
        kind: ItemKind::Lesson,
        id,
    }
}

async fn orphans(pool: &SqlitePool) -> i64 {
    let mut conn = pool.acquire().await.unwrap();
    orphan_count(&mut conn).await.unwrap()
}

/// The orphan helper: no item may point at a folder that does not exist after any operation.
pub(super) async fn assert_no_orphans(pool: &SqlitePool) {
    assert_eq!(orphans(pool).await, 0, "an item points at a missing folder");
}

pub(super) async fn path_of(pool: &SqlitePool, folder: i64) -> String {
    let mut conn = pool.acquire().await.unwrap();
    folder_path(&mut conn, folder).await.unwrap()
}

pub(super) async fn item_folder_path(pool: &SqlitePool, item: ItemRef) -> String {
    let mut conn = pool.acquire().await.unwrap();
    let resolved = resolve_item_path(
        &mut conn,
        &format!("x~{}{}", item.kind.path_letter(), item.id),
    )
    .await
    .unwrap();
    folder_path(&mut conn, resolved.folder_id).await.unwrap()
}

async fn folder_count(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM brain_folders")
        .fetch_one(pool)
        .await
        .unwrap()
}

pub(super) async fn events(pool: &SqlitePool, kind: &str) -> Vec<(Option<i64>, String, String)> {
    sqlx::query_as(
        "SELECT folder_id, detail, who FROM brain_folder_events WHERE kind = ? ORDER BY id",
    )
    .bind(kind)
    .fetch_all(pool)
    .await
    .unwrap()
}

pub(super) async fn top(pool: &SqlitePool, name: &str) -> i64 {
    let mut conn = pool.acquire().await.unwrap();
    resolve_folder_path(&mut conn, name).await.unwrap()
}

pub(super) async fn run_backfill(pool: &SqlitePool) {
    for _ in 0..100 {
        if backfill_batch(pool).await.unwrap() == 0 {
            return;
        }
    }
    panic!("the backfill never finished");
}

/// The seed statements of 0398, comment lines dropped.
fn seed_statements() -> Vec<String> {
    let sql = include_str!("../../migrations/0398_brain_folders.sql");
    let body: String = sql
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    body.split(';')
        .map(str::trim)
        .filter(|statement| statement.starts_with("INSERT"))
        .map(str::to_string)
        .collect()
}

#[tokio::test]
async fn migration_seeds_fixed_folders_and_the_fill_files_by_scope_once() {
    let pool = pool_migrated_through(400).await;
    let n1 = add_note(&pool, "remember the milk\nsecond line").await;
    let k_proj = add_lesson(&pool, "project", Some("nucleos"), "Use WAL").await;
    let k_proj2 = add_lesson(&pool, "project", Some("nucleos"), "Pool size").await;
    let k_odd = add_lesson(&pool, "project", Some("a/b"), "Odd id").await;
    let k_machine = add_lesson(&pool, "machine", None, "Disk is slow").await;
    let k_obs = add_lesson(&pool, "observation", Some("x"), "Seen once").await;
    let before: Vec<(i64, String, Option<String>, String)> =
        sqlx::query_as("SELECT id, scope_kind, scope_id, status FROM knowledge ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();

    apply_migration(&pool, 401).await;
    let fixed: Vec<(String, String)> =
        sqlx::query_as("SELECT name, kind FROM brain_folders WHERE parent_id IS NULL ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        fixed,
        vec![
            ("Inbox".to_string(), KIND_INBOX.to_string()),
            ("Projects".to_string(), KIND_ROOT.to_string()),
            ("General".to_string(), KIND_ROOT.to_string()),
        ]
    );
    run_backfill(&pool).await;

    assert_eq!(item_folder_path(&pool, note(n1)).await, "Inbox");
    assert_eq!(
        item_folder_path(&pool, lesson(k_proj)).await,
        "Projects/nucleos"
    );
    assert_eq!(
        item_folder_path(&pool, lesson(k_proj2)).await,
        "Projects/nucleos"
    );
    assert_eq!(item_folder_path(&pool, lesson(k_odd)).await, "Projects/a-b");
    assert_eq!(item_folder_path(&pool, lesson(k_machine)).await, "General");
    assert_eq!(item_folder_path(&pool, lesson(k_obs)).await, "Inbox");
    let unfiled: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM owner_notes WHERE folder_id IS NULL)
              + (SELECT COUNT(*) FROM knowledge WHERE folder_id IS NULL)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(unfiled, 0);

    // Re-applying the seed and the fill creates nothing new.
    let folders = folder_count(&pool).await;
    assert_eq!(folders, 5, "three fixed folders and two project folders");
    let statements = seed_statements();
    assert_eq!(statements.len(), 3);
    for statement in statements {
        // The statements are the migration file's own text, not outside input.
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(&pool)
            .await
            .unwrap();
    }
    run_backfill(&pool).await;
    assert_eq!(backfill_batch(&pool).await.unwrap(), 0);
    assert_eq!(folder_count(&pool).await, folders);

    let after: Vec<(i64, String, Option<String>, String)> =
        sqlx::query_as("SELECT id, scope_kind, scope_id, status FROM knowledge ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(before, after, "the fill never touches scope or status");
    assert_no_orphans(&pool).await;
}

#[test]
fn names_follow_b4() {
    let longest = "a".repeat(60);
    for good in [
        "Design",
        "a",
        "Notas de ação",
        "x.y",
        "..a",
        longest.as_str(),
    ] {
        assert!(validate_name(good).is_ok(), "{good:?} should be valid");
    }
    for bad in [
        "",
        "a/b",
        "a\\b",
        ".",
        "..",
        " lead",
        "trail ",
        "tab\there",
        "nl\n",
    ] {
        assert_eq!(
            validate_name(bad).unwrap_err().code(),
            FolderErrorCode::InvalidName,
            "{bad:?} should be invalid"
        );
    }
    assert_eq!(
        validate_name(&"a".repeat(61)).unwrap_err().code(),
        FolderErrorCode::TooLong
    );
}

#[test]
fn error_serialises_as_code_and_detail() {
    let error = FolderError::new(FolderErrorCode::TooDeep, "deep");
    assert_eq!(
        serde_json::to_value(&error).unwrap(),
        serde_json::json!({ "error": "too_deep", "detail": "deep" })
    );
    assert_eq!(FolderErrorCode::NotEmpty.as_str(), "not_empty");
}

#[test]
fn who_round_trips() {
    for who in [Who::Owner, Who::Theme, Who::Agent("a7".to_string())] {
        assert_eq!(Who::parse(&who.as_db()), Some(who));
    }
    assert_eq!(Who::Agent("a7".to_string()).as_db(), "agent:a7");
    assert_eq!(Who::parse("agent:"), None);
}

#[test]
fn slugs_are_short_ascii() {
    assert_eq!(item_slug("Use WAL mode!"), "use-wal-mode");
    assert_eq!(item_slug("Ação rápida"), "acao-rapida");
    assert_eq!(item_slug("  --  "), "item");
    assert_eq!(item_slug("日本"), "item");
    let long = item_slug(&"word ".repeat(30));
    assert!(
        long.len() <= MAX_SLUG_CHARS && !long.ends_with('-'),
        "{long}"
    );
}

#[tokio::test]
async fn create_rename_and_sibling_names_ignore_case() {
    let pool = fresh_pool().await;
    let owner = Who::Owner;
    let design = create_folder(&pool, &owner, None, "Design").await.unwrap();
    let err = create_folder(&pool, &owner, None, "design")
        .await
        .unwrap_err();
    assert_eq!(err.code(), FolderErrorCode::Exists);
    let err = create_folder(&pool, &owner, None, "inbox")
        .await
        .unwrap_err();
    assert_eq!(err.code(), FolderErrorCode::Exists);
    let err = create_folder(&pool, &owner, Some(9999), "x")
        .await
        .unwrap_err();
    assert_eq!(err.code(), FolderErrorCode::NotFound);
    let err = create_folder(&pool, &owner, None, "a/b").await.unwrap_err();
    assert_eq!(err.code(), FolderErrorCode::InvalidName);

    // The same name is fine under another parent, and under a fixed folder.
    let inner = create_folder(&pool, &owner, Some(design), "Design")
        .await
        .unwrap();
    let projects = top(&pool, "Projects").await;
    create_folder(&pool, &owner, Some(projects), "Design")
        .await
        .unwrap();

    rename_folder(&pool, &owner, design, "DESIGN")
        .await
        .unwrap();
    assert_eq!(path_of(&pool, inner).await, "DESIGN/Design");
    let other = create_folder(&pool, &owner, None, "Other").await.unwrap();
    let err = rename_folder(&pool, &owner, other, "design")
        .await
        .unwrap_err();
    assert_eq!(err.code(), FolderErrorCode::Exists);

    let created = events(&pool, EVENT_CREATE).await;
    assert_eq!(created.len(), 4);
    assert_eq!(created[1].2, "owner");
    let renamed = events(&pool, EVENT_RENAME).await;
    assert_eq!(renamed.len(), 1);
    assert!(renamed[0].1.contains("DESIGN"));
    assert_no_orphans(&pool).await;
}

#[tokio::test]
async fn moves_refuse_cycles() {
    let pool = fresh_pool().await;
    let owner = Who::Owner;
    let a = create_folder(&pool, &owner, None, "A").await.unwrap();
    let b = create_folder(&pool, &owner, Some(a), "B").await.unwrap();
    let c = create_folder(&pool, &owner, Some(b), "C").await.unwrap();
    for target in [a, b, c] {
        let err = move_folder(&pool, &owner, a, Some(target))
            .await
            .unwrap_err();
        assert_eq!(err.code(), FolderErrorCode::Cycle, "into {target}");
    }
    move_folder(&pool, &owner, c, None).await.unwrap();
    move_folder(&pool, &owner, a, Some(c)).await.unwrap();
    assert_eq!(path_of(&pool, b).await, "C/A/B");
    assert_eq!(events(&pool, EVENT_MOVE).await.len(), 2);
    assert_no_orphans(&pool).await;
}

#[tokio::test]
async fn depth_stops_at_eight() {
    let pool = fresh_pool().await;
    let owner = Who::Owner;
    let mut parent = None;
    let mut chain = Vec::new();
    for level in 1..=MAX_DEPTH {
        let id = create_folder(&pool, &owner, parent, &format!("L{level}"))
            .await
            .unwrap();
        chain.push(id);
        parent = Some(id);
    }
    let err = create_folder(&pool, &owner, parent, "L9")
        .await
        .unwrap_err();
    assert_eq!(err.code(), FolderErrorCode::TooDeep);

    // A two-level subtree fits under level 6, not under level 7.
    let x = create_folder(&pool, &owner, None, "X").await.unwrap();
    create_folder(&pool, &owner, Some(x), "Y").await.unwrap();
    let err = move_folder(&pool, &owner, x, Some(chain[6]))
        .await
        .unwrap_err();
    assert_eq!(err.code(), FolderErrorCode::TooDeep);
    move_folder(&pool, &owner, x, Some(chain[5])).await.unwrap();
    assert_no_orphans(&pool).await;
}

#[tokio::test]
async fn fixed_folders_cannot_change_and_full_folders_cannot_go() {
    let pool = fresh_pool().await;
    let owner = Who::Owner;
    for name in ["Inbox", "Projects", "General"] {
        let id = top(&pool, name).await;
        let codes = [
            rename_folder(&pool, &owner, id, "Renamed")
                .await
                .unwrap_err()
                .code(),
            move_folder(&pool, &owner, id, None)
                .await
                .unwrap_err()
                .code(),
            delete_folder(&pool, &owner, id).await.unwrap_err().code(),
        ];
        assert_eq!(codes, [FolderErrorCode::Forbidden; 3], "{name}");
    }

    let a = create_folder(&pool, &owner, None, "A").await.unwrap();
    let b = create_folder(&pool, &owner, Some(a), "B").await.unwrap();
    let err = delete_folder(&pool, &owner, a).await.unwrap_err();
    assert_eq!(err.code(), FolderErrorCode::NotEmpty);
    let k = add_lesson(&pool, "area", Some("x"), "Kept").await;
    move_item(&pool, &owner, lesson(k), b).await.unwrap();
    let err = delete_folder(&pool, &owner, b).await.unwrap_err();
    assert_eq!(err.code(), FolderErrorCode::NotEmpty);
    assert_eq!(
        delete_folder(&pool, &owner, 9999).await.unwrap_err().code(),
        FolderErrorCode::NotFound
    );

    let inbox = top(&pool, "Inbox").await;
    move_item(&pool, &owner, lesson(k), inbox).await.unwrap();
    delete_folder(&pool, &owner, b).await.unwrap();
    delete_folder(&pool, &owner, a).await.unwrap();
    assert_eq!(events(&pool, EVENT_DELETE).await.len(), 2);
    assert_no_orphans(&pool).await;
}

#[tokio::test]
async fn move_contents_moves_everything_in_one_go() {
    let pool = fresh_pool().await;
    let owner = Who::Owner;
    let from = create_folder(&pool, &owner, None, "From").await.unwrap();
    let to = create_folder(&pool, &owner, None, "To").await.unwrap();
    let sub = create_folder(&pool, &owner, Some(from), "Sub")
        .await
        .unwrap();
    let n = add_note(&pool, "a note").await;
    let k = add_lesson(&pool, "area", Some("x"), "A lesson").await;
    move_item(&pool, &owner, note(n), from).await.unwrap();
    move_item(&pool, &owner, lesson(k), from).await.unwrap();

    // An agent may not carry the owner's notes, and nothing moves.
    let agent = Who::Agent("a1".to_string());
    let err = move_contents(&pool, &agent, from, to).await.unwrap_err();
    assert_eq!(err.code(), FolderErrorCode::Forbidden);
    assert_eq!(path_of(&pool, sub).await, "From/Sub");

    // A clash rolls the whole move back.
    let clash = create_folder(&pool, &owner, Some(to), "sub").await.unwrap();
    let err = move_contents(&pool, &owner, from, to).await.unwrap_err();
    assert_eq!(err.code(), FolderErrorCode::Exists);
    assert_eq!(item_folder_path(&pool, note(n)).await, "From");
    delete_folder(&pool, &owner, clash).await.unwrap();

    let moved = move_contents(&pool, &owner, from, to).await.unwrap();
    assert_eq!(
        moved,
        MovedCounts {
            items: 2,
            folders: 1
        }
    );
    assert_eq!(path_of(&pool, sub).await, "To/Sub");
    assert_eq!(item_folder_path(&pool, note(n)).await, "To");
    assert_eq!(item_folder_path(&pool, lesson(k)).await, "To");
    delete_folder(&pool, &owner, from).await.unwrap();

    // Out of the Inbox, the items with no folder move too.
    let loose = add_note(&pool, "loose").await;
    let inbox = top(&pool, "Inbox").await;
    let moved = move_contents(&pool, &owner, inbox, to).await.unwrap();
    assert_eq!(moved.items, 1);
    assert_eq!(item_folder_path(&pool, note(loose)).await, "To");
    assert_no_orphans(&pool).await;
}

#[tokio::test]
async fn moving_an_item_changes_its_folder_only_and_logs_no_note_text() {
    let pool = fresh_pool().await;
    let owner = Who::Owner;
    let secret = "my bank pin is 1234";
    let n = add_note(&pool, secret).await;
    let k = add_lesson(&pool, "project", Some("p1"), "Lesson").await;
    let dest = create_folder(&pool, &owner, None, "Dest").await.unwrap();
    let note_before: (String, String, String, String) =
        sqlx::query_as("SELECT note_text, origin, state, updated_at FROM owner_notes WHERE id = ?")
            .bind(n)
            .fetch_one(&pool)
            .await
            .unwrap();
    let lesson_before: (String, Option<String>, String, String) =
        sqlx::query_as("SELECT scope_kind, scope_id, status, title FROM knowledge WHERE id = ?")
            .bind(k)
            .fetch_one(&pool)
            .await
            .unwrap();

    move_item(&pool, &owner, note(n), dest).await.unwrap();
    move_item(&pool, &Who::Theme, lesson(k), dest)
        .await
        .unwrap();
    // A second move to the same folder writes nothing.
    move_item(&pool, &owner, note(n), dest).await.unwrap();

    let note_after: (String, String, String, String) =
        sqlx::query_as("SELECT note_text, origin, state, updated_at FROM owner_notes WHERE id = ?")
            .bind(n)
            .fetch_one(&pool)
            .await
            .unwrap();
    let lesson_after: (String, Option<String>, String, String) =
        sqlx::query_as("SELECT scope_kind, scope_id, status, title FROM knowledge WHERE id = ?")
            .bind(k)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(note_before, note_after);
    assert_eq!(lesson_before, lesson_after);

    let moves = events(&pool, EVENT_ITEM_MOVE).await;
    assert_eq!(moves.len(), 2);
    assert_eq!(moves[0].0, Some(dest));
    assert_eq!(moves[1].2, "theme");
    let all: Vec<String> =
        sqlx::query_scalar("SELECT COALESCE(detail, '') FROM brain_folder_events")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(all.iter().all(|detail| !detail.contains("bank pin")));

    let err = move_item(&pool, &owner, note(9999), dest)
        .await
        .unwrap_err();
    assert_eq!(err.code(), FolderErrorCode::NotFound);
    let err = move_item(&pool, &owner, note(n), 9999).await.unwrap_err();
    assert_eq!(err.code(), FolderErrorCode::NotFound);
    assert_no_orphans(&pool).await;
}

#[tokio::test]
async fn agents_move_lessons_and_folders_but_never_notes() {
    let pool = fresh_pool().await;
    let agent = Who::Agent("a1".to_string());
    let dest = create_folder(&pool, &agent, None, "Agent made")
        .await
        .unwrap();
    let n = add_note(&pool, "owner's").await;
    let k = add_lesson(&pool, "machine", None, "Lesson").await;
    let err = move_item(&pool, &agent, note(n), dest).await.unwrap_err();
    assert_eq!(err.code(), FolderErrorCode::Forbidden);
    move_item(&pool, &agent, lesson(k), dest).await.unwrap();
    assert_eq!(events(&pool, EVENT_CREATE).await[0].2, "agent:a1");

    // Visibility and text are the owner's.
    let err = set_agent_visible(&pool, &agent, dest, Visibility::On)
        .await
        .unwrap_err();
    assert_eq!(err.code(), FolderErrorCode::Forbidden);
    let err = set_folder_text(&pool, &agent, dest, Some("x"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), FolderErrorCode::Forbidden);
    assert_no_orphans(&pool).await;
}

#[tokio::test]
async fn item_paths_resolve_by_suffix_alone() {
    let pool = fresh_pool().await;
    let owner = Who::Owner;
    let projects = top(&pool, "Projects").await;
    let p = create_folder(&pool, &owner, Some(projects), "nucleos")
        .await
        .unwrap();
    let k1 = add_lesson(&pool, "project", Some("nucleos"), "Use WAL mode").await;
    let k2 = add_lesson(&pool, "project", Some("nucleos"), "Use WAL mode").await;
    let n = add_note(&pool, "Buy milk\nand eggs").await;
    move_item(&pool, &owner, lesson(k1), p).await.unwrap();

    let mut conn = pool.acquire().await.unwrap();
    let path1 = item_path(&mut conn, lesson(k1)).await.unwrap();
    assert_eq!(path1, format!("Projects/nucleos/use-wal-mode~k{k1}"));
    let path2 = item_path(&mut conn, lesson(k2)).await.unwrap();
    assert_eq!(path2, format!("Inbox/use-wal-mode~k{k2}"));
    assert_eq!(
        item_path(&mut conn, note(n)).await.unwrap(),
        format!("Inbox/buy-milk~n{n}")
    );

    // Same slug, different items; a stale folder part still finds the item, with the real path.
    let r1 = resolve_item_path(&mut conn, &path1).await.unwrap();
    let r2 = resolve_item_path(&mut conn, &path2).await.unwrap();
    assert_eq!((r1.id, r2.id), (k1, k2));
    let stale = resolve_item_path(&mut conn, &format!("Old/place/whatever~k{k1}"))
        .await
        .unwrap();
    assert_eq!(stale.path, path1);
    assert_eq!(stale.folder_id, p);
    assert_eq!(stale.kind, ItemKind::Lesson);

    for bad in ["Inbox/no-suffix", "a~x12", "a~k", "a~k12b"] {
        assert_eq!(
            resolve_item_path(&mut conn, bad).await.unwrap_err().code(),
            FolderErrorCode::InvalidPath,
            "{bad}"
        );
    }
    assert_eq!(
        resolve_item_path(&mut conn, "a~n99999")
            .await
            .unwrap_err()
            .code(),
        FolderErrorCode::NotFound
    );
    assert_eq!(
        resolve_folder_path(&mut conn, "projects/NUCLEOS")
            .await
            .unwrap(),
        p
    );
    assert_eq!(
        resolve_folder_path(&mut conn, "Projects/none")
            .await
            .unwrap_err()
            .code(),
        FolderErrorCode::NotFound
    );
}

#[tokio::test]
async fn visibility_inherits_down_until_cut() {
    let pool = fresh_pool().await;
    let owner = Who::Owner;
    let a = create_folder(&pool, &owner, None, "A").await.unwrap();
    let b = create_folder(&pool, &owner, Some(a), "B").await.unwrap();
    let c = create_folder(&pool, &owner, Some(b), "C").await.unwrap();
    let d = create_folder(&pool, &owner, Some(c), "D").await.unwrap();

    let visible = |id: i64| {
        let pool = pool.clone();
        async move {
            let mut conn = pool.acquire().await.unwrap();
            effective_agent_visible(&mut conn, id).await.unwrap()
        }
    };
    assert!(!visible(d).await, "hidden until the owner opens something");
    set_agent_visible(&pool, &owner, a, Visibility::On)
        .await
        .unwrap();
    assert!(visible(a).await && visible(b).await && visible(d).await);
    set_agent_visible(&pool, &owner, c, Visibility::Off)
        .await
        .unwrap();
    assert!(visible(b).await);
    assert!(!visible(c).await && !visible(d).await);
    set_agent_visible(&pool, &owner, d, Visibility::On)
        .await
        .unwrap();
    assert!(visible(d).await);

    let tree = list_tree(&pool).await.unwrap();
    for node in &tree.folders {
        assert_eq!(node.agent_visible, visible(node.id).await, "{}", node.path);
    }
    assert_eq!(events(&pool, EVENT_VISIBILITY).await.len(), 3);
}

#[tokio::test]
async fn folder_text_is_capped_and_never_logged() {
    let pool = fresh_pool().await;
    let owner = Who::Owner;
    let a = create_folder(&pool, &owner, None, "A").await.unwrap();
    set_folder_text(&pool, &owner, a, Some("private context"))
        .await
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(
        folder_text(&mut conn, a).await.unwrap().as_deref(),
        Some("private context")
    );
    drop(conn);
    let err = set_folder_text(&pool, &owner, a, Some(&"x".repeat(MAX_TEXT_CHARS + 1)))
        .await
        .unwrap_err();
    assert_eq!(err.code(), FolderErrorCode::TooLong);
    set_folder_text(&pool, &owner, a, None).await.unwrap();
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(folder_text(&mut conn, a).await.unwrap(), None);
    drop(conn);
    let texts = events(&pool, EVENT_TEXT).await;
    assert_eq!(texts.len(), 2);
    assert!(
        texts
            .iter()
            .all(|(_, detail, _)| !detail.contains("private"))
    );
}

#[tokio::test]
async fn the_tree_lists_counts_items_and_unfiled() {
    let pool = fresh_pool().await;
    let owner = Who::Owner;
    let a = create_folder(&pool, &owner, None, "A").await.unwrap();
    create_folder(&pool, &owner, Some(a), "Sub").await.unwrap();
    let inbox = top(&pool, "Inbox").await;
    let n1 = add_note(&pool, "Title line\nbody").await;
    let n2 = add_note(&pool, "in inbox").await;
    let k = add_lesson(&pool, "area", Some("x"), "Lesson").await;
    move_item(&pool, &owner, note(n1), a).await.unwrap();
    move_item(&pool, &owner, note(n2), inbox).await.unwrap();

    let tree = list_tree(&pool).await.unwrap();
    assert_eq!(tree.inbox_id, inbox);
    assert_eq!(tree.unfiled, 2, "one in the Inbox, one with no folder");
    let node_a = tree.folders.iter().find(|node| node.id == a).unwrap();
    assert_eq!((node_a.items, node_a.folders), (1, 1));
    assert_eq!(node_a.path, "A");
    let item = tree.items.iter().find(|item| item.id == n1).unwrap();
    assert_eq!(
        (item.kind, item.title.as_str(), item.folder_id),
        (ItemKind::Note, "Title line", a)
    );
    let loose = tree
        .items
        .iter()
        .find(|item| item.kind == ItemKind::Lesson && item.id == k)
        .unwrap();
    assert_eq!(loose.folder_id, inbox, "NULL reads as the Inbox");
}

#[tokio::test]
async fn defaults_pick_a_place_by_scope() {
    let pool = fresh_pool().await;
    let mut tx = crate::storage::begin_write(&pool).await.unwrap();
    let p1 = default_for(&mut tx, "project", Some("nucleos"))
        .await
        .unwrap();
    let again = default_for(&mut tx, "project", Some("NucleOS"))
        .await
        .unwrap();
    let general = default_for(&mut tx, "machine", None).await.unwrap();
    let other = default_for(&mut tx, "team", Some("t")).await.unwrap();
    let bare = default_for(&mut tx, "project", None).await.unwrap();
    let for_note = default_for_note(&mut tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(p1, again, "one folder per project, found ignoring case");
    assert_eq!(path_of(&pool, p1).await, "Projects/nucleos");
    assert_eq!(path_of(&pool, general).await, "General");
    let inbox = top(&pool, "Inbox").await;
    assert_eq!((other, bare, for_note), (inbox, inbox, inbox));
}

#[test]
fn project_folder_names_are_valid() {
    use super::backfill::project_folder_name;
    for (scope, name) in [
        ("nucleos", "nucleos"),
        ("a/b\\c", "a-b-c"),
        ("  x  ", "x"),
        ("", "project"),
        ("..", "project"),
    ] {
        assert_eq!(project_folder_name(scope), name);
        assert!(validate_name(&project_folder_name(scope)).is_ok());
    }
    let long = project_folder_name(&"p".repeat(100));
    assert_eq!(long.chars().count(), MAX_NAME_CHARS);
}
