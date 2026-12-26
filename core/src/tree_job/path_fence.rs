//! The path fence of a leaf: before a green branch is merged into its parent, the files it changed
//! must sit inside the `paths` it declared, and a new migration must not reuse a number the parent
//! already has. Without it the reserved paths protect nothing and parallel leaves collide.

use serde_json::Value;
use sqlx::SqlitePool;

use super::docs_paths::owns;
use super::driver::{Park, git, persist};
use super::fence_scope::{self, is_shared_append_only};
use super::model::Branch;
use super::store::TreeJob;
use super::tests_manifest_append;

/// Feed kind of a widening the driver did itself.
const FEED_KIND: &str = "work_tree_auto_resolve";
/// Migrations are numbered centrally: a leaf may add one anywhere in this directory.
const MIGRATIONS_DIR: &str = "core/migrations/";
/// Appended to the refusal that names `scripts/new-migration.py`, which an unattended run may not run.
const UNATTENDED_FALLBACK: &str = "An unattended run is refused that script: there, create core/migrations/<id>_<name>.sql \
    with the Write tool, where <id> is the output of `date -u +%Y%m%d%H%M%S` (never guessed, \
    hand-typed or max+1) that no existing migration uses, and <name> is snake_case.";

/// Branch `extra` keys of a fence refusal: its reason, the decision the owner was asked on (kept
/// after the answer so a repeated refusal reuses it), and the head the refusal was made on.
pub(super) const REFUSAL: &str = "fence_refusal";
pub(super) const DECISION: &str = "fence_decision_id";
pub(super) const HEAD: &str = "fence_head";

/// The rule a leaf is reminded of when its diff leaves its owned paths.
const OUT_OF_PATHS_RULE: &str = "Rule: a problem outside your owned paths is not yours to fix; report it with task_report, do not fix it";

/// The numeric prefix of a migration file (`core/migrations/0302_x.sql` -> `0302`).
fn migration_number(path: &str) -> Option<&str> {
    let name = path.rsplit('/').next()?;
    let digits = name.split('_').next()?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some(digits)
}

fn is_migration(path: &str) -> bool {
    path.starts_with(MIGRATIONS_DIR) && migration_number(path).is_some()
}

/// Checks one leaf's diff. `paths` are its owned globs (empty = no restriction), `changed` every
/// file it changed against its parent, `parent_migrations` the migration files (repo-relative) at
/// the parent's tip. `Err` is the reason for the refusal, naming the offending files.
pub(super) fn check_leaf_diff(
    paths: &[String],
    changed: &[String],
    parent_migrations: &[String],
) -> Result<(), String> {
    let mut outside: Vec<&str> = Vec::new();
    let mut duplicates: Vec<String> = Vec::new();
    for file in changed {
        let new_migration = is_migration(file) && !parent_migrations.contains(file);
        if new_migration {
            if let Some(number) = migration_number(file)
                && parent_migrations
                    .iter()
                    .any(|existing| migration_number(existing) == Some(number))
            {
                duplicates.push(format!("{file} (number {number} is taken)"));
            }
            continue;
        }
        if paths.is_empty() || is_shared_append_only(file) {
            continue;
        }
        if !paths.iter().any(|glob| owns(glob, file)) {
            outside.push(file);
        }
    }
    let mut reasons = Vec::new();
    if !outside.is_empty() {
        reasons.push(format!(
            "it changed files outside its declared paths [{}]: {}. Move that change to the branch that owns those paths, or have the parent widen this branch's paths. {OUT_OF_PATHS_RULE}",
            paths.join(", "),
            outside.join(", ")
        ));
    }
    if !duplicates.is_empty() {
        reasons.push(format!(
            "it adds a migration whose number the parent already has: {}. Give it a fresh id: create it with python scripts/new-migration.py <name>. {}",
            duplicates.join(", "),
            UNATTENDED_FALLBACK
        ));
    }
    if reasons.is_empty() {
        Ok(())
    } else {
        Err(reasons.join("; and "))
    }
}

/// Runs the fence for a green branch about to merge into `target`. `Ok(())` also when the branch has
/// no git branch yet. `Err` is a git failure (retried on the next pass), `Ok(Some(reason))` the
/// refusal.
pub(super) async fn check_branch(
    job: &TreeJob,
    branch: &Branch,
    target: &str,
) -> Result<Option<String>, String> {
    let Some(git_branch) = &branch.git_branch else {
        return Ok(None);
    };
    let root = &job.manifest.project_root;
    let range = format!("{target}...{git_branch}");
    let changed = lines(&git(root, &["diff", "--name-only", &range]).await?);
    let feature = job.manifest.feature_branch.as_str();
    let changed = own_changes(root, target, git_branch, feature, &branch.paths, changed).await;
    if changed.is_empty() {
        return Ok(None);
    }
    let parent_migrations = lines(
        &git(
            root,
            &["ls-tree", "-r", "--name-only", target, "--", MIGRATIONS_DIR],
        )
        .await?,
    );
    Ok(check_leaf_diff(&branch.paths, &changed, &parent_migrations)
        .err()
        .map(|reason| {
            format!(
                "Branch {} cannot merge into {target}: {reason}.",
                branch.name
            )
        }))
}

/// The project's default branch, the reference a stale base or a merged `master` is measured
/// against; `None` when neither `master` nor `main` exists.
async fn default_branch(root: &str) -> Option<&'static str> {
    for name in ["master", "main"] {
        if git(root, &["rev-parse", "--verify", "--quiet", name])
            .await
            .is_ok()
        {
            return Some(name);
        }
    }
    None
}

/// `changed` reduced to what the branch itself did: files identical to the default branch (they
/// arrived with a stale base or a merged `master`) and formatter-only rewrites of out-of-path
/// source files (the daemon's autoformat commit) are removed. Every git failure keeps the file, so
/// the fence only ever gets more lenient on evidence.
async fn own_changes(
    root: &str,
    target: &str,
    git_branch: &str,
    feature: &str,
    paths: &[String],
    changed: Vec<String>,
) -> Vec<String> {
    if paths.is_empty() {
        return changed;
    }
    let mut changed = changed;
    if let Some(default) = default_branch(root).await
        && let Ok(listing) = git(root, &["diff", "--name-only", default, git_branch]).await
    {
        let differing = lines(&listing);
        // A file master changed after the branch left it is also listed: kept.
        // The default commit the branch merged: a file equal to it is merged master, not own work,
        // even when master has moved on since. A git failure keeps the file.
        let mut vs_merge_base = changed.clone();
        if let Ok(base) = git(root, &["merge-base", default, git_branch]).await
            && let Ok(listing) = git(root, &["diff", "--name-only", base.trim(), git_branch]).await
        {
            vs_merge_base = lines(&listing);
        }
        changed = fence_scope::own_work(&changed, &differing, &vs_merge_base);
    }
    changed = touched_by_own_commits(root, target, git_branch, feature, changed).await;
    let mut kept = Vec::with_capacity(changed.len());
    for file in changed {
        let candidate = !is_shared_append_only(&file)
            && !is_migration(&file)
            && !paths.iter().any(|glob| owns(glob, &file));
        if candidate && formatting_only(root, target, git_branch, &file).await {
            continue;
        }
        kept.push(file);
    }
    kept
}

/// `changed` reduced to the files a non-merge commit on the branch's own first-parent line touched,
/// counting only commits no other ref has (`target`, the default branch, the tree's feature
/// branch). A file merged in from master or the feature branch, or arrived with a merge of another
/// branch, was touched by no such commit even when those refs moved on since. A ref that does not
/// exist is skipped; a git failure keeps every file.
async fn touched_by_own_commits(
    root: &str,
    target: &str,
    git_branch: &str,
    feature: &str,
    changed: Vec<String>,
) -> Vec<String> {
    let mut args = vec![
        "log".to_owned(),
        "--first-parent".to_owned(),
        "--no-merges".to_owned(),
        "--format=".to_owned(),
        "--name-only".to_owned(),
        git_branch.to_owned(),
    ];
    let default = default_branch(root).await;
    for base in [Some(target), default, Some(feature)].into_iter().flatten() {
        if !base.is_empty()
            && git(root, &["rev-parse", "--verify", "--quiet", base])
                .await
                .is_ok()
        {
            args.push(format!("^{base}"));
        }
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    match git(root, &refs).await {
        Ok(listing) => fence_scope::not_from_integration(&changed, &lines(&listing)),
        Err(_) => changed,
    }
}

/// Whether `file` differs between the merge base with `target` and the branch in layout only.
async fn formatting_only(root: &str, target: &str, git_branch: &str, file: &str) -> bool {
    let Ok(base) = git(root, &["merge-base", target, git_branch]).await else {
        return false;
    };
    let (Ok(before), Ok(after)) = (
        git(root, &["show", &format!("{base}:{file}")]).await,
        git(root, &["show", &format!("{git_branch}:{file}")]).await,
    ) else {
        return false;
    };
    fence_scope::same_modulo_format(file, &before, &after)
}

/// The fence as the driver's merge step runs it: a leaf may only merge what its declared `paths`
/// own (and new migrations with a free number). A refusal is recorded on the branch as
/// `fence_refusal`, parks its node for the owner and answers `true`. A git failure reading the
/// diff fails open: the fence is a guard, and the queue's own merge reports a branch git cannot
/// read.
pub(super) async fn parked_by_fence(
    pool: &SqlitePool,
    job: &mut TreeJob,
    name: &str,
    node: Option<String>,
    parks: &mut Vec<Park>,
) -> Result<bool, String> {
    let fenced = match job.manifest.branches.get(name) {
        Some(held) => match super::nesting::merge_target(&job.manifest, name) {
            Ok(target) => check_branch(job, held, &target).await,
            Err(_) => Ok(None),
        },
        None => Ok(None),
    };
    let mut reason = match fenced {
        Ok(Some(reason)) => reason,
        Ok(None) => {
            // The diff is inside the paths now: whatever an earlier refusal left is over.
            let cleared = job.manifest.branches.get_mut(name).is_some_and(|held| {
                // Every key is removed: `any` would short-circuit, so count instead.
                [REFUSAL, DECISION, HEAD]
                    .iter()
                    .filter(|key| held.extra.remove(**key).is_some())
                    .count()
                    > 0
            });
            if cleared {
                persist(pool, job).await?;
            }
            return Ok(false);
        }
        Err(error) => {
            tracing::warn!(job = %job.id, branch = name, %error, "the path fence could not read the diff");
            return Ok(false);
        }
    };
    if widened_by_driver(pool, job, name, &reason).await? {
        return Ok(false);
    }
    // Files that came in with the base are not the branch's own doing: the driver can settle that
    // itself (merge the base, retry). Widening the paths stays with the owner.
    if from_base(job, name).await {
        reason.push(' ');
        reason.push_str(super::retry::FROM_BASE_MARK);
    }
    tracing::warn!(job = %job.id, branch = name, %reason, "the path fence refused the merge");
    let head = match job.manifest.branches.get(name) {
        Some(held) => head_of(job, held).await.ok(),
        None => None,
    };
    if let Some(held) = job.manifest.branches.get_mut(name) {
        held.extra
            .insert(REFUSAL.to_owned(), Value::from(reason.clone()));
        if let Some(head) = head {
            held.extra.insert(HEAD.to_owned(), Value::from(head));
        }
    }
    persist(pool, job).await?;
    if let Some(node) = node {
        parks.push((node, reason));
    }
    Ok(true)
}

/// A small refusal nobody else owns is settled here: the files are added to the branch's paths
/// and a feed line says so, instead of a decision that always gets the same answer. `true` when
/// it widened (the merge may go on).
async fn widened_by_driver(
    pool: &SqlitePool,
    job: &mut TreeJob,
    name: &str,
    reason: &str,
) -> Result<bool, String> {
    if reason.contains("migration whose number")
        || !super::auto_default::Config::load(&job.manifest.project_root).enabled
    {
        return Ok(false);
    }
    let files = files_named_in(reason);
    let Some(held) = job.manifest.branches.get(name) else {
        return Ok(false);
    };
    let node_id = held.node_id.clone().unwrap_or_default();
    let taken = super::standing_answers::owned_by_working_sibling(
        job.manifest.branches.values(),
        &node_id,
        &files,
    );
    // The tests manifest may only gain new groups; the verdict is read off the real diff.
    let manifest_in = files
        .iter()
        .any(|file| file == tests_manifest_append::MANIFEST);
    let manifest_appends = manifest_in && manifest_only_appends(job, name).await;
    if !tests_manifest_append::widen_ok(&files, &taken, manifest_appends)
        || from_base(job, name).await
    {
        return Ok(false);
    }
    if let Some(held) = job.manifest.branches.get_mut(name) {
        held.paths = fence_scope::widened(&held.paths, &files);
        for key in [REFUSAL, DECISION, HEAD] {
            held.extra.remove(key);
        }
    }
    persist(pool, job).await?;
    let line = fence_scope::widen_note(&job.goal, name, &files);
    if let Err(error) = crate::feed::append(
        pool,
        job.project_id.as_deref(),
        FEED_KIND,
        &line,
        None,
        None,
    )
    .await
    {
        tracing::warn!(job = %job.id, %error, "could not write the fence widening feed line");
    }
    if manifest_appends {
        let line = tests_manifest_append::accepted_note(&job.goal, name);
        if let Err(error) = crate::feed::append(
            pool,
            job.project_id.as_deref(),
            FEED_KIND,
            &line,
            None,
            None,
        )
        .await
        {
            tracing::warn!(job = %job.id, %error, "could not write the tests manifest feed line");
        }
    }
    Ok(true)
}

/// Whether the branch's `nucleos.tests.yaml` is the merge base's plus whole new groups. Any doubt
/// (no git branch, no target, a git failure) answers `false`: the owner keeps the question.
async fn manifest_only_appends(job: &TreeJob, name: &str) -> bool {
    let Some(git_branch) = job
        .manifest
        .branches
        .get(name)
        .and_then(|held| held.git_branch.as_deref())
    else {
        return false;
    };
    let Ok(target) = super::nesting::merge_target(&job.manifest, name) else {
        return false;
    };
    let root = &job.manifest.project_root;
    let Ok(base) = git(root, &["merge-base", &target, git_branch]).await else {
        return false;
    };
    let file = tests_manifest_append::MANIFEST;
    let (Ok(before), Ok(after)) = (
        git(root, &["show", &format!("{}:{file}", base.trim())]).await,
        git(root, &["show", &format!("{git_branch}:{file}")]).await,
    ) else {
        return false;
    };
    tests_manifest_append::appends_only(&before, &after)
}

/// The branch's head, as git names it.
async fn head_of(job: &TreeJob, branch: &Branch) -> Result<String, String> {
    let Some(git_branch) = &branch.git_branch else {
        return Err("the branch has no git branch".to_owned());
    };
    Ok(git(&job.manifest.project_root, &["rev-parse", git_branch])
        .await?
        .trim()
        .to_owned())
}

/// The files a fence refusal names as outside the declared paths, in the order it lists them. Empty
/// when the refusal is about a migration number only.
pub(crate) fn files_named_in(reason: &str) -> Vec<String> {
    const MARK: &str = "declared paths [";
    let Some(start) = reason.find(MARK) else {
        return Vec::new();
    };
    let rest = &reason[start + MARK.len()..];
    let Some(close) = rest.find("]: ") else {
        return Vec::new();
    };
    let rest = &rest[close + 3..];
    let end = rest.find(". Move that change").unwrap_or(rest.len());
    rest[..end]
        .split(", ")
        .map(|file| file.trim().trim_end_matches('.').to_owned())
        .filter(|file| !file.is_empty())
        .collect()
}

/// Whether a branch released from a fence refusal changed head since: only then does it need a gate
/// again before it may merge.
pub(super) fn regate_needed(
    extra: &std::collections::BTreeMap<String, Value>,
    current_head: &str,
) -> bool {
    extra.contains_key(DECISION)
        && extra
            .get(HEAD)
            .and_then(Value::as_str)
            .is_some_and(|seen| seen != current_head)
}

/// A branch the owner answered after a fence refusal merges on its current head only when that head
/// is the one that was gated. When it moved, the branch goes back to `reviewing` so it is gated
/// again first. `true` means it moved and the merge step must stop here.
pub(super) async fn regate_if_moved(
    pool: &SqlitePool,
    job: &mut TreeJob,
    name: &str,
) -> Result<bool, String> {
    let Some(held) = job.manifest.branches.get(name) else {
        return Ok(false);
    };
    if !held.extra.contains_key(DECISION) {
        return Ok(false);
    }
    let Ok(head) = head_of(job, held).await else {
        return Ok(false);
    };
    if !regate_needed(&held.extra, &head) {
        return Ok(false);
    }
    let Some(held) = job.manifest.branches.get_mut(name) else {
        return Ok(false);
    };
    super::engine::apply_transition(held, "reviewing").map_err(|error| error.to_string())?;
    held.extra.remove(HEAD);
    persist(pool, job).await?;
    Ok(true)
}

/// The files of `changed` the fence would call out of path (migrations and the module map aside).
pub(super) fn outside_files(paths: &[String], changed: &[String]) -> Vec<String> {
    if paths.is_empty() {
        return Vec::new();
    }
    changed
        .iter()
        .filter(|file| {
            !is_shared_append_only(file)
                && !is_migration(file)
                && !paths.iter().any(|glob| owns(glob, file))
        })
        .cloned()
        .collect()
}

/// Whether every out-of-path file arrived with the branch's base rather than from its own work:
/// none of them is in what the branch changed on top of that base.
fn all_from_base(outside: &[String], own: &[String]) -> bool {
    !outside.is_empty() && outside.iter().all(|file| !own.contains(file))
}

/// Whether the branch's fence refusal is entirely the base's doing. Any doubt (no base, no git
/// branch, a git failure) answers `false`: the owner keeps the question.
async fn from_base(job: &TreeJob, name: &str) -> bool {
    let Some(branch) = job.manifest.branches.get(name) else {
        return false;
    };
    let (Some(git_branch), Some(base)) = (&branch.git_branch, &branch.base) else {
        return false;
    };
    let Some(base_git) = job
        .manifest
        .branches
        .get(base)
        .and_then(|held| held.git_branch.clone())
    else {
        return false;
    };
    let Ok(target) = super::nesting::merge_target(&job.manifest, name) else {
        return false;
    };
    let root = &job.manifest.project_root;
    let Ok(changed) = git(
        root,
        &["diff", "--name-only", &format!("{target}...{git_branch}")],
    )
    .await
    else {
        return false;
    };
    let Ok(own) = git(
        root,
        &["diff", "--name-only", &format!("{base_git}...{git_branch}")],
    )
    .await
    else {
        return false;
    };
    all_from_base(
        &outside_files(&branch.paths, &lines(&changed)),
        &lines(&own),
    )
}

fn lines(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| line.trim().replace('\\', "/"))
        .filter(|line| !line.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    fn owned() -> Vec<String> {
        s(&["core/src/execution/**", "core/tests/**", "core/AGENTS.md"])
    }

    fn run_git(dir: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
    }

    #[tokio::test]
    async fn only_files_the_branchs_own_commits_touched_are_its_work() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let root = dir.to_str().unwrap().replace('\\', "/");
        run_git(dir, &["init", "-q", "-b", "master"]);
        std::fs::write(dir.join("own.rs"), "a\n").unwrap();
        std::fs::write(dir.join("other.rs"), "a\n").unwrap();
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-q", "-m", "init"]);
        run_git(dir, &["branch", "feat"]);
        run_git(dir, &["branch", "parent"]);
        // The feature branch changes an out-of-path file; the leaf merges it, then it moves on.
        run_git(dir, &["checkout", "-q", "feat"]);
        std::fs::write(dir.join("other.rs"), "feature v1\n").unwrap();
        run_git(dir, &["commit", "-q", "-am", "feature v1"]);
        run_git(dir, &["checkout", "-q", "-b", "leaf", "parent"]);
        run_git(dir, &["merge", "-q", "--no-edit", "feat"]);
        std::fs::write(dir.join("own.rs"), "mine\n").unwrap();
        run_git(dir, &["commit", "-q", "-am", "own"]);
        run_git(dir, &["checkout", "-q", "feat"]);
        std::fs::write(dir.join("other.rs"), "feature v2\n").unwrap();
        run_git(dir, &["commit", "-q", "-am", "feature v2"]);

        let paths = s(&["own.rs"]);
        let changed = s(&["own.rs", "other.rs"]);
        let kept = own_changes(&root, "parent", "leaf", "feat", &paths, changed.clone()).await;
        assert_eq!(kept, s(&["own.rs"]));

        // A real leaf commit to the out-of-path file is still flagged.
        run_git(dir, &["checkout", "-q", "leaf"]);
        std::fs::write(dir.join("other.rs"), "edited by the leaf\n").unwrap();
        run_git(dir, &["commit", "-q", "-am", "real edit"]);
        let kept = own_changes(&root, "parent", "leaf", "feat", &paths, changed.clone()).await;
        assert_eq!(kept, s(&["own.rs", "other.rs"]));

        // An unknown feature branch is skipped; an unknown leaf branch (git failure) keeps all.
        let kept = own_changes(&root, "parent", "leaf", "no/such", &paths, changed.clone()).await;
        assert_eq!(kept, s(&["own.rs", "other.rs"]));
        let kept = own_changes(&root, "parent", "no/such", "feat", &paths, s(&["other.rs"])).await;
        assert_eq!(kept, s(&["other.rs"]));
    }

    #[test]
    fn a_bare_directory_path_owns_everything_under_it() {
        let paths = s(&["shell", "sidecars/browser/"]);
        let changed = s(&[
            "shell/src/project/LocalOrigins.tsx",
            "sidecars/browser/chrome/fence.go",
        ]);
        assert_eq!(check_leaf_diff(&paths, &changed, &[]), Ok(()));
        assert!(outside_files(&paths, &changed).is_empty());

        let siblings = s(&["shell2/x.ts", "sidecars/browser2/y.go"]);
        let reason = check_leaf_diff(&paths, &siblings, &[]).unwrap_err();
        assert!(reason.contains("shell2/x.ts") && reason.contains("sidecars/browser2/y.go"));
        assert_eq!(outside_files(&paths, &siblings), siblings);
    }

    #[test]
    fn a_diff_inside_the_paths_passes() {
        let changed = s(&[
            "core/src/execution/a/b.rs",
            "core/tests/x.rs",
            "core/AGENTS.md",
        ]);
        assert_eq!(check_leaf_diff(&owned(), &changed, &[]), Ok(()));
    }

    #[test]
    fn out_of_path_files_are_from_the_base_only_when_the_branch_did_not_touch_them() {
        let outside = outside_files(
            &owned(),
            &s(&["core/src/execution/a.rs", "core/src/role_policy.rs"]),
        );
        assert_eq!(outside, s(&["core/src/role_policy.rs"]));
        assert!(all_from_base(&outside, &s(&["core/src/execution/a.rs"])));
        assert!(!all_from_base(&outside, &s(&["core/src/role_policy.rs"])));
        // Nothing outside the paths: nothing the base can be blamed for.
        assert!(!all_from_base(&[], &[]));
        // No declared paths restrict nothing.
        assert!(outside_files(&[], &s(&["x.rs"])).is_empty());
    }

    #[test]
    fn a_file_outside_the_paths_is_refused_and_named() {
        let changed = s(&["core/src/execution/a.rs", "core/src/role_policy.rs"]);
        let reason = check_leaf_diff(&owned(), &changed, &[]).unwrap_err();
        assert!(reason.contains("core/src/role_policy.rs"), "{reason}");
        assert!(!reason.contains("execution/a.rs"), "{reason}");
        assert!(
            reason.contains("report it with task_report, do not fix it"),
            "{reason}"
        );
        assert_eq!(files_named_in(&reason), s(&["core/src/role_policy.rs"]));
    }

    #[test]
    fn two_files_outside_the_paths_are_both_named_with_the_rule() {
        let changed = s(&[
            "core/src/execution/a.rs",
            "core/src/role_policy.rs",
            "shell/src/x.ts",
        ]);
        let reason = check_leaf_diff(&owned(), &changed, &[]).unwrap_err();
        assert!(reason.contains("core/src/role_policy.rs"), "{reason}");
        assert!(reason.contains("shell/src/x.ts"), "{reason}");
        assert!(
            reason.contains("report it with task_report, do not fix it"),
            "{reason}"
        );
        assert_eq!(
            files_named_in(&reason),
            s(&["core/src/role_policy.rs", "shell/src/x.ts"])
        );
    }

    #[test]
    fn the_refusal_names_every_offending_file_and_repeats_the_rule() {
        let changed = s(&["core/src/x.rs", "core/src/execution/a.rs", "shell/y.ts"]);
        let reason = check_leaf_diff(&owned(), &changed, &[]).unwrap_err();
        assert!(reason.contains("core/src/x.rs"), "{reason}");
        assert!(reason.contains("shell/y.ts"), "{reason}");
        assert!(
            reason.contains("report it with task_report, do not fix it"),
            "{reason}"
        );
        assert_eq!(files_named_in(&reason), s(&["core/src/x.rs", "shell/y.ts"]));
    }

    #[test]
    fn empty_paths_restrict_nothing() {
        let changed = s(&["core/src/role_policy.rs", "shell/x.ts"]);
        assert_eq!(check_leaf_diff(&[], &changed, &[]), Ok(()));
    }

    #[test]
    fn the_module_map_and_a_new_migration_always_pass() {
        let changed = s(&["core/MODULE_MAP.md", "core/migrations/0303_new.sql"]);
        let parent = s(&[
            "core/migrations/0301_old.sql",
            "core/migrations/0302_old.sql",
        ]);
        assert_eq!(check_leaf_diff(&owned(), &changed, &parent), Ok(()));
    }

    #[test]
    fn a_duplicate_migration_number_is_refused() {
        let changed = s(&["core/migrations/0302_mine.sql"]);
        let parent = s(&["core/migrations/0302_theirs.sql"]);
        let reason = check_leaf_diff(&owned(), &changed, &parent).unwrap_err();
        assert!(reason.contains("0302_mine.sql"), "{reason}");
        assert!(reason.contains("scripts/new-migration.py"), "{reason}");
        assert!(reason.contains("date -u +%Y%m%d%H%M%S"), "{reason}");
    }

    #[test]
    fn a_timestamp_migration_is_new_and_never_a_duplicate() {
        let changed = s(&["core/migrations/20261221103005_mine.sql"]);
        let parent = s(&["core/migrations/0428_theirs.sql"]);
        assert!(check_leaf_diff(&owned(), &changed, &parent).is_ok());
        let clash = s(&["core/migrations/20261221103005_theirs.sql"]);
        let reason = check_leaf_diff(&owned(), &changed, &clash).unwrap_err();
        assert!(reason.contains("20261221103005_mine.sql"), "{reason}");
    }

    #[test]
    fn editing_an_existing_migration_is_fenced_like_any_file() {
        let changed = s(&["core/migrations/0302_theirs.sql"]);
        let parent = s(&["core/migrations/0302_theirs.sql"]);
        let reason = check_leaf_diff(&owned(), &changed, &parent).unwrap_err();
        assert!(reason.contains("0302_theirs.sql"), "{reason}");
    }

    #[test]
    fn the_files_a_refusal_names_are_read_back_exactly() {
        let changed = s(&["core/src/execution/a.rs", "core/src/x.rs", "core/src/y.rs"]);
        let reason = check_leaf_diff(&owned(), &changed, &[]).unwrap_err();
        assert_eq!(
            files_named_in(&reason),
            s(&["core/src/x.rs", "core/src/y.rs"])
        );
        assert!(
            files_named_in("it adds a migration whose number the parent already has: a").is_empty()
        );
    }

    #[test]
    fn a_branch_is_regated_only_when_its_head_moved_since_the_refusal() {
        let mut extra = std::collections::BTreeMap::new();
        assert!(
            !regate_needed(&extra, "bbb"),
            "no refusal, nothing to compare"
        );
        extra.insert(DECISION.to_owned(), Value::from("d-1"));
        extra.insert(HEAD.to_owned(), Value::from("aaa"));
        assert!(
            !regate_needed(&extra, "aaa"),
            "an unchanged head merges as it is"
        );
        assert!(regate_needed(&extra, "bbb"), "a changed head needs a gate");
    }
}
