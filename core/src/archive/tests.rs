//! Archive tests: temp databases only, no pause between batches.

use super::*;
use nucleos_base::storage::TempDb;
use std::time::Duration;

const OLD: &str = "2020-01-01T00:00:00Z";
const NEW: &str = "2999-01-01T00:00:00Z";

fn settings() -> Settings {
    Settings {
        after_days: 30,
        batch_rows: 2,
        max_batches: 50,
        pause: Duration::ZERO,
    }
}

async fn run(db: &TempDb, status: &str, at: &str) -> i64 {
    let id = sqlx::query(
        "INSERT INTO runs (prompt, status, created_at, completed_at) VALUES ('p', ?, ?, ?)",
    )
    .bind(status)
    .bind(at)
    .bind(at)
    .execute(&db.pool)
    .await
    .unwrap()
    .last_insert_rowid();
    sqlx::query(
        "INSERT INTO run_events (run_id, seq, kind, payload, created_at) VALUES (?, 1, 'k', '{}', ?)",
    )
    .bind(id)
    .bind(at)
    .execute(&db.pool)
    .await
    .unwrap();
    id
}

async fn tree(db: &TempDb, id: &str, state: &str, at: &str) {
    sqlx::query(
        "INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, created_at, updated_at) \
         VALUES (?, ?, 'g', ?, '{}', ?, ?)",
    )
    .bind(id)
    .bind(format!("root-{id}"))
    .bind(state)
    .bind(at)
    .bind(at)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tree_journal (tree_job_id, branch, seq, at, kind, author, text) \
         VALUES (?, 'b', 1, ?, 'note', 'a', 't')",
    )
    .bind(id)
    .bind(at)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn count(db: &TempDb, sql_text: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql_text.to_owned()))
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

fn archive_file(db: &TempDb) -> PathBuf {
    db.path().join("test-archive.db")
}

async fn pass(db: &TempDb) -> Report {
    let mut conn = db.pool.acquire().await.unwrap();
    pass_on(&mut conn, &archive_file(db), &settings(), || Some(()))
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn moves_only_eligible_rows() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let db = TempDb::new().await;
        let old = run(&db, "completed", OLD).await;
        let old_failed = run(&db, "failed", OLD).await;
        let recent = run(&db, "completed", NEW).await;
        let running = run(&db, "running", OLD).await;
        tree(&db, "t-old", "finished", OLD).await;
        tree(&db, "t-new", "finished", NEW).await;
        tree(&db, "t-open", "open", OLD).await;

        let report = pass(&db).await;
        assert_eq!((report.runs, report.trees), (2, 1));
        assert_eq!(report.dependent_rows, 3);

        let left: Vec<i64> = sqlx::query_scalar("SELECT id FROM runs ORDER BY id")
            .fetch_all(&db.pool)
            .await
            .unwrap();
        assert_eq!(left, vec![recent, running]);
        assert_eq!(count(&db, "SELECT count(*) FROM tree_jobs").await, 2);
        assert_eq!(count(&db, "SELECT count(*) FROM run_events").await, 2);
        let a = archive_file(&db);
        for id in [old, old_failed] {
            assert!(
                read::fetch(&a, &RUNS, &id.to_string())
                    .await
                    .unwrap()
                    .is_some()
            );
        }
        assert!(
            read::fetch(&a, &RUNS, &recent.to_string())
                .await
                .unwrap()
                .is_none()
        );
        assert!(read::fetch(&a, &TREES, "t-old").await.unwrap().is_some());
        assert!(read::fetch(&a, &TREES, "t-open").await.unwrap().is_none());
        db.close().await;
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn is_idempotent_and_fetch_returns_dependents() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let db = TempDb::new().await;
        let id = run(&db, "completed", OLD).await;
        assert_eq!(pass(&db).await.runs, 1);
        assert_eq!(pass(&db).await, Report::default());
        let record = read::fetch(&archive_file(&db), &RUNS, &id.to_string())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record["runs"]["status"], "completed");
        assert_eq!(record["run_events"].as_array().unwrap().len(), 1);
        assert_eq!(record["run_events"][0]["kind"], "k");
        db.close().await;
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn resumes_after_a_copy_without_delete() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let db = TempDb::new().await;
        let id = run(&db, "completed", OLD).await;
        {
            // A crash between the copy and the delete: the copy exists, the original too.
            let mut conn = db.pool.acquire().await.unwrap();
            sqlx::query("ATTACH DATABASE ?1 AS arch")
                .bind(archive_file(&db).to_string_lossy().into_owned())
                .execute(&mut *conn)
                .await
                .unwrap();
            ensure_archive_tables(&mut conn, &RUNS).await.unwrap();
            let json = format!("[{id}]");
            copy_rows(&mut conn, &RUNS, &["run_events", "runs"], &json)
                .await
                .unwrap();
            sqlx::query("DETACH DATABASE arch")
                .execute(&mut *conn)
                .await
                .unwrap();
        }
        assert_eq!(count(&db, "SELECT count(*) FROM runs").await, 1);
        assert_eq!(pass(&db).await.runs, 1);
        assert_eq!(count(&db, "SELECT count(*) FROM runs").await, 0);
        assert!(
            read::fetch(&archive_file(&db), &RUNS, &id.to_string())
                .await
                .unwrap()
                .is_some()
        );
        db.close().await;
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_copy_blocks_the_delete() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let db = TempDb::new().await;
        let id = run(&db, "completed", OLD).await;
        {
            let mut conn = db.pool.acquire().await.unwrap();
            sqlx::query("ATTACH DATABASE ?1 AS arch")
                .bind(archive_file(&db).to_string_lossy().into_owned())
                .execute(&mut *conn)
                .await
                .unwrap();
            ensure_archive_tables(&mut conn, &RUNS).await.unwrap();
            copy_rows(
                &mut conn,
                &RUNS,
                &["run_events", "runs"],
                &format!("[{id}]"),
            )
            .await
            .unwrap();
            // The archive copy differs from the original.
            sqlx::query("UPDATE arch.runs SET prompt = 'changed'")
                .execute(&mut *conn)
                .await
                .unwrap();
            sqlx::query("DETACH DATABASE arch")
                .execute(&mut *conn)
                .await
                .unwrap();
        }
        let mut conn = db.pool.acquire().await.unwrap();
        let result = pass_on(&mut conn, &archive_file(&db), &settings(), || Some(())).await;
        assert!(result.is_err());
        drop(conn);
        assert_eq!(count(&db, "SELECT count(*) FROM runs").await, 1);
        db.close().await;
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn live_references_keep_rows_in_place() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let db = TempDb::new().await;
        let by_node = run(&db, "completed", OLD).await;
        let by_node_text = run(&db, "completed", OLD).await;
        let by_successor = run(&db, "superseded", OLD).await;
        let free = run(&db, "completed", OLD).await;
        sqlx::query("INSERT INTO work_node_runs (node_id, run_id) VALUES ('n', ?)")
            .bind(by_node)
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id, \
             created_at, updated_at) VALUES ('n2', 'r', 0, 'leaf', 't', 'g', 'running', ?, ?, ?)",
        )
        .bind(by_node_text.to_string())
        .bind(NEW)
        .bind(NEW)
        .execute(&db.pool)
        .await
        .unwrap();
        // A new run names the superseded one as its predecessor.
        sqlx::query("UPDATE runs SET successor_run_id = ? WHERE id = ?")
            .bind(by_successor)
            .bind(free)
            .execute(&db.pool)
            .await
            .unwrap();

        tree(&db, "t-node", "finished", OLD).await;
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, tree_job_id, \
             created_at, updated_at) VALUES ('n3', 'r', 0, 'leaf', 't', 'g', 'running', 't-node', ?, ?)",
        )
        .bind(NEW)
        .bind(NEW)
        .execute(&db.pool)
        .await
        .unwrap();
        tree(&db, "t-dec", "finished", OLD).await;
        sqlx::query(
            "INSERT INTO decisions (id, question, origin, at, status, tree_id) \
             VALUES ('d1', 'q', 'tree', ?, 'open', 't-dec')",
        )
        .bind(NEW)
        .execute(&db.pool)
        .await
        .unwrap();

        let report = pass(&db).await;
        // `free` points at `by_successor`, not the other way round: only `free` is movable
        // and the run it names is still referenced by it until it is gone.
        assert_eq!(report.trees, 0);
        let left: Vec<i64> = sqlx::query_scalar("SELECT id FROM runs ORDER BY id")
            .fetch_all(&db.pool)
            .await
            .unwrap();
        assert!(left.contains(&by_node));
        assert!(left.contains(&by_node_text));
        assert!(left.contains(&by_successor));
        assert_eq!(count(&db, "SELECT count(*) FROM tree_jobs").await, 2);
        assert_eq!(count(&db, "SELECT count(*) FROM tree_journal").await, 2);
        db.close().await;
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_gate_backs_the_pass_off() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let db = TempDb::new().await;
        run(&db, "completed", OLD).await;
        let mut conn = db.pool.acquire().await.unwrap();
        let report = pass_on(&mut conn, &archive_file(&db), &settings(), || None::<()>)
            .await
            .unwrap();
        assert!(report.backed_off);
        assert_eq!(report.runs, 0);
        drop(conn);
        assert_eq!(count(&db, "SELECT count(*) FROM runs").await, 1);
        db.close().await;
    })
    .await
    .unwrap();
}

#[test]
fn run_filter_lists_the_terminal_statuses() {
    for status in crate::execution::runs::TERMINAL_RUN_STATUSES {
        assert!(RUNS.eligible.contains(&format!("'{status}'")), "{status}");
    }
}
