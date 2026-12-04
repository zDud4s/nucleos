//! Repository identity and resolution for VCS requests.

use super::*;

/// Who is asking, which decides whether the request needs a human's sign-off before it may queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    Human,
    // A person's own editor session, asking through its safety hook (`hooks::session_git_decision`).
    // Distinct from `Human` (someone clicked in the app): a `shell` row means a person's agent tried
    // to act and was redirected to the queue. The Tauri app is `Human`, not this.
    Shell,
    /// The daemon acting on the owner's standing order — the post-merge gate's revert, which exists
    /// because the owner turned `revert_on_red` on, and the resolver handing over a conflict
    /// resolution it finished on its own (`resolver::land_finished` through `land::submit`), which
    /// carries the consent the original merge was queued with. Either way the request needs no
    /// approval of its own.
    Daemon,
    /// A project automation acting on the rule the owner switched on (`automations::dispatch`).
    /// Stored as `daemon`, because that is what it is — the daemon on a standing order of the owner —
    /// and the `origin` column's CHECK knows five words; the rule's name goes to
    /// `vcs_requests.automation_rule` ([`Origin::automation_rule`]).
    Automation {
        rule: String,
    },
    Run(i64),
    // Not constructed yet: reserved for jobs that submit requests of their own.
    Job(i64),
}
impl Origin {
    /// The exact spelling the `origin` column's CHECK constraint accepts — do not invent others.
    pub(super) fn as_str(&self) -> &'static str {
        match self {
            Origin::Human => "human",
            Origin::Shell => "shell",
            Origin::Daemon | Origin::Automation { .. } => "daemon",
            Origin::Run(_) => "run",
            Origin::Job(_) => "job",
        }
    }

    /// Human and shell requests carry their own approval; run and job requests are autonomous and
    /// have not been approved by anything yet.
    pub(super) fn needs_approval(&self) -> bool {
        matches!(self, Origin::Run(_) | Origin::Job(_))
    }

    /// Whether this origin may queue `op`. The daemon-only kinds (`DAEMON_OP_KINDS`) are refused to
    /// the autonomous origins: a run or a job asking for a revert would be an agent undoing a merge.
    pub(super) fn may_queue(&self, op: &Op) -> bool {
        !(matches!(self, Origin::Run(_) | Origin::Job(_)) && DAEMON_OP_KINDS.contains(&op.kind()))
    }

    /// `run_id` is populated only for `Origin::Run`. A job id written into a column named
    /// `run_id` would silently mislabel it as a run — job ids and run ids come from different
    /// sequences and would collide (see `worktree::Owner::feed_run_id`'s doc comment for the same
    /// mistake made once already).
    pub(super) fn run_id(&self) -> Option<i64> {
        match self {
            Origin::Run(id) => Some(*id),
            _ => None,
        }
    }

    /// The automation rule that queued the request, for `vcs_requests.automation_rule`.
    pub fn automation_rule(&self) -> Option<&str> {
        match self {
            Origin::Automation { rule } => Some(rule),
            _ => None,
        }
    }
}
/// A project resolved to the repository it names, with the key the queue locks on. Private fields
/// with one production constructor, so `key` and `root` cannot disagree (lock one repo, run git in
/// another).
#[derive(Debug, Clone)]
pub struct ResolvedRepo {
    pub(super) project_id: String,
    pub(super) root: String,
    pub(super) key: String,
}
impl ResolvedRepo {
    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    pub fn root(&self) -> &str {
        &self.root
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    /// Tests build repositories that do not exist on disk: what most of them exercise is the SQL,
    /// and making each one create a real git repository would test git twice and slow the suite.
    /// `resolve_repo` is the only constructor compiled into the daemon.
    #[cfg(any(test, feature = "testkit"))]
    pub fn synthetic(project_id: &str, root: &str, key: &str) -> Self {
        Self {
            project_id: project_id.to_owned(),
            root: root.to_owned(),
            key: key.to_owned(),
        }
    }
}
/// Why a project could not be resolved to a repository.
#[derive(Debug)]
pub enum ResolveError {
    UnknownProject,
    NotARepository(String),
    Database(sqlx::Error),
}

// No `Display`: the one consumer, `http.rs`, destructures every arm and formats the inner value
// itself, so a `Display` here would be dead code that clippy cannot see — trait impls are exempt
// from dead-code analysis. Whoever gains a caller that wants to print one whole writes it then.

/// The project a directory belongs to, for a caller that knows only where it is standing.
/// Matches on the repository (`--git-common-dir`), not the path, so a linked worktree outside the
/// project root still resolves; the parent of the common dir is the root (not valid for bare repos).
pub async fn project_for_worktree(
    pool: &sqlx::SqlitePool,
    worktree_root: &std::path::Path,
    deadline: std::time::Instant,
) -> Result<String, String> {
    let key = crate::execution::git_exec::repo_key(worktree_root, deadline).await?;
    let main_root = std::path::Path::new(&key)
        .parent()
        .ok_or_else(|| format!("{key} has no parent, so it names no working tree"))?
        .to_owned();

    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT project_id, project_root FROM autopilot_state WHERE project_root IS NOT NULL
         ORDER BY project_id",
    )
    .fetch_all(pool)
    .await
    .map_err(|error| format!("could not read the project roster: {error}"))?;

    for (project_id, root) in &rows {
        // Canonicalised on both sides rather than compared as written. `canonical` returns a Windows
        // verbatim path and a recorded root is whatever a person typed, so the two spellings reach
        // one directory and compare unequal. A root that no longer exists fails to canonicalise and
        // is skipped, so one stale roster row does not stop the rest.
        if let Ok(canonical_root) =
            crate::execution::git_exec::canonical(std::path::Path::new(root)).await
            && std::path::Path::new(&canonical_root) == main_root
        {
            return Ok(project_id.clone());
        }
    }

    Err(format!(
        "no project on the roster is rooted at {} — the queue takes work for projects it knows, and \
         a project in `off` mode has its root cleared, so that is the first thing to check",
        main_root.display()
    ))
}
/// The single production path from a project id to a repository the queue may lock.
pub async fn resolve_repo(
    pool: &sqlx::SqlitePool,
    project_id: &str,
) -> Result<ResolvedRepo, ResolveError> {
    let root = crate::inspect::project_root(pool, project_id)
        .await
        .map_err(ResolveError::Database)?
        .ok_or(ResolveError::UnknownProject)?;
    let deadline = std::time::Instant::now() + crate::execution::git_exec::OPERATION_TIMEOUT;
    let key = crate::execution::git_exec::repo_key(std::path::Path::new(&root), deadline)
        .await
        .map_err(ResolveError::NotARepository)?;

    Ok(ResolvedRepo {
        project_id: project_id.to_owned(),
        root,
        key,
    })
}
