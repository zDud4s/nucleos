//! Background collection of finished and orphaned worktrees.

use super::*;

// Two arms rather than one join, because a worktree's owner decides which table says whether it is
// finished. `owner_kind` is load-bearing in both: the joins match on the bare id, and run ids and
// job ids come from different sequences, so without the filters a job whose id happened to equal a
// terminal run's would have its worktree collected mid-use. There is a test on exactly that
// (`a_job_worktree_is_not_collected_by_a_run_of_the_same_id`). Both arms list terminal statuses
// explicitly, so a status added later defaults to not collected rather than to deleting a live tree.
pub const GC_CANDIDATES_SQL: &str =
    "SELECT w.owner_kind, w.owner_id, w.project_id, w.project_root, w.path, w.branch
         FROM worktrees w
         JOIN runs r ON r.id = w.owner_id
         WHERE w.owner_kind = 'run'
           AND w.removed_at IS NULL
           AND r.status IN ('completed','failed','cancelled','timed_out','interrupted','superseded')
           AND COALESCE(r.completed_at, w.created_at) <= ?
           AND NOT EXISTS (SELECT 1 FROM verify_wakes v
                           WHERE v.run_id = w.owner_id AND v.state = 'pending')
           -- A resume child takes the worktree over, so an unhandled escalation's resolution run
           -- is found by cwd, not by owner. Only a request the resolver still works on counts:
           -- the same predicates as `resolver::land_finished_with`, so a settled request or one
           -- a later identical merge already landed releases the tree.
           AND NOT EXISTS (SELECT 1 FROM vcs_requests q
                           JOIN runs rr ON rr.id = q.resolution_run_id
                           WHERE q.status = 'escalated' AND q.op = 'merge'
                             AND q.from_resolution = 0
                             AND q.resolved_by IS NULL AND q.settled_at IS NULL
                             AND rr.cwd = w.path
                             AND NOT EXISTS (SELECT 1 FROM vcs_requests s
                                             WHERE s.project_id = q.project_id AND s.args = q.args
                                               AND s.status = 'succeeded' AND s.id > q.id))
         UNION ALL
         SELECT w.owner_kind, w.owner_id, w.project_id, w.project_root, w.path, w.branch
         FROM worktrees w
         JOIN jobs j ON j.id = w.owner_id
         WHERE w.owner_kind = 'job'
           AND w.removed_at IS NULL
           AND j.status IN ('completed','failed','gate_failed','gate_errored','expired','stopped',
                            'cancelled','interrupted')
           AND COALESCE(j.completed_at, w.created_at) <= ?
         UNION ALL
         SELECT w.owner_kind, w.owner_id, w.project_id, w.project_root, w.path, w.branch
         FROM worktrees w
         JOIN job_nodes i ON i.id = w.owner_id
         JOIN jobs j ON j.id = i.job_id
         WHERE w.owner_kind = 'item'
           AND w.removed_at IS NULL
           AND j.status IN ('completed','failed','gate_failed','gate_errored','expired','stopped',
                            'cancelled','interrupted')
           AND COALESCE(j.completed_at, w.created_at) <= ?
         ORDER BY 1, 2";

pub async fn gc_candidates(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    retention: chrono::Duration,
) -> sqlx::Result<Vec<WorktreeRow>> {
    let cutoff = (now - retention).to_rfc3339();
    sqlx::query_as(GC_CANDIDATES_SQL)
        .bind(&cutoff)
        .bind(&cutoff)
        .bind(&cutoff)
        .fetch_all(pool)
        .await
}

fn retention() -> chrono::Duration {
    std::env::var("NUCLEOS_WORKTREE_RETENTION_HOURS")
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .map(chrono::Duration::hours)
        .unwrap_or_else(|| chrono::Duration::hours(72))
}

const DISCARDED_REFS: &str = "refs/nucleos/discarded/";

/// How long a ref under `refs/nucleos/discarded/` is kept. `NUCLEOS_DISCARDED_RETENTION_DAYS`
/// (default 30); an invalid or negative value falls back to the default, `0` disables pruning.
fn discarded_retention() -> chrono::Duration {
    std::env::var("NUCLEOS_DISCARDED_RETENTION_DAYS")
        .ok()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|days| *days >= 0)
        .map(chrono::Duration::days)
        .unwrap_or_else(|| chrono::Duration::days(30))
}

/// The unix-seconds suffix of a discarded ref name (`<name>-<secs>`), or `None` when it has none.
fn discarded_ref_secs(refname: &str) -> Option<i64> {
    let tail = refname.strip_prefix(DISCARDED_REFS)?;
    let (_, secs) = tail.rsplit_once('-')?;
    if secs.is_empty() || !secs.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    secs.parse().ok()
}

/// Deletes `refs/nucleos/discarded/*` refs whose name-suffix date is older than `max_age`, returning
/// how many went. Only refs are removed (objects leave with the ordinary `git gc`), and a ref with
/// no numeric suffix is never touched. A zero or negative `max_age` disables the pruning.
pub(crate) async fn prune_discarded(
    project_root: &Path,
    now: DateTime<Utc>,
    max_age: chrono::Duration,
) -> io::Result<usize> {
    if max_age <= chrono::Duration::zero() {
        return Ok(0);
    }
    let listing = git()
        .arg("-C")
        .arg(project_root)
        .args(["for-each-ref", "--format=%(refname)", DISCARDED_REFS])
        .output()
        .await?;
    if !listing.status.success() {
        return Err(io::Error::other(format!(
            "git for-each-ref failed: {}",
            String::from_utf8_lossy(&listing.stderr).trim()
        )));
    }
    let cutoff = (now - max_age).timestamp();
    let mut deleted = 0;
    for refname in String::from_utf8_lossy(&listing.stdout).lines() {
        let refname = refname.trim();
        let Some(secs) = discarded_ref_secs(refname) else {
            continue;
        };
        if secs >= cutoff {
            continue;
        }
        let output = git()
            .arg("-C")
            .arg(project_root)
            .args(["update-ref", "-d", refname])
            .output()
            .await?;
        if output.status.success() {
            deleted += 1;
        } else {
            tracing::warn!(
                %refname,
                error = %String::from_utf8_lossy(&output.stderr).trim(),
                "failed to delete an expired discarded ref"
            );
        }
    }
    Ok(deleted)
}

/// Prunes the discarded refs of every distinct project once per pass. Failures are logged, never
/// raised: pruning must not block the worktree gc.
async fn prune_discarded_for_projects(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    mut projects: std::collections::BTreeMap<String, Option<String>>,
) {
    let max_age = discarded_retention();
    if max_age <= chrono::Duration::zero() {
        return;
    }
    if let Ok(rows) = sqlx::query_as::<_, (String, String)>(
        "SELECT DISTINCT project_root, project_id FROM worktrees",
    )
    .fetch_all(pool)
    .await
    {
        for (root, project_id) in rows {
            projects.entry(root).or_insert(Some(project_id));
        }
    }
    for (root, project_id) in projects {
        match prune_discarded(Path::new(&root), now, max_age).await {
            Ok(0) => {}
            Ok(count) => {
                let _ = feed::append(
                    pool,
                    project_id.as_deref(),
                    "discarded_refs_pruned",
                    &format!(
                        "pruned {count} discarded refs older than {} days",
                        max_age.num_days()
                    ),
                    None,
                    None,
                )
                .await;
            }
            Err(error) => tracing::warn!(
                project_root = %root,
                %error,
                "failed to prune discarded refs"
            ),
        }
    }
}

/// Build output is dead weight in a finished tree, relative to its root. `shell/src-tauri/target` is
/// ~4.5 GB per worktree and `site/node_modules` is large too; neither is source.
const HEAVY_DIRS: [&str; 2] = ["shell/src-tauri/target", "site/node_modules"];

/// Deletes `HEAVY_DIRS` under a finished tree's `root`, and only when each is a REAL directory.
/// A symlink or junction is left alone (the tree's own unlink step removes the link itself): a
/// delete must never reach through one into the directory it points at. Errors are logged and never
/// fail the gc. Returns how many directories were deleted.
pub(crate) fn remove_heavy_dirs(root: &Path) -> usize {
    let mut removed = 0;
    for relative in HEAVY_DIRS {
        let dir = root.join(relative);
        let meta = match std::fs::symlink_metadata(&dir) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                tracing::warn!(
                    path = %dir.display(),
                    %error,
                    "could not inspect a heavy build directory"
                );
                continue;
            }
        };
        let file_type = meta.file_type();
        if file_type.is_symlink() || !file_type.is_dir() {
            continue;
        }
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => removed += 1,
            Err(error) => {
                tracing::warn!(
                    path = %dir.display(),
                    %error,
                    "failed to delete a heavy build directory"
                );
            }
        }
    }
    removed
}

pub async fn gc_pass(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    retention: chrono::Duration,
    backoff: &[Duration],
) {
    let candidates = gc_candidates(pool, now, retention)
        .await
        .unwrap_or_default();

    let project_ids = candidates
        .iter()
        .map(|worktree| {
            (
                worktree.project_root.clone(),
                Some(worktree.project_id.clone()),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let project_roots = project_ids.keys().cloned().collect::<Vec<_>>();
    for project_root in project_roots {
        let _ = git()
            .arg("-C")
            .arg(project_root)
            .arg("worktree")
            .arg("prune")
            .output()
            .await;
    }

    for worktree in candidates {
        // A row whose kind this build does not recognise is not ours to delete. `gc_candidates`
        // filters to `owner_kind = 'run'`, so this cannot fire today; it exists so that a future
        // kind added to the CHECK constraint but not to `Owner` skips collection rather than
        // falling through to a branch that removes directories.
        let Some(owner) = worktree.owner() else {
            tracing::warn!(
                owner_kind = %worktree.owner_kind,
                owner_id = worktree.owner_id,
                "skipping a worktree row whose owner kind is unrecognised"
            );
            continue;
        };
        let feed_run_id = owner.feed_run_id();
        let subject = feed_subject(pool, owner).await;

        let project_root = Path::new(&worktree.project_root);
        let tree = PathBuf::from(&worktree.path);
        let leftover = proof::is_leftover(&tree);

        // A finished run that left a merge, cherry-pick or revert stopped would be kept for ever.
        // Its index and conflicts may only be dropped when its commits are already promoted.
        if !leftover
            && matches!(
                operation_in_progress(&tree).await,
                Ok(Some("merge" | "cherry-pick" | "revert"))
            )
            && proof::proven_work(&worktree.project_id, project_root, &tree, &worktree.branch)
                .await
                .is_ok()
        {
            match abort_stale_merge(&tree).await {
                Ok(Some(StaleMerge::Aborted)) => tracing::info!(
                    owner_id = owner.id(),
                    path = %worktree.path,
                    "aborted a stale operation left by a finished owner"
                ),
                Ok(Some(StaleMerge::Discarded { reference })) => tracing::info!(
                    owner_id = owner.id(),
                    path = %worktree.path,
                    %reference,
                    "saved the state of a stale operation that could not be aborted, then discarded it"
                ),
                Ok(None) => {}
                Err(error) => tracing::warn!(
                    owner_id = owner.id(),
                    path = %worktree.path,
                    %error,
                    "failed to clear a stale operation; keeping the worktree"
                ),
            }
        }

        // The owner is terminal: drop the multi-GB build output first, so it goes even when the
        // tree itself is kept or its removal fails. A leftover directory is not touched.
        if !leftover {
            let heavy = tree.clone();
            let _ = tokio::task::spawn_blocking(move || remove_heavy_dirs(&heavy)).await;
        }

        if let Some(reason) =
            proof::kept_reason(&worktree.project_id, project_root, &tree, &worktree.branch).await
        {
            proof::report_kept(
                pool,
                &worktree.project_id,
                &worktree_name(&worktree),
                &reason,
                feed_run_id,
                subject.as_ref(),
            )
            .await;
            // A leftover is git's to forget (the prune above) and a person's to delete: retiring
            // the row ends the retries.
            if leftover && let Err(error) = mark_removed(pool, owner).await {
                tracing::warn!(owner_id = owner.id(), %error, "failed to retire a leftover's row");
            }
            continue;
        }

        // An empty leftover has nothing to lose, and `git worktree remove` would refuse it.
        let removed = if leftover && !is_dangerous_removal_path(&tree, project_root) {
            remove_leftover_dir(&tree).map(|_| ())
        } else {
            remove(project_root, &tree, backoff).await
        };
        match removed {
            Ok(()) => {
                if let Err(error) = mark_removed(pool, owner).await {
                    tracing::warn!(
                        owner_id = owner.id(),
                        %error,
                        "failed to mark collected worktree as removed"
                    );
                }

                let branch_deleted = delete_branch_if_merged(
                    &worktree.project_id,
                    &worktree.project_root,
                    &worktree.branch,
                )
                .await;
                // Named by branch, or by folder: the absolute path stays in the app.
                let summary = if branch_deleted {
                    format!(
                        "removed the worktree and merged branch «{}»",
                        worktree.branch
                    )
                } else {
                    format!("removed the worktree «{}»", worktree_name(&worktree))
                };
                let _ = feed::append(
                    pool,
                    Some(&worktree.project_id),
                    "worktree_removed",
                    &summary,
                    feed_run_id,
                    subject.as_ref(),
                )
                .await;
                feed_branch_outcome(pool, &worktree, branch_deleted).await;
            }
            // A directory that is no longer there is the outcome this pass wanted, however it got
            // that way. `git worktree remove` fails on a path git has forgotten, so without this
            // the row would stay a candidate and fail again every pass.
            Err(_) if !Path::new(&worktree.path).exists() => {
                if let Err(error) = mark_removed(pool, owner).await {
                    tracing::warn!(
                        owner_id = owner.id(),
                        %error,
                        "failed to retire a worktree row whose directory had already gone"
                    );
                }
                tracing::info!(
                    owner_id = owner.id(),
                    path = %worktree.path,
                    "worktree directory was already gone; retiring its row"
                );
            }
            // A feed row is a Telegram message, and this arm runs every half hour for as long as
            // the failure lasts. The failure is news once; the same failure again is not, so it
            // goes to the log instead. The comparison is against the last thing this worktree's
            // row said — a *different* failure (or the same one after a success in between, which
            // retires the row) is reported again.
            Err(error) => {
                let prefix = format!("failed to remove worktree {}:", worktree.path);
                let summary = format!("{prefix} {error}");
                let already_reported =
                    feed::latest_summary(pool, "worktree_gc_failed", feed_run_id, &prefix)
                        .await
                        .ok()
                        .flatten()
                        .is_some_and(|last| last == summary);
                if already_reported {
                    tracing::info!(
                        owner_id = owner.id(),
                        path = %worktree.path,
                        %error,
                        "worktree cleanup failed the same way as last pass; not repeating the feed row"
                    );
                    continue;
                }
                let _ = feed::append(
                    pool,
                    Some(&worktree.project_id),
                    "worktree_gc_failed",
                    &summary,
                    feed_run_id,
                    subject.as_ref(),
                )
                .await;
            }
        }
    }

    prune_discarded_for_projects(pool, now, project_ids).await;
}

/// How old an unaccounted-for directory must be before startup will collect it. Generous on purpose:
/// the cost of waiting is a stale directory for an hour, the cost of being wrong is deleting a
/// worktree a live run is mid-way through creating.
pub const ORPHAN_MIN_AGE: Duration = Duration::from_secs(3600);

/// The owner a worktree directory name denotes, or `None` when the name is not ours to touch.
///
/// Nothing here may split on `.`: a looser parse would let `job-5.artifacts` be read as job 5 and
/// deleted with it.
pub(super) fn owner_from_dir_name(name: &str) -> Option<Owner> {
    if let Some(rest) = name.strip_prefix("run-") {
        return rest.parse::<i64>().ok().map(Owner::Run);
    }
    if let Some(rest) = name.strip_prefix("job-") {
        return rest.parse::<i64>().ok().map(Owner::Job);
    }
    // Without this arm an item's checkout — the biggest directory this daemon creates, since it
    // carries a `target/` of its own — is invisible to the orphan sweep for ever.
    if let Some(rest) = name.strip_prefix("item-") {
        return rest.parse::<i64>().ok().map(Owner::Item);
    }
    None
}

/// The orphans of one candidate root, appended onto `orphans`; a root that does not exist yields
/// none rather than an error.
async fn orphans_under(
    root: &Path,
    live: &std::collections::HashSet<(String, i64)>,
    min_age: Duration,
    orphans: &mut Vec<PathBuf>,
) {
    let Ok(mut entries) = tokio::fs::read_dir(root).await else {
        return;
    };

    while let Ok(Some(entry)) = entries.next_entry().await {
        let file_name = entry.file_name();
        let Some(owner) = owner_from_dir_name(&file_name.to_string_lossy()) else {
            continue;
        };
        if live.contains(&(owner.kind().to_owned(), owner.id())) {
            continue;
        }

        let old_enough = entry
            .metadata()
            .await
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= min_age);
        if !old_enough {
            continue;
        }

        orphans.push(entry.path());
    }
}

/// Worktree directories on disk that no LIVE `worktrees` row accounts for: a crash between
/// `git worktree add` and the row INSERT, or a removal whose files never went away.
///
/// Fail-safe: a directory whose age cannot be determined is left alone, and anything not named
/// `run-<id>`, `job-<id>` or `item-<id>` is not ours to touch.
pub async fn orphaned_worktrees(
    pool: &SqlitePool,
    project_root: &Path,
    min_age: Duration,
) -> sqlx::Result<Vec<PathBuf>> {
    // Keyed by the full owner pair, not by id alone: run ids and job ids come from different
    // sequences, so a live `run-7` row would otherwise account for a `job-7` directory and leave it
    // uncollectable forever.
    let live: std::collections::HashSet<(String, i64)> =
        sqlx::query_as("SELECT owner_kind, owner_id FROM worktrees WHERE removed_at IS NULL")
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect();

    let mut orphans = Vec::new();
    let root = worktree_root(project_root);
    orphans_under(&root, &live, min_age, &mut orphans).await;

    // The legacy sibling root is swept unconditionally, because `NUCLEOS_WORKTREE_ROOT` only says
    // where NEW worktrees go: a tree left there before the override was set must stay collectable.
    // Skipped only when it equals `root`, to avoid walking one directory twice.
    let legacy = legacy_worktree_root(project_root);
    if !paths_equal(&legacy, &root) {
        orphans_under(&legacy, &live, min_age, &mut orphans).await;
    }
    // Likewise the in-project default: trees created before an override was set stay collectable.
    let nested = nested_worktree_root(project_root);
    if !paths_equal(&nested, &root) && !paths_equal(&nested, &legacy) {
        orphans_under(&nested, &live, min_age, &mut orphans).await;
    }

    // `NUCLEOS_WORKTREE_ROOT` is one directory for every project, so a `run-5` under it may be
    // another repository's tree. That repository's git does not list it here, which is exactly the
    // `Registration::Absent` that lets `collect_by_hand` delete it — so a tree is only this
    // project's to sweep when this repository's own bookkeeping claims it.
    let mut ours = Vec::with_capacity(orphans.len());
    for orphan in orphans {
        if belongs_to_project(project_root, &orphan).await {
            ours.push(orphan);
        } else {
            tracing::debug!(
                path = %orphan.display(),
                project = %project_root.display(),
                "leaving a worktree directory another repository owns to that repository's sweep"
            );
        }
    }
    Ok(ours)
}

/// Whether a directory under a worktree root is `project_root`'s to sweep: registered by its
/// `git worktree list`, or a `.git` file pointing into its git directory, or no `.git` at all.
/// Anything else (another repository, an unanswerable git) is left alone.
async fn belongs_to_project(project_root: &Path, dir: &Path) -> bool {
    let dot_git = dir.join(".git");
    if tokio::fs::symlink_metadata(&dot_git).await.is_err() {
        return true;
    }
    if matches!(
        registration(project_root, dir).await,
        Ok(Registration::Present)
    ) {
        return true;
    }

    let Ok(contents) = tokio::fs::read_to_string(&dot_git).await else {
        return false;
    };
    let Some(gitdir) = contents.trim().strip_prefix("gitdir:") else {
        return false;
    };
    let gitdir = PathBuf::from(gitdir.trim());

    let Ok(output) = git()
        .arg("-C")
        .arg(project_root)
        .arg("rev-parse")
        .arg("--path-format=absolute")
        .arg("--git-common-dir")
        .output()
        .await
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let common = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    if path_contains(&common, &gitdir) {
        return true;
    }
    // Spelled differently (a short 8.3 name, a symlinked temp dir): compare where they resolve.
    match (
        std::fs::canonicalize(&common),
        std::fs::canonicalize(&gitdir),
    ) {
        (Ok(common), Ok(gitdir)) => path_contains(&common, &gitdir),
        _ => false,
    }
}

/// The last resort for an orphan `git worktree remove` would not take: delete the directory here.
///
/// Reached only when git no longer holds a row for the path: git refuses removal (a locked
/// worktree) while keeping the row, so the row is the signal, and deleting past a refusal would be
/// data loss. The failure's own message is not consulted, being localised.
pub(super) async fn collect_by_hand(project_root: &Path, orphan: &Path, cause: &io::Error) -> bool {
    if is_dangerous_removal_path(orphan, project_root) {
        tracing::warn!(
            path = %orphan.display(),
            %cause,
            "refusing to recursively delete an orphan at a dangerous path"
        );
        return false;
    }

    match registration(project_root, orphan).await {
        Ok(Registration::Absent) => {}
        Ok(Registration::Present) => {
            tracing::warn!(
                path = %orphan.display(),
                %cause,
                "git still registers this worktree, so its removal was refused rather than \
                 interrupted; leaving it for the next startup"
            );
            return false;
        }
        Err(error) => {
            tracing::warn!(
                path = %orphan.display(),
                %cause,
                %error,
                "could not ask git whether this worktree is still registered; leaving it alone"
            );
            return false;
        }
    }

    // A tree born by `create_at` may hold a `shell/node_modules` link to the project's own; unlink
    // before deleting so no delete can reach through it into the main checkout.
    let tree = orphan.to_path_buf();
    let unlinked = tokio::task::spawn_blocking(move || {
        if tree.is_dir() {
            unlink_links(&tree).map(|_| ())
        } else {
            Ok(())
        }
    })
    .await
    .unwrap_or_else(|error| Err(io::Error::other(error)));
    if let Err(error) = unlinked {
        tracing::warn!(
            path = %orphan.display(),
            %cause,
            %error,
            "refusing to delete an orphaned worktree directory: a link inside it could not be unlinked"
        );
        return false;
    }

    if let Err(error) = tokio::fs::remove_dir_all(orphan).await {
        tracing::warn!(
            path = %orphan.display(),
            %cause,
            %error,
            "failed to remove an orphaned worktree directory"
        );
        return false;
    }

    // The directory is gone, so the orphan is collected however the bookkeeping went. Reporting
    // otherwise would promise a retry that cannot happen — the sweep only ever finds directories,
    // and this one no longer exists. A surviving row is still worth saying out loud: it is exactly
    // the leak this step exists to close.
    if let Err(error) = prune_and_verify_registration_gone(project_root, orphan).await {
        tracing::warn!(
            path = %orphan.display(),
            %error,
            "removed the orphan directory but git's registration did not clear; \
             run `git worktree prune` in the project to drop it"
        );
    }

    true
}

/// Sweeps orphaned worktree directories for every project the daemon knows a root for, returning how
/// many it collected. Runs once at startup, where `reconcile_orphaned_runs` has already established
/// that nothing from a previous life is still running.
pub async fn reconcile_orphaned_worktrees(
    pool: &SqlitePool,
    min_age: Duration,
    backoff: &[Duration],
) -> sqlx::Result<usize> {
    // Both sources matter: a project switched off still owns whatever its runs left behind.
    let roots: std::collections::BTreeMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT project_root, project_id FROM autopilot_state WHERE project_root IS NOT NULL
             UNION
             SELECT project_root, project_id FROM worktrees",
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();

    let mut collected = 0;
    for (root, project_id) in roots {
        let project_root = Path::new(&root);
        for orphan in orphaned_worktrees(pool, project_root, min_age).await? {
            // No row does not mean no work: the same proof as for a tree that has one.
            let name = orphan
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let Some(owner) = owner_from_dir_name(&name) else {
                continue;
            };
            if let Some(reason) =
                proof::kept_reason(&project_id, project_root, &orphan, &owner.branch_name()).await
            {
                proof::report_kept(pool, &project_id, &name, &reason, owner.feed_run_id(), None)
                    .await;
                continue;
            }
            // `git worktree remove` first, so git's own bookkeeping is updated when it still knows
            // about the worktree; a bare directory it never registered falls through to the fs.
            let removed = match remove(project_root, &orphan, backoff).await {
                Ok(()) => true,
                Err(error) if is_preservation_failure(&error) => false,
                Err(error) => collect_by_hand(project_root, &orphan, &error).await,
            };
            if removed {
                collected += 1;
                tracing::warn!(
                    path = %orphan.display(),
                    "collected an orphaned worktree directory left by a previous daemon"
                );
            } else {
                tracing::warn!(
                    path = %orphan.display(),
                    "could not collect an orphaned worktree directory; will retry next startup"
                );
            }
        }
        // A dead run's base protection ref would pin its objects in the owner's repo forever.
        if let Err(error) = release_dead_base_refs(pool, project_root).await {
            tracing::warn!(%error, "could not sweep the base protection refs");
        }
    }
    // The orphans' slots go back too: a tree with no live owner must not keep a project's ceiling
    // lowered. Idempotent, and startup runs it earlier as well.
    crate::execution::concurrency::reconcile_orphaned_slots(pool).await?;
    Ok(collected)
}

pub async fn run_gc(pool: SqlitePool) {
    let mut interval = tokio::time::interval(Duration::from_secs(1800));
    loop {
        interval.tick().await;
        gc_pass(&pool, Utc::now(), retention(), GC_BACKOFF).await;
        // Tree-node worktrees (`.claude/worktrees`) have no `worktrees` row, so `gc_pass` never
        // sees them; the tree's own manifests say which are finished.
        let swept = crate::tree_job::open::sweep_finished_worktrees(&pool, ORPHAN_MIN_AGE).await;
        if swept > 0 {
            tracing::info!(swept, "collected finished tree worktrees");
        }
        // Directories under `.claude/worktrees` that git does not list and nothing owns.
        let reconciled = super::reconcile::reconcile_all(&pool).await;
        if reconciled > 0 {
            tracing::info!(reconciled, "collected unregistered worktree directories");
        }
        // Parked runs whose directory is gone: an approve cannot resume them, so nobody can answer.
        match super::stranded::release_runs_without_a_directory(&pool).await {
            Ok(0) => {}
            Ok(released) => {
                tracing::warn!(released, "released parked runs whose directory is gone")
            }
            Err(error) => tracing::warn!(%error, "could not sweep parked runs without a directory"),
        }
    }
}

#[cfg(test)]
mod prune_tests {
    use super::*;

    fn git_sync(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git should start");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        git_sync(dir.path(), &["init"]);
        git_sync(dir.path(), &["config", "user.email", "test@x"]);
        git_sync(dir.path(), &["config", "user.name", "test"]);
        std::fs::write(dir.path().join("seed.txt"), "seed\n").unwrap();
        git_sync(dir.path(), &["add", "-A"]);
        git_sync(dir.path(), &["commit", "-m", "seed"]);
        dir
    }

    fn make_ref(repo: &Path, name: &str) {
        git_sync(
            repo,
            &[
                "update-ref",
                &format!("refs/nucleos/discarded/{name}"),
                "HEAD",
            ],
        );
    }

    fn refs(repo: &Path) -> Vec<String> {
        let listing = git_sync(
            repo,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/nucleos/discarded/",
            ],
        );
        listing
            .lines()
            .map(|line| {
                line.trim_start_matches("refs/nucleos/discarded/")
                    .to_owned()
            })
            .collect()
    }

    fn at(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prune_discarded_removes_only_refs_older_than_retention() {
        let repo = repo();
        let now = at("2026-11-24T00:00:00+00:00");
        let old = now.timestamp() - 31 * 86_400;
        let fresh = now.timestamp() - 29 * 86_400;
        make_ref(repo.path(), &format!("fix-old-{old}"));
        make_ref(repo.path(), &format!("fix-fresh-{fresh}"));

        let deleted = prune_discarded(repo.path(), now, chrono::Duration::days(30))
            .await
            .expect("prune");

        assert_eq!(deleted, 1);
        assert_eq!(refs(repo.path()), vec![format!("fix-fresh-{fresh}")]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prune_discarded_ignores_refs_without_numeric_suffix() {
        let repo = repo();
        let now = at("2026-11-24T00:00:00+00:00");
        make_ref(repo.path(), "no-suffix");
        make_ref(repo.path(), "plain");
        make_ref(repo.path(), "bad-12ab");

        let deleted = prune_discarded(repo.path(), now, chrono::Duration::days(30))
            .await
            .expect("prune");

        assert_eq!(deleted, 0);
        assert_eq!(refs(repo.path()).len(), 3);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn prune_discarded_disabled_when_retention_is_zero() {
        let repo = repo();
        let now = at("2026-11-24T00:00:00+00:00");
        make_ref(repo.path(), "fix-ancient-1000");

        let deleted = prune_discarded(repo.path(), now, chrono::Duration::zero())
            .await
            .expect("prune");

        assert_eq!(deleted, 0);
        assert_eq!(refs(repo.path()), vec!["fix-ancient-1000"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn gc_pass_prunes_discarded_refs_of_both_origins() {
        let pool = crate::testdb::fresh_pool().await;
        let repo = repo();
        let run_id = sqlx::query(
            "INSERT INTO runs (project_id, cwd, prompt, status, created_at, completed_at)
             VALUES ('project-a', '/project/a', 'test', 'cancelled',
                     '2026-07-09T00:00:00+00:00', '2026-07-09T00:00:00+00:00')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        // The directory is already gone, so the pass only retires the row; it is the row that
        // tells the pass which project to prune.
        let missing = repo.path().join("no-such-worktree");
        record(
            &pool,
            Owner::Run(run_id),
            "project-a",
            &repo.path().to_string_lossy(),
            &missing.to_string_lossy(),
            "run/x",
            None,
        )
        .await
        .expect("record worktree row");
        let now = at("2026-11-24T00:00:00+00:00");
        let old = now.timestamp() - 40 * 86_400;
        let fresh = now.timestamp() - 86_400;
        // One ref named as `Discard` writes it (branch), one as the worktree gc does (directory).
        make_ref(repo.path(), &format!("fix-x-{old}"));
        make_ref(repo.path(), &format!("run-{run_id}-{old}"));
        make_ref(repo.path(), &format!("fix-keep-{fresh}"));

        gc_pass(&pool, now, chrono::Duration::hours(72), &[]).await;

        assert_eq!(refs(repo.path()), vec![format!("fix-keep-{fresh}")]);
    }
}

#[cfg(test)]
mod heavy_dir_tests {
    use super::*;

    fn link_dir(link: &Path, target: &Path) {
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link.to_string_lossy().replace('/', "\\"))
                .arg(target.to_string_lossy().replace('/', "\\"))
                .status()
                .expect("mklink should start");
            assert!(status.success(), "mklink /J should not need elevation");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).expect("create symlink");
    }

    #[test]
    fn remove_heavy_dirs_deletes_real_directories() {
        let tree = tempfile::tempdir().unwrap();
        let target = tree.path().join("shell/src-tauri/target/debug");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("big.bin"), "x").unwrap();
        let modules = tree.path().join("site/node_modules/pkg");
        std::fs::create_dir_all(&modules).unwrap();
        std::fs::write(tree.path().join("shell/src-tauri/Cargo.toml"), "x").unwrap();

        assert_eq!(remove_heavy_dirs(tree.path()), 2);

        assert!(!tree.path().join("shell/src-tauri/target").exists());
        assert!(!tree.path().join("site/node_modules").exists());
        assert!(tree.path().join("shell/src-tauri/Cargo.toml").exists());
        assert_eq!(
            remove_heavy_dirs(tree.path()),
            0,
            "nothing left is not an error"
        );
    }

    #[test]
    fn remove_heavy_dirs_never_deletes_through_a_link() {
        let tree = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::write(elsewhere.path().join("keep.txt"), "x").unwrap();
        std::fs::create_dir_all(tree.path().join("shell/src-tauri")).unwrap();
        std::fs::create_dir_all(tree.path().join("site")).unwrap();
        link_dir(
            &tree.path().join("shell/src-tauri/target"),
            elsewhere.path(),
        );
        link_dir(&tree.path().join("site/node_modules"), elsewhere.path());

        assert_eq!(remove_heavy_dirs(tree.path()), 0);

        assert!(
            elsewhere.path().join("keep.txt").exists(),
            "the link target must survive"
        );
    }
}
