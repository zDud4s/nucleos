// The env lock serialises the process-wide worktree root override across these awaits, on
// `current_thread` tests.
#![allow(clippy::await_holding_lock)]

use super::super::testkit::{RepoSpec, committed_repo, git_ok, space_free_tempdir};
use super::super::tests::{WorktreeRootEnv, sha_of};
use super::*;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

const BASE: &str = include_str!("../../../tests_map_merge/fixtures/case_1094/base.yaml");
/// What `feat/x` commits: one new group.
const BRANCH: &str = include_str!("../../../tests_map_merge/fixtures/case_1094/ours.yaml");
/// What `master` commits meanwhile: four new groups.
const MASTER: &str = include_str!("../../../tests_map_merge/fixtures/case_1094/theirs.yaml");

/// The files the added groups claim, which the verification looks for in the merged tree.
const CLAIMED: &[&str] = &[
    "scripts/push_gates.py",
    "scripts/tests/test_push_gates.py",
    "scripts/devtime_tick_bench.py",
    "scripts/tests/test_devtime_tick_bench.py",
    "scripts/gate_threads.py",
    "scripts/tests/test_gate_threads.py",
    "scripts/heavy_disk.py",
    "scripts/tests/test_heavy_disk_io.py",
    "scripts/gen-pwa-icons.mjs",
];

fn run(repo: &Path, args: &[&str]) {
    let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    assert!(git_ok(repo, &args), "git {args:?} failed");
}

fn commit(repo: &Path, name: &str, content: &str) {
    std::fs::write(repo.join(name), content).expect("write");
    run(repo, &["add", "-A"]);
    run(repo, &["commit", "-q", "-m", name]);
}

/// `master` and `feat/x` having each edited the test map, so that git conflicts on it.
fn diverged_maps(branch: &str, master: &str) -> (tempfile::TempDir, PathBuf) {
    let container = space_free_tempdir("nucleos-map-conflict-");
    let repo = container.path().join("repo");
    committed_repo(
        &repo,
        &RepoSpec {
            branch: Some("master"),
            autocrlf_false: true,
        },
    );
    for directory in ["scripts", "scripts/tests"] {
        std::fs::create_dir(repo.join(directory)).expect("mkdir");
    }
    for claimed in CLAIMED {
        std::fs::write(repo.join(claimed), "claimed\n").expect("write");
    }
    commit(&repo, MAP_FILE, BASE);
    run(&repo, &["checkout", "-q", "-b", "feat/x"]);
    commit(&repo, MAP_FILE, branch);
    run(&repo, &["checkout", "-q", "master"]);
    commit(&repo, MAP_FILE, master);
    (container, repo)
}

fn changed_command() -> String {
    let before = "command: bash scripts/gates.sh sidecars";
    assert!(BRANCH.contains(before), "the fixture lost its command");
    BRANCH.replace(before, "command: bash scripts/gates.sh sidecars --fast")
}

fn deadline() -> std::time::Instant {
    std::time::Instant::now() + std::time::Duration::from_secs(1800)
}

async fn merge(repo: &Path, audit: &mut Option<MapAudit>) -> Result<Computed, Outcome> {
    compute_merge(repo, "feat/x", "master", deadline(), audit).await
}

#[tokio::test]
async fn two_sides_that_only_added_to_the_map_merge_without_the_owner() {
    let _lock = crate::execution::worktree::test_env_lock();
    let (_container, repo) = diverged_maps(BRANCH, MASTER);
    let roots = space_free_tempdir("nucleos-map-conflict-wt-");
    let _env = WorktreeRootEnv::set(roots.path());

    let mut audit = None;
    let computed = match merge(&repo, &mut audit).await {
        Ok(computed) => computed,
        Err(outcome) => panic!("expected a merge, got {outcome:?}"),
    };

    let Verdict::AdditionOnly { merged, .. } = classifier::classify(BASE, MASTER, BRANCH) else {
        panic!("the fixture is addition-only");
    };
    let shown = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["show", &format!("{}:{MAP_FILE}", computed.new)])
        .output()
        .expect("git should start");
    assert_eq!(String::from_utf8_lossy(&shown.stdout), merged);
    assert_eq!(
        sha_of(&repo, &format!("{}^1", computed.new)),
        computed.old,
        "the merge commit's first parent is the target"
    );
    assert_eq!(
        sha_of(&repo, &format!("{}^2", computed.new)),
        sha_of(&repo, "feat/x")
    );
    assert!(
        computed.output_tail.contains("auto-resolved:")
            && computed.output_tail.contains("+push_gates"),
        "{}",
        computed.output_tail
    );
    let Some(MapAudit::Resolved { shas, .. }) = audit else {
        panic!("expected a resolution, got {audit:?}");
    };
    assert_eq!(shas.ours, computed.old);
    assert_eq!(shas.theirs, sha_of(&repo, "feat/x"));
}

#[tokio::test]
async fn a_second_conflicting_file_leaves_the_merge_escalated() {
    let _lock = crate::execution::worktree::test_env_lock();
    let (_container, repo) = diverged_maps(BRANCH, MASTER);
    let roots = space_free_tempdir("nucleos-map-conflict-wt-");
    let _env = WorktreeRootEnv::set(roots.path());
    run(&repo, &["checkout", "-q", "feat/x"]);
    commit(&repo, "seed.txt", "branch\n");
    run(&repo, &["checkout", "-q", "master"]);
    commit(&repo, "seed.txt", "master\n");

    let mut audit = None;
    match merge(&repo, &mut audit).await {
        Err(Outcome::Escalated { output_tail, .. }) => {
            assert!(output_tail.contains("CONFLICT"), "{output_tail}");
        }
        other => panic!("expected an escalation, got {:?}", other.map(|c| c.new)),
    }
    assert_eq!(audit, None);
}

#[tokio::test]
async fn a_changed_command_leaves_the_merge_escalated_with_the_diff() {
    let _lock = crate::execution::worktree::test_env_lock();
    let (_container, repo) = diverged_maps(&changed_command(), MASTER);
    let roots = space_free_tempdir("nucleos-map-conflict-wt-");
    let _env = WorktreeRootEnv::set(roots.path());
    let before = sha_of(&repo, "master");

    let mut audit = None;
    match merge(&repo, &mut audit).await {
        Err(Outcome::Escalated { output_tail, .. }) => {
            assert!(output_tail.contains("sidecars.command"), "{output_tail}");
            assert!(output_tail.contains("--fast"), "{output_tail}");
        }
        other => panic!("expected an escalation, got {:?}", other.map(|c| c.new)),
    }
    assert!(matches!(audit, Some(MapAudit::Refused { .. })), "{audit:?}");
    assert_eq!(sha_of(&repo, "master"), before);
}

async fn queue_merge(pool: &sqlx::SqlitePool, id: i64, repo: &Path) -> Outcome {
    use crate::execution::vcs::VcsExecutor;
    GitExecutor {
        pool: Some(pool.clone()),
        ..Default::default()
    }
    .execute(&crate::execution::vcs::ClaimedRequest {
        id,
        op: crate::execution::vcs::Op::Merge {
            source: "feat/x".into(),
            target: "master".into(),
        },
        project_id: "alpha".to_owned(),
        project_root: repo.to_string_lossy().into_owned(),
        from_resolution: false,
        run_id: None,
        approved_map_blob: None,
        // `master` is not the integration branch here, so the map change publishes without the
        // owner's approval and the whole queue path runs.
        integration_branch: Some("trunk".into()),
    })
    .await
}

async fn feed_lines(pool: &sqlx::SqlitePool, kind: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT summary FROM feed WHERE kind = ?")
        .bind(kind)
        .fetch_all(pool)
        .await
        .expect("read the feed")
}

#[tokio::test]
async fn the_queue_writes_what_was_decided_about_the_map_to_the_feed() {
    let _lock = crate::execution::worktree::test_env_lock();
    // After the env lock, never before it: `test_env_lock` refuses the other order.
    crate::project::rules::testing::hold_shared();
    let pool = crate::testdb::fresh_pool().await;
    let roots = space_free_tempdir("nucleos-map-conflict-wt-");
    let _env = WorktreeRootEnv::set(roots.path());

    let (_resolved, repo) = diverged_maps(BRANCH, MASTER);
    let ours = sha_of(&repo, "master");
    let theirs = sha_of(&repo, "feat/x");
    let outcome = queue_merge(&pool, 1, &repo).await;
    assert!(matches!(outcome, Outcome::Succeeded { .. }), "{outcome:?}");

    let lines = feed_lines(&pool, "action_authorized").await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    for expected in [
        "origin vcs_queue",
        ours.as_str(),
        theirs.as_str(),
        "from_ours [",
        "from_theirs [",
        "push_gates",
        "devtime-bench",
    ] {
        assert!(lines[0].contains(expected), "{expected}: {}", lines[0]);
    }

    let (_refused, repo) = diverged_maps(&changed_command(), MASTER);
    let outcome = queue_merge(&pool, 2, &repo).await;
    assert!(matches!(outcome, Outcome::Escalated { .. }), "{outcome:?}");

    let lines = feed_lines(&pool, "vcs_resolution_skipped").await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("sidecars.command"), "{}", lines[0]);
    assert_eq!(feed_lines(&pool, "action_authorized").await.len(), 1);
}
