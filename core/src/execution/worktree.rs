use crate::feed;
use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

mod checkpoint_guard;
mod checkpoint_message;
use checkpoint_message::fallback_checkpoint_message;
pub use checkpoint_message::{CheckpointContext, checkpoint_message, is_checkpoint_message};
mod gc;
mod links;
mod rearm;
mod registry;
mod sandbox_checkpoint;
mod tree_state;
pub(crate) use tree_state::{StaleMerge, abort_stale_merge, snapshot_worktree};
use tree_state::{is_worktree_root, operation_in_progress};

pub use gc::*;
pub use rearm::*;
pub use registry::*;
pub use sandbox_checkpoint::*;

pub const GC_BACKOFF: &[Duration] = &[
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(25),
];

/// Bounds the amount of unseen work autonomous cleanup will commit at once.
/// 256 MiB accommodates normal source trees and generated assets without silently preserving an
/// unexpectedly large build output; larger worktrees are left in place for explicit inspection.
const DEFAULT_PRESERVATION_BYTE_CEILING: u64 = 256 * 1024 * 1024;

pub struct WorktreeInfo {
    pub path: PathBuf,
    pub branch: String,
    /// The commit this tree was born on.
    ///
    /// `Option`, and a failure to read it does **not** fail provisioning: the worktree exists and
    /// the work can carry on. What is lost is the base collision measures against, and the reader
    /// sees `not measured` instead of a `clean` nobody computed.
    pub base_sha: Option<String>,
}

pub fn worktree_root(project_root: &Path) -> PathBuf {
    // A test's keyed override wins over the env var; a release build compiles none of this.
    #[cfg(any(test, feature = "testkit"))]
    {
        if let Some(root) = keyed_worktree_root(project_root) {
            return root;
        }
    }
    if let Some(root) = std::env::var_os("NUCLEOS_WORKTREE_ROOT") {
        return PathBuf::from(root);
    }

    default_tree_root(project_root)
}

/// The default root inside the project, ignoring any override; swept even when one is set.
fn nested_worktree_root(project_root: &Path) -> PathBuf {
    project_root.join(ARTIFACTS_DIR).join("worktrees")
}

/// The default tree root: `<parent of the project>/.nucleos-trees/<project>`, a directory outside
/// every checkout (D11). A tree inside the owner's checkout is reachable from anything that can
/// read the checkout; one beside it is not. `run-N` folders are created under this root.
///
/// Forward slashes only come into play where a path is written into a git config
/// (see `sandbox::repo`), never here.
pub fn default_tree_root(project_root: &Path) -> PathBuf {
    let parent = project_root
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(std::env::temp_dir, Path::to_path_buf);
    let name = project_root
        .file_name()
        .map_or_else(|| "project".into(), |n| n.to_os_string());
    parent.join(".nucleos-trees").join(name)
}

/// Refuses a tree root a build cannot live under: one with a space in it, or a relative one.
///
/// A relative root is resolved twice, against two different directories: `git -C project_root`
/// places the worktree under the project, while every later `tokio::fs` call on the stored path
/// resolves against the daemon's own working directory. Removal refuses a path it cannot place,
/// so allowing one would create a worktree that can never be cleaned up.
pub fn check_root(root: &Path) -> io::Result<()> {
    if root.to_string_lossy().contains(' ') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "worktree root path contains a space — set NUCLEOS_WORKTREE_ROOT to a space-free path (cargo builds fail to link under spaced paths)",
        ));
    }
    if !root.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "worktree root path is relative ({}) — set NUCLEOS_WORKTREE_ROOT to an absolute path",
                root.display()
            ),
        ));
    }
    Ok(())
}

/// Where `worktree_root` used to point, before this default moved inside the project: a SIBLING of
/// the project root, `<parent>/nucleos-worktrees/<project>`.
///
/// Kept, and swept alongside the current default by `orphaned_worktrees`, because a daemon that
/// created a worktree here before the move is not retroactively told about it — a directory left at
/// this address must stay collectable for ever, or every tree already sitting there on a real
/// machine becomes an orphan nothing will ever find.
///
/// Deliberately **not** gated on `NUCLEOS_WORKTREE_ROOT`: an override says where a NEW worktree is
/// created, not where an old one predating the override might still be. Ignoring it here is what
/// keeps the sweep finding the legacy location under an override too.
fn legacy_worktree_root(project_root: &Path) -> PathBuf {
    let parent = project_root.parent().unwrap_or_else(|| Path::new(""));
    let project_name = project_root.file_name().unwrap_or_default();
    parent.join("nucleos-worktrees").join(project_name)
}

fn git_bin() -> String {
    std::env::var("NUCLEOS_GIT_BIN").unwrap_or_else(|_| "git".into())
}

/// Every git invocation in this module goes through here.
///
/// `core.fsmonitor` is a COMMAND STRING read from the repository git is pointed at, and these
/// commands run inside project roots the daemon does not control — so a target repository can name
/// a program that the daemon then executes as itself. Measured on git 2.50.1: `worktree add` runs
/// it exactly once; `worktree prune`, `worktree remove` and `branch -d` do not, today. The flag
/// goes on all of them anyway, because which commands refresh the index is a git implementation
/// detail a later version may widen, and a guarantee that has to be re-derived per command is one
/// that quietly stops holding.
///
/// The diff-side command strings `inspect.rs` disables (`diff.external`, a `textconv` filter) are
/// deliberately absent: nothing here produces a diff, and carrying flags that cannot apply would
/// advertise a protection that was never at issue in this module.
///
/// It also carries [`crate::execution::git_exec::QUEUE_MARKER`]. `merge_branch` and `catch_up` run real merges
/// in `job-*`/`item-*` checkouts, and with an absolute `core.hooksPath` the repository's
/// `pre-merge-commit` guard sees them: without the marker it refuses every one, and each refusal
/// reads as a conflict. `git_exec::run_git` comes through here too, so this is the one place the
/// marker has to be set for every git process this crate starts.
pub fn git() -> tokio::process::Command {
    let mut command = tokio::process::Command::new(git_bin());
    command.arg("-c").arg("core.fsmonitor=");
    command.env(crate::execution::git_exec::QUEUE_MARKER, "1");
    command
}

/// Who a worktree belongs to.
///
/// A run owns its own tree; a job owns one that outlives each of its nodes, so several runs in
/// sequence can build on what the previous one left. Modelled as an enum rather than a `&str` so a
/// caller cannot invent a third kind that the migration's CHECK constraint would then reject at
/// runtime, in a write nobody is watching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    Run(i64),
    Job(i64),
    /// One item of a job, working in a tree of its own rather than in the job's.
    ///
    /// Keyed on `job_nodes.id` and never on the run — `spawn_node` rewrites `job_nodes.run_id` on
    /// every start, so a tree named after a run is renamed by the first retry and the retry then
    /// cannot find the tree it was meant to continue in. The item's id is written once and is the
    /// same name for the life of the item, which is what lets a retry, a resolution and a resume
    /// all arrive back at the same checkout.
    Item(i64),
    /// One worker of a controller's execution wave (perfil-de-velocidade spec §4.6), keyed on
    /// `wave_workers.id`.
    ///
    /// A slot owner and NEVER a worktree owner. A wave's units are checked out by the controller,
    /// by git directly (spec §4.2), and the `worktrees` CHECK refuses `'wave'` — that refusal is
    /// the rule, not a gap. It lives in this enum because `concurrency` keys slots on it, and a
    /// second owner type for one column would be two vocabularies for the same thing.
    Wave(i64),
}

impl Owner {
    pub fn kind(self) -> &'static str {
        match self {
            Owner::Run(_) => "run",
            Owner::Job(_) => "job",
            Owner::Item(_) => "item",
            Owner::Wave(_) => "wave",
        }
    }

    pub fn id(self) -> i64 {
        match self {
            Owner::Run(id) | Owner::Job(id) | Owner::Item(id) | Owner::Wave(id) => id,
        }
    }

    /// The directory name for this owner's worktree.
    ///
    /// For a run this is byte-identical to what `create` produced before this type existed, which is
    /// the point: no worktree already on disk becomes unrecognisable to `orphaned_worktrees`, which
    /// would leave it uncollectable forever.
    pub fn dir_name(self) -> String {
        format!("{}-{}", self.kind(), self.id())
    }

    /// The run a feed row about this worktree should be attributed to, if any.
    ///
    /// A job-owned worktree has no single run to blame, and writing a job id into `feed.run_id`
    /// would mislabel it as one — the ids come from different sequences and would collide silently.
    pub fn feed_run_id(self) -> Option<i64> {
        match self {
            Owner::Run(id) => Some(id),
            Owner::Job(_) | Owner::Item(_) | Owner::Wave(_) => None,
        }
    }

    /// The branch `create` opens for this owner's worktree.
    pub fn branch_name(self) -> String {
        format!("{BRANCH_PREFIX}{}", self.dir_name())
    }
}

/// The prefix every worktree branch this daemon creates carries. One constant because two callers
/// read the name apart: `create_at` writes it, and `run_behind_branch` takes it back off.
const BRANCH_PREFIX: &str = "nucleos/";

/// The run a worktree branch was opened for, if this daemon opened it.
///
/// **The branch name outlives the row that records who owns the tree, and that is why this exists
/// rather than a join.** A run that pauses for approval and resumes hands its worktree to a NEW run
/// id, and the `worktrees` row is rewritten to the successor — so anything that identified the tree
/// by its current owner loses the link to the run that created it. The branch is opened once, is
/// never renamed, and names that run for as long as the branch is around. Measured the hard way: a
/// conflict resolution whose inspection command was held for approval landed unmarked, so nothing
/// verified it before it was published.
///
/// A name an agent could write by hand is accepted, and the direction that fails in is the safe one:
/// claiming to be a resolution buys stricter checking, never less.
pub fn run_behind_branch(branch: &str) -> Option<i64> {
    branch
        .strip_prefix(BRANCH_PREFIX)?
        .strip_prefix("run-")?
        .parse()
        .ok()
}

pub async fn create(project_root: &Path, owner: Owner) -> io::Result<WorktreeInfo> {
    create_at(project_root, owner, None).await
}

/// `create_at`, for an owner whose name is the same every time it comes back.
///
/// **A stable name is what makes a tree findable and what makes creating one fail the second time.**
/// A run's name is minted with the run, so `create_at` meets a clean slate; an item's is its row's
/// id, so a retry, a resolution and a resume all arrive at a directory and a branch that may already
/// exist. Three states, and each needs a different answer:
///
/// 1. **The tree is there.** Reuse it. This is the ordinary retry, and it is the whole point of a
///    stable name: the rejected attempt's work is still in that checkout, and the gate output being
///    answered was measured against it.
/// 2. **The branch is there and the tree is not.** A crash between `git worktree add` and the row
///    that records it, or a tree removed while its branch stayed. Delete the branch and create.
///    Without this the item fails every thirty seconds for ever, on a name only it can use.
/// 3. **Neither.** `create_at`.
///
/// `git worktree prune` first, because git keeps administrative files for a checkout whose directory
/// was deleted from underneath it, and while they are there `worktree add` refuses the path.
pub async fn adopt_or_create_at(
    project_root: &Path,
    owner: Owner,
    base: Option<&str>,
) -> io::Result<WorktreeInfo> {
    let path = worktree_root(project_root).join(owner.dir_name());
    let branch = owner.branch_name();

    if path.join(".git").exists() {
        // Its base is what it was born on, and that is the row's business, not this one's — the
        // caller's `record` is an upsert on the same key and will not overwrite a base with a
        // fresher HEAD. Reporting HEAD here would be reporting where the tree STANDS as though it
        // were where the tree began, which is the reading collision measures against.
        return Ok(WorktreeInfo {
            path,
            branch,
            base_sha: None,
        });
    }

    let _ = git()
        .arg("-C")
        .arg(project_root)
        .arg("worktree")
        .arg("prune")
        .output()
        .await;

    match create_at(project_root, owner, base).await {
        Ok(info) => Ok(info),
        // A refusal before git ran (a spaced or relative root) says nothing about the branch.
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => Err(error),
        Err(error) => {
            if !local_branch_exists(project_root, &branch).await {
                return Err(error);
            }
            // The branch may carry commits nothing else holds: a checkpoint, or the commit the
            // orphan sweep made to preserve a tree before collecting it. Deleting it is only safe
            // when every one of its commits is already reachable from where the new tree starts;
            // otherwise the branch IS the work, and the tree is re-attached to it instead.
            let start = base.unwrap_or("HEAD");
            if is_ancestor(project_root, &branch, start).await {
                // Only try this once. `git branch -D` also refuses a branch some worktree is using,
                // which is the one case where deleting would take somebody else's checkout.
                let deleted = git()
                    .arg("-C")
                    .arg(project_root)
                    .arg("branch")
                    .arg("-D")
                    .arg(&branch)
                    .output()
                    .await;
                return match deleted {
                    Ok(output) if output.status.success() => {
                        create_at(project_root, owner, base).await
                    }
                    _ => Err(error),
                };
            }
            let attached = git()
                .arg("-C")
                .arg(project_root)
                .arg("worktree")
                .arg("add")
                .arg(&path)
                .arg(&branch)
                .output()
                .await?;
            if !attached.status.success() {
                let stderr = String::from_utf8_lossy(&attached.stderr);
                return Err(io::Error::other(format!(
                    "{error}; re-attaching {branch}, which carries unmerged work, failed too: {stderr}"
                )));
            }
            // Where it was born is no longer known, and HEAD is where it stands rather than where
            // it began — so no base, exactly as for an adopted tree.
            Ok(WorktreeInfo {
                path,
                branch,
                base_sha: None,
            })
        }
    }
}

/// Whether `refs/heads/<branch>` exists in `project_root`'s repository.
async fn local_branch_exists(project_root: &Path, branch: &str) -> bool {
    git()
        .arg("-C")
        .arg(project_root)
        .arg("show-ref")
        .arg("--verify")
        .arg("--quiet")
        .arg(format!("refs/heads/{branch}"))
        .output()
        .await
        .is_ok_and(|output| output.status.success())
}

/// Whether every commit of `ancestor` is reachable from `descendant`. A failure to answer is
/// `false`, which is the answer that keeps the branch.
async fn is_ancestor(project_root: &Path, ancestor: &str, descendant: &str) -> bool {
    git()
        .arg("-C")
        .arg(project_root)
        .arg("merge-base")
        .arg("--is-ancestor")
        .arg(ancestor)
        .arg(descendant)
        .output()
        .await
        .is_ok_and(|output| output.status.success())
}

/// `create`, on a named starting point instead of wherever the project's checkout happens to stand.
///
/// **One caller needs this and the reason is not convenience.** A conflict resolver's tree has to be
/// born on the merge's TARGET, and two things follow from that which follow from nothing else: the
/// conflict staged in it is exactly the one the queue met — a tree born on some other commit would
/// present a different conflict, or none — and the branch the resolver produces has the target's tip
/// as an ancestor, so landing it does not reopen the question it was made to settle.
///
/// `None` keeps git's own default, which is the project checkout's HEAD, and that is what every
/// other run wants: work starts from where the project is.
pub async fn create_at(
    project_root: &Path,
    owner: Owner,
    base: Option<&str>,
) -> io::Result<WorktreeInfo> {
    let root = worktree_root(project_root);
    check_root(&root)?;

    let name = owner.dir_name();
    let branch = owner.branch_name();
    let path = root.join(&name);
    tokio::fs::create_dir_all(&root).await?;

    // Hidden BEFORE `git worktree add` runs, and a failure to hide it fails the creation: a tree
    // that cannot be hidden must not exist. `git_exec::create_integration_worktree` is the other
    // creation site and carries the same guarantee.
    hide_root_if_nested(project_root, &root).await?;

    let mut command = git();
    command
        .arg("-C")
        .arg(project_root)
        .arg("worktree")
        .arg("add")
        .arg("-b")
        .arg(&branch)
        .arg(&path);
    // Last, because that is where `worktree add` takes its commit-ish, and only when one was asked
    // for — an empty argument here is not "the default", it is a ref that does not resolve.
    if let Some(base) = base {
        command.arg(base);
    }
    let output = command.output().await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "git worktree add failed: {stderr}"
        )));
    }

    links::link_shell_node_modules(project_root, &path).await;

    // Asked here rather than passed in from outside: this is the only place that knows where the
    // tree branched from. Handing the sha to `record` as a parameter would make both callers find
    // it their own way — and for jobs one already exists (`create_job` computes
    // `current_branch_sha`) while for runs there is nothing, which would bring back at the moment
    // of writing exactly the asymmetry the base exists to remove.
    //
    // `.ok()` and not `?`: the worktree exists and the work can carry on without a base. What is
    // lost is the yardstick collision measures against, and the reader sees `not measured` rather
    // than a `clean` nobody computed.
    let base_sha = head_sha(&path).await.ok();
    Ok(WorktreeInfo {
        path,
        branch,
        base_sha,
    })
}

/// Leaves `source` merged half-way into this worktree: markers in the files, MERGE_HEAD set.
///
/// **This is the inversion the resolver design turns on: the daemon stages the conflict, the agent
/// only resolves it.** The obvious shape — hand the agent the two branches and let it merge — cannot
/// work here, because any `git merge` an agent runs goes to the queue, and the queue is what just
/// refused that merge for conflicting. It would circle, and no wording in a prompt gets it out,
/// because the refusal is structural and correct. With the merge already staged, the agent does only
/// what any agent does: edits files and commits. No exception to the gate, and therefore no exception
/// for anybody to abuse.
///
/// It also buys the resolution's two-parent tip for free — a plain `git commit` on top of a staged
/// merge carries both parents, so the resolver cannot flatten the merge by accident, and
/// `git_exec::verify_resolution` refuses the deliberate ones.
///
/// **A clean merge is an error here, not a success.** It means the conflict was gone by the time the
/// resolver looked — other work landed in between — and there is nothing for an agent to resolve.
/// Launching one anyway would spend a session to produce a merge the queue can compute by itself.
///
/// Conflicted is told apart from broken by `ls-files --unmerged` rather than by the exit code, which
/// is 1 for both. A merge refused before it started — an unknown ref, a dirty tree — leaves no
/// unmerged paths, and staging nothing while reporting a staged conflict would put an agent in a
/// worktree with no work in it and no way to tell.
pub async fn stage_conflict(worktree: &Path, source: &str) -> io::Result<()> {
    match catch_up(worktree, source).await? {
        CatchUp::Conflicted => Ok(()),
        CatchUp::Clean => Err(io::Error::other(MergedCleanly {
            source: source.to_owned(),
        })),
    }
}

/// The marker [`stage_conflict`] carries inside its `io::Error` when the merge came out clean: the
/// conflict is gone, which is not a failure of the resolution. Callers tell it apart with
/// [`is_merged_cleanly`] instead of matching the message.
#[derive(Debug)]
pub struct MergedCleanly {
    pub source: String,
}

impl std::fmt::Display for MergedCleanly {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} merged cleanly, so there is no conflict left to resolve: the repository moved \
             between the escalation and now",
            self.source
        )
    }
}

impl std::error::Error for MergedCleanly {}

/// Whether `error` is the [`MergedCleanly`] marker of [`stage_conflict`].
pub fn is_merged_cleanly(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<MergedCleanly>())
}

/// What bringing a branch into a worktree came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatchUp {
    /// It merged, and the checkout now holds both sides of the work.
    Clean,
    /// It did not, and the conflict is **left staged** for whoever works here next.
    Conflicted,
}

/// Brings `source` into this checkout, leaving a conflict staged rather than aborting it.
///
/// The difference from [`merge_branch`] is why both exist, and it is about whose checkout it is.
/// Merging INTO the job's shared branch aborts on conflict, because that checkout belongs to the job
/// and the next item's merge needs it clean. Merging into an ITEM's own checkout leaves the
/// conflict, because that checkout belongs to the item and the conflict is precisely the work its
/// next run has to do.
///
/// A clean merge is a value here and an error in [`stage_conflict`], which is a caller asking a
/// different question: that one launches an agent whose only job is to resolve, so nothing to
/// resolve means it should not launch. This one catches an item's checkout up with the branch it
/// will be merged into, and no conflict is the good outcome.
///
/// Conflicted is told apart from broken by `ls-files --unmerged` rather than by the exit code, which
/// is 1 for both. A merge refused before it started — an unknown ref, a dirty tree — leaves no
/// unmerged paths, and reporting that as a staged conflict would put an agent in a checkout with no
/// work in it and no way to tell.
pub async fn catch_up(worktree: &Path, source: &str) -> io::Result<CatchUp> {
    let merged = git()
        .arg("-C")
        .arg(worktree)
        .arg("merge")
        // Never an editor: this runs with no terminal, and on the clean-merge path git would
        // otherwise wait for one that is never coming.
        .arg("--no-edit")
        .arg(source)
        .output()
        .await?;
    if merged.status.success() {
        return Ok(CatchUp::Clean);
    }

    let unmerged = git()
        .arg("-C")
        .arg(worktree)
        .arg("ls-files")
        .arg("--unmerged")
        .output()
        .await?;
    if !unmerged.status.success() || unmerged.stdout.is_empty() {
        // A merge refused after it started — a `pre-merge-commit` hook, a commit that failed —
        // leaves MERGE_HEAD and a staged tree behind with no conflict in it. That is not the staged
        // conflict this function promises, and leaving it would make the next merge here fail on
        // "you have not concluded your merge". Best effort, as in `merge_branch`; with no merge in
        // progress it is a no-op that fails harmlessly.
        let _ = git()
            .arg("-C")
            .arg(worktree)
            .arg("merge")
            .arg("--abort")
            .output()
            .await;
        let stderr = String::from_utf8_lossy(&merged.stderr);
        return Err(io::Error::other(format!(
            "merging {source} left no conflicted paths to resolve: {stderr}"
        )));
    }
    Ok(CatchUp::Conflicted)
}

/// Where a job's nodes hand work to each other, relative to the worktree they share.
///
/// Inside the worktree, not beside it. `classifier.rs` denies any write outside the run's cwd — the
/// class is `outside-workspace`, it is the classifier's first rule, and it is a hard `deny` with no
/// single-use grant to fall back on — and a node's cwd *is* the worktree. A sibling directory would
/// make the plan node's only output unwritable, so every job would fail at its first node, always.
pub const ARTIFACTS_DIR: &str = ".nucleos";

/// Adds `/ARTIFACTS_DIR/` to `repo_path`'s repository's exclude list, if it is not there already.
///
/// The exclusion goes in `info/exclude`, not the project's `.gitignore`: that file belongs to the
/// user and the entry would turn up in their diff.
///
/// It lands in the repository's **common** git directory, which is the one place git reads
/// `info/exclude` from. A linked worktree has a private git directory of its own, and writing there
/// looks right and excludes nothing — `info/` is on git's common list, so the per-worktree copy is
/// never consulted. The cost is that the entry is visible to every worktree of the repository
/// including the user's own checkout, and it is accepted: `.nucleos` is this daemon's own directory
/// name, the file is per-clone and unversioned.
///
/// The entry is anchored (`/.nucleos/`) so a directory of the same name deeper in the tree keeps
/// showing up in the user's status.
///
/// Shared between `prepare_artifacts` (hiding a job's own artifacts directory inside its worktree)
/// and `hide_root_if_nested` (hiding the worktree root inside the project) — one implementation
/// rather than two copies that could drift.
async fn exclude_artifacts_dir(repo_path: &Path) -> io::Result<()> {
    // Asked of git rather than assumed: in a linked worktree `.git` is a file, not a directory, so
    // `<repo_path>/.git/info/exclude` cannot be written to at all.
    let output = git()
        .arg("-C")
        .arg(repo_path)
        .arg("rev-parse")
        .arg("--git-common-dir")
        .output()
        .await?;
    add_artifacts_entry(&common_git_dir(repo_path, output)?)
}

/// [`exclude_artifacts_dir`] for a caller already on a blocking thread, which cannot await.
///
/// Workflow materialization is one (`workflows::materialize::sync`, always run inside
/// `spawn_blocking`): it writes `.nucleos/workflow/` into the project's own checkout, which no
/// worktree creation may ever have hidden — a project that never ran a job has no exclude entry
/// at all. The same git flags as [`git`], so a hostile repository config gets no further here.
pub fn exclude_artifacts_dir_blocking(repo_path: &Path) -> io::Result<()> {
    let output = std::process::Command::new(git_bin())
        .arg("-c")
        .arg("core.fsmonitor=")
        .env(crate::execution::git_exec::QUEUE_MARKER, "1")
        .arg("-C")
        .arg(repo_path)
        .arg("rev-parse")
        .arg("--git-common-dir")
        .output()?;
    add_artifacts_entry(&common_git_dir(repo_path, output)?)
}

/// The common git directory `rev-parse --git-common-dir` answered with, made absolute.
fn common_git_dir(repo_path: &Path, output: std::process::Output) -> io::Result<PathBuf> {
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "could not resolve the repository's common git directory: {stderr}"
        )));
    }
    // Older git answers relatively, and relative to the `-C` directory.
    let reported = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    Ok(if reported.is_absolute() {
        reported
    } else {
        repo_path.join(reported)
    })
}

/// Appends `/ARTIFACTS_DIR/` to `git_dir`'s `info/exclude` unless a line already says it.
///
/// Plain blocking file IO for both doors: the file is a few lines, and one implementation is what
/// keeps the async and the blocking door from ever writing two different entries.
fn add_artifacts_entry(git_dir: &Path) -> io::Result<()> {
    let info = git_dir.join("info");
    std::fs::create_dir_all(&info)?;
    let exclude = info.join("exclude");
    let entry = format!("/{ARTIFACTS_DIR}/");
    let mut contents = std::fs::read_to_string(&exclude).unwrap_or_default();
    if !contents.lines().any(|line| line.trim() == entry) {
        if !contents.is_empty() && !contents.ends_with('\n') {
            contents.push('\n');
        }
        contents.push_str(&entry);
        contents.push('\n');
        std::fs::write(&exclude, contents)?;
    }
    Ok(())
}

/// Hides `root` from `project_root`'s own git status — but only for the layout where `root` is
/// `<project_root>/.nucleos/worktrees` (the default `NUCLEOS_WORKTREE_ROOT`). The gate here,
/// `path_contains(project_root, root)`, only asks whether `root` sits somewhere under
/// `project_root`; the entry actually written by `exclude_artifacts_dir` is the FIXED anchor
/// `/.nucleos/`, never derived from `root`'s own path. Point `NUCLEOS_WORKTREE_ROOT` at some
/// other directory nested under `project_root` — say `<project_root>/somewhere-else` — and
/// `path_contains` is still true, the same `/.nucleos/` entry gets written, this still returns
/// `Ok`, and the tree is still NOT hidden: it shows up in `project_root`'s `git status` despite
/// the success. A `NUCLEOS_WORKTREE_ROOT` outside `project_root` entirely needs no exclusion at
/// all, and that case IS handled correctly — writing one anyway would touch a project the daemon
/// does not own the layout of.
///
/// Shared between `create_at` and `git_exec::create_integration_worktree`, the two places a
/// worktree comes into existence: both call this before their own `git worktree add`, and both
/// fail creation if it errors. Neither that failure path nor an `Ok` here proves the tree ended
/// up hidden outside the default layout — only that it did for the default one.
pub async fn hide_root_if_nested(project_root: &Path, root: &Path) -> io::Result<()> {
    if path_contains(project_root, root) {
        exclude_artifacts_dir(project_root).await?;
    }
    Ok(())
}

/// Creates a job's artifacts directory and hides it from git, returning its absolute path.
///
/// Excluded rather than merely untracked, because `preserve_uncommitted` runs `git add -A`. Left
/// visible, the handoff files would ride into the preservation commit — and count against
/// `DEFAULT_PRESERVATION_BYTE_CEILING`, where going over does not truncate the commit, it blocks
/// removal of the worktree. A node that commits its own work with `git add -A` would sweep them up
/// the same way.
pub async fn prepare_artifacts(worktree: &Path) -> io::Result<PathBuf> {
    let artifacts = worktree.join(ARTIFACTS_DIR);
    tokio::fs::create_dir_all(&artifacts).await?;
    exclude_artifacts_dir(worktree).await?;
    Ok(artifacts)
}

/// Unlinks every symlink and junction inside `root` without following any of them, and returns
/// how many it removed. `.git` is skipped. Any failure is an error: the caller must not go on to
/// delete a tree that still holds a link, because on Windows git deletes THROUGH a junction (a
/// `shell\node_modules` junctioned to the main checkout emptied the main one, 2026-10-11).
fn unlink_links(root: &Path) -> io::Result<usize> {
    let mut removed = 0;
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_name() == ".git" {
            continue;
        }
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_symlink() {
            #[cfg(windows)]
            let dir_link = {
                use std::os::windows::fs::FileTypeExt;
                kind.is_symlink_dir()
                    // A junction reports as a symlink; only a file symlink needs `remove_file`.
                    || !kind.is_symlink_file()
            };
            #[cfg(windows)]
            if dir_link {
                std::fs::remove_dir(&path)?;
            } else {
                std::fs::remove_file(&path)?;
            }
            #[cfg(not(windows))]
            std::fs::remove_file(&path)?;
            removed += 1;
        } else if kind.is_dir() {
            removed += unlink_links(&path)?;
        }
    }
    Ok(removed)
}

pub async fn try_remove_once(project_root: &Path, path: &Path) -> io::Result<()> {
    // Windows: `git worktree remove` follows the `shell\node_modules` junction and empties the
    // main checkout's folder. `rmdir` on a junction removes the link only, so it goes first;
    // `unlink_links` below stays as the net for every other link.
    #[cfg(windows)]
    rearm::unlink_node_modules_junction(path).await;
    // A missing directory has nothing to unlink; git decides what that means.
    if path.is_dir() {
        let tree = path.to_path_buf();
        let unlinked = tokio::task::spawn_blocking(move || unlink_links(&tree))
            .await
            .map_err(io::Error::other)?;
        if let Err(error) = unlinked {
            return Err(io::Error::other(format!(
                "refusing to remove {}: a link inside it could not be unlinked ({error})",
                path.display()
            )));
        }
    }
    let output = git()
        .arg("-C")
        .arg(project_root)
        .arg("worktree")
        .arg("remove")
        .arg("--force")
        .arg(path)
        .output()
        .await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "git worktree remove failed: {stderr}"
        )));
    }

    Ok(())
}

fn component_eq(left: &std::path::Component<'_>, right: &std::path::Component<'_>) -> bool {
    if cfg!(windows) {
        left.as_os_str().eq_ignore_ascii_case(right.as_os_str())
    } else {
        left == right
    }
}

/// Component-wise path equality.
///
/// String comparison gets this wrong in both directions here: git prints `C:/x/y` where we hold
/// `C:\x\y`, and Windows paths differ in case without differing. Components normalise the
/// separator; `component_eq` handles the case rule.
pub(crate) fn paths_equal(left: &Path, right: &Path) -> bool {
    let left: Vec<_> = left.components().collect();
    let right: Vec<_> = right.components().collect();
    left.len() == right.len() && left.iter().zip(&right).all(|(a, b)| component_eq(a, b))
}

/// True when `inner` is `outer` or sits beneath it.
///
/// Compared by component so a sibling named `repo-backup` is not mistaken for a child of `repo`,
/// which a string prefix would do.
fn path_contains(outer: &Path, inner: &Path) -> bool {
    let outer: Vec<_> = outer.components().collect();
    let inner: Vec<_> = inner.components().collect();
    if outer.is_empty() || inner.len() < outer.len() {
        return false;
    }
    outer.iter().zip(&inner).all(|(a, b)| component_eq(a, b))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .filter(|home| !home.as_os_str().is_empty())
}

/// Paths a removal must refuse, whatever the caller believes about them.
///
/// The orphan sweep already demands a `run-<id>` name under `worktree_root`, but that root comes
/// from `NUCLEOS_WORKTREE_ROOT` — an environment variable — so the tree being walked is settable
/// from outside the daemon. This is the backstop for that: a judgement about the path itself,
/// independent of how it was reached.
fn is_dangerous_removal_path(path: &Path, project_root: &Path) -> bool {
    if path.to_string_lossy().trim().is_empty() {
        return true;
    }
    // Every worktree this module creates is absolute. A relative one means we have lost track of
    // what it is relative to, and would resolve against the daemon's working directory.
    if !path.is_absolute() || path.parent().is_none() {
        return true;
    }
    // Catches the path being the project itself, and the path being an ancestor of it.
    if path_contains(path, project_root) {
        return true;
    }
    if home_dir().is_some_and(|home| path_contains(path, &home)) {
        return true;
    }
    // Recursing into a symlink would follow it straight out of the worktree tree.
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
}

/// What git's own bookkeeping says about a worktree path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Registration {
    Absent,
    Present,
}

/// Asks git whether it still holds a row for `path`.
///
/// This exists so the filesystem fallback never classifies a failure by reading its message.
/// `git worktree remove`'s stderr is localised and version-dependent, and the distinction that
/// actually matters — did git refuse, or did it start and not finish — lives in its worktree list,
/// not in its prose. A failure to ask is an error and never `Absent`: "we could not find out" must
/// not be allowed to read as "git has nothing".
pub(crate) async fn registration(project_root: &Path, path: &Path) -> io::Result<Registration> {
    let output = git()
        .arg("-C")
        .arg(project_root)
        .arg("worktree")
        .arg("list")
        .arg("--porcelain")
        .output()
        .await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "git worktree list failed: {stderr}"
        )));
    }

    let mut unreadable = false;
    for line in output.stdout.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(listed) = line.strip_prefix(b"worktree ") else {
            continue;
        };
        match path_from_git_bytes(listed) {
            Ok(listed) if paths_equal(&listed, path) => return Ok(Registration::Present),
            Ok(_) => {}
            // A path elsewhere in the list that cannot be read says nothing about this one, so keep
            // looking — but remember it, because it could have been the match we were after.
            Err(_) => unreadable = true,
        }
    }

    if unreadable {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "git listed a worktree path that could not be read, so absence cannot be proven",
        ));
    }
    Ok(Registration::Absent)
}

/// Retires a daemon-owned worktree left at an address the daemon no longer uses, so the tree
/// about to be created at `current` does not leave a second registered checkout behind it.
///
/// Written for the integration directory rename (`integration-<leaf>` to `integration-<leaf>-<hash>`).
/// The legacy name is exactly the one that two projects sharing a leaf could collide on, so a
/// directory there is only ours to touch when THIS repository's own worktree list registers it:
/// another project's tree, or a directory git does not know, is left strictly alone.
///
/// Best effort by contract. Nothing here returns an error: a failure is logged and the caller
/// creates the new tree regardless. Removal goes through `try_remove_once`, which unlinks any
/// junction first, then `git worktree prune` clears a row whose directory is gone.
pub async fn retire_legacy_worktree(project_root: &Path, legacy: &Path, current: &Path) {
    if paths_equal(legacy, current) || tokio::fs::metadata(current).await.is_ok() {
        return;
    }
    if tokio::fs::metadata(legacy).await.is_err() {
        return;
    }
    match registration(project_root, legacy).await {
        Ok(Registration::Present) => {}
        Ok(Registration::Absent) => return,
        Err(error) => {
            tracing::warn!(path = %legacy.display(), %error, "could not tell whether a legacy worktree is ours");
            return;
        }
    }
    if let Err(error) = try_remove_once(project_root, legacy).await {
        tracing::warn!(path = %legacy.display(), %error, "could not remove the legacy worktree");
    }
    let _ = git()
        .arg("-C")
        .arg(project_root)
        .arg("worktree")
        .arg("prune")
        .output()
        .await;
}

/// Clears git's row for a directory that is already gone, and proves it cleared.
///
/// Order is the whole point. `prune` only drops rows whose directory is missing, so running it
/// while the directory still exists — which is what `remove` does — accomplishes nothing. The row
/// then outlives the directory, and since `orphaned_worktrees` only ever sees directories, nothing
/// lists it again and nothing prunes it: it leaks for the life of the repository.
async fn prune_and_verify_registration_gone(project_root: &Path, path: &Path) -> io::Result<()> {
    let output = git()
        .arg("-C")
        .arg(project_root)
        .arg("worktree")
        .arg("prune")
        .output()
        .await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "git worktree prune failed: {stderr}"
        )));
    }

    match registration(project_root, path).await? {
        Registration::Absent => Ok(()),
        Registration::Present => Err(io::Error::other(format!(
            "git still registers {} after its directory was removed",
            path.display()
        ))),
    }
}

#[derive(Debug)]
struct PreservationFailure(io::Error);

impl std::fmt::Display for PreservationFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "failed to preserve uncommitted work: {}", self.0)
    }
}

impl std::error::Error for PreservationFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

fn preservation_failure(error: io::Error) -> io::Error {
    io::Error::new(error.kind(), PreservationFailure(error))
}

fn is_preservation_failure(error: &io::Error) -> bool {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<PreservationFailure>())
        .is_some()
}

async fn directory_is_empty(path: &Path) -> io::Result<bool> {
    let mut entries = tokio::fs::read_dir(path).await?;
    Ok(entries.next_entry().await?.is_none())
}

fn path_from_git_bytes(path: &[u8]) -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(PathBuf::from(std::ffi::OsString::from_vec(path.to_vec())))
    }

    #[cfg(not(unix))]
    {
        String::from_utf8(path.to_vec())
            .map(PathBuf::from)
            .map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("git returned a non-UTF-8 worktree path: {error}"),
                )
            })
    }
}

async fn measure_status_paths(
    worktree_path: &Path,
    status: &[u8],
    byte_ceiling: u64,
) -> io::Result<()> {
    let mut cursor = 0;
    let mut measured = 0_u64;

    while cursor < status.len() {
        if status.len() - cursor < 4 || status[cursor + 2] != b' ' {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "git status returned malformed porcelain output",
            ));
        }

        let x = status[cursor];
        let y = status[cursor + 1];
        let path_start = cursor + 3;
        let path_end = status[path_start..]
            .iter()
            .position(|byte| *byte == 0)
            .map(|offset| path_start + offset)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "git status returned an unterminated path",
                )
            })?;
        let relative_path = path_from_git_bytes(&status[path_start..path_end])?;
        cursor = path_end + 1;

        // Porcelain v1 `-z` emits a second NUL-terminated source path for renames and copies. The
        // first path is the destination whose current contents `git add -A` would stage.
        if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
            let source_end = status[cursor..]
                .iter()
                .position(|byte| *byte == 0)
                .map(|offset| cursor + offset)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "git status returned an unterminated rename source",
                    )
                })?;
            cursor = source_end + 1;
        }

        let bytes = match tokio::fs::symlink_metadata(worktree_path.join(relative_path)).await {
            Ok(metadata) if metadata.file_type().is_dir() => 0,
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error),
        };
        measured = measured.checked_add(bytes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "uncommitted work exceeds the preservation byte ceiling",
            )
        })?;
        if measured > byte_ceiling {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "uncommitted work is {measured} bytes, above the {byte_ceiling}-byte preservation ceiling"
                ),
            ));
        }
    }

    Ok(())
}

pub async fn preserve_uncommitted(worktree_path: &Path, byte_ceiling: u64) -> io::Result<bool> {
    if !is_worktree_root(worktree_path).await {
        // A plain directory inside someone else's repository. Nothing here belongs to a run, and
        // staging it would commit that repository's work — so preserve nothing and let the ordinary
        // removal failure carry it to the filesystem fallback, which proves provenance separately.
        return Ok(false);
    }

    let status = git()
        .arg("-C")
        .arg(worktree_path)
        .arg("status")
        .arg("--porcelain=v1")
        .arg("-z")
        .arg("--untracked-files=all")
        .output()
        .await?;
    if !status.status.success() {
        // Startup may find an empty `run-*` directory that git never registered. It contains
        // nothing to preserve, so let the ordinary removal failure reach the filesystem fallback.
        if directory_is_empty(worktree_path).await.unwrap_or(false) {
            return Ok(false);
        }
        let stderr = String::from_utf8_lossy(&status.stderr);
        return Err(io::Error::other(format!("git status failed: {stderr}")));
    }
    if status.stdout.is_empty() {
        return Ok(false);
    }

    // A merge, rebase, cherry-pick or revert stopped on a conflict leaves markers in the files;
    // `add -A` + `commit` would bake them into a "preserved" commit and complete the operation by
    // accident. Refuse, which defers the removal and leaves the worktree for a person.
    if let Some(operation) = operation_in_progress(worktree_path).await? {
        return Err(io::Error::other(format!(
            "a {operation} is in progress in the worktree; refusing to commit its conflict state"
        )));
    }

    measure_status_paths(worktree_path, &status.stdout, byte_ceiling).await?;

    let add = git()
        .arg("-C")
        .arg(worktree_path)
        .arg("add")
        .arg("-A")
        .output()
        .await?;
    if !add.status.success() {
        let stderr = String::from_utf8_lossy(&add.stderr);
        return Err(io::Error::other(format!("git add failed: {stderr}")));
    }

    let commit = git()
        .arg("-c")
        .arg("user.name=nucleos")
        .arg("-c")
        .arg("user.email=nucleos@localhost")
        .arg("-C")
        .arg(worktree_path)
        .arg("commit")
        .arg("--no-verify")
        .arg("-m")
        .arg("Preserve uncommitted work before worktree removal")
        .output()
        .await?;
    if !commit.status.success() {
        let stderr = String::from_utf8_lossy(&commit.stderr);
        return Err(io::Error::other(format!("git commit failed: {stderr}")));
    }

    Ok(true)
}

/// Commits whatever a job's item left behind, and answers with the commit it can be rolled back to.
///
/// The footing a job stands on. Until this existed there was no point to revert TO: an item that
/// broke the tree left it broken, and the next item built on the wreckage — visible in the job that
/// ran on 2026-08-07, where a red gate simply ended the night and left the partial on the branch.
///
/// Shares `preserve_uncommitted`'s road deliberately — the same [`git()`] wrapper carrying
/// `-c core.fsmonitor=`, the same `add -A`, the same identity, the same `--no-verify` — and shares
/// none of its body. They answer different questions and one of them is about to change: this runs
/// on the happy path, per green gate, dozens of times a night.
///
/// **A clean tree is not an error, and does not get a commit.** An item that measured green without
/// writing anything is already standing on `HEAD`, and `--allow-empty` would mint a distinct SHA per
/// item that distinguishes nothing — a history where every revert target looks different and none of
/// them mean anything.
///
/// **No byte ceiling, where `preserve_uncommitted` has one, and the asymmetry is the point.** That
/// function runs while a worktree is being destroyed, so refusing to preserve 4 GB costs the work
/// and saves the disk. Here, refusing costs the NEXT item its footing, which is the exact state this
/// whole change exists to abolish. If a ceiling is ever wanted here it has to come with an answer to
/// "and then what does the next item revert to", and today there is none.
pub async fn checkpoint(worktree_path: &Path) -> io::Result<String> {
    checkpoint_with_message(worktree_path, &fallback_checkpoint_message(true)).await
}

/// [`checkpoint`] with a message that names the item (see [`checkpoint_message`]).
pub async fn checkpoint_for(worktree_path: &Path, ctx: &CheckpointContext) -> io::Result<String> {
    checkpoint_with_message(worktree_path, &checkpoint_message(ctx)).await
}

/// [`checkpoint`] with the commit subject chosen by the caller, so the history says whether a gate
/// agreed with the commit or it only keeps an unmeasured item's work safe from a later revert.
pub async fn checkpoint_with_message(worktree_path: &Path, message: &str) -> io::Result<String> {
    if !is_worktree_root(worktree_path).await {
        // Same door `preserve_uncommitted` keeps shut: a plain directory inside somebody else's
        // repository would have its `add -A` land on THAT repository's work.
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing to checkpoint a path that is not a worktree root: {}",
                worktree_path.display()
            ),
        ));
    }

    let status = git()
        .arg("-C")
        .arg(worktree_path)
        .arg("status")
        .arg("--porcelain=v1")
        .arg("-z")
        .arg("--untracked-files=all")
        .output()
        .await?;
    if !status.status.success() {
        let stderr = String::from_utf8_lossy(&status.stderr);
        return Err(io::Error::other(format!("git status failed: {stderr}")));
    }

    if !status.stdout.is_empty() {
        let add = git()
            .arg("-C")
            .arg(worktree_path)
            .arg("add")
            .arg("-A")
            .output()
            .await?;
        if !add.status.success() {
            let stderr = String::from_utf8_lossy(&add.stderr);
            return Err(io::Error::other(format!("git add failed: {stderr}")));
        }
        // A wrong index (2026-11-12: 2407 deletions of files still on disk) is refused and unstaged.
        checkpoint_guard::refuse_implausible_deletions(worktree_path).await?;

        let commit = git()
            .arg("-c")
            .arg("user.name=nucleos")
            .arg("-c")
            .arg("user.email=nucleos@localhost")
            .arg("-C")
            .arg(worktree_path)
            .arg("commit")
            .arg("--no-verify")
            .arg("-m")
            .arg(message)
            .output()
            .await?;
        if !commit.status.success() {
            let stderr = String::from_utf8_lossy(&commit.stderr);
            return Err(io::Error::other(format!("git commit failed: {stderr}")));
        }
    }

    head_sha(worktree_path).await
}

/// Puts the tree back where `sha` left it, and takes the untracked files with it.
///
/// **`clean` is not tidiness, it is half the revert.** `reset --hard` restores tracked files and has
/// nothing to say about a file the item CREATED — so without it the next item starts on top of the
/// previous one's new modules, its scratch scripts and its `__pycache__`, in a tree that looks
/// reverted. That is the defect this change is here to remove, wearing a disguise.
///
/// `-fd` and deliberately not `-fdx`: `-x` reaches what `.gitignore` covers, which in a job's
/// worktree is `target/`. Throwing away a whole build per skipped item is a cost nobody would
/// connect back to the commit that introduced it.
///
/// `sha` NEVER comes from a request. Every caller passes `job_nodes.checkpoint_sha` or
/// `jobs.head_sha`, both written by this daemon. A `reset --hard` taking a caller-supplied ref is an
/// arbitrary-write primitive pointed at the user's own repository.
/// Brings `branch` into whatever this checkout stands on. `Ok(false)` means it conflicts.
///
/// **A conflict is a value and not an error**, and the distinction is the reason this exists rather
/// than a `git merge` at the call site. The two outcomes ask for opposite things from the caller: an
/// error means the merge did not happen and something is wrong with the machine, where a conflict
/// means the merge was attempted, was refused, and the refusal is information about two pieces of
/// work. Collapsing them would make an unreadable repository and a genuine conflict read the same.
///
/// The conflict is **aborted before returning**, so this checkout is left exactly as it was found.
/// That is what the next merge into the same branch depends on, and it is also what makes resolving
/// somewhere else possible: there is no half-merged state here for anyone to be tempted by.
///
/// `--no-ff`, so the history says a merge happened even when it could have fast-forwarded. Nothing
/// downstream reads the merge commit, but the branch is handed to a person, and a person reading it
/// should see the shape of what arrived.
pub async fn merge_branch(worktree_path: &Path, branch: &str) -> io::Result<bool> {
    let merged = git()
        .arg("-C")
        .arg(worktree_path)
        .arg("merge")
        .arg("--no-ff")
        .arg("-m")
        .arg(format!("merge {branch}"))
        .arg(branch)
        .output()
        .await?;
    if merged.status.success() {
        return Ok(true);
    }

    // Best-effort, exactly as `git_exec::compute_merge` treats it: the next operation resets this
    // checkout anyway, and a failed abort must not replace the answer the caller came for.
    let _ = git()
        .arg("-C")
        .arg(worktree_path)
        .arg("merge")
        .arg("--abort")
        .output()
        .await;
    Ok(false)
}

/// Whether `branch` is already reachable from the checkout's HEAD, i.e. a merge of it has landed.
/// A failure to answer is `false`.
pub async fn branch_is_merged(worktree_path: &Path, branch: &str) -> bool {
    is_ancestor(worktree_path, branch, "HEAD").await
}

pub async fn revert_to(worktree_path: &Path, sha: &str) -> io::Result<()> {
    let reset = git()
        .arg("-C")
        .arg(worktree_path)
        .arg("reset")
        .arg("--hard")
        .arg(sha)
        .output()
        .await?;
    if !reset.status.success() {
        let stderr = String::from_utf8_lossy(&reset.stderr);
        return Err(io::Error::other(format!("git reset failed: {stderr}")));
    }

    let clean = git()
        .arg("-C")
        .arg(worktree_path)
        .arg("clean")
        .arg("-fd")
        .output()
        .await?;
    if !clean.status.success() {
        let stderr = String::from_utf8_lossy(&clean.stderr);
        return Err(io::Error::other(format!("git clean failed: {stderr}")));
    }
    Ok(())
}

pub async fn head_sha(worktree_path: &Path) -> io::Result<String> {
    let output = git()
        .arg("-C")
        .arg(worktree_path)
        .arg("rev-parse")
        .arg("HEAD")
        .output()
        .await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!("git rev-parse failed: {stderr}")));
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if sha.is_empty() {
        return Err(io::Error::other("git rev-parse printed no revision"));
    }
    Ok(sha)
}

pub async fn remove(project_root: &Path, path: &Path, backoff: &[Duration]) -> io::Result<()> {
    if is_dangerous_removal_path(path, project_root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing to remove a worktree at a dangerous path: {}",
                path.display()
            ),
        ));
    }
    preserve_uncommitted(path, DEFAULT_PRESERVATION_BYTE_CEILING)
        .await
        .map_err(preservation_failure)?;
    let result = retry_with_backoff(backoff, || try_remove_once(project_root, path)).await;
    let _ = git()
        .arg("-C")
        .arg(project_root)
        .arg("worktree")
        .arg("prune")
        .output()
        .await;
    result
}

/// Removes a worktree whose state a caller has ALREADY saved under a ref, without the
/// `preserve_uncommitted` commit that [`remove`] makes first.
///
/// Exists for the vcs `Discard`: its snapshot is the safeguard, and `preserve_uncommitted` would
/// commit onto a branch about to be deleted and refuse a merge in progress outright. Everything
/// else is [`remove`]'s: the dangerous-path refusal, the retry, the `worktree prune` afterwards.
pub(crate) async fn remove_saved(
    project_root: &Path,
    path: &Path,
    backoff: &[Duration],
) -> io::Result<()> {
    if is_dangerous_removal_path(path, project_root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing to remove a worktree at a dangerous path: {}",
                path.display()
            ),
        ));
    }
    let result = retry_with_backoff(backoff, || try_remove_once(project_root, path)).await;
    let _ = git()
        .arg("-C")
        .arg(project_root)
        .arg("worktree")
        .arg("prune")
        .output()
        .await;
    result
}

pub async fn retry_with_backoff<F, Fut>(backoff: &[Duration], mut attempt: F) -> io::Result<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = io::Result<()>>,
{
    let mut last_error = match attempt().await {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };

    for delay in backoff {
        tokio::time::sleep(*delay).await;
        match attempt().await {
            Ok(()) => return Ok(()),
            Err(error) => last_error = error,
        }
    }

    Err(last_error)
}

#[cfg(any(test, feature = "testkit"))]
pub fn test_env_lock() -> std::sync::MutexGuard<'static, ()> {
    // The lock order is this lock first, then the rules gate. The gate hold lasts until the thread
    // ends, so a thread that holds it and waits here can deadlock against one that holds this lock
    // and waits for the gate. Fail at the violation rather than hang on the unlucky schedule.
    if crate::project::rules::testing::holds_the_gate() {
        panic!(
            "lock-order violation: this thread holds the rules gate and asks for the env lock, \
             which can deadlock; take the env lock first or use one fixture per test"
        );
    }
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Test-only overrides keyed by project root, so a test can pin a worktree root for its own project
/// without touching the process environment (and without `test_env_lock`).
///
/// A map and not a thread-local on purpose: `free_space_for_worktrees` reads the root on a
/// `spawn_blocking` thread, which a thread-local set by the test would not reach. Keys are compared
/// as given (no canonicalisation), so a test must set and read through the same project root.
/// Setting the same key twice at once is not supported: the first guard dropped removes the entry.
#[cfg(any(test, feature = "testkit"))]
static ROOT_OVERRIDES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, PathBuf>>,
> = std::sync::LazyLock::new(Default::default);

#[cfg(any(test, feature = "testkit"))]
fn keyed_worktree_root(project_root: &Path) -> Option<PathBuf> {
    ROOT_OVERRIDES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(project_root)
        .cloned()
}

/// Makes `worktree_root(project_root)` answer `root` until dropped.
#[cfg(any(test, feature = "testkit"))]
pub struct WorktreeRootOverride(PathBuf);

#[cfg(any(test, feature = "testkit"))]
impl WorktreeRootOverride {
    pub fn set(project_root: &Path, root: &Path) -> Self {
        ROOT_OVERRIDES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(project_root.to_path_buf(), root.to_path_buf());
        Self(project_root.to_path_buf())
    }
}

#[cfg(any(test, feature = "testkit"))]
impl Drop for WorktreeRootOverride {
    fn drop(&mut self) {
        ROOT_OVERRIDES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.0);
    }
}

#[cfg(test)]
mod tests {
    // `env_lock()` returns a process-wide MutexGuard deliberately held across the
    // awaits of these `current_thread` async tests, serialising mutation of the
    // shared `WORKTREE_ROOT` env override. It is a `std::sync::Mutex` (shared with
    // sync `#[test]`s, so it cannot become a `tokio::Mutex`) and there is no
    // multi-thread runtime to starve here — `await_holding_lock` is a false
    // positive for this intentional test-serialisation guard.
    #![allow(clippy::await_holding_lock)]

    use super::*;

    use std::ffi::{OsStr, OsString};
    #[cfg(windows)]
    use std::fs::OpenOptions;
    use std::process::Command;
    use std::sync::MutexGuard;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const ROOT_ENV: &str = "NUCLEOS_WORKTREE_ROOT";

    fn ckpt_ctx(title: &str, gated: bool) -> CheckpointContext {
        CheckpointContext {
            id: "42".to_string(),
            title: title.to_string(),
            run_id: Some(7),
            tree_id: Some("tree-abc".to_string()),
            gated,
        }
    }

    #[test]
    fn checkpoint_subject_names_the_item() {
        let msg = checkpoint_message(&ckpt_ctx("add the parser", true));
        assert_eq!(msg.lines().next().unwrap(), "nucleos(42): add the parser");
    }

    #[test]
    fn checkpoint_subject_truncates_char_safe_on_one_line() {
        let title = format!("first line\nsecond {}", "é".repeat(200));
        let msg = checkpoint_message(&ckpt_ctx(&title, true));
        let subject = msg.lines().next().unwrap();
        assert!(!subject.contains('\n'));
        assert!(subject.starts_with("nucleos(42): first line second"));
        let title_part = subject.strip_prefix("nucleos(42): ").unwrap();
        assert!(title_part.chars().count() <= 60, "{title_part}");
        // Nothing was split mid-character: the string is valid and still ends in a whole `é`
        // (or the ellipsis the cut adds).
        assert!(title_part.ends_with('é') || title_part.ends_with('…'));
    }

    #[test]
    fn checkpoint_body_carries_verdict_run_and_tree() {
        let gated = checkpoint_message(&ckpt_ctx("t", true));
        assert!(gated.contains("a gate agreed with this"), "{gated}");
        assert!(gated.contains("Run: 7"), "{gated}");
        assert!(gated.contains("tree-abc"), "{gated}");
        let ungated = checkpoint_message(&ckpt_ctx("t", false));
        assert!(ungated.contains("no gate measured this"), "{ungated}");
        assert!(!ungated.contains("a gate agreed with this"));
    }

    #[test]
    fn checkpoint_trailer_is_the_last_line() {
        let gated = checkpoint_message(&ckpt_ctx("t", true));
        assert_eq!(
            gated.trim_end().lines().last().unwrap(),
            "Nucleos-Checkpoint: gated"
        );
        let ungated = checkpoint_message(&ckpt_ctx("t", false));
        assert_eq!(
            ungated.trim_end().lines().last().unwrap(),
            "Nucleos-Checkpoint: ungated"
        );
    }

    #[test]
    fn checkpoint_message_without_run_or_tree_omits_those_lines() {
        let ctx = CheckpointContext {
            id: "1".to_string(),
            title: "x".to_string(),
            run_id: None,
            tree_id: None,
            gated: true,
        };
        let msg = checkpoint_message(&ctx);
        assert!(!msg.contains("Run:") && !msg.contains("Tree:"), "{msg}");
        assert!(is_checkpoint_message(&msg));
    }

    #[test]
    fn is_checkpoint_message_recognizes_new_legacy_and_fallback() {
        assert!(is_checkpoint_message(&checkpoint_message(&ckpt_ctx(
            "a", true
        ))));
        assert!(is_checkpoint_message(&checkpoint_message(&ckpt_ctx(
            "a", false
        ))));
        assert!(is_checkpoint_message(&fallback_checkpoint_message(true)));
        assert!(is_checkpoint_message(
            "nucleos: checkpoint a gate agreed with"
        ));
        assert!(is_checkpoint_message(
            "nucleos: checkpoint an item no gate measured\n"
        ));
        assert!(!is_checkpoint_message("fix: something else"));
        assert!(!is_checkpoint_message(
            "feat: mention Nucleos-Checkpoint: gated in the middle\n\nof a body"
        ));
    }

    #[test]
    fn fallback_checkpoint_message_has_generic_subject_and_gated_trailer() {
        let msg = fallback_checkpoint_message(true);
        assert_eq!(msg.lines().next().unwrap(), "nucleos: checkpoint");
        assert!(msg.trim_end().ends_with("Nucleos-Checkpoint: gated"));
    }

    /// A directory junction (Windows) or symlink (unix) at `link` pointing at `target`.
    fn link_dir(link: &Path, target: &Path) {
        #[cfg(windows)]
        {
            let status = Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .status()
                .expect("mklink should start");
            assert!(status.success(), "mklink /J should not need elevation");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).expect("create symlink");
    }

    #[test]
    fn unlink_links_removes_a_link_and_spares_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep.txt"), "x").unwrap();
        let tree = dir.path().join("tree");
        std::fs::create_dir_all(tree.join("shell")).unwrap();
        link_dir(&tree.join("shell").join("node_modules"), &target);

        let removed = unlink_links(&tree).expect("unlink");

        assert_eq!(removed, 1);
        assert!(!tree.join("shell").join("node_modules").exists());
        assert!(tree.join("shell").is_dir(), "real directories stay");
        assert!(target.join("keep.txt").exists(), "the target must survive");
    }

    #[test]
    fn unlink_links_leaves_a_tree_without_links_untouched() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a")).unwrap();
        std::fs::write(dir.path().join("a").join("f.txt"), "x").unwrap();
        assert_eq!(unlink_links(dir.path()).unwrap(), 0);
        assert!(dir.path().join("a").join("f.txt").exists());
    }

    /// A repository whose `shell/` is tracked and whose `shell/node_modules` is not (it is ignored,
    /// as in the real project) — optionally with a `marker` file inside it.
    fn repo_with_shell(node_modules: bool) -> tempfile::TempDir {
        let repo = init_space_free_repo();
        std::fs::create_dir_all(repo.path().join("shell")).unwrap();
        std::fs::write(
            repo.path().join("shell").join("package.json"),
            "{}
",
        )
        .unwrap();
        std::fs::write(
            repo.path().join("shell").join(".gitignore"),
            "node_modules
",
        )
        .unwrap();
        assert!(git_ok(repo.path(), &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            repo.path(),
            &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new("shell")],
        ));
        if node_modules {
            let dir = repo.path().join("shell").join("node_modules");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("marker"), "m").unwrap();
        }
        repo
    }

    #[tokio::test]
    async fn create_at_links_the_projects_shell_node_modules_into_the_tree() {
        let repo = repo_with_shell(true);
        let roots = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), roots.path());

        let info = create_at(repo.path(), Owner::Run(61), None)
            .await
            .expect("create the worktree");

        let marker = info.path.join("shell").join("node_modules").join("marker");
        assert_eq!(
            std::fs::read_to_string(marker).expect("marker readable"),
            "m"
        );
    }

    #[tokio::test]
    async fn removing_a_linked_tree_leaves_the_projects_node_modules_intact() {
        let repo = repo_with_shell(true);
        let roots = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), roots.path());
        let info = create_at(repo.path(), Owner::Run(62), None)
            .await
            .expect("create the worktree");
        assert!(info.path.join("shell").join("node_modules").exists());

        remove(repo.path(), &info.path, &[])
            .await
            .expect("remove the worktree");

        assert!(!info.path.exists());
        assert!(
            repo.path()
                .join("shell")
                .join("node_modules")
                .join("marker")
                .exists(),
            "the project's node_modules must survive the tree's removal"
        );
    }

    #[tokio::test]
    async fn create_at_without_a_projects_node_modules_creates_no_link() {
        let repo = repo_with_shell(false);
        let roots = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), roots.path());

        let info = create_at(repo.path(), Owner::Run(63), None)
            .await
            .expect("create the worktree");

        assert!(std::fs::symlink_metadata(info.path.join("shell").join("node_modules")).is_err());
    }

    /// Every owner kind, for the tests that have to say something about all of them.
    const EVERY_OWNER: [Owner; 3] = [Owner::Run(7), Owner::Job(7), Owner::Item(7)];

    /// The names on disk, spelled out rather than derived.
    ///
    /// Derived, this test would pass on any renaming scheme including one that broke every checkout
    /// already on disk. `run-`/`job-` are byte-identical to what they always were — a directory
    /// that stopped being recognisable would be uncollectable for ever — and `item-7` is the new
    /// one. The same id in all three is on purpose: the three sequences are independent, so a
    /// scheme that dropped the kind would collide silently.
    #[test]
    fn each_owner_kind_names_its_own_directory_and_branch() {
        assert_eq!(Owner::Run(7).dir_name(), "run-7");
        assert_eq!(Owner::Job(7).dir_name(), "job-7");
        assert_eq!(Owner::Item(7).dir_name(), "item-7");
        assert_eq!(Owner::Item(7).branch_name(), "nucleos/item-7");
    }

    /// The round trip through the directory name, for every kind.
    ///
    /// `owner_from_dir_name` is what the orphan sweep sees a directory WITH: a kind missing from it
    /// is a checkout the sweep walks past for ever, and an item's checkout is the largest thing
    /// this daemon creates because it carries a `target/` of its own.
    #[test]
    fn every_owner_survives_the_round_trip_through_its_directory_name() {
        for owner in EVERY_OWNER {
            assert_eq!(
                owner_from_dir_name(&owner.dir_name()),
                Some(owner),
                "{owner:?} does not come back from its own directory name"
            );
        }
        assert_eq!(owner_from_dir_name("something-else"), None);
    }

    /// And the round trip through the two stored columns, which is the other direction the same
    /// fact travels — a row the database accepts but `WorktreeRow::owner` answers `None` for is a
    /// checkout nothing will ever touch again.
    #[tokio::test(flavor = "current_thread")]
    async fn every_owner_survives_the_round_trip_through_its_row() {
        let pool = test_pool().await;
        for owner in EVERY_OWNER {
            record(
                &pool,
                owner,
                "proj",
                "/repo",
                &format!("/trees/{}", owner.dir_name()),
                &owner.branch_name(),
                None,
            )
            .await
            .unwrap();
        }

        let rows: Vec<WorktreeRow> = sqlx::query_as("SELECT * FROM worktrees")
            .fetch_all(&pool)
            .await
            .unwrap();

        let mut found: Vec<Owner> = rows.iter().filter_map(|row| row.owner()).collect();
        found.sort_by_key(|owner| owner.kind());
        assert_eq!(found, vec![Owner::Item(7), Owner::Job(7), Owner::Run(7)]);
    }

    pub(super) async fn test_pool() -> sqlx::SqlitePool {
        crate::testdb::fresh_pool().await
    }

    pub(super) async fn insert_run(
        pool: &sqlx::SqlitePool,
        status: &str,
        completed_at: Option<&str>,
        created_at: &str,
    ) -> i64 {
        sqlx::query(
            "INSERT INTO runs (project_id, cwd, prompt, status, created_at, completed_at)
             VALUES ('project-a', '/project/a', 'test', ?, ?, ?)",
        )
        .bind(status)
        .bind(created_at)
        .bind(completed_at)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    pub(super) fn timestamp(value: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(value)
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    async fn set_worktree_created_at(pool: &sqlx::SqlitePool, run_id: i64, created_at: &str) {
        set_worktree_created_at_for(pool, Owner::Run(run_id), created_at).await;
    }

    async fn set_worktree_created_at_for(pool: &sqlx::SqlitePool, owner: Owner, created_at: &str) {
        sqlx::query("UPDATE worktrees SET created_at = ? WHERE owner_kind = ? AND owner_id = ?")
            .bind(created_at)
            .bind(owner.kind())
            .bind(owner.id())
            .execute(pool)
            .await
            .unwrap();
    }

    /// Keeps its `run_id: i64` signature deliberately: every caller is exercising a *run's*
    /// worktree, and widening it to `Owner` would churn ten call sites without testing anything new.
    async fn create_and_record(pool: &sqlx::SqlitePool, repo: &Path, run_id: i64) -> WorktreeInfo {
        let owner = Owner::Run(run_id);
        let info = create(repo, owner).await.expect("create worktree");
        record(
            pool,
            owner,
            "project-a",
            repo.to_str().expect("repository path should be UTF-8"),
            info.path.to_str().expect("worktree path should be UTF-8"),
            &info.branch,
            info.base_sha.as_deref(),
        )
        .await
        .expect("record worktree");
        info
    }

    pub(super) fn git_ok(dir: &Path, args: &[&OsStr]) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .expect("git should start")
            .success()
    }

    pub(super) fn git_stdout(dir: &Path, args: &[&OsStr]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git should start");
        assert!(
            output.status.success(),
            "git failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .expect("git output should be UTF-8")
            .trim()
            .to_owned()
    }

    /// The git init/config/seed/commit body shared by every fixture repository this module
    /// builds, extracted so a test that needs its own path (not a fresh `TempDir`) — see
    /// `an_orphan_at_the_legacy_sibling_root_is_still_collected`, which needs the repository at a
    /// specific child of a wrapper directory — can still build one without repeating it.
    fn init_repo_at(path: &Path) {
        assert!(git_ok(path, &[OsStr::new("init")]));
        assert!(git_ok(
            path,
            &[
                OsStr::new("config"),
                OsStr::new("user.email"),
                OsStr::new("test@x"),
            ],
        ));
        assert!(git_ok(
            path,
            &[
                OsStr::new("config"),
                OsStr::new("user.name"),
                OsStr::new("test"),
            ],
        ));
        std::fs::write(path.join("seed.txt"), "seed\n").expect("write seed file");
        assert!(git_ok(path, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            path,
            &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new("seed"),],
        ));
    }

    fn init_repo() -> tempfile::TempDir {
        let repo = tempfile::tempdir().expect("create repository tempdir");
        init_repo_at(repo.path());
        repo
    }

    pub(super) fn space_free_tempdir() -> tempfile::TempDir {
        crate::execution::git_exec::testkit::space_free_tempdir("nucleos-wt-test-")
    }

    fn init_space_free_repo() -> tempfile::TempDir {
        let repo = space_free_tempdir();
        init_repo_at(repo.path());
        repo
    }

    fn commit_count(dir: &Path, revision: &str) -> usize {
        git_stdout(
            dir,
            &[
                OsStr::new("rev-list"),
                OsStr::new("--count"),
                OsStr::new(revision),
            ],
        )
        .parse()
        .expect("commit count should be a number")
    }

    fn sandbox_test_profile() -> crate::sandbox::Profile {
        let mut env = std::collections::BTreeMap::new();
        for key in [
            "PATH",
            "SystemRoot",
            "windir",
            "ComSpec",
            "TEMP",
            "TMP",
            "HOME",
        ] {
            if let Ok(value) = std::env::var(key) {
                env.insert(key.to_owned(), value);
            }
        }
        env.insert("GIT_CONFIG_NOSYSTEM".to_owned(), "1".to_owned());
        crate::sandbox::Profile {
            writable: Vec::new(),
            readable: Vec::new(),
            egress: crate::sandbox::Egress::Closed,
            env,
            env_applied: false,
        }
    }

    #[tokio::test]
    async fn checkpoint_excludes_the_forbidden_paths_by_pathspec() {
        let repo = init_space_free_repo();
        for (name, body) in [
            ("ai/x.txt", "x"),
            (".claude/s.json", "{}"),
            ("AGENTS.md", "a"),
            ("sub/AGENTS.md", "a"),
            ("ok.txt", "ok"),
        ] {
            let path = repo.path().join(name);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, body).expect("write file");
        }
        let rules = crate::sandbox::bundle::CommitRules::project_default();

        checkpoint_in_sandbox(
            repo.path(),
            "chore: checkpoint",
            &rules,
            &sandbox_test_profile(),
        )
        .await
        .expect("checkpoint");

        let tracked = git_stdout(
            repo.path(),
            &[
                OsStr::new("ls-tree"),
                OsStr::new("-r"),
                OsStr::new("--name-only"),
                OsStr::new("HEAD"),
            ],
        );
        assert!(tracked.lines().any(|l| l == "ok.txt"), "{tracked}");
        for forbidden in ["ai/x.txt", ".claude/s.json", "AGENTS.md", "sub/AGENTS.md"] {
            assert!(
                !tracked.lines().any(|l| l == forbidden),
                "{forbidden} in {tracked}"
            );
            assert!(
                repo.path().join(forbidden).is_file(),
                "{forbidden} stays on disk"
            );
        }
    }

    #[tokio::test]
    async fn the_base_protection_ref_is_removed_at_the_end() {
        let repo = init_space_free_repo();
        let sha = git_stdout(repo.path(), &[OsStr::new("rev-parse"), OsStr::new("HEAD")]);

        crate::sandbox::bundle::protect_base(repo.path(), 5, &sha)
            .await
            .expect("protect");
        let pinned = git_stdout(
            repo.path(),
            &[
                OsStr::new("rev-parse"),
                OsStr::new("refs/nucleos/base/run-5"),
            ],
        );
        assert_eq!(pinned, sha);

        crate::sandbox::bundle::release_base(repo.path(), 5)
            .await
            .expect("release");
        assert!(!git_ok(
            repo.path(),
            &[
                OsStr::new("show-ref"),
                OsStr::new("--verify"),
                OsStr::new("--quiet"),
                OsStr::new("refs/nucleos/base/run-5"),
            ],
        ));
        crate::sandbox::bundle::release_base(repo.path(), 5)
            .await
            .expect("a second release is a no-op");
    }

    fn env_lock() -> MutexGuard<'static, ()> {
        super::test_env_lock()
    }

    struct WorktreeRootEnv {
        previous: Option<OsString>,
    }

    impl WorktreeRootEnv {
        fn set(value: Option<&Path>) -> Self {
            let previous = std::env::var_os(ROOT_ENV);
            unsafe {
                match value {
                    Some(path) => std::env::set_var(ROOT_ENV, path),
                    None => std::env::remove_var(ROOT_ENV),
                }
            }
            Self { previous }
        }
    }

    impl Drop for WorktreeRootEnv {
        fn drop(&mut self) {
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var(ROOT_ENV, value),
                    None => std::env::remove_var(ROOT_ENV),
                }
            }
        }
    }

    /// The default root is `<parent>/.nucleos-trees/<project>`: outside the project's checkout,
    /// pinned as pure path arithmetic with no filesystem involved.
    #[test]
    fn the_default_root_is_outside_every_checkout() {
        let _lock = env_lock();
        let _env = WorktreeRootEnv::set(None);
        let parent = std::env::temp_dir().join("projects");
        let project = parent.join("repo");
        let actual = worktree_root(&project);
        let expected = parent.join(".nucleos-trees").join("repo");
        assert_eq!(
            actual.components().collect::<Vec<_>>(),
            expected.components().collect::<Vec<_>>()
        );
        assert!(!actual.starts_with(&project), "{}", actual.display());
        assert!(!actual.components().any(|c| c.as_os_str() == ARTIFACTS_DIR));
    }

    #[test]
    fn a_root_with_spaces_is_refused() {
        let spaced = std::env::temp_dir().join("with space").join("trees");
        let err = check_root(&spaced).expect_err("a spaced root must be refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("space"), "{err}");
        let relative = check_root(Path::new("relative/root")).expect_err("relative is refused");
        assert!(relative.to_string().contains("relative"), "{relative}");
        check_root(&std::env::temp_dir().join("trees")).expect("a clean root passes");
    }

    #[test]
    fn worktree_root_honors_env_override() {
        let _lock = env_lock();
        let root = space_free_tempdir();
        let _env = WorktreeRootEnv::set(Some(root.path()));
        assert_eq!(worktree_root(Path::new(r"C:\work\repo")), root.path());
    }

    #[test]
    fn a_keyed_root_override_beats_the_env_and_ends_on_drop() {
        let _lock = env_lock();
        let from_env = space_free_tempdir();
        let keyed = space_free_tempdir();
        let _env = WorktreeRootEnv::set(Some(from_env.path()));
        let project = keyed.path().join("project");

        let pin = WorktreeRootOverride::set(&project, keyed.path());
        assert_eq!(worktree_root(&project), keyed.path());
        assert_eq!(
            worktree_root(Path::new(r"C:\work\repo")),
            from_env.path(),
            "only the pinned project"
        );

        drop(pin);
        assert_eq!(worktree_root(&project), from_env.path());
    }

    /// The nested default this task is moving `worktree_root` to, pinned above by
    /// the nested `<project>/.nucleos/worktrees` shape.
    ///
    /// Built through the env override rather than by clearing it: the literal, still-unmodified
    /// default is the OLD sibling location, which sits beside the repository rather than inside
    /// it and is therefore invisible to that repository's own `git status` by construction,
    /// whatever `create` does or does not exclude — a test built on the literal default could
    /// never fail here, today or after the default moves, and so could never catch a regression
    /// in the behaviour these two tests exist to pin. The override stands in for exactly the
    /// path shape the default is moving to.
    fn simulated_nested_default(project_root: &Path) -> PathBuf {
        project_root.join(ARTIFACTS_DIR).join("worktrees")
    }

    /// The central risk this task exists to close: once the worktree root lives inside the
    /// project, a worktree `git status` can see rides into `preserve_uncommitted`'s `git add -A`,
    /// overflows `DEFAULT_PRESERVATION_BYTE_CEILING` and then blocks removal of the worktree for
    /// ever — the exact bug that cost 77 Telegram notices in 38 hours for `.cargo-target*/`.
    /// `prepare_artifacts` is deliberately never called here: creation alone has to be enough, or
    /// the worktree sits visible for however long passes before something else hides it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_default_worktree_is_invisible_to_the_project_checkout() {
        let repo = init_space_free_repo();
        let nested_root = simulated_nested_default(repo.path());
        let _env = WorktreeRootOverride::set(repo.path(), &nested_root);

        create(repo.path(), Owner::Run(5501))
            .await
            .expect("create worktree");

        let status = git_stdout(
            repo.path(),
            &[OsStr::new("status"), OsStr::new("--porcelain")],
        );
        assert_eq!(
            status, "",
            "a worktree root nested inside the project must stay invisible to its own git status"
        );
    }

    /// The mechanism behind the previous test, asserted directly: creation alone must anchor an
    /// exclude entry covering the worktree root in the repository's COMMON git directory — the one
    /// place git actually reads `info/exclude` from. Never assumed at `<repo>/.git/`: in a linked
    /// worktree `.git` is a FILE, not a directory, so that path would not even be a directory to
    /// write into.
    #[tokio::test(flavor = "current_thread")]
    async fn creation_alone_hides_the_worktree_root_from_git() {
        let repo = init_space_free_repo();
        let nested_root = simulated_nested_default(repo.path());
        let _env = WorktreeRootOverride::set(repo.path(), &nested_root);

        create(repo.path(), Owner::Run(5502))
            .await
            .expect("create worktree");

        let common_dir = git_stdout(
            repo.path(),
            &[OsStr::new("rev-parse"), OsStr::new("--git-common-dir")],
        );
        let common_dir = PathBuf::from(common_dir);
        let common_dir = if common_dir.is_absolute() {
            common_dir
        } else {
            repo.path().join(common_dir)
        };
        let exclude =
            std::fs::read_to_string(common_dir.join("info").join("exclude")).unwrap_or_default();
        let entry = format!("/{ARTIFACTS_DIR}/");
        assert!(
            exclude.lines().any(|line| line.trim() == entry),
            "creation alone must anchor an exclude entry covering the worktree root, got: {exclude:?}"
        );
    }

    /// The integration directory gained a hash suffix. A tree at the old name that THIS repository
    /// registers is retired; one that another repository registers (the collision the hash fixes)
    /// or that git does not know at all is left exactly as it was.
    #[tokio::test(flavor = "current_thread")]
    async fn a_legacy_worktree_of_this_repository_is_retired_and_a_foreign_one_is_not() {
        let base = space_free_tempdir();
        let mine = base.path().join("mine");
        let other = base.path().join("other");
        for repo in [&mine, &other] {
            std::fs::create_dir_all(repo).expect("create repository directory");
            init_repo_at(repo);
        }
        let shared = base.path().join("shared");
        std::fs::create_dir_all(&shared).expect("create shared root");
        let add = |repo: &Path, path: &Path| {
            assert!(git_ok(
                repo,
                &[
                    OsStr::new("worktree"),
                    OsStr::new("add"),
                    OsStr::new("--detach"),
                    path.as_os_str(),
                ],
            ));
        };

        // This repository's legacy tree: retired, and the new directory is free to be created.
        let legacy = shared.join("integration-app");
        let current = shared.join("integration-app-00000001");
        add(&mine, &legacy);
        retire_legacy_worktree(&mine, &legacy, &current).await;
        assert!(!legacy.exists(), "the legacy tree should be gone");
        assert!(
            !git_stdout(&mine, &[OsStr::new("worktree"), OsStr::new("list")])
                .contains("integration-app"),
            "git should no longer register it"
        );

        // Another repository's tree at the same name: untouched, still registered there.
        add(&other, &legacy);
        retire_legacy_worktree(&mine, &legacy, &current).await;
        assert!(legacy.exists(), "a foreign tree must survive");
        assert!(
            git_stdout(&other, &[OsStr::new("worktree"), OsStr::new("list")])
                .contains("integration-app")
        );

        // A plain directory git does not know: untouched.
        let plain = shared.join("integration-plain");
        std::fs::create_dir_all(&plain).expect("create plain directory");
        let plain_current = shared.join("integration-plain-00000002");
        retire_legacy_worktree(&mine, &plain, &plain_current).await;
        assert!(plain.exists(), "an unregistered directory must survive");
    }

    /// A `run-<id>` worktree left at the OLD sibling location by a daemon that predates this
    /// task's move must still be found by the sweep, or every tree already sitting there on a real
    /// machine becomes uncollectable for ever the moment the default moves.
    ///
    /// The repository is built as a child of one wrapper temp dir (`base/repo`), so the legacy
    /// root — `<parent>/nucleos-worktrees/<project>` — lands at `base/nucleos-worktrees/repo` and
    /// dies with the wrapper, rather than beside `core/`, which has confused `select_tests.py`
    /// before.
    #[tokio::test(flavor = "current_thread")]
    async fn an_orphan_at_the_legacy_sibling_root_is_still_collected() {
        let pool = test_pool().await;
        let base = space_free_tempdir();
        let repo_path = base.path().join("repo");
        std::fs::create_dir_all(&repo_path).expect("create repository directory");
        init_repo_at(&repo_path);

        // Stands in for the nested default, same as the two tests above: today it is the only
        // way to make `orphaned_worktrees` look somewhere OTHER than the legacy sibling location
        // it still uses unmodified — exactly what the eventual default change will do on its own.
        let nested_root = simulated_nested_default(&repo_path);
        let _env = WorktreeRootOverride::set(&repo_path, &nested_root);

        let legacy_root = base.path().join("nucleos-worktrees").join("repo");
        let orphan = legacy_root.join("run-77");
        std::fs::create_dir_all(&orphan).expect("create legacy orphan directory");

        let orphans = orphaned_worktrees(&pool, &repo_path, Duration::ZERO)
            .await
            .unwrap();

        assert!(
            orphans.contains(&orphan),
            "an orphan at the legacy sibling root must still be swept, or trees left there \
             before this task lands become uncollectable for ever"
        );
    }

    /// `core.fsmonitor` is a command string, and git runs it whenever it refreshes the index —
    /// measured on git 2.50.1, a `worktree add` fires it exactly once. The project root is a
    /// repository the daemon does not control, so without `-c core.fsmonitor=` provisioning a
    /// worktree executes whatever that repository named, as the daemon user. Run against the
    /// unhardened command first, where the canary file appears.
    #[tokio::test(flavor = "current_thread")]
    async fn create_does_not_run_a_command_the_target_repository_names() {
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());

        // Forward slashes both ways: git hands the value to a shell, which reads a Windows
        // backslash as an escape rather than a separator.
        let canary = root.path().join("fsmonitor-canary.txt");
        let canary_arg = canary.to_string_lossy().replace('\\', "/");
        let hook = root.path().join("fsmonitor-probe.sh");
        std::fs::write(
            &hook,
            format!("#!/bin/sh\necho fired >> '{canary_arg}'\nexit 0\n"),
        )
        .expect("write fsmonitor probe");
        let hook_arg = hook.to_string_lossy().replace('\\', "/");
        assert!(git_ok(
            repo.path(),
            &[
                OsStr::new("config"),
                OsStr::new("core.fsmonitor"),
                OsStr::new(hook_arg.as_str()),
            ],
        ));

        create(repo.path(), Owner::Run(4242))
            .await
            .expect("create worktree");

        assert!(
            !canary.exists(),
            "the target repository's core.fsmonitor command was executed"
        );
    }

    /// `catch_up` reports both outcomes as values, and leaves the conflicted one staged.
    ///
    /// The staging is the half that matters. An agent handed a conflict it must merge itself would
    /// be asking the approval queue for the merge that just failed — it would circle, and no wording
    /// gets it out. With the conflict in the files it edits and commits, which is all it ever does.
    #[tokio::test(flavor = "current_thread")]
    async fn catching_up_reports_a_clean_merge_and_leaves_a_conflicted_one_staged() {
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());

        // Two checkouts off the same commit, each committing a file. Different files merge; the
        // same file does not.
        let theirs = create(repo.path(), Owner::Item(1)).await.expect("theirs");
        std::fs::write(
            theirs.path.join("theirs.txt"),
            "theirs
",
        )
        .expect("write");
        assert!(git_ok(&theirs.path, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            &theirs.path,
            &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new("theirs")]
        ));

        let mine = create(repo.path(), Owner::Item(2)).await.expect("mine");
        std::fs::write(
            mine.path.join("mine.txt"),
            "mine
",
        )
        .expect("write");
        assert!(git_ok(&mine.path, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            &mine.path,
            &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new("mine")]
        ));

        assert_eq!(
            catch_up(&mine.path, &theirs.branch)
                .await
                .expect("catch up"),
            CatchUp::Clean
        );
        assert!(mine.path.join("theirs.txt").exists());

        // Now both touch the same file, from the commit they now share.
        let clash = create(repo.path(), Owner::Item(3)).await.expect("clash");
        for (tree, text) in [
            (
                &clash.path,
                "one
",
            ),
            (
                &mine.path, "two
",
            ),
        ] {
            std::fs::write(tree.join("clash.txt"), text).expect("write");
            assert!(git_ok(tree, &[OsStr::new("add"), OsStr::new("-A")]));
            assert!(git_ok(
                tree,
                &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new("clash")]
            ));
        }

        assert_eq!(
            catch_up(&mine.path, &clash.branch).await.expect("catch up"),
            CatchUp::Conflicted
        );
        let staged = std::fs::read_to_string(mine.path.join("clash.txt")).expect("read");
        assert!(
            staged.contains("<<<<<<<"),
            "the conflict was not left in the files for the agent to resolve: {staged}"
        );
        assert!(
            mine.path.join(".git").exists() || mine.path.join(".git").is_file(),
            "the checkout survived"
        );
    }

    /// The three states `adopt_or_create_at` exists for, walked in the order an item meets them.
    ///
    /// Nothing here is hypothetical. A stable name means the second call finds what the first left,
    /// and `git worktree add -b` refuses a branch that already exists — so without this an item that
    /// went red once would fail to provision every thirty seconds until the job's four hours ran
    /// out, on a name only it could ever use.
    #[tokio::test(flavor = "current_thread")]
    async fn an_item_tree_is_created_then_adopted_then_recreated_over_its_orphan_branch() {
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());

        // (3) Neither the tree nor the branch is there.
        let first = adopt_or_create_at(repo.path(), Owner::Item(7), None)
            .await
            .expect("create the item's tree");
        assert!(first.path.is_dir());
        assert_eq!(first.branch, "nucleos/item-7");
        std::fs::write(
            first.path.join("half-done.txt"),
            "work
",
        )
        .expect("write");

        // (1) The tree is there. The retry continues in it — with the rejected attempt's work still
        // in the checkout, which is the whole reason the name is stable.
        let adopted = adopt_or_create_at(repo.path(), Owner::Item(7), None)
            .await
            .expect("adopt the item's tree");
        assert_eq!(adopted.path, first.path);
        assert!(
            adopted.path.join("half-done.txt").exists(),
            "adoption threw away the work it exists to keep"
        );

        // (2) The branch is there and the tree is not: a crash between `worktree add` and the row
        // that records it, or a checkout removed with its branch left behind.
        std::fs::remove_dir_all(&first.path).expect("remove the checkout");
        let recreated = adopt_or_create_at(repo.path(), Owner::Item(7), None)
            .await
            .expect("recreate over the orphan branch");
        assert_eq!(recreated.path, first.path);
        assert!(recreated.path.is_dir());
        assert!(
            !recreated.path.join("half-done.txt").exists(),
            "a recreated tree is a fresh one"
        );
    }

    /// Adoption reports no base, and `record` keeps the one already stored.
    ///
    /// Where a tree STANDS is not where it was born, and the two are read for different things —
    /// collision measures against the base. A retry that overwrote the base with a fresher HEAD
    /// would make every item report `not measured` from its second attempt onward.
    #[tokio::test(flavor = "current_thread")]
    async fn adopting_a_tree_does_not_overwrite_the_base_it_was_born_on() {
        let pool = test_pool().await;
        record(
            &pool,
            Owner::Item(7),
            "proj",
            "/repo",
            "/trees/item-7",
            "nucleos/item-7",
            Some("born-here"),
        )
        .await
        .unwrap();
        record(
            &pool,
            Owner::Item(7),
            "proj",
            "/repo",
            "/trees/item-7",
            "nucleos/item-7",
            None,
        )
        .await
        .unwrap();

        let base: Option<String> = sqlx::query_scalar(
            "SELECT base_sha FROM worktrees WHERE owner_kind = 'item' AND owner_id = 7",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(base.as_deref(), Some("born-here"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_makes_a_worktree_on_its_own_branch_without_touching_the_project() {
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let head_before = git_stdout(repo.path(), &[OsStr::new("rev-parse"), OsStr::new("HEAD")]);
        let status_before = git_stdout(
            repo.path(),
            &[OsStr::new("status"), OsStr::new("--porcelain")],
        );

        let info = create(repo.path(), Owner::Run(7))
            .await
            .expect("create worktree");
        assert!(info.path.is_dir());
        assert_eq!(info.branch, "nucleos/run-7");
        let branch_listing = git_stdout(
            repo.path(),
            &[
                OsStr::new("branch"),
                OsStr::new("--list"),
                OsStr::new("nucleos/run-7"),
            ],
        );
        assert!(branch_listing.ends_with("nucleos/run-7"));

        std::fs::write(info.path.join("worktree-only.txt"), "isolated\n")
            .expect("write worktree file");
        assert!(git_ok(&info.path, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            &info.path,
            &[
                OsStr::new("commit"),
                OsStr::new("-m"),
                OsStr::new("worktree-only"),
            ],
        ));

        assert_eq!(
            git_stdout(repo.path(), &[OsStr::new("rev-parse"), OsStr::new("HEAD")]),
            head_before
        );
        assert_eq!(
            git_stdout(
                repo.path(),
                &[OsStr::new("status"), OsStr::new("--porcelain")]
            ),
            status_before
        );
        remove(repo.path(), &info.path, &[])
            .await
            .expect("remove worktree");
    }

    /// Where the tree was born, asked of git while git is the only thing that knows.
    #[tokio::test(flavor = "current_thread")]
    async fn a_new_worktree_knows_the_commit_it_branched_from() {
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let head = git_stdout(repo.path(), &[OsStr::new("rev-parse"), OsStr::new("HEAD")]);

        let info = create(repo.path(), Owner::Run(1))
            .await
            .expect("create worktree");

        assert_eq!(info.base_sha.as_deref(), Some(head.as_str()));
    }

    /// Recorded for both owners alike. The asymmetry this removes is exactly the dangerous one: if
    /// only jobs had a base, one live worktree run would put its whole project into *not measured*
    /// — the warning would switch itself off precisely while somebody was working.
    #[tokio::test(flavor = "current_thread")]
    async fn the_base_is_recorded_for_a_run_and_for_a_job_alike() {
        let pool = test_pool().await;
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());

        for owner in [Owner::Run(1), Owner::Job(1)] {
            let info = create(repo.path(), owner).await.expect("create worktree");
            record(
                &pool,
                owner,
                "project-a",
                repo.path().to_str().unwrap(),
                info.path.to_str().unwrap(),
                &info.branch,
                info.base_sha.as_deref(),
            )
            .await
            .expect("record worktree");

            let stored: Option<String> = sqlx::query_scalar(
                "SELECT base_sha FROM worktrees WHERE owner_kind = ? AND owner_id = ?",
            )
            .bind(owner.kind())
            .bind(owner.id())
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(stored, info.base_sha, "{owner:?} was left without a base");
        }

        pool.close().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_rejects_a_spaced_root() {
        let _lock = env_lock();
        let repo = init_repo();
        let spaced_root = std::env::current_dir()
            .expect("resolve current directory")
            .join("root with a space");
        let _env = WorktreeRootEnv::set(Some(&spaced_root));
        let error = match create(repo.path(), Owner::Run(8)).await {
            Ok(_) => panic!("spaced root must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    /// Paired with `remove`'s refusal of relative paths: if `create` accepted one, the pair would
    /// produce a worktree nothing could ever collect.
    #[tokio::test(flavor = "current_thread")]
    async fn create_rejects_a_relative_root() {
        let _lock = env_lock();
        let repo = init_repo();
        let _env = WorktreeRootEnv::set(Some(Path::new("relative-worktree-root")));
        let error = match create(repo.path(), Owner::Run(9)).await {
            Ok(_) => panic!("relative root must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_on_a_non_repo_errors() {
        let not_repo = tempfile::tempdir().expect("create non-repo tempdir");
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(not_repo.path(), root.path());
        assert!(create(not_repo.path(), Owner::Run(1)).await.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn preserve_commits_uncommitted_work_before_removal() {
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Run(101))
            .await
            .expect("create worktree");
        let commits_before = commit_count(repo.path(), &info.branch);

        std::fs::write(info.path.join("seed.txt"), "modified\n").expect("modify tracked file");
        std::fs::write(info.path.join("staged.txt"), "staged\n").expect("write staged file");
        assert!(git_ok(
            &info.path,
            &[OsStr::new("add"), OsStr::new("staged.txt")]
        ));
        std::fs::write(info.path.join("untracked.txt"), "untracked\n")
            .expect("write untracked file");

        // Preservation commits must bypass project hooks: a repository-controlled hook must not
        // get to turn cleanup into data loss.
        std::fs::write(
            repo.path().join(".git").join("hooks").join("pre-commit"),
            "#!/bin/sh\nexit 1\n",
        )
        .expect("write rejecting pre-commit hook");

        remove(repo.path(), &info.path, &[])
            .await
            .expect("preserve and remove worktree");

        assert!(!info.path.exists());
        assert_eq!(
            commit_count(repo.path(), &info.branch),
            commits_before + 1,
            "removal must leave exactly one preservation commit on the worktree branch"
        );
        let identity = git_stdout(
            repo.path(),
            &[
                OsStr::new("show"),
                OsStr::new("-s"),
                OsStr::new("--format=%an <%ae>"),
                OsStr::new(&info.branch),
            ],
        );
        assert_eq!(identity, "nucleos <nucleos@localhost>");
        for (path, expected) in [
            ("seed.txt", "modified"),
            ("staged.txt", "staged"),
            ("untracked.txt", "untracked"),
        ] {
            let object = format!("{}:{path}", info.branch);
            assert_eq!(
                git_stdout(
                    repo.path(),
                    &[OsStr::new("show"), OsStr::new(object.as_str())],
                ),
                expected,
                "{path} must survive in the preservation commit"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconcile_preserves_before_collecting_an_orphan() {
        let pool = test_pool().await;
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root)
             VALUES ('project-a', 'active', ?)",
        )
        .bind(repo.path().to_string_lossy().as_ref())
        .execute(&pool)
        .await
        .unwrap();
        let orphan = create(repo.path(), Owner::Run(102))
            .await
            .expect("create orphan");
        let commits_before = commit_count(repo.path(), &orphan.branch);
        std::fs::write(orphan.path.join("crash-recovery.txt"), "survived startup\n")
            .expect("write orphaned work");

        let collected = reconcile_orphaned_worktrees(&pool, Duration::ZERO, &[])
            .await
            .expect("reconcile orphaned worktrees");

        assert_eq!(collected, 1);
        assert!(!orphan.path.exists());
        assert_eq!(
            commit_count(repo.path(), &orphan.branch),
            commits_before + 1
        );
        let object = format!("{}:crash-recovery.txt", orphan.branch);
        assert_eq!(
            git_stdout(
                repo.path(),
                &[OsStr::new("show"), OsStr::new(object.as_str())],
            ),
            "survived startup"
        );
        pool.close().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_clean_worktree_is_removed_without_an_empty_commit() {
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Run(103))
            .await
            .expect("create worktree");
        let commits_before = commit_count(repo.path(), &info.branch);

        remove(repo.path(), &info.path, &[])
            .await
            .expect("remove clean worktree");

        assert!(!info.path.exists());
        assert_eq!(
            commit_count(repo.path(), &info.branch),
            commits_before,
            "a clean worktree must not gain an empty preservation commit"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_preserve_leaves_the_worktree_alone() {
        let pool = test_pool().await;
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root)
             VALUES ('project-a', 'active', ?)",
        )
        .bind(repo.path().to_string_lossy().as_ref())
        .execute(&pool)
        .await
        .unwrap();
        let info = create(repo.path(), Owner::Run(104))
            .await
            .expect("create worktree");
        let commits_before = commit_count(repo.path(), &info.branch);
        std::fs::write(info.path.join("failure.txt"), "must survive\n")
            .expect("write uncommitted work");

        // `--no-verify` does not bypass commit signing. Pointing signing at an absent binary makes
        // the preservation commit fail while leaving `git worktree remove` itself fully usable.
        assert!(git_ok(
            &info.path,
            &[
                OsStr::new("config"),
                OsStr::new("commit.gpgSign"),
                OsStr::new("true"),
            ],
        ));
        let missing_signer = root.path().join("missing-gpg.exe");
        assert!(git_ok(
            &info.path,
            &[
                OsStr::new("config"),
                OsStr::new("gpg.program"),
                missing_signer.as_os_str(),
            ],
        ));

        let collected = reconcile_orphaned_worktrees(&pool, Duration::ZERO, &[])
            .await
            .expect("reconcile should defer a failed preservation");

        assert_eq!(
            collected, 0,
            "the filesystem fallback must not count a failed preservation as collected"
        );
        assert!(info.path.is_dir(), "the worktree directory must survive");
        assert_eq!(commit_count(repo.path(), &info.branch), commits_before);
        assert_eq!(
            std::fs::read_to_string(info.path.join("failure.txt")).expect("read surviving work"),
            "must survive\n"
        );
        assert!(
            git_stdout(
                &info.path,
                &[OsStr::new("status"), OsStr::new("--porcelain")],
            )
            .contains("failure.txt"),
            "the uncommitted file must remain visible to git"
        );
        pool.close().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn release_defers_removal_on_a_failed_preserve() {
        let pool = test_pool().await;
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let run_id = insert_run(
            &pool,
            "awaiting_approval",
            None,
            "2026-07-29T00:00:00+00:00",
        )
        .await;
        let info = create_and_record(&pool, repo.path(), run_id).await;
        std::fs::write(info.path.join("failure.txt"), "must survive release\n")
            .expect("write uncommitted work");

        // `--no-verify` does not bypass commit signing. Pointing signing at an absent binary makes
        // preservation fail before release can remove the worktree.
        assert!(git_ok(
            &info.path,
            &[
                OsStr::new("config"),
                OsStr::new("commit.gpgSign"),
                OsStr::new("true"),
            ],
        ));
        let missing_signer = root.path().join("missing-gpg.exe");
        assert!(git_ok(
            &info.path,
            &[
                OsStr::new("config"),
                OsStr::new("gpg.program"),
                missing_signer.as_os_str(),
            ],
        ));

        assert_eq!(
            release(&pool, run_id).await.unwrap(),
            ReleaseOutcome::Released
        );

        assert!(info.path.is_dir(), "the worktree directory must survive");
        assert_eq!(
            std::fs::read_to_string(info.path.join("failure.txt")).expect("read surviving work"),
            "must survive release\n"
        );
        pool.close().await;
    }

    /// A release whose removal fails must not mark the row removed, or the gc sweep never sees the
    /// leftover directory again. A locked worktree makes `git worktree remove --force` refuse.
    #[tokio::test(flavor = "current_thread")]
    async fn release_keeps_the_row_registered_when_removal_fails() {
        let pool = test_pool().await;
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let run_id = insert_run(
            &pool,
            "awaiting_approval",
            None,
            "2026-07-29T00:00:00+00:00",
        )
        .await;
        let info = create_and_record(&pool, repo.path(), run_id).await;
        assert!(git_ok(
            repo.path(),
            &[
                OsStr::new("worktree"),
                OsStr::new("lock"),
                info.path.as_os_str(),
            ],
        ));

        assert_eq!(
            release(&pool, run_id).await.unwrap(),
            ReleaseOutcome::Released
        );

        assert!(
            info.path.is_dir(),
            "the locked worktree could not be removed"
        );
        let removed_at: Option<String> = sqlx::query_scalar(
            "SELECT removed_at FROM worktrees WHERE owner_kind = 'run' AND owner_id = ?",
        )
        .bind(run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            removed_at.is_none(),
            "a worktree that is still on disk must stay registered for the gc sweep"
        );
        pool.close().await;
    }

    /// The handoff between a job's nodes lives in the worktree, which is the only place the
    /// classifier lets a node write — and `preserve_uncommitted` runs `git add -A`, so left visible
    /// it would ride into the preservation commit and count against the byte ceiling, where going
    /// over blocks removal of the worktree rather than trimming the commit.
    #[tokio::test(flavor = "current_thread")]
    async fn a_jobs_handoff_files_stay_out_of_the_preservation_commit() {
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Job(41))
            .await
            .expect("create the job's worktree");

        let artifacts = prepare_artifacts(&info.path)
            .await
            .expect("prepare the job's artifacts directory");
        assert!(artifacts.is_dir());
        std::fs::write(artifacts.join("plan.json"), r#"{"items":[]}"#).expect("write a plan");
        std::fs::write(info.path.join("seed.txt"), "an item's work\n")
            .expect("modify tracked file");

        assert!(
            preserve_uncommitted(&info.path, 1_000_000)
                .await
                .expect("preserve the item's work"),
            "the tracked change alone should still produce a commit"
        );

        let handoff_object = format!("{}:{ARTIFACTS_DIR}/plan.json", info.branch);
        assert!(
            !git_ok(
                repo.path(),
                &[
                    OsStr::new("cat-file"),
                    OsStr::new("-e"),
                    OsStr::new(handoff_object.as_str()),
                ],
            ),
            "the handoff must not enter the preservation commit"
        );
        // Still on disk: the next node reads it. Excluded means invisible to git, not deleted.
        assert!(artifacts.join("plan.json").exists());
        assert_eq!(
            git_stdout(
                &info.path,
                &[OsStr::new("status"), OsStr::new("--porcelain")],
            ),
            "",
            "an excluded handoff leaves the worktree looking clean"
        );
    }

    /// The footing itself: an item's work becomes a commit, and the caller is told which one.
    #[tokio::test(flavor = "current_thread")]
    async fn a_checkpoint_commits_what_an_item_left_and_answers_with_its_sha() {
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Job(60))
            .await
            .expect("create the job's worktree");

        let before = head_sha(&info.path).await.expect("read HEAD before");
        std::fs::write(info.path.join("seed.txt"), "an item's work\n").expect("modify a file");
        std::fs::write(info.path.join("new_module.txt"), "and a new one\n").expect("add a file");

        let sha = checkpoint(&info.path).await.expect("checkpoint the item");

        assert_ne!(sha, before, "work that changed the tree must move HEAD");
        assert_eq!(
            sha,
            head_sha(&info.path).await.expect("read HEAD after"),
            "the answer has to be the commit that was just made, not some other revision"
        );
        assert_eq!(
            git_stdout(
                &info.path,
                &[OsStr::new("status"), OsStr::new("--porcelain")],
            ),
            "",
            "nothing may be left uncommitted, or the next item inherits it"
        );
    }

    /// An item that measured green without writing anything is already standing on `HEAD`.
    ///
    /// `--allow-empty` would be the lazy spelling and would mint a distinct SHA per item that
    /// distinguishes nothing — every revert target looking different and none of them meaning
    /// anything. The property worth having is that the answer is always a commit the tree IS at.
    #[tokio::test(flavor = "current_thread")]
    async fn a_checkpoint_on_a_clean_tree_answers_head_without_committing() {
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Job(61))
            .await
            .expect("create the job's worktree");

        let before = head_sha(&info.path).await.expect("read HEAD before");
        let sha = checkpoint(&info.path)
            .await
            .expect("checkpoint a clean tree");

        assert_eq!(
            sha, before,
            "a clean tree must not earn a commit of its own"
        );
    }

    /// The same door `preserve_uncommitted` keeps shut, and for the sharper reason: this one runs
    /// `add -A` on the happy path, dozens of times a night. Pointed at a plain directory inside
    /// somebody else's repository it would commit THEIR work, on a schedule.
    #[tokio::test(flavor = "current_thread")]
    async fn a_checkpoint_refuses_a_path_that_is_not_a_worktree_root() {
        let repo = init_space_free_repo();
        let inside = repo.path().join("just-a-directory");
        std::fs::create_dir(&inside).expect("create a plain directory inside the repository");
        std::fs::write(inside.join("theirs.txt"), "somebody else's work\n").expect("write");

        let error = checkpoint(&inside)
            .await
            .expect_err("a plain directory must be refused");

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            git_stdout(
                repo.path(),
                &[OsStr::new("status"), OsStr::new("--porcelain")],
            )
            .trim(),
            "?? just-a-directory/",
            "the enclosing repository's work must be exactly as untouched as it was"
        );
    }

    /// The half of the revert that `reset --hard` cannot do.
    ///
    /// A skipped item that only CREATED files has nothing for `reset` to undo, so without the clean
    /// the next item starts on top of its modules, its scratch scripts and its `__pycache__` — in a
    /// tree that looks reverted. Which is the defect this change exists to remove, in disguise.
    #[tokio::test(flavor = "current_thread")]
    async fn reverting_takes_back_created_files_and_not_only_modified_ones() {
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Job(62))
            .await
            .expect("create the job's worktree");

        let footing = checkpoint(&info.path).await.expect("take a footing");

        std::fs::write(info.path.join("seed.txt"), "the item edited this\n").expect("modify");
        std::fs::write(info.path.join("invented.txt"), "and invented this\n").expect("create");
        std::fs::create_dir(info.path.join("scratch")).expect("create a directory");
        std::fs::write(info.path.join("scratch/notes.txt"), "and this\n").expect("write");

        revert_to(&info.path, &footing).await.expect("revert");

        // Trimmed, because git's own end-of-line filter rewrites the checkout on this platform and
        // the property under test is the CONTENT, not which bytes git chose to terminate it with.
        assert_eq!(
            std::fs::read_to_string(info.path.join("seed.txt"))
                .expect("read the tracked file")
                .trim(),
            "seed",
            "a tracked edit has to be taken back"
        );
        assert!(
            !info.path.join("invented.txt").exists(),
            "a created file has to be taken back too — this is the half reset cannot do"
        );
        assert!(
            !info.path.join("scratch").exists(),
            "and a created directory with it"
        );
        assert_eq!(
            head_sha(&info.path).await.expect("read HEAD"),
            footing,
            "the tree must be standing on the footing it was given"
        );
    }

    /// A revert that cannot name its target has to say so rather than half-happen. The caller's
    /// answer to this error is to stop the job, and it can only make that choice if the tree is in
    /// a state it recognises.
    #[tokio::test(flavor = "current_thread")]
    async fn reverting_to_a_revision_that_does_not_exist_fails_and_leaves_the_work_alone() {
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Job(63))
            .await
            .expect("create the job's worktree");
        std::fs::write(info.path.join("seed.txt"), "work in progress\n").expect("modify");

        revert_to(&info.path, "0000000000000000000000000000000000000000")
            .await
            .expect_err("a revision that does not exist must be an error");

        assert_eq!(
            std::fs::read_to_string(info.path.join("seed.txt")).expect("read"),
            "work in progress\n",
            "a failed revert must not have thrown the work away on its way to failing"
        );
    }

    /// Called once per job today, but a resumed job would call it again on a tree that already has
    /// the entry. Appending it a second time is harmless to git and a lie to anyone reading the
    /// file, and the same loop that produced two would produce two hundred.
    #[tokio::test(flavor = "current_thread")]
    async fn preparing_the_handoff_twice_writes_one_exclusion() {
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Job(42))
            .await
            .expect("create the job's worktree");

        prepare_artifacts(&info.path).await.expect("first call");
        prepare_artifacts(&info.path).await.expect("second call");

        // Read from the main repository's `.git`, deliberately: that is the common directory, and
        // the only `info/exclude` git ever reads. A per-worktree copy would be inert.
        let exclude = std::fs::read_to_string(repo.path().join(".git/info/exclude"))
            .expect("read the repository's exclude file");
        let entry = format!("/{ARTIFACTS_DIR}/");
        assert_eq!(
            exclude.lines().filter(|line| line.trim() == entry).count(),
            1
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn preserve_skips_ignored_paths_and_respects_the_ceiling() {
        let repo = init_space_free_repo();
        std::fs::write(repo.path().join(".gitignore"), "ignored/\n")
            .expect("write project ignore rule");
        assert!(git_ok(repo.path(), &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            repo.path(),
            &[
                OsStr::new("commit"),
                OsStr::new("-m"),
                OsStr::new("add ignore rule"),
            ],
        ));
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Run(105))
            .await
            .expect("create worktree");
        let ceiling = 64_u64;
        let commits_before = commit_count(repo.path(), &info.branch);

        std::fs::create_dir_all(info.path.join("ignored")).expect("create ignored directory");
        std::fs::write(
            info.path.join("ignored").join("cache.bin"),
            vec![b'i'; 1024],
        )
        .expect("write ignored file above ceiling");
        std::fs::write(info.path.join("seed.txt"), "small change\n").expect("modify tracked file");
        std::fs::write(info.path.join("keep.txt"), "keep\n").expect("write small untracked file");

        assert!(
            preserve_uncommitted(&info.path, ceiling)
                .await
                .expect("preserve non-ignored changes"),
            "the helper should report that it created a commit"
        );
        assert_eq!(commit_count(repo.path(), &info.branch), commits_before + 1);
        assert_eq!(
            git_stdout(
                &info.path,
                &[OsStr::new("status"), OsStr::new("--porcelain")],
            ),
            "",
            "all non-ignored changes should be committed"
        );
        assert!(info.path.join("ignored").join("cache.bin").exists());
        let ignored_object = format!("{}:ignored/cache.bin", info.branch);
        assert!(
            !git_ok(
                repo.path(),
                &[
                    OsStr::new("cat-file"),
                    OsStr::new("-e"),
                    OsStr::new(ignored_object.as_str()),
                ],
            ),
            "a project-ignored path must not enter the preservation commit"
        );

        let commits_before_overflow = commit_count(repo.path(), &info.branch);
        std::fs::write(
            info.path.join("too-large.bin"),
            vec![b'x'; ceiling as usize + 1],
        )
        .expect("write file above ceiling");

        let error = preserve_uncommitted(&info.path, ceiling)
            .await
            .expect_err("ceiling overflow must fail before committing");

        assert_eq!(
            error.kind(),
            io::ErrorKind::InvalidData,
            "ceiling overflow must be distinguishable from a clean worktree"
        );
        assert_eq!(
            commit_count(repo.path(), &info.branch),
            commits_before_overflow,
            "overflow must not create a partial preservation commit"
        );
        assert!(info.path.is_dir());
        assert!(
            git_stdout(
                &info.path,
                &[OsStr::new("status"), OsStr::new("--porcelain")],
            )
            .contains("too-large.bin")
        );
        let overflow_object = format!("{}:too-large.bin", info.branch);
        assert!(
            !git_ok(
                repo.path(),
                &[
                    OsStr::new("cat-file"),
                    OsStr::new("-e"),
                    OsStr::new(overflow_object.as_str()),
                ],
            ),
            "overflowing content must not be partially committed"
        );
    }

    #[tokio::test]
    async fn retry_with_backoff_succeeds_after_transient_failures() {
        let attempts = AtomicUsize::new(0);
        let result = retry_with_backoff(&[Duration::ZERO, Duration::ZERO, Duration::ZERO], || {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
            async move {
                if attempt < 3 {
                    Err(io::Error::other("transient"))
                } else {
                    Ok(())
                }
            }
        })
        .await;
        assert!(result.is_ok());
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn retry_with_backoff_gives_up_after_exhausting() {
        let attempts = AtomicUsize::new(0);
        let result = retry_with_backoff(&[Duration::ZERO], || {
            attempts.fetch_add(1, Ordering::SeqCst);
            async { Err(io::Error::other("still locked")) }
        })
        .await;
        assert_eq!(
            result.expect_err("retry should fail").to_string(),
            "still locked"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn gc_collects_an_old_terminal_worktree() {
        let pool = test_pool().await;
        let run_id = insert_run(&pool, "completed", None, "2026-07-09T00:00:00+00:00").await;
        record(
            &pool,
            Owner::Run(run_id),
            "project-a",
            "/project/a",
            "/worktrees/run-1",
            "nucleos/run-1",
            None,
        )
        .await
        .unwrap();
        set_worktree_created_at(&pool, run_id, "2026-07-09T00:00:00+00:00").await;

        let candidates = gc_candidates(
            &pool,
            timestamp("2026-07-19T00:00:00+00:00"),
            chrono::Duration::hours(72),
        )
        .await
        .unwrap();

        assert_eq!(
            candidates,
            vec![WorktreeRow {
                owner_kind: "run".to_owned(),
                owner_id: run_id,
                project_id: "project-a".to_owned(),
                project_root: "/project/a".to_owned(),
                path: "/worktrees/run-1".to_owned(),
                branch: "nucleos/run-1".to_owned(),
            }]
        );
    }

    /// A verify wake resumed a conflict resolution (run R); the resume child took the worktree over
    /// and ended `interrupted`, but the escalated request still points at R and the resolver has not
    /// handed R's merge over yet. Collecting the tree now would delete the resolution's work.
    /// (`gc_collects_an_old_terminal_worktree` is the control: with no such request it is collected.)
    #[tokio::test]
    async fn gc_keeps_a_worktree_an_escalated_requests_resolution_still_points_at() {
        let pool = test_pool().await;
        let tree = "/worktrees/run-resolution";
        let resolution = insert_run(&pool, "completed", None, "2026-07-09T00:00:00+00:00").await;
        sqlx::query("UPDATE runs SET cwd = ? WHERE id = ?")
            .bind(tree)
            .bind(resolution)
            .execute(&pool)
            .await
            .unwrap();
        let child = insert_run(&pool, "interrupted", None, "2026-07-09T00:00:00+00:00").await;
        record(
            &pool,
            Owner::Run(child),
            "project-a",
            "/project/a",
            tree,
            "nucleos/run-resolution",
            None,
        )
        .await
        .unwrap();
        set_worktree_created_at(&pool, child, "2026-07-09T00:00:00+00:00").await;
        sqlx::query(
            "INSERT INTO vcs_requests
                 (op, args, project_id, project_root, origin, status, resolution_run_id, created_at)
             VALUES ('merge', '{}', 'project-a', '/project/a', 'shell', 'escalated', ?, ?)",
        )
        .bind(resolution)
        .bind("2026-07-09T00:00:00+00:00")
        .execute(&pool)
        .await
        .unwrap();

        let candidates = gc_candidates(
            &pool,
            timestamp("2026-07-19T00:00:00+00:00"),
            chrono::Duration::hours(72),
        )
        .await
        .unwrap();

        assert!(
            candidates.is_empty(),
            "the tree of an unhandled resolution is kept: {candidates:?}"
        );
    }

    /// The keep-alive ends with the resolver's interest: a request a person settled, or one a later
    /// identical merge already landed, no longer holds its resolution's tree.
    #[tokio::test]
    async fn gc_collects_a_resolution_tree_once_its_request_is_settled() {
        for later_success in [false, true] {
            let pool = test_pool().await;
            let tree = "/worktrees/run-resolution";
            let resolution =
                insert_run(&pool, "completed", None, "2026-07-09T00:00:00+00:00").await;
            sqlx::query("UPDATE runs SET cwd = ? WHERE id = ?")
                .bind(tree)
                .bind(resolution)
                .execute(&pool)
                .await
                .unwrap();
            let child = insert_run(&pool, "interrupted", None, "2026-07-09T00:00:00+00:00").await;
            record(
                &pool,
                Owner::Run(child),
                "project-a",
                "/project/a",
                tree,
                "nucleos/run-resolution",
                None,
            )
            .await
            .unwrap();
            set_worktree_created_at(&pool, child, "2026-07-09T00:00:00+00:00").await;
            sqlx::query(
                "INSERT INTO vcs_requests
                     (op, args, project_id, project_root, origin, status, resolution_run_id,
                      created_at)
                 VALUES ('merge', '{}', 'project-a', '/project/a', 'shell', 'escalated', ?, ?)",
            )
            .bind(resolution)
            .bind("2026-07-09T00:00:00+00:00")
            .execute(&pool)
            .await
            .unwrap();
            if later_success {
                sqlx::query(
                    "INSERT INTO vcs_requests
                         (op, args, project_id, project_root, origin, status, created_at)
                     VALUES ('merge', '{}', 'project-a', '/project/a', 'shell', 'succeeded', ?)",
                )
                .bind("2026-07-10T00:00:00+00:00")
                .execute(&pool)
                .await
                .unwrap();
            } else {
                sqlx::query(
                    "UPDATE vcs_requests SET settled_at = '2026-07-10T00:00:00+00:00',
                            settled_reason = 'dismissed' WHERE status = 'escalated'",
                )
                .execute(&pool)
                .await
                .unwrap();
            }

            let candidates = gc_candidates(
                &pool,
                timestamp("2026-07-19T00:00:00+00:00"),
                chrono::Duration::hours(72),
            )
            .await
            .unwrap();

            assert_eq!(
                candidates.len(),
                1,
                "a settled request releases the tree (later_success={later_success}): {candidates:?}"
            );
        }
    }

    #[tokio::test]
    async fn gc_respects_retention_boundary() {
        let pool = test_pool().await;
        let run_id = insert_run(
            &pool,
            "completed",
            Some("2026-07-18T23:00:00+00:00"),
            "2026-07-09T00:00:00+00:00",
        )
        .await;
        record(
            &pool,
            Owner::Run(run_id),
            "project-a",
            "/project/a",
            "/worktrees/run-2",
            "nucleos/run-2",
            None,
        )
        .await
        .unwrap();

        let candidates = gc_candidates(
            &pool,
            timestamp("2026-07-19T00:00:00+00:00"),
            chrono::Duration::hours(72),
        )
        .await
        .unwrap();

        assert!(candidates.is_empty());
    }

    #[tokio::test]
    async fn gc_never_collects_a_pinned_awaiting_approval_worktree() {
        let pool = test_pool().await;
        let run_id = insert_run(
            &pool,
            "awaiting_approval",
            None,
            "2026-07-09T00:00:00+00:00",
        )
        .await;
        record(
            &pool,
            Owner::Run(run_id),
            "project-a",
            "/project/a",
            "/worktrees/run-3",
            "nucleos/run-3",
            None,
        )
        .await
        .unwrap();
        set_worktree_created_at(&pool, run_id, "2026-07-09T00:00:00+00:00").await;

        let candidates = gc_candidates(
            &pool,
            timestamp("2026-07-19T00:00:00+00:00"),
            chrono::Duration::hours(72),
        )
        .await
        .unwrap();

        assert!(candidates.is_empty());
    }

    #[tokio::test]
    async fn gc_skips_already_removed_rows() {
        let pool = test_pool().await;
        let run_id = insert_run(
            &pool,
            "failed",
            Some("2026-07-09T00:00:00+00:00"),
            "2026-07-09T00:00:00+00:00",
        )
        .await;
        record(
            &pool,
            Owner::Run(run_id),
            "project-a",
            "/project/a",
            "/worktrees/run-4",
            "nucleos/run-4",
            None,
        )
        .await
        .unwrap();
        mark_removed(&pool, Owner::Run(run_id)).await.unwrap();

        let candidates = gc_candidates(
            &pool,
            timestamp("2026-07-19T00:00:00+00:00"),
            chrono::Duration::hours(72),
        )
        .await
        .unwrap();

        assert!(candidates.is_empty());
    }

    #[tokio::test]
    async fn gc_never_collects_a_running_run() {
        let pool = test_pool().await;
        let run_id = insert_run(&pool, "running", None, "2026-07-09T00:00:00+00:00").await;
        record(
            &pool,
            Owner::Run(run_id),
            "project-a",
            "/project/a",
            "/worktrees/run-5",
            "nucleos/run-5",
            None,
        )
        .await
        .unwrap();
        set_worktree_created_at(&pool, run_id, "2026-07-09T00:00:00+00:00").await;

        let candidates = gc_candidates(
            &pool,
            timestamp("2026-07-19T00:00:00+00:00"),
            chrono::Duration::hours(72),
        )
        .await
        .unwrap();

        assert!(candidates.is_empty());
    }

    #[tokio::test]
    async fn record_then_mark_removed_roundtrips() {
        let pool = test_pool().await;
        let run_id = insert_run(
            &pool,
            "cancelled",
            Some("2026-07-09T00:00:00+00:00"),
            "2026-07-09T00:00:00+00:00",
        )
        .await;
        record(
            &pool,
            Owner::Run(run_id),
            "project-a",
            "/project/a",
            "/worktrees/run-6",
            "nucleos/run-6",
            None,
        )
        .await
        .unwrap();
        let now = timestamp("2026-07-19T00:00:00+00:00");

        assert_eq!(
            gc_candidates(&pool, now, chrono::Duration::hours(72))
                .await
                .unwrap()
                .len(),
            1
        );

        mark_removed(&pool, Owner::Run(run_id)).await.unwrap();

        assert!(
            gc_candidates(&pool, now, chrono::Duration::hours(72))
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_job_and_a_run_can_each_own_a_worktree_with_the_same_id() {
        let pool = test_pool().await;

        record(
            &pool,
            Owner::Run(1),
            "project-a",
            "/project/a",
            "/worktrees/run-1",
            "nucleos/run-1",
            None,
        )
        .await
        .expect("record run-owned worktree");
        record(
            &pool,
            Owner::Job(1),
            "project-a",
            "/project/a",
            "/worktrees/job-1",
            "nucleos/job-1",
            None,
        )
        .await
        .expect("record job-owned worktree");

        // Same numeric id, different kind. Keying on `owner_id` alone would make the second insert a
        // constraint violation and the `expect` above would panic, so this count tests the composite
        // key rather than restating it.
        let live: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM worktrees WHERE removed_at IS NULL")
                .fetch_one(&pool)
                .await
                .expect("count live worktrees");
        assert_eq!(live, 2);
    }

    #[tokio::test]
    async fn a_job_worktree_is_not_collected_by_a_run_of_the_same_id() {
        let pool = test_pool().await;
        // A terminal run, old enough to be collectable, whose id the job then reuses. Run ids and
        // job ids come from different sequences, so this collision is ordinary, not contrived — and
        // the GC joins on the bare id, so only `owner_kind = 'run'` keeps the two apart.
        let run_id = insert_run(
            &pool,
            "completed",
            Some("2026-07-09T00:00:00+00:00"),
            "2026-07-09T00:00:00+00:00",
        )
        .await;
        record(
            &pool,
            Owner::Job(run_id),
            "project-a",
            "/project/a",
            "/worktrees/job-1",
            "nucleos/job-1",
            None,
        )
        .await
        .unwrap();
        set_worktree_created_at_for(&pool, Owner::Job(run_id), "2026-07-09T00:00:00+00:00").await;

        let candidates = gc_candidates(
            &pool,
            timestamp("2026-07-19T00:00:00+00:00"),
            chrono::Duration::hours(72),
        )
        .await
        .unwrap();

        assert!(
            candidates.is_empty(),
            "a job's worktree must not be collected because a run happens to share its id"
        );
    }

    async fn insert_job(
        pool: &sqlx::SqlitePool,
        status: &str,
        completed_at: Option<&str>,
        created_at: &str,
    ) -> i64 {
        sqlx::query(
            "INSERT INTO jobs (project_id, project_root, status, max_items, created_at, completed_at)
             VALUES ('project-a', '/project/a', ?, 5, ?, ?)",
        )
        .bind(status)
        .bind(created_at)
        .bind(completed_at)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    #[tokio::test]
    async fn gc_collects_a_finished_jobs_worktree() {
        let pool = test_pool().await;
        let job_id = insert_job(
            &pool,
            "completed",
            Some("2026-07-09T00:00:00+00:00"),
            "2026-07-09T00:00:00+00:00",
        )
        .await;
        record(
            &pool,
            Owner::Job(job_id),
            "project-a",
            "/project/a",
            "/worktrees/job-9",
            "nucleos/job-9",
            None,
        )
        .await
        .unwrap();
        set_worktree_created_at_for(&pool, Owner::Job(job_id), "2026-07-09T00:00:00+00:00").await;

        let candidates = gc_candidates(
            &pool,
            timestamp("2026-07-19T00:00:00+00:00"),
            chrono::Duration::hours(72),
        )
        .await
        .unwrap();

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].owner_kind, "job");
        assert_eq!(candidates[0].owner_id, job_id);
    }

    #[tokio::test]
    async fn gc_never_collects_a_live_jobs_worktree_however_old() {
        let pool = test_pool().await;
        // `waiting` is the sharpest case: an hourly budget limit can hold a job there for a long
        // time, so age alone must never make its worktree collectable. The job is coming back to
        // it, and deleting it would destroy work a gate had already measured as good.
        let job_id = insert_job(&pool, "waiting", None, "2020-01-01T00:00:00+00:00").await;
        record(
            &pool,
            Owner::Job(job_id),
            "project-a",
            "/project/a",
            "/worktrees/job-10",
            "nucleos/job-10",
            None,
        )
        .await
        .unwrap();
        set_worktree_created_at_for(&pool, Owner::Job(job_id), "2020-01-01T00:00:00+00:00").await;

        let candidates = gc_candidates(
            &pool,
            timestamp("2030-01-01T00:00:00+00:00"),
            chrono::Duration::hours(72),
        )
        .await
        .unwrap();

        assert!(candidates.is_empty(), "a live job keeps its worktree");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn gc_removes_an_expired_terminal_worktree_and_marks_and_feeds() {
        let pool = test_pool().await;
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let run_id = insert_run(
            &pool,
            "completed",
            Some("2026-07-09T00:00:00+00:00"),
            "2026-07-09T00:00:00+00:00",
        )
        .await;
        let info = create_and_record(&pool, repo.path(), run_id).await;
        let now = timestamp("2026-07-19T00:00:00+00:00");

        gc_pass(&pool, now, chrono::Duration::hours(72), &[]).await;

        assert!(!info.path.exists());
        let removed_at: Option<String> = sqlx::query_scalar(
            "SELECT removed_at FROM worktrees WHERE owner_kind = 'run' AND owner_id = ?",
        )
        .bind(run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(removed_at.is_some());
        assert!(
            gc_candidates(&pool, now, chrono::Duration::hours(72))
                .await
                .unwrap()
                .is_empty()
        );
        let entries = crate::feed::list_feed(&pool, Some("project-a"), 50)
            .await
            .unwrap();
        assert!(
            entries
                .iter()
                .any(|entry| entry.kind == "worktree_removed" && entry.run_id == Some(run_id))
        );
        let expected = format!("run:{run_id}");
        assert!(
            entries
                .iter()
                .filter(|entry| entry.kind == "worktree_removed")
                .all(|entry| entry.subject.as_deref() == Some(expected.as_str())),
            "a collected run's worktree is a line about that run: {entries:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn gc_leaves_a_pinned_awaiting_approval_worktree() {
        let pool = test_pool().await;
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let run_id = insert_run(
            &pool,
            "awaiting_approval",
            None,
            "2026-07-09T00:00:00+00:00",
        )
        .await;
        let info = create_and_record(&pool, repo.path(), run_id).await;

        gc_pass(
            &pool,
            timestamp("2026-07-19T00:00:00+00:00"),
            chrono::Duration::hours(72),
            &[],
        )
        .await;

        assert!(info.path.exists());
        let removed_at: Option<String> = sqlx::query_scalar(
            "SELECT removed_at FROM worktrees WHERE owner_kind = 'run' AND owner_id = ?",
        )
        .bind(run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(removed_at.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn gc_keeps_an_unmerged_branch_and_deletes_a_merged_branch() {
        let pool = test_pool().await;
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let unmerged_run_id = insert_run(
            &pool,
            "completed",
            Some("2026-07-09T00:00:00+00:00"),
            "2026-07-09T00:00:00+00:00",
        )
        .await;
        let unmerged = create_and_record(&pool, repo.path(), unmerged_run_id).await;
        std::fs::write(unmerged.path.join("unmerged.txt"), "unreviewed\n")
            .expect("write unmerged change");
        assert!(git_ok(
            &unmerged.path,
            &[OsStr::new("add"), OsStr::new("-A")]
        ));
        assert!(git_ok(
            &unmerged.path,
            &[
                OsStr::new("commit"),
                OsStr::new("-m"),
                OsStr::new("unmerged work"),
            ]
        ));

        let merged_run_id = insert_run(
            &pool,
            "completed",
            Some("2026-07-09T00:00:00+00:00"),
            "2026-07-09T00:00:00+00:00",
        )
        .await;
        let merged = create_and_record(&pool, repo.path(), merged_run_id).await;

        gc_pass(
            &pool,
            timestamp("2026-07-19T00:00:00+00:00"),
            chrono::Duration::hours(72),
            &[],
        )
        .await;

        assert!(!unmerged.path.exists());
        assert!(!merged.path.exists());
        assert!(
            !git_stdout(
                repo.path(),
                &[
                    OsStr::new("branch"),
                    OsStr::new("--list"),
                    OsStr::new(&unmerged.branch),
                ],
            )
            .is_empty()
        );
        assert!(
            git_stdout(
                repo.path(),
                &[
                    OsStr::new("branch"),
                    OsStr::new("--list"),
                    OsStr::new(&merged.branch),
                ],
            )
            .is_empty()
        );
        let entries = crate::feed::list_feed(&pool, Some("project-a"), 50)
            .await
            .unwrap();
        assert!(entries.iter().any(|entry| {
            entry.kind == "worktree_branch_kept"
                && entry.run_id == Some(unmerged_run_id)
                && entry.summary.contains(&unmerged.branch)
        }));
        assert!(
            entries.iter().any(
                |entry| entry.kind == "worktree_removed" && entry.run_id == Some(merged_run_id)
            )
        );
    }

    /// A worktree whose directory is already gone is the outcome the GC is trying to reach, so it
    /// has to converge on it. `git worktree remove` fails on a path git no longer knows about, and
    /// the failure arm never marked the row — so the same candidate came back every half hour,
    /// ran the full backoff, failed again and appended another feed row, forever. Someone deleting
    /// a stale directory by hand was enough to start it.
    #[tokio::test(flavor = "current_thread")]
    async fn gc_converges_when_the_directory_is_already_gone() {
        let pool = test_pool().await;
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let run_id = insert_run(
            &pool,
            "completed",
            Some("2026-07-09T00:00:00+00:00"),
            "2026-07-09T00:00:00+00:00",
        )
        .await;
        let info = create_and_record(&pool, repo.path(), run_id).await;
        try_remove_once(repo.path(), &info.path)
            .await
            .expect("pre-remove worktree");
        assert!(!info.path.exists(), "the fixture must leave no directory");

        gc_pass(
            &pool,
            timestamp("2026-07-19T00:00:00+00:00"),
            chrono::Duration::hours(72),
            &[],
        )
        .await;

        let removed_at: Option<String> = sqlx::query_scalar(
            "SELECT removed_at FROM worktrees WHERE owner_kind = 'run' AND owner_id = ?",
        )
        .bind(run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            removed_at.is_some(),
            "a vanished directory must retire its row, not be retried forever"
        );

        // A second pass must find nothing left to do, which is the property "converges" means.
        let before = crate::feed::list_feed(&pool, Some("project-a"), 50)
            .await
            .unwrap()
            .len();
        gc_pass(
            &pool,
            timestamp("2026-07-19T01:00:00+00:00"),
            chrono::Duration::hours(72),
            &[],
        )
        .await;
        let after = crate::feed::list_feed(&pool, Some("project-a"), 50)
            .await
            .unwrap();
        assert_eq!(after.len(), before, "the second pass must be a no-op");
        assert!(
            !after.iter().any(|entry| entry.kind == "worktree_gc_failed"),
            "a directory that is already gone is not a failure"
        );
    }

    /// The feed row IS the Telegram notification, and the GC wrote one per half-hour pass while the
    /// same worktree failed the same way: 77 notices in 38 hours for run-900388 (2026-09-02..04),
    /// none of them news after the first. A repeat of the identical failure stays in the log; the
    /// feed hears about a failure once, and again only when what fails changes.
    #[tokio::test(flavor = "current_thread")]
    async fn gc_reports_a_repeated_identical_failure_once() {
        let pool = test_pool().await;
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let run_id = insert_run(
            &pool,
            "completed",
            Some("2026-07-09T00:00:00+00:00"),
            "2026-07-09T00:00:00+00:00",
        )
        .await;
        let info = create_and_record(&pool, repo.path(), run_id).await;
        std::fs::write(
            info.path.join("failure.txt"),
            "must survive
",
        )
        .expect("write uncommitted work");
        // The same persistent failure `a_failed_preserve_leaves_the_worktree_alone` uses: signing
        // through an absent binary makes every preservation commit fail, pass after pass.
        assert!(git_ok(
            &info.path,
            &[
                OsStr::new("config"),
                OsStr::new("commit.gpgSign"),
                OsStr::new("true"),
            ],
        ));
        let missing_signer = root.path().join("missing-gpg.exe");
        assert!(git_ok(
            &info.path,
            &[
                OsStr::new("config"),
                OsStr::new("gpg.program"),
                missing_signer.as_os_str(),
            ],
        ));
        let retention = chrono::Duration::hours(72);
        let first = timestamp("2026-07-19T00:00:00+00:00");

        gc_pass(&pool, first, retention, &[]).await;
        gc_pass(&pool, first + chrono::Duration::minutes(30), retention, &[]).await;
        gc_pass(&pool, first + chrono::Duration::hours(1), retention, &[]).await;

        assert!(
            info.path.is_dir(),
            "the worktree must survive a failed preservation"
        );
        let failures = crate::feed::list_feed(&pool, Some("project-a"), 50)
            .await
            .unwrap()
            .into_iter()
            .filter(|entry| entry.kind == "worktree_gc_failed")
            .collect::<Vec<_>>();
        assert_eq!(
            failures.len(),
            1,
            "three passes failing identically must produce one feed row, not three: {failures:?}"
        );
        assert_eq!(failures[0].run_id, Some(run_id));
        pool.close().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn release_discards_a_pinned_worktree() {
        let pool = test_pool().await;
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let run_id = insert_run(
            &pool,
            "awaiting_approval",
            None,
            "2026-07-19T00:00:00+00:00",
        )
        .await;
        let info = create_and_record(&pool, repo.path(), run_id).await;

        assert_eq!(
            release(&pool, run_id).await.unwrap(),
            ReleaseOutcome::Released
        );

        assert!(!info.path.exists());
        let removed_at: Option<String> = sqlx::query_scalar(
            "SELECT removed_at FROM worktrees WHERE owner_kind = 'run' AND owner_id = ?",
        )
        .bind(run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(removed_at.is_some());
        let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "cancelled");
        let entries = crate::feed::list_feed(&pool, Some("project-a"), 50)
            .await
            .unwrap();
        assert!(
            entries
                .iter()
                .any(|entry| { entry.kind == "worktree_released" && entry.run_id == Some(run_id) })
        );
        let expected = format!("run:{run_id}");
        assert!(
            entries
                .iter()
                .all(|entry| entry.subject.as_deref() == Some(expected.as_str())),
            "every line a release writes is about the released run: {entries:?}"
        );
    }

    #[tokio::test]
    async fn release_frees_the_exclusivity_slot() {
        let pool = test_pool().await;
        let run_id = insert_run(
            &pool,
            "awaiting_approval",
            None,
            "2026-07-19T00:00:00+00:00",
        )
        .await;

        assert_eq!(
            release(&pool, run_id).await.unwrap(),
            ReleaseOutcome::Released
        );

        let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "cancelled");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn release_of_a_non_awaiting_run_is_rejected() {
        let pool = test_pool().await;
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let run_id = insert_run(&pool, "running", None, "2026-07-19T00:00:00+00:00").await;
        let info = create_and_record(&pool, repo.path(), run_id).await;

        assert_eq!(
            release(&pool, run_id).await.unwrap(),
            ReleaseOutcome::NotAwaitingApproval
        );

        assert!(info.path.exists());
        let removed_at: Option<String> = sqlx::query_scalar(
            "SELECT removed_at FROM worktrees WHERE owner_kind = 'run' AND owner_id = ?",
        )
        .bind(run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(removed_at.is_none());
        let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "running");

        remove(repo.path(), &info.path, &[])
            .await
            .expect("remove worktree");
    }

    /// Release is not a quick write: `git worktree remove` retries on a backoff that can run for
    /// half a minute, and everything the run's status meant when the call started can change inside
    /// that window — a cancel, or an approval that supersedes the run and hands its worktree to a
    /// resume. Checking the status and then writing it are therefore two decisions about two
    /// different moments unless the check lives inside the write.
    #[tokio::test(flavor = "current_thread")]
    async fn release_never_overwrites_a_status_written_under_it() {
        use std::future::Future;

        // A file-backed pool with room for a second connection: the test writes to the same rows
        // while the release future is mid-flight, which a single-connection pool would deadlock on.
        let db = crate::storage::TempDb::new().await;
        let pool = db.pool.clone();
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let run_id = insert_run(
            &pool,
            "awaiting_approval",
            None,
            "2026-07-28T00:00:00+00:00",
        )
        .await;
        let info = create_and_record(&pool, repo.path(), run_id).await;

        // Driven by hand so the status can be moved at a chosen point rather than a hoped-for one:
        // once the worktree is gone from disk, which is past the status check and, unguarded, still
        // short of the `cancelled` write.
        let mut releasing = Box::pin(release(&pool, run_id));
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let mut removed = false;
        for _ in 0..10_000 {
            assert!(
                releasing.as_mut().poll(&mut context).is_pending(),
                "release finished before the status could move under it"
            );
            if !info.path.exists() {
                removed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(removed, "the worktree was never removed");

        // Whatever finalises the run next — here, an approval superseding it.
        sqlx::query("UPDATE runs SET status = 'superseded' WHERE id = ?")
            .bind(run_id)
            .execute(&pool)
            .await
            .unwrap();

        let outcome = loop {
            if let std::task::Poll::Ready(outcome) = releasing.as_mut().poll(&mut context) {
                break outcome.expect("release should not fail");
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        };

        // Honest either way: the claim that authorised this release happened before the status
        // moved, so the worktree really was this call's to discard.
        assert_eq!(outcome, ReleaseOutcome::Released);
        let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            status, "superseded",
            "release must not stamp `cancelled` over a status it did not read"
        );
        db.close().await;
    }

    #[tokio::test]
    async fn release_of_an_unknown_run_is_not_found() {
        let pool = test_pool().await;

        assert_eq!(
            release(&pool, i64::MAX).await.unwrap(),
            ReleaseOutcome::NotFound
        );
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_real_file_lock_blocks_then_clears() {
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Run(9))
            .await
            .expect("create worktree");
        let handle = OpenOptions::new()
            .read(true)
            .write(true)
            .open(info.path.join("seed.txt"))
            .expect("open a Windows file handle");

        let first_attempt = try_remove_once(repo.path(), &info.path).await;
        drop(handle);
        eprintln!(
            "real Windows file lock blocked removal: {}",
            first_attempt.is_err()
        );

        if first_attempt.is_err() {
            assert!(remove(repo.path(), &info.path, &[]).await.is_ok());
        } else {
            // Rust's standard Windows open mode may share delete access. In that case Git can remove
            // the worktree immediately; keep the meaningful eventual-success assertion.
        }
        assert!(!info.path.exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn orphan_sweep_ignores_a_directory_a_live_row_accounts_for() {
        let pool = test_pool().await;
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let run_id = insert_run(&pool, "running", None, "2026-07-27T00:00:00+00:00").await;
        create_and_record(&pool, repo.path(), run_id).await;

        // Old enough to collect, but a live row explains it — this is the pinned-worktree case, and
        // collecting it would delete work an approval is still waiting on.
        assert!(
            orphaned_worktrees(&pool, repo.path(), Duration::ZERO)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn orphan_sweep_finds_a_directory_no_live_row_explains() {
        let pool = test_pool().await;
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());

        // A crash between `git worktree add` and the row INSERT: on disk, unknown to the database.
        let unrecorded = create(repo.path(), Owner::Run(41))
            .await
            .expect("create worktree");
        // A removal that set `removed_at` but whose files never went away.
        let leaked_run = insert_run(&pool, "completed", None, "2026-07-27T00:00:00+00:00").await;
        let leaked = create_and_record(&pool, repo.path(), leaked_run).await;
        mark_removed(&pool, Owner::Run(leaked_run)).await.unwrap();
        // Not ours, whatever its age.
        let stranger = root.path().join("not-a-run");
        std::fs::create_dir_all(&stranger).expect("create unrelated directory");

        let mut orphans = orphaned_worktrees(&pool, repo.path(), Duration::ZERO)
            .await
            .unwrap();
        orphans.sort();
        let mut expected = vec![unrecorded.path.clone(), leaked.path.clone()];
        expected.sort();
        assert_eq!(orphans, expected);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_unaccounted_job_directory_is_sweepable() {
        let pool = test_pool().await;
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());

        // Nothing creates a `job-*` worktree yet. The sweeper has to recognise the name *before*
        // the first one exists: a directory it does not recognise is one it never collects, so a
        // name taught later leaves every job worktree made in the meantime leaking forever, with
        // nothing to report it.
        let orphan = create(repo.path(), Owner::Job(3))
            .await
            .expect("create job worktree");

        let orphans = orphaned_worktrees(&pool, repo.path(), Duration::ZERO)
            .await
            .unwrap();

        assert_eq!(orphans, vec![orphan.path.clone()]);
    }

    #[test]
    fn an_artifacts_directory_is_not_a_worktree() {
        // The sweeper deletes what this returns, so a looser parse — splitting on `.`, say — would
        // read a sibling artifacts directory as its job and take it too.
        assert_eq!(owner_from_dir_name("job-5.artifacts"), None);
        assert_eq!(owner_from_dir_name("job-5"), Some(Owner::Job(5)));
        assert_eq!(owner_from_dir_name("run-5"), Some(Owner::Run(5)));
        assert_eq!(owner_from_dir_name("not-a-run"), None);
    }

    /// The integration worktree is the daemon's own, and nothing in `vcs.rs` protects it from the
    /// sweeper — only this module's naming rule does. The `run-99` directory is the control: without
    /// it a sweeper that returned nothing at all would pass this test while collecting everything.
    #[tokio::test]
    async fn the_integration_worktree_is_not_an_orphan() {
        let pool = test_pool().await;
        let container = space_free_tempdir();
        let project_root = container.path().join("repo");
        let roots = container.path().join("worktrees");
        let _env = WorktreeRootOverride::set(&project_root, roots.as_path());

        let integration = crate::execution::git_exec::integration_worktree(&project_root);
        std::fs::create_dir_all(&integration).expect("create the integration worktree directory");
        std::fs::create_dir_all(roots.join("run-99")).expect("create the control directory");

        let orphans = orphaned_worktrees(&pool, &project_root, Duration::ZERO)
            .await
            .expect("sweep");

        assert!(
            orphans.contains(&roots.join("run-99")),
            "the control must be collected, or this test proves nothing"
        );
        assert!(
            !orphans.contains(&integration),
            "the daemon's own worktree must never be swept"
        );
    }

    /// The post-merge gate's worktree is protected by name, like the integration one: no `Owner`
    /// variant, no `worktrees` row. The `run-99` directory is the control, as above.
    #[tokio::test]
    async fn the_postgate_worktree_is_not_an_orphan() {
        let pool = test_pool().await;
        let container = space_free_tempdir();
        let project_root = container.path().join("repo");
        let roots = container.path().join("worktrees");
        let _env = WorktreeRootOverride::set(&project_root, roots.as_path());

        let postgate = crate::verify::postgate::postgate_worktree(&project_root);
        std::fs::create_dir_all(&postgate).expect("create the postgate worktree directory");
        let probe = crate::verify::probe::probe_worktree(&project_root);
        std::fs::create_dir_all(&probe).expect("create the probe worktree directory");
        std::fs::create_dir_all(roots.join("run-99")).expect("create the control directory");

        let orphans = orphaned_worktrees(&pool, &project_root, Duration::ZERO)
            .await
            .expect("sweep");

        assert!(
            orphans.contains(&roots.join("run-99")),
            "the control must be collected, or this test proves nothing"
        );
        assert!(
            !orphans.contains(&postgate),
            "the post-merge gate's worktree must never be swept"
        );
        assert!(
            !orphans.contains(&probe),
            "the proof worktree must never be swept"
        );
        assert_eq!(owner_from_dir_name("postgate-repo"), None);
        assert_eq!(owner_from_dir_name("probe-repo"), None);
        // A project named `probe-repo` has the postgate tree `postgate-probe-repo`; the proof tree
        // of the project `repo` must not be that directory.
        let lookalike = container.path().join("probe-repo");
        assert_ne!(
            crate::verify::probe::probe_worktree(&project_root),
            crate::verify::postgate::postgate_worktree(&lookalike)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn orphan_sweep_leaves_a_young_directory_alone() {
        let pool = test_pool().await;
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        create(repo.path(), Owner::Run(42))
            .await
            .expect("create worktree");

        // Freshly made and unrecorded looks exactly like a run mid-way through starting up, so the
        // age gate is what stops the sweep from deleting a worktree out from under a live run.
        assert!(
            orphaned_worktrees(&pool, repo.path(), ORPHAN_MIN_AGE)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconcile_collects_orphans_for_every_known_root() {
        let pool = test_pool().await;
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        sqlx::query("INSERT INTO autopilot_state (project_id, mode, project_root) VALUES ('project-a', 'active', ?)")
            .bind(repo.path().to_string_lossy().as_ref())
            .execute(&pool)
            .await
            .unwrap();
        let orphan = create(repo.path(), Owner::Run(43))
            .await
            .expect("create worktree");

        let collected = reconcile_orphaned_worktrees(&pool, Duration::ZERO, &[])
            .await
            .unwrap();

        assert_eq!(collected, 1);
        assert!(!orphan.path.exists());
    }

    /// Under a shared `NUCLEOS_WORKTREE_ROOT`, project A's sweep must not collect project B's tree.
    /// A's git does not list it, which is the very `Absent` that used to let `collect_by_hand`
    /// delete it. A's own orphan is the control.
    #[tokio::test(flavor = "current_thread")]
    async fn a_shared_root_sweep_leaves_another_repositorys_tree_alone() {
        let pool = test_pool().await;
        let repo_a = init_repo();
        let repo_b = init_repo();
        let root = space_free_tempdir();
        let _env_a = WorktreeRootOverride::set(repo_a.path(), root.path());
        let _env_b = WorktreeRootOverride::set(repo_b.path(), root.path());
        sqlx::query("INSERT INTO autopilot_state (project_id, mode, project_root) VALUES ('project-a', 'active', ?)")
            .bind(repo_a.path().to_string_lossy().as_ref())
            .execute(&pool)
            .await
            .unwrap();
        let ours = create(repo_a.path(), Owner::Run(45))
            .await
            .expect("create A's worktree");
        let theirs = create(repo_b.path(), Owner::Run(46))
            .await
            .expect("create B's worktree");

        let orphans = orphaned_worktrees(&pool, repo_a.path(), Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(orphans, vec![ours.path.clone()]);

        let collected = reconcile_orphaned_worktrees(&pool, Duration::ZERO, &[])
            .await
            .unwrap();
        assert_eq!(collected, 1);
        assert!(!ours.path.exists(), "the control must be collected");
        assert!(
            theirs.path.join(".git").exists(),
            "project A's sweep deleted project B's worktree"
        );
    }

    /// Points `repo`'s hooks (shared by all its worktrees) at a directory holding one
    /// `pre-merge-commit` with `body`.
    fn install_pre_merge_commit(repo: &Path, hooks: &Path, body: &str) {
        std::fs::create_dir_all(hooks).expect("create hooks directory");
        let hook = hooks.join("pre-merge-commit");
        std::fs::write(&hook, format!("#!/bin/sh\n{body}\n")).expect("write hook");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))
                .expect("make hook executable");
        }
        assert!(git_ok(
            repo,
            &[
                OsStr::new("config"),
                OsStr::new("core.hooksPath"),
                hooks.as_os_str(),
            ],
        ));
    }

    /// Commits `name` in `tree`, so two checkouts diverge and a merge between them is a real one.
    fn commit_file(tree: &Path, name: &str) {
        std::fs::write(tree.join(name), "content\n").expect("write");
        assert!(git_ok(tree, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            tree,
            &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new(name)]
        ));
    }

    /// The repository's queue guard refuses a merge that does not carry `NUCLEOS_QUEUE_EXEC`, and
    /// an item merge into a job's tree is the queue's own. Without the marker every item merge was
    /// refused by the hook and recorded `conflicted`. The plain `git merge` is the control: it
    /// proves the hook really runs.
    #[tokio::test(flavor = "current_thread")]
    async fn an_item_merge_carries_the_queue_marker_past_the_merge_guard() {
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let hooks = root.path().join("hooks");
        install_pre_merge_commit(
            repo.path(),
            &hooks,
            "[ -n \"$NUCLEOS_QUEUE_EXEC\" ] || exit 1",
        );

        let job = create(repo.path(), Owner::Job(1)).await.expect("job");
        let item = create(repo.path(), Owner::Item(2)).await.expect("item");
        commit_file(&job.path, "job.txt");
        commit_file(&item.path, "item.txt");

        let by_hand = Command::new("git")
            .arg("-C")
            .arg(&job.path)
            .args(["merge", "--no-ff", "--no-edit", &item.branch])
            .env_remove(crate::execution::git_exec::QUEUE_MARKER)
            .output()
            .expect("git should start");
        assert!(!by_hand.status.success(), "the guard hook did not run");
        let _ = Command::new("git")
            .arg("-C")
            .arg(&job.path)
            .args(["merge", "--abort"])
            .status();

        assert!(
            merge_branch(&job.path, &item.branch)
                .await
                .expect("merge the item"),
            "the queue's own merge was refused by the queue guard"
        );
        assert!(job.path.join("item.txt").exists());
    }

    /// A merge that starts and is then refused — here by a `pre-merge-commit` hook — leaves
    /// MERGE_HEAD with no conflict in it. `catch_up` reports that as an error and must not leave
    /// the merge half-done for the next one to trip over.
    #[tokio::test(flavor = "current_thread")]
    async fn a_refused_catch_up_leaves_no_merge_in_progress() {
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let hooks = root.path().join("hooks");
        install_pre_merge_commit(repo.path(), &hooks, "exit 1");

        let theirs = create(repo.path(), Owner::Item(1)).await.expect("theirs");
        let mine = create(repo.path(), Owner::Item(2)).await.expect("mine");
        commit_file(&theirs.path, "theirs.txt");
        commit_file(&mine.path, "mine.txt");

        assert!(catch_up(&mine.path, &theirs.branch).await.is_err());
        assert!(
            !git_ok(
                &mine.path,
                &[
                    OsStr::new("rev-parse"),
                    OsStr::new("-q"),
                    OsStr::new("--verify"),
                    OsStr::new("MERGE_HEAD"),
                ],
            ),
            "a refused catch-up left MERGE_HEAD behind"
        );
        assert!(!mine.path.join("theirs.txt").exists());
    }

    /// An item branch whose tree is gone but which carries commits nothing else holds — a
    /// checkpoint, or the sweep's preservation commit — is re-attached, never `branch -D`'d.
    #[tokio::test(flavor = "current_thread")]
    async fn recreating_an_item_tree_reattaches_a_branch_with_unmerged_work() {
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());

        let first = adopt_or_create_at(repo.path(), Owner::Item(8), None)
            .await
            .expect("create the item's tree");
        commit_file(&first.path, "checkpoint.txt");
        let checkpoint = git_stdout(&first.path, &[OsStr::new("rev-parse"), OsStr::new("HEAD")]);
        std::fs::remove_dir_all(&first.path).expect("remove the checkout");

        let again = adopt_or_create_at(repo.path(), Owner::Item(8), None)
            .await
            .expect("re-attach the item's branch");
        assert_eq!(again.path, first.path);
        assert!(
            again.path.join("checkpoint.txt").exists(),
            "the checkpointed work is gone from the recreated tree"
        );
        assert_eq!(
            git_stdout(
                repo.path(),
                &[OsStr::new("rev-parse"), OsStr::new("nucleos/item-8")]
            ),
            checkpoint,
            "the branch carrying unmerged work was deleted"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn release_deletes_a_branch_that_carries_no_work() {
        let pool = test_pool().await;
        let repo = init_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let run_id = insert_run(
            &pool,
            "awaiting_approval",
            None,
            "2026-07-27T00:00:00+00:00",
        )
        .await;
        let info = create_and_record(&pool, repo.path(), run_id).await;

        assert_eq!(
            release(&pool, run_id).await.unwrap(),
            ReleaseOutcome::Released
        );

        // A run blocked at its first high-risk action leaves a commitless branch; discarding the
        // worktree without it is how every rejected proposal used to leak one.
        let branches = git_stdout(repo.path(), &[OsStr::new("branch"), OsStr::new("--list")]);
        assert!(
            !branches.contains(&info.branch),
            "branch should be gone, got: {branches}"
        );
    }

    /// `git status`/`add`/`commit` discover the enclosing repository when pointed at a plain
    /// directory, so preserving a stray `run-<id>` that sits inside one would commit that
    /// repository's unrelated work under the daemon's name.
    #[tokio::test(flavor = "current_thread")]
    async fn preserve_refuses_a_plain_directory_inside_another_repository() {
        let repo = init_space_free_repo();
        let stray = repo.path().join("run-77");
        std::fs::create_dir_all(&stray).expect("create stray directory");
        std::fs::write(stray.join("scratch.txt"), "unrelated\n").expect("write stray file");
        let before = commit_count(repo.path(), "HEAD");

        let preserved = preserve_uncommitted(&stray, DEFAULT_PRESERVATION_BYTE_CEILING)
            .await
            .expect("a plain directory is not an error");

        assert!(!preserved, "nothing belonging to a run was preserved");
        assert_eq!(
            commit_count(repo.path(), "HEAD"),
            before,
            "the enclosing repository must not gain a commit"
        );
        let status = git_stdout(
            repo.path(),
            &[OsStr::new("status"), OsStr::new("--porcelain")],
        );
        assert!(
            status.contains("run-77"),
            "the stray directory must be left untracked, got: {status}"
        );
    }

    /// The counterpart: a real worktree still gets its work preserved. The guard above must not
    /// answer "not a worktree" for the case preservation exists to serve.
    #[tokio::test(flavor = "current_thread")]
    async fn preserve_still_commits_inside_a_real_worktree() {
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Run(78))
            .await
            .expect("create worktree");
        std::fs::write(info.path.join("work.txt"), "real work\n").expect("write work file");
        let before = commit_count(repo.path(), &info.branch);

        let preserved = preserve_uncommitted(&info.path, DEFAULT_PRESERVATION_BYTE_CEILING)
            .await
            .expect("preserving a real worktree should succeed");

        assert!(
            preserved,
            "uncommitted work in a real worktree is preserved"
        );
        assert_eq!(commit_count(repo.path(), &info.branch), before + 1);
    }

    /// A merge stopped on a conflict has markers in its files; preserving would commit them.
    #[tokio::test(flavor = "current_thread")]
    async fn preserve_refuses_a_worktree_with_a_merge_in_progress() {
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Run(79))
            .await
            .expect("create worktree");
        std::fs::write(
            info.path.join("work.txt"),
            "<<<<<<< ours
x
=======
y
>>>>>>> theirs
",
        )
        .expect("write conflicted file");
        let head = String::from_utf8(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&info.path)
                .args(["rev-parse", "HEAD"])
                .output()
                .expect("rev-parse")
                .stdout,
        )
        .expect("utf8");
        let merge_head = String::from_utf8(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&info.path)
                .args(["rev-parse", "--git-path", "MERGE_HEAD"])
                .output()
                .expect("git-path")
                .stdout,
        )
        .expect("utf8");
        let merge_head = Path::new(merge_head.trim());
        let merge_head = if merge_head.is_absolute() {
            merge_head.to_path_buf()
        } else {
            info.path.join(merge_head)
        };
        std::fs::write(&merge_head, head).expect("simulate a stopped merge");
        let before = commit_count(repo.path(), &info.branch);

        let error = preserve_uncommitted(&info.path, DEFAULT_PRESERVATION_BYTE_CEILING)
            .await
            .expect_err("a worktree mid-merge must not be committed");

        assert!(error.to_string().contains("merge"), "got: {error}");
        assert_eq!(
            commit_count(repo.path(), &info.branch),
            before,
            "no commit may have been made"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn abort_stale_merge_is_a_no_op_without_merge_head() {
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Run(80))
            .await
            .expect("create worktree");

        let aborted = abort_stale_merge(&info.path)
            .await
            .expect("no merge is not an error");

        assert!(
            aborted.is_none(),
            "nothing was in progress, so nothing was aborted"
        );
        assert!(info.path.exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn gc_pass_aborts_a_stale_merge_and_collects_the_worktree() {
        let pool = test_pool().await;
        let repo = repo_with_a_conflict();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let run_id = insert_run(
            &pool,
            "cancelled",
            Some("2026-07-09T00:00:00+00:00"),
            "2026-07-09T00:00:00+00:00",
        )
        .await;
        let info = create_and_record(&pool, repo.path(), run_id).await;
        stage_conflict(&info.path, "feat/x")
            .await
            .expect("a conflicting merge is what this stages");
        assert_eq!(
            operation_in_progress(&info.path).await.unwrap(),
            Some("merge")
        );

        gc_pass(
            &pool,
            timestamp("2026-07-19T00:00:00+00:00"),
            chrono::Duration::hours(72),
            &[],
        )
        .await;

        assert!(!info.path.exists(), "the stale merge must not pin the tree");
        let removed_at: Option<String> = sqlx::query_scalar(
            "SELECT removed_at FROM worktrees WHERE owner_kind = 'run' AND owner_id = ?",
        )
        .bind(run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(removed_at.is_some());
    }

    #[test]
    fn path_contains_compares_components_not_string_prefixes() {
        let base = space_free_tempdir();
        let repo = base.path().join("repo");
        let backup = base.path().join("repo-backup");

        assert!(path_contains(base.path(), &repo));
        assert!(path_contains(&repo, &repo));
        assert!(!path_contains(&repo, base.path()));
        // `repo-backup` is not inside `repo`, though its string starts the same way.
        assert!(!path_contains(&repo, &backup));
    }

    /// git prints `C:/x/y` where the daemon holds `C:\x\y`, and the registration lookup compares
    /// the two — so separator and case must not make the same path look like two.
    #[cfg(windows)]
    #[test]
    fn paths_equal_ignores_separator_and_case_on_windows() {
        assert!(paths_equal(
            Path::new("C:/work/repo"),
            Path::new(r"C:\work\repo")
        ));
        assert!(paths_equal(
            Path::new(r"c:\work\REPO"),
            Path::new(r"C:\Work\repo")
        ));
        assert!(!paths_equal(
            Path::new(r"C:\work\repo"),
            Path::new(r"C:\work\repo-backup")
        ));
    }

    #[test]
    fn is_dangerous_removal_path_rejects_repo_root_filesystem_root_and_home() {
        let root = space_free_tempdir();
        let repo = root.path().join("repo");

        assert!(is_dangerous_removal_path(Path::new(""), &repo));
        assert!(is_dangerous_removal_path(Path::new("   "), &repo));
        // Relative: it would resolve against the daemon's working directory, not this root.
        assert!(is_dangerous_removal_path(Path::new("run-1"), &repo));
        // A filesystem root has no parent.
        let filesystem_root = root
            .path()
            .ancestors()
            .last()
            .expect("every path has a root ancestor");
        assert!(is_dangerous_removal_path(filesystem_root, &repo));
        // The project itself, and any ancestor of it.
        assert!(is_dangerous_removal_path(&repo, &repo));
        assert!(is_dangerous_removal_path(root.path(), &repo));
        // The home directory, and any ancestor of it.
        let home = home_dir().expect("a home directory should be set");
        assert!(is_dangerous_removal_path(&home, &repo));
        assert!(is_dangerous_removal_path(
            home.parent().expect("home has a parent"),
            &repo
        ));
    }

    #[test]
    fn is_dangerous_removal_path_allows_an_ordinary_run_directory() {
        let root = space_free_tempdir();
        let repo = root.path().join("repo");
        let ordinary = root.path().join("run-1");
        std::fs::create_dir_all(&ordinary).expect("create run directory");

        assert!(!is_dangerous_removal_path(&ordinary, &repo));
    }

    /// A junction rather than a symlink, because `CreateSymbolicLink` needs elevation or Developer
    /// Mode while `mklink /J` needs neither — so the junction is both the reachable case on a
    /// normal Windows account and the one this test can actually build. Rust reports it through
    /// `FileType::is_symlink`, which is what the guard reads.
    #[test]
    fn is_dangerous_removal_path_rejects_a_linked_worktree_path() {
        let root = space_free_tempdir();
        let repo = root.path().join("repo");
        let target = root.path().join("real");
        std::fs::create_dir(&target).expect("create link target");
        let link = root.path().join("run-1");

        #[cfg(windows)]
        {
            let status = Command::new("cmd")
                .arg("/c")
                .arg("mklink")
                .arg("/J")
                .arg(&link)
                .arg(&target)
                .status()
                .expect("mklink should start");
            assert!(status.success(), "mklink /J should not need elevation");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).expect("create symlink");

        assert!(
            std::fs::symlink_metadata(&link)
                .expect("stat the link")
                .file_type()
                .is_symlink(),
            "the fixture must actually be a link, or this test proves nothing"
        );
        assert!(is_dangerous_removal_path(&link, &repo));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn remove_refuses_a_dangerous_path() {
        let repo = init_space_free_repo();

        // The project root itself. A caller that got this wrong would delete the repository, and
        // `git worktree remove --force` is quite willing to be pointed at it.
        let error = remove(repo.path(), repo.path(), &[])
            .await
            .expect_err("removing the project root must be refused");

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(
            repo.path().join("seed.txt").exists(),
            "the repository must survive"
        );
    }

    /// The case that used to lose data. `git worktree remove --force` refuses a *locked* worktree
    /// — removing one takes `--force` twice, which `try_remove_once` deliberately withholds — and
    /// the old `Err(_)` arm answered that refusal by deleting the directory anyway.
    #[tokio::test(flavor = "current_thread")]
    async fn orphan_collection_refuses_to_recurse_while_git_still_registers_the_worktree() {
        let pool = test_pool().await;
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        sqlx::query("INSERT INTO autopilot_state (project_id, mode, project_root) VALUES ('project-a', 'active', ?)")
            .bind(repo.path().to_string_lossy().as_ref())
            .execute(&pool)
            .await
            .unwrap();
        let orphan = create(repo.path(), Owner::Run(44))
            .await
            .expect("create worktree");
        assert!(git_ok(
            repo.path(),
            &[
                OsStr::new("worktree"),
                OsStr::new("lock"),
                orphan.path.as_os_str(),
            ],
        ));

        let collected = reconcile_orphaned_worktrees(&pool, Duration::ZERO, &[])
            .await
            .unwrap();

        assert_eq!(collected, 0);
        assert!(
            orphan.path.exists(),
            "a worktree git refused to remove must survive the sweep"
        );
        assert_eq!(
            registration(repo.path(), &orphan.path).await.unwrap(),
            Registration::Present
        );
    }

    /// Prune only drops rows whose directory is already missing, so running it before the
    /// filesystem fallback — which is what `remove` does — cannot clear anything. Left unpruned
    /// afterwards, the row outlives the directory and no later sweep ever sees it again.
    #[tokio::test(flavor = "current_thread")]
    async fn prune_after_a_filesystem_removal_clears_the_registration() {
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Run(46))
            .await
            .expect("create worktree");
        assert_eq!(
            registration(repo.path(), &info.path).await.unwrap(),
            Registration::Present
        );

        tokio::fs::remove_dir_all(&info.path)
            .await
            .expect("remove the worktree directory");
        assert_eq!(
            registration(repo.path(), &info.path).await.unwrap(),
            Registration::Present
        );

        prune_and_verify_registration_gone(repo.path(), &info.path)
            .await
            .expect("prune should clear the row once the directory is gone");

        assert_eq!(
            registration(repo.path(), &info.path).await.unwrap(),
            Registration::Absent
        );
    }

    /// A repository standing on `master`, where `feat/x` has changed the same line. Merging either
    /// way conflicts.
    pub(super) fn repo_with_a_conflict() -> tempfile::TempDir {
        let repo = init_space_free_repo();
        let path = repo.path();
        assert!(git_ok(
            path,
            &[
                OsStr::new("checkout"),
                OsStr::new("-b"),
                OsStr::new("feat/x")
            ]
        ));
        std::fs::write(path.join("seed.txt"), "theirs\n").expect("write their side");
        assert!(git_ok(
            path,
            &[
                OsStr::new("commit"),
                OsStr::new("-am"),
                OsStr::new("theirs")
            ]
        ));
        assert!(git_ok(
            path,
            &[OsStr::new("checkout"), OsStr::new("master")]
        ));
        std::fs::write(path.join("seed.txt"), "ours\n").expect("write our side");
        assert!(git_ok(
            path,
            &[OsStr::new("commit"), OsStr::new("-am"), OsStr::new("ours")]
        ));
        repo
    }

    /// Parents of `commitish`, as full hashes, read from `repo`.
    fn parents_of(repo: &Path, commitish: &str) -> Vec<String> {
        git_stdout(
            repo,
            &[
                OsStr::new("rev-list"),
                OsStr::new("--parents"),
                OsStr::new("-n"),
                OsStr::new("1"),
                OsStr::new(commitish),
            ],
        )
        .split_whitespace()
        .skip(1)
        .map(str::to_owned)
        .collect()
    }

    fn rev_parse(repo: &Path, name: &str) -> String {
        git_stdout(repo, &[OsStr::new("rev-parse"), OsStr::new(name)])
    }

    fn discarded_refs(repo: &Path) -> String {
        git_stdout(
            repo,
            &[
                OsStr::new("for-each-ref"),
                OsStr::new("--format=%(refname)"),
                OsStr::new("refs/nucleos/discarded/"),
            ],
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_worktree_without_merge_head_has_single_parent() {
        let repo = repo_with_a_conflict();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Run(9101))
            .await
            .expect("create worktree");
        std::fs::write(info.path.join("loose.txt"), "loose\n").expect("write untracked");

        let reference = snapshot_worktree(&info.path, "plain", "snapshot of plain")
            .await
            .expect("snapshot");

        assert!(reference.starts_with("refs/nucleos/discarded/plain-"));
        let parents = parents_of(repo.path(), &reference);
        assert_eq!(parents, vec![rev_parse(&info.path, "HEAD")]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn save_stale_merge_state_still_uses_head_and_merge_head() {
        let repo = repo_with_a_conflict();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Run(9102))
            .await
            .expect("create worktree");
        stage_conflict(&info.path, "feat/x")
            .await
            .expect("a conflicting merge is what this stages");

        let reference = tree_state::save_stale_merge_state(&info.path)
            .await
            .expect("save state");

        assert_eq!(
            parents_of(repo.path(), &reference),
            vec![
                rev_parse(&info.path, "HEAD"),
                rev_parse(repo.path(), "feat/x")
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discard_worktree_saves_uncommitted_and_untracked_in_snapshot() {
        let repo = repo_with_a_conflict();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Run(9103))
            .await
            .expect("create worktree");
        std::fs::write(info.path.join("seed.txt"), "edited\n").expect("edit tracked");
        std::fs::write(info.path.join("loose.txt"), "untracked\n").expect("write untracked");

        let reference = snapshot_worktree(&info.path, "wt", "snapshot")
            .await
            .expect("snapshot");

        let show = |file: &str| {
            git_stdout(
                repo.path(),
                &[
                    OsStr::new("show"),
                    OsStr::new(&format!("{reference}:{file}")),
                ],
            )
        };
        assert_eq!(show("seed.txt"), "edited");
        assert_eq!(show("loose.txt"), "untracked");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discard_worktree_with_merge_in_progress_keeps_merge_head_as_second_parent() {
        let repo = repo_with_a_conflict();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Run(9104))
            .await
            .expect("create worktree");
        stage_conflict(&info.path, "feat/x")
            .await
            .expect("a conflicting merge is what this stages");

        let reference = snapshot_worktree(&info.path, "merging", "snapshot")
            .await
            .expect("snapshot");

        let parents = parents_of(repo.path(), &reference);
        assert_eq!(parents.len(), 2);
        assert_eq!(parents[1], rev_parse(repo.path(), "feat/x"));
        let subject = git_stdout(
            repo.path(),
            &[
                OsStr::new("log"),
                OsStr::new("-1"),
                OsStr::new("--format=%s"),
                OsStr::new(&reference),
            ],
        );
        assert!(subject.contains("merge in progress"), "got: {subject}");
        assert!(
            operation_in_progress(&info.path).await.unwrap().is_some(),
            "the merge must still be in progress: the snapshot never aborts it"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discard_leaves_real_index_and_branch_untouched_until_removal() {
        let repo = repo_with_a_conflict();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Run(9105))
            .await
            .expect("create worktree");
        std::fs::write(info.path.join("seed.txt"), "edited\n").expect("edit tracked");
        std::fs::write(info.path.join("loose.txt"), "untracked\n").expect("write untracked");
        let status = |path: &Path| {
            git_stdout(
                path,
                &[
                    OsStr::new("status"),
                    OsStr::new("--porcelain=v1"),
                    OsStr::new("--untracked-files=all"),
                ],
            )
        };
        let status_before = status(&info.path);
        let branch_before = rev_parse(repo.path(), &info.branch);

        snapshot_worktree(&info.path, "untouched", "snapshot")
            .await
            .expect("snapshot");

        assert_eq!(
            status(&info.path),
            status_before,
            "index and tree untouched"
        );
        assert_eq!(rev_parse(repo.path(), &info.branch), branch_before);
        assert!(info.path.join("loose.txt").exists());
        assert_eq!(
            std::fs::read_to_string(info.path.join("seed.txt")).unwrap(),
            "edited\n"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discard_deletes_nothing_when_snapshot_exceeds_byte_ceiling() {
        let repo = repo_with_a_conflict();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Run(9106))
            .await
            .expect("create worktree");
        // A sparse file: its length is above the ceiling without writing the bytes.
        let big = std::fs::File::create(info.path.join("big.bin")).expect("create big file");
        big.set_len(DEFAULT_PRESERVATION_BYTE_CEILING + 1)
            .expect("size big file");
        drop(big);

        let error = snapshot_worktree(&info.path, "big", "snapshot")
            .await
            .expect_err("over the ceiling must fail");

        assert!(error.to_string().contains("ceiling"), "got: {error}");
        assert_eq!(discarded_refs(repo.path()), "", "no ref may be written");
        assert!(info.path.join("big.bin").exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discard_ref_name_collision_gets_suffix() {
        let repo = repo_with_a_conflict();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Run(9107))
            .await
            .expect("create worktree");

        // A clean tree with no merge: the ref points straight at the tip, no new commit.
        let first = snapshot_worktree(&info.path, "feat/same", "snapshot")
            .await
            .expect("first snapshot");
        let second = snapshot_worktree(&info.path, "feat/same", "snapshot")
            .await
            .expect("second snapshot");
        let third = snapshot_worktree(&info.path, "feat/same", "snapshot")
            .await
            .expect("third snapshot");

        let head = rev_parse(&info.path, "HEAD");
        for reference in [&first, &second, &third] {
            assert!(reference.starts_with("refs/nucleos/discarded/feat-same-"));
            assert_eq!(&rev_parse(repo.path(), reference), &head);
        }
        assert!(first != second && second != third && first != third);
        assert_eq!(discarded_refs(repo.path()).lines().count(), 3);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discarded_ref_restores_with_git_branch() {
        let repo = repo_with_a_conflict();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Run(9108))
            .await
            .expect("create worktree");
        std::fs::write(info.path.join("loose.txt"), "untracked\n").expect("write untracked");
        let reference = snapshot_worktree(&info.path, "restore", "snapshot")
            .await
            .expect("snapshot");

        assert!(git_ok(
            repo.path(),
            &[
                OsStr::new("branch"),
                OsStr::new("restored"),
                OsStr::new(&reference)
            ]
        ));

        assert_eq!(
            git_stdout(
                repo.path(),
                &[OsStr::new("show"), OsStr::new("restored:loose.txt")]
            ),
            "untracked"
        );
    }

    /// The base is the whole reason `create_at` exists: a resolution's tree has to be born on the
    /// branch the merge was going INTO, and the project is by definition standing somewhere else —
    /// it is standing on whatever the person using it is working on.
    #[tokio::test]
    async fn a_worktree_can_be_born_on_a_branch_the_project_is_not_standing_on() {
        let repo = repo_with_a_conflict();
        let roots = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), roots.path());

        let info = create_at(repo.path(), Owner::Run(41), Some("feat/x"))
            .await
            .expect("create the worktree on a named base");

        assert_eq!(
            git_stdout(&info.path, &[OsStr::new("rev-parse"), OsStr::new("HEAD")]),
            git_stdout(
                repo.path(),
                &[OsStr::new("rev-parse"), OsStr::new("feat/x")]
            ),
            "the tree has to be born where it was told, not where the project happens to stand"
        );
    }

    /// **The claim `git_exec::verify_resolution` is built on**: a resolver that does nothing but edit
    /// the conflicted files and commit produces a two-parent merge commit, with no step of its own to
    /// earn it. That is what makes "one parent means the merge was thrown away" a safe thing to
    /// refuse on — if the resolver had to do something special for the second parent, refusing would
    /// punish forgetting rather than catch discarding.
    #[tokio::test]
    async fn a_staged_conflict_commits_with_both_parents_and_the_resolver_does_nothing_to_earn_it()
    {
        let repo = repo_with_a_conflict();
        let roots = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), roots.path());

        let info = create_at(repo.path(), Owner::Run(42), Some("master"))
            .await
            .expect("create the worktree on the target");
        stage_conflict(&info.path, "feat/x")
            .await
            .expect("a conflicting merge is what this stages");

        let conflicted = std::fs::read_to_string(info.path.join("seed.txt")).expect("read");
        assert!(
            conflicted.contains("<<<<<<<") && conflicted.contains(">>>>>>>"),
            "both sides have to be in front of whoever resolves them: {conflicted}"
        );
        assert_eq!(
            git_stdout(
                &info.path,
                &[OsStr::new("rev-parse"), OsStr::new("MERGE_HEAD")]
            ),
            git_stdout(
                repo.path(),
                &[OsStr::new("rev-parse"), OsStr::new("feat/x")]
            ),
            "the half-finished merge has to name the branch that was being brought in"
        );

        // Exactly what a resolver does and nothing more: edit the file, add, commit.
        std::fs::write(info.path.join("seed.txt"), "ours and theirs\n").expect("resolve");
        assert!(git_ok(&info.path, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            &info.path,
            &[OsStr::new("commit"), OsStr::new("--no-edit")]
        ));

        let parents = git_stdout(
            &info.path,
            &[
                OsStr::new("rev-list"),
                OsStr::new("--parents"),
                OsStr::new("-1"),
                OsStr::new("HEAD"),
            ],
        );
        assert_eq!(
            parents.split_whitespace().count(),
            3,
            "the commit itself plus two parents: {parents}"
        );
    }

    /// A conflict that has evaporated is not work, and an agent started against one would be asked to
    /// resolve an empty worktree. The queue can compute this merge by itself; whoever wants it
    /// published asks again.
    #[tokio::test]
    async fn a_merge_that_comes_out_clean_is_refused_rather_than_handed_to_an_agent() {
        let repo = init_space_free_repo();
        let path = repo.path();
        assert!(git_ok(
            path,
            &[
                OsStr::new("checkout"),
                OsStr::new("-b"),
                OsStr::new("feat/elsewhere")
            ]
        ));
        std::fs::write(path.join("theirs.txt"), "theirs\n").expect("write their file");
        assert!(git_ok(path, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            path,
            &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new("theirs")]
        ));
        assert!(git_ok(
            path,
            &[OsStr::new("checkout"), OsStr::new("master")]
        ));
        std::fs::write(path.join("ours.txt"), "ours\n").expect("write our file");
        assert!(git_ok(path, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            path,
            &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new("ours")]
        ));

        let roots = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), roots.path());
        let info = create_at(path, Owner::Run(43), Some("master"))
            .await
            .expect("create the worktree on the target");

        let refused = stage_conflict(&info.path, "feat/elsewhere")
            .await
            .expect_err("a clean merge is not a conflict to resolve");
        assert!(
            refused.to_string().contains("merged cleanly"),
            "the refusal has to say the conflict was gone, not that staging broke: {refused}"
        );
        assert!(
            is_merged_cleanly(&refused),
            "the clean stage carries a typed marker: {refused}"
        );
    }

    // ---- Phase 2e: migration of existing trees and startup reconciliation ----

    fn rearm_profile() -> crate::sandbox::Profile {
        let mut env = std::collections::BTreeMap::new();
        for key in [
            "PATH",
            "SystemRoot",
            "windir",
            "ComSpec",
            "TEMP",
            "TMP",
            "HOME",
        ] {
            if let Ok(value) = std::env::var(key) {
                env.insert(key.to_owned(), value);
            }
        }
        crate::sandbox::Profile {
            writable: Vec::new(),
            readable: Vec::new(),
            egress: crate::sandbox::Egress::Closed,
            env,
            env_applied: true,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn startup_removes_orphan_trees_and_returns_their_slots() {
        let pool = test_pool().await;
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root)
             VALUES ('project-a', 'active', ?)",
        )
        .bind(repo.path().to_string_lossy().as_ref())
        .execute(&pool)
        .await
        .unwrap();
        let orphan = create(repo.path(), Owner::Run(301))
            .await
            .expect("create orphan");
        // The dead run's slot and base protection ref, both left behind by the crash.
        sqlx::query(
            "INSERT INTO project_slots (project_id, slot, owner_kind, owner_id, claimed_at)
             VALUES ('project-a', 1, 'run', 301, '2026-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let head = git_stdout(repo.path(), &[OsStr::new("rev-parse"), OsStr::new("HEAD")]);
        assert!(git_ok(
            repo.path(),
            &[
                OsStr::new("update-ref"),
                OsStr::new("refs/nucleos/base/run-301"),
                OsStr::new(head.as_str()),
            ]
        ));

        let collected = reconcile_orphaned_worktrees(&pool, Duration::ZERO, &[])
            .await
            .expect("reconcile");

        assert_eq!(collected, 1);
        assert!(!orphan.path.exists());
        let slots: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM project_slots")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(slots, 0, "the orphan's slot must be returned");
        assert!(
            !git_ok(
                repo.path(),
                &[
                    OsStr::new("show-ref"),
                    OsStr::new("--verify"),
                    OsStr::new("--quiet"),
                    OsStr::new("refs/nucleos/base/run-301"),
                ]
            ),
            "the protection ref must be released"
        );
        pool.close().await;
    }

    #[tokio::test]
    async fn the_worktrees_table_migration_adds_the_pinned_account_and_keeps_old_rows() {
        let pool = crate::testdb::pool_migrated_through(329).await;
        sqlx::query(
            "INSERT INTO worktrees
             (owner_kind, owner_id, project_id, project_root, path, branch, created_at, base_sha)
             VALUES ('run', 9, 'proj', '/repo', '/trees/run-9', 'nucleos/run-9', 't', 'abc')",
        )
        .execute(&pool)
        .await
        .unwrap();

        crate::testdb::apply_migrations_after(&pool, 329).await;

        let (path, base, pinned): (String, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT path, base_sha, pinned_account FROM worktrees
             WHERE owner_kind = 'run' AND owner_id = 9",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(path, "/trees/run-9");
        assert_eq!(base.as_deref(), Some("abc"));
        assert_eq!(pinned, None, "an old row has no pinned account");
        set_pinned_account(&pool, Owner::Run(9), Some("default:claude"))
            .await
            .unwrap();
        let pinned: Option<String> = sqlx::query_scalar(
            "SELECT pinned_account FROM worktrees WHERE owner_kind = 'run' AND owner_id = 9",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(pinned.as_deref(), Some("default:claude"));
        pool.close().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_tree_created_before_arming_is_recreated_not_inherited() {
        let repo = init_space_free_repo();
        let root = space_free_tempdir();
        let _env = WorktreeRootOverride::set(repo.path(), root.path());
        let info = create(repo.path(), Owner::Run(302))
            .await
            .expect("create a legacy tree");
        assert!(is_legacy_tree(&info.path));
        std::fs::write(info.path.join("wip.txt"), "unsaved\n").unwrap();

        let outcome = rearm_tree(repo.path(), &info.path, &info.branch, &rearm_profile())
            .await
            .expect("rearm");

        assert!(matches!(outcome, Rearmed::Recreated));
        // Not inherited: `.git` is a directory of its own now, not a link into the owner's repo.
        assert!(info.path.join(".git").is_dir());
        assert!(!is_legacy_tree(&info.path));
        // Not lost: the uncommitted file was preserved onto the branch and is checked out.
        assert_eq!(
            std::fs::read_to_string(info.path.join("wip.txt")).unwrap(),
            "unsaved\n"
        );
        // A second arming has nothing left to do.
        let again = rearm_tree(repo.path(), &info.path, &info.branch, &rearm_profile())
            .await
            .expect("rearm again");
        assert!(matches!(again, Rearmed::Kept));
    }
}
