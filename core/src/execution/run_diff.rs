//! What a run changed: `GET /runs/{id}/diff` and `GET /runs/{id}/diff/file?path=`.
//!
//! The comparison is the run's `HEAD` against its merge-base with the project's target branch, never
//! against the target's tip, so work that landed on the target meanwhile is not the run's own. Git
//! runs in `runs.cwd` through `git_exec::git_read`, with a time budget.
//!
//! Nothing here answers 500 for a git problem: a run with no folder, no repository, no target branch
//! or a failing git yields an empty file list. Only a run that does not exist is a 404.
//!
//! `run_diff` and `run_diff_file` are the internal functions the Waiting item builder calls too.

use std::path::Path as FsPath;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use crate::execution::git_exec::{self, git_read};
use crate::state::AppState;

/// The most files one answer lists; the rest are left out and `truncated` is set.
pub const MAX_FILES: usize = 200;

/// The most bytes of one file's diff; the text is cut and ends with [`TRUNCATED_MARK`].
pub const MAX_FILE_BYTES: usize = 256 * 1024;

/// The last line of a cut diff.
const TRUNCATED_MARK: &str = "\n… truncated";

/// How long the git calls of one answer may take together.
const GIT_BUDGET: Duration = Duration::from_secs(10);

/// One changed file. A binary file carries 0/0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiffFile {
    pub path: String,
    pub added: i64,
    pub removed: i64,
    /// `added`, `modified`, `deleted` or `binary` (renames are off: `--no-renames`).
    pub status: &'static str,
}

/// The body of `GET /runs/{id}/diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunDiff {
    pub v: u8,
    pub base: String,
    pub head: String,
    pub files: Vec<DiffFile>,
    pub truncated: bool,
}

impl RunDiff {
    fn empty() -> Self {
        Self {
            v: 1,
            base: String::new(),
            head: String::new(),
            files: Vec::new(),
            truncated: false,
        }
    }

    /// Lines added across the listed files.
    pub fn total_added(&self) -> i64 {
        self.files.iter().map(|file| file.added).sum()
    }

    /// Lines removed across the listed files.
    pub fn total_removed(&self) -> i64 {
        self.files.iter().map(|file| file.removed).sum()
    }
}

/// One file's unified diff, cut at [`MAX_FILE_BYTES`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiffText {
    pub text: String,
    pub truncated: bool,
}

/// `path` as a git pathspec that is matched literally, so a file name that starts with `:` or holds
/// a glob character is never read as pathspec syntax.
fn literal(path: &str) -> String {
    format!(":(literal){path}")
}

/// Trimmed stdout of a successful git call; `None` when it fails or the budget is spent.
async fn read(cwd: &FsPath, args: &[&str], deadline: Instant) -> Option<String> {
    let result = git_read(cwd, args, deadline).await.ok()?;
    result.succeeded().then_some(result.stdout)
}

/// `git diff --numstat -z --no-renames` rows (`added\tremoved\tpath`, NUL separated), as
/// `(path, added, removed)`; `None` counts mark a binary file (`-\t-\tpath`). A row that is not a
/// numstat row is skipped.
fn parse_numstat_rows(stdout: &str) -> Vec<(String, Option<i64>, Option<i64>)> {
    stdout
        .split('\0')
        .filter_map(|row| {
            let mut cols = row.splitn(3, '\t');
            let added = cols.next()?.trim();
            let removed = cols.next()?.trim();
            let path = cols.next()?;
            if path.is_empty() {
                return None;
            }
            if added == "-" && removed == "-" {
                return Some((path.to_owned(), None, None));
            }
            Some((
                path.to_owned(),
                Some(added.parse().ok()?),
                Some(removed.parse().ok()?),
            ))
        })
        .collect()
}

/// `git diff --name-status -z --no-renames` entries (`A\0path\0M\0path\0`), as `(letter, path)`.
fn parse_name_status(stdout: &str) -> Vec<(char, String)> {
    let mut parts = stdout.split('\0').filter(|part| !part.is_empty());
    let mut out = Vec::new();
    while let (Some(letter), Some(path)) = (parts.next(), parts.next()) {
        if let Some(letter) = letter.chars().next() {
            out.push((letter, path.to_owned()));
        }
    }
    out
}

/// The files `HEAD` of `cwd` changed against its merge-base with `target`; `None` when git cannot
/// tell: no repository, no such branch, no common ancestor, or budget spent.
async fn diff_in(cwd: &FsPath, target: &str, deadline: Instant) -> Option<RunDiff> {
    let base = read(cwd, &["merge-base", target, "HEAD"], deadline)
        .await?
        .trim()
        .to_owned();
    let head = read(cwd, &["rev-parse", "HEAD"], deadline)
        .await?
        .trim()
        .to_owned();
    if base.is_empty() || head.is_empty() {
        return None;
    }

    let numstat = read(
        cwd,
        &[
            "diff",
            "--numstat",
            "-z",
            "--no-renames",
            &base,
            "HEAD",
            "--",
        ],
        deadline,
    )
    .await?;
    let statuses = read(
        cwd,
        &[
            "diff",
            "--name-status",
            "-z",
            "--no-renames",
            &base,
            "HEAD",
            "--",
        ],
        deadline,
    )
    .await?;
    let letters: std::collections::HashMap<String, char> = parse_name_status(&statuses)
        .into_iter()
        .map(|(letter, path)| (path, letter))
        .collect();

    let mut files: Vec<DiffFile> = parse_numstat_rows(&numstat)
        .into_iter()
        .map(|(path, added, removed)| {
            let status = match (added, letters.get(&path)) {
                (None, _) => "binary",
                (_, Some('A')) => "added",
                (_, Some('D')) => "deleted",
                _ => "modified",
            };
            DiffFile {
                path,
                added: added.unwrap_or(0),
                removed: removed.unwrap_or(0),
                status,
            }
        })
        .collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let truncated = files.len() > MAX_FILES;
    files.truncate(MAX_FILES);

    Some(RunDiff {
        v: 1,
        base,
        head,
        files,
        truncated,
    })
}

/// The unified diff of one file of `diff`, or `None` when `path` is not one of its files or git
/// fails. The path is validated against the list and goes to git only after `--`, as a literal.
async fn file_text_in(
    cwd: &FsPath,
    diff: &RunDiff,
    path: &str,
    deadline: Instant,
) -> Option<FileDiffText> {
    if !diff.files.iter().any(|file| file.path == path) {
        return None;
    }
    let spec = literal(path);
    let mut text = read(
        cwd,
        &[
            "diff",
            "--no-ext-diff",
            "--no-color",
            "--no-renames",
            &diff.base,
            "HEAD",
            "--",
            &spec,
        ],
        deadline,
    )
    .await?;
    let truncated = text.len() > MAX_FILE_BYTES;
    if truncated {
        let mut end = MAX_FILE_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str(TRUNCATED_MARK);
    }
    Some(FileDiffText { text, truncated })
}

/// Where the run stands and which branch it is measured against.
struct RunSite {
    cwd: Option<String>,
    project_id: Option<String>,
}

async fn load_site(pool: &sqlx::SqlitePool, run_id: i64) -> Result<Option<RunSite>, sqlx::Error> {
    let row = sqlx::query_as::<_, (Option<String>, Option<String>)>(
        "SELECT cwd, project_id FROM runs WHERE id = ?",
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(cwd, project_id)| RunSite { cwd, project_id }))
}

/// The branch the run's project lands on, else `master` or `main` if `cwd` has one.
async fn target_branch(
    pool: &sqlx::SqlitePool,
    site: &RunSite,
    cwd: &FsPath,
    deadline: Instant,
) -> Option<String> {
    if let Some(project_id) = site.project_id.as_deref()
        && let Ok(reading) =
            crate::execution::land::integration_branch_reading(pool, project_id, deadline).await
    {
        use crate::execution::land::IntegrationBranch::{Declared, Derived};
        if let Declared { branch } | Derived { branch } = reading {
            return Some(branch);
        }
    }
    for candidate in ["master", "main"] {
        if git_exec::branch_exists(cwd, candidate, deadline)
            .await
            .unwrap_or(false)
        {
            return Some(candidate.to_owned());
        }
    }
    None
}

/// What the run changed. `Ok(None)` is a run that does not exist; every git problem is an empty
/// list instead.
pub async fn run_diff(
    pool: &sqlx::SqlitePool,
    run_id: i64,
) -> Result<Option<RunDiff>, sqlx::Error> {
    let Some(site) = load_site(pool, run_id).await? else {
        return Ok(None);
    };
    Ok(Some(
        diff_of_site(pool, &site)
            .await
            .unwrap_or_else(RunDiff::empty),
    ))
}

async fn diff_of_site(pool: &sqlx::SqlitePool, site: &RunSite) -> Option<RunDiff> {
    let cwd = FsPath::new(site.cwd.as_deref().filter(|cwd| !cwd.is_empty())?);
    if !cwd.is_dir() {
        return None;
    }
    let deadline = Instant::now() + GIT_BUDGET;
    let target = target_branch(pool, site, cwd, deadline).await?;
    diff_in(cwd, &target, deadline).await
}

/// One file's diff of the run. `Ok(None)` when the run does not exist or `path` is not among its
/// listed files.
pub async fn run_diff_file(
    pool: &sqlx::SqlitePool,
    run_id: i64,
    path: &str,
) -> Result<Option<FileDiffText>, sqlx::Error> {
    let Some(site) = load_site(pool, run_id).await? else {
        return Ok(None);
    };
    let Some(diff) = diff_of_site(pool, &site).await else {
        return Ok(None);
    };
    let Some(cwd) = site.cwd.as_deref() else {
        return Ok(None);
    };
    let deadline = Instant::now() + GIT_BUDGET;
    Ok(file_text_in(FsPath::new(cwd), &diff, path, deadline).await)
}

/// `GET /runs/{id}/diff`.
pub async fn get_run_diff(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<RunDiff>, StatusCode> {
    run_diff(&state.pool, id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

/// `?path=` of `GET /runs/{id}/diff/file`.
#[derive(Deserialize)]
pub struct DiffFileQuery {
    pub path: Option<String>,
}

/// `GET /runs/{id}/diff/file?path=`: the unified text, `X-Truncated: 1` when it was cut.
pub async fn get_run_diff_file(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<DiffFileQuery>,
) -> Result<Response, StatusCode> {
    let path = query
        .path
        .filter(|path| !path.is_empty())
        .ok_or(StatusCode::BAD_REQUEST)?;
    let diff = run_diff_file(&state.pool, id, &path)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let mut response = (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        diff.text,
    )
        .into_response();
    if diff.truncated {
        response
            .headers_mut()
            .insert("X-Truncated", HeaderValue::from_static("1"));
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::git_exec::testkit::{RepoSpec, committed_repo};
    use axum::Router;
    use axum::body::Body;
    use axum::http::Request;
    use axum::routing::get;
    use tower::ServiceExt;

    fn git(dir: &FsPath, args: &[&str]) {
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
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    /// `master` holds `seed.txt` and `gone.txt`; branch `work` parts from it and modifies one,
    /// deletes one, adds a text file and a binary one; then `master` moves on with `later.txt`.
    fn forked_repo(dir: &FsPath) {
        committed_repo(
            dir,
            &RepoSpec {
                branch: Some("master"),
                autocrlf_false: true,
            },
        );
        std::fs::write(dir.join("gone.txt"), "bye\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", "gone"]);
        git(dir, &["checkout", "-q", "-b", "work"]);
        std::fs::write(dir.join("seed.txt"), "seed\nmore\n").unwrap();
        std::fs::write(dir.join("new.txt"), "a\nb\nc\n").unwrap();
        std::fs::write(dir.join("blob.bin"), [0u8, 1, 2, 0, 255]).unwrap();
        std::fs::remove_file(dir.join("gone.txt")).unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", "work"]);
        git(dir, &["checkout", "-q", "master"]);
        std::fs::write(dir.join("later.txt"), "later\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", "later"]);
        git(dir, &["checkout", "-q", "work"]);
    }

    #[tokio::test]
    async fn the_diff_lists_each_file_against_the_merge_base_with_its_status() {
        let dir = tempfile::tempdir().unwrap();
        forked_repo(dir.path());

        let diff = diff_in(dir.path(), "master", deadline()).await.unwrap();

        let listed: Vec<_> = diff
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.added, f.removed, f.status))
            .collect();
        assert_eq!(
            listed,
            vec![
                ("blob.bin", 0, 0, "binary"),
                ("gone.txt", 0, 1, "deleted"),
                ("new.txt", 3, 0, "added"),
                ("seed.txt", 1, 0, "modified"),
            ],
            "`later.txt` landed on master after the fork and is not the run's"
        );
        assert!(!diff.truncated);
        assert_eq!(diff.v, 1);
        assert_eq!((diff.total_added(), diff.total_removed()), (4, 1));
        assert_eq!(diff.base.len(), diff.head.len());
        assert_ne!(diff.base, diff.head);
    }

    #[tokio::test]
    async fn a_file_outside_the_list_is_refused_and_one_inside_yields_unified_text() {
        let dir = tempfile::tempdir().unwrap();
        forked_repo(dir.path());
        let diff = diff_in(dir.path(), "master", deadline()).await.unwrap();

        assert!(
            file_text_in(dir.path(), &diff, "later.txt", deadline())
                .await
                .is_none()
        );
        assert!(
            file_text_in(dir.path(), &diff, "../seed.txt", deadline())
                .await
                .is_none()
        );
        let text = file_text_in(dir.path(), &diff, "seed.txt", deadline())
            .await
            .unwrap();
        assert!(!text.truncated);
        assert!(text.text.contains("+more"), "{}", text.text);
        assert!(text.text.starts_with("diff --git"), "{}", text.text);
    }

    #[tokio::test]
    async fn more_than_the_file_limit_lists_the_first_ones_and_says_truncated() {
        let dir = tempfile::tempdir().unwrap();
        committed_repo(
            dir.path(),
            &RepoSpec {
                branch: Some("master"),
                autocrlf_false: true,
            },
        );
        git(dir.path(), &["checkout", "-q", "-b", "work"]);
        for i in 0..MAX_FILES + 5 {
            std::fs::write(dir.path().join(format!("f{i:04}.txt")), "x\n").unwrap();
        }
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-q", "-m", "many"]);

        let diff = diff_in(dir.path(), "master", deadline()).await.unwrap();

        assert_eq!(diff.files.len(), MAX_FILES);
        assert!(diff.truncated);
        assert_eq!(diff.files[0].path, "f0000.txt");
    }

    #[tokio::test]
    async fn a_diff_over_the_byte_limit_is_cut_with_a_last_line_and_flagged() {
        let dir = tempfile::tempdir().unwrap();
        committed_repo(
            dir.path(),
            &RepoSpec {
                branch: Some("master"),
                autocrlf_false: true,
            },
        );
        git(dir.path(), &["checkout", "-q", "-b", "work"]);
        let big = "é line of text\n".repeat(MAX_FILE_BYTES / 10);
        std::fs::write(dir.path().join("big.txt"), big).unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-q", "-m", "big"]);
        let diff = diff_in(dir.path(), "master", deadline()).await.unwrap();

        let text = file_text_in(dir.path(), &diff, "big.txt", deadline())
            .await
            .unwrap();

        assert!(text.truncated);
        assert!(text.text.ends_with("… truncated"));
        assert!(text.text.len() <= MAX_FILE_BYTES + TRUNCATED_MARK.len());
    }

    #[tokio::test]
    async fn a_folder_that_is_not_a_repository_or_has_no_target_yields_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(diff_in(dir.path(), "master", deadline()).await.is_none());
        let repo = tempfile::tempdir().unwrap();
        forked_repo(repo.path());
        assert!(
            diff_in(repo.path(), "no-such-branch", deadline())
                .await
                .is_none()
        );
    }

    #[test]
    fn numstat_rows_and_name_status_entries_parse_with_binary_and_odd_names() {
        let rows = parse_numstat_rows("1\t2\ta b.txt\0-\t-\tx.bin\0garbage\0");
        assert_eq!(
            rows,
            vec![
                ("a b.txt".to_owned(), Some(1), Some(2)),
                ("x.bin".to_owned(), None, None),
            ]
        );
        assert_eq!(
            parse_name_status("A\0a b.txt\0D\0c.txt\0"),
            vec![('A', "a b.txt".to_owned()), ('D', "c.txt".to_owned())]
        );
    }

    async fn seed_run(pool: &sqlx::SqlitePool, cwd: Option<&str>) -> i64 {
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, cwd, created_at)
             VALUES ('a run', 'running', 'worktree', ?, '2026-12-16T00:00:00Z')",
        )
        .bind(cwd)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    fn router(state: AppState) -> Router {
        Router::new()
            .route("/runs/{id}/diff", get(get_run_diff))
            .route("/runs/{id}/diff/file", get(get_run_diff_file))
            .with_state(state)
    }

    async fn call(app: &Router, uri: &str) -> (StatusCode, axum::http::HeaderMap, String) {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, headers, String::from_utf8_lossy(&body).into_owned())
    }

    #[tokio::test]
    async fn the_routes_answer_the_wire_shape_and_never_five_hundred_for_git() {
        let (state, _) = crate::execution::runs::testkit::test_state_with_runner(
            None,
            crate::state::DEFAULT_RUN_TIMEOUT,
        )
        .await;
        let pool = state.pool.clone();
        let app = router(state);
        let dir = tempfile::tempdir().unwrap();
        forked_repo(dir.path());
        let with_repo = seed_run(&pool, dir.path().to_str()).await;
        let no_cwd = seed_run(&pool, None).await;
        let missing_dir = seed_run(&pool, Some("Z:/definitely/not/here")).await;

        let (status, _, body) = call(&app, &format!("/runs/{with_repo}/diff")).await;
        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["v"], 1);
        assert_eq!(json["truncated"], false);
        assert_eq!(json["files"].as_array().unwrap().len(), 4);
        assert_eq!(json["files"][2]["path"], "new.txt");
        assert_eq!(json["files"][2]["status"], "added");

        for id in [no_cwd, missing_dir] {
            let (status, _, body) = call(&app, &format!("/runs/{id}/diff")).await;
            assert_eq!(status, StatusCode::OK);
            let json: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(json["files"], serde_json::json!([]));
            assert_eq!(json["truncated"], false);
        }

        let (status, _, _) = call(&app, "/runs/999999/diff").await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, headers, text) =
            call(&app, &format!("/runs/{with_repo}/diff/file?path=new.txt")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            headers[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/plain")
        );
        assert!(headers.get("X-Truncated").is_none());
        assert!(text.contains("+a\n+b\n+c"), "{text}");

        let (status, _, _) =
            call(&app, &format!("/runs/{with_repo}/diff/file?path=later.txt")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "not in `files`");
        let (status, _, _) = call(&app, "/runs/999999/diff/file?path=new.txt").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
