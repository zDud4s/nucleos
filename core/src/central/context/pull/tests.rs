use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;

use super::*;
use crate::central::context::{entries, file_sync};
use crate::central::ingest::{self, Item, PushReply};
use crate::central::meta_set;
use crate::central::registry::{self, RegistryView};
use crate::central::rules::Rules;
use crate::central::sender::{self, Backoff};
use crate::central::{LINK_KEY, PROTOCOL_VERSION, outbox, payload};

mod lessons;

const REMOTE: &str = "https://h/x/app";
const STAMP: &str = "2026-11-22T10:00:00.000Z";

/// A central reached in-process: pushes go through `ingest::apply`, pages through `page`.
struct Loopback {
    central: SqlitePool,
    machine: String,
    down: AtomicBool,
    pushed: Mutex<Vec<String>>,
}

impl Loopback {
    fn new(central: &SqlitePool, machine: &str) -> Self {
        Self {
            central: central.clone(),
            machine: machine.to_owned(),
            down: AtomicBool::new(false),
            pushed: Mutex::default(),
        }
    }

    fn is_down(&self) -> bool {
        self.down.load(Ordering::SeqCst)
    }
}

fn rules() -> Rules {
    Rules {
        protocol: PROTOCOL_VERSION,
        min_protocol: PROTOCOL_VERSION,
        max_protocol: PROTOCOL_VERSION,
        workflow_bundle: String::new(),
        central_machine_id: "central".into(),
    }
}

#[async_trait]
impl Central for Loopback {
    async fn push(&self, protocol: u32, items: &[Item]) -> Result<PushReply, PushError> {
        if self.is_down() {
            return Err(PushError::Unreachable);
        }
        self.pushed
            .lock()
            .unwrap()
            .extend(items.iter().map(|i| i.kind.clone()));
        match ingest::apply(&self.central, &rules(), &self.machine, protocol, items).await {
            Ok(accepted) => Ok(PushReply {
                accepted,
                refusal: None,
            }),
            Err(_) => Err(PushError::Refused(500)),
        }
    }

    async fn rules(&self) -> Result<Rules, PushError> {
        Err(PushError::Unreachable)
    }

    async fn registry(&self) -> Result<RegistryView, PushError> {
        if self.is_down() {
            return Err(PushError::Unreachable);
        }
        registry::snapshot_now(&self.central)
            .await
            .map_err(|_| PushError::Refused(500))
    }

    async fn context(
        &self,
        project_uid: &str,
        after: i64,
        limit: u32,
    ) -> Result<ContextPage, PushError> {
        if self.is_down() {
            return Err(PushError::Unreachable);
        }
        page(&self.central, project_uid, after, limit)
            .await
            .map_err(|_| PushError::Refused(500))
    }

    async fn move_holder(
        &self,
        _project_uid: &str,
        _to_machine_id: &str,
        _expected_epoch: i64,
    ) -> Result<crate::central::holder::HolderView, crate::central::sender::MoveFailure> {
        Err(crate::central::sender::MoveFailure::Failed(
            PushError::Unreachable,
        ))
    }
}

/// A central with project `app` registered by each of `machines`; returns it and the uid.
async fn central_with(machines: &[&str]) -> (SqlitePool, String) {
    let pool = crate::testdb::fresh_pool().await;
    let mut uid = String::new();
    for machine in machines {
        uid = registry::assign(&pool, "app", Some(REMOTE), machine, STAMP)
            .await
            .unwrap();
    }
    (pool, uid)
}

/// A node that joined `central`: machine id, link, registry copy, project `app` (with `root`).
async fn node(machine: &str, central: &SqlitePool, root: Option<&Path>) -> SqlitePool {
    let pool = crate::testdb::fresh_pool().await;
    meta_set(&pool, crate::machine_id::KEY, machine)
        .await
        .unwrap();
    meta_set(&pool, LINK_KEY, "{}").await.unwrap();
    let view = registry::snapshot_now(central).await.unwrap();
    registry::store_copy(&pool, &view, STAMP).await.unwrap();
    sqlx::query(
        "INSERT INTO autopilot_state (project_id, mode, project_root) VALUES ('app', 'off', ?)",
    )
    .bind(root.map(|r| r.to_string_lossy().into_owned()))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO project_descriptors (project_id, slug, remote, hash) \
         VALUES ('app', 'app', ?, 'h')",
    )
    .bind(REMOTE)
    .execute(&pool)
    .await
    .unwrap();
    pool
}

/// A project folder whose workflow pointer names `state`.
fn project_root(root: &Path, state: &Path) -> std::path::PathBuf {
    let dir = root.join(".nucleos/workflow");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("project.json"),
        serde_json::json!({ "state_dir": state }).to_string(),
    )
    .unwrap();
    root.to_path_buf()
}

async fn central_entry(central: &SqlitePool, uid: &str, id: &str, origin: &str, body: &str) {
    let entry = Entry {
        entry_id: id.to_owned(),
        project_id: "app".into(),
        kind: EntryKind::Memory,
        origin_machine_id: origin.to_owned(),
        topic: "t".into(),
        body: body.to_owned(),
        supersedes: Vec::new(),
        created_at: "2026-11-22T10:00:00.000Z".into(),
    };
    let mut conn = central.acquire().await.unwrap();
    entries::store_on_central_in(&mut conn, uid, &entry)
        .await
        .unwrap();
}

fn version(id: &str, rel: &str, content: &str, origin: &str, parent: Option<&str>) -> FileVersion {
    FileVersion {
        version_id: id.to_owned(),
        project_id: "app".into(),
        rel_path: rel.to_owned(),
        sha256: sha256_hex(content),
        content: content.to_owned(),
        origin_machine_id: origin.to_owned(),
        parent_version_id: parent.map(str::to_owned),
        created_at: "2026-11-22T10:00:00.000Z".into(),
    }
}

async fn central_file(central: &SqlitePool, uid: &str, v: &FileVersion) {
    let mut tx = central.begin().await.unwrap();
    file_sync::append_on_central(&mut tx, uid, v).await.unwrap();
    tx.commit().await.unwrap();
}

async fn pending_file(pool: &SqlitePool, v: &FileVersion) {
    sqlx::query(
        "INSERT INTO context_files (version_id, project_id, rel_path, sha256, content, \
         origin_machine_id, parent_version_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&v.version_id)
    .bind(&v.project_id)
    .bind(&v.rel_path)
    .bind(&v.sha256)
    .bind(&v.content)
    .bind(&v.origin_machine_id)
    .bind(&v.parent_version_id)
    .bind(&v.created_at)
    .execute(pool)
    .await
    .unwrap();
}

async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn cursor(pool: &SqlitePool, uid: &str) -> Option<i64> {
    sqlx::query_scalar("SELECT after_seq FROM context_cursor WHERE project_uid = ?")
        .bind(uid)
        .fetch_optional(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_pull_applies_only_items_after_the_cursor_and_advances_it() {
    let (central, uid) = central_with(&["node-a", "node-b"]).await;
    for id in ["e1", "e2", "e3"] {
        central_entry(&central, &uid, id, "node-a", id).await;
    }
    let b = node("node-b", &central, None).await;
    sqlx::query("INSERT INTO context_cursor (project_uid, after_seq) VALUES (?, 2)")
        .bind(&uid)
        .execute(&b)
        .await
        .unwrap();
    let lb = Loopback::new(&central, "node-b");
    let report = pull_project(&b, &lb, &uid).await.unwrap();
    assert_eq!((report.applied, report.head, report.behind), (1, 3, false));
    let ids: Vec<String> = sqlx::query_scalar("SELECT entry_id FROM context_entries")
        .fetch_all(&b)
        .await
        .unwrap();
    assert_eq!(ids, ["e3"]);
    assert_eq!(cursor(&b, &uid).await, Some(3));

    central_entry(&central, &uid, "e4", "node-a", "e4").await;
    let report = pull_project(&b, &lb, &uid).await.unwrap();
    assert_eq!((report.applied, report.head), (1, 4));
    assert_eq!(cursor(&b, &uid).await, Some(4));
}

#[tokio::test]
async fn a_pulled_entry_is_not_enqueued_again() {
    let (central, uid) = central_with(&["node-a", "node-b"]).await;
    central_entry(&central, &uid, "e1", "node-a", "one").await;
    central_entry(&central, &uid, "e2", "node-a", "two").await;
    let b = node("node-b", &central, None).await;
    let report = pull_project(&b, &Loopback::new(&central, "node-b"), &uid)
        .await
        .unwrap();
    assert_eq!(report.applied, 2);
    assert_eq!(count(&b, "SELECT COUNT(*) FROM context_entries").await, 2);
    assert_eq!(count(&b, "SELECT COUNT(*) FROM outbox").await, 0);
}

#[tokio::test]
async fn own_origin_items_are_skipped_but_the_cursor_still_moves_and_a_pending_file_version_gets_its_central_seq()
 {
    let (central, uid) = central_with(&["node-a", "node-b"]).await;
    central_entry(&central, &uid, "e1", "node-b", "mine").await;
    let v = version("v1", "plans/a.md", "body", "node-b", None);
    central_file(&central, &uid, &v).await;
    let b = node("node-b", &central, None).await;
    pending_file(&b, &v).await;

    let lb = Loopback::new(&central, "node-b");
    pull_project(&b, &lb, &uid).await.unwrap();
    assert_eq!(count(&b, "SELECT COUNT(*) FROM context_entries").await, 0);
    assert_eq!(cursor(&b, &uid).await, Some(2));
    let seq: Option<i64> =
        sqlx::query_scalar("SELECT central_seq FROM context_files WHERE version_id = 'v1'")
            .fetch_one(&b)
            .await
            .unwrap();
    assert_eq!(seq, Some(2));
    assert_eq!(count(&b, "SELECT COUNT(*) FROM context_files").await, 1);
    assert_eq!(count(&b, "SELECT COUNT(*) FROM outbox").await, 0);
}

async fn push_outbox(node: &SqlitePool, central: &SqlitePool, machine: &str) {
    let rows = outbox::next_batch(node, 200).await.unwrap();
    let mut items = Vec::new();
    for row in &rows {
        let payload = payload::build(node, row).await.unwrap().unwrap();
        items.push(Item {
            kind: row.kind.clone(),
            source_id: row.source_id.clone(),
            seq: row.seq,
            payload,
        });
    }
    let acks = ingest::apply(central, &rules(), machine, PROTOCOL_VERSION, &items)
        .await
        .unwrap();
    assert_eq!(acks.len(), items.len());
}

#[tokio::test]
async fn both_nodes_converge_on_the_same_view() {
    let (central, uid) = central_with(&["node-a", "node-b"]).await;
    let a = node("node-a", &central, None).await;
    let b = node("node-b", &central, None).await;
    entries::append(&a, "app", EntryKind::Memory, "ta", "from a", &[])
        .await
        .unwrap();
    entries::append(&b, "app", EntryKind::Memory, "tb", "from b", &[])
        .await
        .unwrap();
    entries::append(&b, "app", EntryKind::Decision, "tb", "chose b", &[])
        .await
        .unwrap();
    push_outbox(&a, &central, "node-a").await;
    push_outbox(&b, &central, "node-b").await;
    pull_project(&a, &Loopback::new(&central, "node-a"), &uid)
        .await
        .unwrap();
    pull_project(&b, &Loopback::new(&central, "node-b"), &uid)
        .await
        .unwrap();

    let header = view::ViewHeader {
        memory: "# memory".into(),
        decisions: "# decisions".into(),
    };
    let on_a = view::render(&a, "app", &header).await.unwrap();
    let on_b = view::render(&b, "app", &header).await.unwrap();
    assert_eq!(on_a, on_b);
    assert!(on_a.memory.contains("from a") && on_a.memory.contains("from b"));
    assert!(on_a.decisions.contains("chose b"));
    assert_eq!(count(&central, "SELECT COUNT(*) FROM context_log").await, 3);
}

#[tokio::test]
async fn the_cursor_survives_a_restart_and_a_replayed_page_changes_nothing() {
    let (central, uid) = central_with(&["node-a", "node-b"]).await;
    for id in ["e1", "e2", "e3"] {
        central_entry(&central, &uid, id, "node-a", id).await;
    }
    let b = node("node-b", &central, None).await;
    let lb = Loopback::new(&central, "node-b");
    pull_project(&b, &lb, &uid).await.unwrap();
    assert_eq!(cursor(&b, &uid).await, Some(3));
    // A restart reads the cursor back from the database: nothing is fetched again.
    let again = pull_project(&b, &lb, &uid).await.unwrap();
    assert_eq!((again.applied, again.head, again.behind), (0, 3, false));

    // The same page delivered again (a lost cursor) changes nothing and the cursor never drops.
    sqlx::query("UPDATE context_cursor SET after_seq = 0")
        .execute(&b)
        .await
        .unwrap();
    let replay = pull_project(&b, &lb, &uid).await.unwrap();
    assert_eq!(replay.applied, 0);
    assert_eq!(count(&b, "SELECT COUNT(*) FROM context_entries").await, 3);
    assert_eq!(cursor(&b, &uid).await, Some(3));
}

#[tokio::test]
async fn a_cursor_ahead_of_the_central_head_is_reset_and_pulls_from_the_start() {
    let (central, uid) = central_with(&["node-a", "node-b"]).await;
    for id in ["e1", "e2"] {
        central_entry(&central, &uid, id, "node-a", id).await;
    }
    let b = node("node-b", &central, None).await;
    // The node followed a central that got further than this restored one.
    sqlx::query("INSERT INTO context_cursor (project_uid, after_seq) VALUES (?, 50)")
        .bind(&uid)
        .execute(&b)
        .await
        .unwrap();
    let lb = Loopback::new(&central, "node-b");
    let report = pull_project(&b, &lb, &uid).await.unwrap();
    assert_eq!((report.applied, report.head, report.behind), (2, 2, false));
    assert_eq!(cursor(&b, &uid).await, Some(2));
    assert_eq!(count(&b, "SELECT COUNT(*) FROM context_entries").await, 2);
}

#[tokio::test]
async fn an_unreachable_central_leaves_cursor_and_data_unchanged() {
    let (central, uid) = central_with(&["node-a", "node-b"]).await;
    central_entry(&central, &uid, "e1", "node-a", "one").await;
    let b = node("node-b", &central, None).await;
    let lb = Loopback::new(&central, "node-b");
    lb.down.store(true, Ordering::SeqCst);
    let result = pull_project(&b, &lb, &uid).await;
    assert!(matches!(result, Err(PushError::Unreachable)));
    assert_eq!(cursor(&b, &uid).await, None);
    assert_eq!(count(&b, "SELECT COUNT(*) FROM context_entries").await, 0);
}

#[tokio::test]
async fn a_page_is_cut_at_the_item_and_byte_limits() {
    let central = crate::testdb::fresh_pool().await;
    let mut conn = central.acquire().await.unwrap();
    for n in 0..205 {
        let payload = serde_json::json!({ "slug": "app" }).to_string();
        crate::central::context::log::log_insert(
            &mut conn,
            "small",
            "context_entry",
            &format!("s{n}"),
            "m",
            &payload,
            0,
        )
        .await
        .unwrap();
    }
    let pad = "x".repeat(500_000);
    for n in 0..3 {
        let payload = serde_json::json!({ "slug": "app", "pad": pad }).to_string();
        crate::central::context::log::log_insert(
            &mut conn,
            "big",
            "context_entry",
            &format!("b{n}"),
            "m",
            &payload,
            0,
        )
        .await
        .unwrap();
    }
    drop(conn);
    let items = page(&central, "small", 0, 500).await.unwrap();
    assert_eq!((items.items.len(), items.head), (200, 205));
    assert_eq!(
        page(&central, "small", 0, 10).await.unwrap().items.len(),
        10
    );
    let tail = page(&central, "small", 200, 500).await.unwrap();
    assert_eq!(tail.items.len(), 5);
    // Two 500 kB payloads fit under 1 MiB, the third does not.
    assert_eq!(page(&central, "big", 0, 200).await.unwrap().items.len(), 2);
}

#[tokio::test]
async fn a_tick_with_nothing_applied_still_runs_view_ensure_and_materialize() {
    let (central, _uid) = central_with(&["node-a"]).await;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let root = project_root(&dir.path().join("proj"), &state);
    let a = node("node-a", &central, Some(&root)).await;
    let lb = Loopback::new(&central, "node-a");
    let mut backoff = Backoff::default();
    sender::tick(&a, &lb, &mut backoff).await.unwrap();

    // Between ticks: a hand edit of the generated file, and a replicated file version.
    let memory = state.join(view::MEMORY_FILE);
    let mut text = std::fs::read_to_string(&memory).unwrap();
    text.push_str("\n- 2026-01-01 [topic] hand edit\n");
    std::fs::write(&memory, text).unwrap();
    let v = version("v9", "plans/a.md", "replicated", "node-z", None);
    let mut conn = a.acquire().await.unwrap();
    files::insert_pulled(&mut conn, &v, 7, false).await.unwrap();
    drop(conn);

    sender::tick(&a, &lb, &mut backoff).await.unwrap();
    let imported = count(
        &a,
        "SELECT COUNT(*) FROM context_entries WHERE body = 'hand edit'",
    )
    .await;
    assert_eq!(imported, 1);
    assert_eq!(
        std::fs::read_to_string(state.join("plans/a.md")).unwrap(),
        "replicated"
    );
}

#[tokio::test]
async fn a_version_pulled_from_the_central_is_not_pushed_back() {
    let (central, uid) = central_with(&["node-a", "node-b"]).await;
    central_file(
        &central,
        &uid,
        &version("v1", "plans/a.md", "from b", "node-b", None),
    )
    .await;
    central_entry(&central, &uid, "e1", "node-b", "from b").await;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let root = project_root(&dir.path().join("proj"), &state);
    let a = node("node-a", &central, Some(&root)).await;
    let lb = Loopback::new(&central, "node-a");
    let mut backoff = Backoff::default();
    for _ in 0..3 {
        sender::tick(&a, &lb, &mut backoff).await.unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(state.join("plans/a.md")).unwrap(),
        "from b"
    );
    let pushed = lb.pushed.lock().unwrap().clone();
    assert!(
        !pushed
            .iter()
            .any(|k| k == "context_file" || k == "context_entry"),
        "{pushed:?}"
    );
    assert_eq!(count(&central, "SELECT COUNT(*) FROM context_log").await, 2);
    assert_eq!(count(&a, "SELECT COUNT(*) FROM context_files").await, 1);
}

#[tokio::test]
async fn a_pending_duplicate_of_the_head_is_settled() {
    let (central, uid) = central_with(&["node-a", "node-b"]).await;
    let head = version("h1", "plans/a.md", "same", "node-b", None);
    central_file(&central, &uid, &head).await;
    let a = node("node-a", &central, None).await;
    // The node wrote the same content and a later edit on top of it; the central called the first
    // a duplicate and logged nothing for it.
    pending_file(&a, &version("p1", "plans/a.md", "same", "node-a", None)).await;
    pending_file(
        &a,
        &version("p2", "plans/a.md", "later", "node-a", Some("p1")),
    )
    .await;

    pull_project(&a, &Loopback::new(&central, "node-a"), &uid)
        .await
        .unwrap();
    let rows: Vec<(String, Option<String>, Option<i64>)> = sqlx::query_as(
        "SELECT version_id, parent_version_id, central_seq FROM context_files \
         ORDER BY version_id",
    )
    .fetch_all(&a)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            ("h1".to_owned(), None, Some(1)),
            ("p2".to_owned(), Some("h1".to_owned()), None),
        ]
    );
}

#[tokio::test]
async fn a_pending_revert_behind_an_unsent_edit_is_not_settled() {
    let (central, uid) = central_with(&["node-a", "node-b"]).await;
    central_file(
        &central,
        &uid,
        &version("h1", "plans/a.md", "A", "node-b", None),
    )
    .await;
    let a = node("node-a", &central, None).await;
    pending_file(&a, &version("p1", "plans/a.md", "B", "node-a", Some("h1"))).await;
    pending_file(&a, &version("p2", "plans/a.md", "A", "node-a", Some("p1"))).await;
    pull_project(&a, &Loopback::new(&central, "node-a"), &uid)
        .await
        .unwrap();
    assert_eq!(count(&a, "SELECT COUNT(*) FROM context_files").await, 3);
}
