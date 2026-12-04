//! Validated GitHub identifier types and project repository discovery.

use super::*;

/// A repository, as `owner/name`.
///
/// Its own type because a bare `--repo=name` would make the CLI fall back to the checkout's own
/// remote, a different repository, with no error.
///
/// An argv guard and a shape check, not an existence check: GitHub is the authority on which
/// repositories exist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Repo(String);

impl Repo {
    pub fn new(value: &str) -> Result<Self, String> {
        let value = argv_safe(value, "repository")?;
        match value.split_once('/') {
            Some((owner, name)) if !owner.is_empty() && !name.is_empty() && !name.contains('/') => {
                Ok(Self(value))
            }
            _ => Err(format!("a repository must be spelled owner/name: {value}")),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// PURE: the repository a git remote URL names, when the remote is one of GitHub's.
    ///
    /// The single spelling of this translation (the step after `GET /projects/detect` reads
    /// `origin`), so the wizard and this route cannot disagree about which repository a project is.
    ///
    /// `None` for every remote this cannot read (GitLab, a local folder, a `github.com` URL naming
    /// no repository); callers must not flatten that into an error.
    ///
    /// `github.com` only: the daemon's `gh` is configured for the public host, so an Enterprise
    /// host would yield a repository the CLI then fails to reach.
    pub fn from_remote_url(url: &str) -> Option<Self> {
        const GITHUB_HOST: &str = "github.com";

        let url = url.trim();
        let (authority, path) = match url.split_once("://") {
            // `https://github.com/owner/name.git`, `ssh://git@github.com/owner/name`.
            Some((_, rest)) => rest.split_once('/')?,
            // The scp-like spelling git writes for `git@github.com:owner/name.git`: no scheme, and
            // the path hangs off a colon rather than a slash. Split before any `@` is stripped, so
            // that a path containing one cannot be mistaken for userinfo.
            None => url.split_once(':')?,
        };
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        let host = host.split_once(':').map_or(host, |(host, _)| host);
        if !host.eq_ignore_ascii_case(GITHUB_HOST) {
            return None;
        }

        let path = path.trim_matches('/');
        let path = path.strip_suffix(".git").unwrap_or(path);
        // `Repo::new` still decides: this finds the candidate, the type admits it.
        Repo::new(path).ok()
    }
}

/// Which repository a registered project's `origin` points at, or why there is no answer.
///
/// Every arm but the first is an ordinary state, not an error, hence a value rather than a
/// `Result`. The arms are separate because the advice differs: a project in `off` mode wants a mode
/// change, a missing root wants a folder, no `origin` wants a remote, and a non-GitHub project
/// wants nothing. *I looked and there is none* and *I could not look* must never arrive as the
/// same word.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProjectRepo {
    /// `origin` is a GitHub repository, and this is it.
    ///
    /// Carries the URL as well as the slug: the slug is what a read is sent, the URL is what a
    /// person checks it against.
    Known { repo: Repo, remote: String },
    /// The project is on the roster with no folder named.
    ///
    /// The state of a project in `off` mode (`set_project_mode` clears the root), not a broken row.
    NoRoot,
    /// A folder is named and it is not there.
    ///
    /// Distinct from [`ProjectRepo::NoRoot`]: the folder has moved or been deleted.
    RootMissing { root: String },
    /// The folder is there and git does not keep anything in it.
    ///
    /// `set_project_mode` only insists on a repository for `active`, so this state is allowed.
    NotARepository { root: String },
    /// A repository with no `origin`.
    ///
    /// A local-only project is still a project.
    NoRemote { root: String },
    /// There is an `origin` and it is not a GitHub repository.
    ///
    /// Carries the URL, since that is the whole content of this answer.
    NotGithub { remote: String },
}

/// Which repository a project's `origin` points at.
///
/// The one production path from a project id to a `Repo` (not `vcs::resolve_repo`, which returns
/// the shared lock's folder).
///
/// The remote is read with [`crate::execution::git_exec::origin_and_head`], the reader
/// `GET /projects/detect` uses; its `head` is discarded to keep one reader of `origin`.
///
/// `Ok(None)` is a project the roster has never heard of, and `Err` is the database failing.
/// Everything else the filesystem or git can say is an arm of [`ProjectRepo`].
pub async fn project_repo(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    deadline: std::time::Instant,
) -> Result<Option<ProjectRepo>, sqlx::Error> {
    // Asked separately: `project_root` returns `None` both for no folder (200) and an unknown project (404).
    let known: Option<String> =
        sqlx::query_scalar("SELECT project_id FROM autopilot_state WHERE project_id = ?")
            .bind(project_id)
            .fetch_optional(pool)
            .await?;
    if known.is_none() {
        return Ok(None);
    }

    let Some(root) = crate::inspect::project_root(pool, project_id).await? else {
        return Ok(Some(ProjectRepo::NoRoot));
    };

    let path = std::path::PathBuf::from(&root);
    if !path.is_dir() {
        return Ok(Some(ProjectRepo::RootMissing { root }));
    }
    // `.exists()` not `.is_dir()`: in a linked worktree `.git` is a FILE.
    if !path.join(".git").exists() {
        return Ok(Some(ProjectRepo::NotARepository { root }));
    }

    let (remote, _head) = crate::execution::git_exec::origin_and_head(&path, deadline).await;
    let Some(remote) = remote else {
        return Ok(Some(ProjectRepo::NoRemote { root }));
    };

    Ok(Some(match Repo::from_remote_url(&remote) {
        Some(repo) => ProjectRepo::Known { repo, remote },
        None => ProjectRepo::NotGithub { remote },
    }))
}

/// A branch name this module is willing to put on a `gh` command line.
///
/// Not `vcs::Branch`: that guards git's argv and this guards `gh`'s, and the two need not stay identical.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Branch(String);

impl Branch {
    pub fn new(value: &str) -> Result<Self, String> {
        argv_safe(value, "branch name").map(Self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A workflow, named as `gh workflow run` accepts one: a display name, a file name, or an id.
///
/// Whitespace is allowed (`CI Build`; this is one argv element). A leading `-` is refused on
/// purpose, so that no caller value can act as an option even if a `--` moves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkflowName(String);

impl WorkflowName {
    pub fn new(value: &str) -> Result<Self, String> {
        let value = single_line(value, "workflow name", 255)?;
        if value.starts_with('-') {
            return Err(format!("a workflow name may not start with '-': {value}"));
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A pull request title. GitHub's own ceiling is 256 characters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Title(String);

impl Title {
    pub fn new(value: &str) -> Result<Self, String> {
        single_line(value, "title", 256).map(Self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The body of a pull request or a comment: the only free text this module puts on a command line.
///
/// Newlines and tabs pass, other control characters do not. It reaches argv only inside
/// `--body=<value>`, so it cannot become an option. The ceiling is GitHub's own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Body(String);

impl Body {
    pub fn new(value: &str) -> Result<Self, String> {
        let value = value.trim();
        if value.is_empty() {
            return Err("a body may not be empty".to_owned());
        }
        if value
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
        {
            return Err("a body may not contain control characters".to_owned());
        }
        if value.chars().count() > 65_536 {
            return Err("a body may not be longer than 65536 characters".to_owned());
        }
        Ok(Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A workflow run's id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunId(String);

impl RunId {
    pub fn new(value: &str) -> Result<Self, String> {
        numeric(value, "run id").map(Self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A pull request's number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PrNumber(String);

impl PrNumber {
    pub fn new(value: &str) -> Result<Self, String> {
        numeric(value, "pull request number").map(Self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An issue's number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IssueNumber(String);

impl IssueNumber {
    pub fn new(value: &str) -> Result<Self, String> {
        numeric(value, "issue number").map(Self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}
