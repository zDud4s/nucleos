//! The effects of a recipe: reads the facts from git, renames the files a renumbering chose, and
//! opens the owner's decision. Fails closed: a git read that errors changes nothing.

use std::path::Path;

use sqlx::SqlitePool;

use super::plan::{Action, Facts, Rename, plan};
use crate::tree_job::decisions::ask_ownerless;
use crate::unique_keys::{EnvironmentFiles, FileEntry, Kind, UniqueKeySet, applied};

/// The action taken for one set, and the decision it opened (or found already asked).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub action: Action,
    pub decision: Option<String>,
}

async fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let output = crate::execution::worktree::git()
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git {}: {}", args.join(" "), stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn names(listing: &str) -> Vec<String> {
    listing
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The set's files in the tree of `rev`.
async fn files(repo: &Path, rev: &str, set: &UniqueKeySet) -> Result<Vec<String>, String> {
    let args = ["ls-tree", "-r", "-z", "--full-tree", "--name-only", rev];
    let mut all = names(&git(repo, &args).await?);
    all.retain(|path| set.covers(path));
    Ok(all)
}

/// [`files`] as detector entries, with the content a `graph` set reads.
async fn entries(repo: &Path, rev: &str, set: &UniqueKeySet) -> Result<Vec<FileEntry>, String> {
    let mut out = Vec::new();
    for path in files(repo, rev, set).await? {
        if set.kind == Kind::Graph {
            let spec = format!("{rev}:{path}");
            let content = git(repo, &["show", &spec]).await?;
            out.push(FileEntry::with_content(path, content));
        } else {
            out.push(FileEntry::new(path));
        }
    }
    Ok(out)
}

/// A rev handed to git's argv must never read as an option.
fn checked(rev: &str) -> Result<&str, String> {
    if rev.starts_with('-') {
        return Err(format!("`{rev}` is not a revision"));
    }
    Ok(rev)
}

async fn facts(worktree: &Path, base: &str, set: &UniqueKeySet) -> Result<Facts, String> {
    let base = checked(base)?;
    let fork = git(worktree, &["merge-base", base, "HEAD"]).await?;
    let range = format!("{fork}..HEAD");
    let diff = [
        "diff",
        "--name-only",
        "-z",
        "--no-renames",
        "--diff-filter=A",
        &range,
    ];
    let added = names(&git(worktree, &diff).await?);

    let mut on_base = files(worktree, base, set).await?;
    on_base.extend(files(worktree, &fork, set).await?);

    let mut tags = Vec::new();
    let refs = git(
        worktree,
        &["for-each-ref", "--format=%(refname)", "refs/tags"],
    )
    .await?;
    for tag in refs.lines() {
        let tree = format!("{tag}^{{tree}}");
        // A tag on a blob holds no files.
        if git(worktree, &["rev-parse", "--verify", "--quiet", &tree])
            .await
            .is_ok()
        {
            tags.push(files(worktree, tag, set).await?);
        }
    }

    let mut environments = Vec::new();
    let mut unreadable_environments = Vec::new();
    for environment in &set.environments {
        match &environment.git_ref {
            Some(git_ref) => environments.push(EnvironmentFiles {
                name: environment.name.clone(),
                files: files(worktree, checked(git_ref)?, set).await?,
            }),
            None => unreadable_environments.push(environment.name.clone()),
        }
    }

    Ok(Facts {
        base: entries(worktree, base, set).await?,
        branch: entries(worktree, "HEAD", set).await?,
        added,
        applied: applied(set, &on_base, &tags, &environments),
        unreadable_environments,
    })
}

/// `git mv` through temporary names, so a new name equal to another file's old name cannot collide.
/// A missing source file counts as renamed and is skipped, so a repeated run is harmless.
async fn rename(worktree: &Path, renames: &[Rename]) -> Result<(), String> {
    let pending: Vec<&Rename> = renames
        .iter()
        .filter(|r| worktree.join(&r.from).is_file())
        .collect();
    for (index, r) in pending.iter().enumerate() {
        let temp = format!("{}.renumber-{index}.tmp", r.from);
        git(worktree, &["mv", "--", &r.from, &temp]).await?;
    }
    for (index, r) in pending.iter().enumerate() {
        let temp = format!("{}.renumber-{index}.tmp", r.from);
        git(worktree, &["mv", "--", &temp, &r.to]).await?;
    }
    Ok(())
}

/// The id of the decision asking `question`: the same collision is asked once.
fn decision_id(question: &str) -> String {
    let hash = question.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("uk-{hash:016x}")
}

async fn ask(pool: &SqlitePool, question: &str) -> Result<String, String> {
    ask_ownerless(pool, &decision_id(question), question)
        .await
        .map(|decision| decision.id)
        .map_err(|e| e.to_string())
}

/// Applies the recipe of `set` to the branch checked out in `worktree`, against `base`. Renames are
/// left in the index for the caller to commit; a `Merge` action is left for a leaf to run.
pub async fn resolve(
    pool: &SqlitePool,
    worktree: &Path,
    base: &str,
    set: &UniqueKeySet,
) -> Result<Resolved, String> {
    let action = if set.kind == Kind::Timestamp {
        Action::Nothing
    } else {
        plan(set, &facts(worktree, base, set).await?)
    };
    let decision = match &action {
        Action::Decide { question } => Some(ask(pool, question).await?),
        Action::Renumber {
            renames,
            warning,
            unresolved,
        } => {
            rename(worktree, renames).await?;
            tracing::warn!("{warning}");
            match unresolved {
                Some(question) => Some(ask(pool, question).await?),
                None => None,
            }
        }
        Action::Nothing | Action::Merge { .. } => None,
    };
    Ok(Resolved { action, decision })
}
