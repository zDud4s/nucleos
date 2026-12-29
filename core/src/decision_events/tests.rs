//! Tests of the decision trigger: detector, store (filters, cursors, retention) and the migration.

use std::time::Duration;

use chrono::Utc;
use sqlx::SqlitePool;

use super::detector::{run_once, spawn_every};
use super::store::{self, Filter};
use super::{ANSWERED, CREATED, kick};
use crate::tree_job::auto_default::{self, DefaultAction};
use crate::tree_job::decisions;
use crate::tree_job::model::{Branch, Manifest};
use crate::tree_job::store::{self as job_store, TreeJob};

const TREE: &str = "tree-1";
const ROOT: &str = "node-root";
const PARKING: &str = "node-parking";
const ASKING: &str = "node-asking";

async fn pool() -> SqlitePool {
    crate::testdb::fresh_pool().await
}

async fn put(pool: &SqlitePool, id: &str, question: &str, status: &str, answer: Option<&str>) {
    sqlx::query(
        "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status)
         VALUES (?, 'tree-1', 'node-1', ?, ?, 'test', ?, ?)",
    )
    .bind(id)
    .bind(question)
    .bind(answer)
    .bind(Utc::now().to_rfc3339())
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
}

async fn set_status(pool: &SqlitePool, id: &str, status: &str, answer: Option<&str>) {
    sqlx::query("UPDATE decisions SET status = ?, answer = ? WHERE id = ?")
        .bind(status)
        .bind(answer)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

async fn all(pool: &SqlitePool) -> Vec<store::Event> {
    store::read_since(pool, 0, 1000, &Filter::default())
        .await
        .unwrap()
        .events
}

#[tokio::test]
async fn migration_creates_the_log_and_the_cursors() {
    let pool = pool().await;
    assert_eq!(store::latest_seq(&pool).await.unwrap(), 0);
    assert_eq!(store::cursor(&pool, "anyone").await.unwrap(), 0);
}

#[tokio::test]
async fn open_decision_emits_created_once() {
    let pool = pool().await;
    put(&pool, "d1", "Which crate?", "open", None).await;
    assert_eq!(run_once(&pool).await.unwrap(), 1);
    assert_eq!(
        run_once(&pool).await.unwrap(),
        0,
        "a second pass is idempotent"
    );
    let events = all(&pool).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event, CREATED);
    assert_eq!(events[0].decision_id, "d1");
    assert_eq!(events[0].tree_id.as_deref(), Some("tree-1"));
    assert_eq!(events[0].question, "Which crate?");
    assert!(!events[0].reopened);
    assert!(events[0].branch.is_none());
}

#[tokio::test]
async fn answer_emits_answered_and_a_bypassing_update_is_still_seen() {
    let pool = pool().await;
    put(&pool, "d1", "Which crate?", "open", None).await;
    run_once(&pool).await.unwrap();
    // A raw UPDATE, not through any writer of `tree_job::decisions`.
    set_status(&pool, "d1", "answered", Some("OWNER: yours")).await;
    run_once(&pool).await.unwrap();
    let events = all(&pool).await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].event, ANSWERED);
    assert!(events[1].owner_bound, "an OWNER answer is owner-bound");
    assert!(events[1].seq > events[0].seq);
}

#[tokio::test]
async fn reopen_emits_created_with_reopened() {
    let pool = pool().await;
    put(&pool, "d1", "Which crate?", "open", None).await;
    run_once(&pool).await.unwrap();
    set_status(&pool, "d1", "answered", Some("core")).await;
    run_once(&pool).await.unwrap();
    set_status(&pool, "d1", "open", None).await;
    run_once(&pool).await.unwrap();
    let events = all(&pool).await;
    let kinds: Vec<_> = events.iter().map(|e| e.event.as_str()).collect();
    assert_eq!(kinds, [CREATED, ANSWERED, CREATED]);
    assert!(events[2].reopened);
    assert!(!events[0].reopened);
}

#[tokio::test]
async fn obsolete_and_unseen_answered_rows_emit_nothing() {
    let pool = pool().await;
    put(&pool, "d1", "Old", "obsolete", None).await;
    put(
        &pool,
        "d2",
        "Answered before ever seen",
        "answered",
        Some("ok"),
    )
    .await;
    assert_eq!(run_once(&pool).await.unwrap(), 0);
    assert!(all(&pool).await.is_empty());
}

#[tokio::test]
async fn owner_bound_and_kind_follow_the_classification() {
    let pool = pool().await;
    put(&pool, "d1", "Plain question", "open", None).await;
    put(&pool, "d2", "Raise the budget for this node", "open", None).await;
    run_once(&pool).await.unwrap();
    let events = all(&pool).await;
    let d1 = events.iter().find(|e| e.decision_id == "d1").unwrap();
    let d2 = events.iter().find(|e| e.decision_id == "d2").unwrap();
    assert_eq!(d1.kind, "ordinary");
    assert!(!d1.owner_bound);
    assert_eq!(d2.kind, "budget_raise");
    assert!(d2.owner_bound);
}

#[tokio::test]
async fn read_since_filters_and_advances_over_dropped_events() {
    let pool = pool().await;
    put(&pool, "d1", "Plain question", "open", None).await;
    put(&pool, "d2", "Raise the budget for this node", "open", None).await;
    run_once(&pool).await.unwrap();
    let owner = Filter {
        owner_only: true,
        ..Filter::default()
    };
    let page = store::read_since(&pool, 0, 10, &owner).await.unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].decision_id, "d2");
    assert_eq!(page.last_seq, store::latest_seq(&pool).await.unwrap());
    let by_kind = Filter {
        kinds: vec!["ordinary".to_owned()],
        ..Filter::default()
    };
    let page = store::read_since(&pool, 0, 10, &by_kind).await.unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].decision_id, "d1");
    let page = store::read_since(&pool, 0, 1, &Filter::default())
        .await
        .unwrap();
    assert_eq!(page.events.len(), 1, "limit is honoured");
}

#[tokio::test]
async fn cursors_are_independent_and_never_go_backwards() {
    let pool = pool().await;
    for n in 0..3 {
        put(&pool, &format!("d{n}"), "Plain question", "open", None).await;
    }
    run_once(&pool).await.unwrap();
    // "failing" handled nothing and never advanced; "working" advanced to the second event.
    store::advance(&pool, "working", 2).await.unwrap();
    store::advance(&pool, "working", 1).await.unwrap();
    assert_eq!(store::cursor(&pool, "working").await.unwrap(), 2);
    assert_eq!(store::cursor(&pool, "failing").await.unwrap(), 0);
    let redo = store::read_since(
        &pool,
        store::cursor(&pool, "failing").await.unwrap(),
        10,
        &Filter::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        redo.events.len(),
        3,
        "the failing subscriber re-reads everything"
    );
    let rest = store::read_since(
        &pool,
        store::cursor(&pool, "working").await.unwrap(),
        10,
        &Filter::default(),
    )
    .await
    .unwrap();
    assert_eq!(rest.events.len(), 1);
}

#[tokio::test]
async fn detector_watermark_follows_the_last_event() {
    let pool = pool().await;
    put(&pool, "d1", "Plain question", "open", None).await;
    run_once(&pool).await.unwrap();
    let last = store::latest_seq(&pool).await.unwrap();
    assert_eq!(
        store::cursor(&pool, store::DETECTOR_CURSOR).await.unwrap(),
        last
    );
}

#[tokio::test]
async fn wait_returns_at_once_with_events_and_times_out_empty() {
    let pool = pool().await;
    let empty = store::wait_for_events(&pool, 0, 10, &Filter::default(), Duration::from_millis(50))
        .await
        .unwrap();
    assert!(empty.events.is_empty());
    put(&pool, "d1", "Plain question", "open", None).await;
    run_once(&pool).await.unwrap();
    let page = store::wait_for_events(&pool, 0, 10, &Filter::default(), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(page.events.len(), 1);
}

#[tokio::test]
async fn wait_wakes_when_the_detector_publishes() {
    let pool = pool().await;
    let waiter = {
        let pool = pool.clone();
        tokio::spawn(async move {
            store::wait_for_events(&pool, 0, 10, &Filter::default(), Duration::from_secs(10)).await
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    put(&pool, "d1", "Plain question", "open", None).await;
    run_once(&pool).await.unwrap();
    let page = waiter.await.unwrap().unwrap();
    assert_eq!(page.events.len(), 1);
}

#[tokio::test]
async fn kick_notify_is_a_permit_that_a_later_waiter_consumes() {
    kick::notify();
    tokio::time::timeout(Duration::from_secs(1), kick::kicked())
        .await
        .expect("a notify before the wait is not lost");
}

async fn aged_event(pool: &SqlitePool, id: &str, event: &str, days: i64) -> i64 {
    let at = Utc::now() - chrono::Duration::days(days);
    sqlx::query(
        "INSERT INTO decision_events
           (event, decision_id, kind, owner_bound, question_head, reopened, created_at)
         VALUES (?, ?, 'ordinary', 0, 'q', 0, ?)",
    )
    .bind(event)
    .bind(id)
    .bind(store::stamp(at))
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid()
}

/// `count` day-old `answered` events `n0..`, the same rows `aged_event` writes, in one statement:
/// one autocommit per row costs tens of seconds at `KEEP_MIN` rows.
async fn aged_events(pool: &SqlitePool, count: i64) {
    let at = store::stamp(Utc::now() - chrono::Duration::days(1));
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i + 1 < ?)
         INSERT INTO decision_events
           (event, decision_id, kind, owner_bound, question_head, reopened, created_at)
         SELECT ?, 'n' || i, 'ordinary', 0, 'q', 0, ? FROM n",
    )
    .bind(count)
    .bind(ANSWERED)
    .bind(at)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn prune_respects_age_and_the_newest_floor() {
    let pool = pool().await;
    aged_event(&pool, "old", ANSWERED, 90).await;
    aged_event(&pool, "recent", ANSWERED, 1).await;
    // Fewer than KEEP_MIN events: nothing goes, however old.
    assert_eq!(store::prune(&pool, Utc::now()).await.unwrap(), 0);
    assert_eq!(all(&pool).await.len(), 2);
}

#[tokio::test]
async fn prune_deletes_old_events_beyond_the_floor_but_not_a_lagging_cursor() {
    let pool = pool().await;
    let first = aged_event(&pool, "old", ANSWERED, 90).await;
    aged_events(&pool, store::KEEP_MIN).await;
    // A subscriber still behind the old event holds it.
    store::advance(&pool, "slow", first - 1).await.unwrap();
    assert_eq!(store::prune(&pool, Utc::now()).await.unwrap(), 0);
    store::advance(&pool, "slow", first + 1).await.unwrap();
    assert_eq!(store::prune(&pool, Utc::now()).await.unwrap(), 1);
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM decision_events")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, store::KEEP_MIN);
}

#[tokio::test]
async fn prune_keeps_the_last_created_of_a_live_decision() {
    let pool = pool().await;
    put(&pool, "live", "Plain question", "open", None).await;
    let seq = aged_event(&pool, "live", CREATED, 90).await;
    aged_events(&pool, store::KEEP_MIN).await;
    store::prune(&pool, Utc::now()).await.unwrap();
    let kept = all(&pool).await.iter().any(|e| e.seq == seq);
    assert!(
        kept,
        "the detector's memory of a live decision survives retention"
    );
    // So the detector does not re-announce it.
    assert_eq!(run_once(&pool).await.unwrap(), 0);
}

#[tokio::test]
async fn truncated_is_reported_when_since_fell_off_the_log() {
    let pool = pool().await;
    for n in 0..3 {
        aged_event(&pool, &format!("d{n}"), ANSWERED, 1).await;
    }
    sqlx::query("DELETE FROM decision_events WHERE seq <= 2")
        .execute(&pool)
        .await
        .unwrap();
    // The log now starts at 3; a reader at 1 lost event 2.
    let lost = store::read_since(&pool, 1, 10, &Filter::default())
        .await
        .unwrap();
    assert!(lost.truncated);
    let fine = store::read_since(&pool, 2, 10, &Filter::default())
        .await
        .unwrap();
    assert!(!fine.truncated);
}

#[tokio::test]
async fn scan_floor_follows_settled_events_and_holds_for_open_decisions() {
    let pool = pool().await;
    put(&pool, "d1", "Plain question", "open", None).await;
    run_once(&pool).await.unwrap();
    // Still open: its created event (seq 1) stays scannable.
    assert_eq!(
        store::cursor(&pool, store::DETECTOR_SCAN_CURSOR)
            .await
            .unwrap(),
        0
    );
    set_status(&pool, "d1", "answered", Some("ok")).await;
    assert_eq!(run_once(&pool).await.unwrap(), 1);
    // The answered event is appended; the next pass settles the floor at the log's end.
    assert_eq!(run_once(&pool).await.unwrap(), 0);
    let latest = store::latest_seq(&pool).await.unwrap();
    assert_eq!(
        store::cursor(&pool, store::DETECTOR_SCAN_CURSOR)
            .await
            .unwrap(),
        latest
    );
    // Nothing is re-announced after the floor moved.
    assert_eq!(run_once(&pool).await.unwrap(), 0);
    assert_eq!(all(&pool).await.len(), 2);
}

#[tokio::test]
async fn incremental_pass_only_reads_events_above_the_floor() {
    let pool = pool().await;
    put(&pool, "old", "Plain question", "open", None).await;
    run_once(&pool).await.unwrap();
    set_status(&pool, "old", "answered", Some("ok")).await;
    run_once(&pool).await.unwrap();
    run_once(&pool).await.unwrap();
    put(&pool, "new", "Another question", "open", None).await;
    let scan = super::detector::scan(&pool).await.unwrap();
    assert_eq!(scan.rows.len(), 1, "only the new decision is a candidate");
    assert!(scan.floor > 0);
    assert_eq!(run_once(&pool).await.unwrap(), 1);
}

#[tokio::test]
async fn the_read_phase_does_not_need_the_write_lock() {
    // Several connections: `pool()` has one, which the held writer would occupy.
    let pool = crate::testdb::fresh_shared_pool().await;
    put(&pool, "d1", "Plain question", "open", None).await;
    // A writer holds the write lock: the read phase still completes.
    let tx = crate::storage::begin_write(&pool).await.unwrap();
    let scanned = tokio::time::timeout(Duration::from_secs(5), super::detector::scan(&pool))
        .await
        .expect("the read phase must not wait for the write lock")
        .unwrap();
    assert_eq!(scanned.rows.len(), 1);
    drop(tx);
    assert_eq!(run_once(&pool).await.unwrap(), 1);
}

#[tokio::test]
async fn a_writer_is_not_blocked_while_the_detector_reads() {
    let pool = crate::testdb::fresh_shared_pool().await;
    for n in 0..20 {
        put(&pool, &format!("d{n}"), "Plain question", "open", None).await;
    }
    // Run the whole pass and a concurrent writer: neither starves the other.
    let writer = async {
        let mut tx = crate::storage::begin_write(&pool).await.unwrap();
        sqlx::query("UPDATE decisions SET answer = 'x' WHERE id = 'd0'")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    };
    let (done, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(run_once(&pool), writer)
    })
    .await
    .expect("no deadlock between the detector and a writer");
    assert_eq!(done.unwrap(), 20);
}

#[tokio::test]
async fn migration_applies_on_a_database_that_already_holds_data() {
    // Everything that ships before 0422, then rows, then the rest of the chain.
    let pool = crate::testdb::pool_migrated_through(421).await;
    let tables: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE name IN
           ('decision_events', 'decision_event_cursors')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(tables, 0, "the starting database predates the log");
    put(&pool, "open", "Which crate?", "open", None).await;
    put(&pool, "answered", "Which file?", "answered", Some("lib.rs")).await;
    put(&pool, "obsolete", "Which test?", "obsolete", None).await;

    crate::testdb::apply_migrations_after(&pool, 421).await;

    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM decisions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 3, "the existing rows survive");
    assert_eq!(run_once(&pool).await.unwrap(), 1);
    let events = all(&pool).await;
    assert_eq!(events[0].decision_id, "open");
    assert_eq!(events[0].event, CREATED);
}

/// A tree job with a root that tops no branch and two building branches, each with its node row.
async fn seed_tree(pool: &SqlitePool) {
    let at = Utc::now().to_rfc3339();
    let nodes = [
        (ROOT, None, 0, "root"),
        (PARKING, Some(ROOT), 1, "orchestrator"),
        (ASKING, Some(ROOT), 1, "orchestrator"),
    ];
    for (id, parent, depth, kind) in nodes {
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, parent_id, depth, kind, title, goal, status,
                                     tree_job_id, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, 'Root', 'goal', 'running', ?, ?, ?)",
        )
        .bind(id)
        .bind(ROOT)
        .bind(parent)
        .bind(depth)
        .bind(kind)
        .bind(TREE)
        .bind(&at)
        .bind(&at)
        .execute(pool)
        .await
        .unwrap();
    }
    let mut manifest = Manifest::new(TREE, "feat/tree", "Ship it", "C:/Projects/nucleos", &[]);
    for (name, node_id) in [("parking", PARKING), ("asking", ASKING)] {
        let mut branch = Branch::new(name, &[format!("core/src/{name}.rs")], "core", None);
        branch.state = "building".to_owned();
        branch.node_id = Some(node_id.to_owned());
        manifest.branches.insert(name.to_owned(), branch);
    }
    let job = TreeJob {
        id: TREE.to_owned(),
        root_node_id: ROOT.to_owned(),
        project_id: None,
        feature_branch: Some("feat/tree".to_owned()),
        goal: "Ship it".to_owned(),
        state: "open".to_owned(),
        manifest,
        contract: None,
        created_at: at.clone(),
        updated_at: at,
    };
    job_store::save(pool, &job).await.unwrap();
}

#[derive(Clone, Copy, Debug)]
enum Writer {
    Park,
    AskPending,
    AskOwnerless,
    AskRoot,
    Exam,
}

const WRITERS: [Writer; 5] = [
    Writer::Park,
    Writer::AskPending,
    Writer::AskOwnerless,
    Writer::AskRoot,
    Writer::Exam,
];

/// What a writer's event must say about the decision it opened.
struct Written {
    id: String,
    tree_id: Option<&'static str>,
    node_id: Option<&'static str>,
    origin: &'static str,
    question: &'static str,
}

/// Opens one decision through the real writer path (needs [`seed_tree`]).
async fn write(pool: &SqlitePool, writer: Writer) -> Written {
    let (id, tree_id, node_id, origin, question) = match writer {
        Writer::Park => {
            let q = "Park: which crate?";
            let d = decisions::park(pool, TREE, PARKING, q).await.unwrap();
            (d.id, Some(TREE), Some(PARKING), "agent", q)
        }
        // Goes through `ask_pending_with_id`.
        Writer::AskPending => {
            let q = "Pending: which file?";
            let d = decisions::ask_pending(pool, TREE, ASKING, q).await.unwrap();
            (d.id, Some(TREE), Some(ASKING), "agent", q)
        }
        Writer::AskOwnerless => {
            let q = "Ownerless: which ticket?";
            let d = decisions::ask_ownerless(pool, "ticket-1", q).await.unwrap();
            (d.id, None, None, "agent", q)
        }
        // The root tops no branch, so this goes through `ask_root`.
        Writer::AskRoot => {
            let q = "Root: which plan?";
            let d = auto_default::park_or_ask_with_default(
                pool,
                TREE,
                ROOT,
                q,
                DefaultAction::RelaunchFreshWithDiagnosis,
                "evidence",
            )
            .await
            .unwrap()
            .expect("the root has no open decision yet");
            (d.id, Some(TREE), Some(ROOT), "agent", q)
        }
        Writer::Exam => {
            let q = "Exam: act on it?";
            let raised = crate::area::exam::raise_owner_decision(pool, q)
                .await
                .unwrap();
            assert!(raised);
            let id: String = sqlx::query_scalar("SELECT id FROM decisions WHERE question = ?")
                .bind(q)
                .fetch_one(pool)
                .await
                .unwrap();
            (id, None, None, "exam", q)
        }
    };
    Written {
        id,
        tree_id,
        node_id,
        origin,
        question,
    }
}

fn assert_payload(event: &store::Event, written: &Written, name: &str, origin: &str) {
    assert_eq!(event.event, name);
    assert_eq!(event.decision_id, written.id);
    assert_eq!(event.tree_id.as_deref(), written.tree_id);
    assert_eq!(event.branch, None);
    assert_eq!(event.node_id.as_deref(), written.node_id);
    assert_eq!(event.kind, "ordinary");
    assert_eq!(event.origin.as_deref(), Some(origin));
    assert_eq!(event.question, written.question);
    assert!(!event.reopened);
    assert!(chrono::DateTime::parse_from_rfc3339(&event.created_at).is_ok());
}

#[tokio::test]
async fn real_writers_and_the_real_answer_path_emit_exactly_their_events() {
    let pool = pool().await;
    seed_tree(&pool).await;
    let mut written = Vec::new();
    for writer in WRITERS {
        written.push(write(&pool, writer).await);
    }
    assert_eq!(run_once(&pool).await.unwrap(), 5);
    let created = all(&pool).await;
    assert_eq!(created.len(), 5);
    for w in &written {
        let event = created.iter().find(|e| e.decision_id == w.id).unwrap();
        assert_payload(event, w, CREATED, w.origin);
        assert!(!event.owner_bound);
    }

    for (n, w) in written.iter().enumerate() {
        let text = if n == 0 { "OWNER: yours" } else { "carry on" };
        decisions::answer(&pool, &w.id, text, "shell")
            .await
            .unwrap();
    }
    assert_eq!(run_once(&pool).await.unwrap(), 5);
    assert_eq!(run_once(&pool).await.unwrap(), 0);
    let events = all(&pool).await;
    assert_eq!(events.len(), 10);
    for (n, w) in written.iter().enumerate() {
        let event = events[5..].iter().find(|e| e.decision_id == w.id).unwrap();
        assert_payload(event, w, ANSWERED, "shell");
        assert_eq!(event.owner_bound, n == 0);
    }
}

/// The one event after `since`, which must show up within `limit`.
async fn next_event(pool: &SqlitePool, since: i64, limit: Duration) -> store::Event {
    let filter = Filter::default();
    let wait = store::wait_for_events(pool, since, 10, &filter, Duration::from_secs(30));
    let mut page = tokio::time::timeout(limit, wait)
        .await
        .expect("the detector must record the event in time")
        .unwrap();
    assert_eq!(page.events.len(), 1);
    page.events.remove(0)
}

#[tokio::test]
async fn every_writer_kicks_the_detector_so_the_event_is_there_within_a_second() {
    let pool = pool().await;
    seed_tree(&pool).await;
    // A sweep that never comes during the test: only a kick can record anything.
    spawn_every(pool.clone(), Duration::from_secs(3600));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let limit = Duration::from_secs(1);
    let mut since = 0;
    let mut first = None;
    for writer in WRITERS {
        let w = write(&pool, writer).await;
        let event = next_event(&pool, since, limit).await;
        assert_eq!(event.decision_id, w.id, "{writer:?}");
        assert_eq!(event.event, CREATED);
        since = event.seq;
        first.get_or_insert(w.id);
    }
    let id = first.unwrap();
    decisions::answer(&pool, &id, "carry on", "shell")
        .await
        .unwrap();
    let event = next_event(&pool, since, limit).await;
    assert_eq!(event.decision_id, id);
    assert_eq!(event.event, ANSWERED);
}

#[tokio::test]
async fn the_sweep_records_a_decision_nobody_kicked_for() {
    let pool = pool().await;
    spawn_every(pool.clone(), Duration::from_millis(100));
    // A raw insert: no writer, no kick.
    put(&pool, "d1", "Plain question", "open", None).await;
    let event = next_event(&pool, 0, Duration::from_secs(5)).await;
    assert_eq!(event.decision_id, "d1");
}
