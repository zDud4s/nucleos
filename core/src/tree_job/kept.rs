//! `GET /worktrees/kept`: what automatic cleanup leaves for the owner to decide.
//!
//! The owner rule: a worktree or a branch goes on its own only when its work is proven to be in the
//! promoted branch (`git_exec::proven`). This lists, per project, every worktree but the main
//! checkout and every daemon-owned branch, with why it is still there. It is computed on demand,
//! removes nothing, and each project's git questions share one deadline. A question that cannot be
//! answered never answers `removable`.
//!
//! What holds a branch follows `task_claims::branch_gc`, whose own helpers are private.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use sqlx::SqlitePool;

use super::http::{Refusal, db_refusal};
use crate::execution::git_exec;
use crate::execution::git_exec::proven::{promoted_branch, proven_in_promoted};
use crate::execution::land::{self, IntegrationBranch};
use crate::state::AppState;

/// The branch families the daemon creates (`branch_gc`'s).
const OWNED_PREFIXES: [&str; 3] = ["tree/", "fix/ticket-", "nucleos/run-"];
/// Git budget of one project's answer.
const BUDGET: Duration = Duration::from_secs(60);

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/worktrees/kept", get(get_kept))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    InUse,
    Dirty,
    NotProven,
    Removable,
}

#[derive(Debug, Clone, Serialize)]
struct Verdict {
    reason: Reason,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

impl Verdict {
    fn of(reason: Reason) -> Verdict {
        Verdict {
            reason,
            detail: None,
        }
    }

    fn with(reason: Reason, detail: impl Into<String>) -> Verdict {
        Verdict {
            reason,
            detail: Some(detail.into()),
        }
    }
}

#[derive(Debug, Serialize)]
struct KeptWorktree {
    path: String,
    /// `None` for a detached HEAD.
    branch: Option<String>,
    #[serde(flatten)]
    verdict: Verdict,
}

#[derive(Debug, Serialize)]
struct KeptBranch {
    branch: String,
    /// Where it is checked out, if anywhere.
    path: Option<String>,
    #[serde(flatten)]
    verdict: Verdict,
}

#[derive(Debug, Default, Serialize)]
struct KeptProject {
    project_id: String,
    project_root: String,
    promoted: Option<String>,
    /// Why this project, or a part of it, could not be answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    worktrees: Vec<KeptWorktree>,
    branches: Vec<KeptBranch>,
}

/// What the database says is at work.
#[derive(Default)]
struct Holds {
    branches: HashSet<String>,
    /// Checkouts whose recorded owner is still live.
    paths: Vec<PathBuf>,
}

/// One entry of `git worktree list --porcelain`.
#[derive(Debug, Default)]
struct Listed {
    path: String,
    head: Option<String>,
    branch: Option<String>,
    locked: bool,
}

/// `GET /worktrees/kept`: per project, the worktrees and daemon branches still there and why (in use, dirty, not proven in the promoted branch, or removable). Removes nothing.
async fn get_kept(State(state): State<AppState>) -> Result<Json<serde_json::Value>, Refusal> {
    let projects: Vec<(String, String)> = sqlx::query_as(
        "SELECT project_id, project_root FROM autopilot_state
         WHERE project_root IS NOT NULL ORDER BY project_id",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(db_refusal)?;
    let holds = holds(&state.pool).await.map_err(db_refusal)?;
    let mut answers = Vec::with_capacity(projects.len());
    for (project_id, project_root) in projects {
        answers.push(project(&state.pool, &holds, project_id, project_root).await);
    }
    Ok(Json(serde_json::json!({ "projects": answers })))
}

async fn holds(pool: &SqlitePool) -> sqlx::Result<Holds> {
    let mut holds = Holds::default();
    let jobs: Vec<(Option<String>, String)> =
        sqlx::query_as("SELECT feature_branch, manifest FROM tree_jobs WHERE state != 'finished'")
            .fetch_all(pool)
            .await?;
    for (feature, manifest) in jobs {
        holds.branches.extend(feature);
        // A manifest names its branches as JSON strings; collect every quoted owned-prefix name.
        holds.branches.extend(
            manifest
                .split('"')
                .filter(|piece| is_owned(piece))
                .map(str::to_owned),
        );
    }
    let runs: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM runs
         WHERE status NOT IN ('completed','failed','timed_out','cancelled','interrupted')",
    )
    .fetch_all(pool)
    .await?;
    holds
        .branches
        .extend(runs.into_iter().map(|id| format!("nucleos/run-{id}")));
    // A row alone is not use: a finished owner's row stays for as long as its tree is kept. An owner
    // that cannot be found counts as live.
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT w.path, w.branch FROM worktrees w
         WHERE w.removed_at IS NULL AND (
             w.owner_kind NOT IN ('run','job','item')
             OR (w.owner_kind = 'run' AND (
                 NOT EXISTS (SELECT 1 FROM runs r WHERE r.id = w.owner_id AND r.status IN
                     ('completed','failed','cancelled','timed_out','interrupted','superseded'))
                 OR EXISTS (SELECT 1 FROM verify_wakes v
                            WHERE v.run_id = w.owner_id AND v.state = 'pending')))
             OR (w.owner_kind = 'job' AND NOT EXISTS (
                 SELECT 1 FROM jobs j WHERE j.id = w.owner_id AND j.status IN
                     ('completed','failed','gate_failed','gate_errored','expired','stopped',
                      'cancelled','interrupted')))
             OR (w.owner_kind = 'item' AND NOT EXISTS (
                 SELECT 1 FROM job_nodes i JOIN jobs j ON j.id = i.job_id
                 WHERE i.id = w.owner_id AND j.status IN
                     ('completed','failed','gate_failed','gate_errored','expired','stopped',
                      'cancelled','interrupted'))))",
    )
    .fetch_all(pool)
    .await?;
    for (path, branch) in rows {
        holds.paths.push(comparable(Path::new(&path)));
        holds.branches.insert(branch);
    }
    Ok(holds)
}

async fn project(
    pool: &SqlitePool,
    holds: &Holds,
    project_id: String,
    project_root: String,
) -> KeptProject {
    let mut answer = KeptProject {
        project_id,
        project_root,
        ..KeptProject::default()
    };
    if let Err(error) = fill(pool, holds, &mut answer).await {
        answer.error = Some(error);
    }
    answer
}

async fn fill(pool: &SqlitePool, holds: &Holds, answer: &mut KeptProject) -> Result<(), String> {
    let deadline = Instant::now() + BUDGET;
    let root = PathBuf::from(&answer.project_root);
    let listed =
        parse_worktrees(&git(&root, &["worktree", "list", "--porcelain"], deadline).await?);
    let refs = git(
        &root,
        &[
            "for-each-ref",
            "--format=%(refname:short)%09%(objectname)",
            "refs/heads",
        ],
        deadline,
    )
    .await?;

    // Without a promoted branch nothing is proven, and the list still says what is there.
    let promoted = match promoted_branch(&answer.project_id, &root, deadline).await {
        Ok(promoted) => Some(promoted),
        Err(error) => {
            answer.error = Some(error);
            None
        }
    };
    answer.promoted = promoted.clone();
    let mut protected = HashSet::new();
    match land::integration_branch_reading(pool, &answer.project_id, deadline).await {
        Ok(IntegrationBranch::Declared { branch } | IntegrationBranch::Derived { branch }) => {
            protected.insert(branch);
        }
        Ok(IntegrationBranch::Stale { .. } | IntegrationBranch::Unknown { .. }) => {}
        Err(error) => answer.error = Some(error),
    }
    protected.extend(promoted.clone());
    let held = |branch: &str| holds.branches.contains(branch) || protected.contains(branch);

    let mut checked_out: HashMap<String, (String, Verdict)> = HashMap::new();
    let mut entries = listed.into_iter();
    if let Some(main) = entries.next()
        && let Some(branch) = main.branch
    {
        checked_out.insert(
            branch,
            (
                main.path,
                Verdict::with(Reason::InUse, "checked out in the main checkout"),
            ),
        );
    }
    for entry in entries {
        let path = Path::new(&entry.path);
        let verdict = if entry.locked {
            Verdict::with(Reason::InUse, "the worktree is locked")
        } else if entry.branch.as_deref().is_some_and(held)
            || holds.paths.contains(&comparable(path))
        {
            Verdict::of(Reason::InUse)
        } else if let Some(unclean) = unclean(path, deadline).await {
            unclean
        } else {
            let tip = entry.head.as_deref();
            proof(&root, tip, promoted.as_deref(), deadline).await
        };
        if let Some(branch) = &entry.branch {
            checked_out.insert(branch.clone(), (entry.path.clone(), verdict.clone()));
        }
        answer.worktrees.push(KeptWorktree {
            path: entry.path,
            branch: entry.branch,
            verdict,
        });
    }

    for (name, tip) in refs.lines().filter_map(|row| row.split_once('\t')) {
        if !is_owned(name) {
            continue;
        }
        let (path, verdict) = match checked_out.get(name) {
            Some((path, verdict)) => (Some(path.clone()), verdict.clone()),
            None if held(name) => (None, Verdict::of(Reason::InUse)),
            None => (
                None,
                proof(&root, Some(tip.trim()), promoted.as_deref(), deadline).await,
            ),
        };
        answer.branches.push(KeptBranch {
            branch: name.to_owned(),
            path,
            verdict,
        });
    }
    Ok(())
}

fn is_owned(branch: &str) -> bool {
    OWNED_PREFIXES
        .iter()
        .any(|prefix| branch.starts_with(prefix))
}

/// A path in the form two spellings of one directory share.
fn comparable(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.components().collect())
}

/// One read-only git command inside what is left of the project's budget.
async fn git(repo: &Path, args: &[&str], deadline: Instant) -> Result<String, String> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err("the git deadline was reached".to_owned());
    }
    let mut arguments = vec![OsStr::new("--no-optional-locks")];
    arguments.extend(args.iter().map(OsStr::new));
    let out = git_exec::run_git(repo, &arguments, left).await?;
    if !out.succeeded() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            out.output_tail.trim()
        ));
    }
    Ok(out.stdout)
}

/// The first entry is the main checkout.
fn parse_worktrees(porcelain: &str) -> Vec<Listed> {
    let mut listed: Vec<Listed> = Vec::new();
    for line in porcelain.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            listed.push(Listed {
                path: path.to_owned(),
                ..Listed::default()
            });
            continue;
        }
        let Some(entry) = listed.last_mut() else {
            continue;
        };
        if let Some(head) = line.strip_prefix("HEAD ") {
            entry.head = Some(head.to_owned());
        } else if let Some(branch) = line.strip_prefix("branch refs/heads/") {
            entry.branch = Some(branch.to_owned());
        } else if line == "locked" || line.starts_with("locked ") {
            entry.locked = true;
        }
    }
    listed
}

/// Why the checkout itself keeps the worktree, or `None` when it is clean.
async fn unclean(path: &Path, deadline: Instant) -> Option<Verdict> {
    // Git run in a directory with no `.git` answers for whatever repository encloses it.
    if std::fs::symlink_metadata(path.join(".git")).is_err() {
        return Some(Verdict::with(
            Reason::NotProven,
            "the directory is missing or is not a checkout",
        ));
    }
    let status = git(
        path,
        &["status", "--porcelain", "--untracked-files=all"],
        deadline,
    )
    .await;
    match status {
        Err(error) => Some(Verdict::with(Reason::NotProven, error)),
        Ok(status) if !status.trim().is_empty() => Some(Verdict::of(Reason::Dirty)),
        Ok(_) => operation_in_progress(path)
            .then(|| Verdict::with(Reason::Dirty, "a git operation is in progress in it")),
    }
}

/// Whether a merge, rebase, cherry-pick, revert or bisect is stopped in the linked worktree.
fn operation_in_progress(path: &Path) -> bool {
    let Ok(link) = std::fs::read_to_string(path.join(".git")) else {
        return false;
    };
    let Some(git_dir) = link.trim().strip_prefix("gitdir: ") else {
        return false;
    };
    let git_dir = path.join(git_dir);
    [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "rebase-merge",
        "rebase-apply",
    ]
    .iter()
    .any(|marker| git_dir.join(marker).exists())
}

async fn proof(
    root: &Path,
    tip: Option<&str>,
    promoted: Option<&str>,
    deadline: Instant,
) -> Verdict {
    let (Some(tip), Some(promoted)) = (tip, promoted) else {
        return Verdict::with(Reason::NotProven, "there is nothing to prove it against");
    };
    match proven_in_promoted(root, tip, promoted, None, deadline).await {
        Ok(true) => Verdict::of(Reason::Removable),
        Ok(false) => Verdict::of(Reason::NotProven),
        Err(error) => Verdict::with(Reason::NotProven, error),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::execution::git_exec::testkit::init_contained_repo;
    use crate::state::AppState;

    const PROJECT: &str = "project-kept";

    async fn state() -> AppState {
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(5)),
            Duration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        state
    }

    async fn send(state: &AppState, method: &str, uri: &str, body: Body) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("Content-Type", "application/json")
            .body(body)
            .unwrap();
        let app = crate::tree_job::http::routes().with_state(state.clone());
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git should start");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn commit(tree: &Path, file: &str) {
        std::fs::write(tree.join(file), file).unwrap();
        git(tree, &["add", "-A"]);
        git(tree, &["commit", "-q", "-m", file]);
    }

    async fn register(state: &AppState, root: &Path) {
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root, integration_branch)
             VALUES (?, 'active', ?, 'master')",
        )
        .bind(PROJECT)
        .bind(root.to_string_lossy().replace('\\', "/"))
        .execute(&state.pool)
        .await
        .unwrap();
    }

    async fn kept(state: &AppState) -> Value {
        let (status, body) = send(state, "GET", "/worktrees/kept", Body::empty()).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        body["projects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|project| project["project_id"] == json!(PROJECT))
            .expect("the project is listed")
            .clone()
    }

    fn row<'a>(project: &'a Value, list: &str, branch: &str) -> &'a Value {
        project[list]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["branch"] == json!(branch))
            .unwrap_or_else(|| panic!("{branch} is not in {list}: {project}"))
    }

    #[tokio::test]
    async fn every_worktree_and_owned_branch_is_listed_with_why_it_stays() {
        let state = state().await;
        let (container, repo) = init_contained_repo("kept-list-");
        git(&repo, &["branch", "-M", "master"]);
        register(&state, &repo).await;
        let add = |branch: &str, name: &str| {
            let tree = container.path().join(name);
            git(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    branch,
                    tree.to_str().unwrap(),
                ],
            );
            tree
        };
        let clean = add("tree/a/clean", "clean");
        let dirty = add("tree/a/dirty", "dirty");
        std::fs::write(dirty.join("draft.txt"), "draft").unwrap();
        let ahead = add("fix/ticket-7", "ahead");
        commit(&ahead, "work.txt");
        let busy = add("tree/b/busy", "busy");
        git(&repo, &["branch", "nucleos/run-900"]);
        git(&repo, &["branch", "feat/mine"]);
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, project_id, feature_branch, goal, state,
                                    manifest, created_at, updated_at)
             VALUES ('b', 'b-root', ?, 'tree/b/busy', 'g', 'open', '{}', 'now', 'now')",
        )
        .bind(PROJECT)
        .execute(&state.pool)
        .await
        .unwrap();

        let project = kept(&state).await;

        assert_eq!(project["promoted"], json!("master"), "{project}");
        assert_eq!(project["worktrees"].as_array().unwrap().len(), 4);
        for (branch, reason) in [
            ("tree/a/clean", "removable"),
            ("tree/a/dirty", "dirty"),
            ("fix/ticket-7", "not_proven"),
            ("tree/b/busy", "in_use"),
        ] {
            assert_eq!(row(&project, "worktrees", branch)["reason"], json!(reason));
            assert_eq!(row(&project, "branches", branch)["reason"], json!(reason));
        }
        assert_eq!(
            row(&project, "branches", "nucleos/run-900")["reason"],
            json!("removable")
        );
        let branches = project["branches"].as_array().unwrap();
        assert!(
            branches
                .iter()
                .all(|row| row["branch"] != json!("feat/mine") && row["branch"] != json!("master")),
            "{project}"
        );
        for tree in [clean, dirty, ahead, busy] {
            assert!(tree.join(".git").exists(), "the list removed {tree:?}");
        }
    }

    #[tokio::test]
    async fn an_abandoned_tree_keeps_its_worktrees_and_branches_and_they_are_listed() {
        let state = state().await;
        let (_container, repo) = init_contained_repo("kept-abandon-");
        git(&repo, &["branch", "-M", "master"]);
        std::fs::create_dir_all(repo.join(".nucleos/workflow")).unwrap();
        std::fs::write(
            repo.join(".nucleos/workflow/speed.yaml"),
            "tree:\n  floor_gb: 0\n",
        )
        .unwrap();
        let launch = json!({
            "id": "job-kept",
            "goal": "Ship it",
            "feature_branch": "feat/tree",
            "project_root": repo.to_string_lossy().replace('\\', "/"),
            "project_id": PROJECT,
            "title": "Ship the thing",
            "purpose": "Gets the thing shipped so people can use it.",
        });
        let (status, body) = send(&state, "POST", "/trees", Body::from(launch.to_string())).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let tree = repo.join(".claude/worktrees/job-kept-root");
        assert!(tree.is_dir(), "the root worktree is missing: {body:?}");
        commit(&tree, "work.txt");
        register(&state, &repo).await;

        let (status, body) = send(
            &state,
            "POST",
            "/trees/job-kept/abandon",
            Body::from(json!({ "reason": "stuck", "force": true }).to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        // The owner of the worktree is over, so what keeps it is its own work.
        sqlx::query("UPDATE runs SET status = 'cancelled'")
            .execute(&state.pool)
            .await
            .unwrap();

        let project = kept(&state).await;

        assert!(tree.join("work.txt").exists());
        assert!(!git(&repo, &["for-each-ref", "refs/heads/tree/job-kept/root"]).is_empty());
        assert_eq!(
            row(&project, "worktrees", "tree/job-kept/root")["reason"],
            json!("not_proven"),
            "{project}"
        );
        assert_eq!(
            row(&project, "branches", "tree/job-kept/root")["reason"],
            json!("not_proven"),
            "{project}"
        );
    }
}
