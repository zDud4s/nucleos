use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;

use super::*;
use crate::central::PROTOCOL_VERSION;
use crate::central::clone::tests::bare_remote;
use crate::central::context::entries::{self, Entry, EntryKind};
use crate::central::context::file_sync;
use crate::central::context::files::{FileVersion, sha256_hex};
use crate::central::context::pull::{ContextPage, page};
use crate::central::ingest::{Item, PushReply};
use crate::central::meta_set;
use crate::central::registry::RegistryView;
use crate::central::rules::Rules;

const STAMP: &str = "2026-11-22T10:00:00.000Z";
const OTHER_REMOTE: &str = "https://example.com/other/app";

/// A central reached in-process, with a call log and the switches a test flips.
struct Fake {
    central: SqlitePool,
    calls: Mutex<Vec<String>>,
    down: AtomicBool,
    unbound: AtomicBool,
    fail_context: AtomicBool,
    race: AtomicBool,
    watch: Option<PathBuf>,
}

impl Fake {
    fn new(central: &SqlitePool) -> Self {
        Self {
            central: central.clone(),
            calls: Mutex::default(),
            down: AtomicBool::new(false),
            unbound: AtomicBool::new(false),
            fail_context: AtomicBool::new(false),
            race: AtomicBool::new(false),
            watch: None,
        }
    }

    fn watching(mut self, dir: &Path) -> Self {
        self.watch = Some(dir.to_path_buf());
        self
    }

    fn log(&self, text: impl Into<String>) {
        self.calls.lock().unwrap().push(text.into());
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn count(&self, prefix: &str) -> usize {
        self.calls()
            .iter()
            .filter(|call| call.starts_with(prefix))
            .count()
    }

    fn refuse(&self) -> Option<PushError> {
        if self.unbound.load(Ordering::SeqCst) {
            return Some(PushError::Refused(403));
        }
        self.down
            .load(Ordering::SeqCst)
            .then_some(PushError::Unreachable)
    }
}

#[async_trait]
impl Central for Fake {
    async fn push(&self, _protocol: u32, _items: &[Item]) -> Result<PushReply, PushError> {
        Err(PushError::Unreachable)
    }

    async fn rules(&self) -> Result<Rules, PushError> {
        Ok(Rules {
            protocol: PROTOCOL_VERSION,
            min_protocol: PROTOCOL_VERSION,
            max_protocol: PROTOCOL_VERSION,
            workflow_bundle: String::new(),
            central_machine_id: "central".into(),
        })
    }

    async fn registry(&self) -> Result<RegistryView, PushError> {
        self.log("registry");
        if let Some(error) = self.refuse() {
            return Err(error);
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
        let here = self.watch.as_ref().is_some_and(|dir| dir.exists());
        self.log(format!("context dir={here}"));
        if let Some(error) = self.refuse() {
            return Err(error);
        }
        if self.fail_context.load(Ordering::SeqCst) {
            return Err(PushError::Unreachable);
        }
        page(&self.central, project_uid, after, limit)
            .await
            .map_err(|_| PushError::Refused(500))
    }

    async fn move_holder(
        &self,
        project_uid: &str,
        to_machine_id: &str,
        expected_epoch: i64,
    ) -> Result<HolderView, MoveFailure> {
        self.log("move");
        if let Some(error) = self.refuse() {
            return Err(MoveFailure::Failed(error));
        }
        if self.race.load(Ordering::SeqCst) {
            sqlx::query(
                "UPDATE project_holders SET machine_id = 'node-c', epoch = epoch + 1 \
                 WHERE project_uid = ?",
            )
            .bind(project_uid)
            .execute(&self.central)
            .await
            .unwrap();
        }
        let moved: Option<(String, i64)> = sqlx::query_as(
            "UPDATE project_holders SET machine_id = ?, epoch = epoch + 1 \
             WHERE project_uid = ? AND epoch = ? RETURNING machine_id, epoch",
        )
        .bind(to_machine_id)
        .bind(project_uid)
        .bind(expected_epoch)
        .fetch_optional(&self.central)
        .await
        .unwrap();
        match moved {
            Some((machine_id, epoch)) => Ok(HolderView { machine_id, epoch }),
            None => Err(MoveFailure::Stale(
                holder::central_holder(&self.central, project_uid)
                    .await
                    .unwrap()
                    .unwrap(),
            )),
        }
    }
}

/// A temporary machine: state root, home, and room for projects and remotes.
struct Ctx {
    temp: tempfile::TempDir,
    machine: PathBuf,
    home: PathBuf,
}

impl Ctx {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let machine = temp.path().join("machine");
        let home = temp.path().join("home");
        Self {
            temp,
            machine,
            home,
        }
    }

    fn env(&self) -> TakeEnv<'_> {
        TakeEnv {
            machine_root: &self.machine,
            home: Some(&self.home),
        }
    }

    fn parent(&self) -> PathBuf {
        self.temp.path().join("projects")
    }

    fn request(&self) -> Option<CloneRequest> {
        Some(CloneRequest {
            parent_dir: Some(self.parent()),
        })
    }
}

/// A central that knows project `app` from each of `machines` (the first holds it, epoch 1).
async fn central_with(remote: Option<&str>, machines: &[&str]) -> (SqlitePool, String) {
    let pool = crate::testdb::fresh_pool().await;
    let mut uid = String::new();
    for machine in machines {
        uid = registry::assign(&pool, "app", remote, machine, STAMP)
            .await
            .unwrap();
    }
    (pool, uid)
}

/// A node of machine id `machine` bound to `central`, with the registry it last read.
async fn node(machine: &str, central: &SqlitePool) -> SqlitePool {
    let pool = crate::testdb::fresh_pool().await;
    meta_set(&pool, crate::machine_id::KEY, machine)
        .await
        .unwrap();
    meta_set(&pool, LINK_KEY, "{}").await.unwrap();
    let view = registry::snapshot_now(central).await.unwrap();
    registry::store_copy(&pool, &view, STAMP).await.unwrap();
    pool
}

/// A project folder with a workflow pointer to `state`, on the roster as `app`.
async fn local_folder(pool: &SqlitePool, root: &Path, state: &Path) {
    let dir = root.join(".nucleos/workflow");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(state).unwrap();
    std::fs::write(
        dir.join("project.json"),
        serde_json::json!({ "state_dir": state }).to_string(),
    )
    .unwrap();
    sqlx::query(
        "INSERT INTO autopilot_state (project_id, mode, project_root) VALUES ('app', 'off', ?)",
    )
    .bind(root.to_string_lossy().into_owned())
    .execute(pool)
    .await
    .unwrap();
}

async fn central_entry(central: &SqlitePool, uid: &str, id: &str) {
    let entry = Entry {
        entry_id: id.to_owned(),
        project_id: "app".into(),
        kind: EntryKind::Memory,
        origin_machine_id: "node-a".into(),
        topic: "t".into(),
        body: format!("body of {id}"),
        supersedes: Vec::new(),
        created_at: STAMP.into(),
    };
    let mut conn = central.acquire().await.unwrap();
    entries::store_on_central_in(&mut conn, uid, &entry)
        .await
        .unwrap();
}

async fn central_file(central: &SqlitePool, uid: &str, id: &str, rel: &str, content: &str) {
    let version = FileVersion {
        version_id: id.to_owned(),
        project_id: "app".into(),
        rel_path: rel.to_owned(),
        sha256: sha256_hex(content),
        content: content.to_owned(),
        origin_machine_id: "node-a".into(),
        parent_version_id: None,
        created_at: STAMP.into(),
    };
    let mut tx = central.begin().await.unwrap();
    file_sync::append_on_central(&mut tx, uid, &version)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

async fn holder_copy(pool: &SqlitePool, uid: &str) -> Option<HolderView> {
    holder::copy_holder(pool, uid).await.unwrap()
}

async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// A pre-flight refusal: the node asked the registry at most, never pulled, never moved the holder.
async fn assert_untouched(fake: &Fake, node: &SqlitePool, uid: &str) {
    assert_eq!(fake.count("context"), 0, "{:?}", fake.calls());
    assert_eq!(fake.count("move"), 0, "{:?}", fake.calls());
    let held = holder_copy(node, uid).await.unwrap();
    assert_eq!((held.machine_id.as_str(), held.epoch), ("node-a", 1));
    assert_eq!(count(node, "SELECT COUNT(*) FROM context_cursor").await, 0);
}

#[tokio::test]
async fn taking_moves_the_holder_pulls_to_the_head_and_returns_the_epoch() {
    let ctx = Ctx::new();
    let (central, uid) = central_with(Some(OTHER_REMOTE), &["node-a", "node-b"]).await;
    central_entry(&central, &uid, "e1").await;
    central_entry(&central, &uid, "e2").await;
    let b = node("node-b", &central).await;
    local_folder(
        &b,
        &ctx.temp.path().join("app"),
        &ctx.temp.path().join("state"),
    )
    .await;
    let fake = Fake::new(&central);
    let report = take_in(&b, Some(&fake), &uid, None, &ctx.env())
        .await
        .unwrap();
    assert_eq!(
        report,
        TakeReport {
            epoch: 2,
            pulled: 2,
            conflicts: 0,
            cloned: false
        }
    );
    let held = holder_copy(&b, &uid).await.unwrap();
    assert_eq!((held.machine_id.as_str(), held.epoch), ("node-b", 2));
    let central_holder = holder::central_holder(&central, &uid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(central_holder.machine_id, "node-b");
    assert_eq!(count(&b, "SELECT COUNT(*) FROM context_entries").await, 2);
}

#[tokio::test]
async fn take_refreshes_the_registry_first_so_expected_epoch_is_current() {
    let ctx = Ctx::new();
    let (central, uid) = central_with(Some(OTHER_REMOTE), &["node-a", "node-b"]).await;
    let b = node("node-b", &central).await;
    local_folder(
        &b,
        &ctx.temp.path().join("app"),
        &ctx.temp.path().join("state"),
    )
    .await;
    // The copy says epoch 1; the central has moved on to 2 since.
    sqlx::query("UPDATE project_holders SET epoch = 2")
        .execute(&central)
        .await
        .unwrap();
    let fake = Fake::new(&central);
    let report = take_in(&b, Some(&fake), &uid, None, &ctx.env())
        .await
        .unwrap();
    assert_eq!(report.epoch, 3);
    assert_eq!(fake.calls()[0], "registry");
}

#[tokio::test]
async fn taking_with_the_central_unreachable_changes_nothing_and_says_so() {
    let ctx = Ctx::new();
    let (central, uid) = central_with(Some(OTHER_REMOTE), &["node-a", "node-b"]).await;
    central_entry(&central, &uid, "e1").await;
    let b = node("node-b", &central).await;
    local_folder(
        &b,
        &ctx.temp.path().join("app"),
        &ctx.temp.path().join("state"),
    )
    .await;
    let fake = Fake::new(&central);
    fake.down.store(true, Ordering::SeqCst);
    let error = take_in(&b, Some(&fake), &uid, None, &ctx.env())
        .await
        .unwrap_err();
    assert!(matches!(error, TakeError::CentralUnreachable), "{error:?}");
    assert_eq!(fake.count("move"), 0);
    assert_eq!(count(&b, "SELECT COUNT(*) FROM context_entries").await, 0);
    assert_eq!(count(&b, "SELECT COUNT(*) FROM context_cursor").await, 0);
    assert_eq!(holder_copy(&b, &uid).await.unwrap().machine_id, "node-a");
}

#[tokio::test]
async fn a_failed_clone_leaves_the_holder_unmoved() {
    let ctx = Ctx::new();
    let missing = ctx.temp.path().join("no-such-remote");
    let missing = missing.to_string_lossy().replace('\\', "/");
    let (central, uid) = central_with(Some(&missing), &["node-a"]).await;
    let b = node("node-b", &central).await;
    let fake = Fake::new(&central);
    let error = take_in(&b, Some(&fake), &uid, ctx.request(), &ctx.env())
        .await
        .unwrap_err();
    assert!(matches!(error, TakeError::CloneFailed(_)), "{error:?}");
    assert!(!ctx.parent().join("app").exists());
    assert_untouched(&fake, &b, &uid).await;
}

#[tokio::test]
async fn no_remote_leaves_the_holder_unmoved() {
    let ctx = Ctx::new();
    let (central, uid) = central_with(None, &["node-a"]).await;
    let b = node("node-b", &central).await;
    let fake = Fake::new(&central);
    let error = take_in(&b, Some(&fake), &uid, ctx.request(), &ctx.env())
        .await
        .unwrap_err();
    assert!(matches!(error, TakeError::NoRemote), "{error:?}");
    assert_untouched(&fake, &b, &uid).await;
}

#[tokio::test]
async fn slug_taken_leaves_the_holder_unmoved() {
    let ctx = Ctx::new();
    let remote = bare_remote(ctx.temp.path());
    let (central, uid) = central_with(Some(&remote), &["node-a"]).await;
    let b = node("node-b", &central).await;
    // An unrelated folder (no repository, so no remote) already answers to `app` here.
    local_folder(
        &b,
        &ctx.temp.path().join("mine"),
        &ctx.temp.path().join("state"),
    )
    .await;
    let fake = Fake::new(&central);
    let error = take_in(&b, Some(&fake), &uid, ctx.request(), &ctx.env())
        .await
        .unwrap_err();
    assert!(matches!(error, TakeError::SlugTaken), "{error:?}");
    assert_untouched(&fake, &b, &uid).await;
}

#[tokio::test]
async fn a_slug_with_a_different_remote_is_refused_as_slug_taken() {
    let ctx = Ctx::new();
    let remote = bare_remote(ctx.temp.path());
    let (central, uid) = central_with(Some(&remote), &["node-a"]).await;
    let b = node("node-b", &central).await;
    let mine = ctx.temp.path().join("mine");
    local_folder(&b, &mine, &ctx.temp.path().join("state")).await;
    for args in [
        vec!["init", "-q"],
        vec!["remote", "add", "origin", OTHER_REMOTE],
    ] {
        let out = std::process::Command::new("git")
            .args(&args)
            .current_dir(&mine)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    let fake = Fake::new(&central);
    let error = take_in(&b, Some(&fake), &uid, ctx.request(), &ctx.env())
        .await
        .unwrap_err();
    assert!(matches!(error, TakeError::SlugTaken), "{error:?}");
    assert_untouched(&fake, &b, &uid).await;
}

#[tokio::test]
async fn no_parent_dir_leaves_the_holder_unmoved() {
    let ctx = Ctx::new();
    let remote = bare_remote(ctx.temp.path());
    let (central, uid) = central_with(Some(&remote), &["node-a"]).await;
    let b = node("node-b", &central).await;
    let fake = Fake::new(&central);
    let env = TakeEnv {
        machine_root: &ctx.machine,
        home: None,
    };
    let error = take_in(&b, Some(&fake), &uid, None, &env)
        .await
        .unwrap_err();
    assert!(matches!(error, TakeError::NoParentDir), "{error:?}");
    assert_untouched(&fake, &b, &uid).await;
}

#[tokio::test]
async fn a_non_empty_target_leaves_the_holder_unmoved() {
    let ctx = Ctx::new();
    let remote = bare_remote(ctx.temp.path());
    let (central, uid) = central_with(Some(&remote), &["node-a"]).await;
    let b = node("node-b", &central).await;
    std::fs::create_dir_all(ctx.parent().join("app")).unwrap();
    std::fs::write(ctx.parent().join("app/keep.txt"), "mine").unwrap();
    let fake = Fake::new(&central);
    let error = take_in(&b, Some(&fake), &uid, ctx.request(), &ctx.env())
        .await
        .unwrap_err();
    assert!(matches!(error, TakeError::TargetNotEmpty), "{error:?}");
    assert!(ctx.parent().join("app/keep.txt").is_file());
    assert_untouched(&fake, &b, &uid).await;
}

#[tokio::test]
async fn a_relative_parent_leaves_the_holder_unmoved() {
    let ctx = Ctx::new();
    let remote = bare_remote(ctx.temp.path());
    let (central, uid) = central_with(Some(&remote), &["node-a"]).await;
    let b = node("node-b", &central).await;
    let fake = Fake::new(&central);
    let request = Some(CloneRequest {
        parent_dir: Some(PathBuf::from("relative/dir")),
    });
    let error = take_in(&b, Some(&fake), &uid, request, &ctx.env())
        .await
        .unwrap_err();
    assert!(matches!(error, TakeError::CloneFailed(_)), "{error:?}");
    assert_untouched(&fake, &b, &uid).await;
}

#[tokio::test]
async fn a_failed_pull_after_a_clone_leaves_the_holder_unmoved_and_a_retry_reuses_the_clone() {
    let ctx = Ctx::new();
    let remote = bare_remote(ctx.temp.path());
    let (central, uid) = central_with(Some(&remote), &["node-a"]).await;
    let b = node("node-b", &central).await;
    let fake = Fake::new(&central);
    fake.fail_context.store(true, Ordering::SeqCst);
    let error = take_in(&b, Some(&fake), &uid, ctx.request(), &ctx.env())
        .await
        .unwrap_err();
    assert!(matches!(error, TakeError::CentralUnreachable), "{error:?}");
    assert_eq!(fake.count("move"), 0);
    assert!(ctx.parent().join("app/README.md").is_file());
    assert_eq!(holder_copy(&b, &uid).await.unwrap().machine_id, "node-a");

    fake.fail_context.store(false, Ordering::SeqCst);
    let report = take_in(&b, Some(&fake), &uid, ctx.request(), &ctx.env())
        .await
        .unwrap();
    assert!(!report.cloned, "the retry reuses the clone");
    assert_eq!(report.epoch, 2);
}

#[tokio::test]
async fn the_holder_is_moved_after_the_clone_and_the_pull() {
    let ctx = Ctx::new();
    let remote = bare_remote(ctx.temp.path());
    let (central, uid) = central_with(Some(&remote), &["node-a"]).await;
    central_entry(&central, &uid, "e1").await;
    let b = node("node-b", &central).await;
    let fake = Fake::new(&central).watching(&ctx.parent().join("app"));
    let report = take_in(&b, Some(&fake), &uid, ctx.request(), &ctx.env())
        .await
        .unwrap();
    assert!(report.cloned);
    let calls = fake.calls();
    assert_eq!(calls[0], "registry");
    let first_pull = calls.iter().position(|c| c.starts_with("context")).unwrap();
    let moved = calls.iter().position(|c| c == "move").unwrap();
    assert!(first_pull < moved, "{calls:?}");
    // Every pull ran with the clone already on disk, and the move came last but for the read-back.
    assert!(calls.iter().all(|c| c != "context dir=false"), "{calls:?}");
    assert!(calls[moved + 1..].iter().all(|c| c != "move"));
}

#[tokio::test]
async fn a_stale_epoch_leaves_this_node_without_the_project_work() {
    let ctx = Ctx::new();
    let (central, uid) = central_with(Some(OTHER_REMOTE), &["node-a", "node-b"]).await;
    let b = node("node-b", &central).await;
    local_folder(
        &b,
        &ctx.temp.path().join("app"),
        &ctx.temp.path().join("state"),
    )
    .await;
    let fake = Fake::new(&central);
    fake.race.store(true, Ordering::SeqCst);
    let error = take_in(&b, Some(&fake), &uid, None, &ctx.env())
        .await
        .unwrap_err();
    match error {
        TakeError::StaleEpoch(current) => {
            assert_eq!((current.machine_id.as_str(), current.epoch), ("node-c", 2));
        }
        other => panic!("{other:?}"),
    }
    // The node's own view of who runs the project did not change.
    assert_eq!(holder_copy(&b, &uid).await.unwrap().machine_id, "node-a");
    assert_eq!(fake.count("move"), 1);
}

#[tokio::test]
async fn taking_twice_is_idempotent() {
    let ctx = Ctx::new();
    let (central, uid) = central_with(Some(OTHER_REMOTE), &["node-a", "node-b"]).await;
    central_entry(&central, &uid, "e1").await;
    let b = node("node-b", &central).await;
    local_folder(
        &b,
        &ctx.temp.path().join("app"),
        &ctx.temp.path().join("state"),
    )
    .await;
    let fake = Fake::new(&central);
    let first = take_in(&b, Some(&fake), &uid, None, &ctx.env())
        .await
        .unwrap();
    let second = take_in(&b, Some(&fake), &uid, None, &ctx.env())
        .await
        .unwrap();
    assert_eq!(first.epoch, second.epoch);
    assert_eq!(second.pulled, 0);
    assert_eq!(fake.count("move"), 1);
}

#[tokio::test]
async fn an_unbound_node_cannot_take_and_pulls_nothing() {
    let ctx = Ctx::new();
    let (central, uid) = central_with(Some(OTHER_REMOTE), &["node-a", "node-b"]).await;
    let b = node("node-b", &central).await;
    local_folder(
        &b,
        &ctx.temp.path().join("app"),
        &ctx.temp.path().join("state"),
    )
    .await;
    // No link at all: not one call.
    sqlx::query("DELETE FROM schema_meta WHERE key = ?")
        .bind(LINK_KEY)
        .execute(&b)
        .await
        .unwrap();
    let fake = Fake::new(&central);
    let error = take_in(&b, Some(&fake), &uid, None, &ctx.env())
        .await
        .unwrap_err();
    assert!(matches!(error, TakeError::NotLinked), "{error:?}");
    assert!(fake.calls().is_empty());
    let error = take_in(&b, None, &uid, None, &ctx.env()).await.unwrap_err();
    assert!(matches!(error, TakeError::NotLinked), "{error:?}");
}

#[tokio::test]
async fn the_first_take_pulls_only_after_the_node_is_bound() {
    let ctx = Ctx::new();
    let remote = bare_remote(ctx.temp.path());
    let (central, uid) = central_with(Some(&remote), &["node-a"]).await;
    central_entry(&central, &uid, "e1").await;
    let b = node("node-b", &central).await;
    let fake = Fake::new(&central);
    fake.unbound.store(true, Ordering::SeqCst);
    let error = take_in(&b, Some(&fake), &uid, ctx.request(), &ctx.env())
        .await
        .unwrap_err();
    assert!(matches!(error, TakeError::NotLinked), "{error:?}");
    assert_eq!(fake.count("context"), 0);
    assert!(!ctx.parent().join("app").exists());
    assert_eq!(count(&b, "SELECT COUNT(*) FROM context_entries").await, 0);

    fake.unbound.store(false, Ordering::SeqCst);
    let report = take_in(&b, Some(&fake), &uid, ctx.request(), &ctx.env())
        .await
        .unwrap();
    assert_eq!(report.pulled, 1);
}

#[tokio::test]
async fn taking_on_the_central_moves_the_holder_directly_without_a_client() {
    let ctx = Ctx::new();
    let central = crate::testdb::fresh_pool().await;
    role::set(&central, Role::Central).await.unwrap();
    let own = crate::machine_id::get_or_create(&central).await.unwrap();
    let uid = registry::assign(&central, "app", Some(OTHER_REMOTE), "node-a", STAMP)
        .await
        .unwrap();
    registry::assign(&central, "app", Some(OTHER_REMOTE), &own, STAMP)
        .await
        .unwrap();
    central_entry(&central, &uid, "e1").await;
    let state = ctx.temp.path().join("state");
    local_folder(&central, &ctx.temp.path().join("app"), &state).await;
    // A handed-in client is ignored: the central reads its own tables.
    let unused = Fake::new(&central);
    unused.down.store(true, Ordering::SeqCst);
    let report = take_in(&central, Some(&unused), &uid, None, &ctx.env())
        .await
        .unwrap();
    assert_eq!(report.epoch, 2);
    assert!(unused.calls().is_empty());
    let held = holder::central_holder(&central, &uid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(held.machine_id, own);
    assert!(state.join("memory.md").is_file());
}

#[tokio::test]
async fn a_take_racing_a_newer_take_during_clone_is_refused_as_stale() {
    let central = crate::testdb::fresh_pool().await;
    role::set(&central, Role::Central).await.unwrap();
    let own = crate::machine_id::get_or_create(&central).await.unwrap();
    let uid = registry::assign(&central, "app", Some(OTHER_REMOTE), "node-a", STAMP)
        .await
        .unwrap();
    registry::assign(&central, "app", Some(OTHER_REMOTE), &own, STAMP)
        .await
        .unwrap();
    // The epoch the central's take read at pre-flight.
    let read = holder::central_holder(&central, &uid)
        .await
        .unwrap()
        .unwrap();
    // A newer take lands while the clone runs: the holder moves and the epoch bumps.
    holder::move_to(&central, &uid, &own, read.epoch)
        .await
        .unwrap();
    let result = move_holder(&central, None, &uid, &own, read.epoch).await;
    match result {
        Err(TakeError::StaleEpoch(current)) => assert_eq!(current.epoch, read.epoch + 1),
        other => panic!("expected a stale epoch, got {other:?}"),
    }
}

#[tokio::test]
async fn a_project_without_a_remote_cannot_be_cloned_but_can_be_taken_where_it_lives() {
    let ctx = Ctx::new();
    let (central, uid) = central_with(None, &["node-a"]).await;
    let a = node("node-a", &central).await;
    local_folder(
        &a,
        &ctx.temp.path().join("app"),
        &ctx.temp.path().join("state"),
    )
    .await;
    let fake = Fake::new(&central);
    let report = take_in(&a, Some(&fake), &uid, None, &ctx.env())
        .await
        .unwrap();
    assert_eq!((report.epoch, report.cloned), (1, false));

    let b = node("node-b", &central).await;
    let error = take_in(&b, Some(&fake), &uid, ctx.request(), &ctx.env())
        .await
        .unwrap_err();
    assert!(matches!(error, TakeError::NoRemote), "{error:?}");
}

#[tokio::test]
async fn the_context_is_present_after_take_on_a_node_that_never_saw_the_project() {
    let ctx = Ctx::new();
    let remote = bare_remote(ctx.temp.path());
    let (central, uid) = central_with(Some(&remote), &["node-a"]).await;
    central_entry(&central, &uid, "e1").await;
    central_entry(&central, &uid, "e2").await;
    central_file(&central, &uid, "v1", "plans/a.md", "the plan").await;
    let b = node("node-b", &central).await;
    let fake = Fake::new(&central);
    let report = take_in(&b, Some(&fake), &uid, ctx.request(), &ctx.env())
        .await
        .unwrap();
    assert!(report.cloned);
    assert_eq!(count(&b, "SELECT COUNT(*) FROM context_entries").await, 2);
    let state = ctx.machine.join("projects").join("app");
    assert!(state.join("memory.md").is_file());
    assert_eq!(
        std::fs::read_to_string(state.join("plans/a.md")).unwrap(),
        "the plan"
    );
}
